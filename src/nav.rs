//! Pages, history, the queue and everything that decides what the window shows.
//! Everything here runs on the main thread.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use rune::Pixels;
use tokio::sync::mpsc::UnboundedSender;

use crate::allowed;
use crate::app;
use crate::cache;
use crate::cast;
use crate::channels;
use crate::clock;
use crate::collections;
use crate::controls;
use crate::dialog::Dialog;
use crate::fetch::{
    Chapter, Entry, Request, Response, SearchFilter, SearchSort, Source, Thumbnail, VideoInfo,
};
use crate::filter::{Criteria, Sort};
use crate::format;
use crate::history;
use crate::library;
use crate::muted;
use crate::profile::{self, ChannelRef, Input, Item, PlaylistRef};
use crate::settings;
use crate::social;
use crate::state::{self, CaptionMode};
use crate::subscriptions::{self, Subscription};
use crate::suggestions;
use crate::ui::{self, CacheRow, Fact, HistoryDay, HistoryRow, Person, QueueRow, Ui, VideoPage};
use crate::widget::{self, Part};

/// The videos shown at first on the history page, and each time it is scrolled to the end.
const HISTORY_PAGE: usize = 10;
/// How often the subscriptions are checked for new videos.
const FEED_REFRESH_SECONDS: u64 = 15 * 60;
/// How long to wait between asking for the suggestions of two videos.
const SUGGESTION_WAIT_SECONDS: u64 = 30;
/// How often the people followed are checked for new recommendations.
const SOCIAL_SYNC_SECONDS: u64 = 15 * 60;
/// How often partial downloads nothing is waiting for are deleted from the cache.
const CACHE_CLEANUP_SECONDS: u64 = 10 * 60;
/// How long before the latest recommendations of a person are asked for again on their page.
const SOCIAL_LATEST_SECONDS: u64 = 60;
/// How long a page shown again keeps trying to scroll back to where it was left, while what it
/// lists is still arriving.
const SCROLL_BACK: Duration = Duration::from_secs(10);

#[derive(Clone)]
enum Page {
    Home,
    Settings,
    Search {
        query: String,
        sort: SearchSort,
        filter: SearchFilter,
    },
    Channel {
        id: String,
        name: String,
        query: String,
    },
    Playlist {
        id: String,
        title: String,
    },
    Video(Entry),
    /// What YouTube suggests after a video.
    Related(Entry),
    Cache,
    History,
    Collection(String),
    /// A search of what the restricted mode allows.
    Allowed {
        query: String,
    },
    /// A person followed, with the videos they recommend. The key is in hex.
    Person {
        pubkey: String,
    },
}

impl Page {
    /// Identifies the page's content, and is what responses are matched against.
    fn key(&self) -> String {
        match self {
            Page::Home => "home".to_string(),
            Page::Settings => "settings".to_string(),
            Page::Playlist { id, .. } => format!("l:{id}"),
            Page::Search {
                query,
                sort,
                filter,
            } => {
                format!("s:{}:{}:{}", *sort as u8, *filter as u8, query)
            }
            Page::Channel { id, query, .. } => format!("c:{id}:{query}"),
            Page::Video(entry) => format!("v:{}", entry.id),
            Page::Related(entry) => format!("r:{}", entry.id),
            Page::Cache => "cache".to_string(),
            Page::History => "history".to_string(),
            Page::Collection(name) => format!("collection:{name}"),
            Page::Allowed { query } => format!("a:{query}"),
            Page::Person { pubkey } => format!("p:{pubkey}"),
        }
    }

    /// Whether it is a page of results, with the filter over them.
    fn is_listing(&self) -> bool {
        matches!(
            self,
            Page::Search { .. }
                | Page::Playlist { .. }
                | Page::Channel { .. }
                | Page::Related(_)
                | Page::Allowed { .. }
                | Page::Person { .. }
        )
    }
}

/// How far a part of a page was scrolled, by its key.
type Scroll = (&'static str, f32);

/// A page of the history of the pages, with what it showed, to show it again as it was left.
struct Visit {
    page: Page,
    /// The results it lists. They stay what they were for this page, even if the same results
    /// are asked for again later.
    listing: Option<Rc<RefCell<Listing>>>,
    /// What the filter of the results let through.
    criteria: Criteria,
    /// How far the parts of the page were scrolled, empty until it is left.
    scrolls: Vec<Scroll>,
    /// How many videos the history page showed.
    watched_shown: usize,
}

impl Visit {
    fn new(page: Page) -> Self {
        Self {
            page,
            listing: None,
            criteria: Criteria::default(),
            scrolls: Vec::new(),
            watched_shown: 0,
        }
    }
}

/// A listing as far as it was received.
#[derive(Default)]
struct Listing {
    entries: Vec<Entry>,
    /// The channels of a search.
    channels: Vec<ChannelRef>,
    done: bool,
}

enum QueueState {
    Waiting,
    Downloading,
    Ready,
    Failed(String),
}

struct QueueItem {
    entry: Entry,
    state: QueueState,
    /// Played past [`WATCHED_FRACTION`], so it is taken out of the queue once the player moves on.
    played_through: bool,
    /// Played past [`WATCHED_SECONDS`], so it goes to the history if taken out of the queue.
    watched: bool,
}

/// How much of a video has to be played for it to count as watched.
const WATCHED_FRACTION: f64 = 0.9;

/// How much of a video has to be played for it to be part of the history when it is taken out
/// of the queue before the end.
const WATCHED_SECONDS: f64 = 10.0;

struct State {
    requests: Option<UnboundedSender<Request>>,
    history: Vec<Visit>,
    index: usize,
    /// Counts the times a page was shown, so scrolling one back stops once another is shown.
    shown_count: u64,

    /// The latest listing of each key, the one the responses go to, and video details already
    /// fetched, so going to another page doesn't wait on yt-dlp again.
    listings: HashMap<String, Rc<RefCell<Listing>>>,
    infos: HashMap<String, VideoInfo>,
    /// The channels a video is credited to, looked up when a listing only gave their names.
    credited_channels: HashMap<String, Vec<ChannelRef>>,
    /// The videos whose credited channels are being looked up.
    credited_lookups: HashSet<String>,
    /// Links to credited channels waiting for their ids, as the video and the channel's name.
    pending_credits: Vec<(String, String)>,
    /// The channel that isn't subscribed to whose videos its page asked for, which are no longer
    /// wanted once the page is left.
    channel_request: Option<String>,
    /// Channels whose titles are to be asked for again once the request going on is over,
    /// because another language was chosen for them.
    relist: HashSet<String>,
    /// Videos whose details were asked for, because the cache doesn't know them or to learn
    /// their original title.
    info_lookups: HashSet<String>,
    /// Videos somebody sent, and who, waiting for their details to be queued.
    received: Vec<(Entry, String)>,

    /// Small thumbnails for lists, and large ones for video pages.
    thumbnails: [HashMap<String, Pixels>; 2],
    thumbnails_requested: HashSet<(String, bool)>,
    /// The pictures of channels, by channel id.
    avatars: HashMap<String, Pixels>,
    avatars_requested: HashSet<String>,
    /// The same for the people followed, by public key, and whose profile was asked for.
    social_pictures: HashMap<String, Pixels>,
    social_profiles_requested: HashSet<String>,
    /// Whether the indexers have a relay list of each person whose profile was looked up.
    social_relay_lists: HashMap<String, bool>,
    /// When the latest recommendations of each person were asked for, by public key.
    social_latest: HashMap<String, Instant>,
    /// The people whose latest recommendations are still on the way.
    social_latest_pending: HashSet<String>,
    /// What the channels say about themselves, by channel id, and the ones asked for.
    channel_abouts: HashMap<String, crate::fetch::ChannelAbout>,
    channel_abouts_requested: HashSet<String>,

    queue: Vec<QueueItem>,
    /// The queue downloads one video at a time, this is the one being downloaded.
    queue_downloading: Option<String>,

    /// Downloads running, whoever asked for them.
    inflight: HashMap<String, Entry>,
    /// The size picked in the player for a video, when it is not the usual one.
    picked: HashMap<String, u32>,
    /// The video in the player that another size is being downloaded for.
    switching: Option<String>,
    progress: HashMap<String, f64>,
    /// The video in the player, which may still be downloading.
    playing: Option<Entry>,
    /// The video in the player once it was played past [`WATCHED_FRACTION`], so it is only
    /// recorded as watched once.
    watched_through: Option<String>,
    /// Video the player is waiting for to be downloaded.
    awaiting_play: Option<String>,
    /// The video to load paused, when restoring the last session.
    start_paused: Option<String>,
    /// Videos to save to a collection (the name) once they are downloaded.
    pending_saves: HashMap<String, String>,
    /// Where to seek to in a video that is still loading, once it plays.
    pending_seek: Option<(String, f64)>,
    /// Where each video was left, by YouTube id, whatever file it was played from.
    positions: HashMap<String, f64>,
    /// Whether the library sidebar was open before the video took the whole window.
    immersive: bool,
    /// Where to pause, when the playback started from a chapter.
    chapter_stop: Option<f64>,
    /// The search of what the restricted mode allows that is running, and the key of its page.
    allowed_search: Option<(u64, String)>,
    /// The sponsor segments of the videos looked up, `(start, end)` in seconds. Videos without
    /// any are there too, with an empty list.
    segments: HashMap<String, Vec<(f64, f64)>>,
    segment_lookups: HashSet<String>,
    /// The channels imported without a name, subscribed to once it is found.
    name_lookups: HashSet<String>,
    /// How many of them were subscribed to and how many could not be, since the lookups started.
    named: (usize, usize),

    /// Ids of the videos of the feed on screen, so it is only rebuilt when it changed.
    feed_ids: Vec<String>,
    /// The same for the suggestions.
    suggestion_ids: Vec<String>,
    /// The same for the recommendations.
    recommendation_ids: Vec<String>,
    /// The categories in the menu over the recommendations, with how many videos have each, in
    /// the order of the menu after its first item.
    recommendation_categories: Vec<(String, usize)>,
    /// How many recommendations are shown, of how many there are.
    recommendation_counts: (usize, usize),

    /// Where to read the next entries of the history file from.
    history_offset: u64,
    history_done: bool,
    /// How many videos the history page shows.
    watched_shown: usize,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State {
        requests: None,
        history: vec![Visit::new(Page::Home)],
        index: 0,
        shown_count: 0,
        listings: HashMap::new(),
        channel_request: None,
        relist: HashSet::new(),
        pending_seek: None,
        positions: HashMap::new(),
        chapter_stop: None,
        allowed_search: None,
        segments: HashMap::new(),
        segment_lookups: HashSet::new(),
        name_lookups: HashSet::new(),
        named: (0, 0),
        immersive: false,
        infos: HashMap::new(),
        credited_channels: HashMap::new(),
        credited_lookups: HashSet::new(),
        pending_credits: Vec::new(),
        info_lookups: HashSet::new(),
        received: Vec::new(),
        thumbnails: [HashMap::new(), HashMap::new()],
        thumbnails_requested: HashSet::new(),
        avatars: HashMap::new(),
        avatars_requested: HashSet::new(),
        social_pictures: HashMap::new(),
        social_profiles_requested: HashSet::new(),
        social_relay_lists: HashMap::new(),
        social_latest: HashMap::new(),
        social_latest_pending: HashSet::new(),
        channel_abouts: HashMap::new(),
        channel_abouts_requested: HashSet::new(),
        queue: Vec::new(),
        queue_downloading: None,
        inflight: HashMap::new(),
        picked: HashMap::new(),
        switching: None,
        progress: HashMap::new(),
        playing: None,
        watched_through: None,
        awaiting_play: None,
        start_paused: None,
        pending_saves: HashMap::new(),
        feed_ids: Vec::new(),
        suggestion_ids: Vec::new(),
        recommendation_ids: Vec::new(),
        recommendation_categories: Vec::new(),
        recommendation_counts: (0, 0),
        history_offset: u64::MAX,
        history_done: true,
        watched_shown: 0,
    });
}

/// Never call what may come back here from inside `f`.
fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    STATE.with(|state| f(&mut state.borrow_mut()))
}

pub fn send(request: Request) {
    with(|state| {
        if let Some(requests) = &state.requests {
            let _ = requests.send(request);
        }
    });
}

fn current() -> Page {
    with(|state| state.history[state.index].page.clone())
}

/// How long a passing message stays.
const TOAST: Duration = Duration::from_secs(5);
/// How many letters of a message are shown, and how many of a word before it can be broken.
const TOAST_LENGTH: usize = 160;
const TOAST_WORD: usize = 30;

pub fn toast(message: &str) {
    thread_local! {
        static LAST: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }
    let id = LAST.get() + 1;
    LAST.set(id);
    ui::get().toasts.borrow_mut().push((id, shorten(message)));
    app::after(TOAST, move || dismiss_toast(id));
}

/// Cuts long messages, and lets the long words in them be broken into lines.
fn shorten(message: &str) -> String {
    let line = message.lines().next().unwrap_or_default();
    let mut short = String::new();
    let mut word = 0;
    for (index, letter) in line.chars().enumerate() {
        if index == TOAST_LENGTH {
            short.push('…');
            break;
        }
        word = if letter.is_whitespace() { 0 } else { word + 1 };
        short.push(letter);
        if word == TOAST_WORD {
            short.push('\u{200b}');
            word = 0;
        }
    }
    short
}

pub fn dismiss_toast(id: u64) {
    ui::get()
        .toasts
        .borrow_mut()
        .retain(|(other, _)| *other != id);
}

/// Shows a message at the top of the video for a moment.
pub fn player_message(message: &str) {
    let ui = ui::get();
    ui.player_message.set_text(message);
    ui.player_message.set_visible(true);
    if let Some(timer) = ui.player_message_timer.take() {
        app::cancel(timer);
    }
    let timer = app::after(Duration::from_millis(1200), || {
        ui::get().player_message.set_visible(false);
    });
    ui.player_message_timer.set(Some(timer));
}

/// The menus of the player, which keep its bar shown while one is open.
pub const PLAYER_MENUS: [&str; 6] = [
    "volume",
    "captions",
    "chapters",
    "player-settings",
    "speed",
    "cast",
];

/// Shows the bar under the video and the mouse pointer, and hides them again after a while without
/// the mouse moving.
pub fn show_player_controls() {
    let ui = ui::get();
    ui.player_controls.set(true);
    if let Some(timer) = ui.player_controls_timer.take() {
        app::cancel(timer);
    }
    let timer = app::after(Duration::from_secs(2), || {
        app::later(|app, _| {
            let ui = ui::get();
            // Kept while paused, while the pointer is on it, and while one of its menus is open.
            if ui.player.is_paused()
                || ui.player_controls_hover.get()
                || ui.seeking.get()
                || PLAYER_MENUS.iter().any(|menu| app.is_open(menu))
            {
                return;
            }
            ui.player_controls.set(false);
        });
    });
    ui.player_controls_timer.set(Some(timer));
}

/// Shows or hides the list of keyboard shortcuts in the middle of the window.
pub fn toggle_shortcuts() {
    let ui = ui::get();
    if ui.shortcuts.get() {
        hide_shortcuts();
    } else if ui.player.id().is_some() {
        ui.shortcuts.set(true);
    }
}

/// Hides the list and brings the player controls back.
fn hide_shortcuts() {
    if ui::get().shortcuts.replace(false) {
        show_player_controls();
    }
}

/// "3:21  ·  1.2M views"
pub fn details(entry: &Entry) -> String {
    let mut details = Vec::new();
    if let Some(duration) = entry.duration {
        details.push(format::duration(duration));
    }
    if let Some(views) = entry.views {
        details.push(format!("{} views", format::count(views)));
    }
    if let Some(published) = entry.published {
        details.push(format::ago(published));
    }
    details.join("  ·  ")
}

// Thumbnails

/// The thumbnail of a video if we have it. Otherwise it is requested, and shown when it arrives.
pub fn thumbnail(id: &str, large: bool) -> Option<Pixels> {
    // Files have no thumbnail to be had.
    if id.is_empty() || id.starts_with(collections::LOCAL_PREFIX) {
        return None;
    }

    let (picture, request) = with(|state| match state.thumbnails[large as usize].get(id) {
        Some(picture) => (Some(picture.clone()), false),
        None => (
            None,
            state.thumbnails_requested.insert((id.to_string(), large)),
        ),
    });
    if request {
        send(Request::Thumbnail {
            id: id.to_string(),
            large,
        });
    }
    picture
}

/// The picture of the page of a video: the large thumbnail, or the small one until it comes.
pub fn video_picture(id: &str) -> Option<Pixels> {
    thumbnail(id, true).or_else(|| with(|state| state.thumbnails[0].get(id).cloned()))
}

/// The picture of a channel, or of a person by their public key, if we have it. That of a channel
/// is requested otherwise.
pub fn avatar(id: &str) -> Option<Pixels> {
    if id.is_empty() {
        return None;
    }
    let person = id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit());
    let (picture, request) = with(|state| {
        if person {
            return (state.social_pictures.get(id).cloned(), false);
        }
        match state.avatars.get(id) {
            Some(picture) => (Some(picture.clone()), false),
            None => (None, state.avatars_requested.insert(id.to_string())),
        }
    });
    if request {
        send(Request::Avatar { id: id.to_string() });
    }
    picture
}

// Results

/// The hashtags of a video, for the filters to narrow the videos down by.
fn hashtags_of(entry: &Entry) -> Vec<String> {
    social::hashtags_of(&entry.id)
}

/// Adds the entries the filter of the results lets through, where its order puts them.
fn append_entries(ui: &Ui, entries: &[Entry]) {
    let criteria = ui.results_filter.criteria();
    let entries: Vec<Entry> = entries
        .iter()
        .filter(|entry| !muted::hides(entry))
        .cloned()
        .collect();
    let entries = criteria.select(&entries, hashtags_of);
    if criteria.sort == Sort::Listed {
        ui.store.borrow_mut().extend(entries);
        return;
    }
    let mut store = ui.store.borrow_mut();
    for entry in entries {
        // After the ones it ties with, which came first.
        let at = store.partition_point(|other| criteria.sort.compare(other, &entry).is_le());
        store.insert(at, entry);
    }
}

/// The listing of the page on screen, if it is a page of results.
fn shown_listing() -> Option<Rc<RefCell<Listing>>> {
    with(|state| state.history[state.index].listing.clone())
}

/// Whether the page on screen shows `listing`.
fn shows(listing: &Rc<RefCell<Listing>>) -> bool {
    shown_listing().is_some_and(|shown| Rc::ptr_eq(&shown, listing))
}

/// Makes `listing` the one of the page on screen.
fn set_shown_listing(listing: &Rc<RefCell<Listing>>) {
    with(|state| {
        let index = state.index;
        state.history[index].listing = Some(listing.clone());
    });
}

/// The listing kept for the page on screen, when it can be shown again as it is: it was all
/// received, or it is still the one being received. One that failed or was given up on halfway
/// is asked for again.
fn kept_listing(key: &str) -> Option<Rc<RefCell<Listing>>> {
    let listing = shown_listing()?;
    let usable = listing.borrow().done
        || with(|state| {
            state
                .listings
                .get(key)
                .is_some_and(|latest| Rc::ptr_eq(latest, &listing))
        });
    usable.then_some(listing)
}

/// Fills the results with what `listing` has so far.
fn show_entries(ui: &Ui, key: &str, listing: &Rc<RefCell<Listing>>) {
    ui.stack.show("results");
    ui.store.borrow_mut().clear();
    let (entries, channels) = {
        let listing = listing.borrow();
        (listing.entries.clone(), listing.channels.clone())
    };
    show_channel_results(&channels);
    note_listed(key, &entries);
    append_entries(ui, &entries);
    update_results_status();
}

fn update_results_status() {
    let (count, done) = shown_listing().map_or((0, true), |listing| {
        let listing = listing.borrow();
        (
            listing
                .entries
                .iter()
                .filter(|entry| !muted::hides(entry))
                .count(),
            listing.done,
        )
    });

    let ui = ui::get();
    let shown = ui.store.borrow().len();
    let results = if ui.results_filter.criteria().is_empty() {
        format!("{count} results")
    } else {
        format!("{shown} of {count} results")
    };
    let text = match (count, done) {
        (0, true) => "No results".to_string(),
        (0, false) => "Loading…".to_string(),
        (_, true) => results,
        (_, false) => format!("{results}, loading more…"),
    };
    set_results_status(&text);
}

fn set_results_status(text: &str) {
    let status = &ui::get().results_status;
    status.set_text(text);
    status.set_active(false);
}

/// The filter of the results changed, the ones listed so far are sifted through again.
pub fn results_filter_changed() {
    let ui = ui::get();
    let Some(listing) = shown_listing() else {
        return;
    };
    let entries = listing.borrow().entries.clone();
    ui.store.borrow_mut().clear();
    append_entries(&ui, &entries);
    update_results_status();
}

