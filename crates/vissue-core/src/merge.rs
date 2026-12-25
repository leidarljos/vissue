//! Three-way merge of one `issues.org` by heading, for git's merge driver.
//!
//! Git merges a tracker as lines, so two notes on one issue, two ballots
//! on one issue, or a state change beside a note conflict although they
//! commute as issue edits. This merge takes each side's headings by `:ID:`
//! and merges field by field against the common base:
//!
//! - a field one side changed takes that side's value;
//! - a heading one side added is kept, theirs after ours where both added;
//! - the logbook is the union of both sides' lines, newest first, less a
//!   line one side removed;
//! - ballots merge per voter and revision;
//! - tags and properties merge per tag and per key.
//!
//! When both sides changed one field to different values, the merge keeps
//! ours and writes the clash on the heading as a logbook note, with theirs
//! kept in full in a `:MERGE_CONFLICT:` drawer: a clash is a record, as it
//! is in Tardigrade, not markers in the file. A side that does not parse,
//! or a result that does not parse back, is an error; the caller then
//! leaves git's ordinary conflict, never a file vissue cannot read.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use anyhow::anyhow;

use crate::error::Result;
use crate::model::{CLAIMED_AT, CLAIMED_BY, IssueHeading, LogEntry};
use crate::ops::{VOTES_DRAWER, drawer_name_is, parse_ballot};
use crate::props::CLOSED;
use crate::store::IssueDoc;

/// The drawer that keeps the other side's text of a clashing field.
pub const CONFLICT_DRAWER: &str = "MERGE_CONFLICT";

/// A merged tracker and how many clashes it recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Merged {
    /// The merged file.
    pub text: String,
    /// Clashes written as notes on their headings.
    pub conflicts: usize,
}

/// One side of a three-way pick.
fn pick<T: PartialEq + Clone>(base: &T, ours: &T, theirs: &T) -> (T, bool) {
    if ours == theirs || theirs == base {
        (ours.clone(), false)
    } else if ours == base {
        (theirs.clone(), false)
    } else {
        (ours.clone(), true)
    }
}

/// Merge three versions of one tracker file.
///
/// # Errors
///
/// A side that does not parse as a tracker, or a merged file that does not
/// parse back.
pub fn merge_tracker(project: &str, base: &str, ours: &str, theirs: &str) -> Result<Merged> {
    let parse = |label: &str, text: &str| {
        IssueDoc::parse(project, PathBuf::from("issues.org"), text)
            .map_err(|e| anyhow!("merge: the {label} side does not parse: {e}"))
    };
    let o = parse("base", base)?;
    let a = parse("ours", ours)?;
    let b = parse("theirs", theirs)?;
    let mut conflicts = 0;

    let (preamble, clash) = pick(&o.preamble, &a.preamble, &b.preamble);
    conflicts += usize::from(clash);

    let index = |doc: &IssueDoc| -> BTreeMap<String, (IssueHeading, String)> {
        doc.headings
            .iter()
            .enumerate()
            .map(|(i, h)| {
                (
                    h.id.clone(),
                    (h.clone(), doc.after.get(i).cloned().unwrap_or_default()),
                )
            })
            .collect()
    };
    let (oi, ai, bi) = (index(&o), index(&a), index(&b));

    // Ours in its order. A heading only theirs has goes after the heading
    // theirs puts it after, past any headings ours added there, since both
    // sides append new issues; with no such heading, at the end.
    let mut order: Vec<String> = a.headings.iter().map(|h| h.id.clone()).collect();
    let ours_new = |id: &String| !oi.contains_key(id) && !bi.contains_key(id);
    let mut previous: Option<String> = None;
    for h in &b.headings {
        if !order.contains(&h.id) {
            let mut at = previous
                .as_ref()
                .and_then(|p| order.iter().position(|x| x == p))
                .map_or(order.len(), |i| i + 1);
            while at < order.len() && ours_new(&order[at]) {
                at += 1;
            }
            order.insert(at, h.id.clone());
        }
        previous = Some(h.id.clone());
    }

    let mut headings = Vec::new();
    let mut after = Vec::new();
    for id in order {
        let merged = match (oi.get(&id), ai.get(&id), bi.get(&id)) {
            (_, Some(x), None) | (_, None, Some(x)) if !oi.contains_key(&id) => Some(x.clone()),
            (Some(base), Some(ours), Some(theirs)) => {
                let merged = merge_heading(base, ours, theirs);
                conflicts += merged.clashes.len();
                Some((merged.heading, merged.after))
            }
            (None, Some(ours), Some(theirs)) => {
                // One new id on both sides is one issue that reached both,
                // one copy older than the other. The older stands in for the
                // base, so the newer side's fields win and both logbooks and
                // ballots are kept; a tie keeps ours.
                let base = if newest(&theirs.0) > newest(&ours.0) {
                    ours
                } else {
                    theirs
                };
                let merged = merge_heading(base, ours, theirs);
                conflicts += merged.clashes.len();
                Some((merged.heading, merged.after))
            }
            // Removed on one side: gone if the other left it alone, kept
            // with a note if the other changed it.
            (Some(base), Some(kept), None) | (Some(base), None, Some(kept)) => {
                if kept.0.render() == base.0.render() && kept.1 == base.1 {
                    None
                } else {
                    let mut k = kept.clone();
                    conflict_note(
                        &mut k.0,
                        "the heading was removed on one side and changed on the other; kept it",
                    );
                    conflicts += 1;
                    Some(k)
                }
            }
            _ => None,
        };
        if let Some((h, tail)) = merged {
            headings.push(h);
            after.push(tail);
        }
    }

    let doc = IssueDoc {
        preamble,
        headings,
        after,
        ..a
    };
    let text = doc.render_string();
    IssueDoc::parse(project, PathBuf::from("issues.org"), &text)
        .map_err(|e| anyhow!("merge: the merged file does not parse back: {e}"))?;
    Ok(Merged { text, conflicts })
}

/// Merge three versions of one heading, for a tracker kept as one file per
/// issue. The same field rules as [`merge_tracker`] apply; returns the merged
/// heading and the names of the fields that clash.
pub(crate) fn merge_one(
    base: &IssueHeading,
    ours: &IssueHeading,
    theirs: &IssueHeading,
) -> (IssueHeading, Vec<String>) {
    let merged = merge_heading(
        &(base.clone(), String::new()),
        &(ours.clone(), String::new()),
        &(theirs.clone(), String::new()),
    );
    (merged.heading, merged.clashes)
}

/// The newest logbook stamp on a heading; org stamps sort as text.
fn newest(h: &IssueHeading) -> String {
    h.logbook
        .iter()
        .map(|e| e.timestamp.clone())
        .max()
        .unwrap_or_default()
}

fn conflict_note(h: &mut IssueHeading, what: &str) {
    h.logbook.insert(
        0,
        LogEntry {
            timestamp: LogEntry::now(),
            from_state: None,
            to_state: None,
            note: Some(format!("merge conflict: {what}")),
            raw: None,
        },
    );
}

/// A field both sides changed to different values, by name, and theirs' value.
type Clash = (String, String);

/// A field that holds one value: the value of the side that changed it. Where
/// both did ours is kept, and the field is a clash.
fn scalar(field: &str, base: &str, ours: &str, theirs: &str, clashes: &mut Vec<Clash>) -> String {
    let (value, clash) = pick(&base, &ours, &theirs);
    if clash {
        clashes.push((field.to_string(), theirs.to_string()));
    }
    value.to_string()
}

/// Where an issue stands: its state, the closing stamp that goes with the
/// state, and the claim on it.
struct Standing {
    state: String,
    closed: Option<String>,
    claim: Claim,
}

/// Who holds an issue and since when: the values of [`CLAIM_KEYS`].
type Claim = [Option<String>; 2];

const CLAIM_KEYS: [&str; 2] = [CLAIMED_BY, CLAIMED_AT];

fn claim_of(h: &IssueHeading) -> Claim {
    CLAIM_KEYS.map(|key| h.properties.get(key).cloned())
}

