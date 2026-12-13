//! The widgets. They are built once; `nav` decides what they show.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gdk, gio, glib, pango};

use crate::controls;
use crate::fetch::{Entry, SearchFilter, SearchSort};
use crate::history;
use crate::library;
use crate::nav;
use crate::player::Player;
use crate::preferences;
use crate::profile;
use crate::social;
use crate::state::CaptionMode;

/// Playback speeds on offer, 1.0 being the first selected.
pub const SPEEDS: [f64; 9] = [0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0];
/// The slowest and the fastest playback speeds the keys reach, in steps of `SPEED_STEP`.
pub const MIN_SPEED: f64 = 0.25;
pub const MAX_SPEED: f64 = 10.0;
pub const SPEED_STEP: f64 = 0.25;

/// Duration of the video, and the `(start, end)` of its sponsor segments in seconds.
pub type SponsorSpans = Rc<RefCell<(f64, Vec<(f64, f64)>)>>;

pub struct CacheRow {
    pub entry: Entry,
    /// The name of the file, which tells apart the sizes a video was downloaded at.
    pub stem: String,
    pub check: gtk::CheckButton,
}

pub struct Ui {
    pub window: adw::ApplicationWindow,
    pub toasts: adw::ToastOverlay,
    /// Shows the progress of the startup check of the external tools.
    pub setup_banner: adw::Banner,
    pub back: gtk::Button,
    pub forward: gtk::Button,
    pub downloads: gtk::Button,
    /// Opens the sidebar listing the subscriptions.
    pub subs_toggle: gtk::ToggleButton,
    pub queue_toggle: gtk::ToggleButton,
    pub subscriptions_list: gtk::ListBox,
    /// The section of the sidebar with the people followed, shown with the social recommendations
    /// only.
    pub following: gtk::Box,
    pub following_list: gtk::ListBox,
    /// Turns the restricted mode on or off.
    pub controls_button: gtk::Button,
    pub settings_button: gtk::Button,
    pub title_stack: gtk::Stack,
    pub search_entry: gtk::SearchEntry,
    /// Searches what the restricted mode allows, in its place.
    pub allowed_entry: gtk::SearchEntry,
    pub sort: gtk::DropDown,
    pub filter: gtk::DropDown,
    pub stack: gtk::Stack,

    // Search and channel pages show their results the same way.
    pub channel_header: gtk::Box,
    pub channel_title: gtk::Label,
    pub channel_avatar: adw::Avatar,
    /// The link of the channel, playlist or person shown, and its row, in `page_details`.
    pub channel_link: LinkRow,
    pub channel_entry: gtk::SearchEntry,
    pub allow_channel: gtk::Button,
    pub subscribe_button: gtk::Button,
    /// Mutes the channel whose page is shown, or unmutes it.
    pub mute_channel: gtk::Button,
    pub results_status: gtk::Label,
    /// The channels a search found, above its videos.
    pub channel_results: gtk::Box,
    pub channel_results_row: gtk::ScrolledWindow,
    /// What the channel or person shown says about themselves, in `page_details`.
    pub page_about: gtk::Label,
    /// The link, the description and the rest of what is known about the channel or person
    /// shown, folded away, and the arrow by the title that unfolds them.
    pub page_details: gtk::Revealer,
    pub page_details_toggle: gtk::ToggleButton,
    pub page_facts: gtk::Box,
    /// The language of the channel shown, in `page_details`, and the choice of the one its
    /// titles are asked for in: the original one first, then those of `YOUTUBE_LANGUAGES`.
    pub channel_language: gtk::Box,
    pub channel_language_choice: gtk::DropDown,
    pub channel_language_model: gtk::StringList,
    /// Narrows down the videos listed, the ones in `store`.
    pub results_filter: Rc<crate::filter::Filter>,
    pub store: gio::ListStore,

    pub video_picture: gtk::Picture,
    pub video_title: gtk::Label,
    pub video_channel: ChannelLinks,
    pub video_meta: gtk::Label,
    pub video_link: LinkRow,
    pub video_description: gtk::Label,
    pub video_chapters: gtk::ListBox,
    /// The chapters of the video playing, in the player controls.
    pub chapters_button: gtk::MenuButton,
    pub chapters_list: gtk::ListBox,
    /// The caption choices of the player's settings, in the order of `CaptionMode`: none,
    /// original and the default language.
    pub caption_modes: Vec<gtk::CheckButton>,
    pub captions_button: gtk::MenuButton,
    pub captions_list: gtk::ListBox,
    /// The caption tracks the list shows, and the one selected.
    pub caption_tracks: RefCell<(Vec<crate::player::CaptionTrack>, Option<i64>)>,
    pub allow_video: gtk::Button,
    pub related: gtk::Button,
    /// Hides the video whose page is shown, or unhides it.
    pub hide_video: gtk::Button,

    pub cache_list: gtk::ListBox,
    pub cache_select_all: gtk::CheckButton,
    pub cache_summary: gtk::Label,
    pub cache_queue: gtk::Button,
    pub cache_save: gtk::Button,
    pub cache_delete: gtk::Button,
    pub cache_rows: RefCell<Vec<CacheRow>>,

    /// The latest videos of the subscriptions, on the home page.
    pub feed_store: gio::ListStore,
    pub feed_status: gtk::Label,
    pub feed_refresh: gtk::Button,
    /// The tabs of the home page: "latest", "suggestions" and "recommendations".
    pub feed_tabs: gtk::Stack,
    pub feed_switcher: gtk::StackSwitcher,
    /// The videos suggested next to the ones in the history, on the home page.
    pub suggestions_store: gio::ListStore,
    /// The videos the people followed recommend, on the home page.
    pub recommendations_store: gio::ListStore,
    pub recommendations_scroll: gtk::ScrolledWindow,
    /// What the recommendations shown are narrowed down by, its first menu their categories:
    /// all of them first, then the ones the videos have.
    pub recommendation_filter: Rc<crate::filter::Filter>,
    pub recommendation_category: gtk::DropDown,

    pub history_scroll: gtk::ScrolledWindow,
    /// The history page is one list per day, the one most recently added to is kept here.
    pub history_box: gtk::Box,
    pub history_current: RefCell<Option<gtk::ListBox>>,
    pub history_empty: gtk::Label,

    pub controls: controls::Widgets,
    pub library: library::Widgets,

    /// The queue sidebar, which takes the whole window in theater mode and fullscreen.
    pub queue_split: adw::OverlaySplitView,
    pub queue_header: adw::HeaderBar,
    /// The left edge of the queue sidebar, dragged to resize it.
    pub queue_handle: gtk::Box,
    /// The queue sidebar's share of the window when docked, and when floating over the page.
    pub queue_fractions: Rc<Cell<[f64; 2]>>,
    /// The queue sidebar's content, which the player leaves while it is popped out.
    pub queue_content: gtk::Box,
    pub queue_scroll: gtk::ScrolledWindow,
    /// Keeps the player in proportion, in the queue sidebar.
    pub player_frame: gtk::Box,
    /// The video with its controls, which sets the height of the frame when docked.
    pub player_overlay: gtk::Overlay,
    /// The window the video is in while it is popped out of the main one.
    pub popout: RefCell<Option<gtk::Window>>,
    /// Moves the video into its own window and back.
    pub popout_button: gtk::Button,
    /// Leaves theater mode, floating over the video while it fills the window.
    pub exit_theater: gtk::Button,
    /// Keeps that button shown while the pointer rests on it.
    pub exit_theater_hover: gtk::EventControllerMotion,
    /// Whether the video fills the window, without the window taking the whole screen.
    pub theater: Cell<bool>,
    /// Whether the video takes the whole screen, apart from the window being fullscreen.
    pub fullscreen: Cell<bool>,
    /// Whether the window was fullscreen already before the video, which keeps it so after.
    pub was_fullscreen: Cell<bool>,
    pub player: Rc<Player>,
    pub player_status: gtk::Label,
    /// A quick message at the top of the video, like the volume after changing it.
    pub player_message: gtk::Label,
    pub player_message_timer: RefCell<Option<glib::SourceId>>,
    /// The bar under the video, faded out when the mouse hasn't moved over it for a while.
    pub player_controls: gtk::Box,
    /// Tells whether the pointer is on the bar, which keeps it shown.
    pub player_controls_hover: gtk::EventControllerMotion,
    pub player_controls_timer: RefCell<Option<glib::SourceId>>,
    pub player_settings: gtk::MenuButton,
    /// Fills the window with the video.
    pub theater_button: gtk::Button,
    /// Takes the whole screen.
    pub fullscreen_button: gtk::Button,
    /// The list of keyboard shortcuts, shown in the middle of the window with `?`.
    pub shortcuts: adw::Clamp,
    pub shortcuts_scroll: gtk::ScrolledWindow,
    pub play_button: gtk::Button,
    pub seek: gtk::Scale,
    /// Paints the sponsor segments over the seek bar.
    pub seek_marks: gtk::DrawingArea,
    /// Duration of the video, and the `(start, end)` of its sponsor segments in seconds.
    pub sponsor_spans: SponsorSpans,
    /// Frames evenly spread over the video in the player, shown when hovering the seek bar.
    pub storyboard: RefCell<Vec<gdk::Texture>>,
    pub time_label: gtk::Label,
    /// The sizes the video in the player can be downloaded at, in the order of `QUALITIES`.
    pub size_buttons: Vec<gtk::CheckButton>,
    pub size_status: gtk::Label,
    pub seek_row: gtk::Box,
    pub speed: gtk::DropDown,
    /// The speeds in the speed menu: `SPEEDS`, and the one playing when it is not among them.
    pub speeds: RefCell<Vec<f64>>,
    pub volume: gtk::MenuButton,
    pub volume_scale: gtk::Scale,
    /// Skip buttons, which show when the progress bar is hidden, and whether each one is only
    /// for when the video fills the window.
    pub skip_buttons: Vec<(gtk::Button, bool)>,

    pub queue_list: gtk::ListBox,
    pub clear_queue: gtk::Button,

