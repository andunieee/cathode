//! The pages in the middle of the window.

use rune::{Cursor, El, col, el, icon, row};
use rune_kit::{Button, ButtonVariant, Checkbox, Kit, Menu, MenuItem, SegmentedControl, glyphs};

use super::icons;
use super::parts::*;
use crate::app::{self, App};
use crate::collections;
use crate::controls;
use crate::fetch::Entry;
use crate::flipflop;
use crate::format;
use crate::library;
use crate::nav;
use crate::profile::{self, ChannelRef, PlaylistRef};
use crate::ui::{self, Fact, Ui};

pub fn page(k: &Kit, app: &App, layer: &mut Layer) -> El {
    let ui = ui::get();
    let page = match ui.stack.shown() {
        "settings" => super::settings::page(k, app, layer),
        "results" => results(k, app, layer, &ui),
        "video" => video(k, app, layer, &ui),
        "cache" => cache(k, &ui),
        "history" => history(k, &ui),
        "collection" => collection(k, &ui),
        _ => home(k, app, layer, &ui),
    };
    page.w_full().grow(1.0).min_h(0.0)
}

fn home(k: &Kit, app: &App, layer: &mut Layer, ui: &Ui) -> El {
    match ui.controls.home.shown() {
        "feed" => feed(k, app, layer, ui),
        "restricted" => scroller("scroll-home", clamp(CLAMP, allowed(k, false)).padding(18.0)),
        _ => col()
            .center()
            .gap(12.0)
            .child(icon(&glyphs::SEARCH, 64.0).color(k.c.icon_muted))
            .child(heading(k, "Search YouTube").font(title(k))),
    }
}

fn feed(k: &Kit, app: &App, layer: &mut Layer, ui: &Ui) -> El {
    let tabs = nav::feed_tabs();
    let shown = ui.feed_tabs.shown();
    let mut bar = row()
        .w_full()
        .px(12.0)
        .pt(12.0)
        .pb(6.0)
        .gap(12.0)
        .items_center();
    if tabs.len() > 1 {
        let labels: Vec<&str> = tabs.iter().map(|(_, label)| *label).collect();
        let selected = tabs.iter().position(|(name, _)| *name == shown);
        bar = bar.child(
            SegmentedControl::new(&labels, selected)
                .key("feed-tabs")
                .fit()
                .on_pick(move |_: &mut App, index, _| {
                    ui::get().feed_tabs.show(tabs[index].0);
                    nav::feed_tab_changed();
                })
                .build(k),
        );
    }
    bar = bar.child(
        muted(k, &ui.feed_status.text())
            .grow(1.0)
            .min_w(0.0)
            .truncate()
            .help_when_truncated(ui.feed_status.text()),
    );
    if ui.feed_refresh.is_visible() {
        bar = bar.child(icon_button(
            k,
            &icons::REFRESH,
            "Check for new videos",
            |_| nav::refresh_feed(),
        ));
    }
    let page = col().child(bar);
    match shown {
        "suggestions" => page.child(video_list(
            k,
            "scroll-suggestions",
            ui.suggestions_store.borrow().len(),
            &|ui| &ui.suggestions_store,
            Extra::Dismiss,
        )),
        "recommendations" => page
            .child(filter_bar(
                k,
                app,
                layer,
                &|ui| &ui.recommendation_filter,
                &|ui| &ui.recommendation_filter.words,
            ))
            .child(video_list(
                k,
                "scroll-recommendations",
                ui.recommendations_store.borrow().len(),
                &|ui| &ui.recommendations_store,
                Extra::Labels,
            )),
        _ => page.child(video_list(
            k,
            "scroll-latest",
            ui.feed_store.borrow().len(),
            &|ui| &ui.feed_store,
            Extra::None,
        )),
    }
}

// What the restricted mode allows

