//! Append-only per-issue files.
//!
//! `migrate-ledger` copies each heading out of `issues.org` once. Later notes
//! and field changes append a record to `PROJECT/issues/ID.org` and leave the
//! project file untouched. A read folds the records in order; a repeated field
//! keeps the last value.

use anyhow::{Context, anyhow};
use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use crate::error::Result;
use crate::ledger_board::TakenIn;
use crate::ledger_cache::CachedLoaded;
use crate::ledger_log::{self, Flaw, LEDGER_MARK, LOG_MARK, Piece, line_at, pieces, split_log};
use crate::model::{IssueHeading, LogEntry, parse_log_line};
use crate::store::IssueDoc;

/// Whether `issues.org` at `path` has been split into per-issue files.
#[must_use]
pub fn is_ledger(path: &Path) -> bool {
    marker_path(path).is_file()
}

/// Enable append-only per-issue ledger mode for a fresh or existing project
/// whose board is at `issues_org` by seeding `<project>/issues/.ledger` with
/// the current `issues.org` digest.
///
/// # Errors
///
/// Returns an error if `issues_org` cannot be read or `.ledger` cannot be written.
pub fn init_project_ledger(issues_org: &Path) -> Result<()> {
    let dir = issues_dir(issues_org);
    fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let bytes = if issues_org.exists() {
        fs::read(issues_org).with_context(|| format!("read {}", issues_org.display()))?
    } else {
        Vec::new()
    };
    let digest = board_digest(&bytes);
    write_marker(issues_org, &digest)
}

/// Replace the board of a split project, `old` with `new`, and keep the
/// stored digest in step.
///
/// A board that had already moved since the split keeps the digest it had, so
/// a later `migrate-ledger` still finds what it has not copied.
///
/// # Errors
///
/// Returns an error if the board or the marker cannot be written.
pub(crate) fn replace_board(issues_org: &Path, old: &str, new: &str) -> Result<()> {
    let in_step = marker_digest(issues_org)?.as_deref() == Some(&*board_digest(old.as_bytes()));
    crate::store::replace_file_atomically(issues_org, new)?;
    if in_step {
        write_marker(issues_org, &board_digest(new.as_bytes()))?;
    }
    Ok(())
}

pub(crate) fn ledger_file_path(issues_org: &Path, id: &str) -> PathBuf {
    issues_dir(issues_org).join(file_name(id))
}

/// One plaintext issue read from its own ledger file, without folding the
/// rest of the project.
///
/// `None` when the project is not a ledger, no file carries the id's name,
/// the file holds another id, or its records end in a tombstone. A caller
/// then reads the whole project as before. A file that a seal in another
/// process removes before it is read counts as missing: the seal wrote the
/// sealed directory first, so the read of the whole project finds the id.
/// Alongside the heading and its file comes the preamble copied into that
/// file, if it has one.
///
/// # Errors
///
/// Returns an error if the issue's file exists but cannot be read or does
/// not parse.
pub(crate) fn load_one(
    issues_org: &Path,
    id: &str,
) -> Result<Option<(IssueHeading, PathBuf, Option<String>)>> {
    if !is_ledger(issues_org) {
        return Ok(None);
    }
    let mut file = ledger_file_path(issues_org, id);
    let source = match fs::read_to_string(&file) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            // A nested board stores `Software/ljos-b007` as `ljos-b007.org`.
            // The percent-encoded name is still tried first.
            let Some(alt) = short_ledger_file(issues_org, id) else {
                return Ok(None);
            };
            file = alt;
            match fs::read_to_string(&file) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                read => read.with_context(|| format!("read {}", file.display()))?,
            }
        }
        read => read.with_context(|| format!("read {}", file.display()))?,
    };
    let loaded = parse_loaded(issues_org, &file, source)?;
    if loaded.tombstoned || loaded.heading.id != id {
        return Ok(None);
    }
    let preamble = copied_preamble(&loaded.source);
    Ok(Some((loaded.heading, loaded.file, preamble)))
}

/// The copied preamble of the first issue file, in the order the directory
/// lists them, whose `#+VISSUE_LEDGER:` line comes before its first heading
/// and has text before it.
///
/// This is the preamble a fold of the project takes, with one exception. A
/// file the fold cannot parse fails the fold, while this read skips it when
/// it cannot read that far, so a sibling whose body does not parse does not
/// fail a show.
///
/// [`load`] reads and parses every file to find it. This reads each file line
/// by line and stops at its `#+VISSUE_LEDGER:` line or its first heading,
/// whichever comes first. A file with neither is read to its end. Lines are
/// rejoined with `\n`, so on a CR LF file the text differs from the raw slice
/// the fold takes.
pub(crate) fn folded_preamble(issues_org: &Path) -> Option<String> {
    issue_files(issues_org)
        .ok()?
        .iter()
        .find_map(|file| preamble_head(file))
}

/// The preamble copied into `file`, or `None` when a heading sits above its
/// `#+VISSUE_LEDGER:` line. See [`preamble_head_from`].
fn preamble_head(file: &Path) -> Option<String> {
    preamble_head_from(std::io::BufReader::new(fs::File::open(file).ok()?))
}

/// The copied preamble at the top of `reader`, read line by line up to the
/// `#+VISSUE_LEDGER:` line. A heading line ends the search and drops what was
/// read, even when the mark sits lower, so the read stops at the mark or the
/// first heading, whichever comes first, or at the end when there is neither.
/// `None` when a heading comes first, the lines cannot be read that far, or
/// they carry no preamble.
fn preamble_head_from(reader: impl std::io::BufRead) -> Option<String> {
    let mut head = String::new();
    for line in reader.lines() {
        let line = line.ok()?;
        if let Some(at) = line.find(LEDGER_MARK) {
            head.push_str(&line[..at]);
            head.push_str(LEDGER_MARK);
            return copied_preamble(&head);
        }
        if crate::org::is_headline(&line) {
            return None;
        }
        head.push_str(&line);
        head.push('\n');
    }
    None
}

pub(crate) fn write_heading_file(doc: &IssueDoc, heading: &IssueHeading) -> Result<()> {
    let text = ledger_log::file_text(&doc.preamble, &heading.render());
    let file = ledger_file_path(&doc.path, &heading.id);
    if file.exists() {
        crate::store::replace_file_atomically(&file, &text)
    } else {
        write_new(&file, text.as_bytes())
    }
}

/// Split every project under `layout`.
///
/// A project whose board still matches the digest stored at copy time is
/// skipped. A board that changed after the copy is folded into the
/// per-issue files: a log line, field, or new heading that exists only on
/// the board is appended, and a field the ledger already moved is left
/// alone. An issue that only the ledger has was filed after the copy and
/// stays as it is. The same field changed on both sides is an error, which
/// names the issue; every other issue is caught up all the same.
/// `issues.org` is read and not written. `--dry-run` (`dry_run`) reports the
/// split and creates nothing.
///
/// # Errors
///
/// Returns an error if a project file cannot be read, a heading has no usable
/// line range, a ledger file cannot be created, or an issue changed on the
/// board and in the ledger.
pub fn migrate(layout: &crate::config::Layout, dry_run: bool) -> Result<String> {
    migrate_projects(layout, None, dry_run)
}

/// [`migrate`] for the project `only` names, or for every project.
///
/// # Errors
///
/// As [`migrate`].
pub fn migrate_projects(
    layout: &crate::config::Layout,
    only: Option<&str>,
    dry_run: bool,
) -> Result<String> {
    let run = |projects: &[String]| -> Result<String> {
        let boards: Vec<(String, PathBuf)> = projects
            .iter()
            .map(|project| (project.clone(), layout.project_issues_path(project)))
            .collect();
        let mut migration = Migration::new(&boards, dry_run)?;
        for (project, path) in &boards {
            if crate::store::project_selected(project, only) {
                migration.project(project, path)?;
            }
        }
        match only {
            Some(name) if migration.report.is_empty() => {
                Err(anyhow!("no project {name} to split").into())
            }
            _ => migration.finish(),
        }
    };
    if dry_run {
        return run(&crate::store::list_projects(layout)?);
    }
    // Every project stays locked until the last one is split, so a write of
    // one id waits for the split of the file it lives in whichever project
    // the id names.
    crate::store::with_all_issues_locks(layout, run)
}

/// Copy every project in `layouts` while holding their locks.
///
/// [`crate::report::show_all`] reads without the lock, so a note that lands
/// after one project's show and before that project's copy changes the later
/// show. This holds every project lock first, writes `dir/before.txt`, runs a
/// dry-run, copies, folds nothing (a board move under the lock is an error),
/// and writes `dir/after.txt`.
///
/// # Errors
///
/// Returns an error if a lock cannot be acquired, a project appears or
/// disappears while the locks are acquired, a board changes while its lock
/// is held, or a show or ledger file cannot be written.
pub fn migrate_frozen(layouts: &[&crate::config::Layout], dir: &Path) -> Result<String> {
    let mut projects: Vec<(String, PathBuf)> = Vec::new();
    for layout in layouts {
        for project in crate::store::list_projects(layout)? {
            let path = layout.project_issues_path(&project);
            projects.push((project, path));
        }
    }
    let paths: Vec<PathBuf> = projects.iter().map(|(_, path)| path.clone()).collect();
    let path_refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
    crate::store::with_issues_locks(&path_refs, || {
        let mut current = Vec::new();
        for layout in layouts {
            for project in crate::store::list_projects(layout)? {
                let path = layout.project_issues_path(&project);
                current.push((project, path));
            }
        }
        if current != projects {
            return Err(anyhow!("project set changed while acquiring locks").into());
        }
        fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        let mut before = String::new();
        for layout in layouts {
            before.push_str(&crate::report::show_all(layout)?);
        }
        write_proof(dir, "before.txt", &before)?;
        let run = |dry_run| {
            let mut migration = Migration::new(&projects, dry_run)?;
            for (project, path) in &projects {
                migration.project(project, path)?;
            }
            migration.finish()
        };
        write_proof(dir, "dry-run.txt", &run(true)?)?;
        write_proof(dir, "migrate.txt", &run(false)?)?;
        let catchup = run(false)?;
        if catchup
            .lines()
            .any(|line| !line.is_empty() && !line.contains("skipped"))
        {
            return Err(anyhow!("a board changed while its lock was held\n{catchup}").into());
        }
        write_proof(dir, "catchup.txt", &catchup)?;
        let mut after = String::new();
        for layout in layouts {
            after.push_str(&crate::report::show_all(layout)?);
        }
        write_proof(dir, "after.txt", &after)?;
        Ok(format!(
            "frozen: {} project(s), show bytes {} -> {}\n",
            projects.len(),
            before.len(),
            after.len()
        ))
    })
}

fn write_proof(dir: &Path, name: &str, text: &str) -> Result<()> {
    let path = dir.join(name);
    fs::write(&path, text).with_context(|| format!("write {}", path.display()))?;
    Ok(())
}

/// Fold the ledger for the project whose `issues.org` is `path`.
///
/// A record whose op this vissue does not know stays in its file as
/// written and is not applied; stderr names the op once per process.
///
/// # Errors
///
/// Returns an error if a ledger file cannot be read or a record does not parse.
pub fn load(project: &str, path: &Path) -> Result<IssueDoc> {
    let loaded = fold_all(path)?;
    let copied = loaded.iter().find_map(|item| item.preamble.clone());
    let mut shell = shell(project, path, copied)?;
    let mut ledger_files = BTreeMap::new();
    let mut headings = Vec::new();
    let mut plaintext_ids = BTreeSet::new();
    for item in loaded {
        plaintext_ids.insert(item.heading.id.clone());
        if item.tombstoned {
            continue;
        }
        ledger_files.insert(item.heading.id.clone(), item.file);
        headings.push(item.heading);
    }
    let mut sealed_ids = BTreeSet::new();
    let mut sealed_scopes = BTreeMap::new();
    let mut locked_sealed_ids = BTreeSet::new();
    load_sealed_headings(
        project,
        path,
        &plaintext_ids,
        &mut headings,
        &mut ledger_files,
        &mut sealed_ids,
        &mut sealed_scopes,
        &mut locked_sealed_ids,
    )?;
    headings.sort_by(|a, b| {
        a.line_start
            .cmp(&b.line_start)
            .then_with(|| a.id.cmp(&b.id))
    });
    shell.after = vec![String::new(); headings.len()];
    shell.headings = headings;
    shell.ledger_files = ledger_files;
    shell.sealed_ids = sealed_ids;
    shell.sealed_scopes = sealed_scopes;
    shell.locked_sealed_ids = locked_sealed_ids;
    Ok(shell)
}

/// The project whose board is `path` as a document without an issue. Its
/// preamble is `copied`, the one its per-issue files hold, else that of the
/// board, else the house preamble.
fn shell(project: &str, path: &Path, copied: Option<String>) -> Result<IssueDoc> {
    let filled = |text: &String| !text.is_empty();
    let preamble = copied.filter(filled).or_else(|| {
        let board = fs::read_to_string(path).ok()?;
        let board = IssueDoc::parse(project, path.to_path_buf(), &board).ok()?;
        Some(board.preamble).filter(filled)
    });
    let Some(preamble) = preamble else {
        return Ok(IssueDoc::empty(project, path.to_path_buf()));
    };
    let mut shell = IssueDoc::parse(project, path.to_path_buf(), &format!("{preamble}\n"))?;
    shell.tag_settings = crate::org::tag_settings_from_preamble(&preamble);
    shell.preamble = preamble;
    Ok(shell)
}

/// A split project as a create needs it: its settings and no issue.
///
/// A new issue gets a file of its own, so no other file has to be folded.
pub(crate) struct Head(IssueDoc);

impl Head {
    /// The head of the project whose board is `issues_org`, or `None` when
    /// the project is not split.
    ///
    /// # Errors
    ///
    /// Returns an error if the preamble does not parse.
    pub(crate) fn read(project: &str, issues_org: &Path) -> Result<Option<Self>> {
        if !is_ledger(issues_org) {
            return Ok(None);
        }
        let copied = folded_preamble(issues_org);
        Ok(Some(Self(shell(project, issues_org, copied)?)))
    }

    /// The settings, as a document that holds no issue.
    pub(crate) fn settings(&self) -> &IssueDoc {
        &self.0
    }

