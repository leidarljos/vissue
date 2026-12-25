//! Dependency-graph bottleneck analysis and Kanban flow metrics.
//!
//! Two complementary views over an orgmode issue corpus:
//!
//! - **Bottleneck analysis** ([`analyze_bottlenecks`]): weighted Critical Path
//!   Method (CPM) scheduling over open blocker edges, exact directed shortest-path
//!   betweenness centrality (Brandes 2001, `doi:10.1080/0022250X.2001.9990249`),
//!   and undirected Tarjan articulation points (single points of failure) over
//!   the open dependency backbone.
//! - **Flow metrics** ([`analyze_flow`]): Cycle Time and Lead Time quantiles
//!   (p50, p85, p95), Work-In-Progress (WIP) aging, rolling throughput, and
//!   Little's Law (`L = lambda * W`, Little 1961) expected cycle time derived
//!   directly from `:CREATED:` and `:LOGBOOK:` state transitions.

use chrono::{Duration, Local, NaiveDate, NaiveDateTime, NaiveTime};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;

use crate::model::IssueHeading;
use crate::views::IssueRec;

/// Terminal issue states excluded from open dependency graphs and WIP counts.
fn is_closed_state(state: &str) -> bool {
    matches!(state, "DONE" | "CANCELLED")
}

/// Per-issue structural bottleneck metrics inside the open dependency graph.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct BottleneckNode {
    /// Issue identifier (`<project>-<suffix>`).
    pub id: String,
    /// Project directory name.
    pub project: String,
    /// Issue heading title.
    pub title: String,
    /// Current TODO keyword.
    pub state: String,
    /// Priority cookie character.
    pub priority: char,
    /// Effective work duration in hours (from `:Effort:` when present, else `1.0`).
    pub duration_hours: f64,
    /// CPM earliest start time along open blocker chains.
    pub earliest_start: f64,
    /// CPM earliest finish time (`earliest_start + duration_hours`).
    pub earliest_finish: f64,
    /// CPM total float (`latest_start - earliest_start`). Zero on the critical path.
    pub slack: f64,
    /// Whether this issue lies on a zero-slack critical path.
    pub critical: bool,
    /// Exact Brandes directed shortest-path betweenness centrality, normalized
    /// by `(n - 1)(n - 2)` when `n >= 3`.
    pub betweenness: f64,
    /// Weighted downstream reach unblocked when this issue completes.
    pub unblock_score: f64,
    /// Whether removing this issue disconnects an undirected component of the
    /// open dependency graph (Tarjan cut vertex).
    pub articulation_point: bool,
    /// Number of open prerequisite blockers pointing into this issue.
    pub in_degree: usize,
    /// Number of open downstream issues waiting directly on this issue.
    pub out_degree: usize,
}

/// Graph-wide structural bottleneck report over open issues.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct BottleneckReport {
    /// Optional project filter applied when building the report.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Number of open issues analyzed.
    pub open_issues: usize,
    /// Number of directed blocker edges between open issues.
    pub open_edges: usize,
    /// Total duration of the longest chain in the open blocker DAG.
    pub makespan_hours: f64,
    /// One canonical zero-slack critical path from source to sink.
    pub critical_path: Vec<String>,
    /// Open issues that act as Tarjan articulation points (cut vertices).
    pub articulation_points: Vec<String>,
    /// Whether the open blocker graph contained a cycle (CPM falls back to
    /// acyclic nodes only when true).
    pub has_cycle: bool,
    /// Per-issue metrics ordered by criticality, betweenness, unblock score, and id.
    pub nodes: Vec<BottleneckNode>,
}

/// Parse an Org `:Effort:` string (e.g. `2:30`, `4h`, `1.5d`, `30m`, `3`) into hours.
#[must_use]
pub fn parse_effort_hours(raw: &str) -> Option<f64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Some((h, m)) = s.split_once(':') {
        let hours: f64 = h.trim().parse().ok()?;
        let mins: f64 = m.trim().parse().ok()?;
        let total = hours + mins / 60.0;
        return (total.is_finite() && total > 0.0).then_some(total);
    }
    let lower = s.to_ascii_lowercase();
    // `min` / `mins` before a bare `m`: `30min`.strip_suffix('m') is `30ni`.
    let (num_str, scale) = if let Some(n) = lower.strip_suffix('d') {
        (n, 8.0)
    } else if let Some(n) = lower.strip_suffix('h') {
        (n, 1.0)
    } else if let Some(n) = lower.strip_suffix("mins") {
        (n, 1.0 / 60.0)
    } else if let Some(n) = lower.strip_suffix("min") {
        (n, 1.0 / 60.0)
    } else if let Some(n) = lower.strip_suffix('m') {
        (n, 1.0 / 60.0)
    } else if let Some(n) = lower.strip_suffix('w') {
        (n, 40.0)
    } else {
        (lower.as_str(), 1.0)
    };
    let val: f64 = num_str.trim().parse().ok()?;
    let hours = val * scale;
    (hours.is_finite() && hours > 0.0).then_some(hours)
}

