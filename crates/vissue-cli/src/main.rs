//! `vissue`: plain-text issue tracking over per-project orgmode files.

#![allow(
    missing_debug_implementations,
    missing_docs,
    rustdoc::missing_crate_level_docs,
    clippy::missing_errors_doc,
    clippy::missing_panics_doc
)]

use anyhow::{Context, Result, bail};
use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use std::io::{Read, Write};
use std::path::PathBuf;

use vissue_core::config::Layout;
use vissue_core::error::Error;
use vissue_core::mirror::{self, Format};
use vissue_core::ops::{self, CreateOpts, RejectOpts, UpdatePred};
use vissue_core::projection;
use vissue_core::router::Router;
use vissue_core::satchel;
use vissue_core::sealed;
use vissue_core::store;
use vissue_core::{agent, events, report};

mod rofi;

/// Write to stdout, surfacing a closed pipe as an error rather than a panic,
/// so `vissue export | head` exits cleanly.
macro_rules! emit {
    ($($arg:tt)*) => {
        write_stdout(format_args!($($arg)*))?
    };
}

/// [`emit!`] with a trailing newline.
macro_rules! emitln {
    ($($arg:tt)*) => {
        write_stdout(format_args!("{}\n", format_args!($($arg)*)))?
    };
}

fn write_stdout(args: std::fmt::Arguments<'_>) -> Result<()> {
    std::io::stdout().lock().write_fmt(args)?;
    Ok(())
}

/// Whether a failure is a reader that closed the pipe, which is how `head`
/// and `less` say they have seen enough.
fn is_broken_pipe(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
        .any(io_is_broken_pipe)
}

fn io_is_broken_pipe(io: &std::io::Error) -> bool {
    if io.kind() == std::io::ErrorKind::BrokenPipe {
        return true;
    }
    // A raw EPIPE / ERROR_BROKEN_PIPE sometimes arrives as an uncategorized
    // kind. Treat that the same as `ErrorKind::BrokenPipe`.
    match io.raw_os_error() {
        #[cfg(unix)]
        Some(32) => true,
        #[cfg(windows)]
        Some(109) => true,
        _ => false,
    }
}

#[derive(Parser)]
#[command(
    name = "vissue",
    version,
    about = "Plain-text issue tracking over per-project orgmode files"
)]
struct Cli {
    /// Tracker root. Falls back to ISSUE_ROOT, VISSUE_ROOT, then the current directory.
    ///
    /// A project that a route names stays on the tracker of its route. A
    /// command that rewrites whole trackers, such as `normalize` or
    /// `migrate-ledger`, writes to the one named here and to no other.
    #[arg(long, global = true)]
    root: Option<PathBuf>,

    /// Directory under the root holding one subdirectory per project. Falls
    /// back to VISSUE_PREFIX, then `prefix` in vissue.toml, then `Software`.
    #[arg(long, global = true)]
    prefix: Option<String>,

    /// Ignore `$VISSUE_CONFIG` / `~/.config/vissue/config.toml` and keep
    /// every verb on the process default layout.
    #[arg(long, global = true)]
    no_route: bool,

