//! The on-disk store: one `issues.org` per project, or one append-only file
//! per issue after `migrate-ledger`.

use anyhow::{Context, anyhow};

use crate::error::Result;
use fs2::FileExt;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use xxhash_rust::xxh3::xxh3_64_with_seed;

use crate::config::Layout;
use crate::model::{IssueHeading, LogEntry, TODO_HEADER, parse_log_line, today_inactive_bracket};
use crate::org::{
    OrgScan, TagSettings, ensure_org_preamble, is_headline, is_issue_headline, is_planning_line,
    is_top_level_headline, opens_a_drawer, parse_headline_bits, parse_planning_line,
    property_key_and_append, split_statistics_cookies, tag_settings_from_preamble,
    todo_settings_from_iter,
};

/// Process-local mutex per path, so concurrent async handlers in one process
/// serialize even where an advisory file lock would not (same process, many
/// descriptors).
static PROCESS_LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
static WRITE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

const ID_ALPHABET: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";

/// The issues lock of one path, held alone, and its turn lock.
///
/// The turn lock is taken first and held until the issues lock is let go.
/// A reader passes through the turn lock before it asks for the shared issues
/// lock, so a reader that arrives while a writer waits queues behind that
/// writer, and readers that keep coming cannot hold the issues lock forever.
struct CrossProcessLock {
    file: fs::File,
    turn: fs::File,
}

impl CrossProcessLock {
    fn acquire(path: &Path) -> Result<Self> {
        let turn_path = issues_turn_path(path);
        let turn = open_lock_file(&turn_path)?;
        lock_retrying(&turn_path, || turn.lock_exclusive())?;
        #[cfg(test)]
        hooks::run(hooks::At::WriterTurn);
        let lock_path = issues_lock_path(path);
        let file = open_lock_file(&lock_path)?;
        lock_retrying(&lock_path, || file.lock_exclusive())?;
        Ok(Self { file, turn })
    }
}

impl Drop for CrossProcessLock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.file);
        let _ = fs2::FileExt::unlock(&self.turn);
    }
}

/// Open the lock file at `lock_path` for a writer, creating it and its
/// directory.
fn open_lock_file(lock_path: &Path) -> Result<fs::File> {
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create lock parent {}", parent.display()))?;
    }
    fs::OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(lock_path)
        .with_context(|| format!("open lock {}", lock_path.display()))
        .map_err(crate::error::Error::from)
}

/// Run `lock` until it takes the lock, again when a signal interrupts the
/// wait.
fn lock_retrying(lock_path: &Path, lock: impl Fn() -> std::io::Result<()>) -> Result<()> {
    loop {
        match lock() {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("lock {}", lock_path.display()))
                    .map_err(crate::error::Error::from);
            }
        }
    }
}

/// Write `bytes` and flush them to the device, so the caller may rename the
/// file knowing the contents are durable.
pub(crate) fn write_synced(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut file = fs::File::create(path)?;
    let (head, tail) = bytes.split_at(bytes.len() / 2);
    file.write_all(head)?;
    #[cfg(test)]
    hooks::run(hooks::At::MidWrite);
    file.write_all(tail)?;
    file.sync_all()
}

/// Best-effort fsync of the parent directory of `path`, so a rename or hard
/// link that published `path` is durable against a power loss.
#[cfg(unix)]
fn sync_parent_dir(path: &Path) {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if let Ok(dir) = fs::File::open(parent) {
        let _ = dir.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_parent_dir(_path: &Path) {}

/// Replace `path` with `body` through a flushed temporary and a rename.
///
/// For generated output a reader shares, which is a mirror: a plain write
/// truncates first, so a reader mid-pull, or a crash, sees a half file where
/// a whole one was.
///
/// # Errors
///
/// Returns an error if the parent directory cannot be created, the temporary
/// cannot be written, or the rename cannot publish it.
pub fn replace_file_atomically(path: &Path, body: &str) -> Result<()> {
    let tmp = temp_beside(path)?;
    if let Err(e) = write_synced(&tmp, body.as_bytes()) {
        let _ = fs::remove_file(&tmp);
        return Err(e)
            .with_context(|| format!("write temp {}", tmp.display()))
            .map_err(crate::error::Error::from);
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e)
            .with_context(|| format!("rename {} -> {}", tmp.display(), path.display()))
            .map_err(crate::error::Error::from);
    }
    sync_parent_dir(path);
    Ok(())
}

/// A temporary path in the directory of `path`, which this creates. Its name
/// starts with a dot and ends in a number, so no reader takes it for an org
/// file or a sealed chunk.
fn temp_beside(path: &Path) -> Result<PathBuf> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    fs::create_dir_all(&parent).with_context(|| format!("create {}", parent.display()))?;
    let seq = WRITE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let base = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("output");
    Ok(parent.join(format!(".{}.tmp.{}-{}", base, std::process::id(), seq)))
}

/// Create `path` with `bytes` through a flushed temporary and a hard link.
///
/// A reader sees no file or the whole file, never the empty or partial one a
/// create and a write leave between them. Like `create_new`, this fails when
/// `path` exists.
///
/// # Errors
///
/// Returns an error if the directory cannot be created, the temporary cannot
/// be written, or `path` exists or cannot be linked.
pub(crate) fn create_file_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = temp_beside(path)?;
    if let Err(e) = write_synced(&tmp, bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(e)
            .with_context(|| format!("write temp {}", tmp.display()))
            .map_err(crate::error::Error::from);
    }
    let linked = fs::hard_link(&tmp, path);
    let _ = fs::remove_file(&tmp);
    linked
        .with_context(|| format!("create {}", path.display()))
        .map_err(crate::error::Error::from)?;
    sync_parent_dir(path);
    Ok(())
}

/// Run `f` under a shared lock on the issues lock of `path`.
///
/// [`with_issues_lock`] holds that lock alone for a whole write, such as a
/// seal or an unseal that moves an issue between its org file and its sealed
/// chunks, so `f` reads before or after the write and never during it.
/// Readers share the lock. Before it asks for the lock, a read takes and lets
/// go the turn lock a writer holds while it waits, so a read that arrives
/// after a waiting writer runs after that writer. A read never creates either
/// lock file: when the issues lock is missing or cannot be opened, `f` runs
/// unlocked, and a missing turn lock is passed.
///
/// Do not call this while this thread holds [`with_issues_lock`] on the same
/// path, since the read waits for that one.
///
/// # Errors
///
/// Returns an error if a lock cannot be taken, or if `f` itself fails.
pub(crate) fn with_issues_read_lock<R, F>(path: &Path, f: F) -> Result<R>
where
    F: FnOnce() -> Result<R>,
{
    let lock_path = issues_lock_path(path);
    let Ok(file) = fs::File::open(&lock_path) else {
        return f();
    };
    pass_turn(path)?;
    lock_retrying(&lock_path, || file.lock_shared())?;
    #[cfg(test)]
    hooks::run(hooks::At::ReaderLocked);
    let out = f();
    let _ = fs2::FileExt::unlock(&file);
    out
}

/// Take the turn lock of `path` and let it go at once. A writer holds it from
/// before it asks for the issues lock until it lets that go, so this waits
/// out every writer already waiting.
fn pass_turn(path: &Path) -> Result<()> {
    let turn_path = issues_turn_path(path);
    let Ok(turn) = fs::File::open(&turn_path) else {
        return Ok(());
    };
    lock_retrying(&turn_path, || turn.lock_exclusive())?;
    let _ = fs2::FileExt::unlock(&turn);
    Ok(())
}

/// [`with_issues_read_lock`] on the project `id` names, or `f` unlocked when
/// `layout` has no such project.
///
/// A writer of `id` must also hold the issues lock of [`named_issues_path`],
/// since an id refiled elsewhere lives in another project's file.
/// [`with_id_locks`] takes both.
///
/// # Errors
///
/// Returns an error if the projects cannot be listed, the lock cannot be
/// taken, or `f` itself fails.
pub(crate) fn with_id_read_lock<R, F>(layout: &Layout, id: &str, f: F) -> Result<R>
where
    F: FnOnce() -> Result<R>,
{
    match named_issues_path(layout, id)? {
        Some(path) => with_issues_read_lock(&path, f),
        None => f(),
    }
}

/// [`with_issues_locks`] on `paths` and on the issues file of the project
/// `id` names, whose lock a show of `id` shares.
///
/// A writer of `id` holds this, not only the lock of the file `id` lives in.
/// After a refile that file belongs to another project, and a show of `id`
/// could read it while the writer is part way through.
///
/// # Errors
///
/// Returns an error if the projects cannot be listed or a lock cannot be
/// taken, or whatever `f` returns.
pub(crate) fn with_id_locks<R>(
    layout: &Layout,
    id: &str,
    paths: &[&Path],
    f: impl FnOnce() -> Result<R>,
) -> Result<R> {
    let named = named_issues_path(layout, id)?;
    let mut all = paths.to_vec();
    all.extend(named.as_deref());
    with_issues_locks(&all, f)
}

/// [`with_issues_locks`] on the issues file of every project in `layout`,
/// with those projects passed to `f`.
///
/// A write that reads more than one project takes this before its first read
/// and lets go after its last write. A write of one id takes the lock of the
/// project the id names, which need not be a file the bulk write rewrites, so
/// a lock on the rewritten files alone lets the two overlap.
///
/// # Errors
///
/// Returns an error if the projects cannot be listed or a lock cannot be
/// taken, or whatever `f` returns.
pub(crate) fn with_all_issues_locks<R>(
    layout: &Layout,
    f: impl FnOnce(&[String]) -> Result<R>,
) -> Result<R> {
    let projects = list_projects(layout)?;
    let paths: Vec<PathBuf> = projects
        .iter()
        .map(|project| layout.project_issues_path(project))
        .collect();
    let refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
    with_issues_locks(&refs, || f(&projects))
}

/// The issues file of the project `id` names, whose lock
/// [`with_id_read_lock`] takes, or `None` when `layout` has no such project.
///
/// # Errors
///
/// Returns an error if the projects cannot be listed.
pub(crate) fn named_issues_path(layout: &Layout, id: &str) -> Result<Option<PathBuf>> {
    if let Some(own) = direct_named_project(layout, id) {
        return Ok(Some(layout.project_issues_path(&own)));
    }
    let projects = list_projects(layout)?;
    Ok(own_project(&projects, id).map(|at| layout.project_issues_path(&projects[at])))
}

/// Create a file through `create` and read it back from the hook that runs
/// once `write_synced` has written half its bytes. Panic if that read finds
/// the file there, whole or in part, or the file is not whole at the end.
#[cfg(test)]
pub(crate) fn assert_no_part_reads(create: impl Fn(&Path, &[u8]) -> Result<()>) {
    use std::cell::RefCell;
    use std::rc::Rc;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("000.srec");
    let body: Vec<u8> = (0..4096u32).map(|n| (n % 251) as u8).collect();
    let seen: Rc<RefCell<Vec<Option<usize>>>> = Rc::default();
    let clear = {
        let path = path.clone();
        let seen = Rc::clone(&seen);
        hooks::set(move |at| {
            if at == hooks::At::MidWrite {
                let read = fs::read(&path).ok().map(|read| read.len());
                seen.borrow_mut().push(read);
            }
        })
    };
    let made = create(&path, &body);
    drop(clear);
    if let Err(err) = made {
        panic!("create: {err:#}");
    }
    let seen = seen.borrow();
    assert!(!seen.is_empty(), "the write never reached its midpoint");
    assert!(
        seen.iter().all(Option::is_none),
        "a reader saw a part of a file: {seen:?} of {} bytes",
        body.len()
    );
    assert_eq!(fs::read(&path).unwrap(), body, "the file is not whole");
}

/// Whether a writer holds the issues lock of `path`, so a shared lock taken
/// here through a descriptor of its own is refused. A missing lock file is
/// not held.
#[cfg(test)]
pub(crate) fn issues_lock_is_held(path: &Path) -> bool {
    let lock_path = issues_lock_path(path);
    let Ok(file) = fs::File::open(&lock_path) else {
        return false;
    };
    match fs2::FileExt::try_lock_shared(&file) {
        Ok(()) => {
            let _ = fs2::FileExt::unlock(&file);
            false
        }
        Err(err) if err.kind() == fs2::lock_contended_error().kind() => true,
        Err(err) => panic!("try lock {}: {err}", lock_path.display()),
    }
}

/// Hooks a test sets on its own thread, run where a writer holds its turn,
/// where a reader holds the shared lock, and halfway through a synced write.
#[cfg(test)]
pub(crate) mod hooks {
    use std::cell::RefCell;

    /// Where a hook runs.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum At {
        /// A writer holds the turn lock and has not yet asked for the issues
        /// lock.
        WriterTurn,
        /// A reader holds the shared issues lock and has not yet read.
        ReaderLocked,
        /// `write_synced` has written the first half of its bytes.
        MidWrite,
    }

    type Hook = Box<dyn FnMut(At)>;

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    /// Run `hook` at each point this thread reaches, until the returned
    /// guard drops.
    pub(crate) fn set(hook: impl FnMut(At) + 'static) -> Clear {
        HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
        Clear
    }

    /// Run this thread's hook, if it has one. The hook is taken out while it
    /// runs, so it may do anything but set another.
    pub(crate) fn run(at: At) {
        let taken = HOOK.with(|slot| slot.borrow_mut().take());
        if let Some(mut hook) = taken {
            hook(at);
            HOOK.with(|slot| *slot.borrow_mut() = Some(hook));
        }
    }

    /// Clears the hook when dropped, so a panic does not leave it set.
    pub(crate) struct Clear;

    impl Drop for Clear {
        fn drop(&mut self) {
            HOOK.with(|slot| slot.borrow_mut().take());
        }
    }
}

fn issues_lock_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".lock");
    PathBuf::from(s)
}

/// The turn lock beside the issues lock of `path`. Its name ends in `.lock`,
/// so the `*.lock` ignore line keeps it out of git with the issues lock, and
/// `vissue merge-driver --install` untracks it with the issues lock.
fn issues_turn_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".turn.lock");
    PathBuf::from(s)
}