struct OpenGraph<'a> {
    recs: Vec<&'a IssueRec>,
    adj: Vec<Vec<(usize, f64)>>,
    rev: Vec<Vec<(usize, f64)>>,
    undir: Vec<Vec<usize>>,
    edge_count: usize,
}

impl<'a> OpenGraph<'a> {
    fn build(recs: &'a [IssueRec], project_filter: Option<&str>) -> Self {
        let mut open: Vec<&'a IssueRec> = recs
            .iter()
            .filter(|rec| !is_closed_state(&rec.heading.state))
            .filter(|rec| project_filter.is_none_or(|p| rec.project.eq_ignore_ascii_case(p)))
            .collect();
        open.sort_by(|a, b| a.heading.id.cmp(&b.heading.id));

        let n = open.len();
        let idx_by_id: HashMap<&str, usize> = open
            .iter()
            .enumerate()
            .map(|(i, rec)| (rec.heading.id.as_str(), i))
            .collect();

        let mut adj: Vec<Vec<(usize, f64)>> = vec![Vec::new(); n];
        let mut rev: Vec<Vec<(usize, f64)>> = vec![Vec::new(); n];
        let mut undir: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut seen_dir: HashSet<(usize, usize)> = HashSet::new();
        let mut seen_undir: HashSet<(usize, usize)> = HashSet::new();
        let mut edge_count = 0usize;

        for (to, rec) in open.iter().enumerate() {
            for (blocker_id, weight) in rec.heading.blocked_by_edges() {
                let Some(&from) = idx_by_id.get(blocker_id.as_str()) else {
                    continue;
                };
                if from == to || !seen_dir.insert((from, to)) {
                    continue;
                }
                let w = if weight.is_finite() && weight > 0.0 {
                    weight
                } else {
                    1.0
                };
                adj[from].push((to, w));
                rev[to].push((from, w));
                edge_count += 1;

                let pair = if from < to { (from, to) } else { (to, from) };
                if seen_undir.insert(pair) {
                    undir[from].push(to);
                    undir[to].push(from);
                }
            }
        }

        Self {
            recs: open,
            adj,
            rev,
            undir,
            edge_count,
        }
    }
}

struct CpmResult {
    es: Vec<f64>,
    ef: Vec<f64>,
    slack: Vec<f64>,
    makespan: f64,
    critical_path: Vec<String>,
    has_cycle: bool,
}

fn compute_cpm(g: &OpenGraph<'_>, durations: &[f64]) -> CpmResult {
    let n = g.recs.len();
    let mut indeg: Vec<usize> = g.rev.iter().map(Vec::len).collect();
    let mut queue: VecDeque<usize> = (0..n).filter(|&i| indeg[i] == 0).collect();
    let mut order = Vec::with_capacity(n);

    while let Some(u) = queue.pop_front() {
        order.push(u);
        for &(v, _) in &g.adj[u] {
            indeg[v] -= 1;
            if indeg[v] == 0 {
                queue.push_back(v);
            }
        }
    }

    let has_cycle = order.len() < n;
    let mut es = vec![0.0_f64; n];
    let mut ef = vec![0.0_f64; n];
    let mut best_pred: Vec<Option<usize>> = vec![None; n];

    for &u in &order {
        let mut start = 0.0_f64;
        let mut pred = None;
        for &(p, _) in &g.rev[u] {
            if ef[p] > start + 1e-12 || (pred.is_none() && ef[p] >= start) {
                start = ef[p];
                pred = Some(p);
            }
        }
        es[u] = start;
        ef[u] = start + durations[u];
        best_pred[u] = pred;
    }

    let makespan = order.iter().map(|&u| ef[u]).fold(0.0_f64, f64::max);
    let mut lf = vec![makespan; n];
    let mut ls = vec![0.0_f64; n];
    for &u in order.iter().rev() {
        let finish = g.adj[u]
            .iter()
            .map(|&(v, _)| ls[v])
            .fold(makespan, f64::min);
        lf[u] = finish;
        ls[u] = finish - durations[u];
    }

    let mut slack = vec![f64::INFINITY; n];
    for &u in &order {
        slack[u] = (ls[u] - es[u]).max(0.0);
    }

    let mut critical_path = Vec::new();
    if let Some(&end) = order
        .iter()
        .filter(|&&u| (ef[u] - makespan).abs() <= 1e-9)
        .min_by(|&&a, &&b| g.recs[a].heading.id.cmp(&g.recs[b].heading.id))
    {
        let mut cur = Some(end);
        let mut guard = 0usize;
        while let Some(u) = cur {
            if guard > n {
                break;
            }
            guard += 1;
            critical_path.push(g.recs[u].heading.id.clone());
            cur = best_pred[u];
        }
        critical_path.reverse();
    }

    CpmResult {
        es,
        ef,
        slack,
        makespan,
        critical_path,
        has_cycle,
    }
}

