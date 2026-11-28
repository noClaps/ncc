//! Common subexpression elimination and loop-invariant code motion.
//!
//! Both work on *value expressions*: expressions of a primitive type (integers, floats,
//! booleans, characters) built only from literals, variables that no other code can change,
//! arithmetic, comparisons, conversions between numbers, lengths, fields and array indexing.
//! Such an expression gives the same value wherever the variables it reads have not changed,
//! and has no effect besides perhaps panicking.
//!
//! - *CSE*: within a block, when a value expression is evaluated again before any variable it
//!   reads changes, the first evaluation is bound to a fresh local (`EK::Bind`, at the point
//!   where it happens, so any panic stays where it was) and the later ones read the local.
//!   Only positions that always run when their statement does are considered.
//! - *LICM*: a value expression in a loop whose variables the loop does not change is
//!   computed once, before the loop: when it cannot panic (it may then run although the loop
//!   does not), or when the loop's condition always evaluates it first, after nothing that
//!   may panic (an operation whose check range analysis dropped cannot).

use std::collections::HashMap;
use std::fmt::Write;

use crate::ast::BinOp;
use crate::tir::*;
use crate::types::{BOOL, BYTE, CHAR, FLOAT, INT, TyKind, UINT};

use super::util::{self, Writes};

pub fn run(p: &mut Program) -> bool {
    let mut changed = false;
    // spawned tasks may change globals at any time
    let mut spawns = false;
    crate::check::flow::visit_program(p, &mut |e| spawns |= matches!(e.kind, EK::Async(..)));
    for f in 0..p.funcs.len() {
        let mut body = std::mem::take(&mut p.funcs[f].body);
        let mut locals = std::mem::take(&mut p.funcs[f].locals);
        let mut cx = Cse {
            p,
            locals: &mut locals,
            globals: !spawns,
            changed: false,
        };
        util::each_block_mut(&mut body, &mut |b| cx.licm(b));
        util::each_block_mut(&mut body, &mut |b| cx.cse(b));
        changed |= cx.changed;
        p.funcs[f].body = body;
        p.funcs[f].locals = locals;
    }
    changed
}

struct Cse<'a> {
    p: &'a Program,
    locals: &'a mut Vec<Local>,
    /// mutable globals may be read: they change only by assignments and calls
    globals: bool,
    changed: bool,
}

/// Decisions of the counting pass, replayed by the rewriting pass in the same order.
#[derive(Clone, Copy)]
enum Seen {
    First(usize),
    Again(usize),
}

