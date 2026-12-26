//! Undoing the last operations (Ctrl+Z).

use super::*;
use crate::arrived::path_key;
use crate::copied::Contents;
use crate::model::count_items;
use crate::trashed;

/// Older operations are forgotten.
const KEPT: usize = 30;

/// What was done and how to return it.
pub(super) enum Done {
    /// Old and new paths, on this computer or on a server.
    Renamed(BatchRename),
    /// Where the items had been and where they are.
    Moved(Vec<(PathBuf, PathBuf)>),
    Copied(Vec<(PathBuf, Contents)>),
    /// Paths as the trash remembers them and when it was.
    Trashed(Vec<PathBuf>, i64),
    /// A file, or directories from the deepest one.
    Created(Vec<PathBuf>),
}

impl Done {
    fn is_empty(&self) -> bool {
        match self {
            Done::Renamed(batch) => batch.pairs.is_empty(),
            Done::Moved(pairs) => pairs.is_empty(),
            Done::Copied(copies) => copies.is_empty(),
            Done::Trashed(paths, _) | Done::Created(paths) => paths.is_empty(),
        }
    }
}

/// Operations that can be undone, the last one at the end. Threads add to it as well.
#[derive(Clone, Default)]
pub(super) struct History(Arc<Mutex<Vec<Arc<Done>>>>);

impl History {
    fn list(&self) -> std::sync::MutexGuard<'_, Vec<Arc<Done>>> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn add(&self, done: Done) {
        if done.is_empty() {
            return;
        }
        let mut list = self.list();
        list.push(Arc::new(done));
        let extra = list.len().saturating_sub(KEPT);
        list.drain(..extra);
    }

    /// Notes what an operation put to its destination.
    pub fn add_placed(&self, kind: OpKind, placed: Vec<ops::Placed>) {
        self.add(match kind {
            OpKind::Copy => Done::Copied(placed.into_iter().map(|item| (item.to, item.contents)).collect()),
            OpKind::Move => Done::Moved(placed.into_iter().map(|item| (item.from, item.to)).collect()),
        });
    }

    /// An operation has replaced what is at these paths, see [`ops::OpResult::replaced`]. Undoing
    /// an earlier one would return something else than it had put there. That holds for whole
    /// directories as well when only a part of them was replaced, except that a new name of
    /// a directory changes nothing about what is in it.
    pub fn forget(&self, replaced: &HashSet<String>) {
        if replaced.is_empty() {
            return;
        }
        let touched: HashSet<&Path> = replaced.iter().flat_map(|path| Path::new(path).ancestors()).collect();
        let stays = |path: &PathBuf| !touched.contains(Path::new(&path_key(path)));
        let keeps_name = |path: &PathBuf| !replaced.contains(&path_key(path));
        let mut list = self.list();
        for done in list.iter_mut() {
            let left = match &**done {
                Done::Renamed(BatchRename { server: None, pairs }) if !pairs.iter().all(|(_, new)| keeps_name(new)) => {
                    let pairs = pairs.iter().filter(|(_, new)| keeps_name(new)).cloned().collect();
                    Done::Renamed(BatchRename { server: None, pairs })
                }
                Done::Moved(pairs) if !pairs.iter().all(|(_, to)| stays(to)) => {
                    Done::Moved(pairs.iter().filter(|(_, to)| stays(to)).cloned().collect())
                }
                Done::Copied(copies) if !copies.iter().all(|(path, _)| stays(path)) => {
                    Done::Copied(copies.iter().filter(|(path, _)| stays(path)).cloned().collect())
                }
                _ => continue,
            };
            *done = Arc::new(left);
        }
        list.retain(|done| !done.is_empty());
    }

    fn last(&self) -> Option<Arc<Done>> {
        self.list().last().cloned()
    }

    /// Takes the operation out; `None` when it is there no more or has changed.
    fn take(&self, done: Arc<Done>) -> Option<Done> {
        let mut list = self.list();
        let at = list.iter().position(|other| Arc::ptr_eq(other, &done))?;
        drop(list.remove(at));
        Arc::into_inner(done)
    }
}

/// "„name“" or "3 items", and the directories they are in.
fn items<'a>(paths: impl Iterator<Item = &'a PathBuf>) -> (String, String) {
    let paths: Vec<_> = paths.collect();
    let number = paths.len();
    let first = paths.first().copied().cloned().unwrap_or_default();
    let mut directories: Vec<_> = paths.iter().filter_map(|path| path.parent()).collect();
    directories.sort();
    directories.dedup();
    let mut directory = directories.first().map(|directory| directory.to_string_lossy().into_owned()).unwrap_or_default();
    if directories.len() > 1 {
        directory.push_str(&format!(" a další složky ({})", directories.len() - 1));
    }
    let what = if number == 1 { format!("„{}“", wait::name(&first)) } else { count_items(number) };
    (what, directory)
}

