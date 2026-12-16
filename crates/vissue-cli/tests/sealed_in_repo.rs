//! End-to-end integration tests for in-repo trackers, selective per-ticket
//! encryption, appendable immutable `.srec` secrets, linear git object growth,
//! conflict-free multi-branch merges, public-key-only append, key-absent
//! degradation, rekey, compaction, and tamper detection.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn vissue_bin() -> &'static str {
    env!("CARGO_BIN_EXE_vissue")
}

struct TestEnv {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    repo: PathBuf,
    key_path: PathBuf,
}

impl TestEnv {
    fn new() -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&repo).unwrap();
        let key_path = home.join(".config").join("vissue").join("age.key");
        let env = Self {
            _tmp: tmp,
            home,
            repo,
            key_path,
        };
        env.git(&["init", "-b", "main"]);
        env.git(&["config", "user.name", "Test User"]);
        env.git(&["config", "user.email", "test@example.invalid"]);
        env
    }

    fn git(&self, args: &[&str]) -> Output {
        let out = Command::new("git")
            .current_dir(&self.repo)
            .args(args)
            .env("HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed:\nstdout: {}\nstderr: {}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    fn git_raw(&self, args: &[&str]) -> Output {
        Command::new("git")
            .current_dir(&self.repo)
            .args(args)
            .env("HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("spawn git")
    }

    fn vissue_in(&self, cwd: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new(vissue_bin());
        cmd.current_dir(cwd)
            .args(args)
            .env_remove("ISSUE_ROOT")
            .env_remove("VISSUE_ROOT")
            .env_remove("VISSUE_PREFIX")
            .env_remove("VISSUE_CONFIG")
            .env_remove("VISSUE_IN_REPO")
            .env_remove("LJOS_IN_REPO")
            .env_remove("VISSUE_AGE_IDENTITY")
            .env_remove("LJOS_AGE_IDENTITY")
            .env_remove("VISSUE_AGE_IDENTITIES")
            .env_remove("VISSUE_NO_DEFAULT_KEYS")
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("VISSUE_AGENT", "test-seat");
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().expect("spawn vissue")
    }

    fn vissue(&self, args: &[&str]) -> Output {
        self.vissue_in(&self.repo, args, &[])
    }

    fn vissue_ok(&self, args: &[&str]) -> String {
        let out = self.vissue(args);
        assert!(
            out.status.success(),
            "vissue {:?} failed:\nstdout: {}\nstderr: {}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn init_in_repo(&self, project: &str) -> serde_json::Value {
        let out = self.vissue_ok(&["init", "--in-repo", "-p", project, "--json"]);
        serde_json::from_str(&out).expect("init json")
    }

    fn sealed_dir(&self, project: &str, id: &str) -> PathBuf {
        self.repo
            .join(".ljos")
            .join("tickets")
            .join("projects")
            .join(project)
            .join("issues")
            .join(format!("{id}.sealed"))
    }
}

fn collect_org_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(rd) = fs::read_dir(&cur) else {
            continue;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().and_then(|s| s.to_str()) == Some("org") {
                out.push(path);
            }
        }
    }
    out
}

fn collect_srec_snapshots(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut map = BTreeMap::new();
    if !dir.is_dir() {
        return map;
    }
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|s| s.to_str()) == Some("srec") {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            map.insert(name, fs::read(&path).unwrap());
        }
    }
    map
}

/// Sum exact uncompressed byte sizes of all git blob objects whose path ends
/// with `.srec` across the entire commit graph, plus their count.
fn git_srec_blob_stats(env: &TestEnv) -> (usize, u64) {
    let objs = env.git(&["rev-list", "--objects", "--all"]);
    let mut srec_hashes: BTreeSet<String> = BTreeSet::new();
    for line in String::from_utf8_lossy(&objs.stdout).lines() {
        if let Some((sha, path)) = line.split_once(' ')
            && path.ends_with(".srec")
        {
            srec_hashes.insert(sha.to_string());
        }
    }
    let mut total_bytes = 0u64;
    for sha in &srec_hashes {
        let sz = env.git(&["cat-file", "-s", sha]);
        let n: u64 = String::from_utf8_lossy(&sz.stdout)
            .trim()
            .parse()
            .unwrap_or(0);
        total_bytes += n;
    }
    (srec_hashes.len(), total_bytes)
}

