//! Helpers shared by the optimisation passes.

use std::collections::HashSet;

use crate::check::flow;
use crate::tir::*;
use crate::types::TyId;

/// What running some code may change.
#[derive(Clone, Default, Debug)]
pub struct Writes {
    /// variables assigned or declared
    pub vars: HashSet<VarRef>,
    /// it calls, spawns or awaits code, which may change globals and shared locals
    pub calls: bool,
}

impl Writes {
    pub fn of_stmt(s: &Stmt) -> Self {
        let mut w = Self::default();
        w.add_stmt(s);
        w
    }

    pub fn of_stmts<'a>(ss: impl IntoIterator<Item = &'a Stmt>) -> Self {
        let mut w = Self::default();
        for s in ss {
            w.add_stmt(s);
        }
        w
    }

    pub fn of_expr(e: &Expr) -> Self {
        let mut w = Self::default();
        w.add_expr(e);
        w
    }

    pub fn add_stmt(&mut self, s: &Stmt) {
        flow::visit_stmts(s, &mut |s| self.stmt_target(s));
        flow::visit_stmt(s, &mut |e| self.expr_node(e));
    }

    pub fn add_expr(&mut self, e: &Expr) {
        // `flow::visit_expr` already traverses all expressions inside nested blocks; only
        // statement targets inside those nested blocks (and their sub-blocks) need recording.
        flow::visit_expr(e, &mut |x| {
            self.expr_node(x);
            for b in flow::nested_blocks(x) {
                self.add_block_targets(b);
            }
        });
    }

    fn add_block_targets(&mut self, b: &Block) {
        for s in &b.stmts {
            self.stmt_target(s);
            if let Some(sub) = s.body() {
                self.add_block_targets(sub);
            }
        }
    }

    fn stmt_target(&mut self, s: &Stmt) {
        match &s.kind {
            SK::Assign(p, _) => self.vars.extend(flow::place_root(p)),
            SK::Let(Some(v), _) => {
                self.vars.insert(*v);
            }
            SK::Destructure(ts, _) => self.vars.extend(ts.iter().filter_map(|t| t.0)),
            SK::For { var, .. } => {
                self.vars.insert(VarRef::Local(*var));
            }
            SK::Lock { alias, .. } => {
                self.vars.insert(VarRef::Local(*alias));
            }
            _ => {}
        }
    }

    fn expr_node(&mut self, e: &Expr) {
        match &e.kind {
            EK::If(i) => {
                for p in i.arms.iter().flat_map(|a| &a.patterns) {
                    p.for_each_bind(&mut |l| {
                        self.vars.insert(VarRef::Local(l));
                    });
                }
            }
            EK::Catch(_, Some(l), _, _) | EK::Bind(l, _) => {
                self.vars.insert(VarRef::Local(*l));
            }
            EK::Call(..) | EK::Async(..) | EK::Await(_) => self.calls = true,
            _ => {}
        }
    }
}

/// Push a fresh compiler-generated local and return its id.
pub fn fresh_local(
    locals: &mut Vec<Local>,
    name: impl Into<String>,
    ty: TyId,
    mutable: bool,
) -> LocalId {
    locals.push(Local::temp(name, ty, mutable));
    locals.len() - 1
}

/// Whether `e` contains `$` anywhere in its sub-expressions.
pub fn has_dollar(e: &Expr) -> bool {
    let mut found = false;
    flow::visit_expr(e, &mut |x| found |= matches!(x.kind, EK::Dollar));
    found
}

/// The length of an array literal (including retyped fixed arrays).
pub fn array_lit_len(e: &Expr) -> Option<i128> {
    match &e.kind {
        EK::Array(xs) => Some(xs.len() as i128),
        EK::Retype(x) => array_lit_len(x),
        _ => None,
    }
}

/// Whether evaluating `e` may transfer control other than by giving a value or panicking.
pub fn may_jump(e: &Expr) -> bool {
    let mut found = false;
    flow::visit_expr(e, &mut |x| {
        found |= matches!(
            x.kind,
            EK::If(_) | EK::Catch(..) | EK::Else(..) | EK::Try(_)
        );
    });
    found
}

/// The variables an expression reads, including in its nested blocks.
pub fn reads(e: &Expr, out: &mut HashSet<VarRef>) {
    flow::visit_expr(e, &mut |x| {
        if let EK::Var(v) = x.kind {
            out.insert(v);
        }
    });
}

