//! Wave and resource-conflict scheduling over open issues via [`wavesched`].
//!
//! Translates open issue headings into [`wavesched::WorkItem`] and
//! [`wavesched::LiveHold`] records using `:BLOCKED_BY:` / `:BLOCKER:` edges,
//! `:ORDERED:` sequential sibling dependencies, `:FILES:` and `:TARGET:`
//! resource scopes, `:Effort:` weights, priority cookies, and active claims.
//!
//! With [`ScheduleOpts::repo_scopes`], an issue that declares no scope and
//! whose title starts with `name: ` takes the repository `name` as its scope.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use anyhow::anyhow;
use serde::{Deserialize, Serialize};
use wavesched::scope::ResourceScope;
use wavesched::{LiveHold, UnscopedPolicy, WaveConfig, WorkItem, plan_waves};

use crate::catalog::{load_recs, load_recs_for_project};
use crate::config::Layout;
use crate::error::Result;
use crate::store::project_selected;
use crate::views::IssueRec;

/// Policy controlling how open issues without declared scopes are clustered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub enum UnscopedMode {
    /// Report unscoped issues in [`ScheduleView::unscoped`] without forcing serialization.
    #[default]
    Warn,
    /// Cluster all unscoped issues in a wave into one sequential shard.
    Serialize,
    /// Lock unscoped issues in a wave against every other issue in the same project.
    ProjectLock,
}

impl UnscopedMode {
    /// Parse a CLI or wire policy string (`warn`, `serialize`, or `project-lock`).
    ///
    /// # Errors
    ///
    /// Returns an error if `raw` is not one of `warn`, `serialize`, or `project-lock`.
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "warn" => Ok(Self::Warn),
            "serialize" => Ok(Self::Serialize),
            "project-lock" | "project_lock" => Ok(Self::ProjectLock),
            other => Err(anyhow!(
                "unknown unscoped policy {other:?}; allowed: warn, serialize, project-lock"
            )
            .into()),
        }
    }

    fn to_wavesched(self) -> UnscopedPolicy {
        match self {
            Self::Warn => UnscopedPolicy::Warn,
            Self::Serialize => UnscopedPolicy::Serialize,
            Self::ProjectLock => UnscopedPolicy::ProjectLock,
        }
    }
}

/// Options controlling wave scheduling in [`plan_schedule`] and [`schedule_layout`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ScheduleOpts {
    /// Restrict scheduling to this project name (case-insensitive) when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Maximum concurrent worker shards per wave (`0` is clamped to `1`).
    pub workers: usize,
    /// Group `:PARENT:` subtrees and siblings into shared conflict shards.
    pub group_subtrees: bool,
    /// Policy for open issues that declare neither `:FILES:` nor `:TARGET:`.
    pub unscoped: UnscopedMode,
    /// Fence pending work against `STARTED` issues and live `:CLAIMED_BY:` holds.
    pub fence_active_claims: bool,
    /// Give an issue without `:FILES:` and `:TARGET:` the scope `repo:name`
    /// when its title starts with `name: ` and `name` is a repository: at
    /// least two issues of the tracker, or of [`Self::project`] when that is
    /// set, start with it, or [`Self::repo_names`] lists it. Issues in any
    /// state count, so closing one does not move the others.
    #[serde(default)]
    pub repo_scopes: bool,
    /// Names that are repositories even when a single issue starts with them.
    /// Case does not matter. Read only with [`Self::repo_scopes`].
    #[serde(default)]
    pub repo_names: Vec<String>,
}

impl Default for ScheduleOpts {
    fn default() -> Self {
        Self {
            project: None,
            workers: 4,
            group_subtrees: true,
            unscoped: UnscopedMode::Warn,
            fence_active_claims: true,
            repo_scopes: false,
            repo_names: Vec::new(),
        }
    }
}

/// Check a repository name given by hand and fold its case.
///
/// # Errors
///
/// Returns an error if `raw` holds anything but letters, digits, `.`, `_` and
/// `-`. No title can start with such a name, so it would never match.
pub fn parse_repo_name(raw: &str) -> Result<String> {
    let name = raw.trim();
    if is_repo_name(name) {
        Ok(name.to_lowercase())
    } else {
        Err(
            anyhow!("{raw:?} is not a repository name; use letters, digits, '.', '_' and '-'")
                .into(),
        )
    }
}

fn is_repo_name(name: &str) -> bool {
    name.chars().any(char::is_alphanumeric)
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// The `name` of a title that starts with `name: `, with its case folded.
fn title_repo(title: &str) -> Option<String> {
    let (name, _) = title.trim_start().split_once(": ")?;
    is_repo_name(name).then(|| name.to_lowercase())
}

/// Names that count as repositories, empty unless `opts` asks for them.
fn known_repos(recs: &[IssueRec], opts: &ScheduleOpts) -> HashSet<String> {
    if !opts.repo_scopes {
        return HashSet::new();
    }
    let mut seen: HashMap<String, usize> = HashMap::new();
    for rec in recs {
        if project_selected(&rec.project, opts.project.as_deref())
            && let Some(name) = title_repo(&rec.heading.title)
        {
            *seen.entry(name).or_default() += 1;
        }
    }
    seen.into_iter()
        .filter(|(_, issues)| *issues >= 2)
        .map(|(name, _)| name)
        .chain(
            opts.repo_names
                .iter()
                .map(|name| name.trim().to_lowercase()),
        )
        .collect()
}

/// One conflict-free shard assigned to a single worker within a wave.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ScheduleShard {
    /// Zero-based shard index inside its wave.
    pub index: usize,
    /// Ordered issue identifiers assigned to this shard.
    pub issues: Vec<String>,
    /// Sorted, deduplicated resource scopes owned by this shard.
    pub scopes: Vec<String>,
    /// Total effort weight across the issues in this shard.
    pub weight: u64,
    /// Whether this shard includes at least one CPM critical-path issue.
    pub critical: bool,
    /// Whether any issue in this shard is in [`ScheduleView::unscoped`].
    pub has_unscoped: bool,
}

/// One topological wave of conflict-free parallel shards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ScheduleWave {
    /// Zero-based topological wave index.
    pub index: usize,
    /// Shards that can execute concurrently in this wave.
    pub shards: Vec<ScheduleShard>,
    /// Sum of shard weights across this wave.
    pub total_weight: u64,
    /// Maximum weight of any single shard in this wave.
    pub max_shard_weight: u64,
}

/// One pending issue fenced by an active claim or `STARTED` issue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ScheduleWait {
    /// Fenced issue identifier.
    pub issue: String,
    /// Active holder names fencing this issue.
    pub holders: Vec<String>,
    /// Colliding resource scopes or blocking issue identifiers.
    pub shared: Vec<String>,
}

/// Deterministic wave execution plan over open issues.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ScheduleView {
    /// Total work across scheduled acyclic open issues.
    pub total_work: u64,
    /// Critical path span (longest chain weight).
    pub makespan: u64,
    /// Average parallelism ratio (`total_work / makespan`, `0.0` when empty).
    pub work_span_ratio: f64,
    /// Maximum number of items in any single topological wave.
    pub max_parallelism: usize,
    /// Canonical longest critical path from root to sink.
    pub critical_path: Vec<String>,
    /// Whether a dependency cycle was detected among scheduled issues.
    pub has_cycle: bool,
    /// Sorted identifiers of issues participating in or blocked by a cycle.
    pub cycle_issues: Vec<String>,
    /// Ordered execution waves of conflict-free shards.
    pub waves: Vec<ScheduleWave>,
    /// Pending issues fenced by active claims or `STARTED` holds.
    pub waits: Vec<ScheduleWait>,
    /// Scheduled issues without a scope: no `:FILES:`, no `:TARGET:`, and no
    /// repository when [`ScheduleOpts::repo_scopes`] is set.
    pub unscoped: Vec<String>,
}

