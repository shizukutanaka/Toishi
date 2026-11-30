//! Zero-dependency structural / AST diff normalization (spec §2.2 / §9).
//!
//! Line-level diffs split a recurring pattern when identifiers are renamed
//! (`user_id` vs `token`), when statements are reformatted across lines, or
//! when unchanged code is moved. This module provides a deterministic,
//! language-aware structural normalization mode (`--diff-mode ast`) using
//! only the Rust standard library:
//!
//! 1. Language-aware comment stripping (Rust, JS/TS, Python, Go, C-like, generic).
//! 2. Balanced-delimiter statement joining (`()`, `[]`, `{}`).
//! 3. Token-level normalization: string literals -> `⟨S⟩`, numeric literals -> `⟨N⟩`,
//!    keywords, PascalCase types, and member/method names (`.foo` / `::foo`)
//!    preserved, and local variable identifiers alpha-renamed per commit to
//!    `⟨I0⟩`, `⟨I1⟩`, ... in deterministic first-appearance order.
//! 4. Code-motion cancellation: identical structural statements removed and
//!    re-added within the same commit cancel out so moved code does not pollute
//!    the change fingerprint.

use crate::normalize::{fingerprint, NUMBER_PLACEHOLDER, STRING_PLACEHOLDER};
use crate::sanitize::REDACTED;
use crate::{DiffLine, NormLine};
use std::collections::{BTreeMap, BTreeSet};

/// Diff normalization mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiffMode {
    /// Line-by-line literal normalization (v0.1 default).
    #[default]
    Line,
    /// Structural / AST normalization with alpha-renaming and code-motion cancellation.
    Ast,
}

