//! Compile-time evaluation of pure code.
//!
//! Used in every mode to reject programs that are guaranteed to panic (e.g. a call with
//! constant arguments that overflows), and in release mode to fold constant expressions and
//! pure calls with constant arguments into literals.

mod env;
mod interp;
mod val;

use std::collections::{HashMap, HashSet};

use crate::ast::BinOp;
use crate::check::flow;
use crate::diag::{Diag, Results, SourceMap, Span};
use crate::opt::util as opt_util;
use crate::tir::*;
use crate::types::*;

use env::Env;
use val::*;

pub use val::{Val, fmt_float};

pub struct Evaluator<'p> {
    p: &'p Program,
    pure: Vec<bool>,
    fuel: u64,
    depth: usize,
    /// constants known for immutable globals
    gconst: HashMap<GlobalId, Val>,
    /// lengths known for immutable variables bound to array literals (locals: of the function
    /// being folded)
    lens: HashMap<VarRef, u64>,
    /// every always-panicking expression found
    errs: Vec<Diag>,
    /// per function, the globals it may change, directly or through calls (`None`: any)
    gwrites: Vec<Option<HashSet<GlobalId>>>,
    /// interpreter steps left for the whole propagation pass
    budget: u64,
    /// `while` loops whose condition propagation found true at the start of every iteration
    endless: HashSet<(FuncId, JumpId)>,
}

const CALL_FUEL: u64 = 2_000_000;
/// Largest value (in nodes) written into the program as a literal by propagation.
const MAX_LITERAL: usize = 1024;
/// Interpreter steps for all of release propagation, so failed attempts stay cheap overall.
const PROP_FUEL: u64 = 50_000_000;
const MAX_DEPTH: usize = 200;

pub fn purity(p: &Program) -> Vec<bool> {
    let n = p.funcs.len();
    let mut pure = vec![true; n];
    let mut calls: Vec<Vec<FuncId>> = vec![vec![]; n];
    for (i, f) in p.funcs.iter().enumerate() {
        let mut ok = !f
            .locals
            .iter()
            .any(|l| matches!(l.kind, LocalKind::CapRef(_) | LocalKind::LockAlias));
        let mut cs = vec![];
        let mut visit = |e: &Expr| match &e.kind {
            EK::Print(..) | EK::Async(..) | EK::Await(_) | EK::Call(Callee::Extern(_), _) => {
                ok = false
            }
            EK::Call(Callee::Direct(g), _) => cs.push(*g),
            EK::Var(VarRef::Global(g)) => {
                let g = &p.globals[*g];
                ok &= !g.mutable && !matches!(p.types.kind(p.types.base(g.ty)), TyKind::Mutex(_));
            }
            _ => {}
        };
        flow::visit_block(&f.body, &mut visit);
        pure[i] = ok && f.body.stmts.iter().all(stmt_pure);
        calls[i] = cs;
    }
    propagate(&mut pure, &calls, |mine, theirs| {
        let was = *mine;
        *mine &= *theirs;
        *mine != was
    });
    pure
}

/// Merge into each function's fact those of the functions it calls until nothing changes;
/// `merge` returns whether it changed the fact.
fn propagate<T: Clone>(facts: &mut [T], calls: &[Vec<FuncId>], merge: impl Fn(&mut T, &T) -> bool) {
    let mut changed = true;
    while changed {
        changed = false;
        for (i, cs) in calls.iter().enumerate() {
            for &g in cs {
                let theirs = facts[g].clone();
                changed |= merge(&mut facts[i], &theirs);
            }
        }
    }
}

/// Statement-level purity: no global writes, locks, mutexes or asserts.
fn stmt_pure(s: &Stmt) -> bool {
    let mut w = HashSet::new();
    flow::writes_stmt(s, &mut w);
    let mut ok = w.is_empty();
    flow::visit_stmts(s, &mut |s| {
        ok &= !matches!(s.kind, SK::Lock { .. } | SK::Assert(_));
    });
    ok
}

impl<'p> Evaluator<'p> {
    pub fn new(p: &'p Program, _sm: &'p SourceMap) -> Self {
        Evaluator {
            p,
            pure: purity(p),
            fuel: 0,
            depth: 0,
            gconst: HashMap::new(),
            lens: HashMap::new(),
            errs: vec![],
            gwrites: vec![],
            budget: PROP_FUEL,
            endless: HashSet::new(),
        }
    }

