//! A server that Jellyfin apps take for one of theirs, showing them the videos of `catalog`: the
//! queue, the downloads and the collections as libraries of videos, and the subscriptions as one of
//! shows, whose seasons are the years. Videos are sent as they are, never converted.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Request};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use serde_json::{Map, Value, json};
use tower::ServiceExt;
use tower_http::services::ServeDir;

use crate::catalog::{self, Folder, Item, Listing};
use crate::fetch::{self, Entry};
use crate::media::{self, on_main};
use crate::{cache, dlna, format, history, nav, paths, settings};

/// The port Jellyfin apps try when they are given an address without one.
const PORT: u16 = 8096;
/// Where the packages of the web page of Jellyfin put it.
const WEB_DIRECTORIES: &[&str] = &["/usr/share/jellyfin/web", "/usr/share/jellyfin-web"];
const DISCOVERY_PORT: u16 = 7359;
/// The version of Jellyfin whose answers these are like. The apps refuse the ones too old.
const VERSION: &str = "12.4.0";
const USER: &str = "Cathode";

/// Tell apart what the ids are of. They come after the start of the `key_of` of a folder.
const ITEM_TAG: &str = "feed";
const FOLDER_TAG: &str = "f01d";
const SEASON_TAG: &str = "5ea5";

const TICKS: f64 = 10_000_000.0;
const BODY_MAX: usize = 1 << 20;
const BITRATE_TEST_MAX: usize = 10 << 20;
const LATEST_MAX: usize = 20;
/// How long an app waits to be told how to play a video that is being downloaded, before it is
/// left waiting for the video itself.
const PLAY_WAIT: Duration = Duration::from_secs(20);
/// Apps search as one types: only what is still searched for after this is looked for on YouTube.
const TYPING_WAIT: Duration = Duration::from_millis(600);
/// Browsers only ask for a few things at a time, so pictures can't keep them waiting.
const PICTURE_WAIT: Duration = Duration::from_secs(5);
const AVATAR_WAIT: Duration = Duration::from_millis(1500);
const ABOUT_WAIT: Duration = Duration::from_secs(4);
const PLAYED_KEPT: usize = 50;
const PREFERENCES_KEPT: usize = 200;

thread_local! {
    static SERVER: RefCell<Option<media::Server>> = const { RefCell::new(None) };
}

/// The last videos played, by id. They go on playing after they leave the folder they were in.
static PLAYED: Mutex<VecDeque<(String, Entry)>> = Mutex::new(VecDeque::new());
static PROBES: Mutex<Option<HashMap<(PathBuf, u64), Value>>> = Mutex::new(None);
static TYPED: Mutex<String> = Mutex::new(String::new());
static PREFERENCES: Mutex<()> = Mutex::new(());

pub fn init() {
    if settings::get().jellyfin_server
        && let Err(error) = start()
    {
        crate::log::warning!("The Jellyfin server did not start: {error}");
    }
}

pub fn start() -> Result<(), String> {
    if port().is_some() {
        return Ok(());
    }
    dlna::uuid()?;
    if settings::get().jellyfin_token.is_empty() {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).map_err(|e| e.to_string())?;
        settings::update(|settings| settings.jellyfin_token = media::hex(&bytes))?;
    }
    let router = Router::new().route("/socket", get(socket)).fallback(handle);
    let server = media::serve(PORT, router, |port| async move {
        if let Err(error) = discovery(port).await {
            crate::log::warning!("Jellyfin apps won't find the server: {error}");
        }
    })?;
    crate::log::info!("the Jellyfin server is on port {}", server.port);
    SERVER.set(Some(server));
    Ok(())
}

pub fn stop() {
    if let Some(server) = SERVER.take() {
        server.stop();
    }
}

/// The address to type in the apps, while the server runs.
pub fn address() -> Option<String> {
    let port = port()?;
    let outside = Ipv4Addr::new(1, 1, 1, 1).into();
    let address = media::local_address(outside).unwrap_or(Ipv4Addr::LOCALHOST.into());
    Some(format!("http://{address}:{port}"))
}

/// The port of the server, while it runs.
pub fn port() -> Option<u16> {
    SERVER.with_borrow(|server| server.as_ref().map(|server| server.port))
}

fn server_id() -> String {
    dlna::uuid().unwrap_or_default().replace('-', "")
}

fn user_id() -> String {
    catalog::key_of(&format!("user {}", server_id())) + "00000000000a"
}

/// Answers the apps that look for servers in the network.
async fn discovery(port: u16) -> std::io::Result<()> {
    let socket = tokio::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, DISCOVERY_PORT)).await?;
    let mut buffer = [0u8; 256];
    loop {
        let Ok((length, app)) = socket.recv_from(&mut buffer).await else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        let asked = String::from_utf8_lossy(&buffer[..length]).to_lowercase();
        if !asked.contains("who is jellyfinserver?") || !media::is_local(app.ip()) {
            continue;
        }
        if let Some(address) = media::local_address(app.ip()) {
            let answer = json!({
                "Address": format!("http://{address}:{port}"),
                "Id": server_id(),
                "Name": dlna::name(),
                "EndpointAddress": null,
            });
            let _ = socket.send_to(answer.to_string().as_bytes(), app).await;
        }
    }
}

/// Keeps the connection the apps want for news, which never come.
async fn socket(headers: HeaderMap, request: Request) -> Response {
    use axum::extract::FromRequestParts;

    let (mut parts, _) = request.into_parts();
    if !Call::new(&parts.uri, &headers).authorized {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
        Ok(upgrade) => upgrade.on_upgrade(keep_alive),
        Err(rejection) => rejection.into_response(),
    }
}

async fn keep_alive(mut socket: WebSocket) {
    let hello = json!({ "MessageType": "ForceKeepAlive", "Data": 60 });
    if socket
        .send(Message::Text(hello.to_string().into()))
        .await
        .is_err()
    {
        return;
    }
    while let Some(Ok(message)) = socket.recv().await {
        if let Message::Text(text) = message
            && text.contains("KeepAlive")
        {
            let answer = json!({ "MessageType": "KeepAlive" });
            if socket
                .send(Message::Text(answer.to_string().into()))
                .await
                .is_err()
            {
                return;
            }
        }
    }
}

// Requests

/// What an app asks for. Jellyfin doesn't tell upper case from lower case in its addresses.
struct Call {
    path: Vec<String>,
    query: HashMap<String, Vec<String>>,
    authorized: bool,
    /// Whether the app only knows of movies and shows, and not of other videos.
    movies: bool,
}

impl Call {
    fn new(uri: &axum::http::Uri, headers: &HeaderMap) -> Self {
        let mut path: Vec<String> = uri
            .path()
            .split('/')
            .filter(|part| !part.is_empty())
            .map(str::to_lowercase)
            .collect();
        if matches!(path.first().map(String::as_str), Some("emby" | "jellyfin")) {
            path.remove(0);
        }
        // The addresses of the versions before had the user in them.
        if path.len() > 2 && path[0] == "users" && path[1].len() >= 32 {
            let replacement: Option<&[&str]> = match path[2].as_str() {
                "views" => Some(&["userviews"]),
                "playeditems" => Some(&["userplayeditems"]),
                "favoriteitems" => Some(&["userfavoriteitems"]),
                "items" if path.get(3).is_some_and(|part| part == "resume") => Some(&["useritems"]),
                "items" => Some(&["items"]),
                _ => None,
            };
            if let Some(replacement) = replacement {
                path.splice(..3, replacement.iter().map(|part| part.to_string()));
            }
        }

        let mut query: HashMap<String, Vec<String>> = HashMap::new();
        if let Ok(url) = reqwest::Url::parse(&format!("http://x{uri}")) {
            for (name, value) in url.query_pairs() {
                query
                    .entry(name.to_lowercase())
                    .or_default()
                    .push(value.into_owned());
            }
        }

        let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
        let said = header("authorization")
            .or_else(|| header("x-emby-authorization"))
            .unwrap_or_default();
        let token = said_value(said, "Token")
            .or_else(|| header("x-emby-token").map(String::from))
            .or_else(|| header("x-mediabrowser-token").map(String::from))
            .or_else(|| query.get("api_key")?.first().cloned())
            .or_else(|| query.get("apikey")?.first().cloned());
        let expected = settings::get().jellyfin_token;
        let client = said_value(said, "Client")
            .unwrap_or_default()
            .to_lowercase();
        Self {
            path,
            query,
            authorized: !expected.is_empty() && token.as_deref() == Some(&expected),
            movies: client.contains("findroid") || client.contains("streamyfin"),
        }
    }

    fn one(&self, name: &str) -> Option<&str> {
        let value = self.query.get(name)?.first()?.trim();
        (!value.is_empty()).then_some(value)
    }

    fn list(&self, name: &str) -> Vec<String> {
        self.query
            .get(name)
            .into_iter()
            .flatten()
            .flat_map(|value| value.split([',', '|']))
            .map(|value| value.trim().to_lowercase())
            .filter(|value| !value.is_empty())
            .collect()
    }

    fn number(&self, name: &str) -> Option<usize> {
        self.one(name)?.parse().ok()
    }

