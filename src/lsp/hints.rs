//! Inlay hints and semantic tokens.

use std::collections::{HashMap, HashSet};

use lsp_types::*;

use super::{Lines, Server, pos_to_offset};
use crate::ast;
use crate::check::index::{DeclKind, HintKind};
use crate::lexer::{StrPart, Tok};

/// Blocks at least this many lines long get a hint after their closing brace.
const CLOSING_HINT_LINES: u32 = 25;

const TOKEN_TYPES: &[SemanticTokenType] = &[
    SemanticTokenType::NAMESPACE,
    SemanticTokenType::TYPE,
    SemanticTokenType::STRUCT,
    SemanticTokenType::ENUM,
    SemanticTokenType::ENUM_MEMBER,
    SemanticTokenType::FUNCTION,
    SemanticTokenType::PARAMETER,
    SemanticTokenType::VARIABLE,
    SemanticTokenType::PROPERTY,
    SemanticTokenType::KEYWORD,
    SemanticTokenType::COMMENT,
    SemanticTokenType::STRING,
    SemanticTokenType::NUMBER,
    // not in the LSP's predefined set; rust-analyzer uses the same name
    SemanticTokenType::new("boolean"),
    SemanticTokenType::OPERATOR,
    SemanticTokenType::TYPE_PARAMETER,
    SemanticTokenType::new("label"),
    SemanticTokenType::new("escapeSequence"),
    SemanticTokenType::new("punctuation"),
];

const NAMESPACE: u32 = 0;
const TYPE: u32 = 1;
const STRUCT: u32 = 2;
const ENUM: u32 = 3;
const ENUM_MEMBER: u32 = 4;
const FUNCTION: u32 = 5;
const PARAMETER: u32 = 6;
const VARIABLE: u32 = 7;
const PROPERTY: u32 = 8;
const KEYWORD: u32 = 9;
const COMMENT: u32 = 10;
const STRING: u32 = 11;
const NUMBER: u32 = 12;
const BOOLEAN: u32 = 13;
const OPERATOR: u32 = 14;
const TYPE_PARAMETER: u32 = 15;
const LABEL: u32 = 16;
const ESCAPE_SEQUENCE: u32 = 17;
const PUNCTUATION: u32 = 18;

const MODIFIERS: &[&str] = &[
    "declaration",
    "readonly",
    "defaultLibrary",
    "documentation",
    "mutable",
];
const M_DECLARATION: u32 = 1;
const M_READONLY: u32 = 2;
const M_DEFAULT_LIBRARY: u32 = 4;
const M_DOCUMENTATION: u32 = 8;
const M_MUTABLE: u32 = 16;

pub fn legend() -> SemanticTokensLegend {
    SemanticTokensLegend {
        token_types: TOKEN_TYPES.to_vec(),
        token_modifiers: MODIFIERS
            .iter()
            .map(|m| SemanticTokenModifier::new(m))
            .collect(),
    }
}

impl Server {
    pub(super) fn inlay_hints(&self, p: InlayHintParams) -> Option<Vec<InlayHint>> {
        let (a, fid, text) = self.fresh(&p.text_document.uri)?;
        let path = super::uri_to_path(&p.text_document.uri)?;
        let (rs, re) = (
            pos_to_offset(text, p.range.start) as u32,
            pos_to_offset(text, p.range.end) as u32,
        );
        // generic function bodies are checked once per instantiation: a hint whose label
        // differs between instantiations would be misleading, so it is left out
        let lines = Lines::new(text);
        let mut labels: HashMap<(u32, HintKind), HashSet<&str>> = HashMap::new();
        for h in &a.index.hints {
            if h.at.file == fid && rs <= h.at.start && h.at.start <= re {
                labels
                    .entry((h.at.start, h.kind))
                    .or_default()
                    .insert(&h.label);
            }
        }
        let mut out: Vec<InlayHint> = labels
            .into_iter()
            .filter(|(_, ls)| ls.len() == 1)
            .map(|((at, kind), ls)| {
                let label = ls.into_iter().next().unwrap().trim_end().to_string();
                let kind = match kind {
                    HintKind::Type => InlayHintKind::TYPE,
                    HintKind::Param => InlayHintKind::PARAMETER,
                };
                hint(lines.pos(at as usize), label, Some(kind))
            })
            .collect();
        // `} // fn name` after long blocks
        let module = self.module_of(&path, text);
        let mut closing = |label: String, body: crate::diag::Span| {
            let (s, e) = (body.start as usize, body.end as usize);
            if e == 0 || e > text.len() || !text[..e].ends_with('}') {
                return;
            }
            let end = lines.pos(e);
            if end.line - lines.pos(s).line >= CLOSING_HINT_LINES
                && rs as usize <= e
                && e <= re as usize
            {
                out.push(hint(end, label, None));
            }
        };
        for it in &module.items {
            match it {
                ast::Item::Fn(f) => closing(format!("fn {}", f.sig.name), f.body.span),
                ast::Item::Struct(s) => closing(format!("struct {}", s.name), s.span),
                ast::Item::Enum(e) => closing(format!("enum {}", e.name), e.span),
                ast::Item::Test(t) => closing(format!("test \"{}\"", t.name), t.body.span),
                _ => {}
            }
        }
        out.sort_by_key(|h| h.position);
        Some(out)
    }