    /// Prefer the in-repo tracker (`.ljos/tickets` or `.vissue`) discovered
    /// walking up from the current directory, overriding `VISSUE_ROOT` / `ISSUE_ROOT`.
    #[arg(long, global = true)]
    in_repo: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create an issue. Pass the body with --body or --body-file (`-` reads
    /// stdin); omit both to leave the body empty for a later edit.
    Create {
        /// One-line title
        title: String,
        /// Project name. The order is `-p`, then a config route (the project
        /// directory you are in, `.project-ctx.toml` when it names a project
        /// or a route, or a route for this repository), then the repository
        /// name when it matches a project. Otherwise the projects are listed
        /// and nothing is created. The project used is printed.
        #[arg(short = 'p', short_alias = 'P', long)]
        project: Option<String>,
        /// Priority cookie: A high, B mid, C low
        #[arg(long)]
        priority: Option<char>,
        /// Type tag such as feature, bug, or task
        #[arg(short = 't', long = "type")]
        issue_type: Option<String>,
        /// Org deadline like `<2026-05-15 Fri>` or `[2026-05-15]`
        #[arg(long)]
        deadline: Option<String>,
        /// Org scheduled date like `<2026-05-01 Mon>`
        #[arg(long)]
        scheduled: Option<String>,
        /// Comma- or colon-separated tags
        #[arg(long)]
        tags: Option<String>,
        /// Parent id, which must already exist
        #[arg(long)]
        parent: Option<String>,
        /// Keep this id instead of minting one. Form is `{project}-` plus `0-9a-z`.
        #[arg(long)]
        id: Option<String>,
        /// Print only the new id
        #[arg(short, long)]
        quiet: bool,
        /// Body text written under the heading
        #[arg(long, conflicts_with = "body_file")]
        body: Option<String>,
        /// Read the body from a file; `-` reads stdin
        #[arg(long)]
        body_file: Option<String>,
        /// Store the issue encrypted under `issues/<id>.sealed/` instead of plaintext org
        #[arg(long)]
        encrypt: bool,
        /// Encryption scope name when `--encrypt` is set
        #[arg(long, requires = "encrypt")]
        scope: Option<String>,
        /// Resource file or glob scopes written to `:FILES:`; repeat or separate with commas
        #[arg(long, value_delimiter = ',')]
        files: Vec<String>,
        /// Org effort estimate written to `:Effort:` (e.g. `2:30`, `4h`, `1.5d`)
        #[arg(long)]
        effort: Option<String>,
    },
    /// Quick capture: create and print only the id.
    Q {
        /// One-line title
        title: String,
        /// Project name. The order is `-p`, then a config route (the project
        /// directory you are in, `.project-ctx.toml` when it names a project
        /// or a route, or a route for this repository), then the repository
        /// name when it matches a project. Otherwise the projects are listed
        /// and nothing is created. The project used is printed.
        #[arg(short = 'p', short_alias = 'P', long)]
        project: Option<String>,
        /// Issue type, recorded as a tag: task, bug, epic, or any word
        #[arg(short = 't', long = "type")]
        issue_type: Option<String>,
        /// Parent id, which must already exist
        #[arg(long)]
        parent: Option<String>,
        /// Store the issue encrypted under `issues/<id>.sealed/` instead of plaintext org
        #[arg(long)]
        encrypt: bool,
        /// Encryption scope name when `--encrypt` is set
        #[arg(long, requires = "encrypt")]
        scope: Option<String>,
    },
    /// List issues, sorted by priority then state then id.
    List {
        /// Only this project; every project when omitted
        #[arg(short = 'p', short_alias = 'P', long)]
        project: Option<String>,
        /// Filter by state: TODO, STARTED, BLOCKED, DONE, or CANCELLED
        #[arg(short, long)]
        state: Option<String>,
        /// Emit JSON rows instead of text
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        filter: RowFilter,
    },
    /// Show one issue: metadata, then the body.
    Show {
        /// Issue id. Omit with `--all`.
        #[arg(required_unless_present = "all")]
        id: Option<String>,
        /// Print `show` for every id, loading each project once.
        #[arg(long, conflicts_with_all = ["json", "org", "secrets"])]
        all: bool,
        /// Emit a JSON object instead of text
        #[arg(long)]
        json: bool,
        /// Emit the heading's org text in full, nothing else. Use this to
        /// write the issue out as the specification someone works from.
        #[arg(long, conflicts_with_all = ["json", "secrets"])]
        org: bool,
        /// Decrypt and print active attached secrets (requires a matching age identity)
        #[arg(long)]
        secrets: bool,
    },
    /// Update an issue; close it with `--state DONE`.
    Update {
        id: String,
        /// New state: TODO, STARTED, BLOCKED, DONE, or CANCELLED
        #[arg(short, long)]
        state: Option<String>,
        /// New priority: A, B, or C
        #[arg(long)]
        priority: Option<char>,
        /// Add a blocker edge
        #[arg(long)]
        block: Option<String>,
        /// Remove a blocker edge
        #[arg(long, conflicts_with = "weight")]
        unblock: Option<String>,
        /// Importance of the edge named by --block or --edge. Finite and greater than zero.
        #[arg(long, value_name = "WEIGHT", conflicts_with = "unblock")]
        weight: Option<f64>,
        /// Reweight an existing edge: parent, discovered-from, pivoted-to, or link:ID
        #[arg(
            long,
            value_name = "EDGE",
            requires = "weight",
            conflicts_with = "block"
        )]
        edge: Option<String>,
        /// Add a tag; repeat it, or give several with commas
        #[arg(short = 't', long = "tag")]
        tag: Vec<String>,
        /// Remove a tag; repeat it, or give several with commas
        #[arg(long)]
        untag: Vec<String>,
        /// Refuse unless the heading is still this state
        #[arg(long)]
        if_state: Option<String>,
        /// Refuse unless the corpus generation is still this value
        #[arg(long)]
        if_gen: Option<u64>,
        /// Replace `:FILES:` resource scopes; repeat or separate with commas (empty clears)
        #[arg(long, value_delimiter = ',')]
        files: Option<Vec<String>>,
        /// Set `:Effort:` estimate (empty clears)
        #[arg(long)]
        effort: Option<String>,
    },
    /// Pick one terminal after a sibling close.
    Resolve {
        id: String,
        /// The terminal state to pick: DONE or CANCELLED
        #[arg(short, long)]
        state: String,
    },
    /// Reject an issue, redirecting to an existing destination or a new replacement.
    Reject {
        /// Issue id to reject
        id: String,
        /// Existing destination issue
        #[arg(long, required_unless_present = "project", conflicts_with = "project")]
        to: Option<String>,
        /// Project for a newly created replacement
        #[arg(
            short = 'p',
            short_alias = 'P',
            long,
            required_unless_present = "to",
            requires = "title"
        )]
        project: Option<String>,
        /// Title of the newly created replacement
        #[arg(required_unless_present = "to", conflicts_with = "to")]
        title: Option<String>,
        /// Why this issue is rejected
        #[arg(long)]
        reason: Option<String>,
    },
    /// Actionable issues: TODO or STARTED with no open blocker, highest priority first, then the weighted work each one unblocks.
    Ready {
        /// Only this project; every project when omitted
        #[arg(short = 'p', short_alias = 'P', long)]
        project: Option<String>,
        /// Emit JSON rows instead of text
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        filter: RowFilter,
    },
    /// Take an issue: move it to STARTED and stamp the claim.
    Claim {
        id: String,
        /// Take over a claim held by another identity
        #[arg(long)]
        force: bool,
    },
    /// Drop every claim stamp held by one identity, including one left on a closed heading. State stays.
    Release {
        /// Identity whose claims to drop
        #[arg(long)]
        holder: String,
        /// Only claims whose claim stamp is older than this many days
        #[arg(long)]
        older_than: Option<i64>,
        /// Print what would be released without writing
        #[arg(long)]
        dry_run: bool,
        /// Why this holder is being released; written on each ticket
        #[arg(long)]
        why: Option<String>,
    },
    /// Cast this agent's vote on an issue, or show the tally with no `--for`.
    ///
    /// One ballot per identity per revision, and a recast for the same revision replaces it, so several agents can
    /// disagree on the record and a reader sees whether they agree. `--rev`
    /// binds the ballot to a revision; on a tally it counts only that revision.
    Vote {
        id: String,
        /// What to vote for. Omit to read the tally without casting.
        #[arg(long = "for", value_name = "CHOICE")]
        choice: Option<String>,
        /// JSON rows of `agent`, `choice`, `stamp`, `used`, `confidence`, and `rev`; without `--rev`, every ballot; reads only.
        #[arg(long, conflicts_with = "choice")]
        json: bool,
        /// Deed accessions this ballot used, or `none`.
        #[arg(long, requires = "choice")]
        used: Option<String>,
        /// Probability in (0, 1] that the choice is the outcome.
        #[arg(long, requires = "choice")]
        confidence: Option<f64>,
        /// Revision this ballot judged. On a tally, count only ballots for it.
        #[arg(long, value_name = "REV", conflicts_with = "withdraw")]
        rev: Option<String>,
        /// Take back this identity's ballot; the logbook keeps what it was.
        #[arg(long, conflicts_with_all = ["choice", "json"])]
        withdraw: bool,
    },
    /// Read or write a target, a change's target list, a retarget, or land fields.
    ///
    /// A target is one repo and one branch. Its id is the sha256 of those two.
    /// `--lease lease-rewrite` is refused on a main ref. `--org` prints the
    /// stored org and writes nothing. On an issue, `--add` and `--remove` edit
    /// the target list, `--from` and `--to` record a retarget, and `--quorum`,
    /// `--landers`, and `--land-target` set the land fields.
    Target {
        /// Issue id. Omit when naming a target by repo and branch.
        id: Option<String>,
        /// Canonical repo id, such as `github:owner/name`.
        #[arg(long)]
        repo: Option<String>,
        /// Branch, or a ref such as `refs/heads/develop`.
        #[arg(long)]
        branch: Option<String>,
        /// `ff-only`, `rebuild-ff`, `merge`, `squash-forge`, `pr`, or `mail`.
        #[arg(long)]
        mode: Option<String>,
        /// `strict-base` (the default) or `lease-rewrite`.
        #[arg(long)]
        lease: Option<String>,
        /// Quorum text, on the target or on the issue.
        #[arg(long)]
        quorum: Option<String>,
        /// Who may land, on the target or on the issue.
        #[arg(long)]
        landers: Option<String>,
        /// A check that gates the land. Repeat for several.
        #[arg(long = "check")]
        checks: Vec<String>,
        /// `yes` or `upstream`.
        #[arg(long)]
        owned: Option<String>,
        /// Fork the pull-request head is pushed to.
        #[arg(long)]
        fork: Option<String>,
        /// A mirror updated after the land. Repeat for several.
        #[arg(long = "mirror")]
        mirrors: Vec<String>,
        /// A target id to add to this issue. Repeat for several.
        #[arg(long = "add")]
        add: Vec<String>,
        /// A target id to drop from this issue. Repeat for several.
        #[arg(long = "remove")]
        remove: Vec<String>,
        /// Target id this issue leaves. Requires `--to`.
        #[arg(long)]
        from: Option<String>,
        /// Target id this issue moves to. Requires `--from`.
        #[arg(long)]
        to: Option<String>,
        /// Land-field target id on this issue.
        #[arg(long)]
        land_target: Option<String>,
        /// Print the stored org and write nothing.
        #[arg(long)]
        org: bool,
    },
    /// Cite, drop, or list the deeds this issue's work produced.
    ///
    /// A deed is deedar's record of a product: `deedar get <id>` returns it and
    /// `deedar trail <id>` walks what it was built from. The tracker stores the
    /// accession and nothing else, so the next unit opens the work instead of
    /// rereading a transcript.
    Deed {
        id: String,
        /// A deed accession this issue produced. Repeatable.
        #[arg(long = "add", value_name = "DEED")]
        add: Vec<String>,
        /// A citation to drop. Repeatable.
        #[arg(long = "remove", value_name = "DEED")]
        remove: Vec<String>,
    },
    /// The working set for an issue: its plan, its inputs' deeds, and its own.
    ///
    /// What to open before working a node, derived from `:PARENT:`,
    /// `:BLOCKED_BY:`, and `:DISCOVERED_FROM:` rather than retrieved by
    /// resemblance. `related` answers the other question.
    Recall {
        id: String,
        /// Hops of the blocker walk. One is enough when the deeds carry their
        /// own sources, which `deedar trail` walks.
        #[arg(short, long, default_value = "1")]
        depth: usize,
        /// Print only the deed accessions, one per line.
        #[arg(long, conflicts_with = "json")]
        deeds_only: bool,
        /// Include a capped excerpt of each input's heading.
        #[arg(long)]
        excerpts: bool,
        /// With `--excerpts`, most heading lines to keep.
        /// Default 40, or `VISSUE_EXCERPT_LINES`.
        #[arg(long, value_name = "N", allow_hyphen_values = true)]
        lines: Option<String>,
        /// With `--excerpts`, most characters of those lines.
        /// Default 4000, or `VISSUE_EXCERPT_CHARS`.
        #[arg(long, value_name = "N", allow_hyphen_values = true)]
        chars: Option<String>,
        /// Emit a JSON object instead of text
        #[arg(long)]
        json: bool,
    },
    /// Weigh an issue's ballots by who the group listens to (DeGroot).
    ///
    /// `vote` counts. This averages over the trust graph in `[consensus.trust]`,
    /// reports each agent's social power, and says when there is no consensus to
    /// reach rather than reporting one that is not there.
    Consensus {
        id: String,
        /// Roll up over this issue's children instead of reading its own ballots.
        #[arg(long)]
        children: bool,
        /// Exit non-zero when there is nothing settled to act on.
        #[arg(long)]
        gate: bool,
        /// With `--gate`, also exit non-zero when fewer than N identities voted.
        /// One ballot settles on itself, so a gate without a quorum passes on
        /// whoever voted first.
        #[arg(long, value_name = "N", requires = "gate", conflicts_with = "children")]
        quorum: Option<usize>,
        /// With `--quorum`, the RFC 3339 time the ballots were due. Past it,
        /// a gate still short of its quorum has timed out: the issue gets one
        /// `quorum timed out` note and the gate exits 3, so a caller tells
        /// "wait for more ballots" (exit 1) from "the vote lapsed" (exit 3).
        #[arg(long, value_name = "RFC3339", requires = "quorum")]
        deadline: Option<String>,
        /// Emit a JSON object instead of text
        #[arg(long)]
        json: bool,
        /// Trust rows laid over `[consensus.trust]`: `[[from, to, weight], ...]`.
        #[arg(long, value_name = "JSON")]
        trust: Option<String>,
        /// Per-agent susceptibility laid over `[consensus.susceptibility_of]`:
        /// `{"agent": s}` with s in [0, 1]; 0 holds the agent to its ballot.
        #[arg(long, value_name = "JSON")]
        susceptibility_of: Option<String>,
        /// File a `Dissent holds OPTION` child for each option a voter still
        /// leads with after an anchored settle. Without it the verb only reads.
        #[arg(long, conflicts_with = "children")]
        file_dissent: bool,
    },
    /// Split each `issues.org` into one append-only file per issue.
    ///
    /// After this, a note or a field change appends to `PROJECT/issues/ID.org`
    /// and `issues.org` is not written. `--dry-run` reports the split and
    /// writes nothing. `--freeze-shows` holds every project lock, writes both
    /// show dumps, and then performs the split.
    ///
    /// Run it again when an older vissue has written to `issues.org` since. It
    /// copies what is new there, and merges an issue that changed on both
    /// sides as `merge-driver` does. A clash is named and stays as it is.
    MigrateLedger {
        /// Only this project; every project when omitted
        #[arg(short = 'p', short_alias = 'P', long, conflicts_with = "freeze_shows")]
        project: Option<String>,
        /// Report the split and do not write.
        #[arg(long)]
        dry_run: bool,
        /// Directory for `before.txt` and `after.txt`. Holds every project
        /// lock for the dry-run, the split, and both shows.
        #[arg(long, value_name = "DIR", conflicts_with = "dry_run")]
        freeze_shows: Option<PathBuf>,
    },
    /// Add a dated note to the top of an issue's logbook; state and claim untouched.
    Note {
        id: String,
        /// The note. Multiple words are joined with spaces.
        #[arg(required = true, num_args = 1..)]
        text: Vec<String>,
    },
    /// Append a dated report to an issue's body.
    ///
    /// For recording work that was done. The logbook holds one line per
    /// event, so a written report belongs here instead. Markdown is safe.
    Append {
        id: String,
        /// The text to append, as words after the id (`vissue append ID "..."`).
        #[arg(conflicts_with_all = ["text", "file"])]
        words: Vec<String>,
        /// The text to append.
        #[arg(long, conflicts_with = "file")]
        text: Option<String>,
        /// Read the text from a file; `-` reads stdin.
        #[arg(long)]
        file: Option<String>,
    },
    /// Every live claim, oldest first: who holds what, and for how long.
    Claims {
        /// Only claims held by this identity
        #[arg(long)]
        by: Option<String>,
        /// Only claims in this project
        #[arg(short = 'p', short_alias = 'P', long)]
        project: Option<String>,
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
    /// Fold an inbox org file: each unstamped `* TODO <title>` heading
    /// becomes an issue, then the heading is stamped with the id and flipped
    /// to DONE in place. Already-stamped headings are skipped.
    Fold {
        /// The inbox file to fold
        file: PathBuf,
        /// Project the folded issues are created in. Auto-detected from
        /// .project-ctx.toml when omitted.
        #[arg(short = 'p', short_alias = 'P', long)]
        project: Option<String>,
    },
    /// Dated open work: deadlines and scheduled starts inside a horizon,
    /// overdue first.
    Agenda {
        /// Days ahead to include
        #[arg(short, long, default_value = "14")]
        days: i64,
        /// Only this project; every project when omitted
        #[arg(short = 'p', short_alias = 'P', long)]
        project: Option<String>,
        /// Emit a JSON array instead of text
        #[arg(long)]
        json: bool,
    },
    /// Checklist for agents and CI: stalled claims plus corpus validation.
    Hygiene {
        /// Days a claim may be held before it counts as stale
        #[arg(long)]
        stale_days: Option<i64>,
    },
    /// Print the identity this tracker would record on a claim.
    Whoami,
    /// Issues waiting on this one.
    #[command(name = "waiting-on")]
    WaitingOn { id: String },
    /// The first lines of an issue's file range.
    #[command(name = "body-excerpt")]
    BodyExcerpt {
        id: String,
        /// Most heading lines to keep. Default 40, or `VISSUE_EXCERPT_LINES`.
        #[arg(long, value_name = "N", allow_hyphen_values = true)]
        lines: Option<String>,
        /// Most characters of those lines. Default 4000, or `VISSUE_EXCERPT_CHARS`.
        #[arg(long, value_name = "N", allow_hyphen_values = true)]
        chars: Option<String>,
        /// Emit a JSON object instead of text
        #[arg(long)]
        json: bool,
    },
    /// Every match whose property equals a value, one id per line.
    ///
    /// `list` and `search` do not answer an exact property match. The argument
    /// is the key, an equals sign, and the value.
    Find {
        /// Property match: the key, an equals sign, and the value.
        #[arg(long, value_name = "PROP")]
        prop: String,
    },
    /// Substring search over ids, titles, properties, and bodies.
    Search {
        query: String,
        /// Most hits to print
        #[arg(short = 'n', long, default_value = "20")]
        limit: usize,
        /// Emit a JSON array instead of text
        #[arg(long)]
        json: bool,
        /// Search only this project's issues
        #[arg(short = 'p', long)]
        project: Option<String>,
    },
    /// Issues whose `:PARENT:` matches this id.
    Children {
        id: String,
        /// Emit a JSON array instead of text
        #[arg(long)]
        json: bool,
    },
    /// Blockers transitively required by this issue.
    Ancestors {
        id: String,
        /// How many blocker hops to follow
        #[arg(short, long, default_value = "3")]
        depth: usize,
        /// Emit a JSON array instead of text
        #[arg(long)]
        json: bool,
    },
    /// Issues transitively waiting on this issue.
    Impact {
        id: String,
        /// How many waiting hops to follow
        #[arg(short, long, default_value = "3")]
        depth: usize,
        /// Emit a JSON array instead of text
        #[arg(long)]
        json: bool,
    },
    /// Explain bounded Org and lexical connections around an issue.
    Related {
        id: String,
        /// How many hops to follow
        #[arg(short, long, default_value = "2")]
        depth: usize,
        /// Most connections to print
        #[arg(short = 'n', long, default_value = "20")]
        limit: usize,
        /// text or org; org emits links to the source headings.
        #[arg(long, default_value = "text")]
        format: String,
    },
    /// Open issues whose `:CREATED:` is older than N days.
    Stale {
        /// Age in days past which an open issue counts as stale
        #[arg(short, long, default_value = "30")]
        days: i64,
        /// Only this project; every project when omitted
        #[arg(short = 'p', short_alias = 'P', long)]
        project: Option<String>,
    },
    /// Print only the matching issue count.
    Count {
        /// Only this project; every project when omitted
        #[arg(short = 'p', short_alias = 'P', long)]
        project: Option<String>,
        /// Count only issues in this state: TODO, STARTED, BLOCKED, DONE, or CANCELLED
        #[arg(short, long)]
        state: Option<String>,
        /// Count only actionable issues
        #[arg(short, long)]
        ready: bool,
    },
    /// One JSON object per issue per line.
    Export {
        /// Only this project; every project when omitted
        #[arg(short = 'p', short_alias = 'P', long)]
        project: Option<String>,
    },
    /// Children and blockers below an id.
    Tree {
        id: String,
        /// ascii or dot
        #[arg(short, long, default_value = "ascii")]
        format: String,
        /// Emit the tree as JSON instead of ascii or dot
        #[arg(long, conflicts_with = "format")]
        json: bool,
    },
    /// Cycles in the blocker graph.
    Cycles,
    /// The blocker and parent graph as Graphviz DOT.
    Graph {
        /// Only this project; every project when omitted
        #[arg(short = 'p', short_alias = 'P', long)]
        project: Option<String>,
    },
    /// Pack a slice of the tracker so somebody else can open it.
    ///
    /// Writes a BagIt directory: the issues named, everything they stand on,
    /// and the deed accessions their work produced. The deeds themselves come
    /// from the deed store, which is the only thing that can vouch for them.
    ///
    ///   vissue satchel --out DIR --project X --issue Y
    ///   ... fill DIR/data/deeds from the deed store ...
    ///   vissue satchel --seal DIR
    ///   vissue satchel --verify DIR
    Satchel {
        /// Where to write the satchel.
        #[arg(long, conflicts_with_all = ["seal", "verify"])]
        out: Option<PathBuf>,
        /// Take these projects whole. Repeatable.
        #[arg(long)]
        project: Vec<String>,
        /// Take these issues, and whatever they stand on. Repeatable.
        #[arg(long)]
        issue: Vec<String>,
        /// Re-manifest a satchel over everything now in its payload.
        #[arg(long)]
        seal: Option<PathBuf>,
        /// Check a satchel that arrived.
        #[arg(long)]
        verify: Option<PathBuf>,
    },
    /// Move an issue to another project's file.
    Refile {
        id: String,
        /// Target project
        #[arg(long)]
        to: String,
    },
    /// Issues referring to this id.
    Backlinks {
        id: String,
        /// Emit a JSON array instead of text
        #[arg(long)]
        json: bool,
    },
    /// A markdown roadmap of active and closed work.
    Roadmap {
        /// Only this project; every project when omitted
        #[arg(short = 'p', short_alias = 'P', long)]
        project: Option<String>,
    },
    /// Validate the corpus. Exits non-zero on any error.
    Check,
    /// Rewrite files onto the Org / ELPA / vissue property split.
    ///
    /// In a project split by `migrate-ledger` it also writes a missing ledger
    /// head, a count that does not give the length of its record, and a
    /// missing line break at the end of a file.
    Normalize {
        /// Only this project; every project when omitted
        #[arg(short = 'p', short_alias = 'P', long)]
        project: Option<String>,
        /// Print what would change without writing.
        #[arg(long)]
        dry_run: bool,
    },
    /// A content digest of the corpus, for telling whether a copy is current.
    Digest {
        /// Project to include; repeat for several. Omit for every project.
        #[arg(short = 'p', short_alias = 'P', long = "project")]
        projects: Vec<String>,
        /// Emit a JSON object instead of text
        #[arg(long)]
        json: bool,
        /// Print only the combined digest
        #[arg(short, long)]
        quiet: bool,
    },
    /// Run the projection this repository's vissue.toml declares: fold each
    /// board's inbox into its source, apply its claims file, rewrite its
    /// mirror. A source not on this machine is reported and skipped.
    Project {
        /// Compare each mirror's stamp against its source instead of
        /// writing. Exits 0 when every reachable mirror is fresh, 1 when
        /// one is stale.
        #[arg(long)]
        check: bool,
    },
    /// Merge three versions of one issues.org by heading: git's merge
    /// driver. Notes, ballots, tags and properties that commute merge on
    /// their own; a field both sides changed keeps ours and is written on
    /// the heading as a merge-conflict note. A side that does not parse
    /// leaves git's ordinary conflict. `--install` registers the driver
    /// in the repository you stand in.
    MergeDriver {
        /// The common ancestor (git's %O).
        base: Option<PathBuf>,
        /// Ours (%A); the merge is written here.
        ours: Option<PathBuf>,
        /// Theirs (%B).
        theirs: Option<PathBuf>,
        /// The file's path in the tree (%P); its directory names the project.
        path: Option<String>,
        /// Register the driver in this repository's git config and
        /// .gitattributes instead of merging.
        #[arg(long)]
        install: bool,
    },
    /// Write a read-only projection of one or more projects to a file.
    Mirror {
        /// Project to include; repeat for several. Omit for every project.
        #[arg(short = 'p', short_alias = 'P', long = "project")]
        projects: Vec<String>,
        /// Destination file; `-` writes to standard output.
        #[arg(short, long, required_unless_present = "check")]
        out: Option<String>,
        /// Compare an existing mirror's stamp against the tracker instead of
        /// writing. Exits 0 when fresh, 1 when stale.
        #[arg(long, conflicts_with = "out")]
        check: Option<PathBuf>,
        /// org or markdown
        #[arg(short, long, default_value = "org")]
        format: String,
        /// Include only this state
        #[arg(short, long)]
        state: Option<String>,
    },
    /// Change events with a sequence above --since.
    Events {
        /// Only events newer than this sequence
        #[arg(long, default_value_t = 0)]
        since: u64,
        /// Maximum events returned
        #[arg(short = 'n', long, default_value_t = 50)]
        limit: usize,
    },
    /// Append a manual event, waking pollers without editing an issue.
    Ping {
        /// A line recorded with the event
        #[arg(long)]
        detail: Option<String>,
    },
    /// Block until the generation passes --last, or until an issue is terminal.
    /// Exits 2 on timeout.
    Wait {
        /// The generation already seen; returns once the counter passes it
        #[arg(long, default_value_t = 0)]
        last: u64,
        /// Issue to watch when --until-terminal is set
        #[arg(long)]
        id: Option<String>,
        /// Block until the issue is DONE or CANCELLED
        #[arg(long)]
        until_terminal: bool,
        /// How often to look, in milliseconds
        #[arg(long, default_value_t = 200)]
        poll_ms: u64,
        /// Give up after this many milliseconds; exit 2
        #[arg(long, default_value_t = 10_000)]
        timeout_ms: u64,
    },
    /// Print the current generation counter.
    Gen,
    /// List the projects found under the layout prefix.
    Projects {
        /// Emit a JSON array instead of one name per line
        #[arg(long)]
        json: bool,
    },
    /// This binary's own surface as JSON: every subcommand, its aliases, and its
    /// long flags. Hidden; the schema checks read it.
    #[command(hide = true)]
    Surface,
    /// Print the resolved binary, root, and prefix.
    Identity,
    /// Own the per-user Unix control socket.
    ///
    /// Unix only. On Windows this command exits 1.
    Serve(ServeArgs),
    /// Interactive board over ready, list, claims, agenda, and search.
    ///
    /// First paint reads the files. Unless `--offline`, the board then
    /// attaches to `vissue serve` (starting it when the socket is free).
    /// A root or prefix mismatch stays on the files and does not mutate
    /// the wrong vault. On Windows, omit `--offline` to get a Unix-only
    /// error; `--offline` still runs.
    Tui {
        /// Never attach, never spawn serve; CatalogService plus generation poll.
        #[arg(long)]
        offline: bool,
        /// Control socket path. Falls back to VISSUE_CONTROL_SOCKET, then
        /// $XDG_RUNTIME_DIR/vissue/control.sock, then ~/.vissue/run/control.sock.
        #[arg(short = 's', long)]
        socket: Option<PathBuf>,
    },
    /// Task board. Default execs `vissue-hud`. Home is the project list.
    ///
    /// `--rofi` is the seat dmenu picker: Return opens the heading in
    /// `$EDITOR`, Alt+c claims, Alt+n notes.
    Hud {
        /// ready, list (all), claims, stale, or new. Used by `--rofi`.
        #[arg(long, default_value = "ready")]
        mode: String,
        /// Never attach, never spawn serve.
        #[arg(long)]
        offline: bool,
        /// Stay on the terminal.
        #[arg(long)]
        foreground: bool,
        /// Show or hide a running board, or dismiss a live rofi picker.
        #[arg(long, group = "summon")]
        toggle: bool,
        /// Show a running board.
        #[arg(long, group = "summon")]
        show: bool,
        /// Hide a running board, or dismiss a live rofi picker.
        #[arg(long, group = "summon")]
        hide: bool,
        /// Write a user-local .desktop launcher and Sway overlay include.
        #[arg(long)]
        install_desktop: bool,
        /// Use the iced board. Default when `--rofi` is absent.
        #[arg(long)]
        iced: bool,
        /// Use the rofi picker instead of the iced board.
        #[arg(long)]
        rofi: bool,
        /// Control socket path. Falls back to VISSUE_CONTROL_SOCKET, then
        /// $XDG_RUNTIME_DIR/vissue/control.sock, then ~/.vissue/run/control.sock.
        #[arg(short = 's', long)]
        socket: Option<PathBuf>,
    },
    /// Write a shell completion script to stdout.
    ///
    /// Generated from this binary's own argument definitions, so it cannot
    /// drift from the commands it completes.
    Completions {
        /// Shell to generate for
        #[arg(value_enum)]
        shell: CompletionShell,
    },
    /// Write the roff manual page to stdout.
    Man,
    /// Print the HUD key catalog, or check a keys.toml overlay.
    ///
    /// Defaults live in code. `~/.config/vissue/keys.toml` or `VISSUE_KEYS`
    /// overlays diffs. A bad file keeps defaults and `--check` exits 1.
    Keys {
        /// Load the overlay and exit 1 on conflict.
        #[arg(long)]
        check: bool,
        /// Print taken chords.
        #[arg(long)]
        occupancy: bool,
    },
    /// Graph bottlenecks over open blockers: CPM critical path, Brandes
    /// betweenness centrality, and Tarjan articulation points.
    Bottlenecks {
        /// Only this project; every visible project when omitted
        #[arg(short = 'p', short_alias = 'P', long)]
        project: Option<String>,
        /// Machine-readable JSON report
        #[arg(long)]
        json: bool,
    },
    /// Wave and resource-conflict execution plan over open issues.
    Schedule {
        /// Only this project; every visible project when omitted
        #[arg(short = 'p', short_alias = 'P', long)]
        project: Option<String>,
        /// Maximum concurrent worker shards per wave
        #[arg(short = 'w', long, default_value_t = 4)]
        workers: usize,
        /// Do not group `:PARENT:` subtrees into shared shards
        #[arg(long)]
        no_group_subtrees: bool,
        /// Policy for issues without `:FILES:` or `:TARGET:` scopes
        #[arg(long, value_enum, default_value_t = UnscopedArg::Warn)]
        unscoped: UnscopedArg,
        /// Do not fence pending work against active claims or STARTED issues
        #[arg(long)]
        no_fence_active: bool,
        /// Machine-readable JSON schedule
        #[arg(long)]
        json: bool,
    },
    /// Kanban and Little's Law flow metrics: cycle/lead time quantiles,
    /// rolling throughput, and WIP aging.
    Metrics {
        /// Only this project; every visible project when omitted
        #[arg(short = 'p', short_alias = 'P', long)]
        project: Option<String>,
        /// Lookback window in days for throughput and completion quantiles
        #[arg(long, default_value_t = 30)]
        window: u32,
        /// Machine-readable JSON report
        #[arg(long)]
        json: bool,
    },
    /// Composable boolean query DSL over issues (AND/OR/NOT, parentheses,
    /// state:, priority:, tag:, project:, claimed:, blocked:, has:, age:).
    Query {
        /// Boolean query expression
        expr: String,
        /// Narrow to one project before evaluating
        #[arg(short = 'p', short_alias = 'P', long)]
        project: Option<String>,
        /// Cap the number of matching rows
        #[arg(long)]
        limit: Option<usize>,
        /// Machine-readable JSON array of matching issue rows
        #[arg(long)]
        json: bool,
    },
    /// Initialize an in-repo tracker under `.ljos/tickets` (or `--dir`) with
    /// append-only per-issue ledger mode and optional age encryption recipients.
    Init {
        /// Project name inside the tracker (defaults to git repo or directory name)
        #[arg(short = 'p', short_alias = 'P', long)]
        project: Option<String>,
        /// Explicit tracker directory path (defaults to `<repo>/.ljos/tickets`)
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Enroll an `age1...` public recipient (repeatable)
        #[arg(long = "recipient", value_name = "AGE_PUBKEY")]
        recipients: Vec<String>,
        /// Default encryption scope name (defaults to `default`)
        #[arg(long)]
        scope: Option<String>,
        /// Register a named route in `$VISSUE_CONFIG` / `~/.config/vissue/config.toml`
        #[arg(long)]
        register: bool,
        /// Do not auto-generate a local age identity key when none exists
        #[arg(long)]
        no_keygen: bool,
        /// Overwrite an existing `vissue.toml`
        #[arg(long)]
        force: bool,
        /// Machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// Convert an existing plaintext issue into a selectively encrypted ticket.
    Seal {
        /// Issue id to encrypt
        id: String,
        /// Encryption scope name (defaults to `[encryption].default_scope`)
        #[arg(long)]
        scope: Option<String>,
    },
    /// Convert an encrypted ticket back into a plaintext org heading.
    Unseal {
        /// Issue id to decrypt into plaintext
        id: String,
        /// Also remove any attached encrypted secrets (by default secrets stay encrypted)
        #[arg(long)]
        drop_secrets: bool,
    },
    /// Manage append-only encrypted secrets and age encryption keys.
    Secret(SecretArgs),
}

/// Flags and verbs under `vissue secret`.
#[derive(Args)]
struct SecretArgs {
    #[command(subcommand)]
    action: SecretAction,
}

#[derive(Subcommand)]
enum SecretAction {
    /// Generate a local X25519 age identity (mode 0600) and optionally enroll it.
    Keygen {
        /// Destination key file (defaults to `~/.config/vissue/age.key`)
        #[arg(long)]
        out: Option<PathBuf>,
        /// Overwrite an existing key file
        #[arg(long)]
        force: bool,
        /// Enroll the generated public key in the active tracker's scope
        #[arg(long)]
        enroll: bool,
        /// Encryption scope name when `--enroll` is set
        #[arg(long, default_value = "default")]
        scope: String,
        /// Machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// Append an immutable encrypted secret chunk to an issue (public-key only).
    Add {
        /// Issue id (plaintext or encrypted)
        id: String,
        /// Logical secret label (e.g. `api-token`, `db-url`, `tls-cert`)
        label: String,
        /// Inline secret string
        #[arg(long, conflicts_with_all = ["file", "stdin"])]
        value: Option<String>,
        /// Read secret bytes from a file (`-` reads stdin)
        #[arg(long, conflicts_with_all = ["value", "stdin"])]
        file: Option<String>,
        /// Read secret bytes from standard input
        #[arg(long, conflicts_with_all = ["value", "file"])]
        stdin: bool,
        /// Encryption scope name (defaults to `[encryption].default_scope`)
        #[arg(long)]
        scope: Option<String>,
        /// MIME content type
        #[arg(long)]
        content_type: Option<String>,
        /// Machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// List secret metadata attached to an issue (never prints secret values).
    List {
        /// Issue id
        id: String,
        /// Include superseded and revoked historical entries
        #[arg(long)]
        all: bool,
        /// Machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// Decrypt and output one attached secret by label.
    Get {
        /// Issue id
        id: String,
        /// Secret label
        label: String,
        /// Write raw decrypted bytes to a file (mode 0600 on Unix) instead of stdout
        #[arg(long)]
        out: Option<PathBuf>,
        /// Emit raw bytes without a trailing newline
        #[arg(long)]
        raw: bool,
    },
    /// Append a signed revocation record for a secret label or record id.
    Revoke {
        /// Issue id
        id: String,
        /// Secret label or logical record id to revoke
        target: String,
        /// Optional revocation reason
        #[arg(long)]
        reason: Option<String>,
        /// Machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// Re-encrypt sealed chunks to the current recipient set (after key rotation).
    Rekey {
        /// Issue id to rekey (omit with `--all`)
        #[arg(required_unless_present = "all")]
        id: Option<String>,
        /// Rekey every sealed issue across all projects
        #[arg(long)]
        all: bool,
        /// Target encryption scope (defaults to each issue's existing scope)
        #[arg(long)]
        scope: Option<String>,
        /// Report what would be rekeyed without modifying files
        #[arg(long)]
        dry_run: bool,
        /// Machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// Compact an issue's sealed history into minimal live chunks (explicit GC).
    Compact {
        /// Issue id to compact
        id: String,
        /// Drop revoked and superseded secret versions during compaction
        #[arg(long)]
        drop_revoked: bool,
        /// Machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// Verify envelope structure, chunk size bounds, domain binding, and SHA-256 integrity.
    Verify {
        /// Issue id to verify (omit with `--all` or `--project`)
        #[arg(required_unless_present_any = ["all", "project"])]
        id: Option<String>,
        /// Verify every sealed issue in this project
        #[arg(short = 'p', short_alias = 'P', long, conflicts_with = "all")]
        project: Option<String>,
        /// Verify every sealed issue across all projects
        #[arg(long)]
        all: bool,
        /// Machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
}

/// Flags and verbs under `vissue serve`.
#[derive(Args)]
struct ServeArgs {
    /// Detach after the socket accepts. The child is placed in its own
    /// process group (not a new session) and can still receive SIGHUP from
    /// the parent terminal.
    #[arg(short = 'd', long)]
    detach: bool,
    /// Hidden supervisor flag for the detached child. Alias: --no-detach.
    #[arg(long, hide = true, alias = "no-detach")]
    foreground: bool,
    /// Control socket path. Falls back to VISSUE_CONTROL_SOCKET, then
    /// $XDG_RUNTIME_DIR/vissue/control.sock, then ~/.vissue/run/control.sock.
    #[arg(short = 's', long, global = true)]
    socket: Option<PathBuf>,
    #[command(subcommand)]
    action: Option<ServeAction>,
}

#[derive(Subcommand)]
enum ServeAction {
    /// Signal the owner (SIGTERM, then SIGKILL) and wait.
    Stop,
    /// Stop, then start detached.
    Restart,
    /// Print a live/pid/socket snapshot. Exit 0 if live, 1 otherwise.
    Status {
        /// Machine-readable object
        #[arg(long)]
        json: bool,
    },
}

/// Shells `completions` can emit for.
#[derive(Copy, Clone, PartialEq, Eq, ValueEnum)]
enum CompletionShell {
    Bash,
    Elvish,
    Fish,
    Powershell,
    Zsh,
}

/// Policy for scheduling open issues without declared `:FILES:` or `:TARGET:` scopes.
#[derive(Copy, Clone, PartialEq, Eq, ValueEnum)]
enum UnscopedArg {
    Warn,
    Serialize,
    #[value(name = "project-lock")]
    ProjectLock,
}

impl From<UnscopedArg> for vissue_core::schedule::UnscopedMode {
    fn from(arg: UnscopedArg) -> Self {
        match arg {
            UnscopedArg::Warn => Self::Warn,
            UnscopedArg::Serialize => Self::Serialize,
            UnscopedArg::ProjectLock => Self::ProjectLock,
        }
    }
}

/// Parsing is allocation-bound, and this is the whole change: a third of a
/// tracker read is malloc and free over the small strings a heading is made
/// of, and the system allocator is the slowest way to serve them.
#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() {
    if let Err(e) = run() {
        if is_broken_pipe(&e) {
            // Skip destructors. A flush of the stdio buffer while the reader
            // is already gone panics, and that panic is an exit 101 from a
            // closed pipe.
            std::process::exit(0);
        }
        eprintln!("vissue: {}", vissue_core::error::chain_line(&e));
        std::process::exit(1);
    }
}

/// git's merge driver for issues.org, or its registration with `install`.
fn merge_driver(
    base: Option<&std::path::Path>,
    ours: Option<&std::path::Path>,
    theirs: Option<&std::path::Path>,
    path: Option<&str>,
    install: bool,
) -> Result<()> {
    if install {
        let exe = std::env::current_exe().context("merge-driver: locate this binary")?;
        let driver = format!("{} merge-driver %O %A %B %P", exe.display());
        for (key, value) in [
            ("merge.vissue.name", "vissue: merge issues.org by heading"),
            ("merge.vissue.driver", driver.as_str()),
        ] {
            let ok = std::process::Command::new("git")
                .args(["config", "--local", key, value])
                .status()
                .context("merge-driver: run git config")?
                .success();
            if !ok {
                bail!(
                    "merge-driver: git config {key} failed; run this inside the tracker's repository"
                );
            }
        }
        let top = std::process::Command::new("git")
            .args(["rev-parse", "--show-toplevel"])
            .output()
            .context("merge-driver: find the repository top")?;
        let top = PathBuf::from(String::from_utf8_lossy(&top.stdout).trim());
        let attrs = top.join(".gitattributes");
        // The board, and the per-issue files `migrate-ledger` writes.
        add_lines(
            &attrs,
            &["issues.org merge=vissue", "**/issues/*.org merge=vissue"],
        )?;
        // The event log, its generation counter and the lock files are this
        // clone's own: two clones number their events independently, so
        // committing them conflicts on every concurrent write.
        let ignore = top.join(".gitignore");
        add_lines(&ignore, &[".vault-events.*", "*.lock"])?;
        // An ignore line does not untrack a file git already holds, and a
        // tracker committed before this ran holds them all. Only the names
        // vissue writes are given, since `*.lock` would take a Cargo.lock too.
        let untracked = std::process::Command::new("git")
            .arg("-C")
            .arg(&top)
            .args([
                "rm",
                "--cached",
                "--ignore-unmatch",
                "--",
                ":(glob)**/.vault-events.*",
                ":(glob)**/issues.org.lock",
                ":(glob)**/issues/*.org.lock",
                ":(glob)**/issues.org.turn.lock",
                ":(glob)**/issues/*.org.turn.lock",
                ":(glob)**/targets.org.lock",
                ":(glob)**/targets.org.turn.lock",
            ])
            .status()
            .is_ok_and(|s| s.success());
        if !untracked {
            eprintln!(
                "merge-driver: warning: the event log and locks may still be tracked; run git rm --cached on them before committing"
            );
        }
        emitln!(
            "merge-driver: registered as {driver}; {} names issues.org and issues/*.org, {} keeps the event log and locks out of git; commit both so every clone merges the same way",
            attrs.display(),
            ignore.display()
        );
        return Ok(());
    }
    let (Some(base), Some(ours), Some(theirs)) = (base, ours, theirs) else {
        bail!("merge-driver: pass BASE OURS THEIRS [PATH], as git's %O %A %B %P");
    };
    let read = |p: &std::path::Path| {
        std::fs::read_to_string(p).with_context(|| format!("read {}", p.display()))
    };
    let project = path
        .and_then(|p| std::path::Path::new(p).parent())
        .and_then(|d| d.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("issues")
        .to_string();
    let ours_text = read(ours)?;
    let ledger = vissue_core::ledger::is_ledger_text(&ours_text);
    let merged = if ledger {
        vissue_core::ledger::merge_file(&read(base)?, &ours_text, &read(theirs)?)
    } else {
        vissue_core::merge::merge_tracker(&project, &read(base)?, &ours_text, &read(theirs)?)
    };
    match merged {
        Ok(m) => {
            if ledger && ledger_glued_or_marked(&m.text) {
                eprintln!(
                    "vissue merge: refusing a ledger that glues a drawer or carries conflict markers"
                );
                std::process::exit(1);
            }
            std::fs::write(ours, &m.text).with_context(|| format!("write {}", ours.display()))?;
            if m.conflicts > 0 {
                eprintln!(
                    "vissue merge: {} clash(es) in {} kept ours and written as merge-conflict notes",
                    m.conflicts,
                    path.unwrap_or("issues.org")
                );
            }
            Ok(())
        }
        Err(e) => {
            let line = vissue_core::error::chain_line(&anyhow::Error::from(e));
            if ledger {
                eprintln!("vissue merge: {line}");
                std::process::exit(1);
            }
            eprintln!("vissue merge: {line}; leaving git's text conflict");
            let _ = std::process::Command::new("git")
                .args(["merge-file", "-L", "ours", "-L", "base", "-L", "theirs"])
                .arg(ours)
                .arg(base)
                .arg(theirs)
                .status();
            std::process::exit(1);
        }
    }
}

/// A per-issue ledger must not leave the merge with a drawer closer glued to
/// the next drawer name, or with git conflict markers. Either form fails to
/// fold, and `vote --json` then reads no ballots.
fn ledger_glued_or_marked(text: &str) -> bool {
    text.lines().any(|line| {
        let line = line.trim_end();
        line.contains(":END::")
            || line.starts_with("<<<<<<< ")
            || line.starts_with(">>>>>>> ")
            || line == "======="
    })
}

/// Append each missing line to a git control file such as `.gitattributes`.
fn add_lines(path: &std::path::Path, lines: &[&str]) -> Result<()> {
    let held = std::fs::read_to_string(path).unwrap_or_default();
    let mut text = held.clone();
    for line in lines {
        if text.lines().any(|l| l.trim() == *line) {
            continue;
        }
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(line);
        text.push('\n');
    }
    if text != held {
        std::fs::write(path, text).with_context(|| format!("write {}", path.display()))?;
    }
    Ok(())
}

fn build_router(cli: &Cli) -> Result<Router> {
    let in_repo = cli.in_repo || vissue_core::config::env_in_repo();
    let default =
        Layout::resolve_with_in_repo(cli.root.as_deref(), cli.prefix.as_deref(), in_repo)?;
    let routed = if cli.no_route || in_repo {
        Router::unrouted(default.clone())
    } else {
        Router::load(default.clone())?
    };
    Ok(routed)
}

/// File one child per option a voter still leads with when the settle did
/// not reach one position, skipping the unique plurality and any child
/// already filed for that option.
fn file_dissent(
    router: &Router,
    layout: &Layout,
    id: &str,
    outcome: &vissue_core::consensus::Outcome,
    asked: bool,
) -> Result<()> {
    // A read, a gate and a JSON dump write nothing: a push check that asks
    // whether an issue settles must not file tickets.
    if !asked {
        return Ok(());
    }
    let claims = vissue_core::consensus::dissent_claims(outcome);
    if claims.is_empty() {
        return Ok(());
    }
    let recs = vissue_core::catalog::load_recs(layout)?;
    let Some(parent) = recs.iter().find(|rec| rec.heading.id == id) else {
        return Ok(());
    };
    let kids = vissue_core::catalog::children_from(&recs, id)?;
    for (option, agents) in claims {
        let title = format!("Dissent holds {option}");
        if kids.iter().any(|hit| hit.title == title) {
            eprintln!("{id}: dissent {option} already filed");
            continue;
        }
        let verb = if agents.len() == 1 { "holds" } else { "hold" };
        let body = format!(
            "The settle of {id} did not reach one position. {} still {verb} {option}. Work this claim. The mean is not a stop.",
            agents.join(", ")
        );
        let text = create_routed(
            router,
            &parent.project,
            &title,
            CreateOpts {
                parent: Some(id),
                issue_type: Some("task"),
                priority: Some('B'),
                tags: Some("dissent"),
                body: Some(&body),
                ..CreateOpts::default()
            },
        )?;
        eprintln!("{text}");
    }
    Ok(())
}

fn create_routed(
    router: &Router,
    project: &str,
    title: &str,
    opts: CreateOpts<'_>,
) -> Result<String> {
    let pref = router.route(project);
    // A create mints an id into a file; a guessed root without a tracker is
    // a checkout, and a ticket written there is lost to every other seat.
    pref.layout.require_tracker_to_create()?;
    // Paths rather than ids: the mint reads them under the lock it writes
    // under, so a twin create in another root cannot slip between.
    let twins = router.extra_id_paths_for(&pref.dir);
    let opts = CreateOpts {
        extra_id_paths: &twins,
        ..opts
    };
    Ok(ops::create(&pref.layout, &pref.dir, title, opts)?)
}

/// Emit a read's answer as JSON from the catalog service, the computation the
/// control socket answers from, or as the text report.
///
/// # Errors
///
/// Returns whatever producing the chosen shape returns, or a write error.
fn emit_shape<T, S, E, F>(
    json: bool,
    structured: impl FnOnce() -> std::result::Result<T, E>,
    text: impl FnOnce() -> std::result::Result<S, F>,
) -> Result<()>
where
    T: serde::Serialize,
    S: std::fmt::Display,
    E: Into<anyhow::Error>,
    F: Into<anyhow::Error>,
{
    // Generic over both error types because the two halves come from different layers:
    // the structured answer through this binary's own helpers, the report straight out
    // of the core, which has its own error type.
    if json {
        let value = structured().map_err(Into::into)?;
        emitln!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        emit!("{}", text().map_err(Into::into)?);
    }
    Ok(())
}

fn with_catalog<T>(
    layout: &Layout,
    f: impl FnOnce(&vissue_core::catalog::CatalogService<'_>) -> vissue_core::Result<T>,
) -> Result<T> {
    let recs = vissue_core::catalog::load_recs(layout)?;
    let svc = vissue_core::catalog::CatalogService::from_recs(&recs);
    Ok(f(&svc)?)
}

fn layout_for_id(router: &Router, id: &str) -> Result<Layout> {
    Ok(router.find_by_id(id)?.layout)
}

/// The layout that holds `id`, or the default when the id is unknown.
///
/// An unknown id still goes through `target::apply`, so a bad field is
/// reported before not-found, as on the socket.
fn layout_for_target(router: &Router, layout: Layout, id: Option<&str>) -> Result<Layout> {
    let Some(id) = id else {
        return Ok(layout);
    };
    match layout_for_id(router, id) {
        Ok(found) => Ok(found),
        Err(err)
            if matches!(
                err.downcast_ref::<Error>(),
                Some(Error::IssueNotFound { .. })
            ) =>
        {
            Ok(layout)
        }
        Err(err) => Err(err),
    }
}

/// Where a `reject` should put its successor.
struct RejectDest {
    layout: Layout,
    project: Option<String>,
    extra_id_paths: Vec<PathBuf>,
}

/// `--to` names an existing heading, so its own layout wins. Otherwise the
/// create project is routed, which is what keeps a bounce onto a routed name
/// off the source root.
fn reject_destination(
    router: &Router,
    src: &Layout,
    to: Option<&str>,
    project: Option<&str>,
) -> Result<RejectDest> {
    if let Some(to) = to {
        return Ok(RejectDest {
            layout: layout_for_id(router, to)?,
            project: project.map(str::to_string),
            extra_id_paths: Vec::new(),
        });
    }
    let Some(project) = project else {
        return Ok(RejectDest {
            layout: src.clone(),
            project: None,
            extra_id_paths: Vec::new(),
        });
    };
    let pref = router.route(project);
    let extra_id_paths = router.extra_id_paths_for(&pref.dir);
    Ok(RejectDest {
        layout: pref.layout,
        project: Some(pref.dir),
        extra_id_paths,
    })
}

/// Block until the corpus generation moves, or with `--until-terminal` until
/// one issue reaches a terminal state; both report through the exit status.
fn run_wait(
    router: &Router,
    layout: &Layout,
    last: u64,
    id: Option<String>,
    until_terminal: bool,
    poll_ms: u64,
    timeout_ms: u64,
) -> Result<()> {
    if until_terminal {
        let Some(id) = id else {
            bail!("--until-terminal requires --id");
        };
        let found = layout_for_id(router, &id)?;
        match events::wait_until_terminal(&found, &id, poll_ms, timeout_ms)? {
            events::TerminalWait::Done { generation } => {
                emitln!("DONE {generation}");
            }
            events::TerminalWait::Cancelled { generation } => {
                emitln!("CANCELLED {generation}");
            }
            events::TerminalWait::Timeout { generation, state } => {
                emitln!("TIMEOUT {state} {generation}");
                std::process::exit(2);
            }
        }
    } else {
        let generation = events::wait_generation(layout, last, poll_ms, timeout_ms)?;
        emitln!("{generation}");
        if generation <= last {
            // Unchanged: a polling script tells timeout from progress by
            // the exit status rather than by parsing the number.
            std::process::exit(2);
        }
    }
    Ok(())
}

/// Render a mirror of the corpus, or with `--check` report through the exit
/// status whether one on disk is current.
fn run_mirror(
    layout: &Layout,
    projects: &[String],
    out: Option<String>,
    check: Option<PathBuf>,
    format: &str,
    state: Option<String>,
) -> Result<()> {
    if let Some(path) = check {
        let verdict = mirror::check(layout, &path, projects)?;
        emit!("{}", verdict.report);
        if !verdict.fresh {
            // A stale mirror is a normal answer, not a failure to run,
            // so it reports on stdout and signals through the status.
            std::process::exit(1);
        }
        return Ok(());
    }
    let out = out.expect("clap requires --out unless --check is given");
    let text = mirror::render(layout, projects, Format::parse(format)?, state.as_deref())?;
    if out == "-" {
        emit!("{text}");
    } else {
        let path = PathBuf::from(&out);
        store::replace_file_atomically(&path, &text)?;
        emitln!("wrote {}", path.display());
    }
    Ok(())
}

/// What the HUD subcommand was asked for: rofi or the iced window, and the
/// window flags, which rofi consumes.
struct HudRequest {
    mode: String,
    offline: bool,
    foreground: bool,
    toggle: bool,
    show: bool,
    hide: bool,
    install_desktop: bool,
    iced: bool,
    rofi: bool,
    socket: Option<PathBuf>,
}

fn run_hud(layout: Layout, request: HudRequest) -> Result<()> {
    let HudRequest {
        mode,
        offline,
        foreground,
        toggle,
        show,
        hide,
        install_desktop,
        iced,
        rofi,
        socket,
    } = request;
    let use_rofi = rofi && !iced;
    if use_rofi {
        let _ = (toggle, show, hide, offline, foreground, socket);
        let mode = rofi::Mode::parse(&mode)?;
        rofi::run(rofi::RofiOpts::from_env(layout, mode)?)?;
    } else {
        if !offline && cfg!(not(unix)) {
            bail!("vissue hud is Unix-only");
        }
        exec_hud(ExecHud {
            layout,
            socket,
            install_desktop,
            offline,
            foreground,
            toggle,
            show,
            hide,
        })?;
    }
    Ok(())
}

/// What this binary is, where it reads, and every project it can route to.
///
/// Printed in both a labelled and a `key=value` form because a person and a script read
/// the same output.
fn run_identity(router: &Router, layout: &Layout) -> Result<()> {
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "vissue".into());
    emitln!("vissue {}", env!("CARGO_PKG_VERSION"));
    emitln!("protocol: {}", vissue_core::org::PROTOCOL_VERSION);
    emitln!("binary: {exe}");
    emitln!("root:   {}", layout.root().display());
    emitln!("prefix: {}", layout.prefix());
    emitln!("root={}", layout.root().display());
    emitln!("prefix={}", layout.prefix());
    if router.is_routed() {
        for pref in router.visible_projects()? {
            if pref.key == pref.dir
                && pref.layout.root() == layout.root()
                && pref.layout.prefix() == layout.prefix()
            {
                continue;
            }
            emitln!(
                "route: {} -> {} {} {}",
                pref.key,
                pref.layout.root().display(),
                pref.layout.prefix(),
                pref.dir
            );
        }
    }
    Ok(())
}

/// A digest of the corpus: the whole report, one combined hash, or JSON.
fn run_digest(layout: &Layout, projects: &[String], json: bool, quiet: bool) -> Result<()> {
    let digest = vissue_core::digest::corpus_digest(layout, projects)?;
    if json {
        emitln!("{}", serde_json::to_string_pretty(&digest.to_json())?);
    } else if quiet {
        emitln!("{}", digest.combined);
    } else {
        emit!("{}", digest.render());
    }
    Ok(())
}

/// One issue, as a report, as its own org text, or as JSON.
///
/// Three shapes rather than the usual two, because the org form is the file's own text
/// and is what a person pastes back into a vault.
fn run_show(router: &Router, id: &str, json: bool, org: bool, secrets: bool) -> Result<()> {
    let found = match layout_for_id(router, id) {
        Ok(found) => found,
        Err(err) => {
            // A projected issue can be in a mirror or awaiting its first fold.
            let missing = matches!(
                err.downcast_ref::<Error>(),
                Some(Error::IssueNotFound { .. })
            );
            let root = router.default_layout().root().to_path_buf();
            let projected = if missing {
                projection::find_in_mirrors(&root, id)
            } else {
                None
            };
            let Some((board, text)) = projected else {
                return Err(err);
            };
            if json {
                emitln!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "id": id,
                        "title": projection::projected_title(&text),
                        "projected": true,
                        "project": board.project,
                        "source": board.source,
                        "mirror": board.mirror,
                        "inbox": board.inbox,
                        "org": text,
                    }))?
                );
            } else if org {
                if let Some(label) = vissue_core::catalog::secret_warning(id, &text) {
                    eprintln!("{label}");
                }
                emit!("{text}");
                eprintln!("{}", projection::projected_note(&board));
            } else {
                emit!("{text}");
                emitln!("{}", projection::projected_note(&board));
            }
            return Ok(());
        }
    };
    if json {
        let mut val = serde_json::to_value(agent::show_json(&found, id)?)?;
        if secrets {
            let (_h, board, project) = store::find_by_id(&found, id)?
                .ok_or_else(|| Error::IssueNotFound { id: id.to_string() })?;
            let mut rows = Vec::new();
            if let Some(fold) = sealed::load_sealed_ticket(&board, &project, id)? {
                if !fold.decrypted {
                    bail!(
                        "cannot decrypt secrets for {id} (scope={}): no matching age identity available",
                        fold.scope
                    );
                }
                for sec in fold.secrets.into_iter().filter(|s| !s.revoked) {
                    let mut entry = serde_json::json!({
                        "label": sec.label,
                        "record_id": sec.record_id,
                        "ts_ms": sec.ts_ms,
                        "author": sec.author,
                        "scope": sec.scope,
                        "content_type": sec.content_type,
                        "bytes": sec.bytes,
                        "sha256": sec.sha256,
                    });
                    match String::from_utf8(sec.value) {
                        Ok(text) => entry["text"] = serde_json::Value::String(text),
                        Err(e) => {
                            use base64::Engine as _;
                            entry["data_base64"] = serde_json::Value::String(
                                base64::engine::general_purpose::STANDARD.encode(e.into_bytes()),
                            );
                        }
                    }
                    rows.push(entry);
                }
            }
            if let Some(obj) = val.as_object_mut() {
                obj.insert("secrets".into(), serde_json::Value::Array(rows));
            }
        }
        emitln!("{}", serde_json::to_string_pretty(&val)?);
    } else if org {
        emit!("{}", agent::org_text(&found, id)?);
    } else {
        emit!("{}", report::show_with_secrets(&found, id, secrets)?);
    }
    Ok(())
}

/// The projection the repository at the default layout's root declares.
/// Under `--check` a stale mirror exits 1 without writing anything.
fn run_project(router: &Router, layout: &Layout, check: bool) -> Result<()> {
    let outcome = projection::project(router, layout.root(), check)?;
    for line in &outcome.lines {
        emitln!("{line}");
    }
    if outcome.skipped > 0 {
        emitln!(
            "{} board(s) have no source on this seat; run `vissue project` where they do",
            outcome.skipped
        );
    }
    if check {
        if outcome.stale > 0 {
            std::process::exit(1);
        }
    } else if !outcome.touched.is_empty() {
        emitln!(
            "commit and push: {}",
            paths_line(&outcome.touched, layout.root())
        );
    }
    Ok(())
}

/// Paths as one space-separated line, relative to `root` where they are
/// under it.
fn paths_line(paths: &[PathBuf], root: &std::path::Path) -> String {
    paths
        .iter()
        .map(|p| {
            p.strip_prefix(root)
                .unwrap_or(p)
                .to_string_lossy()
                .into_owned()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Every project this process can see, one per line or as a JSON array.
fn run_projects(router: &Router, json: bool) -> Result<()> {
    let visible = router.visible_projects()?;
    if json {
        let names: Vec<&str> = visible.iter().map(|p| p.key.as_str()).collect();
        emitln!("{}", serde_json::to_string_pretty(&names)?);
    } else {
        for project in visible {
            emitln!("{}", project.key);
        }
    }
    Ok(())
}

/// The keymap: check an overlay, list what each chord is taken by, or print the table.
///
/// Three answers from one subcommand, and `--check` exits non-zero on a bad overlay
/// rather than printing one, which is what a shell hook wants.
fn run_keys(check: bool, occupancy: bool) -> Result<()> {
    let map = vissue_core::keys::KeyMap::load();
    if check {
        if let Some(err) = map.overlay_error {
            eprintln!("error: {err}");
            std::process::exit(1);
        }
        emitln!("ok");
    } else if occupancy {
        for (chord, id) in map.occupancy() {
            emitln!("{chord}\t{id}");
        }
    } else {
        if let Some(err) = &map.overlay_error {
            eprintln!("error: {err}");
        }
        if let Some(leader) = map.leader {
            emitln!("leader {leader}");
        }
        for line in map.table_lines() {
            emitln!("{line}");
        }
    }
    Ok(())
}

/// Whether a verb touches the tracker; the two that describe the program run
/// from anywhere.
fn reads_the_corpus(command: &Command) -> bool {
    match command {
        Command::Completions { .. }
        | Command::Man
        | Command::MergeDriver { .. }
        | Command::Init { .. } => false,
        Command::Secret(SecretArgs {
            action: SecretAction::Keygen { enroll: false, .. },
        }) => false,
        // Sealing and checking a satchel read a directory somebody was handed.
        // The whole point of a satchel is that it opens where there is no
        // tracker, so requiring one to check it would refuse the receiver.
        Command::Satchel { out, .. } => out.is_some(),
        _ => true,
    }
}

/// The gate's verdict on one issue's settle: settled with its quorum met.
/// Past `deadline` with the quorum short, the vote has lapsed and the process
/// exits 3 after noting it.
fn gate_verdict(
    layout: &Layout,
    id: &str,
    outcome: &vissue_core::consensus::Outcome,
    gate: bool,
    quorum: Option<usize>,
    deadline: Option<chrono::DateTime<chrono::FixedOffset>>,
) -> Result<bool> {
    let cast = outcome.agents.len();
    if !gate || quorum_met(id, cast, quorum) {
        return Ok(outcome.settled());
    }
    if let (Some(n), Some(due)) = (quorum, deadline)
        && chrono::Utc::now() > due
    {
        quorum_timed_out(layout, id, cast, n, &due.to_rfc3339())?;
        std::process::exit(3);
    }
    Ok(false)
}

/// Note once on the issue that its vote lapsed short of a quorum, and say so
/// on stderr. A second gate run past the deadline adds no second note.
fn quorum_timed_out(layout: &Layout, id: &str, cast: usize, n: usize, due: &str) -> Result<()> {
    let line = quorum_timeout_note(cast, n, due);
    eprintln!("{id}: {line}");
    let recs = vissue_core::catalog::load_recs(layout)?;
    let noted = recs.iter().any(|rec| {
        rec.heading.id == id
            && rec.heading.logbook.iter().any(|e| {
                e.note
                    .as_deref()
                    .is_some_and(|t| t.contains("quorum timed out"))
            })
    });
    if !noted {
        vissue_core::ops::note(layout, id, &line)?;
    }
    Ok(())
}

/// The note a lapsed quorum leaves.
fn quorum_timeout_note(cast: usize, n: usize, due: &str) -> String {
    format!("quorum timed out: {cast} of {n} ballots by {due}; nothing was decided")
}

/// Whether `cast` ballots meet the gate's quorum, saying on stderr when not.
fn quorum_met(id: &str, cast: usize, quorum: Option<usize>) -> bool {
    match quorum {
        Some(n) if cast < n => {
            eprintln!("{id}: {cast} of {n} ballots needed for a quorum");
            false
        }
        _ => true,
    }
}

const EXCERPT_LINES_MAX: u64 = 10_000;
const EXCERPT_CHARS_MAX: u64 = 1_000_000;

/// Most rows `list`, `ready`, `search`, `related`, `events`, and `query` return.
const ROW_LIMIT_MAX: usize = 10_000;

fn enforce_row_limit(name: &str, value: usize) {
    if (1..=ROW_LIMIT_MAX).contains(&value) {
        return;
    }
    eprintln!("{name} accepts an integer from 1 to {ROW_LIMIT_MAX}");
    std::process::exit(2);
}

fn excerpt_limits_for_body(
    lines: Option<&str>,
    chars: Option<&str>,
) -> vissue_core::catalog::ExcerptLimits {
    resolve_excerpt_limits(lines, chars, true)
}

fn excerpt_limits_for_recall(
    lines: Option<&str>,
    chars: Option<&str>,
    excerpts: bool,
) -> vissue_core::catalog::ExcerptLimits {
    let limits = resolve_excerpt_limits(lines, chars, excerpts);
    if !excerpts && (lines.is_some() || chars.is_some()) {
        refuse_excerpt_flags(lines.is_some(), chars.is_some());
    }
    limits
}

fn resolve_excerpt_limits(
    lines: Option<&str>,
    chars: Option<&str>,
    read_env: bool,
) -> vissue_core::catalog::ExcerptLimits {
    vissue_core::catalog::ExcerptLimits {
        lines: one_excerpt_cap(
            lines,
            read_env,
            "--lines",
            "VISSUE_EXCERPT_LINES",
            vissue_core::catalog::ExcerptLimits::default().lines,
            EXCERPT_LINES_MAX,
        ),
        chars: one_excerpt_cap(
            chars,
            read_env,
            "--chars",
            "VISSUE_EXCERPT_CHARS",
            vissue_core::catalog::ExcerptLimits::default().chars,
            EXCERPT_CHARS_MAX,
        ),
    }
}

fn one_excerpt_cap(
    flag: Option<&str>,
    read_env: bool,
    flag_name: &str,
    env_name: &str,
    default: usize,
    max: u64,
) -> usize {
    if let Some(raw) = flag {
        return parse_excerpt_cap(raw, flag_name, max);
    }
    if !read_env {
        return default;
    }
    match std::env::var_os(env_name) {
        None => default,
        Some(raw) => {
            let Some(text) = raw.to_str() else {
                refuse_excerpt_cap(env_name, max);
            };
            if text.is_empty() {
                refuse_excerpt_cap(env_name, max);
            }
            parse_excerpt_cap(text, env_name, max)
        }
    }
}

fn parse_excerpt_cap(raw: &str, name: &str, max: u64) -> usize {
    let text = raw.trim();
    let digits = text.strip_prefix('+').unwrap_or(text);
    if !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
        && let Ok(value) = digits.parse::<u64>()
        && (1..=max).contains(&value)
    {
        return value as usize;
    }
    refuse_excerpt_cap(name, max)
}

fn refuse_excerpt_cap(name: &str, max: u64) -> ! {
    eprintln!("{name} accepts an integer from 1 to {max}");
    std::process::exit(2);
}

fn refuse_excerpt_flags(has_lines: bool, has_chars: bool) -> ! {
    let line = if has_lines && has_chars {
        "--lines and --chars apply only with --excerpts"
    } else if has_lines {
        "--lines applies only with --excerpts"
    } else {
        "--chars applies only with --excerpts"
    };
    eprintln!("{line}");
    std::process::exit(2);
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    // git runs the merge driver in any repository, tracker or not.
    if let Command::MergeDriver {
        base,
        ours,
        theirs,
        path,
        install,
    } = &cli.command
    {
        return merge_driver(
            base.as_deref(),
            ours.as_deref(),
            theirs.as_deref(),
            path.as_deref(),
            *install,
        );
    }
    if let Command::Init {
        project,
        dir,
        recipients,
        scope,
        register,
        no_keygen,
        force,
        json,
    } = &cli.command
    {
        return run_init(
            project.as_deref(),
            dir.as_deref(),
            recipients,
            scope.as_deref(),
            *register,
            *no_keygen,
            *force,
            *json,
        );
    }
    if let Command::Secret(SecretArgs {
        action:
            SecretAction::Keygen {
                out,
                force,
                enroll: false,
                scope: _,
                json,
            },
    }) = &cli.command
    {
        let (path, pubkey) = sealed::generate_identity(out.as_deref(), *force)?;
        if *json {
            emitln!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "identity_path": path,
                    "public_key": pubkey,
                    "enrolled": false,
                }))?
            );
        } else {
            emitln!("identity: {}", path.display());
            emitln!("recipient: {pubkey}");
        }
        return Ok(());
    }
    let router = build_router(&cli)?;
    // With no routed layouts the guessed default must be a tracker: "none"
    // from a directory that holds none is a wrong answer.
    if reads_the_corpus(&cli.command) && router.unique_layouts().len() == 1 {
        router.default_layout().require_tracker()?;
    }
    let layout = router.default_layout().clone();
    let whole = if cli.root.is_some() {
        Whole::Named
    } else {
        Whole::Routed
    };

    match cli.command {
        Command::Create {
            title,
            project,
            priority,
            issue_type,
            deadline,
            scheduled,
            tags,
            parent,
            id,
            quiet,
            body,
            body_file,
            encrypt,
            scope,
            files,
            effort,
        } => {
            layout.require_tracker_to_create()?;
            let project = router.choose_project(project.as_deref())?;
            let body_text = match (body, body_file) {
                (Some(b), _) => Some(b),
                (None, Some(path)) => Some(read_body_file(&path)?),
                (None, None) => None,
            };
            let out = create_routed(
                &router,
                &project,
                &title,
                CreateOpts {
                    priority,
                    issue_type: issue_type.as_deref(),
                    deadline: deadline.as_deref(),
                    scheduled: scheduled.as_deref(),
                    tags: tags.as_deref(),
                    parent: parent.as_deref(),
                    quiet,
                    body: body_text.as_deref(),
                    id: id.as_deref(),
                    encrypt,
                    scope: scope.as_deref(),
                    files: &files,
                    effort: effort.as_deref(),
                    ..Default::default()
                },
            )?;
            // Quiet stdout stays the id, which callers parse. The project
            // still has to be visible, so it goes to stderr there and leads
            // the report otherwise.
            if quiet {
                eprintln!("project: {project}");
            } else {
                emitln!("project: {project}");
            }
            emit!("{out}");
        }
        Command::Q {
            title,
            project,
            issue_type,
            parent,
            encrypt,
            scope,
        } => {
            layout.require_tracker_to_create()?;
            let project = router.choose_project(project.as_deref())?;
            let out = create_routed(
                &router,
                &project,
                &title,
                CreateOpts {
                    issue_type: issue_type.as_deref(),
                    parent: parent.as_deref(),
                    quiet: true,
                    encrypt,
                    scope: scope.as_deref(),
                    ..Default::default()
                },
            )?;
            eprintln!("project: {project}");
            emit!("{out}");
        }
        Command::List {
            project,
            state,
            json,
            filter,
        } => {
            print_rows(
                &router,
                project.as_deref(),
                state.as_deref(),
                false,
                &filter,
                json,
            )?;
        }
        Command::Show {
            id,
            all,
            json,
            org,
            secrets,
        } => {
            if all {
                for one in router.unique_layouts() {
                    emit!("{}", report::show_all(one)?);
                }
            } else {
                let id = id.ok_or_else(|| anyhow::anyhow!("show needs an id or --all"))?;
                run_show(&router, &id, json, org, secrets)?;
            }
        }
        Command::Update {
            id,
            state,
            priority,
            block,
            unblock,
            weight,
            edge,
            tag,
            untag,
            if_state,
            if_gen,
            files,
            effort,
        } => {
            if weight.is_some() && block.is_none() && edge.is_none() {
                anyhow::bail!("--weight requires --block or --edge");
            }
            let weighting = ops::Weighting {
                weight,
                edge: edge.as_deref(),
            };
            ops::validate_update_weighting(block.as_deref(), unblock.as_deref(), weighting)?;
            let found = layout_for_id(&router, &id)?;
            if !tag.is_empty() || !untag.is_empty() {
                let changed = ops::retag(&found, &id, &tag, &untag)?;
                emit!(
                    "{id}: {}\n",
                    if changed.is_empty() {
                        "tags unchanged".to_string()
                    } else {
                        changed.join(", ")
                    }
                );
                if state.is_none()
                    && priority.is_none()
                    && block.is_none()
                    && unblock.is_none()
                    && weight.is_none()
                    && files.is_none()
                    && effort.is_none()
                {
                    return Ok(());
                }
            }
            let outcome = ops::update_with_opts(
                &found,
                &id,
                ops::UpdateOpts {
                    state: state.as_deref(),
                    priority,
                    block: block.as_deref(),
                    unblock: unblock.as_deref(),
                    pred: UpdatePred {
                        if_state: if_state.as_deref(),
                        if_gen,
                    },
                    weighting,
                    files: files.as_deref(),
                    effort: effort.as_deref(),
                },
            )?;
            emit!("{}", outcome.report);
            for hint in outcome.hints {
                eprintln!("[hint] {hint}");
            }
        }
        Command::Resolve { id, state } => {
            let found = layout_for_id(&router, &id)?;
            emit!("{}", ops::resolve_terminal(&found, &id, &state)?)
        }
        Command::Reject {
            id,
            to,
            project,
            title,
            reason,
        } => {
            let found = layout_for_id(&router, &id)?;
            let dst = reject_destination(&router, &found, to.as_deref(), project.as_deref())?;
            emit!(
                "{}",
                ops::reject(
                    &found,
                    &id,
                    RejectOpts {
                        to: to.as_deref(),
                        project: dst.project.as_deref(),
                        title: title.as_deref(),
                        reason: reason.as_deref(),
                        dst_layout: Some(&dst.layout),
                        dst_extra_id_paths: &dst.extra_id_paths,
                    },
                )?
            )
        }
        Command::Ready {
            project,
            json,
            filter,
        } => {
            print_rows(&router, project.as_deref(), None, true, &filter, json)?;
        }
        Command::Claim { id, force } => {
            let found = layout_for_id(&router, &id)?;
            emit!("{}", agent::claim(&found, &id, force)?)
        }
        Command::Release {
            holder,
            older_than,
            dry_run,
            why,
        } => emit!(
            "{}",
            whole.report(&router, |layout| Ok(ops::release_holder(
                layout,
                &holder,
                older_than,
                why.as_deref(),
                dry_run
            )?))?
        ),
        Command::Deed { id, add, remove } => {
            let found = layout_for_id(&router, &id)?;
            emit!("{}", ops::deed(&found, &id, &add, &remove)?)
        }
        Command::Target {
            id,
            repo,
            branch,
            mode,
            lease,
            quorum,
            landers,
            checks,
            owned,
            fork,
            mirrors,
            add,
            remove,
            from,
            to,
            land_target,
            org,
        } => {
            let found = layout_for_target(&router, layout, id.as_deref())?;
            emit!(
                "{}",
                vissue_core::target::apply(
                    &found,
                    &vissue_core::target::TargetEdit {
                        issue: id,
                        repo,
                        branch,
                        mode,
                        lease,
                        quorum,
                        landers,
                        checks,
                        owned,
                        fork,
                        mirrors,
                        add,
                        remove,
                        from,
                        to,
                        land_target,
                        org,
                    },
                )?
            );
        }
        Command::Recall {
            id,
            depth,
            deeds_only,
            excerpts,
            lines,
            chars,
            json,
        } => {
            let limits = excerpt_limits_for_recall(lines.as_deref(), chars.as_deref(), excerpts);
            let found = layout_for_id(&router, &id)?;
            if deeds_only {
                emit!("{}", report::recall_deeds(&found, &id, depth)?);
            } else {
                emit_shape(
                    json,
                    || with_catalog(&found, |svc| svc.recall_with(&id, depth, excerpts, limits)),
                    || report::recall_with(&found, &id, depth, excerpts, limits),
                )?;
            }
        }
        Command::Consensus {
            id,
            children,
            gate,
            quorum,
            deadline,
            json,
            trust,
            susceptibility_of,
            file_dissent: file,
        } => {
            let deadline = deadline
                .as_deref()
                .map(|raw| {
                    chrono::DateTime::parse_from_rfc3339(raw.trim())
                        .map_err(|e| anyhow::anyhow!("--deadline {raw:?} is not RFC 3339: {e}"))
                })
                .transpose()?;
            let found = layout_for_id(&router, &id)?;
            let rows = match trust.as_deref() {
                Some(raw) => vissue_core::consensus::trust_rows(raw)?,
                None => Vec::new(),
            };
            let anchors = match susceptibility_of.as_deref() {
                Some(raw) => vissue_core::consensus::anchor_rows(raw)?,
                None => Vec::new(),
            };
            if children && (!rows.is_empty() || !anchors.is_empty()) {
                bail!(
                    "--trust and --susceptibility-of apply to one issue's ballots; drop --children"
                );
            }
            // The report prints either way. A gate that swallowed the reason it
            // failed would send a reader back to run the command again without
            // it, which is what `mirror --check` already avoids.
            let settled = if children {
                let roll = vissue_core::consensus::of_plan(&found, &id)?;
                emit_shape(
                    json,
                    || vissue_core::Result::Ok(roll.clone()),
                    || report::plan_consensus(&found, &id),
                )?;
                roll.settled()
            } else {
                let outcome =
                    vissue_core::consensus::of_issue_anchored(&found, &id, &rows, &anchors)?;
                emit_shape(
                    json,
                    || vissue_core::Result::Ok(outcome.clone()),
                    || report::consensus_anchored(&found, &id, &rows, &anchors),
                )?;
                file_dissent(&router, &found, &id, &outcome, file)?;
                gate_verdict(&found, &id, &outcome, gate, quorum, deadline)?
            };
            if gate && !settled {
                std::process::exit(1);
            }
        }
        Command::Vote {
            id,
            choice,
            json,
            used,
            confidence,
            rev,
            withdraw,
        } => {
            let found = layout_for_id(&router, &id)?;
            if withdraw {
                let who = vissue_core::config::identity(&found);
                emit!("{}", ops::withdraw(&found, &id, &who)?)
            } else if json {
                // Same trim and refusal as a cast: padding is not a different
                // revision, and a blank or a control character is an error.
                let want = ops::clean_rev(rev.as_deref())?;
                let rows: Vec<serde_json::Value> = ops::ballots(&found, &id)?
                    .iter()
                    .filter(|b| {
                        want.as_deref()
                            .is_none_or(|want| b.rev.as_deref() == Some(want))
                    })
                    .map(|b| {
                        serde_json::json!({
                            "agent": b.agent,
                            "choice": b.choice,
                            "stamp": b.stamp,
                            "used": b.used,
                            "confidence": b.confidence,
                            "rev": b.rev,
                        })
                    })
                    .collect();
                emitln!("{}", serde_json::to_string_pretty(&rows)?)
            } else {
                let who = vissue_core::config::identity(&found);
                let confidence = confidence.map(|p| p.to_string());
                emit!(
                    "{}",
                    ops::vote_with(
                        &found,
                        &id,
                        choice.as_deref(),
                        &who,
                        used.as_deref(),
                        confidence.as_deref(),
                        rev.as_deref(),
                    )?
                )
            }
        }
        Command::Append {
            id,
            words,
            text,
            file,
        } => {
            let text = text.or_else(|| (!words.is_empty()).then(|| words.join(" ")));
            let body = match (text, file) {
                (Some(t), None) => t,
                (None, Some(path)) => read_body_file(&path)?,
                (None, None) => bail!("pass --text or --file (`-` reads stdin)"),
                (Some(_), Some(_)) => unreachable!("clap rejects both"),
            };
            let found = layout_for_id(&router, &id)?;
            emit!("{}", ops::append_body(&found, &id, &body)?)
        }
        Command::MigrateLedger {
            project,
            dry_run,
            freeze_shows,
        } => emit!(
            "{}",
            migrate_routed(
                &router,
                whole,
                project.as_deref(),
                dry_run,
                freeze_shows.as_deref()
            )?
        ),
        Command::Note { id, text } => {
            let found = layout_for_id(&router, &id)?;
            emit!("{}", ops::note(&found, &id, &text.join(" "))?)
        }
        Command::Claims { by, project, json } => {
            emit!(
                "{}",
                claims_routed(&router, by.as_deref(), project.as_deref(), json)?
            )
        }
        Command::Fold { file, project } => {
            let project = ops::resolve_project(&layout, project.as_deref())?;
            let pref = router.route(&project);
            emit!("{}", ops::fold(&pref.layout, &file, &pref.dir)?)
        }
        Command::Agenda {
            days,
            project,
            json,
        } => run_agenda(&router, &layout, days, project.as_deref(), json)?,
        Command::Hygiene { stale_days } => emit!("{}", hygiene_routed(&router, stale_days)?),
        Command::Whoami => emitln!("{}", vissue_core::config::identity(&layout)),
        Command::WaitingOn { id } => {
            let found = layout_for_id(&router, &id)?;
            emit!("{}", agent::waiting_on(&found, &id)?)
        }
        Command::BodyExcerpt {
            id,
            lines,
            chars,
            json,
        } => {
            let limits = excerpt_limits_for_body(lines.as_deref(), chars.as_deref());
            let found = layout_for_id(&router, &id)?;
            emit_shape(
                json,
                || with_catalog(&found, |svc| svc.excerpt_with(&id, limits)),
                || agent::body_excerpt_with(&found, &id, limits),
            )?;
        }
        Command::Find { prop } => {
            emit!("{}", find_routed(&router, &prop)?);
        }
        Command::Search {
            query,
            limit,
            json,
            project,
        } => run_search(&router, &query, limit, project.as_deref(), json)?,
        Command::Children { id, json } => {
            let found = layout_for_id(&router, &id)?;
            emit_shape(
                json,
                || with_catalog(&found, |svc| svc.children(&id)),
                || report::children(&found, &id),
            )?;
        }
        Command::Ancestors { id, depth, json } => {
            let found = layout_for_id(&router, &id)?;
            emit_shape(
                json,
                || with_catalog(&found, |svc| svc.ancestors(&id, depth)),
                || report::ancestors(&found, &id, depth),
            )?;
        }
        Command::Impact { id, depth, json } => {
            let found = layout_for_id(&router, &id)?;
            emit_shape(
                json,
                || with_catalog(&found, |svc| svc.impact(&id, depth)),
                || report::impact(&found, &id, depth),
            )?;
        }
        Command::Related {
            id,
            depth,
            limit,
            format,
        } => {
            enforce_row_limit("--limit", limit);
            let found = layout_for_id(&router, &id)?;
            emit!("{}", report::related(&found, &id, depth, limit, &format)?)
        }
        Command::Stale { days, project } => {
            emit!("{}", stale_routed(&router, days, project.as_deref())?)
        }
        Command::Count {
            project,
            state,
            ready,
        } => emit!(
            "{}",
            count_routed(&router, project.as_deref(), state.as_deref(), ready)?
        ),
        Command::Export { project } => emit!("{}", export_routed(&router, project.as_deref())?),
        Command::Tree { id, format, json } => {
            let found = layout_for_id(&router, &id)?;
            emit_shape(
                json,
                || with_catalog(&found, |svc| svc.tree(&id)),
                || report::tree(&found, &id, &format),
            )?;
        }
        Command::Cycles => emit!("{}", cycles_routed(&router)?),
        Command::Graph { project } => emit!("{}", graph_routed(&router, project.as_deref())?),
        Command::Satchel {
            out,
            project,
            issue,
            seal,
            verify,
        } => {
            let report = match (out, seal, verify) {
                (Some(dest), _, _) => satchel::pack(
                    &layout,
                    &satchel::Slice {
                        projects: project,
                        issues: issue,
                    },
                    &dest,
                )?,
                (None, Some(dir), _) => satchel::seal(&dir)?,
                (None, None, Some(dir)) => satchel::verify(&dir)?,
                (None, None, None) => {
                    return Err(anyhow::anyhow!(
                        "satchel needs --out to pack, --seal to close, or --verify to check"
                    ));
                }
            };
            emit!("{}", report.render())
        }
        Command::Refile { id, to } => {
            let found = layout_for_id(&router, &id)?;
            let dest = router.route(&to);
            emit!("{}", ops::refile_to(&found, &id, &dest.layout, &dest.dir)?)
        }
        Command::Backlinks { id, json } => emit_shape(
            json,
            || backlinks_rows(&router, &id),
            || backlinks_text(&router, &id),
        )?,
        Command::Roadmap { project } => {
            emit!("{}", roadmap_routed(&router, project.as_deref())?)
        }
        Command::Check => {
            let (text, errors) = check_routed(&router)?;
            emit!("{}", text);
            if errors > 0 {
                bail!("{errors} validation error(s)");
            }
        }
        Command::Normalize { project, dry_run } => {
            emit!(
                "{}",
                normalize_routed(&router, whole, project.as_deref(), dry_run)?
            )
        }
        Command::Digest {
            projects,
            json,
            quiet,
        } => {
            run_digest(&layout, &projects, json, quiet)?;
        }
        Command::Mirror {
            projects,
            out,
            check,
            format,
            state,
        } => {
            run_mirror(&layout, &projects, out, check, &format, state)?;
        }
        Command::Project { check } => {
            run_project(&router, &layout, check)?;
        }
        Command::Events { since, limit } => {
            enforce_row_limit("--limit", limit);
            emit!("{}", events::since_report(&layout, since, limit)?)
        }
        Command::Ping { detail } => {
            emit!("{}", events::ping_report(&layout, detail.as_deref())?)
        }
        Command::Wait {
            last,
            id,
            until_terminal,
            poll_ms,
            timeout_ms,
        } => {
            run_wait(
                &router,
                &layout,
                last,
                id,
                until_terminal,
                poll_ms,
                timeout_ms,
            )?;
        }
        Command::Gen => emitln!("{}", events::generation(&layout)),
        Command::Projects { json } => {
            run_projects(&router, json)?;
        }
        Command::Surface => {
            let mut cmd = Cli::command();
            cmd.build();
            let verbs: Vec<serde_json::Value> = cmd
                .get_subcommands()
                .map(|sub| {
                    let flags: Vec<&str> = sub
                        .get_arguments()
                        .filter_map(clap::Arg::get_long)
                        .collect();
                    serde_json::json!({
                        "name": sub.get_name(),
                        "hidden": sub.is_hide_set(),
                        "aliases": sub.get_all_aliases().collect::<Vec<_>>(),
                        "flags": flags,
                    })
                })
                .collect();
            emitln!("{}", serde_json::to_string_pretty(&verbs)?);
        }
        Command::Completions { shell } => {
            let mut cmd = Cli::command();
            let name = cmd.get_name().to_string();
            let mut buffer: Vec<u8> = Vec::new();
            match shell {
                CompletionShell::Bash => {
                    clap_complete::generate(clap_complete::Shell::Bash, &mut cmd, name, &mut buffer)
                }
                CompletionShell::Elvish => clap_complete::generate(
                    clap_complete::Shell::Elvish,
                    &mut cmd,
                    name,
                    &mut buffer,
                ),
                CompletionShell::Fish => {
                    clap_complete::generate(clap_complete::Shell::Fish, &mut cmd, name, &mut buffer)
                }
                CompletionShell::Powershell => clap_complete::generate(
                    clap_complete::Shell::PowerShell,
                    &mut cmd,
                    name,
                    &mut buffer,
                ),
                CompletionShell::Zsh => {
                    clap_complete::generate(clap_complete::Shell::Zsh, &mut cmd, name, &mut buffer)
                }
            }
            emit!(
                "{}",
                strip_hidden_serve_flags(&String::from_utf8_lossy(&buffer))
            );
        }
        Command::Keys { check, occupancy } => {
            run_keys(check, occupancy)?;
        }
        Command::Bottlenecks { project, json } => {
            run_bottlenecks(&router, project.as_deref(), json)?;
        }
        Command::Schedule {
            project,
            workers,
            no_group_subtrees,
            unscoped,
            no_fence_active,
            json,
        } => {
            run_schedule(
                &router,
                project.as_deref(),
                workers,
                !no_group_subtrees,
                unscoped.into(),
                !no_fence_active,
                json,
            )?;
        }
        Command::Metrics {
            project,
            window,
            json,
        } => {
            run_metrics(&router, project.as_deref(), window, json)?;
        }
        Command::Query {
            expr,
            project,
            limit,
            json,
        } => {
            run_query(&router, &expr, project.as_deref(), limit, json)?;
        }
        // Answered before the router is built.
        Command::Init { .. } => {}
        Command::Seal { id, scope } => {
            let found = layout_for_id(&router, &id)?;
            emit!("{}", sealed::seal_issue(&found, &id, scope.as_deref())?);
        }
        Command::Unseal { id, drop_secrets } => {
            let found = layout_for_id(&router, &id)?;
            emit!("{}", sealed::unseal_issue(&found, &id, drop_secrets)?);
        }
        Command::Secret(args) => {
            run_secret(&router, whole, &layout, args.action)?;
        }
        // Answered before the router is built; git runs it anywhere.
        Command::MergeDriver { .. } => {}
        Command::Man => {
            emit!("{}", render_man_page()?);
        }
        Command::Identity => {
            run_identity(&router, &layout)?;
        }
        Command::Serve(args) => {
            let socket = args
                .socket
                .unwrap_or_else(vissue_control::default_socket_path);
            let cfg = vissue_serve::ServeConfig {
                layout,
                socket,
                exe: None,
            };
            let action = match args.action {
                Some(ServeAction::Stop) => vissue_serve::Action::Stop,
                Some(ServeAction::Restart) => vissue_serve::Action::Restart,
                Some(ServeAction::Status { json }) => vissue_serve::Action::Status { json },
                None if args.foreground => vissue_serve::Action::Foreground,
                None if args.detach => vissue_serve::Action::Detach,
                None => vissue_serve::Action::Foreground,
            };
            let code = vissue_serve::invoke(action, &cfg)?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Command::Tui { offline, socket } => {
            if !offline && cfg!(not(unix)) {
                bail!("vissue tui is Unix-only");
            }
            let socket = socket.unwrap_or_else(vissue_control::default_socket_path);
            let agent = vissue_core::config::identity(&layout);
            vissue_tui::run(vissue_tui::RunOpts {
                layout,
                socket,
                offline,
                agent,
            })?;
        }
        Command::Hud {
            mode,
            offline,
            foreground,
            toggle,
            show,
            hide,
            install_desktop,
            iced,
            rofi,
            socket,
        } => {
            run_hud(
                layout,
                HudRequest {
                    mode,
                    offline,
                    foreground,
                    toggle,
                    show,
                    hide,
                    install_desktop,
                    iced,
                    rofi,
                    socket,
                },
            )?;
        }
    }
    // Flush here rather than at exit, so a full disk or a closed pipe reaches
    // the caller as a status instead of being dropped on the way out.
    std::io::stdout().flush()?;
    Ok(())
}

fn render_man_page() -> Result<String> {
    let mut buffer: Vec<u8> = Vec::new();
    clap_mangen::Man::new(Cli::command())
        .render(&mut buffer)
        .context("render the manual page")?;
    let mut page = trim_man_trailing_space(&String::from_utf8_lossy(&buffer));
    if !page.ends_with('\n') {
        page.push('\n');
    }
    page.push_str(EXCERPT_MAN);
    Ok(page)
}

/// `--lines`, `--chars`, and their defaults. clap_mangen lists subcommands
/// without their flags, and the committed page is `vissue man` byte for byte.
const EXCERPT_MAN: &str = r".SH EXCERPT SIZE
.TP
\fB\-\-lines\fR \fI<N>\fR
Most heading lines to keep for \fBbody\-excerpt\fR and \fBrecall \-\-excerpts\fR. Default 40, or \fBVISSUE_EXCERPT_LINES\fR. An integer from 1 to 10000. \fBrecall\fR accepts it only with \fB\-\-excerpts\fR
.TP
\fB\-\-chars\fR \fI<N>\fR
Most characters of those lines for \fBbody\-excerpt\fR and \fBrecall \-\-excerpts\fR. Counted as Unicode scalar values. Default 4000, or \fBVISSUE_EXCERPT_CHARS\fR. An integer from 1 to 1000000
.TP
\fBVISSUE_EXCERPT_LINES\fR
Line cap for \fBbody\-excerpt\fR and \fBrecall \-\-excerpts\fR. \fB\-\-lines\fR wins. An integer from 1 to 10000; unset means 40
.TP
\fBVISSUE_EXCERPT_CHARS\fR
Character cap for \fBbody\-excerpt\fR and \fBrecall \-\-excerpts\fR. \fB\-\-chars\fR wins. An integer from 1 to 1000000; unset means 4000
";

/// clap_mangen pads `.TH` with a trailing space. prek trailing-whitespace
/// rejects that, so strip per-line padding from the generated page.
fn trim_man_trailing_space(page: &str) -> String {
    let mut out = String::with_capacity(page.len());
    for line in page.lines() {
        out.push_str(line.trim_end());
        out.push('\n');
    }
    if page.ends_with('\n') || page.is_empty() {
        out
    } else {
        out.pop();
        out
    }
}

/// clap_complete still emits `hide = true` flags. Drop the supervisor
/// `--foreground` / `--no-detach` tokens so tab-complete does not advertise them.
fn strip_hidden_serve_flags(script: &str) -> String {
    let mut out = String::with_capacity(script.len());
    for line in script.lines() {
        if line_is_hidden_serve_flag(line) {
            continue;
        }
        let cleaned = line
            .replace(" --foreground", "")
            .replace("--foreground ", "")
            .replace(" --no-detach", "")
            .replace("--no-detach ", "");
        out.push_str(&cleaned);
        out.push('\n');
    }
    if script.ends_with('\n') || script.is_empty() {
        out
    } else {
        out.pop();
        out
    }
}

fn line_is_hidden_serve_flag(line: &str) -> bool {
    let trimmed = line.trim();
    let names_flag = trimmed.contains("--foreground")
        || trimmed.contains("--no-detach")
        || trimmed.contains("-l foreground")
        || trimmed.contains("-l no-detach");
    if !names_flag {
        return false;
    }
    // Keep multi-option `opts=` lines; strip the token there instead.
    !trimmed.contains("opts=")
}

/// Args forwarded to `vissue-hud`. The launcher never cargo-builds.
struct ExecHud {
    layout: Layout,
    socket: Option<PathBuf>,
    offline: bool,
    foreground: bool,
    toggle: bool,
    show: bool,
    hide: bool,
    install_desktop: bool,
}

const HUD_BIN_ENV: &str = "VISSUE_HUD_BIN";

fn resolve_hud_bin() -> Option<PathBuf> {
    if let Ok(raw) = std::env::var(HUD_BIN_ENV) {
        let t = raw.trim();
        if !t.is_empty() {
            return Some(PathBuf::from(t));
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("vissue-hud");
        if sibling.is_file() {
            return Some(sibling);
        }
        #[cfg(windows)]
        {
            let exe = dir.join("vissue-hud.exe");
            if exe.is_file() {
                return Some(exe);
            }
        }
    }
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join("vissue-hud");
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let exe = dir.join("vissue-hud.exe");
            if exe.is_file() {
                return Some(exe);
            }
        }
    }
    None
}

fn exec_hud(opts: ExecHud) -> Result<()> {
    let Some(bin) = resolve_hud_bin().filter(|p| p.is_file()) else {
        eprintln!("vissue-hud is not installed. Install it with:\n  cargo install vissue-hud");
        std::process::exit(127);
    };
    let mut cmd = std::process::Command::new(&bin);
    cmd.arg("--root")
        .arg(opts.layout.root())
        .arg("--prefix")
        .arg(opts.layout.prefix());
    if let Some(socket) = opts.socket {
        cmd.arg("--socket").arg(socket);
    }
    if opts.offline {
        cmd.arg("--offline");
    }
    if opts.foreground {
        cmd.arg("--foreground");
    }
    if opts.toggle {
        cmd.arg("--toggle");
    } else if opts.show {
        cmd.arg("--show");
    } else if opts.hide {
        cmd.arg("--hide");
    }
    if opts.install_desktop {
        cmd.arg("--install-desktop");
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = cmd.exec();
        bail!("exec {}: {err}", bin.display());
    }
    #[cfg(not(unix))]
    {
        let status = cmd
            .status()
            .with_context(|| format!("spawn {}", bin.display()))?;
        if let Some(code) = status.code() {
            std::process::exit(code);
        }
        bail!("{} exited without a status", bin.display());
    }
}

/// Narrowing for `list` and `ready`, applied after the frontier is worked out
/// over the whole corpus, so a blocker outside the filter still blocks.
#[derive(clap::Args, Debug, Clone, Default)]
struct RowFilter {
    /// Only issues nobody holds a claim on
    #[arg(long, conflicts_with = "claimed_by")]
    unclaimed: bool,
    /// Only issues this identity holds a claim on
    #[arg(long, value_name = "WHO")]
    claimed_by: Option<String>,
    /// Only direct children of this issue (`:PARENT:`)
    #[arg(long, value_name = "ID")]
    parent: Option<String>,
    /// Only issues carrying this tag on the heading; repeat to require several
    #[arg(long = "tag", value_name = "TAG")]
    tags: Vec<String>,
    /// Print at most this many rows, after sorting
    #[arg(long, value_name = "N")]
    limit: Option<usize>,
}

impl RowFilter {
    fn is_set(&self) -> bool {
        self.unclaimed
            || self.claimed_by.is_some()
            || self.parent.is_some()
            || !self.tags.is_empty()
            || self.limit.is_some()
    }

    fn keep(
        &self,
        row: &vissue_core::views::IssueRow,
        rec: Option<&vissue_core::views::IssueRec>,
    ) -> bool {
        if self.unclaimed && row.claimed_by.is_some() {
            return false;
        }
        if let Some(who) = &self.claimed_by
            && row.claimed_by.as_deref() != Some(who.as_str())
        {
            return false;
        }
        if let Some(parent) = &self.parent
            && row.parent.as_deref() != Some(parent.as_str())
        {
            return false;
        }
        if !self.tags.is_empty() {
            let Some(rec) = rec else { return false };
            let held = &rec.heading.org_tags;
            if !self
                .tags
                .iter()
                .all(|want| held.iter().any(|t| t.eq_ignore_ascii_case(want)))
            {
                return false;
            }
        }
        true
    }
}

/// Print `list` or `ready`: through the filter when one is set, else the
/// plain text or JSON rows as before.
fn print_rows(
    router: &Router,
    project: Option<&str>,
    state: Option<&str>,
    ready_only: bool,
    filter: &RowFilter,
    json: bool,
) -> Result<()> {
    if let Some(n) = filter.limit {
        enforce_row_limit("--limit", n);
    }
    if filter.is_set() {
        emit!(
            "{}",
            filtered_routed(router, project, state, ready_only, filter, json)?
        );
    } else if json {
        emitln!(
            "{}",
            serde_json::to_string_pretty(&issues_json_routed(router, project, state, ready_only)?)?
        );
    } else {
        emit!("{}", list_routed(router, project, state, ready_only)?);
    }
    Ok(())
}

/// `list` or `ready` through a [`RowFilter`]: the same rows and the same text
/// or JSON shape, narrowed and capped.
fn collect_filtered_rows(
    svc: &vissue_core::catalog::CatalogService<'_>,
    dir: &str,
    state: Option<&str>,
    ready_only: bool,
    filter: &RowFilter,
    json: bool,
    rows: &mut Vec<(vissue_core::views::IssueRow, String)>,
) -> Result<()> {
    let query = vissue_core::views::ListQuery {
        project: Some(dir.to_string()),
        state: state.map(str::to_string),
        ready: ready_only,
        ..vissue_core::views::ListQuery::default()
    };
    for row in svc.issues_rows(query)? {
        if filter.keep(&row, svc.record_by_id(&row.id)) {
            let line = if json {
                String::new()
            } else {
                report::format_rows_in_service(svc, std::slice::from_ref(&row))
            };
            rows.push((row, line));
        }
    }
    Ok(())
}

fn filtered_routed(
    router: &Router,
    project: Option<&str>,
    state: Option<&str>,
    ready_only: bool,
    filter: &RowFilter,
    json: bool,
) -> Result<String> {
    let mut rows: Vec<(vissue_core::views::IssueRow, String)> = Vec::new();
    if let Some(p) = project {
        let pref = router.route(p);
        let recs = if !ready_only && !json {
            vissue_core::catalog::load_recs_for_project(&pref.layout, &pref.dir)?
        } else {
            vissue_core::catalog::load_recs(&pref.layout)?
        };
        let by_id = vissue_core::catalog::index_by_id(&recs);
        let svc = vissue_core::catalog::CatalogService::from_recs_indexed(&recs, &by_id);
        collect_filtered_rows(&svc, &pref.dir, state, ready_only, filter, json, &mut rows)?;
    } else {
        for_each_visible_service(router, |svc, dir| {
            collect_filtered_rows(svc, dir, state, ready_only, filter, json, &mut rows)
        })?;
        // Each project comes back in priority order; a cap across several
        // has to take the most urgent first, not the first project's.
        rows.sort_by(|a, b| a.0.priority.cmp(&b.0.priority));
    }
    if let Some(n) = filter.limit {
        rows.truncate(n);
    }
    if json {
        let only: Vec<&vissue_core::views::IssueRow> = rows.iter().map(|(row, _)| row).collect();
        return Ok(format!("{}\n", serde_json::to_string_pretty(&only)?));
    }
    Ok(rows.into_iter().map(|(_, line)| line).collect())
}

fn list_routed(
    router: &Router,
    project: Option<&str>,
    state: Option<&str>,
    ready_only: bool,
) -> Result<String> {
    if let Some(p) = project {
        let pref = router.route(p);
        return if ready_only {
            Ok(report::ready(&pref.layout, Some(&pref.dir))?)
        } else {
            Ok(report::list(&pref.layout, Some(&pref.dir), state, false)?)
        };
    }
    let mut out = String::new();
    for_each_visible_service(router, |svc, dir| {
        let chunk = if ready_only {
            report::ready_in_service(svc, Some(dir))?
        } else {
            report::list_in_service(svc, Some(dir), state, false)?
        };
        out.push_str(&chunk);
        Ok(())
    })?;
    Ok(out)
}

/// Load all visible issue records across routed projects (or one routed project).
fn collect_visible_recs(
    router: &Router,
    project: Option<&str>,
) -> Result<Vec<vissue_core::views::IssueRec>> {
    if let Some(p) = project {
        let pref = router.route(p);
        return Ok(vissue_core::catalog::load_recs_for_project(
            &pref.layout,
            &pref.dir,
        )?);
    }
    let mut out = Vec::new();
    let mut seen_ids = std::collections::HashSet::new();
    for_each_visible_in(router, |recs, dir| {
        for rec in recs {
            if rec.project.eq_ignore_ascii_case(dir) && seen_ids.insert(rec.heading.id.clone()) {
                out.push(rec.clone());
            }
        }
        Ok(())
    })?;
    Ok(out)
}

fn run_bottlenecks(router: &Router, project: Option<&str>, json: bool) -> Result<()> {
    let recs = collect_visible_recs(router, project)?;
    let rep = vissue_core::analytics::analyze_bottlenecks(&recs, project);
    if json {
        emitln!("{}", serde_json::to_string_pretty(&rep)?);
    } else {
        emit!("{}", vissue_core::analytics::render_bottlenecks(&rep));
    }
    Ok(())
}

fn run_schedule(
    router: &Router,
    project: Option<&str>,
    workers: usize,
    group_subtrees: bool,
    unscoped: vissue_core::schedule::UnscopedMode,
    fence_active_claims: bool,
    json: bool,
) -> Result<()> {
    let view = if let Some(p) = project {
        let pref = router.route(p);
        let opts = vissue_core::schedule::ScheduleOpts {
            project: Some(pref.dir),
            workers,
            group_subtrees,
            unscoped,
            fence_active_claims,
        };
        vissue_core::schedule::schedule_layout(&pref.layout, &opts)?
    } else {
        let recs = collect_visible_recs(router, None)?;
        let opts = vissue_core::schedule::ScheduleOpts {
            project: None,
            workers,
            group_subtrees,
            unscoped,
            fence_active_claims,
        };
        vissue_core::schedule::plan_schedule(&recs, &opts)
    };
    if json {
        emitln!("{}", serde_json::to_string_pretty(&view)?);
    } else {
        emit!("{}", vissue_core::schedule::render_schedule(&view));
    }
    Ok(())
}

fn run_metrics(router: &Router, project: Option<&str>, window: u32, json: bool) -> Result<()> {
    let recs = collect_visible_recs(router, project)?;
    let rep = vissue_core::analytics::analyze_flow_now(&recs, project, window);
    if json {
        emitln!("{}", serde_json::to_string_pretty(&rep)?);
    } else {
        emit!("{}", vissue_core::analytics::render_flow(&rep));
    }
    Ok(())
}

fn run_query(
    router: &Router,
    expr: &str,
    project: Option<&str>,
    limit: Option<usize>,
    json: bool,
) -> Result<()> {
    if let Some(n) = limit {
        enforce_row_limit("--limit", n);
    }
    let parsed = vissue_core::query::parse_query(expr)?;
    let recs = collect_visible_recs(router, project)?;
    let mut hits = vissue_core::query::filter_records_today(&parsed, &recs);
    if let Some(n) = limit {
        hits.truncate(n);
    }
    let rows: Vec<vissue_core::views::IssueRow> = hits
        .iter()
        .map(|rec| vissue_core::views::IssueRow {
            id: rec.heading.id.clone(),
            state: rec.heading.state.clone(),
            priority: rec.heading.priority.to_string(),
            title: rec.heading.title.clone(),
            project: rec.project.clone(),
            blocked_by: rec.heading.blocked_by(),
            claimed_by: rec.heading.claimed_by().map(str::to_string),
            claimed_at: rec.heading.claimed_at().map(str::to_string),
            parent: rec.heading.parent().map(str::to_string),
            edge_weights: std::collections::BTreeMap::new(),
            files: rec.heading.files(),
            effort: rec.heading.effort().map(str::to_string),
        })
        .collect();
    if json {
        emitln!("{}", serde_json::to_string_pretty(&rows)?);
    } else {
        emit!("{}", report::format_rows(&recs, &rows));
    }
    Ok(())
}

/// Every visible project, with each distinct layout loaded once and handed
/// to the caller per project in visible order.
fn for_each_visible_in(
    router: &Router,
    mut f: impl FnMut(&[vissue_core::views::IssueRec], &str) -> Result<()>,
) -> Result<()> {
    let prefs = router.visible_projects()?;
    // A scan, not a map: a seat routes few distinct trackers.
    let mut groups: Vec<(&vissue_core::config::Layout, Vec<&str>)> = Vec::new();
    for pref in &prefs {
        match groups
            .iter_mut()
            .find(|(layout, _)| **layout == pref.layout)
        {
            Some((_, dirs)) => dirs.push(pref.dir.as_str()),
            None => groups.push((&pref.layout, vec![pref.dir.as_str()])),
        }
    }
    for (layout, dirs) in groups {
        let recs = vissue_core::catalog::load_recs(layout)?;
        for dir in dirs {
            f(&recs, dir)?;
        }
        // Not dropped: this process exits next and the operating system
        // reclaims the corpus faster than the allocator can walk it. The
        // library keeps dropping.
        std::mem::forget(recs);
    }
    Ok(())
}

/// Every visible project, with each distinct layout loaded and indexed once
/// into a [`vissue_core::catalog::CatalogService`] shared across all projects
/// of that layout.
fn for_each_visible_service(
    router: &Router,
    mut f: impl for<'a, 'b> FnMut(&'a vissue_core::catalog::CatalogService<'b>, &'a str) -> Result<()>,
) -> Result<()> {
    let prefs = router.visible_projects()?;
    // A scan, not a map: a seat routes few distinct trackers.
    let mut groups: Vec<(&vissue_core::config::Layout, Vec<&str>)> = Vec::new();
    for pref in &prefs {
        match groups
            .iter_mut()
            .find(|(layout, _)| **layout == pref.layout)
        {
            Some((_, dirs)) => dirs.push(pref.dir.as_str()),
            None => groups.push((&pref.layout, vec![pref.dir.as_str()])),
        }
    }
    for (layout, dirs) in groups {
        let recs = vissue_core::catalog::load_recs(layout)?;
        let by_id = vissue_core::catalog::index_by_id(&recs);
        {
            let svc = vissue_core::catalog::CatalogService::from_recs_indexed(&recs, &by_id);
            for dir in dirs {
                f(&svc, dir)?;
            }
        }
        // Not dropped: this process exits next and the operating system
        // reclaims the corpus faster than the allocator can walk it. The
        // library keeps dropping.
        std::mem::forget(by_id);
        std::mem::forget(recs);
    }
    Ok(())
}

fn issues_json_routed(
    router: &Router,
    project: Option<&str>,
    state: Option<&str>,
    ready_only: bool,
) -> Result<serde_json::Value> {
    if let Some(p) = project {
        let pref = router.route(p);
        return Ok(agent::issues_json(
            &pref.layout,
            Some(&pref.dir),
            state,
            ready_only,
        )?);
    }
    let mut rows = Vec::new();
    for_each_visible_service(router, |svc, dir| {
        let query = vissue_core::views::ListQuery {
            project: Some(dir.to_string()),
            state: state.map(str::to_string),
            ready: ready_only,
            ..vissue_core::views::ListQuery::default()
        };
        let value = serde_json::to_value(svc.issues_rows(query)?)?;
        if let Some(arr) = value.as_array() {
            rows.extend(arr.iter().cloned());
        }
        Ok(())
    })?;
    Ok(serde_json::Value::Array(rows))
}

fn count_routed(
    router: &Router,
    project: Option<&str>,
    state: Option<&str>,
    ready: bool,
) -> Result<String> {
    if let Some(p) = project {
        let pref = router.route(p);
        return Ok(report::count(&pref.layout, Some(&pref.dir), state, ready)?);
    }
    let mut n = 0usize;
    for_each_visible_in(router, |recs, dir| {
        let text = report::count_in(recs, Some(dir), state, ready)?;
        n += text.trim().parse::<usize>().unwrap_or(0);
        Ok(())
    })?;
    Ok(format!("{n}\n"))
}

/// The line a report prints when it has nothing to show, once for the whole
/// answer rather than once per project.
const NO_CLAIMS: &str = "no live claims\n";
const NOTHING_DATED: &str = "nothing dated in range\n";

fn claims_routed(
    router: &Router,
    by: Option<&str>,
    project: Option<&str>,
    json: bool,
) -> Result<String> {
    if json {
        return claims_json_routed(router, by, project);
    }
    concat_project_reports_with(router, project, Some(NO_CLAIMS), |layout, filter| {
        report::claims(layout, by, filter, false)
    })
}

/// The claims of every project as one JSON array.
///
/// A fragment per project is a stream of arrays, which no JSON parser takes as
/// a document: `json.load` stops at the second `[` and reports extra data.
fn claims_json_routed(router: &Router, by: Option<&str>, project: Option<&str>) -> Result<String> {
    if let Some(p) = project {
        let pref = router.route(p);
        let part = report::claims(&pref.layout, by, Some(&pref.dir), true)?;
        let rows: Vec<serde_json::Value> = serde_json::from_str(part.trim())
            .with_context(|| format!("parsing the claims of {}", pref.dir))?;
        return Ok(format!("{}\n", serde_json::to_string_pretty(&rows)?));
    }
    vissue_core::catalog::with_shared_corpus(true, || {
        let mut rows: Vec<serde_json::Value> = Vec::new();
        for pref in router.visible_projects()? {
            let part = report::claims(&pref.layout, by, Some(&pref.dir), true)?;
            let parsed: Vec<serde_json::Value> = serde_json::from_str(&part)
                .with_context(|| format!("parsing the claims of {}", pref.dir))?;
            rows.extend(parsed);
        }
        Ok(format!("{}\n", serde_json::to_string_pretty(&rows)?))
    })
}

fn agenda_routed(router: &Router, days: i64, project: Option<&str>) -> Result<String> {
    if let Some(p) = project {
        let pref = router.route(p);
        return Ok(report::agenda(&pref.layout, days, Some(&pref.dir))?);
    }
    // The empty-set line collapses the way concat_project_reports_with does.
    let mut out = String::new();
    for_each_visible_in(router, |recs, dir| {
        let part = report::agenda_in(recs, days, Some(dir))?;
        if part != NOTHING_DATED {
            out.push_str(&part);
        }
        Ok(())
    })?;
    if out.is_empty() {
        out.push_str(NOTHING_DATED);
    }
    Ok(out)
}

fn stale_routed(router: &Router, days: i64, project: Option<&str>) -> Result<String> {
    concat_project_reports(router, project, |layout, filter| {
        report::stale(layout, days, filter)
    })
}

fn export_routed(router: &Router, project: Option<&str>) -> Result<String> {
    concat_project_reports(router, project, report::export)
}

fn graph_routed(router: &Router, project: Option<&str>) -> Result<String> {
    // One graph, so `dot` draws every project rather than the first one it
    // meets. Concatenating whole documents also leaves a cross-project edge
    // pointing at a node declared in a different `digraph` block.
    if project.is_some() {
        return concat_project_reports(router, project, report::graph);
    }
    let body = concat_project_reports(router, project, report::graph_body)?;
    Ok(format!(
        "{}{body}{}",
        report::GRAPH_HEADER,
        report::GRAPH_FOOTER
    ))
}

fn roadmap_routed(router: &Router, project: Option<&str>) -> Result<String> {
    // The title belongs to the document, so it goes above the projects rather
    // than above each one. Concatenating whole roadmaps repeats it per project.
    if project.is_some() {
        return concat_project_reports(router, project, report::roadmap);
    }
    let body = concat_project_reports(router, project, report::roadmap_body)?;
    Ok(format!("{}{body}", report::ROADMAP_HEADER))
}

fn concat_project_reports(
    router: &Router,
    project: Option<&str>,
    f: impl FnMut(&Layout, Option<&str>) -> vissue_core::Result<String>,
) -> Result<String> {
    concat_project_reports_with(router, project, None, f)
}

/// Concatenate a per-project report, collapsing the empty-set line if one is
/// named.
///
/// A report that says "nothing here" says it per project, and a run over a
/// corpus of six says it up to six times, interleaved with the projects that
/// did have rows. Asked for one project, the sentinel is the whole answer and
/// stays; asked for all of them, it is dropped from each fragment and printed
/// once when every fragment was empty.
fn concat_project_reports_with(
    router: &Router,
    project: Option<&str>,
    empty_marker: Option<&str>,
    mut f: impl FnMut(&Layout, Option<&str>) -> vissue_core::Result<String>,
) -> Result<String> {
    if let Some(p) = project {
        let pref = router.route(p);
        return Ok(f(&pref.layout, Some(&pref.dir))?);
    }
    // Each report reads its tracker whole; inside the shared scope that read
    // happens once per tracker, not once per project.
    let mut out = String::new();
    vissue_core::catalog::with_shared_corpus(true, || -> Result<()> {
        for pref in router.visible_projects()? {
            let part = f(&pref.layout, Some(&pref.dir))?;
            match empty_marker {
                Some(marker) if part == marker => {}
                _ => out.push_str(&part),
            }
        }
        Ok(())
    })?;
    if let Some(marker) = empty_marker
        && out.is_empty()
    {
        out.push_str(marker);
    }
    Ok(out)
}

/// Issues whose property equals a value, one id per line.
///
/// # Errors
///
/// Returns an error when `spec` is not `KEY=VALUE`, or a project file cannot
/// be read.
fn find_routed(router: &Router, spec: &str) -> Result<String> {
    let Some((key, value)) = spec.split_once('=') else {
        bail!("--prop is KEY=VALUE");
    };
    let key = key.trim();
    if key.is_empty() {
        bail!("--prop is KEY=VALUE");
    }
    let value = value.trim();
    let mut out = String::new();
    for_each_visible_in(router, |recs, dir| {
        for rec in recs.iter().filter(|rec| rec.project == dir) {
            let hit = rec
                .heading
                .properties
                .iter()
                .any(|(k, v)| k == key && v == value);
            if hit {
                out.push_str(&rec.heading.id);
                out.push('\n');
            }
        }
        Ok(())
    })?;
    Ok(out)
}

fn run_agenda(
    router: &Router,
    layout: &Layout,
    days: i64,
    project: Option<&str>,
    json: bool,
) -> Result<()> {
    // One layout keeps the catalog answer. A routed seat has to read every
    // visible project, or `--json` stays on the process default while the
    // text form follows the alias.
    if json && router.is_routed() {
        let rows = agenda_rows_routed(router, days, project)?;
        emitln!("{}", serde_json::to_string_pretty(&rows)?);
    } else {
        emit_shape(
            json,
            || with_catalog(layout, |svc| svc.agenda(days, project)),
            || agenda_routed(router, days, project),
        )?;
    }
    Ok(())
}

fn run_search(
    router: &Router,
    query: &str,
    limit: usize,
    project: Option<&str>,
    json: bool,
) -> Result<()> {
    if query.trim().is_empty() {
        bail!("search query must not be empty");
    }
    enforce_row_limit("--limit", limit);
    // Text and `--json` share one hit list: the routed directory, one limit
    // across every tracker, and the same order.
    let hits = search_hits(router, query, limit, project)?;
    if json {
        emitln!("{}", serde_json::to_string_pretty(&hits)?);
    } else {
        emit!("{}", format_search_hits(&hits));
    }
    Ok(())
}

fn search_hits(
    router: &Router,
    query: &str,
    limit: usize,
    project: Option<&str>,
) -> Result<Vec<vissue_core::views::SearchHit>> {
    let recs = collect_visible_recs(router, project)?;
    Ok(vissue_core::catalog::CatalogService::from_recs(&recs).search(query, limit)?)
}

fn format_search_hits(hits: &[vissue_core::views::SearchHit]) -> String {
    let mut out = String::new();
    for h in hits {
        out.push_str(&format!(
            "{:<22} {:<9} [#{}]  {}  ({})\n",
            h.id, h.state, h.priority, h.title, h.project
        ));
    }
    out
}

fn agenda_rows_routed(
    router: &Router,
    days: i64,
    project: Option<&str>,
) -> Result<Vec<vissue_core::views::AgendaRow>> {
    if let Some(name) = project {
        let pref = router.route(name);
        let recs = vissue_core::catalog::load_recs(&pref.layout)?;
        return Ok(vissue_core::catalog::agenda_rows_from(
            &recs,
            days,
            Some(&pref.dir),
        )?);
    }
    let recs = collect_visible_recs(router, None)?;
    Ok(vissue_core::catalog::agenda_rows_from(&recs, days, None)?)
}

/// The trackers a command covers that rewrites whole trackers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Whole {
    /// The one `--root` names.
    Named,
    /// Every one the routes name, the default first.
    Routed,
}

impl Whole {
    fn layouts(self, router: &Router) -> Vec<&Layout> {
        match self {
            Self::Named => vec![router.default_layout()],
            Self::Routed => router.unique_layouts(),
        }
    }

    /// Run `rewrite` on each tracker and join the reports, each under the
    /// directory it speaks of when there are several.
    ///
    /// A tracker that fails does not keep the others from their turn, and the
    /// error holds the reports of those that were written.
    fn report(
        self,
        router: &Router,
        rewrite: impl Fn(&Layout) -> Result<String>,
    ) -> Result<String> {
        let layouts = self.layouts(router);
        if let [only] = layouts[..] {
            return rewrite(only);
        }
        let mut said = String::new();
        let mut failed = false;
        for layout in layouts {
            said.push_str(&format!("{}:\n", layout.projects_dir().display()));
            match rewrite(layout) {
                Ok(report) => said.push_str(&report),
                Err(err) => {
                    failed = true;
                    said.push_str(&format!("{err:#}\n"));
                }
            }
        }
        if failed {
            bail!("{}", said.trim_end());
        }
        Ok(said)
    }
}

fn normalize_routed(
    router: &Router,
    whole: Whole,
    project: Option<&str>,
    dry_run: bool,
) -> Result<String> {
    if let Some(name) = project {
        let pref = router.route(name);
        return Ok(ops::normalize(&pref.layout, Some(&pref.dir), dry_run)?);
    }
    whole.report(router, |layout| Ok(ops::normalize(layout, None, dry_run)?))
}

/// `migrate-ledger` over one project, or over the trackers of `whole`.
fn migrate_routed(
    router: &Router,
    whole: Whole,
    project: Option<&str>,
    dry_run: bool,
    freeze_shows: Option<&std::path::Path>,
) -> Result<String> {
    use vissue_core::ledger;

    if let Some(dir) = freeze_shows {
        return Ok(ledger::migrate_frozen(&whole.layouts(router), dir)?);
    }
    if let Some(name) = project {
        let pref = router.route(name);
        return Ok(ledger::migrate_projects(
            &pref.layout,
            Some(&pref.dir),
            dry_run,
        )?);
    }
    whole.report(router, |layout| Ok(ledger::migrate(layout, dry_run)?))
}

fn hygiene_routed(router: &Router, stale_days: Option<i64>) -> Result<String> {
    let mut out = String::new();
    for layout in router.unique_layouts() {
        out.push_str(&agent::hygiene(layout, stale_days)?);
    }
    Ok(out)
}

/// A known id routes to its own layout and the walk answers there, the way
/// every other walk does. An accession names a product rather than a heading,
/// so it has no layout of its own and any tracker in reach can cite it: those
/// are scanned in full.
///
/// Only "no such heading" falls through to the accession walk. A duplicate id
/// or an unreadable file is a fault in the corpus, and answering it with a
/// citation list would report that fault as an empty result.
fn backlinks_layouts(router: &Router, id: &str) -> Result<Vec<Layout>> {
    match layout_for_id(router, id) {
        Ok(found) => Ok(vec![found]),
        Err(err) => {
            let unknown = matches!(
                err.downcast_ref::<Error>(),
                Some(Error::IssueNotFound { .. })
            );
            if unknown && ops::is_deed_accession(id) {
                Ok(router.unique_layouts().into_iter().cloned().collect())
            } else {
                Err(err)
            }
        }
    }
}

fn backlinks_rows(router: &Router, id: &str) -> Result<Vec<vissue_core::views::WalkHit>> {
    let mut out = Vec::new();
    for layout in backlinks_layouts(router, id)? {
        out.extend(with_catalog(&layout, |svc| svc.backlinks(id))?);
    }
    Ok(out)
}

fn backlinks_text(router: &Router, id: &str) -> Result<String> {
    let mut out = String::new();
    for layout in backlinks_layouts(router, id)? {
        out.push_str(&report::backlinks(&layout, id)?);
    }
    Ok(out)
}

fn cycles_routed(router: &Router) -> Result<String> {
    let mut out = String::new();
    for layout in router.unique_layouts() {
        out.push_str(&report::cycles(layout)?);
    }
    Ok(out)
}

fn check_routed(router: &Router) -> Result<(String, usize)> {
    let mut text = String::new();
    let mut errors = 0usize;
    for layout in router.unique_layouts() {
        let report = report::check(layout)?;
        text.push_str(&report.text);
        errors += report.errors;
    }
    for (id, paths) in router.duplicate_ids()? {
        errors += 1;
        let listed = paths
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        text.push_str(&format!(
            "[err]  duplicate id across layouts: {id} in {listed}\n"
        ));
    }
    Ok((text, errors))
}

fn read_body_file(path: &str) -> Result<String> {
    if path == "-" {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .context("read body from stdin")?;
        return Ok(buf);
    }
    std::fs::read_to_string(path).with_context(|| format!("read body file {path}"))
}

#[allow(clippy::too_many_arguments)]
fn run_init(
    project: Option<&str>,
    dir: Option<&std::path::Path>,
    recipients: &[String],
    scope: Option<&str>,
    register: bool,
    no_keygen: bool,
    force: bool,
    json: bool,
) -> Result<()> {
    let outcome = sealed::init_in_repo(sealed::InitInRepoOpts {
        cwd: None,
        dir,
        project,
        recipients,
        scope,
        register,
        no_keygen,
        force,
    })?;
    if json {
        emitln!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "tracker_root": outcome.tracker_root,
                "project": outcome.project,
                "scope": outcome.scope,
                "recipients": outcome.recipients,
                "identity_path": outcome.identity_path,
                "generated_key": outcome.generated_key,
                "registered_config": outcome.registered_config,
                "already_initialized": outcome.already_initialized,
            }))?
        );
    } else {
        let status = if outcome.already_initialized {
            "already initialized"
        } else {
            "initialized"
        };
        emitln!("{status}: {}", outcome.tracker_root.display());
        emitln!("project: {}", outcome.project);
        emitln!("scope: {}", outcome.scope);
        if !outcome.recipients.is_empty() {
            emitln!("recipients: {}", outcome.recipients.join(", "));
        }
        if let Some(id_path) = outcome.identity_path {
            let tag = if outcome.generated_key {
                "generated"
            } else {
                "reused"
            };
            emitln!("identity ({tag}): {}", id_path.display());
        }
        if let Some(cfg_path) = outcome.registered_config {
            emitln!("registered route in: {}", cfg_path.display());
        }
    }
    Ok(())
}