/// The lists of what is allowed, which the settings can take things out of.
pub fn allowed(k: &Kit, settings: bool) -> El {
    let profile = profile::read(|profile| profile.clone());
    let sections = [
        (
            "Channels",
            profile
                .channels
                .iter()
                .map(|channel| channel_row(k, channel, settings))
                .collect::<Vec<_>>(),
        ),
        (
            "Playlists",
            profile
                .playlists
                .iter()
                .map(|playlist| playlist_row(k, playlist, settings))
                .collect(),
        ),
        (
            "Collections",
            // Collections that are gone are not worth showing.
            profile
                .collections
                .iter()
                .filter(|name| collections::exists(name))
                .map(|name| collection_row(k, name, settings))
                .collect(),
        ),
        (
            "Videos",
            profile
                .videos
                .iter()
                .map(|entry| allowed_video_row(k, entry, settings))
                .collect(),
        ),
    ];
    let mut page = col().w_full().gap(18.0);
    if !settings && sections.iter().all(|(_, rows)| rows.is_empty()) {
        return page.child(empty(k, "Nothing is allowed in restricted mode yet"));
    }
    for (name, rows) in sections {
        if !rows.is_empty() {
            page = page.child(
                col()
                    .w_full()
                    .gap(6.0)
                    .child(heading(k, name))
                    .child(boxed_list(k, rows)),
            );
        }
    }
    page
}

fn remove_allowed(k: &Kit, on_press: impl Fn(&mut App) + 'static) -> El {
    icon_button(k, &icons::TRASH, "Remove from restricted mode", on_press)
}

fn channel_row(k: &Kit, channel: &ChannelRef, removable: bool) -> El {
    let mut row = ListRow::new(format!("allowed-{}", channel.id), &channel.name)
        .subtitle("Channel")
        .before(avatar(k, &channel.id, &channel.name, 32.0));
    if removable {
        let id = channel.id.clone();
        row = row.after(remove_allowed(k, move |_| {
            controls::remove(|p| p.channels.retain(|c| c.id != id))
        }));
    }
    let channel = channel.clone();
    row.pressable(k, move |_| nav::open_channel(&channel.id, &channel.name))
}

fn playlist_row(k: &Kit, playlist: &PlaylistRef, removable: bool) -> El {
    let mut row = ListRow::new(format!("allowed-{}", playlist.id), &playlist.title)
        .subtitle("Playlist")
        .before(icon(&icons::LIST, 16.0).color(k.c.icon_base));
    if removable {
        let id = playlist.id.clone();
        row = row.after(remove_allowed(k, move |_| {
            controls::remove(|p| p.playlists.retain(|p| p.id != id))
        }));
    }
    let playlist = playlist.clone();
    row.pressable(k, move |_| {
        nav::open_playlist(&playlist.id, &playlist.title)
    })
}

fn collection_row(k: &Kit, name: &str, removable: bool) -> El {
    let count = ui::get()
        .library
        .counts
        .borrow()
        .iter()
        .find(|(other, _)| other == name)
        .map_or(0, |(_, count)| *count);
    let mut row = ListRow::new(format!("allowed-{name}"), name)
        .subtitle(&format!("Collection · {count} videos"))
        .before(icon(&glyphs::FOLDER, 16.0).color(k.c.icon_base));
    let name = name.to_string();
    if removable {
        let name = name.clone();
        row = row.after(remove_allowed(k, move |_| {
            controls::remove(|p| p.collections.retain(|c| c != &name))
        }));
    }
    row.pressable(k, move |_| nav::open_collection(&name))
}

/// Removed straight away from the settings, which are already the place to manage it. Otherwise it
/// asks for the password or for confirmation first, for while the restricted mode is on.
fn allowed_video_row(k: &Kit, entry: &Entry, settings: bool) -> El {
    let mut subtitle = Vec::new();
    if !entry.channel.is_empty() {
        subtitle.push(entry.channel.clone());
    }
    if let Some(duration) = entry.duration {
        subtitle.push(format::duration(duration));
    }
    let (removed, opened) = (entry.clone(), entry.clone());
    ListRow::new(format!("allowed-{}", entry.id), &entry.title)
        .subtitle(&subtitle.join("  ·  "))
        .before(thumbnail(k, &entry.id))
        .after(remove_allowed(k, move |_| {
            if settings {
                controls::remove(|p| p.videos.retain(|v| v.id != removed.id));
            } else {
                nav::remove_video_allowed(removed.clone());
            }
        }))
        .pressable(k, move |_| nav::open_video(opened.clone()))
}

// Results

