//! Cursor, token, receiver-chain, struct-literal and scope context helpers for completion and
//! signature help.

use std::collections::{HashMap, HashSet};

use lsp_types::*;

use super::calls::CallCtx;
use super::{Analysis, docs, tyexpr};
use crate::ast::TypeExpr as T;
use crate::check::index::{DeclKind, SymDecl};
use crate::diag::Span;
use crate::lexer::{Tok, Token, is_ident_byte};
use crate::types::TyId;

/// A step of a receiver expression before `.`.
#[derive(Debug, PartialEq)]
pub(super) enum Seg {
    Name(String),
    Call,
    Index,
    /// `[a:b]`: the same kind of sequence
    Slice,
}

/// Declarations visible at `off` in file `fid`, innermost (latest) first, one per name.
pub(super) fn visible(a: &Analysis, fid: u32, off: usize) -> Vec<&SymDecl> {
    let mut ds: Vec<&SymDecl> = a
        .index
        .decls
        .iter()
        .filter(|d| d.span.file == fid && !matches!(d.kind, DeclKind::Field | DeclKind::Variant))
        // extern functions are only reachable through their block's alias
        .filter(|d| d.extern_alias.is_none())
        .filter(|d| {
            d.scope
                .is_none_or(|s| s.start as usize <= off && off <= s.end as usize)
        })
        .filter(|d| {
            matches!(
                d.kind,
                DeclKind::Function | DeclKind::Struct | DeclKind::Enum | DeclKind::Type
            ) && d.scope.is_none()
                || (d.span.start as usize) < off
        })
        .collect();
    ds.sort_by_key(|d| std::cmp::Reverse(d.span.start));
    let mut seen = HashSet::new();
    ds.retain(|d| seen.insert(d.name.clone()));
    ds
}

/// Names visible at `off` (for suggestions).
pub(super) fn visible_names(a: &Analysis, fid: u32, off: usize) -> Vec<String> {
    visible(a, fid, off)
        .into_iter()
        .map(|d| d.name.clone())
        .collect()
}

/// The offset of the opening quote when `line` (a line up to the cursor) ends in a string's
/// literal text; `None` when it ends in code, including an interpolation `{...}`.
pub(super) fn open_string(line: &str) -> Option<usize> {
    let b = line.as_bytes();
    // open strings, innermost last: the quote's offset, and the brace depth inside the
    // interpolation the scan is in (`None` in the string's literal text)
    let mut open: Vec<(usize, Option<usize>)> = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match (open.last_mut(), b[i]) {
            (Some((_, None)), b'\\') => i += 1,
            (Some((_, None)), b'"') => _ = open.pop(),
            (Some((_, d @ None)), b'{') => *d = Some(0),
            (Some((_, None)), _) => {}
            (Some((_, Some(d))), b'{') => *d += 1,
            (Some((_, d @ Some(0))), b'}') => *d = None,
            (Some((_, Some(d))), b'}') => *d -= 1,
            // code: a comment, a char literal or a string
            (_, b'/') if b.get(i + 1) == Some(&b'/') => break,
            (_, b'\'') => {
                i += 1;
                while i < b.len() && b[i] != b'\'' {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
            }
            (_, b'"') => open.push((i, None)),
            _ => {}
        }
        i += 1;
    }
    match open.last() {
        Some(&(q, None)) => Some(q),
        _ => None,
    }
}

/// Parse the receiver chain at the end of `head` (`a.b(x)[0].c`), outermost last, with the
/// offset where the receiver starts.
pub(super) fn receiver_chain(head: &str) -> Option<(Vec<Seg>, usize)> {
    let b = head.as_bytes();
    let mut i = head.trim_end().len();
    let mut segs = Vec::new();
    loop {
        // calls and indexes
        while i > 0 && (b[i - 1] == b')' || b[i - 1] == b']') {
            let close = b[i - 1];
            let open = if close == b')' { b'(' } else { b'[' };
            let mut depth = 1;
            let j = (0..i - 1).rev().find(|&j| {
                depth += (b[j] == close) as i32 - (b[j] == open) as i32;
                depth == 0
            })?;
            segs.push(if close == b')' {
                Seg::Call
            } else if is_slice(&b[j + 1..i - 1]) {
                Seg::Slice
            } else {
                Seg::Index
            });
            i = j;
        }
        let end = i;
        while i > 0 && is_ident_byte(b[i - 1]) {
            i -= 1;
        }
        if i == end {
            return None;
        }
        segs.push(Seg::Name(head[i..end].to_string()));
        if i > 0 && b[i - 1] == b'.' {
            i -= 1;
        } else {
            break;
        }
    }
    segs.reverse();
    Some((segs, i))
}

