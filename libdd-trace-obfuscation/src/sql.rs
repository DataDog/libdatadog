// Copyright 2023-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

mod default_mode;

use crate::obfuscation_config::{DbmsKind, SqlConfig, SqlObfuscationMode};

const fn is_whitespace(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0B | 0x0C)
}

const fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b > 127
}

const fn is_ident_char(b: u8) -> bool {
    // Go's scanIdentifier includes '.*$' as continuation chars in addition to alnum/_.
    // '@' is in Go's isLetter (isLeadingLetter) so it continues identifiers too.
    // '.' is handled separately (qualifier), but '*', '$', '@' are included here.
    b.is_ascii_alphanumeric()
        || b == b'_'
        || b == b'$'
        || b == b'#'
        || b == b'*'
        || b == b'@'
        || b > 127
}

/// Replace trailing digit sequences in identifier with `?`
/// e.g., `sales_2019_07_01` → sales_?_?_?
///       item1001 → item?
///       ddh19 → ddh?
fn apply_replace_digits(ident: &str) -> String {
    let bytes = ident.as_bytes();
    let mut result = String::with_capacity(ident.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            result.push('?');
        } else {
            // Push char as UTF-8
            let c = ident[i..].chars().next().unwrap_or(' ');
            result.push(c);
            i += c.len_utf8();
        }
    }
    result
}

/// Find the end of a dollar-quoted string $tag$...$tag$ as the default (`Unspecified`) mode scans
/// it. Returns (`inner_start`, `inner_end`, `outer_end`), or None when the opening or closing tag
/// is missing, in which case the string runs to the end of the input.
///
/// Like the Agent's legacy tokenizer, the tag is everything up to the next `$`, so it may hold
/// spaces, symbols or newlines. Unlike it, the closing tag is matched on whole characters, so a
/// non-ASCII tag such as `$é$...$é$` closes.
fn find_dollar_quote_end(s: &str, start: usize) -> Option<(usize, usize, usize)> {
    let tag_len = s.get(start + 1..)?.find('$')? + 2;
    find_closing_dollar_tag(s, start, tag_len)
}

/// Find the closing tag of the dollar-quoted string whose opening tag is `s[start..start +
/// tag_len]`. Returns (`inner_start`, `inner_end`, `outer_end`), or None when it never closes.
fn find_closing_dollar_tag(s: &str, start: usize, tag_len: usize) -> Option<(usize, usize, usize)> {
    let inner_start = start + tag_len;
    let tag = s.get(start..inner_start)?;
    let inner_end = inner_start + s.get(inner_start..)?.find(tag)?;
    Some((inner_start, inner_end, inner_end + tag_len))
}

/// The tag of the dollar-quoted strings whose body `dollar_quoted_func` obfuscates as SQL.
///
/// Only these bodies are obfuscated recursively, and a body ends at the first `$func$`, so it
/// cannot hold another one: the recursion is never more than one level deep. Recursing into any
/// other dollar-quoted string would let nested strings (`$a$$b$...$b$$a$`) overflow the stack.
const DOLLAR_QUOTED_FUNC_TAG: &str = "$func$";

/// go-sqllexer's `isLetter`: an ASCII letter, `_`, or a non-ASCII letter.
fn is_sqllexer_letter(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_' || (!c.is_ascii() && c.is_alphabetic())
}

/// go-sqllexer's `isAlphaNumeric`: a character of a bind parameter or system variable.
fn is_parameter_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The words that go-sqllexer ends at a `.`, so that a literal can follow (`SELECT.5`). Sorted.
#[rustfmt::skip]
const SQLLEXER_KEYWORDS: &[&str] = &[
    "ADD", "ALL", "ALTER", "ANALYZE", "AND", "ANY", "AS", "ASC", "ASSERTION", "BEGIN", "BETWEEN",
    "BY", "CASE", "CHECK", "CLONE", "CLUSTER", "COLUMN", "COMMIT", "CONSTRAINT", "COPY", "CREATE",
    "CUBE", "DATABASE", "DECLARE", "DEFAULT", "DELETE", "DESC", "DISTINCT", "DOMAIN", "DROP",
    "ELSE", "END", "ESCAPE", "EXEC", "EXECUTE", "EXISTS", "EXPLAIN", "FALSE", "FOREIGN", "FROM",
    "GRANT", "GROUP", "HAVING", "IF", "ILIKE", "IN", "INDEX", "INNER", "INSERT", "INTO", "IS",
    "JOIN", "KEY", "LATERAL", "LEFT", "LIKE", "LIMIT", "LITERAL", "MERGE", "NOT", "NULL", "OF",
    "OFFSET", "ON", "ONLY", "OR", "ORDER", "OUT", "OUTER", "PLPGSQL", "PRIMARY", "PROC",
    "PROCEDURE", "RECURSIVE", "REPLACE", "RETURNING", "RETURNS", "REVOKE", "RIGHT", "ROLLBACK",
    "ROLLUP", "ROWNUM", "SELECT", "SET", "SKIP", "SOME", "STRAIGHT_JOIN", "TABLE", "TEMPORARY",
    "TOP", "TRIGGER", "TRUE", "TRUNCATE", "UNION", "UNIQUE", "UNLOGGED", "UPDATE", "USE", "USING",
    "VACUUM", "VALUES", "VIEW", "WHERE", "WINDOW", "WITH",
];

fn is_sqllexer_keyword(word: &str) -> bool {
    let word = word.bytes().map(|b| b.to_ascii_uppercase());
    SQLLEXER_KEYWORDS
        .binary_search_by(|keyword| keyword.bytes().cmp(word.clone()))
        .is_ok()
}

/// A character of a dollar-quote tag in the go-sqllexer modes: an ASCII letter, digit or `_`, or
/// any non-ASCII character, as `PostgreSQL` accepts. go-sqllexer v0.2.7 only takes non-ASCII
/// letters and numbers (`isAlphaNumeric`), so it emits a string such as `$€$secret$€$` as sent;
/// we replace it instead.
const fn is_dollar_tag_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || !c.is_ascii()
}

/// Whether `bytes[pos]` continues a number in `base`: a digit, or a `_` separator before a digit.
fn is_number_byte(bytes: &[u8], pos: usize, base: u32) -> bool {
    let is_digit = |pos| {
        bytes
            .get(pos)
            .is_some_and(|&b| char::from(b).is_digit(base))
    };
    is_digit(pos) || (bytes.get(pos) == Some(&b'_') && is_digit(pos + 1))
}

/// The base of the prefixed number (`0x1F`, `0b10`, `0o17`) that starts at `pos`, if there is one.
/// Like the Agent, `0x` needs no digit after it, but `0b` and `0o` do.
fn number_prefix_base(bytes: &[u8], pos: usize) -> Option<u32> {
    let base = match bytes.get(pos..pos + 2)? {
        b"0x" | b"0X" => return Some(16),
        b"0b" | b"0B" => 2,
        b"0o" | b"0O" => 8,
        _ => return None,
    };
    is_number_byte(bytes, pos + 2, base).then_some(base)
}

/// Returns the index just past the Oracle quoted string (`q'[it's]'`) whose opening quote is at
/// `quote`, or `None` when it never closes. Only its closing delimiter followed by a quote ends it.
fn find_oracle_quote_end(s: &str, quote: usize) -> Option<usize> {
    let mut chars = s.get(quote + 1..)?.chars();
    let closing = match chars.next()? {
        '[' => ']',
        '{' => '}',
        '(' => ')',
        '<' => '>',
        c => c,
    };
    let body = chars.as_str();
    let terminator = format!("{closing}'");
    let end = body.find(&terminator)? + terminator.len();
    Some(s.len() - body.len() + end)
}

/// The tokenizer of the go-sqllexer modes (`ObfuscateOnly`, `ObfuscateAndNormalize` and
/// `NormalizeOnly`). It accepts any input.
struct Tokenizer<'a> {
    s: &'a str,
    bytes: &'a [u8],
    pos: usize,
    result: String,
    dbms: DbmsKind,
    config: &'a SqlConfig,
    // For alias stripping: length of result before we emitted the most recent ' AS' segment
    before_as_len: Option<usize>,
    // After SAVEPOINT keyword, next token should become ?
    pending_savepoint: bool,
    // True when the last emitted operator was a standalone = (assignment/comparison)
    // Used to detect value context for double-quoted strings
    last_was_assign: bool,
    // The length of result before an open `{`, and how many are open
    brace: Option<(usize, usize)>,
    // The end of the last comment
    comment_end: usize,
    // The length of result before the first string with a quote right after a backslash. The query
    // may come from a dialect that reads that quote the other way.
    misreadable_from: Option<usize>,
    // True when a string never closed, or a comment after `misreadable_from` held a quote. Either
    // is a sign that we did misread one.
    has_stray_quote: bool,
}

impl<'a> Tokenizer<'a> {
    fn new(s: &'a str, config: &'a SqlConfig, dbms: DbmsKind) -> Self {
        Self {
            s,
            bytes: s.as_bytes(),
            pos: 0,
            result: String::with_capacity(s.len()),
            dbms,
            config,
            before_as_len: None,
            pending_savepoint: false,
            last_was_assign: false,
            brace: None,
            comment_end: 0,
            misreadable_from: None,
            has_stray_quote: false,
        }
    }

    /// Drops the output after `len`, and moves a mark that pointed into it.
    fn truncate_result(&mut self, len: usize) {
        self.result.truncate(len);
        self.misreadable_from = self.misreadable_from.map(|from| from.min(len));
    }

    /// Closes one `{`. Once all are closed, replaces what was written since the first with `?`.
    fn close_brace(&mut self) {
        if let Some((start, depth)) = self.brace {
            self.brace = (depth > 1).then_some((start, depth - 1));
            if depth == 1 {
                self.truncate_result(start);
                self.before_as_len = None;
                self.pending_savepoint = false;
                self.emit_placeholder();
            }
        }
    }

    fn peek(&self, offset: usize) -> Option<u8> {
        self.bytes.get(self.pos + offset).copied()
    }