    /// Set while the widgets are being updated by code, so their signals can be ignored.
    pub syncing: Cell<bool>,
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

fn speed_model(options: &[f64]) -> gtk::StringList {
    let labels: Vec<String> = options.iter().map(|speed| format!("{speed}×")).collect();
    gtk::StringList::new(&labels.iter().map(String::as_str).collect::<Vec<_>>())
}

/// The playback speed selected in the speed menu.
pub fn current_speed() -> f64 {
    let ui = get();
    let speeds = ui.speeds.borrow();
    speeds
        .get(ui.speed.selected() as usize)
        .copied()
        .unwrap_or(1.0)
}

/// Plays at this speed and selects it in the speed menu, which gets an entry for it when it is
/// not one of `SPEEDS`.
pub fn select_speed(speed: f64) {
    let ui = get();
    let options = speed_options(speed);
    ui.syncing.set(true);
    if *ui.speeds.borrow() != options {
        ui.speed.set_model(Some(&speed_model(&options)));
    }
    let index = options.iter().position(|&option| option == speed).unwrap();
    ui.speed.set_selected(index as u32);
    *ui.speeds.borrow_mut() = options;
    ui.syncing.set(false);
    nav::set_speed(speed);
}

/// Handles the keys of the player, which follow the ones of mpv. Returns whether it was one.
fn player_key(key: gdk::Key, shift: bool) -> bool {
    let ui = get();
    if !ui.player_frame.is_visible() {
        return false;
    }

    let focus = GtkWindowExt::focus(&ui.window);
    let inside = |check: &dyn Fn(&gtk::Widget) -> bool| {
        std::iter::successors(focus.clone(), |widget| widget.parent()).any(|widget| check(&widget))
    };
    // Typing, and the menus that use the arrows themselves. Lists and the seek bar don't count:
    // the keys of the player, like in mpv, win while a video is loaded.
    if focus
        .as_ref()
        .is_some_and(|widget| widget.is::<gtk::Editable>())
    {
        return false;
    }
    // While the video downloads there is nothing to control yet, but it can fill the window.
    if ui.player.id().is_none() {
        match key {
            gdk::Key::f | gdk::Key::F if shift => nav::toggle_theater(),
            gdk::Key::f | gdk::Key::F => nav::toggle_fullscreen(),
            _ => return false,
        }
        return true;
    }
    let arrows_taken =
        inside(&|widget| widget.is::<gtk::DropDown>() || widget.is::<gtk::Popover>());

    // The spacebar pauses wherever the focus is, the focused widget can be pressed with enter.
    match key {
        gdk::Key::space | gdk::Key::p | gdk::Key::P => nav::toggle_pause(),
        gdk::Key::question => nav::toggle_shortcuts(),
        gdk::Key::f | gdk::Key::F if shift => nav::toggle_theater(),
        gdk::Key::f | gdk::Key::F => nav::toggle_fullscreen(),
        gdk::Key::m | gdk::Key::M => nav::toggle_mute(),
        gdk::Key::c | gdk::Key::C => nav::toggle_captions(),
        gdk::Key::_0 | gdk::Key::asterisk | gdk::Key::KP_Multiply => nav::change_volume(0.02),
        gdk::Key::_9 | gdk::Key::slash | gdk::Key::KP_Divide => nav::change_volume(-0.02),
        gdk::Key::bracketright => nav::step_speed(1),
        gdk::Key::bracketleft => nav::step_speed(-1),
        gdk::Key::BackSpace => nav::reset_speed(),
        gdk::Key::greater => nav::queue_step(1),
        gdk::Key::period => nav::step_frame(true),
        gdk::Key::less => nav::queue_step(-1),
        gdk::Key::comma => nav::step_frame(false),
        gdk::Key::Page_Up => nav::step_chapter(1),
        gdk::Key::Page_Down => nav::step_chapter(-1),
        gdk::Key::Left | gdk::Key::Right | gdk::Key::Up | gdk::Key::Down if arrows_taken => {
            return false;
        }
        gdk::Key::Left => nav::skip(if shift { -1.0 } else { -5.0 }),
        gdk::Key::Right => nav::skip(if shift { 1.0 } else { 5.0 }),
        gdk::Key::Down => nav::skip(-60.0),
        gdk::Key::Up => nav::skip(60.0),
        _ => return false,
    }
    true
}

/// A link to show, with a button to copy it.
pub struct LinkRow {
    pub row: gtk::Box,
    label: gtk::Label,
}

impl LinkRow {
    fn new() -> Self {
        let label = gtk::Label::builder()
            .xalign(0.0)
            .selectable(true)
            .focusable(false)
            .ellipsize(pango::EllipsizeMode::End)
            .css_classes(["dim-label"])
            .build();
        let copy = gtk::Button::builder()
            .cursor(&crate::ui::pointer())
            .icon_name("edit-copy-symbolic")
            .tooltip_text("Copy the link")
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        copy.connect_clicked({
            let label = label.clone();
            move |button| {
                button.clipboard().set_text(&label.text());
                nav::toast("Link copied");
            }
        });

        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        row.set_visible(false);
        row.append(&label);
        row.append(&copy);
        Self { row, label }
    }

    /// Shows the link, or hides the row when there is none.
    pub fn set(&self, link: Option<&str>) {
        self.label.set_text(link.unwrap_or_default());
        self.row.set_visible(link.is_some());
    }
}

/// The channels a video is credited to, each linking to its own page.
pub struct ChannelLinks {
    pub label: gtk::Label,
    channels: Rc<RefCell<Vec<crate::profile::ChannelRef>>>,
    video_id: Rc<RefCell<String>>,
}

impl ChannelLinks {
    fn new() -> Self {
        let label = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(pango::EllipsizeMode::End)
            .build();
        let channels: Rc<RefCell<Vec<crate::profile::ChannelRef>>> = Rc::default();
        let video_id: Rc<RefCell<String>> = Rc::default();
        label.connect_activate_link({
            let channels = channels.clone();
            let video_id = video_id.clone();
            move |_, uri| {
                if let Some(index) = uri
                    .strip_prefix("channel:")
                    .and_then(|index| index.parse::<usize>().ok())
                    && let Some(channel) = channels.borrow().get(index)
                {
                    nav::open_credited_channel(&video_id.borrow(), channel);
                }
                glib::Propagation::Stop
            }
        });
        Self {
            label,
            channels,
            video_id,
        }
    }

    /// Shows the channels of the video. In the restricted mode, the ones that are not allowed are
    /// shown as plain text, as they can't be opened.
    pub fn set(&self, entry: &Entry) {
        *self.video_id.borrow_mut() = entry.id.clone();
        let channels = entry.credited_channels();
        let links: Vec<String> = channels
            .iter()
            .enumerate()
            .map(|(index, channel)| {
                let name = glib::markup_escape_text(&channel.name);
                if !profile::restricted() || profile::allows_channel(&channel.id) {
                    format!("<a href=\"channel:{index}\">{name}</a>")
                } else {
                    name.to_string()
                }
            })
            .collect();
        self.label.set_markup(&links.join(" and "));
        self.label.set_visible(!links.is_empty());
        *self.channels.borrow_mut() = channels;
    }
}

pub fn get() -> Rc<Ui> {
    UI.with(|ui| ui.borrow().clone().expect("The UI is not built yet"))
}

/// What the widgets of one row of a result list need to be bound to an entry.
struct Card {
    root: gtk::Box,
    picture: gtk::Picture,
    title: gtk::Label,
    channel: ChannelLinks,
    details: gtk::Label,
    /// Who recommends a recommendation, links to their pages, and its categories and hashtags,
    /// links that narrow the recommendations down to it.
    labels: Option<(gtk::Label, gtk::Label)>,
    entry: Rc<RefCell<Option<Entry>>>,
}

impl Card {
    /// With `dismissable`, the card has a button to take the video out of the suggestions. With
    /// `labelled`, it shows the categories and hashtags of the recommendation.
    fn new(dismissable: bool, labelled: bool) -> Self {
        let entry: Rc<RefCell<Option<Entry>>> = Rc::default();

        let picture = gtk::Picture::builder()
            .width_request(112)
            .height_request(63)
            .content_fit(gtk::ContentFit::Cover)
            .valign(gtk::Align::Center)
            .overflow(gtk::Overflow::Hidden)
            .css_classes(["card"])
            .build();

        let title = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(pango::EllipsizeMode::End)
            .css_classes(["heading"])
            .build();

        let channel = ChannelLinks::new();

        let details = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(pango::EllipsizeMode::End)
            .css_classes(["dim-label"])
            .hexpand(true)
            .build();

        let line = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        line.append(&channel.label);
        line.append(&details);

        let labels = labelled.then(|| {
            // Who recommends the video, set apart from its labels.
            let recommenders = gtk::Label::builder()
                .xalign(0.0)
                .css_classes(["recommenders"])
                .build();
            recommenders.connect_activate_link(|_, uri| {
                if let Some(pubkey) = uri.strip_prefix("person:") {
                    nav::open_person(pubkey);
                }
                glib::Propagation::Stop
            });
            let labels = gtk::Label::builder()
                .xalign(0.0)
                .ellipsize(pango::EllipsizeMode::End)
                .css_classes(["recommendation-labels"])
                .build();
            labels.connect_activate_link(|_, uri| {
                if let Some(category) = uri.strip_prefix("category:") {
                    nav::pick_recommendation_label(category, false);
                } else if let Some(hashtag) = uri.strip_prefix("hashtag:") {
                    nav::pick_recommendation_label(hashtag, true);
                }
                glib::Propagation::Stop
            });
            (recommenders, labels)
        });

        let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
        text.set_hexpand(true);
        text.set_valign(gtk::Align::Center);
        text.append(&title);
        text.append(&line);
        if let Some((recommenders, labels)) = &labels {
            let line = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            line.append(recommenders);
            line.append(labels);
            text.append(&line);
        }

        let queue = gtk::Button::builder()
            .cursor(&crate::ui::pointer())
            .icon_name("list-add-symbolic")
            .tooltip_text("Add to queue")
            .valign(gtk::Align::Center)
            .css_classes(["flat", "circular"])
            .build();
        queue.connect_clicked({
            let entry = entry.clone();
            move |_| {
                if let Some(entry) = entry.borrow().clone() {
                    nav::queue_add(entry);
                }
            }
        });

        nav::track_queue_button(&queue, true, {
            let entry = entry.clone();
            move || entry.borrow().as_ref().map(|entry| entry.id.clone())
        });

        let play = gtk::Button::builder()
            .cursor(&crate::ui::pointer())
            .icon_name("media-playback-start-symbolic")
            .tooltip_text("Play")
            .valign(gtk::Align::Center)
            .css_classes(["flat", "circular"])
            .build();
        play.connect_clicked({
            let entry = entry.clone();
            move |_| {
                if let Some(entry) = entry.borrow().clone() {
                    nav::play_now(entry);
                }
            }
        });

        let dismiss = gtk::Button::builder()
            .cursor(&crate::ui::pointer())
            .icon_name("window-close-symbolic")
            .tooltip_text("Dismiss")
            .valign(gtk::Align::Center)
            .css_classes(["flat", "circular"])
            .visible(dismissable)
            .build();
        dismiss.connect_clicked({
            let entry = entry.clone();
            move |_| {
                if let Some(entry) = entry.borrow().as_ref() {
                    nav::dismiss_suggestion(&entry.id);
                }
            }
        });

        let root = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        root.set_margin_top(6);
        root.set_margin_bottom(6);
        root.set_margin_start(12);
        root.set_margin_end(12);
        root.append(&picture);
        root.append(&text);
        root.append(&play);
        root.append(&queue);
        root.append(&dismiss);

        let menu = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let popover = gtk::Popover::builder()
            .child(&menu)
            .has_arrow(false)
            .halign(gtk::Align::Start)
            .build();
        popover.set_parent(&root);
        root.connect_destroy({
            let popover = popover.clone();
            move |_| popover.unparent()
        });
        let click = gtk::GestureClick::builder().button(3).build();
        click.connect_pressed({
            let entry = entry.clone();
            let popover = popover.clone();
            move |gesture, _, x, y| {
                let Some(current) = entry.borrow().clone() else {
                    return;
                };
                gesture.set_state(gtk::EventSequenceState::Claimed);
                fill_menu(&menu, &popover, &current);
                popover.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
                popover.popup();
            }
        });
        root.add_controller(click);

        CARDS.with_borrow_mut(|cards| {
            cards.push(LiveCard {
                title: title.downgrade(),
                details: details.downgrade(),
                picture: picture.downgrade(),
                entry: Rc::downgrade(&entry),
            })
        });

        Self {
            root,
            picture,
            title,
            channel,
            details,
            labels,
            entry,
        }
    }

