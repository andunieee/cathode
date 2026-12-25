//! What the window shows. It is made once; `nav` decides what is in it and `view` draws it.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use rune::Pixels;

use crate::app::Timer;
use crate::controls;
use crate::dialog::Dialog;
use crate::fetch::{Chapter, Entry};
use crate::filter::Filter;
use crate::library;
use crate::nav;
use crate::player::{CaptionTrack, Player};
use crate::profile::ChannelRef;
use crate::subscriptions::Subscription;
use crate::widget::{Avatar, Choice, Field, Pages, Part, Scroller};

/// Playback speeds on offer, 1.0 being the first selected.
pub const SPEEDS: [f64; 9] = [0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0];
/// The slowest and the fastest playback speeds the keys reach, in steps of `SPEED_STEP`.
pub const MIN_SPEED: f64 = 0.25;
pub const MAX_SPEED: f64 = 10.0;
pub const SPEED_STEP: f64 = 0.25;

/// The key of the window the video is popped out to.
pub const POPOUT: &str = "popout";

pub struct CacheRow {
    pub entry: Entry,
    /// The name of the file, which tells apart the sizes a video was downloaded at.
    pub stem: String,
    pub subtitle: String,
    /// Whether it is another size than the usual one, which can't be queued or saved.
    pub variant: bool,
    pub selected: Cell<bool>,
}

pub struct QueueRow {
    pub entry: Entry,
    pub status: String,
}

pub struct HistoryDay {
    /// The day as in 2026-01-31, and as it is shown.
    pub day: String,
    pub name: String,
    pub rows: Vec<HistoryRow>,
}

pub struct HistoryRow {
    pub entry: Entry,
    pub subtitle: String,
}

/// Something known about a channel or a person.
pub enum Fact {
    Text(String),
    Heading(String),
    Link { name: String, url: String },
}

/// The page of a video.
#[derive(Default)]
pub struct VideoPage {
    pub id: String,
    pub title: String,
    pub link: String,
    pub channels: Vec<ChannelRef>,
    pub meta: String,
    pub description: String,
    pub chapters: Vec<Chapter>,
}

/// A person followed, by their public key in hex.
pub struct Person {
    pub pubkey: String,
    pub npub: String,
    pub name: String,
}

/// A window, as its views last saw it.
#[derive(Default)]
pub struct Window {
    pub size: Cell<(f32, f32)>,
    pub fullscreen: Cell<bool>,
    pub scale: Cell<f32>,
    /// Whether it is drawn without a GPU.
    pub plain: Cell<bool>,
}

pub struct Ui {
    pub window: Window,
    /// The window the video is in while it is popped out of the main one.
    pub popout_window: Window,
    pub popout: Cell<bool>,
    /// Passing messages, with a number to tell them apart.
    pub toasts: RefCell<Vec<(u64, String)>>,
    pub dialog: RefCell<Option<Rc<Dialog>>>,
    /// Whether the code that pairs a phone is shown.
    pub pairing: Cell<bool>,
    /// Shows the progress of the startup check of the external tools. Active when it can be
    /// dismissed.
    pub setup_banner: Part,
    pub back: Part,
    pub forward: Part,
    pub subs_toggle: Part,
    pub queue_toggle: Part,
    pub subscriptions: RefCell<Vec<Subscription>>,
    pub following: RefCell<Vec<Person>>,
    pub search_entry: Field,
    /// Searches what the restricted mode allows, in its place.
    pub allowed_entry: Field,
    pub sort: Choice,
    pub filter: Choice,
    pub stack: Pages,

    // Search and channel pages show their results the same way.
    pub channel_header: Part,
    pub channel_title: Part,
    pub channel_avatar: Avatar,
    /// The link of the channel, playlist or person shown.
    pub channel_link: Part,
    pub channel_entry: Field,
    pub allow_channel: Part,
    /// Active when it undoes the subscription.
    pub subscribe_button: Part,
    /// Mutes the channel whose page is shown, or unmutes it.
    pub mute_channel: Part,
    /// Active when the settings can help with what it says.
    pub results_status: Part,
    /// The channels a search found, above its videos.
    pub channel_results: RefCell<Vec<ChannelRef>>,
    /// What the channel or person shown says about themselves.
    pub page_about: Part,
    /// Whether the link, the description and the rest of what is known about the channel or
    /// person shown are unfolded.
    pub page_details_open: Cell<bool>,
    pub page_facts: RefCell<Vec<Fact>>,
    /// The choice of the language the titles of the channel shown are asked for in: the original
    /// one first, then those of `YOUTUBE_LANGUAGES`.
    pub channel_language: Part,
    pub channel_language_choice: Choice,
    /// Narrows down the videos listed, the ones in `store`.
    pub results_filter: Filter,
    pub store: RefCell<Vec<Entry>>,

    pub video: RefCell<VideoPage>,
    pub allow_video: Part,
    pub related: Part,
    /// Hides the video whose page is shown, or unhides it.
    pub hide_video: Part,