    fn is(&self, name: &str) -> Option<bool> {
        Some(self.one(name)?.eq_ignore_ascii_case("true"))
    }

    /// The kind of the videos that are not of a channel.
    fn video_kind(&self) -> &'static str {
        if self.movies { "Movie" } else { "Video" }
    }

    /// Whether items of this kind are asked for.
    fn wants(&self, kind: &str) -> bool {
        let kind = kind.to_lowercase();
        let included = self.list("includeitemtypes");
        let media = self.list("mediatypes");
        let plays = matches!(kind.as_str(), "video" | "movie" | "episode");
        (included.is_empty() || included.contains(&kind))
            && !self.list("excludeitemtypes").contains(&kind)
            && (media.is_empty() || plays && media.iter().any(|media| media == "video"))
    }
}

/// A value of an `Authorization` header like `MediaBrowser Client="Some", Token="abc"`.
fn said_value(header: &str, name: &str) -> Option<String> {
    let (_, values) = header.split_once(' ')?;
    values.split(',').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        key.trim()
            .eq_ignore_ascii_case(name)
            .then(|| value.trim().trim_matches('"').to_string())
    })
}

fn answer(value: Value) -> Response {
    (
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        value.to_string(),
    )
        .into_response()
}

fn missing() -> Response {
    StatusCode::NOT_FOUND.into_response()
}

fn done() -> Response {
    StatusCode::NO_CONTENT.into_response()
}

fn results(items: Vec<Value>, total: usize, start: usize) -> Value {
    json!({ "Items": items, "TotalRecordCount": total, "StartIndex": start })
}

async fn handle(ConnectInfo(app): ConnectInfo<SocketAddr>, request: Request) -> Response {
    let call = Call::new(request.uri(), request.headers());
    let path: Vec<&str> = call.path.iter().map(String::as_str).collect();
    let get = matches!(*request.method(), Method::GET | Method::HEAD);

    if get {
        match path[..] {
            [] | ["web", ..] => return web(request).await,
            ["system", "info", "public"] => return answer(public_info(request.headers())),
            ["branding", "configuration"] => {
                return answer(json!({ "SplashscreenEnabled": false }));
            }
            ["branding", "css" | "css.css"] => {
                return ([(header::CONTENT_TYPE, "text/css")], "").into_response();
            }
            ["quickconnect", "enabled"] => return answer(json!(false)),
            ["users", "public"] => return answer(json!([user()])),
            ["getutctime"] => {
                let now = iso(crate::clock::now());
                return answer(
                    json!({ "RequestReceptionTime": now, "ResponseTransmissionTime": now }),
                );
            }
            // Jellyfin doesn't ask who wants these, players and pictures often don't tell.
            ["items", id, "images", kind, ..] => return image(&call, id, kind).await,
            ["videos", id, stream] if stream.split('.').next() == Some("stream") => {
                return video(id, request).await;
            }
            ["videos", id, _, "subtitles", index, .., file] => {
                return subtitles(id, index, file).await;
            }
            _ => {}
        }
    }
    match path[..] {
        ["system", "ping"] => return answer(json!("Jellyfin Server")),
        ["users", "authenticatebyname"] => {
            return answer(json!({
                "User": user(),
                "SessionInfo": session(&app.ip(), request.headers()),
                "AccessToken": settings::get().jellyfin_token,
                "ServerId": server_id(),
            }));
        }
        _ => {}
    }
    if !call.authorized {
        return StatusCode::UNAUTHORIZED.into_response();
    }

    if let (true, ["playback", "bitratetest"]) = (get, &path[..]) {
        return vec![0u8; call.number("size").unwrap_or(102_400).min(BITRATE_TEST_MAX)]
            .into_response();
    }
    if let (true, ["items", id, "download" | "file"]) = (get, &path[..]) {
        return video(id, request).await;
    }
    if get {
        let value = read(&call, &path, &app.ip(), request.headers()).await;
        return value.map_or_else(missing, answer);
    }
    let delete = request.method() == Method::DELETE;
    let Ok(body) = axum::body::to_bytes(request.into_body(), BODY_MAX).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    let body: Value = serde_json::from_slice(&body).unwrap_or_default();
    write(&call, &path, delete, body).await
}

/// Answers what only looks.
async fn read(call: &Call, path: &[&str], app: &IpAddr, headers: &HeaderMap) -> Option<Value> {
    let none = || results(Vec::new(), 0, 0);
    Some(match path {
        ["system", "info"] => system_info(headers),
        ["system", "endpoint"] => json!({ "IsLocal": app.is_loopback(), "IsInNetwork": true }),
        ["users"] => json!([user()]),
        ["users", _] => user(),
        ["sessions"] => json!([session(app, headers)]),
        ["userviews"] => {
            let views = catalog::listing(catalog::ROOT).await??.folders;
            let rows = views.into_iter().map(Row::Folder).collect();
            page(call, rows).await?
        }
        ["library", "mediafolders"] => {
            let views = catalog::listing(catalog::ROOT).await??.folders;
            page(call, views.into_iter().map(Row::Folder).collect()).await?
        }
        ["useritems", "resume"] => resumable(call).await?,
        ["useritems", id, "userdata"] => user_data_of(id).await?,
        ["items"] => items(call).await?,
        ["items", "latest"] => json!(latest(call).await?),
        ["items", "root"] => details(call, &folder_id(catalog::ROOT)).await?,
        ["items", "counts"] => json!({
            "MovieCount": 0, "SeriesCount": 0, "EpisodeCount": 0, "ArtistCount": 0,
            "ProgramCount": 0, "TrailerCount": 0, "SongCount": 0, "AlbumCount": 0,
            "MusicVideoCount": 0, "BoxSetCount": 0, "BookCount": 0, "ItemCount": 0,
        }),
        ["items", "filters"] => {
            json!({ "Genres": [], "Tags": [], "OfficialRatings": [], "Years": [] })
        }
        ["items", "filters2"] => {
            json!({ "Genres": [], "Tags": [], "AudioLanguages": [], "SubtitleLanguages": [] })
        }
        ["items", _, "playbackinfo"] => playback(path[1], &Value::Null).await?,
        [
            "items",
            _,
            "ancestors" | "localtrailers" | "specialfeatures" | "externalidinfos" | "images",
        ]
        | ["movies", "recommendations"]
        | ["plugins" | "scheduledtasks" | "packages" | "repositories"]
        | [
            "localization",
            "options" | "cultures" | "countries" | "parentalratings",
        ]
        | ["syncplay", "list"]
        | ["library", "virtualfolders"]
        | ["userviews", "groupingoptions"] => json!([]),
        ["items", _, "thememedia"] => {
            let mut nothing = none();
            nothing["OwnerId"] = json!(folder_id(catalog::ROOT));
            json!({
                "ThemeVideosResult": nothing,
                "ThemeSongsResult": nothing,
                "SoundtrackSongsResult": nothing,
            })
        }
        ["items", _, "themesongs" | "themevideos"] => {
            let mut nothing = none();
            nothing["OwnerId"] = json!(folder_id(catalog::ROOT));
            nothing
        }
        ["shows", "nextup" | "upcoming"]
        | ["items", "suggestions"]
        | [
            "items",
            _,
            "intros" | "similar" | "instantmix" | "collections",
        ]
        | ["shows" | "movies", _, "similar"]
        | ["videos", _, "additionalparts"]
        | [
            "genres" | "persons" | "studios" | "artists" | "musicgenres" | "channels" | "years"
            | "devices",
        ]
        | ["artists", "albumartists"]
        | ["playlists", _, "items"]
        | [
            "livetv",
            "programs" | "channels" | "recordings" | "timers" | "seriestimers",
        ]
        | ["livetv", "programs", "recommended"] => none(),
        ["items", id] => details(call, id).await?,
        ["livetv", "info"] => json!({ "Services": [], "IsEnabled": false, "EnabledUsers": [] }),
        ["shows", id, "seasons"] => {
            let Node::Folder(listing) = node(id).await? else {
                return None;
            };
            page(call, seasons(&listing)).await?
        }
        ["shows", id, "episodes"] => episodes(call, id).await?,
        ["mediasegments", id] => segments(id).await?,
        ["search", "hints"] => {
            let found = items(call).await?;
            let hints: Vec<Value> = found["Items"]
                .as_array()?
                .iter()
                .map(|item| {
                    json!({
                        "ItemId": item["Id"], "Id": item["Id"], "Name": item["Name"],
                        "Type": item["Type"], "MediaType": item["MediaType"],
                        "IsFolder": item["IsFolder"], "RunTimeTicks": item["RunTimeTicks"],
                        "PrimaryImageTag": item["ImageTags"]["Primary"],
                        "Series": item["SeriesName"], "Artists": [],
                        "PrimaryImageAspectRatio": item["PrimaryImageAspectRatio"],
                    })
                })
                .collect();
            json!({ "SearchHints": hints, "TotalRecordCount": found["TotalRecordCount"] })
        }
        ["displaypreferences", id] => preferences(&preferences_key(call, id), None),
        _ => {
            crate::log::info!("a Jellyfin app asked for /{}", path.join("/"));
            return None;
        }
    })
}

