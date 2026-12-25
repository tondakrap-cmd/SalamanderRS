//! Comparing two files: a line diff for text shown side by side (Myers' algorithm over the lines,
//! no dependency), the changed middle of a changed line, and where two byte streams differ.
//! Pure: the caller reads the files and draws the result.

// Taken over from RustyFiles (https://github.com/gelenmedya/rustyfiles, crates/rf-core/src/filediff.rs)
// and shortened. The original is under this license:
//
// MIT License
//
// Copyright (c) 2026 Özer Güzel (gelenmedya)
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.

use std::collections::HashMap;
use std::io::{self, Read};
use std::ops::Range;

/// Past this many inserted and removed lines the middle of the two texts is shown as one changed
/// block instead of being aligned line by line. Myers' algorithm keeps one row of its search
/// per edit to trace the answer back (memory grows with the square of the edits); two unrelated
/// files would otherwise take seconds and hundreds of megabytes for a picture nobody can read.
pub const MAX_EDITS: usize = 2000;

/// What one row of the side-by-side view holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowKind {
    /// The same line on both sides.
    Same,
    /// A line on each side, in the same place of a block of changes.
    Changed,
    /// A line only on the left.
    Removed,
    /// A line only on the right.
    Added,
}

/// One row of the side-by-side view: the line numbers (from 0) it shows on each side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Row {
    pub kind: RowKind,
    pub left: Option<u32>,
    pub right: Option<u32>,
}

/// Two texts lined up side by side.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LineDiff {
    pub rows: Vec<Row>,
    /// Where each block of changes begins (indices into `rows`), in order.
    pub hunks: Vec<usize>,
    /// Lines of the left text that are not on the right (changed ones included).
    pub removed: usize,
    /// Lines of the right text that are not on the left (changed ones included).
    pub added: usize,
    /// The texts differed in more than [`MAX_EDITS`] lines: their differing middle is one block,
    /// not aligned line by line.
    pub coarse: bool,
}

impl LineDiff {
    pub fn is_same(&self) -> bool {
        self.hunks.is_empty()
    }
}

/// The lines of a text: split at `\n`, a `\r` before it dropped (a file saved on Windows and the
/// same one saved elsewhere have the same lines), no empty last line after a final line break.
pub fn split_lines(text: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
    if text.ends_with('\n') || text.is_empty() {
        lines.pop();
    }
    lines
}

/// One step of an edit script, as line numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Edit {
    Same(usize, usize),
    Removed(usize),
    Added(usize),
}

/// Lines up two texts' lines. `None` when `cancelled` said so part way.
pub fn diff_lines<S: AsRef<str>>(a: &[S], b: &[S], cancelled: &dyn Fn() -> bool) -> Option<LineDiff> {
    diff_lines_capped(a, b, MAX_EDITS, cancelled)
}

fn diff_lines_capped<S: AsRef<str>>(a: &[S], b: &[S], max_edits: usize, cancelled: &dyn Fn() -> bool) -> Option<LineDiff> {
    // every distinct line gets a number: the search compares numbers, not strings
    let mut ids: HashMap<&str, u32> = HashMap::new();
    let a_ids = number(&mut ids, a.iter().map(AsRef::as_ref));
    let b_ids = number(&mut ids, b.iter().map(AsRef::as_ref));
    let (edits, coarse) = edit_script(&a_ids, &b_ids, max_edits, cancelled)?;
    Some(rows_of(&edits, coarse))
}

fn number<'a>(ids: &mut HashMap<&'a str, u32>, lines: impl Iterator<Item = &'a str>) -> Vec<u32> {
    lines
        .map(|l| {
            let next = ids.len() as u32;
            *ids.entry(l).or_insert(next)
        })
        .collect()
}

