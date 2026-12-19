//! Composable boolean query language over orgmode issues.
//!
//! Supports `AND` / `&&`, `OR` / `||`, `NOT` / `!` / `-`, parentheses,
//! implicit conjunction between adjacent terms, quoted phrases, and structured
//! predicates:
//!
//! - `state:<TODO|STARTED|BLOCKED|DONE|CANCELLED|open|closed>`
//! - `priority:<A|B|C>` (alias `prio:`)
//! - `tag:<name>`
//! - `project:<name>`
//! - `type:<name>`
//! - `claimed:<true|false|holder-substring>`
//! - `blocked:<true|false>` (whether an open blocker exists in the corpus)
//! - `parent:<id|none>`
//! - `has:<deeds|votes|deadline|scheduled|effort|parent|claim>`
//! - `age:<op><N><d|w|h>` where `<op>` is `>`, `>=`, `<`, `<=`, or `=`
//! - bare words or `"quoted phrases"` matched case-insensitively across id,
//!   title, project, tags, and body prose.

use anyhow::anyhow;
use chrono::{Local, NaiveDate};
use std::collections::HashSet;

use crate::error::Result;
use crate::model::parse_stamp_date;
use crate::ops::{VOTES_DRAWER, drawer_name_is, parse_ballot};
use crate::views::IssueRec;

/// Comparison operator used by numeric predicates such as `age:>7d`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmpOp {
    /// Strictly greater than.
    Gt,
    /// Greater than or equal.
    Ge,
    /// Strictly less than.
    Lt,
    /// Less than or equal.
    Le,
    /// Equal (within tolerance for day-granular stamps).
    Eq,
}

impl CmpOp {
    fn matches(self, lhs: f64, rhs: f64) -> bool {
        match self {
            Self::Gt => lhs > rhs,
            Self::Ge => lhs >= rhs,
            Self::Lt => lhs < rhs,
            Self::Le => lhs <= rhs,
            Self::Eq => (lhs - rhs).abs() < 1e-6,
        }
    }
}

/// Presence predicate targets accepted by `has:<field>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HasField {
    /// Non-empty `:DEEDS:` property.
    Deeds,
    /// At least one valid ballot in `:VOTES:`.
    Votes,
    /// `DEADLINE` planning timestamp.
    Deadline,
    /// `SCHEDULED` planning timestamp.
    Scheduled,
    /// `:Effort:` property.
    Effort,
    /// `:PARENT:` property.
    Parent,
    /// `:CLAIMED_BY:` property.
    Claim,
}

/// Atomic predicate leaf inside a parsed [`QueryExpr`].
#[derive(Debug, Clone, PartialEq)]
pub enum Predicate {
    /// Match TODO state, or `open` / `closed` pseudo-states.
    State(String),
    /// Match priority cookie (`A`, `B`, `C`).
    Priority(char),
    /// Match heading, drawer, or inherited file tag.
    Tag(String),
    /// Match project directory name (case-insensitive).
    Project(String),
    /// Match `:TYPE:` property or tag (case-insensitive).
    IssueType(String),
    /// Match claimed status (`true`, `false`, or holder substring).
    Claimed(String),
    /// Match whether the issue currently waits on an open blocker.
    Blocked(bool),
    /// Match `:PARENT:` id or `none` for root issues.
    Parent(String),
    /// Match presence of a structured field.
    Has(HasField),
    /// Match issue age in days since `:CREATED:` against `days`.
    AgeDays {
        /// Comparison operator.
        op: CmpOp,
        /// Threshold converted to days.
        days: f64,
    },
    /// Case-insensitive substring across id, title, project, tags, and body.
    Text(String),
}

/// Parsed abstract syntax tree for a boolean issue query.
#[derive(Debug, Clone, PartialEq)]
pub enum QueryExpr {
    /// Logical conjunction (`A AND B`).
    And(Box<Self>, Box<Self>),
    /// Logical disjunction (`A OR B`).
    Or(Box<Self>, Box<Self>),
    /// Logical negation (`NOT A`).
    Not(Box<Self>),
    /// Atomic field or text predicate.
    Pred(Predicate),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    LParen,
    RParen,
    And,
    Or,
    Not,
    Word(String),
    Quoted(String),
}