    fn tick(&mut self) -> R<()> {
        if self.fuel == 0 {
            return Err(Stop::Unknown);
        }
        self.fuel -= 1;
        Ok(())
    }

    // ------------------------------------------------------------ program pass

    fn fold_all(p: &Program, sm: &SourceMap) -> (Vec<Func>, Vec<Diag>) {
        let mut ev = Evaluator::new(p, sm);
        ev.init_gconst();
        let mut funcs = p.funcs.clone();
        for f in &mut funcs {
            ev.lens.retain(|v, _| matches!(v, VarRef::Global(_)));
            ev.fold_block(&mut f.body, &f.locals, &mut HashMap::new());
        }
        (funcs, ev.errs)
    }

    fn propagate_all(p: &mut Program, sm: &SourceMap) {
        let funcs = {
            let mut ev = Evaluator::new(p, sm);
            ev.init_gconst();
            ev.propagate()
        };
        p.funcs = funcs;
    }

    /// Check (and in release mode fold) the whole program.
    pub fn run(p: &mut Program, sm: &SourceMap, fold: bool) -> Results<()> {
        let (funcs, mut errs) = Self::fold_all(p, sm);
        if !errs.is_empty() {
            crate::diag::sort_dedup(&mut errs);
            return Err(errs);
        }
        if fold {
            p.funcs = funcs;
            Self::propagate_all(p, sm);
        }
        Ok(())
    }

    /// Fold and propagate again after other optimisations changed the program (release mode).
    /// Panics found now are left to happen at run time: the program was checked already, and
    /// code that became visible to the folder (an inlined call's unreachable branch, say) may
    /// never run.
    pub fn refold(p: &mut Program, sm: &SourceMap) {
        let (funcs, _) = Self::fold_all(p, sm);
        p.funcs = funcs;
        Self::propagate_all(p, sm);
    }

    /// Constants for immutable globals with constant initialisers (in main, in order).
    fn init_gconst(&mut self) {
        let p = self.p;
        for s in &p.funcs[p.main].body.stmts {
            if let SK::Let(Some(VarRef::Global(g)), e) = &s.kind
                && !p.globals[*g].mutable
                // panics are reported when the statement itself is folded
                && let Ok(Some(v)) = self.try_const(e)
            {
                self.gconst.insert(*g, v);
            }
            if let SK::Let(Some(v @ VarRef::Global(g)), e) = &s.kind
                && !p.globals[*g].mutable
                && let Some(n) = opt_util::array_lit_len(e)
            {
                self.lens.insert(*v, n as u64);
            }
            // destructured immutable globals: `str os, str cpu = @target()`
            if let SK::Destructure(targets, e) = &s.kind
                && let Ok(Some(Val::Tuple(items))) = self.try_const(e)
            {
                for (t, start, count) in targets {
                    if let Some(VarRef::Global(g)) = t
                        && !p.globals[*g].mutable
                    {
                        self.gconst
                            .insert(*g, destructure_part(&items, *start, *count));
                    }
                }
            }
        }
    }

    /// Evaluate an expression that is fully constant (no variables), if possible.
    fn try_const(&mut self, e: &Expr) -> Result<Option<Val>, Diag> {
        self.fuel = CALL_FUEL;
        let mut env = Env::new(0);
        match self.expr(e, &mut env, true) {
            Ok(v) => Ok(Some(v)),
            Err(Stop::Unknown) => Ok(None),
            Err(Stop::Panic(m, sp)) => Err(self.panic_diag(e.span, &m, sp)),
        }
    }

    fn panic_diag(&self, at: Span, msg: &str, inner: Span) -> Diag {
        let mut d = Diag::new(at, format!("This expression always panics: {msg}."))
            .with_title("COMPILE-TIME PANIC")
            .with_label(msg);
        if !(inner.file == at.file && inner.start >= at.start && inner.end <= at.end) {
            // the panic happens elsewhere (e.g. inside a called function): point to it
            d = d.with_related(inner, format!("the panic ({msg}) happens here"));
        }
        d
    }