/// The edit script turning `a` into `b`: the common start and end are taken off first (most
/// edits touch a few places of a long file), then Myers' greedy search finds the shortest script
/// for the middle. Past `max_edits` the middle is removed and added as a whole (`true`).
fn edit_script(a: &[u32], b: &[u32], max_edits: usize, cancelled: &dyn Fn() -> bool) -> Option<(Vec<Edit>, bool)> {
    let prefix = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let suffix = a[prefix..].iter().rev().zip(b[prefix..].iter().rev()).take_while(|(x, y)| x == y).count();
    let (ma, mb) = (&a[prefix..a.len() - suffix], &b[prefix..b.len() - suffix]);
    let mut edits: Vec<Edit> = (0..prefix).map(|i| Edit::Same(i, i)).collect();
    let (middle, coarse) = match myers(ma, mb, max_edits, cancelled)? {
        Some(m) => (m, false),
        None => ((0..ma.len()).map(Edit::Removed).chain((0..mb.len()).map(Edit::Added)).collect(), true),
    };
    edits.extend(middle.into_iter().map(|e| match e {
        Edit::Same(x, y) => Edit::Same(x + prefix, y + prefix),
        Edit::Removed(x) => Edit::Removed(x + prefix),
        Edit::Added(y) => Edit::Added(y + prefix),
    }));
    edits.extend((0..suffix).map(|i| Edit::Same(a.len() - suffix + i, b.len() - suffix + i)));
    Some((edits, coarse))
}

/// Myers' O((N+M)·D) greedy search, traced back through the furthest point reached on every
/// diagonal after each step. `Some(None)`: more than `max_edits` edits; `None`: cancelled.
fn myers(a: &[u32], b: &[u32], max_edits: usize, cancelled: &dyn Fn() -> bool) -> Option<Option<Vec<Edit>>> {
    let (n, m) = (a.len() as isize, b.len() as isize);
    if n == 0 || m == 0 {
        let e = (0..a.len()).map(Edit::Removed).chain((0..b.len()).map(Edit::Added)).collect();
        return Some(Some(e));
    }
    let max = (n + m) as usize;
    let limit = max.min(max_edits);
    let off = max as isize + 1;
    let mut v = vec![0i32; 2 * max + 3];
    // before step d, the diagonals d may read (-d-1 ..= d+1)
    let mut trace: Vec<Vec<i32>> = Vec::new();
    for d in 0..=limit as isize {
        if d % 64 == 0 && cancelled() {
            return None;
        }
        trace.push(v[(off - d - 1) as usize..=(off + d + 1) as usize].to_vec());
        let mut k = -d;
        while k <= d {
            let down = k == -d || (k != d && v[(off + k - 1) as usize] < v[(off + k + 1) as usize]);
            let mut x = if down { v[(off + k + 1) as usize] as isize } else { v[(off + k - 1) as usize] as isize + 1 };
            let mut y = x - k;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            v[(off + k) as usize] = x as i32;
            if x >= n && y >= m {
                return Some(Some(trace_back(&trace, n, m)));
            }
            k += 2;
        }
    }
    Some(None)
}

fn trace_back(trace: &[Vec<i32>], n: isize, m: isize) -> Vec<Edit> {
    let mut out = Vec::new();
    let (mut x, mut y) = (n, m);
    for (d, row) in trace.iter().enumerate().rev() {
        let d = d as isize;
        // row[i] is diagonal i - d - 1
        let at = |k: isize| row[(k + d + 1) as usize] as isize;
        let k = x - y;
        let prev_k = if k == -d || (k != d && at(k - 1) < at(k + 1)) { k + 1 } else { k - 1 };
        let prev_x = at(prev_k);
        let prev_y = prev_x - prev_k;
        while x > prev_x && y > prev_y {
            out.push(Edit::Same((x - 1) as usize, (y - 1) as usize));
            x -= 1;
            y -= 1;
        }
        if d > 0 {
            if x == prev_x {
                out.push(Edit::Added((y - 1) as usize));
            } else {
                out.push(Edit::Removed((x - 1) as usize));
            }
        }
        x = prev_x;
        y = prev_y;
    }
    out.reverse();
    out
}

