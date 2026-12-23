//! Argument schemas for the MCP tool surface.

use schemars::JsonSchema;
use serde::Deserialize;

#[derive(Deserialize, JsonSchema)]
pub struct ProjectArgs {
    /// Project name. Omit to cover every project.
    pub project: Option<String>,
}

#[derive(Deserialize, JsonSchema, Default)]
pub struct ListArgs {
    /// Project name. Omit to cover every project.
    pub project: Option<String>,
    /// State filter: TODO, STARTED, BLOCKED, DONE, or CANCELLED.
    pub state: Option<String>,
    /// Only issues nobody holds a claim on.
    pub unclaimed: Option<bool>,
    /// Only issues this identity holds a claim on.
    pub claimed_by: Option<String>,
    /// Only direct children of this issue (`:PARENT:`).
    pub parent: Option<String>,
    /// Heading tags that must all be present. Repeat a tag by sending several.
    pub tag: Option<Vec<String>>,
    /// At most this many rows, after sorting.
    pub limit: Option<usize>,
}

/// Filters for `vissue ready`: the same narrowing as `vissue list`, without a state.
#[derive(Deserialize, JsonSchema, Default)]
pub struct ReadyArgs {
    /// Project name. Omit to cover every project.
    pub project: Option<String>,
    /// Only issues nobody holds a claim on.
    pub unclaimed: Option<bool>,
    /// Only issues this identity holds a claim on.
    pub claimed_by: Option<String>,
    /// Only direct children of this issue (`:PARENT:`).
    pub parent: Option<String>,
    /// Heading tags that must all be present. Repeat a tag by sending several.
    pub tag: Option<Vec<String>>,
    /// At most this many rows, after sorting.
    pub limit: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
pub struct IdArgs {
    /// Issue id.
    pub issue_id: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct CreateArgs {
    /// Project name.
    pub project: String,
    /// One-line title.
    pub title: String,
    /// Priority cookie: A, B, or C.
    pub priority: Option<String>,
    /// Type tag such as feature, bug, task, chore, or plan.
    pub issue_type: Option<String>,
    /// Comma- or colon-separated tags.
    pub tags: Option<String>,
    /// Parent id for a plan or spec hierarchy.
    pub parent: Option<String>,
    /// Body prose written under the heading.
    pub body: Option<String>,
    /// Org deadline like `<2026-05-15 Fri>` or `[2026-05-15]`.
    pub deadline: Option<String>,
    /// Org scheduled date like `<2026-05-01 Mon>`.
    pub scheduled: Option<String>,
    /// Resource file or glob scopes written to `:FILES:`.
    #[serde(default)]
    pub files: Option<Vec<String>>,
    /// Org effort estimate written to `:Effort:` (e.g. `2:30`, `4h`, `1.5d`).
    #[serde(default)]
    pub effort: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct UpdateArgs {
    /// Issue id to update.
    pub issue_id: String,
    /// New state: TODO, STARTED, BLOCKED, DONE, or CANCELLED.
    pub state: Option<String>,
    /// New priority cookie: A, B, or C.
    pub priority: Option<String>,
    /// Add a blocker edge.
    pub block: Option<String>,
    /// Remove a blocker edge.
    pub unblock: Option<String>,
    /// Finite importance greater than zero for the edge named by `block` or `edge`.
    #[serde(default)]
    pub weight: Option<f64>,
    /// Relation to reweight: parent, discovered-from, pivoted-to, or link:ID.
    #[serde(default)]
    pub edge: Option<String>,
    /// Refuse unless the heading is still this state.
    pub if_state: Option<String>,
    /// Refuse unless the corpus generation is still this value.
    pub if_gen: Option<u64>,
    /// Replace `:FILES:` resource scopes (pass an empty array to clear).
    #[serde(default)]
    pub files: Option<Vec<String>>,
    /// Set `:Effort:` estimate (pass an empty string to clear).
    #[serde(default)]
    pub effort: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ResolveArgs {
    /// Issue id.
    pub issue_id: String,
    /// Terminal to keep: DONE or CANCELLED.
    pub state: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct CountArgs {
    /// Project name. Omit to cover every project.
    pub project: Option<String>,
    /// State filter.
    pub state: Option<String>,
    /// Count only actionable issues.
    pub ready: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
pub struct SearchArgs {
    /// Case-insensitive substring.
    pub query: String,
    /// Maximum rows returned. Omit for the same cap as `vissue search`.
    pub limit: Option<usize>,
    /// Search only this project's issues, on the tracker that project routes to.
    pub project: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct RelatedArgs {
    /// Issue id used as the center of the derived relation query.
    pub issue_id: String,
    /// Maximum Org relation hops to traverse.
    pub depth: Option<usize>,
    /// Maximum rows returned.
    pub limit: Option<usize>,
    /// Output format: text or org.
    pub format: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct TreeArgs {
    /// Root issue id.
    pub issue_id: String,
    /// Output format: ascii or dot.
    pub format: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct MirrorArgs {
    /// Projects to include. Omit to cover every project.
    pub projects: Option<Vec<String>>,
    /// Output format: org or markdown.
    pub format: Option<String>,
    /// Include only this state.
    pub state: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct DigestArgs {
    /// Projects to digest. Omit to cover every project.
    pub projects: Option<Vec<String>>,
}

#[derive(Deserialize, JsonSchema)]
pub struct MirrorCheckArgs {
    /// Path to the mirror file to check.
    pub path: String,
    /// Projects to compare. Omit to use the ones the stamp names.
    pub projects: Option<Vec<String>>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ClaimArgs {
    /// Issue id.
    pub issue_id: String,
    /// Take over a claim held by another identity.
    pub force: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ReleaseArgs {
    /// Identity whose claims to drop.
    pub holder: String,
    /// Only claims whose claim stamp is older than this many days.
    pub older_than: Option<i64>,
    /// Print what would be released without writing.
    pub dry_run: Option<bool>,
    /// Why this holder is being released; written on each ticket.
    pub why: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct AppendArgs {
    /// Issue id to append to.
    pub issue_id: String,
    /// Prose to record under the heading. Markdown is safe.
    pub text: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct NoteArgs {
    /// Issue id.
    pub issue_id: String,
    /// Note text; appended to the logbook with a timestamp.
    pub text: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct VoteArgs {
    /// Issue id.
    pub issue_id: String,
    /// What to vote for, one line. Omit to read the tally without casting.
    pub choice: Option<String>,
    /// Revision this ballot judged. With no choice, the tally counts only
    /// ballots for this revision.
    pub rev: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct TargetArgs {
    /// Issue id. Omit when the call names a target by repo and branch.
    pub issue_id: Option<String>,
    /// Canonical repo id, such as `github:owner/name`.
    pub repo: Option<String>,
    /// Branch, or a ref such as `refs/heads/develop`.
    pub branch: Option<String>,
    /// `ff-only`, `rebuild-ff`, `merge`, `squash-forge`, `pr`, or `mail`.
    pub mode: Option<String>,
    /// `strict-base` (the default) or `lease-rewrite`.
    pub lease: Option<String>,
    /// Quorum text, on the target or on the issue.
    pub quorum: Option<String>,
    /// Who may land, on the target or on the issue.
    pub landers: Option<String>,
    /// Checks that gate the land.
    pub checks: Option<Vec<String>>,
    /// `yes` or `upstream`.
    pub owned: Option<String>,
    /// Fork the pull-request head is pushed to.
    pub fork: Option<String>,
    /// Mirrors updated after the land.
    pub mirrors: Option<Vec<String>>,
    /// Target ids to add to this issue.
    pub add: Option<Vec<String>>,
    /// Target ids to drop from this issue.
    pub remove: Option<Vec<String>>,
    /// Target id this issue leaves.
    pub from: Option<String>,
    /// Target id this issue moves to.
    pub to: Option<String>,
    /// Land-field target id on this issue.
    pub land_target: Option<String>,
    /// Print the stored org and write nothing.
    pub org: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
pub struct DeedArgs {
    /// Issue id.
    pub issue_id: String,
    /// Deed accessions this issue's work produced (`deed-<kind>-<slug>`, or a
    /// `sha256:` of the deed or of one product path). Omit both lists to read.
    pub add: Option<Vec<String>>,
    /// Citations to drop.
    pub remove: Option<Vec<String>>,
}

#[derive(Deserialize, JsonSchema)]
pub struct RecallArgs {
    /// Issue id.
    pub issue_id: String,
    /// Hops of the blocker walk (default 1).
    pub depth: Option<usize>,
    /// Include a capped excerpt of each input's heading, which is where the
    /// report of what that input concluded lives.
    pub excerpts: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ConsensusArgs {
    /// Issue id.
    pub issue_id: String,
    /// Roll up over the issue's children instead of reading its own ballots.
    pub children: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ClaimsArgs {
    /// Only claims held by this identity.
    pub holder: Option<String>,
    /// Only claims in this project.
    pub project: Option<String>,
    /// Accepted because callers already send it. The rows are the JSON array
    /// either way, the same one `vissue claims --json` prints.
    pub json: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
pub struct AgendaArgs {
    /// Days ahead to include (default 14). Overdue items always appear.
    pub days: Option<i64>,
    /// Only issues in this project.
    pub project: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct FoldArgs {
    /// Absolute path of the inbox org file to fold.
    pub file: String,
    /// Project the folded issues are created in.
    pub project: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct HygieneArgs {
    /// Days a claim may be held before it counts as stale.
    pub stale_days: Option<i64>,
}

#[derive(Deserialize, JsonSchema)]
pub struct NormalizeArgs {
    /// Project name. Omit to rewrite every project.
    pub project: Option<String>,
    /// Print what would change without writing.
    pub dry_run: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
pub struct EventsArgs {
    /// Only events with a sequence above this value.
    pub since: Option<u64>,
    /// Maximum events returned.
    pub limit: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
pub struct PingArgs {
    /// Note recorded on the event.
    pub detail: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct DepthArgs {
    /// Issue id.
    pub issue_id: String,
    /// Maximum hops (default 3).
    pub depth: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
pub struct RefileArgs {
    /// Issue id to move.
    pub issue_id: String,
    /// Destination project.
    pub to: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct RejectArgs {
    /// Issue id to reject.
    pub issue_id: String,
    /// Existing destination issue.
    pub to: Option<String>,
    /// Project for a newly created replacement.
    pub project: Option<String>,
    /// Title of the newly created replacement.
    pub title: Option<String>,
    /// Why this issue is rejected.
    pub reason: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct WaitArgs {
    /// Wait until generation is greater than this value.
    pub last: Option<u64>,
    /// Issue to watch when `until_terminal` is set.
    pub id: Option<String>,
    /// Block until the issue is DONE or CANCELLED.
    pub until_terminal: Option<bool>,
    /// Poll interval in milliseconds.
    pub poll_ms: Option<u64>,
    /// Give up after this many milliseconds.
    pub timeout_ms: Option<u64>,
}

/// Parse a single-character priority cookie from the wire representation.
pub fn priority_char(raw: Option<&String>) -> Option<char> {
    raw.and_then(|s| s.trim().chars().next())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn priority_takes_the_first_character() {
        assert_eq!(priority_char(Some(&"A".to_string())), Some('A'));
        assert_eq!(priority_char(Some(&" b".to_string())), Some('b'));
        assert_eq!(priority_char(Some(&String::new())), None);
        assert_eq!(priority_char(None), None);
    }
}

/// What to pack, and where.
#[derive(Deserialize, JsonSchema)]
pub struct SatchelArgs {
    /// Directory to write the satchel into. Created if absent.
    pub out: String,
    /// Take these projects whole.
    #[serde(default)]
    pub projects: Option<Vec<String>>,
    /// Take these issues, and everything they stand on.
    #[serde(default)]
    pub issues: Option<Vec<String>>,
}

/// A satchel somebody was handed.
#[derive(Deserialize, JsonSchema)]
pub struct SatchelDirArgs {
    /// The satchel's directory.
    pub dir: String,
}

/// Options for `vissue_schedule`.
#[derive(Deserialize, JsonSchema, Default)]
pub struct ScheduleArgs {
    /// Project name. Omit to schedule across every visible project.
    pub project: Option<String>,
    /// Maximum concurrent worker shards per wave (default 4).
    pub workers: Option<usize>,
    /// Group `:PARENT:` subtrees into shared conflict shards (default true).
    pub group_subtrees: Option<bool>,
    /// Policy for unscoped issues: `warn` (default), `serialize`, or `project-lock`.
    pub unscoped: Option<String>,
    /// Fence pending work against active claims and STARTED issues (default true).
    pub fence_active_claims: Option<bool>,
    /// Never run two issues of one repository side by side (default false): a
    /// title that starts with `name: ` gives an issue without `:FILES:` or
    /// `:TARGET:` the scope `repo:name` when at least two issues start with
    /// that name.
    pub repo_scopes: Option<bool>,
    /// Names that are repositories even when one issue starts with them.
    /// Needs `repo_scopes`.
    pub repo_names: Option<Vec<String>>,
}
