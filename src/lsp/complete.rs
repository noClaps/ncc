//! Completion: scope-aware names, members of any typed expression (`a.b[0].c.`), struct literal
//! fields, enum variants, module members, builtins, import and `@embed` paths, and snippets.

use std::collections::{BTreeSet, HashSet};
use std::path::Path;

use lsp_types::*;

use super::context::{
    Seg, arg_ty, chain_ty, doc_at, enclosing_fn_return, follow, in_fn_header, literal_struct,
    open_string, qualified, receiver_chain, struct_fields, struct_literal_fields, tabstops,
    unclosed, visible,
};
use super::{Analysis, BUILTINS, KEYWORDS, Server, pos_to_offset, tyexpr};
use crate::ast::{self, TypeExpr as T};
use crate::check::index::{DeclKind, SymDecl};
use crate::lexer::{Tok, Token, is_ident_byte};
use crate::types::TyId;

/// Keyword snippets: label, snippet body, description.
const SNIPPETS: &[(&str, &str, &str)] = &[
    ("fn", "fn ${1:name}($2) {\n\t$0\n}", "function"),
    (
        "if",
        "if ${1:value} {\n\t${2:pattern} -> { $0 }\n\t_ -> {}\n}",
        "match a value",
    ),
    (
        "if",
        "if {\n\t${1:condition} -> { $0 }\n\t_ -> {}\n}",
        "conditions",
    ),
    ("while", "while ${1:condition} {\n\t$0\n}", "loop"),
    (
        "for",
        "for ${1:i} in ${2:items} {\n\t$0\n}",
        "loop over a collection",
    ),
    ("struct", "struct ${1:Name} {\n\t$0\n}", "struct"),
    ("enum", "enum ${1:Name} {\n\t$0\n}", "enum"),
    ("test", "test \"${1:name}\" {\n\t$0\n}", "test"),
    (
        "import",
        "import { \"${1:path}\" as ${2:alias} }",
        "import a module",
    ),
    ("lock", "lock ${1:name} {\n\t$0\n}", "lock a mutex"),
];

/// Postfix snippets: label, template (`{r}` is the receiver), description.
const POSTFIX: &[(&str, &str, &str)] = &[
    ("if", "if {r} {\n\t$0\n}", "match on the value"),
    ("not", "not {r}", "negate"),
    ("return", "return {r}", "return the value"),
    ("try", "try {r}", "propagate the error"),
    ("await", "await {r}", "wait for the future"),
    ("println", "@println({r})", "print the value"),
    ("discard", "_ = {r}", "discard the value"),
];

