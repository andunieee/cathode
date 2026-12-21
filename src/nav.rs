//! Pages, history, the queue and everything that decides what the widgets show.
//! Everything here runs on the GTK main thread.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{gdk, gio, glib};
use tokio::sync::mpsc::UnboundedSender;

use crate::allowed;
use crate::cache;
use crate::channels;
use crate::collections;
use crate::controls;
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
use crate::ui::{self, CacheRow, Ui};

/// The videos shown at first on the history page, and each time it is scrolled to the end.
const HISTORY_PAGE: usize = 10;
/// How often the subscriptions are checked for new videos.
const FEED_REFRESH_SECONDS: u32 = 15 * 60;
/// How long to wait between asking for the suggestions of two videos.
const SUGGESTION_WAIT_SECONDS: u32 = 30;
/// How often the people followed are checked for new recommendations.
const SOCIAL_SYNC_SECONDS: u32 = 15 * 60;
/// How often partial downloads nothing is waiting for are deleted from the cache.
const CACHE_CLEANUP_SECONDS: u32 = 10 * 60;
/// How long before the latest recommendations of a person are asked for again on their page.
const SOCIAL_LATEST_SECONDS: u64 = 60;
/// How long a page shown again keeps trying to scroll back to where it was left, while what it
/// lists is still arriving.
const SCROLL_BACK_MICROS: i64 = 10_000_000;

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

/// How far a scrolled window of a page was scrolled, across and down.
type Scroll = (glib::WeakRef<gtk::ScrolledWindow>, f64, f64);

/// A page of the history of the pages, with what it showed, to show it again as it was left.
struct Visit {
    page: Page,
    /// The results it lists. They stay what they were for this page, even if the same results
    /// are asked for again later.
    listing: Option<Rc<RefCell<Listing>>>,
    /// What the filter of the results let through.
    criteria: Criteria,
    /// How far the scrolled windows of the page were scrolled, empty until it is left.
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

    /// Small thumbnails for lists, and large ones for video pages.
    thumbnails: [HashMap<String, gdk::Texture>; 2],
    thumbnails_requested: HashSet<(String, bool)>,
    /// The pictures of channels, by channel id, and the avatars waiting for theirs.
    avatars: HashMap<String, gdk::Texture>,
    avatars_requested: HashSet<String>,
    waiting_avatars: HashMap<String, Vec<glib::WeakRef<adw::Avatar>>>,
    /// The same for the people followed, by public key, and whose profile was asked for.
    social_pictures: HashMap<String, gdk::Texture>,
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
    waiting_pictures: HashMap<String, Vec<glib::WeakRef<gtk::Picture>>>,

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
    /// Chapter picked for a video that is still loading: where to seek to once it plays.
    pending_seek: Option<(String, f64)>,
    /// Where each video was left, by YouTube id, whatever file it was played from.
    positions: HashMap<String, f64>,
    /// Width limits of the queue sidebar to go back to, while in fullscreen.
    sidebar_widths: Option<(f64, f64)>,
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
    /// While that menu is filled, when their changes aren't the user's.
    filling_recommendation_filters: bool,
    /// How many recommendations are shown, of how many there are.
    recommendation_counts: (usize, usize),

    /// Where to read the next entries of the history file from, and the day of the last one shown.
    history_offset: u64,
    history_done: bool,
    history_day: Option<String>,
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
        sidebar_widths: None,
        infos: HashMap::new(),
        credited_channels: HashMap::new(),
        credited_lookups: HashSet::new(),
        pending_credits: Vec::new(),
        info_lookups: HashSet::new(),
        thumbnails: [HashMap::new(), HashMap::new()],
        thumbnails_requested: HashSet::new(),
        avatars: HashMap::new(),
        avatars_requested: HashSet::new(),
        waiting_avatars: HashMap::new(),
        social_pictures: HashMap::new(),
        social_profiles_requested: HashSet::new(),
        social_relay_lists: HashMap::new(),
        social_latest: HashMap::new(),
        social_latest_pending: HashSet::new(),
        channel_abouts: HashMap::new(),
        channel_abouts_requested: HashSet::new(),
        waiting_pictures: HashMap::new(),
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
        filling_recommendation_filters: false,
        recommendation_counts: (0, 0),
        history_offset: u64::MAX,
        history_done: true,
        history_day: None,
        watched_shown: 0,
    });
}

/// Never call into GTK from inside `f`, signal handlers may well come back here.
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

pub fn toast(message: &str) {
    ui::get().toasts.add_toast(adw::Toast::new(message));
}

/// Shows a message at the top of the video for a moment.
pub fn player_message(message: &str) {
    let ui = ui::get();
    ui.player_message.set_text(message);
    ui.player_message.set_visible(true);
    if let Some(timer) = ui.player_message_timer.borrow_mut().take() {
        timer.remove();
    }
    let timer = glib::timeout_add_local_once(std::time::Duration::from_millis(1200), || {
        let ui = ui::get();
        ui.player_message_timer.borrow_mut().take();
        ui.player_message.set_visible(false);
    });
    *ui.player_message_timer.borrow_mut() = Some(timer);
}

/// Shows the bar under the video and the mouse pointer, and hides them again after a while without
/// the mouse moving.
pub fn show_player_controls() {
    let ui = ui::get();
    ui.player_controls.remove_css_class("faded");
    ui.player_controls.set_can_target(true);
    ui.exit_theater.remove_css_class("faded");
    ui.exit_theater.set_can_target(true);
    ui.player_frame.set_cursor(None);
    if let Some(timer) = ui.player_controls_timer.borrow_mut().take() {
        timer.remove();
    }
    let timer = glib::timeout_add_seconds_local_once(2, || {
        let ui = ui::get();
        ui.player_controls_timer.borrow_mut().take();
        // Kept while paused, while the pointer is on it, and while one of its menus is open.
        let menus = [
            &ui.volume,
            &ui.captions_button,
            &ui.chapters_button,
            &ui.player_settings,
        ];
        // The dropdown doesn't say whether it's open, but its list is a popover among its children.
        let speed_open =
            std::iter::successors(ui.speed.first_child(), |child| child.next_sibling())
                .any(|child| child.is::<gtk::Popover>() && child.is_visible());
        if ui.player.is_paused()
            || ui.player_controls_hover.contains_pointer()
            || ui.exit_theater_hover.contains_pointer()
            || menus.iter().any(|menu| menu.is_active())
            || speed_open
        {
            return;
        }
        ui.player_controls.add_css_class("faded");
        // Clicks go to the video, not to the invisible buttons.
        ui.player_controls.set_can_target(false);
        ui.exit_theater.add_css_class("faded");
        ui.exit_theater.set_can_target(false);
        // The mouse pointer goes away with it, over the video only.
        ui.player_frame.set_cursor_from_name(Some("none"));
    });
    *ui.player_controls_timer.borrow_mut() = Some(timer);
}

/// Shows or hides the list of keyboard shortcuts in the middle of the window.
pub fn toggle_shortcuts() {
    let ui = ui::get();
    if ui.shortcuts.is_visible() {
        hide_shortcuts();
        return;
    }
    if ui.player.id().is_none() {
        return;
    }
    fit_shortcuts(&ui);
    ui.shortcuts.set_visible(true);
    // The bar would show through the panel, and the list has the window to itself.
    ui.player_controls.set_visible(false);
    if let Some(timer) = ui.player_controls_timer.borrow_mut().take() {
        timer.remove();
    }
}

/// Hides the list and brings the player controls back.
fn hide_shortcuts() {
    let ui = ui::get();
    if !ui.shortcuts.is_visible() {
        return;
    }
    ui.shortcuts.set_visible(false);
    ui.player_controls.set_visible(true);
    show_player_controls();
}

