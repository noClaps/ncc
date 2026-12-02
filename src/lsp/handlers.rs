//! Hover, definition, symbols, references, highlights, rename, folding and formatting.

use std::collections::HashSet;
use std::path::PathBuf;

use lsp_types::*;

use super::docs::{self, BUILTINS};
use super::{
    Analysis, Lines, Server, file_range, in_string_or_comment, indent_at, line_start, md_hover,
    minimal_edits, path_to_uri, pos_to_offset, range, range_contains, span_range, uri_to_path,
    valid_name, word_at, workspace_edits,
};
use crate::ast::visit::{Node, walk};
use crate::ast::{self, ExprKind as E, StmtKind as S};
use crate::check::index::DeclKind;
use crate::diag::Span;
use crate::lexer::Tok;

/// A document symbol, serialized like `DocumentSymbol` but without its deprecated
/// `deprecated` field (which `DocumentSymbol` cannot be built without).
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct DocSymbol {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    kind: SymbolKind,
    range: Range,
    selection_range: Range,
    #[serde(skip_serializing_if = "Option::is_none")]
    children: Option<Vec<Self>>,
}

/// A symbol's identity across analyses: its definition's file and offset.
pub(super) type SymKey = (PathBuf, u32);

impl Server {
    /// Find the innermost indexed reference at a position.
    pub(super) fn lookup(
        &self,
        uri: &Uri,
        pos: Position,
    ) -> Option<(&Analysis, &crate::check::index::SymRef)> {
        let (a, fid, text) = self.analysis(uri)?;
        let off = pos_to_offset(text, pos) as u32;
        a.ref_at(fid, off).map(|r| (a, r))
    }

    pub(super) fn hover(&self, p: HoverParams) -> Option<Hover> {
        let pp = p.text_document_position_params;
        if let Some(h) = self.builtin_hover(&pp) {
            return Some(h);
        }
        if let Some(alias) = self.alias_at(&pp.text_document.uri, pp.position)
            && let Some(target) = alias.target
        {
            let module = alias.module_path;
            return md_hover(
                format!("```nc\nmodule {module}\n```\n\n`{}`", target.display()),
                alias.here,
            );
        }
        if let Some((a, r)) = self.lookup(&pp.text_document.uri, pp.position) {
            let text = &a.sm.file(r.span.file).text;
            let mut value = format!("```nc\n{}\n```", r.hover);
            if let Some(def) = r.def {
                let f = a.sm.file(def.file);
                if let Some(doc) = docs::doc_comment(&f.text, def) {
                    value.push_str("\n\n---\n\n");
                    value.push_str(&doc);
                }
                if def.file != r.span.file {
                    let name = f.path.file_name().unwrap_or_default().to_string_lossy();
                    value.push_str(&format!("\n\n*Defined in `{name}`*"));
                }
            }
            return md_hover(value, span_range(text, r.span));
        }
        // keywords
        if let Some((_, text)) = self.source(&pp.text_document.uri)
            && let Some((s, e)) = word_at(&text, pos_to_offset(&text, pp.position))
            && let Some((_, doc)) = docs::KEYWORD_DOCS.iter().find(|(k, _)| *k == &text[s..e])
            && !in_string_or_comment(&text, s)
        {
            return md_hover(
                format!("```nc\n{}\n```\n\n---\n\n{doc}", &text[s..e]),
                range(&text, s, e),
            );
        }
        // the type of the innermost expression under the cursor
        let (a, fid, text) = self.fresh(&pp.text_document.uri)?;
        let off = pos_to_offset(text, pp.position) as u32;
        let e = a.expr_around(fid, off, |_| true)?;
        md_hover(
            format!("```nc\n{}\n```", a.show(e.ty)),
            span_range(text, e.span),
        )
    }

