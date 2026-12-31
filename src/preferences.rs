//! What the settings page does with what is picked in it.

use crate::app;
use crate::extension;
use crate::fetch::Request;
use crate::flipflop;
use crate::jellyfin;
use crate::media;
use crate::nav;
use crate::settings::{self, BROWSERS, Style};
use crate::ui;

pub fn save(change: impl FnOnce(&mut settings::Settings)) {
    if let Err(error) = settings::update(change) {
        nav::toast(&format!("Could not save the settings: {error}"));
    }
}

pub fn set_media_server(on: bool) {
    if on {
        if let Err(error) = media::share() {
            nav::toast(&format!("Could not start the media server: {error}"));
            media::unshare();
            return;
        }
    } else {
        media::unshare();
    }
    save(|s| s.media_server = on);
}

pub fn set_jellyfin_server(on: bool) {
    if on {
        if let Err(error) = jellyfin::start() {
            nav::toast(&format!("Could not start the Jellyfin server: {error}"));
            return;
        }
    } else {
        jellyfin::stop();
    }
    save(|s| s.jellyfin_server = on);
}

pub fn set_flipflop(on: bool) {
    save(|s| s.flipflop = on);
    flipflop::check();
}

/// Makes the app light, dark or follow the system, as the settings say.
pub fn apply_style() {
    app::later(|_, tx| {
        tx.set_color_scheme(match settings::get().style {
            Style::System => rune::ColorScheme::System,
            Style::Light => rune::ColorScheme::Light,
            Style::Dark => rune::ColorScheme::Dark,
        })
    });
}

/// The browser whose cookies are used, or the one being tried: 0 for none, then `BROWSERS`.
pub fn cookies_position() -> usize {
    let checking = ui::get().cookies_checking.borrow().clone();
    checking
        .or(settings::get().cookies_from_browser)
        .and_then(|name| BROWSERS.iter().position(|browser| *browser == name))
        .map_or(0, |index| index + 1)
}

/// A browser has to prove it works before it is saved. Having none needs no proof.
pub fn pick_cookies(position: usize) {
    let ui = ui::get();
    ui.cookies_error.set_text("");
    match position.checked_sub(1) {
        Some(index) => {
            let browser = BROWSERS[index].to_string();
            *ui.cookies_checking.borrow_mut() = Some(browser.clone());
            nav::send(Request::CheckCookies { browser });
        }
        None => save(|s| s.cookies_from_browser = None),
    }
}

/// Accepts the browser if yt-dlp could use its cookies, otherwise shows why it couldn't.
pub fn cookies_checked(browser: &str, result: Result<(), String>) {
    let ui = ui::get();
    // The choice may have moved on while yt-dlp was running.
    if ui.cookies_checking.borrow().as_deref() != Some(browser) {
        return;
    }
    ui.cookies_checking.take();
    match result {
        Ok(()) => save(|s| s.cookies_from_browser = Some(browser.to_string())),
        Err(error) => ui
            .cookies_error
            .set_text(&format!("Could not use {browser}: {error}")),
    }
}

pub fn set_up_extension() {
    let dir = match extension::install() {
        Ok(dir) => dir,
        Err(error) => {
            nav::toast(&format!("Could not write the extension: {error}"));
            return;
        }
    };
    app::open_folder(&dir);
    app::copy("chrome://extensions");
    nav::toast(
        "Paste chrome://extensions in Chrome, turn on Developer mode, click Load unpacked and pick the folder",
    );
}
