//! Scalar replacement of aggregates: a struct or tuple local that is built from a literal and
//! only ever used through its fields becomes one local per field.
//!
//! `let p = P{.x = a, .y = b}` becomes `let p_x = a` and `let p_y = b`, reads of `p.x` read
//! `p_x`, and stores to `p.x` (or to `p.x.z`) store to `p_x`. The literal's fields are
//! evaluated in the same order, so nothing observable changes. A local qualifies when it is
//! not shared (captured, boxed or a parameter), each of its declarations is a literal, and
//! every other use of it is a field read or a field store: a local read or assigned whole is
//! left alone. Copy propagation and folding then see the fields as plain locals, and nested
//! literals are split in later rounds.

use std::collections::{HashMap, HashSet};

use crate::check::flow;
use crate::tir::*;
use crate::types::{TyId, TyKind, Types};

use super::util;

pub fn run(p: &mut Program) -> bool {
    let mut changed = false;
    for f in 0..p.funcs.len() {
        // bounded: each round splits the locals of one more level of nesting
        for _ in 0..4 {
            if !split(p, f) {
                break;
            }
            changed = true;
        }
    }
    changed
}

/// The names and types of the fields of a struct or tuple type.
fn fields_of(types: &Types, t: TyId) -> Option<Vec<(String, TyId)>> {
    let t = types.base(t);
    match types.kind(t) {
        TyKind::Struct(_) => Some(types.struct_def(t)?.fields.clone()),
        TyKind::Tuple(ts) => Some(
            ts.iter()
                .enumerate()
                .map(|(i, t)| (i.to_string(), *t))
                .collect(),
        ),
        _ => None,
    }
}

/// The fields of a struct or tuple literal.
fn literal_items(e: &Expr) -> Option<&Vec<Expr>> {
    match &e.kind {
        EK::Struct(items) | EK::Tuple(items) => Some(items),
        _ => None,
    }
}

/// The local and field index that a field read or a field place starts from.
fn field_of_var(e: &Expr) -> Option<(LocalId, usize)> {
    match &e.kind {
        EK::Field(b, i) | EK::TupleIndex(b, i) => match b.kind {
            EK::Var(VarRef::Local(l)) => Some((l, *i)),
            _ => None,
        },
        _ => None,
    }
}

/// Split the qualifying locals of function `f`; whether any were.
fn split(p: &mut Program, f: FuncId) -> bool {
    // locals that nested functions capture are read whole when the closure is made
    let captured: HashSet<LocalId> = (p.funcs.iter())
        .filter(|g| g.parent == Some(f))
        .flat_map(|g| g.captures.iter().map(|c| c.outer))
        .collect();
    let func = &p.funcs[f];
    let mut cands: HashMap<LocalId, Vec<(String, TyId)>> = HashMap::new();
    for (l, loc) in func.locals.iter().enumerate() {
        if loc.kind == LocalKind::Normal
            && !loc.boxed
            && !captured.contains(&l)
            && let Some(fs) = fields_of(&p.types, loc.ty)
        {
            cands.insert(l, fs);
        }
    }
    if cands.is_empty() {
        return false;
    }
    // every read of a candidate must be a field read
    let mut reads: HashMap<LocalId, usize> = HashMap::new();
    let mut field_reads: HashMap<LocalId, usize> = HashMap::new();
    let mut bad: HashSet<LocalId> = HashSet::new();
    flow::visit_block(&func.body, &mut |e| {
        if let EK::Var(VarRef::Local(l)) = e.kind {
            *reads.entry(l).or_default() += 1;
        }
        if let Some((l, _)) = field_of_var(e) {
            *field_reads.entry(l).or_default() += 1;
        }
        match &e.kind {
            EK::Catch(_, Some(l), _, _) | EK::Bind(l, _) => {
                bad.insert(*l);
            }
            EK::If(i) => {
                for pt in i.arms.iter().flat_map(|a| &a.patterns) {
                    pat_binds(pt, &mut bad);
                }
            }
            _ => {}
        }
    });
    // and every definition a literal, every store a field store
    flow::visit_block_stmts(&func.body, &mut |s| match &s.kind {
        SK::Let(Some(VarRef::Local(l)), init) => {
            let ok = literal_items(init)
                .is_some_and(|items| cands.get(l).is_some_and(|fs| fs.len() == items.len()));
            if !ok {
                bad.insert(*l);
            }
        }
        SK::Assign(Place::Var(VarRef::Local(l)), _) => {
            bad.insert(*l);
        }
        SK::Destructure(ts, _) => {
            bad.extend(ts.iter().filter_map(|t| match t.0 {
                Some(VarRef::Local(l)) => Some(l),
                _ => None,
            }));
        }
        SK::For { var, .. } | SK::Lock { alias: var, .. } => {
            bad.insert(*var);
        }
        _ => {}
    });
    cands.retain(|l, _| {
        !bad.contains(l)
            && reads.get(l).copied().unwrap_or(0) == field_reads.get(l).copied().unwrap_or(0)
    });
    if cands.is_empty() {
        return false;
    }
    // a local per field
    let mut map: HashMap<LocalId, Vec<LocalId>> = HashMap::new();
    let func = &mut p.funcs[f];
    let mut ls: Vec<_> = cands.into_iter().collect();
    ls.sort_by_key(|(l, _)| *l);
    for (l, fs) in ls {
        let (name, mutable) = (func.locals[l].name.clone(), func.locals[l].mutable);
        let ids = fs
            .into_iter()
            .map(|(fname, ty)| {
                func.locals.push(Local {
                    name: format!("{name}_{fname}"),
                    ty,
                    mutable,
                    kind: LocalKind::Normal,
                    boxed: false,
                });
                func.locals.len() - 1
            })
            .collect();
        map.insert(l, ids);
    }
    let mut body = std::mem::take(&mut func.body);
    for s in &mut body.stmts {
        rw_stmt(s, &map);
    }
    util::each_block_mut(&mut body, &mut |b| expand_lets(b, &map));
    p.funcs[f].body = body;
    true
}