impl DiffMode {
    pub fn as_str(self) -> &'static str {
        match self {
            DiffMode::Line => "line",
            DiffMode::Ast => "ast",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "line" => Ok(DiffMode::Line),
            "ast" => Ok(DiffMode::Ast),
            other => Err(format!(
                "invalid --diff-mode '{other}': expected 'line' or 'ast'"
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Language {
    Rust,
    JsTs,
    Python,
    Go,
    CLike,
    Generic,
}

impl Language {
    fn from_path(path: &str) -> Self {
        let ext = path.rsplit('.').next().unwrap_or("");
        match ext {
            "rs" => Language::Rust,
            "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" => Language::JsTs,
            "py" | "pyi" => Language::Python,
            "go" => Language::Go,
            "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "java" | "kt" | "swift" | "cs" => {
                Language::CLike
            }
            _ => Language::Generic,
        }
    }

    fn uses_slash_comments(self) -> bool {
        matches!(
            self,
            Language::Rust | Language::JsTs | Language::Go | Language::CLike
        )
    }

    fn uses_hash_comments(self) -> bool {
        matches!(self, Language::Python | Language::Generic)
    }
}

/// Strip line comments (`//` or `#`) and inline `/* ... */` comments outside
/// string literals.
fn strip_comments(line: &str, lang: Language) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    let mut in_quote: Option<char> = None;

    while i < chars.len() {
        let c = chars[i];
        if let Some(q) = in_quote {
            out.push(c);
            if c == '\\' && i + 1 < chars.len() {
                i += 1;
                out.push(chars[i]);
            } else if c == q {
                in_quote = None;
            }
            i += 1;
            continue;
        }
        if c == '"' || c == '\'' || c == '`' {
            in_quote = Some(c);
            out.push(c);
            i += 1;
            continue;
        }
        if lang.uses_slash_comments() && c == '/' && i + 1 < chars.len() {
            if chars[i + 1] == '/' {
                break; // rest of line is comment
            }
            if chars[i + 1] == '*' {
                i += 2;
                while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                    i += 1;
                }
                i = (i + 2).min(chars.len());
                out.push(' ');
                continue;
            }
        }
        if lang.uses_hash_comments() && c == '#' {
            break;
        }
        out.push(c);
        i += 1;
    }
    out
}

/// Net delimiter depth change (`+` for open, `-` for close) outside strings.
fn delimiter_delta(s: &str) -> i32 {
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    let mut in_quote: Option<char> = None;
    let mut delta = 0i32;
    while i < chars.len() {
        let c = chars[i];
        if let Some(q) = in_quote {
            if c == '\\' && i + 1 < chars.len() {
                i += 2;
                continue;
            }
            if c == q {
                in_quote = None;
            }
            i += 1;
            continue;
        }
        match c {
            '"' | '\'' | '`' => in_quote = Some(c),
            '(' | '[' | '{' => delta += 1,
            ')' | ']' | '}' => delta -= 1,
            _ => {}
        }
        i += 1;
    }
    delta
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Ident(String),
    Placeholder(&'static str),
    Punct(String),
}

fn is_keyword(word: &str) -> bool {
    matches!(
        word,
        "if" | "else"
            | "elif"
            | "for"
            | "while"
            | "loop"
            | "match"
            | "switch"
            | "case"
            | "default"
            | "return"
            | "break"
            | "continue"
            | "let"
            | "const"
            | "var"
            | "mut"
            | "fn"
            | "def"
            | "func"
            | "function"
            | "class"
            | "struct"
            | "enum"
            | "trait"
            | "impl"
            | "interface"
            | "type"
            | "pub"
            | "async"
            | "await"
            | "try"
            | "catch"
            | "except"
            | "finally"
            | "throw"
            | "raise"
            | "import"
            | "export"
            | "from"
            | "use"
            | "mod"
            | "package"
            | "in"
            | "of"
            | "as"
            | "is"
            | "not"
            | "and"
            | "or"
            | "true"
            | "false"
            | "null"
            | "nil"
            | "None"
            | "Some"
            | "Ok"
            | "Err"
            | "self"
            | "Self"
            | "this"
            | "super"
            | "new"
            | "yield"
            | "defer"
            | "go"
            | "select"
            | "chan"
            | "where"
            | "unsafe"
            | "static"
            | "ref"
            | "move"
            | "dyn"
            | "with"
            | "pass"
            | "lambda"
            | "assert"
            | "void"
            | "bool"
            | "int"
            | "str"
            | "string"
            | "usize"
            | "isize"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "f32"
            | "f64"
    )
}

/// Tokenize a comment-stripped statement into structural tokens.
fn tokenize(stmt: &str) -> Vec<Token> {
    let chars: Vec<char> = stmt.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;

    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        // Preserve already-redacted placeholder `⟨R⟩`.
        if c == '⟨' && i + 2 < chars.len() && chars[i + 2] == '⟩' {
            match chars[i + 1] {
                'R' => tokens.push(Token::Placeholder(REDACTED)),
                'S' => tokens.push(Token::Placeholder(STRING_PLACEHOLDER)),
                'N' => tokens.push(Token::Placeholder(NUMBER_PLACEHOLDER)),
                _ => tokens.push(Token::Punct(c.to_string())),
            }
            i += 3;
            continue;
        }
        // String literal.
        if c == '"' || c == '\'' || c == '`' {
            i += 1;
            while i < chars.len() {
                if chars[i] == '\\' {
                    i += 2;
                    continue;
                }
                if chars[i] == c {
                    i += 1;
                    break;
                }
                i += 1;
            }
            tokens.push(Token::Placeholder(STRING_PLACEHOLDER));
            continue;
        }
        // Numeric literal.
        if c.is_ascii_digit() {
            if c == '0'
                && i + 2 < chars.len()
                && (chars[i + 1] == 'x' || chars[i + 1] == 'X')
                && chars[i + 2].is_ascii_hexdigit()
            {
                i += 2;
                while i < chars.len() && (chars[i].is_ascii_hexdigit() || chars[i] == '_') {
                    i += 1;
                }
            } else {
                while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '_') {
                    i += 1;
                }
                if i + 1 < chars.len() && chars[i] == '.' && chars[i + 1].is_ascii_digit() {
                    i += 1;
                    while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '_') {
                        i += 1;
                    }
                }
            }
            tokens.push(Token::Placeholder(NUMBER_PLACEHOLDER));
            continue;
        }
        // Identifier.
        if c.is_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let ident: String = chars[start..i].iter().collect();
            tokens.push(Token::Ident(ident));
            continue;
        }
        // Two-character operators.
        if i + 1 < chars.len() {
            let pair = (c, chars[i + 1]);
            if matches!(
                pair,
                ('-', '>')
                    | ('=', '>')
                    | (':', ':')
                    | ('=', '=')
                    | ('!', '=')
                    | ('<', '=')
                    | ('>', '=')
                    | ('&', '&')
                    | ('|', '|')
                    | ('?', '.')
                    | ('.', '.')
                    | ('+', '=')
                    | ('-', '=')
                    | ('*', '=')
                    | ('/', '=')
                    | (':', '=')
            ) {
                tokens.push(Token::Punct(format!("{}{}", pair.0, pair.1)));
                i += 2;
                continue;
            }
        }
        tokens.push(Token::Punct(c.to_string()));
        i += 1;
    }
    tokens
}

fn is_pascal_case_type(ident: &str) -> bool {
    let mut chars = ident.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_uppercase() && chars.any(|c| c.is_ascii_lowercase())
}