impl Server {
    /// A completion for a declaration; with a qualifier (`alias`), the item inserts
    /// `alias.name` and is found by typing the name.
    fn decl_item(
        &self,
        a: &Analysis,
        d: &SymDecl,
        ins: Insert<'_>,
        qualifier: Option<&str>,
    ) -> CompletionItem {
        let full = qualified(qualifier, &d.name);
        let kind = match d.kind {
            DeclKind::Function => CompletionItemKind::FUNCTION,
            DeclKind::Struct => CompletionItemKind::STRUCT,
            DeclKind::Enum => CompletionItemKind::ENUM,
            DeclKind::Type => CompletionItemKind::TYPE_PARAMETER,
            DeclKind::Field => CompletionItemKind::FIELD,
            DeclKind::Variant => CompletionItemKind::ENUM_MEMBER,
            DeclKind::Variable if d.mutable => CompletionItemKind::VARIABLE,
            DeclKind::Variable => CompletionItemKind::CONSTANT,
        };
        let mut item = CompletionItem {
            filter_text: qualifier.map(|_| d.name.clone()),
            insert_text: qualifier.map(|_| full.clone()),
            detail: Some(d.detail.clone()),
            documentation: doc_at(a, d.span),
            sort_text: Some(format!(
                "{}{}",
                match (d.kind, d.scope.is_some(), qualifier.is_some()) {
                    (_, _, true) => 6,
                    (DeclKind::Variable, true, _) => 0,
                    (DeclKind::Variable, false, _) | (DeclKind::Function, _, _) => 1,
                    _ => 2,
                },
                d.name
            )),
            ..item(full.clone(), kind)
        };
        // a struct literal with a placeholder for each field: `P{.x = $1, .y = $2}`
        if d.kind == DeclKind::Struct
            && let StructInsert::Literal(expected) = ins.structs
            && self.snippets
        {
            // its type arguments come from the expected type (`Box<int> b = B`) or are
            // placeholders: `Box<${1:T}>{.value = $2}`
            let tps = &d.type_params;
            let mut slot = tabstops();
            let targs = match expected {
                Some(T::Named {
                    module, name, args, ..
                }) if !args.is_empty()
                    && !tps.is_empty()
                    && full == qualified(module.as_deref(), name) =>
                {
                    format!("<{}>", T::show_list(args))
                }
                _ => generic_args(&tps.iter().map(|t| slot(Some(t))).collect::<Vec<_>>()),
            };
            let fields: Vec<String> = (struct_fields(a, d).into_iter())
                .map(|(n, ..)| format!(".{n} = {}", slot(None)))
                .collect();
            if !fields.is_empty() {
                item.insert_text = Some(format!("{full}{targs}{{{}}}$0", fields.join(", ")));
                item.insert_text_format = Some(InsertTextFormat::SNIPPET);
            }
        }
        if d.kind == DeclKind::Function && ins.call_parens && self.snippets {
            let ps: Vec<&str> = (d.sig.iter().flat_map(|s| &s.params))
                .map(|(_, n)| n.as_str())
                .collect();
            // a generic function takes its type arguments first: `map<${1:I}, ${2:O}>(...)`
            let mut slot = tabstops();
            let targs: Vec<String> = d.type_params.iter().map(|t| slot(Some(t))).collect();
            let args: Vec<String> = ps.iter().map(|p| slot(Some(p))).collect();
            item.insert_text = Some(format!(
                "{full}{}({})$0",
                generic_args(&targs),
                args.join(", ")
            ));
            item.insert_text_format = Some(InsertTextFormat::SNIPPET);
            item.command = (!ps.is_empty()).then(param_hints);
        }
        item
    }

