//! The collections on screen: their section of the left sidebar, their page, the Save button of
//! the video page, and the dialogs that make, import and remove them.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;

use rune::FileDialogOptions;

use crate::app;
use crate::collections::{self, SavedVideo};
use crate::dialog::{Dialog, Input};
use crate::fetch::Entry;
use crate::format;
use crate::nav;
use crate::profile;
use crate::state;
use crate::ui;
use crate::widget::Part;

/// A video of the collection on the page.
pub struct Row {
    pub entry: Entry,
    pub subtitle: String,
    /// Whether the file is there.
    pub present: bool,
    /// Whether the file goes away with the video.
    pub owned: bool,
}

#[derive(Default)]
pub struct Widgets {
    pub summary: Part,
    pub allow: Part,
    pub rows: RefCell<Vec<Row>>,
    /// The name of the collection on the page.
    pub shown: RefCell<Option<String>>,
    /// The collections, with how many videos each has.
    pub counts: RefCell<Vec<(String, usize)>>,
    /// The ones videos can be saved to.
    pub savable: RefCell<Vec<String>>,
    /// Whether the video on screen can be saved.
    pub save: Cell<bool>,
}

pub fn videos(count: usize) -> String {
    match count {
        1 => "1 video".to_string(),
        count => format!("{count} videos"),
    }
}

/// The collection the Save button saves to: the last one picked, as long as it can still be
/// saved to.
pub fn default_target() -> Option<String> {
    let savable = collections::savable();
    state::get()
        .save_collection
        .filter(|name| savable.contains(name))
        .or_else(|| savable.into_iter().next())
}

/// Fills in what depends on the collections there are: the sidebar and the Save button.
pub fn refresh() {
    let library = &ui::get().library;
    *library.counts.borrow_mut() = collections::counts();
    *library.savable.borrow_mut() = collections::savable();
}

/// Saves the video on screen to a collection, which is the one to save to from then on.
pub fn save_to(name: &str) {
    if let Err(error) = state::update(|state| state.save_collection = Some(name.to_string())) {
        crate::log::warning!("Cannot write the state: {error}");
    }
    nav::save_current(Some(name.to_string()));
}

/// Shows the Save button, or hides it.
pub fn show_save_button(visible: bool) {
    ui::get().library.save.set(visible);
}

/// The button of the collection page that adds it to the restricted mode.
pub fn set_allow_button(visible: bool, label: &str) {
    let allow = &ui::get().library.allow;
    allow.set_visible(visible);
    allow.set_text(label);
}

// The page

pub fn show_collection(name: &str) {
    let ui = ui::get();
    let library = &ui.library;
    *library.shown.borrow_mut() = Some(name.to_string());
    library.rows.borrow_mut().clear();

    let Some(collection) = collections::get(name) else {
        library
            .summary
            .set_text("This collection does not exist anymore");
        return;
    };

    let mut summary = videos(collection.videos.len());
    summary.push_str(&match &collection.directory {
        Some(directory) => format!(" · {}", directory.display()),
        None => " · imported folder".to_string(),
    });
    library.summary.set_text(&summary);
    *library.rows.borrow_mut() = collection
        .videos
        .iter()
        .map(|video| row(video, collection.owns(video)))
        .collect();
}

fn row(video: &SavedVideo, owned: bool) -> Row {
    let entry = video.entry.clone();
    let present = video.path.exists();

    let mut subtitle = Vec::new();
    if !present {
        subtitle.push("File missing".to_string());
    }
    if !entry.channel.is_empty() {
        subtitle.push(entry.channel.clone());
    }
    if let Some(duration) = entry.duration {
        subtitle.push(format::duration(duration));
    }
    if let Ok(metadata) = std::fs::metadata(&video.path) {
        subtitle.push(format::bytes(metadata.len()));
    }
    if entry.url.is_empty() {
        subtitle.push(video.path.display().to_string());
    }
    Row {
        entry,
        subtitle: subtitle.join("  ·  "),
        present,
        owned,
    }
}

/// Redraws what shows the collections, after they changed.
fn changed() {
    refresh();
    let ui = ui::get();
    let shown = ui.library.shown.borrow().clone();
    if let Some(name) = shown
        && ui.stack.shown() == "collection"
    {
        show_collection(&name);
    }
}

/// Called when a video was saved.
pub fn saved() {
    changed();
}

// Dialogs

pub fn confirm_remove_video(name: &str, entry: &Entry, owns: bool) {
    let (heading, body, label) = if owns {
        (
            "Delete this video?",
            format!("“{}” will be deleted from the disk.", entry.title),
            "Delete",
        )
    } else {
        (
            "Remove this video?",
            format!(
                "“{}” will be taken out of “{name}”. The file stays where it is.",
                entry.title
            ),
            "Remove",
        )
    };

    let (name, id) = (name.to_string(), entry.id.clone());
    Dialog::new(heading, &body, label)
        .dangerous()
        .show(move |_| {
            if let Err(error) = collections::remove_video(&name, &id) {
                nav::toast(&format!("Could not save the collection: {error}"));
            }
            changed();
        });
}

pub fn confirm_forget(name: &str) {
    let saves = collections::get(name).is_some_and(|collection| collection.saves());
    let body = if saves {
        format!("“{name}” will be gone from the list. The videos saved in it stay in their folder.")
    } else {
        format!("“{name}” will be gone from the list. The videos stay where they are.")
    };

    let name = name.to_string();
    Dialog::new("Forget this collection?", &body, "Forget")
        .dangerous()
        .show(move |_| forget(&name));
}

fn forget(name: &str) {
    if let Err(error) = collections::remove(name) {
        nav::toast(&format!("Could not delete the collection file: {error}"));
        return;
    }
    let result = profile::update(|profile| profile.collections.retain(|c| c != name));
    if let Err(error) = result {
        nav::toast(&format!("Could not save restricted mode: {error}"));
    }

    changed();
    nav::collection_forgotten(name);
}

/// Asks for a name and a folder.
pub fn new_collection() {
    Dialog::new(
        "New collection",
        "A place to save videos to, in a folder of its own.",
        "Create",
    )
    .input(Input::text("Name"))
    .folder()
    .show_with_folder(|typed, folder| {
        match collections::create(&typed[0], folder) {
            Ok(name) => nav::toast(&format!("Created “{name}”")),
            Err(error) => nav::toast(&format!("Could not create the collection: {error}")),
        }
        changed();
    });
}

/// Makes a collection of the videos in a folder.
pub fn import_folder() {
    pick_folder(
        "Folder with videos",
        |path| match collections::import_folder(&path) {
            Ok((name, count)) => {
                nav::toast(&format!("Imported {} into “{name}”", videos(count)));
                changed();
                nav::open_collection(&name);
            }
            Err(error) => nav::toast(&format!("Could not import the folder: {error}")),
        },
    );
}

pub fn pick_folder(title: &str, on_pick: impl FnOnce(PathBuf) + 'static) {
    let options = FileDialogOptions {
        title: title.to_string(),
        ..FileDialogOptions::default()
    };
    app::later(move |_, tx| {
        tx.open_folder(options, |_: &mut app::App, answer, _| match answer {
            Ok(Some(path)) => on_pick(path),
            Ok(None) => {}
            Err(error) => nav::toast(&format!("Could not ask for the folder: {error}")),
        });
    });
}
