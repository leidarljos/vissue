//! In-memory query facade over a parsed issue catalog.

use chrono::Local;
use std::collections::{HashMap, HashSet};
use std::fs;

use crate::config::Layout;
use crate::error::{Error, Result};
use crate::graph::DependencyGraph;
use crate::model::{IssueHeading, READY_STATES};
use crate::related::related_hits_from;
use crate::report::parse_org_date;
use crate::store::{IssueDoc, list_projects, project_selected};
use crate::views::{
    AgendaRow, ClaimRow, Excerpt, IssueDetail, IssueRec, IssueRow, ListQuery, Recall, RecallInput,
    SearchHit, TreeNode, WalkHit,
};

pub(crate) const BODY_EXCERPT_MAX_LINES: usize = 40;
pub(crate) const BODY_EXCERPT_MAX_CHARS: usize = 4000;

/// Line and character caps for one body excerpt.
///
/// [`Default`] is 40 lines and 4000 characters, the caps a preview used
/// before a caller could pass its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExcerptLimits {
    /// Most lines of the heading to keep.
    pub lines: usize,
    /// Most characters of that slice to keep.
    ///
    /// Counted in bytes, and stopped before a character would be split.
    pub chars: usize,
}

impl Default for ExcerptLimits {
    fn default() -> Self {
        Self {
            lines: BODY_EXCERPT_MAX_LINES,
            chars: BODY_EXCERPT_MAX_CHARS,
        }
    }
}

/// Build an O(1) id-to-index map over `issues` for
/// [`CatalogService::from_recs_indexed`].
#[must_use]
pub fn index_by_id(issues: &[IssueRec]) -> HashMap<String, usize> {
    let mut by_id = HashMap::with_capacity(issues.len());
    for (idx, rec) in issues.iter().enumerate() {
        by_id.insert(rec.heading.id.clone(), idx);
    }
    by_id
}

/// An owned, reusable view of one tracker corpus.
///
/// Loading a snapshot reads every project once, shares parsed setup-file
/// settings across those reads, and indexes live claims by issue id. Callers
/// that perform several queries can keep this value for the lifetime of one
/// operation instead of reloading the tracker or invoking the `vissue`
/// executable to discover claims.
#[derive(Debug)]
pub struct CatalogSnapshot {
    issues: Vec<IssueRec>,
    by_id: HashMap<String, usize>,
    claims: HashMap<String, String>,
}

impl CatalogSnapshot {
    /// Load one tracker and build its claim index.
    ///
    /// # Errors
    ///
    /// Returns an error if a project directory cannot be listed or an
    /// `issues.org` cannot be read or parsed.
    pub fn load(layout: &Layout) -> Result<Self> {
        Ok(Self::from_recs(load_recs(layout)?))
    }

    /// Own records that a caller has already loaded and build their claim
    /// index without touching the tracker.
    #[must_use]
    pub fn from_recs(issues: Vec<IssueRec>) -> Self {
        let by_id = index_by_id(&issues);
        let claims = issues
            .iter()
            .filter_map(|rec| {
                rec.heading
                    .claimed_by()
                    .map(|holder| (rec.heading.id.clone(), holder.to_string()))
            })
            .collect();
        Self {
            issues,
            by_id,
            claims,
        }
    }

    /// Every parsed issue record, in project and file order.
    #[must_use]
    pub fn records(&self) -> &[IssueRec] {
        &self.issues
    }

    /// Consume the snapshot and return its records without cloning them.
    #[must_use]
    pub fn into_records(self) -> Vec<IssueRec> {
        self.issues
    }

    /// Every live claim as `(issue id, holder)`, in unspecified order.
    pub fn claims(&self) -> impl Iterator<Item = (&str, &str)> {
        self.claims
            .iter()
            .map(|(id, holder)| (id.as_str(), holder.as_str()))
    }

    /// The identity holding `id` in this snapshot, when it has a live claim.
    #[must_use]
    pub fn claimed_by(&self, id: &str) -> Option<&str> {
        self.claims.get(id).map(String::as_str)
    }

    /// Read-only catalog queries over this snapshot.
    #[must_use]
    pub fn service(&self) -> CatalogService<'_> {
        CatalogService::from_recs_indexed(&self.issues, &self.by_id)
    }
}

/// Snapshot every heading across every project, with the path `detail` and
/// `excerpt` need.
///
/// # Errors
///
/// Returns an error if a project directory cannot be listed or an
/// `issues.org` cannot be read or parsed.
pub fn load_recs(layout: &Layout) -> Result<Vec<IssueRec>> {
    load_recs_from_projects(layout, list_projects(layout)?)
}

/// Snapshot every heading in projects matching `project` (case-insensitively),
/// avoiding directory walks and cache reads over unrelated projects.
///
/// # Errors
///
/// Returns an error if the projects directory cannot be read or a matching
/// `issues.org` cannot be parsed.
pub fn load_recs_for_project(layout: &Layout, project: &str) -> Result<Vec<IssueRec>> {
    let projects = crate::store::list_projects_matching(layout, project)?;
    load_recs_from_projects(layout, projects)
}

fn load_recs_from_projects(layout: &Layout, projects: Vec<String>) -> Result<Vec<IssueRec>> {
    use rayon::prelude::*;
    if projects.is_empty() {
        return Ok(Vec::new());
    }
    let setup_files = crate::org::setup_file_cache();
    let parse_one = |project: String| -> Result<Vec<IssueRec>> {
        crate::org::with_setup_file_cache(&setup_files, || {
            let path = layout.project_issues_path(&project);
            let doc = IssueDoc::parse_file(&project, &path)?;
            let tag_settings = doc.tag_settings.clone();
            let files: Vec<std::path::PathBuf> = doc
                .headings
                .iter()
                .map(|heading| doc.heading_path(&heading.id).to_path_buf())
                .collect();
            Ok(doc
                .headings
                .into_iter()
                .zip(files)
                .map(|(heading, file)| IssueRec {
                    project: project.clone(),
                    heading,
                    path: file,
                    tag_settings: tag_settings.clone(),
                })
                .collect())
        })
    };
    if projects.len() == 1 {
        let project = projects.into_iter().next().expect("non-empty projects");
        return parse_one(project);
    }
    // See `store::load_all`: one file per project, nothing shared, and the
    // collect keeps project order.
    let per_project: Vec<Vec<IssueRec>> = projects
        .into_par_iter()
        .map(parse_one)
        .collect::<Result<Vec<_>>>()?;
    Ok(per_project.into_iter().flatten().collect())
}

/// The corpus a routed command reads once per tracker. Inside
/// [`with_shared_corpus`], [`shared_recs`] and [`shared_all`] parse each
/// layout once and hand every later caller the same copy; outside it they
/// read afresh, so a long-lived server never answers from a stale corpus.
/// A layout's identity: its root and prefix.
type LayoutKey = (std::path::PathBuf, String);
/// Every heading of a layout, keyed by id.
type Headings = std::sync::Arc<Vec<(String, IssueHeading)>>;

struct SharedCorpus {
    recs: Vec<(LayoutKey, std::sync::Arc<Vec<IssueRec>>)>,
    all: Vec<(LayoutKey, Headings)>,
    leak: bool,
}

static SHARED: std::sync::Mutex<Option<SharedCorpus>> = std::sync::Mutex::new(None);

fn layout_key(layout: &Layout) -> LayoutKey {
    (layout.root().to_path_buf(), layout.prefix().to_string())
}

/// Run `f` with each layout's corpus parsed at most once. A command that
/// reports per project over a routed tracker otherwise parses the whole
/// tracker once per project: 173 full parses for one `vissue claims` on a
/// large vault, 16 s and enough memory to wake the kernel's OOM killer.
/// With `leak`, the corpus is not freed at the end, for a process that
/// exits next and would spend longer in the allocator than the OS does.
pub fn with_shared_corpus<R>(leak: bool, f: impl FnOnce() -> R) -> R {
    {
        let mut slot = SHARED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = Some(SharedCorpus {
            recs: Vec::new(),
            all: Vec::new(),
            leak,
        });
    }
    let out = f();
    let taken = SHARED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(corpus) = taken
        && corpus.leak
    {
        std::mem::forget(corpus);
    }
    out
}

/// [`load_recs`], shared inside [`with_shared_corpus`].
///
/// # Errors
///
/// As [`load_recs`].
pub fn shared_recs(layout: &Layout) -> Result<std::sync::Arc<Vec<IssueRec>>> {
    let key = layout_key(layout);
    {
        let slot = SHARED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match slot.as_ref() {
            None => return Ok(std::sync::Arc::new(load_recs(layout)?)),
            Some(c) => {
                if let Some((_, recs)) = c.recs.iter().find(|(k, _)| *k == key) {
                    return Ok(recs.clone());
                }
            }
        }
    }
    let recs = std::sync::Arc::new(load_recs(layout)?);
    if let Some(c) = SHARED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_mut()
    {
        c.recs.push((key, recs.clone()));
    }
    Ok(recs)
}

