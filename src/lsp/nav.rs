//! Type definition, call hierarchy, selection ranges and document links.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use lsp_types::*;

use super::{Analysis, Server, offset_to_pos, path_to_uri, pos_to_offset, range, uri_to_path};
use crate::ast::visit::{Node, walk};
use crate::check::index::{Call, DeclKind};
use crate::diag::Span;

/// An import or extern alias: its name, every occurrence in the file (the declaration first),
/// the occurrence under the cursor, the module's path as written and its file, when known.
pub(super) struct Alias {
    pub name: String,
    pub ranges: Vec<Range>,
    pub here: Range,
    pub module_path: String,
    pub target: Option<PathBuf>,
}

impl Server {
    pub(super) fn type_definition(
        &self,
        p: GotoDefinitionParams,
    ) -> Option<GotoDefinitionResponse> {
        let pp = p.text_document_position_params;
        let target = self
            .lookup(&pp.text_document.uri, pp.position)
            .and_then(|(a, r)| Some((a, r.type_def?)));
        let (a, def) = if let Some(t) = target {
            t
        } else {
            let (a, fid, text) = self.fresh(&pp.text_document.uri)?;
            let off = pos_to_offset(text, pp.position) as u32;
            let e = a.expr_around(fid, off, |e| e.type_def.is_some())?;
            (a, e.type_def?)
        };
        let span = a.decl(def).map_or(def, |d| d.name_span);
        Some(GotoDefinitionResponse::Scalar(a.location(span)))
    }

    /// The import or extern alias at a position.
    pub(super) fn alias_at(&self, uri: &Uri, pos: Position) -> Option<Alias> {
        let (path, text) = self.source(uri)?;
        let off = pos_to_offset(&text, pos);
        let (s, e) = super::word_at(&text, off)?;
        let name = &text[s..e];
        let module = self.module_of(&path, &text);
        let decl = module.aliases().find(|m| m.alias == name)?;
        let target = if decl.external {
            path.parent().map(|d| d.join(decl.path))
        } else {
            (self.analyses.get(&path)).and_then(|a| a.imports.get(name).cloned())
        };
        let lines = super::Lines::new(&text);
        let mut ranges = vec![lines.span_range(decl.alias_span)];
        let (toks, _) = crate::lexer::lex_all(&text, 0, 0);
        qualifier_uses(&toks, &mut |n, sp| {
            if n == name {
                ranges.push(lines.span_range(sp));
            }
        });
        // the cursor must be on one of them
        let &here = ranges
            .iter()
            .find(|r| super::range_contains(&text, **r, off))?;
        Some(Alias {
            name: name.to_string(),
            ranges,
            here,
            module_path: decl.path.to_string(),
            target,
        })
    }

    /// Import paths to update when `.nc` files are renamed.
    pub(super) fn will_rename_files(&self, p: RenameFilesParams) -> Option<WorkspaceEdit> {
        let mut edits = Vec::new();
        for f in &p.files {
            let path = |u: &str| uri_to_path(&u.parse().ok()?);
            let (Some(old), Some(new)) = (path(&f.old_uri), path(&f.new_uri)) else {
                continue;
            };
            // the new file does not exist yet: canonicalize its directory
            let new = match (
                new.parent().and_then(|d| std::fs::canonicalize(d).ok()),
                new.file_name(),
            ) {
                (Some(d), Some(n)) => d.join(n),
                _ => new,
            };
            for (importer, a) in &self.analyses {
                let Some(text) = self.text_of(importer) else {
                    continue;
                };
                let module = self.module_of(importer, &text);
                for im in module.imports() {
                    let Some(target) = a.imports.get(&im.alias) else {
                        continue;
                    };
                    // imports of the renamed file, and the renamed file's own imports when it
                    // moves to another directory
                    let moved = importer == &old && old.parent() != new.parent();
                    if target != &old && !moved {
                        continue;
                    }
                    let target = if target == &old { &new } else { target };
                    let Some(dir) = (if importer == &old { &new } else { importer }).parent()
                    else {
                        continue;
                    };
                    if let Some(path) = import_path(dir, target, &im.path)
                        && path != im.path
                        && let Some(s) = quoted_at(&text, im.span, &im.path)
                    {
                        let edit = TextEdit::new(range(&text, s, s + im.path.len()), path);
                        edits.push((path_to_uri(importer), edit));
                    }
                }
            }
        }
        (!edits.is_empty()).then(|| super::workspace_edits(edits))
    }