fn results(k: &Kit, app: &App, layer: &mut Layer, ui: &Ui) -> El {
    let mut page = col();
    let has_details = ui.channel_link.is_visible()
        || ui.page_about.is_visible()
        || ui.channel_language.is_visible()
        || !ui.page_facts.borrow().is_empty();
    if ui.channel_header.is_visible() {
        page = page.child(channel_header(k, app, ui, has_details));
        if has_details && ui.page_details_open.get() {
            page = page.child(details(k, app, layer, ui));
        }
    }
    let channels = ui.channel_results.borrow();
    if !channels.is_empty() {
        let mut found = row().px(12.0).pt(6.0).pb(6.0).gap(6.0);
        for channel in channels.iter() {
            let channel = channel.clone();
            let name = channel.name.clone();
            found = found.child(
                button(k, &name, move |_| {
                    nav::open_channel(&channel.id, &channel.name)
                })
                .help("Open the channel"),
            );
        }
        page = page.child(el().key("channel-results").w_full().scroll_x().child(found));
    }
    let mut status = row()
        .w_full()
        .justify_center()
        .gap(6.0)
        .px(12.0)
        .py(6.0)
        .child(
            muted(k, &ui.results_status.text())
                .wrap()
                .min_w(0.0)
                .shrink(),
        );
    if ui.results_status.is_active() {
        status = status.child(link(k, "Open the settings", |_| nav::open_settings()));
    }
    page.child(el().h(6.0))
        .child(filter_bar(k, app, layer, &|ui| &ui.results_filter, &|ui| {
            &ui.results_filter.words
        }))
        .child(status)
        .child(video_list(
            k,
            "scroll-results",
            ui.store.borrow().len(),
            &|ui| &ui.store,
            Extra::None,
        ))
}

fn channel_header(k: &Kit, app: &App, ui: &Ui, has_details: bool) -> El {
    let mut name = row().grow(1.0).min_w(120.0).gap(6.0).items_center().child(
        heading(k, &ui.channel_title.text())
            .font(title(k))
            .selectable(true)
            .truncate()
            .min_w(0.0)
            .shrink(),
    );
    if has_details {
        let open = ui.page_details_open.get();
        name = name.child(icon_button(
            k,
            if open {
                &glyphs::CHEVRON_DOWN
            } else {
                &glyphs::CHEVRON_RIGHT
            },
            "Details",
            move |_| ui::get().page_details_open.set(!open),
        ));
    }
    let mut header = row()
        .w_full()
        .px(12.0)
        .pt(12.0)
        .pb(6.0)
        .gap(12.0)
        .items_center()
        .flex_wrap();
    if ui.channel_avatar.visible.get() {
        header = header.child(avatar(
            k,
            &ui.channel_avatar.id.borrow(),
            &ui.channel_avatar.name.borrow(),
            40.0,
        ));
    }
    header = header.child(name);
    if ui.channel_entry.is_visible() {
        header = header.child(search_input(
            k,
            app,
            &|ui| &ui.channel_entry,
            "Search this channel",
            Some(240.0),
            || nav::search_channel(&ui::get().channel_entry.text()),
            None,
        ));
    }
    if ui.subscribe_button.is_visible() {
        let variant = if ui.subscribe_button.is_active() {
            ButtonVariant::Neutral
        } else {
            ButtonVariant::Contrast
        };
        header = header.child(styled_button(
            k,
            &ui.subscribe_button.text(),
            variant,
            None,
            |_| nav::toggle_subscription(),
        ));
    }
    if ui.mute_channel.is_visible() {
        header = header.child(
            button(k, &ui.mute_channel.text(), |_| {
                nav::toggle_channel_muted_here()
            })
            .help("Leave this channel's videos out of the lists"),
        );
    }
    if ui.allow_channel.is_visible() {
        header = header.child(button(k, &ui.allow_channel.text(), |_| {
            nav::toggle_allowed()
        }));
    }
    header
}

