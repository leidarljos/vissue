//! A per-issue file holding an op from a later vissue still loads.

#![allow(missing_docs)]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

/// A record from a later vissue, with an op this one does not know.
const FUTURE: &str = "%% deeds-add 9\ndeed-file\n";

fn vissue(root: &Path, args: &[&str]) -> Output {
    let out = Command::new(env!("CARGO_BIN_EXE_vissue"))
        .env("VISSUE_NO_ROUTE", "1")
        .env("VISSUE_CACHE_DIR", root.join("cache"))
        .args(["--root", root.to_str().unwrap()])
        .args(args)
        .output()
        .expect("run vissue");
    assert!(
        out.status.success(),
        "vissue {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn warnings(out: &Output) -> Vec<String> {
    String::from_utf8_lossy(&out.stderr)
        .lines()
        .filter(|line| line.starts_with("[warn]"))
        .map(str::to_string)
        .collect()
}

fn append(path: &Path, text: &str) {
    let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(text.as_bytes()).unwrap();
}

#[test]
fn an_op_from_a_later_vissue_warns_once_and_stays_as_written() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let stdout = |out: &Output| String::from_utf8_lossy(&out.stdout).trim().to_string();
    let first = stdout(&vissue(root, &["q", "-p", "sample", "First"]));
    let second = stdout(&vissue(root, &["q", "-p", "sample", "Second"]));
    vissue(root, &["migrate-ledger"]);
    let issues = root.join("Software/sample/issues");
    let first_file = issues.join(format!("{first}.org"));
    let second_file = issues.join(format!("{second}.org"));
    append(&first_file, &format!("{FUTURE}{FUTURE}%% state 4\nDONE\n"));
    append(&second_file, FUTURE);
    let written = fs::read(&first_file).unwrap();

    let shown = vissue(root, &["show", &first]);
    let card = stdout(&shown);
    assert!(card.contains("State:    DONE"), "{card}");
    let said = warnings(&shown);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("deeds-add"), "{said:?}");
    assert_eq!(fs::read(&first_file).unwrap(), written);

    let noted = vissue(root, &["note", &first, "after the later op"]);
    assert_eq!(warnings(&noted).len(), 1, "{:?}", warnings(&noted));
    let grown = fs::read(&first_file).unwrap();
    assert!(grown.starts_with(&written), "the file was rewritten");
    let shown = stdout(&vissue(root, &["show", &first]));
    assert!(shown.contains("after the later op"), "{shown}");
}

/// A real tracker log carried an org `:LOGBOOK:` line.
/// That line is not a record.
/// The read skips it, names the file and the line, and keeps the records after it.
/// A later write still appends only records.
#[test]
fn a_logbook_line_in_the_ledger_does_not_stop_search_list_or_show() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let stdout = |out: &Output| String::from_utf8_lossy(&out.stdout).trim().to_string();
    let first = stdout(&vissue(root, &["q", "-p", "sample", "First"]));
    let second = stdout(&vissue(root, &["q", "-p", "sample", "Second"]));
    vissue(root, &["migrate-ledger"]);
    let issues = root.join("Software/sample/issues");
    let first_file = issues.join(format!("{first}.org"));
    // The line a real log held is indented, so it is not the legacy drawer opener the folder already knows, and it is not a record.
    append(&first_file, " :LOGBOOK:\n%% state 4\nDONE\n");
    let written = fs::read(&first_file).unwrap();
    let text = String::from_utf8(written.clone()).unwrap();
    let line_no = text
        .lines()
        .position(|line| line.trim() == ":LOGBOOK:")
        .unwrap()
        + 1;
    let named = format!("{}:{line_no}:", first_file.display());

    let found = vissue(root, &["search", "First"]);
    let hits = stdout(&found);
    assert!(hits.contains(&first), "{hits}");
    assert!(hits.contains("DONE"), "{hits}");
    let said = warnings(&found);
    assert!(
        said.iter().any(|line| line.contains(&named)),
        "warning {said:?} did not name {named}"
    );

    let listed = stdout(&vissue(root, &["list"]));
    assert!(listed.contains(&first), "{listed}");
    assert!(listed.contains(&second), "{listed}");
    assert!(listed.contains("DONE"), "{listed}");

    let shown = vissue(root, &["show", &first]);
    let card = stdout(&shown);
    assert!(card.contains("State:    DONE"), "{card}");
    assert!(
        warnings(&shown).iter().any(|line| line.contains(&named)),
        "{:?}",
        warnings(&shown)
    );
    let other = stdout(&vissue(root, &["show", &second]));
    assert!(other.contains("State:"), "{other}");
    assert!(!other.contains("State:    DONE"), "{other}");

    let noted = vissue(root, &["note", &first, "after the logbook line"]);
    let grown = fs::read(&first_file).unwrap();
    assert!(grown.starts_with(&written), "the file was rewritten");
    let added = String::from_utf8(grown[written.len()..].to_vec()).unwrap();
    assert!(!added.contains(":LOGBOOK:"), "{added}");
    assert!(added.contains("%% "), "{added}");
    assert_eq!(warnings(&noted).len(), 1, "{:?}", warnings(&noted));
    let shown = stdout(&vissue(root, &["show", &first]));
    assert!(shown.contains("after the logbook line"), "{shown}");
}