/// Fills the row of channels above the results.
fn show_channel_results(channels: &[ChannelRef]) {
    *ui::get().channel_results.borrow_mut() = channels
        .iter()
        .filter(|c| !profile::restricted() || profile::allows_channel(&c.id))
        .filter(|c| !muted::channel_muted(&c.id))
        .cloned()
        .collect();
}

/// Shows the results the page had, the latest ones of its key for a page not shown before, or
/// asks for them.
fn show_listing(key: String, source: Source) {
    let ui = ui::get();
    let (listing, fetch) = match kept_listing(&key) {
        Some(listing) => (listing, false),
        None => with(|state| match state.listings.get(&key) {
            Some(latest) => (latest.clone(), false),
            None => {
                let listing = Rc::new(RefCell::new(Listing::default()));
                state.listings.insert(key.clone(), listing.clone());
                (listing, true)
            }
        }),
    };
    set_shown_listing(&listing);
    show_entries(&ui, &key, &listing);
    if fetch {
        send(Request::Listing { key, source });
    }
}

// Video page

pub fn playing_rumble() -> bool {
    with(|state| state.playing.as_ref().is_some_and(|e| is_rumble(&e.id)))
}

fn is_rumble(id: &str) -> bool {
    id.starts_with(crate::fetch::RUMBLE_PREFIX)
}

/// Rumble has no suggestions to show next to a video.
fn update_related() {
    let hidden =
        profile::restricted() || matches!(current(), Page::Video(entry) if is_rumble(&entry.id));
    ui::get().related.set_visible(!hidden);
}

fn show_video(entry: &Entry) {
    let ui = ui::get();
    ui.related
        .set_visible(!profile::restricted() && !is_rumble(&entry.id));
    let info = with(|state| state.infos.get(&Page::Video(entry.clone()).key()).cloned());

    // Listings can carry a translated title (YouTube's automatic ones), the details have the
    // one the uploader wrote.
    let title = info
        .as_ref()
        .map(|info| info.entry.title.as_str())
        .filter(|title| !title.is_empty())
        .unwrap_or(&entry.title);
    // Listings that don't say which channels a video is credited to take it from its details.
    let channels = if !entry.channels.is_empty() {
        entry
    } else {
        info.as_ref()
            .map(|info| &info.entry)
            .filter(|info| !info.credited_channels().is_empty())
            .unwrap_or(entry)
    };

    let mut meta = Vec::new();
    if history::is_watched(&entry.id) {
        meta.push("Watched".to_string());
    }
    // The exact date comes with the details, a listing only knows roughly how long ago it was.
    if let Some(date) = info.as_ref().and_then(|info| info.upload_date.as_deref()) {
        meta.push(format::date(date));
    } else if let Some(published) = entry.published {
        meta.push(format::ago(published));
    }
    if let Some(views) = info.as_ref().and_then(|info| info.views).or(entry.views) {
        meta.push(format!("{} views", format::count(views)));
    }
    if let Some(likes) = info.as_ref().and_then(|info| info.likes) {
        meta.push(format!("{} likes", format::count(likes)));
    }
    if let Some(duration) = entry.duration {
        meta.push(format::duration(duration));
    }
    if let Some(language) = info.as_ref().and_then(|info| info.language.as_deref()) {
        meta.push(language.to_string());
    }
    if local_path(&entry.id).is_some() {
        let mut saved = if entry.url.is_empty() {
            "On disk"
        } else {
            "Downloaded"
        }
        .to_string();
        let sizes: Vec<String> = cache::sizes(&entry.id).into_iter().map(size_name).collect();
        if !sizes.is_empty() {
            saved.push_str(&format!(" (also {})", sizes.join(", ")));
        }
        meta.push(saved);
    }

    let description = match &info {
        Some(info) => info.description.clone(),
        None if entry.url.is_empty() => local_path(&entry.id)
            .map(|path| path.display().to_string())
            .unwrap_or_default(),
        None => "Loading details…".to_string(),
    };

    let page = VideoPage {
        id: entry.id.clone(),
        title: title.to_string(),
        // A file has no page on YouTube.
        link: entry.url.clone(),
        channels: channels.credited_channels(),
        meta: meta.join("  ·  "),
        description,
        chapters: chapters_of(&entry.id),
    };
    *ui.video.borrow_mut() = page;
}

/// The chapters of a video, once its details are known. Details are stored under the key of its video page.
fn chapters_of(id: &str) -> Vec<Chapter> {
    with(|state| {
        state
            .infos
            .get(&format!("v:{id}"))
            .map(|info| info.chapters.clone())
            .unwrap_or_default()
    })
}

/// Fills the chapters of the player controls, and marks them on the seek bar.
fn show_player_chapters() {
    let ui = ui::get();
    *ui.chapters.borrow_mut() = playing_id().map(|id| chapters_of(&id)).unwrap_or_default();
}

/// What the seek bar tells about the point `at` of it, from 0 to 1: the chapter and sponsor
/// segment there, and the frame of the video there once its storyboard is made.
pub fn seek_tooltip(at: f64) -> Option<(String, Option<Pixels>)> {
    let ui = ui::get();
    let id = playing_id()?;
    let (_, duration) = playback();
    if duration <= 0.0 {
        return None;
    }
    let time = at.clamp(0.0, 1.0) * duration;

    let mut lines = Vec::new();
    if let Some(chapter) = chapters_of(&id)
        .iter()
        .find(|chapter| time >= chapter.start && time < chapter.end)
    {
        lines.push(chapter.title.clone());
    }
    if ui
        .sponsor_spans
        .borrow()
        .iter()
        .any(|(start, end)| time >= *start && time < *end)
    {
        lines.push("Sponsor".to_string());
    }
    lines.push(format::duration(time));

    // The frames start at the beginning and are as far apart from each other.
    let storyboard = ui.storyboard.borrow();
    let frame = (!storyboard.is_empty()).then(|| {
        let index = (time / duration * storyboard.len() as f64).round() as usize;
        storyboard[index.min(storyboard.len() - 1)].clone()
    });
    Some((lines.join("\n"), frame))
}

/// A picture that came from the fetcher, ready to be shown.
fn picture(image: Thumbnail) -> Pixels {
    Pixels::from_rgba(image.width, image.height, image.rgba)
}

/// Paints the sponsor segments on the seek bar.
fn show_sponsor_marks(segments: Vec<(f64, f64)>) {
    *ui::get().sponsor_spans.borrow_mut() = segments;
}

/// Plays a chapter of the video on the current page, and pauses when it ends.
pub fn play_chapter(index: usize) {
    if locked_by_remote() {
        return;
    }
    if let Page::Video(entry) = current() {
        play_chapter_of(entry, index);
    }
}

/// Plays a chapter of the video in the player, from its list in the player.
pub fn player_chapter(index: usize) {
    if !locked_by_remote() {
        play_playing_chapter(index);
    }
}

/// Plays a chapter of the video in the player.
pub fn play_playing_chapter(index: usize) {
    if let Some(entry) = with(|state| state.playing.clone()) {
        play_chapter_of(entry, index);
    }
}

fn play_chapter_of(entry: Entry, index: usize) {
    let Some(chapter) = chapters_of(&entry.id).get(index).cloned() else {
        return;
    };

    let ui = ui::get();
    with(|state| state.chapter_stop = Some(chapter.end));
    if ui.player.id().as_deref() == Some(&entry.id) {
        ui.player.seek_to(chapter.start);
        ui.player.set_paused(false);
    } else {
        // The video isn't loaded yet, tick() seeks once it is.
        with(|state| state.pending_seek = Some((entry.id.clone(), chapter.start)));
        play(entry);
    }
}

/// The file of a video that is on disk: a file played directly (its id is the path), cached or
/// in a collection.
pub fn local_path(id: &str) -> Option<PathBuf> {
    if id.starts_with(collections::LOCAL_PREFIX) {
        return collections::local_path(id);
    }
    cache::find_size(id, wanted_size(id))
        .or_else(|| cache::find(id))
        .or_else(|| collections::find(id))
}

// The restricted mode

/// Whether the video can be watched, given the restricted mode if it is on.
pub fn video_allowed(entry: &Entry) -> bool {
    !profile::restricted() || profile::allows_video(entry)
}

/// The restricted mode only gets to see what it was given.
fn page_allowed(page: &Page) -> bool {
    if !profile::restricted() {
        return true;
    }

    match page {
        Page::Home | Page::Allowed { .. } | Page::History => true,
        Page::Settings
        | Page::Search { .. }
        | Page::Related(_)
        | Page::Cache
        | Page::Person { .. } => false,
        Page::Channel { id, .. } => profile::allows_channel(id),
        Page::Playlist { id, .. } => profile::allows_playlist(id),
        Page::Collection(name) => profile::allows_collection(name),
        Page::Video(entry) => profile::allows_video(entry),
    }
}

/// Whether Shorts should be left out of channel listings: always if the general setting says
/// so, or only while the restricted mode is on if that is what its own setting says.
pub fn shorts_hidden() -> bool {
    settings::get().hide_shorts || (profile::restricted() && profile::hides_shorts())
}

/// The settings that leave Shorts out of channel listings changed.
pub fn shorts_hidden_changed() {
    // The channel listings saved so far may still have Shorts in them.
    with(|state| {
        state.listings.retain(|key, _| !key.starts_with("c:"));
        for visit in &mut state.history {
            if matches!(visit.page, Page::Channel { .. }) {
                visit.listing = None;
            }
        }
    });
    if matches!(current(), Page::Channel { .. }) {
        show_again();
    } else if matches!(current(), Page::Home) && !profile::restricted() {
        show_feed();
    }
}

/// Videos listed by an allowed channel or playlist are allowed too.
fn note_listed(key: &str, entries: &[Entry]) {
    let allowed = if let Some(id) = key.strip_prefix("l:") {
        profile::allows_playlist(id)
    } else if let Some(rest) = key.strip_prefix("c:") {
        // The id has a colon of its own, the query comes after the next one.
        let end = rest
            .match_indices(':')
            .nth(1)
            .map_or(rest.len(), |(i, _)| i);
        profile::allows_channel(&rest[..end])
    } else {
        false
    };

    if allowed {
        profile::remember_listed(entries);
    }
}

fn apply_mode() {
    let ui = ui::get();
    let restricted = profile::restricted();

    update_related();
    // The subscriptions would be a way around the restricted mode.
    ui.subs_toggle.set_visible(!restricted);
    if restricted {
        ui.subs_toggle.set_active(false);
    }
    refresh_queue();
}

pub fn ultra_strict_changed() {
    refresh_queue();
}

/// Whether the ultra strict mode keeps the desktop from changing the volume, the queue or what
/// plays, saying so if it does.
fn locked_by_remote() -> bool {
    let locked = profile::ultra_strict();
    if locked {
        toast("Only the remote can change this in the ultra strict mode");
    }
    locked
}

/// Applies which player buttons the settings show, and whether the restricted mode can be set up.
pub fn controls_changed() {
    let settings = settings::get();
    let page = &ui::get().settings_page;
    if page.shown() == "parental" && !settings.show_restricted_controls {
        // The page being looked at just went away.
        page.show("general");
    }
    social_changed(settings.show_social);
    // The chapters button shows for videos that have chapters, if the setting allows.
    show_player_chapters();
    update_allow_buttons();
}

/// Turns the restricted mode on or off, starting over from the home page.
pub fn set_restricted(restricted: bool) {
    crate::log::info!("restricted mode: {restricted}");
    // Each mode keeps its own queue and player.
    save_session();
    unload_player();
    let cancel = with(|state| {
        state.queue.clear();
        state.queue_downloading.take()
    });
    if let Some(id) = cancel {
        send(Request::Cancel { id });
    }

    if let Err(error) = profile::set_restricted(restricted) {
        toast(&format!("Could not save the restricted mode: {error}"));
    }
    profile::forget_listed();

    with(|state| {
        // The channel listings saved may have the Shorts the restricted mode leaves out.
        state.listings.retain(|key, _| !key.starts_with("c:"));
        state.history = vec![Visit::new(Page::Home)];
        state.index = 0;
    });
    apply_mode();
    restore_session();
    show();
    // The channels to keep up to date are not the same in the restricted mode.
    refresh_feed();
    if !restricted {
        suggest_next();
    }
}

fn update_allow_buttons() {
    let ui = ui::get();
    let label = |allowed: bool| {
        if allowed {
            "Remove from restricted mode"
        } else {
            "Add to restricted mode"
        }
    };

    let (channel, video) = match current() {
        Page::Channel { id, .. } => (Some(label(profile::allows_channel(&id))), None),
        Page::Playlist { id, .. } => (Some(label(profile::allows_playlist(&id))), None),
        Page::Video(entry) => {
            let allowed = profile::lists_video(&entry.id);
            (None, Some((label(allowed), allowed)))
        }
        _ => (None, None),
    };
    let collection = match current() {
        Page::Collection(name) => Some(label(profile::allows_collection(&name))),
        _ => None,
    };

    // Only the one in charge of the profile gets to change it. A video that is allowed can
    // still be taken out of it while the restricted mode is on.
    let editable = !profile::restricted();
    let show = settings::get().show_restricted_controls;
    ui.allow_channel
        .set_visible(show && editable && channel.is_some());
    ui.allow_channel.set_text(channel.unwrap_or_default());
    let video_visible = match &video {
        Some((_, allowed)) => editable || *allowed,
        None => false,
    };
    ui.allow_video.set_visible(show && video_visible);
    ui.allow_video
        .set_text(video.map(|(label, _)| label).unwrap_or_default());
    library::set_allow_button(
        show && editable && collection.is_some(),
        collection.unwrap_or_default(),
    );

    // Videos opened from files can't be saved, they are already where they are.
    let savable = match current() {
        Page::Video(entry) => editable && !entry.url.is_empty(),
        _ => false,
    };
    library::show_save_button(savable);

    let channel_muted = match current() {
        Page::Channel { id, .. } => Some(muted::channel_muted(&id)),
        _ => None,
    };
    ui.mute_channel.set_visible(channel_muted.is_some());
    if let Some(muted_now) = channel_muted {
        ui.mute_channel.set_text(if muted_now {
            "Unmute channel"
        } else {
            "Mute channel"
        });
    }
    let video_hidden = match current() {
        Page::Video(entry) => Some(muted::video_hidden(&entry.id)),
        _ => None,
    };
    ui.hide_video.set_visible(video_hidden.is_some());
    if let Some(hidden) = video_hidden {
        ui.hide_video
            .set_text(if hidden { "Unhide" } else { "Hide" });
    }
}

/// Adds the video to the restricted mode, or takes it out of it. True when it was added.
fn toggle_video(entry: Entry) -> Result<bool, String> {
    let id = entry.id.clone();
    if profile::lists_video(&id) {
        profile::update(Box::new(move |p: &mut profile::Profile| {
            p.videos.retain(|v| v.id != id)
        }))
        .map(|_| false)
    } else {
        profile::add(Item::Video(entry))
    }
}

/// Takes a video out of the restricted mode, asking for the password if there is one, or just
/// to confirm if there is not.
pub fn remove_video_allowed(entry: Entry) {
    let title = entry.title.clone();
    let body = if title.is_empty() {
        "This video will no longer be allowed in the restricted mode.".to_string()
    } else {
        format!("“{title}” will no longer be allowed in the restricted mode.")
    };

    controls::confirm_removal("Remove from the restricted mode", &body, move || {
        let id = entry.id.clone();
        let result = profile::update(Box::new(move |p: &mut profile::Profile| {
            p.videos.retain(|v| v.id != id)
        }));
        match result {
            Ok(()) => {
                toast("Removed from the restricted mode");
                if playing_id().as_deref() == Some(&entry.id) {
                    stop_player();
                }
                update_allow_buttons();
                if !page_allowed(&current()) {
                    open_home();
                }
            }
            Err(error) => toast(&format!("Could not save the profile: {error}")),
        }
    });
}

/// Adds a video of a list to the restricted mode, or takes it out of it.
pub fn toggle_video_allowed(entry: Entry) {
    if profile::restricted() {
        if profile::lists_video(&entry.id) {
            remove_video_allowed(entry);
        }
        return;
    }

    match toggle_video(entry) {
        Ok(true) => toast("Added to the restricted mode"),
        Ok(false) => toast("Removed from the restricted mode"),
        Err(error) => toast(&format!("Could not save the profile: {error}")),
    }
    update_allow_buttons();
}

// Muted channels and hidden videos

/// Mutes or unmutes the channel of a video, leaving its videos out of the lists.
pub fn toggle_channel_muted(entry: &Entry) {
    if entry.channel_id.is_empty() {
        toast("This video doesn't say which channel it is from");
        return;
    }
    let name = if entry.channel.is_empty() {
        entry.channel_id.clone()
    } else {
        entry.channel.clone()
    };
    let was_muted = muted::channel_muted(&entry.channel_id);
    let result = if was_muted {
        muted::unmute_channel(&entry.channel_id)
    } else {
        muted::mute_channel(&entry.channel_id, &name)
    };
    match result {
        Ok(()) => toast(&format!(
            "{} {name}",
            if was_muted { "Unmuted" } else { "Muted" }
        )),
        Err(error) => {
            toast(&format!("Could not save the muted channels: {error}"));
            return;
        }
    }
    muted_changed();
}

/// Mutes or unmutes the channel whose page is on screen.
pub fn toggle_channel_muted_here() {
    let Page::Channel { id, name, .. } = current() else {
        return;
    };
    let was_muted = muted::channel_muted(&id);
    let result = if was_muted {
        muted::unmute_channel(&id)
    } else {
        muted::mute_channel(&id, &name)
    };
    match result {
        Ok(()) => toast(&format!(
            "{} {name}",
            if was_muted { "Unmuted" } else { "Muted" }
        )),
        Err(error) => {
            toast(&format!("Could not save the muted channels: {error}"));
            return;
        }
    }
    muted_changed();
}

/// Hides or unhides a video, leaving it out of the lists.
pub fn toggle_video_hidden(entry: &Entry) {
    let was_hidden = muted::video_hidden(&entry.id);
    let result = if was_hidden {
        muted::unhide_video(&entry.id)
    } else {
        muted::hide_video(entry)
    };
    match result {
        Ok(()) => toast(if was_hidden {
            "Video shown"
        } else {
            "Video hidden"
        }),
        Err(error) => {
            toast(&format!("Could not save the hidden videos: {error}"));
            return;
        }
    }
    muted_changed();
}

/// Hides or unhides the video whose page is on screen.
pub fn toggle_video_hidden_here() {
    if let Page::Video(entry) = current() {
        toggle_video_hidden(&entry);
    }
}

pub fn unmute_channel(id: &str) {
    match muted::unmute_channel(id) {
        Ok(()) => {
            toast("Unmuted the channel");
            muted_changed();
        }
        Err(error) => toast(&format!("Could not save the muted channels: {error}")),
    }
}

pub fn unhide_video(id: &str) {
    match muted::unhide_video(id) {
        Ok(()) => {
            toast("Video shown");
            muted_changed();
        }
        Err(error) => toast(&format!("Could not save the hidden videos: {error}")),
    }
}

/// Shows the pages of videos again without what was just muted or hidden.
fn muted_changed() {
    update_allow_buttons();
    if !matches!(current(), Page::Settings) {
        show_again();
    }
}

/// Adds the page on screen to the restricted mode, or takes it out of it.
pub fn toggle_allowed() {
    if let Page::Video(entry) = current() {
        toggle_video_allowed(entry);
        return;
    }

    let toggle = |allowed: bool, item: Item, remove: Box<dyn FnOnce(&mut profile::Profile)>| {
        if allowed {
            profile::update(remove).map(|_| false)
        } else {
            profile::add(item)
        }
    };

    let result = match current() {
        Page::Channel { id, name, .. } => toggle(
            profile::allows_channel(&id),
            Item::Channel(ChannelRef {
                id: id.clone(),
                name,
            }),
            Box::new(move |p| p.channels.retain(|c| c.id != id)),
        ),
        Page::Playlist { id, title } => toggle(
            profile::allows_playlist(&id),
            Item::Playlist(PlaylistRef {
                id: id.clone(),
                title,
            }),
            Box::new(move |p| p.playlists.retain(|p| p.id != id)),
        ),
        Page::Collection(name) => toggle(
            profile::allows_collection(&name),
            Item::Collection(name.clone()),
            Box::new(move |p| p.collections.retain(|c| c != &name)),
        ),
        _ => return,
    };

    match result {
        Ok(true) => toast("Added to the restricted mode"),
        Ok(false) => toast("Removed from the restricted mode"),
        Err(error) => toast(&format!("Could not save the profile: {error}")),
    }
    update_allow_buttons();
}

