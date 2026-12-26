//! Pages of a PDF in the viewer, one at a time. They are drawn in a thread for the size in which
//! they are shown.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use craft_pdf::syntax::Pdf;
use gtk::gdk::{self, Key};
use gtk::glib;
use gtk::prelude::*;

use crate::document::{self, Picture};

/// Pages the user only passes are not drawn, nor all sizes while the window is being resized.
const PAUSE: Duration = Duration::from_millis(50);
/// Longer side of a page in pixels.
const MAX_SIDE: u32 = 6000;
const ZOOM_STEP: f64 = 1.25;
const ZOOM_RANGE: (f64, f64) = (0.25, 6.0);
/// How far an arrow scrolls.
const ARROW: f64 = 60.0;

#[derive(Clone, Copy, PartialEq)]
enum Place {
    Top,
    Bottom,
    /// The same part of the page.
    Same,
}

/// Draws a page at a scale in pixels per point, as [`document::draw_page`].
type Draw = dyn Fn(&Pdf, usize, f32, &Arc<AtomicBool>) -> Result<Picture, String> + Send + Sync;

struct State {
    root: gtk::ScrolledWindow,
    picture: gtk::Picture,
    /// Why the page is not visible.
    failure: gtk::Label,
    draw_page: Arc<Draw>,
    pdf: Arc<Pdf>,
    page: Cell<usize>,
    /// 1 fits the width of the window.
    zoom: Cell<f64>,
    /// Width for which the page was last drawn.
    width: Cell<i32>,
    /// Stops the drawing that is not needed any more.
    cancel: RefCell<Arc<AtomicBool>>,
    /// Another page is being drawn, the last one is still visible.
    turning: Cell<bool>,
    /// The end of the page is to be shown once its height is known.
    to_bottom: Cell<bool>,
    changed: RefCell<Option<Box<dyn Fn()>>>,
}

impl Drop for State {
    fn drop(&mut self) {
        self.cancel.borrow().store(true, Ordering::Relaxed);
    }
}

pub struct PdfView(Rc<State>);

impl PdfView {
    pub fn new(pdf: Pdf) -> PdfView {
        PdfView::with_drawing(pdf, Arc::new(|pdf, page, scale, cancel| document::draw_page(pdf, page, scale, MAX_SIDE, cancel)))
    }

    fn with_drawing(pdf: Pdf, draw_page: Arc<Draw>) -> PdfView {
        let picture = gtk::Picture::new();
        picture.set_focusable(true);
        picture.set_halign(gtk::Align::Center);
        picture.set_valign(gtk::Align::Start);
        let failure = gtk::Label::new(None);
        failure.set_valign(gtk::Align::Start);
        failure.set_margin_top(48);
        failure.add_css_class("dim-label");
        let page = gtk::Overlay::new();
        page.set_child(Some(&picture));
        page.add_overlay(&failure);
        let root = gtk::ScrolledWindow::new();
        // A bar that comes and goes would change the width again and again.
        root.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Always);
        root.set_child(Some(&page));
        let state = Rc::new(State {
            root,
            picture,
            failure,
            draw_page,
            pdf: Arc::new(pdf),
            page: Cell::new(0),
            zoom: Cell::new(1.0),
            width: Cell::new(0),
            cancel: RefCell::default(),
            turning: Cell::new(false),
            to_bottom: Cell::new(false),
            changed: RefCell::default(),
        });

