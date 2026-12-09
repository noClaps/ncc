//! Expression checking, literals, coercions and slicing.

use super::calls::Target;
use super::stmt::Index;
use super::*;
use crate::ast::{BinOp, ExprKind as E, UnOp};

impl Checker {
    pub fn check_expr(&mut self, e: &ast::Expr, expected: Option<TyId>) -> Result<Expr> {
        self.check_expr_opts(e, expected, true)
    }

    /// Check `e` against `ty`, applying implicit coercions.
    pub fn expect_expr(&mut self, e: &ast::Expr, ty: TyId) -> Result<Expr> {
        let x = self.check_expr(e, Some(ty))?;
        self.coerce(x, ty)
    }

    pub fn coerce(&mut self, e: Expr, ty: TyId) -> Result<Expr> {
        if e.ty == ty || e.ty == NEVER {
            return Ok(e);
        }
        if let TyKind::Opt(inner) = *self.types.kind(ty)
            && (e.ty == inner || self.can_coerce(e.ty, inner))
        {
            let span = e.span;
            let inner_e = self.coerce(e, inner)?;
            return Ok(Expr::new(EK::Some(Box::new(inner_e)), ty, span));
        }
        if e.ty == VOID {
            let expected = self.types.show(ty);
            return Err(Diag::new(
                e.span,
                format!("I expected a value of type `{expected}`, but this expression produces no value."),
            )
            .with_title("TYPE MISMATCH")
            .with_label("has type `void`")
            .with_detail(crate::diag::type_mismatch_detail("void", &expected)));
        }
        if self.types.kind(ty) == &TyKind::Void {
            let found = self.types.show(e.ty);
            return Err(Diag::new(
                e.span,
                format!("I did not expect a value here, but this expression has type `{found}`."),
            )
            .with_title("TYPE MISMATCH")
            .with_label(format!("has type `{found}`")));
        }
        let expected = self.types.show(ty);
        let found = self.types.show(e.ty);
        let mut d = Diag::new(
            e.span,
            format!("I expected `{expected}`, but found `{found}`."),
        )
        .with_title("TYPE MISMATCH")
        .with_label(format!("has type `{found}`"))
        .with_detail(crate::diag::type_mismatch_detail(&found, &expected));
        if let Some(hint) = self.mismatch_hint(e.ty, ty) {
            d = d.with_hint(hint);
        }
        Err(d)
    }

    fn mismatch_hint(&self, found: TyId, expected: TyId) -> Option<String> {
        let fk = self.types.kind(found);
        let ek = self.types.kind(expected);
        if matches!(fk, TyKind::Opt(_)) {
            return Some(
                "Optionals must be checked for `none` first — unwrap with `else` (e.g. `x else default`) or match with `if`."
                    .into(),
            );
        }
        if matches!(fk, TyKind::ErrU(_)) {
            return Some(
                "Error unions must be handled first — use `try` to propagate the error or `catch` to handle it."
                    .into(),
            );
        }
        if let (TyKind::Fixed(a, _), TyKind::Array(b)) = (fk, ek)
            && a == b
        {
            return Some(format!(
                "Convert a fixed-size array to a dynamic array with `@as({}, ...)`.",
                self.types.show(expected)
            ));
        }
        if let (TyKind::Array(a), TyKind::Fixed(b, _)) = (fk, ek)
            && a == b
        {
            return Some(
                "A dynamic array cannot be converted to a fixed-size array because its length is only known at run time."
                    .into(),
            );
        }
        if (found == CHAR && expected == STR) || (found == STR && expected == CHAR) {
            return Some(
                "Single quotes like `'a'` are `char` values, while double quotes like `\"a\"` are `str` values."
                    .into(),
            );
        }
        if is_numeric(found) && is_numeric(expected) {
            return Some(format!(
                "NC does not convert between numeric types implicitly. Use `@as({}, ...)` to convert explicitly.",
                self.types.show(expected)
            ));
        }
        if self.types.base(found) == self.types.base(expected)
            && (matches!(fk, TyKind::Named(_)) || matches!(ek, TyKind::Named(_)))
        {
            return Some(format!(
                "Nominal types are distinct from their underlying type. Convert explicitly with `@as({}, ...)`.",
                self.types.show(expected)
            ));
        }
        None
    }

