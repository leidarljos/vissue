//! The `console` blocks of the guides show what the program prints.
//!
//! A page is played from top to bottom in one shell, in a home and a tracker
//! of its own. What each `$ ` line prints is compared with the lines below it.
//! After a change in a page or in the program, write the output into the page
//! and read the diff:
//!
//! ```console
//! $ REWRITE_PAGES=1 cargo test -p vissue-cli --test console_blocks
//! ```
//!
//! A page says the rest in its own source, in places that no export prints:
//!
//! - `# $ COMMAND` runs a command that readers do not see, for set-up.
//! - `# file: PATH` above a block writes the block to that file, so that the
//!   configuration on the page is the one its commands read.
//! - `# not run: REASON` above a block leaves the block as it is written.
//!
//! A section with a command that fails says `exits N` in its text. The
//! commands need `jq` and `diff`.

#![cfg(unix)]
#![allow(missing_docs)]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use chrono::{NaiveDate, TimeDelta, Utc};
use regex::{Captures, Regex};
use vissue_core::config::{DEFAULT_PREFIX, Layout};
use vissue_tui::{App, view::render_plain};

const AGENT: &str = "you@laptop";
const CONSOLE: &str = "#+begin_src console";
const END: &str = "#+end_src";

#[test]
fn the_how_to_shows_what_the_program_prints() {
    check("howto.org");
}

fn check(name: &str) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/orgmode")
        .join(name);
    let page = fs::read_to_string(&path).unwrap();
    let played = play(&page);
    if std::env::var_os("REWRITE_PAGES").is_some() {
        fs::write(&path, &played).unwrap();
    } else {
        assert!(
            page == played,
            "{name} does not show what the program prints. If the program is right, run\n  \
             REWRITE_PAGES=1 cargo test -p vissue-cli --test console_blocks\n{}",
            diff(&page, &played)
        );
    }
    for section in sections(&played) {
        let steps: Vec<_> = console_blocks(section)
            .iter()
            .flat_map(|b| steps(b))
            .collect();
        assert!(
            steps.is_empty() || steps.iter().any(|step| !step.shown.is_empty()),
            "{name} shows commands and nothing that they print: {}",
            section.lines().next().unwrap_or_default()
        );
    }
}

/// The page with the output of this run. A run that crosses midnight starts
/// over, because the program would date half of the page one day later.
fn play(page: &str) -> String {
    loop {
        let today = Utc::now().date_naive();
        let mut seat = Seat::new(today);
        let played = sections(page)
            .into_iter()
            .map(|section| play_section(&mut seat, section))
            .collect();
        if Utc::now().date_naive() == today {
            return played;
        }
    }
}

fn play_section(seat: &mut Seat, section: &str) -> String {
    let mut out = String::new();
    let mut left_alone = false;
    let mut file = None;
    let mut lines = section.lines();
    while let Some(line) = lines.next() {
        out.push_str(line);
        out.push('\n');
        if let Some(command) = line.strip_prefix("# $ ") {
            let (text, status) = seat.run(command);
            assert_eq!(status, 0, "the set-up line `{command}` failed:\n{text}");
        } else if line.starts_with("# not run: ") {
            left_alone = true;
        } else if let Some(path) = line.strip_prefix("# file: ") {
            file = Some(path);
        } else if line.starts_with("#+begin_src") {
            let block: Vec<&str> = lines.by_ref().take_while(|l| *l != END).collect();
            if let Some(path) = file.take() {
                seat.write(path, &block);
            }
            if line == CONSOLE && !left_alone {
                out.push_str(&play_block(seat, section, &block));
            } else {
                for line in &block {
                    out.extend([*line, "\n"]);
                }
            }
            out.push_str(END);
            out.push('\n');
            left_alone = false;
        }
    }
    out
}