/// Answers what changes something, or tells about what the app is doing.
async fn write(call: &Call, path: &[&str], delete: bool, body: Value) -> Response {
    let answered = match path {
        ["items", id, "playbackinfo"] => playback(id, &body).await,
        ["sessions", "playing", "progress"] | ["sessions", "playing"] => {
            played(&body, false).await;
            return done();
        }
        ["sessions", "playing", "stopped"] => {
            played(&body, true).await;
            return done();
        }
        ["sessions", ..] | ["livestreams", "close"] | ["videos", "activeencodings"] => {
            return done();
        }
        ["displaypreferences", id] => {
            preferences(&preferences_key(call, id), Some(body));
            return done();
        }
        ["userplayeditems", id] => mark(id, !delete).await,
        ["useritems", id, "userdata"] => {
            if let Some(watched) = body["Played"].as_bool() {
                mark(id, watched).await;
            }
            if let Some(ticks) = body["PlaybackPositionTicks"].as_f64()
                && ticks > 0.0
                && let Some(item) = playable(id).await
            {
                on_main(move || nav::played_elsewhere(&item.entry, ticks / TICKS, true)).await;
            }
            user_data_of(id).await
        }
        // There are no favorites.
        ["userfavoriteitems", id] => user_data_of(id).await,
        _ => {
            crate::log::info!("a Jellyfin app sent something to /{}", path.join("/"));
            None
        }
    };
    answered.map_or_else(missing, answer)
}

/// The web page of Jellyfin, which some apps are only a window to, if it is installed.
async fn web(request: Request) -> Response {
    let Some(directory) = WEB_DIRECTORIES
        .iter()
        .map(Path::new)
        .find(|path| path.is_dir())
    else {
        return "This is Cathode. Install the jellyfin-web package on the computer it runs on to use it from here, or use a Jellyfin app that doesn't need it, like those for Android TV, iOS or Apple TV.".into_response();
    };
    if matches!(request.uri().path(), "" | "/" | "/web") {
        return Redirect::temporary("/web/").into_response();
    }
    let files = Router::new().nest_service("/web", ServeDir::new(directory));
    files.oneshot(request).await.into_response()
}

// Who is who

fn public_info(headers: &HeaderMap) -> Value {
    let host = headers
        .get(header::HOST)
        .and_then(|host| host.to_str().ok())
        .unwrap_or_default();
    json!({
        "LocalAddress": format!("http://{host}"),
        "ServerName": dlna::name(),
        "Version": VERSION,
        "ProductName": "Jellyfin Server",
        "OperatingSystem": "",
        "Id": server_id(),
        "StartupWizardCompleted": true,
    })
}

fn system_info(headers: &HeaderMap) -> Value {
    let mut info = public_info(headers);
    for (name, value) in [
        ("HasPendingRestart", json!(false)),
        ("IsShuttingDown", json!(false)),
        ("SupportsLibraryMonitor", json!(false)),
        ("WebSocketPortNumber", json!(PORT)),
        ("CompletedInstallations", json!([])),
        ("CanSelfRestart", json!(false)),
        ("CanLaunchWebBrowser", json!(false)),
        ("HasUpdateAvailable", json!(false)),
    ] {
        info[name] = value;
    }
    info
}

fn user() -> Value {
    json!({
        "Name": USER,
        "ServerId": server_id(),
        "Id": user_id(),
        "HasPassword": false,
        "HasConfiguredPassword": false,
        "HasConfiguredEasyPassword": false,
        "EnableAutoLogin": true,
        "Configuration": {
            "PlayDefaultAudioTrack": true,
            "DisplayMissingEpisodes": false,
            "GroupedFolders": [],
            "SubtitleMode": "Default",
            "DisplayCollectionsView": false,
            "EnableLocalPassword": false,
            "OrderedViews": [],
            "LatestItemsExcludes": [],
            "MyMediaExcludes": [],
            "HidePlayedInLatest": false,
            "RememberAudioSelections": true,
            "RememberSubtitleSelections": true,
            "EnableNextEpisodeAutoPlay": true,
        },
        "Policy": policy(),
    })
}

fn policy() -> Value {
    json!({
        "IsAdministrator": false,
        "IsHidden": false,
        "EnableCollectionManagement": false,
        "EnableSubtitleManagement": false,
        "EnableLyricManagement": false,
        "IsDisabled": false,
        "BlockedTags": [],
        "AllowedTags": [],
        "EnableUserPreferenceAccess": true,
        "AccessSchedules": [],
        "BlockUnratedItems": [],
        "EnableRemoteControlOfOtherUsers": false,
        "EnableSharedDeviceControl": false,
        "EnableRemoteAccess": true,
        "EnableLiveTvManagement": false,
        "EnableLiveTvAccess": false,
        "EnableMediaPlayback": true,
        "EnableAudioPlaybackTranscoding": false,
        "EnableVideoPlaybackTranscoding": false,
        "EnablePlaybackRemuxing": false,
        "ForceRemoteSourceTranscoding": false,
        "EnableContentDeletion": false,
        "EnableContentDeletionFromFolders": [],
        "EnableContentDownloading": true,
        "EnableSyncTranscoding": false,
        "EnableMediaConversion": false,
        "EnabledDevices": [],
        "EnableAllDevices": true,
        "EnabledChannels": [],
        "EnableAllChannels": true,
        "EnabledFolders": [],
        "EnableAllFolders": true,
        "InvalidLoginAttemptCount": 0,
        "LoginAttemptsBeforeLockout": -1,
        "MaxActiveSessions": 0,
        "EnablePublicSharing": false,
        "BlockedMediaFolders": [],
        "BlockedChannels": [],
        "RemoteClientBitrateLimit": 0,
        "AuthenticationProviderId":
            "Jellyfin.Server.Implementations.Users.DefaultAuthenticationProvider",
        "PasswordResetProviderId":
            "Jellyfin.Server.Implementations.Users.DefaultPasswordResetProvider",
        "SyncPlayAccess": "None",
    })
}

fn session(app: &IpAddr, headers: &HeaderMap) -> Value {
    let said = headers
        .get("authorization")
        .or_else(|| headers.get("x-emby-authorization"))
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let device = said_value(said, "DeviceId").unwrap_or_default();
    let now = iso(crate::clock::now());
    json!({
        "PlayState": {
            "CanSeek": false, "IsPaused": false, "IsMuted": false,
            "RepeatMode": "RepeatNone", "PlaybackOrder": "Default",
        },
        "AdditionalUsers": [],
        "Capabilities": {
            "PlayableMediaTypes": [], "SupportedCommands": [],
            "SupportsMediaControl": false, "SupportsPersistentIdentifier": true,
        },
        "RemoteEndPoint": app.to_string(),
        "PlayableMediaTypes": [],
        "Id": catalog::key_of(&device) + "000000000000",
        "UserId": user_id(),
        "UserName": USER,
        "Client": said_value(said, "Client"),
        "DeviceName": said_value(said, "Device"),
        "DeviceId": device,
        "ApplicationVersion": said_value(said, "Version"),
        "LastActivityDate": now,
        "LastPlaybackCheckIn": now,
        "IsActive": true,
        "SupportsMediaControl": false,
        "SupportsRemoteControl": false,
        "NowPlayingQueue": [],
        "HasCustomDeviceName": false,
        "ServerId": server_id(),
        "SupportedCommands": [],
    })
}

fn preferences_key(call: &Call, id: &str) -> String {
    format!("{} {id}", call.one("client").unwrap_or_default())
}

/// How an app wants to show things, which it keeps in the server. Takes the new ones, if any.
fn preferences(key: &str, new: Option<Value>) -> Value {
    let path = paths::data().join("jellyfin_preferences.json");
    let _lock = PREFERENCES.lock().unwrap();
    let mut all: Map<String, Value> = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    if let Some(new) = new.filter(Value::is_object) {
        if all.len() < PREFERENCES_KEPT || all.contains_key(key) {
            all.insert(key.to_string(), new.clone());
            let temporary = path.with_extension("json.tmp");
            let written = std::fs::write(&temporary, Value::from(all).to_string())
                .and_then(|_| std::fs::rename(&temporary, &path));
            if let Err(error) = written {
                crate::log::warning!("Cannot write {}: {error}", path.display());
            }
        }
        return new;
    }
    let mut preferences = json!({
        "Id": catalog::key_of(key) + "000000000000",
        "SortBy": "SortName",
        "RememberIndexing": false,
        "PrimaryImageHeight": 250,
        "PrimaryImageWidth": 250,
        "CustomPrefs": {},
        "ScrollDirection": "Horizontal",
        "ShowBackdrop": true,
        "RememberSorting": false,
        "SortOrder": "Ascending",
        "ShowSidebar": false,
        "Client": key.split(' ').next(),
    });
    if let Some(Value::Object(kept)) = all.remove(key) {
        for (name, value) in kept {
            preferences[name] = value;
        }
    }
    preferences
}

// Ids

fn short(folder: &str) -> String {
    catalog::key_of(folder)[..8].to_string()
}

fn folder_id(folder: &str) -> String {
    format!("{}{FOLDER_TAG}{:020}", short(folder), 0)
}

