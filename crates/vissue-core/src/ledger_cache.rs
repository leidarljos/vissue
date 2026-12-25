//! Persistent per-project binary cache for folded plaintext ledger `.org` files.
//!
//! Only plaintext `.org` files under `<project>/issues/` are cached; sealed
//! encrypted tickets (`.sealed/`) are never written here and are always loaded
//! live. Every entry is validated against its file's `(len, mtime, ino)` stamp
//! plus a racy-clean guard (`mtime_sec < cache_built_sec`), and the entire
//! payload is protected by an XXH3-64 checksum so any corruption or version
//! mismatch silently falls back to a fresh parse.

use std::collections::HashMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use rayon::prelude::*;
use xxhash_rust::xxh3::xxh3_64;

use crate::error::Result;
use crate::model::{IssueHeading, LogEntry};

const MAGIC: [u8; 8] = *b"VISLGC02";
/// The directory of this format. A fold that a vissue with other reading rules
/// stored never answers here, and the two do not write over each other.
const FORMAT_DIR: &str = "ledger-v2";
/// The directory of the format before this one.
const FORMER_DIR: &str = "ledger-v1";
/// How long a former file stays after its last write, for a process of an
/// older vissue that still runs.
const FORMER_KEPT: Duration = Duration::from_secs(24 * 60 * 60);
const NO_PREAMBLE: u32 = u32::MAX;
const HEADER_LEN: usize = 8 + 8 + 8; // magic + checksum + built_sec

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    mtime_sec: i64,
    mtime_nsec: u32,
    ino: u64,
}

/// One folded plaintext ledger file returned to `ledger::load`.
#[derive(Debug)]
pub(crate) struct CachedLoaded {
    pub(crate) file: PathBuf,
    pub(crate) preamble: Option<String>,
    pub(crate) heading: IssueHeading,
    pub(crate) tombstoned: bool,
}

/// Result of parsing one ledger file on a cache miss.
#[derive(Debug)]
pub(crate) struct ParsedForCache {
    pub(crate) entry: CachedLoaded,
    pub(crate) cacheable: bool,
}

#[derive(Debug)]
struct ResolvedEntry {
    name: String,
    stamp: FileStamp,
    loaded: CachedLoaded,
    was_hit: bool,
    cacheable: bool,
}

#[derive(Debug)]
struct DiskEntry {
    stamp: FileStamp,
    preamble_idx: u32,
    tombstoned: bool,
    heading: IssueHeading,
}

#[derive(Debug)]
struct DiskCache {
    built_sec: i64,
    preambles: Vec<String>,
    entries: HashMap<String, DiskEntry>,
}

/// Load every `.org` file in `dir`, reusing valid entries from the per-project
/// disk cache and parsing misses in parallel.
pub(crate) fn read_dir_cached<F>(dir: &Path, parse_one: F) -> Result<Vec<CachedLoaded>>
where
    F: Fn(&Path) -> Result<ParsedForCache> + Sync,
{
    let cache_path = cache_file_path(dir);
    read_dir_cached_at(dir, cache_path.as_deref(), parse_one)
}

