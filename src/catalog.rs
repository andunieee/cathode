//! What the players in the network can list and search, see `dlna` and `jellyfin`: the queue, the videos on disk,
//! the collections and the channels subscribed to. The videos that are not on disk are downloaded
//! when they are played, see `media`.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use tokio::sync::oneshot;

use crate::fetch::{Entry, Request, Response, SearchFilter, SearchSort, Source};
use crate::media::{hex, on_main};
use crate::{allowed, cache, channels, collections, muted, nav, profile, subscriptions};

pub const ROOT: &str = "0";
pub const QUEUE: &str = "queue";
const DOWNLOADED: &str = "downloaded";
pub const SUBSCRIPTIONS: &str = "subscriptions";
pub const LATEST: &str = "latest";
const CHANNEL_PREFIX: &str = "channel-";
/// Holds what the searches of YouTube found. It is not listed anywhere.
const FOUND: &str = "found";

/// The keys of the listings of these searches, so `nav` leaves them alone.
const KEY_PREFIX: &str = "dlna:";
/// How many videos a search of YouTube gives.
const FOUND_MAX: usize = 20;
/// How many videos of the subscriptions a search gives.
const MATCHES_MAX: usize = 200;
/// Players give up on an answer after 30 seconds.
const SEARCH_WAIT: Duration = Duration::from_secs(20);
/// How long the same search is answered with what was found before, like for its next page.
const SEARCH_KEEP: Duration = Duration::from_secs(10 * 60);
const SEARCHES_KEPT: usize = 10;

pub struct Item {
    /// The folder it is addressed in.
    pub folder: String,
    /// Names the video in addresses without telling where it is.
    pub key: String,
    pub entry: Entry,
    /// `None` until it is downloaded.
    pub path: Option<PathBuf>,
    /// Whether to tell if it is on disk, for the folders where not all of them are.
    pub marked: bool,
}

impl Item {
    pub fn title(&self) -> String {
        if self.marked && self.path.is_some() {
            format!("<cached> {}", self.entry.title)
        } else {
            self.entry.title.clone()
        }
    }
}

pub struct Folder {
    pub id: String,
    pub parent: String,
    pub title: String,
    pub count: Option<usize>,
}

pub struct Listing {
    pub folder: Folder,
    pub folders: Vec<Folder>,
    pub items: Vec<Item>,
}

struct Pending {
    query: String,
    restricted: bool,
    entries: Vec<Entry>,
    answer: oneshot::Sender<Vec<Entry>>,
}

struct Found {
    query: String,
    restricted: bool,
    at: Instant,
    entries: Vec<Entry>,
}

#[derive(Default)]
struct Searches {
    started: u64,
    pending: HashMap<u64, Pending>,
    found: VecDeque<Found>,
}

thread_local! {
    static SEARCHES: RefCell<Searches> = RefCell::new(Searches::default());
}

/// A short name for `text`, always the same one.
pub fn key_of(text: &str) -> String {
    hex(&Sha256::digest(text.as_bytes())[..10])
}

fn channel_folder(id: &str) -> String {
    format!("{CHANNEL_PREFIX}{}", key_of(id))
}

pub fn is_channel(folder: &str) -> bool {
    folder.starts_with(CHANNEL_PREFIX)
}

fn collection_folder(name: &str) -> String {
    format!("collection-{}", key_of(name))
}

fn shared_collections() -> Vec<String> {
    collections::counts()
        .into_iter()
        .map(|(name, _)| name)
        .filter(|name| !profile::restricted() || profile::allows_collection(name))
        .collect()
}

/// The files of the videos on disk, by video id.
fn files() -> HashMap<String, PathBuf> {
    let mut files = HashMap::new();
    for (name, _) in collections::counts() {
        for video in collections::get(&name).map_or(Vec::new(), |c| c.videos) {
            if video.path.exists() {
                files.insert(video.entry.id, video.path);
            }
        }
    }
    let (usual, others): (Vec<_>, Vec<_>) = cache::scan()
        .into_iter()
        .partition(|video| video.height.is_none());
    for video in others.into_iter().chain(usual) {
        files.insert(video.entry.id, video.path);
    }
    files
}

/// The videos of a folder that may be anywhere, on disk or not.
fn marked_items(folder: &str, entries: Vec<Entry>, files: &HashMap<String, PathBuf>) -> Vec<Item> {
    entries
        .into_iter()
        .filter(nav::video_allowed)
        .map(|entry| Item {
            folder: folder.to_string(),
            key: key_of(&entry.id),
            path: files
                .get(&entry.id)
                .cloned()
                .or_else(|| collections::local_path(&entry.id)),
            entry,
            marked: true,
        })
        .filter(|item| item.path.is_some() || !item.entry.url.is_empty())
        .collect()
}