    /// Write `heading` to a file of its own and return the path of that file.
    ///
    /// # Errors
    ///
    /// Returns an error if the file exists or cannot be written.
    pub(crate) fn add(&self, heading: &IssueHeading) -> Result<PathBuf> {
        write_header(&self.0, heading)?;
        self.0.announce_write();
        Ok(ledger_file_path(&self.0.path, &heading.id))
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn load_sealed_headings(
    project: &str,
    issues_org: &Path,
    plaintext_ids: &BTreeSet<String>,
    headings: &mut Vec<IssueHeading>,
    ledger_files: &mut BTreeMap<String, PathBuf>,
    sealed_ids: &mut BTreeSet<String>,
    sealed_scopes: &mut BTreeMap<String, String>,
    locked_sealed_ids: &mut BTreeSet<String>,
) -> Result<()> {
    let ids = crate::sealed::list_sealed_ids(issues_org)?;
    for id in ids {
        if plaintext_ids.contains(&id) {
            continue;
        }
        let fold = match crate::sealed::load_sealed_ticket(issues_org, project, &id) {
            Ok(Some(fold)) => fold,
            Ok(None) => continue,
            Err(err) => {
                let dir = crate::sealed::sealed_dir(issues_org, &id);
                warn_corrupt_sealed(&id, &dir, &err);
                let count = crate::sealed::count_srec_files(issues_org, &id);
                let placeholder = crate::sealed::corrupt_placeholder_heading(&id, count);
                ledger_files.insert(id.clone(), dir);
                sealed_ids.insert(id.clone());
                sealed_scopes.insert(id.clone(), "corrupt".to_string());
                locked_sealed_ids.insert(id);
                headings.push(placeholder);
                continue;
            }
        };
        if fold.decrypted {
            if fold.tombstoned {
                continue;
            }
            if let Some(heading) = fold.heading {
                ledger_files.insert(id.clone(), fold.dir);
                sealed_ids.insert(id.clone());
                sealed_scopes.insert(id, fold.scope);
                headings.push(heading);
            }
        } else {
            let placeholder =
                crate::sealed::locked_placeholder_heading(&id, &fold.scope, fold.record_count);
            ledger_files.insert(id.clone(), fold.dir);
            sealed_ids.insert(id.clone());
            sealed_scopes.insert(id.clone(), fold.scope);
            locked_sealed_ids.insert(id);
            headings.push(placeholder);
        }
    }
    Ok(())
}

/// Name a corrupt sealed ticket once per process so one broken `.srec` chunk
/// degrades that ticket without aborting vault reads.
fn warn_corrupt_sealed(id: &str, dir: &Path, err: &crate::error::Error) {
    static WARNED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
    let mut warned = WARNED.lock().unwrap_or_else(PoisonError::into_inner);
    if warned.insert(format!("{}:{id}", dir.display())) {
        eprintln!(
            "[warn] sealed ticket {id} in {}: corrupt .srec ({err}); run `vissue secret verify {id}`",
            dir.display()
        );
    }
}

/// Commit any changes on encrypted-only tickets (`doc.sealed_ids` or existing
/// `.sealed/` ticket directories) as immutable `.srec` chunks.
pub(crate) fn commit_sealed_tickets(
    doc: &IssueDoc,
    plaintext_ids: &BTreeSet<String>,
) -> Result<()> {
    let disk_sealed_ids = crate::sealed::list_sealed_ids(&doc.path)?;
    if doc.sealed_ids.is_empty() && disk_sealed_ids.is_empty() {
        return Ok(());
    }
    let layout = crate::sealed::layout_for_issues_org(&doc.path)?;
    let default_scope = crate::config::VissueConfig::load(&layout)?
        .encryption
        .default_scope;

    for heading in &doc.headings {
        if !doc.sealed_ids.contains(&heading.id) {
            continue;
        }
        let existing = match crate::sealed::load_sealed_ticket(&doc.path, &doc.project, &heading.id)
        {
            Ok(existing) => existing,
            Err(err) => {
                if doc.locked_sealed_ids.contains(&heading.id)
                    && crate::sealed::is_corrupt_placeholder(heading)
                {
                    continue;
                }
                return Err(err);
            }
        };
        let scope = doc
            .sealed_scopes
            .get(&heading.id)
            .cloned()
            .or_else(|| existing.as_ref().map(|f| f.scope.clone()))
            .unwrap_or_else(|| default_scope.clone());
        match existing {
            Some(fold) if !fold.decrypted => {
                let placeholder = crate::sealed::locked_placeholder_heading(
                    &heading.id,
                    &fold.scope,
                    fold.record_count,
                );
                if *heading != placeholder {
                    return Err(anyhow!(
                        "{} is an encrypted ticket (scope={}) and no matching age identity is available; \
                         configure VISSUE_AGE_IDENTITY or ~/.config/vissue/age.key",
                        heading.id,
                        fold.scope
                    )
                    .into());
                }
            }
            Some(fold) if fold.tombstoned => {
                crate::sealed::write_ticket_replace(
                    &layout,
                    &doc.path,
                    &doc.project,
                    heading,
                    &scope,
                    fold.tips,
                )?;
            }
            Some(fold) if fold.heading.is_some() => {
                let old = fold.heading.as_ref().expect("checked");
                crate::sealed::write_ticket_diff(
                    &layout,
                    &doc.path,
                    &doc.project,
                    &scope,
                    old,
                    heading,
                    fold.tips,
                )?;
            }
            other => {
                let parents = other
                    .filter(|f| f.decrypted)
                    .map(|f| f.tips)
                    .unwrap_or_default();
                crate::sealed::write_ticket_snapshot(
                    &layout,
                    &doc.path,
                    &doc.project,
                    heading,
                    &doc.preamble,
                    &scope,
                    parents,
                )?;
            }
        }
    }

    for id in disk_sealed_ids {
        if plaintext_ids.contains(&id) {
            continue;
        }
        if doc.headings.iter().any(|h| h.id == id) {
            continue;
        }
        let Some(fold) = crate::sealed::load_sealed_ticket(&doc.path, &doc.project, &id)? else {
            continue;
        };
        if !fold.decrypted {
            return Err(anyhow!(
                "cannot remove encrypted ticket {id} (scope={}) without a matching age identity",
                fold.scope
            )
            .into());
        }
        if !fold.tombstoned && fold.heading.is_some() {
            crate::sealed::write_ticket_tombstone(
                &layout,
                &doc.path,
                &doc.project,
                &id,
                &fold.scope,
                fold.tips,
            )?;
        }
    }
    Ok(())
}

/// Append the difference between the on-disk ledger and `doc`.
///
/// Creates a header file for an id the ledger does not have. Opens no file
/// of an issue that `doc` leaves as it is, and does not open `issues.org`
/// for writing.
///
/// # Errors
///
/// Returns an error if the ledger cannot be read or a record cannot be appended.
pub fn commit(doc: &IssueDoc) -> Result<()> {
    let mut by_id: BTreeMap<String, CachedLoaded> = BTreeMap::new();
    let mut plaintext_ids: BTreeSet<String> = BTreeSet::new();
    for item in fold_all(&doc.path)? {
        let id = item.heading.id.clone();
        plaintext_ids.insert(id.clone());
        if by_id.insert(id.clone(), item).is_some() {
            return Err(anyhow!("duplicate ledger file for {id}").into());
        }
    }
    let mut kept: BTreeSet<&str> = BTreeSet::new();
    for heading in &doc.headings {
        kept.insert(&heading.id);
        if doc.sealed_ids.contains(&heading.id) {
            continue;
        }
        plaintext_ids.insert(heading.id.clone());
        let mut records = Vec::new();
        let Some(existing) = by_id.get(&heading.id) else {
            write_header(doc, heading)?;
            continue;
        };
        if existing.tombstoned {
            push_op(&mut records, "replace", &heading.render());
        } else {
            push_diff(&mut records, &existing.heading, heading);
        }
        if !records.is_empty() {
            let source = read_source(&existing.file)?;
            append(&existing.file, &source, &doc.preamble, &records)?;
        }
    }
    for (id, existing) in &by_id {
        if existing.tombstoned || kept.contains(id.as_str()) {
            continue;
        }
        let mut records = Vec::new();
        push_op(&mut records, "tombstone", "");
        let source = read_source(&existing.file)?;
        append(&existing.file, &source, &doc.preamble, &records)?;
    }
    commit_sealed_tickets(doc, &plaintext_ids)?;
    Ok(())
}

/// Merge three versions of one per-issue ledger file, for git's merge driver.
///
/// Each side is folded to its heading and the headings merge field by field
/// as a board does (see [`crate::merge`]). The result is ours as written plus
/// the records that turn ours into the merged heading, then each record of
/// theirs with an op this vissue does not know and ours lacks, as written.
/// The file stays append-only and ours is a prefix of it, unless ours has no
/// ledger head: then the result has one.
///
/// # Errors
///
/// A side that does not fold, a side that removed the issue, an empty base
/// (the same id added on both sides), or a result that does not fold back to
/// the merged heading.
pub fn merge_file(base: &str, ours: &str, theirs: &str) -> Result<crate::merge::Merged> {
    let fold = |label: &str, text: &str| -> Result<(IssueHeading, Vec<String>)> {
        let (left, log) = split_log(text);
        let doc = IssueDoc::parse("ledger", PathBuf::from("issues.org"), left)
            .map_err(|e| anyhow!("merge: the {label} side does not parse: {e}"))?;
        let mut heading = doc
            .headings
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("merge: the {label} side has no heading"))?;
        let log_line = line_at(text, text.len() - log.len());
        let (removed, opaque) = apply_records(&mut heading, log, &doc.preamble, label, log_line)
            .map_err(|e| anyhow!("merge: the {label} side does not fold: {e}"))?;
        if removed {
            return Err(anyhow!("merge: the {label} side removed the issue").into());
        }
        Ok((
            heading,
            opaque.iter().map(|kept| kept.record.to_string()).collect(),
        ))
    };
    if base.trim().is_empty() {
        return Err(
            anyhow!("merge: no common base; the same issue file was added on both sides").into(),
        );
    }
    let (o, _) = fold("base", base)?;
    let (a, mut held) = fold("ours", ours)?;
    let (b, carried) = fold("theirs", theirs)?;
    if o.id != a.id || o.id != b.id {
        return Err(anyhow!("merge: the three sides name different issues").into());
    }
    let (merged, clashes) = crate::merge::merge_one(&o, &a, &b);
    let mut text = ledger_log::headed(ours, "").unwrap_or_else(|| ours.to_string());
    if !text.ends_with('\n') {
        text.push('\n');
    }
    let mut buf = Vec::new();
    push_diff(&mut buf, &a, &merged);
    for record in carried {
        if let Some(at) = held.iter().position(|kept| *kept == record) {
            held.swap_remove(at);
            continue;
        }
        buf.extend_from_slice(record.as_bytes());
        if !record.ends_with('\n') {
            buf.push(b'\n');
        }
    }
    text.push_str(
        std::str::from_utf8(&buf).map_err(|e| anyhow!("merge: record is not text: {e}"))?,
    );
    let (mut back, _) = fold("merged", &text)?;
    // The file does not say in which order the properties are: a fold puts a
    // new one last, and the records of new ones are in the order of their names.
    back.property_order.clone_from(&merged.property_order);
    if back.render() != merged.render() {
        return Err(
            anyhow!("merge: the merged file does not fold back to the merged issue").into(),
        );
    }
    Ok(crate::merge::Merged {
        text,
        conflicts: clashes.len(),
    })
}

/// Whether `text` is a per-issue ledger file rather than a project board.
///
/// A ledger file that lacks its head still counts as one when it starts with
/// its heading and has records.
#[must_use]
pub fn is_ledger_text(text: &str) -> bool {
    ledger_log::is_ledger_text(text)
}

struct Loaded {
    file: PathBuf,
    source: String,
    heading: IssueHeading,
    tombstoned: bool,
}

/// Add `records` to `file`, whose text is `source`.
///
/// The file grows and keeps what it has. A file without a ledger head was
/// started by a person or another program: it is written again with the head
/// in place, so that every reader finds the log.
fn append(file: &Path, source: &str, preamble: &str, records: &[u8]) -> Result<()> {
    let Some(mut text) = ledger_log::headed(source, preamble) else {
        // A last line without its line break would swallow the first record.
        return if source.ends_with('\n') {
            append_record(file, records)
        } else {
            append_record(file, &[b"\n".as_slice(), records].concat())
        };
    };
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(std::str::from_utf8(records).map_err(|err| anyhow!("ledger record: {err}"))?);
    crate::store::replace_file_atomically(file, &text)
}

/// One run of `migrate-ledger` over the boards it was given.
struct Migration {
    dry_run: bool,
    /// The project that holds each per-issue file, by the name of the file.
    homes: BTreeMap<String, String>,
    report: String,
    /// Issues left as they were, each with the reason.
    clashes: Vec<String>,
}

impl Migration {
    fn new(boards: &[(String, PathBuf)], dry_run: bool) -> Result<Self> {
        let mut homes = BTreeMap::new();
        for (project, path) in boards {
            for file in issue_files(path)? {
                if let Some(name) = file.file_name().and_then(|name| name.to_str()) {
                    homes.insert(name.to_string(), project.clone());
                }
            }
        }
        Ok(Self {
            dry_run,
            homes,
            report: String::new(),
            clashes: Vec::new(),
        })
    }

    /// Split the board at `path`, or fold in what it gained since its split.
    fn project(&mut self, project: &str, path: &Path) -> Result<()> {
        let content =
            fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        let digest = board_digest(content.as_bytes());
        let done = if !is_ledger(path) {
            self.split(project, path, &content, &digest)?
        } else if marker_digest(path)?.as_deref() == Some(&*digest) {
            "already a ledger, skipped".to_string()
        } else {
            self.catch_up(project, path, &content, &digest)?
        };
        self.report.push_str(&format!("{project}: {done}\n"));
        Ok(())
    }

    fn split(&mut self, project: &str, path: &Path, content: &str, digest: &str) -> Result<String> {
        let doc = IssueDoc::parse(project, path.to_path_buf(), content)?;
        if self.dry_run {
            return Ok(format!("{} issue(s)", doc.headings.len()));
        }
        let dir = issues_dir(path);
        fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        for heading in &doc.headings {
            let slice = heading_bytes(content, heading)?;
            if slice.contains(LOG_MARK) {
                return Err(anyhow!("{} heading contains the ledger sentinel", heading.id).into());
            }
            let name = file_name(&heading.id);
            let file = dir.join(&name);
            if file.exists() {
                if read_source(&file)?.contains(LOG_MARK) {
                    continue;
                }
                return Err(anyhow!("partial ledger file {}", file.display()).into());
            }
            let text = ledger_log::file_text_at(
                &doc.preamble,
                heading.line_start,
                heading.line_end,
                &slice,
            );
            write_new(&file, text.as_bytes())?;
            self.homes.insert(name, project.to_string());
        }
        write_marker(path, digest)?;
        Ok(format!(
            "{} issue(s) -> {}",
            doc.headings.len(),
            dir.display()
        ))
    }

    /// Fold board writes that landed after the copy. The stored digest is the
    /// bytes the split read under the lock, so a note that landed before the
    /// copy is already in the ledger and a later note is the only mismatch.
    fn catch_up(
        &mut self,
        project: &str,
        path: &Path,
        content: &str,
        digest: &str,
    ) -> Result<String> {
        let board = IssueDoc::parse(project, path.to_path_buf(), content)?;
        let files = read_dir(path)?;
        let taken = TakenIn::read(path, content)?;
        let plan = CatchUp::plan(path, &board, &files, &self.homes, taken)?;
        if !self.dry_run {
            plan.apply(&board)?;
            if plan.clashes.is_empty() {
                write_marker(path, digest)?;
            }
        }
        for heading in &plan.copies {
            self.homes
                .insert(file_name(&heading.id), project.to_string());
        }
        let done = plan.report(self.dry_run);
        self.clashes.extend(plan.clashes);
        Ok(done)
    }

