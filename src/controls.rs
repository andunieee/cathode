//! The parental controls: what the restricted mode allows, how that is changed and the
//! passwords that guard it.

use crate::dialog::{Dialog, Input};
use crate::fetch::Request;
use crate::nav;
use crate::profile::{self, Item};
use crate::ui;
use crate::widget::{Field, Pages, Part};

pub struct Widgets {
    /// Home page: "open" when there is nothing to show, "feed" and "restricted".
    pub home: Pages,
    pub settings_entry: Field,
    pub settings_status: Part,
}

impl Widgets {
    pub fn new() -> Self {
        Self {
            home: Pages::new("open"),
            settings_entry: Field::new("allow"),
            settings_status: Part::default(),
        }
    }
}

/// Takes something out of the profile.
pub fn remove(change: impl FnOnce(&mut profile::Profile)) {
    if let Err(error) = profile::update(change) {
        nav::toast(&format!("Could not save restricted mode: {error}"));
    }
}

pub fn set_hide_shorts(active: bool) {
    match profile::update(|p| p.hide_shorts = active) {
        Ok(()) => nav::shorts_hidden_changed(),
        Err(error) => nav::toast(&format!("Could not save restricted mode: {error}")),
    }
}

pub fn set_ultra_strict(active: bool) {
    match profile::update(|p| p.ultra_strict = active) {
        Ok(()) => nav::ultra_strict_changed(),
        Err(error) => nav::toast(&format!("Could not save restricted mode: {error}")),
    }
}

pub fn show_home() {
    ui::get().controls.home.show(if profile::restricted() {
        "restricted"
    } else {
        "open"
    });
}

// Adding things

fn set_status(text: &str) {
    ui::get().controls.settings_status.set_text(text);
}

pub fn add_typed_item() {
    let ui = ui::get();
    let text = ui.controls.settings_entry.text();

    match profile::parse_input(&text) {
        Some(input) => {
            set_status("Looking it up…");
            nav::send(Request::Resolve { input, open: false });
        }
        None => set_status("That is not a link to a video, channel or playlist"),
    }
}

/// What the lookup of something typed in found.
pub fn resolved(result: Result<Item, String>) {
    let ui = ui::get();

    match result {
        Ok(item) => {
            let name = match &item {
                Item::Video(entry) => entry.title.clone(),
                Item::Channel(channel) => channel.name.clone(),
                Item::Playlist(playlist) => playlist.title.clone(),
                Item::Collection(name) => name.clone(),
            };

            match profile::add(item) {
                Ok(true) => {
                    ui.controls.settings_entry.set_text("");
                    set_status(&format!("Added “{name}”"));
                }
                Ok(false) => set_status(&format!("“{name}” is already allowed in restricted mode")),
                Err(error) => set_status(&format!("Could not save restricted mode: {error}")),
            }
        }
        Err(error) => set_status(&format!("Could not add it: {error}")),
    }
}

// Passwords

/// Removes something from the restricted mode, asking for the password if there is one, or
/// just to confirm if there is not.
pub fn confirm_removal(heading: &str, body: &str, on_confirm: impl FnOnce() + 'static) {
    if profile::has_password() {
        prompt(
            heading,
            &format!("{body} Enter the password."),
            "Remove",
            &["Password"],
            move |passwords| {
                if profile::check_password(&passwords[0]) {
                    on_confirm();
                } else {
                    nav::toast("Wrong password");
                }
            },
        );
        return;
    }

    Dialog::new(heading, body, "Remove")
        .dangerous()
        .show(move |_| on_confirm());
}

/// Asks for passwords, `on_confirm` gets what was typed in each of the fields.
fn prompt(
    heading: &str,
    body: &str,
    confirm: &str,
    fields: &[&str],
    on_confirm: impl FnOnce(Vec<String>) + 'static,
) {
    let mut dialog = Dialog::new(heading, body, confirm);
    for field in fields {
        dialog = dialog.input(Input::secret(field));
    }
    dialog.show(on_confirm);
}

pub fn set_password() {
    prompt(
        "Set a password",
        "It will be asked for to turn the restricted mode on or off.",
        "Set",
        &["New password", "Repeat the password"],
        |passwords| {
            if passwords[0].is_empty() {
                nav::toast("The password cannot be empty");
            } else if passwords[0] != passwords[1] {
                nav::toast("The passwords do not match");
            } else {
                match profile::set_password(Some(&passwords[0])) {
                    Ok(()) => nav::toast("Password set"),
                    Err(error) => nav::toast(&format!("Could not save restricted mode: {error}")),
                }
            }
        },
    );
}

pub fn remove_password() {
    prompt(
        "Remove the password",
        "Enter the current password.",
        "Remove",
        &["Password"],
        |passwords| {
            if !profile::check_password(&passwords[0]) {
                nav::toast("Wrong password");
            } else {
                match profile::set_password(None) {
                    Ok(()) => nav::toast("Password removed"),
                    Err(error) => nav::toast(&format!("Could not save restricted mode: {error}")),
                }
            }
        },
    );
}

/// Turns the restricted mode on or off, after asking for the password if there is one.
pub fn toggle_profile() {
    let turn_on = !profile::restricted();
    if !profile::has_password() {
        nav::set_restricted(turn_on);
        return;
    }

    let (heading, confirm) = if turn_on {
        ("Turn on the restricted mode", "Turn on")
    } else {
        ("Turn off the restricted mode", "Turn off")
    };
    prompt(
        heading,
        "Enter the password.",
        confirm,
        &["Password"],
        move |passwords| {
            if profile::check_password(&passwords[0]) {
                nav::set_restricted(turn_on);
            } else {
                nav::toast("Wrong password");
            }
        },
    );
}
