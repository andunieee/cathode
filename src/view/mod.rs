//! Draws what is in `ui`.

mod icons;
mod pages;
mod parts;
mod player;
mod settings;
mod sidebars;

use std::time::Duration;

use rune::{
    CloseResponse, Color, Cx, El, Key, KeyEvent, PointerButton, SharedWindowSpec, Tx, WindowEvent,
    col, el, row,
};
use rune_kit::{Button, ButtonVariant, Kit, Toast, ToastRegion, glyphs};

use crate::app::{self, App};
use crate::controls;
use crate::dialog;
use crate::library;
use crate::nav;
use crate::profile;
use crate::settings::{self as preferences, Style};
use crate::ui::{self, Ui};
use parts::*;

/// The narrowest header the menus of the search still fit in.
const SEARCH_MENUS_WIDTH: f32 = 680.0;

/// Takes the size and the fullscreen state of a window, and tells about a change of the latter.
fn watch(window: &ui::Window, cx: &Cx<App>) -> (f32, f32) {
    let size = cx.window_size();
    window.size.set(size);
    // Elsewhere Rune gets a software GPU once there is a video to show.
    window
        .plain
        .set(cfg!(target_os = "linux") && cx.renderer_kind().is_cpu());
    let fullscreen = cx.is_full_screen();
    if window.fullscreen.replace(fullscreen) != fullscreen {
        app::after(Duration::ZERO, nav::fullscreen_changed);
    }
    size
}

pub fn main(app: &App, cx: &mut Cx<App>) -> El {
    let ui = ui::get();
    let k = &Kit::neutral(match preferences::get().style {
        Style::System => cx.system_dark(),
        Style::Light => false,
        Style::Dark => true,
    });
    let dark = &Kit::neutral(true);
    let size = watch(&ui.window, cx);
    // The video thread needs it before there is a player.
    if !ui.popout.get() {
        ui.player.set_plain(ui.window.plain.get());
    }
    let mut layer = Layer::new();

    let playing_here = ui.player_frame.is_visible() && !ui.popout.get();
    let body = if ui.immersive() && playing_here {
        player::player(dark, app, &mut layer, size, ui.window.scale.get())
    } else {
        window(k, dark, app, &mut layer, &ui, size, ui.window.scale.get())
    };
    overlays(k, app, &mut layer, &ui);
    if ui.shortcuts.get() && !ui.popout.get() {
        layer.push(player::shortcut_list(dark));
    }
    rune_kit::root(body.fill(k.c.page), layer)
}

fn window(
    k: &Kit,
    dark: &Kit,
    app: &App,
    layer: &mut Layer,
    ui: &Ui,
    size: (f32, f32),
    scale: f32,
) -> El {
    let (floating, width) = sidebars::queue_size(size.0);
    let library = ui.subs_toggle.is_active() && !profile::restricted();
    let queue = ui.queue_toggle.is_active();
    let mut room = size.0;
    if library {
        room -= sidebars::LIBRARY_WIDTH;
    }
    if queue && !floating {
        room -= width;
    }
    let mut middle = col()
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .child(header(k, app, layer, ui, room));
    if ui.setup_banner.is_visible() {
        middle = middle.child(banner(k, ui));
    }
    middle = middle.child(pages::page(k, app, layer));

    let mut content = row().w(size.0).h(size.1);
    if library {
        content = content.child(sidebars::library(k, app, layer));
    }
    content = content.child(middle);
    if queue && floating {
        content = content.child(
            el().key("queue-shield")
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .fill(k.c.scrim)
                .on_press(|_: &mut App| nav::toggle_queue_sidebar()),
        );
    }
    if queue {
        let player = (ui.player_frame.is_visible() && !ui.popout.get()).then(|| {
            let inside = width - 7.0;
            let height = (inside * 9.0 / 16.0).round();
            player::player(dark, app, layer, (inside, height), scale)
        });
        let queue = sidebars::queue(k, player, floating, width, size.0);
        content = content.child(if floating {
            queue
                .pin(None, Some(0.0), Some(0.0), Some(0.0))
                .on_press(|_: &mut App| {})
        } else {
            queue
        });
    }
    content
}

fn banner(k: &Kit, ui: &Ui) -> El {
    let banner = row()
        .w_full()
        .px(12.0)
        .py(6.0)
        .gap(12.0)
        .items_center()
        .justify_center()
        .fill(k.c.layer_02)
        .child(label(k, &ui.setup_banner.text()).wrap().min_w(0.0).shrink());
    if ui.setup_banner.is_active() {
        banner.child(button(k, "Dismiss", |_| {
            ui::get().setup_banner.set_visible(false)
        }))
    } else {
        banner
    }
}

