//! The settings page: a sidebar with its sections, and the one picked.

use rune::{Cursor, El, SurfaceFit, Tx, col, el, icon, row};
use rune_kit::{ButtonVariant, Kit, SegmentedControl, Switch, TextInput, glyphs};

use super::icons;
use super::parts::*;
use crate::app::{self, App};
use crate::controls;
use crate::flipflop;
use crate::flipflop::Status;
use crate::media;
use crate::muted;
use crate::nav;
use crate::preferences::{self, save};
use crate::profile;
use crate::remote;
use crate::settings::{self, BROWSERS, QUALITIES, STYLES, Settings};
use crate::social;
use crate::ui;

const WEBSITE: &str = "https://github.com/andunieee/cathode";

pub fn page(k: &Kit, app: &App, layer: &mut Layer) -> El {
    let current = settings::get();
    let shown = ui::get().settings_page.shown();
    let mut sections = col().w(200.0).h_full().padding(6.0).gap(2.0);
    for (name, title, glyph, visible) in [
        ("general", "General", &icons::SETTINGS, true),
        ("theme", "Theme", &icons::THEME, true),
        ("content", "Content", &glyphs::EYE_OFF, true),
        (
            "parental",
            "Restricted Mode",
            &icons::PEOPLE,
            current.show_restricted_controls,
        ),
        ("remote", "Remote Control", &icons::PHONE, true),
        ("network", "Network", &icons::CAST, true),
        ("social", "Social", &icons::PEOPLE, current.show_social),
        ("about", "About", &glyphs::INFO, true),
    ] {
        if !visible {
            continue;
        }
        let section = row()
            .key(format!("settings-{name}"))
            .w_full()
            .px(10.0)
            .py(8.0)
            .gap(12.0)
            .items_center()
            .radius(k.radius.md)
            .cursor(Cursor::Pointer)
            .on_press(move |_: &mut App| ui::get().settings_page.show(name))
            .child(icon(glyph, 16.0).color(k.c.icon_base))
            .child(label(k, title));
        sections = sections.child(if shown == name {
            section.fill(k.c.pressed)
        } else {
            section.hover(k.c.hover)
        });
    }
    let groups = match shown {
        "theme" => theme(k, &current),
        "content" => content(k, app, &current),
        "parental" => parental(k, app),
        "remote" => remote_page(k),
        "network" => network(k, &current),
        "social" => social_page(k, app),
        "about" => about(k),
        _ => general(k, app, layer, &current),
    };
    row()
        .child(sections)
        .child(el().w(1.0).h_full().fill(k.c.border_muted))
        .child(
            col()
                .key(format!("settings-page-{shown}"))
                .grow(1.0)
                .min_w(0.0)
                .h_full()
                .scroll(rune::ScrollSpec::default())
                .child(clamp(640.0, groups.padding(18.0).gap(24.0))),
        )
}

fn group(k: &Kit, title: &str, description: &str, rows: Vec<El>) -> El {
    let mut group = col().w_full().gap(6.0);
    if !title.is_empty() {
        group = group.child(heading(k, title));
    }
    if !description.is_empty() {
        group = group.child(muted(k, description).wrap().w_full());
    }
    group.child(boxed_list(k, rows))
}

/// A setting: what it is called, what it does, and what changes it.
fn setting(k: &Kit, title: &str, subtitle: &str, control: El) -> El {
    let mut words = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(2.0)
        .child(heading(k, title).wrap().w_full());
    if !subtitle.is_empty() {
        words = words.child(muted(k, subtitle).font(k.ty.small).wrap().w_full());
    }
    row()
        .w_full()
        .px(12.0)
        .py(10.0)
        .gap(12.0)
        .items_center()
        .child(words)
        .child(control)
}

fn switch(k: &Kit, title: &str, subtitle: &str, on: bool, set: impl Fn(bool) + 'static) -> El {
    let mut visible = k.clone();
    visible.c.border_weak = k.c.text_faint;
    visible.c.std_border = k.c.text_faint;
    let control = Switch::new(on)
        .key(title)
        .label(title)
        .hide_label()
        .standard()
        .on_toggle(move |_: &mut App| set(!on))
        .build(&visible)
        .cursor(Cursor::Pointer);
    setting(k, title, subtitle, control)
}

