//! Shows the videos of `catalog` to the DLNA players of the network, like TVs, VLC and Kodi. They
//! find Cathode with SSDP, and list and search the videos with SOAP. The files come from `media`.

use std::cell::RefCell;
use std::fmt::Write;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::extract::Path;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use tokio::sync::Notify;

use crate::catalog::{self, Folder, Item, Listing};
use crate::{media, settings};

/// Files can be read from any byte, are not converted, and are streamed.
pub const FEATURES: &str =
    "DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000";

const GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
const SSDP_PORT: u16 = 1900;
const ANNOUNCE: Duration = Duration::from_secs(60);
const DEVICE: &str = "urn:schemas-upnp-org:device:MediaServer:1";
const DIRECTORY: &str = "urn:schemas-upnp-org:service:ContentDirectory:1";
const CONNECTIONS: &str = "urn:schemas-upnp-org:service:ConnectionManager:1";
const SERVER: &str = concat!("Cathode/1 UPnP/1.0 ", env!("CARGO_PKG_NAME"));

struct Announcer {
    port: u16,
    stop: Arc<Notify>,
}

thread_local! {
    static ANNOUNCER: RefCell<Option<Announcer>> = const { RefCell::new(None) };
}

/// Tells the players about the server on this port, until stopped.
pub fn start(port: u16) -> Result<(), String> {
    if ANNOUNCER.with_borrow(|announcer| announcer.is_some()) {
        return Ok(());
    }
    uuid()?;
    let socket = listen().map_err(|e| format!("port {SSDP_PORT}: {e}"))?;
    let stop = Arc::new(Notify::new());
    let stopped = stop.clone();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("Failed to start tokio runtime");
        if let Err(error) = runtime.block_on(answer(socket, port, stopped)) {
            crate::log::warning!("Cannot answer the DLNA players: {error}");
        }
    });
    ANNOUNCER.set(Some(Announcer { port, stop }));
    Ok(())
}

/// Tells the players that the server is gone.
pub fn stop() {
    if let Some(announcer) = ANNOUNCER.take() {
        announcer.stop.notify_one();
        announce(announcer.port, "ssdp:byebye");
    }
}

/// What tells this server apart, made the first time it is needed.
pub fn uuid() -> Result<&'static str, String> {
    static UUID: OnceLock<String> = OnceLock::new();
    if let Some(uuid) = UUID.get() {
        return Ok(uuid);
    }
    let mut uuid = settings::get().media_server_id;
    if uuid.is_empty() {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).map_err(|e| e.to_string())?;
        bytes[6] = bytes[6] & 0x0f | 0x40;
        bytes[8] = bytes[8] & 0x3f | 0x80;
        let hex = media::hex(&bytes);
        uuid = format!(
            "{}-{}-{}-{}-{}",
            &hex[..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..]
        );
        settings::update(|settings| settings.media_server_id = uuid.clone())?;
    }
    Ok(UUID.get_or_init(|| uuid))
}

// Discovery

fn listen() -> std::io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};

    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    socket.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, SSDP_PORT)).into())?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

fn addresses() -> Vec<Ipv4Addr> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|interface| match interface.ip() {
            IpAddr::V4(address) if !address.is_loopback() => Some(address),
            _ => None,
        })
        .collect()
}

/// What can be searched for, with the unique name each goes by.
fn targets(uuid: &str) -> Vec<(String, String)> {
    let device = format!("uuid:{uuid}");
    let mut targets = vec![(device.clone(), device.clone())];
    for target in ["upnp:rootdevice", DEVICE, DIRECTORY, CONNECTIONS] {
        targets.push((target.to_string(), format!("{device}::{target}")));
    }
    targets
}