/// Do the contents of `[...]` make a slice (a `:` outside nested brackets and strings)?
fn is_slice(inner: &[u8]) -> bool {
    let (mut depth, mut in_str) = (0i32, false);
    for (k, &c) in inner.iter().enumerate() {
        match c {
            b'"' if k == 0 || inner[k - 1] != b'\\' => in_str = !in_str,
            _ if in_str => {}
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            b':' if depth == 0 => return true,
            _ => {}
        }
    }
    false
}

/// The innermost unclosed `(`, `[` or `{` at the end of `toks`, with the number of commas
/// after it at its level.
pub(super) fn unclosed(toks: &[&Token]) -> Option<(usize, usize)> {
    let (mut depth, mut commas) = (0, 0);
    for i in (0..toks.len()).rev() {
        match toks[i].tok {
            Tok::RParen | Tok::RBracket | Tok::RBrace => depth += 1,
            Tok::LParen | Tok::LBracket | Tok::LBrace if depth > 0 => depth -= 1,
            Tok::LParen | Tok::LBracket | Tok::LBrace => return Some((i, commas)),
            Tok::Comma if depth == 0 => commas += 1,
            _ => {}
        }
    }
    None
}

/// The index of the `<` opening the generic arguments that end just before `toks[end]`
/// (`map<int, fut<int>>(`, where the lexer reads `>>` as one token).
pub(super) fn generic_open(toks: &[&Token], end: usize) -> Option<usize> {
    let mut depth = 0;
    for i in (0..end).rev() {
        match toks[i].tok {
            Tok::Gt => depth += 1,
            Tok::Shr => depth += 2,
            Tok::Lt => depth -= 1,
            _ if i + 1 == end => return None,
            _ => {}
        }
        if depth <= 0 {
            return (depth == 0).then_some(i);
        }
    }
    None
}