/// [`crate::store::load_all`], shared inside [`with_shared_corpus`].
///
/// # Errors
///
/// As [`crate::store::load_all`].
pub fn shared_all(layout: &Layout) -> Result<std::sync::Arc<Vec<(String, IssueHeading)>>> {
    let key = layout_key(layout);
    {
        let slot = SHARED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match slot.as_ref() {
            None => return Ok(std::sync::Arc::new(crate::store::load_all(layout)?)),
            Some(c) => {
                if let Some((_, all)) = c.all.iter().find(|(k, _)| *k == key) {
                    return Ok(all.clone());
                }
            }
        }
    }
    let all = std::sync::Arc::new(crate::store::load_all(layout)?);
    if let Some(c) = SHARED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_mut()
    {
        c.all.push((key, all.clone()));
    }
    Ok(all)
}

/// Read-only queries over a cached `&[IssueRec]`.
#[derive(Debug)]
pub struct CatalogService<'a> {
    issues: &'a [IssueRec],
    by_id: Option<&'a HashMap<String, usize>>,
    unblock_scores: std::sync::OnceLock<HashMap<String, f64>>,
    known_cache: std::sync::OnceLock<HashSet<&'a str>>,
}

impl<'a> CatalogService<'a> {
    /// Query over an already-loaded catalog snapshot.
    pub fn from_recs(issues: &'a [IssueRec]) -> Self {
        Self {
            issues,
            by_id: None,
            unblock_scores: std::sync::OnceLock::new(),
            known_cache: std::sync::OnceLock::new(),
        }
    }

    /// Query over an already-loaded catalog snapshot with an O(1) id index.
    pub fn from_recs_indexed(issues: &'a [IssueRec], by_id: &'a HashMap<String, usize>) -> Self {
        Self {
            issues,
            by_id: Some(by_id),
            unblock_scores: std::sync::OnceLock::new(),
            known_cache: std::sync::OnceLock::new(),
        }
    }

    /// Underlying issue records held by this service.
    #[must_use]
    pub fn records(&self) -> &'a [IssueRec] {
        self.issues
    }

    /// Look up one issue record by id, using the prebuilt index when available.
    #[must_use]
    pub fn record_by_id(&self, id: &str) -> Option<&'a IssueRec> {
        if let Some(index) = self.by_id {
            if let Some(&pos) = index.get(id)
                && let Some(found) = self.issues.get(pos)
                && found.heading.id == id
            {
                return Some(found);
            }
            if index.len() == self.issues.len() {
                return None;
            }
        }
        self.issues.iter().find(|r| r.heading.id == id)
    }

    pub(crate) fn is_indexed(&self) -> bool {
        self.by_id.is_some()
    }

    fn is_known_id(&self, id: &str) -> bool {
        if let Some(index) = self.by_id
            && index.len() == self.issues.len()
        {
            return index
                .get(id)
                .and_then(|&pos| self.issues.get(pos))
                .is_some_and(|r| r.heading.id == id);
        }
        let known = self.known_cache.get_or_init(|| {
            self.issues
                .iter()
                .map(|rec| rec.heading.id.as_str())
                .collect()
        });
        known.contains(id)
    }

    fn unblock_scores(&self) -> &HashMap<String, f64> {
        self.unblock_scores.get_or_init(|| {
            DependencyGraph::from_headings(self.issues.iter().map(|rec| &rec.heading))
                .map(|graph| graph.unblock_scores())
                .unwrap_or_default()
        })
    }

    /// Count issues matching `project` without building or sorting rows.
    #[must_use]
    pub fn count_project(&self, project: Option<&str>) -> u64 {
        self.issues
            .iter()
            .filter(|rec| project_selected(&rec.project, project))
            .count() as u64
    }

    fn rec(&self, id: &str) -> Result<&'a IssueRec> {
        self.record_by_id(id)
            .ok_or_else(|| Error::IssueNotFound { id: id.to_string() })
    }

    /// List rows matching `q`, same filters and sort as [`issues_rows_from`].
    ///
    /// # Errors
    ///
    /// Does not fail for a parsed catalog.
    pub fn issues_rows(&self, q: ListQuery) -> Result<Vec<IssueRow>> {
        let mut picked: Vec<&IssueRec> = Vec::new();
        for rec in self.issues {
            if project_selected(&rec.project, q.project.as_deref())
                && q.state.as_deref().is_none_or(|s| rec.heading.state == s)
                && (!q.ready || READY_STATES.contains(&rec.heading.state.as_str()))
            {
                picked.push(rec);
            }
        }
        if q.ready && !picked.is_empty() {
            let holds = Holds::of_indexed(self.issues, &picked, self.by_id);
            picked.retain(|rec| !holds.hold(rec));
        }

        let is_known = |id: &str| self.is_known_id(id);
        // Fold the needle once. `list_query_matches` used to lowercase it
        // again for every heading.
        let needle = q.query.as_deref().map(str::to_lowercase);
        let mut rows: Vec<IssueRow> = Vec::new();
        for rec in picked {
            if let Some(needle) = needle.as_deref()
                && !list_query_matches(rec, needle)
            {
                continue;
            }
            rows.push(issue_row(rec, &is_known));
        }
        // Scores come from the whole corpus passed in, not the filtered rows: a
        // ready issue unblocks work that is itself still blocked, and that work
        // may sit in another project.
        let unblock = if q.ready && rows.len() > 1 {
            Some(self.unblock_scores())
        } else {
            None
        };
        // One-character priority strings sort as the chars do: UTF-8 byte
        // order matches scalar order. Sorting the rows themselves avoids a
        // second owned copy of state and id.
        rows.sort_by(|a, b| {
            let by_priority = a.priority.cmp(&b.priority);
            if by_priority != std::cmp::Ordering::Equal {
                return by_priority;
            }
            if let Some(scores) = unblock {
                let right = scores.get(&b.id).copied().unwrap_or(0.0);
                let left = scores.get(&a.id).copied().unwrap_or(0.0);
                let by_unblock = right.total_cmp(&left);
                if by_unblock != std::cmp::Ordering::Equal {
                    return by_unblock;
                }
            }
            a.state.cmp(&b.state).then_with(|| a.id.cmp(&b.id))
        });
        let mut out = rows;
        let offset = q.offset.unwrap_or(0);
        if offset >= out.len() {
            out.clear();
        } else if offset > 0 {
            out = out.split_off(offset);
        }
        if let Some(limit) = q.limit {
            out.truncate(limit);
        }
        Ok(out)
    }

    /// Actionable issues: TODO or STARTED with no open blocker.
    ///
    /// # Errors
    ///
    /// Does not fail for a parsed catalog.
    pub fn ready(&self, project: Option<&str>) -> Result<Vec<IssueRow>> {
        self.issues_rows(ListQuery {
            project: project.map(str::to_string),
            ready: true,
            ..ListQuery::default()
        })
    }

    /// One issue as a detail card, including body and logbook.
    ///
    /// # Errors
    ///
    /// Returns an error if `id` is not in the catalog.
    pub fn detail(&self, id: &str) -> Result<IssueDetail> {
        let is_known = |candidate: &str| self.is_known_id(candidate);
        Ok(issue_detail(self.rec(id)?, &is_known))
    }

    /// On-disk heading range, capped. Credential-shaped text is labeled, not withheld.
    ///
    /// # Errors
    ///
    /// Returns an error if `id` is not in the catalog, or the heading's file
    /// cannot be read.
    pub fn excerpt(&self, id: &str) -> Result<Excerpt> {
        self.excerpt_with(id, ExcerptLimits::default())
    }

    /// On-disk heading range, capped at `limits`.
    ///
    /// Credential-shaped text is labeled, not withheld. A sealed placeholder
    /// is returned as written, whatever `limits` says.
    ///
    /// # Errors
    ///
    /// Returns an error if `id` is not in the catalog, or the heading's file
    /// cannot be read.
    pub fn excerpt_with(&self, id: &str, limits: ExcerptLimits) -> Result<Excerpt> {
        excerpt_from(self.rec(id)?, limits)
    }

    /// Case-insensitive substring scan over id, title, properties, and body.
    ///
    /// # Errors
    ///
    /// Does not fail for a parsed catalog.
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<SearchHit>> {
        search_hits_from(self.issues, query, limit)
    }

    /// Live claims, oldest first, optionally narrowed by holder or project.
    ///
    /// # Errors
    ///
    /// Does not fail for a parsed catalog.
    pub fn claims(&self, holder: Option<&str>, project: Option<&str>) -> Result<Vec<ClaimRow>> {
        claims_from(self.issues, holder, project)
    }

    /// Dated open work in the next `days` days, plus anything already overdue.
    ///
    /// # Errors
    ///
    /// Does not fail for a parsed catalog.
    pub fn agenda(&self, days: i64, project: Option<&str>) -> Result<Vec<AgendaRow>> {
        agenda_rows_from(self.issues, days, project)
    }

    /// Parent/child subtree rooted at `id`.
    ///
    /// # Errors
    ///
    /// Returns an error if `id` is not in the catalog.
    pub fn tree(&self, id: &str) -> Result<TreeNode> {
        tree_from(self.issues, id)
    }

    /// Ranked related issues for `id`.
    ///
    /// # Errors
    ///
    /// Returns an error if `id` is not in the catalog.
    pub fn related(
        &self,
        id: &str,
        depth: usize,
        limit: usize,
    ) -> Result<Vec<crate::views::RelatedHit>> {
        related_hits_from(self.issues, id, depth, limit)
    }

    /// Issues whose `:PARENT:` points at `id`.
    ///
    /// # Errors
    ///
    /// Returns an error if `id` is not in the catalog and no children exist.
    pub fn children(&self, id: &str) -> Result<Vec<WalkHit>> {
        children_from(self.issues, id)
    }

    /// Transitive blocker ancestors, limited to `depth` hops.
    ///
    /// # Errors
    ///
    /// Returns an error if `id` is not in the catalog, or the blocker graph
    /// cannot be built.
    pub fn ancestors(&self, id: &str, depth: usize) -> Result<Vec<WalkHit>> {
        walk_from(self.issues, id, depth, WalkKind::Ancestors)
    }

    /// Transitive issues waiting on `id`, limited to `depth` hops.
    ///
    /// # Errors
    ///
    /// Returns an error if `id` is not in the catalog, or the blocker graph
    /// cannot be built.
    pub fn impact(&self, id: &str, depth: usize) -> Result<Vec<WalkHit>> {
        walk_from(self.issues, id, depth, WalkKind::Impact)
    }

    /// The working set for `id`: plan, declared inputs and their deeds, and
    /// what `id` has produced.
    ///
    /// # Errors
    ///
    /// Returns an error if `id` is not in the catalog, or the blocker graph
    /// cannot be built.
    pub fn recall(&self, id: &str, depth: usize, excerpts: bool) -> Result<crate::views::Recall> {
        self.recall_with(id, depth, excerpts, ExcerptLimits::default())
    }

    /// Same as [`Self::recall`], with excerpt caps in `limits`.
    ///
    /// The caps apply when `excerpts` is set. A sealed placeholder is
    /// returned as written.
    ///
    /// # Errors
    ///
    /// Returns an error if `id` is not in the catalog, or the blocker graph
    /// cannot be built.
    pub fn recall_with(
        &self,
        id: &str,
        depth: usize,
        excerpts: bool,
        limits: ExcerptLimits,
    ) -> Result<crate::views::Recall> {
        recall_from_with(self.issues, id, depth, excerpts, limits)
    }

    /// Issues that refer to `id` through an edge, a parent, a discovered-from
    /// or pivoted-to property, or a body mention.
    ///
    /// # Errors
    ///
    /// Returns an error if `id` is not in the catalog and no backlinks exist.
    pub fn backlinks(&self, id: &str) -> Result<Vec<WalkHit>> {
        backlinks_from(self.issues, id)
    }
}

