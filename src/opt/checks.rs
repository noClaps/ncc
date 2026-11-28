//! Range analysis, removing run-time checks that cannot fail.
//!
//! Each function is walked in evaluation order, tracking for its integer locals an interval
//! of the values they may hold, and facts `x < y` and `x < a.len` relating them to other
//! locals and to array lengths. Conditions of `while`, `if` and `assert`, and the operands of
//! `and` and `or`, narrow what is known where they hold; loops are run to a fixed point (with
//! widening, which stops a growing bound at `int`'s largest index first). An operation whose check is then proven to pass is wrapped in
//! `EK::Unchecked`, which the C backend writes as the plain C operation:
//!
//! - `+ - * / %` on `int`, `uint` and `byte` that cannot overflow or divide by zero;
//! - negation of an `int` that is not the smallest one;
//! - `@as` between `int` and `uint` of a value in range for both;
//! - indexing an array, or storing into one, with an index known to be in bounds; an `int`
//!   index known not to be negative becomes a `uint`, leaving only the upper bound to check.
//!
//! Array lengths are related to integers as well: `a.len == x + c` from a known length and a
//! known integer, kept through `x = x + k` and `a = a <> [..]`, and `y <= a.len` where a
//! condition gives `y <= x` for such an `x`. An array filled in a loop as it counts is then
//! known to be long enough after it. A known length also bounds indices directly. An index that passed its check, `a[x + k]`, gives
//! `x + k < a.len` (and `x + k >= 0`) from there on, so the same element is read or stored
//! again without a check, and `x + k` cannot overflow. `x - y` cannot overflow where
//! `y < x` (with `y` not negative, for `int`).
//!
//! Locals that no other code can change (not captured or aliased) are tracked, and globals
//! unless the program spawns tasks: what is known about a global is forgotten at each call
//! that may change it.

use std::collections::{HashMap, HashSet};

use crate::ast::{BinOp, UnOp};
use crate::tir::*;
use crate::types::{BOOL, BYTE, INT, TyKind, UINT};

use super::util::Writes;

type Iv = (i128, i128);

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Bound {
    Var(VarRef),
    Len(VarRef),
}

#[derive(Clone, PartialEq, Debug, Default)]
struct Env {
    /// intervals narrower than their variable's type
    iv: HashMap<VarRef, Iv>,
    /// `x < bound`
    lt: HashSet<(VarRef, Bound)>,
    /// known lengths of arrays
    alen: HashMap<VarRef, i128>,
    /// `a.len == x + c`, as `(a, x, c)`
    eq: HashSet<(VarRef, VarRef, i128)>,
    /// `x <= a.len`, as `(x, a)`
    le: HashSet<(VarRef, VarRef)>,
    /// `x + k < a.len` for `k >= 1`, as `(x, a, k)`, from indexing that passed its check
    off: HashSet<(VarRef, VarRef, i128)>,
}

/// What is known at a point: `None` where it cannot be reached.
type State = Option<Env>;

pub fn run(p: &mut Program) -> bool {
    let mut changed = false;
    // immutable globals bound to array literals, in the program entry
    let mut global_lens = HashMap::new();
    for s in &p.funcs[p.main].body.stmts {
        if let SK::Let(Some(v @ VarRef::Global(g)), e) = &s.kind
            && !p.globals[*g].mutable
            && let Some(n) = literal_len(e)
        {
            global_lens.insert(*v, n);
        }
    }
    // spawned tasks may change globals at any time
    let mut spawns = false;
    crate::check::flow::visit_program(p, &mut |e| spawns |= matches!(e.kind, EK::Async(..)));
    let gwrites = crate::eval::global_writes(p);
    for f in 0..p.funcs.len() {
        let mut body = std::mem::take(&mut p.funcs[f].body);
        let prog: &Program = p;
        let mut cx = Checks {
            p: prog,
            locals: &prog.funcs[f].locals,
            globals: !spawns,
            gwrites: &gwrites,
            lens: global_lens.clone(),
            rewrite: true,
            breaks: HashMap::new(),
            conts: HashMap::new(),
            changed: false,
        };
        let mut st = Some(Env::default());
        cx.block(&mut body, &mut st);
        changed |= cx.changed;
        p.funcs[f].body = body;
    }
    changed
}

fn ty_iv(t: crate::types::TyId) -> Option<Iv> {
    match t {
        INT => Some((i64::MIN as i128, i64::MAX as i128)),
        UINT => Some((0, u64::MAX as i128)),
        BYTE => Some((0, 255)),
        BOOL => Some((0, 1)),
        _ => None,
    }
}

const ANY: Iv = (i128::MIN / 4, i128::MAX / 4);

fn hull(a: Iv, b: Iv) -> Iv {
    (a.0.min(b.0), a.1.max(b.1))
}

fn within(r: Iv, t: Iv) -> bool {
    r.0 >= t.0 && r.1 <= t.1
}

fn clamp(r: Iv, t: Iv) -> Iv {
    (r.0.max(t.0), r.1.min(t.1))
}

fn join(a: State, b: State) -> State {
    match (a, b) {
        (None, x) | (x, None) => x,
        (Some(mut a), Some(b)) => {
            let keys: Vec<VarRef> = a.iv.keys().copied().collect();
            for k in keys {
                match b.iv.get(&k) {
                    Some(&r) => {
                        let h = hull(a.iv[&k], r);
                        a.iv.insert(k, h);
                    }
                    None => {
                        a.iv.remove(&k);
                    }
                }
            }
            a.lt.retain(|f| b.lt.contains(f));
            a.alen.retain(|k, n| b.alen.get(k) == Some(n));
            a.eq.retain(|f| b.eq.contains(f));
            a.le.retain(|f| b.le.contains(f));
            a.off.retain(|f| b.off.contains(f));
            Some(a)
        }
    }
}