fn listed(entries: Vec<Entry>) -> Vec<Entry> {
    entries
        .into_iter()
        .filter(|entry| !(nav::shorts_hidden() && entry.is_short()) && !muted::hides(entry))
        .collect()
}

fn downloaded() -> Vec<Item> {
    cache::scan()
        .into_iter()
        .filter(|video| nav::video_allowed(&video.entry))
        .map(|video| Item {
            folder: DOWNLOADED.to_string(),
            key: key_of(&video.stem),
            entry: video.entry,
            path: Some(video.path),
            marked: false,
        })
        .collect()
}

fn collection_items(name: &str) -> Vec<Item> {
    collections::get(name)
        .map_or(Vec::new(), |collection| collection.videos)
        .into_iter()
        .filter(|video| video.path.exists() && nav::video_allowed(&video.entry))
        .map(|video| Item {
            folder: collection_folder(name),
            key: key_of(&video.entry.id),
            entry: video.entry,
            path: Some(video.path),
            marked: false,
        })
        .collect()
}

fn found_entries() -> Vec<Entry> {
    SEARCHES.with_borrow(|searches| {
        searches
            .found
            .iter()
            .flat_map(|found| found.entries.clone())
            .collect()
    })
}

/// What is in a folder, on the main thread.
fn open(id: &str) -> Option<Listing> {
    let folder = |id: &str, parent: &str, title: &str, count| Folder {
        id: id.to_string(),
        parent: parent.to_string(),
        title: title.to_string(),
        count,
    };
    let videos = |parent: &str, title: &str, items: Vec<Item>| {
        Some(Listing {
            folder: folder(id, parent, title, Some(items.len())),
            folders: Vec::new(),
            items,
        })
    };
    match id {
        ROOT => {
            let channels = nav::kept_up_channels().len();
            let mut folders = vec![
                folder(QUEUE, ROOT, "Current queue", Some(open(QUEUE)?.items.len())),
                folder(DOWNLOADED, ROOT, "Downloaded", Some(downloaded().len())),
            ];
            if channels > 0 {
                folders.push(folder(SUBSCRIPTIONS, ROOT, "Subscriptions", None));
            }
            for name in shared_collections() {
                let count = collection_items(&name).len();
                folders.push(folder(&collection_folder(&name), ROOT, &name, Some(count)));
            }
            Some(Listing {
                folder: folder(ROOT, "-1", "Cathode", Some(folders.len())),
                folders,
                items: Vec::new(),
            })
        }
        QUEUE => videos(
            ROOT,
            "Current queue",
            marked_items(QUEUE, nav::queue_entries(), &files()),
        ),
        DOWNLOADED => videos(ROOT, "Downloaded", downloaded()),
        SUBSCRIPTIONS => {
            let mut channels = nav::kept_up_channels();
            channels.sort_by_key(|(_, name)| name.to_lowercase());
            let mut folders = Vec::new();
            if !profile::restricted() {
                folders.push(folder(LATEST, SUBSCRIPTIONS, "Latest videos", None));
            }
            folders.extend(channels.iter().map(|(id, name)| {
                let title = if name.is_empty() { id } else { name };
                folder(&channel_folder(id), SUBSCRIPTIONS, title, None)
            }));
            Some(Listing {
                folder: folder(SUBSCRIPTIONS, ROOT, "Subscriptions", Some(folders.len())),
                folders,
                items: Vec::new(),
            })
        }
        LATEST => videos(
            SUBSCRIPTIONS,
            "Latest videos",
            marked_items(LATEST, listed(subscriptions::feed()), &files()),
        ),
        FOUND => videos(
            ROOT,
            "Found",
            marked_items(FOUND, found_entries(), &files()),
        ),
        _ if is_channel(id) => {
            let (channel, name) = nav::kept_up_channels()
                .into_iter()
                .find(|(channel, _)| channel_folder(channel) == id)?;
            let entries = listed(channels::videos(&channel));
            videos(SUBSCRIPTIONS, &name, marked_items(id, entries, &files()))
        }
        _ => {
            let name = shared_collections()
                .into_iter()
                .find(|name| collection_folder(name) == id)?;
            videos(ROOT, &name, collection_items(&name))
        }
    }
}

