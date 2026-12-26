//! The window of a running copy or move: progress, pause and questions.

use std::cell::{Cell, OnceCell, RefCell};
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use gtk::gio;
use gtk::glib;
use gtk::prelude::*;

use super::{Job, WindowState};
use crate::model::format_bytes;
use crate::ops::{self, ConflictAction, Op, OpEvent, OpKind};
use crate::pace::{remaining_text, Pace};
use crate::panel::Panel;
use crate::wait;

/// Between the window and the thread that does the work.
pub(super) struct Line {
    pub events: async_channel::Sender<OpEvent>,
    pub replies: mpsc::Receiver<ConflictAction>,
    pub cancel: Arc<AtomicBool>,
    pub paused: Arc<AtomicBool>,
}

struct Question {
    window: gtk::Window,
    answered: Cell<bool>,
}

/// A button of a question, its answer, tooltip, column and row.
type Answer<'a> = (&'a str, ConflictAction, Option<&'a str>, i32, i32);

struct OperationUi {
    window: gtk::Window,
    /// Set right after creating.
    job: OnceCell<Rc<Job>>,
    buttons: gtk::Box,
    progress: gtk::ProgressBar,
    current: gtk::Label,
    counters: gtk::Label,
    pulse: RefCell<Option<glib::SourceId>>,
    question: RefCell<Option<Rc<Question>>>,
    replies: mpsc::Sender<ConflictAction>,
    cancel: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    finished: Cell<bool>,
    started: Instant,
    pace: RefCell<Pace>,
}

impl OperationUi {
    fn new(
        parent: &gtk::ApplicationWindow,
        title: &str,
        replies: mpsc::Sender<ConflictAction>,
        cancel: Arc<AtomicBool>,
        paused: Arc<AtomicBool>,
    ) -> Rc<Self> {
        let window = gtk::Window::builder()
            .transient_for(parent)
            .modal(true)
            .title(title)
            .default_width(600)
            .resizable(false)
            .build();
        let content = gtk::Box::new(gtk::Orientation::Vertical, 10);
        content.set_margin_top(18);
        content.set_margin_bottom(18);
        content.set_margin_start(18);
        content.set_margin_end(18);
        window.set_child(Some(&content));

        let progress = gtk::ProgressBar::new();
        progress.set_show_text(true);
        progress.set_fraction(0.0);
        content.append(&progress);
        let current = gtk::Label::new(None);
        current.set_xalign(0.0);
        current.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        current.set_hexpand(true);
        // The bar stands still while a file is being downloaded from the cloud.
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        row.append(&wait::spinner());
        row.append(&current);
        content.append(&row);
        let counters = gtk::Label::new(None);
        counters.set_xalign(0.0);
        content.append(&counters);
        let pause_button = gtk::Button::with_mnemonic("_Pozastavit");
        let cancel_button = gtk::Button::with_label("Zrušit");
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        buttons.set_halign(gtk::Align::End);
        buttons.append(&pause_button);
        buttons.append(&cancel_button);
        content.append(&buttons);

        let ui = Rc::new(Self {
            window,
            job: OnceCell::new(),
            buttons,
            progress,
            current,
            counters,
            pulse: RefCell::new(None),
            question: RefCell::new(None),
            replies,
            cancel,
            paused,
            finished: Cell::new(false),
            started: Instant::now(),
            pace: RefCell::default(),
        });
        let weak_ui = Rc::downgrade(&ui);
        pause_button.connect_clicked(move |button| {
            if let Some(ui) = weak_ui.upgrade() {
                let paused = !ui.paused.fetch_xor(true, Ordering::Relaxed);
                button.set_label(if paused { "_Pokračovat" } else { "_Pozastavit" });
                ui.pace.borrow_mut().interrupt();
                if paused {
                    ui.counters.set_text("Pozastaveno");
                    ui.report("pozastaveno");
                }
            }
        });
        let weak_ui = Rc::downgrade(&ui);
        cancel_button.connect_clicked(move |_| {
            if let Some(ui) = weak_ui.upgrade() {
                ui.request_cancel();
            }
        });
        let weak_ui = Rc::downgrade(&ui);
        ui.window.connect_close_request(move |_| {
            if let Some(ui) = weak_ui.upgrade() {
                if ui.finished.get() {
                    return glib::Propagation::Proceed;
                }
                if !ui.job.get().is_some_and(|job| job.hide_again()) {
                    ui.request_cancel();
                }
            }
            glib::Propagation::Stop
        });
        ui
    }