fn git_packed_kib(env: &TestEnv) -> u64 {
    env.git(&["gc", "--quiet"]);
    let out = env.git(&["count-objects", "-v"]);
    let text = String::from_utf8_lossy(&out.stdout);
    let mut size_kib = 0u64;
    let mut size_pack_kib = 0u64;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("size: ") {
            size_kib = rest.trim().parse().unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("size-pack: ") {
            size_pack_kib = rest.trim().parse().unwrap_or(0);
        }
    }
    size_kib + size_pack_kib
}

#[test]
fn in_repo_init_discovery_and_override() {
    let env = TestEnv::new();
    let init = env.init_in_repo("alpha");
    assert_eq!(init["project"], "alpha");
    assert_eq!(init["generated_key"], true);
    assert!(env.key_path.is_file());
    assert!(env.repo.join(".ljos/tickets/vissue.toml").is_file());
    assert!(
        env.repo
            .join(".ljos/tickets/projects/alpha/issues/.ledger")
            .is_file()
    );

    // Create a ticket from a deeply nested subdirectory with no flags or env vars.
    let nested = env.repo.join("crates").join("sub").join("src");
    fs::create_dir_all(&nested).unwrap();
    let out = env.vissue_in(
        &nested,
        &["create", "--quiet", "In-repo discovery check"],
        &[],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert!(id.starts_with("alpha-"), "unexpected id: {id}");

    // `list` from nested dir finds it automatically.
    let list = env.vissue_in(&nested, &["list"], &[]);
    assert!(list.status.success());
    assert!(String::from_utf8_lossy(&list.stdout).contains(&id));

    // Set up an external tracker and verify VISSUE_ROOT takes precedence unless --in-repo is given.
    let external = env._tmp.path().join("external");
    fs::create_dir_all(external.join("Software").join("ext")).unwrap();
    fs::write(
        external.join("Software/ext/issues.org"),
        "#+TITLE: ext issues\n#+VISSUE: 1\n#+CATEGORY: ext\n#+FILETAGS: :issues:ext:noexport:\n#+TAGS: { feature(f) bug(b) task(t) }\n#+PRIORITIES: A C B\n#+TODO: TODO STARTED BLOCKED | DONE CANCELLED\n",
    )
    .unwrap();
    let ext_str = external.to_str().unwrap();

    let ext_list = env.vissue_in(&nested, &["list"], &[("VISSUE_ROOT", ext_str)]);
    assert!(ext_list.status.success());
    assert!(!String::from_utf8_lossy(&ext_list.stdout).contains(&id));

    let forced_flag = env.vissue_in(&nested, &["--in-repo", "list"], &[("VISSUE_ROOT", ext_str)]);
    assert!(forced_flag.status.success());
    assert!(String::from_utf8_lossy(&forced_flag.stdout).contains(&id));

    let forced_env = env.vissue_in(
        &nested,
        &["list"],
        &[("VISSUE_ROOT", ext_str), ("VISSUE_IN_REPO", "1")],
    );
    assert!(forced_env.status.success());
    assert!(String::from_utf8_lossy(&forced_env.stdout).contains(&id));
}

#[test]
#[allow(clippy::cognitive_complexity)]
fn selective_encryption_appendable_secrets_and_linear_git_growth() {
    let env = TestEnv::new();
    env.init_in_repo("vault");

    let plain_id = env
        .vissue_ok(&[
            "create",
            "--quiet",
            "Public task",
            "--body",
            "Visible prose",
        ])
        .trim()
        .to_string();
    let enc_id = env
        .vissue_ok(&[
            "create",
            "--quiet",
            "--encrypt",
            "Classified incident response",
            "--body",
            "TOP-SECRET-MARKER-991",
        ])
        .trim()
        .to_string();

    // Plaintext ticket is in `.org`; encrypted ticket MUST NOT appear in any `.org` file.
    let project_dir = env.repo.join(".ljos/tickets/projects/vault");
    assert!(
        project_dir
            .join("issues")
            .join(format!("{plain_id}.org"))
            .is_file()
    );
    assert!(
        !project_dir
            .join("issues")
            .join(format!("{enc_id}.org"))
            .exists()
    );
    for org_path in collect_org_files(&project_dir) {
        let text = fs::read_to_string(&org_path).unwrap();
        assert!(
            !text.contains("Classified incident response")
                && !text.contains("TOP-SECRET-MARKER-991"),
            "encrypted ticket leaked into {}",
            org_path.display()
        );
    }

    env.git(&["add", "-A"]);
    env.git(&["commit", "-m", "initial tickets"]);
    let (base_blobs, base_srec_bytes) = git_srec_blob_stats(&env);
    assert_eq!(
        base_blobs, 1,
        "expected 1 initial TicketSnapshot .srec blob"
    );
    let base_pack_kib = git_packed_kib(&env);

    // Append 20 secrets (~2 KiB each), committing after every append, verifying
    // immutability of prior `.srec` files and single-file diff per commit.
    let sdir = env.sealed_dir("vault", &enc_id);
    let mut prev_snapshots = collect_srec_snapshots(&sdir);
    assert_eq!(prev_snapshots.len(), 1);

    for i in 0..20usize {
        let label = format!("tok-{i:02}");
        // Incompressible-ish deterministic payload so git zlib doesn't hide quadratic bloat.
        let mut payload = String::with_capacity(2048);
        for j in 0..64 {
            payload.push_str(&format!("{:08x}{:08x}", i * 97 + j * 31, (i ^ j) * 0x9e37));
        }
        env.vissue_ok(&["secret", "add", &enc_id, &label, "--value", &payload]);

        let now_snapshots = collect_srec_snapshots(&sdir);
        assert_eq!(now_snapshots.len(), prev_snapshots.len() + 1);
        for (fname, old_bytes) in &prev_snapshots {
            assert_eq!(
                now_snapshots.get(fname),
                Some(old_bytes),
                "prior chunk {fname} was mutated on append #{i}"
            );
        }
        for (fname, bytes) in &now_snapshots {
            assert!(
                bytes.len() <= 512 * 1024,
                "chunk {fname} exceeded 512 KiB ({} bytes)",
                bytes.len()
            );
        }
        prev_snapshots = now_snapshots;

        env.git(&["add", "-A"]);
        env.git(&["commit", "-m", &format!("append secret {i}")]);

        // Each commit must add exactly ONE new `.srec` file and modify zero existing ones.
        let diff = env.git(&["diff-tree", "--no-commit-id", "--name-status", "-r", "HEAD"]);
        let diff_lines: Vec<String> = String::from_utf8_lossy(&diff.stdout)
            .lines()
            .filter(|l| l.ends_with(".srec"))
            .map(str::to_string)
            .collect();
        assert_eq!(
            diff_lines.len(),
            1,
            "expected exactly 1 new .srec file in commit #{i}, got: {diff_lines:?}"
        );
        assert!(
            diff_lines[0].starts_with("A\t"),
            "expected added (A) file, got: {}",
            diff_lines[0]
        );
    }

    // Verify strictly linear O(N) git blob storage across all 20 commits:
    // exactly 1 new `.srec` blob per append (21 total including the initial ticket),
    // never rewriting previous chunks, and tiny linear packed `.git/objects` growth.
    let (after_blobs, after_srec_bytes) = git_srec_blob_stats(&env);
    assert_eq!(
        after_blobs, 21,
        "expected exactly 1+20 immutable .srec blobs in git history, got {after_blobs}"
    );
    let delta_srec_bytes = after_srec_bytes.saturating_sub(base_srec_bytes);
    // 20 appends of 1 KiB payload + base64/age envelope (~2 KiB each = ~40-60 KiB total).
    // A naive rewrite-all-secrets blob would store ~1+2+...+20 = 210x (~350-500+ KiB).
    assert!(
        delta_srec_bytes < 90 * 1024,
        "srec git blob growth was non-linear: base={base_srec_bytes}B, after={after_srec_bytes}B, delta={delta_srec_bytes}B"
    );
    let after_pack_kib = git_packed_kib(&env);
    let delta_pack_kib = after_pack_kib.saturating_sub(base_pack_kib);
    assert!(
        delta_pack_kib < 128,
        "packed git repo growth was non-linear: base={base_pack_kib} KiB, after={after_pack_kib} KiB, delta={delta_pack_kib} KiB"
    );

    // Normal `show` hides secret values; `show --secrets` decrypts them.
    let shown = env.vissue_ok(&["show", &enc_id]);
    assert!(shown.contains("Classified incident response"));
    assert!(shown.contains("20 active"));
    assert!(!shown.contains("tok-19") || !shown.contains("00000000"));
    assert!(!shown.contains("Secrets (decrypted):"));

    let shown_sec = env.vissue_ok(&["show", &enc_id, "--secrets"]);
    assert!(shown_sec.contains("Secrets (decrypted):"));
    assert!(shown_sec.contains("[tok-19]"));

    let list_json: serde_json::Value =
        serde_json::from_str(&env.vissue_ok(&["secret", "list", &enc_id, "--json"])).unwrap();
    assert_eq!(list_json["secrets"].as_array().unwrap().len(), 20);

    let got = env.vissue_ok(&["secret", "get", &enc_id, "tok-00", "--raw"]);
    assert!(got.starts_with("0000000000000000"));

    // Verify full integrity passes.
    env.vissue_ok(&["secret", "verify", "--all"]);
    env.vissue_ok(&["check"]);
}

#[test]
fn concurrent_git_branches_merge_with_zero_conflicts() {
    let env = TestEnv::new();
    env.init_in_repo("mergeproj");

    let enc_id = env
        .vissue_ok(&[
            "create",
            "--quiet",
            "--encrypt",
            "Shared encrypted deployment ticket",
            "--body",
            "Base deployment plan",
        ])
        .trim()
        .to_string();

    env.git(&["add", "-A"]);
    env.git(&["commit", "-m", "base encrypted ticket"]);

    // Branch A: append secret `alpha` + add a note.
    env.git(&["checkout", "-b", "branch-a"]);
    env.vissue_ok(&[
        "secret",
        "add",
        &enc_id,
        "alpha",
        "--value",
        "secret-from-a",
    ]);
    env.vissue_ok(&["note", &enc_id, "verified staging firewall on branch A"]);
    env.git(&["add", "-A"]);
    env.git(&["commit", "-m", "branch A secret and note"]);

    // Branch B (divergent from main): append secret `beta` + raise priority to A.
    env.git(&["checkout", "main"]);
    env.git(&["checkout", "-b", "branch-b"]);
    env.vissue_ok(&["secret", "add", &enc_id, "beta", "--value", "secret-from-b"]);
    env.vissue_ok(&["update", &enc_id, "--priority", "A"]);
    env.git(&["add", "-A"]);
    env.git(&["commit", "-m", "branch B secret and priority"]);

    // Merge branch-a into branch-b: MUST succeed cleanly with zero conflicts!
    let merge = env.git_raw(&["merge", "--no-edit", "branch-a"]);
    assert!(
        merge.status.success(),
        "git merge had conflicts:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&merge.stdout),
        String::from_utf8_lossy(&merge.stderr)
    );

    // Both branches' secrets and ticket mutations fold cleanly together.
    let alpha = env.vissue_ok(&["secret", "get", &enc_id, "alpha", "--raw"]);
    let beta = env.vissue_ok(&["secret", "get", &enc_id, "beta", "--raw"]);
    assert_eq!(alpha, "secret-from-a");
    assert_eq!(beta, "secret-from-b");

    let shown = env.vissue_ok(&["show", &enc_id]);
    assert!(shown.contains("Priority: [#A]"), "{shown}");
    assert!(
        shown.contains("verified staging firewall on branch A"),
        "{shown}"
    );

    env.vissue_ok(&["secret", "verify", "--all"]);
    env.vissue_ok(&["check"]);
}

#[test]
fn multipart_chunking_large_binary_secret_roundtrip() {
    let env = TestEnv::new();
    env.init_in_repo("blobs");

    // Set max_chunk_bytes = 65536 in vissue.toml to test multi-part chunking.
    let cfg_path = env.repo.join(".ljos/tickets/vissue.toml");
    let cfg = fs::read_to_string(&cfg_path).unwrap();
    let cfg = cfg.replace("max_chunk_bytes = 131072", "max_chunk_bytes = 65536");
    fs::write(&cfg_path, cfg).unwrap();

    let id = env
        .vissue_ok(&["create", "--quiet", "Binary artifact host"])
        .trim()
        .to_string();

    // 260 KiB of arbitrary non-UTF-8 binary bytes.
    let blob: Vec<u8> = (0..(260 * 1024))
        .map(|i| ((i * 73 + (i >> 8) * 19 + 0xA5) & 0xff) as u8)
        .collect();
    let src_file = env._tmp.path().join("input.bin");
    fs::write(&src_file, &blob).unwrap();

    let add_json: serde_json::Value = serde_json::from_str(&env.vissue_ok(&[
        "secret",
        "add",
        &id,
        "tls-bundle",
        "--file",
        src_file.to_str().unwrap(),
        "--content-type",
        "application/octet-stream",
        "--json",
    ]))
    .unwrap();
    let chunks = add_json["chunks"].as_array().unwrap();
    assert!(
        chunks.len() >= 4,
        "expected >= 4 parts for 260 KiB payload at 64 KiB chunks, got {}",
        chunks.len()
    );
    for chunk in chunks {
        let p = PathBuf::from(chunk.as_str().unwrap());
        let len = fs::metadata(&p).unwrap().len() as usize;
        assert!(
            len <= 512 * 1024,
            "chunk {} exceeded 512 KiB ({len} bytes)",
            p.display()
        );
    }

    // Round-trip via `--out` and check exact bytes + 0600 permissions on Unix.
    let dst_file = env._tmp.path().join("output.bin");
    env.vissue_ok(&[
        "secret",
        "get",
        &id,
        "tls-bundle",
        "--out",
        dst_file.to_str().unwrap(),
    ]);
    let roundtrip = fs::read(&dst_file).unwrap();
    assert_eq!(roundtrip, blob);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&dst_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "secret output file must be mode 0600");
    }

    env.vissue_ok(&["secret", "verify", "--all"]);
}

