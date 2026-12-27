//! Controlling Cathode from a phone. With the remote turned on, Cathode answers over iroh to
//! hyperb browsers, which show the page of `remote_app`. Only paired phones get the page, known by
//! the key they connect with. A phone pairs with the address of the QR code,
//! `hyperb://<endpoint id>/#k=<code>`, whose code comes in the params of its `hello`. A code
//! pairs one phone and is never kept: a new one is made when it is used and each time the server
//! starts, so only the keys of the phones are saved.
//!
//! The server lives on a thread of its own, the player and the queue on the main one. Commands go
//! over to the main thread, and the state of the player comes back as a snapshot that is sent to
//! the phones that are connected.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hypereffect::{LineBuffer, Metadata, Outbox, RendererMessage};
use iroh::endpoint::{Accepting, IncomingAddr, RecvStream, presets};
use iroh::{Endpoint, SecretKey};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::sync::{Notify, watch};

use crate::allowed;
use crate::fetch::{Entry, Request, Response, SearchFilter, SearchSort, Source};
use crate::nav;
use crate::profile;
use crate::remote_app::RemoteApp;
use crate::subscriptions;

/// The prefix of the ALPN of hyperb sessions over iroh.
const ALPN: &str = "hyperb/0";
/// The keys of the listings that are searches of the phone, so `nav` leaves them alone.
const KEY_PREFIX: &str = "remote:";
/// The icon of the app at 48px, a PNG of 255 colors made from the SVG, for the metadata.
pub const ICON: &str = "data:image/png;base64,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";
/// How many results a search sends back.
const RESULTS: usize = 10;
/// How many results a search of what the restricted mode allows sends back.
const ALLOWED_RESULTS: usize = 50;
/// Results to remember, for the phone to add them to the queue.
const REMEMBERED: usize = 200;
/// How long a phone has to say hello before it is let go.
const HELLO_WAIT: Duration = Duration::from_secs(10);

/// What the player and the queue are up to.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Status {
    /// The id of the video in the player.
    pub playing: Option<String>,
    pub title: String,
    pub channel: String,
    pub paused: bool,
    pub position: f64,
    pub duration: f64,
    pub queue: Vec<QueueRow>,
    /// The latest videos of the subscriptions, none in the restricted mode.
    pub feed: Vec<Hit>,
    /// The volume from 0 to 1.
    pub volume: f64,
    pub speed: f64,
    /// The height wanted for the video, `0` being the best there is.
    pub size: u32,
    /// The caption tracks of the video, by id and name.
    pub captions: Vec<(i64, String)>,
    /// The id of the caption track shown, `-1` when there is none.
    pub caption: i64,
    /// The chapters of the video, by title and start.
    pub chapters: Vec<(String, f64)>,
    /// Whether the restricted mode is on.
    pub restricted: bool,
    /// Whether a password guards the restricted mode.
    pub locked: bool,
    /// Whether the ultra strict mode is set, which leaves the volume and the queue to the remote
    /// while the restricted mode is on.
    pub ultra_strict: bool,
    /// Whether the restricted mode controls are shown.
    pub show_restricted_controls: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct QueueRow {
    pub id: String,
    pub title: String,
    pub channel: String,
    pub state: &'static str,
}

/// A search result, as the phone sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub id: String,
    pub title: String,
    /// The channel, the length and so on.
    pub details: String,
}

/// What a phone is told besides the status.
pub enum Reply {
    /// The results of a search.
    Results(Result<Vec<Hit>, String>),
    /// More results of the search of what the restricted mode allows numbered `search`, and
    /// whether that was all of them.
    Allowed {
        search: u64,
        hits: Vec<Hit>,
        done: bool,
    },
    /// Something the phone asked could not be done.
    Failed(String),
}

