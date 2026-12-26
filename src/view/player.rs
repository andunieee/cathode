//! The video and what is over it.

use rune::{
    Color, Cursor, Drag, El, Phase, PointerEvent, SurfaceFit, TextStyle, Tx, col, el, icon, row,
    text,
};
use rune_kit::{Checkbox, Kit, Slider, glyphs};

use super::icons;
use super::parts::*;
use crate::app::App;
use crate::cast;
use crate::format;
use crate::nav;
use crate::settings::{self, QUALITIES};
use crate::shortcuts;
use crate::state::{self, CaptionMode};
use crate::ui::{self, Ui};

/// The colour SponsorBlock uses for sponsors.
fn sponsor() -> Color {
    Color::srgb(0x00d400).alpha(0.75)
}

fn bar_fill() -> Color {
    Color::srgb(0x18181b).alpha(0.88)
}

/// The size of the frames shown over the seek bar.
const FRAME: (f32, f32) = (160.0, 90.0);

/// `size` is that of the player, in points. The bar over the video is always dark, so `k` is the
/// dark kit.
pub fn player(k: &Kit, app: &App, layer: &mut Layer, size: (f32, f32), scale: f32) -> El {
    let ui = ui::get();
    ui.player.resize(size.0 * scale, size.1 * scale);
    let shown = ui.player_controls.get() && !ui.shortcuts.get();
    let plain = if ui.popout.get() {
        ui.popout_window.plain.get()
    } else {
        ui.window.plain.get()
    };
    ui.player.set_plain(plain);
    let mut video = el()
        .key("video")
        .absolute(0.0, 0.0)
        .w(size.0)
        .h(size.1)
        .on_press(|_: &mut App| nav::toggle_pause())
        .on_double_press(|_: &mut App| nav::toggle_fullscreen());
    video = if plain {
        video.pixels_fit(ui.player.pixels(), SurfaceFit::Fit)
    } else {
        video.native_surface(ui.player.surface(), SurfaceFit::Fit)
    };
    if !shown && ui.filling() {
        video = video.cursor(Cursor::Hidden);
    }
    let mut player = el()
        .key("player")
        .w(size.0)
        .h(size.1)
        .fill(Color::BLACK)
        .on_pointer_move_local(|_: &mut App, _: PointerEvent, _: &mut Tx| {
            nav::show_player_controls()
        })
        .child(video);

    let status = if ui.player_status.is_visible() {
        Some(ui.player_status.text())
    } else {
        ui.player.cast().map(|(_, name, connected)| {
            if connected {
                format!("Playing on {name}")
            } else {
                format!("Connecting to {name}…")
            }
        })
    };
    if let Some(status) = status {
        player = player.child(
            row()
                .pin(Some(12.0), Some(0.0), Some(12.0), Some(0.0))
                .center()
                .inert()
                .child(
                    text(status)
                        .font(k.ty.ui_medium)
                        .color(Color::WHITE)
                        .wrap()
                        .shrink()
                        .min_w(0.0)
                        .px(12.0)
                        .py(8.0)
                        .radius(k.radius.md)
                        .fill(bar_fill()),
                ),
        );
    }
    if ui.player_message.is_visible() {
        player = player.child(
            row()
                .pin(Some(0.0), Some(12.0), Some(0.0), None)
                .justify_center()
                .inert()
                .child(
                    text(ui.player_message.text())
                        .font(TextStyle {
                            size: 20.0,
                            line_height: 26.0,
                            ..k.ty.ui_medium
                        })
                        .color(Color::WHITE)
                        .text_shadow(0.0, 0.0, 3.0, Color::BLACK),
                ),
        );
    }
    if shown {
        player = player.child(controls(k, app, layer, &ui, size.0));
        if ui.theater.get() {
            player = player.child(
                el().pin(Some(8.0), Some(8.0), None, None)
                    .radius(k.radius.md)
                    .fill(bar_fill())
                    .on_hover_change(|_: &mut App, over, _| {
                        ui::get().player_controls_hover.set(over)
                    })
                    .child(icon_button(
                        k,
                        &icons::UNFULLSCREEN,
                        "Leave theater mode (Shift+F)",
                        |_| nav::leave_theater(),
                    )),
            );
        }
    }
    player
}

