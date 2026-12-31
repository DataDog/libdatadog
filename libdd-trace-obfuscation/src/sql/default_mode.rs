// Copyright 2023-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! SQL obfuscation in the default (`Unspecified`) mode.
//!
//! This is a port of the Agent's tokenizer (`pkg/obfuscate/sql_tokenizer.go`) and token filters
//! (`pkg/obfuscate/sql.go`). It keeps their structure so that the two can be compared, and later
//! fixes copied over. Like them, it returns an error for SQL that it can't read.
//!
//! It differs from the Agent on purpose where the Agent would show the contents of a literal or a
//! comment, or misreads text that isn't valid SQL. Those places have a comment that starts with
//! "Unlike the Agent".

use super::{
    DOLLAR_QUOTED_FUNC_TAG, SqlObfuscationError, apply_replace_digits, find_dollar_quote_end,
    find_oracle_quote_end, is_number_byte, number_prefix_base,
};
use crate::obfuscation_config::{DbmsKind, SqlConfig};
use alloc::borrow::Cow;

/// Obfuscates `s`. An empty result is an error.
pub(super) fn obfuscate(
    s: &str,
    config: &SqlConfig,
    dbms: DbmsKind,
) -> Result<String, SqlObfuscationError> {
    Tokenizer::new(s, false, config, dbms).obfuscate_checked(true)
}

/// What the filters need to know about a token.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A single-character token that a filter tests for.
    Char(char),
    Identifier,
    /// `SELECT`, `UPDATE` or `DELETE`, which can start a subquery.
    Statement,
    As,
    Savepoint,
    /// A value that is always replaced, including a bind parameter.
    Literal,
    /// A double-quoted string, which is a value or an identifier.
    DoubleQuoted,
    /// A bracketed SQL Server identifier. Like the Agent, take it for a value right after `=`.
    Bracketed,
    Comment,
    /// A keyword or operator that no filter tests for.
    Other,
    /// Dropped from the output.
    Filtered,
    /// Replaced by `?`, or dropped because it repeats a value.
    FilteredGroupable,
    /// An opening parenthesis that was dropped because it repeats a group of values.
    FilteredGroupableParenthesis,
    /// Part of a dropped `AS [alias]`, up to its closing bracket.
    FilteredBracketedIdentifier,
}

impl Kind {
    /// The Agent's `markFilteredGroupable`.
    const fn filtered_groupable(self) -> Self {
        match self {
            Self::Char('(') => Self::FilteredGroupableParenthesis,
            _ => Self::FilteredGroupable,
        }
    }

    const fn is_filtered_groupable(self) -> bool {
        matches!(
            self,
            Self::FilteredGroupable | Self::FilteredGroupableParenthesis
        )
    }
}

/// The words that are not identifiers.
const KEYWORDS: &[(&str, Kind)] = &[
    ("NULL", Kind::Literal),
    ("TRUE", Kind::Literal),
    ("FALSE", Kind::Literal),
    ("SAVEPOINT", Kind::Savepoint),
    ("LIMIT", Kind::Other),
    ("AS", Kind::As),
    ("ALTER", Kind::Other),
    ("CREATE", Kind::Other),
    ("GRANT", Kind::Other),
    ("REVOKE", Kind::Other),
    ("COMMIT", Kind::Other),
    ("BEGIN", Kind::Other),
    ("TRUNCATE", Kind::Other),
    ("DROP", Kind::Other),
    ("SELECT", Kind::Statement),
    ("FROM", Kind::Other),
    ("UPDATE", Kind::Statement),
    ("DELETE", Kind::Statement),
    ("INSERT", Kind::Other),
    ("INTO", Kind::Other),
    ("JOIN", Kind::Other),
];

struct Token<'a> {
    kind: Kind,
    /// What to write for this token, or `None` to write nothing.
    text: Option<Cow<'a, str>>,
}

impl Token<'_> {
    const fn dropped(kind: Kind) -> Self {
        Self { kind, text: None }
    }

    /// The Agent's `discardFilter`. Drops comments, semicolons and, unless `keep_sql_alias`,
    /// aliases.
    fn discard(self, last: Kind, keep_sql_alias: bool) -> Result<Self, SqlObfuscationError> {
        let in_brackets = last == Kind::FilteredBracketedIdentifier;
        if in_brackets && self.kind != Kind::Char(']') {
            if self.kind != Kind::Identifier {
                return Err(SqlObfuscationError::InvalidBracketedAlias);
            }
            return Ok(Self::dropped(Kind::FilteredBracketedIdentifier));
        }
        if in_brackets || last == Kind::As {
            return Ok(if self.kind == Kind::Char('[') {
                Self::dropped(Kind::FilteredBracketedIdentifier)
            } else if keep_sql_alias {
                self
            } else {
                Self::dropped(Kind::Filtered)
            });
        }
        Ok(match self.kind {
            Kind::Comment => Self::dropped(Kind::Filtered),
            Kind::Char(';') => Self::dropped(Kind::FilteredGroupable),
            Kind::As if !keep_sql_alias => Self::dropped(Kind::As),
            _ => self,
        })
    }

    /// Whether this is a bracket, an operator or other punctuation, and not a word or a value.
    fn is_punctuation(&self) -> bool {
        matches!(self.kind, Kind::Char(_) | Kind::Identifier | Kind::Other)
            && self.text.as_ref().is_some_and(|text| {
                text.bytes()
                    .all(|b| b.is_ascii_punctuation() && !matches!(b, b'_' | b'?'))
            })
    }

    /// The Agent's `replaceFilter`. Replaces values with `?`, and digits in identifiers too if
    /// `replace_digits`. `assigned` is whether this can be the value of a `=`.
    fn replace(self, last: Kind, assigned: bool, replace_digits: bool) -> Self {
        if self.kind == Kind::Literal
            || last == Kind::Savepoint
            || (last == Kind::Char('=') && self.kind == Kind::Bracketed)
            || (assigned && self.kind == Kind::DoubleQuoted)
        {
            return Self {
                kind: self.kind.filtered_groupable(),
                text: Some(Cow::Borrowed("?")),
            };
        }
        match self {
            Self {
                kind: Kind::Identifier,
                text: Some(text),
            } if replace_digits => Self {
                kind: Kind::Identifier,
                text: Some(Cow::Owned(apply_replace_digits(&text))),
            },
            token => token,
        }
    }
}

/// The Agent's `isLeadingLetter`.
///
/// Unlike the Agent, this accepts every alphabetic character, such as the combining vowel signs of
/// Indic scripts, so that identifiers in those scripts can be read.
fn is_leading_letter(c: char) -> bool {
    c.is_alphabetic() || matches!(c, '_' | '@')
}

fn is_letter(c: char) -> bool {
    is_leading_letter(c) || c == '#'
}

fn is_letter_or_digit(c: char) -> bool {
    is_letter(c) || c.is_ascii_digit()
}

/// Whether `c` continues an identifier.
fn is_identifier_char(c: char) -> bool {
    is_letter_or_digit(c) || matches!(c, '.' | '*' | '$')
}

struct Tokenizer<'a> {
    s: &'a str,
    config: &'a SqlConfig,
    dbms: DbmsKind,
    /// Start of the current token.
    start: usize,
    /// Byte offset of `last`, which is also the end of the current token.
    pos: usize,
    /// The next character to read. `None` is the end of the input.
    last: Option<char>,
    /// Number of open braces, counted from one that opens the query.
    curlys: usize,
    /// Whether the brace that opens the query is a procedure call, `{call ...}`.
    in_call: bool,
    /// Whether a backslash in a quoted string is an ordinary character, as in standard SQL,
    /// instead of escaping the next one, as in `MySQL`.
    literal_escapes: bool,
    /// Whether a quoted string held a backslash right before its delimiter.
    seen_escaped_quote: bool,
    seen_comment: bool,
}

