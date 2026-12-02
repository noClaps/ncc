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
                        return err(span, "cannot concatenate maps of different types");
                    }
                    _ => {
                        return err(
                            span,
                            format!(
                                "cannot concatenate `{}` and `{}`",
                                self.types.show(a.ty),
                                self.types.show(b.ty)
                            ),
                        );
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
                            return err(
                                l.span,
                                format!(
                                    "expected `char` or `str`, found `{}`",
                                    self.types.show(a.ty)
                                ),
                            );
                        }
                        a
                    }
                    _ => {
                        return err(
                            r.span,
                            format!(
                                "`in` expects an array, map or string, found `{}`",
                                self.types.show(b.ty)
                            ),
                        );
                    }
                };
                self.require_plain(a.ty, l.span, "values cannot be compared")?;
                mk(EK::Binary(op, Box::new(a), Box::new(b)), BOOL)
            }
            Eq | Ne | Lt | Gt | Le | Ge => {
                let (a, b) = self.check_pair(l, r, None)?;
                if a.ty != b.ty {
                    return err(
                        span,
                        format!(
                            "cannot compare `{}` with `{}`",
                            self.types.show(a.ty),
                            self.types.show(b.ty)
                        ),
                    );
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
                    return err(
                        span,
                        format!(
                            "operator `{}` requires both operands to have the same type, found `{}` and `{}`",
                            op.symbol(),
                            self.types.show(a.ty),
                            self.types.show(b.ty)
                        ),
                    );
                }
                let t = a.ty;
                let ok = match op {
                    Add | Sub | Mul | Div | Pow => is_numeric(t),
                    Mod => {
                        if t == FLOAT {
                            return err(span, "`%` is not supported for `float`");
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
        let ty = self.types.show(ty);
        err(span, format!("operator `{op}` cannot be applied to `{ty}`"))
    }
}
