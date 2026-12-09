//! URIs, positions, text ranges, workspace edits, AST lookup helpers and diagnostics.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use lsp_server::Notification;
use lsp_types::notification::{Notification as _, PublishDiagnostics};
use lsp_types::*;

use crate::ast;
use crate::diag::{SourceFile, SourceMap, Span};
use crate::lexer::{Tok, is_ident_byte};

pub(super) fn uri_to_path(uri: &Uri) -> Option<PathBuf> {
    if !uri.as_str().starts_with("file://") {
        return None;
    }
    let p = PathBuf::from(&*uri.path().as_estr().decode().into_string().ok()?);
    Some(std::fs::canonicalize(&p).unwrap_or(p))
}

pub(super) fn path_to_uri(p: &Path) -> Uri {
    let mut s = String::from("file://");
    for b in p.to_string_lossy().bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => {
                s.push(b as char);
            }
            _ => s.push_str(&format!("%{b:02X}")),
        }
    }
    s.parse().expect("valid file URI")
}

/// Byte offset -> LSP position (UTF-16 columns), for one offset: `Lines` converts many.
pub(super) fn offset_to_pos(text: &str, offset: usize) -> Position {
    let offset = offset.min(text.len());
    pos_on_line(text, text[..offset].matches('\n').count(), offset)
}

/// The position of `offset` (at most `text.len()`), on line `line` (from 0).
fn pos_on_line(text: &str, line: usize, offset: usize) -> Position {
    let col = text[line_start(text, offset)..offset]
        .encode_utf16()
        .count();
    Position::new(line as u32, col as u32)
}

/// A span of an analysed file as an LSP range, using the file's table of line starts.
pub(super) fn file_range(f: &SourceFile, span: Span) -> Range {
    let pos = |off: u32| {
        let off = (off as usize).min(f.text.len());
        pos_on_line(&f.text, f.line_col(off).0 - 1, off)
    };
    Range::new(pos(span.start), pos(span.end))
}

/// Converts byte offsets of a text to LSP positions, by binary search over its line starts.
pub(super) struct Lines<'a> {
    text: &'a str,
    starts: Vec<usize>,
}

impl<'a> Lines<'a> {
    pub(super) fn new(text: &'a str) -> Self {
        let lines = text.match_indices('\n').map(|(i, _)| i + 1);
        let starts = std::iter::once(0).chain(lines).collect();
        Self { text, starts }
    }

    pub(super) fn pos(&self, offset: usize) -> Position {
        let offset = offset.min(self.text.len());
        let line = self.starts.partition_point(|&s| s <= offset) - 1;
        pos_on_line(self.text, line, offset)
    }

    pub(super) fn span_range(&self, span: Span) -> Range {
        Range::new(self.pos(span.start as usize), self.pos(span.end as usize))
    }
}

/// LSP position -> byte offset.
pub(super) fn pos_to_offset(text: &str, pos: Position) -> usize {
    let mut off = 0;
    for (i, line) in text.split_inclusive('\n').enumerate() {
        if i == pos.line as usize {
            let mut units = 0u32;
            for (bi, ch) in line.char_indices() {
                if units >= pos.character || ch == '\n' {
                    return off + bi;
                }
                units += ch.len_utf16() as u32;
            }
            return off + line.trim_end_matches('\n').len();
        }
        off += line.len();
    }
    text.len()
}

pub(super) fn markdown(value: String) -> MarkupContent {
    MarkupContent {
        kind: MarkupKind::Markdown,
        value,
    }
}

pub(super) fn md_hover(value: String, range: Range) -> Option<Hover> {
    Some(Hover {
        contents: HoverContents::Markup(markdown(value)),
        range: Some(range),
    })
}

pub(super) fn range(text: &str, s: usize, e: usize) -> Range {
    Range::new(offset_to_pos(text, s), offset_to_pos(text, e))
}

pub(super) fn span_range(text: &str, span: Span) -> Range {
    range(text, span.start as usize, span.end as usize)
}

/// Build a `WorkspaceEdit` from `(Uri, Vec<TextEdit>)` entries.
#[allow(clippy::mutable_key_type)]
pub(super) fn workspace_edit(
    changes: impl IntoIterator<Item = (Uri, Vec<TextEdit>)>,
) -> WorkspaceEdit {
    WorkspaceEdit {
        changes: Some(changes.into_iter().collect()),
        ..Default::default()
    }
}

/// Build a `WorkspaceEdit` grouping individual `(Uri, TextEdit)` entries by URI.
#[allow(clippy::mutable_key_type)]
pub(super) fn workspace_edits(edits: impl IntoIterator<Item = (Uri, TextEdit)>) -> WorkspaceEdit {
    let mut changes: HashMap<Uri, Vec<TextEdit>> = HashMap::new();
    for (uri, edit) in edits {
        changes.entry(uri).or_default().push(edit);
    }
    WorkspaceEdit {
        changes: Some(changes),
        ..Default::default()
    }
}

