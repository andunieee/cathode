//! The pieces the pages are made of.

use rune::{
    Color, Cursor, El, GrowthSpec, Icon, PointerPress, ScrollSpec, SurfaceFit, TextStyle, Tx, col,
    el, row, text,
};
use rune_kit::{
    Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, Kit, MenuItem, Popover,
    Select, SelectOption, TextInput, context_menu, glyphs,
};

use super::icons;
use crate::app::App;
use crate::fetch::Entry;
use crate::filter::Filter;
use crate::history;
use crate::nav;
use crate::profile::{self, ChannelRef};
use crate::social;
use crate::ui;
use crate::widget::{Choice, Field};

pub type Layer = Vec<El>;

/// The width the lists of rows are kept to.
pub const CLAMP: f32 = 720.0;
const CARD_HEIGHT: f32 = 75.0;
/// How many of those who recommend a video are named.
const NAMED: usize = 3;

pub fn title(k: &Kit) -> TextStyle {
    TextStyle {
        size: 20.0,
        line_height: 26.0,
        ..k.ty.ui_medium
    }
}

pub fn icon_button(
    k: &Kit,
    icon: &'static Icon,
    help: &str,
    on_press: impl Fn(&mut App) + 'static,
) -> El {
    icon_button_if(k, icon, help, true, on_press)
}

pub fn icon_button_if(
    k: &Kit,
    icon: &'static Icon,
    help: &str,
    enabled: bool,
    on_press: impl Fn(&mut App) + 'static,
) -> El {
    let button = IconButton::new(icon)
        .variant(IconButtonVariant::Ghost)
        .help(help)
        .disabled(!enabled)
        .on_press(on_press)
        .build(k);
    if enabled {
        return button.cursor(Cursor::Pointer);
    }
    // Keeps the row under it from being pressed instead.
    el().focusable(false)
        .cursor(Cursor::Default)
        .on_press(|_: &mut App| {})
        .child(button)
}

pub fn button(k: &Kit, label: &str, on_press: impl Fn(&mut App) + 'static) -> El {
    styled_button(k, label, ButtonVariant::Neutral, None, on_press)
}

pub fn styled_button(
    k: &Kit,
    label: &str,
    variant: ButtonVariant,
    icon: Option<&'static Icon>,
    on_press: impl Fn(&mut App) + 'static,
) -> El {
    let mut button = Button::new(label).variant(variant);
    if let Some(icon) = icon {
        let color = match variant {
            ButtonVariant::Contrast => k.c.icon_contrast,
            _ => k.c.icon_base,
        };
        button = button.leading(rune::icon(icon, 14.0).color(color));
    }
    button.on_press(on_press).build(k).cursor(Cursor::Pointer)
}

pub fn label(k: &Kit, content: &str) -> El {
    text(content.to_string()).font(k.ty.ui).color(k.c.text_base)
}

pub fn muted(k: &Kit, content: &str) -> El {
    text(content.to_string())
        .font(k.ty.ui)
        .color(k.c.text_muted)
}

pub fn heading(k: &Kit, content: &str) -> El {
    text(content.to_string())
        .font(k.ty.ui_medium)
        .color(k.c.text_base)
}

pub fn link(k: &Kit, content: &str, on_press: impl Fn(&mut App) + 'static) -> El {
    text(content.to_string())
        .font(k.ty.ui)
        .color(k.c.text_accent)
        .cursor(Cursor::Pointer)
        .on_press(on_press)
}

/// A page, or a part of one, that scrolls and is scrolled back to where it was left.
pub fn scroller(key: &'static str, content: El) -> El {
    col()
        .key(key)
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec::default())
        .on_scroll_offset(move |position| {
            ui::get().scroller(key).moved(position);
            if key == "scroll-history" && ui::get().scroller(key).near_end(200.0) {
                crate::app::later(|_, _| nav::history_check());
            }
        })
        .child(content)
}

/// Keeps what is in it from getting wider than is comfortable to read, in the middle.
pub fn clamp(width: f32, content: El) -> El {
    row()
        .w_full()
        .justify_center()
        .child(content.w_full().max_w(width))
}

pub fn picture(k: &Kit, id: &str, large: bool, size: (f32, f32)) -> El {
    let pixels = if large {
        nav::video_picture(id)
    } else {
        nav::thumbnail(id, false)
    };
    let frame = el()
        .w(size.0)
        .h(size.1)
        .clip_rounded(k.radius.md)
        .fill(k.c.layer_02);
    let frame = match pixels {
        Some(pixels) => frame.pixels_fit(&pixels, SurfaceFit::Fill),
        None => frame,
    };
    if history::is_watched(id) {
        frame.layer_opacity(0.5)
    } else {
        frame
    }
}

