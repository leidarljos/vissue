//! Coalesce inotify and generation polls into one catalog rebuild.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use crate::error::Result;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::mpsc;
use vissue_control::rpc::{Notification, VaultChanged};
use vissue_core::catalog::load_recs;
use vissue_core::config::Layout;
use vissue_core::events;
use vissue_core::store::list_projects;

use super::catalog::{Catalog, load_project_recs, project_from_path};
use super::owner::OwnerState;

/// Quiet time after the last signal before one rebuild takes them all.
///
/// It must outlast the longest gap between the events of one save, or that save is read twice.
/// It is also the delay every change waits before clients hear of it.
/// A change only the poll sees reaches clients after `GEN_POLL_MS` + the slowest tick + this + the slowest rebuild.
/// That has to stay under one second, how long a user waits without losing their train of thought (Nielsen, Usability Engineering, 1993, ch. 5).
/// So: longest gap < `COALESCE_MS` <= 1000 - `GEN_POLL_MS` - slowest tick - slowest rebuild.
/// Over six runs per platform on the 173-project tracker, as median, p95 and max in ms (`scripts/bench/watch_timing.md`):
/// the longest gap of one save was 0.23, 2.08 and 3.75 on Linux and 0.01, 0.03 and 109.69 on the macOS runner,
/// a full rebuild 23.417, 28.069 and 41.573 on Linux and 47.271, 64.091 and 132.728 on macOS,
/// and a tick as under `GEN_POLL_MS`, at most 8.356 on Linux and 50.190 on macOS.
/// That bounds it to 3.75 < it <= 700.071 ms on Linux and 109.69 < it <= 567.082 ms on macOS.
/// The data fixes only that range: the macOS floor is one save, so six runs do not bound the tail.
/// So 200 is a measured budget, not a derived value, checked against `scripts/bench/data/watch_timing/` and `scripts/bench/data/rebuild_timing/`.
/// It is 53.33 times the longest gap on Linux, but only 1.82 times the longest on macOS.
const COALESCE_MS: u64 = 200;
/// Upper bound on how long a continuous event stream can postpone one rebuild.
///
/// The quiet window alone never fires while events keep arriving inside
/// [`COALESCE_MS`]. A save storm would then leave every other client on the
/// catalog from before the storm. One second is the same wait budget named
/// above, so a storm still publishes about once a second.
const COALESCE_CAP_MS: u64 = 1000;
/// Interval of the generation and mtime poll, the path for changes the file watcher misses.
///
/// It must outlast the slowest tick, or ticks are skipped, and keep the slowest wait under the one second named at `COALESCE_MS`:
/// slowest tick < `GEN_POLL_MS` <= 1000 - `COALESCE_MS` - slowest tick - slowest rebuild.
/// A tick over 173 projects took 1.149, 1.571 and 8.356 ms (median, p95, max) on Linux and 7.533, 13.875 and 50.190 ms on the macOS runner.
/// That bounds it to 8.356 < it <= 750.071 ms on Linux and 50.190 < it <= 617.082 ms on macOS.
/// Inside that it trades idle cost against the wait of a change only the poll sees, and no standard sets the idle cost.
/// So 250 is a measured budget, not a derived value, checked against the same runs (`scripts/bench/watch_timing.md`).
/// At 250 ms the median tick costs 0.46% of a core on Linux and 3.01% on macOS.
/// The slowest wait is then 499.929 ms on Linux and 632.918 ms on macOS, 500.071 and 367.082 ms under the second.
const GEN_POLL_MS: u64 = 250;
/// Maximum number of new events inspected when narrowing a generation bump to
/// dirty projects; bursts above this cap fall back to a full reload.
const EVENT_READ_LIMIT: usize = 256;

struct Pending {
    first_signal: Instant,
    last_signal: Instant,
    full: bool,
    dirty: HashSet<String>,
}

impl Pending {
    fn mark(&mut self, full: bool, dirty: HashSet<String>) {
        self.last_signal = Instant::now();
        self.full |= full;
        self.dirty.extend(dirty);
    }