    pub(super) fn can_coerce(&self, from: TyId, to: TyId) -> bool {
        if from == to {
            return true;
        }
        match self.types.kind(to) {
            TyKind::Opt(i) => self.can_coerce(from, *i),
            _ => false,
        }
    }

    /// Strip optional layers from an expected type (for literal typing).
    pub(super) fn strip_opt(&self, mut t: TyId) -> TyId {
        while let TyKind::Opt(i) = self.types.kind(t) {
            t = *i;
        }
        t
    }

    /// Literal type: the expected type when its base matches `base`, else `base`.
    fn lit_ty(&self, expected: Option<TyId>, base: TyId) -> TyId {
        if let Some(t) = expected {
            let t = self.strip_opt(t);
            if self.types.base(t) == base {
                return t;
            }
        }
        base
    }

    pub(super) fn is_untyped_int(e: &ast::Expr) -> bool {
        match &e.kind {
            E::Int(_, u) => !u,
            E::Unary(UnOp::Neg | UnOp::BitNot, x) => Self::is_untyped_int(x),
            E::Binary(op, a, b)
                if !matches!(
                    op,
                    BinOp::Eq
                        | BinOp::Ne
                        | BinOp::Lt
                        | BinOp::Gt
                        | BinOp::Le
                        | BinOp::Ge
                        | BinOp::In
                        | BinOp::And
                        | BinOp::Or
                        | BinOp::Concat
                ) =>
            {
                Self::is_untyped_int(a) && Self::is_untyped_int(b)
            }
            _ => false,
        }
    }

    fn int_lit(&self, v: i128, unsigned: bool, expected: Option<TyId>, span: Span) -> Result<Expr> {
        let ty = if unsigned {
            UINT
        } else {
            match expected.map(|t| self.strip_opt(t)) {
                Some(t) if is_integer(self.types.base(t)) => t,
                Some(t) if self.types.base(t) == FLOAT => {
                    return Err(
                        Diag::new(span, "Integer literals cannot be used as `float`.")
                            .with_title("TYPE MISMATCH")
                            .with_label("integer literal used where `float` is expected")
                            .with_hint(format!(
                                "Write a decimal point to make it a `float`, e.g. `{v}.0`."
                            )),
                    );
                }
                _ => INT,
            }
        };
        let base = self.types.base(ty);
        let lit = match base {
            BYTE => {
                if !(0..=255).contains(&v) {
                    return Err(Diag::new(
                        span,
                        format!("The literal `{v}` is out of range for `byte` (0 to 255)."),
                    )
                    .with_title("NUMBER OUT OF RANGE")
                    .with_label("outside 0..=255"));
                }
                Lit::Byte(v as u8)
            }
            INT => {
                if v < i64::MIN as i128 || v > i64::MAX as i128 {
                    return Err(Diag::new(
                        span,
                        format!("The literal `{v}` is out of range for `int`."),
                    )
                    .with_title("NUMBER OUT OF RANGE")
                    .with_hint("`int` holds signed 64-bit values (-9223372036854775808 to 9223372036854775807)."));
                }
                Lit::Int(v as i64)
            }
            _ => {
                if v < 0 {
                    return Err(Diag::new(
                        span,
                        format!("The negative value `{v}` cannot be a `uint`."),
                    )
                    .with_title("NUMBER OUT OF RANGE")
                    .with_hint(
                        "`uint` only holds non-negative integers; use `int` for negative values.",
                    ));
                }
                if v > u64::MAX as i128 {
                    return Err(Diag::new(
                        span,
                        format!("The literal `{v}` is out of range for `uint`."),
                    )
                    .with_title("NUMBER OUT OF RANGE")
                    .with_hint(
                        "`uint` holds unsigned 64-bit values (0 to 18446744073709551615).",
                    ));
                }
                Lit::UInt(v as u64)
            }
        };
        Ok(Expr::new(EK::Lit(lit), ty, span))
    }