/// A code action editing one document; one fixing a diagnostic is preferred.
pub(super) fn edit_action(
    title: String,
    kind: CodeActionKind,
    uri: &Uri,
    edits: Vec<TextEdit>,
    diag: Option<&Diagnostic>,
) -> CodeActionOrCommand {
    CodeActionOrCommand::CodeAction(CodeAction {
        title,
        kind: Some(kind),
        diagnostics: diag.map(|d| vec![d.clone()]),
        edit: Some(workspace_edit([(uri.clone(), edits)])),
        is_preferred: diag.map(|_| true),
        ..Default::default()
    })
}

/// An edit inserting `s` at offset `at`.
pub(super) fn insert_at(text: &str, at: usize, s: impl Into<String>) -> TextEdit {
    TextEdit::new(range(text, at, at), s.into())
}

/// What `pick` gives for the last node of `module` (in source order) it gives something for:
/// of nested nodes, the innermost.
pub(super) fn last_node<'a, T>(
    module: &'a ast::Module,
    mut pick: impl FnMut(ast::visit::Node<'a>) -> Option<T>,
) -> Option<T> {
    let mut found = None;
    ast::visit::walk(module, &mut |n| found = pick(n).or(found.take()));
    found
}

/// `last_node` for expressions.
pub(super) fn last_expr<'a, T>(
    module: &'a ast::Module,
    mut pick: impl FnMut(&'a ast::Expr) -> Option<T>,
) -> Option<T> {
    last_node(module, |n| match n {
        ast::visit::Node::Expr(e) => pick(e),
        _ => None,
    })
}

/// `last_node` for statements.
pub(super) fn last_stmt<'a, T>(
    module: &'a ast::Module,
    mut pick: impl FnMut(&'a ast::Stmt) -> Option<T>,
) -> Option<T> {
    last_node(module, |n| match n {
        ast::visit::Node::Stmt(st) => pick(st),
        _ => None,
    })
}

/// The signature of the last function (of nested ones, the innermost) starting before `off`.
pub(super) fn last_fn_before(module: &ast::Module, off: u32) -> Option<&ast::FnSig> {
    last_node(module, |n| match n {
        ast::visit::Node::Fn(sig, _) if sig.span.start <= off => Some(sig),
        _ => None,
    })
}

/// Offset of the start of the line containing `off`.
pub(super) fn line_start(text: &str, off: usize) -> usize {
    text[..off.min(text.len())].rfind('\n').map_or(0, |i| i + 1)
}

/// Offset just past the newline ending the line containing `off`.
pub(super) fn line_end(text: &str, off: usize) -> usize {
    text[off.min(text.len())..]
        .find('\n')
        .map_or(text.len(), |i| off + i + 1)
}

/// The leading whitespace of the line containing `off`.
pub(super) fn indent_at(text: &str, off: usize) -> &str {
    let l = &text[line_start(text, off)..];
    &l[..l.len() - l.trim_start_matches([' ', '\t']).len()]
}

pub(super) fn word_at(text: &str, off: usize) -> Option<(usize, usize)> {
    let b = text.as_bytes();
    let mut s = off.min(b.len());
    while s > 0 && (is_ident_byte(b[s - 1]) || b[s - 1] == b'@') {
        s -= 1;
    }
    let mut e = off.min(b.len());
    while e < b.len() && is_ident_byte(b[e]) {
        e += 1;
    }
    (s < e).then_some((s, e))
}

/// The extents of the string and character literals and comments of `text`.
pub(super) fn literals_and_comments(text: &str) -> Vec<(usize, usize)> {
    let (toks, _, comments) = crate::lexer::lex_with_comments(text, 0, 0);
    (toks.iter())
        .filter(|t| matches!(t.tok, Tok::Str(_) | Tok::Char(_)))
        .map(|t| (t.span.start as usize, t.span.end as usize))
        .chain(comments)
        .collect()
}

/// Whether `n` can name a declaration: an identifier that is not a keyword.
pub(super) fn valid_name(n: &str) -> bool {
    n.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && n.bytes().all(is_ident_byte)
        && !crate::parser::is_keyword(n)
}

/// Whether an offset is inside a string literal or a comment.
pub(super) fn in_string_or_comment(text: &str, off: usize) -> bool {
    literals_and_comments(text)
        .iter()
        .any(|&(s, e)| s <= off && off < e)
}