    pub(super) fn completion(&self, p: CompletionParams) -> Option<Vec<CompletionItem>> {
        let pp = p.text_document_position;
        let (path, text) = self.source(&pp.text_document.uri)?;
        let off = pos_to_offset(&text, pp.position);
        let line_start = super::line_start(&text, off);
        let before = &text[line_start..off];

        // paths inside `import { "..." }` and `@embed("...")`
        if let Some(q) = open_string(before) {
            let typed = &before[q + 1..];
            let pre = &text[..line_start + q];
            let in_embed = pre.trim_end().ends_with("@embed(");
            let in_import =
                (pre.rfind("import")).is_some_and(|i| pre.rfind('}').is_none_or(|c| i > c));
            let paths = (in_embed || in_import).then(|| path_items(&path, typed, in_import));
            return Some(paths.unwrap_or_default());
        }

        let analysis = self.analyses.get(&path);
        let fid = analysis.and_then(|a| a.file_id(&path));
        let (toks, _) = crate::lexer::lex_all(&text, 0, 0);
        let slot = self.slot_at(&path, &text, &toks, analysis, fid, off);
        let after = &text[off..];
        // no `()` where a function value is expected (`apply(f|`) or already follows
        let call_parens =
            !after.starts_with('(') && !matches!(&slot, Slot::Value(Some(t)) if tyexpr::is_fn(t));
        let ins = Insert {
            call_parens,
            structs: match &slot {
                Slot::Value(t) if !after.starts_with('{') => StructInsert::Literal(t.as_ref()),
                _ => StructInsert::Name,
            },
        };
        let mut items = Vec::new();

        let word_start = before
            .char_indices()
            .rev()
            .find(|(_, c)| !(c.is_alphanumeric() || *c == '_'))
            .map_or(0, |(i, c)| i + c.len_utf8());
        let prefix_char = before[..word_start].chars().last();

        // `@builtin`
        if prefix_char == Some('@') {
            return Some(self.builtin_items(false, call_parens));
        }

        // after `.`
        if prefix_char == Some('.') {
            let Some(a) = analysis else {
                return Some(vec![]);
            };
            let dot = line_start + word_start - 1;
            if let Some(fields) = struct_literal_fields(a, &text, dot) {
                return Some(fields);
            }
            let head = &text[..dot];
            let Some((chain, start)) = receiver_chain(head) else {
                return Some(vec![]);
            };
            let fid = fid?;
            // postfix snippets for values (not modules or types)
            let is_value = match &chain[0] {
                Seg::Name(n) => {
                    !a.imports.contains_key(n)
                        && visible(a, fid, dot).iter().any(|d| {
                            &d.name == n
                                && matches!(d.kind, DeclKind::Variable | DeclKind::Function)
                        })
                }
                _ => false,
            };
            // a receiver on one line, which some completions move into what they insert
            let receiver = &text[start..dot];
            let recv = (!receiver.contains('\n')).then(|| {
                (
                    receiver,
                    snippet_escape(receiver),
                    super::range(&text, start, off),
                )
            });
            let postfix = match &recv {
                Some(r) if is_value && self.snippets => postfix_items(r),
                _ => vec![],
            };
            if let Some((mut items, ty)) = self.member_items(a, fid, dot, &chain, ins) {
                // functions taking the value as their first argument: `v.f` -> `f(v, ...)`
                if let (Some(ty), Some(r)) = (ty, &recv) {
                    items.extend(self.first_arg_items(a, fid, dot, r, &ty));
                }
                items.extend(postfix);
                return Some(items);
            }
            if !postfix.is_empty() {
                return Some(postfix);
            }
            // `name.` where `name` is a module that is not imported: its public items, adding
            // the import
            if let [Seg::Name(name)] = chain.as_slice()
                && !a.imports.contains_key(name)
                && let Some(ipath) = self.find_modules(&path, name).into_iter().next()
            {
                let dir = path.parent()?;
                let file =
                    crate::modules::import_file(dir, &ipath, || crate::modules::find_root(dir))?;
                let module = self.module_of(&path, &text);
                let edit = super::actions::add_import(&text, &module, &ipath, name);
                let ftext = self.text_of(&file)?;
                let names: BTreeSet<String> = (self.module_of(&file, &ftext).items.iter())
                    .flat_map(ast::Item::public_names)
                    .cloned()
                    .collect();
                let item = |label| CompletionItem {
                    label,
                    detail: Some(format!("import \"{ipath}\"")),
                    additional_text_edits: Some(vec![edit.clone()]),
                    ..Default::default()
                };
                return Some(names.into_iter().map(item).collect());
            }
            return Some(vec![]);
        }

        // names, keywords and types
        if let (Some(a), Some(fid)) = (analysis, fid) {
            for d in visible(a, fid, off) {
                items.push(self.decl_item(a, d, ins, None));
            }
            // imported modules and extern blocks
            let module = self.module_of(&path, &text);
            let externs: Vec<(&str, &str)> = (module.aliases())
                .filter_map(|a| a.external.then_some((a.alias, a.path)))
                .collect();
            let modules = (a.imports.keys()).map(|m| (m.as_str(), "module".to_string()));
            let extern_blocks = (externs.iter()).map(|(m, f)| (*m, format!("extern \"{f}\"")));
            for (alias, detail) in modules.chain(extern_blocks) {
                items.push(CompletionItem {
                    detail: Some(detail),
                    ..item(alias, CompletionItemKind::MODULE)
                });
            }
            // items reached through a qualifier, found by their own name: `c_` offers
            // `libc.c_exit`, `Ratio` offers `rational.Rational`
            for d in &a.index.decls {
                if d.span.file == fid
                    && d.scope.is_none()
                    && let Some(q) = &d.extern_alias
                {
                    items.push(self.decl_item(a, d, ins, Some(q)));
                }
            }
            for (alias, mpath) in &a.imports {
                for d in public_decls(a, mpath) {
                    items.push(self.decl_item(a, d, ins, Some(alias)));
                }
            }
            // modules that are not imported yet: accepting one adds the import
            let taken: HashSet<String> = a
                .imports
                .keys()
                .cloned()
                .chain(externs.iter().map(|(n, _)| n.to_string()))
                .chain(visible(a, fid, off).into_iter().map(|d| d.name.clone()))
                .collect();
            let mut offered = HashSet::new();
            for (name, ipath) in self.importable_modules(&path).iter() {
                if taken.contains(name) || !offered.insert(name.clone()) {
                    continue;
                }
                let edit = super::actions::add_import(&text, &module, ipath, name);
                items.push(CompletionItem {
                    detail: Some(format!("import \"{ipath}\"")),
                    sort_text: Some(format!("5{name}")),
                    additional_text_edits: Some(vec![edit]),
                    ..item(name, CompletionItemKind::MODULE)
                });
            }
        }
        // builtins, found without typing `@`
        items.extend(self.builtin_items(true, call_parens));
        // a function literal for an argument that takes a function
        if self.snippets {
            items.extend(self.fn_literal_items(&path, &text, &toks, off));
        }
        items.extend(KEYWORDS.iter().map(|k| {
            let kind = match *k {
                "true" | "false" | "none" => CompletionItemKind::CONSTANT,
                _ => CompletionItemKind::KEYWORD,
            };
            CompletionItem {
                sort_text: Some(format!("3{k}")),
                ..item(*k, kind)
            }
        }));
        items.extend(
            (crate::types::BUILTIN_TYPES.iter()).map(|(t, _)| CompletionItem {
                detail: Some("builtin type".into()),
                sort_text: Some(format!("2{t}")),
                ..item(*t, CompletionItemKind::KEYWORD)
            }),
        );
        // keyword snippets only at the start of a statement
        if self.snippets && before[..word_start].trim().is_empty() {
            for (label, body, desc) in SNIPPETS {
                items.push(CompletionItem {
                    detail: Some(desc.to_string()),
                    insert_text: Some(body.to_string()),
                    insert_text_format: Some(InsertTextFormat::SNIPPET),
                    sort_text: Some(format!("4{label}")),
                    ..item(*label, CompletionItemKind::SNIPPET)
                });
            }
        }
        Some(items)
    }