    const fn at_end(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    const fn is_normalize_only(&self) -> bool {
        matches!(
            self.config.obfuscation_mode,
            SqlObfuscationMode::NormalizeOnly
        )
    }

    const fn is_obfuscate_only(&self) -> bool {
        matches!(
            self.config.obfuscation_mode,
            SqlObfuscationMode::ObfuscateOnly
        )
    }

    const fn last_char(&self) -> Option<u8> {
        self.result.as_bytes().last().copied()
    }

    /// Push a space if result doesn't already end with one (and result is non-empty).
    /// Does NOT add space after `.` (qualifier separator).
    fn space(&mut self) {
        if !self.result.is_empty()
            && self.last_char() != Some(b' ')
            && !(self.last_char() == Some(b'.') && {
                // Only suppress space after '.' when it acts as a qualifier separator
                // (preceded by an identifier character like "table.column").
                // For standalone '.' at the start or after operators, add the space.
                let len = self.result.len();
                if len < 2 {
                    false
                } else {
                    let before_dot = self.result.as_bytes()[len - 2];
                    before_dot.is_ascii_alphanumeric()
                        || before_dot == b'_'
                        || before_dot == b'"'
                        || before_dot == b']'
                        || before_dot == b'#'
                        || before_dot == b'?'
                        || before_dot > 127 // Non-ASCII identifier chars
                }
            })
            && !(self.last_char() == Some(b'(')
                && (self.config.remove_space_between_parentheses || self.is_obfuscate_only()))
        {
            self.result.push(' ');
        }
    }

    /// Emit a token, adding a space before it if needed.
    fn emit(&mut self, token: &str) {
        self.space();
        self.result.push_str(token);
        self.last_was_assign = false;
    }

    fn emit_placeholder(&mut self) {
        self.emit("?");
    }

    fn skip_whitespace(&mut self) {
        while !self.at_end() && is_whitespace(self.bytes[self.pos]) {
            self.pos += 1;
        }
        // Also skip Unicode whitespace (e.g. U+2003 EM SPACE) — Go uses unicode.IsSpace
        while !self.at_end() && self.bytes[self.pos] > 127 {
            if let Some(c) = self.s[self.pos..].chars().next()
                && c.is_whitespace()
            {
                self.pos += c.len_utf8();
                // There may be ASCII whitespace after, loop again
                while !self.at_end() && is_whitespace(self.bytes[self.pos]) {
                    self.pos += 1;
                }
                continue;
            }
            break;
        }
    }

    /// Moves past the comment that starts here. Returns false if none does.
    fn skip_comment(&mut self) -> bool {
        let start = self.pos;
        let mut is_closed = false;
        match &self.bytes[start..] {
            [b'-', b'-', ..] => self.skip_line_comment(),
            // Only MySQL has these.
            [b'#', ..] if matches!(self.dbms, DbmsKind::Mysql) => self.skip_line_comment(),
            [b'/', b'*', ..] => {
                self.pos += 2;
                is_closed = self.skip_block_comment();
            }
            _ => return false,
        }
        self.comment_end = self.pos;
        if self.misreadable_from.is_some() {
            let comment = &self.bytes[start..self.pos];
            let delimiters: &[u8] = match self.dbms {
                DbmsKind::Mysql => b"'\"",
                _ => b"'",
            };
            // A closed comment with pairs of quotes, as in `/*key='value'*/`, hides no misread
            // quote: some string outside it still never closes.
            self.has_stray_quote |= delimiters.iter().any(|delimiter| {
                let mut quotes = comment.iter().filter(|b| *b == delimiter);
                if is_closed {
                    quotes.count() % 2 == 1
                } else {
                    quotes.next().is_some()
                }
            });
        }
        true
    }

    const fn skip_line_comment(&mut self) {
        while !self.at_end() && self.bytes[self.pos] != b'\n' {
            self.pos += 1;
        }
    }

    /// Returns false if the comment never closes.
    const fn skip_block_comment(&mut self) -> bool {
        // We've already consumed '/*', now find '*/'
        while self.pos + 1 < self.bytes.len() {
            if self.bytes[self.pos] == b'*' && self.bytes[self.pos + 1] == b'/' {
                self.pos += 2;
                return true;
            }
            self.pos += 1;
        }
        // Malformed - skip to end
        self.pos = self.bytes.len();
        false
    }

    /// Whether a backslash in the string that opens at `quote` escapes the next character.
    ///
    /// Like go-sqllexer, we go by the dialect. `PostgreSQL` reads one as an escape only in
    /// `E'...'`.
    fn has_backslash_escapes(&self, quote: usize) -> bool {
        match self.dbms {
            DbmsKind::Mssql | DbmsKind::Oracle | DbmsKind::Db2 => false,
            DbmsKind::Postgresql => {
                let mut before = self.s[..quote].chars().rev();
                matches!(before.next(), Some('e' | 'E'))
                    && !before
                        .next()
                        .is_some_and(|c| is_sqllexer_letter(c) || c.is_ascii_digit())
            }
            _ => true,
        }
    }

    /// Whether the string that opens at `quote` is the `'\'` of `ESCAPE '\'` or `ESCAPE N'\'`. The
    /// clause takes a single character, so that string is complete in every dialect.
    fn is_escape_clause(&self, quote: usize) -> bool {
        let delimiter = self.bytes[quote];
        let Some(rest) = self.s[quote + 1..].strip_prefix('\\') else {
            return false;
        };
        let before = &self.s[..quote];
        rest.starts_with(char::from(delimiter))
            && !rest[1..].starts_with(|c| c == char::from(delimiter) || is_parameter_char(c))
            && before
                .strip_suffix(['N', 'n'])
                .unwrap_or(before)
                .trim_end()
                .rsplit(|c| !is_parameter_char(c))
                .next()
                .is_some_and(|word| word.eq_ignore_ascii_case("escape"))
    }

    /// Moves past the string that opens here, or to the end of the input when it never closes. A
    /// doubled delimiter stands for one, as in `'it''s'`.
    fn skip_string(&mut self) {
        if self.is_escape_clause(self.pos) {
            self.pos += 3;
            return;
        }
        let delimiter = self.bytes[self.pos];
        let has_escapes = self.has_backslash_escapes(self.pos);
        let mut after_backslash = false;
        self.pos += 1;
        while let Some(b) = self.peek(0) {
            self.pos += 1;
            if b == delimiter {
                if after_backslash {
                    self.misreadable_from.get_or_insert(self.result.len());
                }
                if !(after_backslash && has_escapes) {
                    if self.peek(0) != Some(delimiter) {
                        return;
                    }
                    self.pos += 1;
                }
            }
            after_backslash = b == b'\\' && !after_backslash;
        }
        self.has_stray_quote = true;
    }

    /// Handle a quoted string: emit '?'
    fn handle_quoted_string(&mut self) {
        let str_start = self.pos;
        self.skip_string();
        self.emit_quoted_string(str_start);
    }

    /// Whether an Oracle quoted string, `q'[it's]'` or `nq'[it's]'` in any case, starts here.
    ///
    /// Like go-sqllexer, only for an Oracle DBMS.
    fn at_oracle_quoted_string(&self) -> bool {
        // Only look at a fixed prefix: searching for the quote would be quadratic.
        match &self.bytes[self.pos..] {
            [b'q' | b'Q', b'\'', delimiter, ..]
            | [b'n' | b'N', b'q' | b'Q', b'\'', delimiter, ..] => {
                self.dbms == DbmsKind::Oracle && !matches!(delimiter, b' ' | b'\t' | b'\n' | b'\r')
            }
            _ => false,
        }
    }

    /// Handle the string found by [`Self::at_oracle_quoted_string`]. One that never closes runs to
    /// the end of the input.
    fn handle_oracle_quoted_string(&mut self) {
        let start = self.pos;
        let quote = start + self.s[start..].find('\'').unwrap_or_default();
        self.pos = find_oracle_quote_end(self.s, quote).unwrap_or_else(|| {
            self.has_stray_quote = true;
            self.s.len()
        });
        self.emit_quoted_string(start);
    }

    /// Emit the quoted string `s[str_start..self.pos]`: '?', or as sent when it must be kept.
    fn emit_quoted_string(&mut self, str_start: usize) {
        if self.is_normalize_only() {
            // Keep the string as-is (don't quantize)
            let raw = &self.s[str_start..self.pos].to_string();
            if !self.maybe_consume_alias_next() {
                self.emit(raw);
            }
            return;
        }
        if !self.maybe_consume_alias_next() {
            self.emit_placeholder();
        }
    }

    /// Called when we're about to emit a real token after 'AS'.
    /// If we're in alias-stripping mode, truncate result to before 'AS' and return true (skip
    /// token).
    fn maybe_consume_alias_next(&mut self) -> bool {
        if let Some(before_len) = self.before_as_len.take() {
            // Truncate result to remove the ' AS' we emitted
            self.truncate_result(before_len);
            return true; // caller should skip emitting the token
        }
        false
    }

    /// Emit an identifier token (handles NULL/bool/AS).
    fn emit_identifier(&mut self, ident: &str) {
        let lower = ident.to_ascii_lowercase();

        // If we're in pending_savepoint state, the next token becomes ?
        if self.pending_savepoint {
            self.pending_savepoint = false;
            if self.maybe_consume_alias_next() {
                return;
            }
            self.emit_placeholder();
            return;
        }

        // Handle NULL
        if !self.config.keep_null && !self.is_normalize_only() && lower == "null" {
            if self.maybe_consume_alias_next() {
                return;
            }
            self.emit_placeholder();
            return;
        }

        // Handle boolean literals
        if !self.config.keep_boolean
            && !self.is_normalize_only()
            && (lower == "true" || lower == "false")
        {
            if self.maybe_consume_alias_next() {
                return;
            }
            self.emit_placeholder();
            return;
        }

        // Handle AS keyword for alias stripping
        // Alias stripping does NOT apply in obfuscate_only
        // (go-sqllexer obfuscator does not strip aliases)
        if !self.config.keep_sql_alias
            && !self.is_normalize_only()
            && !self.is_obfuscate_only()
            && lower == "as"
        {
            // Don't consume alias here - emit AS but remember where to truncate
            // Trim trailing space from result if any
            if self.last_char() == Some(b' ') {
                self.truncate_result(self.result.len() - 1);
            }
            let before_len = self.result.len();
            self.space();
            self.result.push_str(ident);
            self.before_as_len = Some(before_len);
            return;
        }

        // SQL control-flow keywords should NOT be consumed as aliases
        // (e.g., `CREATE PROCEDURE TestProc AS BEGIN ...` — BEGIN is not an alias)
        // The `AS` is already in self.result; just clear before_as_len to keep it.
        // Go's discardFilter discards the token after AS unconditionally (except '[' which triggers
        // MSSQL bracketed identifier mode). However, SQL block-start keywords like BEGIN should not
        // be consumed as aliases (e.g., CREATE PROCEDURE ... AS BEGIN).
        // We keep the exclusion list minimal: only true SQL block-starters that cannot be aliases.
        if self.before_as_len.is_some()
            && matches!(
                lower.as_str(),
                "begin"
                    | "end"
                    | "select"
                    | "insert"
                    | "update"
                    | "delete"
                    | "from"
                    | "where"
                    | "join"
                    | "on"
                    | "set"
                    | "values"
                    | "into"
                    | "group"
                    | "order"
                    | "having"
                    | "union"
                    | "intersect"
                    | "except"
                    | "limit"
                    | "offset"
                    | "with"
                    | "create"
                    | "drop"
                    | "alter"
                    | "truncate"
            )
        {
            self.before_as_len = None;
        }

        if self.maybe_consume_alias_next() {
            return;
        }

        // After emitting SAVEPOINT, the next identifier/literal becomes ?
        if lower == "savepoint" {
            self.pending_savepoint = true;
        }

        let out = if self.config.replace_digits {
            apply_replace_digits(ident)
        } else {
            ident.to_string()
        };
        self.emit(&out);
    }

    /// After emitting a backtick/double-quote identifier, check if followed by '.' and another
    /// quoted ident.
    fn handle_dot_after_quoted_ident(&mut self) {
        if !self.at_end() && self.bytes[self.pos] == b'.' {
            let next = self.bytes.get(self.pos + 1).copied();
            // In obfuscate_only mode, preserve input spacing (no spaces around dots)
            if self.is_obfuscate_only() {
                self.result.push('.');
                self.pos += 1;
                return;
            }
            match next {
                Some(b'`' | b'"' | b'[') => {
                    self.result.push_str(" . ");
                    self.pos += 1; // skip '.'
                }
                Some(b'*') => {
                    self.result.push_str(".*");
                    self.pos += 2;
                }
                Some(c) if is_ident_start(c) => {
                    self.result.push_str(" . ");
                    self.pos += 1; // skip '.'
                }
                _ => {
                    self.result.push('.');
                    self.pos += 1;
                }
            }
        }
    }

    /// After emitting a bracket identifier, check if followed by '.' and another bracket ident.
    fn handle_dot_after_bracket_ident(&mut self) {
        if !self.at_end() && self.bytes[self.pos] == b'.' {
            let next = self.bytes.get(self.pos + 1).copied();
            if next == Some(b'[') {
                self.result.push_str(" . ");
            } else {
                self.result.push('.');
            }
            self.pos += 1;
        }
    }

    /// Consume and emit the rest of a numeric literal starting at current pos.
    ///
    /// Like go-sqllexer, reads any run of digits, dots and exponents, so `1.2.3` and `1ee9` are one
    /// number. Letter suffixes such as the `f` of `1f` are not part of it.
    fn consume_number(&mut self) {
        if let Some(base) = number_prefix_base(self.bytes, self.pos) {
            self.pos += 2;
            while is_number_byte(self.bytes, self.pos, base) {
                self.pos += 1;
            }
            return;
        }
        while let Some(&b) = self.bytes.get(self.pos) {
            match b {
                b'e' | b'E' if matches!(self.peek(1), Some(b'+' | b'-')) => self.pos += 2,
                b'e' | b'E' | b'.' => self.pos += 1,
                _ if is_number_byte(self.bytes, self.pos, 10) => self.pos += 1,
                _ => break,
            }
        }
    }

    /// A `$` that is not a positional parameter in the go-sqllexer modes (`ObfuscateOnly`,
    /// `ObfuscateAndNormalize` and `NormalizeOnly`), matching go-sqllexer v0.2.7.
    ///
    /// The tag is ASCII letters, digits, `_` and non-ASCII characters (see
    /// [`is_dollar_tag_char`]); a `$` not followed by such a tag and a second `$` does not open a
    /// dollar-quoted string, and is lexed as a `$identifier` or a lone `$`. A dollar-quoted string
    /// with no closing tag (e.g. in a truncated query) runs to the end of the input and becomes
    /// `?`, or is kept as sent in `NormalizeOnly`. A closed one is emitted as
    /// [`Self::emit_dollar_quoted`] says.
    fn sqllexer_dollar(&mut self) {
        let start = self.pos;
        let rest = &self.s[start + 1..];
        let tag_end = start + 1 + rest.find(|c| !is_dollar_tag_char(c)).unwrap_or(rest.len());
        let starts_name = rest.starts_with(is_sqllexer_letter);
        // SQL Server has names such as `$action`, and no dollar-quoted strings with a tag.
        if self.bytes.get(tag_end) != Some(&b'$')
            || (starts_name && matches!(self.dbms, DbmsKind::Mssql))
        {
            // Not a dollar-quoted string, e.g. `$foo` or `$(`.
            self.pos += 1;
            if starts_name {
                self.pos = self.identifier_end(self.pos);
                self.emit_identifier(&self.s[start..self.pos]);
            } else {
                self.before_as_len = None;
                self.emit("$");
            }
            return;
        }
        // go-sqllexer does not drop a string that follows `AS`.
        self.before_as_len = None;
        let Some((inner_start, inner_end, outer_end)) =
            find_closing_dollar_tag(self.s, start, tag_end + 1 - start)
        else {
            // Unterminated: the string runs to the end of the input.
            self.pos = self.bytes.len();
            self.has_stray_quote = true;
            if self.is_normalize_only() {
                self.emit(&self.s[start..]);
            } else {
                self.emit_placeholder();
            }
            return;
        };
        self.pos = outer_end;
        self.emit_dollar_quoted(start, inner_start, inner_end);
    }

    /// Emits the closed dollar-quoted string `s[start..self.pos]` whose body is
    /// `s[inner_start..inner_end]`. It becomes `?`, or is kept as sent in `NormalizeOnly`, except
    /// that with `dollar_quoted_func`, or in `NormalizeOnly`, the body of a `$func$` string
    /// (case-sensitive) is obfuscated as SQL with the same configuration (see
    /// [`DOLLAR_QUOTED_FUNC_TAG`]).
    fn emit_dollar_quoted(&mut self, start: usize, inner_start: usize, inner_end: usize) {
        let s = self.s;
        let normalize_only = self.is_normalize_only();
        if &s[start..inner_start] == DOLLAR_QUOTED_FUNC_TAG
            && (normalize_only || self.config.dollar_quoted_func)
        {
            let body = obfuscate_sqllexer_mode(&s[inner_start..inner_end], self.config, self.dbms);
            self.emit_dollar_quoted_func(&body);
        } else if normalize_only {
            self.emit(&s[start..self.pos]);
        } else {
            self.emit_placeholder();
        }
    }

    fn emit_dollar_quoted_func(&mut self, body: &str) {
        self.space();
        self.result.push_str(DOLLAR_QUOTED_FUNC_TAG);
        self.result.push_str(body);
        self.result.push_str(DOLLAR_QUOTED_FUNC_TAG);
        self.last_was_assign = false;
    }

    /// The position of the `close` that ends the plain name starting at `start`: words of letters,
    /// digits and `_`, joined by single spaces, dots or dashes and not starting with a digit. Such
    /// a name holds nothing that go-sqllexer would mask or read as a quote.
    fn plain_name_end(&self, start: usize, close: u8) -> Option<usize> {
        let mut at_word_start = true;
        for (i, c) in self.s[start..].char_indices() {
            match c {
                ' ' | '.' | '-' if !at_word_start => at_word_start = true,
                '0'..='9' if !at_word_start => {}
                c if is_sqllexer_letter(c) => at_word_start = false,
                _ => {
                    let end = start + i;
                    return (!at_word_start && self.bytes[end] == close).then_some(end);
                }
            }
        }
        None
    }

    /// The position of the `]` that ends the bracketed alias starting at `start`. Only a name
    /// can follow `AS [`, so a quote in it is part of that name, as in `AS [it's]`.
    fn bracketed_alias_end(&self, start: usize) -> Option<usize> {
        let alias = &self.s[start..];
        let len = alias.find(['[', ']'])?;
        (alias.starts_with(is_sqllexer_letter) && alias[len..].starts_with(']'))
            .then_some(start + len)
    }

    /// The end of the identifier that starts at `start`, as go-sqllexer reads it. A double quote in
    /// it is an ordinary character, except that `."` opens a quoted part, where we stop.
    ///
    /// go-sqllexer also accepts `/`, `!` and `?`. We don't, because that would keep the `5` of
    /// `a/5`. It also reads the quote of `SELECT"it's"` as part of a name, and then shows what
    /// follows the apostrophe. We end a keyword there.
    fn identifier_end(&self, start: usize) -> usize {
        let rest = &self.s[start..];
        let is_mysql = matches!(self.dbms, DbmsKind::Mysql);
        let mut after_dot = false;
        for (i, c) in rest.char_indices() {
            match c {
                c if is_sqllexer_letter(c) => {}
                '.' if is_sqllexer_keyword(&rest[..i]) => return start + i, // `SELECT.5`
                '*' if after_dot => return start + i + 1,                   // `t.*`
                // The arms for `"` read what it opens.
                '"' if is_sqllexer_keyword(&rest[..i]) || (after_dot && !is_mysql) => {
                    if is_mysql || rest[i + 1..].contains('"') {
                        return start + i;
                    }
                }
                '.' | '$' | '#' | '@' | '"' | '0'..='9' => {}
                _ => return start + i,
            }
            after_dot = c == '.';
        }
        self.s.len()
    }

    /// Whether a parameter such as `:name` starts here. Only Oracle has numbered ones (`:1`):
    /// elsewhere, a number after a colon is a literal, as in `a[1:9]`.
    fn at_colon_parameter(&self) -> bool {
        let name = &self.s[self.pos + 1..];
        name.starts_with(is_sqllexer_letter)
            || (matches!(self.dbms, DbmsKind::Oracle) && name.starts_with(is_parameter_char))
    }

    /// The end of the parameter or variable name that starts at `start`. It has no dots or symbols.
    fn parameter_end(&self, start: usize) -> usize {
        let rest = &self.s[start..];
        start + rest.find(|c| !is_parameter_char(c)).unwrap_or(rest.len())
    }

    /// With `keep_json_path`, keeps the string or number that directly follows a JSON operator.
    fn keep_json_path_literal(&mut self, operator: usize) {
        // go-sqllexer reads an operator such as `<->` as one token, which is not a JSON operator.
        let is_json_operator = operator == self.comment_end
            || !self.bytes[..operator]
                .last()
                .is_some_and(|b| b"+-*/=<>!&|^%~?@:#".contains(b));
        if !self.config.keep_json_path || !is_json_operator {
            return;
        }
        // go-sqllexer takes any other whitespace for a token of its own.
        loop {
            match self.peek(0) {
                Some(b' ' | b'\t' | b'\n' | b'\r') => self.pos += 1,
                _ if self.skip_comment() => {}
                _ => break,
            }
        }
        let start = self.pos;
        match self.peek(0) {
            Some(b'\'') => self.skip_string(),
            Some(b'"') if matches!(self.dbms, DbmsKind::Mysql) => self.skip_string(),
            Some(b'0'..=b'9') => self.consume_number(),
            _ => return,
        }
        self.emit(&self.s[start..self.pos]);
    }

    /// Handles a `#` as go-sqllexer does for every DBMS but `MySQL`, where it starts a comment.
    ///
    /// It starts a name such as `#temp` for SQL Server. For any other DBMS it is a JSON operator
    /// (`#>>`, `#>`, `#-`) or a plain one. `obfuscate_only` keeps the spacing of the query, so
    /// there we emit `#temp` whole for every DBMS.
    fn sqllexer_hash(&mut self) {
        let start = self.pos;
        let rest = &self.s[start..];
        let is_sqlserver = matches!(self.dbms, DbmsKind::Mssql);
        let json_op = ["#>>", "#>", "#-"]
            .into_iter()
            .find(|op| !is_sqlserver && rest.starts_with(op));
        if let Some(op) = json_op {
            self.pos += op.len();
        } else {
            let name = rest.trim_start_matches('#');
            self.pos += rest.len() - name.len();
            if is_sqlserver || (self.is_obfuscate_only() && name.starts_with(is_sqllexer_letter)) {
                self.pos = self.identifier_end(self.pos);
            }
        }
        if is_sqlserver {
            if self.maybe_consume_alias_next() {
                return;
            }
        } else {
            // go-sqllexer only drops a name that follows `AS`.
            self.before_as_len = None;
        }
        let token = &self.s[start..self.pos];
        if self.config.replace_digits {
            self.emit(&apply_replace_digits(token));
        } else {
            self.emit(token);
        }
        if json_op.is_some() || self.last_char() == Some(b'#') {
            self.space();
        }
    }

    #[allow(clippy::too_many_lines, reason = "FIXME: split this function")]
    fn process(&mut self) {
        while !self.at_end() {
            let b = self.bytes[self.pos];

            match b {
                // Whitespace: normalize to single space
                b if is_whitespace(b) => {
                    self.pos += 1;
                    self.skip_whitespace();
                    // Don't push space if we're in alias-stripping mode (waiting for next token)
                    if self.before_as_len.is_none() {
                        self.space();
                    }
                }

                b'-' | b'/' | b'#' if self.skip_comment() => {}

                b'#' => self.sqllexer_hash(),

                // Semicolon
                b';' => {
                    self.pos += 1;
                    if self.is_obfuscate_only() || self.config.keep_trailing_semicolon {
                        if self.maybe_consume_alias_next() {
                            continue;
                        }
                        self.result.push(';');
                    }
                }

                // Opening paren
                b'(' => {
                    // Keep AS before ( (CTE body)
                    self.before_as_len = None;
                    self.pending_savepoint = false;
                    self.space();
                    self.result.push('(');
                    self.pos += 1;
                    if !self.config.remove_space_between_parentheses && !self.is_obfuscate_only() {
                        self.skip_whitespace();
                        self.result.push(' ');
                    }
                }

                // Closing paren
                b')' => {
                    if self.maybe_consume_alias_next() {
                        continue;
                    }
                    if !self.config.remove_space_between_parentheses && !self.is_obfuscate_only() {
                        // Add space before ) if needed (not after '(' or already spaced)
                        if !matches!(self.last_char(), Some(b'(' | b' ') | None) {
                            self.result.push(' ');
                        }
                    }
                    self.result.push(')');
                    self.pos += 1;
                }

                // Comma
                b',' => {
                    if self.maybe_consume_alias_next() {
                        continue;
                    }
                    self.pos += 1;
                    // Remove any trailing space before comma (input may have `token ,`)
                    if self.last_char() == Some(b' ') {
                        self.truncate_result(self.result.len() - 1);
                    }
                    self.result.push(',');
                    // Space after comma handled by next token's space() call
                }

                // Quoted string. MySQL reads double quotes as strings too.
                b'\'' => self.handle_quoted_string(),
                b'"' if matches!(self.dbms, DbmsKind::Mysql) => self.handle_quoted_string(),

                // go-sqllexer reads backticks as quotes only for MySQL. Elsewhere we still drop
                // them around a plain name, and otherwise a backtick is an ordinary character:
                // treating it as a quote could hide the start of a string.
                b'`' if !matches!(self.dbms, DbmsKind::Mysql)
                    && self
                        .plain_name_end(self.pos + 1, b'`')
                        .is_none_or(|end| self.bytes.get(end + 1) == Some(&b'`')) =>
                {
                    self.before_as_len = None;
                    self.emit("`");
                    self.pos += 1;
                }

                // Backtick identifier (MySQL-style, handle doubled backtick escaping)
                b'`' => {
                    self.pos += 1;
                    let mut ident_buf = String::new();
                    loop {
                        if self.at_end() {
                            break;
                        }
                        if self.bytes[self.pos] == b'`' {
                            if self.bytes.get(self.pos + 1) == Some(&b'`') {
                                // Escaped backtick
                                ident_buf.push('`');
                                self.pos += 2;
                            } else {
                                self.pos += 1; // skip closing backtick
                                break;
                            }
                        } else {
                            let c = self.s[self.pos..].chars().next().unwrap_or(' ');
                            ident_buf.push(c);
                            self.pos += c.len_utf8();
                        }
                    }
                    // Empty/whitespace-only backtick identifiers must keep their delimiters
                    // to avoid producing invalid SQL (matches Go's scanString behavior).
                    let out = if ident_buf.chars().all(char::is_whitespace) {
                        format!("`{ident_buf}`")
                    } else if self.config.replace_digits {
                        apply_replace_digits(&ident_buf)
                    } else {
                        ident_buf.clone()
                    };
                    if self.maybe_consume_alias_next() {
                        // The alias token is consumed
                    } else {
                        self.emit(&out);
                        self.handle_dot_after_quoted_ident();
                    }
                }

                // Double-quoted identifier
                b'"' => {
                    self.pos += 1;
                    // Scan double-quoted identifier, decoding "" escape sequences to single "
                    let mut ident_buf = String::new();
                    while !self.at_end() {
                        if self.bytes[self.pos] == b'"' {
                            if self.bytes.get(self.pos + 1) == Some(&b'"') {
                                ident_buf.push('"'); // "" → one "
                                self.pos += 2;
                            } else {
                                break;
                            }
                        } else {
                            let ch = self.s[self.pos..].chars().next().unwrap_or('\0');
                            ident_buf.push(ch);
                            self.pos += ch.len_utf8();
                        }
                    }
                    if self.config.replace_digits {
                        ident_buf = apply_replace_digits(&ident_buf);
                    }
                    let ident = ident_buf.as_str();
                    if !self.at_end() {
                        self.pos += 1; // skip closing quote
                    }
                    // If last token was = (assignment/comparison), treat double-quoted string
                    // as a value (quantize), not as an identifier.
                    let is_string_value = self.last_was_assign;
                    // If pending SAVEPOINT or empty/whitespace content, treat as literal → ?
                    if self.pending_savepoint
                        || (!ident.is_empty() && ident.chars().all(char::is_whitespace))
                        || (!self.is_normalize_only() && is_string_value)
                    {
                        self.pending_savepoint = false;
                        if self.maybe_consume_alias_next() {
                            // consumed
                        } else {
                            self.emit_placeholder();
                            self.handle_dot_after_quoted_ident();
                        }
                    } else if self.config.keep_identifier_quotation || self.is_obfuscate_only() {
                        // Keep original double-quote syntax (go-sqllexer obfuscate_only keeps
                        // quotes)
                        let quoted = format!("\"{ident}\"");
                        if self.maybe_consume_alias_next() {
                            // consumed
                        } else {
                            self.emit(&quoted);
                            self.handle_dot_after_quoted_ident();
                        }
                    } else {
                        // For empty identifiers, keep quotes (empty ident without quotes = invalid
                        // SQL)
                        let out = if ident.is_empty() {
                            format!("\"{ident}\"")
                        } else {
                            ident.to_string()
                        };
                        if self.maybe_consume_alias_next() {
                            // consumed
                        } else {
                            self.emit(&out);
                            self.handle_dot_after_quoted_ident();
                        }
                    }
                }

                // Square bracket identifier [...]
                b'[' => {
                    if matches!(self.dbms, DbmsKind::Mssql) {
                        self.pos += 1;
                        let id_start = self.pos;
                        while !self.at_end() && self.bytes[self.pos] != b']' {
                            self.pos += 1;
                        }
                        let ident = &self.s[id_start..self.pos];
                        if !self.at_end() {
                            self.pos += 1; // skip ']'
                        }
                        if self.maybe_consume_alias_next() {
                            // consumed
                        } else {
                            let out = if self.config.replace_digits {
                                apply_replace_digits(ident)
                            } else {
                                ident.to_string()
                            };
                            self.emit(&out);
                            self.handle_dot_after_bracket_ident();
                        }
                    } else {
                        // Non-mssql: emit [ as operator, let content be tokenized normally
                        // But if in alias mode, consume the whole [...] block as the alias
                        if self.before_as_len.is_some()
                            && let Some(end) = self.bracketed_alias_end(self.pos + 1)
                        {
                            self.pos = end + 1;
                            self.maybe_consume_alias_next();
                        } else {
                            self.before_as_len = None;
                            self.space();
                            self.result.push('[');
                            self.pos += 1;
                            self.skip_whitespace();
                            self.space();
                        }
                    }
                }

                b']' => {
                    if self.maybe_consume_alias_next() {
                        continue;
                    }
                    if !matches!(self.last_char(), Some(b'[' | b' ') | None) {
                        self.space();
                    }
                    self.result.push(']');
                    self.pos += 1;
                    // If followed by '.', emit ' . ' for chained bracket access
                    if !self.at_end() && self.bytes[self.pos] == b'.' {
                        self.result.push_str(" . ");
                        self.pos += 1; // skip '.'
                    }
                }

                // Dollar sign: positional param, dollar-quoted string, or identifier
                b'$' => {
                    let next = self.peek(1);
                    match next {
                        // Positional param: $1, $2, $?, $09. A fraction isn't part of it.
                        Some(b) if b.is_ascii_digit() || b == b'?' => {
                            let token_start = self.pos;
                            self.pos += 2;
                            while b != b'?' && self.peek(0).is_some_and(|b| b.is_ascii_digit()) {
                                self.pos += 1;
                            }
                            if self.maybe_consume_alias_next() {
                                continue;
                            }
                            let keep = self.config.keep_positional_parameter
                                || self.is_normalize_only()
                                || self.is_obfuscate_only();
                            if keep {
                                self.emit(&self.s[token_start..self.pos]);
                            } else {
                                self.emit_placeholder();
                            }
                        }
                        // Anything else: a dollar-quoted string, a `$identifier` or a lone `$`.
                        _ => self.sqllexer_dollar(),
                    }
                }

                // Hex literal: 0x...
                b'0' if matches!(self.peek(1), Some(b'x' | b'X')) => {
                    self.consume_number();
                    if self.maybe_consume_alias_next() {
                        continue;
                    }
                    self.emit_placeholder();
                }

                // Hex literal: X'...' or x'...'
                b'X' | b'x' if self.peek(1) == Some(b'\'') => {
                    self.pos += 1; // skip 'X'/'x'
                    self.skip_string();
                    if self.maybe_consume_alias_next() {
                        continue;
                    }
                    self.emit_placeholder();
                }

                // Oracle quoted string: q'[...]' or nq'[...]'
                b'q' | b'Q' | b'n' | b'N' if self.at_oracle_quoted_string() => {
                    self.handle_oracle_quoted_string();
                }

                // % bind param: %s, %d, %b, %i, %(name)s
                b'%' => {
                    let next = self.peek(1);
                    match next {
                        Some(b)
                            if b.is_ascii_alphabetic() || b == b'_' || b == b'@' || b == b'#' =>
                        {
                            // Any ASCII letter/underscore/@/# after % is a format parameter
                            // (Go's scanFormatParameter handles all isLetter chars)
                            self.pos += 2;
                            if self.maybe_consume_alias_next() {
                                continue;
                            }
                            self.emit_placeholder();
                        }
                        Some(b'(') if self.plain_name_end(self.pos + 2, b')').is_some() => {
                            while self.peek(0).is_some_and(|b| b != b')') {
                                self.pos += 1;
                            }
                            self.pos += 1; // skip ')'
                            // Skip the format character
                            if !self.at_end() && self.bytes[self.pos].is_ascii_alphabetic() {
                                self.pos += 1;
                            }
                            if self.maybe_consume_alias_next() {
                                continue;
                            }
                            self.emit_placeholder();
                        }
                        Some(b) if b > 127 => {
                            // Non-ASCII byte: check if it starts a Unicode letter.
                            // Go's old SQL tokenizer treats %<letter> as a format parameter
                            // (Variable token) which gets obfuscated to '?'.
                            let next_char = self.s[self.pos + 1..].chars().next();
                            if let Some(nc) = next_char.filter(|c| c.is_alphabetic() || *c == '_') {
                                let skip = 1 + nc.len_utf8();
                                self.pos += skip;
                                if self.maybe_consume_alias_next() {
                                    continue;
                                }
                                self.emit_placeholder();
                            } else {
                                if self.maybe_consume_alias_next() {
                                    continue;
                                }
                                self.space();
                                self.result.push('%');
                                self.pos += 1;
                                self.space();
                            }
                        }
                        _ => {
                            // Just a % sign - emit as operator
                            if self.maybe_consume_alias_next() {
                                continue;
                            }
                            self.space();
                            self.result.push('%');
                            self.pos += 1;
                            self.space();
                        }
                    }
                }

                // Number starting with '.'. A name includes the dots after it, so none comes
                // before.
                b'.' if self.peek(1).is_some_and(|b| b.is_ascii_digit()) => {
                    let num_start = self.pos;
                    self.pos += 1; // skip '.'
                    self.consume_number();
                    if self.maybe_consume_alias_next() {
                        continue;
                    }
                    if self.is_normalize_only() {
                        let raw = self.s[num_start..self.pos].to_string();
                        self.emit(&raw);
                    } else {
                        self.emit_placeholder();
                    }
                }

                // Plain dot (qualifier separator)
                b'.' => {
                    let preceded_by_ident = self
                        .last_char()
                        .is_some_and(|b| is_ident_char(b) || b == b'"' || b == b'`');
                    if !preceded_by_ident {
                        // Standalone dot not after identifier: needs space (Go adds space before
                        // every token)
                        if self.maybe_consume_alias_next() {
                            continue;
                        }
                        self.space();
                    }
                    self.result.push('.');
                    self.pos += 1;
                }

                // Numeric literal
                b'0'..=b'9' => {
                    let num_start = self.pos;
                    self.consume_number();
                    if self.maybe_consume_alias_next() {
                        continue;
                    }
                    if self.is_normalize_only() {
                        let raw = self.s[num_start..self.pos].to_string();
                        self.emit(&raw);
                    } else {
                        self.emit_placeholder();
                    }
                }

                // Curly braces { ... }
                b'{' => {
                    if self.maybe_consume_alias_next() {
                        continue;
                    }
                    // Peek at content after { and optional whitespace
                    let mut peek_pos = self.pos + 1;
                    while peek_pos < self.bytes.len() && is_whitespace(self.bytes[peek_pos]) {
                        peek_pos += 1;
                    }
                    // ODBC stored proc: {call ...} — keep outer braces, tokenize content normally
                    let is_call = peek_pos + 4 <= self.bytes.len()
                        && self.bytes[peek_pos..peek_pos + 4].eq_ignore_ascii_case(b"call")
                        && (peek_pos + 4 >= self.bytes.len()
                            || !self.bytes[peek_pos + 4].is_ascii_alphanumeric());
                    if is_call && self.brace.is_none() {
                        self.space();
                        self.result.push('{');
                        self.pos += 1;
                        self.skip_whitespace();
                        self.result.push(' ');
                    } else {
                        // Cassandra maps, {fn ...}, etc. become one ?. Read the inside like the
                        // rest of the query, and replace its output at the matching `}`.
                        self.brace = match self.brace {
                            Some((start, depth)) => Some((start, depth + 1)),
                            None => Some((self.result.trim_end_matches(' ').len(), 1)),
                        };
                        self.pos += 1;
                    }
                }
                b'}' if self.brace.is_some() => {
                    self.pos += 1;
                    self.close_brace();
                }
                b'}' => {
                    if self.maybe_consume_alias_next() {
                        continue;
                    }
                    // Unmatched closing brace — emit as operator
                    self.space();
                    self.result.push('}');
                    self.pos += 1;
                }

                // @ - named params (@name, @1, @@var) - keep as-is
                b'@' => {
                    if self.peek(1) == Some(b'@') {
                        // @@global_var
                        let start = self.pos;
                        self.pos = self.parameter_end(start + 2);
                        let token = &self.s[start..self.pos];
                        if self.maybe_consume_alias_next() {
                            continue;
                        }
                        self.emit(token);
                    } else if self.s[self.pos + 1..].starts_with(is_parameter_char) {
                        // @name, @1
                        let start = self.pos;
                        self.pos = self.parameter_end(start + 1);
                        let token = self.s[start..self.pos].to_string();
                        if self.maybe_consume_alias_next() {
                            continue;
                        }
                        if self.config.replace_digits && token.chars().any(|c| c.is_ascii_digit()) {
                            let replaced = apply_replace_digits(&token);
                            self.emit(&replaced);
                        } else if self.config.replace_bind_parameter {
                            self.emit_placeholder();
                        } else {
                            self.emit(&token);
                        }
                    } else if self.peek(1) == Some(b'>') {
                        // @> operator
                        if self.maybe_consume_alias_next() {
                            continue;
                        }
                        self.emit("@>");
                        self.pos += 2;
                        self.result.push(' ');
                    } else {
                        // @ as standalone operator
                        if self.maybe_consume_alias_next() {
                            continue;
                        }
                        self.space();
                        self.result.push('@');
                        self.pos += 1;
                        self.result.push(' ');
                    }
                }

                // Colon: ::, :=, :name, or standalone
                b':' => {
                    match self.peek(1) {
                        Some(b':') => {
                            // :: PostgreSQL cast
                            if self.maybe_consume_alias_next() {
                                continue;
                            }
                            self.space();
                            self.result.push_str("::");
                            self.pos += 2;
                            self.result.push(' ');
                        }
                        Some(b'=') => {
                            // := assignment
                            if self.maybe_consume_alias_next() {
                                continue;
                            }
                            self.space();
                            self.result.push_str(":=");
                            self.pos += 2;
                            self.result.push(' ');
                        }
                        // :name bind parameter - keep as-is
                        Some(_) if self.at_colon_parameter() => {
                            let start = self.pos;
                            self.pos = if matches!(self.dbms, DbmsKind::Oracle) {
                                self.parameter_end(start + 1)
                            } else {
                                self.identifier_end(start + 1)
                            };
                            let token = &self.s[start..self.pos];
                            if self.maybe_consume_alias_next() {
                                continue;
                            }
                            self.emit(token);
                            // If the bind var ends with '.', push a trailing space so that
                            // the next token doesn't get its space suppressed by space()'s
                            // qualifier-separator logic (which checks last_char == '.').
                            if token.ends_with('.') {
                                self.result.push(' ');
                            }
                        }
                        _ => {
                            // Standalone : (e.g., autovacuum:)
                            if self.maybe_consume_alias_next() {
                                continue;
                            }
                            self.space();
                            self.result.push(':');
                            self.pos += 1;
                            self.result.push(' ');
                        }
                    }
                }

                // Minus: ->, ->>, or operator, or signed number
                b'-' => {
                    let operator = self.pos;
                    match self.peek(1) {
                        Some(b'>') if self.peek(2) == Some(b'>') => {
                            // ->> operator
                            if self.maybe_consume_alias_next() {
                                continue;
                            }
                            self.emit("->>");
                            self.pos += 3;
                            self.result.push(' ');
                            self.keep_json_path_literal(operator);
                        }
                        Some(b'>') => {
                            // -> operator
                            if self.maybe_consume_alias_next() {
                                continue;
                            }
                            self.emit("->");
                            self.pos += 2;
                            self.result.push(' ');
                            self.keep_json_path_literal(operator);
                        }
                        // Signed number. go-sqllexer reads `-.` as the start of one whatever
                        // follows.
                        Some(b) if b.is_ascii_digit() || b == b'.' => {
                            self.pos += 1; // skip '-'
                            self.consume_number();
                            if self.maybe_consume_alias_next() {
                                continue;
                            }
                            self.emit_placeholder();
                        }
                        _ => {
                            if self.maybe_consume_alias_next() {
                                continue;
                            }
                            self.space();
                            self.result.push('-');
                            self.pos += 1;
                            self.result.push(' ');
                        }
                    }
                }

                // Plus: signed number or operator
                b'+' => {
                    // Go's old SQL tokenizer does NOT consume '+' as part of a signed number.
                    // '+' always stays as a separate operator token (unlike '-').
                    if self.maybe_consume_alias_next() {
                        continue;
                    }
                    self.space();
                    self.result.push('+');
                    self.pos += 1;
                    self.result.push(' ');
                }

                // ? - keep as-is (already a placeholder, or JSONB operator)
                b'?' => {
                    let next = self.peek(1);
                    match next {
                        Some(b'|') if self.peek(2) != Some(b'|') => {
                            // ?| operator (but NOT ?|| which is ? followed by || concatenation)
                            if self.maybe_consume_alias_next() {
                                continue;
                            }
                            self.emit("?|");
                            self.pos += 2;
                            self.result.push(' ');
                        }
                        Some(b'&') => {
                            // ?& operator
                            if self.maybe_consume_alias_next() {
                                continue;
                            }
                            self.emit("?&");
                            self.pos += 2;
                            self.result.push(' ');
                        }
                        _ => {
                            // Raw ? in input: a JSONB operator for postgresql, or a bind parameter.
                            if self.maybe_consume_alias_next() {
                                continue;
                            }
                            if matches!(self.dbms, DbmsKind::Postgresql) {
                                self.space();
                                self.result.push('?');
                                self.last_was_assign = false;
                            } else {
                                self.emit_placeholder();
                            }
                            self.pos += 1;
                        }
                    }
                }

                // < operator and <@ / <> / <= operators
                b'<' => {
                    let next = self.peek(1);
                    if self.maybe_consume_alias_next() {
                        continue;
                    }
                    match next {
                        // <@ containment operator
                        Some(b'@') => {
                            self.emit("<@");
                            self.pos += 2;
                        }
                        Some(b'>') => {
                            self.emit("<>");
                            self.pos += 2;
                        }
                        Some(b'=') => {
                            self.emit("<=");
                            self.pos += 2;
                        }
                        _ => {
                            self.space();
                            self.result.push('<');
                            self.pos += 1;
                        }
                    }
                    self.result.push(' ');
                }

                // > and >= operators
                b'>' => {
                    if self.maybe_consume_alias_next() {
                        continue;
                    }
                    if self.peek(1) == Some(b'=') {
                        self.emit(">=");
                        self.pos += 2;
                    } else {
                        self.space();
                        self.result.push('>');
                        self.pos += 1;
                    }
                    self.result.push(' ');
                }

                // = operator
                b'=' => {
                    if self.maybe_consume_alias_next() {
                        continue;
                    }
                    self.space();
                    self.result.push('=');
                    self.pos += 1;
                    self.result.push(' ');
                    self.last_was_assign = true;
                }

                // ! and !=, !~, !~*
                b'!' => {
                    if self.maybe_consume_alias_next() {
                        continue;
                    }
                    if self.peek(1) == Some(b'=') {
                        self.emit("!=");
                        self.pos += 2;
                    } else if self.peek(1) == Some(b'~') {
                        if self.peek(2) == Some(b'*') {
                            self.emit("!~*");
                            self.pos += 3;
                        } else {
                            self.emit("!~");
                            self.pos += 2;
                        }
                    } else {
                        self.space();
                        self.result.push('!');
                        self.pos += 1;
                    }
                    self.result.push(' ');
                }

                // | and ||
                b'|' => {
                    if self.maybe_consume_alias_next() {
                        continue;
                    }
                    // Emit single | (Go tokenizes || as two separate | tokens, each with spaces)
                    self.space();
                    self.result.push('|');
                    self.pos += 1;
                    self.result.push(' ');
                }

                // & operator
                b'&' => {
                    if self.maybe_consume_alias_next() {
                        continue;
                    }
                    self.space();
                    self.result.push('&');
                    self.pos += 1;
                    self.result.push(' ');
                }

                // ~ ^ operators (and ~* compound)
                b'~' => {
                    if self.maybe_consume_alias_next() {
                        continue;
                    }
                    if self.peek(1) == Some(b'*') {
                        self.emit("~*");
                        self.pos += 2;
                    } else {
                        self.space();
                        self.result.push('~');
                        self.pos += 1;
                    }
                    self.result.push(' ');
                }
                b'^' => {
                    if self.maybe_consume_alias_next() {
                        continue;
                    }
                    self.space();
                    self.result.push('^');
                    self.pos += 1;
                    self.result.push(' ');
                }

                // * operator (or SELECT *)
                b'*' => {
                    if self.maybe_consume_alias_next() {
                        continue;
                    }
                    self.space();
                    self.result.push('*');
                    self.pos += 1;
                    self.result.push(' ');
                }

                // / operator (not /*, which is handled above)
                b'/' => {
                    if self.maybe_consume_alias_next() {
                        continue;
                    }
                    self.space();
                    self.result.push('/');
                    self.pos += 1;
                    self.result.push(' ');
                }

                // Unicode whitespace (e.g. U+2003 EM SPACE): Go uses unicode.IsSpace
                b if b > 127
                    && self.s[self.pos..]
                        .chars()
                        .next()
                        .is_some_and(char::is_whitespace) =>
                {
                    let c = self.s[self.pos..].chars().next().unwrap_or(' ');
                    self.pos += c.len_utf8();
                    self.skip_whitespace();
                    if self.before_as_len.is_none() {
                        self.space();
                    }
                }

                // Identifier or keyword
                _ if self.s[self.pos..].starts_with(is_sqllexer_letter) => {
                    let start = self.pos;
                    self.pos = self.identifier_end(start);
                    let token = &self.s[start..self.pos];
                    self.emit_identifier(token);
                    // If identifier ends with '.', push space so next token is separated
                    // (Go includes trailing '.' in identifier but still spaces next token)
                    if token.ends_with('.') && !self.at_end() {
                        self.result.push(' ');
                    }
                }

                // Unknown: emit as-is
                _ => {
                    let c = self.s[self.pos..].chars().next().unwrap_or(' ');
                    if self.maybe_consume_alias_next() {
                        self.pos += c.len_utf8();
                        continue;
                    }
                    self.result.push(c);
                    self.pos += c.len_utf8();
                }
            }
        }
        // If we misread a quote, what we took for the text between strings is really inside them.
        if self.has_stray_quote
            && !self.is_normalize_only()
            && let Some(start) = self.misreadable_from
        {
            self.truncate_result(start);
            self.before_as_len = None;
            self.brace = self.brace.filter(|&(brace_start, _)| brace_start < start);
            self.emit_placeholder();
        }
        while self.brace.is_some() {
            self.close_brace();
        }
    }

    fn finalize(mut self) -> String {
        // Trim trailing whitespace
        while self.result.ends_with(' ') {
            self.result.pop();
        }
        self.result
    }
}

/// Try to match a `( ?, ?, ..., ? )` or `[ ?, ?, ..., ? ]` pattern starting at `i`.
/// Returns Some(k) where k is the index after the closing bracket if matched, else None.
const fn try_match_pure_group(bytes: &[u8], open: u8, close: u8, i: usize) -> Option<usize> {
    let n = bytes.len();
    if i >= n || bytes[i] != open {
        return None;
    }
    let mut k = i + 1;
    if k < n && bytes[k] == b' ' {
        k += 1;
    }
    if k >= n || bytes[k] != b'?' {
        return None;
    }
    k += 1;
    loop {
        if k < n && bytes[k] == b' ' {
            k += 1;
        }
        if k >= n {
            return None;
        }
        if bytes[k] == close {
            return Some(k + 1);
        }
        // Accept either `?, ?` or `? ?` (commas may have been stripped)
        if bytes[k] == b',' {
            k += 1;
            if k < n && bytes[k] == b' ' {
                k += 1;
            }
        }
        if k < n && bytes[k] == b'?' {
            k += 1;
        } else {
            return None;
        }
    }
}

/// Collapse `( ?, ?, ..., ? )` into `( ? )`, `[ ?, ?, ..., ? ]` into `[ ? ]`,
/// multi-row `VALUES ( ? ) , ( ? ) , ...` into `VALUES ( ? )`.
fn collapse_grouped_values(s: &str) -> String {
    let bytes = s.as_bytes();
    let n = bytes.len();
    let mut result = String::with_capacity(n);
    let mut i = 0;

    while i < n {
        // Try ( ?, ... )
        if bytes[i] == b'('
            && let Some(end) = try_match_pure_group(bytes, b'(', b')', i)
        {
            result.push_str("( ? )");
            i = end;
            continue;
        }
        // Try [ ?, ... ]
        if bytes[i] == b'['
            && let Some(end) = try_match_pure_group(bytes, b'[', b']', i)
        {
            result.push_str("[ ? ]");
            i = end;
            continue;
        }
        // Push next character correctly (multi-byte UTF-8 safe)
        if bytes[i] < 128 {
            result.push(bytes[i] as char);
            i += 1;
        } else {
            let c = s[i..].chars().next().unwrap_or('\u{FFFD}');
            result.push(c);
            i += c.len_utf8();
        }
    }

    collapse_multi_values(&result)
}

/// Collapse `VALUES ( ? ) , ( ? ) , ...` → `VALUES ( ? )`.
/// Also handles comma-less groups `VALUES ( ? ) ( ? )` (when commas were stripped by placeholder
/// logic).
fn collapse_multi_values(s: &str) -> String {
    // Pattern: "VALUES ( ? )" followed by one or more " , ( ? )" or " ( ? )" groups
    let mut result = String::with_capacity(s.len());
    let mut remaining = s;

    while let Some(c) = remaining.chars().next() {
        const VALUES_KW: &str = "VALUES";
        const VALUES_TAIL: &str = " ( ? )";
        const VALUES_FULL: &str = "VALUES ( ? )";

        // Match "VALUES" case-insensitively, and then match the exact tail " ( ? )"
        let matches_values_pattern = remaining.get(..VALUES_FULL.len()).is_some_and(|head| {
            head.get(..VALUES_KW.len())
                .is_some_and(|kw| kw.eq_ignore_ascii_case(VALUES_KW))
                && head
                    .get(VALUES_KW.len()..)
                    .is_some_and(|tail| tail == VALUES_TAIL)
        });

        if matches_values_pattern {
            // Preceding context: must be start or space/'(' or '\n'
            let prev_ok =
                result.is_empty() || matches!(result.chars().last(), Some(' ' | '(' | '\n'));

            if prev_ok {
                // Keep the original casing as it appeared in `remaining`
                result.push_str(&remaining[..VALUES_FULL.len()]);
                remaining = &remaining[VALUES_FULL.len()..];

                // Consume trailing groups
                loop {
                    if let Some(rest) = remaining.strip_prefix(", ( ? )") {
                        remaining = rest;
                    } else if let Some(rest) = remaining.strip_prefix(" ( ? )") {
                        remaining = rest;
                    } else if let Some(rest) = remaining.strip_prefix(" ()") {
                        remaining = rest;
                    } else {
                        break;
                    }
                }
                continue;
            }
        }

        result.push(c);
        remaining = &remaining[c.len_utf8()..];
    }
    result
}

/// What we substitute for a SQL value when we fail to obfuscate it *inside a JSON document*, such
/// as a database query plan.
pub const SQL_OBFUSCATION_FAILURE_REPLACEMENT: &str =
    "Datadog-agent failed to obfuscate SQL string. Enable agent debug logs for more info.";

/// What we write in place of a SQL span resource, `sql.query` tag, or stats group resource we
/// failed to obfuscate.
pub const SQL_NON_PARSABLE_REPLACEMENT: &str = "Non-parsable SQL query";

/// Why a SQL string could not be obfuscated.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SqlObfuscationError {
    /// Obfuscation produced nothing, so there is no query to report.
    #[error("obfuscation result is empty")]
    EmptyResult,
    /// In the default (`Unspecified`) mode, a dollar-quoted string (`$tag$...$tag$`) has no
    /// closing tag, for example because the query was truncated. In that mode, as in the Agent's
    /// legacy tokenizer, a `$` that does not start a positional parameter (`$1`) opens one. The
    /// other modes replace an unterminated dollar-quoted string instead, as go-sqllexer does.
    #[error("unexpected EOF in dollar-quoted string")]
    UnterminatedDollarQuote,
    /// In the default (`Unspecified`) mode, a quoted string or identifier has no closing
    /// delimiter, for example because the query was truncated.
    #[error("unexpected EOF in string")]
    UnterminatedString,
    /// In the default (`Unspecified`) mode, a `/*` comment has no closing `*/`.
    #[error("unexpected EOF in comment")]
    UnterminatedComment,
    /// In the default (`Unspecified`) mode, a `{` that doesn't open the query has no closing `}`.
    #[error("unexpected EOF in escape sequence")]
    UnterminatedEscapeSequence,
    /// In the default (`Unspecified`) mode, a `%(name)` variable has no format character, such as
    /// the `s` of `%(name)s`, or no closing parenthesis.
    #[error("invalid character after variable identifier")]
    InvalidVariable,
    /// In the default (`Unspecified`) mode, a `:` is followed by something that can't be the name
    /// of a bind variable.
    #[error("bind variables should start with letters or digits")]
    InvalidBindVariable,
    /// In the default (`Unspecified`) mode, a bracketed alias (`AS [alias]`) holds something other
    /// than identifiers.
    #[error("expected identifier in bracketed alias")]
    InvalidBracketedAlias,
    /// In the default (`Unspecified`) mode, a character can't start a token, or a `!` is followed
    /// by a character that can't follow it or by the end of the query.
    #[error("unexpected character: it can't start a token, or can't follow a `!`")]
    UnexpectedCharacter,
    /// In the default (`Unspecified`) mode, a backslash in a quoted string may or may not escape
    /// the next character, and choosing wrong could show the contents of a string.
    #[error("ambiguous backslash in string")]
    AmbiguousBackslash,
}

/// Obfuscates a SQL string using a proper tokenizer.
///
/// `dbms` selects the SQL dialect in every mode, including the default (`Unspecified`) one.
///
/// # Errors
///
/// Returns [`SqlObfuscationError::EmptyResult`] when obfuscation leaves nothing behind, and another
/// [`SqlObfuscationError`] when the default mode can't read the query, for example because it was
/// truncated inside a string. The other modes never fail that way. A failed query must never be
/// forwarded as sent: callers replace it with a marker for their context, either
/// [`SQL_NON_PARSABLE_REPLACEMENT`] for a span or stats resource (see [`obfuscate_sql_resource`])
/// or [`SQL_OBFUSCATION_FAILURE_REPLACEMENT`] for a value inside a JSON document.
pub fn obfuscate_sql(
    s: &str,
    config: &SqlConfig,
    dbms: DbmsKind,
) -> Result<String, SqlObfuscationError> {
    #[allow(deprecated)]
    if config.obfuscation_mode == SqlObfuscationMode::Unspecified {
        return default_mode::obfuscate(s, config, dbms);
    }
    let obfuscated = obfuscate_sqllexer_mode(s, config, dbms);
    if obfuscated.is_empty() {
        return Err(SqlObfuscationError::EmptyResult);
    }
    Ok(obfuscated)
}

/// Obfuscates a SQL string, or a `$func$` body, in one of the go-sqllexer modes (`ObfuscateOnly`,
/// `ObfuscateAndNormalize` and `NormalizeOnly`). The result can be empty.
fn obfuscate_sqllexer_mode(s: &str, config: &SqlConfig, dbms: DbmsKind) -> String {
    let mut tokenizer = Tokenizer::new(s, config, dbms);
    tokenizer.process();
    let raw = tokenizer.finalize();
    // In obfuscate_only and normalize_only modes, values are NOT collapsed.
    if config.obfuscation_mode == SqlObfuscationMode::ObfuscateAndNormalize {
        collapse_grouped_values(&raw)
    } else {
        raw
    }
}

/// Obfuscates a non-empty SQL span or stats-group resource, applying our failure policy.
///
/// Always returns something safe to publish: the obfuscated query on success, and
/// [`SQL_NON_PARSABLE_REPLACEMENT`] when obfuscation fails, so input that tokenizes to nothing
/// (whitespace, a lone comment) is discarded instead of reaching the backend as sent. Callers that
/// want to report the failure instead call [`obfuscate_sql`] directly.
///
/// In the default (`Unspecified`) mode `dbms` is ignored, as the Agent ignores a span's `db.type`
/// there: only its go-sqllexer modes use it. Call [`obfuscate_sql`] to apply a dialect in any mode.
///
/// Callers are expected to skip an exactly empty resource, which we leave untouched.
#[must_use]
#[allow(deprecated)]
pub fn obfuscate_sql_resource(s: &str, config: &SqlConfig, dbms: DbmsKind) -> String {
    let dbms = match config.obfuscation_mode {
        SqlObfuscationMode::Unspecified => DbmsKind::Generic,
        _ => dbms,
    };
    obfuscate_sql(s, config, dbms).unwrap_or_else(|_| SQL_NON_PARSABLE_REPLACEMENT.to_owned())
}

/// Obfuscates a SQL string with default configuration.
///
/// # Errors
///
/// See [`obfuscate_sql`].
pub fn obfuscate_sql_string(s: &str) -> Result<String, SqlObfuscationError> {
    obfuscate_sql(s, &SqlConfig::default(), DbmsKind::Generic)
}

/// SQL obfuscation with Go-compatible whitespace normalization for use in JSON plan obfuscation.
/// Applies `obfuscate_sql_string` then additional normalizations for JSON plan SQL.
///
/// # Errors
///
/// See [`obfuscate_sql`].
// FIXME: remove these tiny wrappers they provide no value, keep the public api 1 function which
// takes a config
pub fn obfuscate_sql_string_normalized(s: &str) -> Result<String, SqlObfuscationError> {
    let obfuscated = obfuscate_sql_string(s)?;
    Ok(normalize_plan_sql(&obfuscated))
}