pub enum Command {
    /// Resumes when paused, pauses otherwise.
    Toggle,
    Stop,
    Jump(String),
    /// Adds a video of the last searches to the queue.
    Add(String),
    /// Takes a video out of the queue.
    Remove(String),
    /// Moves a video of the queue a place up, `-1`, or down, `1`.
    Shift(String, i32),
    Search {
        query: String,
        reply: UnboundedSender<Reply>,
    },
    /// Searches what the restricted mode allows. `search` is echoed back in the replies.
    SearchAllowed {
        query: String,
        search: u64,
        reply: UnboundedSender<Reply>,
    },
    /// The volume from 0 to 1.
    Volume(f64),
    /// Turns the volume up or down by this much, from -1 to 1.
    VolumeBy(f64),
    Speed(f64),
    /// The height of the video, `0` being the best there is.
    Size(u32),
    /// Shows a caption track, `-1` for none.
    Caption(i64),
    /// Plays a chapter of the video, by its index.
    Chapter(usize),
    /// Turns the restricted mode on or off.
    SetRestricted {
        on: bool,
        password: String,
        reply: UnboundedSender<Reply>,
    },
    /// Sets the ultra strict mode or unsets it.
    SetUltraStrict {
        on: bool,
        password: String,
        reply: UnboundedSender<Reply>,
    },
    /// Sends the status again, a phone just connected.
    Refresh,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Config {
    enabled: bool,
    /// The secret key of the iroh endpoint, in hex. Its public key is the address of Cathode.
    secret: String,
    /// The phones let in.
    devices: Vec<Device>,
}

/// A paired phone.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Device {
    /// The public key the phone connects with, in hex.
    pub key: String,
    /// When it paired, in seconds since the epoch.
    pub paired: i64,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn random_hex(length: usize) -> String {
    let mut bytes = vec![0u8; length];
    getrandom::fill(&mut bytes).expect("system random number generator");
    hex(&bytes)
}

fn unhex(text: &str) -> Option<[u8; 32]> {
    let mut bytes = [0u8; 32];
    if text.len() != 64 {
        return None;
    }
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(text.get(index * 2..index * 2 + 2)?, 16).ok()?;
    }
    Some(bytes)
}

impl Config {
    fn path() -> PathBuf {
        crate::paths::config().join("remote.json")
    }

    fn load() -> Self {
        let mut config: Config = std::fs::read(Self::path())
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        if unhex(&config.secret).is_none() {
            config.secret = hex(&SecretKey::generate().to_bytes());
            config.save();
        }
        config
    }

    /// The file holds the keys, only the user gets to read it.
    fn save(&self) {
        let path = Self::path();
        let result = (|| -> std::io::Result<()> {
            std::fs::create_dir_all(path.parent().unwrap())?;
            let temporary = path.with_extension("json.tmp");
            std::fs::write(&temporary, serde_json::to_vec_pretty(self)?)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600))?;
            }
            std::fs::rename(temporary, &path)
        })();
        if let Err(error) = result {
            crate::log::info!("could not write {}: {error}", path.display());
        }
    }

    fn secret_key(&self) -> SecretKey {
        SecretKey::from_bytes(&unhex(&self.secret).expect("checked on load"))
    }

    fn keys(&self) -> HashSet<String> {
        self.devices
            .iter()
            .map(|device| device.key.clone())
            .collect()
    }
}

/// What the server threads and the main one both reach.
struct Shared {
    /// The code of the address in the QR code, good for pairing one phone.
    code: Mutex<String>,
    /// The keys of the paired phones. A phone is let go as soon as its key is taken out.
    devices: watch::Sender<HashSet<String>>,
    status: watch::Sender<Status>,
    /// How many phones are connected.
    sessions: AtomicUsize,
    stop: Notify,
}

struct Pending {
    reply: UnboundedSender<Reply>,
    hits: Vec<Hit>,
}

impl Pending {
    fn finish(self, result: Result<Vec<Hit>, String>) {
        let _ = self.reply.send(Reply::Results(result));
    }
}

#[derive(Default)]
struct Local {
    config: Option<Config>,
    shared: Option<Arc<Shared>>,
    searches: HashMap<String, Pending>,
    searched: u64,
    /// The search of what the restricted mode allows running for each phone, by the sender of its
    /// replies.
    allowed: Vec<(UnboundedSender<Reply>, u64)>,
    /// The videos of the latest searches by id, in the order they came.
    found: HashMap<String, Entry>,
    found_order: Vec<String>,
}

