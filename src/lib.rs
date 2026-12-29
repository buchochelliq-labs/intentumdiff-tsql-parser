//! T-SQL parser plugin, full-parse mode.
//!
//! This compact dialect parser handles query/procedure level structure without
//! requiring a host tree-sitter package.

use intentumdiff_plugin_sdk::tree::{SemanticNode, SemanticNodeBuilder};

wit_bindgen::generate!({
    path: "wit/plugin.wit",
    world: "parser-plugin",
});

use crate::exports::intentdiff::plugin::parser::ExamplePair;
use crate::exports::intentdiff::plugin::parser::Guest;
use crate::exports::intentdiff::plugin::parser::LanguageInfoRecord;
use crate::exports::intentdiff::plugin::parser::ParserMode;

const PLUGIN_METADATA: &str = include_str!("../plugin_metadata.info");

fn language_info_for(ids: Vec<String>) -> Vec<LanguageInfoRecord> {
    let metadata = intentumdiff_plugin_sdk::metadata::parse_plugin_metadata(PLUGIN_METADATA);
    ids.into_iter()
        .map(|language_id| {
            let info = metadata.language_or_default(&language_id);
            LanguageInfoRecord {
                language_id: info.language_id,
                language_name: info.language_name,
                language_short_name: info.language_short_name,
                monaco_language: info.monaco_language,
                default_filename: info.default_filename,
                language_file_extensions: info.language_file_extensions,
                author: metadata.author().to_string(),
                plugin_version: metadata.plugin_version().to_string(),
                last_updated: metadata.last_updated().to_string(),
            }
        })
        .collect()
}

struct TsqlParser;

/// The code of a script for a look at its dialect: words in upper case and single signs, one list
/// for each line. Comments, the text of strings and names in quotes say nothing about it and are
/// left out, but for the signs around them.
/// `None` for a sign that the script is for another database: a string in `$$` (PostgreSQL,
/// Snowflake) or a name in backticks (MySQL, BigQuery).
fn code_lines(content: &str) -> Option<Vec<Vec<String>>> {
    let mut lines: Vec<Vec<String>> = vec![Vec::new()];
    let mut rest = content;
    while let Some(c) = rest.chars().next() {
        let after = &rest[c.len_utf8()..];
        if rest.starts_with("--") {
            rest = &rest[rest.find('\n').unwrap_or(rest.len())..];
        } else if rest.starts_with("/*") || c == '\'' {
            let (text, tail) = if c == '\'' {
                let end = after.find('\'').unwrap_or(after.len());
                (&after[..end], after.get(end + 1..).unwrap_or(""))
            } else {
                rest.split_at(comment_end(rest))
            };
            if c == '\'' {
                lines.last_mut()?.push("'".to_string());
            }
            // A line that starts inside a comment or a string does not start with code.
            if text.contains('\n') {
                lines.push(vec![String::new()]);
            }
            rest = tail;
        } else if let Some(len) = quoted_name(&content[..content.len() - rest.len()], rest) {
            let close = if c == '[' { "]" } else { "\"" };
            lines.last_mut()?.extend([c.to_string(), "a name".to_string(), close.to_string()]);
            rest = &rest[len..];
        } else if rest.starts_with("$$") || c == '`' {
            return None;
        } else if c == '\n' {
            lines.push(Vec::new());
            rest = after;
        } else {
            let is_word = |c: char| c.is_alphanumeric() || matches!(c, '_' | '@' | '#' | '$');
            let len = rest.find(|c| !is_word(c)).unwrap_or(rest.len()).max(c.len_utf8());
            if !c.is_whitespace() {
                lines.last_mut()?.push(rest[..len].to_uppercase());
            }
            rest = &rest[len..];
        }
    }
    Some(lines)
}

/// The length of the block comment that *text* starts with. One comment can hold another.
fn comment_end(text: &str) -> usize {
    let mut depth = 0;
    let mut at = 0;
    while let Some(sign) = text[at..].find(['/', '*']).map(|n| at + n) {
        at = sign + 2;
        if text[sign..].starts_with("/*") {
            depth += 1;
        } else if text[sign..].starts_with("*/") {
            depth -= 1;
            if depth == 0 {
                return at;
            }
        } else {
            at = sign + 1;
        }
    }
    text.len()
}

/// The length of the name in quotes that *text* starts with: `"a ""b"" c"` or `[a--b]`, on one line.
/// A `[` right after a word or another index, and one around a list or a string, is an array.
fn quoted_name(before: &str, text: &str) -> Option<usize> {
    let close = match text.chars().next()? {
        '"' => '"',
        '[' if !before.ends_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | ']' | ')')) => ']',
        _ => return None,
    };
    let mut at = 1;
    loop {
        at += text[at..].find([close, '\n']).filter(|n| text[at + n..].starts_with(close))? + 1;
        if !text[at..].starts_with(close) {
            break;
        }
        at += 1;
    }
    let name = &text[1..at - 1];
    let is_array = close == ']' && (name.contains(',') || name.trim_start().starts_with(['\'', '"', '[']));
    (!name.is_empty() && !is_array).then_some(at)
}

/// Whether a `.sql` script is for SQL Server. Each of these forms is an error in Oracle,
/// PostgreSQL, MySQL and SQLite.
fn is_transact_sql(content: &str) -> bool {
    const FUNCTIONS: &[&str] = &[
        "@@CURSOR_ROWS", "@@DBTS", "@@ERROR", "@@FETCH_STATUS", "@@IDENTITY", "@@LOCK_TIMEOUT", "@@MICROSOFTVERSION",
        "@@NESTLEVEL", "@@OPTIONS", "@@PROCID", "@@ROWCOUNT", "@@SERVERNAME", "@@SERVICENAME", "@@SPID", "@@TRANCOUNT",
    ];
    const WORDS: &[&str] = &["NONCLUSTERED", "RAISERROR", "SYSNAME", "SYSDATETIMEOFFSET", "SYSUTCDATETIME", "XACT_STATE"];
    const OPTIONS: &[&str] = &["ANSI_NULLS", "ANSI_PADDING", "IDENTITY_INSERT", "NOCOUNT", "QUOTED_IDENTIFIER", "XACT_ABORT"];
    const BEFORE_A_NAME: &[&str] = &[
        "ALTER", "DATABASE", "EXEC", "EXECUTE", "EXISTS", "FROM", "INDEX", "INTO", "JOIN", "ON", "PROC", "PROCEDURE",
        "SCHEMA", "TABLE", "TRIGGER", "TYPE", "UPDATE", "USE", "VIEW",
    ];
    let Some(lines) = code_lines(content) else {
        return false;
    };
    // The end of a batch, on a line of its own: `GO`, `GO 5`
    let ends_batch = |line: &Vec<String>| match line.as_slice() {
        [go] => go == "GO",
        [go, count] => go == "GO" && count.bytes().all(|b| b.is_ascii_digit()),
        _ => false,
    };
    if lines.iter().any(ends_batch) {
        return true;
    }
    let words: Vec<&str> = lines.iter().flatten().map(String::as_str).filter(|word| !word.is_empty()).collect();
    (0..words.len()).any(|at| {
        let next = |n: usize| words.get(at + n).copied().unwrap_or("");
        match words[at] {
            "DECLARE" => next(1).starts_with('@') && !next(1).starts_with("@@"),
            "BEGIN" => matches!(next(1), "TRY" | "CATCH" | "TRAN"),
            "SET" => is_in(OPTIONS, next(1)),
            "EXEC" | "EXECUTE" => next(1).starts_with("SP_") || next(1).starts_with("XP_") || next(1).starts_with('@'),
            "CREATE" => next(1) == "OR" && next(2) == "ALTER",
            "WITH" => next(1) == "(" && next(2) == "NOLOCK",
            "OBJECT_ID" => next(1) == "(",
            // `NVARCHAR(MAX)`
            "NVARCHAR" | "VARBINARY" => next(1) == "(" && next(2) == "MAX",
            // `[dbo].[Order]` and `INTO [Order]`. An array is `a[1]` or `= [1]`.
            "]" => next(1) == "." && next(2) == "[",
            "[" => at > 0 && is_in(BEFORE_A_NAME, words[at - 1]) && next(2) == "]",
            word => is_in(FUNCTIONS, word) || is_in(WORDS, word),
        }
    })
}

/// The repeat count of a `GO` / `GO <count>` separator line (sqlcmd runs the
/// preceding batch `count` times), as a decimal string without leading zeros;
/// `None` when the line is not a separator.
fn batch_separator_count(trimmed: &str) -> Option<String> {
    let mut words = trimmed.split(' ');
    if !words.next()?.eq_ignore_ascii_case("GO") {
        return None;
    }
    match (words.next(), words.next()) {
        (None, _) => Some("1".to_string()),
        (Some(count), None) if !count.is_empty() && count.bytes().all(|b| b.is_ascii_digit()) => {
            let digits = count.trim_start_matches('0');
            Some(if digits.is_empty() { "0" } else { digits }.to_string())
        }
        _ => None,
    }
}

/// Label of a `batch` node. A batch runs once whether it is ended by a plain
/// `GO` (or `GO 1`) or by the end of the script, so those are all `batch`;
/// a repeated batch carries its count (`GO 5` -> `batch GO 5`).
fn batch_label(count: &str) -> String {
    if count == "1" {
        "batch".to_string()
    } else {
        format!("batch GO {}", count)
    }
}

/// Blank out T-SQL comments (`-- ...` to end of line and nestable
/// `/* ... */`) while keeping every other byte in place, so line/column
/// positions computed on the result still address the original source.
/// Comment markers inside string literals (`'...'`, `N'...'`), quoted
/// identifiers (`"..."`) and bracketed identifiers (`[...]`) are data and are
/// kept. Comment bytes are replaced by ASCII spaces (one per byte), which keeps
/// the result valid UTF-8 with identical byte offsets; newlines are kept.
fn strip_comments(source: &str) -> String {
    #[derive(Clone, Copy, PartialEq)]
    enum State {
        Code,
        Line,
        Block(u32),
        Quoted(u8),
    }
    let bytes = source.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut state = State::Code;
    let mut i = 0;
    // A leading byte-order mark is an encoding marker, not code: blank it
    // like a comment so the first statement starts after it.
    if source.starts_with('\u{feff}') {
        out.extend_from_slice(b"   ");
        i = '\u{feff}'.len_utf8();
    }
    while i < bytes.len() {
        let b = bytes[i];
        let next = bytes.get(i + 1).copied();
        match state {
            State::Code => match (b, next) {
                (b'-', Some(b'-')) => {
                    state = State::Line;
                    out.extend_from_slice(b"  ");
                    i += 2;
                    continue;
                }
                (b'/', Some(b'*')) => {
                    state = State::Block(1);
                    out.extend_from_slice(b"  ");
                    i += 2;
                    continue;
                }
                (b'\'', _) => state = State::Quoted(b'\''),
                (b'"', _) => state = State::Quoted(b'"'),
                (b'[', _) => state = State::Quoted(b']'),
                _ => {}
            },
            State::Line => {
                if b == b'\n' || b == b'\r' {
                    state = State::Code;
                    out.push(b);
                } else {
                    out.push(b' ');
                }
                i += 1;
                continue;
            }
            State::Block(depth) => {
                if b == b'*' && next == Some(b'/') {
                    state = if depth > 1 {
                        State::Block(depth - 1)
                    } else {
                        State::Code
                    };
                    out.extend_from_slice(b"  ");
                    i += 2;
                } else if b == b'/' && next == Some(b'*') {
                    state = State::Block(depth + 1);
                    out.extend_from_slice(b"  ");
                    i += 2;
                } else {
                    out.push(if b == b'\n' || b == b'\r' { b } else { b' ' });
                    i += 1;
                }
                continue;
            }
            State::Quoted(close) => {
                if b == close {
                    // A doubled delimiter ('' or ]] or "") is an escaped literal one.
                    if next == Some(close) {
                        out.extend_from_slice(&[b, close]);
                        i += 2;
                        continue;
                    }
                    state = State::Code;
                }
            }
        }
        out.push(b);
        i += 1;
    }
    // Only ASCII bytes were substituted for whole UTF-8 sequences byte by
    // byte (comment content) or copied verbatim, so this cannot fail.
    String::from_utf8(out).unwrap_or_default()
}

/// Closing delimiter for a quote opener: string literals (`'...'`, also the
/// `N'...'` form, whose `N` prefix is ordinary code), double-quoted
/// identifiers (`"..."`) and bracketed identifiers (`[...]`).
fn quote_close(c: char) -> Option<char> {
    match c {
        '\'' => Some('\''),
        '"' => Some('"'),
        '[' => Some(']'),
        _ => None,
    }
}

/// Normalise one comment-free code line so layout changes do not leak into
/// labels: outside string literals and quoted identifiers, leading/trailing
/// whitespace is dropped, runs of whitespace collapse to one space and a
/// trailing `;` is removed. Inside them every character is literal content
/// and is copied verbatim (a doubled delimiter `''`, `""`, `]]` is an escape
/// and does not close). `quote` carries an unterminated literal across lines.
/// Reserved words are upper-cased: `select` and `SELECT` are one keyword. `declares` says the
/// statement declares columns or variables, so type names are too.
fn normalize_line(code: &str, quote: &mut Option<char>, declares: bool) -> String {
    let mut out = String::with_capacity(code.len());
    // Where the word being read starts in `out`.
    let mut word_start = None;
    // Byte length of `out` that is literal content and must not be trimmed.
    let mut protected = 0;
    let mut pending_space = false;
    let mut chars = code.chars().peekable();
    while let Some(c) = chars.next() {
        match *quote {
            Some(close) => {
                out.push(c);
                if c == close {
                    if chars.peek() == Some(&close) {
                        chars.next();
                        out.push(close);
                    } else {
                        *quote = None;
                    }
                }
                protected = out.len();
            }
            None if c.is_whitespace() => {
                fold_word(&mut out, &mut word_start, None, declares);
                pending_space = true;
            }
            None => {
                if pending_space && !out.is_empty() {
                    out.push(' ');
                }
                pending_space = false;
                if is_word_char(c) {
                    word_start.get_or_insert(out.len());
                } else {
                    fold_word(&mut out, &mut word_start, Some(c), declares);
                }
                out.push(c);
                if let Some(close) = quote_close(c) {
                    *quote = Some(close);
                    protected = out.len();
                }
            }
        }
    }
    fold_word(&mut out, &mut word_start, None, declares);
    while out.len() > protected && (out.ends_with(';') || out.ends_with(' ')) {
        out.pop();
    }
    out
}