    /// "N references" above each module-level function, struct, enum and type, using the
    /// client's `editor.action.showReferences` command (as rust-analyzer does).
    pub(super) fn code_lenses(&self, p: CodeLensParams) -> Option<Vec<CodeLens>> {
        let path = uri_to_path(&p.text_document.uri)?;
        let (a, fid, _) = self.analysis(&p.text_document.uri)?;
        let mut out = Vec::new();
        for d in &a.index.decls {
            if d.span.file != fid
                || d.scope.is_some()
                || !matches!(
                    d.kind,
                    DeclKind::Function | DeclKind::Struct | DeclKind::Enum | DeclKind::Type
                )
            {
                continue;
            }
            let key = (path.clone(), d.span.start);
            let occ = self.occurrences(&key, &d.name);
            let decl_range = super::file_range(a.sm.file(fid), d.name_span);
            let locations: Vec<Location> = occ
                .into_iter()
                .filter(|(f, r)| !(f == &path && *r == decl_range))
                .map(|(f, r)| Location::new(path_to_uri(&f), r))
                .collect();
            let n = locations.len();
            out.push(CodeLens {
                range: decl_range,
                command: Some(Command::new(
                    format!("{n} reference{}", if n == 1 { "" } else { "s" }),
                    "editor.action.showReferences".into(),
                    Some(vec![
                        serde_json::json!(p.text_document.uri),
                        serde_json::json!(decl_range.start),
                        serde_json::json!(locations),
                    ]),
                )),
                data: None,
            });
        }
        out.sort_by_key(|l| l.range.start);
        out.dedup_by_key(|l| l.range);
        Some(out)
    }

    // ------------------------------------------------------------------ call hierarchy

    /// The function declared at `def` in an analysis, as a call-hierarchy item.
    fn hierarchy_item(a: &Analysis, def: Span) -> Option<CallHierarchyItem> {
        let d = a.decl(def)?;
        if d.kind != DeclKind::Function {
            return None;
        }
        let f = a.sm.file(def.file);
        let sel = d.name_span;
        Some(CallHierarchyItem {
            name: d.name.clone(),
            kind: SymbolKind::FUNCTION,
            tags: None,
            detail: Some(d.detail.clone()),
            uri: path_to_uri(&f.path),
            range: super::file_range(f, def),
            selection_range: super::file_range(f, sel),
            data: Some(serde_json::json!({
                "path": f.path.to_string_lossy(),
                "start": def.start,
            })),
        })
    }

    /// The function a call-hierarchy item stands for: its file and signature offset.
    fn item_key(item: &CallHierarchyItem) -> Option<(PathBuf, u32)> {
        let d = item.data.as_ref()?;
        Some((
            PathBuf::from(d["path"].as_str()?),
            d["start"].as_u64()? as u32,
        ))
    }

    pub(super) fn prepare_call_hierarchy(
        &self,
        p: CallHierarchyPrepareParams,
    ) -> Option<Vec<CallHierarchyItem>> {
        let pp = p.text_document_position_params;
        let (a, r) = self.lookup(&pp.text_document.uri, pp.position)?;
        Some(vec![Self::hierarchy_item(a, r.def?)?])
    }

    pub(super) fn incoming_calls(
        &self,
        p: CallHierarchyIncomingCallsParams,
    ) -> Option<Vec<CallHierarchyIncomingCall>> {
        let key = Self::item_key(&p.item)?;
        let calls = self.grouped_calls(|a, c| {
            if (a.sm.file(c.callee.file).path.clone(), c.callee.start) != key {
                return None;
            }
            if let Some(s) = c.caller
                && let Some(item) = Self::hierarchy_item(a, s)
            {
                return Some(((a.sm.file(s.file).path.clone(), s.start), item));
            }
            // the top level of a file (or a test)
            let at_file = a.sm.file(c.at.file);
            let path = at_file.path.clone();
            let item = CallHierarchyItem {
                name: (path.file_name().unwrap_or_default().to_string_lossy()).into_owned(),
                kind: SymbolKind::FILE,
                tags: None,
                detail: Some("top level".into()),
                uri: path_to_uri(&path),
                range: Range::new(
                    Position::new(0, 0),
                    offset_to_pos(&at_file.text, at_file.text.len()),
                ),
                selection_range: Range::new(Position::new(0, 0), Position::new(0, 0)),
                data: None,
            };
            Some(((path, u32::MAX), item))
        });
        Some(
            (calls.into_iter())
                .map(|(from, from_ranges)| CallHierarchyIncomingCall { from, from_ranges })
                .collect(),
        )
    }

