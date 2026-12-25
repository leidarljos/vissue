# Changelog

All notable changes to vissue are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and releases use
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

<!-- towncrier release notes start -->

## [0.29.1](https://github.com/leidarljos/vissue/releases/tag/v0.29.1) - 2026-12-25

Version 0.29.0 was tagged and not published.
This release also brings everything listed under it.

### Fixed

- A quiet `vissue-mcp` gives back what a burst of calls took every time. One large project file could make each of its threads keep up to 64 MiB.
- The notes of a handover read right for a single deed, issue or atom.
  One of them says which command reads the proof of a deed.


## [0.29.0](https://github.com/leidarljos/vissue/releases/tag/v0.29.0) - 2026-12-25

### Added

- The manual links to its public dashboard, usage figures and citations and lets readers display one sentence per line.

### Changed

- The cache of folded per-issue files moved from `ledger-v1` to `ledger-v2` under the cache directory, because a stored fold of a damaged file would have kept its old reading. A file of the old format goes away once nothing has written it for a day.

### Fixed

- A per-issue file that another program started with the heading alone now reads whole: its state, claims, votes and notes were taken for body text. The next write puts the missing lines in, `vissue check` names such a file, and `vissue normalize` repairs a whole project. A file that lost its last line break no longer loses the next record. The reference describes the format.
- A record in a per-issue file whose count is wrong, after an edit by hand for example, no longer hides the records after it. A read takes the text up to the next record and names the line. `vissue check` reports the file, the line and both counts and exits non-zero, and `vissue normalize` writes the right count.
- `vissue create`, `vissue q` and `vissue reject --project` find the ids that are taken by the names of the per-issue files, the sealed directories and the headings of the boards. They read every org file under the tracker before, documents included, and in a tracker with 31,000 of them one create took seconds of processor time. An id chosen with `--id` is still looked for in every org file.
  A write to a split project opens the file of the issue it changes and no other.
- `vissue hygiene` parsed the whole tracker up to five times and now parses it once. `vissue graph` over every project and `vissue check` no longer go through every issue again for each project or each link.
- `vissue migrate-ledger` on a project that is split already copies the issues an older vissue has written to `issues.org` since, and no longer stops at the first issue filed after the split. An issue that changed on both sides is named and left, and the others are still caught up. `--project` limits the run to one project, `--dry-run` says what it would do, and `vissue check` reports issues that stand in `issues.org` alone, which no command finds.
- `vissue-mcp` kept the memory of its largest burst of calls until its client closed: eight reads of a large tracker at once left 760 MiB. Every report now reads one parsed tracker that the calls share, four calls work at a time, and after two minutes without a call the server drops the tracker and returns the free pages. `VISSUE_MCP_IDLE_DROP` sets that time in seconds, and `0` keeps everything.


## [0.28.5](https://github.com/leidarljos/vissue/releases/tag/v0.28.5) - 2026-12-22

### Fixed

- Depend on `wavesched` 0.2 from crates.io instead of a git tag, so the crates can be published again.
- `vissue serve --status` no longer reports a stale socket as live while a starting child process still holds it for a moment.
- `vissue serve --stop` no longer refuses a stale socket that a starting child process still held for a moment.


## [0.28.4](https://github.com/leidarljos/vissue/releases/tag/v0.28.4) - 2026-12-18

### Added

- `body-excerpt` and `recall --excerpts` take `--lines` and `--chars`.
  `VISSUE_EXCERPT_LINES` and `VISSUE_EXCERPT_CHARS` set the defaults.
  A flag wins over its variable. Zero, a negative, or a non-number is
  refused. A line cap above 10000 is refused. A character cap above
  1000000 is refused. `recall` refuses those flags without `--excerpts`.
  `--chars` counts Unicode scalar values.

### Fixed

- Guard inverted or truncated line ranges in `heading_line_bounds`, bound unclosed `:PROPERTIES:`/`:LOGBOOK:` drawers at the next headline, and replace quadratic `ORDERED` sibling checks with single-pass earliest-line tracking.
- Align `search --json`, `agenda --json`, and MCP `search`/`agenda`/`count` routing with text commands across routed project aliases and global `--limit`, and exit cleanly on `BrokenPipe`.
- Tie `vissue-serve` catalog reloads to `OwnerState.publish` revision/generation, filter temp/backup watcher noise with a 1 s coalesce ceiling, and exclude cross-project dependency-cycle issues from runnable wavesched shards.

## [0.28.3](https://github.com/leidarljos/vissue/releases/tag/v0.28.3) - 2026-12-18

### Changed

- `list -p` and `schedule -p` read the named project instead of the whole
  tracker. `schedule -p` and `schedule_layout` still honor a cross-project
  `:ORDERED: t` parent. Project discovery skips `<project>/issues/` shard
  directories. Scheduling uses wavesched 0.1.2.


## [0.28.2](https://github.com/leidarljos/vissue/releases/tag/v0.28.2) - 2026-12-17

### Developer

- The lock file names the 0.28.1 crates, and cargo deny accepts the
  wavesched git source.
  The manual page names 0.28.1.


## [0.28.1](https://github.com/leidarljos/vissue/releases/tag/v0.28.1) - 2026-12-17

### Fixed

- A ledger file named for the id after the last slash, such as
  `issues/ljos-b007.org` for `Software/ljos-b007`, is read when the
  percent-encoded name is absent. The heading id still has to be the
  id that was asked for.

## [0.28.0](https://github.com/leidarljos/vissue/releases/tag/v0.28.0) - 2026-12-17

### Added

- Promote `:FILES:` and `:Effort:` drawer properties to first-class fields on `IssueRow`, `IssueDetail`, `CreateOpts`, `UpdateOpts`, CLI (`vissue create/update --files --effort`), and MCP (`vissue_create`/`vissue_update`).
- Add `vissue_core::schedule` backed by `wavesched`, exposing `vissue schedule` CLI and `vissue_schedule` / `vissue_bottlenecks` MCP tools with live-claim fencing (`waits`), subtree clustering (`--group-subtrees`), `:ORDERED:` edge enforcement, CPM criticality ranking, LPT worker sharding, and explicit unscoped policies (`warn`, `serialize`, `project-lock`).

## [0.27.3](https://github.com/leidarljos/vissue/releases/tag/v0.27.3) - 2026-12-16

### Changed

- Add a persistent, checksum-validated per-project binary cache for folded plaintext ledger `.org` files (racy-clean mtime + `(len, mtime, ino)` validation, atomic writes, sealed tickets always loaded live, `VISSUE_NO_CACHE` / `VISSUE_CACHE_DIR` controls).
- Optimize `store::list_projects` using `DirEntry::file_type()`, unix `(dev, ino)` deduplication without per-file `canonicalize()`, and parallel nested-project discovery.
- Avoid full-vault `list_projects` scans on direct ID lookups in `store::named_issues_path`, `store::find_by_id`, and `Router::hint_project`, and decode sealed directory names before calling `is_dir()` in `sealed::list_sealed_ids`.

## [0.27.2](https://github.com/leidarljos/vissue/releases/tag/v0.27.2) - 2026-12-16

### Fixed

- Preserve `fs::read_dir` directory order in rayon-parallel `ledger::load` so copied-preamble fallback tags match `folded_preamble` and `vissue show`.
- Regenerate `man/vissue.1` to match the released CLI version.

## [0.27.1](https://github.com/leidarljos/vissue/releases/tag/v0.27.1) - 2026-12-16

### Changed

- Eliminate full-vault `collect_org_ids` walks on `create` when no `[[id:...]]` links or parents require them, and parallelize corpus ID scans with a fast `:ID:` byte pre-filter.
- Deduplicate preamble joining, setupfile merging, and `OrgScan` passes in `IssueDoc::parse`, and parallelize per-issue ledger parsing with rayon.
- Isolate corrupt `.srec` chunks during vault loads while keeping `verify_issue` strict.
- Reuse indexed `CatalogService` and dependency graphs across visible projects in CLI `list`/`ready`, add a resident generation-validated catalog cache with `spawn_blocking` in `vissue-mcp`, add incremental event-driven project reloads and client read timeouts in `vissue-serve`, and fsync parent directories on atomic writes.

## [0.27.0](https://github.com/leidarljos/vissue/releases/tag/v0.27.0) - 2026-12-16

### Changed

- Lookups in a per-issue ledger project now stop at the issue's own file. That file answers when it has a live heading for the id. Text `vissue show` then prints from that file when it carries a copied preamble. The lookup reads the projects in turn, as before, when that file is missing, names another id, or ends in a tombstone. Each of these still reads the whole project: `note`, `claim`, `refile`, a close through `vissue update --state DONE`, `vissue show --json` and `vissue show --org`. Show text matches the old output when the issue files carry the same copied preamble, and when the shown file has no copied preamble, since that show still folds. It also matches when the shown file's copied preamble has no `#+FILETAGS` and each issue file has its `#+VISSUE_LEDGER:` line before its first heading, as vissue writes them. The show then takes the copied preamble of the first issue file in directory order that has one. To find it the show reads each file up to its `#+VISSUE_LEDGER:` line or its first heading, whichever comes first, and parses none of them. A file with neither is read to its end. The search passes over a file whose heading sits above its `#+VISSUE_LEDGER:` line. The fold does not pass over that file, but uses it only when no earlier file has a copied preamble. When the search finds nothing, the shown file keeps its own copied preamble. The Tags line takes the shown file's own `#+FILETAGS` when its copied preamble has that line, even when that preamble differs from the others. A sibling file that does not parse no longer fails a lookup that the issue's own file answers, or a text show of a file that carries a copied preamble. Nor does it fail `vissue secret add`, `secret revoke`, `secret rekey` of one id or `secret compact`, which use the same lookup, when that file has the live heading.

### Fixed

- A release of every claim one holder has, `vissue normalize`,
  `vissue secret rekey` of all ids and `vissue migrate-ledger` now lock
  every project before they read.
  They keep those locks until they finish.
  A `vissue migrate-ledger --dry-run` still reads without a lock.
  A `vissue release --dry-run` now takes every exclusive lock, where it
  took none before.
  A release used to lock the files it rewrote, all at once.
  `vissue normalize` locked one board at a time, even a board it left
  unchanged.
  The other two locked one project board at a time.
  So `vissue show` of a refiled issue did not wait for them, and a write
  to one issue in another project could land in the middle.
- `vissue create` no longer fails when a seal in another project removes an issue file while the create reads the ids in use. The id of that issue stays taken.
- `vissue create` no longer hands out the id of an issue that another process unseals while the create reads the ids in use, and no longer fails when that unseal removes the sealed directory during the read.
- `vissue create` no longer mints the id of a heading refiled to another project. The reused id made `vissue check` report a duplicate, and a lookup returned the new heading instead of the refiled one. A create, an inbox create and a `reject --project` successor now skip every id in the tracker and in its twin trackers, nested projects included.
- `vissue show` waits for a seal or unseal of its issue in another process, so it no longer fails or misses the issue. It also waits when the issue was refiled out of the project its id names. There it also waits for a write to that issue alone, such as a note, claim, update, target edit or refile. A writer waiting for the lock also goes before shows that start after it, so a stream of shows cannot hold it off. Vissue now writes a new issue file or sealed chunk to a temporary file beside it and links it into place, so no reader sees one in part. `vissue merge-driver --install` also untracks the new `issues.org.turn.lock` files and the `targets.org` lock files, as it does the other lock files.


## [0.26.0](https://github.com/leidarljos/vissue/releases/tag/v0.26.0) - 2026-12-08

### Added

- Add Cap'n Proto wire framing (`vissue-control`), flow analytics (`lead-time`, `cycle-time`, `wip`, `cfd`, `throughput`, `staleness`), a structured query DSL, in-repo `.ljos/tickets` discovery (`vissue init --in-repo`), selective per-ticket `age` encryption (`vissue seal`/`unseal`), and append-only immutable `.srec` secrets (`vissue secret`).
- `vissue-core` callers can retain a `CatalogSnapshot` for repeated queries and claim lookups; one snapshot load also reads each shared Org setup file once.