/// The org files in `dir`.
fn org_files(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "org"))
        .collect()
}

fn set_modified(path: &Path, at: SystemTime) {
    let file = fs::OpenOptions::new().append(true).open(path).unwrap();
    file.set_modified(at).unwrap();
}

/// A create takes the ids that are taken from file names, and a write opens
/// the file of the issue it changes. Here every other per-issue file and a
/// document stop being text, with the stamps they had when they were folded,
/// so a command that opens one of them fails.
#[test]
fn a_create_and_a_note_open_no_other_issue_and_no_document() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let stdout = |out: &Output| String::from_utf8_lossy(&out.stdout).trim().to_string();
    let parent = stdout(&vissue(root, &["q", "-p", "sample", "Parent"]));
    for project in ["sample", "acme", "gpridge"] {
        for title in ["One", "Two"] {
            vissue(root, &["q", "-p", project, title]);
        }
    }
    vissue(root, &["migrate-ledger"]);
    let project = |name: &str| root.join("Software").join(name);
    let plan = project("acme").join("plan.org");
    fs::write(&plan, "* Plan\n:PROPERTIES:\n:ID: plan-a\n:END:\n").unwrap();
    let mut others = vec![plan];
    for name in ["sample", "acme", "gpridge"] {
        others.extend(org_files(&project(name).join("issues")));
    }
    let an_hour_ago = SystemTime::now() - Duration::from_secs(3600);
    for file in &others {
        set_modified(file, an_hour_ago);
    }
    let listed = stdout(&vissue(root, &["list"]));
    assert_eq!(listed.lines().count(), 7, "{listed}");
    others.retain(|file| !file.ends_with(format!("{parent}.org")));
    for file in &others {
        let length = fs::read(file).unwrap().len();
        fs::write(file, vec![0xff; length]).unwrap();
        set_modified(file, an_hour_ago);
    }

    let body = format!("Follows [[id:{parent}]].");
    let create = ["create", "-p", "sample", "Child", "--quiet"];
    let child = stdout(&vissue(
        root,
        &[&create[..], &["--parent", &parent, "--body", &body]].concat(),
    ));
    vissue(root, &["note", &child, "still one file"]);
    let shown = stdout(&vissue(root, &["show", &child]));
    assert!(shown.contains(&parent), "{shown}");
    assert!(shown.contains("still one file"), "{shown}");
    assert_eq!(stdout(&vissue(root, &["list"])).lines().count(), 8);

    // Without the folded copies the files have to be opened, and that fails.
    let opened = Command::new(env!("CARGO_BIN_EXE_vissue"))
        .env("VISSUE_NO_ROUTE", "1")
        .env("VISSUE_NO_CACHE", "1")
        .args(["--root", root.to_str().unwrap(), "list"])
        .output()
        .expect("run vissue");
    assert!(!opened.status.success(), "{}", stdout(&opened));
}

