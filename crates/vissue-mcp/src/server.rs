//! The MCP tool surface, calling vissue-core in process.

use rmcp::{
    ErrorData as McpError, handler::server::ServerHandler, handler::server::wrapper::Json,
    handler::server::wrapper::Parameters, model::*, prompt_handler, tool, tool_handler,
    tool_router,
};

use vissue_core::catalog::{self, CatalogService};
use vissue_core::config::Layout;
use vissue_core::error::Error;
use vissue_core::mirror::{self, Format};
use vissue_core::ops::{self, CreateOpts, RejectOpts, UpdatePred};
use vissue_core::router::Router;
use vissue_core::target::{self, TargetEdit};
use vissue_core::views::{ClaimRow, IssueDetail, IssueRec, IssueRow, ListQuery, SearchHit};
use vissue_core::{agent, events, report};

/// A structured answer (`structuredContent` plus its text), or the protocol's error.
fn structured<T>(result: vissue_core::Result<T>) -> Result<Json<T>, McpError> {
    result.map(Json).map_err(tool_error)
}

use crate::calls::{self, Calls};
use crate::tools::*;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::SystemTime;

/// Most rows a list, search, or event read returns. Zero and past this are
/// refused so a caller cannot ask for an empty board by accident or for a
/// limit the process cannot bound.
const ROW_LIMIT_MAX: usize = 10_000;

fn bound_row_limit(name: &str, value: usize) -> Result<usize, McpError> {
    if (1..=ROW_LIMIT_MAX).contains(&value) {
        return Ok(value);
    }
    Err(McpError::invalid_params(
        format!("{name} accepts an integer from 1 to {ROW_LIMIT_MAX}"),
        Some(serde_json::json!({
            "code": "invalid_limit",
            "name": name,
            "max": ROW_LIMIT_MAX,
        })),
    ))
}

const BAD_ISSUE_ID: &str = "issue_id must be 1 to 200 bytes without whitespace";

fn checked_issue_id(id: &str) -> vissue_core::Result<()> {
    if id.is_empty() || id.len() > 200 || id.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(Error::Other(anyhow::anyhow!(BAD_ISSUE_ID)));
    }
    Ok(())
}

/// Map a core error onto an MCP error that names the failure.
///
/// Not-found and a lease refused on a main ref keep the codes `target` already
/// published. Caller mistakes are invalid params with a `code`. I/O stays an
/// internal error, and the message is the whole cause chain.
fn tool_error(err: Error) -> McpError {
    if let Error::Other(inner) = &err {
        let line = vissue_core::error::chain_line(inner);
        // A blank id is a caller mistake. Other untyped failures stay internal
        // errors: the control socket reports them that way, and a lease rule
        // the server does not know is one of them.
        if line == BAD_ISSUE_ID {
            return McpError::invalid_params(
                line,
                Some(serde_json::json!({ "code": "invalid_id" })),
            );
        }
        return McpError::internal_error(line, None);
    }
    let message = err.to_string();
    match err {
        Error::IssueNotFound { id } => McpError::new(
            rmcp::model::ErrorCode(-32004),
            message,
            Some(serde_json::json!({ "code": "not_found", "id": id })),
        ),
        Error::LeaseRewriteOnMain { branch } => McpError::new(
            rmcp::model::ErrorCode(-32010),
            message,
            Some(serde_json::json!({
                "code": "lease_rewrite_on_main",
                "branch": branch,
            })),
        ),
        Error::NotATracker { .. } => McpError::invalid_params(
            message,
            Some(serde_json::json!({ "code": "not_a_tracker" })),
        ),
        Error::DuplicateId { id, .. } => McpError::invalid_params(
            message,
            Some(serde_json::json!({ "code": "duplicate_id", "id": id })),
        ),
        Error::ClaimConflict { id, holder, .. } => McpError::invalid_params(
            message,
            Some(serde_json::json!({
                "code": "claim_conflict",
                "id": id,
                "holder": holder,
            })),
        ),
        Error::BlockerCycle { blocker, issue } => McpError::invalid_params(
            message,
            Some(serde_json::json!({
                "code": "blocker_cycle",
                "blocker": blocker,
                "issue": issue,
            })),
        ),
        Error::InvalidState { id, state } => McpError::invalid_params(
            message,
            Some(serde_json::json!({
                "code": "invalid_state",
                "id": id,
                "state": state,
            })),
        ),
        Error::StaleWrite { id, .. } => McpError::invalid_params(
            message,
            Some(serde_json::json!({ "code": "stale_write", "id": id })),
        ),
        Error::InvalidBranch { branch } => McpError::invalid_params(
            message,
            Some(serde_json::json!({ "code": "invalid_branch", "branch": branch })),
        ),
        Error::RetargetNeedsBoth => McpError::invalid_params(
            message,
            Some(serde_json::json!({ "code": "retarget_needs_both" })),
        ),
        Error::TerminalConflict { id, .. } => McpError::invalid_params(
            message,
            Some(serde_json::json!({ "code": "terminal_conflict", "id": id })),
        ),
        Error::Other(_) => unreachable!("handled above"),
    }
}

type FileStamp = (Option<SystemTime>, u64);

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProjectStamp {
    project: String,
    board: Option<FileStamp>,
    ledger_summary: Option<(usize, u64, Option<SystemTime>)>,
}

#[derive(Debug, Clone)]
struct CachedCatalog {
    generation: u64,
    mtimes: Vec<ProjectStamp>,
    issues: Arc<Vec<IssueRec>>,
    by_id: Arc<HashMap<String, usize>>,
}

impl CachedCatalog {
    fn service(&self) -> CatalogService<'_> {
        CatalogService::from_recs_indexed(&self.issues, &self.by_id)
    }
}

/// The tool router is built by `#[tool_handler]` through `Self::tool_router()`,
/// so the server carries the default layout, the user-level project router,
/// and a generation/mtime-validated resident catalog cache.
#[derive(Clone)]
pub struct VissueServer {
    layout: Layout,
    router: Router,
    cache: Arc<RwLock<HashMap<PathBuf, CachedCatalog>>>,
    /// One catalog load at a time. Concurrent tool calls share that parse
    /// instead of each retaining its own copy of the corpus.
    loads: Arc<Mutex<()>>,
    calls: Calls,
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok(), meta.len()))
}

fn bump_mtime(max_mtime: &mut Option<SystemTime>, candidate: Option<SystemTime>) {
    if let Some(mt) = candidate
        && max_mtime.is_none_or(|cur| mt > cur)
    {
        *max_mtime = Some(mt);
    }
}

fn stamp_sealed_dir(
    dir: &Path,
    count: &mut usize,
    total_len: &mut u64,
    max_mtime: &mut Option<SystemTime>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if let Ok(meta) = entry.metadata() {
            *count += 1;
            *total_len = total_len.wrapping_add(meta.len());
            bump_mtime(max_mtime, meta.modified().ok());
        }
    }
}

fn stamp_issues_dir(dir: &Path) -> (usize, u64, Option<SystemTime>) {
    let mut count = 0usize;
    let mut total_len = 0u64;
    let mut max_mtime = std::fs::metadata(dir).ok().and_then(|m| m.modified().ok());
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            count += 1;
            total_len = total_len.wrapping_add(meta.len());
            bump_mtime(&mut max_mtime, meta.modified().ok());
            let p = entry.path();
            if meta.is_dir() && p.extension().and_then(|s| s.to_str()) == Some("sealed") {
                stamp_sealed_dir(&p, &mut count, &mut total_len, &mut max_mtime);
            }
        }
    }
    (count, total_len, max_mtime)
}

fn collect_mtimes(layout: &Layout) -> vissue_core::Result<Vec<ProjectStamp>> {
    let projects = vissue_core::store::list_projects(layout)?;
    let mut out = Vec::with_capacity(projects.len());
    for project in projects {
        let path = layout.project_issues_path(&project);
        let board = file_stamp(&path);
        let ledger_summary = path
            .parent()
            .map(|p| p.join("issues"))
            .filter(|p| p.is_dir())
            .map(|dir| stamp_issues_dir(&dir));
        out.push(ProjectStamp {
            project,
            board,
            ledger_summary,
        });
    }
    Ok(out)
}

/// Which list a completion request is asking for.
enum Wanted {
    Issue,
    Project,
}

/// Where a `reject` should put its successor.
struct RejectDest {
    layout: Layout,
    project: Option<String>,
    extra_id_paths: Vec<PathBuf>,
}

fn target_result(result: vissue_core::Result<String>) -> Result<CallToolResult, McpError> {
    match result {
        Ok(text) => Ok(CallToolResult::success(vec![ContentBlock::text(text)])),
        Err(err) => Err(tool_error(err)),
    }
}

fn text(result: vissue_core::Result<String>) -> Result<CallToolResult, McpError> {
    match result {
        Ok(s) => Ok(CallToolResult::success(vec![ContentBlock::text(s)])),
        Err(e) => Err(tool_error(e)),
    }
}

#[tool_router]
impl VissueServer {
    /// Resolve the layout from `VISSUE_ROOT` and `VISSUE_PREFIX`, or the
    /// current directory, then load the user-level route table.
    pub fn from_env() -> anyhow::Result<Self> {
        let layout = Layout::resolve(None, None)?;
        let router = Router::load(layout.clone())?;
        Ok(Self {
            layout,
            router,
            cache: Arc::new(RwLock::new(HashMap::new())),
            loads: Arc::new(Mutex::new(())),
            calls: Calls::default(),
        })
    }

    #[cfg(test)]
    pub fn with_layout(layout: Layout) -> Self {
        Self::with_router(Router::unrouted(layout))
    }

    #[cfg(test)]
    fn with_router(router: Router) -> Self {
        Self {
            layout: router.default_layout().clone(),
            router,
            cache: Arc::new(RwLock::new(HashMap::new())),
            loads: Arc::new(Mutex::new(())),
            calls: Calls::default(),
        }
    }

    fn layout_for_id(&self, id: &str) -> vissue_core::Result<Layout> {
        checked_issue_id(id)?;
        if self.router.unique_layouts().len() == 1 {
            let cat = self.cached_catalog(&self.layout)?;
            return if cat.by_id.contains_key(id) {
                Ok(self.layout.clone())
            } else {
                Err(Error::IssueNotFound { id: id.to_string() })
            };
        }
        Ok(self.router.find_by_id(id)?.layout)
    }

    /// A known id routes to its own layout; only "no such heading" falls
    /// through to the accession walk over every tracker in reach.
    fn backlinks_text(&self, id: &str) -> vissue_core::Result<String> {
        match self.cached_catalog_for_id(id) {
            Ok((_, cat)) => report::backlinks_in(&cat.issues, id),
            Err(Error::IssueNotFound { .. }) if ops::is_deed_accession(id) => {
                let mut out = String::new();
                for layout in self.router.unique_layouts() {
                    let cat = self.cached_catalog(layout)?;
                    out.push_str(&report::backlinks_in(&cat.issues, id)?);
                }
                Ok(out)
            }
            Err(err) => Err(err),
        }
    }

