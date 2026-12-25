//! The board headings that `migrate-ledger` has taken in.
//!
//! An older vissue goes on writing to the board of a split project, and each
//! run of `migrate-ledger` merges the board with the per-issue files. The base
//! of that merge is the heading as the run before took it in. With the heading
//! of the split in its place, a change that the per-issue file has undone since
//! would come back on every later run.
//!
//! `issues/.board.org` keeps these headings, one for each issue whose heading
//! on the board is another than the one its own file starts with. It is an org
//! file with the headings of a board, so git's merge driver merges it by
//! heading. No vissue takes it for an issue, as its name starts with a dot.

use anyhow::{Context, anyhow};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::error::Result;
use crate::ledger::issues_dir;
use crate::model::IssueHeading;
use crate::store::{IssueDoc, replace_file_atomically};

const NAME: &str = ".board.org";

fn path_of(issues_org: &Path) -> PathBuf {
    issues_dir(issues_org).join(NAME)
}

/// The text of the file, or `None` when the project has none.
fn text_of(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        read => Ok(Some(
            read.with_context(|| format!("read {}", path.display()))?,
        )),
    }
}

/// The headings of `issues/.board.org`, by id.
#[derive(Default)]
pub(crate) struct TakenIn {
    path: PathBuf,
    /// The text that is in the file, empty when there is no file.
    text: String,
    headings: BTreeMap<String, IssueHeading>,
}

impl TakenIn {
    /// Read the file beside the marker of `issues_org`, whose text is `board`.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read, or holds what a merge in
    /// git left undecided. A run without it would take old changes in again.
    pub(crate) fn read(issues_org: &Path, board: &str) -> Result<Self> {
        let path = path_of(issues_org);
        let Some(text) = text_of(&path)? else {
            return Ok(Self {
                path,
                ..Self::default()
            });
        };
        let undecided = |what: String| {
            anyhow!(
                "{}: {what}; keep one heading for each issue there, or delete the file: the next run then compares the board with the issues as they were at the split",
                path.display()
            )
        };
        if let Some(line) = conflict_line(&text, board) {
            return Err(undecided(format!("a git conflict marker in line {line}")).into());
        }
        let doc = IssueDoc::parse("board", issues_org.to_path_buf(), &text)
            .map_err(|err| undecided(format!("{err:#}")))?;
        let mut headings = BTreeMap::new();
        for heading in doc.headings {
            let id = heading.id.clone();
            if headings.insert(id.clone(), heading).is_some() {
                return Err(undecided(format!("{id} is there twice")).into());
            }
        }
        Ok(Self {
            path,
            text,
            headings,
        })
    }

    /// The heading of `id` that a run took in last.
    pub(crate) fn heading(&self, id: &str) -> Option<&IssueHeading> {
        self.headings.get(id)
    }

    /// Keep `heading`, which this run takes in. The file of the issue starts
    /// with `copied`, so a heading that is equal to it needs no other place.
    pub(crate) fn take_in(&mut self, heading: &IssueHeading, copied: &IssueHeading) {
        if heading.render() == copied.render() {
            self.forget(&heading.id);
        } else {
            self.headings.insert(heading.id.clone(), heading.clone());
        }
    }

    pub(crate) fn forget(&mut self, id: &str) {
        self.headings.remove(id);
    }

    /// Write the file, with the keywords of `board`, if it has other headings
    /// now.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be written.
    pub(crate) fn write(&self, board: &IssueDoc) -> Result<()> {
        let (open, done) = (&board.keywords.open, &board.keywords.done);
        let mut doc = IssueDoc::empty(&board.project, self.path.clone());
        doc.preamble = format!(
            "#+TITLE: {} issues, as migrate-ledger took them in\n\
             # Each heading is what issues.org had when it was last merged into the\n\
             # file of the issue. The next run looks for changes against it.\n\
             #+TODO: {} | {}",
            board.project,
            open.join(" "),
            done.join(" "),
        );
        doc.headings = self.headings.values().cloned().collect();
        let text = doc.render_string();
        if text == self.text || (self.text.is_empty() && self.headings.is_empty()) {
            return Ok(());
        }
        replace_file_atomically(&self.path, &text)
    }
}

/// The number of the first line in `text` that git put there to mark a
/// conflict. A line that the board has too is what somebody wrote in an issue.
fn conflict_line(text: &str, board: &str) -> Option<usize> {
    let marks = |line: &str| ["<<<<<<< ", ">>>>>>> "].iter().any(|m| line.starts_with(m));
    let mut lines = text.lines().enumerate();
    lines
        .find(|(_, line)| marks(line) && !board.lines().any(|own| own == *line))
        .map(|(at, _)| at + 1)
}

/// Take the heading of `id` out of the file, as a seal does with every
/// plaintext copy of the issue. Returns the file when it had one.
///
/// # Errors
///
/// Returns an error if the file does not parse or cannot be written.
pub(crate) fn strip(issues_org: &Path, project: &str, id: &str) -> Result<Option<PathBuf>> {
    let path = path_of(issues_org);
    let Some(text) = text_of(&path)? else {
        return Ok(None);
    };
    let mut doc = IssueDoc::parse(project, issues_org.to_path_buf(), &text)?;
    let had = doc.headings.len();
    while doc.remove(id).is_some() {}
    if doc.headings.len() == had {
        return Ok(None);
    }
    replace_file_atomically(&path, &doc.render_string())?;
    Ok(Some(path))
}