fn log_lines<'a>(headings: impl IntoIterator<Item = &'a IssueHeading>) -> BTreeSet<String> {
    let lines = headings.into_iter().flat_map(|h| &h.logbook);
    lines.map(LogEntry::render).collect()
}

/// The newest change of state among `lines`, which run newest first. Org
/// stamps sort as text; of two with one stamp the upper one is the newer.
fn last_move<'a>(lines: impl DoubleEndedIterator<Item = &'a LogEntry>) -> Option<&'a LogEntry> {
    lines
        .rev()
        .filter(|e| e.to_state.is_some())
        .max_by(|x, y| x.timestamp.cmp(&y.timestamp))
}

/// The state both sides last had together: where the newest move that both
/// logged led, or the state of the base if the base has that line too.
fn common_state<'a>(o: &'a IssueHeading, a: &'a IssueHeading, b: &IssueHeading) -> &'a str {
    let (in_base, in_theirs) = (log_lines([o]), log_lines([b]));
    let shared = a.logbook.iter();
    last_move(shared.filter(|e| in_theirs.contains(&e.render())))
        .filter(|e| !in_base.contains(&e.render()))
        .and_then(|e| e.to_state.as_deref())
        .unwrap_or(&o.state)
}

/// One side of the merge of a heading.
struct Side<'a> {
    heading: &'a IssueHeading,
    /// The lines of its logbook that neither the base nor the other side has.
    own: Vec<&'a LogEntry>,
}

impl<'a> Side<'a> {
    fn new(heading: &'a IssueHeading, base: &IssueHeading, other: &IssueHeading) -> Self {
        let known = log_lines([base, other]);
        let own = heading.logbook.iter();
        Self {
            heading,
            own: own.filter(|e| !known.contains(&e.render())).collect(),
        }
    }

    /// When this side moved the issue away from the state `common`: `None`
    /// where it did not, and an empty time where it logged none. A line that
    /// the base or the other side has does not date a state typed since.
    fn moved_at(&self, common: &str) -> Option<&'a str> {
        let state = self.heading.state.as_str();
        if state == common {
            return None;
        }
        let logged = last_move(self.own.iter().copied())
            .filter(|e| e.to_state.as_deref() == Some(state))
            .map(|e| e.timestamp.as_str());
        Some(logged.unwrap_or_default())
    }
}

/// Which side moved the state later: `Equal` where the states agree, and
/// `None` where nothing says which of two moves came first.
///
/// A state change is logged with its time, so two sides that both moved the
/// state are ordered. A move without a logged time has no place in that
/// order.
fn later_move(o: &IssueHeading, a: &IssueHeading, b: &IssueHeading) -> Option<Ordering> {
    if a.state == b.state {
        return Some(Ordering::Equal);
    }
    let common = common_state(o, a, b);
    let (ours, theirs) = (Side::new(a, o, b), Side::new(b, o, a));
    match (ours.moved_at(common), theirs.moved_at(common)) {
        (Some(x), Some(y)) if x == y || x.is_empty() || y.is_empty() => None,
        (x, y) => Some(x.cmp(&y)),
    }
}

/// Where the issue stands after both sides. The closing stamp and the claim
/// go with the state, so one decision gives the three.
fn merge_standing(
    o: &IssueHeading,
    a: &IssueHeading,
    b: &IssueHeading,
    clashes: &mut Vec<Clash>,
) -> Standing {
    let later = later_move(o, a, b);
    let kept = if later == Some(Ordering::Less) { b } else { a };
    if later.is_none() {
        clashes.push(("state".to_string(), b.state.clone()));
    }

    let stamp = |h: &IssueHeading| h.properties.get(CLOSED).cloned();
    let (one, both) = pick(&stamp(o), &stamp(a), &stamp(b));
    let closed = if later.is_some() && a.state != b.state {
        // Org stamps `CLOSED` with the state, so it comes from the side
        // whose state stands.
        stamp(kept)
    } else if !both {
        one
    } else if later.is_some() {
        // Closed on both sides: the later stamp.
        stamp(a).max(stamp(b))
    } else {
        clashes.push((format!("property {CLOSED}"), stamp(b).unwrap_or_default()));
        one
    };

    let claim = merge_claim(o, a, b, closed.as_ref(), clashes);
    Standing {
        state: kept.state.clone(),
        closed,
        claim,
    }
}

/// Who holds the issue after both sides, where `closed` is the closing stamp
/// that stands.
///
/// A claim one side released stays released when the release note is later
/// than the claim the other side still carries. No claim outlives the close
/// that stands.
fn merge_claim(
    o: &IssueHeading,
    a: &IssueHeading,
    b: &IssueHeading,
    closed: Option<&String>,
    clashes: &mut Vec<Clash>,
) -> Claim {
    let (was, mine, other) = (claim_of(o), claim_of(a), claim_of(b));
    let mut claim: Claim = [None, None];
    for (i, key) in CLAIM_KEYS.iter().enumerate() {
        let (kept, clash) = pick(&was[i], &mine[i], &other[i]);
        if clash {
            clashes.push((
                format!("property {key}"),
                other[i].clone().unwrap_or_default(),
            ));
        }
        claim[i] = kept;
    }
    let released_after = |x: &IssueHeading, claimed_at: &str| {
        x.logbook
            .iter()
            .any(|e| e.is_bookkeeping() && e.timestamp.as_str() >= claimed_at)
    };
    if mine[0].is_some() != other[0].is_some() {
        let (held, releaser) = if mine[0].is_some() {
            (&mine, b)
        } else {
            (&other, a)
        };
        if let Some(at) = &held[1]
            && (released_after(releaser, at) || closed.is_some_and(|stamp| stamp >= at))
        {
            return [None, None];
        }
    }
    claim
}

/// The properties of both sides, one key at a time, less those that
/// [`merge_standing`] decides.
fn merge_properties(
    o: &BTreeMap<String, String>,
    a: &BTreeMap<String, String>,
    b: &BTreeMap<String, String>,
    clashes: &mut Vec<Clash>,
) -> BTreeMap<String, String> {
    let keys: BTreeSet<&String> = o.keys().chain(a.keys()).chain(b.keys()).collect();
    let mut props = BTreeMap::new();
    for k in keys {
        if k == CLOSED || CLAIM_KEYS.contains(&k.as_str()) {
            continue;
        }
        let (was, mine, other) = (o.get(k), a.get(k), b.get(k));
        let (kept, clash) = pick(&was, &mine, &other);
        let value = if !clash {
            // The side that changed it, as it wrote it.
            kept.cloned()
        } else if LIST_PROPERTIES.contains(&k.as_str()) {
            merge_tokens(was, mine, other)
        } else if k == crate::props::TARGETS
            && let Some(list) = same_target_list(mine, other)
        {
            Some(list)
        } else {
            clashes.push((format!("property {k}"), other.cloned().unwrap_or_default()));
            kept.cloned()
        };
        if let Some(v) = value {
            props.insert(k.clone(), v);
        }
    }
    props
}

/// The heading's own tags: what either side added, less what either side
/// removed.
fn merge_org_tags(base: &[String], ours: &[String], theirs: &[String]) -> Vec<String> {
    let removed: BTreeSet<&String> = base
        .iter()
        .filter(|t| !ours.contains(t) || !theirs.contains(t))
        .collect();
    let mut tags: Vec<String> = ours
        .iter()
        .filter(|t| !removed.contains(t))
        .cloned()
        .collect();
    for t in theirs {
        if !removed.contains(t) && !ours.contains(t) {
            tags.push(t.clone());
        }
    }
    tags
}

/// One heading merged from three versions.
struct MergedHeading {
    heading: IssueHeading,
    /// The org text that follows the heading.
    after: String,
    /// The fields both sides changed to different values, by name.
    clashes: Vec<String>,
}

