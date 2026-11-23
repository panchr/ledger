//! Which version of each issue the local copy of an S3 store holds.
//!
//! Two files in `.ledger/.cache/remote/`:
//!
//! ```text
//! etags         One `<id> <etag> [<saves>]` line per issue, sorted by ID,
//!               under a first line that names this table: a space and a
//!               random number. Always replaced whole.
//! etags.recent  What changed since `etags` was written, oldest first, under
//!               a first line naming the table it belongs to. `<id> -` means
//!               the issue has no copy any more.
//! ```
//!
//! A save or a sync changes a handful of issues, and a project can have a
//! hundred thousand. So a change is added to the end of the small second
//! file instead of writing the whole table again, and one issue is found by
//! binary search instead of reading every line. When the second file passes
//! `RECENT_LIMIT`, it's folded into the first.
//!
//! Reading needs no lock, as long as `etags.recent` is read before `etags`.
//! The recent changes only count if they name the table that is then read,
//! so a table replaced in between is used as it is, and changes left behind
//! by a crash between writing a new table and removing the old changes are
//! ignored. Changing either file needs the lock on the local copy.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::remote::write_atomic;

const TABLE: &str = "etags";
const RECENT: &str = "etags.recent";
/// Fold the recent changes into the table once they take this many bytes.
/// Small enough to read in well under a millisecond, large enough that the
/// whole table is rewritten only once in a thousand or so changes.
const RECENT_LIMIT: usize = 128 * 1024;
/// Asked about more issues than this at once, read the whole table rather
/// than search it for each.
const SEARCH_LIMIT: usize = 256;
/// How much of the table to read at a time while searching it. A line is
/// rarely longer than this.
const PROBE: usize = 512;

/// What the copy knows about the version of an issue it holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Known {
    pub etag: String,
    /// The version's history: the changes it includes, newest first (see
    /// "Saving" in `remote.rs`).
    pub saves: String,
}

/// The table of versions in one local copy.
pub(crate) struct Versions {
    dir: PathBuf,
}

impl Versions {
    pub fn new(dir: &Path) -> Versions {
        Versions { dir: dir.to_path_buf() }
    }

    /// Every issue's version. Missing or unreadable files mean none.
    pub fn all(&self) -> HashMap<String, Known> {
        let recent = self.recent();
        let text = fs::read_to_string(self.dir.join(TABLE)).unwrap_or_default();
        let (name, lines) = split_name(&text);
        let mut all: HashMap<String, Known> =
            lines.lines().filter_map(parse_known).map(|(id, known)| (id.to_string(), known)).collect();
        if let Some((of, changes)) = &recent
            && *of == name
        {
            for (id, known) in changes.lines().filter_map(parse_change) {
                match known {
                    Some(known) => all.insert(id.to_string(), known),
                    None => all.remove(id),
                };
            }
        }
        all
    }

    /// The versions of these issues. An issue that's missing from the answer
    /// has no known version. (Asked about a great many, this answers for
    /// every issue, which is quicker than looking each one up.)
    pub fn of<S: AsRef<str>>(&self, ids: &[S]) -> HashMap<String, Known> {
        if ids.is_empty() {
            return HashMap::new();
        }
        if ids.len() > SEARCH_LIMIT {
            return self.all();
        }
        let recent = self.recent();
        let mut table = Table::open(&self.dir.join(TABLE));
        let name = table.as_ref().map_or(0, |t| t.name);
        let wanted: HashSet<&str> = ids.iter().map(AsRef::as_ref).collect();
        // The last change to each issue wins.
        let mut changed: HashMap<&str, Option<Known>> = HashMap::new();
        if let Some((of, changes)) = &recent
            && *of == name
        {
            for (id, known) in changes.lines().filter_map(parse_change) {
                if wanted.contains(id) {
                    changed.insert(id, known);
                }
            }
        }
        let mut found = HashMap::with_capacity(wanted.len());
        for id in wanted {
            let known = match changed.remove(id) {
                Some(known) => known,
                None => table.as_mut().and_then(|t| t.find(id)),
            };
            if let Some(known) = known {
                found.insert(id.to_string(), known);
            }
        }
        found
    }