    fn fold_block(&mut self, b: &mut Block, locals: &[Local], consts: &mut HashMap<LocalId, Val>) {
        for s in &mut b.stmts {
            if let Err(d) = self.fold_stmt(s, locals, consts) {
                self.errs.push(d);
            }
        }
    }

    fn fold_stmt(
        &mut self,
        s: &mut Stmt,
        locals: &[Local],
        consts: &mut HashMap<LocalId, Val>,
    ) -> Result<(), Diag> {
        // a lock's mutex stays a variable
        if !matches!(s.kind, SK::Lock { .. }) {
            for e in s.own_exprs_mut() {
                self.fold_expr(e, locals, consts)?;
            }
        }
        if let SK::Let(Some(v @ VarRef::Local(l)), e) = &s.kind
            && !locals[*l].mutable
            && !locals[*l].boxed
            && locals[*l].kind == LocalKind::Normal
        {
            if let EK::Lit(lit) = &e.kind {
                consts.insert(*l, lit_to_val(lit));
            }
            if let Some(n) = opt_util::array_lit_len(e) {
                self.lens.insert(*v, n as u64);
            }
        }
        if let Some(b) = s.body_mut() {
            self.fold_block(b, locals, consts);
        }
        Ok(())
    }

    /// Fold children first, then this node when all of its inputs are constant.
    fn fold_expr(
        &mut self,
        e: &mut Expr,
        locals: &[Local],
        consts: &mut HashMap<LocalId, Val>,
    ) -> Result<(), Diag> {
        // substitute known constants
        if let EK::Var(v) = &e.kind {
            let known = match v {
                VarRef::Local(l) => consts.get(l),
                VarRef::Global(g) => self.gconst.get(g),
            };
            // an array, map or variant is built wherever its literal is written, so it is only
            // substituted into an expression that then folds (see `const_tree`)
            if let Some(x) = known
                .filter(|v| cheap(v))
                .and_then(|v| val_expr(v, e.ty, e.span, &self.p.types))
            {
                *e = x;
            }
            return Ok(());
        }
        // children, up to the first error
        let mut res = Ok(());
        e.for_each_child_mut(&mut |c| {
            if res.is_ok() {
                res = self.fold_expr(c, locals, consts);
            }
        });
        res?;
        // nested blocks
        for b in flow::nested_blocks_mut(e) {
            self.fold_block(b, locals, consts);
        }
        if let EK::If(i) = &mut e.kind {
            self.select_arm(i);
        }
        if let Some(x) = self.fold_shape(e) {
            *e = x;
            return Ok(());
        }
        // this node
        let foldable = match &e.kind {
            EK::Unary(..)
            | EK::Binary(..)
            | EK::Cast(_)
            | EK::ToStr(_)
            | EK::Format(_)
            | EK::Len(_)
            | EK::Index(..)
            | EK::Slice(..)
            | EK::Field(..)
            | EK::TupleIndex(..) => self.all_children_const(e),
            EK::Call(Callee::Direct(f), args) => {
                self.pure[*f] && args.iter().all(|a| self.const_tree(a))
            }
            _ => false,
        };
        if foldable
            && let Some(v) = self.try_const(e)?
            && let Some(x) = val_expr(&v, e.ty, e.span, &self.p.types)
        {
            *e = x;
        }
        Ok(())
    }