    /// What the operation says about itself in the background.
    fn report(&self, text: &str) {
        if let Some(job) = self.job.get() {
            // The bar pulses while the size is not known yet.
            let known = self.pulse.borrow().is_none();
            job.report(known.then(|| self.progress.fraction()), text);
        }
    }

    fn preparing(&self, path: &Path) {
        self.report("připravuje se");
        self.current
            .set_text(&format!("Připravuji… {}", path.to_string_lossy()));
        if self.pulse.borrow().is_some() {
            return;
        }
        let weak_progress = self.progress.downgrade();
        let source = glib::timeout_add_local(Duration::from_millis(100), move || {
            if let Some(progress) = weak_progress.upgrade() {
                progress.pulse();
                glib::ControlFlow::Continue
            } else {
                glib::ControlFlow::Break
            }
        });
        *self.pulse.borrow_mut() = Some(source);
    }

    fn stop_pulse(&self) {
        if let Some(source) = self.pulse.borrow_mut().take() {
            source.remove();
        }
    }

    fn progress(&self, progress: &ops::OpProgress) {
        self.stop_pulse();
        let fraction = if progress.total_bytes > 0 {
            progress.done_bytes as f64 / progress.total_bytes as f64
        } else if progress.total_files > 0 {
            progress.done_files as f64 / progress.total_files as f64
        } else {
            0.0
        };
        self.progress.set_fraction(fraction.clamp(0.0, 1.0));
        self.current.set_text(&progress.current.to_string_lossy());
        let mut pace = self.pace.borrow_mut();
        pace.record(self.started.elapsed(), progress.done_files, progress.done_bytes);
        let speed = pace.speed().map(|speed| format!(", {}/s", format_bytes(speed)));
        let (paused, percent) = (self.paused.load(Ordering::Relaxed), (fraction * 100.0) as u32);
        let remaining = pace.remaining(progress.total_files, progress.total_bytes);
        let remaining = remaining.map(|time| format!(", {}", remaining_text(time)));
        self.report(&match paused {
            true => format!("{percent} %, pozastaveno"),
            false => format!("{percent} %{}{}", speed.as_deref().unwrap_or(""), remaining.as_deref().unwrap_or("")),
        });
        let bytes = format!(
            "{} / {}{}{}",
            format_bytes(progress.done_bytes),
            format_bytes(progress.total_bytes),
            speed.unwrap_or_default(),
            remaining.unwrap_or_default()
        );
        // A transfer with the cloud knows only the current file.
        let text = match (paused, progress.total_files) {
            (true, 0) => "Pozastaveno, rozdělaný soubor se ještě dokončí".to_owned(),
            (true, _) => "Pozastaveno".to_owned(),
            (false, 0) => format!("Aktuální soubor: {bytes}"),
            (false, total) => format!("{} / {total} souborů, {bytes}", progress.done_files),
        };
        self.counters.set_text(&text);
    }