    pub fn check_expr_opts(
        &mut self,
        e: &ast::Expr,
        expected: Option<TyId>,
        value_needed: bool,
    ) -> Result<Expr> {
        let r = self.check_expr_raw(e, expected, value_needed);
        if let Ok(x) = &r {
            self.idx_expr(e.span, x.ty);
        }
        r
    }

    fn check_expr_raw(
        &mut self,
        e: &ast::Expr,
        expected: Option<TyId>,
        value_needed: bool,
    ) -> Result<Expr> {
        let span = e.span;
        let mk = |kind, ty| Ok(Expr::new(kind, ty, span));
        // named types can be created with the literal syntax of their underlying type
        if let Some(exp) = expected {
            let exp_s = self.strip_opt(exp);
            if let TyKind::Named(_) = self.types.kind(exp_s)
                && matches!(
                    e.kind,
                    E::Array(_) | E::Map(_) | E::Tuple(_) | E::Struct(..) | E::Str(_)
                )
            {
                let under = self.types.base(exp_s);
                let x = self.expect_expr(e, under)?;
                return Ok(Expr::new(EK::Retype(Box::new(x)), exp_s, span));
            }
        }
        match &e.kind {
            E::Int(v, u) => self.int_lit(*v as i128, *u, expected, span),
            E::Unary(UnOp::Neg, inner) if let E::Int(v, u) = inner.kind => {
                if u {
                    return Err(Diag::new(span, "A negative value cannot be a `uint`.")
                        .with_title("NUMBER OUT OF RANGE")
                        .with_hint("Remove the `u` suffix to make this a signed `int`."));
                }
                self.int_lit(-(v as i128), false, expected, span)
            }
            E::Float(f) => mk(EK::Lit(Lit::Float(*f)), self.lit_ty(expected, FLOAT)),
            E::Unary(UnOp::Neg, inner) if let E::Float(f) = inner.kind => {
                mk(EK::Lit(Lit::Float(-f)), self.lit_ty(expected, FLOAT))
            }
            E::Char(c) => mk(EK::Lit(Lit::Char(*c)), self.lit_ty(expected, CHAR)),
            E::Bool(b) => mk(EK::Lit(Lit::Bool(*b)), self.lit_ty(expected, BOOL)),
            E::Str(segs) => {
                let ty = self.lit_ty(expected, STR);
                let lits: Option<String> = (segs.iter())
                    .map(|s| match s {
                        ast::StrSeg::Lit(l) => Some(l.as_str()),
                        ast::StrSeg::Expr(_) => None,
                    })
                    .collect();
                if let Some(s) = lits {
                    return mk(EK::Lit(Lit::Str(s)), ty);
                }
                let parts = (segs.iter())
                    .map(|seg| match seg {
                        ast::StrSeg::Lit(l) => {
                            Ok(Expr::new(EK::Lit(Lit::Str(l.clone())), STR, span))
                        }
                        ast::StrSeg::Expr(x) => {
                            let v = self.check_expr(x, None)?;
                            self.stringify(v)
                        }
                    })
                    .collect::<Result<_>>()?;
                mk(EK::Format(parts), ty)
            }
            E::None => match expected {
                Some(t) if matches!(self.types.kind(t), TyKind::Opt(_)) => mk(EK::None, t),
                Some(t) => {
                    let ts = self.types.show(t);
                    Err(Diag::new(
                        span,
                        format!("I cannot use `none` as `{ts}`, because `{ts}` is not an optional type."),
                    )
                    .with_title("TYPE MISMATCH")
                    .with_hint(format!("Change the type to `{ts}?` if it should allow `none`.")))
                }
                None => Err(Diag::new(
                    span,
                    "I cannot tell what optional type `none` should have here.",
                )
                .with_title("TYPE INFERENCE")
                .with_hint("Assign `none` to a variable with an explicit optional type, like `int? x = none`.")),
            },
            E::Ident(name) => self.check_ident(name, span),
            E::Wildcard => Err(Diag::new(
                span,
                "`_` cannot be used as a value.",
            )
            .with_title("SYNTAX PROBLEM")
            .with_hint("`_` can only be used in patterns or as a discard target (`_ = expr`).")),
            E::Dollar => {
                if self.ctx_ref().dollar.is_empty() {
                    return Err(Diag::new(
                        span,
                        "`$` can only be used inside an array or string index.",
                    )
                    .with_title("INVALID `$`")
                    .with_hint("Inside `x[...]`, `$` stands for the last index (`x.len - 1`)."));
                }
                mk(EK::Dollar, UINT)
            }
            E::Unary(op, inner) => {
                let x = self.check_expr(inner, expected)?;
                let ok = match op {
                    UnOp::Neg => x.ty == INT || x.ty == FLOAT,
                    UnOp::BitNot => is_integer(x.ty),
                    UnOp::Not => x.ty == BOOL,
                };
                if !ok {
                    return self.op_error(span, op.symbol(), x.ty);
                }
                let ty = x.ty;
                mk(EK::Unary(*op, Box::new(x)), ty)
            }
            E::Binary(op, l, r) => self.check_binary(*op, l, r, expected, span),
            E::Call(callee, args) => {
                let (target, args) = self.check_call_parts(callee, args)?;
                match target {
                    Target::Call(c, _, ret) => mk(EK::Call(c, args), ret),
                    Target::Variant(ty, idx, _) => mk(EK::Variant(idx, args), ty),
                }
            }
            E::Generic(..) => {
                if let Some(f) = self.generic_fn_ref(e)? {
                    return mk(EK::FnRef(f), self.fn_ty(f));
                }
                Err(Diag::new(span, "A type cannot be used as a value.")
                    .with_title("NAMING ERROR"))
            }
            E::Builtin(name, ty, args) => self.check_builtin(name, ty.as_ref(), args, span),
            E::Field(base, name) => self.check_field(base, name, span),
            E::Index(base, idx) => {
                let b = self.check_expr(base, None)?;
                match self.check_index(idx, b.ty, span)? {
                    (Index::Tuple(i), t) => mk(EK::TupleIndex(Box::new(b), i), t),
                    (Index::Key(i), t) => mk(EK::Index(Box::new(b), Box::new(i)), t),
                }
            }
            E::Slice(base, lo, hi) => self.check_slice(base, lo, hi, span),
            E::Tuple(items) => {
                let exp =
                    expected
                        .map(|t| self.strip_opt(t))
                        .and_then(|t| match self.types.kind(t) {
                            TyKind::Tuple(ts) if ts.len() == items.len() => Some(ts.clone()),
                            _ => None,
                        });
                let mut xs = Vec::new();
                for (i, it) in items.iter().enumerate() {
                    let x = match &exp {
                        Some(ts) => self.expect_expr(it, ts[i])?,
                        None => self.check_expr(it, None)?,
                    };
                    if !self.storable(x.ty) {
                        return Err(Diag::new(
                            it.span,
                            format!("Values of type `{}` cannot be stored in a tuple.", self.types.show(x.ty)),
                        )
                        .with_title("INVALID ELEMENT TYPE"));
                    }
                    xs.push(x);
                }
                let ty = self.types.tuple(xs.iter().map(|x| x.ty).collect());
                mk(EK::Tuple(xs), ty)
            }
            E::Array(items) => {
                let exp = expected.map(|t| self.strip_opt(t));
                let exp_kind = exp.map(|t| self.types.kind(t).clone());
                if items.is_empty() {
                    return match exp_kind {
                        Some(TyKind::Array(_) | TyKind::Fixed(_, 0)) => {
                            mk(EK::Array(vec![]), exp.unwrap())
                        }
                        Some(TyKind::Map(..)) => mk(EK::Map(vec![]), exp.unwrap()),
                        _ => Err(Diag::new(
                            span,
                            "I cannot infer the element type of this empty `[]` literal.",
                        )
                        .with_title("TYPE INFERENCE")
                        .with_hint("Assign it to a variable with an explicit type, e.g. `int[] xs = []`.")),
                    };
                }
                let (elem, fixed) = match exp_kind {
                    Some(TyKind::Array(e)) => (Some(e), None),
                    Some(TyKind::Fixed(e, n)) => (Some(e), Some(n)),
                    _ => (None, None),
                };
                let mut xs = Vec::new();
                let mut et = elem;
                for it in items {
                    xs.push(self.check_as(it, &mut et)?);
                }
                let et = et.unwrap();
                if !self.storable(et) {
                    return Err(Diag::new(
                        span,
                        format!("Arrays cannot hold values of type `{}`.", self.types.show(et)),
                    )
                    .with_title("INVALID ELEMENT TYPE"));
                }
                let ty = match fixed {
                    Some(n) => {
                        if n as usize != xs.len() {
                            let ts = self.types.show(exp.unwrap());
                            return Err(Diag::new(
                                span,
                                format!(
                                    "I expected exactly {n} elements for `{ts}`, but found {}.",
                                    xs.len()
                                ),
                            )
                            .with_title("ARRAY LENGTH MISMATCH")
                            .with_label(format!("has {} elements, expected {n}", xs.len())));
                        }
                        exp.unwrap()
                    }
                    None => self.types.array(et),
                };
                mk(EK::Array(xs), ty)
            }
            E::Map(entries) => {
                let exp = expected.map(|t| self.strip_opt(t));
                let (mut kt, mut vt) = match exp.map(|t| self.types.kind(t).clone()) {
                    Some(TyKind::Map(k, v)) => (Some(k), Some(v)),
                    _ => (None, None),
                };
                let mut xs = Vec::new();
                for (k, v) in entries {
                    xs.push((self.check_as(k, &mut kt)?, self.check_as(v, &mut vt)?));
                }
                let (kt, vt) = (kt.unwrap(), vt.unwrap());
                self.require_plain(kt, span, "cannot be used as a map key")?;
                let ty = self.types.intern(TyKind::Map(kt, vt));
                mk(EK::Map(xs), ty)
            }
            E::Struct(path, fields) => {
                let Some(ty) = self.type_path(path)? else {
                    return Err(Diag::new(path.span, "I expected a struct type before `{...}`.")
                        .with_title("TYPE MISMATCH"));
                };
                let Some(def) = self.types.struct_def(ty).cloned() else {
                    return Err(Diag::new(
                        path.span,
                        format!("`{}` is not a struct, so it cannot be constructed with `{{...}}`.", self.types.show(ty)),
                    )
                    .with_title("TYPE MISMATCH"));
                };
                let out = self.struct_fields(
                    ty,
                    fields,
                    "is set more than once",
                    (codes::MISSING_FIELD, |name| {
                        format!("This `{}` literal is missing the field `{name}`.", def.name)
                    }),
                    span,
                    |c, v, t| c.expect_expr(v, t),
                )?;
                mk(EK::Struct(out), ty)
            }
            E::FnLit(sig, body) => {
                let (fid, fty) = self.check_nested_fn(sig, body, None)?;
                mk(EK::Closure(fid), fty)
            }
            E::If(ife) => {
                if value_needed && expected.is_none() {
                    return Err(Diag::new(
                        span,
                        "I cannot infer the result type of this `if` expression.",
                    )
                    .with_title("TYPE INFERENCE")
                    .with_hint("Assign this `if` expression to a variable with an explicit type, e.g. `int x = if ... { ... }`."));
                }
                self.check_if(ife, expected.filter(|_| value_needed), span)
            }
            E::Else(opt, fb) => {
                let oexp = expected.map(|t| self.types.opt(t));
                let o = self.check_expr(opt, oexp)?;
                let TyKind::Opt(inner) = *self.types.kind(o.ty) else {
                    return Err(Diag::new(
                        opt.span,
                        format!(
                            "`else` can only be used on optional values, but this has type `{}`.",
                            self.types.show(o.ty)
                        ),
                    )
                    .with_title("TYPE MISMATCH")
                    .with_label(format!("has type `{}`, which is not optional", self.types.show(o.ty))));
                };
                let fallback = match fb {
                    ast::ElseFallback::Expr(x) => {
                        Fallback::Expr(Box::new(self.expect_expr(x, inner)?))
                    }
                    ast::ElseFallback::Block(b) => {
                        let id = self.new_jump();
                        Fallback::Block(self.value_block(b, id, inner, value_needed, "else")?, id)
                    }
                };
                mk(EK::Else(Box::new(o), fallback), inner)
            }
            E::Catch(x, name, name_span, b) => {
                let (v, inner) = self.check_error_union(x, "catch")?;
                let id = self.new_jump();
                self.push_scope();
                let local = if name == "_" {
                    None
                } else {
                    self.ix.scopes.push(b.span);
                    let l = self.declare_local(name, ERROR, false, LocalKind::Normal, *name_span);
                    self.ix.scopes.pop();
                    Some(l)
                };
                let blk = if inner == VOID {
                    Ok(self.check_block(b))
                } else {
                    self.value_block(b, id, inner, value_needed, "catch")
                };
                self.pop_scope();
                let blk = blk?;
                mk(EK::Catch(Box::new(v), local, blk, id), inner)
            }
            E::Try(x) => {
                self.require_throwing(span, "`try`")?;
                let (v, inner) = self.check_error_union(x, "try")?;
                mk(EK::Try(Box::new(v)), inner)
            }
            E::Async(call) => {
                let not_call = || {
                    Err(Diag::new(
                        call.span,
                        "`async` must be followed by a function call.",
                    )
                    .with_title("INVALID ASYNC")
                    .with_hint("Write `async some_fn(args...)` to run a function asynchronously."))
                };
                let E::Call(callee, args) = &call.kind else {
                    return not_call();
                };
                let (Target::Call(c, _, ret), args) = self.check_call_parts(callee, args)? else {
                    return not_call();
                };
                if ret == NEVER {
                    return Err(Diag::new(
                        span,
                        "A function returning `never` cannot be run with `async`.",
                    )
                    .with_title("INVALID ASYNC"));
                }
                let ty = self.types.intern(TyKind::Fut(ret));
                mk(EK::Async(c, args), ty)
            }
            E::Error => Err(Diag::new(span, String::new())),
            E::Await(x) => {
                let v = self.check_expr(x, None)?;
                let TyKind::Fut(inner) = *self.types.kind(v.ty) else {
                    return Err(Diag::new(
                        x.span,
                        format!(
                            "`await` expects a future (`fut T`), but this expression has type `{}`.",
                            self.types.show(v.ty)
                        ),
                    )
                    .with_title("TYPE MISMATCH")
                    .with_label(format!("has type `{}`, not a future", self.types.show(v.ty))));
                };
                mk(EK::Await(Box::new(v)), inner)
            }
        }
    }

