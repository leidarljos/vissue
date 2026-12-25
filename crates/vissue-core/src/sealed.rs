//! Selective per-ticket encryption and appendable immutable secrets.
//!
//! Instead of rewriting one monolithic encrypted file per edit (which causes
//! quadratic git object-store bloat and guaranteed binary merge conflicts),
//! each encrypted ticket edit or secret append writes one new immutable `.srec`
//! chunk under `<project>/issues/<id>.sealed/<ts_ms>-<rec_id12>.srec`.
//!
//! Three per-ticket modes coexist in the same project:
//! 1. Plaintext ticket (`issues/<id>.org` only).
//! 2. Plaintext ticket with appendable encrypted secrets (`issues/<id>.org` +
//!    `issues/<id>.sealed/*.srec` carrying `secret_add`/`secret_revoke`).
//! 3. Selectively encrypted ticket (`issues/<id>.sealed/*.srec` only, with no
//!    plaintext `issues/<id>.org` file).

use age::secrecy::ExposeSecret;
use anyhow::{Context, anyhow};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::{IN_REPO_DIR, Layout, VissueConfig};
use crate::error::{Error, Result};
use crate::ledger;
use crate::model::IssueHeading;
use crate::store::{
    IssueDoc, find_by_id, list_projects, replace_file_atomically, with_all_issues_locks,
    with_id_locks,
};

/// Current outer envelope and inner payload wire version.
pub const ENVELOPE_VERSION: u32 = 1;

/// Hard upper size bound (512 KiB) for any single `.srec` file on disk.
pub const MAX_SREC_FILE_BYTES: usize = 512 * 1024;

/// Placeholder TODO state shown when an encrypted ticket cannot be decrypted
/// because no matching identity key is available on this machine.
pub const LOCKED_STATE: &str = "SEALED";

/// Property marker placed on synthesized locked-ticket placeholder headings.
pub const LOCKED_PROP: &str = "VISSUE_SEALED";

/// Property naming the encryption scope on synthesized locked placeholders.
pub const SCOPE_PROP: &str = "VISSUE_SEALED_SCOPE";

/// Default prefix used by `vissue init --in-repo`.
pub const IN_REPO_PREFIX: &str = "projects";

static RECORD_SEQ: AtomicU64 = AtomicU64::new(1);

/// Outer unencrypted JSON envelope stored in each `.srec` file.
///
/// Only minimal routing metadata is exposed outside the AEAD ciphertext:
/// wire version, opaque record id, scope name, and recipient-set fingerprint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    /// Wire format version (currently `1`).
    pub v: u32,
    /// Opaque 24-hex record identifier (verified equal to `inner.record_id`).
    pub id: String,
    /// Recipient scope name (verified equal to `inner.scope`).
    pub scope: String,
    /// 16-hex SHA-256 prefix of the canonical sorted recipient list.
    pub r_fp: String,
    /// Base64-encoded binary `age` ciphertext authenticating the inner JSON.
    pub ct: String,
}

/// Kind of immutable record stored inside an `.srec` payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordKind {
    /// Full org heading snapshot for an encrypted ticket.
    TicketSnapshot,
    /// Incremental ledger diff ops (`%% op len\n...\n`) for an encrypted ticket.
    TicketOp,
    /// Appendable encrypted secret attached to a ticket.
    SecretAdd,
    /// Tombstone revoking a secret label or specific record id.
    SecretRevoke,
}

/// Secret payload inside a [`RecordKind::SecretAdd`] record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretPayload {
    /// Logical secret label (e.g., `api-token`, `db-url`, `tls-cert`).
    pub label: String,
    /// MIME content type (`text/plain; charset=utf-8` or `application/octet-stream`).
    pub content_type: String,
    /// `"utf8"` or `"base64"`.
    pub encoding: String,
    /// Encoded payload (or chunk slice when `part` is present).
    pub data: String,
    /// Lowercase hex SHA-256 digest of the unencoded bytes (full payload when chunked).
    pub sha256: String,
    /// Unencoded byte length (full payload when chunked).
    pub bytes: usize,
}

/// Multi-part descriptor splitting payloads larger than `max_chunk_bytes` across
/// multiple immutable `.srec` chunks so no file ever approaches 512 KiB.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartInfo {
    /// Shared 24-hex identifier linking all parts of one logical record.
    pub group_id: String,
    /// Zero-based part index (`0..total`).
    pub index: usize,
    /// Total number of parts in the group.
    pub total: usize,
    /// SHA-256 hex digest of the complete reassembled payload bytes.
    pub full_sha256: String,
    /// Byte length of the complete reassembled payload.
    pub full_bytes: usize,
}

/// Authenticated inner payload encrypted with `age`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InnerRecord {
    /// Wire version (must equal [`ENVELOPE_VERSION`]).
    pub v: u32,
    /// Bound issue id (must match directory owner on decrypt).
    pub issue_id: String,
    /// Bound project name (must match project directory on decrypt).
    pub project: String,
    /// Bound recipient scope (must match `Envelope::scope`).
    pub scope: String,
    /// Unique 24-hex record id (invariant across `rekey`).
    pub record_id: String,
    /// Milliseconds since UNIX epoch when created.
    pub ts_ms: i64,
    /// Identity string of the author who wrote this record.
    pub author: String,
    /// Causal parent `record_id`s seen at write time (Merkle-CRDT DAG).
    #[serde(default)]
    pub parents: Vec<String>,
    /// Record variant.
    pub kind: RecordKind,
    /// Optional org preamble stored with [`RecordKind::TicketSnapshot`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preamble: Option<String>,
    /// Full rendered org heading (or base64 chunk when `part` is `Some`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heading_org: Option<String>,
    /// Encoded ledger ops (or base64 chunk when `part` is `Some`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ops: Option<String>,
    /// Secret payload when `kind == RecordKind::SecretAdd`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<SecretPayload>,
    /// Multi-part metadata when the payload was split across chunks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part: Option<PartInfo>,
    /// Label or `record_id` targeted by [`RecordKind::SecretRevoke`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoke_target: Option<String>,
    /// Optional human reason recorded on [`RecordKind::SecretRevoke`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoke_reason: Option<String>,
    /// Length-bucketing padding ignored on read.
    #[serde(default, rename = "_pad", skip_serializing_if = "String::is_empty")]
    pub pad: String,
}

/// One folded secret entry recovered from an issue's `.sealed/` log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoldedSecret {
    /// Logical secret label.
    pub label: String,
    /// Logical record id (or `group_id` for multi-part secrets).
    pub record_id: String,
    /// Timestamp in milliseconds since UNIX epoch.
    pub ts_ms: i64,
    /// Author identity that appended this secret.
    pub author: String,
    /// Encryption scope name.
    pub scope: String,
    /// MIME content type.
    pub content_type: String,
    /// Unencoded byte count.
    pub bytes: usize,
    /// Lowercase hex SHA-256 digest of `value`.
    pub sha256: String,
    /// Decrypted secret bytes.
    pub value: Vec<u8>,
    /// Whether a subsequent causal `SecretRevoke` revoked this entry.
    pub revoked: bool,
    /// Record id of the revoking record, if revoked.
    pub revoked_by: Option<String>,
    /// Optional revocation reason, if revoked.
    pub revoke_reason: Option<String>,
    /// Number of `.srec` chunks backing this entry (`1` for single-chunk).
    pub part_count: usize,
}

/// Result of folding `<project>/issues/<id>.sealed/`.
#[derive(Debug, Clone)]
pub struct SealedTicketFold {
    /// Issue id owning this sealed directory.
    pub issue_id: String,
    /// Path to `<project>/issues/<id>.sealed/`.
    pub dir: PathBuf,
    /// Primary encryption scope observed on envelopes.
    pub scope: String,
    /// Total `.srec` files on disk for this issue.
    pub record_count: usize,
    /// Whether all records were successfully decrypted with local identities.
    pub decrypted: bool,
    /// Folded heading if this `.sealed/` holds encrypted ticket records and was decrypted.
    pub heading: Option<IssueHeading>,
    /// Preamble captured in the ticket snapshot, if any.
    pub preamble: Option<String>,
    /// Whether the folded ticket ends tombstoned.
    pub tombstoned: bool,
    /// All secret entries in deterministic causal order.
    pub secrets: Vec<FoldedSecret>,
    /// Current causal DAG tip `record_id`s (sorted).
    pub tips: Vec<String>,
    /// Distinct recipient fingerprints present on disk.
    pub recipient_fingerprints: BTreeSet<String>,
}

/// Compact summary attached to [`crate::views::IssueDetail`] and `vissue show`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SealedSummary {
    /// True when the ticket heading itself is stored encrypted (no plaintext `.org`).
    pub encrypted_ticket: bool,
    /// True when no local identity could decrypt the sealed records.
    pub locked: bool,
    /// Encryption scope name.
    pub scope: String,
    /// Number of `.srec` chunk files backing this issue.
    pub record_count: usize,
    /// Number of active (non-revoked) secret entries (`0` when locked).
    pub active_secrets: usize,
    /// Number of revoked secret entries (`0` when locked).
    pub revoked_secrets: usize,
    /// Distinct active secret labels (empty when locked).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secret_labels: Vec<String>,
}

/// Metadata row returned by [`list_secrets`] (never exposes secret values).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretListItem {
    /// Logical secret label.
    pub label: String,
    /// Logical record id.
    pub record_id: String,
    /// Timestamp in milliseconds since UNIX epoch.
    pub ts_ms: i64,
    /// Author identity.
    pub author: String,
    /// Scope name.
    pub scope: String,
    /// MIME content type.
    pub content_type: String,
    /// Byte length.
    pub bytes: usize,
    /// Lowercase hex SHA-256 digest.
    pub sha256: String,
    /// Whether this entry is currently active (`!revoked` and latest for label).
    pub active: bool,
    /// Whether this entry was explicitly revoked.
    pub revoked: bool,
    /// Optional revocation reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoke_reason: Option<String>,
    /// Number of `.srec` chunks storing this entry.
    pub parts: usize,
}

/// Structured output of [`list_secrets`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretListView {
    /// Issue id.
    pub issue_id: String,
    /// Scope name.
    pub scope: String,
    /// True when records exist but no local identity can decrypt them.
    pub locked: bool,
    /// Number of `.srec` files on disk.
    pub record_count: usize,
    /// Listed secret metadata rows.
    pub secrets: Vec<SecretListItem>,
}

/// Options for [`init_in_repo`].
#[derive(Debug, Default, Clone)]
pub struct InitInRepoOpts<'a> {
    /// Working directory to start from (defaults to current directory).
    pub cwd: Option<&'a Path>,
    /// Explicit tracker directory path (defaults to `<repo>/.ljos/tickets`).
    pub dir: Option<&'a Path>,
    /// Project name (defaults to git repository name or directory name).
    pub project: Option<&'a str>,
    /// Explicit `age1...` recipients to enroll.
    pub recipients: &'a [String],
    /// Default encryption scope name (defaults to `"default"`).
    pub scope: Option<&'a str>,
    /// Register a named route in `$VISSUE_CONFIG` / `~/.config/vissue/config.toml`.
    pub register: bool,
    /// Skip automatic age identity key generation when no key exists.
    pub no_keygen: bool,
    /// Overwrite an existing `vissue.toml`.
    pub force: bool,
}

/// Outcome returned by [`init_in_repo`].
#[derive(Debug, Clone)]
pub struct InitInRepoOutcome {
    /// Path to the initialized tracker root (e.g. `<repo>/.ljos/tickets`).
    pub tracker_root: PathBuf,
    /// Project directory name created inside the tracker.
    pub project: String,
    /// Default encryption scope name.
    pub scope: String,
    /// Enrolled `age1...` recipients.
    pub recipients: Vec<String>,
    /// Key file generated or reused, if any.
    pub identity_path: Option<PathBuf>,
    /// True if a fresh key was generated on disk.
    pub generated_key: bool,
    /// User router config updated when `register` was set.
    pub registered_config: Option<PathBuf>,
    /// True if the tracker was already initialized and left intact.
    pub already_initialized: bool,
}

/// Options for [`add_secret`].
#[derive(Debug, Clone)]
pub struct AddSecretOpts<'a> {
    /// Logical label naming the secret.
    pub label: &'a str,
    /// Raw secret bytes to encrypt.
    pub data: &'a [u8],
    /// Optional MIME content type (inferred if `None`).
    pub content_type: Option<&'a str>,
    /// Optional scope override (defaults to `[encryption].default_scope`).
    pub scope: Option<&'a str>,
}

/// Outcome returned by [`add_secret`].
#[derive(Debug, Clone)]
pub struct AddSecretOutcome {
    /// Issue id.
    pub issue_id: String,
    /// Logical record id (or `group_id` when multi-part).
    pub record_id: String,
    /// Secret label.
    pub label: String,
    /// Encryption scope used.
    pub scope: String,
    /// Plaintext byte length.
    pub bytes: usize,
    /// Lowercase hex SHA-256 of the plaintext bytes.
    pub sha256: String,
    /// Immutable `.srec` files written.
    pub files: Vec<PathBuf>,
}

/// Outcome returned by [`rekey_issue`] and [`rekey_all`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RekeyOutcome {
    /// Number of `.sealed/` directories inspected.
    pub issues_inspected: usize,
    /// Number of `.srec` files re-encrypted.
    pub records_rekeyed: usize,
    /// Number of `.srec` files already matching the target recipient fingerprint.
    pub records_skipped: usize,
    /// Target recipient fingerprint after rekey.
    pub target_fingerprint: String,
    /// True when no files were modified (`--dry-run`).
    #[serde(default)]
    pub dry_run: bool,
}

/// Outcome returned by [`compact_issue`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompactOutcome {
    /// Issue id compacted.
    pub issue_id: String,
    /// `.srec` count before compaction.
    pub records_before: usize,
    /// `.srec` count after compaction.
    pub records_after: usize,
    /// Revoked or superseded secret versions dropped.
    pub secrets_dropped: usize,
    /// Active secrets retained.
    pub secrets_retained: usize,
}

/// Verification report returned by [`verify_issue`], [`verify_project`], and [`verify_all`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyReport {
    /// Number of `.sealed/` directories checked.
    pub issues_checked: usize,
    /// Total `.srec` files scanned.
    pub records_checked: usize,
    /// Records successfully decrypted and AEAD-authenticated.
    pub decrypted_records: usize,
    /// Records structurally valid on the envelope layer but locked (no local key).
    pub locked_records: usize,
    /// Records whose `r_fp` differs from the current configured scope recipients.
    pub stale_rekey_records: usize,
    /// Largest single `.srec` file size seen, in bytes.
    pub max_record_bytes: usize,
    /// Integrity failures (non-empty means verification failed).
    pub errors: Vec<String>,
    /// Non-fatal operational warnings (e.g., locked records or stale `r_fp`).
    pub warnings: Vec<String>,
}

impl VerifyReport {
    /// Returns `true` when zero integrity errors were recorded.
    #[must_use]
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }

    /// Merge another report into this one.
    pub fn merge(&mut self, other: Self) {
        self.issues_checked += other.issues_checked;
        self.records_checked += other.records_checked;
        self.decrypted_records += other.decrypted_records;
        self.locked_records += other.locked_records;
        self.stale_rekey_records += other.stale_rekey_records;
        self.max_record_bytes = self.max_record_bytes.max(other.max_record_bytes);
        self.errors.extend(other.errors);
        self.warnings.extend(other.warnings);
    }

    /// Format as a human-readable summary.
    #[must_use]
    pub fn render(&self) -> String {
        let mut out = String::new();
        for err in &self.errors {
            out.push_str(&format!("ERROR: {err}\n"));
        }
        for warn in &self.warnings {
            out.push_str(&format!("WARN:  {warn}\n"));
        }
        out.push_str(&format!(
            "verified {} sealed issue(s), {} record(s) ({} decrypted, {} locked, {} stale-rekey, max {}B): {} error(s), {} warning(s)\n",
            self.issues_checked,
            self.records_checked,
            self.decrypted_records,
            self.locked_records,
            self.stale_rekey_records,
            self.max_record_bytes,
            self.errors.len(),
            self.warnings.len()
        ));
        out
    }
}

/// Whether `heading` is a synthesized read-only placeholder for a locked or
/// corrupt encrypted ticket that cannot be read locally.
#[must_use]
pub fn is_locked_placeholder(heading: &IssueHeading) -> bool {
    heading.state == LOCKED_STATE
        && heading
            .properties
            .get(LOCKED_PROP)
            .is_some_and(|v| v == "locked" || v == "corrupt")
}

/// Whether `heading` is a synthesized read-only placeholder for a sealed
/// ticket whose `.srec` chunk(s) failed integrity or parse checks.
#[must_use]
pub fn is_corrupt_placeholder(heading: &IssueHeading) -> bool {
    heading.state == LOCKED_STATE
        && heading
            .properties
            .get(LOCKED_PROP)
            .is_some_and(|v| v == "corrupt")
}

/// Build the read-only placeholder heading surfaced when an encrypted-only
/// ticket cannot be decrypted locally.
#[must_use]
pub fn locked_placeholder_heading(id: &str, scope: &str, record_count: usize) -> IssueHeading {
    let mut properties = BTreeMap::new();
    properties.insert("ID".to_string(), id.to_string());
    properties.insert(LOCKED_PROP.to_string(), "locked".to_string());
    properties.insert(SCOPE_PROP.to_string(), scope.to_string());
    IssueHeading {
        id: id.to_string(),
        title: format!("[encrypted ticket; scope={scope}, {record_count} record(s)]"),
        state: LOCKED_STATE.to_string(),
        priority: 'C',
        properties,
        org_tags: Vec::new(),
        statistics: None,
        property_order: vec![
            "ID".to_string(),
            LOCKED_PROP.to_string(),
            SCOPE_PROP.to_string(),
        ],
        extra_drawers: Vec::new(),
        body: String::new(),
        logbook: Vec::new(),
        line_start: 1,
        line_end: 1,
    }
}