    /// The version of one issue.
    pub fn get(&self, id: &str) -> Option<Known> {
        self.of(&[id]).remove(id)
    }

    /// Note that these issues changed: `Some` is the version the copy holds
    /// now, `None` means the copy is gone. The caller holds the lock.
    pub fn record(&self, changes: &[(&str, Option<&Known>)]) -> Result<()> {
        if changes.is_empty() {
            return Ok(());
        }
        if changes.len() > SEARCH_LIMIT {
            // Nearly everything changed (a first sync, say), so write the
            // table once rather than the changes and then the table.
            let mut all = self.all();
            for (id, known) in changes {
                match known {
                    Some(known) => all.insert(id.to_string(), (*known).clone()),
                    None => all.remove(*id),
                };
            }
            return self.replace(&all);
        }
        let mut lines = String::with_capacity(changes.len() * 64);
        for (id, known) in changes {
            match known {
                Some(known) => push_line(&mut lines, id, known),
                None => {
                    lines.push_str(id);
                    lines.push_str(" -\n");
                }
            }
        }
        let name = Table::open(&self.dir.join(TABLE)).map_or(0, |t| t.name);
        let path = self.dir.join(RECENT);
        // A last line with no end was cut short by a crash; write over it.
        let whole = fs::read(&path).ok().map(whole_lines).filter(|so_far| {
            std::str::from_utf8(so_far).is_ok_and(|text| !text.is_empty() && split_name(text).0 == name)
        });
        let Some(whole) = whole.map(|so_far| so_far.len()) else {
            // The first change to this table. Whatever is there belongs to
            // an older one.
            return write_atomic(&path, format!(" {name}\n{lines}").as_bytes());
        };
        let mut file = fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .with_context(|| format!("couldn't open {}", path.display()))?;
        file.set_len(whole as u64)
            .and_then(|()| file.seek(SeekFrom::End(0)))
            .and_then(|_| file.write_all(lines.as_bytes()))
            .with_context(|| format!("couldn't write {}", path.display()))?;
        drop(file);
        if whole + lines.len() > RECENT_LIMIT {
            self.replace(&self.all())?;
        }
        Ok(())
    }

    /// Write the whole table. The caller holds the lock, and `all` came from
    /// `all()` while it did.
    pub fn replace(&self, all: &HashMap<String, Known>) -> Result<()> {
        let mut sorted: Vec<(&String, &Known)> = all.iter().collect();
        sorted.sort_unstable_by(|a, b| a.0.cmp(b.0));
        let mut text = String::with_capacity(24 + sorted.len() * 64);
        // A new name, so changes recorded against the old table can never be
        // taken for changes to this one.
        text.push_str(&format!(" {}\n", fastrand::u64(1..)));
        for (id, known) in sorted {
            push_line(&mut text, id, known);
        }
        write_atomic(&self.dir.join(TABLE), text.as_bytes())?;
        // Best effort: left behind, it names the old table and is ignored.
        let _ = fs::remove_file(self.dir.join(RECENT));
        Ok(())
    }

    /// Forget every version.
    pub fn clear(&self) {
        let _ = fs::remove_file(self.dir.join(RECENT));
        let _ = fs::remove_file(self.dir.join(TABLE));
    }

    /// The recent changes: the name of the table they belong to, and every
    /// complete line.
    fn recent(&self) -> Option<(u64, String)> {
        // A last line with no end is still being written, or was cut short.
        let mut text = String::from_utf8(whole_lines(fs::read(self.dir.join(RECENT)).ok()?)).ok()?;
        let (name, lines) = split_name(&text);
        let start = text.len() - lines.len();
        text.drain(..start);
        Some((name, text))
    }
}

/// The table file, open for searching.
struct Table {
    file: fs::File,
    name: u64,
    /// Where the lines start, after the name.
    start: u64,
    len: u64,
}

