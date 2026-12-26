//! Serves the videos on disk over HTTP to other devices in the network: all of them to DLNA
//! players when that is turned on, see `dlna`, and the one being cast to a Chromecast.

use std::cell::RefCell;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Path as Segments, Request};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use sha2::{Digest, Sha256};
use tokio::sync::Notify;

use crate::fetch::Entry;
use crate::{cache, collections, dlna, nav, profile, settings};

/// The port tried first, so that a firewall can be opened for it.
pub const PORT: u16 = 17890;

/// How long to wait for the main thread.
const ANSWER_WAIT: Duration = Duration::from_secs(10);

pub struct Item {
    /// Names the file in addresses without telling where it is.
    pub key: String,
    pub entry: Entry,
    pub path: PathBuf,
}

pub struct Folder {
    pub id: String,
    pub title: String,
    pub items: Vec<Item>,
}

struct CastFile {
    token: String,
    path: PathBuf,
}

struct Server {
    port: u16,
    stop: Arc<Notify>,
}

static SHARING: AtomicBool = AtomicBool::new(false);
static CAST_FILE: Mutex<Option<CastFile>> = Mutex::new(None);

thread_local! {
    static SERVER: RefCell<Option<Server>> = const { RefCell::new(None) };
}

pub fn init() {
    if settings::get().media_server
        && let Err(error) = share()
    {
        crate::log::warning!("The media server did not start: {error}");
    }
}

/// Lets the players in the network list and play the videos on disk.
pub fn share() -> Result<(), String> {
    let port = ensure()?;
    dlna::start(port)?;
    SHARING.store(true, Ordering::Relaxed);
    Ok(())
}

pub fn unshare() {
    SHARING.store(false, Ordering::Relaxed);
    dlna::stop();
    stop_if_unused();
}

/// The port of the server, while it runs.
pub fn port() -> Option<u16> {
    SERVER.with_borrow(|server| server.as_ref().map(|server| server.port))
}

/// Serves a video for a Chromecast. Returns the address of its directory as `device` sees it.
pub fn serve_cast(path: &Path, device: IpAddr) -> Result<String, String> {
    let port = ensure()?;
    let address = local_address(device).ok_or("no network")?;
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| e.to_string())?;
    let token = hex(&bytes);
    let url = format!("http://{}/cast/{token}", SocketAddr::new(address, port));
    *CAST_FILE.lock().unwrap() = Some(CastFile {
        token,
        path: path.to_path_buf(),
    });
    Ok(url)
}

pub fn end_cast() {
    *CAST_FILE.lock().unwrap() = None;
    stop_if_unused();
}

fn stop_if_unused() {
    if SHARING.load(Ordering::Relaxed) || CAST_FILE.lock().unwrap().is_some() {
        return;
    }
    if let Some(server) = SERVER.take() {
        server.stop.notify_one();
    }
}

fn ensure() -> Result<u16, String> {
    if let Some(port) = port() {
        return Ok(port);
    }
    let any = Ipv4Addr::UNSPECIFIED;
    let listener = std::net::TcpListener::bind((any, PORT))
        .or_else(|_| std::net::TcpListener::bind((any, 0)))
        .map_err(|e| e.to_string())?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let stop = Arc::new(Notify::new());
    let stopped = stop.clone();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("Failed to start tokio runtime");
        runtime.block_on(async {
            let listener = match tokio::net::TcpListener::from_std(listener) {
                Ok(listener) => listener,
                Err(error) => {
                    crate::log::warning!("The media server did not start: {error}");
                    return;
                }
            };
            let service = router().into_make_service_with_connect_info::<SocketAddr>();
            tokio::select! {
                _ = axum::serve(listener, service) => {}
                _ = stopped.notified() => {}
            }
        });
        runtime.shutdown_background();
    });
    crate::log::info!("the media server is on port {port}");
    SERVER.set(Some(Server { port, stop }));
    Ok(port)
}

/// The address of this computer in the network of `other`.
pub fn local_address(other: IpAddr) -> Option<IpAddr> {
    let any: IpAddr = Ipv4Addr::UNSPECIFIED.into();
    let socket = UdpSocket::bind((any, 0)).ok()?;
    socket.connect((other, 9)).ok()?;
    Some(socket.local_addr().ok()?.ip())
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A short name for `text`, always the same one.
fn key_of(text: &str) -> String {
    hex(&Sha256::digest(text.as_bytes())[..10])
}

fn item(entry: Entry, path: PathBuf) -> Item {
    Item {
        key: key_of(&path.to_string_lossy()),
        entry,
        path,
    }
}

/// What is shared, on the main thread. The restricted mode only shares what it allows.
fn folders() -> Vec<Folder> {
    let mut folders = vec![
        Folder {
            id: "queue".to_string(),
            title: "Queue".to_string(),
            items: nav::queue_files()
                .into_iter()
                .map(|(entry, path)| item(entry, path))
                .collect(),
        },
        Folder {
            id: "downloaded".to_string(),
            title: "Downloaded".to_string(),
            items: cache::scan()
                .into_iter()
                .map(|video| item(video.entry, video.path))
                .collect(),
        },
    ];
    for (name, _) in collections::counts() {
        if profile::restricted() && !profile::allows_collection(&name) {
            continue;
        }
        let Some(collection) = collections::get(&name) else {
            continue;
        };
        folders.push(Folder {
            id: format!("collection-{}", key_of(&name)),
            title: name,
            items: collection
                .videos
                .into_iter()
                .filter(|video| video.path.exists())
                .map(|video| item(video.entry, video.path))
                .collect(),
        });
    }
    for folder in &mut folders {
        folder.items.retain(|item| nav::video_allowed(&item.entry));
    }
    folders
}

async fn on_main<T: Send + 'static>(ask: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (sender, answer) = tokio::sync::oneshot::channel();
    crate::app::invoke(move || {
        let _ = sender.send(ask());
    });
    tokio::time::timeout(ANSWER_WAIT, answer).await.ok()?.ok()
}