/// List/ready rows, same filters and sort as [`crate::agent::issues_json`].
///
/// `list` orders by priority cookie, then state, then id. `ready` keeps the
/// cookie first and, within it, ranks by how much weighted work the issue
/// unblocks ([`DependencyGraph::unblock_score`], higher first). State and id
/// break the remaining ties, so a frontier where every score is equal keeps
/// the previous order. A blocker cycle cannot be scored and falls back to
/// that tie-break.
///
/// # Errors
///
/// Does not fail for a parsed catalog.
pub fn issues_rows_from(issues: &[IssueRec], q: ListQuery) -> Result<Vec<IssueRow>> {
    CatalogService::from_recs(issues).issues_rows(q)
}

/// What keeps a `ready` candidate back: an open blocker, or an open sibling
/// ahead of it under an `ORDERED` parent.
///
/// Only the ids the candidates name are looked up. The CLI asks once per
/// project, so anything here that indexes the whole corpus is paid once per
/// project: issues times projects, on a tracker of many small ones.
struct Holds<'a> {
    open_blockers: HashSet<&'a str>,
    /// Earliest open child under each `ORDERED` parent, by `line_start`.
    ///
    /// Holding a candidate is then one comparison. Keeping every sibling and
    /// scanning them per candidate was quadratic when one parent had the
    /// tracker's open children.
    ordered_earliest: HashMap<&'a str, usize>,
}

fn is_open(rec: &IssueRec) -> bool {
    rec.heading.state != "DONE" && rec.heading.state != "CANCELLED"
}

fn steps_out_of_order(rec: &IssueRec) -> bool {
    crate::org::org_property_is_set(&rec.heading.properties, "NOBLOCKING")
}

impl<'a> Holds<'a> {
    fn of_indexed(
        issues: &'a [IssueRec],
        candidates: &[&IssueRec],
        by_id: Option<&HashMap<String, usize>>,
    ) -> Self {
        let mut blockers: HashSet<&str> = HashSet::new();
        let mut parents: HashSet<&str> = HashSet::new();
        for rec in candidates {
            crate::org::visit_blocker_ids(&rec.heading.properties, |id| {
                blockers.insert(id);
                true
            });
            if !steps_out_of_order(rec)
                && let Some(parent) = rec.heading.parent()
            {
                parents.insert(parent);
            }
        }
        let mut open_blockers: HashSet<&'a str> = HashSet::new();
        // Should an id appear twice, its last heading decides whether it is
        // `ORDERED`.
        let mut parent_recs: HashMap<&'a str, &'a IssueRec> = HashMap::new();
        if !blockers.is_empty() || !parents.is_empty() {
            if let Some(index) = by_id
                && index.len() == issues.len()
            {
                Self::resolve_from_index(
                    issues,
                    index,
                    &blockers,
                    &parents,
                    &mut open_blockers,
                    &mut parent_recs,
                );
            } else {
                Self::resolve_by_scan(
                    issues,
                    &blockers,
                    &parents,
                    &mut open_blockers,
                    &mut parent_recs,
                );
            }
        }
        parent_recs
            .retain(|_, rec| crate::org::org_property_is_set(&rec.heading.properties, "ORDERED"));
        let mut ordered_earliest: HashMap<&'a str, usize> = HashMap::new();
        if !parent_recs.is_empty() {
            for rec in issues {
                if let Some(parent) = rec.heading.parent()
                    && parent_recs.contains_key(parent)
                    && is_open(rec)
                {
                    ordered_earliest
                        .entry(parent)
                        .and_modify(|min| {
                            if rec.heading.line_start < *min {
                                *min = rec.heading.line_start;
                            }
                        })
                        .or_insert(rec.heading.line_start);
                }
            }
        }
        Self {
            open_blockers,
            ordered_earliest,
        }
    }

    fn resolve_from_index(
        issues: &'a [IssueRec],
        index: &HashMap<String, usize>,
        blockers: &HashSet<&str>,
        parents: &HashSet<&str>,
        open_blockers: &mut HashSet<&'a str>,
        parent_recs: &mut HashMap<&'a str, &'a IssueRec>,
    ) {
        for id in blockers {
            if let Some(&pos) = index.get(*id)
                && let Some(rec) = issues.get(pos)
                && rec.heading.id == *id
                && is_open(rec)
            {
                open_blockers.insert(rec.heading.id.as_str());
            }
        }
        for &parent_id in parents {
            if let Some(&pos) = index.get(parent_id)
                && let Some(rec) = issues.get(pos)
                && rec.heading.id == parent_id
            {
                parent_recs.insert(rec.heading.id.as_str(), rec);
            }
        }
    }

    fn resolve_by_scan(
        issues: &'a [IssueRec],
        blockers: &HashSet<&str>,
        parents: &HashSet<&str>,
        open_blockers: &mut HashSet<&'a str>,
        parent_recs: &mut HashMap<&'a str, &'a IssueRec>,
    ) {
        for rec in issues {
            let id = rec.heading.id.as_str();
            if is_open(rec) && blockers.contains(id) {
                open_blockers.insert(id);
            }
            if parents.contains(id) {
                parent_recs.insert(id, rec);
            }
        }
    }

    fn hold(&self, rec: &IssueRec) -> bool {
        let mut blocked = false;
        crate::org::visit_blocker_ids(&rec.heading.properties, |id| {
            if self.open_blockers.contains(id) {
                blocked = true;
                return false;
            }
            true
        });
        if blocked {
            return true;
        }
        if steps_out_of_order(rec) {
            return false;
        }
        rec.heading
            .parent()
            .and_then(|parent| self.ordered_earliest.get(parent).copied())
            .is_some_and(|earliest| earliest < rec.heading.line_start)
    }
}

/// Non-default importance on the heading's declared edges.
///
/// Org links count only when the target satisfies `is_known`.
fn blocker_edges(heading: &IssueHeading) -> Vec<(String, f64)> {
    const KEYS: [&str; 4] = ["VISSUE_BLOCKED_BY", "BLOCKED_BY", "BLOCKEDBY", "BLOCKER"];
    if KEYS.iter().any(|key| heading.properties.contains_key(*key)) {
        heading.blocked_by_edges()
    } else {
        Vec::new()
    }
}