impl Table {
    fn open(path: &Path) -> Option<Table> {
        let mut file = fs::File::open(path).ok()?;
        let len = file.metadata().ok()?.len();
        let mut first = [0u8; 32];
        let got = read_at(&mut file, 0, &mut first).ok()?;
        // Only the first line: the bytes after it may stop halfway through
        // a character.
        let line = first[..got].iter().position(|b| *b == b'\n').map(|end| &first[..=end]);
        let (name, start) = match line.and_then(|line| std::str::from_utf8(line).ok()) {
            Some(line) if split_name(line).1.is_empty() => (split_name(line).0, line.len() as u64),
            _ => (0, 0),
        };
        Some(Table { file, name, start, len })
    }

    /// Find one issue's line by binary search. An unreadable table knows
    /// nothing, like a missing one.
    fn find(&mut self, id: &str) -> Option<Known> {
        self.search(id).ok().flatten()
    }

    fn search(&mut self, id: &str) -> io::Result<Option<Known>> {
        // The line for `id`, if there is one, starts at or after `low` and
        // before `high`. `low` is always the start of a line.
        let (mut low, mut high) = (self.start, self.len);
        let mut line = Vec::with_capacity(PROBE);
        while low < high {
            let middle = low + (high - low) / 2;
            // The first line that starts at or after the middle.
            let from = if middle == low { low } else { self.next_line(middle - 1)? };
            if from >= high {
                high = middle;
                continue;
            }
            let after = self.read_line(from, &mut line)?;
            let found = line.split(|b| *b == b' ').next().unwrap_or_default();
            match found.cmp(id.as_bytes()) {
                Ordering::Equal => {
                    return Ok(std::str::from_utf8(&line).ok().and_then(parse_known).map(|(_, known)| known));
                }
                Ordering::Less => low = after,
                Ordering::Greater => high = middle,
            }
        }
        Ok(None)
    }

    /// Where the line after the first line break at or after `from` starts
    /// (the end of the file, if there's no line break).
    fn next_line(&mut self, mut from: u64) -> io::Result<u64> {
        let mut chunk = [0u8; PROBE];
        loop {
            let got = read_at(&mut self.file, from, &mut chunk)?;
            if got == 0 {
                return Ok(self.len);
            }
            if let Some(end) = chunk[..got].iter().position(|b| *b == b'\n') {
                return Ok(from + end as u64 + 1);
            }
            from += got as u64;
        }
    }

    /// Read the line that starts at `from` into `line`, without its line
    /// break, and say where the next one starts.
    fn read_line(&mut self, from: u64, line: &mut Vec<u8>) -> io::Result<u64> {
        line.clear();
        let mut chunk = [0u8; PROBE];
        let mut at = from;
        loop {
            let got = read_at(&mut self.file, at, &mut chunk)?;
            if got == 0 {
                return Ok(self.len);
            }
            if let Some(end) = chunk[..got].iter().position(|b| *b == b'\n') {
                line.extend_from_slice(&chunk[..end]);
                return Ok(at + end as u64 + 1);
            }
            line.extend_from_slice(&chunk[..got]);
            at += got as u64;
        }
    }
}

/// Fill as much of `buf` as the file has from `at` on.
fn read_at(file: &mut fs::File, at: u64, buf: &mut [u8]) -> io::Result<usize> {
    file.seek(SeekFrom::Start(at))?;
    let mut got = 0;
    while got < buf.len() {
        match file.read(&mut buf[got..])? {
            0 => break,
            n => got += n,
        }
    }
    Ok(got)
}

/// A file's complete lines: everything up to its last line break. (Cut here
/// before reading it as text, since a line cut short can end halfway through
/// a character.)
fn whole_lines(mut bytes: Vec<u8>) -> Vec<u8> {
    bytes.truncate(bytes.iter().rposition(|b| *b == b'\n').map_or(0, |end| end + 1));
    bytes
}

/// Split a file into the table name on its first line and the lines after
/// it. A table written before tables had names has none, which reads as 0.
fn split_name(text: &str) -> (u64, &str) {
    text.strip_prefix(' ')
        .and_then(|rest| rest.split_once('\n'))
        .and_then(|(name, lines)| Some((name.trim_end().parse().ok()?, lines)))
        .unwrap_or((0, text))
}

/// One line of the table.
fn parse_known(line: &str) -> Option<(&str, Known)> {
    let mut parts = line.split(' ');
    let id = parts.next().filter(|id| !id.is_empty())?;
    let etag = parts.next().filter(|etag| !etag.is_empty())?.to_string();
    let saves = parts.next().unwrap_or_default().to_string();
    Some((id, Known { etag, saves }))
}

