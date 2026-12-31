//! Shares videos with the peers and groups of the flipflop running on this computer, and queues
//! the ones that arrive in it, all through its command line.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::mpsc::{Sender, channel};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::process::Command;

use crate::app;
use crate::fetch::Entry;
use crate::nav;
use crate::settings;

const POLL: Duration = Duration::from_secs(5);
const TIMEOUT: Duration = Duration::from_secs(15);
/// How many texts of each group are remembered.
const REMEMBERED: usize = 10;
/// The exit status of `flipflop --no-start` when no flipflop is running.
const NOT_RUNNING: i32 = 3;

#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub id: String,
    pub name: String,
    /// A single paired peer instead of a group.
    pub peer: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Status {
    NotRunning,
    Failed(String),
    Running(Vec<Target>),
}

thread_local! {
    static STATUS: RefCell<Status> = const { RefCell::new(Status::NotRunning) };
}

static CHECKS: OnceLock<Sender<()>> = OnceLock::new();

#[derive(Deserialize)]
struct Groups {
    groups: Vec<Group>,
}

#[derive(Deserialize)]
struct Group {
    id: String,
    name: String,
    peer: Option<String>,
}

#[derive(Deserialize)]
struct Texts {
    texts: Vec<Text>,
}

#[derive(Deserialize)]
struct Text {
    id: String,
    group: String,
    name: String,
    text: String,
    /// In milliseconds, by the clock of the sender.
    ts: i64,
    mine: bool,
}

#[derive(Deserialize)]
struct Sent {
    queued: bool,
}

/// The latest texts of a group, so that each is only looked at once. Older ones are ignored.
#[derive(Serialize, Deserialize)]
struct Known {
    since: i64,
    /// By time and id.
    texts: BTreeSet<(i64, String)>,
}

impl Known {
    fn is_new(&self, text: &(i64, String)) -> bool {
        let too_old = self.texts.len() >= REMEMBERED && self.texts.first() > Some(text);
        text.0 >= self.since && !too_old && !self.texts.contains(text)
    }
}

type Seen = HashMap<String, Known>;

fn binary() -> Option<PathBuf> {
    // What the desktop starts may not have the PATH of the shell.
    crate::tools::find("flipflop").or_else(|| {
        let name = format!("flipflop{}", std::env::consts::EXE_SUFFIX);
        let home = dirs::home_dir()?;
        [".cargo/bin", ".local/bin"]
            .iter()
            .map(|dir| home.join(dir).join(&name))
            .find(|path| path.is_file())
    })
}

pub fn available() -> bool {
    binary().is_some()
}

pub fn status() -> Status {
    STATUS.with_borrow(Status::clone)
}

/// Who videos can be sent to, `None` while there is no flipflop to send them.
pub fn targets() -> Option<Vec<Target>> {
    match status() {
        Status::Running(targets) => Some(targets),
        _ => None,
    }
}

async fn ask<T: DeserializeOwned>(args: &[&str]) -> Result<T, Status> {
    let failed = |error: String| Status::Failed(error);
    let binary = binary().ok_or(Status::NotRunning)?;
    let mut command = Command::new(binary);
    #[cfg(windows)]
    command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    command
        .args(["--json", "--no-start"])
        .args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(TIMEOUT, command.output())
        .await
        .map_err(|_| failed("it took too long".to_string()))?
        .map_err(|e| failed(e.to_string()))?;
    if output.status.code() == Some(NOT_RUNNING) {
        return Err(Status::NotRunning);
    }
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr);
        let line = error.lines().find(|line| !line.trim().is_empty());
        let line = line.unwrap_or("it failed").trim();
        return Err(failed(if line.contains("unexpected argument") {
            "it is too old, update it and restart it".to_string()
        } else {
            line.trim_start_matches("Error: ").to_string()
        }));
    }
    serde_json::from_slice(&output.stdout).map_err(|e| failed(e.to_string()))
}

fn seen_path() -> PathBuf {
    crate::paths::data().join("flipflop.json")
}

fn load_seen() -> Seen {
    std::fs::read(seen_path())
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save_seen(seen: &Seen) -> std::io::Result<()> {
    let path = seen_path();
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, serde_json::to_vec(seen)?)?;
    std::fs::rename(temporary, path)
}

fn links(text: &str) -> Vec<Entry> {
    text.split_whitespace().filter_map(Entry::of_link).collect()
}

/// The videos in the texts others sent since the last time, and whether `seen` changed. What was
/// in a group before it was first seen here doesn't count.
fn take_new(
    seen: &mut Seen,
    groups: &[Group],
    texts: Vec<Text>,
    now: i64,
) -> (Vec<(String, Entry)>, bool) {
    let before = seen.len();
    seen.retain(|id, _| groups.iter().any(|group| group.id == *id));
    let mut changed = seen.len() != before;
    for group in groups {
        seen.entry(group.id.clone()).or_insert_with(|| {
            changed = true;
            Known {
                since: now,
                texts: BTreeSet::new(),
            }
        });
    }
    let texts: Vec<_> = texts
        .into_iter()
        .map(|text| ((text.ts, text.id.clone()), text))
        .filter(|(key, text)| {
            !text.mine && seen.get(&text.group).is_some_and(|known| known.is_new(key))
        })
        .collect();
    let mut received = Vec::new();
    for (key, text) in texts {
        changed = true;
        received.extend(
            links(&text.text)
                .into_iter()
                .map(|entry| (text.name.clone(), entry)),
        );
        if let Some(known) = seen.get_mut(&text.group) {
            known.texts.insert(key);
            if known.texts.len() > REMEMBERED {
                known.texts.pop_first();
            }
        }
    }
    (received, changed)
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64)
}

