//! Questions asked over the window.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use crate::app;
use crate::ui;

pub struct Input {
    pub placeholder: String,
    pub secret: bool,
}

impl Input {
    pub fn text(placeholder: &str) -> Self {
        Self {
            placeholder: placeholder.to_string(),
            secret: false,
        }
    }

    pub fn secret(placeholder: &str) -> Self {
        Self {
            placeholder: placeholder.to_string(),
            secret: true,
        }
    }
}

type Answer = Box<dyn FnOnce(Vec<String>, Option<PathBuf>)>;

pub struct Dialog {
    pub heading: String,
    pub body: String,
    pub confirm: String,
    pub dangerous: bool,
    pub inputs: Vec<Input>,
    /// Whether it asks for a folder too, and the one picked.
    pub asks_folder: bool,
    pub folder: RefCell<Option<PathBuf>>,
    answer: RefCell<Option<Answer>>,
}

/// The key of what is typed in the input at `index`.
pub fn input_key(index: usize) -> String {
    format!("dialog-{index}")
}

impl Dialog {
    pub fn new(heading: &str, body: &str, confirm: &str) -> Self {
        Self {
            heading: heading.to_string(),
            body: body.to_string(),
            confirm: confirm.to_string(),
            dangerous: false,
            inputs: Vec::new(),
            asks_folder: false,
            folder: RefCell::new(None),
            answer: RefCell::new(None),
        }
    }

    pub fn dangerous(mut self) -> Self {
        self.dangerous = true;
        self
    }

    pub fn input(mut self, input: Input) -> Self {
        self.inputs.push(input);
        self
    }

    pub fn folder(mut self) -> Self {
        self.asks_folder = true;
        self
    }

    /// `on_confirm` gets what was typed in each of the inputs.
    pub fn show(self, on_confirm: impl FnOnce(Vec<String>) + 'static) {
        self.show_with_folder(move |typed, _| on_confirm(typed));
    }

    pub fn show_with_folder(self, on_confirm: impl FnOnce(Vec<String>, Option<PathBuf>) + 'static) {
        *self.answer.borrow_mut() = Some(Box::new(on_confirm));
        let inputs = self.inputs.len();
        *ui::get().dialog.borrow_mut() = Some(Rc::new(self));
        app::later(move |app, _| {
            app.open = None;
            for index in 0..inputs {
                app.field_mut(&input_key(index)).clear();
            }
        });
    }
}

pub fn shown() -> Option<Rc<Dialog>> {
    ui::get().dialog.borrow().clone()
}

pub fn cancel() {
    ui::get().dialog.borrow_mut().take();
}

/// Closes the dialog and answers it with what was typed.
pub fn confirm(app: &mut app::App) {
    let Some(dialog) = ui::get().dialog.borrow_mut().take() else {
        return;
    };
    let typed = (0..dialog.inputs.len())
        .map(|index| {
            let field = app.field_mut(&input_key(index));
            let text = field.text.clone();
            field.clear();
            text
        })
        .collect();
    let folder = dialog.folder.borrow().clone();
    let answer = dialog.answer.borrow_mut().take();
    if let Some(answer) = answer {
        answer(typed, folder);
    }
}