/// Exact unweighted directed shortest-path betweenness centrality (Brandes 2001).
fn compute_brandes_betweenness(adj: &[Vec<(usize, f64)>]) -> Vec<f64> {
    let n = adj.len();
    let mut cb = vec![0.0_f64; n];
    if n < 3 {
        return cb;
    }

    for s in 0..n {
        let mut stack: Vec<usize> = Vec::with_capacity(n);
        let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut sigma = vec![0.0_f64; n];
        let mut dist = vec![-1_i32; n];
        sigma[s] = 1.0;
        dist[s] = 0;

        let mut queue = VecDeque::new();
        queue.push_back(s);
        while let Some(v) = queue.pop_front() {
            stack.push(v);
            let next_d = dist[v] + 1;
            for &(w, _) in &adj[v] {
                if dist[w] < 0 {
                    dist[w] = next_d;
                    queue.push_back(w);
                }
                if dist[w] == next_d {
                    sigma[w] += sigma[v];
                    preds[w].push(v);
                }
            }
        }

        let mut delta = vec![0.0_f64; n];
        while let Some(w) = stack.pop() {
            for &v in &preds[w] {
                if sigma[w] > 0.0 {
                    delta[v] += (sigma[v] / sigma[w]) * (1.0 + delta[w]);
                }
            }
            if w != s {
                cb[w] += delta[w];
            }
        }
    }

    let norm = ((n - 1) * (n - 2)) as f64;
    for score in &mut cb {
        *score /= norm;
    }
    cb
}

/// Weighted downstream reach per node: `sum_{v: u -> v} w(u, v) * reach(v)`.
fn compute_unblock_scores(adj: &[Vec<(usize, f64)>]) -> Vec<f64> {
    let n = adj.len();
    let mut reach = vec![1usize; n];
    for i in 0..n {
        let mut seen = vec![false; n];
        seen[i] = true;
        let mut queue = VecDeque::from([i]);
        let mut count = 1usize;
        while let Some(u) = queue.pop_front() {
            for &(v, _) in &adj[u] {
                if !seen[v] {
                    seen[v] = true;
                    count += 1;
                    queue.push_back(v);
                }
            }
        }
        reach[i] = count;
    }

    (0..n)
        .map(|u| {
            adj[u]
                .iter()
                .map(|&(v, w)| w * reach[v] as f64)
                .sum::<f64>()
        })
        .collect()
}

/// Iterative Tarjan DFS for articulation points on an undirected graph.
fn compute_articulation_points(undir: &[Vec<usize>]) -> Vec<bool> {
    let n = undir.len();
    let mut disc = vec![usize::MAX; n];
    let mut low = vec![usize::MAX; n];
    let mut parent = vec![usize::MAX; n];
    let mut is_ap = vec![false; n];
    let mut timer = 0usize;

    for root in 0..n {
        if disc[root] != usize::MAX || undir[root].is_empty() {
            continue;
        }
        disc[root] = timer;
        low[root] = timer;
        timer += 1;
        let mut root_children = 0usize;
        let mut stack: Vec<(usize, usize)> = vec![(root, 0)];

        while let Some((u, idx)) = stack.last_mut() {
            let u_val = *u;
            if *idx < undir[u_val].len() {
                let v = undir[u_val][*idx];
                *idx += 1;
                if disc[v] == usize::MAX {
                    parent[v] = u_val;
                    if u_val == root {
                        root_children += 1;
                    }
                    disc[v] = timer;
                    low[v] = timer;
                    timer += 1;
                    stack.push((v, 0));
                } else if v != parent[u_val] {
                    low[u_val] = low[u_val].min(disc[v]);
                }
            } else {
                stack.pop();
                let p = parent[u_val];
                if p != usize::MAX {
                    low[p] = low[p].min(low[u_val]);
                    if p != root && low[u_val] >= disc[p] {
                        is_ap[p] = true;
                    }
                }
            }
        }
        if root_children > 1 {
            is_ap[root] = true;
        }
    }
    is_ap
}

