//! The text of a per-issue ledger file: its head, its heading and its log.
//!
//! The head is the `#+VISSUE_LEDGER:` line above the heading. The log starts
//! below `#+VISSUE_LEDGER_LOG:` and is a run of records, each `%% OP COUNT`,
//! a line break, COUNT bytes and a line break. [`split_log`] finds the log,
//! [`pieces`] cuts it into records, [`flaws`] names what does not fit and
//! [`mended`] writes the file without the flaws a program can mend.
//! [`crate::ledger`] folds the pieces into an issue.

use std::fmt;

use crate::org::{OrgScan, is_headline, protocol_from_preamble};

/// Stands between the preamble copied into a file and its heading.
pub(crate) const LEDGER_MARK: &str = "#+VISSUE_LEDGER:";
/// Names the lines the heading had where it was copied from.
const LINES_MARK: &str = "#+VISSUE_LINES:";
/// Stands between the heading and the records.
pub(crate) const LOG_MARK: &str = "#+VISSUE_LEDGER_LOG:";

/// One piece of a log, in the order it was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Piece<'a> {
    /// A whole record.
    Record(Record<'a>),
    /// A record the file ends inside of, because its write did not finish.
    Cut(Record<'a>),
    /// A closed `:LOGBOOK:` drawer, which older writers put between records.
    Drawer(&'a str),
    /// A line that is none of these.
    Stray(&'a str),
}

/// A record and the payload it holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Record<'a> {
    pub(crate) op: &'a str,
    /// The bytes the header says the payload has.
    count: usize,
    /// COUNT bytes or, when the count does not fit, the text up to the next
    /// record.
    pub(crate) payload: &'a str,
    /// The header, the payload and the line break below it.
    pub(crate) text: &'a str,
}

impl Record<'_> {
    /// Whether the header gives the length of the payload.
    pub(crate) fn fits(&self) -> bool {
        self.count == self.payload.len()
    }
}

impl<'a> Piece<'a> {
    /// The piece at the start of `rest`.
    fn first_in(rest: &'a str) -> Self {
        let line = first_line(rest);
        if let Some((op, count)) = header(line) {
            return Self::record(rest, line, op, count);
        }
        closed_logbook(rest).map_or(Self::Stray(line), Self::Drawer)
    }

    /// The record whose header is the first line of `rest`.
    ///
    /// The count is taken at its word only where the payload has the lines
    /// `op` writes and a record can end below it. A text shortened or
    /// lengthened by hand fails that, and then the payload is the text that
    /// is there, so the records after it keep their place.
    fn record(rest: &'a str, header: &str, op: &'a str, count: usize) -> Self {
        let below = &rest[header.len()..];
        let counted = below.get(..count).filter(|payload| {
            header.ends_with('\n')
                && payload_lines(op).is_none_or(|lines| payload.split('\n').count() == lines)
                && can_end_above(&below[count..])
        });
        let payload = counted.unwrap_or_else(|| text_of(op, below));
        let end = header.len() + payload.len();
        let closed = rest[end..].starts_with('\n');
        let record = Record {
            op,
            count,
            payload,
            text: &rest[..end + usize::from(closed)],
        };
        if counted.is_some() || closed || payload.len() > count {
            Self::Record(record)
        } else {
            Self::Cut(record)
        }
    }

    fn text(&self) -> &'a str {
        match self {
            Self::Record(record) | Self::Cut(record) => record.text,
            Self::Drawer(text) | Self::Stray(text) => text,
        }
    }

    /// What is wrong with this piece, or `None`.
    pub(crate) fn flaw(&self) -> Option<Flaw> {
        match self {
            Self::Record(record) if !record.fits() => Some(Flaw::Count {
                op: record.op.to_string(),
                says: record.count,
                found: record.payload.len(),
            }),
            Self::Cut(record) => Some(Flaw::Cut {
                op: record.op.to_string(),
                says: record.count,
                found: record.payload.len(),
            }),
            Self::Stray(line) if is_conflict_marker(line) => Some(Flaw::Conflict),
            Self::Stray(_) => Some(Flaw::Stray),
            Self::Record(_) | Self::Drawer(_) => None,
        }
    }
}