    pub(super) fn outgoing_calls(
        &self,
        p: CallHierarchyOutgoingCallsParams,
    ) -> Option<Vec<CallHierarchyOutgoingCall>> {
        let key = Self::item_key(&p.item)?;
        let calls = self.grouped_calls(|a, c| {
            let caller = c.caller?;
            if (a.sm.file(caller.file).path.clone(), caller.start) != key {
                return None;
            }
            let ck = (a.sm.file(c.callee.file).path.clone(), c.callee.start);
            Some((ck, Self::hierarchy_item(a, c.callee)?))
        });
        Some(
            (calls.into_iter())
                .map(|(to, from_ranges)| CallHierarchyOutgoingCall { to, from_ranges })
                .collect(),
        )
    }

    /// The call sites of every analysis, each once, grouped by the item (with its sort key)
    /// that `group` gives them; `None` leaves a call out.
    fn grouped_calls(
        &self,
        group: impl Fn(&Analysis, &Call) -> Option<((PathBuf, u32), CallHierarchyItem)>,
    ) -> Vec<(CallHierarchyItem, Vec<Range>)> {
        let mut groups: BTreeMap<(PathBuf, u32), (CallHierarchyItem, Vec<Range>)> = BTreeMap::new();
        let mut seen = std::collections::HashSet::new();
        for a in self.analyses.values() {
            for c in &a.index.calls {
                let Some((key, item)) = group(a, c) else {
                    continue;
                };
                let at_file = a.sm.file(c.at.file);
                if seen.insert((at_file.path.clone(), c.at.start)) {
                    let ranges = &mut groups.entry(key).or_insert_with(|| (item, vec![])).1;
                    ranges.push(super::file_range(at_file, c.at));
                }
            }
        }
        groups.into_values().collect()
    }

    // ------------------------------------------------------------------ selection ranges

    pub(super) fn selection_ranges(&self, p: SelectionRangeParams) -> Option<Vec<SelectionRange>> {
        let (path, text) = self.source(&p.text_document.uri)?;
        let module = self.module_of(&path, &text);
        let mut spans = Vec::new();
        walk(&module, &mut |n| {
            if let Node::Span(s) = n {
                spans.push(s);
            }
        });
        spans.push(Span::new(0, 0, text.len()));
        let lines = super::Lines::new(&text);
        let mut out = Vec::new();
        for pos in p.positions {
            let off = pos_to_offset(&text, pos) as u32;
            let mut chain: Vec<Span> = spans
                .iter()
                .filter(|s| s.start <= off && off <= s.end && s.end > s.start)
                .copied()
                .collect();
            if let Some((s, e)) = super::word_at(&text, off as usize) {
                chain.push(Span::new(0, s, e));
            }
            // innermost first; equal ranges collapse
            chain.sort_by_key(|s| std::cmp::Reverse(s.end - s.start));
            chain.dedup_by_key(|s| (s.start, s.end));
            let mut parent: Option<Box<SelectionRange>> = None;
            for s in chain {
                parent = Some(Box::new(SelectionRange {
                    range: lines.span_range(s),
                    parent,
                }));
            }
            out.push(parent.map(|b| *b).unwrap_or(SelectionRange {
                range: Range::new(pos, pos),
                parent: None,
            }));
        }
        Some(out)
    }

    // ------------------------------------------------------------------ document links

    pub(super) fn document_links(&self, p: DocumentLinkParams) -> Option<Vec<DocumentLink>> {
        let (path, text) = self.source(&p.text_document.uri)?;
        let module = self.module_of(&path, &text);
        let dir = path.parent()?.to_path_buf();
        let imports = self.analyses.get(&path).map(|a| &a.imports);
        let mut out = Vec::new();
        for m in module.aliases() {
            let target = if m.external {
                Some(dir.join(m.path))
            } else {
                imports.and_then(|i| i.get(m.alias)).cloned()
            };
            if let Some(target) = target.filter(|t| t.is_file())
                && let Some(s) = quoted_at(&text, m.span, m.path)
            {
                out.push(link(&text, s, s + m.path.len(), &target));
            }
        }
        // `@embed("./file")`
        walk(&module, &mut |n| {
            if let Node::Expr(e) = n
                && let crate::ast::ExprKind::Builtin(name, _, args) = &e.kind
                && name == "embed"
                && let [arg] = args.as_slice()
                && let crate::ast::ExprKind::Str(segs) = &arg.kind
                && let [crate::ast::StrSeg::Lit(lit)] = segs.as_slice()
                && arg.span.end > arg.span.start + 1
                && let Some(target) = resolve_relative(&dir, lit)
            {
                let (s, e) = (arg.span.start as usize + 1, arg.span.end as usize - 1);
                out.push(link(&text, s, e, &target));
            }
        });
        Some(out)
    }
}