/// Whether the statement (including nested blocks) reads `v`.
pub fn stmt_reads_var(s: &Stmt, v: VarRef) -> bool {
    let mut found = false;
    flow::visit_stmt(s, &mut |x| found |= matches!(x.kind, EK::Var(w) if w == v));
    // the places of assignments read their variable unless they replace it whole
    flow::visit_stmts(s, &mut |s| {
        if let SK::Assign(pl, _) = &s.kind
            && !matches!(pl, Place::Var(_))
        {
            found |= flow::place_root(pl) == Some(v);
        }
    });
    found
}

/// Pre-order mutable walk over every expression in `s` and its nested blocks. Returning
/// `false` from `f` skips descending into that expression's children.
pub fn rewrite_exprs_stmt(s: &mut Stmt, f: &mut dyn FnMut(&mut Expr) -> bool) {
    for e in s.own_exprs_mut() {
        rewrite_exprs(e, f);
    }
    if let Some(b) = s.body_mut() {
        for s in &mut b.stmts {
            rewrite_exprs_stmt(s, f);
        }
    }
}

/// Pre-order mutable walk over `e` and all expressions in its children, patterns and nested
/// blocks. Returning `false` from `f` skips descending into that expression's children.
pub fn rewrite_exprs(e: &mut Expr, f: &mut dyn FnMut(&mut Expr) -> bool) {
    if !f(e) {
        return;
    }
    e.for_each_child_mut(&mut |c| rewrite_exprs(c, f));
    if let EK::If(i) = &mut e.kind {
        for arm in &mut i.arms {
            for pt in &mut arm.patterns {
                pt.for_each_expr_mut(&mut |x| rewrite_exprs(x, f));
            }
        }
    }
    for b in flow::nested_blocks_mut(e) {
        for s in &mut b.stmts {
            rewrite_exprs_stmt(s, f);
        }
    }
}

/// Post-order mutable walk over every expression in `b` and its nested blocks.
pub fn rewrite_exprs_post_block(b: &mut Block, f: &mut dyn FnMut(&mut Expr)) {
    for s in &mut b.stmts {
        for e in s.own_exprs_mut() {
            rewrite_exprs_post(e, f);
        }
        if let Some(b) = s.body_mut() {
            rewrite_exprs_post_block(b, f);
        }
    }
}

fn rewrite_exprs_post(e: &mut Expr, f: &mut dyn FnMut(&mut Expr)) {
    e.for_each_child_mut(&mut |c| rewrite_exprs_post(c, f));
    if let EK::If(i) = &mut e.kind {
        for arm in &mut i.arms {
            for pt in &mut arm.patterns {
                pt.for_each_expr_mut(&mut |x| rewrite_exprs_post(x, f));
            }
        }
    }
    for b in flow::nested_blocks_mut(e) {
        rewrite_exprs_post_block(b, f);
    }
    f(e);
}

/// Replace every read of `from` by a copy of `to`, in the statement and its nested blocks.
pub fn replace_var_stmt(s: &mut Stmt, from: VarRef, to: &Expr) {
    rewrite_exprs_stmt(s, &mut |e| {
        if matches!(e.kind, EK::Var(v) if v == from) {
            let span = e.span;
            *e = to.clone();
            e.span = span;
            false
        } else {
            true
        }
    });
}

/// Apply `f` to every block in the function body, innermost first.
pub fn each_block_mut(b: &mut Block, f: &mut dyn FnMut(&mut Block)) {
    for s in &mut b.stmts {
        for e in s.own_exprs_mut() {
            each_block_in_expr(e, f);
        }
        if let Some(b) = s.body_mut() {
            each_block_mut(b, f);
        }
    }
    f(b);
}

fn each_block_in_expr(e: &mut Expr, f: &mut dyn FnMut(&mut Block)) {
    e.for_each_child_mut(&mut |c| each_block_in_expr(c, f));
    if let EK::If(i) = &mut e.kind {
        for arm in &mut i.arms {
            for pt in &mut arm.patterns {
                pt.for_each_expr_mut(&mut |x| each_block_in_expr(x, f));
            }
        }
    }
    for b in flow::nested_blocks_mut(e) {
        each_block_mut(b, f);
    }
}

/// Whether some `break` or `continue` in `stmts` targets `id`.
pub fn jumps_to(stmts: &[Stmt], id: JumpId) -> bool {
    let mut found = false;
    for s in stmts {
        flow::visit_stmts(s, &mut |s| {
            found |= matches!(s.kind, SK::Break(j, _) | SK::Continue(j) if j == id);
        });
    }
    found
}