### Fixed

- The `update` help now says how to close an issue.


## [0.25.0](https://github.com/leidarljos/vissue/releases/tag/v0.25.0) - 2026-11-18

### Added

- Edges can carry an importance. A trailing `*N` on a `:BLOCKED_BY:`,
  `:PARENT:`, `:DISCOVERED_FROM:`, `:PIVOTED_TO:` token, or on an Org link
  target, is that edge's weight. Leave the marker off and the weight is 1, so
  a tracker file that names no weights is unchanged.
  `vissue update ID --block OTHER --weight N` sets a blocker weight, and
  `--edge parent`, `discovered-from`, `pivoted-to`, or `link:ID` with
  `--weight N` sets the others. Within one priority, `ready` now ranks by how
  much weighted work an issue unblocks, so that order can change even when no
  weight is written. The set of ready issues does not change. `related` counts
  a declared edge in proportion to its weight. `show` prints a Weights line
  when a weight is not 1, and JSON adds `edge_weights` only then.


## [0.24.1](https://github.com/leidarljos/vissue/releases/tag/v0.24.1) - 2026-11-18

### Fixed

- Legacy claim-stamped logbook rows remain byte-for-byte unchanged when a tracker is rewritten.


## [0.24.0](https://github.com/leidarljos/vissue/releases/tag/v0.24.0) - 2026-11-04

### Added

- `cargo binstall vissue-cli` fetches a prebuilt archive.
  `vissue-mcp` and `vissue-hud` fetch that same archive.
  The name is `vissue-v<version>-<target>.tar.gz`.
  A `.sha256` file sits beside it.
  Apple targets are aarch64-apple-darwin and x86_64-apple-darwin.
  Linux targets are aarch64-unknown-linux-gnu and x86_64-unknown-linux-gnu.
  A tag builds those archives only after CI on that commit is green.

### Changed

- Reading `vissue://issue/{id}` keeps the heading as the org content. When the heading looks like credential material, a second content item carries the `[warn]` line. That line used to be written only to stderr.
- `body-excerpt`, `recall --excerpts`, and `show --org` return credential-shaped text as stored and write a `[warn]` line. A packed satchel includes that heading. They used to withhold the range or refuse the export.
  A control-socket peer whose uid does not match the server is served. The server writes a `[warn]` line instead of closing the connection.
- `vissue ready` with no project named no longer reads the whole tracker once per project.
  On 173 projects it takes 32 ms instead of 98 ms, and prints the same rows.
- `vissue_org` starts its result with a `[warn]` line when the heading looks like credential material, and the heading follows. The line used to be written only to stderr, which a tool caller is not shown.
- vissue_list and vissue_ready take filters for claims, parent, tag and limit, and vissue_search takes a project.
  Five more tools return the same JSON as `--json`.

### Fixed

- A ledger log line that is not a record, such as an org `:LOGBOOK:` line, is skipped.
  Search, list and show warn with the file and the line and keep the later records.
  A write still appends only records.
- A project with a ledger op from a newer vissue still reads, with one warning per op.
  Records longer than one write no longer fail with short append.
- A rewrite keeps `:BLOCKEDBY:`, `:DISCOVERED:`, `:SUPERSEDED_BY:`, `:BLOCKER:` and `:EFFORT:`.
  State and note lines it did not change keep their bytes.
- An idle `vissue serve` now stays quiet when a file is only touched.
  It also stays quiet when macOS reports writes from before the server started.
  A change notice names only the projects whose issues changed.
  The comparison is on parsed issues, not bytes: an edit that parses the same sends no notice, and issues that only moved lines send one.
- On macOS and other case-folding file systems, a project keeps the directory's spelling.
  `-p parser` beside a `Parser` project now mints `Parser-` ids instead of `parser-` ones.
- The control and reference pages no longer say every catalog rebuild sends vault/changed and bumps the revision.
  Only a rebuild that changes a project's parsed issues does; a touch, or an edit that parses the same, sends nothing.
- Without `-p`, vissue create and q use a configured route or an existing project named after the repo.
  They print the project used.
  If nothing matches, they exit 1, list the projects and file nothing.
- `serve status` labels a dead pid, and a failed bind no longer leaves a pid file behind.
- `vissue merge-driver --install` now untracks a tracker's committed event log and lock files.
  The files stay on disk.
  A merge where both branches wrote no longer conflicts on `.vault-events.jsonl`.
- vissue consensus builds trust rows the way ljos-consensus 0.9.0 does.
  A voter with no row listens to every voter equally.

### Developer

- CI builds the towncrier draft and fails on a fragment name it cannot parse.
- CI runs the test suite on macOS as well as Linux.
- Every CI job that installs Rust 1.97.1 now installs rustfmt and clippy with it.
  No cargo call adds them later in a second install, which used to stop on `detected conflict: 'bin/cargo-fmt'`.
- The Linux runs of the watcher timing are recorded again with the current example.
  They are in scripts/bench/data/watch_timing/linux, and watch_timing.md regenerates its table from them.
  The largest gap inside one save on Linux is 3.75 ms, not 11.94 ms.
  The old figure counted the writes of the git-checkout setup.
- The default self_weight of 0.5 now cites its source, the holding probability of the lazy random walk.
- The macOS CI job records six release runs of the watcher timing example on pushes to main, Emacs included, and keeps them as an artifact.
- The man page and the flag tables in the reference come from vissue itself, and CI fails when they drift.
- The release workflow pins each action to the commit of a tag or branch.
  dtolnay/rust-toolchain is pinned to the master commit that tag v1 names.
  Top-level permissions stay read-only.
  The release job writes the GitHub release and its attestations.
  The publish job grants id-token so the called workflow can mint a token.
  Every job that GitHub allows to take a time limit has one.
- The six macOS release runs of the watcher timing are kept in scripts/bench/data/watch_timing/macos.
  watch_timing.md gives their median and interquartile range (IQR) per method.
  It also gives the margin of the 200 ms window over the largest gap they show.
- The version is written by hand only in `Cargo.toml`; every other copy is generated from it, and CI fails on drift. `scripts/sync-version.sh` is gone: run `python3 scripts/versions.py X.Y.Z` and `uvx --from cogapp cog -r @cogfiles.txt` instead. The plugin manifest and the committed manual page now carry the current version.
- `COALESCE_MS` and `GEN_POLL_MS` are documented as measured budgets.
  The comments name the timing data and the range each value may take on Linux and macOS.
- scripts/bench/watch_mutants.md shows the two broken comparisons the watcher's change-check tests catch.
  A header on each test output names the machine and the commit.
  scripts/bench/watch_mutants.sh records the outputs again.


## [0.23.1](https://github.com/leidarljos/vissue/releases/tag/v0.23.1) - 2026-10-31

### Developer

- The v0.23.0 tag did not ship: GitHub browned out the macos-14 runner image twice during its release build. The Apple builds run on macos-15, and 0.23.1 is that release.


## [0.23.0](https://github.com/leidarljos/vissue/releases/tag/v0.23.0) - 2026-10-31

### Added

- A gate with `--quorum` takes `--deadline RFC3339`: past it, a vote still short of its quorum has lapsed, the issue gets one `quorum timed out` note, and the gate exits 3 instead of 1.
- `cargo binstall vissue-cli`, `vissue-mcp` and `vissue-hud` fetch the release archive for the target, the flat zip on Windows, and never fall back to a third-party or source build.
- `vissue consensus ID --gate --quorum N` fails the gate when fewer than N identities voted.
- `vissue ready` and `vissue list` take `--unclaimed`, `--claimed-by WHO`, `--parent ID`, `--tag TAG` (repeatable) and `--limit N`. The frontier is still worked out over the whole tracker, so a blocker outside the filter keeps its issue off `ready`, and a cap across projects keeps the most urgent rows.

### Changed

- A store read looks in the project an id names before the others, so a lookup by id does not walk every project first.
- The docs site no longer loads sphinx-design, which no page used. On the light page, gold text uses the paper gold #7f520b, tables lose their outer box, and notes are a hairline box instead of a side stripe, as on the other leiðarljós sites. `.impeccable/config.json` records the detector ignores for the vendored theme stylesheet and for command flags in code, each with its reason.
- The explanation page links its poisoning section instead of printing the raw Org link, and the how-to lists the reserved keys as code instead of a run of stray equals signs.
- `vissue consensus` files `Dissent holds OPTION` children only with `--file-dissent`. It filed them on every run, `--gate` and `--json` included, so a push check that only asked whether an issue settles wrote tickets. A script that relied on a plain run to file them adds `--file-dissent`.
- `vissue show` prints the newest eight logbook lines after the body, and says how many more `vissue show ID --json` holds.

### Fixed