/// Upper-case the word ending `out` when it is a keyword, a type or a built-in function, and
/// forget it. `next` is the character right after it. `t.name` and `@name` are never keywords.
fn fold_word(out: &mut String, word_start: &mut Option<usize>, next: Option<char>, declares: bool) {
    let Some(start) = word_start.take() else {
        return;
    };
    let upper = out[start..].to_ascii_uppercase();
    let word = upper.as_str();
    let before = &out[..start];
    if !before.ends_with('.')
        && (is_in(KEYWORDS, word)
            || (declares && is_in(TYPES, word) && is_type_position(before))
            || (next == Some('(') && is_in(FUNCTIONS, word) && !names_a_table(before)))
    {
        out.replace_range(start.., &upper);
    }
}

fn last_word(text: &str) -> &str {
    let text = text.trim_end();
    &text[text.trim_end_matches(is_word_char).len()..]
}

/// In a declaration, a type follows the name it belongs to: `id INT`, `[id] INT`, `@id INT`.
fn is_type_position(before: &str) -> bool {
    let word = last_word(before);
    if word.is_empty() {
        before.trim_end().ends_with([']', '"'])
    } else {
        !is_in(KEYWORDS, word)
    }
}

/// `INSERT INTO Rank(a)` names a table; it does not call RANK.
fn names_a_table(before: &str) -> bool {
    ["INTO", "TABLE", "REFERENCES", "WITH", "ON", "FROM", "JOIN"].contains(&last_word(before))
}

/// Whether `word` is in `list`, which is sorted.
fn is_in(list: &[&str], word: &str) -> bool {
    list.binary_search(&word).is_ok()
}

/// Reserved words, which no unquoted name can be. Sorted, as the lists below are.
#[rustfmt::skip]
const KEYWORDS: &[&str] = &[
    "ADD", "ALL", "ALTER", "AND", "ANY", "APPLY", "AS", "ASC", "AUTHORIZATION", "BACKUP", "BEGIN",
    "BETWEEN", "BREAK", "BROWSE", "BULK", "BY", "CASCADE", "CASE", "CHECK", "CHECKPOINT", "CLOSE",
    "CLUSTERED", "COALESCE", "COLLATE", "COLUMN", "COMMIT", "COMPUTE", "CONSTRAINT", "CONTAINS",
    "CONTAINSTABLE", "CONTINUE", "CONVERT", "CREATE", "CROSS", "CURRENT", "CURRENT_DATE",
    "CURRENT_TIME", "CURRENT_TIMESTAMP", "CURRENT_USER", "CURSOR", "DATABASE", "DBCC", "DEALLOCATE",
    "DECLARE", "DEFAULT", "DELETE", "DENY", "DESC", "DISK", "DISTINCT", "DISTRIBUTED", "DOUBLE",
    "DROP", "DUMP", "ELSE", "END", "ERRLVL", "ESCAPE", "EXCEPT", "EXEC", "EXECUTE", "EXISTS", "EXIT",
    "EXTERNAL", "FETCH", "FILE", "FILLFACTOR", "FOR", "FOREIGN", "FREETEXT", "FREETEXTTABLE", "FROM",
    "FULL", "FUNCTION", "GOTO", "GRANT", "GROUP", "HAVING", "HOLDLOCK", "IDENTITY",
    "IDENTITYCOL", "IDENTITY_INSERT", "IF", "IN", "INDEX", "INNER", "INSERT", "INTERSECT", "INTO",
    "IS", "JOIN", "KEY", "KILL", "LEFT", "LIKE", "LINENO", "LOAD", "MERGE", "NATIONAL", "NOCHECK",
    "NONCLUSTERED", "NOT", "NULL", "NULLIF", "OF", "OFF", "OFFSETS", "ON", "OPEN", "OPENDATASOURCE",
    "OPENQUERY", "OPENROWSET", "OPENXML", "OPTION", "OR", "ORDER", "OUTER", "OVER", "PERCENT",
    "PIVOT", "PLAN", "PRECISION", "PRIMARY", "PRINT", "PROC", "PROCEDURE", "PUBLIC", "RAISERROR",
    "READ", "READTEXT", "RECONFIGURE", "REFERENCES", "REPLICATION", "RESTORE", "RESTRICT", "RETURN",
    "REVERT", "REVOKE", "RIGHT", "ROLLBACK", "ROWCOUNT", "ROWGUIDCOL", "RULE", "SAVE", "SCHEMA",
    "SECURITYAUDIT", "SELECT", "SESSION_USER", "SET", "SETUSER", "SHUTDOWN", "SOME", "STATISTICS",
    "SYSTEM_USER", "TABLE", "TABLESAMPLE", "TEXTSIZE", "THEN", "TO", "TOP", "TRAN", "TRANSACTION",
    "TRIGGER", "TRUNCATE", "TRY_CONVERT", "TSEQUAL", "UNION", "UNIQUE", "UNPIVOT", "UPDATE",
    "UPDATETEXT", "USE", "USER", "VALUES", "VARYING", "VIEW", "WAITFOR", "WHEN", "WHERE", "WHILE",
    "WITH", "WITHIN", "WRITETEXT",
];

/// Type names. They are not reserved, so a column can be called `varchar`: see `is_type_position`.
#[rustfmt::skip]
const TYPES: &[&str] = &[
    "BIGINT", "BIT", "CHAR", "DATETIME", "DATETIME2", "DECIMAL", "FLOAT", "INT", "NCHAR", "NUMERIC",
    "NVARCHAR", "SMALLINT", "TINYINT", "UNIQUEIDENTIFIER", "VARBINARY", "VARCHAR",
];

/// Built-in functions, whose names compare without letter case. Only before `(`.
#[rustfmt::skip]
const FUNCTIONS: &[&str] = &[
    "ABS", "AVG", "CAST", "CEILING", "CHARINDEX", "CONCAT", "COUNT", "COUNT_BIG", "DATEADD",
    "DATEDIFF", "DATENAME", "DATEPART", "DAY", "DENSE_RANK", "FLOOR", "FORMAT", "GETDATE",
    "GETUTCDATE", "IIF", "ISNULL", "LAG", "LEAD", "LEN", "LOWER", "LTRIM", "MAX", "MIN", "MONTH",
    "NEWID", "NTILE", "RANK", "REPLACE", "ROUND", "ROW_NUMBER", "RTRIM", "SCOPE_IDENTITY",
    "STRING_AGG", "STUFF", "SUBSTRING", "SUM", "SYSDATETIME", "TRIM", "TRY_CAST", "UPPER", "YEAR",
];

/// Join operator forms recognised at the start of a clause line. The flavor is
/// semantic (LEFT keeps unmatched rows, INNER drops them) so it is retained in
/// the clause label exactly as written (keyword case/spacing normalised).
const JOIN_FORMS: &[&[&str]] = &[
    &["LEFT", "OUTER", "JOIN"],
    &["RIGHT", "OUTER", "JOIN"],
    &["FULL", "OUTER", "JOIN"],
    &["LEFT", "JOIN"],
    &["RIGHT", "JOIN"],
    &["FULL", "JOIN"],
    &["INNER", "LOOP", "JOIN"],
    &["INNER", "HASH", "JOIN"],
    &["INNER", "MERGE", "JOIN"],
    &["INNER", "REMOTE", "JOIN"],
    &["INNER", "JOIN"],
    &["CROSS", "JOIN"],
    &["CROSS", "APPLY"],
    &["OUTER", "APPLY"],
    &["OUTER", "JOIN"],
    &["JOIN"],
];

/// The name after *keyword*, without the signs that quote its parts: `dbo.My Proc` for
/// `[dbo].[My Proc]`, `dbo.p` for `dbo.p(@a int)`.
fn object_name(header: &str, keyword: &str) -> String {
    let Some(pos) = header.to_ascii_uppercase().find(keyword) else {
        return "(anonymous)".to_string();
    };
    let mut name = String::new();
    let mut quote: Option<char> = None;
    let mut chars = header[pos + keyword.len()..].trim_start().chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            // `]]` is a `]` in the name.
            Some(close) if c == close => {
                if chars.peek() == Some(&close) {
                    name.extend(chars.next());
                } else {
                    quote = None;
                }
            }
            Some(_) => name.push(c),
            None if matches!(c, '[' | '"') => quote = quote_close(c),
            // `dbo . p` is one name.
            None if c.is_whitespace() => match chars.clone().find(|c| !c.is_whitespace()) {
                Some('.') => {}
                _ if name.ends_with('.') => {}
                _ => break,
            },
            None if c.is_alphanumeric() || matches!(c, '_' | '@' | '#' | '$' | '.') => name.push(c),
            None => break,
        }
    }
    name
}

const CLAUSES: &[(&str, &[&str])] = &[
    ("select_clause", &["SELECT"]),
    ("from_clause", &["FROM"]),
    ("where_clause", &["WHERE"]),
    ("group_by_clause", &["GROUP", "BY"]),
    ("having_clause", &["HAVING"]),
    ("order_by_clause", &["ORDER", "BY"]),
];

/// Statements nested deeper than this are kept as one flat statement, so that no input can
/// exhaust the stack or nest the JSON deeper than the host reads.
const MAX_STATEMENT_DEPTH: usize = 20;

/// The lines a statement is read from, with comments blanked out.
struct Script<'a> {
    code: &'a [&'a str],
}

impl Script<'_> {
    fn node(
        &self,
        id: &str,
        node_type: &str,
        label: String,
        tokens: &[Token],
        children: Vec<SemanticNode>,
    ) -> SemanticNode {
        let (start, end) = (tokens[0].start(), tokens[tokens.len() - 1].end());
        SemanticNodeBuilder::new(
            id,
            node_type,
            label,
            start.0 as u32,
            start.1 as u32,
            end.0 as u32,
            end.1 as u32,
            "",
        )
        .children(children)
        .build()
    }

    /// The statements of `tokens`, with ids that continue from `first`.
    fn statements(
        &self,
        id: &str,
        tokens: &[Token],
        first: usize,
        depth: usize,
    ) -> Vec<SemanticNode> {
        let starts = statement_starts(tokens);
        let mut out = Vec::new();
        for (n, &start) in starts.iter().enumerate() {
            let end = starts.get(n + 1).copied().unwrap_or(tokens.len());
            let id = format!("{}.{}", id, first + out.len());
            out.extend(self.statement(&id, without_terminator(&tokens[start..end]), depth));
        }
        out
    }

    /// Model one statement. Where its lines break makes no difference to the nodes.
    fn statement(&self, id: &str, tokens: &[Token], depth: usize) -> Option<SemanticNode> {
        let first = tokens.first()?;
        if first.is_word("SELECT") {
            return Some(self.select(id, tokens));
        }
        if depth < MAX_STATEMENT_DEPTH {
            if is_batch_scoped_definition(tokens, 0) {
                return Some(self.definition(id, tokens, depth));
            }
            if first.is_word("IF") || first.is_word("WHILE") || is_block_begin(tokens, 0) {
                return self.compound(id, tokens, depth);
            }
        }
        let mut parts = self.parts(id, tokens);
        // The statement is named by its first part.
        let label = parts.first()?.label.clone();
        parts.remove(0);
        Some(self.node(id, "statement", label, tokens, parts))
    }

    /// A query: its clauses, and the items of its select list.
    fn select(&self, id: &str, tokens: &[Token]) -> SemanticNode {
        // Where each clause starts, with its node type and number of keywords.
        let mut clauses = Vec::new();
        let mut next = clause_kind(tokens, 0).map(|clause| (0, clause));
        while let Some((start, (node_type, keywords))) = next {
            clauses.push((start, node_type, keywords));
            let last_keyword = start + keywords - 1;
            next = find_outside(tokens, last_keyword, |i| clause_kind(tokens, i).is_some())
                .and_then(|i| clause_kind(tokens, i).map(|clause| (i, clause)));
        }
        let mut children = Vec::new();
        for (n, &(start, node_type, keywords)) in clauses.iter().enumerate() {
            let end = clauses.get(n + 1).map_or(tokens.len(), |next| next.0);
            let clause_id = format!("{}.{}", id, n);
            // The node type says which clause it is. The kind of join stays in the label.
            let body = without_comma(&tokens[start + keywords..end]);
            let labelled = if node_type == "join_clause" {
                &tokens[start..end]
            } else {
                body
            };
            let mut items = Vec::new();
            if node_type == "select_clause" {
                let mut from = 0;
                while from < body.len() {
                    let to = if body[from].is_punct(',') {
                        from
                    } else {
                        find_outside(body, from, |i| body[i].is_punct(',')).unwrap_or(body.len())
                    };
                    let item = &body[from..to];
                    if !item.is_empty() {
                        let label = canonical_text(self.code, item, false);
                        let id = format!("{}.{}", clause_id, items.len());
                        items.push(self.node(&id, "select_item", label, item, Vec::new()));
                    }
                    from = to + 1;
                }
            }
            let label = if matches!(node_type, "from_clause" | "join_clause") {
                canonical_text(self.code, &without_alias_word(labelled), false)
            } else {
                canonical_text(self.code, labelled, false)
            };
            children.push(self.node(&clause_id, node_type, label, &tokens[start..end], items));
        }
        self.node(
            id,
            "select_statement",
            "SELECT".to_string(),
            tokens,
            children,
        )
    }

    /// The parts of a statement or of a definition's header, one leaf each.
    fn parts(&self, id: &str, tokens: &[Token]) -> Vec<SemanticNode> {
        let declares = tokens[0].is_word("DECLARE")
            || is_batch_scoped_definition(tokens, 0)
            || (matches!(tokens[0].word.as_str(), "CREATE" | "ALTER")
                && next_is(tokens, 0, &["TABLE", "TYPE"]));
        split_parts(tokens)
            .into_iter()
            .enumerate()
            .map(|(n, part)| {
                let label = canonical_text(self.code, part, declares);
                self.node(
                    &format!("{}.{}", id, n),
                    "statement_line",
                    label,
                    part,
                    Vec::new(),
                )
            })
            .collect()
    }

    /// CREATE or ALTER of a procedure, function, trigger or view: the parts of its header, then
    /// the statements of its body.
    fn definition(&self, id: &str, tokens: &[Token], depth: usize) -> SemanticNode {
        let body = definition_body(tokens);
        let mut children = self.parts(id, &tokens[..body]);
        let header = children[0].label.clone();
        // `AS`, which every definition has, is not a part.
        if let Some(body) = tokens.get(body + 1..) {
            let nested = self.statements(id, body, children.len(), depth + 1);
            children.extend(nested);
        }
        let (node_type, label) = match definition_object(tokens, 0) {
            keyword @ ("PROC" | "PROCEDURE") => (
                "create_or_alter_procedure_statement",
                object_name(&header, keyword),
            ),
            "FUNCTION" => (
                "create_or_alter_function_statement",
                object_name(&header, "FUNCTION"),
            ),
            _ => {
                children.remove(0);
                ("statement", header)
            }
        };
        self.node(id, node_type, label, tokens, children)
    }

    /// IF, WHILE and BEGIN ... END: the conditions, the words BEGIN, END and ELSE, and between
    /// them the statements they hold.
    fn compound(&self, id: &str, tokens: &[Token], depth: usize) -> Option<SemanticNode> {
        let mut children: Vec<SemanticNode> = Vec::new();
        let mut i = 0;
        while i < tokens.len() {
            let start = i;
            let word = tokens[i].word.as_str();
            let mut nested = None;
            if tokens[i].is_punct(';') {
                i += 1;
                continue;
            } else if is_block_begin(tokens, i) {
                let end = block_end(tokens, i);
                i += 1 + usize::from(next_is(tokens, i, &["TRY", "CATCH"]));
                nested = Some(i.min(end)..end);
            } else if word == "END" {
                i += 1 + usize::from(next_is(tokens, i, &["TRY", "CATCH"]));
            } else if word == "ELSE" {
                i += 1;
            } else if word == "IF" || word == "WHILE" {
                i = condition_end(tokens, i);
            } else {
                // One statement: the body of an IF, WHILE or ELSE.
                i = next_else(tokens, i);
                let id = format!("{}.{}", id, children.len());
                let body = without_terminator(&tokens[start..i]);
                children.extend(self.statement(&id, body, depth + 1));
                continue;
            }
            let label = canonical_text(self.code, &tokens[start..i], false);
            let leaf_id = format!("{}.{}", id, children.len());
            children.push(self.node(
                &leaf_id,
                "statement_line",
                label,
                &tokens[start..i],
                Vec::new(),
            ));
            if let Some(range) = nested {
                i = range.end;
                let statements = self.statements(id, &tokens[range], children.len(), depth + 1);
                children.extend(statements);
            }
        }
        let label = children.first()?.label.clone();
        children.remove(0);
        Some(self.node(id, "statement", label, tokens, children))
    }
}