    fn delay(&self, now: Instant) -> Duration {
        coalesce_delay(self.first_signal, self.last_signal, now)
    }
}

/// Time until the next rebuild. Quiet time after the latest event, but never
/// later than `COALESCE_CAP_MS` after the first event of this batch.
fn coalesce_delay(first: Instant, last: Instant, now: Instant) -> Duration {
    let quiet =
        Duration::from_millis(COALESCE_MS).saturating_sub(now.saturating_duration_since(last));
    let cap =
        Duration::from_millis(COALESCE_CAP_MS).saturating_sub(now.saturating_duration_since(first));
    quiet.min(cap)
}

/// Editor swap files and atomic-write temps are not tracker changes.
/// `.vault-events.gen` and `.vault-events.jsonl` are the generation log.
fn event_name_is_noise(name: &str) -> bool {
    if name == ".vault-events.gen" || name == ".vault-events.jsonl" {
        return false;
    }
    name.starts_with('.')
        || name.starts_with('#')
        || name.ends_with('~')
        || name.ends_with(".swp")
        || name.ends_with(".swx")
        || name.contains(".tmp.")
}

pub async fn run(state: Arc<OwnerState>) -> Result<()> {
    let projects_dir = state.layout.projects_dir();
    std::fs::create_dir_all(&projects_dir)?;

    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut watcher = RecommendedWatcher::new(
        move |res: notify::Result<Event>| {
            let _ = tx.send(res);
        },
        notify::Config::default(),
    )?;
    watcher.watch(&projects_dir, RecursiveMode::Recursive)?;

    let mut last_gen = events::generation(&state.layout);
    let mut last_event_seq = last_gen;
    let mut last_mtimes = collect_mtimes(&state.layout);
    let mut published = state.snapshot().revision;
    let mut pending: Option<Pending> = None;
    let mut poll = tokio::time::interval(Duration::from_millis(GEN_POLL_MS));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        let wait = pending.as_ref().map(|p| p.delay(Instant::now()));
        tokio::select! {
            ev = rx.recv() => {
                let Some(ev) = ev else {
                    return Ok(());
                };
                if let Ok(event) = ev {
                    let mut dirty = HashSet::new();
                    let mut full = false;
                    classify_event(&state.layout, &event, &mut dirty, &mut full);
                    // An event that named nothing schedules nothing. `rebuild`
                    // reads an empty dirty set as "reload everything", so
                    // queueing a job here regardless would turn any stray
                    // event into a full reload and a broadcast to every client.
                    if full || !dirty.is_empty() {
                        note_pending(&mut pending, full, dirty);
                    }
                }
            }
            _ = poll.tick() => {
                let generation = events::generation(&state.layout);
                let mtimes = collect_mtimes(&state.layout);
                let mut dirty = HashSet::new();
                let mut full = false;
                if generation != last_gen {
                    last_gen = generation;
                    if let Some((ev_projects, _)) =
                        dirty_projects_from_events(&state.layout, last_event_seq, generation)
                    {
                        dirty.extend(ev_projects);
                    } else {
                        full = true;
                    }
                }
                if mtimes != last_mtimes {
                    let (mtime_dirty, structural) = diff_mtimes(&last_mtimes, &mtimes);
                    dirty.extend(mtime_dirty);
                    if structural {
                        full = true;
                    }
                    last_mtimes = mtimes;
                }
                if full || !dirty.is_empty() {
                    note_pending(&mut pending, full, dirty);
                }
            }
            _ = sleep_optional(wait) => {
                if let Some(job) = pending.take() {
                    rebuild(
                        Arc::clone(&state),
                        job.dirty,
                        job.full,
                        &mut published,
                        &mut last_event_seq,
                        &mut last_mtimes,
                    )
                    .await;
                    last_gen = events::generation(&state.layout).max(last_event_seq);
                }
            }
        }
    }
}

async fn sleep_optional(wait: Option<Duration>) {
    match wait {
        Some(d) => tokio::time::sleep(d).await,
        None => std::future::pending::<()>().await,
    }
}

