//! Command-line interface definition.

use clap::{Args, Parser, Subcommand};

use crate::issue::{Kind, Status};

const AFTER_HELP: &str = "\
Issues live as Markdown files in .ledger/issues/, so you can read, grep, and
edit them like any other file, and review changes in git.

IDs can be shortened: `ledger show a1b` finds `lg-a1b2` if nothing else matches.

Examples:
  ledger create \"Fix login redirect\" -t bug -p 1
  ledger start a1b2
  ledger dep a1b2 c3d4        # a1b2 can't start until c3d4 is closed
  ledger ready                # what can I work on now?
  ledger close a1b2";

#[derive(Parser)]
#[command(
    name = "ledger",
    version,
    about = "A fast, human-friendly issue tracker that lives in your repository.",
    after_help = AFTER_HELP,
    propagate_version = true,
    disable_help_subcommand = false
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// Start tracking issues in this project (creates .ledger/), here or in S3
    #[command(after_help = INIT_HELP)]
    Init(InitArgs),

    /// Create a new issue and print its ID
    #[command(visible_alias = "new")]
    Create(CreateArgs),

    /// Show everything about one issue
    Show {
        /// The issue's ID (a unique fragment is enough)
        id: String,
        /// Print the file exactly as stored on disk
        #[arg(long, conflicts_with = "json")]
        raw: bool,
        /// Print as JSON
        #[arg(long)]
        json: bool,
    },

    /// List issues (hides closed ones unless asked)
    #[command(visible_alias = "ls")]
    List(ListArgs),

    /// List issues you can work on now: not closed, nothing blocking them
    Ready(FilterArgs),

    /// List issues that are waiting on something else
    Blocked(FilterArgs),

    /// List recently closed issues, newest first
    Closed {
        #[command(flatten)]
        filter: FilterArgs,
        /// How many to show
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
    },

    /// Mark issues as in progress
    Start {
        #[arg(required = true, value_name = "ID")]
        ids: Vec<String>,
    },

    /// Mark issues as closed
    Close {
        #[arg(required = true, value_name = "ID")]
        ids: Vec<String>,
    },

    /// Mark issues as open again
    Reopen {
        #[arg(required = true, value_name = "ID")]
        ids: Vec<String>,
    },

    /// Set an issue's status directly
    Status {
        id: String,
        /// open, in_progress, or closed
        status: Status,
    },

    /// Say that one issue depends on another, or explore dependencies
    #[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
    Dep {
        #[command(subcommand)]
        action: Option<DepAction>,
        /// The issue that is blocked
        #[arg(required = true)]
        id: Option<String>,
        /// The issue it's waiting on
        #[arg(required = true)]
        depends_on: Option<String>,
    },

    /// Remove a dependency
    Undep { id: String, depends_on: String },

    /// Mark issues as related to each other (works both ways)
    Link {
        #[arg(required = true, num_args = 2.., value_name = "ID")]
        ids: Vec<String>,
    },

    /// Remove a relation between two issues
    Unlink { id: String, other: String },

    /// Add a timestamped note to an issue (text or stdin)
    #[command(visible_alias = "add-note")]
    Note {
        id: String,
        /// The note. Leave it out to read from stdin.
        text: Vec<String>,
    },

    /// Open an issue in your editor ($VISUAL or $EDITOR)
    Edit { id: String },

    /// Check the whole S3 store for changes now, not just the change log
    Sync,

    /// Create many issues at once from a YAML plan: epics, sub-issues,
    /// dependencies, notes (run with --help for the format)
    #[command(after_help = crate::import::SCHEMA_HELP)]
    Import {
        /// The plan file, or - to read it from stdin
        file: String,
        /// Check the plan and show what would be created, without writing anything
        #[arg(short = 'n', long)]
        dry_run: bool,
        /// Print the new issues as JSON, including each one's plan key
        #[arg(long)]
        json: bool,
    },

    /// Move a tk project's issues from .tickets/ into .ledger/
    #[command(after_help = MIGRATE_HELP)]
    Migrate {
        /// Check every issue and show what would move, without changing anything
        #[arg(short = 'n', long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
pub enum DepAction {
    /// Draw everything an issue depends on, as a tree
    Tree {
        id: String,
        /// Expand repeated issues every time instead of once
        #[arg(long)]
        full: bool,
        /// Print as JSON
        #[arg(long)]
        json: bool,
    },
    /// Find dependency loops among open issues
    Cycle {
        /// Print as JSON
        #[arg(long)]
        json: bool,
    },
}

const INIT_HELP: &str = "\
With --store, issues live in an S3 bucket (or any service that speaks the S3 API
and supports conditional writes) instead of .ledger/issues. Everyone whose
config points at the same store shares the same issues. Every command reads
from a local copy in .ledger/.cache, refreshed from the store first.

