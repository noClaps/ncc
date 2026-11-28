//! Scalar replacement of aggregates: a struct or tuple local that is built from a literal and
//! only ever used through its fields becomes one local per field.
//!
//! `let p = P{.x = a, .y = b}` becomes `let p_x = a` and `let p_y = b`, reads of `p.x` read
//! `p_x`, and stores to `p.x` (or to `p.x.z`) store to `p_x`. The literal's fields are
//! evaluated in the same order, so nothing observable changes. A local qualifies when it is
//! not shared (captured, boxed or a parameter), each of its declarations and whole assignments
//! is a literal, and every other use of it is a field read or a field store: a local read
//! whole, or assigned anything but a literal, is left alone. `p = P{.x = a, .y = b}` stores
//! `a` and `b` into `p_x` and `p_y` once both are evaluated, through a temporary for a field
//! that a later one reads or that a later one may jump away from. Copy propagation and folding then see the fields as plain locals, and nested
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
        SK::Assign(Place::Var(VarRef::Local(l)), e) => {
            let ok = literal_items(e)
                .is_some_and(|items| cands.get(l).is_some_and(|fs| fs.len() == items.len()));
            if !ok {
                bad.insert(*l);
            }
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
    let locals = &mut p.funcs[f].locals;
    util::each_block_mut(&mut body, &mut |b| expand(b, &map, locals));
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

/// `let l = T{a, b}` → `let l_0 = a`, `let l_1 = b`; `l = T{a, b}` → `l_0 = a`, `l_1 = b`,
/// with a temporary for a field stored before a later one is evaluated that reads it or may
/// jump.
fn expand(b: &mut Block, map: &HashMap<LocalId, Vec<LocalId>>, locals: &mut Vec<Local>) {
    if !b.stmts.iter().any(|s| {
        matches!(s.kind, SK::Let(Some(VarRef::Local(l)), _)
            | SK::Assign(Place::Var(VarRef::Local(l)), _) if map.contains_key(&l))
    }) {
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
            SK::Assign(Place::Var(VarRef::Local(l)), init) if map.contains_key(&l) => {
                let (EK::Struct(items) | EK::Tuple(items)) = init.kind else {
                    unreachable!()
                };
                let ids = &map[&l];
                // whether the store into field `i` must wait for the later fields
                let wait: Vec<bool> = (0..items.len())
                    .map(|i| {
                        items[i + 1..]
                            .iter()
                            .any(|x| reads_local(x, ids[i]) || may_jump(x))
                    })
                    .collect();
                // the stores that wait, once all fields are evaluated
                let mut stores = vec![];
                for ((item, id), wait) in items.into_iter().zip(ids).zip(wait) {
                    let store = |e| Stmt {
                        kind: SK::Assign(Place::Var(VarRef::Local(*id)), e),
                        span: s.span,
                    };
                    if wait {
                        locals.push(Local {
                            name: format!("{}_new", locals[*id].name),
                            ty: item.ty,
                            mutable: false,
                            kind: LocalKind::Normal,
                            boxed: false,
                        });
                        let t = locals.len() - 1;
                        let (ty, span) = (item.ty, item.span);
                        out.push(Stmt {
                            kind: SK::Let(Some(VarRef::Local(t)), item),
                            span: s.span,
                        });
                        stores.push(store(Expr::new(EK::Var(VarRef::Local(t)), ty, span)));
                    } else {
                        out.push(store(item));
                    }
                }
                out.extend(stores);
            }
            kind => out.push(Stmt { kind, span: s.span }),
        }
    }
    b.stmts = out;
}

/// Whether `e` reads local `l`.
fn reads_local(e: &Expr, l: LocalId) -> bool {
    let mut found = false;
    flow::visit_expr(e, &mut |x| {
        found |= matches!(x.kind, EK::Var(VarRef::Local(y)) if y == l)
    });
    found
}

/// Whether evaluating `e` may leave it other than by giving its value or panicking.
fn may_jump(e: &Expr) -> bool {
    let mut found = false;
    flow::visit_expr(e, &mut |x| {
        found |= matches!(
            x.kind,
            EK::If(_) | EK::Catch(..) | EK::Else(..) | EK::Try(_)
        );
    });
    found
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