pub fn thumbnail(k: &Kit, id: &str) -> El {
    picture(k, id, false, (112.0, 63.0))
}

/// The picture of a channel or a person, or the first letter of their name.
pub fn avatar(k: &Kit, id: &str, name: &str, size: f32) -> El {
    let frame = el().w(size).h(size).clip_rounded(size / 2.0);
    if let Some(pixels) = nav::avatar(id) {
        return frame.pixels_fit(&pixels, SurfaceFit::Fill);
    }
    let hue = name
        .bytes()
        .fold(0u32, |hash, byte| {
            hash.wrapping_mul(31).wrapping_add(byte.into())
        })
        .rem_euclid(360) as f32;
    let letter: String = name
        .chars()
        .find(|c| c.is_alphanumeric())
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_default();
    frame.fill(rune::oklch(0.55, 0.12, hue)).center().child(
        text(letter)
            .font(TextStyle {
                size: size * 0.45,
                line_height: size * 0.6,
                ..k.ty.ui_medium
            })
            .color(Color::WHITE),
    )
}

/// A row of a list: what is before its title, the title over the subtitle, and its buttons.
pub struct ListRow {
    key: String,
    title: String,
    subtitle: String,
    before: Vec<El>,
    after: Vec<El>,
    dimmed: bool,
    lines: usize,
}

impl ListRow {
    pub fn new(key: impl Into<String>, title: &str) -> Self {
        Self {
            key: key.into(),
            title: title.to_string(),
            subtitle: String::new(),
            before: Vec::new(),
            after: Vec::new(),
            dimmed: false,
            lines: 2,
        }
    }

    pub fn subtitle(mut self, subtitle: &str) -> Self {
        self.subtitle = subtitle.to_string();
        self
    }

    pub fn before(mut self, before: El) -> Self {
        self.before.push(before);
        self
    }

    pub fn after(mut self, after: El) -> Self {
        self.after.push(after);
        self
    }

    pub fn dimmed(mut self, dimmed: bool) -> Self {
        self.dimmed = dimmed;
        self
    }

    pub fn single_line(mut self) -> Self {
        self.lines = 1;
        self
    }

    pub fn build(self, k: &Kit) -> El {
        let title = heading(k, &self.title)
            .color(if self.dimmed {
                k.c.text_muted
            } else {
                k.c.text_base
            })
            .w_full();
        let title = if self.lines == 1 {
            title.truncate().help_when_truncated(self.title.clone())
        } else {
            title.wrap().max_lines(self.lines)
        };
        let mut words = col().grow(1.0).min_w(0.0).gap(2.0).child(title);
        if !self.subtitle.is_empty() {
            words = words.child(
                muted(k, &self.subtitle)
                    .font(k.ty.small)
                    .w_full()
                    .truncate()
                    .help_when_truncated(self.subtitle.clone()),
            );
        }
        row()
            .key(self.key)
            .w_full()
            .px(12.0)
            .py(8.0)
            .gap(12.0)
            .items_center()
            .children(self.before)
            .child(words)
            .children(self.after)
    }

    pub fn pressable(self, k: &Kit, on_press: impl Fn(&mut App) + 'static) -> El {
        self.build(k)
            .hover(k.c.hover)
            .cursor(Cursor::Pointer)
            .on_press(on_press)
    }
}

/// Rows in a box, with lines between them.
pub fn boxed_list(k: &Kit, rows: Vec<El>) -> El {
    let mut list = col()
        .w_full()
        .clip_rounded(k.radius.lg)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted);
    for (index, row) in rows.into_iter().enumerate() {
        if index > 0 {
            list = list.child(line(k));
        }
        list = list.child(row);
    }
    list
}

pub fn line(k: &Kit) -> El {
    el().w_full().h(1.0).fill(k.c.border_muted)
}

pub fn empty(k: &Kit, content: &str) -> El {
    row()
        .w_full()
        .justify_center()
        .py(24.0)
        .child(muted(k, content))
}

/// The box to type in of `field`.
pub fn input(app: &App, field: &Field, placeholder: &str) -> TextInput {
    let key = field.key;
    TextInput::new(app.field(key))
        .placeholder(placeholder)
        .label(placeholder)
        .on_edit(move |app: &mut App| app.field_mut(key))
}

