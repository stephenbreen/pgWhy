//! A streaming safety scan of a plain-SQL dump before `psql --file` runs it.
//!
//! `psql` executes more than SQL: backslash meta-commands run shell commands (`\!`), reconnect
//! to another database (`\c`), include other files (`\i`) or pipe output (`\o |cmd`), and a
//! dump made with the create/clean options contains `CREATE/DROP DATABASE`, which acts on a
//! database other than the staging one. None of that is what a restore of one database's
//! contents needs, so the scan refuses it.
//!
//! What the dump format itself emits and is let through: `\restrict <key>` / `\unrestrict <key>`
//! (PostgreSQL 17.6+ and the matching minor releases), and, inside a `COPY ... FROM stdin;` data
//! block, the end marker `\.` and the escapes pg_dump writes (`\\ \N \t \n \r \b \f \v`).
//!
//! The scan follows psql's own lexer closely enough to know what is a meta-command: line
//! comments, nested block comments, `'...'` strings, `E'...'` strings (backslash escapes),
//! `"..."` identifiers and `$tag$...$tag$` bodies hide backslashes. A backslash before a closing
//! quote in a plain string reads differently under `standard_conforming_strings = off`, so it is
//! only accepted after the `SET standard_conforming_strings = on;` line pg_dump writes at the top
//! of every dump (an `--inserts` dump of a value ending in a backslash needs this), and not if
//! the setting is mentioned anywhere else in the file; otherwise the file is refused rather than
//! guessed at. Anything the scan cannot follow errs towards refusing, never towards allowing.
//!
//! Not covered: SQL that reaches outside the database through functions or `DO` blocks. That is
//! limited by the connecting role's privileges, as it is for any statement.

use pgwhy_errors::{AppError, AppResult, ErrorKind};
use serde_json::json;
use std::io::{BufRead, BufReader};
use std::path::Path;

/// Longest line the scan will hold in memory; a longer one cannot be verified.
const MAX_LINE: u64 = 16 * 1024 * 1024;
const MAX_WORDS: usize = 64;

/// What was found, and where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlainSqlIssue {
    pub line: u64,
    /// The offending text, shortened.
    pub found: String,
    pub reason: IssueReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueReason {
    /// A psql backslash command other than the ones pg_dump writes.
    MetaCommand,
    /// A database/role/tablespace-level statement, or a server-side COPY to or from a file or
    /// program.
    ServerLevelStatement,
    /// Could not be verified (very long line, or a quoting form whose meaning depends on a
    /// server setting).
    Unverifiable,
}

#[derive(Debug)]
enum Mode {
    Normal,
    Block(u32),
    Single { escapes: bool },
    Double,
    Dollar(Vec<u8>),
}

struct Scanner {
    mode: Mode,
    words: Vec<String>,
    stmt_line: u64,
    in_copy: bool,
    enter_copy: bool,
    line_no: u64,
    /// pg_dump's own `SET standard_conforming_strings = on;` has been seen.
    scs_on: bool,
    /// The setting is mentioned somewhere else too, so what it is at any point is not known.
    scs_tainted: bool,
}