    async fn show_conflict(self: &Rc<Self>, conflict: ops::Conflict) {
        let describe = |path: &Path| match crate::model::stat_entry(path) {
            Ok(entry) => format!(
                "{}\n    {}, {}",
                path.to_string_lossy(),
                crate::model::format_size(&entry),
                crate::model::format_time(entry.modified, "%Y-%m-%d %H:%M:%S")
            ),
            Err(_) => crate::cloud_drives::describe(path).unwrap_or_else(|| path.to_string_lossy().into_owned()),
        };
        let arrived = conflict.arrived;
        let name = conflict.source.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let texts = gio::spawn_blocking(move || {
            let example = ops::numbered_names(&name, conflict.source.is_dir()).next().unwrap_or_default();
            (describe(&conflict.source), describe(&conflict.target), example)
        });
        let texts = texts.await;
        let Ok((source, target, example)) = texts else {
            let _ = self.replies.send(ConflictAction::Abort);
            return;
        };
        let reason = if arrived {
            "Cíl právě vznikl touto operací z jiného adresáře."
        } else {
            "Cíl už existuje."
        };
        let both = format!("Zdroj dostane jméno s číslem, například „{example}“");
        self.ask(
            "Konflikt cíle",
            &format!("{reason}\nZdroj: {source}\nCíl: {target}"),
            // The second row is for all further conflicts.
            &[
                ("_Přepsat", ConflictAction::Overwrite, None, 0, 0),
                ("Př_eskočit", ConflictAction::Skip, None, 1, 0),
                ("Ponechat _oba", ConflictAction::KeepBoth, Some(&both), 2, 0),
                ("P_řerušit", ConflictAction::Abort, None, 3, 0),
                ("Přepsat _vše", ConflictAction::OverwriteAll, None, 0, 1),
                ("Přeskočit vš_e", ConflictAction::SkipAll, None, 1, 1),
                ("Vždy po_nechat oba", ConflictAction::KeepBothAll, Some(&both), 2, 1),
            ],
        );
    }

    /// The answer goes to the thread of the operation; closing the question ends the operation.
    fn ask(&self, title: &str, text: &str, answers: &[Answer]) {
        self.pace.borrow_mut().interrupt();
        if self.cancel.load(Ordering::Relaxed) {
            // Cancelled meanwhile, which has already answered the question.
            return;
        }
        let dialog = gtk::Window::builder()
            .modal(true)
            .title(title)
            .default_width(560)
            .resizable(false)
            .build();
        let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
        content.set_margin_top(18);
        content.set_margin_bottom(18);
        content.set_margin_start(18);
        content.set_margin_end(18);
        dialog.set_child(Some(&content));
        let message = gtk::Label::new(Some(text));
        message.set_wrap(true);
        message.set_selectable(true);
        message.set_xalign(0.0);
        content.append(&message);

        let question = Rc::new(Question {
            window: dialog,
            answered: Cell::new(false),
        });
        let buttons = gtk::Grid::new();
        buttons.set_column_spacing(6);
        buttons.set_row_spacing(6);
        buttons.set_halign(gtk::Align::End);
        for (label, action, tooltip, column, row) in answers {
            let button = gtk::Button::with_mnemonic(label);
            button.set_tooltip_text(*tooltip);
            let weak_question = Rc::downgrade(&question);
            let replies = self.replies.clone();
            let action = *action;
            let job = self.job.get().map(Rc::downgrade).unwrap_or_default();
            button.connect_clicked(move |_| {
                if let Some(question) = weak_question.upgrade() {
                    if !question.answered.replace(true) {
                        let _ = replies.send(action);
                    }
                    if let Some(job) = job.upgrade() {
                        job.answered();
                    }
                    question.window.close();
                }
            });
            buttons.attach(&button, *column, *row, 1, 1);
        }
        content.append(&buttons);

        let weak_question = Rc::downgrade(&question);
        let replies = self.replies.clone();
        let job = self.job.get().map(Rc::downgrade).unwrap_or_default();
        question.window.connect_close_request(move |_| {
            if let Some(question) = weak_question.upgrade() {
                if !question.answered.replace(true) {
                    let _ = replies.send(ConflictAction::Abort);
                }
            }
            if let Some(job) = job.upgrade() {
                job.answered();
            }
            glib::Propagation::Proceed
        });
        // Presenting may run handlers that touch `question`, so no borrow is held meanwhile.
        let window = question.window.clone();
        *self.question.borrow_mut() = Some(question);
        if let Some(job) = self.job.get() {
            job.ask(&window);
        }
    }