impl Cse<'_> {
    fn prim(&self, t: crate::types::TyId) -> bool {
        let b = self.p.types.base(t);
        matches!(b, BOOL | BYTE | INT | UINT | FLOAT | CHAR)
            || matches!(self.p.types.kind(b), TyKind::Enum(_)) && !self.p.types.enum_has_payload(b)
    }

    fn var_ok(&self, v: VarRef) -> bool {
        match v {
            VarRef::Local(l) => {
                let loc = &self.locals[l];
                loc.unshared() || matches!(loc.kind, LocalKind::CapVal(_))
            }
            VarRef::Global(g) => self.globals || !self.p.globals[g].mutable,
        }
    }

    /// Whether the key `k` reads a mutable global, which calls may change.
    fn reads_mutable(&self, k: &str) -> bool {
        k.match_indices("Global(").any(|(i, m)| {
            let rest = &k[i + m.len()..];
            let n: usize = rest[..rest.find(')').unwrap()].parse().unwrap();
            self.p.globals[n].mutable
        })
    }

    /// A canonical text for a value expression, or `None` when `e` is not one.
    fn key(&self, e: &Expr) -> Option<String> {
        let mut s = String::new();
        self.key_into(e, &mut s)?;
        Some(s)
    }

    fn key_into(&self, e: &Expr, s: &mut String) -> Option<()> {
        let _ = write!(s, "{}:", e.ty);
        match &e.kind {
            EK::Lit(l) => {
                let _ = write!(s, "{l:?}");
            }
            EK::Var(v) if self.var_ok(*v) => {
                let _ = write!(s, "{v:?}");
            }
            EK::Unary(op, a) => {
                let _ = write!(s, "({op:?} ");
                self.key_into(a, s)?;
                s.push(')');
            }
            EK::Binary(op, a, b) if !matches!(op, BinOp::Concat | BinOp::In) && self.prim(a.ty) => {
                let _ = write!(s, "({op:?} ");
                self.key_into(a, s)?;
                s.push(' ');
                self.key_into(b, s)?;
                s.push(')');
            }
            EK::Cast(a) if self.prim(a.ty) && self.prim(e.ty) => {
                s.push_str("(as ");
                self.key_into(a, s)?;
                s.push(')');
            }
            EK::Unchecked(a) => {
                s.push_str("(u ");
                self.key_into(a, s)?;
                s.push(')');
            }
            EK::Len(a) if matches!(a.kind, EK::Var(_)) => {
                s.push_str("(len ");
                self.key_into(a, s)?;
                s.push(')');
            }
            EK::Field(a, i) | EK::TupleIndex(a, i) if matches!(a.kind, EK::Var(_)) => {
                let _ = write!(s, "(.{i} ");
                self.key_into(a, s)?;
                s.push(')');
            }
            EK::Index(a, i)
                if matches!(a.kind, EK::Var(_))
                    && matches!(
                        self.p.types.kind(self.p.types.base(a.ty)),
                        TyKind::Array(_) | TyKind::Fixed(..)
                    ) =>
            {
                s.push_str("(at ");
                self.key_into(a, s)?;
                s.push(' ');
                self.key_into(i, s)?;
                s.push(')');
            }
            _ => return None,
        }
        Some(())
    }

    /// A value expression worth binding: of a primitive type and more than a variable read.
    fn candidate(&self, e: &Expr) -> Option<String> {
        if !self.prim(e.ty) || cheap(e) {
            return None;
        }
        self.key(e)
    }

    fn fresh(&mut self, ty: crate::types::TyId) -> LocalId {
        self.locals.push(Local {
            name: "cse".into(),
            ty,
            mutable: false,
            kind: LocalKind::Normal,
            boxed: false,
        });
        self.locals.len() - 1
    }

    // ------------------------------------------------------------ CSE

    fn cse(&mut self, b: &mut Block) {
        // counting pass
        let mut seen = vec![];
        let mut counts: Vec<usize> = vec![];
        {
            let mut live: HashMap<String, usize> = HashMap::new();
            for s in &b.stmts {
                self.kill_nested(s, &mut live);
                if let Some(es) = own_unconditional(s) {
                    for e in es {
                        self.count(e, &mut live, &mut seen, &mut counts);
                    }
                }
                self.kill_target(s, &mut live);
            }
        }
        if !counts.iter().any(|&c| c > 1) {
            return;
        }
        // rewriting pass
        let mut locals: Vec<Option<LocalId>> = vec![None; counts.len()];
        let mut it = seen.into_iter();
        for s in &mut b.stmts {
            if let Some(es) = own_unconditional_mut(s) {
                for e in es {
                    self.rewrite(e, &mut it, &counts, &mut locals);
                }
            }
        }
    }

    fn count(
        &self,
        e: &Expr,
        live: &mut HashMap<String, usize>,
        seen: &mut Vec<Seen>,
        counts: &mut Vec<usize>,
    ) {
        if let Some(k) = self.candidate(e) {
            if let Some(&g) = live.get(&k) {
                counts[g] += 1;
                seen.push(Seen::Again(g));
                return;
            }
            let g = counts.len();
            counts.push(1);
            live.insert(k, g);
            seen.push(Seen::First(g));
        }
        for c in unconditional_children(e) {
            self.count(c, live, seen, counts);
        }
        if matches!(e.kind, EK::Call(..) | EK::Await(_)) {
            live.retain(|k, _| !self.reads_mutable(k));
        }
    }

    fn rewrite(
        &mut self,
        e: &mut Expr,
        it: &mut impl Iterator<Item = Seen>,
        counts: &[usize],
        locals: &mut [Option<LocalId>],
    ) {
        if self.candidate(e).is_some() {
            match it.next().unwrap() {
                Seen::Again(g) => {
                    if counts[g] > 1 {
                        e.kind = EK::Var(VarRef::Local(locals[g].unwrap()));
                        self.changed = true;
                    }
                    return;
                }
                Seen::First(g) => {
                    for c in unconditional_children_mut(e) {
                        self.rewrite(c, it, counts, locals);
                    }
                    if counts[g] > 1 {
                        let l = self.fresh(e.ty);
                        locals[g] = Some(l);
                        let inner = std::mem::replace(e, Expr::new(EK::None, e.ty, e.span));
                        *e = Expr::new(EK::Bind(l, Box::new(inner)), e.ty, e.span);
                        self.changed = true;
                    }
                    return;
                }
            }
        }
        for c in unconditional_children_mut(e) {
            self.rewrite(c, it, counts, locals);
        }
    }

    /// Forget the expressions reading variables that the nested code of `s` may change. Its
    /// own expressions run after that, so this errs on the safe side.
    fn kill_nested(&self, s: &Stmt, live: &mut HashMap<String, usize>) {
        let simple = own_unconditional(s).is_some() && !crate::check::flow::has_nested_blocks(s);
        if simple {
            return;
        }
        let w = Writes::of_stmt(s);
        live.retain(|k, _| {
            !w.vars.iter().any(|v| mentions(k, *v)) && !(w.calls && self.reads_mutable(k))
        });
    }

    /// Forget the expressions reading the variables that `s` stores to.
    fn kill_target(&self, s: &Stmt, live: &mut HashMap<String, usize>) {
        let w = Writes::of_stmt(s);
        live.retain(|k, _| {
            !w.vars.iter().any(|v| mentions(k, *v)) && !(w.calls && self.reads_mutable(k))
        });
    }

    // ------------------------------------------------------------ LICM

    fn licm(&mut self, b: &mut Block) {
        let mut out = Vec::with_capacity(b.stmts.len());
        for mut s in std::mem::take(&mut b.stmts) {
            if matches!(s.kind, SK::While { .. } | SK::For { .. }) {
                for (l, e) in self.hoist(&mut s) {
                    out.push(Stmt {
                        span: e.span,
                        kind: SK::Let(Some(VarRef::Local(l)), e),
                    });
                }
            }
            out.push(s);
        }
        b.stmts = out;
    }

    /// Move the invariant value expressions out of the loop `s`: the new locals and the
    /// expressions to initialise them with.
    fn hoist(&mut self, s: &mut Stmt) -> Vec<(LocalId, Expr)> {
        let w = Writes::of_stmt(s);
        let invariant = |k: &str| {
            !w.vars.iter().any(|v| mentions(k, *v)) && !(w.calls && self.reads_mutable(k))
        };
        // candidates, outermost first: (key, expression)
        let mut found: Vec<(String, Expr)> = vec![];
        let mut add = |k: String, e: &Expr| {
            if !found.iter().any(|(x, _)| *x == k) {
                found.push((k, e.clone()));
            }
        };
        if let SK::While { cond, .. } = &s.kind {
            // the condition runs at least once, before anything else in the loop
            self.collect_first(cond, &invariant, &mut add);
        }
        let body = s.body().unwrap();
        for st in &body.stmts {
            for e in st.own_exprs() {
                self.collect(e, false, &invariant, &mut add);
            }
            self.collect_nested(st, &invariant, &mut add);
        }
        if let SK::While { cond, .. } = &s.kind {
            self.collect(cond, false, &invariant, &mut add);
        }
        // `for` evaluates what it iterates once, before the loop
        if let SK::For { iter, .. } = &s.kind {
            self.collect(iter, false, &invariant, &mut add);
        }
        let mut out = vec![];
        for (k, e) in found {
            let l = self.fresh(e.ty);
            let to = Expr::new(EK::Var(VarRef::Local(l)), e.ty, e.span);
            replace_key_stmt(self, s, &k, &to);
            out.push((l, e));
            self.changed = true;
        }
        out
    }

    /// Collect the invariant candidates of a loop condition that run before anything with an
    /// effect: hoisted in order, any panic among them happens first anyway. Returns whether
    /// all of `e` is such code, so that what follows it may be collected too.
    fn collect_first(
        &self,
        e: &Expr,
        invariant: &dyn Fn(&str) -> bool,
        add: &mut dyn FnMut(String, &Expr),
    ) -> bool {
        if let Some(k) = self.candidate(e)
            && invariant(&k)
        {
            add(k, e);
            return true;
        }
        // an operation whose check was dropped cannot panic where it is
        if let EK::Unchecked(x) = &e.kind {
            for c in unconditional_children(x) {
                if !self.collect_first(c, invariant, add) {
                    return false;
                }
            }
            return unconditional_children(x).len() == count_children(x);
        }
        for c in unconditional_children(e) {
            if !self.collect_first(c, invariant, add) {
                return false;
            }
        }
        // the node itself runs after its children
        let mut kids_only = e.clone();
        kids_only.for_each_child_mut(&mut |c| c.kind = EK::Lit(Lit::Bool(true)));
        unconditional_children(e).len() == count_children(e) && crate::dce::pure(self.p, &kids_only)
    }

    /// Collect invariant candidates anywhere in `e` that cannot panic.
    fn collect(
        &self,
        e: &Expr,
        first: bool,
        invariant: &dyn Fn(&str) -> bool,
        add: &mut dyn FnMut(String, &Expr),
    ) {
        let _ = first;
        if let Some(k) = self.candidate(e)
            && invariant(&k)
            && speculatable(self.p, e)
        {
            add(k, e);
            return;
        }
        {
            e.for_each_child(&mut |c| self.collect(c, false, invariant, add));
            if let EK::If(i) = &e.kind {
                for pt in i.arms.iter().flat_map(|a| &a.patterns) {
                    pt.for_each_expr(&mut |x| self.collect(x, false, invariant, add));
                }
            }
            for b in crate::check::flow::nested_blocks(e) {
                for s in &b.stmts {
                    for x in s.own_exprs() {
                        self.collect(x, false, invariant, add);
                    }
                    self.collect_nested(s, invariant, add);
                }
            }
        }
    }

    fn collect_nested(
        &self,
        s: &Stmt,
        invariant: &dyn Fn(&str) -> bool,
        add: &mut dyn FnMut(String, &Expr),
    ) {
        if let Some(b) = s.body() {
            for s in &b.stmts {
                for x in s.own_exprs() {
                    self.collect(x, false, invariant, add);
                }
                self.collect_nested(s, invariant, add);
            }
        }
    }
}