fn edge_weights_of(
    heading: &IssueHeading,
    blocker_edges: &[(String, f64)],
    is_known: &dyn Fn(&str) -> bool,
) -> std::collections::BTreeMap<String, std::collections::BTreeMap<String, crate::views::EdgeWeight>>
{
    let mut out = std::collections::BTreeMap::new();
    let mut put = |kind: &str, id: &str, weight: f64| {
        if crate::org::is_default_weight(weight) {
            return;
        }
        out.entry(kind.to_string())
            .or_insert_with(std::collections::BTreeMap::new)
            .insert(id.to_string(), crate::views::EdgeWeight(weight));
    };
    for (id, weight) in blocker_edges {
        put("blocked_by", id, *weight);
    }
    for (key, kind) in [
        (crate::props::PARENT, "parent"),
        (crate::props::DISCOVERED_FROM, "discovered_from"),
        (crate::props::PIVOTED_TO, "pivoted_to"),
    ] {
        // A token with no `*` weighs 1, and a weight of 1 is left out of the
        // map. Skip the split when the raw value cannot name one.
        if crate::props::get(&heading.properties, key).is_some_and(|raw| raw.contains('*'))
            && let Some((id, weight)) = crate::props::id_edge(&heading.properties, key)
        {
            put(kind, id, weight);
        }
    }
    if heading.body.contains('*') {
        for (id, weight) in crate::org::org_link_edges_matching(&heading.body, is_known) {
            put("org_link", &id, weight);
        }
    }
    out
}

/// Case-insensitive `contains` for a needle that is already lowercase.
///
/// ASCII haystacks are scanned in place. Folding the whole title, property,
/// and body allocated a string per field per row.
fn contains_folded(hay: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if needle_lower.is_ascii() && hay.is_ascii() {
        let n = needle_lower.as_bytes();
        return hay.len() >= n.len()
            && hay
                .as_bytes()
                .windows(n.len())
                .any(|window| window.eq_ignore_ascii_case(n));
    }
    hay.to_lowercase().contains(needle_lower)
}

fn list_query_matches(rec: &IssueRec, needle_lower: &str) -> bool {
    let h = &rec.heading;
    if contains_folded(&h.id, needle_lower) || contains_folded(&h.title, needle_lower) {
        return true;
    }
    if rec.tag_settings.matches_query(&h.tags(), needle_lower) {
        return true;
    }
    h.properties
        .iter()
        .any(|(k, v)| contains_folded(k, needle_lower) || contains_folded(v, needle_lower))
}

fn issue_row(rec: &IssueRec, is_known: &dyn Fn(&str) -> bool) -> IssueRow {
    let edges = blocker_edges(&rec.heading);
    let edge_weights = edge_weights_of(&rec.heading, &edges, is_known);
    IssueRow {
        id: rec.heading.id.clone(),
        state: rec.heading.state.clone(),
        priority: rec.heading.priority.to_string(),
        title: rec.heading.title.clone(),
        project: rec.project.clone(),
        blocked_by: edges.into_iter().map(|(id, _)| id).collect(),
        claimed_by: rec.heading.claimed_by().map(str::to_string),
        claimed_at: rec.heading.claimed_at().map(str::to_string),
        parent: rec.heading.parent().map(str::to_string),
        edge_weights,
        files: rec.heading.files(),
        effort: rec.heading.effort().map(str::to_string),
    }
}

fn issues_org_from_rec_path(path: &std::path::Path) -> std::path::PathBuf {
    if path.file_name().and_then(|s| s.to_str()) == Some("issues.org") {
        return path.to_path_buf();
    }
    if let Some(issues_dir) = path.parent()
        && issues_dir.file_name().and_then(|s| s.to_str()) == Some("issues")
        && let Some(project_dir) = issues_dir.parent()
    {
        return project_dir.join("issues.org");
    }
    path.to_path_buf()
}

fn issue_detail(rec: &IssueRec, is_known: &dyn Fn(&str) -> bool) -> IssueDetail {
    let issues_org = issues_org_from_rec_path(&rec.path);
    let sealed = crate::sealed::summary_for_issue(
        &issues_org,
        &rec.project,
        &rec.heading.id,
        !rec.path.is_dir(),
    )
    .ok()
    .flatten();
    let edges = blocker_edges(&rec.heading);
    let edge_weights = edge_weights_of(&rec.heading, &edges, is_known);
    IssueDetail {
        id: rec.heading.id.clone(),
        project: rec.project.clone(),
        title: rec.heading.title.clone(),
        state: rec.heading.state.clone(),
        priority: rec.heading.priority.to_string(),
        properties: rec.heading.properties.clone(),
        org_tags: rec.heading.org_tags.clone(),
        deeds: rec.heading.deeds(),
        tags: rec.tag_settings.all_tags(&rec.heading.tags()),
        blocked_by: edges.into_iter().map(|(id, _)| id).collect(),
        parent: rec.heading.parent().map(str::to_string),
        edge_weights,
        files: rec.heading.files(),
        effort: rec.heading.effort().map(str::to_string),
        claimed_by: rec.heading.claimed_by().map(str::to_string),
        claimed_at: rec.heading.claimed_at().map(str::to_string),
        file: format!(
            "{}:{}-{}",
            rec.path.display(),
            rec.heading.line_start,
            rec.heading.line_end
        ),
        line_start: rec.heading.line_start,
        line_end: rec.heading.line_end,
        body: rec.heading.body.trim_end().to_string(),
        logbook: rec
            .heading
            .logbook
            .iter()
            .map(|e| crate::views::LogbookLine {
                timestamp: e.timestamp.clone(),
                from_state: e.from_state.clone(),
                to_state: e.to_state.clone(),
                note: e.note.clone(),
                raw: e.raw.clone(),
            })
            .collect(),
        sealed,
    }
}

/// On-disk heading range, capped at `limits`.
///
/// Credential-shaped text is returned as stored. [`Excerpt::warning`] names
/// the marker on that shortened text; it does not replace the range.
///
/// # Errors
///
/// Returns an error if the heading's file cannot be read.
pub fn excerpt_from(rec: &IssueRec, limits: ExcerptLimits) -> Result<Excerpt> {
    if rec.path.is_dir() {
        if crate::sealed::is_locked_placeholder(&rec.heading) {
            return Ok(Excerpt {
                id: rec.heading.id.clone(),
                file: rec.path.display().to_string(),
                line_start: rec.heading.line_start,
                line_end: rec.heading.line_end,
                text: format!("[sealed: {} ({})]\n", rec.heading.id, rec.heading.title),
                suppressed: true,
                warning: None,
            });
        }
        let rendered = rec.heading.render();
        let lines: Vec<&str> = rendered.lines().collect();
        let end = lines.len().min(limits.lines);
        let mut text = lines[..end].join("\n");
        clip_to_chars(&mut text, limits.chars);
        let warning = secret_warning(&rec.heading.id, &text);
        return Ok(Excerpt {
            id: rec.heading.id.clone(),
            file: rec.path.display().to_string(),
            line_start: 1,
            line_end: lines.len(),
            text,
            suppressed: false,
            warning,
        });
    }
    let bytes = fs::read(&rec.path)?;
    let (from, to) =
        heading_line_bounds(rec.heading.line_start, rec.heading.line_end, limits.lines);
    let mut text = join_line_window(&bytes, from, to);
    clip_to_chars(&mut text, limits.chars);
    let warning = secret_warning(&rec.heading.id, &text);
    Ok(Excerpt {
        id: rec.heading.id.clone(),
        file: rec.path.display().to_string(),
        line_start: rec.heading.line_start,
        line_end: rec.heading.line_end,
        text,
        suppressed: false,
        warning,
    })
}

/// Half-open line window for a 1-based inclusive heading range.
///
/// `line_end < line_start` and a zero line cap are empty. Callers used to
/// slice `lines[from..to]` and panicked when a torn range made `to < from`.
fn heading_line_bounds(line_start: usize, line_end: usize, max_lines: usize) -> (usize, usize) {
    let from = line_start.saturating_sub(1);
    if max_lines == 0 || line_end < line_start {
        return (from, from);
    }
    let to = line_end.min(from.saturating_add(max_lines));
    (from, to)
}

/// Lines `from..to` of `bytes`, joined the way `str::lines` joins them.
///
/// A byte that is not UTF-8 is replaced in that line only. Bytes outside the
/// window are not decoded, so one bad byte elsewhere in a large file does
/// not fail the excerpt. A trailing newline does not add an empty line.
fn join_line_window(bytes: &[u8], from: usize, to: usize) -> String {
    if to <= from {
        return String::new();
    }
    let mut out = String::new();
    let mut idx = 0usize;
    let mut start = 0usize;
    let mut i = 0usize;
    let mut kept = 0usize;
    while i <= bytes.len() {
        let at_end = i == bytes.len();
        if at_end && start == bytes.len() {
            break;
        }
        if !at_end && bytes[i] != b'\n' {
            i += 1;
            continue;
        }
        if idx >= from && idx < to {
            let mut end = i;
            if end > start && bytes[end - 1] == b'\r' {
                end -= 1;
            }
            if kept > 0 {
                out.push('\n');
            }
            match std::str::from_utf8(&bytes[start..end]) {
                Ok(text) => out.push_str(text),
                Err(_) => out.push_str(&String::from_utf8_lossy(&bytes[start..end])),
            }
            kept += 1;
            if idx + 1 == to {
                break;
            }
        }
        if at_end {
            break;
        }
        idx += 1;
        i += 1;
        start = i;
        if idx >= to {
            break;
        }
    }
    out
}