/// The rows of the side-by-side view: in each block of changes the removed and the added lines
/// are paired in order (a changed line faces its new version), the rest stand alone.
fn rows_of(edits: &[Edit], coarse: bool) -> LineDiff {
    let mut d = LineDiff { coarse, ..LineDiff::default() };
    let mut i = 0;
    while i < edits.len() {
        if let Edit::Same(x, y) = edits[i] {
            d.rows.push(Row { kind: RowKind::Same, left: Some(x as u32), right: Some(y as u32) });
            i += 1;
            continue;
        }
        let (mut gone, mut came) = (Vec::new(), Vec::new());
        while i < edits.len() {
            match edits[i] {
                Edit::Removed(x) => gone.push(x as u32),
                Edit::Added(y) => came.push(y as u32),
                Edit::Same(..) => break,
            }
            i += 1;
        }
        d.hunks.push(d.rows.len());
        d.removed += gone.len();
        d.added += came.len();
        for j in 0..gone.len().max(came.len()) {
            let (l, r) = (gone.get(j).copied(), came.get(j).copied());
            let kind = match (l, r) {
                (Some(_), Some(_)) => RowKind::Changed,
                (Some(_), None) => RowKind::Removed,
                _ => RowKind::Added,
            };
            d.rows.push(Row { kind, left: l, right: r });
        }
    }
    d
}

/// The part of a changed line that changed: what is left of each side once the common start and
/// end are taken off (byte ranges on character boundaries; one may be empty).
pub fn changed_span(a: &str, b: &str) -> (Range<usize>, Range<usize>) {
    let start: usize = a.chars().zip(b.chars()).take_while(|(x, y)| x == y).map(|(c, _)| c.len_utf8()).sum();
    let end: usize = a[start..].chars().rev().zip(b[start..].chars().rev()).take_while(|(x, y)| x == y).map(|(c, _)| c.len_utf8()).sum();
    (start..a.len() - end, start..b.len() - end)
}

const CHUNK: usize = 64 * 1024;

fn cancelled_error() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "cancelled")
}