fn process_mutex_for(path: &Path) -> Arc<Mutex<()>> {
    let key = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let mut map = PROCESS_LOCKS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    map.entry(key)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

/// Serialize every read-modify-write cycle on one `issues.org`.
///
/// Without this, parallel creates race on the temporary file rename and lose
/// updates: the last writer wins and peers see a vanished temporary.
///
/// The writer takes the turn lock of `path` before the issues lock and holds
/// both, so a reader that arrives while the writer waits runs after it (see
/// `with_issues_read_lock`).
///
/// # Errors
///
/// Returns an error if a lock file cannot be created or acquired, or if `f`
/// itself fails.
pub fn with_issues_lock<R, F>(path: &Path, f: F) -> Result<R>
where
    F: FnOnce() -> Result<R>,
{
    let mutex = process_mutex_for(path);
    let _proc = mutex.lock().unwrap_or_else(|p| p.into_inner());
    let _cross = CrossProcessLock::acquire(path)?;
    f()
}

/// Lock several files in sorted order, which makes a cross-project move
/// deadlock-free.
///
/// # Errors
///
/// Returns an error if a lock file cannot be created or acquired, or if `f`
/// itself fails.
pub fn with_issues_locks<R, F>(paths: &[&Path], f: F) -> Result<R>
where
    F: FnOnce() -> Result<R>,
{
    // Deduplicated by the file each path resolves to: the process mutex is
    // keyed on the canonical path and is not reentrant.
    let mut seen: Vec<PathBuf> = Vec::new();
    let mut keys: Vec<PathBuf> = Vec::new();
    let mut ordered: Vec<PathBuf> = paths.iter().map(|p| (*p).to_path_buf()).collect();
    ordered.sort();
    for path in ordered {
        let identity = path.canonicalize().unwrap_or_else(|_| path.clone());
        if seen.contains(&identity) {
            continue;
        }
        seen.push(identity);
        keys.push(path);
    }
    let mutexes: Vec<Arc<Mutex<()>>> = keys.iter().map(|k| process_mutex_for(k)).collect();
    let mut proc_guards = Vec::with_capacity(mutexes.len());
    let mut cross_guards = Vec::with_capacity(keys.len());
    for (key, mutex) in keys.iter().zip(mutexes.iter()) {
        proc_guards.push(mutex.lock().unwrap_or_else(|p| p.into_inner()));
        cross_guards.push(CrossProcessLock::acquire(key)?);
    }
    f()
}

/// Checkboxes in a body: `(total, checked)`. `[X]` and `[x]` are checked;
/// `[ ]` and `[-]` are not (manual 5.6).
fn checkbox_counts(body: &str) -> (usize, usize) {
    let mut total = 0;
    let mut checked = 0;
    for line in body.lines() {
        let t = line.trim_start();
        let Some(rest) = t
            .strip_prefix("- ")
            .or_else(|| t.strip_prefix("+ "))
            .or_else(|| t.strip_prefix("* "))
            .or_else(|| {
                t.split_once(". ")
                    .filter(|(n, _)| n.chars().all(|c| c.is_ascii_digit()))
                    .map(|(_, r)| r)
            })
        else {
            continue;
        };
        if rest.starts_with("[ ]") || rest.starts_with("[-]") {
            total += 1;
        } else if rest.starts_with("[X]") || rest.starts_with("[x]") {
            total += 1;
            checked += 1;
        }
    }
    (total, checked)
}

/// One project's `issues.org`: a preamble followed by top-level headings.
#[derive(Debug, Clone)]
pub struct IssueDoc {
    /// Project directory name this file belongs to.
    pub project: String,
    /// Path of the `issues.org` this document was parsed from or will write to.
    pub path: PathBuf,
    /// File header above the first heading, including `#+TODO:`.
    pub preamble: String,
    /// `#+FILETAGS:`, `#+TAGS:`, and export tag keywords from the preamble.
    pub tag_settings: TagSettings,
    /// The file's TODO sequence: the house five and what `#+TODO:` adds.
    pub keywords: crate::org::TodoSequence,
    /// Top-level issue headings, in file order.
    pub headings: Vec<IssueHeading>,
    /// Org that follows each issue (COMMENT trees, notes headings). Same
    /// length as [`Self::headings`] after a parse; a write pads missing
    /// slots with the usual blank line.
    pub(crate) after: Vec<String>,
    /// Per-issue file for each id when this document was folded from a
    /// ledger. Empty when the headings were parsed from `issues.org`.
    pub(crate) ledger_files: BTreeMap<String, PathBuf>,
    /// Issue ids backed by encrypted `.sealed/` directories (never written to
    /// plaintext `issues.org` or per-issue `.org` files).
    pub(crate) sealed_ids: BTreeSet<String>,
    /// Encryption scope name for each id in [`Self::sealed_ids`].
    pub(crate) sealed_scopes: BTreeMap<String, String>,
    /// Subset of [`Self::sealed_ids`] that could not be decrypted locally.
    pub(crate) locked_sealed_ids: BTreeSet<String>,
}

impl IssueDoc {
    /// An empty document with the house preamble and no headings.
    pub fn empty(project: &str, path: PathBuf) -> Self {
        let preamble = default_preamble(project);
        IssueDoc {
            project: project.to_string(),
            path,
            tag_settings: tag_settings_from_preamble(&preamble),
            preamble,
            keywords: crate::org::TodoSequence::house(),
            headings: Vec::new(),
            after: Vec::new(),
            ledger_files: BTreeMap::new(),
            sealed_ids: BTreeSet::new(),
            sealed_scopes: BTreeMap::new(),
            locked_sealed_ids: BTreeSet::new(),
        }
    }

    /// True when `id` is stored as an encrypted ticket under `issues/<id>.sealed/`.
    #[must_use]
    pub fn is_sealed(&self, id: &str) -> bool {
        self.sealed_ids.contains(id)
    }

    /// True when `id` is an encrypted ticket that could not be decrypted with
    /// the local identities.
    #[must_use]
    pub fn is_locked_sealed(&self, id: &str) -> bool {
        self.locked_sealed_ids.contains(id)
    }

    /// Configured encryption scope name for an encrypted ticket, if known.
    #[must_use]
    pub fn sealed_scope(&self, id: &str) -> Option<&str> {
        self.sealed_scopes.get(id).map(String::as_str)
    }

    pub(crate) fn mark_sealed(&mut self, id: &str, scope: &str) {
        self.sealed_ids.insert(id.to_string());
        self.sealed_scopes.insert(id.to_string(), scope.to_string());
        self.locked_sealed_ids.remove(id);
    }

    /// Refuse mutations to an encrypted ticket when no decryption key is loaded
    /// or its sealed chunks are corrupt.
    ///
    /// # Errors
    ///
    /// Returns an error if `id` is locked or corrupt.
    pub(crate) fn ensure_writable(&self, id: &str) -> Result<()> {
        if self.locked_sealed_ids.contains(id) {
            if self
                .headings
                .iter()
                .any(|h| h.id == id && crate::sealed::is_corrupt_placeholder(h))
            {
                return Err(anyhow!(
                    "{id} has a corrupt sealed record; run `vissue secret verify {id}` before editing it"
                )
                .into());
            }
            let scope = self
                .sealed_scopes
                .get(id)
                .map(String::as_str)
                .unwrap_or("default");
            return Err(anyhow!(
                "{id} is an encrypted ticket (scope={scope}) and no matching age identity is available; \
                 set VISSUE_AGE_IDENTITY or install ~/.config/vissue/age.key"
            )
            .into());
        }
        Ok(())
    }

    /// File a reader should open for `id`.
    ///
    /// A ledger fold names that issue's append-only file. A board names
    /// `issues.org`.
    #[must_use]
    pub fn heading_path(&self, id: &str) -> &Path {
        self.ledger_files
            .get(id)
            .map(PathBuf::as_path)
            .unwrap_or(&self.path)
    }

    /// Parse `path`, or produce an empty document when the file is absent.
    ///
    /// # Errors
    ///
    /// Returns an error if the file exists but cannot be read or parsed.
    pub fn parse_file(project: &str, path: &Path) -> Result<Self> {
        if crate::ledger::is_ledger(path) {
            return crate::ledger::load(project, path);
        }
        let mut doc = if !path.exists() {
            Self::empty(project, path.to_path_buf())
        } else {
            let content =
                fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
            Self::parse(project, path.to_path_buf(), &content)?
        };
        let plaintext_ids: BTreeSet<String> = doc.headings.iter().map(|h| h.id.clone()).collect();
        let before = doc.headings.len();
        crate::ledger::load_sealed_headings(
            project,
            path,
            &plaintext_ids,
            &mut doc.headings,
            &mut doc.ledger_files,
            &mut doc.sealed_ids,
            &mut doc.sealed_scopes,
            &mut doc.locked_sealed_ids,
        )?;
        if doc.headings.len() > before {
            doc.after.resize(doc.headings.len(), String::new());
        }
        Ok(doc)
    }

    /// Parse `content` as an `issues.org` for `project`.
    ///
    /// # Errors
    ///
    /// Returns an error if an issue heading has no `:ID:`. A heading
    /// whose first word is not a TODO keyword is Org around the issues,
    /// not a failed parse.
    pub fn parse(project: &str, path: PathBuf, content: &str) -> Result<Self> {
        let lines: Vec<&str> = content.lines().collect();
        // One OrgScan pass records the preamble boundary and every top-level
        // headline outside greater blocks and Babel results.
        let mut preamble_end = lines.len();
        let mut top_level_headlines: Vec<usize> = Vec::new();
        {
            let mut nest = OrgScan::new();
            for (i, line) in lines.iter().enumerate() {
                if nest.observe(line) {
                    continue;
                }
                if is_headline(line) {
                    if preamble_end == lines.len() {
                        preamble_end = i;
                    }
                    if is_top_level_headline(line) {
                        top_level_headlines.push(i);
                    }
                }
            }
        }
        let raw_preamble = if preamble_end == 0 {
            String::new()
        } else {
            lines[..preamble_end].join("\n").trim_end().to_string()
        };
        let settings = crate::org::merge_setupfile_settings(&raw_preamble, path.parent());
        // Single pass over settings + file lines with no intermediate Vec copy.
        let (keywords, sequence) =
            todo_settings_from_iter(settings.lines().chain(lines.iter().copied()));
        let issue_positions: Vec<usize> = top_level_headlines
            .iter()
            .copied()
            .filter(|&i| is_vissue_headline(&lines, i, &keywords))
            .collect();
        let first_heading = issue_positions.first().copied().unwrap_or(lines.len());
        let (preamble, tag_settings) = if first_heading == 0 {
            let pre = default_preamble(project);
            let tags = tag_settings_from_preamble(&pre);
            (pre, tags)
        } else if first_heading == preamble_end {
            let tags = tag_settings_from_preamble(&settings);
            (raw_preamble, tags)
        } else {
            let pre = lines[..first_heading].join("\n").trim_end().to_string();
            let tags = if lines[preamble_end..first_heading]
                .iter()
                .any(|line| line.trim_start().starts_with("#+"))
            {
                tag_settings_from_preamble(&crate::org::merge_setupfile_settings(
                    &pre,
                    path.parent(),
                ))
            } else {
                tag_settings_from_preamble(&settings)
            };
            (pre, tags)
        };
        // Once, not once per heading: the spec is a property of the file.
        let default_priority = crate::org::priorities_from_preamble(&settings).default;
        let mut headings = Vec::with_capacity(issue_positions.len());
        let mut after = Vec::with_capacity(issue_positions.len());
        let mut pos_idx = 0usize;
        while pos_idx < issue_positions.len() {
            let start = issue_positions[pos_idx];
            let (heading, body_end) = parse_heading(
                &lines,
                start,
                &keywords,
                default_priority,
                &top_level_headlines,
            )
            .with_context(|| format!("at {}:{}", path.display(), start + 1))?;
            headings.push(heading);
            pos_idx += 1;
            while pos_idx < issue_positions.len() && issue_positions[pos_idx] < body_end {
                pos_idx += 1;
            }
            let next_issue = issue_positions.get(pos_idx).copied().unwrap_or(lines.len());
            if body_end >= next_issue {
                after.push(String::new());
            } else {
                let raw = lines[body_end..next_issue].join("\n");
                after.push(if raw.trim().is_empty() {
                    String::new()
                } else {
                    raw.trim_start_matches('\n').to_string()
                });
            }
        }
        Ok(IssueDoc {
            project: project.to_string(),
            path,
            tag_settings,
            preamble,
            keywords: sequence,
            headings,
            after,
            ledger_files: BTreeMap::new(),
            sealed_ids: BTreeSet::new(),
            sealed_scopes: BTreeMap::new(),
            locked_sealed_ids: BTreeSet::new(),
        })
    }

    /// The file body this document would write.
    pub fn render_string(&self) -> String {
        let mut out = String::new();
        let preamble = if self.preamble.trim().is_empty() {
            default_preamble(&self.project)
        } else {
            ensure_org_preamble(&self.preamble, &self.project)
        };
        out.push_str(preamble.trim_end());
        out.push_str("\n\n");
        for (i, h) in self.headings.iter().enumerate() {
            if self.sealed_ids.contains(&h.id) {
                continue;
            }
            out.push_str(&h.render());
            out.push('\n');
            if let Some(extra) = self.after.get(i)
                && !extra.is_empty()
            {
                out.push_str(extra);
                if !extra.ends_with('\n') {
                    out.push('\n');
                }
            }
        }
        out
    }

    /// Compute statistics cookie updates in O(H) time via an adjacency map,
    /// returning an empty vec without allocating when no heading carries a cookie.
    fn compute_statistics_updates(&self) -> Vec<(usize, String)> {
        if !self.headings.iter().any(|h| h.statistics.is_some()) {
            return Vec::new();
        }
        let done: Vec<bool> = self
            .headings
            .iter()
            .map(|h| self.keywords.is_done(&h.state))
            .collect();
        let mut children_by_parent: HashMap<&str, Vec<usize>> = HashMap::new();
        for (j, h) in self.headings.iter().enumerate() {
            if let Some(p) = h.parent() {
                children_by_parent.entry(p).or_default().push(j);
            }
        }
        let mut updates = Vec::new();
        let mut seen = vec![0u32; self.headings.len()];
        let mut epoch = 0u32;
        for (i, h) in self.headings.iter().enumerate() {
            let Some(cookie) = h.statistics.as_deref() else {
                continue;
            };
            let data = h
                .properties
                .get("COOKIE_DATA")
                .map(String::as_str)
                .unwrap_or("");
            let is_checkbox = data
                .as_bytes()
                .windows(8)
                .any(|w| w.eq_ignore_ascii_case(b"checkbox"));
            let (total, finished) = if is_checkbox {
                checkbox_counts(&h.body)
            } else {
                let is_recursive = data
                    .as_bytes()
                    .windows(9)
                    .any(|w| w.eq_ignore_ascii_case(b"recursive"));
                epoch = epoch.wrapping_add(1);
                if epoch == 0 {
                    seen.fill(0);
                    epoch = 1;
                }
                let mut total = 0usize;
                let mut finished = 0usize;
                let mut frontier: Vec<&str> = vec![h.id.as_str()];
                while let Some(id) = frontier.pop() {
                    if let Some(kids) = children_by_parent.get(id) {
                        for &j in kids {
                            if seen[j] != epoch {
                                seen[j] = epoch;
                                total += 1;
                                if done[j] {
                                    finished += 1;
                                }
                                if is_recursive {
                                    frontier.push(self.headings[j].id.as_str());
                                }
                            }
                        }
                    }
                }
                (total, finished)
            };
            let filled = if cookie.contains('%') {
                let pct = (finished * 100).checked_div(total).unwrap_or(0);
                format!("[{pct}%]")
            } else {
                format!("[{finished}/{total}]")
            };
            if filled != cookie {
                updates.push((i, filled));
            }
        }
        updates
    }

    /// Fill every statistics cookie from what it counts, as Org does when a
    /// child changes state (manual 5.5): by default the heading's children
    /// (`:PARENT:` in this file), with `:COOKIE_DATA: checkbox` the boxes in
    /// its body, with `recursive` every descendant. `[n/m]` and `[p%]` keep
    /// their style; `[/]` and `[%]` are filled in.
    pub fn refresh_statistics(&mut self) {
        for (i, filled) in self.compute_statistics_updates() {
            self.headings[i].statistics = Some(filled);
        }
    }

    fn render_string_with_overrides(&self, updates: &[(usize, String)]) -> String {
        if updates.is_empty() {
            return self.render_string();
        }
        let mut overrides: HashMap<usize, &str> = HashMap::with_capacity(updates.len());
        for (idx, val) in updates {
            overrides.insert(*idx, val.as_str());
        }
        let mut out = String::new();
        let preamble = if self.preamble.trim().is_empty() {
            default_preamble(&self.project)
        } else {
            ensure_org_preamble(&self.preamble, &self.project)
        };
        out.push_str(preamble.trim_end());
        out.push_str("\n\n");
        for (i, h) in self.headings.iter().enumerate() {
            if self.sealed_ids.contains(&h.id) {
                continue;
            }
            if let Some(&stat) = overrides.get(&i) {
                let mut cloned = h.clone();
                cloned.statistics = Some(stat.to_string());
                out.push_str(&cloned.render());
            } else {
                out.push_str(&h.render());
            }
            out.push('\n');
            if let Some(extra) = self.after.get(i)
                && !extra.is_empty()
            {
                out.push_str(extra);
                if !extra.ends_with('\n') {
                    out.push('\n');
                }
            }
        }
        out
    }

    /// Render and replace the file through a uniquely named temporary. Callers
    /// hold [`with_issues_lock`] around the parse and this write.
    ///
    /// # Errors
    ///
    /// Returns an error if the parent directory cannot be created, the
    /// temporary cannot be written, or the rename cannot publish it.
    pub fn write(&self) -> Result<()> {
        if crate::ledger::is_ledger(&self.path) {
            crate::ledger::commit(self)?;
            self.announce_write();
            return Ok(());
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let plaintext_ids: BTreeSet<String> = self
            .headings
            .iter()
            .filter(|h| !self.sealed_ids.contains(&h.id))
            .map(|h| h.id.clone())
            .collect();
        crate::ledger::commit_sealed_tickets(self, &plaintext_ids)?;
        let updates = self.compute_statistics_updates();
        let out = self.render_string_with_overrides(&updates);
        // A shared temporary name races: a peer renames it out from under this
        // writer and the rename fails with ENOENT.
        let seq = WRITE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let base = self
            .path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("issues.org");
        let tmp = self
            .path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(format!(
                ".{}.tmp.{}-{}-{}",
                base,
                std::process::id(),
                nanos,
                seq
            ));
        // Flush the bytes to the device before the rename publishes them.
        // Rename is atomic against a concurrent reader, not against a crash:
        // an unsynced temporary can land as a truncated issues.org.
        if let Err(e) = write_synced(&tmp, out.as_bytes()) {
            let _ = fs::remove_file(&tmp);
            return Err(e)
                .with_context(|| format!("write temp {}", tmp.display()))
                .map_err(crate::error::Error::from);
        }
        if let Err(e) = fs::rename(&tmp, &self.path) {
            let _ = fs::remove_file(&tmp);
            return Err(e)
                .with_context(|| format!("rename {} -> {}", tmp.display(), self.path.display()))
                .map_err(crate::error::Error::from);
        }
        sync_parent_dir(&self.path);
        self.announce_write();
        Ok(())
    }

    /// Tell pollers the file moved. The event files live beside the project
    /// directories, which is this file's grandparent. Failure here is not a
    /// failed write: the issue is already on disk.
    fn announce_write(&self) {
        if !crate::events::enabled() {
            return;
        }
        let Some(dir) = self.path.parent().and_then(|p| p.parent()) else {
            return;
        };
        let _ = crate::events::emit_issues_write(dir, &self.project, &self.path);
        let _ = crate::events::ensure_gitignore_hint(dir);
    }

    /// `#+PRIORITIES:` from this file and any local `#+SETUPFILE:`.
    pub fn priority_spec(&self) -> crate::org::PrioritySpec {
        crate::org::priorities_from_preamble(&self.merged_inbuffer_settings())
    }

    /// Whether the file or a local setupfile names `#+PRIORITIES:`.
    pub fn priorities_are_named(&self) -> bool {
        crate::org::preamble_has_keyword(&self.merged_inbuffer_settings(), "PRIORITIES")
    }

    /// Cookie for a new heading: the file default when named, else `cfg_default`.
    pub fn default_create_priority(&self, cfg_default: char) -> char {
        if self.priorities_are_named() {
            self.priority_spec().default
        } else {
            cfg_default
        }
    }

    fn merged_inbuffer_settings(&self) -> String {
        crate::org::merge_setupfile_settings(&self.preamble, self.path.parent())
    }

    /// Every heading id in this document, in file order.
    pub fn known_ids(&self) -> Vec<String> {
        self.headings.iter().map(|h| h.id.clone()).collect()
    }

    /// Replace a heading with the same id, or append if none matches.
    pub fn upsert(&mut self, heading: IssueHeading) {
        if let Some(slot) = self.headings.iter_mut().find(|h| h.id == heading.id) {
            *slot = heading;
        } else {
            self.headings.push(heading);
            self.after.push(String::new());
        }
    }

    /// Remove the heading with `id`, if it is in this document.
    pub fn remove(&mut self, id: &str) -> Option<IssueHeading> {
        let idx = self.headings.iter().position(|h| h.id == id)?;
        let heading = self.headings.remove(idx);
        self.sealed_ids.remove(id);
        self.sealed_scopes.remove(id);
        self.locked_sealed_ids.remove(id);
        self.ledger_files.remove(id);
        let extra = if idx < self.after.len() {
            self.after.remove(idx)
        } else {
            String::new()
        };
        if !extra.trim().is_empty() {
            if idx == 0 {
                if !self.preamble.is_empty() && !self.preamble.ends_with('\n') {
                    self.preamble.push('\n');
                }
                if !self.preamble.is_empty() {
                    self.preamble.push('\n');
                }
                self.preamble.push_str(&extra);
            } else if let Some(prev) = self.after.get_mut(idx - 1) {
                if !prev.is_empty() && !prev.ends_with('\n') {
                    prev.push('\n');
                }
                prev.push_str(&extra);
            }
        }
        Some(heading)
    }
}

fn is_vissue_headline(lines: &[&str], i: usize, keywords: &[String]) -> bool {
    if !is_issue_headline(lines[i], keywords) {
        return false;
    }
    peek_heading_id(lines, i).is_none_or(|id| !crate::org::is_gcal_event_id(id))
}

/// Where a drawer that starts at `start` stops.
///
/// A `:END:` closes it, even when a headline-looking line sits inside, so a
/// finished drawer keeps its text. A headline followed by another drawer
/// (`:PROPERTIES:`, `:LOGBOOK:`, or any other) means that headline opened the
/// next heading and this drawer never closed. The later `:END:` belongs to
/// the next heading, so the tear ends at the headline. A tear with no later
/// drawer ends at the headline, or at EOF when there is no headline.
fn drawer_limit(lines: &[&str], start: usize) -> usize {
    let mut headline_at = None;
    let mut i = start;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if let Some(at) = headline_at {
            // A drawer here belongs to the headline, so this one never closed.
            if opens_a_drawer(trimmed) {
                return at;
            }
        } else if is_headline(lines[i]) {
            headline_at = Some(i);
        }
        // A `:END:` before any later drawer still closes this one, which is
        // how a finished drawer keeps a headline-looking line.
        if trimmed.eq_ignore_ascii_case(":END:") {
            return i;
        }
        i += 1;
    }
    headline_at.unwrap_or(i)
}

fn consume_drawer_end(lines: &[&str], i: &mut usize) {
    if *i < lines.len() && lines[*i].trim().eq_ignore_ascii_case(":END:") {
        *i += 1;
    }
}

/// The `:ID:` of the heading at `start`, borrowed from the line it sits on.
/// [`is_vissue_headline`] calls this once per line.
fn peek_heading_id<'a>(lines: &[&'a str], start: usize) -> Option<&'a str> {
    let mut i = start + 1;
    while i < lines.len()
        && is_planning_line(lines[i].trim_start())
        && !parse_planning_line(lines[i]).is_empty()
    {
        i += 1;
    }
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }
        if !opens_a_drawer(trimmed) {
            break;
        }
        if trimmed.eq_ignore_ascii_case(":PROPERTIES:") {
            i += 1;
            let end = drawer_limit(lines, i);
            while i < end {
                let line = lines[i].trim();
                if let Some(rest) = line.strip_prefix(':')
                    && let Some((key, value)) = rest.split_once(':')
                {
                    let (key, _) = property_key_and_append(key.trim());
                    if key.eq_ignore_ascii_case("ID") {
                        let value = value.trim();
                        if !value.is_empty() {
                            return Some(value);
                        }
                    }
                }
                i += 1;
            }
            return None;
        }
        i += 1;
        i = drawer_limit(lines, i);
        consume_drawer_end(lines, &mut i);
    }
    None
}