    pub(super) fn semantic_tokens(
        &self,
        uri: &Uri,
        range: Option<Range>,
    ) -> Option<SemanticTokensResult> {
        let (path, text) = self.source(uri)?;
        let module = self.module_of(&path, &text);
        let aliases: HashSet<&str> = module.aliases().map(|m| m.alias).collect();
        let ast_info = AstTokens::collect(&module, &text);

        // identifiers resolved by the last analysis (only usable when it saw this text)
        let mut resolved: HashMap<u32, (u32, u32)> = HashMap::new();
        if let Some((a, fid, _)) = self.fresh(uri) {
            for r in &a.index.refs {
                if r.span.file != fid {
                    continue;
                }
                let Some(def) = r.def else { continue };
                let ns = r.name_span;
                let entry = if let Some(d) = a.decl(def) {
                    if text.get(ns.start as usize..ns.end as usize) != Some(d.name.as_str()) {
                        continue;
                    }
                    let ty = match d.kind {
                        DeclKind::Variable if d.param => PARAMETER,
                        DeclKind::Variable => VARIABLE,
                        DeclKind::Function => FUNCTION,
                        DeclKind::Struct => STRUCT,
                        DeclKind::Enum => ENUM,
                        DeclKind::Type => TYPE,
                        DeclKind::Field => PROPERTY,
                        DeclKind::Variant => ENUM_MEMBER,
                    };
                    let mut mods = 0;
                    if d.kind == DeclKind::Variable {
                        mods |= if d.mutable { M_MUTABLE } else { M_READONLY };
                    }
                    if r.span == def {
                        mods |= M_DECLARATION;
                    }
                    (ty, mods)
                } else if def.file == fid
                    && let Some(&(ty, mut mods)) = ast_info.generic_defs.get(&def.start)
                {
                    if r.span == def {
                        mods |= M_DECLARATION;
                    }
                    (ty, mods)
                } else {
                    continue;
                };
                // the smallest reference wins (a field inside a larger expression)
                resolved.entry(ns.start).or_insert(entry);
            }
        }
        let mut toks: Vec<(usize, usize, u32, u32)> = Vec::new();
        let (lexed, _, comments) = crate::lexer::lex_with_comments(&text, 0, 0);
        classify(&text, &lexed, &resolved, &ast_info.toks, &aliases, &mut toks);
        for (s, e) in comments {
            let mods = if text[s..e].starts_with("///") {
                M_DOCUMENTATION
            } else {
                0
            };
            toks.push((s, e, COMMENT, mods));
        }
        toks.sort_by_key(|t| (t.0, t.1));
        let (rs, re) = match range {
            Some(r) => (pos_to_offset(&text, r.start), pos_to_offset(&text, r.end)),
            None => (0, text.len()),
        };
        let mut data = Vec::new();
        let lines = Lines::new(&text);
        let (mut pl, mut pc) = (0u32, 0u32);
        let mut prev_end = 0usize;
        for (s, e, ty, mods) in toks {
            if s < prev_end || s >= e {
                continue;
            }
            prev_end = e;
            if e < rs || s > re {
                continue;
            }
            // tokens may not span lines
            let mut start = s;
            for piece in text[s..e].split_inclusive('\n') {
                let len = piece
                    .trim_end_matches(['\r', '\n'])
                    .encode_utf16()
                    .count() as u32;
                let pos = lines.pos(start);
                start += piece.len();
                if len == 0 {
                    continue;
                }
                let dl = pos.line - pl;
                let dc = pos.character - if dl == 0 { pc } else { 0 };
                data.push(SemanticToken {
                    delta_line: dl,
                    delta_start: dc,
                    length: len,
                    token_type: ty,
                    token_modifiers_bitset: mods,
                });
                pl = pos.line;
                pc = pos.character;
            }
        }
        Some(SemanticTokensResult::Tokens(SemanticTokens {
            result_id: None,
            data,
        }))
    }
}

