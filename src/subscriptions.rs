//! The local subscriptions: channels followed without an account. They live in
//! `subscriptions.json` in the config directory of the app. Their videos are kept with the
//! other channels' (see `channels`), and the newest ones of each in `feed_v1.json` in the cache
//! directory, so the feed can be shown right away on start without reading all of them.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::channels;
use crate::fetch::Entry;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Subscription {
    pub id: String,
    pub name: String,
    /// The language of the channel, taken from its latest video, which its titles are asked for
    /// in. YouTube has none for channels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct File {
    subscriptions: Vec<Subscription>,
}

#[derive(Default)]
struct State {
    list: Vec<Subscription>,
    /// The newest videos of each channel, the ones of the feed, newest first.
    latest: HashMap<String, Vec<Entry>>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    STATE.with(|state| f(&mut state.borrow_mut()))
}

fn path() -> PathBuf {
    crate::paths::config().join("subscriptions.json")
}

fn latest_path() -> PathBuf {
    crate::paths::cache().join("feed_v1.json")
}

/// Written aside and renamed so a crash can't leave a half-written file.
fn write(path: &Path, bytes: Vec<u8>) -> Result<(), String> {
    std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, bytes).map_err(|e| e.to_string())?;
    std::fs::rename(temporary, path).map_err(|e| e.to_string())
}

fn save(list: &[Subscription]) -> Result<(), String> {
    let file = File {
        subscriptions: list.to_vec(),
    };
    let bytes = serde_json::to_vec_pretty(&file).map_err(|e| e.to_string())?;
    write(&path(), bytes)
}

fn save_latest(latest: &HashMap<String, Vec<Entry>>) {
    let saved = serde_json::to_vec(latest)
        .map_err(|e| e.to_string())
        .and_then(|bytes| write(&latest_path(), bytes));
    if let Err(error) = saved {
        crate::log::warning!("Cannot save the latest videos of the subscriptions: {error}");
    }
}

/// The latest videos kept from the last run, for the channels still subscribed to.
fn load_latest(list: &[Subscription]) -> HashMap<String, Vec<Entry>> {
    let path = latest_path();
    let Ok(bytes) = std::fs::read(&path) else {
        return HashMap::new();
    };
    let mut latest: HashMap<String, Vec<Entry>> = serde_json::from_slice(&bytes)
        .unwrap_or_else(|error| {
            crate::log::warning!("Cannot read {}: {error}", path.display());
            HashMap::new()
        });
    latest.retain(|id, _| list.iter().any(|s| s.id == *id));
    latest
}

pub fn init() {
    let path = path();
    let list = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice::<File>(&bytes)
            .map(|file| file.subscriptions)
            .unwrap_or_else(|error| {
                crate::log::warning!("Cannot read {}: {error}", path.display());
                Vec::new()
            }),
        Err(_) => Vec::new(),
    };
    let latest = load_latest(&list);
    with(|state| {
        state.list = list;
        state.latest = latest;
    });
}

pub fn list() -> Vec<Subscription> {
    with(|state| state.list.clone())
}

pub fn is_subscribed(id: &str) -> bool {
    with(|state| state.list.iter().any(|s| s.id == id))
}

/// Keeps the language found for a channel.
pub fn set_language(id: &str, language: String) {
    with(|state| {
        if let Some(subscription) = state.list.iter_mut().find(|s| s.id == id) {
            subscription.language = Some(language);
            if let Err(error) = save(&state.list) {
                crate::log::warning!("Cannot save the subscriptions: {error}");
            }
        }
    });
}

pub fn language(id: &str) -> Option<String> {
    with(|state| state.list.iter().find(|s| s.id == id)?.language.clone())
}

/// Does nothing if the channel is already there.
pub fn subscribe(subscription: Subscription) -> Result<(), String> {
    with(|state| {
        if state.list.iter().any(|s| s.id == subscription.id) {
            return Ok(());
        }
        state.list.push(subscription);
        save(&state.list)
    })
}

pub fn unsubscribe(id: &str) -> Result<(), String> {
    with(|state| {
        state.list.retain(|s| s.id != id);
        if state.latest.remove(id).is_some() {
            save_latest(&state.latest);
        }
        save(&state.list)
    })
}

/// How many of the channels are being checked.
pub fn pending_count() -> usize {
    with(|state| {
        state
            .list
            .iter()
            .filter(|s| channels::is_pending(&s.id))
            .count()
    })
}

/// The newest videos of a channel, kept for the feed. They come from `channels::newest`.
pub fn latest(id: &str) -> Vec<Entry> {
    with(|state| state.latest.get(id).cloned().unwrap_or_default())
}

/// Takes the newest videos of a subscribed channel, for the feed.
pub fn set_latest(id: &str, entries: Vec<Entry>) {
    with(|state| {
        if !state.list.iter().any(|s| s.id == id) || state.latest.get(id) == Some(&entries) {
            return;
        }
        state.latest.insert(id.to_string(), entries);
        save_latest(&state.latest);
    });
}

/// How many channels could not be refreshed, and why for one of them.
pub fn failures() -> (usize, Option<String>) {
    let failed: Vec<String> = with(|state| {
        state
            .list
            .iter()
            .filter_map(|s| channels::failure(&s.id))
            .collect()
    });
    (failed.len(), failed.into_iter().next())
}

/// The latest videos of every channel, newest first. The dates of listings are only approximate
/// (they are worked out from "3 days ago"), so videos of the same day stay in the order of
/// their channel's listing.
pub fn feed() -> Vec<Entry> {
    with(|state| {
        let mut entries: Vec<Entry> = state
            .list
            .iter()
            .filter_map(|s| state.latest.get(&s.id))
            .flatten()
            .cloned()
            .collect();
        entries.sort_by_key(|b| std::cmp::Reverse(b.published));
        entries
    })
}