    fn builtin_hover(&self, pp: &TextDocumentPositionParams) -> Option<Hover> {
        let (_, text) = self.source(&pp.text_document.uri)?;
        let off = pos_to_offset(&text, pp.position);
        let (s, e) = word_at(&text, off)?;
        let word = text[s..e].strip_prefix('@')?;
        let b = BUILTINS.iter().find(|b| b.name == word)?;
        md_hover(
            format!("```nc\n{}\n```\n\n---\n\n{}", b.label(), b.doc),
            range(&text, s, e),
        )
    }

    pub(super) fn definition(&self, p: GotoDefinitionParams) -> Option<GotoDefinitionResponse> {
        let pp = p.text_document_position_params;
        if let Some(target) = self
            .alias_at(&pp.text_document.uri, pp.position)
            .and_then(|a| a.target)
        {
            let start = Range::new(Position::new(0, 0), Position::new(0, 0));
            return Some(GotoDefinitionResponse::Scalar(Location::new(
                path_to_uri(&target),
                start,
            )));
        }
        let (a, r) = self.lookup(&pp.text_document.uri, pp.position)?;
        Some(GotoDefinitionResponse::Scalar(a.location(r.def?)))
    }

    pub(super) fn symbols(&self, p: DocumentSymbolParams) -> Option<Vec<DocSymbol>> {
        let (path, text) = self.source(&p.text_document.uri)?;
        let module = self.module_of(&path, &text);
        let lines = Lines::new(&text);
        use SymbolKind as K;
        // `span` is the whole declaration, `name_span` its name
        let sym = |name: &str, kind, span, name_span, detail, children| DocSymbol {
            name: if name.is_empty() { "_" } else { name }.to_string(),
            detail,
            kind,
            range: lines.span_range(span),
            selection_range: lines.span_range(name_span),
            children,
        };
        let src = |sp: Span| -> String {
            text.get(sp.start as usize..sp.end as usize)
                .unwrap_or("")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        };
        // a function, with `<type T>(int a, int b) int` built from its parsed signature
        let fn_sym = |sig: &ast::FnSig, span: Span, children| {
            let tps = ast::GenericParam::list(&sig.type_params);
            let ps: Vec<String> = sig.params.iter().map(ast::Param::show).collect();
            let ret = sig
                .ret
                .as_ref()
                .map(|r| format!(" {}", r.show()))
                .unwrap_or_default();
            let detail = Some(format!("{tps}({}){ret}", ps.join(", ")));
            sym(&sig.name, K::FUNCTION, span, sig.span, detail, children)
        };
        let fn_symbol = |f: &ast::FnDecl| {
            // functions declared directly in the body
            let nested: Vec<DocSymbol> = (f.body.stmts.iter())
                .filter_map(|st| match &st.kind {
                    ast::StmtKind::Fn(g) => Some(fn_sym(&g.sig, g.sig.span.to(g.body.span), None)),
                    _ => None,
                })
                .collect();
            let nested = (!nested.is_empty()).then_some(nested);
            fn_sym(&f.sig, f.sig.span.to(f.body.span), nested)
        };
        let mut out = Vec::new();
        for it in &module.items {
            let symbol = match it {
                ast::Item::Fn(f) => fn_symbol(f),
                ast::Item::Struct(s) => {
                    let fields = (s.fields.iter())
                        .map(|f| {
                            let detail = Some(src(f.ty.span()));
                            sym(&f.name, K::FIELD, f.span, f.span, detail, None)
                        })
                        .collect();
                    sym(&s.name, K::STRUCT, s.span, s.name_span, None, Some(fields))
                }
                ast::Item::Enum(e) => {
                    let vs = (e.variants.iter())
                        .map(|v| {
                            let detail = (!v.payload.is_empty()).then(|| {
                                let ts: Vec<String> =
                                    v.payload.iter().map(|t| src(t.span())).collect();
                                format!("({})", ts.join(", "))
                            });
                            sym(&v.name, K::ENUM_MEMBER, v.span, v.span, detail, None)
                        })
                        .collect();
                    sym(&e.name, K::ENUM, e.span, e.name_span, None, Some(vs))
                }
                ast::Item::Type(t) => {
                    let d = Some(src(t.ty.span()));
                    sym(&t.name, K::TYPE_PARAMETER, t.span, t.name_span, d, None)
                }
                ast::Item::Test(t) => {
                    let detail = Some("test".into());
                    sym(&t.name, K::METHOD, t.span, t.name_span, detail, None)
                }
                ast::Item::Extern(e) => {
                    let fs = e.fns.iter().map(|f| fn_sym(&f.sig, f.sig.span, None));
                    let (detail, fs) = (Some(e.path.clone()), Some(fs.collect()));
                    sym(&e.alias, K::MODULE, e.span, e.alias_span, detail, fs)
                }
                ast::Item::Import(im) => {
                    let detail = Some(im.path.clone());
                    sym(&im.alias, K::MODULE, im.span, im.alias_span, detail, None)
                }
                ast::Item::Stmt(s) => match &s.kind {
                    ast::StmtKind::VarDecl {
                        targets, mutable, ..
                    } => {
                        let kind = if *mutable { K::VARIABLE } else { K::CONSTANT };
                        for t in targets {
                            let detail = Some(src(t.ty.span()));
                            out.push(sym(&t.name, kind, t.span, t.name_span, detail, None));
                        }
                        continue;
                    }
                    ast::StmtKind::FnVar {
                        name, name_span, ..
                    } => sym(name, K::FUNCTION, s.span, *name_span, None, None),
                    ast::StmtKind::Fn(f) => fn_symbol(f),
                    _ => continue,
                },
            };
            out.push(symbol);
        }
        Some(out)
    }