    fn finish(mut self) -> Result<String> {
        if self.dry_run {
            self.report.push_str("dry-run: wrote nothing\n");
        }
        if self.clashes.is_empty() {
            return Ok(self.report);
        }
        let left = format!(
            "{}{} issue(s) stay as they are; make the board and the ledger agree and run migrate-ledger again:\n  {}",
            self.report,
            self.clashes.len(),
            self.clashes.join("\n  ")
        );
        if self.dry_run {
            Ok(left + "\n")
        } else {
            Err(anyhow!(left).into())
        }
    }
}

/// What a board gained since the last run, and where it goes.
#[derive(Default)]
struct CatchUp<'a> {
    /// The headings that the runs so far took in, and then this one's.
    taken: TakenIn,
    /// Issues without a file.
    copies: Vec<&'a IssueHeading>,
    /// Files whose issue changed on the board, with the records that say so.
    updates: Vec<(&'a Loaded, Vec<u8>)>,
    /// How many issues only the ledger has, filed after the split.
    ledger_only: usize,
    /// Issues another project holds, each with the project.
    elsewhere: Vec<String>,
    /// Issues that changed on both sides, each with what did.
    clashes: Vec<String>,
}

impl<'a> CatchUp<'a> {
    fn plan(
        issues_org: &Path,
        board: &'a IssueDoc,
        files: &'a [Loaded],
        homes: &BTreeMap<String, String>,
        taken: TakenIn,
    ) -> Result<Self> {
        let by_id: BTreeMap<&str, &Loaded> = files
            .iter()
            .map(|item| (item.heading.id.as_str(), item))
            .collect();
        let sealed: BTreeSet<String> = crate::sealed::list_sealed_ids(issues_org)?
            .into_iter()
            .collect();
        let mut plan = Self {
            taken,
            ..Self::default()
        };
        // An older vissue that seals an issue leaves this copy of it. An issue
        // that only has sealed secrets keeps its file.
        for id in &sealed {
            if !by_id.contains_key(id.as_str()) {
                plan.taken.forget(id);
            }
        }
        let mut on_board = BTreeSet::new();
        for heading in &board.headings {
            let id = heading.id.as_str();
            if !on_board.insert(id) {
                plan.clashes.push(format!("{id}: twice on the board"));
            } else if let Some(existing) = by_id.get(id) {
                plan.update(issues_org, existing, heading)?;
            } else if sealed.contains(id) {
                // The sealed chunks hold the issue. A plaintext copy would
                // undo the seal.
            } else if let Some(home) = homes.get(&file_name(id)) {
                plan.elsewhere.push(format!("{id} has a file in {home}"));
            } else {
                plan.taken.forget(id);
                plan.copies.push(heading);
            }
        }
        plan.ledger_only = files
            .iter()
            .filter(|item| !item.tombstoned && !on_board.contains(item.heading.id.as_str()))
            .count();
        Ok(plan)
    }

    /// Queue what `heading`, as the board has it, adds to `existing`.
    ///
    /// The board and the file are two branches of one heading, so they merge
    /// as branches do in [`crate::merge`]. They part where the last run took
    /// the board in, and at the split for an issue that no run has touched.
    fn update(
        &mut self,
        issues_org: &Path,
        existing: &'a Loaded,
        heading: &IssueHeading,
    ) -> Result<()> {
        let snapshot = snapshot_heading(issues_org, &existing.source)?;
        let base = self.taken.heading(&heading.id).unwrap_or(&snapshot);
        if heading.render() == base.render() {
            // The board keeps every issue it had at the split, a removed or
            // refiled one too.
            return Ok(());
        }
        if existing.tombstoned {
            self.clashes.push(format!(
                "{}: tombstoned in the ledger and changed on the board",
                heading.id
            ));
            return Ok(());
        }
        let (merged, clashes) = crate::merge::merge_one(base, &existing.heading, heading);
        if !clashes.is_empty() {
            self.clashes.push(format!(
                "{}: {} changed on the board and in the ledger",
                heading.id,
                clashes.join(", ")
            ));
            return Ok(());
        }
        let mut records = Vec::new();
        push_diff(&mut records, &existing.heading, &merged);
        if !records.is_empty() {
            self.updates.push((existing, records));
        }
        self.taken.take_in(heading, &snapshot);
        Ok(())
    }

    /// Write the plan. The headings taken in come after the records: a run
    /// that ends in between is made up for by the next one, which finds the
    /// change on both sides.
    fn apply(&self, board: &IssueDoc) -> Result<()> {
        for heading in &self.copies {
            write_header(board, heading)?;
        }
        for (existing, records) in &self.updates {
            append(&existing.file, &existing.source, &board.preamble, records)?;
        }
        self.taken.write(board)
    }

    fn report(&self, dry_run: bool) -> String {
        let (copies, updates) = (self.copies.len(), self.updates.len());
        let mut text = match (copies + updates, dry_run) {
            (0, true) => "no heading to catch up".to_string(),
            (0, false) => "board digest recorded, no heading change".to_string(),
            (changed, true) => format!(
                "would catch up {changed} issue(s) from the board, {copies} new and {updates} changed"
            ),
            (changed, false) => format!(
                "caught up {changed} issue(s) from the board, {copies} new and {updates} changed"
            ),
        };
        if self.ledger_only > 0 {
            text.push_str(&format!("; {} only in the ledger", self.ledger_only));
        }
        for home in &self.elsewhere {
            text.push_str(&format!("\n  {home}, not copied"));
        }
        text
    }
}

fn snapshot_heading(issues_org: &Path, source: &str) -> Result<IssueHeading> {
    let (left, _) = split_log(source);
    let doc = IssueDoc::parse("ledger", issues_org.to_path_buf(), left)?;
    doc.headings
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("ledger snapshot has no heading").into())
}

fn board_digest(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn marker_digest(issues_org: &Path) -> Result<Option<String>> {
    let path = marker_path(issues_org);
    let text = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    let mut lines = text.lines();
    if lines.next() != Some("1") {
        return Ok(None);
    }
    Ok(lines
        .next()
        .filter(|line| line.len() == 64)
        .map(str::to_string))
}

fn write_marker(issues_org: &Path, digest: &str) -> Result<()> {
    let path = marker_path(issues_org);
    let body = format!("1\n{digest}\n");
    if path.is_file() {
        let mut file = OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&path)
            .with_context(|| format!("open {}", path.display()))?;
        file.write_all(body.as_bytes())
            .with_context(|| format!("write {}", path.display()))?;
        file.sync_all()
            .with_context(|| format!("sync {}", path.display()))?;
        return Ok(());
    }
    write_new(&path, body.as_bytes())
}

fn write_header(doc: &IssueDoc, heading: &IssueHeading) -> Result<()> {
    let text = ledger_log::file_text(&doc.preamble, &heading.render());
    write_new(&ledger_file_path(&doc.path, &heading.id), text.as_bytes())
}

fn heading_bytes(content: &str, heading: &IssueHeading) -> Result<String> {
    if heading.line_start == 0 || heading.line_end < heading.line_start {
        return Err(anyhow!("issue {} has no line range", heading.id).into());
    }
    let mut out = String::new();
    for (index, line) in content.lines().enumerate() {
        let number = index + 1;
        if number < heading.line_start {
            continue;
        }
        if number > heading.line_end {
            break;
        }
        out.push_str(line);
        out.push('\n');
    }
    if !out.starts_with("* ") {
        return Err(anyhow!(
            "issue {} slice at {}-{} does not start with a heading",
            heading.id,
            heading.line_start,
            heading.line_end
        )
        .into());
    }
    Ok(out)
}

/// The per-issue files of the project whose board is `issues_org`.
fn issue_files(issues_org: &Path) -> Result<Vec<PathBuf>> {
    let dir = issues_dir(issues_org);
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    for entry in fs::read_dir(&dir).with_context(|| format!("read {}", dir.display()))? {
        let path = entry?.path();
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| !name.starts_with('.') && name.ends_with(".org"))
        {
            files.push(path);
        }
    }
    Ok(files)
}

/// The id a per-issue file called `name` is named after.
pub(crate) fn file_id(name: &str) -> Option<String> {
    if name.starts_with('.') {
        return None;
    }
    decoded(name.strip_suffix(".org")?)
}

/// Every per-issue file of a project, folded. A file that has not changed
/// since it was last folded is not opened.
fn fold_all(issues_org: &Path) -> Result<Vec<CachedLoaded>> {
    let dir = issues_dir(issues_org);
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    crate::ledger_cache::read_dir_cached(&dir, |file| read_file_for_cache(issues_org, file))
}

fn read_dir(issues_org: &Path) -> Result<Vec<Loaded>> {
    let files = issue_files(issues_org)?;
    let setup_files = crate::org::current_or_new_setup_file_cache();
    files
        .into_par_iter()
        .map(|path| {
            crate::org::with_setup_file_cache(&setup_files, || read_file(issues_org, &path))
        })
        .collect()
}

fn read_source(file: &Path) -> Result<String> {
    Ok(fs::read_to_string(file).with_context(|| format!("read {}", file.display()))?)
}

/// Something in a per-issue file that does not fit, and where.
#[derive(Debug, Clone)]
pub(crate) struct Finding {
    pub(crate) file: PathBuf,
    line: usize,
    pub(crate) flaw: Flaw,
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}: {}", self.file.display(), self.line, self.flaw)
    }
}

/// What does not fit in the per-issue files of the project whose board is
/// `issues_org`, by file and line.
pub(crate) fn audit(issues_org: &Path) -> Result<Vec<Finding>> {
    let mut found = issue_files(issues_org)?
        .into_par_iter()
        .map(|file| {
            let finding = |(line, flaw)| Finding {
                file: file.clone(),
                line,
                flaw,
            };
            let source = read_source(&file)?;
            Ok(ledger_log::flaws(&source)
                .into_iter()
                .map(finding)
                .collect())
        })
        .collect::<Result<Vec<Vec<Finding>>>>()?
        .concat();
    found.sort_by(|a, b| (&a.file, a.line).cmp(&(&b.file, b.line)));
    Ok(found)
}

/// Write the per-issue files of a project without the flaws [`audit`] finds
/// and a program can mend, and return those flaws. A file without its head
/// gets `preamble`. `dry_run` writes nothing.
pub(crate) fn mend(issues_org: &Path, preamble: &str, dry_run: bool) -> Result<Vec<Finding>> {
    let mut found = audit(issues_org)?;
    found.retain(|finding| finding.flaw.is_mendable());
    if !dry_run {
        for finding in found.chunk_by(|a, b| a.file == b.file).map(|of| &of[0]) {
            let source = read_source(&finding.file)?;
            if let Some(text) = ledger_log::mended(&source, preamble) {
                crate::store::replace_file_atomically(&finding.file, &text)?;
            }
        }
    }
    Ok(found)
}

/// The issues that `board`, the text of `issues_org`, has and no per-issue
/// file does.
///
/// A program from before the split wrote them there. Until `migrate-ledger`
/// copies them no command finds them.
pub(crate) fn board_only(project: &str, issues_org: &Path, board: &str) -> Result<Vec<String>> {
    if marker_digest(issues_org)?.as_deref() == Some(&*board_digest(board.as_bytes())) {
        return Ok(Vec::new());
    }
    let doc = IssueDoc::parse(project, issues_org.to_path_buf(), board)?;
    Ok(doc
        .headings
        .into_iter()
        .map(|heading| heading.id)
        .filter(|id| !ledger_file_path(issues_org, id).exists())
        .collect())
}

/// One per-issue file, folded.
struct Folded {
    heading: IssueHeading,
    tombstoned: bool,
    /// Whether the fold took everything in the file, so that no later read
    /// has anything to say about it.
    whole: bool,
}

fn fold_file(issues_org: &Path, file: &Path, source: &str) -> Result<Folded> {
    let (above, log) = split_log(source);
    let doc = IssueDoc::parse("ledger", issues_org.to_path_buf(), above)
        .with_context(|| format!("parse {}", file.display()))?;
    // `#+VISSUE_LINES:` records the old board span. The heading's own
    // line numbers are where it sits in this file, which is what `show`
    // prints next to the path.
    let mut heading = doc
        .headings
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("no heading in {}", file.display()))?;
    let log_line = line_at(source, source.len() - log.len());
    let origin = file.display().to_string();
    let (tombstoned, opaque, flawed) =
        apply_records_tracked(&mut heading, log, &doc.preamble, &origin, log_line)?;
    for kept in &opaque {
        warn_opaque(kept.op, file);
    }
    Ok(Folded {
        heading,
        tombstoned,
        whole: opaque.is_empty() && !flawed,
    })
}

fn read_file_for_cache(
    issues_org: &Path,
    file: &Path,
) -> Result<crate::ledger_cache::ParsedForCache> {
    let source = read_source(file)?;
    let folded = fold_file(issues_org, file, &source)?;
    let preamble = copied_preamble(&source);
    let has_setupfile = preamble
        .as_deref()
        .is_some_and(|p| p.contains("SETUPFILE") || p.contains("setupfile"));
    Ok(crate::ledger_cache::ParsedForCache {
        entry: crate::ledger_cache::CachedLoaded {
            file: file.to_path_buf(),
            preamble,
            heading: folded.heading,
            tombstoned: folded.tombstoned,
        },
        cacheable: folded.whole && !has_setupfile,
    })
}

fn read_file(issues_org: &Path, file: &Path) -> Result<Loaded> {
    parse_loaded(issues_org, file, read_source(file)?)
}

fn parse_loaded(issues_org: &Path, file: &Path, source: String) -> Result<Loaded> {
    let folded = fold_file(issues_org, file, &source)?;
    Ok(Loaded {
        file: file.to_path_buf(),
        source,
        heading: folded.heading,
        tombstoned: folded.tombstoned,
    })
}

/// Name a flaw once per process. A command folds the same file more than once,
/// and one line is enough to say where it is.
fn warn_flaw(origin: &str, line: usize, flaw: &Flaw) {
    static WARNED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
    let mut warned = WARNED.lock().unwrap_or_else(PoisonError::into_inner);
    if warned.insert(format!("{origin}:{line}")) {
        eprintln!("[warn] {origin}:{line}: {flaw}{}", flaw.remedy());
    }
}

/// Name an op this vissue does not know, once per process. A sitting folds
/// the same files on every read, and one line is enough to say it.
fn warn_opaque(op: &str, file: &Path) {
    static WARNED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
    let mut warned = WARNED.lock().unwrap_or_else(PoisonError::into_inner);
    if warned.insert(op.to_string()) {
        eprintln!(
            "[warn] unknown ledger op {op} in {}: kept as written, not applied",
            file.display()
        );
    }
}