fn tokenize(input: &str) -> Result<Vec<Token>> {
    let mut tokens = Vec::new();
    let mut chars = input.chars().peekable();
    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }
        match ch {
            '(' => {
                chars.next();
                tokens.push(Token::LParen);
            }
            ')' => {
                chars.next();
                tokens.push(Token::RParen);
            }
            '!' => {
                chars.next();
                tokens.push(Token::Not);
            }
            '"' | '\'' => {
                let quote = ch;
                chars.next();
                let mut buf = String::new();
                let mut closed = false;
                while let Some(c) = chars.next() {
                    if c == '\\'
                        && let Some(next) = chars.next()
                    {
                        buf.push(next);
                        continue;
                    }
                    if c == quote {
                        closed = true;
                        break;
                    }
                    buf.push(c);
                }
                if !closed {
                    return Err(anyhow!("unterminated quoted string in query").into());
                }
                tokens.push(Token::Quoted(buf));
            }
            _ => {
                let mut word = String::new();
                while let Some(&c) = chars.peek() {
                    if c.is_whitespace() || matches!(c, '(' | ')') {
                        break;
                    }
                    if matches!(c, '"' | '\'') && word.ends_with(':') {
                        let quote = c;
                        chars.next();
                        let mut closed = false;
                        for q in chars.by_ref() {
                            if q == quote {
                                closed = true;
                                break;
                            }
                            word.push(q);
                        }
                        if !closed {
                            return Err(anyhow!("unterminated quoted predicate value").into());
                        }
                        break;
                    }
                    word.push(c);
                    chars.next();
                }
                match word.as_str() {
                    "AND" | "&&" => tokens.push(Token::And),
                    "OR" | "||" => tokens.push(Token::Or),
                    "NOT" => tokens.push(Token::Not),
                    _ => tokens.push(Token::Word(word)),
                }
            }
        }
    }
    Ok(tokens)
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<Token> {
        if self.pos < self.tokens.len() {
            let tok = self.tokens[self.pos].clone();
            self.pos += 1;
            Some(tok)
        } else {
            None
        }
    }

    fn parse_or(&mut self) -> Result<QueryExpr> {
        let mut lhs = self.parse_and()?;
        while matches!(self.peek(), Some(Token::Or)) {
            self.next();
            let rhs = self.parse_and()?;
            lhs = QueryExpr::Or(Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_and(&mut self) -> Result<QueryExpr> {
        let mut lhs = self.parse_not()?;
        loop {
            match self.peek() {
                Some(Token::And) => {
                    self.next();
                    let rhs = self.parse_not()?;
                    lhs = QueryExpr::And(Box::new(lhs), Box::new(rhs));
                }
                Some(Token::LParen | Token::Not | Token::Word(_) | Token::Quoted(_)) => {
                    let rhs = self.parse_not()?;
                    lhs = QueryExpr::And(Box::new(lhs), Box::new(rhs));
                }
                _ => break,
            }
        }
        Ok(lhs)
    }

    fn parse_not(&mut self) -> Result<QueryExpr> {
        if matches!(self.peek(), Some(Token::Not)) {
            self.next();
            let inner = self.parse_not()?;
            return Ok(QueryExpr::Not(Box::new(inner)));
        }
        if let Some(Token::Word(w)) = self.peek()
            && let Some(stripped) = w.strip_prefix('-')
            && !stripped.is_empty()
        {
            let rest = stripped.to_string();
            self.next();
            let pred = parse_word_predicate(&rest)?;
            return Ok(QueryExpr::Not(Box::new(QueryExpr::Pred(pred))));
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> Result<QueryExpr> {
        match self.next() {
            Some(Token::LParen) => {
                let expr = self.parse_or()?;
                if !matches!(self.next(), Some(Token::RParen)) {
                    return Err(anyhow!("expected ')' in query").into());
                }
                Ok(expr)
            }
            Some(Token::Quoted(text)) => Ok(QueryExpr::Pred(Predicate::Text(text))),
            Some(Token::Word(word)) => Ok(QueryExpr::Pred(parse_word_predicate(&word)?)),
            Some(other) => Err(anyhow!("unexpected token {other:?} in query").into()),
            None => Err(anyhow!("unexpected end of query").into()),
        }
    }
}

fn parse_bool(val: &str, key: &str) -> Result<bool> {
    match val.to_ascii_lowercase().as_str() {
        "true" | "yes" | "1" => Ok(true),
        "false" | "no" | "0" => Ok(false),
        _ => Err(anyhow!("{key}: expected true or false, got {val:?}").into()),
    }
}

fn parse_age_days(raw: &str) -> Result<(CmpOp, f64)> {
    let s = raw.trim();
    let (op, rest) = if let Some(r) = s.strip_prefix(">=") {
        (CmpOp::Ge, r)
    } else if let Some(r) = s.strip_prefix("<=") {
        (CmpOp::Le, r)
    } else if let Some(r) = s.strip_prefix('>') {
        (CmpOp::Gt, r)
    } else if let Some(r) = s.strip_prefix('<') {
        (CmpOp::Lt, r)
    } else if let Some(r) = s.strip_prefix('=') {
        (CmpOp::Eq, r)
    } else {
        (CmpOp::Ge, s)
    };
    let lower = rest.trim().to_ascii_lowercase();
    let (num_s, mult) = if let Some(n) = lower.strip_suffix('w') {
        (n, 7.0)
    } else if let Some(n) = lower.strip_suffix('d') {
        (n, 1.0)
    } else if let Some(n) = lower.strip_suffix('h') {
        (n, 1.0 / 24.0)
    } else {
        (lower.as_str(), 1.0)
    };
    let val: f64 = num_s
        .trim()
        .parse()
        .map_err(|_| anyhow!("invalid age duration {raw:?}; expected e.g. >7d, <48h, >=2w"))?;
    if !val.is_finite() || val < 0.0 {
        return Err(anyhow!("age must be non-negative: {raw:?}").into());
    }
    Ok((op, val * mult))
}

fn parse_has_field(val: &str) -> Result<HasField> {
    match val.to_ascii_lowercase().as_str() {
        "deed" | "deeds" => Ok(HasField::Deeds),
        "vote" | "votes" | "ballot" | "ballots" => Ok(HasField::Votes),
        "deadline" => Ok(HasField::Deadline),
        "scheduled" => Ok(HasField::Scheduled),
        "effort" => Ok(HasField::Effort),
        "parent" => Ok(HasField::Parent),
        "claim" | "claimed" => Ok(HasField::Claim),
        _ => Err(anyhow!(
            "unknown has: target {val:?}; expected deeds, votes, deadline, scheduled, effort, parent, or claim"
        )
        .into()),
    }
}

fn parse_word_predicate(word: &str) -> Result<Predicate> {
    let Some((key, val)) = word.split_once(':') else {
        return Ok(Predicate::Text(word.to_string()));
    };
    if val.is_empty() {
        return Err(anyhow!("empty value for predicate {key}:").into());
    }
    match key.to_ascii_lowercase().as_str() {
        "state" | "status" => Ok(Predicate::State(val.to_string())),
        "priority" | "prio" => {
            let mut chars = val.chars();
            let c = chars.next().unwrap_or(' ').to_ascii_uppercase();
            if chars.next().is_some() || !matches!(c, 'A' | 'B' | 'C') {
                return Err(anyhow!("priority must be A, B, or C; got {val:?}").into());
            }
            Ok(Predicate::Priority(c))
        }
        "tag" => Ok(Predicate::Tag(val.to_string())),
        "project" | "proj" => Ok(Predicate::Project(val.to_string())),
        "type" => Ok(Predicate::IssueType(val.to_string())),
        "claimed" => Ok(Predicate::Claimed(val.to_string())),
        "blocked" => Ok(Predicate::Blocked(parse_bool(val, "blocked")?)),
        "parent" => Ok(Predicate::Parent(val.to_string())),
        "has" => Ok(Predicate::Has(parse_has_field(val)?)),
        "age" => {
            let (op, days) = parse_age_days(val)?;
            Ok(Predicate::AgeDays { op, days })
        }
        _ => Ok(Predicate::Text(word.to_string())),
    }
}

/// Parse a boolean query string into a [`QueryExpr`].
///
/// # Errors
///
/// Returns an error if the query is empty, has unbalanced parentheses or
/// quotes, contains trailing unparsed tokens, or uses an invalid predicate value.
pub fn parse_query(input: &str) -> Result<QueryExpr> {
    let tokens = tokenize(input)?;
    if tokens.is_empty() {
        return Err(anyhow!("empty query").into());
    }
    let mut parser = Parser { tokens, pos: 0 };
    let expr = parser.parse_or()?;
    if let Some(leftover) = parser.peek() {
        return Err(anyhow!("unexpected trailing token {leftover:?} in query").into());
    }
    Ok(expr)
}

fn has_votes(rec: &IssueRec) -> bool {
    rec.heading
        .extra_drawers
        .iter()
        .filter(|d| drawer_name_is(d, VOTES_DRAWER))
        .any(|d| d.lines().any(|line| parse_ballot(line.trim()).is_some()))
}

fn eval_predicate(
    pred: &Predicate,
    rec: &IssueRec,
    open_ids: &HashSet<&str>,
    today: NaiveDate,
) -> bool {
    let h = &rec.heading;
    match pred {
        Predicate::State(s) => match s.to_ascii_lowercase().as_str() {
            "open" => !matches!(h.state.as_str(), "DONE" | "CANCELLED"),
            "closed" => matches!(h.state.as_str(), "DONE" | "CANCELLED"),
            _ => h.state.eq_ignore_ascii_case(s),
        },
        Predicate::Priority(p) => h.priority.eq_ignore_ascii_case(p),
        Predicate::Tag(tag) => h
            .all_tags(&rec.tag_settings.filetags)
            .iter()
            .any(|t| t.eq_ignore_ascii_case(tag)),
        Predicate::Project(proj) => rec.project.eq_ignore_ascii_case(proj),
        Predicate::IssueType(ty) => {
            crate::props::get(&h.properties, crate::props::TYPE)
                .is_some_and(|v| v.eq_ignore_ascii_case(ty))
                || h.all_tags(&rec.tag_settings.filetags)
                    .iter()
                    .any(|t| t.eq_ignore_ascii_case(ty))
        }
        Predicate::Claimed(val) => match val.to_ascii_lowercase().as_str() {
            "true" | "yes" | "1" => h.claimed_by().is_some(),
            "false" | "no" | "0" => h.claimed_by().is_none(),
            needle => h
                .claimed_by()
                .is_some_and(|who| who.to_ascii_lowercase().contains(needle)),
        },
        Predicate::Blocked(want) => {
            let mut is_blocked = false;
            crate::org::visit_blocker_ids(&h.properties, |dep| {
                if open_ids.contains(dep) {
                    is_blocked = true;
                    return false;
                }
                true
            });
            is_blocked == *want
        }
        Predicate::Parent(val) => {
            if val.eq_ignore_ascii_case("none") {
                h.parent().is_none()
            } else {
                h.parent().is_some_and(|p| p.eq_ignore_ascii_case(val))
            }
        }
        Predicate::Has(field) => match field {
            HasField::Deeds => !h.deeds().is_empty(),
            HasField::Votes => has_votes(rec),
            HasField::Deadline => h.deadline().is_some(),
            HasField::Scheduled => h.scheduled().is_some(),
            HasField::Effort => h.effort().is_some(),
            HasField::Parent => h.parent().is_some(),
            HasField::Claim => h.claimed_by().is_some(),
        },
        Predicate::AgeDays { op, days } => {
            let Some(created) =
                crate::props::get(&h.properties, crate::props::CREATED).and_then(parse_stamp_date)
            else {
                return false;
            };
            let age = (today - created).num_days() as f64;
            op.matches(age, *days)
        }
        Predicate::Text(needle) => {
            let q = needle.to_ascii_lowercase();
            h.id.to_ascii_lowercase().contains(&q)
                || h.title.to_ascii_lowercase().contains(&q)
                || rec.project.to_ascii_lowercase().contains(&q)
                || h.body.to_ascii_lowercase().contains(&q)
                || h.all_tags(&rec.tag_settings.filetags)
                    .iter()
                    .any(|t| t.to_ascii_lowercase().contains(&q))
        }
    }
}

fn eval_expr(expr: &QueryExpr, rec: &IssueRec, open_ids: &HashSet<&str>, today: NaiveDate) -> bool {
    match expr {
        QueryExpr::And(a, b) => {
            eval_expr(a, rec, open_ids, today) && eval_expr(b, rec, open_ids, today)
        }
        QueryExpr::Or(a, b) => {
            eval_expr(a, rec, open_ids, today) || eval_expr(b, rec, open_ids, today)
        }
        QueryExpr::Not(inner) => !eval_expr(inner, rec, open_ids, today),
        QueryExpr::Pred(pred) => eval_predicate(pred, rec, open_ids, today),
    }
}

/// Evaluate `expr` against `recs` as of `today`, returning matching records
/// ordered by priority, state, and id.
#[must_use]
pub fn filter_records<'a>(
    expr: &QueryExpr,
    recs: &'a [IssueRec],
    today: NaiveDate,
) -> Vec<&'a IssueRec> {
    let open_ids: HashSet<&str> = recs
        .iter()
        .filter(|r| !matches!(r.heading.state.as_str(), "DONE" | "CANCELLED"))
        .map(|r| r.heading.id.as_str())
        .collect();

    let mut hits: Vec<&'a IssueRec> = recs
        .iter()
        .filter(|rec| eval_expr(expr, rec, &open_ids, today))
        .collect();
    hits.sort_by(|a, b| {
        a.heading
            .priority
            .cmp(&b.heading.priority)
            .then_with(|| a.heading.state.cmp(&b.heading.state))
            .then_with(|| a.heading.id.cmp(&b.heading.id))
    });
    hits
}

/// Convenience wrapper evaluating `expr` with the local date.
#[must_use]
pub fn filter_records_today<'a>(expr: &QueryExpr, recs: &'a [IssueRec]) -> Vec<&'a IssueRec> {
    filter_records(expr, recs, Local::now().date_naive())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::IssueHeading;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    #[allow(clippy::too_many_arguments)]
    fn sample_rec(
        id: &str,
        project: &str,
        state: &str,
        priority: char,
        props: &[(&str, &str)],
        tags: &[&str],
        body: &str,
        extra_drawers: Vec<String>,
    ) -> IssueRec {
        let mut properties = BTreeMap::new();
        properties.insert("ID".into(), id.into());
        for &(k, v) in props {
            properties.insert(k.into(), v.into());
        }
        IssueRec {
            project: project.into(),
            heading: IssueHeading {
                id: id.into(),
                title: format!("Title for {id}"),
                state: state.into(),
                priority,
                properties,
                org_tags: tags.iter().map(|s| (*s).to_string()).collect(),
                statistics: None,
                property_order: vec!["ID".into()],
                extra_drawers,
                body: body.into(),
                logbook: Vec::new(),
                line_start: 1,
                line_end: 5,
            },
            path: PathBuf::from(format!("{project}/issues.org")),
            tag_settings: crate::org::TagSettings::default(),
        }
    }

    #[test]
    fn boolean_dsl_supports_implicit_and_or_not_and_parens() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 7).unwrap();
        let votes_drawer = ":VOTES:\n[2026-12-06 Sun] alice: ship\n:END:\n".to_string();
        let recs = vec![
            sample_rec(
                "alpha-1",
                "alpha",
                "TODO",
                'A',
                &[("CREATED", "[2026-11-20 Fri]"), ("DEEDS", "deed-abc123")],
                &["perf", "core"],
                "Optimize solver path",
                vec![],
            ),
            sample_rec(
                "alpha-2",
                "alpha",
                "STARTED",
                'B',
                &[
                    ("CREATED", "[2026-12-05 Sat]"),
                    ("BLOCKED_BY", "alpha-1"),
                    ("CLAIMED_BY", "seat-7"),
                ],
                &["core"],
                "Wait on alpha-1",
                vec![votes_drawer],
            ),
            sample_rec(
                "beta-1",
                "beta",
                "DONE",
                'A',
                &[("CREATED", "[2026-11-01 Sun]")],
                &["docs"],
                "Finished guide",
                vec![],
            ),
        ];

        // Open issues with priority A OR having votes, excluding blocked ones unless claimed by seat-7
        let q = parse_query("state:open (priority:A OR has:votes) NOT blocked:true").unwrap();
        let hits = filter_records(&q, &recs, today);
        let ids: Vec<&str> = hits.iter().map(|r| r.heading.id.as_str()).collect();
        assert_eq!(ids, vec!["alpha-1"]);

        // Quoted phrase + age predicate
        let q2 = parse_query("\"solver path\" age:>10d has:deeds").unwrap();
        let hits2 = filter_records(&q2, &recs, today);
        assert_eq!(hits2.len(), 1);
        assert_eq!(hits2[0].heading.id, "alpha-1");

        // Blocked + votes + claimed substring
        let q3 = parse_query("blocked:true has:votes claimed:seat-7 -project:beta").unwrap();
        let hits3 = filter_records(&q3, &recs, today);
        assert_eq!(hits3.len(), 1);
        assert_eq!(hits3[0].heading.id, "alpha-2");
    }

    #[test]
    fn parse_query_rejects_malformed_expressions() {
        assert!(parse_query("").is_err());
        assert!(parse_query("(state:TODO").is_err());
        assert!(parse_query("priority:Z").is_err());
        assert!(parse_query("has:bogus").is_err());
        assert!(parse_query("age:>xyz").is_err());
    }
}
