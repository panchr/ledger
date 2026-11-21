//! Everything a person reads: colors, rows, the detail view, JSON.
//!
//! Rules of thumb:
//! - Colors and decorations (counts, empty-state messages) only appear when
//!   stdout is a terminal. Piped output stays plain and line-oriented.
//! - `NO_COLOR` turns color off; `CLICOLOR_FORCE` turns it on.

use std::fmt::Write as _;
use std::io::IsTerminal;
use std::sync::OnceLock;

use jiff::Timestamp;
use serde::Serialize;

use crate::issue::{Issue, Status, priority_label};
use crate::store::Issues;

// ---------------------------------------------------------------- style ----

pub fn is_tty() -> bool {
    static TTY: OnceLock<bool> = OnceLock::new();
    *TTY.get_or_init(|| std::io::stdout().is_terminal())
}

fn color_enabled() -> bool {
    static COLOR: OnceLock<bool> = OnceLock::new();
    *COLOR.get_or_init(|| {
        if std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()) {
            return false;
        }
        if std::env::var_os("CLICOLOR_FORCE").is_some_and(|v| v != "0") {
            return true;
        }
        is_tty()
    })
}

fn paint(code: &str, text: &str) -> String {
    if color_enabled() { format!("\x1b[{code}m{text}\x1b[0m") } else { text.to_string() }
}

pub fn bold(t: &str) -> String {
    paint("1", t)
}
pub fn dim(t: &str) -> String {
    paint("2", t)
}
pub fn red(t: &str) -> String {
    paint("31", t)
}
pub fn green(t: &str) -> String {
    paint("32", t)
}
pub fn yellow(t: &str) -> String {
    paint("33", t)
}
pub fn cyan(t: &str) -> String {
    paint("36", t)
}

/// ANSI style codes. An empty code means "no styling".
const PLAIN: &str = "";
const CYAN: &str = "36";
const DIM: &str = "2";
const YELLOW: &str = "33";

fn status_code(status: Status) -> &'static str {
    match status {
        Status::Open => PLAIN,
        Status::InProgress => YELLOW,
        Status::Closed => "32",
    }
}

fn priority_code(priority: u8) -> &'static str {
    match priority {
        0 => "1;31",
        1 => "31",
        2 => PLAIN,
        _ => DIM,
    }
}

/// Append `parts` to `out`, styled with `code`. Builds no intermediate strings,
/// which matters when printing 100,000 rows.
fn push_styled(out: &mut String, code: &str, parts: &[&str]) {
    let styled = !code.is_empty() && color_enabled();
    if styled {
        out.push_str("\x1b[");
        out.push_str(code);
        out.push('m');
    }
    for part in parts {
        out.push_str(part);
    }
    if styled {
        out.push_str("\x1b[0m");
    }
}

/// Append `count` spaces.
fn push_spaces(out: &mut String, count: usize) {
    const SPACES: &str = "                                                                ";
    let mut left = count;
    while left > 0 {
        let n = left.min(SPACES.len());
        out.push_str(&SPACES[..n]);
        left -= n;
    }
}

pub fn status_text(status: Status) -> String {
    let mut out = String::new();
    push_styled(&mut out, status_code(status), &[status.symbol(), " ", status.label()]);
    out
}

pub fn priority_text(priority: u8) -> String {
    let mut out = String::new();
    push_styled(
        &mut out,
        priority_code(priority),
        &[PRIORITY_TAGS[priority.min(4) as usize], " ", priority_label(priority)],
    );
    out
}

/// `P0`…`P4`, without formatting a number for every row.
const PRIORITY_TAGS: [&str; 5] = ["P0", "P1", "P2", "P3", "P4"];

pub fn id_text(id: &str) -> String {
    cyan(id)
}

// ----------------------------------------------------------------- rows ----

/// Extra text at the end of a row.
pub enum Note {
    None,
    Tags,
    WaitingOn(Vec<String>),
}