/// Shorten `text` to `max_chars` bytes and mark the cut.
///
/// The cut moves back to a character boundary when `max_chars` would split
/// one. The `...` marker is the same one a preview has always used.
fn clip_to_chars(text: &mut String, max_chars: usize) {
    if text.len() <= max_chars {
        return;
    }
    let mut end = max_chars;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str("\n...");
}

/// The heading's on-disk text in full.
///
/// [`excerpt_from`] caps its output at the preview line cap, which is
/// right for a preview and wrong for handing the issue to someone as a
/// specification: an issue longer than the cap loses its tail silently. This
/// returns the whole range, so what comes back is what the file holds.
///
/// Credential-shaped text is returned as stored. A `[warn]` line is written
/// to stderr, once per issue per process: a pack or a second read of the
/// same heading does not need the line again, and the bytes written to a
/// file stay the heading.
///
/// # Errors
///
/// Returns an error if the heading's file cannot be read.
pub fn org_text_from(rec: &IssueRec) -> Result<String> {
    if rec.path.is_dir() {
        if crate::sealed::is_locked_placeholder(&rec.heading) {
            return Err(anyhow::anyhow!(
                "{} is an encrypted ticket and cannot be read as org without a matching age identity",
                rec.heading.id
            )
            .into());
        }
        let text = rec.heading.render();
        emit_secret_warning(&rec.heading.id, &text);
        return Ok(text);
    }
    let bytes = fs::read(&rec.path)?;
    let (from, to) = heading_line_bounds(rec.heading.line_start, rec.heading.line_end, usize::MAX);
    let text = join_line_window(&bytes, from, to);
    emit_secret_warning(&rec.heading.id, &text);
    Ok(text)
}

/// `[warn]` line when `text` looks like credential material.
///
/// The text is still returned. Callers that hand the heading to someone
/// as a tool result put this line in that result. Callers that write the
/// heading to a file print it on stderr instead, so the file stays the heading.
#[must_use]
pub fn secret_warning(id: &str, text: &str) -> Option<String> {
    secret_marker(text).map(|marker| {
        format!("[warn] {id} looks like secret material ({marker}); returned as stored")
    })
}

/// One stderr line per issue per process.
///
/// A pack walks every chosen heading, and a second `show --org` of the same
/// id in one process is the same fact. The heading bytes are unchanged.
fn emit_secret_warning(id: &str, text: &str) {
    let Some(label) = secret_warning(id, text) else {
        return;
    };
    use std::collections::BTreeSet;
    use std::sync::{Mutex, PoisonError};
    static WARNED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
    let mut warned = WARNED.lock().unwrap_or_else(PoisonError::into_inner);
    if warned.insert(id.to_string()) {
        eprintln!("{label}");
    }
}

/// Text shape of [`crate::agent::body_excerpt`].
///
/// Callers that already hold an [`Excerpt`] (a resident catalog, for
/// example) format it here instead of reading the tracker again.
#[must_use]
pub fn format_body_excerpt(excerpt: &Excerpt, limits: ExcerptLimits) -> String {
    if excerpt.suppressed {
        return excerpt.text.clone();
    }
    let from = excerpt.line_start.saturating_sub(1);
    let to = excerpt.line_end.min(from.saturating_add(limits.lines));
    let body = format!(
        "id: {}\nfile: {}:{}-{}\n--- excerpt (lines {}-{}) ---\n{}\n",
        excerpt.id,
        excerpt.file,
        excerpt.line_start,
        excerpt.line_end,
        from + 1,
        to,
        excerpt.text
    );
    match &excerpt.warning {
        Some(label) => format!("{label}\n{body}"),
        None => body,
    }
}

/// The marker that makes an excerpt look like it carries a credential.
///
/// The range is still returned. This names why a `[warn]` line was written.
/// It screens the shapes credentials are usually written in, and SECURITY.md
/// says plainly that the answer is to keep them out of issue bodies.
/// Widening it is cheap; relying on it is not.
pub(crate) fn secret_marker(excerpt: &str) -> Option<&'static str> {
    let lower = excerpt.to_lowercase();
    // PEM and OpenSSH private key blocks, whatever the algorithm.
    if lower.contains("-----begin") && lower.contains("private key") {
        return Some("a private key block");
    }
    for token in [
        "private_key",
        "secret_key",
        "client_secret",
        "access_token",
        "refresh_token",
        "bearer ",
        "authorization:",
        "aws_secret_access_key",
        "begin rsa",
        "begin openssh",
        "begin pgp private",
    ] {
        if lower.contains(token) {
            return Some("a credential keyword");
        }
    }
    // `key = value` shapes, judged on the name, with a value holding no space.
    for line in lower.lines() {
        let Some((name, value)) = line.split_once(['=', ':']) else {
            continue;
        };
        let name = name
            .trim()
            .trim_matches(|c: char| !c.is_alphanumeric() && c != '_');
        let value = value.trim().trim_matches(['"', '\'']);
        if value.len() < 12 || value.contains(char::is_whitespace) {
            continue;
        }
        if ["password", "passwd", "api_key", "apikey", "token", "secret"]
            .iter()
            .any(|needle| name.ends_with(needle))
        {
            return Some("an assignment to a credential name");
        }
    }
    // Token prefixes, matched on a whole word and in the case they are
    // issued in. A substring test here is what turns "making" into a cloud
    // key and "task-force" into an API one.
    for word in excerpt.split(|c: char| c.is_whitespace() || c == '"' || c == '\'') {
        let word = word.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-');
        if word.len() < 12 {
            continue;
        }
        for prefix in [
            "ghp_",
            "gho_",
            "ghs_",
            "github_pat_",
            "xoxb-",
            "xoxp-",
            "xoxa-",
            "xoxs-",
            "sk-",
            "AKIA",
            "ASIA",
            "glpat-",
        ] {
            if word.starts_with(prefix) {
                return Some("a vendor token prefix");
            }
        }
    }
    None
}

/// Case-insensitive substring scan over id, title, properties, and body.
///
/// # Errors
///
/// Does not fail for a parsed catalog.
pub fn search_hits_from(issues: &[IssueRec], query: &str, limit: usize) -> Result<Vec<SearchHit>> {
    let needle = query.to_lowercase();
    let mut hits: Vec<(char, String, String, SearchHit)> = Vec::new();
    for rec in issues {
        let h = &rec.heading;
        if !search_haystack(rec).to_lowercase().contains(&needle)
            && !rec.tag_settings.matches_query(&h.tags(), &needle)
        {
            continue;
        }
        hits.push((
            h.priority,
            h.state.clone(),
            h.id.clone(),
            SearchHit {
                id: h.id.clone(),
                project: rec.project.clone(),
                state: h.state.clone(),
                priority: h.priority.to_string(),
                title: h.title.clone(),
                snippet: search_snippet(rec, &needle),
            },
        ));
    }
    hits.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    hits.truncate(limit);
    Ok(hits.into_iter().map(|h| h.3).collect())
}

fn search_haystack(rec: &IssueRec) -> String {
    let h = &rec.heading;
    let mut hay = String::new();
    hay.push_str(&h.id);
    hay.push(' ');
    hay.push_str(&h.title);
    hay.push(' ');
    for (k, v) in &h.properties {
        hay.push_str(k);
        hay.push(':');
        hay.push_str(v);
        hay.push(' ');
    }
    for tag in rec.tag_settings.all_tags(&h.tags()) {
        hay.push_str(&tag);
        hay.push(' ');
    }
    hay.push_str(&h.body);
    hay
}

fn search_snippet(rec: &IssueRec, needle: &str) -> String {
    let h = &rec.heading;
    let mut candidates = vec![h.id.clone(), h.title.clone()];
    for (k, v) in &h.properties {
        candidates.push(format!("{k}:{v}"));
    }
    candidates.extend(rec.tag_settings.all_tags(&h.tags()));
    candidates.extend(h.body.lines().map(str::to_string));
    let found = candidates
        .into_iter()
        .find(|line| line.to_lowercase().contains(needle))
        .unwrap_or_else(|| h.title.clone());
    const CAP: usize = 160;
    if found.chars().count() > CAP {
        let mut cut: String = found.chars().take(CAP).collect();
        cut.push_str("...");
        cut
    } else {
        found
    }
}