/// An inlay hint: of a kind before what it is about, of none after a closing brace.
fn hint(position: Position, label: String, kind: Option<InlayHintKind>) -> InlayHint {
    InlayHint {
        position,
        label: InlayHintLabel::String(label),
        padding_left: kind.is_none().then_some(true),
        padding_right: kind.is_some().then_some(true),
        kind,
        text_edits: None,
        tooltip: None,
        data: None,
    }
}

/// AST-derived token classifications: generic parameters, loop labels, built-in `.len`,
/// and syntactic fallbacks when typechecking has not resolved an identifier.
struct AstTokens<'a> {
    text: &'a str,
    toks: HashMap<u32, (u32, u32)>,
    /// Generic parameter definition start -> reference (token_type, modifiers).
    generic_defs: HashMap<u32, (u32, u32)>,
    type_params: Vec<HashSet<&'a str>>,
    const_params: Vec<HashSet<&'a str>>,
}

impl<'a> AstTokens<'a> {
    fn collect(module: &'a ast::Module, text: &'a str) -> Self {
        let mut this = Self {
            text,
            toks: HashMap::new(),
            generic_defs: HashMap::new(),
            type_params: Vec::new(),
            const_params: Vec::new(),
        };
        for item in &module.items {
            this.item(item);
        }
        this
    }

    fn set(&mut self, offset: u32, ty: u32, mods: u32) {
        self.toks.entry(offset).or_insert((ty, mods));
    }

    fn is_type_param(&self, name: &str) -> bool {
        self.type_params.iter().any(|s| s.contains(name))
    }

    fn is_const_param(&self, name: &str) -> bool {
        self.const_params.iter().any(|s| s.contains(name))
    }

    fn push_generics(&mut self, params: &'a [ast::GenericParam]) {
        let mut tps = HashSet::new();
        let mut cps = HashSet::new();
        for p in params {
            if p.konst.is_some() {
                cps.insert(p.name.as_str());
                self.set(p.span.start, VARIABLE, M_DECLARATION | M_READONLY);
                self.generic_defs
                    .insert(p.span.start, (VARIABLE, M_READONLY));
            } else {
                tps.insert(p.name.as_str());
                self.set(p.span.start, TYPE_PARAMETER, M_DECLARATION);
                self.generic_defs
                    .insert(p.span.start, (TYPE_PARAMETER, 0));
            }
        }
        self.type_params.push(tps);
        self.const_params.push(cps);
    }

    fn pop_generics(&mut self) {
        self.type_params.pop();
        self.const_params.pop();
    }

    fn label_before(&mut self, stmt_start: u32, label: &str) {
        let before = self.text.get(..stmt_start as usize).unwrap_or("");
        let before = before.trim_end();
        let Some(before) = before.strip_suffix(':') else {
            return;
        };
        let before = before.trim_end();
        if let Some(prefix) = before.strip_suffix(label) {
            self.set(prefix.len() as u32, LABEL, M_DECLARATION);
        }
    }

    fn name_at_end(&mut self, span: crate::diag::Span, name: &str, ty: u32, mods: u32) {
        let end = span.end as usize;
        if let Some(start) = end.checked_sub(name.len())
            && self.text.get(start..end) == Some(name)
        {
            self.set(start as u32, ty, mods);
        }
    }

