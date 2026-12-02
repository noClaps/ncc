//! Function inlining on the typed IR.
//!
//! Every direct call of a function that is not recursive (directly or through other
//! functions) is replaced by the function's body, whatever its size. The body becomes a
//! labelled `if` with a single arm: the parameters are bound to the arguments by `let`s at its
//! start (keeping the order in which the arguments are evaluated) and each `return` becomes a
//! `break` out of that `if` with the returned value. Its locals and jump targets are copied
//! into the caller under fresh ids.
//!
//! A function that can throw is only inlined where its call is `try`'d: an error thrown in the
//! body then leaves the caller, exactly as `try` passes it on. Functions that capture
//! variables or contain nested functions are not inlined: their closures refer to the locals
//! of the function they were declared in.
//!
//! Functions are processed callees first, so inlined bodies are inlined themselves already.
//! A caller stops growing at `MAX_SIZE` nodes so that a pathological program (a chain of
//! functions each calling the next twice) cannot grow without bounds.

use std::collections::HashMap;

use crate::tir::*;
use crate::types::{NEVER, TyKind};

/// Largest caller (in expression and statement nodes) that calls are still inlined into.
const MAX_SIZE: usize = 200_000;

pub fn run(p: &mut Program) -> bool {
    resolve_fn_refs(p);
    let n = p.funcs.len();
    let calls: Vec<Vec<FuncId>> = p.funcs.iter().map(|f| direct_calls(&f.body)).collect();
    let recursive = recursive(&calls);
    let inlinable: Vec<bool> = (0..n)
        .map(|f| !recursive[f] && f != p.main && can_inline(&p.funcs[f]))
        .collect();
    let mut next_jump = max_jump(p) + 1;
    let mut changed = false;
    for f in post_order(&calls, n) {
        if !calls[f].iter().any(|&g| inlinable[g]) {
            continue;
        }
        let mut body = std::mem::take(&mut p.funcs[f].body);
        let mut locals = std::mem::take(&mut p.funcs[f].locals);
        let mut size = block_size(&body);
        let mut cx = Inliner {
            p,
            inlinable: &inlinable,
            locals: &mut locals,
            next_jump: &mut next_jump,
            size: &mut size,
            changed: false,
        };
        cx.block(&mut body);
        changed |= cx.changed;
        p.funcs[f].body = body;
        p.funcs[f].locals = locals;
    }
    changed
}

/// Calls of a top-level function through its value (`f` passed as `fn` then called directly
/// where it is known) become direct calls.
fn resolve_fn_refs(p: &mut Program) {
    for f in &mut p.funcs {
        super::util::rewrite_exprs_post_block(&mut f.body, &mut |e| {
            if let EK::Call(c @ Callee::Value(_), _) = &mut e.kind
                && let Callee::Value(v) = c
                && let EK::FnRef(f) = v.kind
            {
                *c = Callee::Direct(f);
            }
        });
    }
}

fn direct_calls(b: &Block) -> Vec<FuncId> {
    let mut out = vec![];
    crate::check::flow::visit_block(b, &mut |e| {
        if let EK::Call(Callee::Direct(g), _) = e.kind {
            out.push(g);
        }
    });
    out.sort_unstable();
    out.dedup();
    out
}

/// Per function, whether it can reach itself through direct calls.
fn recursive(calls: &[Vec<FuncId>]) -> Vec<bool> {
    let n = calls.len();
    let mut out = vec![false; n];
    for (f, r) in out.iter_mut().enumerate() {
        // whether `f` is reachable from its own callees
        let mut seen = vec![false; n];
        let mut work: Vec<FuncId> = calls[f].clone();
        while let Some(g) = work.pop() {
            if g == f {
                *r = true;
                break;
            }
            if !std::mem::replace(&mut seen[g], true) {
                work.extend(&calls[g]);
            }
        }
    }
    out
}