fn merge_heading(
    base: &(IssueHeading, String),
    ours: &(IssueHeading, String),
    theirs: &(IssueHeading, String),
) -> MergedHeading {
    let (o, a, b) = (&base.0, &ours.0, &theirs.0);
    let mut h = a.clone();
    let mut clashes: Vec<Clash> = Vec::new();
    h.title = scalar("title", &o.title, &a.title, &b.title, &mut clashes);
    let standing = merge_standing(o, a, b, &mut clashes);
    h.body = scalar("body", &o.body, &a.body, &b.body, &mut clashes);
    let priority = |h: &IssueHeading| h.priority.to_string();
    h.priority = scalar(
        "priority",
        &priority(o),
        &priority(a),
        &priority(b),
        &mut clashes,
    )
    .chars()
    .next()
    .unwrap_or(a.priority);
    let statistics = |h: &IssueHeading| h.statistics.clone().unwrap_or_default();
    let kept = scalar(
        "statistics",
        &statistics(o),
        &statistics(a),
        &statistics(b),
        &mut clashes,
    );
    h.statistics = (!kept.is_empty()).then_some(kept);
    h.org_tags = merge_org_tags(&o.org_tags, &a.org_tags, &b.org_tags);

    h.properties = merge_properties(&o.properties, &a.properties, &b.properties, &mut clashes);
    let [holder, since] = standing.claim;
    for (key, value) in [
        (CLOSED, standing.closed),
        (CLAIMED_BY, holder),
        (CLAIMED_AT, since),
    ] {
        if let Some(value) = value {
            h.properties.insert(key.to_string(), value);
        }
    }
    h.state = standing.state;
    for k in &b.property_order {
        if !h.property_order.contains(k) {
            h.property_order.push(k.clone());
        }
    }
    h.property_order.retain(|k| h.properties.contains_key(k));

    h.logbook = merge_logbook(&o.logbook, &a.logbook, &b.logbook);
    h.extra_drawers = merge_drawers(
        &o.extra_drawers,
        &a.extra_drawers,
        &b.extra_drawers,
        &mut clashes,
    );
    let after = scalar(
        "the org after the heading",
        &base.1,
        &ours.1,
        &theirs.1,
        &mut clashes,
    );
    record_clashes(&mut h, &clashes);
    MergedHeading {
        heading: h,
        after,
        clashes: clashes.into_iter().map(|(field, _)| field).collect(),
    }
}

/// Write each clash on the heading: a note that names the field, and theirs'
/// value in the `:MERGE_CONFLICT:` drawer.
fn record_clashes(h: &mut IssueHeading, clashes: &[Clash]) {
    if clashes.is_empty() {
        return;
    }
    let mut entries = h
        .extra_drawers
        .iter()
        .find(|drawer| drawer_name_is(drawer, CONFLICT_DRAWER))
        .map(|drawer| conflict_entries(drawer))
        .unwrap_or_default();
    for (field, value) in clashes {
        conflict_note(
            h,
            &format!(
                "{field} changed on both sides; kept ours, theirs is in the {CONFLICT_DRAWER} drawer"
            ),
        );
        let entry = (field.clone(), value.trim_end().to_string());
        if !entries.contains(&entry) {
            entries.push(entry);
        }
    }
    h.extra_drawers
        .retain(|drawer| !drawer_name_is(drawer, CONFLICT_DRAWER));
    h.extra_drawers.push(render_conflict_drawer(&entries));
}

/// Properties that hold a space-separated set: two sides that each added
/// to one commute, so they merge by token rather than clash.
///
/// Land fields `TARGET`, `QUORUM`, and `LANDERS` stay off this list. A clash
/// keeps ours in the property and theirs in the `:MERGE_CONFLICT:` drawer, and
/// the note reports it. Folding them as tokens would drop the clash.
const LIST_PROPERTIES: &[&str] = &[
    crate::props::DEEDS,
    crate::props::BLOCKED_BY,
    crate::props::FILES,
    crate::props::TAGS,
];

/// A set property merged by token: ours as written, less what either side
/// removed, then what theirs added.
fn merge_tokens(
    base: Option<&String>,
    ours: Option<&String>,
    theirs: Option<&String>,
) -> Option<String> {
    // Same separators as `:FILES:` and `:BLOCKED_BY:` readers. A comma list
    // and a space list are one set, so two writers can add tokens together.
    let split = |v: Option<&String>| -> Vec<String> {
        v.map_or("", String::as_str)
            .split(|c: char| c == ',' || c.is_whitespace())
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .map(str::to_string)
            .collect()
    };
    let (o, a, b) = (split(base), split(ours), split(theirs));
    let removed: BTreeSet<&String> = o
        .iter()
        .filter(|t| !a.contains(t) || !b.contains(t))
        .collect();
    let mut out: Vec<String> = a.iter().filter(|t| !removed.contains(t)).cloned().collect();
    for t in &b {
        if !removed.contains(t) && !out.contains(t) {
            out.push(t.clone());
        }
    }
    (!out.is_empty()).then(|| out.join(" "))
}

/// Both sides' logbook lines, newest first, less a line one side removed.
fn merge_logbook(base: &[LogEntry], ours: &[LogEntry], theirs: &[LogEntry]) -> Vec<LogEntry> {
    let line = |e: &LogEntry| e.render();
    let ours_lines: BTreeSet<String> = ours.iter().map(line).collect();
    let theirs_lines: BTreeSet<String> = theirs.iter().map(line).collect();
    let dropped: BTreeSet<String> = base
        .iter()
        .map(line)
        .filter(|l| !ours_lines.contains(l) || !theirs_lines.contains(l))
        .collect();
    let mut out: Vec<LogEntry> = ours
        .iter()
        .filter(|e| !dropped.contains(&line(e)))
        .cloned()
        .collect();
    for e in theirs {
        let l = line(e);
        if dropped.contains(&l) || out.iter().any(|x| line(x) == l) {
            continue;
        }
        // Before the first line older than it; org stamps sort as text.
        let at = if e.timestamp.is_empty() {
            out.len()
        } else {
            out.iter()
                .position(|x| !x.timestamp.is_empty() && x.timestamp < e.timestamp)
                .unwrap_or(out.len())
        };
        out.insert(at, e.clone());
    }
    out
}

fn drawer_name(d: &str) -> String {
    d.lines()
        .next()
        .unwrap_or("")
        .trim()
        .trim_matches(':')
        .to_uppercase()
}

/// Drawers by name: the votes drawer per voter, any other as a whole.
fn merge_drawers(
    base: &[String],
    ours: &[String],
    theirs: &[String],
    clashes: &mut Vec<(String, String)>,
) -> Vec<String> {
    let find = |set: &[String], name: &str| set.iter().find(|d| drawer_name(d) == name).cloned();
    let mut names: Vec<String> = Vec::new();
    for d in ours.iter().chain(theirs) {
        let n = drawer_name(d);
        if n != CONFLICT_DRAWER && !names.contains(&n) {
            names.push(n);
        }
    }
    let mut out = Vec::new();
    for name in names {
        let (o, a, b) = (find(base, &name), find(ours, &name), find(theirs, &name));
        if name == VOTES_DRAWER {
            if let Some(d) = merge_votes(o.as_deref(), a.as_deref(), b.as_deref(), clashes) {
                out.push(d);
            }
            continue;
        }
        let (v, clash) = pick(&o, &a, &b);
        if clash {
            clashes.push((format!("drawer {name}"), b.clone().unwrap_or_default()));
        }
        if let Some(v) = v {
            out.push(v);
        }
    }
    // Earlier clash values live only in this drawer. Keep both sides.
    if let Some(drawer) = union_conflict_drawers(
        find(ours, CONFLICT_DRAWER).as_deref(),
        find(theirs, CONFLICT_DRAWER).as_deref(),
    ) {
        out.push(drawer);
    }
    out
}

struct Cast {
    agent: String,
    stamp: String,
    line: String,
}

fn vote_rows(drawer: Option<&str>) -> Vec<(String, String)> {
    let mut rows: Vec<(String, String)> = Vec::new();
    for line in drawer.unwrap_or("").lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case(":END:")
            || trimmed.eq_ignore_ascii_case(&format!(":{VOTES_DRAWER}:"))
        {
            continue;
        }
        let key = match parse_ballot(trimmed) {
            Some(ballot) => match ballot.rev.as_deref() {
                Some(rev) => format!("voter {} rev {rev}", ballot.agent),
                None => format!("voter {}", ballot.agent),
            },
            None => format!("line {trimmed}"),
        };
        match rows.iter_mut().find(|(existing, _)| *existing == key) {
            Some(slot) => slot.1 = trimmed.to_string(),
            None => rows.push((key, trimmed.to_string())),
        }
    }
    rows
}

