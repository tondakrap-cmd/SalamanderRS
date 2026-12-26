//! Checksums of a file, for the tab of the properties dialog.

use std::cell::{Cell, RefCell};
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use gtk::glib::{self, Checksum, ChecksumType};
use gtk::prelude::*;

const KINDS: [(&str, ChecksumType); 4] = [
    ("MD5", ChecksumType::Md5),
    ("SHA-1", ChecksumType::Sha1),
    ("SHA-256", ChecksumType::Sha256),
    ("SHA-512", ChecksumType::Sha512),
];
const CHUNK: usize = 1024 * 1024;

pub type Sums = [String; KINDS.len()];

/// Reads the file once and counts each sum in its own thread. `None` after a cancel.
pub fn compute(path: &Path, cancel: &AtomicBool, progress: &mut dyn FnMut(u64)) -> io::Result<Option<Sums>> {
    let mut file = File::open(path)?;
    thread::scope(|scope| {
        let workers = KINDS.map(|(_, kind)| {
            let (sender, receiver) = mpsc::sync_channel::<Arc<Vec<u8>>>(4);
            let worker = scope.spawn(move || {
                let mut sum = Checksum::new(kind)?;
                receiver.iter().for_each(|chunk| sum.update(&chunk));
                sum.string().map(|text| text.to_string())
            });
            (sender, worker)
        });
        let mut done = 0;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Ok(None);
            }
            let mut chunk = Vec::with_capacity(CHUNK);
            if (&mut file).take(CHUNK as u64).read_to_end(&mut chunk)? == 0 {
                break;
            }
            done += chunk.len() as u64;
            let chunk = Arc::new(chunk);
            // A worker only ends early when GLib does not know its kind.
            workers.iter().for_each(|(sender, _)| drop(sender.send(Arc::clone(&chunk))));
            progress(done);
        }
        let sums = workers.map(|(sender, worker)| {
            drop(sender);
            worker.join().ok().flatten().unwrap_or_else(|| "nelze spočítat".to_owned())
        });
        Ok(Some(sums))
    })
}

/// The checksum in a text like `<sum>  name`, `SHA256 (name) = <sum>` or `SHA-256: <SUM>`.
fn sum_in(text: &str) -> Option<String> {
    let known = |part: &&str| matches!(part.len(), 32 | 40 | 64 | 128) && part.bytes().all(|byte| byte.is_ascii_hexdigit());
    // The sum stands at the beginning or at the end, a name may look like one too.
    let mut parts = text.split(|ch: char| ch.is_whitespace() || matches!(ch, '=' | ':' | '*')).filter(|part| !part.is_empty());
    let first = parts.next()?;
    Some(first).filter(known).or_else(|| parts.next_back().filter(known)).map(str::to_ascii_lowercase)
}

/// What to say about the sum the user wants to compare with, and whether it is the same.
fn verdict(typed: &str, sums: &Sums) -> Option<(String, bool)> {
    if typed.trim().is_empty() {
        return None;
    }
    let Some(wanted) = sum_in(typed) else {
        return Some(("Tohle není součet MD5, SHA-1, SHA-256 ani SHA-512.".to_owned(), false));
    };
    let index = sums.iter().position(|sum| sum.len() == wanted.len())?;
    let name = KINDS[index].0;
    Some(if sums[index] == wanted {
        (format!("✔ Souhlasí ({name})."), true)
    } else {
        (format!("✘ Nesouhlasí! Soubor má jiný součet {name}."), false)
    })
}

struct Page {
    path: PathBuf,
    size: u64,
    values: [gtk::Label; KINDS.len()],
    copies: [gtk::Button; KINDS.len()],
    typed: gtk::Entry,
    verdict: gtk::Label,
    sums: RefCell<Option<Sums>>,
    started: Cell<bool>,
    cancel: Arc<AtomicBool>,
}

impl Page {
    fn compare(&self) {
        let verdict = self.sums.borrow().as_ref().and_then(|sums| verdict(&self.typed.text(), sums));
        self.verdict.remove_css_class("success");
        self.verdict.remove_css_class("error");
        match verdict {
            Some((text, same)) => {
                self.verdict.set_text(&text);
                self.verdict.add_css_class(if same { "success" } else { "error" });
            }
            None => self.verdict.set_text(""),
        }
    }

    fn say(&self, text: &str) {
        self.values.iter().for_each(|label| label.set_text(text));
    }

    fn start(self: &Rc<Self>) {
        if self.started.replace(true) {
            return;
        }
        self.say("Počítám…");
        let (sender, receiver) = async_channel::bounded(4);
        let (path, cancel) = (self.path.clone(), Arc::clone(&self.cancel));
        thread::spawn(move || {
            let mut last = Instant::now();
            let result = compute(&path, &cancel, &mut |done| {
                if last.elapsed() >= Duration::from_millis(200) {
                    last = Instant::now();
                    let _ = sender.send_blocking(Err(done));
                }
            });
            let _ = sender.send_blocking(Ok(result));
        });
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok(message) = receiver.recv().await {
                let Some(page) = weak.upgrade() else { return };
                match message {
                    Err(done) => page.say(&format!("Počítám… {} %", done.saturating_mul(100).checked_div(page.size).unwrap_or(0).min(100))),
                    Ok(Ok(Some(sums))) => {
                        for ((label, button), sum) in page.values.iter().zip(&page.copies).zip(&sums) {
                            label.set_text(sum);
                            button.set_sensitive(true);
                        }
                        page.sums.replace(Some(sums));
                        page.compare();
                    }
                    Ok(Ok(None)) => return,
                    Ok(Err(error)) => page.say(&format!("Nelze přečíst: {error}")),
                }
            }
        });
    }
}