/// Render tokens into a canonical structural string, alpha-renaming local
/// identifiers using `alpha_map` while preserving keywords, PascalCase types,
/// and member/method names (tokens after `.` or `::`).
fn render_structural(tokens: &[Token], alpha_map: &mut BTreeMap<String, String>) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(tokens.len());
    for (idx, tok) in tokens.iter().enumerate() {
        match tok {
            Token::Placeholder(p) => parts.push((*p).to_string()),
            Token::Punct(p) => parts.push(p.clone()),
            Token::Ident(ident) => {
                let prev_is_member = idx > 0
                    && matches!(
                        &tokens[idx - 1],
                        Token::Punct(p) if p == "." || p == "::" || p == "?."
                    );
                if is_keyword(ident) || prev_is_member || is_pascal_case_type(ident) {
                    parts.push(ident.clone());
                } else {
                    let next_id = alpha_map.len();
                    let alias = alpha_map
                        .entry(ident.clone())
                        .or_insert_with(|| format!("⟨I{next_id}⟩"));
                    parts.push(alias.clone());
                }
            }
        }
    }
    // Compact canonical formatting around member/call punctuation so spacing
    // differences never split a pattern.
    let mut out = String::new();
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            let prev = parts[i - 1].as_str();
            let cur = part.as_str();
            let tight = matches!(prev, "." | "::" | "?." | "(" | "[" | "!")
                || matches!(
                    cur,
                    "." | "::" | "?." | "(" | ")" | "[" | "]" | "," | ";" | ":"
                );
            if !tight {
                out.push(' ');
            }
        }
        out.push_str(part);
    }
    out
}

struct JoinedStatement {
    sign: char,
    path: String,
    text: String,
}

/// Join contiguous same-sign, same-file diff lines when delimiters are open,
/// stripping comments along the way.
fn join_statements(lines: &[DiffLine]) -> (Vec<JoinedStatement>, usize) {
    let mut statements = Vec::new();
    let mut redacted_lines = 0usize;

    let mut cur_sign: Option<char> = None;
    let mut cur_path = String::new();
    let mut cur_buf = String::new();
    let mut depth = 0i32;

    let flush = |cur_sign: &mut Option<char>,
                 cur_path: &mut String,
                 cur_buf: &mut String,
                 depth: &mut i32,
                 out: &mut Vec<JoinedStatement>| {
        if let Some(sign) = cur_sign.take() {
            let trimmed = cur_buf.trim();
            if !trimmed.is_empty() {
                out.push(JoinedStatement {
                    sign,
                    path: cur_path.clone(),
                    text: trimmed.to_string(),
                });
            }
            cur_buf.clear();
            cur_path.clear();
            *depth = 0;
        }
    };

    for dl in lines {
        let (clean, was_redacted) = crate::sanitize::sanitize_line(&dl.text);
        if was_redacted {
            redacted_lines += 1;
        }
        let lang = Language::from_path(&dl.path);
        let stripped = strip_comments(&clean, lang);
        let trimmed = stripped.trim();
        if trimmed.is_empty() {
            continue;
        }

        let same_group = cur_sign == Some(dl.sign) && cur_path == dl.path;
        if same_group && depth > 0 {
            cur_buf.push(' ');
            cur_buf.push_str(trimmed);
            depth += delimiter_delta(trimmed);
            if depth <= 0 {
                flush(
                    &mut cur_sign,
                    &mut cur_path,
                    &mut cur_buf,
                    &mut depth,
                    &mut statements,
                );
            }
        } else {
            flush(
                &mut cur_sign,
                &mut cur_path,
                &mut cur_buf,
                &mut depth,
                &mut statements,
            );
            cur_sign = Some(dl.sign);
            cur_path = dl.path.clone();
            cur_buf.push_str(trimmed);
            depth = delimiter_delta(trimmed);
            if depth <= 0 {
                flush(
                    &mut cur_sign,
                    &mut cur_path,
                    &mut cur_buf,
                    &mut depth,
                    &mut statements,
                );
            }
        }
    }
    flush(
        &mut cur_sign,
        &mut cur_path,
        &mut cur_buf,
        &mut depth,
        &mut statements,
    );

    (statements, redacted_lines)
}

