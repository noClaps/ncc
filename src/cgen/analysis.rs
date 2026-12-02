//! Read-only codegen analyses: borrowing, last-use moves, copy-on-write uniqueness and tail calls.

use std::collections::{HashMap, HashSet};

use crate::ast::BinOp;
use crate::check::flow;
use crate::tir::*;
use crate::types::*;

use super::CGen;

/// Tail statements (see `tail_calls`) and the arguments of their self calls.
pub(super) type TailMap<'a> = HashMap<*const Stmt, &'a [Expr]>;

impl CGen<'_> {
    /// Note the `let`s among `stmts`, a block's, whose locals borrow their value (release
    /// builds).
    pub(super) fn mark_borrows(&mut self, stmts: &[Stmt]) {
        if self.release {
            for (k, s) in stmts.iter().enumerate() {
                if let SK::Let(Some(VarRef::Local(l)), e) = &s.kind
                    && self.borrows(*l, e, &stmts[k + 1..])
                {
                    self.borrowed.insert(std::ptr::from_ref(s));
                }
            }
        }
    }

    /// The C names of the locals that statement `s` uses for the last time, handing their
    /// reference on (`let x = y`, `x = y`, `return y`, `break y`, or `y` as an item of a
    /// literal there, pushes included) instead of retaining it and releasing it at the end
    /// of the scope. Each is declared by one of the statements `before` it in its block, read
    /// once by `s` and not at all `after` it. `s` cannot jump between taking the reference
    /// and storing it, and the local is not boxed or captured.
    pub(super) fn last_uses(&self, before: &[&Stmt], s: &Stmt, after: &[&Stmt]) -> HashSet<String> {
        let mut out = HashSet::new();
        let root = match &s.kind {
            SK::Let(_, e) | SK::Assign(Place::Var(_), e) => e,
            SK::Return(Some(e)) | SK::Break(_, Some(e)) => e,
            _ => return out,
        };
        if self.tail.contains_key(&std::ptr::from_ref(s)) || flow::has_nested_blocks(s) {
            return out;
        }
        let mut jumps = false;
        flow::visit_expr(root, &mut |x| jumps |= matches!(x.kind, EK::Try(_)));
        if jumps {
            return out;
        }
        let mut cands = vec![];
        moved_items(root, &mut cands);
        let f = &self.p.funcs[self.func];
        for l in cands {
            let loc = &f.locals[l];
            let declared = before
                .iter()
                .any(|b| matches!(b.kind, SK::Let(Some(VarRef::Local(x)), _) if x == l));
            let v = VarRef::Local(l);
            let used = |st: &Stmt| {
                let w = crate::opt::util::Writes::of_stmt(st);
                let mut n = 0;
                flow::visit_stmt(st, &mut |x| {
                    n += matches!(x.kind, EK::Var(y) if y == v) as usize
                });
                n + w.vars.contains(&v) as usize
            };
            if declared
                && loc.kind == LocalKind::Normal
                && !loc.boxed
                && !self.captured.contains(&l)
                && self.managed(loc.ty)
                && used(s) == 1
                && after.iter().all(|st| used(st) == 0)
            {
                out.insert(self.lname(l));
            }
        }
        out
    }

    /// Whether local `l`, declared with the value of `e` and in scope for `rest`, can borrow
    /// that value instead of retaining it. `e` reads a variable, or an element or field of
    /// one, which was declared before `l` and so outlives it, and which `rest` cannot change,
    /// so the value stays referenced by it. `l` is never assigned, boxed or captured, and code
    /// that keeps its value (a store, a call argument, a `return`) retains it as it does any
    /// variable's.
    fn borrows(&self, l: LocalId, e: &Expr, rest: &[Stmt]) -> bool {
        let loc = &self.p.funcs[self.func].locals[l];
        if loc.mutable
            || loc.kind != LocalKind::Normal
            || loc.boxed
            || self.captured.contains(&l)
            || !self.managed(e.ty)
        {
            return false;
        }
        fn root(p: &Program, e: &Expr) -> Option<VarRef> {
            match &e.kind {
                EK::Var(v) => Some(*v),
                EK::Unchecked(x) | EK::Field(x, _) | EK::TupleIndex(x, _) => root(p, x),
                EK::Index(b, _)
                    if matches!(
                        p.types.kind(p.types.base(b.ty)),
                        TyKind::Array(_) | TyKind::Fixed(..)
                    ) =>
                {
                    root(p, b)
                }
                _ => None,
            }
        }
        let Some(a) = root(self.p, e) else {
            return false;
        };
        let shared = match a {
            VarRef::Local(x) => !self.p.funcs[self.func].locals[x].unshared(),
            VarRef::Global(_) => true,
        };
        let w = crate::opt::util::Writes::of_stmts(rest);
        !w.vars.contains(&a) && !(shared && w.calls)
    }

    /// The runtime function making variable `v`'s array or map unique (copy-on-write).
    pub(super) fn unique_fn(&self, v: VarRef) -> Option<&'static str> {
        match self
            .p
            .types
            .kind(self.p.types.base(self.p.var_ty(self.func, v)))
        {
            TyKind::Array(_) | TyKind::Fixed(..) => Some("nc_arr_unique"),
            TyKind::Map(..) => Some("nc_map_unique"),
            _ => None,
        }
    }

    /// The arrays and maps a loop stores elements into whose copy-on-write check can be made once,
    /// before the loop: a copy that is never written is not observable, and nothing in the
    /// loop can share the array again. It is only indexed, sliced, measured and iterated
    /// there, never read whole or assigned, it is declared outside the loop, and when it is a
    /// global or a shared local, the loop calls nothing. Checking uniqueness is an atomic
    /// acquire load, which on every iteration keeps the CPU from overlapping iterations.
    pub(super) fn unique_in_loop(&self, s: &Stmt) -> Vec<VarRef> {
        let mut stores = Vec::new();
        flow::visit_stmts(s, &mut |s| {
            if let Some(v) = stores_into(s)
                && !stores.contains(&v)
            {
                stores.push(v);
            }
        });
        self.keep_unique(s, stores)
    }

    /// The arrays among `vs` that `s` cannot share: it only indexes, slices, measures and
    /// iterates them, stores elements into them or pushes onto them, and when one is a global
    /// or a shared local, it calls nothing. One that is unique before `s` still is after it.
    pub(super) fn keep_unique(&self, s: &Stmt, mut vs: Vec<VarRef>) -> Vec<VarRef> {
        let mut bad = HashSet::new();
        let mut appends: HashMap<VarRef, usize> = HashMap::new();
        flow::visit_stmts(s, &mut |s| match &s.kind {
            SK::Assign(Place::Var(v), e) if pushes_onto(*v, e) => {
                *appends.entry(*v).or_default() += 1;
            }
            SK::Assign(Place::Var(v), _) | SK::Let(Some(v), _) => {
                bad.insert(*v);
            }
            SK::Destructure(ts, _) => bad.extend(ts.iter().filter_map(|t| t.0)),
            _ => {}
        });
        vs.retain(|v| !bad.contains(v) && self.unique_fn(*v).is_some());
        if vs.is_empty() {
            return vs;
        }
        let calls = crate::opt::util::Writes::of_stmt(s).calls;
        // reads that cannot share the array
        let mut reads: HashMap<VarRef, (usize, usize)> = HashMap::new();
        flow::visit_stmt(s, &mut |e| match &e.kind {
            EK::Var(v) => reads.entry(*v).or_default().0 += 1,
            EK::Index(b, _) | EK::Slice(b, _, _) | EK::Len(b) => {
                if let EK::Var(v) = b.kind {
                    reads.entry(v).or_default().1 += 1;
                }
            }
            _ => {}
        });
        flow::visit_stmts(s, &mut |s| {
            if let SK::For { iter, .. } = &s.kind
                && let EK::Var(v) = iter.kind
            {
                reads.entry(v).or_default().1 += 1;
            }
        });
        vs.retain(|v| {
            let (all, ok) = reads.get(v).copied().unwrap_or_default();
            let ok = ok + appends.get(v).copied().unwrap_or(0);
            let shared = match v {
                VarRef::Local(l) => !self.p.funcs[self.func].locals[*l].unshared(),
                VarRef::Global(_) => true,
            };
            all == ok && !(shared && calls)
        });
        vs
    }
}