fn join_into(slot: &mut State, s: State) {
    *slot = join(slot.take(), s);
}

/// `next` widened against `prev`: bounds that are still moving go to the type's limits.
fn widen(prev: &State, next: State) -> State {
    let (Some(prev), Some(mut next)) = (prev, next.clone()) else {
        return next;
    };
    next.iv.retain(|k, r| match prev.iv.get(k) {
        Some(p) => {
            if r.0 < p.0 || r.1 > p.1 {
                // dropping the entry falls back to the type's interval, which only loses
                // precision; keep the side that is stable
                // a moving bound stops first at the thresholds that indexing gives: no index
                // is negative, or above `int`'s largest less one
                let lo = match r.0 {
                    lo if lo >= p.0 => lo,
                    lo if lo >= 0 => 0,
                    _ => i128::MIN,
                };
                let hi = match r.1 {
                    hi if hi <= p.1 => hi,
                    hi if hi < i64::MAX as i128 => i64::MAX as i128 - 1,
                    hi if hi == i64::MAX as i128 => i64::MAX as i128,
                    _ => i128::MAX,
                };
                *r = (lo, hi);
            }
            true
        }
        None => false,
    });
    Some(next)
}

/// `e` without the conversions between `int` and `uint` and the dropped checks around it,
/// which leave its value unchanged where they pass.
fn value_of<'e>(ts: &crate::types::Types, e: &'e Expr) -> &'e Expr {
    match &e.kind {
        EK::Unchecked(x) => value_of(ts, x),
        EK::Cast(x) if matches!((ts.base(x.ty), ts.base(e.ty)), (INT, UINT) | (UINT, INT)) => {
            value_of(ts, x)
        }
        _ => e,
    }
}

/// `e` as a variable plus a constant, `x`, `x + k` or `x - k`.
fn offset_var(ts: &crate::types::Types, e: &Expr) -> Option<(VarRef, i128)> {
    let lit = |x: &Expr| match value_of(ts, x).kind {
        EK::Lit(Lit::Int(n)) => Some(n as i128),
        EK::Lit(Lit::UInt(n)) => Some(n as i128),
        _ => None,
    };
    let var = |x: &Expr| match value_of(ts, x).kind {
        EK::Var(v) => Some(v),
        _ => None,
    };
    match &value_of(ts, e).kind {
        EK::Var(v) => Some((*v, 0)),
        EK::Binary(BinOp::Add, a, b) => (var(a).zip(lit(b))).or_else(|| var(b).zip(lit(a))),
        EK::Binary(BinOp::Sub, a, b) => var(a).zip(lit(b).map(|n| -n)),
        _ => None,
    }
}

/// The length of an array literal.
fn literal_len(e: &Expr) -> Option<i128> {
    match &e.kind {
        EK::Array(xs) => Some(xs.len() as i128),
        EK::Retype(x) => literal_len(x),
        _ => None,
    }
}

struct Checks<'a> {
    p: &'a Program,
    locals: &'a [Local],
    /// globals are tracked
    globals: bool,
    /// per function, the globals it may change (`None`: any)
    gwrites: &'a [Option<HashSet<GlobalId>>],
    /// lengths of immutable variables bound to array literals
    lens: HashMap<VarRef, i128>,
    /// rewrite proven operations (off while a loop's fixed point is being found)
    rewrite: bool,
    /// states at the `break`s out of each construct
    breaks: HashMap<JumpId, State>,
    /// states at the `continue`s of each loop
    conts: HashMap<JumpId, State>,
    changed: bool,
}