    /// `to` names an existing heading, so its own layout wins. Otherwise the
    /// create project is routed, which keeps a bounce onto a routed name off
    /// the server's own root.
    fn reject_destination(
        &self,
        src: &Layout,
        to: Option<&str>,
        project: Option<&str>,
    ) -> vissue_core::Result<RejectDest> {
        if let Some(to) = to {
            return Ok(RejectDest {
                layout: self.layout_for_id(to)?,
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
        let pref = self.router.route(project);
        let extra_id_paths = self.router.extra_id_paths_for(&pref.dir);
        Ok(RejectDest {
            layout: pref.layout,
            project: Some(pref.dir),
            extra_id_paths,
        })
    }

    #[tool(
        description = "Call this first when you do not know which project a piece of work belongs to: the projects that hold an issues.org under the tracker root.",
        annotations(
            title = "List projects",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_projects(&self) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            text(server.router.visible_projects().map(|ps| {
                format!(
                    "{}\n",
                    ps.into_iter().map(|p| p.key).collect::<Vec<_>>().join("\n")
                )
            }))
        })
        .await
    }

    #[tool(
        description = "Call this to see a project's board. Filters match `vissue list`: project, state (TODO, STARTED, BLOCKED, DONE, CANCELLED), unclaimed, claimed_by, parent, tag, and limit. The rows are the JSON `vissue list --json` prints. A blocker outside the filter still blocks. For what can be worked on now, vissue_ready.",
        annotations(title = "List issues", read_only_hint = true, open_world_hint = false)
    )]
    async fn vissue_list(
        &self,
        Parameters(args): Parameters<ListArgs>,
    ) -> Result<Json<Vec<IssueRow>>, McpError> {
        let limit = args
            .limit
            .map(|n| bound_row_limit("limit", n))
            .transpose()?;
        let server = self.clone();
        self.run_blocking(move || {
            structured(server.list_rows_cached(
                args.project.as_deref(),
                args.state.as_deref(),
                false,
                narrow(
                    args.unclaimed,
                    args.claimed_by,
                    args.parent,
                    args.tag,
                    limit,
                ),
            ))
        })
        .await
    }

    #[tool(
        description = "Call this when choosing what to work on: the issues that are TODO or STARTED with no open blocker, filtered the same way `vissue ready` filters. The rows are the JSON `vissue ready --json` prints. Then claim one before touching it.",
        annotations(
            title = "Actionable issues",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_ready(
        &self,
        Parameters(args): Parameters<ReadyArgs>,
    ) -> Result<Json<Vec<IssueRow>>, McpError> {
        let limit = args
            .limit
            .map(|n| bound_row_limit("limit", n))
            .transpose()?;
        let server = self.clone();
        self.run_blocking(move || {
            structured(server.list_rows_cached(
                args.project.as_deref(),
                None,
                true,
                narrow(
                    args.unclaimed,
                    args.claimed_by,
                    args.parent,
                    args.tag,
                    limit,
                ),
            ))
        })
        .await
    }

    #[tool(
        description = "Call this to read one issue's state, priority, claim, parent and file range; the body prose is at the resource vissue://issue/<id>, so read that when you want the text.",
        annotations(
            title = "Show an issue",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_show(
        &self,
        Parameters(args): Parameters<IdArgs>,
    ) -> Result<Json<IssueDetail>, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            let id = &args.issue_id;
            structured(match server.cached_catalog_for_id(id) {
                Ok((_, cat)) => cat.service().detail(id),
                Err(Error::IssueNotFound { .. }) => {
                    vissue_core::projection::projected_detail(server.layout.root(), id)
                }
                Err(err) => Err(err),
            })
        })
        .await
    }

    #[tool(
        description = "Call this before starting any work that has no issue yet: every piece of work has an issue before it has a claim. Creates it in the project's issues.org and returns the id.",
        annotations(
            title = "Create an issue",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn vissue_create(
        &self,
        Parameters(args): Parameters<CreateArgs>,
    ) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            let res = create_routed(
                &server.router,
                &args.project,
                &args.title,
                CreateOpts {
                    priority: priority_char(args.priority.as_ref()),
                    issue_type: args.issue_type.as_deref(),
                    tags: args.tags.as_deref(),
                    parent: args.parent.as_deref(),
                    body: args.body.as_deref(),
                    deadline: args.deadline.as_deref(),
                    scheduled: args.scheduled.as_deref(),
                    files: args.files.as_deref().unwrap_or(&[]),
                    effort: args.effort.as_deref(),
                    ..Default::default()
                },
            );
            server.invalidate_cache();
            text(res)
        })
        .await
    }

    #[tool(
        description = "Reject an issue by redirecting it to an existing destination (`to`) or a newly created replacement (`project` + `title`).",
        annotations(
            title = "Reject an issue",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn vissue_reject(
        &self,
        Parameters(args): Parameters<RejectArgs>,
    ) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            let res = server.layout_for_id(&args.issue_id).and_then(|layout| {
                let dest = server.reject_destination(
                    &layout,
                    args.to.as_deref(),
                    args.project.as_deref(),
                )?;
                ops::reject(
                    &layout,
                    &args.issue_id,
                    RejectOpts {
                        to: args.to.as_deref(),
                        project: dest.project.as_deref(),
                        title: args.title.as_deref(),
                        reason: args.reason.as_deref(),
                        dst_layout: Some(&dest.layout),
                        dst_extra_id_paths: &dest.extra_id_paths,
                    },
                )
            });
            server.invalidate_cache();
            text(res)
        })
        .await
    }

    #[tool(
        description = "Pick one terminal after a sibling close (DONE or CANCELLED).",
        annotations(
            title = "Resolve a sibling close",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_resolve(
        &self,
        Parameters(args): Parameters<ResolveArgs>,
    ) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            let res = server
                .layout_for_id(&args.issue_id)
                .and_then(|layout| ops::resolve_terminal(&layout, &args.issue_id, &args.state));
            server.invalidate_cache();
            text(res)
        })
        .await
    }

    #[tool(
        description = "Call this when an issue's state, priority or blockers change, and to close it (state DONE or CANCELLED) once the work is accepted; completing a session node elsewhere does not close the ticket.",
        annotations(
            title = "Update an issue",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_update(
        &self,
        Parameters(args): Parameters<UpdateArgs>,
    ) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            let outcome = server.layout_for_id(&args.issue_id).and_then(|layout| {
                ops::update_with_opts(
                    &layout,
                    &args.issue_id,
                    ops::UpdateOpts {
                        state: args.state.as_deref(),
                        priority: priority_char(args.priority.as_ref()),
                        block: args.block.as_deref(),
                        unblock: args.unblock.as_deref(),
                        pred: UpdatePred {
                            if_state: args.if_state.as_deref(),
                            if_gen: args.if_gen,
                        },
                        weighting: ops::Weighting {
                            weight: args.weight,
                            edge: args.edge.as_deref(),
                        },
                        files: args.files.as_deref(),
                        effort: args.effort.as_deref(),
                    },
                )
            });
            server.invalidate_cache();
            text(outcome.map(|o| {
                let mut s = o.report;
                for hint in o.hints {
                    s.push_str(&format!("[hint] {hint}\n"));
                }
                s
            }))
        })
        .await
    }

    #[tool(
        description = "Call this before working on an issue: moves it to STARTED and stamps your identity, so two agents do not take the same work. When the seat is present, ljos_sitting does this and the rest of the opening.",
        annotations(
            title = "Claim an issue",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_claim(
        &self,
        Parameters(args): Parameters<ClaimArgs>,
    ) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            let res = server.layout_for_id(&args.issue_id).and_then(|layout| {
                agent::claim(&layout, &args.issue_id, args.force.unwrap_or(false))
            });
            server.invalidate_cache();
            text(res)
        })
        .await
    }

    #[tool(
        description = "Drop every claim stamp held by one identity, including one left on a closed heading. State stays. Pass dry_run to preview; why is written on each ticket.",
        annotations(
            title = "Release a holder's claims",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_release(
        &self,
        Parameters(args): Parameters<ReleaseArgs>,
    ) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            let dry_run = args.dry_run.unwrap_or(false);
            let res = ops::release_holder(
                &server.layout,
                &args.holder,
                args.older_than,
                args.why.as_deref(),
                dry_run,
            );
            if !dry_run {
                server.invalidate_cache();
            }
            text(res)
        })
        .await
    }

    #[tool(
        description = "Append a dated report to an issue's body. Use this to record work that was done: the logbook holds one line per event, so a written report belongs in the body. Markdown is safe.",
        annotations(
            title = "Append a report",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn vissue_append(
        &self,
        Parameters(args): Parameters<AppendArgs>,
    ) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            let res = server
                .layout_for_id(&args.issue_id)
                .and_then(|layout| ops::append_body(&layout, &args.issue_id, &args.text));
            server.invalidate_cache();
            text(res)
        })
        .await
    }

    #[tool(
        description = "Call this as work progresses: one dated line in the issue's logbook, state and claim untouched. A finished report goes to vissue_append.",
        annotations(
            title = "Add a logbook note",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn vissue_note(
        &self,
        Parameters(args): Parameters<NoteArgs>,
    ) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            let res = server
                .layout_for_id(&args.issue_id)
                .and_then(|layout| ops::note(&layout, &args.issue_id, &args.text));
            server.invalidate_cache();
            text(res)
        })
        .await
    }

    #[tool(
        description = "Cast this agent's vote on an issue, or read the tally when no choice is given. One ballot per identity per revision: voting again for the same revision replaces your own ballot and never another agent's. Pass rev to bind the ballot to a revision; when no choice is given, rev counts only ballots for that revision. The tally separates a majority from a plurality and from a tie, so consult it before acting on what looks like agreement.",
        annotations(
            title = "Cast a ballot",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_vote(
        &self,
        Parameters(args): Parameters<VoteArgs>,
    ) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            let is_write = args.choice.is_some();
            let res = server.layout_for_id(&args.issue_id).and_then(|layout| {
                let who = vissue_core::config::identity(&layout);
                ops::vote_with(
                    &layout,
                    &args.issue_id,
                    args.choice.as_deref(),
                    &who,
                    None,
                    None,
                    args.rev.as_deref(),
                )
            });
            if is_write {
                server.invalidate_cache();
            }
            text(res)
        })
        .await
    }

    #[tool(
        description = "Read or write a target (one repo and branch), a change's target list, a retarget, or the land fields quorum, landers, and target. The target id is the sha256 of the repo and the branch. lease-rewrite is refused on a main ref. Omit the write fields to read.",
        annotations(
            title = "Target record",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_target(
        &self,
        Parameters(args): Parameters<TargetArgs>,
    ) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            let edit = TargetEdit {
                issue: args.issue_id.clone(),
                repo: args.repo,
                branch: args.branch,
                mode: args.mode,
                lease: args.lease,
                quorum: args.quorum,
                landers: args.landers,
                checks: args.checks.unwrap_or_default(),
                owned: args.owned,
                fork: args.fork,
                mirrors: args.mirrors.unwrap_or_default(),
                add: args.add.unwrap_or_default(),
                remove: args.remove.unwrap_or_default(),
                from: args.from,
                to: args.to,
                land_target: args.land_target,
                org: args.org.unwrap_or(false),
            };
            let layout = match &edit.issue {
                Some(id) => match server.layout_for_id(id) {
                    Ok(layout) => layout,
                    // apply checks the fields before it reports a missing issue,
                    // which is the order issue/target uses.
                    Err(Error::IssueNotFound { .. }) => server.layout.clone(),
                    Err(err) => return target_result(Err(err)),
                },
                None => server.layout.clone(),
            };
            let res = target::apply(&layout, &edit);
            server.invalidate_cache();
            target_result(res)
        })
        .await
    }

    #[tool(
        description = "Cite, drop, or list the deeds this issue's work produced. A deed is deedar's frozen record of a product: name the accession here when work finishes, and the next unit opens it with `deedar get` instead of rereading a transcript. Omit both lists to read the citations. Accessions are `deed-<kind>-<slug>`, or a `sha256:` of the deed or of one product path.",
        annotations(
            title = "Cite or drop deeds",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_deed(
        &self,
        Parameters(args): Parameters<DeedArgs>,
    ) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            let add = args.add.unwrap_or_default();
            let remove = args.remove.unwrap_or_default();
            let is_write = !add.is_empty() || !remove.is_empty();
            let res = server
                .layout_for_id(&args.issue_id)
                .and_then(|layout| ops::deed(&layout, &args.issue_id, &add, &remove));
            if is_write {
                server.invalidate_cache();
            }
            text(res)
        })
        .await
    }

    #[tool(
        description = "The working set for an issue: the plan it sits in, the deeds produced by what blocks it, the issue it was bounced from, and what it has produced itself. Read this before starting work on a node. Assembled from the declared edges rather than by resemblance, so it is what the plan says the work stands on and not a ranked guess; `vissue_related` answers the resemblance question. Set `excerpts` to splice in what each input concluded, which is in its body rather than in the deed it named. The answer is the JSON object `vissue recall --json` prints.",
        annotations(
            title = "Working set for an issue",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_recall(
        &self,
        Parameters(args): Parameters<RecallArgs>,
    ) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            json_rows(
                server
                    .cached_catalog_for_id(&args.issue_id)
                    .and_then(|(_, cat)| {
                        cat.service().recall(
                            &args.issue_id,
                            args.depth.unwrap_or(RECALL_DEFAULT_DEPTH),
                            args.excerpts.unwrap_or(false),
                        )
                    }),
            )
        })
        .await
    }

    #[tool(
        description = "Weigh an issue's ballots by who the group listens to (DeGroot averaging over the configured trust graph). Reports the count and the weighted position side by side, each agent's social power, and the two ways there is no consensus to report: a trust graph with more than one closed group, or one that never settles. Use it before acting on what a plurality looks like. Set `children` to roll up over a plan's children instead: that answers whether an epic can close, and it reports the children row by row rather than averaging them, because a split child has no position to fold in and an unvoted child is absent rather than neutral.",
        annotations(
            title = "Weighted consensus",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_consensus(
        &self,
        Parameters(args): Parameters<ConsensusArgs>,
    ) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            let children = args.children.unwrap_or(false);
            text(server.layout_for_id(&args.issue_id).and_then(|layout| {
                if children {
                    report::plan_consensus(&layout, &args.issue_id)
                } else {
                    report::consensus(&layout, &args.issue_id)
                }
            }))
        })
        .await
    }

    #[tool(
        description = "Every live claim, oldest first: who holds what issue, and for how long. `holder` is the command's `--by`. The rows are the JSON `vissue claims --json` prints.",
        annotations(title = "Live claims", read_only_hint = true, open_world_hint = false)
    )]
    async fn vissue_claims(
        &self,
        Parameters(args): Parameters<ClaimsArgs>,
    ) -> Result<CallToolResult, McpError> {
        // Callers already send `json`. The answer is the row array either way,
        // the same one `vissue claims --json` prints, so the flag does not
        // pick a second shape.
        let ClaimsArgs {
            holder,
            project,
            json: _accepted,
        } = args;
        let server = self.clone();
        self.run_blocking(move || {
            json_rows(server.claims_rows_cached(holder.as_deref(), project.as_deref()))
        })
        .await
    }

    #[tool(
        description = "Dated open work: deadlines and scheduled starts inside a horizon, overdue first.",
        annotations(
            title = "Dated open work",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_agenda(
        &self,
        Parameters(args): Parameters<AgendaArgs>,
    ) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        let days = args.days.unwrap_or(14);
        let project = args.project.clone();
        self.run_blocking(move || text(server.agenda_text(days, project.as_deref())))
            .await
    }

    #[tool(
        description = "Fold an inbox org file: each unstamped `* TODO` heading becomes an issue and the heading is stamped with the id in place.",
        annotations(
            title = "Fold an inbox file",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_fold(
        &self,
        Parameters(args): Parameters<FoldArgs>,
    ) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            let pref = server.router.route(&args.project);
            let res = ops::fold(&pref.layout, Path::new(&args.file), &pref.dir);
            server.invalidate_cache();
            text(res)
        })
        .await
    }

    #[tool(
        description = "Count issues, optionally filtered by project, state, or readiness.",
        annotations(title = "Count issues", read_only_hint = true, open_world_hint = false)
    )]
    async fn vissue_count(
        &self,
        Parameters(args): Parameters<CountArgs>,
    ) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            text(server.count_text(
                args.project.as_deref(),
                args.state.as_deref(),
                args.ready.unwrap_or(false),
            ))
        })
        .await
    }

    #[tool(
        description = "Substring search over ids, titles, properties, and bodies. `project` keeps one project's issues, on the tracker that project routes to, and `limit` defaults to the same 20 as `vissue search`. The hits are the JSON `vissue search --json` prints.",
        annotations(
            title = "Search the corpus",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_search(
        &self,
        Parameters(args): Parameters<SearchArgs>,
    ) -> Result<CallToolResult, McpError> {
        if args.query.trim().is_empty() {
            return Err(McpError::invalid_params(
                "search query must not be empty",
                Some(serde_json::json!({ "code": "invalid_query" })),
            ));
        }
        let limit = bound_row_limit("limit", args.limit.unwrap_or(SEARCH_DEFAULT_LIMIT))?;
        let server = self.clone();
        self.run_blocking(move || {
            json_rows(server.search_rows_cached(&args.query, limit, args.project.as_deref()))
        })
        .await
    }

    #[tool(
        description = "Explain bounded Org and lexical connections around an issue.",
        annotations(
            title = "Related issues",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_related(
        &self,
        Parameters(args): Parameters<RelatedArgs>,
    ) -> Result<CallToolResult, McpError> {
        let limit = bound_row_limit("limit", args.limit.unwrap_or(20))?;
        let server = self.clone();
        self.run_blocking(move || {
            text(
                server
                    .cached_catalog_for_id(&args.issue_id)
                    .and_then(|(_, cat)| {
                        report::related_in(
                            &cat.issues,
                            &args.issue_id,
                            args.depth.unwrap_or(2),
                            limit,
                            args.format.as_deref().unwrap_or("text"),
                        )
                    }),
            )
        })
        .await
    }

    #[tool(
        description = "List issues whose PARENT property matches this id. The rows are the JSON `vissue children --json` prints.",
        annotations(
            title = "Children of an issue",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_children(
        &self,
        Parameters(args): Parameters<IdArgs>,
    ) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            json_rows(
                server
                    .cached_catalog_for_id(&args.issue_id)
                    .and_then(|(_, cat)| cat.service().children(&args.issue_id)),
            )
        })
        .await
    }

    #[tool(
        description = "List issues that refer to this id through any relation, or that cite this deed accession.",
        annotations(title = "Backlinks", read_only_hint = true, open_world_hint = false)
    )]
    async fn vissue_backlinks(
        &self,
        Parameters(args): Parameters<IdArgs>,
    ) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || text(server.backlinks_text(&args.issue_id)))
            .await
    }

    #[tool(
        description = "Issues waiting on this id. Dependency hygiene alias for backlinks.",
        annotations(
            title = "Issues waiting on this",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_waiting_on(
        &self,
        Parameters(args): Parameters<IdArgs>,
    ) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            text(
                server
                    .cached_catalog_for_id(&args.issue_id)
                    .and_then(|(_, cat)| report::backlinks_in(&cat.issues, &args.issue_id)),
            )
        })
        .await
    }

    #[tool(
        description = "The first lines of an issue's file range. Credential-shaped text is returned, and the text starts with a [warn] line naming the marker.",
        annotations(title = "Body excerpt", read_only_hint = true, open_world_hint = false)
    )]
    async fn vissue_body_excerpt(
        &self,
        Parameters(args): Parameters<IdArgs>,
    ) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            let limits = vissue_core::catalog::ExcerptLimits::default();
            text(
                server
                    .cached_catalog_for_id(&args.issue_id)
                    .and_then(|(_, cat)| {
                        let excerpt = cat.service().excerpt_with(&args.issue_id, limits)?;
                        Ok(catalog::format_body_excerpt(&excerpt, limits))
                    }),
            )
        })
        .await
    }

    #[tool(
        description = "One issue's org text in full, untruncated. Credential-shaped text is returned as stored, and the result starts with a [warn] line naming the marker. Use this when handing an issue to someone as the thing to work from; body_excerpt is a capped preview.",
        annotations(
            title = "Full Org text",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_org(
        &self,
        Parameters(args): Parameters<IdArgs>,
    ) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            // The tool result is the only text a caller of this tool is shown.
            // stderr is not part of that result, so the label has to lead the
            // heading here. `show --org` and a satchel still write the heading
            // alone and put the same line on stderr.
            let org = server.issue_org(&args.issue_id);
            text(
                org.map(|org| match catalog::secret_warning(&args.issue_id, &org) {
                    Some(label) => format!("{label}\n{org}"),
                    None => org,
                }),
            )
        })
        .await
    }

    #[tool(
        description = "Children and blockers below an id. With no format, the JSON tree `vissue tree --json` prints. Pass format ascii or dot for that rendering.",
        annotations(
            title = "Tree below an id",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_tree(
        &self,
        Parameters(args): Parameters<TreeArgs>,
    ) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || match args.format.as_deref() {
            // Omitted format is the row answer, which is what `vissue tree --json`
            // prints. `json` is that same answer named as a format, for a caller
            // that always sends the field.
            None | Some("json") => json_rows(
                server
                    .cached_catalog_for_id(&args.issue_id)
                    .and_then(|(_, cat)| cat.service().tree(&args.issue_id)),
            ),
            Some(fmt) => text(
                server
                    .cached_catalog_for_id(&args.issue_id)
                    .and_then(|(_, cat)| report::tree_in(&cat.issues, &args.issue_id, fmt)),
            ),
        })
        .await
    }

    #[tool(
        description = "The blocker and parent graph as Graphviz DOT.",
        annotations(title = "Graph as DOT", read_only_hint = true, open_world_hint = false)
    )]
    async fn vissue_graph(
        &self,
        Parameters(args): Parameters<ProjectArgs>,
    ) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            text(
                server
                    .cached_catalog(&server.layout)
                    .and_then(|cat| report::graph_in(&cat.issues, args.project.as_deref())),
            )
        })
        .await
    }

    #[tool(
        description = "A markdown roadmap of active and closed work.",
        annotations(title = "Roadmap", read_only_hint = true, open_world_hint = false)
    )]
    async fn vissue_roadmap(
        &self,
        Parameters(args): Parameters<ProjectArgs>,
    ) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            text(
                server
                    .cached_catalog(&server.layout)
                    .and_then(|cat| report::roadmap_in(&cat.issues, args.project.as_deref())),
            )
        })
        .await
    }

    #[tool(
        description = "One JSON object per issue per line.",
        annotations(
            title = "Export as JSON lines",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_export(
        &self,
        Parameters(args): Parameters<ProjectArgs>,
    ) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            text(
                server
                    .cached_catalog(&server.layout)
                    .and_then(|cat| report::export_in(&cat.issues, args.project.as_deref())),
            )
        })
        .await
    }

    #[tool(
        description = "Validate the corpus: dangling edges, bad dates, duplicate ids.",
        annotations(
            title = "Validate the corpus",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_check(&self) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            text(
                server
                    .cached_catalog(&server.layout)
                    .and_then(|cat| report::check_in(&server.layout, &cat.issues))
                    .map(|found| found.text),
            )
        })
        .await
    }

    #[tool(
        description = "Rewrite files onto the Org / ELPA / vissue property split. Dry-run by default when dry_run is true.",
        annotations(
            title = "Rewrite property split",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_normalize(
        &self,
        Parameters(args): Parameters<NormalizeArgs>,
    ) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            let dry_run = args.dry_run.unwrap_or(false);
            let res = ops::normalize(&server.layout, args.project.as_deref(), dry_run);
            if !dry_run {
                server.invalidate_cache();
            }
            text(res)
        })
        .await
    }

    #[tool(
        description = "Checklist for agents and CI: stalled claims plus corpus validation.",
        annotations(
            title = "Hygiene checklist",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_hygiene(
        &self,
        Parameters(args): Parameters<HygieneArgs>,
    ) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            text(
                server.cached_catalog(&server.layout).and_then(|cat| {
                    agent::hygiene_in(&server.layout, &cat.issues, args.stale_days)
                }),
            )
        })
        .await
    }

    #[tool(
        description = "Content digest of the corpus: combined, per-project, issue count, generation.",
        annotations(
            title = "Corpus digest",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_digest(
        &self,
        Parameters(args): Parameters<DigestArgs>,
    ) -> Result<Json<vissue_core::digest::CorpusDigest>, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            structured(vissue_core::digest::corpus_digest(
                &server.layout,
                &args.projects.unwrap_or_default(),
            ))
        })
        .await
    }

    #[tool(
        description = "Check whether a mirror file's SYNC stamp still matches the tracker.",
        annotations(
            title = "Check a mirror stamp",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_mirror_check(
        &self,
        Parameters(args): Parameters<MirrorCheckArgs>,
    ) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            text(
                mirror::check(
                    &server.layout,
                    Path::new(&args.path),
                    &args.projects.unwrap_or_default(),
                )
                .map(|v| v.report),
            )
        })
        .await
    }

    #[tool(
        description = "Render a read-only projection of selected projects.",
        annotations(
            title = "Render a projection",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_mirror(
        &self,
        Parameters(args): Parameters<MirrorArgs>,
    ) -> Result<CallToolResult, McpError> {
        let format = match Format::parse(args.format.as_deref().unwrap_or("org")) {
            Ok(f) => f,
            Err(e) => return Err(McpError::invalid_params(format!("{e:#}"), None)),
        };
        let server = self.clone();
        self.run_blocking(move || {
            text(mirror::render(
                &server.layout,
                &args.projects.unwrap_or_default(),
                format,
                args.state.as_deref(),
            ))
        })
        .await
    }

    #[tool(
        description = "Change events with a sequence above `since`, plus the current generation.",
        annotations(
            title = "Change events",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_events(
        &self,
        Parameters(args): Parameters<EventsArgs>,
    ) -> Result<CallToolResult, McpError> {
        let limit = bound_row_limit("limit", args.limit.unwrap_or(50))?;
        let server = self.clone();
        self.run_blocking(move || {
            text(events::since_report(
                &server.layout,
                args.since.unwrap_or(0),
                limit,
            ))
        })
        .await
    }

    #[tool(
        description = "Append a manual event, waking pollers without editing an issue.",
        annotations(
            title = "Append an event",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn vissue_ping(
        &self,
        Parameters(args): Parameters<PingArgs>,
    ) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            let res = events::ping_report(&server.layout, args.detail.as_deref());
            server.invalidate_cache();
            text(res)
        })
        .await
    }

    #[tool(
        description = "The generation counter. Compare against the last value seen.",
        annotations(
            title = "Generation counter",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_gen(&self) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            text(Ok::<_, vissue_core::error::Error>(format!(
                "{}\n",
                events::generation(&server.layout)
            )))
        })
        .await
    }

    #[tool(
        description = "Report the server version and the resolved root and prefix.",
        annotations(
            title = "Server identity",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_identity(&self) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            text(Ok::<_, vissue_core::error::Error>(identity_report(
                &server.layout,
                &server.router,
            )))
        })
        .await
    }

    #[tool(
        description = "Transitive blocker ancestors, bounded by hop depth.",
        annotations(
            title = "Blocker ancestors",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_ancestors(
        &self,
        Parameters(args): Parameters<DepthArgs>,
    ) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            text(
                server
                    .cached_catalog_for_id(&args.issue_id)
                    .and_then(|(_, cat)| {
                        report::ancestors_in(&cat.issues, &args.issue_id, args.depth.unwrap_or(3))
                    }),
            )
        })
        .await
    }

    #[tool(
        description = "Issues transitively waiting on this id, bounded by hop depth.",
        annotations(
            title = "Transitive impact",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_impact(
        &self,
        Parameters(args): Parameters<DepthArgs>,
    ) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            text(
                server
                    .cached_catalog_for_id(&args.issue_id)
                    .and_then(|(_, cat)| {
                        report::impact_in(&cat.issues, &args.issue_id, args.depth.unwrap_or(3))
                    }),
            )
        })
        .await
    }

    #[tool(
        description = "Cycles in the blocker graph, or a line saying there are none.",
        annotations(
            title = "Blocker cycles",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_cycles(&self) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            text(
                server
                    .cached_catalog(&server.layout)
                    .and_then(|cat| report::cycles_in(&cat.issues)),
            )
        })
        .await
    }

    #[tool(
        description = "Pack a slice of the tracker into a directory somebody else can open: the issues named, everything they stand on, and the deed accessions their work produced. Deeds are named and not enclosed, because only the deed store can vouch for them; fill them with `deedar export --into <dir>/data/deeds -` and then seal. Reports what was packed and what came along that was not asked for.",
        annotations(
            title = "Pack a satchel",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_satchel(
        &self,
        Parameters(args): Parameters<SatchelArgs>,
    ) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            let slice = vissue_core::satchel::Slice {
                projects: args.projects.unwrap_or_default(),
                issues: args.issues.unwrap_or_default(),
            };
            text(
                vissue_core::satchel::pack(&server.layout, &slice, Path::new(&args.out))
                    .map(|report| report.render()),
            )
        })
        .await
    }

    #[tool(
        description = "Re-manifest a satchel over everything now in its payload. Run this after the deed store has filled in the deeds, because the manifest written at pack time covers only what the tracker wrote.",
        annotations(
            title = "Seal a satchel",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_satchel_seal(
        &self,
        Parameters(args): Parameters<SatchelDirArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run_blocking(move || {
            text(vissue_core::satchel::seal(Path::new(&args.dir)).map(|report| report.render()))
        })
        .await
    }

    #[tool(
        description = "Check a satchel that arrived: every file the manifest names is present and unchanged, and nothing in the payload is unaccounted for. Fails with what is wrong rather than a verdict.",
        annotations(
            title = "Check a satchel",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_satchel_verify(
        &self,
        Parameters(args): Parameters<SatchelDirArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run_blocking(move || {
            text(vissue_core::satchel::verify(Path::new(&args.dir)).map(|report| report.render()))
        })
        .await
    }

    #[tool(
        description = "Move an issue heading to another project file.",
        annotations(
            title = "Move to another project",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_refile(
        &self,
        Parameters(args): Parameters<RefileArgs>,
    ) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            let res = server.layout_for_id(&args.issue_id).and_then(|layout| {
                let dest = server.router.route(&args.to);
                ops::refile_to(&layout, &args.issue_id, &dest.layout, &dest.dir)
            });
            server.invalidate_cache();
            text(res)
        })
        .await
    }

    #[tool(
        description = "Block until the generation counter passes last, or until an issue is DONE or CANCELLED when until_terminal and id are set.",
        annotations(
            title = "Wait for a change",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_wait(
        &self,
        Parameters(args): Parameters<WaitArgs>,
    ) -> Result<CallToolResult, McpError> {
        if args.until_terminal.unwrap_or(false) && args.id.is_none() {
            return Err(McpError::invalid_params(
                "--until-terminal requires id",
                None,
            ));
        }
        let server = self.clone();
        calls::blocking(move || {
            if args.until_terminal.unwrap_or(false) {
                let Some(id) = args.id.as_deref() else {
                    return Err(McpError::invalid_params(
                        "--until-terminal requires id",
                        None,
                    ));
                };
                let layout = match server.layout_for_id(id) {
                    Ok(layout) => layout,
                    Err(e) => return text(Err(e)),
                };
                return text(
                    events::wait_until_terminal(
                        &layout,
                        id,
                        args.poll_ms.unwrap_or(200),
                        args.timeout_ms.unwrap_or(10_000),
                    )
                    .map(|outcome| match outcome {
                        events::TerminalWait::Done { generation } => {
                            format!("DONE {generation}\n")
                        }
                        events::TerminalWait::Cancelled { generation } => {
                            format!("CANCELLED {generation}\n")
                        }
                        events::TerminalWait::Timeout { generation, state } => {
                            format!("TIMEOUT {state} {generation}\n")
                        }
                    }),
                );
            }
            let last = args.last.unwrap_or(0);
            text(
                events::wait_generation(
                    &server.layout,
                    last,
                    args.poll_ms.unwrap_or(200),
                    args.timeout_ms.unwrap_or(10_000),
                )
                .map(|generation| {
                    let timed_out = if generation <= last { " timeout" } else { "" };
                    format!("{generation}{timed_out}\n")
                }),
            )
        })
        .await
    }

    #[tool(
        description = "The identity a claim would record.",
        annotations(
            title = "Claiming identity",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_whoami(&self) -> Result<CallToolResult, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            text(Ok::<_, vissue_core::error::Error>(format!(
                "{}\n",
                vissue_core::config::identity(&server.layout)
            )))
        })
        .await
    }

    #[tool(
        description = "Compute a deterministic wave and resource-conflict execution plan over open issues using CPM critical paths, :FILES:/:TARGET: scope fencing, :ORDERED: sibling edges, and active claim holds. Returns ScheduleView JSON.",
        annotations(
            title = "Wave execution schedule",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_schedule(
        &self,
        Parameters(args): Parameters<ScheduleArgs>,
    ) -> Result<Json<vissue_core::schedule::ScheduleView>, McpError> {
        let unscoped = match args.unscoped.as_deref() {
            Some(raw) => vissue_core::schedule::UnscopedMode::parse(raw)
                .map_err(|e| McpError::invalid_params(format!("{e}"), None))?,
            None => vissue_core::schedule::UnscopedMode::Warn,
        };
        let server = self.clone();
        self.run_blocking(move || {
            let (recs, resolved_project) = server
                .collect_visible_recs_cached(args.project.as_deref())
                .map_err(|e| McpError::internal_error(format!("{e}"), None))?;
            let defaults = vissue_core::schedule::ScheduleOpts::default();
            let opts = vissue_core::schedule::ScheduleOpts {
                project: resolved_project,
                workers: args.workers.unwrap_or(defaults.workers),
                group_subtrees: args.group_subtrees.unwrap_or(defaults.group_subtrees),
                unscoped,
                fence_active_claims: args
                    .fence_active_claims
                    .unwrap_or(defaults.fence_active_claims),
            };
            Ok(Json(vissue_core::schedule::plan_schedule(&recs, &opts)))
        })
        .await
    }

    #[tool(
        description = "Analyze structural bottlenecks over open blocker edges: CPM critical path, Brandes directed betweenness centrality, and Tarjan articulation points. Returns BottleneckReport JSON.",
        annotations(
            title = "Dependency bottlenecks",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn vissue_bottlenecks(
        &self,
        Parameters(args): Parameters<ProjectArgs>,
    ) -> Result<Json<vissue_core::analytics::BottleneckReport>, McpError> {
        let server = self.clone();
        self.run_blocking(move || {
            let (recs, resolved_project) = server
                .collect_visible_recs_cached(args.project.as_deref())
                .map_err(|e| McpError::internal_error(format!("{e}"), None))?;
            Ok(Json(vissue_core::analytics::analyze_bottlenecks(
                &recs,
                resolved_project.as_deref(),
            )))
        })
        .await
    }
}

fn create_routed(
    router: &Router,
    project: &str,
    title: &str,
    opts: CreateOpts<'_>,
) -> vissue_core::Result<String> {
    let pref = router.route(project);
    let twins = router.extra_id_paths_for(&pref.dir);
    let opts = CreateOpts {
        extra_id_paths: &twins,
        ..opts
    };
    ops::create(&pref.layout, &pref.dir, title, opts)
}

/// Hits `vissue search` returns when `--limit` is omitted. The command's
/// default is 20, and the tool uses that cap so an omitted limit is the same
/// answer.
const SEARCH_DEFAULT_LIMIT: usize = 20;

/// Hops `vissue recall` walks when `--depth` is omitted. One hop is the
/// command's default: a deed names its own sources, so a further hop repeats
/// a walk the deed store already does.
const RECALL_DEFAULT_DEPTH: usize = 1;

/// Narrowing applied after the frontier is known, the same way `vissue list`
/// and `vissue ready` apply `--unclaimed`, `--claimed-by`, `--parent`,
/// `--tag`, and `--limit`.
struct Narrow {
    unclaimed: bool,
    claimed_by: Option<String>,
    parent: Option<String>,
    tags: Vec<String>,
    limit: Option<usize>,
}

fn narrow(
    unclaimed: Option<bool>,
    claimed_by: Option<String>,
    parent: Option<String>,
    tag: Option<Vec<String>>,
    limit: Option<usize>,
) -> Narrow {
    Narrow {
        unclaimed: unclaimed.unwrap_or(false),
        claimed_by,
        parent,
        tags: tag.unwrap_or_default(),
        limit,
    }
}

impl Narrow {
    fn is_set(&self) -> bool {
        self.unclaimed
            || self.claimed_by.is_some()
            || self.parent.is_some()
            || !self.tags.is_empty()
            || self.limit.is_some()
    }

    /// A heading tag matches case-insensitively, and every requested tag has
    /// to be on the heading. That is the command's `--tag` repeated.
    fn keep(&self, row: &IssueRow, org_tags: Option<&[String]>) -> bool {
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
            let Some(held) = org_tags else {
                return false;
            };
            if !self
                .tags
                .iter()
                .all(|want| held.iter().any(|tag| tag.eq_ignore_ascii_case(want)))
            {
                return false;
            }
        }
        true
    }
}

