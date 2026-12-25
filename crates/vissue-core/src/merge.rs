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
//! is in Tardigrade, not markers in the file. The text above the first
//! heading has no such place, so two changes to it are an error, and so is a
//! side that does not parse or a result that does not parse back; the caller
//! then leaves git's ordinary conflict, never a file vissue cannot read.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use anyhow::anyhow;

use crate::error::Result;
use crate::model::{CLAIMED_AT, CLAIMED_BY, IssueHeading, LogEntry, claim_released_note};
use crate::ops::{VOTES_DRAWER, drawer_name_is, is_terminal, keeps_claim, parse_ballot};
use crate::org::{format_edge_list, format_edge_token, is_default_weight, parse_edge_list};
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
/// A side that does not parse as a tracker, two sides that changed the text
/// above the first heading to different ones, or a merged file that does not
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

    // A clash is recorded on a heading, and this text has none.
    let (preamble, clash) = pick(&o.preamble, &a.preamble, &b.preamble);
    if clash {
        return Err(anyhow!("merge: both sides changed the text above the first heading").into());
    }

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
                let merged = merge_heading(&stand_in(ours, theirs), ours, theirs);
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
fn newest(h: &IssueHeading) -> &str {
    let stamps = h.logbook.iter().map(|e| e.timestamp.as_str());
    stamps.max().unwrap_or_default()
}

