//! Operations in the background. The user sends a running one there with a button in its window;
//! the panels are free again and the operation has a row above the function keys. Its questions
//! and errors wait in that row, so that nothing opens under the hands of somebody typing.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use gtk::glib;
use gtk::prelude::*;

use super::WindowState;
use crate::dialogs;
use crate::model::{count, OpError};
use crate::panel::Panel;
use crate::wait;

pub(super) struct Background {
    /// The rows; hidden while there are none.
    pub list: gtk::Box,
    jobs: RefCell<Vec<Rc<Job>>>,
    /// The main window closes when the last operation ends.
    closing: Cell<bool>,
}

struct Row {
    root: gtk::Box,
    spinner: gtk::Spinner,
    progress: gtk::ProgressBar,
    text: gtk::Label,
    show: gtk::Button,
    cancel: gtk::Button,
}

/// A running operation, in its window or in the background.
pub(super) struct Job {
    state: Weak<WindowState>,
    main: glib::WeakRef<gtk::ApplicationWindow>,
    /// The window with the progress.
    window: gtk::Window,
    title: String,
    /// The panel whose marks the operation uses up.
    marks: RefCell<Option<Panel>>,
    cancel: Box<dyn Fn()>,
    background: Cell<bool>,
    row: Row,
    /// The window of the question the operation waits for.
    question: RefCell<Option<gtk::Window>>,
}

fn row(title: &str) -> Row {
    let root = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    root.add_css_class("background-row");
    let spinner = wait::spinner();
    let name = gtk::Label::new(Some(title));
    name.add_css_class("heading");
    let progress = gtk::ProgressBar::new();
    progress.set_valign(gtk::Align::Center);
    progress.set_width_request(140);
    progress.set_visible(false);
    let text = gtk::Label::new(None);
    text.set_xalign(0.0);
    text.set_hexpand(true);
    text.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    let show = gtk::Button::with_label("Zobrazit");
    let cancel = gtk::Button::with_label("Zrušit");
    for widget in [spinner.upcast_ref::<gtk::Widget>(), name.upcast_ref(), progress.upcast_ref(), text.upcast_ref(), show.upcast_ref(), cancel.upcast_ref()] {
        root.append(widget);
    }
    for button in [&show, &cancel] {
        // Clicking must not take the keyboard from the active panel.
        button.set_focusable(false);
        button.set_focus_on_click(false);
        button.add_css_class("flat");
    }
    Row { root, spinner, progress, text, show, cancel }
}

impl Background {
    pub fn new() -> Background {
        let list = gtk::Box::new(gtk::Orientation::Vertical, 0);
        list.set_visible(false);
        Background { list, jobs: RefCell::default(), closing: Cell::new(false) }
    }

    pub fn is_empty(&self) -> bool {
        self.jobs.borrow().is_empty()
    }

    fn remove_row(&self, row: &gtk::Box) {
        self.list.remove(row);
        self.list.set_visible(self.list.first_child().is_some());
    }
}

impl Job {
    /// `cancel` stops the operation; `marks` is the panel whose marks it uses up.
    pub fn new(
        main: &gtk::ApplicationWindow,
        state: &Rc<WindowState>,
        window: &gtk::Window,
        title: &str,
        marks: Option<Panel>,
        cancel: impl Fn() + 'static,
    ) -> Rc<Job> {
        let job = Rc::new(Job {
            state: Rc::downgrade(state),
            main: main.downgrade(),
            window: window.clone(),
            title: title.to_owned(),
            marks: RefCell::new(marks),
            cancel: Box::new(cancel),
            background: Cell::new(false),
            row: row(title),
            question: RefCell::default(),
        });
        let weak = Rc::downgrade(&job);
        job.row.show.connect_clicked(move |_| {
            if let Some(job) = weak.upgrade() {
                job.show();
            }
        });
        let keys = gtk::EventControllerKey::new();
        let weak = Rc::downgrade(&job);
        keys.connect_key_pressed(move |_, key, _, _| {
            let hidden = key == gtk::gdk::Key::Escape && weak.upgrade().is_some_and(|job| job.hide_again());
            if hidden { glib::Propagation::Stop } else { glib::Propagation::Proceed }
        });
        job.window.add_controller(keys);
        let weak = Rc::downgrade(&job);
        job.row.cancel.connect_clicked(move |_| {
            if let Some(job) = weak.upgrade() {
                job.row.text.set_text("přerušuje se");
                (job.cancel)();
            }
        });
        job
    }

    /// The button for the window of the operation that sends it to the background.
    pub fn button(self: &Rc<Self>) -> gtk::Button {
        let button = gtk::Button::with_mnemonic("Na poza_dí");
        button.set_tooltip_text(Some("Operace poběží dál a panely budou volné"));
        let weak = Rc::downgrade(self);
        button.connect_clicked(move |_| {
            if let Some(job) = weak.upgrade() {
                job.send_to_background();
            }
        });
        button
    }

    fn send_to_background(self: &Rc<Self>) {
        let Some(state) = self.state.upgrade() else { return };
        if !self.background.replace(true) {
            // From now on the marks belong to what the user does next.
            if let Some(panel) = self.marks.take() {
                panel.clear_shown_marks();
            }
            state.background.jobs.borrow_mut().push(Rc::clone(self));
            state.background.list.append(&self.row.root);
            state.background.list.set_visible(true);
            state.busy.set(false);
        }
        self.hide();
    }