/// Compute a deterministic wave execution schedule over `recs`.
///
/// A project filter limits which issues become shards. Open blockers, ordered
/// siblings, and active claims outside that project still fence in-scope work
/// when those records are in `recs`.
#[must_use]
pub fn plan_schedule(recs: &[IssueRec], opts: &ScheduleOpts) -> ScheduleView {
    let ordered_parents = collect_ordered_parents(recs);
    let open: Vec<&IssueRec> = recs.iter().filter(|rec| is_open(rec)).collect();
    let scoped: Vec<&IssueRec> = open
        .iter()
        .copied()
        .filter(|rec| project_selected(&rec.project, opts.project.as_deref()))
        .collect();
    let open_ids: HashSet<&str> = open.iter().map(|rec| rec.heading.id.as_str()).collect();
    let scoped_ids: HashSet<&str> = scoped.iter().map(|rec| rec.heading.id.as_str()).collect();
    // Sibling order includes out-of-project children so a later sibling waits.
    let ordered_prev = build_ordered_predecessors(&open, &ordered_parents);
    let extra = scoped_dependency_cycle_ids(&open, &ordered_prev, &scoped_ids);
    let extra_set: HashSet<&str> = extra.iter().map(String::as_str).collect();
    let runnable_scoped: Vec<&IssueRec> = scoped
        .iter()
        .copied()
        .filter(|rec| !extra_set.contains(rec.heading.id.as_str()))
        .collect();
    let runnable_scoped_ids: HashSet<&str> = runnable_scoped
        .iter()
        .map(|rec| rec.heading.id.as_str())
        .collect();
    let repos = known_repos(recs, opts);
    let (items, live_holds) = schedule_items(
        opts,
        &repos,
        &open,
        &runnable_scoped,
        &open_ids,
        &runnable_scoped_ids,
        &ordered_prev,
    );

    let config = WaveConfig {
        workers: opts.workers.max(1),
        group_subtrees: opts.group_subtrees,
        unscoped: opts.unscoped.to_wavesched(),
    };
    let plan = plan_waves(&items, &live_holds, &config);
    let mut view = map_wave_plan(plan);
    merge_cycle_ids(&mut view, &extra);
    drop_cycle_waves(&mut view);
    view
}

/// Work items are in-scope issues. Holds cover active claims anywhere and
/// open dependencies that are not themselves scheduled.
fn schedule_items(
    opts: &ScheduleOpts,
    repos: &HashSet<String>,
    open: &[&IssueRec],
    scoped: &[&IssueRec],
    open_ids: &HashSet<&str>,
    scoped_ids: &HashSet<&str>,
    ordered_prev: &HashMap<&str, &str>,
) -> (Vec<WorkItem>, Vec<LiveHold>) {
    let mut items = Vec::with_capacity(scoped.len());
    let mut live_holds = Vec::new();
    let mut held: HashSet<String> = HashSet::new();

    for rec in open {
        if scoped_ids.contains(rec.heading.id.as_str()) {
            continue;
        }
        if opts.fence_active_claims && is_active_hold(rec) {
            push_hold(&mut live_holds, &mut held, rec, Some(repos));
        }
    }
    for rec in scoped {
        if opts.fence_active_claims && is_active_hold(rec) {
            push_hold(&mut live_holds, &mut held, rec, Some(repos));
            continue;
        }
        let deps = collect_deps(
            rec,
            open_ids,
            ordered_prev.get(rec.heading.id.as_str()).copied(),
        );
        items.push(work_item(rec, repos, deps));
    }
    for item in &items {
        for dep in &item.deps {
            if scoped_ids.contains(dep.as_str()) || held.contains(dep) {
                continue;
            }
            if let Some(rec) = open.iter().find(|rec| rec.heading.id == *dep) {
                push_hold(&mut live_holds, &mut held, rec, None);
            }
        }
    }
    (items, live_holds)
}

fn work_item(rec: &IssueRec, repos: &HashSet<String>, deps: Vec<String>) -> WorkItem {
    let (scopes, inferred_scopes) = issue_scopes(rec, repos);
    WorkItem {
        id: rec.heading.id.clone(),
        title: rec.heading.title.clone(),
        project: Some(rec.project.clone()),
        parent: rec.heading.parent().map(str::to_string),
        priority: priority_rank(rec.heading.priority),
        weight: effort_weight(rec.heading.effort()),
        deps,
        scopes,
        inferred_scopes,
    }
}

/// `repos` is `None` for a hold that only its id fences.
fn push_hold(
    holds: &mut Vec<LiveHold>,
    held: &mut HashSet<String>,
    rec: &IssueRec,
    repos: Option<&HashSet<String>>,
) {
    if !held.insert(rec.heading.id.clone()) {
        return;
    }
    holds.push(LiveHold {
        id: rec.heading.id.clone(),
        holder: match repos {
            Some(_) => hold_owner(rec),
            None => rec.project.clone(),
        },
        scopes: repos.map_or_else(Vec::new, |repos| issue_scopes(rec, repos).0),
    });
}

/// Load a tracker corpus from `layout` and compute its wave execution schedule.
///
/// # Errors
///
/// Returns an error if a project directory cannot be listed or an `issues.org`
/// file cannot be read or parsed.
pub fn schedule_layout(layout: &Layout, opts: &ScheduleOpts) -> Result<ScheduleView> {
    let recs = if let Some(proj) = opts.project.as_deref() {
        load_scoped_with_parents(layout, proj)?
    } else {
        load_recs(layout)?
    };
    Ok(plan_schedule(&recs, opts))
}

/// Load `proj` plus the cross-project `:ORDERED: t` parents its open issues name.
///
/// A parent id that names a project is read with that project. Every parent
/// the name does not locate, whether refiled or absent, is resolved by one
/// pass over the projects not already parsed.
/// A heading found in that pass is kept as the record; the project file is
/// not parsed again.
fn load_scoped_with_parents(layout: &Layout, proj: &str) -> Result<Vec<IssueRec>> {
    #[cfg(test)]
    note_project_load(proj);
    let mut recs = load_recs_for_project(layout, proj)?;
    let mut loaded_ids: HashSet<String> = recs.iter().map(|rec| rec.heading.id.clone()).collect();
    let mut loaded_projects: HashSet<String> = recs
        .iter()
        .map(|rec| rec.project.to_ascii_lowercase())
        .collect();
    loaded_projects.insert(proj.to_ascii_lowercase());

    let missing_ids = referenced_missing(&recs, &loaded_ids);
    if missing_ids.is_empty() && !recs.iter().any(is_ordered_parent) {
        return Ok(recs);
    }

    let mut still_missing = Vec::new();
    for pid in &missing_ids {
        if loaded_ids.contains(pid) {
            continue;
        }
        for extra in parent_project_candidates(layout, pid)? {
            load_parent_project(
                layout,
                &extra,
                &mut recs,
                &mut loaded_ids,
                &mut loaded_projects,
            )?;
        }
        if !loaded_ids.contains(pid) {
            still_missing.push(pid.clone());
        }
    }
    // Parents loaded by name can still have open children in a third project,
    // and a blocker id that names no project is only found by reading the rest.
    if !still_missing.is_empty() || recs.iter().any(is_ordered_parent) {
        attach_parents_in_one_scan(
            layout,
            &still_missing,
            &mut recs,
            &mut loaded_ids,
            &mut loaded_projects,
        )?;
    }
    Ok(recs)
}

/// Open parents and blockers that are not already in `loaded_ids`.
fn referenced_missing(recs: &[IssueRec], loaded_ids: &HashSet<String>) -> Vec<String> {
    let mut missing = Vec::new();
    for rec in recs.iter().filter(|rec| is_open(rec)) {
        if let Some(pid) = rec.heading.parent()
            && !loaded_ids.contains(pid)
        {
            missing.push(pid.to_string());
        }
        for blocker in rec.heading.blocked_by() {
            if !loaded_ids.contains(&blocker) {
                missing.push(blocker);
            }
        }
    }
    missing.sort();
    missing.dedup();
    missing
}

/// Projects an id can name directly: the longest top-level directory, or the
/// first dashed prefix that matches a project (including `group/sub`).
fn parent_project_candidates(layout: &Layout, pid: &str) -> Result<Vec<String>> {
    if let Some(direct) = crate::store::direct_named_project(layout, pid) {
        return Ok(vec![direct]);
    }
    for (idx, _) in pid.rmatch_indices('-') {
        if idx == 0 || idx + 1 >= pid.len() {
            continue;
        }
        let matched = crate::store::list_projects_matching(layout, &pid[..idx])?;
        if !matched.is_empty() {
            return Ok(matched);
        }
    }
    Ok(Vec::new())
}

fn load_parent_project(
    layout: &Layout,
    project: &str,
    recs: &mut Vec<IssueRec>,
    loaded_ids: &mut HashSet<String>,
    loaded_projects: &mut HashSet<String>,
) -> Result<()> {
    if !loaded_projects.insert(project.to_ascii_lowercase()) {
        return Ok(());
    }
    #[cfg(test)]
    note_project_load(project);
    let more = load_recs_for_project(layout, project)?;
    for rec in &more {
        loaded_ids.insert(rec.heading.id.clone());
    }
    recs.extend(more);
    Ok(())
}