/// Print issues as aligned rows:
///
/// ```text
/// lg-a1b2  ◐ In progress  P1 High    Fix crash when saving    #ui
/// ```
pub fn print_rows(issues: &[&Issue], note: impl Fn(&Issue) -> Note + Sync) {
    use rayon::prelude::*;
    /// Long titles aren't padded past this, so one outlier doesn't push every note far right.
    const MAX_TITLE_PAD: usize = 50;
    /// Rows formatted per task. Big enough that splitting the work costs little.
    const CHUNK: usize = 2048;

    let notes: Vec<Note> = issues.par_iter().map(|issue| note(issue)).collect();
    let has_note = |issue: &Issue, note: &Note| match note {
        Note::None => false,
        Note::Tags => !issue.meta.tags.is_empty(),
        Note::WaitingOn(ids) => !ids.is_empty(),
    };
    // Column widths, as the widest of each column across all rows.
    let (id_w, status_w, prio_w, title_w) = issues
        .par_iter()
        .zip(&notes)
        .map(|(issue, note)| {
            let title_w = if has_note(issue, note) { width(issue.title()).min(MAX_TITLE_PAD) } else { 0 };
            (
                width(issue.id()),
                issue.status().label().len() + 2,
                priority_label(issue.meta.priority).len() + 3,
                title_w,
            )
        })
        .reduce(|| (0, 0, 0, 0), |a, b| (a.0.max(b.0), a.1.max(b.1), a.2.max(b.2), a.3.max(b.3)));

    let chunks: Vec<String> = issues
        .par_chunks(CHUNK)
        .zip(notes.par_chunks(CHUNK))
        .map(|(issues, notes)| {
            // Roughly 100 bytes a row.
            let mut out = String::with_capacity(issues.len() * 100);
            for (issue, note) in issues.iter().zip(notes) {
                let status = issue.status();
                let priority = issue.meta.priority;
                let prio_label = priority_label(priority);
                let title = issue.title();

                push_styled(&mut out, CYAN, &[issue.id()]);
                push_spaces(&mut out, id_w - width(issue.id()) + 2);
                push_styled(&mut out, status_code(status), &[status.symbol(), " ", status.label()]);
                push_spaces(&mut out, status_w - status.label().len() - 2 + 2);
                push_styled(
                    &mut out,
                    priority_code(priority),
                    &[PRIORITY_TAGS[priority.min(4) as usize], " ", prio_label],
                );
                push_spaces(&mut out, prio_w - prio_label.len() - 3 + 2);
                push_styled(&mut out, if status == Status::Closed { DIM } else { PLAIN }, &[title]);

                if has_note(issue, note) {
                    push_spaces(&mut out, title_w.saturating_sub(width(title)) + 2);
                    match note {
                        Note::None => {}
                        Note::Tags => {
                            let styled = color_enabled();
                            if styled {
                                out.push_str("\x1b[2m");
                            }
                            for (n, tag) in issue.meta.tags.iter().enumerate() {
                                out.push_str(if n == 0 { "#" } else { " #" });
                                out.push_str(tag);
                            }
                            if styled {
                                out.push_str("\x1b[0m");
                            }
                        }
                        Note::WaitingOn(ids) => {
                            let joined = ids.join(", ");
                            push_styled(&mut out, YELLOW, &["waiting on ", &joined]);
                        }
                    }
                }
                out.push('\n');
            }
            out
        })
        .collect();
    crate::trace::mark(|| format!("formatted {} rows", issues.len()));
    // Write straight to the locked handle: no line buffering, no formatting machinery.
    use std::io::Write as _;
    let mut stdout = std::io::stdout().lock();
    for chunk in &chunks {
        if stdout.write_all(chunk.as_bytes()).is_err() {
            break;
        }
    }
}

/// How many columns `text` takes up. ASCII, the usual case, needs no decoding.
fn width(text: &str) -> usize {
    if text.is_ascii() { text.len() } else { text.chars().count() }
}

/// "3 issues" footer, or a friendly empty-state line. Terminal only.
///
/// `noun` marks where the plural goes with `{s}`, as in `"issue{s} ready"`.
pub fn print_summary(count: usize, noun: &str, empty: &str) {
    if !is_tty() {
        return;
    }
    if count == 0 {
        println!("{}", dim(empty));
    } else {
        let noun = noun.replace("{s}", if count == 1 { "" } else { "s" });
        println!("\n{}", dim(&format!("{count} {noun}")));
    }
}