impl<'a> Tokenizer<'a> {
    fn new(s: &'a str, literal_escapes: bool, config: &'a SqlConfig, dbms: DbmsKind) -> Self {
        Self {
            s,
            config,
            dbms,
            start: 0,
            pos: 0,
            last: s.chars().next(),
            curlys: 0,
            in_call: false,
            literal_escapes,
            seen_escaped_quote: false,
            seen_comment: false,
        }
    }

    /// Obfuscates the query, and again with the other reading of backslashes when this one may be
    /// wrong. `retry_errors` is whether any error calls for that.
    ///
    /// The Agent remembers which reading worked and starts with it for later queries. This doesn't,
    /// so that the output depends on the query only.
    fn obfuscate_checked(mut self, retry_errors: bool) -> Result<String, SqlObfuscationError> {
        let first = self.obfuscate();
        let retry = match first {
            Ok(_) => true,
            Err(error) => retry_errors || error == SqlObfuscationError::AmbiguousBackslash,
        };
        // Without an escaped quote, strings end at the same place in both readings.
        if !(self.seen_escaped_quote && retry) {
            return first;
        }
        let mut other = Self::new(self.s, !self.literal_escapes, self.config, self.dbms);
        match (first, other.obfuscate()) {
            (Ok(first), Ok(second)) if first != second => {
                // A misread backslash can make the rest of a string look like a comment.
                if self.seen_comment && !other.seen_comment {
                    Ok(second)
                } else {
                    // Unlike the Agent, don't guess when nothing tells which reading is right: the
                    // wrong one can show the contents of a string.
                    Err(SqlObfuscationError::AmbiguousBackslash)
                }
            }
            (Ok(first), _) => Ok(first),
            (first, second) => second.or(first),
        }
    }

    /// The Agent's `attemptObfuscation`.
    fn obfuscate(&mut self) -> Result<String, SqlObfuscationError> {
        let mut out = String::with_capacity(self.s.len());
        let mut grouping = GroupingFilter::default();
        let mut last = Kind::Other;
        let mut assigned = false;
        while let Some(token) = self.scan()? {
            // Unlike the Agent, a double-quoted string is a value until the first word or value
            // after a `=`, and not only right after it. The Agent shows `a = ("b")` and `a =
            // ["b"]`.
            let can_be_value = assigned;
            assigned = token.kind == Kind::Char('=')
                || (assigned && (token.kind == Kind::Comment || token.is_punctuation()));
            // Unlike the Agent, look past a comment that comes before a value or an alias. The
            // Agent shows a double-quoted value or a savepoint name after one, and shows the
            // comment itself before an alias that is kept.
            if token.kind == Kind::Comment
                && (matches!(last, Kind::Char('=') | Kind::Savepoint)
                    || (last == Kind::As && self.config.keep_sql_alias))
            {
                continue;
            }
            let token = token.discard(last, self.config.keep_sql_alias)?.replace(
                last,
                can_be_value,
                self.config.replace_digits,
            );
            let token = grouping.filter(token, last);
            if let Some(text) = &token.text {
                let space = match token.kind {
                    Kind::Char(',') => false,
                    Kind::Char('=') => last != Kind::Char(':'),
                    _ => true,
                };
                if space && !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(text);
            }
            last = token.kind;
        }
        if out.is_empty() {
            return Err(SqlObfuscationError::EmptyResult);
        }
        Ok(out)
    }

    fn seek(&mut self, pos: usize) {
        self.pos = pos;
        self.last = self.s[pos..].chars().next();
    }

    fn advance(&mut self) {
        if let Some(c) = self.last {
            self.seek(self.pos + c.len_utf8());
        }
    }

    fn advance_while(&mut self, accept: impl Fn(char) -> bool) {
        while self.last.is_some_and(&accept) {
            self.advance();
        }
    }

    /// Advances past `c` if it is the next character.
    fn accept(&mut self, c: char) -> bool {
        let found = self.last == Some(c);
        if found {
            self.advance();
        }
        found
    }

    /// Advances past the next `end`. Returns whether there is one.
    fn advance_past(&mut self, end: &str) -> bool {
        let found = self.s[self.pos..].find(end);
        self.seek(found.map_or(self.s.len(), |i| self.pos + i + end.len()));
        found.is_some()
    }