fn normalize_plan_sql(s: &str) -> String {
    let mut result = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();

    while let Some(c) = chars.next() {
        match c {
            '`' => {
                // Strip backticks: collect identifier content up to closing backtick
                let identifier: String = chars.by_ref().take_while(|&c| c != '`').collect();
                result.push_str(&identifier);

                // If followed by `.` then another backtick identifier, replace `.` with ` . `
                if chars.peek() == Some(&'.') {
                    chars.next(); // consume `.`
                    result.push_str(if chars.peek() == Some(&'`') {
                        " . "
                    } else {
                        "."
                    });
                }
            }
            '(' => {
                result.push('(');
                if chars.peek().is_some_and(|&c| c != ' ') {
                    result.push(' ');
                }
            }
            ')' => {
                if result.as_bytes().last().is_some_and(|&b| b != b' ') {
                    result.push(' ');
                }
                result.push(')');
            }
            ':' if chars.peek() == Some(&':') => {
                chars.next(); // consume second `:`
                if result.as_bytes().last().is_some_and(|&b| b != b' ') {
                    result.push(' ');
                }
                result.push_str("::");
                if chars.peek().is_some_and(|&c| c != ' ') {
                    result.push(' ');
                }
            }
            _ => result.push(c),
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::{
        DbmsKind, SqlConfig, SqlObfuscationError, SqlObfuscationMode, obfuscate_sql,
        obfuscate_sql_string, obfuscate_sql_string_normalized,
    };
    use core::fmt::Write;

    /// Non-ASCII identifiers must survive obfuscation; restricting identifier characters to ASCII
    /// would turn these queries into failures.
    /// See <https://github.com/DataDog/libdatadog/issues/2541>.
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_non_ascii_identifiers_are_not_a_failure() {
        for query in [
            "select * from café",
            "select élève from école where id = 1",
            "select * from 中文表",
        ] {
            let got = super::obfuscate_sql(query, &SqlConfig::default(), DbmsKind::Generic)
                .unwrap_or_else(|err| panic!("{query:?} failed to obfuscate: {err}"));
            assert!(!got.is_empty(), "{query:?} obfuscated to nothing: {got:?}");
        }

        // A literal that only differs by a value is obfuscated, identifier untouched.
        assert_eq!(
            super::obfuscate_sql_string("select * from café where nom = 'José'"),
            Ok("select * from café where nom = ?".to_owned())
        );
    }

    /// The Agent fails on an empty obfuscation result rather than reporting an empty query.
    /// See <https://github.com/DataDog/libdatadog/issues/2541>.
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_empty_obfuscation_result_is_a_failure() {
        let config = SqlConfig::default();
        for input in [
            "",
            " ",
            "   ",
            "         ",
            "\t",
            "\n  \r\n",
            "-- comment",
            "---",
            "-- password=hunter2",
            "/* password=hunter2 */",
        ] {
            assert_eq!(
                super::obfuscate_sql(input, &config, DbmsKind::Generic),
                Err(super::SqlObfuscationError::EmptyResult),
                "input: {input:?}"
            );
            assert_eq!(
                super::obfuscate_sql_string(input),
                Err(super::SqlObfuscationError::EmptyResult),
                "input: {input:?}"
            );
            assert_eq!(
                obfuscate_sql_string_normalized(input),
                Err(SqlObfuscationError::EmptyResult),
                "input: {input:?}"
            );
        }
        assert_eq!(
            super::SqlObfuscationError::EmptyResult.to_string(),
            "obfuscation result is empty"
        );
    }

    /// A resource that cannot be obfuscated is replaced by the Agent's marker, never forwarded as
    /// sent: comment-only SQL would otherwise carry the comment text through untouched.
    /// See <https://github.com/DataDog/libdatadog/issues/2541>.
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_unobfuscatable_resource_becomes_non_parsable_marker() {
        let config = SqlConfig::default();
        for input in [
            " ",
            "\t",
            "\n  \r\n",
            "-- password=hunter2",
            "/* password=hunter2 */",
            "#  password=hunter2",
        ] {
            assert_eq!(
                super::obfuscate_sql_resource(input, &config, DbmsKind::Generic),
                super::SQL_NON_PARSABLE_REPLACEMENT,
                "input: {input:?}"
            );
        }
        assert_eq!(
            super::obfuscate_sql_resource(
                "SELECT * FROM users WHERE id = 42",
                &config,
                DbmsKind::Generic
            ),
            "SELECT * FROM users WHERE id = ?"
        );
        assert_eq!(
            super::SQL_NON_PARSABLE_REPLACEMENT,
            "Non-parsable SQL query"
        );
    }

    /// A query with many `$func$` strings in a row must not overflow the stack. A `$func$` body
    /// ends at the first `$func$`, so the strings cannot nest.
    #[cfg_attr(miri, ignore)] // huge input, prohibitively slow under Miri
    #[test]
    fn test_dollar_quoted_func_does_not_overflow_stack() {
        const NESTING: usize = 20_000;
        let secret = "'123-45-6789'";
        let mut sql = "SELECT $func$".repeat(NESTING);
        sql.push_str(secret);
        sql.push_str(&"$func$".repeat(NESTING));
        for &(_, obfuscation_mode, dollar_quoted_func) in &GO_DOLLAR_PARITY_CONFIGS {
            let config = SqlConfig {
                dollar_quoted_func,
                obfuscation_mode,
                ..Default::default()
            };
            let got = obfuscate_sql(&sql, &config, DbmsKind::Postgresql);
            if obfuscation_mode != SqlObfuscationMode::NormalizeOnly {
                assert!(
                    !got.as_ref().is_ok_and(|got| got.contains(secret)),
                    "{obfuscation_mode:?} dollar_quoted_func={dollar_quoted_func}: the nested \
                     literal leaked"
                );
            }
        }
    }

    /// Nested dollar-quoted strings with distinct tags, inside a `$func$` body, must not overflow
    /// the stack: only `$func$` bodies are obfuscated recursively (see `DOLLAR_QUOTED_FUNC_TAG`).
    #[cfg_attr(miri, ignore)] // huge input, prohibitively slow under Miri
    #[test]
    fn test_dollar_quote_nesting_does_not_overflow_stack() {
        const NESTING: usize = 20_000;
        let secret = "'123-45-6789'";
        let mut sql = "SELECT $func$SELECT ".to_string();
        for i in 0..NESTING {
            let _ = write!(sql, "$t{i}$");
        }
        sql.push_str(secret);
        for i in (0..NESTING).rev() {
            let _ = write!(sql, "$t{i}$");
        }
        sql.push_str("$func$");
        for &(_, obfuscation_mode, dollar_quoted_func) in &GO_DOLLAR_PARITY_CONFIGS {
            let config = SqlConfig {
                dollar_quoted_func,
                obfuscation_mode,
                ..Default::default()
            };
            let got = obfuscate_sql(&sql, &config, DbmsKind::Postgresql);
            if obfuscation_mode != SqlObfuscationMode::NormalizeOnly {
                assert!(
                    !got.as_ref().is_ok_and(|got| got.contains(secret)),
                    "{obfuscation_mode:?} dollar_quoted_func={dollar_quoted_func}: the nested \
                     literal leaked"
                );
            }
        }
    }

    // Keys of each `go` object in `sql_dollar_quote_go_parity.jsonl`.
    const DEFAULT: &str = "default";
    const DEFAULT_DQF: &str = "default_dqf";
    const OBFUSCATE_ONLY: &str = "obfuscate_only";
    const OBFUSCATE_AND_NORMALIZE: &str = "obfuscate_and_normalize";
    const NORMALIZE_ONLY: &str = "normalize_only";
    const OBFUSCATE_ONLY_DQF: &str = "obfuscate_only_dqf";
    const OBFUSCATE_AND_NORMALIZE_DQF: &str = "obfuscate_and_normalize_dqf";
    const NORMALIZE_ONLY_DQF: &str = "normalize_only_dqf";

    /// `(key, obfuscation_mode, dollar_quoted_func)` for each configuration Go was run with.
    #[allow(deprecated)]
    const GO_DOLLAR_PARITY_CONFIGS: [(&str, SqlObfuscationMode, bool); 8] = [
        (DEFAULT, SqlObfuscationMode::Unspecified, false),
        (DEFAULT_DQF, SqlObfuscationMode::Unspecified, true),
        (OBFUSCATE_ONLY, SqlObfuscationMode::ObfuscateOnly, false),
        (
            OBFUSCATE_AND_NORMALIZE,
            SqlObfuscationMode::ObfuscateAndNormalize,
            false,
        ),
        (NORMALIZE_ONLY, SqlObfuscationMode::NormalizeOnly, false),
        (OBFUSCATE_ONLY_DQF, SqlObfuscationMode::ObfuscateOnly, true),
        (
            OBFUSCATE_AND_NORMALIZE_DQF,
            SqlObfuscationMode::ObfuscateAndNormalize,
            true,
        ),
        (NORMALIZE_ONLY_DQF, SqlObfuscationMode::NormalizeOnly, true),
    ];

    const Q: Option<&str> = Some("SELECT ?");
    use DbmsKind::{Mssql as Ms, Postgresql as Pg};

    /// A line of `sql_dollar_quote_go_parity.jsonl`.
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct GoDollarParityCase {
        dbms: DbmsKind,
        input: String,
        /// What Go returns for each key of `GO_DOLLAR_PARITY_CONFIGS`. `null` is an error, which
        /// the trace-agent reports as `Non-parsable SQL query`.
        go: std::collections::HashMap<String, Option<String>>,
    }

    /// What the Agent's Go obfuscator (`pkg/obfuscate` on datadog-agent `main`) returns for queries
    /// with a `$`, in each configuration of `GO_DOLLAR_PARITY_CONFIGS`.
    ///
    /// The default mode is the Agent's legacy tokenizer, where the DBMS is set in the SQL config.
    /// The other modes are go-sqllexer v0.2.7, which DataDog/datadog-agent#61070 moves the Agent
    /// to (v0.2.6 emits an unterminated dollar-quoted string as sent). Where we differ on purpose,
    /// `GO_DOLLAR_PARITY_EXCEPTIONS` says what we return instead, and why.
    fn go_dollar_parity() -> Vec<GoDollarParityCase> {
        include_str!("../tests/data/sql_dollar_quote_go_parity.jsonl")
            .lines()
            .map(|line| serde_json::from_str(line).unwrap_or_else(|err| panic!("{line}: {err}")))
            .collect()
    }

    /// Where we differ from `go_dollar_parity` on purpose: `(dbms, input, [(config key, our
    /// output)], reason)`.
    #[allow(clippy::type_complexity)]
    const GO_DOLLAR_PARITY_EXCEPTIONS: &[(DbmsKind, &str, &[(&str, Option<&str>)], &str)] = &[
        (
            Pg,
            "SELECT $é$secret$é$",
            &[(DEFAULT, Q), (DEFAULT_DQF, Q)],
            "the legacy tokenizer compares the closing tag against single bytes, so it never finds a non-ASCII one",
        ),
        (
            Pg,
            "SELECT $é$'secret'$é$",
            &[(DEFAULT, Q), (DEFAULT_DQF, Q)],
            "the legacy tokenizer compares the closing tag against single bytes, so it never finds a non-ASCII one",
        ),
        (
            Pg,
            "SELECT * FROM t WHERE a = $1 AND b = $2",
            &[
                (
                    OBFUSCATE_ONLY,
                    Some("SELECT * FROM t WHERE a = $1 AND b = $2"),
                ),
                (
                    OBFUSCATE_ONLY_DQF,
                    Some("SELECT * FROM t WHERE a = $1 AND b = $2"),
                ),
            ],
            "not dollar quoting: obfuscate_only keeps positional parameters, to be fixed separately",
        ),
        (
            Pg,
            "select * from dollarField$ as df from some$dollar$filled_thing$$",
            &[
                (
                    NORMALIZE_ONLY,
                    Some("select * from dollarField$ as df from some$dollar$filled_thing$$"),
                ),
                (
                    NORMALIZE_ONLY_DQF,
                    Some("select * from dollarField$ as df from some$dollar$filled_thing$$"),
                ),
            ],
            "not dollar quoting: normalize_only keeps `AS` aliases",
        ),
        (
            Ms,
            "SELECT $@x FROM t",
            &[
                (OBFUSCATE_ONLY, Some("SELECT $ @x FROM t")),
                (OBFUSCATE_ONLY_DQF, Some("SELECT $ @x FROM t")),
            ],
            "not dollar quoting: obfuscate_only puts a space between tokens",
        ),
        (
            Pg,
            "SELECT $€$secret value$€$",
            &[
                (DEFAULT, Q),
                (DEFAULT_DQF, Q),
                (OBFUSCATE_ONLY, Q),
                (OBFUSCATE_AND_NORMALIZE, Q),
                (NORMALIZE_ONLY, Some("SELECT $€$secret value$€$")),
                (OBFUSCATE_ONLY_DQF, Q),
                (OBFUSCATE_AND_NORMALIZE_DQF, Q),
                (NORMALIZE_ONLY_DQF, Some("SELECT $€$secret value$€$")),
            ],
            LEAK_GUARD,
        ),
        (
            Pg,
            "SELECT $का$secret value$का$",
            &[
                (DEFAULT, Q),
                (DEFAULT_DQF, Q),
                (OBFUSCATE_ONLY, Q),
                (OBFUSCATE_AND_NORMALIZE, Q),
                (NORMALIZE_ONLY, Some("SELECT $का$secret value$का$")),
                (OBFUSCATE_ONLY_DQF, Q),
                (OBFUSCATE_AND_NORMALIZE_DQF, Q),
                (NORMALIZE_ONLY_DQF, Some("SELECT $का$secret value$का$")),
            ],
            LEAK_GUARD,
        ),
        (
            Pg,
            "SELECT $a\u{2003}b$secret value$a\u{2003}b$",
            &[
                (DEFAULT, Q),
                (DEFAULT_DQF, Q),
                (OBFUSCATE_ONLY, Q),
                (OBFUSCATE_AND_NORMALIZE, Q),
                (
                    NORMALIZE_ONLY,
                    Some("SELECT $a\u{2003}b$secret value$a\u{2003}b$"),
                ),
                (OBFUSCATE_ONLY_DQF, Q),
                (OBFUSCATE_AND_NORMALIZE_DQF, Q),
                (
                    NORMALIZE_ONLY_DQF,
                    Some("SELECT $a\u{2003}b$secret value$a\u{2003}b$"),
                ),
            ],
            LEAK_GUARD,
        ),
        (
            Pg,
            "SELECT $€$secret value",
            &[
                (OBFUSCATE_ONLY, Q),
                (OBFUSCATE_AND_NORMALIZE, Q),
                (NORMALIZE_ONLY, Some("SELECT $€$secret value")),
                (OBFUSCATE_ONLY_DQF, Q),
                (OBFUSCATE_AND_NORMALIZE_DQF, Q),
                (NORMALIZE_ONLY_DQF, Some("SELECT $€$secret value")),
            ],
            LEAK_GUARD,
        ),
    ];

    /// `PostgreSQL` accepts any non-ASCII character in a dollar-quote tag, but go-sqllexer only
    /// non-ASCII letters and numbers, so it emits such a string literal as sent, where we replace
    /// it. As with `$é$`, the legacy tokenizer fails to find the closing tag.
    const LEAK_GUARD: &str =
        "go-sqllexer does not see a dollar-quoted string and leaks its contents";

    #[test]
    fn test_dollar_quotes_match_go() {
        let mut errors = String::new();
        let cases = go_dollar_parity();
        for case in &cases {
            let (dbms, input) = (case.dbms, case.input.as_str());
            for key in case.go.keys() {
                if !GO_DOLLAR_PARITY_CONFIGS.iter().any(|&(k, _, _)| k == key) {
                    let _ = writeln!(errors, "{dbms:?} {input:?}: unknown config {key:?}");
                }
            }
            let exceptions = GO_DOLLAR_PARITY_EXCEPTIONS
                .iter()
                .find(|&&(d, i, _, _)| d == dbms && i == input)
                .map_or(&[][..], |&(_, _, exceptions, _)| exceptions);
            for &(key, obfuscation_mode, dollar_quoted_func) in &GO_DOLLAR_PARITY_CONFIGS {
                let Some(go) = case.go.get(key).map(Option::as_deref) else {
                    let _ = writeln!(errors, "{dbms:?} {input:?}: no Go result for {key:?}");
                    continue;
                };
                let exception = exceptions.iter().find(|&&(k, _)| k == key);
                if exception.is_some_and(|&(_, ours)| ours == go) {
                    let _ = writeln!(errors, "{dbms:?} {input:?}: exception {key} matches Go");
                }
                let want = exception.map_or(go, |&(_, ours)| ours);
                let config = SqlConfig {
                    dollar_quoted_func,
                    obfuscation_mode,
                    ..Default::default()
                };
                let got = obfuscate_sql(input, &config, dbms);
                let ok = match want {
                    Some(want) => got.as_deref() == Ok(want),
                    None => got == Err(SqlObfuscationError::UnterminatedDollarQuote),
                };
                if !ok {
                    let _ = writeln!(
                        errors,
                        "{dbms:?} {obfuscation_mode:?} dollar_quoted_func={dollar_quoted_func}: \
                         {input:?}\n  expected {want:?}\n  got      {got:?}"
                    );
                }
            }
        }
        for &(dbms, input, _, _) in GO_DOLLAR_PARITY_EXCEPTIONS {
            if !cases.iter().any(|c| c.dbms == dbms && c.input == input) {
                let _ = writeln!(errors, "{dbms:?} {input:?}: exception without a Go result");
            }
        }
        assert!(errors.is_empty(), "{errors}");
    }

    #[test]
    fn test_unterminated_dollar_quote_resource_is_non_parsable() {
        assert_eq!(
            super::obfuscate_sql_resource(
                "SELECT $tag$secret",
                &SqlConfig::default(),
                DbmsKind::Postgresql
            ),
            super::SQL_NON_PARSABLE_REPLACEMENT
        );
    }

    /// A span's `db.type` must not change its resource in the default mode, as in the Agent.
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_resource_ignores_dbms_in_default_mode() {
        for (dbms, input, expected) in [
            (
                DbmsKind::Mssql,
                "SELECT * FROM #temp WHERE id = 42",
                "SELECT * FROM",
            ),
            (
                DbmsKind::Mssql,
                "SELECT *\nFROM #temp\nWHERE id = 1",
                "SELECT * FROM WHERE id = ?",
            ),
            (
                DbmsKind::Mssql,
                "SELECT [my col] FROM [t] WHERE id = 42",
                "SELECT [ my col ] FROM [ t ] WHERE id = ?",
            ),
            (
                DbmsKind::Mssql,
                "SELECT $action FROM t WHERE id = 42",
                super::SQL_NON_PARSABLE_REPLACEMENT,
            ),
            (DbmsKind::Mssql, "SELECT $tag$secret$tag$", "SELECT ?"),
            (
                DbmsKind::Mssql,
                "SELECT ARRAY['secret']",
                "SELECT ARRAY [ ? ]",
            ),
            (DbmsKind::Mssql, "SELECT 1 # secret", "SELECT ?"),
            (
                DbmsKind::Postgresql,
                "SELECT doc #>> '{a,b}' FROM t WHERE id = 42",
                "SELECT doc",
            ),
            (
                DbmsKind::Postgresql,
                "SELECT doc #> '{a,b}' FROM t",
                "SELECT doc",
            ),
            (
                DbmsKind::Postgresql,
                "SELECT doc #- '{a,b}' FROM t",
                "SELECT doc",
            ),
            (
                DbmsKind::Postgresql,
                "SELECT * FROM t WHERE d ? 'k' AND e = 42",
                "SELECT * FROM t WHERE d ? AND e = ?",
            ),
            (
                DbmsKind::Postgresql,
                "SELECT a FROM foo WHERE value<@name",
                "SELECT a FROM foo WHERE value < @name",
            ),
            (
                DbmsKind::Postgresql,
                "SELECT * FROM t WHERE id IN (?, ?, ?)",
                "SELECT * FROM t WHERE id IN ( ? )",
            ),
            (
                DbmsKind::Postgresql,
                "INSERT INTO t (a, b) VALUES (?, ?), (?, ?)",
                "INSERT INTO t ( a, b ) VALUES ( ? )",
            ),
            (DbmsKind::Postgresql, "SELECT 1 # secret", "SELECT ?"),
        ] {
            for dbms in [dbms, DbmsKind::Generic] {
                assert_eq!(
                    super::obfuscate_sql_resource(input, &SqlConfig::default(), dbms),
                    expected,
                    "input: {input:?}, dbms: {dbms:?}"
                );
            }
        }
    }

    /// Without the dialect, a quote in a bracketed name or after a `#` can swap the inside and the
    /// outside of later strings. That leaves an unterminated string, which must be an error.
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_ignored_dbms_does_not_leak() {
        for (dbms, input) in [
            (
                DbmsKind::Mssql,
                "SELECT [o'brien] FROM t WHERE x = 'secret'",
            ),
            (DbmsKind::Mssql, "SELECT [a\"b] FROM t WHERE y = \"secret\""),
            (DbmsKind::Postgresql, "SELECT d #> '{a,\nsecret}' FROM t"),
        ] {
            assert_eq!(
                super::obfuscate_sql_resource(input, &SqlConfig::default(), dbms),
                super::SQL_NON_PARSABLE_REPLACEMENT,
                "input: {input:?}, dbms: {dbms:?}"
            );
        }
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_oracle_quotes_apply_to_every_db_type() {
        for dbms in [
            DbmsKind::Mssql,
            DbmsKind::Postgresql,
            DbmsKind::Mysql,
            DbmsKind::Oracle,
            DbmsKind::Generic,
        ] {
            assert_eq!(
                super::obfuscate_sql_resource(
                    "SELECT q'[it's secret]' FROM t",
                    &SqlConfig::default(),
                    dbms
                ),
                "SELECT ? FROM t",
                "dbms: {dbms:?}"
            );
        }
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_default_mode_hash_is_a_comment() {
        for (input, expected) in [
            ("SELECT data #>> '{a}' FROM t WHERE id = 42", "SELECT data"),
            ("SELECT * FROM #tmp WHERE id = 1", "SELECT * FROM"),
            ("SELECT a # b FROM t", "SELECT a"),
            (
                "SELECT * FROM t WHERE a <@5",
                "SELECT * FROM t WHERE a < @5",
            ),
        ] {
            assert_eq!(
                obfuscate_sql_string(input).as_deref(),
                Ok(expected),
                "input: {input:?}"
            );
        }
    }

    /// Obfuscates `SELECT {literal}` and compares the result with `SELECT {expected}`.
    #[track_caller]
    fn assert_select(
        literal: &str,
        expected: &str,
        obfuscation_mode: SqlObfuscationMode,
        dbms: DbmsKind,
    ) {
        let config = SqlConfig {
            obfuscation_mode,
            ..Default::default()
        };
        assert_eq!(
            obfuscate_sql(&format!("SELECT {literal}"), &config, dbms),
            Ok(format!("SELECT {expected}")),
            "literal: {literal:?}, mode: {obfuscation_mode:?}, dbms: {dbms:?}"
        );
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    #[allow(deprecated)]
    fn test_number_literals_do_not_leak() {
        for mode in [
            SqlObfuscationMode::Unspecified,
            SqlObfuscationMode::ObfuscateOnly,
            SqlObfuscationMode::ObfuscateAndNormalize,
        ] {
            for literal in [
                "1_500_000",
                "1_000.50",
                "1.5_0",
                ".5_0",
                "1e1_0",
                "0_987",
                "0b1010",
                "0B1",
                "0b_10",
                "0o777",
                "0xFF_FF",
                "0x_FF",
                "-0x1F",
                "-0b1010",
                "-0o17",
                "-1_000",
                "-.5_0",
            ] {
                assert_select(literal, "?", mode, DbmsKind::Generic);
            }
            assert_select("+0o17", "+ ?", mode, DbmsKind::Generic);

            // Not a separator or a prefix, so the number ends before it.
            for (literal, expected) in [
                ("0b2", "? b2"),
                ("0o8", "? o8"),
                ("1_users", "? _users"),
                ("1_000_", "? _"),
                ("-.0b1", "? b1"),
                ("-.0x1F", "? x1F"),
            ] {
                assert_select(literal, expected, mode, DbmsKind::Generic);
            }
        }
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_normalize_only_keeps_separated_numbers() {
        for literal in ["1_500_000", "0b1010", "0o777"] {
            assert_select(
                literal,
                literal,
                SqlObfuscationMode::NormalizeOnly,
                DbmsKind::Generic,
            );
        }
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    #[allow(deprecated)]
    fn test_oracle_quoted_strings() {
        let mode = SqlObfuscationMode::Unspecified;
        for dbms in [DbmsKind::Generic, DbmsKind::Oracle] {
            for (literal, expected) in [
                ("q'[it's secret]'", "?"),
                ("nq'{O'B secret}'", "?"),
                ("NQ'(it's secret)' FROM t", "? FROM t"),
                ("Q'<it's secret>' FROM t", "? FROM t"),
                ("q'!don't tell!'", "?"),
                ("q'éit's secreté' FROM t", "? FROM t"),
                ("a AS q'[it's secret]' FROM t", "a FROM t"),
                // Whitespace is not a delimiter, and only `q` and `nq` are prefixes.
                ("q' x'", "q ?"),
                ("faq'x'", "faq ?"),
            ] {
                assert_select(literal, expected, mode, dbms);
            }
            for query in ["SELECT q'[secret", "SELECT q'x' FROM t"] {
                assert_eq!(
                    obfuscate_sql(query, &SqlConfig::default(), dbms),
                    Err(SqlObfuscationError::UnterminatedString),
                    "query: {query:?}, dbms: {dbms:?}"
                );
            }
        }
        for dbms in [DbmsKind::Mysql, DbmsKind::Mssql, DbmsKind::Postgresql] {
            assert_select("q'x' FROM t", "q ? FROM t", mode, dbms);
        }
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_oracle_quoted_strings_sqllexer_modes() {
        for mode in [
            SqlObfuscationMode::ObfuscateOnly,
            SqlObfuscationMode::ObfuscateAndNormalize,
        ] {
            for literal in ["q'[it's secret]'", "q'[it's secret"] {
                assert_select(literal, "?", mode, DbmsKind::Oracle);
            }
            assert_select("q'x' FROM t", "q ? FROM t", mode, DbmsKind::Generic);
        }
        assert_select(
            "q'[it's  secret]'",
            "q'[it's  secret]'",
            SqlObfuscationMode::NormalizeOnly,
            DbmsKind::Oracle,
        );
    }

    /// See <https://github.com/DataDog/libdatadog/issues/2542>.
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_hash_at_start() {
        let config = SqlConfig::default();
        let empty = Err(SqlObfuscationError::EmptyResult);
        for (query, generic, mssql, postgresql) in [
            ("#", empty, Ok("#"), Ok("#")),
            (" #", empty, Ok("#"), Ok("#")),
            (
                "# comment only",
                empty,
                Ok("# comment only"),
                Ok("# comment only"),
            ),
            ("#>", empty, Ok("# >"), Ok("#>")),
            ("#>>", empty, Ok("# > >"), Ok("#>>")),
            ("#-", empty, Ok("# -"), Ok("#-")),
            ("#temp", empty, Ok("#temp"), Ok("# temp")),
            ("##global", empty, Ok("##global"), Ok("# # global")),
            (
                "# c\nSELECT 1",
                Ok("SELECT ?"),
                Ok("# c SELECT ?"),
                Ok("# c SELECT ?"),
            ),
            ("--", empty, empty, empty),
            ("-- c", empty, empty, empty),
            ("/* c */", empty, empty, empty),
        ] {
            for (dbms, expected) in [
                (DbmsKind::Generic, generic),
                (DbmsKind::Mysql, generic),
                (DbmsKind::Mssql, mssql),
                (DbmsKind::Postgresql, postgresql),
            ] {
                assert_eq!(
                    obfuscate_sql(query, &config, dbms)
                        .as_deref()
                        .map_err(|err| *err),
                    expected,
                    "query: {query:?}, dbms: {dbms:?}"
                );
            }
        }
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_sql_obfuscation() {
        let mut panic = None;
        let err = CASES
            .iter()
            .enumerate()
            .filter_map(|(i, (input, output))| {
                let err =
                    match std::panic::catch_unwind(|| test_sql_obfuscation_case(input, output)) {
                        Ok(r) => r,
                        Err(p) => {
                            panic = Some(p);
                            eprintln!("panicked case {i}\n\tinput: {input}\n\n");
                            return None;
                        }
                    }
                    .err()?;
                Some(format!("failed case {i}\n\terr: {err}\n"))
            })
            .collect::<String>();
        if !err.is_empty() {
            if panic.is_none() {
                panic!("{err}")
            } else {
                eprintln!("{err}");
            }
        }
        if let Some(p) = panic {
            std::panic::resume_unwind(p);
        }
    }

    fn test_sql_obfuscation_case(input: &str, output: &str) -> anyhow::Result<()> {
        let got = obfuscate_sql_string(input)?;
        if output != got {
            anyhow::bail!("expected {output:?}\n\tgot:      {got:?}")
        }
        Ok(())
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_sql_obfuscation_normalized() {
        let mut panic = None;
        let err = NORMALIZED_CASES
            .iter()
            .enumerate()
            .filter_map(|(i, (input, output))| {
                let err = match std::panic::catch_unwind(|| {
                    test_sql_obfuscation_normalized_case(input, output)
                }) {
                    Ok(r) => r,
                    Err(p) => {
                        panic = Some(p);
                        eprintln!("panicked normalized case {i}\n\tinput: {input}\n\n");
                        return None;
                    }
                }
                .err()?;
                Some(format!("failed normalized case {i}\n\terr: {err}\n"))
            })
            .collect::<String>();
        if !err.is_empty() {
            if panic.is_none() {
                panic!("{err}")
            } else {
                eprintln!("{err}");
            }
        }
        if let Some(p) = panic {
            std::panic::resume_unwind(p);
        }
    }

    fn test_sql_obfuscation_normalized_case(input: &str, output: &str) -> anyhow::Result<()> {
        let got = obfuscate_sql_string_normalized(input)?;
        if output != got {
            anyhow::bail!("expected {output:?}\n\tgot:      {got:?}")
        }
        Ok(())
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_keep_identifier_quotation() {
        let config = SqlConfig {
            keep_identifier_quotation: true,
            ..Default::default()
        };
        let got = obfuscate_sql(
            r#"SELECT * FROM "users" WHERE id = 1 AND name = 'test'"#,
            &config,
            DbmsKind::Generic,
        );
        // In old tokenizer mode, keep_identifier_quotation is ignored (Go does too).
        let expected = "SELECT * FROM users WHERE id = ? AND name = ?";
        assert_eq!(
            got.as_deref(),
            Ok(expected),
            "keep_identifier_quotation: got {got:?}"
        );
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_remove_space_between_parentheses() {
        let config = SqlConfig {
            remove_space_between_parentheses: true,
            ..Default::default()
        };
        let got = obfuscate_sql(
            "SELECT * FROM users WHERE id = ? AND (name = 'test' OR name = 'test2')",
            &config,
            DbmsKind::Generic,
        );
        // In old-tokenizer mode, Go ignores remove_space_between_parentheses and always adds spaces
        let expected = "SELECT * FROM users WHERE id = ? AND ( name = ? OR name = ? )";
        assert_eq!(
            got.as_deref(),
            Ok(expected),
            "remove_space_between_parentheses: got {got:?}"
        );
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_keep_positional_parameter() {
        // When keep_positional_parameter=true, $1/$2 should be kept as-is
        let config = SqlConfig {
            keep_positional_parameter: true,
            ..Default::default()
        };
        let got = obfuscate_sql(
            "SELECT * FROM users WHERE id = ? AND name = $1 and id = $2",
            &config,
            DbmsKind::Generic,
        );
        // In old-tokenizer mode (obfuscation_mode=""), positional params are always replaced
        // regardless of keep_positional_parameter (matches Go's old tokenizer behavior).
        let expected = "SELECT * FROM users WHERE id = ? AND name = ? and id = ?";
        assert_eq!(
            got.as_deref(),
            Ok(expected),
            "keep_positional_parameter: got {got:?}, expected {expected:?}"
        );
    }

    const NORMALIZED_CASES: &[(&str, &str)] = &[
        // 'value'::type fix (in obfuscate_sql_string)
        ("'60'::double precision", "? :: double precision"),
        ("'dogfood'::text", "? :: text"),
        ("'15531'::tid", "? :: tid"),
        ("(query <> 'dogfood'::text)", "( query <> ? :: text )"),
        // normalize_plan_sql — parens spacing
        ("(foo != ?)", "( foo != ? )"),
        ("((a >= ?) AND (b < ?))", "( ( a >= ? ) AND ( b < ? ) )"),
        // normalize_plan_sql — :: spacing
        ("?::double precision", "? :: double precision"),
        ("(query <> ?::text)", "( query <> ? :: text )"),
        // normalize_plan_sql — backtick stripping
        ("`id`", "id"),
        (
            "(`sbtest`.`sbtest1`.`id` between ? and ?)",
            "( sbtest . sbtest1 . id between ? and ? )",
        ),
        // full pipeline (obfuscate_sql_string_normalized)
        (
            "(`sbtest`.`sbtest1`.`id` between 5016 and 5115)",
            "( sbtest . sbtest1 . id between ? and ? )",
        ),
        ("(query <> 'dogfood'::text)", "( query <> ? :: text )"),
        ("'60'::double precision", "? :: double precision"),
    ];

    const CASES: &[(&str, &str)] = &[
        ("罿", "罿"),
        ("罿潯", "罿潯"),
        ("罿潯罿潯罿潯罿潯罿潯", "罿潯罿潯罿潯罿潯罿潯"),
        ("'abc1287681964'", "?"),
        ("1 - 2", "? - ?"),
        (
            "SELECT * FROM TABLE WHERE userId = 'abc1287681964'",
            "SELECT * FROM TABLE WHERE userId = ?",
        ),
        // Standard SQL uses '' to escape quotes, not backslash
        (
            "SELECT * FROM TABLE WHERE userId = 'it''s a string'",
            "SELECT * FROM TABLE WHERE userId = ?",
        ),
        (
            "SELECT * FROM TABLE WHERE userId IN ('a', 'b', 'c')",
            "SELECT * FROM TABLE WHERE userId IN ( ? )",
        ),
        (
            "SELECT * FROM TABLE WHERE userId = 'abc1287681964' ORDER BY FOO DESC",
            "SELECT * FROM TABLE WHERE userId = ? ORDER BY FOO DESC",
        ),
        // Backslash followed by ' at a SQL word boundary (space follows): string closes there
        // 'backslash\' closes at the ' after \, because ' is followed by space (SQL boundary)
        (
            "SELECT * FROM foo LEFT JOIN bar ON 'backslash\\' = foo.b WHERE foo.name = 'String'",
            "SELECT * FROM foo LEFT JOIN bar ON ? = foo.b WHERE foo.name = ?",
        ),
        (
            "SELECT * FROM foo LEFT JOIN bar ON 'backslash\\' = foo.b LEFT JOIN bar2 ON 'backslash2\\' = foo.b2 WHERE foo.name = 'String'",
            "SELECT * FROM foo LEFT JOIN bar ON ? = foo.b LEFT JOIN bar2 ON ? = foo.b2 WHERE foo.name = ?",
        ),
        // Backslash followed by ' before more string content (alphanumeric follows): acts as
        // escape 'embedded \'quote\' in string' is ONE string because ' after \ is
        // followed by 'q'
        (
            "SELECT * FROM foo LEFT JOIN bar ON 'embedded \\'quote\\' in string' = foo.b WHERE foo.name = 'String'",
            "SELECT * FROM foo LEFT JOIN bar ON ? = foo.b WHERE foo.name = ?",
        ),
        (
            "SELECT * FROM TABLE JOIN SOMETHING ON TABLE.foo = SOMETHING.bar",
            "SELECT * FROM TABLE JOIN SOMETHING ON TABLE.foo = SOMETHING.bar",
        ),
        ("CREATE TABLE \"VALUE\"", "CREATE TABLE VALUE"),
        (
            "INSERT INTO \"VALUE\" (\"column\") VALUES (\'ljahklshdlKASH\')",
            "INSERT INTO VALUE ( column ) VALUES ( ? )",
        ),
        (
            "INSERT INTO \"VALUE\" (\"col1\",\"col2\",\"col3\") VALUES (\'blah\',12983,X'ff')",
            "INSERT INTO VALUE ( col1, col2, col3 ) VALUES ( ? X ? )",
        ),
        (
            "INSERT INTO \"VALUE\" (\"col1\", \"col2\", \"col3\") VALUES (\'blah\',12983,X'ff')",
            "INSERT INTO VALUE ( col1, col2, col3 ) VALUES ( ? X ? )",
        ),
        (
            "INSERT INTO VALUE (col1,col2,col3) VALUES (\'blah\',12983,X'ff')",
            "INSERT INTO VALUE ( col1, col2, col3 ) VALUES ( ? X ? )",
        ),
        (
            "INSERT INTO VALUE (col1,col2,col3) VALUES (12983,X'ff',\'blah\')",
            "INSERT INTO VALUE ( col1, col2, col3 ) VALUES ( ? X ? )",
        ),
        (
            "INSERT INTO VALUE (col1,col2,col3) VALUES (X'ff',\'blah\',12983)",
            "INSERT INTO VALUE ( col1, col2, col3 ) VALUES ( X ? )",
        ),
        (
            "INSERT INTO VALUE (col1,col2,col3) VALUES ('a',\'b\',1)",
            "INSERT INTO VALUE ( col1, col2, col3 ) VALUES ( ? )",
        ),
        (
            "INSERT INTO VALUE (col1, col2, col3) VALUES ('a',\'b\',1)",
            "INSERT INTO VALUE ( col1, col2, col3 ) VALUES ( ? )",
        ),
        (
            "INSERT INTO VALUE ( col1, col2, col3 ) VALUES ('a',\'b\',1)",
            "INSERT INTO VALUE ( col1, col2, col3 ) VALUES ( ? )",
        ),
        (
            "INSERT INTO VALUE (col1,col2,col3) VALUES ('a', \'b\' ,1)",
            "INSERT INTO VALUE ( col1, col2, col3 ) VALUES ( ? )",
        ),
        (
            "INSERT INTO VALUE (col1, col2, col3) VALUES ('a', \'b\', 1)",
            "INSERT INTO VALUE ( col1, col2, col3 ) VALUES ( ? )",
        ),
        (
            "INSERT INTO VALUE ( col1, col2, col3 ) VALUES ('a', \'b\', 1)",
            "INSERT INTO VALUE ( col1, col2, col3 ) VALUES ( ? )",
        ),
        (
            "INSERT INTO VALUE (col1,col2,col3) VALUES (X'ff',\'罿潯罿潯罿潯罿潯罿潯\',12983)",
            "INSERT INTO VALUE ( col1, col2, col3 ) VALUES ( X ? )",
        ),
        (
            "INSERT INTO VALUE (col1,col2,col3) VALUES (X'ff',\'罿\',12983)",
            "INSERT INTO VALUE ( col1, col2, col3 ) VALUES ( X ? )",
        ),
        // AS resets groupFilter: comma after alias IS kept (verified against Go)
        (
            "SELECT 3 AS NUCLEUS_TYPE,A0.ID,A0.\"NAME\" FROM \"VALUE\" A0",
            "SELECT ?, A0.ID, A0. NAME FROM VALUE A0",
        ),
        (
            "SELECT COUNT(*) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 > .9999",
            "SELECT COUNT ( * ) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 > ?",
        ),
        (
            "SELECT COUNT(*) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 > 0.9999",
            "SELECT COUNT ( * ) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 > ?",
        ),
        (
            "SELECT COUNT(*) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 > -0.9999",
            "SELECT COUNT ( * ) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 > ?",
        ),
        (
            "SELECT COUNT(*) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 > -1e6",
            "SELECT COUNT ( * ) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 > ?",
        ),
        (
            "SELECT COUNT(*) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 > +1e6",
            "SELECT COUNT ( * ) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 > + ?",
        ),
        (
            "SELECT COUNT(*) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 > +255",
            "SELECT COUNT ( * ) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 > + ?",
        ),
        (
            "SELECT COUNT(*) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 > +6.34F",
            "SELECT COUNT ( * ) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 > + ? F",
        ),
        (
            "SELECT COUNT(*) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 > +6f",
            "SELECT COUNT ( * ) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 > + ? f",
        ),
        (
            "SELECT COUNT(*) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 > +0.5D",
            "SELECT COUNT ( * ) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 > + ? D",
        ),
        (
            "SELECT COUNT(*) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 > -1d",
            "SELECT COUNT ( * ) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 > ? d",
        ),
        (
            "SELECT COUNT(*) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 > x'ff'",
            "SELECT COUNT ( * ) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 > x ?",
        ),
        (
            "SELECT COUNT(*) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 > X'ff'",
            "SELECT COUNT ( * ) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 > X ?",
        ),
        (
            "SELECT COUNT(*) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 > 0xff",
            "SELECT COUNT ( * ) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 > ?",
        ),
        (
            "SELECT COUNT(*) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 <> \'\'",
            "SELECT COUNT ( * ) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 <> ?",
        ),
        (
            "SELECT COUNT(*) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 <> \' \'",
            "SELECT COUNT ( * ) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 <> ?",
        ),
        (
            "SELECT COUNT(*) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 <> \'  \'",
            "SELECT COUNT ( * ) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 <> ?",
        ),
        // Standard SQL strings with spaces and regular content
        (
            "SELECT COUNT(*) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 <> ' x '",
            "SELECT COUNT ( * ) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 <> ?",
        ),
        (
            "SELECT COUNT(*) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 <> ' x x'",
            "SELECT COUNT ( * ) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 <> ?",
        ),
        (
            "SELECT COUNT(*) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 <> \'5,123\'",
            "SELECT COUNT ( * ) FROM TABLE_1 JOIN table_2 ON TABLE_1.foo = table_2.bar where col1 <> ?",
        ),
        // comma after ? is stripped: NOT NULL, next_col → NOT ? next_col
        (
            "CREATE TABLE S_H2 (id INTEGER not NULL, PRIMARY KEY ( id ))",
            "CREATE TABLE S_H2 ( id INTEGER not ? PRIMARY KEY ( id ) )",
        ),
        (
            "CREATE TABLE S_H2 ( id INTEGER not NULL, PRIMARY KEY ( id ) )",
            "CREATE TABLE S_H2 ( id INTEGER not ? PRIMARY KEY ( id ) )",
        ),
        (
            "SELECT * FROM TABLE WHERE name = 'O''Brady'",
            "SELECT * FROM TABLE WHERE name = ?",
        ),
        (
            "INSERT INTO visits VALUES (2, 8, '2013-01-02', 'rabies shot')",
            "INSERT INTO visits VALUES ( ? )",
        ),
        (
            "SELECT * FROM TABLE WHERE userId = ',' and foo=foo.bar",
            "SELECT * FROM TABLE WHERE userId = ? and foo = foo.bar",
        ),
        (
            "SELECT * FROM TABLE WHERE userId =     ','||foo.bar",
            "SELECT * FROM TABLE WHERE userId = ? | | foo.bar",
        ),
        // :named bind params kept as-is
        (
            "SELECT * FROM t WHERE y IN (:protocols) AND x IN (:sites)",
            "SELECT * FROM t WHERE y IN ( :protocols ) AND x IN ( :sites )",
        ),
        // multi-row VALUES collapse (quantizer_33)
        (
            "INSERT INTO user (id, username) VALUES ('Fred','Smith'), ('John','Smith'), ('Michael','Smith'), ('Robert','Smith');",
            "INSERT INTO user ( id, username ) VALUES ( ? )",
        ),
        // backtick identifier with regular ident after dot (quantizer_43)
        (
            "INSERT INTO `qual-aa`.issues (alert0, alert1) VALUES (NULL, NULL)",
            "INSERT INTO qual-aa . issues ( alert0, alert1 ) VALUES ( ? )",
        ),
        // !+2 sign handling: + after ! should be an operator (table_finder_23)
        ("select !+2", "select ! + ?"),
        // keep_positional_parameter handled in test_sql_obfuscation_config below

        // 5*s1: multiplication, not sign prefix (quantizer_49 style)
        ("SELECT 5*s1 FROM t4", "SELECT ? * s1 FROM t4"),
        (
            "(SELECT 5*s1 FROM t4 UNION SELECT 77 FROM t5)",
            "( SELECT ? * s1 FROM t4 UNION SELECT ? FROM t5 )",
        ),
        // Full quantizer_49 relevant fragment (ROW with = subquery)
        (
            "WHERE ROW(5*t2.s1,77)=(SELECT 5*s1 FROM t4 UNION SELECT 77 FROM (SELECT * FROM t5))",
            "WHERE ROW ( ? * t2.s1, ? ) = ( SELECT ? * s1 FROM t4 UNION SELECT ? FROM ( SELECT * FROM t5 ) )",
        ),
        // comma after ? is stripped (quantizer_10 style)
        (
            "UPDATE user_dash_pref SET json_prefs = %(json_prefs)s, modified = '2015-08-27' WHERE user_id = %(user_id)s AND url = %(url)s",
            "UPDATE user_dash_pref SET json_prefs = ? modified = ? WHERE user_id = ? AND url = ?",
        ),
        // comma after ? in SET list (metadata_create_trigger style)
        (
            "UPDATE t SET a = 1, b = 2, c = 3",
            "UPDATE t SET a = ? b = ? c = ?",
        ),
        // comma after ? in function call (quantizer_81 style): comma after first ? arg stripped
        (
            "SELECT set_config('foo', bar, FALSE)",
            "SELECT set_config ( ? bar, ? )",
        ),
        // fuzzing_792557810: colon followed by unicode letter should not add space
        (":ჸ", ":ჸ"),
        // fuzzing_1113621604: % followed by unicode letter is a format parameter → ?
        ("%ჸ", "?"),
        // fuzzing_4250509562: % followed by any ASCII letter is a format parameter → ?
        ("%C", "?"),
        // fuzzing_1492599371: standalone dot followed by unicode ident needs space
        (".ჸ", ". ჸ"),
        // sql_fuzzing: 0!(2 grouping — operator resets lp, so '2' after '(' gets '?'
        ("0!(2", "? ! ( ?"),
        // sql_fuzzing_3326675327: '(' does NOT reset lp — '$0' grouped with leading '?'
        ("0(($0", "? ( ("),
        // fuzzing_4233627642: digit followed by letter suffix — letter is separate IDENT
        ("0D", "? D"),
        // sql_fuzzing_4064530249: @ followed by unicode ident → no space (bind param)
        ("@ᏤᏤ", "@ᏤᏤ"),
        // fuzzing_4138960753: unicode ident immediately followed by * is one token
        ("ჸ*", "ჸ*"),
        // sql_fuzzing: standalone .* → ". *" but table.* → "table.*"
        (".*", ". *"),
        ("table.*", "table.*"),
        // fuzzing test: ( followed by unicode ident should have space
        ("(ჷ", "( ჷ"),
        ("2%$2", "? % ?"),
    ];

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_normalize_only() {
        let config = SqlConfig {
            obfuscation_mode: SqlObfuscationMode::NormalizeOnly,
            ..Default::default()
        };
        let cases = &[
            // Simple: keep numbers as-is
            (
                "SELECT * FROM users WHERE id = 1",
                "SELECT * FROM users WHERE id = 1",
            ),
            // Keep strings as-is
            (
                "SELECT * FROM users WHERE id = 1 AND name = 'test'",
                "SELECT * FROM users WHERE id = 1 AND name = 'test'",
            ),
            // Strip comments, normalize whitespace
            (
                "-- comment\n/* comment */\nSELECT id as id, name as n FROM users123 WHERE id in (1,2,3)",
                "SELECT id as id, name as n FROM users123 WHERE id in ( 1, 2, 3 )",
            ),
            // WITH CTE: keep AS
            (
                "WITH users AS (SELECT * FROM people) SELECT * FROM users",
                "WITH users AS ( SELECT * FROM people ) SELECT * FROM users",
            ),
            // Keep positional params as-is
            (
                "SELECT * FROM users WHERE id = 1 AND address = $1 and id = $2 AND deleted IS NULL AND active is TRUE",
                "SELECT * FROM users WHERE id = 1 AND address = $1 and id = $2 AND deleted IS NULL AND active is TRUE",
            ),
            // keep_trailing_semicolon ignored — semicolon stripped in normalize mode (same as
            // obfuscate) Actually in normalize mode: keep semicolon when
            // keep_trailing_semicolon=true Here with default (false): strip semicolon
            (
                "SELECT * FROM users WHERE id = 1;",
                "SELECT * FROM users WHERE id = 1",
            ),
        ];
        for (input, expected) in cases {
            let got = obfuscate_sql(input, &config, DbmsKind::Generic);
            assert_eq!(
                got.as_deref(),
                Ok(*expected),
                "normalize_only input={input:?}"
            );
        }
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_normalize_only_keep_trailing_semi() {
        let config = SqlConfig {
            obfuscation_mode: SqlObfuscationMode::NormalizeOnly,
            keep_trailing_semicolon: true,
            ..Default::default()
        };
        let got = obfuscate_sql(
            "SELECT * FROM users WHERE id = 1 AND name = 'test';",
            &config,
            DbmsKind::Generic,
        );
        let expected = "SELECT * FROM users WHERE id = 1 AND name = 'test';";
        assert_eq!(
            got.as_deref(),
            Ok(expected),
            "normalize_only+keep_trailing_semicolon: {got:?}"
        );
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_normalize_only_keep_identifier_quotation() {
        let config = SqlConfig {
            obfuscation_mode: SqlObfuscationMode::NormalizeOnly,
            keep_identifier_quotation: true,
            ..Default::default()
        };
        let got = obfuscate_sql(
            r#"SELECT * FROM "users" WHERE id = 1 AND name = 'test'"#,
            &config,
            DbmsKind::Generic,
        );
        let expected = r#"SELECT * FROM "users" WHERE id = 1 AND name = 'test'"#;
        assert_eq!(
            got.as_deref(),
            Ok(expected),
            "normalize_only+keep_identifier_quotation: {got:?}"
        );
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_with_cte_stripping() {
        // In legacy mode (obfuscation_mode=""), WITH T1 AS (SELECT...) → WITH T1 SELECT...
        let config = SqlConfig::default();
        let cases = &[
            // Single CTE - strip AS and opening paren, keep closing )
            (
                "WITH sales AS (SELECT x FROM t WHERE id = 1) SELECT * FROM sales",
                "WITH sales SELECT x FROM t WHERE id = ? ) SELECT * FROM sales",
            ),
            // Two CTEs - comma between CTEs stripped too
            (
                "WITH T1 AS (SELECT a FROM t1 WHERE id = 1), T2 AS (SELECT b FROM t2) SELECT * FROM T1",
                "WITH T1 SELECT a FROM t1 WHERE id = ? ) T2 SELECT b FROM t2 ) SELECT * FROM T1",
            ),
        ];
        for (input, expected) in cases {
            let got = obfuscate_sql(input, &config, DbmsKind::Generic);
            assert_eq!(
                got.as_deref(),
                Ok(*expected),
                "with_cte_stripping input={input:?}"
            );
        }
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_double_quoted_string_value_quantize() {
        // Double-quoted strings in value context (after =) should be quantized
        let config = SqlConfig::default();
        let cases = &[
            // After = in SET clause
            (
                r#"update Orders set created = "2019-05-24 00:26:17", gross = 30.28"#,
                "update Orders set created = ? gross = ?",
            ),
            // After = in SET clause, identifier-like value
            (
                r#"update Orders set payment_type = "eventbrite""#,
                "update Orders set payment_type = ?",
            ),
            // Table identifier (after FROM) — keep
            (
                r#"SELECT * FROM "users" WHERE id = 1"#,
                r"SELECT * FROM users WHERE id = ?",
            ),
        ];
        for (input, expected) in cases {
            let got = obfuscate_sql(input, &config, DbmsKind::Generic);
            assert_eq!(
                got.as_deref(),
                Ok(*expected),
                "double_quoted_value input={input:?}"
            );
        }
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_normalize_only_dollar_func() {
        // In normalize_only mode, dollar-quoted strings are normalized (not quantized)
        let config = SqlConfig {
            obfuscation_mode: SqlObfuscationMode::NormalizeOnly,
            ..Default::default()
        };
        let got = obfuscate_sql(
            "SELECT $func$INSERT INTO table VALUES ('a', 1, 2)$func$ FROM users",
            &config,
            DbmsKind::Generic,
        );
        let expected = "SELECT $func$INSERT INTO table VALUES ( 'a', 1, 2 )$func$ FROM users";
        assert_eq!(
            got.as_deref(),
            Ok(expected),
            "normalize_only dollar_func: {got:?}"
        );
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_dollar_quoted_func_trivial_collapse() {
        // dollar_quoted_func only obfuscates the body of `$func$` strings: others become ?
        let config = SqlConfig {
            dollar_quoted_func: true,
            replace_digits: true,
            ..Default::default()
        };
        let got = obfuscate_sql(
            "SELECT * FROM users123 WHERE id = $tag$1$tag$",
            &config,
            DbmsKind::Generic,
        );
        let expected = "SELECT * FROM users? WHERE id = ?";
        assert_eq!(
            got.as_deref(),
            Ok(expected),
            "dollar_quoted_func trivial collapse: {got:?}"
        );
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_obfuscate_only_keeps_quotes_and_semi() {
        // In obfuscate_only mode: keep double-quoted identifiers, keep $?, keep trailing ;
        let config = SqlConfig {
            obfuscation_mode: SqlObfuscationMode::ObfuscateOnly,
            ..Default::default()
        };
        let got = obfuscate_sql(
            r#"SELECT "table"."field" FROM "table" WHERE "table"."otherfield" = $? AND "table"."thirdfield" = $?;"#,
            &config,
            DbmsKind::Generic,
        );
        let expected = r#"SELECT "table"."field" FROM "table" WHERE "table"."otherfield" = $? AND "table"."thirdfield" = $?;"#;
        assert_eq!(
            got.as_deref(),
            Ok(expected),
            "obfuscate_only keeps quotes/$/semi: {got:?}"
        );
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_obfuscate_only_dollar_quoted_func_no_collapse() {
        // In obfuscate_only+dollar_quoted_func: VALUES inside func are NOT collapsed
        let config = SqlConfig {
            obfuscation_mode: SqlObfuscationMode::ObfuscateOnly,
            dollar_quoted_func: true,
            ..Default::default()
        };
        let got = obfuscate_sql(
            "SELECT $func$INSERT INTO table VALUES ('a', 1, 2)$func$ FROM users",
            &config,
            DbmsKind::Generic,
        );
        let expected = "SELECT $func$INSERT INTO table VALUES (?, ?, ?)$func$ FROM users";
        assert_eq!(
            got.as_deref(),
            Ok(expected),
            "obfuscate_only dollar_quoted_func no collapse: {got:?}"
        );
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_normalize_only_procedure() {
        let config = SqlConfig {
            obfuscation_mode: SqlObfuscationMode::NormalizeOnly,
            ..Default::default()
        };
        let got = obfuscate_sql(
            "CREATE PROCEDURE TestProc AS BEGIN UPDATE users SET name = 'test' WHERE id = 1 END",
            &config,
            DbmsKind::Generic,
        );
        let expected =
            "CREATE PROCEDURE TestProc AS BEGIN UPDATE users SET name = 'test' WHERE id = 1 END";
        assert_eq!(
            got.as_deref(),
            Ok(expected),
            "normalize_only+procedure: {got:?}"
        );
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_q41() {
        let config = SqlConfig::default();
        let input = "SELECT * FROM public.table ( array [ ROW ( array [ 'magic', 'foo',";
        let got = obfuscate_sql(input, &config, DbmsKind::Generic);
        let expected = "SELECT * FROM public.table ( array [ ROW ( array [ ?";
        assert_eq!(got.as_deref(), Ok(expected), "q41: {got:?}");
    }

    // --- Integration test cases added for faster iteration ---

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_pg_json_operators_7() {
        // JSONB ? operator followed by string literal — both should be kept as ?
        let got = obfuscate_sql(
            "select * from users where user.custom ? 'foo'",
            &SqlConfig::default(),
            DbmsKind::Postgresql,
        );
        let expected = "select * from users where user.custom ? ?";
        assert_eq!(got.as_deref(), Ok(expected), "pg_json_7: {got:?}");
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_quantizer_90() {
        // Inline comment /*!obfuscation*/ should be stripped; consecutive literals after = reset
        let config = SqlConfig::default();
        let got = obfuscate_sql(
            "SELECT * FROM dbo.Items WHERE id = 1 or /*!obfuscation*/ 1 = 1",
            &config,
            DbmsKind::Generic,
        );
        let expected = "SELECT * FROM dbo.Items WHERE id = ? or ? = ?";
        assert_eq!(got.as_deref(), Ok(expected), "q90: {got:?}");
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_cassandra_nested_dates() {
        // Consecutive ? placeholders inside nested function calls should be suppressed
        let config = SqlConfig::default();
        let got = obfuscate_sql(
            "SELECT TO_DATE(TO_CHAR(TO_DATE(bar.h,?),?),?) FROM t",
            &config,
            DbmsKind::Generic,
        );
        let expected = "SELECT TO_DATE ( TO_CHAR ( TO_DATE ( bar.h, ? ) ) ) FROM t";
        assert_eq!(
            got.as_deref(),
            Ok(expected),
            "cassandra_nested_dates: {got:?}"
        );
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_cassandra_pipe_concat() {
        // || concatenation — Go tokenizes as two separate | tokens with spaces
        let config = SqlConfig::default();
        let got = obfuscate_sql("SELECT a ||?|| b FROM t", &config, DbmsKind::Generic);
        let expected = "SELECT a | | ? | | b FROM t";
        assert_eq!(got.as_deref(), Ok(expected), "cassandra_pipe: {got:?}");
    }

    // Test cases from the agent repo
    const SUITE_CASES: &[(&str, &str)] = &[
        // sql_keep_alias_off
        (
            "SELECT username AS person FROM users WHERE id=4",
            "SELECT username FROM users WHERE id = ?",
        ),
        // sql_autovacuum_0
        (
            "autovacuum: VACUUM ANALYZE fake.table",
            "autovacuum : VACUUM ANALYZE fake.table",
        ),
        // sql_autovacuum_1
        (
            "autovacuum: VACUUM ANALYZE fake.table_downtime",
            "autovacuum : VACUUM ANALYZE fake.table_downtime",
        ),
        // sql_autovacuum_2
        (
            "autovacuum: VACUUM fake.big_table (to prevent wraparound)",
            "autovacuum : VACUUM fake.big_table ( to prevent wraparound )",
        ),
        // sql_dollar_quoted_func_off
        (
            "SELECT $func$INSERT INTO table VALUES ('a', 1, 2)$func$ FROM users",
            "SELECT ? FROM users",
        ),
        // sql_metadata_multiline_comment_select_insert
        (
            "\n/* Multi-line comment */\nSELECT * FROM clients WHERE (clients.first_name = 'Andy') LIMIT 1 BEGIN INSERT INTO owners (created_at, first_name, locked, orders_count, updated_at) VALUES ('2011-08-30 05:22:57', 'Andy', 1, NULL, '2011-08-30 05:22:57') COMMIT",
            "SELECT * FROM clients WHERE ( clients.first_name = ? ) LIMIT ? BEGIN INSERT INTO owners ( created_at, first_name, locked, orders_count, updated_at ) VALUES ( ? ) COMMIT",
        ),
        // sql_metadata_multiline_comment_select_insert_lowercase_limit
        (
            "\n/* Multi-line comment */\nSELECT * FROM clients WHERE (clients.first_name = 'Andy') limit 1 BEGIN INSERT INTO owners (created_at, first_name, locked, orders_count, updated_at) VALUES ('2011-08-30 05:22:57', 'Andy', 1, NULL, '2011-08-30 05:22:57') COMMIT",
            "SELECT * FROM clients WHERE ( clients.first_name = ? ) limit ? BEGIN INSERT INTO owners ( created_at, first_name, locked, orders_count, updated_at ) VALUES ( ? ) COMMIT",
        ),
        // sql_metadata_single_line_comments_grant
        (
            "\n-- Single line comment\n-- Another single line comment\n-- Another another single line comment\nGRANT USAGE, DELETE ON SCHEMA datadog TO datadog",
            "GRANT USAGE, DELETE ON SCHEMA datadog TO datadog",
        ),
        // sql_metadata_no_collect
        (
            "\n/*\nMulti-line comment\nwith line breaks\n*/\n/* Two multi-line comments with\nline breaks */\nSELECT clients.* FROM clients INNER JOIN posts ON posts.author_id = author.id AND posts.published = 't'",
            "SELECT clients.* FROM clients INNER JOIN posts ON posts.author_id = author.id AND posts.published = ?",
        ),
        // sql_metadata_create_trigger
        (
            "CREATE TRIGGER dogwatcher SELECT ON w1 BEFORE (UPDATE d1 SET (c1, c2, c3) = (c1 + 1, c2 + 1, c3 + 1))",
            "CREATE TRIGGER dogwatcher SELECT ON w1 BEFORE ( UPDATE d1 SET ( c1, c2, c3 ) = ( c1 + ? c2 + ? c3 + ? ) )",
        ),
        // sql_metadata_table_value_constructor
        (
            "\n-- Testing table value constructor SQL expression\nSELECT * FROM (VALUES (1, 'dog')) AS d (id, animal)",
            "SELECT * FROM ( VALUES ( ? ) ) ( id, animal )",
        ),
        // sql_metadata_alter_table
        (
            "ALTER TABLE table DROP COLUMN column",
            "ALTER TABLE table DROP COLUMN column",
        ),
        // sql_metadata_revoke
        (
            "REVOKE ALL ON SCHEMA datadog FROM datadog",
            "REVOKE ALL ON SCHEMA datadog FROM datadog",
        ),
        // sql_metadata_truncate
        ("TRUNCATE TABLE datadog", "TRUNCATE TABLE datadog"),
        // sql_metadata_explicit_table
        (
            "\n-- Testing explicit table SQL expression\nWITH T1 AS (SELECT PNO , PNAME , COLOR , WEIGHT , CITY FROM P WHERE  CITY = 'London'),\nT2 AS (SELECT PNO, PNAME, COLOR, WEIGHT, CITY, 2 * WEIGHT AS NEW_WEIGHT, 'Oslo' AS NEW_CITY FROM T1),\nT3 AS ( SELECT PNO , PNAME, COLOR, NEW_WEIGHT AS WEIGHT, NEW_CITY AS CITY FROM T2),\nT4 AS ( TABLE P EXCEPT CORRESPONDING TABLE T1)\nTABLE T4 UNION CORRESPONDING TABLE T3",
            "WITH T1 SELECT PNO, PNAME, COLOR, WEIGHT, CITY FROM P WHERE CITY = ? ) T2 SELECT PNO, PNAME, COLOR, WEIGHT, CITY, ? * WEIGHT, ? FROM T1 ), T3 SELECT PNO, PNAME, COLOR, NEW_WEIGHT, NEW_CITY FROM T2 ), T4 TABLE P EXCEPT CORRESPONDING TABLE T1 ) TABLE T4 UNION CORRESPONDING TABLE T3",
        ),
        // sql_utf8_catalan_1
        (
            "SELECT Codi , Nom_CA AS Nom, Descripció_CAT AS Descripció FROM ProtValAptitud WHERE Vigent=1 ORDER BY Ordre, Codi",
            "SELECT Codi, Nom_CA, Descripció_CAT FROM ProtValAptitud WHERE Vigent = ? ORDER BY Ordre, Codi",
        ),
        // sql_utf8_catalan_2
        (
            " SELECT  dbo.Treballadors_ProtCIE_AntecedentsPatologics.IdTreballadorsProtCIE_AntecedentsPatologics,   dbo.ProtCIE.Codi As CodiProtCIE, Treballadors_ProtCIE_AntecedentsPatologics.Año,                              dbo.ProtCIE.Nom_ES, dbo.ProtCIE.Nom_CA  FROM         dbo.Treballadors_ProtCIE_AntecedentsPatologics  WITH (NOLOCK)  INNER JOIN                       dbo.ProtCIE  WITH (NOLOCK)  ON dbo.Treballadors_ProtCIE_AntecedentsPatologics.CodiProtCIE = dbo.ProtCIE.Codi  WHERE Treballadors_ProtCIE_AntecedentsPatologics.IdTreballador =  12345 ORDER BY   Treballadors_ProtCIE_AntecedentsPatologics.Año DESC, dbo.ProtCIE.Codi ",
            "SELECT dbo.Treballadors_ProtCIE_AntecedentsPatologics.IdTreballadorsProtCIE_AntecedentsPatologics, dbo.ProtCIE.Codi, Treballadors_ProtCIE_AntecedentsPatologics.Año, dbo.ProtCIE.Nom_ES, dbo.ProtCIE.Nom_CA FROM dbo.Treballadors_ProtCIE_AntecedentsPatologics WITH ( NOLOCK ) INNER JOIN dbo.ProtCIE WITH ( NOLOCK ) ON dbo.Treballadors_ProtCIE_AntecedentsPatologics.CodiProtCIE = dbo.ProtCIE.Codi WHERE Treballadors_ProtCIE_AntecedentsPatologics.IdTreballador = ? ORDER BY Treballadors_ProtCIE_AntecedentsPatologics.Año DESC, dbo.ProtCIE.Codi",
        ),
        // sql_utf8_catalan_3
        (
            "select  top 100 percent  IdTrebEmpresa as [IdTrebEmpresa], CodCli as [Client], NOMEMP as [Nom Client], Baixa as [Baixa], CASE WHEN IdCentreTreball IS NULL THEN '-' ELSE  CONVERT(VARCHAR(8),IdCentreTreball) END as [Id Centre],  CASE WHEN NOMESTAB IS NULL THEN '-' ELSE NOMESTAB END  as [Nom Centre],  TIPUS as [Tipus Lloc], CASE WHEN IdLloc IS NULL THEN '-' ELSE  CONVERT(VARCHAR(8),IdLloc) END  as [Id Lloc],  CASE WHEN NomLlocComplert IS NULL THEN '-' ELSE NomLlocComplert END  as [Lloc Treball],  CASE WHEN DesLloc IS NULL THEN '-' ELSE DesLloc END  as [Descripció], IdLlocTreballUnic as [Id Únic]  From ( SELECT    '-' AS TIPUS,  dbo.Treb_Empresa.IdTrebEmpresa, dbo.Treb_Empresa.IdTreballador, dbo.Treb_Empresa.CodCli, dbo.Clients.NOMEMP,   dbo.Treb_Empresa.Baixa,                      dbo.Treb_Empresa.IdCentreTreball, dbo.Cli_Establiments.NOMESTAB, null AS IdLloc,                        null AS NomLlocComplert, dbo.Treb_Empresa.DataInici,                        dbo.Treb_Empresa.DataFi, CASE WHEN dbo.Treb_Empresa.DesLloc IS NULL THEN '' ELSE dbo.Treb_Empresa.DesLloc END DesLloc, dbo.Treb_Empresa.IdLlocTreballUnic FROM         dbo.Clients  WITH (NOLOCK) INNER JOIN                       dbo.Treb_Empresa  WITH (NOLOCK) ON dbo.Clients.CODCLI = dbo.Treb_Empresa.CodCli LEFT OUTER JOIN                       dbo.Cli_Establiments  WITH (NOLOCK) ON dbo.Cli_Establiments.Id_ESTAB_CLI = dbo.Treb_Empresa.IdCentreTreball AND                        dbo.Cli_Establiments.CODCLI = dbo.Treb_Empresa.CodCli WHERE     dbo.Treb_Empresa.IdTreballador = 64376 AND Treb_Empresa.IdTecEIRLLlocTreball IS NULL AND IdMedEIRLLlocTreball IS NULL AND IdLlocTreballTemporal IS NULL  UNION ALL SELECT    'AV. RIESGO' AS TIPUS,  dbo.Treb_Empresa.IdTrebEmpresa, dbo.Treb_Empresa.IdTreballador, dbo.Treb_Empresa.CodCli, dbo.Clients.NOMEMP, dbo.Treb_Empresa.Baixa,                       dbo.Treb_Empresa.IdCentreTreball, dbo.Cli_Establiments.NOMESTAB, dbo.Treb_Empresa.IdTecEIRLLlocTreball AS IdLloc,                        dbo.fn_NomLlocComposat(dbo.Treb_Empresa.IdTecEIRLLlocTreball) AS NomLlocComplert, dbo.Treb_Empresa.DataInici,                        dbo.Treb_Empresa.DataFi, CASE WHEN dbo.Treb_Empresa.DesLloc IS NULL THEN '' ELSE dbo.Treb_Empresa.DesLloc END DesLloc, dbo.Treb_Empresa.IdLlocTreballUnic FROM         dbo.Clients  WITH (NOLOCK) INNER JOIN                       dbo.Treb_Empresa  WITH (NOLOCK) ON dbo.Clients.CODCLI = dbo.Treb_Empresa.CodCli LEFT OUTER JOIN                       dbo.Cli_Establiments  WITH (NOLOCK) ON dbo.Cli_Establiments.Id_ESTAB_CLI = dbo.Treb_Empresa.IdCentreTreball AND                        dbo.Cli_Establiments.CODCLI = dbo.Treb_Empresa.CodCli WHERE     (dbo.Treb_Empresa.IdTreballador = 64376) AND (NOT (dbo.Treb_Empresa.IdTecEIRLLlocTreball IS NULL))  UNION ALL SELECT     'EXTERNA' AS TIPUS,  dbo.Treb_Empresa.IdTrebEmpresa, dbo.Treb_Empresa.IdTreballador, dbo.Treb_Empresa.CodCli, dbo.Clients.NOMEMP,  dbo.Treb_Empresa.Baixa,                      dbo.Treb_Empresa.IdCentreTreball, dbo.Cli_Establiments.NOMESTAB, dbo.Treb_Empresa.IdMedEIRLLlocTreball AS IdLloc,                        dbo.fn_NomMedEIRLLlocComposat(dbo.Treb_Empresa.IdMedEIRLLlocTreball) AS NomLlocComplert,  dbo.Treb_Empresa.DataInici,                        dbo.Treb_Empresa.DataFi, CASE WHEN dbo.Treb_Empresa.DesLloc IS NULL THEN '' ELSE dbo.Treb_Empresa.DesLloc END DesLloc, dbo.Treb_Empresa.IdLlocTreballUnic FROM         dbo.Clients  WITH (NOLOCK) INNER JOIN                       dbo.Treb_Empresa  WITH (NOLOCK) ON dbo.Clients.CODCLI = dbo.Treb_Empresa.CodCli LEFT OUTER JOIN                       dbo.Cli_Establiments  WITH (NOLOCK) ON dbo.Cli_Establiments.Id_ESTAB_CLI = dbo.Treb_Empresa.IdCentreTreball AND                        dbo.Cli_Establiments.CODCLI = dbo.Treb_Empresa.CodCli WHERE     (dbo.Treb_Empresa.IdTreballador = 64376) AND (Treb_Empresa.IdTecEIRLLlocTreball IS NULL) AND (NOT (dbo.Treb_Empresa.IdMedEIRLLlocTreball IS NULL))  UNION ALL SELECT     'TEMPORAL' AS TIPUS,  dbo.Treb_Empresa.IdTrebEmpresa, dbo.Treb_Empresa.IdTreballador, dbo.Treb_Empresa.CodCli, dbo.Clients.NOMEMP, dbo.Treb_Empresa.Baixa,                       dbo.Treb_Empresa.IdCentreTreball, dbo.Cli_Establiments.NOMESTAB, dbo.Treb_Empresa.IdLlocTreballTemporal AS IdLloc,                       dbo.Lloc_Treball_Temporal.NomLlocTreball AS NomLlocComplert,  dbo.Treb_Empresa.DataInici,                        dbo.Treb_Empresa.DataFi, CASE WHEN dbo.Treb_Empresa.DesLloc IS NULL THEN '' ELSE dbo.Treb_Empresa.DesLloc END DesLloc, dbo.Treb_Empresa.IdLlocTreballUnic FROM         dbo.Clients  WITH (NOLOCK) INNER JOIN                       dbo.Treb_Empresa  WITH (NOLOCK) ON dbo.Clients.CODCLI = dbo.Treb_Empresa.CodCli INNER JOIN                       dbo.Lloc_Treball_Temporal  WITH (NOLOCK) ON dbo.Treb_Empresa.IdLlocTreballTemporal = dbo.Lloc_Treball_Temporal.IdLlocTreballTemporal LEFT OUTER JOIN                       dbo.Cli_Establiments  WITH (NOLOCK) ON dbo.Cli_Establiments.Id_ESTAB_CLI = dbo.Treb_Empresa.IdCentreTreball AND                        dbo.Cli_Establiments.CODCLI = dbo.Treb_Empresa.CodCli WHERE     dbo.Treb_Empresa.IdTreballador = 64376 AND Treb_Empresa.IdTecEIRLLlocTreball IS NULL AND IdMedEIRLLlocTreball IS NULL ) as taula  Where 1=0 ",
            "select top ? percent IdTrebEmpresa, CodCli, NOMEMP, Baixa, CASE WHEN IdCentreTreball IS ? THEN ? ELSE CONVERT ( VARCHAR ( ? ) IdCentreTreball ) END, CASE WHEN NOMESTAB IS ? THEN ? ELSE NOMESTAB END, TIPUS, CASE WHEN IdLloc IS ? THEN ? ELSE CONVERT ( VARCHAR ( ? ) IdLloc ) END, CASE WHEN NomLlocComplert IS ? THEN ? ELSE NomLlocComplert END, CASE WHEN DesLloc IS ? THEN ? ELSE DesLloc END, IdLlocTreballUnic From ( SELECT ?, dbo.Treb_Empresa.IdTrebEmpresa, dbo.Treb_Empresa.IdTreballador, dbo.Treb_Empresa.CodCli, dbo.Clients.NOMEMP, dbo.Treb_Empresa.Baixa, dbo.Treb_Empresa.IdCentreTreball, dbo.Cli_Establiments.NOMESTAB, ?, ?, dbo.Treb_Empresa.DataInici, dbo.Treb_Empresa.DataFi, CASE WHEN dbo.Treb_Empresa.DesLloc IS ? THEN ? ELSE dbo.Treb_Empresa.DesLloc END DesLloc, dbo.Treb_Empresa.IdLlocTreballUnic FROM dbo.Clients WITH ( NOLOCK ) INNER JOIN dbo.Treb_Empresa WITH ( NOLOCK ) ON dbo.Clients.CODCLI = dbo.Treb_Empresa.CodCli LEFT OUTER JOIN dbo.Cli_Establiments WITH ( NOLOCK ) ON dbo.Cli_Establiments.Id_ESTAB_CLI = dbo.Treb_Empresa.IdCentreTreball AND dbo.Cli_Establiments.CODCLI = dbo.Treb_Empresa.CodCli WHERE dbo.Treb_Empresa.IdTreballador = ? AND Treb_Empresa.IdTecEIRLLlocTreball IS ? AND IdMedEIRLLlocTreball IS ? AND IdLlocTreballTemporal IS ? UNION ALL SELECT ?, dbo.Treb_Empresa.IdTrebEmpresa, dbo.Treb_Empresa.IdTreballador, dbo.Treb_Empresa.CodCli, dbo.Clients.NOMEMP, dbo.Treb_Empresa.Baixa, dbo.Treb_Empresa.IdCentreTreball, dbo.Cli_Establiments.NOMESTAB, dbo.Treb_Empresa.IdTecEIRLLlocTreball, dbo.fn_NomLlocComposat ( dbo.Treb_Empresa.IdTecEIRLLlocTreball ), dbo.Treb_Empresa.DataInici, dbo.Treb_Empresa.DataFi, CASE WHEN dbo.Treb_Empresa.DesLloc IS ? THEN ? ELSE dbo.Treb_Empresa.DesLloc END DesLloc, dbo.Treb_Empresa.IdLlocTreballUnic FROM dbo.Clients WITH ( NOLOCK ) INNER JOIN dbo.Treb_Empresa WITH ( NOLOCK ) ON dbo.Clients.CODCLI = dbo.Treb_Empresa.CodCli LEFT OUTER JOIN dbo.Cli_Establiments WITH ( NOLOCK ) ON dbo.Cli_Establiments.Id_ESTAB_CLI = dbo.Treb_Empresa.IdCentreTreball AND dbo.Cli_Establiments.CODCLI = dbo.Treb_Empresa.CodCli WHERE ( dbo.Treb_Empresa.IdTreballador = ? ) AND ( NOT ( dbo.Treb_Empresa.IdTecEIRLLlocTreball IS ? ) ) UNION ALL SELECT ?, dbo.Treb_Empresa.IdTrebEmpresa, dbo.Treb_Empresa.IdTreballador, dbo.Treb_Empresa.CodCli, dbo.Clients.NOMEMP, dbo.Treb_Empresa.Baixa, dbo.Treb_Empresa.IdCentreTreball, dbo.Cli_Establiments.NOMESTAB, dbo.Treb_Empresa.IdMedEIRLLlocTreball, dbo.fn_NomMedEIRLLlocComposat ( dbo.Treb_Empresa.IdMedEIRLLlocTreball ), dbo.Treb_Empresa.DataInici, dbo.Treb_Empresa.DataFi, CASE WHEN dbo.Treb_Empresa.DesLloc IS ? THEN ? ELSE dbo.Treb_Empresa.DesLloc END DesLloc, dbo.Treb_Empresa.IdLlocTreballUnic FROM dbo.Clients WITH ( NOLOCK ) INNER JOIN dbo.Treb_Empresa WITH ( NOLOCK ) ON dbo.Clients.CODCLI = dbo.Treb_Empresa.CodCli LEFT OUTER JOIN dbo.Cli_Establiments WITH ( NOLOCK ) ON dbo.Cli_Establiments.Id_ESTAB_CLI = dbo.Treb_Empresa.IdCentreTreball AND dbo.Cli_Establiments.CODCLI = dbo.Treb_Empresa.CodCli WHERE ( dbo.Treb_Empresa.IdTreballador = ? ) AND ( Treb_Empresa.IdTecEIRLLlocTreball IS ? ) AND ( NOT ( dbo.Treb_Empresa.IdMedEIRLLlocTreball IS ? ) ) UNION ALL SELECT ?, dbo.Treb_Empresa.IdTrebEmpresa, dbo.Treb_Empresa.IdTreballador, dbo.Treb_Empresa.CodCli, dbo.Clients.NOMEMP, dbo.Treb_Empresa.Baixa, dbo.Treb_Empresa.IdCentreTreball, dbo.Cli_Establiments.NOMESTAB, dbo.Treb_Empresa.IdLlocTreballTemporal, dbo.Lloc_Treball_Temporal.NomLlocTreball, dbo.Treb_Empresa.DataInici, dbo.Treb_Empresa.DataFi, CASE WHEN dbo.Treb_Empresa.DesLloc IS ? THEN ? ELSE dbo.Treb_Empresa.DesLloc END DesLloc, dbo.Treb_Empresa.IdLlocTreballUnic FROM dbo.Clients WITH ( NOLOCK ) INNER JOIN dbo.Treb_Empresa WITH ( NOLOCK ) ON dbo.Clients.CODCLI = dbo.Treb_Empresa.CodCli INNER JOIN dbo.Lloc_Treball_Temporal WITH ( NOLOCK ) ON dbo.Treb_Empresa.IdLlocTreballTemporal = dbo.Lloc_Treball_Temporal.IdLlocTreballTemporal LEFT OUTER JOIN dbo.Cli_Establiments WITH ( NOLOCK ) ON dbo.Cli_Establiments.Id_ESTAB_CLI = dbo.Treb_Empresa.IdCentreTreball AND dbo.Cli_Establiments.CODCLI = dbo.Treb_Empresa.CodCli WHERE dbo.Treb_Empresa.IdTreballador = ? AND Treb_Empresa.IdTecEIRLLlocTreball IS ? AND IdMedEIRLLlocTreball IS ? ) Where ? = ?",
        ),
        // sql_utf8_catalan_4
        (
            "select  IdHistLabAnt as [IdHistLabAnt], IdTreballador as [IdTreballador], Empresa as [Professió], Anys as [Anys],  Riscs as [Riscos], Nom_CA AS [Prot CNO], Nom_ES as [Prot CNO Altre Idioma]   From ( SELECT     dbo.Treb_HistAnt.IdHistLabAnt, dbo.Treb_HistAnt.IdTreballador,           dbo.Treb_HistAnt.Empresa, dbo.Treb_HistAnt.Anys, dbo.Treb_HistAnt.Riscs, dbo.Treb_HistAnt.CodiProtCNO,           dbo.ProtCNO.Nom_ES, dbo.ProtCNO.Nom_CA  FROM     dbo.Treb_HistAnt  WITH (NOLOCK) LEFT OUTER JOIN                       dbo.ProtCNO  WITH (NOLOCK) ON dbo.Treb_HistAnt.CodiProtCNO = dbo.ProtCNO.Codi  Where  dbo.Treb_HistAnt.IdTreballador = 12345 ) as taula ",
            "select IdHistLabAnt, IdTreballador, Empresa, Anys, Riscs, Nom_CA, Nom_ES From ( SELECT dbo.Treb_HistAnt.IdHistLabAnt, dbo.Treb_HistAnt.IdTreballador, dbo.Treb_HistAnt.Empresa, dbo.Treb_HistAnt.Anys, dbo.Treb_HistAnt.Riscs, dbo.Treb_HistAnt.CodiProtCNO, dbo.ProtCNO.Nom_ES, dbo.ProtCNO.Nom_CA FROM dbo.Treb_HistAnt WITH ( NOLOCK ) LEFT OUTER JOIN dbo.ProtCNO WITH ( NOLOCK ) ON dbo.Treb_HistAnt.CodiProtCNO = dbo.ProtCNO.Codi Where dbo.Treb_HistAnt.IdTreballador = ? )",
        ),
        // sql_utf8_catalan_5
        (
            "SELECT     Cli_Establiments.CODCLI, Cli_Establiments.Id_ESTAB_CLI As [Código Centro Trabajo], Cli_Establiments.CODIGO_CENTRO_AXAPTA As [Código C. Axapta],  Cli_Establiments.NOMESTAB As [Nombre],                                 Cli_Establiments.ADRECA As [Dirección], Cli_Establiments.CodPostal As [Código Postal], Cli_Establiments.Poblacio as [Población], Cli_Establiments.Provincia,                                Cli_Establiments.TEL As [Tel],  Cli_Establiments.EMAIL As [EMAIL],                                Cli_Establiments.PERS_CONTACTE As [Contacto], Cli_Establiments.PERS_CONTACTE_CARREC As [Cargo Contacto], Cli_Establiments.NumTreb As [Plantilla],                                Cli_Establiments.Localitzacio As [Localización], Tipus_Activitat.CNAE, Tipus_Activitat.Nom_ES As [Nombre Actividad], ACTIVO AS [Activo]                        FROM         Cli_Establiments LEFT OUTER JOIN                                    Tipus_Activitat ON Cli_Establiments.Id_ACTIVITAT = Tipus_Activitat.IdActivitat                        Where CODCLI = '01234' AND CENTRE_CORRECTE = 3 AND ACTIVO = 5                        ORDER BY Cli_Establiments.CODIGO_CENTRO_AXAPTA ",
            "SELECT Cli_Establiments.CODCLI, Cli_Establiments.Id_ESTAB_CLI, Cli_Establiments.CODIGO_CENTRO_AXAPTA, Cli_Establiments.NOMESTAB, Cli_Establiments.ADRECA, Cli_Establiments.CodPostal, Cli_Establiments.Poblacio, Cli_Establiments.Provincia, Cli_Establiments.TEL, Cli_Establiments.EMAIL, Cli_Establiments.PERS_CONTACTE, Cli_Establiments.PERS_CONTACTE_CARREC, Cli_Establiments.NumTreb, Cli_Establiments.Localitzacio, Tipus_Activitat.CNAE, Tipus_Activitat.Nom_ES, ACTIVO FROM Cli_Establiments LEFT OUTER JOIN Tipus_Activitat ON Cli_Establiments.Id_ACTIVITAT = Tipus_Activitat.IdActivitat Where CODCLI = ? AND CENTRE_CORRECTE = ? AND ACTIVO = ? ORDER BY Cli_Establiments.CODIGO_CENTRO_AXAPTA",
        ),
        // sql_utf8_dollar_field
        (
            "select * from dollarField$ as df from some$dollar$filled_thing$$;",
            "select * from dollarField$ from some$dollar$filled_thing$$",
        ),
        // sql_utf8_backtick_jp
        ("select * from `構わない`;", "select * from 構わない"),
        // sql_utf8_replacement_chars_1
        (
            "select * from names where name like '�����';",
            "select * from names where name like ?",
        ),
        // sql_utf8_replacement_chars_2
        (
            "select replacement from table where replacement = 'i�n�t�e��rspersed';",
            "select replacement from table where replacement = ?",
        ),
        // sql_utf8_replacement_char_3
        ("SELECT ('�');", "SELECT ( ? )"),
        // sql_replace_digits_off_0
        (
            "REPLACE INTO sales_2019_07_01 (`itemID`, `date`, `qty`, `price`) VALUES ((SELECT itemID FROM item1001 WHERE `sku` = [sku]), CURDATE(), [qty], 0.00)",
            "REPLACE INTO sales_2019_07_01 ( itemID, date, qty, price ) VALUES ( ( SELECT itemID FROM item1001 WHERE sku = [ sku ] ), CURDATE ( ), [ qty ], ? )",
        ),
        // sql_replace_digits_off_1
        (
            "SELECT ddh19.name, ddt.tags FROM dd91219.host ddh19, dd21916.host_tags ddt WHERE ddh19.id = ddt.host_id AND ddh19.org_id = 2 AND ddh19.name = 'datadog'",
            "SELECT ddh19.name, ddt.tags FROM dd91219.host ddh19, dd21916.host_tags ddt WHERE ddh19.id = ddt.host_id AND ddh19.org_id = ? AND ddh19.name = ?",
        ),
        // sql_replace_digits_off_2
        (
            "SELECT ddu2.name, ddo.id10, ddk.app_key52 FROM dd3120.user ddu2, dd1931.orgs55 ddo, dd53819.keys ddk",
            "SELECT ddu2.name, ddo.id10, ddk.app_key52 FROM dd3120.user ddu2, dd1931.orgs55 ddo, dd53819.keys ddk",
        ),
        // sql_replace_digits_off_3
        (
            "SELECT daily_values1529.*, LEAST((5040000 - @runtot), value1830) AS value1830,\n(@runtot := @runtot + daily_values1529.value1830) AS total\nFROM (SELECT @runtot:=0) AS n,\ndaily_values1529 WHERE daily_values1529.subject_id = 12345 AND daily_values1592.subject_type = 'Skippity'\nAND (daily_values1529.date BETWEEN '2018-05-09' AND '2018-06-19') HAVING value >= 0 ORDER BY date",
            "SELECT daily_values1529.*, LEAST ( ( ? - @runtot ), value1830 ), ( @runtot := @runtot + daily_values1529.value1830 ) FROM ( SELECT @runtot := ? ), daily_values1529 WHERE daily_values1529.subject_id = ? AND daily_values1592.subject_type = ? AND ( daily_values1529.date BETWEEN ? AND ? ) HAVING value >= ? ORDER BY date",
        ),
        // sql_replace_digits_off_4
        (
            "WITH sales AS\n(SELECT sf2.*\n\tFROM gosalesdw28391.sls_order_method_dim AS md,\n\t\tgosalesdw1920.sls_product_dim391 AS pd190,\n\t\tgosalesdw3819.emp_employee_dim AS ed,\n\t\tgosalesdw3919.sls_sales_fact3819 AS sf2\n\tWHERE pd190.product_key = sf2.product_key\n\tAND pd190.product_number381 > 10000\n\tAND pd190.base_product_key > 30\n\tAND md.order_method_key = sf2.order_method_key8319\n\tAND md.order_method_code > 5\n\tAND ed.employee_key = sf2.employee_key\n\tAND ed.manager_code1 > 20),\ninventory3118 AS\n(SELECT if.*\n\tFROM gosalesdw1592.go_branch_dim AS bd3221,\n\tgosalesdw.dist_inventory_fact AS if\n\tWHERE if.branch_key = bd3221.branch_key\n\tAND bd3221.branch_code > 20)\nSELECT sales1828.product_key AS PROD_KEY,\nSUM(CAST (inventory3118.quantity_shipped AS BIGINT)) AS INV_SHIPPED3118,\nSUM(CAST (sales1828.quantity AS BIGINT)) AS PROD_QUANTITY,\nRANK() OVER ( ORDER BY SUM(CAST (sales1828.quantity AS BIGINT)) DESC) AS PROD_RANK\nFROM sales1828, inventory3118\nWHERE sales1828.product_key = inventory3118.product_key\nGROUP BY sales1828.product_key",
            "WITH sales SELECT sf2.* FROM gosalesdw28391.sls_order_method_dim, gosalesdw1920.sls_product_dim391, gosalesdw3819.emp_employee_dim, gosalesdw3919.sls_sales_fact3819 WHERE pd190.product_key = sf2.product_key AND pd190.product_number381 > ? AND pd190.base_product_key > ? AND md.order_method_key = sf2.order_method_key8319 AND md.order_method_code > ? AND ed.employee_key = sf2.employee_key AND ed.manager_code1 > ? ) inventory3118 SELECT if.* FROM gosalesdw1592.go_branch_dim, gosalesdw.dist_inventory_fact WHERE if.branch_key = bd3221.branch_key AND bd3221.branch_code > ? ) SELECT sales1828.product_key, SUM ( CAST ( inventory3118.quantity_shipped ) ), SUM ( CAST ( sales1828.quantity ) ), RANK ( ) OVER ( ORDER BY SUM ( CAST ( sales1828.quantity ) ) DESC ) FROM sales1828, inventory3118 WHERE sales1828.product_key = inventory3118.product_key GROUP BY sales1828.product_key",
        ),
        // sql_quantizer_0
        (
            "SELECT \"table\".\"field\" FROM \"table\" WHERE \"table\".\"otherfield\" = $? AND \"table\".\"thirdfield\" = $?;",
            "SELECT table . field FROM table WHERE table . otherfield = ? AND table . thirdfield = ?",
        ),
        // sql_quantizer_1
        (
            "select * from users where id = 42",
            "select * from users where id = ?",
        ),
        // sql_quantizer_2
        (
            "select * from users where float = .43422",
            "select * from users where float = ?",
        ),
        // sql_quantizer_3
        (
            "SELECT host, status FROM ec2_status WHERE org_id = 42",
            "SELECT host, status FROM ec2_status WHERE org_id = ?",
        ),
        // sql_quantizer_4
        (
            "SELECT host, status FROM ec2_status WHERE org_id=42",
            "SELECT host, status FROM ec2_status WHERE org_id = ?",
        ),
        // sql_quantizer_5
        (
            "-- get user \n--\n select * \n   from users \n    where\n       id = 214325346",
            "select * from users where id = ?",
        ),
        // sql_quantizer_6
        (
            "SELECT * FROM `host` WHERE `id` IN (42, 43) /*comment with parameters,host:localhost,url:controller#home,id:FF005:00CAA*/",
            "SELECT * FROM host WHERE id IN ( ? )",
        ),
        // sql_quantizer_7
        (
            "SELECT `host`.`address` FROM `host` WHERE org_id=42",
            "SELECT host . address FROM host WHERE org_id = ?",
        ),
        // sql_quantizer_8
        (
            "SELECT \"host\".\"address\" FROM \"host\" WHERE org_id=42",
            "SELECT host . address FROM host WHERE org_id = ?",
        ),
        // sql_quantizer_9
        (
            "SELECT * FROM host WHERE id IN (42, 43) /*\n\t\t\tmultiline comment with parameters,\n\t\t\thost:localhost,url:controller#home,id:FF005:00CAA\n\t\t\t*/",
            "SELECT * FROM host WHERE id IN ( ? )",
        ),
        // sql_quantizer_10
        (
            "UPDATE user_dash_pref SET json_prefs = %(json_prefs)s, modified = '2015-08-27 22:10:32.492912' WHERE user_id = %(user_id)s AND url = %(url)s",
            "UPDATE user_dash_pref SET json_prefs = ? modified = ? WHERE user_id = ? AND url = ?",
        ),
        // sql_quantizer_11
        (
            "SELECT DISTINCT host.id AS host_id FROM host JOIN host_alias ON host_alias.host_id = host.id WHERE host.org_id = %(org_id_1)s AND host.name NOT IN (%(name_1)s) AND host.name IN (%(name_2)s, %(name_3)s, %(name_4)s, %(name_5)s)",
            "SELECT DISTINCT host.id FROM host JOIN host_alias ON host_alias.host_id = host.id WHERE host.org_id = ? AND host.name NOT IN ( ? ) AND host.name IN ( ? )",
        ),
        // sql_quantizer_12
        (
            "SELECT org_id, metric_key FROM metrics_metadata WHERE org_id = %(org_id)s AND metric_key = ANY(array[75])",
            "SELECT org_id, metric_key FROM metrics_metadata WHERE org_id = ? AND metric_key = ANY ( array [ ? ] )",
        ),
        // sql_quantizer_13
        (
            "SELECT org_id, metric_key   FROM metrics_metadata   WHERE org_id = %(org_id)s AND metric_key = ANY(array[21, 25, 32])",
            "SELECT org_id, metric_key FROM metrics_metadata WHERE org_id = ? AND metric_key = ANY ( array [ ? ] )",
        ),
        // sql_quantizer_14
        (
            "SELECT articles.* FROM articles WHERE articles.id = 1 LIMIT 1",
            "SELECT articles.* FROM articles WHERE articles.id = ? LIMIT ?",
        ),
        // sql_quantizer_lowercase_limit
        (
            "SELECT articles.* FROM articles WHERE articles.id = 1 limit 1",
            "SELECT articles.* FROM articles WHERE articles.id = ? limit ?",
        ),
        // sql_quantizer_15
        (
            "SELECT articles.* FROM articles WHERE articles.id = 1 LIMIT 1, 20",
            "SELECT articles.* FROM articles WHERE articles.id = ? LIMIT ?",
        ),
        // sql_quantizer_16
        (
            "SELECT articles.* FROM articles WHERE articles.id = 1 LIMIT 1, 20;",
            "SELECT articles.* FROM articles WHERE articles.id = ? LIMIT ?",
        ),
        // sql_quantizer_limit_two_arguments_lowercase
        (
            "SELECT articles.* FROM articles WHERE articles.id = 1 LIMIT 1, 20;",
            "SELECT articles.* FROM articles WHERE articles.id = ? LIMIT ?",
        ),
        // sql_quantizer_17
        (
            "SELECT articles.* FROM articles WHERE articles.id = 1 LIMIT 15,20;",
            "SELECT articles.* FROM articles WHERE articles.id = ? LIMIT ?",
        ),
        // sql_quantizer_18
        (
            "SELECT articles.* FROM articles WHERE articles.id = 1 LIMIT 1;",
            "SELECT articles.* FROM articles WHERE articles.id = ? LIMIT ?",
        ),
        // sql_quantizer_19
        (
            "SELECT articles.* FROM articles WHERE (articles.created_at BETWEEN '2016-10-31 23:00:00.000000' AND '2016-11-01 23:00:00.000000')",
            "SELECT articles.* FROM articles WHERE ( articles.created_at BETWEEN ? AND ? )",
        ),
        // sql_quantizer_20
        (
            "SELECT articles.* FROM articles WHERE (articles.created_at BETWEEN $1 AND $2)",
            "SELECT articles.* FROM articles WHERE ( articles.created_at BETWEEN ? AND ? )",
        ),
        // sql_quantizer_21
        (
            "SELECT articles.* FROM articles WHERE (articles.published != true)",
            "SELECT articles.* FROM articles WHERE ( articles.published != ? )",
        ),
        // sql_quantizer_22
        (
            "SELECT articles.* FROM articles WHERE (title = 'guides.rubyonrails.org')",
            "SELECT articles.* FROM articles WHERE ( title = ? )",
        ),
        // sql_quantizer_23
        (
            "SELECT articles.* FROM articles WHERE ( title = ? ) AND ( author = ? )",
            "SELECT articles.* FROM articles WHERE ( title = ? ) AND ( author = ? )",
        ),
        // sql_quantizer_24
        (
            "SELECT articles.* FROM articles WHERE ( title = :title )",
            "SELECT articles.* FROM articles WHERE ( title = :title )",
        ),
        // sql_quantizer_25
        (
            "SELECT articles.* FROM articles WHERE ( title = @title )",
            "SELECT articles.* FROM articles WHERE ( title = @title )",
        ),
        // sql_quantizer_26
        (
            "SELECT date(created_at) as ordered_date, sum(price) as total_price FROM orders GROUP BY date(created_at) HAVING sum(price) > 100",
            "SELECT date ( created_at ), sum ( price ) FROM orders GROUP BY date ( created_at ) HAVING sum ( price ) > ?",
        ),
        // sql_quantizer_27
        (
            "SELECT * FROM articles WHERE id > 10 ORDER BY id asc LIMIT 20",
            "SELECT * FROM articles WHERE id > ? ORDER BY id asc LIMIT ?",
        ),
        // sql_quantizer_28
        (
            "SELECT clients.* FROM clients INNER JOIN posts ON posts.author_id = author.id AND posts.published = 't'",
            "SELECT clients.* FROM clients INNER JOIN posts ON posts.author_id = author.id AND posts.published = ?",
        ),
        // sql_quantizer_29
        (
            "SELECT articles.* FROM articles WHERE articles.id IN (1, 3, 5)",
            "SELECT articles.* FROM articles WHERE articles.id IN ( ? )",
        ),
        // sql_quantizer_30
        (
            "SELECT * FROM clients WHERE (clients.first_name = 'Andy') LIMIT 1 BEGIN INSERT INTO clients (created_at, first_name, locked, orders_count, updated_at) VALUES ('2011-08-30 05:22:57', 'Andy', 1, NULL, '2011-08-30 05:22:57') COMMIT",
            "SELECT * FROM clients WHERE ( clients.first_name = ? ) LIMIT ? BEGIN INSERT INTO clients ( created_at, first_name, locked, orders_count, updated_at ) VALUES ( ? ) COMMIT",
        ),
        // sql_quantizer_31
        (
            "SELECT * FROM clients WHERE (clients.first_name = 'Andy') LIMIT 15, 25 BEGIN INSERT INTO clients (created_at, first_name, locked, orders_count, updated_at) VALUES ('2011-08-30 05:22:57', 'Andy', 1, NULL, '2011-08-30 05:22:57') COMMIT",
            "SELECT * FROM clients WHERE ( clients.first_name = ? ) LIMIT ? BEGIN INSERT INTO clients ( created_at, first_name, locked, orders_count, updated_at ) VALUES ( ? ) COMMIT",
        ),
        // sql_quantizer_32
        ("SAVEPOINT \"s139956586256192_x1\"", "SAVEPOINT ?"),
        // sql_quantizer_33
        (
            "INSERT INTO user (id, username) VALUES ('Fred','Smith'), ('John','Smith'), ('Michael','Smith'), ('Robert','Smith');",
            "INSERT INTO user ( id, username ) VALUES ( ? )",
        ),
        // sql_quantizer_34
        (
            "CREATE KEYSPACE Excelsior WITH replication = {'class': 'SimpleStrategy', 'replication_factor' : 3};",
            "CREATE KEYSPACE Excelsior WITH replication = ?",
        ),
        // sql_quantizer_35
        (
            "SELECT \"webcore_page\".\"id\" FROM \"webcore_page\" WHERE \"webcore_page\".\"slug\" = %s ORDER BY \"webcore_page\".\"path\" ASC LIMIT 1",
            "SELECT webcore_page . id FROM webcore_page WHERE webcore_page . slug = ? ORDER BY webcore_page . path ASC LIMIT ?",
        ),
        // sql_quantizer_36
        (
            "SELECT server_table.host AS host_id FROM table#.host_tags as server_table WHERE server_table.host_id = 50",
            "SELECT server_table.host FROM table#.host_tags WHERE server_table.host_id = ?",
        ),
        // sql_quantizer_37
        (
            "INSERT INTO delayed_jobs (attempts, created_at, failed_at, handler, last_error, locked_at, locked_by, priority, queue, run_at, updated_at) VALUES (0, '2016-12-04 17:09:59', NULL, '--- !ruby/object:Delayed::PerformableMethod\nobject: !ruby/object:Item\n  store:\n  - a simple string\n  - an \\'escaped \\' string\n  - another \\'escaped\\' string\n  - 42\n  string: a string with many \\\\\\\\\\'escapes\\\\\\\\\\'\nmethod_name: :show_store\nargs: []\n', NULL, NULL, NULL, 0, NULL, '2016-12-04 17:09:59', '2016-12-04 17:09:59')",
            "INSERT INTO delayed_jobs ( attempts, created_at, failed_at, handler, last_error, locked_at, locked_by, priority, queue, run_at, updated_at ) VALUES ( ? )",
        ),
        // sql_quantizer_38
        (
            "SELECT name, pretty_print(address) FROM people;",
            "SELECT name, pretty_print ( address ) FROM people",
        ),
        // sql_quantizer_39
        (
            "* SELECT * FROM fake_data(1, 2, 3);",
            "* SELECT * FROM fake_data ( ? )",
        ),
        // sql_quantizer_40
        (
            "CREATE FUNCTION add(integer, integer) RETURNS integer\n AS 'select $1 + $2;'\n LANGUAGE SQL\n IMMUTABLE\n RETURNS NULL ON NULL INPUT;",
            "CREATE FUNCTION add ( integer, integer ) RETURNS integer LANGUAGE SQL IMMUTABLE RETURNS ? ON ? INPUT",
        ),
        // sql_quantizer_41
        (
            "SELECT * FROM public.table ( array [ ROW ( array [ 'magic', 'foo',",
            "SELECT * FROM public.table ( array [ ROW ( array [ ?",
        ),
        // sql_quantizer_42
        (
            "SELECT pg_try_advisory_lock (123) AS t46eef3f025cc27feb31ca5a2d668a09a",
            "SELECT pg_try_advisory_lock ( ? )",
        ),
        // sql_quantizer_43
        (
            "INSERT INTO `qual-aa`.issues (alert0 , alert1) VALUES (NULL, NULL)",
            "INSERT INTO qual-aa . issues ( alert0, alert1 ) VALUES ( ? )",
        ),
        // sql_quantizer_44
        (
            "INSERT INTO user (id, email, name) VALUES (null, ?, ?)",
            "INSERT INTO user ( id, email, name ) VALUES ( ? )",
        ),
        // sql_quantizer_45
        (
            "select * from users where id = 214325346     # This comment continues to the end of line",
            "select * from users where id = ?",
        ),
        // sql_quantizer_46
        (
            "select * from users where id = 214325346     -- This comment continues to the end of line",
            "select * from users where id = ?",
        ),
        // sql_quantizer_47
        (
            "SELECT * FROM /* this is an in-line comment */ users;",
            "SELECT * FROM users",
        ),
        // sql_quantizer_48
        (
            "SELECT /*! STRAIGHT_JOIN */ col1 FROM table1",
            "SELECT col1 FROM table1",
        ),
        // sql_quantizer_49
        (
            "DELETE FROM t1\n\t\t\tWHERE s11 > ANY\n\t\t\t(SELECT COUNT(*) /* no hint */ FROM t2\n\t\t\tWHERE NOT EXISTS\n\t\t\t(SELECT * FROM t3\n\t\t\tWHERE ROW(5*t2.s1,77)=\n\t\t\t(SELECT 50,11*s1 FROM t4 UNION SELECT 50,77 FROM\n\t\t\t(SELECT * FROM t5) AS t5)));",
            "DELETE FROM t1 WHERE s11 > ANY ( SELECT COUNT ( * ) FROM t2 WHERE NOT EXISTS ( SELECT * FROM t3 WHERE ROW ( ? * t2.s1, ? ) = ( SELECT ? * s1 FROM t4 UNION SELECT ? FROM ( SELECT * FROM t5 ) ) ) )",
        ),
        // sql_quantizer_50
        (
            "SET @g = 'POLYGON((0 0,10 0,10 10,0 10,0 0),(5 5,7 5,7 7,5 7, 5 5))';",
            "SET @g = ?",
        ),
        // sql_quantizer_51
        (
            "SELECT daily_values.*,\n                    LEAST((5040000 - @runtot), value) AS value,\n                    (@runtot := @runtot + daily_values.value) AS total FROM (SELECT @runtot:=0) AS n, `daily_values`  WHERE `daily_values`.`subject_id` = 12345 AND `daily_values`.`subject_type` = 'Skippity' AND (daily_values.date BETWEEN '2018-05-09' AND '2018-06-19') HAVING value >= 0 ORDER BY date",
            "SELECT daily_values.*, LEAST ( ( ? - @runtot ), value ), ( @runtot := @runtot + daily_values.value ) FROM ( SELECT @runtot := ? ), daily_values WHERE daily_values . subject_id = ? AND daily_values . subject_type = ? AND ( daily_values.date BETWEEN ? AND ? ) HAVING value >= ? ORDER BY date",
        ),
        // sql_quantizer_52
        (
            "    SELECT\n      t1.userid,\n      t1.fullname,\n      t1.firm_id,\n      t2.firmname,\n      t1.email,\n      t1.location,\n      t1.state,\n      t1.phone,\n      t1.url,\n      DATE_FORMAT( t1.lastmod, \"%m/%d/%Y %h:%i:%s\" ) AS lastmod,\n      t1.lastmod AS lastmod_raw,\n      t1.user_status,\n      t1.pw_expire,\n      DATE_FORMAT( t1.pw_expire, \"%m/%d/%Y\" ) AS pw_expire_date,\n      t1.addr1,\n      t1.addr2,\n      t1.zipcode,\n      t1.office_id,\n      t1.default_group,\n      t3.firm_status,\n      t1.title\n    FROM\n           userdata      AS t1\n      LEFT JOIN lawfirm_names AS t2 ON t1.firm_id = t2.firm_id\n      LEFT JOIN lawfirms      AS t3 ON t1.firm_id = t3.firm_id\n    WHERE\n      t1.userid = 'jstein'\n\n  ",
            "SELECT t1.userid, t1.fullname, t1.firm_id, t2.firmname, t1.email, t1.location, t1.state, t1.phone, t1.url, DATE_FORMAT ( t1.lastmod, %m/%d/%Y %h:%i:%s ), t1.lastmod, t1.user_status, t1.pw_expire, DATE_FORMAT ( t1.pw_expire, %m/%d/%Y ), t1.addr1, t1.addr2, t1.zipcode, t1.office_id, t1.default_group, t3.firm_status, t1.title FROM userdata LEFT JOIN lawfirm_names ON t1.firm_id = t2.firm_id LEFT JOIN lawfirms ON t1.firm_id = t3.firm_id WHERE t1.userid = ?",
        ),
        // sql_quantizer_53
        (
            "SELECT [b].[BlogId], [b].[Name]\nFROM [Blogs] AS [b]\nORDER BY [b].[Name]",
            "SELECT [ b ] . [ BlogId ], [ b ] . [ Name ] FROM [ Blogs ] ORDER BY [ b ] . [ Name ]",
        ),
        // sql_quantizer_54
        (
            "SELECT * FROM users WHERE firstname=''",
            "SELECT * FROM users WHERE firstname = ?",
        ),
        // sql_quantizer_55
        (
            "SELECT * FROM users WHERE firstname=' '",
            "SELECT * FROM users WHERE firstname = ?",
        ),
        // sql_quantizer_56
        (
            "SELECT * FROM users WHERE firstname=\"\"",
            "SELECT * FROM users WHERE firstname = ?",
        ),
        // sql_quantizer_57
        (
            "SELECT * FROM users WHERE lastname=\" \"",
            "SELECT * FROM users WHERE lastname = ?",
        ),
        // sql_quantizer_58
        (
            "SELECT * FROM users WHERE lastname=\"\t \"",
            "SELECT * FROM users WHERE lastname = ?",
        ),
        // sql_quantizer_59
        (
            "SELECT customer_item_list_id, customer_id FROM customer_item_list WHERE type = wishlist AND customer_id = ? AND visitor_id IS ? UNION SELECT customer_item_list_id, customer_id FROM customer_item_list WHERE type = wishlist AND customer_id IS ? AND visitor_id = \"AA0DKTGEM6LRN3WWPZ01Q61E3J7ROX7O\" ORDER BY customer_id DESC",
            "SELECT customer_item_list_id, customer_id FROM customer_item_list WHERE type = wishlist AND customer_id = ? AND visitor_id IS ? UNION SELECT customer_item_list_id, customer_id FROM customer_item_list WHERE type = wishlist AND customer_id IS ? AND visitor_id = ? ORDER BY customer_id DESC",
        ),
        // sql_quantizer_60
        (
            "update Orders set created = \"2019-05-24 00:26:17\", gross = 30.28, payment_type = \"eventbrite\", mg_fee = \"3.28\", fee_collected = \"3.28\", event = 59366262, status = \"10\", survey_type = 'direct', tx_time_limit = 480, invite = \"\", ip_address = \"69.215.148.82\", currency = 'USD', gross_USD = \"30.28\", tax_USD = 0.00, journal_activity_id = 4044659812798558774, eb_tax = 0.00, eb_tax_USD = 0.00, cart_uuid = \"160b450e7df511e9810e0a0c06de92f8\", changed = '2019-05-24 00:26:17' where id = ?",
            "update Orders set created = ? gross = ? payment_type = ? mg_fee = ? fee_collected = ? event = ? status = ? survey_type = ? tx_time_limit = ? invite = ? ip_address = ? currency = ? gross_USD = ? tax_USD = ? journal_activity_id = ? eb_tax = ? eb_tax_USD = ? cart_uuid = ? changed = ? where id = ?",
        ),
        // sql_quantizer_61
        (
            "update Attendees set email = '626837270@qq.com', first_name = \"贺新春送猪福加企鹅１０５４９４８０００领９８綵斟\", last_name = '王子１９８４４２ｃｏｍ体验猪多优惠', journal_activity_id = 4246684839261125564, changed = \"2019-05-24 00:26:22\" where id = 123",
            "update Attendees set email = ? first_name = ? last_name = ? journal_activity_id = ? changed = ? where id = ?",
        ),
        // sql_quantizer_62
        (
            "SELECT\r\n\t                CodiFormacio\r\n\t                ,DataInici\r\n\t                ,DataFi\r\n\t                ,Tipo\r\n\t                ,CodiTecnicFormador\r\n\t                ,p.nombre AS TutorNombre\r\n\t                ,p.mail AS TutorMail\r\n\t                ,Sessions.Direccio\r\n\t                ,Sessions.NomEmpresa\r\n\t                ,Sessions.Telefon\r\n                FROM\r\n                ----------------------------\r\n                (SELECT\r\n\t                CodiFormacio\r\n\t                ,case\r\n\t                   when ModalitatSessio = '1' then 'Presencial'--Teoria\r\n\t                   when ModalitatSessio = '2' then 'Presencial'--Practica\r\n\t                   when ModalitatSessio = '3' then 'Online'--Tutoria\r\n                       when ModalitatSessio = '4' then 'Presencial'--Examen\r\n\t                   ELSE 'Presencial'\r\n\t                end as Tipo\r\n\t                ,ModalitatSessio\r\n\t                ,DataInici\r\n\t                ,DataFi\r\n                     ,NomEmpresa\r\n\t                ,Telefon\r\n\t                ,CodiTecnicFormador\r\n\t                ,CASE\r\n\t                   WHEn EsAltres = 1 then FormacioLlocImparticioDescripcio\r\n\t                   else Adreca + ' - ' + CodiPostal + ' ' + Poblacio\r\n\t                end as Direccio\r\n\t\r\n                FROM Consultas.dbo.View_AsActiva__FormacioSessions_InfoLlocImparticio) AS Sessions\r\n                ----------------------------------------\r\n                LEFT JOIN Consultas.dbo.View_AsActiva_Operari AS o\r\n\t                ON o.CodiOperari = Sessions.CodiTecnicFormador\r\n                LEFT JOIN MainAPP.dbo.persona AS p\r\n\t                ON 'preven\\' + o.codioperari = p.codi\r\n                WHERE Sessions.CodiFormacio = 'F00000017898'",
            "SELECT CodiFormacio, DataInici, DataFi, Tipo, CodiTecnicFormador, p.nombre, p.mail, Sessions.Direccio, Sessions.NomEmpresa, Sessions.Telefon FROM ( SELECT CodiFormacio, case when ModalitatSessio = ? then ? when ModalitatSessio = ? then ? when ModalitatSessio = ? then ? when ModalitatSessio = ? then ? ELSE ? end, ModalitatSessio, DataInici, DataFi, NomEmpresa, Telefon, CodiTecnicFormador, CASE WHEn EsAltres = ? then FormacioLlocImparticioDescripcio else Adreca + ? + CodiPostal + ? + Poblacio end FROM Consultas.dbo.View_AsActiva__FormacioSessions_InfoLlocImparticio ) LEFT JOIN Consultas.dbo.View_AsActiva_Operari ON o.CodiOperari = Sessions.CodiTecnicFormador LEFT JOIN MainAPP.dbo.persona ON ? + o.codioperari = p.codi WHERE Sessions.CodiFormacio = ?",
        ),
        // sql_quantizer_63
        (
            "SELECT * FROM foo LEFT JOIN bar ON 'backslash\\' = foo.b WHERE foo.name = 'String'",
            "SELECT * FROM foo LEFT JOIN bar ON ? = foo.b WHERE foo.name = ?",
        ),
        // sql_quantizer_64
        (
            "SELECT * FROM foo LEFT JOIN bar ON 'backslash\\' = foo.b LEFT JOIN bar2 ON 'backslash2\\' = foo.b2 WHERE foo.name = 'String'",
            "SELECT * FROM foo LEFT JOIN bar ON ? = foo.b LEFT JOIN bar2 ON ? = foo.b2 WHERE foo.name = ?",
        ),
        // sql_quantizer_65
        (
            "SELECT * FROM foo LEFT JOIN bar ON 'embedded ''quote'' in string' = foo.b WHERE foo.name = 'String'",
            "SELECT * FROM foo LEFT JOIN bar ON ? = foo.b WHERE foo.name = ?",
        ),
        // sql_quantizer_66
        (
            "SELECT * FROM foo LEFT JOIN bar ON 'embedded \\'quote\\' in string' = foo.b WHERE foo.name = 'String'",
            "SELECT * FROM foo LEFT JOIN bar ON ? = foo.b WHERE foo.name = ?",
        ),
        // sql_quantizer_67
        (
            "SELECT org_id,metric_key,metric_type,interval FROM metrics_metadata WHERE org_id = ? AND metric_key = ANY(ARRAY[?,?,?,?,?])",
            "SELECT org_id, metric_key, metric_type, interval FROM metrics_metadata WHERE org_id = ? AND metric_key = ANY ( ARRAY [ ? ] )",
        ),
        // sql_quantizer_68
        (
            "SELECT wp_woocommerce_order_items.order_id As No_Commande\n\t\t\tFROM  wp_woocommerce_order_items\n\t\t\tLEFT JOIN\n\t\t\t\t(\n\t\t\t\t\tSELECT meta_value As Prenom\n\t\t\t\t\tFROM wp_postmeta\n\t\t\t\t\tWHERE meta_key = '_shipping_first_name'\n\t\t\t\t) AS a\n\t\t\tON wp_woocommerce_order_items.order_id = a.post_id\n\t\t\tWHERE  wp_woocommerce_order_items.order_id =2198",
            "SELECT wp_woocommerce_order_items.order_id FROM wp_woocommerce_order_items LEFT JOIN ( SELECT meta_value FROM wp_postmeta WHERE meta_key = ? ) ON wp_woocommerce_order_items.order_id = a.post_id WHERE wp_woocommerce_order_items.order_id = ?",
        ),
        // sql_quantizer_69
        (
            "SELECT a :: VARCHAR(255) FROM foo WHERE foo.name = 'String'",
            "SELECT a :: VARCHAR ( ? ) FROM foo WHERE foo.name = ?",
        ),
        // sql_quantizer_70
        (
            "SELECT MIN(`scoped_49a39c4cc9ae4fdda07bcf49e99f8224`.`scoped_8720d2c0e0824ec2910ab9479085839c`) AS `MIN_BECR_DATE_CREATED` FROM (SELECT `49a39c4cc9ae4fdda07bcf49e99f8224`.`submittedOn` AS `scoped_8720d2c0e0824ec2910ab9479085839c`, `49a39c4cc9ae4fdda07bcf49e99f8224`.`domain` AS `scoped_847e4dcfa1c54d72aad6dbeb231c46de`, `49a39c4cc9ae4fdda07bcf49e99f8224`.`eventConsumer` AS `scoped_7b2f7b8da15646d1b75aa03901460eb2`, `49a39c4cc9ae4fdda07bcf49e99f8224`.`eventType` AS `scoped_77a1b9308b384a9391b69d24335ba058` FROM (`SorDesignTime`.`businessEventConsumerRegistry_947a74dad4b64be9847d67f466d26f5e` AS `49a39c4cc9ae4fdda07bcf49e99f8224`) WHERE (`49a39c4cc9ae4fdda07bcf49e99f8224`.`systemData.ClientID`) = ('35c1ccc0-a83c-4812-a189-895e9d4dd223')) AS `scoped_49a39c4cc9ae4fdda07bcf49e99f8224` WHERE ((`scoped_49a39c4cc9ae4fdda07bcf49e99f8224`.`scoped_847e4dcfa1c54d72aad6dbeb231c46de`) = ('Benefits') AND ((`scoped_49a39c4cc9ae4fdda07bcf49e99f8224`.`scoped_7b2f7b8da15646d1b75aa03901460eb2`) = ('benefits') AND (`scoped_49a39c4cc9ae4fdda07bcf49e99f8224`.`scoped_77a1b9308b384a9391b69d24335ba058`) = ('DMXSync'))); ",
            "SELECT MIN ( scoped_49a39c4cc9ae4fdda07bcf49e99f8224 . scoped_8720d2c0e0824ec2910ab9479085839c ) FROM ( SELECT 49a39c4cc9ae4fdda07bcf49e99f8224 . submittedOn, 49a39c4cc9ae4fdda07bcf49e99f8224 . domain, 49a39c4cc9ae4fdda07bcf49e99f8224 . eventConsumer, 49a39c4cc9ae4fdda07bcf49e99f8224 . eventType FROM ( SorDesignTime . businessEventConsumerRegistry_947a74dad4b64be9847d67f466d26f5e ) WHERE ( 49a39c4cc9ae4fdda07bcf49e99f8224 . systemData.ClientID ) = ( ? ) ) WHERE ( ( scoped_49a39c4cc9ae4fdda07bcf49e99f8224 . scoped_847e4dcfa1c54d72aad6dbeb231c46de ) = ( ? ) AND ( ( scoped_49a39c4cc9ae4fdda07bcf49e99f8224 . scoped_7b2f7b8da15646d1b75aa03901460eb2 ) = ( ? ) AND ( scoped_49a39c4cc9ae4fdda07bcf49e99f8224 . scoped_77a1b9308b384a9391b69d24335ba058 ) = ( ? ) ) )",
        ),
        // sql_quantizer_71
        (
            "{call px_cu_se_security_pg.sps_get_my_accounts_count(?, ?, ?, ?)}",
            "{ call px_cu_se_security_pg.sps_get_my_accounts_count ( ? ) }",
        ),
        // sql_quantizer_72
        (
            "{call px_cu_se_security_pg.sps_get_my_accounts_count(1, 2, 'one', 'two')};",
            "{ call px_cu_se_security_pg.sps_get_my_accounts_count ( ? ) }",
        ),
        // sql_quantizer_73
        (
            "{call curly_fun('{{', '}}', '}', '}')};",
            "{ call curly_fun ( ? ) }",
        ),
        // sql_quantizer_74
        (
            "SELECT id, name FROM emp WHERE name LIKE {fn UCASE('Smith')}",
            "SELECT id, name FROM emp WHERE name LIKE ?",
        ),
        // sql_quantizer_75
        (
            "select users.custom #- '{a,b}' from users",
            "select users.custom",
        ),
        // sql_quantizer_76
        (
            "select users.custom #> '{a,b}' from users",
            "select users.custom",
        ),
        // sql_quantizer_77
        (
            "select users.custom #>> '{a,b}' from users",
            "select users.custom",
        ),
        // sql_quantizer_78
        (
            "SELECT a FROM foo WHERE value<@name",
            "SELECT a FROM foo WHERE value < @name",
        ),
        // sql_quantizer_79
        ("SELECT @@foo", "SELECT @@foo"),
        // sql_quantizer_80
        (
            "DROP TABLE IF EXISTS django_site;\nDROP TABLE IF EXISTS knowledgebase_article;\n\nCREATE TABLE django_site (\n    id integer PRIMARY KEY,\n    domain character varying(100) NOT NULL,\n    name character varying(50) NOT NULL,\n    uuid uuid NOT NULL,\n    disabled boolean DEFAULT false NOT NULL\n);\n\nCREATE TABLE knowledgebase_article (\n    id integer PRIMARY KEY,\n    title character varying(255) NOT NULL,\n    site_id integer NOT NULL,\n    CONSTRAINT knowledgebase_article_site_id_fkey FOREIGN KEY (site_id) REFERENCES django_site(id)\n);\n\nINSERT INTO django_site(id, domain, name, uuid, disabled) VALUES (1, 'foo.domain', 'Foo', 'cb4776c1-edf3-4041-96a8-e152f5ae0f91', false);\nINSERT INTO knowledgebase_article(id, title, site_id) VALUES(1, 'title', 1);",
            "DROP TABLE IF EXISTS django_site DROP TABLE IF EXISTS knowledgebase_article CREATE TABLE django_site ( id integer PRIMARY KEY, domain character varying ( ? ) NOT ? name character varying ( ? ) NOT ? uuid uuid NOT ? disabled boolean DEFAULT ? NOT ? ) CREATE TABLE knowledgebase_article ( id integer PRIMARY KEY, title character varying ( ? ) NOT ? site_id integer NOT ? CONSTRAINT knowledgebase_article_site_id_fkey FOREIGN KEY ( site_id ) REFERENCES django_site ( id ) ) INSERT INTO django_site ( id, domain, name, uuid, disabled ) VALUES ( ? ) INSERT INTO knowledgebase_article ( id, title, site_id ) VALUES ( ? )",
        ),
        // sql_quantizer_81
        (
            "\nSELECT set_config('foo.bar', (SELECT foo.bar FROM sometable WHERE sometable.uuid = %(some_id)s)::text, FALSE);\nSELECT\n    othertable.id,\n    othertable.title\nFROM othertable\nINNER JOIN sometable ON sometable.id = othertable.site_id\nWHERE\n    sometable.uuid = %(some_id)s\nLIMIT 1\n;",
            "SELECT set_config ( ? ( SELECT foo.bar FROM sometable WHERE sometable.uuid = ? ) :: text, ? ) SELECT othertable.id, othertable.title FROM othertable INNER JOIN sometable ON sometable.id = othertable.site_id WHERE sometable.uuid = ? LIMIT ?",
        ),
        // sql_quantizer_82
        (
            "CREATE OR REPLACE FUNCTION pg_temp.sequelize_upsert(OUT created boolean, OUT primary_key text) AS $func$ BEGIN INSERT INTO \"school\" (\"id\",\"organization_id\",\"name\",\"created_at\",\"updated_at\") VALUES ('dc4e9444-d7c9-40a9-bcef-68e4cc594e61','ec647f56-f27a-49a1-84af-021ad0a19f21','Test','2021-03-31 16:30:43.915 +00:00','2021-03-31 16:30:43.915 +00:00'); created := true; EXCEPTION WHEN unique_violation THEN UPDATE \"school\" SET \"id\"='dc4e9444-d7c9-40a9-bcef-68e4cc594e61',\"organization_id\"='ec647f56-f27a-49a1-84af-021ad0a19f21',\"name\"='Test',\"updated_at\"='2021-03-31 16:30:43.915 +00:00' WHERE (\"id\" = 'dc4e9444-d7c9-40a9-bcef-68e4cc594e61'); created := false; END; $func$ LANGUAGE plpgsql; SELECT * FROM pg_temp.sequelize_upsert();",
            "CREATE OR REPLACE FUNCTION pg_temp.sequelize_upsert ( OUT created boolean, OUT primary_key text ) LANGUAGE plpgsql SELECT * FROM pg_temp.sequelize_upsert ( )",
        ),
        // sql_quantizer_83
        (
            "INSERT INTO table (field1, field2) VALUES (1, $$someone's string123$with other things$$)",
            "INSERT INTO table ( field1, field2 ) VALUES ( ? )",
        ),
        // sql_quantizer_84
        (
            "INSERT INTO table (field1) VALUES ($some tag$this text confuses$some other text$some ta not quite$some tag$)",
            "INSERT INTO table ( field1 ) VALUES ( ? )",
        ),
        // sql_quantizer_85
        (
            "INSERT INTO table (field1) VALUES ($tag$random \\wqejks \"sadads' text$tag$)",
            "INSERT INTO table ( field1 ) VALUES ( ? )",
        ),
        // sql_quantizer_86
        (
            "SELECT nspname FROM pg_class where nspname !~ '.*toIgnore.*'",
            "SELECT nspname FROM pg_class where nspname !~ ?",
        ),
        // sql_quantizer_87
        (
            "SELECT nspname FROM pg_class where nspname !~* '.*toIgnoreInsensitive.*'",
            "SELECT nspname FROM pg_class where nspname !~* ?",
        ),
        // sql_quantizer_88
        (
            "SELECT nspname FROM pg_class where nspname ~ '.*matching.*'",
            "SELECT nspname FROM pg_class where nspname ~ ?",
        ),
        // sql_quantizer_89
        (
            "SELECT nspname FROM pg_class where nspname ~* '.*matchingInsensitive.*'",
            "SELECT nspname FROM pg_class where nspname ~* ?",
        ),
        // sql_quantizer_90
        (
            "SELECT * FROM dbo.Items WHERE id = 1 or /*!obfuscation*/ 1 = 1",
            "SELECT * FROM dbo.Items WHERE id = ? or ? = ?",
        ),
        // sql_quantizer_91
        (
            "SELECT * FROM Items WHERE id = -1 OR id = -01 OR id = -108 OR id = -.018 OR id = -.08 OR id = -908129",
            "SELECT * FROM Items WHERE id = ? OR id = ? OR id = ? OR id = ? OR id = ? OR id = ?",
        ),
        // sql_quantizer_92
        ("USING $09 SELECT", "USING ? SELECT"),
        // sql_quantizer_93
        ("USING - SELECT", "USING - SELECT"),
        // sql_cassandra_0
        (
            "select key, status, modified from org_check_run where org_id = %s and check in (%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s)",
            "select key, status, modified from org_check_run where org_id = ? and check in ( ? )",
        ),
        // sql_cassandra_1
        (
            "select key, status, modified from org_check_run where org_id = %s and check in (%s, %s, %s)",
            "select key, status, modified from org_check_run where org_id = ? and check in ( ? )",
        ),
        // sql_cassandra_2
        (
            "select key, status, modified from org_check_run where org_id = %s and check in (%s , %s , %s )",
            "select key, status, modified from org_check_run where org_id = ? and check in ( ? )",
        ),
        // sql_cassandra_3
        (
            "select key, status, modified from org_check_run where org_id = %s and check = %s",
            "select key, status, modified from org_check_run where org_id = ? and check = ?",
        ),
        // sql_cassandra_4
        (
            "SELECT timestamp, processes FROM process_snapshot.minutely WHERE org_id = ? AND host = ? AND timestamp >= ? AND timestamp <= ?",
            "SELECT timestamp, processes FROM process_snapshot.minutely WHERE org_id = ? AND host = ? AND timestamp >= ? AND timestamp <= ?",
        ),
        // sql_cassandra_5
        (
            "SELECT count(*) AS totcount FROM (SELECT \"c1\", \"c2\",\"c3\",\"c4\",\"c5\",\"c6\",\"c7\",\"c8\", \"c9\", \"c10\",\"c11\",\"c12\",\"c13\",\"c14\", \"c15\",\"c16\",\"c17\",\"c18\", \"c19\",\"c20\",\"c21\",\"c22\",\"c23\", \"c24\",\"c25\",\"c26\", \"c27\" FROM (SELECT bar.y AS \"c2\", foo.x AS \"c3\", foo.z AS \"c4\", DECODE(foo.a, NULL,NULL, foo.a ||?|| foo.b) AS \"c5\" , foo.c AS \"c6\", bar.d AS \"c1\", bar.e AS \"c7\", bar.f AS \"c8\", bar.g AS \"c9\", TO_DATE(TO_CHAR(TO_DATE(bar.h,?),?),?) AS \"c10\", TO_DATE(TO_CHAR(TO_DATE(bar.i,?),?),?) AS \"c11\", CASE WHEN DECODE(bar.j, NULL, TRUNC(SYSDATE) - TRUNC(TO_DATE(bar.h,?))) > ? THEN ? WHEN DECODE(bar.j, NULL, TRUNC(SYSDATE) - TRUNC(TO_DATE(bar.h,?))) > ? THEN ? WHEN DECODE(bar.j, NULL, TRUNC(SYSDATE) - TRUNC(TO_DATE(bar.h,?))) > ? THEN ? WHEN DECODE(bar.j, NULL, TRUNC(SYSDATE) - TRUNC(TO_DATE(bar.h,?))) > ? THEN ? WHEN DECODE(bar.j, NULL, TRUNC(SYSDATE) - TRUNC(TO_DATE(bar.h,?))) > ? THEN ? WHEN DECODE(bar.j, NULL, TRUNC(SYSDATE) - TRUNC(TO_DATE(bar.h,?))) > ? THEN ? ELSE NULL END AS \"c12\", DECODE(bar.j, NULL, TRUNC(SYSDATE) - TRUNC(TO_DATE(bar.h,?)),NULL) as \"c13\", bar.k AS \"c14\", bar.l ||?||bar.m AS \"c15\", DECODE(bar.n, NULL, NULL,bar.n ||?||bar.o) AS \"c16\", bar.p AS \"c17\", bar.q AS \"c18\", bar.r AS \"c19\", bar.s AS \"c20\", qux.a AS \"c21\", TO_CHAR(TO_DATE(qux.b,?),?) AS \"c22\", DECODE(qux.l,NULL,NULL, qux.l ||?||qux.m) AS \"c23\", bar.a AS \"c24\", TO_CHAR(TO_DATE(bar.j,?),?) AS \"c25\", DECODE(bar.c , ?,?,?, ?, bar.c ) AS \"c26\", bar.y AS y, bar.d, bar.d AS \"c27\" FROM blort.bar , ( SELECT * FROM (SELECT a,a,l,m,b,c, RANK() OVER (PARTITION BY c ORDER BY b DESC) RNK FROM blort.d WHERE y IN (:p)) WHERE RNK = ?) qux, blort.foo WHERE bar.c = qux.c(+) AND bar.x = foo.x AND bar.y IN (:p) and bar.x IN (:x)) )\nSELECT count(*) AS totcount FROM (SELECT \"c1\", \"c2\",\"c3\",\"c4\",\"c5\",\"c6\",\"c7\",\"c8\", \"c9\", \"c10\",\"c11\",\"c12\",\"c13\",\"c14\", \"c15\",\"c16\",\"c17\",\"c18\", \"c19\",\"c20\",\"c21\",\"c22\",\"c23\", \"c24\",\"c25\",\"c26\", \"c27\" FROM (SELECT bar.y AS \"c2\", foo.x AS \"c3\", foo.z AS \"c4\", DECODE(foo.a, NULL,NULL, foo.a ||?|| foo.b) AS \"c5\" , foo.c AS \"c6\", bar.d AS \"c1\", bar.e AS \"c7\", bar.f AS \"c8\", bar.g AS \"c9\", TO_DATE(TO_CHAR(TO_DATE(bar.h,?),?),?) AS \"c10\", TO_DATE(TO_CHAR(TO_DATE(bar.i,?),?),?) AS \"c11\", CASE WHEN DECODE(bar.j, NULL, TRUNC(SYSDATE) - TRUNC(TO_DATE(bar.h,?))) > ? THEN ? WHEN DECODE(bar.j, NULL, TRUNC(SYSDATE) - TRUNC(TO_DATE(bar.h,?))) > ? THEN ? WHEN DECODE(bar.j, NULL, TRUNC(SYSDATE) - TRUNC(TO_DATE(bar.h,?))) > ? THEN ? WHEN DECODE(bar.j, NULL, TRUNC(SYSDATE) - TRUNC(TO_DATE(bar.h,?))) > ? THEN ? WHEN DECODE(bar.j, NULL, TRUNC(SYSDATE) - TRUNC(TO_DATE(bar.h,?))) > ? THEN ? WHEN DECODE(bar.j, NULL, TRUNC(SYSDATE) - TRUNC(TO_DATE(bar.h,?))) > ? THEN ? ELSE NULL END AS \"c12\", DECODE(bar.j, NULL, TRUNC(SYSDATE) - TRUNC(TO_DATE(bar.h,?)),NULL) as \"c13\", bar.k AS \"c14\", bar.l ||?||bar.m AS \"c15\", DECODE(bar.n, NULL, NULL,bar.n ||?||bar.o) AS \"c16\", bar.p AS \"c17\", bar.q AS \"c18\", bar.r AS \"c19\", bar.s AS \"c20\", qux.a AS \"c21\", TO_CHAR(TO_DATE(qux.b,?),?) AS \"c22\", DECODE(qux.l,NULL,NULL, qux.l ||?||qux.m) AS \"c23\", bar.a AS \"c24\", TO_CHAR(TO_DATE(bar.j,?),?) AS \"c25\", DECODE(bar.c , ?,?,?, ?, bar.c ) AS \"c26\", bar.y AS y, bar.d, bar.d AS \"c27\" FROM blort.bar , ( SELECT * FROM (SELECT a,a,l,m,b,c, RANK() OVER (PARTITION BY c ORDER BY b DESC) RNK FROM blort.d WHERE y IN (:p)) WHERE RNK = ?) qux, blort.foo WHERE bar.c = qux.c(+) AND bar.x = foo.x AND bar.y IN (:p) and bar.x IN (:x)) )",
            "SELECT count ( * ) FROM ( SELECT c1, c2, c3, c4, c5, c6, c7, c8, c9, c10, c11, c12, c13, c14, c15, c16, c17, c18, c19, c20, c21, c22, c23, c24, c25, c26, c27 FROM ( SELECT bar.y, foo.x, foo.z, DECODE ( foo.a, ? foo.a | | ? | | foo.b ), foo.c, bar.d, bar.e, bar.f, bar.g, TO_DATE ( TO_CHAR ( TO_DATE ( bar.h, ? ) ) ), TO_DATE ( TO_CHAR ( TO_DATE ( bar.i, ? ) ) ), CASE WHEN DECODE ( bar.j, ? TRUNC ( SYSDATE ) - TRUNC ( TO_DATE ( bar.h, ? ) ) ) > ? THEN ? WHEN DECODE ( bar.j, ? TRUNC ( SYSDATE ) - TRUNC ( TO_DATE ( bar.h, ? ) ) ) > ? THEN ? WHEN DECODE ( bar.j, ? TRUNC ( SYSDATE ) - TRUNC ( TO_DATE ( bar.h, ? ) ) ) > ? THEN ? WHEN DECODE ( bar.j, ? TRUNC ( SYSDATE ) - TRUNC ( TO_DATE ( bar.h, ? ) ) ) > ? THEN ? WHEN DECODE ( bar.j, ? TRUNC ( SYSDATE ) - TRUNC ( TO_DATE ( bar.h, ? ) ) ) > ? THEN ? WHEN DECODE ( bar.j, ? TRUNC ( SYSDATE ) - TRUNC ( TO_DATE ( bar.h, ? ) ) ) > ? THEN ? ELSE ? END, DECODE ( bar.j, ? TRUNC ( SYSDATE ) - TRUNC ( TO_DATE ( bar.h, ? ) ) ), bar.k, bar.l | | ? | | bar.m, DECODE ( bar.n, ? bar.n | | ? | | bar.o ), bar.p, bar.q, bar.r, bar.s, qux.a, TO_CHAR ( TO_DATE ( qux.b, ? ) ), DECODE ( qux.l, ? qux.l | | ? | | qux.m ), bar.a, TO_CHAR ( TO_DATE ( bar.j, ? ) ), DECODE ( bar.c, ? bar.c ), bar.y, bar.d, bar.d FROM blort.bar, ( SELECT * FROM ( SELECT a, a, l, m, b, c, RANK ( ) OVER ( PARTITION BY c ORDER BY b DESC ) RNK FROM blort.d WHERE y IN ( :p ) ) WHERE RNK = ? ) qux, blort.foo WHERE bar.c = qux.c ( + ) AND bar.x = foo.x AND bar.y IN ( :p ) and bar.x IN ( :x ) ) ) SELECT count ( * ) FROM ( SELECT c1, c2, c3, c4, c5, c6, c7, c8, c9, c10, c11, c12, c13, c14, c15, c16, c17, c18, c19, c20, c21, c22, c23, c24, c25, c26, c27 FROM ( SELECT bar.y, foo.x, foo.z, DECODE ( foo.a, ? foo.a | | ? | | foo.b ), foo.c, bar.d, bar.e, bar.f, bar.g, TO_DATE ( TO_CHAR ( TO_DATE ( bar.h, ? ) ) ), TO_DATE ( TO_CHAR ( TO_DATE ( bar.i, ? ) ) ), CASE WHEN DECODE ( bar.j, ? TRUNC ( SYSDATE ) - TRUNC ( TO_DATE ( bar.h, ? ) ) ) > ? THEN ? WHEN DECODE ( bar.j, ? TRUNC ( SYSDATE ) - TRUNC ( TO_DATE ( bar.h, ? ) ) ) > ? THEN ? WHEN DECODE ( bar.j, ? TRUNC ( SYSDATE ) - TRUNC ( TO_DATE ( bar.h, ? ) ) ) > ? THEN ? WHEN DECODE ( bar.j, ? TRUNC ( SYSDATE ) - TRUNC ( TO_DATE ( bar.h, ? ) ) ) > ? THEN ? WHEN DECODE ( bar.j, ? TRUNC ( SYSDATE ) - TRUNC ( TO_DATE ( bar.h, ? ) ) ) > ? THEN ? WHEN DECODE ( bar.j, ? TRUNC ( SYSDATE ) - TRUNC ( TO_DATE ( bar.h, ? ) ) ) > ? THEN ? ELSE ? END, DECODE ( bar.j, ? TRUNC ( SYSDATE ) - TRUNC ( TO_DATE ( bar.h, ? ) ) ), bar.k, bar.l | | ? | | bar.m, DECODE ( bar.n, ? bar.n | | ? | | bar.o ), bar.p, bar.q, bar.r, bar.s, qux.a, TO_CHAR ( TO_DATE ( qux.b, ? ) ), DECODE ( qux.l, ? qux.l | | ? | | qux.m ), bar.a, TO_CHAR ( TO_DATE ( bar.j, ? ) ), DECODE ( bar.c, ? bar.c ), bar.y, bar.d, bar.d FROM blort.bar, ( SELECT * FROM ( SELECT a, a, l, m, b, c, RANK ( ) OVER ( PARTITION BY c ORDER BY b DESC ) RNK FROM blort.d WHERE y IN ( :p ) ) WHERE RNK = ? ) qux, blort.foo WHERE bar.c = qux.c ( + ) AND bar.x = foo.x AND bar.y IN ( :p ) and bar.x IN ( :x ) ) )",
        ),
        // sql_parse_number_1234
        ("1234", "?"),
        // sql_parse_number_-1234
        ("-1234", "?"),
        // sql_parse_number_1234e12
        ("1234e12", "?"),
        // sql_parse_number_0xfa
        ("0xfa", "?"),
        // sql_parse_number_01234567
        ("01234567", "?"),
        // sql_parse_number_09
        ("09", "?"),
        // sql_parse_number_-01234567
        ("-01234567", "?"),
        // sql_parse_number_-012345678
        ("-012345678", "?"),
    ];

    #[cfg_attr(miri, ignore)] // large fixture suite, prohibitively slow under Miri
    #[test]
    fn test_sql_obfuscation_suite() {
        let mut errors = String::new();
        for (i, (input, expected)) in SUITE_CASES.iter().enumerate() {
            let got = obfuscate_sql_string(input);
            if got.as_deref() != Ok(*expected) {
                let _ = write!(
                    errors,
                    "case {i} ({input:?}):\n  expected {expected:?}\n  got      {got:?}\n"
                );
            }
        }
        assert!(errors.is_empty(), "{errors}");
    }

    // {'keep_sql_alias': True}
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    #[allow(deprecated)]
    fn test_suite_keep_sql_alias() {
        let config = SqlConfig {
            keep_sql_alias: true,
            ..Default::default()
        };
        let cases: &[(&str, &str)] = &[
            // sql_keep_alias_on
            (
                "SELECT username AS person FROM users WHERE id=4",
                "SELECT username AS person FROM users WHERE id = ?",
            ),
        ];
        let mut errors = String::new();
        for (i, (input, expected)) in cases.iter().enumerate() {
            let got = obfuscate_sql(input, &config, DbmsKind::Generic);
            if got.as_deref() != Ok(*expected) {
                let _ = write!(
                    errors,
                    "case {i} ({input:?}):\n  expected {expected:?}\n  got      {got:?}\n"
                );
            }
        }
        assert!(errors.is_empty(), "{errors}");
    }

    // {'dollar_quoted_func': True}
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    #[allow(deprecated)]
    fn test_suite_dollar_quoted_func() {
        let config = SqlConfig {
            dollar_quoted_func: true,
            ..Default::default()
        };
        let cases: &[(&str, &str)] = &[
            // sql_dollar_quoted_func_on
            (
                "SELECT $func$INSERT INTO table VALUES ('a', 1, 2)$func$ FROM users",
                "SELECT $func$INSERT INTO table VALUES ( ? )$func$ FROM users",
            ),
        ];
        let mut errors = String::new();
        for (i, (input, expected)) in cases.iter().enumerate() {
            let got = obfuscate_sql(input, &config, DbmsKind::Generic);
            if got.as_deref() != Ok(*expected) {
                let _ = write!(
                    errors,
                    "case {i} ({input:?}):\n  expected {expected:?}\n  got      {got:?}\n"
                );
            }
        }
        assert!(errors.is_empty(), "{errors}");
    }

    // {'keep_sql_alias': True, 'dollar_quoted_func': True}
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    #[allow(deprecated)]
    fn test_suite_keep_sql_alias_dollar_quoted_func() {
        let config = SqlConfig {
            keep_sql_alias: true,
            dollar_quoted_func: true,
            ..Default::default()
        };
        let cases: &[(&str, &str)] = &[
            // sql_dollar_quoted_func_as
            (
                "CREATE OR REPLACE FUNCTION pg_temp.sequelize_upsert(OUT created boolean, OUT primary_key text) AS $func$ BEGIN INSERT INTO \"school\" (\"id\",\"organization_id\",\"name\",\"created_at\",\"updated_at\") VALUES ('dc4e9444-d7c9-40a9-bcef-68e4cc594e61','ec647f56-f27a-49a1-84af-021ad0a19f21','Test','2021-03-31 16:30:43.915 +00:00','2021-03-31 16:30:43.915 +00:00'); created := true; EXCEPTION WHEN unique_violation THEN UPDATE \"school\" SET \"id\"='dc4e9444-d7c9-40a9-bcef-68e4cc594e61',\"organization_id\"='ec647f56-f27a-49a1-84af-021ad0a19f21',\"name\"='Test',\"updated_at\"='2021-03-31 16:30:43.915 +00:00' WHERE (\"id\" = 'dc4e9444-d7c9-40a9-bcef-68e4cc594e61'); created := false; END; $func$ LANGUAGE plpgsql; SELECT * FROM pg_temp.sequelize_upsert();",
                "CREATE OR REPLACE FUNCTION pg_temp.sequelize_upsert ( OUT created boolean, OUT primary_key text ) AS $func$BEGIN INSERT INTO school ( id, organization_id, name, created_at, updated_at ) VALUES ( ? ) created := ? EXCEPTION WHEN unique_violation THEN UPDATE school SET id = ? organization_id = ? name = ? updated_at = ? WHERE ( id = ? ) created := ? END$func$ LANGUAGE plpgsql SELECT * FROM pg_temp.sequelize_upsert ( )",
            ),
        ];
        let mut errors = String::new();
        for (i, (input, expected)) in cases.iter().enumerate() {
            let got = obfuscate_sql(input, &config, DbmsKind::Generic);
            if got.as_deref() != Ok(*expected) {
                let _ = write!(
                    errors,
                    "case {i} ({input:?}):\n  expected {expected:?}\n  got      {got:?}\n"
                );
            }
        }
        assert!(errors.is_empty(), "{errors}");
    }

    // {'replace_digits': True}
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    #[allow(deprecated)]
    #[allow(
        clippy::too_many_lines,
        reason = "large data-driven test table; 2024-style formatting expands the cases across more lines"
    )]
    fn test_suite_replace_digits() {
        let config = SqlConfig {
            replace_digits: true,
            ..Default::default()
        };
        let cases: &[(&str, &str)] = &[
            // sql_metadata_complex_with_replace_digits
            (
                "\n/* Multi-line comment\nwith line breaks */\nWITH sales AS\n(SELECT sf2.*\n\tFROM gosalesdw28391.sls_order_method_dim AS md,\n\t\tgosalesdw1920.sls_product_dim391 AS pd190,\n\t\tgosalesdw3819.emp_employee_dim AS ed,\n\t\tgosalesdw3919.sls_sales_fact3819 AS sf2\n\tWHERE pd190.product_key = sf2.product_key\n\tAND pd190.product_number381 > 10000\n\tAND pd190.base_product_key > 30\n\tAND md.order_method_key = sf2.order_method_key8319\n\tAND md.order_method_code > 5\n\tAND ed.employee_key = sf2.employee_key\n\tAND ed.manager_code1 > 20),\ninventory3118 AS\n(SELECT if.*\n\tFROM gosalesdw1592.go_branch_dim AS bd3221,\n\tgosalesdw.dist_inventory_fact AS if\n\tWHERE if.branch_key = bd3221.branch_key\n\tAND bd3221.branch_code > 20)\nSELECT sales1828.product_key AS PROD_KEY,\nSUM(CAST (inventory3118.quantity_shipped AS BIGINT)) AS INV_SHIPPED3118,\nSUM(CAST (sales1828.quantity AS BIGINT)) AS PROD_QUANTITY,\nRANK() OVER ( ORDER BY SUM(CAST (sales1828.quantity AS BIGINT)) DESC) AS PROD_RANK\nFROM sales1828, inventory3118\nWHERE sales1828.product_key = inventory3118.product_key\nGROUP BY sales1828.product_key",
                "WITH sales SELECT sf?.* FROM gosalesdw?.sls_order_method_dim, gosalesdw?.sls_product_dim?, gosalesdw?.emp_employee_dim, gosalesdw?.sls_sales_fact? WHERE pd?.product_key = sf?.product_key AND pd?.product_number? > ? AND pd?.base_product_key > ? AND md.order_method_key = sf?.order_method_key? AND md.order_method_code > ? AND ed.employee_key = sf?.employee_key AND ed.manager_code? > ? ) inventory? SELECT if.* FROM gosalesdw?.go_branch_dim, gosalesdw.dist_inventory_fact WHERE if.branch_key = bd?.branch_key AND bd?.branch_code > ? ) SELECT sales?.product_key, SUM ( CAST ( inventory?.quantity_shipped ) ), SUM ( CAST ( sales?.quantity ) ), RANK ( ) OVER ( ORDER BY SUM ( CAST ( sales?.quantity ) ) DESC ) FROM sales?, inventory? WHERE sales?.product_key = inventory?.product_key GROUP BY sales?.product_key",
            ),
            // sql_replace_digits_on_0
            (
                "REPLACE INTO sales_2019_07_01 (`itemID`, `date`, `qty`, `price`) VALUES ((SELECT itemID FROM item1001 WHERE `sku` = [sku]), CURDATE(), [qty], 0.00)",
                "REPLACE INTO sales_?_?_? ( itemID, date, qty, price ) VALUES ( ( SELECT itemID FROM item? WHERE sku = [ sku ] ), CURDATE ( ), [ qty ], ? )",
            ),
            // sql_replace_digits_on_1
            (
                "SELECT ddh19.name, ddt.tags FROM dd91219.host ddh19, dd21916.host_tags ddt WHERE ddh19.id = ddt.host_id AND ddh19.org_id = 2 AND ddh19.name = 'datadog'",
                "SELECT ddh?.name, ddt.tags FROM dd?.host ddh?, dd?.host_tags ddt WHERE ddh?.id = ddt.host_id AND ddh?.org_id = ? AND ddh?.name = ?",
            ),
            // sql_replace_digits_on_2
            (
                "SELECT ddu2.name, ddo.id10, ddk.app_key52 FROM dd3120.user ddu2, dd1931.orgs55 ddo, dd53819.keys ddk",
                "SELECT ddu?.name, ddo.id?, ddk.app_key? FROM dd?.user ddu?, dd?.orgs? ddo, dd?.keys ddk",
            ),
            // sql_replace_digits_on_3
            (
                "SELECT daily_values1529.*, LEAST((5040000 - @runtot), value1830) AS value1830,\n(@runtot := @runtot + daily_values1529.value1830) AS total\nFROM (SELECT @runtot:=0) AS n,\ndaily_values1529 WHERE daily_values1529.subject_id = 12345 AND daily_values1592.subject_type = 'Skippity'\nAND (daily_values1529.date BETWEEN '2018-05-09' AND '2018-06-19') HAVING value >= 0 ORDER BY date",
                "SELECT daily_values?.*, LEAST ( ( ? - @runtot ), value? ), ( @runtot := @runtot + daily_values?.value? ) FROM ( SELECT @runtot := ? ), daily_values? WHERE daily_values?.subject_id = ? AND daily_values?.subject_type = ? AND ( daily_values?.date BETWEEN ? AND ? ) HAVING value >= ? ORDER BY date",
            ),
            // sql_replace_digits_on_4
            (
                "WITH\nsales AS\n(SELECT sf2.*\n\tFROM gosalesdw28391.sls_order_method_dim AS md,\n\t\tgosalesdw1920.sls_product_dim391 AS pd190,\n\t\tgosalesdw3819.emp_employee_dim AS ed,\n\t\tgosalesdw3919.sls_sales_fact3819 AS sf2\n\tWHERE pd190.product_key = sf2.product_key\n\tAND pd190.product_number381 > 10000\n\tAND pd190.base_product_key > 30\n\tAND md.order_method_key = sf2.order_method_key8319\n\tAND md.order_method_code > 5\n\tAND ed.employee_key = sf2.employee_key\n\tAND ed.manager_code1 > 20),\ninventory3118 AS\n(SELECT if.*\n\tFROM gosalesdw1592.go_branch_dim AS bd3221,\n\tgosalesdw.dist_inventory_fact AS if\n\tWHERE if.branch_key = bd3221.branch_key\n\tAND bd3221.branch_code > 20)\nSELECT sales1828.product_key AS PROD_KEY,\nSUM(CAST (inventory3118.quantity_shipped AS BIGINT)) AS INV_SHIPPED3118,\nSUM(CAST (sales1828.quantity AS BIGINT)) AS PROD_QUANTITY,\nRANK() OVER ( ORDER BY SUM(CAST (sales1828.quantity AS BIGINT)) DESC) AS PROD_RANK\nFROM sales1828, inventory3118\nWHERE sales1828.product_key = inventory3118.product_key\nGROUP BY sales1828.product_key",
                "WITH sales SELECT sf?.* FROM gosalesdw?.sls_order_method_dim, gosalesdw?.sls_product_dim?, gosalesdw?.emp_employee_dim, gosalesdw?.sls_sales_fact? WHERE pd?.product_key = sf?.product_key AND pd?.product_number? > ? AND pd?.base_product_key > ? AND md.order_method_key = sf?.order_method_key? AND md.order_method_code > ? AND ed.employee_key = sf?.employee_key AND ed.manager_code? > ? ) inventory? SELECT if.* FROM gosalesdw?.go_branch_dim, gosalesdw.dist_inventory_fact WHERE if.branch_key = bd?.branch_key AND bd?.branch_code > ? ) SELECT sales?.product_key, SUM ( CAST ( inventory?.quantity_shipped ) ), SUM ( CAST ( sales?.quantity ) ), RANK ( ) OVER ( ORDER BY SUM ( CAST ( sales?.quantity ) ) DESC ) FROM sales?, inventory? WHERE sales?.product_key = inventory?.product_key GROUP BY sales?.product_key",
            ),
            // sql_table_finder_replace_digits_0
            (
                "select * from users where id = 42",
                "select * from users where id = ?",
            ),
            // sql_table_finder_replace_digits_1
            (
                "select * from `backslashes` where id = 42",
                "select * from backslashes where id = ?",
            ),
            // sql_table_finder_replace_digits_2
            (
                "select * from \"double-quotes\" where id = 42",
                "select * from double-quotes where id = ?",
            ),
            // sql_table_finder_replace_digits_3
            (
                "SELECT host, status FROM ec2_status WHERE org_id = 42",
                "SELECT host, status FROM ec?_status WHERE org_id = ?",
            ),
            // sql_table_finder_replace_digits_4
            (
                "SELECT * FROM (SELECT * FROM nested_table)",
                "SELECT * FROM ( SELECT * FROM nested_table )",
            ),
            // sql_table_finder_replace_digits_5
            (
                "   -- get user \n--\n select * \n   from users \n    where\n       id = 214325346    ",
                "select * from users where id = ?",
            ),
            // sql_table_finder_replace_digits_6
            (
                "SELECT articles.* FROM articles WHERE articles.id = 1 LIMIT 1, 20",
                "SELECT articles.* FROM articles WHERE articles.id = ? LIMIT ?",
            ),
            // sql_table_finder_replace_digits_7
            (
                "UPDATE user_dash_pref SET json_prefs = %(json_prefs)s, modified = '2015-08-27 22:10:32.492912' WHERE user_id = %(user_id)s AND url = %(url)s",
                "UPDATE user_dash_pref SET json_prefs = ? modified = ? WHERE user_id = ? AND url = ?",
            ),
            // sql_table_finder_replace_digits_8
            (
                "SELECT DISTINCT host.id AS host_id FROM host JOIN host_alias ON host_alias.host_id = host.id WHERE host.org_id = %(org_id_1)s AND host.name NOT IN (%(name_1)s) AND host.name IN (%(name_2)s, %(name_3)s, %(name_4)s, %(name_5)s)",
                "SELECT DISTINCT host.id FROM host JOIN host_alias ON host_alias.host_id = host.id WHERE host.org_id = ? AND host.name NOT IN ( ? ) AND host.name IN ( ? )",
            ),
            // sql_table_finder_replace_digits_9
            (
                "update Orders set created = \"2019-05-24 00:26:17\", gross = 30.28, payment_type = \"eventbrite\", mg_fee = \"3.28\", fee_collected = \"3.28\", event = 59366262, status = \"10\", survey_type = 'direct', tx_time_limit = 480, invite = \"\", ip_address = \"69.215.148.82\", currency = 'USD', gross_USD = \"30.28\", tax_USD = 0.00, journal_activity_id = 4044659812798558774, eb_tax = 0.00, eb_tax_USD = 0.00, cart_uuid = \"160b450e7df511e9810e0a0c06de92f8\", changed = '2019-05-24 00:26:17' where id = ?",
                "update Orders set created = ? gross = ? payment_type = ? mg_fee = ? fee_collected = ? event = ? status = ? survey_type = ? tx_time_limit = ? invite = ? ip_address = ? currency = ? gross_USD = ? tax_USD = ? journal_activity_id = ? eb_tax = ? eb_tax_USD = ? cart_uuid = ? changed = ? where id = ?",
            ),
            // sql_table_finder_replace_digits_10
            (
                "SELECT * FROM clients WHERE (clients.first_name = 'Andy') LIMIT 1 BEGIN INSERT INTO clients (created_at, first_name, locked, orders_count, updated_at) VALUES ('2011-08-30 05:22:57', 'Andy', 1, NULL, '2011-08-30 05:22:57') COMMIT",
                "SELECT * FROM clients WHERE ( clients.first_name = ? ) LIMIT ? BEGIN INSERT INTO clients ( created_at, first_name, locked, orders_count, updated_at ) VALUES ( ? ) COMMIT",
            ),
            // sql_table_finder_replace_digits_11
            (
                "DELETE FROM table WHERE table.a=1",
                "DELETE FROM table WHERE table.a = ?",
            ),
            // sql_table_finder_replace_digits_12
            (
                "SELECT wp_woocommerce_order_items.order_id FROM wp_woocommerce_order_items LEFT JOIN ( SELECT meta_value FROM wp_postmeta WHERE meta_key = ? ) ON wp_woocommerce_order_items.order_id = a.post_id WHERE wp_woocommerce_order_items.order_id = ?",
                "SELECT wp_woocommerce_order_items.order_id FROM wp_woocommerce_order_items LEFT JOIN ( SELECT meta_value FROM wp_postmeta WHERE meta_key = ? ) ON wp_woocommerce_order_items.order_id = a.post_id WHERE wp_woocommerce_order_items.order_id = ?",
            ),
            // sql_table_finder_replace_digits_13
            (
                "REPLACE INTO sales_2019_07_01 (`itemID`, `date`, `qty`, `price`) VALUES ((SELECT itemID FROM item1001 WHERE `sku` = [sku]), CURDATE(), [qty], 0.00)",
                "REPLACE INTO sales_?_?_? ( itemID, date, qty, price ) VALUES ( ( SELECT itemID FROM item? WHERE sku = [ sku ] ), CURDATE ( ), [ qty ], ? )",
            ),
            // sql_table_finder_replace_digits_14
            (
                "SELECT name FROM people WHERE person_id = -1",
                "SELECT name FROM people WHERE person_id = ?",
            ),
            // sql_table_finder_replace_digits_15
            (
                "select * from test where !is_good;",
                "select * from test where ! is_good",
            ),
            // sql_table_finder_replace_digits_16
            (
                "select * from test where ! is_good;",
                "select * from test where ! is_good",
            ),
            // sql_table_finder_replace_digits_17
            (
                "select * from test where !45;",
                "select * from test where ! ?",
            ),
            // sql_table_finder_replace_digits_18
            (
                "select * from test where !(select is_good from good_things);",
                "select * from test where ! ( select is_good from good_things )",
            ),
            // sql_table_finder_replace_digits_19
            (
                "select * from test where !'weird_query'",
                "select * from test where ! ?",
            ),
            // sql_table_finder_replace_digits_20
            (
                "select * from test where !\"weird_query\"",
                "select * from test where ! weird_query",
            ),
            // sql_table_finder_replace_digits_21
            (
                "select * from test where !`weird_query`",
                "select * from test where ! weird_query",
            ),
            // sql_table_finder_replace_digits_22
            ("select !- 2", "select ! - ?"),
            // sql_table_finder_replace_digits_23
            ("select !+2", "select ! + ?"),
            // sql_table_finder_replace_digits_24
            (
                "select * from test where !- 2",
                "select * from test where ! - ?",
            ),
            // sql_table_finder_replace_digits_25
            (
                "select count(*) as `count(*)` from test",
                "select count ( * ) from test",
            ),
            // sql_table_finder_replace_digits_26
            (
                "SELECT age as `age}` FROM profile",
                "SELECT age FROM profile",
            ),
            // sql_table_finder_replace_digits_27
            (
                "SELECT age as `age``}` FROM profile",
                "SELECT age FROM profile",
            ),
            // sql_table_finder_replace_digits_28
            (
                "SELECT * from users where user_id =:0_USER",
                "SELECT * from users where user_id = :0_USER",
            ),
        ];
        let mut errors = String::new();
        for (i, (input, expected)) in cases.iter().enumerate() {
            let got = obfuscate_sql(input, &config, DbmsKind::Generic);
            if got.as_deref() != Ok(*expected) {
                let _ = write!(
                    errors,
                    "case {i} ({input:?}):\n  expected {expected:?}\n  got      {got:?}\n"
                );
            }
        }
        assert!(errors.is_empty(), "{errors}");
    }

    // {'keep_sql_alias': True, 'dollar_quoted_func': True, 'keep_null': True, 'keep_boolean': True,
    // 'keep_positional_parameter': True, 'keep_trailing_semicolon': True,
    // 'keep_identifier_quotation': True, 'replace_bind_parameter': True,
    // 'remove_space_between_parentheses': True, 'keep_json_path': True, 'replace_digits': True}
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    #[allow(deprecated)]
    fn test_suite_all_flags() {
        let config = SqlConfig {
            keep_sql_alias: true,
            dollar_quoted_func: true,
            keep_null: true,
            keep_boolean: true,
            keep_positional_parameter: true,
            keep_trailing_semicolon: true,
            keep_identifier_quotation: true,
            replace_bind_parameter: true,
            remove_space_between_parentheses: true,
            keep_json_path: true,
            replace_digits: true,
            ..Default::default()
        };
        let cases: &[(&str, &str)] = &[
            // sql_fuzzing_1230223853
            ("$2", "?"),
            // sql_fuzzing_3056568399
            ("(2", "( ?"),
            // sql_fuzzing_2600047278
            (";ჸ", "ჸ"),
            // sql_fuzzing_1323053175
            (";ჸ", "ჸ"),
            // sql_fuzzing_726138257
            ("@2", "@?"),
            // sql_fuzzing_3590332207
            ("@C", "@C"),
            // sql_fuzzing_572710742
            ("\"\"\"\"", "\""),
            // sql_fuzzing_3189077130
            ("@ჸ2", "@ჸ?"),
            // sql_fuzzing_832034588
            ("\"0\"", "0"),
        ];
        let mut errors = String::new();
        for (i, (input, expected)) in cases.iter().enumerate() {
            let got = obfuscate_sql(input, &config, DbmsKind::Generic);
            if got.as_deref() != Ok(*expected) {
                let _ = write!(
                    errors,
                    "case {i} ({input:?}):\n  expected {expected:?}\n  got      {got:?}\n"
                );
            }
        }
        assert!(errors.is_empty(), "{errors}");
    }

    // {'dbms': 'mssql'}
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    #[allow(deprecated)]
    fn test_suite_mssql() {
        let config = SqlConfig::default();
        let cases: &[(&str, &str)] = &[
            // sql_single_dollar_identifier_merge
            (
                "\n\tMERGE INTO Employees AS target\n\tUSING EmployeeUpdates AS source\n\tON (target.EmployeeID = source.EmployeeID)\n\tWHEN MATCHED THEN\n\t\tUPDATE SET\n\t\t\ttarget.Name = source.Name\n\tWHEN NOT MATCHED BY TARGET THEN\n\t\tINSERT (EmployeeID, Name)\n\t\tVALUES (source.EmployeeID, source.Name)\n\tWHEN NOT MATCHED BY SOURCE THEN\n\t\tDELETE\n\tOUTPUT $action, inserted.*, deleted.*;\n\t",
                "MERGE INTO Employees USING EmployeeUpdates ON ( target.EmployeeID = source.EmployeeID ) WHEN MATCHED THEN UPDATE SET target.Name = source.Name WHEN NOT MATCHED BY TARGET THEN INSERT ( EmployeeID, Name ) VALUES ( source.EmployeeID, source.Name ) WHEN NOT MATCHED BY SOURCE THEN DELETE OUTPUT $action, inserted.*, deleted.*",
            ),
            // sql_dbms_sqlserver_global_temp
            (
                "select * from ##ThisIsAGlobalTempTable where id = 1",
                "select * from ##ThisIsAGlobalTempTable where id = ?",
            ),
            // sql_dbms_sqlserver_temp
            (
                "select * from dbo.#ThisIsATempTable where id = 1",
                "select * from dbo.#ThisIsATempTable where id = ?",
            ),
            // sql_dbms_sqlserver_brackets
            (
                "SELECT * from [db_users] where [id] = @1",
                "SELECT * from db_users where id = @1",
            ),
        ];
        let mut errors = String::new();
        for (i, (input, expected)) in cases.iter().enumerate() {
            let got = obfuscate_sql(input, &config, DbmsKind::Mssql);
            if got.as_deref() != Ok(*expected) {
                let _ = write!(
                    errors,
                    "case {i} ({input:?}):\n  expected {expected:?}\n  got      {got:?}\n"
                );
            }
        }
        assert!(errors.is_empty(), "{errors}");
    }

    // {'dbms': 'postgresql'}
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    #[allow(deprecated)]
    fn test_suite_postgresql() {
        let config = SqlConfig::default();
        let cases: &[(&str, &str)] = &[
            // sql_pg_json_operators_0
            (
                "select users.custom #> '{a,b}' from users",
                "select users.custom #> ? from users",
            ),
            // sql_pg_json_operators_1
            (
                "select users.custom #>> '{a,b}' from users",
                "select users.custom #>> ? from users",
            ),
            // sql_pg_json_operators_2
            (
                "select users.custom #- '{a,b}' from users",
                "select users.custom #- ? from users",
            ),
            // sql_pg_json_operators_3
            (
                "select users.custom -> 'foo' from users",
                "select users.custom -> ? from users",
            ),
            // sql_pg_json_operators_4
            (
                "select users.custom ->> 'foo' from users",
                "select users.custom ->> ? from users",
            ),
            // sql_pg_json_operators_5
            (
                "select * from users where user.custom @> '{a,b}'",
                "select * from users where user.custom @> ?",
            ),
            // sql_pg_json_operators_6
            (
                "SELECT a FROM foo WHERE value<@name",
                "SELECT a FROM foo WHERE value <@ name",
            ),
            // sql_pg_json_operators_7
            (
                "select * from users where user.custom ? 'foo'",
                "select * from users where user.custom ? ?",
            ),
            // sql_pg_json_operators_8
            (
                "select * from users where user.custom ?| array [ '1', '2' ]",
                "select * from users where user.custom ?| array [ ? ]",
            ),
            // sql_pg_json_operators_9
            (
                "select * from users where user.custom ?& array [ '1', '2' ]",
                "select * from users where user.custom ?& array [ ? ]",
            ),
        ];
        let mut errors = String::new();
        for (i, (input, expected)) in cases.iter().enumerate() {
            let got = obfuscate_sql(input, &config, DbmsKind::Postgresql);
            if got.as_deref() != Ok(*expected) {
                let _ = write!(
                    errors,
                    "case {i} ({input:?}):\n  expected {expected:?}\n  got      {got:?}\n"
                );
            }
        }
        assert!(errors.is_empty(), "{errors}");
    }

    // {'mode': 'normalize_only'}
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_suite_normalize_only() {
        let config = SqlConfig {
            obfuscation_mode: SqlObfuscationMode::NormalizeOnly,
            ..Default::default()
        };
        let cases: &[(&str, &str)] = &[
            // sqllexer_norm_simple
            (
                "SELECT * FROM users WHERE id = 1",
                "SELECT * FROM users WHERE id = 1",
            ),
            // sqllexer_norm_dollar_func
            (
                "SELECT $func$INSERT INTO table VALUES ('a', 1, 2)$func$ FROM users",
                "SELECT $func$INSERT INTO table VALUES ( 'a', 1, 2 )$func$ FROM users",
            ),
            // sqllexer_norm_procedure_on
            (
                "CREATE PROCEDURE TestProc AS BEGIN SELECT * FROM users WHERE id = 1 END",
                "CREATE PROCEDURE TestProc AS BEGIN SELECT * FROM users WHERE id = 1 END",
            ),
            // sqllexer_norm_procedure_off
            (
                "CREATE PROCEDURE TestProc AS BEGIN UPDATE users SET name = 'test' WHERE id = 1 END",
                "CREATE PROCEDURE TestProc AS BEGIN UPDATE users SET name = 'test' WHERE id = 1 END",
            ),
            // sqllexer_norm_null_bool_pos
            (
                "SELECT * FROM users WHERE id = 1 AND address = $1 and id = $2 AND deleted IS NULL AND active is TRUE",
                "SELECT * FROM users WHERE id = 1 AND address = $1 and id = $2 AND deleted IS NULL AND active is TRUE",
            ),
            // sqllexer_norm_cte
            (
                "WITH users AS (SELECT * FROM people) SELECT * FROM users",
                "WITH users AS ( SELECT * FROM people ) SELECT * FROM users",
            ),
        ];
        let mut errors = String::new();
        for (i, (input, expected)) in cases.iter().enumerate() {
            let got = obfuscate_sql(input, &config, DbmsKind::Generic);
            if got.as_deref() != Ok(*expected) {
                let _ = write!(
                    errors,
                    "case {i} ({input:?}):\n  expected {expected:?}\n  got      {got:?}\n"
                );
            }
        }
        assert!(errors.is_empty(), "{errors}");
    }

    // {'mode': 'normalize_only', 'keep_sql_alias': True}
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_suite_normalize_only_keep_sql_alias() {
        let config = SqlConfig {
            obfuscation_mode: SqlObfuscationMode::NormalizeOnly,
            keep_sql_alias: true,
            ..Default::default()
        };
        let cases: &[(&str, &str)] = &[
            // sqllexer_norm_comments_alias
            (
                "\n\t\t\t-- comment\n\t\t\t/* comment */\n\t\t\tSELECT id as id, name as n FROM users123 WHERE id in (1,2,3)",
                "SELECT id as id, name as n FROM users123 WHERE id in ( 1, 2, 3 )",
            ),
        ];
        let mut errors = String::new();
        for (i, (input, expected)) in cases.iter().enumerate() {
            let got = obfuscate_sql(input, &config, DbmsKind::Generic);
            if got.as_deref() != Ok(*expected) {
                let _ = write!(
                    errors,
                    "case {i} ({input:?}):\n  expected {expected:?}\n  got      {got:?}\n"
                );
            }
        }
        assert!(errors.is_empty(), "{errors}");
    }

    // {'mode': 'normalize_only', 'remove_space_between_parentheses': True}
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_suite_normalize_only_remove_space_between_parentheses() {
        let config = SqlConfig {
            obfuscation_mode: SqlObfuscationMode::NormalizeOnly,
            remove_space_between_parentheses: true,
            ..Default::default()
        };
        let cases: &[(&str, &str)] = &[
            // sqllexer_norm_remove_space_parens
            (
                "SELECT * FROM users WHERE id = 1 AND (name = 'test' OR name = 'test2')",
                "SELECT * FROM users WHERE id = 1 AND (name = 'test' OR name = 'test2')",
            ),
        ];
        let mut errors = String::new();
        for (i, (input, expected)) in cases.iter().enumerate() {
            let got = obfuscate_sql(input, &config, DbmsKind::Generic);
            if got.as_deref() != Ok(*expected) {
                let _ = write!(
                    errors,
                    "case {i} ({input:?}):\n  expected {expected:?}\n  got      {got:?}\n"
                );
            }
        }
        assert!(errors.is_empty(), "{errors}");
    }

    // {'mode': 'normalize_only', 'keep_trailing_semicolon': True}
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_suite_normalize_only_keep_trailing_semicolon() {
        let config = SqlConfig {
            obfuscation_mode: SqlObfuscationMode::NormalizeOnly,
            keep_trailing_semicolon: true,
            ..Default::default()
        };
        let cases: &[(&str, &str)] = &[
            // sqllexer_norm_keep_trailing_semi
            (
                "SELECT * FROM users WHERE id = 1 AND name = 'test';",
                "SELECT * FROM users WHERE id = 1 AND name = 'test';",
            ),
        ];
        let mut errors = String::new();
        for (i, (input, expected)) in cases.iter().enumerate() {
            let got = obfuscate_sql(input, &config, DbmsKind::Generic);
            if got.as_deref() != Ok(*expected) {
                let _ = write!(
                    errors,
                    "case {i} ({input:?}):\n  expected {expected:?}\n  got      {got:?}\n"
                );
            }
        }
        assert!(errors.is_empty(), "{errors}");
    }

    // {'mode': 'normalize_only', 'keep_identifier_quotation': True}
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_suite_normalize_only_keep_identifier_quotation() {
        let config = SqlConfig {
            obfuscation_mode: SqlObfuscationMode::NormalizeOnly,
            keep_identifier_quotation: true,
            ..Default::default()
        };
        let cases: &[(&str, &str)] = &[
            // sqllexer_norm_keep_ident_quot
            (
                "SELECT * FROM \"users\" WHERE id = 1 AND name = 'test'",
                "SELECT * FROM \"users\" WHERE id = 1 AND name = 'test'",
            ),
        ];
        let mut errors = String::new();
        for (i, (input, expected)) in cases.iter().enumerate() {
            let got = obfuscate_sql(input, &config, DbmsKind::Generic);
            if got.as_deref() != Ok(*expected) {
                let _ = write!(
                    errors,
                    "case {i} ({input:?}):\n  expected {expected:?}\n  got      {got:?}\n"
                );
            }
        }
        assert!(errors.is_empty(), "{errors}");
    }

    // {'mode': 'obfuscate_and_normalize'}
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_suite_obfuscate_and_normalize() {
        let config = SqlConfig {
            obfuscation_mode: SqlObfuscationMode::ObfuscateAndNormalize,
            ..Default::default()
        };
        let cases: &[(&str, &str)] = &[
            // sqllexer_obn_simple
            (
                "SELECT * FROM users WHERE id = 1",
                "SELECT * FROM users WHERE id = ?",
            ),
            // sqllexer_obn_dollar_func_off
            (
                "SELECT $func$INSERT INTO table VALUES ('a', 1, 2)$func$ FROM users",
                "SELECT ? FROM users",
            ),
            // sqllexer_obn_procedure_on
            (
                "CREATE PROCEDURE TestProc AS BEGIN SELECT * FROM users WHERE id = 1 END",
                "CREATE PROCEDURE TestProc AS BEGIN SELECT * FROM users WHERE id = ? END",
            ),
            // sqllexer_obn_procedure_off
            (
                "CREATE PROCEDURE TestProc AS BEGIN UPDATE users SET name = 'test' WHERE id = 1 END",
                "CREATE PROCEDURE TestProc AS BEGIN UPDATE users SET name = ? WHERE id = ? END",
            ),
            // sqllexer_obn_null_bool_pos_param
            (
                "SELECT * FROM users WHERE id = 1 AND address = $1 and id = $2 AND deleted IS NULL AND active is TRUE",
                "SELECT * FROM users WHERE id = ? AND address = ? and id = ? AND deleted IS ? AND active is ?",
            ),
            // sqllexer_obn_create_table
            (
                "CREATE TABLE IF NOT EXISTS users (id INT, name VARCHAR(255))",
                "CREATE TABLE IF NOT EXISTS users ( id INT, name VARCHAR ( ? ) )",
            ),
            // sqllexer_obn_replace_bind_off
            (
                "SELECT * FROM users WHERE id = @P1 AND name = @P2",
                "SELECT * FROM users WHERE id = @P1 AND name = @P2",
            ),
            // sqllexer_obn_pg_only
            (
                "SELECT * FROM ONLY users WHERE id = 1",
                "SELECT * FROM ONLY users WHERE id = ?",
            ),
            // sqllexer_obn_cte
            (
                "WITH users AS (SELECT * FROM people) SELECT * FROM users where id = 1",
                "WITH users AS ( SELECT * FROM people ) SELECT * FROM users where id = ?",
            ),
            // sqllexer_obn_json_path_off
            (
                "SELECT * FROM users WHERE id = 1 AND name->'first' = 'test'",
                "SELECT * FROM users WHERE id = ? AND name -> ? = ?",
            ),
        ];
        let mut errors = String::new();
        for (i, (input, expected)) in cases.iter().enumerate() {
            let got = obfuscate_sql(input, &config, DbmsKind::Generic);
            if got.as_deref() != Ok(*expected) {
                let _ = write!(
                    errors,
                    "case {i} ({input:?}):\n  expected {expected:?}\n  got      {got:?}\n"
                );
            }
        }
        assert!(errors.is_empty(), "{errors}");
    }

    // {'mode': 'obfuscate_and_normalize', 'replace_digits': True}
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_suite_obfuscate_and_normalize_replace_digits() {
        let config = SqlConfig {
            obfuscation_mode: SqlObfuscationMode::ObfuscateAndNormalize,
            replace_digits: true,
            ..Default::default()
        };
        let cases: &[(&str, &str)] = &[
            // sqllexer_obn_replace_digits
            (
                "SELECT * FROM users123 WHERE id = 1",
                "SELECT * FROM users? WHERE id = ?",
            ),
        ];
        let mut errors = String::new();
        for (i, (input, expected)) in cases.iter().enumerate() {
            let got = obfuscate_sql(input, &config, DbmsKind::Generic);
            if got.as_deref() != Ok(*expected) {
                let _ = write!(
                    errors,
                    "case {i} ({input:?}):\n  expected {expected:?}\n  got      {got:?}\n"
                );
            }
        }
        assert!(errors.is_empty(), "{errors}");
    }

    // {'mode': 'obfuscate_and_normalize', 'keep_sql_alias': True}
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_suite_obfuscate_and_normalize_keep_sql_alias() {
        let config = SqlConfig {
            obfuscation_mode: SqlObfuscationMode::ObfuscateAndNormalize,
            keep_sql_alias: true,
            ..Default::default()
        };
        let cases: &[(&str, &str)] = &[
            // sqllexer_obn_comments_alias
            (
                "\n\t\t\t-- comment\n\t\t\t/* comment */\n\t\t\tSELECT id as id, name as n FROM users123 WHERE id in (1,2,3)",
                "SELECT id as id, name as n FROM users123 WHERE id in ( ? )",
            ),
        ];
        let mut errors = String::new();
        for (i, (input, expected)) in cases.iter().enumerate() {
            let got = obfuscate_sql(input, &config, DbmsKind::Generic);
            if got.as_deref() != Ok(*expected) {
                let _ = write!(
                    errors,
                    "case {i} ({input:?}):\n  expected {expected:?}\n  got      {got:?}\n"
                );
            }
        }
        assert!(errors.is_empty(), "{errors}");
    }

    // {'mode': 'obfuscate_and_normalize', 'dollar_quoted_func': True}
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_suite_obfuscate_and_normalize_dollar_quoted_func() {
        let config = SqlConfig {
            obfuscation_mode: SqlObfuscationMode::ObfuscateAndNormalize,
            dollar_quoted_func: true,
            ..Default::default()
        };
        let cases: &[(&str, &str)] = &[
            // sqllexer_obn_dollar_func_on
            (
                "SELECT $func$INSERT INTO table VALUES ('a', 1, 2)$func$ FROM users",
                "SELECT $func$INSERT INTO table VALUES ( ? )$func$ FROM users",
            ),
        ];
        let mut errors = String::new();
        for (i, (input, expected)) in cases.iter().enumerate() {
            let got = obfuscate_sql(input, &config, DbmsKind::Generic);
            if got.as_deref() != Ok(*expected) {
                let _ = write!(
                    errors,
                    "case {i} ({input:?}):\n  expected {expected:?}\n  got      {got:?}\n"
                );
            }
        }
        assert!(errors.is_empty(), "{errors}");
    }

    // {'mode': 'obfuscate_and_normalize', 'dollar_quoted_func': True, 'replace_digits': True}
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_suite_obfuscate_and_normalize_dollar_quoted_func_replace_digits() {
        let config = SqlConfig {
            obfuscation_mode: SqlObfuscationMode::ObfuscateAndNormalize,
            dollar_quoted_func: true,
            replace_digits: true,
            ..Default::default()
        };
        let cases: &[(&str, &str)] = &[
            // sqllexer_obn_dollar_func_digits
            (
                "SELECT * FROM users123 WHERE id = $tag$1$tag$",
                "SELECT * FROM users? WHERE id = ?",
            ),
        ];
        let mut errors = String::new();
        for (i, (input, expected)) in cases.iter().enumerate() {
            let got = obfuscate_sql(input, &config, DbmsKind::Generic);
            if got.as_deref() != Ok(*expected) {
                let _ = write!(
                    errors,
                    "case {i} ({input:?}):\n  expected {expected:?}\n  got      {got:?}\n"
                );
            }
        }
        assert!(errors.is_empty(), "{errors}");
    }

    // {'mode': 'obfuscate_and_normalize', 'remove_space_between_parentheses': True}
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_suite_obfuscate_and_normalize_remove_space_between_parentheses() {
        let config = SqlConfig {
            obfuscation_mode: SqlObfuscationMode::ObfuscateAndNormalize,
            remove_space_between_parentheses: true,
            ..Default::default()
        };
        let cases: &[(&str, &str)] = &[
            // sqllexer_obn_remove_space_parens
            (
                "SELECT * FROM users WHERE id = 1 AND (name = 'test' OR name = 'test2')",
                "SELECT * FROM users WHERE id = ? AND (name = ? OR name = ?)",
            ),
        ];
        let mut errors = String::new();
        for (i, (input, expected)) in cases.iter().enumerate() {
            let got = obfuscate_sql(input, &config, DbmsKind::Generic);
            if got.as_deref() != Ok(*expected) {
                let _ = write!(
                    errors,
                    "case {i} ({input:?}):\n  expected {expected:?}\n  got      {got:?}\n"
                );
            }
        }
        assert!(errors.is_empty(), "{errors}");
    }

    // {'mode': 'obfuscate_and_normalize', 'keep_null': True}
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_suite_obfuscate_and_normalize_keep_null() {
        let config = SqlConfig {
            obfuscation_mode: SqlObfuscationMode::ObfuscateAndNormalize,
            keep_null: true,
            ..Default::default()
        };
        let cases: &[(&str, &str)] = &[
            // sqllexer_obn_keep_null
            (
                "SELECT * FROM users WHERE id = 1 AND name IS NULL",
                "SELECT * FROM users WHERE id = ? AND name IS NULL",
            ),
        ];
        let mut errors = String::new();
        for (i, (input, expected)) in cases.iter().enumerate() {
            let got = obfuscate_sql(input, &config, DbmsKind::Generic);
            if got.as_deref() != Ok(*expected) {
                let _ = write!(
                    errors,
                    "case {i} ({input:?}):\n  expected {expected:?}\n  got      {got:?}\n"
                );
            }
        }
        assert!(errors.is_empty(), "{errors}");
    }

    // {'mode': 'obfuscate_and_normalize', 'keep_boolean': True}
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_suite_obfuscate_and_normalize_keep_boolean() {
        let config = SqlConfig {
            obfuscation_mode: SqlObfuscationMode::ObfuscateAndNormalize,
            keep_boolean: true,
            ..Default::default()
        };
        let cases: &[(&str, &str)] = &[
            // sqllexer_obn_keep_boolean
            (
                "SELECT * FROM users WHERE id = 1 AND name is TRUE",
                "SELECT * FROM users WHERE id = ? AND name is TRUE",
            ),
        ];
        let mut errors = String::new();
        for (i, (input, expected)) in cases.iter().enumerate() {
            let got = obfuscate_sql(input, &config, DbmsKind::Generic);
            if got.as_deref() != Ok(*expected) {
                let _ = write!(
                    errors,
                    "case {i} ({input:?}):\n  expected {expected:?}\n  got      {got:?}\n"
                );
            }
        }
        assert!(errors.is_empty(), "{errors}");
    }

    // {'mode': 'obfuscate_and_normalize', 'keep_positional_parameter': True}
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_suite_obfuscate_and_normalize_keep_positional_parameter() {
        let config = SqlConfig {
            obfuscation_mode: SqlObfuscationMode::ObfuscateAndNormalize,
            keep_positional_parameter: true,
            ..Default::default()
        };
        let cases: &[(&str, &str)] = &[
            // sqllexer_obn_keep_pos_param
            (
                "SELECT * FROM users WHERE id = 1 AND name = $1 and id = $2",
                "SELECT * FROM users WHERE id = ? AND name = $1 and id = $2",
            ),
        ];
        let mut errors = String::new();
        for (i, (input, expected)) in cases.iter().enumerate() {
            let got = obfuscate_sql(input, &config, DbmsKind::Generic);
            if got.as_deref() != Ok(*expected) {
                let _ = write!(
                    errors,
                    "case {i} ({input:?}):\n  expected {expected:?}\n  got      {got:?}\n"
                );
            }
        }
        assert!(errors.is_empty(), "{errors}");
    }

    // {'mode': 'obfuscate_and_normalize', 'keep_trailing_semicolon': True}
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_suite_obfuscate_and_normalize_keep_trailing_semicolon() {
        let config = SqlConfig {
            obfuscation_mode: SqlObfuscationMode::ObfuscateAndNormalize,
            keep_trailing_semicolon: true,
            ..Default::default()
        };
        let cases: &[(&str, &str)] = &[
            // sqllexer_obn_keep_trailing_semi
            (
                "SELECT * FROM users WHERE id = 1 AND name = 'test';",
                "SELECT * FROM users WHERE id = ? AND name = ?;",
            ),
        ];
        let mut errors = String::new();
        for (i, (input, expected)) in cases.iter().enumerate() {
            let got = obfuscate_sql(input, &config, DbmsKind::Generic);
            if got.as_deref() != Ok(*expected) {
                let _ = write!(
                    errors,
                    "case {i} ({input:?}):\n  expected {expected:?}\n  got      {got:?}\n"
                );
            }
        }
        assert!(errors.is_empty(), "{errors}");
    }

    // {'mode': 'obfuscate_and_normalize', 'keep_identifier_quotation': True}
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_suite_obfuscate_and_normalize_keep_identifier_quotation() {
        let config = SqlConfig {
            obfuscation_mode: SqlObfuscationMode::ObfuscateAndNormalize,
            keep_identifier_quotation: true,
            ..Default::default()
        };
        let cases: &[(&str, &str)] = &[
            // sqllexer_obn_keep_ident_quot
            (
                "SELECT * FROM \"users\" WHERE id = 1 AND name = 'test'",
                "SELECT * FROM \"users\" WHERE id = ? AND name = ?",
            ),
        ];
        let mut errors = String::new();
        for (i, (input, expected)) in cases.iter().enumerate() {
            let got = obfuscate_sql(input, &config, DbmsKind::Generic);
            if got.as_deref() != Ok(*expected) {
                let _ = write!(
                    errors,
                    "case {i} ({input:?}):\n  expected {expected:?}\n  got      {got:?}\n"
                );
            }
        }
        assert!(errors.is_empty(), "{errors}");
    }

    // {'mode': 'obfuscate_and_normalize', 'replace_bind_parameter': True}
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_suite_obfuscate_and_normalize_replace_bind_parameter() {
        let config = SqlConfig {
            obfuscation_mode: SqlObfuscationMode::ObfuscateAndNormalize,
            replace_bind_parameter: true,
            ..Default::default()
        };
        let cases: &[(&str, &str)] = &[
            // sqllexer_obn_replace_bind_on
            (
                "SELECT * FROM users WHERE id = @P1 AND name = @P2",
                "SELECT * FROM users WHERE id = ? AND name = ?",
            ),
        ];
        let mut errors = String::new();
        for (i, (input, expected)) in cases.iter().enumerate() {
            let got = obfuscate_sql(input, &config, DbmsKind::Generic);
            if got.as_deref() != Ok(*expected) {
                let _ = write!(
                    errors,
                    "case {i} ({input:?}):\n  expected {expected:?}\n  got      {got:?}\n"
                );
            }
        }
        assert!(errors.is_empty(), "{errors}");
    }

    // {'mode': 'obfuscate_and_normalize', 'keep_json_path': True}
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_suite_obfuscate_and_normalize_keep_json_path() {
        let config = SqlConfig {
            obfuscation_mode: SqlObfuscationMode::ObfuscateAndNormalize,
            keep_json_path: true,
            ..Default::default()
        };
        let cases: &[(&str, &str)] = &[
            // sqllexer_obn_json_path_arrow
            (
                "SELECT * FROM users WHERE id = 1 AND name->'first' = 'test'",
                "SELECT * FROM users WHERE id = ? AND name -> 'first' = ?",
            ),
            // sqllexer_obn_json_path_double_arrow
            (
                "SELECT * FROM users WHERE id = 1 AND name->>2 = 'test'",
                "SELECT * FROM users WHERE id = ? AND name ->> 2 = ?",
            ),
        ];
        let mut errors = String::new();
        for (i, (input, expected)) in cases.iter().enumerate() {
            let got = obfuscate_sql(input, &config, DbmsKind::Generic);
            if got.as_deref() != Ok(*expected) {
                let _ = write!(
                    errors,
                    "case {i} ({input:?}):\n  expected {expected:?}\n  got      {got:?}\n"
                );
            }
        }
        assert!(errors.is_empty(), "{errors}");
    }

    // {'mode': 'obfuscate_only'}
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_suite_obfuscate_only() {
        let config = SqlConfig {
            obfuscation_mode: SqlObfuscationMode::ObfuscateOnly,
            ..Default::default()
        };
        let cases: &[(&str, &str)] = &[
            // sqllexer_obf_simple
            (
                "SELECT * FROM users WHERE id = 1",
                "SELECT * FROM users WHERE id = ?",
            ),
            // sqllexer_obf_dollar_question
            (
                "SELECT \"table\".\"field\" FROM \"table\" WHERE \"table\".\"otherfield\" = $? AND \"table\".\"thirdfield\" = $?;",
                "SELECT \"table\".\"field\" FROM \"table\" WHERE \"table\".\"otherfield\" = $? AND \"table\".\"thirdfield\" = $?;",
            ),
            // sqllexer_obf_replace_digits_off
            (
                "SELECT * FROM users123 WHERE id = 1",
                "SELECT * FROM users123 WHERE id = ?",
            ),
            // sqllexer_obf_dollar_quoted_func_off
            (
                "SELECT $func$INSERT INTO table VALUES ('a', 1, 2)$func$ FROM users",
                "SELECT ? FROM users",
            ),
        ];
        let mut errors = String::new();
        for (i, (input, expected)) in cases.iter().enumerate() {
            let got = obfuscate_sql(input, &config, DbmsKind::Generic);
            if got.as_deref() != Ok(*expected) {
                let _ = write!(
                    errors,
                    "case {i} ({input:?}):\n  expected {expected:?}\n  got      {got:?}\n"
                );
            }
        }
        assert!(errors.is_empty(), "{errors}");
    }

    // {'mode': 'obfuscate_only', 'replace_digits': True}
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_suite_obfuscate_only_replace_digits() {
        let config = SqlConfig {
            obfuscation_mode: SqlObfuscationMode::ObfuscateOnly,
            replace_digits: true,
            ..Default::default()
        };
        let cases: &[(&str, &str)] = &[
            // sqllexer_obf_replace_digits_on
            (
                "SELECT * FROM users123 WHERE id = 1",
                "SELECT * FROM users? WHERE id = ?",
            ),
        ];
        let mut errors = String::new();
        for (i, (input, expected)) in cases.iter().enumerate() {
            let got = obfuscate_sql(input, &config, DbmsKind::Generic);
            if got.as_deref() != Ok(*expected) {
                let _ = write!(
                    errors,
                    "case {i} ({input:?}):\n  expected {expected:?}\n  got      {got:?}\n"
                );
            }
        }
        assert!(errors.is_empty(), "{errors}");
    }

    // {'mode': 'obfuscate_only', 'dollar_quoted_func': True}
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_suite_obfuscate_only_dollar_quoted_func() {
        let config = SqlConfig {
            obfuscation_mode: SqlObfuscationMode::ObfuscateOnly,
            dollar_quoted_func: true,
            ..Default::default()
        };
        let cases: &[(&str, &str)] = &[
            // sqllexer_obf_dollar_quoted_func_on
            (
                "SELECT $func$INSERT INTO table VALUES ('a', 1, 2)$func$ FROM users",
                "SELECT $func$INSERT INTO table VALUES (?, ?, ?)$func$ FROM users",
            ),
        ];
        let mut errors = String::new();
        for (i, (input, expected)) in cases.iter().enumerate() {
            let got = obfuscate_sql(input, &config, DbmsKind::Generic);
            if got.as_deref() != Ok(*expected) {
                let _ = write!(
                    errors,
                    "case {i} ({input:?}):\n  expected {expected:?}\n  got      {got:?}\n"
                );
            }
        }
        assert!(errors.is_empty(), "{errors}");
    }

    // {'mode': 'obfuscate_only', 'dollar_quoted_func': True, 'replace_digits': True}
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_suite_obfuscate_only_dollar_quoted_func_replace_digits() {
        let config = SqlConfig {
            obfuscation_mode: SqlObfuscationMode::ObfuscateOnly,
            dollar_quoted_func: true,
            replace_digits: true,
            ..Default::default()
        };
        let cases: &[(&str, &str)] = &[
            // sqllexer_obf_dollar_func_and_digits
            (
                "SELECT * FROM users123 WHERE id = $tag$1$tag$",
                "SELECT * FROM users? WHERE id = ?",
            ),
        ];
        let mut errors = String::new();
        for (i, (input, expected)) in cases.iter().enumerate() {
            let got = obfuscate_sql(input, &config, DbmsKind::Generic);
            if got.as_deref() != Ok(*expected) {
                let _ = write!(
                    errors,
                    "case {i} ({input:?}):\n  expected {expected:?}\n  got      {got:?}\n"
                );
            }
        }
        assert!(errors.is_empty(), "{errors}");
    }

    // `LIMIT offset, count` becomes `LIMIT ?`, in any case.
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_collapse_limit_case_insensitive() {
        #[allow(deprecated)]
        let config = SqlConfig {
            obfuscation_mode: SqlObfuscationMode::Unspecified,
            ..Default::default()
        };
        let got_upper = obfuscate_sql("SELECT * FROM t LIMIT 5, 10", &config, DbmsKind::Generic);
        assert_eq!(
            got_upper.as_deref(),
            Ok("SELECT * FROM t LIMIT ?"),
            "uppercase LIMIT should be collapsed: {got_upper:?}"
        );
        // eq_ignore_ascii_case fix: lowercase limit must also be collapsed.
        let got_lower = obfuscate_sql("SELECT * FROM t limit 5, 10", &config, DbmsKind::Generic);
        assert_eq!(
            got_lower.as_deref(),
            Ok("SELECT * FROM t limit ?"),
            "lowercase limit should also be collapsed: {got_lower:?}"
        );
    }

    const EVERY_DBMS: &[DbmsKind] = &[
        DbmsKind::Generic,
        DbmsKind::Mysql,
        DbmsKind::Mssql,
        DbmsKind::Postgresql,
        DbmsKind::Oracle,
    ];
    const NOT_MYSQL: &[DbmsKind] = &[
        DbmsKind::Generic,
        DbmsKind::Mssql,
        DbmsKind::Postgresql,
        DbmsKind::Oracle,
    ];
    const NOT_MSSQL: &[DbmsKind] = &[
        DbmsKind::Generic,
        DbmsKind::Mysql,
        DbmsKind::Postgresql,
        DbmsKind::Oracle,
    ];
    const NOT_ORACLE: &[DbmsKind] = &[
        DbmsKind::Generic,
        DbmsKind::Mysql,
        DbmsKind::Mssql,
        DbmsKind::Postgresql,
    ];
    /// Where `[` is punctuation and `:1` is not a parameter.
    const NOT_MSSQL_OR_ORACLE: &[DbmsKind] =
        &[DbmsKind::Generic, DbmsKind::Mysql, DbmsKind::Postgresql];
    /// Where a backslash escapes the next character of a string.
    const ESCAPES: &[DbmsKind] = &[DbmsKind::Generic, DbmsKind::Mysql];
    /// Where a backslash is an ordinary character of a string, except in `E'...'`.
    const NO_ESCAPES: &[DbmsKind] = &[DbmsKind::Mssql, DbmsKind::Postgresql, DbmsKind::Oracle];

    #[track_caller]
    fn assert_sqllexer(
        config: &SqlConfig,
        obfuscation_mode: SqlObfuscationMode,
        dialects: &[DbmsKind],
        query: &str,
        expected: &str,
    ) {
        let config = SqlConfig {
            obfuscation_mode,
            ..config.clone()
        };
        for &dbms in dialects {
            assert_eq!(
                obfuscate_sql(query, &config, dbms).as_deref(),
                Ok(expected),
                "query: {query:?}, mode: {obfuscation_mode:?}, dbms: {dbms:?}"
            );
        }
    }

    /// Checks `(query, dialects, output)` in both modes that obfuscate.
    #[track_caller]
    fn assert_sqllexer_masks(config: &SqlConfig, cases: &[(&str, &[DbmsKind], &str)]) {
        for (query, dialects, expected) in cases {
            for mode in [
                SqlObfuscationMode::ObfuscateOnly,
                SqlObfuscationMode::ObfuscateAndNormalize,
            ] {
                assert_sqllexer(config, mode, dialects, query, expected);
            }
        }
    }

    /// Checks `(query, dialects, output of ObfuscateOnly, output of ObfuscateAndNormalize)`.
    #[track_caller]
    fn assert_sqllexer_masks_by_mode(
        config: &SqlConfig,
        cases: &[(&str, &[DbmsKind], &str, &str)],
    ) {
        for (query, dialects, only, normalized) in cases {
            let mode = SqlObfuscationMode::ObfuscateOnly;
            assert_sqllexer(config, mode, dialects, query, only);
            let mode = SqlObfuscationMode::ObfuscateAndNormalize;
            assert_sqllexer(config, mode, dialects, query, normalized);
        }
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_sqllexer_strings() {
        assert_sqllexer_masks(
            &SqlConfig::default(),
            &[
                (
                    r"SELECT * FROM t WHERE a = 'say \' hunter2'",
                    EVERY_DBMS,
                    "SELECT * FROM t WHERE a = ?",
                ),
                (
                    r"SELECT * FROM t WHERE a = 'O\'Brien' AND b = 5",
                    ESCAPES,
                    "SELECT * FROM t WHERE a = ? AND b = ?",
                ),
                (
                    r"SELECT * FROM t WHERE a = E'O\'Brien' AND b = 5",
                    &[DbmsKind::Postgresql],
                    "SELECT * FROM t WHERE a = E ? AND b = ?",
                ),
                (
                    r"SELECT * FROM t WHERE a = 'C:\' AND b = 'hunter2'",
                    NO_ESCAPES,
                    "SELECT * FROM t WHERE a = ? AND b = ?",
                ),
                (
                    r"SELECT * FROM t WHERE a = 'C:\'AND b = 'hunter2'",
                    NO_ESCAPES,
                    "SELECT * FROM t WHERE a = ? AND b = ?",
                ),
                (
                    r"SELECT * FROM t WHERE a LIKE 'x' ESCAPE '\'",
                    EVERY_DBMS,
                    "SELECT * FROM t WHERE a LIKE ? ESCAPE ?",
                ),
                (
                    "SELECT * FROM t WHERE a = \"hunter2\"",
                    EVERY_DBMS,
                    "SELECT * FROM t WHERE a = ?",
                ),
                ("SELECT \"hunter2 FROM t", &[DbmsKind::Mysql], "SELECT ?"),
                ("SELECT x'hunter2", EVERY_DBMS, "SELECT ?"),
            ],
        );
        assert_sqllexer_masks_by_mode(
            &SqlConfig::default(),
            &[(
                "SELECT * FROM t WHERE a IN (\"hunter2\", \"it's\")",
                &[DbmsKind::Mysql],
                "SELECT * FROM t WHERE a IN (?, ?)",
                "SELECT * FROM t WHERE a IN ( ? )",
            )],
        );
    }

    /// When a query shows that we may have misread a quote after a backslash, everything from that
    /// string on becomes one `?`.
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_sqllexer_doubtful_backslash() {
        assert_sqllexer_masks(
            &SqlConfig::default(),
            &[
                (
                    r"SELECT * FROM t WHERE a = 'C:\' AND b = 'hunter2'",
                    ESCAPES,
                    "SELECT * FROM t WHERE a = ?",
                ),
                (
                    r"SELECT * FROM t WHERE a = 'C:\' AND b = 'hunter2 -- x'",
                    ESCAPES,
                    "SELECT * FROM t WHERE a = ?",
                ),
                (
                    r"SELECT * FROM t WHERE a = 'C:\' AND b = 'hunter2 /* x'",
                    ESCAPES,
                    "SELECT * FROM t WHERE a = ?",
                ),
                (
                    r"SELECT * FROM t WHERE a = 'C:\' AND b = 'hunter2 # x'",
                    &[DbmsKind::Mysql],
                    "SELECT * FROM t WHERE a = ?",
                ),
                (
                    r"SELECT * FROM t WHERE a = 'C:\' AND b = 'hunter2' AND c = '$$'",
                    ESCAPES,
                    "SELECT * FROM t WHERE a = ?",
                ),
                (
                    r"SELECT * FROM t WHERE a = 'O\'Brien' AND b = 'x'",
                    NO_ESCAPES,
                    "SELECT * FROM t WHERE a = ?",
                ),
                (
                    "SELECT * FROM t WHERE a = 'O\\'Brien' -- note\nAND b = 5",
                    ESCAPES,
                    "SELECT * FROM t WHERE a = ? AND b = ?",
                ),
                (
                    "SELECT * FROM t WHERE a = \"C:\\\" AND b = \"x -- hunter2\"",
                    &[DbmsKind::Mysql],
                    "SELECT * FROM t WHERE a = ?",
                ),
                // A comment that closes only counts when it can hide the end of a string.
                (
                    r"SELECT * FROM t WHERE a = 'O\'Brien' AND b = 5 /*application='Blog'*/",
                    ESCAPES,
                    "SELECT * FROM t WHERE a = ? AND b = ?",
                ),
                (
                    r"SELECT * FROM t WHERE a = 'O\'Brien' AND b = 5 /*traceparent='00-ab',db='x'*/",
                    ESCAPES,
                    "SELECT * FROM t WHERE a = ? AND b = ?",
                ),
                (
                    r"SELECT * FROM t WHERE a = 'C:\' AND b = 'hunter2 /* x' AND c = 'y */ z'",
                    ESCAPES,
                    "SELECT * FROM t WHERE a = ?",
                ),
                (
                    r"SELECT * FROM t WHERE a = 'C:\' AND b = 'hunter2 /* x */'",
                    ESCAPES,
                    "SELECT * FROM t WHERE a = ?",
                ),
                (
                    r"SELECT * FROM t WHERE a = 'C:\' AND b = 'hunter2 /* x' AND c = 'y",
                    ESCAPES,
                    "SELECT * FROM t WHERE a = ?",
                ),
                (r"SELECT {f('C:\'), 'hunter2'}", EVERY_DBMS, "SELECT ?"),
                (r"SELECT {'a\'b'} é, 'x", EVERY_DBMS, "SELECT ?"),
            ],
        );
        // It masks nothing, so there is nothing to hide.
        assert_sqllexer(
            &SqlConfig::default(),
            SqlObfuscationMode::NormalizeOnly,
            ESCAPES,
            r"SELECT 'O\'Brien', b, 'x",
            r"SELECT 'O\'Brien', b, 'x",
        );
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_sqllexer_escape_clause() {
        assert_sqllexer_masks(
            &SqlConfig::default(),
            &[
                (
                    r"SELECT * FROM t WHERE a LIKE '%x%' ESCAPE '\' AND b = 'hunter2'",
                    EVERY_DBMS,
                    "SELECT * FROM t WHERE a LIKE ? ESCAPE ? AND b = ?",
                ),
                (
                    r"SELECT * FROM t WHERE a LIKE '%x%' escape'\' ORDER BY b /*c='d'*/",
                    EVERY_DBMS,
                    "SELECT * FROM t WHERE a LIKE ? escape ? ORDER BY b",
                ),
                (
                    r"SELECT * FROM t WHERE a LIKE N'%x%' ESCAPE N'\' AND b = 'hunter2'",
                    EVERY_DBMS,
                    "SELECT * FROM t WHERE a LIKE N ? ESCAPE N ? AND b = ?",
                ),
                // Another word, a quote as the escape character, and a longer string.
                (
                    r"SELECT * FROM t WHERE a = unescape '\' AND b = 'hunter2'",
                    ESCAPES,
                    "SELECT * FROM t WHERE a = unescape ?",
                ),
                (
                    r"SELECT * FROM t WHERE a LIKE 'x' ESCAPE '\'' AND b = 5",
                    ESCAPES,
                    "SELECT * FROM t WHERE a LIKE ? ESCAPE ? AND b = ?",
                ),
                (
                    r"SELECT * FROM t WHERE a LIKE 'x' ESCAPE '\'hunter2'",
                    ESCAPES,
                    "SELECT * FROM t WHERE a LIKE ? ESCAPE ?",
                ),
            ],
        );
    }

    /// The lookup is a binary search.
    #[test]
    fn test_sqllexer_keywords_are_sorted() {
        assert!(super::SQLLEXER_KEYWORDS.is_sorted());
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_sqllexer_names() {
        assert_sqllexer_masks(
            &SqlConfig::default(),
            &[
                (
                    "SELECT `col FROM t WHERE a = 'hunter2'",
                    NOT_MYSQL,
                    "SELECT ` col FROM t WHERE a = ?",
                ),
                ("SELECT `a b` FROM `t`", EVERY_DBMS, "SELECT a b FROM t"),
                ("SELECT `2024` FROM t", NOT_MYSQL, "SELECT ` ? ` FROM t"),
                (
                    "SELECT [a\"b] FROM t WHERE n = 'hunter2'",
                    NOT_MSSQL,
                    "SELECT [ a\"b ] FROM t WHERE n = ?",
                ),
                (
                    "SELECT a\"b FROM t WHERE n = 'hunter2'",
                    EVERY_DBMS,
                    "SELECT a\"b FROM t WHERE n = ?",
                ),
                (
                    "SELECT price*1234, t.* FROM t",
                    EVERY_DBMS,
                    "SELECT price * ?, t.* FROM t",
                ),
                ("SELECT €1234", EVERY_DBMS, "SELECT € ?"),
                ("SELECT.1234", EVERY_DBMS, "SELECT ?"),
                ("SELECT.\"hunter2\"", &[DbmsKind::Mysql], "SELECT.?"),
                (
                    "SELECT\"it's\" FROM t WHERE a = 'hunter2'",
                    &[DbmsKind::Mysql],
                    "SELECT ? FROM t WHERE a = ?",
                ),
                // Not a name, because the quote never closes.
                ("SELECT\"'hunter2'", NOT_MYSQL, "SELECT\" ?"),
                ("SELECT t.5 FROM t", EVERY_DBMS, "SELECT t.5 FROM t"),
                (
                    "SELECT key.id, t.key FROM t",
                    EVERY_DBMS,
                    "SELECT key.id, t.key FROM t",
                ),
            ],
        );
        assert_sqllexer_masks_by_mode(
            &SqlConfig::default(),
            &[(
                "SELECT\"it's\" FROM t WHERE a = 'hunter2'",
                NOT_MYSQL,
                "SELECT \"it's\" FROM t WHERE a = ?",
                "SELECT it's FROM t WHERE a = ?",
            )],
        );
        assert_sqllexer_masks_by_mode(
            &SqlConfig {
                replace_digits: true,
                ..Default::default()
            },
            &[(
                "SELECT \"t2\" FROM t",
                NOT_MYSQL,
                "SELECT \"t?\" FROM t",
                "SELECT t? FROM t",
            )],
        );
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_sqllexer_bracketed_alias() {
        for (query, expected) in [
            ("SELECT a AS [it's], 'hunter2' FROM t", "SELECT a, ? FROM t"),
            // Not an alias.
            ("SELECT a AS ['b]c', 'hunter2'", "SELECT a AS [ ?, ?"),
            (
                "SELECT a AS [b, [c'd]', 'hunter2'",
                "SELECT a AS [ b, [ c ?, ?",
            ),
        ] {
            assert_sqllexer(
                &SqlConfig::default(),
                SqlObfuscationMode::ObfuscateAndNormalize,
                NOT_MSSQL,
                query,
                expected,
            );
        }
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_sqllexer_parameters() {
        assert_sqllexer_masks(
            &SqlConfig::default(),
            &[
                (
                    "SELECT @v*1234, @v.5, @@g*7",
                    EVERY_DBMS,
                    "SELECT @v * ?, @v ?, @@g * ?",
                ),
                (
                    "SELECT a[1:1234] FROM t",
                    NOT_MSSQL_OR_ORACLE,
                    "SELECT a [ ? : ? ] FROM t",
                ),
                (
                    "SELECT * FROM t WHERE a = :1",
                    NOT_ORACLE,
                    "SELECT * FROM t WHERE a = : ?",
                ),
                (
                    "SELECT * FROM t WHERE a = :1 AND b = :name",
                    &[DbmsKind::Oracle],
                    "SELECT * FROM t WHERE a = :1 AND b = :name",
                ),
            ],
        );
        assert_sqllexer_masks_by_mode(
            &SqlConfig::default(),
            &[
                ("SELECT $1.25", EVERY_DBMS, "SELECT $1 ?", "SELECT ? ?"),
                (
                    "SELECT $1?1234",
                    EVERY_DBMS,
                    "SELECT $1 ? ?",
                    "SELECT ? ? ?",
                ),
            ],
        );
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_sqllexer_numbers_and_brackets() {
        assert_sqllexer_masks(
            &SqlConfig::default(),
            &[
                ("SELECT 1ee1234, 1.2.3", EVERY_DBMS, "SELECT ?, ?"),
                ("SELECT .0b11234", EVERY_DBMS, "SELECT ? ?"),
                ("SELECT -.'hunter2'", EVERY_DBMS, "SELECT ? ?"),
                (
                    "SELECT a // 2, 'x\nhunter2'",
                    EVERY_DBMS,
                    "SELECT a / / ?, ?",
                ),
                (
                    "SELECT {\"a}\": 'hunter2'}, {d '2020-01-01'}",
                    EVERY_DBMS,
                    "SELECT ?, ?",
                ),
                (
                    "SELECT {fn f({call g(1)}, 'hunter2')}, a",
                    EVERY_DBMS,
                    "SELECT ?, a",
                ),
                ("SELECT %(name)s, %s", EVERY_DBMS, "SELECT ?, ?"),
            ],
        );
        assert_sqllexer_masks_by_mode(
            &SqlConfig::default(),
            &[
                (
                    "SELECT 5 %('a)b', 'hunter2')",
                    EVERY_DBMS,
                    "SELECT ? % (?, ?)",
                    "SELECT ? % ( ? )",
                ),
                (
                    "SELECT a AS [b c] FROM t",
                    NOT_MSSQL,
                    "SELECT a AS [ b c ] FROM t",
                    "SELECT a FROM t",
                ),
            ],
        );
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_keep_json_path_keeps_only_the_path() {
        assert_sqllexer_masks(
            &SqlConfig {
                keep_json_path: true,
                ..Default::default()
            },
            &[
                (
                    "SELECT * FROM t WHERE data -> -1 = 'hunter2'",
                    EVERY_DBMS,
                    "SELECT * FROM t WHERE data -> ? = ?",
                ),
                (
                    "SELECT * FROM t WHERE data ->> k = 'hunter2'",
                    EVERY_DBMS,
                    "SELECT * FROM t WHERE data ->> k = ?",
                ),
                (
                    "SELECT * FROM t WHERE data -> /* c */ 'k' = 'hunter2'",
                    EVERY_DBMS,
                    "SELECT * FROM t WHERE data -> 'k' = ?",
                ),
                (
                    "SELECT * FROM t WHERE data /* c */-> 'k' = 'hunter2'",
                    EVERY_DBMS,
                    "SELECT * FROM t WHERE data -> 'k' = ?",
                ),
                (
                    "SELECT * FROM t WHERE data -> \"$.a\" = \"hunter2\"",
                    &[DbmsKind::Mysql],
                    "SELECT * FROM t WHERE data -> \"$.a\" = ?",
                ),
                (
                    "SELECT * FROM t WHERE a <-> 'hunter2'",
                    EVERY_DBMS,
                    "SELECT * FROM t WHERE a < -> ?",
                ),
            ],
        );
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_normalize_only_uses_the_same_scanning() {
        for (query, dialects, expected) in [
            (
                "SELECT price*1234, t.* FROM t",
                EVERY_DBMS,
                "SELECT price * 1234, t.* FROM t",
            ),
            (
                "SELECT a[1:1234] FROM t",
                NOT_MSSQL_OR_ORACLE,
                "SELECT a [ 1 : 1234 ] FROM t",
            ),
            ("SELECT 1ee1234, 1.2.3", EVERY_DBMS, "SELECT 1ee1234, 1.2.3"),
            (
                "SELECT * FROM t WHERE a IN (\"hunter2\", \"it's\")",
                &[DbmsKind::Mysql],
                "SELECT * FROM t WHERE a IN ( \"hunter2\", \"it's\" )",
            ),
        ] {
            let mode = SqlObfuscationMode::NormalizeOnly;
            assert_sqllexer(&SqlConfig::default(), mode, dialects, query, expected);
        }
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_sqllexer_modes_hash_matches_go() {
        use SqlObfuscationMode::{NormalizeOnly, ObfuscateAndNormalize, ObfuscateOnly};
        const MYSQL: &[DbmsKind] = &[DbmsKind::Mysql];
        const MSSQL: &[DbmsKind] = &[DbmsKind::Mssql];
        /// Where `#` is an operator.
        const OTHERS: &[DbmsKind] = &[DbmsKind::Generic, DbmsKind::Postgresql, DbmsKind::Oracle];
        const MASK: &[SqlObfuscationMode] = &[ObfuscateOnly, ObfuscateAndNormalize];
        const EVERY_MODE: &[SqlObfuscationMode] =
            &[ObfuscateOnly, ObfuscateAndNormalize, NormalizeOnly];

        const JSON_PATH: &str = "SELECT data #>> '{a}' FROM t WHERE id = 42";
        const TEMP_TABLE: &str = "SELECT * FROM #tmp WHERE id = 1";
        const XOR: &str = "SELECT a # b FROM t WHERE x = 'hunter2'";
        const MULTILINE: &str = "SELECT * FROM #tmp WHERE n = 'line\nhunter2'";
        const NOTE: &str = "SELECT 1 # note\nFROM t";
        const ALIAS: &str = "SELECT x AS #y FROM t";

        #[rustfmt::skip]
        let cases: &[(&str, &[DbmsKind], &[SqlObfuscationMode], &str)] = &[
            (JSON_PATH, OTHERS, MASK, "SELECT data #>> ? FROM t WHERE id = ?"),
            (JSON_PATH, OTHERS, &[NormalizeOnly], JSON_PATH),
            (JSON_PATH, MYSQL, EVERY_MODE, "SELECT data"),
            ("SELECT data #> '{a}' FROM t", OTHERS, MASK, "SELECT data #> ? FROM t"),
            ("SELECT data #- '{a}' FROM t", OTHERS, MASK, "SELECT data #- ? FROM t"),
            (TEMP_TABLE, NOT_MYSQL, &[ObfuscateOnly], "SELECT * FROM #tmp WHERE id = ?"),
            (TEMP_TABLE, OTHERS, &[ObfuscateAndNormalize], "SELECT * FROM # tmp WHERE id = ?"),
            (TEMP_TABLE, MSSQL, &[ObfuscateAndNormalize], "SELECT * FROM #tmp WHERE id = ?"),
            (TEMP_TABLE, MYSQL, EVERY_MODE, "SELECT * FROM"),
            (XOR, NOT_MYSQL, MASK, "SELECT a # b FROM t WHERE x = ?"),
            (XOR, MYSQL, EVERY_MODE, "SELECT a"),
            ("SELECT a # 5", NOT_MYSQL, MASK, "SELECT a # ?"),
            (MULTILINE, NOT_MYSQL, &[ObfuscateOnly], "SELECT * FROM #tmp WHERE n = ?"),
            (MULTILINE, OTHERS, &[ObfuscateAndNormalize], "SELECT * FROM # tmp WHERE n = ?"),
            (NOTE, NOT_MYSQL, MASK, "SELECT ? # note FROM t"),
            (NOTE, MYSQL, MASK, "SELECT ? FROM t"),
            (ALIAS, OTHERS, &[ObfuscateAndNormalize], "SELECT x AS # y FROM t"),
            (ALIAS, MSSQL, &[ObfuscateAndNormalize], "SELECT x FROM t"),
            ("#", NOT_MYSQL, EVERY_MODE, "#"),
        ];
        for (query, dialects, modes, expected) in cases {
            for &mode in *modes {
                assert_sqllexer(&SqlConfig::default(), mode, dialects, query, expected);
            }
        }
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn test_sqllexer_modes_contained_by_is_one_operator() {
        assert_sqllexer_masks(
            &SqlConfig::default(),
            &[
                (
                    "SELECT * FROM t WHERE a <@5",
                    EVERY_DBMS,
                    "SELECT * FROM t WHERE a <@ ?",
                ),
                (
                    "SELECT * FROM t WHERE a <@name",
                    EVERY_DBMS,
                    "SELECT * FROM t WHERE a <@ name",
                ),
            ],
        );
    }
}