/// The content of the tab. The sums are counted when it is shown for the first time.
pub fn page(path: &Path, size: u64) -> gtk::Widget {
    let grid = gtk::Grid::new();
    grid.set_column_spacing(12);
    grid.set_row_spacing(8);
    let value = |_| {
        let label = gtk::Label::new(None);
        label.set_xalign(0.0);
        label.set_yalign(0.0);
        label.set_hexpand(true);
        label.set_selectable(true);
        label.set_can_focus(false);
        label.set_wrap(true);
        label.set_wrap_mode(gtk::pango::WrapMode::Char);
        label.set_max_width_chars(64);
        label.add_css_class("monospace");
        label
    };
    let copy = |_| {
        let button = gtk::Button::from_icon_name("edit-copy-symbolic");
        button.set_tooltip_text(Some("Zkopírovat do schránky"));
        button.set_valign(gtk::Align::Start);
        button.add_css_class("flat");
        button.set_sensitive(false);
        button
    };
    let page = Rc::new(Page {
        path: path.to_path_buf(),
        size,
        values: KINDS.map(value),
        copies: KINDS.map(copy),
        typed: gtk::Entry::new(),
        verdict: gtk::Label::new(None),
        sums: RefCell::default(),
        started: Cell::new(false),
        cancel: Arc::default(),
    });
    for (row, (name, _)) in (0..).zip(KINDS) {
        let title = gtk::Label::new(Some(&format!("{name}:")));
        title.set_xalign(1.0);
        title.set_yalign(0.0);
        title.add_css_class("dim-label");
        grid.attach(&title, 0, row, 1, 1);
        let index = row as usize;
        grid.attach(&page.values[index], 1, row, 1, 1);
        grid.attach(&page.copies[index], 2, row, 1, 1);
        let label = page.values[index].clone();
        page.copies[index].connect_clicked(move |button| button.clipboard().set_text(&label.text()));
    }
    let title = gtk::Label::with_mnemonic("Porovnat _s:");
    title.set_xalign(1.0);
    title.set_mnemonic_widget(Some(&page.typed));
    page.typed.set_placeholder_text(Some("Vložte součet z webu nebo ze souboru"));
    page.typed.set_hexpand(true);
    grid.attach(&title, 0, 4, 1, 1);
    grid.attach(&page.typed, 1, 4, 2, 1);
    page.verdict.set_xalign(0.0);
    page.verdict.add_css_class("verdict");
    grid.attach(&page.verdict, 1, 5, 2, 1);

    let weak = Rc::downgrade(&page);
    page.typed.connect_changed(move |_| {
        if let Some(page) = weak.upgrade() {
            page.compare();
        }
    });
    // The page lives as long as its widgets.
    let shown = Rc::clone(&page);
    grid.connect_map(move |_| shown.start());
    grid.connect_destroy(move |_| page.cancel.store(true, Ordering::Relaxed));
    grid.upcast()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sums_of_a_file() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("a");
        std::fs::write(&path, "abc").unwrap();
        let sums = compute(&path, &AtomicBool::new(false), &mut |_| {}).unwrap().unwrap();
        assert_eq!(sums[0], "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(sums[1], "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(sums[2], "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert!(sums[3].starts_with("ddaf35a193617abacc417349ae204131") && sums[3].len() == 128);

        // More parts than one.
        let data: Vec<u8> = (0..CHUNK * 2 + 7).map(|at| (at % 251) as u8).collect();
        std::fs::write(&path, &data).unwrap();
        let mut reported = Vec::new();
        let sums = compute(&path, &AtomicBool::new(false), &mut |done| reported.push(done)).unwrap().unwrap();
        assert_eq!(reported, [CHUNK as u64, 2 * CHUNK as u64, data.len() as u64]);
        let mut whole = Checksum::new(ChecksumType::Sha256).unwrap();
        whole.update(&data);
        assert_eq!(Some(sums[2].as_str()), whole.string().as_deref());

        assert!(compute(&path, &AtomicBool::new(true), &mut |_| {}).unwrap().is_none());
        assert!(compute(&temp.path().join("none"), &AtomicBool::new(false), &mut |_| {}).is_err());
    }

    #[test]
    fn comparing() {
        let sums = [32, 40, 64, 128].map(|length| "ab".repeat(length / 2));
        let same = |text: &str| verdict(text, &sums).map(|(_, same)| same);
        let sha = &sums[2];
        assert_eq!(same("  "), None);
        assert_eq!(same(&sha.to_uppercase()), Some(true));
        assert_eq!(same(&format!("{sha}  file.iso\n")), Some(true));
        assert_eq!(same(&format!("{sha} *file.iso")), Some(true));
        assert_eq!(same(&format!("SHA256 (můj file.iso) = {sha}")), Some(true));
        assert_eq!(same(&format!("sha256:{sha}")), Some(true));
        assert_eq!(same(&sums[0]), Some(true));
        assert_eq!(same(&"0".repeat(64)), Some(false));
        assert_eq!(same("hello"), Some(false));
        assert!(verdict(&"0".repeat(40), &sums).unwrap().0.contains("SHA-1"));
    }
}