pub fn search_input(
    k: &Kit,
    app: &App,
    field: &'static dyn Fn(&ui::Ui) -> &Field,
    placeholder: &str,
    width: Option<f32>,
    submit: fn(),
    change: Option<fn()>,
) -> El {
    let ui = ui::get();
    let key = field(&ui).key;
    input(app, field(&ui), placeholder)
        .leading_icon(&glyphs::SEARCH)
        .clear_button()
        .width(width)
        .on_change(move |app: &mut App, _: &mut Tx| {
            let text = app.field(key).text.clone();
            field(&ui::get()).typed(&text);
            if let Some(change) = change {
                change();
            }
        })
        .on_submit(move |app: &mut App, tx: &mut Tx| {
            let text = app.field(key).text.clone();
            field(&ui::get()).typed(&text);
            tx.blur();
            submit();
        })
        .build(k)
}

/// A button that opens a list to pick one of `labels` from.
#[allow(clippy::too_many_arguments)]
pub fn select(
    k: &Kit,
    app: &App,
    layer: &mut Layer,
    key: &str,
    labels: &[String],
    selected: usize,
    width: f32,
    on_pick: impl Fn(usize) + Clone + 'static,
) -> El {
    let options: Vec<SelectOption> = labels
        .iter()
        .enumerate()
        .map(|(index, label)| SelectOption::new(index.to_string(), label.clone()))
        .collect();
    let (toggled, closed) = (key.to_string(), key.to_string());
    Select::options(key, &options)
        .current(Some(&selected.to_string()))
        .open(app.is_open(key))
        .on_toggle(move |app: &mut App| app.toggle(&toggled))
        .on_close(move |app: &mut App| app.close(&closed))
        .on_choose(move |app: &mut App, id: &str, _: &mut Tx| {
            app.open = None;
            if let Ok(index) = id.parse() {
                on_pick(index);
            }
        })
        .width(width)
        .max_height(420.0)
        .build(k, layer)
}

pub fn choice(
    k: &Kit,
    app: &App,
    layer: &mut Layer,
    choice: &Choice,
    width: f32,
    on_pick: impl Fn(usize) + Clone + 'static,
) -> El {
    select(
        k,
        app,
        layer,
        choice.key,
        &choice.labels(),
        choice.selected(),
        width,
        on_pick,
    )
}

/// A button with a panel that opens from it.
pub fn popover(
    k: &Kit,
    app: &App,
    layer: &mut Layer,
    key: &'static str,
    trigger: El,
    content: El,
) -> El {
    Popover::new(key)
        .trigger(trigger)
        .open(app.is_open(key))
        .on_close(move |app: &mut App| app.close(key))
        .close_on_escape(true)
        .child(content)
        .build(k, layer)
}

pub fn filter_bar(
    k: &Kit,
    app: &App,
    layer: &mut Layer,
    filter: &'static dyn Fn(&ui::Ui) -> &Filter,
    words: &'static dyn Fn(&ui::Ui) -> &Field,
) -> El {
    let ui = ui::get();
    let bar = filter(&ui);
    let mut line = row()
        .w_full()
        .px(12.0)
        .pb(6.0)
        .gap(6.0)
        .items_center()
        .flex_wrap();
    if let Some(menu) = &bar.menu {
        line = line.child(choice(k, app, layer, menu, 180.0, move |index| {
            let ui = ui::get();
            let filter = filter(&ui);
            if let Some(menu) = &filter.menu {
                menu.set_selected(index);
            }
            (filter.changed)();
        }));
    }
    line = line.child(el().grow(1.0).min_w(180.0).child(search_input(
        k,
        app,
        words,
        "Filter by words or #hashtags",
        None,
        || {},
        Some(bar.changed),
    )));
    type Pick = fn(&Filter) -> &Choice;
    let menus: [(Pick, f32); 3] = [
        (|filter| &filter.age, 120.0),
        (|filter| &filter.length, 145.0),
        (|filter| &filter.sort, 140.0),
    ];
    for (pick, width) in menus {
        line = line.child(choice(k, app, layer, pick(bar), width, move |index| {
            let ui = ui::get();
            let filter = filter(&ui);
            pick(filter).set_selected(index);
            (filter.changed)();
        }));
    }
    if !bar.is_clear() {
        line = line.child(icon_button(
            k,
            &glyphs::CLOSE,
            "Show all the videos",
            move |_| filter(&ui::get()).clear(),
        ));
    }
    line
}