    fn item(&mut self, item: &'a ast::Item) {
        match item {
            ast::Item::Import(im) => {
                self.set(im.alias_span.start, NAMESPACE, M_DECLARATION);
            }
            ast::Item::Extern(ex) => {
                self.set(ex.alias_span.start, NAMESPACE, M_DECLARATION);
                for f in &ex.fns {
                    self.fn_sig(&f.sig);
                }
            }
            ast::Item::Struct(s) => {
                self.set(s.name_span.start, STRUCT, M_DECLARATION);
                self.push_generics(&s.type_params);
                for f in &s.fields {
                    self.ty(&f.ty);
                    if !f.name.is_empty() && f.name != "_" {
                        self.set(f.span.start, PROPERTY, M_DECLARATION);
                    }
                }
                self.pop_generics();
            }
            ast::Item::Enum(e) => {
                self.set(e.name_span.start, ENUM, M_DECLARATION);
                self.push_generics(&e.type_params);
                for v in &e.variants {
                    self.set(v.span.start, ENUM_MEMBER, M_DECLARATION);
                    for pt in &v.payload {
                        self.ty(pt);
                    }
                }
                self.pop_generics();
            }
            ast::Item::Type(t) => {
                self.set(t.name_span.start, TYPE, M_DECLARATION);
                self.ty(&t.ty);
            }
            ast::Item::Fn(f) => self.fn_decl(f),
            ast::Item::Test(t) => self.block(&t.body),
            ast::Item::Stmt(s) => self.stmt(s),
        }
    }

    fn fn_sig(&mut self, sig: &'a ast::FnSig) {
        if !sig.name.is_empty() {
            self.set(sig.span.start, FUNCTION, M_DECLARATION);
        }
        for p in &sig.params {
            self.ty(&p.ty);
            if !p.name.is_empty() && p.name != "_" {
                self.set(p.span.start, PARAMETER, M_DECLARATION | M_READONLY);
            }
        }
        if let Some(r) = &sig.ret {
            self.ty(r);
        }
    }

    fn fn_decl(&mut self, f: &'a ast::FnDecl) {
        self.push_generics(&f.sig.type_params);
        self.fn_sig(&f.sig);
        self.block(&f.body);
        self.pop_generics();
    }

    fn block(&mut self, b: &'a ast::Block) {
        for s in &b.stmts {
            self.stmt(s);
        }
    }

    fn stmt(&mut self, s: &'a ast::Stmt) {
        use ast::StmtKind as S;
        match &s.kind {
            S::VarDecl {
                mutable,
                targets,
                value,
                ..
            } => {
                let mods = M_DECLARATION | if *mutable { M_MUTABLE } else { M_READONLY };
                for t in targets {
                    self.ty(&t.ty);
                    if t.name != "_" {
                        self.set(t.name_span.start, VARIABLE, mods);
                    }
                }
                self.expr(value);
            }
            S::FnVar {
                name_span, value, ..
            } => {
                self.set(name_span.start, FUNCTION, M_DECLARATION);
                self.expr(value);
            }
            S::Assign { target, value } => {
                self.expr(target);
                self.expr(value);
            }
            S::Discard(e) | S::Expr(e) | S::Throw(e) | S::Assert(e) => self.expr(e),
            S::Return(e) => {
                if let Some(e) = e {
                    self.expr(e);
                }
            }
            S::Break { label, value } => {
                if let Some(l) = label {
                    self.name_at_end(s.span, l, LABEL, 0);
                }
                if let Some(e) = value {
                    self.expr(e);
                }
            }
            S::Continue(label) => {
                if let Some(l) = label {
                    self.name_at_end(s.span, l, LABEL, 0);
                }
            }
            S::While { label, cond, body } => {
                if let Some(l) = label {
                    self.label_before(s.span.start, l);
                }
                self.expr(cond);
                self.block(body);
            }
            S::For {
                label,
                var,
                var_span,
                iter,
                body,
            } => {
                if let Some(l) = label {
                    self.label_before(s.span.start, l);
                }
                if var != "_" {
                    self.set(var_span.start, VARIABLE, M_DECLARATION | M_READONLY);
                }
                self.expr(iter);
                self.block(body);
            }
            S::Lock { label, body, .. } => {
                if let Some(l) = label {
                    self.label_before(s.span.start, l);
                }
                self.block(body);
            }
            S::Block(b) => self.block(b),
            S::Fn(f) => self.fn_decl(f),
        }
    }

