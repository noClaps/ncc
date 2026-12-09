//! Binary operator type-checking and operand coercion.

use super::*;
use crate::ast::BinOp;

impl Checker {
    fn check_pair(
        &mut self,
        l: &ast::Expr,
        r: &ast::Expr,
        exp: Option<TyId>,
    ) -> Result<(Expr, Expr)> {
        if Self::is_untyped_int(l) && !Self::is_untyped_int(r) {
            let b = self.check_expr(r, exp)?;
            let a = self.check_expr(l, Some(b.ty))?;
            let a = self.coerce_pair(a, b.ty)?;
            Ok((a, b))
        } else {
            let a = self.check_expr(l, exp)?;
            let b = self.check_expr(r, Some(a.ty))?;
            if b.ty != a.ty && self.can_coerce(a.ty, b.ty) {
                let a = self.coerce(a, b.ty)?;
                return Ok((a, b));
            }
            let b = self.coerce_pair(b, a.ty)?;
            Ok((a, b))
        }
    }

    fn coerce_pair(&mut self, e: Expr, ty: TyId) -> Result<Expr> {
        if self.can_coerce(e.ty, ty) {
            return self.coerce(e, ty);
        }
        Ok(e)
    }

    pub(super) fn check_binary(
        &mut self,
        op: BinOp,
        l: &ast::Expr,
        r: &ast::Expr,
        expected: Option<TyId>,
        span: Span,
    ) -> Result<Expr> {
        use BinOp::*;
        let mk = |kind, ty| Ok(Expr::new(kind, ty, span));
        match op {
            And | Or => {
                let a = self.expect_expr(l, BOOL)?;
                let b = self.expect_expr(r, BOOL)?;
                mk(EK::Binary(op, Box::new(a), Box::new(b)), BOOL)
            }
            Concat => {
                let a = self.check_expr(l, expected.map(|t| self.strip_opt(t)))?;
                let rexp = match self.types.kind(a.ty).clone() {
                    TyKind::Fixed(e, _) => Some(self.types.array(e)),
                    _ => Some(a.ty),
                };
                let b = self.check_expr(r, rexp)?;
                let ka = self.types.kind(a.ty).clone();
                let kb = self.types.kind(b.ty).clone();
                let want_dyn = expected
                    .map(|t| self.strip_opt(t))
                    .is_some_and(|t| matches!(self.types.kind(t), TyKind::Array(_)));
                let ty = match (&ka, &kb) {
                    (TyKind::Str, TyKind::Str) => STR,
                    (TyKind::Array(x), TyKind::Array(y)) if x == y => a.ty,
                    (TyKind::Fixed(x, n), TyKind::Fixed(y, m)) if x == y => {
                        if want_dyn {
                            self.types.array(*x)
                        } else {
                            self.types.intern(TyKind::Fixed(*x, n + m))
                        }
                    }
                    (TyKind::Fixed(x, _), TyKind::Array(y))
                    | (TyKind::Array(x), TyKind::Fixed(y, _))
                        if x == y =>
                    {
                        self.types.array(*x)
                    }
                    (TyKind::Map(..), TyKind::Map(..)) if a.ty == b.ty => a.ty,
                    (TyKind::Map(..), TyKind::Map(..)) => {
                        let a_ty = self.types.show(a.ty);
                        let b_ty = self.types.show(b.ty);
                        return Err(Diag::new(
                            span,
                            format!("I cannot concatenate maps of different types: `{a_ty}` and `{b_ty}`."),
                        )
                        .with_title("TYPE MISMATCH")
                        .with_detail(format!(
                            "The left map has type:\n\n    {a_ty}\n\nThe right map has type:\n\n    {b_ty}"
                        )));
                    }
                    _ => {
                        let a_ty = self.types.show(a.ty);
                        let b_ty = self.types.show(b.ty);
                        return Err(Diag::new(
                            span,
                            format!("I cannot concatenate `{a_ty}` and `{b_ty}` with `<>`."),
                        )
                        .with_title("OPERATOR MISMATCH")
                        .with_hint("`<>` joins two strings, two arrays of the same element type, or two maps of the same type."));
                    }
                };
                mk(EK::Binary(op, Box::new(a), Box::new(b)), ty)
            }
            In => {
                let b = self.check_expr(r, None)?;
                let a = match self.types.kind(b.ty).clone() {
                    TyKind::Array(e) | TyKind::Fixed(e, _) => self.expect_expr(l, e)?,
                    TyKind::Map(k, _) => self.expect_expr(l, k)?,
                    TyKind::Str => {
                        let a = self.check_expr(l, None)?;
                        if a.ty != CHAR && a.ty != STR {
                            let found = self.types.show(a.ty);
                            return Err(Diag::new(
                                l.span,
                                format!("I expected `char` or `str` on the left of `in`, but found `{found}`."),
                            )
                            .with_title("TYPE MISMATCH")
                            .with_label(format!("has type `{found}`")));
                        }
                        a
                    }
                    _ => {
                        let found = self.types.show(b.ty);
                        return Err(Diag::new(
                            r.span,
                            format!("`in` expects an array, map, or string, but found `{found}`."),
                        )
                        .with_title("TYPE MISMATCH")
                        .with_label(format!("has type `{found}`")));
                    }
                };
                self.require_plain(a.ty, l.span, "values cannot be compared")?;
                mk(EK::Binary(op, Box::new(a), Box::new(b)), BOOL)
            }
            Eq | Ne | Lt | Gt | Le | Ge => {
                let (a, b) = self.check_pair(l, r, None)?;
                if a.ty != b.ty {
                    let a_ty = self.types.show(a.ty);
                    let b_ty = self.types.show(b.ty);
                    return Err(Diag::new(
                        span,
                        format!("I cannot compare `{a_ty}` with `{b_ty}`."),
                    )
                    .with_title("TYPE MISMATCH")
                    .with_detail(format!(
                        "The left side has type:\n\n    {a_ty}\n\nThe right side has type:\n\n    {b_ty}"
                    )));
                }
                let ok = if matches!(op, Eq | Ne) {
                    self.plain(a.ty)
                } else {
                    is_numeric(a.ty) || a.ty == CHAR
                };
                if !ok {
                    return self.op_error(span, op.symbol(), a.ty);
                }
                mk(EK::Binary(op, Box::new(a), Box::new(b)), BOOL)
            }
            _ => {
                let (a, b) = self.check_pair(l, r, expected.map(|t| self.strip_opt(t)))?;
                if a.ty != b.ty {
                    let a_ty = self.types.show(a.ty);
                    let b_ty = self.types.show(b.ty);
                    let mut d = Diag::new(
                        span,
                        format!(
                            "The `{}` operator needs both sides to have the same type, but found `{a_ty}` and `{b_ty}`.",
                            op.symbol()
                        ),
                    )
                    .with_title("OPERATOR MISMATCH")
                    .with_detail(format!(
                        "The left side has type:\n\n    {a_ty}\n\nThe right side has type:\n\n    {b_ty}"
                    ));
                    if op == Add && (a.ty == STR || b.ty == STR) {
                        d = d.with_hint("To join strings in NC, use `<>` instead of `+`, or string interpolation `\"{x}\"`.");
                    } else if is_numeric(a.ty) && is_numeric(b.ty) {
                        d = d.with_hint("NC does not mix numeric types implicitly. Convert one side with `@as(T, x)`.");
                    }
                    return Err(d);
                }
                let t = a.ty;
                let ok = match op {
                    Add | Sub | Mul | Div | Pow => is_numeric(t),
                    Mod => {
                        if t == FLOAT {
                            return Err(Diag::new(
                                span,
                                "The `%` operator is not supported for `float`.",
                            )
                            .with_title("INVALID OPERATION")
                            .with_hint(
                                "`%` only works on integer types (`int`, `uint`, `byte`).",
                            ));
                        }
                        is_integer(t)
                    }
                    Shl | Shr | BitAnd | BitOr | BitXor => is_integer(t),
                    _ => unreachable!(),
                };
                if !ok {
                    return self.op_error(span, op.symbol(), t);
                }
                mk(EK::Binary(op, Box::new(a), Box::new(b)), t)
            }
        }
    }

    pub(super) fn op_error<T>(&self, span: Span, op: &str, ty: TyId) -> Result<T> {
        let ty_name = self.types.show(ty);
        let mut d = Diag::new(
            span,
            format!("The `{op}` operator cannot be applied to `{ty_name}`."),
        )
        .with_title("INVALID OPERATION")
        .with_label(format!("has type `{ty_name}`"));
        if op == "+" && ty == STR {
            d = d.with_hint("In NC, string concatenation uses `<>`, not `+`.");
        } else if matches!(self.types.kind(ty), TyKind::Opt(_)) {
            d = d.with_hint("Unwrap the optional first with `else` (e.g. `x else 0`) before applying this operator.");
        }
        Err(d)
    }
}