/// Build the read-only placeholder heading surfaced when a sealed ticket has a
/// corrupt `.srec` record, so one broken ticket never aborts loading the vault.
#[must_use]
pub(crate) fn corrupt_placeholder_heading(id: &str, record_count: usize) -> IssueHeading {
    let mut properties = BTreeMap::new();
    properties.insert("ID".to_string(), id.to_string());
    properties.insert(LOCKED_PROP.to_string(), "corrupt".to_string());
    properties.insert(SCOPE_PROP.to_string(), "corrupt".to_string());
    IssueHeading {
        id: id.to_string(),
        title: format!("[corrupt sealed ticket; {record_count} record(s)]"),
        state: LOCKED_STATE.to_string(),
        priority: 'C',
        properties,
        org_tags: Vec::new(),
        statistics: None,
        property_order: vec![
            "ID".to_string(),
            LOCKED_PROP.to_string(),
            SCOPE_PROP.to_string(),
        ],
        extra_drawers: Vec::new(),
        body: String::new(),
        logbook: Vec::new(),
        line_start: 1,
        line_end: 1,
    }
}

/// Best-effort count of `.srec` files in `id`'s sealed directory.
pub(crate) fn count_srec_files(issues_org: &Path, id: &str) -> usize {
    list_srec_files(&sealed_dir(issues_org, id))
        .map(|files| files.len())
        .unwrap_or(0)
}

/// Path to `<project>/issues/<encoded-id>.sealed/`.
#[must_use]
pub fn sealed_dir(issues_org: &Path, id: &str) -> PathBuf {
    ledger::issues_dir(issues_org).join(sealed_dir_name(id))
}

fn sealed_dir_name(id: &str) -> String {
    ledger::encoded(id) + ".sealed"
}

fn decode_sealed_dir_name(name: &str) -> Option<String> {
    ledger::decoded(name.strip_suffix(".sealed")?)
}

/// Every issue id that has a non-empty `<project>/issues/<id>.sealed/` directory.
///
/// # Errors
///
/// Returns an error if the `issues/` directory cannot be read.
pub fn list_sealed_ids(issues_org: &Path) -> Result<Vec<String>> {
    let dir = ledger::issues_dir(issues_org);
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut ids = Vec::new();
    for entry in fs::read_dir(&dir).with_context(|| format!("read {}", dir.display()))? {
        let entry = entry?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Some(id) = decode_sealed_dir_name(name) else {
            continue;
        };
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if !list_srec_files(&path)?.is_empty() {
            ids.push(id);
        }
    }
    ids.sort();
    Ok(ids)
}

/// The ids that `issues/` of a project names, from one listing: those of its
/// per-issue files, and those of its sealed directories that hold a chunk.
///
/// # Errors
///
/// Returns an error if the directory cannot be read.
pub(crate) fn ids_by_name(issues_org: &Path) -> Result<Vec<String>> {
    let dir = ledger::issues_dir(issues_org);
    let listing = match fs::read_dir(&dir) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        listing => listing.with_context(|| format!("read {}", dir.display()))?,
    };
    let mut ids = Vec::new();
    for entry in listing {
        let entry = entry.with_context(|| format!("read {}", dir.display()))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if let Some(id) = ledger::file_id(name) {
            ids.push(id);
        } else if let Some(id) = decode_sealed_dir_name(name)
            && !list_srec_files(&entry.path())?.is_empty()
        {
            ids.push(id);
        }
    }
    Ok(ids)
}

/// Collect every issue id backed by a `.sealed/` directory anywhere under `projects_dir`.
/// A sealed directory that is gone by the time it is listed holds none.
///
/// # Errors
///
/// Returns an error if directory traversal encounters an unreadable project.
pub fn list_sealed_ids_under(projects_dir: &Path) -> Result<Vec<String>> {
    if !projects_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut ids = Vec::new();
    for entry in walkdir::WalkDir::new(projects_dir)
        .max_depth(4)
        .into_iter()
        .flatten()
    {
        if !entry.file_type().is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str() else {
            continue;
        };
        if let Some(id) = decode_sealed_dir_name(name)
            && !list_srec_files(entry.path())?.is_empty()
        {
            ids.push(id);
        }
    }
    ids.sort();
    ids.dedup();
    Ok(ids)
}