/// The pieces of `log`, each with its offset. Blank lines are passed over.
pub(crate) fn pieces(log: &str) -> impl Iterator<Item = (usize, Piece<'_>)> {
    let mut at = 0;
    std::iter::from_fn(move || {
        while let Some(line) = log[at..].split_inclusive('\n').next() {
            let start = at;
            if line.trim().is_empty() {
                at += line.len();
                continue;
            }
            let piece = Piece::first_in(&log[start..]);
            at += piece.text().len();
            return Some((start, piece));
        }
        None
    })
}

/// The op and the count of a record header. A later vissue may write more
/// words after the count.
fn header(line: &str) -> Option<(&str, usize)> {
    let named = |op: &&str| {
        op.starts_with(|first: char| first.is_ascii_lowercase())
            && op
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    };
    let line = line.strip_suffix('\n').unwrap_or(line);
    let mut words = line.strip_prefix("%% ")?.split(' ');
    let op = words.next().filter(named)?;
    let count = words
        .next()
        .filter(|count| count.bytes().all(|byte| byte.is_ascii_digit()))?;
    Some((op, count.parse().ok()?))
}

/// How many lines the payload of `op` has, where `op` always writes the same
/// number.
fn payload_lines(op: &str) -> Option<usize> {
    match op {
        "tombstone" | "state" | "priority" | "title" | "statistics" | "prop-del" | "log" => Some(1),
        "prop" => Some(2),
        _ => None,
    }
}

/// Whether a record can end where `after` starts: at the end of the log, at a
/// line break, or where another piece starts.
fn can_end_above(after: &str) -> bool {
    let line = first_line(after);
    line.trim().is_empty()
        || header(line).is_some()
        || opens_logbook(line)
        || is_conflict_marker(line)
}

/// The payload of an `op` record whose count does not fit: the lines `op`
/// writes, or every line up to the next record.
fn text_of<'a>(op: &str, below: &'a str) -> &'a str {
    let end = below
        .split_inclusive('\n')
        .take(payload_lines(op).unwrap_or(usize::MAX))
        .take_while(|line| header(line).is_none())
        .map(str::len)
        .sum();
    let text = &below[..end];
    text.strip_suffix('\n').unwrap_or(text)
}

/// The closed `:LOGBOOK:` drawer at the start of `rest`.
///
/// The opening line may be indented. An opening that meets a record before
/// its `:END:` is no drawer, so a stray `:LOGBOOK:` line does not swallow the
/// records below it.
fn closed_logbook(rest: &str) -> Option<&str> {
    let mut lines = rest.split_inclusive('\n');
    let mut end = lines.next().filter(|line| opens_logbook(line))?.len();
    for line in lines.take_while(|line| header(line).is_none()) {
        end += line.len();
        if line.trim().eq_ignore_ascii_case(":END:") {
            return Some(&rest[..end]);
        }
    }
    None
}

fn opens_logbook(line: &str) -> bool {
    line.trim().eq_ignore_ascii_case(":LOGBOOK:")
}

fn is_conflict_marker(line: &str) -> bool {
    ["<<<<<<<", "=======", ">>>>>>>"]
        .iter()
        .any(|marker| line.starts_with(marker))
}

/// The first line of `text`, with its line break.
fn first_line(text: &str) -> &str {
    text.split_inclusive('\n').next().unwrap_or_default()
}

/// The text above the log, and the log.
///
/// The log starts below `#+VISSUE_LEDGER_LOG:`. A file that another program
/// or a person started has no such line until vissue writes to it, and older
/// writers added their records without it. The log of such a file starts at
/// the first whole record under its heading.
pub(crate) fn split_log(source: &str) -> (&str, &str) {
    marked_log(source)
        .or_else(|| unmarked_log(source))
        .unwrap_or((source, ""))
}

/// [`split_log`] at the `#+VISSUE_LEDGER_LOG:` line.
///
/// That line may be the last one and lack its line break, and an older writer
/// may have put its record right behind it.
fn marked_log(source: &str) -> Option<(&str, &str)> {
    source.match_indices(LOG_MARK).find_map(|(at, mark)| {
        let above = source[..at].strip_suffix('\n')?;
        let below = &source[at + mark.len()..];
        match below.strip_prefix('\n') {
            Some(log) => Some((above, log)),
            None => {
                (below.is_empty() || header(first_line(below)).is_some()).then_some((above, below))
            }
        }
    })
}