/// A text that is saved with enter or with the button that shows up once it is changed.
#[allow(clippy::too_many_arguments)]
fn entry(
    k: &Kit,
    app: &App,
    key: &'static str,
    title: &str,
    subtitle: &str,
    saved: &str,
    secret: bool,
    apply: fn(String),
) -> El {
    let edited = format!("{key}-edited");
    let changed = app.field(&edited).text == "yes";
    let shown = if changed {
        app.field(key).clone()
    } else {
        rune::TextEdit::new(saved)
    };
    let original = saved.to_string();
    let mut input = TextInput::new(&shown)
        .label(title)
        .width(Some(240.0))
        .on_edit(move |app: &mut App| {
            let mark = format!("{key}-edited");
            if app.field(&mark).text != "yes" {
                *app.field_mut(&mark) = rune::TextEdit::new("yes");
                *app.field_mut(key) = rune::TextEdit::new(original.clone());
            }
            app.field_mut(key)
        })
        .on_submit(move |app: &mut App, tx: &mut Tx| {
            apply_entry(app, key, apply);
            tx.blur();
        });
    if secret {
        input = input.secure();
    }
    let mut control = row()
        .gap(6.0)
        .items_center()
        .child(el().key(key).child(input.build(k)));
    if changed && app.field(key).text != saved {
        control = control.child(icon_button(k, &glyphs::CHECK, "Apply", move |app| {
            apply_entry(app, key, apply)
        }));
    }
    setting(k, title, subtitle, control)
}

fn apply_entry(app: &mut App, key: &str, apply: fn(String)) {
    let mark = format!("{key}-edited");
    if app.field(&mark).text == "yes" {
        app.field_mut(&mark).clear();
        apply(app.field(key).text.trim().to_string());
    }
}

