//! Clean-up of the shapes that inlining and folding leave behind.
//!
//! - *Block flattening*: an `if` with a single unconditional arm (an inlined call) whose only
//!   `break` is its arm's last statement is spliced into the enclosing block, the `break`'s
//!   value taking its place in the statement that used it. Such an `if` nested in a
//!   statement's expression is first moved into a `let` of its own, when everything evaluated
//!   before it in the statement is unaffected by its body and has no effect itself.
//! - *Copy propagation*: an immutable local initialised with another variable is replaced by
//!   that variable, when the variable cannot change while the copy is used.

use std::collections::HashSet;

use crate::ast::BinOp;
use crate::dce::pure;
use crate::tir::*;
use crate::types::{NEVER, VOID};

use super::util::{self, Writes};

pub fn run(p: &mut Program) -> bool {
    let mut changed = false;
    for f in 0..p.funcs.len() {
        let mut body = std::mem::take(&mut p.funcs[f].body);
        let mut locals = std::mem::take(&mut p.funcs[f].locals);
        // bounded: each round removes a block or a copy
        for _ in 0..64 {
            let mut s = Simplify {
                p,
                locals: &mut locals,
                changed: false,
            };
            util::each_block_mut(&mut body, &mut |b| s.block(b));
            if !s.changed {
                break;
            }
            changed = true;
        }
        p.funcs[f].body = body;
        p.funcs[f].locals = locals;
    }
    changed
}

struct Simplify<'a> {
    p: &'a Program,
    locals: &'a mut Vec<Local>,
    changed: bool,
}

/// The body and jump target of an `if` with a single arm that always runs.
fn block_if(e: &Expr) -> Option<(&Block, JumpId)> {
    match &e.kind {
        EK::If(i)
            if i.scrutinee.is_none()
                && i.arms.len() == 1
                && matches!(i.arms[0].patterns[..], [Pat::Wild]) =>
        {
            Some((&i.arms[0].body, i.id))
        }
        _ => None,
    }
}

fn take_block_if(e: Expr) -> (Block, JumpId) {
    match e.kind {
        EK::If(i) => {
            let id = i.id;
            let arm = i.arms.into_iter().next().unwrap();
            (arm.body, id)
        }
        _ => unreachable!(),
    }
}

/// The expression of a statement that a block `if` can be spliced out of.
fn spliceable(s: &mut Stmt) -> Option<&mut Expr> {
    match &mut s.kind {
        SK::Let(_, e)
        | SK::Expr(e)
        | SK::Assign(Place::Var(_), e)
        | SK::Throw(e)
        | SK::Return(Some(e))
        | SK::Break(_, Some(e)) => Some(e),
        _ => None,
    }
}