/// The `.srec` files in `dir`. A `dir` that is missing, or that an unseal
/// removes after the check, holds none.
fn list_srec_files(dir: &Path) -> Result<Vec<PathBuf>> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    #[cfg(test)]
    BEFORE_SREC_LIST.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook(dir);
        }
    });
    let listing = match fs::read_dir(dir) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        listing => listing.with_context(|| format!("read {}", dir.display()))?,
    };
    let mut files = Vec::new();
    for entry in listing {
        let entry = entry?;
        let path = entry.path();
        if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("srec") {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

#[cfg(test)]
type BeforeSrecListHook = Box<dyn FnMut(&Path)>;

#[cfg(test)]
thread_local! {
    /// Runs on each sealed directory about to be listed, so a test can
    /// remove or replace it between the check and the listing.
    static BEFORE_SREC_LIST: std::cell::RefCell<Option<BeforeSrecListHook>> =
        const { std::cell::RefCell::new(None) };
}

/// Deterministic 16-hex SHA-256 fingerprint of a recipient set.
#[must_use]
pub fn recipient_fingerprint(recipients: &[String]) -> String {
    let mut sorted: Vec<&str> = recipients.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    sorted.dedup();
    let digest = Sha256::digest(sorted.join("\n").as_bytes());
    hex_encode(&digest[..8])
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex_encode(&Sha256::digest(bytes))
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn mint_record_id(issue_id: &str, ts_ms: i64, material_sha256: &str) -> String {
    // `age::x25519::Identity::generate()` draws 256 bits from the OS CSPRNG.
    let entropy = age::x25519::Identity::generate().to_public().to_string();
    let seq = RECORD_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut hasher = Sha256::new();
    hasher.update(issue_id.as_bytes());
    hasher.update(ts_ms.to_be_bytes());
    hasher.update(std::process::id().to_be_bytes());
    hasher.update(seq.to_be_bytes());
    hasher.update(material_sha256.as_bytes());
    hasher.update(entropy.as_bytes());
    hex_encode(&hasher.finalize()[..12])
}

fn xdg_config_base() -> Option<PathBuf> {
    if let Ok(raw) = crate::process_env::var("XDG_CONFIG_HOME") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    crate::process_env::var("HOME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(|h| PathBuf::from(h).join(".config"))
}

/// Default path where `vissue secret keygen` writes a machine age identity.
#[must_use]
pub fn default_identity_path() -> Option<PathBuf> {
    Some(xdg_config_base()?.join("vissue").join("age.key"))
}

/// Generate a fresh X25519 `age` identity file (`0o600` on Unix) and return
/// `(path, public_recipient)`.
///
/// # Errors
///
/// Returns an error if the target path cannot be determined, already exists
/// without `force`, or cannot be written.
pub fn generate_identity(out_path: Option<&Path>, force: bool) -> Result<(PathBuf, String)> {
    let path = match out_path {
        Some(p) => p.to_path_buf(),
        None => default_identity_path()
            .ok_or_else(|| anyhow!("cannot determine default key path (HOME unset)"))?,
    };
    if path.exists() && !force {
        return Err(anyhow!(
            "identity file {} already exists; pass --force to overwrite",
            path.display()
        )
        .into());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let identity = age::x25519::Identity::generate();
    let recipient = identity.to_public().to_string();
    let secret = identity.to_string();
    let created = chrono::Utc::now().to_rfc3339();
    let body = format!(
        "# created: {created}\n# public key: {recipient}\n{}\n",
        secret.expose_secret()
    );
    write_secret_file(&path, body.as_bytes())?;
    Ok((path, recipient))
}

fn write_secret_file(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(path)
        .with_context(|| format!("write {}", path.display()))?;
    file.write_all(bytes)
        .with_context(|| format!("write {}", path.display()))?;
    file.sync_all()
        .with_context(|| format!("sync {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Parse one or more X25519 `AGE-SECRET-KEY-1...` identities from a text blob
/// or key file. Comments (`# ...`) and blank lines are skipped.
fn parse_identities_text(text: &str) -> Vec<age::x25519::Identity> {
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Ok(id) = trimmed.parse::<age::x25519::Identity>() {
            out.push(id);
        }
    }
    out
}

fn load_identities_from_spec(spec: &str, out: &mut Vec<age::x25519::Identity>) {
    let trimmed = spec.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        return;
    }
    if trimmed.starts_with("AGE-SECRET-KEY-") {
        if let Ok(id) = trimmed.parse::<age::x25519::Identity>() {
            out.push(id);
        }
        return;
    }
    let path = expand_tilde(trimmed);
    if let Ok(text) = fs::read_to_string(&path) {
        out.extend(parse_identities_text(&text));
    }
}

fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/")
        && let Ok(home) = crate::process_env::var("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(raw)
}

fn env_disables_default_keys() -> bool {
    if let Ok(v) = crate::process_env::var("VISSUE_NO_DEFAULT_KEYS") {
        let t = v.trim();
        if !t.is_empty() && t != "0" && !t.eq_ignore_ascii_case("false") {
            return true;
        }
    }
    for var in ["VISSUE_AGE_IDENTITY", "LJOS_AGE_IDENTITY"] {
        if let Ok(v) = crate::process_env::var(var)
            && (v.trim().is_empty() || v.trim().eq_ignore_ascii_case("none"))
        {
            return true;
        }
    }
    false
}

/// Discover all available local X25519 identities for `scope`.
#[must_use]
pub fn load_identities(scope: &str) -> Vec<age::x25519::Identity> {
    let mut out = Vec::new();
    for var in ["VISSUE_AGE_IDENTITY", "LJOS_AGE_IDENTITY"] {
        if let Ok(raw) = crate::process_env::var(var) {
            load_identities_from_spec(&raw, &mut out);
        }
    }
    if let Ok(raw) = crate::process_env::var("VISSUE_AGE_IDENTITIES") {
        for part in raw.split(':') {
            load_identities_from_spec(part, &mut out);
        }
    }
    if !env_disables_default_keys()
        && let Some(base) = xdg_config_base()
    {
        for candidate in [base.join("vissue/age.key"), base.join("ljos/age.key")] {
            if let Ok(text) = fs::read_to_string(&candidate) {
                out.extend(parse_identities_text(&text));
            }
        }
        if scope == "cloud" {
            let cloud = base.join("ljos/cloud.age");
            if let Ok(text) = fs::read_to_string(&cloud) {
                out.extend(parse_identities_text(&text));
            }
        }
    }
    // Deduplicate by public key string while preserving priority order.
    let mut seen = BTreeSet::new();
    out.retain(|id| seen.insert(id.to_public().to_string()));
    out
}

/// Return the path and `age1...` public recipient of an existing machine
/// identity file, if one is configured or present at the standard paths.
#[must_use]
pub fn default_identity_public_key() -> Option<(PathBuf, String)> {
    for var in ["VISSUE_AGE_IDENTITY", "LJOS_AGE_IDENTITY"] {
        if let Ok(raw) = crate::process_env::var(var) {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
                return None;
            }
            if trimmed.starts_with("AGE-SECRET-KEY-") {
                if let Ok(id) = trimmed.parse::<age::x25519::Identity>() {
                    return Some((PathBuf::from("<env>"), id.to_public().to_string()));
                }
            } else {
                let path = expand_tilde(trimmed);
                if let Ok(text) = fs::read_to_string(&path)
                    && let Some(first) = parse_identities_text(&text).into_iter().next()
                {
                    return Some((path, first.to_public().to_string()));
                }
            }
        }
    }
    if env_disables_default_keys() {
        return None;
    }
    let base = xdg_config_base()?;
    for candidate in [base.join("vissue/age.key"), base.join("ljos/age.key")] {
        if let Ok(text) = fs::read_to_string(&candidate)
            && let Some(first) = parse_identities_text(&text).into_iter().next()
        {
            return Some((candidate, first.to_public().to_string()));
        }
    }
    None
}

/// Resolve canonical sorted `age1...` recipients for `scope` under `layout`.
///
/// Checks `[encryption.scopes.<scope>]` in `vissue.toml` / `issues.config.toml`,
/// then falls back to `<repo>/.ljos/sync.toml` when present.
///
/// # Errors
///
/// Returns an error if config files cannot be read, any recipient fails to
/// parse as an X25519 `age1...` key, or no recipients are configured for `scope`.
pub fn resolve_recipients(layout: &Layout, scope: &str) -> Result<Vec<String>> {
    let cfg = VissueConfig::load(layout)?;
    let mut raw: Vec<String> = Vec::new();
    if let Some(sc) = cfg.encryption.scopes.get(scope) {
        raw.extend(sc.recipients.iter().cloned());
        if let Some(file) = sc.recipients_file.as_deref() {
            let path = {
                let p = expand_tilde(file);
                if p.is_absolute() {
                    p
                } else {
                    layout.root().join(p)
                }
            };
            let text = fs::read_to_string(&path)
                .with_context(|| format!("read recipients_file {}", path.display()))?;
            for line in text.lines() {
                let trimmed = line.trim();
                if !trimmed.is_empty() && !trimmed.starts_with('#') {
                    raw.push(trimmed.to_string());
                }
            }
        }
    }
    if raw.is_empty() {
        raw.extend(fallback_ljos_sync_recipients(layout, scope));
    }
    let mut clean: Vec<String> = raw
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    clean.sort();
    clean.dedup();
    if clean.is_empty() {
        return Err(anyhow!(
            "no encryption recipients configured for scope {scope:?} under {}; \
             add [encryption.scopes.{scope}] recipients = [\"age1...\"] in vissue.toml \
             or run `vissue secret keygen --enroll`",
            layout.root().display()
        )
        .into());
    }
    for r in &clean {
        r.parse::<age::x25519::Recipient>()
            .map_err(|e| anyhow!("invalid age recipient {r:?} in scope {scope:?}: {e}"))?;
    }
    Ok(clean)
}

fn fallback_ljos_sync_recipients(layout: &Layout, scope: &str) -> Vec<String> {
    let mut candidates = Vec::new();
    // If tracker root is `<repo>/.ljos/tickets`, `<repo>/.ljos/sync.toml` is a sibling.
    if let Some(parent) = layout.root().parent() {
        candidates.push(parent.join("sync.toml"));
        if let Some(grand) = parent.parent() {
            candidates.push(grand.join(".ljos/sync.toml"));
        }
    }
    candidates.push(layout.root().join(".ljos/sync.toml"));
    for path in candidates {
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(val) = toml::from_str::<toml::Value>(&raw) else {
            continue;
        };
        if let Some(arr) = val
            .get("scopes")
            .and_then(|s| s.get(scope))
            .and_then(|s| s.get("recipients"))
            .and_then(toml::Value::as_array)
        {
            let found: Vec<String> = arr
                .iter()
                .filter_map(toml::Value::as_str)
                .map(str::to_string)
                .collect();
            if !found.is_empty() {
                return found;
            }
        }
        if scope == "default"
            && let Some(arr) = val.get("recipients").and_then(toml::Value::as_array)
        {
            let found: Vec<String> = arr
                .iter()
                .filter_map(toml::Value::as_str)
                .map(str::to_string)
                .collect();
            if !found.is_empty() {
                return found;
            }
        }
    }
    Vec::new()
}

/// Enroll `recipient` into `[encryption.scopes.<scope>].recipients` in `<root>/vissue.toml`.
///
/// # Errors
///
/// Returns an error if `recipient` is not a valid `age1...` key or `vissue.toml`
/// cannot be parsed or rewritten.
pub fn enroll_recipient(layout: &Layout, scope: &str, recipient: &str) -> Result<PathBuf> {
    let recipient = recipient.trim();
    recipient
        .parse::<age::x25519::Recipient>()
        .map_err(|e| anyhow!("invalid age recipient {recipient:?}: {e}"))?;
    let path = layout.root().join("vissue.toml");
    let mut table: toml::Table = if path.exists() {
        let raw = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        toml::from_str(&raw).with_context(|| format!("parse {}", path.display()))?
    } else {
        toml::Table::new()
    };
    let enc = table
        .entry("encryption")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .ok_or_else(|| anyhow!("{}: `encryption` is not a table", path.display()))?;
    let scopes = enc
        .entry("scopes")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .ok_or_else(|| anyhow!("{}: `encryption.scopes` is not a table", path.display()))?;
    let scope_tbl = scopes
        .entry(scope.to_string())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .ok_or_else(|| anyhow!("{}: scope {scope:?} is not a table", path.display()))?;
    let recs = scope_tbl
        .entry("recipients")
        .or_insert_with(|| toml::Value::Array(Vec::new()))
        .as_array_mut()
        .ok_or_else(|| anyhow!("{}: recipients is not an array", path.display()))?;
    if !recs
        .iter()
        .any(|v| v.as_str().is_some_and(|s| s.trim() == recipient))
    {
        recs.push(toml::Value::String(recipient.to_string()));
    }
    let rendered =
        toml::to_string_pretty(&table).with_context(|| format!("encode {}", path.display()))?;
    replace_file_atomically(&path, &rendered)?;
    Ok(path)
}

fn encrypt_bytes(plaintext: &[u8], recipients: &[String]) -> Result<Vec<u8>> {
    let parsed: Vec<age::x25519::Recipient> = recipients
        .iter()
        .map(|s| {
            s.parse::<age::x25519::Recipient>()
                .map_err(|e| anyhow!("invalid age recipient {s:?}: {e}"))
        })
        .collect::<std::result::Result<_, _>>()?;
    let encryptor =
        age::Encryptor::with_recipients(parsed.iter().map(|r| r as &dyn age::Recipient))
            .map_err(|e| anyhow!("initialize age encryptor: {e}"))?;
    let mut encrypted = Vec::new();
    let mut writer = encryptor
        .wrap_output(&mut encrypted)
        .map_err(|e| anyhow!("wrap age output: {e}"))?;
    writer
        .write_all(plaintext)
        .map_err(|e| anyhow!("write age plaintext: {e}"))?;
    writer
        .finish()
        .map_err(|e| anyhow!("finish age encryption: {e}"))?;
    Ok(encrypted)
}

enum DecryptAttempt {
    Ok(Vec<u8>),
    NoMatchingKey,
    Corrupt(String),
}

fn decrypt_bytes(ciphertext: &[u8], identities: &[age::x25519::Identity]) -> DecryptAttempt {
    if identities.is_empty() {
        return DecryptAttempt::NoMatchingKey;
    }
    let decryptor = match age::Decryptor::new(ciphertext) {
        Ok(d) => d,
        Err(e) => return DecryptAttempt::Corrupt(format!("parse age header: {e}")),
    };
    let mut reader = match decryptor.decrypt(identities.iter().map(|i| i as &dyn age::Identity)) {
        Ok(r) => r,
        Err(age::DecryptError::NoMatchingKeys) => return DecryptAttempt::NoMatchingKey,
        Err(e) => return DecryptAttempt::Corrupt(format!("age decrypt: {e}")),
    };
    let mut plaintext = Vec::new();
    if let Err(e) = reader.read_to_end(&mut plaintext) {
        return DecryptAttempt::Corrupt(format!("age AEAD verification failed: {e}"));
    }
    DecryptAttempt::Ok(plaintext)
}

fn encode_padded_inner(record: &mut InnerRecord, pad_quantum: usize) -> Result<Vec<u8>> {
    record.pad.clear();
    let raw = serde_json::to_vec(record).context("encode inner sealed record")?;
    if pad_quantum == 0 || raw.len() % pad_quantum == 0 {
        return Ok(raw);
    }
    // `,"_pad":""` adds 10 bytes once `_pad` is non-empty.
    let base_with_field = raw.len() + 10;
    let mut target = base_with_field.div_ceil(pad_quantum) * pad_quantum;
    if target == base_with_field {
        target += pad_quantum;
    }
    let pad_len = target - base_with_field;
    record.pad = "=".repeat(pad_len);
    serde_json::to_vec(record)
        .context("encode padded inner sealed record")
        .map_err(Error::from)
}

fn encode_envelope(
    inner: &mut InnerRecord,
    recipients: &[String],
    pad_quantum: usize,
) -> Result<Vec<u8>> {
    let pt = encode_padded_inner(inner, pad_quantum)?;
    let ct = encrypt_bytes(&pt, recipients)?;
    let env = Envelope {
        v: ENVELOPE_VERSION,
        id: inner.record_id.clone(),
        scope: inner.scope.clone(),
        r_fp: recipient_fingerprint(recipients),
        ct: base64::engine::general_purpose::STANDARD.encode(ct),
    };
    let mut encoded = serde_json::to_vec(&env).context("encode sealed envelope")?;
    encoded.push(b'\n');
    if encoded.len() > MAX_SREC_FILE_BYTES {
        return Err(anyhow!(
            "encoded .srec record is {} bytes, exceeding the {} byte per-chunk limit",
            encoded.len(),
            MAX_SREC_FILE_BYTES
        )
        .into());
    }
    Ok(encoded)
}

/// A reader that lists the sealed directory sees each chunk whole or not at
/// all.
fn write_immutable_srec(path: &Path, bytes: &[u8]) -> Result<()> {
    crate::store::create_file_atomically(path, bytes)
}

fn srec_filename(ts_ms: i64, record_id: &str, part: Option<&PartInfo>) -> String {
    let short = &record_id[..record_id.len().min(12)];
    let ts = ts_ms.max(0);
    match part {
        Some(p) => {
            let gshort = &p.group_id[..p.group_id.len().min(12)];
            format!("{ts:013}-{gshort}-p{:03}of{:03}.srec", p.index + 1, p.total)
        }
        None => format!("{ts:013}-{short}.srec"),
    }
}

fn read_envelope(path: &Path) -> Result<(Envelope, usize)> {
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let size = bytes.len();
    let env: Envelope =
        serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))?;
    if env.v != ENVELOPE_VERSION {
        return Err(anyhow!(
            "{}: unsupported envelope version {} (expected {})",
            path.display(),
            env.v,
            ENVELOPE_VERSION
        )
        .into());
    }
    if env.id.is_empty() || env.scope.is_empty() || env.r_fp.is_empty() || env.ct.is_empty() {
        return Err(anyhow!("{}: envelope missing required field", path.display()).into());
    }
    Ok((env, size))
}

fn verify_inner_binding(
    path: &Path,
    env: &Envelope,
    inner: &InnerRecord,
    expected_project: &str,
    expected_issue_id: &str,
) -> Result<()> {
    if inner.v != ENVELOPE_VERSION {
        return Err(anyhow!("{}: unsupported inner version {}", path.display(), inner.v).into());
    }
    if inner.issue_id != expected_issue_id {
        return Err(anyhow!(
            "{}: domain binding mismatch: inner issue_id {:?} != expected {:?}",
            path.display(),
            inner.issue_id,
            expected_issue_id
        )
        .into());
    }
    if !inner.project.eq_ignore_ascii_case(expected_project) {
        return Err(anyhow!(
            "{}: domain binding mismatch: inner project {:?} != expected {:?}",
            path.display(),
            inner.project,
            expected_project
        )
        .into());
    }
    if inner.scope != env.scope {
        return Err(anyhow!(
            "{}: scope binding mismatch: inner {:?} != outer {:?}",
            path.display(),
            inner.scope,
            env.scope
        )
        .into());
    }
    if inner.record_id != env.id {
        return Err(anyhow!(
            "{}: record id binding mismatch: inner {:?} != outer {:?}",
            path.display(),
            inner.record_id,
            env.id
        )
        .into());
    }
    Ok(())
}

/// Reassemble multi-part records into logical single [`InnerRecord`]s, verifying
/// completeness (`0..total`) and full SHA-256 integrity.
fn reassemble_parts(records: Vec<InnerRecord>) -> Result<Vec<(InnerRecord, usize)>> {
    let mut single: Vec<(InnerRecord, usize)> = Vec::new();
    let mut groups: BTreeMap<String, Vec<InnerRecord>> = BTreeMap::new();
    for rec in records {
        if let Some(part) = &rec.part {
            groups.entry(part.group_id.clone()).or_default().push(rec);
        } else {
            // Verify single-part secret SHA-256 if present.
            if let Some(sec) = &rec.secret {
                let raw = decode_secret_bytes(sec)?;
                let actual = sha256_hex(&raw);
                if actual != sec.sha256 {
                    return Err(anyhow!(
                        "secret {:?} (record {}) SHA-256 mismatch: expected {}, got {}",
                        sec.label,
                        rec.record_id,
                        sec.sha256,
                        actual
                    )
                    .into());
                }
            }
            single.push((rec, 1));
        }
    }
    for (group_id, mut parts) in groups {
        parts.sort_by_key(|r| r.part.as_ref().map_or(0, |p| p.index));
        let first_part = parts[0]
            .part
            .clone()
            .ok_or_else(|| anyhow!("missing part metadata for group {group_id}"))?;
        if first_part.total == 0 {
            return Err(anyhow!("group {group_id} declares total=0 parts").into());
        }
        if parts.len() != first_part.total {
            return Err(anyhow!(
                "incomplete multi-part record group {group_id}: found {} of {} part(s)",
                parts.len(),
                first_part.total
            )
            .into());
        }
        let mut combined_bytes = Vec::with_capacity(first_part.full_bytes);
        let mut parents = BTreeSet::new();
        for (expected_idx, rec) in parts.iter().enumerate() {
            let p = rec
                .part
                .as_ref()
                .ok_or_else(|| anyhow!("missing part metadata in group {group_id}"))?;
            if p.index != expected_idx || p.total != first_part.total {
                return Err(anyhow!(
                    "corrupt multi-part sequence in group {group_id}: expected part {expected_idx}/{}, got {}/{}",
                    first_part.total,
                    p.index,
                    p.total
                )
                .into());
            }
            if p.full_sha256 != first_part.full_sha256 || p.full_bytes != first_part.full_bytes {
                return Err(anyhow!(
                    "inconsistent multi-part manifest in group {group_id} at part {expected_idx}"
                )
                .into());
            }
            for par in &rec.parents {
                parents.insert(par.clone());
            }
            let slice_b64 =
                match rec.kind {
                    RecordKind::SecretAdd => rec
                        .secret
                        .as_ref()
                        .map(|s| s.data.as_str())
                        .ok_or_else(|| {
                            anyhow!("group {group_id} part {expected_idx} missing secret")
                        })?,
                    RecordKind::TicketSnapshot => rec.heading_org.as_deref().ok_or_else(|| {
                        anyhow!("group {group_id} part {expected_idx} missing heading_org")
                    })?,
                    RecordKind::TicketOp => rec.ops.as_deref().ok_or_else(|| {
                        anyhow!("group {group_id} part {expected_idx} missing ops")
                    })?,
                    RecordKind::SecretRevoke => "",
                };
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(slice_b64)
                .with_context(|| format!("decode base64 chunk in group {group_id}"))?;
            combined_bytes.extend_from_slice(&decoded);
        }
        if combined_bytes.len() != first_part.full_bytes {
            return Err(anyhow!(
                "group {group_id} reassembled {} bytes, expected {}",
                combined_bytes.len(),
                first_part.full_bytes
            )
            .into());
        }
        let actual_sha = sha256_hex(&combined_bytes);
        if actual_sha != first_part.full_sha256 {
            return Err(anyhow!(
                "group {group_id} reassembled SHA-256 mismatch: expected {}, got {}",
                first_part.full_sha256,
                actual_sha
            )
            .into());
        }
        let mut merged = parts.remove(0);
        merged.record_id = group_id;
        merged.parents = parents.into_iter().collect();
        merged.part = None;
        match merged.kind {
            RecordKind::SecretAdd => {
                if let Some(sec) = merged.secret.as_mut() {
                    if sec.encoding == "utf8" {
                        sec.data = String::from_utf8(combined_bytes)
                            .context("reassembled utf8 secret is not valid UTF-8")?;
                    } else {
                        sec.data =
                            base64::engine::general_purpose::STANDARD.encode(&combined_bytes);
                    }
                    sec.bytes = first_part.full_bytes;
                    sec.sha256 = first_part.full_sha256;
                }
            }
            RecordKind::TicketSnapshot => {
                merged.heading_org = Some(
                    String::from_utf8(combined_bytes)
                        .context("reassembled heading_org is not valid UTF-8")?,
                );
            }
            RecordKind::TicketOp => {
                merged.ops = Some(
                    String::from_utf8(combined_bytes)
                        .context("reassembled ops is not valid UTF-8")?,
                );
            }
            RecordKind::SecretRevoke => {}
        }
        single.push((merged, first_part.total));
    }
    Ok(single)
}

fn decode_secret_bytes(sec: &SecretPayload) -> Result<Vec<u8>> {
    match sec.encoding.as_str() {
        "utf8" => Ok(sec.data.as_bytes().to_vec()),
        "base64" => base64::engine::general_purpose::STANDARD
            .decode(&sec.data)
            .with_context(|| format!("decode base64 secret {:?}", sec.label))
            .map_err(Error::from),
        other => Err(anyhow!("unsupported secret encoding {other:?}").into()),
    }
}

/// Deterministic Kahn topological sort over `parents`, breaking ties by `(ts_ms, record_id)`.
/// Returns `(ordered_records, current_tips, had_cycle)`.
fn topo_sort_records(
    records: Vec<(InnerRecord, usize)>,
) -> (Vec<(InnerRecord, usize)>, Vec<String>, bool) {
    let mut by_id: BTreeMap<String, (InnerRecord, usize)> = BTreeMap::new();
    for item in records {
        by_id.insert(item.0.record_id.clone(), item);
    }
    let mut indegree: BTreeMap<String, usize> = BTreeMap::new();
    let mut children: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut referenced_as_parent: BTreeSet<String> = BTreeSet::new();

    for id in by_id.keys() {
        indegree.insert(id.clone(), 0);
    }
    for (id, (rec, _)) in &by_id {
        let mut unique_parents = BTreeSet::new();
        for p in &rec.parents {
            if p != id && by_id.contains_key(p) && unique_parents.insert(p.clone()) {
                *indegree.entry(id.clone()).or_insert(0) += 1;
                children.entry(p.clone()).or_default().push(id.clone());
                referenced_as_parent.insert(p.clone());
            }
        }
    }

    let mut ready: BTreeSet<(i64, String)> = BTreeSet::new();
    for (id, &deg) in &indegree {
        if deg == 0
            && let Some((rec, _)) = by_id.get(id)
        {
            ready.insert((rec.ts_ms, id.clone()));
        }
    }

    let mut ordered_ids = Vec::with_capacity(by_id.len());
    while let Some((_, id)) = ready.pop_first() {
        ordered_ids.push(id.clone());
        if let Some(kids) = children.get(&id) {
            for kid in kids {
                if let Some(deg) = indegree.get_mut(kid) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0
                        && let Some((rec, _)) = by_id.get(kid)
                    {
                        ready.insert((rec.ts_ms, kid.clone()));
                    }
                }
            }
        }
    }

    let had_cycle = ordered_ids.len() < by_id.len();
    if had_cycle {
        let placed: BTreeSet<String> = ordered_ids.iter().cloned().collect();
        let mut rest: Vec<(i64, String)> = by_id
            .iter()
            .filter(|(id, _)| !placed.contains(*id))
            .map(|(id, (rec, _))| (rec.ts_ms, id.clone()))
            .collect();
        rest.sort();
        for (_, id) in rest {
            ordered_ids.push(id);
        }
    }

    let mut tips: Vec<String> = by_id
        .keys()
        .filter(|id| !referenced_as_parent.contains(*id))
        .cloned()
        .collect();
    tips.sort();

    let ordered = ordered_ids
        .into_iter()
        .filter_map(|id| by_id.remove(&id))
        .collect();
    (ordered, tips, had_cycle)
}

/// Load and fold `<project>/issues/<id>.sealed/`.
///
/// Returns `Ok(None)` if the directory does not exist or contains no `.srec` files.
/// If `.srec` files exist but no local identity can decrypt them, returns
/// `Ok(Some(SealedTicketFold { decrypted: false, .. }))` so read-only callers
/// degrade gracefully without failing.
///
/// # Errors
///
/// Returns an error if an `.srec` envelope is malformed, AEAD authentication
/// fails with a matching key, domain binding fails, or a multi-part record is
/// incomplete or fails SHA-256 verification.
pub fn load_sealed_ticket(
    issues_org: &Path,
    project: &str,
    id: &str,
) -> Result<Option<SealedTicketFold>> {
    let dir = sealed_dir(issues_org, id);
    let files = list_srec_files(&dir)?;
    if files.is_empty() {
        return Ok(None);
    }

    let mut scope = String::new();
    let mut fps = BTreeSet::new();
    let mut envelopes = Vec::with_capacity(files.len());
    for path in &files {
        let (env, _) = read_envelope(path)?;
        if scope.is_empty() {
            scope = env.scope.clone();
        }
        fps.insert(env.r_fp.clone());
        envelopes.push((path.clone(), env));
    }

    let mut raw_records = Vec::with_capacity(envelopes.len());
    let mut any_locked = false;
    let mut identity_cache: BTreeMap<String, Vec<age::x25519::Identity>> = BTreeMap::new();

    for (path, env) in &envelopes {
        let ids = identity_cache
            .entry(env.scope.clone())
            .or_insert_with(|| load_identities(&env.scope));
        let ct = base64::engine::general_purpose::STANDARD
            .decode(&env.ct)
            .with_context(|| format!("decode base64 ciphertext in {}", path.display()))?;
        match decrypt_bytes(&ct, ids) {
            DecryptAttempt::Ok(pt) => {
                let inner: InnerRecord = serde_json::from_slice(&pt)
                    .with_context(|| format!("parse inner JSON in {}", path.display()))?;
                verify_inner_binding(path, env, &inner, project, id)?;
                raw_records.push(inner);
            }
            DecryptAttempt::NoMatchingKey => {
                any_locked = true;
            }
            DecryptAttempt::Corrupt(msg) => {
                return Err(anyhow!("{}: {msg}", path.display()).into());
            }
        }
    }

    if any_locked {
        return Ok(Some(SealedTicketFold {
            issue_id: id.to_string(),
            dir,
            scope,
            record_count: files.len(),
            decrypted: false,
            heading: None,
            preamble: None,
            tombstoned: false,
            secrets: Vec::new(),
            tips: Vec::new(),
            recipient_fingerprints: fps,
        }));
    }

    let logical = reassemble_parts(raw_records)?;
    let (ordered, tips, _had_cycle) = topo_sort_records(logical);

    let mut heading: Option<IssueHeading> = None;
    let mut preamble: Option<String> = None;
    let mut tombstoned = false;
    let mut secrets: Vec<FoldedSecret> = Vec::new();

    for (rec, part_count) in ordered {
        match rec.kind {
            RecordKind::TicketSnapshot => {
                tombstoned = false;
                if let Some(pre) = rec.preamble.filter(|p| !p.trim().is_empty()) {
                    preamble = Some(pre);
                }
                let rendered = rec.heading_org.as_deref().ok_or_else(|| {
                    anyhow!("ticket_snapshot {} missing heading_org", rec.record_id)
                })?;
                let pre_text = preamble
                    .clone()
                    .unwrap_or_else(|| crate::store::default_preamble(project));
                let full = format!("{}\n\n{rendered}\n", pre_text.trim_end());
                let parsed = IssueDoc::parse(project, issues_org.to_path_buf(), &full)?;
                let h = parsed.headings.into_iter().next().ok_or_else(|| {
                    anyhow!("ticket_snapshot {} parsed no heading", rec.record_id)
                })?;
                heading = Some(h);
            }
            RecordKind::TicketOp => {
                let ops = rec.ops.as_deref().unwrap_or("");
                if let Some(h) = heading.as_mut() {
                    let pre_text = preamble
                        .clone()
                        .unwrap_or_else(|| crate::store::default_preamble(project));
                    let origin = format!("{}:{}", dir.display(), rec.record_id);
                    let (removed, _) = ledger::apply_records(h, ops, &pre_text, &origin, 1)?;
                    if removed {
                        tombstoned = true;
                    } else if ops.contains("%% replace ") || ops.contains("%% replace\n") {
                        tombstoned = false;
                    }
                }
            }
            RecordKind::SecretAdd => {
                let sec = rec.secret.ok_or_else(|| {
                    anyhow!("secret_add {} missing secret payload", rec.record_id)
                })?;
                let value = decode_secret_bytes(&sec)?;
                secrets.push(FoldedSecret {
                    label: sec.label,
                    record_id: rec.record_id,
                    ts_ms: rec.ts_ms,
                    author: rec.author,
                    scope: rec.scope,
                    content_type: sec.content_type,
                    bytes: value.len(),
                    sha256: sec.sha256,
                    value,
                    revoked: false,
                    revoked_by: None,
                    revoke_reason: None,
                    part_count,
                });
            }
            RecordKind::SecretRevoke => {
                if let Some(target) = rec.revoke_target.as_deref() {
                    for s in &mut secrets {
                        if !s.revoked && (s.record_id == target || s.label == target) {
                            s.revoked = true;
                            s.revoked_by = Some(rec.record_id.clone());
                            s.revoke_reason = rec.revoke_reason.clone();
                        }
                    }
                }
            }
        }
    }

    Ok(Some(SealedTicketFold {
        issue_id: id.to_string(),
        dir,
        scope,
        record_count: files.len(),
        decrypted: true,
        heading,
        preamble,
        tombstoned,
        secrets,
        tips,
        recipient_fingerprints: fps,
    }))
}

/// Build a [`SealedSummary`] for `id` if it has a `.sealed/` directory.
///
/// # Errors
///
/// Returns an error if the sealed directory exists and contains corrupt records.
pub fn summary_for_issue(
    issues_org: &Path,
    project: &str,
    id: &str,
    has_plaintext_heading: bool,
) -> Result<Option<SealedSummary>> {
    let Some(fold) = load_sealed_ticket(issues_org, project, id)? else {
        return Ok(None);
    };
    let encrypted_ticket = !has_plaintext_heading || fold.heading.is_some();
    if !fold.decrypted {
        return Ok(Some(SealedSummary {
            encrypted_ticket,
            locked: true,
            scope: fold.scope,
            record_count: fold.record_count,
            active_secrets: 0,
            revoked_secrets: 0,
            secret_labels: Vec::new(),
        }));
    }
    let mut active_labels = BTreeSet::new();
    let mut active_count = 0usize;
    let mut revoked_count = 0usize;
    for s in &fold.secrets {
        if s.revoked {
            revoked_count += 1;
        } else {
            active_count += 1;
            active_labels.insert(s.label.clone());
        }
    }
    Ok(Some(SealedSummary {
        encrypted_ticket,
        locked: false,
        scope: fold.scope,
        record_count: fold.record_count,
        active_secrets: active_count,
        revoked_secrets: revoked_count,
        secret_labels: active_labels.into_iter().collect(),
    }))
}

#[allow(clippy::too_many_arguments)]
fn write_chunked_record(
    layout: &Layout,
    issues_org: &Path,
    project: &str,
    issue_id: &str,
    scope: &str,
    kind: RecordKind,
    payload_bytes: &[u8],
    secret_meta: Option<(&str, &str, bool)>,
    preamble: Option<String>,
    parents: Vec<String>,
    revoke: Option<(&str, Option<&str>)>,
) -> Result<(String, Vec<PathBuf>)> {
    let cfg = VissueConfig::load(layout)?;
    let recipients = resolve_recipients(layout, scope)?;
    let max_chunk = cfg.encryption.max_chunk_bytes.max(1024);
    let pad_quantum = cfg.encryption.pad_quantum;
    let author = crate::config::identity(layout);
    let ts_ms = now_ms();
    let full_sha = sha256_hex(payload_bytes);
    let logical_id = mint_record_id(issue_id, ts_ms, &full_sha);
    let dir = sealed_dir(issues_org, issue_id);
    let mut written = Vec::new();

    let needs_chunking = payload_bytes.len() > max_chunk;
    if !needs_chunking {
        let mut inner = InnerRecord {
            v: ENVELOPE_VERSION,
            issue_id: issue_id.to_string(),
            project: project.to_string(),
            scope: scope.to_string(),
            record_id: logical_id.clone(),
            ts_ms,
            author,
            parents,
            kind,
            preamble,
            heading_org: None,
            ops: None,
            secret: None,
            part: None,
            revoke_target: revoke.map(|(t, _)| t.to_string()),
            revoke_reason: revoke.and_then(|(_, r)| r.map(str::to_string)),
            pad: String::new(),
        };
        match kind {
            RecordKind::TicketSnapshot => {
                inner.heading_org = Some(
                    String::from_utf8(payload_bytes.to_vec())
                        .context("ticket snapshot must be valid UTF-8")?,
                );
            }
            RecordKind::TicketOp => {
                inner.ops = Some(
                    String::from_utf8(payload_bytes.to_vec())
                        .context("ticket ops must be valid UTF-8")?,
                );
            }
            RecordKind::SecretAdd => {
                let (label, content_type, is_utf8) =
                    secret_meta.ok_or_else(|| anyhow!("missing secret metadata for secret_add"))?;
                let (encoding, data) = if is_utf8 {
                    (
                        "utf8".to_string(),
                        String::from_utf8(payload_bytes.to_vec()).context("utf8 secret")?,
                    )
                } else {
                    (
                        "base64".to_string(),
                        base64::engine::general_purpose::STANDARD.encode(payload_bytes),
                    )
                };
                inner.secret = Some(SecretPayload {
                    label: label.to_string(),
                    content_type: content_type.to_string(),
                    encoding,
                    data,
                    sha256: full_sha,
                    bytes: payload_bytes.len(),
                });
            }
            RecordKind::SecretRevoke => {}
        }
        let encoded = encode_envelope(&mut inner, &recipients, pad_quantum)?;
        let path = dir.join(srec_filename(ts_ms, &logical_id, None));
        write_immutable_srec(&path, &encoded)?;
        written.push(path);
        return Ok((logical_id, written));
    }

    // Split payload into immutable multi-part chunks strictly under MAX_SREC_FILE_BYTES.
    let chunks: Vec<&[u8]> = payload_bytes.chunks(max_chunk).collect();
    let total = chunks.len();
    for (idx, chunk) in chunks.iter().enumerate() {
        let part_id = mint_record_id(issue_id, ts_ms, &format!("{full_sha}:{idx}"));
        let part_info = PartInfo {
            group_id: logical_id.clone(),
            index: idx,
            total,
            full_sha256: full_sha.clone(),
            full_bytes: payload_bytes.len(),
        };
        let chunk_b64 = base64::engine::general_purpose::STANDARD.encode(chunk);
        let mut inner = InnerRecord {
            v: ENVELOPE_VERSION,
            issue_id: issue_id.to_string(),
            project: project.to_string(),
            scope: scope.to_string(),
            record_id: part_id,
            ts_ms,
            author: author.clone(),
            parents: if idx == 0 {
                parents.clone()
            } else {
                Vec::new()
            },
            kind,
            preamble: if idx == 0 { preamble.clone() } else { None },
            heading_org: None,
            ops: None,
            secret: None,
            part: Some(part_info.clone()),
            revoke_target: None,
            revoke_reason: None,
            pad: String::new(),
        };
        match kind {
            RecordKind::TicketSnapshot => inner.heading_org = Some(chunk_b64),
            RecordKind::TicketOp => inner.ops = Some(chunk_b64),
            RecordKind::SecretAdd => {
                let (label, content_type, is_utf8) =
                    secret_meta.ok_or_else(|| anyhow!("missing secret metadata for secret_add"))?;
                inner.secret = Some(SecretPayload {
                    label: label.to_string(),
                    content_type: content_type.to_string(),
                    encoding: if is_utf8 { "utf8" } else { "base64" }.to_string(),
                    data: chunk_b64,
                    sha256: full_sha.clone(),
                    bytes: payload_bytes.len(),
                });
            }
            RecordKind::SecretRevoke => {}
        }
        let encoded = encode_envelope(&mut inner, &recipients, pad_quantum)?;
        let path = dir.join(srec_filename(ts_ms, &inner.record_id, Some(&part_info)));
        write_immutable_srec(&path, &encoded)?;
        written.push(path);
    }
    Ok((logical_id, written))
}

/// Write a full encrypted ticket snapshot `.srec` chunk for `heading`.
///
/// # Errors
///
/// Returns an error if recipients are missing/invalid or the chunk cannot be written.
pub fn write_ticket_snapshot(
    layout: &Layout,
    issues_org: &Path,
    project: &str,
    heading: &IssueHeading,
    preamble: &str,
    scope: &str,
    parents: Vec<String>,
) -> Result<Vec<PathBuf>> {
    let rendered = heading.render();
    let (_, files) = write_chunked_record(
        layout,
        issues_org,
        project,
        &heading.id,
        scope,
        RecordKind::TicketSnapshot,
        rendered.as_bytes(),
        None,
        Some(preamble.to_string()),
        parents,
        None,
    )?;
    Ok(files)
}

/// Write an incremental encrypted ticket diff `.srec` chunk between `old` and `new`.
///
/// Does nothing and returns an empty list if `old` and `new` produce no diff.
///
/// # Errors
///
/// Returns an error if recipients are missing/invalid or the chunk cannot be written.
pub fn write_ticket_diff(
    layout: &Layout,
    issues_org: &Path,
    project: &str,
    scope: &str,
    old: &IssueHeading,
    new: &IssueHeading,
    parents: Vec<String>,
) -> Result<Vec<PathBuf>> {
    let mut buf = Vec::new();
    ledger::push_diff(&mut buf, old, new);
    if buf.is_empty() {
        return Ok(Vec::new());
    }
    let (_, files) = write_chunked_record(
        layout,
        issues_org,
        project,
        &new.id,
        scope,
        RecordKind::TicketOp,
        &buf,
        None,
        None,
        parents,
        None,
    )?;
    Ok(files)
}

/// Write an encrypted `tombstone` record when an encrypted ticket is removed/refiled.
///
/// # Errors
///
/// Returns an error if recipients are missing/invalid or the chunk cannot be written.
pub fn write_ticket_tombstone(
    layout: &Layout,
    issues_org: &Path,
    project: &str,
    id: &str,
    scope: &str,
    parents: Vec<String>,
) -> Result<Vec<PathBuf>> {
    let mut buf = Vec::new();
    ledger::push_op(&mut buf, "tombstone", "");
    let (_, files) = write_chunked_record(
        layout,
        issues_org,
        project,
        id,
        scope,
        RecordKind::TicketOp,
        &buf,
        None,
        None,
        parents,
        None,
    )?;
    Ok(files)
}

/// Write an encrypted `replace` record when a previously tombstoned encrypted ticket returns.
///
/// # Errors
///
/// Returns an error if recipients are missing/invalid or the chunk cannot be written.
pub fn write_ticket_replace(
    layout: &Layout,
    issues_org: &Path,
    project: &str,
    heading: &IssueHeading,
    scope: &str,
    parents: Vec<String>,
) -> Result<Vec<PathBuf>> {
    let mut buf = Vec::new();
    ledger::push_op(&mut buf, "replace", &heading.render());
    let (_, files) = write_chunked_record(
        layout,
        issues_org,
        project,
        &heading.id,
        scope,
        RecordKind::TicketOp,
        &buf,
        None,
        None,
        parents,
        None,
    )?;
    Ok(files)
}

/// Resolve the [`Layout`] owning `issues_org` so low-level `IssueDoc::write`
/// commits can resolve `[encryption]` config without changing `IssueDoc::write`'s signature.
pub(crate) fn layout_for_issues_org(issues_org: &Path) -> Result<Layout> {
    let mut cur = issues_org.parent();
    while let Some(dir) = cur {
        if dir.join("vissue.toml").is_file() {
            return crate::config::layout_at(dir);
        }
        cur = dir.parent();
    }
    // Fallback: `<root>/<prefix>/<project>/issues.org`.
    let project_dir = issues_org.parent().unwrap_or_else(|| Path::new("."));
    let prefix_dir = project_dir.parent().unwrap_or(project_dir);
    let root = prefix_dir.parent().unwrap_or(prefix_dir);
    let prefix = prefix_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(crate::config::DEFAULT_PREFIX);
    Ok(Layout::new(root, prefix))
}

/// Initialize an in-repo tracker inside the current project repository.
///
/// Creates `<repo>/.ljos/tickets/vissue.toml`, `.gitignore`, `.gitattributes`,
/// `<project>/issues.org`, and enables append-only ledger mode from day 1.
///
/// # Errors
///
/// Returns an error if the directory cannot be resolved, recipients are invalid,
/// or any scaffold file cannot be written.
pub fn init_in_repo(opts: InitInRepoOpts<'_>) -> Result<InitInRepoOutcome> {
    let cwd = match opts.cwd {
        Some(p) => p.to_path_buf(),
        None => std::env::current_dir().context("resolve current directory")?,
    };
    let repo_top = crate::config::repo_toplevel(&cwd).unwrap_or_else(|| cwd.clone());
    let tracker_root = match opts.dir {
        Some(p) if p.is_absolute() => p.to_path_buf(),
        Some(p) => cwd.join(p),
        None => repo_top.join(IN_REPO_DIR),
    };
    let project = match opts.project.map(str::trim).filter(|s| !s.is_empty()) {
        Some(p) => p.to_string(),
        None => crate::config::repository_name(&repo_top)
            .or_else(|| {
                repo_top
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "project".to_string()),
    };
    let scope = opts
        .scope
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default")
        .to_string();

    let cfg_path = tracker_root.join("vissue.toml");
    if cfg_path.is_file() && !opts.force {
        let layout = crate::config::layout_at(&tracker_root)?;
        let cfg = VissueConfig::load(&layout)?;
        let existing_project = cfg.default_project.unwrap_or(project);
        let existing_scope = cfg.encryption.default_scope;
        let existing_recipients = cfg
            .encryption
            .scopes
            .get(&existing_scope)
            .map(|s| s.recipients.clone())
            .unwrap_or_default();
        let registered_config = if opts.register {
            Some(crate::router::register_layout_route(
                &slugify(&existing_project),
                &tracker_root,
                layout.prefix(),
                &existing_project,
            )?)
        } else {
            None
        };
        return Ok(InitInRepoOutcome {
            tracker_root,
            project: existing_project,
            scope: existing_scope,
            recipients: existing_recipients,
            identity_path: default_identity_public_key().map(|(p, _)| p),
            generated_key: false,
            registered_config,
            already_initialized: true,
        });
    }

    let mut recipients: Vec<String> = opts
        .recipients
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    for r in &recipients {
        r.parse::<age::x25519::Recipient>()
            .map_err(|e| anyhow!("invalid --recipient {r:?}: {e}"))?;
    }

    let mut identity_path = None;
    let mut generated_key = false;
    if recipients.is_empty() && !opts.no_keygen {
        if let Some((path, pubkey)) = default_identity_public_key() {
            identity_path = Some(path);
            recipients.push(pubkey);
        } else {
            let (path, pubkey) = generate_identity(None, false)?;
            identity_path = Some(path);
            generated_key = true;
            recipients.push(pubkey);
        }
    }
    recipients.sort();
    recipients.dedup();

    fs::create_dir_all(&tracker_root)
        .with_context(|| format!("create {}", tracker_root.display()))?;

    let mut toml_body = format!(
        "prefix = \"{IN_REPO_PREFIX}\"\ndefault_project = {}\n\n[encryption]\ndefault_scope = {}\nmax_chunk_bytes = 131072\npad_quantum = 256\n",
        toml::Value::String(project.clone()),
        toml::Value::String(scope.clone()),
    );
    if !recipients.is_empty() {
        let recs_toml: Vec<String> = recipients
            .iter()
            .map(|r| toml::Value::String(r.clone()).to_string())
            .collect();
        toml_body.push_str(&format!(
            "\n[encryption.scopes.{scope}]\nrecipients = [{}]\n",
            recs_toml.join(", ")
        ));
    }
    replace_file_atomically(&cfg_path, &toml_body)?;

    // Keep local lock/event files out of git, and mark `.srec` chunks binary/no-merge.
    append_missing_lines(
        &tracker_root.join(".gitignore"),
        &[".vault-events.*", "*.lock"],
    )?;
    append_missing_lines(
        &tracker_root.join(".gitattributes"),
        &[
            "issues.org merge=vissue",
            "**/issues/*.org merge=vissue",
            "*.srec -diff -merge",
        ],
    )?;

    let layout = Layout::new(&tracker_root, IN_REPO_PREFIX);
    let issues_org = layout.project_issues_path(&project);
    if !issues_org.exists() {
        let preamble = format!("{}\n", crate::store::default_preamble(&project));
        replace_file_atomically(&issues_org, &preamble)?;
    }
    ledger::init_project_ledger(&issues_org)?;

    let registered_config = if opts.register {
        Some(crate::router::register_layout_route(
            &slugify(&project),
            &tracker_root,
            IN_REPO_PREFIX,
            &project,
        )?)
    } else {
        None
    };

    Ok(InitInRepoOutcome {
        tracker_root,
        project,
        scope,
        recipients,
        identity_path,
        generated_key,
        registered_config,
        already_initialized: false,
    })
}

fn slugify(name: &str) -> String {
    let mut out = String::new();
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "repo".to_string()
    } else {
        trimmed
    }
}

fn append_missing_lines(path: &Path, lines: &[&str]) -> Result<()> {
    let held = fs::read_to_string(path).unwrap_or_default();
    let mut text = held.clone();
    for line in lines {
        if text.lines().any(|l| l.trim() == *line) {
            continue;
        }
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(line);
        text.push('\n');
    }
    if text != held || !path.exists() {
        replace_file_atomically(path, &text)?;
    }
    Ok(())
}

/// Convert an existing plaintext issue into a selectively encrypted ticket.
///
/// Writes a `TicketSnapshot` `.srec` chunk into `issues/<id>.sealed/` and
/// removes the plaintext heading from disk (`issues/<id>.org` and, if present,
/// `issues.org` and `issues/.board.org`).
///
/// # Errors
///
/// Returns an error if the issue does not exist, is already encrypted-only,
/// recipients are missing, or file writes fail.
pub fn seal_issue(layout: &Layout, id: &str, scope: Option<&str>) -> Result<String> {
    let (_h0, path, project) =
        find_by_id(layout, id)?.ok_or_else(|| Error::IssueNotFound { id: id.to_string() })?;
    let cfg = VissueConfig::load(layout)?;
    let chosen_scope = scope
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&cfg.encryption.default_scope)
        .to_string();

    with_id_locks(layout, id, &[&path], || {
        let doc = IssueDoc::parse_file(&project, &path)?;
        if doc.sealed_ids.contains(id) {
            return Err(anyhow!("{id} is already an encrypted ticket").into());
        }
        let heading = doc
            .headings
            .iter()
            .find(|h| h.id == id)
            .ok_or_else(|| Error::IssueNotFound { id: id.to_string() })?
            .clone();

        // Preserve any existing causal tips (e.g., secrets already attached).
        let parents = match load_sealed_ticket(&path, &project, id)? {
            Some(fold) if fold.decrypted => fold.tips,
            _ => Vec::new(),
        };

        let files = write_ticket_snapshot(
            layout,
            &path,
            &project,
            &heading,
            &doc.preamble,
            &chosen_scope,
            parents,
        )?;

        // Remove plaintext copy from ledger file and/or board file.
        let mut removed_paths = Vec::new();
        if ledger::is_ledger(&path) {
            removed_paths.extend(crate::ledger_board::strip(&path, &project, id)?);
            let org_file = ledger::ledger_file_path(&path, id);
            if org_file.exists() {
                fs::remove_file(&org_file)
                    .with_context(|| format!("remove plaintext {}", org_file.display()))?;
                removed_paths.push(org_file);
            }
            // Strip from historical issues.org if the heading is still present there.
            if path.exists() {
                let raw = fs::read_to_string(&path)?;
                let mut board = IssueDoc::parse(&project, path.clone(), &raw)?;
                if board.remove(id).is_some() {
                    ledger::replace_board(&path, &raw, &board.render_string())?;
                    removed_paths.push(path.clone());
                }
            }
        } else if path.exists() {
            let raw = fs::read_to_string(&path)?;
            let mut board = IssueDoc::parse(&project, path.clone(), &raw)?;
            if board.remove(id).is_some() {
                let rendered = board.render_string();
                replace_file_atomically(&path, &rendered)?;
                removed_paths.push(path.clone());
            }
        }

        let mut out = format!(
            "sealed {id} (scope={chosen_scope}, {} chunk(s) in {})\n",
            files.len(),
            sealed_dir(&path, id).display()
        );
        if !removed_paths.is_empty() {
            out.push_str(&format!(
                "removed plaintext working-tree copy ({} file(s)); note: prior git commits are unchanged\n",
                removed_paths.len()
            ));
        }
        Ok(out)
    })
}

/// Convert a selectively encrypted ticket back into a plaintext heading.
///
/// Requires a local decryption key. Unless `drop_secrets` is true, any
/// `secret_add`/`secret_revoke` chunks attached to the ticket remain encrypted
/// in `issues/<id>.sealed/`.
///
/// # Errors
///
/// Returns an error if the issue does not exist, is not an encrypted ticket,
/// cannot be decrypted with local identities, or files cannot be updated.
pub fn unseal_issue(layout: &Layout, id: &str, drop_secrets: bool) -> Result<String> {
    let (_h0, path, project) =
        find_by_id(layout, id)?.ok_or_else(|| Error::IssueNotFound { id: id.to_string() })?;

    with_id_locks(layout, id, &[&path], || {
        let Some(fold) = load_sealed_ticket(&path, &project, id)? else {
            return Err(anyhow!("{id} is not an encrypted ticket").into());
        };
        if !fold.decrypted {
            return Err(anyhow!(
                "{id} is encrypted (scope={}) and no matching age identity is available",
                fold.scope
            )
            .into());
        }
        let Some(heading) = fold.heading.clone() else {
            return Err(anyhow!(
                "{id} is already a plaintext ticket (only attached secrets are sealed)"
            )
            .into());
        };

        // Write plaintext heading back first before deleting encrypted ticket chunks.
        let preamble = fold
            .preamble
            .clone()
            .unwrap_or_else(|| crate::store::default_preamble(&project));
        if ledger::is_ledger(&path) {
            let mut stub_doc = IssueDoc::empty(&project, path.clone());
            stub_doc.preamble = preamble;
            ledger::write_heading_file(&stub_doc, &heading)?;
        } else {
            let mut board = if path.exists() {
                let raw = fs::read_to_string(&path)?;
                IssueDoc::parse(&project, path.clone(), &raw)?
            } else {
                IssueDoc::empty(&project, path.clone())
            };
            board.upsert(heading);
            replace_file_atomically(&path, &board.render_string())?;
        }

        // Remove ticket chunks (and secret chunks if `drop_secrets`).
        let files = list_srec_files(&fold.dir)?;
        let mut removed = 0usize;
        let mut kept = 0usize;
        if drop_secrets {
            for f in files {
                fs::remove_file(&f).with_context(|| format!("remove {}", f.display()))?;
                removed += 1;
            }
        } else {
            let mut id_cache: BTreeMap<String, Vec<age::x25519::Identity>> = BTreeMap::new();
            for f in files {
                let (env, _) = read_envelope(&f)?;
                let ids = id_cache
                    .entry(env.scope.clone())
                    .or_insert_with(|| load_identities(&env.scope));
                let ct = base64::engine::general_purpose::STANDARD
                    .decode(&env.ct)
                    .map_err(|e| anyhow!("invalid base64 ciphertext in {}: {e}", f.display()))?;
                let DecryptAttempt::Ok(pt) = decrypt_bytes(&ct, ids) else {
                    return Err(anyhow!("failed to decrypt {} during unseal", f.display()).into());
                };
                let inner: InnerRecord = serde_json::from_slice(&pt)?;
                match inner.kind {
                    RecordKind::TicketSnapshot | RecordKind::TicketOp => {
                        fs::remove_file(&f).with_context(|| format!("remove {}", f.display()))?;
                        removed += 1;
                    }
                    RecordKind::SecretAdd | RecordKind::SecretRevoke => {
                        kept += 1;
                    }
                }
            }
        }
        if list_srec_files(&fold.dir)?.is_empty() {
            let _ = fs::remove_dir(&fold.dir);
        }

        Ok(format!(
            "unsealed {id}: wrote plaintext heading, removed {removed} sealed chunk(s), kept {kept} secret chunk(s)\n"
        ))
    })
}

/// Append a new immutable encrypted secret to `id`.
///
/// Works on both plaintext and encrypted tickets, and requires only public
/// recipients (no private decryption key needed to append).
///
/// # Errors
///
/// Returns an error if `id` does not exist, `label` is empty, recipients for
/// the scope are missing/invalid, or the `.srec` file(s) cannot be written.
pub fn add_secret(layout: &Layout, id: &str, opts: AddSecretOpts<'_>) -> Result<AddSecretOutcome> {
    let label = opts.label.trim();
    if label.is_empty() {
        return Err(anyhow!("secret --label cannot be empty").into());
    }
    let (_h0, path, project) =
        find_by_id(layout, id)?.ok_or_else(|| Error::IssueNotFound { id: id.to_string() })?;
    let cfg = VissueConfig::load(layout)?;
    let scope = opts
        .scope
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&cfg.encryption.default_scope)
        .to_string();

    let is_utf8 = std::str::from_utf8(opts.data).is_ok();
    let content_type = opts.content_type.unwrap_or(if is_utf8 {
        "text/plain; charset=utf-8"
    } else {
        "application/octet-stream"
    });

    with_id_locks(layout, id, &[&path], || {
        // Attach causal parents if we can decrypt the existing log; otherwise
        // public-key-only append still succeeds cleanly with `parents = []`.
        let parents = match load_sealed_ticket(&path, &project, id)? {
            Some(fold) if fold.decrypted => fold.tips,
            _ => Vec::new(),
        };
        let sha = sha256_hex(opts.data);
        let (record_id, files) = write_chunked_record(
            layout,
            &path,
            &project,
            id,
            &scope,
            RecordKind::SecretAdd,
            opts.data,
            Some((label, content_type, is_utf8)),
            None,
            parents,
            None,
        )?;
        Ok(AddSecretOutcome {
            issue_id: id.to_string(),
            record_id,
            label: label.to_string(),
            scope,
            bytes: opts.data.len(),
            sha256: sha,
            files,
        })
    })
}