fn read_dir_cached_at<F>(
    dir: &Path,
    cache_path: Option<&Path>,
    parse_one: F,
) -> Result<Vec<CachedLoaded>>
where
    F: Fn(&Path) -> Result<ParsedForCache> + Sync,
{
    let mut entries_on_disk: Vec<(String, PathBuf)> = Vec::new();
    for entry in
        fs::read_dir(dir).map_err(|err| anyhow::anyhow!("read {}: {err}", dir.display()))?
    {
        let entry = entry.map_err(anyhow::Error::from)?;
        let fname = entry.file_name();
        let Some(name) = fname.to_str() else {
            continue;
        };
        if name.starts_with('.') || !name.ends_with(".org") {
            continue;
        }
        entries_on_disk.push((name.to_string(), entry.path()));
    }
    if entries_on_disk.is_empty() {
        return Ok(Vec::new());
    }

    let existing = cache_path.and_then(read_cache_file);

    // Parallel stat + hit/miss classification, preserving directory order.
    let setup_files = crate::org::current_or_new_setup_file_cache();
    let results: Vec<Result<ResolvedEntry>> = if entries_on_disk.len() >= 16 {
        entries_on_disk
            .into_par_iter()
            .map(|(name, path)| {
                resolve_one(&name, &path, existing.as_ref(), &setup_files, &parse_one)
            })
            .collect()
    } else {
        entries_on_disk
            .into_iter()
            .map(|(name, path)| {
                resolve_one(&name, &path, existing.as_ref(), &setup_files, &parse_one)
            })
            .collect()
    };

    let mut out = Vec::with_capacity(results.len());
    let mut to_store: Vec<(String, FileStamp, usize)> = Vec::new();
    let mut dirty = false;
    let mut hit_count = 0usize;

    for res in results {
        let resolved = res?;
        if resolved.was_hit {
            hit_count += 1;
        } else {
            dirty = true;
        }
        let idx = out.len();
        out.push(resolved.loaded);
        if resolved.cacheable && resolved.stamp.mtime_sec > 0 {
            to_store.push((resolved.name, resolved.stamp, idx));
        }
    }

    let pruned = existing
        .as_ref()
        .is_some_and(|c| c.entries.len() != hit_count);

    if (dirty || pruned)
        && !to_store.is_empty()
        && let Some(path) = cache_path
    {
        write_cache_file(path, &out, &to_store);
    }

    Ok(out)
}

fn resolve_one<F>(
    name: &str,
    path: &Path,
    existing: Option<&DiskCache>,
    setup_files: &crate::org::SetupFileCache,
    parse_one: &F,
) -> Result<ResolvedEntry>
where
    F: Fn(&Path) -> Result<ParsedForCache> + Sync,
{
    let stamp = fs::metadata(path)
        .map(|m| file_stamp(&m))
        .unwrap_or(FileStamp {
            len: 0,
            mtime_sec: 0,
            mtime_nsec: 0,
            ino: 0,
        });
    if let Some(cache) = existing
        && stamp.mtime_sec > 0
        && stamp.mtime_sec < cache.built_sec
        && let Some(hit) = cache.entries.get(name)
        && hit.stamp == stamp
    {
        let preamble = if hit.preamble_idx == NO_PREAMBLE {
            None
        } else {
            cache.preambles.get(hit.preamble_idx as usize).cloned()
        };
        let loaded = CachedLoaded {
            file: path.to_path_buf(),
            preamble,
            heading: hit.heading.clone(),
            tombstoned: hit.tombstoned,
        };
        return Ok(ResolvedEntry {
            name: name.to_string(),
            stamp,
            loaded,
            was_hit: true,
            cacheable: true,
        });
    }
    let parsed = crate::org::with_setup_file_cache(setup_files, || parse_one(path))?;
    Ok(ResolvedEntry {
        name: name.to_string(),
        stamp,
        loaded: parsed.entry,
        was_hit: false,
        cacheable: parsed.cacheable,
    })
}

fn file_stamp(meta: &fs::Metadata) -> FileStamp {
    let (mtime_sec, mtime_nsec) = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or((0, 0), |d| {
            (i64::try_from(d.as_secs()).unwrap_or(0), d.subsec_nanos())
        });
    #[cfg(unix)]
    let ino = {
        use std::os::unix::fs::MetadataExt as _;
        meta.ino()
    };
    #[cfg(not(unix))]
    let ino = 0u64;
    FileStamp {
        len: meta.len(),
        mtime_sec,
        mtime_nsec,
        ino,
    }
}

fn now_unix_sec() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .unwrap_or(0)
}

fn cache_root_dir() -> Option<PathBuf> {
    if std::env::var_os("VISSUE_NO_CACHE").is_some_and(|v| !v.is_empty() && v != "0") {
        return None;
    }
    if let Some(dir) = std::env::var_os("VISSUE_CACHE_DIR")
        && !dir.is_empty()
    {
        return Some(PathBuf::from(dir).join(FORMAT_DIR));
    }
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME")
        && !xdg.is_empty()
    {
        return Some(PathBuf::from(xdg).join("vissue").join(FORMAT_DIR));
    }
    std::env::var_os("HOME").filter(|h| !h.is_empty()).map(|h| {
        PathBuf::from(h)
            .join(".cache")
            .join("vissue")
            .join(FORMAT_DIR)
    })
}