fn announce(port: u16, event: &str) {
    let Ok(uuid) = uuid() else {
        return;
    };
    for address in addresses() {
        let Ok(socket) = UdpSocket::bind((address, 0)) else {
            continue;
        };
        let _ = socket2::SockRef::from(&socket).set_multicast_if_v4(&address);
        for (target, name) in targets(uuid) {
            let message = format!(
                "NOTIFY * HTTP/1.1\r\nHOST: {GROUP}:{SSDP_PORT}\r\nCACHE-CONTROL: max-age=1800\r\n\
                 LOCATION: http://{address}:{port}/description.xml\r\nNT: {target}\r\n\
                 NTS: {event}\r\nSERVER: {SERVER}\r\nUSN: {name}\r\n\r\n"
            );
            let _ = socket.send_to(message.as_bytes(), SocketAddrV4::new(GROUP, SSDP_PORT));
        }
    }
}

/// What a player searches for, if the message is a search.
fn searched(message: &str) -> Option<&str> {
    let mut lines = message.lines();
    if !lines.next()?.starts_with("M-SEARCH ") {
        return None;
    }
    lines.find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("ST")
            .then_some(value.trim())
    })
}

async fn answer(socket: UdpSocket, port: u16, stop: Arc<Notify>) -> Result<(), String> {
    let uuid = uuid()?;
    let socket = tokio::net::UdpSocket::from_std(socket).map_err(|e| e.to_string())?;
    let mut announcing = tokio::time::interval(ANNOUNCE);
    let mut buffer = [0u8; 2048];
    loop {
        tokio::select! {
            _ = stop.notified() => return Ok(()),
            _ = announcing.tick() => {
                // Fails for the networks joined before, only the new ones matter.
                for address in addresses() {
                    let _ = socket.join_multicast_v4(GROUP, address);
                }
                announce(port, "ssdp:alive");
            }
            received = socket.recv_from(&mut buffer) => {
                let Ok((length, player)) = received else {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                };
                let message = String::from_utf8_lossy(&buffer[..length]);
                let (Some(wanted), Some(address)) =
                    (searched(&message), media::local_address(player.ip()))
                else {
                    continue;
                };
                for (target, name) in targets(uuid) {
                    if wanted != "ssdp:all" && wanted != target {
                        continue;
                    }
                    let message = format!(
                        "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=1800\r\nEXT:\r\n\
                         LOCATION: http://{address}:{port}/description.xml\r\n\
                         SERVER: {SERVER}\r\nST: {target}\r\nUSN: {name}\r\n\r\n"
                    );
                    let _ = socket.send_to(message.as_bytes(), player).await;
                }
            }
        }
    }
}

// Description

fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for letter in text.chars() {
        match letter {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            // XML can't have the other control characters at all.
            letter if letter.is_control() => escaped.push(' '),
            letter => escaped.push(letter),
        }
    }
    escaped
}

fn unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn xml(body: String) -> Response {
    let body = format!("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n{body}");
    (
        [(header::CONTENT_TYPE, "text/xml; charset=\"utf-8\"")],
        body,
    )
        .into_response()
}

pub fn name() -> String {
    let host = crate::remote::host_name();
    match crate::paths::profile() {
        Some(profile) => format!("Cathode ({host}, {profile})"),
        None => format!("Cathode ({host})"),
    }
}

pub async fn description() -> Response {
    let Ok(uuid) = uuid() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let mut services = String::new();
    for (service, name) in [
        (DIRECTORY, "ContentDirectory"),
        (CONNECTIONS, "ConnectionManager"),
    ] {
        let _ = write!(
            services,
            "<service><serviceType>{service}</serviceType>\
             <serviceId>urn:upnp-org:serviceId:{name}</serviceId>\
             <SCPDURL>/service/{name}.xml</SCPDURL><controlURL>/control/{name}</controlURL>\
             <eventSubURL>/events/{name}</eventSubURL></service>"
        );
    }
    xml(format!(
        "<root xmlns=\"urn:schemas-upnp-org:device-1-0\" xmlns:dlna=\"urn:schemas-dlna-org:device-1-0\">\
         <specVersion><major>1</major><minor>0</minor></specVersion><device>\
         <deviceType>{DEVICE}</deviceType><friendlyName>{}</friendlyName>\
         <manufacturer>Cathode</manufacturer><modelName>Cathode</modelName>\
         <modelNumber>1</modelNumber><UDN>uuid:{uuid}</UDN>\
         <dlna:X_DLNADOC>DMS-1.50</dlna:X_DLNADOC>\
         <iconList><icon><mimetype>image/png</mimetype><width>48</width><height>48</height>\
         <depth>8</depth><url>/icon.png</url></icon></iconList>\
         <serviceList>{services}</serviceList></device></root>",
        escape(&name())
    ))
}