fn season_id(folder: &str, year: i64) -> String {
    format!("{}{SEASON_TAG}{year:020}", short(folder))
}

fn item_id(item: &Item) -> String {
    format!("{}{ITEM_TAG}{}", short(&item.folder), item.key)
}

/// What an id is of.
enum Node {
    Folder(Listing),
    Season(Listing, i64),
    Item(Box<Item>, Option<usize>),
}

async fn node(id: &str) -> Option<Node> {
    let id = id.replace('-', "");
    if id.len() != 32 || !id.is_ascii() {
        return None;
    }
    let (start, tag, rest) = (&id[..8], &id[8..12], &id[12..]);
    let folder = catalog::folder_of(start).await;
    let listing = match folder {
        Some(folder) => catalog::listing(&folder).await?,
        None => None,
    };
    match tag {
        FOLDER_TAG => Some(Node::Folder(listing?)),
        SEASON_TAG => Some(Node::Season(listing?, rest.parse().ok()?)),
        ITEM_TAG => {
            let place = listing.as_ref().and_then(|listing| {
                let place = listing.items.iter().position(|item| item.key == rest)?;
                Some((place, number(listing, place)))
            });
            if let (Some(mut listing), Some((place, number))) = (listing, place) {
                return Some(Node::Item(
                    Box::new(listing.items.swap_remove(place)),
                    number,
                ));
            }
            let entry = PLAYED
                .lock()
                .unwrap()
                .iter()
                .find(|(played, _)| *played == id)
                .map(|(_, entry)| entry.clone())?;
            let key = rest.to_string();
            on_main(move || {
                let path = nav::local_path(&entry.id);
                nav::video_allowed(&entry).then(|| {
                    Node::Item(
                        Box::new(Item {
                            folder: String::new(),
                            key,
                            path,
                            entry,
                            marked: false,
                        }),
                        None,
                    )
                })
            })
            .await?
        }
        _ => None,
    }
}

async fn playable(id: &str) -> Option<Item> {
    match node(id).await? {
        Node::Item(item, _) => Some(*item),
        _ => None,
    }
}

fn remember(id: &str, entry: &Entry) {
    let id = id.replace('-', "");
    let mut played = PLAYED.lock().unwrap();
    played.retain(|(other, _)| *other != id);
    played.push_front((id, entry.clone()));
    played.truncate(PLAYED_KEPT);
}

// Listing

fn iso(seconds: i64) -> String {
    let seconds = seconds.max(0) as u64;
    let day = seconds % 86_400;
    format!(
        "{}T{:02}:{:02}:{:02}.0000000Z",
        format::epoch_date(seconds),
        day / 3600,
        day / 60 % 60,
        day % 60
    )
}

/// The season of a video: its year, or none if its date isn't known.
fn year(entry: &Entry) -> i64 {
    entry
        .published
        .and_then(|published| {
            format::epoch_date(published.max(0) as u64)
                .split('-')
                .next()?
                .parse()
                .ok()
        })
        .unwrap_or(0)
}

/// The number of a video of a channel in its season, the first one of the year being 1.
fn number(listing: &Listing, place: usize) -> Option<usize> {
    if !catalog::is_channel(&listing.folder.id) {
        return None;
    }
    let season = year(&listing.items[place].entry);
    let older = listing.items[place..].iter();
    Some(older.filter(|item| year(&item.entry) == season).count())
}

/// Something in a list.
enum Row {
    Folder(Folder),
    Season {
        series: Folder,
        year: i64,
        count: usize,
    },
    Video(Item, Option<usize>),
}

impl Row {
    fn kind(&self, call: &Call) -> &'static str {
        match self {
            Row::Folder(folder) if folder.id == catalog::ROOT => "UserRootFolder",
            Row::Folder(folder) if catalog::is_channel(&folder.id) => "Series",
            Row::Folder(_) => "CollectionFolder",
            Row::Season { .. } => "Season",
            Row::Video(item, _) if catalog::is_channel(&item.folder) => "Episode",
            Row::Video(..) => call.video_kind(),
        }
    }

    fn name(&self) -> String {
        match self {
            Row::Folder(folder) => folder.title.clone(),
            Row::Season { year: 0, .. } => "Undated".to_string(),
            Row::Season { year, .. } => year.to_string(),
            Row::Video(item, _) => item.entry.title.clone(),
        }
    }
}

fn copy(folder: &Folder) -> Folder {
    Folder {
        id: folder.id.clone(),
        parent: folder.parent.clone(),
        title: folder.title.clone(),
        count: folder.count,
    }
}

fn seasons(listing: &Listing) -> Vec<Row> {
    let mut counts: Vec<(i64, usize)> = Vec::new();
    for item in &listing.items {
        let year = year(&item.entry);
        match counts.iter_mut().find(|(other, _)| *other == year) {
            Some((_, count)) => *count += 1,
            None => counts.push((year, 1)),
        }
    }
    counts.sort_by_key(|(year, _)| std::cmp::Reverse(*year));
    counts
        .into_iter()
        .map(|(year, count)| Row::Season {
            series: copy(&listing.folder),
            year,
            count,
        })
        .collect()
}

/// The videos of a channel from the oldest on, or the ones of a folder as they are.
fn videos(listing: Listing, season: Option<i64>) -> Vec<Row> {
    if !catalog::is_channel(&listing.folder.id) {
        return listing
            .items
            .into_iter()
            .map(|item| Row::Video(item, None))
            .collect();
    }
    let mut counts: HashMap<i64, usize> = HashMap::new();
    listing
        .items
        .into_iter()
        .rev()
        .filter_map(|item| {
            let year = year(&item.entry);
            let count = counts.entry(year).or_default();
            *count += 1;
            let number = *count;
            season
                .is_none_or(|season| season == year)
                .then_some(Row::Video(item, Some(number)))
        })
        .collect()
}

/// What is known about a video from watching it here or elsewhere.
#[derive(Default)]
struct Facts {
    watched: bool,
    position: f64,
    details: Option<(String, Vec<fetch::Chapter>)>,
}

async fn facts(ids: Vec<String>) -> Option<HashMap<String, Facts>> {
    on_main(move || {
        ids.into_iter()
            .map(|id| {
                let facts = Facts {
                    watched: history::is_watched(&id),
                    position: nav::position_of(&id),
                    details: nav::details_of(&id),
                };
                (id, facts)
            })
            .collect()
    })
    .await
}

/// The part of a list an app asks for, sorted and filtered as it wants.
async fn page(call: &Call, mut rows: Vec<Row>) -> Option<Value> {
    let unknown = [
        "genres",
        "genreids",
        "personids",
        "person",
        "studioids",
        "studios",
        "artistids",
        "albumids",
        "tags",
        "officialratings",
    ];
    let filters = call.list("filters");
    if unknown.iter().any(|name| call.one(name).is_some())
        || call.is("isfavorite") == Some(true)
        || filters.iter().any(|filter| {
            matches!(
                filter.as_str(),
                "isfavorite" | "likes" | "isfavoriteorlikes"
            )
        })
    {
        return Some(results(Vec::new(), 0, 0));
    }

    let ids: Vec<String> = rows
        .iter()
        .filter_map(|row| match row {
            Row::Video(item, _) => Some(item.entry.id.clone()),
            _ => None,
        })
        .collect();
    let facts = facts(ids).await?;
    let none = Facts::default();
    let fact = |item: &Item| facts.get(&item.entry.id).unwrap_or(&none);

    let has = |name: &str| filters.iter().any(|filter| filter == name);
    let played = match call.is("isplayed") {
        Some(played) => Some(played),
        None if has("isplayed") => Some(true),
        None if has("isunplayed") => Some(false),
        None => None,
    };
    let excluded = call.list("excludeitemids");
    let years = call.list("years");
    let start = call.one("namestartswith").map(str::to_lowercase);
    rows.retain(|row| {
        let video = match row {
            Row::Video(item, _) => Some(item),
            _ => None,
        };
        let seen = video.map(fact);
        played.is_none_or(|played| seen.is_some_and(|f| (f.watched && f.position == 0.0) == played))
            && (!has("isresumable") || seen.is_some_and(|facts| facts.position > 0.0))
            && (!has("isfolder") || video.is_none())
            && (!has("isnotfolder") || video.is_some())
            && (years.is_empty()
                || video.is_some_and(|item| years.contains(&year(&item.entry).to_string())))
            && start
                .as_ref()
                .is_none_or(|start| row.name().to_lowercase().starts_with(start))
            && (excluded.is_empty() || video.is_none_or(|item| !excluded.contains(&item_id(item))))
    });

    sort(call, &mut rows);

    if let Some(near) = call.one("adjacentto") {
        let near = near.replace('-', "").to_lowercase();
        let place = rows
            .iter()
            .position(|row| matches!(row, Row::Video(item, _) if item_id(item) == near));
        if let Some(place) = place {
            rows.truncate(place + 2);
            rows.drain(..place.saturating_sub(1));
        }
    }
    if let Some(first) = call.one("startitemid") {
        let first = first.replace('-', "").to_lowercase();
        let place = rows
            .iter()
            .position(|row| matches!(row, Row::Video(item, _) if item_id(item) == first));
        rows.drain(..place.unwrap_or(0));
    }

    let total = rows.len();
    let skipped = call.number("startindex").unwrap_or(0);
    let shown = rows
        .iter()
        .skip(skipped)
        .take(call.number("limit").unwrap_or(usize::MAX))
        .map(|row| match row {
            Row::Video(item, _) => describe(call, row, fact(item)),
            _ => describe(call, row, &none),
        })
        .collect();
    Some(results(shown, total, skipped))
}