/// Whether the expression key `k` reads `v`.
fn mentions(k: &str, v: VarRef) -> bool {
    // keys write variables as `Local(n)` or `Global(n)`, closed by the parenthesis
    k.contains(&format!("{v:?}"))
}

/// Whether `e` can run anywhere, even where it would not have: it cannot panic. An operation
/// whose check was dropped (`EK::Unchecked`) is proven safe only where it is, so it counts
/// as checked.
fn speculatable(p: &Program, e: &Expr) -> bool {
    fn strip(e: &mut Expr) {
        e.for_each_child_mut(&mut strip);
        // division by a constant other than 0 and -1 is safe wherever it runs
        if let EK::Unchecked(x) = &e.kind
            && let EK::Binary(BinOp::Div | BinOp::Mod, _, d) = &x.kind
            && matches!(d.kind, EK::Lit(Lit::Int(n)) if n != 0 && n != -1)
                | matches!(d.kind, EK::Lit(Lit::UInt(n)) if n != 0)
                | matches!(d.kind, EK::Lit(Lit::Byte(n)) if n != 0)
        {
            return;
        }
        if let EK::Unchecked(x) = &mut e.kind {
            let x = std::mem::replace(&mut **x, Expr::new(EK::None, e.ty, e.span));
            *e = x;
        }
    }
    let mut e = e.clone();
    strip(&mut e);
    crate::dce::pure(p, &e)
}

