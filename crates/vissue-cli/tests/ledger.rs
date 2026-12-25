//! A per-issue file holding an op from a later vissue still loads.

#![allow(missing_docs)]

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output};

/// A record from a later vissue, with an op this one does not know.
const FUTURE: &str = "%% deeds-add 9\ndeed-file\n";

fn vissue(root: &Path, args: &[&str]) -> Output {
    let out = Command::new(env!("CARGO_BIN_EXE_vissue"))
        .env("VISSUE_NO_ROUTE", "1")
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