// --------------------------------------------------------------- detail ----

/// The full, human-friendly view of one issue.
pub fn print_detail(issue: &Issue, all: &Issues) {
    let m = &issue.meta;
    let mut out = String::new();
    let _ = writeln!(out, "{}  {}", id_text(issue.id()), bold(issue.title()));
    out.push('\n');

    let mut field = |label: &str, value: String| {
        let _ = writeln!(out, "  {}  {}", dim(&format!("{label:<10}")), value);
    };
    field("Status", status_text(m.status));
    field("Priority", priority_text(m.priority));
    field("Type", m.kind.to_string());
    if let Some(a) = &m.assignee {
        field("Assignee", a.clone());
    }
    if let Some(p) = &m.parent {
        field("Parent", reference(p, all));
    }
    if !m.tags.is_empty() {
        field("Tags", m.tags.join(", "));
    }
    if let Some(r) = &m.external_ref {
        field("External", r.clone());
    }
    if let Some(c) = &m.created {
        field("Created", human_time(c));
    }

    let description = issue.description();
    if !description.is_empty() {
        out.push('\n');
        for line in description.lines() {
            if line.starts_with('#') {
                let _ = writeln!(out, "{}", bold(line));
            } else {
                let _ = writeln!(out, "{line}");
            }
        }
    }

    let blockers: Vec<&str> = all.open_deps(issue);
    let blocking: Vec<&Issue> = sorted(
        all.list.iter().filter(|o| o.status().is_active() && o.meta.deps.iter().any(|d| d == issue.id())).collect(),
    );
    let children: Vec<&Issue> =
        sorted(all.list.iter().filter(|o| o.meta.parent.as_deref() == Some(issue.id())).collect());

    let mut section = |title: &str, ids: Vec<String>| {
        if ids.is_empty() {
            return;
        }
        let _ = writeln!(out, "\n{}", bold(title));
        for id in ids {
            let _ = writeln!(out, "  {}", reference(&id, all));
        }
    };
    section("Blocked by", blockers.iter().map(|s| s.to_string()).collect());
    section("Blocking", blocking.iter().map(|i| i.id().to_string()).collect());
    section("Sub-issues", children.iter().map(|i| i.id().to_string()).collect());
    section("Related", all.related(issue).into_iter().map(String::from).collect());

    print!("{out}");
}

/// `lg-a1b2  ○ Open  Title`, or a note that the issue is missing.
pub fn reference(id: &str, all: &Issues) -> String {
    match all.get(id) {
        Some(i) => format!("{}  {}  {}", id_text(id), status_text(i.status()), i.title()),
        None => format!("{}  {}", id_text(id), red("(missing: no issue with this ID)")),
    }
}

fn sorted(mut issues: Vec<&Issue>) -> Vec<&Issue> {
    issues.sort_by(|a, b| a.id().cmp(b.id()));
    issues
}

/// `2026-11-06 06:40 UTC (3 hours ago)`, or the raw text if it isn't a timestamp.
pub fn human_time(raw: &str) -> String {
    let Ok(ts) = raw.parse::<Timestamp>() else {
        return raw.to_string();
    };
    let when = ts.strftime("%Y-%m-%d %H:%M UTC").to_string();
    format!("{when} {}", dim(&format!("({})", ago(ts, Timestamp::now()))))
}

/// `3 hours ago`.
pub fn ago_from_now(then: Timestamp) -> String {
    ago(then, Timestamp::now())
}

fn ago(then: Timestamp, now: Timestamp) -> String {
    let secs = now.as_second() - then.as_second();
    if secs < 0 {
        return "in the future".into();
    }
    let (n, unit) = match secs {
        0..60 => return "just now".into(),
        60..3600 => (secs / 60, "minute"),
        3600..86_400 => (secs / 3600, "hour"),
        86_400..2_592_000 => (secs / 86_400, "day"),
        2_592_000..31_536_000 => (secs / 2_592_000, "month"),
        _ => (secs / 31_536_000, "year"),
    };
    format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" })
}

// ----------------------------------------------------------------- json ----