/// `check` exits non-zero over a record whose count does not fit and names
/// the file, the line and both counts, and so does a read on its way. After
/// `normalize` neither has anything to say.
#[test]
fn check_fails_over_a_wrong_count_until_normalize_writes_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let stdout = |out: &Output| String::from_utf8_lossy(&out.stdout).trim().to_string();
    let id = stdout(&vissue(root, &["q", "-p", "sample", "First"]));
    vissue(root, &["migrate-ledger"]);
    vissue(root, &["check"]);
    let file = root.join(format!("Software/sample/issues/{id}.org"));
    append(&file, "%% log 90\n- Noted by a\n%% state 4\nDONE\n");
    let line = fs::read_to_string(&file)
        .unwrap()
        .lines()
        .position(|line| line == "%% log 90")
        .unwrap()
        + 1;
    let named = format!(
        "{}:{line}: the log record says 90 bytes and has 12",
        file.display()
    );

    let shown = vissue(root, &["show", &id]);
    let card = stdout(&shown);
    assert!(card.contains("State:    DONE"), "{card}");
    assert!(card.contains("Noted by a"), "{card}");
    let said = warnings(&shown);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains(&named), "{said:?} does not name {named}");

    let checked = Command::new(env!("CARGO_BIN_EXE_vissue"))
        .env("VISSUE_NO_ROUTE", "1")
        .args(["--root", root.to_str().unwrap(), "check"])
        .output()
        .expect("run vissue");
    assert!(!checked.status.success(), "check passed the wrong count");
    let report = stdout(&checked);
    assert!(report.contains(&named), "{report} does not name {named}");
    assert!(report.contains("1 error(s)"), "{report}");

    let planned = stdout(&vissue(root, &["normalize", "-p", "sample", "--dry-run"]));
    assert!(planned.contains("would mend"), "{planned}");
    vissue(root, &["normalize", "-p", "sample"]);
    assert!(warnings(&vissue(root, &["check"])).is_empty());
    let shown = vissue(root, &["show", &id]);
    assert_eq!(stdout(&shown), card);
    assert!(warnings(&shown).is_empty(), "{:?}", warnings(&shown));
}

#[test]
fn migrate_ledger_splits_the_project_it_is_given() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    vissue(root, &["q", "-p", "sample", "First"]);
    vissue(root, &["q", "-p", "other", "Second"]);
    let out = vissue(root, &["migrate-ledger", "--project", "sample"]);
    let said = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(said.contains("sample: 1 issue(s)"), "{said}");
    assert!(!said.contains("other"), "{said}");
    assert!(root.join("Software/sample/issues/.ledger").is_file());
    assert!(!root.join("Software/other/issues").exists());
}

/// Two trackers, the second one named by a route, and the projects of both
/// with an issue each. The commands run with the route in force.
struct Routed {
    dir: tempfile::TempDir,
}

impl Routed {
    fn new() -> Self {
        let routed = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        for tracker in ["notes", "work"] {
            fs::create_dir_all(routed.path(tracker).join("Software")).unwrap();
        }
        let config = format!(
            "[layouts.work]\nroot = \"{}\"\n\n[routes]\nparser = \"work\"\n",
            routed.path("work").display()
        );
        fs::write(routed.path("config.toml"), config).unwrap();
        for project in ["sample", "parser"] {
            let filed = routed.run(true, &["q", "-p", project, "An issue"]);
            assert!(filed.status.success(), "{filed:?}");
        }
        routed
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Run `args` on the first tracker, named with `--root` or by the
    /// environment alone.
    fn run(&self, named: bool, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_vissue"));
        command
            .env_remove("VISSUE_NO_ROUTE")
            .env_remove("ISSUE_ROOT")
            .env("VISSUE_CONFIG", self.path("config.toml"))
            .env("VISSUE_CACHE_DIR", self.path("cache"))
            .env("VISSUE_AGENT", "alice");
        if named {
            command.arg("--root").arg(self.path("notes"));
        } else {
            command.env("VISSUE_ROOT", self.path("notes"));
        }
        command.args(args).output().expect("run vissue")
    }

    /// The text of every org file and marker of `tracker`, by path.
    fn text(&self, tracker: &str) -> Vec<(PathBuf, String)> {
        let mut found = Vec::new();
        let mut dirs = vec![self.path(tracker)];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_none_or(|ext| ext != "lock") {
                    let text = fs::read_to_string(&path).unwrap();
                    found.push((path, text));
                }
            }
        }
        found.sort();
        found
    }
}