fn general(k: &Kit, app: &App, layer: &mut Layer, current: &Settings) -> El {
    let ui = ui::get();
    let qualities: Vec<String> = QUALITIES.map(|(_, label)| label.to_string()).to_vec();
    let quality = select(
        k,
        app,
        layer,
        "quality",
        &qualities,
        QUALITIES
            .iter()
            .position(|(height, _)| *height == current.max_height)
            .unwrap_or(0),
        170.0,
        |index| save(|s| s.max_height = QUALITIES[index].0),
    );
    let mut browsers = vec!["None".to_string()];
    browsers.extend(BROWSERS.map(String::from));
    let checking = ui.cookies_checking.borrow().is_some();
    let position = preferences::cookies_position();
    let cookies = if checking {
        muted(k, &browsers[position])
    } else {
        select(
            k,
            app,
            layer,
            "cookies",
            &browsers,
            position,
            150.0,
            preferences::pick_cookies,
        )
    };
    let cookies_note = if checking {
        "Checking…".to_string()
    } else {
        ui.cookies_error.text()
    };

    let toggle = |title: &str, subtitle: &str, on: bool, set: fn(&mut Settings, bool)| {
        switch(k, title, subtitle, on, move |on| {
            save(|s| set(s, on));
            nav::controls_changed();
        })
    };
    col()
        .child(group(
            k,
            "Downloads",
            "",
            vec![
                setting(
                    k,
                    "Maximum quality",
                    "The best video resolution to download",
                    quality,
                ),
                switch(
                    k,
                    "Skip sponsor segments (SponsorBlock)",
                    "",
                    current.skip_sponsors,
                    |on| save(|s| s.skip_sponsors = on),
                ),
                entry(
                    k,
                    app,
                    "setting-rate",
                    "Download speed limit",
                    "Like 500K or 2M per second, empty for no limit",
                    &current.limit_rate,
                    false,
                    |text| save(|s| s.limit_rate = text),
                ),
            ],
        ))
        .child(group(
            k,
            "Channels",
            "",
            vec![setting(
                k,
                "Import subscriptions",
                "From Google Takeout (CSV), NewPipe or Invidious (JSON) or FreeTube (.db)",
                button(k, "Import", |_| nav::import_subscriptions()),
            )],
        ))
        .child(group(
            k,
            "Queue",
            "",
            vec![switch(
                k,
                "Remove played videos from the queue",
                "",
                current.remove_played_from_queue,
                |on| save(|s| s.remove_played_from_queue = on),
            )],
        ))
        .child(group(
            k,
            "Player controls",
            "",
            vec![
                toggle(
                    "Fullscreen button",
                    "The button that takes the whole screen",
                    current.show_fullscreen_button,
                    |s, on| s.show_fullscreen_button = on,
                ),
                toggle(
                    "Theater mode button",
                    "The button that fills the window with the video",
                    current.show_theater_button,
                    |s, on| s.show_theater_button = on,
                ),
                toggle(
                    "Pop-out button",
                    "The button that opens the video in its own window",
                    current.show_popout_button,
                    |s, on| s.show_popout_button = on,
                ),
                toggle(
                    "Playback speed button",
                    "The speed menu of the player",
                    current.show_speed_button,
                    |s, on| s.show_speed_button = on,
                ),
                toggle(
                    "Chapters button",
                    "Only the button in the player controls; the chapters of the video page stay",
                    current.show_chapters_button,
                    |s, on| s.show_chapters_button = on,
                ),
                toggle(
                    "Restricted mode controls",
                    "The buttons and pages that set up the restricted mode, here and on the video pages, in the navigation bar and in the remote",
                    current.show_restricted_controls,
                    |s, on| s.show_restricted_controls = on,
                ),
                toggle(
                    "Display social recommendations",
                    "The Social settings page here, and the Recommendations tab on the home page",
                    current.show_social,
                    |s, on| s.show_social = on,
                ),
            ],
        ))
        .child(group(
            k,
            "Network and account",
            "",
            vec![
                setting(k, "Cookies from browser", &cookies_note, cookies),
                entry(
                    k,
                    app,
                    "setting-proxy",
                    "Proxy",
                    "Like socks5://127.0.0.1:1080, empty for none",
                    &current.proxy,
                    false,
                    |text| save(|s| s.proxy = text),
                ),
            ],
        ))
        .child(group(
            k,
            "Browser",
            "",
            vec![setting(
                k,
                "Chrome extension",
                "",
                button(k, "Set up", |_| preferences::set_up_extension()),
            )],
        ))
}

fn theme(k: &Kit, current: &Settings) -> El {
    let labels = STYLES.map(|(_, label)| label);
    let selected = STYLES.iter().position(|(style, _)| *style == current.style);
    col().items_center().child(
        SegmentedControl::new(&labels, selected)
            .key("theme")
            .on_pick(|_: &mut App, index, _| {
                save(|s| s.style = STYLES[index].0);
                preferences::apply_style();
            })
            .build(k),
    )
}

fn content(k: &Kit, app: &App, current: &Settings) -> El {
    let mut channels: Vec<El> = muted::channels()
        .into_iter()
        .map(|channel| {
            ListRow::new(format!("muted-{}", channel.id), &channel.name)
                .subtitle("Channel")
                .after(button(k, "Unmute", move |_| {
                    nav::unmute_channel(&channel.id)
                }))
                .build(k)
        })
        .collect();
    if channels.is_empty() {
        channels.push(empty(k, "No muted channels"));
    }
    let mut videos: Vec<El> = muted::videos()
        .into_iter()
        .map(|video| {
            let title = if video.title.is_empty() {
                &video.id
            } else {
                &video.title
            };
            let row = ListRow::new(format!("hidden-{}", video.id), title).subtitle(
                if video.channel.is_empty() {
                    "Video"
                } else {
                    &video.channel
                },
            );
            row.after(button(k, "Unhide", move |_| nav::unhide_video(&video.id)))
                .build(k)
        })
        .collect();
    if videos.is_empty() {
        videos.push(empty(k, "No hidden videos"));
    }
    col()
        .child(group(
            k,
            "",
            "",
            vec![switch(k, "Hide Shorts", "", current.hide_shorts, |on| {
                save(|s| s.hide_shorts = on);
                nav::shorts_hidden_changed();
            })],
        ))
        .child(group(
            k,
            "Language",
            "",
            vec![
                entry(
                    k,
                    app,
                    "setting-language",
                    "Default language",
                    "Like en or pt-BR. Empty for what YouTube gives by default",
                    &current.language,
                    false,
                    |text| save(|s| s.language = text),
                ),
                switch(
                    k,
                    "Don't look up the language of channels",
                    "Their titles come in the default language, unless one is chosen on their page",
                    current.skip_channel_language,
                    |on| save(|s| s.skip_channel_language = on),
                ),
            ],
        ))
        .child(group(
            k,
            "Thumbnails",
            "",
            vec![switch(
                k,
                "Natural thumbnails extracted from the videos",
                "",
                current.middle_thumbnails,
                |on| {
                    save(|s| s.middle_thumbnails = on);
                    nav::thumbnails_changed();
                },
            )],
        ))
        .child(group(
            k,
            "Muted channels",
            "Their videos are left out of search results, recommendations, channel lists and the rest",
            channels,
        ))
        .child(group(
            k,
            "Hidden videos",
            "They are left out of search results, recommendations, channel lists and the rest",
            videos,
        ))
}