#[allow(clippy::cognitive_complexity)]
fn run_secret(router: &Router, whole: Whole, layout: &Layout, action: SecretAction) -> Result<()> {
    match action {
        SecretAction::Keygen {
            out,
            force,
            enroll,
            scope,
            json,
        } => {
            let (path, pubkey) = sealed::generate_identity(out.as_deref(), force)?;
            let enrolled_at = if enroll {
                Some(sealed::enroll_recipient(layout, &scope, &pubkey)?)
            } else {
                None
            };
            if json {
                emitln!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "identity_path": path,
                        "public_key": pubkey,
                        "enrolled": enroll,
                        "scope": scope,
                        "recipients_file": enrolled_at,
                    }))?
                );
            } else {
                emitln!("identity: {}", path.display());
                emitln!("recipient: {pubkey}");
                if let Some(rf) = enrolled_at {
                    emitln!("enrolled in scope {scope:?}: {}", rf.display());
                }
            }
        }
        SecretAction::Add {
            id,
            label,
            value,
            file,
            stdin,
            scope,
            content_type,
            json,
        } => {
            let data = if let Some(val) = value {
                val.into_bytes()
            } else if let Some(path) = file {
                if path == "-" {
                    let mut buf = Vec::new();
                    std::io::stdin()
                        .read_to_end(&mut buf)
                        .context("read secret bytes from stdin")?;
                    buf
                } else {
                    std::fs::read(&path).with_context(|| format!("read secret file {path}"))?
                }
            } else if stdin {
                let mut buf = Vec::new();
                std::io::stdin()
                    .read_to_end(&mut buf)
                    .context("read secret bytes from stdin")?;
                buf
            } else {
                bail!("secret add requires one of --value, --file, or --stdin");
            };
            let found = layout_for_id(router, &id)?;
            let outcome = sealed::add_secret(
                &found,
                &id,
                sealed::AddSecretOpts {
                    label: &label,
                    data: &data,
                    scope: scope.as_deref(),
                    content_type: content_type.as_deref(),
                },
            )?;
            if json {
                emitln!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "issue_id": outcome.issue_id,
                        "label": outcome.label,
                        "record_id": outcome.record_id,
                        "scope": outcome.scope,
                        "bytes": outcome.bytes,
                        "sha256": outcome.sha256,
                        "chunks": outcome.files,
                    }))?
                );
            } else {
                emitln!(
                    "{}: added secret {:?} (record={}, scope={}, {} bytes, {} chunk(s), sha256={})",
                    outcome.issue_id,
                    outcome.label,
                    outcome.record_id,
                    outcome.scope,
                    outcome.bytes,
                    outcome.files.len(),
                    outcome.sha256
                );
            }
        }
        SecretAction::List { id, all, json } => {
            let found = layout_for_id(router, &id)?;
            let view = sealed::list_secrets(&found, &id, all)?;
            if json {
                emitln!("{}", serde_json::to_string_pretty(&view)?);
            } else if view.locked {
                emitln!(
                    "{}: LOCKED (scope={}, {} chunk(s); no matching age identity available)",
                    view.issue_id,
                    view.scope,
                    view.record_count
                );
            } else if view.secrets.is_empty() {
                emitln!("{}: no secrets", view.issue_id);
            } else {
                for item in &view.secrets {
                    let status = if item.revoked {
                        "revoked"
                    } else if item.active {
                        "active"
                    } else {
                        "superseded"
                    };
                    let reason = item
                        .revoke_reason
                        .as_deref()
                        .map(|r| format!(" ({r})"))
                        .unwrap_or_default();
                    emitln!(
                        "{:<24} {:<10} {:>8}B  {:<24}  {}  {} [{}p]{}",
                        item.label,
                        status,
                        item.bytes,
                        item.content_type,
                        item.record_id,
                        &item.sha256[..12.min(item.sha256.len())],
                        item.parts,
                        reason
                    );
                }
            }
        }
        SecretAction::Get {
            id,
            label,
            out,
            raw,
        } => {
            let found = layout_for_id(router, &id)?;
            let sec = sealed::get_secret(&found, &id, &label, None)?;
            if let Some(path) = out {
                write_secret_file(&path, &sec.value)?;
                eprintln!(
                    "wrote {} bytes for {} {:?} to {}",
                    sec.bytes,
                    id,
                    label,
                    path.display()
                );
            } else {
                let mut stdout = std::io::stdout().lock();
                stdout.write_all(&sec.value)?;
                if !raw && std::str::from_utf8(&sec.value).is_ok() && !sec.value.ends_with(b"\n") {
                    stdout.write_all(b"\n")?;
                }
                stdout.flush()?;
            }
        }
        SecretAction::Revoke {
            id,
            target,
            reason,
            json,
        } => {
            let found = layout_for_id(router, &id)?;
            let file = sealed::revoke_secret(&found, &id, &target, reason.as_deref(), None)?;
            if json {
                emitln!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "issue_id": id,
                        "target": target,
                        "file": file.display().to_string(),
                        "reason": reason,
                    }))?
                );
            } else {
                emitln!("{id}: revoked {target:?} ({})", file.display());
            }
        }
        SecretAction::Rekey {
            id,
            all,
            scope,
            dry_run,
            json,
        } => {
            let outcome = if all {
                let mut agg = sealed::RekeyOutcome {
                    issues_inspected: 0,
                    records_rekeyed: 0,
                    records_skipped: 0,
                    target_fingerprint: String::new(),
                    dry_run,
                };
                for one in whole.layouts(router) {
                    let part = sealed::rekey_all(one, scope.as_deref(), false, dry_run)?;
                    agg.issues_inspected += part.issues_inspected;
                    agg.records_rekeyed += part.records_rekeyed;
                    agg.records_skipped += part.records_skipped;
                    if !part.target_fingerprint.is_empty() {
                        agg.target_fingerprint = part.target_fingerprint;
                    }
                }
                agg
            } else {
                let id = id.ok_or_else(|| anyhow::anyhow!("rekey needs an id or --all"))?;
                let found = layout_for_id(router, &id)?;
                sealed::rekey_issue(&found, &id, scope.as_deref(), false, dry_run)?
            };
            if json {
                emitln!("{}", serde_json::to_string_pretty(&outcome)?);
            } else {
                let prefix = if outcome.dry_run { "dry-run: " } else { "" };
                emitln!(
                    "{prefix}rekeyed {} chunk(s) across {} issue(s) ({} skipped)",
                    outcome.records_rekeyed,
                    outcome.issues_inspected,
                    outcome.records_skipped
                );
            }
        }
        SecretAction::Compact {
            id,
            drop_revoked,
            json,
        } => {
            let found = layout_for_id(router, &id)?;
            let outcome = sealed::compact_issue(&found, &id, None, drop_revoked)?;
            if json {
                emitln!("{}", serde_json::to_string_pretty(&outcome)?);
            } else {
                emitln!(
                    "{}: compacted {} -> {} chunk(s) (retained {} secret(s), dropped {})",
                    outcome.issue_id,
                    outcome.records_before,
                    outcome.records_after,
                    outcome.secrets_retained,
                    outcome.secrets_dropped
                );
            }
        }
        SecretAction::Verify {
            id,
            project,
            all,
            json,
        } => {
            let report = if all {
                let mut agg = sealed::VerifyReport::default();
                for one in router.unique_layouts() {
                    agg.merge(sealed::verify_all(one)?);
                }
                agg
            } else if let Some(proj) = project {
                let pref = router.route(&proj);
                sealed::verify_project(&pref.layout, &pref.dir)?
            } else {
                let id =
                    id.ok_or_else(|| anyhow::anyhow!("verify needs an id, --project, or --all"))?;
                let found = layout_for_id(router, &id)?;
                sealed::verify_issue(&found, &id)?
            };
            if json {
                emitln!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                for err in &report.errors {
                    emitln!("[err]  {err}");
                }
                for warn in &report.warnings {
                    emitln!("[warn] {warn}");
                }
                emitln!(
                    "verified {} sealed issue(s), {} chunk(s) ({} decrypted, {} locked, max {} bytes, {} stale rekey): {} error(s), {} warning(s)",
                    report.issues_checked,
                    report.records_checked,
                    report.decrypted_records,
                    report.locked_records,
                    report.max_record_bytes,
                    report.stale_rekey_records,
                    report.errors.len(),
                    report.warnings.len()
                );
            }
            if !report.is_ok() {
                std::process::exit(1);
            }
        }
    }
    Ok(())
}

fn write_secret_file(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("open {}", path.display()))?;
        f.write_all(bytes)
            .with_context(|| format!("write {}", path.display()))?;
        f.sync_all()
            .with_context(|| format!("sync {}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, bytes).with_context(|| format!("write {}", path.display()))?;
    }
    Ok(())
}
