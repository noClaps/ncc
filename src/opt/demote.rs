//! Globals that only the top-level code uses become locals of `main`.
//!
//! The entry module's top-level variables are globals, which the other passes treat with
//! care: a call may change them, so they are not split into fields, their values are not
//! hoisted out of loops, and arrays are made unique at every store. Once inlining has run, a
//! global that no function reached from `main` or a test reads or writes, declared by a single
//! `let` in `main`'s own block, is a local of `main` in all but name, and becomes one.

use std::collections::{HashMap, HashSet};

use crate::check::flow;
use crate::tir::*;
use crate::types::TyKind;

pub fn run(p: &mut Program) -> bool {
    let main = p.main;
    // the functions still reached, whose uses of a global keep it one
    let mut reached = HashSet::new();
    let mut work: Vec<FuncId> = p.tests.iter().map(|t| t.func).collect();
    work.push(main);
    while let Some(f) = work.pop() {
        if reached.insert(f) {
            flow::visit_block(&p.funcs[f].body, &mut |e| work.extend(e.fn_ref()));
        }
    }
    let mut used_elsewhere = HashSet::new();
    for &f in reached.iter().filter(|&&f| f != main) {
        for s in &p.funcs[f].body.stmts {
            uses(s, &mut used_elsewhere);
        }
    }
    // declared exactly once, by a `let` of `main`'s own block
    let mut decls: HashMap<GlobalId, usize> = HashMap::new();
    flow::visit_block_stmts(&p.funcs[main].body, &mut |s| match &s.kind {
        SK::Let(Some(VarRef::Global(g)), _) => *decls.entry(*g).or_default() += 1,
        SK::Destructure(ts, _) => {
            for (v, _, _) in ts {
                if let Some(VarRef::Global(g)) = v {
                    *decls.entry(*g).or_default() += 2;
                }
            }
        }
        _ => {}
    });
    let top: HashSet<GlobalId> = (p.funcs[main].body.stmts.iter())
        .filter_map(|s| match s.kind {
            SK::Let(Some(VarRef::Global(g)), _) => Some(g),
            _ => None,
        })
        .collect();
    let mut map = HashMap::new();
    for (g, n) in decls {
        let gl = &p.globals[g];
        if n != 1
            || !top.contains(&g)
            || used_elsewhere.contains(&g)
            || matches!(p.types.kind(p.types.base(gl.ty)), TyKind::Mutex(_))
        {
            continue;
        }
        let locals = &mut p.funcs[main].locals;
        map.insert(g, locals.len());
        locals.push(Local {
            name: gl.name.clone(),
            ty: gl.ty,
            mutable: gl.mutable,
            kind: LocalKind::Normal,
            boxed: false,
        });
    }
    if map.is_empty() {
        return false;
    }
    block(&mut p.funcs[main].body, &map);
    true
}

/// The globals `s` reads or writes.
fn uses(s: &Stmt, out: &mut HashSet<GlobalId>) {
    flow::visit_stmts(s, &mut |s| {
        let mut target = |v: &Option<VarRef>| {
            if let Some(VarRef::Global(g)) = v {
                out.insert(*g);
            }
        };
        match &s.kind {
            SK::Let(v, _) => target(v),
            SK::Destructure(ts, _) => ts.iter().for_each(|t| target(&t.0)),
            SK::Assign(pl, _) => target(&flow::place_root(pl)),
            _ => {}
        }
    });
    flow::visit_stmt(s, &mut |e| {
        if let EK::Var(VarRef::Global(g)) = e.kind {
            out.insert(g);
        }
    });
}

fn var(v: &mut VarRef, map: &HashMap<GlobalId, LocalId>) {
    if let VarRef::Global(g) = v
        && let Some(&l) = map.get(g)
    {
        *v = VarRef::Local(l);
    }
}

fn block(b: &mut Block, map: &HashMap<GlobalId, LocalId>) {
    for s in &mut b.stmts {
        stmt(s, map);
    }
}

fn stmt(s: &mut Stmt, map: &HashMap<GlobalId, LocalId>) {
    match &mut s.kind {
        SK::Let(Some(v), _) => var(v, map),
        SK::Destructure(ts, _) => {
            for v in ts.iter_mut().filter_map(|t| t.0.as_mut()) {
                var(v, map);
            }
        }
        SK::Assign(pl, _) => place(pl, map),
        _ => {}
    }
    for e in s.own_exprs_mut() {
        expr(e, map);
    }
    if let Some(b) = s.body_mut() {
        block(b, map);
    }
}

/// The variable of a place; its index expressions are among the statement's own.
fn place(p: &mut Place, map: &HashMap<GlobalId, LocalId>) {
    match p {
        Place::Var(v) => var(v, map),
        Place::Field(b, _) | Place::TupleIndex(b, _) | Place::Index(b, _, _) => place(b, map),
    }
}

fn expr(e: &mut Expr, map: &HashMap<GlobalId, LocalId>) {
    e.for_each_child_mut(&mut |c| expr(c, map));
    match &mut e.kind {
        EK::Var(v) => var(v, map),
        EK::If(i) => {
            for arm in &mut i.arms {
                for pt in &mut arm.patterns {
                    pat(pt, map);
                }
                block(&mut arm.body, map);
            }
        }
        EK::Catch(_, _, b, _) | EK::Else(_, Fallback::Block(b, _)) => block(b, map),
        _ => {}
    }
}

fn pat(p: &mut Pat, map: &HashMap<GlobalId, LocalId>) {
    match p {
        Pat::Wild | Pat::Bind(_) => {}
        Pat::Value(e) | Pat::Cond(e) => expr(e, map),
        Pat::Tuple(ps) | Pat::Struct(ps) | Pat::Array(ps) | Pat::Variant(_, ps) => {
            for p in ps {
                pat(p, map);
            }
        }
    }
}