The settings go in .ledger/config.yaml, which you should commit. Credentials
don't: ledger reads AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY, or your AWS
profile (AWS_PROFILE, or `profile:` in the config).

Issues already in .ledger/issues are copied into the store.

Examples:
  ledger init --store s3://my-bucket/issues/web-app
  ledger init --store s3://ledger --endpoint https://<account>.r2.cloudflarestorage.com --region auto
  ledger init --store s3://ledger --endpoint http://localhost:9000    # MinIO";

const MIGRATE_HELP: &str = "\
Until you migrate, ledger works on .tickets/ as it is, so you can try it first.

Every issue keeps its ID, so references between issues keep working. Most files
move unchanged; the rest are rewritten in ledger's format (for example,
`status: done` becomes `status: closed`). Every issue is checked before anything
moves, and if a migrate stops partway, running it again finishes the job.

Examples:
  ledger migrate --dry-run    # check every issue and show what would happen
  ledger migrate";

#[derive(Args)]
pub struct InitArgs {
    /// Keep issues in S3 instead, under this URL, like s3://my-bucket/issues
    #[arg(long, value_name = "URL")]
    pub store: Option<String>,
    /// For S3-compatible services: the service's URL
    #[arg(long, value_name = "URL", requires = "store")]
    pub endpoint: Option<String>,
    /// The bucket's region [default: AWS_REGION, your AWS profile's, or us-east-1]
    #[arg(long, requires = "store")]
    pub region: Option<String>,
}

#[derive(Args)]
pub struct CreateArgs {
    /// A short summary of the issue
    pub title: Option<String>,
    /// Longer description (Markdown)
    #[arg(short, long)]
    pub description: Option<String>,
    /// Design notes (Markdown)
    #[arg(long)]
    pub design: Option<String>,
    /// What "done" looks like (Markdown)
    #[arg(long)]
    pub acceptance: Option<String>,
    /// What kind of work this is
    #[arg(short = 't', long = "type", default_value = "task")]
    pub kind: Kind,
    /// 0 (urgent) to 4 (lowest)
    #[arg(short, long, default_value = "2", value_parser = parse_priority)]
    pub priority: u8,
    /// Who owns it [default: your git user.name]
    #[arg(short, long)]
    pub assignee: Option<String>,
    /// A reference elsewhere, like gh-123 or JIRA-456
    #[arg(long)]
    pub external_ref: Option<String>,
    /// Make this a sub-issue of another issue
    #[arg(long)]
    pub parent: Option<String>,
    /// Comma-separated tags, like ui,backend
    #[arg(long, value_delimiter = ',')]
    pub tags: Vec<String>,
    /// Print only the new ID (handy in scripts)
    #[arg(short, long)]
    pub quiet: bool,
}

#[derive(Args, Default)]
pub struct FilterArgs {
    /// Only issues assigned to this person
    #[arg(short, long)]
    pub assignee: Option<String>,
    /// Only issues with this tag
    #[arg(short = 'T', long)]
    pub tag: Option<String>,
    /// Only issues of this type
    #[arg(short = 't', long = "type")]
    pub kind: Option<Kind>,
    /// Print as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Args)]
pub struct ListArgs {
    #[command(flatten)]
    pub filter: FilterArgs,
    /// Only issues with this status
    #[arg(short, long, conflicts_with = "all")]
    pub status: Option<Status>,
    /// Include closed issues
    #[arg(long)]
    pub all: bool,
}

fn parse_priority(s: &str) -> Result<u8, String> {
    crate::issue::parse_priority(s).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::Cli;
    use clap::CommandFactory;

    #[test]
    fn cli_is_well_formed() {
        Cli::command().debug_assert();
    }
}