/// Functions ordered so that each comes after the functions it calls (cycles broken anywhere).
fn post_order(calls: &[Vec<FuncId>], n: usize) -> Vec<FuncId> {
    let mut out = Vec::with_capacity(n);
    let mut state = vec![0u8; n];
    for root in 0..n {
        if state[root] != 0 {
            continue;
        }
        // iterative DFS: (function, next callee index)
        let mut stack = vec![(root, 0)];
        state[root] = 1;
        while let Some(&mut (f, ref mut i)) = stack.last_mut() {
            if let Some(&g) = calls[f].get(*i) {
                *i += 1;
                if state[g] == 0 {
                    state[g] = 1;
                    stack.push((g, 0));
                }
            } else {
                state[f] = 2;
                out.push(f);
                stack.pop();
            }
        }
    }
    out
}

fn can_inline(f: &Func) -> bool {
    if !f.captures.is_empty() || f.self_local.is_some() {
        return false;
    }
    let mut ok = true;
    crate::check::flow::visit_block(&f.body, &mut |e| {
        // nested functions capture this function's locals by their ids
        ok &= !matches!(e.kind, EK::Closure(_));
    });
    ok && f.locals.iter().all(|l| !l.boxed)
}

fn max_jump(p: &Program) -> JumpId {
    let mut m = 0;
    for f in &p.funcs {
        Remap::jumps_in(&f.body, &mut |id| m = m.max(id));
    }
    m
}

fn block_size(b: &Block) -> usize {
    let mut n = 0;
    crate::check::flow::visit_block_stmts(b, &mut |_| n += 1);
    crate::check::flow::visit_block(b, &mut |_| n += 1);
    n
}

struct Inliner<'a> {
    p: &'a Program,
    inlinable: &'a [bool],
    locals: &'a mut Vec<Local>,
    next_jump: &'a mut JumpId,
    size: &'a mut usize,
    changed: bool,
}

impl Inliner<'_> {
    fn block(&mut self, b: &mut Block) {
        super::util::rewrite_exprs_post_block(b, &mut |e| {
            if let Some(x) = self.inline(e) {
                *e = x;
                self.changed = true;
            }
        });
    }

    /// The inlined form of `e` when it is an inlinable call (or a `try` of one).
    fn inline(&mut self, e: &Expr) -> Option<Expr> {
        let (call, tried) = match &e.kind {
            EK::Try(x) => (&**x, true),
            _ => (e, false),
        };
        let EK::Call(Callee::Direct(g), args) = &call.kind else {
            return None;
        };
        let g = *g;
        if !self.inlinable[g] {
            return None;
        }
        let callee = &self.p.funcs[g];
        // a throwing function is inlined only into a `try`, which passes its errors on
        let throws = matches!(self.p.types.kind(callee.ret), TyKind::ErrU(_));
        if throws != tried {
            return None;
        }
        if args.iter().any(|a| a.ty == NEVER)
            || args
                .iter()
                .zip(&callee.params)
                .any(|(a, &pl)| a.ty != callee.locals[pl].ty)
        {
            return None;
        }
        let grow = block_size(&callee.body) + args.len();
        if *self.size + grow > MAX_SIZE {
            return None;
        }
        *self.size += grow;
        // the locals and jump targets of the callee, renumbered into the caller
        let base = self.locals.len();
        self.locals.extend(callee.locals.iter().map(|l| Local {
            kind: match l.kind {
                LocalKind::Param => LocalKind::Normal,
                k => k,
            },
            ..l.clone()
        }));
        let id = self.fresh_jump();
        let mut body = callee.body.clone();
        let mut jumps = HashMap::new();
        Remap::jumps_in(&body, &mut |j| {
            jumps.entry(j).or_insert(0);
        });
        for v in jumps.values_mut() {
            *v = self.fresh_jump();
        }
        let mut r = Remap {
            base,
            jumps: &jumps,
            ret: id,
        };
        r.block(&mut body);
        let mut stmts: Vec<Stmt> = args
            .iter()
            .zip(&callee.params)
            .map(|(a, &pl)| Stmt {
                kind: SK::Let(Some(VarRef::Local(base + pl)), a.clone()),
                span: a.span,
            })
            .collect();
        stmts.append(&mut body.stmts);
        Some(Expr::new(
            EK::If(Box::new(If {
                id,
                scrutinee: None,
                arms: vec![Arm {
                    patterns: vec![Pat::Wild],
                    body: Block { stmts },
                }],
            })),
            e.ty,
            e.span,
        ))
    }

    fn fresh_jump(&mut self) -> JumpId {
        let j = *self.next_jump;
        *self.next_jump += 1;
        j
    }
}