fn sort(call: &Call, rows: &mut [Row]) {
    let Some(by) = call.list("sortby").into_iter().next() else {
        return;
    };
    let entry = |row: &Row| match row {
        Row::Video(item, _) => Some(item.entry.clone()),
        _ => None,
    };
    let descending = call
        .list("sortorder")
        .first()
        .is_some_and(|order| order.starts_with("desc"));
    match by.as_str() {
        // The usual one of the apps. The queue has an order of its own, and so do the seasons.
        "sortname" | "seriessortname" | "name" => {
            let ordered = rows.iter().any(|row| match row {
                Row::Video(item, _) => item.folder == catalog::QUEUE,
                Row::Season { .. } => true,
                Row::Folder(folder) => folder.parent == catalog::ROOT,
            });
            if ordered {
                return;
            }
            rows.sort_by_cached_key(|row| row.name().to_lowercase());
        }
        "datecreated"
        | "premieredate"
        | "productionyear"
        | "startdate"
        | "datelastcontentadded" => {
            rows.sort_by_cached_key(|row| entry(row).and_then(|entry| entry.published))
        }
        "runtime" => rows.sort_by_cached_key(|row| {
            entry(row).and_then(|entry| entry.duration).unwrap_or(0.0) as u64
        }),
        "random" => {
            let mut seed = [0u8; 8];
            let _ = getrandom::fill(&mut seed);
            let seed = media::hex(&seed);
            rows.sort_by_cached_key(|row| catalog::key_of(&format!("{seed}{}", row.name())));
        }
        _ => return,
    }
    if descending {
        rows.reverse();
    }
}

fn wanted(call: &Call, rows: Vec<Row>) -> Vec<Row> {
    rows.into_iter()
        .filter(|row| call.wants(row.kind(call)))
        .collect()
}

/// The videos of the queue, the downloads and the collections, each once.
async fn own_videos() -> Option<Vec<Item>> {
    let folders = catalog::listing(catalog::ROOT).await??.folders;
    let mut seen = HashSet::new();
    let mut items = Vec::new();
    for folder in folders {
        if folder.id == catalog::SUBSCRIPTIONS {
            continue;
        }
        if let Some(listing) = catalog::listing(&folder.id).await? {
            items.extend(
                listing
                    .items
                    .into_iter()
                    .filter(|item| seen.insert(item.entry.id.clone())),
            );
        }
    }
    Some(items)
}

fn loose(items: Vec<Item>) -> Vec<Row> {
    items
        .into_iter()
        .map(|item| Row::Video(item, None))
        .collect()
}

async fn shows() -> Option<Vec<Row>> {
    let Some(listing) = catalog::listing(catalog::SUBSCRIPTIONS).await? else {
        return Some(Vec::new());
    };
    Some(
        listing
            .folders
            .into_iter()
            .filter(|folder| catalog::is_channel(&folder.id))
            .map(Row::Folder)
            .collect(),
    )
}

/// The list everything goes through: what is in something, what is of a kind, and searches.
async fn items(call: &Call) -> Option<Value> {
    let ids = call.list("ids");
    if !ids.is_empty() {
        let mut rows = Vec::new();
        for id in ids {
            match node(&id).await {
                Some(Node::Item(item, number)) => rows.push(Row::Video(*item, number)),
                Some(Node::Folder(listing)) => rows.push(Row::Folder(listing.folder)),
                Some(Node::Season(listing, year)) => {
                    rows.extend(seasons(&listing).into_iter().find(
                        |row| matches!(row, Row::Season { year: other, .. } if *other == year),
                    ))
                }
                None => {}
            }
        }
        return page(call, rows).await;
    }
    if let Some(words) = call.one("searchterm") {
        return search(call, words).await;
    }

    let recursive = call.is("recursive") == Some(true);
    let parent = match call.one("parentid").or_else(|| call.one("seriesid")) {
        Some(parent) => node(parent).await?,
        None => Node::Folder(catalog::listing(catalog::ROOT).await??),
    };
    let rows = match parent {
        Node::Item(..) => Vec::new(),
        Node::Season(listing, year) => videos(listing, Some(year)),
        Node::Folder(listing) => match listing.folder.id.as_str() {
            catalog::ROOT if !recursive => listing.folders.into_iter().map(Row::Folder).collect(),
            catalog::ROOT => {
                let mut rows = Vec::new();
                if call.wants("Series") {
                    rows.extend(shows().await?);
                }
                if call.wants(call.video_kind()) {
                    rows.extend(loose(own_videos().await?));
                }
                if call.wants("Episode") {
                    rows.extend(loose(catalog::feed().await?));
                }
                rows
            }
            // All the videos of all the channels are too many, the newest ones stand for them.
            catalog::SUBSCRIPTIONS if recursive && !call.wants("Series") => {
                loose(catalog::feed().await?)
            }
            catalog::SUBSCRIPTIONS => shows().await?,
            id if catalog::is_channel(id) && !recursive && call.wants("Season") => {
                seasons(&listing)
            }
            _ => videos(listing, None),
        },
    };
    page(call, wanted(call, rows)).await
}

async fn search(call: &Call, words: &str) -> Option<Value> {
    let folder = match call.one("parentid") {
        Some(parent) => match node(parent).await? {
            Node::Folder(listing) | Node::Season(listing, _) => listing.folder.id,
            Node::Item(..) => return None,
        },
        None => catalog::ROOT.to_string(),
    };
    let mut rows = Vec::new();
    if call.wants("Series") && (folder == catalog::ROOT || folder == catalog::SUBSCRIPTIONS) {
        let lower = words.to_lowercase();
        rows.extend(
            shows()
                .await?
                .into_iter()
                .filter(|row| row.name().to_lowercase().contains(&lower)),
        );
    }
    let videos = call.wants(call.video_kind());
    if videos || call.wants("Episode") {
        let youtube = videos && still_typed(words).await;
        rows.extend(loose(catalog::search(&folder, words, youtube).await??));
    }
    page(call, wanted(call, rows)).await
}

async fn still_typed(words: &str) -> bool {
    *TYPED.lock().unwrap() = words.to_string();
    tokio::time::sleep(TYPING_WAIT).await;
    *TYPED.lock().unwrap() == words
}

async fn latest(call: &Call) -> Option<Value> {
    let rows = match call.one("parentid") {
        Some(parent) => match node(parent).await? {
            Node::Folder(listing) if listing.folder.id == catalog::SUBSCRIPTIONS => {
                loose(catalog::feed().await?)
            }
            Node::Folder(listing) | Node::Season(listing, _) => loose(listing.items),
            Node::Item(..) => Vec::new(),
        },
        None => loose(catalog::feed().await?),
    };
    let mut rows = wanted(call, rows);
    rows.truncate(call.number("limit").unwrap_or(LATEST_MAX));
    let mut listed = page(call, rows).await?;
    Some(listed["Items"].take())
}

async fn resumable(call: &Call) -> Option<Value> {
    let mut items = own_videos().await?;
    items.extend(catalog::feed().await?);
    let played: Vec<String> = PLAYED
        .lock()
        .unwrap()
        .iter()
        .map(|(id, _)| id.clone())
        .collect();
    for id in played {
        items.extend(playable(&id).await.filter(|item| !item.folder.is_empty()));
    }
    let mut seen = HashSet::new();
    items.retain(|item| seen.insert(item.entry.id.clone()));
    let ids = items.iter().map(|item| item.entry.id.clone()).collect();
    let facts = facts(ids).await?;
    items.retain(|item| facts[&item.entry.id].position > 0.0);
    page(call, wanted(call, loose(items))).await
}

async fn episodes(call: &Call, id: &str) -> Option<Value> {
    let (listing, mut season) = match node(id).await? {
        Node::Folder(listing) => (listing, None),
        Node::Season(listing, year) => (listing, Some(year)),
        Node::Item(..) => return None,
    };
    if let Some(id) = call.one("seasonid")
        && let Some(Node::Season(_, year)) = node(id).await
    {
        season = Some(year);
    } else if let Some(year) = call.number("season") {
        season = Some(year as i64);
    }
    page(call, videos(listing, season)).await
}

// Describing

fn user_data(id: &str, facts: &Facts, duration: Option<f64>) -> Value {
    let percentage = duration
        .filter(|duration| *duration > 0.0 && facts.position > 0.0)
        .map(|duration| (facts.position / duration * 100.0).min(100.0));
    json!({
        "PlayedPercentage": percentage,
        "PlaybackPositionTicks": (facts.position * TICKS) as i64,
        "PlayCount": facts.watched as u8,
        "IsFavorite": false,
        "Played": facts.watched && facts.position == 0.0,
        "Key": id,
        "ItemId": id,
    })
}