#[derive(Serialize)]
pub struct IssueJson<'a> {
    id: &'a str,
    title: &'a str,
    status: &'a str,
    #[serde(rename = "type")]
    kind: &'a str,
    priority: u8,
    assignee: Option<&'a str>,
    parent: Option<&'a str>,
    tags: &'a [String],
    deps: &'a [String],
    /// Both ways: links stored on this issue, then issues that link to it.
    links: Links<'a>,
    external_ref: Option<&'a str>,
    created: Option<&'a str>,
    path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    body: Option<&'a str>,
}

/// An issue's links in JSON: borrowed as stored when no other issue links to
/// it, which is nearly always, so most issues allocate nothing for them.
#[derive(Serialize)]
#[serde(untagged)]
enum Links<'a> {
    Own(&'a [String]),
    Both(Vec<&'a str>),
}

/// An issue as JSON. With `all`, `links` includes issues that link to this
/// one; without it, only the links stored on the issue itself.
pub fn to_json<'a>(issue: &'a Issue, with_body: bool, all: Option<&'a Issues>) -> IssueJson<'a> {
    let m = &issue.meta;
    IssueJson {
        id: issue.id(),
        title: issue.title(),
        status: m.status.as_str(),
        kind: m.kind.as_str(),
        priority: m.priority,
        assignee: m.assignee.as_deref(),
        parent: m.parent.as_deref(),
        tags: &m.tags,
        deps: &m.deps,
        links: match all.map(|all| all.linking_to(issue)) {
            Some(back) if !back.is_empty() => {
                let mut both: Vec<&str> = m.links.iter().map(String::as_str).collect();
                both.extend(back.into_iter().filter(|id| !m.links.iter().any(|l| l == id)));
                Links::Both(both)
            }
            _ => Links::Own(&m.links),
        },
        external_ref: m.external_ref.as_deref(),
        created: m.created.as_deref(),
        path: issue.path.display().to_string(),
        body: with_body.then_some(issue.body.as_str()),
    }
}

/// Print a list as pretty JSON, exactly as [`print_json`] would, but with the
/// items encoded in parallel: 100,000 issues take about 150 ms on one core.
pub fn print_json_list<T: Serialize + Sync>(items: &[T]) {
    use rayon::prelude::*;
    use std::io::Write as _;
    if items.is_empty() {
        println!("[]");
        return;
    }
    let chunks: Result<Vec<String>, serde_json::Error> = items
        .par_chunks(1024)
        .map(|chunk| {
            let mut out = String::with_capacity(chunk.len() * 400);
            for item in chunk {
                // Inside the list, every line of an item is indented two more
                // spaces. JSON strings never contain a raw newline, so
                // splitting on newlines is safe.
                for line in serde_json::to_string_pretty(item)?.split('\n') {
                    out.push_str("  ");
                    out.push_str(line);
                    out.push('\n');
                }
                out.insert(out.len() - 1, ',');
            }
            Ok(out)
        })
        .collect();
    let mut chunks = match chunks {
        Ok(chunks) => chunks,
        Err(e) => return eprintln!("error: couldn't encode JSON: {e}"),
    };
    // The last item has no comma after it.
    if let Some(last) = chunks.last_mut() {
        last.truncate(last.len() - 2);
        last.push('\n');
    }
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(b"[\n");
    for chunk in &chunks {
        if stdout.write_all(chunk.as_bytes()).is_err() {
            return;
        }
    }
    let _ = stdout.write_all(b"]\n");
}

pub fn print_json<T: Serialize>(value: &T) {
    match serde_json::to_string_pretty(value) {
        Ok(s) => println!("{s}"),
        Err(e) => eprintln!("error: couldn't encode JSON: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_times() {
        let now: Timestamp = "2026-11-06T12:00:00Z".parse().unwrap();
        let at = |s: &str| s.parse::<Timestamp>().unwrap();
        assert_eq!(ago(at("2026-11-06T11:59:30Z"), now), "just now");
        assert_eq!(ago(at("2026-11-06T11:59:00Z"), now), "1 minute ago");
        assert_eq!(ago(at("2026-11-06T09:00:00Z"), now), "3 hours ago");
        assert_eq!(ago(at("2026-11-01T12:00:00Z"), now), "5 days ago");
    }
}