/// [`split_log`] at the first record under the heading.
///
/// A record quoted in a block is text. So is a line that only looks like a
/// header, which shows in a count that fits nothing below it, unless its op
/// is one with a fixed number of lines.
fn unmarked_log(source: &str) -> Option<(&str, &str)> {
    let starts_log = |rest| match Piece::first_in(rest) {
        Piece::Record(record) => record.fits() || payload_lines(record.op).is_some(),
        _ => false,
    };
    let mut scan = OrgScan::new();
    let mut under_heading = false;
    let mut at = 0;
    for line in source.split_inclusive('\n') {
        let quoted = scan.observe(line);
        if under_heading && !quoted && header(line).is_some() && starts_log(&source[at..]) {
            return Some(source.split_at(at));
        }
        under_heading |= is_headline(line);
        at += line.len();
    }
    None
}

/// Whether `text` is a per-issue ledger file rather than a project board.
///
/// A file without its head starts with its heading, which a board does not,
/// and has records.
pub(crate) fn is_ledger_text(text: &str) -> bool {
    has_ledger_mark(text) || (is_headline(first_line(text)) && unmarked_log(text).is_some())
}

/// Something in a ledger file that does not fit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Flaw {
    /// Records without the `#+VISSUE_LEDGER_LOG:` line above them.
    LogMark,
    /// No `#+VISSUE_LEDGER:` or no `#+VISSUE_LEDGER_LOG:` line, and no
    /// records yet.
    Head,
    /// A record whose header does not give the length of its payload.
    Count {
        op: String,
        says: usize,
        found: usize,
    },
    /// A record the file ends inside of.
    Cut {
        op: String,
        says: usize,
        found: usize,
    },
    /// A payload with a line that reads as a record header.
    Hidden { op: String },
    /// A git conflict marker between records.
    Conflict,
    /// Any other line between records.
    Stray,
    /// A last line without its line break.
    LineBreak,
}

impl Flaw {
    /// Whether a reader, this vissue or an older one, misses text or records
    /// because of the flaw. A conflict marker between whole records and a
    /// count that takes in the line break below its payload cost it nothing.
    pub(crate) fn is_error(&self) -> bool {
        match self {
            Self::LogMark | Self::Cut { .. } | Self::Stray => true,
            Self::Count { says, found, .. } => *says != found + 1,
            Self::Head | Self::Hidden { .. } | Self::Conflict | Self::LineBreak => false,
        }
    }

    /// Whether [`mended`] takes the flaw away.
    pub(crate) fn is_mendable(&self) -> bool {
        matches!(
            self,
            Self::LogMark | Self::Head | Self::Count { .. } | Self::LineBreak
        )
    }

    /// What to add to the flaw where a person reads it.
    pub(crate) fn remedy(&self) -> &'static str {
        if self.is_mendable() {
            "; `vissue normalize` repairs it"
        } else {
            ""
        }
    }
}

impl fmt::Display for Flaw {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LogMark => write!(
                f,
                "records without a {LOG_MARK} line above them; an older vissue takes them for body text"
            ),
            Self::Head => write!(f, "no {LEDGER_MARK} or no {LOG_MARK} line"),
            Self::Count { op, says, found } => {
                write!(f, "the {op} record says {says} bytes and has {found}")
            }
            Self::Cut { op, says, found } => write!(
                f,
                "the file ends inside a {op} record, which says {says} bytes and has {found}; it is not applied"
            ),
            Self::Hidden { op } => write!(
                f,
                "the {op} record holds a line that reads as a record header; if its count is too long, the records below it are lost"
            ),
            Self::Conflict => write!(
                f,
                "skipped a ledger log line that is not a record (a git conflict marker; install the merge driver with `vissue merge-driver --install` and redo the merge)"
            ),
            Self::Stray => write!(f, "skipped a ledger log line that is not a record"),
            Self::LineBreak => write!(f, "the last line has no line break"),
        }
    }
}

/// What does not fit in the ledger file `source`, each with its line number.
pub(crate) fn flaws(source: &str) -> Vec<(usize, Flaw)> {
    let (above, log) = split_log(source);
    let log_at = source.len() - log.len();
    let mut found = Vec::new();
    if !has_whole_head(source) {
        if log.is_empty() {
            let heading = heading_at(above).unwrap_or_default();
            found.push((line_at(source, heading), Flaw::Head));
        } else {
            found.push((line_at(source, log_at), Flaw::LogMark));
        }
    }
    for (at, piece) in pieces(log) {
        let hidden = match piece {
            Piece::Record(record) if record.fits() && holds_header(record.payload) => {
                Some(Flaw::Hidden {
                    op: record.op.to_string(),
                })
            }
            _ => None,
        };
        if let Some(flaw) = piece.flaw().or(hidden) {
            found.push((line_at(source, log_at + at), flaw));
        }
    }
    if !source.ends_with('\n') && !ends_in_a_record(log) {
        found.push((source.lines().count(), Flaw::LineBreak));
    }
    found
}