    /// What the expression being typed at `off` is: a value (with the type it is expected to
    /// have, when known) or something else (a statement, a type, a field name, ...). Values are
    /// call arguments (`apply(f|`), declarations' and assignments' values (`(fn() int) g = f|`,
    /// `p.cb = f|`), struct literal fields (`S{.cb = f|`), returned values (`return f|`) and
    /// array elements.
    fn slot_at(
        &self,
        path: &Path,
        text: &str,
        all_toks: &[Token],
        a: Option<&Analysis>,
        fid: Option<u32>,
        off: usize,
    ) -> Slot {
        let b = text.as_bytes();
        // the start of the expression: the word, a qualifier (`util.f`) and a builtin's `@`
        let mut s = off;
        while s > 0 && is_ident_byte(b[s - 1]) {
            s -= 1;
        }
        while s > 1 && b[s - 1] == b'.' && is_ident_byte(b[s - 2]) {
            s -= 1;
            while s > 0 && is_ident_byte(b[s - 1]) {
                s -= 1;
            }
        }
        if s > 0 && b[s - 1] == b'@' {
            s -= 1;
        }
        let toks: Vec<&Token> = all_toks
            .iter()
            .take_while(|t| (t.span.end as usize) <= s)
            .collect();
        match toks.last().map(|t| &t.tok) {
            // a call's argument, not a parameter of a declaration (`fn f(int a, |`)
            Some(Tok::LParen | Tok::Comma | Tok::LBracket) => {
                let Some((open, commas)) = unclosed(&toks) else {
                    return Slot::Other;
                };
                let open_off = toks[open].span.start as usize;
                if toks[open].tok == Tok::LBracket {
                    return match open.checked_sub(1).map(|i| &toks[i].tok) {
                        // a map type: `[str]int m`
                        None | Some(Tok::Newline | Tok::LBrace | Tok::RBrace) => Slot::Other,
                        // an index or key: `xs[`
                        Some(Tok::Ident(k)) if k != "return" => Slot::Value(None),
                        Some(Tok::RParen | Tok::RBracket) => Slot::Value(None),
                        // an array element: of the array's element type
                        _ => match self.slot_at(path, text, all_toks, a, fid, open_off) {
                            Slot::Value(t) => {
                                Slot::Value(t.as_ref().and_then(tyexpr::elem).cloned())
                            }
                            Slot::Other => Slot::Other,
                        },
                    };
                }
                if toks[open].tok != Tok::LParen || in_fn_header(&toks) {
                    return Slot::Other;
                }
                if let Some(c) = self.call_at_tokens(path, text, all_toks, s) {
                    return Slot::Value(arg_ty(a.zip(fid), text, &toks, open, &c));
                }
                // a tuple's element or a parenthesized value: where the `(` is
                match self.slot_at(path, text, all_toks, a, fid, open_off) {
                    Slot::Value(Some(T::Tuple(elems, _))) => {
                        Slot::Value(elems.get(commas).cloned())
                    }
                    Slot::Value(t) if commas == 0 => Slot::Value(t),
                    Slot::Value(_) => Slot::Value(None),
                    Slot::Other => Slot::Other,
                }
            }
            // a declaration's, assignment's or struct literal field's value
            Some(Tok::Assign) => {
                let eq = toks.len() - 1;
                // back to the start of the left-hand side
                let mut depth = 0;
                let i = (toks[..eq].iter()).rposition(|t| {
                    match t.tok {
                        Tok::RParen | Tok::RBracket => depth += 1,
                        Tok::LParen | Tok::LBracket if depth > 0 => depth -= 1,
                        Tok::Newline
                        | Tok::LBrace
                        | Tok::RBrace
                        | Tok::LParen
                        | Tok::LBracket
                        | Tok::Comma => return depth == 0,
                        _ => {}
                    }
                    false
                });
                let i = i.map_or(0, |j| j + 1);
                if i == eq {
                    return Slot::Other;
                }
                let lstart = toks[i].span.start as usize;
                let lhs = text[lstart..toks[eq].span.start as usize].trim();
                let lhs = ["pub ", "mut "]
                    .iter()
                    .fold(lhs, |l, p| l.strip_prefix(p).unwrap_or(l).trim_start());
                // `Type name = `
                if let Some((ty, name)) = lhs.rsplit_once(' ')
                    && name.bytes().all(is_ident_byte)
                {
                    return Slot::Value(crate::parser::parse_type_text(ty));
                }
                let (Some(a), Some(fid)) = (a, fid) else {
                    return Slot::Value(None);
                };
                // `S{.field = `
                if let Some(field) = lhs.strip_prefix('.') {
                    let ty = literal_struct(a, text, lstart).and_then(|(d, _)| {
                        let fields = struct_fields(a, d);
                        fields.into_iter().find(|(n, ..)| n == field)?.1
                    });
                    return Slot::Value(ty);
                }
                // `name = `, `p.field = `, `ps[0].field = `
                Slot::Value(
                    receiver_chain(lhs)
                        .filter(|(_, start)| *start == 0)
                        .and_then(|(chain, _)| chain_ty(a, fid, s, &chain))
                        .map(|t| a.types.to_type_expr(t)),
                )
            }
            // the enclosing function's return value
            Some(Tok::Ident(k)) if k == "return" => Slot::Value(enclosing_fn_return(text, &toks)),
            _ => Slot::Other,
        }
    }

