//! Bulk import: create many issues, with sub-issues, dependencies and notes,
//! from one YAML plan. This is the format for planning sessions, and the
//! target that importers from other trackers convert into.
//!
//! The whole plan is checked before anything is written: every reference must
//! resolve and every field must be known, and all problems are reported at once.

use std::collections::{HashMap, HashSet};

use anyhow::{Result, bail};
use serde::Deserialize;

use crate::issue::{self, Issue, Kind, Meta, Status};
use crate::store::{Issues, Store};

/// The schema, shown by `ledger import --help`. Keep in sync with [`Item`].
pub const SCHEMA_HELP: &str = "\
Plan format (YAML):

  issues:                      # a list of issues (the `issues:` key is optional)
    - key: auth                # a name for this issue within the plan, so others
                               #   can refer to it; not stored
      title: Rework login      # required
      type: epic               # bug | feature | task (default) | epic | chore
      priority: 1              # 0 (urgent) to 4 (lowest), default 2; or a word:
                               #   urgent, high, medium, low, lowest
      status: open             # open (default) | in_progress | closed
      assignee: Rushy          # default: nobody (unlike `create`, which uses git)
      tags: [auth, backend]
      external-ref: gh-123
      description: |           # Markdown
        Why this matters, and what's in scope.
      design: |                # Markdown, becomes a \"Design\" section
        ...
      acceptance: |            # Markdown, becomes an \"Acceptance Criteria\" section
        ...
      notes:                   # each becomes a timestamped note
        - Talked to the security team; tokens must rotate daily.
      depends-on: [schema]     # can't be done until these are closed
      related: [led-a1b2]      # linked both ways
      parent: led-0f3k         # an existing issue (sub-issues below get this set
                               #   automatically)
      children:                # sub-issues, nested as deep as you like
        - key: schema
          title: Add a sessions table
        - title: New login page
          depends-on: [schema]

References in depends-on, related and parent can be a `key` from the plan or the
ID of an existing issue (a unique fragment is enough).

Examples:
  ledger import plan.yaml --dry-run    # check the plan and show what would happen
  ledger import plan.yaml
  cat plan.yaml | ledger import -      # read from stdin
  ledger import plan.yaml --json       # print the new IDs, keyed by plan key";

