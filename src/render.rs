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

/// Pad `text` to `width` visible characters, then color it.
fn padded(text: &str, width: usize, style: fn(&str) -> String) -> String {
    let pad = width.saturating_sub(text.chars().count());
    format!("{}{}", style(text), " ".repeat(pad))
}

fn status_style(status: Status) -> fn(&str) -> String {
    match status {
        Status::Open => |t| t.to_string(),
        Status::InProgress => yellow,
        Status::Closed => green,
    }
}

fn priority_style(priority: u8) -> fn(&str) -> String {
    match priority {
        0 => |t| bold(&red(t)),
        1 => red,
        2 => |t| t.to_string(),
        _ => dim,
    }
}

pub fn status_text(status: Status) -> String {
    status_style(status)(&format!("{} {}", status.symbol(), status.label()))
}

pub fn priority_text(priority: u8) -> String {
    priority_style(priority)(&format!("P{priority} {}", priority_label(priority)))
}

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
pub fn print_rows(issues: &[&Issue], note: impl Fn(&Issue) -> Note) {
    /// Long titles aren't padded past this, so one outlier doesn't push every note far right.
    const MAX_TITLE_PAD: usize = 50;

    let notes: Vec<String> = issues
        .iter()
        .map(|issue| match note(issue) {
            Note::None => String::new(),
            Note::Tags => issue.meta.tags.iter().map(|t| format!("#{t}")).collect::<Vec<_>>().join(" "),
            Note::WaitingOn(ids) => format!("waiting on {}", ids.join(", ")),
        })
        .collect();
    let width = |f: &dyn Fn(&Issue) -> usize| issues.iter().map(|i| f(i)).max().unwrap_or(0);
    let id_w = width(&|i| i.id().chars().count());
    let status_w = width(&|i| i.status().label().chars().count() + 2);
    let prio_w = width(&|i| priority_label(i.meta.priority).len() + 3);
    let title_w = issues
        .iter()
        .zip(&notes)
        .filter(|(_, n)| !n.is_empty())
        .map(|(i, _)| i.title().chars().count().min(MAX_TITLE_PAD))
        .max()
        .unwrap_or(0);

    let mut out = String::new();
    for (issue, note) in issues.iter().zip(&notes) {
        let status = issue.status();
        let status_label = format!("{} {}", status.symbol(), status.label());
        let prio_label = format!("P{} {}", issue.meta.priority, priority_label(issue.meta.priority));
        let title_style: fn(&str) -> String = if status == Status::Closed { dim } else { |t| t.to_string() };
        let _ = write!(
            out,
            "{}  {}  {}  ",
            padded(issue.id(), id_w, cyan),
            padded(&status_label, status_w, status_style(status)),
            padded(&prio_label, prio_w, priority_style(issue.meta.priority)),
        );
        if note.is_empty() {
            out.push_str(&title_style(issue.title()));
        } else {
            let note_style = if note.starts_with("waiting") { yellow } else { dim };
            let _ = write!(out, "{}  {}", padded(issue.title(), title_w, title_style), note_style(note));
        }
        out.push('\n');
    }
    print!("{out}");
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
    section("Related", m.links.clone());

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
    links: &'a [String],
    external_ref: Option<&'a str>,
    created: Option<&'a str>,
    path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    body: Option<&'a str>,
}

pub fn to_json(issue: &Issue, with_body: bool) -> IssueJson<'_> {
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
        links: &m.links,
        external_ref: m.external_ref.as_deref(),
        created: m.created.as_deref(),
        path: issue.path.display().to_string(),
        body: with_body.then_some(issue.body.as_str()),
    }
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