/// Analyze structural bottlenecks over the open blocker DAG of `recs`.
#[must_use]
pub fn analyze_bottlenecks(recs: &[IssueRec], project_filter: Option<&str>) -> BottleneckReport {
    let graph = OpenGraph::build(recs, project_filter);
    let durations: Vec<f64> = graph
        .recs
        .iter()
        .map(|rec| {
            rec.heading
                .effort()
                .and_then(parse_effort_hours)
                .unwrap_or(1.0)
        })
        .collect();

    let cpm = compute_cpm(&graph, &durations);
    let betweenness = compute_brandes_betweenness(&graph.adj);
    let unblock = compute_unblock_scores(&graph.adj);
    let ap_flags = compute_articulation_points(&graph.undir);

    let mut articulation_points = Vec::new();
    let mut nodes = Vec::with_capacity(graph.recs.len());
    for (i, rec) in graph.recs.iter().enumerate() {
        let is_ap = ap_flags[i];
        if is_ap {
            articulation_points.push(rec.heading.id.clone());
        }
        let slack = if cpm.slack[i].is_finite() {
            cpm.slack[i]
        } else {
            0.0
        };
        let critical = cpm.slack[i].is_finite() && slack <= 1e-9 && cpm.makespan > 0.0;
        nodes.push(BottleneckNode {
            id: rec.heading.id.clone(),
            project: rec.project.clone(),
            title: rec.heading.title.clone(),
            state: rec.heading.state.clone(),
            priority: rec.heading.priority,
            duration_hours: durations[i],
            earliest_start: cpm.es[i],
            earliest_finish: cpm.ef[i],
            slack,
            critical,
            betweenness: betweenness[i],
            unblock_score: unblock[i],
            articulation_point: is_ap,
            in_degree: graph.rev[i].len(),
            out_degree: graph.adj[i].len(),
        });
    }

    nodes.sort_by(|a, b| {
        b.articulation_point
            .cmp(&a.articulation_point)
            .then_with(|| b.betweenness.total_cmp(&a.betweenness))
            .then_with(|| b.unblock_score.total_cmp(&a.unblock_score))
            .then_with(|| b.critical.cmp(&a.critical))
            .then_with(|| a.id.cmp(&b.id))
    });

    BottleneckReport {
        project: project_filter.map(str::to_string),
        open_issues: graph.recs.len(),
        open_edges: graph.edge_count,
        makespan_hours: cpm.makespan,
        critical_path: cpm.critical_path,
        articulation_points,
        has_cycle: cpm.has_cycle,
        nodes,
    }
}

/// Render a [`BottleneckReport`] as compact, aligned plain text.
#[must_use]
pub fn render_bottlenecks(report: &BottleneckReport) -> String {
    let mut out = String::new();
    let scope = report.project.as_deref().unwrap_or("all projects");
    let _ = writeln!(
        out,
        "Bottlenecks ({scope}): {} open issues, {} open blocker edges, makespan {:.1}h",
        report.open_issues, report.open_edges, report.makespan_hours
    );
    if report.has_cycle {
        let _ = writeln!(
            out,
            "  warning: open blocker graph contains a cycle; CPM covers acyclic subset only"
        );
    }
    if !report.critical_path.is_empty() {
        let _ = writeln!(
            out,
            "  critical path: {}",
            report.critical_path.join(" -> ")
        );
    }
    if !report.articulation_points.is_empty() {
        let _ = writeln!(
            out,
            "  cut vertices (SPOFs): {}",
            report.articulation_points.join(", ")
        );
    }
    let ranked: Vec<&BottleneckNode> = report
        .nodes
        .iter()
        .filter(|n| n.out_degree > 0 || n.in_degree > 0 || n.critical)
        .take(15)
        .collect();
    if ranked.is_empty() {
        let _ = writeln!(out, "  (no open dependency bottlenecks)");
        return out;
    }
    let _ = writeln!(out, "  top bottlenecks:");
    for node in ranked {
        let mut flags = Vec::new();
        if node.critical {
            flags.push("CRIT");
        }
        if node.articulation_point {
            flags.push("SPOF");
        }
        let tag = if flags.is_empty() {
            String::new()
        } else {
            format!(" [{}]", flags.join(","))
        };
        let _ = writeln!(
            out,
            "    {:<18} {:<7} [#{}] betw={:.3} unblock={:.1} slack={:.1}h in={} out={}{}  {}",
            node.id,
            node.state,
            node.priority,
            node.betweenness,
            node.unblock_score,
            node.slack,
            node.in_degree,
            node.out_degree,
            tag,
            node.title
        );
    }
    out
}

/// Summary statistics for a sample of durations in hours.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DurationStats {
    /// Number of completed items with measurable timestamps.
    pub count: usize,
    /// Arithmetic mean duration in hours.
    pub mean_hours: Option<f64>,
    /// Median (50th percentile) duration in hours.
    pub p50_hours: Option<f64>,
    /// 85th percentile duration in hours (standard Kanban SLE benchmark).
    pub p85_hours: Option<f64>,
    /// 95th percentile duration in hours.
    pub p95_hours: Option<f64>,
}

