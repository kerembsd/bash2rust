//! Brush-based Bash parser and AST-to-IR lowering for `bash2rust`.

pub mod error;
pub mod lower;
mod test_expr;

use std::cell::RefCell;
use std::io::BufReader;
use std::path::Path;

use bash2rust_ir::IrProgram;
use brush_parser::{ast, Parser, ParserOptions, SourceInfo};

pub use error::{format_unsupported_diagnostic, BashDiagnostic, LowerError, ParserError};
pub use lower::lower_program;

struct SourceEntry {
    text: String,
    // Populated only for non-ASCII sources: `brush_parser`'s `SourcePosition.index`
    // counts Unicode scalar values (`char`), not UTF-8 bytes.
    line_byte_starts: Option<Vec<usize>>,
}

thread_local! {
    static SOURCE_STACK: RefCell<Vec<SourceEntry>> = const { RefCell::new(Vec::new()) };
}

fn with_source_text<T>(source: &str, f: impl FnOnce() -> T) -> T {
    struct PopGuard;
    impl Drop for PopGuard {
        fn drop(&mut self) {
            SOURCE_STACK.with(|stack| {
                stack.borrow_mut().pop();
            });
        }
    }

    let line_byte_starts = if source.is_ascii() {
        None
    } else {
        let mut starts = vec![0usize];
        for (idx, b) in source.bytes().enumerate() {
            if b == b'\n' {
                starts.push(idx + 1);
            }
        }
        Some(starts)
    };
    SOURCE_STACK.with(|stack| {
        stack.borrow_mut().push(SourceEntry {
            text: source.to_owned(),
            line_byte_starts,
        });
    });
    let _guard = PopGuard;
    f()
}

fn pos_to_byte_offset(
    text: &str,
    lines: &[usize],
    pos: &brush_parser::SourcePosition,
) -> Option<usize> {
    let line_start = *lines.get(pos.line.checked_sub(1)?)?;
    let col_offset = pos.column.checked_sub(1)?;
    let mut byte_idx = line_start;
    let mut count = 0usize;
    for ch in text[line_start..].chars() {
        if count == col_offset {
            return Some(byte_idx);
        }
        if ch == '\n' {
            return None;
        }
        byte_idx += ch.len_utf8();
        count += 1;
    }
    (count == col_offset).then_some(byte_idx)
}

pub(crate) fn with_current_source_slice<R>(
    span: &brush_parser::SourceSpan,
    f: impl FnOnce(&str) -> Option<R>,
) -> Option<R> {
    SOURCE_STACK.with(|stack| {
        let borrowed = stack.borrow();
        let entry = borrowed.last()?;
        let (start_b, end_b) = match &entry.line_byte_starts {
            None => (span.start.index, span.end.index),
            Some(lines) => (
                pos_to_byte_offset(&entry.text, lines, &span.start)?,
                pos_to_byte_offset(&entry.text, lines, &span.end)?,
            ),
        };
        let slice = entry.text.get(start_b..end_b)?;
        f(slice)
    })
}

/// A parsed Bash script retaining its [`SourceInfo`] and [`ast::Program`].
#[derive(Debug, Clone)]
pub struct ParsedScript {
    pub source_info: SourceInfo,
    pub program: ast::Program,
    pub(crate) normalized_source: String,
}

/// Parses an in-memory Bash source string using `brush-parser`.
pub fn parse_str(
    source: &str,
    source_name: impl Into<String>,
) -> Result<ParsedScript, ParserError> {
    let source_name_str = source_name.into();
    let normalized = preprocess_bash_source(source);
    let options = ParserOptions::default();
    let reader = BufReader::new(normalized.as_bytes());
    let mut parser = Parser::new(reader, &options);
    let program = parser.parse_program().map_err(|err| {
        ParserError::RichParse(Box::new(BashDiagnostic::from_parse_error(
            err,
            &source_name_str,
            &normalized,
        )))
    })?;

    Ok(ParsedScript {
        source_info: SourceInfo {
            source: source_name_str,
        },
        program,
        normalized_source: normalized,
    })
}