    /// Fold what is known from the shape of `e` though not all of its inputs are constant:
    /// `.len` of an array literal (or a variable bound to one), indexing an array literal with
    /// a constant, and runs of literals at the end of a `<>` chain (`s <> "a" <> "b"`).
    fn fold_shape(&mut self, e: &mut Expr) -> Option<Expr> {
        let lit = |kind, ty| Expr {
            kind,
            ty,
            span: e.span,
        };
        match &mut e.kind {
            EK::Len(b) => {
                let n = match &b.kind {
                    EK::Var(v) => *self.lens.get(v)?,
                    _ if crate::dce::pure(self.p, b) => opt_util::array_lit_len(b)? as u64,
                    _ => return None,
                };
                Some(lit(EK::Lit(Lit::UInt(n)), e.ty))
            }
            EK::Index(b, i) => {
                let xs = array_lit(b)?;
                let i = match i.kind {
                    EK::Lit(Lit::Int(i)) => usize::try_from(i).ok()?,
                    EK::Lit(Lit::UInt(i)) => usize::try_from(i).ok()?,
                    _ => return None,
                };
                // the other elements are dropped, so they must have no effect
                let others = xs.iter().enumerate().filter(|(j, _)| *j != i);
                if i >= xs.len() || !others.clone().all(|(_, x)| crate::dce::pure(self.p, x)) {
                    return None;
                }
                Some(xs[i].clone())
            }
            EK::Binary(BinOp::Concat, l, r) => {
                let t = &self.p.types;
                let EK::Binary(BinOp::Concat, ll, lr) = &mut l.kind else {
                    return None;
                };
                let seq = matches!(t.kind(t.base(e.ty)), TyKind::Str | TyKind::Array(_));
                if !seq
                    || !is_lit_tree(lr)
                    || !is_lit_tree(r)
                    || l.ty != e.ty
                    || lr.ty != e.ty
                    || r.ty != e.ty
                {
                    return None;
                }
                let tail = lit(EK::Binary(BinOp::Concat, lr.clone(), r.clone()), e.ty);
                let tail = val_expr(&self.try_const(&tail).ok()??, e.ty, e.span, t)?;
                let head = std::mem::replace(&mut **ll, lit(EK::None, e.ty));
                Some(lit(
                    EK::Binary(BinOp::Concat, Box::new(head), Box::new(tail)),
                    e.ty,
                ))
            }
            _ => None,
        }
    }

    /// Whether `e` is a tree of literals or a global with a known constant value, which
    /// `try_const` reads without its literal being substituted.
    fn const_tree(&self, e: &Expr) -> bool {
        is_lit_tree(e)
            || matches!(e.kind, EK::Var(VarRef::Global(g)) if self.gconst.contains_key(&g))
    }

    /// Whether the operands of an operator expression are all constant (or `$`).
    fn all_children_const(&self, e: &Expr) -> bool {
        let mut ok = true;
        e.for_each_child(&mut |c| ok &= self.const_tree(c) || matches!(c.kind, EK::Dollar));
        ok
    }

    /// When an `if` is decided at compile time, keep only the arm that runs.
    fn select_arm(&mut self, i: &mut If) {
        let scrut = match &i.scrutinee {
            Some(s) if is_lit_tree(s) => match self.try_const(s) {
                Ok(Some(v)) => Some(v),
                _ => return,
            },
            Some(_) => return,
            None => None,
        };
        for arm in &i.arms {
            let mut unknown = false;
            let hit = arm.patterns.iter().any(|p| {
                // Some(true): definitely matches; Some(false): definitely not; None: unknown
                let m = match (p, &scrut) {
                    (Pat::Wild, _) => Some(true),
                    (
                        Pat::Cond(Expr {
                            kind: EK::Lit(Lit::Bool(b)),
                            ..
                        }),
                        None,
                    ) => Some(*b),
                    (Pat::Value(e), Some(v)) if is_lit_tree(e) => {
                        self.try_const(e).ok().flatten().map(|x| val_eq(&x, v))
                    }
                    _ => None,
                };
                unknown |= m.is_none();
                m == Some(true)
            });
            if hit {
                let mut arm = arm.clone();
                arm.patterns = vec![Pat::Wild];
                i.arms = vec![arm];
                i.scrutinee = None;
                return;
            }
            if unknown {
                return;
            }
        }
    }

    // ------------------------------------------------------------ release propagation
    //
    // Release mode only, after folding: walks each function body in order, tracking the
    // values of variables (mutable ones and top-level globals included) that are known at
    // each point. A statement whose inputs are known is run by the interpreter: when it
    // completes without effects (the interpreter refuses output, impure calls and anything
    // it cannot model, and its fuel bounds loops), its result replaces it. A loop that
    // finishes within the fuel is thereby proven to terminate, and becomes assignments of the
    // final values of the variables it changed. Statements that cannot run have their
    // expressions folded with what is known. Panics are left to happen at run time.

    fn propagate(&mut self) -> Vec<Func> {
        let p = self.p;
        // spawned tasks may change globals at any time
        let has_async = p.has_async();
        self.gwrites = global_writes(p);
        let mut funcs = p.funcs.clone();
        for (fi, f) in funcs.iter_mut().enumerate() {
            let mut env = Env::new(f.locals.len());
            env.track_globals = !has_async;
            self.prop_block(&mut f.body, fi, &mut env);
        }
        funcs
    }