/// Normalize a commit's diff lines in structural / AST mode.
///
/// Returns `(normalized_lines, fingerprints, redacted_line_count)`.
pub fn normalize_commit_ast(lines: &[DiffLine]) -> (Vec<NormLine>, BTreeSet<u64>, usize) {
    let (statements, redacted_lines) = join_statements(lines);
    let mut alpha_map: BTreeMap<String, String> = BTreeMap::new();
    let mut normalized: Vec<(char, String, String)> = Vec::new();

    for stmt in statements {
        let tokens = tokenize(&stmt.text);
        if tokens.is_empty() {
            continue;
        }
        let structural = render_structural(&tokens, &mut alpha_map);
        if !structural.is_empty() {
            normalized.push((stmt.sign, stmt.path, structural));
        }
    }

    // Code-motion cancellation: if an identical structural statement is both
    // removed (`-`) and added (`+`) in the same commit, cancel the moved pairs.
    let mut removed_counts: BTreeMap<&str, usize> = BTreeMap::new();
    let mut added_counts: BTreeMap<&str, usize> = BTreeMap::new();
    for (sign, _, text) in &normalized {
        match sign {
            '-' => *removed_counts.entry(text.as_str()).or_insert(0) += 1,
            '+' => *added_counts.entry(text.as_str()).or_insert(0) += 1,
            _ => {}
        }
    }
    let mut cancel_removed: BTreeMap<String, usize> = BTreeMap::new();
    let mut cancel_added: BTreeMap<String, usize> = BTreeMap::new();
    for (text, &r_count) in &removed_counts {
        if let Some(&a_count) = added_counts.get(text) {
            let cancel = r_count.min(a_count);
            cancel_removed.insert((*text).to_string(), cancel);
            cancel_added.insert((*text).to_string(), cancel);
        }
    }

    let mut norm_lines = Vec::new();
    let mut fps = BTreeSet::new();
    for (sign, path, text) in normalized {
        let cancel_map = if sign == '-' {
            &mut cancel_removed
        } else {
            &mut cancel_added
        };
        if let Some(rem) = cancel_map.get_mut(&text) {
            if *rem > 0 {
                *rem -= 1;
                continue;
            }
        }
        let key = format!("{sign}{text}");
        let fp = fingerprint(&key);
        fps.insert(fp);
        norm_lines.push(NormLine {
            sign,
            path,
            text,
            fingerprint: fp,
        });
    }

    (norm_lines, fps, redacted_lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dl(sign: char, path: &str, text: &str) -> DiffLine {
        DiffLine {
            sign,
            path: path.to_string(),
            text: text.to_string(),
        }
    }

    #[test]
    fn alpha_renaming_matches_renamed_identifiers() {
        let commit_a = vec![
            dl(
                '-',
                "src/auth.rs",
                "if user_id.is_empty() { return Err(Error::Empty); }",
            ),
            dl(
                '+',
                "src/auth.rs",
                "if user_id.trim().is_empty() { return Err(Error::Empty); }",
            ),
        ];
        let commit_b = vec![
            dl(
                '-',
                "src/session.rs",
                "if token.is_empty() { return Err(Error::Empty); }",
            ),
            dl(
                '+',
                "src/session.rs",
                "if token.trim().is_empty() { return Err(Error::Empty); }",
            ),
        ];

        let (lines_a, fps_a, _) = normalize_commit_ast(&commit_a);
        let (lines_b, fps_b, _) = normalize_commit_ast(&commit_b);

        assert_eq!(fps_a, fps_b);
        assert_eq!(lines_a[0].text, lines_b[0].text);
        assert!(lines_a[1].text.contains("⟨I0⟩.trim().is_empty()"));
        assert!(lines_a[1].text.contains("Error::Empty"));
    }

    #[test]
    fn code_motion_cancels_moved_statements() {
        let commit = vec![
            // Moved unchanged statement (removed in one place, added in another).
            dl('-', "src/lib.rs", "let cfg = Config::default();"),
            dl('+', "src/lib.rs", "let cfg = Config::default();"),
            // Actual semantic change.
            dl('+', "src/lib.rs", "validate(cfg)?;"),
        ];

        let (lines, fps, _) = normalize_commit_ast(&commit);
        assert_eq!(lines.len(), 1);
        assert_eq!(fps.len(), 1);
        assert!(lines[0].text.contains("⟨I1⟩(⟨I0⟩)"));
    }

    #[test]
    fn multiline_statement_matches_single_line() {
        let single = vec![dl('+', "src/net.rs", "client.connect(host, 8080);")];
        let multi = vec![
            dl('+', "src/net.rs", "client.connect("),
            dl('+', "src/net.rs", "    host,"),
            dl('+', "src/net.rs", "    9090"),
            dl('+', "src/net.rs", ");"),
        ];

        let (_, fps_single, _) = normalize_commit_ast(&single);
        let (_, fps_multi, _) = normalize_commit_ast(&multi);
        assert_eq!(fps_single, fps_multi);
    }

    #[test]
    fn comments_are_stripped() {
        let with_comments = vec![
            dl('+', "src/a.rs", "// explain why"),
            dl('+', "src/a.rs", "retry_count = 3; // bump retries"),
        ];
        let without_comments = vec![dl('+', "src/a.rs", "retry_count = 5;")];

        let (_, fps_a, _) = normalize_commit_ast(&with_comments);
        let (_, fps_b, _) = normalize_commit_ast(&without_comments);
        assert_eq!(fps_a, fps_b);
    }
}