/// One in-progress (`STARTED`) issue with its current WIP age.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WipItem {
    /// Issue identifier.
    pub id: String,
    /// Project name.
    pub project: String,
    /// Issue title.
    pub title: String,
    /// Holder recorded in `:CLAIMED_BY:`, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claimed_by: Option<String>,
    /// Hours elapsed since entering `STARTED` (or claim stamp).
    pub age_hours: f64,
}

/// Kanban and Little's Law flow-efficiency report over an issue corpus.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FlowReport {
    /// Optional project filter applied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Lookback window in days used for throughput and completion quantiles.
    pub window_days: u32,
    /// Issue counts grouped by TODO keyword.
    pub state_counts: BTreeMap<String, usize>,
    /// Issues transitioned to `DONE` inside the lookback window.
    pub completed_in_window: usize,
    /// Completed issues per day inside the window (`completed_in_window / window_days`).
    pub throughput_per_day: f64,
    /// Completed issues per 7-day week inside the window.
    pub throughput_per_week: f64,
    /// Cycle time (`STARTED -> DONE`) statistics for issues completed in the window.
    pub cycle_time: DurationStats,
    /// Lead time (`CREATED -> DONE`) statistics for issues completed in the window.
    pub lead_time: DurationStats,
    /// Current count of `STARTED` issues.
    pub wip_count: usize,
    /// Mean WIP age in hours across `STARTED` issues with known start timestamps.
    pub mean_wip_age_hours: Option<f64>,
    /// Maximum WIP age in hours across `STARTED` issues.
    pub max_wip_age_hours: Option<f64>,
    /// Little's Law expected cycle time (`wip_count / throughput_per_day * 24`),
    /// when `throughput_per_day > 0`.
    pub littles_law_expected_cycle_hours: Option<f64>,
    /// Ratio `littles_law_expected_cycle_hours / cycle_time.p50_hours`; values
    /// above `1.5` indicate WIP overload relative to realized cycle time.
    pub wip_pressure_ratio: Option<f64>,
    /// Up to five oldest `STARTED` issues ordered by descending age.
    pub oldest_wip: Vec<WipItem>,
}

/// Parse an active or inactive Org timestamp into a [`NaiveDateTime`].
///
/// Accepts `[YYYY-MM-DD Day HH:MM]`, `[YYYY-MM-DD HH:MM]`, `<YYYY-MM-DD Day>`,
/// and bare `YYYY-MM-DD`. Missing time-of-day defaults to `00:00:00`.
#[must_use]
pub fn parse_org_datetime(raw: &str) -> Option<NaiveDateTime> {
    let inner = raw
        .trim()
        .trim_start_matches(['<', '['])
        .trim_end_matches(['>', ']'])
        .trim();
    let mut parts = inner.split_whitespace();
    let date_tok = parts.next()?;
    let date = NaiveDate::parse_from_str(date_tok, "%Y-%m-%d").ok()?;
    for tok in parts {
        if let Ok(time) = NaiveTime::parse_from_str(tok, "%H:%M") {
            return Some(date.and_time(time));
        }
        if let Ok(time) = NaiveTime::parse_from_str(tok, "%H:%M:%S") {
            return Some(date.and_time(time));
        }
    }
    date.and_hms_opt(0, 0, 0)
}

fn created_timestamp(h: &IssueHeading) -> Option<NaiveDateTime> {
    if let Some(raw) = crate::props::get(&h.properties, crate::props::CREATED)
        && let Some(dt) = parse_org_datetime(raw)
    {
        return Some(dt);
    }
    h.logbook
        .iter()
        .filter_map(|entry| parse_org_datetime(&entry.timestamp))
        .min()
}

fn started_timestamp(h: &IssueHeading) -> Option<NaiveDateTime> {
    let from_log = h
        .logbook
        .iter()
        .filter(|entry| entry.to_state.as_deref() == Some("STARTED"))
        .filter_map(|entry| parse_org_datetime(&entry.timestamp))
        .min();
    from_log.or_else(|| h.claimed_at().and_then(parse_org_datetime))
}

fn done_timestamp(h: &IssueHeading) -> Option<NaiveDateTime> {
    if h.state != "DONE" {
        return None;
    }
    let from_log = h
        .logbook
        .iter()
        .filter(|entry| entry.to_state.as_deref() == Some("DONE"))
        .filter_map(|entry| parse_org_datetime(&entry.timestamp))
        .max();
    from_log.or_else(|| {
        h.properties
            .get(crate::props::CLOSED)
            .and_then(|raw| parse_org_datetime(raw))
    })
}

/// R-7 linear-interpolated quantile over a sorted non-empty slice.
fn quantile_sorted(sorted: &[f64], p: f64) -> f64 {
    debug_assert!(!sorted.is_empty());
    if sorted.len() == 1 {
        return sorted[0];
    }
    let pos = p.clamp(0.0, 1.0) * (sorted.len() - 1) as f64;
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    let frac = pos - lo as f64;
    sorted[lo] + frac * (sorted[hi] - sorted[lo])
}