fn note_pending(pending: &mut Option<Pending>, full: bool, dirty: HashSet<String>) {
    let slot = pending.get_or_insert_with(|| {
        let now = Instant::now();
        Pending {
            first_signal: now,
            last_signal: now,
            full: false,
            dirty: HashSet::new(),
        }
    });
    slot.mark(full, dirty);
}

fn classify_event(layout: &Layout, event: &Event, dirty: &mut HashSet<String>, full: &mut bool) {
    // Reading is not changing. The generation poll opens the projects
    // directory every tick, and inotify reports that open against the very
    // tree being watched, so counting it as signal makes the watcher feed
    // itself: poll, rebuild, broadcast, poll again.
    if matches!(event.kind, EventKind::Access(_)) {
        return;
    }
    for path in &event.paths {
        if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
            if event_name_is_noise(name) {
                continue;
            }
            if name.starts_with(".vault-events") {
                *full = true;
                continue;
            }
            if name == "issues.org" {
                if let Some(project) = project_from_path(layout, path) {
                    dirty.insert(project);
                } else {
                    *full = true;
                }
                continue;
            }
        }
        if matches!(event.kind, EventKind::Create(_) | EventKind::Remove(_)) {
            *full = true;
        }
        if let Some(project) = project_from_path(layout, path) {
            dirty.insert(project);
        }
    }
}

fn collect_mtimes(layout: &Layout) -> HashMap<String, Option<SystemTime>> {
    let mut out = HashMap::new();
    let Ok(projects) = list_projects(layout) else {
        return out;
    };
    for project in projects {
        let path = layout.project_issues_path(&project);
        let stamp = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
        out.insert(project, stamp);
    }
    out
}

fn diff_mtimes(
    prev: &HashMap<String, Option<SystemTime>>,
    curr: &HashMap<String, Option<SystemTime>>,
) -> (HashSet<String>, bool) {
    let mut dirty = HashSet::new();
    for (project, stamp) in curr {
        if prev.get(project) != Some(stamp) {
            dirty.insert(project.clone());
        }
    }
    for project in prev.keys() {
        if !curr.contains_key(project) {
            dirty.insert(project.clone());
        }
    }
    let structural = curr.len() != prev.len() || curr.keys().any(|k| !prev.contains_key(k));
    (dirty, structural)
}

/// Narrow a generation bump to dirty project names using `.vault-events.jsonl`.
///
/// Returns `None` (forcing a full reload) if no new events were logged, the
/// read hit [`EVENT_READ_LIMIT`], a debounced write advanced `.vault-events.gen`
/// beyond the last logged sequence, or any event lacks a project name.
fn dirty_projects_from_events(
    layout: &Layout,
    last_event_seq: u64,
    current_gen: u64,
) -> Option<(HashSet<String>, u64)> {
    if current_gen <= last_event_seq {
        return None;
    }
    let evs = events::since_in(
        &events::events_dir(layout),
        last_event_seq,
        EVENT_READ_LIMIT,
    )
    .ok()?;
    if evs.is_empty() || evs.len() >= EVENT_READ_LIMIT {
        return None;
    }
    let max_seq = evs.last().map_or(last_event_seq, |e| e.seq);
    if max_seq < current_gen {
        return None;
    }
    let mut projects = HashSet::new();
    for ev in &evs {
        let project = ev.project.as_deref().filter(|p| !p.is_empty())?;
        projects.insert(project.to_string());
    }
    Some((projects, max_seq))
}