/// The question and the button that confirms it.
fn question(done: &Done) -> (String, &'static str) {
    match done {
        Done::Renamed(BatchRename { pairs, .. }) => {
            let (_, directory) = items(pairs.iter().map(|(_, new)| new));
            let what = match &pairs[..] {
                [(old, new)] => format!("Vrátit jméno „{}“ zpět na „{}“?", wait::name(new), wait::name(old)),
                _ => format!("Vrátit původní jména poslednímu přejmenování? Položek: {}", pairs.len()),
            };
            (format!("{what}\n\n{directory}"), "Vrátit jména")
        }
        Done::Moved(pairs) => {
            let (what, from) = items(pairs.iter().map(|(from, _)| from));
            let (_, to) = items(pairs.iter().map(|(_, to)| to));
            (format!("Přesunout {what} zpět?\n\nZ: {to}\nDo: {from}"), "Přesunout zpět")
        }
        Done::Copied(copies) => {
            let (what, directory) = items(copies.iter().map(|(path, _)| path));
            (format!("Vrátit kopírování a přesunout {what} do koše?\n\n{directory}"), "Přesunout do koše")
        }
        Done::Trashed(paths, _) => {
            let (what, directory) = items(paths.iter());
            (format!("Obnovit z koše {what}?\n\n{directory}"), "Obnovit")
        }
        Done::Created(paths) => {
            let (what, directory) = items(paths[paths.len() - 1..].iter());
            (format!("Zrušit nově vytvořenou položku {what}? Smaže se, jen když je prázdná.\n\n{directory}"), "Zrušit")
        }
    }
}

pub(super) fn begin_undo(window: &gtk::ApplicationWindow, state: &Rc<WindowState>) {
    if state.busy.get() {
        return;
    }
    let Some(done) = state.history.last() else {
        return state.flash("Není co vrátit");
    };
    let (message, button) = question(&done);
    let weak_state = Rc::downgrade(state);
    let weak_window = window.downgrade();
    dialogs::confirm(window, "Vrátit poslední operaci", &message, button, move || {
        let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) else { return };
        if state.busy.get() {
            return;
        }
        match state.history.take(done) {
            Some(done) => undo(&window, &state, done),
            // By an operation in the background.
            None => state.flash("Mezitím se to změnilo, zkuste to znovu"),
        }
    });
}

fn undo(window: &gtk::ApplicationWindow, state: &Rc<WindowState>, done: Done) {
    let work: Box<dyn FnOnce() -> Vec<OpError> + Send> = match done {
        Done::Renamed(BatchRename { server, pairs }) => {
            let pairs = pairs.into_iter().map(|(old, new)| (new, old)).collect();
            return run_batch_rename(window, state, None, "Vracím původní jména", BatchRename { server, pairs }, true);
        }
        Done::Moved(pairs) => {
            if !try_begin_busy(state) {
                return;
            }
            let back = pairs.iter().map(|(from, to)| (to.clone(), from.clone())).collect();
            let start = |line: Line| {
                drop(ops::start(ops::Work::MoveTo(back), line.events, line.replies, line.cancel, line.paused));
            };
            // What an interrupted return left can be tried again.
            let finished = move |state: &Rc<WindowState>, result: &mut ops::OpResult| {
                state.history.forget(&result.replaced);
                if result.outcome == ops::Outcome::Cancelled || !result.errors.is_empty() {
                    let returned = |path: &PathBuf| result.placed.iter().any(|item| item.from == *path);
                    state.history.add(Done::Moved(pairs.into_iter().filter(|(_, to)| !returned(to)).collect()));
                }
            };
            return show_operation(window, state, None, "Přesouvání zpět", start, finished);
        }
        Done::Copied(copies) => Box::new(move || remove_copies(copies)),
        Done::Trashed(paths, since) => Box::new(move || trashed::restore_deleted(&paths, since)),
        Done::Created(paths) => Box::new(move || remove_empty(&paths)),
    };
    run_quietly(window, state, "Vracím poslední operaci…", work, |window, state, errors| {
        state.left.reload();
        state.right.reload();
        if errors.is_empty() {
            state.flash("Poslední operace vrácena");
        }
        dialogs::show_errors(window, &errors);
    });
}