impl Checks<'_> {
    fn var_ty(&self, v: VarRef) -> crate::types::TyId {
        match v {
            VarRef::Local(l) => self.locals[l].ty,
            VarRef::Global(g) => self.p.globals[g].ty,
        }
    }

    /// Whether no code but the function's own can change `v`, between calls for globals.
    fn stable(&self, v: VarRef) -> bool {
        match v {
            VarRef::Local(l) => self.locals[l].unshared(),
            VarRef::Global(g) => {
                (self.globals || !self.p.globals[g].mutable)
                    && !matches!(self.p.types.kind(self.p.globals[g].ty), TyKind::Mutex(_))
            }
        }
    }

    fn tracked(&self, v: VarRef) -> bool {
        self.stable(v) && ty_iv(self.p.types.base(self.var_ty(v))).is_some()
    }

    /// Forget the globals that a call of `c` may change.
    fn call(&self, c: Option<&Callee>, st: &mut State) {
        let Some(env) = st else { return };
        let which = match c {
            Some(Callee::Direct(f)) => self.gwrites[*f].as_ref(),
            _ => None,
        };
        let hit = |v: &VarRef| match (v, which) {
            (VarRef::Global(g), Some(w)) => w.contains(g),
            (VarRef::Global(g), None) => self.p.globals[*g].mutable,
            (VarRef::Local(_), _) => false,
        };
        env.iv.retain(|v, _| !hit(v));
        env.lt.retain(|(x, b)| {
            !hit(x)
                && match b {
                    Bound::Var(y) | Bound::Len(y) => !hit(y),
                }
        });
        env.alen.retain(|a, _| !hit(a));
        env.eq.retain(|(a, x, _)| !hit(a) && !hit(x));
        env.le.retain(|(x, a)| !hit(x) && !hit(a));
        env.off.retain(|(x, a, _)| !hit(x) && !hit(a));
    }

    /// The variable of an array whose length cannot change behind the analysis's back.
    fn len_var(&self, e: &Expr) -> Option<VarRef> {
        let EK::Var(v) = e.kind else { return None };
        let ok = self.stable(v);
        let arr = matches!(
            self.p.types.kind(self.p.types.base(e.ty)),
            TyKind::Array(_) | TyKind::Fixed(..)
        );
        (ok && arr).then_some(v)
    }

    /// Whether index `i` (in `ri`, not negative) is below the length of an array of type
    /// `bt`, the value of `base` when it is a variable; `None` when `bt` is no array.
    fn in_bounds(
        &self,
        bt: crate::types::TyId,
        base: Option<VarRef>,
        i: &Expr,
        ri: Iv,
        st: &State,
    ) -> Option<bool> {
        let fixed = match self.p.types.kind(self.p.types.base(bt)) {
            TyKind::Fixed(_, n) if *n < 1 << 40 => Some(*n as i128),
            TyKind::Array(_) => base.and_then(|v| self.lens.get(&v).copied()),
            _ => return None,
        };
        let arr = base.filter(|&v| self.stable(v));
        let by_fact = match (offset_var(&self.p.types, i), arr, st) {
            (Some((x, k)), Some(a), Some(env)) => {
                // `y` is at most the length
                let at_most = |y: VarRef| {
                    env.le.contains(&(y, a))
                        || env.eq.iter().any(|f| f.0 == a && f.1 == y && f.2 >= 0)
                };
                // `x + k` is below `a.len == x + c` when `k < c`, or after `x + k'` was, `k <= k'`
                env.eq.iter().any(|f| f.0 == a && f.1 == x && f.2 > k)
                    || env.off.iter().any(|f| f.0 == x && f.1 == a && f.2 >= k)
                    || k <= 0
                        && (env.lt.contains(&(x, Bound::Len(a)))
                            || env
                                .lt
                                .iter()
                                .any(|f| f.0 == x && matches!(f.1, Bound::Var(y) if at_most(y))))
            }
            _ => false,
        };
        // the length the array is known to have here
        let known = (arr.zip(st.as_ref())).and_then(|(a, env)| env.alen.get(&a).copied());
        Some(by_fact || fixed.or(known).is_some_and(|n| ri.1 < n))
    }

    /// Rewrite the `int` index `i`, proven not negative, as a `uint`, whose indexing checks
    /// only the upper bound.
    fn non_negative(&mut self, i: &mut Expr) {
        if !self.rewrite || self.p.types.base(i.ty) != INT {
            return;
        }
        let span = i.span;
        if let EK::Lit(Lit::Int(n)) = i.kind {
            *i = Expr::new(EK::Lit(Lit::UInt(n as u64)), UINT, span);
            self.changed = true;
            return;
        }
        let inner = std::mem::replace(i, Expr::new(EK::None, INT, span));
        let cast = Expr::new(EK::Cast(Box::new(inner)), UINT, span);
        *i = Expr::new(EK::Unchecked(Box::new(cast)), UINT, span);
        self.changed = true;
    }

    /// Whether `y <= x` is known for the variables `y` and `x`: `Some(true)` when `y < x`.
    fn ordered(&self, st: &State, y: &Expr, x: &Expr) -> Option<bool> {
        let env = st.as_ref()?;
        let (EK::Var(y), EK::Var(x)) = (
            &value_of(&self.p.types, y).kind,
            &value_of(&self.p.types, x).kind,
        ) else {
            return None;
        };
        if !self.tracked(*y) || !self.tracked(*x) {
            return None;
        }
        if y == x {
            return Some(false);
        }
        env.lt.contains(&(*y, Bound::Var(*x))).then_some(true)
    }

    /// Indexing array `a` with `i` passed its check (with `i` not negative): `i < a.len`
    /// holds from here on, until either changes.
    fn learn_index(&self, st: &mut State, a: VarRef, i: &Expr) {
        let Some(env) = st else { return };
        let Some((x, k)) = offset_var(&self.p.types, i) else {
            return;
        };
        if !self.tracked(x) || has_dollar(i) {
            return;
        }
        // `0 <= x + k < a.len <= int`'s largest
        let r = self.get(env, x);
        self.set(env, x, clamp(r, (-k, i64::MAX as i128 - 1 - k)));
        if k >= 0 {
            env.lt.insert((x, Bound::Len(a)));
        }
        if k >= 1 {
            env.off.insert((x, a, k));
        }
    }

    fn get(&self, env: &Env, l: VarRef) -> Iv {
        let t = ty_iv(self.p.types.base(self.var_ty(l))).unwrap_or(ANY);
        env.iv.get(&l).map_or(t, |&r| clamp(r, t))
    }

    fn set(&self, env: &mut Env, l: VarRef, r: Iv) {
        let t = ty_iv(self.p.types.base(self.var_ty(l))).unwrap_or(ANY);
        let r = clamp(r, t);
        if r == t {
            env.iv.remove(&l);
        } else {
            env.iv.insert(l, r);
        }
    }

    /// Forget everything about `v`, which is about to change.
    fn kill(&self, st: &mut State, v: VarRef) {
        let Some(env) = st else { return };
        env.iv.remove(&v);
        env.lt
            .retain(|(x, b)| *x != v && *b != Bound::Var(v) && *b != Bound::Len(v));
        env.alen.remove(&v);
        env.eq.retain(|(a, x, _)| *a != v && *x != v);
        env.le.retain(|(x, a)| *x != v && *a != v);
        env.off.retain(|(x, a, _)| *x != v && *a != v);
    }

    /// `v` was assigned `e`, whose value is in `r`: `before` is the state once `e` was
    /// evaluated, and `st` the one after the assignment, which knows nothing of `v`'s length
    /// yet. `v = v + c` and `v = v <> [..]` shift the facts relating `v` to lengths; new
    /// facts relate a known length to known integers.
    fn assign_len(&self, before: &State, st: &mut State, v: VarRef, e: &Expr, r: Iv) {
        let Some(env) = before else { return };
        let arr = matches!(
            self.p.types.kind(self.p.types.base(self.var_ty(v))),
            TyKind::Array(_)
        ) && self.stable(v);
        let int = self.tracked(v) && self.p.types.base(self.var_ty(v)) == INT;
        let is_v = |x: &Expr| matches!(value_of(&self.p.types, x).kind, EK::Var(y) if y == v);
        // the shift of `v`, when `e` is `v` plus a constant (for an array: elements appended)
        let offset = offset_var(&self.p.types, e).filter(|_| int);
        let shift = match &value_of(&self.p.types, e).kind {
            EK::Binary(BinOp::Concat, a, b) if arr && is_v(a) => match &b.kind {
                EK::Array(xs) => Some(xs.len() as i128),
                _ => None,
            },
            _ => offset.filter(|o| o.0 == v).map(|o| o.1),
        };
        let (eq, alen) = (env.eq.clone(), env.alen.get(&v).copied());
        // appending only lengthens: `x <= v.len` still holds
        let le: Vec<_> = (env.le.iter())
            .filter(|(_, a)| *a == v && shift.is_some_and(|k| k >= 0))
            .copied()
            .collect();
        let Some(env) = st else { return };
        if let Some(k) = shift {
            for &(a, x, c) in &eq {
                if arr && a == v {
                    env.eq.insert((a, x, c + k));
                } else if int && x == v {
                    env.eq.insert((a, x, c - k));
                }
            }
            if arr && let Some(n) = alen {
                env.alen.insert(v, n + k);
            }
            env.le.extend(le);
        }
        // `v = y + k`: `a.len == y + c` is `a.len == v + (c - k)`
        if let Some((y, k)) = offset
            && y != v
        {
            for &(a, x, c) in &eq {
                if x == y {
                    env.eq.insert((a, v, c - k));
                }
            }
        }
        if arr
            && shift.is_none()
            && let Some(n) = literal_len(e)
        {
            env.alen.insert(v, n);
        }
        // a known length and a known integer
        if arr && let Some(&n) = env.alen.get(&v) {
            let known: Vec<_> = (env.iv.iter())
                .filter(|(x, r)| r.0 == r.1 && self.p.types.base(self.var_ty(**x)) == INT)
                .map(|(x, r)| (*x, r.0))
                .collect();
            for (x, val) in known {
                env.eq.insert((v, x, n - val));
            }
        }
        if int && r.0 == r.1 {
            for (a, n) in env.alen.clone() {
                env.eq.insert((a, v, n - r.0));
            }
        }
    }

    fn kill_all(&self, st: &mut State, w: &Writes) {
        for &v in &w.vars {
            self.kill(st, v);
        }
    }

    // ------------------------------------------------------------ statements

    fn block(&mut self, b: &mut Block, st: &mut State) {
        for s in &mut b.stmts {
            self.stmt(s, st);
        }
    }

    fn stmt(&mut self, s: &mut Stmt, st: &mut State) {
        match &mut s.kind {
            SK::Let(v, e) => {
                let r = self.expr(e, st);
                if let Some(VarRef::Local(l)) = v
                    && !self.locals[*l].mutable
                    && self.locals[*l].unshared()
                    && let Some(n) = literal_len(e)
                {
                    self.lens.insert(VarRef::Local(*l), n);
                }
                if let Some(v) = v {
                    let before = st.clone();
                    self.kill(st, *v);
                    if let Some(env) = st.as_mut()
                        && self.tracked(*v)
                    {
                        self.set(env, *v, r);
                    }
                    self.assign_len(&before, st, *v, e, r);
                }
            }
            SK::Destructure(ts, e) => {
                self.expr(e, st);
                for v in ts.iter().filter_map(|t| t.0) {
                    self.kill(st, v);
                }
            }
            SK::Assign(..) => {
                let whole = match &s.kind {
                    SK::Assign(Place::Var(v), _) => Some(*v),
                    _ => None,
                };
                let mut rs = vec![];
                if let SK::Assign(place, e) = &mut s.kind {
                    let mut ris = vec![];
                    self.place(place, st, &mut ris);
                    rs.push(self.expr(e, st));
                    // the store happens once the value is evaluated
                    self.mark_stores(place, &mut ris.into_iter(), st);
                }
                if let Some(v) = whole {
                    let before = st.clone();
                    self.kill(st, v);
                    let r = rs.last().copied().unwrap_or(ANY);
                    if let Some(env) = st.as_mut()
                        && self.tracked(v)
                    {
                        self.set(env, v, r);
                    }
                    if let SK::Assign(_, e) = &s.kind {
                        self.assign_len(&before, st, v, e, r);
                    }
                }
            }
            SK::Expr(e) => {
                self.expr(e, st);
            }
            SK::Assert(e) => {
                let (t, _) = self.cond(e, st.take());
                *st = t;
            }
            SK::Return(e) => {
                if let Some(e) = e {
                    self.expr(e, st);
                }
                *st = None;
            }
            SK::Throw(e) => {
                self.expr(e, st);
                *st = None;
            }
            SK::Break(id, e) => {
                if let Some(e) = e {
                    self.expr(e, st);
                }
                let id = *id;
                join_into(self.breaks.entry(id).or_insert(None), st.take());
            }
            SK::Continue(id) => {
                let id = *id;
                join_into(self.conts.entry(id).or_insert(None), st.take());
            }
            SK::While { .. } | SK::For { .. } => self.lp(s, st),
            SK::Lock {
                id,
                mutex,
                alias,
                body,
            } => {
                let id = *id;
                self.expr(mutex, st);
                self.kill(st, VarRef::Local(*alias));
                self.breaks.remove(&id);
                self.block(body, st);
                let b = self.breaks.remove(&id).flatten();
                join_into(st, b);
            }
            SK::Block(b) => self.block(b, st),
        }
    }

    /// A `while` or `for` loop: find what holds at the top of every iteration, then rewrite
    /// the loop with it.
    fn lp(&mut self, s: &mut Stmt, st: &mut State) {
        let w = Writes::of_stmt(s);
        // `for`: the iterated value is evaluated once, before the loop
        let mut len_fact = None;
        if let SK::For {
            iter,
            var,
            kind,
            body,
            ..
        } = &mut s.kind
        {
            self.expr(iter, st);
            if matches!(kind, ForKind::Index)
                && let Some(a) = self.len_var(iter)
                && let bw = Writes::of_stmts(&body.stmts)
                && !bw.vars.contains(&a)
                && !(bw.calls && matches!(a, VarRef::Global(_)))
            {
                len_fact = Some((VarRef::Local(*var), Bound::Len(a)));
            }
        }
        // the fixed point starts from the state on entry: joining with the end of each
        // iteration drops what the loop does not keep
        let mut head = st.clone();
        let saved = self.rewrite;
        self.rewrite = false;
        let mut converged = false;
        // widening moves each bound at most three times
        for round in 0..9 {
            let (body_st, _) = self.iteration(s, head.clone(), len_fact);
            let next = join(head.clone(), body_st);
            let next = if round >= 2 { widen(&head, next) } else { next };
            if next == head {
                converged = true;
                break;
            }
            head = next;
        }
        if !converged {
            // give up on what the loop changes
            head = st.clone();
            self.kill_all(&mut head, &w);
        }
        self.rewrite = saved;
        let (_, exit) = self.iteration(s, head, len_fact);
        *st = exit;
    }

    /// One iteration of the loop `s` from `head`: the state at its end (to go round again)
    /// and the state after the loop.
    fn iteration(
        &mut self,
        s: &mut Stmt,
        head: State,
        len_fact: Option<(VarRef, Bound)>,
    ) -> (State, State) {
        match &mut s.kind {
            SK::While { id, cond, body } => {
                let id = *id;
                let (mut t, f) = self.cond(cond, head);
                self.breaks.remove(&id);
                self.conts.remove(&id);
                self.block(body, &mut t);
                let end = join(t, self.conts.remove(&id).flatten());
                let exit = join(f, self.breaks.remove(&id).flatten());
                (end, exit)
            }
            SK::For {
                id,
                var,
                kind,
                body,
                ..
            } => {
                let id = *id;
                let mut t = head.clone();
                self.kill(&mut t, VarRef::Local(*var));
                if let Some(env) = t.as_mut()
                    && matches!(kind, ForKind::Index)
                {
                    // the index is below the length, itself at most `int`'s largest
                    self.set(env, VarRef::Local(*var), (0, i64::MAX as i128 - 1));
                    if let Some(f) = len_fact {
                        env.lt.insert(f);
                    }
                }
                self.breaks.remove(&id);
                self.conts.remove(&id);
                self.block(body, &mut t);
                let end = join(t, self.conts.remove(&id).flatten());
                // the loop ends at the top of some iteration, or by a `break`
                let exit = join(head, self.breaks.remove(&id).flatten());
                (end, exit)
            }
            _ => unreachable!(),
        }
    }

    /// Analyse the indices of `pl` in evaluation order, collecting their intervals.
    fn place(&mut self, pl: &mut Place, st: &mut State, ris: &mut Vec<Option<Iv>>) {
        match pl {
            Place::Var(_) => {}
            Place::Field(b, _) | Place::TupleIndex(b, _) => self.place(b, st, ris),
            Place::Index(b, i, _) => {
                self.place(b, st, ris);
                let r = self.expr(i, st);
                ris.push((!has_dollar(i) && r.0 >= 0).then_some(r));
            }
        }
    }

    /// Mark the element stores of `pl` whose index (in `ris`, from `place`) is proven in
    /// bounds in `st`, and write the others' indices that are not negative as `uint`s.
    fn mark_stores(
        &mut self,
        pl: &mut Place,
        ris: &mut impl Iterator<Item = Option<Iv>>,
        st: &mut State,
    ) {
        match pl {
            Place::Var(_) => {}
            Place::Field(b, _) | Place::TupleIndex(b, _) => self.mark_stores(b, ris, st),
            Place::Index(b, i, flag) => {
                self.mark_stores(b, ris, st);
                let Some(ri) = ris.next().flatten() else {
                    return;
                };
                // only a variable's type is known here
                let Place::Var(v) = **b else { return };
                let Some(safe) = self.in_bounds(self.var_ty(v), Some(v), i, ri, st) else {
                    return;
                };
                if safe && self.rewrite && !*flag {
                    *flag = true;
                    self.changed = true;
                }
                // the flag drops the upper bound check; the lower one goes with the sign
                self.non_negative(i);
                if self
                    .len_var(&Expr::new(EK::Var(v), self.var_ty(v), i.span))
                    .is_some()
                {
                    self.learn_index(st, v, i);
                }
            }
        }
    }

    // ------------------------------------------------------------ conditions

    /// Evaluate the boolean `e` from `st`: the states where it is true and where it is false.
    fn cond(&mut self, e: &mut Expr, st: State) -> (State, State) {
        match &mut e.kind {
            EK::Lit(Lit::Bool(b)) => {
                if *b {
                    (st, None)
                } else {
                    (None, st)
                }
            }
            EK::Unary(UnOp::Not, a) => {
                let (t, f) = self.cond(a, st);
                (f, t)
            }
            EK::Binary(BinOp::And, a, b) => {
                let (ta, fa) = self.cond(a, st);
                let (tb, fb) = self.cond(b, ta);
                (tb, join(fa, fb))
            }
            EK::Binary(BinOp::Or, a, b) => {
                let (ta, fa) = self.cond(a, st);
                let (tb, fb) = self.cond(b, fa);
                (join(ta, tb), fb)
            }
            EK::Binary(
                op @ (BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge | BinOp::Eq | BinOp::Ne),
                a,
                b,
            ) if ty_iv(self.p.types.base(a.ty)).is_some() && a.ty != BOOL => {
                let op = *op;
                let mut st = st;
                let ra = self.expr(a, &mut st);
                let rb = self.expr(b, &mut st);
                let t = self.refine(st.clone(), a, op, b, ra, rb);
                let f = self.refine(st, a, negate(op), b, ra, rb);
                (t, f)
            }
            _ => {
                let mut st = st;
                self.expr(e, &mut st);
                (st.clone(), st)
            }
        }
    }

    /// `st` where `a op b` holds, given the operands' intervals.
    fn refine(&self, st: State, a: &Expr, op: BinOp, b: &Expr, ra: Iv, rb: Iv) -> State {
        let mut env = st?;
        // the interval `x` can have when `x op y` holds and `y` is in `ry`
        let narrow = |op: BinOp, rx: Iv, ry: Iv| -> Iv {
            match op {
                BinOp::Lt => (rx.0, rx.1.min(ry.1.saturating_sub(1))),
                BinOp::Le => (rx.0, rx.1.min(ry.1)),
                BinOp::Gt => (rx.0.max(ry.0.saturating_add(1)), rx.1),
                BinOp::Ge => (rx.0.max(ry.0), rx.1),
                BinOp::Eq => (rx.0.max(ry.0), rx.1.min(ry.1)),
                BinOp::Ne if ry.0 == ry.1 && rx.0 == ry.0 => (rx.0 + 1, rx.1),
                BinOp::Ne if ry.0 == ry.1 && rx.1 == ry.0 => (rx.0, rx.1 - 1),
                _ => rx,
            }
        };
        let na = narrow(op, ra, rb);
        let nb = narrow(flip(op), rb, ra);
        if na.0 > na.1 || nb.0 > nb.1 {
            return None;
        }
        if let EK::Var(x) = a.kind
            && self.tracked(x)
        {
            self.set(&mut env, x, na);
        }
        if let EK::Var(y) = b.kind
            && self.tracked(y)
        {
            self.set(&mut env, y, nb);
        }
        // `y <= x` with `x.len`-related `x`: `y <= a.len` when `a.len == x + c`, `c >= 0`
        let ordered = match op {
            BinOp::Lt | BinOp::Le => Some((a, b)),
            BinOp::Gt | BinOp::Ge => Some((b, a)),
            _ => None,
        };
        if let Some((lo, hi)) = ordered
            && let EK::Var(y) = value_of(&self.p.types, lo).kind
            && let EK::Var(x) = value_of(&self.p.types, hi).kind
            && self.tracked(y)
        {
            let arrs: Vec<VarRef> = (env.eq.iter())
                .filter(|(_, x2, c)| *x2 == x && *c >= 0)
                .map(|(a, _, _)| *a)
                .collect();
            let strict = matches!(op, BinOp::Lt | BinOp::Gt);
            for a in arrs {
                env.le.insert((y, a));
                if strict {
                    env.lt.insert((y, Bound::Len(a)));
                }
            }
        }
        // relational facts
        let (lo, hi) = match op {
            BinOp::Lt => (a, b),
            BinOp::Gt => (b, a),
            _ => return Some(env),
        };
        if let EK::Var(x) = lo.kind
            && self.tracked(x)
        {
            match &hi.kind {
                EK::Var(y) if self.tracked(*y) => {
                    env.lt.insert((x, Bound::Var(*y)));
                }
                _ => {
                    // `@as(int, a.len)` keeps the length's value: it is at most `int`'s largest
                    if let EK::Len(arr) = &value_of(&self.p.types, hi).kind
                        && let Some(v) = self.len_var(arr)
                    {
                        env.lt.insert((x, Bound::Len(v)));
                    }
                }
            }
        }
        Some(env)
    }

    // ------------------------------------------------------------ expressions

    /// Analyse `e` from `st` (updated to after it) and return the interval of its value.
    fn expr(&mut self, e: &mut Expr, st: &mut State) -> Iv {
        let (r, safe) = self.node(e, st);
        if safe && self.rewrite {
            let inner = std::mem::replace(e, Expr::new(EK::None, e.ty, e.span));
            *e = Expr::new(EK::Unchecked(Box::new(inner)), e.ty, e.span);
            self.changed = true;
        }
        let t = ty_iv(self.p.types.base(e.ty)).unwrap_or(ANY);
        clamp(r, t)
    }

    /// The interval of `e` and whether its check is proven to pass.
    fn node(&mut self, e: &mut Expr, st: &mut State) -> (Iv, bool) {
        let t = ty_iv(self.p.types.base(e.ty)).unwrap_or(ANY);
        let ty = self.p.types.base(e.ty);
        match &mut e.kind {
            EK::Lit(Lit::Int(i)) => ((*i as i128, *i as i128), false),
            EK::Lit(Lit::UInt(u)) => ((*u as i128, *u as i128), false),
            EK::Lit(Lit::Byte(b)) => ((*b as i128, *b as i128), false),
            EK::Lit(Lit::Bool(b)) => ((*b as i128, *b as i128), false),
            EK::Var(l) if self.tracked(*l) => match st {
                Some(env) => (self.get(env, *l), false),
                None => (t, false),
            },
            EK::Unchecked(x) => {
                let (r, _) = self.node(x, st);
                (r, false)
            }
            EK::Bind(l, x) => {
                let r = self.expr(x, st);
                let l = VarRef::Local(*l);
                self.kill(st, l);
                if let Some(env) = st.as_mut()
                    && self.tracked(l)
                {
                    self.set(env, l, r);
                }
                (r, false)
            }
            EK::Binary(BinOp::And | BinOp::Or, ..) => {
                let (tt, ff) = self.cond(e, st.take());
                *st = join(tt, ff);
                (t, false)
            }
            EK::Binary(op, a, b) => {
                let op = *op;
                let ra = self.expr(a, st);
                let rb = self.expr(b, st);
                if !matches!(ty, INT | UINT | BYTE) || a.ty != b.ty {
                    return (t, false);
                }
                let (r, safe) = arith(op, ra, rb, t);
                if op == BinOp::Sub && !safe {
                    // `x - y` with `y < x` (or `y` being `x`), `y` not negative, is in `0..=x`
                    if let Some(strict) = self.ordered(st, b, a)
                        && rb.0 >= 0
                    {
                        let lo = if strict { 1 } else { 0 };
                        return ((lo, (ra.1 - rb.0).max(lo)), true);
                    }
                }
                (r, safe)
            }
            EK::Unary(UnOp::Neg, a) if ty == INT => {
                let r = self.expr(a, st);
                let n = (r.1.saturating_neg(), r.0.saturating_neg());
                (clamp(n, t), r.0 > i64::MIN as i128)
            }
            EK::Cast(x) => {
                let from = self.p.types.base(x.ty);
                let r = self.expr(x, st);
                match (from, ty) {
                    (INT, UINT) | (UINT, INT) => (clamp(r, t), within(r, t)),
                    (BYTE | BOOL, INT | UINT) => (r, false),
                    _ => (t, false),
                }
            }
            EK::Len(x) => {
                let fixed = match self.p.types.kind(self.p.types.base(x.ty)) {
                    TyKind::Fixed(_, n) if *n < 1 << 40 => Some(*n as i128),
                    _ => match x.kind {
                        EK::Var(v) => self.lens.get(&v).copied(),
                        _ => None,
                    },
                };
                self.expr(x, st);
                match fixed {
                    Some(n) => ((n, n), false),
                    None => ((0, i64::MAX as i128), false),
                }
            }
            EK::Index(b, i) => {
                self.expr(b, st);
                let dollar = has_dollar(i);
                let ri = self.expr(i, st);
                if dollar || ri.0 < 0 {
                    // a negative index fails the check too
                    if !dollar && let Some(a) = self.len_var(b) {
                        self.learn_index(st, a, i);
                    }
                    return (t, false);
                }
                let base = match b.kind {
                    EK::Var(v) => Some(v),
                    _ => None,
                };
                // the base is evaluated to an array value even when it is no variable
                let Some(safe) = self.in_bounds(b.ty, base, i, ri, st) else {
                    return (t, false);
                };
                if !safe {
                    self.non_negative(i);
                }
                if let Some(a) = self.len_var(b) {
                    self.learn_index(st, a, i);
                }
                (t, safe)
            }
            EK::If(i) => {
                self.if_expr(i, st);
                (t, false)
            }
            EK::Else(a, fb) => {
                self.expr(a, st);
                match fb {
                    Fallback::Expr(b) => {
                        let mut s2 = st.clone();
                        self.expr(b, &mut s2);
                        *st = join(st.take(), s2);
                    }
                    Fallback::Block(b, id) => {
                        let id = *id;
                        let mut s2 = st.clone();
                        self.breaks.remove(&id);
                        self.block(b, &mut s2);
                        let br = self.breaks.remove(&id).flatten();
                        *st = join(join(st.take(), s2), br);
                    }
                }
                (t, false)
            }
            EK::Catch(a, l, b, id) => {
                self.expr(a, st);
                let id = *id;
                let mut s2 = st.clone();
                if let Some(l) = l {
                    self.kill(&mut s2, VarRef::Local(*l));
                }
                self.breaks.remove(&id);
                self.block(b, &mut s2);
                let br = self.breaks.remove(&id).flatten();
                *st = join(join(st.take(), s2), br);
                (t, false)
            }
            _ => {
                e.for_each_child_mut(&mut |c| {
                    self.expr(c, st);
                });
                match &e.kind {
                    EK::Call(c, _) | EK::Async(c, _) => self.call(Some(c), st),
                    EK::Await(_) => self.call(None, st),
                    _ => {}
                }
                (t, false)
            }
        }
    }

    fn if_expr(&mut self, i: &mut If, st: &mut State) {
        if let Some(s) = &mut i.scrutinee {
            self.expr(s, st);
        }
        let id = i.id;
        self.breaks.remove(&id);
        let mut rest = st.take();
        let mut out: State = None;
        for arm in &mut i.arms {
            // the state where this arm's patterns match, and where none of them does
            let mut hit: State = None;
            let mut miss = rest.clone();
            for pt in &mut arm.patterns {
                match pt {
                    Pat::Cond(c) => {
                        let (t, f) = self.cond(c, miss.take());
                        join_into(&mut hit, t);
                        miss = f;
                    }
                    Pat::Wild => {
                        join_into(&mut hit, miss.clone());
                    }
                    pt => {
                        let mut s = miss.clone();
                        pt.for_each_expr_mut(&mut |x| {
                            self.expr(x, &mut s);
                        });
                        let mut bound = HashSet::new();
                        binds(pt, &mut bound);
                        for l in bound {
                            self.kill(&mut s, VarRef::Local(l));
                        }
                        join_into(&mut hit, s.clone());
                        miss = s;
                    }
                }
            }
            self.block(&mut arm.body, &mut hit);
            join_into(&mut out, hit);
            rest = miss;
        }
        let br = self.breaks.remove(&id).flatten();
        *st = join(out, br);
    }
}