- Ledger reads preserve logbook drawers written into older per-issue files and continue folding later records. ([#legacy-logbook](https://github.com/leidarljos/vissue/issues/legacy-logbook))
- Rewriting a board leaves a logbook line that is not a state change or a note as it was written. Creating or claiming an issue no longer turns `- Finished by inky [2026-10-18 Sun 07:00]` into a note, and that line is no longer reported as one.
- `vissue create` and `vissue q` with no `--project` take the project from the current file, then from the git repository (the remote name, or the top-level directory), and otherwise from the prefix. Inside a repository the context walk stops at the top-level directory, so an issue filed there lands in that repository's project.
- `vissue merge-driver` merges the per-issue files `migrate-ledger` writes by field, as it merges a board, so two clones that note or vote on one issue both keep their records. `--install` names `**/issues/*.org` in `.gitattributes` and adds `.vault-events.*` and `*.lock` to `.gitignore`. A per-issue file holding a line that is not a record, such as a git conflict marker, is now an error instead of folding to the records before it, and `check` names conflict markers left in a board.

### Developer

- Test and Pre-checks also run on pull requests into develop and on pushes to develop.
- The release workflow actions move to their current versions: crates-io-auth-action 1.0.6, setup-uv 10.3.1, setup-python 7.1.0, download-artifact 8.0.2.


## [0.22.0](https://github.com/leidarljos/vissue/releases/tag/v0.22.0) - 2026-10-26

### Added

- `vissue consensus --quorum N` fails when fewer than `N` ballots are cast, and with `--deadline` a quorum still short past the deadline times out instead of waiting.
- `vissue show` prints the newest logbook lines after the body.
- `vissue ready` and `vissue list` narrow by claim, parent and tag, and cap how many issues they print.

### Fixed

- The project is inferred from the git repository the working directory sits in. The walk that looks for a project stops at the repository boundary instead of reading a context file above it.
- Unrecognised logbook lines are kept verbatim through a read and a write.
- A plain `vissue consensus` read files no dissent child; only a settle does.
- Per-issue ledger files are merged by field, and a merge that conflicts refuses rather than writing one side over the other.
- `cargo binstall vissue-cli`, `vissue-mcp` and `vissue-hud` fetch the dist archives the release publishes.
- The lockfile moves past the tokio and rustls advisories.


## [0.21.0](https://github.com/leidarljos/vissue/releases/tag/v0.21.0) - 2026-10-09

### Added

- `vissue consensus` files a child for each option a voter still leads with when the settle did not reach one position. The unique plurality is not filed again, and a child already titled for that option is left as it is.


## [0.20.0](https://github.com/leidarljos/vissue/releases/tag/v0.20.0) - 2026-10-04

### Added

- Each issue lives in its own append-only file, `PROJECT/issues/ID.org`. `migrate-ledger` copies every heading there, writes `PROJECT/issues/.ledger`, and does not modify the project board.
- The leidarljos marketplace installs this MCP server as
  `vissue@leidarljos`. `vissue-mcp` stays on `PATH`.

### Fixed

- A second `migrate-ledger` folds a board note that landed after the copy into that issue's file. The board digest stored with the copy is what a later run compares, and a field both sides changed is left unsealed.
- After `migrate-ledger`, `show` names the per-issue file it read. A note, an update, and a close append to that file and leave the project board unchanged. An older vissue still rewrites the project board and does not read those files, so every machine that writes the tracker has to be on this release once a tracker is migrated.
- `migrate-ledger --freeze-shows` holds every project lock while it records show output, copies each heading, and records show output again. A board that changes while that lock is held stops the split.


## [0.19.0](https://github.com/leidarljos/vissue/releases/tag/v0.19.0) - 2026-10-03

### Changed

- `vissue create` on a board this tracker projects from elsewhere writes the issue to the board's inbox with its id, priority, type, parent and tags, and prints the id; `vissue project` folds it into the source under that id. It used to refuse, so a child chained on the new id got an empty one.


## [0.18.2](https://github.com/leidarljos/vissue/releases/tag/v0.18.2) - 2026-10-02

### Added

- `vissue update ID -t TAG` adds a tag and `--untag TAG` removes one,
  repeated or comma-separated, filed as `create` files them: on the
  heading when Org can hold the tag, in `:VISSUE_TAGS:` otherwise.
  `vissue append ID "text"` takes the report as the words after the id,
  beside `--text` and `--file`.


## [0.18.1](https://github.com/leidarljos/vissue/releases/tag/v0.18.1) - 2026-10-02

### Added

- `vissue search QUERY -p PROJECT` searches one project's issues, on the
  tracker that project routes to, and the limit counts only its hits.

### Changed

- The vote tally never calls a count a consensus: at least two ballots on
  one choice read *unanimous*, more than half *majority*, and both name
  `vissue consensus ID`, which weighs the same ballots by who listens to
  whom.


## [0.18.0](https://github.com/leidarljos/vissue/releases/tag/v0.18.0) - 2026-09-30

### Added

- `vissue search QUERY -p PROJECT` searches one project's issues, on the
  tracker that project routes to, and the limit counts only its hits.
- `vissue vote ID --withdraw` takes back the caller's ballot on an issue, and
  the logbook notes what it was and when it was cast. A merge keeps the
  removal: one side dropping a ballot the other left alone is not a clash.


## [0.17.1](https://github.com/leidarljos/vissue/releases/tag/v0.17.1) - 2026-09-29

### Fixed

- The release workflow's dependency and build steps run in bash on every
  runner. On Windows they ran in PowerShell, which stopped the 0.17.0 release
  before it published anything.


## [0.17.0](https://github.com/leidarljos/vissue/releases/tag/v0.17.0) - 2026-09-29

### Added

- A tracker one level down, `prefix/A/B/issues.org`, is listed as the project
  `A/B` when its header carries `#+VISSUE:`, so `show`, `check` and the listings
  resolve its `A/B-*` ids. An unstamped org file there stays out. A file
  reached through a symlink at the top is listed once, under its top name.
- `VISSUE_HUD_WINDOW=1` starts the HUD as a decorated window
  (`me.rgoswami.vissue-hud.window`) instead of the overlay, so a nested X
  walk can crop it. Unset keeps the overlay.
- `hygiene` groups live claims by holder and shows each holder's newest
  `CLAIMED_AT` stamp, flagging holders with nothing newer than
  `stale_claim_days`. Logbook notes do not count, because they do not name
  who wrote them. `vissue release --holder NAME` drops that identity's
  claims in one step, including a stamp left on a closed heading. State
  stays, and each ticket gets a why-note. `--dry-run` prints the same
  report without writing.
- `vissue merge-driver` merges three versions of one `issues.org` by heading, for
  git's merge driver. Logbooks take the union of both sides, ballots merge per
  voter, `DEEDS`, `BLOCKED_BY`, `FILES` and `VISSUE_TAGS` merge per token, and a
  state that both sides moved takes the later logged move. A field both sides
  changed some other way keeps ours and is written on the heading as a
  merge-conflict note, with theirs kept in a `MERGE_CONFLICT` drawer. A side
  that does not parse leaves git's ordinary text conflict. Register it in a
  tracker repository with `vissue merge-driver --install`, then commit the
  `.gitattributes` line it writes; each clone runs `--install` once.

### Fixed

- A create refuses a named root that is not a directory, as it already
  refused a guessed root with no tracker. A mistyped root no longer builds a
  private tracker tree that mints ids other seats already hold.
- A create with no `--project` run inside `<root>/<prefix>/<name>/` files under
  `<name>`, ahead of a `.project-ctx.toml` higher up that names the whole vault.
- A refusal such as `create` on a projected board prints its message once
  instead of twice.
- Sway and other Wayland binds that summon the HUD now pass the
  xdg-activation token through, so the overlay maps with keyboard focus.
  The first bind (no HUD yet) and a `.desktop` launch consume the token
  the same way. `--hide` with no HUD running exits 0 and does not start one.
- `--root`, `ISSUE_ROOT` and `VISSUE_ROOT` expand a leading `~/`. An
  unexpanded root from environment.d or an MCP `env` block no longer plants a
  tracker in a directory named `~` under the working directory.
- `check` no longer treats a nested-project issue id as an org-gcal event.

  A vissue id is `{project}-{suffix}`. When the project lives in a nested
  directory the project name contains `/` (`Infra/terra-6cx2`), which is
  not the org-gcal `<event>/<calendar>` form. A real org-gcal id is still
  an error, and that heading is still left as Org around the issues.
- `vissue claims`, `stale`, `export`, `graph` and `roadmap` over a routed
  tracker parse each tracker once instead of once per project. On a vault of
  173 projects, `vissue claims --json` went from 29 s and a 382 MB peak to
  0.6 s and 153 MB, with the same output.
- `vissue create` on a board this tracker projects from another refuses and
  names the board's inbox, instead of writing into the stub no seat reads.


## [0.16.2](https://github.com/leidarljos/vissue/releases/tag/v0.16.2) - 2026-09-25

### Fixed

- `vissue vote --for` accepts `--used` and `--confidence`. The choice on
  the tally stays the option alone. The deeds and the stated probability
  stay on the ballot line.

## [0.16.1](https://github.com/leidarljos/vissue/releases/tag/v0.16.1) - 2026-09-20

### Added

- `vissue hud --install-desktop` writes a user-local `.desktop` launcher
  and `~/.config/vissue/sway-hud.conf` for the overlay.

## [0.16.0](https://github.com/leidarljos/vissue/releases/tag/v0.16.0) - 2026-09-20

### Added

- A statistics cookie on a heading (`[/]`, `[2/5]`, `[%]`) is filled on every write from its `:PARENT:` children in the file, from the checkboxes in its body under `:COOKIE_DATA: checkbox`, or from every descendant under `recursive`; the empty cookies `[/]` and `[%]` are recognised.
- Closing an issue stamps `CLOSED:` on its planning line and reopening clears it, as Org does with `org-log-done`.
- Closing an issue whose `SCHEDULED:` or `DEADLINE:` carries a repeater moves the date one interval on (`+`, `++`, `.+` as Org shifts them), writes `:LAST_REPEAT:`, and returns the state to `:REPEAT_TO_STATE:` or the first open keyword instead of closing.

### Changed

- A keyword the file's `#+TODO:` (or `#+SEQ_TODO:`, `#+TYP_TODO:`) line declares is legal in `update -s`; the bar decides whether it closes the issue. Before, writes accepted only the house five.


## [0.15.0](https://github.com/leidarljos/vissue/releases/tag/v0.15.0) - 2026-09-20

### Added

- On Linux the HUD sits in the StatusNotifier tray: left click toggles the overlay, the menu offers the same and Quit, and Quit leaves the HUD alone while `vissue serve` stays up. `VISSUE_HUD_TRAY=0` leaves the tray out.
- The HUD posts a desktop notice when an issue is claimed, comes unblocked, or moves into BLOCKED, FAILED or CANCELLED, with the board in view or not; `VISSUE_HUD_NOTIFY=0` turns the notices off.
- `P` (`window.popout`, remappable) opens the HUD board in a decorated window of its own and takes the overlay down; closing that window hides the HUD and leaves it running for the next summon, and Esc hides the overlay as before.


## [0.14.0](https://github.com/leidarljos/vissue/releases/tag/v0.14.0) - 2026-09-20

### Added

- The TUI dispatches through the shared key catalog: a `keys.toml` remap moves the action on the TUI as on the HUD, and `?` lists every catalog chord as bound, the HUD-only ones under their own line.

### Fixed

- The HUD help sheet (`?`) is rendered from the loaded keymap, so a `keys.toml` remap shows on the overlay; before, it was parsed once from the defaults.


## [0.13.1](https://github.com/leidarljos/vissue/releases/tag/v0.13.1) - 2026-09-19

### Fixed

- `show` on a projected id answers from the mirror that carries it even when an earlier board in the list does not; a `source` naming no known layout and no directory on this seat counts as not reachable rather than as a tracker.


## [0.13.0](https://github.com/leidarljos/vissue/releases/tag/v0.13.0) - 2026-09-19

### Added

- `vissue project` runs the projection a repository declares as `[[projection.board]]` rows in its `vissue.toml`: fold each board's inbox into its source, apply its claims file, rewrite its mirror; `--check` exits 1 on a stale mirror, and a source not on this seat is reported and skipped. `show` on an id that lives only in a mirror answers from the mirror and names the inbox to write to.
- A `* TODO done ID as AGENT` line in a claims file closes the ticket on the source, beside `claim` and `release`.

### Changed

- Dependencies: sha2 0.11, capnp 0.27.2, icedtea 0.17.2, rmcp 3.4, toml 1.1.6; the docs workflow actions move to their current majors.
- The README is one screen: pitch, install, a minute of use and the page table; the plan board and the projection round trip are how-tos.

### Fixed

- A title whose first word is `Comment` in any case was dropped as an org `COMMENT` keyword; the keyword is the upper-case word alone.
- `create` refuses a guessed root that holds no tracker, whichever layout the route picked, instead of minting an issue in a checkout no later read finds.


## [0.12.1](https://github.com/leidarljos/vissue/releases/tag/v0.12.1) - 2026-09-12

### Changed

- The MCP server's instructions point at the seat protocol when ljos is present: open work with `ljos_sitting`, vote and settle through ljos so the pack's trust rows and personas apply.
- The MCP tool descriptions for projects, list, ready, show, create, update, claim and note open with when to call each.


## [0.12.0](https://github.com/leidarljos/vissue/releases/tag/v0.12.0) - 2026-09-12

### Added

- `consensus --susceptibility-of JSON` lays a per-agent susceptibility over `[consensus.susceptibility_of]`, so a persona's own anchor reaches the settle from outside the config.

### Changed

- Every flag prints help. The project, state, priority, type, parent, depth, limit and wait flags said nothing; an agent reading `--help` had to guess the state names and the priority letters.


## [0.11.0](https://github.com/HaoZeke/vissue/releases/tag/v0.11.0) - 2026-09-12

### Added

- `vissue consensus ID --trust JSON` lays trust rows over `[consensus.trust]` pair by pair, so the seat can settle the tracker's ballots under the rows its pack learned.
- `vissue vote ID --json` prints the ballot rows (`agent`, `choice`, `stamp`), the shape the consensus crate and the seat read.

### Changed

- Doc comments and test names state what an item does and one reason; the MCP prompt tests assert the order of the verbs a prompt sequences rather than its wording.


## [0.10.0](https://github.com/HaoZeke/vissue/releases/tag/v0.10.0) - 2026-09-11

### Added

- The README walks create, claim, complete, `--if-gen`, and the event log from an empty directory. Completing a session does not close an issue. The public pages do not name a host vault.
- `vissue create --id` keeps a caller-supplied id, so a board can be copied
  onto another tracker without minting a second suffix.

### Changed

- `related` Borda-merges the guess rankers (distance, tags, project, terms). A declared edge still adds 1000, so facts stay above guesses.

### Fixed

- Agents must not Write or StrReplace an issues.org. vissue and the MCP server are the writers; creates already serialize under a lock. Hygiene says so; a pre-commit script flags a staged issues.org.
- `Layout::resolve` no longer links the private root chooser from public rustdoc, so `cargo doc -D warnings` can finish.
- `vissue count --ready` compiled on a newer rustc by calling `str::as_str`,
  which 1.97.1 still marks unstable. The filter already has `&str`.


## [0.9.3](https://github.com/HaoZeke/vissue/releases/tag/v0.9.3) - 2026-09-10

### Added

- A satchel carries what the seat learned as well as the work and what the work
  produced. `packset export --into <dir>/data/atoms` writes the atoms and names
  the accessions they cite; sealing takes them into the manifest, and the check
  reports how many arrived.
- Every MCP tool now declares whether it reads or writes, whether a write is
  destructive, and whether calling it twice changes anything more than calling it
  once. A client can tell `vissue_list` from `vissue_normalize` without calling
  either, which it could not before: forty-six tools carried no hints at all.
- The HUD command palette (`:`) lists every catalog action with its chord. Help is generated from that same table, so `d` (cite a deed) is no longer missing. Enter runs the same handler as the chord; an empty query is recents.
- The MCP surface completes the id a resource template asks for, matching on id
  prefix then anywhere in the title. A caller working from any tool's answer
  already has ids; the template is the one place they have to produce one from
  nothing.
- `vissue satchel` packs a slice of the tracker so somebody else can open it:
  the issues named, everything they stand on, and the deed accessions their work
  produced. The shape is BagIt, so a receiver checks a manifest before reading
  anything, and the manifest has to account for the whole payload rather than
  only for what it lists. `--seal` re-manifests after the deed store has filled
  in the deeds; `--verify` is the receiver's check.
- `vissue_list`, `vissue_ready`, `vissue_show` and `vissue_digest` return
  `structuredContent` with an `outputSchema`, rather than a pretty-printed JSON
  string inside a text block. The schema comes from the types themselves, so it
  cannot drift from what is returned. The serialized text stays beside it, for a
  client that reads only text.
- `z` hides the detail preview. `J` and `K` scroll it without moving the list cursor.

### Changed

- Agenda is three Org classes: overdue deadlines first, then scheduled, then appointments (a plain active stamp in the title). Scheduled no longer looks like an appointment.

### Fixed

- Checking a satchel says what it established and what it did not. Matching a
  manifest proves the bag arrived as written and nothing about who wrote it, so
  an unsigned satchel says so, and a signed one names the verb that answers the
  other question rather than implying it answered it.
- Hiding the HUD freezes the row order. Showing it again puts the same ticket in the same place; a poll while hidden does not reflow the board.

### Developer

- `vissue-core` gains an optional `schema` feature deriving JSON Schema on the
  view types, and `agent` gains typed accessors beside the JSON ones so a caller
  that wants the type does not go through a `Value` to get back to it.


## [0.9.2](https://github.com/HaoZeke/vissue/releases/tag/v0.9.2) - 2026-09-09

### Added

- A seat file can name the tracker the bare command should use. `root` in
  the configuration file is read after the environment and after the
  working directory, so standing in a tracker still means that one.
  A missing, empty, or unreadable seat file is ignored.

### Changed

- The HUD board now builds against icedtea 0.17. Checkboxes use `CheckState`, labels take a face, help markdown takes outline opts, status pages take A11y, and the old `info_bar` is a `banner`. iced stays 0.14; the TUI stays on ratatui 0.30.2.

### Fixed

- `root` lives on the router's own configuration file. Writing it to
  `~/.config/vissue/config.toml` used to make the whole file unreadable,
  because that file denied unknown keys. The router now accepts `root`,
  and `$VISSUE_CONFIG` points at the same file.

### Developer

- The version bump rewrites every workspace member in the lockfile,
  including `xtask`, and refuses to finish if `cargo metadata --locked`
  disagrees. 0.9.1 left `xtask` at 0.9.0 and CI failed `--locked`.


## [0.9.1](https://github.com/HaoZeke/vissue/releases/tag/v0.9.1) - 2026-09-09

### Fixed

- A directory that is not a tracker says so instead of answering "none". The root
  falls back to the working directory, and a reading verb run from somewhere else
  found no projects and printed `0` with a zero exit. A caller cannot tell that
  from a tracker with nothing in it, and the two mean opposite things. A guessed
  root now has to hold `vissue.toml` or the prefix directory. A root named with
  `--root` or `VISSUE_ROOT` is trusted whether or not it holds anything, and `man`
  and `completions` still work from anywhere because they describe the program
  rather than a corpus.
- `backlinks` reports a duplicated id instead of scanning it as a deed. The
  accession walk exists because an accession has no heading of its own. An id
  with a heading in two routed trackers is a corpus fault. Answering it with an
  empty citation list reported that fault as "nothing cites this". Only "no such
  heading" falls through to the walk now, and an unreadable file stays an error.

### Developer

- The schema comparison covers notes, and the committed constant was
  regenerated. It compared surface names and a field count. A note-only edit to
  `vissue.capnp` therefore left the constant carrying the previous prose, and
  every check still passed. The reader now takes each operation's note and its
  fields' notes. That is what makes the schema authoritative in fact rather than
  in the documentation alone.


## [0.9.0](https://github.com/HaoZeke/vissue/releases/tag/v0.9.0) - 2026-09-09

### Added

- Each `export` row carries a typed `deeds` array beside `properties`, in the order
  the citations were made. The socket already handed that field over typed and the
  JSONL did not, so a consumer had to split a drawer string on whichever separator
  the author used. `:DEEDS:` stays in `properties` verbatim for a reader that wants
  the drawer.
- The explanation page now names the prior art for `recall`: walking a dependency
  graph to assemble context is not a new idea, and two 2026 systems do it from a
  derived graph. What is unusual here is where the graph comes from, since it was
  written down by whoever split the work and `ready` reads the same edges, so a
  wrong edge is a planning error rather than a bad retrieval.
- The explanation page now says why a working set has no poisoning surface: nothing
  an agent reads becomes part of one. An entry is there because an issue declares
  `:BLOCKED_BY:`, `:PARENT:`, or `:DISCOVERED_FROM:` naming it, and those are
  written only by a tracker mutation under the lock, by a named identity, with a
  logbook line. `fold` ingests a file into issues carrying a title and a body and
  no edges at all.
- The terminal board and the HUD both grew a **recall** detail tab: the plan above
  the selected issue, each declared input with the deeds it produced, and the last
  thing said about it. In `vissue tui` it joins show / excerpt / tree / related; in
  `vissue hud` it joins tree / related / notes. A 360-pixel HUD overlay has room
  for three tab labels, so recall sits past the edge of the strip and Enter cycles
  to it.
- `[consensus.susceptibility_of]` sets one agent's susceptibility where it differs
  from the `consensus.susceptibility` default. Friedkin and Johnsen's
  susceptibility is a diagonal rather than one number, which is the part that
  carries the meaning: a maintainer who has read the code for years and a reviewer
  seeing it for the first time are not equally movable. Rows merge agent by agent
  like the trust rows, and where the agents differ the report puts the value on
  each row rather than on the header.
- `backlinks` takes a deed accession as well as an issue id, and answers with the
  issues standing on that product: `(cites)` for a `:DEEDS:` citation, and
  `(body mention)` for prose naming it with nothing declared. The join across the
  tracker and the deed store ran in one direction, so the question you have when a
  product turns out to be wrong had no command.

  The corpus decides which namespace the argument belongs to. A known issue id
  stays an issue whatever it looks like, so a project literally named `deed` keeps
  working. An accession nobody cited answers empty rather than failing, since the
  product may be real and simply unused. Under routing, the command line and the
  tool scan every tracker in reach: a product has no project of its own.
- `consensus.susceptibility` chooses the opinion model. At `1.0`, the default, an
  agent gives up its own starting position entirely and the group converges on one
  number: DeGroot, exactly as before. Below it, an agent moves that fraction of the
  way toward what it hears and keeps the rest of the ballot it cast, which is
  Friedkin and Johnsen's generalisation.

  Two things follow. The group settles while still disagreeing, and `consensus`
  reports where each agent landed plus the spread between them instead of naming a
  position none of them holds. And any anchor makes the step a contraction, so the
  periodic trust graph that never settles under DeGroot cannot arise.
- `d` on either board cites a deed on the selected issue. The terminal board opens
  a field like the note field; the HUD switches to the recall tab first, so the
  citation lands where you are looking. A value that is not an accession is refused
  with the message the command line gives, on the board rather than in a log, and
  the HUD keeps what was typed in the field, since a refused accession is usually a
  typo in a long hash.

  The action is `issue.deed` in the key catalog and remappable like the rest.
- `issues.expect_deeds = true` makes `hygiene` report every issue that closed
  without citing a deed. On a tracker where the next unit is expected to open the
  last one's product, work that named nothing is a hole in the handoff, and this
  makes it visible instead of leaving it to be found by whoever needed it. Off by
  default, because plenty of issues produce nothing a deed store would hold.
- `vissue consensus <id> --gate` adds an exit status a shell hook can act on, and
  prints the report either way so a failing hook leaves the reason on screen.

  On one issue it exits non-zero unless the group agreed and one choice leads: a
  plurality, a tie, a split and an oscillation are all cases where acting on the
  number would be acting on agreement that is not there. Over `--children` it exits
  non-zero when any child settled split or carries no ballots, which are the two
  rows a parent cannot decide on a child's behalf.
- `vissue consensus <id>` weighs an issue's existing ballots by how much the
  group listens to each agent, using DeGroot averaging over a trust graph in
  `[consensus.trust]`. It prints the plain count and the weighted position
  together, each agent's social power, and the two ways there is no consensus to
  report: a trust graph with more than one closed group, or one that never
  settles.

  `--json` gives the same result as structure: the choice set, each agent's limit
  and social power, the settling, and the factions when there are any.

  See `consensus.susceptibility` for the anchored variant, where the group settles
  while still disagreeing.

  Nothing new has to be cast, and nothing changes on a tracker that configures no
  trust: every agent then listens to every other equally and the consensus is the
  tally as a fraction.
- `vissue consensus <plan> --children` rolls up over a plan's children, which is
  the "can this epic close" question rather than the "what does this issue hold"
  one.

  It reports the children row by row and does not average them. No weighting over
  children can be picked without a judgement the tracker has no basis for, and an
  equal-weight one lets an epic split finely outvote one split coarsely; a child
  that settled split has no single position to fold in; and a child nobody voted on
  is absent rather than neutral, which matters because unvoted is the common case.
  So the report says how many children carry ballots, what each holds, whether the
  voted ones point the same way, which settled split, and how many carry none.
- `vissue deed <id> --add <accession>` cites the deeds a unit of work produced,
  in a `:DEEDS:` property on the heading. A deed is
  [deedar](https://github.com/indynull/deedar)'s frozen record of a product, and
  the accession is the whole handoff: the next unit runs `deedar get` on it
  instead of rereading a transcript. The tracker cites and stores no product
  bytes, so a value that is not an accession (`deed-<kind>-<slug>`, or a
  `sha256:` of the deed or of one product path) is refused rather than stored as
  a citation that resolves to nothing.
- `vissue recall <id> --excerpts` splices a capped excerpt of each input's heading
  into the working set. What an input concluded lives in its body, since `append`
  writes the report there and the deed names the product rather than the reasoning.

  Off unless asked: the common case wants the accessions, and a working set
  carrying four screens of prose is one nobody reads. The excerpt goes through the
  same path `body-excerpt` uses, so it is capped and an input whose body looks like
  credential material is suppressed rather than spliced into a model's context.
- `vissue recall <id>` prints the working set for an issue: the plan it sits in,
  the deeds produced by what blocks it, the issue it was bounced from, and what
  it has produced itself. Read it before starting work on a node.

  It walks `:PARENT:`, `:BLOCKED_BY:`, and `:DISCOVERED_FROM:` rather than
  ranking the corpus by resemblance, so it is what the plan says the work stands
  on. `related` still answers the resemblance question. `--deeds-only` prints the
  accessions one per line, for `deedar get $(vissue recall <id> --deeds-only)`.
  A `:PARENT:` that names a design document rather than an issue is named in the
  plan too, marked as a heading outside the tracker, because that document is what
  the reader should open.

  The blocker walk is one hop by default, because a deed records its own sources
  and `deedar trail` walks them; `--depth` widens it.

### Fixed

- A sentence in the explanation page had wrapped so that a number landed in column
  zero, which Org reads as an ordered list item: the paragraph rendered split in
  two around a stray list. `docs/scripts/check_org.py` now runs before the export
  and refuses that shape, along with a citation whose reference has no entry, an
  entry nobody cites, and a gap or a duplicate in the numbering. Neither class
  produces invalid output, so nothing downstream was ever going to complain.
- `ready` no longer rescans the corpus once per issue to find that issue's parent
  and siblings. It was quadratic in the corpus on any tracker whose issues have
  parents, which is every tracker with a plan in it, and `ready` is the verb an
  agent polls. On 20,000 issues across 10 projects the call drops from 617 ms to
  512 ms, and the gap widens as parents sit further from the top of their file.
- `vissue-core` now builds against `capnp` 0.27. Versions before 0.24 let safe
  Rust code trigger undefined behaviour through the generated schema readers
  (capnproto-rust#605), and the operation set this crate reads is one of those
  readers. Nothing about the schema or the verbs changed; regenerate
  `vissue_capnp.rs` with `capnpc` 0.27 if you carry a local edit to
  `schema/vissue.capnp`.


## [0.8.0](https://github.com/HaoZeke/vissue/releases/tag/v0.8.0) - 2026-08-23

### Added

- Eighteen tests for findings `check` could emit and nothing exercised: every preamble
  keyword Org needs, the noexport warning that is about disclosure rather than
  convenience, each way a blocker is spelled wrong, a type that is not on its heading,
  two tags from one exclusive group, a priority outside the declared range, work started
  out of order under an ORDERED parent, a DONE parent with an open child, a missing
  creation date, a DONE body that reads as a reject, a sibling that already settled, a
  discovery claim with no edge behind it, and a blocker ring every edge check passes.
- Every flag a verb takes has to appear in the schema, which closes the last
  one-directional check.

  The flag checks ran schema to surface only: a flag the schema names must exist, and a
  flag that exists and the schema omits went unseen. That is the same asymmetry as at the
  verb level, one level down, and it stayed open after the verb level was closed.

  Global flags are declared once as `globalFlags` and subtracted, so a per-verb row stays
  about what the verb actually takes rather than repeating `--root` forty times. A
  local-only verb is skipped: the HUD's nine flags are window management, and enumerating
  them in a schema of operations would bury the flags that describe a surface.

  Forty-one flags had to be recorded, generated from the argument structs rather than
  written out, and two checks had to stop guessing type names while that happened. The
  tool check derived `<Verb>Args` and the socket check `<Verb>Params`, which is wrong
  wherever a struct is shared: ancestors and impact both take `DepthArgs`, list and ready
  both take `IssueListParams`. Both now read the type from the code that declares it, the
  tool's signature and the handler's own body.
- Every method has a typed request and response form. Nineteen did not.

  `Request::parse` and `decode_response` answered "no typed form; send it untyped" for
  `append`, `vote`, `fold`, `check` and the rest, so a client wanting typed access to
  them could not have it. The two enums had also drifted from the method list by exactly
  the amount nobody was checking.

  Four result types carry the replies: `ReportResult` for the reads that produce prose,
  `CheckResult` where the error and warning counts travel beside the text, `DigestResult`
  and `WaitResult` where there is structure worth having. Reports share one type on
  purpose — a type per report would be a contract per report to keep in step with the
  text, and the text is the part anyone reads.

  A test drives the round-trip from the capability list, so a method reaching the wire
  without a typed form fails there rather than being discovered by whoever wanted it.
- Every mutating socket reply is asserted to have the same shape: a boolean `ok`, a
  `report` string, and the affected issue where one is named.

  `mut_result` produced that shape by convention rather than contract, so a method
  returning a bare field, or omitting `ok`, would have passed every other check. A
  client switching on `ok` and printing `report` is the normal way to use this socket,
  which makes the shape worth asserting once across all of them instead of trusting
  eleven call sites to agree.
- Nine reads gained a `--json` mode: `search`, `children`, `ancestors`, `impact`,
  `backlinks`, `agenda`, `tree`, `body-excerpt` and `projects`.

  They answered in prose on the command line and in structure over the socket, so there
  was nothing to compare between the two surfaces and they went unaudited while every
  other read was checked.

  The modes go through the same `CatalogService` the socket answers from, so the two
  surfaces are one computation rather than two that have to be kept in agreement. A test
  compares all nine, and they matched on the first run, which is what routing them this
  way round was for.
- Seven relatedness evidence labels had no test: `blocked_by`, `parent`, `source_of`,
  `pivoted_to`, `successor_of`, `shared_tags` and `same_project`. Nor did the limit or the
  tie-break that makes the ranking total. Two of the new tests assert a weight rather than
  a label, because a scorer that records the reason and scores it zero passes any test that
  only looks for the reason.
- The control socket now has a method for every verb that changes a file:
  `issue/append`, `issue/reject`, `issue/resolve`, `issue/fold` and
  `issue/normalize` join the six that were already there.

  It stays optional. The advisory lock serialises a direct write just as well, so
  this is not a correctness fix and a client mixing the two paths corrupts nothing.
  What it buys is a complete surface: `append` used to exist only on the command
  line, so a socket client had to shell out for it, those writes went behind the
  server's back, and its change stream had a hole exactly where they were.
- The operation schema names each verb's command-line flags, and every subcommand's
  help has to offer them.

  Naming a verb on each surface stops the verb going missing. It does nothing about
  the surfaces disagreeing on what to call a field, which is the next way this drifts:
  a socket method taking `body` where the subcommand takes `--text` is two spellings of
  one idea and no verb-level check sees it.

  Read out of each subcommand's own help, so the parser answers rather than a scan of
  the source that declares it. Positional arguments are excluded, and the reason is on
  the field: the first version of the list claimed `create` and `reject` took `--title`
  when both take it positionally, and the check caught that plus a `--blocked-by` that
  is really `--block` on its first run.
- The reference states what the change stream promises: unique sequences, and no
  ordering.

  An event is emitted after the file lock is released, so two changes to different
  project files can reach the log in the opposite order to the one they reached disk in.
  A consumer treating a notification as "something moved, go and look" is correct; one
  reconstructing history from the log's order is not, and nothing promised it could.

  Emitting inside the lock would order the log at the cost of holding a file lock across
  another write for every state change. Declined, and the reasoning is written down: the
  log exists to wake a poller, and a poller re-reads state.

  The cross-file cycle window is recorded the same way. Locking every file an acyclicity
  check reads would prevent it and serialise every blocker edit in the corpus against
  every other, because the check reads all of it. For blockers added by hand a few at a
  time, the after-the-fact report is the better side of that trade.
- The schema covers every subcommand, not only the mutating ones, and a test refuses a
  subcommand it does not mention.

  Until now the schema constrained the verbs it already listed. A brand-new subcommand
  failed nothing, because nothing asked whether the schema knew about it, which is
  exactly how the earlier gaps arrived: `vote` was added to the command line and no test
  anywhere had an opinion.

  Read verbs are held to the surfaces they claim rather than to all of them, because
  fourteen of them are genuinely absent from the socket today and the schema says so
  instead of pretending otherwise.

  Three things had to be modelled that the mutating-only version never met. Aliases,
  because `create` answers to `q` and the new check found it and could not tell it from
  a verb. Local-only verbs, because the terminal UI and shell completions have no
  remote surface and are not gaps. And a socket method answering for two subcommands,
  which `identity/get` does for `identity` and `whoami`, allowed when the rows say so
  and refused in silence.

  The committed generated file is now checked against the schema text as well. Editing
  `vissue.capnp` and forgetting to regenerate left every check validating the previous
  schema and passing, so the schema was authoritative in the documentation only.
- The schema names each method's socket parameters, and the param structs are checked
  against it.

  The verb check says `issue/append` answers. It does not say the method takes `text`
  rather than `body`, and the third spelling of a field is where this drifts next. Read
  off the param structs in `rpc.rs`, where serde decides the wire names, so what is
  checked is what a client has to send.

  Two facts that had never been written down anywhere are now on the fields. The issue
  being acted on is positional on the command line, `id` on the socket and `issue_id` as
  a tool argument. And `agent` exists only on the socket, because only there is there a
  connection whose identity can be overridden; the other surfaces take it from the
  environment.
- The schema records each field's Rust type per surface, and both checks verify it.

  A name check cannot see a type change: a field going from a number to a string keeps
  its name. `update --if-gen` is a `u64` on both remote surfaces and nothing said the
  two agreed.

  Recorded per surface rather than once, because two of them genuinely differ and
  forcing one type over both would be a lie. `priority` is `Option<String>` as a tool
  argument and `Option<char>` on the socket, `force` is `Option<bool>` and `bool`. What
  this catches is either side changing.

  Generated from the structs rather than written out, after two earlier rounds of
  schema data written from memory turned out wrong.
- Thirteen read verbs gained control-socket methods: `issue/check`, `issue/count`,
  `issue/cycles`, `issue/digest`, `issue/export`, `issue/graph`, `issue/roadmap`,
  `issue/stale`, `issue/hygiene`, `issue/waiting_on`, `issue/mirror`, `events/ping`
  and `events/wait`.

  A socket client used to shell out for all of them. That cost a subprocess rather
  than correctness, which is why it outlived the write gap, but `events/wait` is the
  case that made it worth closing: a verb whose whole job is to block until something
  changes is exactly what a connection is good at and a subprocess is bad at.

  Reads that produce a report answer with `report`, the same text the subcommand
  prints, because inventing a structure per report would be a second contract to keep
  in step with the first. `issue/check` carries `errors` and `warnings` beside it,
  since the subcommand exits non-zero on an error count and a client needs that signal
  without parsing prose. `issue/digest` and `events/wait` answer with fields.
- Two checks now run surface to schema, not only schema to surface: every tool the
  server exposes and every method it dispatches must appear in a schema row.

  Every existing check ran one way, catching a verb the schema names and the surface
  lacks. Nothing caught the reverse, so a tool that existed and the schema omitted was
  invisible to all of them — the same asymmetry that let verbs drift in the first place.

  It had already bitten three times. The schema claimed `normalize` had no tool while
  `vissue_normalize` sat in the server, and `vissue_org` and `vissue_mirror_check` were
  in no row at all. Every check passed throughout.

  The last two needed a shape the schema could not express: a tool whose command-line
  form is a flag on another verb rather than a verb of its own, `show --org` and
  `mirror --check`. Such a row carries no subcommand and says so, and the uniqueness
  checks were treating two absent names as a collision.
- `clippy::cognitive_complexity` is enabled with the threshold held at today's ceiling in
  `clippy.toml`. A ratchet rather than a target: it blocks a function growing past the
  worst one already here, and lowering it is the work of splitting those.

  The comment there records what the measure does not see. The control socket dispatches
  thirty-seven methods from one match and scores under clippy's default, because the
  metric counts nesting and a wide flat match has none. Drift between the surfaces lives
  in exactly that breadth, which is why the schema checks catch it and this never would.
- `schema/regen.sh` refuses to run when the `capnpc-rust` plugin's version does not
  match the `capnp` runtime crate the generated file has to compile against, and will
  run the plugin over ssh when `VISSUE_CAPNPC_SSH` names a host. The compiler is a
  distro package and the plugin is a cargo install, so they land on different machines
  often enough that the round trip is the common case.
- `schema/regen.sh` regenerates the schema's Rust in one command.

  The step needs the Cap'n Proto compiler and the `capnpc-rust` plugin, and neither is
  needed to build or test. Where both are present the script is one command; where only
  the compiler is, it writes the request file and prints what to run on a machine with
  the plugin, because the two halves can live on different machines and the request
  moves between them.

  It finds the generated file rather than assuming its name, since the plugin lays its
  output out by the source path recorded in the request and can put it in a `schema/`
  subdirectory rather than flat.
- `schema/vissue.capnp` states the verb set once, and the command line, the control
  socket and the MCP tool list are each tested against it.

  Every surface used to declare its own verbs in its own idiom, so a verb could exist
  on one and not the others. That kept happening and nothing caught it: `vote` shipped
  on the command line alone, `append` had no socket method for as long as the socket
  existed, and a test asserting `issue/fold` was an unknown method became wrong the day
  fold got one. The reference-completeness tests stayed green through all of it, because
  they checked that the docs listed what existed rather than whether what should exist
  did.

  Three tests now read the schema and fail by name until their surface satisfies it.
  Adding a verb to the schema that nothing implements fails all three at once, each
  naming the gap on its own surface.

  A verb that should not reach a surface leaves that field empty and says why in `note`,
  so a deliberate omission reads differently from a forgotten one.

  The schema's constant is compiled into a committed Rust file, so the checks read the
  schema's own bytes rather than a list maintained beside it. `capnp` is not needed to
  build or test; regenerating after a schema edit is a maintainer step, written down in
  `schema/README.md`.
- `vissue surface` is documented: a row in the reference's command table, its JSON shape
  field by field, why it is hidden and why hidden is not secret, and a how-to for reading
  it from a wrapper instead of parsing help text.

  The check that holds the reference to the command list now reads the parser's own list
  rather than help output, so it covers hidden subcommands too. `--help` omitting a verb
  is a choice about what a person reading help wants, and says nothing about whether the
  verb needs writing down.
- `vissue vote ID --for CHOICE` records one ballot per agent identity, and
  `vissue vote ID` prints the tally.

  Several agents working one tracker had no way to disagree on the record. Each
  could append prose saying what it concluded, and a reader had to read every
  append and count by hand. Ballots live in a `:VOTES:` drawer on the heading, one
  line per identity, so the file shows who thinks what.

  One ballot per identity, and casting again replaces it rather than adding a
  second, so an agent that reconsiders does not appear twice. The tally separates
  consensus from a plurality and from a tie, because a count that calls all three
  agreement is worth nothing.
- `vote` is reachable from all three surfaces: `vissue vote` on the command line,
  `vissue_vote` over MCP, and `issue/vote` on the control socket.

  The feature exists for agents rather than for a person at a prompt, and agents
  reach the tracker through MCP and the socket. A vote only on the command line
  would have been a tally with nothing able to cast into it.

  Socket and MCP ballots name the calling agent rather than the server process, so
  one server serving several agents records which of them voted.

### Changed

- An id's starting suffix is now derived from the project *and the issue's title*,
  so minting is a function of its inputs rather than of the clock.

  The same project, title and seed ask for the same id every time, which makes a
  mint replayable. It also keeps two agents apart without coordination in the
  ordinary case: two creates with different titles start from different points in the
  space, so neither has to see the other's write to avoid it. Two agents asking for
  the same title at the same moment do want one suffix, and the reservation settles
  that, the first taking it and the second walking one along.
- Id suffixes come from xxh3 over the project name, keyed by a seed, then a
  one-at-a-time walk through the base-36 space. `VISSUE_ID_SEED` pins the seed and
  makes a minting sequence reproducible.

  The previous derivation was a single multiply by Knuth's constant over a
  nanosecond clock, taking base-36 digits off the low bits and placing the next
  probe 17 away from the last. Successive probes correlated, and two processes
  reading the same coarse clock walked the same short arithmetic sequence. This
  crate already depended on xxh3 for the export digest, so the better start cost no
  new dependency.

  The walk matters as much as the hash. A first version hashed each probe
  independently, which draws with replacement and can miss a free suffix that
  exists: with 1295 of 1296 taken, 2592 draws find the survivor about six times in
  seven, and a test that had to find it failed one run in seven. Stepping visits
  each suffix once.

  Pinning the seed is what gives a racing-creates test power. With a clock seed two
  racers draw from 36^4 and never collide by luck, so such a test passes whether or
  not the id reservation is read under the lock; pinned, it fails on every id when
  the reservation is stale.
- The HUD task board only mounts the rows on screen. j/k keeps the selected card in view.
- The checks that hold the MCP tools to `schema/vissue.capnp` ask the server over
  stdio instead of reading `server.rs` as text. One `tools/list` handshake returns the
  same answer an agent gets, so an argument is checked by the name and JSON type it is
  advertised under, along with whether a caller may omit it.

  This catches a class the source scan could not. A `#[serde(rename)]` on an argument
  leaves the Rust field name in place, so scanning the struct for it passed while
  agents saw a different name.
- The checks that hold the command line to `schema/vissue.capnp` ask the parser what
  it accepts instead of parsing what it prints. A hidden `vissue surface` walks the
  built `clap::Command` and emits every subcommand with its aliases and long flags as
  JSON, so a flag reaches a check because the parser takes it rather than because a
  line of help spelled it in a recognisable way.
- The checks that hold the control socket to `schema/vissue.capnp` ask a running owner
  instead of reading `dispatch.rs` and `rpc.rs` as text. A parameter is present because
  the method refuses a value of the wrong type for it, and required because the method
  refuses the request without it. Every request is built to fail at decode, so a
  mutating method can be asked this without writing anything.
- The command line's dispatch is one call per verb. Eight reads that answer in two shapes
  went through a single `emit_shape`, which is where the choice between the structured
  value and the report is now made, and the eight arms carrying real nesting are functions
  with names: the keymap, the two waits, the mirror, the HUD, the identity report, the
  digest, one issue, and the project list.
- The corpus validator is a sequence of named checks rather than one four-hundred-line
  function: one project's preamble, one project's headings, one issue, one provenance
  link, one parent walk. Findings accumulate through a small type carrying the text and
  the two counts together, so a finding cannot be written without being counted, which
  is how the exit code and the report could have disagreed.
- The relatedness scorer is four named scorers over one candidate set: shared words by
  inverse document frequency, distance along declared edges, the relations between the
  target and one other issue, and what the pair have in common. The six copies of the
  same `entry().or_insert_with()` incantation are one `bump` call each.
- `clippy::cognitive_complexity` runs at clippy's own default of 25 rather than the
  ratchet's 40. Nothing in the workspace sits above it.

### Fixed

- A read-modify-write cycle over several files now counts a file once however its
  path was spelled, and four correctness fixes land in `vote`.

  The lock helper deduplicated by the path as written while keying its mutex on the
  resolved path. Two names for one file therefore took the same non-reentrant mutex
  twice and hung, and took a second advisory lock on the same file besides. Latent
  while callers passed one or two known-distinct files; reachable now that a mint
  locks every twin file for a project, where two configured roots can be links to
  one tree.

  In `vote`:

  - A single ballot is no longer called a consensus. One agent agreeing with itself
    is not agreement, and reporting it as such is how one unreviewed opinion gets
    acted on as though it had been checked.
  - An identity containing a colon and a space is refused. A choice may contain one,
    which is why the ballot line splits on the first, so such an identity would have
    been read back as a shorter name with the rest of itself attached to the choice:
    the ballot filed under an agent that never voted, silently.
  - Lines the parser does not recognise are kept. The drawer is org a person can
    edit, and a rewrite keeping only recognised lines ate a comment left there.
  - Two hand-written lines for one agent collapse to the last, so a duplicate cannot
    make one voter count twice.

  The votes drawer is also rewritten in place rather than removed and appended, so a
  vote no longer reorders the other drawers on the heading.
- Concurrency is now covered by tests that were each checked against the lock they
  guard, rather than by a paragraph in the reference.

  Three cross-process tests: every mutating verb at once against one file, creates
  racing across two roots for one project name, and separate processes emitting
  change events. Each was run with its lock removed to confirm it fails. Without the
  file lock, three of eleven headings vanish. Without the advisory half of the events
  lock, event sequences duplicate heavily.

  The events test needs one project per subject to have any power. With every subject
  in one file the issues lock already serialises the pipeline and the events lock
  never contends, so a first version using one project passed with the advisory lock
  removed and proved nothing.

  Two of these are labelled in the source as smoke tests rather than guards. The
  two-root create test cannot detect a duplicate id at the default id length, because
  the suffix space is 36^4 and two racing creates almost never collide by luck; the
  guard with power for that is the deterministic reservation test in `vissue-core`.
- Every read that answers with a report is compared against its subcommand: `export`,
  `graph`, `roadmap`, `cycles`, `count`, `check`, `stale`, `hygiene` and `waiting-on`.

  Reading the handlers was not a mechanism. `issue/mirror` answered with the corpus
  digest while every name and type check agreed with it, and it was found by eye.

  Nine agree byte for byte. `ping` cannot: it appends to the event log, so two calls
  report two sequence numbers, and equality is the wrong instrument for a read with a
  side effect. Its shape is asserted instead, and the schema row says why it changes
  something while remaining a non-mutating verb: it changes no issue.

  `stale` defaults to thirty days on the command line and has no default on the socket,
  so the test passes the number to both. A default that differs between surfaces is
  itself a divergence, and leaving it implicit would have hidden one.
- The `vissue_create` tool takes `deadline` and `scheduled`, which the `create`
  subcommand has always taken.

  An agent could not set a date a person could. Nothing was wrong on either side in
  isolation: the subcommand had the flags, the tool had a coherent argument list, and
  both were documented. Only a check across the pair finds a field one surface takes
  and the other does not, and that check now exists.
- The closed-pipe test builds its corpus by byte count rather than issue count. It
  needs more output than a pipe buffer holds, which twenty-four large bodies reach in
  a fraction of the work four hundred short titles took, and it now asserts the
  corpus really does exceed the buffer so the test cannot quietly stop testing
  anything.
- The schema records the parameter each of six methods is actually about. `issue/create`
  took `title`, `issue/search` took `query`, and `issue/tree`, `issue/ancestors`,
  `issue/impact` and `issue/related` took an id, none of which appeared in any row:
  `Field` was written around flags, and these arrive as positional arguments on the
  command line. The tool spells the id `issue_id` and the socket spells it `id`, which
  is the kind of divergence the schema exists to record and did not.

  Fields also carry `omittable`, for a parameter a caller may leave out whatever the
  Rust type says. `force`, `dry_run`, `last` and `projects` are plain types behind
  serde's `default`, so they read as required while every caller omits them.
- Two concurrent `create`s for one project in two roots can no longer mint the same
  id, and neither can two concurrent `reject`s minting a successor.

  The reservation that stops a twin file sharing a suffix was read by the caller
  and used by the mint. Locks are per file, so two creates in different roots took
  different locks, each read the other before either had written, and both could
  choose the same suffix. A duplicate across layouts is not cosmetic: `find_by_id`
  reports `DuplicateId` for it and the issue stops being reachable by id.

  The reservation is now a list of paths rather than a list of ids. Those files are
  locked alongside the one being written and read after the locks are held, so a
  peer's create lands wholly before or wholly after. The file being written
  appearing in its own reservation list is ordinary, because the routed lookup
  returns every layout for the project including this one, and the lock helper
  sorts and dedups.
- `check` reports a heading whose `:ID:` belongs to an org-gcal event. It counted those
  among the parsed headings, and the loader skips them precisely because a calendar sync
  owns them, so the count was always zero. Counting the file instead reports what is
  actually there, which matters because such a heading sits in the tracker and vissue
  will not touch it.
- `claims` and `agenda` no longer print their empty-set line once per project.

  "Nothing here" is an answer about the corpus, not about a project's share of it.
  Over six projects, `claims` printed "no live claims" above a list of nine claims,
  and `agenda` printed "nothing dated in range" five times above the dated rows.
  Asked about one project the line is the whole answer and stays; asked about all
  of them it appears once, and only when every project came back empty.
- `initialize` advertises every method the server answers. It was nineteen behind.

  The capability list is the fourth place the method set is written down, after the
  dispatch table, the schema and the reference, and it is the one a client reads to
  decide what it may call. While the other three agreed with each other this one fell
  behind, so a client inspecting capabilities would have concluded that `append`,
  `vote`, `fold` and every read added beside them did not exist.

  A test now holds it to the schema in both directions, since either way round is a lie:
  advertising a method that is not dispatched sends a client at a method-not-found, and
  dispatching one that is not advertised hides it from anyone who asks first.

  The `Method` enum grew the same nineteen. Two exhaustive matches then refused to
  compile, which is the arrangement working: the typed request and response helpers have
  no form for these, and they now say so per method rather than through a wildcard,
  because a wildcard would swallow the next one silently.

  `control.org` said `issue/check`, `issue/export`, `issue/graph`, `issue/mirror`,
  `issue/roadmap`, `issue/hygiene` and `issue/fold` were "not in v1" and stayed on the
  command line and MCP. All seven are methods now, and the page lists every one.
- `issue/digest` reports the event-log generation, which `digest --json` has always
  carried and the method omitted.

  A client comparing digests across time needs to know which generation each was taken
  at, and had no way to see the field was missing. Found by comparing the structured
  reads against the command line's `--json` mode, the same way the report-producing reads
  are compared.

  One divergence is intended and is now pinned as such. `issue/list` sorts by priority,
  then state, then id across every project in the layout, while the `list` subcommand
  applies that order within each project and concatenates, because it can span several
  layouts and a global sort across them would interleave two trackers. Same rows,
  different sequence, and the terminal UI relies on the socket's. The test compares the
  rows as sets and says why.
- `issue/graph` and `issue/roadmap` group their output the way the subcommands do, and a
  test now compares the socket's report against the subcommand's text.

  This is the class of bug the name and type checks cannot see. `issue/mirror` answered
  with the corpus digest while the schema, the types and the reference all agreed with
  each other, because none of them compares content.

  The graph divergence was the same shape and cosmetic: `report::graph` over a whole
  layout emits every node and then every edge, while the command line emits each
  project's nodes and edges together, because it builds one document out of per-project
  bodies. Fourteen identical lines in a different order. Two surfaces answering one
  question differently is the kind of thing nobody notices until they diff it.
- `issue/mirror_check` reports whether a mirror file's stamp is still fresh. It briefly
  answered with the corpus digest instead, under the name `issue/mirror`.

  Two mistakes in one method. It answered a different question — a hash rather than a
  verdict — so a caller asking whether its mirror was current had no way to tell it had
  been told something else. And it conflated two operations that the tool list has always
  kept apart: `vissue_mirror` renders a mirror, `vissue_mirror_check` judges one.

  Rendering has no socket method, and the reason is on the schema row: it writes a file,
  and a file the server writes lands on the server's disk rather than the caller's, so a
  remote client would get a success and no file.

  The reply carries `fresh` beside the report, because the subcommand exits non-zero on a
  stale mirror and a client needs that signal without reading prose.
- `q` has its own schema row instead of being recorded as an alias of `create`. It is
  a subcommand of its own taking three of create's fields, so an alias row answered
  for flags it rejects: `--body` and `--priority` among them. Rows now carry
  `shorthandFor`, and a shorthand has to name a verb that exists, reaches the socket
  if the shorthand mutates, and takes every field the shorthand takes.
- `vissue check` no longer reads the word "rejected" anywhere in a body as an
  issue that was rejected, and no longer asks for a `DISCOVERED_FROM` edge between
  two issues a `:PARENT:` or blocker edge already connects.

  Both were substring rules that do not match how issues get written. Every bug
  about input validation says "rejected" — "silently corrupted rather than
  rejected", "a hand-written parser is rejected as strictly dominated" — and three
  worked-and-closed issues in one corpus were flagged for exactly those sentences.
  A rejection is now recognised by the shapes one is written in: the tool's own
  phrasing, "superseded by", "rejected in favour of", or a heading that names the
  outcome. And a parent naming its child is a stated relation the tracker already
  holds, so it is no longer a warning that can only be answered with a wrong edge.

  The mention warning is narrower on both sides now: the edge may be `:PARENT:` or
  `:BLOCKED_BY:` as well, and the prose near the link has to claim a discovery or a
  pivot. A body links other issues for every reason there is, and in one corpus
  twenty-two such warnings stood and not one of them was a discovery.


## [0.7.0](https://github.com/HaoZeke/vissue/releases/tag/v0.7.0) - 2026-08-18

### Changed

- The HUD board opens on the project list. Inside a project the selected
  issue stays on screen, with properties above a wrapping body and tree,
  related, and notes as tabs. Search is a field. List titles wrap inside
  the pane. The tree tab expands or collapses the outline. Related cards
  and tree double-click open that issue. Escape on the project list
  unmaps the overlay; `vissue hud --toggle` shows it again. Closing the
  mapped window quits.

### Fixed

- A HUD Tree pick is the issue keys act on. Confirm remembers that
  issue through a reject on Ready. Hide then show remaps the overlay.
  Add from home search writes into the selected hit's project.
- The HUD list checkbox only flips TODO and DONE and selects that
  issue. Cancelled and blocked stay as they are. The overlay no longer
  stalls after a file write.


## [0.6.0](https://github.com/HaoZeke/vissue/releases/tag/v0.6.0) - 2026-08-18

### Added

- Every `issues.org` carries `#+VISSUE: 1`, the on-disk protocol
  number. It is independent of the crate version and of the
  control-socket `protocolVersion`. `normalize` writes or upgrades it.
  `check` names a missing stamp and errors on a future number.
  `identity` prints `protocol: 1`.
- The Org ecosystem page lists GNU ELPA, org-contrib, and MELPA
  names a rewrite must own, read, preserve, or ignore. Protocol 1
  is the tracker contract, not parity with org-noter. Collisions
  called out: org-gcal `ID`, org-journal `CREATED`, org-gtd
  `TRIGGER` / `CATEGORY`.
- The Org syntax map states protocol 1 is the tracker contract, not
  parity with every ELPA package. org-noter (`NOTER_DOCUMENT`,
  `NOTER_PAGE`), Interleave's older names, and org-roam
  (`ROAM_REFS`, `ROAM_ALIASES`) are preserved on rewrite.
- `#+SETUPFILE:` (local files only) merges TODO keywords, tags, and
  `#+PRIORITIES:` into the file that names it. A URL is not fetched.
  A missing or cyclic setup file is skipped so the tracker still
  parses.
- `vissue normalize` rewrites a tracker onto the Org and ELPA
  property names the other tools already read: `#+CATEGORY:`, type
  as a heading tag, typos (`BLOCKEDBY`, drawer `TAGS`) folded, and
  a bare `:BLOCKER:` id list moved to `:BLOCKED_BY:`. `--dry-run`
  prints the files that would change. An org-edna condition stays.
  vissue does not mint `:BLOCKER: ids(...)`.

### Changed

- A fresh tracker declares Org's tag and publish keywords:
  `#+FILETAGS:` includes `noexport`, `#+TAGS:` has the type group
  plus `docs` / `perf` / `ignore` / `ARCHIVE`, and
  `#+EXCLUDE_TAGS:` / `#+SELECT_TAGS:` are written. A rewrite appends
  `noexport` to an existing FILETAGS line that lacks it. `search`
  matches inherited FILETAGS and a group tag. An Org-format `mirror`
  drops a heading tagged `noexport`. `check` names a file that still
  lacks those lines.
- A parent with `:ORDERED:` holds later children with the same
  `:PARENT:` out of `ready` until every earlier sibling is `DONE` or
  `CANCELLED`. `:NOBLOCKING:` on a child skips that wait. `check`
  names a heading that started or closed early, and a `DONE` that
  still has open children.
- Type is an Org heading tag when the character class allows it
  (`:bug:`, `:feature:`, `:task:`). A write inserts a missing
  `#+CATEGORY:` and `#+FILETAGS:` so the agenda does not label every
  row `issues`. `vissue check` names a file still in the drawer-only
  shape.
- `#+PRIORITIES: highest lowest default` sets the cookie range and the
  value used when a heading has no `[#X]`. A fresh file writes
  `#+PRIORITIES: A C C`. `create` without `--priority` uses that
  default; when the file has no such line it uses
  `issues.default_priority`. A cookie outside the range is refused.
- `:BLOCKER:` is GNU ELPA org-edna (and org-depend), not a typo
  for `:BLOCKED_BY:`. A bare id list still feeds `ready` and is
  rewritten to `:BLOCKED_BY:`; an edna condition stays. `Effort`
  is recognised. `check` names computed specials written in a
  drawer, `:BLOCKEDBY:`, and an Effort value Org will not parse.

### Fixed

- An org-gcal `:ID:` of the form `<event>/<calendar>` is not an issue
  id. The heading stays in the file around the real issues.
  `find_org_ids` and `collect_org_ids` skip slash ids. `check` errors
  if a parsed issue still carries one.
- Org Babel syntax is recognised without being evaluated. A
  `#+RESULTS:` payload, a `#+CALL:` line, affiliated `#+NAME:` /
  `#+HEADER:` keywords, inline `src_lang{}` / `call_name()`, and
  noweb `<<name>>` no longer split an issue or define a ghost id.
- The `issues.org` parser now follows Org 9.8 on the constructs that
  used to fail a file or split an issue: greater and dynamic blocks are
  literal, a planning line accepts timestamp ranges and repeaters,
  drawers may arrive in any order, `COMMENT` and notes headings stay
  Org rather than becoming a missing `:ID:`, and file-local `#+TODO:`
  keywords are recognised. See `docs/orgmode/org-syntax.org`.


## [0.5.0](https://github.com/HaoZeke/vissue/releases/tag/v0.5.0) - 2026-08-18

### Added

- A user-level `~/.config/vissue/config.toml` can send named projects to
  another checkout. A route wins over `--root` and `VISSUE_ROOT`, so a
  process whose default root is one tracker can still create and show
  issues that live on another. `--no-route` and `VISSUE_NO_ROUTE=1` keep
  every verb on the process default. `projects` and `identity` list the
  routed names; `show` and `claim` find an id on any configured layout.
  `vissue.el` still parses the original `identity` and `projects` lines;
  route lines are appended.

  `refile` and `reject` route their destination as well, so a bounce onto a
  routed name lands on that name's tracker. `serve`, and the TUI and HUD
  that talk to it, stay on the single layout the server was started with.
- `vissue hud` is an overlay. On Sway it floats and centers itself over
  the compositor IPC socket. No Sway include or `for_window` rule.
- `vissue reject` closes a heading as CANCELLED and writes a successor
  edge (`PIVOTED_TO` / `DISCOVERED_FROM`) in one edit, so a bounce is a
  walkable wire rather than a body mention. `vissue wait --id --until-terminal`
  blocks until that id is DONE or CANCELLED (exit 2 on timeout). State
  changes emit a `state_change` event that names the id.
- `vissue update --if-state` / `--if-gen` refuse a write when the heading
  or corpus moved since the caller last read it. Disagreeing terminals
  keep the first close and record `:SIBLING_TERMINAL:`; `vissue resolve`
  picks one. `vissue check` warns on a DONE that reads as a reject and on
  a body `[[id:]]` with no successor edge.

### Fixed

- A freshly started `serve` owner is now waited on for 15 seconds rather than
  5, and `VISSUE_ACCEPT_TIMEOUT_MS` overrides that. A cold start binds its
  socket only after building a runtime and loading the tracker, so a loaded
  machine could reach the old deadline and be reported as a spawn failure.
  The HUD's detach path reads the same deadline.


## [0.4.1](https://github.com/HaoZeke/vissue/releases/tag/v0.4.1) - 2026-08-16

### Fixed

- `vissue-serve` compiles on Windows again. The `notify` crate is a
  Unix-only dependency; converting `notify::Error` is now gated the
  same way.


## [0.4.0](https://github.com/HaoZeke/vissue/releases/tag/v0.4.0) - 2026-08-16

### Changed

- Library crates return typed errors instead of `anyhow::Result`.
  `vissue-core` exposes `Error` and `Result`; `vissue-tui` and
  `vissue-serve` do the same. The CLI, MCP server, and HUD still
  use anyhow at the process edge. Match on the enum; do not parse
  the display text.
- The workspace uses Rust edition 2024. The published MSRV is still 1.89.


## [0.3.0](https://github.com/HaoZeke/vissue/releases/tag/v0.3.0) - 2026-08-15

### Added

- `vissue append <id>` records a dated, attributed report under an issue's
  heading, from `--text`, a `--file`, or stdin. A body could previously only be
  set at `create`, and `note` folds its text to a single line by design, so
  there was no way to write down the result of work. Markdown is safe. The MCP
  tool is `vissue_append`.
- `vissue hud` is a summonable task board. It opens on the project list;
  entering a project shows that project's ready forest, then List / Claims /
  Agenda / Search within it, with show / excerpt / tree / related / notes on
  the selected row. The window execs a separate `vissue-hud` binary, so the
  CLI does not carry the GUI dependencies.

  First paint reads the files. Unless `--offline`, the board attaches to
  `vissue serve`, starting it when the socket is free, and falls back to the
  files when serve is down or bound to another root. `--toggle`, `--show`
  and `--hide` talk to a summon socket, so a keybinding can raise the board
  that is already running rather than starting a second one.

  `--rofi` gives the seat dmenu picker instead, over the set named by
  `--mode`: Return opens the heading in `$EDITOR`, Alt+c claims, Alt+n
  notes. Keys come from a catalog that `~/.config/vissue/keys.toml` or
  `VISSUE_KEYS` remaps; `vissue keys` prints it and `--check` validates an
  overlay.
- `vissue serve` now caches the issue catalog and answers the v1 control
  methods (`issue/list`, `issue/ready`, `issue/claim`, and the rest).
  Attached clients receive `vault/changed` after a rebuild. The files stay
  the store: stopping serve loses nothing.
- `vissue show` prints the body, and `show --org` writes the heading out whole
  (property drawer, logbook, and body) for handing an issue to someone as the
  thing to work from. `IssueDetail` carries the body, so `--json`, the MCP
  tools, and the control protocol answer with what the issue asks for rather
  than a file path and a line range. Prefer `show --org` over `body-excerpt`
  when the text is the specification: the excerpt is a preview and stops at 40
  lines. The MCP tool is `vissue_org`.
- `vissue tui` is an interactive board over ready, list, claims, agenda,
  and search. First paint reads the files. Unless `--offline`, the board
  attaches to `vissue serve` (starting it when the socket is free) and
  falls back to the files when serve is down or bound to another root.

### Changed

- Publication uses crates.io trusted publishing on a `v*` tag, with no registry secret in the repository.
- The minimum supported Rust version is 1.89, which is what the iced board's
  dependencies require.
- `check` only searches the wider tree for `:PARENT:` ids that are not
  issues. It validates parents against any Org id, which includes design
  documents and notes, so on a tracker sharing a root with a notes vault it
  read every `.org` file to answer a question the issues had usually
  already answered. Where every parent is another issue the scan is now
  skipped entirely: 58ms to 23ms on a 35MB corpus. A tracker that does
  point at a design document still pays for the search, which now stops as
  soon as the ids it wants have been found.

### Fixed

- A body containing a line that starts with `* `, which any markdown bullet
  list does, no longer cuts the issue in two. The parser splits issues on that
  line, so such a body used to leave a heading with no `:ID:`, stop the file
  parsing, and drop every issue in that project out of `list`. Those lines are
  now indented by one on the way out; `** Scope` and deeper are left alone,
  being children of the issue rather than the end of it.
- A client of `vissue serve` sees its own write. The catalog was rebuilt only
  by the file watcher, so for up to about 450ms after a mutation the writer was
  answered from the catalog as it stood before: `issue/list` came back one
  short, and `issue/get` on the id `issue/create` had just returned reported
  the issue as missing. The mutation path refreshes before it answers and
  reports the resulting revision.
- An idle tracker no longer rebuilds its catalog and broadcasts `vault/changed`
  several times a second. The generation poll opens the projects directory on
  every tick, inotify reports that open against the watched tree, and a read
  was counted as a change, so the rebuild's own reads raised the next event.
- `check` now reads `:ID:` only from a property drawer under a heading, where
  org defines one. A report appended to an issue body quotes the heading it
  describes, and a quoted id used to count: a `:PARENT:` pointing at nothing
  resolved against the mention, and the check that exists to catch broken links
  went quiet.
- `digest` and `mirror --check` read the corpus once rather than once per
  project. Each project's digest came from a whole-corpus export filtered
  down to that project, which is quadratic in the project count: on a
  tracker with 115 projects and 4781 issues those commands took 6.2s, and
  now take 0.16s. The digest values are unchanged, so mirrors stamped by an
  earlier version still read as fresh.

### Developer

- The catalog query surface and the typed error enum are covered by tests.
- The seams between the parts have tests of their own. The client and the
  server now talk to each other over a real socket, which is where
  a mutation the server accepted but did not make visible to the next read
  used to hide; the Model Context Protocol (MCP) server is driven the way
  an agent meets it, a process on the other end of a pipe; `serve -d` runs
  as a real daemon; and Org decides whether a markdown body stayed body,
  rather than the parser deciding that about itself.

  Concurrent writers are covered: with the advisory lock removed, twelve
  overlapping `create` calls lose between two and six of themselves while
  every writer reports success, and nothing in the suite noticed before.

  Three drift guards fail rather than rot: every command and MCP tool must
  appear in the reference, every advertised control capability must be
  routed, and the release must cover every publishable crate in an order
  taken from the manifests.

  `cargo test` runs with `--no-fail-fast`, so a red run names every broken
  target instead of stopping at the first.


## [0.2.0](https://github.com/HaoZeke/vissue/releases/tag/v0.2.0) - 2026-08-14

### Added

- A documentation site at [vissue.rgoswami.me](https://vissue.rgoswami.me), written as Org under `docs/orgmode/` and rendered with Sphinx. The pages keep to one Diataxis quadrant each, and the README is a front door rather than the whole manual. The site is a managed Cloudflare Pages target, deployed with `ttech-ops site deploy vissue`.
- Logo mark: a tessellated V of issue nodes with one ready cell, plus a circular crest and wordmark lockup under `assets/`.
- MCP tools for `ancestors`, `impact`, `cycles`, `refile`, `wait`, and `whoami`. `identity` also emits `root=` / `prefix=` tokens.
- `vissue completions <shell>` and `vissue man`, generated from the CLI definition so they cannot drift, with copies committed under `completions/` and `man/`.

### Changed

- **Compatibility**: a tracker written by this version is not readable by 0.1.0, which fails on the planning line with ":ID: property missing". Upgrade every reader of a tracker together. A second tool that writes an `issues.org` also needs to place a `:LOGBOOK:` drawer below the planning line, or it breaks the file for every reader including `vissue`.
- A new project file carries `#+CATEGORY: <project>`. Org otherwise takes the agenda category from the file name, and every project's file is `issues.org`, so a multi-project agenda labelled every row `issues`.
- Dates and tags move to where Org keeps them. `DEADLINE`, `SCHEDULED`, and `CLOSED` render on the planning line under a heading, and a tag Org can hold renders in the heading's own tag run, so `org-agenda`, Org tag search, and `org-lint` all work against a tracker. Both shapes parse, so existing files read the same and settle on the Org shape when next rewritten.
- JSONL export and `show --json` carry `org_tags` and a `tags` union.
- The README is a front door rather than the manual: what vissue is, how to install it, a minute of it working, and links into the documentation site. The tutorial, how-to, reference, and explanation move to their own pages.
- The tag property is `:VISSUE_TAGS:`. `TAGS` is a name Org reserves and `org-lint` reports; a drawer written under the old name is migrated on parse.
- `tests/org_interop.sh` drives Emacs over a tracker in CI: org-lint, org-agenda, tag search, and org-id all have to agree, and Org's own edits have to survive a vissue rewrite.

### Fixed

- A `fold` that fails partway stamps the issues it did create, so rerunning does not create them twice.
- A heading whose priority cookie holds a multi-byte character no longer panics the parser.
- A prefix-scoped `issues.config.toml` overrides `vissue.toml` key by key instead of resetting the keys it does not name.
- A reader that closes the pipe, as `vissue export | head` does, exits 0 instead of panicking with status 101.
- An Org planning line no longer hides the property drawer below it. Writing a deadline, a scheduled date, or a `CLOSED` stamp from Emacs used to make every verb fail with ":ID: property missing" for the whole project file.
- An `issues.org` is flushed to the device before the rename publishes it.
- Auto-unblock to TODO releases the claim.
- Event generation and log append take a file lock.
- JSONL export and digest include CLOCK `raw` logbook lines.
- Text `ready` now uses the corpus-wide open-blocker set, matching `count --ready` and JSON ready.
- The `body-excerpt` secret screen reads credential shapes rather than three substrings, and matches vendor token prefixes on a whole word: the old form would have flagged "making" as an AWS key had that prefix been listed.
- The acyclicity check for `--block` reads the corpus inside the lock, so a peer write that landed first is part of the answer.
- `--project` folds case in `list`, `count`, `ready`, `export`, `graph`, `roadmap`, and the JSON rows, matching `claims`, `agenda`, and every verb that writes.
- `check` counts a duplicate id as an error, and reports a `:PARENT:` cycle. Every id in a parent loop resolves, so the edge checks passed it while the hierarchy stayed unwalkable and `tree` printed "(cycle, stopping)".
- `create` reports a full id space instead of panicking inside the write. `id_length = 2` is 1296 suffixes, which a project can outgrow.
- `events::tail_report` counts log lines rather than sequence numbers, so a debounced burst no longer shortens the tail.
- `graph` and `tree --format dot` escape backslashes and newlines in titles and ids, so issue text cannot become DOT syntax.
- `hygiene` matches issues by id rather than by row prefix.
- `mirror --out` writes through a flushed temporary and a rename, so a reader mid-pull cannot see a half-written projection.
- `note` adds its entry at the top of the logbook, where state transitions and claim releases already go.
- `org-set-tags` in Emacs no longer folds the tag run into the issue title.
- `refile` writes the target file before removing the heading from the source, so a failed write cannot lose the issue.
- `search` and `related` read tags from the heading as well as the drawer.


### Developer

- The Emacs interop check reports the error when Emacs itself fails, instead of exiting with a bare status and no message.


## [0.1.0] - 2026-08-12

### Added

- Org-backed issue storage, queries, graph operations, claims, events, mirrors,
  and JSONL export through the `vissue` CLI.
- MCP server exposing the same issue operations over stdio.
- Release preparation, package validation, and cross-platform archive wiring.

[0.1.0]: https://github.com/HaoZeke/vissue/releases/tag/v0.1.0