/// The base for an issue that both sides have and the base does not: one
/// issue that reached both, with no common ancestor in the file.
///
/// It has only what the two copies share, as anything else in it would read
/// as removed by the copy that lacks it. So the logbook, the lists, the
/// drawers, the claim and the closing stamp are empty here, a text is the
/// beginning both have, and the state is the one the first move came from. A
/// field that holds one value has that of the older copy, so that the newer
/// one stands. Of two copies of one age neither is older, and a field that
/// differs is a clash.
fn stand_in(
    ours: &(IssueHeading, String),
    theirs: &(IssueHeading, String),
) -> (IssueHeading, String) {
    let (a, b) = (&ours.0, &theirs.0);
    let older = match newest(a).cmp(newest(b)) {
        Ordering::Less => Some(a),
        Ordering::Greater => Some(b),
        Ordering::Equal => None,
    };
    let first_move = |h: &IssueHeading| {
        let moves = h.logbook.iter().rev().filter(|e| e.to_state.is_some());
        let first = moves.min_by(|x, y| x.timestamp.cmp(&y.timestamp))?;
        Some((first.timestamp.clone(), first.from_state.clone()))
    };
    let state = match [a, b].into_iter().filter_map(first_move).min() {
        Some((_, from)) => from,
        None => older.map(|h| h.state.clone()),
    };
    let one_value = |key: &str| {
        let both = a.properties.contains_key(key) && b.properties.contains_key(key);
        both && !is_set(key) && !goes_with_state(key)
    };
    let mut properties = older.map(|h| h.properties.clone()).unwrap_or_default();
    properties.retain(|key, _| one_value(key));
    let statistics = older.filter(|_| a.statistics.is_some() && b.statistics.is_some());
    let shared = |x: &str, y: &str| {
        let (short, long) = if x.len() < y.len() { (x, y) } else { (y, x) };
        let begins = long.starts_with(short);
        begins.then(|| short.to_string()).unwrap_or_default()
    };
    let heading = IssueHeading {
        id: a.id.clone(),
        title: older.map(|h| h.title.clone()).unwrap_or_default(),
        state: state.unwrap_or_default(),
        priority: older.map_or(' ', |h| h.priority),
        properties,
        org_tags: Vec::new(),
        statistics: statistics.and_then(|h| h.statistics.clone()),
        property_order: Vec::new(),
        extra_drawers: Vec::new(),
        body: shared(&a.body, &b.body),
        logbook: Vec::new(),
        line_start: 0,
        line_end: 0,
    };
    (heading, shared(&ours.1, &theirs.1))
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

const NO_CLAIM: Claim = [None, None];

/// Whether [`merge_standing`] decides the property `key`.
fn goes_with_state(key: &str) -> bool {
    key == CLOSED || CLAIM_KEYS.contains(&key)
}

fn claim_of(h: &IssueHeading) -> Claim {
    CLAIM_KEYS.map(|key| h.properties.get(key).cloned())
}

/// Whether the logbook of `h` notes that `claim` was given up.
fn gave_up(h: &IssueHeading, claim: &Claim) -> bool {
    let [who, since] = claim.each_ref().map(|part| part.as_deref().unwrap_or(""));
    let released = claim_released_note(who, since);
    let mut notes = h.logbook.iter().filter_map(|e| e.note.as_deref());
    notes.any(|note| note.trim() == released.trim())
}

fn closed_at(h: &IssueHeading) -> Option<String> {
    h.properties.get(CLOSED).cloned()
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
    claim: Claim,
    /// Whether this side took its claim since the base and the other side did
    /// not see it given up.
    claimed: bool,
    /// The lines of its logbook that neither the base nor the other side has.
    own: Vec<&'a LogEntry>,
}

impl<'a> Side<'a> {
    fn new(heading: &'a IssueHeading, base: &IssueHeading, other: &IssueHeading) -> Self {
        let claim = claim_of(heading);
        let new = ![NO_CLAIM, claim_of(base), claim_of(other)].contains(&claim);
        // A seat can give an issue back and take it again within a minute, so
        // a release that this side has too is of an earlier claim.
        let released = gave_up(other, &claim) && !gave_up(heading, &claim);
        let known = log_lines([base, other]);
        let own = heading.logbook.iter();
        Self {
            heading,
            claim,
            claimed: new && !released,
            own: own.filter(|e| !known.contains(&e.render())).collect(),
        }
    }

    /// When this side moved the issue away from the state `common`: `None`
    /// where it did not, and an empty time where it logged none. A line that
    /// the base or the other side has does not date a state typed since.
    ///
    /// A claim is a move too: taking over an issue that was started before
    /// logs no change of state.
    fn moved_at(&self, common: &str) -> Option<&str> {
        let state = self.heading.state.as_str();
        if state == common && !(self.claimed && keeps_claim(state)) {
            return None;
        }
        let logged = last_move(self.own.iter().copied())
            .filter(|e| e.to_state.as_deref() == Some(state))
            .map(|e| e.timestamp.as_str());
        let since = self.claim[1].as_deref();
        let claimed = since.filter(|_| self.claimed && state == "STARTED");
        Some(logged.max(claimed).unwrap_or_default())
    }

    /// Whether this side gave its claim back and left the issue to whoever
    /// takes it next.
    fn gave_back(&self) -> bool {
        self.heading.state == "TODO"
            && self.claim == NO_CLAIM
            && self.own.iter().any(|e| e.is_bookkeeping())
    }

    fn is_closed(&self) -> bool {
        is_terminal(&self.heading.state) || closed_at(self.heading).is_some()
    }
}

/// Which side moved the state later, away from the state `common`. `Equal`
/// where the two agree, and `None` where nothing says which move came first.
///
/// A state change is logged with its time, so two sides that both moved the
/// state are ordered. A move without a logged time has no place in that
/// order. Giving a claim back frees the issue from that claim alone, so a
/// claim that the other side took stands with its state, whatever the times.
fn later_move(common: &str, ours: &Side, theirs: &Side) -> Option<Ordering> {
    if ours.heading.state == theirs.heading.state {
        return Some(Ordering::Equal);
    }
    if theirs.gave_back() && ours.claimed {
        return Some(Ordering::Greater);
    }
    if ours.gave_back() && theirs.claimed {
        return Some(Ordering::Less);
    }
    match (ours.moved_at(common), theirs.moved_at(common)) {
        (Some(x), Some(y)) if x == y || x.is_empty() || y.is_empty() => None,
        (x, y) => Some(x.cmp(&y)),
    }
}

/// Both sides hold the issue.
fn clash_claims(ours: &Claim, theirs: &Claim, clashes: &mut Vec<Clash>) {
    for (i, key) in CLAIM_KEYS.iter().enumerate() {
        if ours[i] != theirs[i] {
            let value = theirs[i].clone().unwrap_or_default();
            clashes.push((format!("property {key}"), value));
        }
    }
}

/// The state of theirs for the record of a clash, with the closing stamp and
/// the claim that went with it where the issue does not have them now.
fn lost_state(theirs: &Side, closed: &Option<String>, holds: bool) -> String {
    let stamp = closed_at(theirs.heading).filter(|stamp| closed.as_ref() != Some(stamp));
    let claim = if theirs.claimed && !holds {
        theirs.claim.clone()
    } else {
        NO_CLAIM
    };
    let lost = [CLOSED]
        .into_iter()
        .chain(CLAIM_KEYS)
        .zip([stamp].into_iter().chain(claim));
    let lines = lost.filter_map(|(key, value)| Some(format!("\n{key}: {}", value?)));
    std::iter::once(theirs.heading.state.clone())
        .chain(lines)
        .collect()
}

/// The closing stamp of the side that set it, the later one where both did.
fn later_close(o: &IssueHeading, a: &IssueHeading, b: &IssueHeading) -> Option<String> {
    let (one, both) = pick(&closed_at(o), &closed_at(a), &closed_at(b));
    if both {
        closed_at(a).max(closed_at(b))
    } else {
        one
    }
}

/// Where the issue stands after both sides.
///
/// The side whose state stands gives the closing stamp too, which Org writes
/// with the state, and it keeps the claim it has if the other side moved the
/// issue as well. Any other claim stands where it was taken since the base,
/// unless the state that stands closes the issue. Where nothing says which
/// state is the later one, the state of ours stands, and theirs goes on
/// record with the stamp and the claim that went with it.
fn merge_standing(
    o: &IssueHeading,
    a: &IssueHeading,
    b: &IssueHeading,
    clashes: &mut Vec<Clash>,
) -> Standing {
    let apart = a.state != b.state;
    if !apart && claim_of(a) == claim_of(b) {
        return Standing {
            state: a.state.clone(),
            closed: later_close(o, a, b),
            claim: claim_of(a),
        };
    }
    let common = common_state(o, a, b);
    let (ours, theirs) = (Side::new(a, o, b), Side::new(b, o, a));
    let later = later_move(common, &ours, &theirs);
    let (kept, left) = match later {
        Some(Ordering::Less) => (&theirs, &ours),
        _ => (&ours, &theirs),
    };
    let closed = if apart {
        closed_at(kept.heading)
    } else {
        later_close(o, a, b)
    };
    let over = apart && left.moved_at(common).is_some();
    let kept_holds = kept.claimed || (over && kept.claim != NO_CLAIM);
    let left_holds = left.claimed && !(apart && kept.is_closed());
    if later.is_none() {
        clashes.push((
            "state".to_string(),
            lost_state(&theirs, &closed, left_holds),
        ));
    }
    let claim = match (kept_holds, left_holds) {
        _ if ours.claim == theirs.claim => ours.claim.clone(),
        (true, true) => {
            clash_claims(&ours.claim, &theirs.claim, clashes);
            ours.claim.clone()
        }
        (true, false) => kept.claim.clone(),
        (false, true) => left.claim.clone(),
        (false, false) => NO_CLAIM,
    };
    Standing {
        state: kept.heading.state.clone(),
        closed,
        claim,
    }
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
        if goes_with_state(k) {
            continue;
        }
        let (was, mine, other) = (o.get(k), a.get(k), b.get(k));
        let (kept, clash) = pick(&was, &mine, &other);
        let value = if !clash {
            // The side that changed it, as it wrote it.
            kept.cloned()
        } else if LIST_PROPERTIES.contains(&k.as_str()) {
            merge_tokens(k, was, mine, other)
        } else if k == crate::props::BLOCKED_BY {
            merge_blockers(was, mine, other, clashes)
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

/// Properties that hold a set: two sides that each added to one commute, so
/// they merge by token rather than clash.
///
/// Land fields `TARGET`, `QUORUM`, and `LANDERS` stay off this list. A clash
/// keeps ours in the property and theirs in the `:MERGE_CONFLICT:` drawer, and
/// the note reports it. Folding them as tokens would drop the clash.
///
/// `BLOCKED_BY` is a set too, but each of its edges has a weight, so it goes
/// through [`merge_blockers`].
const LIST_PROPERTIES: &[&str] = &[crate::props::DEEDS, crate::props::FILES, crate::props::TAGS];

/// Whether the property `key` holds a set, blockers included.
fn is_set(key: &str) -> bool {
    LIST_PROPERTIES.contains(&key) || key == crate::props::BLOCKED_BY
}

/// A set property merged by token: ours as written, less what either side
/// removed, then what theirs added.
fn merge_tokens(
    key: &str,
    base: Option<&String>,
    ours: Option<&String>,
    theirs: Option<&String>,
) -> Option<String> {
    // The separators of the readers. A comma list and a space list of files
    // are one set, so two writers can add tokens together. A tag can hold a
    // space, so a list of tags is cut at a comma or a colon.
    let tags = key == crate::props::TAGS;
    let separates = |c: char| c == ',' || if tags { c == ':' } else { c.is_whitespace() };
    let split = |v: Option<&String>| -> Vec<String> {
        v.map_or("", String::as_str)
            .split(separates)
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
    (!out.is_empty()).then(|| out.join(if tags { "," } else { " " }))
}

/// The blockers of both sides, one edge at a time and in the order of
/// [`merge_tokens`]. An edge has one weight, so a side that changed it has its
/// way, and two changes to one edge are a clash.
fn merge_blockers(
    base: Option<&String>,
    ours: Option<&String>,
    theirs: Option<&String>,
    clashes: &mut Vec<Clash>,
) -> Option<String> {
    let edges = |raw: Option<&String>| raw.map(|raw| parse_edge_list(raw)).unwrap_or_default();
    let (o, a, b) = (edges(base), edges(ours), edges(theirs));
    let weight = |edges: &[(String, f64)], id: &str| {
        let edge = edges.iter().find(|(seen, _)| seen == id);
        edge.map(|(_, weight)| *weight)
    };
    let added = b.iter().filter(|(id, _)| weight(&a, id).is_none());
    let mut out: Vec<(String, f64)> = Vec::new();
    for (id, _) in a.iter().chain(added) {
        let (was, mine, other) = (weight(&o, id), weight(&a, id), weight(&b, id));
        let (one, both) = pick(&was, &mine, &other);
        let kept = match (was, mine, other) {
            _ if !both => one,
            // New on both sides, and one of them did not weigh it.
            (None, Some(default), named) if is_default_weight(default) => named,
            (None, named, Some(default)) if is_default_weight(default) => named,
            _ => {
                let lost = other.map(|weight| format_edge_token(id, weight));
                clashes.push((format!("blocker {id}"), lost.unwrap_or_default()));
                mine
            }
        };
        out.extend(kept.map(|weight| (id.clone(), weight)));
    }
    (!out.is_empty()).then(|| format_edge_list(&out))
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

/// What the items of two lists are matched on: a text or a name, and which of
/// its kind the item is.
type Key = (String, usize);

/// One item of a list whose order each side keeps.
struct Item<'a, T: ?Sized> {
    key: Key,
    value: &'a T,
}

/// `names` as keys, each numbered among those of its name.
fn keyed(names: impl IntoIterator<Item = String>) -> Vec<Key> {
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let number = |name: String| {
        let nth = seen.entry(name.clone()).or_default();
        *nth += 1;
        (name, *nth)
    };
    names.into_iter().map(number).collect()
}

/// The keys of `ours` and `theirs` in one order, in which each side keeps its
/// own.
///
/// An item both sides have waits until both lists come to it, so that what one
/// side put above it stays above it. Of two items that wait the side that
/// moved them goes first, and of two that one side each added the lower key
/// goes first, with those that follow it there. So the order is the same
/// whichever side is ours.
fn merge_order<'a, T: ?Sized>(
    base: &[Item<T>],
    ours: &'a [Item<T>],
    theirs: &'a [Item<T>],
) -> Vec<&'a Key> {
    let keys = |items: &'a [Item<T>]| items.iter().map(|item| &item.key);
    let (in_ours, in_theirs): (BTreeSet<_>, BTreeSet<_>) =
        (keys(ours).collect(), keys(theirs).collect());
    let shared = |key: &Key| in_ours.contains(key) && in_theirs.contains(key);
    // Whether a side has the items that all three have in another order.
    let was: Vec<&Key> = base
        .iter()
        .map(|item| &item.key)
        .filter(|key| shared(key))
        .collect();
    let in_base: BTreeSet<&Key> = was.iter().copied().collect();
    let moved = |items| {
        !keys(items)
            .filter(|key| in_base.contains(key))
            .eq(was.iter().copied())
    };
    let leads = (moved(ours), moved(theirs));

    let mut out: Vec<&Key> = Vec::new();
    let mut placed: BTreeSet<&Key> = BTreeSet::new();
    let (mut a, mut b) = (keys(ours).peekable(), keys(theirs).peekable());
    loop {
        while a.next_if(|key| placed.contains(key)).is_some() {}
        while b.next_if(|key| placed.contains(key)).is_some() {}
        let from = match (a.peek(), b.peek()) {
            (Some(x), Some(y)) => {
                let theirs_first = match (shared(x), shared(y), leads) {
                    (true, true, (false, true)) => true,
                    (true, true, (true, false)) => false,
                    (x_waits, y_waits, _) => (y_waits, y) < (x_waits, x),
                };
                if theirs_first { &mut b } else { &mut a }
            }
            (Some(_), None) => &mut a,
            (None, _) => &mut b,
        };
        let Some(first) = from.next() else {
            return out;
        };
        out.push(first);
        if shared(first) {
            placed.insert(first);
        } else {
            while let Some(next) = from.next_if(|key| !shared(key)) {
                out.push(next);
            }
        }
    }
}

fn drawer_items(drawers: &[String]) -> Vec<Item<'_, String>> {
    let keys = keyed(drawers.iter().map(|drawer| drawer_name(drawer)));
    let items = keys.into_iter().zip(drawers);
    items.map(|(key, value)| Item { key, value }).collect()
}

/// The drawers of both sides. The first of a name on one side is the first of
/// that name on the other, and the second the second. The votes merge per
/// voter, any other drawer as a whole.
fn merge_drawers(
    base: &[String],
    ours: &[String],
    theirs: &[String],
    clashes: &mut Vec<Clash>,
) -> Vec<String> {
    let [o, a, b] = [base, ours, theirs].map(drawer_items);
    let mut out = Vec::new();
    for key in merge_order(&o, &a, &b) {
        let text = |items: &[Item<String>]| {
            let item = items.iter().find(|item| item.key == *key);
            item.map(|item| item.value.clone())
        };
        let (was, mine, other) = (text(&o), text(&a), text(&b));
        let (one, both) = pick(&was, &mine, &other);
        let drawer = match key {
            // Clash values live only in this drawer. Keep those of both sides,
            // in one drawer.
            (name, nth) if name == CONFLICT_DRAWER => {
                let entries = merge_clash_entries(base, ours, theirs);
                (*nth == 1 && !entries.is_empty()).then(|| render_conflict_drawer(&entries))
            }
            _ if !both => one,
            (name, _) if name == VOTES_DRAWER => {
                merge_votes(was.as_deref(), mine.as_deref(), other.as_deref(), clashes)
            }
            (name, _) => {
                clashes.push((format!("drawer {name}"), other.unwrap_or_default()));
                one
            }
        };
        out.extend(drawer);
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
/// absent when the move is later. `None` means this key is not that move, or
/// `holder` has the line of the base, which is no recast.
fn recast_against_move<'a>(
    key: &str,
    holder: &'a BTreeMap<String, Cast>,
    other: &BTreeMap<String, Cast>,
    base: &BTreeMap<String, Cast>,
    moves: &BTreeMap<String, String>,
) -> Option<Option<&'a str>> {
    let cast = holder.get(key)?;
    let stamp = moves.get(&cast.agent)?;
    if other.contains_key(key) || base.get(key)?.line == cast.line {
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

/// The clash entries that `drawers` hold.
fn clash_entries(drawers: &[String]) -> Vec<Clash> {
    let records = drawers
        .iter()
        .filter(|drawer| drawer_name_is(drawer, CONFLICT_DRAWER));
    records
        .flat_map(|drawer| conflict_entries(drawer))
        .collect()
}

/// The clash entries of both sides, each once, in a stable order. An entry
/// that the base has and a side does not was settled there and stays away.
fn merge_clash_entries(base: &[String], ours: &[String], theirs: &[String]) -> Vec<Clash> {
    let [o, a, b] = [base, ours, theirs].map(clash_entries);
    let (one, both) = pick(&o, &a, &b);
    if !both {
        return one;
    }
    let settled = |entry| o.contains(entry) && !(a.contains(entry) && b.contains(entry));
    let entries: BTreeSet<&Clash> = a.iter().chain(&b).filter(|entry| !settled(entry)).collect();
    entries.into_iter().cloned().collect()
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

    /// Set the property `key` of `h`.
    fn set(h: &mut IssueHeading, key: &str, value: &str) {
        h.properties.insert(key.to_string(), value.to_string());
    }

    /// One issue reached both sides without a common ancestor and each side
    /// went on with its copy. What only one of them has was added there.
    #[test]
    fn an_issue_without_an_ancestor_keeps_what_each_copy_added() {
        let copy = after(
            &new_issue(),
            &[&|h| {
                claim(h, "axel", "[2026-09-27 Sun 09:00]");
                h.body = "What it is about.".to_string();
            }],
        );
        let older = after(
            &copy,
            &[&|h| {
                log(h, "Note: \"seen\"", "[2026-09-27 Sun 10:00]");
                h.org_tags.push("rust".to_string());
                h.body.push_str("\n\nMore about it.");
                h.extra_drawers = vec![votes(&["[2026-09-27 Sun] alice: ship"])];
                set(h, crate::props::DEEDS, "deed-a");
                set(h, crate::props::BLOCKED_BY, "acme-1");
                set(h, crate::props::TAGS, "needs-review");
                set(h, crate::props::VERIFY, "run it");
            }],
        );
        let newer = after(
            &copy,
            &[&|h| {
                log(h, "Note: \"built\"", "[2026-09-27 Sun 11:00]");
                h.org_tags.push("perf".to_string());
                h.extra_drawers = vec![votes(&["[2026-09-27 Sun] bob: hold"])];
                set(h, crate::props::DEEDS, "deed-b");
                set(h, crate::props::BLOCKED_BY, "acme-2");
                set(h, crate::props::TAGS, "needs-docs");
            }],
        );
        merged_both_ways(HEAD, [&older, &newer], |h, clashes, text| {
            assert_eq!(clashes, 0, "{text}");
            assert_eq!(h.state, "STARTED", "{text}");
            assert_eq!(h.claimed_by(), Some("axel"), "{text}");
            assert_eq!(h.logbook.len(), 3, "{text}");
            assert_eq!(h.body, older.body, "{text}");
            for part in ["alice: ship", "bob: hold", ":VERIFY:"] {
                assert!(text.contains(part), "{part} is lost: {text}");
            }
            for both in [["deed-a", "deed-b"], ["acme-1", "acme-2"]] {
                assert!(both.iter().all(|one| text.contains(one)), "{text}");
            }
            let mut tags = h.tags();
            tags.sort();
            assert_eq!(
                tags,
                ["needs-docs", "needs-review", "perf", "rust"],
                "{text}"
            );
        });
    }

    /// A field that holds one value has that of the newer copy, and a move
    /// that the older one logged is no less a move for that.
    #[test]
    fn an_issue_without_an_ancestor_has_the_fields_of_the_newer_copy() {
        let older = after(
            &new_issue(),
            &[&|h| claim(h, "axel", "[2026-09-27 Sun 10:00]")],
        );
        let newer = after(
            &new_issue(),
            &[&|h| {
                log(h, "Note: \"seen\"", "[2026-09-27 Sun 11:00]");
                h.title = "Another title".to_string();
                h.priority = 'C';
            }],
        );
        merged_both_ways(HEAD, [&older, &newer], |h, clashes, text| {
            assert_eq!(clashes, 0, "{text}");
            assert_eq!((h.title.as_str(), h.priority), ("Another title", 'C'));
            assert_eq!(h.state, "STARTED", "{text}");
            assert_eq!(h.claimed_by(), Some("axel"), "{text}");
        });
    }

    /// Of two copies of one age neither is the newer one, and two texts that
    /// each go their own way have no newer one either.
    #[test]
    fn copies_of_one_age_clash_where_they_differ() {
        let note = |h: &mut IssueHeading| log(h, "Note: \"seen\"", "[2026-09-27 Sun 10:00]");
        let one = after(&new_issue(), &[&note]);
        let other = after(&one, &[&|h| h.title = "Another title".to_string()]);
        merged_both_ways(HEAD, [&one, &other], |h, clashes, text| {
            assert_eq!(clashes, 1, "{text}");
            let lost = on_record(h, "title").unwrap();
            let mut titles = [h.title.as_str(), lost.as_str()];
            titles.sort_unstable();
            assert_eq!(titles, ["Another title", one.title.as_str()], "{text}");
        });

        let body = |h: &IssueHeading, body: &str| after(h, &[&|h| h.body = body.to_string()]);
        let (mine, theirs) = (
            body(&one, "Same.\n\nMine."),
            body(&new_issue(), "Same.\n\nYours."),
        );
        merged_both_ways(HEAD, [&mine, &theirs], |h, clashes, text| {
            assert_eq!(clashes, 1, "{text}");
            assert!(on_record(h, "body").is_some(), "{text}");
            for part in ["Mine.", "Yours."] {
                assert!(text.contains(part), "{part} is lost: {text}");
            }
        });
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

    /// Theirs' value of `field` in the drawer of a clash on `h`.
    fn on_record(h: &IssueHeading, field: &str) -> Option<String> {
        h.extra_drawers
            .iter()
            .filter(|drawer| drawer_name_is(drawer, CONFLICT_DRAWER))
            .flat_map(|drawer| conflict_entries(drawer))
            .find_map(|(name, value)| (name == field).then_some(value))
    }

    /// One side claims the issue and the other closes it, and nothing says
    /// which came first: the close was typed, or both have the same minute.
    /// Ours keeps what goes with its state. The drawer has the rest.
    #[test]
    fn a_state_clash_keeps_ours_with_its_claim_and_its_stamp() {
        let (at, later) = ("[2026-09-27 Sun 09:00]", "[2026-09-27 Sun 11:00]");
        let base = new_issue();
        let held = after(&base, &[&|h| claim(h, "axel", at)]);
        let typed = after(
            &base,
            &[&|h| {
                h.state = "DONE".to_string();
                h.properties.insert(CLOSED.to_string(), later.to_string());
            }],
        );
        let logged = after(&base, &[&|h| set_state(h, "DONE", at)]);
        for (closed, stamp) in [(&typed, later), (&logged, at)] {
            both_ways([&base, &held, closed], |h, clashes, text| {
                assert_eq!(clashes, 1, "{text}");
                let lost = on_record(h, "state").unwrap();
                if h.state == "STARTED" {
                    assert_eq!(h.claimed_by(), Some("axel"), "{text}");
                    assert_eq!(h.claimed_at(), Some(at), "{text}");
                    assert_eq!(h.properties.get(CLOSED), None, "{text}");
                    assert_eq!(lost, format!("DONE\nCLOSED: {stamp}"));
                } else {
                    assert_eq!(h.state, "DONE", "{text}");
                    assert_eq!(h.claimed_by(), None, "{text}");
                    assert_eq!(h.properties[CLOSED], stamp, "{text}");
                    assert_eq!(lost, format!("STARTED\nCLAIMED_BY: axel\nCLAIMED_AT: {at}"));
                }
            });
        }
    }

    /// A clash over the state of an issue that was held before takes the
    /// claim from neither: ours keeps it, though theirs gave it up.
    #[test]
    fn a_state_clash_keeps_an_older_claim_of_ours() {
        let base = after(
            &new_issue(),
            &[&|h| claim(h, "axel", "[2026-09-27 Sun 09:00]")],
        );
        let typed = after(&base, &[&|h| h.state = "BLOCKED".to_string()]);
        let closed = after(
            &base,
            &[&|h| set_state(h, "DONE", "[2026-09-27 Sun 11:00]")],
        );
        let [o, a, b] = [&base, &typed, &closed].map(board_of);
        let m = merge_tracker("acme", &o, &a, &b).unwrap();
        assert_eq!(m.conflicts, 1, "{}", m.text);
        let h = heading(&m.text, "acme-1a2b");
        assert_eq!(h.state, "BLOCKED", "{}", m.text);
        assert_eq!(h.claimed_by(), Some("axel"), "{}", m.text);
        assert_eq!(h.properties.get(CLOSED), None, "{}", m.text);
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

    /// Put `line` on top of the logbook of `h`, as the tracker does at `at`.
    fn log(h: &mut IssueHeading, line: &str, at: &str) {
        let entry = crate::model::parse_log_line(&format!("- {line} {at}"));
        h.logbook.insert(0, entry);
    }

    /// Give up the claim on `h` at `at`.
    fn release(h: &mut IssueHeading, at: &str) {
        if let Some(who) = h.properties.remove(CLAIMED_BY) {
            let since = h.properties.remove(CLAIMED_AT).unwrap_or_default();
            let note = format!("Note: \"claim released: {who} held since {since}\"");
            log(h, &note, at);
        }
    }

    /// Set the state of `h` at `at`. A done state gets its stamp, and only a
    /// state somebody works in keeps the claim.
    fn set_state(h: &mut IssueHeading, state: &str, at: &str) {
        if h.state != state {
            log(h, &format!("State \"{state}\" from \"{}\"", h.state), at);
            h.state = state.to_string();
        }
        h.properties.remove(CLOSED);
        if matches!(state, "DONE" | "CANCELLED") {
            h.properties.insert(CLOSED.to_string(), at.to_string());
        }
        if !matches!(state, "STARTED" | "BLOCKED") {
            release(h, at);
        }
    }

    /// Take `h` for `who` at `at`, over from somebody else where one holds it.
    fn claim(h: &mut IssueHeading, who: &str, at: &str) {
        release(h, at);
        h.properties.insert(CLAIMED_BY.to_string(), who.to_string());
        h.properties.insert(CLAIMED_AT.to_string(), at.to_string());
        set_state(h, "STARTED", at);
    }

    /// The issue `acme-1a2b`, open and new.
    fn new_issue() -> IssueHeading {
        heading(&file(&[issue("acme-1a2b", "TODO", &[], "")]), "acme-1a2b")
    }

    /// `h` after `changes`, one after the other.
    fn after(h: &IssueHeading, changes: &[&dyn Fn(&mut IssueHeading)]) -> IssueHeading {
        let mut h = h.clone();
        for change in changes {
            change(&mut h);
        }
        h
    }

    fn board_of(h: &IssueHeading) -> String {
        format!("{HEAD}{}", h.render())
    }

    /// Merge `left` and `right` with either one as ours and pass each result
    /// and its number of clashes to `check`.
    fn both_ways(
        [base, left, right]: [&IssueHeading; 3],
        check: impl Fn(&IssueHeading, usize, &str),
    ) {
        merged_both_ways(&board_of(base), [left, right], check);
    }

    fn merged_both_ways(
        base: &str,
        [left, right]: [&IssueHeading; 2],
        check: impl Fn(&IssueHeading, usize, &str),
    ) {
        for (ours, theirs) in [(left, right), (right, left)] {
            let m = merge_tracker("acme", base, &board_of(ours), &board_of(theirs)).unwrap();
            check(&heading(&m.text, "acme-1a2b"), m.conflicts, &m.text);
        }
    }

    /// One seat gives its claim back and another holds the issue on the
    /// other side, with a claim of its own or one it took over.
    #[test]
    fn a_release_ends_only_the_claim_it_names() {
        let open = new_issue();
        let axels = after(&open, &[&|h| claim(h, "axel", "[2026-09-27 Sun 09:00]")]);
        let gave_back = after(
            &axels,
            &[&|h| set_state(h, "TODO", "[2026-09-27 Sun 11:00]")],
        );
        let brio = |h: &mut IssueHeading| claim(h, "brio", "[2026-09-27 Sun 10:00]");
        for base in [&open, &axels] {
            let held = after(base, &[&brio]);
            both_ways([base, &gave_back, &held], |h, clashes, text| {
                assert_eq!(clashes, 0, "{text}");
                assert_eq!(h.state, "STARTED", "{text}");
                assert_eq!(h.claimed_by(), Some("brio"), "{text}");
                assert_eq!(h.claimed_at(), Some("[2026-09-27 Sun 10:00]"), "{text}");
            });
        }
    }

    /// A seat gives an issue back and takes it again within the minute. The
    /// other side saw the release and not the new claim.
    #[test]
    fn a_claim_taken_again_within_the_minute_stands() {
        let at = "[2026-09-27 Sun 09:00]";
        let released = after(
            &new_issue(),
            &[&|h| claim(h, "axel", at), &|h| set_state(h, "TODO", at)],
        );
        let again = after(&released, &[&|h| claim(h, "axel", at)]);
        let noted = after(
            &released,
            &[&|h| log(h, "Note: \"seen\"", "[2026-09-27 Sun 09:30]")],
        );
        both_ways([&released, &again, &noted], |h, clashes, text| {
            assert_eq!(clashes, 0, "{text}");
            assert_eq!(h.state, "STARTED", "{text}");
            assert_eq!(h.claimed_by(), Some("axel"), "{text}");
        });
    }

    /// One seat takes a started issue over and the other side closes it. The
    /// later of the two stands and there is no clash over the claim.
    #[test]
    fn a_takeover_and_a_close_are_ordered_by_their_times() {
        let (early, late) = ("[2026-09-27 Sun 10:00]", "[2026-09-27 Sun 11:00]");
        let base = after(
            &new_issue(),
            &[&|h| claim(h, "axel", "[2026-09-27 Sun 09:00]")],
        );
        for (taken, closed, state, holder) in [
            (early, late, "DONE", None),
            (late, early, "STARTED", Some("brio")),
        ] {
            let takeover = after(&base, &[&|h| claim(h, "brio", taken)]);
            let close = after(&base, &[&|h| set_state(h, "DONE", closed)]);
            both_ways([&base, &takeover, &close], |h, clashes, text| {
                assert_eq!(clashes, 0, "{text}");
                assert_eq!(h.state, state, "{text}");
                assert_eq!(h.claimed_by(), holder, "{text}");
                assert_eq!(h.claimed_at().is_some(), holder.is_some(), "{text}");
                let stamp = h.properties.get(CLOSED).map(String::as_str);
                assert_eq!(stamp, holder.is_none().then_some(closed), "{text}");
            });
        }
    }

    /// The holder went on after somebody closed the issue elsewhere. The
    /// later state stands and so does the claim it was set under.
    #[test]
    fn a_state_that_stands_over_a_close_keeps_its_claim() {
        let base = after(
            &new_issue(),
            &[&|h| claim(h, "axel", "[2026-09-27 Sun 09:00]")],
        );
        let closed = after(
            &base,
            &[&|h| set_state(h, "DONE", "[2026-09-27 Sun 10:00]")],
        );
        let waits = after(
            &base,
            &[&|h| {
                set_state(h, "BLOCKED", "[2026-09-27 Sun 11:00]");
            }],
        );
        both_ways([&base, &closed, &waits], |h, clashes, text| {
            assert_eq!(clashes, 0, "{text}");
            assert_eq!(h.state, "BLOCKED", "{text}");
            assert_eq!(h.claimed_by(), Some("axel"), "{text}");
            assert!(!h.properties.contains_key(CLOSED), "{text}");
        });
    }

    /// Two seats that each took the issue both think they hold it.
    #[test]
    fn two_claims_on_one_issue_are_a_clash() {
        let base = new_issue();
        let axels = after(&base, &[&|h| claim(h, "axel", "[2026-09-27 Sun 09:00]")]);
        let brios = after(&base, &[&|h| claim(h, "brio", "[2026-09-27 Sun 10:00]")]);
        both_ways([&base, &axels, &brios], |h, clashes, text| {
            assert_eq!(clashes, 2, "who and since when: {text}");
            assert_eq!(h.state, "STARTED", "{text}");
            for part in ["axel", "brio", "09:00]", "10:00]"] {
                assert!(text.contains(part), "{part} is lost: {text}");
            }
        });
    }

    /// The reader keeps every drawer, also a second one of a name. Each is
    /// merged with the one at its place among those of its name.
    #[test]
    fn a_second_drawer_of_a_name_stays_and_takes_its_own_changes() {
        let drawer = |name: &str, line: &str| format!(":{name}:\n{line}\n:END:\n");
        let with = |second: &str| {
            vec![
                drawer("NOTES", "first"),
                drawer("VOTES", "[2026-09-26 Sat] alice: yes"),
                drawer("NOTES", second),
                drawer("VOTES", "[2026-09-27 Sun] bob: no"),
            ]
        };
        let base = after(&new_issue(), &[&|h| h.extra_drawers = with("second")]);
        let titled = after(&base, &[&|h| h.title = "Another title".to_string()]);
        let grown = after(&base, &[&|h| h.extra_drawers = with("second and more")]);
        let noted = after(
            &base,
            &[&|h| log(h, "Note: \"seen\"", "[2026-09-27 Sun 09:00]")],
        );
        for (right, second) in [(&noted, "second"), (&grown, "second and more")] {
            both_ways([&base, &titled, right], |h, clashes, text| {
                assert_eq!(clashes, 0, "{text}");
                assert_eq!(h.title, "Another title", "{text}");
                assert_eq!(h.extra_drawers, with(second), "{text}");
            });
        }
    }

    /// Somebody settled a clash and took its note and its entry away. The
    /// side that did not touch them does not bring them back.
    #[test]
    fn a_settled_clash_does_not_come_back() {
        let entry = |field: &str| (field.to_string(), format!("theirs' {field}"));
        let both = [entry("priority"), entry("title")];
        let note = "Note: \"merge conflict: title changed on both sides\"";
        let base = after(
            &new_issue(),
            &[&|h| {
                log(h, note, "[2026-09-26 Sat 09:00]");
                h.extra_drawers = vec![render_conflict_drawer(&both)];
            }],
        );
        let noted = after(
            &base,
            &[&|h| log(h, "Note: \"seen\"", "[2026-09-27 Sun 09:00]")],
        );
        for left in [&both[..0], &both[..1]] {
            let settled = after(
                &base,
                &[&|h| {
                    h.logbook.clear();
                    h.extra_drawers = match left {
                        [] => Vec::new(),
                        _ => vec![render_conflict_drawer(left)],
                    };
                }],
            );
            both_ways([&base, &settled, &noted], |h, clashes, text| {
                assert_eq!(clashes, 0, "{text}");
                assert_eq!(h.logbook.len(), 1, "{text}");
                assert_eq!(on_record(h, "title"), None, "{text}");
                assert_eq!(h.extra_drawers, settled.extra_drawers, "{text}");
            });
        }
    }

    /// A tag that Org cannot hold on the headline is in a list that its
    /// readers cut at a comma or a colon, and such a tag can hold a space.
    #[test]
    fn tags_of_both_sides_read_back_as_tags() {
        let tagged = |list: &str| {
            after(
                &new_issue(),
                &[&|h| {
                    let key = crate::props::TAGS.to_string();
                    h.properties.insert(key, list.to_string());
                }],
            )
        };
        let base = tagged("needs-review,old-one");
        let left = tagged("needs-review,old-one,area/io");
        let right = tagged("needs-review, on hold: needs-docs");
        both_ways([&base, &left, &right], |h, clashes, text| {
            assert_eq!(clashes, 0, "{text}");
            let mut tags = h.tags();
            tags.sort();
            let expected = ["area/io", "needs-docs", "needs-review", "on hold"];
            assert_eq!(tags, expected, "{text}");
        });
    }

    /// `h` with `blockers` in its list.
    fn blocked(h: &IssueHeading, blockers: &str) -> IssueHeading {
        after(
            h,
            &[&|h| {
                let key = crate::props::BLOCKED_BY.to_string();
                h.properties.insert(key, blockers.to_string());
            }],
        )
    }

    /// One blocker has one weight. Two sides that weighed it differently
    /// disagree, and the issue says so.
    #[test]
    fn two_weights_of_one_blocker_are_a_clash() {
        let base = blocked(&new_issue(), "acme-1 acme-2");
        let left = blocked(&base, "acme-1*2 acme-2 acme-3");
        let right = blocked(&base, "acme-1*3 acme-2 acme-4");
        both_ways([&base, &left, &right], |h, clashes, text| {
            assert_eq!(clashes, 1, "{text}");
            let blockers = h.properties[crate::props::BLOCKED_BY].as_str();
            let (kept, lost) = match on_record(h, "blocker acme-1").as_deref() {
                Some("acme-1*3") => ("acme-1*2 acme-2 acme-3 acme-4", "3"),
                Some("acme-1*2") => ("acme-1*3 acme-2 acme-4 acme-3", "2"),
                other => panic!("{other:?}: {text}"),
            };
            assert_eq!(blockers, kept, "without the weight {lost}: {text}");
        });
    }

    /// A weight that one side set stands, also where the other side added a
    /// blocker or named the same new one without a weight.
    #[test]
    fn a_weight_that_one_side_set_stands() {
        for (base, left, right, expected) in [
            ("acme-1", "acme-1*2", "acme-1 acme-2", "acme-1*2 acme-2"),
            ("acme-1*2", "acme-1", "acme-1*2 acme-2", "acme-1 acme-2"),
            (
                "acme-1",
                "acme-1 acme-2*3",
                "acme-1 acme-2",
                "acme-1 acme-2*3",
            ),
        ] {
            let sides = [base, left, right].map(|list| blocked(&new_issue(), list));
            both_ways(sides.each_ref(), |h, clashes, text| {
                assert_eq!(clashes, 0, "{text}");
                let blockers = h.properties[crate::props::BLOCKED_BY].as_str();
                assert_eq!(blockers, expected, "{text}");
            });
        }
    }

    /// One side drops a blocker and the other weighs it anew.
    #[test]
    fn a_blocker_dropped_here_and_weighed_there_is_a_clash() {
        let base = blocked(&new_issue(), "acme-1 acme-2");
        let dropped = blocked(&base, "acme-2");
        let weighed = blocked(&base, "acme-1*3 acme-2");
        both_ways([&base, &dropped, &weighed], |h, clashes, text| {
            assert_eq!(clashes, 1, "{text}");
            let blockers = h.properties[crate::props::BLOCKED_BY].as_str();
            let lost = on_record(h, "blocker acme-1").unwrap();
            let expected = [("acme-2", "acme-1*3"), ("acme-1*3 acme-2", "")];
            assert!(expected.contains(&(blockers, lost.as_str())), "{text}");
        });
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

    /// Theirs' text above the first heading has no heading to be recorded on.
    #[test]
    fn two_changes_above_the_first_heading_are_an_error() {
        let base = file(&[issue("acme-1a2b", "TODO", &[], "")]);
        let tagged = |tags: &str| format!("#+FILETAGS: {tags}\n{base}");
        let one = merge_tracker("acme", &base, &base, &tagged(":work:")).unwrap();
        assert_eq!(one.conflicts, 0);
        assert!(one.text.contains("#+FILETAGS: :work:"), "{}", one.text);
        let both = merge_tracker("acme", &base, &tagged(":home:"), &tagged(":work:"));
        let error = both.unwrap_err().to_string();
        assert!(error.contains("above the first heading"), "{error}");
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

    /// A voter moves a ballot to another revision on the day it was cast. The
    /// other side leaves it alone, or has a ballot of somebody else to add.
    #[test]
    fn a_ballot_moved_on_the_day_it_was_cast_counts_once() {
        let cast = "[rev=r1] [2026-09-27 Sun] alice: ship";
        let moved = "[rev=r2] [2026-09-27 Sun] alice: ship";
        let bobs = "[2026-09-27 Sun] bob: hold";
        let cases: [(&[&str], &[&str]); 2] = [(&[cast], &[moved]), (&[cast, bobs], &[bobs, moved])];
        for (other, expected) in cases {
            for (ours, theirs) in [(&[moved][..], other), (other, &[moved][..])] {
                let m = merge_tracker("acme", &board(&[cast]), &board(ours), &board(theirs));
                let m = m.unwrap();
                assert_eq!(m.conflicts, 0, "{}", m.text);
                let kept = board_votes(&m.text);
                let mut lines: Vec<&str> = kept.lines().filter(|l| !l.starts_with(':')).collect();
                lines.sort_unstable();
                assert_eq!(lines, expected, "{}", m.text);
            }
        }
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