/// List metadata for secrets attached to `id` (never returns secret plaintext).
///
/// # Errors
///
/// Returns an error if `id` does not exist or sealed records are corrupt.
pub fn list_secrets(layout: &Layout, id: &str, include_all: bool) -> Result<SecretListView> {
    let (_h0, path, project) =
        find_by_id(layout, id)?.ok_or_else(|| Error::IssueNotFound { id: id.to_string() })?;
    let Some(fold) = load_sealed_ticket(&path, &project, id)? else {
        return Ok(SecretListView {
            issue_id: id.to_string(),
            scope: String::new(),
            locked: false,
            record_count: 0,
            secrets: Vec::new(),
        });
    };
    if !fold.decrypted {
        return Ok(SecretListView {
            issue_id: id.to_string(),
            scope: fold.scope,
            locked: true,
            record_count: fold.record_count,
            secrets: Vec::new(),
        });
    }
    // Latest non-revoked entry per label is the current active version.
    let mut latest_active: BTreeMap<String, String> = BTreeMap::new();
    for s in &fold.secrets {
        if !s.revoked {
            latest_active.insert(s.label.clone(), s.record_id.clone());
        }
    }
    let mut items = Vec::new();
    for s in &fold.secrets {
        let is_current = !s.revoked
            && latest_active
                .get(&s.label)
                .is_some_and(|rid| rid == &s.record_id);
        if !include_all && !is_current {
            continue;
        }
        items.push(SecretListItem {
            label: s.label.clone(),
            record_id: s.record_id.clone(),
            ts_ms: s.ts_ms,
            author: s.author.clone(),
            scope: s.scope.clone(),
            content_type: s.content_type.clone(),
            bytes: s.bytes,
            sha256: s.sha256.clone(),
            active: is_current,
            revoked: s.revoked,
            revoke_reason: s.revoke_reason.clone(),
            parts: s.part_count,
        });
    }
    Ok(SecretListView {
        issue_id: id.to_string(),
        scope: fold.scope,
        locked: false,
        record_count: fold.record_count,
        secrets: items,
    })
}

