//! Control-flow expressions (`if`, `else`, `catch`) and pattern matching codegen.

use crate::tir::*;
use crate::types::*;

use super::types::field_name;
use super::{CGen, CVal, negate};

impl CGen<'_> {
    fn result_var(&mut self, ty: TyId) -> Option<String> {
        if ty == VOID || ty == NEVER {
            return None;
        }
        let c = self.ct(ty);
        Some(self.decl(&c, "res", "{0}"))
    }

    fn finish_result(&mut self, r: Option<String>, ty: TyId) -> CVal {
        match r {
            Some(r) => self.owned_temp(r, ty),
            None => CVal::b("(nc_void)0"),
        }
    }

    pub(super) fn if_expr(&mut self, i: &If, ty: TyId) -> CVal {
        let r = self.result_var(ty);
        let h = self.cleanup.len();
        let (end, _) = self.jump(i.id, h, None, r.clone().map(|r| (r, ty)));
        self.line("{");
        let scrut = match &i.scrutinee {
            Some(s) => {
                let v = self.expr(s);
                Some((self.bind(s.ty, &v), s.ty))
            }
            None => None,
        };
        for (ai, arm) in i.arms.iter().enumerate() {
            let next = self.fresh("arm");
            let body_lbl = self.fresh("body");
            self.line("{");
            let ha = self.cleanup.len();
            let n = arm.patterns.len();
            for (k, p) in arm.patterns.iter().enumerate() {
                let fail = if k + 1 == n {
                    next.clone()
                } else {
                    format!("{body_lbl}_alt{k}")
                };
                // The checker proved the `if` exhaustive, so when control reaches the last
                // pattern it matches; patterns that match everything need no test either.
                let last = ai + 1 == i.arms.len() && k + 1 == n;
                if last || (scrut.is_some() && irrefutable(p)) {
                    if n > 1 && k + 1 < n {
                        self.line(format!("goto {body_lbl};"));
                        self.line(format!("{body_lbl}_alt{k}:;"));
                    }
                    continue;
                }
                let hp = self.cleanup.len();
                match (p, &scrut) {
                    (Pat::Cond(c), _) => {
                        let v = self.expr(c);
                        if self.cleanup.len() == hp {
                            self.line(format!("if ({}) goto {fail};", negate(&v.code)));
                        } else {
                            let cv = self.decl("bool", "c", &v.code);
                            self.end_stmt(hp);
                            self.line(format!("if (!{cv}) goto {fail};"));
                        }
                    }
                    (_, Some((sv, st))) if let Some(fails) = self.pat_fails(p, sv, *st) => {
                        if !fails.is_empty() {
                            self.line(format!("if ({}) goto {fail};", fails.join(" || ")));
                        }
                    }
                    (_, Some((sv, st))) => {
                        self.line("{");
                        let ok = self.decl("bool", "ok", "true");
                        self.pat_test(p, sv, *st, &ok);
                        self.end_stmt(hp);
                        self.line(format!("if (!{ok}) goto {fail};"));
                        self.line("}");
                    }
                    (Pat::Wild, None) => {}
                    _ => unreachable!(),
                }
                if n > 1 {
                    self.line(format!("goto {body_lbl};"));
                    if k + 1 < n {
                        self.line(format!("{body_lbl}_alt{k}:;"));
                    }
                }
            }
            if n > 1 {
                self.line(format!("{body_lbl}:;"));
            }
            // bindings
            if let Some((sv, st)) = &scrut {
                for p in &arm.patterns {
                    self.pat_bind(p, sv, *st);
                }
            }
            self.block(&arm.body);
            self.end_scope(ha);
            self.line(format!("goto {end};"));
            self.line("}");
            self.line(format!("{next}:;"));
        }
        // exhaustive: unreachable, but keep C happy
        self.line("unreachable();");
        self.end_scope(h);
        self.line("}");
        self.line(format!("{end}:;"));
        self.finish_result(r, ty)
    }

    /// The test for the pattern as a list of C comparisons any of which holds when it does not
    /// match the subject `sv`, in evaluation order; `None` when a value in it needs statements
    /// to compute.
    fn pat_fails(&mut self, p: &Pat, sv: &str, st: TyId) -> Option<Vec<String>> {
        let st = self.p.types.base(st);
        match p {
            Pat::Wild | Pat::Bind(_) => return Some(vec![]),
            Pat::Cond(_) => unreachable!(),
            Pat::Value(e) => {
                // computing anything else may emit statements, which must run only once the
                // earlier parts of the pattern have matched
                if !is_plain_value(e) {
                    return None;
                }
                let (out, clean) = (self.body.len(), self.cleanup.len());
                let v = self.expr(e);
                debug_assert!(self.body.len() == out && self.cleanup.len() == clean);
                return Some(vec![self.eq_code(st, sv, &v.code, true)]);
            }
            _ => {}
        }
        let shape = self.pat_shape(p, sv, st);
        let mut conds: Vec<String> = shape
            .map(|(a, b)| format!("{a} != {b}"))
            .into_iter()
            .collect();
        for (sp, ssv, sty) in self.pat_parts(p, sv, st) {
            conds.extend(self.pat_fails(sp, &ssv, sty)?);
        }
        Some(conds)
    }

    /// Emit code clearing `ok` when the pattern does not match the subject `sv`.
    fn pat_test(&mut self, p: &Pat, sv: &str, st: TyId, ok: &str) {
        let st = self.p.types.base(st);
        match p {
            Pat::Wild | Pat::Bind(_) => return,
            Pat::Cond(_) => unreachable!(),
            Pat::Value(e) => {
                self.line(format!("if ({ok}) {{"));
                let v = self.expr(e);
                let eq = self.eq_code(st, sv, &v.code, false);
                self.line(format!("{ok} = {eq};"));
                self.line("}");
                return;
            }
            _ => {}
        }
        if let Some((a, b)) = self.pat_shape(p, sv, st) {
            self.line(format!("if ({a} != {b}) {ok} = false;"));
        }
        for (sp, ssv, sty) in self.pat_parts(p, sv, st) {
            if matches!(sp, Pat::Wild | Pat::Bind(_)) {
                continue;
            }
            self.line(format!("if ({ok}) {{"));
            self.pat_test(sp, &ssv, sty, ok);
            self.line("}");
        }
    }

    /// The test an array or variant pattern makes on the subject `sv` itself, before testing its
    /// parts: that the two sides are equal.
    fn pat_shape(&self, p: &Pat, sv: &str, st: TyId) -> Option<(String, String)> {
        match p {
            Pat::Array(ps) if matches!(self.p.types.kind(st), TyKind::Array(_)) => {
                Some((format!("{sv}->len"), ps.len().to_string()))
            }
            Pat::Variant(idx, _) if !self.p.types.enum_has_payload(st) => {
                Some((sv.to_string(), idx.to_string()))
            }
            Pat::Variant(idx, _) => Some((format!("{sv}->tag"), idx.to_string())),
            _ => None,
        }
    }

    fn pat_bind(&mut self, p: &Pat, sv: &str, st: TyId) {
        if let Pat::Bind(l) = p {
            let ty = self.local(*l).ty;
            let o = self.own(CVal::b(sv.to_string()), ty);
            self.declare(VarRef::Local(*l), o);
            return;
        }
        let st = self.p.types.base(st);
        for (sp, ssv, sty) in self.pat_parts(p, sv, st) {
            self.pat_bind(sp, &ssv, sty);
        }
    }

    /// The sub-patterns of a tuple, struct, array or variant pattern on the subject `sv` (of
    /// base type `st`), each with its part of the subject and that part's type.
    fn pat_parts<'a>(&mut self, p: &'a Pat, sv: &str, st: TyId) -> Vec<(&'a Pat, String, TyId)> {
        let types = &self.p.types;
        match p {
            Pat::Tuple(ps) => {
                let TyKind::Tuple(ts) = types.kind(st) else {
                    unreachable!()
                };
                (ps.iter().zip(ts).enumerate())
                    .map(|(k, (sp, t))| (sp, format!("({sv}).f{k}"), *t))
                    .collect()
            }
            Pat::Struct(ps) => (ps.iter().zip(&types.struct_def(st).unwrap().fields))
                .map(|(sp, (name, t))| (sp, format!("({sv}).{}", field_name(name)), *t))
                .collect(),
            Pat::Array(ps) => {
                let et = types.elem(st).unwrap();
                let ec = self.tg.ct(et);
                (ps.iter().enumerate())
                    .map(|(k, sp)| (sp, format!("(({ec} *){sv}->data)[{k}]"), et))
                    .collect()
            }
            Pat::Variant(idx, ps) if !ps.is_empty() => {
                let payload = &types.enum_def(st).unwrap().variants[*idx].1;
                (ps.iter().zip(payload).enumerate())
                    .map(|(k, (sp, t))| (sp, format!("{sv}->u.v{idx}.p{k}"), *t))
                    .collect()
            }
            _ => vec![],
        }
    }

    pub(super) fn else_expr(&mut self, o: &Expr, fb: &Fallback, ty: TyId) -> CVal {
        let ov = self.expr(o);
        let on = self.bind(o.ty, &ov);
        let r = self.result_var(ty);
        let boxed = self.p.types.opt_boxed(self.p.types.base(o.ty));
        let (has, val) = if boxed {
            let ic = self.tg.ct(ty);
            (format!("({on} != NULL)"), format!("(*({ic} *){on}->val)"))
        } else {
            (format!("{on}.has"), format!("{on}.val"))
        };
        self.line(format!("if ({has}) {{"));
        self.store(r.as_deref(), CVal::b(val), ty);
        self.line("} else {");
        let h = self.cleanup.len();
        match fb {
            Fallback::Expr(x) => {
                let v = self.expr(x);
                if x.ty != NEVER {
                    self.store(r.as_deref(), v, ty);
                }
                self.end_stmt(h);
            }
            Fallback::Block(b, id) => {
                let (end, _) = self.jump(*id, h, None, r.clone().map(|r| (r, ty)));
                self.block(b);
                self.line(format!("{end}:;"));
            }
        }
        self.line("}");
        self.finish_result(r, ty)
    }

    pub(super) fn catch_expr(
        &mut self,
        x: &Expr,
        local: Option<LocalId>,
        b: &Block,
        id: JumpId,
        ty: TyId,
    ) -> CVal {
        let xv = self.expr(x);
        let xn = self.bind(x.ty, &xv);
        let r = self.result_var(ty);
        self.line(format!("if ({xn}.err) {{"));
        let h = self.cleanup.len();
        if let Some(l) = local {
            self.declare(VarRef::Local(l), format!("nc_str_rt({xn}.err)"));
        }
        let (end, _) = self.jump(id, h, None, r.clone().map(|r| (r, ty)));
        self.block(b);
        self.end_scope(h);
        self.line(format!("goto {end};"));
        self.line("}");
        self.store(r.as_deref(), CVal::b(format!("{xn}.val")), ty);
        self.line(format!("{end}:;"));
        self.finish_result(r, ty)
    }
}

/// Whether the expression compiles to a C expression without emitting statements.
fn is_plain_value(e: &Expr) -> bool {
    match &e.kind {
        EK::Lit(_) | EK::None | EK::Var(_) => true,
        EK::Unary(_, x) => matches!(x.kind, EK::Lit(_)),
        _ => false,
    }
}

/// Whether the pattern matches every value of its type.
fn irrefutable(p: &Pat) -> bool {
    match p {
        Pat::Wild | Pat::Bind(_) => true,
        Pat::Tuple(ps) | Pat::Struct(ps) => ps.iter().all(irrefutable),
        Pat::Value(_) | Pat::Cond(_) | Pat::Array(_) | Pat::Variant(..) => false,
    }
}
