//! Reading issue frontmatter quickly.
//!
//! Almost every issue file uses the small, flat subset of YAML that ledger
//! itself writes: `key: value` lines and one-line lists like `tags: [a, b]`.
//! [`parse`] reads that subset directly, which is over 10x faster than a full
//! YAML parser and matters when a command loads 100,000 issues.
//!
//! Anything outside the subset (quotes ledger didn't write, block lists,
//! comments, multi-line values, odd types) falls back to the full YAML parser,
//! so the result is always the same as if the full parser had read the file.

use anyhow::Result;

use crate::issue::{Kind, Meta, Status};

/// Parse frontmatter YAML (without the `---` lines) into [`Meta`].
pub fn parse(front: &str) -> Result<Meta> {
    match fast(front) {
        Some(meta) => Ok(meta),
        None => Ok(serde_yaml_ng::from_str(front)?),
    }
}

/// The fast path. `None` means "not sure, ask the real YAML parser".
fn fast(front: &str) -> Option<Meta> {
    let mut id = None;
    let mut status = None;
    let mut meta = Meta {
        id: String::new(),
        status: Status::Open,
        deps: Vec::new(),
        links: Vec::new(),
        created: None,
        kind: Kind::default(),
        priority: crate::issue::DEFAULT_PRIORITY,
        assignee: None,
        external_ref: None,
        parent: None,
        tags: Vec::new(),
        extra: serde_yaml_ng::Mapping::new(),
    };
    // Duplicate keys are an error in YAML; let the real parser report them.
    let mut seen: u16 = 0;
    let mut mark = |bit: u16| {
        let fresh = seen & bit == 0;
        seen |= bit;
        fresh
    };

    for line in front.lines() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.trim().is_empty() {
            continue;
        }
        let (key, value) = line.split_once(':')?;
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
            return None;
        }
        // A value must be separated from its key by a space (or be empty).
        let value = match value.strip_prefix(' ') {
            Some(v) => v.trim(),
            None if value.is_empty() => "",
            None => return None,
        };
        match key {
            "id" if mark(1 << 0) => id = Some(string(value)?),
            "status" if mark(1 << 1) => {
                status = Some(match value {
                    "open" => Status::Open,
                    "in_progress" | "in-progress" => Status::InProgress,
                    "closed" | "done" => Status::Closed,
                    _ => return None,
                })
            }
            "deps" if mark(1 << 2) => meta.deps = list(value)?,
            "links" if mark(1 << 3) => meta.links = list(value)?,
            "created" if mark(1 << 4) => meta.created = optional(value)?,
            "type" if mark(1 << 5) => {
                meta.kind = match value {
                    "bug" => Kind::Bug,
                    "feature" => Kind::Feature,
                    "task" => Kind::Task,
                    "epic" => Kind::Epic,
                    "chore" => Kind::Chore,
                    _ => return None,
                }
            }
            "priority" if mark(1 << 6) => {
                // YAML reads `07` as a string, so leading zeros go to the full parser.
                if !value.bytes().all(|b| b.is_ascii_digit()) || (value.len() > 1 && value.starts_with('0')) {
                    return None;
                }
                meta.priority = value.parse().ok()?;
            }
            "assignee" if mark(1 << 7) => meta.assignee = optional(value)?,
            "external-ref" if mark(1 << 8) => meta.external_ref = optional(value)?,
            "parent" if mark(1 << 9) => meta.parent = optional(value)?,
            "tags" if mark(1 << 10) => meta.tags = list(value)?,
            "id" | "status" | "deps" | "links" | "created" | "type" | "priority" | "assignee" | "external-ref"
            | "parent" | "tags" => return None,
            _ => {
                // Unknown keys keep their YAML type (3 stays a number), so let
                // the real parser read just this one value.
                if value.is_empty() || needs_full_parser(value) {
                    return None;
                }
                let parsed: serde_yaml_ng::Value = serde_yaml_ng::from_str(value).ok()?;
                let key = serde_yaml_ng::Value::String(key.to_string());
                if meta.extra.insert(key, parsed).is_some() {
                    return None;
                }
            }
        }
    }

    meta.id = id?;
    meta.status = status?;
    Some(meta)
}

/// Characters that mean the value isn't a simple plain scalar.
fn needs_full_parser(value: &str) -> bool {
    let first = value.as_bytes()[0];
    matches!(first, b'\'' | b'{' | b'[' | b']' | b'}' | b'|' | b'>' | b'&' | b'*' | b'!' | b'%' | b'@' | b'`' | b'#')
        || (first == b'-' && value.len() > 1 && value.as_bytes()[1] == b' ')
        || value.contains(" #")
        || value.contains(": ")
}

/// A string field. Plain words, or a double-quoted string ledger wrote.
fn string(value: &str) -> Option<String> {
    if value.is_empty() {
        return None;
    }
    if value.starts_with('"') {
        // ledger writes JSON-style double quotes; anything fancier goes to the full parser.
        if value.contains('\\') {
            return None;
        }
        return serde_json::from_str(value).ok();
    }
    if needs_full_parser(value) || !plain_is_string(value) {
        return None;
    }
    Some(value.to_string())
}