fn parse_heading(
    lines: &[&str],
    start: usize,
    keywords: &[String],
    default_priority: char,
    top_level_headlines: &[usize],
) -> Result<(IssueHeading, usize)> {
    let header = lines[start];
    let stripped = header
        .strip_prefix("* ")
        .ok_or_else(|| anyhow!("not a heading"))?;
    let bits = parse_headline_bits(stripped, keywords);
    let state = bits
        .keyword
        .ok_or_else(|| anyhow!("not an issue heading"))?
        .to_string();
    let priority = bits.priority.unwrap_or(default_priority);
    let (title_and_cookies, org_tags) = crate::model::split_headline_tags(bits.rest);
    let (title, statistics) = split_statistics_cookies(&title_and_cookies);

    let mut properties = BTreeMap::new();
    let mut property_order = Vec::new();
    let mut logbook: Vec<LogEntry> = Vec::new();
    let mut extra_drawers: Vec<String> = Vec::new();
    let mut i = start + 1;

    // Org writes DEADLINE, SCHEDULED, and CLOSED on a planning line between
    // the heading and the drawer. Several planning lines are legal; a blank
    // or a keyword does not end the drawer site (manual 2.7, 8.1).
    while i < lines.len() {
        let found = parse_planning_line(lines[i]);
        if found.is_empty() {
            break;
        }
        for (key, value) in found {
            if !property_order.contains(&key) {
                property_order.push(key.clone());
            }
            properties.insert(key, value);
        }
        i += 1;
    }

    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }
        if !opens_a_drawer(trimmed) {
            break;
        }
        if trimmed.eq_ignore_ascii_case(":PROPERTIES:") {
            i += 1;
            let end = drawer_limit(lines, i);
            while i < end {
                let line = lines[i].trim();
                if let Some(rest) = line.strip_prefix(':')
                    && let Some(idx) = rest.find(':')
                {
                    let raw_key = &rest[..idx];
                    let (key, append) = property_key_and_append(raw_key);
                    let val = rest[idx + 1..].trim().to_string();
                    if append {
                        properties
                            .entry(key.to_string())
                            .and_modify(|existing| {
                                if !val.is_empty() {
                                    if !existing.is_empty() {
                                        existing.push(' ');
                                    }
                                    existing.push_str(&val);
                                }
                            })
                            .or_insert(val);
                    } else {
                        properties.insert(key.to_string(), val);
                    }
                    if !property_order.iter().any(|k| k == key) {
                        property_order.push(key.to_string());
                    }
                }
                i += 1;
            }
            consume_drawer_end(lines, &mut i);
            continue;
        }
        if trimmed.eq_ignore_ascii_case(":LOGBOOK:") {
            i += 1;
            let end = drawer_limit(lines, i);
            while i < end {
                if !lines[i].trim().is_empty() {
                    logbook.push(parse_log_line(lines[i]));
                }
                i += 1;
            }
            consume_drawer_end(lines, &mut i);
            continue;
        }
        let drawer_start = i;
        i += 1;
        i = drawer_limit(lines, i);
        consume_drawer_end(lines, &mut i);
        let mut drawer = lines[drawer_start..i].join("\n");
        drawer.push('\n');
        extra_drawers.push(drawer);
    }

    let body_start = i;
    let next_top = top_level_headlines.partition_point(|&idx| idx < body_start);
    let body_end = top_level_headlines
        .get(next_top)
        .copied()
        .unwrap_or(lines.len());
    let body = lines[body_start..body_end]
        .join("\n")
        .trim_matches('\n')
        .trim_end()
        .to_string();

    // Carry a drawer written under the old name forward, so an existing
    // tracker reads the same and the next rewrite settles on the name Org
    // does not reserve.
    if let Some(legacy) = properties.remove(crate::model::LEGACY_TAGS_PROPERTY) {
        property_order.retain(|key| key != crate::model::LEGACY_TAGS_PROPERTY);
        properties
            .entry(crate::model::TAGS_PROPERTY.to_string())
            .or_insert(legacy);
    }

    let id = properties
        .get("ID")
        .cloned()
        .ok_or_else(|| anyhow!(":ID: property missing"))?;

    Ok((
        IssueHeading {
            id,
            title,
            state,
            priority,
            properties,
            org_tags,
            statistics,
            property_order,
            extra_drawers,
            body,
            logbook,
            line_start: start + 1,
            line_end: if body_end == 0 { 1 } else { body_end },
        },
        body_end,
    ))
}

/// The header a fresh project file gets.
///
/// `#+CATEGORY:` names the project, because Org otherwise takes the category
/// from the file name and every project's file is `issues.org`: an agenda
/// spanning several projects would label every row `issues`.
pub fn default_preamble(project: &str) -> String {
    format!(
        "#+TITLE: {project} issues\n#+VISSUE: {}\n#+CATEGORY: {project}\n#+FILETAGS: :issues:{project}:noexport:\n{}\n{}\n{}\n#+EXCLUDE_TAGS: noexport\n#+SELECT_TAGS: export\n#+DATE: {}\n#+DESCRIPTION: Issue tracking file for {project} specs, plans, and implementation tasks.\n#+STATUS: Active\n{}",
        crate::org::PROTOCOL_VERSION,
        crate::org::HOUSE_TAGS_LINES[0],
        crate::org::HOUSE_TAGS_LINES[1],
        crate::org::HOUSE_PRIORITIES_LINE,
        today_inactive_bracket(),
        TODO_HEADER
    )
}

#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FileKey(u64, u64);

#[cfg(not(unix))]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FileKey(PathBuf);

fn file_key_from_meta(meta: &fs::Metadata, path: &Path) -> FileKey {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let _ = path;
        FileKey(meta.dev(), meta.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        FileKey(path.canonicalize().unwrap_or_else(|_| path.to_path_buf()))
    }
}

fn file_key(path: &Path) -> Option<FileKey> {
    let meta = fs::metadata(path).ok()?;
    Some(file_key_from_meta(&meta, path))
}

fn entry_is_dir(entry: &fs::DirEntry, path: &Path) -> bool {
    match entry.file_type() {
        Ok(ft) if ft.is_dir() => true,
        Ok(ft) if ft.is_symlink() => path.is_dir(),
        Ok(_) => false,
        Err(_) => path.is_dir(),
    }
}

/// Every project directory under the layout prefix that holds an `issues.org`.
///
/// # Errors
///
/// Returns an error if the projects directory exists but cannot be read.
pub fn list_projects(layout: &Layout) -> Result<Vec<String>> {
    list_projects_in(&layout.projects_dir())
}

fn list_projects_in(dir: &Path) -> Result<Vec<String>> {
    use rayon::prelude::*;

    let read = match fs::read_dir(dir) {
        Ok(read) => read,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(anyhow!("read dir {}: {err}", dir.display()).into()),
    };
    let mut projects = Vec::new();
    let mut held = std::collections::HashSet::new();
    let mut parents = Vec::new();
    for entry in read {
        let entry = entry?;
        let fname = entry.file_name();
        let Some(name) = fname.to_str() else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if !entry_is_dir(&entry, &path) {
            continue;
        }
        let file = path.join("issues.org");
        let has_board = if let Some(key) = file_key(&file) {
            projects.push(name.to_string());
            held.insert(key);
            true
        } else {
            false
        };
        parents.push((name.to_string(), path, has_board));
    }
    // One level down: prefix/A/B/issues.org is the project A/B, whose ids
    // are A/B-{suffix}, when the file is stamped as a tracker. Every read
    // walks every project, so an org file that merely shares the name would
    // fail ready and list for every seat. A file already listed at the top,
    // through a symlink such as prefix/B -> A/B, is that project and not a
    // second one. Deeper trees are notes, not trackers.
    let scan_parent = |(name, path, has_board): (String, PathBuf, bool)| -> Vec<(String, FileKey)> {
        let Ok(inner) = fs::read_dir(&path) else {
            return Vec::new();
        };
        let mut found = Vec::new();
        for sub in inner.flatten() {
            let sub_fname = sub.file_name();
            let Some(sub_name) = sub_fname.to_str() else {
                continue;
            };
            if sub_name.starts_with('.') || (has_board && sub_name == "issues") {
                continue;
            }
            let sub_path = sub.path();
            if !entry_is_dir(&sub, &sub_path) {
                continue;
            }
            let file = sub_path.join("issues.org");
            if let Some(key) = stamped_tracker_key(&file) {
                found.push((format!("{name}/{sub_name}"), key));
            }
        }
        found
    };
    let mut nested: Vec<(String, FileKey)> = if parents.len() >= 16 {
        parents.into_par_iter().flat_map_iter(scan_parent).collect()
    } else {
        parents.into_iter().flat_map(scan_parent).collect()
    };
    nested.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, key) in nested {
        if held.insert(key) {
            projects.push(name);
        }
    }
    projects.sort();
    Ok(projects)
}

/// Project directories matching `project` (case-insensitively) without
/// walking unrelated projects in the tracker.
///
/// Matches top-level `prefix/<name>/issues.org` when `project` has no `/`,
/// or nested `prefix/<parent>/<sub>/issues.org` (requiring `#+VISSUE:`) when
/// `project` has one `/`.
///
/// # Errors
///
/// Returns an error if the projects directory exists but cannot be read.
pub fn list_projects_matching(layout: &Layout, project: &str) -> Result<Vec<String>> {
    let dir = layout.projects_dir();
    let read = match fs::read_dir(&dir) {
        Ok(read) => read,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(anyhow!("read dir {}: {err}", dir.display()).into()),
    };

    let mut projects = Vec::new();
    let mut held = std::collections::HashSet::new();

    if let Some((want_parent, want_sub)) = project.split_once('/') {
        if want_parent.is_empty()
            || want_sub.is_empty()
            || want_sub.contains('/')
            || want_parent.starts_with('.')
            || want_sub.starts_with('.')
        {
            return Ok(Vec::new());
        }
        let mut matches = Vec::new();
        for entry in read {
            let entry = entry?;
            let fname = entry.file_name();
            let Some(name) = fname.to_str() else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            let path = entry.path();
            if !entry_is_dir(&entry, &path) {
                continue;
            }
            let top_key = file_key(&path.join("issues.org"));
            let has_board = if let Some(key) = top_key {
                held.insert(key);
                true
            } else {
                false
            };
            if !name.eq_ignore_ascii_case(want_parent) {
                continue;
            }
            let Ok(inner) = fs::read_dir(&path) else {
                continue;
            };
            for sub in inner.flatten() {
                let sub_fname = sub.file_name();
                let Some(sub_name) = sub_fname.to_str() else {
                    continue;
                };
                if sub_name.starts_with('.')
                    || (has_board && sub_name == "issues")
                    || !sub_name.eq_ignore_ascii_case(want_sub)
                {
                    continue;
                }
                let sub_path = sub.path();
                if !entry_is_dir(&sub, &sub_path) {
                    continue;
                }
                if let Some(key) = stamped_tracker_key(&sub_path.join("issues.org")) {
                    matches.push((format!("{name}/{sub_name}"), key));
                }
            }
        }
        matches.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, key) in matches {
            if held.insert(key) {
                projects.push(name);
            }
        }
        return Ok(projects);
    }

    if project.is_empty() || project.starts_with('.') {
        return Ok(Vec::new());
    }
    let mut matches = Vec::new();
    for entry in read {
        let entry = entry?;
        let fname = entry.file_name();
        let Some(name) = fname.to_str() else {
            continue;
        };
        if name.starts_with('.') || !name.eq_ignore_ascii_case(project) {
            continue;
        }
        let path = entry.path();
        if !entry_is_dir(&entry, &path) {
            continue;
        }
        if let Some(key) = file_key(&path.join("issues.org")) {
            matches.push((name.to_string(), key));
        }
    }
    matches.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, key) in matches {
        if held.insert(key) {
            projects.push(name);
        }
    }
    Ok(projects)
}