// Navigation

/// Makes the UI show the current history entry.
fn show() {
    let ui = ui::get();
    let (page, criteria, scrolls, watched_shown, can_back, can_forward, shown) = with(|state| {
        state.shown_count += 1;
        let visit = &state.history[state.index];
        (
            visit.page.clone(),
            visit.criteria.clone(),
            visit.scrolls.clone(),
            visit.watched_shown,
            state.index > 0,
            state.index + 1 < state.history.len(),
            state.shown_count,
        )
    });
    ui.back.set_sensitive(can_back);
    ui.forward.set_sensitive(can_forward);

    stop_left_channel(&page);
    let key = page.key();
    // Each page of results has its own filter, cleared on one not shown before.
    if page.is_listing() {
        ui.results_filter.set_criteria(&criteria);
    }
    clear_about(&ui);
    ui.channel_language.set_visible(false);
    match page {
        Page::Search {
            query,
            sort,
            filter,
        } => {
            ui.channel_header.set_visible(false);
            ui.channel_link.set_visible(false);

            ui.search_entry.set_text(&query);
            ui.sort.set_selected(sort as usize);
            ui.filter.set_selected(filter as usize);

            show_listing(
                key,
                Source::Search {
                    query,
                    sort,
                    filter,
                },
            );
        }
        Page::Home => {
            ui.stack.show("home");
            controls::show_home();
            if !profile::restricted() {
                show_feed();
            }
        }
        Page::Settings => ui.stack.show("settings"),
        Page::Playlist { id, title } => {
            ui.channel_header.set_visible(true);
            ui.channel_title.set_text(&title);
            // There is nothing to search in a playlist.
            ui.channel_entry.set_visible(false);
            set_link(&format!(
                "https://www.youtube.com/playlist?list={}",
                crate::fetch::bare_id(&id)
            ));

            ui.channel_avatar.visible.set(false);
            show_listing(key, Source::Playlist { id });
        }
        Page::Channel { id, name, query } => {
            ui.channel_header.set_visible(true);
            ui.channel_title.set_text(&name);
            ui.channel_avatar.set(&id, &name);
            ui.channel_entry.set_text(&query);
            ui.channel_entry.set_visible(true);
            set_link(&crate::fetch::channel_url(&id));
            show_channel_about(&id);
            show_channel_language(&id);

            if query.is_empty() {
                show_channel_videos(key, &id, &name);
            } else {
                let language = channel_language(&id);
                show_listing(
                    key,
                    Source::Channel {
                        id,
                        query,
                        language,
                    },
                );
            }
        }
        Page::Video(entry) => {
            ui.stack.show("video");
            show_video(&entry);

            // A file has nothing to look up.
            if !entry.url.is_empty() && !with(|state| state.infos.contains_key(&key)) {
                send(Request::Info {
                    key,
                    url: entry.url,
                });
            }
        }
        Page::Related(entry) => {
            ui.channel_header.set_visible(true);
            ui.channel_title
                .set_text(&format!("Suggested after {}", entry.title));
            ui.channel_avatar.visible.set(false);
            ui.channel_entry.set_visible(false);
            ui.channel_link.set_visible(false);

            show_listing(key, Source::Related { id: entry.id });
        }
        Page::Cache => show_cache(),
        Page::History => show_history(watched_shown),
        Page::Collection(name) => {
            ui.stack.show("collection");
            library::show_collection(&name);
        }
        Page::Allowed { query } => {
            ui.channel_header.set_visible(false);
            ui.channel_link.set_visible(false);
            ui.allowed_entry.set_text(&query);
            show_allowed(key, &query);
        }
        Page::Person { pubkey } => show_person(key, &pubkey),
    }

    update_allow_buttons();
    update_subscribe_button();
    scroll_back(&ui, scrolls, shown);
}

fn set_link(link: &str) {
    let label = &ui::get().channel_link;
    label.set_text(link);
    label.set_visible(true);
}

/// The keys of the parts of the page on screen that scroll.
fn page_scrolls(ui: &Ui) -> &'static [&'static str] {
    match ui.stack.shown() {
        "home" => &[
            "scroll-home",
            "scroll-latest",
            "scroll-suggestions",
            "scroll-recommendations",
        ],
        "results" => &["scroll-results"],
        "video" => &["scroll-video"],
        "cache" => &["scroll-cache"],
        "history" => &["scroll-history"],
        "collection" => &["scroll-collection"],
        _ => &[],
    }
}

/// Keeps how the page on screen is left: the filter of its results, how far it is scrolled and
/// how much of the history it shows.
fn remember_view() {
    let ui = ui::get();
    let listing = current().is_listing();
    let criteria = if listing {
        ui.results_filter.criteria()
    } else {
        Criteria::default()
    };
    let scrolls: Vec<Scroll> = page_scrolls(&ui)
        .iter()
        .map(|key| (*key, ui.scroller(key).offset()))
        .collect();
    with(|state| {
        let watched_shown = state.watched_shown;
        let visit = &mut state.history[state.index];
        visit.criteria = criteria;
        visit.scrolls = scrolls;
        if matches!(visit.page, Page::History) {
            visit.watched_shown = watched_shown;
        }
    });
}

/// Shows the page on screen again, as it is now, where it is scrolled to.
fn show_again() {
    remember_view();
    show();
}

/// Scrolls the page back to where it was left, or to the top of one not shown before. What it
/// lists may still be arriving, so this is tried again until it is reached, the page is scrolled
/// by hand, or another one is shown (`shown`).
fn scroll_back(ui: &Ui, scrolls: Vec<Scroll>, shown: u64) {
    let scrolls = if scrolls.is_empty() {
        page_scrolls(ui).iter().map(|key| (*key, 0.0)).collect()
    } else {
        scrolls
    };
    for (key, offset) in scrolls {
        widget::scroll_back(
            move || ui::get().scroller(key),
            offset,
            SCROLL_BACK,
            move || with(|state| state.shown_count) == shown,
        );
    }
}

fn navigate(page: Page) {
    crate::log::info!("navigating to {}", page.key());
    if !page_allowed(&page) {
        toast("This is not available in the restricted mode");
        return;
    }

    remember_view();
    let reload = with(|state| {
        let key = page.key();
        let index = state.index;
        if state.history[index].page.key() == key {
            // Repeating a search refreshes it, anything else is already on screen.
            let reload = matches!(
                page,
                Page::Search { .. } | Page::Allowed { .. } | Page::Cache | Page::History
            );
            if reload {
                state.listings.remove(&key);
                state.history[index] = Visit::new(page);
            }
            return reload;
        }

        state.history.truncate(index + 1);
        state.history.push(Visit::new(page));
        state.index += 1;
        true
    });

    if reload {
        show();
    }
}

pub fn init(requests: UnboundedSender<Request>) {
    with(|state| state.requests = Some(requests));
    profile::init();
    subscriptions::init();
    channels::init();
    suggestions::init();
    collections::init();
    state::init();
    muted::init();
    restore_sidebars();
    restore_playback();
    restore_session();
    library::refresh();
    apply_mode();
    controls_changed();
    // Videos that were not saved don't stay for long, except those the queue still needs.
    let expired = cache::expire(&download_keepers());
    if expired > 0 {
        crate::log::info!("Deleted {expired} downloaded videos older than 48 hours");
    }
    // Forgets what's left of videos that are gone.
    cache::scan();
    cleanup_partials();
    refresh_subscriptions();
    show();

    app::every(Duration::from_secs(15), || {
        if !ui::get().player.is_paused() {
            save_session();
        }
        false
    });

    suggest_next();
    refresh_feed();
    app::every(Duration::from_secs(FEED_REFRESH_SECONDS), || {
        refresh_feed();
        true
    });
    app::every(Duration::from_secs(SOCIAL_SYNC_SECONDS), || {
        social_sync();
        true
    });
    // Downloads left behind by a crash, or by a video taken out of the queue, don't stay.
    app::every(Duration::from_secs(CACHE_CLEANUP_SECONDS), || {
        cleanup_partials();
        true
    });
}

/// Searches for what the search bar says.
pub fn search_typed() {
    let ui = ui::get();
    search(
        &ui.search_entry.text(),
        SearchSort::ALL[ui.sort.selected()],
        SearchFilter::ALL[ui.filter.selected()],
    );
}

pub fn search(query: &str, sort: SearchSort, filter: SearchFilter) {
    let query = query.trim();
    if let Some(entry) = Entry::of_link(query) {
        // The details fill in the rest once they arrive.
        navigate(Page::Video(entry));
    } else if let Some(path) = crate::fetch::rumble_channel_of_link(query) {
        let name = path.split_once('/').map_or(path.as_str(), |(_, name)| name);
        open_channel(&crate::fetch::rumble_id(&path), name);
    } else if let Some(pubkey) = nostr_profile(query) {
        open_person(&pubkey.to_hex());
    } else if let Some(input) = youtube_link(query) {
        match input {
            Input::Playlist(url) => navigate(Page::Playlist {
                id: crate::fetch::youtube_id(url.rsplit('=').next().unwrap_or_default()),
                title: String::new(),
            }),
            Input::Channel(url) => match url.split_once("/channel/") {
                Some((_, id)) => open_channel(&crate::fetch::youtube_id(id), ""),
                // Handles have to be looked up to know the id of the channel.
                None => send(Request::Resolve {
                    input: Input::Channel(url),
                    open: true,
                }),
            },
            Input::Video(_) => {}
        }
    } else if !query.is_empty() {
        navigate(Page::Search {
            query: query.to_string(),
            sort,
            filter,
        });
    }
}

/// The person a pasted `npub` or `nprofile` is of, with or without `nostr:` in front.
fn nostr_profile(query: &str) -> Option<ritualistic::PubKey> {
    let code = query.strip_prefix("nostr:").unwrap_or(query);
    (code.starts_with("npub1") || code.starts_with("nprofile1"))
        .then(|| code.parse().ok())
        .flatten()
}

/// The playlist or channel a pasted YouTube link points to. Bare ids and handles are left to
/// the search, they are as likely to be words.
fn youtube_link(query: &str) -> Option<Input> {
    let lower = query.to_lowercase();
    (lower.contains("youtube.com/") || lower.contains("youtu.be/"))
        .then(|| crate::profile::parse_input(query))
        .flatten()
}

/// Searches what the restricted mode allows.
pub fn search_allowed(query: &str) {
    let query = query.trim();
    if !query.is_empty() {
        navigate(Page::Allowed {
            query: query.to_string(),
        });
    }
}

/// Shows the results of a search of what the restricted mode allows, as they are found.
fn show_allowed(key: String, query: &str) {
    let ui = ui::get();
    let cached = kept_listing(&key).or_else(|| with(|state| state.listings.get(&key).cloned()));
    if let Some(listing) = cached {
        set_shown_listing(&listing);
        show_entries(&ui, &key, &listing);
        return;
    }

    // Only one search runs, one left behind would never be done.
    if let Some((id, old)) = with(|state| state.allowed_search.take()) {
        allowed::cancel(id);
        with(|state| {
            if state
                .listings
                .get(&old)
                .is_some_and(|listing| !listing.borrow().done)
            {
                state.listings.remove(&old);
            }
        });
    }
    let listing = Rc::new(RefCell::new(Listing::default()));
    with(|state| state.listings.insert(key.clone(), listing.clone()));
    set_shown_listing(&listing);
    show_entries(&ui, &key, &listing);
    let sink_key = key.clone();
    let sink = listing.clone();
    let id = allowed::start(
        query,
        Box::new(move |entries, done| {
            let key = &sink_key;
            {
                let mut listing = sink.borrow_mut();
                listing.entries.extend(entries.iter().cloned());
                listing.done = done;
            }
            with(|state| {
                if done && state.allowed_search.as_ref().is_some_and(|(_, k)| k == key) {
                    state.allowed_search = None;
                }
            });
            if shows(&sink) {
                append_entries(&ui::get(), &entries);
                update_results_status();
            }
        }),
    );
    // A search that found everything at once is done already.
    if !listing.borrow().done {
        with(|state| state.allowed_search = Some((id, key)));
    }
}

/// The videos kept of a channel, which its page shows.
fn channel_listing(id: &str) -> Listing {
    Listing {
        entries: channels::videos(id)
            .into_iter()
            .filter(|entry| !(shorts_hidden() && entry.is_short()))
            .collect(),
        channels: Vec::new(),
        done: !channels::is_pending(id),
    }
}

/// Shows the page of a channel from the videos kept of it. Those of a subscription (or of an
/// allowed channel in the restricted mode) are kept up to date by the refreshes of the feed, the
/// others' are asked for, all of them for a channel never listed, the new ones otherwise.
fn show_channel_videos(key: String, id: &str, name: &str) {
    if !is_kept_up(id) {
        request_videos(id, name);
        with(|state| state.channel_request = Some(id.to_string()));
    } else if !channels::is_cached(id) {
        request_videos(id, name);
    }
    let listing = Rc::new(RefCell::new(channel_listing(id)));
    with(|state| state.listings.insert(key.clone(), listing.clone()));
    set_shown_listing(&listing);
    show_entries(&ui::get(), &key, &listing);
}

/// Stops asking for the videos of a channel that isn't subscribed to once its page is left, so
/// they are only kept if it stayed until they all came.
fn stop_left_channel(page: &Page) {
    let Some(id) = with(|state| state.channel_request.clone()) else {
        return;
    };
    if matches!(page, Page::Channel { id: shown, query, .. } if *shown == id && query.is_empty()) {
        return;
    }
    with(|state| state.channel_request = None);
    if channels::is_pending(&id) && !is_kept_up(&id) {
        send(Request::StopLatest { channel_id: id });
    }
}

/// Shows the videos of a channel that came, if its page is on screen. Those that follow the ones
/// shown are added after them, otherwise the page is filled again.
fn update_channel_videos(id: &str) {
    let Page::Channel {
        id: shown, query, ..
    } = current()
    else {
        return;
    };
    if shown != id || !query.is_empty() {
        return;
    }
    let Some(listing) = shown_listing() else {
        return;
    };

    let ui = ui::get();
    let fresh = channel_listing(id);
    let done = fresh.done;
    let before = listing.borrow().entries.len();
    let follows = fresh.entries.len() >= before
        && listing
            .borrow()
            .entries
            .iter()
            .zip(&fresh.entries)
            .all(|(old, new)| old.id == new.id);
    let more = follows.then(|| fresh.entries[before..].to_vec());
    *listing.borrow_mut() = fresh;
    match more {
        Some(more) => {
            note_listed(&current().key(), &more);
            append_entries(&ui, &more);
            update_results_status();
        }
        None => show_entries(&ui, &current().key(), &listing),
    }
    if let Some(error) = channels::failure(id).filter(|_| done) {
        set_results_status(&format!("Failed to load: {error}"));
    }
}

pub fn search_channel(query: &str) {
    if let Page::Channel { id, name, .. } = current() {
        navigate(Page::Channel {
            id,
            name,
            query: query.trim().to_string(),
        });
    }
}

pub fn open_channel(id: &str, name: &str) {
    if !id.is_empty() {
        navigate(Page::Channel {
            id: id.to_string(),
            name: name.to_string(),
            query: String::new(),
        });
    }
}

/// Opens one of the channels a video is credited to. Listings give the names of the collaborators
/// but only the id of the video's own channel, so the others' ids are looked up first.
pub fn open_credited_channel(video_id: &str, credit: &ChannelRef) {
    if !credit.id.is_empty() {
        open_channel(&credit.id, &credit.name);
        return;
    }

    let known = with(|state| {
        state
            .credited_channels
            .get(video_id)?
            .iter()
            .find(|channel| channel.name == credit.name)
            .cloned()
    });
    if let Some(channel) = known {
        open_channel(&channel.id, &channel.name);
        return;
    }
    if with(|state| state.credited_channels.contains_key(video_id)) {
        toast("Could not find that channel");
        return;
    }

    let start = with(|state| {
        if !state
            .pending_credits
            .iter()
            .any(|(id, name)| id == video_id && name == &credit.name)
        {
            state
                .pending_credits
                .push((video_id.to_string(), credit.name.clone()));
        }
        state.credited_lookups.insert(video_id.to_string())
    });
    if start {
        send(Request::CreditedChannels {
            id: video_id.to_string(),
        });
    }
}

pub fn open_related() {
    if let Page::Video(entry) = current() {
        navigate(Page::Related(entry));
    }
}

pub fn open_related_of(entry: Entry) {
    navigate(Page::Related(entry));
}

/// Takes the video out of the history.
pub fn mark_unwatched(entry: &Entry) {
    match history::remove(&entry.id) {
        Ok(()) => {
            toast("Marked as not watched");
            refresh_queue();
        }
        Err(error) => toast(&format!("Could not write the history: {error}")),
    }
}

/// Adds the video to the history without playing it.
pub fn mark_watched(entry: &Entry) {
    if entry.url.is_empty() {
        return;
    }
    if let Err(error) = history::record(entry) {
        toast(&format!("Could not write the history: {error}"));
        return;
    }
    suggestions::watched(&entry.id);
    remove_suggestion(&entry.id);
    toast("Marked as watched");
    refresh_queue();
    drop_watched(&entry.id);
}

pub fn open_video(entry: Entry) {
    navigate(Page::Video(entry));
}

pub fn open_home() {
    navigate(Page::Home);
}

pub fn open_settings() {
    navigate(Page::Settings);
}

pub fn open_playlist(id: &str, title: &str) {
    navigate(Page::Playlist {
        id: id.to_string(),
        title: title.to_string(),
    });
}

pub fn open_cache() {
    navigate(Page::Cache);
}

pub fn open_history() {
    navigate(Page::History);
}

pub fn open_collection(name: &str) {
    navigate(Page::Collection(name.to_string()));
}

/// Leaves the page of a collection that is gone.
pub fn collection_forgotten(name: &str) {
    if matches!(current(), Page::Collection(shown) if shown == name) {
        open_home();
    }
}

pub fn back() {
    remember_view();
    if with(|state| {
        let can = state.index > 0;
        if can {
            state.index -= 1;
        }
        can
    }) {
        show();
    }
}

pub fn forward() {
    remember_view();
    if with(|state| {
        let can = state.index + 1 < state.history.len();
        if can {
            state.index += 1;
        }
        can
    }) {
        show();
    }
}

/// Opens what a browser handed over: a YouTube link, or a `cathode://` one that
/// wraps it, as in `cathode://play/?url=<percent-encoded link>`. Videos play
/// straight away, playlists and channels are shown.
pub fn open_link(link: &str) {
    let link = link.trim();
    crate::log::info!("opening the link {link}");
    let link = if link.starts_with("cathode:") {
        reqwest::Url::parse(link)
            .ok()
            .and_then(|url| {
                url.query_pairs()
                    .find(|(key, _)| key == "url")
                    .map(|(_, value)| value.into_owned())
            })
            .unwrap_or_default()
    } else {
        link.to_string()
    };

    match crate::profile::parse_input(&link) {
        Some(Input::Video(url)) => {
            let id = match crate::fetch::rumble_video_of_link(&url) {
                Some((id, _)) => crate::fetch::rumble_id(&id),
                None => crate::fetch::youtube_id(url.rsplit('=').next().unwrap_or_default()),
            };
            play(Entry {
                id,
                url,
                title: String::new(),
                channel: String::new(),
                channel_id: String::new(),
                channels: Vec::new(),
                duration: None,
                views: None,
                published: None,
            });
        }
        Some(Input::Playlist(url)) => {
            let id = url.rsplit('=').next().unwrap_or_default();
            navigate(Page::Playlist {
                id: crate::fetch::youtube_id(id),
                title: String::new(),
            });
        }
        Some(Input::Channel(url)) => match url.split_once("/channel/") {
            Some((_, id)) => open_channel(&crate::fetch::youtube_id(id), ""),
            None => match crate::fetch::rumble_channel_of_link(&url) {
                Some(path) => open_channel(&crate::fetch::rumble_id(&path), ""),
                None => toast("Only links to channels by id are supported"),
            },
        },
        None => toast("This is not a YouTube or Rumble link"),
    }
}

/// Plays a file from the command line.
pub fn open_file(path: PathBuf) {
    crate::log::info!("opening the file {}", path.display());
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    play(Entry {
        id: format!("{}{}", collections::LOCAL_PREFIX, path.display()),
        url: String::new(),
        title: name,
        channel: String::new(),
        channel_id: String::new(),
        channels: Vec::new(),
        duration: None,
        views: None,
        published: None,
    });
}

// Downloads

/// The size picked in the player for the video, `None` for the usual one.
fn wanted_size(id: &str) -> Option<u32> {
    with(|state| state.picked.get(id).copied())
}

/// How a size is called: `720p`, or `best`.
fn size_name(height: u32) -> String {
    if height == 0 {
        "best".to_string()
    } else {
        format!("{height}p")
    }
}