/// Reload what `dirty` and `full` name and broadcast what changed.
///
/// An event is not proof of a change: macOS can deliver writes made just
/// before the watch began, and a touch moves only the mtime. So a project
/// whose recs the catalog already holds is left out, and a reload that
/// changes nothing broadcasts nothing. The comparison is on parsed issues,
/// not bytes: new bytes that parse the same are no change, and issues that
/// only moved lines are one, since each carries its line span. That
/// comparison needs the catalog to
/// be what this loop last broadcast (`published`): a write through the
/// server refreshes it without a broadcast, and the rebuild its events cause
/// here is how other clients hear of that write.
async fn rebuild(
    state: Arc<OwnerState>,
    dirty: HashSet<String>,
    full: bool,
    published: &mut u64,
    last_event_seq: &mut u64,
    last_mtimes: &mut HashMap<String, Option<SystemTime>>,
) {
    let Ok(permit) = state.reload_sem.acquire().await else {
        return;
    };
    let state_bg = Arc::clone(&state);
    let seq = *last_event_seq;
    let mtimes = last_mtimes.clone();
    let published_at = *published;
    let joined = tokio::task::spawn_blocking(move || -> Result<RebuildDone> {
        let snap_rev = state_bg.snapshot().revision;
        let snap_gen = events::generation(&state_bg.layout);
        let cached = observe(&state_bg.layout, dirty.clone(), full, seq, &mtimes)?;
        let _gate = state_bg.publish.lock().unwrap_or_else(|p| p.into_inner());
        let live_rev = state_bg.snapshot().revision;
        let live_gen = events::generation(&state_bg.layout);
        let observed = select_fresh(live_rev, snap_rev, live_gen, snap_gen, cached, || {
            observe(&state_bg.layout, dirty, full, seq, &mtimes)
        })?;
        Ok(finish_reload(&state_bg, observed, published_at))
    })
    .await;
    drop(permit);
    let Ok(Ok(done)) = joined else {
        return;
    };
    *last_event_seq = done.event_seq;
    *last_mtimes = done.mtimes;
    if let Some(note) = done.note {
        if let Notification::VaultChanged(ref changed) = note {
            *published = changed.revision;
        }
        state.bus.broadcast(&note);
    }
}

/// A snapshot taken before the publish lock is stale once the catalog or the
/// generation has moved. The caller re-reads under the lock in that case.
fn select_fresh<T, E>(
    live_rev: u64,
    snap_rev: u64,
    live_gen: u64,
    snap_gen: u64,
    cached: T,
    reread: impl FnOnce() -> std::result::Result<T, E>,
) -> std::result::Result<T, E> {
    if live_rev == snap_rev && live_gen == snap_gen {
        Ok(cached)
    } else {
        reread()
    }
}

struct Observation {
    next_event_seq: u64,
    mtimes: HashMap<String, Option<SystemTime>>,
    generation: u64,
    projects: Vec<String>,
    reload: Reload,
}

fn observe(
    layout: &Layout,
    mut dirty: HashSet<String>,
    full: bool,
    last_event_seq: u64,
    last_mtimes: &HashMap<String, Option<SystemTime>>,
) -> Result<Observation> {
    let generation = events::generation(layout);
    let mtimes = collect_mtimes(layout);
    let (mtime_dirty, _) = diff_mtimes(last_mtimes, &mtimes);
    dirty.extend(mtime_dirty);
    let (do_full, next_event_seq) = if generation > last_event_seq {
        if let Some((ev_projects, max_seq)) =
            dirty_projects_from_events(layout, last_event_seq, generation)
        {
            dirty.extend(ev_projects);
            (dirty.is_empty(), max_seq)
        } else {
            (true, generation)
        }
    } else {
        (full || dirty.is_empty(), last_event_seq)
    };
    let mut dirty_vec: Vec<String> = dirty.into_iter().collect();
    dirty_vec.sort();
    let projects = list_projects(layout).unwrap_or_default();
    let reload = if do_full {
        Reload::Full {
            recs: load_recs(layout)?,
        }
    } else {
        let mut parts = Vec::new();
        for project in &dirty_vec {
            let recs = load_project_recs(layout, project)?;
            let listed = layout.project_issues_path(project).exists();
            parts.push((project.clone(), recs, listed));
        }
        Reload::Partial(parts)
    };
    Ok(Observation {
        next_event_seq,
        mtimes,
        generation,
        projects,
        reload,
    })
}