fn binds(p: &Pat, out: &mut HashSet<LocalId>) {
    match p {
        Pat::Bind(l) => {
            out.insert(*l);
        }
        Pat::Tuple(ps) | Pat::Struct(ps) | Pat::Array(ps) | Pat::Variant(_, ps) => {
            ps.iter().for_each(|p| binds(p, out));
        }
        _ => {}
    }
}

fn has_dollar(e: &Expr) -> bool {
    let mut found = false;
    crate::check::flow::visit_expr(e, &mut |x| found |= matches!(x.kind, EK::Dollar));
    found
}

fn negate(op: BinOp) -> BinOp {
    match op {
        BinOp::Lt => BinOp::Ge,
        BinOp::Le => BinOp::Gt,
        BinOp::Gt => BinOp::Le,
        BinOp::Ge => BinOp::Lt,
        BinOp::Eq => BinOp::Ne,
        BinOp::Ne => BinOp::Eq,
        o => o,
    }
}

/// `y op' x` for `x op y`.
fn flip(op: BinOp) -> BinOp {
    match op {
        BinOp::Lt => BinOp::Gt,
        BinOp::Le => BinOp::Ge,
        BinOp::Gt => BinOp::Lt,
        BinOp::Ge => BinOp::Le,
        o => o,
    }
}