/// An optional string field: `null`, `~`, or nothing mean "not set".
fn optional(value: &str) -> Option<Option<String>> {
    match value {
        "" | "~" | "null" | "Null" | "NULL" => Some(None),
        _ => string(value).map(Some),
    }
}

/// A one-line list like `[a, b, c]`.
fn list(value: &str) -> Option<Vec<String>> {
    let inner = value.strip_prefix('[')?.strip_suffix(']')?.trim();
    if inner.is_empty() {
        return Some(Vec::new());
    }
    inner
        .split(',')
        .map(|item| {
            let item = item.trim();
            if item.is_empty() || item.contains(['[', ']', '{', '}', '"', '\'']) {
                return None;
            }
            string(item)
        })
        .collect()
}

/// Would YAML read this plain scalar as a string (rather than a number, bool, or null)?
/// When unsure, say no: the full parser then decides.
fn plain_is_string(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    if matches!(lower.as_str(), "true" | "false" | "yes" | "no" | "on" | "off" | "y" | "n" | "null" | "~") {
        return false;
    }
    let first = value.as_bytes()[0];
    if !(first.is_ascii_digit() || matches!(first, b'+' | b'-' | b'.')) {
        return true;
    }
    // Starts like a number. Timestamps such as 2026-11-06T06:40:00Z are still strings.
    let unsigned = value.trim_start_matches(['+', '-']);
    !(value.parse::<f64>().is_ok()
        || unsigned.starts_with("0x")
        || unsigned.starts_with("0o")
        || unsigned.starts_with('.')
        || value.contains('_'))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fast path must agree with the full YAML parser on everything it accepts.
    fn agrees(front: &str) {
        let slow: Result<Meta, _> = serde_yaml_ng::from_str(front);
        let fast = fast(front);
        match (&slow, &fast) {
            (Ok(s), Some(f)) => assert_eq!(s, f, "fast and full parsers disagree on:\n{front}"),
            (Err(_), Some(f)) => panic!("full parser rejects but fast path accepted {f:?}:\n{front}"),
            (_, None) => {} // Fell back: always fine.
        }
    }

    #[test]
    fn takes_the_fast_path_for_files_ledger_writes() {
        let front = "id: lg-a1b2\nstatus: in_progress\ndeps: [lg-c3d4, lg-e5f6]\nlinks: []\ncreated: 2026-11-06T06:40:00Z\ntype: bug\npriority: 1\nassignee: Sofía\nexternal-ref: gh-12\nparent: lg-0000\ntags: [ui, backend]\nestimate: 3\n";
        assert!(fast(front).is_some());
        agrees(front);
    }

    #[test]
    fn matches_the_full_parser_on_edge_cases() {
        let base = "id: x\nstatus: open\n";
        for extra in [
            "assignee: \"yes\"\n",
            "assignee: yes\n",
            "assignee: 123\n",
            "assignee: 1.5\n",
            "assignee: -3\n",
            "assignee: 'single'\n",
            "assignee: \"esc\\\"aped\"\n",
            "assignee: a # comment\n",
            "assignee: null\n",
            "assignee: ~\n",
            "assignee:\n",
            "assignee: 2026-01-01\n",
            "assignee: .inf\n",
            "assignee: 0x1f\n",
            "assignee: e5\n",
            "assignee: x: y\n",
            "tags: [a, \"b c\"]\n",
            "tags: []\n",
            "tags:\n- a\n- b\n",
            "tags: [1, 2]\n",
            "tags: [true]\n",
            "tags: a\n",
            "priority: 07\n",
            "priority: 300\n",
            "priority: high\n",
            "type: story\n",
            "status: open\n",
            "estimate: 3\n",
            "estimate: [1, 2]\n",
            "estimate: {a: 1}\n",
            "estimate: three\n",
            "estimate: yes\n",
            "nested:\n  key: value\n",
            "  indented: 1\n",
            "# a comment\n",
            "key:value\n",
            "créé: 1\n",
        ] {
            agrees(&format!("{base}{extra}"));
        }
        agrees("status: open\n"); // missing id
        agrees("id: x\n"); // missing status
    }

    #[test]
    fn matches_the_full_parser_on_generated_projects() {
        let spec = crate::fixture::Spec { count: 5_000, seed: 3 };
        let mut fast_hits = 0;
        for i in 0..spec.count {
            let (_, text) = crate::fixture::issue(i, spec);
            let front = &text[4..text[4..].find("\n---\n").map(|n| n + 5).unwrap()];
            agrees(front);
            fast_hits += fast(front).is_some() as usize;
        }
        // Everything ledger itself writes should take the fast path.
        assert_eq!(fast_hits, spec.count);
    }
}