/// The videos whose downloads must be kept from cleanup and expiry: those in the queue, the one
/// in the player, and anything being downloaded for something else, like a collection.
fn download_keepers() -> Vec<String> {
    with(|state| {
        let mut ids: Vec<String> = state
            .queue
            .iter()
            .map(|item| item.entry.id.clone())
            .collect();
        ids.extend(state.inflight.keys().cloned());
        ids.extend(state.pending_saves.keys().cloned());
        if let Some(entry) = &state.playing {
            ids.push(entry.id.clone());
        }
        ids
    })
}

/// Deletes the partial downloads of videos nothing is waiting for.
fn cleanup_partials() {
    let deleted = cache::cleanup_partials(&download_keepers());
    if deleted > 0 {
        crate::log::info!("Deleted {deleted} unfinished downloads");
    }
}

pub fn is_downloading(id: &str) -> bool {
    with(|state| state.inflight.contains_key(id))
}

pub fn start_download(entry: Entry) {
    let height = wanted_size(&entry.id);
    crate::log::info!("starting the download of {} at {height:?}", entry.id);
    let start = with(|state| {
        if state.inflight.contains_key(&entry.id) {
            false
        } else {
            state.inflight.insert(entry.id.clone(), entry.clone());
            true
        }
    });

    if start {
        send(Request::Download { entry, height });
    }
}

/// The size the video in the player is wanted at.
pub fn playing_size() -> u32 {
    playing_id()
        .and_then(|id| wanted_size(&id))
        .unwrap_or(settings::get().max_height)
}

/// Plays the video from another file, from where it was.
fn swap_playback(entry: &Entry, path: &std::path::Path) {
    let player = &ui::get().player;
    play_file_from(entry, path, player.position(), player.is_paused());
}

fn play_file_from(entry: &Entry, path: &std::path::Path, position: f64, paused: bool) {
    let ui = ui::get();
    apply_caption_mode(Some(&entry.id));
    ui.player.load(entry, &path.to_string_lossy());
    with(|state| state.pending_seek = Some((entry.id.clone(), position)));
    ui.player.set_paused(paused);
    ui.paused.set(paused);
}

/// Plays on a Chromecast from here on.
pub fn cast_to(device: &cast::Device) {
    if locked_by_remote() {
        return;
    }
    switch_output(Some(cast::Session::start(device)), None);
}

/// Plays on this computer again.
pub fn stop_casting() {
    if ui::get().player.is_casting() && !locked_by_remote() {
        switch_output(None, None);
    }
}

/// The Chromecast of a session is gone or can't go on: the video waits here, paused.
pub fn cast_ended(id: u64, reason: &str) {
    let Some((current, name, _)) = ui::get().player.cast() else {
        return;
    };
    if current == id {
        toast(&format!("Stopped casting to {name}: {reason}"));
        switch_output(None, Some(true));
    }
}

/// Shows the volume the Chromecast of a session is at.
pub fn cast_volume(id: u64, volume: f64) {
    let ui = ui::get();
    if ui.player.cast().is_some_and(|(current, ..)| current == id) {
        ui.volume.set(volume);
        ui.muted.set(ui.player.is_muted());
    }
}

/// Moves the video to a Chromecast, or back, from where it is.
fn switch_output(session: Option<cast::Session>, paused: Option<bool>) {
    let ui = ui::get();
    let loaded = with(|state| state.playing.clone())
        .filter(|entry| ui.player.id().as_deref() == Some(&entry.id));
    let (position, _) = playback();
    let paused = paused.unwrap_or_else(|| ui.player.is_paused());
    ui.player.set_cast(session);
    if !ui.player.is_casting() {
        ui.volume
            .set(state::get().volume.unwrap_or(1.0).clamp(0.0, 1.0));
        ui.muted.set(ui.player.is_muted());
    }
    if let Some(entry) = loaded
        && let Some(path) = local_path(&entry.id)
    {
        play_file_from(&entry, &path, position, paused);
        if let Some(segments) = with(|state| state.segments.get(&entry.id).cloned())
            && settings::get().skip_sponsors
        {
            ui.player.set_skips(segments);
        }
        request_captions();
    }
    refresh_captions();
}

/// Picks the size of the video in the player. If it is not on disk it is downloaded, which
/// stops the download going on for the video, and the player moves on to it once it is there.
pub fn set_size(height: u32) {
    crate::log::info!("download size: {height}");
    let ui = ui::get();
    let Some(entry) = with(|state| state.playing.clone()).filter(|entry| !entry.url.is_empty())
    else {
        return;
    };

    let size = (height != settings::get().max_height).then_some(height);
    if wanted_size(&entry.id) == size {
        return;
    }
    with(|state| match size {
        Some(size) => {
            state.picked.insert(entry.id.clone(), size);
        }
        None => {
            state.picked.remove(&entry.id);
        }
    });

    let loaded = ui.player.id().as_deref() == Some(&entry.id);
    if let Some(path) = cache::find_size(&entry.id, size) {
        let stop = with(|state| state.switching.take_if(|id| *id == entry.id).is_some());
        if stop {
            send(Request::Cancel {
                id: entry.id.clone(),
            });
        }
        ui.size_status.set_visible(false);
        if loaded {
            swap_playback(&entry, &path);
        } else {
            start_playback(&entry, &path);
        }
        return;
    }

    with(|state| {
        state.inflight.insert(entry.id.clone(), entry.clone());
        state.progress.remove(&entry.id);
        if loaded {
            state.switching = Some(entry.id.clone());
        } else {
            state.awaiting_play = Some(entry.id.clone());
        }
    });
    if loaded {
        ui.size_status
            .set_text(&format!("Downloading {}…", size_name(height)));
        ui.size_status.set_visible(true);
    } else {
        ui.player_status.set_text(&downloading_status(&entry.id));
        ui.player_status.set_visible(true);
    }
    send(Request::Download {
        entry,
        height: size,
    });
}

/// Shows or hides the progress bar of the player.
pub fn set_progress_bar(visible: bool) {
    if let Err(error) = settings::update(|s| s.hide_progress_bar = !visible) {
        toast(&format!("Could not save the settings: {error}"));
    }
}

/// Jumps forward or back in the video.
pub fn skip(seconds: f64) {
    let (position, duration) = playback();
    if duration > 0.0 {
        with(|state| state.chapter_stop = None);
        let target = (position + seconds).clamp(0.0, duration);
        seek_to(target);
        player_message(&format!(
            "{} / {}",
            format::duration(target),
            format::duration(duration)
        ));
    }
}

// Saving

/// Saves the video on screen to the collection, or to the one picked last.
pub fn save_current(collection: Option<String>) {
    let Page::Video(entry) = current() else {
        return;
    };
    match collection {
        Some(collection) => save_video(entry, collection),
        None => toast("There is no collection to save to"),
    }
}

/// Moves the video out of the cache into the collection. A video that isn't downloaded yet is
/// saved as soon as it is.
pub fn save_video(entry: Entry, collection: String) {
    crate::log::info!("saving {} to the collection {collection}", entry.id);
    if profile::restricted() || entry.url.is_empty() {
        return;
    }
    if collections::contains(&collection, &entry.id) {
        toast(&format!("Already saved to “{collection}”"));
        return;
    }

    let source = cache::find(&entry.id)
        .map(|path| (path, false))
        .or_else(|| {
            // Saved in another collection, which keeps its copy.
            collections::find(&entry.id).map(|path| (path, true))
        });
    match source {
        Some((path, copy)) => {
            if finish_save(&entry, &collection, &path, copy).is_some() {
                refresh_after_save(&entry);
            }
        }
        None => {
            with(|state| {
                state
                    .pending_saves
                    .insert(entry.id.clone(), collection.clone())
            });
            toast(&format!("Downloading, then saving to “{collection}”"));
            start_download(entry);
        }
    }
}

/// Where the video is after being saved, if that worked.
fn finish_save(
    entry: &Entry,
    collection: &str,
    source: &std::path::Path,
    copy: bool,
) -> Option<PathBuf> {
    match collections::save(collection, entry, source, copy) {
        Ok(path) => {
            if !copy {
                // The file is gone from the cache, this forgets what the index knew about it.
                cache::delete(&[cache::stem(&entry.id, None)]);
            }
            toast(&format!("Saved to “{collection}”"));
            Some(path)
        }
        Err(error) => {
            toast(&format!("Could not save the video: {error}"));
            None
        }
    }
}

fn refresh_after_save(entry: &Entry) {
    library::saved();
    match current() {
        Page::Cache => show_cache(),
        Page::Video(shown) if shown.id == entry.id => show_video(&shown),
        _ => {}
    }
}

// Player

pub fn play_current() {
    if locked_by_remote() {
        return;
    }
    if let Page::Video(entry) = current() {
        if video_allowed(&entry) {
            enqueue(entry.clone());
        }
        play(entry);
    }
}

/// Plays a video in the player of the queue sidebar, wherever the user is.
pub fn play(entry: Entry) {
    if !video_allowed(&entry) {
        toast("This is not available in the restricted mode");
        return;
    }

    crate::log::info!("playing {} ({})", entry.id, entry.title);
    let ui = ui::get();
    ui.queue_toggle.set_active(true);
    let previous = with(|state| {
        state.watched_through = None;
        if state.start_paused.as_deref() != Some(&entry.id) {
            state.start_paused = None;
        }
        state.playing.replace(entry.clone())
    });
    show_player(&entry);
    refresh_queue();
    // Moving on from a video played through leaves it watched.
    if let Some(previous) = previous.filter(|previous| previous.id != entry.id) {
        drop_played_through(&previous.id);
    }

    // The chapters come with the details.
    let key = Page::Video(entry.clone()).key();
    if !entry.url.is_empty() && !with(|state| state.infos.contains_key(&key)) {
        send(Request::Info {
            key,
            url: entry.url,
        });
    }
}

fn show_player(entry: &Entry) {
    let ui = ui::get();
    ui.player_frame.set_visible(true);
    if with(|state| state.switching.as_deref() != Some(&entry.id)) {
        ui.size_status.set_visible(false);
    }

    if ui.player.id().as_deref() == Some(&entry.id) {
        ui.player_status.set_visible(false);
        show_player_chapters();
        return;
    }

    match local_path(&entry.id) {
        Some(path) => start_playback(entry, &path),
        // A file with nothing to download it from: it was moved or deleted.
        None if entry.url.is_empty() => {
            remember_position();
            ui.player.stop();
            show_unloaded();
            ui.player_status.set_text("The file is no longer there");
            ui.player_status.set_visible(true);
        }
        None => {
            // Black screen rather than the previous video, paused, while this one downloads.
            remember_position();
            ui.player.stop();
            with(|state| state.awaiting_play = Some(entry.id.clone()));
            show_unloaded();
            ui.player_status.set_text(&downloading_status(&entry.id));
            ui.player_status.set_visible(true);
            show_pause_button(is_paused());
            show_player_controls();
            start_download(entry.clone());
        }
    }
}

/// Brings the seek bar to a video that isn't loaded, clearing what the previous one left.
fn show_unloaded() {
    let ui = ui::get();
    ui.seeking.set(false);
    ui.storyboard.borrow_mut().clear();
    show_sponsor_marks(Vec::new());
    show_player_chapters();
    refresh_captions();
    show_position();
}

/// Writes the queue, the video in the player and where the queued videos were left off.
pub fn save_session() {
    remember_position();
    let (queue, playing, positions) = with(|state| {
        let queue: Vec<Entry> = state.queue.iter().map(|item| item.entry.clone()).collect();
        (queue, state.playing.clone(), state.positions.clone())
    });
    // The video playing may not be in the queue: one opened from a link or a file is not. Nor are
    // the ones other devices play.
    let positions = positions
        .into_iter()
        .filter(|(id, _)| {
            playing.as_ref().is_some_and(|entry| entry.id == *id)
                || queue.iter().any(|entry| entry.id == *id)
                || local_path(id).is_some()
        })
        .collect();
    let restricted = profile::restricted();
    let result = state::update(|state| {
        *state.session_mut(restricted) = state::Session {
            queue,
            playing,
            positions,
        };
    });
    if let Err(error) = result {
        crate::log::warning!("Cannot write the state: {error}");
    }
}

/// Brings back the queue and the player as they were left, the video paused.
fn restore_session() {
    let saved = state::get().session_mut(profile::restricted()).clone();
    let positions = saved.positions;
    with(|state| {
        state.queue = saved
            .queue
            .into_iter()
            .filter(video_allowed)
            .map(|entry| QueueItem {
                watched: positions
                    .get(&entry.id)
                    .is_some_and(|position| *position > WATCHED_SECONDS),
                entry,
                state: QueueState::Waiting,
                played_through: false,
            })
            .collect();
        state.positions = positions;
    });
    pump_queue();
    let queued: Vec<Entry> = with(|state| state.queue.iter().map(|i| i.entry.clone()).collect());
    for entry in &queued {
        fetch_original_title(entry);
    }

    if let Some(entry) = saved.playing.filter(video_allowed) {
        with(|state| state.start_paused = Some(entry.id.clone()));
        play(entry);
    }
}

/// Keeps where the video in the player is, to go back to it later.
fn remember_position() {
    let ui = ui::get();
    let Some(id) = ui.player.id() else {
        return;
    };

    // A seek to where the video was left off is still queued, and the player is not there yet:
    // the position it has now is not where the video was, keep the one waiting to be restored.
    if with(|state| {
        state
            .pending_seek
            .as_ref()
            .is_some_and(|(pending, _)| *pending == id)
    }) {
        return;
    }

    let (position, duration) = (ui.player.position(), ui.player.duration());
    with(|state| {
        // A video that played to its end starts over.
        if duration > 0.0 && position < duration - 1.0 {
            state.positions.insert(id, position);
        } else if duration > 0.0 {
            state.positions.remove(&id);
        }
    });
}

fn start_playback(entry: &Entry, path: &std::path::Path) {
    crate::log::info!("loading {} in the player", path.display());
    let ui = ui::get();
    remember_position();
    apply_caption_mode(Some(&entry.id));
    ui.player.load(entry, &path.to_string_lossy());
    let paused = with(|state| state.start_paused.take()).as_deref() == Some(&entry.id);
    if paused {
        ui.player.set_paused(true);
    }
    show_player_controls();
    with(|state| {
        if state.pending_seek.as_ref().map(|(id, _)| id) != Some(&entry.id) {
            state.chapter_stop = None;
            state.pending_seek = state
                .positions
                .get(&entry.id)
                .map(|&position| (entry.id.clone(), position));
        }
    });
    request_captions();
    show_position();
    show_player_chapters();
    show_sponsor_marks(Vec::new());
    ui.storyboard.borrow_mut().clear();
    send(Request::Storyboard {
        id: entry.id.clone(),
        video: path.to_path_buf(),
    });
    if settings::get().skip_sponsors && !entry.url.is_empty() {
        if let Some(segments) = with(|state| state.segments.get(&entry.id).cloned()) {
            show_sponsor_marks(segments.clone());
            ui.player.set_skips(segments);
        }
        let lookup = with(|state| state.segment_lookups.insert(entry.id.clone()));
        if lookup {
            send(Request::Segments {
                id: entry.id.clone(),
            });
        }
    }
    ui.player_status.set_visible(false);
    ui.paused.set(paused);
    refresh_queue();
    save_session();
}

/// Whether the video playing, or the one that starts once it downloads, is paused. Nothing loaded
/// counts as paused.
fn is_paused() -> bool {
    let ui = ui::get();
    if ui.player.id().is_some() {
        return ui.player.is_paused();
    }
    with(|state| match &state.playing {
        Some(entry) if state.awaiting_play.as_deref() == Some(entry.id.as_str()) => {
            state.start_paused.as_deref() == Some(entry.id.as_str())
        }
        _ => true,
    })
}

/// Shows whether the video is paused on the button of the player.
fn show_pause_button(paused: bool) {
    ui::get().paused.set(paused);
}

/// What the player says while it waits for the video to download, which can be paused first.
fn downloading_status(id: &str) -> String {
    let (progress, paused) = with(|state| {
        (
            state.progress.get(id).copied(),
            state.start_paused.as_deref() == Some(id),
        )
    });
    let mut status = match progress {
        Some(fraction) => format!("Downloading… {:.0}%", fraction * 100.0),
        None => "Downloading…".to_string(),
    };
    if paused {
        status.push_str(" · Paused");
    }
    status
}

/// Pauses or resumes, from the desktop: the ultra strict mode leaves it only pausing.
pub fn toggle_pause() {
    if is_paused() && locked_by_remote() {
        return;
    }
    flip_pause();
}

fn flip_pause() {
    let ui = ui::get();
    if ui.player.id().is_some() {
        if !ui.player.is_paused() {
            remember_position();
        }
        ui.player.set_paused(!ui.player.is_paused());
        crate::log::info!("paused: {}", ui.player.is_paused());
        save_session();
        tick();
        show_player_controls();
        return;
    }

    // The video chosen may still be downloading: it starts paused once it is ready.
    let paused = with(|state| {
        let id = state.awaiting_play.clone()?;
        if state.start_paused.as_deref() == Some(&id) {
            state.start_paused = None;
            Some(false)
        } else {
            state.start_paused = Some(id);
            Some(true)
        }
    });
    let Some(paused) = paused else {
        return;
    };
    crate::log::info!("paused: {paused}");
    show_pause_button(paused);
    if let Some(id) = playing_id() {
        ui.player_status.set_text(&downloading_status(&id));
    }
    save_session();
    show_player_controls();
}

/// Closes the player from the desktop, which the ultra strict mode leaves to the remote.
pub fn stop() {
    if !locked_by_remote() {
        stop_player();
    }
}

/// Closes the player entirely, unlike pausing.
pub fn stop_player() {
    crate::log::info!("stopping the player");
    let playing = playing_id();
    // Stopping starts the video over, but the other videos of the queue keep where they were.
    if let Some(id) = &playing {
        with(|state| state.positions.remove(id));
    }
    unload_player();
    if let Some(id) = playing {
        drop_played_through(&id);
    }
    save_session();
}

fn unload_player() {
    let ui = ui::get();
    ui.theater.set(false);
    leave_fullscreen(&ui);
    dock_player(&ui);
    apply_immersive();
    ui.player.stop();
    refresh_captions();
    with(|state| {
        state.playing = None;
        state.awaiting_play = None;
        state.start_paused = None;
        state.chapter_stop = None;
        state.pending_seek = None;
    });
    ui.player_status.set_visible(false);
    ui.shortcuts.set(false);
    ui.player_frame.set_visible(false);
    ui.paused.set(false);
    refresh_queue();
}

pub fn set_speed(speed: f64) {
    ui::get().player.set_speed(speed);
    remember_playback(|state| state.speed = Some(speed));
}

/// `volume` goes from 0 to 1.
pub fn set_volume(volume: f64) {
    let player = &ui::get().player;
    player.set_volume(volume * 100.0);
    if !player.is_casting() {
        remember_playback(|state| state.volume = Some(volume));
    }
}

/// Writes the volume or the speed to the state, unless nothing changed.
fn remember_playback(change: impl Fn(&mut state::State)) {
    let mut before = state::get();
    change(&mut before);
    let now = state::get();
    if (before.volume, before.speed, before.caption_mode)
        == (now.volume, now.speed, now.caption_mode)
    {
        return;
    }
    if let Err(error) = state::update(change) {
        crate::log::warning!("Cannot write the state: {error}");
    }
}

/// Puts the volume and the speed back as they were left.
fn restore_playback() {
    let saved = state::get();
    if let Some(volume) = saved.volume {
        ui::select_volume(volume.clamp(0.0, 1.0));
    }
    if let Some(speed) = saved.speed {
        ui::select_speed(speed.clamp(ui::MIN_SPEED, ui::MAX_SPEED));
    }
    apply_caption_mode(None);
}

/// What the subtitle choice of the player's settings says.
pub fn caption_mode_label(mode: CaptionMode) -> String {
    match mode {
        CaptionMode::Off => "No subtitles".to_string(),
        CaptionMode::Original => "Original subtitles".to_string(),
        CaptionMode::Default => match settings::language() {
            Some(language) => format!("{} subtitles", format::language_name(&language)),
            None => "Subtitles in the default language".to_string(),
        },
    }
}

/// The thumbnails option changed, so the pictures kept are of the other kind. Everything
/// on screen asks for its thumbnail again, the rest when it is shown.
pub fn thumbnails_changed() {
    with(|state| {
        state.thumbnails = [HashMap::new(), HashMap::new()];
        state.thumbnails_requested.clear();
    });
}