/// One vault pass for every parent the name lookup missed.
///
/// Already-parsed projects are skipped. Each remaining project file is parsed
/// once, and a matching heading is appended directly from that parse.
fn attach_parents_in_one_scan(
    layout: &Layout,
    still_missing: &[String],
    recs: &mut Vec<IssueRec>,
    loaded_ids: &mut HashSet<String>,
    loaded_projects: &mut HashSet<String>,
) -> Result<()> {
    #[cfg(test)]
    note_fallback_scan();
    let wanted: HashSet<&str> = still_missing.iter().map(String::as_str).collect();
    // Every unloaded project is parsed once. Stopping at the first wanted id
    // would miss an ordered sibling that sorts later in the project list.
    let mut held: Vec<IssueRec> = Vec::new();
    for project in crate::store::list_projects(layout)? {
        if !loaded_projects.insert(project.to_ascii_lowercase()) {
            continue;
        }
        #[cfg(test)]
        note_project_load(&project);
        let path = layout.project_issues_path(&project);
        let doc = crate::store::IssueDoc::parse_file(&project, &path)?;
        let tag_settings = doc.tag_settings.clone();
        for heading in &doc.headings {
            let named = wanted.contains(heading.id.as_str());
            if !named && heading.parent().is_none() {
                continue;
            }
            held.push(IssueRec {
                project: project.clone(),
                heading: heading.clone(),
                path: doc.heading_path(&heading.id).to_path_buf(),
                tag_settings: tag_settings.clone(),
            });
        }
    }
    let mut ordered: HashSet<String> = recs
        .iter()
        .filter(|rec| is_ordered_parent(rec))
        .map(|rec| rec.heading.id.clone())
        .collect();
    for rec in &held {
        if is_ordered_parent(rec) {
            ordered.insert(rec.heading.id.clone());
        }
    }
    for rec in held {
        let named = wanted.contains(rec.heading.id.as_str());
        let sibling = rec
            .heading
            .parent()
            .is_some_and(|parent| ordered.contains(parent))
            && is_open(&rec);
        if !named && !sibling {
            continue;
        }
        if loaded_ids.insert(rec.heading.id.clone()) {
            recs.push(rec);
        }
    }
    Ok(())
}

/// Render a [`ScheduleView`] as compact, aligned plain text.
#[must_use]
pub fn render_schedule(view: &ScheduleView) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Schedule: total_work={} makespan={} work/span={:.2} max_parallelism={}",
        view.total_work, view.makespan, view.work_span_ratio, view.max_parallelism
    );
    if view.has_cycle {
        let _ = writeln!(
            out,
            "  warning: dependency cycle detected: {}",
            view.cycle_issues.join(", ")
        );
    }
    if !view.critical_path.is_empty() {
        let _ = writeln!(out, "  critical path: {}", view.critical_path.join(" -> "));
    }
    if !view.waits.is_empty() {
        let _ = writeln!(
            out,
            "  fenced ({} waiting on live holds):",
            view.waits.len()
        );
        for wait in &view.waits {
            let _ = writeln!(
                out,
                "    {:<20} holders=[{}] shared=[{}]",
                wait.issue,
                wait.holders.join(", "),
                wait.shared.join(", ")
            );
        }
    }
    if !view.unscoped.is_empty() {
        let _ = writeln!(
            out,
            "  unscoped ({}): {}",
            view.unscoped.len(),
            view.unscoped.join(", ")
        );
    }
    if view.waves.is_empty() {
        let _ = writeln!(out, "  (no schedulable open issues)");
        return out;
    }
    for wave in &view.waves {
        let _ = writeln!(
            out,
            "  Wave {} (shards={}, weight={}, max_shard={}):",
            wave.index,
            wave.shards.len(),
            wave.total_weight,
            wave.max_shard_weight
        );
        for shard in &wave.shards {
            let mut badges = Vec::new();
            if shard.critical {
                badges.push("CRIT");
            }
            if shard.has_unscoped {
                badges.push("UNSCOPED");
            }
            let badge_str = if badges.is_empty() {
                String::new()
            } else {
                format!(" [{}]", badges.join(","))
            };
            let scopes_str = if shard.scopes.is_empty() {
                "-".to_string()
            } else {
                shard.scopes.join(", ")
            };
            let _ = writeln!(
                out,
                "    shard {:<2} weight={:<4}{}  issues=[{}]  scopes=[{}]",
                shard.index,
                shard.weight,
                badge_str,
                shard.issues.join(", "),
                scopes_str
            );
        }
    }
    out
}

fn is_open(rec: &IssueRec) -> bool {
    rec.heading.state != "DONE" && rec.heading.state != "CANCELLED"
}

fn is_ordered_parent(rec: &IssueRec) -> bool {
    rec.heading.properties.get("ORDERED").is_some_and(|raw| {
        let val = raw.trim();
        val.eq_ignore_ascii_case("t")
            || val.eq_ignore_ascii_case("true")
            || val.eq_ignore_ascii_case("yes")
    })
}

fn steps_out_of_order(rec: &IssueRec) -> bool {
    crate::org::org_property_is_set(&rec.heading.properties, "NOBLOCKING")
}

fn collect_ordered_parents(recs: &[IssueRec]) -> HashSet<&str> {
    recs.iter()
        .filter(|rec| is_ordered_parent(rec))
        .map(|rec| rec.heading.id.as_str())
        .collect()
}

fn build_ordered_predecessors<'a>(
    open: &[&'a IssueRec],
    ordered_parents: &HashSet<&str>,
) -> HashMap<&'a str, &'a str> {
    if ordered_parents.is_empty() {
        return HashMap::new();
    }
    let mut by_parent: HashMap<&'a str, Vec<(usize, &'a IssueRec)>> = HashMap::new();
    for (idx, rec) in open.iter().enumerate() {
        if steps_out_of_order(rec) {
            continue;
        }
        if let Some(parent) = rec.heading.parent()
            && ordered_parents.contains(parent)
        {
            by_parent.entry(parent).or_default().push((idx, *rec));
        }
    }
    let mut prev_map = HashMap::new();
    for mut kids in by_parent.into_values() {
        kids.sort_by(|(ia, a), (ib, b)| {
            a.path
                .cmp(&b.path)
                .then_with(|| a.heading.line_start.cmp(&b.heading.line_start))
                .then_with(|| ia.cmp(ib))
        });
        for pair in kids.windows(2) {
            let prev_id = pair[0].1.heading.id.as_str();
            let cur_id = pair[1].1.heading.id.as_str();
            if prev_id != cur_id {
                prev_map.insert(cur_id, prev_id);
            }
        }
    }
    prev_map
}

fn collect_deps(
    rec: &IssueRec,
    open_ids: &HashSet<&str>,
    ordered_prev: Option<&str>,
) -> Vec<String> {
    let mut deps = Vec::new();
    for blocker in rec.heading.blocked_by() {
        if open_ids.contains(blocker.as_str()) && !deps.iter().any(|seen| seen == &blocker) {
            deps.push(blocker);
        }
    }
    if let Some(prev) = ordered_prev
        && open_ids.contains(prev)
        && !deps.iter().any(|seen| seen == prev)
    {
        deps.push(prev.to_string());
    }
    deps
}

/// The scopes of an issue, and whether they come from its title. Anything the
/// issue declares wins over the repository its title names.
fn issue_scopes(rec: &IssueRec, repos: &HashSet<String>) -> (Vec<ResourceScope>, bool) {
    let declared = declared_scopes(rec);
    if declared.iter().any(|scope| !scope.as_str().is_empty()) {
        return (declared, false);
    }
    match title_repo(&rec.heading.title).filter(|name| repos.contains(name)) {
        Some(name) => (vec![ResourceScope::parse(&format!("repo:{name}"))], true),
        None => (declared, false),
    }
}

fn declared_scopes(rec: &IssueRec) -> Vec<ResourceScope> {
    let mut tokens = rec.heading.files();
    if let Some(target) = crate::props::get(&rec.heading.properties, crate::props::LAND_TARGET) {
        for raw in target.split(|c: char| c.is_ascii_whitespace() || c == ',') {
            let tok = raw.trim();
            if tok.is_empty() {
                continue;
            }
            let scoped = if tok.starts_with("target:") {
                tok.to_string()
            } else {
                format!("target:{tok}")
            };
            if !tokens.iter().any(|seen| seen == &scoped) {
                tokens.push(scoped);
            }
        }
    }
    tokens.iter().map(|s| ResourceScope::parse(s)).collect()
}