fn play_block(seat: &mut Seat, section: &str, block: &[&str]) -> String {
    let mut out = String::new();
    for step in steps(block) {
        let (text, status) = seat.run(&step.typed[2..]);
        assert!(
            status == 0 || says_exit(section, status),
            "a command exits {status} and its section does not say so:\n{}\n{text}",
            step.typed
        );
        out.extend([step.typed.as_str(), "\n"]);
        for line in text.lines().map(str::trim_end) {
            // Org reads a line that starts with `*` or `#+` as its own, inside
            // a block as well. A comma in front makes it text.
            let own = line.trim_start_matches(',');
            if own.starts_with('*') || own.starts_with("#+") {
                out.push(',');
            }
            out.extend([line, "\n"]);
        }
    }
    out
}

fn says_exit(section: &str, status: i32) -> bool {
    Regex::new(&format!(r"\bexits\s+{status}\b"))
        .unwrap()
        .is_match(section)
}

/// The page cut at its headings.
fn sections(page: &str) -> Vec<&str> {
    let mut cuts: Vec<usize> = page.match_indices("\n* ").map(|(at, _)| at + 1).collect();
    cuts.insert(0, 0);
    cuts.push(page.len());
    cuts.windows(2).map(|cut| &page[cut[0]..cut[1]]).collect()
}

fn console_blocks(section: &str) -> Vec<Vec<&str>> {
    let mut blocks = Vec::new();
    let mut lines = section.lines();
    while lines.any(|line| line == CONSOLE) {
        blocks.push(lines.by_ref().take_while(|line| *line != END).collect());
    }
    blocks
}

/// A command as it is typed, `$ ` included, and the output shown below it.
struct Step<'a> {
    typed: String,
    shown: Vec<&'a str>,
}

fn steps<'a>(block: &[&'a str]) -> Vec<Step<'a>> {
    let mut steps: Vec<Step> = Vec::new();
    for line in block {
        match steps.last_mut() {
            Some(step) if step.shown.is_empty() && step.typed.ends_with('\\') => {
                step.typed.extend(["\n", *line]);
            }
            _ if line.starts_with("$ ") => steps.push(Step {
                typed: line.to_string(),
                shown: Vec::new(),
            }),
            Some(step) => step.shown.push(*line),
            None => panic!("a console block starts with a command, not with: {line}"),
        }
    }
    steps
}