fn summarize_durations(mut values: Vec<f64>) -> DurationStats {
    if values.is_empty() {
        return DurationStats {
            count: 0,
            mean_hours: None,
            p50_hours: None,
            p85_hours: None,
            p95_hours: None,
        };
    }
    values.sort_by(f64::total_cmp);
    let mean = values.iter().sum::<f64>() / values.len() as f64;
    DurationStats {
        count: values.len(),
        mean_hours: Some(mean),
        p50_hours: Some(quantile_sorted(&values, 0.50)),
        p85_hours: Some(quantile_sorted(&values, 0.85)),
        p95_hours: Some(quantile_sorted(&values, 0.95)),
    }
}

/// Compute Kanban and Little's Law flow metrics as of `now` over `window_days`.
#[must_use]
pub fn analyze_flow(
    recs: &[IssueRec],
    project_filter: Option<&str>,
    window_days: u32,
    now: NaiveDateTime,
) -> FlowReport {
    let window_days = window_days.max(1);
    let cutoff = now - Duration::days(i64::from(window_days));

    let mut state_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut completed_in_window = 0usize;
    let mut cycle_hours = Vec::new();
    let mut lead_hours = Vec::new();
    let mut wip_items = Vec::new();
    let mut wip_count = 0usize;

    for rec in recs {
        if project_filter.is_some_and(|p| !rec.project.eq_ignore_ascii_case(p)) {
            continue;
        }
        let h = &rec.heading;
        *state_counts.entry(h.state.clone()).or_insert(0) += 1;

        if h.state == "STARTED" {
            wip_count += 1;
            if let Some(start) = started_timestamp(h).or_else(|| created_timestamp(h)) {
                let age = (now - start).num_minutes().max(0) as f64 / 60.0;
                wip_items.push(WipItem {
                    id: h.id.clone(),
                    project: rec.project.clone(),
                    title: h.title.clone(),
                    claimed_by: h.claimed_by().map(str::to_string),
                    age_hours: age,
                });
            }
        }

        if let Some(done_at) = done_timestamp(h)
            && done_at >= cutoff
            && done_at <= now + Duration::days(1)
        {
            completed_in_window += 1;
            if let Some(start) = started_timestamp(h)
                && done_at >= start
            {
                cycle_hours.push((done_at - start).num_minutes() as f64 / 60.0);
            }
            if let Some(created) = created_timestamp(h)
                && done_at >= created
            {
                lead_hours.push((done_at - created).num_minutes() as f64 / 60.0);
            }
        }
    }

    wip_items.sort_by(|a, b| {
        b.age_hours
            .total_cmp(&a.age_hours)
            .then_with(|| a.id.cmp(&b.id))
    });

    let mean_wip_age_hours = (!wip_items.is_empty())
        .then(|| wip_items.iter().map(|w| w.age_hours).sum::<f64>() / wip_items.len() as f64);
    let max_wip_age_hours = wip_items.first().map(|w| w.age_hours);
    wip_items.truncate(5);

    let throughput_per_day = completed_in_window as f64 / f64::from(window_days);
    let throughput_per_week = throughput_per_day * 7.0;
    let cycle_time = summarize_durations(cycle_hours);
    let lead_time = summarize_durations(lead_hours);

    let littles_law_expected_cycle_hours =
        (throughput_per_day > 0.0).then(|| (wip_count as f64 / throughput_per_day) * 24.0);
    let wip_pressure_ratio = match (littles_law_expected_cycle_hours, cycle_time.p50_hours) {
        (Some(expected), Some(p50)) if p50 > 1e-6 => Some(expected / p50),
        _ => None,
    };

    FlowReport {
        project: project_filter.map(str::to_string),
        window_days,
        state_counts,
        completed_in_window,
        throughput_per_day,
        throughput_per_week,
        cycle_time,
        lead_time,
        wip_count,
        mean_wip_age_hours,
        max_wip_age_hours,
        littles_law_expected_cycle_hours,
        wip_pressure_ratio,
        oldest_wip: wip_items,
    }
}

/// Convenience wrapper around [`analyze_flow`] using the local system clock.
#[must_use]
pub fn analyze_flow_now(
    recs: &[IssueRec],
    project_filter: Option<&str>,
    window_days: u32,
) -> FlowReport {
    analyze_flow(
        recs,
        project_filter,
        window_days,
        Local::now().naive_local(),
    )
}

fn fmt_hours(hours: Option<f64>) -> String {
    match hours {
        Some(h) if h >= 48.0 => format!("{:.1}d ({:.1}h)", h / 24.0, h),
        Some(h) => format!("{:.1}h", h),
        None => "-".to_string(),
    }
}