fn effort_weight(raw: Option<&str>) -> u64 {
    let Some(hours) = raw.and_then(crate::analytics::parse_effort_hours) else {
        return 1;
    };
    let rounded = hours.round();
    if !rounded.is_finite() || rounded < 1.0 {
        1
    } else if rounded >= u64::MAX as f64 {
        u64::MAX
    } else {
        rounded as u64
    }
}

fn priority_rank(priority: char) -> u8 {
    match priority.to_ascii_uppercase() {
        'A' => 0,
        'B' => 1,
        'C' => 2,
        _ => 3,
    }
}

fn is_active_hold(rec: &IssueRec) -> bool {
    rec.heading.state == "STARTED" || rec.heading.claimed_by().is_some()
}

fn hold_owner(rec: &IssueRec) -> String {
    rec.heading
        .claimed_by()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("active")
        .to_string()
}

fn map_wave_plan(plan: wavesched::WavePlan) -> ScheduleView {
    let waves = plan
        .waves
        .into_iter()
        .map(|w| ScheduleWave {
            index: w.index,
            shards: w
                .shards
                .into_iter()
                .map(|s| ScheduleShard {
                    index: s.index,
                    issues: s.items,
                    scopes: s.scopes,
                    weight: s.weight,
                    critical: s.critical,
                    has_unscoped: s.has_unscoped,
                })
                .collect(),
            total_weight: w.total_weight,
            max_shard_weight: w.max_shard_weight,
        })
        .collect();
    let waits = plan
        .waits
        .into_iter()
        .map(|w| ScheduleWait {
            issue: w.item,
            holders: w.holders,
            shared: w.shared,
        })
        .collect();
    ScheduleView {
        total_work: plan.cpm.total_work,
        makespan: plan.cpm.makespan,
        work_span_ratio: plan.cpm.work_span_ratio,
        max_parallelism: plan.cpm.max_parallelism,
        critical_path: plan.cpm.critical_path,
        has_cycle: plan.cpm.has_cycle,
        cycle_issues: plan.cpm.cycle_nodes,
        waves,
        waits,
        unscoped: plan.unscoped,
    }
}

