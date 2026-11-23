//! The issue file format: Markdown with a small YAML frontmatter block.
//!
//! ```text
//! ---
//! id: lg-a1b2
//! status: open
//! deps: []
//! links: []
//! created: 2026-11-06T06:40:00Z
//! type: task
//! priority: 2
//! ---
//! # Title of the issue
//!
//! Free-form Markdown body.
//! ```
//!
//! The frontmatter is written by hand (not by a YAML serializer) so that the
//! files stay short, stable, and pleasant to read in a diff. Unknown keys are
//! preserved untouched, so files written by newer versions of ledger, or edited
//! by hand, survive a round trip.

use std::fmt;
use std::path::PathBuf;
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// Where an issue is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    #[serde(alias = "in-progress")]
    #[value(name = "in_progress", alias = "in-progress", alias = "started")]
    InProgress,
    Open,
    #[serde(alias = "done")]
    #[value(alias = "done")]
    Closed,
}

impl Status {
    /// The value written to disk.
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Open => "open",
            Status::InProgress => "in_progress",
            Status::Closed => "closed",
        }
    }

    /// The label shown to people.
    pub fn label(self) -> &'static str {
        match self {
            Status::Open => "Open",
            Status::InProgress => "In progress",
            Status::Closed => "Closed",
        }
    }

    pub fn symbol(self) -> &'static str {
        match self {
            Status::Open => "○",
            Status::InProgress => "◐",
            Status::Closed => "✓",
        }
    }

    pub fn is_active(self) -> bool {
        self != Status::Closed
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// What kind of work an issue represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Bug,
    Feature,
    #[default]
    Task,
    Epic,
    Chore,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Bug => "bug",
            Kind::Feature => "feature",
            Kind::Task => "task",
            Kind::Epic => "epic",
            Kind::Chore => "chore",
        }
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

pub const DEFAULT_PRIORITY: u8 = 2;
pub const MAX_PRIORITY: u8 = 4;

/// A human name for a priority level. Lower numbers are more urgent.
pub fn priority_label(priority: u8) -> &'static str {
    match priority {
        0 => "Urgent",
        1 => "High",
        2 => "Medium",
        3 => "Low",
        _ => "Lowest",
    }
}

fn default_priority() -> u8 {
    DEFAULT_PRIORITY
}

/// Everything stored in an issue's frontmatter.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Meta {
    pub id: String,
    pub status: Status,
    #[serde(default)]
    pub deps: Vec<String>,
    #[serde(default)]
    pub links: Vec<String>,
    #[serde(default)]
    pub created: Option<String>,
    #[serde(rename = "type", default)]
    pub kind: Kind,
    #[serde(default = "default_priority")]
    pub priority: u8,
    #[serde(default)]
    pub assignee: Option<String>,
    #[serde(rename = "external-ref", default)]
    pub external_ref: Option<String>,
    #[serde(default)]
    pub parent: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Keys ledger doesn't know about. Kept so nothing is lost on rewrite.
    #[serde(flatten)]
    pub extra: serde_yaml_ng::Mapping,
}

/// One issue, as loaded from disk.
#[derive(Debug, Clone)]
pub struct Issue {
    pub meta: Meta,
    /// The first `# Heading` in the body, or "Untitled".
    pub title: String,
    /// Everything after the closing `---`, byte for byte. Empty when the issue
    /// came from the index, which only keeps what list-style commands need
    /// (see `summary`).
    pub body: String,
    /// True when only the metadata and title were loaded (from the index).
    /// Such an issue has no body and must never be saved.
    pub summary: bool,
    pub path: PathBuf,
    pub modified: Option<SystemTime>,
    /// When the issues live in a remote store: which version of the issue
    /// this is. A save only lands if the store still holds this version, so
    /// the version always travels with the text it belongs to.
    pub version: Option<String>,
}

impl Issue {
    pub fn id(&self) -> &str {
        &self.meta.id
    }

    pub fn status(&self) -> Status {
        self.meta.status
    }

    /// A fully loaded issue.
    pub fn new(meta: Meta, body: String, path: PathBuf, modified: Option<SystemTime>) -> Issue {
        Issue { title: title_of(&body).to_string(), meta, body, summary: false, path, modified, version: None }
    }