    fn expr(&mut self, e: &'a ast::Expr) {
        use ast::ExprKind as E;
        match &e.kind {
            E::Ident(name) => {
                if self.is_const_param(name) {
                    self.set(e.span.start, VARIABLE, M_READONLY);
                }
            }
            E::Unary(_, x) | E::Try(x) | E::Async(x) | E::Await(x) => self.expr(x),
            E::Binary(_, a, b) | E::Index(a, b) => {
                self.expr(a);
                self.expr(b);
            }
            E::Slice(base, lo, hi) => {
                self.expr(base);
                self.expr(lo);
                self.expr(hi);
            }
            E::Field(base, name) => {
                self.expr(base);
                let mods = if name == "len" { M_DEFAULT_LIBRARY } else { 0 };
                self.name_at_end(e.span, name, PROPERTY, mods);
            }
            E::Call(callee, args) => {
                let target = match &callee.kind {
                    E::Generic(inner, _) => inner.as_ref(),
                    _ => callee.as_ref(),
                };
                match &target.kind {
                    E::Ident(_) => self.set(target.span.start, FUNCTION, 0),
                    E::Field(_, name) => self.name_at_end(target.span, name, FUNCTION, 0),
                    _ => {}
                }
                self.expr(callee);
                for a in args {
                    self.expr(a);
                }
            }
            E::Generic(x, ts) => {
                self.expr(x);
                for t in ts {
                    self.ty(t);
                }
            }
            E::Builtin(_, t, args) => {
                if let Some(t) = t {
                    self.ty(t);
                }
                for a in args {
                    self.expr(a);
                }
            }
            E::Tuple(xs) | E::Array(xs) => {
                for x in xs {
                    self.expr(x);
                }
            }
            E::Map(kvs) => {
                for (k, v) in kvs {
                    self.expr(k);
                    self.expr(v);
                }
            }
            E::Struct(t, fields) => {
                self.expr(t);
                for (name, v, dot_span) in fields {
                    let rest = self.text.get(dot_span.end as usize..).unwrap_or("");
                    let ws = rest.len() - rest.trim_start().len();
                    let name_start = dot_span.end as usize + ws;
                    if self.text.get(name_start..name_start + name.len()) == Some(name.as_str()) {
                        self.set(name_start as u32, PROPERTY, 0);
                    }
                    self.expr(v);
                }
            }
            E::FnLit(sig, b) => {
                self.fn_sig(sig);
                self.block(b);
            }
            E::If(i) => {
                if let Some(l) = &i.label {
                    self.label_before(i.span.start, l);
                }
                if let Some(s) = &i.scrutinee {
                    self.expr(s);
                }
                for arm in &i.arms {
                    for p in &arm.patterns {
                        self.expr(p);
                    }
                    self.block(&arm.body);
                }
            }
            E::Else(x, fb) => {
                self.expr(x);
                match fb {
                    ast::ElseFallback::Expr(y) => self.expr(y),
                    ast::ElseFallback::Block(b) => self.block(b),
                }
            }
            E::Catch(x, name, sp, b) => {
                self.expr(x);
                if name != "_" {
                    self.set(sp.start, VARIABLE, M_DECLARATION | M_READONLY);
                }
                self.block(b);
            }
            E::Str(segs) => {
                for s in segs {
                    if let ast::StrSeg::Expr(x) = s {
                        self.expr(x);
                    }
                }
            }
            E::Int(..)
            | E::Float(_)
            | E::Char(_)
            | E::Bool(_)
            | E::None
            | E::Wildcard
            | E::Dollar
            | E::Error => {}
        }
    }