/// Renumbers a copied function body for the function it is inlined into: locals are moved up
/// by `base`, jump targets mapped through `jumps`, and `return`s become `break`s out of `ret`.
struct Remap<'a> {
    base: LocalId,
    jumps: &'a HashMap<JumpId, JumpId>,
    ret: JumpId,
}

impl Remap<'_> {
    /// Apply `f` to every jump target defined in `b` (not to `break` and `continue`).
    fn jumps_in(b: &Block, f: &mut dyn FnMut(JumpId)) {
        crate::check::flow::visit_block_stmts(b, &mut |s| {
            if let SK::While { id, .. } | SK::For { id, .. } | SK::Lock { id, .. } = s.kind {
                f(id);
            }
        });
        crate::check::flow::visit_block(b, &mut |e| match &e.kind {
            EK::If(i) => f(i.id),
            EK::Catch(_, _, _, id) | EK::Else(_, Fallback::Block(_, id)) => f(*id),
            _ => {}
        });
    }

    fn local(&self, l: &mut LocalId) {
        *l += self.base;
    }

    fn var(&self, v: &mut VarRef) {
        if let VarRef::Local(l) = v {
            self.local(l);
        }
    }

    fn jump(&self, j: &mut JumpId) {
        *j = self.jumps[j];
    }

    fn block(&mut self, b: &mut Block) {
        for s in &mut b.stmts {
            self.stmt(s);
        }
    }

    fn stmt(&mut self, s: &mut Stmt) {
        if let SK::Return(v) = &mut s.kind {
            s.kind = SK::Break(self.ret, v.take());
        }
        match &mut s.kind {
            SK::Let(Some(v), _) => self.var(v),
            SK::Destructure(ts, _) => {
                for (v, _, _) in ts {
                    if let Some(v) = v {
                        self.var(v);
                    }
                }
            }
            SK::Assign(pl, _) => self.place(pl),
            SK::Break(id, _) if *id != self.ret => self.jump(id),
            SK::Continue(id) => self.jump(id),
            SK::While { id, .. } => self.jump(id),
            SK::For { id, var, .. } => {
                self.jump(id);
                self.local(var);
            }
            SK::Lock { id, alias, .. } => {
                self.jump(id);
                self.local(alias);
            }
            _ => {}
        }
        for e in s.own_exprs_mut() {
            self.expr(e);
        }
        if let Some(b) = s.body_mut() {
            self.block(b);
        }
    }

    /// The variable of a place; its index expressions are renumbered with the statement's.
    fn place(&self, p: &mut Place) {
        match p {
            Place::Var(v) => self.var(v),
            Place::Field(b, _) | Place::TupleIndex(b, _) | Place::Index(b, _, _) => self.place(b),
        }
    }

    fn expr(&mut self, e: &mut Expr) {
        e.for_each_child_mut(&mut |c| self.expr(c));
        match &mut e.kind {
            EK::Var(v) => self.var(v),
            EK::Bind(l, _) => self.local(l),
            EK::If(i) => {
                self.jump(&mut i.id);
                for arm in &mut i.arms {
                    for pt in &mut arm.patterns {
                        self.pat(pt);
                    }
                    self.block(&mut arm.body);
                }
            }
            EK::Catch(_, l, b, id) => {
                if let Some(l) = l {
                    self.local(l);
                }
                self.jump(id);
                self.block(b);
            }
            EK::Else(_, Fallback::Block(b, id)) => {
                self.jump(id);
                self.block(b);
            }
            _ => {}
        }
    }

    fn pat(&mut self, p: &mut Pat) {
        match p {
            Pat::Wild => {}
            Pat::Bind(l) => self.local(l),
            Pat::Value(e) | Pat::Cond(e) => self.expr(e),
            Pat::Tuple(ps) | Pat::Struct(ps) | Pat::Array(ps) | Pat::Variant(_, ps) => {
                for p in ps {
                    self.pat(p);
                }
            }
        }
    }
}