/// The interval of `a op b` for integers of the type with interval `t`, and whether the
/// operation's check always passes.
fn arith(op: BinOp, a: Iv, b: Iv, t: Iv) -> (Iv, bool) {
    let corners = |f: fn(i128, i128) -> i128| {
        let v = [f(a.0, b.0), f(a.0, b.1), f(a.1, b.0), f(a.1, b.1)];
        (*v.iter().min().unwrap(), *v.iter().max().unwrap())
    };
    // all interval arithmetic saturates: a bound past the type's limits only means the
    // operation may overflow
    let r = match op {
        BinOp::Add => (a.0.saturating_add(b.0), a.1.saturating_add(b.1)),
        BinOp::Sub => (a.0.saturating_sub(b.1), a.1.saturating_sub(b.0)),
        BinOp::Mul => corners(i128::saturating_mul),
        BinOp::Div => {
            if b.0 <= 0 && b.1 >= 0 {
                return (t, false);
            }
            corners(i128::saturating_div)
        }
        BinOp::Mod => {
            if b.0 <= 0 && b.1 >= 0 {
                return (t, false);
            }
            let m = b.0.abs().max(b.1.abs()) - 1;
            let r = if a.0 >= 0 {
                (0, m.min(a.1))
            } else if a.1 <= 0 {
                (-m.min(-a.0), 0)
            } else {
                (-m, m)
            };
            // `int`'s smallest value modulo -1 is the one case C leaves undefined
            let ok = !(a.0 <= i64::MIN as i128 && b.0 <= -1 && b.1 >= -1);
            return (clamp(r, t), ok);
        }
        BinOp::BitAnd if a.0 >= 0 && b.0 >= 0 => return ((0, a.1.min(b.1)), false),
        BinOp::BitOr | BinOp::BitXor if a.0 >= 0 && b.0 >= 0 => {
            let m = a.1.max(b.1).max(1) as u128;
            let top = (m.next_power_of_two() as i128).saturating_mul(2) - 1;
            return ((0, top.min(t.1)), false);
        }
        BinOp::Shr if a.0 >= 0 && b.0 >= 0 && b.1 < 64 => {
            return ((a.0 >> b.1, a.1 >> b.0), false);
        }
        _ => return (t, false),
    };
    (clamp(r, t), within(r, t))
}