fn header(k: &Kit, app: &App, layer: &mut Layer, ui: &Ui, width: f32) -> El {
    let restricted = profile::restricted();
    let mut left = row()
        .gap(2.0)
        .items_center()
        .child(icon_button_if(
            k,
            &icons::BACK,
            "Back (Alt+Left)",
            ui.back.is_sensitive(),
            |_| nav::back(),
        ))
        .child(icon_button_if(
            k,
            &icons::FORWARD,
            "Forward (Alt+Right)",
            ui.forward.is_sensitive(),
            |_| nav::forward(),
        ))
        .child(icon_button(k, &icons::HOME, "Home", |_| nav::open_home()));
    if !restricted {
        left = left.child(icon_button(
            k,
            &icons::LIBRARY,
            "Subscriptions and collections",
            |_| nav::toggle_library_sidebar(),
        ));
    }
    if crate::settings::get().show_restricted_controls {
        left = left.child(icon_button(
            k,
            &icons::PEOPLE,
            if restricted {
                "Turn off the restricted mode"
            } else {
                "Turn on the restricted mode"
            },
            |_| controls::toggle_profile(),
        ));
    }

    let mut search = row().w_full().max_w(640.0).gap(6.0).items_center();
    if restricted {
        search = search.child(el().grow(1.0).min_w(0.0).child(search_input(
            k,
            app,
            &|ui| &ui.allowed_entry,
            "Search the allowed videos",
            None,
            || nav::search_allowed(&ui::get().allowed_entry.text()),
            None,
        )));
    } else {
        search = search.child(el().grow(1.0).min_w(0.0).child(search_input(
            k,
            app,
            &|ui| &ui.search_entry,
            "Search YouTube",
            None,
            nav::search_typed,
            None,
        )));
        if width > SEARCH_MENUS_WIDTH {
            search = search
                .child(choice(k, app, layer, &ui.sort, 125.0, |index| {
                    ui::get().sort.set_selected(index);
                    search_again();
                }))
                .child(choice(k, app, layer, &ui.filter, 145.0, |index| {
                    ui::get().filter.set_selected(index);
                    search_again();
                }));
        }
    }

    let mut right = row()
        .gap(2.0)
        .items_center()
        .child(icon_button(k, &icons::HISTORY, "History", |_| {
            nav::open_history()
        }))
        .child(icon_button(
            k,
            &icons::DOWNLOAD,
            "Downloaded videos",
            |_| nav::open_cache(),
        ))
        .child(icon_button(k, &icons::QUEUE, "Queue", |_| {
            nav::toggle_queue_sidebar()
        }));
    if !restricted {
        right = right.child(icon_button(k, &icons::SETTINGS, "Settings", |_| {
            nav::open_settings()
        }));
    }
    row()
        .w_full()
        .h(48.0)
        .px(8.0)
        .gap(12.0)
        .items_center()
        .fill(k.c.bg_deep)
        .child(left)
        .child(row().grow(1.0).min_w(0.0).justify_center().child(search))
        .child(right)
}

/// Searches again with another order or filter, if there is something to search for.
fn search_again() {
    if !ui::get().search_entry.text().trim().is_empty() {
        nav::search_typed();
    }
}

fn overlays(k: &Kit, app: &App, layer: &mut Layer, ui: &Ui) {
    card_menu(k, app, layer);
    if ui.pairing.get() {
        settings::pairing(k, layer);
    }
    if let Some(question) = dialog::shown() {
        ask(k, app, layer, &question);
    }
    let toasts = ui.toasts.borrow();
    if !toasts.is_empty() {
        let mut region = ToastRegion::new().pin(Some(16.0), None, None, Some(88.0));
        for (id, message) in toasts.iter() {
            let id = *id;
            region = region.toast(
                Toast::new(format!("toast-{id}"), message)
                    .wrap_title(true)
                    .on_close(move |_: &mut App| nav::dismiss_toast(id))
                    .build(k),
            );
        }
        layer.push(region.build(k));
    }
}

fn ask(k: &Kit, app: &App, layer: &mut Layer, question: &dialog::Dialog) {
    let mut content = col().w_full().px(16.0).pb(12.0).gap(8.0);
    for (index, input) in question.inputs.iter().enumerate() {
        let key = dialog::input_key(index);
        let edited = key.clone();
        let mut field = rune_kit::TextInput::new(app.field(&key))
            .label(input.placeholder.clone())
            .placeholder(input.placeholder.clone())
            .width(None)
            .on_edit(move |app: &mut App| app.field_mut(&edited))
            .on_submit(|app: &mut App, _: &mut Tx| dialog::confirm(app));
        if input.secret {
            field = field.secure();
        }
        if index == 0 {
            field = field.autofocus();
        }
        content = content.child(col().key(key).w_full().child(field.build(k)));
    }
    if question.asks_folder {
        let picked = question.folder.borrow();
        let name = match &*picked {
            Some(folder) => folder.display().to_string(),
            None => "The default folder".to_string(),
        };
        content = content.child(
            row()
                .w_full()
                .gap(8.0)
                .items_center()
                .child(muted(k, &name).grow(1.0).min_w(0.0).truncate_head())
                .child(styled_button(
                    k,
                    "Pick a folder…",
                    ButtonVariant::Neutral,
                    Some(&glyphs::FOLDER),
                    |_| {
                        library::pick_folder("Folder of the collection", |folder| {
                            if let Some(question) = dialog::shown() {
                                *question.folder.borrow_mut() = Some(folder);
                            }
                        })
                    },
                )),
        );
    }
    let footer = row()
        .w_full()
        .gap(8.0)
        .justify_end()
        .child(button(k, "Cancel", |_| dialog::cancel()))
        .child(
            Button::new(question.confirm.clone())
                .variant(if question.dangerous {
                    ButtonVariant::Danger
                } else {
                    ButtonVariant::Contrast
                })
                .on_press(dialog::confirm)
                .build(k),
        );
    let mut asked = rune_kit::Dialog::new("question", question.heading.clone())
        .width(420.0)
        .fit()
        .open(true)
        .on_close(|_: &mut App| dialog::cancel())
        .footer(footer);
    if !question.body.is_empty() {
        asked = asked.description(question.body.clone());
    }
    if !question.inputs.is_empty() || question.asks_folder {
        asked = asked.child(content);
    }
    asked.build(k, layer);
}