/// What mpv should prefer when picking a caption track: the language of the mode.
fn caption_slang(mode: CaptionMode, id: Option<&str>) -> String {
    let plain = |language: &str| language.split('-').next().unwrap_or(language).to_string();
    match mode {
        CaptionMode::Off => String::new(),
        CaptionMode::Default => settings::language().map(|l| plain(&l)).unwrap_or_default(),
        CaptionMode::Original => id
            .and_then(|id| {
                with(|state| {
                    state
                        .infos
                        .get(&format!("v:{id}"))
                        .and_then(|info| info.language.clone())
                })
            })
            .map(|l| plain(&l))
            .unwrap_or_default(),
    }
}

/// Tells the player which captions to go for, for the video `id` it is about to play or the one
/// it is playing.
fn apply_caption_mode(id: Option<&str>) {
    let ui = ui::get();
    let mode = state::get().caption_mode;
    let current = ui.player.id();
    let id = id.or(current.as_deref());
    ui.player
        .set_captions(mode != CaptionMode::Off, &caption_slang(mode, id));
}

/// Picks which captions to download and show.
pub fn set_caption_mode(mode: CaptionMode) {
    crate::log::info!("caption mode: {mode:?}");
    remember_playback(|state| state.caption_mode = mode);
    apply_caption_mode(None);
    refresh_captions();
    request_captions();
    player_message(&caption_mode_label(mode));
}

/// Asks for the captions of the video playing, for the mode that is set. They are loaded into
/// the player when they come, see `Response::Captions`.
fn request_captions() {
    let mode = state::get().caption_mode;
    let Some(entry) = with(|state| state.playing.clone()).filter(|entry| !entry.url.is_empty())
    else {
        return;
    };
    if mode == CaptionMode::Off {
        return;
    }
    if let Some(video) = local_path(&entry.id) {
        send(Request::Captions { entry, video, mode });
    }
}

/// Goes to the next choice of subtitles, from the keyboard.
pub fn toggle_captions() {
    let mode = match state::get().caption_mode {
        CaptionMode::Off => CaptionMode::Original,
        CaptionMode::Original if settings::language().is_some() => CaptionMode::Default,
        _ => CaptionMode::Off,
    };
    set_caption_mode(mode);
}

/// Picks a row of the subtitles list: the first one turns them off, the others are the tracks
/// of the video, which only change what is shown for it.
pub fn pick_caption(row: usize) {
    crate::log::info!("caption row picked: {row}");
    let ui = ui::get();
    let track = row.checked_sub(1).and_then(|index| {
        ui.caption_tracks
            .borrow()
            .0
            .get(index)
            .map(|track| track.id)
    });
    app::later(|app, _| app.close("captions"));
    match track {
        Some(id) => ui.player.select_caption(id),
        None => set_caption_mode(CaptionMode::Off),
    }
    refresh_captions();
}

/// Brings the list of caption tracks up to date with the file playing.
fn refresh_captions() {
    let ui = ui::get();
    let now = ui.player.caption_tracks();
    if *ui.caption_tracks.borrow() == now {
        return;
    }

    *ui.caption_tracks.borrow_mut() = now;
}

pub fn toggle_mute() {
    if locked_by_remote() {
        return;
    }
    let ui = ui::get();
    let muted = !ui.player.is_muted();
    ui.player.set_muted(muted);
    ui.muted.set(muted);
    player_message(if muted { "Muted" } else { "Unmuted" });
}

/// Moves the volume by `delta`, on the scale of 0 to 1.
pub fn change_volume(delta: f64) {
    if locked_by_remote() {
        return;
    }
    let ui = ui::get();
    if ui.player.is_muted() {
        toggle_mute();
    }
    ui::select_volume((ui.volume.get() + delta).clamp(0.0, 1.0));
    player_message(&format!("Volume: {}%", (ui.volume.get() * 100.0).round()));
}

/// Makes the playback faster or slower by a step, whatever the speeds on offer.
pub fn step_speed(direction: i32) {
    let steps = (ui::current_speed() / ui::SPEED_STEP).round() + direction as f64;
    ui::select_speed((steps * ui::SPEED_STEP).clamp(ui::MIN_SPEED, ui::MAX_SPEED));
    show_speed();
}

fn show_speed() {
    player_message(&format!("Speed: {}×", ui::current_speed()));
}

pub fn reset_speed() {
    ui::select_speed(1.0);
    show_speed();
}

pub fn step_frame(forward: bool) {
    let ui = ui::get();
    ui.player.step_frame(forward);
    player_message(if forward {
        "Next frame"
    } else {
        "Previous frame"
    });
}

/// Jumps to the start of the next chapter, or of the current one if it was left a while ago.
pub fn step_chapter(direction: i32) {
    let Some(id) = playing_id() else {
        return;
    };
    let chapters = chapters_of(&id);
    let (position, _) = playback();
    let current = chapters
        .iter()
        .rposition(|chapter| chapter.start <= position);
    let target = match (current, direction) {
        (None, d) if d > 0 => Some(0),
        (None, _) => None,
        (Some(i), d) if d > 0 => Some(i + 1),
        (Some(i), _) if position - chapters[i].start > 3.0 => Some(i),
        (Some(i), _) => i.checked_sub(1),
    };
    match target {
        Some(i) if i < chapters.len() => {
            seek_to(chapters[i].start);
            player_message(&chapters[i].title);
        }
        _ if direction < 0 => seek_to(0.0),
        _ => {}
    }
}

/// Plays the next or the previous video of the queue that is ready.
pub fn queue_step(direction: i32) {
    if locked_by_remote() {
        return;
    }
    let ui = ui::get();
    let Some(id) = ui.player.id() else {
        return;
    };
    let target = with(|state| {
        let position = state.queue.iter().position(|item| item.entry.id == id)?;
        let ready = |item: &&QueueItem| {
            matches!(item.state, QueueState::Ready) && video_allowed(&item.entry)
        };
        if direction > 0 {
            state.queue[position + 1..].iter().find(ready)
        } else {
            state.queue[..position].iter().rev().find(ready)
        }
        .map(|item| item.entry.clone())
    });
    match target {
        Some(entry) => play(entry),
        None => player_message(if direction > 0 {
            "No next video in the queue"
        } else {
            "No previous video in the queue"
        }),
    }
}

pub fn seek(fraction: f64) {
    let (_, duration) = playback();
    if duration > 0.0 {
        with(|state| state.chapter_stop = None);
        seek_to(fraction * duration);
    }
}

/// Where the chosen video is, or will start once it loads, and how long it is.
fn playback() -> (f64, f64) {
    let player = &ui::get().player;
    let Some(entry) = with(|state| state.playing.clone()) else {
        return (0.0, 0.0);
    };
    let loaded = player.id().as_deref() == Some(&entry.id);
    let duration = if loaded { player.duration() } else { 0.0 };
    let pending = with(|state| {
        state
            .pending_seek
            .as_ref()
            .filter(|(id, _)| *id == entry.id)
            .map(|(_, start)| *start)
    });
    if duration > 0.0 {
        return (pending.unwrap_or_else(|| player.position()), duration);
    }

    with(|state| {
        let start = pending
            .or_else(|| state.positions.get(&entry.id).copied())
            .unwrap_or(0.0);
        let duration = entry.duration.or_else(|| {
            let key = Page::Video(entry.clone()).key();
            state.infos.get(&key).and_then(|info| info.entry.duration)
        });
        (start, duration.unwrap_or(0.0))
    })
}

/// Moves the chosen video, or where it will start if it isn't loaded yet.
fn seek_to(seconds: f64) {
    let player = &ui::get().player;
    let Some(id) = playing_id() else {
        return;
    };
    if player.id().as_deref() == Some(&id) && player.duration() > 0.0 {
        with(|state| state.pending_seek = None);
        player.seek_to(seconds);
        return;
    }
    with(|state| {
        state.positions.insert(id.clone(), seconds);
        state.pending_seek = Some((id.clone(), seconds));
    });
    show_position();
    refresh_queue_status(&id);
}

fn show_position() {
    let ui = ui::get();
    let (position, duration) = playback();
    ui.duration.set(duration);
    ui.time_label.set_text(&format!(
        "{} / {}",
        format::duration(position),
        format::duration(duration)
    ));
    // Don't fight the user dragging the slider.
    if !ui.seeking.get() {
        ui.seek.set(if duration > 0.0 {
            position / duration
        } else {
            0.0
        });
    }
}

/// Takes the whole screen, with only the video in it. Theater mode and fullscreen are separate.
pub fn toggle_fullscreen() {
    let ui = ui::get();
    let fullscreen = !ui.fullscreen.get();
    // The player may still be waiting for the video to download.
    if fullscreen && !ui.player_frame.is_visible() {
        return;
    }

    if !ui.popout.get() {
        ui.theater.set(false);
    }
    if fullscreen {
        ui.was_fullscreen.set(video_window(&ui).fullscreen.get());
        ui.fullscreen.set(true);
        set_window_fullscreen(&ui, true);
    } else {
        leave_fullscreen(&ui);
    }
    apply_immersive();
    show_player_controls();
}

/// Fills the window with the video, leaving fullscreen when it was on.
pub fn toggle_theater() {
    let ui = ui::get();
    if ui.popout.get() {
        return;
    }
    if ui.theater.get() {
        leave_theater();
        return;
    }
    if !ui.player_frame.is_visible() {
        return;
    }

    // Theater mode is the window, not the screen.
    leave_fullscreen(&ui);
    ui.theater.set(true);
    apply_immersive();
    show_player_controls();
}

/// Moves the video into a window of its own, or back into the queue sidebar.
pub fn toggle_popout() {
    let ui = ui::get();
    if ui.popout.get() {
        dock_player(&ui);
        apply_immersive();
        return;
    }
    if !ui.player_frame.is_visible() {
        return;
    }
    pop_out(&ui);
}

/// The window the video is in, its own when it is popped out.
fn video_window(ui: &Ui) -> &ui::Window {
    if ui.popout.get() {
        &ui.popout_window
    } else {
        &ui.window
    }
}

fn set_window_fullscreen(ui: &Ui, fullscreen: bool) {
    if ui.popout.get() {
        app::later_popout(move |_, tx| tx.set_full_screen(fullscreen));
    } else {
        app::later(move |_, tx| tx.set_full_screen(fullscreen));
    }
}

fn pop_out(ui: &Ui) {
    crate::log::info!("popping the player out");
    // A window of its own, free of this one's layout and fullscreen.
    ui.theater.set(false);
    leave_fullscreen(ui);
    ui.popout.set(true);
    ui.popout_window.fullscreen.set(false);
    apply_immersive();
    crate::view::open_popout();
    show_player_controls();
}

/// Takes the video out of its own window, if it has one, and closes that.
fn dock_player(ui: &Ui) {
    if !ui.popout.replace(false) {
        return;
    }
    crate::log::info!("docking the player back");
    // The fullscreen of the video was its window's, which is going away.
    ui.fullscreen.set(false);
    crate::view::close_popout();
}

/// The window of the video was closed, which leaves the video playing in the sidebar.
pub fn popout_closed() {
    dock_player(&ui::get());
    apply_immersive();
}

/// Back to a normal window, whatever mode the video was in. False when it was a normal one already.
fn exit_immersive() -> bool {
    let ui = ui::get();
    if !ui.fullscreen.get() && !ui.theater.get() {
        return false;
    }

    ui.theater.set(false);
    leave_fullscreen(&ui);
    apply_immersive();
    true
}

/// Takes the video out of fullscreen, keeping the window fullscreen if it was before the video.
fn leave_fullscreen(ui: &Ui) {
    if ui.fullscreen.replace(false) && !ui.was_fullscreen.get() {
        set_window_fullscreen(ui, false);
    }
}

/// Closes the list of shortcuts, or else leaves theater mode and fullscreen. False when there was
/// nothing to close.
pub fn escape() -> bool {
    let ui = ui::get();
    if ui.shortcuts.get() {
        hide_shortcuts();
        return true;
    }
    exit_immersive()
}

/// Leaves theater mode, which the button floating over the video does.
pub fn leave_theater() {
    let ui = ui::get();
    ui.theater.set(false);
    leave_fullscreen(&ui);
    apply_immersive();
}

/// Theater mode and fullscreen leave only the player in the window. The library sidebar doesn't
/// come back after, the queue does.
fn apply_immersive() {
    let ui = ui::get();
    let immersive = ui.immersive();
    if with(|state| std::mem::replace(&mut state.immersive, immersive)) != immersive && immersive {
        ui.subs_toggle.set_active(false);
        ui.queue_toggle.set_active(true);
    }
}

/// The window left or entered fullscreen, maybe on its own, for instance from the compositor.
pub fn fullscreen_changed() {
    let ui = ui::get();
    let fullscreen = video_window(&ui).fullscreen.get();
    if ui.popout.get() {
        // A window with only the video in it is fullscreen for the video.
        ui.fullscreen.set(fullscreen);
    } else if !fullscreen {
        // The window leaving fullscreen takes the video out of it too, while the window entering
        // it on its own leaves the video where it was.
        ui.fullscreen.set(false);
    }
    apply_immersive();
}

/// Called a few times a second to keep the player controls up to date.
pub fn tick() {
    let ui = ui::get();
    if ui.player.id().is_none() {
        return;
    }
    show_position();
    let (position, duration) = (ui.player.position(), ui.player.duration());
    if duration > 0.0 {
        let id = ui.player.id();
        let start = with(|state| {
            state
                .pending_seek
                .take_if(|(pending, _)| Some(&*pending) == id.as_ref())
        });
        if let Some((_, start)) = start {
            ui.player.seek_to(start);
        }
    }
    if with(|state| {
        state
            .chapter_stop
            .is_some_and(|stop| position >= stop - 0.05)
    }) {
        with(|state| state.chapter_stop = None);
        ui.player.set_paused(true);
    }
    if let Some(id) = ui.player.id() {
        refresh_queue_status(&id);
        if duration > 0.0 && position > WATCHED_SECONDS {
            mark_watched_seconds(&id);
        }
        if duration > 0.0 && position >= duration * WATCHED_FRACTION {
            watched_through(&id);
        }
    }
    ui.paused.set(ui.player.is_paused());

    ui.player.add_pending_captions();
    refresh_captions();

    if ui.player.take_ended() {
        let id = ui.player.id();
        if let Some(id) = &id {
            with(|state| state.positions.remove(id));
        }
        play_next_in_queue();
        if let Some(id) = &id {
            drop_watched(id);
        }
    }
}

fn play_next_in_queue() {
    let ui = ui::get();
    let Some(id) = ui.player.id() else {
        return;
    };

    let next = with(|state| {
        let position = state.queue.iter().position(|item| item.entry.id == id)?;
        state.queue[position + 1..]
            .iter()
            .find(|item| matches!(item.state, QueueState::Ready) && video_allowed(&item.entry))
            .map(|item| item.entry.clone())
    });

    match next {
        Some(next) => play(next),
        None => stop_player(),
    }
}

// Remote control

/// What the phone remote shows: the video in the player and the queue.
pub fn remote_status() -> crate::remote::Status {
    let ui = ui::get();
    let paused = is_paused();
    let (position, duration) = playback();
    let (volume, speed) = (ui.volume.get(), ui::current_speed());
    let (captions, caption) = {
        let (tracks, selected) = &*ui.caption_tracks.borrow();
        (
            tracks
                .iter()
                .map(|track| (track.id, track.label.clone()))
                .collect(),
            selected.unwrap_or(-1),
        )
    };
    let size = with(|state| {
        state
            .playing
            .as_ref()
            .and_then(|entry| state.picked.get(&entry.id).copied())
    })
    .unwrap_or(settings::get().max_height);
    let feed = if profile::restricted() {
        Vec::new()
    } else {
        subscriptions::feed()
            .iter()
            .filter(|entry| !muted::hides(entry))
            .take(30)
            .map(crate::remote::hit)
            .collect()
    };
    let chapters = playing_id()
        .map(|id| chapters_of(&id))
        .unwrap_or_default()
        .into_iter()
        .map(|chapter| (chapter.title, chapter.start))
        .collect();
    with(|state| crate::remote::Status {
        feed,
        volume,
        speed,
        size,
        captions,
        caption,
        chapters,
        restricted: profile::restricted(),
        locked: profile::has_password(),
        ultra_strict: profile::ultra_strict_set(),
        show_restricted_controls: settings::get().show_restricted_controls,
        playing: state.playing.as_ref().map(|entry| entry.id.clone()),
        title: state
            .playing
            .as_ref()
            .map(|entry| entry.title.clone())
            .unwrap_or_default(),
        channel: state
            .playing
            .as_ref()
            .map(|entry| entry.channel.clone())
            .unwrap_or_default(),
        paused,
        position,
        duration,
        queue: state
            .queue
            .iter()
            .map(|item| crate::remote::QueueRow {
                id: item.entry.id.clone(),
                title: item.entry.title.clone(),
                channel: item.entry.channel.clone(),
                state: match item.state {
                    QueueState::Waiting => "waiting",
                    QueueState::Downloading => "downloading",
                    QueueState::Ready => "ready",
                    QueueState::Failed(_) => "failed",
                },
            })
            .collect(),
    })
}

/// Sets the volume from 0 to 1, as the slider of the player does.
pub fn remote_volume(volume: f64) {
    ui::select_volume(volume.clamp(0.0, 1.0));
}

pub fn remote_volume_by(change: f64) {
    remote_volume(ui::get().volume.get() + change);
}

pub fn remote_speed(speed: f64) {
    ui::select_speed(speed.clamp(ui::MIN_SPEED, ui::MAX_SPEED));
}

/// Shows a caption track by its id, or none with `-1`.
pub fn remote_caption(id: i64) {
    let row = ui::get()
        .caption_tracks
        .borrow()
        .0
        .iter()
        .position(|track| track.id == id)
        .map_or(0, |index| index + 1);
    pick_caption(row);
}

/// Plays, resuming the video in the player or else starting the one that was left or the first
/// of the queue.
pub fn remote_play() {
    let ui = ui::get();
    let waiting = with(|state| state.awaiting_play.is_some());
    if ui.player.id().is_some() || waiting {
        if is_paused() {
            flip_pause();
        }
        return;
    }
    let entry = with(|state| {
        state
            .playing
            .clone()
            .or_else(|| state.queue.first().map(|item| item.entry.clone()))
    });
    if let Some(entry) = entry {
        play(entry);
    }
}

/// Pauses or resumes as the phone shows it: a video still downloading to start playing counts as
/// playing, so it can be paused before it starts.
pub fn remote_toggle() {
    if is_paused() {
        remote_play();
    } else {
        remote_pause();
    }
}

pub fn remote_pause() {
    if !is_paused() {
        flip_pause();
    }
}

/// Plays a video of the queue.
pub fn queue_play(id: &str) {
    let entry = with(|state| {
        state
            .queue
            .iter()
            .find(|item| item.entry.id == id)
            .map(|item| item.entry.clone())
    });
    if let Some(entry) = entry {
        play(entry);
    }
}

// Queue

pub fn queue_current() {
    if let Page::Video(entry) = current() {
        queue_add(entry);
    }
}

/// Plays a video right away, from a listing: it joins the queue, as with the Play button of its page.
pub fn play_now(entry: Entry) {
    if locked_by_remote() {
        return;
    }
    if video_allowed(&entry) {
        enqueue(entry.clone());
    }
    play(entry);
}

/// Whether the video can be added to the queue from the desktop.
pub fn can_queue(id: &str) -> bool {
    !profile::ultra_strict() && with(|state| state.queue.iter().all(|item| item.entry.id != id))
}

pub fn queue_add(entry: Entry) {
    if !locked_by_remote() {
        remote_queue_add(entry);
    }
}

/// Adds a video to the queue, which the ultra strict mode lets the remote do.
pub fn remote_queue_add(entry: Entry) {
    if !video_allowed(&entry) {
        toast("This video is not available in the restricted mode");
        return;
    }

    if !enqueue(entry) {
        toast("Already in the queue");
    }
}

/// Queues a video somebody sent, once it is known whether the restricted mode allows its channel.
pub fn queue_received(entry: Entry, sender: &str) {
    if profile::ultra_strict() || video_allowed(&entry) {
        place_received(entry, sender);
        return;
    }
    let key = Page::Video(entry.clone()).key();
    let info = with(|state| state.infos.get(&key).cloned());
    if let Some(info) = info {
        place_received(with_details(entry, &info), sender);
        return;
    }
    let url = entry.url.clone();
    with(|state| state.received.push((entry, sender.to_string())));
    send(Request::Info { key, url });
}

fn with_details(entry: Entry, info: &VideoInfo) -> Entry {
    Entry {
        id: entry.id,
        url: entry.url,
        ..info.entry.clone()
    }
}