async fn user_data_of(id: &str) -> Option<Value> {
    let id = id.replace('-', "");
    match node(&id).await? {
        Node::Item(item, _) => {
            let facts = facts(vec![item.entry.id.clone()]).await?;
            Some(user_data(
                &id,
                facts.get(&item.entry.id)?,
                item.entry.duration,
            ))
        }
        _ => Some(user_data(&id, &Facts::default(), None)),
    }
}

/// An item as the lists have it.
fn describe(call: &Call, row: &Row, facts: &Facts) -> Value {
    let kind = row.kind(call);
    let mut described = json!({
        "Name": row.name(),
        "ServerId": server_id(),
        "Type": kind,
        "MediaType": "Unknown",
        "IsFolder": true,
        "LocationType": "FileSystem",
        "PlayAccess": "Full",
        "CanDelete": false,
        "CanDownload": false,
        "SortName": row.name().to_lowercase(),
        "ImageTags": {},
        "BackdropImageTags": [],
        "ImageBlurHashes": {},
        "Genres": [],
        "GenreItems": [],
        "Tags": [],
        "Taglines": [],
        "People": [],
        "Studios": [],
        "ExternalUrls": [],
        "RemoteTrailers": [],
        "ProductionLocations": [],
        "ProviderIds": {},
        "LocalTrailerCount": 0,
        "SpecialFeatureCount": 0,
        "EnableMediaSourceDisplay": true,
        "LockedFields": [],
        "LockData": false,
    });
    let root = folder_id(catalog::ROOT);
    let mut more = match row {
        Row::Folder(folder) => {
            let id = folder_id(&folder.id);
            let mut more = json!({
                "UserData": user_data(&id, &Facts::default(), None),
                "DisplayPreferencesId": id,
                "Id": id,
                "ImageTags": { "Primary": "1" },
                "ChildCount": folder.count,
            });
            if kind == "Series" {
                more["ParentId"] = json!(folder_id(catalog::SUBSCRIPTIONS));
                more["BackdropImageTags"] = json!(["1"]);
                more["PrimaryImageAspectRatio"] = json!(1.0);
                more["AirDays"] = json!([]);
            } else if kind == "CollectionFolder" {
                more["ParentId"] = json!(root);
                more["PrimaryImageAspectRatio"] = json!(16.0 / 9.0);
                more["CollectionType"] = json!(match folder.id.as_str() {
                    catalog::SUBSCRIPTIONS => "tvshows",
                    _ if call.movies => "movies",
                    _ => "homevideos",
                });
            }
            more
        }
        Row::Season {
            series,
            year,
            count,
        } => {
            let id = season_id(&series.id, *year);
            let parent = folder_id(&series.id);
            json!({
                "UserData": user_data(&id, &Facts::default(), None),
                "Id": id,
                "ParentId": parent,
                "SeriesId": parent,
                "SeriesName": series.title,
                "SeriesPrimaryImageTag": "1",
                "ParentBackdropItemId": parent,
                "ParentBackdropImageTags": ["1"],
                "IndexNumber": year,
                "ProductionYear": (*year > 0).then_some(year),
                "ImageTags": { "Primary": "1" },
                "PrimaryImageAspectRatio": 1.0,
                "ChildCount": count,
                "RecursiveItemCount": count,
            })
        }
        Row::Video(item, number) => {
            let id = item_id(item);
            let entry = &item.entry;
            let pictured = fetch::thumbnail_url(&entry.id).is_some();
            let mut more = json!({
                "Name": item.title(),
                "UserData": user_data(&id, facts, entry.duration),
                "MediaType": "Video",
                "VideoType": "VideoFile",
                "IsFolder": false,
                "CanDownload": true,
                "RunTimeTicks": entry.duration.map(|duration| (duration * TICKS) as i64),
                "PremiereDate": entry.published.map(iso),
                "DateCreated": entry.published.map(iso),
                "ProductionYear": Some(year(entry)).filter(|year| *year > 0),
                "Container": container(item),
                "PrimaryImageAspectRatio": 16.0 / 9.0,
                "Overview": facts.details.as_ref().map(|(description, _)| description),
                "Chapters": facts.details.iter().flat_map(|(_, chapters)| chapters).map(|chapter| {
                    json!({
                        "StartPositionTicks": (chapter.start * TICKS) as i64,
                        "Name": chapter.title,
                        "ImageDateModified": iso(0),
                    })
                }).collect::<Vec<_>>(),
                "Id": id,
            });
            if pictured {
                more["ImageTags"] = json!({ "Primary": item.key });
                more["BackdropImageTags"] = json!([item.key]);
            }
            if kind == "Episode" {
                let series = folder_id(&item.folder);
                let year = year(entry);
                let season = Row::Season {
                    series: Folder {
                        id: item.folder.clone(),
                        parent: String::new(),
                        title: String::new(),
                        count: None,
                    },
                    year,
                    count: 0,
                };
                more["ParentId"] = json!(season_id(&item.folder, year));
                more["SeasonId"] = json!(season_id(&item.folder, year));
                more["SeasonName"] = json!(season.name());
                more["SeriesId"] = json!(series);
                more["SeriesName"] = json!(entry.channel);
                more["SeriesPrimaryImageTag"] = json!("1");
                more["IndexNumber"] = json!(number);
                more["ParentIndexNumber"] = json!(year);
            } else {
                more["ParentId"] = json!(folder_id(&item.folder));
                if !entry.channel.is_empty() {
                    more["Studios"] = json!([{
                        "Name": entry.channel,
                        "Id": catalog::key_of(&entry.channel) + "000000000000",
                    }]);
                }
            }
            more
        }
    };
    if let (Some(described), Some(more)) = (described.as_object_mut(), more.as_object_mut()) {
        described.append(more);
        described.insert("Etag".to_string(), json!("1"));
    }
    described
}

/// An item as its own page has it.
async fn details(call: &Call, id: &str) -> Option<Value> {
    match node(id).await? {
        Node::Item(item, number) => {
            let facts = facts(vec![item.entry.id.clone()]).await?;
            let source = source(&item, &id.replace('-', "")).await;
            let entry_id = item.entry.id.clone();
            let row = Row::Video(*item, number);
            let mut described = describe(call, &row, facts.get(&entry_id)?);
            let video = source["MediaStreams"].as_array()?.first().cloned();
            if let Some(video) = video {
                described["Width"] = video["Width"].clone();
                described["Height"] = video["Height"].clone();
            }
            described["MediaStreams"] = source["MediaStreams"].clone();
            described["MediaSourceCount"] = json!(1);
            described["MediaSources"] = json!([source]);
            Some(described)
        }
        Node::Folder(listing) => {
            let series = catalog::is_channel(&listing.folder.id);
            let (count, episodes) = if series {
                (seasons(&listing).len(), listing.items.len())
            } else {
                let count = listing.items.len() + listing.folders.len();
                (count, count)
            };
            let channel = if series {
                catalog::channel_of(&listing.folder.id).await
            } else {
                None
            };
            let row = Row::Folder(listing.folder);
            let mut described = describe(call, &row, &Facts::default());
            described["ChildCount"] = json!(count);
            described["RecursiveItemCount"] = json!(episodes);
            if let Some(channel) = channel
                && let Ok(Ok(about)) =
                    tokio::time::timeout(ABOUT_WAIT, fetch::channel_about(&channel)).await
            {
                described["Overview"] = json!(about.description);
            }
            Some(described)
        }
        Node::Season(listing, year) => {
            let row = seasons(&listing)
                .into_iter()
                .find(|row| matches!(row, Row::Season { year: other, .. } if *other == year))?;
            Some(describe(call, &row, &Facts::default()))
        }
    }
}

// Playing

fn container(item: &Item) -> String {
    item.path
        .as_deref()
        .and_then(Path::extension)
        .map_or("mp4".to_string(), |extension| {
            extension.to_string_lossy().to_lowercase()
        })
}

