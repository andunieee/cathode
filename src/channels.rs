//! The videos of channels, kept in the cache directory once they have all been listed (as many as
//! a listing goes to): a file for each channel in `channels/`. Then only the videos uploaded
//! since are asked for, and merged in. The subscriptions are kept up to date on every start and
//! every quarter of an hour, the other channels when their page is visited.
//! The languages chosen by the user for some channels, over the one the channel is in, live in
//! `channel_languages.json` in the config directory.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::fetch::{Entry, RUMBLE_PREFIX, bare_id};

/// How many of a channel's newest videos the feed of the subscriptions shows.
const LATEST_PER_CHANNEL: usize = 15;

#[derive(Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Channel {
    /// The language of the channel, taken from its latest video, which its titles are asked for
    /// in. YouTube has none for channels.
    #[serde(skip_serializing_if = "Option::is_none")]
    language: Option<String>,
    /// Newest first.
    videos: Vec<Entry>,
}

#[derive(Default)]
struct State {
    /// The channels read from their file so far, or listed.
    channels: HashMap<String, Channel>,
    /// The videos received so far for the request going on of a channel: the top of its
    /// listing, newest first.
    received: HashMap<String, Vec<Entry>>,
    /// Channels that changed since their file was written.
    unsaved: HashSet<String>,
    /// Channels whose videos were asked for and haven't all come yet, with their names, which
    /// the listings may not repeat.
    pending: HashMap<String, String>,
    /// Why the last attempt failed, for the channels it did.
    failed: HashMap<String, String>,
    /// The languages the user chose for channels, by id.
    chosen: HashMap<String, String>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    STATE.with(|state| f(&mut state.borrow_mut()))
}

/// The file of a channel, named after its id. Rumble's ids have slashes, so they are named after
/// a hash of it instead.
fn path(id: &str) -> PathBuf {
    let name = match id.strip_prefix(RUMBLE_PREFIX) {
        Some(rest) => {
            use sha2::{Digest, Sha256};

            let hash: String = Sha256::digest(rest.as_bytes())
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            format!("rumble_{hash}")
        }
        None => format!("yt_{}", bare_id(id)),
    };
    crate::paths::cache()
        .join("channels")
        .join(format!("{name}.json"))
}

fn chosen_path() -> PathBuf {
    crate::paths::config().join("channel_languages.json")
}

pub fn init() {
    let path = chosen_path();
    let chosen = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
            crate::log::warning!("Cannot read {}: {error}", path.display());
            HashMap::new()
        }),
        Err(_) => HashMap::new(),
    };
    with(|state| state.chosen = chosen);
}

/// Written aside and renamed so a crash can't leave a half-written file.
fn write(path: &Path, bytes: Vec<u8>) -> Result<(), String> {
    std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, bytes).map_err(|e| e.to_string())?;
    std::fs::rename(temporary, path).map_err(|e| e.to_string())
}

fn save(id: &str, channel: &Channel) {
    let saved = serde_json::to_vec(channel)
        .map_err(|e| e.to_string())
        .and_then(|bytes| write(&path(id), bytes));
    if let Err(error) = saved {
        crate::log::warning!("Cannot save the videos of {id}: {error}");
    }
}

/// A channel, read from its file the first time.
fn channel<'a>(state: &'a mut State, id: &str) -> &'a mut Channel {
    state
        .channels
        .entry(id.to_string())
        .or_insert_with(|| read(id))
}

fn read(id: &str) -> Channel {
    let path = path(id);
    let Ok(bytes) = std::fs::read(&path) else {
        return Channel::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_else(|error| {
        crate::log::warning!("Cannot read {}: {error}", path.display());
        Channel::default()
    })
}

/// The videos in the file of a channel, from any thread.
pub fn saved_videos(id: &str) -> Vec<Entry> {
    read(id).videos
}

/// Whether all the videos of the channel were listed once, so only new ones are to be asked for.
pub fn is_cached(id: &str) -> bool {
    path(id).exists()
}

/// All the videos kept of a channel, newest first.
pub fn videos(id: &str) -> Vec<Entry> {
    with(|state| channel(state, id).videos.clone())
}

/// The newest videos of a channel, the ones the feed of the subscriptions shows.
pub fn newest(id: &str) -> Vec<Entry> {
    with(|state| {
        let videos = &channel(state, id).videos;
        videos[..videos.len().min(LATEST_PER_CHANNEL)].to_vec()
    })
}

pub fn language(id: &str) -> Option<String> {
    with(|state| channel(state, id).language.clone())
}

/// The language the user chose for a channel, over the one it is in.
pub fn chosen_language(id: &str) -> Option<String> {
    with(|state| state.chosen.get(id).cloned())
}

/// Chooses the language of a channel, or goes back to the one it is in with `None`.
pub fn choose_language(id: &str, language: Option<String>) -> Result<(), String> {
    with(|state| {
        match language {
            Some(language) => state.chosen.insert(id.to_string(), language),
            None => state.chosen.remove(id),
        };
        let bytes = serde_json::to_vec_pretty(&state.chosen).map_err(|e| e.to_string())?;
        write(&chosen_path(), bytes)
    })
}

/// Forgets that all the videos of a channel were listed, so that they are all asked for again,
/// like after the language of their titles changed. They are still shown until they come.
pub fn uncache(id: &str) {
    if let Err(error) = std::fs::remove_file(path(id))
        && error.kind() != std::io::ErrorKind::NotFound
    {
        crate::log::warning!("Cannot delete the videos of {id}: {error}");
    }
}

/// Keeps the language found for a channel, written with its videos.
pub fn set_language(id: &str, language: String) {
    with(|state| {
        channel(state, id).language = Some(language);
        state.unsaved.insert(id.to_string());
    });
}

/// From when on the videos of a channel whose newest ones are `newest` are to be asked for, in
/// seconds since the epoch: `None` for all of them, if they haven't all been listed yet.
///
/// The dates are worked out from what YouTube shows ("3 weeks ago"), which is rounded down, so a
/// video may be up to as old again as it is said to be: one listed as uploaded 3 weeks ago may
/// be 5 weeks old. The newest one known may then be older than it seems, and videos uploaded
/// after it seem older than it, so they are asked for from as far back again, a day at least.
pub fn after(id: &str, newest: &[Entry]) -> Option<i64> {
    if !is_cached(id) {
        return None;
    }
    let newest = newest.iter().filter_map(|entry| entry.published).max()?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64);
    const DAY: i64 = 24 * 60 * 60;
    Some(newest - (now - newest).max(DAY))
}