    /// Members after a receiver chain: module members, enum variants or the members of the
    /// receiver's type.
    fn member_items(
        &self,
        a: &Analysis,
        fid: u32,
        off: usize,
        chain: &[Seg],
        ins: Insert<'_>,
    ) -> Option<(Vec<CompletionItem>, Option<T>)> {
        let Seg::Name(first) = &chain[0] else {
            return None;
        };
        let mut rest = &chain[1..];
        let ty: TyId;
        // the functions of an extern block
        let externs: Vec<&SymDecl> = a
            .index
            .decls
            .iter()
            .filter(|d| d.span.file == fid && d.extern_alias.as_ref() == Some(first))
            .collect();
        if !externs.is_empty() {
            let Some(Seg::Name(n)) = rest.first() else {
                return Some((
                    externs
                        .into_iter()
                        .map(|d| self.decl_item(a, d, ins, None))
                        .collect(),
                    None,
                ));
            };
            let d = externs.into_iter().find(|d| &d.name == n)?;
            if rest.get(1) != Some(&Seg::Call) {
                return None;
            }
            ty = d.ty?;
            rest = &rest[2..];
        } else if let Some(mpath) = a.imports.get(first) {
            let mfid = a.file_id(mpath)?;
            if rest.is_empty() {
                let items = public_decls(a, mpath)
                    .into_iter()
                    .map(|d| self.decl_item(a, d, ins, None))
                    .collect();
                return Some((items, None));
            }
            let Seg::Name(n) = &rest[0] else { return None };
            let d = a
                .index
                .decls
                .iter()
                .find(|d| d.span.file == mfid && d.scope.is_none() && &d.name == n)?;
            if matches!(d.kind, DeclKind::Enum) && rest.len() == 1 {
                return Some((self.variant_items(a, d), None));
            }
            ty = d.ty?;
            rest = &rest[1..];
            if d.kind == DeclKind::Function {
                // the decl's type is its return type: skip the call
                if rest.first() == Some(&Seg::Call) {
                    rest = &rest[1..];
                } else {
                    return None;
                }
            }
        } else {
            let d = visible(a, fid, off)
                .into_iter()
                .find(|d| &d.name == first)?;
            match d.kind {
                DeclKind::Enum if rest.is_empty() => {
                    return Some((self.variant_items(a, d), None));
                }
                DeclKind::Function => {
                    if rest.first() != Some(&Seg::Call) {
                        return None;
                    }
                    rest = &rest[1..];
                }
                _ => {}
            }
            ty = d.ty?;
        }
        let ty = follow(a, ty, rest)?;
        let fields = (a.members(ty).into_iter())
            .map(|m| CompletionItem {
                sort_text: Some(format!("0{}", m.name)),
                detail: Some(m.detail),
                documentation: m.def.and_then(|def| doc_at(a, def)),
                ..item(m.name, CompletionItemKind::FIELD)
            })
            .collect();
        Some((fields, Some(a.types.to_type_expr(ty))))
    }

