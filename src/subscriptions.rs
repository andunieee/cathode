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
    let mut latest: HashMap<String, Vec<Entry>> =
        serde_json::from_slice(&bytes).unwrap_or_else(|error| {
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

/// Adds the channels that are not already there, and returns them.
pub fn subscribe_all(subscriptions: Vec<Subscription>) -> Result<Vec<Subscription>, String> {
    with(|state| {
        let added: Vec<Subscription> = subscriptions
            .into_iter()
            .filter(|s| !state.list.iter().any(|kept| kept.id == s.id))
            .collect();
        if !added.is_empty() {
            state.list.extend(added.iter().cloned());
            save(&state.list)?;
        }
        Ok(added)
    })
}

/// Reads the YouTube channels of a file exported from elsewhere: the CSV of Google Takeout, the
/// JSON of NewPipe or Invidious, the profiles of FreeTube (a JSON object per line) or a
/// `subscriptions.json` of this app. Lines that are not JSON are taken as CSV rows, whose channel
/// is the field with its id or URL and whose name is the first other field that is not a URL, so
/// the header and the order of the columns don't matter. The name is empty for the channels that
/// come without one, like the ones of Invidious, which has their ids only.
pub fn parse_import(text: &str) -> Vec<Subscription> {
    let text = text.trim_start_matches('\u{feff}');
    let mut found = Vec::new();
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(value) => json_subscriptions(&value, &mut found),
        Err(_) => {
            for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
                match serde_json::from_str::<serde_json::Value>(line) {
                    Ok(value) => json_subscriptions(&value, &mut found),
                    Err(_) => found.extend(csv_subscription(line)),
                }
            }
        }
    }
    // The first of each channel is kept, with the name of a later one if it has none.
    let mut unique: Vec<Subscription> = Vec::new();
    for subscription in found {
        match unique.iter_mut().find(|s| s.id == subscription.id) {
            Some(kept) if kept.name.is_empty() => kept.name = subscription.name,
            Some(_) => {}
            None => unique.push(subscription),
        }
    }
    unique
}

fn json_subscriptions(value: &serde_json::Value, found: &mut Vec<Subscription>) {
    let items = match value {
        serde_json::Value::Array(items) => items,
        serde_json::Value::Object(object) => match object.get("subscriptions") {
            Some(serde_json::Value::Array(items)) => items,
            _ => return,
        },
        _ => return,
    };
    for item in items {
        // Invidious has the ids of the channels only.
        if let Some(id) = item.as_str().and_then(channel_id) {
            found.push(Subscription {
                id,
                name: String::new(),
                language: None,
            });
            continue;
        }
        let field = |keys: &[&str]| {
            keys.iter()
                .find_map(|key| item.get(*key)?.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        };
        let id = field(&["id", "channel_id", "channelId", "url"]).and_then(channel_id);
        let name = field(&["name", "title", "channel_name", "channelName", "author"]);
        if let Some(id) = id {
            found.push(Subscription {
                id,
                name: name.unwrap_or_default().to_string(),
                language: field(&["language"]).map(str::to_string),
            });
        }
    }
}

fn csv_subscription(line: &str) -> Option<Subscription> {
    let fields = csv_fields(line);
    let (index, id) = fields
        .iter()
        .enumerate()
        .find_map(|(i, field)| Some((i, channel_id(field)?)))?;
    let name = fields.iter().enumerate().find_map(|(i, field)| {
        let field = field.trim();
        (i != index && !field.is_empty() && !field.contains("://")).then_some(field)
    });
    Some(Subscription {
        id,
        name: name.unwrap_or_default().to_string(),
        language: None,
    })
}

/// The fields of a CSV row, which may be quoted, with `""` for a quote inside them.
fn csv_fields(line: &str) -> Vec<String> {
    let mut fields = vec![String::new()];
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                chars.next();
                fields.last_mut().unwrap().push('"');
            }
            '"' => quoted = !quoted,
            ',' if !quoted => fields.push(String::new()),
            c => fields.last_mut().unwrap().push(c),
        }
    }
    fields
}

