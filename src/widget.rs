//! What the parts of the window show. The code sets them, and the views draw them.

use std::cell::{Cell, RefCell};
use std::time::Duration;

use rune::ScrollPos;

use crate::app;

/// A label, a button or a group of them.
#[derive(Default)]
pub struct Part {
    text: RefCell<String>,
    hidden: Cell<bool>,
    insensitive: Cell<bool>,
    active: Cell<bool>,
}

impl Part {
    pub fn labelled(text: &str) -> Self {
        let part = Self::default();
        part.set_text(text);
        part
    }

    pub fn hidden() -> Self {
        let part = Self::default();
        part.set_visible(false);
        part
    }

    pub fn text(&self) -> String {
        self.text.borrow().clone()
    }

    pub fn set_text(&self, text: &str) {
        *self.text.borrow_mut() = text.to_string();
    }

    pub fn is_visible(&self) -> bool {
        !self.hidden.get()
    }

    pub fn set_visible(&self, visible: bool) {
        self.hidden.set(!visible);
    }

    pub fn is_sensitive(&self) -> bool {
        !self.insensitive.get()
    }

    pub fn set_sensitive(&self, sensitive: bool) {
        self.insensitive.set(!sensitive);
    }

    pub fn is_active(&self) -> bool {
        self.active.get()
    }

    pub fn set_active(&self, active: bool) {
        self.active.set(active);
    }
}

/// The page or tab shown among several, by name.
pub struct Pages(Cell<&'static str>);

impl Pages {
    pub fn new(first: &'static str) -> Self {
        Self(Cell::new(first))
    }

    pub fn shown(&self) -> &'static str {
        self.0.get()
    }

    pub fn show(&self, name: &'static str) {
        self.0.set(name);
    }
}

/// A text box. What is typed is kept by the app, under its key.
pub struct Field {
    pub key: &'static str,
    text: RefCell<String>,
    hidden: Cell<bool>,
}

impl Field {
    pub fn new(key: &'static str) -> Self {
        Self {
            key,
            text: RefCell::default(),
            hidden: Cell::new(false),
        }
    }

    pub fn is_visible(&self) -> bool {
        !self.hidden.get()
    }

    pub fn set_visible(&self, visible: bool) {
        self.hidden.set(!visible);
    }

    pub fn text(&self) -> String {
        self.text.borrow().clone()
    }

    pub fn set_text(&self, text: &str) {
        *self.text.borrow_mut() = text.to_string();
        let (key, text) = (self.key, text.to_string());
        app::later(move |app, _| {
            if app.field(key).text != text {
                *app.field_mut(key) = rune::TextEdit::new(text);
            }
        });
    }

    /// Takes what was typed.
    pub fn typed(&self, text: &str) {
        *self.text.borrow_mut() = text.to_string();
    }
}

/// A list to pick one thing from.
pub struct Choice {
    pub key: &'static str,
    labels: RefCell<Vec<String>>,
    selected: Cell<usize>,
}

impl Choice {
    pub fn new<T: ToString>(key: &'static str, labels: impl IntoIterator<Item = T>) -> Self {
        Self {
            key,
            labels: RefCell::new(labels.into_iter().map(|label| label.to_string()).collect()),
            selected: Cell::new(0),
        }
    }

    pub fn labels(&self) -> Vec<String> {
        self.labels.borrow().clone()
    }

    pub fn set_labels(&self, labels: Vec<String>) {
        *self.labels.borrow_mut() = labels;
    }

    pub fn set_label(&self, at: usize, label: String) {
        if let Some(old) = self.labels.borrow_mut().get_mut(at) {
            *old = label;
        }
    }

    pub fn selected(&self) -> usize {
        self.selected.get()
    }

    pub fn set_selected(&self, at: usize) {
        self.selected.set(at);
    }
}

/// A picture with the letters of a name behind it, by the channel or person it is of.
#[derive(Default)]
pub struct Avatar {
    pub id: RefCell<String>,
    pub name: RefCell<String>,
    pub visible: Cell<bool>,
}

impl Avatar {
    pub fn set(&self, id: &str, name: &str) {
        *self.id.borrow_mut() = id.to_string();
        *self.name.borrow_mut() = name.to_string();
        self.visible.set(true);
    }
}

/// A part of a page that scrolls, by its key.
pub struct Scroller {
    pub key: &'static str,
    offset: Cell<f32>,
    /// The height of the content past the first screenful, and that of the screenful.
    room: Cell<(f32, f32)>,
}

/// How often scrolling back to where a page was left is tried again.
const SCROLL_RETRY: Duration = Duration::from_millis(30);

impl Scroller {
    pub fn new(key: &'static str) -> Self {
        Self {
            key,
            offset: Cell::new(0.0),
            room: Cell::new((0.0, 0.0)),
        }
    }

    pub fn moved(&self, position: ScrollPos) {
        self.offset.set(position.offset[1]);
        self.room.set((position.max[1], position.viewport[1]));
    }

    pub fn offset(&self) -> f32 {
        self.offset.get()
    }

    pub fn room(&self) -> f32 {
        self.room.get().0
    }

    /// Whether the end is less than `distance` away.
    pub fn near_end(&self, distance: f32) -> bool {
        self.offset.get() >= self.room.get().0 - distance
    }

    pub fn scroll_to(&self, offset: f32) {
        let key = self.key;
        app::later(move |_, tx| tx.scroll_to_instant(key, 0.0, offset));
    }
}

/// Scrolls to `offset` once what is listed is long enough for it, unless the page is scrolled by
/// hand or `wanted` says it is not needed anymore.
pub fn scroll_back(
    find: impl Fn() -> std::rc::Rc<Scroller> + 'static,
    offset: f32,
    left: Duration,
    wanted: impl Fn() -> bool + 'static,
) {
    let scroller = find();
    let reached = scroller.offset().min(scroller.room());
    scroller.scroll_to(offset);
    app::after(SCROLL_RETRY, move || {
        let scroller = find();
        let there = (scroller.offset() - offset).abs() <= 1.0;
        let moved = scroller.offset() + 1.0 < reached;
        if wanted() && !there && !moved && left > SCROLL_RETRY {
            scroll_back(find, offset, left - SCROLL_RETRY, wanted);
        }
    });
}