fn is_ident(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

fn snippet(bytes: &[u8]) -> String {
    let s = String::from_utf8_lossy(bytes);
    let s = s.trim();
    let mut out: String = s.chars().take(40).collect();
    if s.chars().count() > 40 {
        out.push_str("...");
    }
    out
}

impl Scanner {
    fn new() -> Self {
        Self {
            mode: Mode::Normal,
            words: Vec::new(),
            stmt_line: 0,
            in_copy: false,
            enter_copy: false,
            line_no: 0,
            scs_on: false,
            scs_tainted: false,
        }
    }

    fn issue(&self, found: String, reason: IssueReason) -> PlainSqlIssue {
        PlainSqlIssue {
            line: self.line_no,
            found,
            reason,
        }
    }

    fn line(&mut self, raw: &[u8]) -> Result<(), PlainSqlIssue> {
        self.line_no += 1;
        let mut end = raw.len();
        while end > 0 && matches!(raw[end - 1], b'\n' | b'\r') {
            end -= 1;
        }
        let l = &raw[..end];
        if self.in_copy {
            return self.copy_line(l);
        }
        self.enter_copy = false;
        let lower = l.to_ascii_lowercase();
        if lower
            .windows(b"standard_conforming_strings".len())
            .any(|w| w == b"standard_conforming_strings")
        {
            let own_line = matches!(self.mode, Mode::Normal)
                && self.words.is_empty()
                && lower.trim_ascii() == b"set standard_conforming_strings = on;";
            if own_line {
                self.scs_on = true;
            } else {
                self.scs_tainted = true;
            }
        }
        self.sql_line(l)?;
        if self.enter_copy && matches!(self.mode, Mode::Normal) {
            self.in_copy = true;
        }
        self.enter_copy = false;
        Ok(())
    }

    fn copy_line(&mut self, l: &[u8]) -> Result<(), PlainSqlIssue> {
        let trimmed = l.trim_ascii_end();
        if trimmed == b"\\." {
            self.in_copy = false;
            self.mode = Mode::Normal;
            self.words.clear();
            return Ok(());
        }
        let mut i = 0;
        while i < l.len() {
            if l[i] == b'\\' {
                match l.get(i + 1) {
                    Some(b'\\' | b'N' | b't' | b'n' | b'r' | b'b' | b'f' | b'v') => i += 2,
                    _ => {
                        return Err(self.issue(snippet(&l[i..]), IssueReason::MetaCommand));
                    }
                }
            } else {
                i += 1;
            }
        }
        Ok(())
    }

    fn sql_line(&mut self, l: &[u8]) -> Result<(), PlainSqlIssue> {
        let mut i = 0;
        let last_nonws = l
            .iter()
            .rposition(|b| !b.is_ascii_whitespace())
            .unwrap_or(0);
        while i < l.len() {
            match &mut self.mode {
                Mode::Block(depth) => {
                    if l[i..].starts_with(b"/*") {
                        *depth += 1;
                        i += 2;
                    } else if l[i..].starts_with(b"*/") {
                        *depth -= 1;
                        if *depth == 0 {
                            self.mode = Mode::Normal;
                        }
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                Mode::Single { escapes } => {
                    let escapes = *escapes;
                    match l[i] {
                        b'\'' => {
                            if l.get(i + 1) == Some(&b'\'') {
                                i += 2;
                            } else {
                                self.mode = Mode::Normal;
                                i += 1;
                            }
                        }
                        b'\\' if escapes => i += 2,
                        // literal under the setting pg_dump turned on; ambiguous otherwise
                        b'\\' if self.scs_on && !self.scs_tainted => i += 1,
                        b'\\' if l.get(i + 1) == Some(&b'\'') => {
                            return Err(self.issue(
                                "a backslash before a closing quote in a string".into(),
                                IssueReason::Unverifiable,
                            ));
                        }
                        _ => i += 1,
                    }
                }
                Mode::Double => {
                    if l[i] == b'"' {
                        self.mode = Mode::Normal;
                    }
                    i += 1;
                }
                Mode::Dollar(tag) => {
                    let mut close = Vec::with_capacity(tag.len() + 2);
                    close.push(b'$');
                    close.extend_from_slice(tag);
                    close.push(b'$');
                    match find(&l[i..], &close) {
                        Some(p) => {
                            i += p + close.len();
                            self.mode = Mode::Normal;
                        }
                        None => i = l.len(),
                    }
                }
                Mode::Normal => {
                    let b = l[i];
                    if b.is_ascii_whitespace() {
                        i += 1;
                    } else if b == b'\\' {
                        self.meta(&l[i..])?;
                        return Ok(());
                    } else if b == b'-' && l.get(i + 1) == Some(&b'-') {
                        return Ok(());
                    } else if b == b'/' && l.get(i + 1) == Some(&b'*') {
                        self.mode = Mode::Block(1);
                        i += 2;
                    } else if b == b'\'' {
                        self.token();
                        let escapes = i > 0
                            && matches!(l[i - 1], b'e' | b'E')
                            && (i < 2 || !is_ident(l[i - 2]));
                        self.mode = Mode::Single { escapes };
                        i += 1;
                    } else if b == b'"' {
                        self.token();
                        self.mode = Mode::Double;
                        i += 1;
                    } else if b == b'$' {
                        self.token();
                        match dollar_tag(&l[i..]) {
                            Some(tag) => {
                                i += tag.len() + 2;
                                self.mode = Mode::Dollar(tag);
                            }
                            None => i += 1,
                        }
                    } else if b == b';' {
                        self.end_statement(i == last_nonws)?;
                        i += 1;
                    } else if is_ident(b) {
                        let start = i;
                        while i < l.len() && (is_ident(l[i]) || l[i] == b'$') {
                            i += 1;
                        }
                        self.word(&l[start..i]);
                    } else {
                        self.token();
                        i += 1;
                    }
                }
            }
        }
        Ok(())
    }

    fn token(&mut self) {
        if self.words.is_empty() {
            self.stmt_line = self.line_no;
        }
    }

    fn word(&mut self, w: &[u8]) {
        self.token();
        if self.words.len() < MAX_WORDS {
            self.words
                .push(String::from_utf8_lossy(w).to_ascii_lowercase());
        }
    }

    fn meta(&mut self, rest: &[u8]) -> Result<(), PlainSqlIssue> {
        // `\restrict KEY` / `\unrestrict KEY`: the whole remainder must be the command and an
        // alphanumeric key, since a backslash inside the arguments would start another command.
        let text = rest.trim_ascii_end();
        for cmd in [&b"\\restrict"[..], b"\\unrestrict"] {
            if let Some(key) = text.strip_prefix(cmd) {
                let key = key.trim_ascii_start();
                if key.len() < text.len() - cmd.len()
                    && !key.is_empty()
                    && key.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_')
                {
                    return Ok(());
                }
            }
        }
        Err(self.issue(snippet(rest), IssueReason::MetaCommand))
    }

    fn end_statement(&mut self, last_on_line: bool) -> Result<(), PlainSqlIssue> {
        let words = std::mem::take(&mut self.words);
        let w: Vec<&str> = words.iter().map(String::as_str).collect();
        let first = |i: usize| w.get(i).copied().unwrap_or("");
        if matches!(first(0), "create" | "drop" | "alter")
            && (matches!(first(1), "database" | "tablespace" | "role" | "group")
                || (first(1) == "user" && first(2) != "mapping"))
        {
            return Err(self.issue(
                format!("{} {}", first(0).to_uppercase(), first(1).to_uppercase()),
                IssueReason::ServerLevelStatement,
            ));
        }
        if first(0) == "alter" && first(1) == "system" {
            return Err(self.issue("ALTER SYSTEM".into(), IssueReason::ServerLevelStatement));
        }
        if first(0) == "copy" {
            if w.contains(&"program") || w.contains(&"to") || !w.contains(&"stdin") {
                return Err(self.issue(
                    "COPY to or from a file or program".into(),
                    IssueReason::ServerLevelStatement,
                ));
            }
            if last_on_line && self.stmt_line == self.line_no {
                self.enter_copy = true;
            }
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<(), PlainSqlIssue> {
        if !self.words.is_empty() && matches!(self.mode, Mode::Normal) {
            self.end_statement(false)?;
        }
        Ok(())
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// `$tag$` at the start of `s` (tag possibly empty), as psql's lexer reads it.
fn dollar_tag(s: &[u8]) -> Option<Vec<u8>> {
    let mut j = 1;
    if let Some(&c) = s.get(1) {
        if c.is_ascii_digit() {
            return None;
        }
    }
    while j < s.len() && (is_ident(s[j])) {
        j += 1;
    }
    (s.get(j) == Some(&b'$')).then(|| s[1..j].to_vec())
}

/// Scan `path` as a plain-SQL dump. `Ok(None)` is clean; `Ok(Some(issue))` is the first thing
/// that must not be run.
pub fn scan_plain_sql(path: &Path) -> std::io::Result<Option<PlainSqlIssue>> {
    use std::io::Read;
    let mut reader = BufReader::with_capacity(1 << 20, std::fs::File::open(path)?);
    let mut sc = Scanner::new();
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = (&mut reader)
            .take(MAX_LINE + 1)
            .read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        if n as u64 > MAX_LINE {
            sc.line_no += 1;
            return Ok(Some(
                sc.issue("a line over 16 MiB".into(), IssueReason::Unverifiable),
            ));
        }
        if let Err(issue) = sc.line(&buf) {
            return Ok(Some(issue));
        }
    }
    Ok(sc.finish().err())
}

/// Refuse to run a plain-SQL dump that could act outside the database it is restored into.
/// Blocking file IO: call from `spawn_blocking` in async code.
pub fn check_plain_sql_restorable(path: &Path) -> AppResult<()> {
    let issue = scan_plain_sql(path).map_err(|e| {
        AppError::new(ErrorKind::Disk, "Could not read the SQL backup file")
            .with_detail(format!("{}: {e}", path.display()))
    })?;
    let Some(issue) = issue else {
        return Ok(());
    };
    let what = match issue.reason {
        IssueReason::MetaCommand => {
            format!("the psql command `{}`, which psql would run", issue.found)
        }
        IssueReason::ServerLevelStatement => format!(
            "`{}`, which acts outside the database being restored",
            issue.found
        ),
        IssueReason::Unverifiable => format!("{}, which cannot be checked", issue.found),
    };
    Err(AppError::new(
        ErrorKind::Config,
        format!(
            "This SQL backup (line {}) contains {what}, so pgWhy will not restore it",
            issue.line
        ),
    )
    .with_hint(
        "Take the dump again without the create and clean options (no --create, no --clean), \
         or dump with --format=custom",
    )
    .with_data(json!({
        "cause": "plain_sql_unsafe",
        "line": issue.line,
        "found": issue.found,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(text: &str) -> Option<PlainSqlIssue> {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("d.sql");
        std::fs::write(&p, text).unwrap();
        scan_plain_sql(&p).unwrap()
    }

    #[test]
    fn a_normal_pg_dump_is_clean() {
        let dump = "--\n-- PostgreSQL database dump\n--\n\n\\restrict aB3_x9\n\nSET statement_timeout = 0;\nSET standard_conforming_strings = on;\nSELECT pg_catalog.set_config('search_path', '', false);\n-- a comment with \\! in it\nCREATE TABLE public.t (id integer, v text);\nCREATE FUNCTION public.f() RETURNS text LANGUAGE sql AS $$ select 'a\\b' $$;\nCOMMENT ON TABLE public.t IS 'it''s a \\ path';\nINSERT INTO public.t VALUES (1, E'x\\'y');\nCOPY public.t (id, v) FROM stdin;\n1\ta\\\\b\\N\n2\t\\N\n\\.\n\n\\unrestrict aB3_x9\n";
        assert_eq!(scan(dump), None);
    }

    #[test]
    fn meta_commands_are_refused() {
        for bad in [
            "\\! rm -rf /\n",
            "\\c other\n",
            "\\connect other\n",
            "\\i /etc/x.sql\n",
            "\\o | cat\n",
            "\\copy t to program 'x'\n",
            "select 1 \\gexec\n",
            "\\restrict abc\\! x\n",
            "\\restrict\n",
            "select 1\n\\\\\n",
        ] {
            let i = scan(bad).unwrap_or_else(|| panic!("{bad:?} passed"));
            assert_eq!(i.reason, IssueReason::MetaCommand, "{bad:?}");
        }
    }

    #[test]
    fn database_level_statements_are_refused() {
        for bad in [
            "DROP DATABASE shop;\n",
            "drop database if exists shop;",
            "CREATE DATABASE shop WITH TEMPLATE = template0;\n",
            "ALTER DATABASE shop RENAME TO x;\n",
            "alter\n  database shop set x = 1;\n",
            "CREATE ROLE evil SUPERUSER;\n",
            "ALTER SYSTEM SET x = 1;\n",
            "COPY t FROM PROGRAM 'x';\n",
            "COPY t TO '/tmp/x';\n",
            "COPY t FROM '/etc/passwd';\n",
        ] {
            let i = scan(bad).unwrap_or_else(|| panic!("{bad:?} passed"));
            assert_eq!(i.reason, IssueReason::ServerLevelStatement, "{bad:?}");
        }
        // Mentioned only inside a string or comment.
        assert_eq!(
            scan("-- DROP DATABASE x;\nSELECT 'DROP DATABASE x;';\n"),
            None
        );
        assert_eq!(scan("CREATE USER MAPPING FOR u SERVER s;\n"), None);
    }

    #[test]
    fn backslashes_hidden_by_sql_syntax_are_not_commands() {
        assert_eq!(scan("/* \\! x\n \\c y */ select 1;\n"), None);
        assert_eq!(scan("select $a$\n\\! x\n$a$;\n"), None);
        assert_eq!(scan("select 'multi\n\\! x\nline';\n"), None);
        // ...but the same text after the quote closes is a command.
        assert!(scan("select 'x'\n\\! x\n").is_some());
        assert!(scan("select 'x' \\! y\n").is_some());
    }

    #[test]
    fn copy_data_cannot_smuggle_commands() {
        assert!(scan("COPY t (a) FROM stdin;\n1\n\\! evil\n\\.\n").is_some());
        assert!(scan("COPY t (a) FROM stdin;\nx\\!y\n\\.\n").is_some());
        // Data resumes as SQL after the end marker.
        assert!(scan("COPY t (a) FROM stdin;\n1\n\\.\n\\! evil\n").is_some());
        // A COPY that is not at the start of a statement does not open a data block.
        assert!(scan("select 1,\nCOPY t (a) FROM stdin;\n\\! evil\n\\.\n").is_some());
    }

    #[test]
    fn a_backslash_before_a_closing_quote_is_unverifiable() {
        let i = scan("INSERT INTO t VALUES ('C:\\');\n").unwrap();
        assert_eq!(i.reason, IssueReason::Unverifiable);
    }

    #[test]
    fn pg_dumps_own_setting_makes_a_trailing_backslash_readable() {
        let on = "SET standard_conforming_strings = on;\n";
        assert_eq!(scan(&format!("{on}INSERT INTO t VALUES ('C:\\');\n")), None);
        // what follows the string is still seen
        let i = scan(&format!("{on}INSERT INTO t VALUES ('C:\\');\n\\! id\n")).unwrap();
        assert_eq!(i.reason, IssueReason::MetaCommand);
        // any other mention of the setting, and its value is no longer known
        for other in [
            "SET standard_conforming_strings = off;\n",
            "SELECT set_config('standard_conforming_strings', 'off', false);\n",
            "DO $$ begin set standard_conforming_strings = off; end $$;\n",
        ] {
            let i = scan(&format!("{on}{other}INSERT INTO t VALUES ('C:\\');\n")).unwrap();
            assert_eq!(i.reason, IssueReason::Unverifiable, "{other}");
        }
    }
}