/// The channels a video is credited to, each linking to its own page. In the restricted mode, the
/// ones that are not allowed are plain text, as they can't be opened.
pub fn channel_links(k: &Kit, video: &str, channels: &[ChannelRef]) -> El {
    let mut line = row().gap(4.0).max_w_frac(0.6);
    for (index, channel) in channels.iter().enumerate() {
        if index > 0 {
            line = line.child(muted(k, "and"));
        }
        line = line.child(
            if !profile::restricted() || profile::allows_channel(&channel.id) {
                let (video, channel) = (video.to_string(), channel.clone());
                let name = channel.name.clone();
                link(k, &name, move |_| {
                    nav::open_credited_channel(&video, &channel)
                })
            } else {
                label(k, &channel.name)
            }
            .min_w(0.0)
            .shrink()
            .truncate(),
        );
    }
    line
}

/// What a list of videos has besides them.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Extra {
    None,
    /// A button that takes the video out of the suggestions.
    Dismiss,
    /// Who recommends the video, its categories and its hashtags.
    Labels,
}

pub fn video_list(
    k: &Kit,
    key: &'static str,
    count: usize,
    entries: &'static dyn Fn(&ui::Ui) -> &std::cell::RefCell<Vec<Entry>>,
    extra: Extra,
) -> El {
    let kit = k.clone();
    let rows = col()
        .key(format!("{key}-rows"))
        .w_full()
        .growth(GrowthSpec::default())
        .virtual_rows(
            count,
            CARD_HEIGHT,
            move |_: &App, index| {
                entries(&ui::get())
                    .borrow()
                    .get(index)
                    .map(|entry| entry.id.clone())
                    .unwrap_or_default()
                    .into()
            },
            move |app: &App, index| match entries(&ui::get()).borrow().get(index) {
                Some(entry) => card(&kit, app, key, entry, extra),
                None => el(),
            },
        );
    scroller(key, rows)
}

fn card(k: &Kit, app: &App, list: &'static str, entry: &Entry, extra: Extra) -> El {
    let watched = history::is_watched(&entry.id);
    let details = nav::details(entry);
    let details = if watched {
        format!("Watched  ·  {details}")
    } else {
        details
    };
    let mut words = col().grow(1.0).min_w(0.0).gap(2.0);
    words = words.child(
        heading(k, &entry.title)
            .color(if watched {
                k.c.text_muted
            } else {
                k.c.text_base
            })
            .w_full()
            .truncate()
            .help_when_truncated(entry.title.clone()),
    );
    words = words.child(
        row()
            .w_full()
            .gap(8.0)
            .child(channel_links(k, &entry.id, &entry.credited_channels()))
            .child(muted(k, &details).min_w(0.0).shrink().truncate()),
    );
    if extra == Extra::Labels {
        words = words.child(labels(k, &entry.id));
    }

    let (open, play, queue) = (entry.clone(), entry.clone(), entry.clone());
    let pressed = entry.clone();
    let mut line = row()
        .key(entry.id.clone())
        .w_full()
        .px(12.0)
        .py(6.0)
        .gap(12.0)
        .items_center()
        .hover(k.c.hover)
        .cursor(Cursor::Pointer)
        .on_press(move |_: &mut App| nav::open_video(open.clone()))
        .on_secondary_press(move |app: &mut App, point: PointerPress, _: &mut Tx| {
            app.open = Some("card-menu".to_string());
            app.card_menu = Some((list.to_string(), pressed.clone(), point));
        })
        .child(thumbnail(k, &entry.id))
        .child(words)
        .child(icon_button(k, &icons::PLAY, "Play", move |_| {
            nav::play_now(play.clone())
        }))
        .child(icon_button_if(
            k,
            &glyphs::PLUS,
            "Add to queue",
            nav::can_queue(&entry.id),
            move |_| nav::queue_add(queue.clone()),
        ));
    if extra == Extra::Dismiss {
        let id = entry.id.clone();
        line = line.child(icon_button(k, &glyphs::CLOSE, "Dismiss", move |_| {
            nav::dismiss_suggestion(&id)
        }));
    }
    let _ = app;
    line
}