fn cache_file_path(issues_dir: &Path) -> Option<PathBuf> {
    let root = cache_root_dir()?;
    let abs = if issues_dir.is_absolute() {
        issues_dir.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|c| c.join(issues_dir))
            .unwrap_or_else(|_| issues_dir.to_path_buf())
    };
    let key = xxh3_64(abs.as_os_str().as_encoded_bytes());
    Some(root.join(format!("{key:016x}.bin")))
}

fn read_cache_file(path: &Path) -> Option<DiskCache> {
    let bytes = fs::read(path).ok()?;
    decode_cache(&bytes)
}

fn write_cache_file(path: &Path, loaded: &[CachedLoaded], to_store: &[(String, FileStamp, usize)]) {
    let Some(parent) = path.parent() else {
        return;
    };
    if fs::create_dir_all(parent).is_err() {
        return;
    }
    let bytes = encode_cache(now_unix_sec(), loaded, to_store);
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(
        ".tmp-{}-{seq}-{}",
        std::process::id(),
        path.file_name().and_then(|n| n.to_str()).unwrap_or("cache")
    ));
    let Ok(mut file) = fs::File::create(&tmp) else {
        return;
    };
    if file.write_all(&bytes).is_err() {
        let _ = fs::remove_file(&tmp);
        return;
    }
    drop(file);
    if fs::rename(&tmp, path).is_err() {
        let _ = fs::remove_file(&tmp);
        return;
    }
    drop_former(path);
}

/// Remove the file the former format kept for the project of `path`, once
/// nothing has written it for [`FORMER_KEPT`].
fn drop_former(path: &Path) {
    let Some((dir, name)) = path.parent().zip(path.file_name()) else {
        return;
    };
    let former = dir.with_file_name(FORMER_DIR).join(name);
    let idle = fs::metadata(&former)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|written| written.elapsed().ok());
    if idle.is_some_and(|idle| idle > FORMER_KEPT) {
        let _ = fs::remove_file(&former);
    }
}

fn encode_cache(
    built_sec: i64,
    loaded: &[CachedLoaded],
    to_store: &[(String, FileStamp, usize)],
) -> Vec<u8> {
    let mut preambles: Vec<&str> = Vec::new();
    let mut preamble_map: HashMap<&str, u32> = HashMap::new();
    let mut indices: Vec<u32> = Vec::with_capacity(to_store.len());
    for (_, _, idx) in to_store {
        let p_idx = match loaded[*idx].preamble.as_deref() {
            None => NO_PREAMBLE,
            Some(text) => {
                if let Some(&existing) = preamble_map.get(text) {
                    existing
                } else {
                    let next = u32::try_from(preambles.len()).unwrap_or(NO_PREAMBLE);
                    if next == NO_PREAMBLE {
                        NO_PREAMBLE
                    } else {
                        preambles.push(text);
                        preamble_map.insert(text, next);
                        next
                    }
                }
            }
        };
        indices.push(p_idx);
    }

    let mut buf = Vec::with_capacity(HEADER_LEN + to_store.len() * 256);
    buf.extend_from_slice(&MAGIC);
    buf.extend_from_slice(&0u64.to_le_bytes()); // checksum placeholder
    buf.extend_from_slice(&built_sec.to_le_bytes());

    put_u32(&mut buf, u32::try_from(preambles.len()).unwrap_or(0));
    for text in &preambles {
        put_str(&mut buf, text);
    }

    put_u32(&mut buf, u32::try_from(to_store.len()).unwrap_or(0));
    for ((name, stamp, idx), p_idx) in to_store.iter().zip(indices) {
        let item = &loaded[*idx];
        put_str(&mut buf, name);
        put_u64(&mut buf, stamp.len);
        put_i64(&mut buf, stamp.mtime_sec);
        put_u32(&mut buf, stamp.mtime_nsec);
        put_u64(&mut buf, stamp.ino);
        put_u32(&mut buf, p_idx);
        buf.push(u8::from(item.tombstoned));
        encode_heading(&mut buf, &item.heading);
    }

    let checksum = xxh3_64(&buf[16..]);
    buf[8..16].copy_from_slice(&checksum.to_le_bytes());
    buf
}