fn controls(k: &Kit, app: &App, layer: &mut Layer, ui: &Ui, width: f32) -> El {
    let settings = settings::get();
    let mut bar = col()
        .key("player-controls")
        .pin(Some(8.0), None, Some(8.0), Some(8.0))
        .px(8.0)
        .py(4.0)
        .radius(k.radius.lg)
        .fill(bar_fill())
        .on_press(|_: &mut App| {})
        .on_hover_change(|_: &mut App, over, _| {
            ui::get().player_controls_hover.set(over);
            if !over {
                nav::show_player_controls();
            }
        });
    if !settings.hide_progress_bar {
        bar = bar.child(
            row()
                .w_full()
                .gap(8.0)
                .items_center()
                .child(seek_bar(k, ui, width))
                .child(label(k, &ui.time_label.text())),
        );
    }
    bar.child(buttons(k, app, layer, ui, &settings))
}

fn seek_bar(k: &Kit, ui: &Ui, player: f32) -> El {
    let duration = ui.duration.get();
    let part = |from: f64, to: f64| {
        let (from, to) = (from.clamp(0.0, 1.0) as f32, to.clamp(0.0, 1.0) as f32);
        el().pin_frac(Some(from), None, Some(1.0 - to), None)
            .top_frac(0.0)
            .h_full()
    };
    let mut line = el()
        .pin(Some(0.0), Some(9.0), Some(0.0), None)
        .h(6.0)
        .clip_rounded(3.0)
        .fill(Color::WHITE.alpha(0.25))
        .child(part(0.0, ui.seek.get()).fill(k.c.bg_accent));
    if duration > 0.0 {
        for (start, end) in ui.sponsor_spans.borrow().iter() {
            line = line.child(part(start / duration, end / duration).fill(sponsor()));
        }
        for chapter in ui.chapters.borrow().iter().filter(|c| c.start > 0.0) {
            let at = (chapter.start / duration) as f32;
            line = line.child(
                el().pin_frac(Some(at), None, None, None)
                    .top_frac(0.0)
                    .w(2.0)
                    .h_full()
                    .fill(bar_fill()),
            );
        }
    }
    let mut bar = el()
        .key("seek-bar")
        .grow(1.0)
        .min_w(0.0)
        .h(24.0)
        .cursor(Cursor::Pointer)
        .on_pointer_move_local(|_: &mut App, at: PointerEvent, _: &mut Tx| {
            if at.w > 0.0 {
                ui::get().seek_hover.set(Some(f64::from(at.x / at.w)));
            }
            nav::show_player_controls();
        })
        .on_hover_change(|_: &mut App, over, _| {
            if !over {
                ui::get().seek_hover.set(None);
            }
        })
        .on_drag(|_: &mut App, drag: &mut Drag, _: &mut Tx| {
            let ui = ui::get();
            ui.seeking.set(drag.phase != Phase::Up);
            if drag.w > 0.0 {
                let at = f64::from(drag.x / drag.w).clamp(0.0, 1.0);
                ui.seek_hover.set((drag.phase != Phase::Up).then_some(at));
                if ui.seek.replace(at) != at || drag.phase == Phase::Down {
                    nav::seek(at);
                }
            }
        })
        .child(line)
        .child(
            el().pin_frac(Some(ui.seek.get().clamp(0.0, 1.0) as f32), None, None, None)
                .top_frac(0.25)
                .w(12.0)
                .h(12.0)
                .ml(-6.0)
                .radius(6.0)
                .fill(Color::WHITE)
                .inert(),
        );
    if let Some(at) = ui.seek_hover.get()
        && let Some((words, frame)) = nav::seek_tooltip(at)
    {
        // Kept from going past the sides of the player.
        let bar_width = (player - 130.0).max(FRAME.0);
        let left = (at as f32 * bar_width - FRAME.0 / 2.0).clamp(0.0, bar_width - FRAME.0);
        let mut tip = col()
            .pin(Some(left), None, None, Some(28.0))
            .w(FRAME.0)
            .padding(4.0)
            .gap(4.0)
            .items_center()
            .radius(k.radius.md)
            .fill(bar_fill())
            .inert();
        if let Some(frame) = frame {
            tip = tip.child(
                el().w_full()
                    .h(FRAME.1 - 8.0)
                    .pixels_fit(&frame, SurfaceFit::Fit),
            );
        }
        bar = bar.child(
            tip.child(
                text(words)
                    .font(k.ty.small)
                    .color(Color::WHITE)
                    .wrap()
                    .w_full()
                    .align(rune::Align::Center),
            ),
        );
    }
    bar
}