// The window of the video

pub fn open_popout() {
    app::later(|_, tx| {
        tx.open_shared_window(
            SharedWindowSpec::new(ui::POPOUT, "Cathode", (960.0, 540.0), popout)
                .min_size((360.0, 200.0))
                .poll(app::poll_popout)
                .on_key_capture(key)
                .on_close(|_: &mut App, _: &mut Tx| nav::popout_closed()),
        );
    });
}

pub fn close_popout() {
    app::later_popout(|_, tx| tx.close_window());
}

fn popout(app: &App, cx: &mut Cx<App>) -> El {
    let ui = ui::get();
    let dark = &Kit::neutral(true);
    let size = watch(&ui.popout_window, cx);
    let mut layer = Layer::new();
    let body = if ui.popout.get() {
        let scale = ui.popout_window.scale.get();
        player::player(dark, app, &mut layer, size, scale)
    } else {
        el().fill(Color::BLACK)
    };
    if ui.shortcuts.get() {
        layer.push(player::shortcut_list(dark));
    }
    rune_kit::root(body, layer)
}

// Keys and mouse buttons

pub fn window_event(_: &mut App, event: &WindowEvent, _: &mut Tx) -> bool {
    match event {
        WindowEvent::PointerButton {
            button: PointerButton::Back,
            pressed: true,
            ..
        } => nav::back(),
        WindowEvent::PointerButton {
            button: PointerButton::Forward,
            pressed: true,
            ..
        } => nav::forward(),
        _ => return false,
    }
    true
}

pub fn key(app: &mut App, event: &KeyEvent, tx: &mut Tx) -> bool {
    match &event.key {
        Key::Left if event.mods.alt => nav::back(),
        Key::Right if event.mods.alt => nav::forward(),
        Key::BrowserBack => nav::back(),
        Key::BrowserForward => nav::forward(),
        // What is open over the window closes first.
        _ if app.open.is_some() || dialog::shown().is_some() || ui::get().pairing.get() => {
            return false;
        }
        Key::Escape => return nav::escape(),
        _ if event.mods.alt || event.mods.ctrl || event.mods.cmd || tx.text_focused() => {
            return false;
        }
        key => return player_key(key, event.mods.shift),
    }
    true
}

fn player_key(key: &Key, shift: bool) -> bool {
    let ui = ui::get();
    if !ui.player_frame.is_visible() {
        return false;
    }
    // While the video downloads it can only be paused or fill the window.
    let loaded = ui.player.id().is_some();
    if let Key::Text(typed) = key {
        match typed.as_str() {
            "F" => nav::toggle_theater(),
            "f" if shift => nav::toggle_theater(),
            "f" => nav::toggle_fullscreen(),
            " " | "p" | "P" => nav::toggle_pause(),
            _ if !loaded => return false,
            "?" => nav::toggle_shortcuts(),
            "m" | "M" => nav::toggle_mute(),
            "c" | "C" => nav::toggle_captions(),
            "0" | "*" => nav::change_volume(0.02),
            "9" | "/" => nav::change_volume(-0.02),
            "]" => nav::step_speed(1),
            "[" => nav::step_speed(-1),
            ">" => nav::queue_step(1),
            "." => nav::step_frame(true),
            "<" => nav::queue_step(-1),
            "," => nav::step_frame(false),
            _ => return false,
        }
        return true;
    }
    if !loaded {
        return false;
    }
    match key {
        Key::Backspace => nav::reset_speed(),
        Key::PageUp => nav::step_chapter(1),
        Key::PageDown => nav::step_chapter(-1),
        Key::Left => nav::skip(if shift { -1.0 } else { -5.0 }),
        Key::Right => nav::skip(if shift { 1.0 } else { 5.0 }),
        Key::Down => nav::skip(-60.0),
        Key::Up => nav::skip(60.0),
        _ => return false,
    }
    true
}

pub fn closing(_: &mut App, _: &mut Tx) -> CloseResponse {
    wind_down();
    CloseResponse::Close
}

fn wind_down() {
    nav::save_session();
    ui::get().player.shut_down();
    crate::media::unshare();
    crate::jellyfin::stop();
}

#[cfg(unix)]
pub fn quit() {
    wind_down();
    app::later(|_, tx| tx.quit());
}
