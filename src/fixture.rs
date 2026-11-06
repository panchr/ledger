//! Realistic fake projects, for benchmarks and stress tests.
//!
//! [`generate`] writes a `.ledger/issues/` folder full of issues that look like
//! a real, long-lived project: mostly short issues, some long design docs, a
//! few enormous pasted logs, notes, tags, dependency chains, sub-issues,
//! Unicode titles, and the odd unknown frontmatter key.
//!
//! Output is deterministic: the same count and seed always produce the same
//! bytes, no matter how many threads write them.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use fastrand::Rng;
use rayon::prelude::*;

use crate::store::{ISSUES_DIR, LEDGER_DIR};

/// What to generate.
#[derive(Debug, Clone, Copy)]
pub struct Spec {
    pub count: usize,
    pub seed: u64,
}

impl Default for Spec {
    fn default() -> Spec {
        Spec { count: 100_000, seed: 42 }
    }
}

/// What was generated.
#[derive(Debug, Clone, Copy, Default)]
pub struct Stats {
    pub files: usize,
    pub bytes: u64,
    pub smallest: usize,
    pub largest: usize,
}

impl Stats {
    fn add(mut self, size: usize) -> Stats {
        self.smallest = if self.files == 0 { size } else { self.smallest.min(size) };
        self.largest = self.largest.max(size);
        self.files += 1;
        self.bytes += size as u64;
        self
    }

    fn merge(self, other: Stats) -> Stats {
        if self.files == 0 {
            return other;
        }
        if other.files == 0 {
            return self;
        }
        Stats {
            files: self.files + other.files,
            bytes: self.bytes + other.bytes,
            smallest: self.smallest.min(other.smallest),
            largest: self.largest.max(other.largest),
        }
    }
}

/// Write `spec.count` issues into `<project>/.ledger/issues/`.
pub fn generate(project: &Path, spec: Spec) -> Result<Stats> {
    let dir = project.join(LEDGER_DIR).join(ISSUES_DIR);
    fs::create_dir_all(&dir).with_context(|| format!("couldn't create {}", dir.display()))?;
    (0..spec.count)
        .into_par_iter()
        .map(|i| {
            let (id, text) = issue(i, spec);
            let path = dir.join(format!("{id}.md"));
            fs::write(&path, &text).with_context(|| format!("couldn't write {}", path.display()))?;
            Ok(text.len())
        })
        .try_fold(Stats::default, |stats, size: Result<usize>| size.map(|s| stats.add(s)))
        .try_reduce(Stats::default, |a, b| Ok(a.merge(b)))
}

/// The ID of the `i`th generated issue, like `bn-00a3`.
pub fn id(i: usize) -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut n = i;
    let mut out = [b'0'; 4];
    for slot in out.iter_mut().rev() {
        *slot = DIGITS[n % 36];
        n /= 36;
    }
    let suffix = std::str::from_utf8(&out).unwrap_or("0000");
    if n == 0 { format!("bn-{suffix}") } else { format!("bn-{n}{suffix}") }
}

/// Every 50th issue is an epic that others can hang under.
fn is_epic(i: usize) -> bool {
    i.is_multiple_of(50)
}