/// Live claims, oldest first, optionally narrowed by holder or project.
///
/// # Errors
///
/// Does not fail for a parsed catalog.
pub fn claims_from(
    issues: &[IssueRec],
    holder: Option<&str>,
    project: Option<&str>,
) -> Result<Vec<ClaimRow>> {
    let today = Local::now().date_naive();
    let mut rows: Vec<(String, ClaimRow)> = Vec::new();
    for rec in issues {
        if !project_selected(&rec.project, project) {
            continue;
        }
        let Some(who) = rec.heading.claimed_by() else {
            continue;
        };
        if let Some(filter) = holder
            && who != filter
        {
            continue;
        }
        let age = rec
            .heading
            .claimed_at()
            .and_then(parse_org_date)
            .map(|d| (today - d).num_days())
            .unwrap_or(-1);
        rows.push((
            rec.heading.claimed_at().unwrap_or("").to_string(),
            ClaimRow {
                id: rec.heading.id.clone(),
                project: rec.project.clone(),
                state: rec.heading.state.clone(),
                priority: rec.heading.priority.to_string(),
                holder: Some(who.to_string()),
                claimed_at: rec.heading.claimed_at().map(str::to_string),
                age_days: age,
                title: rec.heading.title.clone(),
            },
        ));
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(rows.into_iter().map(|r| r.1).collect())
}

/// Dated open work in the next `days` days, plus anything already overdue.
///
/// Three Org classes, in this order: `deadline` (overdue first),
/// `scheduled` (eligible that day and after), `appointment` (a plain
/// active stamp in the title, that day only).
///
/// # Errors
///
/// Does not fail for a parsed catalog.
pub fn agenda_rows_from(
    issues: &[IssueRec],
    days: i64,
    project: Option<&str>,
) -> Result<Vec<AgendaRow>> {
    let today = Local::now().date_naive();
    let horizon = today + chrono::Duration::days(days);
    let mut rows: Vec<AgendaRow> = Vec::new();
    for rec in issues {
        if !project_selected(&rec.project, project) {
            continue;
        }
        let h = &rec.heading;
        if !READY_STATES.contains(&h.state.as_str()) && h.state != "BLOCKED" {
            continue;
        }
        let deadline = h.deadline().and_then(parse_org_date);
        let scheduled = h.scheduled().and_then(parse_org_date);
        for (kind, parsed) in [("deadline", deadline), ("scheduled", scheduled)] {
            let Some(parsed) = parsed else {
                continue;
            };
            if parsed > horizon {
                continue;
            }
            let delta = (parsed - today).num_days();
            rows.push(AgendaRow {
                date: parsed.to_string(),
                kind: kind.to_string(),
                overdue_days: if delta < 0 { -delta } else { 0 },
                id: h.id.clone(),
                project: rec.project.clone(),
                state: h.state.clone(),
                priority: h.priority.to_string(),
                title: h.title.clone(),
            });
        }
        for parsed in active_stamps_in(&h.title) {
            if deadline == Some(parsed) || scheduled == Some(parsed) {
                continue;
            }
            if parsed < today || parsed > horizon {
                continue;
            }
            rows.push(AgendaRow {
                date: parsed.to_string(),
                kind: "appointment".to_string(),
                overdue_days: 0,
                id: h.id.clone(),
                project: rec.project.clone(),
                state: h.state.clone(),
                priority: h.priority.to_string(),
                title: h.title.clone(),
            });
        }
    }
    rows.sort_by(|a, b| {
        agenda_kind_rank(&a.kind)
            .cmp(&agenda_kind_rank(&b.kind))
            .then(b.overdue_days.cmp(&a.overdue_days))
            .then(a.date.cmp(&b.date))
            .then(a.id.cmp(&b.id))
    });
    Ok(rows)
}

fn agenda_kind_rank(kind: &str) -> u8 {
    match kind {
        "deadline" => 0,
        "scheduled" => 1,
        _ => 2,
    }
}

/// Active Org stamps in `text` (`<YYYY-MM-DD...>`). Inactive `[...]` stay out.
fn active_stamps_in(text: &str) -> Vec<chrono::NaiveDate> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + 11 <= bytes.len() {
        if bytes[i] == b'<'
            && let Ok(slice) = std::str::from_utf8(&bytes[i + 1..i + 11])
            && let Ok(date) = chrono::NaiveDate::parse_from_str(slice, "%Y-%m-%d")
        {
            out.push(date);
            i += 11;
            continue;
        }
        i += 1;
    }
    out
}

/// Parent/child subtree rooted at `id`.
///
/// # Errors
///
/// Returns an error if `id` is not in the catalog.
pub fn tree_from(issues: &[IssueRec], id: &str) -> Result<TreeNode> {
    if !issues.iter().any(|r| r.heading.id == id) {
        return Err(Error::IssueNotFound { id: id.to_string() });
    }
    let mut by_id: HashMap<&str, &IssueHeading> = HashMap::new();
    let mut children: HashMap<&str, Vec<&str>> = HashMap::new();
    for rec in issues {
        by_id.insert(rec.heading.id.as_str(), &rec.heading);
        if let Some(parent) = rec.heading.parent() {
            children
                .entry(parent)
                .or_default()
                .push(rec.heading.id.as_str());
        }
    }
    for kids in children.values_mut() {
        kids.sort_unstable();
    }
    Ok(build_tree(id, &by_id, &children, &mut HashSet::new()))
}

fn build_tree<'a>(
    id: &'a str,
    by_id: &HashMap<&'a str, &'a IssueHeading>,
    children: &HashMap<&'a str, Vec<&'a str>>,
    seen: &mut HashSet<&'a str>,
) -> TreeNode {
    if !seen.insert(id) {
        return TreeNode {
            id: id.to_string(),
            state: String::new(),
            title: String::new(),
            children: Vec::new(),
            blocked_by: Vec::new(),
        };
    }
    let Some(h) = by_id.get(id) else {
        return TreeNode {
            id: id.to_string(),
            state: String::new(),
            title: String::new(),
            children: Vec::new(),
            blocked_by: Vec::new(),
        };
    };
    let kids = children
        .get(id)
        .into_iter()
        .flatten()
        .map(|kid| build_tree(kid, by_id, children, seen))
        .collect();
    TreeNode {
        id: h.id.clone(),
        state: h.state.clone(),
        title: h.title.clone(),
        children: kids,
        blocked_by: h.blocked_by(),
    }
}

/// Issues whose `:PARENT:` points at `parent_id`.
///
/// # Errors
///
/// Returns an error if `parent_id` is not in the catalog and no children exist.
pub fn children_from(issues: &[IssueRec], parent_id: &str) -> Result<Vec<WalkHit>> {
    let mut rows: Vec<&IssueRec> = issues
        .iter()
        .filter(|rec| rec.heading.parent() == Some(parent_id))
        .collect();
    if rows.is_empty() && !known_issue_id(issues, parent_id) {
        return Err(Error::IssueNotFound {
            id: parent_id.to_string(),
        });
    }
    rows.sort_by(|a, b| {
        a.heading
            .priority
            .cmp(&b.heading.priority)
            .then_with(|| a.heading.state.cmp(&b.heading.state))
            .then_with(|| a.heading.id.cmp(&b.heading.id))
    });
    Ok(rows.into_iter().map(|rec| walk_hit(rec, "child")).collect())
}

enum WalkKind {
    Ancestors,
    Impact,
}

fn recs_by_id(issues: &[IssueRec]) -> HashMap<&str, &IssueRec> {
    let mut by_id = HashMap::with_capacity(issues.len());
    for rec in issues {
        // First heading wins, matching a linear scan.
        by_id.entry(rec.heading.id.as_str()).or_insert(rec);
    }
    by_id
}

fn walk_from(issues: &[IssueRec], id: &str, depth: usize, kind: WalkKind) -> Result<Vec<WalkHit>> {
    let by_id = recs_by_id(issues);
    let graph = DependencyGraph::from_headings(issues.iter().map(|r| &r.heading))?;
    let walked = match kind {
        WalkKind::Ancestors => graph.ancestors(id, depth)?,
        WalkKind::Impact => graph.descendants(id, depth)?,
    };
    let relation = match kind {
        WalkKind::Ancestors => "ancestor",
        WalkKind::Impact => "descendant",
    };
    Ok(walked
        .into_iter()
        .filter_map(|(_distance, other)| by_id.get(other.as_str()).map(|r| walk_hit(r, relation)))
        .collect())
}

/// The working set for `id`: its plan, its declared inputs and their products,
/// and what it has produced so far.
///
/// Retrieval is the wrong shape for this question. An agent about to work a node
/// does not need what a scorer thinks resembles it; it needs what the plan says
/// the node stands on, which the corpus already states as `:PARENT:`,
/// `:BLOCKED_BY:`, and `:DISCOVERED_FROM:`. Walking those edges answers exactly,
/// with no index to build, no embedding to drift, and no threshold to tune.
///
/// `depth` bounds the blocker walk and defaults to one hop at every caller,
/// because a deed carries its own `sources` and `deedar trail` walks them. Going
/// deeper here would re-derive, less well, a graph the deed store already holds.
///
/// # Errors
///
/// Returns an error if `id` is not in the catalog, or the blocker graph cannot
/// be built.
pub fn recall_from(issues: &[IssueRec], id: &str, depth: usize, excerpts: bool) -> Result<Recall> {
    recall_from_with(issues, id, depth, excerpts, ExcerptLimits::default())
}