    fn ty(&mut self, t: &'a ast::TypeExpr) {
        use ast::TypeExpr as T;
        match t {
            T::Named {
                module,
                name,
                args,
                span,
            } => {
                if let Some(m) = module {
                    self.set(span.start, NAMESPACE, 0);
                    let after_m = span.start as usize + m.len();
                    if let Some(rest) = self.text.get(after_m..)
                        && let Some(dot) = rest.find('.')
                    {
                        let after_dot = &rest[dot + 1..];
                        let ws = after_dot.len() - after_dot.trim_start().len();
                        let name_off = after_m + dot + 1 + ws;
                        if self.text.get(name_off..name_off + name.len()) == Some(name.as_str()) {
                            self.set(name_off as u32, TYPE, 0);
                        }
                    }
                } else if self.is_const_param(name) {
                    self.set(span.start, VARIABLE, M_READONLY);
                } else if self.is_type_param(name) {
                    self.set(span.start, TYPE_PARAMETER, 0);
                } else if crate::types::builtin_type(name).is_some() {
                    self.set(span.start, TYPE, M_DEFAULT_LIBRARY);
                } else {
                    self.set(span.start, TYPE, 0);
                }
                for a in args {
                    self.ty(a);
                }
            }
            T::Array(e, size, _) => {
                self.ty(e);
                if let Some(c) = size {
                    self.const_expr(c);
                }
            }
            T::Map(k, v, _) => {
                self.ty(k);
                self.ty(v);
            }
            T::Optional(e, _) | T::ErrorUnion(e, _) | T::Fut(e, _) => self.ty(e),
            T::Tuple(ts, _) => {
                for x in ts {
                    self.ty(x);
                }
            }
            T::Fn(ps, r, _) => {
                for p in ps {
                    self.ty(p);
                }
                if let Some(r) = r {
                    self.ty(r);
                }
            }
            T::Const(c) => self.const_expr(c),
        }
    }

    fn const_expr(&mut self, c: &'a ast::ConstExpr) {
        use ast::ConstExpr as C;
        match c {
            C::Int(..) => {}
            C::Name(_, sp) => self.set(sp.start, VARIABLE, M_READONLY),
            C::Neg(x, _) | C::Paren(x, _) => self.const_expr(x),
            C::Bin(_, a, b) => {
                self.const_expr(a);
                self.const_expr(b);
            }
        }
    }
}

/// Emit `STRING` and `ESCAPE_SEQUENCE` tokens for a string or char slice `text[start..end]`.
fn emit_string_piece(
    text: &str,
    start: usize,
    end: usize,
    out: &mut Vec<(usize, usize, u32, u32)>,
) {
    let bytes = text.as_bytes();
    let mut i = start;
    let mut lit_start = start;
    while i < end {
        if bytes[i] == b'\\' && i + 1 < end {
            let esc_end = match bytes[i + 1] {
                b'n' | b'r' | b't' | b'e' | b'\\' | b'\'' | b'"' | b'{' => Some(i + 2),
                b'u' if i + 2 < end && bytes[i + 2] == b'{' => {
                    let mut j = i + 3;
                    while j < end && bytes[j].is_ascii_hexdigit() && j - (i + 3) < 6 {
                        j += 1;
                    }
                    (j > i + 3 && j < end && bytes[j] == b'}').then_some(j + 1)
                }
                _ => None,
            };
            if let Some(ee) = esc_end {
                if i > lit_start {
                    out.push((lit_start, i, STRING, 0));
                }
                out.push((i, ee, ESCAPE_SEQUENCE, 0));
                i = ee;
                lit_start = ee;
                continue;
            }
        }
        i += 1;
    }
    if end > lit_start {
        out.push((lit_start, end, STRING, 0));
    }
}