fn buttons(k: &Kit, app: &App, layer: &mut Layer, ui: &Ui, settings: &settings::Settings) -> El {
    let paused = ui.paused.get();
    let mut line = row()
        .w_full()
        .gap(2.0)
        .items_center()
        .child(icon_button(
            k,
            if paused { &icons::PLAY } else { &icons::PAUSE },
            "Play/Pause (Space)",
            |_| nav::toggle_pause(),
        ))
        .child(icon_button(
            k,
            &icons::STOP,
            "Stop and close the player",
            |_| nav::stop(),
        ));
    if settings.show_speed_button {
        let current = ui.speed.get();
        let options = ui::speed_options(current);
        let labels: Vec<String> = options.iter().map(|speed| format!("{speed}×")).collect();
        let selected = options
            .iter()
            .position(|speed| *speed == current)
            .unwrap_or(0);
        line = line.child(select(
            k,
            app,
            layer,
            "speed",
            &labels,
            selected,
            76.0,
            move |index| ui::select_speed(options[index]),
        ));
    }
    let mut skips = row().grow(1.0).justify_center().min_w(0.0).gap(2.0);
    // They stand in for the progress bar. The sidebar only has room for two.
    if settings.hide_progress_bar {
        for seconds in [-300_i32, -60, -30, -10, 10, 30, 60, 300] {
            let magnitude = seconds.abs();
            if magnitude != 30 && !ui.filling() {
                continue;
            }
            let name = format!(
                "{}{}",
                if seconds < 0 { "−" } else { "+" },
                if magnitude >= 60 {
                    format!("{}min", magnitude / 60)
                } else {
                    format!("{magnitude}s")
                }
            );
            skips = skips.child(styled_button(
                k,
                &name,
                rune_kit::ButtonVariant::Ghost,
                None,
                move |_| nav::skip(seconds.into()),
            ));
        }
    }
    line = line.child(skips).child(volume(k, app, layer, ui));
    if !ui.caption_tracks.borrow().0.is_empty() && !nav::playing_rumble() {
        line = line.child(captions(k, app, layer, ui));
    }
    if settings.show_chapters_button && !ui.chapters.borrow().is_empty() {
        line = line.child(chapters(k, app, layer, ui));
    }
    line = line
        .child(cast_menu(k, app, layer, ui))
        .child(player_settings(k, app, layer, ui, settings));
    if settings.show_theater_button && !ui.popout.get() {
        line = line.child(icon_button(
            k,
            &icons::THEATER,
            "Theater mode (Shift+F)",
            |_| nav::toggle_theater(),
        ));
    }
    if settings.show_fullscreen_button {
        let fullscreen = ui.fullscreen.get();
        line = line.child(icon_button(
            k,
            if fullscreen {
                &icons::UNFULLSCREEN
            } else {
                &icons::FULLSCREEN
            },
            "Fullscreen (F)",
            |_| nav::toggle_fullscreen(),
        ));
    }
    if settings.show_popout_button {
        let popout = ui.popout.get();
        line = line.child(icon_button(
            k,
            if popout {
                &icons::POPIN
            } else {
                &icons::POPOUT
            },
            if popout {
                "Back to the main window"
            } else {
                "Play in a separate window"
            },
            |_| nav::toggle_popout(),
        ));
    }
    line
}

