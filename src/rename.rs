//! Batch rename: new names from masks, checks before anything is touched, and the renaming
//! itself, which also handles names exchanged among the renamed files.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use crate::model::{format_time, OpError};
use crate::portable;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LetterCase {
    #[default]
    Keep,
    Lower,
    Upper,
    /// Only the first letter of the name is a capital.
    Sentence,
    /// Every word starts with a capital.
    Title,
}

#[derive(Clone, Debug)]
pub struct Rules {
    /// Mask of the name without the extension, see [`expand`].
    pub name: String,
    /// Mask of the extension; not used for directories.
    pub extension: String,
    pub find: String,
    pub replace: String,
    pub match_case: bool,
    pub letters: LetterCase,
    pub counter_start: u64,
    pub counter_step: u64,
    pub counter_digits: usize,
}

impl Default for Rules {
    fn default() -> Self {
        Rules {
            name: "[N]".to_owned(),
            extension: "[E]".to_owned(),
            find: String::new(),
            replace: String::new(),
            match_case: false,
            letters: LetterCase::Keep,
            counter_start: 1,
            counter_step: 1,
            counter_digits: 1,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Source {
    pub path: PathBuf,
    /// Directories have no extension.
    pub is_dir: bool,
    pub modified: Option<SystemTime>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Status {
    Unchanged,
    Ready,
    Problem(String),
}

/// One line of the preview, in the order of the sources.
#[derive(Clone, Debug)]
pub struct Planned {
    pub source: PathBuf,
    pub old: OsString,
    pub new: String,
    pub status: Status,
}

fn split_name(name: &str, is_dir: bool) -> (&str, &str) {
    match name.rfind('.') {
        Some(index) if index > 0 && !is_dir => (&name[..index], &name[index + 1..]),
        _ => (name, ""),
    }
}

/// `[N2-5]` and `[E1-3]`: characters from–to counted from 1; `[N3]` is one character and
/// `[N3-]` everything from the third one.
fn slice(text: &str, range: &str) -> Option<String> {
    if range.is_empty() {
        return Some(text.to_owned());
    }
    let number = |part: &str| part.parse::<usize>().ok().filter(|number| *number > 0);
    let (from, to) = match range.split_once('-') {
        Some((from, "")) => (number(from)?, usize::MAX),
        Some((from, to)) => (number(from)?, number(to)?),
        None => (number(range)?, number(range)?),
    };
    Some(text.chars().skip(from - 1).take((to.saturating_add(1)).saturating_sub(from)).collect())
}

struct Fields<'a> {
    stem: &'a str,
    extension: &'a str,
    parent: &'a str,
    counter: String,
    modified: Option<SystemTime>,
}

/// Replaces the bracketed fields of a mask; brackets with anything unknown stay as text.
fn expand(mask: &str, fields: &Fields) -> String {
    let mut output = String::new();
    let mut rest = mask;
    while let Some(open) = rest.find('[') {
        output.push_str(&rest[..open]);
        rest = &rest[open..];
        let Some(close) = rest.find(']') else {
            break;
        };
        let field = &rest[1..close];
        let time = |format: &str| fields.modified.map(|time| format_time(Some(time), format)).unwrap_or_default();
        let value = match field {
            "C" => Some(fields.counter.clone()),
            "P" => Some(fields.parent.to_owned()),
            "D" => Some(time("%Y-%m-%d")),
            "T" => Some(time("%H-%M-%S")),
            "Y" => Some(time("%Y")),
            "M" => Some(time("%m")),
            _ => match field.split_at_checked(1) {
                Some(("N", range)) => slice(fields.stem, range),
                Some(("E", range)) => slice(fields.extension, range),
                _ => None,
            },
        };
        match value {
            Some(value) => {
                output.push_str(&value);
                rest = &rest[close + 1..];
            }
            None => {
                output.push('[');
                rest = &rest[1..];
            }
        }
    }
    output.push_str(rest);
    output
}

fn fold(ch: char) -> char {
    ch.to_lowercase().next().unwrap_or(ch)
}

fn replace_all(text: &str, find: &str, replace: &str, match_case: bool) -> String {
    if find.is_empty() {
        return text.to_owned();
    }
    if match_case {
        return text.replace(find, replace);
    }
    let text: Vec<char> = text.chars().collect();
    let find: Vec<char> = find.chars().map(fold).collect();
    let mut output = String::new();
    let mut position = 0;
    while position < text.len() {
        let end = position + find.len();
        if end <= text.len() && text[position..end].iter().map(|ch| fold(*ch)).eq(find.iter().copied()) {
            output.push_str(replace);
            position = end;
        } else {
            output.push(text[position]);
            position += 1;
        }
    }
    output
}

fn change_letters(name: &str, is_dir: bool, letters: LetterCase) -> String {
    let words = match letters {
        LetterCase::Keep => return name.to_owned(),
        LetterCase::Lower => return name.to_lowercase(),
        LetterCase::Upper => return name.to_uppercase(),
        LetterCase::Sentence => false,
        LetterCase::Title => true,
    };
    let (stem, extension) = split_name(name, is_dir);
    let mut output = String::new();
    let mut capital = true;
    for ch in stem.chars() {
        if ch.is_alphabetic() {
            if capital {
                output.extend(ch.to_uppercase());
            } else {
                output.extend(ch.to_lowercase());
            }
            capital = false;
        } else {
            // An apostrophe does not start a new word.
            capital |= words && ch != '\'' && ch != '’';
            output.push(ch);
        }
    }
    if name.len() > stem.len() {
        output.push('.');
        output.push_str(&extension.to_lowercase());
    }
    output
}

fn new_name(source: &Source, rules: &Rules, position: u64) -> String {
    let name = source.path.file_name().unwrap_or_default().to_string_lossy();
    let parent = source.path.parent().and_then(Path::file_name).unwrap_or_default().to_string_lossy();
    let (stem, extension) = split_name(&name, source.is_dir);
    let counter = rules.counter_start.saturating_add(rules.counter_step.saturating_mul(position));
    let fields = Fields {
        stem,
        extension,
        parent: &parent,
        counter: format!("{counter:0width$}", width = rules.counter_digits.min(20)),
        modified: source.modified,
    };
    let mut output = expand(&rules.name, &fields);
    if !source.is_dir {
        let extension = expand(&rules.extension, &fields);
        // "name." keeps its dot as long as the masks do not change anything.
        if !extension.is_empty() || name.len() > stem.len() && rules.extension == "[E]" {
            output.push('.');
            output.push_str(&extension);
        }
    }
    let output = replace_all(&output, &rules.find, &rules.replace, rules.match_case);
    change_letters(&output, source.is_dir, rules.letters)
}

/// Why `name` cannot be used, on this system or (for `remote`) on a Unix server.
fn name_problem(name: &str, remote: bool) -> Option<&'static str> {
    if name.is_empty() {
        Some("prázdné jméno")
    } else if name.contains('\0') || !portable::is_single_name(OsStr::new(name)) || !remote && !portable::is_valid_name(name) {
        Some("nepovolené jméno")
    } else if name.len() > 255 {
        Some("příliš dlouhé jméno")
    } else {
        None
    }
}

/// Names that cannot stand next to each other in one directory have equal keys.
fn key(name: &OsStr, remote: bool) -> OsString {
    if cfg!(windows) && !remote {
        name.to_string_lossy().to_lowercase().into()
    } else {
        name.to_os_string()
    }
}

/// Computes the new names. `existing` are all names in the directory, hidden ones included.
pub fn plan(sources: &[Source], rules: &Rules, existing: &HashSet<OsString>, remote: bool) -> Vec<Planned> {
    let mut plan: Vec<Planned> = sources
        .iter()
        .zip(0u64..)
        .map(|(source, position)| {
            let old = source.path.file_name().unwrap_or_default().to_os_string();
            let new = new_name(source, rules, position);
            // Compared with the text form, so a name that is not valid UTF-8 is not "changed"
            // to replacement characters.
            let status = if new == old.to_string_lossy() {
                Status::Unchanged
            } else if let Some(problem) = name_problem(&new, remote) {
                Status::Problem(problem.to_owned())
            } else if old.to_str().is_none() && new.contains('\u{FFFD}') {
                Status::Problem("původní jméno není platný text UTF-8".to_owned())
            } else {
                Status::Ready
            };
            Planned {
                source: source.path.clone(),
                old,
                new,
                status,
            }
        })
        .collect();

    let final_key = |item: &Planned| match item.status {
        Status::Ready => key(OsStr::new(&item.new), remote),
        _ => key(&item.old, remote),
    };
    let mut uses: HashMap<OsString, usize> = HashMap::new();
    for item in &plan {
        *uses.entry(final_key(item)).or_default() += 1;
    }
    let sources: HashSet<OsString> = plan.iter().map(|item| key(&item.old, remote)).collect();
    let existing: HashSet<OsString> = existing.iter().map(|name| key(name, remote)).collect();
    for item in &mut plan {
        if item.status != Status::Ready {
            continue;
        }
        let target = key(OsStr::new(&item.new), remote);
        if uses[&target] > 1 {
            item.status = Status::Problem("stejné jméno jako jiná položka".to_owned());
        } else if existing.contains(&target) && !sources.contains(&target) {
            item.status = Status::Problem("soubor už existuje".to_owned());
        }
    }
    plan
}

#[derive(Debug, Default)]
pub struct Renamed {
    /// Old and new paths; undone by renaming them the other way round.
    pub done: Vec<(PathBuf, PathBuf)>,
    pub errors: Vec<OpError>,
    pub cancelled: bool,
}

/// Renames files by a function that must refuse to replace an existing target. An item whose
/// target is held by another item waits for it; a cycle is opened with a temporary name.
/// `remote` has the same meaning as in [`plan`].
pub fn execute(
    pairs: &[(PathBuf, PathBuf)],
    remote: bool,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
    rename: &mut dyn FnMut(&Path, &Path) -> Result<(), String>,
) -> Renamed {
    struct Item {
        original: PathBuf,
        /// Differs from `original` while the item has a temporary name.
        current: PathBuf,
        target: PathBuf,
    }
    let mut result = Renamed::default();
    let mut waiting: Vec<Item> = pairs
        .iter()
        .map(|(from, to)| Item {
            original: from.clone(),
            current: from.clone(),
            target: to.clone(),
        })
        .collect();
    // An item that failed keeps its name, so whoever waits for the name fails as well.
    let held_key = |path: &Path| key(path.as_os_str(), remote);
    let mut held: HashSet<OsString> = waiting.iter().map(|item| held_key(&item.current)).collect();
    let mut counter = 0u32;

    while !waiting.is_empty() {
        let mut progressed = false;
        let mut blocked = Vec::new();
        for item in waiting {
            // Items with a temporary name are always finished.
            if cancel.load(Ordering::Relaxed) && item.current == item.original {
                result.cancelled = true;
                continue;
            }
            if held_key(&item.target) != held_key(&item.current) && held.contains(&held_key(&item.target)) {
                blocked.push(item);
                continue;
            }
            progressed = true;
            progress(&item.original);
            match rename(&item.current, &item.target) {
                Ok(()) => {
                    held.remove(&held_key(&item.current));
                    result.done.push((item.original, item.target));
                }
                Err(mut error) => {
                    if item.current != item.original {
                        if let Err(back) = restore(&item.current, &item.original, &mut result, &mut held, &held_key, rename) {
                            error.push_str(&back);
                        }
                    }
                    result.errors.push(OpError {
                        source: item.original,
                        target: Some(item.target),
                        error,
                    });
                }
            }
        }
        waiting = blocked;
        if progressed || waiting.is_empty() {
            continue;
        }
        let mut item = waiting.remove(0);
        counter += 1;
        let temporary = item
            .original
            .with_file_name(format!(".salamander-rename-{}-{counter}", std::process::id()));
        // A second pass over the same item means that the name it waits for will not be freed.
        let outcome = if item.current == item.original {
            rename(&item.current, &temporary)
        } else {
            let back = restore(&item.current, &item.original, &mut result, &mut held, &held_key, rename);
            Err(format!("cíl už existuje{}", back.err().unwrap_or_default()))
        };
        match outcome {
            Ok(()) => {
                held.remove(&held_key(&item.current));
                item.current = temporary;
                waiting.push(item);
            }
            Err(error) => result.errors.push(OpError {
                source: item.original,
                target: Some(item.target),
                error,
            }),
        }
    }
    result
}

/// Gives a file with a temporary name its original name back. Whoever got that name meanwhile
/// is returned first; it is possible because the failed item left its target free.
fn restore(
    temporary: &Path,
    original: &Path,
    result: &mut Renamed,
    held: &mut HashSet<OsString>,
    held_key: &dyn Fn(&Path) -> OsString,
    rename: &mut dyn FnMut(&Path, &Path) -> Result<(), String>,
) -> Result<(), String> {
    let mut chain = Vec::new();
    let mut wanted = original.to_path_buf();
    while let Some(index) = result.done.iter().position(|(_, to)| held_key(to) == held_key(&wanted)) {
        let pair = result.done.remove(index);
        wanted.clone_from(&pair.0);
        chain.push(pair);
    }
    for (from, to) in chain.into_iter().rev() {
        let error = match rename(&to, &from) {
            Ok(()) => {
                held.insert(held_key(&from));
                "vráceno kvůli chybě u související položky".to_owned()
            }
            Err(error) => format!("nelze vrátit po chybě u související položky: {error}"),
        };
        result.errors.push(OpError {
            source: from,
            target: Some(to),
            error,
        });
    }
    match rename(temporary, original) {
        Ok(()) => {
            held.insert(held_key(original));
            Ok(())
        }
        Err(error) => Err(format!(
            "; soubor zůstal pod dočasným jménem {} ({error})",
            temporary.to_string_lossy()
        )),
    }
}

/// Renames a local file unless the target exists; changing only the case of letters is
/// allowed on filesystems that do not distinguish it.
pub fn rename_local(from: &Path, to: &Path) -> Result<(), String> {
    let only_case = || {
        let folded = |path: &Path| path.file_name().map(|name| name.to_string_lossy().to_lowercase());
        folded(from) == folded(to) && portable::same_file(from, to)
    };
    match fs::symlink_metadata(to) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
        Ok(_) if from != to && only_case() => {
            // Some filesystems silently keep the old spelling when renaming directly.
            let temporary = from.with_file_name(format!(".salamander-rename-{}-case", std::process::id()));
            if fs::symlink_metadata(&temporary).is_ok() {
                return Err(format!("překáží soubor {}", temporary.to_string_lossy()));
            }
            fs::rename(from, &temporary).map_err(|error| error.to_string())?;
            return fs::rename(&temporary, to).map_err(|error| {
                let back = fs::rename(&temporary, from);
                back.map_or_else(|_| format!("{error}; soubor zůstal pod jménem {}", temporary.to_string_lossy()), |()| error.to_string())
            });
        }
        Ok(_) => return Err("cíl už existuje".to_owned()),
    }
    fs::rename(from, to).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(name: &str) -> Source {
        Source {
            path: Path::new("/data/Dovolená").join(name),
            is_dir: false,
            modified: crate::model::parse_local_time("2024-03-05 14:07:09"),
        }
    }

    fn names(files: &[&str], rules: Rules) -> Vec<String> {
        let sources: Vec<_> = files.iter().map(|name| source(name)).collect();
        plan(&sources, &rules, &HashSet::new(), false).into_iter().map(|item| item.new).collect()
    }

    fn mask(name: &str) -> Rules {
        Rules {
            name: name.to_owned(),
            ..Rules::default()
        }
    }

    #[test]
    fn default_rules_change_nothing() {
        let files = ["a.txt", ".bashrc", "archiv.tar.gz", "bez", "tečka.", "[N].x"];
        let sources: Vec<_> = files.iter().map(|name| source(name)).collect();
        for item in plan(&sources, &Rules::default(), &HashSet::new(), false) {
            assert_eq!(item.status, Status::Unchanged, "{} -> {}", item.old.to_string_lossy(), item.new);
        }
    }

    #[test]
    fn masks_expand_fields() {
        assert_eq!(names(&["IMG.JPG"], mask("[P] [Y][M] [D] [T]")), ["Dovolená 202403 2024-03-05 14-07-09.JPG"]);
        assert_eq!(names(&["žluťoučký.txt"], mask("[N1-3]-[N5]-[N8-]")), ["žlu-o-ký.txt"]);
        // Brackets of unknown fields, reversed ranges and fields inside names stay text.
        assert_eq!(names(&["[C].txt"], mask("[x] [N] [N0] [")), ["[x] [C] [N0] [.txt"]);
        assert_eq!(names(&["abc.txt"], mask("x[N3-2]")), ["x.txt"]);
        let rules = Rules {
            counter_start: 8,
            counter_step: 2,
            counter_digits: 3,
            extension: "jpg".to_owned(),
            ..mask("foto [C]")
        };
        assert_eq!(names(&["b.jpeg", "a", "c.x"], rules.clone()), ["foto 008.jpg", "foto 010.jpg", "foto 012.jpg"]);
        let directory = Source { is_dir: true, ..source("v1.2") };
        assert_eq!(plan(&[directory], &Rules { name: "[N] x".into(), ..rules }, &HashSet::new(), false)[0].new, "v1.2 x");
        assert_eq!(names(&["a.txt"], Rules { extension: String::new(), ..Rules::default() }), ["a"]);
    }

    #[test]
    fn replaces_text_and_changes_letters() {
        let replace = |find: &str, replace: &str, match_case| Rules {
            find: find.to_owned(),
            replace: replace.to_owned(),
            match_case,
            ..Rules::default()
        };
        assert_eq!(names(&["ŽLUTÝ žlutý.txt"], replace("žlutý", "x", false)), ["x x.txt"]);
        assert_eq!(names(&["ŽLUTÝ žlutý.txt"], replace("žlutý", "x", true)), ["ŽLUTÝ x.txt"]);
        assert_eq!(names(&["a_b_c.txt"], replace("_", " ", false)), ["a b c.txt"]);
        assert_eq!(names(&["aaa.jpeg"], replace(".JPEG", ".jpg", false)), ["aaa.jpg"]);
        let letters = |letters| Rules { letters, ..Rules::default() };
        assert_eq!(names(&["ŘEKA U mlýna.JPG"], letters(LetterCase::Lower)), ["řeka u mlýna.jpg"]);
        assert_eq!(names(&["řeka.jpg"], letters(LetterCase::Upper)), ["ŘEKA.JPG"]);
        assert_eq!(names(&["01 ŘEKA U mlýna.JPG"], letters(LetterCase::Sentence)), ["01 Řeka u mlýna.jpg"]);
        assert_eq!(names(&["řeka u-mlýna don't.JPG"], letters(LetterCase::Title)), ["Řeka U-Mlýna Don't.jpg"]);
    }

    #[test]
    fn finds_collisions_and_bad_names() {
        let status = |files: &[&str], rules: Rules, existing: &[&str]| -> Vec<Status> {
            let sources: Vec<_> = files.iter().map(|name| source(name)).collect();
            let existing = files.iter().chain(existing).map(OsString::from).collect();
            plan(&sources, &rules, &existing, false).into_iter().map(|item| item.status).collect()
        };
        let problem = |text: &str| Status::Problem(text.to_owned());
        let same = problem("stejné jméno jako jiná položka");
        assert_eq!(status(&["a.txt", "b.txt"], mask("x"), &[]), [same.clone(), same.clone()]);
        // One of them already has the common name.
        assert_eq!(status(&["a.txt", "x.txt"], mask("x"), &[]), [same, Status::Unchanged]);
        assert_eq!(status(&["a.txt"], mask("x"), &["x.txt"]), [problem("soubor už existuje")]);
        assert_eq!(status(&["a.txt"], mask("x/y"), &[]), [problem("nepovolené jméno")]);
        assert_eq!(status(&["a"], mask(""), &[]), [problem("prázdné jméno")]);
        // 2 -> 3 is free because 3 moves to 4.
        let shift = Rules { counter_start: 3, ..mask("[C]") };
        assert_eq!(status(&["2.txt", "3.txt"], shift, &[]), [Status::Ready, Status::Ready]);
    }

    fn run(dir: &Path, pairs: &[(&str, &str)]) -> Renamed {
        let pairs: Vec<_> = pairs.iter().map(|(from, to)| (dir.join(from), dir.join(to))).collect();
        execute(&pairs, false, &AtomicBool::new(false), &mut |_| {}, &mut rename_local)
    }

    fn contents(dir: &Path) -> Vec<(String, String)> {
        let mut found: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap())
            .map(|entry| (entry.file_name().into_string().unwrap(), fs::read_to_string(entry.path()).unwrap()))
            .collect();
        found.sort();
        found
    }