thread_local! {
    static LOCAL: RefCell<Local> = RefCell::new(Local::default());
}

fn with<R>(f: impl FnOnce(&mut Local) -> R) -> R {
    LOCAL.with(|local| f(&mut local.borrow_mut()))
}

/// Starts the server if the remote is turned on, and keeps the phones up to date.
pub fn init() {
    with(|local| local.config = Some(Config::load()));
    if enabled() {
        start();
    }
    crate::app::every(Duration::from_secs(1), || {
        push_status();
        false
    });
}

pub fn enabled() -> bool {
    with(|local| local.config.as_ref().is_some_and(|config| config.enabled))
}

pub fn set_enabled(enabled: bool) {
    with(|local| {
        if let Some(config) = &mut local.config {
            config.enabled = enabled;
            config.save();
        }
    });
    if enabled {
        start();
    } else {
        stop();
    }
}

/// The address that pairs a phone, for the QR code. Empty while the remote is off.
pub fn address() -> String {
    with(|local| {
        let (Some(config), Some(shared)) = (&local.config, &local.shared) else {
            return String::new();
        };
        let code = shared.code.lock().unwrap();
        format!("hyperb://{}/#k={code}", config.secret_key().public())
    })
}

/// The paired phones, the latest last.
pub fn devices() -> Vec<Device> {
    with(|local| {
        local
            .config
            .as_ref()
            .map(|config| config.devices.clone())
            .unwrap_or_default()
    })
}

/// Forgets a phone, and lets it go if it is connected.
pub fn unpair(key: &str) {
    with(|local| {
        if let Some(config) = &mut local.config {
            config.devices.retain(|device| device.key != key);
            config.save();
        }
        if let Some(shared) = &local.shared {
            shared.devices.send_modify(|keys| {
                keys.remove(key);
            });
        }
    });
}

/// Saves a phone that just paired, on the main thread.
fn paired(key: String) {
    with(|local| {
        let Some(config) = &mut local.config else {
            return;
        };
        if !config.devices.iter().any(|device| device.key == key) {
            config.devices.push(Device {
                key,
                paired: crate::clock::now(),
            });
            config.save();
        }
    });
}

fn start() {
    if with(|local| local.shared.is_some()) {
        return;
    }
    let (secret, keys) = with(|local| {
        let config = local.config.as_ref().expect("initialized");
        (config.secret_key(), config.keys())
    });
    let shared = Arc::new(Shared {
        code: Mutex::new(random_hex(16)),
        devices: watch::channel(keys).0,
        status: watch::channel(Status::default()).0,
        sessions: AtomicUsize::new(0),
        stop: Notify::new(),
    });
    with(|local| local.shared = Some(shared.clone()));
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("Failed to start tokio runtime");
        runtime.block_on(serve(secret, shared));
    });
}

fn stop() {
    if let Some(shared) = with(|local| local.shared.take()) {
        shared.stop.notify_one();
    }
}

/// Sends the status to the phones, if there are any and it changed.
fn push_status() {
    let Some(shared) = with(|local| local.shared.clone()) else {
        return;
    };
    if shared.sessions.load(Ordering::Relaxed) == 0 {
        return;
    }
    let mut status = nav::remote_status();
    status.position = status.position.floor();
    shared.status.send_if_modified(|old| {
        let changed = *old != status;
        if changed {
            *old = status;
        }
        changed
    });
}

/// Does what a phone asked, from any thread.
pub fn command(command: Command) {
    crate::app::invoke(move || run(command));
}