fn recall_from_with(
    issues: &[IssueRec],
    id: &str,
    depth: usize,
    excerpts: bool,
    limits: ExcerptLimits,
) -> Result<Recall> {
    let by_id = recs_by_id(issues);
    let rec = by_id
        .get(id)
        .copied()
        .ok_or_else(|| Error::IssueNotFound { id: id.to_string() })?;

    let mut plan: Vec<WalkHit> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::from([id]);
    let mut at = rec.heading.parent();
    // A hand-edited `:PARENT:` can point back down at a descendant, and `check`
    // reports that rather than preventing it. Following it here would hang the
    // command that was supposed to explain the issue.
    while let Some(parent) = at {
        if !seen.insert(parent) {
            break;
        }
        match by_id.get(parent).copied() {
            Some(prec) => {
                plan.push(walk_hit(prec, "plan"));
                at = prec.heading.parent();
            }
            None => {
                // A `:PARENT:` may name any Org heading with an `:ID:` under
                // the prefix, so a design document can head a work hierarchy.
                // This catalog holds issues and not that document, and the
                // document is exactly what a reader should open, so it is
                // named rather than dropped.
                plan.push(WalkHit {
                    id: parent.to_string(),
                    project: String::new(),
                    state: String::new(),
                    title: "(a heading outside the tracker)".to_string(),
                    relation: "plan".to_string(),
                });
                break;
            }
        }
    }
    plan.reverse();

    let graph = DependencyGraph::from_headings(issues.iter().map(|r| &r.heading))?;
    let mut walked = graph.ancestors(id, depth)?;
    // Furthest first: that is the order the work happened, so the products read
    // in the order they were made.
    walked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut inputs: Vec<RecallInput> = Vec::new();
    for (distance, other) in walked {
        let Some(orec) = by_id.get(other.as_str()).copied() else {
            continue;
        };
        let relation = if distance == 1 {
            "blocked-by".to_string()
        } else {
            format!("blocked-by:{distance}")
        };
        inputs.push(recall_input(orec, &relation, excerpts, limits));
    }
    // Where the work came from is an input a blocker edge does not carry: a
    // bounce names its origin and nothing else points back at it.
    if let Some(origin) =
        crate::props::id_of(&rec.heading.properties, crate::props::DISCOVERED_FROM)
        && !inputs.iter().any(|i| i.id == origin)
        && let Some(orec) = by_id.get(origin).copied()
    {
        inputs.push(recall_input(orec, "discovered-from", excerpts, limits));
    }

    Ok(Recall {
        id: rec.heading.id.clone(),
        project: rec.project.clone(),
        state: rec.heading.state.clone(),
        title: rec.heading.title.clone(),
        deadline: rec.heading.deadline().map(str::to_string),
        scheduled: rec.heading.scheduled().map(str::to_string),
        plan,
        inputs,
        produced: rec.heading.deeds(),
        body: rec.heading.body.trim_end().to_string(),
    })
}

fn recall_input(
    rec: &IssueRec,
    relation: &str,
    excerpts: bool,
    limits: ExcerptLimits,
) -> RecallInput {
    RecallInput {
        id: rec.heading.id.clone(),
        project: rec.project.clone(),
        state: rec.heading.state.clone(),
        title: rec.heading.title.clone(),
        relation: relation.to_string(),
        deeds: rec.heading.deeds(),
        // Through the excerpt path rather than the raw body, so the cap that
        // `body-excerpt` applies is applied here too. Credential-shaped text
        // stays, with its warning line above it, because a working set is
        // handed on as text. A failure to read the file is not worth failing
        // the whole working set over: the rest of the answer is still correct.
        excerpt: excerpts
            .then(|| {
                excerpt_from(rec, limits).ok().map(|e| match e.warning {
                    Some(label) => format!("{label}\n{}", e.text),
                    None => e.text,
                })
            })
            .flatten(),
        // Newest first, so the first note in the drawer is the last thing that
        // was said about the issue. The tracker's own claim-release line is not
        // one of those, and it is the newest note on almost every closed issue.
        last_note: rec
            .heading
            .logbook
            .iter()
            .filter(|entry| !entry.is_bookkeeping())
            .find_map(|entry| entry.note.clone()),
    }
}

/// Issues that refer to `target_id` through an edge, a parent, a
/// discovered-from or pivoted-to property, or a body mention.
///
/// A deed accession is answered too, and there the relation is `cites`: the
/// issues carrying it in `:DEEDS:`, plus any that name it only in prose. The
/// corpus decides which of the two namespaces the target is in, so an issue id
/// that happens to look like an accession keeps its own meaning.
///
/// # Errors
///
/// Returns an error if `target_id` is neither a known issue id nor an
/// accession, and no backlinks exist.
pub fn backlinks_from(issues: &[IssueRec], target_id: &str) -> Result<Vec<WalkHit>> {
    let mut out = Vec::new();
    if !known_issue_id(issues, target_id) && crate::ops::is_deed_accession(target_id) {
        for rec in issues {
            if rec.heading.deeds().iter().any(|cited| cited == target_id) {
                out.push(walk_hit(rec, "cites"));
            } else if rec.heading.body.contains(target_id) {
                out.push(walk_hit(rec, "body mention"));
            }
        }
        // A deed nobody cited is an empty answer rather than an error. The
        // product may be real and simply unused, which is a fact about the
        // tracker and not a bad argument.
        return Ok(out);
    }
    for rec in issues {
        if rec.heading.id == target_id {
            continue;
        }
        let mut hit = false;
        let mut blocked = false;
        crate::org::visit_blocker_ids(&rec.heading.properties, |b| {
            if b == target_id {
                blocked = true;
                return false;
            }
            true
        });
        if blocked {
            out.push(walk_hit(rec, "blocked-by"));
            hit = true;
        }
        if rec.heading.parent() == Some(target_id) {
            out.push(walk_hit(rec, "parent"));
            hit = true;
        }
        if crate::props::id_of(&rec.heading.properties, crate::props::DISCOVERED_FROM)
            == Some(target_id)
        {
            out.push(walk_hit(rec, "discovered-from"));
            hit = true;
        }
        if crate::props::id_of(&rec.heading.properties, crate::props::PIVOTED_TO) == Some(target_id)
        {
            out.push(walk_hit(rec, "pivoted-to"));
            hit = true;
        }
        if !hit && rec.heading.body.contains(target_id) {
            out.push(walk_hit(rec, "body mention"));
        }
    }
    if out.is_empty() && !known_issue_id(issues, target_id) {
        return Err(Error::IssueNotFound {
            id: target_id.to_string(),
        });
    }
    Ok(out)
}

/// Children and blockers below `id` as indented text or Graphviz DOT.
///
/// # Errors
///
/// Returns an error if `id` is not in the catalog, or `format` is not
/// `ascii`, `text`, or `dot`.
pub fn tree_text_from(issues: &[IssueRec], id: &str, format: &str) -> Result<String> {
    if !issues.iter().any(|r| r.heading.id == id) {
        return Err(Error::IssueNotFound { id: id.to_string() });
    }
    let mut by_id: HashMap<&str, &IssueHeading> = HashMap::new();
    let mut children: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut blockers: HashMap<&str, Vec<String>> = HashMap::new();
    for rec in issues {
        by_id.insert(rec.heading.id.as_str(), &rec.heading);
        if let Some(parent) = rec.heading.parent() {
            children
                .entry(parent)
                .or_default()
                .push(rec.heading.id.as_str());
        }
        let blocked = rec.heading.blocked_by();
        if !blocked.is_empty() {
            blockers.insert(rec.heading.id.as_str(), blocked);
        }
    }
    for kids in children.values_mut() {
        kids.sort_unstable();
    }
    let mut out = String::new();
    match format {
        "ascii" | "text" => tree_ascii_from(
            id,
            0,
            &by_id,
            &children,
            &blockers,
            &mut HashSet::new(),
            &mut out,
        ),
        "dot" => tree_dot_from(id, &by_id, &children, &blockers, &mut out),
        other => {
            return Err(Error::Other(anyhow::anyhow!(
                "unknown format {other:?}; allowed: ascii, dot"
            )));
        }
    }
    Ok(out)
}

fn tree_ascii_from<'a>(
    id: &'a str,
    depth: usize,
    by_id: &HashMap<&str, &IssueHeading>,
    children: &HashMap<&str, Vec<&'a str>>,
    blockers: &'a HashMap<&str, Vec<String>>,
    seen: &mut HashSet<&'a str>,
    out: &mut String,
) {
    use std::fmt::Write as _;
    if !seen.insert(id) {
        let _ = writeln!(out, "{}{id} (cycle, stopping)", "  ".repeat(depth));
        return;
    }
    let Some(h) = by_id.get(id) else {
        let _ = writeln!(out, "{}{id} (missing)", "  ".repeat(depth));
        return;
    };
    let _ = writeln!(
        out,
        "{}{id} {:<9} [#{}]  {}",
        "  ".repeat(depth),
        h.state,
        h.priority,
        h.title
    );
    if let Some(blocked) = blockers.get(id) {
        for blocker in blocked {
            let _ = writeln!(out, "{}* blocked-by {blocker}", "  ".repeat(depth + 1));
        }
    }
    if let Some(kids) = children.get(id) {
        for kid in kids {
            tree_ascii_from(kid, depth + 1, by_id, children, blockers, seen, out);
        }
    }
}

