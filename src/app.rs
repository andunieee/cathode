//! What ties the app to Rune: the state the views draw from, timers, work handed over by other
//! threads, and changes that need a transaction.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use rune::{PointerPress, TextEdit, Tx, Waker};

use crate::fetch::Entry;

pub struct App {
    fields: HashMap<String, TextEdit>,
    blank: TextEdit,
    /// The menu, list or popover that is open, by its key.
    pub open: Option<String>,
    /// The video whose menu was asked for with the right button, and where.
    pub card_menu: Option<(String, Entry, PointerPress)>,
    /// How wide the queue sidebar was when it started to be dragged.
    pub resize_from: f32,
    /// What to run once Rune is up.
    start: Option<Box<dyn FnOnce()>>,
}

impl App {
    pub fn new(start: impl FnOnce() + 'static) -> Self {
        Self {
            fields: HashMap::new(),
            blank: TextEdit::default(),
            open: None,
            card_menu: None,
            resize_from: 0.0,
            start: Some(Box::new(start)),
        }
    }

    pub fn field(&self, key: &str) -> &TextEdit {
        self.fields.get(key).unwrap_or(&self.blank)
    }

    pub fn field_mut(&mut self, key: &str) -> &mut TextEdit {
        self.fields.entry(key.to_string()).or_default()
    }

    pub fn is_open(&self, key: &str) -> bool {
        self.open.as_deref() == Some(key)
    }

    pub fn toggle(&mut self, key: &str) {
        self.open = (!self.is_open(key)).then(|| key.to_string());
    }

    pub fn close(&mut self, key: &str) {
        if self.is_open(key) {
            self.open = None;
        }
    }
}

type Work = Box<dyn FnOnce() + Send>;
type Change = Box<dyn FnOnce(&mut App, &mut Tx)>;

static WAKER: OnceLock<Waker> = OnceLock::new();
static INVOKED: Mutex<VecDeque<Work>> = Mutex::new(VecDeque::new());

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Timer(u64);

enum Call {
    Once(Box<dyn FnOnce()>),
    /// Returns whether anything on screen may have changed.
    Every(Duration, Rc<dyn Fn() -> bool>),
}

struct Scheduled {
    timer: Timer,
    due: Instant,
    call: Call,
}

#[derive(Default)]
struct Pending {
    last: u64,
    timers: Vec<Scheduled>,
    changes: VecDeque<Change>,
    popout_changes: VecDeque<Change>,
    /// How many times the views had to be drawn again, and how many the popped out one was.
    drawn: u64,
    popout_drawn: u64,
}

thread_local! {
    static PENDING: RefCell<Pending> = RefCell::default();
}

fn wake() {
    if let Some(waker) = WAKER.get() {
        waker();
    }
}

/// Runs `work` on the main thread, from any thread.
pub fn invoke(work: impl FnOnce() + Send + 'static) {
    INVOKED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(Box::new(work));
    wake();
}

/// Runs `change` with the window's transaction, on the next frame.
pub fn later(change: impl FnOnce(&mut App, &mut Tx) + 'static) {
    PENDING.with_borrow_mut(|pending| pending.changes.push_back(Box::new(change)));
    wake();
}

/// The same for the window the video is popped out to.
pub fn later_popout(change: impl FnOnce(&mut App, &mut Tx) + 'static) {
    PENDING.with_borrow_mut(|pending| pending.popout_changes.push_back(Box::new(change)));
    wake();
}

fn schedule(delay: Duration, call: Call) -> Timer {
    let timer = PENDING.with_borrow_mut(|pending| {
        pending.last += 1;
        let timer = Timer(pending.last);
        pending.timers.push(Scheduled {
            timer,
            due: Instant::now() + delay,
            call,
        });
        timer
    });
    wake();
    timer
}

pub fn after(delay: Duration, call: impl FnOnce() + 'static) -> Timer {
    schedule(delay, Call::Once(Box::new(call)))
}

/// Repeats `call`, which tells whether anything on screen may have changed.
pub fn every(period: Duration, call: impl Fn() -> bool + 'static) {
    schedule(period, Call::Every(period, Rc::new(call)));
}

pub fn cancel(timer: Timer) {
    PENDING.with_borrow_mut(|pending| pending.timers.retain(|other| other.timer != timer));
}

fn take_due(now: Instant) -> Option<Call> {
    PENDING.with_borrow_mut(|pending| {
        let at = pending
            .timers
            .iter()
            .enumerate()
            .filter(|(_, scheduled)| scheduled.due <= now)
            .min_by_key(|(_, scheduled)| scheduled.due)
            .map(|(at, _)| at)?;
        if let Call::Every(period, call) = &pending.timers[at].call {
            let repeat = Call::Every(*period, call.clone());
            pending.timers[at].due = now + *period;
            return Some(repeat);
        }
        Some(pending.timers.swap_remove(at).call)
    })
}

pub fn setup(app: &mut App, waker: Waker) {
    crate::ui::get().player.surface().set_waker(waker.clone());
    let _ = WAKER.set(waker);
    if let Some(start) = app.start.take() {
        start();
    }
}

/// Runs everything that is due. True when the views have to be drawn again.
pub fn poll(app: &mut App, _seconds: f64, tx: &mut Tx) -> bool {
    let scale = tx.scale();
    let mut changed = crate::ui::get().window.scale.replace(scale) != scale;
    loop {
        let work = INVOKED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front();
        let Some(work) = work else { break };
        work();
        changed = true;
    }
    let now = Instant::now();
    while let Some(call) = take_due(now) {
        match call {
            Call::Once(call) => {
                call();
                changed = true;
            }
            Call::Every(_, call) => changed |= call(),
        }
    }
    let changes = PENDING.with_borrow_mut(|pending| std::mem::take(&mut pending.changes));
    for change in changes {
        change(app, tx);
        changed = true;
    }
    let next = PENDING.with_borrow(|pending| pending.timers.iter().map(|t| t.due).min());
    if let Some(due) = next {
        tx.wake_after(due.saturating_duration_since(Instant::now()));
    }
    if changed {
        PENDING.with_borrow_mut(|pending| pending.drawn += 1);
    }
    changed
}

/// How often the window of the video looks for changes.
const POPOUT_POLL: Duration = Duration::from_millis(100);

pub fn poll_popout(app: &mut App, _seconds: f64, tx: &mut Tx) -> bool {
    let changes = PENDING.with_borrow_mut(|pending| std::mem::take(&mut pending.popout_changes));
    let mut changed = !changes.is_empty();
    for change in changes {
        change(app, tx);
    }
    PENDING.with_borrow_mut(|pending| {
        changed |= pending.popout_drawn != pending.drawn;
        pending.popout_drawn = pending.drawn;
    });
    crate::ui::get().popout_window.scale.set(tx.scale());
    tx.wake_after(POPOUT_POLL);
    changed
}

pub fn copy(text: &str) {
    let text = text.to_string();
    later(move |_, tx| tx.copy(text));
}

pub fn open_url(url: &str) {
    let url = url.to_string();
    later(move |_, tx| {
        if tx.open_url(&url).is_err() {
            crate::nav::toast(&format!("Could not open {url}"));
        }
    });
}

/// Shows a folder in the file manager.
pub fn open_folder(path: &std::path::Path) {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(windows) {
        "explorer"
    } else {
        "xdg-open"
    };
    if let Err(error) = std::process::Command::new(program).arg(path).spawn() {
        crate::nav::toast(&format!("Could not open {}: {error}", path.display()));
    }
}
