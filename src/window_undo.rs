//! Undoing the last operations (Ctrl+Z).

use std::ops::RangeInclusive;

use super::*;
use crate::copied::Contents;
use crate::model::count_items;
use crate::ops::Placed;
use crate::overwritten::{self, Moment};
use crate::trashed;

/// Older operations are forgotten.
const KEPT: usize = 30;

/// What was done and how to return it.
pub(super) enum Done {
    /// Old and new paths, on this computer or on a server, and when it began.
    Renamed(BatchRename, Moment),
    Moved(Vec<Placed>),
    Copied(Vec<Placed>),
    /// Paths as the trash remembers them and when it began and ended.
    Trashed(Vec<PathBuf>, RangeInclusive<i64>),
    /// A file, or directories from the deepest one.
    Created(Vec<PathBuf>),
}

impl Done {
    /// Panels can show a directory under the path of a link, see [`overwritten::real`].
    pub fn renamed(mut batch: BatchRename, since: Moment) -> Self {
        if batch.server.is_none() {
            for path in batch.pairs.iter_mut().flat_map(|(old, new)| [old, new]) {
                *path = overwritten::real(path);
            }
        }
        Done::Renamed(batch, since)
    }

    fn is_empty(&self) -> bool {
        match self {
            Done::Renamed(batch, _) => batch.pairs.is_empty(),
            Done::Moved(items) | Done::Copied(items) => items.is_empty(),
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
    pub fn add_placed(&self, kind: OpKind, placed: Vec<Placed>) {
        self.add(match kind {
            OpKind::Copy => Done::Copied(placed),
            OpKind::Move => Done::Moved(placed),
        });
    }

    /// Forgets what a later operation, perhaps one that still runs, has replaced: undoing it
    /// would return something else than was put there. That holds for whole directories as well
    /// when only a part of them was replaced, except that a new name of a directory changes
    /// nothing about what is in it. Neither can be undone what was done on a server whose settings
    /// lead to another one now.
    fn valid(&self) -> std::sync::MutexGuard<'_, Vec<Arc<Done>>> {
        let stays = |item: &Placed| !overwritten::since(&item.to, item.since);
        let mut list = self.list();
        list.retain(|done| match &**done {
            Done::Renamed(BatchRename { server: Some(server), .. }, _) => {
                crate::remote::conn::get(&server.id).is_none_or(|connection| connection.server.same_target(server))
            }
            _ => true,
        });
        for done in list.iter_mut() {
            let left = match &**done {
                Done::Renamed(BatchRename { server: None, pairs }, since) => {
                    let stays = |pair: &&(PathBuf, PathBuf)| !overwritten::itself_since(&pair.1, *since);
                    if pairs.iter().all(|pair| stays(&pair)) {
                        continue;
                    }
                    let pairs = pairs.iter().filter(stays).cloned().collect();
                    Done::Renamed(BatchRename { server: None, pairs }, *since)
                }
                Done::Moved(items) if !items.iter().all(stays) => {
                    Done::Moved(items.iter().filter(|item| stays(item)).cloned().collect())
                }
                Done::Copied(items) if !items.iter().all(stays) => {
                    Done::Copied(items.iter().filter(|item| stays(item)).cloned().collect())
                }
                _ => continue,
            };
            *done = Arc::new(left);
        }
        list.retain(|done| !done.is_empty());
        list
    }

    fn last(&self) -> Option<Arc<Done>> {
        self.valid().last().cloned()
    }

    /// Takes the operation out; `None` when it is there no more or has changed.
    fn take(&self, done: Arc<Done>) -> Option<Done> {
        let mut list = self.valid();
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
        Done::Renamed(BatchRename { pairs, .. }, _) => {
            let (_, directory) = items(pairs.iter().map(|(_, new)| new));
            let what = match &pairs[..] {
                [(old, new)] => format!("Vrátit jméno „{}“ zpět na „{}“?", wait::name(new), wait::name(old)),
                _ => format!("Vrátit původní jména poslednímu přejmenování? Položek: {}", pairs.len()),
            };
            (format!("{what}\n\n{directory}"), "Vrátit jména")
        }
        Done::Moved(moved) => {
            let (what, from) = items(moved.iter().map(|item| &item.from));
            let (_, to) = items(moved.iter().map(|item| &item.to));
            (format!("Přesunout {what} zpět?\n\nZ: {to}\nDo: {from}"), "Přesunout zpět")
        }
        Done::Copied(copies) => {
            let (what, directory) = items(copies.iter().map(|item| &item.to));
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
        Done::Renamed(BatchRename { server, pairs }, since) => {
            let pairs = pairs.into_iter().map(|(old, new)| (new, old)).collect();
            return run_batch_rename(window, state, None, "Vracím původní jména", BatchRename { server, pairs }, Some(since));
        }
        Done::Moved(moved) => {
            if !try_begin_busy(state) {
                return;
            }
            let back = moved.iter().map(|item| (item.to.clone(), item.from.clone())).collect();
            let start = |line: Line| {
                drop(ops::start(ops::Work::MoveTo(back), line.events, line.replies, line.cancel, line.paused));
            };
            // What an interrupted return left can be tried again.
            let finished = move |state: &Rc<WindowState>, result: &mut ops::OpResult| {
                if result.outcome == ops::Outcome::Cancelled || !result.errors.is_empty() {
                    let returned = |moved: &Placed| result.placed.iter().any(|item| item.from == moved.to);
                    state.history.add(Done::Moved(moved.into_iter().filter(|item| !returned(item)).collect()));
                }
            };
            return show_operation(window, state, None, "Přesouvání zpět", start, finished);
        }
        Done::Copied(copies) => Box::new(move || remove_copies(copies.into_iter().map(|item| (item.to, item.contents)).collect())),
        Done::Trashed(paths, deleted) => Box::new(move || trashed::restore_deleted(&paths, &deleted)),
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

    /// Both servers show the same directory, so the same paths are on both of them.
    #[test]
    fn renaming_is_not_undone_on_another_server() {
        use crate::remote::{conn, servers::Server, sftp::tests::local_session, virtual_path};
        let (Some(first), Some(second), Some(third)) = (local_session(), local_session(), local_session()) else { return };
        let temp = tempfile::tempdir().unwrap();
        let [old, new] = ["a", "b"].map(|name| temp.path().join(name));
        fs::write(&old, "x").unwrap();
        let server = Server { host: "a.invalid".to_owned(), ..Server::new() };
        let moved = Server { host: "b.invalid".to_owned(), ..server.clone() };
        let history = History::default();
        let there = vec![(virtual_path(&server.id, &old), virtual_path(&server.id, &new))];
        let back: Vec<_> = there.iter().cloned().map(|(old, new)| (new, old)).collect();
        let rename = |pairs: &Vec<_>, undone| {
            let batch = BatchRename { server: Some(server.clone()), pairs: pairs.clone() };
            rename_batch(batch, undone, &history, &AtomicBool::new(false), &mut |_| {}).errors.len()
        };

        let connection = conn::tests::registered(&server, Some(first));
        assert_eq!(rename(&there, None), 0);
        assert!(new.exists() && history.last().is_some());
        connection.disconnect();
        // It can still be connected again.
        let shown = history.last().unwrap();

        // The question was shown before the address has changed.
        let connection = conn::tests::registered(&moved, Some(second));
        assert!(history.take(shown).is_none() && history.last().is_none());
        assert_eq!(rename(&back, Some(overwritten::now())), 1);
        assert!(new.exists() && !old.exists());
        connection.disconnect();

        // Another name of the server does not matter.
        let connection = conn::tests::registered(&Server { name: "jiný název".to_owned(), ..server.clone() }, Some(third));
        assert!(history.last().is_some());
        assert_eq!(rename(&back, Some(overwritten::now())), 0);
        assert!(old.exists() && !new.exists());
        connection.disconnect();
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
            history.add_placed(kind, result.placed);
        };
        let left = || {
            let names = |done: &Arc<Done>| match &**done {
                Done::Moved(items) | Done::Copied(items) => items.iter().map(|item| wait::name(&item.to)).collect::<Vec<_>>(),
                _ => panic!(),
            };
            history.valid().iter().map(names).collect::<Vec<_>>()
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
            history.add_placed(kind, result.placed);
        };
        run(OpKind::Copy, &["a/tree"], "dest");
        fs::remove_dir_all(root.join("dest/tree")).unwrap();
        run(OpKind::Move, &["a/tree", "a/other"], "dest");
        let renamed = vec![(root.join("dest/old"), root.join("dest/tree"))];
        history.add(Done::Renamed(BatchRename { server: None, pairs: renamed }, overwritten::now()));
        run(OpKind::Move, &["b/x"], "dest/tree/sub");
        // Returning the directory would take the new file with it.
        let list = history.valid();
        assert!(matches!(&*list[0], Done::Moved(items) if items.len() == 1 && items[0].to == root.join("dest/other")));
        // With another name it stays where the user has put it.
        assert!(matches!(&*list[1], Done::Renamed(batch, _) if batch.pairs.len() == 1));
        assert_eq!(list.len(), 2);
    }

    /// A long operation puts an item to its place and another one replaces it, before either of
    /// them ends.
    #[test]
    fn items_replaced_by_an_overlapping_operation_are_not_undone() {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::portable::canonicalize(temp.path()).unwrap();
        for name in ["a", "b", "dest"] {
            fs::create_dir(root.join(name)).unwrap();
        }
        for name in ["a/x", "a/y", "b/x", "b/z"] {
            fs::write(root.join(name), name).unwrap();
        }
        let op = |names: &[&str]| {
            let sources = names.iter().map(|name| root.join(name)).collect();
            Op { kind: OpKind::Move, sources, dest_dir: root.join("dest") }
        };
        let no = AtomicBool::new(false);
        let history = History::default();
        let mut inner = None;
        let events = |_| {
            if inner.is_none() && root.join("dest/x").exists() {
                let placed = ops::execute(op(&["b/x", "b/z"]), |_| true, |_| ops::ConflictAction::Overwrite, &no).placed;
                inner = Some(placed);
            }
            true
        };
        let outer = ops::execute(op(&["a/x", "a/y"]), events, |_| panic!("nothing is there"), &no);
        assert_eq!(fs::read_to_string(root.join("dest/x")).unwrap(), "b/x");
        history.add_placed(OpKind::Move, outer.placed);
        let names = |done: &Done| match done {
            Done::Moved(items) => items.iter().map(|item| wait::name(&item.to)).collect::<Vec<_>>(),
            _ => panic!(),
        };
        let shown = history.last().unwrap();
        assert_eq!(names(&shown), ["y"]);
        history.add_placed(OpKind::Move, inner.unwrap());
        assert_eq!(names(&history.last().unwrap()), ["z"]);
        // It is replaced while the question is shown and what replaces it still runs.
        overwritten::note(&root.join("dest/y"));
        assert!(history.take(shown).is_none());
        assert_eq!(history.valid().len(), 1);
    }

    /// Something else can then come to the empty place.
    #[test]
    fn deleted_items_are_not_undone() {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::portable::canonicalize(temp.path()).unwrap();
        for name in ["a/tree", "b/dir", "dest/dir"] {
            fs::create_dir_all(root.join(name)).unwrap();
        }
        for name in ["a/x", "a/y", "a/z", "a/tree/1", "b/dir/x"] {
            fs::write(root.join(name), name).unwrap();
        }
        let history = History::default();
        let run = |sources: &[&str], dest: &str| {
            let sources = sources.iter().map(|name| root.join(name)).collect();
            let op = Op { kind: OpKind::Move, sources, dest_dir: root.join(dest) };
            let result = ops::execute(op, |_| true, |_| ops::ConflictAction::Overwrite, &AtomicBool::new(false));
            assert!(result.errors.is_empty(), "{:?}", result.errors);
            history.add_placed(OpKind::Move, result.placed);
        };
        let left = || {
            let names = |done: &Arc<Done>| match &**done {
                Done::Moved(items) => items.iter().map(|item| wait::name(&item.to)).collect::<Vec<_>>(),
                _ => panic!(),
            };
            history.valid().iter().map(names).collect::<Vec<_>>()
        };
        run(&["a/y", "a/tree"], "dest");
        run(&["a/z"], "dest/tree");
        run(&["a/x"], "dest/dir");
        assert_eq!(left(), [vec!["y", "tree"], vec!["z"], vec!["x"]]);
        assert!(ops::delete_permanently(vec![root.join("dest/tree")]).is_empty());
        assert_eq!(left(), [["y"], ["x"]]);
        // Another program makes the place empty and merging puts there something else.
        fs::remove_file(root.join("dest/dir/x")).unwrap();
        run(&["b/dir"], "dest");
        assert_eq!(fs::read_to_string(root.join("dest/dir/x")).unwrap(), "b/dir/x");
        assert_eq!(left(), [["y"]]);
    }

    #[test]
    fn questions() {
        let paths = |names: &[&str]| names.iter().map(|name| Path::new("/a").join(name)).collect::<Vec<_>>();
        let (text, _) = question(&Done::Trashed(paths(&["x.txt"]), 0..=0));
        assert_eq!(text.lines().next(), Some("Obnovit z koše „x.txt“?"));
        let (text, _) = question(&Done::Trashed(paths(&["b/x", "b/y", "c/x"]), 0..=0));
        assert_eq!(text.replace('\\', "/"), "Obnovit z koše 3 položky?\n\n/a/b a další složky (1)");
        let moved = paths(&["x", "y"]).into_iter().map(|from| Placed { from, to: "/b/x".into(), contents: Contents::default(), since: overwritten::now() }).collect();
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