/// The pieces of `toks` between commas outside brackets, up to the first unmatched closing
/// bracket.
fn split_top<'t, 'a>(toks: &'t [&'a Token]) -> Vec<&'t [&'a Token]> {
    let (mut depth, mut start, mut out) = (0, 0, Vec::new());
    for (i, t) in toks.iter().enumerate() {
        match t.tok {
            Tok::LParen | Tok::LBracket | Tok::LBrace => depth += 1,
            Tok::RParen | Tok::RBracket | Tok::RBrace if depth == 0 => {
                out.push(&toks[start..i]);
                return out;
            }
            Tok::RParen | Tok::RBracket | Tok::RBrace => depth -= 1,
            Tok::Comma if depth == 0 => {
                out.push(&toks[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&toks[start..]);
    out
}

/// Whether the innermost unclosed `(` at the end of `toks` opens the parameters of a function
/// declaration (`fn name<T>(`) or function type (`(fn(`).
pub(super) fn in_fn_header(toks: &[&Token]) -> bool {
    let Some((open, _)) = unclosed(toks).filter(|&(i, _)| toks[i].tok == Tok::LParen) else {
        return false;
    };
    let mut j = open;
    // generic parameters
    if j > 0 && toks[j - 1].tok == Tok::Gt {
        let Some(lt) = generic_open(toks, j) else {
            return false;
        };
        j = lt;
    }
    let ident = |k: usize| match &toks[k].tok {
        Tok::Ident(n) => Some(n.as_str()),
        _ => None,
    };
    if j > 0 && ident(j - 1).is_some_and(|n| n != "fn") {
        j -= 1;
    }
    j > 0 && ident(j - 1) == Some("fn")
}

/// The type reached by following `segs` from a value of type `ty` (`.field`, `[i]`, `()`).
pub(super) fn follow(a: &Analysis, mut ty: TyId, segs: &[Seg]) -> Option<TyId> {
    for s in segs {
        ty = match s {
            Seg::Name(n) => a.members(ty).into_iter().find(|m| &m.name == n)?.ty,
            Seg::Index => crate::check::index::elem_of(&a.types, ty)?,
            Seg::Slice => ty,
            Seg::Call => crate::check::index::return_of(&a.types, ty)?,
        };
    }
    Some(ty)
}

/// The type of a chain starting at a variable or function in scope (`p.cb`, `ps[0].x`, `f().y`).
pub(super) fn chain_ty(a: &Analysis, fid: u32, off: usize, chain: &[Seg]) -> Option<TyId> {
    let Seg::Name(first) = chain.first()? else {
        return None;
    };
    let d = visible(a, fid, off)
        .into_iter()
        .find(|d| &d.name == first)?;
    let rest = match d.kind {
        DeclKind::Variable => &chain[1..],
        // the decl's type is its return type: skip the call
        DeclKind::Function if chain.get(1) == Some(&Seg::Call) => &chain[2..],
        _ => return None,
    };
    follow(a, d.ty?, rest)
}

/// The return type of the innermost function (declaration or literal) whose body is open at
/// the end of `toks`, when it returns something.
pub(super) fn enclosing_fn_return(text: &str, toks: &[&Token]) -> Option<T> {
    // the unclosed `{`s, innermost last
    let mut open = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        match t.tok {
            Tok::LBrace => open.push(i),
            Tok::RBrace => _ = open.pop(),
            _ => {}
        }
    }
    for &brace in open.iter().rev() {
        // back from the `{` to a `fn` at the same nesting level: `fn name<...>(...) ret {`
        let mut depth = 0i32;
        for i in (0..brace).rev() {
            match &toks[i].tok {
                Tok::RParen | Tok::RBracket => depth += 1,
                Tok::LParen | Tok::LBracket => depth -= 1,
                Tok::Ident(k) if k == "fn" && depth == 0 => {
                    let header =
                        &text[toks[i].span.start as usize..toks[brace].span.start as usize];
                    return crate::parser::parse_fn_header_text(header)?.ret;
                }
                Tok::Newline | Tok::LBrace | Tok::RBrace | Tok::Comma | Tok::Assign
                    if depth == 0 =>
                {
                    break;
                }
                _ => {}
            }
            if depth < 0 {
                break;
            }
        }
    }
    None
}

/// The type expected for argument `c.arg` of the call whose `(` is `toks[open]`. A generic
/// parameter (`T`, `I[]`) is resolved from the types of the arguments before it
/// (`pick(h, |` with `fn pick<type T>(T a, T b)`); one that stays unresolved only says
/// whether it is a function.
pub(super) fn arg_ty(
    a: Option<(&Analysis, u32)>,
    text: &str,
    toks: &[&Token],
    open: usize,
    c: &CallCtx,
) -> Option<T> {
    let ps = &c.sig.params;
    let ty = ps.get(c.arg as usize)?.0.clone()?;
    let tps = &c.open_tps;
    if !tyexpr::mentions(&ty, tps) {
        return Some(ty);
    }
    // the arguments before the one being typed, without leading newlines
    let mut args = split_top(&toks[open + 1..]);
    args.pop();
    let args = (args.into_iter())
        .map(|p| &p[p.iter().take_while(|t| t.tok == Tok::Newline).count()..])
        .filter(|p| !p.is_empty());
    let mut binds: HashMap<String, T> = HashMap::new();
    if let Some((a, fid)) = a {
        for (k, arg) in args.enumerate().take(c.arg as usize) {
            let (start, end) = (arg[0].span.start, arg[arg.len() - 1].span.end);
            // the checked type, or (on the line being typed, which does not parse yet) the
            // type of a simple expression
            let x = match a.expr_ty(fid, start, end) {
                Some(x) => Some(a.types.to_type_expr(x.ty)),
                None => text_ty(a, fid, text, arg),
            };
            let (Some(x), Some((Some(p), _))) = (x, ps.get(k)) else {
                continue;
            };
            for (n, t) in tyexpr::accepts(p, &x, tps).unwrap_or_default() {
                binds.entry(n).or_insert(t);
            }
        }
    }
    let ty = tyexpr::substitute(&ty, &binds);
    (tyexpr::is_fn(&ty) || !tyexpr::mentions(&ty, tps)).then_some(ty)
}

/// The type of a simple expression from its tokens: a literal, a name, a chain (`p.x`,
/// `f().y`), an array literal or a struct literal.
fn text_ty(a: &Analysis, fid: u32, text: &str, toks: &[&Token]) -> Option<T> {
    let (first, last) = (toks.first()?, toks.last()?);
    let src = &text[first.span.start as usize..last.span.end as usize];
    if let [t] = toks {
        match &t.tok {
            Tok::Int(_, false) => return Some(tyexpr::named("int")),
            Tok::Int(_, true) => return Some(tyexpr::named("uint")),
            Tok::Float(_) => return Some(tyexpr::named("float")),
            Tok::Str(_) => return Some(tyexpr::named("str")),
            Tok::Char(_) => return Some(tyexpr::named("char")),
            Tok::Ident(b) if b == "true" || b == "false" => return Some(tyexpr::named("bool")),
            Tok::Ident(n) => {
                let d = visible(a, fid, first.span.start as usize)
                    .into_iter()
                    .find(|d| &d.name == n)?;
                return match d.kind {
                    DeclKind::Variable => d.ty.map(|t| a.types.to_type_expr(t)),
                    DeclKind::Function => d.sig.as_ref().and_then(|s| s.value_ty()),
                    _ => None,
                };
            }
            _ => {}
        }
    }
    // `[a, b]`: an array of the first element's type
    if first.tok == Tok::LBracket && last.tok == Tok::RBracket {
        let elem = split_top(&toks[1..toks.len() - 1])[0];
        return (!elem.is_empty())
            .then(|| text_ty(a, fid, text, elem))
            .flatten()
            .map(|t| T::Array(Box::new(t), None, Span::default()));
    }
    // `Name{...}`, `Name<int>{...}`
    if last.tok == Tok::RBrace
        && let Some(b) = src.find('{')
        && src[..b]
            .trim()
            .starts_with(|c: char| c.is_ascii_uppercase())
    {
        return crate::parser::parse_type_text(src[..b].trim());
    }
    receiver_chain(src)
        .filter(|(_, start)| *start == 0)
        .and_then(|(chain, _)| chain_ty(a, fid, first.span.start as usize, &chain))
        .map(|t| a.types.to_type_expr(t))
}

/// The struct of the literal whose field starts with the `.` at `dot` (`Name{.x = 1, .`), with
/// the offset of the literal's `{`.
pub(super) fn literal_struct<'a>(
    a: &'a Analysis,
    text: &str,
    dot: usize,
) -> Option<(&'a SymDecl, usize)> {
    let prev = text[..dot].trim_end();
    if !(prev.ends_with('{') || prev.ends_with(',')) {
        return None;
    }
    // the unclosed `{` around the cursor
    let b = text.as_bytes();
    let mut depth = 0;
    let open = (0..dot).rev().find(|&i| {
        match b[i] {
            b')' | b']' | b'}' => depth += 1,
            b'(' | b'[' | b'{' if depth > 0 => depth -= 1,
            b'(' | b'[' | b'{' => return true,
            _ => {}
        }
        false
    })?;
    if b[open] != b'{' {
        return None;
    }
    // the type before it: `Name`, `Name<int>` or `mod.Name`
    let mut t = text[..open].trim_end();
    if t.ends_with('>') {
        t = &t[..t.rfind('<')?];
    }
    let name_start = t
        .rfind(|c: char| !(c.is_alphanumeric() || c == '_'))
        .map_or(0, |i| i + 1);
    let name = &t[name_start..];
    if !name.chars().next()?.is_uppercase() {
        return None;
    }
    let d = a
        .index
        .decls
        .iter()
        .find(|d| d.name == name && d.kind == DeclKind::Struct)?;
    Some((d, open))
}

/// A struct's fields: (name, type, detail, definition). A generic struct's come from its
/// declaration, with its type parameters unresolved.
pub(super) fn struct_fields(
    a: &Analysis,
    d: &SymDecl,
) -> Vec<(String, Option<T>, String, Option<Span>)> {
    match d.ty {
        Some(t) => (a.members(t).into_iter())
            .map(|m| (m.name, Some(a.types.to_type_expr(m.ty)), m.detail, m.def))
            .collect(),
        None => (d.members.iter().enumerate())
            .map(|(i, (n, detail))| (n.clone(), d.field_tys.get(i).cloned(), detail.clone(), None))
            .collect(),
    }
}

/// Fields not set yet in the struct literal around the `.` at `dot`.
pub(super) fn struct_literal_fields(
    a: &Analysis,
    text: &str,
    dot: usize,
) -> Option<Vec<CompletionItem>> {
    let (d, open) = literal_struct(a, text, dot)?;
    let members = struct_fields(a, d);
    let present: HashSet<&str> = text[open..dot]
        .split('.')
        .skip(1)
        .filter_map(|s| s.split(|c: char| c == '=' || c.is_whitespace()).next())
        .collect();
    Some(
        members
            .into_iter()
            .filter(|(n, ..)| !present.contains(n.as_str()))
            .map(|(name, _, detail, def)| CompletionItem {
                label: name.clone(),
                kind: Some(CompletionItemKind::FIELD),
                insert_text: Some(format!("{name} = ")),
                detail: Some(detail),
                documentation: def.and_then(|def| doc_at(a, def)),
                ..Default::default()
            })
            .collect(),
    )
}

/// `name`, or `qualifier.name`.
pub(super) fn qualified(qualifier: Option<&str>, name: &str) -> String {
    qualifier.map_or_else(|| name.to_string(), |q| format!("{q}.{name}"))
}

/// Numbered snippet placeholders: `${1:name}`, or `$1` without a name.
pub(super) fn tabstops() -> impl FnMut(Option<&str>) -> String {
    let mut k = 0;
    move |name| {
        k += 1;
        match name {
            Some(n) => format!("${{{k}:{n}}}"),
            None => format!("${k}"),
        }
    }
}

/// The doc comment of the declaration at `span`, as Markdown.
pub(super) fn doc_at(a: &Analysis, span: Span) -> Option<Documentation> {
    docs::doc_comment(&a.sm.file(span.file).text, span)
        .map(|value| Documentation::MarkupContent(super::markdown(value)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_open_strings() {
        assert_eq!(open_string("x = \"ab"), Some(4));
        assert_eq!(open_string("x = \"ab\" + y"), None);
        // interpolations are code, and may hold strings of their own
        assert_eq!(open_string("x = \"a {p."), None);
        assert_eq!(open_string("x = \"a {m[\"k"), Some(10));
        assert_eq!(open_string("x = \"a {m[\"k\"]."), None);
        assert_eq!(open_string("x = \"a {f({1})} b"), Some(4));
        assert_eq!(open_string("x = \"a \\{ b"), Some(4));
        assert_eq!(open_string("x = \"a\\\" {b"), None);
        // char literals and comments
        assert_eq!(open_string("c = '\"' + "), None);
        assert_eq!(open_string("x // \"a"), None);
    }

    #[test]
    fn parses_receiver_chains() {
        assert_eq!(
            receiver_chain("x = a.b(1, f(2))[i].c"),
            Some((
                vec![
                    Seg::Name("a".into()),
                    Seg::Name("b".into()),
                    Seg::Call,
                    Seg::Index,
                    Seg::Name("c".into()),
                ],
                4
            ))
        );
        assert_eq!(receiver_chain("1 + "), None);
        assert_eq!(
            receiver_chain("@println(\"{p"),
            Some((vec![Seg::Name("p".into())], 11))
        );
    }

    #[test]
    fn finds_generic_args_and_open_calls() {
        let (toks, _) = crate::lexer::lex_all("f(a, map<int, fut<int>>(x, [1, 2], ", 0, 0);
        let toks: Vec<&Token> = toks.iter().filter(|t| t.tok != Tok::Eof).collect();
        let (open, commas) = unclosed(&toks).unwrap();
        assert_eq!((toks[open].span.start, commas), (23, 2));
        assert_eq!(
            generic_open(&toks, open).map(|i| toks[i].span.start),
            Some(8)
        );
    }
}