    pub cache_summary: Part,
    pub cache_rows: RefCell<Vec<CacheRow>>,

    /// The latest videos of the subscriptions, on the home page.
    pub feed_store: RefCell<Vec<Entry>>,
    pub feed_status: Part,
    pub feed_refresh: Part,
    /// The tabs of the home page: "latest", "suggestions" and "recommendations".
    pub feed_tabs: Pages,
    /// The videos suggested next to the ones in the history, on the home page.
    pub suggestions_store: RefCell<Vec<Entry>>,
    /// The videos the people followed recommend, on the home page.
    pub recommendations_store: RefCell<Vec<Entry>>,
    /// What the recommendations shown are narrowed down by, its own menu their categories: all
    /// of them first, then the ones the videos have.
    pub recommendation_filter: Filter,

    pub history: RefCell<Vec<HistoryDay>>,
    pub history_empty: Part,

    pub controls: controls::Widgets,
    pub library: library::Widgets,
    pub settings_page: Pages,
    /// Whether yt-dlp is trying the cookies of a browser, and why it could not use them.
    pub cookies_checking: RefCell<Option<String>>,
    pub cookies_error: Part,

    /// The queue sidebar's share of the window when docked, and when floating over the page.
    pub queue_fractions: Cell<[f32; 2]>,
    pub queue: RefCell<Vec<QueueRow>>,
    /// Whether clearing the queue waits for a second click.
    pub clearing_queue: Cell<bool>,

    /// The player, which lives in the queue sidebar.
    pub player_frame: Part,
    /// Whether the video fills the window, without the window taking the whole screen.
    pub theater: Cell<bool>,
    /// Whether the video takes the whole screen, apart from the window being fullscreen.
    pub fullscreen: Cell<bool>,
    /// Whether the window was fullscreen already before the video, which keeps it so after.
    pub was_fullscreen: Cell<bool>,
    pub player: Rc<Player>,
    pub player_status: Part,
    /// A quick message at the top of the video, like the volume after changing it.
    pub player_message: Part,
    pub player_message_timer: Cell<Option<Timer>>,
    /// Whether the bar under the video is shown. It goes when the mouse hasn't moved over it for
    /// a while.
    pub player_controls: Cell<bool>,
    /// Whether the pointer is on the bar, or on the way out of theater mode, which keeps them.
    pub player_controls_hover: Cell<bool>,
    pub player_controls_timer: Cell<Option<Timer>>,
    /// The list of keyboard shortcuts, shown in the middle of the window with `?`.
    pub shortcuts: Cell<bool>,
    pub paused: Cell<bool>,
    /// How far the video is, from 0 to 1, and whether the user is dragging that.
    pub seek: Cell<f64>,
    pub seeking: Cell<bool>,
    /// Where the pointer is over the seek bar, from 0 to 1.
    pub seek_hover: Cell<Option<f64>>,
    pub duration: Cell<f64>,
    /// The `(start, end)` of the sponsor segments in seconds.
    pub sponsor_spans: RefCell<Vec<(f64, f64)>>,
    /// Frames evenly spread over the video in the player, shown when hovering the seek bar.
    pub storyboard: RefCell<Vec<Pixels>>,
    pub time_label: Part,
    pub chapters: RefCell<Vec<Chapter>>,
    /// The caption tracks of the video, and the one selected.
    pub caption_tracks: RefCell<(Vec<CaptionTrack>, Option<i64>)>,
    pub size_status: Part,
    pub speed: Cell<f64>,
    pub volume: Cell<f64>,
    pub muted: Cell<bool>,

    pub scrolls: [Rc<Scroller>; 9],
}

thread_local! {
    static UI: RefCell<Option<Rc<Ui>>> = const { RefCell::new(None) };
}

/// The speeds a speed menu offers while this one is playing: `SPEEDS`, with this one in its
/// place when it is not among them.
pub fn speed_options(speed: f64) -> Vec<f64> {
    let mut options = SPEEDS.to_vec();
    if !options.contains(&speed) {
        let index = options.partition_point(|&option| option < speed);
        options.insert(index, speed);
    }
    options
}

/// The playback speed selected in the speed menu.
pub fn current_speed() -> f64 {
    get().speed.get()
}

/// Plays at this speed and selects it in the speed menu.
pub fn select_speed(speed: f64) {
    get().speed.set(speed);
    nav::set_speed(speed);
}

pub fn select_volume(volume: f64) {
    get().volume.set(volume);
    nav::set_volume(volume);
}

pub fn get() -> Rc<Ui> {
    UI.with(|ui| ui.borrow().clone().expect("The UI is not built yet"))
}

impl Ui {
    pub fn scroller(&self, key: &str) -> Rc<Scroller> {
        self.scrolls
            .iter()
            .find(|scroller| scroller.key == key)
            .unwrap_or(&self.scrolls[0])
            .clone()
    }

    /// Whether only the video is in the main window.
    pub fn immersive(&self) -> bool {
        !self.popout.get() && (self.theater.get() || self.fullscreen.get())
    }