/// Decrypt and return the latest active secret matching `label` (or a specific `record_id`).
///
/// # Errors
///
/// Returns an error if `id` does not exist, records are locked, or no active
/// matching secret exists.
pub fn get_secret(
    layout: &Layout,
    id: &str,
    label: &str,
    record_id: Option<&str>,
) -> Result<FoldedSecret> {
    let (_h0, path, project) =
        find_by_id(layout, id)?.ok_or_else(|| Error::IssueNotFound { id: id.to_string() })?;
    let Some(fold) = load_sealed_ticket(&path, &project, id)? else {
        return Err(anyhow!("{id} has no sealed secrets").into());
    };
    if !fold.decrypted {
        return Err(anyhow!(
            "{id} secrets are locked (scope={}); configure VISSUE_AGE_IDENTITY or ~/.config/vissue/age.key",
            fold.scope
        )
        .into());
    }
    if let Some(rid) = record_id {
        return fold
            .secrets
            .into_iter()
            .find(|s| s.record_id == rid || s.record_id.starts_with(rid))
            .ok_or_else(|| anyhow!("{id}: no secret with record id {rid:?}").into());
    }
    fold.secrets
        .into_iter()
        .rev()
        .find(|s| !s.revoked && s.label == label)
        .ok_or_else(|| anyhow!("{id}: no active secret with label {label:?}").into())
}

/// Append a `SecretRevoke` chunk revoking `target` (a label or specific `record_id`).
///
/// # Errors
///
/// Returns an error if `id` does not exist, `target` is empty, or the chunk
/// cannot be encrypted or written.
pub fn revoke_secret(
    layout: &Layout,
    id: &str,
    target: &str,
    reason: Option<&str>,
    scope: Option<&str>,
) -> Result<PathBuf> {
    let target = target.trim();
    if target.is_empty() {
        return Err(anyhow!("revoke target cannot be empty").into());
    }
    let (_h0, path, project) =
        find_by_id(layout, id)?.ok_or_else(|| Error::IssueNotFound { id: id.to_string() })?;
    let cfg = VissueConfig::load(layout)?;
    let scope = scope
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&cfg.encryption.default_scope)
        .to_string();

    with_id_locks(layout, id, &[&path], || {
        let parents = match load_sealed_ticket(&path, &project, id)? {
            Some(fold) if fold.decrypted => fold.tips,
            _ => Vec::new(),
        };
        let (_, files) = write_chunked_record(
            layout,
            &path,
            &project,
            id,
            &scope,
            RecordKind::SecretRevoke,
            &[],
            None,
            None,
            parents,
            Some((target, reason)),
        )?;
        files
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("failed to write revoke record").into())
    })
}

/// Re-encrypt all `.srec` chunks for `id` to the current configured recipients,
/// preserving every `record_id` and causal parent edge.
///
/// # Errors
///
/// Returns an error if `id` does not exist, records cannot be decrypted with
/// local identities, target recipients are missing, or files cannot be replaced.
pub fn rekey_issue(
    layout: &Layout,
    id: &str,
    scope_override: Option<&str>,
    force: bool,
    dry_run: bool,
) -> Result<RekeyOutcome> {
    let (_h0, path, project) =
        find_by_id(layout, id)?.ok_or_else(|| Error::IssueNotFound { id: id.to_string() })?;
    with_id_locks(layout, id, &[&path], || {
        rekey_issue_locked(layout, &path, &project, id, scope_override, force, dry_run)
    })
}

fn rekey_issue_locked(
    layout: &Layout,
    issues_org: &Path,
    project: &str,
    id: &str,
    scope_override: Option<&str>,
    force: bool,
    dry_run: bool,
) -> Result<RekeyOutcome> {
    let dir = sealed_dir(issues_org, id);
    let files = list_srec_files(&dir)?;
    if files.is_empty() {
        return Ok(RekeyOutcome {
            dry_run,
            ..Default::default()
        });
    }
    let cfg = VissueConfig::load(layout)?;
    let mut outcome = RekeyOutcome {
        issues_inspected: 1,
        dry_run,
        ..Default::default()
    };
    let mut id_cache: BTreeMap<String, Vec<age::x25519::Identity>> = BTreeMap::new();

    for file in files {
        let (env, _) = read_envelope(&file)?;
        let target_scope = scope_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&env.scope)
            .to_string();
        let target_recipients = resolve_recipients(layout, &target_scope)?;
        let target_fp = recipient_fingerprint(&target_recipients);
        outcome.target_fingerprint = target_fp.clone();

        if !force && env.r_fp == target_fp && env.scope == target_scope {
            outcome.records_skipped += 1;
            continue;
        }
        let ids = id_cache
            .entry(env.scope.clone())
            .or_insert_with(|| load_identities(&env.scope));
        let ct = base64::engine::general_purpose::STANDARD
            .decode(&env.ct)
            .with_context(|| format!("decode ciphertext {}", file.display()))?;
        let DecryptAttempt::Ok(pt) = decrypt_bytes(&ct, ids) else {
            return Err(anyhow!(
                "{}: cannot decrypt for rekey (scope={})",
                file.display(),
                env.scope
            )
            .into());
        };
        let mut inner: InnerRecord = serde_json::from_slice(&pt)
            .with_context(|| format!("parse inner record {}", file.display()))?;
        verify_inner_binding(&file, &env, &inner, project, id)?;
        if !dry_run {
            inner.scope = target_scope;
            let encoded =
                encode_envelope(&mut inner, &target_recipients, cfg.encryption.pad_quantum)?;
            let as_str = std::str::from_utf8(&encoded).context("encoded envelope is utf8")?;
            replace_file_atomically(&file, as_str)?;
        }
        outcome.records_rekeyed += 1;
    }
    Ok(outcome)
}

/// Re-encrypt all `.sealed/` directories across every project under `layout`.
///
/// # Errors
///
/// Returns an error if any sealed record cannot be decrypted or re-encrypted.
pub fn rekey_all(
    layout: &Layout,
    scope_override: Option<&str>,
    force: bool,
    dry_run: bool,
) -> Result<RekeyOutcome> {
    // A sealed id can sit in the file of another project than the one it
    // names, and a show of that id takes the named project's lock.
    with_all_issues_locks(layout, |projects| {
        let mut total = RekeyOutcome {
            dry_run,
            ..Default::default()
        };
        for project in projects {
            let issues_org = layout.project_issues_path(project);
            let ids = list_sealed_ids(&issues_org)?;
            if ids.is_empty() {
                continue;
            }
            for id in ids {
                let piece = rekey_issue_locked(
                    layout,
                    &issues_org,
                    project,
                    &id,
                    scope_override,
                    force,
                    dry_run,
                )?;
                total.issues_inspected += piece.issues_inspected;
                total.records_rekeyed += piece.records_rekeyed;
                total.records_skipped += piece.records_skipped;
                if !piece.target_fingerprint.is_empty() {
                    total.target_fingerprint = piece.target_fingerprint;
                }
            }
        }
        Ok(total)
    })
}

