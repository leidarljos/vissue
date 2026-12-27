//! Projection: the boards a shared repository shows from other trackers,
//! and the way work goes back to them.
//!
//! A tracker is a directory of org files, so sharing one across machines
//! has meant copying files by hand and a shell script per repository that
//! knew every project by name. This module makes that one declaration and
//! one verb. The repository's `vissue.toml` names its boards:
//!
//! ```toml
//! [[projection.board]]
//! project = "ljos"                        # the project's name on its source
//! source  = "vault"                        # a [layouts.*] name from the user's
//!                                          # config, "self", or a path
//! mirror  = "Software/ljos/issues-mirror.org"
//! inbox   = "Software/ljos/inbox.org"      # optional: `* TODO` headings become issues
//! claims  = "Software/ljos/claims.org"     # optional: `* TODO claim ID as AGENT` lines
//! ```
//!
//! `vissue project` folds each inbox into its source, applies each claims
//! file, and rewrites each mirror; `--check` says which mirrors are stale.
//! A source that is not on this machine is reported and its mirror left as
//! projected, so a delegate can run the same verb and learn what it can do
//! here. `vissue show ID` on an id that lives only in a mirror answers from
//! the mirror and names the inbox to write to.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::Deserialize;

use crate::config::Layout;
use crate::error::Result;
use crate::mirror::{self, Format};
use crate::ops;
use crate::router::Router;
use crate::store;

/// One projected board, as `[[projection.board]]` declares it.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Board {
    /// The project's name on its source tracker.
    pub project: String,
    /// `self`, a `[layouts.*]` name from the user's config, or a path.
    #[serde(default = "self_source")]
    pub source: String,
    /// The mirror file, relative to the repository root.
    pub mirror: PathBuf,
    /// An inbox whose unstamped `* TODO` headings fold into the source.
    #[serde(default)]
    pub inbox: Option<PathBuf>,
    /// A file of `* TODO claim ID as AGENT` and `release` lines to apply.
    #[serde(default)]
    pub claims: Option<PathBuf>,
}