/// A read's JSON rows, as text and as structured content.
fn json_rows<T: serde::Serialize>(
    result: vissue_core::Result<T>,
) -> Result<CallToolResult, McpError> {
    let value = result.map_err(tool_error)?;
    let json = serde_json::to_value(&value)
        .map_err(|err| McpError::internal_error(format!("{err}"), None))?;
    Ok(CallToolResult::structured(json))
}

fn identity_report(layout: &Layout, router: &Router) -> String {
    let mut out = format!(
        "vissue-mcp {}\nprotocol: {}\nroot:   {}\nprefix: {}\nroot={}\nprefix={}\n",
        env!("CARGO_PKG_VERSION"),
        vissue_core::org::PROTOCOL_VERSION,
        layout.root().display(),
        layout.prefix(),
        layout.root().display(),
        layout.prefix()
    );
    if let Ok(prefs) = router.visible_projects() {
        for pref in prefs {
            if pref.key == pref.dir
                && pref.layout.root() == layout.root()
                && pref.layout.prefix() == layout.prefix()
            {
                continue;
            }
            out.push_str(&format!(
                "route: {} -> {} {} {}\n",
                pref.key,
                pref.layout.root().display(),
                pref.layout.prefix(),
                pref.dir
            ));
        }
    }
    out
}

