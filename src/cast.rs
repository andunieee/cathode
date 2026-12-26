//! Plays videos on a Chromecast, which fetches them from `media`. The devices are found with mDNS,
//! and told what to do with JSON messages wrapped in protobuf, over TLS.
//!
//! A session has a thread of its own. The player sends it commands, and reads what it keeps in
//! `Status`.

use std::cell::RefCell;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use mdns_sd::{ResolvedService, ServiceDaemon, ServiceEvent};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio_rustls::TlsConnector;

use crate::fetch::Entry;
use crate::player::CaptionTrack;
use crate::{app, cache, media, nav};

const SERVICE: &str = "_googlecast._tcp.local.";
/// The player every Chromecast can run.
const RECEIVER_APP: &str = "CC1AD845";
const SENDER: &str = "sender-0";
const PLATFORM: &str = "receiver-0";

const CONNECTION: &str = "urn:x-cast:com.google.cast.tp.connection";
const HEARTBEAT: &str = "urn:x-cast:com.google.cast.tp.heartbeat";
const RECEIVER: &str = "urn:x-cast:com.google.cast.receiver";
const MEDIA: &str = "urn:x-cast:com.google.cast.media";

const CONNECT_WAIT: Duration = Duration::from_secs(10);
const BEAT: Duration = Duration::from_secs(5);
/// How long a device can stay silent before it is given up on.
const SILENCE: Duration = Duration::from_secs(20);
/// The number of the request that launches the receiver app, the first one.
const LAUNCH: u64 = 1;
const LARGEST_MESSAGE: usize = 1024 * 1024;
/// The speeds a Chromecast can play at.
const SPEEDS: std::ops::RangeInclusive<f64> = 0.5..=2.0;

// Discovery

#[derive(Debug, Clone, PartialEq)]
pub struct Device {
    /// The name in mDNS, which is unique.
    pub id: String,
    pub name: String,
    pub address: SocketAddr,
}

thread_local! {
    static DEVICES: RefCell<Vec<Device>> = const { RefCell::new(Vec::new()) };
    static DAEMON: RefCell<Option<ServiceDaemon>> = const { RefCell::new(None) };
}

pub fn devices() -> Vec<Device> {
    DEVICES.with_borrow(Clone::clone)
}

/// Starts looking for devices, which goes on until the app closes.
pub fn discover() {
    if DAEMON.with_borrow(|daemon| daemon.is_some()) {
        return;
    }
    let started = ServiceDaemon::new().and_then(|daemon| Ok((daemon.browse(SERVICE)?, daemon)));
    let (events, daemon) = match started {
        Ok(started) => started,
        Err(error) => {
            nav::toast(&format!("Could not look for Chromecasts: {error}"));
            return;
        }
    };
    DAEMON.set(Some(daemon));
    std::thread::spawn(move || {
        while let Ok(event) = events.recv() {
            match event {
                ServiceEvent::ServiceResolved(service) => {
                    if let Some(device) = device(&service) {
                        app::invoke(move || found(device));
                    }
                }
                ServiceEvent::ServiceRemoved(_, id) => app::invoke(move || {
                    DEVICES.with_borrow_mut(|devices| devices.retain(|device| device.id != id))
                }),
                _ => {}
            }
        }
    });
}

fn device(service: &ResolvedService) -> Option<Device> {
    // The first bit of what it can do is showing video.
    let capabilities = service.get_property_val_str("ca");
    if capabilities
        .and_then(|bits| bits.parse::<u32>().ok())
        .is_some_and(|bits| bits & 1 == 0)
    {
        return None;
    }
    let address = service.get_addresses_v4().into_iter().min()?;
    let name = service
        .get_property_val_str("fn")
        .filter(|name| !name.is_empty())
        .unwrap_or("Chromecast");
    Some(Device {
        id: service.fullname.clone(),
        name: name.to_string(),
        address: SocketAddr::new(IpAddr::V4(address), service.port),
    })
}

fn found(device: Device) {
    DEVICES.with_borrow_mut(|devices| {
        devices.retain(|other| other.id != device.id);
        devices.push(device);
        devices.sort_by_key(|device| device.name.to_lowercase());
    });
}

// Session