/// Notes that the videos of the channel are being asked for. False if that is already going on.
pub fn start(id: &str, name: &str) -> bool {
    with(|state| {
        if state.pending.contains_key(id) {
            return false;
        }
        state.pending.insert(id.to_string(), name.to_string());
        true
    })
}

pub fn is_pending(id: &str) -> bool {
    with(|state| state.pending.contains_key(id))
}

/// Why the last attempt to list the channel failed, if it did.
pub fn failure(id: &str) -> Option<String> {
    with(|state| state.failed.get(id).cloned())
}

/// Merges in videos of a channel that follow the ones received before for the same request,
/// from the top of its listing.
pub fn receive(id: &str, mut entries: Vec<Entry>) {
    with(|state| {
        let Some(name) = state.pending.get(id) else {
            return;
        };
        for entry in &mut entries {
            if entry.channel.is_empty() {
                entry.channel = name.clone();
            }
            if entry.channel_id.is_empty() {
                entry.channel_id = id.to_string();
            }
            for channel in &mut entry.channels {
                if channel.id.is_empty() && channel.name == entry.channel {
                    channel.id = entry.channel_id.clone();
                }
            }
        }

        let received = state.received.entry(id.to_string()).or_default();
        received.extend(entries);
        let received = received.clone();
        let known = &mut channel(state, id).videos;
        let merged = merge(&received, known);
        if *known != merged {
            *known = merged;
            state.unsaved.insert(id.to_string());
        }
    });
}

/// The top of a channel's listing, put over the videos known of it. The ones that are in both
/// are taken from the listing, which has their views now. The others known are older than all
/// the listed ones, except for videos taken down since, which are kept anyway.
fn merge(top: &[Entry], known: &[Entry]) -> Vec<Entry> {
    let listed: HashSet<&str> = top.iter().map(|entry| entry.id.as_str()).collect();
    top.iter()
        .chain(
            known
                .iter()
                .filter(|entry| !listed.contains(entry.id.as_str())),
        )
        .cloned()
        .collect()
}

/// The request for the videos of a channel is over. They are only written once all of them were
/// received, so that a listing that failed or was stopped halfway is asked for again from the
/// start.
pub fn finish(id: &str, error: Option<String>) {
    with(|state| {
        state.pending.remove(id);
        state.received.remove(id);
        if let Some(error) = error {
            state.failed.insert(id.to_string(), error);
            return;
        }
        state.failed.remove(id);
        // Written even when nothing is new, which tells that all of them were listed.
        if state.unsaved.remove(id) || !is_cached(id) {
            save(id, channel(state, id));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, views: u64) -> Entry {
        Entry {
            id: id.to_string(),
            url: String::new(),
            title: id.to_string(),
            channel: String::new(),
            channel_id: String::new(),
            channels: Vec::new(),
            duration: None,
            views: Some(views),
            published: None,
        }
    }

    fn ids(entries: &[Entry]) -> Vec<&str> {
        entries.iter().map(|entry| entry.id.as_str()).collect()
    }

    #[test]
    fn the_top_of_the_listing_goes_over_what_is_known() {
        let known = [entry("c", 1), entry("b", 1), entry("a", 1)];
        let merged = merge(&[entry("e", 2), entry("d", 2), entry("c", 2)], &known);
        assert_eq!(ids(&merged), ["e", "d", "c", "b", "a"]);
        assert_eq!(merged[2].views, Some(2));

        // A listing received a page at a time, over a part of it received before.
        let merged = merge(&[entry("c", 2), entry("b", 2)], &[entry("c", 1)]);
        assert_eq!(ids(&merged), ["c", "b"]);
    }

    #[test]
    fn files_are_named_after_the_id() {
        let name = |id: &str| path(id).file_name().unwrap().to_str().unwrap().to_string();
        assert_eq!(name("UCabc-_1"), "yt_UCabc-_1.json");
        let rumble = name("rumble:c/Some");
        assert!(rumble.starts_with("rumble_") && !rumble.contains('/') && !rumble.contains(':'));
    }
}