struct RebuildDone {
    event_seq: u64,
    mtimes: HashMap<String, Option<SystemTime>>,
    note: Option<Notification>,
}

fn finish_reload(state: &OwnerState, observed: Observation, published: u64) -> RebuildDone {
    let note = {
        let mut guard = state.catalog.write().unwrap_or_else(|p| p.into_inner());
        match observed.reload {
            Reload::Full { recs } => {
                let dirty = guard.changed_against(&observed.projects, &recs);
                if dirty.is_empty() {
                    if observed.generation > guard.generation {
                        Arc::make_mut(&mut *guard).generation = observed.generation;
                    }
                    note_if_unpublished(&mut *guard, published)
                } else {
                    let ids = Some(
                        recs.iter()
                            .filter(|rec| dirty.iter().any(|project| project == &rec.project))
                            .map(|rec| rec.heading.id.clone())
                            .collect(),
                    );
                    Arc::make_mut(&mut *guard).install_full(
                        observed.generation,
                        observed.projects,
                        recs,
                        dirty,
                        ids,
                    );
                    Some(take_vault_note(&mut *guard))
                }
            }
            Reload::Partial(parts) => {
                let parts: Vec<_> = parts
                    .into_iter()
                    .filter(|(project, fresh, listed)| !guard.holds(project, *listed, fresh.iter()))
                    .collect();
                if parts.is_empty() {
                    if observed.generation > guard.generation {
                        Arc::make_mut(&mut *guard).generation = observed.generation;
                    }
                    note_if_unpublished(&mut *guard, published)
                } else {
                    Arc::make_mut(&mut *guard).install_projects(observed.generation, parts);
                    Some(take_vault_note(&mut *guard))
                }
            }
        }
    };
    RebuildDone {
        event_seq: observed.next_event_seq,
        mtimes: observed.mtimes,
        note,
    }
}

fn note_if_unpublished(guard: &mut Arc<Catalog>, published: u64) -> Option<Notification> {
    (guard.revision != published).then(|| take_vault_note(guard))
}

fn take_vault_note(guard: &mut Arc<Catalog>) -> Notification {
    let note = vault_note(guard);
    Arc::make_mut(guard).mark_published();
    note
}

fn vault_note(guard: &Catalog) -> Notification {
    Notification::VaultChanged(VaultChanged {
        generation: guard.generation,
        revision: guard.revision,
        projects: guard.dirty_projects.clone(),
        ids: guard.dirty_ids.clone(),
    })
}

enum Reload {
    Full {
        recs: Vec<vissue_core::views::IssueRec>,
    },
    Partial(Vec<(String, Vec<vissue_core::views::IssueRec>, bool)>),
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn issues_org_marks_the_project() {
        let layout = Layout::new("/tmp/tracker", "Software");
        let event = Event {
            kind: EventKind::Modify(notify::event::ModifyKind::Data(
                notify::event::DataChange::Any,
            )),
            paths: vec![PathBuf::from("/tmp/tracker/Software/atlas/issues.org")],
            attrs: notify::event::EventAttributes::new(),
        };
        let mut dirty = HashSet::new();
        let mut full = false;
        classify_event(&layout, &event, &mut dirty, &mut full);
        assert!(dirty.contains("atlas"));
        assert!(!full);
    }

    /// Opening a file is not editing it.
    ///
    /// The generation poll opens the projects directory on every tick, and
    /// inotify reports that open against the watched tree. Classified as a
    /// change it schedules a rebuild, whose own reads raise the next event:
    /// an idle tracker then reloads and broadcasts about four times a second
    /// forever.
    #[test]
    fn a_read_is_not_a_change() {
        let layout = Layout::new("/tmp/tracker", "Software");
        for path in [
            "/tmp/tracker/Software",
            "/tmp/tracker/Software/atlas/issues.org",
            "/tmp/tracker/Software/.vault-events.gen",
        ] {
            let event = Event {
                kind: EventKind::Access(notify::event::AccessKind::Open(
                    notify::event::AccessMode::Any,
                )),
                paths: vec![PathBuf::from(path)],
                attrs: notify::event::EventAttributes::new(),
            };
            let mut dirty = HashSet::new();
            let mut full = false;
            classify_event(&layout, &event, &mut dirty, &mut full);
            assert!(dirty.is_empty(), "{path} marked {dirty:?} dirty on a read");
            assert!(!full, "{path} forced a full reload on a read");
        }
    }