    pub fn stringify(&self, v: Expr) -> Result<Expr> {
        let span = v.span;
        let kind = if v.ty == STR || v.ty == ERROR {
            EK::Retype(Box::new(v))
        } else {
            self.require_plain(v.ty, span, "cannot be converted to a string")?;
            EK::ToStr(Box::new(v))
        };
        Ok(Expr::new(kind, STR, span))
    }

    /// The block of `else` or `catch` (`kw`), which gives a value of type `ty` with jump `id`.
    fn value_block(
        &mut self,
        b: &ast::Block,
        id: JumpId,
        ty: TyId,
        value_needed: bool,
        kw: &str,
    ) -> Result<Block> {
        let blk = self.check_jump_block(b, id, JumpKind::Value(ty), None);
        if value_needed && flow::block_completes(&blk) {
            return Err(Diag::new(
                b.span,
                format!("This `{kw}` block can finish without producing a value."),
            )
            .with_title("MISSING VALUE")
            .with_hint(
                "Provide a value with `break <value>`, or leave the enclosing function with `return` or `throw`.",
            ));
        }
        Ok(blk)
    }

    /// Check `e` as the type in `ty`, or, when it is not known yet, infer it from `e`.
    fn check_as(&mut self, e: &ast::Expr, ty: &mut Option<TyId>) -> Result<Expr> {
        if let Some(t) = *ty {
            self.expect_expr(e, t)
        } else {
            let x = self.check_expr(e, None)?;
            *ty = Some(x.ty);
            Ok(x)
        }
    }