fn parental(k: &Kit, app: &App) -> El {
    let ui = ui::get();
    let entry = input(
        app,
        &ui.controls.settings_entry,
        "Link to a video, channel or playlist, or a @handle",
    )
    .width(None)
    .on_change(|app: &mut App, _: &mut Tx| {
        let text = app.field("allow").text.clone();
        ui::get().controls.settings_entry.typed(&text);
    })
    .on_submit(|_: &mut App, _: &mut Tx| controls::add_typed_item())
    .build(k);
    let mut page = col()
        .child(
            col()
                .w_full()
                .gap(6.0)
                .child(heading(k, "Restricted mode").font(title(k)))
                .child(
                    muted(k, "While restricted mode is on, there is no search and only what is listed here can be watched: the videos, the collections, and the videos of the channels and of the playlists.")
                        .wrap()
                        .w_full(),
                ),
        )
        .child(
            row()
                .w_full()
                .gap(6.0)
                .items_center()
                .child(el().grow(1.0).min_w(0.0).child(entry))
                .child(styled_button(
                    k,
                    "Add",
                    ButtonVariant::Contrast,
                    None,
                    |_| controls::add_typed_item(),
                )),
        );
    let status = ui.controls.settings_status.text();
    if !status.is_empty() {
        page = page.child(muted(k, &status).wrap().w_full());
    }
    let has_password = profile::has_password();
    let mut password = row().gap(6.0).child(button(
        k,
        if has_password { "Change…" } else { "Set…" },
        |_| controls::set_password(),
    ));
    if has_password {
        password = password.child(styled_button(
            k,
            "Remove",
            ButtonVariant::Danger,
            None,
            |_| controls::remove_password(),
        ));
    }
    page.child(group(
        k,
        "Channel listings",
        "",
        vec![switch(
            k,
            "Hide Shorts",
            "Leaves Shorts out of channel listings while the restricted mode is on",
            profile::hides_shorts(),
            controls::set_hide_shorts,
        )],
    ))
    .child(group(
        k,
        "Remote control",
        "",
        vec![switch(
            k,
            "Ultra strict mode",
            "While the restricted mode is on, only the remote plays and stops videos and changes the volume and the queue",
            profile::ultra_strict_set(),
            controls::set_ultra_strict,
        )],
    ))
    .child(super::pages::allowed(k, true))
    .child(group(
        k,
        "Password",
        "",
        vec![setting(
            k,
            "Password",
            if has_password { "Set" } else { "Not set" },
            password,
        )],
    ))
}