fn details(k: &Kit, app: &App, layer: &mut Layer, ui: &Ui) -> El {
    let fact = |content: &str| muted(k, content).selectable(true).wrap().w_full();
    let mut content = col().w_full().px(12.0).pb(6.0).gap(6.0);
    if ui.channel_link.is_visible() {
        content = content.child(link_row(k, &ui.channel_link.text()));
    }
    if ui.page_about.is_visible() {
        content = content.child(
            label(k, &ui.page_about.text())
                .selectable(true)
                .wrap()
                .w_full(),
        );
    }
    for known in ui.page_facts.borrow().iter() {
        content = content.child(match known {
            Fact::Text(words) => fact(words),
            Fact::Heading(words) => heading(k, words).mt(6.0),
            Fact::Link { name, url } => {
                let address = url.clone();
                row()
                    .gap(4.0)
                    .child(muted(k, &format!("{name}:")))
                    .child(link(k, url, move |_| app::open_url(&address)))
            }
        });
    }
    if ui.channel_language.is_visible() {
        let choice_labels = &ui.channel_language_choice;
        let picker = if ui.channel_language.is_sensitive() {
            choice(k, app, layer, choice_labels, 260.0, |index| {
                ui::get().channel_language_choice.set_selected(index);
                nav::channel_language_chosen(index);
            })
        } else {
            label(k, &choice_labels.labels()[choice_labels.selected()])
        };
        content = content.child(
            row()
                .gap(12.0)
                .items_center()
                .child(muted(k, "Titles in"))
                .child(picker),
        );
    }
    col()
        .key("page-details")
        .w_full()
        .max_h(320.0)
        .scroll(rune::ScrollSpec::default())
        .child(content)
}

// Video

fn video(k: &Kit, app: &App, layer: &mut Layer, ui: &Ui) -> El {
    let page = ui.video.borrow();
    let mut buttons = row()
        .w_full()
        .mt(6.0)
        .gap(8.0)
        .items_center()
        .flex_wrap()
        .child(styled_button(
            k,
            "Play",
            ButtonVariant::Contrast,
            Some(&icons::PLAY),
            |_| nav::play_current(),
        ))
        .child(styled_button(
            k,
            "Queue",
            ButtonVariant::Neutral,
            Some(&glyphs::PLUS),
            |_| nav::queue_current(),
        ));
    if ui.related.is_visible() {
        buttons = buttons.child(button(k, "Related", |_| nav::open_related()));
    }
    if ui.hide_video.is_visible() {
        buttons = buttons.child(
            button(k, &ui.hide_video.text(), |_| {
                nav::toggle_video_hidden_here()
            })
            .help("Leave this video out of the lists"),
        );
    }
    if ui.library.save.get() {
        buttons = buttons.child(save_button(k, app, layer, ui));
    }
    if crate::settings::get().flipflop && !profile::restricted() && !page.link.is_empty() {
        buttons = buttons.child(share_button(k, app, layer));
    }
    if ui.allow_video.is_visible() {
        buttons = buttons.child(button(k, &ui.allow_video.text(), |_| nav::toggle_allowed()));
    }

    let mut info = col()
        .grow(1.0)
        .min_w(260.0)
        .gap(6.0)
        .child(
            heading(k, &page.title)
                .font(title(k))
                .selectable(true)
                .wrap()
                .w_full(),
        )
        .child(channel_links(k, &page.id, &page.channels))
        .child(muted(k, &page.meta).selectable(true).wrap().w_full());
    if !page.link.is_empty() {
        info = info.child(link_row(k, &page.link));
    }
    let top = row()
        .w_full()
        .gap(18.0)
        .items_start()
        .flex_wrap()
        .child(picture(k, &page.id, true, (320.0, 180.0)))
        .child(info.child(buttons));

    let mut content = col().w_full().padding(18.0).gap(18.0).child(top);
    if !page.chapters.is_empty() {
        let rows = page
            .chapters
            .iter()
            .enumerate()
            .map(|(index, chapter)| {
                ListRow::new(format!("chapter-{index}"), &chapter.title)
                    .subtitle(&format::duration(chapter.start))
                    .before(icon(&icons::PLAY, 14.0).color(k.c.icon_base))
                    .pressable(k, move |_| nav::play_chapter(index))
            })
            .collect();
        content = content.child(boxed_list(k, rows));
    }
    scroller(
        "scroll-video",
        content.child(label(k, &page.description).selectable(true).wrap().w_full()),
    )
}

/// Sends the link of the video on screen to a flipflop peer or group.
fn share_button(k: &Kit, app: &App, layer: &mut Layer) -> El {
    let targets = flipflop::targets();
    let trigger = Button::new("Share via flipflop")
        .variant(ButtonVariant::Neutral)
        .disabled(targets.is_none())
        .help(if targets.is_some() {
            "Send the link to a peer or a group"
        } else {
            "flipflop is not running"
        })
        .on_press(|app: &mut App| app.toggle("share-menu"))
        .build(k);
    let Some(targets) = targets else {
        return trigger;
    };
    let mut menu = Menu::new("share-menu")
        .trigger(trigger.cursor(Cursor::Pointer))
        .open(app.is_open("share-menu"))
        .on_close(|app: &mut App| app.close("share-menu"));
    if targets.is_empty() {
        menu = menu.group_label("No paired peers or groups");
    }
    for target in targets {
        let icon = if target.peer {
            &icons::PHONE
        } else {
            &icons::PEOPLE
        };
        menu = menu.item(MenuItem::new(target.name.clone()).icon(icon).on_select(
            move |app: &mut App| {
                app.open = None;
                nav::share_current(&target);
            },
        ));
    }
    menu.build(k, layer)
}