    fn bind(&self, entry: &Entry) {
        if let Some((recommenders, labels)) = &self.labels {
            let (hashtags, categories, by) = social::labels_of(&entry.id).unwrap_or_default();
            let link = |kind: &str, value: &str, text: &str, title: &str| {
                let escape = |text: &str| glib::markup_escape_text(text).to_string();
                format!(
                    "<a href=\"{kind}:{}\" title=\"{title}\">{}</a>",
                    escape(value),
                    escape(text)
                )
            };
            // A few names, then how many more.
            const NAMED: usize = 3;
            let mut people: Vec<String> = by
                .iter()
                .take(NAMED)
                .map(|pubkey| {
                    link(
                        "person",
                        &pubkey.to_hex(),
                        &social::name_of(*pubkey),
                        "See what they recommend",
                    )
                })
                .collect();
            if by.len() > NAMED {
                people.push(format!("+{}", by.len() - NAMED));
            }
            recommenders.set_markup(&people.join(", "));
            recommenders.set_visible(!people.is_empty());
            let links: Vec<String> = categories
                .iter()
                .map(|category| link("category", category, category, "Show only this category"))
                .chain(hashtags.iter().map(|hashtag| {
                    link(
                        "hashtag",
                        hashtag,
                        &format!("#{hashtag}"),
                        "Filter by this hashtag too",
                    )
                }))
                .collect();
            labels.set_markup(&links.join("  "));
            labels.set_visible(!links.is_empty());
        }
        self.title.set_text(&entry.title);
        self.title.set_tooltip_text(Some(&entry.title));
        self.channel.set(entry);
        show_watched(&self.title, &self.details, &self.picture, entry);
        *self.entry.borrow_mut() = Some(entry.clone());
        nav::sync_queue_buttons();

        // The pictures are recycled, the name tells which video a late thumbnail is for.
        self.picture.set_widget_name(&entry.id);
        self.picture
            .set_paintable(nav::thumbnail(&entry.id, false, Some(&self.picture)).as_ref());
    }
}

struct LiveCard {
    title: glib::WeakRef<gtk::Label>,
    details: glib::WeakRef<gtk::Label>,
    picture: glib::WeakRef<gtk::Picture>,
    entry: std::rc::Weak<RefCell<Option<Entry>>>,
}

thread_local! {
    /// The cards of the video lists, to update them when the history changes.
    static CARDS: RefCell<Vec<LiveCard>> = const { RefCell::new(Vec::new()) };
}

/// Shows again whether each video in the lists was watched.
pub fn refresh_watched() {
    nav::refresh_queue();
    CARDS.with_borrow_mut(|cards| {
        cards.retain(|card| {
            let (Some(title), Some(details), Some(picture), Some(entry)) = (
                card.title.upgrade(),
                card.details.upgrade(),
                card.picture.upgrade(),
                card.entry.upgrade(),
            ) else {
                return false;
            };
            if let Some(entry) = entry.borrow().as_ref() {
                show_watched(&title, &details, &picture, entry);
            }
            true
        });
    });
}

/// Asks the cards on screen for their thumbnails again, after the thumbnails option changed.
pub fn refresh_thumbnails() {
    CARDS.with_borrow_mut(|cards| {
        cards.retain_mut(|card| {
            let (Some(picture), Some(entry)) = (card.picture.upgrade(), card.entry.upgrade())
            else {
                return false;
            };
            let Some(entry) = entry.borrow().as_ref().cloned() else {
                return true;
            };
            picture.set_widget_name(&entry.id);
            picture.set_paintable(nav::thumbnail(&entry.id, false, Some(&picture)).as_ref());
            true
        });
    });
}

/// Shows whether the video was watched: dimmed, with the label in front of the details.
fn show_watched(title: &gtk::Label, details: &gtk::Label, picture: &gtk::Picture, entry: &Entry) {
    let watched = history::is_watched(&entry.id);
    let text = nav::details(entry);
    details.set_text(&if watched {
        format!("Watched  ·  {text}")
    } else {
        text
    });
    if watched {
        title.add_css_class("dim-label");
    } else {
        title.remove_css_class("dim-label");
    }
    picture.set_opacity(if watched { 0.5 } else { 1.0 });
}

/// Fills the right-click menu of a video in a list.
fn fill_menu(menu: &gtk::Box, popover: &gtk::Popover, entry: &Entry) {
    while let Some(child) = menu.first_child() {
        menu.remove(&child);
    }
    let add = |icon: &str, label: &str, action: Box<dyn Fn()>| {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        row.append(&gtk::Image::from_icon_name(icon));
        row.append(
            &gtk::Label::builder()
                .label(label)
                .xalign(0.0)
                .ellipsize(pango::EllipsizeMode::End)
                .build(),
        );
        let item = gtk::Button::builder()
            .cursor(&pointer())
            .css_classes(["flat"])
            .child(&row)
            .build();
        let popover = popover.clone();
        item.connect_clicked(move |_| {
            popover.popdown();
            action();
        });
        menu.append(&item);
    };

    add("media-playback-start-symbolic", "Play", {
        let entry = entry.clone();
        Box::new(move || nav::play_now(entry.clone()))
    });
    add("list-add-symbolic", "Add to queue", {
        let entry = entry.clone();
        Box::new(move || nav::queue_add(entry.clone()))
    });
    if !entry.url.is_empty() {
        if history::is_watched(&entry.id) {
            add("list-remove-symbolic", "Mark as not watched", {
                let entry = entry.clone();
                Box::new(move || {
                    nav::mark_unwatched(&entry);
                })
            });
        } else {
            add("document-open-recent-symbolic", "Mark as watched", {
                let entry = entry.clone();
                Box::new(move || {
                    nav::mark_watched(&entry);
                })
            });
        }
    }
    add("emblem-shared-symbolic", "Related", {
        let entry = entry.clone();
        Box::new(move || nav::open_related_of(entry.clone()))
    });
    if !entry.channel_id.is_empty() {
        let muted = crate::muted::channel_muted(&entry.channel_id);
        add(
            "audio-volume-muted-symbolic",
            if muted {
                "Unmute channel"
            } else {
                "Mute channel"
            },
            {
                let entry = entry.clone();
                Box::new(move || nav::toggle_channel_muted(&entry))
            },
        );
    }
    let hidden = crate::muted::video_hidden(&entry.id);
    add(
        "view-conceal-symbolic",
        if hidden { "Unhide video" } else { "Hide video" },
        {
            let entry = entry.clone();
            Box::new(move || nav::toggle_video_hidden(&entry))
        },
    );
    // Only the one in charge of the profile gets to save.
    if !profile::restricted() && !entry.url.is_empty() {
        for name in crate::collections::savable() {
            add("folder-symbolic", &format!("Save to “{name}”"), {
                let entry = entry.clone();
                Box::new(move || nav::save_video(entry.clone(), name.clone()))
            });
        }
    }
    // Videos that are allowed can still be taken out of it while the restricted mode is on.
    if !profile::restricted() || profile::lists_video(&entry.id) {
        add(
            "system-users-symbolic",
            if profile::lists_video(&entry.id) {
                "Remove from the restricted mode"
            } else {
                "Add to the restricted mode"
            },
            {
                let entry = entry.clone();
                Box::new(move || nav::toggle_video_allowed(entry.clone()))
            },
        );
    }
}

fn results_view(store: &gio::ListStore, dismissable: bool, labelled: bool) -> gtk::ListView {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let card = Card::new(dismissable, labelled);
        item.set_child(Some(&card.root));
        // SAFETY: only ever read back as a `Card` below.
        unsafe { item.set_data("card", card) };
    });
    factory.connect_bind(|_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let Some(object) = item.item().and_downcast::<glib::BoxedAnyObject>() else {
            return;
        };
        let entry = object.borrow::<Entry>().clone();
        // SAFETY: set in `connect_setup` as a `Card`.
        let card = unsafe { item.data::<Card>("card").unwrap().as_ref() };
        card.bind(&entry);
    });

    let view = gtk::ListView::new(
        Some(gtk::NoSelection::new(Some(store.clone()))),
        Some(factory),
    );
    view.set_single_click_activate(true);
    view.set_cursor(Some(&crate::ui::pointer()));
    view.add_css_class("rich-list");
    view.connect_activate({
        let store = store.clone();
        move |_, position| {
            if let Some(object) = store.item(position).and_downcast::<glib::BoxedAnyObject>() {
                nav::open_video(object.borrow::<Entry>().clone());
            }
        }
    });
    view
}