/// One recent change: an issue's new version, or `None` if its copy is gone.
fn parse_change(line: &str) -> Option<(&str, Option<Known>)> {
    let (id, known) = parse_known(line)?;
    Some((id, (known.etag != "-").then_some(known)))
}

fn push_line(text: &mut String, id: &str, known: &Known) {
    text.push_str(id);
    text.push(' ');
    text.push_str(&known.etag);
    if !known.saves.is_empty() {
        text.push(' ');
        text.push_str(&known.saves);
    }
    text.push('\n');
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known(etag: &str, saves: &str) -> Known {
        Known { etag: etag.into(), saves: saves.into() }
    }

    /// A table of `count` issues with IDs of different lengths, some with
    /// histories long enough that a line is longer than one probe.
    fn filled(count: usize) -> (tempfile::TempDir, Versions, HashMap<String, Known>) {
        let dir = tempfile::TempDir::new().unwrap();
        let versions = Versions::new(dir.path());
        let all: HashMap<String, Known> = (0..count)
            .map(|n| {
                let id = format!("t-{}{}", "x".repeat(n % 7), n * 7919 % 100_003);
                let saves = if n % 5 == 0 { "s".repeat(n % 900) } else { String::new() };
                (id, known(&format!("{:032x}", n * 31), &saves))
            })
            .collect();
        versions.replace(&all).unwrap();
        (dir, versions, all)
    }

    #[test]
    fn finds_every_issue_and_nothing_else() {
        for count in [0, 1, 2, 3, 10, 257, 2000] {
            let (_dir, versions, all) = filled(count);
            assert_eq!(versions.all(), all);
            for (id, known) in &all {
                assert_eq!(versions.get(id).as_ref(), Some(known), "{id} of {count}");
            }
            for missing in ["", "a", "t-", "t-0x", "t-x", "t-xxxxxxx9", "zzz", "t-5 "] {
                if !all.contains_key(missing) {
                    assert_eq!(versions.get(missing), None, "{missing:?} of {count}");
                }
            }
        }
    }

    #[test]
    fn recent_changes_win_over_the_table() {
        let (dir, versions, mut all) = filled(300);
        let mut ids: Vec<String> = all.keys().cloned().collect();
        ids.sort();
        let (changed, removed) = (ids[10].clone(), ids[20].clone());
        versions
            .record(&[
                (&changed, Some(&known("new", "s1,s2"))),
                (&removed, None),
                ("t-brand-new", Some(&known("first", ""))),
            ])
            .unwrap();
        // And again, so the later of two changes to one issue is the one kept.
        versions.record(&[(&changed, Some(&known("newer", "s3,s1,s2")))]).unwrap();
        all.insert(changed.clone(), known("newer", "s3,s1,s2"));
        all.remove(&removed);
        all.insert("t-brand-new".into(), known("first", ""));
        assert_eq!(versions.all(), all);
        assert_eq!(versions.get(&changed), Some(known("newer", "s3,s1,s2")));
        assert_eq!(versions.get(&removed), None);
        assert_eq!(versions.get("t-brand-new"), Some(known("first", "")));
        assert_eq!(versions.of(&[ids[0].as_str(), removed.as_str(), "t-brand-new"]).len(), 2);
        // The table itself wasn't written again.
        assert!(dir.path().join(RECENT).exists());
    }

    #[test]
    fn many_changes_are_folded_into_the_table() {
        let (dir, versions, mut all) = filled(50);
        let history = "h".repeat(200);
        for n in 0..1000 {
            let id = format!("t-new{n}");
            versions.record(&[(&id, Some(&known("etag", &history)))]).unwrap();
            all.insert(id, known("etag", &history));
        }
        assert_eq!(versions.all(), all);
        let recent = fs::metadata(dir.path().join(RECENT)).map(|m| m.len()).unwrap_or(0);
        assert!(recent < RECENT_LIMIT as u64, "the recent changes were never folded in: {recent} bytes");
        assert_eq!(versions.get("t-new0"), Some(known("etag", &history)));
        // A great many at once go straight into the table.
        let lots: Vec<(String, Known)> = (0..400).map(|n| (format!("t-lot{n}"), known("lot", ""))).collect();
        let changes: Vec<(&str, Option<&Known>)> = lots.iter().map(|(id, k)| (id.as_str(), Some(k))).collect();
        versions.record(&changes).unwrap();
        all.extend(lots);
        assert_eq!(versions.all(), all);
        assert!(!dir.path().join(RECENT).exists());
    }

    #[test]
    fn changes_left_from_an_older_table_are_ignored() {
        let (dir, versions, all) = filled(20);
        let id = all.keys().next().unwrap().clone();
        versions.record(&[(&id, Some(&known("stale", "")))]).unwrap();
        let left_behind = fs::read(dir.path().join(RECENT)).unwrap();
        // A new table is written, and the crash comes before the old changes
        // are removed.
        let mut newer = versions.all();
        newer.insert(id.clone(), known("current", ""));
        versions.replace(&newer).unwrap();
        fs::write(dir.path().join(RECENT), left_behind).unwrap();
        assert_eq!(versions.get(&id), Some(known("current", "")));
        assert_eq!(versions.all(), newer);
        // The next change starts afresh instead of adding to them.
        versions.record(&[("t-next", Some(&known("next", "")))]).unwrap();
        assert_eq!(versions.get(&id), Some(known("current", "")));
        assert_eq!(versions.get("t-next"), Some(known("next", "")));
    }

    #[test]
    fn a_change_cut_short_is_ignored_and_written_over() {
        let (dir, versions, all) = filled(20);
        let id = all.keys().next().unwrap().clone();
        versions.record(&[("t-whole", Some(&known("whole", "")))]).unwrap();
        let path = dir.path().join(RECENT);
        let mut torn = fs::read(&path).unwrap();
        // Cut off in the middle of a character, even.
        torn.extend_from_slice(&"t-caf\u{e9}".as_bytes()[..6]);
        fs::write(&path, &torn).unwrap();
        assert_eq!(versions.get("t-whole"), Some(known("whole", "")));
        torn.truncate(torn.len() - 6);
        torn.extend_from_slice(format!("{id} 0123").as_bytes());
        fs::write(&path, torn).unwrap();
        assert_eq!(versions.get(&id), all.get(&id).cloned());
        assert_eq!(versions.get("t-whole"), Some(known("whole", "")));
        versions.record(&[("t-after", Some(&known("after", "")))]).unwrap();
        assert_eq!(versions.get(&id), all.get(&id).cloned());
        assert_eq!(versions.get("t-after"), Some(known("after", "")));
        assert_eq!(versions.get("t-whole"), Some(known("whole", "")));
    }

    #[test]
    fn reads_a_table_written_before_tables_had_names() {
        let dir = tempfile::TempDir::new().unwrap();
        fs::write(dir.path().join(TABLE), "t-1 abc s1,s2\nt-2 def\n").unwrap();
        let versions = Versions::new(dir.path());
        assert_eq!(versions.get("t-1"), Some(known("abc", "s1,s2")));
        assert_eq!(versions.get("t-2"), Some(known("def", "")));
        versions.record(&[("t-2", None), ("t-3", Some(&known("ghi", "")))]).unwrap();
        assert_eq!(versions.get("t-2"), None);
        assert_eq!(versions.all().len(), 2);
    }

    #[test]
    fn reads_lines_with_and_without_a_history() {
        assert_eq!(parse_known("t-1 abc s1,s2"), Some(("t-1", known("abc", "s1,s2"))));
        assert_eq!(parse_known("t-1 abc"), Some(("t-1", known("abc", ""))));
        assert_eq!(parse_known("t-1"), None);
        assert_eq!(parse_change("t-1 -"), Some(("t-1", None)));
    }

    #[test]
    fn clearing_forgets_everything() {
        let (_dir, versions, _) = filled(5);
        versions.record(&[("t-more", Some(&known("more", "")))]).unwrap();
        versions.clear();
        assert!(versions.all().is_empty());
        assert_eq!(versions.get("t-more"), None);
    }
}