/// Ids that sit on a dependency cycle, sorted. Edges are open blockers and
/// ordered-sibling predecessors. Self-loops are ignored.
fn dependency_cycle_ids(open: &[&IssueRec], ordered_prev: &HashMap<&str, &str>) -> Vec<String> {
    let mut ids: Vec<&str> = open.iter().map(|rec| rec.heading.id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    let index: HashMap<&str, usize> = ids.iter().enumerate().map(|(i, id)| (*id, i)).collect();
    let n = ids.len();
    if n == 0 {
        return Vec::new();
    }
    let mut indeg = vec![0usize; n];
    let mut succs: Vec<Vec<usize>> = vec![Vec::new(); n];
    for rec in open {
        let Some(&child) = index.get(rec.heading.id.as_str()) else {
            continue;
        };
        let mut preds = Vec::new();
        for blocker in rec.heading.blocked_by() {
            if let Some(&pred) = index.get(blocker.as_str())
                && pred != child
            {
                preds.push(pred);
            }
        }
        if let Some(prev) = ordered_prev.get(rec.heading.id.as_str())
            && let Some(&pred) = index.get(*prev)
            && pred != child
        {
            preds.push(pred);
        }
        preds.sort_unstable();
        preds.dedup();
        for pred in preds {
            succs[pred].push(child);
            indeg[child] += 1;
        }
    }
    let mut queue: Vec<usize> = (0..n).filter(|&i| indeg[i] == 0).collect();
    let mut cursor = 0;
    while cursor < queue.len() {
        let node = queue[cursor];
        cursor += 1;
        let mut next = succs[node].clone();
        next.sort_unstable();
        next.dedup();
        for child in next {
            indeg[child] = indeg[child].saturating_sub(1);
            if indeg[child] == 0 {
                queue.push(child);
            }
        }
    }
    let visited: HashSet<usize> = queue.into_iter().collect();
    ids.into_iter()
        .enumerate()
        .filter(|(i, _)| !visited.contains(i))
        .map(|(_, id)| id.to_string())
        .collect()
}

/// Keep only cycle ids reachable along dependency edges from `scoped_ids`.
/// Outside-only cycles that no scoped issue depends on stay quiet.
fn scoped_dependency_cycle_ids(
    open: &[&IssueRec],
    ordered_prev: &HashMap<&str, &str>,
    scoped_ids: &HashSet<&str>,
) -> Vec<String> {
    let extra = dependency_cycle_ids(open, ordered_prev);
    if extra.is_empty() || scoped_ids.is_empty() {
        return Vec::new();
    }
    let by_id: HashMap<&str, &IssueRec> = open
        .iter()
        .map(|rec| (rec.heading.id.as_str(), *rec))
        .collect();
    let mut reachable: HashSet<&str> = HashSet::new();
    let mut stack: Vec<&str> = scoped_ids.iter().copied().collect();
    while let Some(id) = stack.pop() {
        if !reachable.insert(id) {
            continue;
        }
        if let Some(rec) = by_id.get(id) {
            for blocker in rec.heading.blocked_by() {
                if let Some((&key, _)) = by_id.get_key_value(blocker.as_str()) {
                    stack.push(key);
                }
            }
        }
        if let Some(&prev) = ordered_prev.get(id)
            && let Some((&key, _)) = by_id.get_key_value(prev)
        {
            stack.push(key);
        }
    }
    extra
        .into_iter()
        .filter(|id| reachable.contains(id.as_str()))
        .collect()
}

fn merge_cycle_ids(view: &mut ScheduleView, extra: &[String]) {
    if extra.is_empty() {
        return;
    }
    for id in extra {
        if !view.cycle_issues.iter().any(|have| have == id) {
            view.cycle_issues.push(id.clone());
        }
    }
    view.cycle_issues.sort();
    view.has_cycle = !view.cycle_issues.is_empty();
}

/// Cycle members are not a runnable wave. A trailing wave of only those ids
/// is dropped, and a mixed shard loses the cyclic ids.
fn drop_cycle_waves(view: &mut ScheduleView) {
    if view.cycle_issues.is_empty() {
        return;
    }
    let cyclic: HashSet<&str> = view.cycle_issues.iter().map(String::as_str).collect();
    for wave in &mut view.waves {
        for shard in &mut wave.shards {
            shard.issues.retain(|id| !cyclic.contains(id.as_str()));
        }
        wave.shards.retain(|shard| !shard.issues.is_empty());
        for (index, shard) in wave.shards.iter_mut().enumerate() {
            shard.index = index;
        }
    }
    view.waves.retain(|wave| !wave.shards.is_empty());
    for (index, wave) in view.waves.iter_mut().enumerate() {
        wave.index = index;
    }
}

#[cfg(test)]
thread_local! {
    static FALLBACK_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static PROJECT_LOADS: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
fn note_fallback_scan() {
    FALLBACK_SCANS.with(|scans| scans.set(scans.get() + 1));
}

#[cfg(test)]
fn note_project_load(project: &str) {
    PROJECT_LOADS.with(|loads| loads.borrow_mut().push(project.to_string()));
}

#[cfg(test)]
fn reset_load_counters() {
    FALLBACK_SCANS.with(|scans| scans.set(0));
    PROJECT_LOADS.with(|loads| loads.borrow_mut().clear());
}

#[cfg(test)]
fn fallback_scans() -> usize {
    FALLBACK_SCANS.with(|scans| scans.get())
}

#[cfg(test)]
fn project_loads() -> Vec<String> {
    PROJECT_LOADS.with(|loads| loads.borrow().clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::CatalogService;
    use crate::config::DEFAULT_PREFIX;
    use crate::model::IssueHeading;
    use crate::ops::{CreateOpts, UpdateOpts, create, update_with_opts};
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    struct RecSpec<'a> {
        id: &'a str,
        title: Option<&'a str>,
        project: &'a str,
        state: &'a str,
        priority: char,
        parent: Option<&'a str>,
        blocked_by: Option<&'a str>,
        files: Option<&'a str>,
        target: Option<&'a str>,
        effort: Option<&'a str>,
        claimed_by: Option<&'a str>,
        ordered: bool,
        line_start: usize,
    }

    impl<'a> RecSpec<'a> {
        fn new(id: &'a str) -> Self {
            Self {
                id,
                title: None,
                project: "demo",
                state: "TODO",
                priority: 'B',
                parent: None,
                blocked_by: None,
                files: None,
                target: None,
                effort: None,
                claimed_by: None,
                ordered: false,
                line_start: 1,
            }
        }
    }

    fn make_rec(spec: RecSpec<'_>) -> IssueRec {
        let mut properties = BTreeMap::new();
        properties.insert("ID".into(), spec.id.into());
        if let Some(parent) = spec.parent {
            properties.insert(crate::props::PARENT.into(), parent.into());
        }
        if let Some(blocked) = spec.blocked_by {
            properties.insert(crate::props::BLOCKED_BY.into(), blocked.into());
        }
        if let Some(files) = spec.files {
            properties.insert(crate::props::FILES.into(), files.into());
        }
        if let Some(target) = spec.target {
            properties.insert(crate::props::LAND_TARGET.into(), target.into());
        }
        if let Some(effort) = spec.effort {
            properties.insert(crate::props::EFFORT.into(), effort.into());
        }
        if let Some(holder) = spec.claimed_by {
            properties.insert(crate::props::CLAIMED_BY.into(), holder.into());
        }
        if spec.ordered {
            properties.insert("ORDERED".into(), "t".into());
        }
        IssueRec {
            project: spec.project.into(),
            heading: IssueHeading {
                id: spec.id.into(),
                title: spec
                    .title
                    .map_or_else(|| format!("Task {}", spec.id), str::to_string),
                state: spec.state.into(),
                priority: spec.priority,
                properties,
                org_tags: Vec::new(),
                statistics: None,
                property_order: vec!["ID".into()],
                extra_drawers: Vec::new(),
                body: String::new(),
                logbook: Vec::new(),
                line_start: spec.line_start,
                line_end: spec.line_start + 5,
            },
            path: PathBuf::from(format!("{}/issues.org", spec.project)),
            tag_settings: crate::org::TagSettings::default(),
        }
    }

    #[test]
    fn files_and_effort_create_update_and_clear_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), DEFAULT_PREFIX);
        std::fs::create_dir_all(layout.projects_dir()).unwrap();

        let files = vec!["crates/a/src/**,crates/b/lib.rs".to_string()];
        let created = create(
            &layout,
            "demo",
            "Scoped work",
            CreateOpts {
                quiet: true,
                files: &files,
                effort: Some("2h"),
                ..Default::default()
            },
        )
        .unwrap();
        let id = created.trim().to_string();

        let recs = load_recs(&layout).unwrap();
        let svc = CatalogService::from_recs(&recs);
        let detail = svc.detail(&id).unwrap();
        assert_eq!(detail.files, vec!["crates/a/src/**", "crates/b/lib.rs"]);
        assert_eq!(detail.effort.as_deref(), Some("2h"));

        let rows = svc.ready(Some("demo")).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].files, vec!["crates/a/src/**", "crates/b/lib.rs"]);
        assert_eq!(rows[0].effort.as_deref(), Some("2h"));

        let updated_files = vec!["crates/c/main.rs".to_string()];
        let outcome = update_with_opts(
            &layout,
            &id,
            UpdateOpts {
                files: Some(&updated_files),
                effort: Some("4h"),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(outcome.report.contains("files -> crates/c/main.rs"));
        assert!(outcome.report.contains("effort -> 4h"));

        let recs = load_recs(&layout).unwrap();
        let detail = CatalogService::from_recs(&recs).detail(&id).unwrap();
        assert_eq!(detail.files, vec!["crates/c/main.rs"]);
        assert_eq!(detail.effort.as_deref(), Some("4h"));

        let empty: Vec<String> = Vec::new();
        let cleared = update_with_opts(
            &layout,
            &id,
            UpdateOpts {
                files: Some(&empty),
                effort: Some(""),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(cleared.report.contains("files cleared"));
        assert!(cleared.report.contains("effort cleared"));

        let recs = load_recs(&layout).unwrap();
        let svc = CatalogService::from_recs(&recs);
        let detail = svc.detail(&id).unwrap();
        assert!(detail.files.is_empty());
        assert!(detail.effort.is_none());
        let json = serde_json::to_value(&svc.ready(Some("demo")).unwrap()[0]).unwrap();
        assert!(json.get("files").is_none(), "{json}");
        assert!(json.get("effort").is_none(), "{json}");
    }

    #[test]
    fn ordered_parent_synthesizes_sequential_sibling_waves() {
        let mut parent = RecSpec::new("demo-epic");
        parent.ordered = true;
        parent.files = Some("docs/epic.org");
        parent.line_start = 1;

        let mut c1 = RecSpec::new("demo-c1");
        c1.parent = Some("demo-epic");
        c1.files = Some("src/a.rs");
        c1.effort = Some("2h");
        c1.line_start = 10;

        let mut c2 = RecSpec::new("demo-c2");
        c2.parent = Some("demo-epic");
        c2.files = Some("src/b.rs");
        c2.effort = Some("3h");
        c2.line_start = 20;

        let mut c3 = RecSpec::new("demo-c3");
        c3.parent = Some("demo-epic");
        c3.files = Some("src/c.rs");
        c3.effort = Some("1h");
        c3.line_start = 30;

        let recs = vec![make_rec(parent), make_rec(c1), make_rec(c2), make_rec(c3)];
        let view = plan_schedule(
            &recs,
            &ScheduleOpts {
                group_subtrees: false,
                ..Default::default()
            },
        );
        assert!(!view.has_cycle);
        assert_eq!(view.waves.len(), 3);
        let wave_issues: Vec<Vec<String>> = view
            .waves
            .iter()
            .map(|w| {
                w.shards
                    .iter()
                    .flat_map(|s| s.issues.iter().cloned())
                    .collect()
            })
            .collect();
        assert!(wave_issues[0].contains(&"demo-c1".to_string()));
        assert_eq!(wave_issues[1], vec!["demo-c2".to_string()]);
        assert_eq!(wave_issues[2], vec!["demo-c3".to_string()]);
        assert_eq!(view.critical_path, vec!["demo-c1", "demo-c2", "demo-c3"]);
        assert_eq!(view.makespan, 6);
    }

    #[test]
    fn subtree_grouping_clusters_parent_and_siblings_into_one_shard() {
        let mut p = RecSpec::new("demo-parent");
        p.files = Some("src/p.rs");
        let mut a = RecSpec::new("demo-a");
        a.parent = Some("demo-parent");
        a.files = Some("src/a.rs");
        let mut b = RecSpec::new("demo-b");
        b.parent = Some("demo-parent");
        b.files = Some("src/b.rs");
        let mut other = RecSpec::new("demo-other");
        other.files = Some("src/other.rs");

        let recs = vec![make_rec(p), make_rec(a), make_rec(b), make_rec(other)];
        let grouped = plan_schedule(&recs, &ScheduleOpts::default());
        assert_eq!(grouped.waves.len(), 1);
        assert_eq!(grouped.waves[0].shards.len(), 2);
        assert!(
            grouped.waves[0]
                .shards
                .iter()
                .any(|s| s.issues.len() == 3 && s.issues.contains(&"demo-a".to_string()))
        );

        let ungrouped = plan_schedule(
            &recs,
            &ScheduleOpts {
                group_subtrees: false,
                ..Default::default()
            },
        );
        assert_eq!(ungrouped.waves.len(), 1);
        assert_eq!(ungrouped.waves[0].shards.len(), 4);
    }

    #[test]
    fn live_hold_fencing_blocks_colliding_scopes_and_dependents() {
        let mut held = RecSpec::new("demo-held");
        held.state = "STARTED";
        held.claimed_by = Some("seat-1");
        held.files = Some("crates/core/src/**");
        held.target = Some("gpu");

        let mut scope_hit = RecSpec::new("demo-scope-hit");
        scope_hit.files = Some("crates/core/src/lib.rs");

        let mut target_hit = RecSpec::new("demo-target-hit");
        target_hit.target = Some("gpu");

        let mut dep_hit = RecSpec::new("demo-dep-hit");
        dep_hit.blocked_by = Some("demo-held");
        dep_hit.files = Some("crates/other/src/a.rs");

        let mut free = RecSpec::new("demo-free");
        free.files = Some("crates/free/src/a.rs");

        let recs = vec![
            make_rec(held),
            make_rec(scope_hit),
            make_rec(target_hit),
            make_rec(dep_hit),
            make_rec(free),
        ];

        let fenced = plan_schedule(&recs, &ScheduleOpts::default());
        let wait_ids: Vec<&str> = fenced.waits.iter().map(|w| w.issue.as_str()).collect();
        assert_eq!(
            wait_ids,
            vec!["demo-dep-hit", "demo-scope-hit", "demo-target-hit"]
        );
        assert!(
            fenced
                .waits
                .iter()
                .all(|w| w.holders == vec!["seat-1".to_string()])
        );
        assert_eq!(fenced.waves.len(), 1);
        assert_eq!(fenced.waves[0].shards[0].issues, vec!["demo-free"]);

        let unfenced = plan_schedule(
            &recs,
            &ScheduleOpts {
                fence_active_claims: false,
                ..Default::default()
            },
        );
        assert!(unfenced.waits.is_empty());
        assert!(!unfenced.waves.is_empty());
    }

    #[test]
    fn unscoped_policies_warn_serialize_and_project_lock() {
        let mut u1 = RecSpec::new("alpha-u1");
        u1.project = "alpha";
        let mut u2 = RecSpec::new("beta-u2");
        u2.project = "beta";
        let mut s1 = RecSpec::new("alpha-s1");
        s1.project = "alpha";
        s1.files = Some("alpha/a.rs");
        let mut s2 = RecSpec::new("gamma-s2");
        s2.project = "gamma";
        s2.files = Some("gamma/b.rs");

        let recs = vec![make_rec(u1), make_rec(u2), make_rec(s1), make_rec(s2)];

        let warn = plan_schedule(
            &recs,
            &ScheduleOpts {
                workers: 8,
                unscoped: UnscopedMode::Warn,
                ..Default::default()
            },
        );
        assert_eq!(warn.unscoped, vec!["alpha-u1", "beta-u2"]);
        assert_eq!(warn.waves[0].shards.len(), 4);

        let serialized = plan_schedule(
            &recs,
            &ScheduleOpts {
                workers: 8,
                unscoped: UnscopedMode::Serialize,
                ..Default::default()
            },
        );
        assert_eq!(serialized.waves[0].shards.len(), 3);
        assert!(
            serialized.waves[0]
                .shards
                .iter()
                .any(|s| s.issues == vec!["alpha-u1", "beta-u2"] && s.has_unscoped)
        );

        let project_lock = plan_schedule(
            &recs,
            &ScheduleOpts {
                workers: 8,
                unscoped: UnscopedMode::ProjectLock,
                ..Default::default()
            },
        );
        assert_eq!(project_lock.waves[0].shards.len(), 3);
        assert!(
            project_lock.waves[0]
                .shards
                .iter()
                .any(|s| s.issues == vec!["alpha-s1", "alpha-u1"])
        );
    }

    fn titled<'a>(id: &'a str, title: &'a str) -> RecSpec<'a> {
        let mut spec = RecSpec::new(id);
        spec.title = Some(title);
        spec
    }

    fn repo_opts(names: &[&str]) -> ScheduleOpts {
        ScheduleOpts {
            workers: 16,
            repo_scopes: true,
            repo_names: names.iter().map(|name| (*name).to_string()).collect(),
            ..Default::default()
        }
    }

    /// Shards as `issues @ scopes`, sorted, of a plan with a single wave.
    fn shards_of(view: &ScheduleView) -> Vec<String> {
        assert_eq!(view.waves.len(), 1, "{view:?}");
        let mut out: Vec<String> = view.waves[0]
            .shards
            .iter()
            .map(|s| {
                let mut issues = s.issues.clone();
                issues.sort();
                format!("{} @ {}", issues.join("+"), s.scopes.join("+"))
            })
            .collect();
        out.sort();
        out
    }

    #[test]
    fn issues_of_one_repository_share_a_shard_only_when_asked() {
        let recs = [
            make_rec(titled("demo-a", "storage: compact the log")),
            make_rec(titled("demo-b", "Storage: drop the old index")),
            make_rec(titled("demo-c", "gateway: retry once")),
            make_rec(titled("demo-d", "gateway: log the peer")),
            make_rec(titled("demo-e", "single: only one of these")),
        ];
        let view = plan_schedule(&recs, &repo_opts(&[]));
        assert_eq!(
            shards_of(&view),
            [
                "demo-a+demo-b @ repo:storage",
                "demo-c+demo-d @ repo:gateway",
                "demo-e @ ",
            ]
        );
        assert_eq!(view.unscoped, ["demo-e"]);

        let plain = plan_schedule(
            &recs,
            &ScheduleOpts {
                repo_scopes: false,
                ..repo_opts(&["single"])
            },
        );
        assert_eq!(plain.waves[0].shards.len(), 5);
        assert_eq!(plain.unscoped.len(), 5);
    }

    #[test]
    fn a_listed_name_is_a_repository_with_one_issue() {
        let recs = [make_rec(titled("demo-a", "single: only one of these"))];
        for name in ["single", " Single "] {
            let view = plan_schedule(&recs, &repo_opts(&[name]));
            assert_eq!(shards_of(&view), ["demo-a @ repo:single"]);
            assert!(view.unscoped.is_empty());
        }
    }

    #[test]
    fn declared_scopes_win_over_the_repository_in_the_title() {
        let mut files = titled("demo-files", "storage: rewrite the reader");
        files.files = Some("crates/reader/**");
        let mut target = titled("demo-target", "storage: land the tag");
        target.target = Some("release");
        let mut nothing = titled("demo-nothing", "storage: tidy up");
        nothing.files = Some("./");
        let recs = [
            make_rec(titled("demo-a", "storage: compact the log")),
            make_rec(files),
            make_rec(target),
            make_rec(nothing),
        ];
        let view = plan_schedule(&recs, &repo_opts(&["storage"]));
        assert_eq!(
            shards_of(&view),
            [
                "demo-a+demo-nothing @ repo:storage",
                "demo-files @ crates/reader/**",
                "demo-target @ target:release",
            ]
        );
    }

    #[test]
    fn a_claim_holds_the_rest_of_its_repository() {
        let mut claimed = titled("demo-a", "storage: compact the log");
        claimed.state = "STARTED";
        claimed.claimed_by = Some("seat-1");
        let mut declared = titled("demo-c", "storage: rewrite the reader");
        declared.files = Some("crates/reader/**");
        let recs = [
            make_rec(claimed),
            make_rec(titled("demo-b", "storage: drop the old index")),
            make_rec(declared),
        ];
        let view = plan_schedule(&recs, &repo_opts(&[]));
        assert_eq!(view.waits.len(), 1, "{view:?}");
        assert_eq!(view.waits[0].issue, "demo-b");
        assert_eq!(view.waits[0].holders, ["seat-1"]);
        assert_eq!(view.waits[0].shared, ["repo:storage"]);
        assert_eq!(shards_of(&view), ["demo-c @ crates/reader/**"]);
    }

    #[test]
    fn closed_issues_count_and_other_projects_do_not() {
        let mut done = titled("demo-a", "storage: compact the log");
        done.state = "DONE";
        let mut elsewhere = titled("other-a", "gateway: retry once");
        elsewhere.project = "other";
        let recs = [
            make_rec(done),
            make_rec(titled("demo-b", "storage: drop the old index")),
            make_rec(elsewhere),
            make_rec(titled("demo-c", "gateway: log the peer")),
        ];
        let everywhere = plan_schedule(&recs, &repo_opts(&[]));
        assert_eq!(
            shards_of(&everywhere),
            ["demo-b @ repo:storage", "demo-c+other-a @ repo:gateway",]
        );
        let one = plan_schedule(
            &recs,
            &ScheduleOpts {
                project: Some("demo".into()),
                ..repo_opts(&[])
            },
        );
        assert_eq!(shards_of(&one), ["demo-b @ repo:storage", "demo-c @ "]);
    }

    #[test]
    fn only_a_single_word_before_a_colon_and_a_space_names_a_repository() {
        for (title, name) in [
            ("storage: compact", Some("storage")),
            ("  my_repo-2.x: compact", Some("my_repo-2.x")),
            (".github: pin the runner", Some(".github")),
            ("Größe: messen", Some("größe")),
            ("storage:compact", None),
            ("storage :compact", None),
            ("storage", None),
            (": compact", None),
            ("-: compact", None),
            ("follow up: compact", None),
            ("fix(storage): compact", None),
            ("target:gpu: compact", None),
            ("**: compact", None),
            ("owner/storage: compact", None),
        ] {
            assert_eq!(title_repo(title).as_deref(), name, "{title:?}");
        }
        assert_eq!(parse_repo_name(" Storage ").unwrap(), "storage");
        for bad in ["", " ", "two words", "owner/storage", "*", "storage:"] {
            let err = parse_repo_name(bad).unwrap_err().to_string();
            assert!(err.contains("is not a repository name"), "{err}");
        }
    }

    #[test]
    fn cycle_safety_reports_cycle_issues_without_panicking() {
        let mut a = RecSpec::new("demo-a");
        a.blocked_by = Some("demo-b");
        a.files = Some("src/a.rs");
        let mut b = RecSpec::new("demo-b");
        b.blocked_by = Some("demo-a");
        b.files = Some("src/b.rs");
        let mut done = RecSpec::new("demo-done");
        done.state = "DONE";

        let recs = vec![make_rec(a), make_rec(b), make_rec(done)];
        let view = plan_schedule(&recs, &ScheduleOpts::default());
        assert!(view.has_cycle);
        assert_eq!(view.cycle_issues, vec!["demo-a", "demo-b"]);
        let scheduled: Vec<&str> = view
            .waves
            .iter()
            .flat_map(|wave| wave.shards.iter().flat_map(|shard| shard.issues.iter()))
            .map(String::as_str)
            .collect();
        assert!(
            !scheduled.contains(&"demo-a") && !scheduled.contains(&"demo-b"),
            "cycle members are not a runnable wave: {view:?}"
        );
        let text = render_schedule(&view);
        assert!(
            text.contains("warning: dependency cycle detected"),
            "{text}"
        );
    }

    #[test]
    fn schedule_layout_loads_project_and_filters_case_insensitively() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), DEFAULT_PREFIX);
        std::fs::create_dir_all(layout.projects_dir()).unwrap();
        let f1 = vec!["src/a.rs".to_string()];
        let f2 = vec!["src/b.rs".to_string()];
        create(
            &layout,
            "alpha",
            "First",
            CreateOpts {
                files: &f1,
                effort: Some("3h"),
                ..Default::default()
            },
        )
        .unwrap();
        create(
            &layout,
            "beta",
            "Second",
            CreateOpts {
                files: &f2,
                effort: Some("5h"),
                ..Default::default()
            },
        )
        .unwrap();

        let view = schedule_layout(
            &layout,
            &ScheduleOpts {
                project: Some("ALPHA".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(view.total_work, 3);
        assert_eq!(view.makespan, 3);
        assert_eq!(view.waves.len(), 1);
        assert_eq!(view.waves[0].shards.len(), 1);
    }

    #[test]
    fn schedule_layout_honors_ordered_cross_project_nested_and_refiled_parents() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), DEFAULT_PREFIX);
        let alpha = dir.path().join("Software/alpha/issues.org");
        let nested = dir.path().join("Software/group/sub/issues.org");
        let refiled_host = dir.path().join("Software/archive/issues.org");
        for p in [&alpha, &nested, &refiled_host] {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        }
        std::fs::write(
            &nested,
            "#+VISSUE: 1\n#+TODO: TODO | DONE\n\n* TODO Nested Parent\n:PROPERTIES:\n:ID: group/sub-p1\n:ORDERED: t\n:END:\n",
        )
        .unwrap();
        std::fs::write(
            &refiled_host,
            "#+VISSUE: 1\n#+TODO: TODO | DONE\n\n* TODO Refiled Parent\n:PROPERTIES:\n:ID: oldproj-p2\n:ORDERED: t\n:END:\n",
        )
        .unwrap();
        std::fs::write(
            &alpha,
            "#+VISSUE: 1\n#+TODO: TODO | DONE\n\n\
* TODO N1\n:PROPERTIES:\n:ID: alpha-n1\n:PARENT: group/sub-p1\n:FILES: src/n1.rs\n:END:\n\
* TODO N2\n:PROPERTIES:\n:ID: alpha-n2\n:PARENT: group/sub-p1\n:FILES: src/n2.rs\n:END:\n\
* TODO R1\n:PROPERTIES:\n:ID: alpha-r1\n:PARENT: oldproj-p2\n:FILES: src/r1.rs\n:END:\n\
* TODO R2\n:PROPERTIES:\n:ID: alpha-r2\n:PARENT: oldproj-p2\n:FILES: src/r2.rs\n:END:\n",
        )
        .unwrap();

        let view = schedule_layout(
            &layout,
            &ScheduleOpts {
                project: Some("alpha".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            view.waves.len(),
            2,
            "ordered cross-project parents must serialize children into 2 waves: {view:?}"
        );
        let w0: Vec<&str> = view.waves[0]
            .shards
            .iter()
            .flat_map(|s| s.issues.iter().map(String::as_str))
            .collect();
        let w1: Vec<&str> = view.waves[1]
            .shards
            .iter()
            .flat_map(|s| s.issues.iter().map(String::as_str))
            .collect();
        assert!(
            w0.contains(&"alpha-n1") && w0.contains(&"alpha-r1"),
            "{w0:?}"
        );
        assert!(
            w1.contains(&"alpha-n2") && w1.contains(&"alpha-r2"),
            "{w1:?}"
        );
    }

    #[test]
    fn schedule_layout_one_scan_for_external_and_missing_parents() {
        super::reset_load_counters();
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), DEFAULT_PREFIX);
        let write = |rel: &str, body: &str| {
            let path = dir.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        };
        let board = |body: &str| format!("#+VISSUE: 1\n#+TODO: TODO | DONE\n\n{body}");
        let ordered = |title: &str, id: &str| {
            board(&format!(
                "* TODO {title}\n:PROPERTIES:\n:ID: {id}\n:ORDERED: t\n:END:\n"
            ))
        };
        for row in [
            "Software/group/sub/issues.org|Nested Parent|group/sub-p1",
            "Software/delta/issues.org|Named Parent|delta-p",
            "Software/archive/issues.org|Refiled Parent|oldproj-p2",
            "Software/gamma/issues.org|Other Refiled|beta-ord",
        ] {
            let (rel, rest) = row.split_once('|').unwrap();
            let (title, id) = rest.split_once('|').unwrap();
            write(rel, &ordered(title, id));
        }
        write(
            "Software/decoy/issues.org",
            &board("* TODO Decoy\n:PROPERTIES:\n:ID: decoy-x\n:END:\n"),
        );
        let child = |id: &str, parent: &str, file: &str| {
            format!(
                "* TODO {id}\n:PROPERTIES:\n:ID: {id}\n:PARENT: {parent}\n:FILES: {file}\n:END:\n"
            )
        };
        write(
            "Software/alpha/issues.org",
            &board(&format!(
                "{}{}{}{}{}{}{}{}{}{}{}",
                child("alpha-n1", "group/sub-p1", "src/n1.rs"),
                child("alpha-n2", "group/sub-p1", "src/n2.rs"),
                child("alpha-d1", "delta-p", "src/d1.rs"),
                child("alpha-d2", "delta-p", "src/d2.rs"),
                child("alpha-r1", "oldproj-p2", "src/r1.rs"),
                child("alpha-r2", "oldproj-p2", "src/r2.rs"),
                child("alpha-g1", "beta-ord", "src/g1.rs"),
                child("alpha-g2", "beta-ord", "src/g2.rs"),
                child("alpha-m1", "nope-1", "src/m1.rs"),
                child("alpha-m2", "nope-2", "src/m2.rs"),
                child("alpha-m3", "ghost-zzz", "src/m3.rs"),
            )),
        );

        let view = schedule_layout(
            &layout,
            &ScheduleOpts {
                project: Some("alpha".into()),
                workers: 16,
                ..Default::default()
            },
        )
        .unwrap();
        let loads = super::project_loads();
        let count = |name: &str| {
            loads
                .iter()
                .filter(|loaded| loaded.as_str() == name)
                .count()
        };
        assert_eq!(
            super::fallback_scans(),
            1,
            "five unresolved parents must share one fallback scan, loads={loads:?}"
        );
        for name in ["alpha", "group/sub", "delta", "archive", "gamma", "decoy"] {
            assert_eq!(count(name), 1, "{name} loads={loads:?}");
        }
        assert_eq!(loads.len(), 6, "{loads:?}");

        assert_eq!(view.waves.len(), 2, "{view:?}");
        let wave_issues = |idx: usize| -> Vec<&str> {
            view.waves[idx]
                .shards
                .iter()
                .flat_map(|shard| shard.issues.iter().map(String::as_str))
                .collect()
        };
        let w0 = wave_issues(0);
        let w1 = wave_issues(1);
        for id in ["alpha-n1", "alpha-d1", "alpha-r1", "alpha-g1", "alpha-m1"] {
            assert!(w0.contains(&id), "{id} missing from wave 0: {w0:?}");
        }
        for id in ["alpha-n2", "alpha-d2", "alpha-r2", "alpha-g2"] {
            assert!(w1.contains(&id), "{id} missing from wave 1: {w1:?}");
        }
    }

    fn issues_of(view: &ScheduleView) -> Vec<String> {
        view.waves
            .iter()
            .flat_map(|wave| wave.shards.iter().flat_map(|shard| shard.issues.clone()))
            .collect()
    }

    #[test]
    fn equal_weights_break_ties_by_priority_then_id_independent_of_input_order() {
        let mut low = RecSpec::new("demo-a");
        low.priority = 'C';
        low.files = Some("src/a.rs");
        low.effort = Some("2h");
        let mut high = RecSpec::new("demo-b");
        high.priority = 'A';
        high.files = Some("src/b.rs");
        high.effort = Some("2h");
        let opts = ScheduleOpts {
            workers: 1,
            group_subtrees: false,
            ..Default::default()
        };
        let forward = plan_schedule(&[make_rec(low), make_rec(high)], &opts);
        let low = RecSpec::new("demo-a");
        let mut low = low;
        low.priority = 'C';
        low.files = Some("src/a.rs");
        low.effort = Some("2h");
        let mut high = RecSpec::new("demo-b");
        high.priority = 'A';
        high.files = Some("src/b.rs");
        high.effort = Some("2h");
        let reverse = plan_schedule(&[make_rec(high), make_rec(low)], &opts);
        assert_eq!(
            forward.waves[0].shards[0].issues,
            vec!["demo-b".to_string(), "demo-a".to_string()]
        );
        assert_eq!(forward, reverse);

        let mut first = RecSpec::new("demo-b");
        first.files = Some("src/b.rs");
        first.effort = Some("2h");
        let mut second = RecSpec::new("demo-a");
        second.files = Some("src/a.rs");
        second.effort = Some("2h");
        let tied = plan_schedule(&[make_rec(first), make_rec(second)], &opts);
        assert_eq!(
            tied.waves[0].shards[0].issues,
            vec!["demo-a".to_string(), "demo-b".to_string()]
        );
    }

    #[test]
    fn minute_efforts_and_missing_files_keep_distinct_weights() {
        let mut heavy = RecSpec::new("demo-a");
        heavy.files = Some("src/a.rs");
        heavy.effort = Some("90min");
        let mut light = RecSpec::new("demo-b");
        light.files = Some("src/b.rs");
        light.effort = Some("30min");
        let opts = ScheduleOpts {
            workers: 1,
            group_subtrees: false,
            ..Default::default()
        };
        let view = plan_schedule(&[make_rec(light), make_rec(heavy)], &opts);
        assert_eq!(
            view.waves[0].shards[0].issues,
            vec!["demo-a".to_string(), "demo-b".to_string()],
            "90min (weight 2) packs before 30min (weight 1): {view:?}"
        );
        assert_eq!(view.waves[0].shards[0].weight, 3);
        assert_eq!(view.total_work, 3);
        assert_eq!(view.makespan, 2);

        let mut small = RecSpec::new("demo-a");
        small.effort = Some("1h");
        let mut large = RecSpec::new("demo-b");
        large.effort = Some("5h");
        let unscoped = plan_schedule(&[make_rec(small), make_rec(large)], &opts);
        assert_eq!(
            unscoped.unscoped,
            vec!["demo-a".to_string(), "demo-b".to_string()]
        );
        assert_eq!(
            unscoped.waves[0].shards[0].issues,
            vec!["demo-b".to_string(), "demo-a".to_string()]
        );
        assert_eq!(unscoped.total_work, 6);
        assert_eq!(unscoped.makespan, 5);
    }

    #[test]
    fn project_scope_fences_outside_blockers_claims_and_earlier_siblings() {
        let mut local = RecSpec::new("alpha-work");
        local.project = "alpha";
        local.files = Some("src/a.rs");
        local.blocked_by = Some("beta-blk");
        let mut blocker = RecSpec::new("beta-blk");
        blocker.project = "beta";
        blocker.files = Some("src/b.rs");
        let mut claim = RecSpec::new("beta-claim");
        claim.project = "beta";
        claim.state = "STARTED";
        claim.claimed_by = Some("seat");
        claim.files = Some("src/**");
        let mut hit = RecSpec::new("alpha-hit");
        hit.project = "alpha";
        hit.files = Some("src/hit.rs");

        let opts = ScheduleOpts {
            project: Some("alpha".into()),
            ..Default::default()
        };
        let view = plan_schedule(
            &[
                make_rec(local),
                make_rec(blocker),
                make_rec(claim),
                make_rec(hit),
            ],
            &opts,
        );
        assert!(issues_of(&view).is_empty(), "{view:?}");
        let waits: Vec<&str> = view.waits.iter().map(|wait| wait.issue.as_str()).collect();
        assert_eq!(waits, vec!["alpha-hit", "alpha-work"]);
        assert!(
            view.waits.iter().any(|wait| {
                wait.issue == "alpha-work" && wait.shared.iter().any(|id| id == "beta-blk")
            }),
            "{view:?}"
        );
        assert!(
            view.waits
                .iter()
                .any(|wait| wait.issue == "alpha-hit" && wait.holders == vec!["seat".to_string()]),
            "{view:?}"
        );

        let mut parent = RecSpec::new("gamma-p");
        parent.project = "gamma";
        parent.ordered = true;
        let mut earlier = RecSpec::new("alpha-c");
        earlier.project = "alpha";
        earlier.parent = Some("gamma-p");
        earlier.files = Some("src/earlier.rs");
        earlier.line_start = 1;
        let mut later = RecSpec::new("beta-c");
        later.project = "beta";
        later.parent = Some("gamma-p");
        later.files = Some("src/later.rs");
        later.line_start = 1;
        let scoped = plan_schedule(
            &[make_rec(parent), make_rec(later), make_rec(earlier)],
            &ScheduleOpts {
                project: Some("beta".into()),
                group_subtrees: false,
                ..Default::default()
            },
        );
        assert!(
            issues_of(&scoped).iter().all(|id| id != "beta-c"),
            "beta-c waits for the earlier alpha sibling: {scoped:?}"
        );
        assert!(
            scoped
                .waits
                .iter()
                .any(|wait| wait.issue == "beta-c" && wait.shared.iter().any(|id| id == "alpha-c")),
            "{scoped:?}"
        );
    }

    #[test]
    fn project_scope_reports_a_cycle_through_another_project() {
        let mut left = RecSpec::new("alpha-a");
        left.project = "alpha";
        left.blocked_by = Some("beta-b");
        left.files = Some("src/a.rs");
        let mut right = RecSpec::new("beta-b");
        right.project = "beta";
        right.blocked_by = Some("alpha-a");
        right.files = Some("src/b.rs");
        let view = plan_schedule(
            &[make_rec(left), make_rec(right)],
            &ScheduleOpts {
                project: Some("ALPHA".into()),
                ..Default::default()
            },
        );
        assert!(view.has_cycle, "{view:?}");
        assert_eq!(
            view.cycle_issues,
            vec!["alpha-a".to_string(), "beta-b".to_string()]
        );
        assert!(issues_of(&view).is_empty(), "{view:?}");
    }

    #[test]
    fn schedule_layout_loads_an_open_blocker_and_an_earlier_sibling() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), DEFAULT_PREFIX);
        let write = |rel: &str, body: &str| {
            let path = dir.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        };
        let board = |body: &str| format!("#+VISSUE: 1\n#+TODO: TODO | DONE\n\n{body}");
        write(
            "Software/gamma/issues.org",
            &board("* TODO Parent\n:PROPERTIES:\n:ID: gamma-p\n:ORDERED: t\n:END:\n"),
        );
        write(
            "Software/alpha/issues.org",
            &board(
                "* TODO Earlier\n:PROPERTIES:\n:ID: alpha-c\n:PARENT: gamma-p\n:FILES: src/a.rs\n:END:\n",
            ),
        );
        write(
            "Software/beta/issues.org",
            &board(
                "* TODO Later\n:PROPERTIES:\n:ID: beta-c\n:PARENT: gamma-p\n:FILES: src/b.rs\n:END:\n\
                 * TODO Blocked\n:PROPERTIES:\n:ID: beta-w\n:BLOCKED_BY: alpha-blk\n:FILES: src/w.rs\n:END:\n",
            ),
        );
        write(
            "Software/alpha/issues.org",
            &board(
                "* TODO Earlier\n:PROPERTIES:\n:ID: alpha-c\n:PARENT: gamma-p\n:FILES: src/a.rs\n:END:\n\
                 * TODO Blocker\n:PROPERTIES:\n:ID: alpha-blk\n:FILES: src/blk.rs\n:END:\n",
            ),
        );
        let view = schedule_layout(
            &layout,
            &ScheduleOpts {
                project: Some("beta".into()),
                group_subtrees: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            view.waits.iter().any(|wait| wait.issue == "beta-c"),
            "{view:?}"
        );
        assert!(
            view.waits.iter().any(|wait| wait.issue == "beta-w"),
            "{view:?}"
        );
        assert!(issues_of(&view).is_empty(), "{view:?}");
    }
}