    /// Whether the value of `v` can be tracked: it is not shared with other code.
    fn trackable(&self, f: FuncId, v: VarRef, track_globals: bool) -> bool {
        match v {
            VarRef::Local(l) => self.p.funcs[f].locals[l].unshared(),
            VarRef::Global(g) => {
                track_globals
                    && !matches!(
                        self.p.types.kind(self.p.types.base(self.p.globals[g].ty)),
                        TyKind::Mutex(_)
                    )
            }
        }
    }

    /// Drop what the interpreter learnt about variables that are not trackable.
    fn forget_untracked(&self, f: FuncId, env: &mut Env) {
        for l in 0..env.locals.len() {
            if env.locals[l].is_some() && !self.trackable(f, VarRef::Local(l), true) {
                env.forget(VarRef::Local(l));
            }
        }
        let tg = env.track_globals;
        env.forget_globals(|g| !self.trackable(f, VarRef::Global(g), tg));
    }

    /// The globals that code called by `s` may change; `None` when any global may change.
    fn clobbers(&self, s: &Stmt) -> Option<HashSet<GlobalId>> {
        let mut out = HashSet::new();
        let mut any = false;
        let unknown = stmt_calls(s, |f| match &self.gwrites[f] {
            Some(w) => out.extend(w),
            None => any = true,
        });
        (!unknown && !any).then_some(out)
    }

    /// Run the interpreter with the fuel for one attempt, taken from the propagation budget.
    fn fueled<T>(&mut self, run: impl FnOnce(&mut Self) -> T) -> T {
        let fuel = CALL_FUEL.min(self.budget);
        self.fuel = fuel;
        let r = run(self);
        self.budget -= fuel - self.fuel;
        r
    }

    /// The value of `e` from what `env` knows, if the interpreter finds it.
    fn trial_expr(&mut self, e: &Expr, env: &mut Env) -> R<Val> {
        let r = self.fueled(|ev| ev.expr(e, env, false));
        env.dollar.clear();
        r
    }

    fn prop_block(&mut self, b: &mut Block, f: FuncId, env: &mut Env) {
        for s in &mut b.stmts {
            self.prop_stmt(s, f, env);
        }
    }

    /// `prop_block`, leaving `env` as it was.
    fn prop_scoped(&mut self, b: &mut Block, f: FuncId, env: &mut Env) {
        env.checkpoint();
        self.prop_block(b, f, env);
        env.rollback();
    }

    fn prop_stmt(&mut self, s: &mut Stmt, f: FuncId, env: &mut Env) {
        if let SK::Block(b) = &mut s.kind {
            return self.prop_block(b, f, env);
        }
        let (assigned, declared) = written(s);
        let runnable = matches!(
            s.kind,
            SK::Let(..) | SK::Assign(..) | SK::While { .. } | SK::For { .. } | SK::Expr(_)
        );
        if runnable {
            // a trial run, undone unless it completes
            env.checkpoint();
            let r = self.fueled(|ev| ev.stmt(s, env));
            if let Ok(Flow::Normal) = r {
                env.dollar.clear();
                let replaced = self.replacement(s, f, env, &assigned, &declared);
                self.forget_untracked(f, env);
                match replaced {
                    Some(kind) => {
                        s.kind = kind;
                        env.commit();
                    }
                    None => {
                        // the result is known but has no literal form: fold inside with what
                        // was known before the statement, then keep the result
                        let after = env.undo();
                        env.checkpoint();
                        env.forget_all(assigned.iter().chain(&declared));
                        self.prop_inside(s, f, env);
                        env.rollback();
                        env.redo(after);
                    }
                }
                return;
            }
            env.rollback();
        }
        let clobbers = self.clobbers(s);
        let nested = matches!(s.kind, SK::While { .. } | SK::For { .. } | SK::Lock { .. })
            || flow::has_nested_blocks(s);
        // what is known inside, undone afterwards
        env.checkpoint();
        if nested {
            env.forget_all(assigned.iter().chain(&declared));
        }
        forget_globals(env, &clobbers);
        // this holds what is true at the start of every iteration of a loop: a condition that
        // is true from that alone never becomes false
        if let SK::While { id, cond, .. } = &s.kind
            && let Ok(Val::Bool(true)) = self.trial_expr(cond, env)
        {
            self.endless.insert((f, *id));
        }
        self.prop_inside(s, f, env);
        env.rollback();
        env.forget_all(assigned.iter().chain(&declared));
        forget_globals(env, &clobbers);
        self.forget_untracked(f, env);
    }