    /// Functions whose first parameter accepts a value of type `ty`, offered after `receiver.`
    /// and inserted as a call with the receiver as the first argument: `v.add` -> `add(v, ...)`.
    /// Covers functions in scope, public functions of imported modules and extern functions;
    /// a generic function's type arguments are inferred from the receiver where possible.
    fn first_arg_items(
        &self,
        a: &Analysis,
        fid: u32,
        dot: usize,
        (receiver, escaped, range): &Receiver,
        ty: &T,
    ) -> Vec<CompletionItem> {
        // (declaration, qualifier)
        let mut cands: Vec<(&SymDecl, Option<String>)> = visible(a, fid, dot)
            .into_iter()
            .filter(|d| d.kind == DeclKind::Function)
            .map(|d| (d, None))
            .collect();
        cands.extend(
            (a.index.decls.iter())
                .filter(|d| d.span.file == fid && d.extern_alias.is_some())
                .map(|d| (d, d.extern_alias.clone())),
        );
        let mut aliases: Vec<(&String, &std::path::PathBuf)> = a.imports.iter().collect();
        aliases.sort();
        for (alias, mpath) in aliases {
            cands.extend(
                (public_decls(a, mpath).into_iter())
                    .filter(|d| d.kind == DeclKind::Function)
                    .map(|d| (d, Some(alias.clone()))),
            );
        }
        let mut out = Vec::new();
        for (d, qual) in cands {
            let Some(ps @ [(Some(first), _), ..]) = d.sig.as_ref().map(|s| s.params.as_slice())
            else {
                continue;
            };
            let tps = &d.type_params;
            let Some(binds) = tyexpr::accepts(first, ty, tps) else {
                continue;
            };
            let full = qualified(qual.as_deref(), &d.name);
            let mut slot = tabstops();
            let targs: Vec<String> = tps
                .iter()
                .map(|t| binds.get(t).map_or_else(|| slot(Some(t)), T::show))
                .collect();
            let mut args = vec![escaped.clone()];
            args.extend(ps[1..].iter().map(|(_, n)| slot(Some(n))));
            let (new_text, format) = if self.snippets {
                (
                    format!("{full}{}({})$0", generic_args(&targs), args.join(", ")),
                    InsertTextFormat::SNIPPET,
                )
            } else {
                let plain: Vec<String> = tps
                    .iter()
                    .map(|t| binds.get(t).map_or_else(|| t.clone(), T::show))
                    .collect();
                (
                    format!("{full}{}({receiver})", generic_args(&plain)),
                    InsertTextFormat::PLAIN_TEXT,
                )
            };
            out.push(CompletionItem {
                detail: Some(d.detail.clone()),
                documentation: doc_at(a, d.span),
                filter_text: Some(format!("{receiver}.{}", d.name)),
                sort_text: Some(format!("5{}", d.name)),
                insert_text_format: Some(format),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(*range, new_text))),
                command: (ps.len() > 1 && self.snippets).then(param_hints),
                ..item(full, CompletionItemKind::FUNCTION)
            });
        }
        out
    }

    /// The builtins, as completions after a typed `@`, or inserting the `@` when `at`.
    fn builtin_items(&self, at: bool, call_parens: bool) -> Vec<CompletionItem> {
        let snippet = self.snippets && call_parens;
        let prefix = if at { "@" } else { "" };
        (BUILTINS.iter())
            .map(|b| {
                let label = format!("{prefix}{}", b.name);
                let has_args = !b.params.is_empty();
                CompletionItem {
                    detail: Some(b.label()),
                    documentation: Some(Documentation::String(b.doc.to_string())),
                    filter_text: at.then(|| b.name.to_string()),
                    insert_text: if snippet {
                        Some(format!("{label}{}", call_snippet(has_args)))
                    } else {
                        at.then(|| label.clone())
                    },
                    insert_text_format: snippet.then_some(InsertTextFormat::SNIPPET),
                    command: (snippet && has_args).then(param_hints),
                    sort_text: at.then(|| format!("7{}", b.name)),
                    ..item(label, CompletionItemKind::FUNCTION)
                }
            })
            .collect()
    }

    fn variant_items(&self, a: &Analysis, d: &SymDecl) -> Vec<CompletionItem> {
        let spans = d.ty.and_then(|t| a.index.variant_spans.get(&t));
        let arity = a.variants(d);
        (d.members.iter().enumerate())
            .map(|(i, (m, detail))| {
                let span = spans.and_then(|s| s.get(i)).copied();
                let payload = arity.get(i).is_some_and(|(_, n)| *n > 0);
                let mut it = CompletionItem {
                    detail: Some(detail.clone()),
                    documentation: span.and_then(|s| doc_at(a, s)),
                    ..item(m, CompletionItemKind::ENUM_MEMBER)
                };
                if payload && self.snippets {
                    it.insert_text = Some(format!("{m}($1)$0"));
                    it.insert_text_format = Some(InsertTextFormat::SNIPPET);
                }
                it
            })
            .collect()
    }
}