    /// The current token, written as it is in the query.
    fn token(&self, kind: Kind) -> Token<'a> {
        Token {
            kind,
            text: Some(Cow::Borrowed(&self.s[self.start..self.pos])),
        }
    }

    /// Reads the next token. `None` is the end of the input.
    fn scan(&mut self) -> Result<Option<Token<'a>>, SqlObfuscationError> {
        // The Agent takes a NUL here for a tokenizer that hasn't started, and skips it.
        if self.pos > 0 {
            self.accept('\0');
        }
        self.advance_while(char::is_whitespace);
        self.start = self.pos;
        let Some(ch) = self.last else {
            return Ok(None);
        };
        let postgresql = self.dbms == DbmsKind::Postgresql;
        let mssql = self.dbms == DbmsKind::Mssql;
        if is_leading_letter(ch) && !(postgresql && ch == '@') {
            return self.scan_identifier().map(Some);
        }
        if ch.is_ascii_digit() {
            self.scan_number(false);
            return Ok(Some(self.token(Kind::Literal)));
        }
        self.advance();
        // Unlike the Agent, take a quoted name for a value in a brace that opens the query, which
        // can be a JSON document. Only a call has names there, and not in a nested brace.
        let in_document = self.curlys > usize::from(self.in_call);
        let kind = match ch {
            '\'' => return self.scan_string(ch, Kind::Literal).map(Some),
            '"' if in_document => return self.scan_string(ch, Kind::Literal).map(Some),
            '"' => return self.scan_string(ch, Kind::DoubleQuoted).map(Some),
            '`' => return self.scan_string(ch, Kind::Identifier).map(Some),
            '[' if mssql && in_document => return self.scan_string(']', Kind::Literal).map(Some),
            '[' if mssql => return self.scan_string(']', Kind::Bracketed).map(Some),
            '=' | ',' | ';' | '(' | ')' | '[' | ']' => Kind::Char(ch),
            ':' => self.scan_colon()?,
            '~' => {
                self.accept('*');
                Kind::Other
            }
            '?' if postgresql => {
                let _ = self.accept('|') || self.accept('&');
                Kind::Other
            }
            '?' => Kind::Literal,
            '.' if self.last.is_some_and(|c| c.is_ascii_digit()) => {
                self.scan_number(true);
                Kind::Literal
            }
            '/' if self.accept('/') => self.scan_line_comment(),
            '/' if self.accept('*') => {
                self.seen_comment = true;
                if !self.advance_past("*/") {
                    return Err(SqlObfuscationError::UnterminatedComment);
                }
                Kind::Comment
            }
            '-' if self.accept('-') => self.scan_line_comment(),
            '-' if postgresql && self.accept('>') => {
                self.accept('>');
                Kind::Other
            }
            '-' => self.scan_minus(),
            '#' if mssql => {
                // Unlike the Agent, a `#` that doesn't start the name of a temporary table is a
                // token of its own: it must not hide a quote that follows it.
                if self.last.is_some_and(is_letter_or_digit) {
                    return self.scan_identifier().map(Some);
                }
                Kind::Other
            }
            '#' if postgresql => {
                if self.accept('>') {
                    self.accept('>');
                } else {
                    self.accept('-');
                }
                Kind::Other
            }
            // Unlike the Agent, an empty comment ends on its own line. The Agent also drops the
            // next line, and so may start reading in the middle of a string.
            '#' => self.scan_line_comment(),
            '<' => {
                if self.accept('=') {
                    self.accept('>');
                } else if !self.accept('>') && postgresql {
                    self.accept('@');
                }
                Kind::Other
            }
            '>' => {
                self.accept('=');
                Kind::Other
            }
            '!' => self.scan_exclamation_mark()?,
            '%' => self.scan_percent()?,
            '$' => return self.scan_dollar().map(Some),
            // Only reached in PostgreSQL.
            '@' => {
                self.accept('>');
                Kind::Other
            }
            '{' => self.scan_brace()?,
            '}' if self.curlys > 0 => {
                self.curlys -= 1;
                Kind::Other
            }
            '.' | '/' | '+' | '*' | '&' | '|' | '^' => Kind::Other,
            _ => return Err(SqlObfuscationError::UnexpectedCharacter),
        };
        Ok(Some(self.token(kind)))
    }

    fn scan_identifier(&mut self) -> Result<Token<'a>, SqlObfuscationError> {
        self.advance();
        self.advance_while(is_identifier_char);
        let word = &self.s[self.start..self.pos];
        if self.last == Some('\'') && self.is_oracle_quote_prefix(word) {
            let end = find_oracle_quote_end(self.s, self.pos)
                .ok_or(SqlObfuscationError::UnterminatedString)?;
            self.seek(end);
            return Ok(self.token(Kind::Literal));
        }
        // Unlike the Agent, only ASCII letters match regardless of case: `ſ` is not an `S`.
        let keyword = KEYWORDS
            .iter()
            .find(|(keyword, _)| keyword.eq_ignore_ascii_case(word));
        Ok(self.token(keyword.map_or(Kind::Identifier, |&(_, kind)| kind)))
    }

    /// Whether `word`, which comes right before a quote, is the prefix of an Oracle quoted string
    /// such as `q'[it's]'`. The DBMS is often unknown, so this applies unless it is another one.
    fn is_oracle_quote_prefix(&self, word: &str) -> bool {
        matches!(self.dbms, DbmsKind::Generic | DbmsKind::Oracle)
            && (word.eq_ignore_ascii_case("q") || word.eq_ignore_ascii_case("nq"))
            && !matches!(
                self.s.as_bytes().get(self.pos + 1),
                None | Some(b' ' | b'\t' | b'\n' | b'\r')
            )
    }

    /// Reads a number, starting after its decimal point if `seen_decimal_point`.
    fn scan_number(&mut self, seen_decimal_point: bool) {
        let bytes = self.s.as_bytes();
        let end_of_digits = |mut pos, base| {
            while is_number_byte(bytes, pos, base) {
                pos += 1;
            }
            pos
        };
        let mut pos = self.pos;
        if !seen_decimal_point {
            if let Some(base) = number_prefix_base(bytes, pos) {
                self.seek(end_of_digits(pos + 2, base));
                return;
            }
            pos = end_of_digits(pos, 10);
            if bytes.get(pos) == Some(&b'.') {
                pos += 1;
            }
        }
        pos = end_of_digits(pos, 10);
        if matches!(bytes.get(pos), Some(b'e' | b'E')) {
            pos += 1;
            if matches!(bytes.get(pos), Some(b'+' | b'-')) {
                pos += 1;
            }
            pos = end_of_digits(pos, 10);
        }
        self.seek(pos);
    }

    /// Reads a quoted string up to `delim`. Its text is what the string holds, without the
    /// delimiters.
    fn scan_string(&mut self, delim: char, kind: Kind) -> Result<Token<'a>, SqlObfuscationError> {
        let mut text = Cow::Borrowed("");
        // Start of the part that is not in `text` yet.
        let mut part = self.pos;
        let mut escaped_quote = false;
        loop {
            let end = self.pos;
            let Some(ch) = self.last else {
                return Err(SqlObfuscationError::UnterminatedString);
            };
            self.advance();
            if ch == delim {
                text += &self.s[part..end];
                part = end;
                // A doubled delimiter stands for one, and doesn't end the string.
                if !self.accept(delim) {
                    break;
                }
                part += delim.len_utf8();
            } else if ch == '\\' {
                if self.last == Some(delim) {
                    escaped_quote = true;
                    self.seen_escaped_quote = true;
                }
                if !self.literal_escapes {
                    text += &self.s[part..end];
                    part = self.pos;
                    self.advance();
                }
            }
        }
        // Unlike the Agent, reject this reading if the string would end right before a word or a
        // value, which valid SQL keeps apart. Then the backslash was misread, the string ended at
        // another quote, and what follows is part of a literal, as in `'it\'s'`.
        if escaped_quote
            && self
                .last
                .is_some_and(|c| is_letter_or_digit(c) || "$?([{'\"`".contains(c))
        {
            return Err(SqlObfuscationError::AmbiguousBackslash);
        }
        if text.chars().all(char::is_whitespace) {
            // Keep the delimiters of a blank identifier, or the query would become invalid. The
            // Agent writes the closing one twice, which gives `]]` for `[]`.
            text = Cow::Owned(format!("{delim}{delim}"));
        }
        Ok(Token {
            kind,
            text: Some(text),
        })
    }

    fn scan_line_comment(&mut self) -> Kind {
        self.seen_comment = true;
        self.advance_past("\n");
        Kind::Comment
    }

    /// Reads what follows a `:`, which can be a cast, a bind variable, or a plain `:` as in
    /// `a[1:]` or before the `=` of `:=`.
    fn scan_colon(&mut self) -> Result<Kind, SqlObfuscationError> {
        if self.accept(':') {
            return Ok(Kind::Other);
        }
        match self.last {
            Some(c) if c.is_whitespace() || matches!(c, ']' | '$' | '=') => Ok(Kind::Char(':')),
            Some(c) if is_letter_or_digit(c) => {
                self.advance_while(|c| is_letter_or_digit(c) || c == '.');
                Ok(Kind::Other)
            }
            _ => Err(SqlObfuscationError::InvalidBindVariable),
        }
    }

    /// Reads what follows a `-` that isn't a comment or a `PostgreSQL` operator.
    fn scan_minus(&mut self) -> Kind {
        match self.last {
            // Only PostgreSQL has a `->` operator. Elsewhere its `-` is a number.
            Some('>') => Kind::Literal,
            Some('0'..='9') => {
                self.scan_number(false);
                Kind::Literal
            }
            // Unlike the Agent, a `-.` that doesn't start a number is two tokens. The Agent then
            // reads the next character as a dot, so a string would lose its opening quote.
            Some('.') if matches!(self.s.as_bytes().get(self.pos + 1), Some(b'0'..=b'9')) => {
                self.advance();
                self.scan_number(true);
                Kind::Literal
            }
            _ => Kind::Other,
        }
    }

    fn scan_exclamation_mark(&mut self) -> Result<Kind, SqlObfuscationError> {
        if self.accept('~') {
            self.accept('*');
        } else if !self.accept('=')
            && !self.last.is_some_and(|c| {
                is_letter_or_digit(c)
                    || c.is_whitespace()
                    || matches!(c, '(' | '`' | '\'' | '"' | '+' | '-')
            })
        {
            return Err(SqlObfuscationError::UnexpectedCharacter);
        }
        Ok(Kind::Other)
    }

    /// Reads what follows a `%`: a format parameter (`%s` or `%(name)s`), or nothing for a modulo.
    fn scan_percent(&mut self) -> Result<Kind, SqlObfuscationError> {
        let named = self.accept('(');
        if named {
            self.advance_past(")");
        }
        if self.last.is_some_and(is_letter) {
            self.advance();
            Ok(Kind::Literal)
        } else if named {
            Err(SqlObfuscationError::InvalidVariable)
        } else {
            Ok(Kind::Other)
        }
    }

    fn scan_dollar(&mut self) -> Result<Token<'a>, SqlObfuscationError> {
        if self.last.is_some_and(|c| c.is_ascii_digit()) {
            self.scan_number(false);
            return Ok(self.token(Kind::Literal));
        }
        if self.accept('?') {
            return Ok(self.token(Kind::Literal));
        }
        // An SQL Server identifier such as `$action`.
        if self.dbms == DbmsKind::Mssql && self.last.is_some_and(is_letter) {
            return self.scan_identifier();
        }
        let (body_start, body_end, end) = find_dollar_quote_end(self.s, self.start)
            .ok_or(SqlObfuscationError::UnterminatedDollarQuote)?;
        self.seek(end);
        if self.config.dollar_quoted_func
            && &self.s[self.start..body_start] == DOLLAR_QUOTED_FUNC_TAG
        {
            let body = &self.s[body_start..body_end];
            // Unlike the Agent, check for a misread backslash as in a whole query.
            let body = Tokenizer::new(body, self.literal_escapes, self.config, self.dbms)
                .obfuscate_checked(false);
            if let Ok(body) = body {
                return Ok(Token {
                    kind: Kind::Other,
                    text: Some(Cow::Owned(format!(
                        "{DOLLAR_QUOTED_FUNC_TAG}{body}{DOLLAR_QUOTED_FUNC_TAG}"
                    ))),
                });
            }
        }
        Ok(self.token(Kind::Literal))
    }

    /// Reads what follows a `{`. One that opens the query, as in `{call f(1)}`, or that is inside
    /// such a brace is kept. Any other becomes a value, up to its `}`.
    fn scan_brace(&mut self) -> Result<Kind, SqlObfuscationError> {
        // The Agent also takes a non-ASCII character after the `{` to mean that it doesn't open
        // the query.
        let opens_query = self.start == 0 && self.last.is_none_or(|c| c.is_ascii());
        if opens_query || self.curlys > 0 {
            if opens_query {
                let word = self.s[self.pos..].trim_start();
                let word = word.split(|c| !is_identifier_char(c)).next();
                self.in_call = word.is_some_and(|word| word.eq_ignore_ascii_case("call"));
            }
            self.curlys += 1;
            return Ok(Kind::Other);
        }
        // Unlike the Agent, a `}` in a string or a comment doesn't end the sequence, or the rest of
        // it would be read as SQL. Read what can start one as anywhere else.
        let start = self.start;
        loop {
            match self.last {
                None => return Err(SqlObfuscationError::UnterminatedEscapeSequence),
                // The Agent ends the sequence at the inner `}`, then rejects the outer one. Unlike
                // it, don't rely on finding the outer one.
                Some('{') => return Err(SqlObfuscationError::UnexpectedCharacter),
                Some('}') => {
                    self.advance();
                    // `scan` moved it to the last token inside the braces.
                    self.start = start;
                    return Ok(Kind::Literal);
                }
                Some(c) if is_letter(c) || "'\"`$-/".contains(c) => {
                    self.scan()?;
                }
                Some(_) => self.advance(),
            }
        }
    }
}