/// Reads and parses a Bash script file from disk using `brush-parser`.
pub fn parse_file(path: impl AsRef<Path>) -> Result<ParsedScript, ParserError> {
    let path_ref = path.as_ref();
    let content = std::fs::read_to_string(path_ref)?;
    let source_name_str = path_ref.display().to_string();
    let normalized = preprocess_bash_source(&content);
    let options = ParserOptions::default();
    let reader = BufReader::new(normalized.as_bytes());
    let mut parser = Parser::new(reader, &options);
    let program = parser.parse_program().map_err(|err| {
        ParserError::RichParse(Box::new(BashDiagnostic::from_parse_error(
            err,
            &source_name_str,
            &normalized,
        )))
    })?;

    Ok(ParsedScript {
        source_info: SourceInfo::from(path_ref.to_path_buf()),
        program,
        normalized_source: normalized,
    })
}

/// Normalizes Bash syntax constructs that `brush-parser` does not accept directly:
/// 1. `for ((...)) { ... }` and `for var [in ...]; { ... }` -> `for ...; do ...; done`
/// 2. Unquoted regexes with `(` / `)` / `|` after `=~` inside `[[ ... ]]`
fn preprocess_bash_source(source: &str) -> String {
    let mut out = normalize_short_for_loops(source);
    out = normalize_extended_test_regex(&out);
    out
}