/// The statements of function `fid` that call it in tail position, with the call's arguments:
/// their result, or their lack of one, is what the function returns, so the call can reuse the
/// frame. Calls inside a `lock` are left alone, since the lock must be held during them.
/// Also returns, for each parameter, whether some tail call passes it a new value.
pub(super) fn tail_calls<'a>(fid: FuncId, f: &'a Func, types: &Types) -> (TailMap<'a>, Vec<bool>) {
    let (throws, void) = match types.kind(f.ret) {
        TyKind::ErrU(i) => (true, *i == VOID),
        _ => (false, f.ret == VOID),
    };
    let mut scan = TailScan {
        fid,
        f,
        throws,
        void,
        ifs: vec![],
        out: HashMap::new(),
        replaced: vec![false; f.params.len()],
    };
    scan.block(&f.body, true);
    (scan.out, scan.replaced)
}

struct TailScan<'a> {
    fid: FuncId,
    f: &'a Func,
    /// the function can throw, so its tail calls are `try`'d
    throws: bool,
    /// the function returns nothing (besides perhaps an error)
    void: bool,
    /// the `if`s whose value is returned
    ifs: Vec<JumpId>,
    out: TailMap<'a>,
    /// per parameter: some tail call passes it something other than itself
    replaced: Vec<bool>,
}