impl Simplify<'_> {
    fn unshared(&self, v: VarRef) -> bool {
        match v {
            VarRef::Local(l) => self.locals[l].unshared(),
            VarRef::Global(_) => false,
        }
    }

    fn block(&mut self, b: &mut Block) {
        let mut out = Vec::with_capacity(b.stmts.len());
        for mut s in std::mem::take(&mut b.stmts) {
            self.collapse_in_stmt(&mut s);
            if let Some(h) = self.hoist(&mut s) {
                self.splice_or_keep(h, &mut out);
            }
            self.splice_or_keep(s, &mut out);
        }
        b.stmts = out;
        self.copies(b);
    }

    /// Push `s`, with a block `if` that is its whole expression spliced in before it.
    fn splice_or_keep(&mut self, mut s: Stmt, out: &mut Vec<Stmt>) {
        let void_stmt = matches!(s.kind, SK::Expr(_));
        let Some(e) = spliceable(&mut s) else {
            out.push(s);
            return;
        };
        let Some((body, id)) = block_if(e) else {
            out.push(s);
            return;
        };
        let n = body.stmts.len();
        let last_break =
            matches!(body.stmts.last().map(|s| &s.kind), Some(SK::Break(j, _)) if *j == id);
        let prefix_jumps = util::jumps_to(
            &Block {
                stmts: body.stmts[..n - usize::from(last_break)].to_vec(),
            },
            id,
        );
        if prefix_jumps {
            out.push(s);
            return;
        }
        let ty = e.ty;
        let completes = crate::check::flow::block_completes(body);
        // without a final `break` the arm gives a value only by finishing: of a void `if`
        if !last_break && !(void_stmt && (ty == VOID || !completes)) {
            out.push(s);
            return;
        }
        let value_less =
            last_break && matches!(body.stmts.last().map(|s| &s.kind), Some(SK::Break(_, None)));
        if value_less && !void_stmt {
            out.push(s);
            return;
        }
        let span = e.span;
        let e = std::mem::replace(e, Expr::new(EK::None, ty, span));
        let (mut body, _) = take_block_if(e);
        let value = if last_break {
            match body.stmts.pop().unwrap().kind {
                SK::Break(_, v) => v,
                _ => unreachable!(),
            }
        } else {
            None
        };
        out.append(&mut body.stmts);
        self.changed = true;
        // without a value (a void `if`) the statement has nothing left to do
        if let Some(v) = value {
            *spliceable(&mut s).unwrap() = v;
            out.push(s);
        }
    }

    /// Replace block `if`s that consist of a single `break` with its value, anywhere in `s`.
    fn collapse_in_stmt(&mut self, s: &mut Stmt) {
        for e in s.own_exprs_mut() {
            self.collapse(e);
        }
    }

    fn collapse(&mut self, e: &mut Expr) {
        e.for_each_child_mut(&mut |c| self.collapse(c));
        if let Some((body, id)) = block_if(e)
            && let [
                Stmt {
                    kind: SK::Break(j, Some(v)),
                    ..
                },
            ] = &body.stmts[..]
            && *j == id
            && !breaks_inside(v, id)
        {
            let v = v.clone();
            *e = v;
            self.changed = true;
        }
    }

    /// Move the first block `if` nested in the expressions of `s` into a `let` before it, when
    /// that does not change what the statement does. Returns the new `let`.
    fn hoist(&mut self, s: &mut Stmt) -> Option<Stmt> {
        if !matches!(
            s.kind,
            SK::Let(..)
                | SK::Expr(_)
                // the C backend evaluates an assigned value before the indices of its place,
                // so only whole variables are handled
                | SK::Assign(Place::Var(_), _)
                | SK::Throw(_)
                | SK::Return(Some(_))
                | SK::Break(_, Some(_))
                | SK::For { .. }
        ) {
            return None;
        }
        let span = s.span;
        let top = spliceable(s).is_some();
        let mut before = HashSet::new();
        let mut found = None;
        for e in s.own_exprs_mut() {
            match self.find(e, &mut before, top) {
                Find::Found(x) => {
                    found = Some(x);
                    break;
                }
                Find::Stop => break,
                Find::Continue => {}
            }
        }
        let x = found?;
        let l = self.locals.len();
        self.locals.push(Local {
            name: "r".into(),
            ty: x.ty,
            mutable: false,
            kind: LocalKind::Normal,
            boxed: false,
        });
        self.changed = true;
        // the `if` was replaced by a read of the new local
        replace_placeholder(s, l);
        Some(Stmt {
            kind: SK::Let(Some(VarRef::Local(l)), x),
            span,
        })
    }

    /// Search `e` in evaluation order for a block `if` to hoist. `before` collects what is
    /// read by the code evaluated before the current point; `top` is set for the statement's
    /// own expression (a block `if` there is spliced directly instead).
    fn find(&mut self, e: &mut Expr, before: &mut HashSet<VarRef>, top: bool) -> Find {
        if !top
            && let Some((body, _)) = block_if(e)
            && e.ty != VOID
            && e.ty != NEVER
        {
            let w = Writes::of_stmts(&body.stmts);
            let clash = before.iter().any(|&v| {
                w.vars.contains(&v)
                    || (w.calls
                        && match v {
                            VarRef::Local(_) => !self.unshared(v),
                            VarRef::Global(g) => self.p.globals[g].mutable,
                        })
            });
            if clash {
                return Find::Stop;
            }
            let ty = e.ty;
            let x = std::mem::replace(e, Expr::new(EK::Var(PLACEHOLDER), ty, e.span));
            return Find::Found(x);
        }
        let kids: Vec<&mut Expr> = match &mut e.kind {
            EK::Unary(_, a)
            | EK::Cast(a)
            | EK::ToStr(a)
            | EK::Field(a, _)
            | EK::TupleIndex(a, _)
            | EK::Len(a)
            | EK::Some(a)
            | EK::Retype(a)
            | EK::Try(a)
            | EK::Await(a)
            | EK::Unchecked(a) => vec![a],
            // the right operand of `and` and `or` runs only sometimes
            EK::Binary(BinOp::And | BinOp::Or, a, _) => vec![a],
            EK::Binary(_, a, b) => vec![a, b],
            EK::Call(Callee::Value(f), xs) => std::iter::once(&mut **f).chain(xs).collect(),
            EK::Call(_, xs)
            | EK::Print(_, _, xs)
            | EK::Format(xs)
            | EK::Tuple(xs)
            | EK::Array(xs)
            | EK::Struct(xs)
            | EK::Variant(_, xs) => xs.iter_mut().collect(),
            EK::Map(es) => es.iter_mut().flat_map(|(k, v)| [k, v]).collect(),
            _ => {
                return self.settle(e, before);
            }
        };
        for k in kids {
            match self.find(k, before, false) {
                Find::Continue => {}
                r => return r,
            }
        }
        self.settle(e, before)
    }

    /// `e` has been evaluated without a block `if` found in it: continue past it if it has no
    /// effect, recording what it reads.
    fn settle(&self, e: &Expr, before: &mut HashSet<VarRef>) -> Find {
        if !pure(self.p, e) || has_dollar(e) {
            return Find::Stop;
        }
        util::reads(e, before);
        Find::Continue
    }

    /// Copy propagation within a block.
    fn copies(&mut self, b: &mut Block) {
        let mut i = 0;
        while i < b.stmts.len() {
            if let SK::Let(Some(x @ VarRef::Local(xl)), init) = &b.stmts[i].kind
                && let EK::Var(y) = init.kind
                && !self.locals[*xl].mutable
                && self.locals[*xl].unshared()
                && self.locals[*xl].kind == LocalKind::Normal
                && y != *x
                && self.copy_ok(b, i, *x, y)
            {
                let x = *x;
                let to = init.clone();
                b.stmts.remove(i);
                for s in &mut b.stmts[i..] {
                    util::replace_var_stmt(s, x, &to);
                }
                self.changed = true;
                continue;
            }
            i += 1;
        }
    }

    /// Whether `y` keeps its value while the copy `x` (declared by statement `i`) is read.
    fn copy_ok(&self, b: &Block, i: usize, x: VarRef, y: VarRef) -> bool {
        let rest = &b.stmts[i + 1..];
        let Some(last) = rest.iter().rposition(|s| util::stmt_reads_var(s, x)) else {
            // never read: dead code elimination removes it
            return false;
        };
        let stable = |w: &Writes| match y {
            VarRef::Local(l) => !w.vars.contains(&y) && (self.locals[l].unshared() || !w.calls),
            VarRef::Global(g) => !w.vars.contains(&y) && (!self.p.globals[g].mutable || !w.calls),
        };
        if !rest[..last].iter().all(|s| stable(&Writes::of_stmt(s))) {
            return false;
        }
        // the last reader may replace `y` itself after reading it
        let s = &rest[last];
        match &s.kind {
            SK::Assign(Place::Var(v), e) if *v == y => stable(&Writes::of_expr(e)),
            _ => stable(&Writes::of_stmt(s)),
        }
    }
}