    fn close_question(&self) {
        if let Some(question) = self.question.borrow_mut().take() {
            question.answered.set(true);
            // It may have never been shown, and such a window cannot be closed.
            question.window.destroy();
            if let Some(job) = self.job.get() {
                job.answered();
            }
        }
    }

    fn request_cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
        let _ = self.replies.send(ConflictAction::Abort);
        self.close_question();
    }

    fn finish(&self) {
        self.finished.set(true);
        self.stop_pulse();
        self.close_question();
        self.window.destroy();
    }
}

pub(super) fn run_copy_move(
    window: &gtk::ApplicationWindow,
    state: &Rc<WindowState>,
    source_panel: Option<Panel>,
    op: Op,
) {
    let title = match op.kind {
        OpKind::Copy => "Kopírování",
        OpKind::Move => "Přesouvání",
    };
    let kind = op.kind;
    let start = |line: Line| drop(ops::start(op, line.events, line.replies, line.cancel, line.paused));
    show_operation(window, state, source_panel, title, start, move |state, result| {
        state.history.forget(&result.replaced);
        state.history.add_placed(kind, std::mem::take(&mut result.placed));
    });
}

/// Shows the window of an operation that `start` runs in a thread; `finished` gets the result.
pub(super) fn show_operation(
    window: &gtk::ApplicationWindow,
    state: &Rc<WindowState>,
    source_panel: Option<Panel>,
    title: &str,
    start: impl FnOnce(Line),
    finished: impl FnOnce(&Rc<WindowState>, &mut ops::OpResult) + 'static,
) {
    let (events, receiver) = async_channel::bounded(64);
    let (replies, reply_receiver) = mpsc::channel();
    let (cancel, paused) = (Arc::<AtomicBool>::default(), Arc::<AtomicBool>::default());
    let ui = OperationUi::new(window, title, replies, Arc::clone(&cancel), Arc::clone(&paused));
    let weak_ui = Rc::downgrade(&ui);
    let job = Job::new(window, state, &ui.window, title, source_panel, move || {
        if let Some(ui) = weak_ui.upgrade() {
            ui.request_cancel();
        }
    });
    ui.buttons.prepend(&job.button());
    let _ = ui.job.set(Rc::clone(&job));
    start(Line { events, replies: reply_receiver, cancel, paused });
    ui.window.present();

    let weak_state = Rc::downgrade(state);
    glib::spawn_future_local(async move {
        while let Ok(event) = receiver.recv().await {
            match event {
                OpEvent::Preparing { current } => ui.preparing(&current),
                OpEvent::Progress(progress) => ui.progress(&progress),
                OpEvent::Conflict(conflict) => ui.show_conflict(conflict).await,
                OpEvent::LowSpace { needed, available } => ui.ask(
                    "Málo místa",
                    &format!(
                        "Data mají {}, ale v cíli je volných jen {}.\nOperace nejspíš skončí v polovině.",
                        format_bytes(needed),
                        format_bytes(available)
                    ),
                    &[
                        ("P_řerušit", ConflictAction::Abort, None, 0, 0),
                        ("Přesto _pokračovat", ConflictAction::Overwrite, None, 1, 0),
                    ],
                ),
                OpEvent::Finished(mut result) => {
                    ui.finish();
                    if let Some(state) = weak_state.upgrade() {
                        finished(&state, &mut result);
                        if result.outcome == ops::Outcome::Cancelled {
                            state.flash("Operace přerušena");
                        }
                    }
                    job.finish(result.errors);
                    break;
                }
            }
        }
    });
}