/// Queues the received videos that were waiting for these details.
fn received_details(key: &str, info: Option<&VideoInfo>) {
    let waiting: Vec<_> = with(|state| {
        state
            .received
            .extract_if(.., |(entry, _)| Page::Video(entry.clone()).key() == key)
            .collect()
    });
    for (entry, sender) in waiting {
        let entry = match info {
            Some(info) => with_details(entry, info),
            None => entry,
        };
        place_received(entry, &sender);
    }
}

/// Puts a received video in the queue, or in the one of the normal mode if this mode can't have it.
fn place_received(entry: Entry, sender: &str) {
    if !profile::ultra_strict() && video_allowed(&entry) {
        let url = entry.url.clone();
        toast(&if enqueue(entry) {
            format!("Added to the queue, from {sender}: {url}")
        } else {
            format!("{sender} sent a video already in the queue: {url}")
        });
        return;
    }

    crate::log::info!("adding {} to the queue of the normal mode", entry.id);
    let result = state::update(|state| {
        let queue = &mut state.session_mut(false).queue;
        if queue.iter().all(|queued| queued.id != entry.id) {
            queue.push(entry);
        }
    });
    if let Err(error) = result {
        crate::log::warning!("Cannot write the state: {error}");
    }
    toast(&format!(
        "{sender} sent a video, it is in the queue outside the restricted mode"
    ));
}

pub fn share_current(target: &crate::flipflop::Target) {
    if let Page::Video(entry) = current() {
        crate::flipflop::share(target, &entry.url);
    }
}

/// Puts the video at the end of the queue, unless it is there already.
fn enqueue(entry: Entry) -> bool {
    crate::log::info!("adding {} to the queue", entry.id);
    let added = with(|state| {
        if state.queue.iter().any(|item| item.entry.id == entry.id) {
            return false;
        }
        state.queue.push(QueueItem {
            entry,
            state: QueueState::Waiting,
            played_through: false,
            watched: false,
        });
        true
    });

    if added {
        save_session();
        pump_queue();
        if let Some(entry) = with(|state| state.queue.last().map(|item| item.entry.clone())) {
            fetch_original_title(&entry);
        }
    }
    added
}

/// Asks for the details of a video unless they are known, the listings it came from may show a
/// translated title and the details have the original one, see `retitle`.
fn fetch_original_title(entry: &Entry) {
    if entry.url.is_empty() {
        return;
    }
    let key = Page::Video(entry.clone()).key();
    let ask =
        with(|state| !state.infos.contains_key(&key) && state.info_lookups.insert(key.clone()));
    if ask {
        send(Request::Info {
            key,
            url: entry.url.clone(),
        });
    }
}

/// Gives the videos of the queue, and the one playing, the original title from their details.
/// Returns whether any changed.
fn retitle(original: &Entry) -> bool {
    if original.title.is_empty() {
        return false;
    }
    with(|state| {
        let mut changed = false;
        let entries = state
            .queue
            .iter_mut()
            .map(|item| &mut item.entry)
            .chain(state.playing.as_mut());
        for entry in entries.filter(|entry| entry.id == original.id) {
            if entry.title != original.title {
                entry.title = original.title.clone();
                changed = true;
            }
        }
        changed
    })
}

pub fn queue_remove(id: &str) {
    crate::log::info!("removing {id} from the queue");
    // Taking out the video playing stops it first, as the stop button does.
    if playing_id().as_deref() == Some(id) {
        stop_player();
    }

    // A video watched even a little is part of the history when it leaves the queue.
    let watched = with(|state| {
        state
            .queue
            .iter()
            .find(|item| item.entry.id == id)
            .and_then(|item| {
                let position = state.positions.get(id).copied().unwrap_or(0.0);
                (item.watched || position > WATCHED_SECONDS).then(|| item.entry.clone())
            })
    });

    let wanted = with(|state| state.pending_saves.contains_key(id));
    let cancel = with(|state| {
        state.queue.retain(|item| item.entry.id != id);
        let downloading = state.queue_downloading.as_deref() == Some(id)
            || state.inflight.contains_key(id)
            || state.switching.as_deref() == Some(id);
        if state.queue_downloading.as_deref() == Some(id) {
            state.queue_downloading = None;
        }
        // A collection waiting for the download still needs it.
        downloading && !wanted && state.awaiting_play.as_deref() != Some(id)
    });

    save_session();
    if cancel {
        send(Request::Cancel { id: id.to_string() });
    }
    // What the download left is of no use once the video is out of the queue. The worker deletes
    // it too, once yt-dlp is stopped, in case it was still writing.
    if !wanted {
        let deleted = cache::delete_partials(id);
        if deleted > 0 {
            crate::log::info!("Deleted {deleted} unfinished downloads of {id}");
        }
    }
    pump_queue();

    if let Some(entry) = watched.filter(|entry| !history::is_watched(&entry.id)) {
        record_watched(&entry);
    }
}

/// Remembers that a video was played past [`WATCHED_SECONDS`], so that taking it out of the
/// queue puts it in the history.
fn mark_watched_seconds(id: &str) {
    with(|state| {
        if let Some(item) = state.queue.iter_mut().find(|item| item.entry.id == id) {
            item.watched = true;
        }
    });
}

/// The video in the player was played far enough to count as watched.
fn watched_through(id: &str) {
    let entry = with(|state| {
        if state.watched_through.as_deref() == Some(id) {
            return None;
        }
        state.watched_through = Some(id.to_string());
        if let Some(item) = state.queue.iter_mut().find(|item| item.entry.id == id) {
            item.played_through = true;
        }
        state.playing.clone().filter(|entry| entry.id == id)
    });
    if let Some(entry) = entry {
        record_watched(&entry);
    }
}

/// Puts a video in the history, with what watching it changes elsewhere.
fn record_watched(entry: &Entry) {
    // Files from the command line aren't YouTube videos.
    if entry.url.is_empty() {
        return;
    }
    crate::log::info!("{} was watched", entry.id);
    if let Err(error) = history::record(entry) {
        crate::log::warning!("Cannot write the history: {error}");
    }
    suggestions::watched(&entry.id);
    remove_suggestion(&entry.id);
    suggest_next();
    refresh_queue();
}

/// Takes the video out of the queue if it was played through.
fn drop_played_through(id: &str) {
    let played_through = with(|state| {
        state
            .queue
            .iter()
            .any(|item| item.entry.id == id && item.played_through)
    });
    if played_through {
        drop_watched(id);
    }
}

/// Takes a video that was just watched out of the queue, if the settings say so.
fn drop_watched(id: &str) {
    if !settings::get().remove_played_from_queue {
        return;
    }
    if with(|state| state.queue.iter().any(|item| item.entry.id == id)) {
        queue_remove(id);
    }
}

/// Needs two clicks: the first asks for confirmation, which lapses after a few seconds.
/// The video playing stays in the queue.
pub fn clear_queue() {
    if locked_by_remote() {
        return;
    }
    let clearing = &ui::get().clearing_queue;
    if !clearing.replace(true) {
        app::after(Duration::from_secs(5), || {
            ui::get().clearing_queue.set(false);
        });
        return;
    }

    clearing.set(false);
    let playing = playing_id();
    let ids: Vec<String> = with(|state| {
        state
            .queue
            .iter()
            .map(|item| item.entry.id.clone())
            .filter(|id| playing.as_deref() != Some(id))
            .collect()
    });
    for id in ids {
        queue_remove(&id);
    }
    refresh_queue();
}

/// Starts the next download of the queue, if none is going on.
fn pump_queue() {
    loop {
        let next = with(|state| {
            if state.queue_downloading.is_some() {
                return None;
            }
            state
                .queue
                .iter()
                .position(|item| matches!(item.state, QueueState::Waiting))
        });
        let Some(index) = next else {
            break;
        };

        let entry = with(|state| state.queue[index].entry.clone());
        // A file that is gone is left to the player to report.
        if local_path(&entry.id).is_some() || entry.url.is_empty() {
            with(|state| state.queue[index].state = QueueState::Ready);
            continue;
        }

        with(|state| {
            state.queue[index].state = QueueState::Downloading;
            state.queue_downloading = Some(entry.id.clone());
        });
        start_download(entry);
        break;
    }

    refresh_queue();
}

fn queue_status(state: &State, item: &QueueItem) -> String {
    let status = match &item.state {
        QueueState::Waiting => "Waiting".to_string(),
        QueueState::Downloading => match state.progress.get(&item.entry.id) {
            Some(fraction) => format!("Downloading {:.0}%", fraction * 100.0),
            None => "Downloading…".to_string(),
        },
        QueueState::Ready => "Ready".to_string(),
        QueueState::Failed(error) => return format!("Failed: {error}"),
    };

    // Where the video is left off, out of how long it is.
    let player = &ui::get().player;
    let (position, duration) = if player.id().as_deref() == Some(&item.entry.id) {
        (
            player.position(),
            Some(player.duration()).filter(|d| *d > 0.0),
        )
    } else {
        (
            state.positions.get(&item.entry.id).copied().unwrap_or(0.0),
            None,
        )
    };
    match duration.or(item.entry.duration) {
        Some(duration) => format!(
            "{status} · {} / {}",
            format::duration(position),
            format::duration(duration)
        ),
        None => status,
    }
}

/// Updates the subtitle of one row.
fn refresh_queue_status(id: &str) {
    let ui = ui::get();
    let Some(status) = with(|state| {
        let item = state.queue.iter().find(|item| item.entry.id == id)?;
        Some(queue_status(state, item))
    }) else {
        return;
    };

    let status = queue_subtitle(id, status, playing_id().as_deref());
    if let Some(row) = ui
        .queue
        .borrow_mut()
        .iter_mut()
        .find(|row| row.entry.id == id)
    {
        row.status = status;
    }
}

/// The subtitle of a row of the queue: its status, after whether it is playing or was watched.
fn queue_subtitle(id: &str, status: String, playing: Option<&str>) -> String {
    if playing == Some(id) {
        format!("Playing · {status}")
    } else if history::is_watched(id) {
        format!("Watched · {status}")
    } else {
        status
    }
}

/// The videos of the queue that are on disk.
pub fn queue_entries() -> Vec<Entry> {
    with(|state| state.queue.iter().map(|i| i.entry.clone()).collect())
}

/// Where a video was left, in seconds.
pub fn position_of(id: &str) -> f64 {
    with(|state| state.positions.get(id).copied().unwrap_or(0.0))
}

/// The description and the chapters of a video, if they were looked up.
pub fn details_of(id: &str) -> Option<(String, Vec<crate::fetch::Chapter>)> {
    with(|state| {
        let info = state.infos.get(&format!("v:{id}"))?;
        Some((info.description.clone(), info.chapters.clone()))
    })
}

/// Notes how far a video was played by another device, `stopped` once it is done with it.
pub fn played_elsewhere(entry: &Entry, position: f64, stopped: bool) {
    let through = entry
        .duration
        .is_some_and(|duration| duration > 0.0 && position >= duration * WATCHED_FRACTION);
    // The player here knows better where its own video is.
    let here = playing_id().as_deref() == Some(&entry.id);
    if !here {
        with(|state| {
            if through {
                state.positions.remove(&entry.id);
            } else if position > 0.0 {
                state.positions.insert(entry.id.clone(), position);
            }
        });
    }
    if position > WATCHED_SECONDS && !history::is_watched(&entry.id) {
        record_watched(entry);
    }
    if stopped {
        if through && !here {
            drop_watched(&entry.id);
        }
        save_session();
        refresh_queue();
    }
}

/// Puts a video in the history or takes it out, for another device.
pub fn set_watched(entry: &Entry, watched: bool) {
    with(|state| state.positions.remove(&entry.id));
    if watched {
        if !history::is_watched(&entry.id) {
            record_watched(entry);
        }
    } else if let Err(error) = history::remove(&entry.id) {
        crate::log::warning!("Cannot write the history: {error}");
    }
    save_session();
    refresh_queue();
}

/// The video chosen to play, which may still be downloading, unlike the one loaded in the player.
pub fn playing_id() -> Option<String> {
    with(|state| state.playing.as_ref().map(|entry| entry.id.clone()))
}

pub fn refresh_queue() {
    let playing = playing_id();
    let items: Vec<(Entry, String)> = with(|state| {
        state
            .queue
            .iter()
            .map(|item| (item.entry.clone(), queue_status(state, item)))
            .collect()
    });
    *ui::get().queue.borrow_mut() = items
        .into_iter()
        .map(|(entry, status)| QueueRow {
            status: queue_subtitle(&entry.id, status, playing.as_deref()),
            entry,
        })
        .collect();
}

/// Moves a video of the queue to the place of another one.
pub fn queue_move(id: &str, onto: &str) {
    let moved = with(|state| {
        let from = state.queue.iter().position(|item| item.entry.id == id)?;
        let to = state.queue.iter().position(|item| item.entry.id == onto)?;
        if from == to {
            return None;
        }
        let item = state.queue.remove(from);
        state.queue.insert(to, item);
        Some(())
    });

    if moved.is_some() {
        save_session();
        refresh_queue();
    }
}

/// Takes a video out of the queue, for the remote.
pub fn remote_queue_remove(id: &str) {
    queue_remove(id);
}

/// Moves a video of the queue a place up, `-1`, or down, `1`, for the remote.
pub fn remote_queue_shift(id: &str, direction: i32) {
    let onto = with(|state| {
        let from = state.queue.iter().position(|item| item.entry.id == id)?;
        let to = from.checked_add_signed(direction as isize)?;
        state.queue.get(to).map(|item| item.entry.id.clone())
    });
    if let Some(onto) = onto {
        queue_move(id, &onto);
    }
}

// Sidebars

/// Opens the sidebars that were open last time.
fn restore_sidebars() {
    let ui = ui::get();
    let saved = state::get();
    ui.queue_toggle.set_active(saved.queue_sidebar_open);
    ui.subs_toggle
        .set_active(saved.subscriptions_sidebar_open && !profile::restricted());
    let [docked, floating] = ui.queue_fractions.get();
    let fraction = |saved: Option<f64>, usual| saved.map_or(usual, |fraction| fraction as f32);
    ui.queue_fractions.set([
        fraction(saved.queue_sidebar_fraction, docked),
        fraction(saved.queue_overlay_fraction, floating),
    ]);
}

/// Opens or closes a sidebar for the user, which is remembered.
fn toggle_sidebar(toggle: &Part, change: fn(&mut state::State, bool)) {
    let open = !toggle.is_active();
    toggle.set_active(open);
    if let Err(error) = state::update(|state| change(state, open)) {
        crate::log::warning!("Cannot write the state: {error}");
    }
}

pub fn toggle_queue_sidebar() {
    toggle_sidebar(&ui::get().queue_toggle, |state, open| {
        state.queue_sidebar_open = open
    });
}

pub fn toggle_library_sidebar() {
    toggle_sidebar(&ui::get().subs_toggle, |state, open| {
        state.subscriptions_sidebar_open = open
    });
}

/// Remembers how wide the queue sidebar was made.
pub fn remember_queue_width() {
    let [docked, floating] = ui::get().queue_fractions.get();
    if let Err(error) = state::update(|state| {
        state.queue_sidebar_fraction = Some(docked.into());
        state.queue_overlay_fraction = Some(floating.into());
    }) {
        crate::log::warning!("Cannot write the state: {error}");
    }
}

// Subscriptions

pub fn unsubscribe(id: &str) {
    crate::log::info!("unsubscribing from {id}");
    if let Err(error) = subscriptions::unsubscribe(id) {
        toast(&format!("Could not save the subscriptions: {error}"));
    }
    refresh_subscriptions();
    update_subscribe_button();
    if matches!(current(), Page::Home) {
        show_feed();
    }
}

/// Subscribes to the channel on screen, or unsubscribes from it. On the page of a person, starts
/// or stops following their recommendations.
pub fn toggle_subscription() {
    let page = current();
    if let Page::Person { pubkey } = &page {
        toggle_follow(pubkey);
        return;
    }
    let Page::Channel { id, name, .. } = page else {
        return;
    };

    if subscriptions::is_subscribed(&id) {
        unsubscribe(&id);
        return;
    }

    crate::log::info!("subscribing to {id}");
    if let Err(error) = subscriptions::subscribe(Subscription {
        id: id.clone(),
        name: name.clone(),
        language: None,
    }) {
        toast(&format!("Could not save the subscriptions: {error}"));
    }
    subscribed(&id);
    refresh_subscriptions();
    update_subscribe_button();
}

/// Subscribes to the channels of a file exported from elsewhere (see `subscriptions::parse_import`).
pub fn import_subscriptions() {
    let options = rune::FileDialogOptions {
        title: "Import Subscriptions".to_string(),
        ..Default::default()
    }
    .filter(
        "Subscriptions (CSV, JSON, FreeTube)",
        &["csv", "json", "db"],
    )
    .filter("All files", &["*"]);
    app::later(move |_, tx| {
        tx.open_file(options, |_: &mut app::App, answer, _| match answer {
            Ok(Some(path)) => import_subscriptions_from(&path),
            Ok(None) => {}
            Err(error) => toast(&format!("Could not ask for the file: {error}")),
        });
    });
}

fn import_subscriptions_from(path: &std::path::Path) {
    let found = match std::fs::read(path) {
        Ok(bytes) => subscriptions::parse_import(&String::from_utf8_lossy(&bytes)),
        Err(error) => {
            toast(&format!("Could not read the file: {error}"));
            return;
        }
    };
    if found.is_empty() {
        toast("No YouTube channels found in the file");
        return;
    }
    let total = found.len();
    // The ones without a name are subscribed to once it is found.
    let (named, unnamed): (Vec<_>, Vec<_>) = found.into_iter().partition(|s| !s.name.is_empty());
    let lookups: Vec<String> = unnamed
        .into_iter()
        .map(|subscription| subscription.id)
        .filter(|id| {
            !subscriptions::is_subscribed(id) && with(|state| state.name_lookups.insert(id.clone()))
        })
        .collect();
    let added = match subscriptions::subscribe_all(named) {
        Ok(added) => added,
        Err(error) => {
            toast(&format!("Could not save the subscriptions: {error}"));
            return;
        }
    };
    crate::log::info!(
        "imported {} of {total} subscriptions, looking up the names of {}",
        added.len(),
        lookups.len()
    );
    for subscription in &added {
        subscribed(&subscription.id);
    }
    for id in &lookups {
        send(Request::ChannelName { id: id.clone() });
    }
    if !added.is_empty() {
        subscriptions_changed();
    }

    let already = total - added.len() - lookups.len();
    let mut message = match (added.len(), lookups.len()) {
        (0, 0) => {
            toast("Already subscribed to all the channels in the file");
            return;
        }
        (0, looking) => format!("Looking up the names of {}", channel_count(looking)),
        (count, 0) => format!("Subscribed to {}", channel_count(count)),
        (count, looking) => format!(
            "Subscribed to {}, looking up the names of {looking} others",
            channel_count(count)
        ),
    };
    if already > 0 {
        message.push_str(&format!(", {already} already were"));
    }
    toast(&message);
}

/// The name of a channel imported without one was found, or not.
fn channel_named(id: String, result: Result<String, String>) {
    if !with(|state| state.name_lookups.remove(&id)) {
        return;
    }
    match result {
        Ok(name) => match subscriptions::subscribe(Subscription {
            id: id.clone(),
            name,
            language: None,
        }) {
            Ok(()) => {
                with(|state| state.named.0 += 1);
                subscribed(&id);
                subscriptions_changed();
            }
            Err(error) => {
                crate::log::warning!("Cannot save the subscriptions: {error}");
                with(|state| state.named.1 += 1);
            }
        },
        Err(error) => {
            crate::log::warning!("Cannot find the name of {id}: {error}");
            with(|state| state.named.1 += 1);
        }
    }

    let done = with(|state| {
        state
            .name_lookups
            .is_empty()
            .then(|| std::mem::take(&mut state.named))
    });
    match done {
        Some((count, 0)) => toast(&format!("Subscribed to {}", channel_count(count))),
        Some((0, failed)) => toast(&format!(
            "Could not find {} of the file",
            channel_count(failed)
        )),
        Some((count, failed)) => toast(&format!(
            "Subscribed to {}, could not find {failed} others",
            channel_count(count)
        )),
        None => {}
    }
}

/// Starts keeping up with a channel just subscribed to: what is kept of it is in the feed right
/// away, and its new videos are asked for.
fn subscribed(id: &str) {
    subscriptions::set_latest(id, channels::newest(id));
    let name = subscriptions::list()
        .into_iter()
        .find(|s| s.id == id)
        .map(|s| s.name)
        .unwrap_or_default();
    request_videos(id, &name);
}

/// Shows the subscriptions again after some were added.
fn subscriptions_changed() {
    refresh_subscriptions();
    update_subscribe_button();
    if matches!(current(), Page::Home) {
        show_feed();
    }
}

fn channel_count(count: usize) -> String {
    match count {
        1 => "1 channel".to_string(),
        count => format!("{count} channels"),
    }
}