fn remote_page(k: &Kit) -> El {
    let on = remote::enabled();
    let pair = rune_kit::Button::new("Show QR code")
        .disabled(!on)
        .on_press(|_: &mut App| ui::get().pairing.set(true))
        .build(k);
    let apps = row()
        .gap(12.0)
        .child(link(k, "Android", |_| {
            app::open_url("https://github.com/hypereffect/hyperb#installation")
        }))
        .child(link(k, "Web", |_| {
            app::open_url("https://hypereffect.github.io/hyperb/")
        }));
    let mut devices: Vec<El> = remote::devices()
        .into_iter()
        .map(|device| {
            let date = crate::clock::local(device.paired).format("%x");
            let name = format!("Device {}", &device.key[..8.min(device.key.len())]);
            ListRow::new(device.key.clone(), &name)
                .subtitle(&format!("Paired on {date}"))
                .after(icon_button(k, &icons::TRASH, "Unpair", move |_| {
                    remote::unpair(&device.key)
                }))
                .build(k)
        })
        .collect();
    if devices.is_empty() {
        devices.push(empty(k, "No phones paired yet"));
    }
    col()
        .child(group(
            k,
            "Remote",
            "",
            vec![
                switch(
                    k,
                    "Phone remote",
                    "If you have a hyperb:// browser in your phone that can be used to control this desktop remotely",
                    on,
                    remote::set_enabled,
                ),
                setting(k, "Pair a phone", "", pair),
                setting(
                    k,
                    "hyperb",
                    "Install it on Android, or use the web version as a fallback",
                    apps,
                ),
            ],
        ))
        .child(group(k, "Paired phones", "", devices))
}

fn network(k: &Kit, current: &Settings) -> El {
    let mut server = vec![switch(
        k,
        "Media server (DLNA)",
        "Smart TVs, VLC, Kodi and other players can list and play the queue, the downloaded videos, the subscriptions and the collections, and search YouTube. What they play is downloaded here first. Anyone in your network can, there is no password",
        current.media_server,
        preferences::set_media_server,
    )];
    if current.media_server
        && let Some(port) = media::port()
    {
        server.push(setting(
            k,
            &crate::dlna::name(),
            &format!("If players don't find it, let TCP port {port} and UDP port 1900 through the firewall"),
            el(),
        ));
    }
    let mut jellyfin = vec![switch(
        k,
        "Jellyfin server",
        "Jellyfin apps, like those for Android TV and iOS, show the same videos with pictures, channels as shows, and where each video was left. Any name and password log in, so anyone in your network can",
        current.jellyfin_server,
        preferences::set_jellyfin_server,
    )];
    if current.jellyfin_server
        && let (Some(address), Some(port)) = (crate::jellyfin::address(), crate::jellyfin::port())
    {
        jellyfin.push(setting(
            k,
            &address,
            &format!("If apps don't find it, type in this address, and let TCP port {port} and UDP port 7359 through the firewall. The Android phone app also needs the jellyfin-web package installed on this computer"),
            el(),
        ));
    }
    let mut page = col()
        .child(group(k, "Media server", "", server))
        .child(group(k, "Jellyfin", "", jellyfin));
    if current.flipflop || flipflop::available() {
        let status = match (current.flipflop, flipflop::status()) {
            (false, _) => String::new(),
            (true, Status::NotRunning) => "\nflipflop is not running".to_string(),
            (true, Status::Failed(error)) => format!("\nflipflop doesn't answer: {error}"),
            (true, Status::Running(targets)) => {
                format!("\nRunning, with {} peers and groups", targets.len())
            }
        };
        page = page.child(group(
            k,
            "flipflop",
            "",
            vec![switch(
                k,
                "Share with flipflop",
                &format!("Send videos to your flipflop peers and groups from their pages, and add the ones they send to the queue{status}"),
                current.flipflop,
                preferences::set_flipflop,
            )],
        ));
    }
    page
        .child(group(
            k,
            "Formats",
            "",
            vec![switch(
                k,
                "Download formats TVs can play",
                "H.264 video with AAC sound, which YouTube has up to 1080p. Many TVs and Chromecasts can't play the others. Videos already downloaded stay as they are",
                current.tv_formats,
                |on| save(|s| s.tv_formats = on),
            )],
        ))
}