/// Copies go to the trash, unless the user has worked with them. A directory with anything
/// changed or added stays whole.
fn remove_copies(copies: Vec<(PathBuf, Contents)>) -> Vec<OpError> {
    let mut errors = Vec::new();
    let mut unchanged = Vec::new();
    for (path, contents) in copies {
        let error = match Contents::of(&path) {
            Ok(now) if now == contents => {
                unchanged.push(path);
                continue;
            }
            Ok(_) => "od kopírování se změnilo, proto zůstává".to_owned(),
            // Already deleted by the user.
            Err(_) if fs::symlink_metadata(&path).is_err() => continue,
            Err(error) => format!("nejde zjistit, jestli se od kopírování změnilo, proto zůstává: {error}"),
        };
        errors.push(OpError { source: path, target: None, error });
    }
    errors.extend(ops::trash_paths(unchanged));
    errors
}

/// Removes a created file or directories, only while they are empty.
fn remove_empty(paths: &[PathBuf]) -> Vec<OpError> {
    for path in paths {
        let result = match fs::symlink_metadata(path) {
            Err(_) => continue,
            Ok(metadata) if metadata.is_dir() => fs::remove_dir(path).map_err(|error| match error.kind() {
                io::ErrorKind::DirectoryNotEmpty => "složka už není prázdná, proto zůstává".to_owned(),
                _ => error.to_string(),
            }),
            Ok(metadata) if metadata.is_file() && metadata.len() == 0 => {
                crate::portable::remove_file(path).map_err(|error| error.to_string())
            }
            Ok(_) => Err("soubor už není prázdný, proto zůstává".to_owned()),
        };
        if let Err(error) = result {
            return vec![OpError { source: path.clone(), target: None, error }];
        }
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history() {
        let history = History::default();
        history.add(Done::Created(Vec::new()));
        assert!(history.last().is_none());
        for number in 0..KEPT + 5 {
            history.add(Done::Created(vec![PathBuf::from(number.to_string())]));
        }
        assert_eq!(history.list().len(), KEPT);
        let last = history.last().unwrap();
        assert!(matches!(&*last, Done::Created(paths) if paths[0] == Path::new("34")));
        let same = Arc::clone(&last);
        // Somebody else still uses it.
        assert!(history.take(last).is_none());
        drop(same);
        assert!(history.take(history.last().unwrap()).is_some());
        assert_eq!(history.list().len(), KEPT - 2);
    }

    #[test]
    fn replaced_items_are_not_undone() {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::portable::canonicalize(temp.path()).unwrap();
        let history = History::default();
        for name in ["a/dir", "b/dir", "dest", "c"] {
            fs::create_dir_all(root.join(name)).unwrap();
        }
        for name in ["a/x", "b/x", "a/y", "a/dir/1", "b/dir/2", "c/z"] {
            fs::write(root.join(name), name).unwrap();
        }
        let run = |kind, sources: &[&str]| {
            let sources = sources.iter().map(|name| root.join(name)).collect();
            let op = Op { kind, sources, dest_dir: root.join("dest") };
            let result = ops::execute(op, |_| true, |_| ops::ConflictAction::Overwrite, &AtomicBool::new(false));
            assert!(result.errors.is_empty(), "{:?}", result.errors);
            history.forget(&result.replaced);
            history.add_placed(kind, result.placed);
        };
        let left = || {
            let names = |done: &Arc<Done>| match &**done {
                Done::Moved(pairs) => pairs.iter().map(|(_, to)| wait::name(to)).collect::<Vec<_>>(),
                Done::Copied(copies) => copies.iter().map(|(path, _)| wait::name(path)).collect(),
                _ => panic!(),
            };
            history.list().iter().map(names).collect::<Vec<_>>()
        };
        run(OpKind::Move, &["a/x", "a/y", "a/dir"]);
        assert_eq!(left(), [["x", "y", "dir"]]);
        let shown = history.last().unwrap();
        // A later operation puts something else in place of one item and adds to another.
        run(OpKind::Move, &["b/x", "b/dir"]);
        assert_eq!(left(), [["y"]]);
        assert!(history.take(shown).is_none());
        run(OpKind::Copy, &["c/z"]);
        run(OpKind::Copy, &["c/z"]);
        assert_eq!(left(), [["y"]]);
    }

    #[test]
    fn directories_with_a_replaced_file_are_not_undone() {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::portable::canonicalize(temp.path()).unwrap();
        for name in ["a/tree/sub", "a/other", "b", "dest"] {
            fs::create_dir_all(root.join(name)).unwrap();
        }
        for name in ["a/tree/sub/x", "a/other/x", "b/x"] {
            fs::write(root.join(name), name).unwrap();
        }
        let history = History::default();
        let run = |kind, sources: &[&str], dest: &str| {
            let sources = sources.iter().map(|name| root.join(name)).collect();
            let op = Op { kind, sources, dest_dir: root.join(dest) };
            let result = ops::execute(op, |_| true, |_| ops::ConflictAction::Overwrite, &AtomicBool::new(false));
            assert!(result.errors.is_empty(), "{:?}", result.errors);
            history.forget(&result.replaced);
            history.add_placed(kind, result.placed);
        };
        run(OpKind::Copy, &["a/tree"], "dest");
        fs::remove_dir_all(root.join("dest/tree")).unwrap();
        run(OpKind::Move, &["a/tree", "a/other"], "dest");
        let renamed = vec![(root.join("dest/old"), root.join("dest/tree"))];
        history.add(Done::Renamed(BatchRename { server: None, pairs: renamed }));
        run(OpKind::Move, &["b/x"], "dest/tree/sub");
        // Returning the directory would take the new file with it.
        let list = history.list();
        assert!(matches!(&*list[0], Done::Moved(pairs) if pairs.len() == 1 && pairs[0].1 == root.join("dest/other")));
        // With another name it stays where the user has put it.
        assert!(matches!(&*list[1], Done::Renamed(batch) if batch.pairs.len() == 1));
        assert_eq!(list.len(), 2);
    }

    #[test]
    fn questions() {
        let paths = |names: &[&str]| names.iter().map(|name| Path::new("/a").join(name)).collect::<Vec<_>>();
        let (text, _) = question(&Done::Trashed(paths(&["x.txt"]), 0));
        assert_eq!(text.lines().next(), Some("Obnovit z koše „x.txt“?"));
        let (text, _) = question(&Done::Trashed(paths(&["b/x", "b/y", "c/x"]), 0));
        assert_eq!(text.replace('\\', "/"), "Obnovit z koše 3 položky?\n\n/a/b a další složky (1)");
        let moved = paths(&["x", "y"]).into_iter().map(|path| (path, PathBuf::from("/b/x"))).collect();
        assert_eq!(question(&Done::Moved(moved)).0.replace('\\', "/"), "Přesunout 2 položky zpět?\n\nZ: /b\nDo: /a");
        let created = question(&Done::Created(paths(&["n/deep", "n"]))).0;
        assert!(created.starts_with("Zrušit nově vytvořenou položku „n“?"), "{created}");
    }

    #[test]
    fn only_empty_items_are_removed() {
        let temp = tempfile::tempdir().unwrap();
        let [outer, inner, empty, full] = ["a", "a/b", "empty", "full"].map(|name| temp.path().join(name));
        fs::create_dir_all(&inner).unwrap();
        fs::write(&empty, "").unwrap();
        fs::write(&full, "x").unwrap();
        assert!(remove_empty(std::slice::from_ref(&empty)).is_empty());
        assert!(!empty.exists());
        assert!(remove_empty(std::slice::from_ref(&full))[0].error.contains("není prázdný"));
        fs::write(outer.join("new"), "x").unwrap();
        assert!(remove_empty(&[inner.clone(), outer.clone()])[0].error.contains("není prázdná"));
        assert!(!inner.exists() && outer.exists() && full.exists());
    }

    #[test]
    fn changed_copies_stay() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("copy");
        fs::write(&path, "x").unwrap();
        let contents = Contents::of(&path).unwrap();
        fs::write(&path, "longer").unwrap();
        let errors = remove_copies(vec![(path.clone(), contents), (temp.path().join("gone"), contents)]);
        assert_eq!(errors.len(), 1);
        assert!(path.exists());

        // A directory stays with everything in it.
        let tree = temp.path().join("tree");
        fs::create_dir_all(tree.join("sub")).unwrap();
        fs::write(tree.join("sub/a"), "a").unwrap();
        let contents = Contents::of(&tree).unwrap();
        fs::write(tree.join("sub/mine"), "work").unwrap();
        assert_eq!(remove_copies(vec![(tree.clone(), contents)]).len(), 1);
        assert!(tree.join("sub/a").exists() && tree.join("sub/mine").exists());
    }
}