fn skip_quoted_or_comment(bytes: &[u8], i: usize) -> Option<usize> {
    match bytes[i] {
        b'\\' if i + 1 < bytes.len() => Some(i + 2),
        b'\'' => {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j] != b'\'' {
                j += 1;
            }
            Some((j + 1).min(bytes.len()))
        }
        b'"' => {
            let mut j = i + 1;
            while j < bytes.len() {
                if bytes[j] == b'\\' && j + 1 < bytes.len() {
                    j += 2;
                } else if bytes[j] == b'"' {
                    j += 1;
                    break;
                } else {
                    j += 1;
                }
            }
            Some(j.min(bytes.len()))
        }
        b'#' if i == 0 || matches!(bytes[i - 1], b' ' | b'\t' | b'\n' | b'\r' | b';') => {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j] != b'\n' {
                j += 1;
            }
            Some(j)
        }
        _ => None,
    }
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn normalize_short_for_loops(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len() + 32);
    let mut i = 0usize;
    let mut close_brace_as_done: Vec<usize> = Vec::new();
    let mut brace_depth = 0usize;

    while i < bytes.len() {
        if let Some(next_i) = skip_quoted_or_comment(bytes, i) {
            out.push_str(&source[i..next_i]);
            i = next_i;
            continue;
        }

        if bytes[i] == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
            // Skip ${...} without counting its braces as compound-command braces.
            let mut j = i + 2;
            let mut depth = 1usize;
            while j < bytes.len() && depth > 0 {
                if bytes[j] == b'\\' && j + 1 < bytes.len() {
                    j += 2;
                } else if bytes[j] == b'{' {
                    depth += 1;
                    j += 1;
                } else if bytes[j] == b'}' {
                    depth -= 1;
                    j += 1;
                } else {
                    j += 1;
                }
            }
            out.push_str(&source[i..j]);
            i = j;
            continue;
        }

        if bytes[i] == b'{' {
            brace_depth += 1;
            out.push('{');
            i += 1;
            continue;
        }

        if bytes[i] == b'}' {
            if close_brace_as_done.last().copied() == Some(brace_depth) {
                close_brace_as_done.pop();
                brace_depth -= 1;
                if !out.ends_with('\n') && !out.ends_with(';') && !out.ends_with(' ') {
                    out.push(';');
                }
                out.push_str(" done");
                i += 1;
                continue;
            }
            brace_depth = brace_depth.saturating_sub(1);
            out.push('}');
            i += 1;
            continue;
        }

        // Check for `for` keyword at word boundary.
        let prev_ok = i == 0 || !is_ident_byte(bytes[i - 1]);
        if prev_ok
            && bytes[i..].starts_with(b"for")
            && (i + 3 >= bytes.len() || !is_ident_byte(bytes[i + 3]))
        {
            let mut j = i + 3;
            while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                j += 1;
            }
            if j + 1 < bytes.len() && bytes[j] == b'(' && bytes[j + 1] == b'(' {
                // `for (( ... ))`
                let mut k = j + 2;
                let mut paren_depth = 0usize;
                while k + 1 < bytes.len() {
                    if bytes[k] == b'(' {
                        paren_depth += 1;
                        k += 1;
                    } else if bytes[k] == b')' {
                        if paren_depth > 0 {
                            paren_depth -= 1;
                            k += 1;
                        } else if bytes[k + 1] == b')' {
                            k += 2;
                            break;
                        } else {
                            k += 1;
                        }
                    } else {
                        k += 1;
                    }
                }
                let mut m = k;
                let mut saw_semi = false;
                while m < bytes.len() && matches!(bytes[m], b' ' | b'\t' | b'\n' | b'\r' | b';') {
                    if bytes[m] == b';' || bytes[m] == b'\n' {
                        saw_semi = true;
                    }
                    m += 1;
                }
                if m < bytes.len() && bytes[m] == b'{' {
                    let header = source[i..k].replace(";;", "; 1; ");
                    out.push_str(&header);
                    if !saw_semi {
                        out.push(';');
                    }
                    out.push_str(" do ");
                    brace_depth += 1;
                    close_brace_as_done.push(brace_depth);
                    i = m + 1;
                    continue;
                }
            } else {
                // `for var [in ...]; { ... }`
                let mut k = j;
                let mut found_semi = false;
                while k < bytes.len() {
                    if let Some(next_k) = skip_quoted_or_comment(bytes, k) {
                        k = next_k;
                        continue;
                    }
                    if bytes[k] == b';' || bytes[k] == b'\n' {
                        found_semi = true;
                        k += 1;
                        break;
                    }
                    k += 1;
                }
                if found_semi {
                    let mut m = k;
                    while m < bytes.len() && matches!(bytes[m], b' ' | b'\t' | b'\n' | b'\r') {
                        m += 1;
                    }
                    if m < bytes.len() && bytes[m] == b'{' {
                        out.push_str(&source[i..k]);
                        out.push_str(" do ");
                        brace_depth += 1;
                        close_brace_as_done.push(brace_depth);
                        i = m + 1;
                        continue;
                    }
                }
            }
        }

        let ch = source[i..].chars().next().expect("valid utf8");
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn normalize_extended_test_regex(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len());
    let mut i = 0usize;
    let mut in_ext_test = false;

    while i < bytes.len() {
        if let Some(next_i) = skip_quoted_or_comment(bytes, i) {
            out.push_str(&source[i..next_i]);
            i = next_i;
            continue;
        }

        if !in_ext_test && bytes[i..].starts_with(b"[[") {
            let prev_ok = i == 0
                || matches!(
                    bytes[i - 1],
                    b' ' | b'\t' | b'\n' | b';' | b'&' | b'|' | b'('
                );
            let next_ok = i + 2 < bytes.len() && matches!(bytes[i + 2], b' ' | b'\t');
            if prev_ok && next_ok {
                in_ext_test = true;
                out.push_str("[[");
                i += 2;
                continue;
            }
        }

        if in_ext_test && bytes[i..].starts_with(b"]]") {
            in_ext_test = false;
            out.push_str("]]");
            i += 2;
            continue;
        }

        if in_ext_test && bytes[i..].starts_with(b"=~") {
            out.push_str("=~");
            i += 2;
            while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
                out.push(bytes[i] as char);
                i += 1;
            }
            if i < bytes.len() {
                let start = i;
                let mut paren_depth = 0usize;
                let mut bracket_depth = 0usize;
                let mut in_single = false;
                let mut in_double = false;
                let mut has_unquoted_meta = false;
                while i < bytes.len() {
                    let b = bytes[i];
                    if in_single {
                        if b == b'\'' {
                            in_single = false;
                        }
                        i += 1;
                        continue;
                    }
                    if in_double {
                        if b == b'\\' && i + 1 < bytes.len() {
                            i += 2;
                            continue;
                        }
                        if b == b'"' {
                            in_double = false;
                        }
                        i += 1;
                        continue;
                    }
                    if b == b'\\' && i + 1 < bytes.len() {
                        i += 2;
                        continue;
                    }
                    if b == b'\'' {
                        in_single = true;
                        i += 1;
                        continue;
                    }
                    if b == b'"' {
                        in_double = true;
                        i += 1;
                        continue;
                    }
                    if b == b'[' {
                        bracket_depth += 1;
                    } else if b == b']' && bracket_depth > 0 {
                        bracket_depth -= 1;
                    } else if bracket_depth == 0 {
                        if b == b'(' {
                            paren_depth += 1;
                            has_unquoted_meta = true;
                        } else if b == b')' {
                            if paren_depth > 0 {
                                paren_depth -= 1;
                            } else {
                                break;
                            }
                            has_unquoted_meta = true;
                        } else if b == b'|' && paren_depth == 0 && bytes[i..].starts_with(b"||") {
                            break;
                        } else if b == b'|' {
                            has_unquoted_meta = true;
                        } else if paren_depth == 0
                            && (matches!(b, b' ' | b'\t' | b'\n' | b'\r')
                                || bytes[i..].starts_with(b"]]")
                                || bytes[i..].starts_with(b"&&"))
                        {
                            break;
                        }
                    }
                    i += 1;
                }
                let tok = &source[start..i];
                if has_unquoted_meta {
                    out.push_str("\"__B2R_REGEX__");
                    append_regex_tok_for_double_quote(&mut out, tok);
                    out.push('"');
                } else {
                    out.push_str(tok);
                }
                continue;
            }
        }

        let ch = source[i..].chars().next().expect("valid utf8");
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn append_regex_tok_for_double_quote(out: &mut String, tok: &str) {
    let mut chars = tok.chars().peekable();
    let mut in_single = false;
    let mut in_double = false;
    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else if matches!(ch, '\\' | '$' | '`' | '"') {
                out.push('\\');
                out.push(ch);
            } else {
                out.push(ch);
            }
            continue;
        }
        if in_double {
            if ch == '\\' {
                out.push('\\');
                if let Some(next_ch) = chars.next() {
                    out.push(next_ch);
                }
            } else if ch == '"' {
                in_double = false;
            } else {
                out.push(ch);
            }
            continue;
        }
        match ch {
            '\'' => in_single = true,
            '"' => in_double = true,
            '\\' => {
                out.push('\\');
                if let Some(next_ch) = chars.next() {
                    out.push(next_ch);
                }
            }
            _ => out.push(ch),
        }
    }
}

