//! The library on the left of the window, and the queue on its right.

use rune::{Cursor, Drag, El, Phase, Tx, col, el, icon, row};
use rune_kit::{ButtonVariant, Kit, Menu, MenuItem, glyphs};

use super::icons;
use super::parts::*;
use crate::app::App;
use crate::history;
use crate::library;
use crate::nav;
use crate::profile;
use crate::settings;
use crate::ui::{self, QueueRow};

pub const LIBRARY_WIDTH: f32 = 260.0;
/// The queue sidebar's width when the window is small.
pub const QUEUE_MIN_WIDTH: f32 = 360.0;
/// How much of the window the queue sidebar can be dragged to take.
const QUEUE_MAX_FRACTION: f32 = 0.9;
/// What the page is left with, at the least, next to the queue.
const PAGE_MIN_WIDTH: f32 = 480.0;

/// Whether the queue floats over the page, and how wide it is.
pub fn queue_size(window: f32) -> (bool, f32) {
    let ui = ui::get();
    let library = if ui.subs_toggle.is_active() {
        LIBRARY_WIDTH
    } else {
        0.0
    };
    let room = window - library - PAGE_MIN_WIDTH;
    let floating = room < QUEUE_MIN_WIDTH;
    let fraction = ui.queue_fractions.get()[floating as usize];
    let most = if floating {
        window * QUEUE_MAX_FRACTION
    } else {
        room
    };
    let width = (window * fraction).clamp(QUEUE_MIN_WIDTH, most.max(QUEUE_MIN_WIDTH));
    (floating, width.min(window))
}

fn sidebar_header(k: &Kit, name: &str) -> El {
    row()
        .w_full()
        .h(44.0)
        .px(12.0)
        .items_center()
        .child(heading(k, name).grow(1.0))
}

pub fn library(k: &Kit, app: &App, layer: &mut Layer) -> El {
    let ui = ui::get();
    let mut content = col()
        .w_full()
        .pb(12.0)
        .child(heading(k, "Subscriptions").px(12.0).py(6.0));
    let subscriptions = ui.subscriptions.borrow();
    if subscriptions.is_empty() {
        content = content.child(empty(k, "No subscriptions yet."));
    }
    for subscription in subscriptions.iter() {
        let (id, name) = (subscription.id.clone(), subscription.name.clone());
        let removed = id.clone();
        content = content.child(
            ListRow::new(format!("subscription-{id}"), &name)
                .single_line()
                .before(avatar(k, &id, &name, 28.0))
                .after(
                    icon_button(k, &glyphs::CLOSE, "Unsubscribe", move |_| {
                        nav::unsubscribe(&removed)
                    })
                    .group_opacity(0.0, 1.0),
                )
                .pressable(k, move |_| nav::open_channel(&id, &name))
                .py(3.0)
                .hover_group(),
        );
    }

    let add = Menu::new("collections-menu")
        .trigger(icon_button(
            k,
            &glyphs::PLUS,
            "New collection or import a folder",
            |app| app.toggle("collections-menu"),
        ))
        .open(app.is_open("collections-menu"))
        .on_close(|app: &mut App| app.close("collections-menu"))
        .item(MenuItem::new("New collection…").on_select(|app: &mut App| {
            app.open = None;
            library::new_collection();
        }))
        .item(
            MenuItem::new("Import a folder…").on_select(|app: &mut App| {
                app.open = None;
                library::import_folder();
            }),
        )
        .build(k, layer);
    content = content.child(
        row()
            .w_full()
            .pl(12.0)
            .pr(12.0)
            .pt(12.0)
            .items_center()
            .child(heading(k, "Collections").grow(1.0))
            .child(add),
    );
    let counts = ui.library.counts.borrow();
    if counts.is_empty() {
        content = content.child(empty(k, "No collections yet."));
    }
    for (name, count) in counts.iter() {
        let (opened, forgotten) = (name.clone(), name.clone());
        content = content.child(
            ListRow::new(format!("collection-{name}"), name)
                .single_line()
                .subtitle(&library::videos(*count))
                .before(icon(&glyphs::FOLDER, 16.0).color(k.c.icon_base))
                .after(
                    icon_button(k, &glyphs::CLOSE, "Forget this collection", move |_| {
                        library::confirm_forget(&forgotten)
                    })
                    .group_opacity(0.0, 1.0),
                )
                .pressable(k, move |_| nav::open_collection(&opened))
                .py(3.0)
                .hover_group(),
        );
    }

    if settings::get().show_social {
        content = content.child(heading(k, "Recommenders").px(12.0).pt(12.0).pb(6.0));
        let following = ui.following.borrow();
        if following.is_empty() {
            content = content.child(empty(k, "Nobody followed yet."));
        }
        for person in following.iter() {
            let pubkey = person.pubkey.clone();
            content = content.child(
                ListRow::new(format!("person-{pubkey}"), &person.name)
                    .single_line()
                    .before(avatar(k, &pubkey, &person.name, 28.0))
                    .pressable(k, move |_| nav::open_person(&pubkey))
                    .py(3.0)
                    .help(person.npub.clone()),
            );
        }
    }

    row()
        .key("library")
        .w(LIBRARY_WIDTH)
        .h_full()
        .fill(k.c.bg_deep)
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .h_full()
                .child(sidebar_header(k, "Library"))
                .child(
                    col()
                        .key("library-scroll")
                        .w_full()
                        .grow(1.0)
                        .min_h(0.0)
                        .scroll(rune::ScrollSpec::default())
                        .child(content),
                ),
        )
        .child(el().w(1.0).h_full().fill(k.c.border_muted))
}