/// The lines that differ, as `diff -u` prints them.
fn diff(page: &str, played: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("page"), page).unwrap();
    fs::write(dir.path().join("program"), played).unwrap();
    let out = Command::new("diff")
        .args(["-u", "page", "program"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Someone at a shell: a scratch home, an empty tracker in `~/work`, and the
/// program on the path.
struct Seat {
    home: PathBuf,
    today: NaiveDate,
    digests: Vec<String>,
    shell: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    _scratch: tempfile::TempDir,
}

impl Seat {
    fn new(today: NaiveDate) -> Self {
        let scratch = tempfile::tempdir().unwrap();
        // The program prints resolved paths, and a temporary directory can be
        // behind a link.
        let home = scratch.path().canonicalize().unwrap();
        fs::create_dir_all(home.join("work").join(DEFAULT_PREFIX)).unwrap();
        let program = Path::new(env!("CARGO_BIN_EXE_vissue")).parent().unwrap();
        let path = std::env::var("PATH").unwrap();
        let mut shell = Command::new("sh")
            .current_dir(home.join("work"))
            .env_clear()
            .env("PATH", format!("{}:{path}", program.display()))
            .env("HOME", &home)
            .env("XDG_RUNTIME_DIR", home.join("run"))
            .env("TZ", "UTC0")
            .env("VISSUE_AGENT", AGENT)
            .env("VISSUE_ID_SEED", "1")
            // The desktop palette opens a window, so here it is not installed.
            .env("VISSUE_HUD_BIN", home.join("none"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        Self {
            home,
            today,
            digests: Vec::new(),
            input: shell.stdin.take().unwrap(),
            output: BufReader::new(shell.stdout.take().unwrap()),
            shell,
            _scratch: scratch,
        }
    }

    /// What a command prints, as the page shows it, and its exit status.
    fn run(&mut self, command: &str) -> (String, i32) {
        if command.starts_with("vissue tui") {
            let screen = self.board();
            return (self.stand_ins(&screen), 0);
        }
        const DONE: &str = "=== exit status";
        let typed = moved(command, self.today - PAGE_DAY, None);
        writeln!(
            self.input,
            "{{ {typed}\n}} </dev/null 2>&1\nprintf '\\n{DONE} %d\\n' $?"
        )
        .unwrap();
        let mut text = String::new();
        loop {
            let mut line = String::new();
            let read = self.output.read_line(&mut line).unwrap();
            assert!(read > 0, "the shell ended at `{command}`:\n{text}");
            if let Some(status) = line.strip_prefix(DONE) {
                // The line break before the status is not the command's.
                text.pop();
                return (self.stand_ins(&text), status.trim().parse().unwrap());
            }
            text.push_str(&line);
        }
    }

    /// The first screen of `vissue tui`, from the view that draws it: the
    /// program itself needs a terminal. Twelve rows end above the path of the
    /// issue's file, which is cut where the scratch directory is long.
    fn board(&self) -> String {
        let layout = Layout::new(self.home.join("work"), DEFAULT_PREFIX);
        let app = App::open_core(layout, AGENT.to_string()).unwrap();
        render_plain(&app, 88, 12).unwrap()
    }

    fn write(&self, file: &str, block: &[&str]) {
        let path = self.home.join(file.trim_start_matches("~/"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, block.join("\n") + "\n").unwrap();
    }

    /// `text` with every value that differs from run to run replaced by one
    /// that does not.
    fn stand_ins(&mut self, text: &str) -> String {
        let home = self.home.to_str().unwrap();
        let text = text
            .replace(&format!("{home}/run"), "/run/user/1000")
            .replace(home, "/home/you");
        let mut text = moved(&text, PAGE_DAY - self.today, Some("09:53"));
        // A process id, and the seconds in a row of the event log.
        for (varies, fixed) in [
            (r"(pid[=:] ?)\d+", "${1}4711"),
            (r"\t\d{10}\t", "\t1785837180\t"),
        ] {
            text = Regex::new(varies)
                .unwrap()
                .replace_all(&text, fixed)
                .into_owned();
        }
        // A digest covers dates, so it is new every day. The same digest keeps
        // the same stand-in from the top of the page to the bottom.
        Regex::new(r"\b[0-9a-f]{16}\b")
            .unwrap()
            .replace_all(&text, |found: &Captures| {
                let known = self.digests.iter().position(|d| *d == found[0]);
                let nth = known.unwrap_or_else(|| {
                    self.digests.push(found[0].to_string());
                    self.digests.len() - 1
                });
                format!(
                    "{:016x}",
                    (nth as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15)
                )
            })
            .into_owned()
    }
}

impl Drop for Seat {
    /// A page can leave a server running, and a test that fails halfway does.
    fn drop(&mut self) {
        let _ = writeln!(self.input, "vissue serve stop >/dev/null 2>&1; exit");
        let _ = self.shell.wait();
    }
}

/// The day on which the page is set, a Tuesday.
const PAGE_DAY: NaiveDate = NaiveDate::from_ymd_opt(2026, 8, 4).unwrap();

/// `text` with every date moved by `span`, its weekday with it. `clock`, when
/// given, replaces the time of day after a date.
fn moved(text: &str, span: TimeDelta, clock: Option<&str>) -> String {
    Regex::new(r"(\d{4}-\d\d-\d\d)( [A-Z][a-z]{2}\b)?(?:([ T])(\d\d:\d\d))?")
        .unwrap()
        .replace_all(text, |found: &Captures| {
            let day = found[1].parse::<NaiveDate>().unwrap() + span;
            let mut moved = day.to_string();
            if found.get(2).is_some() {
                moved.push_str(&day.format(" %a").to_string());
            }
            if let (Some(before), Some(time)) = (found.get(3), found.get(4)) {
                moved.push_str(before.as_str());
                moved.push_str(clock.unwrap_or(time.as_str()));
            }
            moved
        })
        .into_owned()
}