fn run(command: Command) {
    match command {
        Command::Toggle => nav::remote_toggle(),
        Command::Stop => nav::stop_player(),
        Command::Jump(id) => nav::queue_play(&id),
        Command::Add(id) => {
            let found = with(|local| local.found.get(&id).cloned()).or_else(|| {
                subscriptions::feed()
                    .into_iter()
                    .find(|entry| entry.id == id && !crate::muted::hides(entry))
            });
            if let Some(entry) = found {
                nav::remote_queue_add(entry);
            }
        }
        Command::Remove(id) => nav::remote_queue_remove(&id),
        Command::Shift(id, direction) => nav::remote_queue_shift(&id, direction),
        Command::Volume(volume) => nav::remote_volume(volume),
        Command::VolumeBy(change) => nav::remote_volume_by(change),
        Command::Speed(speed) => nav::remote_speed(speed),
        Command::Size(height) => nav::set_size(height),
        Command::Caption(id) => nav::remote_caption(id),
        Command::Chapter(index) => nav::play_playing_chapter(index),
        Command::SetRestricted {
            on,
            password,
            reply,
        } => {
            if profile::has_password() && !profile::check_password(&password) {
                let _ = reply.send(Reply::Failed("Wrong password".into()));
            } else if on != profile::restricted() {
                nav::set_restricted(on);
            }
        }
        Command::SetUltraStrict {
            on,
            password,
            reply,
        } => {
            if profile::has_password() && !profile::check_password(&password) {
                let _ = reply.send(Reply::Failed("Wrong password".into()));
            } else if on != profile::ultra_strict_set() {
                match profile::update(|profile| profile.ultra_strict = on) {
                    Ok(()) => nav::ultra_strict_changed(),
                    Err(error) => {
                        let _ = reply.send(Reply::Failed(format!(
                            "Could not save the restricted mode: {error}"
                        )));
                    }
                }
            }
        }
        Command::Search { query, reply } => {
            let key = with(|local| {
                local.searched += 1;
                let key = format!("{KEY_PREFIX}{}", local.searched);
                local.searches.insert(
                    key.clone(),
                    Pending {
                        reply,
                        hits: Vec::new(),
                    },
                );
                key
            });
            nav::send(Request::Listing {
                key,
                source: Source::Search {
                    query,
                    sort: SearchSort::Relevance,
                    filter: SearchFilter::None,
                },
            });
        }
        Command::SearchAllowed {
            query,
            search,
            reply,
        } => {
            // A phone sees the results of its latest search only.
            let before: Vec<u64> = with(|local| {
                let (same, others) = std::mem::take(&mut local.allowed)
                    .into_iter()
                    .partition(|(sender, _)| sender.same_channel(&reply));
                local.allowed = others;
                same.into_iter().map(|(_, id)| id).collect::<Vec<_>>()
            });
            for id in before {
                allowed::cancel(id);
            }
            let sender = reply.clone();
            let mut sent = 0;
            let id = allowed::start(
                &query,
                Box::new(move |entries, done| {
                    if sent >= ALLOWED_RESULTS {
                        return;
                    }
                    let hits: Vec<Hit> = with(|local| {
                        entries
                            .into_iter()
                            .filter(|entry| !crate::muted::hides(entry))
                            .take(ALLOWED_RESULTS - sent)
                            .map(|entry| {
                                let hit = hit(&entry);
                                remember(local, entry);
                                hit
                            })
                            .collect()
                    });
                    sent += hits.len();
                    let _ = sender.send(Reply::Allowed {
                        search,
                        hits,
                        done: done || sent >= ALLOWED_RESULTS,
                    });
                }),
            );
            with(|local| local.allowed.push((reply, id)));
        }
        Command::Refresh => {}
    }
    push_status();
}

/// A video as the phone sees it.
pub fn hit(entry: &Entry) -> Hit {
    let mut details = nav::details(entry);
    if !entry.channel.is_empty() {
        details = if details.is_empty() {
            entry.channel.clone()
        } else {
            format!("{}  ·  {details}", entry.channel)
        };
    }
    Hit {
        id: entry.id.clone(),
        title: entry.title.clone(),
        details,
    }
}

/// Keeps a video the phone was shown, for it to add it to the queue.
fn remember(local: &mut Local, entry: Entry) {
    if local
        .found
        .insert(entry.id.clone(), entry.clone())
        .is_none()
    {
        local.found_order.push(entry.id);
    }
    while local.found_order.len() > REMEMBERED {
        let old = local.found_order.remove(0);
        local.found.remove(&old);
    }
}

