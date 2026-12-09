//! Pattern checking and exhaustiveness.

use super::*;
use crate::ast::ExprKind as E;

impl Checker {
    /// A pattern matching values of type `ty`. Anything that is not a binding or the shape of
    /// a tuple, array, enum variant or struct is a value, compared with `==`.
    pub fn check_pattern(&mut self, p: &ast::Expr, ty: TyId, multi: bool) -> Result<Pat> {
        let span = p.span;
        match &p.kind {
            E::Wildcard => return Ok(Pat::Wild),
            // an existing name is compared; otherwise the identifier binds a new variable
            E::Ident(name)
                if self.resolve_var(name, span)?.is_none() && !self.is_value_symbol(name) =>
            {
                if multi {
                    return Err(Diag::new(
                        span,
                        "Patterns with multiple alternatives cannot bind variables.",
                    )
                    .with_title("INVALID PATTERN")
                    .with_hint(
                        "Split this into separate branches if you need to bind the value.",
                    ));
                }
                let l = self.declare_local(name, ty, false, LocalKind::Normal, span);
                self.idx_type_hint(span, ty);
                return Ok(Pat::Bind(l));
            }
            E::Tuple(items) => {
                if let TyKind::Tuple(ts) = self.types.kind(ty).clone() {
                    if ts.len() != items.len() {
                        return Err(Diag::new(
                            span,
                            format!(
                                "I expected a tuple pattern with {} elements, but found {}.",
                                ts.len(),
                                items.len()
                            ),
                        )
                        .with_title("PATTERN MISMATCH"));
                    }
                    return Ok(Pat::Tuple(self.check_patterns(items, ts, multi)?));
                }
            }
            E::Array(items) => {
                if let TyKind::Array(e) | TyKind::Fixed(e, _) = *self.types.kind(ty) {
                    if let TyKind::Fixed(_, n) = *self.types.kind(ty)
                        && n as usize != items.len()
                    {
                        return Err(Diag::new(
                            span,
                            format!(
                                "I expected {n} elements to match `{}`, but found {}.",
                                self.types.show(ty),
                                items.len()
                            ),
                        )
                        .with_title("PATTERN MISMATCH"));
                    }
                    let ts = vec![e; items.len()];
                    return Ok(Pat::Array(self.check_patterns(items, ts, multi)?));
                }
            }
            E::Call(callee, args) => {
                if let E::Field(base, vname) = &callee.kind
                    && let Some(ety) = self.type_path(base)?
                {
                    let idx = self.variant_of(ety, ty, vname, span)?;
                    let payload = self.types.enum_def(ety).unwrap().variants[idx].1.clone();
                    if payload.len() != args.len() {
                        let noun = if payload.len() == 1 {
                            "value"
                        } else {
                            "values"
                        };
                        return Err(Diag::new(
                            span,
                            format!(
                                "Variant `{vname}` holds {} {noun}, but this pattern has {}.",
                                payload.len(),
                                args.len()
                            ),
                        )
                        .with_title("PATTERN MISMATCH"));
                    }
                    let ps = self.check_patterns(args, payload, multi)?;
                    return Ok(Pat::Variant(idx, ps));
                }
            }
            E::Field(base, vname) => {
                if let Some(ety) = self.type_path(base)? {
                    let idx = self.variant_of(ety, ty, vname, span)?;
                    let payload = &self.types.enum_def(ety).unwrap().variants[idx].1;
                    if !payload.is_empty() {
                        return Err(Diag::new(
                            span,
                            format!(
                                "Variant `{vname}` carries a payload and cannot be matched bare."
                            ),
                        )
                        .with_title("PATTERN MISMATCH")
                        .with_hint(format!("Match its payload with `{vname}(...)`.")));
                    }
                    return Ok(Pat::Variant(idx, vec![]));
                }
            }
            E::Struct(path, fields) => {
                let Some(sty) = self.type_path(path)? else {
                    return Err(
                        Diag::new(path.span, "I expected a struct type in this pattern.")
                            .with_title("PATTERN MISMATCH"),
                    );
                };
                self.same_type(ty, sty, span)?;
                let out = self.struct_fields(
                    sty,
                    fields,
                    "appears more than once",
                    (codes::MISSING_PATTERN_FIELD, |name| {
                        format!("This struct pattern is missing the field `{name}`.")
                    }),
                    span,
                    |c, v, t| c.check_pattern(v, t, multi),
                )?;
                return Ok(Pat::Struct(out));
            }
            _ => {}
        }
        let v = self.expect_expr(p, ty)?;
        self.require_plain(ty, span, "values cannot be compared")?;
        Ok(Pat::Value(v))
    }