/// The Agent's `groupingFilter`. Writes repeated values, and repeated groups of values, once:
/// `(1, 2), (3, 4)` becomes `( ? )`.
#[derive(Default)]
struct GroupingFilter {
    /// Number of values in the current group.
    values: usize,
    /// Number of groups.
    groups: usize,
}

impl GroupingFilter {
    fn filter<'a>(&mut self, token: Token<'a>, last: Kind) -> Token<'a> {
        let Token { kind, text } = token;
        if (last == Kind::Char('(') && kind.is_filtered_groupable())
            || (kind == Kind::Char('(') && self.groups > 0)
        {
            self.groups += 1;
        }

        let starts_subquery = matches!(kind, Kind::Statement | Kind::Identifier);
        if self.groups > 0 && last == Kind::FilteredGroupableParenthesis && starts_subquery {
            // The dropped parenthesis opened a subquery, not another group of values.
            *self = Self::default();
            return Token {
                kind,
                text: text.map(|text| Cow::Owned(format!("( {text}"))),
            };
        }
        if kind.is_filtered_groupable() {
            self.values += 1;
            if self.values > 1 {
                return Token::dropped(kind.filtered_groupable());
            }
        } else if (self.values > 0 && kind == Kind::Char(',')) || self.groups > 1 {
            return Token::dropped(kind.filtered_groupable());
        } else if !matches!(kind, Kind::Char(',' | '(' | ')')) {
            *self = Self::default();
        }
        Token { kind, text }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{SqlObfuscationError as Error, obfuscate_sql};
    use super::Tokenizer;
    use crate::obfuscation_config::{DbmsKind, SqlConfig};

    #[track_caller]
    fn assert_with(config: &SqlConfig, dbms: DbmsKind, query: &str, expected: Result<&str, Error>) {
        assert_eq!(
            obfuscate_sql(query, config, dbms),
            expected.map(str::to_owned),
            "query: {query:?}, dbms: {dbms:?}, config: {config:?}"
        );
    }

    /// Checks `(query, expected)` pairs with the default configuration.
    #[track_caller]
    fn assert_all(dbms: DbmsKind, cases: &[(&str, Result<&str, Error>)]) {
        for &(query, expected) in cases {
            assert_with(&SqlConfig::default(), dbms, query, expected);
        }
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn rejects_what_the_agent_rejects() {
        let unexpected = Err(Error::UnexpectedCharacter);
        assert_all(
            DbmsKind::Generic,
            &[
                ("SELECT 'a", Err(Error::UnterminatedString)),
                ("SELECT \"a", Err(Error::UnterminatedString)),
                ("SELECT `a", Err(Error::UnterminatedString)),
                ("SELECT 'a\\", Err(Error::UnterminatedString)),
                ("SELECT q'[a", Err(Error::UnterminatedString)),
                ("SELECT q'", Err(Error::UnterminatedString)),
                ("SELECT $a$b", Err(Error::UnterminatedDollarQuote)),
                ("SELECT /* a", Err(Error::UnterminatedComment)),
                ("SELECT /*/", Err(Error::UnterminatedComment)),
                ("SELECT {a", Err(Error::UnterminatedEscapeSequence)),
                (" {call f(1)", Err(Error::UnterminatedEscapeSequence)),
                ("SELECT a }", unexpected),
                ("SELECT {a {b} }", unexpected),
                ("SELECT %(a)", Err(Error::InvalidVariable)),
                ("SELECT %(a", Err(Error::InvalidVariable)),
                ("SELECT :%b", Err(Error::InvalidBindVariable)),
                ("SELECT :", Err(Error::InvalidBindVariable)),
                ("SELECT a !* b", unexpected),
                ("SELECT a !", unexpected),
                ("SELECT a \\ b", unexpected),
                ("SELECT \u{1}", unexpected),
                ("SELECT 😀", unexpected),
                ("SELECT “a”", unexpected),
                ("SELECT ‘a’", unexpected),
                ("SELECT a AS [1] FROM t", Err(Error::InvalidBracketedAlias)),
                (
                    "SELECT a AS [select] FROM t",
                    Err(Error::InvalidBracketedAlias),
                ),
                ("AS", Err(Error::EmptyResult)),
                ("-- a", Err(Error::EmptyResult)),
            ],
        );
        assert_all(
            DbmsKind::Mssql,
            &[("SELECT [a FROM t", Err(Error::UnterminatedString))],
        );
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn accepts_similar_valid_sql() {
        assert_all(
            DbmsKind::Generic,
            &[
                ("{call f(1)}", Ok("{ call f ( ? ) }")),
                ("{call f(1)", Ok("{ call f ( ? )")),
                ("{", Ok("{")),
                ("SELECT {call f(1)}", Ok("SELECT ?")),
                ("SELECT a[1:2]", Ok("SELECT a [ ? :2 ]")),
                ("SELECT a[$1:]", Ok("SELECT a [ ? : ]")),
                ("SET a := 1", Ok("SET a := ?")),
                ("SELECT a !b", Ok("SELECT a ! b")),
                ("SELECT a AS [b c] FROM t", Ok("SELECT a FROM t")),
                ("SELECT %(a)s", Ok("SELECT ?")),
                ("SELECT $1_000", Ok("SELECT ?")),
                ("; x'AB'", Ok("x ?")),
                ("AS ; ?", Ok("?")),
                ("SELECT \" \"", Ok("SELECT \"\"")),
            ],
        );
        assert_all(
            DbmsKind::Mssql,
            &[
                ("SELECT [a]]b] FROM t", Ok("SELECT a]b FROM t")),
                ("SELECT [] FROM t", Ok("SELECT ]] FROM t")),
                ("SELECT [ ] FROM t", Ok("SELECT ]] FROM t")),
            ],
        );
        assert_all(DbmsKind::Postgresql, &[("SELECT @a", Ok("SELECT @ a"))]);
    }

    /// The Agent takes one NUL after a token for a blank, but not at the start or after another
    /// character that is not part of a token.
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn accepts_a_nul_only_after_a_token() {
        let unexpected = Err(Error::UnexpectedCharacter);
        assert_all(
            DbmsKind::Generic,
            &[
                ("a\0b", Ok("a b")),
                ("a\0", Ok("a")),
                ("SELECT 'a\0b'", Ok("SELECT ?")),
                ("\0a", unexpected),
                ("a\0\0b", unexpected),
                ("a \0b", unexpected),
            ],
        );
    }

    /// These options only apply to the other modes, as in the Agent.
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn ignores_options_of_the_other_modes() {
        let config = SqlConfig {
            keep_null: true,
            keep_boolean: true,
            keep_json_path: true,
            ..Default::default()
        };
        for (dbms, expected) in [
            (DbmsKind::Generic, "SELECT ? a, ? b ? > ? c ? > > ?"),
            (DbmsKind::Postgresql, "SELECT ? a, ? b -> ? c ->> ?"),
        ] {
            assert_with(
                &config,
                dbms,
                "SELECT NULL, a, TRUE, b -> 'x', c ->> 'y'",
                Ok(expected),
            );
        }
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn retries_with_the_other_reading() {
        assert_all(
            DbmsKind::Generic,
            &[
                ("a = 'C:\\' AND b = 'hunter2'", Ok("a = ? AND b = ?")),
                ("a = 'it\\'s'", Ok("a = ?")),
                ("a = 'say \\' hunter2'", Ok("a = ?")),
                ("a = \"x\\\" = hunter2\"", Ok("a = ?")),
                // Only the second reading sees no comment.
                (
                    "a = 'C:\\', b = '; hunter2', c = '--'",
                    Ok("a = ? b = ? c = ?"),
                ),
                // Without an escaped quote, both readings end each string at the same place.
                ("a = 'C:\\\\' AND \"b\\n\" = 1 -- c", Ok("a = ? AND bn = ?")),
            ],
        );
    }

    /// A string that ends right before a word or a value shows that a backslash was misread.
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn rejects_a_reading_that_ends_a_string_before_a_word() {
        assert_all(
            DbmsKind::Generic,
            &[
                ("a = 'it\\'s hunter2' -- it's", Ok("a = ?")),
                (
                    "a = 'it\\'s hunter2' AND b = 'cut",
                    Err(Error::UnterminatedString),
                ),
                (
                    "a = 'C:\\' AND b = 'hunter2' -- it's",
                    Ok("a = ? AND b = ?"),
                ),
                (
                    "a = 'C:\\' AND b = '{\"k\": \"hunter2\"}' -- it's",
                    Ok("a = ? AND b = ?"),
                ),
                (
                    "a = 'C:\\' AND b = 'hunter2' AND c = 'cut",
                    Err(Error::AmbiguousBackslash),
                ),
                (
                    "a = 'C:\\' AND b = 'hunter2 --' -- end",
                    Ok("a = ? AND b = ?"),
                ),
                (
                    "UPDATE t SET a = 'O\\'Brien', b = 'Apt #5' WHERE id = 1 -- end",
                    Ok("UPDATE t SET a = ? b = ? WHERE id = ?"),
                ),
            ],
        );
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn rejects_ambiguous_backslash() {
        assert_all(
            DbmsKind::Generic,
            &[
                (
                    "a = 'C:\\' AND b = ' hunter2 --' -- end",
                    Err(Error::AmbiguousBackslash),
                ),
                (
                    "a = 'C:\\' AND b = ' hunter2' -- it's",
                    Err(Error::AmbiguousBackslash),
                ),
            ],
        );
    }

    /// See DataDog/datadog-agent#63888.
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn retries_func_body() {
        for (keep_sql_alias, query, expected) in [
            (
                false,
                "DO $func$ BEGIN UPDATE t SET dir = 'C:\\', token = 'hunter2', note = '--'; END $func$",
                "DO $func$BEGIN UPDATE t SET dir = ? token = ? note = ? END$func$",
            ),
            (
                true,
                "CREATE FUNCTION f() RETURNS void AS $func$ BEGIN UPDATE t SET dir = 'C:\\', token = 'hunter2', note = '--'; END $func$ LANGUAGE plpgsql",
                "CREATE FUNCTION f ( ) RETURNS void AS $func$BEGIN UPDATE t SET dir = ? token = ? note = ? END$func$ LANGUAGE plpgsql",
            ),
            (
                false,
                "DO $func$ BEGIN UPDATE t SET token = 'hunter2'; -- rotate\nEND $func$",
                "DO $func$BEGIN UPDATE t SET token = ? END$func$",
            ),
            (
                false,
                "DO $func$ BEGIN UPDATE t SET dir = 'C:\\' -- x', token = 'hunter2' -- y\nEND $func$",
                "DO ?",
            ),
            // A body that can't be read, or that is empty, is a value.
            (false, "DO $func$ SELECT 'a $func$", "DO ?"),
            (false, "DO $func$ SELECT 'C:\\' $func$", "DO ?"),
            (false, "DO $func$ $func$", "DO ?"),
        ] {
            let config = SqlConfig {
                dollar_quoted_func: true,
                keep_sql_alias,
                ..Default::default()
            };
            assert_with(&config, DbmsKind::Generic, query, Ok(expected));
        }
    }

    /// See DataDog/datadog-agent#63890 for the comments after `=`.
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn looks_past_a_comment_before_a_value() {
        assert_all(
            DbmsKind::Generic,
            &[
                (
                    "UPDATE users SET password = /* rotated */ \"hunter2\" WHERE id = 1",
                    Ok("UPDATE users SET password = ? WHERE id = ?"),
                ),
                (
                    "UPDATE users SET token = /**/\"hunter2\" WHERE id = 1",
                    Ok("UPDATE users SET token = ? WHERE id = ?"),
                ),
                (
                    "UPDATE users SET token = /* a */ -- b\n \"hunter2\" WHERE id = 1",
                    Ok("UPDATE users SET token = ? WHERE id = ?"),
                ),
                ("SAVEPOINT /* a */ \"hunter2\"", Ok("SAVEPOINT ?")),
                (
                    "SELECT a AS /* hunter2 */ b FROM t",
                    Ok("SELECT a b FROM t"),
                ),
            ],
        );
        let config = SqlConfig {
            keep_sql_alias: true,
            ..Default::default()
        };
        assert_with(
            &config,
            DbmsKind::Generic,
            "SELECT a AS /* hunter2 */ b FROM t",
            Ok("SELECT a AS b FROM t"),
        );
    }

    /// Only punctuation and comments can come between a `=` and its double-quoted value.
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn looks_past_punctuation_before_a_value() {
        assert_all(
            DbmsKind::Generic,
            &[
                ("a = (\"hunter2\")", Ok("a = ( ? )")),
                ("a = ((\"hunter2\"))", Ok("a = ( ( ? ) )")),
                ("a = [\"hunter2\"]", Ok("a = [ ? ]")),
                ("a = -\"5\"", Ok("a = - ?")),
                ("a = +\"5\"", Ok("a = + ?")),
                ("a = !\"5\"", Ok("a = ! ?")),
                ("a = ~\"5\"", Ok("a = ~ ?")),
                ("a = @\"hunter2\"", Ok("a = @ ?")),
                ("a = (-\"5\")", Ok("a = ( - ? )")),
                ("a = /* b */ ( -- c\n \"hunter2\")", Ok("a = ( ? )")),
                // Only the first value is known to be one.
                ("a = (\"b\", \"c\")", Ok("a = ( ? c )")),
                ("a = (1, \"c\")", Ok("a = ( ? c )")),
                // A word ends the search.
                ("a = (SELECT \"id\" FROM u)", Ok("a = ( SELECT id FROM u )")),
                ("a = (ARRAY[\"c\"])", Ok("a = ( ARRAY [ c ] )")),
                ("a = f(\"c\")", Ok("a = f ( c )")),
                ("a = b AND \"c\" > 1", Ok("a = b AND c > ?")),
            ],
        );
        assert_all(
            DbmsKind::Mssql,
            &[
                ("a = (\"hunter2\")", Ok("a = ( ? )")),
                ("a = ([b] + 1)", Ok("a = ( b + ? )")),
                ("a = [b]", Ok("a = ?")),
            ],
        );
        assert_all(DbmsKind::Postgresql, &[("a = @\"hunter2\"", Ok("a = @ ?"))]);
    }

    /// See DataDog/datadog-agent#63892.
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn lone_hash_does_not_hide_a_quote() {
        assert_all(
            DbmsKind::Mssql,
            &[
                (
                    "select * from files where path = 'C:\\' and token = 'hunter2' and REPLACE(code, '#', '') = 'abc'",
                    Ok(
                        "select * from files where path = ? and token = ? and REPLACE ( code, ? ) = ?",
                    ),
                ),
                ("SELECT #'hunter2'", Ok("SELECT # ?")),
                ("a #> b", Ok("a # > b")),
                ("SELECT * FROM #t JOIN ##t", Ok("SELECT * FROM #t JOIN ##t")),
            ],
        );
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn empty_hash_comment_ends_on_its_line() {
        assert_all(
            DbmsKind::Generic,
            &[
                ("SELECT a #\nFROM t", Ok("SELECT a FROM t")),
                ("SELECT 1 #\n, 'it\nhunter2' -- it's", Ok("SELECT ?, ?")),
            ],
        );
    }

    /// Whatever can hold a quote or a brace is read in `{...}` as it is anywhere else.
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn quoted_brace_does_not_end_an_escape_sequence() {
        for quoted in [
            "'it''s }'",
            "\"it's }\"",
            "`it's }`",
            "q'[it's }]'",
            "NQ'{it's }}'",
            "$$it's }$$",
            "$a$it's }$a$",
            "/* it's } */ 1",
            "1 -- it's }\n",
            "1 // it's }\n",
            "1 # it's }\n",
        ] {
            let query = format!("SELECT {{fn f({quoted})}} = '{{a}}' AND b = 'hunter2 -- x'");
            assert_all(
                DbmsKind::Generic,
                &[(query.as_str(), Ok("SELECT ? = ? AND b = ?"))],
            );
        }
        assert_all(
            DbmsKind::Generic,
            &[
                (
                    "INSERT INTO t VALUES ({'k':'a}hunter2'}) -- it's",
                    Ok("INSERT INTO t VALUES ( ? )"),
                ),
                // An error is safer than looking for the end of these.
                (
                    "SELECT {fn f(1) # b}",
                    Err(Error::UnterminatedEscapeSequence),
                ),
                ("SELECT {a $b}", Err(Error::UnterminatedDollarQuote)),
                ("SELECT {a {b}", Err(Error::UnexpectedCharacter)),
            ],
        );
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn escape_sequence_token_spans_its_braces() {
        let sequence = "{fn f('a', b)}";
        let query = format!("SELECT {sequence} FROM t");
        let config = SqlConfig::default();
        let mut tokenizer = Tokenizer::new(&query, false, &config, DbmsKind::Generic);
        for expected in ["SELECT", sequence, "FROM"] {
            let token = tokenizer.scan().unwrap().unwrap();
            assert_eq!(token.text.as_deref(), Some(expected));
        }
    }

    /// A query can be a JSON document, where a double-quoted string is a value.
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn masks_strings_in_a_brace_that_opens_the_query() {
        for dbms in [DbmsKind::Generic, DbmsKind::Mssql] {
            assert_all(
                dbms,
                &[
                    ("{\"password\": \"hunter2\"}", Ok("{ ? : ? }")),
                    (
                        "{\"a\": {\"b\": [\"c\"]}}",
                        Ok(if dbms == DbmsKind::Mssql {
                            "{ ? : { ? : ? } }"
                        } else {
                            "{ ? : { ? : [ ? ] } }"
                        }),
                    ),
                    // The names of a call are kept, and what follows the brace is read as usual.
                    ("{call \"a\".\"b\"(1)}", Ok("{ call a . b ( ? ) }")),
                    ("{ CALL \"a\"(1)}", Ok("{ CALL a ( ? ) }")),
                    (
                        "{call f({fn g(\"hunter2\")})}",
                        Ok("{ call f ( { fn g ( ? ) } ) }"),
                    ),
                    ("{call}", Ok("{ call }")),
                    // Only the whole word `call` makes it a call.
                    ("{caller \"a\"}", Ok("{ caller ? }")),
                    ("{call_a \"b\"}", Ok("{ call_a ? }")),
                    ("{call$a \"b\"}", Ok("{ call$a ? }")),
                    ("{call#a \"b\"}", Ok("{ call#a ? }")),
                    ("{call@a \"b\"}", Ok("{ call@a ? }")),
                    ("{call.a \"b\"}", Ok("{ call.a ? }")),
                    ("{call*a \"b\"}", Ok("{ call*a ? }")),
                    ("{call1 \"b\"}", Ok("{ call1 ? }")),
                    ("{a} \"b\"", Ok("{ a } b")),
                ],
            );
        }
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn minus_dot_does_not_hide_a_quote() {
        assert_all(
            DbmsKind::Generic,
            &[
                ("SELECT -.'hunter2'", Ok("SELECT - . ?")),
                ("SELECT -.x", Ok("SELECT - . x")),
                ("SELECT -.5", Ok("SELECT ?")),
            ],
        );
    }

    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn reads_non_ascii_identifiers() {
        assert_all(
            DbmsKind::Generic,
            &[
                ("SELECT का FROM t", Ok("SELECT का FROM t")),
                // `ſ` is an `S` in the Agent, regardless of case.
                ("ſavepoint x", Ok("ſavepoint x")),
            ],
        );
    }

    /// A line of `sql_default_mode_go_parity.jsonl`.
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct GoParityCase {
        input: String,
        /// What the Agent returns for each key of `go_parity_configs`. `null` is an error. A key
        /// is left out when the result is the same as for `default`.
        go: std::collections::HashMap<String, Option<String>>,
    }

    /// `(key, configuration, dbms)` for each configuration the Agent was run with.
    fn go_parity_configs() -> [(&'static str, SqlConfig, DbmsKind); 6] {
        let default = SqlConfig::default;
        [
            ("default", default(), DbmsKind::Generic),
            (
                "dollar_quoted_func",
                SqlConfig {
                    dollar_quoted_func: true,
                    ..default()
                },
                DbmsKind::Generic,
            ),
            (
                "replace_digits",
                SqlConfig {
                    replace_digits: true,
                    ..default()
                },
                DbmsKind::Generic,
            ),
            (
                "keep_sql_alias",
                SqlConfig {
                    keep_sql_alias: true,
                    ..default()
                },
                DbmsKind::Generic,
            ),
            ("mssql", default(), DbmsKind::Mssql),
            ("postgresql", default(), DbmsKind::Postgresql),
        ]
    }

    const NO_DBMS: &[&str] = &[
        "default",
        "dollar_quoted_func",
        "replace_digits",
        "keep_sql_alias",
    ];
    const ALL: &[&str] = &[
        "default",
        "dollar_quoted_func",
        "replace_digits",
        "keep_sql_alias",
        "mssql",
        "postgresql",
    ];

    // Why we differ from the Agent.
    const LONE_HASH: &str = "a `#` that doesn't start a name would hide a quote after it";
    const QUOTE_BEFORE_WORD: &str =
        "a string that ends right before a word or a value shows that a backslash was misread";
    const AMBIGUOUS: &str = "the wrong reading of a backslash would show a string";
    const FUNC_BODY: &str = "a misread backslash would show a string in a `$func$` body";
    const COMMENT_BEFORE_VALUE: &str = "a comment would show the value after it, or itself";
    const PUNCTUATION: &str = "a double-quoted string after `=` and punctuation can be a value";
    const EMPTY_HASH_COMMENT: &str =
        "an empty `#` comment would drop the next line, which may hold a quote";
    const QUOTED_BRACE: &str =
        "a quote or a brace in a string, a comment or a nested brace would show a string";
    const JSON_DOCUMENT: &str = "a double-quoted string in a JSON document is a value";
    const MINUS_DOT: &str = "`-.` would drop a quote after it; no valid SQL has it";
    const ALPHABETIC: &str = "combining vowel signs are part of an identifier";
    const ASCII_CASE: &str = "`ſ` is not a letter of a keyword; no valid SQL has it";
    const DOLLAR_TAG: &str = "the closing tag is compared on whole characters, not on bytes";

    /// Where we differ from the Agent on purpose: `(input, config keys, our output, reason)`.
    #[rustfmt::skip]
    #[allow(clippy::type_complexity)]
    const GO_PARITY_EXCEPTIONS: &[(&str, &[&str], Option<&str>, &str)] = &[
        ("select users.custom #- '{a,b}' from users", &["mssql"], Some("select users.custom # - ? from users"), LONE_HASH),
        ("select users.custom #> '{a,b}' from users", &["mssql"], Some("select users.custom # > ? from users"), LONE_HASH),
        ("select users.custom #>> '{a,b}' from users", &["mssql"], Some("select users.custom # > > ? from users"), LONE_HASH),
        ("select users.custom #> ? from users", &["mssql"], Some("select users.custom # > ? from users"), LONE_HASH),
        ("select users.custom #>> ? from users", &["mssql"], Some("select users.custom # > > ? from users"), LONE_HASH),
        ("select users.custom #- ? from users", &["mssql"], Some("select users.custom # - ? from users"), LONE_HASH),
        ("select * from files where path = 'C:\\' and token = 'hunter2' and REPLACE(code, '#', '') = 'abc'", &["mssql"], Some("select * from files where path = ? and token = ? and REPLACE ( code, ? ) = ?"), LONE_HASH),
        ("SELECT #'hunter2'", &["mssql"], Some("SELECT # ?"), LONE_HASH),
        ("a #> b", &["mssql"], Some("a # > b"), LONE_HASH),
        ("a #>> b", &["mssql"], Some("a # > > b"), LONE_HASH),
        ("a #- b", &["mssql"], Some("a # - b"), LONE_HASH),
        ("SELECT a #\nFROM t", &["mssql"], Some("SELECT a # FROM t"), LONE_HASH),
        ("SELECT 1 #\n, 'it\nhunter2' -- it's", &["mssql"], Some("SELECT ? #, ?"), LONE_HASH),
        ("{\"Plan\": {\"Node Type\": \"Seq Scan\", \"Relation Name\": \"users\", \"Total Cost\": 10.50}}", ALL, Some("{ ? : { ? : ? : ? : ? } }"), JSON_DOCUMENT),
        ("{\"Plan\": {\"Node Type\": \"Index Scan\", \"Index Name\": \"users_pkey\", \"Filter\": \"(id = 42)\"}}", ALL, Some("{ ? : { ? : ? : ? : ? } }"), JSON_DOCUMENT),
        ("{\"Plan\": {\"Node Type\": \"Hash Join\", \"Hash Cond\": \"(u.id = o.user_id)\"}}", ALL, Some("{ ? : { ? : ? : ? } }"), JSON_DOCUMENT),
        ("{\"Plan\": null}", ALL, Some("{ ? : ? }"), JSON_DOCUMENT),
        ("{\"Plan\": {\"Filter\": \"((status)::text = 'active'::text)\", \"Rows\": 1000}}", ALL, Some("{ ? : { ? : ? : ? } }"), JSON_DOCUMENT),
        ("{\"Plan\": {\"Output\": [\"id\", \"name\", \"email\"], \"Total Cost\": 123.45}}", &["default", "dollar_quoted_func", "replace_digits", "keep_sql_alias", "postgresql"], Some("{ ? : { ? : [ ? ], ? : ? } }"), JSON_DOCUMENT),
        ("{\"Plan\": {\"Output\": [\"id\", \"name\", \"email\"], \"Total Cost\": 123.45}}", &["mssql"], Some("{ ? : { ? : ? : ? } }"), JSON_DOCUMENT),
        ("{\"Plan\": {\"Node Type\": \"Aggregate\", \"Group Key\": [\"user_id\"], \"Filter\": \"(count(*) > 10)\"}}", &["default", "dollar_quoted_func", "replace_digits", "keep_sql_alias", "postgresql"], Some("{ ? : { ? : ? : [ ? ], ? : ? } }"), JSON_DOCUMENT),
        ("{\"Plan\": {\"Node Type\": \"Aggregate\", \"Group Key\": [\"user_id\"], \"Filter\": \"(count(*) > 10)\"}}", &["mssql"], Some("{ ? : { ? : ? : ? : ? } }"), JSON_DOCUMENT),
        ("{\"Plan\": {\"Node Type\": \"Index Scan\", \"Total Cost\": 123.45, \"Rows\": 1000}}", ALL, Some("{ ? : { ? : ? : ? : ? } }"), JSON_DOCUMENT),
        ("{\"Plan\": {\"Filter\": \"((status)::text = 'active'::text)\"}}", ALL, Some("{ ? : { ? : ? } }"), JSON_DOCUMENT),
        ("{\"password\": \"hunter2\"}", ALL, Some("{ ? : ? }"), JSON_DOCUMENT),
        ("{call f({fn g(\"hunter2\")})}", ALL, Some("{ call f ( { fn g ( ? ) } ) }"), JSON_DOCUMENT),
        ("{? = call \"a\"(1)}", ALL, Some("{ ? = call ? ( ) }"), JSON_DOCUMENT),
        ("SELECT * FROM t WHERE a = 'it\\'s hunter2' -- it's", ALL, Some("SELECT * FROM t WHERE a = ?"), QUOTE_BEFORE_WORD),
        ("SELECT * FROM t WHERE a = 'it\\'s hunter2' AND b = 'cut", ALL, None, QUOTE_BEFORE_WORD),
        ("SELECT * FROM t WHERE a = 'C:\\' AND b = 'hunter2' -- it's", ALL, Some("SELECT * FROM t WHERE a = ? AND b = ?"), QUOTE_BEFORE_WORD),
        ("SELECT * FROM t WHERE a = 'C:\\' AND b = '{\"k\": \"hunter2\"}' -- it's", ALL, Some("SELECT * FROM t WHERE a = ? AND b = ?"), QUOTE_BEFORE_WORD),
        ("SELECT * FROM t WHERE a = 'C:\\' AND b = 'hunter2' AND c = 'cut", ALL, None, QUOTE_BEFORE_WORD),
        ("SELECT * FROM t WHERE a = 'C:\\' AND b = 'hunter2 --' -- end", ALL, Some("SELECT * FROM t WHERE a = ? AND b = ?"), QUOTE_BEFORE_WORD),
        ("SELECT * FROM t WHERE a = 'O\\'Brien'AND b = 1", ALL, None, QUOTE_BEFORE_WORD),
        ("SELECT * FROM t WHERE a = 'C:\\' AND b = ' hunter2 --' -- end", ALL, None, AMBIGUOUS),
        ("SELECT * FROM t WHERE a = 'C:\\' AND b = ' hunter2' -- it's", ALL, None, AMBIGUOUS),
        ("DO $func$ BEGIN UPDATE t SET dir = 'C:\\' -- x', token = 'hunter2' -- y\nEND $func$", &["mssql"], None, AMBIGUOUS),
        ("DO $func$ BEGIN UPDATE t SET dir = 'C:\\', token = 'hunter2', note = '--'; END $func$", &["dollar_quoted_func"], Some("DO $func$BEGIN UPDATE t SET dir = ? token = ? note = ? END$func$"), FUNC_BODY),
        ("DO $func$ BEGIN UPDATE t SET dir = 'C:\\' -- x', token = 'hunter2' -- y\nEND $func$", &["dollar_quoted_func"], Some("DO ?"), FUNC_BODY),
        ("UPDATE users SET password = /* rotated */ \"hunter2\" WHERE id = 1", ALL, Some("UPDATE users SET password = ? WHERE id = ?"), COMMENT_BEFORE_VALUE),
        ("SAVEPOINT /* a */ \"hunter2\"", ALL, Some("SAVEPOINT ?"), COMMENT_BEFORE_VALUE),
        ("SELECT a AS /* hunter2 */ b FROM t", &["keep_sql_alias"], Some("SELECT a AS b FROM t"), COMMENT_BEFORE_VALUE),
        ("SELECT a #\nFROM t", NO_DBMS, Some("SELECT a FROM t"), EMPTY_HASH_COMMENT),
        ("SELECT 1 #\n, 'it\nhunter2' -- it's", NO_DBMS, Some("SELECT ?, ?"), EMPTY_HASH_COMMENT),
        ("INSERT INTO t VALUES ({'k': 'a}hunter2'}) -- it's", ALL, Some("INSERT INTO t VALUES ( ? )"), QUOTED_BRACE),
        ("SELECT * FROM t WHERE {fn f(q'[it's]')} = '{a}' AND b = 'hunter2 -- x'", &["mssql", "postgresql"], None, QUOTED_BRACE),
        ("SELECT {fn f(nq'{it's }}')} = 'x'", NO_DBMS, Some("SELECT ? = ?"), QUOTED_BRACE),
        ("SELECT {fn f($$it's }$$)} = 'x'", ALL, Some("SELECT ? = ?"), QUOTED_BRACE),
        ("SELECT {fn f($a$it's }$a$)} = 'x'", &["default", "dollar_quoted_func", "replace_digits", "keep_sql_alias", "postgresql"], Some("SELECT ? = ?"), QUOTED_BRACE),
        ("SELECT {fn f(`it's }`)} = 'x'", ALL, Some("SELECT ? = ?"), QUOTED_BRACE),
        ("SELECT {fn f(/* it's } */ 1)} = 'x'", ALL, Some("SELECT ? = ?"), QUOTED_BRACE),
        ("SELECT {fn f(1) -- it's }\n} = 'x'", ALL, Some("SELECT ? = ?"), QUOTED_BRACE),
        ("SELECT {fn f(1) # it's }\n} = 'x'", NO_DBMS, Some("SELECT ? = ?"), QUOTED_BRACE),
        ("SELECT {a # b}", NO_DBMS, None, QUOTED_BRACE),
        ("SELECT {a $b}", &["default", "dollar_quoted_func", "replace_digits", "keep_sql_alias", "postgresql"], None, QUOTED_BRACE),
        ("SELECT {a {b}", ALL, None, QUOTED_BRACE),
        ("SELECT -.'hunter2'", ALL, Some("SELECT - . ?"), MINUS_DOT),
        ("SELECT -.x", ALL, Some("SELECT - . x"), MINUS_DOT),
        ("SELECT का FROM t", ALL, Some("SELECT का FROM t"), ALPHABETIC),
        ("ſavepoint x", ALL, Some("ſavepoint x"), ASCII_CASE),
        ("SELECT $a$ hunterĤaĤ x $a$", &["default", "dollar_quoted_func", "replace_digits", "keep_sql_alias", "postgresql"], Some("SELECT ?"), DOLLAR_TAG),
        ("UPDATE t SET a = (\"hunter2\") WHERE id = 1", ALL, Some("UPDATE t SET a = ( ? ) WHERE id = ?"), PUNCTUATION),
        ("SELECT * FROM t WHERE a = [\"hunter2\"]", &["default", "dollar_quoted_func", "replace_digits", "keep_sql_alias", "postgresql"], Some("SELECT * FROM t WHERE a = [ ? ]"), PUNCTUATION),
        ("UPDATE t SET a = -\"5\"", ALL, Some("UPDATE t SET a = - ?"), PUNCTUATION),
        ("SELECT * FROM t WHERE a = @\"hunter2\"", ALL, Some("SELECT * FROM t WHERE a = @ ?"), PUNCTUATION),
        ("SELECT * FROM t WHERE a = ( /* b */ \"hunter2\")", ALL, Some("SELECT * FROM t WHERE a = ( ? )"), PUNCTUATION),
        ("SELECT * FROM t WHERE a = (\"b\", \"c\")", ALL, Some("SELECT * FROM t WHERE a = ( ? c )"), PUNCTUATION),
    ];

    /// Compares us with the Agent's `pkg/obfuscate` at datadog-agent commit 8c167577. The inputs
    /// are the string constants of its SQL tests, and queries that cover each error and each
    /// deliberate difference.
    #[cfg_attr(miri, ignore = "pure sql string obfuscation; no unsafe in path")]
    #[test]
    fn matches_go() {
        let cases: Vec<GoParityCase> =
            include_str!("../../tests/data/sql_default_mode_go_parity.jsonl")
                .lines()
                .map(|line| {
                    serde_json::from_str(line).unwrap_or_else(|err| panic!("{line}: {err}"))
                })
                .collect();
        let configs = go_parity_configs();
        let mut errors = Vec::new();
        let mut exceptions_seen = 0;
        for GoParityCase { input, go } in &cases {
            for key in go.keys() {
                if !ALL.contains(&key.as_str()) {
                    errors.push(format!("{input:?}: unknown config {key:?}"));
                }
            }
            for (key, config, dbms) in &configs {
                let Some(go) = go.get(*key).or_else(|| go.get("default")) else {
                    errors.push(format!("{input:?}: no result for {key:?}"));
                    continue;
                };
                let exception = GO_PARITY_EXCEPTIONS
                    .iter()
                    .find(|(i, keys, _, _)| i == input && keys.contains(key));
                let want = exception.map_or(go.as_deref(), |&(_, _, ours, _)| ours);
                if exception.is_some() {
                    exceptions_seen += 1;
                    if want == go.as_deref() {
                        errors.push(format!(
                            "{input:?}: exception for {key:?} matches the Agent"
                        ));
                    }
                }
                let got = obfuscate_sql(input, config, *dbms);
                if got.as_deref().ok() != want {
                    errors.push(format!(
                        "{key}: {input:?}\n  expected {want:?}\n  got      {got:?}"
                    ));
                }
            }
        }
        let exceptions: usize = GO_PARITY_EXCEPTIONS
            .iter()
            .map(|(_, keys, _, _)| keys.len())
            .sum();
        assert_eq!(exceptions_seen, exceptions, "exceptions without a result");
        assert!(errors.is_empty(), "{}", errors.join("\n"));
    }
}