/// Line-based edits turning `old` into `new`: the changed region between the common prefix and
/// suffix of lines, split at lines that match. With a range, only edits touching it are kept.
pub(super) fn minimal_edits(old: &str, new: &str, range: Option<Range>) -> Vec<TextEdit> {
    if old == new {
        return vec![];
    }
    let a: Vec<&str> = old.split_inclusive('\n').collect();
    let b: Vec<&str> = new.split_inclusive('\n').collect();
    // longest common subsequence of lines (the files are small enough for O(n*m))
    let (n, m) = (a.len(), b.len());
    if n * m > 4_000_000 {
        let end = offset_to_pos(old, old.len());
        return vec![TextEdit::new(
            Range::new(Position::new(0, 0), end),
            new.to_string(),
        )];
    }
    let mut dp = vec![0u32; (n + 1) * (m + 1)];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i * (m + 1) + j] = if a[i] == b[j] {
                dp[(i + 1) * (m + 1) + j + 1] + 1
            } else {
                dp[(i + 1) * (m + 1) + j].max(dp[i * (m + 1) + j + 1])
            };
        }
    }
    let mut edits = Vec::new();
    let (mut i, mut j) = (0, 0);
    // where the changed lines being collected start in `a` and `b`
    let mut changed: Option<(usize, usize)> = None;
    loop {
        let same = i < n && j < m && a[i] == b[j];
        if same || (i == n && j == m) {
            if let Some((os, ns)) = changed.take() {
                edits.push(TextEdit::new(
                    Range::new(Position::new(os as u32, 0), Position::new(i as u32, 0)),
                    b[ns..j].concat(),
                ));
            }
            if !same {
                break;
            }
            i += 1;
            j += 1;
        } else {
            changed.get_or_insert((i, j));
            if j < m && (i == n || dp[i * (m + 1) + j + 1] >= dp[(i + 1) * (m + 1) + j]) {
                j += 1;
            } else {
                i += 1;
            }
        }
    }
    // an old text without a final newline: positions past its last line are clamped by clients
    if let Some(r) = range {
        edits.retain(|e| e.range.start.line <= r.end.line && e.range.end.line >= r.start.line);
    }
    edits
}

/// `.nc` files under a directory, skipping hidden directories and build output unless `all`
/// is set (dependencies live under `.nc/`).
pub(super) fn collect_nc_files(
    dir: &Path,
    all: bool,
    out: &mut Vec<PathBuf>,
    dirs: &mut Vec<PathBuf>,
    depth: usize,
) {
    if depth > 12 {
        return;
    }
    dirs.push(dir.to_path_buf());
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        let name = e.file_name();
        let name = name.to_string_lossy();
        if !all && (name.starts_with('.') || name == "target" || name == "node_modules") {
            continue;
        }
        match e.file_type() {
            Ok(t) if t.is_dir() => collect_nc_files(&p, all, out, dirs, depth + 1),
            Ok(t) if t.is_file() && name.ends_with(".nc") => out.push(p),
            _ => {}
        }
    }
}

/// Whether `range` of `text` contains the offset `off`.
pub(super) fn range_contains(text: &str, range: Range, off: usize) -> bool {
    pos_to_offset(text, range.start) <= off && off <= pos_to_offset(text, range.end)
}

pub(super) fn publish(
    path: &Path,
    diagnostics: Vec<Diagnostic>,
    version: Option<i32>,
) -> Notification {
    Notification::new(
        PublishDiagnostics::METHOD.to_string(),
        PublishDiagnosticsParams {
            uri: path_to_uri(path),
            diagnostics,
            version,
        },
    )
}

/// Diagnostics in order of position, without repeats.
pub(super) fn sort_diagnostics(mut diags: Vec<Diagnostic>) -> Vec<Diagnostic> {
    diags.sort_by(|a, b| (a.range.start, &a.message).cmp(&(b.range.start, &b.message)));
    diags.dedup_by(|a, b| a.range == b.range && a.message == b.message);
    diags
}

/// A compiler diagnostic as an LSP diagnostic, with the path of its file.
pub(super) fn to_diagnostic(
    sm: &SourceMap,
    d: crate::diag::Diag,
    severity: DiagnosticSeverity,
    code: Option<&str>,
    tags: Option<Vec<DiagnosticTag>>,
) -> (PathBuf, Diagnostic) {
    let f = sm.file(d.span.file);
    let message = d.format_for_lsp();
    let related_information = (!d.related().is_empty()).then(|| {
        d.related()
            .iter()
            .filter(|l| (l.span.file as usize) < sm.files.len())
            .map(|l| {
                let rf = sm.file(l.span.file);
                DiagnosticRelatedInformation {
                    location: Location::new(path_to_uri(&rf.path), file_range(rf, l.span)),
                    message: l.msg.clone(),
                }
            })
            .collect::<Vec<_>>()
    });
    let related_information = related_information.filter(|v| !v.is_empty());
    (
        f.path.clone(),
        Diagnostic {
            range: file_range(f, d.span),
            severity: Some(severity),
            code: code.or(d.code).map(|c| NumberOrString::String(c.into())),
            source: Some("ncc".into()),
            message,
            tags,
            related_information,
            data: (!d.data.is_empty()).then(|| serde_json::json!(d.data)),
            ..Default::default()
        },
    )
}

/// The code of a diagnostic, or "".
pub(super) fn diag_code(d: &Diagnostic) -> &str {
    match &d.code {
        Some(NumberOrString::String(c)) => c,
        _ => "",
    }
}

/// The `i`th value a compiler diagnostic is about (see `Diag::data`).
pub(super) fn diag_data(d: &Diagnostic, i: usize) -> Option<&str> {
    d.data.as_ref()?.get(i)?.as_str()
}