fn decode_cache(bytes: &[u8]) -> Option<DiskCache> {
    if bytes.len() < HEADER_LEN || bytes[0..8] != MAGIC {
        return None;
    }
    let expected = u64::from_le_bytes(bytes[8..16].try_into().ok()?);
    if xxh3_64(&bytes[16..]) != expected {
        return None;
    }
    let mut r = Reader {
        buf: bytes,
        pos: 16,
    };
    let built_sec = r.get_i64()?;
    let preamble_count = usize::try_from(r.get_u32()?).ok()?;
    let mut preambles = Vec::with_capacity(preamble_count.min(1024));
    for _ in 0..preamble_count {
        preambles.push(r.get_str()?);
    }
    let entry_count = usize::try_from(r.get_u32()?).ok()?;
    let mut entries = HashMap::with_capacity(entry_count.min(65536));
    for _ in 0..entry_count {
        let file_name = r.get_str()?;
        let stamp = FileStamp {
            len: r.get_u64()?,
            mtime_sec: r.get_i64()?,
            mtime_nsec: r.get_u32()?,
            ino: r.get_u64()?,
        };
        let preamble_idx = r.get_u32()?;
        let tombstoned = r.get_u8()? != 0;
        let heading = decode_heading(&mut r)?;
        entries.insert(
            file_name,
            DiskEntry {
                stamp,
                preamble_idx,
                tombstoned,
                heading,
            },
        );
    }
    if r.pos != bytes.len() {
        return None;
    }
    Some(DiskCache {
        built_sec,
        preambles,
        entries,
    })
}

fn encode_heading(buf: &mut Vec<u8>, h: &IssueHeading) {
    put_str(buf, &h.id);
    put_str(buf, &h.title);
    put_str(buf, &h.state);
    put_u32(buf, u32::from(h.priority));
    put_u32(buf, u32::try_from(h.properties.len()).unwrap_or(0));
    for (k, v) in &h.properties {
        put_str(buf, k);
        put_str(buf, v);
    }
    put_str_vec(buf, &h.org_tags);
    put_opt_str(buf, h.statistics.as_deref());
    put_str_vec(buf, &h.property_order);
    put_str_vec(buf, &h.extra_drawers);
    put_str(buf, &h.body);
    put_u32(buf, u32::try_from(h.logbook.len()).unwrap_or(0));
    for entry in &h.logbook {
        put_str(buf, &entry.timestamp);
        put_opt_str(buf, entry.from_state.as_deref());
        put_opt_str(buf, entry.to_state.as_deref());
        put_opt_str(buf, entry.note.as_deref());
        put_opt_str(buf, entry.raw.as_deref());
    }
    put_u64(buf, h.line_start as u64);
    put_u64(buf, h.line_end as u64);
}

fn decode_heading(r: &mut Reader<'_>) -> Option<IssueHeading> {
    let id = r.get_str()?;
    let title = r.get_str()?;
    let state = r.get_str()?;
    let priority = char::from_u32(r.get_u32()?)?;
    let prop_count = usize::try_from(r.get_u32()?).ok()?;
    let mut properties = std::collections::BTreeMap::new();
    for _ in 0..prop_count {
        let k = r.get_str()?;
        let v = r.get_str()?;
        properties.insert(k, v);
    }
    let org_tags = r.get_str_vec()?;
    let statistics = r.get_opt_str()?;
    let property_order = r.get_str_vec()?;
    let extra_drawers = r.get_str_vec()?;
    let body = r.get_str()?;
    let log_count = usize::try_from(r.get_u32()?).ok()?;
    let mut logbook = Vec::with_capacity(log_count.min(4096));
    for _ in 0..log_count {
        logbook.push(LogEntry {
            timestamp: r.get_str()?,
            from_state: r.get_opt_str()?,
            to_state: r.get_opt_str()?,
            note: r.get_opt_str()?,
            raw: r.get_opt_str()?,
        });
    }
    let line_start = usize::try_from(r.get_u64()?).ok()?;
    let line_end = usize::try_from(r.get_u64()?).ok()?;
    Some(IssueHeading {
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
        line_start,
        line_end,
    })
}