enum Command {
    Load { load: u64, media: Value },
    Pause(bool),
    Seek(f64),
    Speed(f64),
    Caption(Option<i64>),
    Volume(f64),
    Mute(bool),
    Unload,
}

/// What the device is playing, as far as it is known.
#[derive(Debug)]
struct Status {
    connected: bool,
    /// Counts the videos loaded, so that what is said about the ones before is ignored.
    load: u64,
    paused: bool,
    /// Whether the position moves, which it does not while paused or buffering.
    moving: bool,
    position: f64,
    /// When it was at that position.
    at: Instant,
    duration: f64,
    speed: f64,
    ended: bool,
    muted: bool,
    /// The languages of the caption tracks, whose ids count from 1.
    languages: Vec<String>,
    caption: Option<i64>,
}

impl Status {
    fn new() -> Self {
        Self {
            connected: false,
            load: 0,
            paused: false,
            moving: false,
            position: 0.0,
            at: Instant::now(),
            duration: 0.0,
            speed: 1.0,
            ended: false,
            muted: false,
            languages: Vec::new(),
            caption: None,
        }
    }

    fn now(&self) -> f64 {
        let mut position = self.position;
        if self.moving {
            position += self.at.elapsed().as_secs_f64() * self.speed;
        }
        if self.duration > 0.0 {
            position = position.min(self.duration);
        }
        position
    }

    fn move_to(&mut self, position: f64) {
        self.position = position;
        self.at = Instant::now();
    }
}

pub struct Session {
    /// Tells apart the sessions, as one may end after the next has started.
    pub id: u64,
    pub name: String,
    address: IpAddr,
    commands: UnboundedSender<Command>,
    status: Arc<Mutex<Status>>,
    thread: std::thread::JoinHandle<()>,
}