    fn files(names: &[&str]) -> tempfile::TempDir {
        let temp = tempfile::tempdir().unwrap();
        for name in names {
            fs::write(temp.path().join(name), name).unwrap();
        }
        temp
    }

    fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
        expected.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }

    #[test]
    fn chains_and_cycles_keep_all_files_and_can_be_undone() {
        let temp = files(&["1", "2", "3", "a", "b"]);
        let result = run(temp.path(), &[("1", "2"), ("2", "3"), ("3", "4"), ("a", "b"), ("b", "a")]);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(result.done.len(), 5);
        assert_eq!(contents(temp.path()), pairs(&[("2", "1"), ("3", "2"), ("4", "3"), ("a", "b"), ("b", "a")]));

        let back: Vec<_> = result.done.into_iter().map(|(from, to)| (to, from)).collect();
        let result = execute(&back, false, &AtomicBool::new(false), &mut |_| {}, &mut rename_local);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(contents(temp.path()), pairs(&[("1", "1"), ("2", "2"), ("3", "3"), ("a", "a"), ("b", "b")]));
    }

    #[test]
    fn existing_target_is_never_replaced() {
        let temp = files(&["1", "2", "x"]);
        // "x" appeared after the plan was made, so 2 stays and 1 cannot take its place.
        let result = run(temp.path(), &[("1", "2"), ("2", "x")]);
        assert_eq!(result.errors.len(), 2);
        assert!(result.done.is_empty());
        assert_eq!(contents(temp.path()), pairs(&[("1", "1"), ("2", "2"), ("x", "x")]));
    }

    #[test]
    fn failure_inside_a_cycle_loses_nothing() {
        let temp = files(&["a", "b", "c"]);
        let dir = temp.path().to_path_buf();
        let list = [("a", "b"), ("b", "c"), ("c", "a")].map(|(from, to)| (dir.join(from), dir.join(to)));
        let result = execute(&list, false, &AtomicBool::new(false), &mut |_| {}, &mut |from, to| {
            if from == dir.join("b") {
                return Err("test".to_owned());
            }
            rename_local(from, to)
        });
        assert!(!result.errors.is_empty());
        assert!(result.done.is_empty(), "{:?}", result.done);
        assert_eq!(contents(temp.path()), pairs(&[("a", "a"), ("b", "b"), ("c", "c")]));
    }

    #[test]
    fn swap_of_names_differing_in_case_works() {
        let temp = tempfile::tempdir().unwrap();
        let path = |name: &str| temp.path().join(name);
        fs::write(path("ab"), "1").unwrap();
        fs::write(path("BA"), "2").unwrap();
        let sources = ["ab", "BA"].map(|name| Source { path: path(name), is_dir: false, modified: None });
        let rules = Rules { letters: LetterCase::Lower, ..mask("[N2][N1]") };
        let plan = plan(&sources, &rules, &["ab".into(), "BA".into()].into(), false);
        // Where case matters, the second name waits for the first one only.
        assert!(plan.iter().all(|item| item.status == Status::Ready), "{plan:?}");
        let pairs: Vec<_> = plan.iter().map(|item| (item.source.clone(), path(&item.new))).collect();
        let result = execute(&pairs, false, &AtomicBool::new(false), &mut |_| {}, &mut rename_local);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!((fs::read(path("ba")).unwrap(), fs::read(path("ab")).unwrap()), (b"1".to_vec(), b"2".to_vec()));
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 2);
    }

    #[test]
    fn case_only_rename_works() {
        let temp = files(&["a.TXT"]);
        assert!(run(temp.path(), &[("a.TXT", "A.txt")]).errors.is_empty());
        assert_eq!(contents(temp.path()), pairs(&[("A.txt", "a.TXT")]));
    }
}