fn tree_dot_from<'a>(
    root_id: &'a str,
    by_id: &HashMap<&str, &IssueHeading>,
    children: &HashMap<&str, Vec<&'a str>>,
    blockers: &'a HashMap<&str, Vec<String>>,
    out: &mut String,
) {
    use std::fmt::Write as _;
    let _ = writeln!(out, "digraph vissue_tree {{");
    let _ = writeln!(out, "  rankdir=LR;");
    let _ = writeln!(
        out,
        "  node [shape=box, fontname=\"Jost\", style=filled, fillcolor=\"#E0F2F1\"];"
    );
    let mut visited: HashSet<&str> = HashSet::new();
    let mut stack = vec![root_id];
    while let Some(id) = stack.pop() {
        if !visited.insert(id) {
            continue;
        }
        if let Some(h) = by_id.get(id) {
            let _ = writeln!(
                out,
                "  \"{}\" [label=\"{}\\n{} [#{}]\"];",
                dot_quoted(&h.id),
                dot_quoted(&h.title),
                dot_quoted(&h.state),
                dot_quoted(&h.priority.to_string())
            );
            if let Some(kids) = children.get(id) {
                for kid in kids {
                    let _ = writeln!(
                        out,
                        "  \"{}\" -> \"{}\" [color=\"#00897B\"];",
                        dot_quoted(&h.id),
                        dot_quoted(kid)
                    );
                    stack.push(kid);
                }
            }
            if let Some(blocked) = blockers.get(id) {
                for b in blocked {
                    let _ = writeln!(
                        out,
                        "  \"{}\" -> \"{}\" [style=dashed, color=\"#FF7043\", label=\"blocks\"];",
                        dot_quoted(b),
                        dot_quoted(&h.id)
                    );
                    stack.push(b.as_str());
                }
            }
        }
    }
    let _ = writeln!(out, "}}");
}

fn dot_quoted(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "")
}

fn known_issue_id(issues: &[IssueRec], id: &str) -> bool {
    issues.iter().any(|r| r.heading.id == id)
}

fn walk_hit(rec: &IssueRec, relation: &str) -> WalkHit {
    WalkHit {
        id: rec.heading.id.clone(),
        project: rec.project.clone(),
        state: rec.heading.state.clone(),
        title: rec.heading.title.clone(),
        relation: relation.to_string(),
    }
}

#[cfg(test)]
mod shared_corpus_tests {
    use super::*;

    #[test]
    fn a_shared_scope_parses_a_tracker_once_and_outside_it_every_read_is_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), "Software");
        let path = dir.path().join("Software/acme/issues.org");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            "#+TODO: TODO | DONE\n\n* TODO Work\n:PROPERTIES:\n:ID: acme-1a2b\n:END:\n",
        )
        .unwrap();
        let outside_a = shared_recs(&layout).unwrap();
        let outside_b = shared_recs(&layout).unwrap();
        assert!(
            !std::sync::Arc::ptr_eq(&outside_a, &outside_b),
            "fresh outside a scope"
        );
        with_shared_corpus(false, || {
            let a = shared_recs(&layout).unwrap();
            let b = shared_recs(&layout).unwrap();
            assert!(std::sync::Arc::ptr_eq(&a, &b), "one parse inside a scope");
            assert_eq!(a.len(), 1);
            let all_a = shared_all(&layout).unwrap();
            let all_b = shared_all(&layout).unwrap();
            assert!(std::sync::Arc::ptr_eq(&all_a, &all_b));
        });
        let after = shared_recs(&layout).unwrap();
        assert!(!std::sync::Arc::ptr_eq(&outside_a, &after));
    }

    #[test]
    fn snapshot_keeps_records_and_claims_from_the_same_load() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), "Software");
        let path = dir.path().join("Software/acme/issues.org");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            "#+TODO: TODO STARTED | DONE\n\n* STARTED Work\n:PROPERTIES:\n:ID: acme-1a2b\n:CLAIMED_BY: alice\n:END:\n",
        )
        .unwrap();

        let snapshot = CatalogSnapshot::load(&layout).unwrap();
        assert_eq!(snapshot.records().len(), 1);
        assert_eq!(snapshot.claimed_by("acme-1a2b"), Some("alice"));
        assert_eq!(snapshot.claimed_by("missing"), None);
        assert_eq!(
            snapshot.claims().collect::<Vec<_>>(),
            vec![("acme-1a2b", "alice")]
        );
        assert_eq!(
            snapshot.service().detail("acme-1a2b").unwrap().id,
            "acme-1a2b"
        );
        assert_eq!(snapshot.into_records().len(), 1);
    }

    #[test]
    fn load_recs_for_project_scopes_top_level_and_nested_projects() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), "Software");
        let acme = dir.path().join("Software/acme/issues.org");
        let beta = dir.path().join("Software/beta/issues.org");
        let nested = dir.path().join("Software/group/sub/issues.org");
        let bogus_ledger = dir.path().join("Software/acme/issues/issues.org");
        for p in [&acme, &beta, &nested, &bogus_ledger] {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        }
        std::fs::write(
            &acme,
            "#+VISSUE: 1\n#+TODO: TODO | DONE\n\n* TODO Alpha\n:PROPERTIES:\n:ID: acme-1111\n:END:\n",
        )
        .unwrap();
        std::fs::write(
            &beta,
            "#+VISSUE: 1\n#+TODO: TODO | DONE\n\n* TODO Beta\n:PROPERTIES:\n:ID: beta-2222\n:END:\n",
        )
        .unwrap();
        std::fs::write(
            &nested,
            "#+VISSUE: 1\n#+TODO: TODO | DONE\n\n* TODO Nested\n:PROPERTIES:\n:ID: group/sub-3333\n:END:\n",
        )
        .unwrap();
        // A stray issues.org inside acme/issues/ must not be discovered as a nested project.
        std::fs::write(
            &bogus_ledger,
            "#+VISSUE: 1\n#+TODO: TODO | DONE\n\n* TODO Bogus\n:PROPERTIES:\n:ID: bogus-4444\n:END:\n",
        )
        .unwrap();

        let acme_recs = load_recs_for_project(&layout, "ACME").unwrap();
        assert_eq!(acme_recs.len(), 1);
        assert_eq!(acme_recs[0].heading.id, "acme-1111");

        let nested_recs = load_recs_for_project(&layout, "Group/SUB").unwrap();
        assert_eq!(nested_recs.len(), 1);
        assert_eq!(nested_recs[0].heading.id, "group/sub-3333");

        assert!(
            load_recs_for_project(&layout, "missing")
                .unwrap()
                .is_empty()
        );
        assert!(
            load_recs_for_project(&layout, "acme/issues")
                .unwrap()
                .is_empty()
        );

        let all_projects = crate::store::list_projects(&layout).unwrap();
        assert_eq!(all_projects, vec!["acme", "beta", "group/sub"]);
    }

    #[test]
    fn list_projects_matching_preserves_case_sensitive_issues_skip_and_symlink_shadowing() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), "Software");
        let acme = dir.path().join("Software/acme/issues.org");
        let upper_issues = dir.path().join("Software/acme/Issues/issues.org");
        let nested_brio = dir.path().join("Software/Infra/brio/issues.org");
        for p in [&acme, &upper_issues, &nested_brio] {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        }
        std::fs::write(
            &acme,
            "#+VISSUE: 1\n#+TODO: TODO | DONE\n\n* TODO Root\n:PROPERTIES:\n:ID: acme-1111\n:END:\n",
        )
        .unwrap();
        std::fs::write(
            &upper_issues,
            "#+VISSUE: 1\n#+TODO: TODO | DONE\n\n* TODO Upper\n:PROPERTIES:\n:ID: acme/Issues-2222\n:END:\n",
        )
        .unwrap();
        std::fs::write(
            &nested_brio,
            "#+VISSUE: 1\n#+TODO: TODO | DONE\n\n* TODO Brio\n:PROPERTIES:\n:ID: brio-3333\n:END:\n",
        )
        .unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            dir.path().join("Software/Infra/brio"),
            dir.path().join("Software/brio"),
        )
        .unwrap();

        let all = crate::store::list_projects(&layout).unwrap();
        assert!(all.contains(&"acme/Issues".to_string()), "{all:?}");
        assert_eq!(
            crate::store::list_projects_matching(&layout, "acme/Issues").unwrap(),
            vec!["acme/Issues"]
        );
        #[cfg(unix)]
        {
            assert!(!all.contains(&"Infra/brio".to_string()), "{all:?}");
            assert!(
                crate::store::list_projects_matching(&layout, "Infra/brio")
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(
                crate::store::list_projects_matching(&layout, "brio").unwrap(),
                vec!["brio"]
            );
        }
    }
}