fn point_window_controls(widget: &gtk::Widget) {
    if widget.is::<gtk::WindowControls>() {
        widget.set_cursor(Some(&pointer()));
        return;
    }
    let mut child = widget.first_child();
    while let Some(current) = child {
        point_window_controls(&current);
        child = current.next_sibling();
    }
}

/// The hand cursor the web shows over clickable things; GTK widgets don't get it by default.
pub fn pointer() -> gtk::gdk::Cursor {
    gtk::gdk::Cursor::from_name("pointer", None).expect("the default cursor theme has a pointer")
}

fn icon_button(icon: &str, tooltip: &str) -> gtk::Button {
    gtk::Button::builder()
        .cursor(&crate::ui::pointer())
        .icon_name(icon)
        .tooltip_text(tooltip)
        .build()
}

/// The queue sidebar's width when the window is small, and what it's reserved in the layout.
const QUEUE_MIN_WIDTH: f64 = 360.0;
/// How much of the window the queue sidebar can be dragged to take.
const QUEUE_MAX_FRACTION: f64 = 0.9;

pub fn build(app: &adw::Application) -> Rc<Ui> {
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("Cathode")
        .default_width(1100)
        .default_height(720)
        .build();

    // Header bar
    let header = adw::HeaderBar::new();
    let back = icon_button("go-previous-symbolic", "Back (Alt+Left)");
    let forward = icon_button("go-next-symbolic", "Forward (Alt+Right)");
    back.connect_clicked(|_| nav::back());
    forward.connect_clicked(|_| nav::forward());
    let home = icon_button("go-home-symbolic", "Home");
    home.connect_clicked(|_| nav::open_home());
    header.pack_start(&back);
    header.pack_start(&forward);
    header.pack_start(&home);

    // The window buttons are made by the header bar itself, so they are found once it has them.
    header.connect_map(|header| point_window_controls(header.upcast_ref()));

    // Straight to the restricted mode, asking for the password if there is one.
    let controls_button = icon_button("system-users-symbolic", "Turn on the restricted mode");
    controls_button.connect_clicked(|_| controls::toggle_profile());

    let subs_toggle = gtk::ToggleButton::builder()
        .cursor(&crate::ui::pointer())
        .icon_name("accessories-dictionary-symbolic")
        .tooltip_text("Subscriptions and collections")
        .build();
    header.pack_start(&subs_toggle);
    header.pack_start(&controls_button);

    let search_entry = gtk::SearchEntry::builder()
        .placeholder_text("Search YouTube")
        .hexpand(true)
        .build();
    let sort = gtk::DropDown::from_strings(&["Relevance", "Newest", "Most viewed"]);
    sort.set_cursor(Some(&crate::ui::pointer()));
    let filter = gtk::DropDown::from_strings(&[
        "No filter",
        "Last hour",
        "Today",
        "This week",
        "This month",
        "This year",
        "Under 4 minutes",
        "4 to 20 minutes",
        "Over 20 minutes",
    ]);
    filter.set_cursor(Some(&crate::ui::pointer()));
    let search_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    search_box.append(&search_entry);
    search_box.append(&sort);
    search_box.append(&filter);
    // The search bar is replaced by a title in the restricted mode.
    let title_stack = gtk::Stack::new();
    title_stack.add_named(
        &adw::Clamp::builder()
            .maximum_size(640)
            .child(&search_box)
            .build(),
        Some("search"),
    );
    let allowed_entry = gtk::SearchEntry::builder()
        .placeholder_text("Search the allowed videos")
        .hexpand(true)
        .build();
    allowed_entry.connect_activate(|entry| nav::search_allowed(&entry.text()));
    title_stack.add_named(
        &adw::Clamp::builder()
            .maximum_size(640)
            .child(&allowed_entry)
            .build(),
        Some("restricted"),
    );
    header.set_title_widget(Some(&title_stack));

    let queue_toggle = gtk::ToggleButton::builder()
        .cursor(&crate::ui::pointer())
        .icon_name("view-list-symbolic")
        .tooltip_text("Queue")
        .build();
    let downloads = icon_button("folder-download-symbolic", "Downloaded videos");
    downloads.connect_clicked(|_| nav::open_cache());
    let settings_button = icon_button("emblem-system-symbolic", "Settings");
    settings_button.connect_clicked(|_| nav::open_settings());
    let history_button = icon_button("document-open-recent-symbolic", "History");
    history_button.connect_clicked(|_| nav::open_history());
    header.pack_end(&settings_button);
    header.pack_end(&queue_toggle);
    header.pack_end(&downloads);
    header.pack_end(&history_button);

    // Re-running the search is what changing either dropdown does, so that results follow.
    let search = |ui: &Ui| {
        nav::search(
            &ui.search_entry.text(),
            SearchSort::ALL[ui.sort.selected() as usize],
            SearchFilter::ALL[ui.filter.selected() as usize],
        );
    };
    search_entry.connect_activate(move |_| {
        let ui = get();
        search(&ui);
    });
    sort.connect_selected_notify(move |_| {
        let ui = get();
        if !ui.syncing.get() {
            search(&ui);
        }
    });
    filter.connect_selected_notify(move |_| {
        let ui = get();
        if !ui.syncing.get() {
            search(&ui);
        }
    });

    // Results page, for searches and channels
    let channel_title = gtk::Label::builder()
        .xalign(0.0)
        .hexpand(true)
        .selectable(true)
        .focusable(false)
        .ellipsize(pango::EllipsizeMode::End)
        .css_classes(["title-2"])
        .build();
    let channel_entry = gtk::SearchEntry::builder()
        .placeholder_text("Search this channel")
        .width_chars(28)
        .build();
    channel_entry.connect_activate(|entry| nav::search_channel(&entry.text()));
    let channel_header = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    channel_header.set_margin_top(12);
    channel_header.set_margin_bottom(6);
    channel_header.set_margin_start(12);
    channel_header.set_margin_end(12);
    let channel_avatar = adw::Avatar::new(40, None, true);
    channel_header.append(&channel_avatar);
    let page_details_toggle = gtk::ToggleButton::builder()
        .cursor(&crate::ui::pointer())
        .icon_name("pan-end-symbolic")
        .tooltip_text("Details")
        .valign(gtk::Align::Center)
        .css_classes(["flat", "circular"])
        .visible(false)
        .build();
    // The arrow sits right after the title, the rest of the header goes to the end.
    channel_title.set_hexpand(false);
    let title_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    title_row.set_hexpand(true);
    title_row.append(&channel_title);
    title_row.append(&page_details_toggle);
    channel_header.append(&title_row);
    channel_header.append(&channel_entry);
    let allow_channel = gtk::Button::builder()
        .cursor(&crate::ui::pointer())
        .valign(gtk::Align::Center)
        .visible(false)
        .build();
    allow_channel.connect_clicked(|_| nav::toggle_allowed());
    let subscribe_button = gtk::Button::builder()
        .cursor(&crate::ui::pointer())
        .valign(gtk::Align::Center)
        .visible(false)
        .build();
    subscribe_button.connect_clicked(|_| nav::toggle_subscription());
    let mute_channel = gtk::Button::builder()
        .cursor(&crate::ui::pointer())
        .valign(gtk::Align::Center)
        .tooltip_text("Leave this channel's videos out of the lists")
        .visible(false)
        .build();
    mute_channel.connect_clicked(|_| nav::toggle_channel_muted_here());
    channel_header.append(&subscribe_button);
    channel_header.append(&mute_channel);
    channel_header.append(&allow_channel);

    let results_status = gtk::Label::builder()
        .css_classes(["dim-label"])
        .margin_top(6)
        .margin_bottom(6)
        .margin_start(12)
        .margin_end(12)
        .wrap(true)
        .build();
    // Errors can point to the settings.
    results_status.connect_activate_link(|_, _| {
        nav::open_settings();
        glib::Propagation::Stop
    });
    let store = gio::ListStore::new::<glib::BoxedAnyObject>();
    let channel_results = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    channel_results.set_margin_start(12);
    channel_results.set_margin_end(12);
    channel_results.set_margin_bottom(6);
    let channel_results_row = gtk::ScrolledWindow::builder()
        .vscrollbar_policy(gtk::PolicyType::Never)
        .hscrollbar_policy(gtk::PolicyType::Automatic)
        .propagate_natural_height(true)
        .visible(false)
        .child(&channel_results)
        .build();
    let page_about = gtk::Label::builder()
        .xalign(0.0)
        .wrap(true)
        .wrap_mode(pango::WrapMode::WordChar)
        .selectable(true)
        .focusable(false)
        .visible(false)
        .build();
    let channel_link = LinkRow::new();
    let page_facts = gtk::Box::new(gtk::Orientation::Vertical, 6);
    let channel_language_model = gtk::StringList::new(&["Original"]);
    for code in crate::settings::YOUTUBE_LANGUAGES {
        let name = crate::format::language_name(code);
        let label = if name == *code {
            name
        } else {
            format!("{name} ({code})")
        };
        channel_language_model.append(&label);
    }
    let channel_language_choice = gtk::DropDown::builder()
        .model(&channel_language_model)
        .enable_search(true)
        .expression(gtk::PropertyExpression::new(
            gtk::StringObject::static_type(),
            None::<&gtk::Expression>,
            "string",
        ))
        .cursor(&pointer())
        .tooltip_text("The language the titles of the channel are asked for in")
        .build();
    channel_language_choice.connect_selected_notify(|choice| {
        if !get().syncing.get() {
            nav::channel_language_chosen(choice.selected());
        }
    });
    let channel_language = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    channel_language.append(
        &gtk::Label::builder()
            .label("Titles in")
            .css_classes(["dim-label"])
            .build(),
    );
    channel_language.append(&channel_language_choice);
    channel_language.set_visible(false);
    let details_content = gtk::Box::new(gtk::Orientation::Vertical, 6);
    details_content.set_margin_start(12);
    details_content.set_margin_end(12);
    details_content.set_margin_bottom(6);
    details_content.append(&channel_link.row);
    details_content.append(&page_about);
    details_content.append(&page_facts);
    details_content.append(&channel_language);
    let page_details = gtk::Revealer::builder()
        .child(&details_content)
        .visible(false)
        .build();
    page_details_toggle.connect_toggled({
        let page_details = page_details.clone();
        move |toggle| {
            let open = toggle.is_active();
            page_details.set_reveal_child(open);
            toggle.set_icon_name(if open {
                "pan-down-symbolic"
            } else {
                "pan-end-symbolic"
            });
        }
    });
    let results_filter =
        crate::filter::Filter::new("Listed order", Vec::new(), nav::results_filter_changed);
    let results = gtk::Box::new(gtk::Orientation::Vertical, 0);
    results.append(&channel_header);
    results.append(&page_details);
    results.append(&channel_results_row);
    results.append(&results_filter.bar);
    results.append(&results_status);
    results.append(
        &gtk::ScrolledWindow::builder()
            .vexpand(true)
            .child(&results_view(&store, false, false))
            .build(),
    );

    // Video page
    let video_picture = gtk::Picture::builder()
        .width_request(320)
        .height_request(180)
        .content_fit(gtk::ContentFit::Cover)
        .valign(gtk::Align::Start)
        .overflow(gtk::Overflow::Hidden)
        .css_classes(["card"])
        .build();
    let video_title = gtk::Label::builder()
        .xalign(0.0)
        .wrap(true)
        .selectable(true)
        .focusable(false)
        .css_classes(["title-2"])
        .build();
    let video_channel = ChannelLinks::new();
    let video_meta = gtk::Label::builder()
        .xalign(0.0)
        .wrap(true)
        .selectable(true)
        .focusable(false)
        .css_classes(["dim-label"])
        .build();
    let play = gtk::Button::builder()
        .cursor(&crate::ui::pointer())
        .css_classes(["suggested-action"])
        .build();
    play.set_child(Some(
        &adw::ButtonContent::builder()
            .icon_name("media-playback-start-symbolic")
            .label("Play")
            .build(),
    ));
    play.connect_clicked(|_| nav::play_current());
    let queue_video = gtk::Button::builder().cursor(&crate::ui::pointer()).build();
    queue_video.set_child(Some(
        &adw::ButtonContent::builder()
            .icon_name("list-add-symbolic")
            .label("Queue")
            .build(),
    ));
    queue_video.connect_clicked(|_| nav::queue_current());
    let buttons = adw::WrapBox::builder()
        .child_spacing(8)
        .line_spacing(8)
        .margin_top(6)
        .build();
    buttons.append(&play);
    buttons.append(&queue_video);
    let related = gtk::Button::builder()
        .cursor(&crate::ui::pointer())
        .label("Related")
        .build();
    related.connect_clicked(|_| nav::open_related());
    buttons.append(&related);
    let hide_video = gtk::Button::builder()
        .cursor(&crate::ui::pointer())
        .tooltip_text("Leave this video out of the lists")
        .visible(false)
        .build();
    hide_video.connect_clicked(|_| nav::toggle_video_hidden_here());
    buttons.append(&hide_video);
    let library = library::Widgets::new();
    buttons.append(&library.save);
    let allow_video = gtk::Button::builder()
        .cursor(&crate::ui::pointer())
        .visible(false)
        .build();
    allow_video.connect_clicked(|_| nav::toggle_allowed());
    buttons.append(&allow_video);

    let video_info = gtk::Box::new(gtk::Orientation::Vertical, 6);
    video_info.set_hexpand(true);
    video_info.append(&video_title);
    video_info.append(&video_channel.label);
    let video_link = LinkRow::new();
    video_info.append(&video_meta);
    video_info.append(&video_link.row);
    video_info.append(&buttons);

    let video_top = gtk::Box::new(gtk::Orientation::Horizontal, 18);
    video_top.append(&video_picture);
    video_top.append(&video_info);

    let video_description = gtk::Label::builder()
        .xalign(0.0)
        .yalign(0.0)
        .wrap(true)
        .wrap_mode(pango::WrapMode::WordChar)
        .selectable(true)
        .focusable(false)
        .build();
    let video_chapters = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .visible(false)
        .build();
    video_chapters.connect_row_activated(|_, row| nav::play_chapter(row.index() as usize));
    let video_page = gtk::Box::new(gtk::Orientation::Vertical, 18);
    video_page.set_margin_top(18);
    video_page.set_margin_bottom(18);
    video_page.set_margin_start(18);
    video_page.set_margin_end(18);
    video_page.append(&video_top);
    video_page.append(&video_chapters);
    video_page.append(&video_description);
    let video_scroll = gtk::ScrolledWindow::builder().child(&video_page).build();

    // Cache page
    let cache_select_all = gtk::CheckButton::with_label("Select all");
    cache_select_all.set_cursor(Some(&crate::ui::pointer()));
    let cache_summary = gtk::Label::builder()
        .hexpand(true)
        .xalign(0.0)
        .css_classes(["dim-label"])
        .build();
    let cache_queue = gtk::Button::builder()
        .cursor(&crate::ui::pointer())
        .label("Add to queue")
        .sensitive(false)
        .build();
    let cache_save = gtk::Button::builder()
        .cursor(&crate::ui::pointer())
        .label("Save")
        .sensitive(false)
        .build();
    let cache_delete = gtk::Button::builder()
        .cursor(&crate::ui::pointer())
        .label("Delete")
        .sensitive(false)
        .css_classes(["destructive-action"])
        .build();
    cache_select_all.connect_toggled(|check| {
        if !get().syncing.get() {
            nav::cache_select_all(check.is_active());
        }
    });
    cache_queue.connect_clicked(|_| nav::cache_queue_selected());
    cache_save.connect_clicked(|_| nav::cache_save_selected());
    cache_delete.connect_clicked(|_| nav::cache_delete_selected());

    let cache_bar = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    cache_bar.set_margin_top(12);
    cache_bar.set_margin_bottom(6);
    cache_bar.set_margin_start(18);
    cache_bar.set_margin_end(18);
    cache_bar.append(&cache_select_all);
    cache_bar.append(&cache_summary);
    cache_bar.append(&cache_queue);
    cache_bar.append(&cache_save);
    cache_bar.append(&cache_delete);

    let cache_list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .margin_start(18)
        .margin_end(18)
        .margin_bottom(18)
        .valign(gtk::Align::Start)
        .build();
    cache_list.connect_row_activated(|_, row| nav::cache_open(row.index() as usize));
    let cache_page = gtk::Box::new(gtk::Orientation::Vertical, 0);
    cache_page.append(&cache_bar);
    cache_page.append(
        &gtk::ScrolledWindow::builder()
            .vexpand(true)
            .child(&cache_list)
            .build(),
    );

    // Home page, once there are subscriptions
    let feed_store = gio::ListStore::new::<glib::BoxedAnyObject>();
    // Ellipsized, or a long error would widen the page and make the queue sidebar float.
    let feed_status = gtk::Label::builder()
        .xalign(0.0)
        .hexpand(true)
        .ellipsize(pango::EllipsizeMode::End)
        .css_classes(["dim-label"])
        .build();
    let feed_refresh = icon_button("view-refresh-symbolic", "Check for new videos");
    feed_refresh.add_css_class("flat");
    feed_refresh.connect_clicked(|_| nav::refresh_feed());
    let suggestions_store = gio::ListStore::new::<glib::BoxedAnyObject>();
    let feed_tabs = gtk::Stack::new();
    feed_tabs.add_titled(
        &gtk::ScrolledWindow::builder()
            .vexpand(true)
            .child(&results_view(&feed_store, false, false))
            .build(),
        Some("latest"),
        "Subscriptions Feed",
    );
    feed_tabs.add_titled(
        &gtk::ScrolledWindow::builder()
            .vexpand(true)
            .child(&results_view(&suggestions_store, true, false))
            .build(),
        Some("suggestions"),
        "Suggestions",
    );
    // Shown with the social recommendations only.
    let recommendations_store = gio::ListStore::new::<glib::BoxedAnyObject>();
    let recommendations_scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .child(&results_view(&recommendations_store, false, true))
        .build();
    // A list of categories to pick from, which can be searched by typing.
    let recommendation_category = gtk::DropDown::builder()
        .model(&gtk::StringList::new(&["All categories"]))
        .expression(gtk::PropertyExpression::new(
            gtk::StringObject::static_type(),
            None::<&gtk::Expression>,
            "string",
        ))
        .enable_search(true)
        .cursor(&pointer())
        .build();
    let recommendation_filter = crate::filter::Filter::new(
        "Listed order",
        vec![recommendation_category.clone()],
        nav::recommendation_filter_changed,
    );
    let recommendations = gtk::Box::new(gtk::Orientation::Vertical, 0);
    recommendations.append(&recommendation_filter.bar);
    recommendations.append(&recommendations_scroll);
    feed_tabs
        .add_titled(&recommendations, Some("recommendations"), "Recommendations")
        .set_visible(false);
    feed_tabs.connect_visible_child_name_notify(|_| nav::feed_tab_changed());
    let feed_switcher = gtk::StackSwitcher::builder()
        .cursor(&crate::ui::pointer())
        .stack(&feed_tabs)
        .build();
    let feed_bar = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    feed_bar.set_margin_top(12);
    feed_bar.set_margin_bottom(6);
    feed_bar.set_margin_start(12);
    feed_bar.set_margin_end(12);
    feed_bar.append(&feed_switcher);
    feed_bar.append(&feed_status);
    feed_bar.append(&feed_refresh);
    let feed = gtk::Box::new(gtk::Orientation::Vertical, 0);
    feed.append(&feed_bar);
    feed.append(&feed_tabs);

    // History page
    let history_box = gtk::Box::new(gtk::Orientation::Vertical, 12);
    let history_empty = gtk::Label::builder()
        .label("Nothing watched yet")
        .css_classes(["dim-label"])
        .margin_top(24)
        .visible(false)
        .build();
    let history_page = gtk::Box::new(gtk::Orientation::Vertical, 12);
    history_page.set_margin_top(18);
    history_page.set_margin_bottom(18);
    history_page.set_margin_start(18);
    history_page.set_margin_end(18);
    history_page.append(
        &gtk::Label::builder()
            .label("History")
            .xalign(0.0)
            .css_classes(["title-2"])
            .build(),
    );
    history_page.append(&history_empty);
    history_page.append(&history_box);
    let history_scroll = gtk::ScrolledWindow::builder()
        .child(
            &adw::Clamp::builder()
                .maximum_size(720)
                .child(&history_page)
                .build(),
        )
        .build();
    // More is read from the file when the end is near, or when the page doesn't even scroll.
    let adjustment = history_scroll.vadjustment();
    adjustment.connect_value_changed(|_| nav::history_check(true));
    adjustment.connect_upper_notify(|_| nav::history_check(false));

    // Player, which lives in the queue sidebar
    let player = Player::new();
    let player_message = gtk::Label::builder()
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Start)
        .margin_top(12)
        .can_target(false)
        .visible(false)
        .css_classes(["player-message"])
        .build();
    let player_status = gtk::Label::builder()
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .css_classes(["osd", "title-3"])
        .build();

    let play_button = icon_button("media-playback-pause-symbolic", "Play/Pause (Space)");
    play_button.connect_clicked(|_| nav::toggle_pause());
    let seek = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 0.001);
    seek.set_cursor(Some(&crate::ui::pointer()));
    seek.set_hexpand(true);
    seek.add_css_class("seek-bar");
    seek.set_draw_value(false);
    seek.connect_change_value(|_, _, value| {
        nav::seek(value.clamp(0.0, 1.0));
        glib::Propagation::Proceed
    });
    seek.set_has_tooltip(true);
    let seek_frame = gtk::Picture::new();
    seek_frame.set_can_shrink(false);
    let seek_text = gtk::Label::new(None);
    seek_text.set_justify(gtk::Justification::Center);
    let seek_tip = gtk::Box::new(gtk::Orientation::Vertical, 4);
    seek_tip.append(&seek_frame);
    seek_tip.append(&seek_text);
    seek.connect_query_tooltip(move |seek, x, _y, _keyboard, tooltip| {
        match nav::seek_tooltip(x as f64, seek.width() as f64) {
            Some((text, frame)) => {
                seek_text.set_text(&text);
                seek_frame.set_visible(frame.is_some());
                seek_frame.set_paintable(frame.as_ref());
                tooltip.set_custom(Some(&seek_tip));
                true
            }
            None => false,
        }
    });
    let sponsor_spans: SponsorSpans = Default::default();
    let seek_marks = gtk::DrawingArea::new();
    seek_marks.set_can_target(false);
    seek_marks.set_draw_func({
        let spans = sponsor_spans.clone();
        move |_, context, width, height| {
            let (duration, segments) = &*spans.borrow();
            if *duration <= 0.0 {
                return;
            }
            // The colour SponsorBlock uses for sponsors.
            context.set_source_rgba(0.0, 0.83, 0.0, 0.75);
            let (width, bar) = (width as f64, 6.0);
            for (start, end) in segments {
                let (from, to) = (start / duration, (end / duration).min(1.0));
                context.rectangle(
                    from * width,
                    (height as f64 - bar) / 2.0,
                    (to - from) * width,
                    bar,
                );
            }
            let _ = context.fill();
        }
    });
    let seek_overlay = gtk::Overlay::new();
    seek_overlay.set_hexpand(true);
    seek_overlay.set_child(Some(&seek));
    seek_overlay.add_overlay(&seek_marks);
    let time_label = gtk::Label::new(Some("0:00 / 0:00"));
    time_label.add_css_class("numeric");
    let speed = gtk::DropDown::builder()
        .model(&speed_model(&SPEEDS))
        .build();
    speed.set_cursor(Some(&crate::ui::pointer()));
    speed.set_selected(SPEEDS.iter().position(|&speed| speed == 1.0).unwrap() as u32);
    speed.set_tooltip_text(Some("Playback speed ([ and ])"));
    speed.connect_selected_notify(|_| {
        if get().syncing.get() {
            return;
        }
        // Picking one of `SPEEDS` drops the entry of a speed that is not among them, which
        // waits for the menu to be done with its selection.
        let speed = current_speed();
        nav::set_speed(speed);
        if *get().speeds.borrow() != speed_options(speed) {
            glib::idle_add_local_once(move || select_speed(speed));
        }
    });
    let volume_scale = gtk::Scale::with_range(gtk::Orientation::Vertical, 0.0, 1.0, 0.01);
    volume_scale.set_cursor(Some(&crate::ui::pointer()));
    volume_scale.set_inverted(true);
    volume_scale.set_draw_value(false);
    volume_scale.set_height_request(140);
    volume_scale.set_value(1.0);
    let volume = gtk::MenuButton::builder()
        .cursor(&crate::ui::pointer())
        .icon_name("audio-volume-high-symbolic")
        .tooltip_text("Volume (0 and 9, M to mute)")
        .direction(gtk::ArrowType::Up)
        .popover(&gtk::Popover::builder().child(&volume_scale).build())
        .build();
    volume_scale.connect_value_changed({
        let volume = volume.clone();
        move |scale| {
            let value = scale.value();
            volume.set_icon_name(nav::volume_icon(value, get().player.is_muted()));
            nav::set_volume(value);
        }
    });
    let chapters_list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .build();
    chapters_list.connect_row_activated(|_, row| nav::player_chapter(row.index() as usize));
    let chapters_button = gtk::MenuButton::builder()
        .cursor(&crate::ui::pointer())
        .icon_name("view-list-symbolic")
        .tooltip_text("Chapters (Page Up and Page Down)")
        .direction(gtk::ArrowType::Up)
        .visible(false)
        .popover(
            &gtk::Popover::builder()
                .child(
                    &gtk::ScrolledWindow::builder()
                        .child(&chapters_list)
                        .propagate_natural_width(true)
                        .max_content_height(360)
                        .propagate_natural_height(true)
                        .build(),
                )
                .build(),
        )
        .build();
    let captions_list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .build();
    captions_list.connect_row_activated(|_, row| nav::pick_caption(row.index() as usize));
    let captions_button = gtk::MenuButton::builder()
        .cursor(&crate::ui::pointer())
        .icon_name("media-view-subtitles-symbolic")
        .tooltip_text("Subtitles (C)")
        .direction(gtk::ArrowType::Up)
        .visible(false)
        .popover(
            &gtk::Popover::builder()
                .child(
                    &gtk::ScrolledWindow::builder()
                        .child(&captions_list)
                        .propagate_natural_width(true)
                        .max_content_height(360)
                        .propagate_natural_height(true)
                        .build(),
                )
                .build(),
        )
        .build();
    let stop_button = icon_button("media-playback-stop-symbolic", "Stop and close the player");
    stop_button.connect_clicked(|_| nav::stop());
    let theater = icon_button("video-display-symbolic", "Theater mode (Shift+F)");
    theater.connect_clicked(|_| nav::toggle_theater());
    let fullscreen = icon_button("view-fullscreen-symbolic", "Fullscreen (F)");
    fullscreen.connect_clicked(|_| nav::toggle_fullscreen());
    let popout = icon_button("window-new-symbolic", "Play in a separate window");
    popout.connect_clicked(|_| nav::toggle_popout());

    // The settings of the player
    let progress_bar = gtk::CheckButton::with_label("Show the progress bar");
    progress_bar.set_cursor(Some(&crate::ui::pointer()));
    progress_bar.set_active(!crate::settings::get().hide_progress_bar);
    progress_bar.connect_toggled(|button| nav::set_progress_bar(button.is_active()));
    let mut caption_modes: Vec<gtk::CheckButton> = Vec::new();
    for mode in [
        CaptionMode::Off,
        CaptionMode::Original,
        CaptionMode::Default,
    ] {
        let button = gtk::CheckButton::with_label(&nav::caption_mode_label(mode));
        button.set_cursor(Some(&crate::ui::pointer()));
        if let Some(first) = caption_modes.first() {
            button.set_group(Some(first));
        }
        button.connect_toggled(move |button| {
            if button.is_active() && !get().syncing.get() {
                nav::set_caption_mode(mode);
            }
        });
        caption_modes.push(button);
    }
    let size_heading = gtk::Label::builder()
        .label("Download size")
        .xalign(0.0)
        .css_classes(["heading"])
        .build();
    let size_status = gtk::Label::builder()
        .xalign(0.0)
        .css_classes(["dim-label"])
        .visible(false)
        .build();
    let mut size_buttons: Vec<gtk::CheckButton> = Vec::new();
    for (height, label) in crate::settings::QUALITIES.iter() {
        let button = gtk::CheckButton::with_label(label);
        button.set_cursor(Some(&crate::ui::pointer()));
        if let Some(first) = size_buttons.first() {
            button.set_group(Some(first));
        }
        let height = *height;
        button.connect_toggled(move |button| {
            if button.is_active() && !get().syncing.get() {
                nav::set_size(height);
            }
        });
        size_buttons.push(button);
    }
    let settings_box = gtk::Box::new(gtk::Orientation::Vertical, 6);
    settings_box.append(&progress_bar);
    settings_box.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    for button in &caption_modes {
        settings_box.append(button);
    }
    settings_box.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    settings_box.append(&size_heading);
    for button in &size_buttons {
        settings_box.append(button);
    }
    settings_box.append(&size_status);
    let player_settings = gtk::MenuButton::builder()
        .cursor(&crate::ui::pointer())
        .icon_name("emblem-system-symbolic")
        .tooltip_text("Settings")
        .direction(gtk::ArrowType::Up)
        .popover(&gtk::Popover::builder().child(&settings_box).build())
        .build();

    // Two rows, the sidebar is narrow.
    let seek_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    seek_row.append(&seek_overlay);
    seek_row.append(&time_label);
    let skip_row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    skip_row.set_halign(gtk::Align::Center);
    skip_row.set_hexpand(true);
    let mut skip_buttons = Vec::new();
    for seconds in [-300_i32, -60, -30, -10, 10, 30, 60, 300] {
        let magnitude: i32 = seconds.abs();
        let label = format!(
            "{}{}",
            if seconds < 0 { "−" } else { "+" },
            if magnitude >= 60 {
                format!("{}min", magnitude / 60)
            } else {
                format!("{magnitude}s")
            }
        );
        let button = gtk::Button::builder()
            .cursor(&crate::ui::pointer())
            .label(label)
            .css_classes(["flat"])
            .build();
        button.connect_clicked(move |_| nav::skip(seconds as f64));
        button.set_visible(false);
        skip_buttons.push((button.clone(), magnitude != 30));
        skip_row.append(&button);
    }
    let buttons_row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    buttons_row.append(&play_button);
    buttons_row.append(&stop_button);
    buttons_row.append(&speed);
    buttons_row.append(&skip_row);
    buttons_row.append(&volume);
    buttons_row.append(&captions_button);
    buttons_row.append(&chapters_button);
    buttons_row.append(&player_settings);
    buttons_row.append(&theater);
    buttons_row.append(&fullscreen);
    buttons_row.append(&popout);
    let player_controls = gtk::Box::new(gtk::Orientation::Vertical, 0);
    player_controls.add_css_class("osd");
    player_controls.add_css_class("player-controls");
    player_controls.set_halign(gtk::Align::Fill);
    player_controls.set_valign(gtk::Align::End);
    player_controls.set_margin_bottom(8);
    player_controls.set_margin_start(8);
    player_controls.set_margin_end(8);
    player_controls.append(&seek_row);
    player_controls.append(&buttons_row);

    // A way out of theater mode, where the header bar and its window buttons are gone.
    let exit_theater = gtk::Button::builder()
        .cursor(&crate::ui::pointer())
        .icon_name("window-restore-symbolic")
        .tooltip_text("Leave theater mode (Shift+F)")
        .css_classes(["osd", "theater-exit"])
        .halign(gtk::Align::Start)
        .valign(gtk::Align::Start)
        .margin_top(8)
        .margin_start(8)
        .visible(false)
        .build();
    exit_theater.connect_clicked(|_| nav::leave_theater());
    let exit_theater_hover = gtk::EventControllerMotion::new();
    exit_theater.add_controller(exit_theater_hover.clone());
    let shortcut_list = crate::shortcuts::build();

    let click = gtk::GestureClick::new();
    click.connect_released(|_, presses, _, _| match presses {
        1 => nav::toggle_pause(),
        2 => nav::toggle_fullscreen(),
        _ => {}
    });
    player.area.add_controller(click);

    let player_controls_hover = gtk::EventControllerMotion::new();
    player_controls.add_controller(player_controls_hover.clone());
    // Moving the mouse over the video brings the bar back. Only real moves count: GTK also
    // reports the pointer where it already was, when what's under it changes.
    let motion = gtk::EventControllerMotion::new();
    let last_position = Cell::new((f64::NAN, f64::NAN));
    motion.connect_motion(move |_, x, y| {
        if last_position.replace((x, y)) != (x, y) {
            nav::show_player_controls();
        }
    });

    let overlay = gtk::Overlay::new();
    overlay.set_child(Some(&player.area));
    overlay.add_overlay(&player_status);
    overlay.add_overlay(&player_message);
    overlay.add_overlay(&player_controls);
    overlay.add_overlay(&exit_theater);
    overlay.add_controller(motion);
    // Not a `gtk::AspectFrame`: that one lays its child out at the wrong place in GTK 4.20.
    let player_frame = gtk::Box::new(gtk::Orientation::Vertical, 0);
    player_frame.append(&overlay);
    let fit_player = {
        let overlay = overlay.clone();
        Rc::new(move |frame: &gtk::Box| {
            // Filling the window (theater mode or fullscreen), the player takes it, otherwise it
            // is kept 16:9.
            let height = if frame.vexpands() {
                -1
            } else {
                (frame.width() as f32 * 9.0 / 16.0).round() as i32
            };
            if overlay.height_request() != height {
                overlay.set_height_request(height);
            }
            overlay.set_vexpand(frame.vexpands());
        })
    };
    player_frame.add_tick_callback({
        let fit_player = fit_player.clone();
        move |frame, _clock| {
            fit_player(frame);
            glib::ControlFlow::Continue
        }
    });
    // Coming back from a window of its own, the tick callback may take a while to run again.
    player_frame.connect_notify_local(Some("width"), move |frame, _| fit_player(frame));
    // The player's expand flags would otherwise share the sidebar's height with the queue.
    player_frame.set_vexpand(false);
    player_frame.set_hexpand(true);
    player_frame.set_valign(gtk::Align::Fill);
    // Nothing to show until something plays.
    player_frame.set_visible(false);

    // Pages
    let stack = gtk::Stack::new();
    let controls = controls::Widgets::new();
    controls.home.add_named(&feed, Some("feed"));
    stack.add_named(&controls.home, Some("home"));
    stack.add_named(&preferences::build(&controls.settings), Some("settings"));
    stack.add_named(&results, Some("results"));
    stack.add_named(&video_scroll, Some("video"));
    stack.add_named(&cache_page, Some("cache"));
    stack.add_named(&history_scroll, Some("history"));
    stack.add_named(&library.page, Some("collection"));

    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    let setup_banner = adw::Banner::new("");
    toolbar.add_top_bar(&setup_banner);
    toolbar.set_content(Some(&stack));

    // Queue sidebar
    let queue_header = adw::HeaderBar::new();
    queue_header.set_show_end_title_buttons(false);
    queue_header.set_title_widget(Some(
        &gtk::Label::builder()
            .label("Queue")
            .css_classes(["heading"])
            .build(),
    ));

    let clear_queue = gtk::Button::builder()
        .label(nav::CLEAR_QUEUE_LABEL)
        .css_classes(["flat"])
        .cursor(&crate::ui::pointer())
        .build();
    clear_queue.connect_clicked(|_| nav::clear_queue());
    queue_header.pack_end(&clear_queue);

    let queue_list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["navigation-sidebar"])
        .build();
    let queue_bar = adw::ToolbarView::new();
    queue_bar.add_top_bar(&queue_header);
    let queue_content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let queue_scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .child(&queue_list)
        .build();
    queue_content.append(&queue_scroll);
    queue_content.append(&player_frame);
    queue_bar.set_content(Some(&queue_content));

    let queue_handle = gtk::Box::builder()
        .width_request(6)
        .halign(gtk::Align::Start)
        .cursor(&gtk::gdk::Cursor::from_name("col-resize", None).unwrap())
        .build();
    let queue_sidebar = gtk::Overlay::new();
    queue_sidebar.set_child(Some(&queue_bar));
    queue_sidebar.add_overlay(&queue_handle);

    let split = adw::OverlaySplitView::builder()
        .sidebar_position(gtk::PackType::End)
        .collapsed(false)
        .show_sidebar(false)
        .min_sidebar_width(QUEUE_MIN_WIDTH)
        .max_sidebar_width(QUEUE_MIN_WIDTH)
        .sidebar_width_fraction(0.25)
        .sidebar(&queue_sidebar)
        .content(&toolbar)
        .build();

    // Dragging the handle sets the sidebar's share of the window, so it scales with it, separately
    // for when it is docked and when it floats. The drag is followed on the split view: the handle
    // itself moves as the sidebar grows.
    let queue_fractions = Rc::new(Cell::new([0.25; 2]));
    let resize = gtk::GestureDrag::new();
    resize.set_propagation_phase(gtk::PropagationPhase::Capture);
    let start_width = Rc::new(Cell::new(0.0));
    resize.connect_drag_begin({
        let handle = queue_handle.clone();
        let sidebar = queue_sidebar.clone();
        let start_width = start_width.clone();
        move |gesture, x, y| {
            let Some(split) = gesture.widget() else {
                return;
            };
            if split.pick(x, y, gtk::PickFlags::DEFAULT).as_ref() != Some(handle.upcast_ref()) {
                gesture.set_state(gtk::EventSequenceState::Denied);
                return;
            }
            gesture.set_state(gtk::EventSequenceState::Claimed);
            start_width.set(f64::from(sidebar.width()));
        }
    });
    resize.connect_drag_update({
        let split = split.clone();
        let fractions = queue_fractions.clone();
        let start_width = start_width.clone();
        move |_, dx, _| {
            let total = f64::from(split.width());
            if total > 0.0 {
                let floating = split.is_collapsed();
                let limit = if floating {
                    total * QUEUE_MAX_FRACTION
                } else {
                    split.max_sidebar_width()
                };
                let width =
                    (start_width.get() - dx).clamp(QUEUE_MIN_WIDTH, limit.max(QUEUE_MIN_WIDTH));
                let mut both = fractions.get();
                both[floating as usize] = width / total;
                fractions.set(both);
                // A floating sidebar ignores the fraction and takes its maximum width.
                if floating {
                    split.set_max_sidebar_width(width);
                } else {
                    split.set_sidebar_width_fraction(width / total);
                }
            }
        }
    });
    resize.connect_drag_end({
        let fractions = queue_fractions.clone();
        move |_, _, _| {
            let [docked, floating] = fractions.get();
            if let Err(error) = crate::state::update(|state| {
                state.queue_sidebar_fraction = Some(docked);
                state.queue_overlay_fraction = Some(floating);
            }) {
                crate::log::warning!("Cannot write the state: {error}");
            }
        }
    });
    split.add_controller(resize);
    queue_toggle
        .bind_property("active", &split, "show-sidebar")
        .bidirectional()
        .sync_create()
        .build();

    // Subscriptions sidebar, on the other side
    let subs_header = adw::HeaderBar::new();
    subs_header.set_show_end_title_buttons(false);
    subs_header.set_title_widget(Some(
        &gtk::Label::builder()
            .label("Library")
            .css_classes(["heading"])
            .build(),
    ));
    let subscriptions_list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["navigation-sidebar", "compact-sidebar"])
        .build();
    let subs_heading = gtk::Label::builder()
        .label("Subscriptions")
        .xalign(0.0)
        .margin_top(12)
        .margin_start(12)
        .css_classes(["heading"])
        .build();
    let following_list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["navigation-sidebar", "compact-sidebar"])
        .build();
    let following = gtk::Box::new(gtk::Orientation::Vertical, 0);
    following.set_visible(false);
    following.append(
        &gtk::Label::builder()
            .label("Recommenders")
            .xalign(0.0)
            .margin_top(12)
            .margin_start(12)
            .css_classes(["heading"])
            .build(),
    );
    following.append(&following_list);
    let sidebar_content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    sidebar_content.append(&subs_heading);
    sidebar_content.append(&subscriptions_list);
    sidebar_content.append(&library.sidebar);
    sidebar_content.append(&following);
    let subs_bar = adw::ToolbarView::new();
    subs_bar.add_top_bar(&subs_header);
    subs_bar.set_content(Some(
        &gtk::ScrolledWindow::builder()
            .child(&sidebar_content)
            .build(),
    ));

    let subs_split = adw::OverlaySplitView::builder()
        .sidebar_position(gtk::PackType::Start)
        .collapsed(false)
        .show_sidebar(false)
        .min_sidebar_width(260.0)
        .sidebar(&subs_bar)
        .content(&split)
        .build();
    subs_toggle
        .bind_property("active", &subs_split, "show-sidebar")
        .bidirectional()
        .sync_create()
        .build();
    // Without the toggle there is no way to open it, not even by swiping.
    subs_toggle
        .bind_property("visible", &subs_split, "enable-show-gesture")
        .sync_create()
        .build();
    subs_split.connect_show_sidebar_notify({
        let header = header.clone();
        let subs_toggle = subs_toggle.clone();
        move |split| {
            // Resizing can open it on its own, which the restricted mode doesn't allow. Ask
            // whether the toggle is shown, not whether it is on screen: the window is not yet
            // visible when the sidebar is restored on startup.
            if split.shows_sidebar() && !subs_toggle.get_visible() {
                split.set_show_sidebar(false);
            }
            header.set_show_start_title_buttons(!split.shows_sidebar())
        }
    });

    // On a small screen the search pickers make way.
    let small = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
        adw::BreakpointConditionLengthType::MaxWidth,
        800.0,
        adw::LengthUnit::Sp,
    ));
    small.add_setter(&sort, "visible", Some(&false.to_value()));
    small.add_setter(&filter, "visible", Some(&false.to_value()));
    window.add_breakpoint(small);

    // The queue sidebar floats over the page when, at its minimal width, it would squeeze the
    // main content below its own minimum. The subscriptions sidebar pushes the content instead,
    // and so counts against it when open.
    let update_overlay = {
        let window = window.clone();
        let split = split.clone();
        let subs_split = subs_split.clone();
        let toolbar = toolbar.clone();
        let fractions = queue_fractions.clone();
        move || {
            let width = f64::from(window.width());
            let content_min = f64::from(toolbar.measure(gtk::Orientation::Horizontal, -1).0);
            let subs = if subs_split.shows_sidebar() {
                (width * subs_split.sidebar_width_fraction()).clamp(
                    subs_split.min_sidebar_width(),
                    subs_split.max_sidebar_width(),
                )
            } else {
                0.0
            };
            // At the threshold itself the window can't shrink further, so it counts as overflow.
            let overflow = width > 0.0 && width <= content_min + subs + QUEUE_MIN_WIDTH;
            if split.is_collapsed() != overflow {
                // Collapsing or expanding resets whether the sidebar is shown.
                let shown = split.shows_sidebar();
                split.set_collapsed(overflow);
                split.set_show_sidebar(shown);
            }
            // The queue sidebar can be widened as far as the main content allows, or over most of
            // the page when it floats. Not in fullscreen, where it already takes the whole window.
            if toolbar.is_visible() {
                let fraction = fractions.get()[overflow as usize];
                let limit = (width * QUEUE_MAX_FRACTION).max(QUEUE_MIN_WIDTH);
                // A floating sidebar ignores the fraction and takes its maximum width.
                let max = if overflow {
                    (width * fraction).clamp(QUEUE_MIN_WIDTH, limit)
                } else {
                    (width - content_min - subs).clamp(QUEUE_MIN_WIDTH, limit)
                };
                if split.max_sidebar_width() != max {
                    split.set_max_sidebar_width(max);
                }
                if split.sidebar_width_fraction() != fraction {
                    split.set_sidebar_width_fraction(fraction);
                }
            }
        }
    };
    // The content's minimum is asked for only when it can have changed: on startup, on every
    // screen change, when the subscriptions sidebar opens or closes, and when the window resizes.
    update_overlay();
    stack.connect_visible_child_name_notify({
        let update = update_overlay.clone();
        move |_| update()
    });
    subs_split.connect_show_sidebar_notify({
        let update = update_overlay.clone();
        move |_| update()
    });
    window.connect_realize(move |window| {
        if let Some(surface) = window.surface() {
            let update = update_overlay.clone();
            surface.connect_layout(move |_, _, _| update());
        }
    });

    window.connect_fullscreened_notify(|_| nav::fullscreen_changed());

    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&subs_split));
    // The list of shortcuts sits in the middle of the window, wherever the video is.
    let window_overlay = gtk::Overlay::new();
    window_overlay.set_child(Some(&toasts));
    window_overlay.add_overlay(&shortcut_list.root);
    window.set_content(Some(&window_overlay));

    // Mouse back/forward buttons and keyboard shortcuts
    let buttons = gtk::GestureClick::new();
    buttons.set_button(0);
    buttons.set_propagation_phase(gtk::PropagationPhase::Capture);
    buttons.connect_pressed(|gesture, _, _, _| match gesture.current_button() {
        8 => nav::back(),
        9 => nav::forward(),
        _ => {}
    });
    window.add_controller(buttons);

    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed(|_, key, _, modifiers| {
        let alt = modifiers.contains(gdk::ModifierType::ALT_MASK);
        let shift = modifiers.contains(gdk::ModifierType::SHIFT_MASK);
        let ctrl = modifiers.contains(gdk::ModifierType::CONTROL_MASK);
        match key {
            gdk::Key::Left if alt => nav::back(),
            gdk::Key::Right if alt => nav::forward(),
            gdk::Key::Escape => {
                if !nav::escape() {
                    return glib::Propagation::Proceed;
                }
            }
            _ if alt || ctrl => return glib::Propagation::Proceed,
            _ => {
                if !player_key(key, shift) {
                    return glib::Propagation::Proceed;
                }
            }
        }
        glib::Propagation::Stop
    });
    window.add_controller(keys);

    let ui = Rc::new(Ui {
        window,
        toasts,
        setup_banner,
        back,
        forward,
        downloads,
        subs_toggle,
        queue_toggle,
        subscriptions_list,
        following,
        following_list,
        title_stack,
        controls_button,
        settings_button,
        search_entry,
        allowed_entry,
        sort,
        filter,
        stack,
        channel_header,
        channel_title,
        channel_avatar,
        channel_link,
        channel_entry,
        allow_channel,
        subscribe_button,
        mute_channel,
        results_status,
        channel_results,
        channel_results_row,
        page_about,
        page_details,
        page_details_toggle,
        page_facts,
        channel_language,
        channel_language_choice,
        channel_language_model,
        results_filter,
        store,
        video_picture,
        video_title,
        video_channel,
        video_meta,
        video_link,
        video_description,
        video_chapters,
        chapters_button,
        chapters_list,
        caption_modes,
        captions_button,
        captions_list,
        caption_tracks: RefCell::default(),
        allow_video,
        related,
        hide_video,
        cache_list,
        cache_select_all,
        cache_summary,
        cache_queue,
        cache_save,
        cache_delete,
        cache_rows: RefCell::new(Vec::new()),
        feed_store,
        feed_status,
        feed_refresh,
        feed_tabs,
        feed_switcher,
        suggestions_store,
        recommendations_store,
        recommendations_scroll,
        recommendation_filter,
        recommendation_category,
        history_scroll,
        history_box,
        history_current: RefCell::new(None),
        history_empty,
        controls,
        library,
        queue_split: split,
        queue_header,
        queue_handle,
        queue_fractions,
        queue_content,
        queue_scroll,
        player_frame,
        player_overlay: overlay.clone(),
        popout: RefCell::new(None),
        popout_button: popout.clone(),
        exit_theater,
        exit_theater_hover,
        theater: Cell::new(false),
        fullscreen: Cell::new(false),
        was_fullscreen: Cell::new(false),
        player,
        player_status,
        player_message,
        player_message_timer: RefCell::new(None),
        player_controls,
        player_controls_hover,
        player_controls_timer: RefCell::new(None),
        player_settings,
        theater_button: theater.clone(),
        fullscreen_button: fullscreen.clone(),
        shortcuts: shortcut_list.root,
        shortcuts_scroll: shortcut_list.scroll,
        play_button,
        seek,
        seek_marks,
        sponsor_spans,
        storyboard: RefCell::new(Vec::new()),
        time_label,
        size_buttons,
        size_status,
        seek_row,
        speed,
        speeds: RefCell::new(SPEEDS.to_vec()),
        volume,
        volume_scale,
        skip_buttons,
        queue_list,
        clear_queue,
        syncing: Cell::new(false),
    });
    UI.with(|slot| *slot.borrow_mut() = Some(ui.clone()));
    nav::apply_progress_bar(false);

    // Position and state of the player
    glib::timeout_add_local(std::time::Duration::from_millis(250), || {
        nav::tick();
        glib::ControlFlow::Continue
    });

    ui
}