    /// The statement replacing `s`, which ran to completion leaving `after`, when its
    /// results can be written as literals.
    fn replacement(
        &self,
        s: &Stmt,
        f: FuncId,
        after: &Env,
        assigned: &HashSet<VarRef>,
        declared: &HashSet<VarRef>,
    ) -> Option<SK> {
        let lit = |v: VarRef| -> Option<Expr> {
            let val = after.var(v).ok()?;
            if val_size(&val) > MAX_LITERAL {
                return None;
            }
            val_expr(&val, self.p.var_ty(f, v), s.span, &self.p.types)
        };
        let assign = |v: VarRef| -> Option<Stmt> {
            Some(Stmt {
                kind: SK::Assign(Place::Var(v), lit(v)?),
                span: s.span,
            })
        };
        match &s.kind {
            SK::Let(Some(v), _) => Some(SK::Let(Some(*v), lit(*v)?)),
            SK::Let(None, _) => Some(SK::Block(Block { stmts: vec![] })),
            SK::Assign(pl, _) => Some(assign(flow::place_root(pl)?)?.kind),
            _ => {
                let mut outer: Vec<VarRef> = assigned.difference(declared).copied().collect();
                outer.sort_by_key(|v| match v {
                    VarRef::Global(g) => (0, *g),
                    VarRef::Local(l) => (1, *l),
                });
                let stmts = outer.into_iter().map(assign).collect::<Option<Vec<_>>>()?;
                Some(SK::Block(Block { stmts }))
            }
        }
    }

    /// Fold the expressions and nested blocks of `s` with what `env` knows on entry.
    fn prop_inside(&mut self, s: &mut Stmt, f: FuncId, env: &mut Env) {
        // a `$` in an index is unknown on its own, so it stays
        for e in s.own_exprs_mut() {
            self.prop_expr(e, f, env);
        }
        // the loop changes what `env` no longer knows: every iteration starts alike (blocks
        // are propagated through by `prop_stmt`)
        if let Some(body) = s.body_mut() {
            self.prop_scoped(body, f, env);
        }
    }

    /// Replace the largest known sub-expressions of `e` with their values.
    fn prop_expr(&mut self, e: &mut Expr, f: FuncId, env: &mut Env) {
        if is_lit_tree(e) {
            return;
        }
        if !opt_util::may_jump(e)
            && !matches!(e.kind, EK::Closure(_) | EK::FnRef(_))
            && let Ok(v) = self.trial_expr(e, env)
            && val_size(&v) <= MAX_LITERAL
            && (cheap(&v) || !is_place_expr(e))
            && let Some(x) = val_expr(&v, e.ty, e.span, &self.p.types)
        {
            *e = x;
            return;
        }
        e.for_each_child_mut(&mut |c: &mut Expr| self.prop_expr(c, f, env));
        // each arm's patterns, then its body
        if let EK::If(i) = &mut e.kind {
            for arm in &mut i.arms {
                for pt in &mut arm.patterns {
                    pt.for_each_expr_mut(&mut |e| self.prop_expr(e, f, env));
                }
                self.prop_scoped(&mut arm.body, f, env);
            }
            self.select_arm(i);
        } else {
            for b in flow::nested_blocks_mut(e) {
                self.prop_scoped(b, f, env);
            }
        }
    }
}

/// Compile-time evaluation of constant expressions, for lints.
pub struct Consts<'p>(Evaluator<'p>);

impl<'p> Consts<'p> {
    pub fn new(p: &'p Program, sm: &'p SourceMap) -> Self {
        let mut ev = Evaluator::new(p, sm);
        ev.init_gconst();
        Consts(ev)
    }