        let weak = Rc::downgrade(&state);
        state.root.hadjustment().connect_page_size_notify(move |adjustment| {
            let Some(state) = weak.upgrade() else { return };
            if adjustment.page_size() as i32 != state.width.get() {
                state.draw(Place::Same);
            }
        });
        let weak = Rc::downgrade(&state);
        state.root.vadjustment().connect_changed(move |adjustment| {
            if weak.upgrade().is_some_and(|state| state.to_bottom.take()) {
                adjustment.set_value(adjustment.upper());
            }
        });
        let flags = gtk::EventControllerScrollFlags::VERTICAL | gtk::EventControllerScrollFlags::DISCRETE;
        let wheel = gtk::EventControllerScroll::new(flags);
        wheel.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(&state);
        wheel.connect_scroll(move |wheel, _, step| {
            let Some(state) = weak.upgrade().filter(|_| step != 0.0) else { return glib::Propagation::Proceed };
            if wheel.current_event_state().contains(gdk::ModifierType::CONTROL_MASK) {
                state.zoom_by(if step < 0.0 { ZOOM_STEP } else { 1.0 / ZOOM_STEP });
                return glib::Propagation::Stop;
            }
            if state.at_edge(step) && !state.turning.get() {
                state.turn(step);
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        state.root.add_controller(wheel);
        PdfView(state)
    }

    pub fn widget(&self) -> &gtk::ScrolledWindow {
        &self.0.root
    }

    pub fn focus(&self) {
        self.0.picture.grab_focus();
    }

    /// Called when another page or size is shown, or the page cannot be.
    pub fn connect_changed(&self, changed: impl Fn() + 'static) {
        self.0.changed.replace(Some(Box::new(changed)));
    }

    pub fn status(&self) -> String {
        let state = &self.0;
        let zoom = match state.zoom.get() {
            zoom if (zoom - 1.0).abs() < 0.01 => String::new(),
            zoom => format!(", {:.0} % šířky", zoom * 100.0),
        };
        let failure = match state.failure.text() {
            text if text.is_empty() => String::new(),
            text => format!(": {text}"),
        };
        format!("PDF, strana {} z {}{zoom}{failure}", state.page.get() + 1, state.pdf.pages().len())
    }

    /// Handles a key; false when it means nothing here.
    pub fn key(&self, key: Key) -> bool {
        let state = &self.0;
        let last = state.pdf.pages().len() - 1;
        let page_step = state.root.vadjustment().page_size() * 0.9;
        let wide = state.root.hadjustment().upper() > state.root.hadjustment().page_size() + 1.0;
        match key {
            Key::Page_Down | Key::KP_Page_Down | Key::space => state.scroll(page_step),
            Key::Page_Up | Key::KP_Page_Up | Key::BackSpace => state.scroll(-page_step),
            Key::Down | Key::KP_Down => state.scroll(ARROW),
            Key::Up | Key::KP_Up => state.scroll(-ARROW),
            Key::Left | Key::KP_Left if wide => move_by(&state.root.hadjustment(), -ARROW),
            Key::Right | Key::KP_Right if wide => move_by(&state.root.hadjustment(), ARROW),
            Key::Left | Key::KP_Left => state.go_to(state.page.get().saturating_sub(1), Place::Top),
            Key::Right | Key::KP_Right => state.go_to(state.page.get() + 1, Place::Top),
            Key::Home | Key::KP_Home => state.go_to(0, Place::Top),
            Key::End | Key::KP_End => state.go_to(last, Place::Top),
            Key::plus | Key::KP_Add | Key::equal => state.zoom_by(ZOOM_STEP),
            Key::minus | Key::KP_Subtract => state.zoom_by(1.0 / ZOOM_STEP),
            Key::_0 | Key::KP_0 => state.zoom_by(1.0 / state.zoom.get()),
            _ => return false,
        }
        true
    }
}

fn move_by(adjustment: &gtk::Adjustment, step: f64) {
    adjustment.set_value(adjustment.value() + step);
}

impl State {
    /// There is nothing more to scroll in this direction.
    fn at_edge(&self, step: f64) -> bool {
        let adjustment = self.root.vadjustment();
        if step < 0.0 {
            adjustment.value() < adjustment.lower() + 1.0
        } else {
            adjustment.value() + adjustment.page_size() > adjustment.upper() - 1.0
        }
    }

    /// Scrolls the page, and from its edge goes to the next one.
    fn scroll(self: &Rc<Self>, step: f64) {
        if !self.at_edge(step) {
            move_by(&self.root.vadjustment(), step);
        } else if !self.turning.get() {
            self.turn(step);
        }
    }

    fn turn(self: &Rc<Self>, direction: f64) {
        if direction > 0.0 {
            self.go_to(self.page.get() + 1, Place::Top);
        } else if let Some(page) = self.page.get().checked_sub(1) {
            self.go_to(page, Place::Bottom);
        }
    }

    fn go_to(self: &Rc<Self>, page: usize, place: Place) {
        if page >= self.pdf.pages().len() {
            return;
        }
        if page == self.page.get() {
            if place == Place::Top {
                self.root.vadjustment().set_value(0.0);
            }
            return;
        }
        self.page.set(page);
        self.turning.set(true);
        self.failure.set_text("");
        self.draw(place);
        self.notify();
    }

    fn zoom_by(self: &Rc<Self>, factor: f64) {
        let zoom = (self.zoom.get() * factor).clamp(ZOOM_RANGE.0, ZOOM_RANGE.1);
        if zoom != self.zoom.get() {
            self.zoom.set(zoom);
            // A page that is only being drawn is to start at its top.
            self.draw(if self.turning.get() { Place::Top } else { Place::Same });
            self.notify();
        }
    }

    fn notify(&self) {
        if let Some(changed) = &*self.changed.borrow() {
            changed();
        }
    }

    /// Draws the page; until it is done, the last one stays.
    fn draw(self: &Rc<Self>, place: Place) {
        let width = self.root.hadjustment().page_size() as i32;
        if width < 1 {
            // Not on the screen yet.
            return;
        }
        // The window may be resized before a turned page is drawn.
        let place = if place == Place::Same && self.turning.get() { Place::Top } else { place };
        self.width.set(width);
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel.replace(Arc::clone(&cancel)).store(true, Ordering::Relaxed);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            glib::timeout_future(PAUSE).await;
            draw_later(weak, width, place, cancel).await;
        });
    }