fn count_children(e: &Expr) -> usize {
    let mut n = 0;
    e.for_each_child(&mut |_| n += 1);
    n
}

fn cheap(e: &Expr) -> bool {
    match &e.kind {
        EK::Lit(_) | EK::Var(_) => true,
        EK::Len(a) | EK::Field(a, _) | EK::TupleIndex(a, _) | EK::Unchecked(a) => cheap(a),
        EK::Unary(_, a) => matches!(a.kind, EK::Lit(_)),
        _ => false,
    }
}

/// The expressions of a statement in which CSE looks, in evaluation order; `None` for
/// statements whose evaluation the C backend wraps in a block of its own.
fn own_unconditional(s: &Stmt) -> Option<Vec<&Expr>> {
    match &s.kind {
        SK::Let(_, e)
        | SK::Expr(e)
        | SK::Assign(Place::Var(_), e)
        | SK::Return(Some(e))
        | SK::Throw(e)
        | SK::Break(_, Some(e))
        | SK::Assert(e) => Some(vec![e]),
        _ => None,
    }
}

fn own_unconditional_mut(s: &mut Stmt) -> Option<Vec<&mut Expr>> {
    match &mut s.kind {
        SK::Let(_, e)
        | SK::Expr(e)
        | SK::Assign(Place::Var(_), e)
        | SK::Return(Some(e))
        | SK::Throw(e)
        | SK::Break(_, Some(e))
        | SK::Assert(e) => Some(vec![e]),
        _ => None,
    }
}