/// The scheme issues are addressable under.
const SCHEME: &str = "vissue";

/// Org text, which is what every resource here is.
const ORG: &str = "text/x-org";

/// How long a resource result stays fresh. Issues change with every note, so
/// nothing is cached; MCP protocol 2026-07-28 requires the caching fields on
/// every cacheable result.
const RESOURCE_TTL_MS: u64 = 0;

fn collect_list_rows(
    svc: &CatalogService<'_>,
    dir: &str,
    state: Option<&str>,
    ready_only: bool,
    narrow: &Narrow,
    narrowed: bool,
    rows: &mut Vec<IssueRow>,
) -> vissue_core::Result<()> {
    let q = ListQuery {
        project: Some(dir.to_string()),
        state: state.map(str::to_string),
        ready: ready_only,
        ..ListQuery::default()
    };
    for row in svc.issues_rows(q)? {
        if !narrowed {
            rows.push(row);
            continue;
        }
        let tags = svc
            .record_by_id(&row.id)
            .map(|rec| rec.heading.org_tags.as_slice());
        if narrow.keep(&row, tags) {
            rows.push(row);
        }
    }
    Ok(())
}

impl VissueServer {
    fn cache_key(layout: &Layout) -> PathBuf {
        let path = layout.projects_dir();
        path.canonicalize().unwrap_or(path)
    }

    fn lookup_fresh(&self, layout: &Layout) -> vissue_core::Result<Option<CachedCatalog>> {
        let key = Self::cache_key(layout);
        let generation = events::generation(layout);
        let mtimes = collect_mtimes(layout)?;
        let guard = self
            .cache
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(guard
            .get(&key)
            .filter(|entry| entry.generation == generation && entry.mtimes == mtimes)
            .cloned())
    }

    fn cached_catalog(&self, layout: &Layout) -> vissue_core::Result<CachedCatalog> {
        if let Some(hit) = self.lookup_fresh(layout)? {
            return Ok(hit);
        }
        let _load = self
            .loads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(hit) = self.lookup_fresh(layout)? {
            return Ok(hit);
        }
        let key = Self::cache_key(layout);
        let generation = events::generation(layout);
        let mtimes = collect_mtimes(layout)?;
        let issues = Arc::new(catalog::load_recs(layout)?);
        let by_id = Arc::new(catalog::index_by_id(&issues));
        let fresh = CachedCatalog {
            generation,
            mtimes: mtimes.clone(),
            issues,
            by_id,
        };
        // A write that landed during the read changed the stamp. Keep the
        // bytes for this caller and leave them out of the map, so the next
        // call reloads instead of trusting a torn snapshot.
        let generation_now = events::generation(layout);
        let mtimes_now = collect_mtimes(layout)?;
        if generation_now == generation && mtimes_now == mtimes {
            let mut guard = self
                .cache
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(existing) = guard.get(&key)
                && existing.generation == generation
                && existing.mtimes == mtimes
            {
                return Ok(existing.clone());
            }
            guard.insert(key, fresh.clone());
        }
        Ok(fresh)
    }

    fn cached_catalog_for_id(&self, id: &str) -> vissue_core::Result<(Layout, CachedCatalog)> {
        checked_issue_id(id)?;
        if self.router.unique_layouts().len() == 1 {
            let cat = self.cached_catalog(&self.layout)?;
            if !cat.by_id.contains_key(id) {
                return Err(Error::IssueNotFound { id: id.to_string() });
            }
            return Ok((self.layout.clone(), cat));
        }
        let layout = self.router.find_by_id(id)?.layout;
        let cat = self.cached_catalog(&layout)?;
        Ok((layout, cat))
    }

    /// Run a tool's work off the async threads; see [`Calls::run`].
    async fn run_blocking<T, F>(&self, f: F) -> Result<T, McpError>
    where
        T: Send + 'static,
        F: FnOnce() -> Result<T, McpError> + Send + 'static,
    {
        self.calls.run(f).await
    }