/// Compact `id`'s `.sealed/` directory: fold ticket ops into one fresh
/// `TicketSnapshot` and retain latest secret versions (dropping revoked
/// entries when `drop_revoked` is `true`).
///
/// # Errors
///
/// Returns an error if `id` does not exist, has no sealed records, cannot be
/// decrypted, or rewriting fails.
pub fn compact_issue(
    layout: &Layout,
    id: &str,
    scope_override: Option<&str>,
    drop_revoked: bool,
) -> Result<CompactOutcome> {
    let (_h0, path, project) =
        find_by_id(layout, id)?.ok_or_else(|| Error::IssueNotFound { id: id.to_string() })?;

    with_id_locks(layout, id, &[&path], || {
        let Some(fold) = load_sealed_ticket(&path, &project, id)? else {
            return Err(anyhow!("{id} has no sealed records to compact").into());
        };
        if !fold.decrypted {
            return Err(anyhow!(
                "{id} is locked (scope={}); decryption key is required to compact",
                fold.scope
            )
            .into());
        }
        let target_scope = scope_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&fold.scope)
            .to_string();

        let old_files = list_srec_files(&fold.dir)?;
        let records_before = old_files.len();

        // Pick latest active secret per label, plus revoked history if `!drop_revoked`.
        let mut live_by_label: BTreeMap<String, FoldedSecret> = BTreeMap::new();
        let mut kept_revoked: Vec<FoldedSecret> = Vec::new();
        for s in &fold.secrets {
            if !s.revoked {
                live_by_label.insert(s.label.clone(), s.clone());
            } else if !drop_revoked {
                kept_revoked.push(s.clone());
            }
        }
        let secrets_retained = live_by_label.len() + kept_revoked.len();
        let secrets_dropped = fold.secrets.len().saturating_sub(secrets_retained);

        // Write fresh chunks first, then remove old ones so crash leaves data intact.
        let mut new_files = Vec::new();
        let mut chain_parents: Vec<String> = Vec::new();
        if let Some(heading) = &fold.heading
            && !fold.tombstoned
        {
            let preamble = fold
                .preamble
                .clone()
                .unwrap_or_else(|| crate::store::default_preamble(&project));
            let rendered = heading.render();
            let (rid, written) = write_chunked_record(
                layout,
                &path,
                &project,
                id,
                &target_scope,
                RecordKind::TicketSnapshot,
                rendered.as_bytes(),
                None,
                Some(preamble),
                Vec::new(),
                None,
            )?;
            chain_parents.push(rid);
            new_files.extend(written);
        }
        for sec in kept_revoked {
            let is_utf8 = std::str::from_utf8(&sec.value).is_ok();
            let (rid, written) = write_chunked_record(
                layout,
                &path,
                &project,
                id,
                &target_scope,
                RecordKind::SecretAdd,
                &sec.value,
                Some((&sec.label, &sec.content_type, is_utf8)),
                None,
                chain_parents.clone(),
                None,
            )?;
            new_files.extend(written);
            let (rev_rid, rev_written) = write_chunked_record(
                layout,
                &path,
                &project,
                id,
                &target_scope,
                RecordKind::SecretRevoke,
                &[],
                None,
                None,
                vec![rid.clone()],
                Some((rid.as_str(), sec.revoke_reason.as_deref())),
            )?;
            chain_parents = vec![rev_rid];
            new_files.extend(rev_written);
        }
        for (_, sec) in live_by_label {
            let is_utf8 = std::str::from_utf8(&sec.value).is_ok();
            let (rid, written) = write_chunked_record(
                layout,
                &path,
                &project,
                id,
                &target_scope,
                RecordKind::SecretAdd,
                &sec.value,
                Some((&sec.label, &sec.content_type, is_utf8)),
                None,
                chain_parents.clone(),
                None,
            )?;
            chain_parents = vec![rid];
            new_files.extend(written);
        }

        let new_set: BTreeSet<PathBuf> = new_files.iter().cloned().collect();
        for old in old_files {
            if !new_set.contains(&old) {
                fs::remove_file(&old).with_context(|| format!("remove {}", old.display()))?;
            }
        }
        if new_files.is_empty() {
            let _ = fs::remove_dir(&fold.dir);
        }

        Ok(CompactOutcome {
            issue_id: id.to_string(),
            records_before,
            records_after: new_files.len(),
            secrets_dropped,
            secrets_retained,
        })
    })
}

/// Verify integrity of all `.srec` files for one issue.
///
/// # Errors
///
/// Returns an error if `id` does not exist.
pub fn verify_issue(layout: &Layout, id: &str) -> Result<VerifyReport> {
    if let Some((_h0, path, project)) = find_by_id(layout, id).ok().flatten() {
        return verify_sealed_dir(layout, &path, &project, id);
    }
    for project in list_projects(layout)? {
        let issues_org = layout.project_issues_path(&project);
        if sealed_dir(&issues_org, id).is_dir() {
            return verify_sealed_dir(layout, &issues_org, &project, id);
        }
    }
    Err(Error::IssueNotFound { id: id.to_string() })
}

/// Verify integrity of every `.sealed/` directory inside `project`.
///
/// # Errors
///
/// Returns an error if the project's `issues/` directory cannot be listed.
pub fn verify_project(layout: &Layout, project: &str) -> Result<VerifyReport> {
    let issues_org = layout.project_issues_path(project);
    let ids = list_sealed_ids(&issues_org)?;
    let mut report = VerifyReport::default();
    for id in ids {
        report.merge(verify_sealed_dir(layout, &issues_org, project, &id)?);
    }
    Ok(report)
}

/// Verify integrity of every `.sealed/` directory across all projects under `layout`.
///
/// # Errors
///
/// Returns an error if projects cannot be listed.
pub fn verify_all(layout: &Layout) -> Result<VerifyReport> {
    let mut report = VerifyReport::default();
    for project in list_projects(layout)? {
        report.merge(verify_project(layout, &project)?);
    }
    Ok(report)
}