fn self_source() -> String {
    "self".to_string()
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Projection {
    board: Vec<Board>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct File {
    projection: Projection,
}

/// The boards `<root>/vissue.toml` declares; none when it declares none.
///
/// # Errors
///
/// A `vissue.toml` that cannot be read or parsed.
pub fn boards(root: &Path) -> Result<Vec<Board>> {
    let path = root.join("vissue.toml");
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    let parsed: File = toml::from_str(&raw).with_context(|| format!("parse {}", path.display()))?;
    Ok(parsed.projection.board)
}

/// The tracker a board's `source` names, when it is on this machine: the
/// repository's own tracker for `self`, a `[layouts.*]` name from the
/// user's config, else a path that holds a tracker.
#[must_use]
pub fn resolve_source(router: &Router, source: &str) -> Option<Layout> {
    if source == "self" {
        return Some(router.default_layout().clone());
    }
    if let Some(named) = router.named_layout(source) {
        return Some(named.clone());
    }
    // A path source is one on this machine that holds a tracker; a bare
    // layout name the user's config does not know is not a directory here.
    let expanded = if let Some(rest) = source.strip_prefix("~/") {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(rest))?
    } else {
        PathBuf::from(source)
    };
    if !expanded.is_dir() {
        return None;
    }
    let layout = crate::config::layout_at(&expanded).ok()?;
    if !layout.root().join("vissue.toml").is_file() && !layout.projects_dir().is_dir() {
        return None;
    }
    Some(layout)
}

/// What one run of `vissue project` did or found.
#[derive(Debug, Default)]
pub struct Outcome {
    /// One line per step, in order.
    pub lines: Vec<String>,
    /// Files this run rewrote, for the caller to commit.
    pub touched: Vec<PathBuf>,
    /// Mirrors found stale under `--check`.
    pub stale: usize,
    /// Boards whose source is not on this machine.
    pub skipped: usize,
}

/// Run the projection declared under `repo`: fold, claim, mirror, or with
/// `check` only compare each mirror's stamp against its source.
///
/// # Errors
///
/// A board's fold, claim, mirror or check failing; a missing source is not
/// an error, it is reported and skipped.
pub fn project(router: &Router, repo: &Path, check: bool) -> Result<Outcome> {
    let mut out = Outcome::default();
    let boards = boards(repo)?;
    if boards.is_empty() {
        out.lines.push(format!(
            "no [[projection.board]] in {}; nothing to project",
            repo.join("vissue.toml").display()
        ));
        return Ok(out);
    }
    for board in &boards {
        let mirror_path = repo.join(&board.mirror);
        let Some(source) = resolve_source(router, &board.source) else {
            out.skipped += 1;
            out.lines.push(format!(
                "{}: source {} is not on this seat; {} stays as projected",
                board.project,
                board.source,
                board.mirror.display()
            ));
            continue;
        };
        let projects = vec![board.project.clone()];
        if check {
            if mirror_path.exists() {
                let verdict = mirror::check(&source, &mirror_path, &projects)?;
                if !verdict.fresh {
                    out.stale += 1;
                }
                out.lines
                    .push(format!("{}: {}", board.project, verdict.report.trim_end()));
            } else {
                out.stale += 1;
                out.lines.push(format!(
                    "{}: {} does not exist yet",
                    board.project,
                    board.mirror.display()
                ));
            }
            continue;
        }
        if let Some(inbox) = &board.inbox {
            let inbox_path = repo.join(inbox);
            if inbox_path.exists() {
                let folded = ops::fold(&source, &inbox_path, &board.project)?;
                out.lines
                    .push(format!("{}: {}", board.project, folded.trim_end()));
                out.touched.push(inbox_path);
            }
        }
        if let Some(claims) = &board.claims {
            let claims_path = repo.join(claims);
            if claims_path.exists() && apply_claims(&source, &claims_path, &mut out.lines)? {
                out.touched.push(claims_path);
            }
        }
        let text = mirror::render(&source, &projects, Format::Org, None)?;
        if let Some(parent) = mirror_path.parent() {
            fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        }
        store::replace_file_atomically(&mirror_path, &text)?;
        out.lines.push(format!(
            "{}: wrote {}",
            board.project,
            board.mirror.display()
        ));
        out.touched.push(mirror_path);
    }
    Ok(out)
}

/// Apply the unstamped lines of a claims file to the source and stamp them
/// in place. Returns whether the file changed.
fn apply_claims(source: &Layout, path: &Path, lines: &mut Vec<String>) -> Result<bool> {
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let mut changed = false;
    let mut rewritten = Vec::new();
    for line in text.lines() {
        let stamped = if let Some(rest) = line.strip_prefix("* TODO claim ") {
            match rest.rsplit_once(" as ") {
                Some((issue, agent)) => {
                    let result = ops::claim_as(source, issue.trim(), false, agent.trim())
                        .map_or_else(|e| format!("FAILED {e}"), |ok| ok.trim().to_string());
                    lines.push(format!("claim {issue} as {agent}: {result}"));
                    Some(format!(
                        "* DONE claim {} as {} :: {result}",
                        issue.trim(),
                        agent.trim()
                    ))
                }
                None => None,
            }
        } else if let Some(rest) = line.strip_prefix("* TODO release ") {
            match rest.rsplit_once(" as ") {
                Some((issue, agent)) => {
                    let result = ops::update(source, issue.trim(), Some("TODO"), None, None, None)
                        .map_or_else(|e| format!("FAILED {e}"), |ok| ok.report);
                    lines.push(format!("release {issue} as {agent}: {result}"));
                    Some(format!(
                        "* DONE release {} as {} :: {result}",
                        issue.trim(),
                        agent.trim()
                    ))
                }
                None => None,
            }
        } else if let Some(rest) = line.strip_prefix("* TODO done ") {
            // A seat without the source closes its ticket through the file;
            // the state moves and the claim releases as an update would.
            match rest.rsplit_once(" as ") {
                Some((issue, agent)) => {
                    let result = ops::update(source, issue.trim(), Some("DONE"), None, None, None)
                        .map_or_else(|e| format!("FAILED {e}"), |ok| ok.report);
                    lines.push(format!("done {issue} as {agent}: {result}"));
                    Some(format!(
                        "* DONE done {} as {} :: {result}",
                        issue.trim(),
                        agent.trim()
                    ))
                }
                None => None,
            }
        } else {
            None
        };
        match stamped {
            Some(s) => {
                changed = true;
                rewritten.push(s);
            }
            None => rewritten.push(line.to_string()),
        }
    }
    if changed {
        let mut body = rewritten.join("\n");
        body.push('\n');
        store::replace_file_atomically(path, &body)?;
    }
    Ok(changed)
}

struct Projected {
    board: Board,
    path: PathBuf,
    offset: usize,
    org: String,
}

/// Search every mirror before considering a pending entry on any board.
/// A reader can have both an updated mirror and a copy of an old inbox.
fn projected(repo: &Path, id: &str) -> Option<Projected> {
    let boards = boards(repo).ok()?;
    for board in &boards {
        let path = repo.join(&board.mirror);
        if let Ok(text) = fs::read_to_string(&path)
            && let Some((offset, org)) = mirror_heading(&text, id)
        {
            return Some(Projected {
                board: board.clone(),
                path,
                offset,
                org,
            });
        }
    }
    for board in boards {
        let Some(inbox) = &board.inbox else {
            continue;
        };
        let path = repo.join(inbox);
        if let Ok(text) = fs::read_to_string(&path)
            && let Some((offset, org)) = ops::pending_heading(&text, id)
        {
            return Some(Projected {
                board,
                path,
                offset,
                org,
            });
        }
    }
    None
}

/// The mirror gives each issue one extra star under its project.
fn mirror_heading(text: &str, id: &str) -> Option<(usize, String)> {
    let lines: Vec<&str> = text.lines().collect();
    let mut scan = crate::org::OrgScan::new();
    let mut start = None;
    let mut matched = false;
    let mut drawer = false;
    let mut end = lines.len();
    for (i, line) in lines.iter().enumerate() {
        if scan.observe(line) {
            continue;
        }
        if line.starts_with("** ") || line.starts_with("* ") {
            if matched {
                end = i;
                break;
            }
            start = line.starts_with("** ").then_some(i);
            drawer = false;
        } else if start.is_some() && !matched {
            let field = line.trim();
            if field == ":PROPERTIES:" {
                drawer = true;
            } else if field == ":END:" || line.starts_with("***") {
                start = None;
                drawer = false;
            } else if drawer && field.strip_prefix(":ID:").is_some_and(|s| s.trim() == id) {
                matched = true;
            }
        }
    }
    if !matched {
        return None;
    }
    let start = start?;
    // Promote the issue and its subheadings by one level. Stars in
    // emphasis, examples and code are part of the text.
    let mut scan = crate::org::OrgScan::new();
    let block: Vec<_> = lines[start..end]
        .iter()
        .map(|&line| {
            if scan.observe(line) || !crate::org::is_headline(line) {
                line
            } else {
                &line[1..]
            }
        })
        .collect();
    Some((start, block.join("\n").trim_end().to_string() + "\n"))
}

/// Read a projected heading, including work filed here before its first fold.
/// The board tells a reader without the source where to write.
#[must_use]
pub fn find_in_mirrors(repo: &Path, id: &str) -> Option<(Board, String)> {
    projected(repo, id).map(|hit| (hit.board, hit.org))
}

/// Read the title from the same heading a projected card displays.
#[must_use]
pub fn projected_title(org: &str) -> String {
    let line = org
        .lines()
        .next()
        .unwrap_or_default()
        .trim_start_matches('*');
    let keywords = crate::org::todo_keywords_from_preamble("");
    let bits = crate::org::parse_headline_bits(line, &keywords);
    let (title, _) = crate::model::split_headline_tags(bits.rest);
    crate::org::split_statistics_cookies(&title).0
}

/// Describe a read-only projection with its actual file and line numbers.
///
/// # Errors
///
/// The ID is absent from the projections or its heading cannot be parsed.
pub fn projected_detail(repo: &Path, id: &str) -> Result<crate::views::IssueDetail> {
    let missing = || crate::error::Error::IssueNotFound { id: id.to_string() };
    let hit = projected(repo, id).ok_or_else(missing)?;
    let doc = store::IssueDoc::parse(&hit.board.project, hit.path, &hit.org)?;
    let mut heading = doc
        .headings
        .into_iter()
        .find(|h| h.id == id)
        .ok_or_else(missing)?;
    heading.line_start += hit.offset;
    heading.line_end += hit.offset;
    let record = crate::views::IssueRec {
        project: hit.board.project,
        heading,
        path: doc.path,
        tag_settings: doc.tag_settings,
    };
    crate::catalog::CatalogService::from_recs(&[record]).detail(id)
}

/// The one line a reader of a projected issue needs beside the heading.
#[must_use]
pub fn projected_note(board: &Board) -> String {
    match &board.inbox {
        Some(inbox) => format!(
            "read-only projection of {} from {}; write discovered work to {}",
            board.project,
            board.source,
            inbox.display()
        ),
        None => format!(
            "read-only projection of {} from {}; it takes no work back",
            board.project, board.source
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_mirror_precedes_pending_work_and_only_the_drawer_id_counts() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(
            root.join("vissue.toml"),
            r#"[[projection.board]]
project = "alpha"
mirror = "missing.org"
inbox = "inbox.org"
[[projection.board]]
project = "beta"
mirror = "later.org"
"#,
        )
        .unwrap();
        let pending = "* TODO [#B] New\n:PROPERTIES:\n:ID: alpha-new1\n:END:\nMore.\n";
        let inbox = format!(
            "#+begin_src text\n* TODO Example\n:PROPERTIES:\n:ID: alpha-fake\n:END:\n#+end_src\n\
             * DONE Folded\n:VISSUE_ID: alpha-old1\n:PROPERTIES:\n:ID: alpha-old1\n:END:\n\
             * TODO Stamped\n:VISSUE_ID: alpha-old2\n:PROPERTIES:\n:ID: alpha-old2\n:END:\n\
             * TODO No drawer\n:ID: alpha-body\n\
             {pending}* TODO Another\n:PROPERTIES:\n:ID: alpha-new2\n:END:\n"
        );
        fs::write(root.join("inbox.org"), &inbox).unwrap();
        let (board, heading) = find_in_mirrors(root, "alpha-new1").unwrap();
        assert_eq!(board.project, "alpha");
        assert_eq!(heading, pending);
        for id in ["alpha-fake", "alpha-old1", "alpha-old2", "alpha-body"] {
            assert!(find_in_mirrors(root, id).is_none(), "{id}");
        }
        fs::write(
            root.join("later.org"),
            "* beta\n** DONE Moved\n:PROPERTIES:\n:ID: alpha-new1\n:END:\n",
        )
        .unwrap();
        let (board, heading) = find_in_mirrors(root, "alpha-new1").unwrap();
        assert_eq!(board.project, "beta");
        assert_eq!(
            heading,
            "* DONE Moved\n:PROPERTIES:\n:ID: alpha-new1\n:END:\n"
        );
        let detail = projected_detail(root, "alpha-new1").unwrap();
        assert_eq!(detail.state, "DONE");
        assert!(detail.file.ends_with("later.org:2-5"));
        assert_eq!(fs::read_to_string(root.join("inbox.org")).unwrap(), inbox);
    }

    #[test]
    fn a_board_is_read_from_the_repository_config() {
        let dir = std::env::temp_dir().join(format!("vissue-proj-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("vissue.toml"),
            "prefix = \"Issues\"\n\n[[projection.board]]\nproject = \"surf\"\nmirror = \"Software/surf/issues-mirror.org\"\n\n[[projection.board]]\nproject = \"ljos\"\nsource = \"vault\"\nmirror = \"Software/ljos/issues-mirror.org\"\ninbox = \"Software/ljos/inbox.org\"\n",
        )
        .unwrap();
        let boards = boards(&dir).unwrap();
        assert_eq!(boards.len(), 2);
        assert_eq!(boards[1].source, "vault");
        assert_eq!(
            boards[1].inbox.as_deref(),
            Some(Path::new("Software/ljos/inbox.org"))
        );
        assert_eq!(
            boards[0].source, "self",
            "a board with no source is this tracker's"
        );
        // A projected id answers from the mirror and names the inbox; the
        // surf mirror, listed first and without the id, is passed over.
        fs::create_dir_all(dir.join("Software/surf")).unwrap();
        fs::write(
            dir.join("Software/surf/issues-mirror.org"),
            "#+TITLE: vissue mirror\n\n* surf\n** TODO [#B] Unrelated\n:PROPERTIES:\n:ID:         surf-aaaa\n:END:\n",
        )
        .unwrap();
        fs::create_dir_all(dir.join("Software/ljos")).unwrap();
        fs::write(
            dir.join("Software/ljos/issues-mirror.org"),
            "#+TITLE: vissue mirror\n# SYNC: digest=1 generation=1\n\n* ljos\n** TODO [#A] The seat under a herd :task:\n:PROPERTIES:\n:ID:         ljos-kcd6\n:END:\n\nBody line.\n** DONE [#C] Another\n:PROPERTIES:\n:ID:         ljos-zzzz\n:END:\n",
        )
        .unwrap();
        let (board, text) = find_in_mirrors(&dir, "ljos-kcd6").expect("found in the mirror");
        assert_eq!(board.project, "ljos");
        assert!(
            text.starts_with("* TODO [#A] The seat under a herd"),
            "{text}"
        );
        assert!(text.contains("Body line."), "{text}");
        assert!(!text.contains("Another"), "{text}");
        assert!(projected_note(&board).contains("Software/ljos/inbox.org"));
        assert!(find_in_mirrors(&dir, "ljos-none").is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_create_on_a_projected_board_lands_in_its_inbox_and_folds_with_its_id() {
        let source = tempfile::tempdir().unwrap();
        let src = Layout::new(source.path(), "Issues");
        fs::create_dir_all(src.projects_dir()).unwrap();
        let quiet = crate::ops::CreateOpts {
            quiet: true,
            ..Default::default()
        };
        let parent = crate::ops::create(&src, "gamma", "the parent", quiet)
            .unwrap()
            .trim()
            .to_string();

        let seat = tempfile::tempdir().unwrap();
        let here = Layout::new(seat.path(), "Issues");
        fs::create_dir_all(here.projects_dir()).unwrap();
        fs::write(
            seat.path().join("vissue.toml"),
            "prefix = \"Issues\"\n\n[[projection.board]]\nproject = \"gamma\"\nsource = \"vault\"\nmirror = \"share/gamma-mirror.org\"\ninbox = \"share/inbox.org\"\n",
        )
        .unwrap();
        let share = seat.path().join("share");
        fs::create_dir_all(&share).unwrap();
        fs::write(
            share.join("gamma-mirror.org"),
            format!("* TODO the parent\n:PROPERTIES:\n:ID:         {parent}\n:END:\n"),
        )
        .unwrap();
        let child = crate::ops::create(
            &here,
            "gamma",
            "a child found on the seat",
            crate::ops::CreateOpts {
                quiet: true,
                parent: Some(&parent),
                issue_type: Some("bug"),
                priority: Some('A'),
                tags: Some("plugin"),
                body: Some("Found while reading."),
                ..Default::default()
            },
        )
        .unwrap()
        .trim()
        .to_string();
        assert!(child.starts_with("gamma-"), "{child}");
        let inbox = fs::read_to_string(share.join("inbox.org")).unwrap();
        assert!(
            inbox.contains("* TODO [#A] a child found on the seat :bug:plugin:"),
            "{inbox}"
        );
        assert!(inbox.contains(&format!(":PARENT:     {parent}")), "{inbox}");

        let folded = crate::ops::fold(&src, &share.join("inbox.org"), "gamma").unwrap();
        assert!(folded.contains(&child), "{folded}");
        let issues = fs::read_to_string(src.project_issues_path("gamma")).unwrap();
        let at = issues.find("a child found on the seat").expect("folded");
        let heading = &issues[at..];
        assert!(
            heading.contains(&format!(":ID:         {child}")),
            "{heading}"
        );
        assert!(
            heading.contains(&format!(":PARENT:     {parent}")),
            "{heading}"
        );
        assert!(heading.contains("Found while reading."), "{heading}");
        assert!(
            issues.contains("[#A] a child found on the seat"),
            "{issues}"
        );
        let stamped = fs::read_to_string(share.join("inbox.org")).unwrap();
        assert!(
            stamped.contains(&format!(":VISSUE_ID: {child}")),
            "{stamped}"
        );
    }

    #[test]
    fn a_projection_folds_claims_and_mirrors_then_checks_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), "Software");
        fs::create_dir_all(layout.projects_dir()).unwrap();
        let quiet = crate::ops::CreateOpts {
            quiet: true,
            ..Default::default()
        };
        let first = crate::ops::create(&layout, "alpha", "first", quiet)
            .unwrap()
            .trim()
            .to_string();
        let second = crate::ops::create(&layout, "alpha", "second", quiet)
            .unwrap()
            .trim()
            .to_string();
        fs::write(
            dir.path().join("vissue.toml"),
            "prefix = \"Software\"\n\n[[projection.board]]\nproject = \"alpha\"\nmirror = \"share/alpha-mirror.org\"\ninbox = \"share/inbox.org\"\nclaims = \"share/claims.org\"\n\n[[projection.board]]\nproject = \"beta\"\nsource = \"/nonexistent/tracker\"\nmirror = \"share/beta.org\"\n",
        )
        .unwrap();
        let share = dir.path().join("share");
        fs::create_dir_all(&share).unwrap();
        fs::write(
            share.join("inbox.org"),
            "* TODO found while reading\nBody.\n",
        )
        .unwrap();
        fs::write(
            share.join("claims.org"),
            format!(
                "* TODO claim {first} as brio\n* TODO release {first} as brio\n* TODO done {second} as brio\n* TODO claim alpha-none as brio\n* TODO claim without an agent\nplain line\n"
            ),
        )
        .unwrap();
        let router = Router::unrouted(layout.clone());

        let before = project(&router, dir.path(), true).unwrap();
        assert_eq!(before.stale, 1, "{:?}", before.lines);
        assert_eq!(before.skipped, 1, "the absent source is skipped");
        assert!(
            before
                .lines
                .iter()
                .any(|l| l.contains("does not exist yet"))
        );

        let run = project(&router, dir.path(), false).unwrap();
        assert_eq!(run.skipped, 1);
        assert!(
            run.touched
                .iter()
                .any(|p| p.ends_with("share/alpha-mirror.org")),
            "{:?}",
            run.touched
        );
        assert!(run.touched.iter().any(|p| p.ends_with("share/claims.org")));
        let claims = fs::read_to_string(share.join("claims.org")).unwrap();
        assert!(
            claims.contains(&format!("* DONE claim {first} as brio ::")),
            "{claims}"
        );
        assert!(
            claims.contains(&format!("* DONE release {first} as brio ::")),
            "{claims}"
        );
        assert!(
            claims.contains(&format!("* DONE done {second} as brio ::")),
            "{claims}"
        );
        assert!(
            claims.contains("* DONE claim alpha-none as brio :: FAILED"),
            "{claims}"
        );
        assert!(
            claims.contains("* TODO claim without an agent"),
            "a line with no agent stays"
        );
        assert!(claims.contains("plain line"));
        let mirror = fs::read_to_string(share.join("alpha-mirror.org")).unwrap();
        assert!(mirror.contains("first"), "{mirror}");
        assert!(
            mirror.contains("found while reading"),
            "the inbox folded in: {mirror}"
        );

        let after = project(&router, dir.path(), true).unwrap();
        assert_eq!(after.stale, 0, "{:?}", after.lines);

        let empty = tempfile::tempdir().unwrap();
        let none = project(&router, empty.path(), false).unwrap();
        assert!(
            none.lines[0].contains("nothing to project"),
            "{:?}",
            none.lines
        );

        let here = dir.path().to_str().unwrap();
        assert!(
            resolve_source(&router, here).is_some(),
            "a path holding a tracker"
        );
        assert!(resolve_source(&router, empty.path().to_str().unwrap()).is_none());
        assert!(resolve_source(&router, "self").is_some());
        let board = &boards(dir.path()).unwrap()[1];
        assert!(projected_note(board).contains("takes no work back"));
    }
}
