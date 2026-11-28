//! Binding the element a `for` loop iterates to a local.
//!
//! `for c in g[r] { ... g[r][c] ... }` evaluates `g[r]` once, before the loop, and again
//! wherever the body reads it. When the body cannot change what `g[r]` reads, those reads
//! give the same element, so the loop becomes `let row = g[r]` then
//! `for c in row { ... row[c] ... }`. Range analysis then knows `c < row.len`, so indexing
//! `row[c]` needs no check, and the C backend borrows the element instead of reading and
//! checking it on every iteration.

use std::collections::HashSet;

use crate::tir::*;
use crate::types::TyKind;

use super::util::{self, Writes};

pub fn run(p: &mut Program) -> bool {
    let mut changed = false;
    for f in 0..p.funcs.len() {
        let mut body = std::mem::take(&mut p.funcs[f].body);
        let mut locals = std::mem::take(&mut p.funcs[f].locals);
        util::each_block_mut(&mut body, &mut |b| changed |= block(p, &mut locals, b));
        p.funcs[f].body = body;
        p.funcs[f].locals = locals;
    }
    changed
}

fn block(p: &Program, locals: &mut Vec<Local>, b: &mut Block) -> bool {
    let mut changed = false;
    let mut out = Vec::with_capacity(b.stmts.len());
    for mut s in std::mem::take(&mut b.stmts) {
        if let SK::For {
            kind: ForKind::Index,
            iter,
            body,
            ..
        } = &mut s.kind
            && let Some(vars) = element_path(p, locals, iter)
            && mentions(body, iter)
        {
            let w = Writes::of_stmts(&body.stmts);
            let shared = vars.iter().any(|v| match v {
                VarRef::Local(l) => !locals[*l].unshared(),
                VarRef::Global(_) => true,
            });
            if !vars.iter().any(|v| w.vars.contains(v)) && !(shared && w.calls) {
                locals.push(Local {
                    name: "elem".into(),
                    ty: iter.ty,
                    mutable: false,
                    kind: LocalKind::Normal,
                    boxed: false,
                });
                let l = locals.len() - 1;
                let to = Expr::new(EK::Var(VarRef::Local(l)), iter.ty, iter.span);
                let init = std::mem::replace(iter, to.clone());
                for st in &mut body.stmts {
                    replace_stmt(st, &init, &to);
                }
                out.push(Stmt {
                    kind: SK::Let(Some(VarRef::Local(l)), init),
                    span: s.span,
                });
                changed = true;
            }
        }
        out.push(s);
    }
    b.stmts = out;
    changed
}

/// The variables read by `e` when it is an element or field of an array variable, reached
/// by indices that cannot panic or change anything: `g[r]`, `g[r].row`, `g[i + 1][j]`.
fn element_path(p: &Program, locals: &[Local], e: &Expr) -> Option<HashSet<VarRef>> {
    fn path(p: &Program, locals: &[Local], e: &Expr, vars: &mut HashSet<VarRef>) -> bool {
        match &e.kind {
            EK::Var(v) => {
                vars.insert(*v);
                match v {
                    VarRef::Local(l) => {
                        matches!(locals[*l].kind, LocalKind::Normal | LocalKind::Param)
                    }
                    VarRef::Global(_) => true,
                }
            }
            EK::Unchecked(x) if matches!(x.kind, EK::Index(..)) => path(p, locals, x, vars),
            EK::Index(b, i) => {
                let arr = matches!(
                    p.types.kind(p.types.base(b.ty)),
                    TyKind::Array(_) | TyKind::Fixed(..)
                );
                arr && index(i, vars) && path(p, locals, b, vars)
            }
            EK::Field(b, _) | EK::TupleIndex(b, _) => path(p, locals, b, vars),
            _ => false,
        }
    }
    // an index whose only possible effect is a panic, which evaluating it in the loop's
    // iterable makes happen there first
    fn index(i: &Expr, vars: &mut HashSet<VarRef>) -> bool {
        let mut ok = true;
        crate::check::flow::visit_expr(i, &mut |x| match &x.kind {
            EK::Var(v) => {
                vars.insert(*v);
            }
            EK::Lit(_)
            | EK::Unary(..)
            | EK::Binary(..)
            | EK::Cast(_)
            | EK::Unchecked(_)
            | EK::Index(..)
            | EK::Field(..)
            | EK::TupleIndex(..)
            | EK::Len(_) => {}
            _ => ok = false,
        });
        ok
    }
    // a variable alone is read once already
    if matches!(e.kind, EK::Var(_)) {
        return None;
    }
    let mut vars = HashSet::new();
    path(p, locals, e, &mut vars).then_some(vars)
}

/// Whether `a` and `b` are the same element path.
fn same(a: &Expr, b: &Expr) -> bool {
    match (&a.kind, &b.kind) {
        (EK::Var(x), EK::Var(y)) => x == y,
        (EK::Lit(x), EK::Lit(y)) => x == y && a.ty == b.ty,
        (EK::Unchecked(x), EK::Unchecked(y)) | (EK::Cast(x), EK::Cast(y)) => {
            a.ty == b.ty && same(x, y)
        }
        (EK::Index(x, i), EK::Index(y, j)) => same(x, y) && same(i, j),
        (EK::Field(x, i), EK::Field(y, j)) | (EK::TupleIndex(x, i), EK::TupleIndex(y, j)) => {
            i == j && same(x, y)
        }
        (EK::Binary(o, x1, x2), EK::Binary(q, y1, y2)) => o == q && same(x1, y1) && same(x2, y2),
        (EK::Unary(o, x), EK::Unary(q, y)) => o == q && same(x, y),
        _ => false,
    }
}

fn mentions(b: &Block, e: &Expr) -> bool {
    let mut found = false;
    for s in &b.stmts {
        crate::check::flow::visit_stmt(s, &mut |x| found |= same(x, e));
    }
    found
}

fn replace_stmt(s: &mut Stmt, from: &Expr, to: &Expr) {
    for e in s.own_exprs_mut() {
        replace(e, from, to);
    }
    if let SK::Assign(pl, _) = &mut s.kind {
        replace_place(pl, from, to);
    }
    if let Some(b) = s.body_mut() {
        for s in &mut b.stmts {
            replace_stmt(s, from, to);
        }
    }
}

fn replace_place(pl: &mut Place, from: &Expr, to: &Expr) {
    match pl {
        Place::Var(_) => {}
        Place::Field(b, _) | Place::TupleIndex(b, _) => replace_place(b, from, to),
        Place::Index(b, i, _) => {
            replace(i, from, to);
            replace_place(b, from, to);
        }
    }
}

fn replace(e: &mut Expr, from: &Expr, to: &Expr) {
    if same(e, from) {
        let span = e.span;
        *e = to.clone();
        e.span = span;
        return;
    }
    e.for_each_child_mut(&mut |c| replace(c, from, to));
    if let EK::If(i) = &mut e.kind {
        for arm in &mut i.arms {
            for pt in &mut arm.patterns {
                pt.for_each_expr_mut(&mut |x| replace(x, from, to));
            }
        }
    }
    for b in crate::check::flow::nested_blocks_mut(e) {
        for s in &mut b.stmts {
            replace_stmt(s, from, to);
        }
    }
}