impl Session {
    /// Connects to a device. `nav::cast_ended` is called if that fails or once it is over.
    pub fn start(device: &Device) -> Self {
        static LAST: AtomicU64 = AtomicU64::new(0);

        let id = LAST.fetch_add(1, Ordering::Relaxed) + 1;
        let status = Arc::new(Mutex::new(Status::new()));
        let (commands, received) = unbounded_channel();
        let (address, shared) = (device.address, status.clone());
        crate::log::info!("casting to {} at {address}", device.name);
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("Failed to start tokio runtime");
            if let Err(error) = runtime.block_on(run(id, address, received, &shared)) {
                crate::log::info!("the cast ended: {error}");
                app::invoke(move || nav::cast_ended(id, &error));
            }
        });
        Self {
            id,
            name: device.name.clone(),
            address: address.ip(),
            commands,
            status,
            thread,
        }
    }

    fn status(&self) -> MutexGuard<'_, Status> {
        self.status.lock().unwrap()
    }

    fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }

    pub fn is_connected(&self) -> bool {
        self.status().connected
    }

    /// Plays a file, with the caption track of one of these languages if captions are given.
    pub fn load(
        &self,
        entry: &Entry,
        file: &Path,
        captions: Option<&str>,
        speed: f64,
    ) -> Result<(), String> {
        let base = media::serve_cast(file, self.address)?;
        let languages: Vec<String> = cache::caption_files(file)
            .into_iter()
            .map(|(language, _)| language)
            .collect();
        let tracks: Vec<Value> = languages
            .iter()
            .enumerate()
            .map(|(index, language)| {
                json!({
                    "trackId": index + 1,
                    "type": "TEXT",
                    "subtype": "SUBTITLES",
                    "trackContentId": format!("{base}/{language}.vtt"),
                    "trackContentType": "text/vtt",
                    "name": crate::format::language_name(language),
                    "language": language,
                })
            })
            .collect();
        let caption = captions.and_then(|wanted| pick_caption(&languages, wanted));
        let mut metadata = json!({
            "metadataType": 0,
            "title": entry.title,
            "subtitle": entry.channel,
        });
        if let Some(picture) = crate::fetch::thumbnail_url(&entry.id) {
            metadata["images"] = json!([{ "url": picture }]);
        }
        let mime = media::mime(file);
        let media = json!({
            "type": "LOAD",
            "autoplay": true,
            "currentTime": 0,
            "activeTrackIds": caption.into_iter().collect::<Vec<i64>>(),
            "media": {
                "contentId": format!("{base}/video"),
                "contentType": mime,
                "streamType": "BUFFERED",
                "metadata": metadata,
                "tracks": tracks,
            },
        });

        let mut status = self.status();
        let load = status.load + 1;
        *status = Status {
            connected: status.connected,
            muted: status.muted,
            load,
            speed: speed.clamp(*SPEEDS.start(), *SPEEDS.end()),
            languages,
            caption,
            ..Status::new()
        };
        drop(status);
        self.send(Command::Load { load, media });
        self.set_speed(speed);
        Ok(())
    }

    pub fn unload(&self) {
        let mut status = self.status();
        *status = Status {
            connected: status.connected,
            muted: status.muted,
            load: status.load + 1,
            ..Status::new()
        };
        drop(status);
        self.send(Command::Unload);
    }

    pub fn is_paused(&self) -> bool {
        self.status().paused
    }

    pub fn set_paused(&self, paused: bool) {
        let mut status = self.status();
        let position = status.now();
        status.move_to(position);
        status.paused = paused;
        status.moving &= !paused;
        drop(status);
        self.send(Command::Pause(paused));
    }

    pub fn position(&self) -> f64 {
        self.status().now()
    }

    pub fn duration(&self) -> f64 {
        self.status().duration
    }

    pub fn seek_to(&self, seconds: f64) {
        self.status().move_to(seconds);
        self.send(Command::Seek(seconds));
    }

    pub fn speed(&self) -> f64 {
        self.status().speed
    }

    pub fn set_speed(&self, speed: f64) {
        let speed = speed.clamp(*SPEEDS.start(), *SPEEDS.end());
        let mut status = self.status();
        let position = status.now();
        status.move_to(position);
        status.speed = speed;
        drop(status);
        self.send(Command::Speed(speed));
    }

    pub fn has_ended(&self) -> bool {
        self.status().ended
    }

    /// The volume of the device, from 0 to 1.
    pub fn set_volume(&self, volume: f64) {
        self.send(Command::Volume(volume.clamp(0.0, 1.0)));
    }

    pub fn is_muted(&self) -> bool {
        self.status().muted
    }

    pub fn set_muted(&self, muted: bool) {
        self.status().muted = muted;
        self.send(Command::Mute(muted));
    }

    pub fn captions(&self) -> (Vec<CaptionTrack>, Option<i64>) {
        let status = self.status();
        (
            status
                .languages
                .iter()
                .enumerate()
                .map(|(index, language)| CaptionTrack {
                    id: index as i64 + 1,
                    label: crate::format::language_name(language),
                })
                .collect(),
            status.caption,
        )
    }

    pub fn select_caption(&self, id: Option<i64>) {
        self.status().caption = id;
        self.send(Command::Caption(id));
    }

    /// Turns captions off, or on in one of these languages.
    pub fn choose_captions(&self, languages: Option<&str>) {
        let id = languages.and_then(|wanted| pick_caption(&self.status().languages, wanted));
        self.select_caption(id);
    }

    /// Leaves the device. Waits a moment for it to be told, as the app may be closing.
    pub fn end(self) {
        let Self {
            commands, thread, ..
        } = self;
        drop(commands);
        media::end_cast();
        let until = Instant::now() + Duration::from_millis(300);
        while !thread.is_finished() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// The track of the first of the wanted languages there is, like `en,fr`, otherwise the first.
fn pick_caption(languages: &[String], wanted: &str) -> Option<i64> {
    let plain = |language: &str| language.split('-').next().unwrap_or_default().to_string();
    wanted
        .split(',')
        .filter(|language| !language.is_empty())
        .find_map(|wanted| {
            languages
                .iter()
                .position(|language| *language == wanted)
                .or_else(|| {
                    languages
                        .iter()
                        .position(|language| plain(language) == plain(wanted))
                })
        })
        .or((!languages.is_empty()).then_some(0))
        .map(|index| index as i64 + 1)
}

// Protocol

struct Message {
    source: String,
    namespace: String,
    payload: Value,
}

fn put_number(bytes: &mut Vec<u8>, mut number: u64) {
    while number >= 0x80 {
        bytes.push(number as u8 | 0x80);
        number >>= 7;
    }
    bytes.push(number as u8);
}

fn take_number(bytes: &mut &[u8]) -> Option<u64> {
    let mut number = 0;
    for shift in (0..64).step_by(7) {
        let (byte, rest) = bytes.split_first()?;
        *bytes = rest;
        number |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(number);
        }
    }
    None
}