fn toggle_follow(hex: &str) {
    let Ok(pubkey) = hex.parse::<ritualistic::PubKey>() else {
        return;
    };
    let followed = !social::is_followed(pubkey);
    crate::log::info!("following {hex}: {followed}");
    if let Err(error) = social::set_followed(pubkey, followed) {
        toast(&format!("Could not save the people followed: {error}"));
    }
    refresh_following();
    update_subscribe_button();
    if followed {
        social_sync();
    }
}

fn update_subscribe_button() {
    let ui = ui::get();
    let state = match current() {
        _ if profile::restricted() => None,
        Page::Channel { id, .. } => Some((
            subscriptions::is_subscribed(&id),
            "Unsubscribe",
            "Subscribe",
        )),
        Page::Person { pubkey } if settings::get().show_social => {
            pubkey.parse().ok().map(|pubkey| {
                (
                    social::is_followed(pubkey),
                    "Unfollow",
                    "Follow Recommendations",
                )
            })
        }
        _ => None,
    };

    ui.subscribe_button.set_visible(state.is_some());
    if let Some((subscribed, on, off)) = state {
        ui.subscribe_button
            .set_text(if subscribed { on } else { off });
        ui.subscribe_button.set_active(subscribed);
    }
}

/// Fills the sidebar.
fn refresh_subscriptions() {
    *ui::get().subscriptions.borrow_mut() = subscriptions::list();
}

/// The language the titles of a channel are asked for in: the one the user chose for it, or the
/// one it is in.
pub fn channel_language(id: &str) -> Option<String> {
    channels::chosen_language(id).or_else(|| original_language(id))
}

/// The language a channel is in, as found from its videos: the one kept with the subscription,
/// which is known without reading all its videos, or the one kept with them.
fn original_language(id: &str) -> Option<String> {
    subscriptions::language(id).or_else(|| channels::language(id))
}

/// Shows the language the channel shown is in, and the one chosen for its titles. Rumble has
/// its titles in one language only.
fn show_channel_language(id: &str) {
    if is_rumble(id) {
        return;
    }
    let ui = ui::get();
    let chosen = channels::chosen_language(id);
    let original = match original_language(id) {
        Some(code) => format!("Original ({})", format::language_name(&code)),
        // It is only looked up when there is none to ask for the titles in.
        None if chosen.is_some() || settings::get().skip_channel_language => {
            "Original (not looked up)".to_string()
        }
        None => "Original (not known yet)".to_string(),
    };
    let selected = chosen
        .and_then(|code| settings::YOUTUBE_LANGUAGES.iter().position(|c| *c == code))
        .map_or(0, |index| index + 1);
    ui.channel_language_choice.set_label(0, original);
    ui.channel_language_choice.set_selected(selected);
    // Only the one in charge of the restricted mode gets to change it.
    ui.channel_language.set_sensitive(!profile::restricted());
    ui.channel_language.set_visible(true);
}

/// The language at `index` of the choice was chosen for the titles of the channel shown, the
/// original one at 0. They are all asked for again in it.
pub fn channel_language_chosen(index: usize) {
    let Page::Channel { id, .. } = current() else {
        return;
    };
    let language = index
        .checked_sub(1)
        .and_then(|index| settings::YOUTUBE_LANGUAGES.get(index))
        .map(|code| code.to_string());
    if channels::chosen_language(&id) == language {
        return;
    }
    if let Err(error) = channels::choose_language(&id, language) {
        toast(&format!(
            "Could not save the language of the channel: {error}"
        ));
        return;
    }
    show_channel_language(&id);
    // A request going on asks in the language chosen before.
    if channels::is_pending(&id) {
        with(|state| state.relist.insert(id));
    } else {
        relist(&id);
    }
}

/// Asks for all the videos of a channel again, now if its page is shown, otherwise with the next
/// refresh or visit.
fn relist(id: &str) {
    channels::uncache(id);
    if matches!(current(), Page::Channel { id: shown, .. } if shown == id) {
        show_again();
    }
}

/// Asks for the videos of a channel: all of them if it was never listed, the new ones otherwise.
fn request_videos(id: &str, name: &str) {
    if channels::start(id, name) {
        // The newest videos of a subscription are known without reading all of them.
        let mut newest = subscriptions::latest(id);
        if newest.is_empty() {
            newest = channels::newest(id);
        }
        send(Request::Latest {
            channel_id: id.to_string(),
            language: channel_language(id),
            after: channels::after(id, &newest),
        });
    }
    update_feed_status();
}

/// The channels the refreshes keep up to date, as `(id, name)`: the subscriptions, or the
/// channels the restricted mode allows while it is on, which stand for them there.
pub fn kept_up_channels() -> Vec<(String, String)> {
    if profile::restricted() {
        profile::read(|profile| {
            profile
                .channels
                .iter()
                .map(|channel| (channel.id.clone(), channel.name.clone()))
                .collect()
        })
    } else {
        subscriptions::list()
            .into_iter()
            .map(|subscription| (subscription.id, subscription.name))
            .collect()
    }
}

fn is_kept_up(id: &str) -> bool {
    if profile::restricted() {
        profile::allows_channel(id)
    } else {
        subscriptions::is_subscribed(id)
    }
}

/// Asks for the latest videos of every subscription, or of every channel the restricted mode
/// allows while it is on.
pub fn refresh_feed() {
    for (id, name) in kept_up_channels() {
        request_videos(&id, &name);
    }
}

/// The home page: the latest videos of the subscriptions and the recommendations, or the
/// invitation to search if there are neither.
fn show_feed() {
    let ui = ui::get();
    let subscribed = !subscriptions::list().is_empty();
    let social = settings::get().show_social;
    if !subscribed && !social {
        ui.controls.home.show("open");
        return;
    }
    ui.controls.home.show("feed");
    if !subscribed {
        // The recommendations are all there is to show.
        ui.feed_tabs.show("recommendations");
        feed_tab_changed();
        return;
    }
    if !social && ui.feed_tabs.shown() == "recommendations" {
        ui.feed_tabs.show("latest");
    }

    // The feed is made of channel videos, which the settings may leave the Shorts out of.
    let feed: Vec<Entry> = subscriptions::feed()
        .into_iter()
        .filter(|entry| !(shorts_hidden() && entry.is_short()))
        .filter(|entry| !muted::hides(entry))
        .collect();
    let ids: Vec<String> = feed.iter().map(|entry| entry.id.clone()).collect();
    if with(|state| std::mem::replace(&mut state.feed_ids, ids.clone())) != ids {
        *ui.feed_store.borrow_mut() = feed;
    }
    feed_tab_changed();
}

/// Asks for the suggestions of the next video of the round, if it's time. The answer
/// schedules the next one, so this only has to be called to start or restart the chain.
fn suggest_next() {
    if profile::restricted() {
        return;
    }
    if let Some(entry) = suggestions::begin() {
        send(Request::Suggest { id: entry.id });
    }
    update_feed_status();
}

/// Takes the video off the list of suggestions on screen.
fn remove_suggestion(id: &str) {
    let ui = ui::get();
    let position = with(|state| {
        let position = state.suggestion_ids.iter().position(|other| other == id)?;
        state.suggestion_ids.remove(position);
        Some(position)
    });
    if let Some(position) = position {
        ui.suggestions_store.borrow_mut().remove(position);
    }
}

/// The user doesn't want the video suggested.
pub fn dismiss_suggestion(id: &str) {
    suggestions::dismiss(id);
    remove_suggestion(id);
}

/// The tab of the home page changed, or what it shows did.
pub fn feed_tab_changed() {
    let ui = ui::get();
    match ui.feed_tabs.shown() {
        "suggestions" => {
            let ranked: Vec<Entry> = suggestions::ranked()
                .into_iter()
                .filter(|entry| !muted::hides(entry))
                .collect();
            let ids: Vec<String> = ranked.iter().map(|entry| entry.id.clone()).collect();
            if with(|state| std::mem::replace(&mut state.suggestion_ids, ids.clone())) != ids {
                *ui.suggestions_store.borrow_mut() = ranked;
            }
        }
        "recommendations" => show_recommendations(&ui),
        _ => {}
    }
    update_feed_status();
}

/// The category the menu over the recommendations picks, if not all of them.
fn recommendation_category(ui: &Ui) -> Option<String> {
    // The first item is all of them.
    ui.recommendation_filter
        .menu
        .as_ref()?
        .selected()
        .checked_sub(1)
        .and_then(|at| with(|state| state.recommendation_categories.get(at).cloned()))
        .map(|(category, _)| category)
}

/// Puts the categories in the menu, keeping it on the one it had picked while that's still there.
fn fill_category_menu(ui: &Ui, categories: Vec<(String, usize)>, picked: Option<&String>) {
    if with(|state| state.recommendation_categories == categories) {
        return;
    }
    let mut names = vec!["All categories".to_string()];
    names.extend(
        categories
            .iter()
            .map(|(category, count)| format!("{category} ({count})")),
    );
    let at = picked
        .and_then(|picked| {
            categories
                .iter()
                .position(|(category, _)| category == picked)
        })
        .map_or(0, |at| at + 1);
    with(|state| state.recommendation_categories = categories);
    if let Some(menu) = &ui.recommendation_filter.menu {
        menu.set_labels(names);
        menu.set_selected(at);
    }
}

/// Shows the recommendations the filter over them lets through.
fn show_recommendations(ui: &Ui) {
    let videos: Vec<social::Recommendation> = social::recommended()
        .into_iter()
        .filter(|video| !muted::hides(&video.entry))
        .collect();
    let picked = recommendation_category(ui);
    fill_category_menu(ui, social::categories(&videos), picked.as_ref());

    // What was picked may be gone.
    let in_category = social::in_category(&videos, recommendation_category(ui).as_deref());
    let shown: Vec<Entry> = ui
        .recommendation_filter
        .criteria()
        .select(&in_category, hashtags_of);
    let ids: Vec<String> = shown.iter().map(|entry| entry.id.clone()).collect();
    with(|state| state.recommendation_counts = (shown.len(), videos.len()));
    if with(|state| std::mem::replace(&mut state.recommendation_ids, ids.clone())) != ids {
        *ui.recommendations_store.borrow_mut() = shown;
        ui.scroller("scroll-recommendations").scroll_to(0.0);
    }
}

/// The filter over the recommendations changed.
pub fn recommendation_filter_changed() {
    show_recommendations(&ui::get());
    update_feed_status();
}

/// Narrows the recommendations down to the hashtag, on top of what they already are, or shows
/// only the category, clicked on one of them.
pub fn pick_recommendation_label(label: &str, hashtag: bool) {
    let ui = ui::get();
    if hashtag {
        ui.recommendation_filter.add_hashtag(label);
        return;
    }
    let categories = with(|state| state.recommendation_categories.clone());
    if let Some(at) = categories.iter().position(|(name, _)| name == label) {
        if let Some(menu) = &ui.recommendation_filter.menu {
            menu.set_selected(at + 1);
        }
        recommendation_filter_changed();
    }
}

/// Shows or hides what goes with the social recommendations, and syncs them if they're shown.
fn social_changed(show: bool) {
    let page = &ui::get().settings_page;
    if page.shown() == "social" && !show {
        page.show("general");
    }
    update_subscribe_button();
    if show {
        if let Err(error) = social::ensure_follows() {
            toast(&format!("Could not save the people followed: {error}"));
        }
        refresh_following();
        social_sync();
    }
    // Without subscriptions, the recommendations may be all the home page has.
    if matches!(current(), Page::Home) && !profile::restricted() {
        show_feed();
    }
}

/// The tabs of the home page there is something for: the subscriptions' ones with subscriptions,
/// the recommendations with the social recommendations turned on.
pub fn feed_tabs() -> Vec<(&'static str, &'static str)> {
    let subscribed = !ui::get().subscriptions.borrow().is_empty();
    let social = settings::get().show_social;
    let mut tabs = Vec::new();
    if subscribed {
        tabs.push(("latest", "Subscriptions Feed"));
        tabs.push((
            "suggestions",
            if social {
                "YouTube Suggestions"
            } else {
                "Suggestions"
            },
        ));
    }
    if social {
        tabs.push(("recommendations", "Recommendations"));
    }
    tabs
}

/// Asks for the new recommendations of the people followed who are due a sync.
fn social_sync() {
    if !settings::get().show_social || profile::restricted() {
        return;
    }
    for (pubkey, since) in social::due() {
        send(Request::SocialSync { pubkey, since });
    }
    update_feed_status();
}

/// Fills the list of the people followed in the sidebar, and asks for the profiles not asked for
/// yet.
fn refresh_following() {
    if !settings::get().show_social {
        ui::get().following.borrow_mut().clear();
        return;
    }
    let mut people = Vec::new();
    for pubkey in social::follows() {
        let hex = pubkey.to_hex();
        if with(|state| state.social_profiles_requested.insert(hex.clone())) {
            send(Request::SocialProfile {
                pubkey: hex.clone(),
            });
        }
        people.push(Person {
            npub: pubkey.to_npub(),
            name: social::profile(pubkey).render_name(),
            pubkey: hex,
        });
    }
    *ui::get().following.borrow_mut() = people;
}

pub fn open_person(pubkey: &str) {
    navigate(Page::Person {
        pubkey: pubkey.to_string(),
    });
}

/// Whether the page on screen is the one of the person.
fn showing_person(pubkey: &str) -> bool {
    matches!(current(), Page::Person { pubkey: shown } if shown == pubkey)
}

/// Shows the page of the person on screen again, with what the syncs brought since.
fn show_person_again() {
    remember_view();
    with(|state| {
        let index = state.index;
        state.history[index].listing = None;
    });
    show();
}

/// Shows the page of a person followed: who they say they are, their relays and the videos they
/// recommend, all from what the syncs saved.
fn show_person(key: String, hex: &str) {
    let ui = ui::get();
    ui.stack.show("results");
    ui.store.borrow_mut().clear();
    show_channel_results(&[]);
    let Ok(pubkey) = hex.parse::<ritualistic::PubKey>() else {
        ui.channel_header.set_visible(false);
        ui.channel_link.set_visible(false);
        set_results_status("Not a valid public key");
        return;
    };

    let person = social::profile(pubkey);
    let name = person.render_name();
    ui.channel_header.set_visible(true);
    ui.channel_title.set_text(&name);
    ui.channel_avatar.set(hex, &name);
    ui.channel_entry.set_visible(false);
    set_link(&pubkey.to_npub());
    let looked_up = with(|state| state.social_relay_lists.contains_key(hex));
    fill_person_details(
        &ui,
        pubkey,
        &person.metadata,
        social::relays(pubkey),
        looked_up,
    );
    if with(|state| state.social_profiles_requested.insert(hex.to_string())) {
        send(Request::SocialProfile {
            pubkey: hex.to_string(),
        });
    }

    // Ask the relays they write to for their latest recommendations, unless they were asked for
    // just now. What the database has is shown in the meantime.
    let mut ask = false;
    let pending = with(|state| {
        let key = hex.to_string();
        let stale = state
            .social_latest
            .get(&key)
            .is_none_or(|asked| asked.elapsed() >= Duration::from_secs(SOCIAL_LATEST_SECONDS));
        if stale && state.social_latest_pending.insert(key.clone()) {
            state.social_latest.insert(key.clone(), Instant::now());
            ask = true;
        }
        state.social_latest_pending.contains(&key)
    });
    if ask {
        send(Request::SocialLatest {
            pubkey: hex.to_string(),
        });
    }

    // Read again each time, the syncs and the relays may have brought more.
    let listing = Rc::new(RefCell::new(Listing {
        entries: social::videos_of(pubkey),
        channels: Vec::new(),
        done: !pending,
    }));
    set_shown_listing(&listing);
    show_entries(&ui, &key, &listing);
}

/// Empties what the page says about the channel or person shown.
fn clear_about(ui: &Ui) {
    ui.page_about.set_visible(false);
    ui.page_facts.borrow_mut().clear();
}

fn set_about(ui: &Ui, text: &str) {
    ui.page_about.set_text(text);
    ui.page_about.set_visible(!text.is_empty());
}

/// Shows what the channel says about itself, now if we have it or when it arrives.
fn show_channel_about(id: &str) {
    let (about, request) = with(|state| {
        (
            state.channel_abouts.get(id).cloned(),
            state.channel_abouts_requested.insert(id.to_string()),
        )
    });
    if let Some(about) = about {
        fill_channel_about(&about);
    }
    if request {
        send(Request::ChannelAbout { id: id.to_string() });
    }
}

fn fill_channel_about(about: &crate::fetch::ChannelAbout) {
    let ui = ui::get();
    clear_about(&ui);
    // Channels opened from a link have no name until now.
    if let Some(name) = about.name.as_deref()
        && ui.channel_title.text().is_empty()
    {
        ui.channel_title.set_text(name);
        *ui.channel_avatar.name.borrow_mut() = name.to_string();
    }
    set_about(&ui, about.description.trim());

    let mut page_facts = ui.page_facts.borrow_mut();
    let mut facts = Vec::new();
    if let Some(handle) = &about.handle {
        facts.push(handle.clone());
    }
    if let Some(subscribers) = about.subscribers {
        facts.push(format!("{} subscribers", format::count(subscribers)));
    }
    if about.verified {
        facts.push("Verified".to_string());
    }
    if !facts.is_empty() {
        page_facts.push(Fact::Text(facts.join("   ")));
    }
    if !about.tags.is_empty() {
        page_facts.push(Fact::Text(format!("Tags: {}", about.tags.join(", "))));
    }
}