    fn hide(&self) {
        self.window.set_visible(false);
        self.window.set_modal(false);
        if let (Some(main), Some(state)) = (self.main.upgrade(), self.state.upgrade()) {
            main.present();
            state.active_panel().focus();
        }
    }

    /// Closing the window of an operation in the background only hides it again; false when
    /// the operation is not in the background.
    pub fn hide_again(&self) -> bool {
        if self.background.get() {
            self.hide();
        }
        self.background.get()
    }

    /// Shows the question the operation waits for, or its window.
    fn show(&self) {
        let window = self.question.borrow().clone().unwrap_or_else(|| self.window.clone());
        window.present();
    }

    /// What the row says about the progress.
    pub fn report(&self, fraction: Option<f64>, text: &str) {
        self.row.progress.set_visible(fraction.is_some());
        self.row.progress.set_fraction(fraction.unwrap_or_default().clamp(0.0, 1.0));
        self.row.text.set_text(text);
    }

    /// Shows a question of the operation, or lets it wait in the row.
    pub fn ask(&self, question: &gtk::Window) {
        if !self.background.get() || self.window.is_visible() {
            question.set_transient_for(Some(&self.window));
            question.present();
            return;
        }
        question.set_transient_for(self.main.upgrade().as_ref());
        self.question.replace(Some(question.clone()));
        self.row.text.set_text("čeká na odpověď");
        self.row.show.set_label("Odpovědět…");
        self.row.root.add_css_class("waiting");
        self.row.spinner.set_spinning(false);
    }

    /// The question was answered or is no longer needed.
    pub fn answered(&self) {
        if self.question.take().is_some() {
            self.row.text.set_text("");
            self.row.show.set_label("Zobrazit");
            self.row.root.remove_css_class("waiting");
            self.row.spinner.set_spinning(true);
        }
    }

    /// The operation has ended; its window is gone. Errors from the background wait in the row.
    pub fn finish(&self, errors: Vec<OpError>) {
        let main = self.main.upgrade();
        let Some(state) = self.state.upgrade() else { return };
        if !self.background.get() {
            state.busy.set(false);
        }
        state.left.reload();
        state.right.reload();
        if let Some(panel) = self.marks.take() {
            panel.clear_shown_marks();
        }
        if !self.background.get() {
            if let Some(main) = main {
                dialogs::show_errors(&main, &errors);
            }
            return;
        }

        let background = &state.background;
        background.jobs.borrow_mut().retain(|job| !std::ptr::eq(Rc::as_ptr(job), self));
        if errors.is_empty() {
            background.remove_row(&self.row.root);
        } else {
            self.show_errors_later(errors);
        }
        if background.closing.get() && background.is_empty() {
            if let Some(main) = main {
                main.close();
            }
        }
    }

    fn show_errors_later(&self, errors: Vec<OpError>) {
        let row = &self.row;
        row.spinner.set_visible(false);
        row.progress.set_visible(false);
        row.show.set_visible(false);
        row.cancel.set_visible(false);
        row.root.add_css_class("waiting");
        row.text.set_text(&format!("skončilo a má {}", count(errors.len(), "chybu", "chyby", "chyb")));
        let show = gtk::Button::with_label("Zobrazit chyby…");
        show.set_focusable(false);
        show.set_focus_on_click(false);
        show.add_css_class("flat");
        let (main, state, root) = (self.main.clone(), Weak::clone(&self.state), row.root.downgrade());
        show.connect_clicked(move |_| {
            if let (Some(main), Some(state), Some(root)) = (main.upgrade(), state.upgrade(), root.upgrade()) {
                dialogs::show_errors(&main, &errors);
                state.background.remove_row(&root);
            }
        });
        row.root.append(&show);
    }
}

/// Shows the operation in the background that waits for an answer, or the last one.
pub(super) fn show_background(_: &gtk::ApplicationWindow, state: &Rc<WindowState>) {
    let job = {
        let jobs = state.background.jobs.borrow();
        jobs.iter().find(|job| job.question.borrow().is_some()).or(jobs.last()).cloned()
    };
    match job {
        Some(job) => job.show(),
        None => state.flash("Na pozadí nic neběží"),
    }
}

/// Asks what to do with the operations in the background when the main window is being closed.
/// False when there are none.
pub(super) fn keep_open(window: &gtk::ApplicationWindow, state: &Rc<WindowState>) -> bool {
    if state.background.is_empty() {
        return false;
    }
    let names: Vec<String> = state.background.jobs.borrow().iter().map(|job| job.title.clone()).collect();
    let message = format!("Na pozadí ještě běží: {}.\n\nPřerušit a zavřít program?", names.join(", "));
    let weak = Rc::downgrade(state);
    let weak_window = window.downgrade();
    dialogs::confirm(window, "Operace na pozadí", &message, "Přerušit a zavřít", move || {
        let (Some(state), Some(window)) = (weak.upgrade(), weak_window.upgrade()) else { return };
        let jobs = state.background.jobs.borrow().clone();
        if jobs.is_empty() {
            return window.close();
        }
        // Each cleans up after itself first.
        state.background.closing.set(true);
        for job in jobs {
            (job.cancel)();
        }
    });
    true
}