/// What is in a folder. The outer `None` is for when the app doesn't answer.
pub async fn listing(id: &str) -> Option<Option<Listing>> {
    let id = id.to_string();
    on_main(move || open(&id)).await
}

pub async fn find(folder: &str, key: &str) -> Option<Item> {
    listing(folder)
        .await??
        .items
        .into_iter()
        .find(|item| item.key == key)
}

/// The id of the folder whose `key_of` starts like this.
pub async fn folder_of(start: &str) -> Option<String> {
    let start = start.to_string();
    on_main(move || {
        [ROOT, QUEUE, DOWNLOADED, SUBSCRIPTIONS, LATEST, FOUND]
            .map(String::from)
            .into_iter()
            .chain(shared_collections().iter().map(|n| collection_folder(n)))
            .chain(
                nav::kept_up_channels()
                    .iter()
                    .map(|(id, _)| channel_folder(id)),
            )
            .find(|id| key_of(id).starts_with(&start))
    })
    .await?
}

/// The channel a folder is of.
pub async fn channel_of(folder: &str) -> Option<String> {
    let folder = folder.to_string();
    on_main(move || {
        nav::kept_up_channels()
            .into_iter()
            .map(|(id, _)| id)
            .find(|id| channel_folder(id) == folder)
    })
    .await?
}

/// The newest videos of the subscriptions, each in the folder of its channel.
pub async fn feed() -> Option<Vec<Item>> {
    on_main(|| {
        let files = files();
        let mut items: Vec<Item> = nav::kept_up_channels()
            .iter()
            .flat_map(|(id, _)| {
                let newest = if profile::restricted() {
                    channels::newest(id)
                } else {
                    subscriptions::latest(id)
                };
                marked_items(&channel_folder(id), listed(newest), &files)
            })
            .collect();
        items.sort_by_key(|item| std::cmp::Reverse(item.entry.published));
        items
    })
    .await
}

/// What changes most: the queue, the downloads and the latest videos.
pub async fn recent() -> Option<Vec<Listing>> {
    on_main(|| {
        [ROOT, QUEUE, DOWNLOADED, LATEST]
            .into_iter()
            .filter_map(open)
            .collect()
    })
    .await
}

// Searching

fn matches(words: &[String], entry: &Entry) -> bool {
    let text = format!("{} {}", entry.title, entry.channel).to_lowercase();
    words.iter().all(|word| text.contains(word.as_str()))
}

/// Searches a folder and those inside it, and YouTube too from the root if asked for.
pub async fn search(folder: &str, query: &str, youtube: bool) -> Option<Option<Vec<Item>>> {
    let words: Vec<String> = query
        .to_lowercase()
        .split_whitespace()
        .map(String::from)
        .collect();

    let scope = folder.to_string();
    let (mut items, channels, shorts) = match on_main(move || {
        let mut items = Vec::new();
        let mut channels = Vec::new();
        if scope == ROOT {
            items = open(QUEUE)?.items;
            items.extend(downloaded());
            for name in shared_collections() {
                items.extend(collection_items(&name));
            }
        }
        if scope == ROOT || scope == SUBSCRIPTIONS {
            channels = nav::kept_up_channels();
        } else {
            items = open(&scope)?.items;
        }
        Some((items, channels, !nav::shorts_hidden()))
    })
    .await?
    {
        Some(found) => found,
        None => return Some(None),
    };
    items.retain(|item| matches(&words, &item.entry));

    if !words.is_empty() {
        // Read from the files, there can be too many for the main thread.
        let matching = tokio::task::spawn_blocking(move || {
            let mut matching: Vec<(String, Entry)> = Vec::new();
            for (id, _) in channels {
                let folder = channel_folder(&id);
                matching.extend(
                    channels::saved_videos(&id)
                        .into_iter()
                        .filter(|entry| matches(&words, entry) && (shorts || !entry.is_short()))
                        .map(|entry| (folder.clone(), entry)),
                );
            }
            matching.sort_by_key(|(_, entry)| std::cmp::Reverse(entry.published));
            matching.truncate(MATCHES_MAX);
            matching
        })
        .await
        .ok()?;
        let found = if youtube && folder == ROOT {
            search_youtube(query).await
        } else {
            Vec::new()
        };
        let more = on_main(move || {
            let files = files();
            let mut items = Vec::new();
            for (folder, entry) in matching {
                items.extend(marked_items(&folder, listed(vec![entry]), &files));
            }
            items.extend(marked_items(FOUND, found, &files));
            items
        })
        .await?;
        items.extend(more);
    }

    let mut seen = HashSet::new();
    items.retain(|item| seen.insert(item.entry.id.clone()));
    for item in &mut items {
        item.marked = true;
    }
    Some(Some(items))
}