fn volume(k: &Kit, app: &App, layer: &mut Layer, ui: &Ui) -> El {
    let volume = ui.volume.get();
    let muted = ui.muted.get();
    let icon = if muted || volume <= 0.0 {
        &icons::MUTED
    } else if volume < 0.5 {
        &icons::VOLUME_LOW
    } else {
        &icons::VOLUME
    };
    let trigger = icon_button(k, icon, "Volume (0 and 9, M to mute)", |app| {
        app.toggle("volume")
    });
    let content = row()
        .gap(6.0)
        .items_center()
        .child(icon_button(
            k,
            icon,
            if muted { "Unmute (M)" } else { "Mute (M)" },
            |_| nav::toggle_mute(),
        ))
        .child(
            Slider::new("volume-slider", volume as f32)
                .range(0.0..=1.0)
                .step(0.01)
                .width(160.0)
                .on_change(|_: &mut App, value, _| ui::select_volume(value.into()))
                .build(k),
        );
    popover(k, app, layer, "volume", trigger, content)
}

/// One of a few things to pick from in a popover, the picked one marked.
fn option(k: &Kit, name: &str, picked: bool, on_press: impl Fn(&mut App) + 'static) -> El {
    let mark = if picked {
        icon(&glyphs::CHECK, 14.0).color(k.c.icon_base)
    } else {
        el().w(14.0).h(14.0)
    };
    row()
        .w_full()
        .px(8.0)
        .py(5.0)
        .gap(8.0)
        .items_center()
        .radius(k.radius.sm)
        .hover(k.c.hover)
        .cursor(Cursor::Pointer)
        .on_press(on_press)
        .child(mark)
        .child(label(k, name))
}

fn options_list(key: &'static str, rows: Vec<El>) -> El {
    col()
        .key(key)
        .w(260.0)
        .max_h(320.0)
        .scroll(rune::ScrollSpec::default())
        .child(col().w_full().children(rows))
}

fn captions(k: &Kit, app: &App, layer: &mut Layer, ui: &Ui) -> El {
    let trigger = icon_button(k, &icons::CAPTIONS, "Subtitles (C)", |app| {
        app.toggle("captions")
    });
    let tracks = ui.caption_tracks.borrow();
    let mut rows = vec![option(k, "Off", tracks.1.is_none(), |_| {
        nav::pick_caption(0)
    })];
    for (index, track) in tracks.0.iter().enumerate() {
        rows.push(option(
            k,
            &track.label,
            tracks.1 == Some(track.id),
            move |_| nav::pick_caption(index + 1),
        ));
    }
    popover(
        k,
        app,
        layer,
        "captions",
        trigger,
        options_list("captions-list", rows),
    )
}

fn cast_menu(k: &Kit, app: &App, layer: &mut Layer, ui: &Ui) -> El {
    let trigger = icon_button(k, &icons::CAST, "Play on a Chromecast", |app| {
        cast::discover();
        app.toggle("cast");
    });
    let current = ui.player.cast().map(|(_, name, _)| name);
    let mut rows = vec![option(k, "This computer", current.is_none(), |app| {
        app.close("cast");
        nav::stop_casting();
    })];
    let devices = cast::devices();
    if devices.is_empty() {
        rows.push(muted(k, "Looking for Chromecasts…").px(8.0).py(5.0));
    }
    for device in devices {
        let picked = current.as_deref() == Some(&device.name);
        let name = device.name.clone();
        rows.push(option(k, &name, picked, move |app| {
            app.close("cast");
            if !picked {
                nav::cast_to(&device);
            }
        }));
    }
    popover(
        k,
        app,
        layer,
        "cast",
        trigger,
        options_list("cast-list", rows),
    )
}