/// The import path of `target` from a file in `dir`, in the style of the old path: relative
/// (`./x`, `../x`) or from the project root (`.../x`). Dependency imports are left alone.
fn import_path(dir: &Path, target: &Path, old: &str) -> Option<String> {
    let stem = target.with_extension("");
    if old.starts_with(".../") {
        let root = crate::modules::find_root(dir)?;
        let rel = stem.strip_prefix(&root).ok()?;
        return Some(format!(".../{}", rel.to_string_lossy()));
    }
    if !(old.starts_with("./") || old.starts_with("../")) {
        return None;
    }
    let from: Vec<_> = dir.components().collect();
    let to: Vec<_> = stem.components().collect();
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<String> = vec!["..".into(); from.len() - common];
    parts.extend(
        to[common..]
            .iter()
            .map(|c| c.as_os_str().to_string_lossy().into_owned()),
    );
    let rel = parts.join("/");
    Some(if rel.starts_with("..") {
        rel
    } else {
        format!("./{rel}")
    })
}

/// Every name used as a qualifier (`name.`) in tokens, including in string interpolations:
/// the name and its span.
pub(super) fn qualifier_uses(toks: &[crate::lexer::Token], out: &mut dyn FnMut(&str, Span)) {
    use crate::lexer::{StrPart, Tok};
    for (i, t) in toks.iter().enumerate() {
        match &t.tok {
            Tok::Ident(n) if matches!(toks.get(i + 1).map(|t| &t.tok), Some(Tok::Dot)) => {
                out(n, t.span);
            }
            Tok::Str(parts) => {
                for p in parts {
                    if let StrPart::Expr(src, off) = p {
                        qualifier_uses(&crate::lexer::lex_all(src, 0, *off).0, out);
                    }
                }
            }
            _ => {}
        }
    }
}

/// The offset of `lit` written as a quoted string inside `span`.
fn quoted_at(text: &str, span: Span, lit: &str) -> Option<usize> {
    let seg = &text[span.start as usize..(span.end as usize).min(text.len())];
    seg.find(&format!("\"{lit}\""))
        .map(|i| span.start as usize + i + 1)
}

fn link(text: &str, s: usize, e: usize, target: &Path) -> DocumentLink {
    DocumentLink {
        range: range(text, s, e),
        target: Some(path_to_uri(target)),
        tooltip: Some(target.display().to_string()),
        data: None,
    }
}

/// The directory `./x`, `../x` or `.../x` (from the project root) starts from, from a file in
/// `dir`, and the rest of the path.
pub(super) fn relative_base<'p>(dir: &Path, path: &'p str) -> Option<(PathBuf, &'p str)> {
    if let Some(rel) = path.strip_prefix(".../") {
        Some((crate::modules::find_root(dir)?, rel))
    } else if path.starts_with("./") || path.starts_with("../") {
        Some((dir.to_path_buf(), path.strip_prefix("./").unwrap_or(path)))
    } else {
        None
    }
}

/// Resolve `./x`, `../x` or `.../x` like `@embed` does.
fn resolve_relative(dir: &Path, path: &str) -> Option<PathBuf> {
    crate::modules::resolve_prefixed_path(dir, path, || crate::modules::find_root(dir))
        .filter(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_paths() {
        let p = |d: &str, t: &str, o: &str| import_path(Path::new(d), Path::new(t), o);
        assert_eq!(p("/a/b", "/a/b/c.nc", "./x").as_deref(), Some("./c"));
        assert_eq!(p("/a/b", "/a/lib/c.nc", "./x").as_deref(), Some("../lib/c"));
        assert_eq!(
            p("/a/b", "/a/b/sub/c.nc", "../x").as_deref(),
            Some("./sub/c")
        );
        assert_eq!(p("/a/b", "/a/b/c.nc", "std/x"), None);
    }
}