/// Whether `log` ends inside of a record.
fn ends_in_a_record(log: &str) -> bool {
    matches!(pieces(log).last(), Some((_, Piece::Cut(_))))
}

fn holds_header(payload: &str) -> bool {
    payload
        .split_inclusive('\n')
        .any(|line| header(line).is_some())
}

/// The number of the line that holds the byte at `offset`.
pub(crate) fn line_at(text: &str, offset: usize) -> usize {
    text[..offset].matches('\n').count() + 1
}

/// Where the first headline of `text` starts.
fn heading_at(text: &str) -> Option<usize> {
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        if is_headline(line) {
            return Some(at);
        }
        at += line.len();
    }
    None
}

/// Whether `source` has the `#+VISSUE_LEDGER:` line above its heading and the
/// `#+VISSUE_LEDGER_LOG:` line below it, with no record behind either.
fn has_whole_head(source: &str) -> bool {
    has_ledger_mark(&source[..heading_at(source).unwrap_or(source.len())])
        && marked_log(source).is_some_and(|(above, log)| {
            let mark = &source[above.len()..source.len() - log.len()];
            log.is_empty() || mark.ends_with('\n')
        })
}

fn has_ledger_mark(text: &str) -> bool {
    text.lines().any(|line| line.trim_end() == LEDGER_MARK)
}

/// `source` with the head vissue gives a ledger file, or `None` when it has
/// one or holds no heading.
///
/// `preamble` is the one the project has. The project takes it from one of
/// its files, so text above the heading that is no preamble of vissue's goes
/// below it and not in its place.
pub(crate) fn headed(source: &str, preamble: &str) -> Option<String> {
    if has_whole_head(source) {
        return None;
    }
    let (above, log) = split_log(source);
    let (own, heading) = above.split_at(heading_at(above)?);
    let mut text = if has_ledger_mark(own) {
        with_log_mark(above.to_string())
    } else if protocol_from_preamble(own).is_some() {
        file_text(own, heading)
    } else {
        file_text(&format!("{}\n{own}", preamble.trim_end()), heading)
    };
    text.push_str(log);
    Some(text)
}

/// `source` with a whole head, counts that fit and a line break at its end,
/// or `None` when it has them.
///
/// A record the file ends inside of, a stray line and a conflict marker stay
/// as written: what belongs there is for a person to say.
pub(crate) fn mended(source: &str, preamble: &str) -> Option<String> {
    let headed = headed(source, preamble);
    let whole = headed.as_deref().unwrap_or(source);
    let (_, log) = split_log(whole);
    let mut text = whole[..whole.len() - log.len()].to_string();
    let mut copied = 0;
    for (at, piece) in pieces(log) {
        if let Piece::Record(record) = piece
            && !record.fits()
        {
            text.push_str(&log[copied..at]);
            text.push_str(&record_header(record.op, record.payload));
            text.push_str(record.payload);
            text.push('\n');
            copied = at + record.text.len();
        }
    }
    text.push_str(&log[copied..]);
    if !text.ends_with('\n') && !ends_in_a_record(log) {
        text.push('\n');
    }
    (text != source).then_some(text)
}

/// A ledger file for a heading that has no records yet.
///
/// `line_start` and `line_end` are the lines the heading had where it was
/// copied from.
pub(crate) fn file_text_at(
    preamble: &str,
    line_start: usize,
    line_end: usize,
    heading: &str,
) -> String {
    let mut text = String::new();
    let preamble = preamble.trim_end();
    if !preamble.is_empty() {
        text.push_str(preamble);
        text.push_str("\n\n");
    }
    text.push_str(&format!(
        "{LEDGER_MARK}\n{LINES_MARK} {line_start} {line_end}\n{heading}"
    ));
    with_log_mark(text)
}