/// Public top-level declarations of an imported module, one per name.
fn public_decls<'a>(a: &'a Analysis, mpath: &Path) -> Vec<&'a SymDecl> {
    let Some(mfid) = a.file_id(mpath) else {
        return vec![];
    };
    let Some(facts) = a.index.modules.iter().find(|m| m.file == mfid) else {
        return vec![];
    };
    let mut seen = HashSet::new();
    a.index
        .decls
        .iter()
        .filter(|d| {
            d.span.file == mfid
                && d.scope.is_none()
                && d.extern_alias.is_none()
                && !matches!(d.kind, DeclKind::Field | DeclKind::Variant)
                && facts.public.contains(&d.name)
                && seen.insert(d.name.clone())
        })
        .collect()
}

/// A completion with just a label and a kind, for the others to build on.
fn item(label: impl Into<String>, kind: CompletionItemKind) -> CompletionItem {
    CompletionItem {
        label: label.into(),
        kind: Some(kind),
        ..Default::default()
    }
}

/// `<A, B>`, or nothing without generic arguments.
fn generic_args(args: &[String]) -> String {
    if args.is_empty() {
        String::new()
    } else {
        format!("<{}>", args.join(", "))
    }
}

/// How struct names are inserted where the completion is.
#[derive(Clone, Copy)]
enum StructInsert<'a> {
    /// just the struct name
    Name,
    /// a literal (`S{.x = ...}`), with the type expected there when known
    Literal(Option<&'a T>),
}