fn put_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn put_u64(buf: &mut Vec<u8>, v: u64) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn put_i64(buf: &mut Vec<u8>, v: i64) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn put_str(buf: &mut Vec<u8>, s: &str) {
    put_u32(buf, u32::try_from(s.len()).unwrap_or(0));
    buf.extend_from_slice(s.as_bytes());
}

fn put_opt_str(buf: &mut Vec<u8>, s: Option<&str>) {
    match s {
        Some(text) => {
            buf.push(1);
            put_str(buf, text);
        }
        None => buf.push(0),
    }
}

fn put_str_vec(buf: &mut Vec<u8>, items: &[String]) {
    put_u32(buf, u32::try_from(items.len()).unwrap_or(0));
    for item in items {
        put_str(buf, item);
    }
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        let slice = self.buf.get(self.pos..end)?;
        self.pos = end;
        Some(slice)
    }

    fn get_u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }

    fn get_u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    fn get_u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }

    fn get_i64(&mut self) -> Option<i64> {
        Some(i64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }

    fn get_str(&mut self) -> Option<String> {
        let len = usize::try_from(self.get_u32()?).ok()?;
        let slice = self.take(len)?;
        std::str::from_utf8(slice).ok().map(str::to_string)
    }

    fn get_opt_str(&mut self) -> Option<Option<String>> {
        match self.get_u8()? {
            0 => Some(None),
            1 => Some(Some(self.get_str()?)),
            _ => None,
        }
    }

    fn get_str_vec(&mut self) -> Option<Vec<String>> {
        let count = usize::try_from(self.get_u32()?).ok()?;
        let mut out = Vec::with_capacity(count.min(1024));
        for _ in 0..count {
            out.push(self.get_str()?);
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// The first write in this format takes away what the former one kept for
    /// the same project, unless an older vissue wrote it within a day.
    #[test]
    fn a_write_drops_an_idle_file_of_the_former_format() {
        let dir = tempfile::tempdir().unwrap();
        let former = |name: &str, age: Duration| {
            let path = dir.path().join(FORMER_DIR).join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let file = fs::File::create(&path).unwrap();
            file.set_modified(SystemTime::now() - age).unwrap();
            path
        };
        let idle = former("idle.bin", FORMER_KEPT * 2);
        let used = former("used.bin", Duration::from_secs(60));
        for name in ["idle.bin", "used.bin"] {
            let path = dir.path().join(FORMAT_DIR).join(name);
            write_cache_file(&path, &[], &[]);
            assert!(path.exists(), "{name} was not written");
        }
        assert!(!idle.exists(), "an idle file of the former format stayed");
        assert!(used.exists(), "a file in use was removed");
    }

    #[test]
    fn binary_codec_round_trips_every_field_and_rejects_corruption() {
        let mut properties = BTreeMap::new();
        properties.insert("ID".into(), "sample-1234".into());
        properties.insert("BLOCKED_BY".into(), "sample-0001".into());
        let heading = IssueHeading {
            id: "sample-1234".into(),
            title: "Round trip test".into(),
            state: "STARTED".into(),
            priority: 'A',
            properties,
            org_tags: vec!["perf".into(), "cache".into()],
            statistics: Some("[1/2]".into()),
            property_order: vec!["ID".into(), "BLOCKED_BY".into()],
            extra_drawers: vec![":NOTES:\nhello\n:END:".into()],
            body: "Body line 1\nBody line 2\n".into(),
            logbook: vec![LogEntry {
                timestamp: "[2026-12-16 Wed 10:00]".into(),
                from_state: Some("TODO".into()),
                to_state: Some("STARTED".into()),
                note: None,
                raw: Some("- State \"STARTED\" from \"TODO\" [2026-12-16 Wed 10:00]".into()),
            }],
            line_start: 17,
            line_end: 31,
        };
        let loaded = vec![CachedLoaded {
            file: PathBuf::from("/tmp/sample-1234.org"),
            preamble: Some("#+TITLE: sample issues".into()),
            heading: heading.clone(),
            tombstoned: false,
        }];
        let stamp = FileStamp {
            len: 512,
            mtime_sec: 1_700_000_000,
            mtime_nsec: 123_456_789,
            ino: 42,
        };
        let mut bytes = encode_cache(
            1_700_000_100,
            &loaded,
            &[("sample-1234.org".into(), stamp, 0)],
        );
        let decoded = decode_cache(&bytes).expect("valid cache decodes");
        assert_eq!(decoded.built_sec, 1_700_000_100);
        assert_eq!(decoded.preambles, vec!["#+TITLE: sample issues"]);
        let entry = decoded
            .entries
            .get("sample-1234.org")
            .expect("entry present");
        assert_eq!(entry.stamp, stamp);
        assert_eq!(entry.heading, heading);
        assert!(!entry.tombstoned);

        // Flipping any payload byte fails the checksum.
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        assert!(decode_cache(&bytes).is_none());
    }

    #[test]
    fn cache_reuses_older_entries_and_invalidates_on_edit() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let tmp = tempfile::tempdir().unwrap();
        let issues_dir = tmp.path().join("issues");
        fs::create_dir_all(&issues_dir).unwrap();
        let file = issues_dir.join("sample-aaaa.org");
        fs::write(&file, "v1").unwrap();
        let stamp = file_stamp(&fs::metadata(&file).unwrap());
        let cache_file = tmp.path().join("cache.bin");

        let make_heading = |title: &str| IssueHeading {
            id: "sample-aaaa".into(),
            title: title.into(),
            state: "TODO".into(),
            priority: 'B',
            properties: BTreeMap::new(),
            org_tags: Vec::new(),
            statistics: None,
            property_order: Vec::new(),
            extra_drawers: Vec::new(),
            body: String::new(),
            logbook: Vec::new(),
            line_start: 1,
            line_end: 5,
        };

        // Pre-seed cache with built_sec strictly newer than the file's mtime.
        let seeded = vec![CachedLoaded {
            file: file.clone(),
            preamble: Some("#+TITLE: sample".into()),
            heading: make_heading("Cached"),
            tombstoned: false,
        }];
        let bytes = encode_cache(
            stamp.mtime_sec + 10,
            &seeded,
            &[("sample-aaaa.org".into(), stamp, 0)],
        );
        fs::write(&cache_file, bytes).unwrap();

        let parses = AtomicUsize::new(0);
        let first = read_dir_cached_at(&issues_dir, Some(&cache_file), |p| {
            parses.fetch_add(1, Ordering::Relaxed);
            Ok(ParsedForCache {
                entry: CachedLoaded {
                    file: p.to_path_buf(),
                    preamble: None,
                    heading: make_heading("Fresh"),
                    tombstoned: false,
                },
                cacheable: true,
            })
        })
        .unwrap();
        assert_eq!(parses.load(Ordering::Relaxed), 0, "expected cache hit");
        assert_eq!(first[0].heading.title, "Cached");

        // Changing file length invalidates the cache entry immediately.
        fs::write(&file, "v2-longer").unwrap();
        let second = read_dir_cached_at(&issues_dir, Some(&cache_file), |p| {
            parses.fetch_add(1, Ordering::Relaxed);
            Ok(ParsedForCache {
                entry: CachedLoaded {
                    file: p.to_path_buf(),
                    preamble: None,
                    heading: make_heading("Fresh"),
                    tombstoned: false,
                },
                cacheable: true,
            })
        })
        .unwrap();
        assert_eq!(
            parses.load(Ordering::Relaxed),
            1,
            "expected cache miss after edit"
        );
        assert_eq!(second[0].heading.title, "Fresh");
    }
}