fn verify_sealed_dir(
    layout: &Layout,
    issues_org: &Path,
    project: &str,
    id: &str,
) -> Result<VerifyReport> {
    let dir = sealed_dir(issues_org, id);
    let files = list_srec_files(&dir)?;
    let mut report = VerifyReport::default();
    if files.is_empty() {
        return Ok(report);
    }
    report.issues_checked = 1;

    let mut id_cache: BTreeMap<String, Vec<age::x25519::Identity>> = BTreeMap::new();
    let mut fp_cache: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut raw_records = Vec::new();
    let mut had_locked = false;

    for path in &files {
        report.records_checked += 1;
        let (env, size) = match read_envelope(path) {
            Ok(pair) => pair,
            Err(e) => {
                report.errors.push(format!("{}: {e}", path.display()));
                continue;
            }
        };
        report.max_record_bytes = report.max_record_bytes.max(size);
        if size > MAX_SREC_FILE_BYTES {
            report.errors.push(format!(
                "{}: size {size} bytes exceeds {MAX_SREC_FILE_BYTES} byte limit",
                path.display()
            ));
        }

        let current_fp = fp_cache.entry(env.scope.clone()).or_insert_with(|| {
            resolve_recipients(layout, &env.scope)
                .ok()
                .map(|r| recipient_fingerprint(&r))
        });
        if let Some(expected_fp) = current_fp
            && expected_fp != &env.r_fp
        {
            report.stale_rekey_records += 1;
            report.warnings.push(format!(
                "{}: recipient fingerprint {} differs from current scope {:?} ({expected_fp}); run `vissue secret rekey`",
                path.display(),
                env.r_fp,
                env.scope
            ));
        }

        let ct = match base64::engine::general_purpose::STANDARD.decode(&env.ct) {
            Ok(b) => b,
            Err(e) => {
                report.errors.push(format!(
                    "{}: invalid base64 ciphertext: {e}",
                    path.display()
                ));
                continue;
            }
        };

        let ids = id_cache
            .entry(env.scope.clone())
            .or_insert_with(|| load_identities(&env.scope));
        match decrypt_bytes(&ct, ids) {
            DecryptAttempt::Ok(pt) => {
                report.decrypted_records += 1;
                let inner: InnerRecord = match serde_json::from_slice(&pt) {
                    Ok(rec) => rec,
                    Err(e) => {
                        report
                            .errors
                            .push(format!("{}: invalid inner JSON: {e}", path.display()));
                        continue;
                    }
                };
                if let Err(e) = verify_inner_binding(path, &env, &inner, project, id) {
                    report.errors.push(e.to_string());
                    continue;
                }
                raw_records.push(inner);
            }
            DecryptAttempt::NoMatchingKey => {
                report.locked_records += 1;
                had_locked = true;
            }
            DecryptAttempt::Corrupt(msg) => {
                report.errors.push(format!("{}: {msg}", path.display()));
            }
        }
    }

    if had_locked {
        report.warnings.push(format!(
            "{id}: {} record(s) locked (no local age identity matched); envelope checked only",
            report.locked_records
        ));
    } else if !raw_records.is_empty() {
        match reassemble_parts(raw_records) {
            Ok(logical) => {
                let (_, _, had_cycle) = topo_sort_records(logical);
                if had_cycle {
                    report.errors.push(format!(
                        "{id}: causal parent cycle detected in sealed record DAG"
                    ));
                }
            }
            Err(e) => {
                report.errors.push(format!("{id}: {e}"));
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Clears [`BEFORE_SREC_LIST`] when dropped, so a panic inside the hook
    /// does not leave it set on this thread.
    struct ClearSrecListHook;

    impl Drop for ClearSrecListHook {
        fn drop(&mut self) {
            BEFORE_SREC_LIST.with(|hook| hook.borrow_mut().take());
        }
    }

    #[test]
    fn one_listing_names_the_per_issue_files_and_the_sealed_directories() {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("issues.org");
        assert!(ids_by_name(&board).unwrap().is_empty());

        let issues = dir.path().join("issues");
        for sealed in ["sample-seal", "sample-void"] {
            fs::create_dir_all(issues.join(format!("{sealed}.sealed"))).unwrap();
        }
        for file in [
            "sample-seal.sealed/1.srec",
            "sample-open.org",
            "Infra%2Fbrio-slash.org",
            ".sample-temp.org",
            ".ledger",
            "alloc.lock",
        ] {
            fs::write(issues.join(file), "").unwrap();
        }
        let mut ids = ids_by_name(&board).unwrap();
        ids.sort();
        assert_eq!(ids, ["Infra/brio-slash", "sample-open", "sample-seal"]);
    }

    /// An unseal removes a sealed directory once its chunks are gone. When
    /// that lands between the walk finding the directory and listing it, the
    /// walk skips it and keeps the ids that are still sealed.
    #[test]
    fn a_sealed_dir_unsealed_away_mid_listing_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let issues = dir.path().join("acme/issues");
        for id in ["acme-gone", "acme-live"] {
            let sealed = issues.join(format!("{id}.sealed"));
            fs::create_dir_all(&sealed).unwrap();
            fs::write(sealed.join("x.srec"), "").unwrap();
        }
        let _clear = ClearSrecListHook;
        BEFORE_SREC_LIST.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(|path: &Path| {
                if path.file_name() == Some(std::ffi::OsStr::new("acme-gone.sealed")) {
                    fs::remove_dir_all(path).unwrap();
                }
            }));
        });
        let ids = list_sealed_ids_under(dir.path()).unwrap();
        assert_eq!(ids, ["acme-live"]);
    }

    /// Only a directory that is gone is skipped; one replaced by a file
    /// between the check and the listing still fails the walk.
    #[test]
    fn a_sealed_dir_replaced_by_a_file_still_fails_the_walk() {
        let dir = tempfile::tempdir().unwrap();
        let sealed = dir.path().join("acme/issues/acme-odd.sealed");
        fs::create_dir_all(&sealed).unwrap();
        fs::write(sealed.join("x.srec"), "").unwrap();
        let _clear = ClearSrecListHook;
        BEFORE_SREC_LIST.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(|path: &Path| {
                fs::remove_dir_all(path).unwrap();
                fs::write(path, "").unwrap();
            }));
        });
        let err = list_sealed_ids_under(dir.path()).unwrap_err();
        assert!(err.to_string().contains("acme-odd.sealed"), "{err}");
    }

    #[test]
    fn recipient_fingerprint_is_order_independent() {
        let a = recipient_fingerprint(&["age1aaa".into(), "age1bbb".into()]);
        let b = recipient_fingerprint(&["age1bbb".into(), "age1aaa".into(), "age1aaa".into()]);
        assert_eq!(a, b);
        assert_eq!(a.len(), 16);
    }

    #[test]
    fn padding_buckets_inner_payload_size() {
        for payload_len in [0usize, 1, 5, 17, 100, 240, 246, 247, 255, 256, 300] {
            let data = "x".repeat(payload_len);
            let mut rec = InnerRecord {
                v: ENVELOPE_VERSION,
                issue_id: "demo-aaaa".into(),
                project: "demo".into(),
                scope: "default".into(),
                record_id: "0123456789abcdef01234567".into(),
                ts_ms: 1_700_000_000_000,
                author: "tester@host".into(),
                parents: Vec::new(),
                kind: RecordKind::SecretAdd,
                preamble: None,
                heading_org: None,
                ops: None,
                secret: Some(SecretPayload {
                    label: "k".into(),
                    content_type: "text/plain; charset=utf-8".into(),
                    encoding: "utf8".into(),
                    data: data.clone(),
                    sha256: sha256_hex(data.as_bytes()),
                    bytes: data.len(),
                }),
                part: None,
                revoke_target: None,
                revoke_reason: None,
                pad: String::new(),
            };
            let encoded = encode_padded_inner(&mut rec, 256).unwrap();
            assert_eq!(
                encoded.len() % 256,
                0,
                "payload_len={payload_len}, encoded_len={}",
                encoded.len()
            );
        }
    }

    #[test]
    fn sealed_dir_name_round_trips_nested_project_ids() {
        for id in ["demo-a1b2", "org/sub-z9y8", "a_b.c-1234"] {
            let dir = sealed_dir_name(id);
            assert_eq!(decode_sealed_dir_name(&dir).as_deref(), Some(id));
        }
    }

    #[test]
    fn topo_sort_respects_causal_parents_over_timestamps() {
        let make = |id: &str, ts: i64, parents: Vec<&str>| {
            (
                InnerRecord {
                    v: ENVELOPE_VERSION,
                    issue_id: "demo-1".into(),
                    project: "demo".into(),
                    scope: "default".into(),
                    record_id: id.into(),
                    ts_ms: ts,
                    author: "a".into(),
                    parents: parents.into_iter().map(str::to_string).collect(),
                    kind: RecordKind::SecretRevoke,
                    preamble: None,
                    heading_org: None,
                    ops: None,
                    secret: None,
                    part: None,
                    revoke_target: None,
                    revoke_reason: None,
                    pad: String::new(),
                },
                1usize,
            )
        };
        // Child has an earlier skewed clock than its parent, yet must fold AFTER parent.
        let parent = make("aaaa", 2000, vec![]);
        let child = make("bbbb", 1000, vec!["aaaa"]);
        let (ordered, tips, had_cycle) = topo_sort_records(vec![child, parent]);
        assert!(!had_cycle);
        assert_eq!(ordered[0].0.record_id, "aaaa");
        assert_eq!(ordered[1].0.record_id, "bbbb");
        assert_eq!(tips, vec!["bbbb".to_string()]);

        // Cycle detection preserves all records and flags `had_cycle`.
        let cyc_a = make("cccc", 1000, vec!["dddd"]);
        let cyc_b = make("dddd", 1001, vec!["cccc"]);
        let (cyc_ord, _, cyc_flag) = topo_sort_records(vec![cyc_a, cyc_b]);
        assert!(cyc_flag);
        assert_eq!(cyc_ord.len(), 2);
    }

    struct EnvGuard {
        keys: Vec<&'static str>,
    }

    impl EnvGuard {
        fn new(pairs: &[(&'static str, Option<&str>)]) -> Self {
            let mut keys = Vec::with_capacity(pairs.len());
            for &(k, v) in pairs {
                crate::process_env::override_var(k, v);
                keys.push(k);
            }
            Self { keys }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for k in &self.keys {
                crate::process_env::clear_override(k);
            }
        }
    }

    fn make_record(kind: RecordKind, record_id: &str) -> InnerRecord {
        InnerRecord {
            v: ENVELOPE_VERSION,
            issue_id: "demo-a1b2".into(),
            project: "demo".into(),
            scope: "default".into(),
            record_id: record_id.into(),
            ts_ms: 1_700_000_000_000,
            author: "tester@host".into(),
            parents: Vec::new(),
            kind,
            preamble: None,
            heading_org: None,
            ops: None,
            secret: None,
            part: None,
            revoke_target: None,
            revoke_reason: None,
            pad: String::new(),
        }
    }

    #[test]
    fn verify_report_placeholder_and_helpers() {
        let mut a = VerifyReport {
            issues_checked: 1,
            records_checked: 2,
            decrypted_records: 2,
            locked_records: 0,
            stale_rekey_records: 0,
            max_record_bytes: 256,
            errors: Vec::new(),
            warnings: vec!["w1".into()],
        };
        assert!(a.is_ok());
        let b = VerifyReport {
            issues_checked: 1,
            records_checked: 3,
            decrypted_records: 1,
            locked_records: 2,
            stale_rekey_records: 1,
            max_record_bytes: 1024,
            errors: vec!["e1".into()],
            warnings: vec!["w2".into()],
        };
        a.merge(b);
        assert!(!a.is_ok());
        assert_eq!(a.issues_checked, 2);
        assert_eq!(a.records_checked, 5);
        assert_eq!(a.max_record_bytes, 1024);
        let rendered = a.render();
        assert!(rendered.contains("ERROR: e1"));
        assert!(rendered.contains("WARN:  w1"));
        assert!(rendered.contains("verified 2 sealed issue(s), 5 record(s)"));

        let mut ph = locked_placeholder_heading("demo-a1b2", "ops", 3);
        assert!(is_locked_placeholder(&ph));
        ph.state = "TODO".into();
        assert!(!is_locked_placeholder(&ph));

        assert_eq!(decode_sealed_dir_name(".sealed"), None);
        assert_eq!(decode_sealed_dir_name("plain"), None);
        assert_eq!(
            decode_sealed_dir_name("bad%ZZ.sealed"),
            Some("bad%ZZ".into())
        );
        assert_eq!(slugify("My Repo / Name!"), "my-repo---name");
        assert_eq!(slugify("///"), "repo");

        let tmp = tempfile::tempdir().unwrap();
        let gi = tmp.path().join(".gitignore");
        fs::write(&gi, "target").unwrap();
        append_missing_lines(&gi, &["target", "*.tmp"]).unwrap();
        assert_eq!(fs::read_to_string(&gi).unwrap(), "target\n*.tmp\n");
        append_missing_lines(&gi, &["*.tmp"]).unwrap();
        assert_eq!(fs::read_to_string(&gi).unwrap(), "target\n*.tmp\n");
    }

    #[test]
    fn identity_generation_and_discovery() {
        let tmp = tempfile::tempdir().unwrap();
        let xdg = tmp.path().join("xdg");
        let home = tmp.path().join("home");
        fs::create_dir_all(&xdg).unwrap();
        fs::create_dir_all(&home).unwrap();

        let _g = EnvGuard::new(&[
            ("XDG_CONFIG_HOME", Some(xdg.to_str().unwrap())),
            ("HOME", Some(home.to_str().unwrap())),
            ("VISSUE_AGE_IDENTITY", None),
            ("LJOS_AGE_IDENTITY", None),
            ("VISSUE_AGE_IDENTITIES", None),
            ("VISSUE_NO_DEFAULT_KEYS", None),
        ]);

        assert_eq!(default_identity_path(), Some(xdg.join("vissue/age.key")));
        assert!(default_identity_public_key().is_none());

        let (key_path, pub1) = generate_identity(None, false).unwrap();
        assert_eq!(key_path, xdg.join("vissue/age.key"));
        assert!(pub1.starts_with("age1"));
        assert!(generate_identity(Some(&key_path), false).is_err());
        let (_, pub2) = generate_identity(Some(&key_path), true).unwrap();
        assert_ne!(pub1, pub2);

        let (found_path, found_pub) = default_identity_public_key().unwrap();
        assert_eq!(found_path, key_path);
        assert_eq!(found_pub, pub2);

        // Cloud scope also checks ljos/cloud.age
        let cloud_key = xdg.join("ljos/cloud.age");
        let (_, cloud_pub) = generate_identity(Some(&cloud_key), true).unwrap();
        let loaded_cloud = load_identities("cloud");
        assert!(
            loaded_cloud
                .iter()
                .any(|k| k.to_public().to_string() == cloud_pub)
        );
        assert!(
            loaded_cloud
                .iter()
                .any(|k| k.to_public().to_string() == pub2)
        );

        // Direct env key, colon list, tilde expansion, and disabling default keys
        let id3 = age::x25519::Identity::generate();
        let id3_sec = id3.to_string().expose_secret().to_string();
        let id3_pub = id3.to_public().to_string();
        let home_key = home.join("extra.key");
        let (_, home_pub) = generate_identity(Some(&home_key), true).unwrap();

        {
            let _g2 = EnvGuard::new(&[
                ("VISSUE_AGE_IDENTITY", Some(&id3_sec)),
                ("VISSUE_AGE_IDENTITIES", Some("~/extra.key:none:")),
                ("VISSUE_NO_DEFAULT_KEYS", Some("1")),
            ]);
            assert!(env_disables_default_keys());
            let (p, pk) = default_identity_public_key().unwrap();
            assert_eq!(p, PathBuf::from("<env>"));
            assert_eq!(pk, id3_pub);
            let ids = load_identities("default");
            let pubs: Vec<String> = ids.iter().map(|i| i.to_public().to_string()).collect();
            assert!(pubs.contains(&id3_pub));
            assert!(pubs.contains(&home_pub));
            assert!(!pubs.contains(&pub2));
        }

        {
            let _g3 = EnvGuard::new(&[("VISSUE_AGE_IDENTITY", Some("none"))]);
            assert!(env_disables_default_keys());
            assert!(default_identity_public_key().is_none());
            assert!(load_identities("default").is_empty());
        }

        {
            let _g4 = EnvGuard::new(&[("VISSUE_AGE_IDENTITY", Some("~/extra.key"))]);
            let (p, pk) = default_identity_public_key().unwrap();
            assert_eq!(p, home_key);
            assert_eq!(pk, home_pub);
        }
    }

    #[test]
    fn recipients_resolution_enrollment_and_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let tracker = repo.join(".ljos/tickets");
        fs::create_dir_all(&tracker).unwrap();
        let layout = Layout::new(&tracker, IN_REPO_PREFIX);

        // No recipients anywhere -> error
        assert!(resolve_recipients(&layout, "default").is_err());

        // Fallback to sibling `<repo>/.ljos/sync.toml`
        let id1 = age::x25519::Identity::generate();
        let id2 = age::x25519::Identity::generate();
        let pub1 = id1.to_public().to_string();
        let pub2 = id2.to_public().to_string();
        fs::write(
            repo.join(".ljos/sync.toml"),
            format!("recipients = [\"{pub1}\"]\n[scopes.ops]\nrecipients = [\"{pub2}\"]\n"),
        )
        .unwrap();
        assert_eq!(
            resolve_recipients(&layout, "default").unwrap(),
            vec![pub1.clone()]
        );
        assert_eq!(
            resolve_recipients(&layout, "ops").unwrap(),
            vec![pub2.clone()]
        );

        // Invalid recipient rejected by enroll_recipient
        assert!(enroll_recipient(&layout, "default", "not-an-age-key").is_err());

        // Enroll into vissue.toml and verify idempotency
        let cfg_path = enroll_recipient(&layout, "default", &pub1).unwrap();
        assert!(cfg_path.exists());
        enroll_recipient(&layout, "default", &pub1).unwrap();
        enroll_recipient(&layout, "default", &pub2).unwrap();
        let resolved = resolve_recipients(&layout, "default").unwrap();
        assert_eq!(resolved.len(), 2);

        // recipients_file support and invalid key detection
        fs::write(tracker.join("extra.txt"), format!("# comment\n\n{pub1}\n")).unwrap();
        fs::write(
            tracker.join("vissue.toml"),
            "[encryption.scopes.file]\nrecipients_file = \"extra.txt\"\n[encryption.scopes.bad]\nrecipients = [\"age1invalid\"]\n",
        )
        .unwrap();
        assert_eq!(resolve_recipients(&layout, "file").unwrap(), vec![pub1]);
        assert!(resolve_recipients(&layout, "bad").is_err());
    }

    #[test]
    #[allow(clippy::cognitive_complexity)]
    fn envelope_binding_decrypt_and_reassembly_checks() {
        let tmp = tempfile::tempdir().unwrap();

        // read_envelope errors
        let bad_json = tmp.path().join("bad.srec");
        fs::write(&bad_json, b"not json").unwrap();
        assert!(read_envelope(&bad_json).is_err());

        let bad_ver = tmp.path().join("ver.srec");
        fs::write(
            &bad_ver,
            r#"{"v":99,"id":"a","scope":"s","r_fp":"f","ct":"x"}"#,
        )
        .unwrap();
        assert!(read_envelope(&bad_ver).is_err());

        let missing = tmp.path().join("missing.srec");
        fs::write(
            &missing,
            r#"{"v":1,"id":"","scope":"s","r_fp":"f","ct":"x"}"#,
        )
        .unwrap();
        assert!(read_envelope(&missing).is_err());

        // verify_inner_binding checks every field
        let env = Envelope {
            v: ENVELOPE_VERSION,
            id: "rec1".into(),
            scope: "default".into(),
            r_fp: "fp".into(),
            ct: "ct".into(),
        };
        let mut inner = make_record(RecordKind::SecretRevoke, "rec1");
        assert!(verify_inner_binding(&bad_json, &env, &inner, "demo", "demo-a1b2").is_ok());

        inner.v = 2;
        assert!(verify_inner_binding(&bad_json, &env, &inner, "demo", "demo-a1b2").is_err());
        inner.v = ENVELOPE_VERSION;
        assert!(verify_inner_binding(&bad_json, &env, &inner, "demo", "other-1").is_err());
        assert!(verify_inner_binding(&bad_json, &env, &inner, "other", "demo-a1b2").is_err());
        inner.scope = "ops".into();
        assert!(verify_inner_binding(&bad_json, &env, &inner, "demo", "demo-a1b2").is_err());
        inner.scope = "default".into();
        inner.record_id = "rec2".into();
        assert!(verify_inner_binding(&bad_json, &env, &inner, "demo", "demo-a1b2").is_err());

        // decrypt_bytes outcomes
        let id1 = age::x25519::Identity::generate();
        let id2 = age::x25519::Identity::generate();
        let ct = encrypt_bytes(b"hello", &[id1.to_public().to_string()]).unwrap();
        assert!(matches!(decrypt_bytes(&ct, &[id1]), DecryptAttempt::Ok(pt) if pt == b"hello"));
        assert!(matches!(
            decrypt_bytes(&ct, &[]),
            DecryptAttempt::NoMatchingKey
        ));
        assert!(matches!(
            decrypt_bytes(&ct, &[id2]),
            DecryptAttempt::NoMatchingKey
        ));
        let id_corrupt = age::x25519::Identity::generate();
        assert!(matches!(
            decrypt_bytes(b"corrupt", &[id_corrupt]),
            DecryptAttempt::Corrupt(_)
        ));

        // reassemble_parts single-part bad SHA
        let mut bad_sha = make_record(RecordKind::SecretAdd, "r1");
        bad_sha.secret = Some(SecretPayload {
            label: "k".into(),
            content_type: "text/plain".into(),
            encoding: "utf8".into(),
            data: "abc".into(),
            sha256: "0000".into(),
            bytes: 3,
        });
        assert!(reassemble_parts(vec![bad_sha]).is_err());

        // reassemble_parts multi-part total=0, incomplete, bad index, inconsistent manifest, and valid
        let payload = b"hello multipart world";
        let full_sha = sha256_hex(payload);
        let p0_b64 = base64::engine::general_purpose::STANDARD.encode(&payload[..10]);
        let p1_b64 = base64::engine::general_purpose::STANDARD.encode(&payload[10..]);
        let make_part = |idx: usize, total: usize, b64: &str, sha: &str| {
            let mut r = make_record(RecordKind::SecretAdd, &format!("p{idx}"));
            r.part = Some(PartInfo {
                group_id: "grp1".into(),
                index: idx,
                total,
                full_bytes: payload.len(),
                full_sha256: sha.into(),
            });
            r.secret = Some(SecretPayload {
                label: "big".into(),
                content_type: "application/octet-stream".into(),
                encoding: "base64".into(),
                data: b64.into(),
                sha256: sha256_hex(b64.as_bytes()),
                bytes: b64.len(),
            });
            r
        };

        assert!(reassemble_parts(vec![make_part(0, 0, &p0_b64, &full_sha)]).is_err());
        assert!(reassemble_parts(vec![make_part(0, 2, &p0_b64, &full_sha)]).is_err());
        assert!(
            reassemble_parts(vec![
                make_part(0, 2, &p0_b64, &full_sha),
                make_part(0, 2, &p1_b64, &full_sha),
            ])
            .is_err()
        );
        assert!(
            reassemble_parts(vec![
                make_part(0, 2, &p0_b64, &full_sha),
                make_part(1, 2, &p1_b64, "wrongsha"),
            ])
            .is_err()
        );
        let ok = reassemble_parts(vec![
            make_part(1, 2, &p1_b64, &full_sha),
            make_part(0, 2, &p0_b64, &full_sha),
        ])
        .unwrap();
        assert_eq!(ok.len(), 1);
        assert_eq!(ok[0].1, 2);
        let decoded = decode_secret_bytes(ok[0].0.secret.as_ref().unwrap()).unwrap();
        assert_eq!(decoded, payload);
    }

    #[test]
    #[allow(clippy::cognitive_complexity)]
    fn init_seal_secret_rekey_compact_unseal_and_verify_lifecycle() {
        let tmp = tempfile::tempdir().unwrap();
        let xdg = tmp.path().join("xdg");
        let cfg_file = tmp.path().join("vissue-user-config.toml");
        let repo = tmp.path().join("demo-repo");
        fs::create_dir_all(&xdg).unwrap();
        fs::create_dir_all(&repo).unwrap();

        let _g = EnvGuard::new(&[
            ("XDG_CONFIG_HOME", Some(xdg.to_str().unwrap())),
            ("VISSUE_CONFIG", Some(cfg_file.to_str().unwrap())),
            ("VISSUE_AGE_IDENTITY", None),
            ("LJOS_AGE_IDENTITY", None),
            ("VISSUE_AGE_IDENTITIES", None),
            ("VISSUE_NO_DEFAULT_KEYS", None),
            ("VISSUE_AGENT", Some("unit-seat")),
        ]);

        // 1. init_in_repo with auto-keygen + register + idempotency + force
        let init1 = init_in_repo(InitInRepoOpts {
            cwd: Some(&repo),
            register: true,
            ..Default::default()
        })
        .unwrap();
        assert!(!init1.already_initialized);
        assert!(init1.generated_key);
        assert!(init1.registered_config.is_some());
        assert_eq!(init1.project, "demo-repo");

        let init2 = init_in_repo(InitInRepoOpts {
            cwd: Some(&repo),
            ..Default::default()
        })
        .unwrap();
        assert!(init2.already_initialized);

        let init3 = init_in_repo(InitInRepoOpts {
            cwd: Some(&repo),
            force: true,
            no_keygen: true,
            recipients: &init1.recipients,
            ..Default::default()
        })
        .unwrap();
        assert!(!init3.already_initialized);

        let layout = Layout::new(&init1.tracker_root, IN_REPO_PREFIX);
        let project = &init1.project;

        // 2. Create plaintext issue, verify empty secret/summary views, then seal
        let created = crate::ops::create(
            &layout,
            project,
            "Secret ticket",
            crate::ops::CreateOpts::default(),
        )
        .unwrap();
        let id = created
            .split_whitespace()
            .find(|tok| tok.starts_with(&format!("{project}-")))
            .unwrap()
            .trim_end_matches(':')
            .to_string();
        let issues_org = layout.project_issues_path(project);
        assert!(
            summary_for_issue(&issues_org, project, &id, true)
                .unwrap()
                .is_none()
        );
        assert!(
            list_secrets(&layout, &id, false)
                .unwrap()
                .secrets
                .is_empty()
        );
        assert!(get_secret(&layout, &id, "missing", None).is_err());
        assert!(unseal_issue(&layout, &id, false).is_err());

        let seal_msg = seal_issue(&layout, &id, None).unwrap();
        assert!(seal_msg.contains("sealed"));
        assert!(seal_issue(&layout, &id, None).is_err());
        assert_eq!(list_sealed_ids(&issues_org).unwrap(), vec![id.clone()]);
        assert_eq!(
            list_sealed_ids_under(&init1.tracker_root.join(IN_REPO_PREFIX)).unwrap(),
            vec![id.clone()]
        );

        // 3. write_ticket_diff (no-op and real), tombstone, and replace
        let fold = load_sealed_ticket(&issues_org, project, &id)
            .unwrap()
            .unwrap();
        let old_h = fold.heading.clone().unwrap();
        assert!(
            write_ticket_diff(
                &layout,
                &issues_org,
                project,
                "default",
                &old_h,
                &old_h,
                fold.tips.clone()
            )
            .unwrap()
            .is_empty()
        );
        let mut new_h = old_h.clone();
        new_h.title = "Updated encrypted title".into();
        let diff_files = write_ticket_diff(
            &layout,
            &issues_org,
            project,
            "default",
            &old_h,
            &new_h,
            fold.tips.clone(),
        )
        .unwrap();
        assert_eq!(diff_files.len(), 1);
        let fold2 = load_sealed_ticket(&issues_org, project, &id)
            .unwrap()
            .unwrap();
        assert_eq!(
            fold2.heading.as_ref().unwrap().title,
            "Updated encrypted title"
        );

        write_ticket_tombstone(
            &layout,
            &issues_org,
            project,
            &id,
            "default",
            fold2.tips.clone(),
        )
        .unwrap();
        let fold_tomb = load_sealed_ticket(&issues_org, project, &id)
            .unwrap()
            .unwrap();
        assert!(fold_tomb.tombstoned);
        write_ticket_replace(
            &layout,
            &issues_org,
            project,
            &new_h,
            "default",
            fold_tomb.tips,
        )
        .unwrap();
        let fold_rep = load_sealed_ticket(&issues_org, project, &id)
            .unwrap()
            .unwrap();
        assert!(!fold_rep.tombstoned);

        // 4. Add UTF-8 + binary secrets, list, get (label + record_id), revoke, locked view
        assert!(
            add_secret(
                &layout,
                &id,
                AddSecretOpts {
                    label: "   ",
                    data: b"x",
                    content_type: None,
                    scope: None,
                },
            )
            .is_err()
        );
        let s1 = add_secret(
            &layout,
            &id,
            AddSecretOpts {
                label: "api_key",
                data: b"tok-v1",
                content_type: None,
                scope: None,
            },
        )
        .unwrap();
        let _s2 = add_secret(
            &layout,
            &id,
            AddSecretOpts {
                label: "api_key",
                data: b"tok-v2",
                content_type: Some("text/plain"),
                scope: None,
            },
        )
        .unwrap();
        let _sbin = add_secret(
            &layout,
            &id,
            AddSecretOpts {
                label: "raw_blob",
                data: &[0xff, 0x00, 0xfe, 0x01],
                content_type: None,
                scope: None,
            },
        )
        .unwrap();

        let active = list_secrets(&layout, &id, false).unwrap();
        assert_eq!(active.secrets.len(), 2);
        let all = list_secrets(&layout, &id, true).unwrap();
        assert_eq!(all.secrets.len(), 3);
        assert_eq!(
            get_secret(&layout, &id, "api_key", None).unwrap().value,
            b"tok-v2"
        );
        assert_eq!(
            get_secret(&layout, &id, "", Some(&s1.record_id[..8]))
                .unwrap()
                .value,
            b"tok-v1"
        );
        assert!(get_secret(&layout, &id, "", Some("nonexistent")).is_err());

        assert!(revoke_secret(&layout, &id, "  ", None, None).is_err());
        revoke_secret(&layout, &id, "raw_blob", Some("rotated"), None).unwrap();
        assert!(get_secret(&layout, &id, "raw_blob", None).is_err());

        // Locked view without keys
        {
            let _nokey = EnvGuard::new(&[("VISSUE_AGE_IDENTITY", Some("none"))]);
            let locked_view = list_secrets(&layout, &id, false).unwrap();
            assert!(locked_view.locked);
            assert!(get_secret(&layout, &id, "api_key", None).is_err());
            assert!(compact_issue(&layout, &id, None, false).is_err());
            let locked_verify = verify_issue(&layout, &id).unwrap();
            assert!(locked_verify.is_ok());
            assert!(locked_verify.locked_records > 0);
            assert!(!locked_verify.warnings.is_empty());
        }

        // 5. Rekey (skip, dry_run, force, rotate to 2nd key, rekey_all)
        let r_skip = rekey_issue(&layout, &id, None, false, false).unwrap();
        assert_eq!(r_skip.records_rekeyed, 0);
        assert!(r_skip.records_skipped > 0);
        let r_dry = rekey_issue(&layout, &id, None, true, true).unwrap();
        assert!(r_dry.dry_run);
        assert!(r_dry.records_rekeyed > 0);

        let id2 = age::x25519::Identity::generate();
        let pub2 = id2.to_public().to_string();
        enroll_recipient(&layout, "default", &pub2).unwrap();
        let stale = verify_all(&layout).unwrap();
        assert!(stale.stale_rekey_records > 0);
        assert!(!stale.warnings.is_empty());

        let r_all = rekey_all(&layout, None, false, false).unwrap();
        assert!(r_all.records_rekeyed > 0);
        let clean = verify_all(&layout).unwrap();
        assert!(clean.is_ok());
        assert_eq!(clean.stale_rekey_records, 0);

        // 6. Compact (keep revoked, then drop revoked)
        let c1 = compact_issue(&layout, &id, None, false).unwrap();
        assert!(c1.records_after <= c1.records_before);
        let c2 = compact_issue(&layout, &id, None, true).unwrap();
        assert!(c2.secrets_dropped >= 1);
        assert_eq!(verify_project(&layout, project).unwrap().errors.len(), 0);

        // 7. Unseal keeping secrets, then re-seal and unseal dropping secrets
        let u1 = unseal_issue(&layout, &id, false).unwrap();
        assert!(u1.contains("unsealed"));
        assert_eq!(
            get_secret(&layout, &id, "api_key", None).unwrap().value,
            b"tok-v2"
        );
        seal_issue(&layout, &id, None).unwrap();
        let u2 = unseal_issue(&layout, &id, true).unwrap();
        assert!(u2.contains("unsealed"));
        assert!(!sealed_dir(&issues_org, &id).exists());

        // 8. verify_issue catches corrupt envelope + invalid base64 + invalid inner JSON
        seal_issue(&layout, &id, None).unwrap();
        let dir = sealed_dir(&issues_org, &id);
        fs::write(dir.join("0000000000001-corrupt.srec"), b"{not valid json").unwrap();
        fs::write(
            dir.join("0000000000002-badb64.srec"),
            r#"{"v":1,"id":"x","scope":"default","r_fp":"0000","ct":"!!!not-b64!!!"}"#,
        )
        .unwrap();
        let bad_inner_ct = encrypt_bytes(b"not-json-inner", &init1.recipients).unwrap();
        let bad_inner_b64 = base64::engine::general_purpose::STANDARD.encode(&bad_inner_ct);
        fs::write(
            dir.join("0000000000003-badinner.srec"),
            format!(r#"{{"v":1,"id":"y","scope":"default","r_fp":"0000","ct":"{bad_inner_b64}"}}"#),
        )
        .unwrap();
        let vr = verify_issue(&layout, &id).unwrap();
        assert!(!vr.is_ok());
        assert!(vr.errors.len() >= 3);
    }

    #[test]
    fn a_sealed_chunk_is_never_read_in_part() {
        crate::store::assert_no_part_reads(write_immutable_srec);
    }

    /// Readers show a ticket and look it up through the router, the way
    /// `vissue show` does, while one thread seals and unseals it 60 times.
    /// Not one read may fail or miss the ticket, and the sealer must finish
    /// its cycles inside `DEADLINE` while the readers keep reading.
    #[test]
    fn shows_never_fail_while_a_ticket_is_sealed_and_unsealed() {
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        use std::time::{Duration, Instant};
        const CYCLES: usize = 60;
        const READERS: usize = 4;
        // The readers stop at this deadline, so a starved sealer then
        // finishes and the test fails on the count instead of hanging.
        const DEADLINE: Duration = Duration::from_secs(90);
        let tmp = tempfile::tempdir().unwrap();
        let xdg = tmp.path().join("xdg");
        let cfg_file = tmp.path().join("vissue-user-config.toml");
        let repo = tmp.path().join("race-repo");
        fs::create_dir_all(&xdg).unwrap();
        fs::create_dir_all(&repo).unwrap();
        let env = [
            ("XDG_CONFIG_HOME", Some(xdg.to_str().unwrap())),
            ("VISSUE_CONFIG", Some(cfg_file.to_str().unwrap())),
            ("VISSUE_AGE_IDENTITY", None),
            ("LJOS_AGE_IDENTITY", None),
            ("VISSUE_AGE_IDENTITIES", None),
            ("VISSUE_NO_DEFAULT_KEYS", None),
            ("VISSUE_AGENT", Some("unit-seat")),
        ];
        let _g = EnvGuard::new(&env);
        let init = init_in_repo(InitInRepoOpts {
            cwd: Some(&repo),
            register: true,
            ..Default::default()
        })
        .unwrap();
        let layout = Layout::new(&init.tracker_root, IN_REPO_PREFIX);
        let created = crate::ops::create(
            &layout,
            &init.project,
            "Racing ticket",
            crate::ops::CreateOpts::default(),
        )
        .unwrap();
        let id = created
            .split_whitespace()
            .find(|tok| tok.starts_with(&format!("{}-", init.project)))
            .unwrap()
            .trim_end_matches(':')
            .to_string();
        let done = AtomicBool::new(false);
        let reads = AtomicUsize::new(0);
        let cycles = AtomicUsize::new(0);
        let failed: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let moved_err: Mutex<Option<String>> = Mutex::new(None);
        std::thread::scope(|s| {
            for _ in 0..READERS {
                s.spawn(|| {
                    let _g = EnvGuard::new(&env);
                    let router = crate::router::Router::unrouted(layout.clone());
                    while !done.load(Ordering::Acquire) {
                        if let Err(err) = router.find_by_id(&id) {
                            failed.lock().unwrap().push(format!("lookup: {err:#}"));
                        }
                        match crate::report::show(&layout, &id) {
                            Ok(text) if text.contains(&format!("ID:       {id}")) => {}
                            Ok(text) => failed.lock().unwrap().push(format!("show: {text}")),
                            Err(err) => failed.lock().unwrap().push(format!("show: {err:#}")),
                        }
                        reads.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
            let sealer = s.spawn(|| {
                let _g = EnvGuard::new(&env);
                for _ in 0..CYCLES {
                    let moved = seal_issue(&layout, &id, None)
                        .and_then(|_| unseal_issue(&layout, &id, false));
                    if let Err(err) = moved {
                        *moved_err.lock().unwrap() = Some(format!("{err:#}"));
                        break;
                    }
                    cycles.fetch_add(1, Ordering::Relaxed);
                }
            });
            let started = Instant::now();
            while !sealer.is_finished() && started.elapsed() < DEADLINE {
                std::thread::sleep(Duration::from_millis(20));
            }
            let starved = !sealer.is_finished();
            let by_deadline = cycles.load(Ordering::Relaxed);
            done.store(true, Ordering::Release);
            sealer.join().unwrap();
            assert!(
                !starved,
                "the sealer ran {by_deadline} of {CYCLES} cycles in {DEADLINE:?} while {READERS} readers read"
            );
        });
        if let Some(err) = moved_err.into_inner().unwrap() {
            panic!("a seal or unseal failed: {err}");
        }
        let failed = failed.into_inner().unwrap();
        assert!(
            failed.is_empty(),
            "{} of {} reads failed; first: {:?}",
            failed.len(),
            reads.load(Ordering::Relaxed),
            failed.first()
        );
        assert!(reads.load(Ordering::Relaxed) > 0, "no read ran");
    }

    /// `migrate-ledger` keeps the heading of an issue that it took in from the
    /// board. A seal removes that copy with the others.
    #[test]
    fn a_seal_leaves_no_copy_in_the_headings_taken_in() {
        let tmp = tempfile::tempdir().unwrap();
        let xdg = tmp.path().join("xdg");
        let cfg_file = tmp.path().join("vissue-user-config.toml");
        let repo = tmp.path().join("board-repo");
        fs::create_dir_all(&xdg).unwrap();
        fs::create_dir_all(&repo).unwrap();
        let _g = EnvGuard::new(&[
            ("XDG_CONFIG_HOME", Some(xdg.to_str().unwrap())),
            ("VISSUE_CONFIG", Some(cfg_file.to_str().unwrap())),
            ("VISSUE_AGE_IDENTITY", None),
            ("LJOS_AGE_IDENTITY", None),
            ("VISSUE_AGE_IDENTITIES", None),
            ("VISSUE_NO_DEFAULT_KEYS", None),
            ("VISSUE_AGENT", Some("unit-seat")),
        ]);
        let init = init_in_repo(InitInRepoOpts {
            cwd: Some(&repo),
            register: true,
            ..Default::default()
        })
        .unwrap();
        let layout = Layout::new(&init.tracker_root, IN_REPO_PREFIX);
        let board = layout.project_issues_path(&init.project);
        let ids = ["open", "shut"].map(|tail| format!("{}-{tail}", init.project));
        let write_board = |title: &str| {
            let mut doc = IssueDoc::empty(&init.project, board.clone());
            let heading = |id: &String| {
                format!("* TODO [#B] {title} {id}\n:PROPERTIES:\n:ID:         {id}\n:END:\n")
            };
            doc.preamble = crate::store::default_preamble(&init.project);
            let text = doc.render_string() + &ids.each_ref().map(heading).join("\n");
            fs::write(&board, text).unwrap();
        };
        for title in ["As it was", "As it is"] {
            write_board(title);
            crate::ledger::migrate(&layout, false).unwrap();
        }
        let taken = ledger::issues_dir(&board).join(".board.org");
        let [open, shut] = &ids;
        assert!(fs::read_to_string(&taken).unwrap().contains(shut.as_str()));

        let sealed = seal_issue(&layout, shut, None).unwrap();
        assert!(sealed.contains("(3 file(s))"), "{sealed}");
        for file in [&taken, &board] {
            let text = fs::read_to_string(file).unwrap();
            assert!(!text.contains(shut.as_str()), "{}: {text}", file.display());
            assert!(text.contains(open.as_str()), "{}: {text}", file.display());
        }
    }

    /// A seal or unseal of an id refiled out of the project it names waits
    /// for a reader that holds that project's shared lock, which is the lock
    /// a text show of the id takes.
    #[test]
    fn a_seal_of_a_refiled_id_waits_for_a_show_on_the_named_project() {
        writes_of_a_refiled_id_wait_for_a_show_on_the_named_project(&[
            ("seal", |layout, id| seal_issue(layout, id, None)),
            ("unseal", |layout, id| unseal_issue(layout, id, false)),
        ]);
    }

    /// A note and a second refile of an id refiled out of the project it
    /// names wait for a reader that holds that project's shared lock. A note
    /// writes the file the id lives in, and a refile moves the id out of it.
    #[test]
    fn a_note_or_refile_of_a_refiled_id_waits_for_a_show_on_the_named_project() {
        writes_of_a_refiled_id_wait_for_a_show_on_the_named_project(&[
            ("note", |layout, id| {
                crate::ops::note(layout, id, "noted after the refile")
            }),
            ("refile", |layout, id| {
                crate::ops::refile(layout, id, "third")
            }),
        ]);
    }

    /// A reject of an id refiled out of the project it names waits for a
    /// reader that holds that project's shared lock. The reject cancels the
    /// id in the file it lives in.
    #[test]
    fn a_reject_of_a_refiled_id_waits_for_a_show_on_the_named_project() {
        writes_of_a_refiled_id_wait_for_a_show_on_the_named_project(&[("reject", |layout, id| {
            crate::ops::reject(
                layout,
                id,
                crate::ops::RejectOpts {
                    project: Some("third"),
                    ..crate::ops::RejectOpts::default()
                },
            )
        })]);
    }

    /// A release of every claim one holder has waits for a reader that took
    /// the shared lock of the project a refiled id names. The release
    /// rewrites only the file the id lives in.
    #[test]
    fn a_release_of_a_holder_waits_for_a_show_of_a_refiled_id() {
        writes_of_a_refiled_id_wait_for_a_show_on_the_named_project(&[
            ("claim", |layout, id| {
                crate::ops::claim_as(layout, id, false, "ada")
            }),
            ("release", |layout, _| {
                crate::ops::release_holder_as(layout, "ada", None, None, false, "ada")
            }),
        ]);
    }

    /// A normalize waits for a reader that took the shared lock of the
    /// project a refiled id names, when it runs on the project the id lives
    /// in. A legacy key planted on the id gives it a board to rewrite, and
    /// it does not rewrite the named project.
    #[test]
    fn a_normalize_waits_for_a_show_of_a_refiled_id() {
        writes_of_a_refiled_id_wait_for_a_show_on_the_named_project(&[(
            "normalize",
            |layout, id| {
                let (_, path, _) = find_by_id(layout, id)?.expect("the refiled id");
                let text = fs::read_to_string(&path)?;
                let at = text.find(":END:").expect("a property drawer");
                let planted = format!("{}:BLOCKEDBY:  {id}-none\n{}", &text[..at], &text[at..]);
                fs::write(&path, planted)?;
                crate::ops::normalize(layout, Some("other"), false)
            },
        )]);
    }

    /// A rekey of all ids waits for a reader that took the shared lock of
    /// the project a refiled sealed id names. The forced rekey rewrites the
    /// chunk in the file the id lives in. The named project has no sealed id,
    /// so the rekey rewrites nothing there.
    #[test]
    fn a_rekey_of_all_ids_waits_for_a_show_of_a_refiled_id() {
        writes_of_a_refiled_id_wait_for_a_show_on_the_named_project(&[
            ("seal", |layout, id| seal_issue(layout, id, None)),
            ("rekey", |layout, _| {
                rekey_all(layout, None, true, false).map(|out| format!("{out:?}"))
            }),
            ("unseal", |layout, id| unseal_issue(layout, id, false)),
        ]);
    }

    /// Write the target record for `branch` and return its id.
    fn target_record(layout: &Layout, branch: &str) -> Result<String> {
        let out = crate::target::apply(
            layout,
            &crate::target::TargetEdit {
                repo: Some("github:acme/widgets".to_string()),
                branch: Some(branch.to_string()),
                ..crate::target::TargetEdit::default()
            },
        )?;
        Ok(out.trim().to_string())
    }

    /// A target edit and a retarget of an id refiled out of the project it
    /// names wait for a reader that holds that project's shared lock. Both
    /// write the file the id lives in, as a note does.
    #[test]
    fn a_target_edit_of_a_refiled_id_waits_for_a_show_on_the_named_project() {
        writes_of_a_refiled_id_wait_for_a_show_on_the_named_project(&[
            ("target add", |layout, id| {
                let add = target_record(layout, "feat-one")?;
                crate::target::apply(
                    layout,
                    &crate::target::TargetEdit {
                        issue: Some(id.to_string()),
                        add: vec![add],
                        ..crate::target::TargetEdit::default()
                    },
                )
            }),
            ("retarget", |layout, id| {
                let from = target_record(layout, "feat-one")?;
                let to = target_record(layout, "feat-two")?;
                crate::target::apply(
                    layout,
                    &crate::target::TargetEdit {
                        issue: Some(id.to_string()),
                        from: Some(from),
                        to: Some(to),
                        ..crate::target::TargetEdit::default()
                    },
                )
            }),
        ]);
    }

    type RefiledWrite = fn(&Layout, &str) -> Result<String>;

    /// Refile a new id to `other`, then run each write while a reader holds
    /// the shared lock of the project the id names, and fail when one ends
    /// before the reader lets go. `third` is there for a write to refile to.
    fn writes_of_a_refiled_id_wait_for_a_show_on_the_named_project(
        writes: &[(&str, RefiledWrite)],
    ) {
        use std::sync::mpsc;
        use std::time::Duration;
        const HELD: Duration = Duration::from_secs(2);
        const REACH: Duration = Duration::from_secs(10);
        let tmp = tempfile::tempdir().unwrap();
        let xdg = tmp.path().join("xdg");
        let cfg_file = tmp.path().join("vissue-user-config.toml");
        let repo = tmp.path().join("refile-repo");
        fs::create_dir_all(&xdg).unwrap();
        fs::create_dir_all(&repo).unwrap();
        let env = [
            ("XDG_CONFIG_HOME", Some(xdg.to_str().unwrap())),
            ("VISSUE_CONFIG", Some(cfg_file.to_str().unwrap())),
            ("VISSUE_AGE_IDENTITY", None),
            ("LJOS_AGE_IDENTITY", None),
            ("VISSUE_AGE_IDENTITIES", None),
            ("VISSUE_NO_DEFAULT_KEYS", None),
        ];
        let _g = EnvGuard::new(&env);
        let init = init_in_repo(InitInRepoOpts {
            cwd: Some(&repo),
            register: true,
            ..Default::default()
        })
        .unwrap();
        let layout = Layout::new(&init.tracker_root, IN_REPO_PREFIX);
        let other = layout.project_issues_path("other");
        fs::create_dir_all(other.parent().unwrap()).unwrap();
        fs::write(&other, "#+VISSUE: 1\n#+TODO: TODO | DONE\n").unwrap();
        let third = layout.project_issues_path("third");
        fs::create_dir_all(third.parent().unwrap()).unwrap();
        fs::write(&third, "#+VISSUE: 1\n#+TODO: TODO | DONE\n").unwrap();
        let created = crate::ops::create(
            &layout,
            &init.project,
            "Refiled ticket",
            crate::ops::CreateOpts::default(),
        )
        .unwrap();
        let id = created
            .split_whitespace()
            .find(|tok| tok.starts_with(&format!("{}-", init.project)))
            .unwrap()
            .trim_end_matches(':')
            .to_string();
        crate::ops::refile(&layout, &id, "other").unwrap();
        let (_, resident, _) = find_by_id(&layout, &id).unwrap().unwrap();
        assert_eq!(resident, other);
        let named = layout.project_issues_path(&init.project);

        for &(name, moved) in writes {
            let (held_tx, held_rx) = mpsc::channel();
            let (go_tx, go_rx) = mpsc::channel::<()>();
            let (done_tx, done_rx) = mpsc::channel();
            let (layout, id, env, named) = (&layout, id.as_str(), &env, named.as_path());
            let (early, locked) = std::thread::scope(|s| {
                let reader = s.spawn(move || {
                    let _g = EnvGuard::new(env);
                    crate::store::with_id_read_lock(layout, id, || {
                        held_tx.send(()).unwrap();
                        let _ = go_rx.recv_timeout(REACH);
                        Ok(())
                    })
                });
                held_rx
                    .recv_timeout(REACH)
                    .expect("the reader never took the lock");
                let writer = s.spawn(move || {
                    let _g = EnvGuard::new(env);
                    let locked = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
                    let _clear = {
                        let locked = std::rc::Rc::clone(&locked);
                        let named = named.to_path_buf();
                        crate::store::hooks::set(move |at| {
                            if at == crate::store::hooks::At::MidWrite {
                                locked
                                    .borrow_mut()
                                    .push(crate::store::issues_lock_is_held(&named));
                            }
                        })
                    };
                    let out = moved(layout, id);
                    let _ = done_tx.send(());
                    out.map(|_| locked.take())
                });
                let early = done_rx.recv_timeout(HELD).is_ok();
                go_tx.send(()).unwrap();
                reader.join().unwrap().unwrap();
                let locked = writer.join().unwrap().unwrap();
                (early, locked)
            });
            assert!(
                !early,
                "the {name} finished while a show held the named project's lock"
            );
            // A target edit writes the target record under that record's lock
            // first, so only the last write must hold the named project's.
            assert_eq!(
                locked.last(),
                Some(&true),
                "the {name} made its last write without the named project's lock: {locked:?}"
            );
        }
        let shown = crate::report::show(&layout, &id).unwrap();
        assert!(shown.contains(&format!("ID:       {id}")), "{shown}");
    }
}