    /// Patterns for `items`, matching values of the types `tys` in order.
    fn check_patterns(
        &mut self,
        items: &[ast::Expr],
        tys: Vec<TyId>,
        multi: bool,
    ) -> Result<Vec<Pat>> {
        (items.iter().zip(tys))
            .map(|(it, t)| self.check_pattern(it, t, multi))
            .collect()
    }

    fn is_value_symbol(&self, name: &str) -> bool {
        let m = self.module();
        matches!(
            self.mods[m].syms.get(name).map(|e| &e.sym),
            Some(Sym::Fn { .. })
        )
    }

    /// An error unless a pattern of type `found` matches values of type `expected`.
    fn same_type(&self, expected: TyId, found: TyId, span: Span) -> Result<()> {
        if expected == found {
            return Ok(());
        }
        let (e, f) = (self.types.show(expected), self.types.show(found));
        Err(
            Diag::new(span, format!("I expected `{e}`, but found `{f}`."))
                .with_title("TYPE MISMATCH")
                .with_label(format!("has type `{f}`"))
                .with_detail(crate::diag::type_mismatch_detail(&f, &e)),
        )
    }

    fn variant_of(&self, ety: TyId, ty: TyId, vname: &str, span: Span) -> Result<usize> {
        self.same_type(ty, ety, span)?;
        self.enum_variant(ety, vname, span)
    }

    /// The index of the variant `vname` of the enum `ety`.
    pub fn enum_variant(&self, ety: TyId, vname: &str, span: Span) -> Result<usize> {
        let Some(def) = self.types.enum_def(ety) else {
            return Err(
                Diag::new(span, format!("`{}` is not an enum.", self.types.show(ety)))
                    .with_title("TYPE MISMATCH"),
            );
        };
        def.variants
            .iter()
            .position(|(n, _)| n == vname)
            .ok_or_else(|| {
                let suggestions = crate::diag::suggest_similar(
                    vname,
                    def.variants.iter().map(|(n, _)| n.as_str()),
                );
                let mut d = Diag::new(
                    span,
                    format!("Enum `{}` has no variant named `{vname}`.", def.name),
                )
                .with_title("UNKNOWN VARIANT")
                .with_label(format!("no variant `{vname}` on `{}`", def.name));
                if let Some(detail) = crate::diag::format_suggestions(&suggestions) {
                    d = d.with_detail(detail);
                }
                if let Some(&def_sp) = self.ix.type_spans.get(&ety) {
                    d = d.with_related(def_sp, format!("`{}` is defined here", def.name));
                }
                d
            })
    }

    // ------------------------------------------------------------ exhaustiveness

    pub fn exhaustive(&self, arms: &[Arm], ty: TyId) -> bool {
        let rows: Vec<Vec<Pat>> = arms
            .iter()
            .flat_map(|a| a.patterns.iter().map(|p| vec![p.clone()]))
            .collect();
        self.matrix_exhaustive(&rows, &[ty])
    }

    fn is_wild(p: &Pat) -> bool {
        matches!(p, Pat::Wild | Pat::Bind(_))
    }