async fn poll(seen: &mut Seen) -> Result<(Vec<Target>, Vec<(String, Entry)>), Status> {
    let Groups { groups } = ask(&["--wait", "0", "group", "list"]).await?;
    let Texts { texts } = ask(&["--wait", "0", "text", "list", "--peek"]).await?;
    let (received, changed) = take_new(seen, &groups, texts, now());
    // Before they are queued: a video that is lost is better than one that keeps coming back.
    if changed && let Err(error) = save_seen(seen) {
        crate::log::warning!("Cannot save what came from flipflop: {error}");
    }
    let targets = groups
        .into_iter()
        .map(|group| Target {
            id: group.id,
            name: group.name,
            peer: group.peer.is_some(),
        })
        .collect();
    Ok((targets, received))
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("Failed to start tokio runtime")
}

pub fn init() {
    let (checks, wanted) = channel();
    let _ = CHECKS.set(checks);
    std::thread::spawn(move || {
        let runtime = runtime();
        let mut seen: Option<Seen> = None;
        let mut shown = Status::NotRunning;
        loop {
            let mut received = Vec::new();
            let status = if settings::get().flipflop {
                match runtime.block_on(poll(seen.get_or_insert_with(load_seen))) {
                    Ok((targets, videos)) => {
                        received = videos;
                        Status::Running(targets)
                    }
                    Err(status) => status,
                }
            } else {
                // What arrives while it is off is not wanted once it is on again.
                seen = None;
                let _ = std::fs::remove_file(seen_path());
                Status::NotRunning
            };
            if status != shown || !received.is_empty() {
                if let Status::Failed(error) = &status {
                    crate::log::warning!("flipflop doesn't answer: {error}");
                }
                shown = status.clone();
                app::invoke(move || {
                    STATUS.set(status);
                    for (sender, entry) in received {
                        nav::queue_received(entry, &sender);
                    }
                });
            }
            let _ = if settings::get().flipflop {
                wanted.recv_timeout(POLL).is_ok()
            } else {
                wanted.recv().is_ok()
            };
        }
    });
}

/// Looks for flipflop now instead of in a while.
pub fn check() {
    if let Some(checks) = CHECKS.get() {
        let _ = checks.send(());
    }
}

pub fn share(target: &Target, url: &str) {
    let (target, url) = (target.clone(), url.to_string());
    std::thread::spawn(move || {
        let sent: Result<Sent, Status> =
            runtime().block_on(ask(&["--wait", "0", "text", "send", &target.id, &url]));
        let name = target.name;
        let message = match sent {
            Ok(Sent { queued: false }) => format!("Sent to {name}"),
            Ok(Sent { queued: true }) => format!("{name} gets it once they pair back"),
            Err(Status::Failed(error)) => format!("Could not send it to {name}: {error}"),
            Err(_) => format!("Could not send it to {name}: flipflop is not running"),
        };
        app::invoke(move || nav::toast(&message));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(id: &str, ts: i64, mine: bool, text: &str) -> Text {
        Text {
            id: id.to_string(),
            group: "g".to_string(),
            name: "phone".to_string(),
            text: text.to_string(),
            ts,
            mine,
        }
    }

    #[test]
    fn only_new_videos_of_others_are_taken_and_once() {
        let groups = [Group {
            id: "g".to_string(),
            name: "films".to_string(),
            peer: None,
        }];
        let texts = || {
            vec![
                text("old", 5, false, "https://youtu.be/aaaaaaaaaaa"),
                text("own", 20, true, "https://youtu.be/bbbbbbbbbbb"),
                text("words", 20, false, "programming https://example.com"),
                text("new", 20, false, "look: https://youtu.be/ccccccccccc !"),
            ]
        };
        let mut seen = Seen::new();
        let (received, changed) = take_new(&mut seen, &groups, texts(), 10);
        assert!(changed);
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].0, "phone");
        assert_eq!(
            received[0].1.url,
            "https://www.youtube.com/watch?v=ccccccccccc"
        );
        let (received, changed) = take_new(&mut seen, &groups, texts(), 30);
        assert!(received.is_empty() && !changed);
    }

    #[test]
    fn only_the_latest_texts_are_remembered() {
        let groups = [Group {
            id: "g".to_string(),
            name: "films".to_string(),
            peer: None,
        }];
        let link = "https://youtu.be/ccccccccccc";
        let texts = || -> Vec<Text> {
            (0..15)
                .map(|i| text(&format!("{i:02}"), 20 + i / 2, false, link))
                .collect()
        };
        let mut seen = Seen::new();
        assert_eq!(take_new(&mut seen, &groups, texts(), 10).0.len(), 15);
        assert_eq!(seen["g"].texts.len(), REMEMBERED);
        assert!(take_new(&mut seen, &groups, texts(), 30).0.is_empty());

        let late = vec![
            text("before", 21, false, link),
            text("between", 25, false, link),
        ];
        assert_eq!(take_new(&mut seen, &groups, late, 30).0.len(), 1);
        assert_eq!(seen["g"].texts.len(), REMEMBERED);
        assert!(take_new(&mut seen, &groups, texts(), 30).0.is_empty());
    }
}