fn cast_map(rows: &[(String, String)]) -> BTreeMap<String, Cast> {
    let mut map = BTreeMap::new();
    for (key, line) in rows {
        if let Some(ballot) = parse_ballot(line) {
            map.insert(
                key.clone(),
                Cast {
                    agent: ballot.agent,
                    stamp: ballot.stamp,
                    line: line.clone(),
                },
            );
        }
    }
    map
}

/// Stamp of a line this side wrote for `agent` that the base did not have.
fn fresh_stamp(
    base: &BTreeMap<String, Cast>,
    side: &BTreeMap<String, Cast>,
    agent: &str,
) -> Option<String> {
    let mut best: Option<String> = None;
    for (key, cast) in side {
        if cast.agent != agent || base.contains_key(key) {
            continue;
        }
        if best.as_ref().is_none_or(|have| &cast.stamp > have) {
            best = Some(cast.stamp.clone());
        }
    }
    best
}

fn dropped_base_key(
    base: &BTreeMap<String, Cast>,
    side: &BTreeMap<String, Cast>,
    agent: &str,
) -> bool {
    base.iter()
        .any(|(key, cast)| cast.agent == agent && !side.contains_key(key))
}

/// Voters who dropped a revision and wrote a new line, each dated by that line.
fn move_stamps(
    base: &BTreeMap<String, Cast>,
    side: &BTreeMap<String, Cast>,
    agents: &BTreeSet<String>,
) -> BTreeMap<String, String> {
    let mut stamps = BTreeMap::new();
    for agent in agents {
        if dropped_base_key(base, side, agent)
            && let Some(stamp) = fresh_stamp(base, side, agent)
        {
            stamps.insert(agent.clone(), stamp);
        }
    }
    stamps
}

/// The line to keep when `holder` still has `key` and the other side moved it.
///
/// `Some` is the recast when it is later than the move or the same day, and
/// absent when the move is later. `None` means this key is not that move.
fn recast_against_move<'a>(
    key: &str,
    holder: &'a BTreeMap<String, Cast>,
    other: &BTreeMap<String, Cast>,
    base: &BTreeMap<String, Cast>,
    moves: &BTreeMap<String, String>,
) -> Option<Option<&'a str>> {
    let cast = holder.get(key)?;
    let stamp = moves.get(&cast.agent)?;
    if other.contains_key(key) || !base.contains_key(key) {
        return None;
    }
    if cast.stamp.as_str() >= stamp.as_str() {
        Some(Some(cast.line.as_str()))
    } else {
        Some(None)
    }
}

fn kept_ballot(
    key: &str,
    base: &BTreeMap<String, String>,
    ours: &BTreeMap<String, String>,
    theirs: &BTreeMap<String, String>,
    clashes: &mut Vec<(String, String)>,
) -> Option<String> {
    let (line, clash) = pick(
        &base.get(key).cloned(),
        &ours.get(key).cloned(),
        &theirs.get(key).cloned(),
    );
    if !clash {
        return line;
    }
    let stamp = |side: &BTreeMap<String, String>| {
        side.get(key)
            .and_then(|text| parse_ballot(text))
            .map(|ballot| ballot.stamp)
    };
    match (stamp(ours), stamp(theirs)) {
        (Some(ours_stamp), Some(theirs_stamp)) if theirs_stamp > ours_stamp => {
            theirs.get(key).cloned()
        }
        (Some(ours_stamp), Some(theirs_stamp)) if ours_stamp > theirs_stamp => {
            ours.get(key).cloned()
        }
        _ => {
            clashes.push((
                format!("ballot of {}", key.trim_start_matches("voter ")),
                theirs.get(key).cloned().unwrap_or_default(),
            ));
            ours.get(key).cloned()
        }
    }
}

/// Entries already in a `:MERGE_CONFLICT:` drawer, in file order.
///
/// A drawer this writer emits opens with [`CLASH_FORM`]. caff198a never
/// writes that line: merge.rs:362 of that commit starts with `{field}:`,
/// and the org reader keeps each following line until a trimmed `:END:`.
/// A drawer without the marker is that form, even when every value line
/// starts with `%`.
fn conflict_entries(drawer: &str) -> Vec<(String, String)> {
    if marked_clash_drawer(drawer) {
        marked_clash_entries(drawer)
    } else {
        legacy_clash_entries(drawer)
    }
}

fn is_clash_banner(line: &str) -> bool {
    line.trim()
        .eq_ignore_ascii_case(&format!(":{CONFLICT_DRAWER}:"))
}

fn is_drawer_end(line: &str) -> bool {
    line.trim().eq_ignore_ascii_case(":END:")
}

/// True when the first content line is the marker this writer emits.
fn marked_clash_drawer(drawer: &str) -> bool {
    for line in drawer.lines() {
        if is_clash_banner(line) {
            continue;
        }
        return line == CLASH_FORM;
    }
    false
}

/// Group of a field header, in the order caff198a writes clashes.
///
/// Title and state are written before body, so a later `title:` stays in
/// the body and the following `priority:` is still that field. Ballot and
/// drawer clashes follow properties; which of those two comes first depends
/// on the file, so they share a group and either may follow the other.
fn clash_group(line: &str) -> Option<u8> {
    if line.starts_with(':') || line.starts_with(CLASH_MARK) {
        return None;
    }
    let name = line.strip_suffix(':')?;
    if name.is_empty() {
        return None;
    }
    match name {
        "title" => Some(0),
        "state" => Some(1),
        "body" => Some(2),
        "priority" => Some(3),
        "statistics" => Some(4),
        "the org after the heading" => Some(7),
        _ if name.starts_with("property ") && name.len() > "property ".len() => Some(5),
        _ if (name.starts_with("ballot of ") && name.len() > "ballot of ".len())
            || (name.starts_with("drawer ") && name.len() > "drawer ".len()) =>
        {
            Some(6)
        }
        _ => None,
    }
}

/// Inverse of the caff198a writer. The line under a field is the value,
/// including `:END:`, `title:`, `property QUORUM:`, `lost:`, and a line
/// that starts with `%`. A later line opens the next field only when that
/// field is not from an earlier group.
fn legacy_clash_entries(drawer: &str) -> Vec<(String, String)> {
    let lines: Vec<&str> = drawer.lines().collect();
    let mut entries = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if is_clash_banner(line) {
            i += 1;
            continue;
        }
        if is_drawer_end(line) {
            break;
        }
        let Some(group) = clash_group(line) else {
            i += 1;
            continue;
        };
        let name = line.strip_suffix(':').unwrap_or(line).to_string();
        i += 1;
        let (value, next) = legacy_value(&lines, i, group);
        i = next;
        entries.push((name, value));
    }
    entries
}

fn legacy_value(lines: &[&str], mut i: usize, group: u8) -> (String, usize) {
    if i >= lines.len() {
        return (String::new(), i);
    }
    if is_drawer_end(lines[i]) {
        return (":END:".to_string(), i);
    }
    let mut vals = vec![lines[i].to_string()];
    i += 1;
    while i < lines.len() && !is_drawer_end(lines[i]) {
        if clash_group(lines[i]).is_some_and(|next| next >= group) {
            break;
        }
        vals.push(lines[i].to_string());
        i += 1;
    }
    (vals.join("\n"), i)
}

/// Percent form: strip one `%` from each value line. Field lines stay bare.
fn marked_clash_entries(drawer: &str) -> Vec<(String, String)> {
    let mut entries = Vec::new();
    let mut field: Option<String> = None;
    let mut lines: Vec<String> = Vec::new();
    let mut saw_form = false;
    for line in drawer.lines() {
        if is_clash_banner(line) {
            continue;
        }
        if is_drawer_end(line) {
            break;
        }
        if !saw_form {
            saw_form = true;
            if line == CLASH_FORM {
                continue;
            }
        }
        if let Some(text) = decode_clash_line(line) {
            if field.is_some() {
                lines.push(text);
            }
            continue;
        }
        if let Some(name) = marked_header(line) {
            finish_clash(&mut entries, &mut field, &mut lines);
            field = Some(name.to_string());
            continue;
        }
        if field.is_some() {
            lines.push(line.to_string());
        }
    }
    finish_clash(&mut entries, &mut field, &mut lines);
    entries
}