/// A `CastMessage` with a text payload, after its length.
fn encode(destination: &str, namespace: &str, payload: &str) -> Vec<u8> {
    let mut body = vec![0x08, 0];
    for (field, text) in [(2, SENDER), (3, destination), (4, namespace)] {
        body.push(field << 3 | 2);
        put_number(&mut body, text.len() as u64);
        body.extend(text.as_bytes());
    }
    body.extend([0x28, 0, 6 << 3 | 2]);
    put_number(&mut body, payload.len() as u64);
    body.extend(payload.as_bytes());
    let mut framed = (body.len() as u32).to_be_bytes().to_vec();
    framed.extend(body);
    framed
}

fn decode(mut bytes: &[u8]) -> Option<Message> {
    let (mut source, mut namespace, mut payload) = (String::new(), String::new(), Value::Null);
    while !bytes.is_empty() {
        let tag = take_number(&mut bytes)?;
        match tag & 7 {
            0 => {
                take_number(&mut bytes)?;
            }
            2 => {
                let length = usize::try_from(take_number(&mut bytes)?).ok()?;
                let (value, rest) = bytes.split_at_checked(length)?;
                bytes = rest;
                match tag >> 3 {
                    2 => source = String::from_utf8_lossy(value).into_owned(),
                    4 => namespace = String::from_utf8_lossy(value).into_owned(),
                    6 => payload = serde_json::from_slice(value).unwrap_or_default(),
                    _ => {}
                }
            }
            _ => return None,
        }
    }
    Some(Message {
        source,
        namespace,
        payload,
    })
}

async fn read(stream: &mut (impl AsyncRead + Unpin)) -> std::io::Result<Vec<u8>> {
    let length = stream.read_u32().await? as usize;
    if length > LARGEST_MESSAGE {
        return Err(std::io::Error::other("message too large"));
    }
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes).await?;
    Ok(bytes)
}

/// The devices sign their own certificates, there is nothing to check them against.
#[derive(Debug)]
struct AnyCertificate(Arc<rustls::crypto::CryptoProvider>);

impl rustls::client::danger::ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(
        &self,
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &[rustls::pki_types::CertificateDer<'_>],
        _: &rustls::pki_types::ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &rustls::pki_types::CertificateDer<'_>,
        signature: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            certificate,
            signature,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &rustls::pki_types::CertificateDer<'_>,
        signature: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            certificate,
            signature,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

async fn connect(address: SocketAddr) -> Result<impl AsyncRead + AsyncWrite + Unpin, String> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyCertificate(provider)))
        .with_no_client_auth();
    let stream = tokio::net::TcpStream::connect(address)
        .await
        .map_err(|e| e.to_string())?;
    let _ = stream.set_nodelay(true);
    TlsConnector::from(Arc::new(config))
        .connect(address.ip().into(), stream)
        .await
        .map_err(|e| e.to_string())
}

/// What a session knows about the device, besides what the player is shown.
struct Link<'a, W> {
    id: u64,
    out: W,
    status: &'a Mutex<Status>,
    request: u64,
    /// The running receiver app: its session, and where its messages go.
    receiver: Option<(String, String)>,
    /// The video to load once the receiver app runs.
    waiting: Option<Value>,
    /// Which load the commands got to, see `Status::load`.
    load: u64,
    media: Option<i64>,
    /// The media session before this one, which may still be heard from.
    previous: Option<i64>,
    /// What to change once the video has loaded.
    paused: Option<bool>,
    speed: Option<f64>,
}