/// Saves the video on screen. The arrow picks the collection.
fn save_button(k: &Kit, app: &App, layer: &mut Layer, ui: &Ui) -> El {
    let target = library::default_target();
    let help = match &target {
        Some(name) => format!("Save to “{name}”"),
        None => "There is no collection to save to".to_string(),
    };
    let save = button(k, "Save", |_| nav::save_current(library::default_target())).help(help);
    let mut menu = Menu::new("save-menu")
        .trigger(icon_button(
            k,
            &glyphs::CHEVRON_DOWN,
            "Pick a collection",
            |app| app.toggle("save-menu"),
        ))
        .open(app.is_open("save-menu"))
        .on_close(|app: &mut App| app.close("save-menu"));
    for name in ui.library.savable.borrow().iter() {
        let collection = name.clone();
        menu = menu.item(MenuItem::new(name.clone()).icon(&glyphs::FOLDER).on_select(
            move |app: &mut App| {
                app.open = None;
                library::save_to(&collection);
            },
        ));
    }
    menu = menu.item(
        MenuItem::new("New collection…")
            .icon(&glyphs::PLUS)
            .on_select(|app: &mut App| {
                app.open = None;
                library::new_collection();
            }),
    );
    row().items_center().child(save).child(menu.build(k, layer))
}

// Downloaded videos

fn cache(k: &Kit, ui: &Ui) -> El {
    let rows = ui.cache_rows.borrow();
    let selected = rows.iter().filter(|row| row.selected.get()).count();
    let all = !rows.is_empty() && selected == rows.len();
    let counted = |none: &str, some: String| {
        if selected > 0 { some } else { none.to_string() }
    };
    let action = |label: String, variant: ButtonVariant, act: fn()| {
        rune_kit::Button::new(label)
            .variant(variant)
            .disabled(selected == 0)
            .on_press(move |_: &mut App| act())
            .build(k)
    };
    let bar = row()
        .w_full()
        .px(18.0)
        .pt(12.0)
        .pb(6.0)
        .gap(12.0)
        .items_center()
        .child(
            Checkbox::new(all)
                .label("Select all")
                .indeterminate(selected > 0 && !all)
                .on_toggle(move |_: &mut App| nav::cache_select_all(!all))
                .build(k)
                .cursor(Cursor::Pointer),
        )
        .child(
            muted(k, &ui.cache_summary.text())
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        )
        .child(action(
            counted("Add to queue", format!("Add {selected} to queue")),
            ButtonVariant::Neutral,
            nav::cache_queue_selected,
        ))
        .child(action(
            counted("Save", format!("Save {selected}")),
            ButtonVariant::Neutral,
            nav::cache_save_selected,
        ))
        .child(action(
            counted("Delete", format!("Delete {selected}")),
            ButtonVariant::Danger,
            nav::cache_delete_selected,
        ));
    let list = rows
        .iter()
        .map(|video| {
            let entry = &video.entry;
            let stem = video.stem.clone();
            let mut row = ListRow::new(video.stem.clone(), &entry.title)
                .subtitle(&video.subtitle)
                .before(
                    Checkbox::new(video.selected.get())
                        .label("Select")
                        .hide_label()
                        .on_toggle(move |_: &mut App| nav::cache_select(&stem))
                        .build(k),
                );
            // Only the usual size can be queued or saved, those go by the id of the video.
            if !video.variant {
                let (play, queue, save) = (entry.clone(), entry.clone(), entry.clone());
                row = row
                    .after(icon_button(k, &icons::PLAY, "Play", move |_| {
                        nav::play_now(play.clone())
                    }))
                    .after(icon_button_if(
                        k,
                        &glyphs::PLUS,
                        "Add to queue",
                        nav::can_queue(&entry.id),
                        move |_| nav::queue_add(queue.clone()),
                    ))
                    .after(icon_button(
                        k,
                        &icons::SAVE,
                        "Save to a collection",
                        move |_| nav::cache_save(save.clone()),
                    ));
            }
            let (deleted, stem) = (entry.clone(), video.stem.clone());
            let opened = entry.clone();
            row.after(icon_button(
                k,
                &icons::TRASH,
                "Delete from the cache",
                move |_| nav::confirm_delete(vec![(deleted.clone(), stem.clone())]),
            ))
            .pressable(k, move |_| nav::open_video(opened.clone()))
        })
        .collect::<Vec<_>>();
    let page = col().child(bar);
    if list.is_empty() {
        return page;
    }
    page.child(scroller(
        "scroll-cache",
        col().w_full().px(18.0).pb(18.0).child(boxed_list(k, list)),
    ))
}