/// The tokens on the line of the first one.
fn line_tokens(tokens: &[Token]) -> &[Token] {
    let line = tokens[0].line;
    let len = tokens.iter().take_while(|t| t.line == line).count();
    &tokens[..len]
}

/// `tokens` without the `;` at the end.
fn without_terminator(tokens: &[Token]) -> &[Token] {
    let len = tokens
        .iter()
        .rposition(|t| !t.is_punct(';'))
        .map_or(0, |last| last + 1);
    &tokens[..len]
}

/// `tokens` without the comma at the end.
fn without_comma(tokens: &[Token]) -> &[Token] {
    match tokens.split_last() {
        Some((last, rest)) if last.is_punct(',') => rest,
        _ => tokens,
    }
}

/// A FROM or JOIN clause without the optional `AS` before a table's alias.
fn without_alias_word(tokens: &[Token]) -> Vec<Token> {
    let is_name = |i: usize| {
        tokens.get(i).is_some_and(|t| match t.kind {
            TokenKind::Quoted => true,
            TokenKind::Word => !is_in(KEYWORDS, &t.word),
            TokenKind::Punct(_) => false,
        })
    };
    let mut depth = 0usize;
    let mut kept = Vec::with_capacity(tokens.len());
    for (i, token) in tokens.iter().enumerate() {
        match token.kind {
            TokenKind::Punct('(') => depth += 1,
            TokenKind::Punct(')') => depth = depth.saturating_sub(1),
            _ => {}
        }
        let follows_table = i > 0 && (is_name(i - 1) || tokens[i - 1].is_punct(')'));
        if !(depth == 0 && token.is_word("AS") && follows_table && is_name(i + 1)) {
            kept.push(token.clone());
        }
    }
    kept
}

/// The node type of the SELECT clause that starts at `i`, and how many keywords it starts with.
fn clause_kind(tokens: &[Token], i: usize) -> Option<(&'static str, usize)> {
    let follows = |words: &[&str]| i > 0 && words.contains(&tokens[i - 1].word.as_str());
    let starts_nothing = match tokens[i].word.as_str() {
        // `a IS DISTINCT FROM b` has no FROM clause.
        "FROM" => follows(&["DISTINCT"]),
        // The later words of `LEFT OUTER JOIN`.
        "JOIN" => follows(&[
            "LEFT", "RIGHT", "FULL", "INNER", "OUTER", "CROSS", "LOOP", "HASH", "MERGE", "REMOTE",
        ]),
        "OUTER" => follows(&["LEFT", "RIGHT", "FULL"]),
        _ => false,
    };
    // `t.from` is a column.
    if starts_nothing || (i > 0 && tokens[i - 1].is_punct('.')) {
        return None;
    }
    let join = JOIN_FORMS.iter().find(|form| has_words(tokens, i, form));
    join.map(|form| ("join_clause", form.len())).or_else(|| {
        CLAUSES
            .iter()
            .find(|(_, words)| has_words(tokens, i, words))
            .map(|(kind, words)| (*kind, words.len()))
    })
}

fn has_words(tokens: &[Token], i: usize, words: &[&str]) -> bool {
    words
        .iter()
        .enumerate()
        .all(|(k, word)| tokens.get(i + k).is_some_and(|t| t.is_word(word)))
}

/// The index of the END that closes the block opened at `begin`, or the number of tokens.
fn block_end(tokens: &[Token], begin: usize) -> usize {
    let mut open = 0usize;
    for i in begin..tokens.len() {
        if is_block_begin(tokens, i) || tokens[i].is_word("CASE") {
            open += 1;
        } else if tokens[i].is_word("END") && !next_is(tokens, i, &["CONVERSATION"]) {
            open -= 1;
            if open == 0 {
                return i;
            }
        }
    }
    tokens.len()
}

/// The first index after `from` outside parentheses and CASE for which `found` holds.
fn find_outside(tokens: &[Token], from: usize, found: impl Fn(usize) -> bool) -> Option<usize> {
    let (mut paren, mut case) = (0usize, 0usize);
    for (i, token) in tokens.iter().enumerate().skip(from) {
        if i > from && paren == 0 && case == 0 && found(i) {
            return Some(i);
        }
        match token.kind {
            TokenKind::Punct('(') => paren += 1,
            TokenKind::Punct(')') => paren = paren.saturating_sub(1),
            _ if token.is_word("CASE") => case += 1,
            _ if token.is_word("END") => case = case.saturating_sub(1),
            _ => {}
        }
    }
    None
}

/// Where the condition of the IF or WHILE at `start` ends and its body begins.
fn condition_end(tokens: &[Token], start: usize) -> usize {
    find_outside(tokens, start, |i| {
        is_statement_keyword(tokens, i) || is_block_begin(tokens, i)
    })
    .unwrap_or(tokens.len())
}

/// The ELSE that ends the statement at `start`, or the number of tokens.
fn next_else(tokens: &[Token], start: usize) -> usize {
    find_outside(tokens, start, |i| tokens[i].is_word("ELSE")).unwrap_or(tokens.len())
}

/// The index of the `AS` before a definition's body, or the number of tokens. The `AS` of
/// `EXECUTE AS OWNER` and of `@id AS INT` belong to the header.
fn definition_body(tokens: &[Token]) -> usize {
    find_outside(tokens, 0, |i| {
        tokens[i].is_word("AS")
            && !matches!(tokens[i - 1].word.as_str(), "EXECUTE" | "EXEC")
            && !tokens[i - 1].word.starts_with('@')
    })
    .unwrap_or(tokens.len())
}

/// Splits a statement into parts at its clauses and list items, wherever its lines break. What
/// is in parentheses belongs to the text around it, except the columns of a table, the
/// parameters of a routine and a query of its own (`WITH a AS (SELECT ...)`).
fn split_parts(tokens: &[Token]) -> Vec<&[Token]> {
    let object = definition_object(tokens, 0);
    let is_routine = matches!(object, "PROC" | "PROCEDURE" | "FUNCTION");
    let has_columns = tokens[0].is_word("CREATE") && matches!(object, "TABLE" | "TYPE");
    // Whether each open parenthesis is one whose content is split.
    let mut parens: Vec<bool> = Vec::new();
    let (mut seen_paren, mut seen_variable) = (false, false);
    let mut case = 0usize;
    let mut cuts = vec![0];
    for (i, token) in tokens.iter().enumerate() {
        let previous = i.checked_sub(1).map(|p| &tokens[p]);
        let splits = case == 0 && parens.iter().all(|split| *split);
        match token.kind {
            TokenKind::Punct('(') => {
                let split = splits
                    && previous.is_some_and(|p| {
                        p.is_word("TABLE")
                            || (!seen_paren && !seen_variable && (is_routine || has_columns))
                            || ((p.is_word("AS") || p.is_word("RETURN"))
                                && next_is(tokens, i, &["SELECT", "WITH"]))
                    });
                seen_paren = true;
                parens.push(split);
                if split {
                    cuts.push(i + 1);
                }
            }
            TokenKind::Punct(')') => {
                if parens.pop() == Some(true) && case == 0 {
                    cuts.push(i);
                }
            }
            TokenKind::Punct(',') if splits => cuts.push(i + 1),
            TokenKind::Word => {
                let word = token.word.as_str();
                let is_first_parameter = word.starts_with('@') && !seen_variable && is_routine;
                if splits
                    && (starts_part(tokens, i)
                        || (is_first_parameter && object != "FUNCTION" && !seen_paren))
                {
                    cuts.push(i);
                }
                seen_variable |= word.starts_with('@');
                match word {
                    "CASE" => case += 1,
                    "END" => case = case.saturating_sub(1),
                    _ => {}
                }
            }
            _ => {}
        }
    }
    cuts.push(tokens.len());
    cuts.windows(2)
        .map(|pair| {
            // The comma between two items belongs to neither.
            without_comma(&tokens[pair[0]..pair[1]])
        })
        .filter(|part| !part.is_empty())
        .collect()
}

/// Whether the word at `i` starts a clause.
fn starts_part(tokens: &[Token], i: usize) -> bool {
    let follows = |words: &[&str]| i > 0 && words.contains(&tokens[i - 1].word.as_str());
    // `t.set` is a column.
    if i > 0 && tokens[i - 1].is_punct('.') {
        return false;
    }
    match tokens[i].word.as_str() {
        "FROM" if follows(&["DELETE"]) => false,
        // `ON DELETE SET NULL`, and the action of a MERGE.
        "SET" => !follows(&["DELETE", "UPDATE"]),
        "VALUES" | "USING" | "WHEN" | "RETURNS" | "UNION" | "EXCEPT" | "INTERSECT" => true,
        // Not the OUTPUT of a parameter.
        "OUTPUT" => ["INSERT", "UPDATE", "DELETE", "MERGE", "WITH"]
            .iter()
            .any(|verb| tokens[0].is_word(verb)),
        "WITH" => is_batch_scoped_definition(tokens, 0),
        "ADD" | "DROP" | "ALTER" => tokens[0].is_word("ALTER"),
        _ => clause_kind(tokens, i).is_some(),
    }
}

/// `tokens` as text, spelled one way: keywords in upper case, one space where the source has any,
/// none inside parentheses, one after a comma and around a comparison. Forms that mean the same
/// are written alike.
fn canonical_text(code: &[&str], tokens: &[Token], declares: bool) -> String {
    const COMPARISON: &[char] = &['=', '<', '>'];
    let operator = |i: usize| match tokens.get(i).map(|t| t.kind) {
        Some(TokenKind::Punct(c)) if "=<>!+-*/%&|^".contains(c) => Some(c),
        _ => None,
    };
    let touches = |i: usize| i > 0 && tokens[i - 1].end() == tokens[i].start();
    let mut text = String::new();
    let mut quote = None;
    let mut i = 0;
    // The last token of the comparison operator being written, `>=` in `a >=-1`.
    let mut operator_end = None;
    while i < tokens.len() {
        let token = &tokens[i];
        let mut starts_operator = false;
        if operator(i).is_some() && !(operator(i.wrapping_sub(1)).is_some() && touches(i)) {
            let mut last = None;
            let mut k = i;
            while let Some(c) = operator(k).filter(|_| k == i || touches(k)) {
                if COMPARISON.contains(&c) {
                    last = Some(k);
                }
                k += 1;
            }
            starts_operator = last.is_some();
            operator_end = last;
        }
        let space = match i.checked_sub(1).map(|p| &tokens[p]) {
            None => false,
            Some(previous) => {
                if previous.is_punct('(') || token.is_punct(')') || token.is_punct(',') {
                    false
                } else if previous.is_punct(',') || starts_operator || operator_end == Some(i - 1) {
                    true
                } else {
                    !touches(i)
                }
            }
        };
        if space && !text.is_empty() {
            text.push(' ');
        }
        // `MERGE INTO t` is `MERGE t`, `SOME` is `ANY`, and `IS DISTINCT FROM NULL` is
        // `IS NOT NULL`.
        if has_words(tokens, i, &["MERGE", "INTO"]) {
            text.push_str("MERGE");
            i += 2;
        } else if token.is_word("SOME") && tokens.get(i + 1).is_some_and(|t| t.is_punct('(')) {
            text.push_str("ANY");
            i += 1;
        } else if has_words(tokens, i, &["IS", "DISTINCT", "FROM", "NULL"]) {
            text.push_str("IS NOT NULL");
            i += 4;
        } else if has_words(tokens, i, &["IS", "NOT", "DISTINCT", "FROM", "NULL"]) {
            text.push_str("IS NULL");
            i += 5;
        } else {
            push_source(&mut text, code, token);
            i += 1;
        }
    }
    normalize_line(&text, &mut quote, declares)
}

/// Append the source text of `token`. A literal can span lines.
fn push_source(text: &mut String, code: &[&str], token: &Token) {
    let lines = code.iter().enumerate().take(token.end_line + 1);
    for (n, line) in lines.skip(token.line) {
        let from = if n == token.line { token.col } else { 0 };
        let to = if n == token.end_line {
            token.end_col
        } else {
            line.len()
        };
        if n > token.line {
            text.push('\n');
        }
        text.push_str(&line[from..to]);
    }
}

// ---------------------------------------------------------------------------
// Statement and batch segmentation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq)]
enum TokenKind {
    Word,
    Quoted,
    Punct(char),
}

/// A code token of the comment-free source. Positions are 0-based line and
/// UTF-8 byte column; `end_line` is the line the token ends on (a quoted
/// token may span lines).
#[derive(Debug, Clone)]
struct Token {
    kind: TokenKind,
    /// Upper-cased text for words, empty otherwise.
    word: String,
    line: usize,
    col: usize,
    end_line: usize,
    end_col: usize,
}