    fn show(&self, picture: Result<Picture, String>, size: (i32, i32), place: Place) {
        let adjustment = self.root.vadjustment();
        let position = adjustment.value() / adjustment.upper().max(1.0);
        self.turning.set(false);
        self.picture.set_size_request(size.0, size.1);
        let (picture, failure) = match picture {
            Ok(picture) => (Some(texture(picture)), String::new()),
            Err(failure) => (None, failure),
        };
        self.picture.set_paintable(picture.as_ref());
        if self.failure.text() != failure {
            self.failure.set_text(&failure);
            self.notify();
        }
        self.to_bottom.set(false);
        match place {
            Place::Top => adjustment.set_value(0.0),
            // The height may stay the same, or change only when the window is laid out.
            Place::Bottom => {
                adjustment.set_value(adjustment.upper());
                self.to_bottom.set(true);
            }
            Place::Same => {
                let adjustment = adjustment.clone();
                glib::idle_add_local_once(move || adjustment.set_value(position * adjustment.upper()));
            }
        }
    }
}

async fn draw_later(weak: Weak<State>, width: i32, place: Place, cancel: Arc<AtomicBool>) {
    let is_needed = || !cancel.load(Ordering::Relaxed);
    let Some((receiver, size)) = weak.upgrade().filter(|_| is_needed()).map(|state| {
        let page = state.page.get();
        let (page_width, page_height) = document::page_size(&state.pdf, page).unwrap_or((595.0, 842.0));
        let shown = f64::from(width) * state.zoom.get();
        let size = (shown as i32, (shown * f64::from(page_height / page_width)).min(1e6) as i32);
        let scale = shown * f64::from(state.root.scale_factor()) / f64::from(page_width);
        let (sender, receiver) = async_channel::bounded(1);
        let (pdf, cancel, draw_page) = (Arc::clone(&state.pdf), Arc::clone(&cancel), Arc::clone(&state.draw_page));
        std::thread::spawn(move || {
            let _ = sender.send_blocking(draw_page(&pdf, page, scale as f32, &cancel));
        });
        (receiver, size)
    }) else {
        return;
    };
    // Nothing comes when the drawing panicked.
    let picture = receiver.recv().await.unwrap_or_else(|_| Err(document::PAGE_FAILED.to_owned()));
    if let Some(state) = weak.upgrade().filter(|_| is_needed()) {
        state.show(picture, size, place);
    }
}

pub fn texture(picture: Picture) -> gdk::Texture {
    let stride = picture.width as usize * 4;
    let pixels = glib::Bytes::from_owned(picture.pixels);
    // The page is opaque, so it does not matter that the colors are multiplied by alpha.
    let format = gdk::MemoryFormat::R8g8b8a8;
    gdk::MemoryTexture::new(picture.width as i32, picture.height as i32, format, &pixels, stride).upcast()
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Called from the only test with widgets, with a function that handles events until
    /// something is true.
    pub fn pages_that_fail(wait_for: impl Fn(&str, &dyn Fn() -> bool)) {
        let pdf = craft_pdf::open(Arc::new(document::tests::pdf(&[(100, 100); 4])), None).unwrap();
        // The second page fails, the third one panics, and a failure of the fourth one comes
        // when it is let go.
        let (release, released) = std::sync::mpsc::channel::<()>();
        let (released, late) = (Mutex::new(released), Arc::new(AtomicBool::new(false)));
        let is_late = Arc::clone(&late);
        let view = PdfView::with_drawing(pdf, Arc::new(move |_, page, _, _| match page {
            0 => Ok(Picture { width: 1, height: 1, pixels: vec![0; 4] }),
            1 => Err("Chyba.".to_owned()),
            2 => panic!("a page that cannot be drawn"),
            _ => {
                is_late.store(true, Ordering::Relaxed);
                released.lock().unwrap().recv().unwrap();
                Err("Pozdní chyba.".to_owned())
            }
        }));
        let statuses = Rc::new(RefCell::new(Vec::new()));
        let (seen, weak) = (Rc::clone(&statuses), Rc::downgrade(&view.0));
        view.connect_changed(move || seen.borrow_mut().extend(weak.upgrade().map(|state| PdfView(state).status())));
        let is_visible = || view.0.picture.paintable().is_some();

        view.0.root.hadjustment().set_page_size(300.0);
        wait_for("first page", &is_visible);
        view.key(Key::Right);
        assert_eq!(view.status(), "PDF, strana 2 z 4");
        wait_for("failure", &|| view.status() == "PDF, strana 2 z 4: Chyba.");
        assert!(!is_visible());
        // The window with the status is told.
        assert_eq!(statuses.borrow().last(), Some(&view.status()));
        view.key(Key::Right);
        wait_for("panic", &|| view.status() == "PDF, strana 3 z 4: Stranu nelze zobrazit.");

        view.key(Key::Right);
        wait_for("fourth page", &|| late.load(Ordering::Relaxed));
        view.key(Key::Home);
        wait_for("first page again", &is_visible);
        release.send(()).unwrap();
        let start = std::time::Instant::now();
        wait_for("late failure", &|| start.elapsed() > Duration::from_millis(200));
        assert!(is_visible());
        assert_eq!(view.status(), "PDF, strana 1 z 4");
    }
}