    fn matrix_exhaustive(&self, rows: &[Vec<Pat>], tys: &[TyId]) -> bool {
        if tys.is_empty() {
            return !rows.is_empty();
        }
        if rows.is_empty() {
            return false;
        }
        let t = tys[0];
        let rest = &tys[1..];
        // rows with a wildcard first column
        let default: Vec<Vec<Pat>> = rows
            .iter()
            .filter(|r| Self::is_wild(&r[0]))
            .map(|r| r[1..].to_vec())
            .collect();
        if default.len() == rows.len() {
            // no constructor in this column: it is irrelevant
            return self.matrix_exhaustive(&default, rest);
        }
        let is_lit =
            |p: &Pat, lit: &Lit| matches!(p, Pat::Value(Expr { kind: EK::Lit(x), .. }) if x == lit);
        // the rows matching the literal `lit` (or anything) in the first column
        let lit_rows = |lit: Lit| -> Vec<Vec<Pat>> {
            (rows.iter())
                .filter(|r| Self::is_wild(&r[0]) || is_lit(&r[0], &lit))
                .map(|r| r[1..].to_vec())
                .collect()
        };
        match self.types.kind(t).clone() {
            TyKind::Bool => [true, false]
                .into_iter()
                .all(|b| self.matrix_exhaustive(&lit_rows(Lit::Bool(b)), rest)),
            // all the values are listed
            TyKind::Byte
                if (0..=255).all(|b| rows.iter().any(|r| is_lit(&r[0], &Lit::Byte(b)))) =>
            {
                (0..=255).all(|b| self.matrix_exhaustive(&lit_rows(Lit::Byte(b)), rest))
            }
            TyKind::Enum(i) => {
                let variants = self.types.enums[i as usize].variants.clone();
                variants.iter().enumerate().all(|(vi, (_, payload))| {
                    self.expand_product(rows, payload, rest, |p| match p {
                        Pat::Variant(x, ps) if *x == vi => Some(ps.clone()),
                        _ => None,
                    })
                })
            }
            TyKind::Tuple(ts) => self.expand_product(rows, &ts, rest, |p| match p {
                Pat::Tuple(ps) => Some(ps.clone()),
                _ => None,
            }),
            TyKind::Struct(i) => {
                let ts: Vec<TyId> = (self.types.structs[i as usize].fields.iter())
                    .map(|f| f.1)
                    .collect();
                self.expand_product(rows, &ts, rest, |p| match p {
                    Pat::Struct(ps) => Some(ps.clone()),
                    _ => None,
                })
            }
            TyKind::Fixed(e, n) => {
                let ts = vec![e; n as usize];
                self.expand_product(rows, &ts, rest, |p| match p {
                    Pat::Array(ps) => Some(ps.clone()),
                    _ => None,
                })
            }
            _ => self.matrix_exhaustive(&default, rest),
        }
    }

    /// The rows whose first column matches the product `ts` (a wildcard, or a pattern `get`
    /// splits into its parts), with that column expanded into the parts.
    fn expand_product(
        &self,
        rows: &[Vec<Pat>],
        ts: &[TyId],
        rest: &[TyId],
        get: impl Fn(&Pat) -> Option<Vec<Pat>>,
    ) -> bool {
        let sub: Vec<Vec<Pat>> = (rows.iter())
            .filter_map(|r| {
                let mut row = match &r[0] {
                    p if Self::is_wild(p) => vec![Pat::Wild; ts.len()],
                    p => get(p)?,
                };
                row.extend_from_slice(&r[1..]);
                Some(row)
            })
            .collect();
        let tys: Vec<TyId> = ts.iter().chain(rest).copied().collect();
        self.matrix_exhaustive(&sub, &tys)
    }