    /// The first `# Heading` in the body, or "Untitled".
    pub fn title(&self) -> &str {
        &self.title
    }

    /// The body with the title heading (and the blank line after it) removed.
    pub fn description(&self) -> &str {
        let mut rest = self.body.as_str();
        // Skip leading blank lines, then the title line.
        loop {
            let (line, tail) = split_line(rest);
            if line.trim().is_empty() && !tail.is_empty() {
                rest = tail;
                continue;
            }
            if line.starts_with("# ") {
                rest = tail;
            }
            break;
        }
        rest.trim_matches('\n')
    }

    /// Parse an issue file's contents.
    pub fn parse(text: &str, path: PathBuf, modified: Option<SystemTime>) -> Result<Issue> {
        let (front, body) = split_frontmatter(text)
            .with_context(|| format!("{} has no frontmatter block (it should start with ---)", path.display()))?;
        let meta = crate::frontmatter::parse(front)
            .with_context(|| format!("{} has frontmatter ledger can't read", path.display()))?;
        Ok(Issue::new(meta, body.to_string(), path, modified))
    }

    /// Drop the body, keeping what list-style commands need. The result is a
    /// summary, which must never be saved.
    pub fn into_summary(mut self) -> Issue {
        self.body = String::new();
        self.meta.extra = Default::default();
        self.summary = true;
        self
    }

    /// Render the issue back into its on-disk form.
    pub fn to_file_string(&self) -> String {
        assert!(!self.summary, "bug: tried to write {} from the index, which has no body", self.id());
        let m = &self.meta;
        let mut out = String::with_capacity(self.body.len() + 256);
        out.push_str("---\n");
        push_field(&mut out, "id", &m.id);
        push_field(&mut out, "status", m.status.as_str());
        push_list(&mut out, "deps", &m.deps);
        push_list(&mut out, "links", &m.links);
        if let Some(created) = &m.created {
            push_field(&mut out, "created", created);
        }
        push_field(&mut out, "type", m.kind.as_str());
        push_field(&mut out, "priority", &m.priority.to_string());
        if let Some(v) = &m.assignee {
            push_field(&mut out, "assignee", v);
        }
        if let Some(v) = &m.external_ref {
            push_field(&mut out, "external-ref", v);
        }
        if let Some(v) = &m.parent {
            push_field(&mut out, "parent", v);
        }
        if !m.tags.is_empty() {
            push_list(&mut out, "tags", &m.tags);
        }
        if !m.extra.is_empty() {
            // Unknown keys go through the real serializer so their structure is kept.
            if let Ok(yaml) = serde_yaml_ng::to_string(&m.extra) {
                out.push_str(&yaml);
            }
        }
        out.push_str("---\n");
        out.push_str(&self.body);
        out
    }

    /// Append a timestamped note under a `## Notes` section.
    pub fn add_note(&mut self, timestamp: &str, note: &str) {
        if !self.body.lines().any(|l| l.trim_end() == "## Notes") {
            if !self.body.ends_with('\n') {
                self.body.push('\n');
            }
            self.body.push_str("\n## Notes\n");
        } else if !self.body.ends_with('\n') {
            self.body.push('\n');
        }
        self.body.push_str(&format!("\n**{timestamp}**\n\n{}\n", note.trim_end()));
    }
}