/// Whether an issues.org carries the `#+VISSUE:` stamp in its header, returning
/// its deduplication key from the same open file descriptor.
fn stamped_tracker_key(path: &Path) -> Option<FileKey> {
    use std::io::BufRead as _;
    let file = fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    let stamped = std::io::BufReader::new(file)
        .lines()
        .take(40)
        .map_while(std::result::Result::ok)
        .any(|l| l.trim_start().starts_with("#+VISSUE:"));
    stamped.then(|| file_key_from_meta(&meta, path))
}

/// Direct lookup of the longest top-level exact-case project named by `id`
/// without walking the entire projects directory.
/// A project-relative path of one or two components, with no `..` escape.
fn project_rel_is_safe(candidate: &str) -> bool {
    if candidate.is_empty()
        || candidate.starts_with('/')
        || candidate.starts_with('\\')
        || candidate.contains("..")
        || candidate.contains('\\')
        || candidate.contains('\0')
    {
        return false;
    }
    let mut parts = 0usize;
    for part in candidate.split('/') {
        parts += 1;
        if parts > 2 || part.is_empty() || part.starts_with('.') {
            return false;
        }
    }
    true
}

pub(crate) fn direct_named_project(layout: &Layout, id: &str) -> Option<String> {
    let projects_dir = layout.projects_dir();
    for (idx, _) in id.rmatch_indices('-') {
        if idx == 0 || idx + 1 >= id.len() {
            continue;
        }
        let candidate = &id[..idx];
        if !project_rel_is_safe(candidate) {
            continue;
        }
        let dir = projects_dir.join(candidate);
        let board = dir.join("issues.org");
        if !dir.is_dir() || !board.exists() {
            continue;
        }
        // A nested `parent/sub` is a tracker only when it carries the stamp.
        // A notes file that happens to be named `issues.org` is not one, and
        // parsing it as a project would fail a show of a slash id.
        if candidate.contains('/') {
            if stamped_tracker_key(&board).is_some() {
                return Some(candidate.to_string());
            }
            continue;
        }
        return Some(candidate.to_string());
    }
    None
}

/// Map a project name onto the directory that already exists, ignoring case.
/// An unmatched name is returned unchanged so `create` can make it.
///
/// # Errors
///
/// Returns an error if more than one project directory matches ignoring case.
pub fn resolve_existing_project_case(layout: &Layout, project: &str) -> Result<String> {
    Ok(crate::config::matching_project(layout, project)?.unwrap_or_else(|| project.to_string()))
}

/// Whether a project belongs to a `--project` selection.
///
/// Case folds, because the directory on disk is what names a project and
/// [`resolve_existing_project_case`] already folds case for every verb that
/// writes. A query that dropped `-p Atlas` on a tracker holding `atlas` would
/// answer "no issues" to a question that has issues.
pub fn project_selected(project: &str, filter: Option<&str>) -> bool {
    match filter {
        None => true,
        Some(p) => project.eq_ignore_ascii_case(p),
    }
}

/// Locate one issue by id across every project.
///
/// The project the id names, the longest project whose name and a `-` start
/// it, is read first, so a verb about one issue on a large tracker parses one
/// project rather than every project ahead of it in the listing. When that
/// project is a ledger, the issue's own file under its id is read first, and
/// a live heading there answers without folding the project. An id that
/// does not live in the project it names, such as one refiled elsewhere, is
/// still found by reading the projects in turn.
///
/// # Errors
///
/// Returns an error if a project file cannot be read or parsed.
pub fn find_by_id(layout: &Layout, id: &str) -> Result<Option<(IssueHeading, PathBuf, String)>> {
    let mut checked_own: Option<String> = None;
    if let Some(own) = direct_named_project(layout, id) {
        let path = layout.project_issues_path(&own);
        if let Some(hit) = find_in_project(&own, &path, id)? {
            return Ok(Some(hit));
        }
        checked_own = Some(own);
    }
    let mut projects = list_projects(layout)?;
    if let Some(at) = own_project(&projects, id) {
        let own = projects.remove(at);
        if checked_own.as_deref() != Some(own.as_str()) {
            let path = layout.project_issues_path(&own);
            if let Some(hit) = find_in_project(&own, &path, id)? {
                return Ok(Some(hit));
            }
            checked_own = Some(own);
        }
    }
    for project in projects {
        if checked_own.as_deref() == Some(project.as_str()) {
            continue;
        }
        let path = layout.project_issues_path(&project);
        if let Some(hit) = find_in_project(&project, &path, id)? {
            return Ok(Some(hit));
        }
    }
    Ok(None)
}

fn find_in_project(
    project: &str,
    path: &Path,
    id: &str,
) -> Result<Option<(IssueHeading, PathBuf, String)>> {
    if crate::ledger::is_ledger(path) {
        if let Some((h, _, _)) = crate::ledger::load_one(path, id)? {
            return Ok(Some((h, path.to_path_buf(), project.to_string())));
        }
        if !crate::sealed::sealed_dir(path, id).is_dir() {
            return Ok(None);
        }
    }
    let doc = IssueDoc::parse_file(project, path)?;
    for h in doc.headings {
        if h.id == id {
            return Ok(Some((h, path.to_path_buf(), project.to_string())));
        }
    }
    Ok(None)
}

/// The index of the project an id names: the longest of `projects` that,
/// followed by `-` and at least one more character, starts the id, matched
/// exactly and then ignoring case.
fn own_project(projects: &[String], id: &str) -> Option<usize> {
    let named = |fold: bool| {
        projects
            .iter()
            .enumerate()
            .filter(|(_, p)| {
                let Some(rest) = id.get(p.len()..) else {
                    return false;
                };
                let head = &id[..p.len()];
                let same = if fold {
                    head.eq_ignore_ascii_case(p)
                } else {
                    head == p.as_str()
                };
                same && rest.len() > 1 && rest.starts_with('-')
            })
            .max_by_key(|(_, p)| p.len())
            .map(|(at, _)| at)
    };
    named(false).or_else(|| named(true))
}

/// Snapshot every heading across every project, tagged with its project.
///
/// # Errors
///
/// Returns an error if a project file cannot be read or parsed.
pub fn load_all(layout: &Layout) -> Result<Vec<(String, IssueHeading)>> {
    // One file per project and no shared state between them, so the parse is
    // the one part of a read that splits cleanly. Collecting keeps project
    // order, which several callers depend on for stable output.
    use rayon::prelude::*;
    let per_project: Vec<Vec<(String, IssueHeading)>> = list_projects(layout)?
        .into_par_iter()
        .map(|project| {
            let path = layout.project_issues_path(&project);
            let doc = IssueDoc::parse_file(&project, &path)?;
            Ok(doc
                .headings
                .into_iter()
                .map(|h| (project.clone(), h))
                .collect())
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(per_project.into_iter().flatten().collect())
}

/// `<project>-<base36 suffix>`, retried until it does not collide.
///
/// Fails rather than looping forever when the suffix space is full. That is
/// reachable, not hypothetical: `id_length = 2` is 1296 suffixes, so a
/// project can outgrow it, and the answer is a longer id rather than a
/// crash inside a write.
///
/// # Errors
///
/// Returns an error if every suffix of `length` is already taken.
/// The seed the id probes are drawn from.
///
/// The clock by default, so ids do not repeat between runs. `VISSUE_ID_SEED`
/// overrides it, which makes a minting sequence reproducible.
///
/// That override is not only a convenience for tests, it is what lets a test have
/// any power over the reservation. With a clock seed two racing creates draw from
/// 36^4 suffixes and never collide by luck, so a test for a stale reservation
/// passes whether or not the bug is there. Pin the seed and both racers probe the
/// same suffix first, which turns that race into a certainty.
fn id_seed() -> u64 {
    if let Ok(raw) = crate::process_env::var(ID_SEED_ENV)
        && let Ok(seed) = raw.trim().parse::<u64>()
    {
        return seed;
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1)
}

/// Environment variable that pins the id seed.
pub const ID_SEED_ENV: &str = "VISSUE_ID_SEED";

/// A free `project-suffix` id, or an error when the space is full.
///
/// Minting is deterministic in its inputs: the starting suffix is xxh3 over the
/// project and `subject` keyed by the id seed ([`ID_SEED_ENV`]), and each further probe steps one
/// along the base-36 space from there. The same project, subject and seed
/// therefore ask for the same id every time, which makes a mint reproducible and
/// replayable instead of a function of what nanosecond it ran in.
///
/// It also stops two agents contending for one suffix in the ordinary case. Two
/// creates with different subjects start from different points, so neither has to
/// see the other's write to avoid it, and the reservation is what settles the case
/// where two agents genuinely ask for the same subject at once: the first takes
/// the shared start and the second walks one along.
///
/// Hashed start, systematic walk, and both halves are load-bearing.
///
/// The hash replaces one multiply by Knuth's constant over a nanosecond clock,
/// whose base-36 digits came off the low bits and whose next probe sat 17 away
/// from the last: successive probes correlated, and two processes reading the
/// same coarse clock walked the same short arithmetic sequence. This crate
/// already depends on xxh3 for the export digest, so the better start costs no
/// new dependency.
///
/// The walk is what the hash cannot replace. Hashing each probe independently
/// draws with replacement, so it can miss a free suffix that exists: with 1295
/// of 1296 taken, 2592 independent draws find the survivor about six times in
/// seven, and a test that had to find it failed one run in seven. Stepping by one
/// covers every suffix once, so a free one is found whenever a free one is there.
///
/// # Errors
///
/// Returns an error when every suffix of that length is taken, naming the config
/// key that widens it, or when `project` contains a zero byte.
pub fn generate_id(
    project: &str,
    subject: &str,
    existing: &[String],
    length: usize,
) -> Result<String> {
    if project.as_bytes().contains(&0) {
        return Err(anyhow!("a project contains a zero byte").into());
    }
    let len = length.max(2);
    let taken: std::collections::HashSet<&str> = existing.iter().map(String::as_str).collect();
    // Project, one zero, then the subject. The project cannot contain that
    // zero, so the first zero is the split and a subject that holds one (a
    // title may) does not collide with another project. The bytes are the
    // same ones a project without a zero already hashed. The project is in
    // there so one pinned seed does not hand every project the same start; the
    // subject is what makes distinct issues start apart.
    let mut material = Vec::with_capacity(project.len() + subject.len() + 1);
    material.extend_from_slice(project.as_bytes());
    material.push(0);
    material.extend_from_slice(subject.as_bytes());
    let start = xxh3_64_with_seed(&material, id_seed());
    // Bounded by the size of the space, so a full space is reported instead
    // of spun on. 36^len saturates well before it could overflow.
    let attempts = 36usize
        .checked_pow(len as u32)
        .map(|space| space.saturating_mul(2))
        .unwrap_or(usize::MAX)
        .min(2_000_000);
    for counter in 0..attempts as u64 {
        let mut n = start.wrapping_add(counter);
        let mut suffix = String::new();
        for _ in 0..len {
            suffix.push(ID_ALPHABET[(n % 36) as usize] as char);
            n /= 36;
        }
        let id = format!("{}-{}", project, suffix);
        if !taken.contains(id.as_str()) {
            return Ok(id);
        }
    }
    Err(anyhow!(
        "no free id left for {project:?} at id_length = {len}; \
         raise `id_length` under [issues] in vissue.toml"
    )
    .into())
}

/// Walk up from `start` for a `.project-ctx.toml` and read `[project].name`.
pub fn detect_project_from_ctx(start: &Path) -> Option<String> {
    let mut dir = start.canonicalize().ok()?;
    loop {
        if let Some(name) = project_name_in_ctx(&dir) {
            return Some(name);
        }
        if !dir.pop() {
            break;
        }
    }
    None
}

/// Like [`detect_project_from_ctx`], but the walk checks `boundary` and stops.
///
/// A context file above `boundary` stays unread. `create` and `q` pass the
/// git top-level directory here, so a workspace file above the checkout does
/// not name the project.
pub(crate) fn detect_project_from_ctx_until(start: &Path, boundary: &Path) -> Option<String> {
    let mut dir = start.canonicalize().ok()?;
    let boundary = boundary.canonicalize().ok()?;
    if !dir.starts_with(&boundary) {
        return None;
    }
    loop {
        if let Some(name) = project_name_in_ctx(&dir) {
            return Some(name);
        }
        if dir == boundary || !dir.pop() {
            break;
        }
    }
    None
}

/// `[project].name` from `dir/.project-ctx.toml`, when that file names one.
fn project_name_in_ctx(dir: &Path) -> Option<String> {
    let candidate = dir.join(".project-ctx.toml");
    if !candidate.exists() {
        return None;
    }
    let text = fs::read_to_string(&candidate).ok()?;
    // A document, not a value: `str::parse` into a `Value` reads one TOML
    // value, so a file opening with a table header stops at the bracket.
    let value = toml::from_str::<toml::Value>(&text).ok()?;
    value
        .get("project")
        .and_then(|p| p.get("name"))
        .and_then(|n| n.as_str())
        .map(str::to_string)
}

fn collect_org_paths(dir: &Path) -> Vec<PathBuf> {
    walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_entry(|e| !is_skipped_dir(e))
        .filter_map(std::result::Result::ok)
        .filter(|entry| {
            entry.file_type().is_file()
                && entry.path().extension().and_then(|s| s.to_str()) == Some("org")
        })
        .map(walkdir::DirEntry::into_path)
        .collect()
}

fn read_org_ids_from_path(path: &Path, acc: &mut std::collections::HashSet<String>) -> Result<()> {
    for id in org_ids(&read_if_there(path)?) {
        if !crate::org::is_gcal_event_id(id) {
            acc.insert(id.to_string());
        }
    }
    Ok(())
}

/// Look for `wanted` among every `:ID:` under the layout prefix, including
/// design documents and notes, and stop once every requested id has been
/// seen. Returns the subset that exists.
///
/// `check` uses this because a `:PARENT:` may point at a note rather than
/// at another issue.
///
/// # Errors
///
/// Returns an error if an org file under the prefix cannot be read.
pub fn find_org_ids(
    layout: &Layout,
    wanted: &std::collections::HashSet<String>,
) -> Result<std::collections::HashSet<String>> {
    use rayon::prelude::*;
    use std::sync::atomic::AtomicBool;

    let mut found = std::collections::HashSet::new();
    if wanted.is_empty() {
        return Ok(found);
    }
    let dir = layout.projects_dir();
    if !dir.exists() {
        return Ok(found);
    }
    let paths = collect_org_paths(&dir);
    let shared_found = Mutex::new(std::collections::HashSet::new());
    let all_found = AtomicBool::new(false);
    paths.into_par_iter().try_for_each(|path| -> Result<()> {
        if all_found.load(Ordering::Relaxed) {
            return Ok(());
        }
        let content = read_if_there(&path)?;
        let mut local_hits = Vec::new();
        for id in org_ids(&content) {
            if !crate::org::is_gcal_event_id(id) && wanted.contains(id) {
                local_hits.push(id.to_string());
            }
        }
        if !local_hits.is_empty() {
            let mut guard = shared_found
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.extend(local_hits);
            if guard.len() == wanted.len() {
                all_found.store(true, Ordering::Relaxed);
            }
        }
        Ok(())
    })?;
    found.extend(
        shared_found
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    if found.len() < wanted.len() {
        for id in crate::sealed::list_sealed_ids_under(&dir)? {
            if wanted.contains(&id) {
                found.insert(id);
            }
        }
    }
    Ok(found)
}

/// The ids among `wanted` that something under the layout prefix has.
///
/// An issue is found by the name of its file or sealed directory. Any other
/// id, such as one a design document has, takes [`find_org_ids`].
///
/// # Errors
///
/// Returns an error if the projects cannot be listed, or an org file under
/// the prefix cannot be read.
pub fn existing_ids(
    layout: &Layout,
    wanted: std::collections::HashSet<String>,
) -> Result<std::collections::HashSet<String>> {
    if wanted.is_empty() {
        return Ok(wanted);
    }
    let boards: Vec<PathBuf> = list_projects(layout)?
        .iter()
        .map(|project| layout.project_issues_path(project))
        .collect();
    let is_issue = |id: &String| {
        boards.iter().any(|board| {
            matches!(crate::ledger::load_one(board, id), Ok(Some(_)))
                || crate::sealed::count_srec_files(board, id) > 0
        })
    };
    let (mut found, elsewhere): (std::collections::HashSet<_>, _) =
        wanted.into_iter().partition(is_issue);
    found.extend(find_org_ids(layout, &elsewhere)?);
    Ok(found)
}

/// Every `:ID:` value in any org file under the layout prefix.
///
/// # Errors
///
/// Returns an error if an org file under the prefix cannot be read for any
/// reason other than the file being gone.
pub fn collect_org_ids(layout: &Layout) -> Result<std::collections::HashSet<String>> {
    collect_org_ids_under(&layout.projects_dir())
}

/// Every `:ID:` value in any org file under `dir`, and every sealed id
/// there. A missing `dir` holds none. An org file that is gone by the time
/// it is read is skipped. The sealed ids are read before and after the org
/// files: a seal writes the sealed directory before it removes
/// `issues/<id>.org`, and an unseal writes `issues/<id>.org` before it
/// removes the sealed chunks, so an id that moves either way while the walk
/// runs is still counted.
///
/// # Errors
///
/// Returns an error if an org file under `dir` cannot be read for any
/// other reason.
pub fn collect_org_ids_under(dir: &Path) -> Result<std::collections::HashSet<String>> {
    use rayon::prelude::*;

    let mut ids = std::collections::HashSet::new();
    if !dir.exists() {
        return Ok(ids);
    }
    ids.extend(crate::sealed::list_sealed_ids_under(dir)?);
    let paths = collect_org_paths(dir);

    #[cfg(test)]
    if BEFORE_ID_READ.with(|hook| hook.borrow().is_some()) {
        for path in paths {
            BEFORE_ID_READ.with(|hook| {
                if let Some(hook) = hook.borrow_mut().as_mut() {
                    hook(&path);
                }
            });
            read_org_ids_from_path(&path, &mut ids)?;
        }
        AFTER_ORG_WALK.with(|hook| {
            if let Some(hook) = hook.borrow_mut().as_mut() {
                hook(dir);
            }
        });
        ids.extend(crate::sealed::list_sealed_ids_under(dir)?);
        return Ok(ids);
    }

    let org_found = paths
        .into_par_iter()
        .try_fold(
            std::collections::HashSet::<String>::new,
            |mut acc, path| -> Result<std::collections::HashSet<String>> {
                read_org_ids_from_path(&path, &mut acc)?;
                Ok(acc)
            },
        )
        .try_reduce(std::collections::HashSet::new, |mut a, mut b| {
            if a.len() < b.len() {
                std::mem::swap(&mut a, &mut b);
            }
            a.extend(b);
            Ok(a)
        })?;
    ids.extend(org_found);

    #[cfg(test)]
    AFTER_ORG_WALK.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook(dir);
        }
    });
    ids.extend(crate::sealed::list_sealed_ids_under(dir)?);
    Ok(ids)
}