/// Puts what the metadata says on the page, and the public key and the relays in the details.
/// Without `relays`, `looked_up` tells whether the indexers were asked for them already.
fn fill_person_details(
    ui: &Ui,
    pubkey: ritualistic::PubKey,
    metadata: &ritualistic::Metadata,
    relays: Option<Vec<(String, Option<String>)>>,
    looked_up: bool,
) {
    clear_about(ui);
    fn given(value: &Option<String>) -> Option<&str> {
        value.as_deref().map(str::trim).filter(|v| !v.is_empty())
    }

    let display_name = given(&metadata.display_name)
        .filter(|display_name| Some(*display_name) != given(&metadata.name));
    let about: Vec<&str> = [display_name, given(&metadata.about)]
        .into_iter()
        .flatten()
        .collect();
    set_about(ui, &about.join("\n"));

    let mut facts = ui.page_facts.borrow_mut();
    for (name, value) in [
        ("Address", given(&metadata.nip05)),
        ("Website", given(&metadata.website)),
        ("Lightning", given(&metadata.lud16)),
    ] {
        let Some(value) = value else { continue };
        facts.push(if name == "Website" {
            Fact::Link {
                name: name.to_string(),
                url: value.to_string(),
            }
        } else {
            Fact::Text(format!("{name}: {value}"))
        });
    }
    facts.push(Fact::Text(format!("Public key: {}", pubkey.to_hex())));
    facts.push(Fact::Heading("Relays".to_string()));
    let relays = match relays {
        None if looked_up => "The indexers have no relay list of theirs, so their \
            recommendations can't be looked for."
            .to_string(),
        None => "Looking for their relay list…".to_string(),
        Some(relays) if relays.is_empty() => "The relay list is empty.".to_string(),
        Some(relays) => relays
            .iter()
            .map(|(url, marker)| match marker.as_deref() {
                Some("read") => format!("{url} (read only)"),
                Some("write") => format!("{url} (write only)"),
                _ => url.clone(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
    };
    facts.push(Fact::Text(relays));
}

fn update_feed_status() {
    let ui = ui::get();
    if ui.feed_tabs.shown() == "recommendations" {
        let (pending, failed, error) = social::progress();
        let (shown, total) = with(|state| state.recommendation_counts);
        let text = if pending > 0 {
            format!("Looking for new recommendations… {pending} people to go")
        } else if let (true, Some(error)) = (failed > 0, error) {
            format!("{failed} people could not be checked: {error}")
        } else if shown < total {
            format!("{shown} of {total} videos")
        } else if total > 0 {
            format!("{total} videos")
        } else {
            String::new()
        };
        ui.feed_refresh.set_visible(false);
        ui.feed_status.set_text(&text);
        return;
    }
    if ui.feed_tabs.shown() == "suggestions" {
        let (done, total) = suggestions::progress();
        let text = if done < total {
            format!("Looking for new suggestions… {done} of {total}")
        } else {
            String::new()
        };
        ui.feed_refresh.set_visible(false);
        ui.feed_status.set_text(&text);
        return;
    }
    ui.feed_refresh.set_visible(true);

    let pending = subscriptions::pending_count();
    let (failed, error) = subscriptions::failures();

    let text = if pending > 0 {
        format!("Checking {pending} channels…")
    } else if let (true, Some(error)) = (failed > 0, error) {
        format!("{failed} channels could not be checked: {error}")
    } else {
        String::new()
    };
    ui.feed_status.set_text(&text);
}

// History page

/// Shows the history from its latest video, as many as `shown` at first if it was shown before.
fn show_history(shown: usize) {
    let ui = ui::get();
    ui.stack.show("history");

    ui.history.borrow_mut().clear();
    ui.history_empty.set_visible(false);

    with(|state| {
        state.history_offset = u64::MAX;
        state.history_done = false;
        state.watched_shown = 0;
    });
    history_more(shown.max(HISTORY_PAGE));
}

/// Called as the page is scrolled or laid out: reads more of the file if the end of what is shown
/// is near, or if what is shown doesn't even fill the page.
pub fn history_check() {
    let ui = ui::get();
    if ui.stack.shown() == "history"
        && !with(|state| state.history_done)
        && ui.scroller("scroll-history").near_end(200.0)
    {
        history_more(HISTORY_PAGE);
    }
}

/// Shows `count` more videos of the history, if there are.
fn history_more(count: usize) {
    let ui = ui::get();
    let (offset, done) = with(|state| (state.history_offset, state.history_done));
    if done {
        return;
    }

    let (watched, offset, done) = history::read(offset, count);
    with(|state| {
        state.history_offset = offset;
        state.history_done = done;
        state.watched_shown += watched.len();
    });

    let mut days = ui.history.borrow_mut();
    for item in watched {
        let time = clock::local(item.watched);
        let day = time.format("%Y-%m-%d");

        let entry = item.entry;
        let mut subtitle = Vec::new();
        if !entry.channel.is_empty() {
            subtitle.push(entry.channel.clone());
        }
        if let Some(duration) = entry.duration {
            subtitle.push(format::duration(duration));
        }
        subtitle.push(time.format("%H:%M"));
        let row = HistoryRow {
            entry,
            subtitle: subtitle.join("  ·  "),
        };

        match days.last_mut().filter(|last| last.day == day) {
            Some(last) => last.rows.push(row),
            None => days.push(HistoryDay {
                name: time.day_name(),
                day,
                rows: vec![row],
            }),
        }
    }
    ui.history_empty.set_visible(days.is_empty());
}

/// Takes a video out of the history, from its page.
pub fn history_remove(id: &str) {
    if let Err(error) = history::remove(id) {
        toast(&format!("Could not write the history: {error}"));
        return;
    }
    refresh_queue();
    // The place to read on from is before the rows shown, it doesn't move.
    let ui = ui::get();
    let empty = {
        let mut days = ui.history.borrow_mut();
        for day in days.iter_mut() {
            day.rows.retain(|row| row.entry.id != id);
        }
        days.retain(|day| !day.rows.is_empty());
        days.is_empty()
    };
    with(|state| state.watched_shown = state.watched_shown.saturating_sub(1));
    if empty {
        if with(|state| state.history_done) {
            ui.history_empty.set_visible(true);
        } else {
            history_more(HISTORY_PAGE);
        }
    }
}

// Cache page

fn show_cache() {
    let ui = ui::get();
    ui.stack.show("cache");

    let videos = cache::scan();
    let total: u64 = videos.iter().map(|video| video.size).sum();
    let mut rows = Vec::new();

    for video in videos {
        let entry = video.entry;
        let stem = video.stem;
        let variant = video.height.is_some();

        // Videos we know nothing about get their details looked up, once.
        if !video.known {
            let key = Page::Video(entry.clone()).key();
            let lookup = with(|state| {
                !state.infos.contains_key(&key) && state.info_lookups.insert(key.clone())
            });
            if lookup {
                send(Request::Info {
                    key,
                    url: entry.url.clone(),
                });
            }
        }

        let mut subtitle = Vec::new();
        if !entry.channel.is_empty() {
            subtitle.push(entry.channel.clone());
        }
        if let Some(duration) = entry.duration {
            subtitle.push(format::duration(duration));
        }
        if let Some(height) = video.height {
            subtitle.push(size_name(height));
        }
        subtitle.push(format::bytes(video.size));
        if let Some(modified) = video
            .modified
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        {
            subtitle.push(format::epoch_date(modified.as_secs()));
        }

        rows.push(CacheRow {
            entry,
            stem,
            subtitle: subtitle.join("  ·  "),
            variant,
            selected: Cell::new(false),
        });
    }

    let count = rows.len();
    *ui.cache_rows.borrow_mut() = rows;
    ui.cache_summary
        .set_text(&format!("{count} videos · {}", format::bytes(total)));
}

fn selected_cache_rows() -> Vec<(Entry, String)> {
    ui::get()
        .cache_rows
        .borrow()
        .iter()
        .filter(|row| row.selected.get())
        .map(|row| (row.entry.clone(), row.stem.clone()))
        .collect()
}

/// The selected videos of the usual size, which are the ones that can be queued or saved.
fn selected_cache_entries() -> Vec<Entry> {
    selected_cache_rows()
        .into_iter()
        .filter(|(entry, stem)| *stem == cache::stem(&entry.id, None))
        .map(|(entry, _)| entry)
        .collect()
}

pub fn cache_select_all(selected: bool) {
    for row in ui::get().cache_rows.borrow().iter() {
        row.selected.set(selected);
    }
}

pub fn cache_select(stem: &str) {
    for row in ui::get().cache_rows.borrow().iter() {
        if row.stem == stem {
            row.selected.set(!row.selected.get());
        }
    }
}

/// Saves a downloaded video to the collection videos are saved to.
pub fn cache_save(entry: Entry) {
    match library::default_target() {
        Some(collection) => save_video(entry, collection),
        None => toast("There is no collection to save to"),
    }
}

pub fn cache_queue_selected() {
    if locked_by_remote() {
        return;
    }
    for entry in selected_cache_entries() {
        queue_add(entry);
    }
}

pub fn cache_save_selected() {
    let Some(collection) = library::default_target() else {
        toast("There is no collection to save to");
        return;
    };
    for entry in selected_cache_entries() {
        save_video(entry, collection.clone());
    }
}

pub fn cache_delete_selected() {
    confirm_delete(selected_cache_rows());
}

pub fn confirm_delete(entries: Vec<(Entry, String)>) {
    if entries.is_empty() {
        return;
    }

    let (heading, body) = match entries.as_slice() {
        [(entry, _)] => (
            "Delete this video?".to_string(),
            format!("“{}” will be removed from the cache.", entry.title),
        ),
        entries => (
            format!("Delete {} videos?", entries.len()),
            "They will be removed from the cache.".to_string(),
        ),
    };

    Dialog::new(&heading, &body, "Delete")
        .dangerous()
        .show(move |_| delete_from_cache(&entries));
}

fn delete_from_cache(entries: &[(Entry, String)]) {
    let stems: Vec<String> = entries.iter().map(|(_, stem)| stem.clone()).collect();
    // Only the usual size of a video is what the queue plays.
    let ids: Vec<String> = entries
        .iter()
        .filter(|(entry, stem)| *stem == cache::stem(&entry.id, None))
        .map(|(entry, _)| entry.id.clone())
        .collect();
    cache::delete(&stems);

    // Downloaded videos of the queue would just be downloaded again otherwise.
    with(|state| {
        state.queue.retain(|item| {
            !(matches!(item.state, QueueState::Ready) && ids.contains(&item.entry.id))
        })
    });
    refresh_queue();

    toast(&match stems.len() {
        1 => "Deleted 1 video".to_string(),
        count => format!("Deleted {count} videos"),
    });
    if matches!(current(), Page::Cache) {
        show_cache();
    }
}

// Responses

pub fn handle(response: Response) {
    // The searches of the phone remote are not for any page.
    let Some(response) = crate::remote::intercept(response) else {
        return;
    };
    // Nor are the listings of the searches of what the restricted mode allows.
    let Some(response) = crate::allowed::intercept(response) else {
        return;
    };
    let Some(response) = crate::catalog::intercept(response) else {
        return;
    };
    let ui = ui::get();
    if let Some(summary) = response.summary() {
        crate::log::info!("response: {summary}");
    }

    match response {
        Response::Entries { key, entries } => {
            // A channel listing can carry the Shorts of the channel.
            let entries: Vec<Entry> = if key.starts_with("c:") && shorts_hidden() {
                entries
                    .into_iter()
                    .filter(|entry| !entry.is_short())
                    .collect()
            } else {
                entries
            };

            let listing = with(|state| state.listings.entry(key.clone()).or_default().clone());
            listing.borrow_mut().entries.extend(entries.iter().cloned());

            note_listed(&key, &entries);

            if shows(&listing) {
                append_entries(&ui, &entries);
                update_results_status();
            }
        }
        Response::Channels { key, channels } => {
            let Some(listing) = with(|state| state.listings.get(&key).cloned()) else {
                return;
            };
            let all = {
                let mut listing = listing.borrow_mut();
                listing.channels.extend(channels);
                listing.channels.clone()
            };
            if shows(&listing) {
                show_channel_results(&all);
            }
        }
        Response::ListingDone { key, error } => {
            let Some(listing) = with(|state| state.listings.get(&key).cloned()) else {
                return;
            };
            if error.is_some() {
                // Not remembered, so that visiting the page again tries again.
                with(|state| state.listings.remove(&key));
            } else {
                listing.borrow_mut().done = true;
            }

            if shows(&listing) {
                match error {
                    Some(error) => {
                        set_results_status(&format!("Failed to load: {error}"));
                        ui.results_status
                            .set_active(error.starts_with(crate::fetch::COOKIES_ERROR));
                    }
                    None => update_results_status(),
                }
            }
        }
        Response::Info { key, result } => {
            let on_page = current().key() == key;
            received_details(&key, result.as_ref().ok());

            match result {
                Ok(info) => {
                    with(|state| state.info_lookups.remove(&key));
                    if retitle(&info.entry) {
                        refresh_queue();
                        save_session();
                    }

                    // Videos that were in the cache before we kept track of them.
                    let unknown = cache::find(&info.entry.id).is_some()
                        && !cache::scan()
                            .iter()
                            .any(|v| v.known && v.entry.id == info.entry.id);
                    if unknown {
                        cache::record(&info.entry);
                    }

                    let playing = playing_id().is_some_and(|id| format!("v:{id}") == key);
                    let entry = info.entry.clone();
                    with(|state| state.infos.insert(key, info));
                    if on_page && let Page::Video(shown) = current() {
                        // A pasted link only knew the id, the details know the rest.
                        let shown = if shown.title.is_empty() {
                            with(|state| {
                                let index = state.index;
                                state.history[index].page = Page::Video(entry.clone());
                            });
                            entry
                        } else {
                            shown
                        };
                        show_video(&shown);
                    }
                    if playing {
                        show_player_chapters();
                        show_position();
                    }
                    if unknown && matches!(current(), Page::Cache) {
                        show_cache();
                    }
                }
                Err(error) if on_page => {
                    ui.video.borrow_mut().description = format!("Failed to load details: {error}");
                }
                Err(_) => {
                    with(|state| state.info_lookups.remove(&key));
                }
            }
        }
        Response::Latest {
            channel_id,
            entries,
        } => {
            channels::receive(&channel_id, entries);
            subscriptions::set_latest(&channel_id, channels::newest(&channel_id));
            if matches!(current(), Page::Home) && !profile::restricted() {
                show_feed();
            }
            update_channel_videos(&channel_id);
        }
        Response::LatestDone {
            channel_id,
            language,
            error,
        } => {
            if let Some(language) = language {
                subscriptions::set_language(&channel_id, language.clone());
                channels::set_language(&channel_id, language);
            }
            channels::finish(&channel_id, error);
            if matches!(current(), Page::Home) && !profile::restricted() {
                show_feed();
            }
            update_channel_videos(&channel_id);
            if with(|state| state.relist.remove(&channel_id)) {
                relist(&channel_id);
            } else if matches!(current(), Page::Channel { id, .. } if id == channel_id) {
                show_channel_language(&channel_id);
            }
            update_feed_status();
            suggest_next();
        }
        Response::Suggested { id, result } => {
            if let Err(error) = suggestions::finish(&id, result) {
                crate::log::warning!("Cannot get the suggestions of {id}: {error}");
            }
            app::after(Duration::from_secs(SUGGESTION_WAIT_SECONDS), || {
                suggestions::cooled_down();
                suggest_next();
            });
            if matches!(current(), Page::Home) && !profile::restricted() {
                feed_tab_changed();
            }
        }
        Response::Resolved {
            result,
            open: false,
        } => controls::resolved(result),
        Response::ChannelNamed { id, result } => channel_named(id, result),
        Response::CreditedChannels { id, result } => {
            with(|state| state.credited_lookups.remove(&id));
            let channels = match result {
                Ok(channels) => channels,
                Err(error) => {
                    crate::log::warning!("Cannot get the channels credited to {id}: {error}");
                    Vec::new()
                }
            };
            let waiting: Vec<String> = with(|state| {
                state.credited_channels.insert(id.clone(), channels.clone());
                let mut waiting = Vec::new();
                state.pending_credits.retain(|(video, name)| {
                    if video == &id {
                        waiting.push(name.clone());
                        false
                    } else {
                        true
                    }
                });
                waiting
            });
            let mut missing = false;
            for name in waiting {
                match channels.iter().find(|channel| channel.name == name) {
                    Some(channel) => open_channel(&channel.id, &channel.name),
                    None => missing = true,
                }
            }
            if missing {
                toast("Could not find that channel");
            }
        }
        Response::Resolved { result, open: true } => match result {
            Ok(Item::Channel(channel)) => open_channel(&channel.id, &channel.name),
            Ok(Item::Playlist(playlist)) => navigate(Page::Playlist {
                id: playlist.id,
                title: playlist.title,
            }),
            Ok(_) => {}
            Err(error) => toast(&format!("Could not open it: {error}")),
        },
        Response::CookiesChecked { browser, result } => {
            crate::preferences::cookies_checked(&browser, result)
        }
        Response::SocialSynced { pubkey, result } => {
            let changed = social::synced(&pubkey, result);
            if showing_person(&pubkey) {
                // The relay list comes with the sync, even when no video does.
                show_person_again();
            } else if changed && matches!(current(), Page::Home) && !profile::restricted() {
                feed_tab_changed();
            } else {
                update_feed_status();
            }
        }
        Response::Setup(status) => {
            use crate::tools::Status;

            let banner = &ui.setup_banner;
            match status {
                Status::Checking => {}
                Status::Installing { tool, fraction } => {
                    let path = crate::tools::dir();
                    banner.set_text(&match fraction {
                        Some(fraction) => format!(
                            "Downloading {tool} to {}… {:.0}%",
                            path.display(),
                            fraction * 100.0
                        ),
                        None => format!("Setting up {tool} in {}…", path.display()),
                    });
                    banner.set_visible(true);
                }
                Status::Done { errors } => {
                    if errors.is_empty() {
                        banner.set_visible(false);
                    } else {
                        banner.set_text(&errors.join(" · "));
                        banner.set_active(true);
                        banner.set_visible(true);
                    }
                }
            }
        }
        Response::Captions {
            id,
            mode,
            found,
            failed,
        } => {
            // The video or the choice may have changed while they were being fetched.
            if ui.player.id().as_deref() != Some(&id) {
                return;
            }
            match found {
                Some((track, file)) => ui.player.queue_caption(track, file),
                None if state::get().caption_mode == mode => player_message(if failed {
                    "Could not download the subtitles"
                } else {
                    "No subtitles for this video"
                }),
                None => {}
            }
        }
        Response::Segments { id, segments } => {
            let ui = ui::get();
            if settings::get().skip_sponsors && ui.player.id().as_deref() == Some(&id) {
                show_sponsor_marks(segments.clone());
                ui.player.set_skips(segments.clone());
            }
            with(|state| state.segments.insert(id, segments));
        }
        Response::Storyboard { id, frames } => {
            if ui.player.id().as_deref() == Some(&id) {
                *ui.storyboard.borrow_mut() = frames.into_iter().map(picture).collect();
            }
        }
        Response::Thumbnail { id, large, image } => {
            with(|state| state.thumbnails[large as usize].insert(id, picture(image)));
        }
        Response::SocialProfile {
            pubkey,
            picture: image,
            relay_list,
        } => {
            with(|state| state.social_relay_lists.insert(pubkey.clone(), relay_list));
            social::forget_name(&pubkey);
            if let Some(image) = image {
                with(|state| state.social_pictures.insert(pubkey.clone(), picture(image)));
            }
            refresh_following();
            if showing_person(&pubkey) {
                show_person_again();
            }
        }
        Response::SocialLatest { pubkey, result } => {
            with(|state| state.social_latest_pending.remove(&pubkey));
            if let Err(error) = &result {
                // What the database has stays, and the page asks again later.
                crate::log::info!("no latest recommendations for {pubkey}: {error}");
            }
            social::forget_ranked();
            let followed = pubkey
                .parse::<ritualistic::PubKey>()
                .is_ok_and(social::is_followed);
            if showing_person(&pubkey) {
                show_person_again();
            } else if followed && matches!(current(), Page::Home) && !profile::restricted() {
                feed_tab_changed();
            }
        }
        Response::ChannelAbout { id, about } => {
            let shown = matches!(current(), Page::Channel { id: shown, .. } if shown == id);
            if shown {
                fill_channel_about(&about);
            }
            with(|state| state.channel_abouts.insert(id, about));
        }
        Response::Avatar { id, image } => {
            with(|state| state.avatars.insert(id, picture(image)));
        }
        Response::Progress { id, fraction } => {
            let changed = with(|state| {
                let before = state.progress.insert(id.clone(), fraction);
                before.is_none_or(|before| (before * 100.0).floor() != (fraction * 100.0).floor())
            });
            if !changed {
                return;
            }

            if with(|state| state.queue_downloading.as_deref() == Some(&id)) {
                refresh_queue_status(&id);
            }
            if with(|state| state.switching.as_deref() == Some(&id)) {
                let size = wanted_size(&id).unwrap_or(0);
                ui.size_status.set_text(&format!(
                    "Downloading {}… {:.0}%",
                    size_name(size),
                    fraction * 100.0
                ));
            }
            if with(|state| state.awaiting_play.as_deref() == Some(&id)) {
                ui.player_status.set_text(&downloading_status(&id));
            }
        }
        Response::Downloaded { id, height, result } => {
            let entry = with(|state| {
                state.progress.remove(&id);
                state.inflight.remove(&id)
            });

            if let (Ok(_), Some(entry)) = (&result, &entry) {
                cache::touch(&entry.id, height);
                cache::record(entry);
            }

            // The player moves on to the size it was waiting for.
            let switched = with(|state| {
                (height == state.picked.get(&id).copied())
                    .then(|| state.switching.take_if(|switching| *switching == id))
                    .flatten()
                    .is_some()
            });
            if switched {
                ui.size_status.set_visible(false);
                let playing = with(|state| state.playing.clone()).filter(|entry| entry.id == id);
                match (&result, playing) {
                    (Ok(path), Some(entry)) => {
                        swap_playback(&entry, path);
                        toast(&format!(
                            "Playing at {}",
                            size_name(height.unwrap_or(settings::get().max_height))
                        ));
                    }
                    _ => {
                        with(|state| state.picked.remove(&id));
                    }
                }
            }

            // Saving moves the file, so whoever else is waiting for it has to be told where it is.
            let wanted = with(|state| state.pending_saves.remove(&id));
            let result = match (&result, &entry, wanted) {
                (Ok(path), Some(entry), Some(collection)) => {
                    match finish_save(entry, &collection, path, false) {
                        Some(saved) => {
                            library::saved();
                            Ok(saved)
                        }
                        None => result,
                    }
                }
                _ => result,
            };

            // The queue and the player may both have wanted this video.
            let queued = with(|state| {
                if state.queue_downloading.as_deref() == Some(&id) {
                    state.queue_downloading = None;
                }
                if let Some(item) = state.queue.iter_mut().find(|item| item.entry.id == id) {
                    item.state = match &result {
                        Ok(_) => QueueState::Ready,
                        Err(error) => QueueState::Failed(error.clone()),
                    };
                }
                state
                    .awaiting_play
                    .take_if(|awaiting| *awaiting == id)
                    .is_some()
            });

            if queued {
                let entry = with(|state| state.playing.clone()).filter(|entry| entry.id == id);
                match (&result, entry) {
                    (Ok(path), Some(entry)) => start_playback(&entry, path),
                    (Err(error), Some(_)) => {
                        with(|state| state.start_paused = None);
                        show_pause_button(is_paused());
                        ui.player_status
                            .set_text(&format!("Download failed: {error}"));
                    }
                    _ => {}
                }
            }

            if let Err(error) = &result
                && error != "Cancelled"
            {
                toast(&format!("Download failed: {error}"));
            }

            pump_queue();
            if matches!(current(), Page::Cache) {
                show_cache();
            }
        }
    }
}