type Argument = (&'static str, bool, &'static str);
type Action = (&'static str, &'static [Argument]);

/// The actions of a service: their arguments, whether they go in, and the variable of each.
const DIRECTORY_ACTIONS: &[Action] = &[
    (
        "Browse",
        &[
            ("ObjectID", true, "A_ARG_TYPE_ObjectID"),
            ("BrowseFlag", true, "A_ARG_TYPE_BrowseFlag"),
            ("Filter", true, "A_ARG_TYPE_Filter"),
            ("StartingIndex", true, "A_ARG_TYPE_Index"),
            ("RequestedCount", true, "A_ARG_TYPE_Count"),
            ("SortCriteria", true, "A_ARG_TYPE_SortCriteria"),
            ("Result", false, "A_ARG_TYPE_Result"),
            ("NumberReturned", false, "A_ARG_TYPE_Count"),
            ("TotalMatches", false, "A_ARG_TYPE_Count"),
            ("UpdateID", false, "A_ARG_TYPE_UpdateID"),
        ],
    ),
    (
        "Search",
        &[
            ("ContainerID", true, "A_ARG_TYPE_ObjectID"),
            ("SearchCriteria", true, "A_ARG_TYPE_SearchCriteria"),
            ("Filter", true, "A_ARG_TYPE_Filter"),
            ("StartingIndex", true, "A_ARG_TYPE_Index"),
            ("RequestedCount", true, "A_ARG_TYPE_Count"),
            ("SortCriteria", true, "A_ARG_TYPE_SortCriteria"),
            ("Result", false, "A_ARG_TYPE_Result"),
            ("NumberReturned", false, "A_ARG_TYPE_Count"),
            ("TotalMatches", false, "A_ARG_TYPE_Count"),
            ("UpdateID", false, "A_ARG_TYPE_UpdateID"),
        ],
    ),
    (
        "GetSearchCapabilities",
        &[("SearchCaps", false, "SearchCapabilities")],
    ),
    (
        "GetSortCapabilities",
        &[("SortCaps", false, "SortCapabilities")],
    ),
    ("GetSystemUpdateID", &[("Id", false, "SystemUpdateID")]),
];
const CONNECTION_ACTIONS: &[Action] = &[
    (
        "GetProtocolInfo",
        &[
            ("Source", false, "SourceProtocolInfo"),
            ("Sink", false, "SinkProtocolInfo"),
        ],
    ),
    (
        "GetCurrentConnectionIDs",
        &[("ConnectionIDs", false, "CurrentConnectionIDs")],
    ),
    (
        "GetCurrentConnectionInfo",
        &[
            ("ConnectionID", true, "A_ARG_TYPE_ConnectionID"),
            ("RcsID", false, "A_ARG_TYPE_RcsID"),
            ("AVTransportID", false, "A_ARG_TYPE_AVTransportID"),
            ("ProtocolInfo", false, "A_ARG_TYPE_ProtocolInfo"),
            (
                "PeerConnectionManager",
                false,
                "A_ARG_TYPE_ConnectionManager",
            ),
            ("PeerConnectionID", false, "A_ARG_TYPE_ConnectionID"),
            ("Direction", false, "A_ARG_TYPE_Direction"),
            ("Status", false, "A_ARG_TYPE_ConnectionStatus"),
        ],
    ),
];