/// Every id of `project` that an issue under `dir` has, in whatever project
/// the issue sits: a refiled issue keeps its id. A per-issue file and a
/// sealed directory are named after the id, so only the boards are read.
///
/// # Errors
///
/// Returns an error if a directory or a board cannot be read.
pub fn collect_issue_ids_under(
    dir: &Path,
    project: &str,
) -> Result<std::collections::HashSet<String>> {
    use rayon::prelude::*;

    let prefix = format!("{project}-");
    let by_project = list_projects_in(dir)?
        .into_par_iter()
        .map(|name| {
            let board = dir.join(name).join("issues.org");
            let mut ids = crate::ledger::file_ids(&board)?;
            ids.extend(crate::sealed::list_sealed_ids(&board)?);
            let text = read_if_there(&board)?;
            if text.contains(&prefix) {
                ids.extend(org_ids(&text).map(str::to_string));
            }
            ids.retain(|id| id.starts_with(&prefix));
            Ok(ids)
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(by_project.into_iter().flatten().collect())
}

/// The text of an org file, empty for one that is gone by now.
fn read_if_there(path: &Path) -> Result<String> {
    match fs::read_to_string(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        read => Ok(read.with_context(|| format!("read {}", path.display()))?),
    }
}

#[cfg(test)]
type BeforeIdReadHook = Box<dyn FnMut(&Path)>;

#[cfg(test)]
thread_local! {
    /// Runs on each org file the id walk is about to read, so a test can
    /// remove the file between the listing and the read.
    static BEFORE_ID_READ: std::cell::RefCell<Option<BeforeIdReadHook>> =
        const { std::cell::RefCell::new(None) };
    /// Runs once the id walk has read the org files and before it reads the
    /// sealed ids again, so a test can unseal an issue in between.
    static AFTER_ORG_WALK: std::cell::RefCell<Option<BeforeIdReadHook>> =
        const { std::cell::RefCell::new(None) };
}

fn is_skipped_dir(entry: &walkdir::DirEntry) -> bool {
    if !entry.file_type().is_dir() {
        return false;
    }
    let name = entry.file_name().to_string_lossy();
    matches!(
        name.as_ref(),
        "node_modules" | "target" | ".git" | ".cache" | "build"
    )
}

fn org_id_property_value(line: &str) -> Option<&str> {
    let value = line.trim_start().strip_prefix(":ID:")?.trim();
    if value.is_empty() { None } else { Some(value) }
}

/// The ids a file defines, as org reads them: a property drawer counts under
/// a headline, its planning line, or beside the drawers clustered there; a
/// `:PROPERTIES:` block further down is prose.
pub(crate) fn org_ids(content: &str) -> impl Iterator<Item = &str> {
    // Fast prefilter: `org_id_property_value` only matches literal `:ID:`, so
    // files without it cannot define any id and need not run `OrgScan`.
    let lines = if content.contains(":ID:") {
        content.lines()
    } else {
        "".lines()
    };
    // The top of a file is a drawer site: org reads a file-level drawer there.
    let mut at_drawer_site = true;
    let mut in_drawer = false;
    let mut drawer_is_properties = false;
    // Org takes a planning line on the line under the headline and nowhere
    // else, so prose opening on `DEADLINE:` further down is prose.
    let mut under_headline = false;
    let mut nest = OrgScan::new();

    lines.filter_map(move |line| {
        let trimmed = line.trim();

        if in_drawer {
            if trimmed.eq_ignore_ascii_case(":END:") {
                in_drawer = false;
                drawer_is_properties = false;
                // The drawers under a headline sit together, so the next one
                // is still in a place org reads.
                at_drawer_site = true;
                return None;
            }
            if drawer_is_properties {
                return org_id_property_value(line);
            }
            return None;
        }

        // Greater blocks and Babel results are literal. A quoted headline
        // or a #+RESULTS: payload does not define an id (manual 2.8, 16).
        if nest.observe(line) {
            at_drawer_site = false;
            under_headline = false;
            return None;
        }

        if is_headline(line) {
            at_drawer_site = true;
            under_headline = true;
            return None;
        }
        let planning_may_start_here = under_headline;
        under_headline = false;

        // Neither a blank line nor a keyword is content, so neither one moves
        // the entry past the place its drawers live.
        if trimmed.is_empty() || trimmed.starts_with("#+") {
            return None;
        }
        if at_drawer_site {
            if opens_a_drawer(trimmed) {
                in_drawer = true;
                drawer_is_properties = trimmed.eq_ignore_ascii_case(":PROPERTIES:");
                return None;
            }
            if planning_may_start_here && is_planning_line(trimmed) {
                return None;
            }
        }
        // Body text: everything below it is the body.
        at_drawer_site = false;
        None
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DEFAULT_PREFIX;

    fn board(id: &str) -> String {
        format!(
            "{TODO_HEADER}\n\n* TODO [#B] Heading {id}\n:PROPERTIES:\n:ID:         {id}\n:END:\n"
        )
    }

    /// Clears [`BEFORE_ID_READ`] when dropped, so a panic inside the hook
    /// does not leave it set on this thread.
    struct ClearIdReadHook;

    impl Drop for ClearIdReadHook {
        fn drop(&mut self) {
            BEFORE_ID_READ.with(|hook| hook.borrow_mut().take());
        }
    }

    /// A seal writes the sealed directory and then removes
    /// `issues/<id>.org`. When that lands between the walk listing the file
    /// and reading it, the walk skips the file and still counts the id from
    /// the sealed directory it reads afterwards.
    #[test]
    fn an_org_file_sealed_away_mid_walk_keeps_its_id() {
        let dir = tempfile::tempdir().unwrap();
        let issues = dir.path().join("acme/issues");
        fs::create_dir_all(&issues).unwrap();
        fs::write(issues.join("acme-kept.org"), board("acme-kept")).unwrap();
        fs::write(issues.join("acme-gone.org"), board("acme-gone")).unwrap();
        let _clear = ClearIdReadHook;
        BEFORE_ID_READ.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(|path: &Path| {
                if path.file_name() == Some(std::ffi::OsStr::new("acme-gone.org")) {
                    let sealed = path.with_file_name("acme-gone.sealed");
                    fs::create_dir_all(&sealed).unwrap();
                    fs::write(sealed.join("x.srec"), "").unwrap();
                    fs::remove_file(path).unwrap();
                }
            }));
        });
        let ids = collect_org_ids_under(dir.path()).unwrap();
        assert!(ids.contains("acme-kept"), "{ids:?}");
        assert!(ids.contains("acme-gone"), "{ids:?}");
    }

    /// Clears [`AFTER_ORG_WALK`] when dropped, so a panic inside the hook
    /// does not leave it set on this thread.
    struct ClearOrgWalkHook;

    impl Drop for ClearOrgWalkHook {
        fn drop(&mut self) {
            AFTER_ORG_WALK.with(|hook| hook.borrow_mut().take());
        }
    }

    /// An unseal writes `issues/<id>.org` and then removes the sealed
    /// chunks. When the org file lands after the walk listed the directory
    /// and the chunks are gone before the sealed ids are read again, the id
    /// still counts from the sealed ids read before the org files.
    #[test]
    fn an_issue_unsealed_mid_walk_keeps_its_id() {
        let dir = tempfile::tempdir().unwrap();
        let issues = dir.path().join("acme/issues");
        fs::create_dir_all(&issues).unwrap();
        fs::write(issues.join("acme-kept.org"), board("acme-kept")).unwrap();
        let sealed = issues.join("acme-back.sealed");
        fs::create_dir_all(&sealed).unwrap();
        fs::write(sealed.join("x.srec"), "").unwrap();
        let _clear = ClearOrgWalkHook;
        AFTER_ORG_WALK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |_: &Path| {
                fs::write(sealed.with_file_name("acme-back.org"), board("acme-back")).unwrap();
                fs::remove_dir_all(&sealed).unwrap();
            }));
        });
        let ids = collect_org_ids_under(dir.path()).unwrap();
        assert!(ids.contains("acme-kept"), "{ids:?}");
        assert!(ids.contains("acme-back"), "{ids:?}");
    }

    /// Only a file that is gone is skipped; one that cannot be read as text
    /// still fails the walk.
    #[test]
    fn an_org_file_that_is_not_text_still_fails_the_walk() {
        let dir = tempfile::tempdir().unwrap();
        let issues = dir.path().join("acme/issues");
        fs::create_dir_all(&issues).unwrap();
        fs::write(issues.join("acme-bad.org"), [0xff, 0xfe]).unwrap();
        let err = collect_org_ids_under(dir.path()).unwrap_err();
        assert!(err.to_string().contains("acme-bad.org"), "{err}");
    }

    fn write_project(root: &std::path::Path, project: &str, text: &str) {
        let dir = root.join(DEFAULT_PREFIX).join(project);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("issues.org"), text).unwrap();
    }

    #[test]
    fn own_project_is_the_longest_name_the_id_starts() {
        let projects: Vec<String> = ["ab", "ab-cd", "Zeta", "example/code-quality"]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        assert_eq!(own_project(&projects, "ab-cd-x1y2"), Some(1));
        assert_eq!(own_project(&projects, "ab-x1y2"), Some(0));
        assert_eq!(own_project(&projects, "zeta-aaaa"), Some(2));
        assert_eq!(own_project(&projects, "example/code-quality-ffzl"), Some(3));
        assert_eq!(own_project(&projects, "ab-"), None);
        assert_eq!(own_project(&projects, "abc-aaaa"), None);
        assert_eq!(own_project(&projects, "\u{e9}-aaaa"), None);
    }

    /// The id's own project answers before any project ahead of it in the
    /// listing is parsed: an earlier project that does not parse fails a walk
    /// in listing order, and does not fail this lookup.
    #[test]
    fn find_by_id_reads_the_named_project_first() {
        let tmp = tempfile::tempdir().unwrap();
        write_project(
            tmp.path(),
            "aaa",
            "* TODO no id here\n:PROPERTIES:\n:END:\n",
        );
        write_project(tmp.path(), "zed", &board("zed-q1w2"));
        let layout = Layout::new(tmp.path(), DEFAULT_PREFIX);
        assert!(
            IssueDoc::parse_file("aaa", &layout.project_issues_path("aaa")).is_err(),
            "the first project must not parse for this test to say anything"
        );
        let (h, path, project) = find_by_id(&layout, "zed-q1w2").unwrap().expect("found");
        assert_eq!(h.id, "zed-q1w2");
        assert_eq!(project, "zed");
        assert_eq!(path, layout.project_issues_path("zed"));
    }

    /// An id that lives outside the project it names is still found.
    #[test]
    fn find_by_id_falls_back_to_every_project() {
        let tmp = tempfile::tempdir().unwrap();
        write_project(tmp.path(), "home", &board("away-k9k9"));
        write_project(tmp.path(), "away", &board("away-other"));
        let layout = Layout::new(tmp.path(), DEFAULT_PREFIX);
        let (h, _, project) = find_by_id(&layout, "away-k9k9").unwrap().expect("found");
        assert_eq!(h.id, "away-k9k9");
        assert_eq!(project, "home");
        assert!(find_by_id(&layout, "away-none").unwrap().is_none());
    }

    fn sample_heading() -> IssueHeading {
        let mut props = BTreeMap::new();
        props.insert("ID".into(), "sample-abc1".into());
        props.insert("CREATED".into(), "[2026-04-25 Sat]".into());
        props.insert("TYPE".into(), "feature".into());
        IssueHeading {
            id: "sample-abc1".into(),
            title: "Add a thing".into(),
            state: "TODO".into(),
            priority: 'A',
            properties: props,
            org_tags: Vec::new(),
            statistics: None,
            property_order: vec!["ID".into(), "CREATED".into(), "TYPE".into()],
            extra_drawers: Vec::new(),
            body: "Some body lines.\nWith multiple lines.".into(),
            logbook: Vec::new(),
            line_start: 4,
            line_end: 12,
        }
    }

    #[test]
    fn render_then_parse_preserves_the_heading() {
        let mut content = String::from("#+TITLE: sample issues\n");
        content.push_str(TODO_HEADER);
        content.push_str("\n\n");
        content.push_str(&sample_heading().render());
        let parsed = IssueDoc::parse("sample", PathBuf::from("/tmp/x.org"), &content).unwrap();
        let h = &parsed.headings[0];
        let original = sample_heading();
        assert_eq!(h.id, original.id);
        assert_eq!(h.title, original.title);
        assert_eq!(h.state, original.state);
        assert_eq!(h.priority, original.priority);
        assert_eq!(h.body, original.body);
        assert_eq!(
            crate::props::get(&h.properties, crate::props::TYPE),
            crate::props::get(&original.properties, crate::props::TYPE)
        );
    }

    #[test]
    fn heading_without_a_priority_cookie_defaults_to_c() {
        let content =
            "#+TITLE: x issues\n\n* TODO Just a title\n:PROPERTIES:\n:ID:         x-aaaa\n:END:\n";
        let doc = IssueDoc::parse("x", PathBuf::from("/tmp/x.org"), content).unwrap();
        assert_eq!(doc.headings[0].priority, 'C');
        assert_eq!(doc.headings[0].title, "Just a title");
    }

    #[test]
    fn a_multibyte_priority_cookie_parses_instead_of_panicking() {
        let content = "#+TITLE: x issues\n\n* TODO [#\u{2192}] Hand edited\n:PROPERTIES:\n:ID:         x-aaaa\n:END:\n";
        let doc = IssueDoc::parse("x", PathBuf::from("/tmp/x.org"), content).unwrap();
        assert_eq!(doc.headings[0].priority, '\u{2192}');
        assert_eq!(doc.headings[0].title, "Hand edited");
    }

    #[test]
    fn a_title_opening_with_a_bracket_keeps_its_text() {
        let content = "#+TITLE: x issues\n\n* TODO [#not a cookie] stays\n:PROPERTIES:\n:ID:         x-bbbb\n:END:\n";
        let doc = IssueDoc::parse("x", PathBuf::from("/tmp/x.org"), content).unwrap();
        assert_eq!(doc.headings[0].priority, 'C');
        assert_eq!(doc.headings[0].title, "[#not a cookie] stays");
    }

    #[test]
    fn an_org_planning_line_parses_instead_of_hiding_the_drawer() {
        // What `C-c C-d`, `C-c C-s`, and `org-log-done` write in Emacs. Before
        // the planning line was read, the drawer below it went unseen and the
        // whole file failed with ":ID: property missing".
        let content = "#+TITLE: x issues\n\n* DONE [#A] Ship it\nCLOSED: [2026-08-14 Fri 03:33] SCHEDULED: <2026-09-05 Sat> DEADLINE: <2026-09-01 Tue>\n:PROPERTIES:\n:ID:         x-aaaa\n:END:\n\nBody stays body.\n";
        let doc = IssueDoc::parse("x", PathBuf::from("/tmp/x.org"), content).unwrap();
        let h = &doc.headings[0];
        assert_eq!(h.id, "x-aaaa");
        assert_eq!(h.deadline(), Some("<2026-09-01 Tue>"));
        assert_eq!(h.scheduled(), Some("<2026-09-05 Sat>"));
        assert_eq!(
            h.properties.get("CLOSED").map(String::as_str),
            Some("[2026-08-14 Fri 03:33]")
        );
        assert_eq!(h.body, "Body stays body.");
    }

    #[test]
    fn a_planning_line_round_trips_in_orgs_own_order() {
        let content = "#+TITLE: x issues\n\n* DONE [#A] Ship it\nCLOSED: [2026-08-14 Fri 03:33] SCHEDULED: <2026-09-05 Sat> DEADLINE: <2026-09-01 Tue>\n:PROPERTIES:\n:ID:         x-aaaa\n:END:\n";
        let doc = IssueDoc::parse("x", PathBuf::from("/tmp/x.org"), content).unwrap();
        let rendered = doc.headings[0].render();
        assert!(
            rendered.contains(
                "\nCLOSED: [2026-08-14 Fri 03:33] SCHEDULED: <2026-09-05 Sat> DEADLINE: <2026-09-01 Tue>\n"
            ),
            "{rendered}"
        );
        assert!(!rendered.contains(":DEADLINE:"), "{rendered}");
    }

    #[test]
    fn a_legacy_date_property_is_promoted_to_a_planning_line() {
        // Trackers written before dates moved out of the drawer still parse,
        // and the next rewrite puts them where Org's agenda reads them.
        let content = "#+TITLE: x issues\n\n* TODO [#A] Ship it\n:PROPERTIES:\n:ID:         x-aaaa\n:DEADLINE:   <2026-09-01 Tue>\n:END:\n";
        let doc = IssueDoc::parse("x", PathBuf::from("/tmp/x.org"), content).unwrap();
        assert_eq!(doc.headings[0].deadline(), Some("<2026-09-01 Tue>"));
        let rendered = doc.headings[0].render();
        assert!(
            rendered.contains("\nDEADLINE: <2026-09-01 Tue>\n"),
            "{rendered}"
        );
        assert!(!rendered.contains(":DEADLINE:"), "{rendered}");
    }

    #[test]
    fn a_line_that_only_looks_like_planning_is_left_as_body() {
        let content = "#+TITLE: x issues\n\n* TODO [#A] Ship it\n:PROPERTIES:\n:ID:         x-aaaa\n:END:\n\nDEADLINE: is discussed in the design note.\n";
        let doc = IssueDoc::parse("x", PathBuf::from("/tmp/x.org"), content).unwrap();
        assert_eq!(doc.headings[0].deadline(), None);
        assert_eq!(
            doc.headings[0].body,
            "DEADLINE: is discussed in the design note."
        );
    }

    #[test]
    fn a_legacy_tags_property_moves_to_the_name_org_leaves_alone() {
        // `TAGS` is one of Org's own special property names, so a drawer that
        // claims it is what `org-lint` reports. Existing trackers still read.
        let content = "#+TITLE: x issues\n\n* TODO [#A] Ship it\n:PROPERTIES:\n:ID:         x-aaaa\n:TAGS:       needs-review,perf\n:END:\n";
        let doc = IssueDoc::parse("x", PathBuf::from("/tmp/x.org"), content).unwrap();
        let h = &doc.headings[0];
        assert_eq!(h.tags(), vec!["needs-review", "perf"]);
        let rendered = h.render();
        assert!(
            rendered.contains(":VISSUE_TAGS: needs-review"),
            "{rendered}"
        );
        assert!(rendered.contains(":perf:"), "{rendered}");
        assert!(!rendered.contains(":TAGS:"), "{rendered}");
    }

    #[test]
    fn bodies_end_at_the_next_heading() {
        let content = "#+TITLE: x issues\n\n* TODO [#A] First\n:PROPERTIES:\n:ID:         x-1111\n:END:\n\nFirst body.\n\n* DONE [#C] Second\n:PROPERTIES:\n:ID:         x-2222\n:END:\n\nSecond body.\nMulti.\n";
        let doc = IssueDoc::parse("x", PathBuf::from("/tmp/x.org"), content).unwrap();
        assert_eq!(doc.headings.len(), 2);
        assert_eq!(doc.headings[0].body, "First body.");
        assert_eq!(doc.headings[1].body, "Second body.\nMulti.");
    }

    #[test]
    fn an_unrecognised_log_line_round_trips_with_state_and_note_lines() {
        let board = concat!(
            "#+TITLE: sample issues\n",
            "#+VISSUE: 1\n",
            "#+CATEGORY: sample\n",
            "#+FILETAGS: :issues:sample:noexport:\n",
            "#+TAGS: { bug(b) feature(f) task(t) chore(c) plan(p) }\n",
            "#+TAGS: docs(d) perf ignore ARCHIVE\n",
            "#+PRIORITIES: A C C\n",
            "#+EXCLUDE_TAGS: noexport\n",
            "#+SELECT_TAGS: export\n",
            "#+TODO: TODO STARTED BLOCKED | DONE CANCELLED\n",
            "\n",
            "* DONE [#C] Ship the notes\n",
            ":PROPERTIES:\n",
            ":ID:         sample-log1\n",
            ":END:\n",
            ":LOGBOOK:\n",
            "- Finished by inky [2026-10-18 Sun 07:00]\n",
            "- State \"DONE\" from \"STARTED\" [2026-10-17 Sat 18:00]\n",
            "- Note: \"kept the drawer\" [2026-10-17 Sat 12:00]\n",
            ":END:\n",
            "\n",
        );
        let doc = IssueDoc::parse("sample", PathBuf::from("issues.org"), board).unwrap();
        let notes: Vec<_> = doc.headings[0]
            .logbook
            .iter()
            .filter_map(|entry| entry.note.as_deref())
            .collect();
        assert_eq!(
            notes,
            vec!["kept the drawer"],
            "only a Note line is a note: {:?}",
            doc.headings[0].logbook
        );
        let foreign = &doc.headings[0].logbook[0];
        assert!(foreign.note.is_none());
        assert!(foreign.to_state.is_none());
        assert_eq!(
            foreign.raw.as_deref(),
            Some("- Finished by inky [2026-10-18 Sun 07:00]")
        );
        assert_eq!(doc.render_string(), board);
    }

    #[test]
    fn legacy_claim_log_lines_round_trip_verbatim() {
        let board = concat!(
            "#+TITLE: sample issues\n",
            "#+VISSUE: 1\n",
            "#+CATEGORY: sample\n",
            "#+FILETAGS: :issues:sample:noexport:\n",
            "#+TAGS: { bug(b) feature(f) task(t) chore(c) plan(p) }\n",
            "#+TAGS: docs(d) perf ignore ARCHIVE\n",
            "#+PRIORITIES: A C C\n",
            "#+EXCLUDE_TAGS: noexport\n",
            "#+SELECT_TAGS: export\n",
            "#+TODO: TODO STARTED BLOCKED | DONE CANCELLED\n",
            "\n",
            "* STARTED [#C] Keep the old claim rows\n",
            ":PROPERTIES:\n",
            ":ID:         sample-log2\n",
            ":END:\n",
            ":LOGBOOK:\n",
            "- Note: \"picked up\" Claimed-by: saddle [2026-11-17 Tue 17:13]\n",
            "- Claimed by saddle [2026-11-17 Tue 17:14]\n",
            "CLOCK: [2026-11-17 Tue 17:15]--[2026-11-17 Tue 17:45] =>  0:30\n",
            "- Note: \"ordinary note\" [2026-11-17 Tue 17:16]\n",
            ":END:\n",
            "\n",
            "The body stays outside the operation's ownership.\n",
            "\n",
        );
        let doc = IssueDoc::parse("sample", PathBuf::from("issues.org"), board).unwrap();
        let legacy = &doc.headings[0].logbook[..2];
        assert!(legacy.iter().all(|entry| entry.raw.is_some()), "{legacy:?}");
        assert!(
            legacy.iter().all(|entry| entry.note.is_none()),
            "{legacy:?}"
        );
        assert_eq!(doc.render_string(), board);
    }

    #[test]
    fn logbook_survives_a_document_round_trip() {
        let mut h = sample_heading();
        h.logbook = vec![LogEntry {
            timestamp: "[2026-04-26 Sun 09:15]".into(),
            from_state: Some("TODO".into()),
            to_state: Some("STARTED".into()),
            note: None,
            raw: None,
        }];
        let mut content = String::from("#+TITLE: sample issues\n\n");
        content.push_str(&h.render());
        let parsed = IssueDoc::parse("sample", PathBuf::from("/tmp/x.org"), &content).unwrap();
        assert_eq!(parsed.headings[0].logbook.len(), 1);
        assert_eq!(
            parsed.headings[0].logbook[0].from_state.as_deref(),
            Some("TODO")
        );
    }

    #[test]
    fn write_then_reread_finds_the_heading() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Software/sample/issues.org");
        IssueDoc {
            keywords: crate::org::TodoSequence::house(),
            project: "sample".into(),
            path: path.clone(),
            preamble: default_preamble("sample"),
            tag_settings: tag_settings_from_preamble(&default_preamble("sample")),
            headings: vec![sample_heading()],
            after: vec![String::new()],
            ledger_files: BTreeMap::new(),
            sealed_ids: BTreeSet::new(),
            sealed_scopes: BTreeMap::new(),
            locked_sealed_ids: BTreeSet::new(),
        }
        .write()
        .unwrap();
        let parsed = IssueDoc::parse_file("sample", &path).unwrap();
        assert_eq!(parsed.headings[0].id, "sample-abc1");
    }

    #[test]
    fn write_preserves_the_existing_preamble_and_property_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Software/sample/issues.org");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            "#+TITLE: sample issues\n#+FILETAGS: :issues:sample:\n#+STATUS: Active\n#+TODO: TODO STARTED BLOCKED | DONE CANCELLED\n\n* TODO [#A] Existing issue\n:PROPERTIES:\n:ID:         sample-abc1\n:CREATED:    [2026-04-26 Sun]\n:TYPE:       spec\n:PARENT:     sample-root\n:END:\n",
        )
        .unwrap();

        let mut doc = IssueDoc::parse_file("sample", &path).unwrap();
        doc.headings[0].priority = 'B';
        doc.write().unwrap();
        let written = fs::read_to_string(&path).unwrap();

        assert!(written.contains("#+FILETAGS: :issues:sample:"), "{written}");
        assert!(written.contains("#+CATEGORY: sample"), "{written}");
        assert!(written.contains("#+STATUS: Active"), "{written}");
        assert!(
            written.find(":TYPE:").unwrap() < written.find(":PARENT:").unwrap(),
            "{written}"
        );
    }

    #[test]
    fn a_gcal_event_heading_is_not_an_issue() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Software/sample/issues.org");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            "#+TITLE: sample issues\n#+TODO: TODO STARTED BLOCKED | DONE CANCELLED\n\n* TODO [#A] Calendar dump\n:PROPERTIES:\n:ID:         abc123/primary@group.calendar.google.com\n:END:\n\n* TODO [#B] Real work\n:PROPERTIES:\n:ID:         sample-aaaa\n:END:\n",
        )
        .unwrap();
        let doc = IssueDoc::parse_file("sample", &path).unwrap();
        assert_eq!(
            doc.headings.len(),
            1,
            "{:?}",
            doc.headings.iter().map(|h| &h.id).collect::<Vec<_>>()
        );
        assert_eq!(doc.headings[0].id, "sample-aaaa");
        let written = doc.render_string();
        assert!(
            written.contains("abc123/primary@group.calendar.google.com"),
            "{written}"
        );
    }

    #[test]
    fn a_nested_tracker_is_listed_as_its_relative_path() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), "Software");
        let heading = |id: &str| {
            format!(
                "#+VISSUE: 1\n#+TODO: TODO | DONE\n\n* TODO Work\n:PROPERTIES:\n:ID: {id}\n:END:\n"
            )
        };
        // A nested org file without the stamp is notes, and stays out.
        fs::create_dir_all(dir.path().join("Software/Infra/notes")).unwrap();
        fs::write(
            dir.path().join("Software/Infra/notes/issues.org"),
            "* TODO no id here\n",
        )
        .unwrap();
        for (rel, id) in [("acme", "acme-1a2b"), ("Infra/brio", "Infra/brio-3c4d")] {
            let path = dir.path().join("Software").join(rel).join("issues.org");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, heading(id)).unwrap();
        }
        fs::create_dir_all(dir.path().join("Software/.hidden/x")).unwrap();
        fs::write(
            dir.path().join("Software/.hidden/x/issues.org"),
            heading("x-1"),
        )
        .unwrap();
        fs::create_dir_all(dir.path().join("Software/Infra/brio/deep/er")).unwrap();
        fs::write(
            dir.path().join("Software/Infra/brio/deep/er/issues.org"),
            heading("y-1"),
        )
        .unwrap();
        // A top-level symlink to a nested tracker is that one project.
        std::os::unix::fs::symlink("Infra/brio", dir.path().join("Software/brio")).unwrap();
        assert_eq!(list_projects(&layout).unwrap(), ["acme", "brio"]);
        fs::remove_file(dir.path().join("Software/brio")).unwrap();
        assert_eq!(list_projects(&layout).unwrap(), ["Infra/brio", "acme"]);
        let found = find_by_id(&layout, "Infra/brio-3c4d")
            .unwrap()
            .expect("nested id resolves");
        assert_eq!(found.2, "Infra/brio");
    }

    #[test]
    fn an_unclosed_drawer_does_not_swallow_the_next_issue() {
        let content = concat!(
            "#+TITLE: x issues\n\n",
            "* TODO [#A] First\n",
            ":PROPERTIES:\n",
            ":ID:         x-aaaa\n",
            "* TODO [#B] Second\n",
            ":PROPERTIES:\n",
            ":ID:         x-bbbb\n",
            ":END:\n\n",
            "Second body.\n",
        );
        let doc = IssueDoc::parse("x", PathBuf::from("/tmp/x.org"), content).unwrap();
        assert_eq!(
            doc.headings
                .iter()
                .map(|h| h.id.as_str())
                .collect::<Vec<_>>(),
            ["x-aaaa", "x-bbbb"]
        );
        assert_eq!(doc.headings[1].body, "Second body.");
    }

    #[test]
    fn an_unclosed_drawer_stops_before_the_next_issue_logbook() {
        let logs = |heading: &IssueHeading| -> String {
            heading
                .logbook
                .iter()
                .map(|entry| {
                    entry
                        .note
                        .clone()
                        .or_else(|| entry.raw.clone())
                        .unwrap_or_default()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let check = |content: &str, first_note: Option<&str>| {
            let doc = IssueDoc::parse("x", PathBuf::from("/tmp/x.org"), content).unwrap();
            assert_eq!(
                doc.headings
                    .iter()
                    .map(|h| h.id.as_str())
                    .collect::<Vec<_>>(),
                ["x-aaaa", "x-bbbb"]
            );
            assert_eq!(doc.headings[0].title, "First");
            assert_eq!(doc.headings[1].title, "Second");
            assert_eq!(doc.headings[1].body, "Second body.");
            let first_logs = logs(&doc.headings[0]);
            let second_logs = logs(&doc.headings[1]);
            assert!(
                second_logs.contains("second log"),
                "second logbook: {second_logs:?}"
            );
            assert!(
                !first_logs.contains("second log"),
                "first logbook swallowed the next issue: {first_logs:?}"
            );
            assert!(
                !doc.headings[0].body.contains("x-bbbb"),
                "first body: {:?}",
                doc.headings[0].body
            );
            if let Some(note) = first_note {
                assert!(first_logs.contains(note), "first logbook: {first_logs:?}");
            }
        };
        check(
            concat!(
                "#+TITLE: x issues\n\n",
                "* TODO [#A] First\n",
                ":PROPERTIES:\n",
                ":ID:         x-aaaa\n",
                "* TODO [#B] Second\n",
                ":LOGBOOK:\n",
                "- Note: \"second log\" [2026-10-17 Sat 12:00]\n",
                ":END:\n",
                ":PROPERTIES:\n",
                ":ID:         x-bbbb\n",
                ":END:\n\n",
                "Second body.\n",
            ),
            None,
        );
        check(
            concat!(
                "#+TITLE: x issues\n\n",
                "* TODO [#A] First\n",
                ":PROPERTIES:\n",
                ":ID:         x-aaaa\n",
                ":END:\n",
                ":LOGBOOK:\n",
                "- Note: \"first torn\" [2026-10-17 Sat 12:00]\n",
                "* TODO [#B] Second\n",
                ":LOGBOOK:\n",
                "- Note: \"second log\" [2026-10-17 Sat 12:00]\n",
                ":END:\n",
                ":PROPERTIES:\n",
                ":ID:         x-bbbb\n",
                ":END:\n\n",
                "Second body.\n",
            ),
            Some("first torn"),
        );
    }

    #[test]
    fn a_closed_drawer_keeps_a_headline_looking_line() {
        let content = concat!(
            "#+TITLE: x issues\n\n",
            "* TODO [#A] First\n",
            ":PROPERTIES:\n",
            ":ID:         x-aaaa\n",
            ":END:\n",
            ":LOGBOOK:\n",
            "* TODO quoted inside\n",
            ":END:\n\n",
            "Body.\n\n",
            "* TODO [#B] Second\n",
            ":PROPERTIES:\n",
            ":ID:         x-bbbb\n",
            ":END:\n",
        );
        let doc = IssueDoc::parse("x", PathBuf::from("/tmp/x.org"), content).unwrap();
        assert_eq!(
            doc.headings
                .iter()
                .map(|h| h.id.as_str())
                .collect::<Vec<_>>(),
            ["x-aaaa", "x-bbbb"]
        );
        assert_eq!(doc.headings[0].body, "Body.");
        assert!(
            doc.headings[0].logbook.iter().any(|entry| entry
                .raw
                .as_deref()
                .unwrap_or("")
                .contains("quoted")),
            "{:?}",
            doc.headings[0].logbook
        );
    }

    #[test]
    fn direct_named_project_resolves_a_nested_id_and_rejects_dotdot() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), "Software");
        let heading = |id: &str| {
            format!(
                "#+VISSUE: 1\n#+TODO: TODO | DONE\n\n* TODO Work\n:PROPERTIES:\n:ID: {id}\n:END:\n"
            )
        };
        for (rel, id) in [
            ("acme", "acme-1a2b"),
            ("Infra/brio", "Infra/brio-3c4d"),
            ("Infra/notes", "Infra/notes-9z9z"),
        ] {
            let path = dir.path().join("Software").join(rel).join("issues.org");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let text = if rel.ends_with("notes") {
                "* TODO no id here\n".to_string()
            } else {
                heading(id)
            };
            fs::write(&path, text).unwrap();
        }
        assert_eq!(
            direct_named_project(&layout, "acme-1a2b").as_deref(),
            Some("acme")
        );
        assert_eq!(
            direct_named_project(&layout, "Infra/brio-3c4d").as_deref(),
            Some("Infra/brio")
        );
        assert!(direct_named_project(&layout, "Infra/notes-9z9z").is_none());
        assert!(direct_named_project(&layout, "../brio-3c4d").is_none());
        assert!(direct_named_project(&layout, "Infra/../../brio-3c4d").is_none());
        assert!(direct_named_project(&layout, "Infra/brio/deep-1a2b").is_none());
        let found = find_by_id(&layout, "Infra/brio-3c4d")
            .unwrap()
            .expect("nested id");
        assert_eq!(found.2, "Infra/brio");
    }

    #[test]
    fn a_nested_project_id_heading_is_an_issue() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Software/sample/issues.org");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            "#+TITLE: sample issues\n#+TODO: TODO STARTED BLOCKED | DONE CANCELLED\n\n* TODO [#A] Nested work\n:PROPERTIES:\n:ID:         acme/cli-1a2b\n:END:\n\n* TODO [#B] Calendar dump\n:PROPERTIES:\n:ID:         abc123/primary@group.calendar.google.com\n:END:\n",
        )
        .unwrap();
        let doc = IssueDoc::parse_file("sample", &path).unwrap();
        assert_eq!(
            doc.headings
                .iter()
                .map(|h| h.id.as_str())
                .collect::<Vec<_>>(),
            ["acme/cli-1a2b"]
        );
    }

    #[test]
    fn setupfile_todo_keywords_make_an_issue() {
        let dir = tempfile::tempdir().unwrap();
        let setup = dir.path().join("house.org");
        fs::write(&setup, "#+TODO: TODO HOLD | DONE\n").unwrap();
        let path = dir.path().join("Software/sample/issues.org");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            format!(
                "#+TITLE: sample issues\n#+SETUPFILE: {}\n\n* HOLD [#C] Parked\n:PROPERTIES:\n:ID:         sample-hold\n:END:\n",
                setup.display()
            ),
        )
        .unwrap();
        let doc = IssueDoc::parse_file("sample", &path).unwrap();
        assert_eq!(doc.headings.len(), 1);
        assert_eq!(doc.headings[0].state, "HOLD");
        assert_eq!(doc.priority_spec().default, 'C');
    }

    #[test]
    fn file_priorities_set_the_missing_cookie() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Software/sample/issues.org");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            "#+TITLE: sample issues\n#+PRIORITIES: A D B\n#+TODO: TODO | DONE\n\n* TODO No cookie\n:PROPERTIES:\n:ID:         sample-none\n:END:\n",
        )
        .unwrap();
        let doc = IssueDoc::parse_file("sample", &path).unwrap();
        assert_eq!(doc.headings[0].priority, 'B');
        assert_eq!(doc.priority_spec().lowest, 'D');
    }

    #[test]
    fn an_empty_document_writes_the_house_preamble() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Software/sample/issues.org");
        IssueDoc::empty("sample", path.clone()).write().unwrap();
        let written = fs::read_to_string(&path).unwrap();
        for expected in [
            "#+TITLE: sample issues",
            "#+VISSUE: 1",
            // Org takes the category from the file name otherwise, and every
            // project's file is issues.org.
            "#+CATEGORY: sample",
            "#+FILETAGS: :issues:sample:noexport:",
            "#+TAGS: { bug(b) feature(f) task(t) chore(c) plan(p) }",
            "#+PRIORITIES: A C C",
            "#+EXCLUDE_TAGS: noexport",
            "#+SELECT_TAGS: export",
            "#+DATE:",
            "#+STATUS: Active",
            TODO_HEADER,
        ] {
            assert!(written.contains(expected), "missing {expected}: {written}");
        }
    }

    #[test]
    fn generated_ids_are_unique_and_sized() {
        let existing = vec!["p-aaaa".to_string()];
        let id = generate_id("p", "a subject", &existing, 4).unwrap();
        assert!(id.starts_with("p-"));
        assert!(!existing.contains(&id));
        assert_eq!(id.len(), 1 + 1 + 4);
        assert_eq!(generate_id("q", "t", &[], 6).unwrap().len(), 1 + 1 + 6);
    }

    #[test]
    fn a_full_suffix_space_is_an_error_and_not_a_panic() {
        // id_length 2 is 36^2 suffixes. Hand it every one of them and it has
        // to say so rather than spin or abort inside a write.
        let mut existing = Vec::new();
        for a in ID_ALPHABET {
            for b in ID_ALPHABET {
                existing.push(format!("p-{}{}", *a as char, *b as char));
            }
        }
        let err = generate_id("p", "t", &existing, 2).unwrap_err();
        assert!(err.to_string().contains("id_length"), "{err}");
        // One free suffix is still found.
        existing.pop();
        assert!(generate_id("p", "t", &existing, 2).is_ok());
    }

    #[test]
    fn projects_are_discovered_under_the_configured_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), "tracker");
        for project in ["beta", "alpha"] {
            IssueDoc::empty(project, layout.project_issues_path(project))
                .write()
                .unwrap();
        }
        assert_eq!(list_projects(&layout).unwrap(), vec!["alpha", "beta"]);
        assert!(
            list_projects(&Layout::new(dir.path(), DEFAULT_PREFIX))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn project_case_resolves_to_the_directory_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), DEFAULT_PREFIX);
        IssueDoc::empty("MixedCase", layout.project_issues_path("MixedCase"))
            .write()
            .unwrap();
        assert_eq!(
            resolve_existing_project_case(&layout, "mixedcase").unwrap(),
            "MixedCase"
        );
        assert_eq!(
            resolve_existing_project_case(&layout, "brand-new").unwrap(),
            "brand-new"
        );
    }

    #[test]
    fn project_context_file_is_found_by_walking_up() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("a/b/c");
        fs::create_dir_all(&nested).unwrap();
        fs::write(
            dir.path().join(".project-ctx.toml"),
            "[project]\nname = \"demoproj\"\n",
        )
        .unwrap();
        assert_eq!(
            detect_project_from_ctx(&nested).as_deref(),
            Some("demoproj")
        );
        let empty = tempfile::tempdir().unwrap();
        assert!(detect_project_from_ctx(empty.path()).is_none());
    }

    fn ids(content: &str) -> Vec<&str> {
        org_ids(content).collect()
    }

    #[test]
    fn a_drawer_under_a_headline_defines_an_id() {
        assert_eq!(
            ids("* TODO [#B] a title\n:PROPERTIES:\n:ID:         atlas-1a2b\n:END:\n"),
            ["atlas-1a2b"]
        );
    }

    #[test]
    fn a_drawer_under_the_planning_line_defines_an_id() {
        let text = concat!(
            "* TODO a title\n",
            "DEADLINE: <2026-05-15 Fri>\n",
            ":PROPERTIES:\n",
            ":ID:         atlas-1a2b\n",
            ":END:\n",
        );
        assert_eq!(ids(text), ["atlas-1a2b"]);
    }

    #[test]
    fn a_logbook_beside_the_properties_does_not_hide_it() {
        let text = concat!(
            "* TODO a title\n",
            ":LOGBOOK:\n",
            "- claimed by worker-1\n",
            ":END:\n",
            ":PROPERTIES:\n",
            ":ID:         atlas-1a2b\n",
            ":END:\n",
        );
        assert_eq!(ids(text), ["atlas-1a2b"]);
    }

    #[test]
    fn an_id_quoted_in_a_body_defines_nothing() {
        // What an agent writes back when its report quotes the tracker.
        let text = concat!(
            "* TODO a title\n",
            ":PROPERTIES:\n",
            ":ID:         atlas-1a2b\n",
            ":END:\n",
            "\n",
            "The heading I was handed reads:\n",
            ":PROPERTIES:\n",
            ":ID: ghost-9999\n",
            ":END:\n",
        );
        assert_eq!(
            ids(text),
            ["atlas-1a2b"],
            "a report that quotes an id defined it"
        );
    }

    #[test]
    fn a_bare_id_line_in_a_body_defines_nothing() {
        let text = concat!(
            "* TODO a title\n",
            ":PROPERTIES:\n",
            ":ID:         atlas-1a2b\n",
            ":END:\n",
            "\n",
            "Compare with :ID: ghost-9999 in the other file.\n",
            ":ID: ghost-8888\n",
        );
        assert_eq!(ids(text), ["atlas-1a2b"]);
    }

    #[test]
    fn a_file_level_drawer_defines_an_id() {
        // Org reads one at the top, above every headline.
        let text = concat!(
            "#+TITLE: atlas issues\n",
            "\n",
            ":PROPERTIES:\n",
            ":ID: the-file-itself\n",
            ":END:\n",
            "\n",
            "* TODO a title\n",
            ":PROPERTIES:\n",
            ":ID:         atlas-1a2b\n",
            ":END:\n",
        );
        assert_eq!(ids(text), ["the-file-itself", "atlas-1a2b"]);
    }

    #[test]
    fn every_headline_depth_opens_a_drawer_site() {
        let text = concat!(
            "* TODO a title\n",
            ":PROPERTIES:\n",
            ":ID:         atlas-1a2b\n",
            ":END:\n",
            "** A sub-heading someone wrote by hand\n",
            ":PROPERTIES:\n",
            ":ID:         atlas-3c4d\n",
            ":END:\n",
        );
        assert_eq!(ids(text), ["atlas-1a2b", "atlas-3c4d"]);
    }

    #[test]
    fn a_planning_keyword_needs_its_colon() {
        assert!(is_planning_line("DEADLINE: <2026-05-15 Fri>"));
        assert!(is_planning_line("CLOSED: [2026-05-15 Fri]"));
        // Prose that opens on the same word is prose.
        assert!(!is_planning_line("DEADLINES slipped again"));
        assert!(!is_planning_line("SCHEDULED work for the week"));
    }

    #[test]
    fn prose_that_opens_like_a_planning_line_still_ends_the_drawer_site() {
        // Org reads a planning line directly under the headline and nowhere
        // else, so this one is body text and the quoted drawer below it is
        // body text too.
        let text = concat!(
            "* TODO a title\n",
            ":PROPERTIES:\n",
            ":ID:         atlas-1a2b\n",
            ":END:\n",
            "\n",
            "DEADLINE: is discussed in the design note.\n",
            ":PROPERTIES:\n",
            ":ID: ghost-9999\n",
            ":END:\n",
        );
        assert_eq!(ids(text), ["atlas-1a2b"]);
    }

    #[test]
    fn a_headline_needs_a_space_after_its_stars() {
        assert!(is_headline("* TODO a title"));
        assert!(is_headline("*** deeper"));
        assert!(!is_headline("**bold** at the start of a line"));
        assert!(!is_headline("not a headline"));
    }

    #[test]
    fn a_source_block_does_not_split_an_issue() {
        let content = concat!(
            "#+TITLE: x issues\n\n",
            "* TODO [#A] Real issue\n",
            ":PROPERTIES:\n",
            ":ID:         x-aaaa\n",
            ":END:\n\n",
            "Quoted tracker:\n",
            "#+BEGIN_SRC org\n",
            "* TODO quoted\n",
            ":PROPERTIES:\n",
            ":ID:         ghost-9999\n",
            ":END:\n",
            "#+END_SRC\n\n",
            "Still the same issue.\n",
        );
        let doc = IssueDoc::parse("x", PathBuf::from("/tmp/x.org"), content).unwrap();
        assert_eq!(
            doc.headings.len(),
            1,
            "{:?}",
            doc.headings.iter().map(|h| &h.id).collect::<Vec<_>>()
        );
        assert_eq!(doc.headings[0].id, "x-aaaa");
        assert!(
            doc.headings[0].body.contains("* TODO quoted"),
            "{}",
            doc.headings[0].body
        );
        assert!(doc.headings[0].body.contains("Still the same issue."));
    }

    #[test]
    fn org_ids_ignore_a_drawer_inside_a_block() {
        let text = concat!(
            "#+BEGIN_SRC org\n",
            "* TODO quoted\n",
            ":PROPERTIES:\n",
            ":ID:         ghost-9999\n",
            ":END:\n",
            "#+END_SRC\n",
            "* TODO a title\n",
            ":PROPERTIES:\n",
            ":ID:         atlas-1a2b\n",
            ":END:\n",
        );
        assert_eq!(ids(text), ["atlas-1a2b"]);
    }

    #[test]
    fn a_timestamp_range_on_the_planning_line_parses() {
        let content = concat!(
            "#+TITLE: x issues\n\n",
            "* TODO [#A] Sprint\n",
            "SCHEDULED: <2026-09-01 Tue>--<2026-09-08 Tue> DEADLINE: <2026-09-15 Mon +1w>\n",
            ":PROPERTIES:\n",
            ":ID:         x-aaaa\n",
            ":END:\n",
        );
        let doc = IssueDoc::parse("x", PathBuf::from("/tmp/x.org"), content).unwrap();
        assert_eq!(doc.headings[0].id, "x-aaaa");
        assert_eq!(
            doc.headings[0].scheduled(),
            Some("<2026-09-01 Tue>--<2026-09-08 Tue>")
        );
        assert_eq!(doc.headings[0].deadline(), Some("<2026-09-15 Mon +1w>"));
    }

    #[test]
    fn a_repeater_and_warning_on_the_planning_line_parse() {
        let content = concat!(
            "#+TITLE: x issues\n\n",
            "* TODO [#A] Weekly\n",
            "DEADLINE: <2026-09-01 Tue +1w -2d>\n",
            ":PROPERTIES:\n",
            ":ID:         x-aaaa\n",
            ":END:\n",
        );
        let doc = IssueDoc::parse("x", PathBuf::from("/tmp/x.org"), content).unwrap();
        assert_eq!(doc.headings[0].deadline(), Some("<2026-09-01 Tue +1w -2d>"));
        let rendered = doc.headings[0].render();
        assert!(
            rendered.contains("DEADLINE: <2026-09-01 Tue +1w -2d>"),
            "{rendered}"
        );
    }

    #[test]
    fn a_logbook_before_properties_still_parses() {
        let content = concat!(
            "#+TITLE: x issues\n\n",
            "* TODO [#A] Clocked\n",
            ":LOGBOOK:\n",
            "CLOCK: [2026-08-18 Tue 10:00]--[2026-08-18 Tue 11:00] =>  1:00\n",
            ":END:\n",
            ":PROPERTIES:\n",
            ":ID:         x-aaaa\n",
            ":END:\n",
        );
        let doc = IssueDoc::parse("x", PathBuf::from("/tmp/x.org"), content).unwrap();
        assert_eq!(doc.headings[0].id, "x-aaaa");
        assert_eq!(doc.headings[0].logbook.len(), 1);
        assert!(doc.headings[0].logbook[0].raw.is_some());
    }

    #[test]
    fn other_drawers_at_the_drawer_site_do_not_hide_the_id() {
        let content = concat!(
            "#+TITLE: x issues\n\n",
            "* TODO [#A] Notes drawer\n",
            ":NOTES:\n",
            "hand written\n",
            ":END:\n",
            ":PROPERTIES:\n",
            ":ID:         x-aaaa\n",
            ":END:\n\n",
            "Body stays.\n",
        );
        let doc = IssueDoc::parse("x", PathBuf::from("/tmp/x.org"), content).unwrap();
        assert_eq!(doc.headings[0].id, "x-aaaa");
        assert_eq!(doc.headings[0].body, "Body stays.");
        let rendered = doc.headings[0].render();
        assert!(rendered.contains(":NOTES:"), "{rendered}");
        assert!(rendered.contains("hand written"), "{rendered}");
    }

    #[test]
    fn a_comment_heading_is_not_an_issue() {
        let content = concat!(
            "#+TITLE: x issues\n\n",
            "* COMMENT Archived discussion\n",
            ":PROPERTIES:\n",
            ":ID:         ghost-old\n",
            ":END:\n\n",
            "* TODO [#A] Live\n",
            ":PROPERTIES:\n",
            ":ID:         x-aaaa\n",
            ":END:\n",
        );
        let doc = IssueDoc::parse("x", PathBuf::from("/tmp/x.org"), content).unwrap();
        assert_eq!(doc.headings.len(), 1);
        assert_eq!(doc.headings[0].id, "x-aaaa");
        assert!(doc.preamble.contains("COMMENT Archived"));
    }

    #[test]
    fn a_section_heading_round_trips() {
        let content = concat!(
            "#+TITLE: x issues\n\n",
            "* TODO [#A] First\n",
            ":PROPERTIES:\n",
            ":ID:         x-aaaa\n",
            ":END:\n\n",
            "First body.\n\n",
            "* Notes\n",
            "Hand-written section.\n\n",
            "* TODO [#B] Second\n",
            ":PROPERTIES:\n",
            ":ID:         x-bbbb\n",
            ":END:\n",
        );
        let doc = IssueDoc::parse("x", PathBuf::from("/tmp/x.org"), content).unwrap();
        assert_eq!(doc.headings.len(), 2);
        assert_eq!(doc.headings[0].body, "First body.");
        assert!(doc.after[0].contains("* Notes"));
        assert!(doc.after[0].contains("Hand-written section."));
        let rendered = doc.headings[0].render();
        let mut file = String::from("#+TITLE: x issues\n\n");
        file.push_str(&rendered);
        file.push('\n');
        file.push_str(&doc.after[0]);
        file.push_str(&doc.headings[1].render());
        let again = IssueDoc::parse("x", PathBuf::from("/tmp/x.org"), &file).unwrap();
        assert_eq!(again.headings.len(), 2);
        assert!(again.after[0].contains("* Notes"));
    }

    #[test]
    fn a_file_local_todo_keyword_is_an_issue() {
        let content = concat!(
            "#+TITLE: x issues\n",
            "#+TODO: TODO WAIT | DONE\n\n",
            "* WAIT [#B] Parked\n",
            ":PROPERTIES:\n",
            ":ID:         x-aaaa\n",
            ":END:\n",
        );
        let doc = IssueDoc::parse("x", PathBuf::from("/tmp/x.org"), content).unwrap();
        assert_eq!(doc.headings.len(), 1);
        assert_eq!(doc.headings[0].state, "WAIT");
        assert_eq!(doc.headings[0].id, "x-aaaa");
    }

    #[test]
    fn a_statistics_cookie_is_not_the_title() {
        let content = concat!(
            "#+TITLE: x issues\n\n",
            "* TODO [#A] Break it down [2/5]           :plan:\n",
            ":PROPERTIES:\n",
            ":ID:         x-aaaa\n",
            ":END:\n",
        );
        let doc = IssueDoc::parse("x", PathBuf::from("/tmp/x.org"), content).unwrap();
        assert_eq!(doc.headings[0].title, "Break it down");
        assert_eq!(doc.headings[0].statistics.as_deref(), Some("[2/5]"));
        assert_eq!(doc.headings[0].org_tags, vec!["plan"]);
        let line = doc.headings[0].render().lines().next().unwrap().to_string();
        assert!(line.contains("[2/5]"), "{line:?}");
        assert!(line.contains(":plan:"), "{line:?}");
    }

    #[test]
    fn a_property_plus_appends() {
        let content = concat!(
            "#+TITLE: x issues\n\n",
            "* TODO [#A] Blocked\n",
            ":PROPERTIES:\n",
            ":ID:         x-aaaa\n",
            ":BLOCKED_BY: x-bbbb\n",
            ":BLOCKED_BY+: x-cccc\n",
            ":END:\n",
        );
        let doc = IssueDoc::parse("x", PathBuf::from("/tmp/x.org"), content).unwrap();
        assert_eq!(doc.headings[0].blocked_by(), vec!["x-bbbb", "x-cccc"]);
    }

    #[test]
    fn babel_results_do_not_split_an_issue_or_define_an_id() {
        let content = concat!(
            "#+TITLE: x issues\n\n",
            "* TODO [#A] Real issue\n",
            ":PROPERTIES:\n",
            ":ID:         x-aaaa\n",
            ":END:\n\n",
            "#+NAME: dump\n",
            "#+HEADER: :results raw\n",
            "#+BEGIN_SRC python :results raw\n",
            "print('* TODO dumped')\n",
            "#+END_SRC\n\n",
            "#+RESULTS:\n",
            "* TODO dumped\n",
            ":PROPERTIES:\n",
            ":ID:         ghost-9999\n",
            ":END:\n\n",
            "Still the same issue.\n\n",
            "* TODO [#B] Next\n",
            ":PROPERTIES:\n",
            ":ID:         x-bbbb\n",
            ":END:\n",
        );
        let doc = IssueDoc::parse("x", PathBuf::from("/tmp/x.org"), content).unwrap();
        assert_eq!(
            doc.headings
                .iter()
                .map(|h| h.id.as_str())
                .collect::<Vec<_>>(),
            ["x-aaaa", "x-bbbb"]
        );
        assert!(
            doc.headings[0].body.contains("#+RESULTS:"),
            "{}",
            doc.headings[0].body
        );
        assert!(
            doc.headings[0].body.contains("* TODO dumped"),
            "{}",
            doc.headings[0].body
        );
        assert!(doc.headings[0].body.contains("Still the same issue."));
        assert_eq!(ids(content), ["x-aaaa", "x-bbbb"]);
    }

    #[test]
    fn a_babel_call_with_results_drawer_stays_in_the_body() {
        let content = concat!(
            "#+TITLE: x issues\n\n",
            "* TODO [#A] Calls a named block\n",
            ":PROPERTIES:\n",
            ":ID:         x-aaaa\n",
            ":END:\n\n",
            "#+CALL: plot(x=1) :results drawer\n",
            "#+RESULTS:\n",
            ":RESULTS:\n",
            "* TODO not an issue\n",
            ":END:\n",
        );
        let doc = IssueDoc::parse("x", PathBuf::from("/tmp/x.org"), content).unwrap();
        assert_eq!(doc.headings.len(), 1);
        assert!(doc.headings[0].body.contains("#+CALL: plot"));
        assert!(doc.headings[0].body.contains("* TODO not an issue"));
        assert_eq!(ids(content), ["x-aaaa"]);
    }
    /// Minting is a function of its inputs, so it can be replayed.
    #[test]
    fn the_same_project_subject_and_seed_mint_the_same_id() {
        crate::process_env::override_var(ID_SEED_ENV, Some("99"));
        let a = generate_id("proj", "write the thing", &[], 4).unwrap();
        let b = generate_id("proj", "write the thing", &[], 4).unwrap();
        assert_eq!(a, b, "the same inputs minted two different ids");

        // Different subjects start apart, which is what keeps two agents from
        // contending for one suffix when they are creating different issues.
        let c = generate_id("proj", "a different thing", &[], 4).unwrap();
        assert_ne!(a, c);

        // And a different project does not inherit the same start from one seed.
        let d = generate_id("other", "write the thing", &[], 4).unwrap();
        assert_ne!(a, d);
        crate::process_env::clear_override(ID_SEED_ENV);
    }

    /// The subject deciding the start does not let a duplicate id out: two issues
    /// with one subject want the same suffix and the second walks past it.
    #[test]
    fn two_issues_with_one_subject_do_not_share_an_id() {
        crate::process_env::override_var(ID_SEED_ENV, Some("7"));
        let first = generate_id("proj", "same title", &[], 4).unwrap();
        let second = generate_id("proj", "same title", std::slice::from_ref(&first), 4).unwrap();
        assert_ne!(first, second);
        crate::process_env::clear_override(ID_SEED_ENV);
    }

    /// The seed moves the start, so a corpus is not stuck with one assignment.
    #[test]
    fn a_different_seed_mints_a_different_id() {
        crate::process_env::override_var(ID_SEED_ENV, Some("1"));
        let one = generate_id("proj", "subject", &[], 4).unwrap();
        crate::process_env::override_var(ID_SEED_ENV, Some("2"));
        let two = generate_id("proj", "subject", &[], 4).unwrap();
        crate::process_env::clear_override(ID_SEED_ENV);
        assert_ne!(one, two);
    }

    /// Project and subject are joined by a zero. A zero in the project is the
    /// same bytes as a zero in the subject, so that project is refused. A
    /// subject may still hold one: it is the title, and the minted id does not
    /// copy it.
    #[test]
    fn a_zero_byte_in_the_project_does_not_share_a_minted_suffix() {
        crate::process_env::override_var(ID_SEED_ENV, Some("1"));
        let split = generate_id("a\0b", "c", &[], 4);
        let other = generate_id("a", "b\0c", &[], 4);
        crate::process_env::clear_override(ID_SEED_ENV);
        match split {
            Ok(id) => {
                panic!("project with a zero byte minted {id:?}; other subject minted {other:?}")
            }
            Err(err) => assert_eq!(err.to_string(), "a project contains a zero byte"),
        }
        let other = other.expect("a subject may hold a zero byte");
        assert_eq!(other, "a-q183");
        assert!(!other.contains('\0'));
    }

    #[test]
    fn a_created_file_is_never_read_in_part() {
        assert_no_part_reads(create_file_atomically);
    }

    #[test]
    fn a_created_file_does_not_replace_one_that_exists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.org");
        create_file_atomically(&path, b"first").unwrap();
        assert!(create_file_atomically(&path, b"second").is_err());
        assert_eq!(fs::read(&path).unwrap(), b"first");
        let left: Vec<_> = fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(left.len(), 1, "a temporary was left behind");
    }

    /// How long a read gets to finish while a writer holds the issues lock or
    /// waits for it. A read that waits cannot finish in that time, and one
    /// that does not wait finishes in milliseconds.
    const HELD: std::time::Duration = std::time::Duration::from_secs(2);

    /// How long a test waits for a thread to reach a point it signals.
    const REACH: std::time::Duration = std::time::Duration::from_secs(10);

    /// A tracker with one project, `acme`, holding one issue, `acme-1a2b`.
    fn one_issue() -> (tempfile::TempDir, Layout) {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), "Software");
        let board = layout.project_issues_path("acme");
        fs::create_dir_all(board.parent().unwrap()).unwrap();
        fs::write(
            &board,
            "#+VISSUE: 1\n#+TODO: TODO | DONE\n\n\
             * TODO Work\n:PROPERTIES:\n:ID: acme-1a2b\n:END:\n",
        )
        .unwrap();
        (dir, layout)
    }

    /// Hold the issues lock of `board` on one thread, start `read` on
    /// another, and say whether `read` finished before the writer let go.
    /// `read` must succeed once it has.
    fn finishes_under_a_writer(board: &Path, read: impl FnOnce() -> Result<()> + Send) -> bool {
        use std::sync::mpsc;
        let (held_tx, held_rx) = mpsc::channel();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let (done_tx, done_rx) = mpsc::channel();
        std::thread::scope(|s| {
            let writer = s.spawn(move || {
                with_issues_lock(board, || {
                    held_tx.send(()).unwrap();
                    let _ = go_rx.recv_timeout(REACH);
                    Ok(())
                })
            });
            held_rx
                .recv_timeout(REACH)
                .expect("the writer never took the lock");
            let reader = s.spawn(move || {
                let out = read();
                let _ = done_tx.send(());
                out
            });
            let early = done_rx.recv_timeout(HELD).is_ok();
            go_tx.send(()).unwrap();
            writer.join().unwrap().unwrap();
            reader.join().unwrap().unwrap();
            early
        })
    }

    /// A text show waits for a writer that holds the issues lock of its
    /// project, as a seal or an unseal holds it while it moves the issue.
    #[test]
    fn a_show_waits_for_a_writer_on_its_project() {
        let (_dir, layout) = one_issue();
        let board = layout.project_issues_path("acme");
        let early = finishes_under_a_writer(&board, || {
            let text = crate::report::show(&layout, "acme-1a2b")?;
            assert!(text.contains("ID:       acme-1a2b"), "{text}");
            Ok(())
        });
        assert!(
            !early,
            "the show finished while a writer held the issues lock"
        );
    }

    /// The router lookup that `vissue show` runs first waits the same way.
    #[test]
    fn a_lookup_waits_for_a_writer_on_its_project() {
        let (_dir, layout) = one_issue();
        let board = layout.project_issues_path("acme");
        let early = finishes_under_a_writer(&board, || {
            let router = crate::router::Router::unrouted(layout.clone());
            let hit = router.find_by_id("acme-1a2b")?;
            assert_eq!(hit.project, "acme");
            Ok(())
        });
        assert!(
            !early,
            "the lookup finished while a writer held the issues lock"
        );
    }

    /// A reader that arrives while a writer waits for the issues lock runs
    /// after that writer, so readers that keep coming cannot starve it.
    #[test]
    fn a_waiting_writer_goes_before_a_reader_that_comes_after_it() {
        use std::sync::mpsc;
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("acme/issues.org");
        with_issues_lock(&board, || Ok(())).unwrap();
        let order = Mutex::new(Vec::new());
        let (first_in_tx, first_in_rx) = mpsc::channel();
        let (first_go_tx, first_go_rx) = mpsc::channel::<()>();
        let (turn_tx, turn_rx) = mpsc::channel();
        let (second_tx, second_rx) = mpsc::channel();
        let (board, log) = (&board, &order);
        let early = std::thread::scope(|s| {
            let first = s.spawn(move || {
                let _clear = hooks::set(move |at| {
                    if at == hooks::At::ReaderLocked {
                        first_in_tx.send(()).unwrap();
                        let _ = first_go_rx.recv_timeout(REACH);
                    }
                });
                with_issues_read_lock(board, || Ok(()))
            });
            first_in_rx
                .recv_timeout(REACH)
                .expect("the first reader never took the lock");
            let writer = s.spawn(move || {
                let _clear = hooks::set(move |at| {
                    if at == hooks::At::WriterTurn {
                        let _ = turn_tx.send(());
                    }
                });
                with_issues_lock(board, || {
                    log.lock().unwrap().push("writer");
                    Ok(())
                })
            });
            turn_rx
                .recv_timeout(REACH)
                .expect("the writer never took its turn");
            let second = s.spawn(move || {
                let out = with_issues_read_lock(board, || {
                    log.lock().unwrap().push("reader");
                    Ok(())
                });
                let _ = second_tx.send(());
                out
            });
            let early = second_rx.recv_timeout(HELD).is_ok();
            first_go_tx.send(()).unwrap();
            first.join().unwrap().unwrap();
            writer.join().unwrap().unwrap();
            second.join().unwrap().unwrap();
            early
        });
        assert!(
            !early,
            "a reader that came after a waiting writer went first"
        );
        assert_eq!(order.into_inner().unwrap(), ["writer", "reader"]);
    }
}