#[test]
fn public_key_only_append_and_key_absent_degradation() {
    let env = TestEnv::new();
    env.init_in_repo("ci");

    let enc_id = env
        .vissue_ok(&[
            "create",
            "--quiet",
            "--encrypt",
            "Production key rotation",
            "--body",
            "Rotate prod creds",
        ])
        .trim()
        .to_string();

    // Run without any decryption key (`VISSUE_AGE_IDENTITY=none`).
    let no_key = &[("VISSUE_AGE_IDENTITY", "none")];

    let list = env.vissue_in(&env.repo, &["list"], no_key);
    assert!(list.status.success());
    let list_txt = String::from_utf8_lossy(&list.stdout);
    assert!(list_txt.contains(&enc_id), "{list_txt}");
    assert!(list_txt.contains("SEALED"), "{list_txt}");
    assert!(!list_txt.contains("Production key rotation"), "{list_txt}");

    let shown = env.vissue_in(&env.repo, &["show", &enc_id], no_key);
    assert!(shown.status.success());
    let shown_txt = String::from_utf8_lossy(&shown.stdout);
    assert!(shown_txt.contains("[LOCKED]"), "{shown_txt}");

    // `check` succeeds even without decryption key (reports warnings, 0 errors).
    let check = env.vissue_in(&env.repo, &["check"], no_key);
    assert!(
        check.status.success(),
        "check failed without key:\n{}\n{}",
        String::from_utf8_lossy(&check.stdout),
        String::from_utf8_lossy(&check.stderr)
    );

    // Mutating a locked ticket refuses cleanly.
    let bad_upd = env.vissue_in(
        &env.repo,
        &["update", &enc_id, "--state", "STARTED"],
        no_key,
    );
    assert!(!bad_upd.status.success());
    let bad_err = String::from_utf8_lossy(&bad_upd.stderr);
    assert!(bad_err.contains("VISSUE_AGE_IDENTITY"), "{bad_err}");

    let bad_note = env.vissue_in(&env.repo, &["note", &enc_id, "cannot write"], no_key);
    assert!(!bad_note.status.success());

    // Public-key-only secret append SUCCEEDS without any decryption key!
    let pub_add = env.vissue_in(
        &env.repo,
        &[
            "secret",
            "add",
            &enc_id,
            "ci-token",
            "--value",
            "ci-secret-42",
        ],
        no_key,
    );
    assert!(
        pub_add.status.success(),
        "public-key-only secret add failed:\n{}",
        String::from_utf8_lossy(&pub_add.stderr)
    );

    // With the decryption key restored, the CI-appended secret decrypts cleanly.
    let got = env.vissue_ok(&["secret", "get", &enc_id, "ci-token", "--raw"]);
    assert_eq!(got, "ci-secret-42");
}