pub fn queue(k: &Kit, player: Option<El>, floating: bool, width: f32, window: f32) -> El {
    let ui = ui::get();
    let clearing = ui.clearing_queue.get();
    let locked = profile::ultra_strict();
    let header = sidebar_header(k, "Queue").child(
        rune_kit::Button::new(if clearing {
            "Confirm clearing the queue?"
        } else {
            "Clear queue"
        })
        .variant(if clearing {
            ButtonVariant::Danger
        } else {
            ButtonVariant::Ghost
        })
        .disabled(locked)
        .on_press(|_: &mut App| nav::clear_queue())
        .build(k)
        .cursor(Cursor::Pointer),
    );
    let playing = nav::playing_id();
    let rows = ui.queue.borrow();
    let mut list = col().w_full().px(6.0).pb(6.0).gap(2.0);
    if rows.is_empty() {
        list = list.child(empty(k, "The queue is empty"));
    }
    for item in rows.iter() {
        let current = playing.as_deref() == Some(&item.entry.id);
        list = list.child(queue_row(k, item, current, locked));
    }
    let mut content = col().grow(1.0).min_w(0.0).h_full().child(header).child(
        col()
            .key("queue-scroll")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .scroll(rune::ScrollSpec::default())
            .child(list),
    );
    if let Some(player) = player {
        content = content.child(player.w_full().h(((width - 7.0) * 9.0 / 16.0).round()));
    }

    // Dragging the edge sets the sidebar's share of the window, so it scales with it, separately
    // for when it is docked and when it floats.
    let handle = el()
        .key("queue-handle")
        .w(6.0)
        .h_full()
        .cursor(Cursor::ResizeEw)
        .on_drag(
            move |app: &mut App, drag: &mut Drag, _: &mut Tx| match drag.phase {
                Phase::Down => app.resize_from = width,
                Phase::Move => {
                    let mut both = ui::get().queue_fractions.get();
                    both[floating as usize] = ((app.resize_from - drag.dx) / window)
                        .clamp(QUEUE_MIN_WIDTH / window, QUEUE_MAX_FRACTION);
                    ui::get().queue_fractions.set(both);
                }
                Phase::Up => nav::remember_queue_width(),
            },
        );
    row()
        .key("queue")
        .w(width)
        .h_full()
        .fill(k.c.bg_deep)
        .child(el().w(1.0).h_full().fill(k.c.border_muted))
        .child(handle)
        .child(content)
}

fn queue_row(k: &Kit, item: &QueueRow, playing: bool, locked: bool) -> El {
    let entry = &item.entry;
    let (play, opened, removed) = (entry.clone(), entry.clone(), entry.id.clone());
    let mut line = ListRow::new(entry.id.clone(), &entry.title)
        .subtitle(&item.status)
        .dimmed(!playing && history::is_watched(&entry.id))
        .before(icon_button_if(
            k,
            &icons::PLAY,
            "Play",
            !playing && !locked && nav::video_allowed(entry),
            move |_| nav::play(play.clone()),
        ));
    if !locked {
        line = line.after(icon_button(
            k,
            &glyphs::CLOSE,
            if playing {
                "Stop and remove from the queue"
            } else {
                "Remove from the queue"
            },
            move |_| nav::queue_remove(&removed),
        ));
    }
    let line = line
        .pressable(k, move |_| nav::open_video(opened.clone()))
        .px(6.0)
        .radius(k.radius.md)
        .help(entry.title.clone());
    let line = if playing {
        line.fill(k.c.bg_accent.alpha(0.25))
    } else {
        line
    };
    if locked {
        return line;
    }
    // Dragging a row onto another one moves it to that place.
    let onto = entry.id.clone();
    line.drag_payload(entry.id.clone()).on_payload_drop_as(
        move |_: &mut App, dragged: &String, _, _: &mut Tx| nav::queue_move(dragged, &onto),
    )
}