impl<W: AsyncWrite + Unpin> Link<'_, W> {
    async fn send(&mut self, to: &str, namespace: &str, payload: Value) -> Result<(), String> {
        self.out
            .write_all(&encode(to, namespace, &payload.to_string()))
            .await
            .map_err(|e| e.to_string())?;
        self.out.flush().await.map_err(|e| e.to_string())
    }

    async fn ask(&mut self, to: &str, namespace: &str, mut payload: Value) -> Result<(), String> {
        self.request += 1;
        payload["requestId"] = self.request.into();
        self.send(to, namespace, payload).await
    }

    /// Asks something about the video, if one is loaded.
    async fn ask_media(&mut self, mut payload: Value) -> Result<(), String> {
        let (Some(media), Some((_, transport))) = (self.media, self.receiver.clone()) else {
            return Ok(());
        };
        payload["mediaSessionId"] = media.into();
        self.ask(&transport, MEDIA, payload).await
    }

    async fn load(&mut self, media: Value) -> Result<(), String> {
        match self.receiver.clone() {
            Some((session, transport)) => {
                let mut media = media;
                media["sessionId"] = session.into();
                self.ask(&transport, MEDIA, media).await
            }
            None => {
                self.waiting = Some(media);
                Ok(())
            }
        }
    }

    fn forget_media(&mut self) {
        self.previous = self.media.take().or(self.previous);
        self.paused = None;
        self.speed = None;
    }

    async fn pause(&mut self, paused: bool) -> Result<(), String> {
        let kind = if paused { "PAUSE" } else { "PLAY" };
        self.ask_media(json!({ "type": kind })).await
    }

    async fn set_speed(&mut self, speed: f64) -> Result<(), String> {
        self.ask_media(json!({ "type": "SET_PLAYBACK_RATE", "playbackRate": speed }))
            .await
    }

    async fn command(&mut self, command: Command) -> Result<(), String> {
        match command {
            Command::Load { load, media } => {
                self.load = load;
                self.forget_media();
                self.load(media).await
            }
            Command::Unload => {
                self.load += 1;
                self.waiting = None;
                self.ask_media(json!({ "type": "STOP" })).await?;
                self.forget_media();
                Ok(())
            }
            Command::Pause(paused) if self.media.is_none() => {
                self.paused = Some(paused);
                Ok(())
            }
            Command::Pause(paused) => self.pause(paused).await,
            Command::Speed(speed) if self.media.is_none() => {
                self.speed = Some(speed);
                Ok(())
            }
            Command::Speed(speed) => self.set_speed(speed).await,
            Command::Seek(seconds) => {
                self.ask_media(json!({ "type": "SEEK", "currentTime": seconds }))
                    .await
            }
            Command::Caption(id) => {
                let ids: Vec<i64> = id.into_iter().collect();
                self.ask_media(json!({ "type": "EDIT_TRACKS_INFO", "activeTrackIds": ids }))
                    .await
            }
            Command::Volume(level) => {
                self.ask(
                    PLATFORM,
                    RECEIVER,
                    json!({ "type": "SET_VOLUME", "volume": { "level": level } }),
                )
                .await
            }
            Command::Mute(muted) => {
                self.ask(
                    PLATFORM,
                    RECEIVER,
                    json!({ "type": "SET_VOLUME", "volume": { "muted": muted } }),
                )
                .await
            }
        }
    }

    async fn received(&mut self, message: Message) -> Result<(), String> {
        let payload = &message.payload;
        let kind = payload["type"].as_str().unwrap_or_default();
        match (message.namespace.as_str(), kind) {
            (HEARTBEAT, "PING") => {
                self.send(&message.source, HEARTBEAT, json!({ "type": "PONG" }))
                    .await
            }
            (CONNECTION, "CLOSE") => Err("it was closed".to_string()),
            (RECEIVER, "RECEIVER_STATUS") => {
                let answer = payload["requestId"] == LAUNCH;
                self.receiver_status(&payload["status"], answer).await
            }
            (RECEIVER, "LAUNCH_ERROR") => Err("the player did not start".to_string()),
            (MEDIA, "MEDIA_STATUS") => {
                for status in payload["status"].as_array().into_iter().flatten() {
                    self.media_status(status).await?;
                }
                Ok(())
            }
            (MEDIA, "LOAD_FAILED") if self.media.is_none() => Err(UNPLAYABLE.to_string()),
            (MEDIA, "INVALID_REQUEST" | "INVALID_PLAYER_STATE") => {
                crate::log::info!("the Chromecast refused: {payload}");
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// `launched` tells whether it answers the launch: until then another session may show up.
    async fn receiver_status(&mut self, status: &Value, launched: bool) -> Result<(), String> {
        if let Some(muted) = status["volume"]["muted"].as_bool() {
            self.status.lock().unwrap().muted = muted;
        }
        if let Some(level) = status["volume"]["level"].as_f64() {
            let id = self.id;
            app::invoke(move || nav::cast_volume(id, level));
        }
        let ours = status["applications"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|app| app["appId"] == RECEIVER_APP);
        let running = ours.and_then(|app| {
            Some((
                app["sessionId"].as_str()?.to_string(),
                app["transportId"].as_str()?.to_string(),
            ))
        });
        match (&self.receiver, running) {
            (None, Some((session, transport))) if launched => {
                self.send(&transport, CONNECTION, json!({ "type": "CONNECT" }))
                    .await?;
                self.receiver = Some((session, transport));
                self.status.lock().unwrap().connected = true;
                match self.waiting.take() {
                    Some(media) => self.load(media).await,
                    None => Ok(()),
                }
            }
            (Some(before), now) if now.as_ref() != Some(before) => {
                Err("something else took over".to_string())
            }
            _ => Ok(()),
        }
    }

    async fn media_status(&mut self, news: &Value) -> Result<(), String> {
        let Some(media) = news["mediaSessionId"].as_i64() else {
            return Ok(());
        };
        if Some(media) == self.previous {
            return Ok(());
        }
        let state = news["playerState"].as_str().unwrap_or_default();
        let reason = news["idleReason"].as_str().unwrap_or_default();
        if state == "IDLE" && self.media.is_none() && reason != "ERROR" {
            return Ok(());
        }
        {
            let mut status = self.status.lock().unwrap();
            // The player has moved on to another video already.
            if status.load != self.load {
                return Ok(());
            }
            let position = news["currentTime"].as_f64().unwrap_or_else(|| status.now());
            status.move_to(position);
            status.moving = state == "PLAYING";
            match state {
                "PLAYING" => status.paused = false,
                "PAUSED" => status.paused = true,
                _ => {}
            }
            if let Some(duration) = news["media"]["duration"].as_f64() {
                status.duration = duration;
            }
            if let Some(speed) = news["playbackRate"].as_f64().filter(|speed| *speed > 0.0) {
                status.speed = speed;
            }
            status.ended = state == "IDLE" && reason == "FINISHED";
            if status.ended {
                let duration = status.duration;
                status.move_to(duration);
            }
        }
        if state == "IDLE" {
            return match reason {
                "ERROR" => Err(UNPLAYABLE.to_string()),
                "CANCELLED" => Err("it was stopped".to_string()),
                _ => Ok(()),
            };
        }
        if self.media.is_none() {
            self.media = Some(media);
            if let Some(speed) = self.speed.take().filter(|speed| *speed != 1.0) {
                self.set_speed(speed).await?;
            }
            if self.paused.take() == Some(true) {
                self.pause(true).await?;
            }
        }
        Ok(())
    }
}

const UNPLAYABLE: &str = "it can't play the format of this video";

/// Runs until the player is done with it, which is no error, or the device is.
async fn run(
    id: u64,
    address: SocketAddr,
    mut commands: UnboundedReceiver<Command>,
    status: &Mutex<Status>,
) -> Result<(), String> {
    let stream = tokio::time::timeout(CONNECT_WAIT, connect(address))
        .await
        .map_err(|_| "it does not answer")??;
    let (mut incoming, out) = tokio::io::split(stream);
    let (sender, mut messages) = unbounded_channel();
    tokio::spawn(async move {
        while let Ok(bytes) = read(&mut incoming).await {
            if sender.send(bytes).is_err() {
                break;
            }
        }
    });
    let mut link = Link {
        id,
        out,
        status,
        request: 0,
        receiver: None,
        waiting: None,
        load: 0,
        media: None,
        previous: None,
        paused: None,
        speed: None,
    };
    link.send(PLATFORM, CONNECTION, json!({ "type": "CONNECT" }))
        .await?;
    link.ask(
        PLATFORM,
        RECEIVER,
        json!({ "type": "LAUNCH", "appId": RECEIVER_APP }),
    )
    .await?;
    let mut beat = tokio::time::interval(BEAT);
    let mut heard = Instant::now();
    loop {
        tokio::select! {
            command = commands.recv() => match command {
                Some(command) => link.command(command).await?,
                None => {
                    if let Some((session, _)) = link.receiver.clone() {
                        let _ = link
                            .ask(PLATFORM, RECEIVER, json!({ "type": "STOP", "sessionId": session }))
                            .await;
                    }
                    let _ = link.out.shutdown().await;
                    return Ok(());
                }
            },
            message = messages.recv() => {
                let bytes = message.ok_or("the connection was lost")?;
                heard = Instant::now();
                if let Some(message) = decode(&bytes) {
                    link.received(message).await?;
                }
            }
            _ = beat.tick() => {
                if heard.elapsed() > SILENCE {
                    return Err("the connection was lost".to_string());
                }
                link.send(PLATFORM, HEARTBEAT, json!({ "type": "PING" })).await?;
                link.ask_media(json!({ "type": "GET_STATUS" })).await?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_survive_the_trip() {
        let long = "x".repeat(300);
        let bytes = encode(PLATFORM, MEDIA, &json!({ "type": long }).to_string());
        let length = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
        assert_eq!(length, bytes.len() - 4);
        let message = decode(&bytes[4..]).unwrap();
        assert_eq!(message.source, SENDER);
        assert_eq!(message.namespace, MEDIA);
        assert_eq!(message.payload["type"], long);
        assert!(decode(&bytes[4..50]).is_none());
    }

    #[test]
    fn captions_are_picked_by_language() {
        let languages = ["en", "pt-BR"].map(String::from);
        assert_eq!(pick_caption(&languages, "pt,en"), Some(2));
        assert_eq!(pick_caption(&languages, "fr"), Some(1));
        assert_eq!(pick_caption(&[], "en"), None);
    }

    #[test]
    fn a_fake_chromecast_plays() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let status = Mutex::new(Status::new());
            status.lock().unwrap().load = 1;
            let mut link = Link {
                id: 1,
                out: Vec::new(),
                status: &status,
                request: 0,
                receiver: None,
                waiting: None,
                load: 0,
                media: None,
                previous: None,
                paused: None,
                speed: None,
            };
            let media = json!({ "type": "LOAD" });
            link.command(Command::Load { load: 1, media })
                .await
                .unwrap();
            link.command(Command::Pause(true)).await.unwrap();
            assert!(link.out.is_empty());

            let app = json!({ "applications": [
                { "appId": RECEIVER_APP, "sessionId": "s", "transportId": "t" }
            ] });
            link.receiver_status(&app, false).await.unwrap();
            assert!(!status.lock().unwrap().connected);
            link.receiver_status(&app, true).await.unwrap();
            assert!(status.lock().unwrap().connected);
            let sent = |link: &mut Link<Vec<u8>>| {
                String::from_utf8_lossy(&std::mem::take(&mut link.out)).into_owned()
            };
            assert!(sent(&mut link).contains("LOAD"));

            let playing = |id: i64| {
                json!({
                    "mediaSessionId": id,
                    "playerState": "PLAYING",
                    "currentTime": 3.0,
                    "media": { "duration": 60.0 },
                })
            };
            link.media_status(&playing(1)).await.unwrap();
            assert!(sent(&mut link).contains("PAUSE"));
            assert_eq!(status.lock().unwrap().duration, 60.0);

            status.lock().unwrap().load = 2;
            let media = json!({ "type": "LOAD" });
            link.command(Command::Load { load: 2, media })
                .await
                .unwrap();
            let over = json!({
                "mediaSessionId": 1, "playerState": "IDLE", "idleReason": "INTERRUPTED",
            });
            link.media_status(&over).await.unwrap();
            assert!(!status.lock().unwrap().ended);
            link.media_status(&playing(2)).await.unwrap();
            let over = json!({
                "mediaSessionId": 2, "playerState": "IDLE", "idleReason": "FINISHED",
            });
            link.media_status(&over).await.unwrap();
            assert!(status.lock().unwrap().ended);

            assert!(link.receiver_status(&json!({}), false).await.is_err());
        });
    }
}