/// Who recommends a video, links to their pages, and its categories and hashtags, links that
/// narrow the recommendations down to it.
fn labels(k: &Kit, id: &str) -> El {
    let (hashtags, categories, by) = social::labels_of(id).unwrap_or_default();
    let mut line = row().w_full().gap(8.0).items_center().min_w(0.0);
    if !by.is_empty() {
        let mut people = row()
            .gap(6.0)
            .px(8.0)
            .radius(999.0)
            .fill(k.c.bg_accent.alpha(0.15));
        for pubkey in by.iter().take(NAMED) {
            let hex = pubkey.to_hex();
            people = people.child(
                link(k, &social::name_of(*pubkey), move |_| {
                    nav::open_person(&hex)
                })
                .font(k.ty.small)
                .help("See what they recommend"),
            );
        }
        if by.len() > NAMED {
            people = people.child(muted(k, &format!("+{}", by.len() - NAMED)).font(k.ty.small));
        }
        line = line.child(people);
    }
    for category in categories {
        let name = category.clone();
        line = line.child(
            link(k, &category, move |_| {
                nav::pick_recommendation_label(&name, false)
            })
            .font(k.ty.small)
            .help("Show only this category"),
        );
    }
    for hashtag in hashtags {
        let name = hashtag.clone();
        line = line.child(
            link(k, &format!("#{hashtag}"), move |_| {
                nav::pick_recommendation_label(&name, true)
            })
            .font(k.ty.small)
            .help("Filter by this hashtag too"),
        );
    }
    line
}

/// The menu of a video in a list, where the right button was pressed.
pub fn card_menu(k: &Kit, app: &App, layer: &mut Layer) {
    let Some((_, entry, point)) = &app.card_menu else {
        return;
    };
    if !app.is_open("card-menu") {
        return;
    }
    let item = |label: &str, icon: &'static Icon, act: fn(Entry)| {
        let entry = entry.clone();
        MenuItem::new(label)
            .icon(icon)
            .on_select(move |app: &mut App| {
                app.open = None;
                act(entry.clone());
            })
    };
    let mut menu = context_menu("card-menu", el(), Some(*point))
        .open(true)
        .on_close(|app: &mut App| app.close("card-menu"))
        .item(item("Play", &icons::PLAY, nav::play_now))
        .item(item("Add to queue", &glyphs::PLUS, nav::queue_add));
    if !entry.url.is_empty() {
        menu = menu.item(if history::is_watched(&entry.id) {
            item("Mark as not watched", &glyphs::MINUS, |entry| {
                nav::mark_unwatched(&entry)
            })
        } else {
            item("Mark as watched", &icons::HISTORY, |entry| {
                nav::mark_watched(&entry)
            })
        });
    }
    menu = menu.item(item("Related", &icons::RELATED, nav::open_related_of));
    if !entry.channel_id.is_empty() {
        let label = if crate::muted::channel_muted(&entry.channel_id) {
            "Unmute channel"
        } else {
            "Mute channel"
        };
        menu = menu.item(item(label, &icons::MUTED, |entry| {
            nav::toggle_channel_muted(&entry)
        }));
    }
    let label = if crate::muted::video_hidden(&entry.id) {
        "Unhide video"
    } else {
        "Hide video"
    };
    menu = menu.item(item(label, &glyphs::EYE_OFF, |entry| {
        nav::toggle_video_hidden(&entry)
    }));
    // Only the one in charge of the profile gets to save.
    if !profile::restricted() && !entry.url.is_empty() {
        for name in ui::get().library.savable.borrow().iter() {
            let (entry, collection) = (entry.clone(), name.clone());
            menu = menu.item(
                MenuItem::new(format!("Save to “{name}”"))
                    .icon(&glyphs::FOLDER)
                    .on_select(move |app: &mut App| {
                        app.open = None;
                        nav::save_video(entry.clone(), collection.clone());
                    }),
            );
        }
    }
    // Videos that are allowed can still be taken out of it while the restricted mode is on.
    let listed = profile::lists_video(&entry.id);
    if !profile::restricted() || listed {
        let label = if listed {
            "Remove from the restricted mode"
        } else {
            "Add to the restricted mode"
        };
        menu = menu.item(item(label, &icons::PEOPLE, nav::toggle_video_allowed));
    }
    menu.build_overlay(k, layer);
}

/// A link to show, with a button to copy it.
pub fn link_row(k: &Kit, address: &str) -> El {
    let copied = address.to_string();
    row()
        .w_full()
        .gap(6.0)
        .items_center()
        .child(
            muted(k, address)
                .selectable(true)
                .truncate()
                .min_w(0.0)
                .shrink(),
        )
        .child(
            IconButton::new(&glyphs::COPY)
                .variant(IconButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .help("Copy the link")
                .on_press(move |_: &mut App| {
                    crate::app::copy(&copied);
                    nav::toast("Link copied");
                })
                .build(k)
                .cursor(Cursor::Pointer),
        )
}