fn marked_header(line: &str) -> Option<&str> {
    if line.starts_with(':') || line.starts_with(CLASH_MARK) {
        return None;
    }
    let name = line.strip_suffix(':')?;
    (!name.is_empty()).then_some(name)
}

fn finish_clash(
    entries: &mut Vec<(String, String)>,
    field: &mut Option<String>,
    lines: &mut Vec<String>,
) {
    if let Some(have) = field.take() {
        entries.push((have, std::mem::take(lines).join("\n")));
    }
}

/// Quote mark for one stored line of a clash value.
///
/// A space is not enough: the org reader trims before it looks for `:END:`,
/// so a padded `:END:` still closes the drawer. `%` is not whitespace, and
/// every value line carries one, so the text cannot be a field line
/// (`name:`), a drawer name (`:NAME:`), or `:END:`.
const CLASH_MARK: char = '%';

/// First content line of a drawer this writer emits.
///
/// caff198a's first content line is always `{field}:`. A drawer that does
/// not open with this line is that form, percent signs and all.
const CLASH_FORM: &str = "%%";

/// Each line of `value` prefixed with [`CLASH_MARK`]. A trailing newline is
/// its own quoted line, so the bytes come back unchanged.
fn encode_clash_value(value: &str) -> String {
    let mut out = String::new();
    let mut rest = value;
    if value.is_empty() {
        return format!("{CLASH_MARK}\n");
    }
    loop {
        match rest.split_once('\n') {
            Some((line, "")) => {
                out.push(CLASH_MARK);
                out.push_str(line);
                out.push('\n');
                out.push(CLASH_MARK);
                out.push('\n');
                break;
            }
            Some((line, after)) => {
                out.push(CLASH_MARK);
                out.push_str(line);
                out.push('\n');
                rest = after;
            }
            None => {
                out.push(CLASH_MARK);
                out.push_str(rest);
                out.push('\n');
                break;
            }
        }
    }
    out
}

/// The value text of one quoted line, or `None` when `line` is not one.
fn decode_clash_line(line: &str) -> Option<String> {
    line.strip_prefix(CLASH_MARK).map(str::to_string)
}

fn render_conflict_drawer(entries: &[(String, String)]) -> String {
    let mut kept = format!(":{CONFLICT_DRAWER}:\n{CLASH_FORM}\n");
    for (field, value) in entries {
        kept.push_str(field);
        kept.push_str(":\n");
        kept.push_str(&encode_clash_value(value));
    }
    kept.push_str(":END:\n");
    kept
}

/// The one list two sides mean that name the same target ids in two orders.
///
/// Lexicographic, so the merge does not depend on which side is ours.
fn same_target_list(ours: Option<&String>, theirs: Option<&String>) -> Option<String> {
    let ids = |raw: Option<&String>| -> BTreeSet<String> {
        raw.map_or("", String::as_str)
            .split_whitespace()
            .map(str::to_string)
            .collect()
    };
    let list = ids(ours);
    (list == ids(theirs)).then(|| list.into_iter().collect::<Vec<_>>().join(" "))
}

/// Ours' and theirs' clash entries, deduplicated, in a stable order.
fn union_conflict_drawers(ours: Option<&str>, theirs: Option<&str>) -> Option<String> {
    let mut entries = Vec::new();
    for drawer in [ours, theirs].into_iter().flatten() {
        for entry in conflict_entries(drawer) {
            if !entries.contains(&entry) {
                entries.push(entry);
            }
        }
    }
    if entries.is_empty() {
        None
    } else {
        entries.sort();
        Some(render_conflict_drawer(&entries))
    }
}