/// Carry an edit over to the latest version of an issue.
///
/// `edited` is `base` as someone edited it; `current` is the issue as it is
/// now, which may have changed since `base`. Every field the edit changed is
/// set on `current`, lists keep both sides' additions and removals, and the
/// body is taken from the edit as long as `current`'s body is still `base`'s.
/// If both changed the body, that's a conflict ledger can't settle, so it's
/// an error. Returns whether `current` changed.
pub fn merge_edit(base: &Issue, edited: &Issue, current: &mut Issue) -> Result<bool> {
    let (b, e) = (&base.meta, &edited.meta);
    let before = current.clone();
    let c = &mut current.meta;
    if e.status != b.status {
        c.status = e.status;
    }
    if e.kind != b.kind {
        c.kind = e.kind;
    }
    if e.priority != b.priority {
        c.priority = e.priority;
    }
    for (bf, ef, cf) in [
        (&b.created, &e.created, &mut c.created),
        (&b.assignee, &e.assignee, &mut c.assignee),
        (&b.external_ref, &e.external_ref, &mut c.external_ref),
        (&b.parent, &e.parent, &mut c.parent),
    ] {
        if ef != bf {
            cf.clone_from(ef);
        }
    }
    for (bl, el, cl) in
        [(&b.deps, &e.deps, &mut c.deps), (&b.links, &e.links, &mut c.links), (&b.tags, &e.tags, &mut c.tags)]
    {
        cl.retain(|item| el.contains(item) || !bl.contains(item));
        for item in el {
            if !bl.contains(item) && !cl.contains(item) {
                cl.push(item.clone());
            }
        }
    }
    for key in b.extra.keys().chain(e.extra.keys()) {
        if e.extra.get(key) != b.extra.get(key) {
            match e.extra.get(key) {
                Some(value) => c.extra.insert(key.clone(), value.clone()),
                None => c.extra.remove(key),
            };
        }
    }
    if edited.body != base.body && current.body != edited.body {
        if current.body != base.body {
            bail!(
                "{} changed while you were editing it, and both versions changed the text, so ledger can't combine them",
                current.id()
            );
        }
        current.body.clone_from(&edited.body);
        current.title = title_of(&current.body).to_string();
    }
    Ok(current.meta != before.meta || current.body != before.body)
}

/// Build the body for a brand new issue.
pub fn new_body(title: &str, description: Option<&str>, design: Option<&str>, acceptance: Option<&str>) -> String {
    let mut body = format!("# {title}\n");
    if let Some(d) = description.filter(|s| !s.trim().is_empty()) {
        body.push_str(&format!("\n{}\n", d.trim_end()));
    }
    if let Some(d) = design.filter(|s| !s.trim().is_empty()) {
        body.push_str(&format!("\n## Design\n\n{}\n", d.trim_end()));
    }
    if let Some(a) = acceptance.filter(|s| !s.trim().is_empty()) {
        body.push_str(&format!("\n## Acceptance Criteria\n\n{}\n", a.trim_end()));
    }
    body
}

/// The first `# Heading` in a body, or "Untitled".
pub fn title_of(body: &str) -> &str {
    body.lines().find_map(|line| line.strip_prefix("# ")).map(str::trim).filter(|t| !t.is_empty()).unwrap_or("Untitled")
}

fn split_line(s: &str) -> (&str, &str) {
    match s.find('\n') {
        Some(i) => (&s[..i], &s[i + 1..]),
        None => (s, ""),
    }
}

/// Split `---\n<yaml>---\n<body>` into its two halves.
fn split_frontmatter(text: &str) -> Option<(&str, &str)> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let rest = text.strip_prefix("---\n").or_else(|| text.strip_prefix("---\r\n"))?;
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end() == "---" {
            return Some((&rest[..offset], &rest[offset + line.len()..]));
        }
        offset += line.len();
    }
    None
}

fn push_field(out: &mut String, key: &str, value: &str) {
    out.push_str(key);
    out.push_str(": ");
    out.push_str(&yaml_scalar(value));
    out.push('\n');
}

fn push_list(out: &mut String, key: &str, items: &[String]) {
    out.push_str(key);
    out.push_str(": [");
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(&yaml_scalar(item));
    }
    out.push_str("]\n");
}

/// Write a string as a YAML scalar: plain when that's unambiguous, quoted otherwise.
fn yaml_scalar(value: &str) -> String {
    let plain_safe = !value.is_empty()
        && value.chars().all(|c| c.is_alphanumeric() || " _-./:@+".contains(c))
        && !value.starts_with([' ', '-', ':', '@'])
        && !value.ends_with([' ', ':'])
        && !value.contains(": ")
        && !matches!(
            value.to_ascii_lowercase().as_str(),
            "true" | "false" | "yes" | "no" | "on" | "off" | "null" | "~"
        );
    let looks_numeric = value.parse::<f64>().is_ok();
    if plain_safe && (!looks_numeric || value.chars().all(|c| c.is_ascii_digit())) {
        value.to_string()
    } else {
        // A JSON string is a valid double-quoted YAML scalar.
        serde_json::to_string(value).unwrap_or_else(|_| format!("\"{value}\""))
    }
}