/// A route sends a project to its tracker whatever `--root` says. A command
/// over whole trackers has no project to send, so it writes to the tracker it
/// was given and leaves the one a route names alone.
#[test]
fn a_rewrite_of_whole_trackers_keeps_to_the_root_it_is_given() {
    let trackers = Routed::new();
    let board = trackers.path("work").join("Software/parser/issues.org");
    let id = fs::read_to_string(&board)
        .unwrap()
        .lines()
        .find_map(|line| line.trim().strip_prefix(":ID:"))
        .unwrap()
        .trim()
        .to_string();
    let claimed = trackers.run(true, &["claim", &id]);
    assert!(claimed.status.success(), "{claimed:?}");
    // A property under its old name, which `normalize` moves.
    let old = fs::read_to_string(&board)
        .unwrap()
        .replace(":ID:", ":EFFORT: 1h\n:ID:");
    fs::write(&board, old).unwrap();
    let before = trackers.text("work");

    let rewrites = [
        &["normalize"][..],
        &["release", "--holder", "alice"],
        &["migrate-ledger"],
    ];
    for args in rewrites {
        let out = trackers.run(true, args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        assert_eq!(trackers.text("work"), before, "{args:?}");
    }
    assert!(
        trackers
            .path("notes/Software/sample/issues/.ledger")
            .is_file()
    );

    // With the root from the environment alone each command covers both, and
    // says which tracker a report is about.
    let mut last = before;
    for args in rewrites {
        let out = trackers.run(false, args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        let said = String::from_utf8_lossy(&out.stdout).to_string();
        for tracker in ["notes", "work"] {
            let heading = format!("{}:", trackers.path(tracker).join("Software").display());
            assert!(said.lines().any(|line| line == heading), "{said}");
        }
        let text = trackers.text("work");
        assert_ne!(text, last, "{args:?}");
        last = text;
    }
    assert!(
        trackers
            .path("work/Software/parser/issues/.ledger")
            .is_file()
    );
}

/// One tracker with a clash does not keep the next from its turn, and the
/// error names what was written.
#[test]
fn a_clash_in_one_tracker_leaves_the_report_of_the_others() {
    let trackers = Routed::new();
    let split = trackers.run(true, &["migrate-ledger"]);
    assert!(split.status.success(), "{split:?}");
    // The same title changes on the board and in the ledger.
    let board = trackers.path("notes/Software/sample/issues.org");
    let text = fs::read_to_string(&board).unwrap();
    fs::write(&board, text.replace("An issue", "Named on the board")).unwrap();
    let file = org_files(&trackers.path("notes/Software/sample/issues")).remove(0);
    append(&file, "%% title 19\nNamed in the ledger\n");

    let out = trackers.run(false, &["migrate-ledger"]);
    assert!(!out.status.success(), "{out:?}");
    let said = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(said.contains("stay as they are"), "{said}");
    assert!(said.contains("parser: 1 issue(s)"), "{said}");
    assert!(
        trackers
            .path("work/Software/parser/issues/.ledger")
            .is_file()
    );
}

#[test]
fn a_create_names_the_file_it_wrote() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let said = |title: &str| {
        let out = vissue(root, &["create", "-p", "sample", title]);
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        let file = text.lines().find_map(|line| line.strip_prefix("file: "));
        PathBuf::from(file.unwrap())
    };
    assert_eq!(
        said("On the board"),
        root.join("Software/sample/issues.org")
    );
    vissue(root, &["migrate-ledger"]);
    let file = said("In a file of its own");
    assert!(
        file.starts_with(root.join("Software/sample/issues")),
        "{file:?}"
    );
    let text = fs::read_to_string(&file).unwrap();
    assert!(text.contains("In a file of its own"), "{text}");
}

/// A create in a split project folds no issue of it. With every other file
/// unreadable and no folded copies it still writes the new one, under the
/// preamble of the board.
#[test]
fn a_create_in_a_split_project_folds_no_issue() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for title in ["One", "Two"] {
        vissue(root, &["q", "-p", "sample", title]);
    }
    vissue(root, &["migrate-ledger"]);
    let project = root.join("Software/sample");
    for file in org_files(&project.join("issues")) {
        let length = fs::read(&file).unwrap().len();
        fs::write(file, vec![0xff; length]).unwrap();
    }

    let out = Command::new(env!("CARGO_BIN_EXE_vissue"))
        .env("VISSUE_NO_ROUTE", "1")
        .env("VISSUE_NO_CACHE", "1")
        .args(["--root", root.to_str().unwrap()])
        .args(["create", "-p", "sample", "Three", "--quiet"])
        .output()
        .expect("run vissue");
    assert!(out.status.success(), "{out:?}");
    let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let text = fs::read_to_string(project.join("issues").join(format!("{id}.org"))).unwrap();
    assert!(text.contains("] Three"), "{text}");
    let board = fs::read_to_string(project.join("issues.org")).unwrap();
    let preamble = board.split("\n* ").next().unwrap().trim_end();
    assert!(text.starts_with(preamble), "{text}");
}