    fn check_ident(&mut self, name: &str, span: Span) -> Result<Expr> {
        if let Some((v, ty)) = self.resolve_var(name, span)? {
            self.idx_var_ref(v, span);
            self.reject_mutex(name, ty, span)?;
            return Ok(Expr::new(EK::Var(v), ty, span));
        }
        // a generic constant: `N` in `fn f<uint N>`
        if let Some(&t) = self.ctx_ref().tparams.get(name)
            && let TyKind::Const(ty, v) = *self.types.kind(t)
        {
            let def = self.ctx_ref().tspans.get(name).copied();
            let hover = format!("{} {name}", self.types.show(ty));
            self.idx_ref(span, def, hover);
            return self.int_lit(v, false, Some(ty), span);
        }
        let m = self.module();
        match self.mods[m].syms.get(name).map(|e| e.sym.clone()) {
            Some(Sym::Fn { func: Some(f), .. }) => Ok(self.fn_ref(f, name, span)),
            Some(Sym::Fn { func: None, .. }) => Err(Diag::new(
                span,
                format!("The generic function `{name}` requires explicit type arguments."),
            )
            .with_title("MISSING TYPE ARGUMENTS")
            .with_hint(format!("Specify the type arguments explicitly: `{name}<...>(...)`."))),
            Some(Sym::Struct { .. } | Sym::Enum { .. } | Sym::Type(_)) => Err(Diag::new(
                span,
                format!("`{name}` is a type, not a value."),
            )
            .with_title("NAMING ERROR")
            .with_hint(format!(
                "To construct a struct, write `{name}{{...}}`; for an enum variant, write `{name}.Variant`."
            ))),
            Some(Sym::Globals(_)) => unreachable!(),
            None => {
                if self.is_alias(m, name) {
                    Err(Diag::new(span, format!("`{name}` is a module, not a value."))
                        .with_title("NAMING ERROR")
                        .with_hint(format!("Access a member of the module with `{name}.member`.")))
                } else {
                    let suggestions = self.suggest_value_names(m, name);
                    let mut d = Diag::new(
                        span,
                        format!("I cannot find a variable or function named `{name}`."),
                    )
                    .with_title("NAMING ERROR")
                    .with_label("not found in this scope")
                    .with_code(codes::UNKNOWN_NAME, &[name]);
                    if let Some(detail) = crate::diag::format_suggestions(&suggestions) {
                        d = d.with_detail(detail);
                    }
                    Err(d)
                }
            }
        }
    }