impl Token {
    fn start(&self) -> (usize, usize) {
        (self.line, self.col)
    }

    fn end(&self) -> (usize, usize) {
        (self.end_line, self.end_col)
    }

    fn is_word(&self, word: &str) -> bool {
        self.kind == TokenKind::Word && self.word == word
    }

    fn is_punct(&self, c: char) -> bool {
        self.kind == TokenKind::Punct(c)
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '@' || c == '#' || c == '$'
}

/// Tokenize comment-free code lines into words, quoted literals/identifiers
/// (`'...'`, `"..."`, `[...]`, doubled delimiter = escape) and punctuation.
fn tokenize(code_lines: &[&str]) -> Vec<Token> {
    let mut tokens = Vec::new();
    // An open quoted token: (close delimiter, start line, start col).
    let mut open: Option<(char, usize, usize)> = None;
    for (line_no, line) in code_lines.iter().enumerate() {
        let mut chars = line.char_indices().peekable();
        while let Some((col, c)) = chars.next() {
            if let Some((close, start_line, start_col)) = open {
                if c == close {
                    if chars.peek().map(|&(_, n)| n) == Some(close) {
                        chars.next();
                    } else {
                        tokens.push(Token {
                            kind: TokenKind::Quoted,
                            word: String::new(),
                            line: start_line,
                            col: start_col,
                            end_line: line_no,
                            end_col: col + c.len_utf8(),
                        });
                        open = None;
                    }
                }
                continue;
            }
            if c.is_whitespace() {
                continue;
            }
            if let Some(close) = quote_close(c) {
                open = Some((close, line_no, col));
                continue;
            }
            if is_word_char(c) {
                let mut end = col + c.len_utf8();
                while let Some(&(next_col, next)) = chars.peek() {
                    if !is_word_char(next) {
                        break;
                    }
                    end = next_col + next.len_utf8();
                    chars.next();
                }
                tokens.push(Token {
                    kind: TokenKind::Word,
                    word: line[col..end].to_ascii_uppercase(),
                    line: line_no,
                    col,
                    end_line: line_no,
                    end_col: end,
                });
                continue;
            }
            tokens.push(Token {
                kind: TokenKind::Punct(c),
                word: String::new(),
                line: line_no,
                col,
                end_line: line_no,
                end_col: col + c.len_utf8(),
            });
        }
    }
    if let Some((_, start_line, start_col)) = open {
        // Unterminated literal: it runs to the end of the source.
        tokens.push(Token {
            kind: TokenKind::Quoted,
            word: String::new(),
            line: start_line,
            col: start_col,
            end_line: code_lines.len().saturating_sub(1),
            end_col: code_lines.last().map_or(0, |line| line.len()),
        });
    }
    tokens
}

/// Words that begin a T-SQL statement.
const STATEMENT_KEYWORDS: &[&str] = &[
    "ALTER",
    "BACKUP",
    "BEGIN",
    "BREAK",
    "BULK",
    "CHECKPOINT",
    "CLOSE",
    "COMMIT",
    "CONTINUE",
    "CREATE",
    "DBCC",
    "DEALLOCATE",
    "DECLARE",
    "DELETE",
    "DENY",
    "DROP",
    "EXEC",
    "EXECUTE",
    "FETCH",
    "GOTO",
    "GRANT",
    "IF",
    "INSERT",
    "MERGE",
    "OPEN",
    "PRINT",
    "RAISERROR",
    "RESTORE",
    "RETURN",
    "REVOKE",
    "ROLLBACK",
    "SAVE",
    "SELECT",
    "SET",
    "THROW",
    "TRUNCATE",
    "UPDATE",
    "USE",
    "WAITFOR",
    "WHILE",
    "WITH",
];

/// Objects that `DROP <object>` removes as a statement of its own (as opposed
/// to `ALTER TABLE ... DROP COLUMN / CONSTRAINT ...`).
const DROPPABLE_OBJECTS: &[&str] = &[
    "DATABASE",
    "FUNCTION",
    "INDEX",
    "LOGIN",
    "PROC",
    "PROCEDURE",
    "ROLE",
    "SCHEMA",
    "SEQUENCE",
    "STATISTICS",
    "SYNONYM",
    "TABLE",
    "TRIGGER",
    "TYPE",
    "USER",
    "VIEW",
];

fn next_is(tokens: &[Token], i: usize, words: &[&str]) -> bool {
    tokens
        .get(i + 1)
        .is_some_and(|t| t.kind == TokenKind::Word && words.contains(&t.word.as_str()))
}

/// `BEGIN` forms that are statements of their own rather than blocks.
const BEGIN_NON_BLOCK: &[&str] = &[
    "TRAN",
    "TRANSACTION",
    "DISTRIBUTED",
    "DIALOG",
    "CONVERSATION",
];

/// Words after which the next line continues the same statement
/// (`UNION ALL` / `SELECT`, `AS` / `SELECT`, `CURSOR FOR` / `SELECT`, ...).
const CONTINUATION_WORDS: &[&str] = &[
    "ALL",
    "AND",
    "AS",
    "ELSE",
    "EXCEPT",
    "EXISTS",
    "FOR",
    "IN",
    "INTERSECT",
    "NOT",
    "OR",
    "THEN",
    "UNION",
];

/// True when the token at `i` starts a statement in its own right (as
/// opposed to e.g. `UPDATE(col)` in a trigger condition, `WITH (NOLOCK)`, a
/// `GROUP BY ... WITH ROLLUP` or `BEGIN CATCH`, which joins its `BEGIN TRY`).
fn is_statement_keyword(tokens: &[Token], i: usize) -> bool {
    let token = &tokens[i];
    if token.kind != TokenKind::Word || !is_in(STATEMENT_KEYWORDS, &token.word) {
        return false;
    }
    let next = tokens.get(i + 1);
    let after = tokens.get(i + 2);
    match token.word.as_str() {
        "UPDATE" | "INSERT" => !next.is_some_and(|t| t.is_punct('(')),
        "BEGIN" => !next.is_some_and(|t| t.is_word("CATCH")),
        // A CTE: `WITH name AS (`, `WITH name (cols) AS (`, `WITH XMLNAMESPACES (`.
        "WITH" => match next {
            Some(t) if t.is_word("XMLNAMESPACES") => true,
            Some(t) if matches!(t.kind, TokenKind::Word | TokenKind::Quoted) => {
                after.is_some_and(|t| t.is_word("AS") || t.is_punct('('))
            }
            _ => false,
        },
        _ => true,
    }
}

fn is_block_begin(tokens: &[Token], i: usize) -> bool {
    tokens[i].is_word("BEGIN")
        && !tokens.get(i + 1).is_some_and(|t| {
            t.kind == TokenKind::Word && BEGIN_NON_BLOCK.contains(&t.word.as_str())
        })
}

/// What a CREATE or ALTER statement at `i` defines, such as `TABLE`.
fn definition_object(tokens: &[Token], i: usize) -> &str {
    let word = |k: usize| tokens.get(i + k).map_or("", |t| t.word.as_str());
    match (word(0), word(1), word(2)) {
        ("CREATE", "OR", "ALTER") => word(3),
        ("CREATE" | "ALTER", object, _) => object,
        _ => "",
    }
}

/// Definitions that by T-SQL rule run to the end of their batch.
fn is_batch_scoped_definition(tokens: &[Token], i: usize) -> bool {
    matches!(
        definition_object(tokens, i),
        "PROC" | "PROCEDURE" | "FUNCTION" | "TRIGGER" | "VIEW"
    )
}

/// Per-statement scanner state.
struct StatementState {
    /// The verb whose continuation rules apply (`INSERT` for
    /// `WITH ... INSERT`, the body's verb inside `IF`).
    verb: String,
    /// The word after the first one (`TABLE` in `ALTER TABLE`).
    object: String,
    paren: usize,
    /// Open `BEGIN ... END` / `CASE ... END` blocks.
    block: usize,
    /// Bodies still owed by `IF` / `WHILE` / `ELSE`.
    pending_bodies: usize,
    /// `INSERT` has its source (`VALUES` / `SELECT` / `EXEC`), a CTE its main
    /// statement, or `ALTER` its `SET` list.
    seen_main: bool,
    /// A procedure/function/trigger/view: the rest of the batch is its body.
    to_batch_end: bool,
}

impl StatementState {
    fn new(tokens: &[Token], i: usize) -> Self {
        let verb = tokens[i].word.clone();
        StatementState {
            pending_bodies: usize::from(verb == "IF" || verb == "WHILE"),
            verb,
            object: tokens.get(i + 1).map_or(String::new(), |t| t.word.clone()),
            paren: 0,
            block: 0,
            seen_main: false,
            to_batch_end: is_batch_scoped_definition(tokens, i),
        }
    }

    /// Does the line-initial token at `i` (depth 0) start a new statement?
    fn line_starts_new_statement(&self, tokens: &[Token], i: usize) -> bool {
        if self.to_batch_end || self.pending_bodies > 0 || !is_statement_keyword(tokens, i) {
            return false;
        }
        // MERGE has WHEN ... THEN UPDATE/INSERT/DELETE arms and must end in `;`.
        if self.verb == "MERGE" {
            return false;
        }
        let prev = &tokens[i - 1];
        match prev.kind {
            TokenKind::Word if is_in(CONTINUATION_WORDS, &prev.word) => return false,
            TokenKind::Punct(c) if "(,=<>+-*/%&|^.".contains(c) => return false,
            _ => {}
        }
        let word = tokens[i].word.as_str();
        match (self.verb.as_str(), word) {
            ("INSERT", "SELECT" | "EXEC" | "EXECUTE" | "WITH") if !self.seen_main => false,
            ("WITH", "SELECT" | "INSERT" | "UPDATE" | "DELETE" | "MERGE") if !self.seen_main => {
                false
            }
            ("UPDATE", "SET") => false,
            // `ALTER TABLE t` / `ALTER COLUMN ...`, `DROP COLUMN ...`;
            // `ALTER DATABASE d` / `SET ...`, `ALTER TABLE t` / `SET (...)`.
            ("ALTER", "ALTER") => !next_is(tokens, i, &["COLUMN"]),
            ("ALTER", "DROP") => next_is(tokens, i, DROPPABLE_OBJECTS),
            ("ALTER", "SET") => {
                self.seen_main
                    || !(self.object == "DATABASE"
                        || tokens.get(i + 1).is_some_and(|t| t.is_punct('(')))
            }
            // `OFFSET n ROWS` / `FETCH NEXT m ROWS ONLY`.
            (_, "FETCH") if prev.is_word("ROW") || prev.is_word("ROWS") => false,
            _ => true,
        }
    }