fn chapters(k: &Kit, app: &App, layer: &mut Layer, ui: &Ui) -> El {
    let trigger = icon_button(k, &icons::LIST, "Chapters (Page Up and Page Down)", |app| {
        app.toggle("chapters")
    });
    let rows = ui
        .chapters
        .borrow()
        .iter()
        .enumerate()
        .map(|(index, chapter)| {
            ListRow::new(format!("player-chapter-{index}"), &chapter.title)
                .subtitle(&format::duration(chapter.start))
                .pressable(k, move |app| {
                    app.open = None;
                    nav::player_chapter(index);
                })
                .py(4.0)
        })
        .collect();
    popover(
        k,
        app,
        layer,
        "chapters",
        trigger,
        options_list("chapters-list", rows),
    )
}

fn player_settings(
    k: &Kit,
    app: &App,
    layer: &mut Layer,
    ui: &Ui,
    settings: &settings::Settings,
) -> El {
    let trigger = icon_button(k, &icons::SETTINGS, "Settings", |app| {
        app.toggle("player-settings")
    });
    let hidden = settings.hide_progress_bar;
    let mut rows = vec![
        Checkbox::new(!hidden)
            .label("Show the progress bar")
            .on_toggle(move |_: &mut App| nav::set_progress_bar(hidden))
            .build(k)
            .cursor(Cursor::Pointer)
            .px(8.0)
            .py(5.0),
        line(k).my(4.0),
    ];
    let mode = state::get().caption_mode;
    // Rumble videos have no subtitles.
    let modes: &[CaptionMode] = if nav::playing_rumble() {
        &[]
    } else if settings::language().is_some() {
        &[
            CaptionMode::Off,
            CaptionMode::Original,
            CaptionMode::Default,
        ]
    } else {
        &[CaptionMode::Off, CaptionMode::Original]
    };
    for &other in modes {
        rows.push(option(
            k,
            &nav::caption_mode_label(other),
            mode == other,
            move |_| nav::set_caption_mode(other),
        ));
    }
    if !modes.is_empty() {
        rows.push(line(k).my(4.0));
    }
    rows.push(heading(k, "Download size").px(8.0).py(4.0));
    let size = nav::playing_size();
    for (height, name) in QUALITIES {
        rows.push(option(k, name, size == height, move |_| {
            nav::set_size(height)
        }));
    }
    if ui.size_status.is_visible() {
        rows.push(muted(k, &ui.size_status.text()).px(8.0).py(4.0));
    }
    popover(
        k,
        app,
        layer,
        "player-settings",
        trigger,
        options_list("player-settings-list", rows),
    )
}

/// The list of keyboard shortcuts, in the middle of the window.
pub fn shortcut_list(k: &Kit) -> El {
    let mut list = col().gap(4.0);
    for (group, keys) in shortcuts::GROUPS {
        list = list.child(
            text(group.to_string())
                .font(k.ty.ui_medium)
                .color(Color::WHITE.alpha(0.65))
                .pt(8.0),
        );
        for (names, action) in *keys {
            list = list.child(
                row()
                    .gap(16.0)
                    .items_center()
                    .child(
                        row().w(110.0).child(
                            text(names.to_string())
                                .font(k.ty.mono)
                                .color(Color::WHITE)
                                .px(6.0)
                                .py(1.0)
                                .radius(4.0)
                                .fill(Color::WHITE.alpha(0.14)),
                        ),
                    )
                    .child(
                        text(action.to_string())
                            .font(k.ty.ui)
                            .color(Color::WHITE.alpha(0.92)),
                    ),
            );
        }
    }
    row()
        .key("shortcuts")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .center()
        .inert()
        .child(
            col()
                .key("shortcuts-list")
                .max_h_frac(0.95)
                .padding(16.0)
                .radius(12.0)
                .fill(Color::BLACK.alpha(0.85))
                .scroll(rune::ScrollSpec::default())
                .child(list),
        )
}