    fn suggest_value_names(&self, m: usize, name: &str) -> Vec<String> {
        let mut names: Vec<&str> = Vec::new();
        for ctx in &self.fns {
            for scope in &ctx.scopes {
                for (n, _) in scope {
                    names.push(n.as_str());
                }
            }
            for (n, &t) in &ctx.tparams {
                if matches!(self.types.kind(t), TyKind::Const(..)) {
                    names.push(n.as_str());
                }
            }
        }
        for (n, e) in &self.mods[m].syms {
            if matches!(e.sym, Sym::Fn { .. } | Sym::Globals(_)) {
                names.push(n.as_str());
            }
        }
        for alias in self.mods[m].imports.keys() {
            names.push(alias.as_str());
        }
        for alias in self.mods[m].externs.keys() {
            names.push(alias.as_str());
        }
        crate::diag::suggest_similar(name, names)
    }

    /// `x[a:b]`. Slicing a fixed-size array with constant bounds (literals, generic constants,
    /// `$`) gives a fixed-size array; otherwise the result is a dynamic array,
    /// or a `str` for strings, and the bounds are checked at run time.
    fn check_slice(
        &mut self,
        base: &ast::Expr,
        lo: &ast::Expr,
        hi: &ast::Expr,
        span: Span,
    ) -> Result<Expr> {
        let b = self.check_expr(base, None)?;
        let (result, fixed) = match self.types.kind(self.types.base(b.ty)).clone() {
            TyKind::Array(_) | TyKind::Str => (b.ty, None),
            TyKind::Fixed(el, n) => (self.types.array(el), Some((el, n))),
            _ => {
                return Err(Diag::new(
                    span,
                    format!(
                        "I cannot slice a value of type `{}`; only arrays and strings can be sliced.",
                        self.types.show(b.ty)
                    ),
                )
                .with_title("INVALID SLICE"));
            }
        };
        let mut lo = self.seq_index(lo, b.ty)?;
        let mut hi = self.seq_index(hi, b.ty)?;
        let mut ty = result;
        if let Some((el, n)) = fixed {
            let dollar = n as i128 - 1;
            let l = const_index(&lo, dollar);
            let h = const_index(&hi, dollar);
            if let (Some(l), Some(h)) = (l, h) {
                // inclusive bounds, so a slice holds at least one value
                if l > h {
                    return Err(Diag::new(
                        span,
                        format!("Slice `[{l}:{h}]` starts after it ends."),
                    )
                    .with_title("INVALID SLICE")
                    .with_hint("Slice bounds are inclusive and must satisfy `start <= end`."));
                }
                if l < 0 || h >= n as i128 {
                    let ts = self.types.show(b.ty);
                    return Err(Diag::new(
                        span,
                        format!("Slice `[{l}:{h}]` is out of bounds for `{ts}`."),
                    )
                    .with_title("SLICE OUT OF BOUNDS")
                    .with_hint(format!(
                        "Valid indices for `{ts}` are 0 through {}.",
                        n.saturating_sub(1)
                    )));
                }
                ty = self.types.intern(TyKind::Fixed(el, (h - l + 1) as u64));
                // the bounds are known: use their values
                lo = Expr::new(EK::Lit(Lit::UInt(l as u64)), UINT, lo.span);
                hi = Expr::new(EK::Lit(Lit::UInt(h as u64)), UINT, hi.span);
            }
        }
        Ok(Expr::new(
            EK::Slice(Box::new(b), Box::new(lo), Box::new(hi)),
            ty,
            span,
        ))
    }