/// The children of `e` that are always evaluated when it is, in evaluation order, and that
/// the C backend evaluates in the enclosing C block.
fn unconditional_children(e: &Expr) -> Vec<&Expr> {
    match &e.kind {
        EK::Unary(_, a)
        | EK::Cast(a)
        | EK::ToStr(a)
        | EK::Field(a, _)
        | EK::TupleIndex(a, _)
        | EK::Len(a)
        | EK::Some(a)
        | EK::Retype(a)
        | EK::Try(a)
        | EK::Unchecked(a) => vec![a],
        EK::Binary(BinOp::And | BinOp::Or, a, _) => vec![a],
        EK::Binary(_, a, b) => vec![a, b],
        EK::Index(a, i) if !has_dollar(i) => vec![a, i],
        EK::Index(a, _) => vec![a],
        EK::Call(Callee::Value(f), xs) => std::iter::once(&**f).chain(xs).collect(),
        EK::Call(_, xs)
        | EK::Print(_, _, xs)
        | EK::Format(xs)
        | EK::Tuple(xs)
        | EK::Array(xs)
        | EK::Struct(xs)
        | EK::Variant(_, xs) => xs.iter().collect(),
        _ => vec![],
    }
}

fn unconditional_children_mut(e: &mut Expr) -> Vec<&mut Expr> {
    match &mut e.kind {
        EK::Unary(_, a)
        | EK::Cast(a)
        | EK::ToStr(a)
        | EK::Field(a, _)
        | EK::TupleIndex(a, _)
        | EK::Len(a)
        | EK::Some(a)
        | EK::Retype(a)
        | EK::Try(a)
        | EK::Unchecked(a) => vec![a],
        EK::Binary(BinOp::And | BinOp::Or, a, _) => vec![a],
        EK::Binary(_, a, b) => vec![a, b],
        EK::Index(a, i) => {
            if has_dollar(i) {
                vec![a]
            } else {
                vec![a, i]
            }
        }
        EK::Call(Callee::Value(f), xs) => std::iter::once(&mut **f).chain(xs).collect(),
        EK::Call(_, xs)
        | EK::Print(_, _, xs)
        | EK::Format(xs)
        | EK::Tuple(xs)
        | EK::Array(xs)
        | EK::Struct(xs)
        | EK::Variant(_, xs) => xs.iter_mut().collect(),
        _ => vec![],
    }
}

fn has_dollar(e: &Expr) -> bool {
    let mut found = false;
    crate::check::flow::visit_expr(e, &mut |x| found |= matches!(x.kind, EK::Dollar));
    found
}

/// Replace every expression with key `k` in the loop statement `s` by `to`.
fn replace_key_stmt(cx: &Cse, s: &mut Stmt, k: &str, to: &Expr) {
    for e in s.own_exprs_mut() {
        replace_key(cx, e, k, to);
    }
    if let Some(b) = s.body_mut() {
        for s in &mut b.stmts {
            replace_key_stmt(cx, s, k, to);
        }
    }
}

fn replace_key(cx: &Cse, e: &mut Expr, k: &str, to: &Expr) {
    if cx.candidate(e).as_deref() == Some(k) {
        let span = e.span;
        *e = to.clone();
        e.span = span;
        return;
    }
    e.for_each_child_mut(&mut |c| replace_key(cx, c, k, to));
    if let EK::If(i) = &mut e.kind {
        for arm in &mut i.arms {
            for pt in &mut arm.patterns {
                pt.for_each_expr_mut(&mut |x| replace_key(cx, x, k, to));
            }
        }
    }
    for b in crate::check::flow::nested_blocks_mut(e) {
        for s in &mut b.stmts {
            replace_key_stmt(cx, s, k, to);
        }
    }
}