/// Parses an in-memory Bash source string and lowers it directly into [`IrProgram`].
pub fn parse_str_to_ir(
    source: &str,
    source_name: impl Into<String>,
) -> Result<IrProgram, LowerError> {
    let parsed = parse_str(source, source_name)?;
    with_source_text(&parsed.normalized_source, || {
        lower_program(&parsed.program, parsed.source_info.source)
    })
}

/// Reads, parses, and lowers a Bash script file into [`IrProgram`].
pub fn parse_file_to_ir(path: impl AsRef<Path>) -> Result<IrProgram, LowerError> {
    let path_ref = path.as_ref();
    let parsed = parse_file(path_ref)?;
    let mut ir = with_source_text(&parsed.normalized_source, || {
        lower_program(&parsed.program, parsed.source_info.source)
    })?;
    if let Some(base_dir) = path_ref.parent() {
        let mut stack = Vec::new();
        if let Ok(canon) = std::fs::canonicalize(path_ref) {
            stack.push(canon);
        }
        resolve_static_sources(&mut ir.statements, base_dir, &mut stack);
    }
    Ok(ir)
}

fn static_literal_path(word: &bash2rust_ir::Word) -> Option<String> {
    if word.parts.is_empty() {
        let raw = word.raw.trim_matches(|c| c == '\'' || c == '"');
        if !raw.is_empty() && !raw.contains('$') {
            return Some(raw.to_owned());
        }
        return None;
    }
    if word.parts.len() == 1 {
        if let bash2rust_ir::WordPart::Literal(s) = &word.parts[0] {
            if !s.is_empty() {
                return Some(s.clone());
            }
        }
    }
    None
}