/// Validate a priority from the command line.
pub fn parse_priority(s: &str) -> Result<u8> {
    let trimmed = s.trim().trim_start_matches(['P', 'p']);
    match trimmed.parse::<u8>() {
        Ok(p) if p <= MAX_PRIORITY => Ok(p),
        _ => bail!("priority must be a number from 0 (most urgent) to {MAX_PRIORITY}, got '{s}'"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "---\nid: lg-a1b2\nstatus: in_progress\ndeps: [lg-c3d4]\nlinks: []\ncreated: 2026-11-06T06:40:00Z\ntype: bug\npriority: 1\nassignee: Rushy\ntags: [ui, backend]\ncustom: keep me\n---\n# Fix the thing\n\nIt is broken.\n";

    fn sample() -> Issue {
        Issue::parse(SAMPLE, PathBuf::from("lg-a1b2.md"), None).unwrap()
    }

    #[test]
    fn parses_frontmatter_and_title() {
        let issue = sample();
        assert_eq!(issue.id(), "lg-a1b2");
        assert_eq!(issue.status(), Status::InProgress);
        assert_eq!(issue.meta.deps, vec!["lg-c3d4"]);
        assert_eq!(issue.meta.kind, Kind::Bug);
        assert_eq!(issue.meta.priority, 1);
        assert_eq!(issue.meta.tags, vec!["ui", "backend"]);
        assert_eq!(issue.title(), "Fix the thing");
        assert_eq!(issue.description(), "It is broken.");
    }

    #[test]
    fn round_trips_byte_for_byte() {
        assert_eq!(sample().to_file_string(), SAMPLE);
    }

    #[test]
    fn quotes_ambiguous_scalars() {
        assert_eq!(yaml_scalar("Rushy"), "Rushy");
        assert_eq!(yaml_scalar("yes"), "\"yes\"");
        assert_eq!(yaml_scalar("1.5"), "\"1.5\"");
        assert_eq!(yaml_scalar("a: b"), "\"a: b\"");
        assert_eq!(yaml_scalar("#hash"), "\"#hash\"");
    }

    #[test]
    fn accepts_tk_done_status() {
        let text = SAMPLE.replace("in_progress", "done");
        let issue = Issue::parse(&text, PathBuf::from("x.md"), None).unwrap();
        assert_eq!(issue.status(), Status::Closed);
    }

    #[test]
    fn adds_notes_section_once() {
        let mut issue = sample();
        issue.add_note("2026-11-06T07:00:00Z", "first");
        issue.add_note("2026-11-06T08:00:00Z", "second");
        assert_eq!(issue.body.matches("## Notes").count(), 1);
        assert!(issue.body.ends_with("**2026-11-06T08:00:00Z**\n\nsecond\n"));
    }

    #[test]
    fn edits_merge_onto_newer_versions() {
        let base = sample();
        let mut edited = base.clone();
        edited.meta.priority = 0;
        edited.meta.tags = vec!["ui".into(), "urgent".into()]; // dropped backend, added urgent
        edited.body = edited.body.replace("It is broken.", "It is very broken.");

        // Someone else closed it and tagged it meanwhile, without touching the text.
        let mut current = base.clone();
        current.meta.status = Status::Closed;
        current.meta.tags.push("triaged".into());
        assert!(merge_edit(&base, &edited, &mut current).unwrap());
        assert_eq!(current.meta.status, Status::Closed);
        assert_eq!(current.meta.priority, 0);
        assert_eq!(current.meta.tags, vec!["ui", "triaged", "urgent"]);
        assert!(current.body.contains("very broken"));

        // Both changed the text: refuse rather than lose one.
        let mut clash = base.clone();
        clash.body.push_str("\nMore detail.\n");
        let err = merge_edit(&base, &edited, &mut clash).unwrap_err();
        assert!(err.to_string().contains("both versions changed the text"));

        // Nothing left to do.
        let mut same = edited.clone();
        assert!(!merge_edit(&base, &edited, &mut same).unwrap());
    }

    #[test]
    fn priority_parsing() {
        assert_eq!(parse_priority("P1").unwrap(), 1);
        assert_eq!(parse_priority("0").unwrap(), 0);
        assert!(parse_priority("9").is_err());
    }
}