#[derive(Deserialize)]
#[serde(untagged)]
enum PlanFile {
    Wrapped(Wrapped),
    List(Vec<Item>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wrapped {
    issues: Vec<Item>,
}

/// One issue in a plan.
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Item {
    key: Option<String>,
    title: String,
    #[serde(rename = "type")]
    kind: Option<Kind>,
    priority: Option<serde_yaml_ng::Value>,
    status: Option<Status>,
    assignee: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    external_ref: Option<String>,
    description: Option<String>,
    design: Option<String>,
    acceptance: Option<String>,
    #[serde(default)]
    notes: Vec<String>,
    #[serde(default, alias = "deps", alias = "blocked-by")]
    depends_on: Vec<String>,
    #[serde(default, alias = "links")]
    related: Vec<String>,
    parent: Option<String>,
    #[serde(default)]
    children: Vec<Item>,
}

/// One issue the import created (or would create).
pub struct Planned {
    pub key: Option<String>,
    pub issue: Issue,
    /// Nesting depth in the plan, for drawing the tree.
    pub depth: usize,
}

pub struct Outcome {
    pub created: Vec<Planned>,
    /// Existing issues that gained a link back to a new one.
    pub updated: Vec<Issue>,
    pub cycles: Vec<Vec<String>>,
}

/// Parse a plan, check it against the project, and build every issue.
/// Writes nothing; see [`write`].
pub fn plan(store: &Store, yaml: &str, now: &str) -> Result<Outcome> {
    let items = match serde_yaml_ng::from_str::<PlanFile>(yaml) {
        Ok(PlanFile::Wrapped(w)) => w.issues,
        Ok(PlanFile::List(list)) => list,
        // Untagged enums hide the real error; parse each shape again for a useful one.
        Err(_) => {
            let err = match serde_yaml_ng::from_str::<Wrapped>(yaml) {
                Err(e) if !yaml.trim_start().starts_with('-') => e,
                _ => serde_yaml_ng::from_str::<Vec<Item>>(yaml).err().expect("parsed above"),
            };
            bail!("the plan isn't valid: {err}\nhint: run `ledger import --help` to see the format");
        }
    };
    if items.is_empty() {
        bail!("the plan has no issues in it");
    }

    // Flatten the tree, remembering each item's plan parent.
    let mut flat: Vec<(&Item, Option<usize>, usize)> = Vec::new();
    fn walk<'a>(
        items: &'a [Item],
        parent: Option<usize>,
        depth: usize,
        flat: &mut Vec<(&'a Item, Option<usize>, usize)>,
    ) {
        for item in items {
            let at = flat.len();
            flat.push((item, parent, depth));
            walk(&item.children, Some(at), depth + 1, flat);
        }
    }
    walk(&items, None, 0, &mut flat);

    let mut problems: Vec<String> = Vec::new();
    let label = |item: &Item| match &item.key {
        Some(k) => format!("'{}' ({k})", item.title),
        None => format!("'{}'", item.title),
    };

    // Keys must be unique.
    let mut keys: HashMap<&str, usize> = HashMap::new();
    for (i, (item, _, _)) in flat.iter().enumerate() {
        if let Some(key) = item.key.as_deref()
            && keys.insert(key, i).is_some()
        {
            problems.push(format!("the key '{key}' is used more than once"));
        }
        if item.title.trim().is_empty() {
            problems.push(format!(
                "an issue{} has an empty title",
                item.key.as_deref().map(|k| format!(" ({k})")).unwrap_or_default()
            ));
        }
    }

    // Give every new issue an ID up front, so references can point at them.
    let mut taken = HashSet::new();
    let ids: Vec<String> = flat
        .iter()
        .map(|_| {
            loop {
                let id = store.new_id();
                if taken.insert(id.clone()) {
                    break id;
                }
            }
        })
        .collect();

    let existing = store.load_all()?;
    // A plan key wins over an existing ID fragment.
    let resolve = |reference: &str, item: &Item, field: &str, problems: &mut Vec<String>| -> Option<String> {
        if let Some(&i) = keys.get(reference) {
            return Some(ids[i].clone());
        }
        match store.resolve_id(reference) {
            Ok(id) => Some(id),
            Err(_) => {
                problems.push(format!(
                    "{} lists '{reference}' under {field}, but that's not a key in this plan or an existing issue",
                    label(item)
                ));
                None
            }
        }
    };

    let mut created: Vec<Planned> = Vec::with_capacity(flat.len());
    let mut back_links: Vec<(String, String)> = Vec::new(); // (existing id, new id)
    for (i, &(item, plan_parent, depth)) in flat.iter().enumerate() {
        let priority = match &item.priority {
            None => issue::DEFAULT_PRIORITY,
            Some(value) => match priority_from(value) {
                Some(p) => p,
                None => {
                    let shown = serde_yaml_ng::to_string(value).unwrap_or_default();
                    problems.push(format!(
                        "{} has priority {}; use 0 to 4, or urgent/high/medium/low/lowest",
                        label(item),
                        shown.trim()
                    ));
                    issue::DEFAULT_PRIORITY
                }
            },
        };
        let parent = match (plan_parent, &item.parent) {
            (Some(_), Some(_)) => {
                problems
                    .push(format!("{} is nested under another issue and also names a parent; pick one", label(item)));
                None
            }
            (Some(p), None) => Some(ids[p].clone()),
            (None, Some(reference)) => resolve(reference, item, "parent", &mut problems),
            (None, None) => None,
        };
        let mut deps = Vec::new();
        for r in &item.depends_on {
            deps.extend(resolve(r, item, "depends-on", &mut problems));
        }
        let mut links = Vec::new();
        for r in &item.related {
            links.extend(resolve(r, item, "related", &mut problems));
        }
        if deps.contains(&ids[i]) {
            problems.push(format!("{} depends on itself", label(item)));
        }
        for link in &links {
            if !taken.contains(link) {
                back_links.push((link.clone(), ids[i].clone()));
            }
        }

        let mut body = issue::new_body(
            item.title.trim(),
            item.description.as_deref(),
            item.design.as_deref(),
            item.acceptance.as_deref(),
        );
        let mut new = Issue::new(
            Meta {
                id: ids[i].clone(),
                status: item.status.unwrap_or(Status::Open),
                deps: dedup(deps),
                links: dedup(links),
                created: Some(now.to_string()),
                kind: item.kind.unwrap_or_default(),
                priority,
                assignee: item.assignee.clone(),
                external_ref: item.external_ref.clone(),
                parent,
                tags: item.tags.iter().map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect(),
                extra: Default::default(),
            },
            std::mem::take(&mut body),
            store.issues_dir().join(format!("{}.md", ids[i])),
            None,
        );
        for note in &item.notes {
            new.add_note(now, note);
        }
        created.push(Planned { key: item.key.clone(), issue: new, depth });
    }

    // Related issues created in this plan must point back at each other too.
    let by_id: HashMap<String, usize> =
        created.iter().enumerate().map(|(i, p)| (p.issue.id().to_string(), i)).collect();
    let pairs: Vec<(usize, String)> = created
        .iter()
        .flat_map(|p| p.issue.meta.links.iter().filter_map(|l| by_id.get(l).map(|&j| (j, p.issue.id().to_string()))))
        .collect();
    for (j, back) in pairs {
        if !created[j].issue.meta.links.contains(&back) {
            created[j].issue.meta.links.push(back);
        }
    }

    if !problems.is_empty() {
        let count = problems.len();
        let list: Vec<String> = problems.iter().map(|p| format!("  - {p}")).collect();
        bail!(
            "the plan has {count} problem{}; nothing was created\n{}\nhint: run `ledger import --help` to see the format",
            if count == 1 { "" } else { "s" },
            list.join("\n")
        );
    }

    // Existing issues that get a link back to a new one.
    let mut updated: Vec<Issue> = Vec::new();
    for (existing_id, new_id) in back_links {
        let mut issue = match updated.iter().position(|u| u.id() == existing_id) {
            Some(pos) => updated.remove(pos),
            None => store.load_one(&existing_id)?,
        };
        if !issue.meta.links.contains(&new_id) {
            issue.meta.links.push(new_id);
        }
        updated.push(issue);
    }

    let cycles = cycles_after(&existing, &created);
    Ok(Outcome { created, updated, cycles })
}

/// Save everything a plan built.
pub fn write(store: &Store, outcome: &Outcome) -> Result<()> {
    for planned in &outcome.created {
        store.save(&planned.issue)?;
    }
    for issue in &outcome.updated {
        store.save(issue)?;
    }
    Ok(())
}

fn cycles_after(existing: &Issues, created: &[Planned]) -> Vec<Vec<String>> {
    let mut all: Vec<Issue> = existing.list.clone();
    all.extend(created.iter().map(|p| p.issue.clone()));
    crate::graph::find_cycles(&Issues::new(all))
}

fn priority_from(value: &serde_yaml_ng::Value) -> Option<u8> {
    match value {
        serde_yaml_ng::Value::Number(n) => n.as_u64().filter(|&p| p <= issue::MAX_PRIORITY as u64).map(|p| p as u8),
        serde_yaml_ng::Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "urgent" => Some(0),
            "high" => Some(1),
            "medium" => Some(2),
            "low" => Some(3),
            "lowest" => Some(4),
            other => issue::parse_priority(other).ok(),
        },
        _ => None,
    }
}

fn dedup(mut list: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    list.retain(|x| seen.insert(x.clone()));
    list
}