/// What ffprobe says about a video.
async fn probe(path: &Path) -> Option<Value> {
    let size = std::fs::metadata(path).ok()?.len();
    let key = (path.to_path_buf(), size);
    if let Some(known) = PROBES
        .lock()
        .unwrap()
        .get_or_insert_default()
        .get(&key)
        .cloned()
    {
        return Some(known);
    }
    let output = crate::tools::command("ffprobe")
        .args([
            "-v",
            "error",
            "-of",
            "json",
            "-show_streams",
            "-show_format",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    let value: Value = serde_json::from_slice(&output.stdout).ok()?;
    PROBES
        .lock()
        .unwrap()
        .get_or_insert_default()
        .insert(key, value.clone());
    Some(value)
}

fn stream(kind: &str, index: usize) -> Value {
    json!({
        "Type": kind,
        "Index": index,
        "VideoRange": "Unknown",
        "VideoRangeType": "Unknown",
        "AudioSpatialFormat": "None",
        "IsInterlaced": false,
        "IsDefault": false,
        "IsForced": false,
        "IsHearingImpaired": false,
        "IsOriginal": false,
        "IsExternal": false,
        "IsTextSubtitleStream": false,
        "SupportsExternalStream": false,
    })
}

fn number_of(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
}

fn rate(value: &Value) -> Option<f64> {
    let (frames, seconds) = value.as_str()?.split_once('/')?;
    let (frames, seconds): (f64, f64) = (frames.parse().ok()?, seconds.parse().ok()?);
    (seconds > 0.0).then_some(frames / seconds)
}

fn streams(probed: &Value) -> Vec<Value> {
    let mut streams = Vec::new();
    for found in probed["streams"].as_array().into_iter().flatten() {
        let kind = match found["codec_type"].as_str() {
            Some("video") if found["disposition"]["attached_pic"] != 1 => "Video",
            Some("audio") => "Audio",
            _ => continue,
        };
        let codec = found["codec_name"].as_str().unwrap_or_default();
        let index = number_of(&found["index"]).unwrap_or(0) as usize;
        let mut stream = stream(kind, index);
        stream["Codec"] = json!(codec);
        stream["Profile"] = found["profile"].clone();
        stream["BitRate"] = json!(number_of(&found["bit_rate"]));
        stream["TimeBase"] = found["time_base"].clone();
        stream["IsDefault"] = json!(found["disposition"]["default"] == 1);
        if kind == "Video" {
            let (width, height) = (number_of(&found["width"]), number_of(&found["height"]));
            let range = match found["color_transfer"].as_str() {
                Some("smpte2084") => ("HDR", "HDR10"),
                Some("arib-std-b67") => ("HDR", "HLG"),
                _ => ("SDR", "SDR"),
            };
            let pixels = found["pix_fmt"].as_str().unwrap_or_default();
            stream["Width"] = json!(width);
            stream["Height"] = json!(height);
            stream["VideoRange"] = json!(range.0);
            stream["VideoRangeType"] = json!(range.1);
            stream["PixelFormat"] = json!(pixels);
            stream["BitDepth"] = json!(if pixels.contains("10") { 10 } else { 8 });
            stream["Level"] = json!(number_of(&found["level"]));
            stream["AverageFrameRate"] = json!(rate(&found["avg_frame_rate"]));
            stream["RealFrameRate"] = json!(rate(&found["r_frame_rate"]));
            stream["IsAVC"] = json!(codec == "h264");
            stream["DisplayTitle"] = json!(format!(
                "{}p {}",
                height.unwrap_or_default(),
                codec.to_uppercase()
            ));
        } else {
            let language = found["tags"]["language"].as_str().filter(|l| *l != "und");
            stream["Language"] = json!(language);
            stream["Channels"] = json!(number_of(&found["channels"]));
            stream["ChannelLayout"] = found["channel_layout"].clone();
            stream["SampleRate"] = json!(number_of(&found["sample_rate"]));
            stream["DisplayTitle"] = json!(codec.to_uppercase());
        }
        streams.push(stream);
    }
    // Some apps take the first one to be the picture.
    streams.sort_by_key(|stream| stream["Type"] != "Video");
    streams
}

/// The caption files of a video, with the index each is known by. They come after what is in the
/// video itself.
fn captions(path: &Path, streams: &[Value]) -> Vec<(usize, String, PathBuf)> {
    let first = streams
        .iter()
        .filter_map(|stream| stream["Index"].as_u64())
        .max()
        .map_or(0, |last| last as usize + 1);
    cache::caption_files(path)
        .into_iter()
        .enumerate()
        .map(|(place, (language, path))| (first + place, language, path))
        .collect()
}

/// How to play a video.
async fn source(item: &Item, id: &str) -> Value {
    let probed = match &item.path {
        Some(path) => probe(path).await,
        None => None,
    };
    let mut streams = probed.as_ref().map(streams).unwrap_or_default();
    if streams.is_empty() {
        for (index, (kind, codec)) in [("Video", "h264"), ("Audio", "aac")].iter().enumerate() {
            let mut guess = stream(kind, index);
            guess["Codec"] = json!(codec);
            guess["IsDefault"] = json!(true);
            guess["DisplayTitle"] = json!(codec.to_uppercase());
            streams.push(guess);
        }
    }
    let audio = streams
        .iter()
        .find(|stream| stream["Type"] == "Audio")
        .map(|stream| stream["Index"].clone());
    if let Some(path) = &item.path {
        for (index, language, _) in captions(path, &streams) {
            let name = format::language_name(&language);
            let mut caption = stream("Subtitle", index);
            caption["Codec"] = json!("vtt");
            caption["Language"] = json!(language.split('-').next());
            caption["Title"] = json!(name);
            caption["DisplayTitle"] = json!(name);
            caption["IsExternal"] = json!(true);
            caption["IsTextSubtitleStream"] = json!(true);
            caption["SupportsExternalStream"] = json!(true);
            caption["DeliveryMethod"] = json!("External");
            caption["DeliveryUrl"] =
                json!(format!("/Videos/{id}/{id}/Subtitles/{index}/0/Stream.vtt"));
            caption["IsExternalUrl"] = json!(false);
            streams.push(caption);
        }
    }
    let format = probed.map(|probed| probed["format"].clone());
    let size = item
        .path
        .as_ref()
        .and_then(|path| std::fs::metadata(path).ok())
        .map(|metadata| metadata.len());
    let duration = format
        .as_ref()
        .and_then(|format| format["duration"].as_str()?.parse::<f64>().ok())
        .or(item.entry.duration);
    json!({
        "Protocol": "File",
        "Id": id,
        "Path": format!("/{id}.{}", container(item)),
        "Type": "Default",
        "Container": container(item),
        "Size": size,
        "Name": item.entry.title,
        "IsRemote": false,
        "ETag": item.key,
        "RunTimeTicks": duration.map(|duration| (duration * TICKS) as i64),
        "ReadAtNativeFramerate": false,
        "IgnoreDts": false,
        "IgnoreIndex": false,
        "GenPtsInput": false,
        "SupportsTranscoding": false,
        "SupportsDirectStream": true,
        "SupportsDirectPlay": true,
        "IsInfiniteStream": false,
        "UseMostCompatibleTranscodingProfile": false,
        "RequiresOpening": false,
        "RequiresClosing": false,
        "RequiresLooping": false,
        "SupportsProbing": true,
        "VideoType": "VideoFile",
        "MediaStreams": streams,
        "MediaAttachments": [],
        "Formats": [],
        "Bitrate": format.as_ref().and_then(|format| number_of(&format["bit_rate"])),
        "RequiredHttpHeaders": {},
        "TranscodingSubProtocol": "http",
        "DefaultAudioStreamIndex": audio,
        "HasSegments": true,
    })
}

/// Whether an app that says what it plays, in a device profile, leaves the codec of a video out.
fn refuses(profile: &Value, codec: &str) -> bool {
    let Some(profiles) = profile["DirectPlayProfiles"].as_array() else {
        return false;
    };
    let mut videos = profiles
        .iter()
        .filter(|profile| profile["Type"] == "Video")
        .peekable();
    videos.peek().is_some()
        && !videos.any(|profile| match profile["VideoCodec"].as_str() {
            None | Some("") => true,
            Some(codecs) if codecs.starts_with('-') => {
                !codecs[1..].split(',').any(|c| c.trim() == codec)
            }
            Some(codecs) => codecs
                .split(',')
                .any(|c| c.trim().eq_ignore_ascii_case(codec)),
        })
}

/// Tells an app how to play a video, which it asks when it is about to.
async fn playback(id: &str, body: &Value) -> Option<Value> {
    let failure = |code: &str| Some(json!({ "MediaSources": [], "ErrorCode": code }));
    let id = id.replace('-', "");
    let mut item = playable(&id).await?;
    remember(&id, &item.entry);
    if item.path.is_none() {
        let waited = tokio::time::timeout(PLAY_WAIT, media::downloaded(item.entry.clone())).await;
        match waited {
            Ok(Some(path)) => item.path = Some(path),
            Ok(None) => return failure("NoCompatibleStream"),
            Err(_) => {}
        }
    }
    let source = source(&item, &id).await;
    let codec = source["MediaStreams"][0]["Codec"]
        .as_str()
        .unwrap_or_default();
    if refuses(&body["DeviceProfile"], codec) {
        crate::log::info!("a Jellyfin app can't play {codec}, of {}", item.entry.id);
        return failure("NoCompatibleStream");
    }
    let mut session = [0u8; 16];
    let _ = getrandom::fill(&mut session);
    Some(json!({ "MediaSources": [source], "PlaySessionId": media::hex(&session) }))
}

async fn video(id: &str, request: Request) -> Response {
    let Some(item) = playable(id).await else {
        return missing();
    };
    remember(id, &item.entry);
    media::stream(item, request).await
}

/// Takes note of how far an app has played a video.
async fn played(body: &Value, stopped: bool) {
    let (Some(id), Some(ticks)) = (body["ItemId"].as_str(), body["PositionTicks"].as_f64()) else {
        return;
    };
    if let Some(item) = playable(id).await {
        remember(id, &item.entry);
        on_main(move || nav::played_elsewhere(&item.entry, ticks / TICKS, stopped)).await;
    }
}

async fn mark(id: &str, watched: bool) -> Option<Value> {
    let item = playable(id).await?;
    on_main(move || nav::set_watched(&item.entry, watched)).await?;
    user_data_of(id).await
}

/// The parts of a video to skip, if they are skipped here.
async fn segments(id: &str) -> Option<Value> {
    type Known = HashMap<String, (Instant, Vec<(f64, f64)>)>;
    static KNOWN: Mutex<Option<Known>> = Mutex::new(None);
    const KEEP: Duration = Duration::from_secs(60 * 60);

    let id = id.replace('-', "");
    let item = playable(&id).await?;
    let entry_id = item.entry.id;
    if !settings::get().skip_sponsors || !entry_id.starts_with(fetch::YOUTUBE_PREFIX) {
        return Some(results(Vec::new(), 0, 0));
    }
    let known = KNOWN
        .lock()
        .unwrap()
        .get_or_insert_default()
        .get(&entry_id)
        .filter(|(at, _)| at.elapsed() < KEEP)
        .map(|(_, segments)| segments.clone());
    let segments = match known {
        Some(segments) => segments,
        None => {
            let segments = fetch::sponsor_segments(&entry_id).await.unwrap_or_default();
            KNOWN
                .lock()
                .unwrap()
                .get_or_insert_default()
                .insert(entry_id, (Instant::now(), segments.clone()));
            segments
        }
    };
    let segments: Vec<Value> = segments
        .iter()
        .map(|(start, end)| {
            json!({
                "Id": catalog::key_of(&format!("{id} {start}")) + "000000000000",
                "ItemId": id,
                "Type": "Commercial",
                "StartTicks": (start * TICKS) as i64,
                "EndTicks": (end * TICKS) as i64,
            })
        })
        .collect();
    let total = segments.len();
    Some(results(segments, total, 0))
}

// Pictures

async fn image(call: &Call, id: &str, kind: &str) -> Response {
    let Some(node) = node(id).await else {
        return missing();
    };
    let wide = ["maxwidth", "fillwidth", "width"]
        .iter()
        .find_map(|name| call.number(name))
        .is_none_or(|width| width > 400);
    let (channel, video) = match &node {
        Node::Item(item, _) => (None, Some(item.entry.id.clone())),
        Node::Folder(listing) if listing.folder.id == catalog::SUBSCRIPTIONS => {
            let feed = catalog::feed().await.unwrap_or_default();
            (None, feed.first().map(|item| item.entry.id.clone()))
        }
        Node::Folder(listing) | Node::Season(listing, _) => {
            let channel = if catalog::is_channel(&listing.folder.id) && kind == "primary" {
                catalog::channel_of(&listing.folder.id).await
            } else {
                None
            };
            let first = listing.items.first().map(|item| item.entry.id.clone());
            (channel, first)
        }
    };
    let mut cached = "public, max-age=86400";
    let mut picture = None;
    if let Some(channel) = channel {
        picture = channel_picture(channel).await;
        if picture.is_none() {
            cached = "no-store";
        }
    }
    if picture.is_none()
        && let Some(video) = video
    {
        let thumbnail = async {
            if wide {
                fetch::large_thumbnail_file(&video).await
            } else {
                fetch::thumbnail_file(&video).await
            }
        };
        picture = tokio::time::timeout(PICTURE_WAIT, thumbnail)
            .await
            .ok()
            .and_then(Result::ok);
    }
    let Some(bytes) = picture else {
        return missing();
    };
    let png = bytes.starts_with(b"\x89PNG");
    let kind = if png { "image/png" } else { "image/jpeg" };
    (
        [
            (header::CONTENT_TYPE, kind),
            (header::CACHE_CONTROL, cached),
        ],
        bytes,
    )
        .into_response()
}

/// The picture of a channel, unless it takes long to look up: that goes on for the next time.
async fn channel_picture(channel: String) -> Option<Vec<u8>> {
    static PENDING: Mutex<Option<HashSet<String>>> = Mutex::new(None);
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

    if !PENDING
        .lock()
        .unwrap()
        .get_or_insert_default()
        .insert(channel.clone())
    {
        return None;
    }
    let lookup = tokio::spawn(async move {
        let _slot = SLOTS.acquire().await;
        let picture = fetch::large_avatar_file(&channel).await;
        PENDING
            .lock()
            .unwrap()
            .get_or_insert_default()
            .remove(&channel);
        picture.ok()
    });
    tokio::time::timeout(AVATAR_WAIT, lookup).await.ok()?.ok()?
}

// Captions

struct Cue {
    start: f64,
    end: f64,
    text: String,
}

fn cue_time(text: &str) -> Option<f64> {
    text.split(':').try_fold(0.0, |total, part| {
        Some(total * 60.0 + part.parse::<f64>().ok()?)
    })
}

/// The cues of a WebVTT file, without the marks inside their text.
fn cues(text: &str) -> Vec<Cue> {
    let text = text.replace("\r\n", "\n");
    text.split("\n\n")
        .filter_map(|block| {
            let mut lines = block.lines().skip_while(|line| !line.contains("-->"));
            let (start, rest) = lines.next()?.split_once("-->")?;
            let text = lines
                .map(|line| {
                    let mut plain = String::new();
                    let mut inside = false;
                    for letter in line.chars() {
                        match letter {
                            '<' => inside = true,
                            '>' if inside => inside = false,
                            letter if !inside => plain.push(letter),
                            _ => {}
                        }
                    }
                    plain
                        .replace("&lt;", "<")
                        .replace("&gt;", ">")
                        .replace("&nbsp;", " ")
                        .replace("&amp;", "&")
                })
                .collect::<Vec<_>>()
                .join("\n");
            Some(Cue {
                start: cue_time(start.trim())?,
                end: cue_time(rest.split_whitespace().next()?)?,
                text,
            })
        })
        .collect()
}

fn srt(cues: &[Cue]) -> String {
    let time = |seconds: f64| {
        let millis = (seconds * 1000.0).round() as u64;
        format!(
            "{:02}:{:02}:{:02},{:03}",
            millis / 3_600_000,
            millis / 60_000 % 60,
            millis / 1000 % 60,
            millis % 1000
        )
    };
    cues.iter()
        .enumerate()
        .map(|(index, cue)| {
            format!(
                "{}\n{} --> {}\n{}\n\n",
                index + 1,
                time(cue.start),
                time(cue.end),
                cue.text
            )
        })
        .collect()
}

async fn subtitles(id: &str, index: &str, file: &str) -> Response {
    let path = match playable(id).await {
        Some(Item {
            path: Some(path), ..
        }) => path,
        _ => return missing(),
    };
    let streams = probe(&path).await.as_ref().map(streams).unwrap_or_default();
    let found = captions(&path, &streams)
        .into_iter()
        .find(|(other, ..)| index.parse() == Ok(*other));
    let Some(Ok(text)) = found.map(|(_, _, path)| std::fs::read_to_string(path)) else {
        return missing();
    };
    match file.rsplit('.').next() {
        Some("srt" | "subrip") => (
            [(header::CONTENT_TYPE, "application/x-subrip")],
            srt(&cues(&text)),
        )
            .into_response(),
        Some("js" | "json") => {
            let events: Vec<Value> = cues(&text)
                .iter()
                .enumerate()
                .map(|(index, cue)| {
                    json!({
                        "Id": index.to_string(),
                        "Text": cue.text,
                        "StartPositionTicks": (cue.start * TICKS) as i64,
                        "EndPositionTicks": (cue.end * TICKS) as i64,
                    })
                })
                .collect();
            answer(json!({ "TrackEvents": events }))
        }
        _ => ([(header::CONTENT_TYPE, "text/vtt; charset=utf-8")], text).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_token_is_found_in_the_header() {
        let header = r#"MediaBrowser Client="Android TV", Device="A, b", Token="abc""#;
        assert_eq!(said_value(header, "token").as_deref(), Some("abc"));
        assert_eq!(said_value(header, "Client").as_deref(), Some("Android TV"));
        assert_eq!(said_value(header, "Version"), None);
    }

    #[test]
    fn captions_are_converted() {
        let text = "WEBVTT\n\n1\n00:01.500 --> 00:02.000 align:start\n<c>One</c> &amp;\ntwo\n\n\
                    01:00:00.000 --> 01:00:01.000\nThree\n";
        assert_eq!(
            srt(&cues(text)),
            "1\n00:00:01,500 --> 00:00:02,000\nOne &\ntwo\n\n\
             2\n01:00:00,000 --> 01:00:01,000\nThree\n\n"
        );
    }

    #[test]
    fn codecs_left_out_are_refused() {
        let profile = json!({ "DirectPlayProfiles": [
            { "Type": "Audio", "AudioCodec": "opus" },
            { "Type": "Video", "Container": "mp4", "VideoCodec": "h264,vp9" },
        ] });
        assert!(refuses(&profile, "av1") && !refuses(&profile, "vp9"));
        assert!(!refuses(&Value::Null, "av1"));
        assert!(!refuses(
            &json!({ "DirectPlayProfiles": [{ "Type": "Video" }] }),
            "av1"
        ));
    }

    #[test]
    fn dates_are_written_in_full() {
        assert_eq!(iso(1_700_000_000), "2023-11-14T22:13:20.0000000Z");
    }
}