/// The preamble copied into a file: what stands above its `#+VISSUE_LEDGER:`
/// line, when no heading does.
fn copied_preamble(source: &str) -> Option<String> {
    let text = source[..source.find(LEDGER_MARK)?].trim_end();
    if text.is_empty() || text.lines().any(crate::org::is_headline) {
        None
    } else {
        Some(text.to_string())
    }
}

/// Add the entries of a `:LOGBOOK:` drawer that stands in the log, written
/// there before records existed, to the logbook of `heading`.
fn fold_logbook(heading: &mut IssueHeading, drawer: &str) {
    let entries: Vec<LogEntry> = drawer
        .lines()
        .skip(1)
        .take_while(|line| !line.trim().eq_ignore_ascii_case(":END:"))
        .filter(|line| !line.trim().is_empty())
        .map(parse_log_line)
        .collect();
    for entry in entries.into_iter().rev() {
        if !heading.logbook.contains(&entry) {
            heading.logbook.insert(0, entry);
        }
    }
}

/// A record whose op this vissue does not know, as written. A later vissue
/// may know it, so it is kept on disk and through a merge, and not folded.
#[derive(Debug)]
pub(crate) struct Opaque<'a> {
    op: &'a str,
    record: &'a str,
}

/// Fold `log` into `heading`. Returns whether the issue ends tombstoned and
/// the records this vissue could not fold.
pub(crate) fn apply_records<'a>(
    heading: &mut IssueHeading,
    log: &'a str,
    preamble: &str,
    origin: &str,
    log_line: usize,
) -> Result<(bool, Vec<Opaque<'a>>)> {
    let (tombstoned, opaque, _) = apply_records_tracked(heading, log, preamble, origin, log_line)?;
    Ok((tombstoned, opaque))
}

/// [`apply_records`], and whether anything in `log` did not fit.
fn apply_records_tracked<'a>(
    heading: &mut IssueHeading,
    log: &'a str,
    preamble: &str,
    origin: &str,
    log_line: usize,
) -> Result<(bool, Vec<Opaque<'a>>, bool)> {
    let mut tombstoned = false;
    let mut opaque = Vec::new();
    let mut flawed = false;
    for (at, piece) in pieces(log) {
        // A flaw does not stop the read: search, list and show would stop on
        // the whole project, and every later record would be lost.
        if let Some(flaw) = piece.flaw() {
            flawed = true;
            warn_flaw(origin, log_line + line_at(log, at) - 1, &flaw);
        }
        match piece {
            Piece::Record(record) => {
                match apply_one(
                    heading,
                    record.op,
                    record.payload,
                    preamble,
                    &mut tombstoned,
                ) {
                    Ok(true) => {}
                    Ok(false) => opaque.push(Opaque {
                        op: record.op,
                        record: record.text,
                    }),
                    // The count says this text was changed outside vissue.
                    // Where nothing can be read from it, the other records
                    // still count.
                    Err(_) if !record.fits() => {}
                    Err(err) => return Err(err),
                }
            }
            Piece::Drawer(drawer) => fold_logbook(heading, drawer),
            Piece::Cut(_) | Piece::Stray(_) => {}
        }
    }
    Ok((tombstoned, opaque, flawed))
}

/// Apply one record. `false` when this vissue does not know `op`.
fn apply_one(
    heading: &mut IssueHeading,
    op: &str,
    payload: &str,
    preamble: &str,
    tombstoned: &mut bool,
) -> Result<bool> {
    match op {
        "tombstone" => *tombstoned = true,
        "replace" => {
            *tombstoned = false;
            let parsed = heading_from_rendered(preamble, payload)?;
            let line_start = heading.line_start;
            let line_end = heading.line_end;
            *heading = parsed;
            heading.line_start = line_start;
            heading.line_end = line_end;
        }
        "state" => heading.state = payload.to_string(),
        "priority" => {
            if let Some(cookie) = payload.chars().next() {
                heading.priority = cookie;
            }
        }
        "title" => heading.title = payload.to_string(),
        "statistics" => {
            heading.statistics = if payload.is_empty() {
                None
            } else {
                Some(payload.to_string())
            };
        }
        "org-tags" => {
            heading.org_tags = if payload.is_empty() {
                Vec::new()
            } else {
                payload.lines().map(str::to_string).collect()
            };
        }
        "prop" => {
            let Some((key, value)) = payload.split_once('\n') else {
                return Err(anyhow!("prop record is missing a value").into());
            };
            if !heading
                .property_order
                .iter()
                .any(|existing| existing == key)
            {
                heading.property_order.push(key.to_string());
            }
            heading
                .properties
                .insert(key.to_string(), value.to_string());
        }
        "prop-del" => {
            heading.properties.remove(payload);
            heading.property_order.retain(|key| key != payload);
        }
        "body" => heading.body = payload.to_string(),
        "drawers" => heading.extra_drawers = split_drawers(payload),
        "log" => heading.logbook.insert(0, parse_log_line(payload)),
        "log-set" => {
            heading.logbook = payload
                .lines()
                .filter(|line| !line.trim().is_empty())
                .map(parse_log_line)
                .collect();
        }
        _ => return Ok(false),
    }
    Ok(true)
}

fn heading_from_rendered(preamble: &str, rendered: &str) -> Result<IssueHeading> {
    let text = format!("{}\n{rendered}", preamble.trim_end());
    let doc = IssueDoc::parse("ledger", PathBuf::new(), &text)?;
    doc.headings
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("replace record has no heading").into())
}

fn split_drawers(payload: &str) -> Vec<String> {
    let mut drawers = Vec::new();
    let mut current = String::new();
    for line in payload.lines() {
        current.push_str(line);
        current.push('\n');
        if line.trim().eq_ignore_ascii_case(":END:") {
            drawers.push(std::mem::take(&mut current));
        }
    }
    if !current.trim().is_empty() {
        drawers.push(current);
    }
    drawers
}

/// Join drawers so each `:END:` stays on its own line. A drawer built
/// without a trailing newline would otherwise glue onto the next name
/// (`:END::MERGE_CONFLICT:`), and the folded heading would not match.
fn join_drawers(drawers: &[String]) -> String {
    let mut out = String::new();
    for drawer in drawers {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(drawer);
    }
    out
}

pub(crate) fn push_diff(buf: &mut Vec<u8>, old: &IssueHeading, new: &IssueHeading) {
    if old.state != new.state {
        push_op(buf, "state", &new.state);
    }
    if old.priority != new.priority {
        push_op(buf, "priority", &new.priority.to_string());
    }
    if old.title != new.title {
        push_op(buf, "title", &new.title);
    }
    if old.statistics != new.statistics {
        push_op(buf, "statistics", new.statistics.as_deref().unwrap_or(""));
    }
    if old.org_tags != new.org_tags {
        push_op(buf, "org-tags", &new.org_tags.join("\n"));
    }
    push_props(buf, &old.properties, &new.properties);
    if old.extra_drawers != new.extra_drawers {
        push_op(buf, "drawers", &join_drawers(&new.extra_drawers));
    }
    if old.body != new.body {
        push_op(buf, "body", &new.body);
    }
    push_log_diff(buf, &old.logbook, &new.logbook);
}

fn push_props(buf: &mut Vec<u8>, old: &BTreeMap<String, String>, new: &BTreeMap<String, String>) {
    for (key, value) in new {
        if key == "ID" {
            continue;
        }
        if old.get(key) != Some(value) {
            push_op(buf, "prop", &format!("{key}\n{value}"));
        }
    }
    for key in old.keys() {
        if key != "ID" && !new.contains_key(key) {
            push_op(buf, "prop-del", key);
        }
    }
}

fn push_log_diff(buf: &mut Vec<u8>, old: &[LogEntry], new: &[LogEntry]) {
    if old == new {
        return;
    }
    if new.len() >= old.len() && new[new.len() - old.len()..] == *old {
        let added = &new[..new.len() - old.len()];
        for entry in added.iter().rev() {
            push_op(buf, "log", &entry.render());
        }
        return;
    }
    let mut block = String::new();
    for entry in new {
        block.push_str(&entry.render());
        block.push('\n');
    }
    push_op(buf, "log-set", &block);
}

pub(crate) fn push_op(buf: &mut Vec<u8>, op: &str, payload: &str) {
    buf.extend_from_slice(ledger_log::record_header(op, payload).as_bytes());
    buf.extend_from_slice(payload.as_bytes());
    buf.push(b'\n');
}

fn append_record(path: &Path, bytes: &[u8]) -> Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("open {}", path.display()))?;
    // One write(2) moves at most 2,147,479,552 bytes on Linux, so a longer
    // record takes several. The issues lock keeps other appenders out.
    file.write_all(bytes)
        .with_context(|| format!("append {}", path.display()))?;
    file.sync_data()
        .with_context(|| format!("sync {}", path.display()))?;
    Ok(())
}

/// A reader sees the new file whole or not at all, so a show never reads an
/// empty `issues/<id>.org` while an unseal writes it back.
fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    crate::store::create_file_atomically(path, bytes)
}

pub(crate) fn issues_dir(issues_org: &Path) -> PathBuf {
    issues_org
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("issues")
}

fn marker_path(issues_org: &Path) -> PathBuf {
    issues_dir(issues_org).join(".ledger")
}

/// `issues/<tail>.org` when `id` names a project with a slash.
///
/// `None` when `id` has no slash, so the encoded path is the only name.
fn short_ledger_file(issues_org: &Path, id: &str) -> Option<PathBuf> {
    let tail = id.rsplit(['/', '\\']).next()?;
    if tail.is_empty() || tail == id {
        return None;
    }
    let alt = issues_dir(issues_org).join(file_name(tail));
    let full = ledger_file_path(issues_org, id);
    (alt != full).then_some(alt)
}

fn file_name(id: &str) -> String {
    encoded(id) + ".org"
}

/// `id` as part of a file name: a byte that is no letter, digit, `-`, `_` or
/// `.` is written `%XX`.
pub(crate) fn encoded(id: &str) -> String {
    let mut name = String::new();
    for byte in id.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.') {
            name.push(byte as char);
        } else {
            name.push_str(&format!("%{byte:02X}"));
        }
    }
    name
}