    /// Account for token `i`, which belongs to this statement. Returns true
    /// when it is a top-level `;` that ends the statement.
    fn consume(&mut self, tokens: &[Token], i: usize, is_first: bool) -> bool {
        let token = &tokens[i];
        match token.kind {
            TokenKind::Punct('(') => self.paren += 1,
            TokenKind::Punct(')') => self.paren = self.paren.saturating_sub(1),
            TokenKind::Punct(';') => {
                return self.paren == 0 && self.block == 0 && !self.to_batch_end;
            }
            TokenKind::Word => {
                let at_top = self.paren == 0 && self.block == 0;
                let word = token.word.as_str();
                if at_top && !is_first {
                    if self.pending_bodies > 0
                        && (is_statement_keyword(tokens, i) || is_block_begin(tokens, i))
                    {
                        // This statement or block is the body of IF/WHILE/ELSE.
                        self.pending_bodies -= 1;
                        if word == "IF" || word == "WHILE" {
                            self.pending_bodies += 1;
                        }
                        self.verb = word.to_string();
                        self.seen_main = false;
                    } else if word == "ELSE" {
                        self.pending_bodies += 1;
                    } else if self.verb == "INSERT"
                        && matches!(word, "SELECT" | "EXEC" | "EXECUTE" | "VALUES" | "DEFAULT")
                    {
                        self.seen_main = true;
                    } else if self.verb == "ALTER" && word == "SET" {
                        // One SET list per ALTER; a later SET is a new statement.
                        self.seen_main = true;
                    } else if self.verb == "WITH"
                        && !self.seen_main
                        && matches!(word, "SELECT" | "INSERT" | "UPDATE" | "DELETE" | "MERGE")
                    {
                        self.verb = word.to_string();
                    }
                }
                if is_block_begin(tokens, i) || word == "CASE" {
                    self.block += 1;
                } else if word == "END"
                    && !tokens.get(i + 1).is_some_and(|t| t.is_word("CONVERSATION"))
                {
                    self.block = self.block.saturating_sub(1);
                }
            }
            _ => {}
        }
        false
    }
}

/// Indices of the tokens that start a statement, for the tokens of one batch.
fn statement_starts(tokens: &[Token]) -> Vec<usize> {
    let mut starts = Vec::new();
    let mut state: Option<StatementState> = None;
    let mut after_terminator = false;
    for i in 0..tokens.len() {
        let token = &tokens[i];
        let starts_new = match &state {
            // Stray `;` (e.g. the `;WITH` idiom) belongs to no statement.
            _ if token.is_punct(';') && (state.is_none() || after_terminator) => continue,
            None => true,
            // `IF ... ;` `ELSE ...;` and `BEGIN TRY ... END TRY;` `BEGIN CATCH`
            // continue the statement the `;` seemed to end.
            Some(_) if after_terminator => {
                !(token.is_word("ELSE")
                    || (token.is_word("BEGIN")
                        && tokens.get(i + 1).is_some_and(|t| t.is_word("CATCH"))))
            }
            Some(s) => {
                let line_initial = tokens[i - 1].end_line < token.line;
                line_initial
                    && s.paren == 0
                    && s.block == 0
                    && s.line_starts_new_statement(tokens, i)
            }
        };
        after_terminator = false;
        if starts_new {
            starts.push(i);
            state = Some(StatementState::new(tokens, i));
        }
        if let Some(s) = state.as_mut() {
            if s.consume(tokens, i, starts_new) {
                after_terminator = true;
            }
        }
    }
    starts
}

/// Exact end of the source: the row is the number of LFs and the column the
/// UTF-8 byte length after the last LF, so the endpoint always exists in the
/// LF-split source (empty source ends at (0, 0)).
fn source_end(source: &str) -> (u32, u32) {
    let row = source.bytes().filter(|&b| b == b'\n').count() as u32;
    let col = match source.rfind('\n') {
        Some(pos) => source.len() - pos - 1,
        None => source.len(),
    } as u32;
    (row, col)
}

/// The tree: one `batch` node per `GO`-separated batch that has statements,
/// in source order, holding that batch's statements as children. A script
/// without any `GO` is one batch, so statements sit at the same depth whether
/// or not the script has separators. A batch starts at its first statement
/// (leading comments and blank lines are not part of it) and ends at the end
/// of its terminating `GO` line, or at its last statement when the script
/// ends without one. The separator itself is not a node; its repeat count is
/// in the batch label. A statement never crosses a batch boundary.
fn parse_source(source: &str) -> SemanticNode {
    let src_lines: Vec<&str> = source.lines().collect();
    let code = strip_comments(source);
    let code_lines: Vec<&str> = code.lines().collect();
    let tokens = tokenize(&code_lines);
    let script = Script { code: &code_lines };

    let mut batches: Vec<SemanticNode> = Vec::new();
    // `separator`: the terminating `GO` line and its repeat count, if any.
    let mut emit_batch = |batch: &[Token], separator: Option<((u32, u32), String)>| {
        let batch_id = format!("0.{}", batches.len());
        let statements = script.statements(&batch_id, batch, 0, 0);
        let (Some(first), Some(last)) = (statements.first(), statements.last()) else {
            // A batch without statements is not a node.
            return;
        };
        let start = (first.position.start_line, first.position.start_col);
        let (end, count) = match separator {
            Some(separator) => separator,
            None => (
                (last.position.end_line, last.position.end_col),
                "1".to_string(),
            ),
        };
        batches.push(
            SemanticNodeBuilder::new(
                batch_id,
                "batch",
                batch_label(&count),
                start.0,
                start.1,
                end.0,
                end.1,
                "",
            )
            .children(statements)
            .build(),
        );
    };

    let mut batch_start = 0;
    let mut i = 0;
    while i < tokens.len() {
        // The tokens that start on this token's line, unless a literal runs into it.
        let line = tokens[i].line;
        let starts_line = i == 0 || tokens[i - 1].end_line < line;
        let count = if starts_line && tokens[i].is_word("GO") {
            batch_separator_count(&canonical_text(
                &code_lines,
                line_tokens(&tokens[i..]),
                false,
            ))
        } else {
            None
        };
        if let Some(count) = count {
            let end = (line as u32, src_lines[line].len() as u32);
            emit_batch(&tokens[batch_start..i], Some((end, count)));
            i += line_tokens(&tokens[i..]).len();
            batch_start = i;
        } else {
            i += 1;
        }
    }
    emit_batch(&tokens[batch_start..], None);

    let (end_row, end_col) = source_end(source);
    SemanticNodeBuilder::new(
        "0",
        "source_file",
        "source_file",
        0,
        0,
        end_row,
        end_col,
        "",
    )
    .children(batches)
    .build()
}

fn process_impl(source: &str) -> String {
    match serde_json::to_string(&parse_source(source)) {
        Ok(s) => s,
        Err(e) => format!(r#"{{"error":"Serialisation error: {}"}}"#, e),
    }
}

impl Guest for TsqlParser {
    fn get_parser_mode() -> ParserMode {
        ParserMode::FullParse
    }
    fn grammar_id() -> String {
        "tsql".to_string()
    }
    fn detect_language(filename: String, content: String) -> String {
        let lower = filename.to_lowercase();
        if lower.ends_with(".tsql") {
            return "tsql".to_string();
        }
        if !lower.ends_with(".sql") {
            return String::new();
        }
        if is_transact_sql(&content) {
            "tsql".to_string()
        } else {
            String::new()
        }
    }
    fn preprocess_source(source: String) -> String {
        source
    }
    fn example(_language: String) -> ExamplePair {
        ExamplePair {
            old: "SELECT id, name, email\nFROM users\nWHERE active = 1;\n".to_string(),
            new: "SELECT\n    u.id,\n    u.name,\n    u.email,\n    COUNT(o.id) AS order_count\nFROM users u\nLEFT JOIN orders o ON o.user_id = u.id\nWHERE u.active = 1\nGROUP BY u.id, u.name, u.email\nORDER BY order_count DESC;\n".to_string(),
        }
    }
    fn process(input: String, _language: String, _filename: String) -> String {
        process_impl(&input)
    }
    fn trivia_node_types() -> Vec<String> {
        Vec::new()
    }
    fn language_ids() -> Vec<String> {
        vec!["tsql".to_string()]
    }
    fn language_info() -> Vec<LanguageInfoRecord> {
        language_info_for(Self::language_ids())
    }
    fn priority() -> i32 {
        10
    }
}

export!(TsqlParser);

#[cfg(test)]
mod tests {
    use super::*;

    fn compliance_process(source: &str) -> String {
        TsqlParser::process(source.to_string(), "tsql".to_string(), String::new())
    }

    fn compliance_detect(filename: &str, content: &str) -> String {
        TsqlParser::detect_language(filename.to_string(), content.to_string())
    }

    intentumdiff_plugin_sdk::plugin_compliance_tests! {
        process: compliance_process,
        detect_fn: compliance_detect,
        detect_cases: [
            ("example.tsql", "", "tsql"),
            ("example.sql", "DECLARE @x INT;\nGO\n", "tsql"),
            ("example.sql", "", ""),
            ("notes.unrecognised-extension", "", ""),
        ],
        grammar_id: "tsql",
        language_ids: ["tsql"],
        samples: [
            &TsqlParser::example("tsql".to_string()).old,
            &TsqlParser::example("tsql".to_string()).new,
        ],
        exported_grammar_id: TsqlParser::grammar_id,
        exported_language_ids: TsqlParser::language_ids,
    }
    use crate::exports::intentdiff::plugin::parser::Guest;
    use intentumdiff_plugin_sdk::testing as t;

    #[test]
    fn grammar_id_nonempty() {
        assert!(!TsqlParser::grammar_id().is_empty());
    }

    #[test]
    fn parser_mode_is_full_parse() {
        assert!(matches!(
            TsqlParser::get_parser_mode(),
            ParserMode::FullParse
        ));
    }

    #[test]
    fn language_ids_contain_grammar_id() {
        assert!(TsqlParser::language_ids().contains(&TsqlParser::grammar_id()));
    }

    #[test]
    fn detect_language_known_ext() {
        assert_eq!(
            TsqlParser::detect_language("test.tsql".to_string(), "".to_string()),
            "tsql"
        );
    }

    fn detects(content: &str) -> bool {
        TsqlParser::detect_language("a.sql".to_string(), content.to_string()) == "tsql"
    }

    /// `[dbo].[My Proc]` was named `dbo].[My`.
    #[test]
    fn a_procedure_is_named_without_its_brackets() {
        for (header, name) in [
            ("[dbo].[My Proc]", "dbo.My Proc"),
            ("dbo.p", "dbo.p"),
            ("dbo . [p]", "dbo.p"),
            ("\"dbo\".\"a b\"", "dbo.a b"),
            ("[a]]b]", "a]b"),
            ("#tmp", "#tmp"),
        ] {
            let tree: serde_json::Value =
                serde_json::from_str(&process_impl(&format!("CREATE PROCEDURE {header} @a int AS SELECT @a"))).unwrap();
            let node = &tree["children"][0]["children"][0];
            assert_eq!(node["node_type"], "create_or_alter_procedure_statement", "{tree}");
            assert_eq!(node["label"], name, "{header}");
        }
        assert_eq!(object_name("CREATE FUNCTION dbo.f(@a int)", "FUNCTION"), "dbo.f");
    }

    #[test]
    fn a_sql_file_for_sql_server_is_told_by_its_code() {
        for content in [
            "CREATE TABLE a (b int)\nGO\n",
            "SELECT 1\r\ngo 2 -- twice\r\n",
            "declare @a int = 1;",
            "SET NOCOUNT ON;",
            "BEGIN TRY SELECT 1 END TRY BEGIN CATCH END CATCH",
            "SELECT [a] FROM [dbo].[b]",
            "UPDATE [b] SET a = 1",
            "IF @@ROWCOUNT = 0 PRINT 'x'",
            "EXEC sp_rename 'a', 'b'",
        ] {
            assert!(detects(content), "{content}");
        }
    }

    /// What stands in a name or a comment is no code, and does not hide the code after it.
    #[test]
    fn names_in_quotes_and_nested_comments_are_not_code() {
        for sql in [
            "SELECT [a--b] FROM t; DECLARE @a int;",
            "SELECT [don't] FROM t; DECLARE @a int;",
            "SELECT [a]]--b] FROM t; DECLARE @a int;",
            "SELECT \"a/*b\" FROM t; DECLARE @a int;",
            "/* outer /* inner */ don't run this */ DECLARE @a int;",
            "SELECT * FROM [Order Details];",
        ] {
            assert!(detects(sql), "{sql}");
        }
        for sql in [
            "SELECT \"sysname\" FROM t;",
            "SELECT \"a \"\"sysname\"\" b\" FROM t;",
            "/* a /* b */ DECLARE @a int; */ SELECT 1;",
            "SELECT a['it]s'], b[1], ARRAY['x--y'] FROM t;",
        ] {
            assert!(!detects(sql), "{sql}");
        }
    }

    #[test]
    fn a_sql_file_for_another_database_is_not() {
        for content in [
            // Oracle: a script that runs another one.
            "@@install.sql\n@@error_check\n",
            "SELECT 1 FROM dual;\n/\n",
            // PostgreSQL: a search, an array and a function.
            "SELECT a @@ to_tsquery('b') FROM c WHERE d[1] = 2 AND e = ARRAY[f];",
            "CREATE FUNCTION a() RETURNS int AS $$\nDECLARE @b int;\nGO\n$$ LANGUAGE plpgsql;",
            // MySQL
            "SET @a := 1; SELECT @@version, `b` FROM c;",
            // BigQuery
            "SELECT * FROM UNNEST([a])",
            // Only in a comment or a string.
            "/* DECLARE @a\nGO\n*/ SELECT 'SET NOCOUNT ON\nGO\n';",
            "SELECT 1 -- GO\n;",
            "",
        ] {
            assert!(!detects(content), "{content}");
        }
    }

    #[test]
    fn detect_language_unknown_ext() {
        assert_eq!(
            TsqlParser::detect_language("test.xyz_notareal_ext_9z8y".to_string(), "".to_string()),
            ""
        );
    }

    #[test]
    fn process_impl_empty_returns_valid_json() {
        t::assert_valid_json(&process_impl(""), "process(empty)");
    }

    #[test]
    fn process_impl_whitespace_returns_valid_json() {
        t::assert_valid_json(&process_impl("   \n  "), "process(whitespace)");
    }

    #[test]
    fn playground_example_produces_select_clauses() {
        let example = <TsqlParser as Guest>::example("tsql".to_string());
        let out = process_impl(&example.new);
        t::assert_valid_json(&out, "tsql example");
        t::assert_no_error(&out, "tsql example");
        assert!(out.contains("select_statement"));
        assert!(out.contains("join_clause"));
        assert!(out.contains("order_by_clause"));
    }

    // ---- helpers for the regression tests below ----

    fn tree(source: &str) -> serde_json::Value {
        let out = process_impl(source);
        t::assert_valid_json(&out, "tsql tree");
        t::assert_no_error(&out, "tsql tree");
        serde_json::from_str(&out).expect("tree json")
    }

    /// Position-free semantic projection: depth, node type and label.
    fn projection(source: &str) -> Vec<String> {
        fn walk(node: &serde_json::Value, depth: usize, out: &mut Vec<String>) {
            out.push(format!(
                "{}{}|{}",
                "  ".repeat(depth),
                node["node_type"].as_str().unwrap_or(""),
                node["label"].as_str().unwrap_or("")
            ));
            if let Some(children) = node["children"].as_array() {
                for child in children {
                    walk(child, depth + 1, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(&tree(source), 0, &mut out);
        out
    }

    fn labels_of(source: &str, node_type: &str) -> Vec<String> {
        projection(source)
            .into_iter()
            .filter_map(|row| {
                let (ty, label) = row.trim_start().split_once('|')?;
                (ty == node_type).then(|| label.to_string())
            })
            .collect()
    }

    const PLAYGROUND: &str = "SELECT\n    u.id,\n    u.name,\n    u.email,\n    COUNT(o.id) AS order_count\nFROM users u\nLEFT JOIN orders o ON o.user_id = u.id\nWHERE u.active = 1\nGROUP BY u.id, u.name, u.email\nORDER BY order_count DESC;\n";

    // ---- #4: JOIN flavor is retained ----

    #[test]
    fn join_flavor_change_is_semantic_multiline() {
        let new = PLAYGROUND.replace("LEFT JOIN", "INNER JOIN");
        assert_eq!(
            labels_of(PLAYGROUND, "join_clause"),
            vec!["LEFT JOIN orders o ON o.user_id = u.id"]
        );
        assert_eq!(
            labels_of(&new, "join_clause"),
            vec!["INNER JOIN orders o ON o.user_id = u.id"]
        );
        assert_ne!(projection(PLAYGROUND), projection(&new));
    }

    #[test]
    fn join_flavor_change_is_semantic_issue_pair() {
        let old = "SELECT a.id\nFROM a\nLEFT JOIN b ON a.id = b.id;\n";
        let new = "SELECT a.id\nFROM a\nINNER JOIN b ON a.id = b.id;\n";
        assert_eq!(
            labels_of(old, "join_clause"),
            vec!["LEFT JOIN b ON a.id = b.id"]
        );
        assert_eq!(
            labels_of(new, "join_clause"),
            vec!["INNER JOIN b ON a.id = b.id"]
        );
    }

    #[test]
    fn join_flavor_change_is_semantic_single_line() {
        let old = "SELECT u.id FROM users u LEFT JOIN orders o ON o.user_id = u.id;\n";
        let new = "SELECT u.id FROM users u INNER JOIN orders o ON o.user_id = u.id;\n";
        assert_ne!(projection(old), projection(new));
    }

    #[test]
    fn join_flavors_are_distinct_and_kept() {
        let flavors = [
            "JOIN",
            "INNER JOIN",
            "LEFT JOIN",
            "LEFT OUTER JOIN",
            "RIGHT JOIN",
            "RIGHT OUTER JOIN",
            "FULL JOIN",
            "FULL OUTER JOIN",
            "CROSS JOIN",
            "CROSS APPLY",
            "OUTER APPLY",
            "INNER HASH JOIN",
        ];
        let mut seen = Vec::new();
        for flavor in flavors {
            let src = format!("SELECT a.id\nFROM a\n{} b ON a.id = b.id\n", flavor);
            let labels = labels_of(&src, "join_clause");
            assert_eq!(
                labels,
                vec![format!("{} b ON a.id = b.id", flavor)],
                "{}",
                flavor
            );
            seen.push(labels);
        }
        seen.dedup();
        assert_eq!(seen.len(), flavors.len());
    }

    #[test]
    fn join_keyword_case_and_spacing_is_layout() {
        let old = "SELECT a.id\nFROM a\nLEFT JOIN b ON a.id = b.id\n";
        let new = "SELECT a.id\nFROM a\nleft   join b  ON a.id = b.id\n";
        assert_eq!(projection(old), projection(new));
    }

    #[test]
    fn join_condition_on_next_line_is_kept() {
        let old = "SELECT a.id\nFROM a\nLEFT JOIN b\n    ON a.id = b.id\n";
        let new = "SELECT a.id\nFROM a\nLEFT JOIN b\n    ON a.id <> b.id\n";
        assert_eq!(
            labels_of(old, "join_clause"),
            vec!["LEFT JOIN b ON a.id = b.id"]
        );
        assert_ne!(projection(old), projection(new));
    }

    #[test]
    fn clause_keywords_need_a_word_boundary() {
        // `JOINED_AT` / `FROMAGE` are identifiers continuing the SELECT list,
        // not new clauses.
        let src = "SELECT\n    joined_at,\n    fromage\nFROM t\n";
        assert!(labels_of(src, "join_clause").is_empty());
        assert_eq!(labels_of(src, "from_clause"), vec!["t"]);
        assert_eq!(labels_of(src, "select_clause"), vec!["joined_at, fromage"]);
        assert_eq!(labels_of(src, "select_item"), vec!["joined_at", "fromage"]);
    }

    #[test]
    fn identity_and_whitespace_controls_are_unchanged() {
        assert_eq!(projection(PLAYGROUND), projection(PLAYGROUND));
        let reindented = PLAYGROUND.replace("    u.", "\tu.");
        assert_eq!(projection(PLAYGROUND), projection(&reindented));
    }

    // ---- #5: statements after leading comments are retained ----

    #[test]
    fn leading_line_comment_keeps_select_tree() {
        // Exact pair from data_config.tsql.safe_preservation.
        let new = format!("-- ordinary assessment comment\n{}", PLAYGROUND);
        assert_eq!(projection(PLAYGROUND), projection(&new));
        assert!(labels_of(&new, "select_statement").len() == 1);
    }

    #[test]
    fn leading_block_comment_and_blank_lines_keep_select_tree() {
        let new = format!(
            "\n/* header\n   -- nested marker\n*/\n\n-- second\n{}",
            PLAYGROUND
        );
        assert_eq!(projection(PLAYGROUND), projection(&new));
    }

    #[test]
    fn leading_comment_before_procedure_keeps_routine() {
        let old = "CREATE OR ALTER PROCEDURE dbo.GetUser\n    @id INT\nAS\nBEGIN\n    SELECT * FROM users WHERE id = @id;\nEND\nGO\n";
        let new = format!("-- procedure header\n\n{}", old);
        assert_eq!(projection(old), projection(&new));
        assert_eq!(
            labels_of(&new, "create_or_alter_procedure_statement"),
            vec!["dbo.GetUser"]
        );
    }

    #[test]
    fn trailing_and_inline_comments_are_layout() {
        let old = "SELECT a.id\nFROM a\nWHERE a.x = 1\n";
        let new = "SELECT a.id -- the id\nFROM a /* source */\nWHERE a.x = 1 -- filter\n";
        assert_eq!(projection(old), projection(new));
    }

    #[test]
    fn quoted_comment_markers_are_string_data() {
        let old = "SELECT '--a' AS x, N'/*b*/' AS y, [c--d] AS z\n";
        let new = "SELECT '--A' AS x, N'/*b*/' AS y, [c--d] AS z\n";
        assert_eq!(
            labels_of(old, "select_item"),
            vec!["'--a' AS x", "N'/*b*/' AS y", "[c--d] AS z"]
        );
        assert_ne!(projection(old), projection(new));
        // Escaped quote does not end the literal early.
        assert_eq!(
            labels_of("SELECT 'it''s -- not a comment' AS s\n", "select_item"),
            vec!["'it''s -- not a comment' AS s"]
        );
    }

    #[test]
    fn unmodeled_statements_are_kept_conservatively() {
        let old = "-- update\nUPDATE users SET active = 1 WHERE id = 7;\n";
        let new = "-- update\nUPDATE users SET active = 0 WHERE id = 7;\n";
        assert_eq!(labels_of(old, "statement"), vec!["UPDATE users"]);
        // Each clause is kept, on a line of its own or not.
        assert_eq!(
            labels_of(old, "statement_line"),
            vec!["SET active = 1", "WHERE id = 7"]
        );
        assert_ne!(projection(old), projection(new));
    }

    // ---- #6: root range is bounded to the actual source ----

    fn root_range(source: &str) -> (u64, u64, u64, u64) {
        let pos = &tree(source)["position"];
        let get = |k: &str| pos[k].as_u64().expect(k);
        (
            get("start_line"),
            get("start_col"),
            get("end_line"),
            get("end_col"),
        )
    }

    fn assert_endpoint_in_source(source: &str) {
        let (sl, sc, el, ec) = root_range(source);
        assert_eq!((sl, sc), (0, 0), "root starts at origin");
        let rows: Vec<&str> = source.split('\n').collect();
        let row = rows
            .get(el as usize)
            .unwrap_or_else(|| panic!("row {} missing", el));
        assert!(
            (ec as usize) <= row.len(),
            "col {} beyond row {:?}",
            ec,
            row
        );
        assert!(row.is_char_boundary(ec as usize));
        assert_eq!(el as usize, rows.len() - 1, "root ends on the last row");
        assert_eq!(ec as usize, rows[rows.len() - 1].len(), "root ends at EOF");
    }

    #[test]
    fn root_range_is_bounded_for_partial_input() {
        // Exact new side of data_config.tsql.incomplete (no final LF).
        let partial = "SELECT\n    u.id,\n    u.name,\n    u.email,\n    COUNT(o.id) AS order_";
        assert_eq!(root_range(partial), (0, 0, 4, 25));
        assert_endpoint_in_source(partial);
    }

    #[test]
    fn root_range_is_bounded_for_boundary_inputs() {
        assert_eq!(root_range(""), (0, 0, 0, 0));
        for src in [
            "",
            "\n",
            "   \n  ",
            PLAYGROUND,
            "SELECT 1",
            "SELECT 1\r\nFROM t\r\n",
            "SELECT 1\r\nFROM t",
            "SELECT N'λ' AS label;\n",
            "SELECT N'λμ'",
            "-- only a comment",
        ] {
            assert_endpoint_in_source(src);
        }
    }

    #[test]
    fn non_ascii_routine_header_does_not_panic() {
        // `ß` upper-cases to `SS` under full Unicode rules; name lookup must
        // stay on byte offsets of the original header.
        let src = "CREATE PROCEDURE ßßß.dbo_x AS SELECT 1\n";
        let out = process_impl(src);
        t::assert_valid_json(&out, "non-ascii routine");
        assert_endpoint_in_source(src);
    }

    #[test]
    fn output_is_deterministic() {
        let src = format!("-- c\n{}", PLAYGROUND);
        assert_eq!(process_impl(&src), process_impl(&src));
    }

    // ---- PR #7 review: whitespace inside literals/quoted identifiers is data ----

    fn assert_semantic(old: &str, new: &str) {
        assert_ne!(projection(old), projection(new), "\nold: {old}\nnew: {new}");
    }

    fn assert_style_only(old: &str, new: &str) {
        assert_eq!(projection(old), projection(new), "\nold: {old}\nnew: {new}");
    }

    #[test]
    fn whitespace_inside_string_literal_is_semantic() {
        // Exact pair from the review comment.
        assert_semantic("SELECT 'a  b' AS value;\n", "SELECT 'a b' AS value;\n");
        assert_eq!(
            labels_of("SELECT 'a  b' AS value;\n", "select_item"),
            vec!["'a  b' AS value"]
        );
        assert_semantic("SELECT 'a\tb' AS v\n", "SELECT 'a b' AS v\n");
        assert_semantic("SELECT ' a' AS v\n", "SELECT 'a' AS v\n");
        assert_semantic("SELECT 'a ' AS v\n", "SELECT 'a' AS v\n");
    }

    #[test]
    fn whitespace_inside_unicode_literal_is_semantic() {
        assert_semantic("SELECT N'a  b' AS v\n", "SELECT N'a b' AS v\n");
        assert_eq!(
            labels_of("SELECT N'a  b' AS v\n", "select_item"),
            vec!["N'a  b' AS v"]
        );
    }

    #[test]
    fn whitespace_after_escaped_quote_stays_inside_literal() {
        // `''` is an escaped quote, not the end of the literal.
        assert_semantic("SELECT 'it''s  x' AS v\n", "SELECT 'it''s x' AS v\n");
        assert_semantic("SELECT '''  ''' AS v\n", "SELECT ''' ''' AS v\n");
    }

    #[test]
    fn whitespace_inside_bracketed_identifier_is_semantic() {
        // Exact pair from the review comment.
        assert_semantic(
            "SELECT [first  name] FROM t\n",
            "SELECT [first name] FROM t\n",
        );
        assert_eq!(
            labels_of("SELECT [first  name]\nFROM t\n", "select_item"),
            vec!["[first  name]"]
        );
        // `]]` is an escaped bracket, not the end of the identifier.
        assert_semantic("SELECT [a]]  b] FROM t\n", "SELECT [a]] b] FROM t\n");
        assert_semantic("SELECT x FROM [my  table]\n", "SELECT x FROM [my table]\n");
    }

    #[test]
    fn whitespace_inside_double_quoted_identifier_is_semantic() {
        assert_semantic("SELECT \"my  col\" FROM t\n", "SELECT \"my col\" FROM t\n");
        assert_semantic(
            "SELECT \"a\"\"  b\" FROM t\n",
            "SELECT \"a\"\" b\" FROM t\n",
        );
    }

    #[test]
    fn whitespace_inside_literal_in_unmodeled_statement_is_semantic() {
        assert_semantic(
            "UPDATE t SET name = 'a  b' WHERE id = 1;\n",
            "UPDATE t SET name = 'a b' WHERE id = 1;\n",
        );
        assert_semantic(
            "CREATE PROCEDURE dbo.p AS\nBEGIN\n    SELECT 'x  y';\nEND\n",
            "CREATE PROCEDURE dbo.p AS\nBEGIN\n    SELECT 'x y';\nEND\n",
        );
    }

    #[test]
    fn whitespace_inside_multiline_literal_is_semantic() {
        // The literal spans lines: leading/trailing whitespace on the inner
        // lines and the line break itself are literal content.
        assert_semantic("SELECT 'a\n  b' AS v\n", "SELECT 'a\nb' AS v\n");
        assert_semantic("SELECT 'a  \nb' AS v\n", "SELECT 'a\nb' AS v\n");
        assert_semantic("SELECT 'a\nb' AS v\n", "SELECT 'a b' AS v\n");
        // A `;` inside the literal at a line end is data.
        assert_semantic("SELECT 'a;\nb' AS v\n", "SELECT 'a\nb' AS v\n");
        // Blank and `GO` lines inside the literal are content, not layout.
        assert_semantic("SELECT 'a\n\nb' AS v\n", "SELECT 'a\nb' AS v\n");
        assert_semantic("SELECT 'a\nGO\nb' AS v\n", "SELECT 'a\nb' AS v\n");
    }

    /// Playground sweep: a select list written one item per line came out as ONE select_item
    /// (`u.id u.name COUNT(o.id) AS order_count`) because each line's comma was dropped.
    #[test]
    fn multi_line_select_list_keeps_one_item_per_column() {
        let source = "SELECT\n    u.id,\n    u.name,\n    COUNT(o.id) AS order_count\nFROM users u\nGROUP BY u.id,\n    u.name\n";
        assert_eq!(
            labels_of(source, "select_item"),
            vec!["u.id", "u.name", "COUNT(o.id) AS order_count"]
        );
        assert_eq!(labels_of(source, "group_by_clause"), vec!["u.id, u.name"]);
    }

    /// Codex review on #12: a call's argument comma is not a column separator, on one line
    /// or across lines.
    #[test]
    fn commas_inside_calls_do_not_split_select_items() {
        assert_eq!(
            labels_of(
                "SELECT\n    COALESCE(a,\n    b) AS value,\n    c\nFROM t\n",
                "select_item"
            ),
            vec!["COALESCE(a, b) AS value", "c"]
        );
        assert_eq!(
            labels_of("SELECT COALESCE(a, b) AS v, c\n", "select_item"),
            vec!["COALESCE(a, b) AS v", "c"]
        );
    }

    #[test]
    fn comma_inside_literal_does_not_split_select_items() {
        assert_eq!(
            labels_of("SELECT 'a,  b' AS v, c\n", "select_item"),
            vec!["'a,  b' AS v", "c"]
        );
        assert_semantic("SELECT 'a,  b' AS v\n", "SELECT 'a, b' AS v\n");
    }

    #[test]
    fn layout_outside_literals_stays_style_only() {
        assert_style_only(
            "SELECT 'a  b' AS value, [first  name], N'x  y', \"q  r\" FROM t;\n",
            "SELECT   'a  b'   AS\tvalue,   [first  name],\tN'x  y',  \"q  r\"   FROM   t ;  \n",
        );
        assert_style_only(
            "SELECT 'a  b' AS v\nFROM [my  t]\nWHERE x = 'p  q'\n",
            "SELECT   'a  b'  AS  v\n   FROM  [my  t]\n\tWHERE  x  =  'p  q'   \n",
        );
        assert_style_only(
            "UPDATE t SET name = 'a  b' WHERE id = 1;\n",
            "  UPDATE   t SET  name =  'a  b'   WHERE id = 1 ;\n",
        );
        assert_style_only(
            "SELECT 'it''s  x' AS v, [a]]  b]\n",
            "SELECT    'it''s  x'   AS v,   [a]]  b]\n",
        );
        // Multi-line literal: layout after the literal closes is still layout.
        assert_style_only("SELECT 'a\n  b' AS v\n", "SELECT 'a\n  b'    AS   v  \n");
    }

    // ---- #8: one node per statement, statements grouped by GO batch ----

    fn type_label(n: &serde_json::Value) -> String {
        format!(
            "{}|{}",
            n["node_type"].as_str().unwrap_or(""),
            n["label"].as_str().unwrap_or("")
        )
    }

    /// Statements of every batch, in source order, as `type|label`.
    fn statements(source: &str) -> Vec<String> {
        let tree = tree(source);
        let mut out = Vec::new();
        for batch in tree["children"].as_array().expect("children") {
            assert_eq!(batch["node_type"], "batch", "root children are batches");
            for statement in batch["children"].as_array().expect("statements") {
                out.push(type_label(statement));
            }
        }
        out
    }

    /// Batches as `label: [statement type|label, ...]`.
    fn batches(source: &str) -> Vec<String> {
        tree(source)["children"]
            .as_array()
            .expect("children")
            .iter()
            .map(|b| {
                let kids: Vec<String> = b["children"]
                    .as_array()
                    .expect("statements")
                    .iter()
                    .map(type_label)
                    .collect();
                format!(
                    "{}: [{}]",
                    b["label"].as_str().unwrap_or(""),
                    kids.join(", ")
                )
            })
            .collect()
    }

    #[test]
    fn go_batches_are_containers_and_removing_go_is_semantic() {
        // Exact source from the issue: each batch holds its statement and the
        // GO is not a sibling node.
        assert_eq!(
            batches("SELECT 1;\nGO\nSELECT 2;\nGO\n"),
            [
                "batch: [select_statement|SELECT]",
                "batch: [select_statement|SELECT]",
            ]
        );
        // Exact repro pair from the issue: removing the GO between two
        // statements merges two batches into one.
        assert_semantic("SELECT 1;\nGO\nSELECT 2;\n", "SELECT 1;\nSELECT 2;\n");
        // ... and so does adding one.
        assert_semantic(
            "SELECT 1;\nSELECT 2;\nSELECT 3;\n",
            "SELECT 1;\nGO\nSELECT 2;\nSELECT 3;\n",
        );
        // Moving a GO keeps the statements but regroups them.
        assert_semantic(
            "SELECT 1;\nGO\nSELECT 2;\nSELECT 3;\n",
            "SELECT 1;\nSELECT 2;\nGO\nSELECT 3;\n",
        );
        // The repeat count is in the batch label; `go` is case-insensitive.
        assert_eq!(
            batches("EXEC p;\ngo 5\n"),
            ["batch GO 5: [statement|EXEC p]"]
        );
        assert_semantic("EXEC p;\nGO\n", "EXEC p;\nGO 5\n");
        assert_semantic("EXEC p;\nGO 5\n", "EXEC p;\nGO 6\n");
        // `GO 1` runs the batch once, exactly like `GO`; leading zeros are layout.
        assert_style_only("EXEC p;\nGO\n", "EXEC p;\nGO 1\n");
        assert_style_only("EXEC p;\nGO 5\n", "EXEC p;\nGO 005\n");
        // The script's last batch runs at end of input whether or not a plain
        // GO follows it, so a trailing GO is not a change (but GO 5 is).
        assert_style_only("SELECT 1;\nSELECT 2;\nGO\n", "SELECT 1;\nSELECT 2;\n");
        assert_semantic("SELECT 1;\nSELECT 2;\nGO 5\n", "SELECT 1;\nSELECT 2;\n");
        // A script without GO is one batch: statements keep their depth.
        assert_eq!(
            batches("SELECT 1;\nSELECT 2;\n"),
            ["batch: [select_statement|SELECT, select_statement|SELECT]"]
        );
        // A batch-scoped definition ends at its GO, not at the end of the file.
        assert_eq!(
            batches(
                "CREATE PROCEDURE dbo.p AS\nBEGIN\n    SELECT 1;\n    SELECT 2;\nEND\nGO\nEXEC dbo.p;\n"
            ),
            [
                "batch: [create_or_alter_procedure_statement|dbo.p]",
                "batch: [statement|EXEC dbo.p]",
            ]
        );
        // Batches without statements are not nodes.
        assert_eq!(
            batches("GO\n-- c\nGO 3\nSELECT 1;\nGO\n\nGO\n"),
            ["batch: [select_statement|SELECT]"]
        );
        assert!(tree("GO\nGO 2\n")["children"]
            .as_array()
            .expect("children")
            .is_empty());
        // GO inside a literal is data, not a separator.
        assert_eq!(
            batches("SELECT 'a\nGO\nb' AS v\n"),
            ["batch: [select_statement|SELECT]"]
        );
        // Swapping two statements of a batch is a reorder of its children.
        let (old, new) = ("SELECT 1;\nSELECT 2;\nGO\n", "SELECT 2;\nSELECT 1;\nGO\n");
        assert_semantic(old, new);
        let mut sorted_old = projection(old);
        let mut sorted_new = projection(new);
        sorted_old.sort();
        sorted_new.sort();
        assert_eq!(sorted_old, sorted_new, "same nodes, different order");
    }

    /// Byte offset of a 0-based (line, byte col), as core's ledger computes it.
    fn byte_offset(source: &str, line: u64, col: u64) -> usize {
        source
            .split('\n')
            .take(line as usize)
            .map(|l| l.len() + 1)
            .sum::<usize>()
            + col as usize
    }

    /// Core's parser-fidelity rule (external_ledger.judge_parse `units`): the
    /// root's children are the statements, except that a node spanning more
    /// than one reference statement start is a grouping container and is
    /// replaced by its own children, recursively.
    fn judge_units(source: &str, reference_starts: &[usize]) -> Vec<usize> {
        fn units(
            source: &str,
            starts: &[usize],
            nodes: &[serde_json::Value],
            out: &mut Vec<usize>,
        ) {
            for node in nodes {
                let p = &node["position"];
                let get = |k: &str| p[k].as_u64().expect(k);
                let lo = byte_offset(source, get("start_line"), get("start_col"));
                let hi = byte_offset(source, get("end_line"), get("end_col"));
                let inside = starts.iter().filter(|&&s| lo <= s && s < hi).count();
                let kids = node["children"].as_array().expect("children");
                if inside > 1 && !kids.is_empty() {
                    units(source, starts, kids, out);
                } else {
                    out.push(lo);
                }
            }
        }
        let tree = tree(source);
        let mut out = Vec::new();
        units(
            source,
            reference_starts,
            tree["children"].as_array().expect("children"),
            &mut out,
        );
        out
    }

    /// Shaped like ScriptDom's SelectStatementTests160.sql (core#336): a
    /// leading comment, twelve statements with and without `;`, a comment in
    /// the middle, and a trailing `GO` without a final newline.
    const SELECT_160_SHAPE: &str = "-- Test Where using IS [NOT] DISTINCT FROM\n\
        SELECT a.n, b.id FROM a, b WHERE a.id IS NOT DISTINCT FROM 1;\n\
        SELECT a.n, b.id FROM a, b WHERE a.id IS DISTINCT FROM 1;\n\
        SELECT a.n, b.id FROM a, b WHERE a.id IS NOT DISTINCT FROM NULL;\n\
        SELECT a.n, b.id FROM a, b WHERE a.id IS DISTINCT FROM NULL;\n\
        SELECT a.n, b.id FROM a, b WHERE a.id IS NOT NULL;\n\
        SELECT a.n, b.id FROM a, b WHERE a.id IS NULL;\n\
        \n\
        -- with a subquery\n\
        SELECT a.n FROM a WHERE a.n IS DISTINCT FROM SOME (SELECT b.n FROM b)\n\
        SELECT a.n FROM a WHERE a.n IS DISTINCT FROM ANY (SELECT b.n FROM b)\n\
        SELECT a.n FROM a WHERE a.n IS DISTINCT FROM ALL (SELECT b.n FROM b)\n\
        \n\
        SELECT a.n FROM a WHERE a.n IS NOT DISTINCT FROM SOME (SELECT b.n FROM b)\n\
        SELECT a.n FROM a WHERE a.n IS NOT DISTINCT FROM ANY (SELECT b.n FROM b)\n\
        SELECT a.n FROM a WHERE a.n IS NOT DISTINCT FROM ALL (SELECT b.n FROM b)\n\
        GO";

    /// Reference statement starts: every line-initial `SELECT`.
    fn line_initial_selects(source: &str) -> Vec<usize> {
        let mut starts = Vec::new();
        let mut offset = 0;
        for line in source.split('\n') {
            if line.starts_with("SELECT") {
                starts.push(offset);
            }
            offset += line.len() + 1;
        }
        starts
    }

    #[test]
    fn trailing_go_is_not_a_statement_by_the_core_judge() {
        let reference = line_initial_selects(SELECT_160_SHAPE);
        assert_eq!(reference.len(), 12);
        // Exactly the 12 reference statements, none at the GO.
        assert_eq!(judge_units(SELECT_160_SHAPE, &reference), reference);
        let whole = tree(SELECT_160_SHAPE);
        let batch = &whole["children"][0];
        assert_eq!(whole["children"].as_array().map(Vec::len), Some(1));
        assert_eq!(batch["children"].as_array().map(Vec::len), Some(12));
        // The batch starts at its first statement, not at the comment, and
        // ends at the end of its GO line.
        let p = &batch["position"];
        assert_eq!(
            (p["start_line"].as_u64(), p["start_col"].as_u64()),
            (Some(1), Some(0))
        );
        assert_eq!(
            (p["end_line"].as_u64(), p["end_col"].as_u64()),
            (Some(16), Some(2))
        );

        // A GO between statements splits the batch; the judge still sees 12.
        let split =
            SELECT_160_SHAPE.replacen("\n\n-- with a subquery", "\nGO\n-- with a subquery", 1);
        let split_reference = line_initial_selects(&split);
        assert_eq!(split_reference.len(), 12);
        assert_eq!(judge_units(&split, &split_reference), split_reference);
        assert_eq!(
            tree(&split)["children"].as_array().map(Vec::len),
            Some(2),
            "two batches"
        );
        // Removing that GO is a semantic change.
        assert_semantic(&split, SELECT_160_SHAPE);

        // A one-statement batch is itself a unit and starts at the statement.
        let single = "-- lead\nSELECT 1\nGO\n\n-- next\nSELECT 2;\nGO\n";
        let reference = line_initial_selects(single);
        assert_eq!(judge_units(single, &reference), reference);
    }

    #[test]
    fn leading_byte_order_mark_is_not_part_of_the_first_statement() {
        // ScriptDom's ShiftOperatorTests160.sql starts with a UTF-8 BOM; the
        // reference statement starts after it (byte 3).
        let src = "\u{feff}SELECT 1 << 1 >> 1\nGO\n\nSELECT c1 FROM t1\nGO\n";
        let reference = vec![3, line_initial_selects(src)[0]];
        assert_eq!(judge_units(src, &reference), reference);
        assert_eq!(
            statements(src),
            ["select_statement|SELECT", "select_statement|SELECT"]
        );
        assert_eq!(labels_of(src, "select_clause"), ["1 << 1 >> 1", "c1"]);
        // A BOM is encoding, not content.
        assert_style_only(src, &src['\u{feff}'.len_utf8()..]);
        // A BOM-prefixed GO line is still a separator.
        assert_eq!(
            batches("\u{feff}GO\nSELECT 1\n"),
            ["batch: [select_statement|SELECT]"]
        );
    }

    #[test]
    fn consecutive_statements_are_separate_top_level_nodes() {
        // Exact shape from the issue: two statements, not two select_clauses.
        assert_eq!(
            statements("SELECT 1;\nSELECT 2;"),
            ["select_statement|SELECT", "select_statement|SELECT"]
        );
        assert_eq!(
            labels_of("SELECT 1;\nSELECT 2;", "select_clause"),
            ["1", "2"]
        );
        // Several statements on one line; the second starts after the `;`.
        let same_line = tree("SELECT 1; SELECT 2;");
        let same_line = &same_line["children"][0];
        assert_eq!(same_line["children"].as_array().map(Vec::len), Some(2));
        assert_eq!(same_line["children"][1]["position"]["start_col"], 10);
        // Without semicolons, a statement keyword at the start of a line
        // begins the next statement.
        assert_eq!(
            statements(
                "DECLARE @x int\nSET @x = 1\nSELECT @x\nFROM t\nWHERE a = @x\n\
                 UPDATE t\nSET a = 1\nWHERE b = 2\nDELETE FROM t WHERE a = 2\n"
            ),
            [
                "statement|DECLARE @x INT",
                "statement|SET @x = 1",
                "select_statement|SELECT",
                "statement|UPDATE t",
                "statement|DELETE FROM t",
            ]
        );
        // Moving a statement is visible at statement level.
        assert_semantic("SELECT 1;\nSELECT 2;\n", "SELECT 2;\nSELECT 1;\n");
        assert_style_only("SELECT 1;\nSELECT 2;\n", "SELECT 1;   SELECT 2;\n");
    }

    #[test]
    fn compound_statements_stay_whole() {
        for (source, expected) in [
            (
                "INSERT INTO t (a)\nSELECT 1\nUNION ALL\nSELECT 2\nSELECT 3\n",
                vec!["statement|INSERT INTO t (a)", "select_statement|SELECT"],
            ),
            (
                ";WITH c AS (\n    SELECT 1 AS a\n)\nSELECT a FROM c\nSELECT 2\n",
                vec!["statement|WITH c AS (", "select_statement|SELECT"],
            ),
            (
                "IF @x = 1\n    SELECT 1\nELSE IF @x = 2\n    SELECT 2\nELSE\nBEGIN\n    SELECT 3;\n    SELECT 4;\nEND\nSELECT 5\n",
                vec!["statement|IF @x = 1", "select_statement|SELECT"],
            ),
            (
                "IF @x = 1 SELECT 1; ELSE SELECT 2;\nSELECT 3;\n",
                vec!["statement|IF @x = 1", "select_statement|SELECT"],
            ),
            (
                "BEGIN TRY\n    SELECT 1/0;\nEND TRY\nBEGIN CATCH\n    SELECT ERROR_MESSAGE();\nEND CATCH;\nBEGIN TRAN;\nCOMMIT;\n",
                vec!["statement|BEGIN TRY", "statement|BEGIN TRAN", "statement|COMMIT"],
            ),
            (
                "MERGE t AS tgt\nUSING s AS src ON tgt.id = src.id\nWHEN MATCHED THEN\n    UPDATE SET tgt.v = src.v\nWHEN NOT MATCHED THEN\n    INSERT (id, v) VALUES (src.id, src.v);\nSELECT 1;\n",
                vec!["statement|MERGE t AS tgt", "select_statement|SELECT"],
            ),
            (
                "DECLARE c CURSOR FOR\nSELECT a FROM t\nOPEN c\n",
                vec!["statement|DECLARE c CURSOR FOR", "statement|OPEN c"],
            ),
            (
                "ALTER TABLE t\nDROP COLUMN b\nDROP TABLE u\n",
                vec!["statement|ALTER TABLE t", "statement|DROP TABLE u"],
            ),
            (
                "SELECT b\nFROM t WITH (NOLOCK)\nGROUP BY b\nWITH ROLLUP\nORDER BY b\nOFFSET 1 ROWS\nFETCH NEXT 2 ROWS ONLY;\n",
                vec!["select_statement|SELECT"],
            ),
            (
                "SELECT CASE WHEN a = 1 THEN 'x'\nELSE 'y' END AS c\nFROM t\nWHERE a IN (\nSELECT a FROM u)\n",
                vec!["select_statement|SELECT"],
            ),
            (
                "IF UPDATE(a)\n    PRINT 1\nPRINT 2\n",
                vec!["statement|IF UPDATE(a)", "statement|PRINT 2"],
            ),
        ] {
            assert_eq!(statements(source), expected, "{source}");
        }
    }

    #[test]
    fn segmentation_survives_malformed_input() {
        // Unbalanced quotes/brackets/blocks, NUL, CRLF and stray separators:
        // always a valid tree with unique ids and ordered ranges, never a panic.
        let atoms = [
            "SELECT", " ", "\n", "GO", "GO 3", ";", "'", "\"", "[", "]", "(", ")", "--", "/*",
            "*/", "BEGIN", "END", "CASE", "IF", "ELSE", "WITH", "a", "λ", "\r\n", "INSERT",
            "MERGE", "\u{0}", "ß", "TRY", "CATCH", "UPDATE", "SET", ",", "ALTER", "AS", "N'",
        ];
        fn walk(node: &serde_json::Value, ids: &mut std::collections::HashSet<String>) {
            assert!(ids.insert(node["id"].as_str().expect("id").to_string()));
            let p = &node["position"];
            let get = |k: &str| p[k].as_u64().expect(k);
            assert!((get("end_line"), get("end_col")) >= (get("start_line"), get("start_col")));
            for child in node["children"].as_array().expect("children") {
                walk(child, ids);
            }
        }
        let mut seed: u64 = 12345;
        let mut next = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as usize
        };
        for _ in 0..3000 {
            let src: String = (0..next() % 30)
                .map(|_| atoms[next() % atoms.len()])
                .collect();
            let out = process_impl(&src);
            assert_eq!(out, process_impl(&src), "deterministic: {src:?}");
            let tree: serde_json::Value = serde_json::from_str(&out).expect("json");
            walk(&tree, &mut std::collections::HashSet::new());
        }
    }

    /// Every node's type and label, without positions.
    fn outline(source: &str) -> Vec<(String, String)> {
        fn walk(node: &SemanticNode, out: &mut Vec<(String, String)>) {
            out.push((node.node_type.clone(), node.label.clone()));
            node.children.iter().for_each(|child| walk(child, out));
        }
        let mut out = Vec::new();
        walk(&parse_source(source), &mut out);
        out
    }

    /// core#382: these edits change how a script is written, not what it does.
    #[test]
    fn keyword_case_comments_and_clause_line_breaks_do_not_change_the_tree() {
        for (old, new) in [
            (
                "SELECT a, b AS n FROM t WHERE c = 'X' AND d IS NOT NULL ORDER BY a DESC;",
                "select a, b as n from t where c = 'X' and d is not null order by a desc;",
            ),
            (
                "SELECT c.name, COUNT(*) FROM c LEFT JOIN o ON o.id = c.id GROUP BY c.name HAVING COUNT(*) > 2;",
                "SELECT c.name, count(*)\nFROM c\nLEFT JOIN o ON o.id = c.id\nGROUP BY c.name\nHAVING COUNT(*) > 2;",
            ),
            ("INSERT INTO t (a, b) VALUES (1, 'Two');", "insert into t (a, b) -- x\n  values (1, 'Two');"),
            ("UPDATE t SET a = 1 FROM t WHERE id = 7;", "UPDATE t\n  SET a = 1 /* n */\n  FROM t\n  WHERE id = 7;"),
            ("DELETE FROM t WHERE id IN (1, 2);", "delete from t\nwhere id in (1, 2);"),
            ("CREATE TABLE t (id INT, [n] VARCHAR(9));", "create table t (id int, [n] varchar(9));"),
            ("DECLARE @x INT;", "declare @x int;"),
        ] {
            assert_eq!(outline(old), outline(new), "{old}\n{new}");
        }
    }

    const SCRIPTS: &[&str] = &[
        "CREATE PROCEDURE dbo.p @a INT = 1, @b DECIMAL(10, 2) OUTPUT WITH EXECUTE AS OWNER AS BEGIN \
         SET NOCOUNT ON; SELECT a, b FROM t WHERE a = @a AND b IN (SELECT b FROM u) ORDER BY b; \
         IF @a > 1 BEGIN UPDATE t SET a = 1, b = 2 WHERE c = 'x'; RETURN; END ELSE PRINT 'no'; \
         BEGIN TRY DELETE FROM t WHERE a = -1; END TRY BEGIN CATCH THROW; END CATCH; END",
        "CREATE FUNCTION f (@a INT, @b AS INT) RETURNS TABLE AS RETURN (SELECT a, COUNT(*) AS n FROM t GROUP BY a)",
        "ALTER VIEW v AS SELECT a, b FROM t LEFT JOIN u ON t.a = u.a WHERE t.b <> 2",
        "CREATE TRIGGER tr ON t AFTER INSERT, UPDATE AS IF UPDATE(a) EXEC p @x = 1, @y = 'z'",
        "WITH a AS (SELECT x, y FROM t), b (z) AS (SELECT 1) INSERT INTO u (x, z) SELECT a.x, b.z FROM a CROSS JOIN b",
        "MERGE t AS d USING (SELECT * FROM s) AS s ON (d.id = s.id) WHEN MATCHED AND d.v <> s.v \
         THEN UPDATE SET d.v = s.v, d.w = 1 WHEN NOT MATCHED THEN INSERT (id, v) VALUES (s.id, s.v)",
        "CREATE TABLE t (id INT NOT NULL, n VARCHAR(9) DEFAULT (1), CONSTRAINT fk FOREIGN KEY (id) REFERENCES u (id) ON DELETE SET NULL)",
        "DECLARE @a INT = 1, @t TABLE (a INT, b INT)",
        "ALTER TABLE t ADD a INT, b DECIMAL(9, 2)",
        "UPDATE t SET a = CASE WHEN b = 1 THEN 2 ELSE 3 END, c = 4 FROM t WHERE d = 1",
        "INSERT INTO t (a, b) VALUES (1, 'a, (b)'), (2, [c ) d])",
    ];

    /// The tokens of a one-line script, each with whether a space comes before it.
    fn words(source: &str) -> Vec<(String, bool)> {
        tokenize(&[source])
            .iter()
            .map(|t| {
                let spaced = t.col > 0 && source.as_bytes()[t.col - 1] == b' ';
                (source[t.col..t.end_col].to_string(), spaced)
            })
            .collect()
    }

    /// tsql-parser#8: formatting a script is not a change, whatever its statements are.
    #[test]
    fn line_breaks_do_not_change_the_tree() {
        for script in SCRIPTS {
            let expected = outline(script);
            assert!(!expected.is_empty());
            let words = words(script);
            // Break the line before each token in turn, and then before all of them. A break before
            // a statement's first word can start a statement, which is not formatting.
            let breaks = |at: &dyn Fn(usize) -> bool| -> String {
                let mut text = String::new();
                for (i, (word, spaced)) in words.iter().enumerate() {
                    let starts_statement =
                        STATEMENT_KEYWORDS.contains(&word.to_ascii_uppercase().as_str());
                    if *spaced && at(i) && !starts_statement {
                        text.push_str("\n   ");
                    } else if *spaced {
                        text.push(' ');
                    }
                    text.push_str(word);
                }
                text
            };
            for at in 0..words.len() {
                let broken = breaks(&|i| i == at);
                assert_eq!(outline(&broken), expected, "{broken}");
            }
            let broken = breaks(&|_| true);
            assert_eq!(outline(&broken), expected, "{broken}");
            let commented = broken.replace("\n   ", " -- note, (x\n");
            assert_eq!(outline(&commented), expected, "{commented}");
        }
    }

    #[test]
    fn removing_or_replacing_any_word_changes_the_tree() {
        for script in SCRIPTS {
            let expected = outline(script);
            let words = words(script);
            for at in 0..words.len() {
                for replacement in ["", "zz"] {
                    let text: String = words
                        .iter()
                        .enumerate()
                        .map(|(i, (word, spaced))| {
                            let word = if i == at { replacement } else { word };
                            format!("{}{}", if *spaced { " " } else { "" }, word)
                        })
                        .collect();
                    // A `;` between statements, and the comma or the word between two parts.
                    if matches!(words[at].0.as_str(), ";" | ",") && replacement.is_empty() {
                        continue;
                    }
                    assert_ne!(outline(&text), expected, "{text}");
                }
            }
        }
    }

    #[test]
    fn word_lists_are_sorted() {
        for list in [
            KEYWORDS,
            TYPES,
            FUNCTIONS,
            STATEMENT_KEYWORDS,
            DROPPABLE_OBJECTS,
            CONTINUATION_WORDS,
        ] {
            assert!(list.is_sorted());
        }
    }

    #[test]
    fn a_routine_holds_its_statements() {
        let source = "CREATE PROC dbo.p\n  @a INT\nAS\nBEGIN\n  IF @a = 1\n  BEGIN\n    SELECT 1;\n    EXEC q;\n  END\nEND\n";
        assert_eq!(
            projection(source)[2..],
            [
                "    create_or_alter_procedure_statement|dbo.p",
                "      statement_line|CREATE PROC dbo.p",
                "      statement_line|@a INT",
                "      statement|BEGIN",
                "        statement|IF @a = 1",
                "          statement_line|BEGIN",
                "          select_statement|SELECT",
                "            select_clause|1",
                "              select_item|1",
                "          statement|EXEC q",
                "          statement_line|END",
                "        statement_line|END",
            ]
        );
    }

    #[test]
    fn spellings_with_one_meaning_are_the_same() {
        for (old, new) in [
            (
                "MERGE a USING b ON a.i=b.i WHEN MATCHED THEN DELETE;",
                "MERGE INTO a\nUSING b\nON a.i = b.i WHEN MATCHED THEN DELETE;",
            ),
            (
                "SELECT a FROM t WHERE a IS NOT DISTINCT FROM NULL",
                "SELECT a FROM t WHERE a IS NULL",
            ),
            (
                "SELECT a FROM t WHERE a IS DISTINCT FROM NULL",
                "SELECT a FROM t WHERE a IS NOT NULL",
            ),
            (
                "SELECT a FROM t WHERE a = SOME (SELECT b FROM u)",
                "SELECT a FROM t WHERE a = ANY (SELECT b\n FROM u)",
            ),
            (
                "SELECT a FROM t x JOIN (SELECT b FROM u) [y] ON 1 = 1",
                "SELECT a FROM t AS x JOIN (SELECT b FROM u) AS [y] ON 1 = 1",
            ),
            (
                "SELECT f( a,b ) FROM t WHERE a>=-1",
                "SELECT f(a, b) FROM t WHERE a >= -1",
            ),
        ] {
            assert_eq!(outline(old), outline(new), "{old}\n{new}");
        }
        for (old, new) in [
            ("SELECT 'a,b' FROM t", "SELECT 'a, b' FROM t"),
            ("SELECT '( a' FROM t", "SELECT '(a' FROM t"),
            ("SELECT [a=b] FROM t", "SELECT [a = b] FROM t"),
            (
                "SELECT a FROM t WHERE a IS NOT DISTINCT FROM 1",
                "SELECT a FROM t WHERE a IS DISTINCT FROM 1",
            ),
            (
                "SELECT a FROM t WHERE a = -1",
                "SELECT a FROM t WHERE a = 1",
            ),
        ] {
            assert_ne!(outline(old), outline(new), "{old}\n{new}");
        }
    }

    #[test]
    fn deep_nesting_is_bounded() {
        for unit in [
            "BEGIN ",
            "IF 1 = 1 BEGIN ",
            "IF 1 = 1 ",
            "CREATE PROC p AS ",
            "ELSE ",
        ] {
            let source = unit.repeat(3000);
            let out = process_impl(&source);
            assert!(
                serde_json::from_str::<serde_json::Value>(&out).is_ok(),
                "{unit}"
            );
        }
    }

    #[test]
    fn names_strings_and_nested_clauses_stay_as_written() {
        for (old, new) in [
            ("SELECT 'from' FROM t;", "SELECT 'FROM' FROM t;"),
            ("SELECT [from] FROM t;", "SELECT [FROM] FROM t;"),
            ("SELECT Abc FROM t;", "SELECT abc FROM t;"),
            (
                "SELECT t.[a], x.left FROM t;",
                "SELECT t.[a], x.LEFT FROM t;",
            ),
            ("SELECT dbo.max(a) FROM t;", "SELECT dbo.MAX(a) FROM t;"),
            ("SELECT @from FROM t;", "SELECT @FROM FROM t;"),
            (
                "SELECT [a]] GROUP BY x] FROM t;",
                "SELECT [a]] GROUP  BY x] FROM t;",
            ),
            ("SELECT varchar FROM t;", "SELECT VARCHAR FROM t;"),
            ("SELECT a int FROM t;", "SELECT a INT FROM t;"),
            ("CREATE TABLE t (bit INT);", "CREATE TABLE t (BIT INT);"),
            (
                "INSERT INTO rank(a) VALUES (1);",
                "INSERT INTO RANK(a) VALUES (1);",
            ),
        ] {
            assert_ne!(outline(old), outline(new), "{old} / {new}");
        }
        let clauses = |source: &str| -> Vec<String> {
            let node = &parse_source(source).children[0].children[0];
            node.children
                .iter()
                .map(|c| format!("{} {}", c.node_type, c.label))
                .collect()
        };
        assert_eq!(
            clauses("SELECT ROW_NUMBER() OVER (ORDER BY a) FROM t WHERE id IN (SELECT id FROM u WHERE x = 1);"),
            [
                "select_clause ROW_NUMBER() OVER (ORDER BY a)",
                "from_clause t",
                "where_clause id IN (SELECT id FROM u WHERE x = 1)",
            ]
        );
        assert_eq!(
            clauses("SELECT LEFT(a, 1) FROM t WHERE a IS DISTINCT FROM b;"),
            [
                "select_clause LEFT(a, 1)",
                "from_clause t",
                "where_clause a IS DISTINCT FROM b"
            ]
        );
    }

    #[test]
    fn clauses_that_share_a_line_have_their_own_positions() {
        let source = "SELECT a FROM t  WHERE b = 'é' ORDER BY a;";
        let select = parse_source(source).children[0].children[0].clone();
        let text: Vec<&str> = select
            .children
            .iter()
            .map(|c| &source[c.position.start_col as usize..c.position.end_col as usize])
            .collect();
        assert_eq!(text, ["SELECT a", "FROM t", "WHERE b = 'é'", "ORDER BY a"]);
    }
}