async fn search_youtube(query: &str) -> Vec<Entry> {
    let query = query.to_string();
    let Some((id, mut answer)) = on_main(move || start(query)).await else {
        return Vec::new();
    };
    if let Ok(answer) = tokio::time::timeout(SEARCH_WAIT, &mut answer).await {
        return answer.unwrap_or_default();
    }
    on_main(move || finish(id)).await;
    answer.await.unwrap_or_default()
}

fn start(query: String) -> (u64, oneshot::Receiver<Vec<Entry>>) {
    let restricted = profile::restricted();
    let (answer, receiver) = oneshot::channel();
    let id = SEARCHES.with_borrow_mut(|searches| {
        searches.started += 1;
        let id = searches.started;
        let before = searches.found.iter().find(|found| {
            found.query == query
                && found.restricted == restricted
                && found.at.elapsed() < SEARCH_KEEP
        });
        if let Some(found) = before {
            let _ = answer.send(found.entries.clone());
            return None;
        }
        let pending = Pending {
            query: query.clone(),
            restricted,
            entries: Vec::new(),
            answer,
        };
        searches.pending.insert(id, pending);
        Some(id)
    });
    let Some(id) = id else {
        return (0, receiver);
    };
    if restricted {
        allowed::start(
            &query,
            Box::new(move |entries, done| receive(id, entries, done)),
        );
    } else {
        nav::send(Request::Listing {
            key: format!("{KEY_PREFIX}{id}"),
            source: Source::Search {
                query,
                sort: SearchSort::Relevance,
                filter: SearchFilter::None,
            },
        });
    }
    (id, receiver)
}

fn receive(id: u64, entries: Vec<Entry>, done: bool) {
    let enough = SEARCHES.with_borrow_mut(|searches| {
        let Some(pending) = searches.pending.get_mut(&id) else {
            return false;
        };
        pending
            .entries
            .extend(entries.into_iter().filter(|entry| !muted::hides(entry)));
        pending.entries.truncate(FOUND_MAX);
        pending.entries.len() == FOUND_MAX
    });
    if done || enough {
        finish(id);
    }
}

/// Answers a search with what was found so far.
fn finish(id: u64) {
    SEARCHES.with_borrow_mut(|searches| {
        let Some(pending) = searches.pending.remove(&id) else {
            return;
        };
        if !pending.entries.is_empty() {
            searches.found.push_front(Found {
                query: pending.query,
                restricted: pending.restricted,
                at: Instant::now(),
                entries: pending.entries.clone(),
            });
            searches.found.truncate(SEARCHES_KEPT);
        }
        let _ = pending.answer.send(pending.entries);
    });
}

/// Takes the responses to the searches of the players, hands back the others.
pub fn intercept(response: Response) -> Option<Response> {
    let id = match &response {
        Response::Entries { key, .. }
        | Response::Channels { key, .. }
        | Response::ListingDone { key, .. } => key.strip_prefix(KEY_PREFIX),
        _ => None,
    };
    let Some(id) = id.and_then(|id| id.parse().ok()) else {
        return Some(response);
    };
    match response {
        Response::Entries { entries, .. } => receive(id, entries, false),
        Response::ListingDone { error, .. } => {
            if let Some(error) = error {
                crate::log::warning!("The search of a player failed: {error}");
            }
            finish(id);
        }
        _ => {}
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_and_channels_are_matched() {
        let mut entry = collections::local_entry(std::path::Path::new("/a/Two Cats.mp4"));
        entry.channel = "Animals".to_string();
        let matches = |text: &str| matches(&[text.to_string()], &entry);
        assert!(matches("cats") && matches("animals") && !matches("dogs"));
    }

    #[test]
    fn only_the_mixed_folders_mark_what_is_on_disk() {
        let mut item = Item {
            folder: QUEUE.to_string(),
            key: String::new(),
            entry: collections::local_entry(std::path::Path::new("/a/Cats.mp4")),
            path: Some("/a/Cats.mp4".into()),
            marked: true,
        };
        assert_eq!(item.title(), "<cached> Cats");
        item.marked = false;
        assert_eq!(item.title(), "Cats");
        item.marked = true;
        item.path = None;
        assert_eq!(item.title(), "Cats");
    }
}