pub async fn service(Path(name): Path<String>) -> Response {
    let actions = match name.as_str() {
        "ContentDirectory.xml" => DIRECTORY_ACTIONS,
        "ConnectionManager.xml" => CONNECTION_ACTIONS,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let mut list = String::new();
    let mut variables: Vec<&str> = Vec::new();
    for (action, arguments) in actions {
        let _ = write!(list, "<action><name>{action}</name><argumentList>");
        for (argument, goes_in, variable) in *arguments {
            let direction = if *goes_in { "in" } else { "out" };
            let _ = write!(
                list,
                "<argument><name>{argument}</name><direction>{direction}</direction>\
                 <relatedStateVariable>{variable}</relatedStateVariable></argument>"
            );
            if !variables.contains(variable) {
                variables.push(variable);
            }
        }
        list.push_str("</argumentList></action>");
    }
    let mut table = String::new();
    for variable in variables {
        let kind = match variable {
            "A_ARG_TYPE_Index" | "A_ARG_TYPE_Count" | "A_ARG_TYPE_UpdateID" | "SystemUpdateID" => {
                "ui4"
            }
            "A_ARG_TYPE_ConnectionID" | "A_ARG_TYPE_RcsID" | "A_ARG_TYPE_AVTransportID" => "i4",
            _ => "string",
        };
        let events = if matches!(
            variable,
            "SystemUpdateID" | "SourceProtocolInfo" | "SinkProtocolInfo" | "CurrentConnectionIDs"
        ) {
            "yes"
        } else {
            "no"
        };
        let allowed = match variable {
            "A_ARG_TYPE_BrowseFlag" => {
                "<allowedValueList><allowedValue>BrowseMetadata</allowedValue>\
                 <allowedValue>BrowseDirectChildren</allowedValue></allowedValueList>"
            }
            _ => "",
        };
        let _ = write!(
            table,
            "<stateVariable sendEvents=\"{events}\"><name>{variable}</name>\
             <dataType>{kind}</dataType>{allowed}</stateVariable>"
        );
    }
    xml(format!(
        "<scpd xmlns=\"urn:schemas-upnp-org:service-1-0\">\
         <specVersion><major>1</major><minor>0</minor></specVersion>\
         <actionList>{list}</actionList><serviceStateTable>{table}</serviceStateTable></scpd>"
    ))
}

/// Takes subscriptions, but never sends events: they would go to any address asked for.
pub async fn events(method: Method, headers: HeaderMap) -> Response {
    match method.as_str() {
        "SUBSCRIBE" => {
            let id = headers
                .get("sid")
                .and_then(|id| id.to_str().ok())
                .map(String::from)
                .or_else(|| Some(format!("uuid:{}", uuid().ok()?)))
                .unwrap_or_default();
            [("sid", id), ("timeout", "Second-1800".to_string())].into_response()
        }
        "UNSUBSCRIBE" => StatusCode::OK.into_response(),
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

// Listing

/// The text of the first element with this name, whatever its prefix or attributes.
fn element(body: &str, name: &str) -> Option<String> {
    let mut rest = body;
    while let Some(at) = rest.find('<') {
        rest = &rest[at + 1..];
        let end = rest.find('>')?;
        let tag = rest[..end].split_whitespace().next().unwrap_or_default();
        if tag.rsplit(':').next() == Some(name) {
            let text = &rest[end + 1..];
            return Some(unescape(text[..text.find('<')?].trim()));
        }
        rest = &rest[end + 1..];
    }
    None
}

/// An UPnP error code and what it says.
type Failure = (u32, &'static str);

fn failure(code: u32, description: &str) -> Response {
    let body = xml(format!(
        "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body><s:Fault>\
         <faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail>\
         <UPnPError xmlns=\"urn:schemas-upnp-org:control-1-0\"><errorCode>{code}</errorCode>\
         <errorDescription>{description}</errorDescription></UPnPError></detail>\
         </s:Fault></s:Body></s:Envelope>"
    ));
    (StatusCode::INTERNAL_SERVER_ERROR, body).into_response()
}

pub async fn control(Path(name): Path<String>, headers: HeaderMap, body: String) -> Response {
    let action = headers
        .get("soapaction")
        .and_then(|action| action.to_str().ok())
        .and_then(|action| action.trim_matches('"').split('#').nth(1))
        .unwrap_or_default();
    let host = headers
        .get(header::HOST)
        .and_then(|host| host.to_str().ok())
        .unwrap_or_default();
    let (service, answers) = match (name.as_str(), action) {
        ("ContentDirectory", "Browse") => match browse(&body, &format!("http://{host}")).await {
            Ok(answers) => (DIRECTORY, answers),
            Err((code, description)) => return failure(code, description),
        },
        ("ContentDirectory", "Search") => match search(&body, &format!("http://{host}")).await {
            Ok(answers) => (DIRECTORY, answers),
            Err((code, description)) => return failure(code, description),
        },
        ("ContentDirectory", "GetSearchCapabilities") => {
            let properties = "dc:title,dc:creator,upnp:artist,upnp:class";
            (DIRECTORY, vec![("SearchCaps", properties.to_string())])
        }
        ("ContentDirectory", "GetSortCapabilities") => {
            (DIRECTORY, vec![("SortCaps", String::new())])
        }
        ("ContentDirectory", "GetSystemUpdateID") => {
            let Some(listings) = catalog::recent().await else {
                return failure(501, "Action Failed");
            };
            (DIRECTORY, vec![("Id", version(&listings).to_string())])
        }
        ("ConnectionManager", "GetProtocolInfo") => {
            let source = [
                "video/mp4",
                "video/x-matroska",
                "video/webm",
                "video/quicktime",
                "video/x-msvideo",
            ]
            .map(|mime| format!("http-get:*:{mime}:*"))
            .join(",");
            (
                CONNECTIONS,
                vec![("Source", source), ("Sink", String::new())],
            )
        }
        ("ConnectionManager", "GetCurrentConnectionIDs") => {
            (CONNECTIONS, vec![("ConnectionIDs", "0".to_string())])
        }
        ("ConnectionManager", "GetCurrentConnectionInfo") => (
            CONNECTIONS,
            vec![
                ("RcsID", "-1".to_string()),
                ("AVTransportID", "-1".to_string()),
                ("ProtocolInfo", String::new()),
                ("PeerConnectionManager", String::new()),
                ("PeerConnectionID", "-1".to_string()),
                ("Direction", "Output".to_string()),
                ("Status", "OK".to_string()),
            ],
        ),
        _ => return failure(401, "Invalid Action"),
    };
    let mut values = String::new();
    for (name, value) in answers {
        let _ = write!(values, "<{name}>{}</{name}>", escape(&value));
    }
    xml(format!(
        "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body>\
         <u:{action}Response xmlns:u=\"{service}\">{values}</u:{action}Response>\
         </s:Body></s:Envelope>"
    ))
}

/// A number that changes along with what is listed.
fn version(listings: &[Listing]) -> u32 {
    let mut hasher = DefaultHasher::new();
    for listing in listings {
        for folder in &listing.folders {
            (&folder.id, &folder.title, folder.count).hash(&mut hasher);
        }
        for item in &listing.items {
            (&item.key, item.title()).hash(&mut hasher);
        }
    }
    hasher.finish() as u32
}

/// The part of the objects a player asks for, as it goes in the answer.
fn page(body: &str, total: usize, object: impl Fn(usize) -> String) -> Vec<(&'static str, String)> {
    let number = |name: &str| {
        element(body, name)
            .and_then(|number| number.parse::<usize>().ok())
            .unwrap_or(0)
    };
    let start = number("StartingIndex").min(total);
    let count = match number("RequestedCount") {
        0 => total - start,
        count => count.min(total - start),
    };
    let result = format!(
        "<DIDL-Lite xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\" \
         xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
         xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\" \
         xmlns:dlna=\"urn:schemas-dlna-org:metadata-1-0/\">{}</DIDL-Lite>",
        (start..start + count).map(object).collect::<String>()
    );
    vec![
        ("Result", result),
        ("NumberReturned", count.to_string()),
        ("TotalMatches", total.to_string()),
    ]
}

async fn browse(body: &str, base: &str) -> Result<Vec<(&'static str, String)>, Failure> {
    let id = element(body, "ObjectID").ok_or((402, "Invalid Args"))?;
    let metadata = element(body, "BrowseFlag").as_deref() == Some("BrowseMetadata");
    let (folder, key) = match id.split_once('/') {
        Some((folder, key)) => (folder, Some(key)),
        None => (id.as_str(), None),
    };
    let listing = catalog::listing(folder)
        .await
        .ok_or((501, "Action Failed"))?
        .ok_or((701, "No such object"))?;
    let mut answers = match (key, metadata) {
        (Some(key), _) => {
            let item = listing
                .items
                .iter()
                .find(|item| item.key == key)
                .ok_or((701, "No such object"))?;
            page(body, metadata as usize, |_| video_object(item, base))
        }
        (None, true) => page(body, 1, |_| folder_object(&listing.folder)),
        (None, false) => {
            let folders = listing.folders.len();
            page(body, folders + listing.items.len(), |index| {
                match listing.folders.get(index) {
                    Some(folder) => folder_object(folder),
                    None => video_object(&listing.items[index - folders], base),
                }
            })
        }
    };
    answers.push(("UpdateID", version(&[listing]).to_string()));
    Ok(answers)
}

/// The words looked for by criteria like `dc:title contains "cats"`, or `None` if they are for
/// something other than videos.
fn query(criteria: &str) -> Option<String> {
    let mut plain = String::new();
    let mut found: Vec<String> = Vec::new();
    let mut classes: Vec<String> = Vec::new();
    let mut letters = criteria.chars();
    while let Some(letter) = letters.next() {
        if letter != '"' {
            plain.push(letter);
            continue;
        }
        let mut value = String::new();
        while let Some(letter) = letters.next() {
            match letter {
                '"' => break,
                '\\' => value.extend(letters.next()),
                letter => value.push(letter),
            }
        }
        let mut before = plain
            .rsplit(|letter: char| letter.is_whitespace() || letter == '(')
            .filter(|word| !word.is_empty());
        let (operator, property) = (before.next(), before.next());
        match (property, operator) {
            (Some("upnp:class"), _) => classes.push(value),
            (Some("dc:title" | "dc:creator" | "upnp:artist"), Some("contains" | "="))
                if !found.contains(&value) =>
            {
                found.push(value)
            }
            _ => {}
        }
        plain.clear();
    }
    let videos = classes.is_empty()
        || classes.iter().any(|class| {
            class.starts_with("object.item.videoItem")
                || "object.item.videoItem".starts_with(class.as_str())
        });
    videos.then(|| found.join(" ").trim().to_string())
}

async fn search(body: &str, base: &str) -> Result<Vec<(&'static str, String)>, Failure> {
    let folder = element(body, "ContainerID").ok_or((402, "Invalid Args"))?;
    let criteria = element(body, "SearchCriteria").ok_or((402, "Invalid Args"))?;
    let items = match query(&criteria) {
        Some(query) => catalog::search(&folder, &query, true)
            .await
            .ok_or((501, "Action Failed"))?
            .ok_or((710, "No such container"))?,
        None => Vec::new(),
    };
    let mut answers = page(body, items.len(), |index| video_object(&items[index], base));
    answers.push(("UpdateID", "0".to_string()));
    Ok(answers)
}

fn folder_object(folder: &Folder) -> String {
    let count = folder
        .count
        .map(|count| format!(" childCount=\"{count}\""))
        .unwrap_or_default();
    format!(
        "<container id=\"{}\" parentID=\"{}\" restricted=\"1\" searchable=\"1\"{count}>\
         <dc:title>{}</dc:title><upnp:class>object.container.storageFolder</upnp:class>\
         </container>",
        folder.id,
        folder.parent,
        escape(&folder.title)
    )
}

fn clock(seconds: f64) -> String {
    let whole = seconds.max(0.0) as u64;
    format!(
        "{}:{:02}:{:02}.000",
        whole / 3600,
        whole / 60 % 60,
        whole % 60
    )
}

fn video_object(item: &Item, base: &str) -> String {
    let (folder, key, entry) = (&item.folder, &item.key, &item.entry);
    let mut object = format!(
        "<item id=\"{folder}/{key}\" parentID=\"{folder}\" restricted=\"1\"><dc:title>{}</dc:title>",
        escape(&item.title())
    );
    if !entry.channel.is_empty() {
        let channel = escape(&entry.channel);
        let _ = write!(
            object,
            "<dc:creator>{channel}</dc:creator><upnp:artist>{channel}</upnp:artist>"
        );
    }
    object.push_str("<upnp:class>object.item.videoItem</upnp:class>");
    if !entry.url.is_empty() {
        let _ = write!(
            object,
            "<upnp:albumArtURI>{base}/art/{folder}/{key}.jpg</upnp:albumArtURI>"
        );
    }
    let path = item.path.as_deref();
    let mime = path.map_or("video/mp4", media::mime);
    let _ = write!(object, "<res protocolInfo=\"http-get:*:{mime}:{FEATURES}\"");
    if let Some(Ok(metadata)) = path.map(std::fs::metadata) {
        let _ = write!(object, " size=\"{}\"", metadata.len());
    }
    if let Some(duration) = entry.duration {
        let _ = write!(object, " duration=\"{}\"", clock(duration));
    }
    let extension = path
        .and_then(|path| path.extension())
        .map_or("mp4".to_string(), |extension| {
            extension.to_string_lossy().to_lowercase()
        });
    let _ = write!(
        object,
        ">{base}/media/{folder}/{key}.{}</res>",
        escape(&extension)
    );
    for (language, _) in path.map_or(Vec::new(), crate::cache::caption_files) {
        let _ = write!(
            object,
            "<res protocolInfo=\"http-get:*:text/vtt:*\">{base}/captions/{folder}/{key}/{}.vtt</res>",
            escape(&language)
        );
    }
    object.push_str("</item>");
    object
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn searches_are_understood() {
        let search = "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nst: ssdp:all\r\n\r\n";
        assert_eq!(searched(search), Some("ssdp:all"));
        assert_eq!(searched("NOTIFY * HTTP/1.1\r\nST: ssdp:all\r\n\r\n"), None);
    }

    #[test]
    fn elements_are_found() {
        let body = "<s:Body><u:Browse xmlns:u=\"x\"><ObjectID dt=\"string\">a&amp;lt;b</ObjectID>\
                    <Filter/><BrowseFlag>BrowseMetadata</BrowseFlag></u:Browse></s:Body>";
        assert_eq!(element(body, "ObjectID").as_deref(), Some("a&lt;b"));
        assert_eq!(
            element(body, "BrowseFlag").as_deref(),
            Some("BrowseMetadata")
        );
        assert_eq!(element(body, "Missing"), None);
    }

    #[test]
    fn videos_are_listed() {
        let mut entry = crate::collections::local_entry(std::path::Path::new("/a/One & two.mp4"));
        entry.duration = Some(3661.0);
        let item = Item {
            folder: "queue".to_string(),
            key: "abc".to_string(),
            entry,
            path: Some("/a/One & two.mp4".into()),
            marked: true,
        };
        let listed = video_object(&item, "http://1.2.3.4:5");
        assert!(listed.contains("<dc:title>&lt;cached&gt; One &amp; two</dc:title>"));
        assert!(listed.contains("duration=\"1:01:01.000\""));
        assert!(listed.contains(">http://1.2.3.4:5/media/queue/abc.mp4</res>"));
    }

    #[test]
    fn only_the_page_asked_for_is_given() {
        let body = "<StartingIndex>2</StartingIndex><RequestedCount>5</RequestedCount>";
        let page = page(body, 4, |index| index.to_string());
        assert!(page[0].1.contains(">23</DIDL-Lite>"));
        assert_eq!((page[1].1.as_str(), page[2].1.as_str()), ("2", "4"));
    }

    #[test]
    fn criteria_are_understood() {
        let video = r#"upnp:class derivedfrom "object.item.videoItem" and "#;
        let words = |rest: &str| query(&format!("{video}{rest}"));
        assert_eq!(
            words(r#"(dc:title contains "a \"b\"" or upnp:artist contains "c")"#).as_deref(),
            Some(r#"a "b" c"#)
        );
        assert_eq!(
            words(r#"(dc:title contains "a" or dc:creator contains "a")"#).as_deref(),
            Some("a")
        );
        assert_eq!(query("*").as_deref(), Some(""));
        assert_eq!(query(r#"upnp:class = "object.item.audioItem""#), None);
    }
}
