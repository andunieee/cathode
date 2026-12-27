//! Serves videos over HTTP to other devices in the network: those of `catalog` to DLNA players when
//! that is turned on, see `dlna`, and the one being cast to a Chromecast.

use std::cell::RefCell;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Path as Segments, Request};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use tokio::sync::Notify;

use crate::catalog::Item;
use crate::fetch::Entry;
use crate::{cache, catalog, dlna, nav, settings};

/// The port tried first, so that a firewall can be opened for it.
pub const PORT: u16 = 17890;

/// How long to wait for the main thread.
const ANSWER_WAIT: Duration = Duration::from_secs(10);

/// How many videos the players can have downloading: some open all they list to look into them.
const DOWNLOADS_MAX: usize = 2;
const DOWNLOAD_POLL: Duration = Duration::from_secs(1);

struct CastFile {
    token: String,
    path: PathBuf,
}

pub struct Server {
    pub port: u16,
    stop: Arc<Notify>,
}

impl Server {
    pub fn stop(self) {
        self.stop.notify_one();
    }
}

static SHARING: AtomicBool = AtomicBool::new(false);
static CAST_FILE: Mutex<Option<CastFile>> = Mutex::new(None);

thread_local! {
    /// The downloads started for the players.
    static DOWNLOADS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    static SERVER: RefCell<Option<Server>> = const { RefCell::new(None) };
}

pub fn init() {
    if settings::get().media_server
        && let Err(error) = share()
    {
        crate::log::warning!("The media server did not start: {error}");
    }
}

/// Lets the players in the network list, search and play the videos of `catalog`.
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
        server.stop();
    }
}

fn ensure() -> Result<u16, String> {
    if let Some(port) = port() {
        return Ok(port);
    }
    let server = serve(PORT, router(), |_| std::future::pending())?;
    let port = server.port;
    crate::log::info!("the media server is on port {port}");
    SERVER.set(Some(server));
    Ok(port)
}

/// Serves on this port, or any other if it is taken, for the devices in the network only.
/// `along` runs next to it, given the port.
pub fn serve<F: Future<Output = ()>>(
    port: u16,
    router: Router,
    along: impl FnOnce(u16) -> F + Send + 'static,
) -> Result<Server, String> {
    let any = Ipv4Addr::UNSPECIFIED;
    let listener = std::net::TcpListener::bind((any, port))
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
                    crate::log::warning!("Cannot serve on port {port}: {error}");
                    return;
                }
            };
            let router = router.layer(middleware::from_fn(only_local));
            let service = router.into_make_service_with_connect_info::<SocketAddr>();
            tokio::select! {
                _ = axum::serve(listener, service) => {}
                _ = stopped.notified() => {}
                _ = async { along(port).await; std::future::pending::<()>().await } => {}
            }
        });
        runtime.shutdown_background();
    });
    Ok(Server { port, stop })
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

pub async fn on_main<T: Send + 'static>(ask: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (sender, answer) = tokio::sync::oneshot::channel();
    crate::app::invoke(move || {
        let _ = sender.send(ask());
    });
    tokio::time::timeout(ANSWER_WAIT, answer).await.ok()?.ok()
}

async fn find(folder: &str, name: &str) -> Option<Item> {
    catalog::find(folder, name.split('.').next().unwrap_or_default()).await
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
        .route("/media/{folder}/{file}", get(video))
        .route("/captions/{folder}/{key}/{file}", get(captions))
        .route("/art/{folder}/{file}", get(art))
        .layer(middleware::from_fn(only_sharing));
    Router::new()
        .route("/cast/{token}/{file}", get(cast))
        .merge(shared)
}

async fn only_sharing(request: Request, next: Next) -> Response {
    if SHARING.load(Ordering::Relaxed) {
        next.run(request).await
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

pub fn is_local(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local() || v4.is_loopback(),
        IpAddr::V6(_) => false,
    }
}

/// Players use the address they were given, or the name of this computer in the network. A name of
/// the internet means a web page is behind the request.
fn names_address(headers: &HeaderMap) -> bool {
    let Some(host) = headers.get(header::HOST) else {
        return true;
    };
    host.to_str().is_ok_and(|host| {
        let name = host.split(':').next().unwrap_or_default();
        host.parse::<SocketAddr>().is_ok()
            || host.parse::<IpAddr>().is_ok()
            || !name.contains('.')
            || name.ends_with(".local")
    })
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

pub async fn file(path: &Path, mime: &'static str, request: Request) -> Response {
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

/// Starts the download of a video for a player, unless there are too many going on.
fn download(entry: Entry) -> bool {
    if nav::local_path(&entry.id).is_some() || nav::is_downloading(&entry.id) {
        return true;
    }
    DOWNLOADS.with_borrow_mut(|downloads| {
        downloads.retain(|id| nav::is_downloading(id));
        if downloads.len() >= DOWNLOADS_MAX {
            return false;
        }
        downloads.push(entry.id.clone());
        nav::start_download(entry);
        true
    })
}

/// Waits for the download of a video. The player may not, the download goes on without it.
pub async fn downloaded(entry: Entry) -> Option<PathBuf> {
    let id = entry.id.clone();
    if !on_main(move || download(entry)).await? {
        return None;
    }
    loop {
        let id = id.clone();
        let (path, downloading) =
            on_main(move || (nav::local_path(&id), nav::is_downloading(&id))).await?;
        if !downloading {
            return path;
        }
        tokio::time::sleep(DOWNLOAD_POLL).await;
    }
}

async fn video(Segments((folder, name)): Segments<(String, String)>, request: Request) -> Response {
    let Some(item) = find(&folder, &name).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut response = stream(item, request).await;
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

/// Sends a video, once it is downloaded if it isn't yet.
pub async fn stream(item: Item, request: Request) -> Response {
    match item.path {
        Some(path) => file(&path, mime(&path), request).await,
        // Only asking about a video doesn't download it.
        None if request.method() == Method::HEAD => {
            [(header::CONTENT_TYPE, "video/mp4")].into_response()
        }
        None => match downloaded(item.entry).await {
            Some(path) => file(&path, mime(&path), request).await,
            None => {
                let retry = [(header::RETRY_AFTER, "10")];
                (StatusCode::SERVICE_UNAVAILABLE, retry).into_response()
            }
        },
    }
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

async fn captions(
    Segments((folder, key, name)): Segments<(String, String, String)>,
    request: Request,
) -> Response {
    match find(&folder, &key).await.and_then(|item| item.path) {
        Some(path) => caption_file(&path, &name, request).await,
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn art(Segments((folder, name)): Segments<(String, String)>) -> Response {
    let Some(item) = find(&folder, &name).await else {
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
        assert!(named("desk:8096") && named("desk.local"));
        assert!(!named("example.com") && !named("example.com:17890"));
        assert!(names_address(&HeaderMap::new()));
    }

    #[test]
    fn only_the_local_network_gets_in() {
        assert!(is_local("192.168.1.3".parse().unwrap()));
        assert!(!is_local("8.8.8.8".parse().unwrap()));
    }
}