/// The id of a YouTube channel, as the app has it, from the id given as such or in the URL of
/// the channel.
fn channel_id(text: &str) -> Option<String> {
    let text = crate::fetch::bare_id(text.trim());
    let id = match text.split_once("/channel/") {
        Some((_, rest)) => rest.split(['/', '?', '#']).next()?,
        None => text,
    };
    let valid = id.len() == 24
        && id.starts_with("UC")
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    valid.then(|| crate::fetch::youtube_id(id))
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

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: &str = "UCaaaaaaaaaaaaaaaaaaaaaa";
    const TWO: &str = "UCbbbbbbbbbbbbbbbbbbbbbb";

    /// The ids as the app has them, without the prefix, to compare with the ones above.
    fn ids_and_names(list: Vec<Subscription>) -> Vec<(String, String)> {
        list.into_iter()
            .map(|s| (crate::fetch::bare_id(&s.id).to_string(), s.name))
            .collect()
    }

    fn expected(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(id, name)| (id.to_string(), name.to_string()))
            .collect()
    }

    #[test]
    fn takeout_csv() {
        let csv = format!(
            "\u{feff}Channel Id,Channel Url,Channel Title\n\
             {ONE},http://www.youtube.com/channel/{ONE},One\n\
             {TWO},http://www.youtube.com/channel/{TWO},\"Two, \"\"the\"\" second\"\n\n"
        );
        assert_eq!(
            ids_and_names(parse_import(&csv)),
            expected(&[(ONE, "One"), (TWO, "Two, \"the\" second")])
        );
    }

    #[test]
    fn newpipe_json() {
        let json = format!(
            r#"{{"app_version":"0.27.0","subscriptions":[
                {{"service_id":0,"url":"https://www.youtube.com/channel/{ONE}","name":"One"}},
                {{"service_id":1,"url":"https://soundcloud.com/someone","name":"Elsewhere"}},
                {{"service_id":0,"url":"https://www.youtube.com/channel/{ONE}","name":"Again"}}
            ]}}"#
        );
        assert_eq!(
            ids_and_names(parse_import(&json)),
            expected(&[(ONE, "One")])
        );
    }

    #[test]
    fn freetube_profiles() {
        let db = format!(
            "{{\"name\":\"All Channels\",\"subscriptions\":[{{\"id\":\"{ONE}\",\"name\":\"One\"}},{{\"id\":\"{TWO}\",\"name\":\"Two\"}}],\"_id\":\"allChannels\"}}\n\
             {{\"name\":\"Music\",\"subscriptions\":[{{\"id\":\"{TWO}\",\"name\":\"Two\"}}],\"_id\":\"music\"}}\n"
        );
        assert_eq!(
            ids_and_names(parse_import(&db)),
            expected(&[(ONE, "One"), (TWO, "Two")])
        );
    }

    #[test]
    fn invidious_json() {
        let json = format!(
            r#"{{"subscriptions":["{ONE}","{TWO}"],"watch_history":[],"preferences":{{}}}}"#
        );
        assert_eq!(
            ids_and_names(parse_import(&json)),
            expected(&[(ONE, ""), (TWO, "")])
        );
    }

    #[test]
    fn names_found_later() {
        let lines = format!("{ONE}\nhttps://www.youtube.com/channel/{ONE},One\n{TWO}\n");
        assert_eq!(
            ids_and_names(parse_import(&lines)),
            expected(&[(ONE, "One"), (TWO, "")])
        );
    }

    #[test]
    fn own_file() {
        let file = File {
            subscriptions: vec![Subscription {
                id: crate::fetch::youtube_id(ONE),
                name: "One".to_string(),
                language: Some("it".to_string()),
            }],
        };
        let json = serde_json::to_string(&file).unwrap();
        assert_eq!(parse_import(&json), file.subscriptions);
    }

    #[test]
    fn nothing_to_import() {
        assert!(parse_import("").is_empty());
        assert!(parse_import("just some text\nand more").is_empty());
        assert!(parse_import(r#"{"subscriptions":["not a channel"]}"#).is_empty());
    }
}