/// Takes the responses to the searches of the phones, hands back the others.
pub fn intercept(response: Response) -> Option<Response> {
    let key = match &response {
        Response::Entries { key, .. }
        | Response::Channels { key, .. }
        | Response::ListingDone { key, .. } => key,
        _ => return Some(response),
    };
    if !key.starts_with(KEY_PREFIX) {
        return Some(response);
    }
    match response {
        Response::Entries { key, entries } => with(|local| {
            let Some(pending) = local.searches.get_mut(&key) else {
                return;
            };
            let mut shown = Vec::new();
            for entry in entries {
                if pending.hits.len() >= RESULTS {
                    break;
                }
                if !nav::video_allowed(&entry)
                    || crate::muted::hides(&entry)
                    || pending.hits.iter().any(|hit| hit.id == entry.id)
                {
                    continue;
                }
                pending.hits.push(hit(&entry));
                shown.push(entry);
            }
            for entry in shown {
                remember(local, entry);
            }
            if local.searches[&key].hits.len() >= RESULTS {
                let pending = local.searches.remove(&key).unwrap();
                let hits = pending.hits.clone();
                pending.finish(Ok(hits));
            }
        }),
        Response::ListingDone { key, error } => with(|local| {
            if let Some(pending) = local.searches.remove(&key) {
                let result = match error {
                    Some(error) if pending.hits.is_empty() => Err(error),
                    _ => Ok(pending.hits.clone()),
                };
                pending.finish(result);
            }
        }),
        _ => {}
    }
    None
}

async fn serve(secret: SecretKey, shared: Arc<Shared>) {
    let endpoint = match Endpoint::builder(presets::N0)
        .secret_key(secret)
        .alpns(vec![ALPN.as_bytes().to_vec()])
        .bind()
        .await
    {
        Ok(endpoint) => endpoint,
        Err(error) => {
            crate::log::info!("the remote is not listening: {error}");
            return;
        }
    };
    crate::log::info!("the remote is listening as {}", endpoint.id());
    let mut strays = HashSet::new();
    loop {
        tokio::select! {
            _ = shared.stop.notified() => break,
            incoming = endpoint.accept() => match incoming {
                Some(incoming) => {
                    let source = match incoming.remote_addr() {
                        IncomingAddr::Ip(address) => address.ip().to_string(),
                        IncomingAddr::Relay { endpoint_id, .. } => endpoint_id.to_string(),
                        other => format!("{other:?}"),
                    };
                    let accepting = match incoming.accept() {
                        Ok(accepting) => accepting,
                        Err(error) => {
                            if strays.insert(source.clone()) {
                                crate::log::info!("ignoring stray packets from {source}: {error}");
                            }
                            continue;
                        }
                    };
                    let shared = shared.clone();
                    tokio::spawn(async move {
                        if let Err(error) = session(accepting, shared).await {
                            crate::log::info!("remote session from {source}: {error}");
                        }
                    });
                }
                None => break,
            },
        }
    }
    endpoint.close().await;
}

/// Counts a connected phone.
struct Connected(Arc<Shared>);

impl Connected {
    fn new(shared: Arc<Shared>) -> Self {
        shared.sessions.fetch_add(1, Ordering::Relaxed);
        command(Command::Refresh);
        Self(shared)
    }
}

