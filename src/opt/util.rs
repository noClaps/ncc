//! Helpers shared by the optimisation passes.

use std::collections::HashSet;

use crate::check::flow;
use crate::tir::*;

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
        flow::visit_stmts(s, &mut |s| match &s.kind {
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
        });
        flow::visit_stmt(s, &mut |e| self.expr_node(e));
    }

    pub fn add_expr(&mut self, e: &Expr) {
        flow::visit_expr(e, &mut |e| self.expr_node(e));
        for b in all_nested_blocks(e) {
            for s in &b.stmts {
                self.add_stmt(s);
            }
        }
    }

    fn expr_node(&mut self, e: &Expr) {
        match &e.kind {
            EK::If(i) => {
                for p in i.arms.iter().flat_map(|a| &a.patterns) {
                    binds(p, &mut self.vars);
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

/// The blocks nested anywhere in the expressions of `e` (outside those blocks themselves),
/// for statements that `visit_stmt` reaches only through their expressions.
fn all_nested_blocks(e: &Expr) -> Vec<&Block> {
    let mut out = vec![];
    flow::visit_expr(e, &mut |x| out.extend(flow::nested_blocks(x)));
    out
}

fn binds(p: &Pat, out: &mut HashSet<VarRef>) {
    match p {
        Pat::Bind(l) => {
            out.insert(VarRef::Local(*l));
        }
        Pat::Tuple(ps) | Pat::Struct(ps) | Pat::Array(ps) | Pat::Variant(_, ps) => {
            ps.iter().for_each(|p| binds(p, out));
        }
        _ => {}
    }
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

/// Replace every read of `from` by a copy of `to`, in the statement and its nested blocks.
pub fn replace_var_stmt(s: &mut Stmt, from: VarRef, to: &Expr) {
    for e in s.own_exprs_mut() {
        replace_var(e, from, to);
    }
    if let Some(b) = s.body_mut() {
        for s in &mut b.stmts {
            replace_var_stmt(s, from, to);
        }
    }
}

pub fn replace_var(e: &mut Expr, from: VarRef, to: &Expr) {
    if matches!(e.kind, EK::Var(v) if v == from) {
        let span = e.span;
        *e = to.clone();
        e.span = span;
        return;
    }
    e.for_each_child_mut(&mut |c| replace_var(c, from, to));
    if let EK::If(i) = &mut e.kind {
        for arm in &mut i.arms {
            for pt in &mut arm.patterns {
                pt.for_each_expr_mut(&mut |x| replace_var(x, from, to));
            }
        }
    }
    for b in flow::nested_blocks_mut(e) {
        for s in &mut b.stmts {
            replace_var_stmt(s, from, to);
        }
    }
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

/// Whether some `break` or `continue` in the block targets `id`.
pub fn jumps_to(b: &Block, id: JumpId) -> bool {
    let mut found = false;
    flow::visit_block_stmts(b, &mut |s| {
        found |= matches!(s.kind, SK::Break(j, _) | SK::Continue(j) if j == id);
    });
    found
}