    /// An event about the watched root names no project and changes nothing.
    ///
    /// `rebuild` reads an empty dirty set as "reload everything", so the loop
    /// only queues work when classification actually marked something.
    #[test]
    fn an_event_on_the_root_marks_nothing() {
        let layout = Layout::new("/tmp/tracker", "Software");
        let event = Event {
            kind: EventKind::Modify(notify::event::ModifyKind::Metadata(
                notify::event::MetadataKind::Any,
            )),
            paths: vec![PathBuf::from("/tmp/tracker/Software")],
            attrs: notify::event::EventAttributes::new(),
        };
        let mut dirty = HashSet::new();
        let mut full = false;
        classify_event(&layout, &event, &mut dirty, &mut full);
        assert!(dirty.is_empty(), "{dirty:?}");
        assert!(!full);
    }

    #[test]
    fn gen_file_forces_full() {
        let layout = Layout::new("/tmp/tracker", "Software");
        let event = Event {
            kind: EventKind::Modify(notify::event::ModifyKind::Data(
                notify::event::DataChange::Any,
            )),
            paths: vec![PathBuf::from("/tmp/tracker/Software/.vault-events.gen")],
            attrs: notify::event::EventAttributes::new(),
        };
        let mut dirty = HashSet::new();
        let mut full = false;
        classify_event(&layout, &event, &mut dirty, &mut full);
        assert!(full);
    }

    #[test]
    fn atomic_write_temps_are_not_a_reload() {
        let layout = Layout::new("/tmp/tracker", "Software");
        for path in [
            "/tmp/tracker/Software/atlas/.issues.org.tmp.12-1",
            "/tmp/tracker/Software/atlas/issues.org~",
            "/tmp/tracker/Software/atlas/.#issues.org",
            "/tmp/tracker/Software/.vault-events.gen.tmp.4-9",
        ] {
            let event = Event {
                kind: EventKind::Create(notify::event::CreateKind::File),
                paths: vec![PathBuf::from(path)],
                attrs: notify::event::EventAttributes::new(),
            };
            let mut dirty = HashSet::new();
            let mut full = false;
            classify_event(&layout, &event, &mut dirty, &mut full);
            assert!(dirty.is_empty(), "{path} -> {dirty:?}");
            assert!(!full, "{path}");
        }
    }

    #[test]
    fn a_storm_cannot_postpone_the_rebuild_forever() {
        let first = Instant::now();
        let quiet = coalesce_delay(first, first, first);
        assert_eq!(quiet, Duration::from_millis(COALESCE_MS));
        let last = first + Duration::from_millis(950);
        let now = last + Duration::from_millis(50);
        assert_eq!(
            coalesce_delay(first, last, now),
            Duration::ZERO,
            "the cap is 1000ms after the first event, even when the quiet window has not elapsed"
        );
        let early = first + Duration::from_millis(100);
        let delay = coalesce_delay(first, early, early);
        assert_eq!(delay, Duration::from_millis(COALESCE_MS));
    }

    #[test]
    fn a_moved_catalog_discards_the_cached_reload() {
        let fresh = select_fresh(2, 1, 5, 4, "stale", || Ok::<_, ()>("fresh")).unwrap();
        assert_eq!(fresh, "fresh");
        let cached = select_fresh(4, 4, 9, 9, "cached", || Ok::<_, ()>("nope")).unwrap();
        assert_eq!(cached, "cached");
        let gen_moved = select_fresh(4, 4, 10, 9, "stale", || Ok::<_, ()>("reread")).unwrap();
        assert_eq!(gen_moved, "reread");
    }
}