impl Drop for Connected {
    fn drop(&mut self) {
        self.0.sessions.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Lets a phone in if it is paired, or pairs it if it has the code, which can't be used again.
fn admit(shared: &Shared, key: &str, params: &BTreeMap<String, String>) -> bool {
    if shared.devices.borrow().contains(key) {
        return true;
    }
    let mut code = shared.code.lock().unwrap();
    if params.get("k") != Some(&*code) {
        return false;
    }
    *code = random_hex(16);
    drop(code);
    shared.devices.send_modify(|keys| {
        keys.insert(key.to_owned());
    });
    let key = key.to_owned();
    crate::app::invoke(move || paired(key));
    true
}

/// Reads up to the `hello`, for its params and the lines that came after it.
async fn hello(
    recv: &mut RecvStream,
    input: &mut LineBuffer,
) -> Result<(BTreeMap<String, String>, Vec<String>), String> {
    let mut buffer = [0u8; 4096];
    loop {
        let count = recv
            .read(&mut buffer)
            .await
            .map_err(|e| e.to_string())?
            .ok_or("closed before the hello")?;
        let mut lines = input.push(&buffer[..count]).into_iter();
        while let Some(line) = lines.next() {
            if let Ok(RendererMessage::Hello { params }) = RendererMessage::parse(&line) {
                return Ok((params, lines.collect()));
            }
        }
    }
}

async fn session(accepting: Accepting, shared: Arc<Shared>) -> Result<(), String> {
    let connection = accepting.await.map_err(|e| e.to_string())?;
    let key = connection.remote_id().to_string();
    let (mut send, mut recv) = connection.accept_bi().await.map_err(|e| e.to_string())?;
    let mut input = LineBuffer::new();
    let (params, rest) = tokio::time::timeout(HELLO_WAIT, hello(&mut recv, &mut input))
        .await
        .map_err(|_| "no hello")??;
    let mut out = Outbox::new();
    out.metadata(
        Metadata::new()
            .name(format!("Cathode ({})", host_name()))
            .icon(ICON),
    );
    if !admit(&shared, &key, &params) {
        crate::log::info!("a phone that is not paired was turned away: {key}");
        RemoteApp::unpaired(&mut out);
        let _ = send.write_all(out.take().as_bytes()).await;
        let _ = send.finish();
        // Gives the page the time to get there before the connection goes.
        let _ = tokio::time::timeout(HELLO_WAIT, send.stopped()).await;
        return Ok(());
    }
    crate::log::info!("a phone connected: {key}");
    let _connected = Connected::new(shared.clone());

    let (replies, mut results) = unbounded_channel();
    let mut app = RemoteApp::new(replies);
    let mut statuses = shared.status.subscribe();
    let mut devices = shared.devices.subscribe();
    let status = statuses.borrow_and_update().clone();
    app.hello(&mut out, &status);
    let mut lines = rest;
    let mut buffer = [0u8; 16 * 1024];
    loop {
        for line in lines.drain(..) {
            if let Ok(RendererMessage::Action(action)) = RendererMessage::parse(&line) {
                app.action(&mut out, &action);
            }
        }
        let text = out.take();
        if !text.is_empty() {
            send.write_all(text.as_bytes())
                .await
                .map_err(|e| e.to_string())?;
        }
        tokio::select! {
            read = recv.read(&mut buffer) => {
                let Ok(Some(count)) = read else { break };
                lines = input.push(&buffer[..count]);
            }
            Ok(()) = statuses.changed() => {
                let status = statuses.borrow_and_update().clone();
                app.status(&mut out, &status);
            }
            Ok(()) = devices.changed() => {
                if !devices.borrow_and_update().contains(&key) {
                    crate::log::info!("a phone was unpaired: {key}");
                    connection.close(0u32.into(), b"unpaired");
                    return Ok(());
                }
            }
            Some(reply) = results.recv() => app.reply(&mut out, reply),
        }
    }
    let _ = send.finish();
    Ok(())
}

/// The QR code of the address, black on white with the quiet zone it needs.
pub fn qr_code(text: &str) -> Option<rune::Pixels> {
    use qrcode::{Color, QrCode};

    const SCALE: usize = 8;
    const QUIET: usize = 4;
    let code = QrCode::new(text).ok()?;
    let width = code.width();
    let side = (width + 2 * QUIET) * SCALE;
    let colors = code.to_colors();
    let mut pixels = vec![255u8; side * side * 4];
    for y in 0..side {
        for x in 0..side {
            let (mx, my) = (x / SCALE, y / SCALE);
            let dark = mx >= QUIET
                && my >= QUIET
                && mx < QUIET + width
                && my < QUIET + width
                && colors[(my - QUIET) * width + (mx - QUIET)] == Color::Dark;
            if dark {
                let at = (y * side + x) * 4;
                pixels[at..at + 3].fill(0);
            }
        }
    }
    Some(rune::Pixels::from_rgba(side as u32, side as u32, pixels))
}

pub fn host_name() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .unwrap_or_else(|| "desktop".to_string())
}