/// [`file_text_at`] for a heading that is in no other file, with the lines it
/// has in this one.
pub(crate) fn file_text(preamble: &str, heading: &str) -> String {
    let above = match preamble.trim_end() {
        "" => 0,
        text => text.lines().count() + 1,
    };
    // `#+VISSUE_LEDGER:` and `#+VISSUE_LINES:` sit above the heading.
    let start = above + 3;
    let lines = heading.lines().count().max(1);
    file_text_at(preamble, start, start + lines - 1, heading)
}

fn with_log_mark(mut above: String) -> String {
    if !above.ends_with('\n') {
        above.push('\n');
    }
    above.push_str(LOG_MARK);
    above.push('\n');
    above
}

/// The line above `payload` in a log.
pub(crate) fn record_header(op: &str, payload: &str) -> String {
    format!("%% {op} {}\n", payload.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: [Flaw; 0] = [];
    const PREAMBLE: &str = "#+TITLE: sample issues\n#+VISSUE: 1\n#+TODO: TODO STARTED | DONE";
    /// A heading with everything a rewrite has to leave alone.
    const HEADING: &str = "\
* TODO [#B] First :bug:
:PROPERTIES:
:ID:         sample-aaaa
:CREATED:    [2026-10-04 Sun]
:END:
:LOGBOOK:
CLOCK: [2026-10-04 Sun 01:00]--[2026-10-04 Sun 02:00] =>  1:00
- Note: \"kept\" [2026-10-04 Sun 01:00]
:END:

Body one.

** A part
- [ ] a step
";

    fn records(ops: &[(&str, &str)]) -> String {
        ops.iter()
            .map(|(op, payload)| format!("{}{payload}\n", record_header(op, payload)))
            .collect()
    }

    /// The op and the payload of every record in `log` that a fold applies.
    fn read(log: &str) -> Vec<(&str, &str)> {
        pieces(log)
            .filter_map(|(_, piece)| match piece {
                Piece::Record(record) => Some((record.op, record.payload)),
                _ => None,
            })
            .collect()
    }

    fn found(log: &str) -> Vec<Flaw> {
        pieces(log).filter_map(|(_, piece)| piece.flaw()).collect()
    }

    /// Whatever a payload holds, a count that fits takes it back whole: line
    /// breaks at either end, a line that reads as a header, a drawer, and
    /// letters longer than a byte.
    #[test]
    fn records_with_the_right_count_read_back_as_written() {
        let ops = [
            ("state", "STARTED"),
            ("prop", "DEEDS\ndeed-file-a deed-file-b"),
            ("prop", "EMPTY\n"),
            ("statistics", ""),
            ("title", "Größe in µm, 測定"),
            ("body", "\nA record is written as\n\n%% state 4\nDONE\n\n"),
            ("drawers", ":VOTES:\n[2026-10-04 Sun] a: ship\n:END:\n"),
            ("log", "- Note: \"100 %% sure\" [2026-10-04 Sun 01:00]"),
            ("deeds-add", "from a later vissue\n"),
            ("tombstone", ""),
        ];
        let log = records(&ops);
        assert_eq!(read(&log), ops);
        assert_eq!(found(&log), NONE);
        // Every offset is where the record starts.
        for (at, _) in pieces(&log) {
            assert!(log[at..].starts_with("%% "), "{at}");
        }
    }

    /// Two forms that real files have: a payload that ends in the line break
    /// that closes its record, and a record right behind the last byte of
    /// another, from a file that had lost its last line break.
    #[test]
    fn a_record_may_follow_without_a_line_break_between() {
        for log in [
            "%% drawers 19\n:VOTES:\na: b\n:END:\n%% state 4\nDONE\n",
            "%% title 5\nFirst%% state 4\nDONE\n",
        ] {
            assert_eq!(found(log), NONE, "{log:?}");
            assert_eq!(read(log).last(), Some(&("state", "DONE")), "{log:?}");
        }
        let log = "%% drawers 19\n:VOTES:\na: b\n:END:\n:LOGBOOK:\n- Noted by a\n:END:\n\n%% state 4\nDONE\n";
        assert_eq!(found(log), NONE);
        assert!(
            pieces(log).any(
                |(_, piece)| matches!(piece, Piece::Drawer(text) if text.contains("Noted by a"))
            ),
            "{log:?}"
        );
    }

    /// A text shortened or lengthened by hand keeps its old count. The record
    /// reads as the text that is there and the next one keeps its place.
    #[test]
    fn a_count_that_does_not_fit_costs_no_record() {
        let note = "- Note: \"short\" [2026-10-04 Sun 01:00]";
        for (op, payload, says) in [
            ("log", note, note.len() + 52),
            ("log", note, 9),
            ("log", note, note.len() + 1),
            ("log", "- Note: \"µµµµ\" [2026-10-04 Sun 01:00]", 10),
            ("prop", "CLAIMED_BY\nalice", 500),
            ("prop", "CLAIMED_BY\nalice", 10),
            ("body", "one line\nand another\n", 7),
            ("body", "one line\nand another\n", 4000),
            ("state", "DONE", 7),
        ] {
            let log = format!("%% {op} {says}\n{payload}\n%% priority 1\nA\n%% state 4\nDONE\n");
            let case = format!("{op} says {says}");
            assert_eq!(
                read(&log),
                [(op, payload), ("priority", "A"), ("state", "DONE")],
                "{case}"
            );
            assert_eq!(
                found(&log),
                [Flaw::Count {
                    op: op.to_string(),
                    says,
                    found: payload.len()
                }],
                "{case}"
            );
        }
    }

    /// A record without its value line does not take the next header for it.
    #[test]
    fn a_record_ends_above_the_next_header() {
        let log = "%% prop 33\nCLAIMED_AT\n%% state 4\nDONE\n";
        assert_eq!(read(log), [("prop", "CLAIMED_AT"), ("state", "DONE")]);
    }

    /// A write that did not finish leaves a record without its end. It is not
    /// applied. The last record of a file edited by hand ends in a line break
    /// and is.
    #[test]
    fn a_record_the_file_ends_in_is_not_applied() {
        for tail in [
            "%% body 400\nhalf a",
            "%% log 52",
            "%% tombstone 0",
            "%% prop 20\n",
        ] {
            let log = format!("%% state 4\nDONE\n{tail}");
            assert_eq!(read(&log), [("state", "DONE")], "{tail:?}");
            assert!(
                matches!(found(&log)[..], [Flaw::Cut { .. }]),
                "{tail:?}: {:?}",
                found(&log)
            );
        }
        let edited = "%% log 80\n- Note: \"short\" [2026-10-04 Sun 01:00]\n";
        assert_eq!(read(edited).len(), 1);
        assert!(matches!(found(edited)[..], [Flaw::Count { .. }]));
        assert_eq!(read("%% state 4\nDONE"), [("state", "DONE")]);
    }

    /// Lines that are no records are named one by one, and an opening
    /// `:LOGBOOK:` that meets a record first is one of them.
    #[test]
    fn a_line_between_records_is_named_and_passed_over() {
        let log = "\
<<<<<<< ours
%% state 4
DONE
=======
%% log
 :LOGBOOK:
%% priority 1
A
%% drawers 19
:VOTES:
a: b
:END:

";
        assert_eq!(
            read(log),
            [
                ("state", "DONE"),
                ("priority", "A"),
                ("drawers", ":VOTES:\na: b\n:END:\n")
            ]
        );
        assert_eq!(
            found(log),
            [Flaw::Conflict, Flaw::Conflict, Flaw::Stray, Flaw::Stray]
        );
    }

    /// The log is found below its line, below a line that lost its line
    /// break or has a record right behind it, and without the line.
    #[test]
    fn the_log_is_found_with_and_without_its_line() {
        let log = records(&[("state", "DONE"), ("priority", "A")]);
        let whole = file_text(PREAMBLE, HEADING);
        for source in [
            format!("{whole}{log}"),
            format!("{}{log}", whole.trim_end()),
            format!("{PREAMBLE}\n\n{HEADING}{log}"),
            format!("{HEADING}{log}"),
        ] {
            let (above, rest) = split_log(&source);
            assert_eq!(rest, log, "{source}");
            assert!(above.ends_with("- [ ] a step\n") || above.ends_with("- [ ] a step"));
        }
        for source in [whole.as_str(), whole.trim_end(), HEADING] {
            assert_eq!(split_log(source).1, "", "{source}");
        }
    }

    /// A record quoted in a block, or above the heading, does not start the
    /// log of a file that lacks its line.
    #[test]
    fn a_quoted_record_does_not_start_the_log() {
        let quoted = format!("{HEADING}\n#+begin_example\n%% state 4\nDONE\n#+end_example\n");
        assert_eq!(split_log(&quoted).1, "");
        let log = records(&[("state", "STARTED")]);
        assert_eq!(split_log(&format!("{quoted}{log}")).1, log);
        let above = format!("%% state 4\nDONE\n{HEADING}");
        assert_eq!(split_log(&above).1, "");
        // The line itself wins over anything above it.
        let whole = format!("{}{log}", file_text(PREAMBLE, &quoted));
        assert_eq!(split_log(&whole).1, log);
    }

    #[test]
    fn a_file_without_its_head_is_told_from_a_board() {
        let log = records(&[("state", "DONE")]);
        assert!(is_ledger_text(&file_text(PREAMBLE, HEADING)));
        assert!(is_ledger_text(&format!("{HEADING}{log}")));
        assert!(!is_ledger_text(HEADING));
        assert!(!is_ledger_text(&format!("{PREAMBLE}\n\n{HEADING}")));
    }

    #[test]
    fn a_whole_file_has_no_flaw_and_nothing_to_mend() {
        for source in [
            file_text(PREAMBLE, HEADING),
            file_text("", HEADING),
            format!(
                "{}{}",
                file_text(PREAMBLE, &format!("{HEADING}\n")),
                records(&[("state", "DONE"), ("body", "\nNew.\n\n")])
            ),
        ] {
            assert!(flaws(&source).is_empty(), "{:?}\n{source}", flaws(&source));
            assert_eq!(headed(&source, PREAMBLE), None, "{source}");
            assert_eq!(mended(&source, PREAMBLE), None, "{source}");
        }
    }

    /// Every flaw a program can mend goes, and nothing else in the file
    /// changes: the text above the log, and each record a reader took from
    /// it.
    #[test]
    fn mending_takes_the_flaws_and_keeps_the_text() {
        let whole = file_text(PREAMBLE, HEADING);
        let good = records(&[("state", "STARTED"), ("log", "- Noted by a")]);
        let short = "%% log 90\n- Note: \"short\" [2026-10-04 Sun 01:00]\n%% state 4\nDONE\n";
        for (source, expected) in [
            (format!("{HEADING}{good}"), "records without"),
            (HEADING.to_string(), "no #+VISSUE_LEDGER:"),
            (format!("{}{good}", whole.trim_end()), "records without"),
            (whole.trim_end().to_string(), "no line break"),
            (format!("{whole}{good}{short}"), "says 90 bytes and has 38"),
            (format!("{HEADING}{short}{good}"), "says 90 bytes"),
            (format!("{whole}%% state 4\nDONE"), "no line break"),
        ] {
            let said: Vec<String> = flaws(&source)
                .iter()
                .map(|(_, flaw)| flaw.to_string())
                .collect();
            assert!(
                said.iter().any(|flaw| flaw.contains(expected)),
                "{expected}: {said:?}"
            );
            let fixed = mended(&source, PREAMBLE).expect(expected);
            assert!(flaws(&fixed).is_empty(), "{:?}\n{fixed}", flaws(&fixed));
            assert_eq!(mended(&fixed, PREAMBLE), None, "{fixed}");
            assert_eq!(read(split_log(&fixed).1), read(split_log(&source).1));
            assert_eq!(fixed.matches(HEADING).count(), 1, "{fixed}");
            assert!(fixed.starts_with(PREAMBLE), "{fixed}");
        }
    }

    /// What a program cannot decide stays as written and stays named, however
    /// often the file is mended.
    #[test]
    fn mending_leaves_what_a_person_has_to_settle() {
        let cut = "%% body 400\nhalf a";
        let source = format!(
            "{}%% log 90\n- Noted by a\n>>>>>>> theirs\n{cut}",
            file_text(PREAMBLE, HEADING)
        );
        let fixed = mended(&source, PREAMBLE).unwrap();
        assert!(
            fixed.ends_with(&format!("%% log 12\n- Noted by a\n>>>>>>> theirs\n{cut}")),
            "{fixed}"
        );
        assert_eq!(mended(&fixed, PREAMBLE), None);
        let left: Vec<Flaw> = flaws(&fixed).into_iter().map(|(_, flaw)| flaw).collect();
        assert!(
            matches!(left[..], [Flaw::Conflict, Flaw::Cut { .. }]),
            "{left:?}"
        );
        assert!(!left.iter().any(Flaw::is_mendable));
    }

    /// `check` fails on a flaw that costs some reader a text or a record, and
    /// warns about the others.
    #[test]
    fn a_flaw_is_an_error_where_a_reader_misses_something() {
        let next = "%% state 4\nDONE\n";
        for (log, error) in [
            (format!("%% log 90\n- Noted by a\n{next}"), true),
            (format!("%% log 5\n- Noted by a\n{next}"), true),
            (format!("%% log 13\n- Noted by a\n{next}"), false),
            (format!("=======\n{next}"), false),
            (format!("a line of its own\n{next}"), true),
            ("%% body 400\nhalf a".to_string(), true),
        ] {
            let source = format!("{}{log}", file_text(PREAMBLE, HEADING));
            let found = flaws(&source);
            assert_eq!(found.len(), 1, "{log}: {found:?}");
            assert_eq!(found[0].1.is_error(), error, "{log}: {found:?}");
        }
    }

    /// The project takes its preamble from one of its files, so a line of
    /// text above a heading does not stand in for the whole preamble.
    #[test]
    fn text_above_the_heading_goes_below_the_preamble() {
        let own = "#+STARTUP: overview\n\n";
        let text = headed(&format!("{own}{HEADING}"), PREAMBLE).unwrap();
        assert!(
            text.starts_with(&format!(
                "{PREAMBLE}\n#+STARTUP: overview\n\n{LEDGER_MARK}\n"
            )),
            "{text}"
        );
        let other = "#+TITLE: of its own\n#+VISSUE: 1\n\n";
        let text = headed(&format!("{other}{HEADING}"), PREAMBLE).unwrap();
        assert!(!text.contains("sample issues"), "{text}");
        assert_eq!(headed("no heading here\n", PREAMBLE), None);
    }

    /// A count that is too long and still ends at a line break fits by
    /// chance, and then the record holds the ones below it.
    #[test]
    fn a_record_that_holds_a_header_is_named() {
        let hidden = "one line\n\n%% state 4\nDONE\n";
        let source = format!(
            "{}{}",
            file_text(PREAMBLE, HEADING),
            records(&[("body", hidden)])
        );
        let line = source
            .lines()
            .position(|line| line.starts_with("%% body"))
            .unwrap()
            + 1;
        assert_eq!(
            flaws(&source),
            [(
                line,
                Flaw::Hidden {
                    op: "body".to_string()
                }
            )]
        );
        assert!(!flaws(&source)[0].1.is_error());
    }

    /// The example on the reference page is a file this vissue reads whole.
    #[test]
    fn the_example_in_the_reference_is_a_whole_file() {
        let page = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../docs/orgmode/reference.org");
        let page = std::fs::read_to_string(page).unwrap();
        let example = page
            .split("#+begin_example\n")
            .filter_map(|part| part.split_once("#+end_example"))
            .map(|(example, _)| example)
            .find(|example| example.contains(LOG_MARK))
            .expect("the reference shows a ledger file");
        let example = example
            .strip_prefix(',')
            .unwrap_or(example)
            .replace("\n,", "\n");
        assert!(
            flaws(&example).is_empty(),
            "{:?}\n{example}",
            flaws(&example)
        );
        let (above, log) = split_log(&example);
        assert_eq!(read(log).len(), 2, "{log}");
        let heading = &above[heading_at(above).unwrap()..];
        let preamble = &above[..above.find(LEDGER_MARK).unwrap()];
        assert_eq!(format!("{}{log}", file_text(preamble, heading)), example);
    }

    /// The line numbers point at the flaw.
    #[test]
    fn a_flaw_is_on_the_line_it_names() {
        let source = format!(
            "{}{}%% log 9\n- Noted by a\n",
            file_text(PREAMBLE, HEADING),
            records(&[("body", "two\nlines\n")])
        );
        let at = source.lines().position(|line| line == "%% log 9").unwrap() + 1;
        assert_eq!(
            flaws(&source)
                .iter()
                .map(|(line, _)| *line)
                .collect::<Vec<_>>(),
            [at]
        );
        let bare = format!("{HEADING}{}", records(&[("state", "DONE")]));
        let at = bare.lines().position(|line| line == "%% state 4").unwrap() + 1;
        assert_eq!(flaws(&bare), [(at, Flaw::LogMark)]);
    }
}