pub async fn library() -> Option<Vec<Folder>> {
    on_main(folders).await
}

async fn find(key: String) -> Option<Item> {
    if !SHARING.load(Ordering::Relaxed) {
        return None;
    }
    library()
        .await?
        .into_iter()
        .flat_map(|folder| folder.items)
        .find(|item| item.key == key)
}

pub fn mime(path: &Path) -> &'static str {
    let extension = path
        .extension()
        .map(|extension| extension.to_string_lossy().to_lowercase());
    match extension.as_deref() {
        Some("mkv") => "video/x-matroska",
        Some("webm") => "video/webm",
        Some("mov") => "video/quicktime",
        Some("avi") => "video/x-msvideo",
        _ => "video/mp4",
    }
}

fn router() -> Router {
    let shared = Router::new()
        .route("/description.xml", get(dlna::description))
        .route("/service/{name}", get(dlna::service))
        .route("/control/{name}", post(dlna::control))
        .route("/events/{name}", any(dlna::events))
        .route("/icon.png", get(icon))
        .route("/media/{file}", get(video))
        .route("/captions/{key}/{file}", get(captions))
        .route("/art/{file}", get(art))
        .layer(middleware::from_fn(only_sharing));
    Router::new()
        .route("/cast/{token}/{file}", get(cast))
        .merge(shared)
        .layer(middleware::from_fn(only_local))
}

async fn only_sharing(request: Request, next: Next) -> Response {
    if SHARING.load(Ordering::Relaxed) {
        next.run(request).await
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

fn is_local(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local() || v4.is_loopback(),
        IpAddr::V6(_) => false,
    }
}

/// Players use the address they were given. A name means a web page is behind the request.
fn names_address(headers: &HeaderMap) -> bool {
    let Some(host) = headers.get(header::HOST) else {
        return true;
    };
    host.to_str()
        .is_ok_and(|host| host.parse::<SocketAddr>().is_ok() || host.parse::<IpAddr>().is_ok())
}

async fn only_local(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Response {
    if is_local(peer.ip()) && names_address(request.headers()) {
        next.run(request).await
    } else {
        StatusCode::FORBIDDEN.into_response()
    }
}

async fn file(path: &Path, mime: &'static str, request: Request) -> Response {
    let served = tower_http::services::ServeFile::new(path)
        .try_call(request)
        .await;
    match served {
        Ok(response) => {
            let mut response = response.map(Body::new);
            if response.status().is_success() {
                response
                    .headers_mut()
                    .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
            }
            response
        }
        Err(error) => {
            crate::log::warning!("Cannot serve {}: {error}", path.display());
            StatusCode::NOT_FOUND.into_response()
        }
    }
}

async fn video(Segments(name): Segments<String>, request: Request) -> Response {
    let key = name.split('.').next().unwrap_or_default().to_string();
    let Some(item) = find(key).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut response = file(&item.path, mime(&item.path), request).await;
    let headers = response.headers_mut();
    headers.insert(
        "contentfeatures.dlna.org",
        HeaderValue::from_static(dlna::FEATURES),
    );
    headers.insert(
        "transfermode.dlna.org",
        HeaderValue::from_static("Streaming"),
    );
    response
}

async fn caption_file(video: &Path, name: &str, request: Request) -> Response {
    let language = name.strip_suffix(".vtt").unwrap_or(name);
    let found = cache::caption_files(video)
        .into_iter()
        .find(|(other, _)| other == language);
    match found {
        Some((_, path)) => file(&path, "text/vtt", request).await,
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn captions(Segments((key, name)): Segments<(String, String)>, request: Request) -> Response {
    match find(key).await {
        Some(item) => caption_file(&item.path, &name, request).await,
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn art(Segments(name): Segments<String>) -> Response {
    let key = name.split('.').next().unwrap_or_default().to_string();
    let Some(item) = find(key).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match crate::fetch::thumbnail_file(&item.entry.id).await {
        Ok(bytes) => ([(header::CONTENT_TYPE, "image/jpeg")], bytes).into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn icon() -> Response {
    use base64::Engine;

    let encoded = crate::remote::ICON.split(',').nth(1).unwrap_or_default();
    match base64::engine::general_purpose::STANDARD.decode(encoded) {
        Ok(bytes) => ([(header::CONTENT_TYPE, "image/png")], bytes).into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn cast(Segments((token, name)): Segments<(String, String)>, request: Request) -> Response {
    let path = CAST_FILE
        .lock()
        .unwrap()
        .as_ref()
        .filter(|file| file.token == token)
        .map(|file| file.path.clone());
    let Some(path) = path else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut response = if name.ends_with(".vtt") {
        caption_file(&path, &name, request).await
    } else {
        file(&path, mime(&path), request).await
    };
    // The receiver is a web page, which can't read the captions without this.
    response.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_addresses_are_hosts() {
        let named = |host: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::HOST, host.parse().unwrap());
            names_address(&headers)
        };
        assert!(named("192.168.1.3:17890") && named("192.168.1.3"));
        assert!(!named("example.com") && !named("example.com:17890"));
        assert!(names_address(&HeaderMap::new()));
    }

    #[test]
    fn only_the_local_network_gets_in() {
        assert!(is_local("192.168.1.3".parse().unwrap()));
        assert!(!is_local("8.8.8.8".parse().unwrap()));
    }
}