/// The votes drawer, merged by voter and then by revision.
///
/// A ballot one side changed takes that side's. Both sides still holding one
/// revision: the later stamp wins, and a same-day tie keeps ours and says so.
/// A side that drops a revision and writes a new line has moved, dated by
/// that new line. The other side's recast of the old key stays when its
/// stamp is later or the same day, and goes when it is earlier. The votes
/// text is the same whichever side is ours when a move is in the merge.
fn merge_votes(
    base: Option<&str>,
    ours: Option<&str>,
    theirs: Option<&str>,
    clashes: &mut Vec<(String, String)>,
) -> Option<String> {
    let (base_rows, ours_rows, theirs_rows) = (vote_rows(base), vote_rows(ours), vote_rows(theirs));
    let (base_lines, ours_lines, theirs_lines) = (
        base_rows.iter().cloned().collect::<BTreeMap<_, _>>(),
        ours_rows.iter().cloned().collect::<BTreeMap<_, _>>(),
        theirs_rows.iter().cloned().collect::<BTreeMap<_, _>>(),
    );
    let (base_casts, ours_casts, theirs_casts) = (
        cast_map(&base_rows),
        cast_map(&ours_rows),
        cast_map(&theirs_rows),
    );
    let mut agents = BTreeSet::new();
    for cast in base_casts
        .values()
        .chain(ours_casts.values())
        .chain(theirs_casts.values())
    {
        agents.insert(cast.agent.clone());
    }
    let ours_moves = move_stamps(&base_casts, &ours_casts, &agents);
    let theirs_moves = move_stamps(&base_casts, &theirs_casts, &agents);
    let moved = !ours_moves.is_empty() || !theirs_moves.is_empty();

    // Ours' order, then theirs' new ballots, then any the base alone held.
    let mut keys: Vec<&String> = Vec::new();
    for (key, _) in ours_rows.iter().chain(&theirs_rows).chain(&base_rows) {
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    let mut kept = Vec::new();
    for key in keys {
        if let Some(line) =
            recast_against_move(key, &ours_casts, &theirs_casts, &base_casts, &theirs_moves)
        {
            if let Some(line) = line {
                kept.push(line.to_string());
            }
            continue;
        }
        if let Some(line) =
            recast_against_move(key, &theirs_casts, &ours_casts, &base_casts, &ours_moves)
        {
            if let Some(line) = line {
                kept.push(line.to_string());
            }
            continue;
        }
        if let Some(line) = kept_ballot(key, &base_lines, &ours_lines, &theirs_lines, clashes) {
            kept.push(line);
        }
    }
    if moved {
        kept.sort();
    }
    if kept.is_empty() {
        return None;
    }
    Some(format!(":{VOTES_DRAWER}:\n{}\n:END:\n", kept.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::Ballot;

    const HEAD: &str = "#+VISSUE: 1\n#+TODO: TODO STARTED BLOCKED | DONE CANCELLED\n\n";

    fn issue(id: &str, state: &str, logbook: &[&str], extra: &str) -> String {
        let mut s = format!("* {state} [#A] Work on {id}\n:PROPERTIES:\n:ID:       {id}\n:END:\n");
        if !logbook.is_empty() {
            s.push_str(":LOGBOOK:\n");
            for l in logbook {
                s.push_str(l);
                s.push('\n');
            }
            s.push_str(":END:\n");
        }
        s.push_str(extra);
        s
    }

    fn file(issues: &[String]) -> String {
        format!("{HEAD}{}", issues.join("\n"))
    }

    fn heading(text: &str, id: &str) -> IssueHeading {
        let doc = IssueDoc::parse("acme", PathBuf::from("issues.org"), text).unwrap();
        doc.headings.into_iter().find(|h| h.id == id).unwrap()
    }

    #[test]
    fn two_notes_on_one_issue_merge_without_a_clash() {
        let n0 = "- Note: \"started\" [2026-09-20 Sun 10:00]";
        let na = "- Note: \"ours saw the build go green\" [2026-09-27 Sun 11:00]";
        let nb = "- Note: \"theirs filed the log\" [2026-09-27 Sun 12:00]";
        let base = file(&[issue("acme-1a2b", "TODO", &[n0], "")]);
        let ours = file(&[issue("acme-1a2b", "TODO", &[na, n0], "")]);
        let theirs = file(&[issue("acme-1a2b", "TODO", &[nb, n0], "")]);
        let m = merge_tracker("acme", &base, &ours, &theirs).unwrap();
        assert_eq!(m.conflicts, 0);
        let notes: Vec<String> = heading(&m.text, "acme-1a2b")
            .logbook
            .iter()
            .map(LogEntry::render)
            .collect();
        assert_eq!(notes, [nb, na, n0]);
    }

    #[test]
    fn a_state_change_beside_a_note_takes_both() {
        let n0 = "- Note: \"started\" [2026-09-20 Sun 10:00]";
        let nb = "- Note: \"theirs note\" [2026-09-27 Sun 12:00]";
        let base = file(&[issue("acme-1a2b", "TODO", &[n0], "")]);
        let ours = file(&[issue("acme-1a2b", "DONE", &[n0], "")]);
        let theirs = file(&[issue("acme-1a2b", "TODO", &[nb, n0], "")]);
        let m = merge_tracker("acme", &base, &ours, &theirs).unwrap();
        assert_eq!(m.conflicts, 0);
        let h = heading(&m.text, "acme-1a2b");
        assert_eq!(h.state, "DONE");
        assert_eq!(h.logbook.len(), 2);
    }

    #[test]
    fn ballots_merge_per_voter_and_new_issues_from_both_sides_stay() {
        let votes = |lines: &[&str]| format!(":VOTES:\n{}\n:END:\n", lines.join("\n"));
        let base = file(&[issue("acme-1a2b", "TODO", &[], "")]);
        let ours = file(&[
            issue(
                "acme-1a2b",
                "TODO",
                &[],
                &votes(&["[2026-09-27 Sun] alice: yes"]),
            ),
            issue("acme-3c4d", "TODO", &[], ""),
        ]);
        let theirs = file(&[
            issue(
                "acme-1a2b",
                "TODO",
                &[],
                &votes(&["[2026-09-27 Sun] bob: no"]),
            ),
            issue("acme-5e6f", "TODO", &[], ""),
        ]);
        let m = merge_tracker("acme", &base, &ours, &theirs).unwrap();
        assert_eq!(m.conflicts, 0);
        let h = heading(&m.text, "acme-1a2b");
        let drawer = h
            .extra_drawers
            .iter()
            .find(|d| drawer_name_is(d, VOTES_DRAWER))
            .unwrap();
        assert!(
            drawer.contains("alice: yes") && drawer.contains("bob: no"),
            "{drawer}"
        );
        let doc = IssueDoc::parse("acme", PathBuf::from("issues.org"), &m.text).unwrap();
        let ids: Vec<&str> = doc.headings.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(ids, ["acme-1a2b", "acme-3c4d", "acme-5e6f"]);
    }

    /// Two writers, two revisions, one ballot each: the merge keeps both lines
    /// and each voter's revision.
    #[test]
    fn two_voters_keep_their_own_rev_when_the_ballots_merge() {
        let votes = |lines: &[&str]| format!(":VOTES:\n{}\n:END:\n", lines.join("\n"));
        let base = file(&[issue("acme-1a2b", "TODO", &[], "")]);
        let ours = file(&[issue(
            "acme-1a2b",
            "TODO",
            &[],
            &votes(&["[rev=r1] [2026-09-27 Sun] alice: ship"]),
        )]);
        let theirs = file(&[issue(
            "acme-1a2b",
            "TODO",
            &[],
            &votes(&["[rev=r2] [2026-09-28 Mon] bob: hold"]),
        )]);
        let m = merge_tracker("acme", &base, &ours, &theirs).unwrap();
        assert_eq!(m.conflicts, 0);
        let h = heading(&m.text, "acme-1a2b");
        let drawer = h
            .extra_drawers
            .iter()
            .find(|d| drawer_name_is(d, VOTES_DRAWER))
            .unwrap();
        let parsed: Vec<Ballot> = drawer.lines().filter_map(parse_ballot).collect();
        assert_eq!(parsed.len(), 2, "{drawer}");
        let alice = parsed.iter().find(|b| b.agent == "alice").unwrap();
        let bob = parsed.iter().find(|b| b.agent == "bob").unwrap();
        assert_eq!(alice.choice, "ship");
        assert_eq!(alice.rev.as_deref(), Some("r1"));
        assert_eq!(bob.choice, "hold");
        assert_eq!(bob.rev.as_deref(), Some("r2"));
    }

    #[test]
    fn a_real_clash_is_a_note_and_a_drawer_not_markers() {
        let base = file(&[issue("acme-1a2b", "TODO", &[], "")]);
        let ours = file(&[issue("acme-1a2b", "DONE", &[], "")]);
        let theirs = file(&[issue("acme-1a2b", "CANCELLED", &[], "")]);
        let m = merge_tracker("acme", &base, &ours, &theirs).unwrap();
        assert_eq!(m.conflicts, 1);
        assert!(!m.text.contains("<<<<<<<"));
        let h = heading(&m.text, "acme-1a2b");
        assert_eq!(h.state, "DONE", "ours kept");
        assert!(
            h.logbook[0]
                .render()
                .contains("merge conflict: state changed on both sides")
        );
        let kept = h
            .extra_drawers
            .iter()
            .find(|d| drawer_name_is(d, CONFLICT_DRAWER))
            .unwrap();
        assert!(kept.contains("CANCELLED"), "{kept}");
    }

    #[test]
    fn a_heading_removed_on_one_side_goes_unless_the_other_changed_it() {
        let base = file(&[
            issue("acme-1a2b", "TODO", &[], ""),
            issue("acme-3c4d", "TODO", &[], ""),
        ]);
        let ours = file(&[issue("acme-3c4d", "TODO", &[], "")]);
        let theirs = base.clone();
        let m = merge_tracker("acme", &base, &ours, &theirs).unwrap();
        assert!(!m.text.contains("acme-1a2b"));
        let changed = file(&[
            issue("acme-1a2b", "DONE", &[], ""),
            issue("acme-3c4d", "TODO", &[], ""),
        ]);
        let kept = merge_tracker("acme", &base, &ours, &changed).unwrap();
        assert!(kept.text.contains("acme-1a2b") && kept.conflicts == 1);
    }

    #[test]
    fn one_new_id_on_both_sides_takes_the_newer_copy_without_a_clash() {
        let older = "- State \"STARTED\" from \"TODO\" [2026-09-20 Sun 10:00]";
        let newer = "- State \"DONE\" from \"STARTED\" [2026-09-27 Sun 10:00]";
        let base = file(&[issue("acme-1a2b", "TODO", &[], "")]);
        let ours = file(&[
            issue("acme-1a2b", "TODO", &[], ""),
            issue("acme-3c4d", "STARTED", &[older], ""),
        ]);
        let theirs = file(&[
            issue("acme-1a2b", "TODO", &[], ""),
            issue("acme-3c4d", "DONE", &[newer, older], ""),
        ]);
        let m = merge_tracker("acme", &base, &ours, &theirs).unwrap();
        assert_eq!(m.conflicts, 0);
        let h = heading(&m.text, "acme-3c4d");
        assert_eq!(h.state, "DONE");
        assert_eq!(h.logbook.len(), 2);
    }

    #[test]
    fn merging_in_an_ancestor_of_ours_gives_ours() {
        let n0 = "- Note: \"one\" [2026-09-20 Sun 10:00]";
        let s1 = "- State \"STARTED\" from \"TODO\" [2026-09-21 Mon 10:00]";
        let s2 = "- State \"DONE\" from \"STARTED\" [2026-09-22 Tue 10:00]";
        let base = file(&[issue("acme-1a2b", "TODO", &[n0], "")]);
        let mid = file(&[
            issue("acme-1a2b", "STARTED", &[s1, n0], ""),
            issue("acme-3c4d", "TODO", &[], ""),
        ]);
        let ours = file(&[
            issue("acme-1a2b", "DONE", &[s2, s1, n0], ""),
            issue("acme-3c4d", "STARTED", &[s1], ""),
        ]);
        let m = merge_tracker("acme", &base, &ours, &mid).unwrap();
        assert_eq!(m.conflicts, 0);
        let rendered = IssueDoc::parse("acme", PathBuf::from("issues.org"), &ours)
            .unwrap()
            .render_string();
        assert_eq!(m.text, rendered);
    }

    #[test]
    fn a_claim_released_after_it_was_taken_stays_released() {
        let claimed = ":PROPERTIES:\n:ID:       acme-1a2b\n:CLAIMED_BY: brio\n:CLAIMED_AT: [2026-09-25 Fri 10:47]\n:END:\n";
        let base = format!("{HEAD}* TODO [#A] Work\n:PROPERTIES:\n:ID:       acme-1a2b\n:END:\n");
        let theirs = format!("{HEAD}* STARTED [#A] Work\n{claimed}");
        let ours = format!(
            "{HEAD}* STARTED [#A] Work\n:PROPERTIES:\n:ID:       acme-1a2b\n:END:\n:LOGBOOK:\n- Note: \"claim released: brio held since [2026-09-25 Fri 10:47]\" [2026-09-26 Sat 09:00]\n:END:\n"
        );
        let m = merge_tracker("acme", &base, &ours, &theirs).unwrap();
        assert!(
            !heading(&m.text, "acme-1a2b")
                .properties
                .contains_key(CLAIMED_BY),
            "{}",
            m.text
        );
    }

    /// `acme-1a2b` moved to `state` at `at`, with the stamp Org gives a done
    /// state on the planning line.
    fn moved_to(state: &str, at: &str) -> String {
        let stamp = if matches!(state, "DONE" | "CANCELLED") {
            format!("CLOSED: {at}\n")
        } else {
            String::new()
        };
        format!(
            "{HEAD}* {state} [#A] Work on acme-1a2b\n{stamp}:PROPERTIES:\n:ID:       acme-1a2b\n:END:\n:LOGBOOK:\n- State \"{state}\" from \"TODO\" {at}\n:END:\n"
        )
    }

    /// The closing stamp belongs to the state: the later move gives both,
    /// whichever side is ours, and an issue that is open has none.
    #[test]
    fn the_closing_stamp_goes_with_the_state_that_stands() {
        let base = file(&[issue("acme-1a2b", "TODO", &[], "")]);
        let (early, late) = ("[2026-09-26 Sat 09:00]", "[2026-09-27 Sun 09:00]");
        for (first, second, state, stamp) in [
            (("DONE", early), ("STARTED", late), "STARTED", None),
            (("DONE", late), ("STARTED", early), "DONE", Some(late)),
            (
                ("DONE", early),
                ("CANCELLED", late),
                "CANCELLED",
                Some(late),
            ),
            (("DONE", early), ("DONE", late), "DONE", Some(late)),
        ] {
            for (ours, theirs) in [(first, second), (second, first)] {
                let (ours, theirs) = (moved_to(ours.0, ours.1), moved_to(theirs.0, theirs.1));
                let m = merge_tracker("acme", &base, &ours, &theirs).unwrap();
                assert_eq!(m.conflicts, 0, "{}", m.text);
                let h = heading(&m.text, "acme-1a2b");
                assert_eq!(h.state, state, "{}", m.text);
                assert_eq!(
                    h.properties.get(CLOSED).map(String::as_str),
                    stamp,
                    "{}",
                    m.text
                );
                assert_eq!(h.logbook.len(), 2, "both moves stay in the logbook");
            }
        }
    }

    /// A state somebody typed has no logged time, so nothing says which of
    /// the two moves is the later one.
    #[test]
    fn a_typed_state_beside_a_logged_move_is_a_clash() {
        let base = file(&[issue("acme-1a2b", "TODO", &[], "")]);
        let logged = moved_to("DONE", "[2026-09-27 Sun 09:00]");
        let typed = file(&[issue("acme-1a2b", "BLOCKED", &[], "")]);
        for (ours, theirs, state) in [(&logged, &typed, "DONE"), (&typed, &logged, "BLOCKED")] {
            let m = merge_tracker("acme", &base, ours, theirs).unwrap();
            let h = heading(&m.text, "acme-1a2b");
            assert_eq!(h.state, state, "ours is kept");
            assert_eq!(m.conflicts, 1, "{}", m.text);
        }
    }

    /// Neither a move the base has nor an earlier one of the same side dates
    /// a state that somebody typed since.
    #[test]
    fn an_older_move_to_a_state_does_not_date_it_when_it_is_typed() {
        let done = "- State \"DONE\" from \"TODO\" [2026-09-20 Sun 10:00]";
        let reopened = "- State \"TODO\" from \"DONE\" [2026-09-21 Mon 10:00]";
        let again = "- State \"DONE\" from \"TODO\" [2026-09-22 Tue 10:00]";
        let open = "- State \"TODO\" from \"DONE\" [2026-09-23 Wed 10:00]";
        let started = "- State \"STARTED\" from \"TODO\" [2026-09-27 Sun 10:00]";
        let base = file(&[issue("acme-1a2b", "TODO", &[reopened, done], "")]);
        let logged = file(&[issue(
            "acme-1a2b",
            "STARTED",
            &[started, reopened, done],
            "",
        )]);
        for typed in [&[reopened, done][..], &[open, again, reopened, done]] {
            let typed = file(&[issue("acme-1a2b", "DONE", typed, "")]);
            for (ours, theirs, state) in [(&typed, &logged, "DONE"), (&logged, &typed, "STARTED")] {
                let m = merge_tracker("acme", &base, ours, theirs).unwrap();
                assert_eq!(m.conflicts, 1, "{}", m.text);
                assert_eq!(heading(&m.text, "acme-1a2b").state, state, "ours is kept");
            }
        }
    }

    /// Two copies that share a move the base does not have, as after a squash
    /// merge, both stand behind it. The side that went on from there moved.
    #[test]
    fn a_move_that_both_sides_logged_is_behind_both() {
        let started = "- State \"STARTED\" from \"TODO\" [2026-09-20 Sun 10:00]";
        let back = "- State \"TODO\" from \"STARTED\" [2026-09-21 Mon 10:00]";
        let note = "- Note: \"seen\" [2026-09-22 Tue 10:00]";
        let base = file(&[issue("acme-1a2b", "TODO", &[], "")]);
        let stayed = file(&[issue("acme-1a2b", "STARTED", &[note, started], "")]);
        let went_on = file(&[issue("acme-1a2b", "TODO", &[back, started], "")]);
        for (ours, theirs) in [(&stayed, &went_on), (&went_on, &stayed)] {
            let m = merge_tracker("acme", &base, ours, theirs).unwrap();
            assert_eq!(m.conflicts, 0, "{}", m.text);
            assert_eq!(heading(&m.text, "acme-1a2b").state, "TODO", "{}", m.text);
        }
    }

    /// A close settles the claim that was taken before it. A claim taken
    /// after it, when the issue was open again, stays.
    #[test]
    fn a_close_settles_the_claim_taken_before_it() {
        let base = file(&[issue("acme-1a2b", "TODO", &[], "")]);
        let closed = moved_to("DONE", "[2026-09-26 Sat 09:00]");
        for (at, state, holder) in [
            ("[2026-09-25 Fri 10:47]", "DONE", None),
            ("[2026-09-27 Sun 10:47]", "STARTED", Some("brio")),
        ] {
            let claimed = moved_to("STARTED", at).replace(
                ":ID:       acme-1a2b\n",
                &format!(":ID:       acme-1a2b\n:CLAIMED_BY: brio\n:CLAIMED_AT: {at}\n"),
            );
            for (ours, theirs) in [(&closed, &claimed), (&claimed, &closed)] {
                let m = merge_tracker("acme", &base, ours, theirs).unwrap();
                assert_eq!(m.conflicts, 0, "{}", m.text);
                let h = heading(&m.text, "acme-1a2b");
                assert_eq!(h.state, state);
                assert_eq!(h.claimed_by(), holder, "{}", m.text);
            }
        }
    }

    /// Only a list that both sides changed is written anew.
    #[test]
    fn a_list_that_one_side_changed_keeps_its_text() {
        let with = |files: &str| {
            format!(
                "{HEAD}* TODO [#A] Work\n:PROPERTIES:\n:ID:       acme-1a2b\n:FILES:    {files}\n:END:\n"
            )
        };
        let (old, new) = (with("a.rs, b.rs"), with("a.rs, b.rs, c.rs"));
        for (ours, theirs, files) in [
            (&old, &old, "a.rs, b.rs"),
            (&old, &new, "a.rs, b.rs, c.rs"),
            (&new, &old, "a.rs, b.rs, c.rs"),
        ] {
            let m = merge_tracker("acme", &old, ours, theirs).unwrap();
            assert_eq!(heading(&m.text, "acme-1a2b").properties["FILES"], files);
        }
    }

    #[test]
    fn deeds_added_on_both_sides_merge_by_token() {
        let with = |deeds: &str| {
            format!(
                "{HEAD}* TODO [#A] Work\n:PROPERTIES:\n:ID:       acme-1a2b\n:DEEDS:    {deeds}\n:END:\n"
            )
        };
        let m = merge_tracker(
            "acme",
            &with("deed-a"),
            &with("deed-a deed-b"),
            &with("deed-a deed-c"),
        )
        .unwrap();
        assert_eq!(m.conflicts, 0);
        assert_eq!(
            heading(&m.text, "acme-1a2b").properties["DEEDS"],
            "deed-a deed-b deed-c"
        );
    }

    /// Comma-separated files and space-separated files are one token set.
    #[test]
    fn files_added_on_both_sides_merge_commas_and_spaces() {
        let with = |files: &str| {
            format!(
                "{HEAD}* TODO [#A] Work\n:PROPERTIES:\n:ID:       acme-1a2b\n:FILES:    {files}\n:END:\n"
            )
        };
        let m = merge_tracker(
            "acme",
            &with("a.rs"),
            &with("a.rs b.rs"),
            &with("a.rs, c.rs,d.rs"),
        )
        .unwrap();
        assert_eq!(m.conflicts, 0, "{}", m.text);
        assert_eq!(
            heading(&m.text, "acme-1a2b").properties["FILES"],
            "a.rs b.rs c.rs d.rs"
        );
    }

    #[test]
    fn a_side_that_does_not_parse_is_an_error() {
        let base = file(&[issue("acme-1a2b", "TODO", &[], "")]);
        let broken = format!("{HEAD}* TODO [#A] no id here\n");
        assert!(merge_tracker("acme", &base, &broken, &base).is_err());
    }

    fn votes(lines: &[&str]) -> String {
        format!(":VOTES:\n{}\n:END:\n", lines.join("\n"))
    }

    fn board(lines: &[&str]) -> String {
        file(&[issue("acme-1a2b", "TODO", &[], &votes(lines))])
    }

    fn ledger_text(lines: &[&str]) -> String {
        let body = issue("acme-1a2b", "TODO", &[], &votes(lines));
        format!(
            "#+TODO: TODO STARTED BLOCKED | DONE CANCELLED\n\n#+VISSUE_LEDGER:\n#+VISSUE_LINES: 4 24\n{body}#+VISSUE_LEDGER_LOG:\n"
        )
    }

    fn board_votes(text: &str) -> String {
        heading(text, "acme-1a2b")
            .extra_drawers
            .into_iter()
            .find(|drawer| drawer_name_is(drawer, VOTES_DRAWER))
            .unwrap_or_default()
    }

    fn ledger_votes(text: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let issues = dir.path().join("issues");
        std::fs::create_dir_all(&issues).unwrap();
        std::fs::write(issues.join("acme-1a2b.org"), text).unwrap();
        let doc = crate::ledger::load("acme", &dir.path().join("issues.org")).unwrap();
        let heading = doc
            .headings
            .iter()
            .find(|heading| heading.id == "acme-1a2b")
            .unwrap();
        assert!(
            heading
                .extra_drawers
                .iter()
                .all(|drawer| !drawer_name_is(drawer, CONFLICT_DRAWER)),
            "a move left a ballot in the conflict drawer: {text}"
        );
        heading
            .extra_drawers
            .iter()
            .find(|drawer| drawer_name_is(drawer, VOTES_DRAWER))
            .unwrap()
            .clone()
    }

    /// Both directions write the same votes drawer, on a board and a ledger.
    fn assert_rev_move(base: &[&str], left: &[&str], right: &[&str], expect: &[&str]) {
        let want = votes(expect);
        let base_board = board(base);
        let left_board = board(left);
        let right_board = board(right);
        let forward = merge_tracker("acme", &base_board, &left_board, &right_board).unwrap();
        let reverse = merge_tracker("acme", &base_board, &right_board, &left_board).unwrap();
        let forward_votes = board_votes(&forward.text);
        let reverse_votes = board_votes(&reverse.text);
        assert_eq!(forward_votes, want, "tracker forward\n{}", forward.text);
        assert_eq!(reverse_votes, want, "tracker reverse\n{}", reverse.text);
        assert_eq!(forward.conflicts, 0);
        assert_eq!(reverse.conflicts, 0);
        assert!(!forward.text.contains("<<<<<<<"));
        assert!(!reverse.text.contains("<<<<<<<"));
        assert!(!forward.text.contains(":END::"));
        assert!(!reverse.text.contains(":END::"));

        let forward_ledger =
            crate::ledger::merge_file(&ledger_text(base), &ledger_text(left), &ledger_text(right))
                .unwrap();
        let reverse_ledger =
            crate::ledger::merge_file(&ledger_text(base), &ledger_text(right), &ledger_text(left))
                .unwrap();
        assert_eq!(
            ledger_votes(&forward_ledger.text),
            want,
            "{}",
            forward_ledger.text
        );
        assert_eq!(
            ledger_votes(&reverse_ledger.text),
            want,
            "{}",
            reverse_ledger.text
        );
        assert_eq!(forward_ledger.conflicts, 0);
        assert_eq!(reverse_ledger.conflicts, 0);
        assert!(!forward_ledger.text.contains("<<<<<<<"));
        assert!(!reverse_ledger.text.contains("<<<<<<<"));
        assert!(!forward_ledger.text.contains(":END::MERGE_CONFLICT:"));
        assert!(!reverse_ledger.text.contains(":END::MERGE_CONFLICT:"));
    }

    /// Base has no revision. One side adds `--rev r1`, the other recasts the
    /// no-rev line the same day. Both ballots stay, either way around.
    #[test]
    fn revmove_same_day_keeps_both_either_way() {
        assert_rev_move(
            &["[2026-09-27 Sun] alice: ship"],
            &["[rev=r1] [2026-09-27 Sun] alice: hold"],
            &["[2026-09-27 Sun] alice: later"],
            &[
                "[2026-09-27 Sun] alice: later",
                "[rev=r1] [2026-09-27 Sun] alice: hold",
            ],
        );
    }

    /// One side moves r1 to r2. The other recasts r1 a day later. That later
    /// r1 line stays live, so a `--rev r1` read counts it, either way around.
    #[test]
    fn revmove_later_recast_stays_either_way() {
        assert_rev_move(
            &["[rev=r1] [2026-09-01 Thu] alice: ship"],
            &["[rev=r2] [2026-09-27 Sun] alice: hold"],
            &["[rev=r1] [2026-09-28 Mon] alice: wait"],
            &[
                "[rev=r1] [2026-09-28 Mon] alice: wait",
                "[rev=r2] [2026-09-27 Sun] alice: hold",
            ],
        );
    }

    /// The r1 recast is 20 Nov and the move to r2 is 1 Dec. The later move
    /// wins, so only the r2 line remains, either way around.
    #[test]
    fn revmove_later_move_drops_the_earlier_recast() {
        assert_rev_move(
            &["[rev=r1] [2026-11-01 Sun] alice: ship"],
            &["[rev=r1] [2026-11-20 Fri] alice: nope"],
            &["[rev=r2] [2026-12-01 Tue] alice: hold"],
            &["[rev=r2] [2026-12-01 Tue] alice: hold"],
        );
    }
}