impl<'a> TailScan<'a> {
    /// The arguments of a self call, wrapped in `try` exactly when the function can throw.
    fn self_call<'e>(&self, e: &'e Expr) -> Option<&'e [Expr]> {
        let call = match &e.kind {
            EK::Try(x) if self.throws => x,
            _ if self.throws => return None,
            _ => e,
        };
        let EK::Call(c, args) = &call.kind else {
            return None;
        };
        let me = match c {
            Callee::Direct(g) => *g == self.fid,
            Callee::Value(v) => {
                matches!(v.kind, EK::Var(VarRef::Local(l)) if Some(l) == self.f.self_local)
            }
            Callee::Extern(_) => false,
        };
        (me && args.iter().all(|a| a.ty != NEVER)).then_some(args)
    }

    /// `tail`: the block's last statement is in tail position.
    fn block(&mut self, b: &'a Block, tail: bool) {
        for (k, s) in b.stmts.iter().enumerate() {
            let last = tail && k + 1 == b.stmts.len();
            // the value the function returns after this statement, if it is in tail position
            let returned = match &s.kind {
                SK::Return(Some(e)) => Some(e),
                SK::Break(id, Some(e)) if self.ifs.contains(id) => Some(e),
                // the result is discarded, then the function returns: only when there is none
                SK::Expr(e) if last && self.void || self.f.ret == NEVER => Some(e),
                _ => None,
            };
            if let Some(args) = returned.and_then(|e| self.self_call(e)) {
                for (r, (a, &p)) in self
                    .replaced
                    .iter_mut()
                    .zip(args.iter().zip(&self.f.params))
                {
                    *r |= !matches!(a.kind, EK::Var(VarRef::Local(l)) if l == p);
                }
                self.out.insert(std::ptr::from_ref(s), args);
                continue;
            }
            // a returned `if`: its `break`s with a value are in tail position
            let returned_if = match returned.map(|e| &e.kind) {
                Some(EK::If(i)) => Some(i),
                _ => None,
            };
            let stmt_if = match &s.kind {
                SK::Expr(Expr {
                    kind: EK::If(i), ..
                }) => Some(i),
                _ => None,
            };
            if let Some(i) = returned_if.or(stmt_if) {
                let n = self.ifs.len();
                self.ifs.extend(returned_if.map(|i| i.id));
                for arm in &i.arms {
                    self.block(&arm.body, last);
                }
                self.ifs.truncate(n);
                continue;
            }
            match &s.kind {
                SK::Block(b) => self.block(b, last),
                SK::While { body, .. } | SK::For { body, .. } => self.block(body, false),
                _ => {}
            }
        }
    }
}

/// The variable `s` stores an element into (`v[i] = e`) or pushes onto (`v = v <> [..]`, see
/// `append_in_place`, which reads `v` only to push onto it).
pub(super) fn stores_into(s: &Stmt) -> Option<VarRef> {
    match &s.kind {
        SK::Assign(Place::Var(v), e) if pushes_onto(*v, e) => Some(*v),
        SK::Assign(Place::Index(b, _, _), _) => match **b {
            Place::Var(v) => Some(v),
            _ => None,
        },
        _ => None,
    }
}

/// Whether `e`, assigned to `v`, is `v <> [..]` with a non-empty literal that does not read
/// `v` whole: the statement pushes onto `v` and leaves it as unique as it was.
fn pushes_onto(v: VarRef, e: &Expr) -> bool {
    let EK::Binary(BinOp::Concat, l, r) = &e.kind else {
        return false;
    };
    let EK::Array(items) = &r.kind else {
        return false;
    };
    matches!(l.kind, EK::Var(x) if x == v) && !items.is_empty()
}

/// The locals read at positions of `e` whose value `e` takes over: `e` itself, the items of a
/// literal, and those of an array literal pushed onto an array (`a <> [..]`).
fn moved_items(e: &Expr, out: &mut Vec<LocalId>) {
    match &e.kind {
        EK::Var(VarRef::Local(l)) => out.push(*l),
        EK::Array(xs) | EK::Tuple(xs) | EK::Struct(xs) | EK::Variant(_, xs) => {
            xs.iter().for_each(|x| moved_items(x, out));
        }
        EK::Some(x) | EK::Retype(x) => moved_items(x, out),
        EK::Binary(BinOp::Concat, _, r) if matches!(r.kind, EK::Array(_)) => moved_items(r, out),
        _ => {}
    }
}