/// How names are inserted where the completion is.
#[derive(Clone, Copy)]
struct Insert<'a> {
    /// functions as calls: `f(...)`
    call_parens: bool,
    structs: StructInsert<'a>,
}

/// Where the expression being completed goes.
#[derive(Debug)]
enum Slot {
    /// a value, with its expected type when known
    Value(Option<T>),
    /// a statement, a type, a field name, ...
    Other,
}

/// The parentheses of a call snippet: the cursor goes inside them when the function takes
/// arguments, after them otherwise.
fn call_snippet(has_args: bool) -> &'static str {
    if has_args { "($0)" } else { "()$0" }
}

fn param_hints() -> Command {
    Command::new(
        "Trigger parameter hints".into(),
        "editor.action.triggerParameterHints".into(),
        None,
    )
}

/// `s` as literal snippet text.
fn snippet_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('$', "\\$")
        .replace('}', "\\}")
}

/// The receiver of a completion after `.`, that as snippet text, and the range of the receiver,
/// the dot and what is typed after it.
type Receiver<'t> = (&'t str, String, Range);

/// Postfix completions replacing `receiver.` with a snippet around the receiver (`x.if`).
fn postfix_items((receiver, escaped, range): &Receiver) -> Vec<CompletionItem> {
    POSTFIX
        .iter()
        .map(|(label, tmpl, desc)| CompletionItem {
            detail: Some(
                tmpl.replace("{r}", receiver)
                    .replace('\t', "  ")
                    .replace("$0", ""),
            ),
            documentation: Some(Documentation::String(format!("postfix: {desc}"))),
            filter_text: Some(format!("{receiver}.{label}")),
            sort_text: Some(format!("9{label}")),
            insert_text_format: Some(InsertTextFormat::SNIPPET),
            text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(
                *range,
                tmpl.replace("{r}", escaped),
            ))),
            ..item(*label, CompletionItemKind::SNIPPET)
        })
        .collect()
}

/// Completions for a path being typed in an import (modules, without `.nc`) or `@embed` (files).
fn path_items(file: &Path, typed: &str, modules: bool) -> Vec<CompletionItem> {
    let dir = file.parent().unwrap_or(Path::new("."));
    let mut system = Vec::new();
    let (base, shown) = if let Some(base) = super::nav::relative_base(dir, typed) {
        base
    } else if typed.starts_with(".../") {
        // outside a project
        return vec![];
    } else if modules && crate::modules::is_system_import(typed) {
        match crate::modules::nc_home() {
            Some(h) => (h, typed),
            None => return vec![],
        }
    } else if modules {
        // nothing typed past the first segment yet: offer the system libraries too
        if !typed.contains('/')
            && let Some(home) = crate::modules::nc_home()
        {
            system = crate::modules::SYSTEM_LIBS
                .iter()
                .filter(|lib| home.join(lib).is_dir())
                .map(|lib| item(format!("{lib}/"), CompletionItemKind::FOLDER))
                .collect();
        }
        match crate::modules::find_root(dir) {
            Some(r) => (r.join(".nc").join("deps"), typed),
            None => return system,
        }
    } else {
        return vec![];
    };
    // the directory part already typed
    let sub = match shown.rfind('/') {
        Some(i) => &shown[..=i],
        None => "",
    };
    let Ok(rd) = std::fs::read_dir(base.join(sub)) else {
        return system;
    };
    let mut out = system;
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        // the file being edited is not a module to import
        let is_self = || {
            file.file_name()
                .is_some_and(|f| f.to_string_lossy() == name)
        };
        let it = if name.starts_with('.') {
            continue;
        } else if e.file_type().is_ok_and(|t| t.is_dir()) {
            let label = format!("{name}/");
            if out.iter().any(|o| o.label == label) {
                continue;
            }
            item(label, CompletionItemKind::FOLDER)
        } else if !modules {
            item(name, CompletionItemKind::FILE)
        } else if let Some(stem) = name.strip_suffix(".nc")
            && !(is_self() && base.join(sub) == dir)
        {
            item(stem, CompletionItemKind::MODULE)
        } else {
            continue;
        };
        out.push(it);
    }
    out.sort_by(|a, b| a.label.cmp(&b.label));
    out
}