fn pat_binds(p: &Pat, out: &mut HashSet<LocalId>) {
    match p {
        Pat::Bind(l) => {
            out.insert(*l);
        }
        Pat::Tuple(ps) | Pat::Struct(ps) | Pat::Array(ps) | Pat::Variant(_, ps) => {
            ps.iter().for_each(|p| pat_binds(p, out));
        }
        _ => {}
    }
}

/// `let l = T{a, b}` → `let l_0 = a`, `let l_1 = b`.
fn expand_lets(b: &mut Block, map: &HashMap<LocalId, Vec<LocalId>>) {
    if !b
        .stmts
        .iter()
        .any(|s| matches!(s.kind, SK::Let(Some(VarRef::Local(l)), _) if map.contains_key(&l)))
    {
        return;
    }
    let mut out = Vec::with_capacity(b.stmts.len());
    for s in std::mem::take(&mut b.stmts) {
        match s.kind {
            SK::Let(Some(VarRef::Local(l)), init) if map.contains_key(&l) => {
                let (EK::Struct(items) | EK::Tuple(items)) = init.kind else {
                    unreachable!()
                };
                for (item, id) in items.into_iter().zip(&map[&l]) {
                    out.push(Stmt {
                        kind: SK::Let(Some(VarRef::Local(*id)), item),
                        span: s.span,
                    });
                }
            }
            kind => out.push(Stmt { kind, span: s.span }),
        }
    }
    b.stmts = out;
}

fn rw_stmt(s: &mut Stmt, map: &HashMap<LocalId, Vec<LocalId>>) {
    if let SK::Assign(pl, _) = &mut s.kind {
        rw_place(pl, map);
    }
    for e in s.own_exprs_mut() {
        rw_expr(e, map);
    }
    if let Some(b) = s.body_mut() {
        for s in &mut b.stmts {
            rw_stmt(s, map);
        }
    }
}

fn rw_place(pl: &mut Place, map: &HashMap<LocalId, Vec<LocalId>>) {
    match pl {
        Place::Field(b, i) | Place::TupleIndex(b, i) => {
            if let Place::Var(VarRef::Local(l)) = **b
                && let Some(ids) = map.get(&l)
            {
                *pl = Place::Var(VarRef::Local(ids[*i]));
            } else {
                rw_place(b, map);
            }
        }
        Place::Index(b, _, _) => rw_place(b, map),
        Place::Var(_) => {}
    }
}

fn rw_expr(e: &mut Expr, map: &HashMap<LocalId, Vec<LocalId>>) {
    if let Some((l, i)) = field_of_var(e)
        && let Some(ids) = map.get(&l)
    {
        e.kind = EK::Var(VarRef::Local(ids[i]));
        return;
    }
    e.for_each_child_mut(&mut |c| rw_expr(c, map));
    if let EK::If(i) = &mut e.kind {
        for arm in &mut i.arms {
            for pt in &mut arm.patterns {
                pt.for_each_expr_mut(&mut |x| rw_expr(x, map));
            }
        }
    }
    for b in flow::nested_blocks_mut(e) {
        for s in &mut b.stmts {
            rw_stmt(s, map);
        }
    }
}