/// Keeps the list within the window, so it scrolls in a small one.
fn fit_shortcuts(ui: &crate::ui::Ui) {
    let height = (ui.window.height() - 72).max(100);
    if ui.shortcuts_scroll.max_content_height() != height {
        ui.shortcuts_scroll.set_max_content_height(height);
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

/// The thumbnail of a video if we have it. Otherwise it is requested, and `picture` is given
/// the texture when it arrives.
pub fn thumbnail(id: &str, large: bool, picture: Option<&gtk::Picture>) -> Option<gdk::Texture> {
    // Files have no thumbnail to be had.
    if id.starts_with(collections::LOCAL_PREFIX) {
        return None;
    }

    let (texture, request) = with(|state| {
        if let Some(texture) = state.thumbnails[large as usize].get(id) {
            return (Some(texture.clone()), false);
        }

        if let Some(picture) = picture {
            state
                .waiting_pictures
                .entry(id.to_string())
                .or_default()
                .push(picture.downgrade());
        }
        (
            None,
            state.thumbnails_requested.insert((id.to_string(), large)),
        )
    });

    if request {
        send(Request::Thumbnail {
            id: id.to_string(),
            large,
        });
    }
    texture
}

/// Gives the avatar the picture of the channel, now if we have it or when it arrives.
pub fn channel_avatar(id: &str, avatar: &adw::Avatar) {
    avatar.set_widget_name(id);
    avatar.set_custom_image(gdk::Paintable::NONE);
    if id.is_empty() {
        return;
    }
    let (texture, request) = with(|state| {
        if let Some(texture) = state.avatars.get(id) {
            return (Some(texture.clone()), false);
        }
        state
            .waiting_avatars
            .entry(id.to_string())
            .or_default()
            .push(avatar.downgrade());
        (None, state.avatars_requested.insert(id.to_string()))
    });
    if let Some(texture) = texture {
        avatar.set_custom_image(Some(&texture));
    }
    if request {
        send(Request::Avatar { id: id.to_string() });
    }
}

// Results

fn append_to(store: &gio::ListStore, entries: &[Entry]) {
    let objects: Vec<glib::BoxedAnyObject> = entries
        .iter()
        .cloned()
        .map(glib::BoxedAnyObject::new)
        .collect();
    store.extend_from_slice(&objects);
}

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
        append_to(&ui.store, &entries);
        return;
    }
    let at = |position: u32| {
        ui.store
            .item(position)
            .and_downcast::<glib::BoxedAnyObject>()
            .map(|object| object.borrow::<Entry>().clone())
    };
    for entry in entries {
        // After the ones it ties with, which came first.
        let (mut low, mut high) = (0, ui.store.n_items());
        while low < high {
            let middle = low + (high - low) / 2;
            match at(middle) {
                Some(other) if criteria.sort.compare(&other, &entry).is_le() => low = middle + 1,
                _ => high = middle,
            }
        }
        ui.store.insert(low, &glib::BoxedAnyObject::new(entry));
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
    ui.stack.set_visible_child_name("results");
    ui.store.remove_all();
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
    let shown = ui.store.n_items() as usize;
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
    ui.results_status.set_text(&text);
}

/// The filter of the results changed, the ones listed so far are sifted through again.
pub fn results_filter_changed() {
    let ui = ui::get();
    let Some(listing) = shown_listing() else {
        return;
    };
    let entries = listing.borrow().entries.clone();
    ui.store.remove_all();
    append_entries(&ui, &entries);
    update_results_status();
}

/// Fills the row of channels above the results, which is hidden when there are none.
fn show_channel_results(channels: &[ChannelRef]) {
    let ui = ui::get();
    while let Some(child) = ui.channel_results.first_child() {
        ui.channel_results.remove(&child);
    }
    for channel in channels
        .iter()
        .filter(|c| !profile::restricted() || profile::allows_channel(&c.id))
        .filter(|c| !muted::channel_muted(&c.id))
    {
        let button = gtk::Button::builder()
            .cursor(&crate::ui::pointer())
            .label(&channel.name)
            .tooltip_text("Open the channel")
            .build();
        let (id, name) = (channel.id.clone(), channel.name.clone());
        button.connect_clicked(move |_| {
            navigate(Page::Channel {
                id: id.clone(),
                name: name.clone(),
                query: String::new(),
            })
        });
        ui.channel_results.append(&button);
    }
    ui.channel_results_row
        .set_visible(ui.channel_results.first_child().is_some());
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

fn playing_rumble() -> bool {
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
    ui.video_title.set_text(title);
    // A file has no page on YouTube.
    ui.video_link
        .set(Some(entry.url.as_str()).filter(|url| !url.is_empty()));
    // Listings that don't say which channels a video is credited to take it from its details.
    let channels = if !entry.channels.is_empty() {
        entry
    } else {
        info.as_ref()
            .map(|info| &info.entry)
            .filter(|info| !info.credited_channels().is_empty())
            .unwrap_or(entry)
    };
    ui.video_channel.set(channels);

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
    ui.video_meta.set_text(&meta.join("  ·  "));

    ui.video_description.set_text(&match &info {
        Some(info) => info.description.clone(),
        None if entry.url.is_empty() => local_path(&entry.id)
            .map(|path| path.display().to_string())
            .unwrap_or_default(),
        None => "Loading details…".to_string(),
    });

    let chapters = chapters_of(&entry.id);
    clear_rows(&ui.video_chapters);
    ui.video_chapters.set_visible(!chapters.is_empty());
    for chapter in &chapters {
        let row = adw::ActionRow::builder()
            .title(&chapter.title)
            .subtitle(format::duration(chapter.start))
            .use_markup(false)
            .activatable(true)
            .cursor(&crate::ui::pointer())
            .build();
        row.add_prefix(&gtk::Image::from_icon_name("media-playback-start-symbolic"));
        ui.video_chapters.append(&row);
    }

    let large = thumbnail(&entry.id, true, None);
    let small = with(|state| state.thumbnails[0].get(&entry.id).cloned());
    ui.video_picture.set_paintable(large.or(small).as_ref());
    ui.video_picture
        .set_opacity(if history::is_watched(&entry.id) {
            0.5
        } else {
            1.0
        });
}

fn clear_rows(list: &gtk::ListBox) {
    while let Some(row) = list.row_at_index(0) {
        list.remove(&row);
    }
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
    let chapters = ui
        .player
        .id()
        .map(|id| chapters_of(&id))
        .unwrap_or_default();

    clear_rows(&ui.chapters_list);
    ui.seek.clear_marks();
    ui.chapters_button
        .set_visible(settings::get().show_chapters_button && !chapters.is_empty());

    for chapter in &chapters {
        let label = gtk::Label::builder()
            .label(format!(
                "{}  {}",
                format::duration(chapter.start),
                chapter.title
            ))
            .xalign(0.0)
            .margin_top(6)
            .margin_bottom(6)
            .margin_start(12)
            .margin_end(12)
            .build();
        ui.chapters_list.append(&label);
    }

    if let Some(total) = chapters.last().map(|chapter| chapter.end) {
        for chapter in chapters.iter().skip(1) {
            ui.seek
                .add_mark(chapter.start / total, gtk::PositionType::Bottom, None);
        }
    }
}

/// What the seek bar tells about the point `x` of its `width` pixels: the chapter and sponsor
/// segment there, and the frame of the video there once its storyboard is made.
pub fn seek_tooltip(x: f64, width: f64) -> Option<(String, Option<gdk::Texture>)> {
    let ui = ui::get();
    let id = ui.player.id()?;
    let duration = ui.player.duration();
    if duration <= 0.0 || width <= 0.0 {
        return None;
    }
    let time = (x / width).clamp(0.0, 1.0) * duration;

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
        .1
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
fn texture(image: Thumbnail) -> gdk::Texture {
    let bytes = glib::Bytes::from_owned(image.rgba);
    gdk::MemoryTexture::new(
        image.width as i32,
        image.height as i32,
        gdk::MemoryFormat::R8g8b8a8,
        &bytes,
        image.width as usize * 4,
    )
    .upcast()
}

/// Paints the sponsor segments on the seek bar.
fn show_sponsor_marks(segments: Vec<(f64, f64)>) {
    let ui = ui::get();
    ui.sponsor_spans.borrow_mut().1 = segments;
    ui.seek_marks.queue_draw();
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
fn local_path(id: &str) -> Option<PathBuf> {
    if let Some(path) = id.strip_prefix(collections::LOCAL_PREFIX) {
        return Some(PathBuf::from(path)).filter(|path| path.exists());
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
fn shorts_hidden() -> bool {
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

    ui.title_stack
        .set_visible_child_name(if restricted { "restricted" } else { "search" });
    ui.downloads.set_visible(!restricted);
    update_related();
    // The subscriptions would be a way around the restricted mode.
    ui.subs_toggle.set_visible(!restricted);
    if restricted {
        set_sidebar_toggle(&ui.subs_toggle, false);
    }
    ui.settings_button.set_visible(!restricted);
    ui.controls_button
        .set_visible(settings::get().show_restricted_controls);
    ui.controls_button.set_tooltip_text(Some(if restricted {
        "Turn off the restricted mode"
    } else {
        "Turn on the restricted mode"
    }));
    ultra_strict_changed();
}

/// Locks the volume, the queue and starting or stopping videos on the desktop while the ultra
/// strict mode is on, for the remote alone to change them.
pub fn ultra_strict_changed() {
    let ui = ui::get();
    let locked = profile::ultra_strict();
    ui.volume.set_sensitive(!locked);
    ui.clear_queue.set_sensitive(!locked);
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
    let ui = ui::get();
    let settings = settings::get();
    let popped = ui.popout.borrow().is_some();

    ui.theater_button
        .set_visible(!popped && settings.show_theater_button);
    ui.fullscreen_button
        .set_visible(settings.show_fullscreen_button);
    ui.popout_button.set_visible(settings.show_popout_button);
    ui.speed.set_visible(settings.show_speed_button);
    ui.controls_button
        .set_visible(settings.show_restricted_controls);
    crate::preferences::show_restricted_controls(settings.show_restricted_controls);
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
    // The videos watched belong to the history of the mode that is now on.
    crate::ui::refresh_watched();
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
    ui.allow_channel.set_label(channel.unwrap_or_default());
    let video_visible = match &video {
        Some((_, allowed)) => editable || *allowed,
        None => false,
    };
    ui.allow_video.set_visible(show && video_visible);
    ui.allow_video
        .set_label(video.map(|(label, _)| label).unwrap_or_default());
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
        ui.mute_channel.set_label(if muted_now {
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
            .set_label(if hidden { "Unhide" } else { "Hide" });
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
                } else if matches!(current(), Page::Home) {
                    controls::show_home();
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
    crate::preferences::refresh_muted();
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
            ui.channel_link.set(None);

            ui.syncing.set(true);
            ui.search_entry.set_text(&query);
            ui.sort.set_selected(sort as u8 as u32);
            ui.filter.set_selected(filter as u8 as u32);
            ui.syncing.set(false);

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
            ui.stack.set_visible_child_name("home");
            controls::show_home();
            if !profile::restricted() {
                show_feed();
            }
        }
        Page::Settings => {
            ui.stack.set_visible_child_name("settings");
            controls::show_settings();
        }
        Page::Playlist { id, title } => {
            ui.channel_header.set_visible(true);
            ui.channel_title.set_text(&title);
            // There is nothing to search in a playlist.
            ui.channel_entry.set_visible(false);
            ui.channel_link.set(Some(&format!(
                "https://www.youtube.com/playlist?list={}",
                crate::fetch::bare_id(&id)
            )));

            show_listing(key, Source::Playlist { id });
        }
        Page::Channel { id, name, query } => {
            ui.channel_header.set_visible(true);
            ui.channel_title.set_text(&name);
            ui.channel_avatar.set_text(Some(&name));
            ui.channel_avatar.set_visible(true);
            channel_avatar(&id, &ui.channel_avatar);
            ui.channel_entry.set_text(&query);
            ui.channel_entry.set_visible(true);
            ui.channel_link.set(Some(&crate::fetch::channel_url(&id)));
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
            ui.stack.set_visible_child_name("video");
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
            ui.channel_avatar.set_visible(false);
            ui.channel_entry.set_visible(false);
            ui.channel_link.set(None);

            show_listing(key, Source::Related { id: entry.id });
        }
        Page::Cache => show_cache(),
        Page::History => show_history(watched_shown),
        Page::Collection(name) => {
            ui.stack.set_visible_child_name("collection");
            library::show_collection(&name);
        }
        Page::Allowed { query } => {
            ui.channel_header.set_visible(false);
            ui.channel_link.set(None);
            ui.allowed_entry.set_text(&query);
            show_allowed(key, &query);
        }
        Page::Person { pubkey } => show_person(key, &pubkey),
    }

    update_details(&ui);
    update_allow_buttons();
    update_subscribe_button();
    scroll_back(&ui, scrolls, shown);
}

/// The scrolled windows of the page on screen, not those inside them.
fn page_scrolls(ui: &Ui) -> Vec<gtk::ScrolledWindow> {
    fn find(widget: &gtk::Widget, found: &mut Vec<gtk::ScrolledWindow>) {
        if let Some(window) = widget.downcast_ref::<gtk::ScrolledWindow>() {
            found.push(window.clone());
            return;
        }
        let mut child = widget.first_child();
        while let Some(widget) = child {
            find(&widget, found);
            child = widget.next_sibling();
        }
    }
    let mut found = Vec::new();
    if let Some(page) = ui.stack.visible_child() {
        find(&page, &mut found);
    }
    found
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
        .map(|window| {
            (
                window.downgrade(),
                window.hadjustment().value(),
                window.vadjustment().value(),
            )
        })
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
/// lists may not be laid out yet or still be arriving, so this is tried again on each frame
/// until it is reached, the page is scrolled by hand, or another one is shown (`shown`).
fn scroll_back(ui: &Ui, scrolls: Vec<Scroll>, shown: u64) {
    let scrolls = if scrolls.is_empty() {
        page_scrolls(ui)
            .iter()
            .map(|window| (window.downgrade(), 0.0, 0.0))
            .collect()
    } else {
        scrolls
    };
    let started = glib::monotonic_time();
    for (window, across, down) in scrolls {
        let Some(window) = window.upgrade() else {
            continue;
        };
        let frames = Cell::new(0);
        // Where each adjustment was left on the last frame, and how long it was then.
        let last: Cell<Option<[(f64, f64); 2]>> = Cell::new(None);
        window.add_tick_callback(move |window, _| {
            if with(|state| state.shown_count) != shown
                || glib::monotonic_time() - started > SCROLL_BACK_MICROS
            {
                return glib::ControlFlow::Break;
            }
            let adjustments = [(window.hadjustment(), across), (window.vadjustment(), down)];
            // The first frames lay the page out, which may move it.
            frames.set(frames.get() + 1);
            let moved = |(adjustment, _): &(gtk::Adjustment, f64), (value, upper): (f64, f64)| {
                (adjustment.value() - value).abs() > 0.5 && adjustment.upper() == upper
            };
            if frames.get() > 3
                && let Some(last) = last.get()
                && adjustments.iter().zip(last).any(|(a, l)| moved(a, l))
            {
                return glib::ControlFlow::Break;
            }
            let mut reached = true;
            for (adjustment, target) in &adjustments {
                if (adjustment.value() - target).abs() > 0.5 {
                    adjustment.set_value(*target);
                }
                reached &= (adjustment.value() - target).abs() <= 0.5;
            }
            last.set(Some(
                adjustments.map(|(adjustment, _)| (adjustment.value(), adjustment.upper())),
            ));
            // Laid out where it should be, and staying there.
            if reached && frames.get() > 3 {
                glib::ControlFlow::Break
            } else {
                glib::ControlFlow::Continue
            }
        });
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
    crate::preferences::refresh_muted();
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

    ui::get().window.connect_close_request(|_| {
        save_session();
        glib::Propagation::Proceed
    });
    glib::timeout_add_seconds_local(15, || {
        if !ui::get().player.is_paused() {
            save_session();
        }
        glib::ControlFlow::Continue
    });

    suggest_next();
    refresh_feed();
    glib::timeout_add_seconds_local(FEED_REFRESH_SECONDS, || {
        refresh_feed();
        glib::ControlFlow::Continue
    });
    glib::timeout_add_seconds_local(SOCIAL_SYNC_SECONDS, || {
        social_sync();
        glib::ControlFlow::Continue
    });
    // Downloads left behind by a crash, or by a video taken out of the queue, don't stay.
    glib::timeout_add_seconds_local(CACHE_CLEANUP_SECONDS, || {
        cleanup_partials();
        glib::ControlFlow::Continue
    });
}

pub fn search(query: &str, sort: SearchSort, filter: SearchFilter) {
    let query = query.trim();
    if let Some(id) = crate::fetch::video_id_of_link(query) {
        // The details fill in the rest once they arrive.
        navigate(Page::Video(Entry {
            id: crate::fetch::youtube_id(&id),
            url: format!("https://www.youtube.com/watch?v={id}"),
            title: String::new(),
            channel: String::new(),
            channel_id: String::new(),
            channels: Vec::new(),
            duration: None,
            views: None,
            published: None,
        }));
    } else if let Some((id, url)) = crate::fetch::rumble_video_of_link(query) {
        navigate(Page::Video(Entry {
            id: crate::fetch::rumble_id(&id),
            url,
            title: String::new(),
            channel: String::new(),
            channel_id: String::new(),
            channels: Vec::new(),
            duration: None,
            views: None,
            published: None,
        }));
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
        ui.results_status
            .set_text(&format!("Failed to load: {error}"));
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
            ui::refresh_watched();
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
    ui::refresh_watched();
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

fn start_download(entry: Entry) {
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

/// Checks the size the video has in the player in the settings menu of the player.
fn sync_size_buttons(id: &str) {
    let ui = ui::get();
    let height = wanted_size(id).unwrap_or(settings::get().max_height);

    ui.syncing.set(true);
    for (button, (size, _)) in ui.size_buttons.iter().zip(settings::QUALITIES) {
        if size == height {
            button.set_active(true);
        }
    }
    ui.syncing.set(false);
}

/// Plays the video from another file, from where it was.
fn swap_playback(entry: &Entry, path: &std::path::Path) {
    let ui = ui::get();
    let (position, paused) = (ui.player.position(), ui.player.is_paused());

    apply_caption_mode(Some(&entry.id));
    ui.player.load(&entry.id, &path.to_string_lossy());
    with(|state| state.pending_seek = Some((entry.id.clone(), position)));
    ui.player.set_paused(paused);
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
    apply_immersive();
}

/// Shows the progress bar with the time, or the skip buttons when it is hidden. Filling the window
/// has more of them.
pub fn apply_progress_bar(fullscreen: bool) {
    let ui = ui::get();
    let hidden = settings::get().hide_progress_bar;
    ui.seek_row.set_visible(!hidden);
    for (button, fullscreen_only) in &ui.skip_buttons {
        button.set_visible(hidden && (fullscreen || !fullscreen_only));
    }
}

/// Jumps forward or back in the video.
pub fn skip(seconds: f64) {
    let ui = ui::get();
    let duration = ui.player.duration();
    if duration > 0.0 {
        with(|state| state.chapter_stop = None);
        let target = (ui.player.position() + seconds).clamp(0.0, duration);
        ui.player.seek_to(target);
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
    set_sidebar_toggle(&ui.queue_toggle, true);
    let previous = with(|state| {
        state.watched_through = None;
        if state.start_paused.as_deref() != Some(&entry.id) {
            state.start_paused = None;
        }
        state.playing.replace(entry.clone())
    });
    caption_options_changed();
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
    sync_size_buttons(&entry.id);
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
            ui.player_status.set_text("The file is no longer there");
            ui.player_status.set_visible(true);
        }
        None => {
            // Black screen rather than the previous video, paused, while this one downloads.
            remember_position();
            ui.player.stop();
            with(|state| state.awaiting_play = Some(entry.id.clone()));
            ui.player_status.set_text(&downloading_status(&entry.id));
            ui.player_status.set_visible(true);
            show_pause_button(is_paused());
            show_player_controls();
            start_download(entry.clone());
        }
    }
}

/// Writes the queue, the video in the player and where the queued videos were left off.
fn save_session() {
    remember_position();
    let (queue, playing, positions) = with(|state| {
        let queue: Vec<Entry> = state.queue.iter().map(|item| item.entry.clone()).collect();
        // The video playing may not be in the queue: one opened from a link or a file is not.
        let playing_id = state.playing.as_ref().map(|entry| entry.id.as_str());
        let positions = state
            .positions
            .iter()
            .filter(|(id, _)| {
                playing_id == Some(id.as_str()) || queue.iter().any(|entry| &entry.id == *id)
            })
            .map(|(id, position)| (id.clone(), *position))
            .collect();
        (queue, state.playing.clone(), positions)
    });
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
    ui.player.load(&entry.id, &path.to_string_lossy());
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
    ui.play_button.set_icon_name(if paused {
        "media-playback-start-symbolic"
    } else {
        "media-playback-pause-symbolic"
    });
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
    ui::get().play_button.set_icon_name(if paused {
        "media-playback-start-symbolic"
    } else {
        "media-playback-pause-symbolic"
    });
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
    if let Some(window) = dock_player(&ui) {
        window.close();
    }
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
    caption_options_changed();
    ui.player_status.set_visible(false);
    ui.shortcuts.set_visible(false);
    // The list hides the bar, which the next video wants back.
    ui.player_controls.set_visible(true);
    ui.player_frame.set_visible(false);
    ui.play_button
        .set_icon_name("media-playback-pause-symbolic");
    refresh_queue();
}

pub fn set_speed(speed: f64) {
    ui::get().player.set_speed(speed);
    remember_playback(|state| state.speed = Some(speed));
}

/// `volume` goes from 0 to 1.
pub fn set_volume(volume: f64) {
    ui::get().player.set_volume(volume * 100.0);
    remember_playback(|state| state.volume = Some(volume));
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
    let ui = ui::get();
    let saved = state::get();
    if let Some(volume) = saved.volume {
        ui.volume_scale.set_value(volume.clamp(0.0, 1.0));
    }
    if let Some(speed) = saved.speed {
        ui::select_speed(speed.clamp(ui::MIN_SPEED, ui::MAX_SPEED));
    }
    sync_caption_mode(saved.caption_mode);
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

/// The thumbnails option changed, so the textures kept are of the other kind. Everything
/// on screen asks for its thumbnail again, the rest when it is shown.
pub fn thumbnails_changed() {
    with(|state| {
        state.thumbnails = [HashMap::new(), HashMap::new()];
        state.thumbnails_requested.clear();
    });
    ui::refresh_thumbnails();
    refresh_queue();

    // The picture of the video page, which isn't part of a list.
    if let Page::Video(entry) = current() {
        let ui = ui::get();
        let large = thumbnail(&entry.id, true, None);
        let small = with(|state| state.thumbnails[0].get(&entry.id).cloned());
        ui.video_picture.set_paintable(large.or(small).as_ref());
    }
}

/// Brings the subtitle choices up to date with a new default language.
pub fn default_language_changed() {
    let ui = ui::get();
    if let Some(button) = ui.caption_modes.get(CaptionMode::Default as usize) {
        button.set_label(Some(&caption_mode_label(CaptionMode::Default)));
    }
    caption_options_changed();
}

/// Rumble videos have no subtitles, so their choices are left out.
fn caption_options_changed() {
    let ui = ui::get();
    let rumble = playing_rumble();
    for (index, button) in ui.caption_modes.iter().enumerate() {
        let has_default = index != CaptionMode::Default as usize || settings::language().is_some();
        button.set_visible(!rumble && has_default);
    }
    ui.captions_button
        .set_visible(!rumble && !ui.caption_tracks.borrow().0.is_empty());
}

/// Checks the choice for the mode, without acting on it.
fn sync_caption_mode(mode: CaptionMode) {
    let ui = ui::get();
    ui.syncing.set(true);
    if let Some(button) = ui.caption_modes.get(mode as usize) {
        button.set_active(true);
    }
    ui.syncing.set(false);
    default_language_changed();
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
    sync_caption_mode(mode);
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
    ui.captions_button.popdown();
    match track {
        Some(id) => ui.player.select_caption(id),
        None => {
            sync_caption_mode(CaptionMode::Off);
            set_caption_mode(CaptionMode::Off);
        }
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

    clear_rows(&ui.captions_list);
    ui.captions_button
        .set_visible(!now.0.is_empty() && !playing_rumble());
    let selected = now.1;
    let rows = std::iter::once(("Off", selected.is_none())).chain(
        now.0
            .iter()
            .map(|t| (t.label.as_str(), selected == Some(t.id))),
    );
    for (label, active) in rows {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        row.set_margin_top(6);
        row.set_margin_bottom(6);
        row.set_margin_start(12);
        row.set_margin_end(12);
        let name = gtk::Label::builder()
            .label(label)
            .xalign(0.0)
            .hexpand(true)
            .build();
        row.append(&name);
        let check = gtk::Image::from_icon_name("object-select-symbolic");
        check.set_opacity(if active { 1.0 } else { 0.0 });
        row.append(&check);
        ui.captions_list.append(&row);
    }
    *ui.caption_tracks.borrow_mut() = now;
}

pub fn volume_icon(volume: f64, muted: bool) -> &'static str {
    match volume {
        _ if muted || volume <= 0.0 => "audio-volume-muted-symbolic",
        v if v < 0.34 => "audio-volume-low-symbolic",
        v if v < 0.67 => "audio-volume-medium-symbolic",
        _ => "audio-volume-high-symbolic",
    }
}

pub fn toggle_mute() {
    if locked_by_remote() {
        return;
    }
    let ui = ui::get();
    let muted = !ui.player.is_muted();
    ui.player.set_muted(muted);
    ui.volume
        .set_icon_name(volume_icon(ui.volume_scale.value(), muted));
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
    ui.volume_scale
        .set_value((ui.volume_scale.value() + delta).clamp(0.0, 1.0));
    player_message(&format!(
        "Volume: {}%",
        (ui.volume_scale.value() * 100.0).round()
    ));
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
    let ui = ui::get();
    let Some(id) = ui.player.id() else {
        return;
    };
    let chapters = chapters_of(&id);
    let position = ui.player.position();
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
            ui.player.seek_to(chapters[i].start);
            player_message(&chapters[i].title);
        }
        _ if direction < 0 => ui.player.seek_to(0.0),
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
    let ui = ui::get();
    let duration = ui.player.duration();
    if duration > 0.0 {
        with(|state| state.chapter_stop = None);
        ui.player.seek_to(fraction * duration);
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

    if ui.popout.borrow().is_none() {
        ui.theater.set(false);
    }
    if fullscreen {
        let window = video_window(&ui);
        ui.was_fullscreen.set(window.is_fullscreen());
        ui.fullscreen.set(true);
        window.set_fullscreened(true);
    } else {
        leave_fullscreen(&ui);
    }
    apply_immersive();
    show_player_controls();
}

/// Fills the window with the video, leaving fullscreen when it was on.
pub fn toggle_theater() {
    let ui = ui::get();
    if ui.popout.borrow().is_some() {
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
    if ui.popout.borrow().is_some() {
        if let Some(window) = dock_player(&ui) {
            window.close();
        }
        return;
    }
    if !ui.player_frame.is_visible() {
        return;
    }
    pop_out(&ui);
}

/// The window the video is in, its own when it is popped out.
fn video_window(ui: &crate::ui::Ui) -> gtk::Window {
    match ui.popout.borrow().as_ref() {
        Some(window) => window.clone(),
        None => ui.window.clone().upcast(),
    }
}

fn pop_out(ui: &crate::ui::Ui) {
    crate::log::info!("popping the player out");
    // A window of its own, free of this one's layout and fullscreen.
    ui.theater.set(false);
    leave_fullscreen(ui);

    let header = adw::HeaderBar::new();
    header.set_title_widget(Some(
        &gtk::Label::builder()
            .label("Cathode")
            .css_classes(["heading"])
            .build(),
    ));
    let window = gtk::Window::builder()
        .title("Cathode")
        .default_width(960)
        .default_height(540)
        .build();
    window.set_titlebar(Some(&header));
    ui.player_frame.unparent();
    window.set_child(Some(&ui.player_frame));
    window.connect_fullscreened_notify(|_| fullscreen_changed());
    // Closing the window leaves the video playing here, in the sidebar.
    window.connect_close_request(|_| {
        let ui = ui::get();
        dock_player(&ui);
        glib::Propagation::Proceed
    });

    *ui.popout.borrow_mut() = Some(window.clone());
    apply_immersive();
    window.present();
    show_player_controls();
}

/// Takes the video out of its own window, if it has one, and gives the window back to close.
fn dock_player(ui: &crate::ui::Ui) -> Option<gtk::Window> {
    let window = ui.popout.borrow_mut().take()?;
    crate::log::info!("docking the player back");
    // The fullscreen of the video was its window's, which is going away.
    ui.fullscreen.set(false);
    // Take the video out of the window before it starts closing: a window that still had it
    // would unparent it from the queue sidebar afterwards.
    window.set_child(None::<&gtk::Widget>);
    ui.queue_content.append(&ui.player_frame);
    ui.player_frame.set_vexpand(false);
    ui.player_frame.set_valign(gtk::Align::Fill);
    // The tick callback may be asleep until the frame has a height again.
    ui.player_overlay.set_vexpand(false);
    let width = ui.queue_content.width();
    if width > 0 {
        let height = (width as f32 * 9.0 / 16.0).round() as i32;
        ui.player_overlay.set_height_request(height);
    }
    apply_immersive();
    Some(window)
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
fn leave_fullscreen(ui: &crate::ui::Ui) {
    if ui.fullscreen.replace(false) && !ui.was_fullscreen.get() {
        video_window(ui).set_fullscreened(false);
    }
}

/// Closes the list of shortcuts, or else leaves theater mode and fullscreen. False when there was
/// nothing to close.
pub fn escape() -> bool {
    let ui = ui::get();
    if ui.shortcuts.is_visible() {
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

/// Theater mode and fullscreen make the queue sidebar take the whole window, with only the player
/// in it. The header bar, and with it the window buttons, goes away.
fn apply_immersive() {
    let ui = ui::get();
    let popped = ui.popout.borrow().is_some();
    let fullscreen = ui.fullscreen.get();
    let theater = ui.theater.get() && !popped;
    // The video fills the window it is in, whichever that is.
    let filling = popped || theater || fullscreen;
    // Only the main window's layout changes: a popped out video has its own.
    let immersive = !popped && (theater || fullscreen);
    let split = &ui.queue_split;

    // The way out floats over the video, where the header bar would be.
    ui.exit_theater.set_visible(theater && !fullscreen);
    ui.theater_button
        .set_visible(!popped && settings::get().show_theater_button);
    ui.theater_button.set_tooltip_text(Some(if theater {
        "Leave theater mode (Shift+F)"
    } else {
        "Theater mode (Shift+F)"
    }));
    let (icon, tooltip) = if fullscreen {
        ("view-restore-symbolic", "Leave fullscreen (F)")
    } else {
        ("view-fullscreen-symbolic", "Fullscreen (F)")
    };
    ui.fullscreen_button.set_icon_name(icon);
    ui.fullscreen_button.set_tooltip_text(Some(tooltip));
    ui.popout_button.set_icon_name(if popped {
        "process-stop-symbolic"
    } else {
        "window-new-symbolic"
    });
    ui.popout_button.set_tooltip_text(Some(if popped {
        "Bring the video back"
    } else {
        "Play in a separate window"
    }));
    apply_progress_bar(filling);

    // Sit under the queue normally, take the whole window once it is gone.
    ui.player_frame.set_vexpand(filling);
    ui.player_frame.set_valign(gtk::Align::Fill);

    let saved = with(|state| state.sidebar_widths);
    if immersive == saved.is_some() {
        return;
    }

    if immersive {
        with(|state| {
            state.sidebar_widths = Some((split.max_sidebar_width(), split.sidebar_width_fraction()))
        });
        set_sidebar_toggle(&ui.subs_toggle, false);
        set_sidebar_toggle(&ui.queue_toggle, true);
        split.set_max_sidebar_width(100000.0);
        split.set_sidebar_width_fraction(1.0);
    } else if let Some((max, fraction)) = saved {
        with(|state| state.sidebar_widths = None);
        split.set_max_sidebar_width(max);
        split.set_sidebar_width_fraction(fraction);
    }

    if let Some(content) = split.content() {
        content.set_visible(!immersive);
    }
    ui.queue_header.set_visible(!immersive);
    ui.queue_handle.set_visible(!immersive);
    ui.queue_scroll.set_visible(!immersive);
}

/// The window left or entered fullscreen, maybe on its own, for instance from the compositor.
pub fn fullscreen_changed() {
    let ui = ui::get();
    let window = video_window(&ui);
    if ui.popout.borrow().is_some() {
        // A window with only the video in it is fullscreen for the video.
        ui.fullscreen.set(window.is_fullscreen());
    } else if !window.is_fullscreen() {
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
    if ui.shortcuts.is_visible() {
        fit_shortcuts(&ui);
    }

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
    if ui.sponsor_spans.borrow().0 != duration {
        ui.sponsor_spans.borrow_mut().0 = duration;
        ui.seek_marks.queue_draw();
    }
    ui.time_label.set_text(&format!(
        "{} / {}",
        format::duration(position),
        format::duration(duration)
    ));
    if let Some(id) = ui.player.id() {
        refresh_queue_status(&id);
        if duration > 0.0 && position > WATCHED_SECONDS {
            mark_watched_seconds(&id);
        }
        if duration > 0.0 && position >= duration * WATCHED_FRACTION {
            watched_through(&id);
        }
    }
    // Don't fight the user dragging the slider.
    if duration > 0.0 && !ui.seek.state_flags().contains(gtk::StateFlags::ACTIVE) {
        ui.seek.set_value(position / duration);
    }
    ui.play_button.set_icon_name(if ui.player.is_paused() {
        "media-playback-start-symbolic"
    } else {
        "media-playback-pause-symbolic"
    });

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
    let (position, duration) = (ui.player.position(), ui.player.duration());
    let (volume, speed) = (ui.volume_scale.value(), ui::current_speed());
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
    let chapters = ui
        .player
        .id()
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
    ui::get().volume_scale.set_value(volume.clamp(0.0, 1.0));
}

pub fn remote_volume_by(change: f64) {
    remote_volume(ui::get().volume_scale.value() + change);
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

thread_local! {
    /// The "add to queue" buttons of the listings, which are disabled for the videos in the queue.
    static QUEUE_BUTTONS: RefCell<Vec<QueueButton>> = const { RefCell::new(Vec::new()) };
}

struct QueueButton {
    button: glib::WeakRef<gtk::Button>,
    /// Whether the button would be enabled if the video wasn't in the queue.
    usable: bool,
    /// The id of the video the button is for now, listings recycle their rows.
    id: Box<dyn Fn() -> Option<String>>,
}

/// Keeps `button` disabled while the video it is for is in the queue.
pub fn track_queue_button(
    button: &gtk::Button,
    usable: bool,
    id: impl Fn() -> Option<String> + 'static,
) {
    QUEUE_BUTTONS.with(|buttons| {
        buttons.borrow_mut().push(QueueButton {
            button: button.downgrade(),
            usable,
            id: Box::new(id),
        })
    });
    sync_queue_buttons();
}

pub fn sync_queue_buttons() {
    let queued: Vec<String> = with(|state| {
        state
            .queue
            .iter()
            .map(|item| item.entry.id.clone())
            .collect()
    });
    let locked = profile::ultra_strict();
    QUEUE_BUTTONS.with(|buttons| {
        buttons.borrow_mut().retain(|tracked| {
            let Some(button) = tracked.button.upgrade() else {
                return false;
            };
            let queued = (tracked.id)().is_some_and(|id| queued.contains(&id));
            button.set_sensitive(tracked.usable && !queued && !locked);
            true
        })
    });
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

fn queue_remove(id: &str) {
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
    ui::refresh_watched();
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

pub const CLEAR_QUEUE_LABEL: &str = "Clear queue";
const CONFIRM_CLEAR_QUEUE_LABEL: &str = "Confirm clearing the queue?";

/// Needs two clicks: the first asks for confirmation, which lapses after a few seconds.
/// The video playing stays in the queue.
pub fn clear_queue() {
    if locked_by_remote() {
        return;
    }
    let button = &ui::get().clear_queue;
    if button.label().as_deref() != Some(CONFIRM_CLEAR_QUEUE_LABEL) {
        button.set_label(CONFIRM_CLEAR_QUEUE_LABEL);
        glib::timeout_add_seconds_local_once(5, || {
            ui::get().clear_queue.set_label(CLEAR_QUEUE_LABEL);
        });
        return;
    }

    button.set_label(CLEAR_QUEUE_LABEL);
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

/// Updates the subtitle of one row, so that the others aren't rebuilt under the pointer while
/// hovering or dragging.
fn refresh_queue_status(id: &str) {
    let ui = ui::get();
    let Some(status) = with(|state| {
        let item = state.queue.iter().find(|item| item.entry.id == id)?;
        Some(queue_status(state, item))
    }) else {
        return;
    };

    let playing = playing_id();
    let mut child = ui.queue_list.first_child();
    while let Some(row) = child {
        if row.widget_name() == id {
            if let Some(row) = row.downcast_ref::<adw::ActionRow>() {
                let subtitle = queue_subtitle(id, status, playing.as_deref());
                // The clock calls this all the time, most of them change nothing.
                if row.subtitle().as_deref() != Some(subtitle.as_str()) {
                    row.set_subtitle(&subtitle);
                }
            }
            return;
        }
        child = row.next_sibling();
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

/// The video chosen to play, which may still be downloading, unlike the one loaded in the player.
fn playing_id() -> Option<String> {
    with(|state| state.playing.as_ref().map(|entry| entry.id.clone()))
}

pub fn refresh_queue() {
    sync_queue_buttons();
    let ui = ui::get();
    while let Some(row) = ui.queue_list.first_child() {
        ui.queue_list.remove(&row);
    }

    let playing = playing_id();
    let locked = profile::ultra_strict();
    let items: Vec<(Entry, String)> = with(|state| {
        state
            .queue
            .iter()
            .map(|item| (item.entry.clone(), queue_status(state, item)))
            .collect()
    });

    if items.is_empty() {
        ui.queue_list.append(
            &gtk::Label::builder()
                .label("The queue is empty")
                .css_classes(["dim-label"])
                .margin_top(24)
                .build(),
        );
    }

    for (entry, status) in items {
        let is_playing = playing.as_deref() == Some(&entry.id);

        let row = adw::ActionRow::builder()
            .title(&entry.title)
            .tooltip_text(&entry.title)
            .subtitle(queue_subtitle(&entry.id, status, playing.as_deref()))
            .title_lines(2)
            .use_markup(false)
            .activatable(true)
            .name(&entry.id)
            .build();
        row.connect_activated({
            let entry = entry.clone();
            move |_| open_video(entry.clone())
        });

        let play = gtk::Button::builder()
            .cursor(&crate::ui::pointer())
            .icon_name("media-playback-start-symbolic")
            .tooltip_text("Play")
            .valign(gtk::Align::Center)
            .sensitive(!is_playing && !locked && video_allowed(&entry))
            .css_classes(["flat", "circular"])
            .build();
        play.connect_clicked({
            let entry = entry.clone();
            move |_| self::play(entry.clone())
        });
        row.add_prefix(&play);

        if is_playing {
            row.add_css_class("queue-playing");
        } else if history::is_watched(&entry.id) {
            row.add_css_class("dim-label");
        }

        let remove = gtk::Button::builder()
            .cursor(&crate::ui::pointer())
            .icon_name("window-close-symbolic")
            .tooltip_text(if is_playing {
                "Stop and remove from the queue"
            } else {
                "Remove from the queue"
            })
            .valign(gtk::Align::Center)
            .visible(!locked)
            .css_classes(["flat", "circular"])
            .build();
        remove.connect_clicked({
            let id = entry.id.clone();
            move |_| queue_remove(&id)
        });
        row.add_suffix(&remove);

        if locked {
            ui.queue_list.append(&row);
            continue;
        }

        // Dragging a row onto another one moves it to that place.
        let source = gtk::DragSource::new();
        source.set_actions(gdk::DragAction::MOVE);
        source.connect_prepare({
            let id = entry.id.clone();
            move |_, _, _| Some(gdk::ContentProvider::for_value(&id.to_value()))
        });
        source.connect_drag_begin({
            let row = row.clone();
            move |source, _| {
                let paintable = gtk::WidgetPaintable::new(Some(&row));
                source.set_icon(Some(&paintable), 0, 0);
            }
        });
        row.add_controller(source);

        let target = gtk::DropTarget::new(String::static_type(), gdk::DragAction::MOVE);
        target.connect_drop({
            let id = entry.id.clone();
            move |_, value, _, _| match value.get::<String>() {
                Ok(dragged) => {
                    // The list is rebuilt, not while the drag is still ending.
                    let id = id.clone();
                    glib::idle_add_local_once(move || queue_move(&dragged, &id));
                    true
                }
                Err(_) => false,
            }
        });
        row.add_controller(target);

        ui.queue_list.append(&row);
    }
}

/// Moves a video of the queue to the place of another one.
fn queue_move(id: &str, onto: &str) {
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

/// Opens or closes a sidebar from code, which is not the user's choice to remember.
fn set_sidebar_toggle(toggle: &gtk::ToggleButton, open: bool) {
    let ui = ui::get();
    ui.syncing.set(true);
    toggle.set_active(open);
    ui.syncing.set(false);
}

/// Opens the sidebars that were open last time, and remembers when the user changes them.
fn restore_sidebars() {
    let ui = ui::get();
    let saved = state::get();
    set_sidebar_toggle(&ui.queue_toggle, saved.queue_sidebar_open);
    set_sidebar_toggle(&ui.subs_toggle, saved.subscriptions_sidebar_open);
    let [docked, floating] = ui.queue_fractions.get();
    ui.queue_fractions.set([
        saved.queue_sidebar_fraction.unwrap_or(docked),
        saved.queue_overlay_fraction.unwrap_or(floating),
    ]);

    let remember = |toggle: &gtk::ToggleButton, change: fn(&mut state::State, bool)| {
        toggle.connect_toggled(move |toggle| {
            if !ui::get().syncing.get()
                && let Err(error) = state::update(|state| change(state, toggle.is_active()))
            {
                crate::log::warning!("Cannot write the state: {error}");
            }
        });
    };
    remember(&ui.queue_toggle, |state, open| {
        state.queue_sidebar_open = open
    });
    remember(&ui.subs_toggle, |state, open| {
        state.subscriptions_sidebar_open = open
    });
}

// Subscriptions

fn unsubscribe(id: &str) {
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
    let filter = gtk::FileFilter::new();
    filter.set_name(Some("Subscriptions (CSV, JSON, FreeTube)"));
    for pattern in ["*.csv", "*.json", "*.db"] {
        filter.add_pattern(pattern);
    }
    let all = gtk::FileFilter::new();
    all.set_name(Some("All files"));
    all.add_pattern("*");
    let filters = gio::ListStore::new::<gtk::FileFilter>();
    filters.append(&filter);
    filters.append(&all);
    let dialog = gtk::FileDialog::builder()
        .title("Import Subscriptions")
        .modal(true)
        .filters(&filters)
        .default_filter(&filter)
        .build();
    dialog.open(Some(&ui::get().window), gio::Cancellable::NONE, |result| {
        // Closing the dialog is an error too, and nothing to complain about.
        if let Some(path) = result.ok().and_then(|file| file.path()) {
            import_subscriptions_from(&path);
        }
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
            .set_label(if subscribed { on } else { off });
        if subscribed {
            ui.subscribe_button.remove_css_class("suggested-action");
        } else {
            ui.subscribe_button.add_css_class("suggested-action");
        }
    }
}

/// Fills the sidebar.
fn refresh_subscriptions() {
    let ui = ui::get();
    while let Some(row) = ui.subscriptions_list.first_child() {
        ui.subscriptions_list.remove(&row);
    }

    let list = subscriptions::list();
    if list.is_empty() {
        ui.subscriptions_list.append(
            &gtk::Label::builder()
                .label("No subscriptions yet.")
                .justify(gtk::Justification::Center)
                .css_classes(["dim-label"])
                .margin_top(24)
                .margin_start(12)
                .margin_end(12)
                .build(),
        );
    }

    for subscription in list {
        let row = adw::ActionRow::builder()
            .title(&subscription.name)
            .title_lines(1)
            .use_markup(false)
            .activatable(true)
            .cursor(&crate::ui::pointer())
            .build();
        let avatar = adw::Avatar::new(32, Some(&subscription.name), true);
        channel_avatar(&subscription.id, &avatar);
        row.add_prefix(&avatar);
        row.connect_activated({
            let subscription = subscription.clone();
            move |_| open_channel(&subscription.id, &subscription.name)
        });

        let remove = gtk::Button::builder()
            .cursor(&crate::ui::pointer())
            .icon_name("window-close-symbolic")
            .tooltip_text("Unsubscribe")
            .valign(gtk::Align::Center)
            .css_classes(["flat", "circular"])
            .build();
        remove.connect_clicked({
            let id = subscription.id.clone();
            move |_| unsubscribe(&id)
        });
        row.add_suffix(&remove);

        ui.subscriptions_list.append(&row);
    }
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
        .map_or(0, |index| index as u32 + 1);
    ui.syncing.set(true);
    ui.channel_language_model.splice(0, 1, &[original.as_str()]);
    ui.channel_language_choice.set_selected(selected);
    ui.syncing.set(false);
    // Only the one in charge of the restricted mode gets to change it.
    ui.channel_language_choice
        .set_sensitive(!profile::restricted());
    ui.channel_language.set_visible(true);
    update_details(&ui);
}

/// The language at `index` of the choice was chosen for the titles of the channel shown, the
/// original one at 0. They are all asked for again in it.
pub fn channel_language_chosen(index: u32) {
    let Page::Channel { id, .. } = current() else {
        return;
    };
    let language = index
        .checked_sub(1)
        .and_then(|index| settings::YOUTUBE_LANGUAGES.get(index as usize))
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
fn kept_up_channels() -> Vec<(String, String)> {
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
        ui.controls.home.set_visible_child_name("open");
        return;
    }
    ui.controls.home.set_visible_child_name("feed");
    update_feed_tabs(&ui);
    if !subscribed {
        // The recommendations are all there is to show.
        ui.feed_tabs.set_visible_child_name("recommendations");
        feed_tab_changed();
        return;
    }

    // The feed is made of channel videos, which the settings may leave the Shorts out of.
    let feed: Vec<Entry> = subscriptions::feed()
        .into_iter()
        .filter(|entry| !(shorts_hidden() && entry.is_short()))
        .filter(|entry| !muted::hides(entry))
        .collect();
    let ids: Vec<String> = feed.iter().map(|entry| entry.id.clone()).collect();
    if with(|state| std::mem::replace(&mut state.feed_ids, ids.clone())) != ids {
        ui.feed_store.remove_all();
        append_to(&ui.feed_store, &feed);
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
        ui.suggestions_store.remove(position as u32);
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
    match ui.feed_tabs.visible_child_name().as_deref() {
        Some("suggestions") => {
            let ranked: Vec<Entry> = suggestions::ranked()
                .into_iter()
                .filter(|entry| !muted::hides(entry))
                .collect();
            let ids: Vec<String> = ranked.iter().map(|entry| entry.id.clone()).collect();
            if with(|state| std::mem::replace(&mut state.suggestion_ids, ids.clone())) != ids {
                ui.suggestions_store.remove_all();
                append_to(&ui.suggestions_store, &ranked);
            }
        }
        Some("recommendations") => show_recommendations(&ui),
        _ => {}
    }
    update_feed_status();
}

/// The category the menu over the recommendations picks, if not all of them.
fn recommendation_category(ui: &Ui) -> Option<String> {
    // The first item is all of them.
    (ui.recommendation_category.selected() as usize)
        .checked_sub(1)
        .and_then(|at| with(|state| state.recommendation_categories.get(at).cloned()))
        .map(|(category, _)| category)
}

/// Puts the categories in the menu, keeping it on the one it had picked while that's still there.
fn fill_category_menu(
    dropdown: &gtk::DropDown,
    categories: Vec<(String, usize)>,
    picked: Option<&String>,
) {
    if with(|state| state.recommendation_categories == categories) {
        return;
    }
    let mut names = vec!["All categories".to_string()];
    names.extend(
        categories
            .iter()
            .map(|(category, count)| format!("{category} ({count})")),
    );
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let at = picked
        .and_then(|picked| {
            categories
                .iter()
                .position(|(category, _)| category == picked)
        })
        .map_or(0, |at| at + 1);
    with(|state| state.recommendation_categories = categories);
    dropdown.set_model(Some(&gtk::StringList::new(&names)));
    dropdown.set_selected(at as u32);
}

/// Shows the recommendations the filter over them lets through.
fn show_recommendations(ui: &Ui) {
    let videos: Vec<social::Recommendation> = social::recommended()
        .into_iter()
        .filter(|video| !muted::hides(&video.entry))
        .collect();
    let picked = recommendation_category(ui);
    with(|state| state.filling_recommendation_filters = true);
    fill_category_menu(
        &ui.recommendation_category,
        social::categories(&videos),
        picked.as_ref(),
    );
    with(|state| state.filling_recommendation_filters = false);
    ui.recommendation_filter.refresh();

    // What was picked may be gone.
    let in_category = social::in_category(&videos, recommendation_category(ui).as_deref());
    let shown: Vec<Entry> = ui
        .recommendation_filter
        .criteria()
        .select(&in_category, hashtags_of);
    let ids: Vec<String> = shown.iter().map(|entry| entry.id.clone()).collect();
    with(|state| state.recommendation_counts = (shown.len(), videos.len()));
    if with(|state| std::mem::replace(&mut state.recommendation_ids, ids.clone())) != ids {
        ui.recommendations_store.remove_all();
        append_to(&ui.recommendations_store, &shown);
        ui.recommendations_scroll.vadjustment().set_value(0.0);
    }
}

/// The filter over the recommendations changed.
pub fn recommendation_filter_changed() {
    if with(|state| state.filling_recommendation_filters) {
        return;
    }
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
        ui.recommendation_category.set_selected(at as u32 + 1);
    }
}

/// Shows or hides what goes with the social recommendations, and syncs them if they're shown.
fn social_changed(show: bool) {
    let ui = ui::get();
    let page = |name: &str| {
        ui.feed_tabs
            .child_by_name(name)
            .map(|child| ui.feed_tabs.page(&child))
    };
    if let Some(suggestions) = page("suggestions") {
        suggestions.set_title(if show {
            "YouTube Suggestions"
        } else {
            "Suggestions"
        });
    }
    update_feed_tabs(&ui);
    crate::preferences::show_social(show);
    ui.following.set_visible(show);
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

/// Shows the tabs of the home page there is something for: the subscriptions' ones with
/// subscriptions, the recommendations with the social recommendations turned on.
fn update_feed_tabs(ui: &Ui) {
    let subscribed = !subscriptions::list().is_empty();
    let social = settings::get().show_social;
    let mut shown = 0;
    for (name, visible) in [
        ("latest", subscribed),
        ("suggestions", subscribed),
        ("recommendations", social),
    ] {
        if let Some(child) = ui.feed_tabs.child_by_name(name) {
            ui.feed_tabs.page(&child).set_visible(visible);
        }
        shown += visible as usize;
    }
    // A single tab needs no switching.
    ui.feed_switcher.set_visible(shown > 1);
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
    let ui = ui::get();
    while let Some(row) = ui.following_list.first_child() {
        ui.following_list.remove(&row);
    }
    if !settings::get().show_social {
        return;
    }

    let follows = social::follows();
    if follows.is_empty() {
        ui.following_list.append(
            &gtk::Label::builder()
                .label("Nobody followed yet.")
                .justify(gtk::Justification::Center)
                .css_classes(["dim-label"])
                .margin_top(12)
                .margin_bottom(12)
                .build(),
        );
    }
    for pubkey in follows {
        let hex = pubkey.to_hex();
        let person = social::profile(pubkey);
        let name = person.render_name();
        let row = adw::ActionRow::builder()
            .title(&name)
            .title_lines(1)
            .use_markup(false)
            .tooltip_text(pubkey.to_npub())
            .activatable(true)
            .cursor(&crate::ui::pointer())
            .build();
        row.connect_activated({
            let hex = hex.clone();
            move |_| open_person(&hex)
        });
        let avatar = adw::Avatar::new(32, Some(&name), true);
        let (picture, request) = with(|state| {
            (
                state.social_pictures.get(&hex).cloned(),
                state.social_profiles_requested.insert(hex.clone()),
            )
        });
        avatar.set_custom_image(picture.as_ref());
        row.add_prefix(&avatar);
        ui.following_list.append(&row);
        if request {
            send(Request::SocialProfile { pubkey: hex });
        }
    }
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
    ui.stack.set_visible_child_name("results");
    ui.store.remove_all();
    show_channel_results(&[]);
    let Ok(pubkey) = hex.parse::<ritualistic::PubKey>() else {
        ui.channel_header.set_visible(false);
        ui.channel_link.set(None);
        ui.results_status.set_text("Not a valid public key");
        return;
    };

    let person = social::profile(pubkey);
    let name = person.render_name();
    ui.channel_header.set_visible(true);
    ui.channel_title.set_text(&name);
    ui.channel_avatar.set_text(Some(&name));
    ui.channel_avatar.set_visible(true);
    ui.channel_avatar.set_widget_name(hex);
    let picture = with(|state| state.social_pictures.get(hex).cloned());
    ui.channel_avatar.set_custom_image(picture.as_ref());
    ui.channel_entry.set_visible(false);
    ui.channel_link.set(Some(&pubkey.to_npub()));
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
fn clear_about(ui: &ui::Ui) {
    ui.page_about.set_visible(false);
    while let Some(child) = ui.page_facts.first_child() {
        ui.page_facts.remove(&child);
    }
}

/// Shows the details only when there is something in them.
fn update_details(ui: &ui::Ui) {
    let any = ui.channel_link.row.is_visible()
        || ui.page_about.is_visible()
        || ui.channel_language.is_visible()
        || ui.page_facts.first_child().is_some();
    ui.page_details.set_visible(any);
    ui.page_details_toggle.set_visible(any);
}

fn set_about(ui: &ui::Ui, text: &str) {
    ui.page_about.set_text(text);
    ui.page_about.set_visible(!text.is_empty());
}

fn fact_label(text: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .xalign(0.0)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .selectable(true)
        .focusable(false)
        .css_classes(["dim-label"])
        .build()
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
        ui.channel_avatar.set_text(Some(name));
    }
    set_about(&ui, about.description.trim());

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
        ui.page_facts.append(&fact_label(&facts.join("   ")));
    }
    if !about.tags.is_empty() {
        ui.page_facts
            .append(&fact_label(&format!("Tags: {}", about.tags.join(", "))));
    }
    update_details(&ui);
}

/// Puts what the metadata says on the page, and the public key and the relays in the details.
/// Without `relays`, `looked_up` tells whether the indexers were asked for them already.
fn fill_person_details(
    ui: &ui::Ui,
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

    let facts: Vec<String> = [
        ("Address", given(&metadata.nip05)),
        ("Website", given(&metadata.website)),
        ("Lightning", given(&metadata.lud16)),
    ]
    .into_iter()
    .filter_map(|(name, value)| {
        let value = glib::markup_escape_text(value?);
        Some(if name == "Website" {
            format!("{name}: <a href=\"{value}\">{value}</a>")
        } else {
            format!("{name}: {value}")
        })
    })
    .collect();
    if !facts.is_empty() {
        let facts_label = fact_label("");
        facts_label.set_markup(&facts.join("   "));
        ui.page_facts.append(&facts_label);
    }
    ui.page_facts
        .append(&fact_label(&format!("Public key: {}", pubkey.to_hex())));

    let heading = gtk::Label::builder()
        .label("Relays")
        .xalign(0.0)
        .margin_top(6)
        .css_classes(["heading"])
        .build();
    ui.page_facts.append(&heading);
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
    ui.page_facts.append(&fact_label(&relays));
}

fn update_feed_status() {
    let ui = ui::get();
    if ui.feed_tabs.visible_child_name().as_deref() == Some("recommendations") {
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
        ui.feed_status.set_tooltip_text(Some(&text));
        return;
    }
    if ui.feed_tabs.visible_child_name().as_deref() == Some("suggestions") {
        let (done, total) = suggestions::progress();
        let text = if done < total {
            format!("Looking for new suggestions… {done} of {total}")
        } else {
            String::new()
        };
        ui.feed_refresh.set_visible(false);
        ui.feed_status.set_text(&text);
        ui.feed_status.set_tooltip_text(Some(&text));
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
    ui.feed_status.set_tooltip_text(Some(&text));
}

// History page

/// Shows the history from its latest video, as many as `shown` at first if it was shown before.
fn show_history(shown: usize) {
    let ui = ui::get();
    ui.stack.set_visible_child_name("history");

    while let Some(list) = ui.history_box.first_child() {
        ui.history_box.remove(&list);
    }
    *ui.history_current.borrow_mut() = None;
    ui.history_empty.set_visible(false);
    ui.history_scroll.vadjustment().set_value(0.0);

    with(|state| {
        state.history_offset = u64::MAX;
        state.history_done = false;
        state.history_day = None;
        state.watched_shown = 0;
    });
    history_more(shown.max(HISTORY_PAGE));
}

/// Called as the page is scrolled (`scrolled`) or resized: reads more of the file if the end of
/// what is shown is near, or if what is shown doesn't even fill the page.
pub fn history_check(scrolled: bool) {
    let ui = ui::get();
    if ui.stack.visible_child_name().as_deref() != Some("history")
        || with(|state| state.history_done)
    {
        return;
    }

    let adjustment = ui.history_scroll.vadjustment();
    let page = adjustment.page_size();
    let bottom = adjustment.value() + page;
    let more = if scrolled {
        bottom >= adjustment.upper() - 200.0
    } else {
        page > 0.0 && adjustment.upper() <= page
    };
    if more {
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

    for item in watched {
        let Ok(time) = glib::DateTime::from_unix_local(item.watched) else {
            continue;
        };
        let day = time
            .format("%Y-%m-%d")
            .map(|day| day.to_string())
            .unwrap_or_default();

        // Each day gets a heading and a list of its own.
        if with(|state| state.history_day.replace(day.clone())).as_deref() != Some(&day) {
            ui.history_box.append(
                &gtk::Label::builder()
                    .label(day_name(&time))
                    .xalign(0.0)
                    .css_classes(["heading"])
                    .build(),
            );
            let list = gtk::ListBox::builder()
                .selection_mode(gtk::SelectionMode::None)
                .css_classes(["boxed-list"])
                .build();
            ui.history_box.append(&list);
            *ui.history_current.borrow_mut() = Some(list);
        }
        let Some(list) = ui.history_current.borrow().clone() else {
            continue;
        };

        let entry = item.entry;
        let mut subtitle = Vec::new();
        if !entry.channel.is_empty() {
            subtitle.push(entry.channel.clone());
        }
        if let Some(duration) = entry.duration {
            subtitle.push(format::duration(duration));
        }
        if let Ok(clock) = time.format("%H:%M") {
            subtitle.push(clock.to_string());
        }

        let picture = gtk::Picture::builder()
            .width_request(112)
            .height_request(63)
            .content_fit(gtk::ContentFit::Cover)
            .valign(gtk::Align::Center)
            .overflow(gtk::Overflow::Hidden)
            .css_classes(["card"])
            .build();
        picture.set_widget_name(&entry.id);
        picture.set_paintable(thumbnail(&entry.id, false, Some(&picture)).as_ref());

        let row = adw::ActionRow::builder()
            .title(&entry.title)
            .tooltip_text(&entry.title)
            .subtitle(subtitle.join("  ·  "))
            .title_lines(2)
            .use_markup(false)
            .activatable(true)
            .cursor(&crate::ui::pointer())
            .build();
        row.add_prefix(&picture);
        let play = gtk::Button::builder()
            .cursor(&crate::ui::pointer())
            .icon_name("media-playback-start-symbolic")
            .tooltip_text("Play")
            .valign(gtk::Align::Center)
            .css_classes(["flat", "circular"])
            .build();
        play.connect_clicked({
            let entry = entry.clone();
            move |_| play_now(entry.clone())
        });
        row.add_suffix(&play);
        let delete = gtk::Button::builder()
            .cursor(&crate::ui::pointer())
            .icon_name("edit-delete-symbolic")
            .tooltip_text("Remove from the history")
            .valign(gtk::Align::Center)
            .css_classes(["flat", "circular"])
            .build();
        delete.connect_clicked({
            let id = entry.id.clone();
            let row = row.clone();
            let list = list.clone();
            move |_| {
                if let Err(error) = history::remove(&id) {
                    toast(&format!("Could not write the history: {error}"));
                    return;
                }
                ui::refresh_watched();
                // The place to read on from is before the rows shown, it doesn't move.
                list.remove(&row);
                with(|state| state.watched_shown = state.watched_shown.saturating_sub(1));
                if list.first_child().is_none() {
                    let ui = ui::get();
                    if let Some(heading) = list.prev_sibling() {
                        ui.history_box.remove(&heading);
                    }
                    ui.history_box.remove(&list);
                    if ui.history_current.borrow().as_ref() == Some(&list) {
                        *ui.history_current.borrow_mut() = None;
                        with(|state| state.history_day = None);
                    }
                    if ui.history_box.first_child().is_none() {
                        if with(|state| state.history_done) {
                            ui.history_empty.set_visible(true);
                        } else {
                            history_more(HISTORY_PAGE);
                        }
                    }
                }
            }
        });
        row.add_suffix(&delete);
        row.connect_activated(move |_| open_video(entry.clone()));
        list.append(&row);
    }

    if with(|state| state.history_day.is_none()) {
        ui.history_empty.set_visible(true);
    }
}

/// "Today", "Yesterday" or the date.
fn day_name(time: &glib::DateTime) -> String {
    let same_day = |other: &glib::DateTime| {
        (time.year(), time.day_of_year()) == (other.year(), other.day_of_year())
    };

    if let Ok(now) = glib::DateTime::now_local() {
        if same_day(&now) {
            return "Today".to_string();
        }
        if now.add_days(-1).is_ok_and(|yesterday| same_day(&yesterday)) {
            return "Yesterday".to_string();
        }
    }
    time.format("%A, %-d %B %Y")
        .map(|name| name.to_string())
        .unwrap_or_default()
}

// Cache page

fn show_cache() {
    let ui = ui::get();
    ui.stack.set_visible_child_name("cache");

    while let Some(row) = ui.cache_list.first_child() {
        ui.cache_list.remove(&row);
    }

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

        let row = adw::ActionRow::builder()
            .title(&entry.title)
            .tooltip_text(&entry.title)
            .subtitle(subtitle.join("  ·  "))
            .use_markup(false)
            .activatable(true)
            .cursor(&crate::ui::pointer())
            .build();

        let check = gtk::CheckButton::new();

        check.set_cursor(Some(&crate::ui::pointer()));
        check.set_valign(gtk::Align::Center);
        check.connect_toggled(|_| {
            if !ui::get().syncing.get() {
                update_cache_selection();
            }
        });
        row.add_prefix(&check);

        let queue = gtk::Button::builder()
            .cursor(&crate::ui::pointer())
            .icon_name("list-add-symbolic")
            .tooltip_text("Add to queue")
            .valign(gtk::Align::Center)
            .css_classes(["flat", "circular"])
            .build();
        queue.connect_clicked({
            let entry = entry.clone();
            move |_| queue_add(entry.clone())
        });
        // Only the usual size can be queued or saved, those go by the id of the video.
        queue.set_visible(!variant);
        track_queue_button(&queue, true, {
            let id = entry.id.clone();
            move || Some(id.clone())
        });
        let play = gtk::Button::builder()
            .cursor(&crate::ui::pointer())
            .icon_name("media-playback-start-symbolic")
            .tooltip_text("Play")
            .valign(gtk::Align::Center)
            .css_classes(["flat", "circular"])
            .visible(!variant)
            .build();
        play.connect_clicked({
            let entry = entry.clone();
            move |_| play_now(entry.clone())
        });
        row.add_suffix(&play);
        row.add_suffix(&queue);

        let save = gtk::Button::builder()
            .cursor(&crate::ui::pointer())
            .icon_name("document-save-symbolic")
            .tooltip_text("Save to a collection")
            .valign(gtk::Align::Center)
            .css_classes(["flat", "circular"])
            .build();
        save.connect_clicked({
            let entry = entry.clone();
            move |_| match library::default_target() {
                Some(collection) => save_video(entry.clone(), collection),
                None => toast("There is no collection to save to"),
            }
        });
        save.set_visible(!variant);
        row.add_suffix(&save);

        let delete = gtk::Button::builder()
            .cursor(&crate::ui::pointer())
            .icon_name("user-trash-symbolic")
            .tooltip_text("Delete from the cache")
            .valign(gtk::Align::Center)
            .css_classes(["flat", "circular"])
            .build();
        delete.connect_clicked({
            let (entry, stem) = (entry.clone(), stem.clone());
            move |_| confirm_delete(vec![(entry.clone(), stem.clone())])
        });
        row.add_suffix(&delete);

        ui.cache_list.append(&row);
        rows.push(CacheRow { entry, stem, check });
    }

    let count = rows.len();
    *ui.cache_rows.borrow_mut() = rows;
    ui.cache_summary
        .set_text(&format!("{count} videos · {}", format::bytes(total)));
    update_cache_selection();
}

fn selected_cache_rows() -> Vec<(Entry, String)> {
    ui::get()
        .cache_rows
        .borrow()
        .iter()
        .filter(|row| row.check.is_active())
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

fn update_cache_selection() {
    let ui = ui::get();
    let (selected, total) = {
        let rows = ui.cache_rows.borrow();
        (
            rows.iter().filter(|row| row.check.is_active()).count(),
            rows.len(),
        )
    };

    ui.syncing.set(true);
    ui.cache_select_all
        .set_active(total > 0 && selected == total);
    ui.cache_select_all
        .set_inconsistent(selected > 0 && selected < total);
    ui.syncing.set(false);

    ui.cache_queue.set_sensitive(selected > 0);
    ui.cache_save.set_sensitive(selected > 0);
    ui.cache_delete.set_sensitive(selected > 0);
    ui.cache_save.set_label(&if selected > 0 {
        format!("Save {selected}")
    } else {
        "Save".to_string()
    });
    ui.cache_queue.set_label(&if selected > 0 {
        format!("Add {selected} to queue")
    } else {
        "Add to queue".to_string()
    });
    ui.cache_delete.set_label(&if selected > 0 {
        format!("Delete {selected}")
    } else {
        "Delete".to_string()
    });
}

pub fn cache_select_all(selected: bool) {
    let ui = ui::get();
    ui.syncing.set(true);
    for row in ui.cache_rows.borrow().iter() {
        row.check.set_active(selected);
    }
    ui.syncing.set(false);
    update_cache_selection();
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

pub fn cache_open(index: usize) {
    let entry = ui::get()
        .cache_rows
        .borrow()
        .get(index)
        .map(|row| row.entry.clone());
    if let Some(entry) = entry {
        open_video(entry);
    }
}

fn confirm_delete(entries: Vec<(Entry, String)>) {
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

    let dialog = adw::AlertDialog::new(Some(&heading), Some(&body));
    dialog.add_responses(&[("cancel", "Cancel"), ("delete", "Delete")]);
    dialog.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");
    dialog.choose(
        Some(&ui::get().window),
        gio::Cancellable::NONE,
        move |response| {
            if response == "delete" {
                delete_from_cache(&entries);
            }
        },
    );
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
                        let message = glib::markup_escape_text(&format!("Failed to load: {error}"));
                        let link = if error.starts_with(crate::fetch::COOKIES_ERROR) {
                            " <a href=\"cathode:settings\">Open the settings</a>"
                        } else {
                            ""
                        };
                        ui.results_status.set_markup(&format!("{message}{link}"));
                    }
                    None => update_results_status(),
                }
            }
        }
        Response::Info { key, result } => {
            let on_page = current().key() == key;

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

                    let playing = ui.player.id().is_some_and(|id| format!("v:{id}") == key);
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
                    }
                    if unknown && matches!(current(), Page::Cache) {
                        show_cache();
                    }
                }
                Err(error) if on_page => {
                    ui.video_description
                        .set_text(&format!("Failed to load details: {error}"));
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
            glib::timeout_add_seconds_local_once(SUGGESTION_WAIT_SECONDS, || {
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
                    banner.set_title(&match fraction {
                        Some(fraction) => format!(
                            "Downloading {tool} to {}… {:.0}%",
                            path.display(),
                            fraction * 100.0
                        ),
                        None => format!("Setting up {tool} in {}…", path.display()),
                    });
                    banner.set_revealed(true);
                }
                Status::Done { errors } => {
                    if errors.is_empty() {
                        banner.set_revealed(false);
                    } else {
                        banner.set_title(&errors.join(" · "));
                        banner.set_button_label(Some("Dismiss"));
                        banner.connect_button_clicked(|banner| banner.set_revealed(false));
                        banner.set_revealed(true);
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
                *ui.storyboard.borrow_mut() = frames.into_iter().map(texture).collect();
            }
        }
        Response::Thumbnail { id, large, image } => {
            let texture = texture(image);

            let pictures = with(|state| {
                state.thumbnails[large as usize].insert(id.clone(), texture.clone());
                state.waiting_pictures.remove(&id).unwrap_or_default()
            });
            for picture in pictures.iter().filter_map(|picture| picture.upgrade()) {
                // The picture may have been recycled for another video since.
                if picture.widget_name() == id {
                    picture.set_paintable(Some(&texture));
                }
            }

            if let Page::Video(entry) = current() {
                let have_large = with(|state| state.thumbnails[1].contains_key(&id));
                if entry.id == id && (large || !have_large) {
                    ui.video_picture.set_paintable(Some(&texture));
                }
            }
        }
        Response::SocialProfile {
            pubkey,
            picture,
            relay_list,
        } => {
            with(|state| state.social_relay_lists.insert(pubkey.clone(), relay_list));
            social::forget_name(&pubkey);
            if let Some(image) = picture {
                with(|state| state.social_pictures.insert(pubkey.clone(), texture(image)));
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
            let texture = texture(image);
            let avatars = with(|state| {
                state.avatars.insert(id.clone(), texture.clone());
                state.waiting_avatars.remove(&id).unwrap_or_default()
            });
            for avatar in avatars.iter().filter_map(|avatar| avatar.upgrade()) {
                // The avatar may have been given to another channel since.
                if avatar.widget_name() == id {
                    avatar.set_custom_image(Some(&texture));
                }
            }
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
                        sync_size_buttons(&id);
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