    /// Whether the video fills the window it is in.
    pub fn filling(&self) -> bool {
        self.popout.get() || self.theater.get() || self.fullscreen.get()
    }
}

pub fn build() -> Rc<Ui> {
    let mut languages = vec!["Original".to_string()];
    languages.extend(crate::settings::YOUTUBE_LANGUAGES.iter().map(|code| {
        let name = crate::format::language_name(code);
        if name == *code {
            name
        } else {
            format!("{name} ({code})")
        }
    }));

    let ui = Rc::new(Ui {
        window: Window::default(),
        popout_window: Window::default(),
        popout: Cell::new(false),
        toasts: RefCell::default(),
        dialog: RefCell::default(),
        pairing: Cell::new(false),
        setup_banner: Part::hidden(),
        back: Part::default(),
        forward: Part::default(),
        subs_toggle: Part::default(),
        queue_toggle: Part::default(),
        subscriptions: RefCell::default(),
        following: RefCell::default(),
        search_entry: Field::new("search"),
        allowed_entry: Field::new("allowed"),
        sort: Choice::new("sort", ["Relevance", "Newest", "Most viewed"]),
        filter: Choice::new(
            "filter",
            [
                "No filter",
                "Last hour",
                "Today",
                "This week",
                "This month",
                "This year",
                "Under 4 minutes",
                "4 to 20 minutes",
                "Over 20 minutes",
            ],
        ),
        stack: Pages::new("home"),
        channel_header: Part::hidden(),
        channel_title: Part::default(),
        channel_avatar: Avatar::default(),
        channel_link: Part::hidden(),
        channel_entry: Field::new("channel-search"),
        allow_channel: Part::hidden(),
        subscribe_button: Part::hidden(),
        mute_channel: Part::hidden(),
        results_status: Part::default(),
        channel_results: RefCell::default(),
        page_about: Part::hidden(),
        page_details_open: Cell::new(false),
        page_facts: RefCell::default(),
        channel_language: Part::hidden(),
        channel_language_choice: Choice::new("channel-language", languages),
        results_filter: Filter::new(
            [
                "results-words",
                "results-age",
                "results-length",
                "results-sort",
            ],
            None,
            nav::results_filter_changed,
        ),
        store: RefCell::default(),
        video: RefCell::default(),
        allow_video: Part::hidden(),
        related: Part::default(),
        hide_video: Part::hidden(),
        cache_summary: Part::default(),
        cache_rows: RefCell::default(),
        feed_store: RefCell::default(),
        feed_status: Part::default(),
        feed_refresh: Part::default(),
        feed_tabs: Pages::new("latest"),
        suggestions_store: RefCell::default(),
        recommendations_store: RefCell::default(),
        recommendation_filter: Filter::new(
            [
                "recommended-words",
                "recommended-age",
                "recommended-length",
                "recommended-sort",
            ],
            Some(Choice::new("recommended-category", ["All categories"])),
            nav::recommendation_filter_changed,
        ),
        history: RefCell::default(),
        history_empty: Part::hidden(),
        controls: controls::Widgets::new(),
        library: library::Widgets::default(),
        settings_page: Pages::new("general"),
        cookies_checking: RefCell::default(),
        cookies_error: Part::default(),
        queue_fractions: Cell::new([0.25; 2]),
        queue: RefCell::default(),
        clearing_queue: Cell::new(false),
        player_frame: Part::hidden(),
        theater: Cell::new(false),
        fullscreen: Cell::new(false),
        was_fullscreen: Cell::new(false),
        player: Player::new(),
        player_status: Part::hidden(),
        player_message: Part::hidden(),
        player_message_timer: Cell::new(None),
        player_controls: Cell::new(true),
        player_controls_hover: Cell::new(false),
        player_controls_timer: Cell::new(None),
        shortcuts: Cell::new(false),
        paused: Cell::new(true),
        seek: Cell::new(0.0),
        seeking: Cell::new(false),
        seek_hover: Cell::new(None),
        duration: Cell::new(0.0),
        sponsor_spans: RefCell::default(),
        storyboard: RefCell::default(),
        time_label: Part::labelled("0:00 / 0:00"),
        chapters: RefCell::default(),
        caption_tracks: RefCell::default(),
        size_status: Part::hidden(),
        speed: Cell::new(1.0),
        volume: Cell::new(1.0),
        muted: Cell::new(false),
        scrolls: [
            "scroll-home",
            "scroll-latest",
            "scroll-suggestions",
            "scroll-recommendations",
            "scroll-results",
            "scroll-video",
            "scroll-cache",
            "scroll-history",
            "scroll-collection",
        ]
        .map(|key| Rc::new(Scroller::new(key))),
    });
    UI.with(|slot| *slot.borrow_mut() = Some(ui.clone()));

    crate::app::every(std::time::Duration::from_millis(250), || {
        let playing = get().player.id().is_some();
        nav::tick();
        playing
    });
    ui
}