fn resolve_static_sources(
    stmts: &mut [bash2rust_ir::Stmt],
    base_dir: &Path,
    include_stack: &mut Vec<std::path::PathBuf>,
) {
    use bash2rust_ir::{Block, Stmt};
    for stmt in stmts.iter_mut() {
        match stmt {
            Stmt::Source { path, body, .. } if body.is_none() => {
                if let Some(rel) = static_literal_path(path) {
                    let candidate = base_dir.join(&rel);
                    if candidate.is_file() {
                        if let Ok(canon) = std::fs::canonicalize(&candidate) {
                            if !include_stack.contains(&canon) {
                                if let Ok(parsed) = parse_file(&canon) {
                                    if let Ok(mut inc_ir) =
                                        with_source_text(&parsed.normalized_source, || {
                                            lower_program(
                                                &parsed.program,
                                                parsed.source_info.source,
                                            )
                                        })
                                    {
                                        include_stack.push(canon.clone());
                                        let inc_dir = canon.parent().unwrap_or(base_dir);
                                        resolve_static_sources(
                                            &mut inc_ir.statements,
                                            inc_dir,
                                            include_stack,
                                        );
                                        include_stack.pop();
                                        *body = Some(Block::new(inc_ir.statements));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Stmt::If(if_stmt) => {
                resolve_static_sources(
                    &mut if_stmt.then_branch.statements,
                    base_dir,
                    include_stack,
                );
                for elif in &mut if_stmt.elif_branches {
                    resolve_static_sources(&mut elif.body.statements, base_dir, include_stack);
                }
                if let Some(eb) = &mut if_stmt.else_branch {
                    resolve_static_sources(&mut eb.statements, base_dir, include_stack);
                }
            }
            Stmt::Case(case_stmt) => {
                for item in &mut case_stmt.items {
                    resolve_static_sources(&mut item.body.statements, base_dir, include_stack);
                }
            }
            Stmt::For(for_stmt) => {
                resolve_static_sources(&mut for_stmt.body.statements, base_dir, include_stack);
            }
            Stmt::ArithFor(af) => {
                resolve_static_sources(&mut af.body.statements, base_dir, include_stack);
            }
            Stmt::Loop(l) => {
                resolve_static_sources(&mut l.body.statements, base_dir, include_stack);
            }
            Stmt::Function(f) => {
                resolve_static_sources(&mut f.body.statements, base_dir, include_stack);
            }
            Stmt::Block(b) => {
                resolve_static_sources(&mut b.statements, base_dir, include_stack);
            }
            Stmt::Background(bg) => {
                resolve_static_sources(
                    std::slice::from_mut(bg.inner.as_mut()),
                    base_dir,
                    include_stack,
                );
            }
            Stmt::AndOr(ao) => {
                resolve_static_sources(
                    std::slice::from_mut(ao.first.as_mut()),
                    base_dir,
                    include_stack,
                );
                for item in &mut ao.rest {
                    resolve_static_sources(
                        std::slice::from_mut(&mut item.rhs),
                        base_dir,
                        include_stack,
                    );
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parse_str_to_ir;

    #[test]
    fn parses_mixed_unquoted_and_quoted_regex_in_extended_test() {
        let src = r#"#!/usr/bin/env bash
if [[ "$server_hello" =~ (New|Reused)", "(SSLv[23]|TLSv1(\.[0-3])?(\/SSLv3)?)", Cipher is "([A-Z0-9]+-[A-Za-z0-9\-]+|TLS_[A-Za-z0-9_]+) ]]; then
    echo "matched1"
elif [[ "$server_hello" =~ (New|Reused)", TLSv1.3, Cipher is "TLS_[A-Z0-9_]+ ]]; then
    echo "matched2"
fi
! "$connect_success" && [[ "$server_hello" =~ (New|Reused)", "(SSLv[23]|TLSv1(\.[0-3])?(\/SSLv3)?)", Cipher is "([A-Z0-9]+-[A-Za-z0-9\-]+|TLS_[A-Za-z0-9_]+) ]] && connect_success=true
"#;
        let ir = parse_str_to_ir(src, "mixed_regex.sh").expect("parse mixed regex");
        assert_eq!(ir.statements.len(), 2);
    }

    #[test]
    fn unquoted_heredoc_preserves_quotes_and_expands_vars() {
        let src = r#"cat << EOF
"$PROG_NAME [options]" doesn't skip '$PROG_NAME'
literal 'quotes' stay intact
EOF
"#;
        let ir = parse_str_to_ir(src, "heredoc_quotes.sh").expect("parse heredoc");
        let bash2rust_ir::Stmt::Command(cmd) = &ir.statements[0] else {
            panic!("expected command");
        };
        let parts = &cmd.redirects[0].target.parts;
        assert!(
            matches!(&parts[0], bash2rust_ir::WordPart::Literal(s) if s == "\""),
            "expected opening quote preserved: {parts:?}"
        );
        let var_count = parts
            .iter()
            .filter(|p| matches!(p, bash2rust_ir::WordPart::VarRef(n) if n == "PROG_NAME"))
            .count();
        assert_eq!(var_count, 2, "expected both $PROG_NAME expanded: {parts:?}");
        assert!(
            parts
                .iter()
                .any(|p| matches!(p, bash2rust_ir::WordPart::Literal(s) if s.contains("doesn't")))
                && parts.iter().any(
                    |p| matches!(p, bash2rust_ir::WordPart::Literal(s) if s.contains("'quotes'"))
                ),
            "expected apostrophes and single quotes preserved: {parts:?}"
        );
    }

    #[test]
    fn preserves_alt_spacing_and_unescapes_param_colon() {
        let src = r#"printf " %-33s${SHOW_EACH_C:+  %-0s}"
NODE="${NODE/https\:\/\/\//}"
"#;
        let ir = parse_str_to_ir(src, "param_fixes.sh").expect("parse");
        let bash2rust_ir::Stmt::Command(cmd) = &ir.statements[0] else {
            panic!("expected printf command");
        };
        assert_eq!(cmd.args[0].raw, "\" %-33s${SHOW_EACH_C:+  %-0s}\"");
        assert!(
            cmd.args[0].parts.iter().any(|p| matches!(
                p,
                bash2rust_ir::WordPart::ParamExpansion {
                    op: bash2rust_ir::ParamExpansionOp::UseAlt { alt, colon: true },
                    ..
                } if alt.raw == "  %-0s"
            )),
            "expected two leading spaces in UseAlt: {:?}",
            cmd.args[0].parts
        );

        let bash2rust_ir::Stmt::Assign(assign) = &ir.statements[1] else {
            panic!("expected NODE assignment");
        };
        let bash2rust_ir::AssignValue::Scalar(val_word) = &assign.value else {
            panic!("expected scalar assignment");
        };
        assert!(
            val_word.parts.iter().any(|p| matches!(
                p,
                bash2rust_ir::WordPart::ParamExpansion {
                    op: bash2rust_ir::ParamExpansionOp::Replace {
                        pattern,
                        replacement,
                        replace_all: false,
                        anchor: bash2rust_ir::ReplaceAnchor::None,
                    },
                    ..
                } if replacement.raw.is_empty() && pattern.raw == "https:///"
            )),
            "expected unescaped https:/// pattern: {:?}",
            val_word.parts
        );

        let assign_src = r#"# © testssl — non-ASCII prefix
line+="$(printf -- " %-33s${SHOW_EACH_C:+  %-0s}" "$ossl_cipher")"
"#;
        let assign_ir = parse_str_to_ir(assign_src, "assign_alt.sh").expect("parse");
        let bash2rust_ir::Stmt::Assign(line_assign) = &assign_ir.statements[0] else {
            panic!("expected assign");
        };
        let bash2rust_ir::AssignValue::Scalar(line_word) = &line_assign.value else {
            panic!("expected scalar");
        };
        let bash2rust_ir::WordPart::CommandSubst(inner_stmt) = &line_word.parts[0] else {
            panic!("expected command subst: {:?}", line_word.parts);
        };
        let bash2rust_ir::Stmt::Command(inner_cmd) = inner_stmt.as_ref() else {
            panic!("expected inner command");
        };
        assert_eq!(inner_cmd.args[1].raw, "\" %-33s${SHOW_EACH_C:+  %-0s}\"");
    }

    #[test]
    fn lowers_background_special_vars_and_rw_dup_input_redirects() {
        let src = r#"echo $$ &
echo $!
exec 5<>/dev/tcp/127.0.0.1/443
cat <&5
exec 5<&-
"#;
        let ir = parse_str_to_ir(src, "bg_and_fds.sh").expect("parse");
        assert!(matches!(
            ir.statements[0],
            bash2rust_ir::Stmt::Background(_)
        ));
        let bash2rust_ir::Stmt::Command(c1) = &ir.statements[1] else {
            panic!("expected echo $!");
        };
        assert!(matches!(
            c1.args[0].parts.as_slice(),
            [bash2rust_ir::WordPart::VarRef(v)] if v == "!"
        ));
        let bash2rust_ir::Stmt::Command(c2) = &ir.statements[2] else {
            panic!("expected exec 5<>");
        };
        assert_eq!(c2.redirects[0].fd, Some(5));
        assert_eq!(c2.redirects[0].kind, bash2rust_ir::RedirectKind::ReadWrite);
        let bash2rust_ir::Stmt::Command(c3) = &ir.statements[3] else {
            panic!("expected cat <&5");
        };
        assert_eq!(
            c3.redirects[0].kind,
            bash2rust_ir::RedirectKind::DupInput { target_fd: 5 }
        );
        let bash2rust_ir::Stmt::Command(c4) = &ir.statements[4] else {
            panic!("expected exec 5<&-");
        };
        assert_eq!(c4.redirects[0].kind, bash2rust_ir::RedirectKind::CloseFd);
    }

    #[test]
    fn lowers_round5_tests_replace_anchors_braces_and_locale_dq() {
        let src = r#"[[ "$eku" =~ "TLS Web Server" ]]
[[ "$caa" =~ '.'$ ]]
[[ ! "$a" > "$b" ]]
x="${x// /{}"
y="${y//'{\"'/'" "'}"
z="${z/#$m}"
w="${w/%suf/rep}"
u="${u/\#1/Q}"
cat <<<$"$hpkp_matches"
"#;
        let ir = parse_str_to_ir(src, "round5.sh").expect("parse");
        let serialized = serde_json::to_string(&ir).expect("json");
        assert!(
            !serialized.contains("\"unsupported\""),
            "unexpected unsupported node: {serialized}"
        );
        assert!(matches!(
            &ir.statements[0],
            bash2rust_ir::Stmt::Test(t)
                if matches!(&t.expr, bash2rust_ir::TestExpr::Binary { op: bash2rust_ir::BinaryTestOp::StrContains, .. })
        ));
        assert!(matches!(
            &ir.statements[1],
            bash2rust_ir::Stmt::Test(t)
                if matches!(&t.expr, bash2rust_ir::TestExpr::Binary { op: bash2rust_ir::BinaryTestOp::RegexMatch, rhs, .. }
                    if matches!(rhs.parts.as_slice(), [bash2rust_ir::WordPart::Literal(a), bash2rust_ir::WordPart::Literal(b)] if a == "\\." && b == "$"))
        ));
        assert!(matches!(
            &ir.statements[2],
            bash2rust_ir::Stmt::Test(t)
                if matches!(&t.expr, bash2rust_ir::TestExpr::Not(inner)
                    if matches!(inner.as_ref(), bash2rust_ir::TestExpr::Binary { op: bash2rust_ir::BinaryTestOp::StrGt, .. }))
        ));

        let check_replace = |idx: usize, expected_anchor: bash2rust_ir::ReplaceAnchor| {
            let bash2rust_ir::Stmt::Assign(a) = &ir.statements[idx] else {
                panic!("expected assign at {idx}");
            };
            let bash2rust_ir::AssignValue::Scalar(w) = &a.value else {
                panic!("expected scalar at {idx}");
            };
            assert!(
                w.parts.iter().any(|p| matches!(
                    p,
                    bash2rust_ir::WordPart::ParamExpansion {
                        op: bash2rust_ir::ParamExpansionOp::Replace { anchor, .. },
                        ..
                    } if *anchor == expected_anchor
                )),
                "unexpected parts at {idx}: {:?}",
                w.parts
            );
        };
        check_replace(3, bash2rust_ir::ReplaceAnchor::None);
        check_replace(4, bash2rust_ir::ReplaceAnchor::None);
        check_replace(5, bash2rust_ir::ReplaceAnchor::Prefix);
        check_replace(6, bash2rust_ir::ReplaceAnchor::Suffix);
        check_replace(7, bash2rust_ir::ReplaceAnchor::None);
        let bash2rust_ir::Stmt::Command(cat_cmd) = &ir.statements[8] else {
            panic!("expected cat <<<$\"$hpkp_matches\"");
        };
        assert!(
            matches!(
                cat_cmd.redirects[0].target.parts.as_slice(),
                [bash2rust_ir::WordPart::VarRef(v)] if v == "hpkp_matches"
            ),
            "unexpected locale dq target parts: {:?}",
            cat_cmd.redirects[0].target.parts
        );

        let nested_src = r#"a="${1#"${1%%[![:space:]]*}"}"
b="${1%"${1##*[![:space:]]}"}"
c="${hsts_age_sec#"${hsts_age_sec%%[!\"]*}"}"
d="${hsts_age_sec%"${hsts_age_sec##*[!\"]}"}"
e="${header_output#"${header:2}"}"
TLS_CLIENT_HELLO="${TLS_CLIENT_HELLO//\\x0\\/\\x00\\}"
"#;
        let nested_ir = parse_str_to_ir(nested_src, "nested_trim.sh").expect("parse");
        for (i, stmt) in nested_ir.statements.iter().enumerate() {
            let bash2rust_ir::Stmt::Assign(a) = stmt else {
                panic!("expected assign at {i}");
            };
            let bash2rust_ir::AssignValue::Scalar(w) = &a.value else {
                panic!("expected scalar at {i}");
            };
            assert!(
                w.parts
                    .iter()
                    .any(|p| matches!(p, bash2rust_ir::WordPart::ParamExpansion { .. })),
                "expected structured ParamExpansion at {i}, got: {:?}",
                w.parts
            );
        }

        let ps_src = r#"openssl verify -CAfile <(cat "${ADDTL[@]}" "$bundle") "$cert"
kx[nr]+=" $(read_dhbits)"
"#;
        let ps_ir = parse_str_to_ir(ps_src, "proc_subst_arg.sh").expect("parse");
        let bash2rust_ir::Stmt::Command(ocmd) = &ps_ir.statements[0] else {
            panic!("expected openssl command");
        };
        assert_eq!(ocmd.args.len(), 4);
        assert!(matches!(
            ocmd.args[2].parts.as_slice(),
            [bash2rust_ir::WordPart::ProcessSubst { read: true, .. }]
        ));
        let bash2rust_ir::Stmt::Assign(kx_assign) = &ps_ir.statements[1] else {
            panic!("expected kx assign");
        };
        assert!(kx_assign.append);
        assert!(matches!(
            kx_assign.target,
            bash2rust_ir::AssignTarget::ArrayElement { .. }
        ));
    }
}