    /// The operand of `catch` or `try` (`kw`), which must be an error union, and its value type.
    fn check_error_union(&mut self, x: &ast::Expr, kw: &str) -> Result<(Expr, TyId)> {
        let v = self.check_expr(x, None)?;
        let TyKind::ErrU(inner) = *self.types.kind(v.ty) else {
            let ty = self.types.show(v.ty);
            return Err(Diag::new(
                x.span,
                format!(
                    "`{kw}` can only be used on error unions (`T!`), but this has type `{ty}`."
                ),
            )
            .with_title("TYPE MISMATCH")
            .with_label(format!("has type `{ty}`, not an error union")));
        };
        Ok((v, inner))
    }
}

/// The value of a slice bound known at compile time: integer literals (generic constants are
/// lowered to literals), `$` (`dollar`), and arithmetic on them.
fn const_index(e: &Expr, dollar: i128) -> Option<i128> {
    match &e.kind {
        EK::Lit(Lit::Int(v)) => Some(*v as i128),
        EK::Lit(Lit::UInt(v)) => Some(*v as i128),
        EK::Lit(Lit::Byte(v)) => Some(*v as i128),
        EK::Dollar => Some(dollar),
        EK::Unary(UnOp::Neg, x) => Some(-const_index(x, dollar)?),
        EK::Binary(op, a, b) => {
            let (a, b) = (const_index(a, dollar)?, const_index(b, dollar)?);
            generics::const_binop(*op, a, b)
        }
        _ => None,
    }
}