/// A plaintext ticket with an attached secret shows its own file, and the
/// Sealed line names attached secrets there, not an encrypted ticket. Once
/// sealed it is one; once unsealed its secrets are attached again.
#[test]
fn show_names_attached_secrets_across_a_seal_and_an_unseal() {
    let env = TestEnv::new();
    env.init_in_repo("secops");
    let id = env
        .vissue_ok(&["create", "--quiet", "Database migration"])
        .trim()
        .to_string();
    env.vissue_ok(&["secret", "add", &id, "db-pass", "--value", "v1-pass"]);
    let attached = "Sealed:   attached secrets [unlocked]";
    let shown = env.vissue_ok(&["show", &id]);
    assert!(shown.contains(attached), "{shown}");
    env.vissue_ok(&["seal", &id]);
    let shown = env.vissue_ok(&["show", &id]);
    assert!(
        shown.contains("Sealed:   encrypted ticket [unlocked]"),
        "{shown}"
    );
    env.vissue_ok(&["unseal", &id]);
    let shown = env.vissue_ok(&["show", &id]);
    assert!(shown.contains(attached), "{shown}");
}

#[test]
fn seal_unseal_revoke_rekey_compact_and_tamper_detection() {
    let env = TestEnv::new();
    env.init_in_repo("secops");

    // 1. Plaintext ticket + attached secret -> seal -> unseal (preserving secrets) -> re-seal.
    let id = env
        .vissue_ok(&[
            "create",
            "--quiet",
            "Database migration",
            "--body",
            "Run schema v4",
        ])
        .trim()
        .to_string();
    let other_id = env
        .vissue_ok(&["create", "--quiet", "--encrypt", "Second sealed ticket"])
        .trim()
        .to_string();

    env.vissue_ok(&["secret", "add", &id, "db-pass", "--value", "v1-pass"]);
    env.vissue_ok(&["seal", &id]);
    assert!(
        !env.repo
            .join(format!(".ljos/tickets/projects/secops/issues/{id}.org"))
            .exists()
    );
    assert_eq!(
        env.vissue_ok(&["secret", "get", &id, "db-pass", "--raw"]),
        "v1-pass"
    );

    // Unseal keeps attached secrets by default.
    env.vissue_ok(&["unseal", &id]);
    assert!(
        env.repo
            .join(format!(".ljos/tickets/projects/secops/issues/{id}.org"))
            .is_file()
    );
    assert_eq!(
        env.vissue_ok(&["secret", "get", &id, "db-pass", "--raw"]),
        "v1-pass"
    );

    // Re-seal for revoke/rekey/compact/tamper tests.
    env.vissue_ok(&["seal", &id]);

    // 2. Revoke + re-add same label.
    env.vissue_ok(&[
        "secret",
        "revoke",
        &id,
        "db-pass",
        "--reason",
        "rotated after incident",
    ]);
    let after_revoke = env.vissue(&["secret", "get", &id, "db-pass"]);
    assert!(!after_revoke.status.success());

    let list_all: serde_json::Value =
        serde_json::from_str(&env.vissue_ok(&["secret", "list", &id, "--all", "--json"])).unwrap();
    assert_eq!(list_all["secrets"][0]["revoked"], true);

    env.vissue_ok(&["secret", "add", &id, "db-pass", "--value", "v2-pass"]);
    assert_eq!(
        env.vissue_ok(&["secret", "get", &id, "db-pass", "--raw"]),
        "v2-pass"
    );

    // 3. Rekey from key1 -> key2.
    let key2_path = env._tmp.path().join("key2.age");
    let kg: serde_json::Value = serde_json::from_str(&env.vissue_ok(&[
        "secret",
        "keygen",
        "--out",
        key2_path.to_str().unwrap(),
        "--json",
    ]))
    .unwrap();
    let key2_pub = kg["public_key"].as_str().unwrap();

    let cfg_path = env.repo.join(".ljos/tickets/vissue.toml");
    let cfg = fs::read_to_string(&cfg_path).unwrap();
    let updated_cfg = cfg
        .lines()
        .map(|l| {
            if l.trim_start().starts_with("recipients = ") {
                format!("recipients = [\"{key2_pub}\"]")
            } else {
                l.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    fs::write(&cfg_path, updated_cfg).unwrap();

    // Verify flags stale recipient fingerprints before rekey.
    let stale_verify: serde_json::Value =
        serde_json::from_str(&env.vissue_ok(&["secret", "verify", "--all", "--json"])).unwrap();
    assert!(
        stale_verify["stale_rekey_records"].as_u64().unwrap() > 0,
        "{stale_verify}"
    );

    // Rekey all issues (decrypts using key1, re-encrypts to key2).
    let rekey: serde_json::Value =
        serde_json::from_str(&env.vissue_ok(&["secret", "rekey", "--all", "--json"])).unwrap();
    assert!(rekey["records_rekeyed"].as_u64().unwrap() > 0, "{rekey}");

    // Now key1 alone CANNOT decrypt, while key2 CAN!
    let key1_only = env.vissue_in(
        &env.repo,
        &["secret", "get", &id, "db-pass"],
        &[
            ("VISSUE_AGE_IDENTITY", env.key_path.to_str().unwrap()),
            ("VISSUE_NO_DEFAULT_KEYS", "1"),
        ],
    );
    assert!(!key1_only.status.success());

    let key2_env = &[
        ("VISSUE_AGE_IDENTITY", key2_path.to_str().unwrap()),
        ("VISSUE_NO_DEFAULT_KEYS", "1"),
    ];
    let key2_get = env.vissue_in(
        &env.repo,
        &["secret", "get", &id, "db-pass", "--raw"],
        key2_env,
    );
    assert!(
        key2_get.status.success(),
        "{}",
        String::from_utf8_lossy(&key2_get.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&key2_get.stdout), "v2-pass");

    // 4. Compact with --drop-revoked shrinks chunk count while preserving active state.
    let compact_out = env.vissue_in(
        &env.repo,
        &["secret", "compact", &id, "--drop-revoked", "--json"],
        key2_env,
    );
    assert!(
        compact_out.status.success(),
        "{}",
        String::from_utf8_lossy(&compact_out.stderr)
    );
    let compact: serde_json::Value = serde_json::from_slice(&compact_out.stdout).unwrap();
    assert!(
        compact["records_after"].as_u64().unwrap() < compact["records_before"].as_u64().unwrap(),
        "{compact}"
    );
    assert_eq!(compact["secrets_retained"].as_u64().unwrap(), 1);
    let key2_after_compact = env.vissue_in(
        &env.repo,
        &["secret", "get", &id, "db-pass", "--raw"],
        key2_env,
    );
    assert!(key2_after_compact.status.success());
    assert_eq!(
        String::from_utf8_lossy(&key2_after_compact.stdout),
        "v2-pass"
    );

    // 5. Tamper detection: (a) ciphertext corruption, (b) cross-ticket .srec move.
    let sdir = env.sealed_dir("secops", &id);
    let first_srec = fs::read_dir(&sdir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().and_then(|s| s.to_str()) == Some("srec"))
        .unwrap();
    let orig_bytes = fs::read(&first_srec).unwrap();

    // (a) Flip ciphertext byte inside JSON envelope.
    let mut env_json: serde_json::Value = serde_json::from_slice(&orig_bytes).unwrap();
    let mut ct_chars: Vec<char> = env_json["ct"].as_str().unwrap().chars().collect();
    let mid = ct_chars.len() / 2;
    ct_chars[mid] = if ct_chars[mid] == 'A' { 'B' } else { 'A' };
    env_json["ct"] = serde_json::Value::String(ct_chars.into_iter().collect());
    fs::write(&first_srec, serde_json::to_vec(&env_json).unwrap()).unwrap();

    let bad_verify = env.vissue_in(&env.repo, &["secret", "verify", "--all"], key2_env);
    assert!(
        !bad_verify.status.success(),
        "corrupted ciphertext was not caught by verify"
    );
    let bad_check = env.vissue_in(&env.repo, &["check"], key2_env);
    assert!(
        !bad_check.status.success(),
        "corrupted ciphertext was not caught by check"
    );

    // Restore valid chunk.
    fs::write(&first_srec, &orig_bytes).unwrap();
    assert!(
        env.vissue_in(&env.repo, &["secret", "verify", "--all"], key2_env)
            .status
            .success()
    );

    // (b) Copy a valid chunk from `other_id` into `id`'s sealed dir -> domain binding catches it!
    let other_sdir = env.sealed_dir("secops", &other_id);
    let foreign_srec = fs::read_dir(&other_sdir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().and_then(|s| s.to_str()) == Some("srec"))
        .unwrap();
    let transplanted = sdir.join("9999999999999-transplanted.srec");
    fs::copy(&foreign_srec, &transplanted).unwrap();

    let cross_verify = env.vissue_in(&env.repo, &["secret", "verify", "--all"], key2_env);
    assert!(
        !cross_verify.status.success(),
        "cross-ticket transplanted .srec was not caught by domain binding"
    );
    let cross_txt = String::from_utf8_lossy(&cross_verify.stdout);
    assert!(
        cross_txt.contains("mismatched") || cross_txt.contains("issue_id"),
        "{cross_txt}"
    );
}