    /// Give the memory of the last calls back each time the server has been
    /// without one for `quiet`: the resident catalogs, and the pages the
    /// allocator kept.
    pub async fn release_when_quiet(&self, quiet: std::time::Duration) {
        self.calls
            .when_quiet(quiet, || {
                self.invalidate_cache();
                calls::return_free_pages();
            })
            .await;
    }

    fn invalidate_cache(&self) {
        let mut guard = self
            .cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.clear();
    }

    /// Every visible project, each distinct layout loaded once from the
    /// resident cache and sharing one indexed [`CatalogService`], in visible
    /// order.
    fn visit_cached_services(
        &self,
        mut f: impl for<'a, 'b> FnMut(&'a CatalogService<'b>, &'a str) -> vissue_core::Result<()>,
    ) -> vissue_core::Result<()> {
        let prefs = self.router.visible_projects()?;
        let mut loaded: Vec<(Layout, CachedCatalog)> = Vec::new();
        for pref in &prefs {
            if loaded.iter().any(|(layout, _)| layout == &pref.layout) {
                continue;
            }
            loaded.push((pref.layout.clone(), self.cached_catalog(&pref.layout)?));
        }
        let services: Vec<(&Layout, CatalogService<'_>)> = loaded
            .iter()
            .map(|(layout, cat)| (layout, cat.service()))
            .collect();
        for pref in &prefs {
            let (_, svc) = services
                .iter()
                .find(|(layout, _)| *layout == &pref.layout)
                .ok_or_else(|| Error::Other(anyhow::anyhow!("layout missing from loaded cache")))?;
            f(svc, &pref.dir)?;
        }
        Ok(())
    }

    /// `list` or `ready`, including the row filters, served from the resident
    /// cache. With no narrowing set, the rows are the per-project concatenation
    /// `vissue list --json` prints.
    fn list_rows_cached(
        &self,
        project: Option<&str>,
        state: Option<&str>,
        ready_only: bool,
        narrow: Narrow,
    ) -> vissue_core::Result<Vec<IssueRow>> {
        let narrowed = narrow.is_set();
        let mut rows = Vec::new();
        if let Some(name) = project {
            let pref = self.router.route(name);
            let cat = self.cached_catalog(&pref.layout)?;
            collect_list_rows(
                &cat.service(),
                &pref.dir,
                state,
                ready_only,
                &narrow,
                narrowed,
                &mut rows,
            )?;
        } else {
            self.visit_cached_services(|svc, dir| {
                collect_list_rows(svc, dir, state, ready_only, &narrow, narrowed, &mut rows)
            })?;
            if narrowed {
                // No project was named, so `--limit` cuts the most urgent rows
                // across projects. The command sorts by priority only, and the
                // sort is stable, so equal priorities keep the per-project order.
                rows.sort_by(|a, b| a.priority.cmp(&b.priority));
            }
        }
        if let Some(n) = narrow.limit {
            rows.truncate(n);
        }
        Ok(rows)
    }

    /// Load visible issue records from the resident cache for one project (when
    /// named) or every visible project.
    fn collect_visible_recs_cached(
        &self,
        project: Option<&str>,
    ) -> vissue_core::Result<(Vec<IssueRec>, Option<String>)> {
        if let Some(name) = project {
            let pref = self.router.route(name);
            let cat = self.cached_catalog(&pref.layout)?;
            let recs = cat
                .issues
                .iter()
                .filter(|rec| rec.project.eq_ignore_ascii_case(&pref.dir))
                .cloned()
                .collect();
            return Ok((recs, Some(pref.dir)));
        }
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        self.visit_cached_services(|svc, dir| {
            for rec in svc.records() {
                if rec.project.eq_ignore_ascii_case(dir) && seen.insert(rec.heading.id.clone()) {
                    out.push(rec.clone());
                }
            }
            Ok(())
        })?;
        Ok((out, None))
    }

    /// Live claims in the order `vissue claims --json` prints them: one project
    /// when one is named, otherwise each visible project oldest-first, projects
    /// in visible order.
    fn claims_rows_cached(
        &self,
        holder: Option<&str>,
        project: Option<&str>,
    ) -> vissue_core::Result<Vec<ClaimRow>> {
        if let Some(name) = project {
            let pref = self.router.route(name);
            let cat = self.cached_catalog(&pref.layout)?;
            return cat.service().claims(holder, Some(&pref.dir));
        }
        let mut rows = Vec::new();
        self.visit_cached_services(|svc, dir| {
            rows.extend(svc.claims(holder, Some(dir))?);
            Ok(())
        })?;
        Ok(rows)
    }

    /// Search hits in the order `vissue search --json` prints them.
    ///
    /// A named project is the directory the route stores, which is not always
    /// the key the caller typed. With no project, every tracker is one list
    /// under one limit.
    fn search_rows_cached(
        &self,
        query: &str,
        limit: usize,
        project: Option<&str>,
    ) -> vissue_core::Result<Vec<SearchHit>> {
        if !self.router.is_routed() && project.is_none() {
            let cat = self.cached_catalog(&self.layout)?;
            return cat.service().search(query, limit);
        }
        let (recs, _) = self.collect_visible_recs_cached(project)?;
        CatalogService::from_recs(&recs).search(query, limit)
    }

    fn agenda_text(&self, days: i64, project: Option<&str>) -> vissue_core::Result<String> {
        if !self.router.is_routed() {
            let cat = self.cached_catalog(&self.layout)?;
            return report::agenda_in(&cat.issues, days, project);
        }
        if let Some(name) = project {
            let pref = self.router.route(name);
            let cat = self.cached_catalog(&pref.layout)?;
            return report::agenda_in(&cat.issues, days, Some(&pref.dir));
        }
        let (recs, _) = self.collect_visible_recs_cached(None)?;
        report::agenda_in(&recs, days, None)
    }

    fn count_text(
        &self,
        project: Option<&str>,
        state: Option<&str>,
        ready: bool,
    ) -> vissue_core::Result<String> {
        if !self.router.is_routed() {
            let cat = self.cached_catalog(&self.layout)?;
            return report::count_in(&cat.issues, project, state, ready);
        }
        let (recs, _) = self.collect_visible_recs_cached(project)?;
        report::count_in(&recs, None, state, ready)
    }

    /// Keep projected reads separate from the catalog used for mutations.
    fn issue_org(&self, id: &str) -> vissue_core::Result<String> {
        match self.cached_catalog_for_id(id) {
            Ok((_, cat)) => agent::org_text_in(&cat.issues, id),
            Err(err @ Error::IssueNotFound { .. }) => {
                vissue_core::projection::find_in_mirrors(self.layout.root(), id)
                    .map(|(_, org)| org)
                    .ok_or(err)
            }
            Err(err) => Err(err),
        }
    }

    /// One issue's org text, addressed rather than queried.
    fn read_issue(&self, id: &str) -> Result<String, McpError> {
        self.issue_org(id)
            .map_err(|e| McpError::resource_not_found(format!("{e}"), None))
    }

    /// Ids matching what has been typed, by id prefix then by title.
    fn complete_issue_ids(&self, typed: &str) -> Result<Vec<String>, McpError> {
        let typed = typed.to_ascii_lowercase();
        let mut hit: Vec<String> = Vec::new();
        self.visit_cached_services(|svc, dir| {
            for rec in svc.records() {
                if !vissue_core::store::project_selected(&rec.project, Some(dir)) {
                    continue;
                }
                let id = rec.heading.id.to_ascii_lowercase();
                if typed.is_empty()
                    || id.starts_with(&typed)
                    || rec.heading.title.to_ascii_lowercase().contains(&typed)
                {
                    hit.push(rec.heading.id.clone());
                }
            }
            Ok(())
        })
        .map_err(|e| McpError::internal_error(format!("{e}"), None))?;
        hit.sort_unstable();
        hit.dedup();
        Ok(hit)
    }

    /// Which list a completion is drawn from.
    fn complete_projects(&self, prefix: &str) -> Result<Vec<String>, McpError> {
        let prefix = prefix.to_ascii_lowercase();
        // A comma separated argument completes its last field, because that is
        // the one the caller is typing.
        let tail = prefix.rsplit(',').next().unwrap_or_default().trim();
        let mut hit: Vec<String> = self
            .router
            .visible_projects()
            .map_err(|e| McpError::internal_error(format!("{e}"), None))?
            .into_iter()
            .map(|p| p.key)
            .filter(|key| key.to_ascii_lowercase().starts_with(tail))
            .collect();
        hit.sort_unstable();
        hit.dedup();
        Ok(hit)
    }

    /// One project's issues, as the org a reader would open.
    fn read_project(&self, project: &str) -> Result<String, McpError> {
        let pref = self.router.route(project);
        mirror::render(
            &pref.layout,
            std::slice::from_ref(&pref.dir),
            Format::Org,
            None,
        )
        .map_err(|e| McpError::resource_not_found(format!("{e}"), None))
    }
}

#[tool_handler]
#[prompt_handler(router = Self::prompt_router())]
impl ServerHandler for VissueServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .enable_prompts()
                .enable_completions()
                .build(),
        )
        .with_server_info(Implementation::new("vissue", env!("CARGO_PKG_VERSION")))
        .with_instructions(
            "An issue is addressable at vissue://issue/<id> and a project at \
             vissue://project/<name>. Read those rather than calling a tool when \
             what you want is the text; the tools answer questions the text does \
             not, like what is ready or what blocks what. The tracker is one of \
             the seat's stores: when the ljos server is present, read \
             ljos://protocol first and open work with ljos_sitting, vote with \
             ljos_vote and settle with ljos_consensus, so the pack's trust rows \
             and personas weigh the ballots; vissue_consensus alone settles under \
             the tracker's own configuration.",
        )
    }

    /// The projects; issues arrive through the template instead of a listing.
    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        let server = self.clone();
        let projects = self
            .run_blocking(move || {
                server
                    .router
                    .visible_projects()
                    .map_err(|e| McpError::internal_error(format!("{e}"), None))
            })
            .await?;
        Ok(ListResourcesResult::with_all_items(
            projects
                .into_iter()
                .map(|p| {
                    let mut resource =
                        Resource::new(format!("{SCHEME}://project/{}", p.key), p.key.clone());
                    resource.title = Some(format!("{} issues", p.key));
                    resource.description = Some(format!("Every issue in the {} project.", p.key));
                    resource.mime_type = Some(ORG.to_string());
                    resource
                })
                .collect(),
        )
        .with_ttl_ms(RESOURCE_TTL_MS)
        .with_cache_scope(CacheScope::Private))
    }

    /// The pattern one issue is addressed by.
    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<ListResourceTemplatesResult, McpError> {
        let mut template =
            ResourceTemplate::new(format!("{SCHEME}://issue/{{id}}"), "issue".to_string());
        template.title = Some("One issue".to_string());
        template.description =
            Some(
                "The org text of one issue, by id. The org bytes are the heading. When it looks like credential material, a second content item carries the [warn] line."
                    .to_string(),
            );
        template.mime_type = Some(ORG.to_string());
        Ok(ListResourceTemplatesResult::with_all_items(vec![template])
            .with_ttl_ms(RESOURCE_TTL_MS)
            .with_cache_scope(CacheScope::Private))
    }

    /// Complete the id or project a template or prompt asks for: id prefix,
    /// then title; capped at the spec's hundred with `has_more` set.
    async fn complete(
        &self,
        request: CompleteRequestParams,
        _context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<CompleteResult, McpError> {
        let wants = &request.argument.name;
        let asking_for = match &request.r#ref {
            // The one template, whose only argument is an id.
            Reference::Resource(template)
                if template.uri.starts_with(&format!("{SCHEME}://issue/")) && wants == "id" =>
            {
                Wanted::Issue
            }
            // A prompt names its arguments, so the argument name is what says
            // which list to draw from rather than the prompt it belongs to.
            Reference::Prompt(_) if wants == "issue" || wants == "issues" => Wanted::Issue,
            Reference::Prompt(_) if wants == "project" || wants == "projects" => Wanted::Project,
            _ => return Ok(CompleteResult::default()),
        };
        let server = self.clone();
        let value = request.argument.value;
        let mut hit = self
            .run_blocking(move || match asking_for {
                Wanted::Issue => server.complete_issue_ids(&value),
                Wanted::Project => server.complete_projects(&value),
            })
            .await?;
        let total = hit.len();
        hit.truncate(CompletionInfo::MAX_VALUES);
        let more = total > hit.len();
        let mut completion =
            CompletionInfo::new(hit).map_err(|e| McpError::internal_error(e, None))?;
        completion.total = u32::try_from(total).ok();
        completion.has_more = Some(more);
        Ok(CompleteResult::new(completion))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        let uri = request.uri.clone();
        let server = self.clone();
        let (text, warning) = self
            .run_blocking(move || {
                let rest = uri.strip_prefix(&format!("{SCHEME}://")).ok_or_else(|| {
                    McpError::resource_not_found(format!("not a {SCHEME} uri: {uri}"), None)
                })?;
                match rest.split_once('/') {
                    Some(("issue", id)) if !id.is_empty() => {
                        let text = server.read_issue(id)?;
                        // The org item stays the heading. The label is a second
                        // item, because vissue_show sends a reader here for the
                        // text and that reader is not shown stderr.
                        let warning = catalog::secret_warning(id, &text);
                        Ok((text, warning))
                    }
                    Some(("project", project)) if !project.is_empty() => {
                        Ok((server.read_project(project)?, None))
                    }
                    _ => Err(McpError::resource_not_found(
                        format!("{uri} names neither an issue nor a project"),
                        None,
                    )),
                }
            })
            .await?;
        let mut contents = vec![ResourceContents::TextResourceContents {
            uri: request.uri.clone(),
            mime_type: Some(ORG.to_string()),
            text,
            meta: None,
        }];
        if let Some(label) = warning {
            contents.push(ResourceContents::TextResourceContents {
                uri: request.uri,
                mime_type: Some("text/plain".to_string()),
                text: label,
                meta: None,
            });
        }
        Ok(ReadResourceResult::new(contents)
            .with_ttl_ms(RESOURCE_TTL_MS)
            .with_cache_scope(CacheScope::Private)
            .into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vissue_core::config::DEFAULT_PREFIX;

    #[tokio::test]
    async fn pending_issues_read_through_the_tools_and_resource_only() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), DEFAULT_PREFIX);
        std::fs::create_dir_all(layout.projects_dir()).unwrap();
        std::fs::write(
            dir.path().join("vissue.toml"),
            r#"[[projection.board]]
project = "alpha"
source = "upstream"
mirror = "mirror.org"
inbox = "inbox.org"
"#,
        )
        .unwrap();
        let org = "* TODO [#A] Read me\n:PROPERTIES:\n:ID: alpha-1234\n:END:\nBody.\n";
        let inbox = dir.path().join("inbox.org");
        let server = VissueServer::with_layout(layout);
        let id = "alpha-1234";
        let args = || {
            Parameters(IdArgs {
                issue_id: id.into(),
            })
        };
        assert!(server.read_issue(id).is_err());
        std::fs::write(&inbox, format!("#+TITLE: Inbox\n{org}")).unwrap();
        assert_eq!(server.read_issue(id).unwrap(), org);
        let shown = server.vissue_show(args()).await.unwrap().0;
        assert_eq!(shown.id, id);
        assert_eq!(shown.title, "Read me");
        assert_eq!(shown.priority, "A");
        assert_eq!((shown.line_start, shown.line_end), (2, 6));
        assert!(shown.file.ends_with("inbox.org:2-6"));
        let output = server.vissue_org(args()).await.unwrap();
        assert_eq!(output.content[0].as_text().unwrap().text, org);
        assert!(matches!(
            server.layout_for_id(id),
            Err(Error::IssueNotFound { .. })
        ));
        assert_eq!(
            std::fs::read_to_string(&inbox).unwrap(),
            format!("#+TITLE: Inbox\n{org}")
        );
        std::fs::write(&inbox, org.replace("* TODO", "* DONE")).unwrap();
        assert!(server.vissue_show(args()).await.is_err());
        assert!(server.read_issue(id).is_err());
    }

    /// The tools an agent uses to work a node: recall before, deed after.
    #[tokio::test]
    async fn the_working_set_reaches_the_tool_surface() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), DEFAULT_PREFIX);
        std::fs::create_dir_all(layout.projects_dir()).unwrap();
        ops::create(
            &layout,
            "keys",
            "catalog the actions",
            CreateOpts::default(),
        )
        .unwrap();
        ops::create(&layout, "keys", "write the schema", CreateOpts::default()).unwrap();
        let id_of = |title: &str| -> String {
            vissue_core::store::load_all(&layout)
                .unwrap()
                .into_iter()
                .find(|(_, h)| h.title == title)
                .map(|(_, h)| h.id)
                .expect("issue")
        };
        let first = id_of("catalog the actions");
        let second = id_of("write the schema");
        ops::update(&layout, &second, None, None, Some(&first), None).unwrap();

        let server = VissueServer::with_layout(layout.clone());
        let cited = server
            .vissue_deed(Parameters(DeedArgs {
                issue_id: first.clone(),
                add: Some(vec!["deed-file-catalog".into()]),
                remove: None,
            }))
            .await
            .unwrap();
        assert_eq!(cited.is_error, Some(false));

        let recalled = server
            .vissue_recall(Parameters(RecallArgs {
                issue_id: second.clone(),
                depth: None,
                excerpts: None,
            }))
            .await
            .unwrap();
        assert_eq!(recalled.is_error, Some(false));
        let rendered = format!("{:?}", recalled.content);
        assert!(
            rendered.contains("deed-file-catalog"),
            "the input's product is what the next unit opens: {rendered}"
        );

        // A citation nothing can resolve is an error the agent sees, not a
        // value the heading quietly keeps.
        let refused = server
            .vissue_deed(Parameters(DeedArgs {
                issue_id: first,
                add: Some(vec!["/tmp/note.md".into()]),
                remove: None,
            }))
            .await;
        let message = refused.expect_err("a path is not an accession").message;
        assert!(message.contains("not a deed accession"), "{message}");
    }

    /// Reject moves work to an existing heading, to a successor created in a
    /// named project, and refuses a call that names neither.
    #[tokio::test]
    async fn reject_routes_to_an_existing_heading_or_a_new_successor() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), DEFAULT_PREFIX);
        std::fs::create_dir_all(layout.projects_dir()).unwrap();
        let quiet = CreateOpts {
            quiet: true,
            ..Default::default()
        };
        let mint = |title: &str| {
            ops::create(&layout, "keys", title, quiet)
                .unwrap()
                .trim()
                .to_string()
        };
        let (dup, kept, moved, stuck) = (mint("dup"), mint("kept"), mint("moved"), mint("stuck"));
        let server = VissueServer::with_layout(layout.clone());

        let onto = server
            .vissue_reject(Parameters(RejectArgs {
                issue_id: dup.clone(),
                to: Some(kept.clone()),
                project: None,
                title: None,
                reason: Some("same work as the kept one".into()),
            }))
            .await
            .unwrap();
        assert_eq!(onto.is_error, Some(false));

        let successor = server
            .vissue_reject(Parameters(RejectArgs {
                issue_id: moved.clone(),
                to: None,
                project: Some("locks".into()),
                title: Some("moved into locks".into()),
                reason: None,
            }))
            .await
            .unwrap();
        assert_eq!(successor.is_error, Some(false));
        let all = vissue_core::store::load_all(&layout).unwrap();
        assert!(
            all.iter().any(|(_, h)| h.title == "moved into locks"),
            "the successor was created"
        );
        let state_of = |id: &str| {
            all.iter()
                .find(|(_, h)| h.id == id)
                .map(|(_, h)| h.state.clone())
                .unwrap()
        };
        assert_eq!(state_of(&dup), "CANCELLED");
        assert_eq!(state_of(&moved), "CANCELLED");

        let refused = server
            .vissue_reject(Parameters(RejectArgs {
                issue_id: stuck,
                to: None,
                project: None,
                title: None,
                reason: None,
            }))
            .await
            .expect_err("no destination");
        assert!(
            refused.message.contains("--to DST or --project"),
            "{}",
            refused.message
        );
    }

    /// The consensus tool answers on an unconfigured tracker, where it is the
    /// tally as shares, and says so.
    #[tokio::test]
    async fn the_consensus_tool_answers_without_trust_configured() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), DEFAULT_PREFIX);
        std::fs::create_dir_all(layout.projects_dir()).unwrap();
        ops::create(&layout, "api", "ship it?", CreateOpts::default()).unwrap();
        let id = vissue_core::store::load_all(&layout).unwrap()[0]
            .1
            .id
            .clone();
        for (agent, choice) in [("a", "ship"), ("b", "ship"), ("c", "hold")] {
            ops::vote(&layout, &id, Some(choice), agent).unwrap();
        }

        let server = VissueServer::with_layout(layout);
        let weighed = server
            .vissue_consensus(Parameters(ConsensusArgs {
                issue_id: id,
                children: None,
            }))
            .await
            .unwrap();
        assert_eq!(weighed.is_error, Some(false));
        let rendered = format!("{:?}", weighed.content);
        assert!(rendered.contains("trust default"), "{rendered}");
        assert!(rendered.contains("holds: ship"), "{rendered}");
    }

    #[tokio::test]
    async fn tools_answer_against_a_temporary_layout() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), DEFAULT_PREFIX);
        std::fs::create_dir_all(layout.projects_dir()).unwrap();
        ops::create(&layout, "sample", "first", CreateOpts::default()).unwrap();

        let server = VissueServer::with_layout(layout);
        // The rows come back as rows. Reading a field is a stronger check
        // than an error flag: it fails if the shape moves, not only if the
        // call does.
        let listed = server
            .vissue_list(Parameters(ListArgs {
                project: None,
                state: None,
                ..Default::default()
            }))
            .await
            .unwrap();
        assert_eq!(listed.0.len(), 1, "{:?}", listed.0);
        assert_eq!(listed.0[0].project, "sample");
        assert_eq!(listed.0[0].state, "TODO");

        let counted = server
            .vissue_count(Parameters(CountArgs {
                project: None,
                state: None,
                ready: Some(true),
            }))
            .await
            .unwrap();
        assert_eq!(counted.is_error, Some(false));
    }

    /// The tools that write, exercised in the order an agent uses them.
    #[tokio::test]
    async fn the_write_tools_carry_their_arguments_through_to_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), DEFAULT_PREFIX);
        std::fs::create_dir_all(layout.projects_dir()).unwrap();
        let server = VissueServer::with_layout(layout.clone());

        let made = server
            .vissue_create(Parameters(CreateArgs {
                project: "atlas".into(),
                title: "Rotate the signing key".into(),
                priority: Some("A".into()),
                issue_type: Some("chore".into()),
                tags: Some("ops,security".into()),
                parent: None,
                body: Some("The old one expires this quarter.".into()),
                deadline: Some("[2026-06-30]".into()),
                scheduled: None,
                files: None,
                effort: None,
            }))
            .await
            .unwrap();
        assert_eq!(made.is_error, Some(false));

        let file = std::fs::read_to_string(layout.project_issues_path("atlas")).unwrap();
        assert!(
            file.contains("DEADLINE") && file.contains("2026-06-30"),
            "the tool accepted a deadline and did not write it: {file}"
        );
        assert!(file.contains("Rotate the signing key"), "{file}");
        assert!(file.contains("[#A]"), "priority not carried: {file}");
        assert!(file.contains(":TYPE:       chore"), "{file}");
        assert!(
            file.contains("expires this quarter"),
            "body missing: {file}"
        );
        assert!(
            file.contains(":ops:") && file.contains(":security:"),
            "{file}"
        );

        let id = file
            .lines()
            .find_map(|l| l.trim().strip_prefix(":ID:"))
            .map(|s| s.trim().to_string())
            .expect("an id");

        // Claim, then note: neither may disturb the other's stamp.
        assert_eq!(
            server
                .vissue_claim(Parameters(ClaimArgs {
                    issue_id: id.clone(),
                    force: None,
                }))
                .await
                .unwrap()
                .is_error,
            Some(false)
        );
        assert_eq!(
            server
                .vissue_note(Parameters(NoteArgs {
                    issue_id: id.clone(),
                    text: "waiting on the vault rotation window".into(),
                }))
                .await
                .unwrap()
                .is_error,
            Some(false)
        );
        assert_eq!(
            server
                .vissue_release(Parameters(ReleaseArgs {
                    holder: "nobody".into(),
                    older_than: None,
                    dry_run: Some(true),
                    why: None,
                }))
                .await
                .unwrap()
                .is_error,
            Some(false)
        );
        // A written report goes into the body, where markdown is safe.
        assert_eq!(
            server
                .vissue_append(Parameters(AppendArgs {
                    issue_id: id.clone(),
                    text: "## What changed\n\n* rotated the key\n".into(),
                }))
                .await
                .unwrap()
                .is_error,
            Some(false)
        );

        let after = std::fs::read_to_string(layout.project_issues_path("atlas")).unwrap();
        assert!(after.contains("## What changed"), "{after}");
        assert!(after.contains(":CLAIMED_BY:"), "{after}");
        assert!(after.contains("vault rotation window"), "{after}");

        // Closing reports the change; the tool surfaces hints alongside it.
        let closed = server
            .vissue_update(Parameters(UpdateArgs {
                issue_id: id.clone(),
                state: Some("DONE".into()),
                priority: Some("C".into()),
                block: None,
                unblock: None,
                weight: None,
                edge: None,
                if_state: None,
                if_gen: None,
                files: None,
                effort: None,
            }))
            .await
            .unwrap();
        assert_eq!(closed.is_error, Some(false));
        let done = std::fs::read_to_string(layout.project_issues_path("atlas")).unwrap();
        assert!(done.contains("DONE"), "{done}");
        assert!(done.contains("[#C]"), "{done}");
    }

    #[tokio::test]
    async fn an_update_writes_the_weight_it_was_given() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), DEFAULT_PREFIX);
        std::fs::create_dir_all(layout.projects_dir()).unwrap();
        ops::create(&layout, "atlas", "one", CreateOpts::default()).unwrap();
        ops::create(&layout, "atlas", "two", CreateOpts::default()).unwrap();
        let all = vissue_core::store::load_all(&layout).unwrap();
        let one = all[0].1.id.clone();
        let two = all[1].1.id.clone();
        let server = VissueServer::with_layout(layout.clone());
        let updated = server
            .vissue_update(Parameters(UpdateArgs {
                issue_id: two.clone(),
                state: None,
                priority: None,
                block: Some(one.clone()),
                unblock: None,
                weight: Some(3.0),
                edge: None,
                if_state: None,
                if_gen: None,
                files: None,
                effort: None,
            }))
            .await
            .unwrap();
        assert_eq!(updated.is_error, Some(false));
        let file = std::fs::read_to_string(layout.project_issues_path("atlas")).unwrap();
        assert!(file.contains(&format!("{one}*3")), "{file}");

        for bad in [
            UpdateArgs {
                issue_id: two.clone(),
                state: None,
                priority: None,
                block: Some(one.clone()),
                unblock: None,
                weight: Some(0.0),
                edge: None,
                if_state: None,
                if_gen: None,
                files: None,
                effort: None,
            },
            UpdateArgs {
                issue_id: two.clone(),
                state: None,
                priority: None,
                block: Some(one.clone()),
                unblock: None,
                weight: Some(-1.0),
                edge: None,
                if_state: None,
                if_gen: None,
                files: None,
                effort: None,
            },
            UpdateArgs {
                issue_id: two.clone(),
                state: None,
                priority: None,
                block: Some(one.clone()),
                unblock: None,
                weight: Some(f64::NAN),
                edge: None,
                if_state: None,
                if_gen: None,
                files: None,
                effort: None,
            },
            UpdateArgs {
                issue_id: two.clone(),
                state: None,
                priority: None,
                block: Some(one.clone()),
                unblock: None,
                weight: Some(f64::INFINITY),
                edge: None,
                if_state: None,
                if_gen: None,
                files: None,
                effort: None,
            },
            UpdateArgs {
                issue_id: two.clone(),
                state: None,
                priority: None,
                block: None,
                unblock: None,
                weight: Some(2.0),
                edge: None,
                if_state: None,
                if_gen: None,
                files: None,
                effort: None,
            },
            UpdateArgs {
                issue_id: two.clone(),
                state: None,
                priority: None,
                block: None,
                unblock: None,
                weight: Some(2.0),
                edge: Some("bogus".into()),
                if_state: None,
                if_gen: None,
                files: None,
                effort: None,
            },
            UpdateArgs {
                issue_id: two.clone(),
                state: None,
                priority: None,
                block: None,
                unblock: None,
                weight: Some(2.0),
                edge: Some(format!("link:{one}*2")),
                if_state: None,
                if_gen: None,
                files: None,
                effort: None,
            },
            UpdateArgs {
                issue_id: two,
                state: None,
                priority: None,
                block: Some(format!("{one}*2")),
                unblock: None,
                weight: None,
                edge: None,
                if_state: None,
                if_gen: None,
                files: None,
                effort: None,
            },
        ] {
            assert!(
                server.vissue_update(Parameters(bad)).await.is_err(),
                "invalid MCP update input was accepted"
            );
        }
    }

    #[tokio::test]
    async fn schedule_and_bottlenecks_tools_plan_and_analyze_over_files_and_effort() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), DEFAULT_PREFIX);
        std::fs::create_dir_all(layout.projects_dir()).unwrap();
        let server = VissueServer::with_layout(layout.clone());

        server
            .vissue_create(Parameters(CreateArgs {
                project: "atlas".into(),
                title: "Base parser".into(),
                priority: Some("A".into()),
                issue_type: None,
                tags: None,
                parent: None,
                body: None,
                deadline: None,
                scheduled: None,
                files: Some(vec!["crates/parser/src/**".into()]),
                effort: Some("2h".into()),
            }))
            .await
            .unwrap();
        server
            .vissue_create(Parameters(CreateArgs {
                project: "atlas".into(),
                title: "Downstream cli".into(),
                priority: Some("B".into()),
                issue_type: None,
                tags: None,
                parent: None,
                body: None,
                deadline: None,
                scheduled: None,
                files: Some(vec!["crates/cli/src/main.rs".into()]),
                effort: Some("3h".into()),
            }))
            .await
            .unwrap();

        let all = vissue_core::store::load_all(&layout).unwrap();
        let first = all[0].1.id.clone();
        let second = all[1].1.id.clone();

        server
            .vissue_update(Parameters(UpdateArgs {
                issue_id: second.clone(),
                state: None,
                priority: None,
                block: Some(first.clone()),
                unblock: None,
                weight: None,
                edge: None,
                if_state: None,
                if_gen: None,
                files: Some(vec!["crates/cli/src/**".into()]),
                effort: Some("4h".into()),
            }))
            .await
            .unwrap();

        let detail = server
            .vissue_show(Parameters(IdArgs {
                issue_id: second.clone(),
            }))
            .await
            .unwrap()
            .0;
        assert_eq!(detail.files, vec!["crates/cli/src/**"]);
        assert_eq!(detail.effort.as_deref(), Some("4h"));

        let sched = server
            .vissue_schedule(Parameters(ScheduleArgs {
                project: Some("atlas".into()),
                workers: Some(2),
                group_subtrees: Some(true),
                unscoped: Some("warn".into()),
                fence_active_claims: Some(true),
            }))
            .await
            .unwrap()
            .0;
        assert_eq!(sched.total_work, 6);
        assert_eq!(sched.makespan, 6);
        assert_eq!(sched.critical_path, vec![first.clone(), second.clone()]);
        assert_eq!(sched.waves.len(), 2);

        let bottlenecks = server
            .vissue_bottlenecks(Parameters(ProjectArgs {
                project: Some("atlas".into()),
            }))
            .await
            .unwrap()
            .0;
        assert_eq!(bottlenecks.open_issues, 2);
        assert_eq!(bottlenecks.open_edges, 1);
        assert_eq!(bottlenecks.critical_path, vec![first, second]);
    }

    #[tokio::test]
    async fn a_write_tool_reports_an_unknown_id_as_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), DEFAULT_PREFIX);
        std::fs::create_dir_all(layout.projects_dir()).unwrap();
        let server = VissueServer::with_layout(layout);

        let err = server
            .vissue_note(Parameters(NoteArgs {
                issue_id: "atlas-zzzz".into(),
                text: "into the void".into(),
            }))
            .await
            .unwrap_err();
        assert!(format!("{err:?}").contains("atlas-zzzz"), "{err:?}");
    }

    #[tokio::test]
    async fn an_unknown_mirror_format_is_an_invalid_parameter() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), DEFAULT_PREFIX);
        let server = VissueServer::with_layout(layout);
        let err = server
            .vissue_mirror(Parameters(MirrorArgs {
                projects: None,
                format: Some("pdf".into()),
                state: None,
            }))
            .await
            .unwrap_err();
        assert!(format!("{err:?}").contains("pdf"), "{err:?}");
    }

    /// Every tool says whether it reads or writes; the read-only set is
    /// written out, so a new tool fails here until placed.
    #[test]
    fn every_tool_declares_what_it_does_to_the_tracker() {
        const READS: &[&str] = &[
            "vissue_agenda",
            "vissue_ancestors",
            "vissue_backlinks",
            "vissue_body_excerpt",
            "vissue_bottlenecks",
            "vissue_check",
            "vissue_children",
            "vissue_claims",
            "vissue_consensus",
            "vissue_count",
            "vissue_cycles",
            "vissue_digest",
            "vissue_events",
            "vissue_export",
            "vissue_gen",
            "vissue_graph",
            "vissue_hygiene",
            "vissue_identity",
            "vissue_impact",
            "vissue_list",
            "vissue_mirror",
            "vissue_mirror_check",
            "vissue_org",
            "vissue_projects",
            "vissue_ready",
            "vissue_recall",
            "vissue_related",
            "vissue_roadmap",
            "vissue_satchel_verify",
            "vissue_schedule",
            "vissue_search",
            "vissue_show",
            "vissue_tree",
            "vissue_wait",
            "vissue_waiting_on",
            "vissue_whoami",
        ];

        let tools = VissueServer::tool_router().list_all();
        assert!(tools.len() >= READS.len(), "{} tools", tools.len());

        let mut reads: Vec<&str> = Vec::new();
        for tool in &tools {
            let hints = tool
                .annotations
                .as_ref()
                .unwrap_or_else(|| panic!("{} carries no annotations", tool.name));
            assert!(
                hints.title.as_ref().is_some_and(|t| !t.is_empty()),
                "{} has no title",
                tool.name
            );
            // Everything here reads files under one root. A tool that reached
            // outside it would be a different kind of thing and should say so.
            assert_eq!(
                hints.open_world_hint,
                Some(false),
                "{} claims an open world",
                tool.name
            );
            match hints.read_only_hint {
                Some(true) => reads.push(&tool.name),
                Some(false) => {
                    // The other two hints are meaningful only for a writer,
                    // and a writer that leaves them unset takes the spec's
                    // defaults: destructive, not idempotent. Say it instead.
                    assert!(
                        hints.destructive_hint.is_some(),
                        "{} does not say whether it is destructive",
                        tool.name
                    );
                    assert!(
                        hints.idempotent_hint.is_some(),
                        "{} does not say whether it is idempotent",
                        tool.name
                    );
                }
                None => panic!("{} does not say whether it writes", tool.name),
            }
        }
        reads.sort_unstable();
        assert_eq!(reads, READS, "the read-only set moved");
    }

    /// An issue is a thing with an identity and text, which is what a
    /// resource is. A question about issues is what a tool is for.
    #[tokio::test]
    async fn an_issue_is_addressable_without_a_tool_call() {
        let root =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixture_vault");
        let server = VissueServer::with_layout(Layout::new(&root, DEFAULT_PREFIX));

        let one = server.read_issue("atlas-2c3d").expect("the issue reads");
        assert!(one.contains("atlas-2c3d"), "{one}");

        let project = server.read_project("atlas").expect("the project reads");
        assert!(project.contains("atlas-2c3d"), "{project}");

        // A uri that names nothing is not found rather than empty, which is
        // the same distinction the tracker root makes.
        assert!(server.read_issue("atlas-nosuch").is_err());
    }

    /// The template's id completes from the corpus, by id and by title.
    #[tokio::test]
    async fn the_issue_template_completes_its_id() {
        let root =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixture_vault");
        let server = VissueServer::with_layout(Layout::new(&root, DEFAULT_PREFIX));

        let ids = server.complete_issue_ids("atlas-2c").expect("completes");
        assert!(ids.contains(&"atlas-2c3d".to_string()), "{ids:?}");

        // Empty offers the corpus rather than nothing, which is what a client
        // opening a picker wants.
        let all = server.complete_issue_ids("").expect("completes");
        assert!(all.len() >= ids.len(), "{} vs {}", all.len(), ids.len());

        // A suffix nobody has completes to nothing rather than everything.
        assert!(
            server
                .complete_issue_ids("zzzz-nope")
                .expect("completes")
                .is_empty()
        );
    }

    /// The tools that answer with data publish an output schema.
    #[test]
    fn the_tools_that_return_data_publish_its_shape() {
        const SHAPED: &[&str] = &[
            "vissue_bottlenecks",
            "vissue_digest",
            "vissue_list",
            "vissue_ready",
            "vissue_schedule",
            "vissue_show",
        ];
        let tools = VissueServer::tool_router().list_all();
        let mut shaped: Vec<&str> = tools
            .iter()
            .filter(|t| t.output_schema.is_some())
            .map(|t| t.name.as_ref())
            .collect();
        shaped.sort_unstable();
        assert_eq!(shaped, SHAPED, "the tools answering with data moved");

        let rows = tools
            .iter()
            .find(|t| t.name == "vissue_list")
            .and_then(|t| t.output_schema.clone())
            .expect("a schema for the rows");
        // An array of issue rows, and the row names the fields a board paints.
        let rendered = serde_json::to_string(&rows).expect("schema serializes");
        for field in ["id", "state", "priority", "title", "project", "blocked_by"] {
            assert!(rendered.contains(field), "{field} is not in {rendered}");
        }
    }

    #[tokio::test]
    async fn read_only_tools_cover_the_fixture_tracker_surface() {
        let root =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixture_vault");
        let server = VissueServer::with_layout(Layout::new(&root, DEFAULT_PREFIX));

        assert!(
            !server
                .vissue_projects()
                .await
                .unwrap()
                .is_error
                .unwrap_or(false)
        );
        let listed = server
            .vissue_list(Parameters(ListArgs {
                project: Some("atlas".into()),
                state: Some("TODO".into()),
                ..Default::default()
            }))
            .await
            .unwrap();
        assert!(listed.0.iter().all(|row| row.state == "TODO"));
        let ready = server
            .vissue_ready(Parameters(ReadyArgs {
                project: Some("atlas".into()),
                ..Default::default()
            }))
            .await
            .unwrap();
        assert!(ready.0.iter().all(|row| row.blocked_by.is_empty()));
        let shown = server
            .vissue_show(Parameters(IdArgs {
                issue_id: "atlas-2c3d".into(),
            }))
            .await
            .unwrap();
        assert_eq!(shown.0.id, "atlas-2c3d");
        assert!(
            !server
                .vissue_claims(Parameters(ClaimsArgs {
                    holder: None,
                    project: Some("atlas".into()),
                    json: Some(true),
                }))
                .await
                .unwrap()
                .is_error
                .unwrap_or(false)
        );
        assert!(
            !server
                .vissue_agenda(Parameters(AgendaArgs {
                    days: Some(7),
                    project: Some("atlas".into()),
                }))
                .await
                .unwrap()
                .is_error
                .unwrap_or(false)
        );
        assert!(
            !server
                .vissue_search(Parameters(SearchArgs {
                    query: "fixture".into(),
                    limit: Some(5),
                    project: None,
                }))
                .await
                .unwrap()
                .is_error
                .unwrap_or(false)
        );
        assert!(
            !server
                .vissue_related(Parameters(RelatedArgs {
                    issue_id: "atlas-1a2b".into(),
                    depth: Some(2),
                    limit: Some(5),
                    format: Some("org".into()),
                }))
                .await
                .unwrap()
                .is_error
                .unwrap_or(false)
        );
        assert!(
            !server
                .vissue_children(Parameters(IdArgs {
                    issue_id: "atlas-1a2b".into(),
                }))
                .await
                .unwrap()
                .is_error
                .unwrap_or(false)
        );
        assert!(
            !server
                .vissue_backlinks(Parameters(IdArgs {
                    issue_id: "atlas-1a2b".into(),
                }))
                .await
                .unwrap()
                .is_error
                .unwrap_or(false)
        );
        assert!(
            !server
                .vissue_waiting_on(Parameters(IdArgs {
                    issue_id: "atlas-1a2b".into(),
                }))
                .await
                .unwrap()
                .is_error
                .unwrap_or(false)
        );
        assert!(
            !server
                .vissue_org(Parameters(IdArgs {
                    issue_id: "atlas-2c3d".into(),
                }))
                .await
                .unwrap()
                .is_error
                .unwrap_or(false)
        );
        assert!(
            !server
                .vissue_body_excerpt(Parameters(IdArgs {
                    issue_id: "atlas-2c3d".into(),
                }))
                .await
                .unwrap()
                .is_error
                .unwrap_or(false)
        );
        assert!(
            !server
                .vissue_tree(Parameters(TreeArgs {
                    issue_id: "atlas-1a2b".into(),
                    format: Some("ascii".into()),
                }))
                .await
                .unwrap()
                .is_error
                .unwrap_or(false)
        );
        assert!(
            !server
                .vissue_graph(Parameters(ProjectArgs {
                    project: Some("atlas".into()),
                }))
                .await
                .unwrap()
                .is_error
                .unwrap_or(false)
        );
        assert!(
            !server
                .vissue_roadmap(Parameters(ProjectArgs {
                    project: Some("atlas".into()),
                }))
                .await
                .unwrap()
                .is_error
                .unwrap_or(false)
        );
        assert!(
            !server
                .vissue_export(Parameters(ProjectArgs {
                    project: Some("atlas".into()),
                }))
                .await
                .unwrap()
                .is_error
                .unwrap_or(false)
        );
        assert!(
            !server
                .vissue_check()
                .await
                .unwrap()
                .is_error
                .unwrap_or(false)
        );
        assert!(
            !server
                .vissue_hygiene(Parameters(HygieneArgs {
                    stale_days: Some(30)
                }))
                .await
                .unwrap()
                .is_error
                .unwrap_or(false)
        );
        let digested = server
            .vissue_digest(Parameters(DigestArgs {
                projects: Some(vec!["atlas".into()]),
            }))
            .await
            .unwrap();
        assert_eq!(digested.0.combined.len(), 16, "{}", digested.0.combined);
        assert!(
            !server
                .vissue_mirror(Parameters(MirrorArgs {
                    projects: Some(vec!["atlas".into()]),
                    format: Some("markdown".into()),
                    state: Some("TODO".into()),
                }))
                .await
                .unwrap()
                .is_error
                .unwrap_or(false)
        );
        assert!(
            !server
                .vissue_events(Parameters(EventsArgs {
                    since: Some(0),
                    limit: Some(10),
                }))
                .await
                .unwrap()
                .is_error
                .unwrap_or(false)
        );
        assert!(!server.vissue_gen().await.unwrap().is_error.unwrap_or(false));
        assert!(
            !server
                .vissue_identity()
                .await
                .unwrap()
                .is_error
                .unwrap_or(false)
        );
        assert!(
            !server
                .vissue_ancestors(Parameters(DepthArgs {
                    issue_id: "atlas-3e4f".into(),
                    depth: Some(2),
                }))
                .await
                .unwrap()
                .is_error
                .unwrap_or(false)
        );
        assert!(
            !server
                .vissue_impact(Parameters(DepthArgs {
                    issue_id: "atlas-1a2b".into(),
                    depth: Some(2),
                }))
                .await
                .unwrap()
                .is_error
                .unwrap_or(false)
        );
        assert!(
            !server
                .vissue_cycles()
                .await
                .unwrap()
                .is_error
                .unwrap_or(false)
        );
        assert!(
            !server
                .vissue_whoami()
                .await
                .unwrap()
                .is_error
                .unwrap_or(false)
        );
        assert!(
            !server
                .vissue_wait(Parameters(WaitArgs {
                    last: Some(0),
                    id: None,
                    until_terminal: None,
                    poll_ms: Some(10),
                    timeout_ms: Some(30),
                }))
                .await
                .unwrap()
                .is_error
                .unwrap_or(false)
        );
        assert!(
            !server
                .vissue_wait(Parameters(WaitArgs {
                    last: None,
                    id: Some("atlas-4g5h".into()),
                    until_terminal: Some(true),
                    poll_ms: Some(10),
                    timeout_ms: Some(200),
                }))
                .await
                .unwrap()
                .is_error
                .unwrap_or(false)
        );
        let info = server.get_info();
        assert!(info.capabilities.tools.is_some());
    }

    #[test]
    fn the_catalog_cache_is_shared_until_the_corpus_moves() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), DEFAULT_PREFIX);
        std::fs::create_dir_all(layout.projects_dir()).unwrap();
        ops::create(&layout, "demo", "one", CreateOpts::default()).unwrap();
        let server = VissueServer::with_layout(layout.clone());
        let first = server.cached_catalog(&layout).unwrap();
        let second = server.cached_catalog(&layout).unwrap();
        assert!(Arc::ptr_eq(&first.issues, &second.issues));
        assert_eq!(server.cache.read().unwrap().len(), 1);

        let mut threads = Vec::new();
        for _ in 0..8 {
            let server = server.clone();
            let layout = layout.clone();
            threads.push(std::thread::spawn(move || {
                server.cached_catalog(&layout).unwrap()
            }));
        }
        for thread in threads {
            let hit = thread.join().unwrap();
            assert!(Arc::ptr_eq(&first.issues, &hit.issues));
        }
        assert_eq!(server.cache.read().unwrap().len(), 1);

        ops::create(&layout, "demo", "two", CreateOpts::default()).unwrap();
        let third = server.cached_catalog(&layout).unwrap();
        assert!(!Arc::ptr_eq(&first.issues, &third.issues));
        assert_eq!(third.issues.len(), 2);
        assert_eq!(server.cache.read().unwrap().len(), 1);
    }

    /// A report is drawn from the catalog the server holds, so calls that come
    /// together share one parse. The issue looked for here is in that catalog
    /// and in no file.
    #[tokio::test]
    async fn a_report_reads_the_resident_catalog() {
        const HELD: &str = "demo-held";
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), DEFAULT_PREFIX);
        std::fs::create_dir_all(layout.projects_dir()).unwrap();
        ops::create(&layout, "demo", "one", CreateOpts::default()).unwrap();
        let server = VissueServer::with_layout(layout.clone());
        let hold = |blocked_by: &str| {
            server.invalidate_cache();
            let mut cat = server.cached_catalog(&layout).unwrap();
            let one = cat.issues[0].clone();
            let mut held = one.clone();
            held.heading.id = HELD.to_string();
            held.heading.state = "STARTED".to_string();
            held.heading.properties = [
                ("PARENT", one.heading.id.as_str()),
                ("BLOCKED_BY", blocked_by),
            ]
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .into();
            cat.issues = Arc::new(vec![one, held]);
            cat.by_id = Arc::new(catalog::index_by_id(&cat.issues));
            let key = VissueServer::cache_key(&layout);
            server.cache.write().unwrap().insert(key, cat);
        };
        let one = server.cached_catalog(&layout).unwrap().issues[0]
            .heading
            .id
            .clone();
        hold(&one);

        let project = || Parameters(ProjectArgs { project: None });
        let id = || {
            Parameters(IdArgs {
                issue_id: one.clone(),
            })
        };
        let from = |id: &str| {
            Parameters(DepthArgs {
                issue_id: id.to_string(),
                depth: None,
            })
        };
        let stale = Parameters(HygieneArgs { stale_days: None });
        let ascii = Parameters(TreeArgs {
            issue_id: one.clone(),
            format: Some("ascii".to_string()),
        });
        let near = Parameters(RelatedArgs {
            issue_id: one.clone(),
            depth: None,
            limit: None,
            format: None,
        });
        for (report, answer, wanted) in [
            ("graph", server.vissue_graph(project()).await, HELD),
            ("roadmap", server.vissue_roadmap(project()).await, HELD),
            ("export", server.vissue_export(project()).await, HELD),
            ("check", server.vissue_check().await, HELD),
            ("hygiene", server.vissue_hygiene(stale).await, HELD),
            ("backlinks", server.vissue_backlinks(id()).await, HELD),
            ("waiting on", server.vissue_waiting_on(id()).await, HELD),
            ("tree", server.vissue_tree(ascii).await, HELD),
            ("related", server.vissue_related(near).await, HELD),
            ("impact", server.vissue_impact(from(&one)).await, HELD),
            (
                "ancestors",
                server.vissue_ancestors(from(HELD)).await,
                one.as_str(),
            ),
        ] {
            let text = format!("{:?}", answer.unwrap().content);
            assert!(text.contains(wanted), "{report}: {text}");
        }

        hold(HELD);
        let cycles = server.vissue_cycles().await.unwrap();
        let text = format!("{:?}", cycles.content);
        assert!(text.contains(&format!("{HELD} -> {HELD}")), "{text}");
    }

    #[test]
    fn search_follows_a_route_whose_directory_is_not_its_key() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = tmp.path().join("vault");
        let work = tmp.path().join("work");
        std::fs::create_dir_all(vault.join("Software")).unwrap();
        std::fs::create_dir_all(work.join("Issues")).unwrap();
        let cfg = tmp.path().join("config.toml");
        std::fs::write(
            &cfg,
            format!(
                "[layouts.work]\nroot = \"{}\"\nprefix = \"Issues\"\n\n[routes]\nalias = {{ layout = \"work\", project_dir = \"aliasdir\" }}\n",
                work.display()
            ),
        )
        .unwrap();
        let router = Router::from_file(Layout::new(&vault, DEFAULT_PREFIX), &cfg).unwrap();
        let pref = router.route("alias");
        ops::create(
            &pref.layout,
            &pref.dir,
            "routedneedle",
            CreateOpts {
                deadline: Some("<2020-01-01 Wed>"),
                ..CreateOpts::default()
            },
        )
        .unwrap();
        let server = VissueServer::with_router(router);
        let hits = server
            .search_rows_cached("routedneedle", 20, Some("alias"))
            .unwrap();
        assert!(hits.iter().any(|hit| hit.project == "aliasdir"), "{hits:?}");
        let all = server.search_rows_cached("routedneedle", 20, None).unwrap();
        assert!(all.iter().any(|hit| hit.project == "aliasdir"), "{all:?}");
        let agenda = server.agenda_text(1, Some("alias")).unwrap();
        assert!(agenda.contains("aliasdir"), "{agenda}");
        let counted = server.count_text(Some("alias"), None, false).unwrap();
        assert_eq!(counted.trim(), "1", "{counted}");
    }

    #[tokio::test]
    async fn a_blank_id_and_a_zero_limit_are_invalid_parameters() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), DEFAULT_PREFIX);
        std::fs::create_dir_all(layout.projects_dir()).unwrap();
        ops::create(&layout, "demo", "one", CreateOpts::default()).unwrap();
        let server = VissueServer::with_layout(layout);
        let id = vissue_core::store::load_all(&server.layout).unwrap()[0]
            .1
            .id
            .clone();

        let missing = match server
            .vissue_show(Parameters(IdArgs {
                issue_id: "missing-id".into(),
            }))
            .await
        {
            Err(err) => format!("{err:?}"),
            Ok(_) => panic!("missing id was accepted"),
        };
        assert!(missing.contains("missing-id"), "{missing}");
        assert!(missing.contains("not_found"), "{missing}");

        let blank = match server
            .vissue_show(Parameters(IdArgs {
                issue_id: "  ".into(),
            }))
            .await
        {
            Err(err) => format!("{err:?}"),
            Ok(_) => panic!("blank id was accepted"),
        };
        assert!(blank.contains("invalid_id"), "{blank}");
        assert!(blank.contains("issue_id"), "{blank}");

        let zero = match server
            .vissue_list(Parameters(ListArgs {
                limit: Some(0),
                ..Default::default()
            }))
            .await
        {
            Err(err) => format!("{err:?}"),
            Ok(_) => panic!("limit 0 was accepted"),
        };
        assert!(zero.contains("invalid_limit"), "{zero}");
        assert!(zero.contains("1 to 10000"), "{zero}");

        let weight = match server
            .vissue_update(Parameters(UpdateArgs {
                issue_id: id,
                state: None,
                priority: None,
                block: Some("demo-other".into()),
                unblock: None,
                weight: Some(0.0),
                edge: None,
                if_state: None,
                if_gen: None,
                files: None,
                effort: None,
            }))
            .await
        {
            Err(err) => format!("{err:?}"),
            Ok(_) => panic!("weight 0 was accepted"),
        };
        assert!(weight.contains("greater than zero"), "{weight}");
    }
}