/// The id that [`encoded`] wrote as `name`.
pub(crate) fn decoded(name: &str) -> Option<String> {
    if name.is_empty() {
        return None;
    }
    let bytes = name.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            if let Ok(val) = u8::from_str_radix(hex, 16) {
                out.push(val);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Layout;
    use crate::ops;
    use crate::report;
    use std::sync::{Arc, Barrier};
    use std::thread;

    const FIXTURE: &str = "\
#+TITLE: sample issues
#+VISSUE: 1
#+FILETAGS: :issues:sample:noexport:
#+TODO: TODO STARTED BLOCKED | DONE CANCELLED

* TODO [#C] First
:PROPERTIES:
:ID:         sample-aaaa
:CREATED:    [2026-10-04 Sun]
:END:
:LOGBOOK:
- Note: \"kept\" [2026-10-04 Sun 01:00]
:END:

Body one.

* STARTED [#A] Second
:PROPERTIES:
:ID:         sample-bbbb
:CREATED:    [2026-10-04 Sun]
:BLOCKED_BY: sample-aaaa
:END:

Body two.
";

    fn layout_with_fixture() -> (tempfile::TempDir, Layout) {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), "Software");
        let path = layout.project_issues_path("sample");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, FIXTURE).unwrap();
        (dir, layout)
    }

    const OTHER: &str = "\
#+TITLE: other issues
#+VISSUE: 1
#+TODO: TODO STARTED BLOCKED | DONE CANCELLED

* TODO [#B] Elsewhere
:PROPERTIES:
:ID:         other-zzzz
:END:
";

    /// Write a `sample-zzzz.org` that does not parse into the ledger of
    /// `sample`, so a fold of the whole project fails.
    fn break_a_sibling(layout: &Layout) {
        let board = layout.project_issues_path("sample");
        fs::write(
            issues_dir(&board).join("sample-zzzz.org"),
            "* TODO no id here\n:PROPERTIES:\n:END:\n",
        )
        .unwrap();
        assert!(
            IssueDoc::parse_file("sample", &board).is_err(),
            "the sibling must break a fold of the project for this test to say anything"
        );
    }

    /// A lookup reads the issue's own ledger file and no other file in the
    /// project: a sibling that does not parse fails a fold of the project,
    /// and does not fail the lookup. The heading is the one the fold gave.
    #[test]
    fn a_lookup_reads_the_issue_file_and_not_its_siblings() {
        let (_dir, layout) = layout_with_fixture();
        let board = layout.project_issues_path("sample");
        migrate(&layout, false).unwrap();
        let folded = IssueDoc::parse_file("sample", &board)
            .unwrap()
            .headings
            .into_iter()
            .find(|h| h.id == "sample-aaaa")
            .expect("in the fold");
        break_a_sibling(&layout);
        let (h, path, project) = crate::store::find_by_id(&layout, "sample-aaaa")
            .unwrap()
            .expect("found");
        assert_eq!(h, folded);
        assert_eq!(path, board);
        assert_eq!(project, "sample");
    }

    /// A show reads the issue's own file and the preamble copied into it,
    /// so a sibling that does not parse leaves the show as it was.
    #[test]
    fn a_show_reads_the_issue_file_and_not_its_siblings() {
        let (_dir, layout) = layout_with_fixture();
        migrate(&layout, false).unwrap();
        let shown = report::show(&layout, "sample-aaaa").unwrap();
        break_a_sibling(&layout);
        assert_eq!(report::show(&layout, "sample-aaaa").unwrap(), shown);
    }

    /// An id refiled out of the project it names leaves a tombstone under
    /// its name there. The lookup reads past it and finds the live heading
    /// in the project it moved to, as a fold of every project does.
    #[test]
    fn a_lookup_reads_past_a_tombstone_to_the_refiled_issue() {
        let (_dir, layout) = layout_with_fixture();
        let other = layout.project_issues_path("other");
        fs::create_dir_all(other.parent().unwrap()).unwrap();
        fs::write(&other, OTHER).unwrap();
        migrate(&layout, false).unwrap();
        ops::refile(&layout, "sample-aaaa", "other").unwrap();
        let board = layout.project_issues_path("sample");
        let file = issues_dir(&board).join(file_name("sample-aaaa"));
        assert!(read_file(&board, &file).unwrap().tombstoned);
        let (h, path, project) = crate::store::find_by_id(&layout, "sample-aaaa")
            .unwrap()
            .expect("found");
        assert_eq!(h.title, "First");
        assert_eq!(path, other);
        assert_eq!(project, "other");
        let shown = report::show(&layout, "sample-aaaa").unwrap();
        assert!(shown.contains("Project:  other"), "{shown}");
    }

    /// An id that names one ledger project and lives in another from the
    /// start is found by the scan. An id in another case and an id no
    /// project holds are not found, as before.
    #[test]
    fn a_lookup_by_an_id_that_names_another_project_scans() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), "Software");
        for (project, id) in [("home", "away-k9k9"), ("away", "away-other")] {
            let path = layout.project_issues_path(project);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(
                &path,
                format!(
                    "#+TODO: TODO STARTED BLOCKED | DONE CANCELLED\n\n* TODO [#B] Heading {id}\n:PROPERTIES:\n:ID:         {id}\n:END:\n"
                ),
            )
            .unwrap();
        }
        migrate(&layout, false).unwrap();
        assert!(is_ledger(&layout.project_issues_path("away")));
        let (h, _, project) = crate::store::find_by_id(&layout, "away-k9k9")
            .unwrap()
            .expect("found");
        assert_eq!(h.id, "away-k9k9");
        assert_eq!(project, "home");
        for missing in ["AWAY-K9K9", "away-none", "zzz-k9k9"] {
            assert!(
                crate::store::find_by_id(&layout, missing)
                    .unwrap()
                    .is_none(),
                "{missing}"
            );
        }
    }

    /// A file under one id's name that holds another id does not answer a
    /// lookup of the name: the scan runs, and finds no such id.
    #[test]
    fn a_file_named_for_one_id_holding_another_does_not_answer() {
        let (_dir, layout) = layout_with_fixture();
        migrate(&layout, false).unwrap();
        let board = layout.project_issues_path("sample");
        let dir = issues_dir(&board);
        fs::copy(
            dir.join(file_name("sample-bbbb")),
            dir.join(file_name("sample-cccc")),
        )
        .unwrap();
        assert!(
            crate::store::find_by_id(&layout, "sample-cccc")
                .unwrap()
                .is_none()
        );
        let (h, _, _) = crate::store::find_by_id(&layout, "sample-bbbb")
            .unwrap()
            .expect("found");
        assert_eq!(h.id, "sample-bbbb");
    }

    /// Per-issue files left behind in a project without the ledger marker
    /// are stale: the lookup and the show read the board.
    #[test]
    fn issue_files_without_the_marker_do_not_answer() {
        let (_dir, layout) = layout_with_fixture();
        migrate(&layout, false).unwrap();
        let board = layout.project_issues_path("sample");
        fs::remove_file(marker_path(&board)).unwrap();
        fs::write(&board, FIXTURE.replace("] First", "] First on the board")).unwrap();
        assert!(issues_dir(&board).join(file_name("sample-aaaa")).is_file());
        let (h, path, _) = crate::store::find_by_id(&layout, "sample-aaaa")
            .unwrap()
            .expect("found");
        assert_eq!(h.title, "First on the board");
        assert_eq!(path, board);
        let shown = report::show(&layout, "sample-aaaa").unwrap();
        assert!(shown.contains("Title:    First on the board"), "{shown}");
    }

    /// Rewrite the `#+FILETAGS` line in the ledger file of `id`, or drop it
    /// when `tags` is `None`. Migrate writes
    /// `#+FILETAGS: :issues:sample:noexport:`. A later call rewrites the line
    /// this helper already left. The rest of the copied preamble stays, so
    /// the file still carries one.
    fn set_filetags(layout: &Layout, id: &str, tags: Option<&str>) {
        let file = issues_dir(&layout.project_issues_path("sample")).join(file_name(id));
        let text = fs::read_to_string(&file).unwrap();
        let Some(current) = text.lines().find(|line| line.starts_with("#+FILETAGS:")) else {
            panic!("no #+FILETAGS line in {text}");
        };
        let line = format!("{current}\n");
        assert_eq!(text.matches(line.as_str()).count(), 1, "{text}");
        let new = tags.map_or_else(String::new, |tags| format!("#+FILETAGS: {tags}\n"));
        let text = text.replacen(&line, &new, 1);
        assert!(copied_preamble(&text).is_some(), "{text}");
        fs::write(&file, text).unwrap();
    }

    fn tags_line(shown: &str) -> Option<&str> {
        shown.lines().find(|line| line.starts_with("Tags:"))
    }

    /// A shown file whose copied preamble has `#+FILETAGS` prints those and
    /// not another file's.
    #[test]
    fn a_show_takes_the_issue_files_own_filetags() {
        let (_dir, layout) = layout_with_fixture();
        migrate(&layout, false).unwrap();
        set_filetags(&layout, "sample-aaaa", Some(":issues:sample:fromaaaa:"));
        set_filetags(&layout, "sample-bbbb", Some(":issues:sample:frombbbb:"));
        let shown = report::show(&layout, "sample-bbbb").unwrap();
        assert_eq!(
            tags_line(&shown),
            Some("Tags:     issues, sample, frombbbb"),
            "{shown}"
        );
        let shown = report::show(&layout, "sample-aaaa").unwrap();
        assert_eq!(
            tags_line(&shown),
            Some("Tags:     issues, sample, fromaaaa"),
            "{shown}"
        );
    }

    /// The Tags line a show prints for `sample-bbbb` when its copied preamble
    /// has no `#+FILETAGS` and `sample-aaaa` has `:fromaaaa:`: the fold's, which
    /// has those tags only when it took the preamble of `sample-aaaa`. The
    /// directory order decides that, so the tests read it off the fold.
    fn fold_tags(layout: &Layout, heading_tags: &[&str]) -> Option<String> {
        let board = layout.project_issues_path("sample");
        let folded = IssueDoc::parse_file("sample", &board).unwrap().preamble;
        let mut tags = heading_tags.to_vec();
        if folded.contains(":fromaaaa:") {
            tags.extend(["issues", "sample", "fromaaaa"]);
        }
        (!tags.is_empty()).then(|| format!("Tags:     {}", tags.join(", ")))
    }

    /// A shown file whose copied preamble has no `#+FILETAGS` prints the tags
    /// the fold prints, and no Tags line when no file has them, when each
    /// file has its `#+VISSUE_LEDGER:` line before its first heading.
    #[test]
    fn a_show_without_filetags_prints_the_tags_of_the_fold() {
        let (_dir, layout) = layout_with_fixture();
        migrate(&layout, false).unwrap();
        set_filetags(&layout, "sample-aaaa", Some(":issues:sample:fromaaaa:"));
        set_filetags(&layout, "sample-bbbb", None);
        let expected = fold_tags(&layout, &[]);
        let shown = report::show(&layout, "sample-bbbb").unwrap();
        assert_eq!(tags_line(&shown), expected.as_deref(), "{shown}");
        set_filetags(&layout, "sample-aaaa", None);
        let shown = report::show(&layout, "sample-bbbb").unwrap();
        assert_eq!(tags_line(&shown), None, "{shown}");
    }

    /// A heading tag on a file with no `#+FILETAGS` comes first, then any file
    /// tags the fold takes, as Org lists them, when each file has its
    /// `#+VISSUE_LEDGER:` line before its first heading.
    #[test]
    fn a_heading_tag_comes_before_the_file_tags_of_the_fold() {
        let (_dir, layout) = layout_with_fixture();
        migrate(&layout, false).unwrap();
        set_filetags(&layout, "sample-aaaa", Some(":issues:sample:fromaaaa:"));
        set_filetags(&layout, "sample-bbbb", None);
        let file = issues_dir(&layout.project_issues_path("sample")).join(file_name("sample-bbbb"));
        let text = fs::read_to_string(&file).unwrap();
        let heading = "* STARTED [#A] Second\n";
        assert_eq!(text.matches(heading).count(), 1, "{text}");
        fs::write(
            &file,
            text.replacen(heading, "* STARTED [#A] Second :ui:\n", 1),
        )
        .unwrap();
        let expected = fold_tags(&layout, &["ui"]);
        let shown = report::show(&layout, "sample-bbbb").unwrap();
        assert_eq!(tags_line(&shown), expected.as_deref(), "{shown}");
    }

    /// Siblings that fail the fold do not fail a show of a file without
    /// `#+FILETAGS` and do not change its tags. One has no
    /// `#+VISSUE_LEDGER:` line and bytes after its heading that are not text.
    #[test]
    fn a_broken_sibling_does_not_fail_a_show_without_filetags() {
        let (_dir, layout) = layout_with_fixture();
        migrate(&layout, false).unwrap();
        set_filetags(&layout, "sample-aaaa", Some(":issues:sample:fromaaaa:"));
        set_filetags(&layout, "sample-bbbb", None);
        let expected = fold_tags(&layout, &[]);
        break_a_sibling(&layout);
        let board = layout.project_issues_path("sample");
        fs::write(
            issues_dir(&board).join("sample-0000.org"),
            b"* TODO no id here\n:PROPERTIES:\n:END:\n\xff\xfe not text\n",
        )
        .unwrap();
        assert!(IssueDoc::parse_file("sample", &board).is_err());
        let shown = report::show(&layout, "sample-bbbb").unwrap();
        assert_eq!(tags_line(&shown), expected.as_deref(), "{shown}");
    }

    /// A file without the `#+VISSUE_LEDGER:` line is read no further than its
    /// first heading, and a file with it no further than that line.
    #[test]
    fn a_preamble_read_stops_at_the_mark_or_the_first_heading() {
        let head = "#+TITLE: s\n#+FILETAGS: :a:\n";
        let rest = "* TODO h\n:PROPERTIES:\n:END:\nbody\n";
        let mut bare = std::io::Cursor::new(format!("{head}{rest}"));
        assert_eq!(preamble_head_from(&mut bare), None);
        assert_eq!(bare.position(), (head.len() + "* TODO h\n".len()) as u64);
        let mut marked = std::io::Cursor::new(format!("{head}{LEDGER_MARK}\n{rest}"));
        assert_eq!(
            preamble_head_from(&mut marked).as_deref(),
            Some(head.trim_end())
        );
        assert_eq!(
            marked.position(),
            (head.len() + LEDGER_MARK.len() + 1) as u64
        );
    }

    /// A migrate keeps every project locked until its last split. While a
    /// reader has `sample` locked, the migrate waits there and keeps `other`,
    /// which sorts first, locked, so a show of an id in `other` waits too.
    /// Every file the split writes is written under both locks. Neither
    /// board is rewritten.
    #[test]
    fn a_migrate_keeps_every_project_locked_until_it_is_done() {
        use std::sync::mpsc;
        use std::time::Duration;
        const HELD: Duration = Duration::from_secs(2);
        const REACH: Duration = Duration::from_secs(10);
        let (_dir, layout) = layout_with_fixture();
        let other = layout.project_issues_path("other");
        fs::create_dir_all(other.parent().unwrap()).unwrap();
        fs::write(&other, OTHER).unwrap();
        let sample = layout.project_issues_path("sample");
        for path in [&other, &sample] {
            crate::store::with_issues_lock(path, || Ok(())).unwrap();
        }
        let (held_tx, held_rx) = mpsc::channel();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let (seen_tx, seen_rx) = mpsc::channel();
        let (layout, other, sample) = (&layout, &other, &sample);
        let (early, locked) = thread::scope(|s| {
            let reader = s.spawn(move || {
                crate::store::with_issues_read_lock(sample, || {
                    held_tx.send(()).unwrap();
                    let _ = go_rx.recv_timeout(REACH);
                    Ok(())
                })
            });
            held_rx
                .recv_timeout(REACH)
                .expect("the reader never took the lock");
            let writer = s.spawn(move || {
                let locked = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
                let _clear = {
                    let locked = std::rc::Rc::clone(&locked);
                    let boards = [other.clone(), sample.clone()];
                    crate::store::hooks::set(move |at| {
                        if at == crate::store::hooks::At::MidWrite {
                            locked.borrow_mut().push(
                                boards
                                    .iter()
                                    .all(|board| crate::store::issues_lock_is_held(board)),
                            );
                        }
                    })
                };
                migrate(layout, false).map(|_| locked.take())
            });
            thread::sleep(HELD);
            let probe = s.spawn(move || {
                let out = crate::store::with_issues_read_lock(other, || Ok(()));
                let _ = seen_tx.send(());
                out
            });
            let early = seen_rx.recv_timeout(HELD).is_ok();
            go_tx.send(()).unwrap();
            reader.join().unwrap().unwrap();
            let locked = writer.join().unwrap().unwrap();
            probe.join().unwrap().unwrap();
            (early, locked)
        });
        assert!(
            !early,
            "a show of other ran while the migrate waited for sample"
        );
        assert!(
            !locked.is_empty() && locked.iter().all(|held| *held),
            "the migrate wrote without both project locks: {locked:?}"
        );
        assert!(issues_dir(other).exists(), "other was not split");
        assert!(issues_dir(sample).exists(), "sample was not split");
    }

    #[test]
    fn migrate_show_reads_the_per_issue_file_and_a_note_appends_to_one_file() {
        let (_dir, layout) = layout_with_fixture();
        let path = layout.project_issues_path("sample");
        let before_a = report::show(&layout, "sample-aaaa").unwrap();
        let before_b = report::show(&layout, "sample-bbbb").unwrap();
        let original = fs::read(&path).unwrap();

        let planned = migrate(&layout, true).unwrap();
        assert!(planned.contains("dry-run: wrote nothing"), "{planned}");
        assert!(!issues_dir(&path).exists());
        assert_eq!(fs::read(&path).unwrap(), original);

        let done = migrate(&layout, false).unwrap();
        assert!(done.contains("2 issue"), "{done}");
        assert_eq!(fs::read(&path).unwrap(), original);
        let after_a = report::show(&layout, "sample-aaaa").unwrap();
        let after_b = report::show(&layout, "sample-bbbb").unwrap();
        assert_eq!(without_file(&after_a), without_file(&before_a));
        assert_eq!(without_file(&after_b), without_file(&before_b));
        assert_per_issue_file(&after_a, "sample-aaaa");
        assert_per_issue_file(&after_b, "sample-bbbb");

        let again = migrate(&layout, false).unwrap();
        assert!(again.contains("skipped"), "{again}");

        let files_before = snapshot(&issues_dir(&path));
        ops::note(&layout, "sample-aaaa", "ledger note").unwrap();
        assert_eq!(fs::read(&path).unwrap(), original);
        let changed = appended_files(&files_before, &snapshot(&issues_dir(&path)));
        assert_eq!(changed.len(), 1, "note touched {changed:?}");
        let noted = report::show(&layout, "sample-aaaa").unwrap();
        assert!(noted.contains("ledger note"), "{noted}");
        assert_eq!(
            without_log(&without_file(&noted)),
            without_log(&without_file(&after_a))
        );
        assert_per_issue_file(&noted, "sample-aaaa");

        let (heading, _, _) = crate::store::find_by_id(&layout, "sample-aaaa")
            .unwrap()
            .unwrap();
        assert!(
            heading
                .logbook
                .iter()
                .any(|entry| entry.note.as_deref() == Some("ledger note"))
        );
        assert!(
            heading
                .logbook
                .iter()
                .any(|entry| entry.note.as_deref() == Some("kept"))
        );
        assert_eq!(heading.state, "TODO");

        ops::update(
            &layout,
            "sample-bbbb",
            Some("BLOCKED"),
            Some('B'),
            None,
            None,
        )
        .unwrap();
        ops::update(&layout, "sample-bbbb", Some("TODO"), Some('C'), None, None).unwrap();
        let (second, _, _) = crate::store::find_by_id(&layout, "sample-bbbb")
            .unwrap()
            .unwrap();
        assert_eq!(second.state, "TODO");
        assert_eq!(second.priority, 'C');
        assert_eq!(fs::read(&path).unwrap(), original);
        let grown = fs::read(issues_dir(&path).join(file_name("sample-bbbb"))).unwrap();
        let text = String::from_utf8(grown).unwrap();
        assert!(text.contains("BLOCKED"), "{text}");
        assert!(text.contains("TODO"), "{text}");
        assert!(text.contains("%% priority 1\nB"), "{text}");
        assert!(text.contains("%% priority 1\nC"), "{text}");
    }

    #[test]
    fn close_appends_to_the_per_issue_file() {
        let (_dir, layout) = layout_with_fixture();
        let board = layout.project_issues_path("sample");
        let original = fs::read(&board).unwrap();
        migrate(&layout, false).unwrap();
        let store = issues_dir(&board).join(file_name("sample-aaaa"));
        let before = fs::read(&store).unwrap();
        ops::update(&layout, "sample-aaaa", Some("DONE"), None, None, None).unwrap();
        assert_eq!(fs::read(&board).unwrap(), original);
        let after = fs::read(&store).unwrap();
        assert!(after.starts_with(&before));
        assert!(after.len() > before.len());
        let shown = report::show(&layout, "sample-aaaa").unwrap();
        assert!(shown.contains("State:    DONE"), "{shown}");
        assert_per_issue_file(&shown, "sample-aaaa");
    }

    #[test]
    fn a_board_note_after_the_copy_is_folded_and_a_second_run_skips() {
        let (_dir, layout) = layout_with_fixture();
        let board = layout.project_issues_path("sample");
        migrate(&layout, false).unwrap();
        let marker = marker_path(&board);
        let sealed = fs::read_to_string(&marker).unwrap();
        let copied = board_digest(&fs::read(&board).unwrap());
        assert_eq!(sealed.lines().next(), Some("1"));
        assert_eq!(sealed.lines().nth(1), Some(copied.as_str()));

        ops::note(&layout, "sample-aaaa", "ledger note").unwrap();
        insert_log_line(&board, "- Note: \"from the board\" [2026-10-04 Sun 02:00]");
        let moved = fs::read(&board).unwrap();
        let store = issues_dir(&board).join(file_name("sample-aaaa"));
        let before = fs::read(&store).unwrap();

        let caught = migrate(&layout, false).unwrap();
        assert!(caught.contains("caught up 1 issue"), "{caught}");
        assert_eq!(fs::read(&board).unwrap(), moved);
        let after = fs::read(&store).unwrap();
        assert!(after.starts_with(&before));
        assert!(after.len() > before.len());
        let (heading, _, _) = crate::store::find_by_id(&layout, "sample-aaaa")
            .unwrap()
            .unwrap();
        let notes: Vec<_> = heading
            .logbook
            .iter()
            .filter_map(|entry| entry.note.clone())
            .collect();
        assert!(notes.iter().any(|note| note == "ledger note"), "{notes:?}");
        assert!(
            notes.iter().any(|note| note == "from the board"),
            "{notes:?}"
        );
        assert_eq!(
            notes.iter().filter(|note| note.as_str() == "kept").count(),
            1,
            "{notes:?}"
        );

        let again = migrate(&layout, false).unwrap();
        assert!(again.contains("skipped"), "{again}");
        assert_eq!(fs::read(&store).unwrap(), after);
        let sealed_after = board_digest(&moved);
        assert_eq!(
            fs::read_to_string(&marker).unwrap().lines().nth(1),
            Some(sealed_after.as_str())
        );
    }

    #[test]
    fn a_field_changed_on_the_board_and_in_the_ledger_is_not_sealed() {
        let (_dir, layout) = layout_with_fixture();
        let board = layout.project_issues_path("sample");
        migrate(&layout, false).unwrap();
        let marker = fs::read_to_string(marker_path(&board)).unwrap();
        ops::update(&layout, "sample-bbbb", Some("DONE"), None, None, None).unwrap();
        let text = fs::read_to_string(&board).unwrap();
        let text = text.replace("* STARTED [#A] Second", "* CANCELLED [#A] Second");
        fs::write(&board, &text).unwrap();

        let err = migrate(&layout, false).unwrap_err();
        assert!(
            err.to_string()
                .contains("state changed on the board and in the ledger"),
            "{err}"
        );
        assert_eq!(fs::read_to_string(marker_path(&board)).unwrap(), marker);
        assert_eq!(fs::read_to_string(&board).unwrap(), text);
        let shown = report::show(&layout, "sample-bbbb").unwrap();
        assert!(shown.contains("State:    DONE"), "{shown}");
    }

    /// A heading an older vissue adds to the board after the split.
    const LATE: &str = "\
* TODO [#B] Added on the board
:PROPERTIES:
:ID:         sample-cccc
:CREATED:    [2026-10-05 Mon]
:END:

Written by a program from before the split.
";

    fn append_to(board: &Path, text: &str) {
        let grown = fs::read_to_string(board).unwrap() + "\n" + text;
        fs::write(board, grown).unwrap();
    }

    fn has_issue(layout: &Layout, id: &str) -> bool {
        crate::store::find_by_id(layout, id).unwrap().is_some()
    }

    /// One issue on each side: the board gained one through an older vissue,
    /// and the ledger one through this one. The run copies the first and
    /// leaves the second, and `check` names the first until then.
    #[test]
    fn a_catch_up_copies_the_boards_issue_and_leaves_the_ledgers() {
        let (_dir, layout) = layout_with_fixture();
        let board = layout.project_issues_path("sample");
        migrate(&layout, false).unwrap();
        let quiet = ops::CreateOpts {
            quiet: true,
            ..Default::default()
        };
        let filed = ops::create(&layout, "sample", "Filed after the split", quiet).unwrap();
        let filed = filed.trim();
        assert_eq!(report::check(&layout).unwrap().errors, 0);
        append_to(&board, LATE);
        assert!(!has_issue(&layout, "sample-cccc"));
        let checked = report::check(&layout).unwrap();
        assert_eq!(checked.errors, 1, "{}", checked.text);
        assert!(
            checked.text.contains("1 issue(s) stand in")
                && checked.text.contains("sample-cccc first")
                && checked.text.contains("migrate-ledger --project sample"),
            "{}",
            checked.text
        );

        let before = snapshot(&issues_dir(&board));
        let planned = migrate(&layout, true).unwrap();
        assert!(planned.contains("would catch up 1 issue(s)"), "{planned}");
        assert_eq!(snapshot(&issues_dir(&board)), before);

        let caught = migrate(&layout, false).unwrap();
        assert!(caught.contains("caught up 1 issue(s)"), "{caught}");
        assert!(caught.contains("1 only in the ledger"), "{caught}");
        let shown = report::show(&layout, "sample-cccc").unwrap();
        assert!(shown.contains("from before the split"), "{shown}");
        assert!(has_issue(&layout, filed));
        assert_eq!(report::check(&layout).unwrap().errors, 0);
        let again = migrate(&layout, false).unwrap();
        assert!(again.contains("skipped"), "{again}");
    }

    /// `--project` reads and writes one project and needs one that exists.
    #[test]
    fn a_catch_up_of_one_project_leaves_the_others() {
        let (_dir, layout) = layout_with_fixture();
        let other = layout.project_issues_path("other");
        fs::create_dir_all(other.parent().unwrap()).unwrap();
        fs::write(&other, OTHER).unwrap();
        migrate(&layout, false).unwrap();
        append_to(&layout.project_issues_path("sample"), LATE);
        append_to(&other, &LATE.replace("sample-cccc", "other-cccc"));

        let caught = migrate_projects(&layout, Some("Sample"), false).unwrap();
        assert!(caught.contains("sample: caught up 1"), "{caught}");
        assert!(!caught.contains("other"), "{caught}");
        assert!(has_issue(&layout, "sample-cccc"));
        assert!(!has_issue(&layout, "other-cccc"));
        let err = migrate_projects(&layout, Some("nowhere"), false).unwrap_err();
        assert!(err.to_string().contains("no project nowhere"), "{err}");
    }

    /// An issue that changed on both sides is named and left. The others are
    /// caught up, and the run after the two agree finds nothing to do.
    #[test]
    fn a_clash_leaves_its_own_issue_and_no_other() {
        let (_dir, layout) = layout_with_fixture();
        let board = layout.project_issues_path("sample");
        migrate(&layout, false).unwrap();
        ops::update(&layout, "sample-bbbb", Some("DONE"), None, None, None).unwrap();
        append_to(&board, LATE);
        let text = fs::read_to_string(&board).unwrap();
        let moved = text.replace("* STARTED [#A] Second", "* CANCELLED [#A] Second");
        fs::write(&board, &moved).unwrap();

        let planned = migrate(&layout, true).unwrap();
        assert!(planned.contains("sample-bbbb: state changed"), "{planned}");
        let err = migrate(&layout, false).unwrap_err().to_string();
        assert!(err.contains("caught up 1 issue(s)"), "{err}");
        assert!(err.contains("sample-bbbb: state changed"), "{err}");
        assert!(has_issue(&layout, "sample-cccc"));
        assert!(migrate(&layout, false).is_err(), "the clash was sealed");

        fs::write(&board, &text).unwrap();
        migrate(&layout, false).unwrap();
        let shown = report::show(&layout, "sample-bbbb").unwrap();
        assert!(shown.contains("State:    DONE"), "{shown}");
        let again = migrate(&layout, false).unwrap();
        assert!(again.contains("skipped"), "{again}");
    }

    /// An older vissue claimed an issue on the board, cited a deed and took a
    /// ballot there. This one cited another deed and closed it. The two merge
    /// as two branches do: every deed, note and ballot stays, the close
    /// stands, and it settles the claim. The next run finds nothing to do.
    #[test]
    fn a_catch_up_merges_an_issue_that_both_sides_worked_on() {
        let (_dir, layout) = layout_with_fixture();
        let board = layout.project_issues_path("sample");
        migrate(&layout, false).unwrap();
        ops::deed(&layout, "sample-bbbb", &["deed-ledger".into()], &[]).unwrap();
        ops::update(&layout, "sample-bbbb", Some("DONE"), None, None, None).unwrap();
        let text = fs::read_to_string(&board).unwrap();
        let worked = text.replace(
            ":BLOCKED_BY: sample-aaaa\n:END:\n",
            ":BLOCKED_BY: sample-aaaa\n\
             :CLAIMED_BY: elsewhere\n\
             :CLAIMED_AT: [2026-10-05 Mon 09:00]\n\
             :DEEDS:      deed-board\n\
             :END:\n\
             :LOGBOOK:\n\
             - Note: \"on the board\" [2026-10-05 Mon 10:00]\n\
             :END:\n\
             :VOTES:\n\
             [2026-10-05 Mon] elsewhere: accept\n\
             :END:\n",
        );
        assert_ne!(worked, text);
        fs::write(&board, &worked).unwrap();

        let caught = migrate(&layout, false).unwrap();
        assert!(caught.contains("caught up 1 issue(s)"), "{caught}");
        let (heading, _, _) = crate::store::find_by_id(&layout, "sample-bbbb")
            .unwrap()
            .unwrap();
        assert_eq!(heading.state, "DONE");
        assert_eq!(heading.properties["DEEDS"], "deed-ledger deed-board");
        assert_eq!(heading.claimed_by(), None);
        let shown = report::show(&layout, "sample-bbbb").unwrap();
        assert!(shown.contains("on the board"), "{shown}");
        let ballots = ops::ballots(&layout, "sample-bbbb").unwrap();
        assert_eq!(ballots.len(), 1, "{ballots:?}");
        assert_eq!(ballots[0].agent, "elsewhere");
        assert_eq!(ballots[0].choice, "accept");
        let store = fs::read(issues_dir(&board).join(file_name("sample-bbbb"))).unwrap();

        fs::write(&board, worked + "\n").unwrap();
        let again = migrate(&layout, false).unwrap();
        assert!(again.contains("no heading change"), "{again}");
        assert_eq!(
            fs::read(issues_dir(&board).join(file_name("sample-bbbb"))).unwrap(),
            store
        );
    }

    /// An older vissue took the issue over on the board before this one closed
    /// it. The close settles the claim, so nothing is left for the next run.
    #[test]
    fn a_takeover_on_the_board_is_settled_by_a_close_in_the_ledger() {
        let (_dir, layout) = layout_with_fixture();
        let board = layout.project_issues_path("sample");
        let edges = ":BLOCKED_BY: sample-aaaa\n";
        let held = |who: &str, at: &str| {
            FIXTURE.replace(
                edges,
                &format!("{edges}:CLAIMED_BY: {who}\n:CLAIMED_AT: {at}\n"),
            )
        };
        fs::write(&board, held("axel", "[2026-10-05 Mon 09:00]")).unwrap();
        migrate(&layout, false).unwrap();
        ops::update(&layout, "sample-bbbb", Some("DONE"), None, None, None).unwrap();
        fs::write(&board, held("brio", "[2026-10-05 Mon 10:00]")).unwrap();

        migrate(&layout, false).unwrap();
        let (heading, _, _) = crate::store::find_by_id(&layout, "sample-bbbb")
            .unwrap()
            .unwrap();
        assert_eq!(heading.state, "DONE");
        assert_eq!(heading.claimed_by(), None);
        let again = migrate(&layout, false).unwrap();
        assert!(again.contains("skipped"), "{again}");
    }

    fn read_issue(layout: &Layout, id: &str) -> IssueHeading {
        let (heading, _, _) = crate::store::find_by_id(layout, id).unwrap().unwrap();
        heading
    }

    type Edit<'a> = &'a dyn Fn(&mut IssueHeading);

    fn edited(mut doc: IssueDoc, id: &str, edit: Edit) -> IssueDoc {
        edit(doc.headings.iter_mut().find(|h| h.id == id).unwrap());
        doc
    }

    /// Change `id` on the board, as an older vissue does after the split.
    fn on_board(board: &Path, id: &str, edit: Edit) {
        let text = fs::read_to_string(board).unwrap();
        let doc = IssueDoc::parse("sample", board.to_path_buf(), &text).unwrap();
        fs::write(board, edited(doc, id, edit).render_string()).unwrap();
    }

    /// Change `id` in its own file, as this vissue does.
    fn in_ledger(board: &Path, id: &str, edit: Edit) {
        let doc = IssueDoc::parse_file("sample", board).unwrap();
        edited(doc, id, edit).write().unwrap();
    }

    fn log_on_top(h: &mut IssueHeading, line: &str) {
        h.logbook.insert(0, parse_log_line(line));
    }

    /// A run takes a change on the board in, and the ledger undoes it. A later
    /// run, which another issue calls for, does not take it in again.
    #[test]
    fn a_board_change_that_the_ledger_undid_does_not_come_back() {
        let cases: [(&str, Edit, Edit, fn(&IssueHeading) -> bool); 5] = [
            (
                "a close",
                &|h| {
                    log_on_top(h, "- State \"DONE\" from \"TODO\" [2026-10-05 Mon 09:00]");
                    h.state = "DONE".to_string();
                    let at = "[2026-10-05 Mon 09:00]".to_string();
                    h.properties.insert("CLOSED".to_string(), at);
                },
                &|h| {
                    log_on_top(h, "- State \"TODO\" from \"DONE\" [2026-10-05 Mon 10:00]");
                    h.state = "TODO".to_string();
                    h.properties.remove("CLOSED");
                },
                |h| h.state == "TODO" && !h.properties.contains_key("CLOSED"),
            ),
            (
                "a tag",
                &|h| h.org_tags.push("urgent".to_string()),
                &|h| h.org_tags.clear(),
                |h| h.org_tags.is_empty(),
            ),
            (
                "a deed",
                &|h| {
                    let deed = "deed-board".to_string();
                    h.properties.insert("DEEDS".to_string(), deed);
                },
                &|h| {
                    h.properties.remove("DEEDS");
                },
                |h| !h.properties.contains_key("DEEDS"),
            ),
            (
                "a ballot",
                &|h| {
                    let ballot = ":VOTES:\n[2026-10-05 Mon] elsewhere: accept\n:END:\n";
                    h.extra_drawers.push(ballot.to_string());
                },
                &|h| h.extra_drawers.clear(),
                |h| h.extra_drawers.is_empty(),
            ),
            (
                "a title",
                &|h| h.title = "Renamed on the board".to_string(),
                &|h| h.title = "Renamed after that".to_string(),
                |h| h.title == "Renamed after that",
            ),
        ];
        for (what, change, undo, holds) in cases {
            let (_dir, layout) = layout_with_fixture();
            let board = layout.project_issues_path("sample");
            migrate(&layout, false).unwrap();
            on_board(&board, "sample-aaaa", change);
            let caught = migrate(&layout, false).unwrap();
            assert!(caught.contains("caught up 1 issue(s)"), "{what}: {caught}");
            in_ledger(&board, "sample-aaaa", undo);

            on_board(&board, "sample-bbbb", &|h| {
                log_on_top(h, "- Note: \"later\" [2026-10-05 Mon 11:00]");
            });
            let caught = migrate(&layout, false).unwrap();
            assert!(caught.contains("caught up 1 issue(s)"), "{what}: {caught}");
            let heading = read_issue(&layout, "sample-aaaa");
            assert!(holds(&heading), "{what} came back: {}", heading.render());

            // The next change on the board to the same issue does arrive.
            on_board(&board, "sample-aaaa", &|h| h.priority = 'A');
            migrate(&layout, false).unwrap();
            let heading = read_issue(&layout, "sample-aaaa");
            assert!(holds(&heading), "{what} came back: {}", heading.render());
            assert_eq!(heading.priority, 'A', "{what}");
        }
    }

    /// While one issue clashes the board counts as not caught up, and the run
    /// is made again and again. What the first one took in from the others
    /// stays taken in.
    #[test]
    fn a_clash_does_not_take_the_other_issues_in_again() {
        let (_dir, layout) = layout_with_fixture();
        let board = layout.project_issues_path("sample");
        migrate(&layout, false).unwrap();
        ops::update(&layout, "sample-bbbb", Some("DONE"), None, None, None).unwrap();
        on_board(&board, "sample-bbbb", &|h| {
            h.state = "CANCELLED".to_string()
        });
        on_board(&board, "sample-aaaa", &|h| {
            h.org_tags.push("urgent".to_string());
        });
        assert!(migrate(&layout, false).is_err());
        assert_eq!(read_issue(&layout, "sample-aaaa").org_tags, ["urgent"]);

        in_ledger(&board, "sample-aaaa", &|h| h.org_tags.clear());
        let err = migrate(&layout, false).unwrap_err().to_string();
        assert!(err.contains("sample-bbbb: state changed"), "{err}");
        assert!(read_issue(&layout, "sample-aaaa").org_tags.is_empty());
    }

    /// The headings taken in are in a file of their own. It is no issue to any
    /// reader, a dry run does not write it, and an issue that is on the board
    /// as it was at the split is not in it.
    #[test]
    fn the_headings_taken_in_are_no_issues() {
        let (_dir, layout) = layout_with_fixture();
        let board = layout.project_issues_path("sample");
        migrate(&layout, false).unwrap();
        let taken = issues_dir(&board).join(".board.org");
        let split = fs::read_to_string(&board).unwrap();
        on_board(&board, "sample-aaaa", &|h| h.title = "Renamed".to_string());
        migrate(&layout, true).unwrap();
        assert!(!taken.exists());
        migrate(&layout, false).unwrap();
        let text = fs::read_to_string(&taken).unwrap();
        assert!(text.contains("* TODO [#C] Renamed"), "{text}");
        assert!(!text.contains("sample-bbbb"), "{text}");
        assert!(!is_ledger_text(&text), "{text}");

        assert_eq!(report::check(&layout).unwrap().errors, 0);
        assert_eq!(issue_files(&board).unwrap().len(), 2);
        assert_eq!(load("sample", &board).unwrap().headings.len(), 2);
        assert_eq!(read_issue(&layout, "sample-aaaa").title, "Renamed");

        fs::write(&board, &split).unwrap();
        migrate(&layout, false).unwrap();
        assert_eq!(read_issue(&layout, "sample-aaaa").title, "First");
        let text = fs::read_to_string(&taken).unwrap();
        assert!(!text.contains("sample-aaaa"), "{text}");
    }

    /// A merge in git can leave the file undecided. The run says so and names
    /// the file. A line in an issue that only looks like a marker is no reason.
    #[test]
    fn a_conflict_in_the_headings_taken_in_is_named() {
        let (_dir, layout) = layout_with_fixture();
        let board = layout.project_issues_path("sample");
        migrate(&layout, false).unwrap();
        on_board(&board, "sample-aaaa", &|h| {
            h.body = "It said:\n\n<<<<<<< HEAD\n\nand stopped.".to_string();
        });
        migrate(&layout, false).unwrap();
        on_board(&board, "sample-aaaa", &|h| h.priority = 'A');
        migrate(&layout, false).unwrap();

        let taken = issues_dir(&board).join(".board.org");
        let text = fs::read_to_string(&taken).unwrap();
        on_board(&board, "sample-aaaa", &|h| h.priority = 'B');
        for damage in [">>>>>>> side\n", text.split_once("\n* ").unwrap().1] {
            let damage = damage.replace("TODO [#A]", "* TODO [#A]");
            fs::write(&taken, format!("{text}{damage}")).unwrap();
            let err = migrate(&layout, false).unwrap_err().to_string();
            assert!(err.contains(".board.org: "), "{err}");
            assert!(err.contains("delete the file"), "{err}");
        }
        fs::write(&taken, &text).unwrap();
        migrate(&layout, false).unwrap();
        assert_eq!(read_issue(&layout, "sample-aaaa").priority, 'B');
    }

    /// The board keeps an issue the ledger has moved to another project. A
    /// catch-up does not bring it back, and does not copy an issue that has a
    /// file in another project.
    #[test]
    fn a_catch_up_does_not_make_a_second_copy() {
        let (_dir, layout) = layout_with_fixture();
        let other = layout.project_issues_path("other");
        fs::create_dir_all(other.parent().unwrap()).unwrap();
        fs::write(&other, OTHER).unwrap();
        migrate(&layout, false).unwrap();
        ops::refile(&layout, "sample-aaaa", "other").unwrap();
        append_to(&layout.project_issues_path("sample"), LATE);
        append_to(&other, &LATE.replace("sample-cccc", "sample-bbbb"));

        let caught = migrate(&layout, false).unwrap();
        assert!(caught.contains("sample: caught up 1"), "{caught}");
        assert!(
            caught.contains("sample-bbbb has a file in sample, not copied"),
            "{caught}"
        );
        assert_eq!(report::check(&layout).unwrap().errors, 0);
        let (_, _, home) = crate::store::find_by_id(&layout, "sample-aaaa")
            .unwrap()
            .unwrap();
        assert_eq!(home, "other");
    }

    /// Replacing a board that matches the stored digest moves the digest
    /// along. Replacing one that had moved before keeps what the next run has
    /// to find.
    #[test]
    fn a_replaced_board_does_not_hide_what_was_not_copied() {
        let (_dir, layout) = layout_with_fixture();
        let board = layout.project_issues_path("sample");
        migrate(&layout, false).unwrap();
        let first = fs::read_to_string(&board).unwrap();
        let second = first.replace("Body one.", "Body.");
        replace_board(&board, &first, &second).unwrap();
        assert_eq!(fs::read_to_string(&board).unwrap(), second);
        assert_eq!(
            marker_digest(&board).unwrap(),
            Some(board_digest(second.as_bytes()))
        );

        append_to(&board, LATE);
        let moved = fs::read_to_string(&board).unwrap();
        let third = moved.replace("Body.", "Body one.");
        replace_board(&board, &moved, &third).unwrap();
        assert_eq!(
            board_only("sample", &board, &third).unwrap(),
            ["sample-cccc"]
        );
        migrate(&layout, false).unwrap();
        assert!(has_issue(&layout, "sample-cccc"));
    }

    /// Take the ledger head out of the file at `store`, as a program that
    /// writes only the heading leaves it.
    fn without_head(store: &Path) -> String {
        let text = fs::read_to_string(store).unwrap();
        let heading = text.find("* ").unwrap();
        let bare = text[heading..].replace(&format!("{LOG_MARK}\n"), "");
        assert!(!bare.contains("#+VISSUE"), "{bare}");
        bare
    }

    /// A file that another program started with the heading alone reads like
    /// any other, records and all. The next write gives it the head of its
    /// project.
    #[test]
    fn a_file_without_its_head_reads_whole_and_gets_one_with_the_next_write() {
        let (_dir, layout) = layout_with_fixture();
        let board = layout.project_issues_path("sample");
        migrate(&layout, false).unwrap();
        ops::note(&layout, "sample-aaaa", "from the log").unwrap();
        ops::update(&layout, "sample-aaaa", Some("STARTED"), None, None, None).unwrap();
        let store = issues_dir(&board).join(file_name("sample-aaaa"));
        let whole = report::show(&layout, "sample-aaaa").unwrap();
        fs::write(&store, without_head(&store)).unwrap();

        let without_place = |text: &str| -> String {
            without_file(text)
                .lines()
                .filter(|line| !line.starts_with("Tags:"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let shown = report::show(&layout, "sample-aaaa").unwrap();
        assert_eq!(without_place(&shown), without_place(&whole));
        assert!(!shown.contains("%% "), "{shown}");
        let checked = report::check(&layout).unwrap();
        assert_eq!(checked.errors, 1, "{}", checked.text);
        assert!(
            checked.text.contains("sample-aaaa.org:")
                && checked
                    .text
                    .contains("records without a #+VISSUE_LEDGER_LOG: line")
                && checked.text.contains("`vissue normalize` repairs it"),
            "{}",
            checked.text
        );

        ops::note(&layout, "sample-aaaa", "after the head").unwrap();
        let text = fs::read_to_string(&store).unwrap();
        assert!(ledger_log::flaws(&text).is_empty(), "{text}");
        assert!(text.starts_with("#+TITLE: sample issues\n"), "{text}");
        let shown = report::show(&layout, "sample-aaaa").unwrap();
        for part in [
            "State:    STARTED",
            "from the log",
            "after the head",
            "Body one.",
        ] {
            assert!(shown.contains(part), "{part}: {shown}");
        }
        assert_eq!(report::check(&layout).unwrap().errors, 0);
    }

    /// The first record of a file that lost its last line break goes on a
    /// line of its own.
    #[test]
    fn a_record_does_not_glue_onto_a_line_without_its_break() {
        let (_dir, layout) = layout_with_fixture();
        let board = layout.project_issues_path("sample");
        migrate(&layout, false).unwrap();
        let store = issues_dir(&board).join(file_name("sample-aaaa"));
        for note in ["behind the mark", "behind a record"] {
            let text = fs::read_to_string(&store).unwrap();
            fs::write(&store, text.trim_end()).unwrap();
            ops::note(&layout, "sample-aaaa", note).unwrap();
            let shown = report::show(&layout, "sample-aaaa").unwrap();
            assert!(shown.contains(note), "{shown}");
            let text = fs::read_to_string(&store).unwrap();
            assert!(ledger_log::flaws(&text).is_empty(), "{text}");
            assert!(text.contains(&format!("\n{LOG_MARK}\n%% ")), "{text}");
        }
    }

    /// Text shortened by hand keeps its old count. Nothing after it is lost,
    /// `check` names it with both counts, and `normalize` writes the count
    /// and changes nothing a reader sees.
    #[test]
    fn a_count_that_does_not_fit_is_named_and_normalized() {
        let (_dir, layout) = layout_with_fixture();
        let board = layout.project_issues_path("sample");
        migrate(&layout, false).unwrap();
        ops::note(&layout, "sample-aaaa", "a note with a long tail").unwrap();
        ops::update(&layout, "sample-aaaa", Some("DONE"), None, None, None).unwrap();
        let store = issues_dir(&board).join(file_name("sample-aaaa"));
        let long = fs::read_to_string(&store).unwrap();
        fs::write(&store, long.replace(" with a long tail", "")).unwrap();

        let shown = report::show(&layout, "sample-aaaa").unwrap();
        assert!(shown.contains("State:    DONE"), "{shown}");
        assert!(shown.contains("Note: \"a note\""), "{shown}");
        let checked = report::check(&layout).unwrap();
        assert_eq!(checked.errors, 1, "{}", checked.text);
        let note = "- Note: \"a note\" [2026-10-04 Sun 01:00]".len();
        let said = format!("the log record says {} bytes and has {note}", note + 17);
        assert!(checked.text.contains(&said), "{}", checked.text);

        let damaged = fs::read(&store).unwrap();
        let planned = ops::normalize(&layout, Some("sample"), true).unwrap();
        assert!(planned.contains("would mend"), "{planned}");
        assert!(planned.contains(&said), "{planned}");
        assert_eq!(fs::read(&store).unwrap(), damaged);
        let done = ops::normalize(&layout, Some("sample"), false).unwrap();
        assert!(done.contains("mended"), "{done}");
        assert_eq!(report::check(&layout).unwrap().errors, 0);
        assert_eq!(report::show(&layout, "sample-aaaa").unwrap(), shown);
        let again = ops::normalize(&layout, Some("sample"), false).unwrap();
        assert!(again.contains(": 0/2 file(s) changed"), "{again}");
    }

    /// Both sides of a merge may lack the head. The merged file has one and
    /// folds to the merged issue.
    #[test]
    fn a_merge_of_files_without_a_head_writes_one() {
        let (_dir, layout) = layout_with_fixture();
        let board = layout.project_issues_path("sample");
        migrate(&layout, false).unwrap();
        ops::note(&layout, "sample-aaaa", "on both sides").unwrap();
        let store = issues_dir(&board).join(file_name("sample-aaaa"));
        let base = without_head(&store);
        let with = |op: &str, payload: &str| {
            let mut records = base.clone().into_bytes();
            push_op(&mut records, op, payload);
            String::from_utf8(records).unwrap()
        };
        assert!(is_ledger_text(&base));
        let merged = merge_file(&base, &with("priority", "A"), &with("state", "DONE")).unwrap();
        assert_eq!(merged.conflicts, 0);
        assert!(
            ledger_log::flaws(&merged.text).is_empty(),
            "{}",
            merged.text
        );
        fs::write(&store, &merged.text).unwrap();
        let shown = report::show(&layout, "sample-aaaa").unwrap();
        assert!(shown.contains("State:    DONE"), "{shown}");
        assert!(shown.contains("[#A]"), "{shown}");
        assert!(shown.contains("on both sides"), "{shown}");
    }

    /// What a damaged record holds is not worth the project: a `replace`
    /// whose text is no heading is passed over when its count does not fit.
    #[test]
    fn a_damaged_record_that_does_not_parse_does_not_stop_the_read() {
        let (_dir, layout) = layout_with_fixture();
        let board = layout.project_issues_path("sample");
        migrate(&layout, false).unwrap();
        let store = issues_dir(&board).join(file_name("sample-aaaa"));
        append_record(&store, b"%% replace 900\nno heading\n%% state 4\nDONE\n").unwrap();
        let doc = IssueDoc::parse_file("sample", &board).unwrap();
        let states: Vec<&str> = doc.headings.iter().map(|h| h.state.as_str()).collect();
        assert_eq!(states, ["DONE", "STARTED"]);
    }

    #[test]
    fn show_under_a_held_lock_matches_apart_from_the_file() {
        let (dir, layout) = layout_with_fixture();
        let proof = dir.path().join("proof");
        let report = migrate_frozen(&[&layout], &proof).unwrap();
        assert!(report.contains("frozen:"), "{report}");
        let before = fs::read_to_string(proof.join("before.txt")).unwrap();
        let after = fs::read_to_string(proof.join("after.txt")).unwrap();
        assert_eq!(without_file(&after), without_file(&before));
        assert!(
            before
                .lines()
                .any(|line| line.starts_with("File:") && line.contains("issues.org")),
            "{before}"
        );
        let files: Vec<_> = after
            .lines()
            .filter(|line| line.starts_with("File:"))
            .collect();
        assert!(
            files
                .iter()
                .any(|line| line.contains("issues/sample-aaaa.org")),
            "{files:?}"
        );
        assert!(
            files
                .iter()
                .any(|line| line.contains("issues/sample-bbbb.org")),
            "{files:?}"
        );
        assert!(
            files.iter().all(|line| !line.contains("issues.org")),
            "{files:?}"
        );
        let dry = fs::read_to_string(proof.join("dry-run.txt")).unwrap();
        assert!(dry.contains("dry-run: wrote nothing"), "{dry}");
        assert!(
            issues_dir(&layout.project_issues_path("sample"))
                .join(".ledger")
                .is_file()
        );
        let catchup = fs::read_to_string(proof.join("catchup.txt")).unwrap();
        assert!(catchup.contains("skipped"), "{catchup}");
        assert!(!catchup.contains("caught up"), "{catchup}");
    }

    fn without_file(text: &str) -> String {
        text.lines()
            .filter(|line| !line.starts_with("File:"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The files that changed between two snapshots, each checked to have
    /// grown by an append rather than been rewritten.
    fn appended_files(
        before: &BTreeMap<PathBuf, Vec<u8>>,
        after: &BTreeMap<PathBuf, Vec<u8>>,
    ) -> Vec<PathBuf> {
        let mut changed = Vec::new();
        for (file, bytes) in after {
            let previous = before.get(file).map(Vec::as_slice).unwrap_or(b"");
            if previous != bytes.as_slice() {
                assert!(
                    bytes.starts_with(previous),
                    "{} rewrote existing bytes",
                    file.display()
                );
                changed.push(file.clone());
            }
        }
        changed
    }

    /// `show` up to its logbook section, which a note is meant to change.
    fn without_log(text: &str) -> String {
        text.split("\n\nLog (").next().unwrap_or(text).to_string()
    }

    fn assert_per_issue_file(text: &str, id: &str) {
        let file = text
            .lines()
            .find(|line| line.starts_with("File:"))
            .unwrap_or("");
        assert!(
            file.contains(&format!("issues/{id}.org")),
            "show did not name the per-issue file: {file}"
        );
        assert!(
            !file.contains("issues.org"),
            "show still names the project board: {file}"
        );
    }

    #[test]
    fn two_threads_appending_notes_both_land() {
        let (_dir, layout) = layout_with_fixture();
        migrate(&layout, false).unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let mut handles = Vec::new();
        for text in ["alpha note", "beta note"] {
            let layout = layout.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                barrier.wait();
                ops::note(&layout, "sample-aaaa", text).unwrap();
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let (heading, _, _) = crate::store::find_by_id(&layout, "sample-aaaa")
            .unwrap()
            .unwrap();
        let notes: Vec<_> = heading
            .logbook
            .iter()
            .filter_map(|entry| entry.note.clone())
            .collect();
        assert!(notes.iter().any(|note| note == "alpha note"), "{notes:?}");
        assert!(notes.iter().any(|note| note == "beta note"), "{notes:?}");
    }

    #[test]
    fn legacy_logbook_drawers_preserve_entries_and_later_ledger_records() {
        let doc = IssueDoc::parse("sample", PathBuf::new(), FIXTURE).unwrap();
        let mut heading = doc.headings.into_iter().next().unwrap();
        let mut log = Vec::new();
        push_op(&mut log, "state", "STARTED");
        log.extend_from_slice(
            b":LOGBOOK:\n- Note: \"first legacy\" [2026-10-04 Sun 02:00]\n- Note: \"second legacy\" [2026-10-04 Sun 01:30]\n- Note: \"kept\" [2026-10-04 Sun 01:00]\n:END:\n",
        );
        push_op(
            &mut log,
            "log",
            "- Note: \"after drawer\" [2026-10-04 Sun 03:00]",
        );
        push_op(&mut log, "state", "DONE");

        let log = String::from_utf8(log).unwrap();
        assert!(
            !apply_records(&mut heading, &log, "", "sample-aaaa.org", 1)
                .unwrap()
                .0
        );
        assert_eq!(heading.state, "DONE");
        let notes: Vec<_> = heading
            .logbook
            .iter()
            .filter_map(|entry| entry.note.as_deref())
            .collect();
        assert_eq!(
            notes,
            ["after drawer", "first legacy", "second legacy", "kept"]
        );
    }

    #[test]
    fn a_conflict_marker_is_skipped_and_the_later_record_applies() {
        let doc = IssueDoc::parse("sample", PathBuf::new(), FIXTURE).unwrap();
        let mut heading = doc.headings.into_iter().next().unwrap();
        let (tombstoned, _) = apply_records(
            &mut heading,
            "<<<<<<< conflict\n%% state 4\nDONE\n",
            "",
            "sample-aaaa.org",
            1,
        )
        .unwrap();
        assert!(!tombstoned);
        assert_eq!(heading.state, "DONE");
    }

    #[test]
    fn a_logbook_line_is_skipped_and_the_later_record_applies() {
        let heading = || {
            IssueDoc::parse("sample", PathBuf::new(), FIXTURE)
                .unwrap()
                .headings
                .into_iter()
                .next()
                .unwrap()
        };
        for log in [
            ":LOGBOOK:\n%% state 4\nDONE\n",
            " :LOGBOOK:\n%% state 4\nDONE\n",
        ] {
            let mut issue = heading();
            let (tombstoned, _) =
                apply_records(&mut issue, log, "", "issues/sample-aaaa.org", 20).unwrap();
            assert!(!tombstoned, "{log:?}");
            assert_eq!(issue.state, "DONE", "{log:?}");
        }
    }

    /// A record from a later vissue, with an op this one does not know.
    const FUTURE: &str = "%% deeds-add 9\ndeed-file\n";

    #[test]
    fn an_op_from_a_later_vissue_is_kept_and_the_file_round_trips() {
        let (_dir, layout) = layout_with_fixture();
        let board = layout.project_issues_path("sample");
        migrate(&layout, false).unwrap();
        let store = issues_dir(&board).join(file_name("sample-aaaa"));
        let mut later = FUTURE.as_bytes().to_vec();
        push_op(&mut later, "state", "DONE");
        append_record(&store, &later).unwrap();
        let written = fs::read(&store).unwrap();

        let shown = report::show(&layout, "sample-aaaa").unwrap();
        assert!(shown.contains("State:    DONE"), "{shown}");
        let other = report::show(&layout, "sample-bbbb").unwrap();
        assert!(other.contains("State:    STARTED"), "{other}");

        IssueDoc::parse_file("sample", &board)
            .unwrap()
            .write()
            .unwrap();
        assert_eq!(fs::read(&store).unwrap(), written);

        ops::note(&layout, "sample-aaaa", "after the later op").unwrap();
        let grown = fs::read(&store).unwrap();
        assert!(grown.starts_with(&written));
        let shown = report::show(&layout, "sample-aaaa").unwrap();
        assert!(shown.contains("after the later op"), "{shown}");
    }

    /// A claim and then a blocker, whose names sort the other way around, on
    /// one side and a note on the other.
    #[test]
    fn a_merge_takes_new_properties_in_any_order() {
        let (_dir, layout) = layout_with_fixture();
        let board = layout.project_issues_path("sample");
        let third = "* TODO [#B] Third\n:PROPERTIES:\n:ID:         sample-cccc\n:END:\n";
        fs::write(&board, format!("{FIXTURE}\n{third}")).unwrap();
        migrate(&layout, false).unwrap();
        let store = issues_dir(&board).join(file_name("sample-aaaa"));
        let base = fs::read_to_string(&store).unwrap();
        ops::note(&layout, "sample-aaaa", "on one side").unwrap();
        let noted = fs::read_to_string(&store).unwrap();
        fs::write(&store, &base).unwrap();
        ops::update(&layout, "sample-aaaa", Some("STARTED"), None, None, None).unwrap();
        ops::update(
            &layout,
            "sample-aaaa",
            None,
            None,
            Some("sample-cccc"),
            None,
        )
        .unwrap();
        let claimed = fs::read_to_string(&store).unwrap();

        for (ours, theirs) in [(&noted, &claimed), (&claimed, &noted)] {
            let merged = merge_file(&base, ours, theirs).unwrap();
            assert_eq!(merged.conflicts, 0);
            fs::write(&store, &merged.text).unwrap();
            let shown = report::show(&layout, "sample-aaaa").unwrap();
            for part in ["on one side", "STARTED", "sample-cccc"] {
                assert!(shown.contains(part), "{part}: {shown}");
            }
            let (heading, _, _) = crate::store::find_by_id(&layout, "sample-aaaa")
                .unwrap()
                .unwrap();
            assert!(heading.claimed_by().is_some(), "{shown}");
        }
    }

    #[test]
    fn a_merge_keeps_their_record_with_an_op_this_vissue_does_not_know() {
        let (_dir, layout) = layout_with_fixture();
        let board = layout.project_issues_path("sample");
        migrate(&layout, false).unwrap();
        let base = fs::read_to_string(issues_dir(&board).join(file_name("sample-aaaa"))).unwrap();
        let mut ours = base.clone().into_bytes();
        push_op(&mut ours, "state", "STARTED");
        let ours = String::from_utf8(ours).unwrap();
        let theirs = format!("{base}{FUTURE}");

        let merged = merge_file(&base, &ours, &theirs).unwrap();
        assert_eq!(merged.conflicts, 0);
        assert_eq!(merged.text, format!("{ours}{FUTURE}"));
        let again = merge_file(&base, &merged.text, &theirs).unwrap();
        assert_eq!(again.text, merged.text);
    }

    /// The most one write(2) moves on Linux, `MAX_RW_COUNT`: `INT_MAX`
    /// rounded down to a 4 KiB page. Asked for 2,147,487,744 bytes, one
    /// write on 6.12 wrote this many.
    const ONE_WRITE: usize = 2_147_479_552;

    #[test]
    #[ignore = "writes and folds a record over 2 GiB; run with --ignored"]
    fn a_replace_longer_than_one_write_stores_and_reads_back() {
        let (_dir, layout) = layout_with_fixture();
        let board = layout.project_issues_path("sample");
        migrate(&layout, false).unwrap();
        let mut doc = IssueDoc::parse_file("sample", &board).unwrap();
        let mut long = doc.headings.remove(0);
        doc.after.remove(0);
        doc.write().unwrap();

        // Long lines keep the parse to a few million lines; the length
        // that matters is the record's.
        let line = ["a long note"; 80].join(" ");
        let lines = ONE_WRITE / line.len() + 1;
        let id = long.id.clone();
        long.body = format!("{line}\n").repeat(lines);
        let mut doc = IssueDoc::parse_file("sample", &board).unwrap();
        doc.headings.insert(0, long);
        doc.after.insert(0, String::new());
        doc.write().unwrap();
        drop(doc);

        let store = issues_dir(&board).join(file_name(&id));
        assert!(fs::metadata(&store).unwrap().len() > ONE_WRITE as u64);
        let back = IssueDoc::parse_file("sample", &board).unwrap();
        let read = back
            .headings
            .iter()
            .find(|heading| heading.id == id)
            .unwrap();
        assert_eq!(read.body.lines().count(), lines);
        assert!(read.body.lines().all(|got| got == line));
    }

    fn insert_log_line(path: &Path, line: &str) {
        let text = fs::read_to_string(path).unwrap();
        let needle = ":LOGBOOK:\n";
        let pos = text.find(needle).unwrap() + needle.len();
        let mut next = String::new();
        next.push_str(&text[..pos]);
        next.push_str(line);
        next.push('\n');
        next.push_str(&text[pos..]);
        fs::write(path, next).unwrap();
    }

    fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut out = BTreeMap::new();
        let entries = fs::read_dir(dir).unwrap();
        for entry in entries {
            let path = entry.unwrap().path();
            if path.is_file() {
                out.insert(path.clone(), fs::read(&path).unwrap());
            }
        }
        out
    }

    #[test]
    fn a_new_issue_file_is_never_read_in_part() {
        crate::store::assert_no_part_reads(write_new);
    }
}