enum Find {
    Found(Expr),
    Stop,
    Continue,
}

/// Stands for the hoisted `if` until the new local is known.
const PLACEHOLDER: VarRef = VarRef::Local(usize::MAX);

fn replace_placeholder(s: &mut Stmt, l: LocalId) {
    let to = Expr::new(EK::Var(VarRef::Local(l)), VOID, s.span);
    for e in s.own_exprs_mut() {
        fix(e, &to);
    }
    fn fix(e: &mut Expr, to: &Expr) {
        if matches!(e.kind, EK::Var(v) if v == PLACEHOLDER) {
            e.kind = to.kind.clone();
            return;
        }
        e.for_each_child_mut(&mut |c| fix(c, to));
    }
}

fn has_dollar(e: &Expr) -> bool {
    let mut found = false;
    crate::check::flow::visit_expr(e, &mut |x| found |= matches!(x.kind, EK::Dollar));
    found
}

/// Whether a `break` to `id` occurs inside the blocks of `e`.
fn breaks_inside(e: &Expr, id: JumpId) -> bool {
    let mut found = false;
    for b in crate::check::flow::nested_blocks(e) {
        found |= util::jumps_to(b, id);
    }
    let mut inner = false;
    e.for_each_child(&mut |c| inner |= breaks_inside(c, id));
    found || inner
}