fn social_page(k: &Kit, app: &App) -> El {
    let config = social::config();
    let public = social::public_key();
    let copied = public.clone();
    col().child(group(
        k,
        "You",
        "",
        vec![
            entry(
                k,
                app,
                "setting-name",
                "Name",
                "The name you go by",
                &config.name,
                false,
                |text| {
                    if let Err(error) = social::update(|config| config.name = text) {
                        nav::toast(&format!("Could not save the name: {error}"));
                    }
                },
            ),
            entry(
                k,
                app,
                "setting-secret",
                "Secret key",
                "Generated for you, in hex. Paste another one, in hex or as an nsec, to use it instead",
                &config.secret_key,
                true,
                |text| {
                    if let Err(error) = social::set_secret_key(&text) {
                        nav::toast(&format!("Not a valid secret key: {error}"));
                    }
                },
            ),
            setting(
                k,
                "Public key",
                &public,
                icon_button(k, &glyphs::COPY, "Copy", move |_| {
                    app::copy(&copied);
                    nav::toast("Public key copied");
                }),
            ),
        ],
    ))
}

fn about(k: &Kit) -> El {
    let web = |title: &str, address: String| {
        ListRow::new(title, title)
            .subtitle(&address)
            .after(icon(&icons::POPOUT, 14.0).color(k.c.icon_muted))
            .pressable(k, move |_| app::open_url(&address))
    };
    let place = |title: &str, path: std::path::PathBuf, description: &str| {
        col()
            .w_full()
            .px(12.0)
            .py(10.0)
            .gap(2.0)
            .help(description)
            .child(heading(k, title))
            .child(
                muted(k, &path.display().to_string())
                    .font(k.ty.small)
                    .selectable(true)
                    .wrap()
                    .w_full(),
            )
    };
    col()
        .child(
            col()
                .w_full()
                .items_center()
                .gap(6.0)
                .child(heading(k, "Cathode").font(title(k)))
                .child(muted(k, env!("CATHODE_VERSION")).selectable(true))
                .child(muted(k, "Searches YouTube, downloads videos with yt-dlp and plays them in a built-in mpv player.").wrap().max_w(420.0).align(rune::Align::Center))
                .child(muted(k, "© George V  ·  GPL-3.0-only")),
        )
        .child(group(
            k,
            "",
            "",
            vec![
                web("Website", WEBSITE.to_string()),
                web("Report an issue", format!("{WEBSITE}/issues")),
            ],
        ))
        .child(group(
            k,
            "File paths",
            "",
            vec![
                place(
                    "Settings",
                    crate::paths::config().join("settings.json"),
                    "Global options, subscriptions, collections and restricted mode settings.",
                ),
                place(
                    "Videos",
                    crate::cache::videos_dir(),
                    "Videos and their subtitles, deleted after 48 hours unless saved.",
                ),
                place(
                    "Default folder for saved videos",
                    crate::collections::default_directory(crate::collections::DEFAULT_NAME),
                    "Videos saved to a collection that does not have a folder of its own.",
                ),
                place(
                    "Permanent non-config data",
                    crate::paths::data(),
                    "Queue and other current app views, history and log.",
                ),
                place(
                    "Downloaded tools",
                    crate::tools::dir(),
                    "The programs Cathode downloads and requires in order to work, mostly yt-dlp, ffmpeg and deno",
                ),
            ],
        ))
}

/// The code that pairs a phone. It changes once one pairs with it.
pub fn pairing(k: &Kit, layer: &mut Layer) {
    let address = remote::address();
    let mut content = col().w_full().px(16.0).pb(16.0).gap(12.0).items_center();
    if let Some(code) = remote::qr_code(&address) {
        content = content.child(el().w(300.0).h(300.0).pixels_fit(&code, SurfaceFit::Fit));
    }
    content = content
        .child(
            muted(k, &address)
                .font(k.ty.mono)
                .selectable(true)
                .wrap()
                .w_full(),
        )
        .child(
            muted(k, "The code pairs one phone, then a new one is shown. The old one stops working, and the paired phones stay paired.")
                .wrap()
                .w_full(),
        );
    rune_kit::Dialog::new("pairing", "Pair a phone")
        .width(380.0)
        .fit()
        .open(true)
        .on_close(|_: &mut App| ui::get().pairing.set(false))
        .child(content)
        .build(k, layer);
}