    fn key_of(a: &Analysis, def: Span) -> SymKey {
        (a.sm.file(def.file).path.clone(), def.start)
    }

    /// The symbol at a position: its key, name, and declaration name range.
    fn symbol_at(&self, uri: &Uri, pos: Position) -> Option<(SymKey, String, Range)> {
        let (a, r) = self.lookup(uri, pos)?;
        let def = r.def?;
        let decl = a.decl(def)?;
        let decl_range = file_range(a.sm.file(def.file), decl.name_span);
        Some((Self::key_of(a, def), decl.name.clone(), decl_range))
    }

    /// Every occurrence of a symbol named `name` (declaration and uses) in all analysed files.
    pub(super) fn occurrences(&self, key: &SymKey, name: &str) -> Vec<(PathBuf, Range)> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for a in self.analyses.values() {
            for r in &a.index.refs {
                let Some(def) = r.def else { continue };
                if def.start != key.1 || a.sm.file(def.file).path != key.0 {
                    continue;
                }
                let f = a.sm.file(r.span.file);
                let ns = r.name_span;
                if f.text.get(ns.start as usize..ns.end as usize) != Some(name) {
                    continue;
                }
                if seen.insert((f.path.clone(), ns.start)) {
                    out.push((f.path.clone(), file_range(f, ns)));
                }
            }
        }
        out.sort_by(|a, b| (&a.0, a.1.start).cmp(&(&b.0, b.1.start)));
        out
    }

    /// The import alias or symbol at a position: its name and its occurrences in the document.
    fn ranges_here(&self, uri: &Uri, pos: Position) -> Option<(String, Vec<Range>)> {
        if let Some(alias) = self.alias_at(uri, pos) {
            return Some((alias.name, alias.ranges));
        }
        let path = uri_to_path(uri)?;
        let (key, name, _) = self.symbol_at(uri, pos)?;
        let ranges = (self.occurrences(&key, &name).into_iter())
            .filter(|(p, _)| *p == path)
            .map(|(_, r)| r)
            .collect();
        Some((name, ranges))
    }

    pub(super) fn references(&self, p: ReferenceParams) -> Option<Vec<Location>> {
        let pp = p.text_document_position;
        if let Some(alias) = self.alias_at(&pp.text_document.uri, pp.position) {
            let skip = usize::from(!p.context.include_declaration);
            return Some(
                (alias.ranges.into_iter())
                    .skip(skip)
                    .map(|r| Location::new(pp.text_document.uri.clone(), r))
                    .collect(),
            );
        }
        let (key, name, decl_range) = self.symbol_at(&pp.text_document.uri, pp.position)?;
        let occ = self.occurrences(&key, &name);
        Some(
            occ.into_iter()
                .filter(|(path, r)| {
                    p.context.include_declaration || !(*path == key.0 && *r == decl_range)
                })
                .map(|(path, range)| Location::new(path_to_uri(&path), range))
                .collect(),
        )
    }

    pub(super) fn highlights(&self, p: DocumentHighlightParams) -> Option<Vec<DocumentHighlight>> {
        let pp = p.text_document_position_params;
        // `fn`/`return`/`throw`/`try`: the function and its exit points
        let exits = self.source(&pp.text_document.uri).and_then(|(path, text)| {
            let off = pos_to_offset(&text, pp.position);
            if in_string_or_comment(&text, off) {
                return None;
            }
            exit_points(&self.module_of(&path, &text), &text, off)
        });
        let ranges = match exits {
            Some(r) => r,
            None => self.ranges_here(&pp.text_document.uri, pp.position)?.1,
        };
        let kind = Some(DocumentHighlightKind::TEXT);
        Some(
            ranges
                .into_iter()
                .map(|range| DocumentHighlight { range, kind })
                .collect(),
        )
    }

    pub(super) fn prepare_rename(
        &self,
        p: TextDocumentPositionParams,
    ) -> Option<PrepareRenameResponse> {
        let (name, ranges) = self.ranges_here(&p.text_document.uri, p.position)?;
        let (_, text) = self.source(&p.text_document.uri)?;
        let off = pos_to_offset(&text, p.position);
        // the cursor must be on the name itself
        ranges
            .into_iter()
            .find(|r| range_contains(&text, *r, off))
            .map(|range| PrepareRenameResponse::RangeWithPlaceholder {
                range,
                placeholder: name,
            })
    }

    pub(super) fn rename(&self, p: RenameParams) -> Result<Option<WorkspaceEdit>, String> {
        let pp = p.text_document_position;
        let new = p.new_name.trim();
        if !valid_name(new) || new == "_" {
            return Err(format!("`{new}` is not a valid name"));
        }
        let mut edits = Vec::new();
        if let Some(alias) = self.alias_at(&pp.text_document.uri, pp.position) {
            for r in alias.ranges {
                edits.push((
                    pp.text_document.uri.clone(),
                    TextEdit::new(r, new.to_string()),
                ));
            }
        } else {
            let Some((key, name, _)) = self.symbol_at(&pp.text_document.uri, pp.position) else {
                return Ok(None);
            };
            self.check_clash(&key, new)?;
            for (path, range) in self.occurrences(&key, &name) {
                edits.push((path_to_uri(&path), TextEdit::new(range, new.to_string())));
            }
        }
        Ok(Some(workspace_edits(edits)))
    }

    /// Fails when renaming the symbol `key` to `new` would clash with a declaration.
    fn check_clash(&self, key: &SymKey, new: &str) -> Result<(), String> {
        // a name that is already declared where the symbol is declared would clash
        if let Some(a) = self.analyses.get(&key.0)
            && let Some(fid) = a.file_id(&key.0)
            && let Some(d) = a.decl_at.keys().find(|s| s.file == fid && s.start == key.1)
            && let Some(decl) = a.decl(*d)
        {
            let member = |k| matches!(k, DeclKind::Field | DeclKind::Variant);
            let clash = a.index.decls.iter().any(|o| {
                o.name == new
                    && o.span.file == fid
                    && if member(decl.kind) {
                        // fields and variants clash only with their siblings
                        o.kind == decl.kind
                            && a.index.decls.iter().any(|p| {
                                matches!(p.kind, DeclKind::Struct | DeclKind::Enum)
                                    && p.span.start <= o.span.start.min(decl.span.start)
                                    && o.span.end.max(decl.span.end) <= p.span.end
                            })
                    } else {
                        o.scope == decl.scope && !member(o.kind)
                    }
            });
            if clash {
                return Err(format!("`{new}` is already declared here"));
            }
        }
        Ok(())
    }

    pub(super) fn folding(&self, p: FoldingRangeParams) -> Option<Vec<FoldingRange>> {
        let (_, text) = self.source(&p.text_document.uri)?;
        let (toks, _) = crate::lexer::lex_all(&text, 0, 0);
        let lines = Lines::new(&text);
        let line = |off: u32| lines.pos(off as usize).line;
        let mut out = Vec::new();
        // open brackets: (offset, whether it is an import block)
        let mut stack: Vec<(u32, bool)> = Vec::new();
        for (i, t) in toks.iter().enumerate() {
            match t.tok {
                Tok::LBrace | Tok::LBracket | Tok::LParen => {
                    let import =
                        i > 0 && matches!(&toks[i - 1].tok, Tok::Ident(k) if k == "import");
                    stack.push((t.span.start, import));
                }
                Tok::RBrace | Tok::RBracket | Tok::RParen => {
                    if let Some((open, import)) = stack.pop() {
                        let (a, b) = (line(open), line(t.span.start));
                        if b > a {
                            out.push(FoldingRange {
                                start_line: a,
                                end_line: b - 1,
                                kind: import.then_some(FoldingRangeKind::Imports),
                                ..Default::default()
                            });
                        }
                    }
                }
                _ => {}
            }
        }
        // runs of comment lines
        let mut run: Option<(u32, u32)> = None;
        // (a trailing non-comment line ends the last run)
        for (i, l) in text.lines().chain([""]).enumerate() {
            let i = i as u32;
            if l.trim_start().starts_with("//") {
                run = Some((run.map_or(i, |r| r.0), i));
            } else if let Some((s, e)) = run.take()
                && e > s
            {
                out.push(FoldingRange {
                    start_line: s,
                    end_line: e,
                    kind: Some(FoldingRangeKind::Comment),
                    ..Default::default()
                });
            }
        }
        Some(out)
    }

    pub(super) fn workspace_symbols(&self, p: WorkspaceSymbolParams) -> WorkspaceSymbolResponse {
        let q = p.query.to_lowercase();
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for a in self.analyses.values() {
            for d in &a.index.decls {
                let kind = match d.kind {
                    DeclKind::Function if d.scope.is_none() => SymbolKind::FUNCTION,
                    DeclKind::Struct => SymbolKind::STRUCT,
                    DeclKind::Enum => SymbolKind::ENUM,
                    DeclKind::Type => SymbolKind::TYPE_PARAMETER,
                    DeclKind::Variable if d.scope.is_none() && d.mutable => SymbolKind::VARIABLE,
                    DeclKind::Variable if d.scope.is_none() => SymbolKind::CONSTANT,
                    _ => continue,
                };
                if !d.name.to_lowercase().contains(&q) {
                    continue;
                }
                let f = a.sm.file(d.span.file);
                if !seen.insert((f.path.clone(), d.span.start)) {
                    continue;
                }
                out.push(WorkspaceSymbol {
                    name: d.name.clone(),
                    kind,
                    tags: None,
                    container_name: f.path.file_name().map(|n| n.to_string_lossy().into_owned()),
                    location: OneOf::Left(a.location(d.name_span)),
                    data: None,
                });
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        WorkspaceSymbolResponse::Nested(out)
    }

    /// Formatting with `ncc fmt`'s rules (nothing when the document has syntax errors). With a
    /// range, the whole document is formatted and only the changes to its lines are kept.
    pub(super) fn formatting(&self, uri: &Uri, range: Option<Range>) -> Option<Vec<TextEdit>> {
        let (_, text) = self.source(uri)?;
        let formatted = crate::fmt::format(&text).ok()?;
        Some(minimal_edits(&text, &formatted, range))
    }

    /// After a `}` that starts its line, indent it like the line of its `{`.
    pub(super) fn on_type_formatting(
        &self,
        p: DocumentOnTypeFormattingParams,
    ) -> Option<Vec<TextEdit>> {
        let (_, text) = self.source(&p.text_document_position.text_document.uri)?;
        let off = pos_to_offset(&text, p.text_document_position.position);
        let (toks, _) = crate::lexer::lex_all(&text, 0, 0);
        let close = toks
            .iter()
            .position(|t| t.tok == Tok::RBrace && t.span.end as usize == off)?;
        let ls = line_start(&text, off - 1);
        if !text[ls..off - 1].trim().is_empty() {
            return Some(vec![]);
        }
        let mut depth = 0;
        let open = toks[..close].iter().rev().find(|t| match t.tok {
            Tok::RBrace => {
                depth += 1;
                false
            }
            Tok::LBrace if depth > 0 => {
                depth -= 1;
                false
            }
            Tok::LBrace => true,
            _ => false,
        })?;
        let indent = indent_at(&text, open.span.start as usize);
        if &text[ls..off - 1] == indent {
            return Some(vec![]);
        }
        Some(vec![TextEdit::new(
            range(&text, ls, off - 1),
            indent.to_string(),
        )])
    }
}

/// Ranges to highlight for a `fn`, `return`, `throw` or `try` keyword at `off`: the function's
/// keyword and every way out of it (returns, throws, `try`s), as rust-analyzer does.
fn exit_points(module: &ast::Module, text: &str, off: usize) -> Option<Vec<Range>> {
    let (s, e) = word_at(text, off)?;
    let word = &text[s..e];
    if !matches!(word, "fn" | "return" | "throw" | "try") {
        return None;
    }
    // every function: (keyword offset, body)
    let mut fns: Vec<(usize, &ast::Block)> = Vec::new();
    walk(module, &mut |n| {
        if let Node::Fn(sig, body) = n {
            // a declaration's span is its name; a literal's, its keyword
            let at = sig.span.start as usize;
            let kw = match sig.name.as_str() {
                "" => at,
                _ => text[..at].rfind("fn").unwrap_or(0),
            };
            fns.push((kw, body));
        }
    });
    // the function the keyword belongs to: the one it opens, or the innermost around it
    let (kw, body) = if word == "fn" {
        *fns.iter().find(|(k, _)| *k == s)?
    } else {
        *fns.iter()
            .filter(|(_, b)| b.span.start as usize <= s && s < b.span.end as usize)
            .max_by_key(|(_, b)| b.span.start)?
    };
    let nested: Vec<(u32, u32)> = fns
        .iter()
        .filter(|(k, b)| *k != kw && body.span.start < b.span.start && b.span.end <= body.span.end)
        .map(|(_, b)| (b.span.start, b.span.end))
        .collect();
    let inside_nested = |p: u32| nested.iter().any(|&(a, b)| a <= p && p < b);
    let mut out = vec![range(text, kw, kw + 2)];
    let mut push_kw = |p: u32, k: &str| {
        if !inside_nested(p) && text[p as usize..].starts_with(k) {
            out.push(range(text, p as usize, p as usize + k.len()));
        }
    };
    let mut visit = |n: Node| match n {
        Node::Stmt(st) => match &st.kind {
            S::Return(_) => push_kw(st.span.start, "return"),
            S::Throw(_) => push_kw(st.span.start, "throw"),
            _ => {}
        },
        Node::Expr(x) => {
            if let E::Try(_) = &x.kind {
                push_kw(x.span.start, "try");
            }
        }
        _ => {}
    };
    crate::ast::visit::block_spans(body, &mut visit);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_point_highlights() {
        let src = "fn f(int x) int! {\n  fn g() int {\n    return 1\n  }\n  if {\n    x > 1 -> { throw \"no\" }\n    _ -> {}\n  }\n  return try h()\n}\n";
        let m = crate::parser::parse_module_recover(src, 0).0;
        let r = exit_points(&m, src, 0).unwrap();
        let lines: Vec<u32> = r.iter().map(|r| r.start.line).collect();
        // `fn`, `throw`, `return`, `try` -- not the nested function's `return`
        assert_eq!(lines, [0, 5, 8, 8]);
    }
}