/// Build one issue's ID and file contents.
pub fn issue(i: usize, spec: Spec) -> (String, String) {
    // Each issue gets its own RNG so output doesn't depend on thread scheduling.
    let mut rng = Rng::with_seed(spec.seed ^ (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let id = id(i);
    let mut out = String::with_capacity(1024);

    let status = pick(&mut rng, &[("closed", 45), ("open", 35), ("in_progress", 20)]);
    let kind =
        if is_epic(i) { "epic" } else { pick(&mut rng, &[("task", 45), ("bug", 25), ("feature", 20), ("chore", 10)]) };
    let priority = pick(&mut rng, &[(0u8, 3), (1, 15), (2, 50), (3, 22), (4, 10)]);

    // Dependencies mostly point backwards (older issues), which keeps the graph
    // mostly acyclic, like a real project. A rare forward edge makes loops possible.
    let mut deps = Vec::new();
    if i > 0 && rng.u8(0..100) < 40 {
        for _ in 0..rng.usize(1..=4) {
            let back = rng.usize(1..=i.min(2_000));
            deps.push(self::id(i - back));
        }
    }
    if rng.u16(0..10_000) < 5 && i + 1 < spec.count {
        deps.push(self::id(rng.usize(i + 1..spec.count)));
    }
    deps.sort();
    deps.dedup();

    let mut links = Vec::new();
    if i > 0 && rng.u8(0..100) < 10 {
        links.push(self::id(rng.usize(0..i)));
    }

    let _ = writeln!(out, "---\nid: {id}\nstatus: {status}");
    let _ = writeln!(out, "deps: [{}]", deps.join(", "));
    let _ = writeln!(out, "links: [{}]", links.join(", "));
    let minutes = i as i64 * 7 + rng.i64(0..7);
    let created = jiff::Timestamp::from_second(1_704_067_200 + minutes * 60).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
    let _ = writeln!(out, "created: {}", created.strftime("%Y-%m-%dT%H:%M:%SZ"));
    let _ = writeln!(out, "type: {kind}\npriority: {priority}");
    if rng.u8(0..100) < 90 {
        let _ = writeln!(out, "assignee: {}", PEOPLE[rng.usize(0..PEOPLE.len())]);
    }
    if rng.u8(0..100) < 5 {
        let _ = writeln!(out, "external-ref: gh-{}", rng.u32(1..20_000));
    }
    if !is_epic(i) && i >= 50 && rng.u8(0..100) < 15 {
        let epic = (rng.usize(0..i) / 50) * 50;
        let _ = writeln!(out, "parent: {}", self::id(epic));
    }
    let tag_count = pick(&mut rng, &[(0usize, 35), (1, 30), (2, 20), (3, 10), (4, 5)]);
    if tag_count > 0 {
        let mut tags: Vec<&str> = (0..tag_count).map(|_| TAGS[rng.usize(0..TAGS.len())]).collect();
        tags.sort();
        tags.dedup();
        let _ = writeln!(out, "tags: [{}]", tags.join(", "));
    }
    if rng.u8(0..100) < 3 {
        let _ = writeln!(out, "estimate: {}", rng.u8(1..=8));
    }
    out.push_str("---\n");

    let _ = writeln!(out, "# {}", title(&mut rng));
    body(&mut rng, &mut out);
    if rng.u8(0..100) < 20 {
        notes(&mut rng, &mut out, created);
    }
    (id, out)
}

/// How big a body is: most are short, a few are enormous.
fn body(rng: &mut Rng, out: &mut String) {
    match pick(rng, &[("empty", 15), ("short", 40), ("typical", 30), ("long", 12), ("huge", 1)]) {
        "empty" => {}
        "short" => {
            out.push('\n');
            out.push_str(&sentence(rng));
            out.push('\n');
        }
        "typical" => {
            for _ in 0..rng.usize(1..=4) {
                out.push('\n');
                out.push_str(&paragraph(rng));
                out.push('\n');
            }
        }
        "long" => {
            for _ in 0..rng.usize(2..=6) {
                out.push('\n');
                out.push_str(&paragraph(rng));
                out.push('\n');
            }
            out.push_str("\n## Design\n\n");
            for _ in 0..rng.usize(3..=12) {
                let _ = writeln!(out, "- {}", sentence(rng));
            }
            out.push_str("\n```rust\n");
            for n in 0..rng.usize(5..=40) {
                let _ = writeln!(out, "let value_{n} = compute({n}, \"{}\");", word(rng));
            }
            out.push_str("```\n\n## Acceptance Criteria\n\n");
            for _ in 0..rng.usize(2..=8) {
                let _ = writeln!(out, "- [ ] {}", sentence(rng));
            }
        }
        _ => {
            // A pasted log: thousands of lines.
            out.push('\n');
            out.push_str(&paragraph(rng));
            out.push_str("\n\n```text\n");
            for n in 0..rng.usize(100..=1_000) {
                let level = ["INFO", "WARN", "DEBUG", "ERROR"][rng.usize(0..4)];
                let _ = writeln!(
                    out,
                    "2026-01-01T00:{:02}:{:02}Z {level} worker-{} {}",
                    n / 60 % 60,
                    n % 60,
                    rng.u8(0..16),
                    sentence(rng)
                );
            }
            out.push_str("```\n");
        }
    }
}

fn notes(rng: &mut Rng, out: &mut String, created: jiff::Timestamp) {
    out.push_str("\n## Notes\n");
    let mut when = created;
    for _ in 0..rng.usize(1..=8) {
        when = when.checked_add(jiff::SignedDuration::from_mins(rng.i64(5..10_000))).unwrap_or(when);
        let _ = write!(out, "\n**{}**\n\n{}\n", when.strftime("%Y-%m-%dT%H:%M:%SZ"), sentence(rng));
    }
}

fn title(rng: &mut Rng) -> String {
    let mut t = String::new();
    t.push_str(VERBS[rng.usize(0..VERBS.len())]);
    for _ in 0..rng.usize(2..=8) {
        t.push(' ');
        t.push_str(word(rng));
    }
    // Some titles carry non-ASCII text, which matters for column alignment.
    match rng.u8(0..100) {
        0..=2 => t.push_str(" in the café menu"),
        3..=4 => t.push_str(" (日本語 locale)"),
        5 => t.push_str(" 🚀"),
        _ => {}
    }
    t
}

fn paragraph(rng: &mut Rng) -> String {
    (0..rng.usize(2..=7)).map(|_| sentence(rng)).collect::<Vec<_>>().join(" ")
}

fn sentence(rng: &mut Rng) -> String {
    let mut s = String::new();
    for n in 0..rng.usize(6..=18) {
        if n > 0 {
            s.push(' ');
        }
        s.push_str(word(rng));
    }
    if let Some(first) = s.get(..1) {
        let upper = first.to_ascii_uppercase();
        s.replace_range(..1, &upper);
    }
    s.push('.');
    s
}

fn word(rng: &mut Rng) -> &'static str {
    WORDS[rng.usize(0..WORDS.len())]
}

/// Pick from `(value, weight)` pairs.
fn pick<T: Copy>(rng: &mut Rng, choices: &[(T, u32)]) -> T {
    let total: u32 = choices.iter().map(|c| c.1).sum();
    let mut roll = rng.u32(0..total);
    for &(value, weight) in choices {
        if roll < weight {
            return value;
        }
        roll -= weight;
    }
    choices[choices.len() - 1].0
}

const PEOPLE: &[&str] = &[
    "Rushy", "Ada", "Grace", "Linus", "Margaret", "Ken", "Barbara", "Dennis", "Frances", "Guido", "Yukihiro", "Sofía",
];

const TAGS: &[&str] = &[
    "ui",
    "backend",
    "api",
    "auth",
    "billing",
    "cli",
    "docs",
    "infra",
    "perf",
    "security",
    "mobile",
    "search",
    "onboarding",
    "sync",
    "export",
    "a11y",
    "i18n",
    "flaky",
    "regression",
    "customer",
];

const VERBS: &[&str] =
    &["Fix", "Add", "Remove", "Refactor", "Investigate", "Document", "Speed up", "Migrate", "Support", "Clean up"];

const WORDS: &[&str] = &[
    "the",
    "login",
    "page",
    "cache",
    "token",
    "user",
    "request",
    "timeout",
    "retry",
    "queue",
    "worker",
    "index",
    "search",
    "results",
    "export",
    "button",
    "modal",
    "settings",
    "sync",
    "conflict",
    "merge",
    "branch",
    "config",
    "parser",
    "error",
    "message",
    "flaky",
    "test",
    "build",
    "release",
    "notes",
    "dashboard",
    "chart",
    "filter",
    "sort",
    "column",
    "row",
    "table",
    "schema",
    "migration",
    "database",
    "connection",
    "pool",
    "memory",
    "leak",
    "crash",
    "on",
    "when",
    "after",
    "before",
    "with",
    "without",
    "for",
    "large",
    "small",
    "empty",
    "missing",
    "duplicate",
    "slow",
    "fast",
    "mobile",
    "desktop",
    "keyboard",
    "shortcut",
    "dark",
    "mode",
    "theme",
    "icon",
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::issue::Issue;

    #[test]
    fn ids_are_unique_and_sortable() {
        assert_eq!(id(0), "bn-0000");
        assert_eq!(id(35), "bn-000z");
        assert_eq!(id(36), "bn-0010");
        assert!(id(99_999) < id(100_000) || id(100_000).len() == 7);
    }

    #[test]
    fn output_is_deterministic_and_parses() {
        let spec = Spec { count: 2_000, seed: 7 };
        for i in 0..spec.count {
            let (id, text) = issue(i, spec);
            assert_eq!(issue(i, spec).1, text, "issue {i} isn't deterministic");
            let parsed = Issue::parse(&text, format!("{id}.md").into(), None).unwrap();
            assert_eq!(parsed.id(), id);
            assert_eq!(parsed.to_file_string(), text, "issue {i} doesn't round-trip");
        }
    }
}