/// Render a [`FlowReport`] as compact plain text.
#[must_use]
pub fn render_flow(report: &FlowReport) -> String {
    let mut out = String::new();
    let scope = report.project.as_deref().unwrap_or("all projects");
    let _ = writeln!(
        out,
        "Flow metrics ({scope}, window={}d):",
        report.window_days
    );
    let states: Vec<String> = report
        .state_counts
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    let _ = writeln!(out, "  states: {}", states.join(" "));
    let _ = writeln!(
        out,
        "  throughput: {} done ({:.2}/day, {:.2}/week)",
        report.completed_in_window, report.throughput_per_day, report.throughput_per_week
    );
    let _ = writeln!(
        out,
        "  cycle time (n={}): p50={} p85={} p95={} mean={}",
        report.cycle_time.count,
        fmt_hours(report.cycle_time.p50_hours),
        fmt_hours(report.cycle_time.p85_hours),
        fmt_hours(report.cycle_time.p95_hours),
        fmt_hours(report.cycle_time.mean_hours),
    );
    let _ = writeln!(
        out,
        "  lead time  (n={}): p50={} p85={} p95={} mean={}",
        report.lead_time.count,
        fmt_hours(report.lead_time.p50_hours),
        fmt_hours(report.lead_time.p85_hours),
        fmt_hours(report.lead_time.p95_hours),
        fmt_hours(report.lead_time.mean_hours),
    );
    let _ = writeln!(
        out,
        "  wip: count={} mean_age={} max_age={}",
        report.wip_count,
        fmt_hours(report.mean_wip_age_hours),
        fmt_hours(report.max_wip_age_hours),
    );
    if let Some(expected) = report.littles_law_expected_cycle_hours {
        let pressure = report
            .wip_pressure_ratio
            .map(|r| format!(" (pressure={r:.2}x)"))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "  Little's Law expected cycle time: {}{}",
            fmt_hours(Some(expected)),
            pressure
        );
    }
    if !report.oldest_wip.is_empty() {
        let _ = writeln!(out, "  oldest WIP:");
        for item in &report.oldest_wip {
            let holder = item.claimed_by.as_deref().unwrap_or("unclaimed");
            let _ = writeln!(
                out,
                "    {:<18} age={:<14} holder={:<16} {}",
                item.id,
                fmt_hours(Some(item.age_hours)),
                holder,
                item.title
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::LogEntry;
    use std::path::PathBuf;

    fn make_rec(
        id: &str,
        state: &str,
        blocked_by: &str,
        effort: Option<&str>,
        created: &str,
        logbook: Vec<LogEntry>,
    ) -> IssueRec {
        let mut properties = BTreeMap::new();
        properties.insert("ID".into(), id.into());
        properties.insert("CREATED".into(), created.into());
        if !blocked_by.is_empty() {
            properties.insert("BLOCKED_BY".into(), blocked_by.into());
        }
        if let Some(eff) = effort {
            properties.insert("Effort".into(), eff.into());
        }
        IssueRec {
            project: "demo".into(),
            heading: IssueHeading {
                id: id.into(),
                title: format!("Task {id}"),
                state: state.into(),
                priority: 'B',
                properties,
                org_tags: Vec::new(),
                statistics: None,
                property_order: vec!["ID".into(), "CREATED".into()],
                extra_drawers: Vec::new(),
                body: String::new(),
                logbook,
                line_start: 1,
                line_end: 5,
            },
            path: PathBuf::from("demo/issues.org"),
            tag_settings: crate::org::TagSettings::default(),
        }
    }

    fn flip(from: &str, to: &str, ts: &str) -> LogEntry {
        LogEntry {
            timestamp: ts.into(),
            from_state: Some(from.into()),
            to_state: Some(to.into()),
            note: None,
            raw: None,
        }
    }

    #[test]
    fn bottlenecks_identifies_critical_path_betweenness_and_cut_vertex() {
        // Bow-tie / bridge topology:
        //   a (2h) -> bridge (3h) -> c (4h)
        //   b (1h) -> bridge (3h) -> d (1h)
        // `bridge` is on every shortest path from {a,b} to {c,d}, is the unique
        // articulation point, and the critical path is a -> bridge -> c (9h).
        let recs = vec![
            make_rec("demo-a", "TODO", "", Some("2h"), "[2026-12-01 Tue]", vec![]),
            make_rec("demo-b", "TODO", "", Some("1h"), "[2026-12-01 Tue]", vec![]),
            make_rec(
                "demo-bridge",
                "TODO",
                "demo-a demo-b",
                Some("3h"),
                "[2026-12-01 Tue]",
                vec![],
            ),
            make_rec(
                "demo-c",
                "TODO",
                "demo-bridge",
                Some("4h"),
                "[2026-12-01 Tue]",
                vec![],
            ),
            make_rec(
                "demo-d",
                "TODO",
                "demo-bridge",
                Some("1h"),
                "[2026-12-01 Tue]",
                vec![],
            ),
            // Closed issue should not distort open DAG.
            make_rec(
                "demo-done",
                "DONE",
                "",
                Some("100h"),
                "[2026-12-01 Tue]",
                vec![],
            ),
        ];

        let rep = analyze_bottlenecks(&recs, None);
        assert_eq!(rep.open_issues, 5);
        assert_eq!(rep.open_edges, 4);
        assert!(!rep.has_cycle);
        assert!((rep.makespan_hours - 9.0).abs() < 1e-9);
        assert_eq!(rep.critical_path, vec!["demo-a", "demo-bridge", "demo-c"]);
        assert_eq!(rep.articulation_points, vec!["demo-bridge"]);

        let bridge = rep.nodes.iter().find(|n| n.id == "demo-bridge").unwrap();
        assert!(bridge.articulation_point);
        assert!(bridge.critical);
        // 4 directed pairs (a->c, a->d, b->c, b->d) pass through bridge out of (5-1)*(5-2)=12.
        assert!((bridge.betweenness - (4.0 / 12.0)).abs() < 1e-9);
        assert_eq!(rep.nodes[0].id, "demo-bridge");
    }

    #[test]
    fn flow_metrics_computes_cycle_lead_wip_and_littles_law() {
        let now = NaiveDate::from_ymd_opt(2026, 12, 7)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap();
        let recs = vec![
            // Done #1: created Dec 1 00:00, started Dec 2 00:00, done Dec 2 12:00 -> cycle 12h, lead 36h
            make_rec(
                "demo-1",
                "DONE",
                "",
                None,
                "[2026-12-01 Tue 00:00]",
                vec![
                    flip("STARTED", "DONE", "[2026-12-02 Wed 12:00]"),
                    flip("TODO", "STARTED", "[2026-12-02 Wed 00:00]"),
                ],
            ),
            // Done #2: created Dec 2 00:00, started Dec 3 00:00, done Dec 4 00:00 -> cycle 24h, lead 48h
            make_rec(
                "demo-2",
                "DONE",
                "",
                None,
                "[2026-12-02 Wed 00:00]",
                vec![
                    flip("STARTED", "DONE", "[2026-12-04 Fri 00:00]"),
                    flip("TODO", "STARTED", "[2026-12-03 Thu 00:00]"),
                ],
            ),
            // WIP #1: started Dec 6 12:00 -> age 24h
            make_rec(
                "demo-3",
                "STARTED",
                "",
                None,
                "[2026-12-05 Sat 00:00]",
                vec![flip("TODO", "STARTED", "[2026-12-06 Sun 12:00]")],
            ),
            // WIP #2: started Dec 7 00:00 -> age 12h
            make_rec(
                "demo-4",
                "STARTED",
                "",
                None,
                "[2026-12-06 Sun 00:00]",
                vec![flip("TODO", "STARTED", "[2026-12-07 Mon 00:00]")],
            ),
        ];

        let rep = analyze_flow(&recs, None, 10, now);
        assert_eq!(rep.completed_in_window, 2);
        assert!((rep.throughput_per_day - 0.2).abs() < 1e-9);
        assert_eq!(rep.cycle_time.count, 2);
        assert!((rep.cycle_time.p50_hours.unwrap() - 18.0).abs() < 1e-9);
        assert!((rep.lead_time.p50_hours.unwrap() - 42.0).abs() < 1e-9);
        assert_eq!(rep.wip_count, 2);
        assert!((rep.mean_wip_age_hours.unwrap() - 18.0).abs() < 1e-9);
        assert!((rep.max_wip_age_hours.unwrap() - 24.0).abs() < 1e-9);
        // Little's Law: WIP=2 / (0.2/day) = 10 days = 240h
        assert!((rep.littles_law_expected_cycle_hours.unwrap() - 240.0).abs() < 1e-9);
        assert_eq!(rep.oldest_wip[0].id, "demo-3");
    }

    #[test]
    fn parse_effort_hours_handles_org_and_unit_forms() {
        assert!((parse_effort_hours("2:30").unwrap() - 2.5).abs() < 1e-9);
        assert!((parse_effort_hours("4h").unwrap() - 4.0).abs() < 1e-9);
        assert!((parse_effort_hours("1.5d").unwrap() - 12.0).abs() < 1e-9);
        assert!((parse_effort_hours("30m").unwrap() - 0.5).abs() < 1e-9);
        assert!((parse_effort_hours("90min").unwrap() - 1.5).abs() < 1e-9);
        assert!((parse_effort_hours("45mins").unwrap() - 0.75).abs() < 1e-9);
        assert!(parse_effort_hours("0h").is_none());
    }
}