/// Reads until `buf` is full or the stream ends (a single `read` may return less).
fn fill(r: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

/// The offset of the first byte where two streams differ (the shorter one's length when one is
/// the start of the other); `None` when they are the same. An `Interrupted` error when cancelled.
pub fn first_difference(a: &mut impl Read, b: &mut impl Read, cancelled: &dyn Fn() -> bool) -> io::Result<Option<u64>> {
    let mut at = 0;
    let (mut ba, mut bb) = (vec![0u8; CHUNK], vec![0u8; CHUNK]);
    loop {
        if cancelled() {
            return Err(cancelled_error());
        }
        let (na, nb) = (fill(a, &mut ba)?, fill(b, &mut bb)?);
        let n = na.min(nb);
        if ba[..n] != bb[..n] {
            let i = ba[..n].iter().zip(&bb[..n]).take_while(|(a, b)| a == b).count();
            return Ok(Some(at + i as u64));
        }
        if na != nb {
            return Ok(Some(at + n as u64));
        }
        if na < CHUNK {
            return Ok(None);
        }
        at += n as u64;
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    fn never() -> bool {
        false
    }

    fn diff(a: &[&str], b: &[&str]) -> LineDiff {
        diff_lines(a, b, &never).unwrap()
    }

    /// The rows show every line of both sides once, in order, and a "same" row faces equal lines.
    fn check(a: &[&str], b: &[&str], d: &LineDiff) {
        let left: Vec<u32> = d.rows.iter().filter_map(|r| r.left).collect();
        let right: Vec<u32> = d.rows.iter().filter_map(|r| r.right).collect();
        assert_eq!(left, (0..a.len() as u32).collect::<Vec<_>>());
        assert_eq!(right, (0..b.len() as u32).collect::<Vec<_>>());
        for r in &d.rows {
            match r.kind {
                RowKind::Same => assert_eq!(a[r.left.unwrap() as usize], b[r.right.unwrap() as usize]),
                RowKind::Changed => assert!(r.left.is_some() && r.right.is_some()),
                RowKind::Removed => assert!(r.left.is_some() && r.right.is_none()),
                RowKind::Added => assert!(r.left.is_none() && r.right.is_some()),
            }
        }
        let same = d.rows.iter().filter(|r| r.kind == RowKind::Same).count();
        assert_eq!(d.removed, a.len() - same);
        assert_eq!(d.added, b.len() - same);
    }

    fn kinds(d: &LineDiff) -> Vec<RowKind> {
        d.rows.iter().map(|r| r.kind).collect()
    }

    #[test]
    fn lines_ignore_the_line_ending_and_the_last_break() {
        assert_eq!(split_lines("a\r\nb\r\n"), ["a", "b"]);
        assert_eq!(split_lines("a\nb"), ["a", "b"]);
        assert_eq!(split_lines("a\n\nb\n"), ["a", "", "b"]);
        assert!(split_lines("").is_empty());
        assert_eq!(split_lines("\n"), [""]);
    }

    #[test]
    fn same_texts_have_no_change() {
        let a = ["x", "y", "z"];
        let d = diff(&a, &a);
        assert!(d.is_same());
        assert_eq!(kinds(&d), [RowKind::Same; 3]);
        assert!(diff(&[], &[]).rows.is_empty());
    }

    #[test]
    fn a_changed_line_faces_its_new_version() {
        let (a, b) = (["a", "b", "c"], ["a", "x", "c"]);
        let d = diff(&a, &b);
        check(&a, &b, &d);
        assert_eq!(kinds(&d), [RowKind::Same, RowKind::Changed, RowKind::Same]);
        assert_eq!(d.hunks, [1]);
        assert_eq!((d.removed, d.added), (1, 1));
    }

    #[test]
    fn unequal_blocks_pair_what_they_can() {
        let (a, b) = (["a", "b", "c", "d"], ["a", "x", "d"]);
        let d = diff(&a, &b);
        check(&a, &b, &d);
        assert_eq!(kinds(&d), [RowKind::Same, RowKind::Changed, RowKind::Removed, RowKind::Same]);
        let (a, b) = (["head", "tail"], ["head", "new 1", "new 2", "tail"]);
        let d = diff(&a, &b);
        check(&a, &b, &d);
        assert_eq!(kinds(&d), [RowKind::Same, RowKind::Added, RowKind::Added, RowKind::Same]);
        assert_eq!(d.hunks, [1]);
    }

    #[test]
    fn one_side_empty() {
        let d = diff(&[], &["a", "b"]);
        assert_eq!(kinds(&d), [RowKind::Added, RowKind::Added]);
        let d = diff(&["a"], &[]);
        assert_eq!(kinds(&d), [RowKind::Removed]);
        assert_eq!(d.hunks, [0]);
    }

    #[test]
    fn separate_changes_are_separate_hunks() {
        let a = ["1", "2", "3", "4", "5", "6", "7"];
        let b = ["1", "two", "3", "4", "5", "6", "7", "8"];
        let d = diff(&a, &b);
        check(&a, &b, &d);
        assert_eq!(d.hunks, [1, 7]);
        assert_eq!(d.rows[7].kind, RowKind::Added);
    }

    /// Longest common subsequence by the textbook table, to check that the script is shortest.
    fn lcs(a: &[&str], b: &[&str]) -> usize {
        let mut t = vec![vec![0usize; b.len() + 1]; a.len() + 1];
        for i in (0..a.len()).rev() {
            for j in (0..b.len()).rev() {
                t[i][j] = if a[i] == b[j] { t[i + 1][j + 1] + 1 } else { t[i + 1][j].max(t[i][j + 1]) };
            }
        }
        t[0][0]
    }

    #[test]
    fn the_script_is_the_shortest_on_random_texts() {
        // a small xorshift: the same "random" texts on every run, no dependency
        let mut s = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        let words = ["a", "b", "c", "d", "e"];
        for _ in 0..300 {
            let la = (next() % 12) as usize;
            let lb = (next() % 12) as usize;
            let a: Vec<&str> = (0..la).map(|_| words[(next() % 5) as usize]).collect();
            let b: Vec<&str> = (0..lb).map(|_| words[(next() % 5) as usize]).collect();
            let d = diff(&a, &b);
            check(&a, &b, &d);
            let same = d.rows.iter().filter(|r| r.kind == RowKind::Same).count();
            assert_eq!(same, lcs(&a, &b), "{a:?} → {b:?}");
        }
    }

    #[test]
    fn too_many_edits_make_one_block() {
        let a: Vec<String> = (0..50).map(|i| format!("a{i}")).collect();
        let b: Vec<String> = (0..40).map(|i| format!("b{i}")).collect();
        let (mut a, mut b) = (a, b);
        a.insert(0, "same start".into());
        b.insert(0, "same start".into());
        a.push("same end".into());
        b.push("same end".into());
        let d = diff_lines_capped(&a, &b, 10, &never).unwrap();
        assert!(d.coarse);
        let (ra, rb): (Vec<&str>, Vec<&str>) = (a.iter().map(String::as_str).collect(), b.iter().map(String::as_str).collect());
        check(&ra, &rb, &d);
        assert_eq!(d.hunks, [1]);
        assert_eq!((d.removed, d.added), (50, 40));
        // under the cap the same texts are aligned exactly
        assert!(!diff_lines_capped(&a, &b, 1000, &never).unwrap().coarse);
    }

    #[test]
    fn cancelled_gives_nothing() {
        let a: Vec<String> = (0..100).map(|i| format!("a{i}")).collect();
        let b: Vec<String> = (0..100).map(|i| format!("b{i}")).collect();
        assert!(diff_lines(&a, &b, &|| true).is_none());
    }

    #[test]
    fn the_changed_middle_of_a_line() {
        let span = |a: &'static str, b: &'static str| {
            let (x, y) = changed_span(a, b);
            (&a[x], &b[y])
        };
        assert_eq!(span("let x = 1;", "let x = 42;"), ("1", "42"));
        assert_eq!(span("abc", "abbc"), ("", "b"));
        assert_eq!(span("same", "same"), ("", ""));
        assert_eq!(span("çalışma ğ", "çalışma ş"), ("ğ", "ş"));
        assert_eq!(span("", "new"), ("", "new"));
        // the common end does not eat into the common start
        assert_eq!(span("aa", "aaa"), ("", "a"));
    }

    fn bytes_first(a: &[u8], b: &[u8]) -> Option<u64> {
        first_difference(&mut Cursor::new(a), &mut Cursor::new(b), &never).unwrap()
    }

    #[test]
    fn the_first_differing_byte() {
        assert_eq!(bytes_first(b"", b""), None);
        assert_eq!(bytes_first(b"abc", b"abc"), None);
        assert_eq!(bytes_first(b"abc", b"abd"), Some(2));
        assert_eq!(bytes_first(b"abc", b"abcdef"), Some(3), "one is the start of the other");
        assert_eq!(bytes_first(b"", b"x"), Some(0));
        // past the first chunk, and exactly a chunk long
        let mut a = vec![7u8; CHUNK * 2 + 5];
        let b = a.clone();
        assert_eq!(bytes_first(&a, &b), None);
        a[CHUNK + 3] = 8;
        assert_eq!(bytes_first(&a, &b), Some(CHUNK as u64 + 3));
        assert_eq!(bytes_first(&vec![1u8; CHUNK], &vec![1u8; CHUNK + 1]), Some(CHUNK as u64));
    }

    #[test]
    fn a_cancelled_scan_says_so() {
        let e = first_difference(&mut Cursor::new(b"a"), &mut Cursor::new(b"b"), &|| true).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Interrupted);
    }
}