    pub(super) fn check_if(
        &mut self,
        ife: &ast::IfExpr,
        value_ty: Option<TyId>,
        span: Span,
    ) -> Result<Expr> {
        let id = self.new_jump();
        let scrutinee = match &ife.scrutinee {
            Some(s) => {
                let x = self.check_expr(s, None)?;
                match self.types.kind(x.ty) {
                    TyKind::Map(..) => {
                        return Err(Diag::new(
                            s.span,
                            "Maps cannot be matched directly in an `if`.",
                        )
                        .with_title("INVALID MATCH")
                        .with_hint("Use a bare `if { ... }` with boolean conditions instead."));
                    }
                    TyKind::Fn(..) | TyKind::Fut(_) | TyKind::Void => {
                        return Err(Diag::new(
                            s.span,
                            format!(
                                "Values of type `{}` cannot be matched.",
                                self.types.show(x.ty)
                            ),
                        )
                        .with_title("INVALID MATCH"));
                    }
                    _ => {}
                }
                Some(x)
            }
            None => None,
        };
        self.ctx().jumps.push(JumpCtx {
            id,
            kind: value_ty.map_or(JumpKind::If, JumpKind::Value),
            label: ife.label.clone(),
        });
        let r = (|| {
            let mut arms = Vec::new();
            for arm in &ife.arms {
                self.push_scope();
                self.ix.scopes.push(arm.span);
                let res = (|| {
                    let pats = (arm.patterns.iter())
                        .map(|p| match &scrutinee {
                            Some(s) => self.check_pattern(p, s.ty, arm.patterns.len() > 1),
                            None if matches!(p.kind, E::Wildcard) => Ok(Pat::Wild),
                            None => Ok(Pat::Cond(self.expect_expr(p, BOOL)?)),
                        })
                        .collect::<Result<_>>()?;
                    let body = self.check_block(&arm.body);
                    if value_ty.is_some() && flow::block_completes(&body) {
                        return Err(Diag::new(
                            arm.body.span,
                            "This `if` branch can finish without producing a value.",
                        )
                        .with_title("MISSING VALUE")
                        .with_hint("Provide a value with `break <value>`, or leave the scope with `return` or `throw`."));
                    }
                    Ok(Arm {
                        patterns: pats,
                        body,
                    })
                })();
                self.ix.scopes.pop();
                self.pop_scope();
                arms.push(res?);
            }
            Ok(arms)
        })();
        self.ctx().jumps.pop();
        let arms = r?;
        let exhaustive = match &scrutinee {
            Some(s) => self.exhaustive(&arms, s.ty),
            None => arms.iter().any(|a| {
                a.patterns.iter().any(|p| match p {
                    Pat::Wild => true,
                    Pat::Cond(e) => matches!(e.kind, EK::Lit(Lit::Bool(true))),
                    _ => false,
                })
            }),
        };
        if !exhaustive {
            let mut d = Diag::new(
                span,
                "This `if` does not cover every possible value (branches are not exhaustive).",
            )
            .with_title("NON-EXHAUSTIVE IF")
            .with_code(codes::NOT_EXHAUSTIVE, &[]);
            if let Some(s) = &scrutinee {
                if let Some(missing) = self.missing_cases(&arms, s.ty) {
                    d = d.with_detail(missing);
                }
                if let Some(&def_sp) = self.ix.type_spans.get(&s.ty) {
                    d = d.with_related(
                        def_sp,
                        format!("`{}` is defined here", self.types.show(s.ty)),
                    );
                }
            }
            d = d.with_hint(
                "Add branches for the missing cases, or add a fallback `_ -> { ... }` branch.",
            );
            return Err(d);
        }
        let kind = EK::If(Box::new(If {
            id,
            scrutinee,
            arms,
        }));
        Ok(Expr::new(kind, value_ty.unwrap_or(VOID), span))
    }

    fn missing_cases(&self, arms: &[Arm], ty: TyId) -> Option<String> {
        let rows: Vec<Vec<Pat>> = arms
            .iter()
            .flat_map(|a| a.patterns.iter().map(|p| vec![p.clone()]))
            .collect();
        match self.types.kind(ty).clone() {
            TyKind::Enum(i) => {
                let def = &self.types.enums[i as usize];
                let mut missing = Vec::new();
                for (vi, (vname, payload)) in def.variants.iter().enumerate() {
                    let covered = self.expand_product(&rows, payload, &[], |p| match p {
                        Pat::Variant(x, ps) if *x == vi => Some(ps.clone()),
                        _ => None,
                    });
                    if !covered {
                        if payload.is_empty() {
                            missing.push(format!("{}.{vname}", def.name));
                        } else {
                            let blanks = vec!["_"; payload.len()].join(", ");
                            missing.push(format!("{}.{vname}({blanks})", def.name));
                        }
                    }
                }
                if missing.is_empty() {
                    return None;
                }
                let mut s = String::from("You are missing branches for:\n");
                for m in missing {
                    s.push_str("\n    ");
                    s.push_str(&m);
                }
                Some(s)
            }
            TyKind::Bool => {
                let has = |val: bool| {
                    rows.iter().any(|r| {
                        Self::is_wild(&r[0])
                            || matches!(&r[0], Pat::Value(Expr { kind: EK::Lit(Lit::Bool(b)), .. }) if *b == val)
                    })
                };
                let mut missing = Vec::new();
                if !has(true) {
                    missing.push("true");
                }
                if !has(false) {
                    missing.push("false");
                }
                (!missing.is_empty()).then(|| format!("Missing case: `{}`.", missing.join("`, `")))
            }
            _ => None,
        }
    }
}