    /// `while` loops whose condition stays true on every iteration, as found by propagating
    /// known values through the program (as release builds do, without changing it).
    pub fn endless_loops(&mut self) -> HashSet<(FuncId, JumpId)> {
        self.0.propagate();
        std::mem::take(&mut self.0.endless)
    }

    /// Whether `e` is a constant that is always `true`.
    pub fn always_true(&mut self, e: &Expr) -> bool {
        matches!(self.0.try_const(e), Ok(Some(Val::Bool(true))))
    }
}

/// A variable or a part of one: reading it shares the existing value instead of building one.
fn is_place_expr(e: &Expr) -> bool {
    match &e.kind {
        EK::Var(_) => true,
        EK::Field(b, _) | EK::TupleIndex(b, _) | EK::Index(b, _) | EK::Retype(b) => {
            is_place_expr(b)
        }
        _ => false,
    }
}

/// The variables a statement assigns, and those it declares (including in nested blocks).
fn written(s: &Stmt) -> (HashSet<VarRef>, HashSet<VarRef>) {
    let mut assigned = HashSet::new();
    let mut declared = HashSet::new();
    flow::visit_stmts(s, &mut |s| match &s.kind {
        SK::Assign(p, _) => {
            if let Some(v) = flow::place_root(p) {
                assigned.insert(v);
            }
        }
        SK::Let(Some(v), _) => {
            declared.insert(*v);
        }
        SK::Destructure(ts, _) => declared.extend(ts.iter().filter_map(|t| t.0)),
        SK::For { var, .. } => {
            declared.insert(VarRef::Local(*var));
        }
        SK::Lock { alias, .. } => {
            declared.insert(VarRef::Local(*alias));
        }
        _ => {}
    });
    flow::visit_stmt(s, &mut |e| match &e.kind {
        EK::If(i) => i.arms.iter().flat_map(|a| &a.patterns).for_each(|p| {
            p.for_each_bind(&mut |l| {
                declared.insert(VarRef::Local(l));
            })
        }),
        EK::Catch(_, Some(l), _, _) => {
            declared.insert(VarRef::Local(*l));
        }
        _ => {}
    });
    (assigned, declared)
}

/// Forget the globals in `which` (all of them when `None`).
fn forget_globals(env: &mut Env, which: &Option<HashSet<GlobalId>>) {
    env.forget_globals(|g| which.as_ref().is_none_or(|gs| gs.contains(&g)));
}

/// Pass `direct` each function that `s` calls directly; whether `s` may also run unknown code
/// (through a function value, a task or a lock) that could change any global.
fn stmt_calls(s: &Stmt, mut direct: impl FnMut(FuncId)) -> bool {
    let mut unknown = false;
    flow::visit_stmt(s, &mut |e| match &e.kind {
        EK::Call(Callee::Direct(g), _) => direct(*g),
        // C code cannot reach NC globals
        EK::Call(Callee::Extern(_), _) => {}
        EK::Call(..) | EK::Async(..) | EK::Await(_) => unknown = true,
        _ => {}
    });
    flow::visit_stmts(s, &mut |s| unknown |= matches!(s.kind, SK::Lock { .. }));
    unknown
}

/// Per function, the globals it may change directly or through the functions it calls.
/// `None` when it calls unknown code (a function value) or spawns tasks.
pub(crate) fn global_writes(p: &Program) -> Vec<Option<HashSet<GlobalId>>> {
    let n = p.funcs.len();
    let mut out: Vec<Option<HashSet<GlobalId>>> = vec![Some(HashSet::new()); n];
    let mut calls: Vec<Vec<FuncId>> = vec![vec![]; n];
    for (i, f) in p.funcs.iter().enumerate() {
        let mut w = HashSet::new();
        let mut unknown = false;
        for s in &f.body.stmts {
            flow::writes_stmt(s, &mut w);
            unknown |= stmt_calls(s, |g| calls[i].push(g));
        }
        out[i] = (!unknown).then_some(w);
    }
    propagate(&mut out, &calls, |mine, theirs| {
        match (&mut *mine, theirs) {
            (Some(_), None) => {
                *mine = None;
                true
            }
            (Some(m), Some(t)) => {
                let before = m.len();
                m.extend(t);
                m.len() != before
            }
            (None, _) => false,
        }
    });
    out
}