// History

fn history(k: &Kit, ui: &Ui) -> El {
    let mut page = col()
        .w_full()
        .py(18.0)
        .px(18.0)
        .gap(12.0)
        .child(heading(k, "History").font(title(k)));
    if ui.history_empty.is_visible() {
        page = page.child(empty(k, "Nothing watched yet"));
    }
    for day in ui.history.borrow().iter() {
        let rows = day
            .rows
            .iter()
            .map(|watched| {
                let entry = &watched.entry;
                let (play, opened, id) = (entry.clone(), entry.clone(), entry.id.clone());
                ListRow::new(format!("{}-{}", day.day, entry.id), &entry.title)
                    .subtitle(&watched.subtitle)
                    .before(thumbnail(k, &entry.id))
                    .after(icon_button(k, &icons::PLAY, "Play", move |_| {
                        nav::play_now(play.clone())
                    }))
                    .after(icon_button(
                        k,
                        &icons::TRASH,
                        "Remove from the history",
                        move |_| nav::history_remove(&id),
                    ))
                    .pressable(k, move |_| nav::open_video(opened.clone()))
            })
            .collect();
        page = page.child(heading(k, &day.name)).child(boxed_list(k, rows));
    }
    scroller("scroll-history", clamp(CLAMP, page))
}

// Collection

fn collection(k: &Kit, ui: &Ui) -> El {
    let library = &ui.library;
    let name = library.shown.borrow().clone().unwrap_or_default();
    let mut header = row()
        .w_full()
        .gap(12.0)
        .items_center()
        .child(
            heading(k, &name)
                .font(title(k))
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        )
        .child(
            muted(k, &library.summary.text())
                .min_w(0.0)
                .shrink()
                .truncate_head()
                .help_when_truncated(library.summary.text()),
        );
    if library.allow.is_visible() {
        header = header.child(button(k, &library.allow.text(), |_| nav::toggle_allowed()));
    }
    let rows: Vec<El> = library
        .rows
        .borrow()
        .iter()
        .map(|video| {
            let entry = &video.entry;
            let (play, queue, opened) = (entry.clone(), entry.clone(), entry.clone());
            let mut row = ListRow::new(entry.id.clone(), &entry.title)
                .subtitle(&video.subtitle)
                .before(thumbnail(k, &entry.id))
                .after(icon_button_if(
                    k,
                    &icons::PLAY,
                    "Play",
                    video.present,
                    move |_| nav::play_now(play.clone()),
                ))
                .after(icon_button_if(
                    k,
                    &glyphs::PLUS,
                    "Add to queue",
                    video.present && nav::can_queue(&entry.id),
                    move |_| nav::queue_add(queue.clone()),
                ));
            // The restricted mode only watches.
            if !profile::restricted() {
                let (icon, help): (_, &str) = if video.owned {
                    (&icons::TRASH, "Delete the video")
                } else {
                    (&glyphs::CLOSE, "Remove from the collection")
                };
                let (name, entry, owned) = (name.clone(), entry.clone(), video.owned);
                row = row.after(icon_button(k, icon, help, move |_| {
                    library::confirm_remove_video(&name, &entry, owned)
                }));
            }
            row.pressable(k, move |_| nav::open_video(opened.clone()))
        })
        .collect();
    let list = if rows.is_empty() {
        empty(k, "Nothing in this collection yet")
    } else {
        boxed_list(k, rows)
    };
    scroller(
        "scroll-collection",
        clamp(
            CLAMP,
            col()
                .w_full()
                .padding(18.0)
                .gap(12.0)
                .child(header)
                .child(list),
        ),
    )
}