/// Classify lexed tokens as (start, end, type, modifiers).
fn classify(
    text: &str,
    lexed: &[crate::lexer::Token],
    resolved: &HashMap<u32, (u32, u32)>,
    ast_toks: &HashMap<u32, (u32, u32)>,
    aliases: &HashSet<&str>,
    out: &mut Vec<(usize, usize, u32, u32)>,
) {
    for (i, t) in lexed.iter().enumerate() {
        let (s, e) = (t.span.start as usize, t.span.end as usize);
        match &t.tok {
            Tok::Ident(name) => {
                if let Some(&(ty, mods)) = resolved.get(&t.span.start) {
                    out.push((s, e, ty, mods));
                } else if let Some(&(ty, mods)) = ast_toks.get(&t.span.start) {
                    out.push((s, e, ty, mods));
                } else if name == "true" || name == "false" {
                    out.push((s, e, BOOLEAN, 0));
                } else if name == "none" {
                    // like Rust's `None`: a built-in variant
                    out.push((s, e, ENUM_MEMBER, M_DEFAULT_LIBRARY));
                } else if name == "_" {
                    out.push((s, e, VARIABLE, M_DEFAULT_LIBRARY));
                } else if crate::parser::is_keyword(name) {
                    out.push((s, e, KEYWORD, 0));
                } else if crate::types::builtin_type(name).is_some() {
                    out.push((s, e, TYPE, M_DEFAULT_LIBRARY));
                } else if aliases.contains(name.as_str()) {
                    let decl = i > 0 && matches!(&lexed[i - 1].tok, Tok::Ident(k) if k == "as");
                    let used = matches!(lexed.get(i + 1).map(|t| &t.tok), Some(Tok::Dot));
                    if decl || used {
                        out.push((s, e, NAMESPACE, if decl { M_DECLARATION } else { 0 }));
                    }
                }
            }
            Tok::Builtin(_) => out.push((s, e, FUNCTION, M_DEFAULT_LIBRARY)),
            Tok::Dollar => out.push((s, e, VARIABLE, M_DEFAULT_LIBRARY)),
            Tok::Int(..) | Tok::Float(_) => out.push((s, e, NUMBER, 0)),
            Tok::Char(_) => emit_string_piece(text, s, e, out),
            Tok::Str(parts) => {
                // string pieces around interpolations; escapes and interpolated code are classified too
                let mut at = s;
                for p in parts {
                    if let StrPart::Expr(src, off) = p {
                        let open = off
                            .checked_sub(1)
                            .filter(|&o| text.as_bytes().get(o) == Some(&b'{'))
                            .unwrap_or_else(|| text[..*off].rfind('{').unwrap_or(*off));
                        if open > at {
                            emit_string_piece(text, at, open, out);
                        }
                        if text.as_bytes().get(open) == Some(&b'{') {
                            out.push((open, open + 1, PUNCTUATION, 0));
                        }
                        let (inner, _, inner_comments) =
                            crate::lexer::lex_with_comments(src, 0, *off);
                        classify(text, &inner, resolved, ast_toks, aliases, out);
                        for (cs, ce) in inner_comments {
                            let mods = if text[cs..ce].starts_with("///") {
                                M_DOCUMENTATION
                            } else {
                                0
                            };
                            out.push((cs, ce, COMMENT, mods));
                        }
                        let close = off + src.len();
                        if close < e && text.as_bytes().get(close) == Some(&b'}') {
                            out.push((close, close + 1, PUNCTUATION, 0));
                            at = close + 1;
                        } else {
                            at = close;
                        }
                    }
                }
                if e > at {
                    emit_string_piece(text, at, e, out);
                }
            }
            Tok::Assign
            | Tok::Arrow
            | Tok::Question
            | Tok::Bang
            | Tok::Plus
            | Tok::Minus
            | Tok::Star
            | Tok::StarStar
            | Tok::Slash
            | Tok::Percent
            | Tok::Shl
            | Tok::Shr
            | Tok::Amp
            | Tok::Pipe
            | Tok::Caret
            | Tok::Concat
            | Tok::Eq
            | Tok::Ne
            | Tok::Lt
            | Tok::Gt
            | Tok::Le
            | Tok::Ge => out.push((s, e, OPERATOR, 0)),
            Tok::LParen
            | Tok::RParen
            | Tok::LBracket
            | Tok::RBracket
            | Tok::LBrace
            | Tok::RBrace
            | Tok::Comma
            | Tok::Dot
            | Tok::Colon => out.push((s, e, PUNCTUATION, 0)),
            Tok::Newline | Tok::Eof => {}
        }
    }
}
