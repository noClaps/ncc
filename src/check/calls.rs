//! Function calls, member access, qualified paths and struct literals.

use super::*;
use crate::ast::ExprKind as E;

/// A resolved call target.
pub(super) enum Target {
    Call(Callee, Vec<TyId>, TyId),
    Variant(TyId, usize, Vec<TyId>),
}

impl Checker {
    /// A reference to the function `f` as a value.
    pub(super) fn fn_ref(&mut self, f: FuncId, name: &str, span: Span) -> Expr {
        self.idx_fn_ref(f, name, span);
        Expr::new(EK::FnRef(f), self.fn_ty(f), span)
    }

    /// The function type of `f`.
    pub(super) fn fn_ty(&mut self, f: FuncId) -> TyId {
        let (ps, r) = self.sigs[f].clone();
        self.types.intern(TyKind::Fn(ps, r))
    }

    /// Is this identifier a module alias (not shadowed by a variable)?
    fn module_alias(&mut self, e: &ast::Expr) -> Result<Option<String>> {
        if let E::Ident(n) = &e.kind {
            let m = self.module();
            if self.is_alias(m, n) && self.resolve_var(n, e.span)?.is_none() {
                self.ix.used_aliases.borrow_mut().insert((m, n.clone()));
                return Ok(Some(n.clone()));
            }
        }
        Ok(None)
    }

    /// `name` or `alias.name` (with `alias` a module): the module alias and the name.
    fn qualified_name(&mut self, e: &ast::Expr) -> Result<Option<(Option<String>, String)>> {
        Ok(match &e.kind {
            E::Ident(n) => Some((None, n.clone())),
            E::Field(base, n) => self.module_alias(base)?.map(|a| (Some(a), n.clone())),
            _ => None,
        })
    }

    /// Resolve an expression that names a type (`Foo`, `Foo<int>`, `mod.Foo`).
    pub fn type_path(&mut self, e: &ast::Expr) -> Result<Option<TyId>> {
        let span = e.span;
        let (path, args) = match &e.kind {
            E::Generic(inner, args) => (inner.as_ref(), args.clone()),
            E::Ident(n) if self.resolve_var(n, span)?.is_some() => return Ok(None),
            _ => (e, vec![]),
        };
        let Some((module, name)) = self.qualified_name(path)? else {
            return Ok(None);
        };
        let m = self.module();
        if module.is_none()
            && args.is_empty()
            && let Some(&t) = self.ctx_ref().tparams.get(&name)
        {
            // a generic constant is a value
            return Ok((!matches!(self.types.kind(t), TyKind::Const(..))).then_some(t));
        }
        let sym = match &module {
            Some(alias) if self.mods[m].externs.contains_key(alias) => return Ok(None),
            _ => match self.lookup_sym(m, module.as_deref(), &name, span) {
                Ok(s) => s,
                Err(d) => return if module.is_some() { Err(d) } else { Ok(None) },
            },
        };
        match sym {
            Some((_, Sym::Struct { .. } | Sym::Enum { .. } | Sym::Type(_))) => {
                let te = ast::TypeExpr::Named {
                    module,
                    name,
                    args,
                    span,
                };
                let tp = self.tparams();
                Ok(Some(self.resolve_type(&te, m, &tp)?))
            }
            _ => Ok(None),
        }
    }

    /// `name<T>` referring to a generic function: instantiate it.
    pub(super) fn generic_fn_ref(&mut self, e: &ast::Expr) -> Result<Option<FuncId>> {
        let E::Generic(inner, targs) = &e.kind else {
            return Ok(None);
        };
        let Some((module, name)) = self.qualified_name(inner)? else {
            return Ok(None);
        };
        let m = self.module();
        match self.lookup_sym(m, module.as_deref(), &name, e.span)? {
            Some((dm, Sym::Fn { decl, func: None })) => {
                let tp = self.tparams();
                let args = targs
                    .iter()
                    .map(|t| self.resolve_targ(t, m, &tp))
                    .collect::<Result<_>>()?;
                Ok(Some(self.instantiate_fn(dm, decl, args, e.span)?))
            }
            Some((_, Sym::Fn { func: Some(_), .. })) => Err(Diag::new(
                e.span,
                format!("`{name}` is not a generic function, so it does not take type arguments."),
            )
            .with_title("UNEXPECTED TYPE ARGUMENTS")
            .with_hint(format!("Call it without `<...>`: `{name}(...)`."))),
            _ => Ok(None),
        }
    }

    fn resolve_target(&mut self, callee: &ast::Expr) -> Result<Target> {
        let span = callee.span;
        // enum variant constructors and module members
        if let E::Field(base, name) = &callee.kind {
            if let Some(alias) = self.module_alias(base)? {
                let m = self.module();
                if let Some(tab) = self.mods[m].externs.get(&alias) {
                    let Some(&id) = tab.get(name) else {
                        let suggestions =
                            crate::diag::suggest_similar(name, tab.keys().map(String::as_str));
                        let mut d = Diag::new(
                            span,
                            format!("Extern block `{alias}` has no function named `{name}`."),
                        )
                        .with_title("UNKNOWN EXTERN FUNCTION");
                        if let Some(detail) = crate::diag::format_suggestions(&suggestions) {
                            d = d.with_detail(detail);
                        }
                        return Err(d);
                    };
                    let x = &self.externs[id];
                    let (ps, r) = (x.params.clone(), x.ret);
                    if let Some((def, detail)) = self.ix.extern_decls.get(&id).cloned() {
                        self.idx_ref(span, Some(def), format!("extern {detail}"));
                    } else {
                        let hover = format!("extern fn {}", x.name);
                        self.idx_ref(span, None, hover);
                    }
                    return Ok(Target::Call(Callee::Extern(id), ps, r));
                }
                match self.lookup_sym(m, Some(&alias), name, span)? {
                    Some((_, Sym::Fn { func: Some(f), .. })) => {
                        return Ok(self.direct_target(f, name, span));
                    }
                    Some((_, Sym::Fn { func: None, .. })) => {
                        return Err(Diag::new(
                            span,
                            format!(
                                "The generic function `{alias}.{name}` requires explicit type arguments."
                            ),
                        )
                        .with_title("MISSING TYPE ARGUMENTS")
                        .with_hint(format!("Write `{alias}.{name}<...>(...)`.")));
                    }
                    _ => {}
                }
            } else if let Some(ty) = self.type_path(base)? {
                let idx = self.enum_variant(ty, name, span)?;
                self.idx_variant_ref(ty, idx, span);
                let payload = self.types.enum_def(ty).unwrap().variants[idx].1.clone();
                return Ok(Target::Variant(ty, idx, payload));
            }
        }
        if let Some(f) = self.generic_fn_ref(callee)? {
            let fname = self
                .funcs
                .get(f)
                .and_then(|x| x.as_ref())
                .map_or_else(|| "fn".into(), |x| x.name.clone());
            // indexed at the name, without the type arguments
            let at = match &callee.kind {
                E::Generic(inner, _) => inner.span,
                _ => callee.span,
            };
            return Ok(self.direct_target(f, &fname, at));
        }
        if let E::Ident(name) = &callee.kind
            && self.resolve_var(name, span)?.is_none()
        {
            let m = self.module();
            if let Some(Sym::Fn { func: Some(f), .. }) =
                self.mods[m].syms.get(name).map(|e| e.sym.clone())
            {
                return Ok(self.direct_target(f, name, span));
            }
        }
        let v = self.check_expr(callee, None)?;
        match self.types.kind(v.ty).clone() {
            TyKind::Fn(ps, r) => Ok(Target::Call(Callee::Value(Box::new(v)), ps, r)),
            _ => {
                let ts = self.types.show(v.ty);
                Err(Diag::new(
                    span,
                    format!(
                        "This value has type `{ts}`, which is not a function and cannot be called."
                    ),
                )
                .with_title("NOT A FUNCTION")
                .with_label(format!("has type `{ts}`")))
            }
        }
    }

    pub(super) fn check_call_parts(
        &mut self,
        callee: &ast::Expr,
        args: &[ast::Expr],
    ) -> Result<(Target, Vec<Expr>)> {
        let mut target = self.resolve_target(callee)?;
        let params = match &target {
            Target::Call(_, ps, _) | Target::Variant(_, _, ps) => ps.clone(),
        };
        if params.len() != args.len() {
            let title = if args.len() > params.len() {
                "TOO MANY ARGUMENTS"
            } else {
                "TOO FEW ARGUMENTS"
            };
            let noun = if params.len() == 1 {
                "argument"
            } else {
                "arguments"
            };
            let mut d = Diag::new(
                callee.span,
                format!(
                    "This call expects {} {noun}, but got {}.",
                    params.len(),
                    args.len()
                ),
            )
            .with_title(title)
            .with_label(format!(
                "expected {} {noun}, got {}",
                params.len(),
                args.len()
            ));
            match &target {
                Target::Call(Callee::Direct(f), ..) => {
                    if let Some(&def) = self.ix.fn_spans.get(f) {
                        d = d.with_related(def, "function defined here");
                    }
                }
                Target::Call(Callee::Extern(id), ..) => {
                    if let Some((def, _)) = self.ix.extern_decls.get(id) {
                        d = d.with_related(*def, "extern function declared here");
                    }
                }
                Target::Variant(ty, idx, _) => {
                    if let Some(sp) = self
                        .ix
                        .index
                        .variant_spans
                        .get(ty)
                        .and_then(|v| v.get(*idx))
                    {
                        d = d.with_related(*sp, "enum variant defined here");
                    }
                }
                _ => {}
            }
            return Err(d);
        }
        if let Target::Call(Callee::Direct(f), ..) = &target {
            self.idx_call(*f, callee, args);
        }
        let mut xs = Vec::new();
        for (a, p) in args.iter().zip(&params) {
            let x = self.expect_expr(a, *p)?;
            if matches!(self.types.kind(x.ty), TyKind::Fut(_)) {
                return Err(Diag::new(a.span, "Futures cannot be passed to functions.")
                    .with_title("INVALID ARGUMENT")
                    .with_hint("Use `await` on the future first to pass its result."));
            }
            xs.push(x);
        }
        if let Target::Call(Callee::Direct(f), _, ret) = &mut target
            && self.never_funcs.contains(f)
        {
            *ret = NEVER;
        }
        Ok((target, xs))
    }

    /// A call of the function `f`, named `name` at `span`.
    fn direct_target(&mut self, f: FuncId, name: &str, span: Span) -> Target {
        self.idx_fn_ref(f, name, span);
        let (ps, r) = self.sigs[f].clone();
        Target::Call(Callee::Direct(f), ps, r)
    }

    pub(super) fn check_field(&mut self, base: &ast::Expr, name: &str, span: Span) -> Result<Expr> {
        if let Some(alias) = self.module_alias(base)? {
            let m = self.module();
            if self.mods[m].externs.contains_key(&alias) {
                return Err(Diag::new(
                    span,
                    format!("Extern functions cannot be used as values; call `{alias}.{name}(...)` directly."),
                )
                .with_title("INVALID EXTERN USE"));
            }
            return match self.lookup_sym(m, Some(&alias), name, span)? {
                Some((_, Sym::Globals(list))) => {
                    let g = list.last().unwrap().0;
                    self.idx_global_ref(g, span);
                    let ty = self.globals[g].ty;
                    if matches!(self.types.kind(ty), TyKind::Mutex(_)) {
                        return Err(Diag::new(
                            span,
                            "Mutexes from other modules cannot be accessed directly.",
                        )
                        .with_title("MUTEX ACCESS")
                        .with_hint(
                            "Expose a `pub fn` in that module that locks the mutex internally.",
                        ));
                    }
                    Ok(Expr::new(EK::Var(VarRef::Global(g)), ty, span))
                }
                Some((_, Sym::Fn { func: Some(f), .. })) => Ok(self.fn_ref(f, name, span)),
                Some((_, Sym::Fn { func: None, .. })) => Err(Diag::new(
                    span,
                    format!(
                        "The generic function `{alias}.{name}` requires explicit type arguments."
                    ),
                )
                .with_title("MISSING TYPE ARGUMENTS")
                .with_hint(format!("Write `{alias}.{name}<...>(...)`."))),
                _ => Err(
                    Diag::new(span, format!("`{alias}.{name}` is a type, not a value."))
                        .with_title("NAMING ERROR"),
                ),
            };
        }
        if let Some(ty) = self.type_path(base)? {
            let Some(def) = self.types.enum_def(ty).cloned() else {
                return Err(Diag::new(
                    span,
                    format!("`{}` is a type, not a value.", self.types.show(ty)),
                )
                .with_title("NAMING ERROR"));
            };
            let idx = self.enum_variant(ty, name, span)?;
            if !def.variants[idx].1.is_empty() {
                return Err(Diag::new(
                    span,
                    format!(
                        "`{}.{name}` carries a payload and must be constructed like a call.",
                        def.name
                    ),
                )
                .with_title("MISSING PAYLOAD")
                .with_hint(format!("Write `{}.{name}(...)`.", def.name)));
            }
            self.idx_variant_ref(ty, idx, span);
            return Ok(Expr::new(EK::Variant(idx, vec![]), ty, span));
        }
        let b = self.check_expr(base, None)?;
        match self.types.kind(b.ty).clone() {
            TyKind::Struct(i) => {
                let fields = &self.types.structs[i as usize].fields;
                match fields.iter().position(|(n, _)| n == name) {
                    Some(idx) => {
                        let ty = fields[idx].1;
                        self.idx_field_ref(b.ty, idx, span);
                        Ok(Expr::new(EK::Field(Box::new(b), idx), ty, span))
                    }
                    None => {
                        let ts = self.types.show(b.ty);
                        let suggestions = crate::diag::suggest_similar(
                            name,
                            fields.iter().map(|(n, _)| n.as_str()),
                        );
                        let mut d = Diag::new(span, format!("`{ts}` has no field named `{name}`."))
                            .with_title("UNKNOWN FIELD")
                            .with_label(format!("no field `{name}` on `{ts}`"));
                        if let Some(detail) = crate::diag::format_suggestions(&suggestions) {
                            d = d.with_detail(detail);
                        }
                        if let Some(&def) = self.ix.type_spans.get(&b.ty) {
                            d = d.with_related(def, format!("`{ts}` is defined here"));
                        }
                        Err(d)
                    }
                }
            }
            TyKind::Array(_) | TyKind::Fixed(..) | TyKind::Str | TyKind::Map(..)
                if name == "len" =>
            {
                Ok(Expr::new(EK::Len(Box::new(b)), UINT, span))
            }
            TyKind::Named(_) => {
                let ts = self.types.show(b.ty);
                let under = self.types.show(self.types.base(b.ty));
                Err(Diag::new(
                    span,
                    format!("`{ts}` is a nominal type, so `.{name}` cannot be accessed directly."),
                )
                .with_title("UNKNOWN MEMBER")
                .with_hint(format!(
                    "Convert it to its underlying type first with `@as({under}, ...).{name}`."
                )))
            }
            _ => {
                let ts = self.types.show(b.ty);
                Err(Diag::new(span, format!("`{ts}` has no member `{name}`."))
                    .with_title("UNKNOWN MEMBER")
                    .with_label(format!("`{ts}` has no `.{name}`")))
            }
        }
    }

    /// Check the fields of a struct literal or pattern (of struct type `sty`) against its
    /// definition, in definition order, with `check` for each value.
    pub fn struct_fields<T>(
        &mut self,
        sty: TyId,
        fields: &[(String, ast::Expr, Span)],
        repeated: &str,
        missing: (&'static str, impl Fn(&str) -> String),
        span: Span,
        mut check: impl FnMut(&mut Self, &ast::Expr, TyId) -> Result<T>,
    ) -> Result<Vec<T>> {
        let def = self.types.struct_def(sty).cloned().unwrap();
        let mut vals: Vec<Option<T>> = def.fields.iter().map(|_| None).collect();
        let mut set_spans: Vec<Option<Span>> = def.fields.iter().map(|_| None).collect();
        for (name, v, fsp) in fields {
            let Some(i) = def.fields.iter().position(|(n, _)| n == name) else {
                let suggestions =
                    crate::diag::suggest_similar(name, def.fields.iter().map(|(n, _)| n.as_str()));
                let mut d = Diag::new(*fsp, format!("`{}` has no field named `{name}`.", def.name))
                    .with_title("UNKNOWN FIELD");
                if let Some(detail) = crate::diag::format_suggestions(&suggestions) {
                    d = d.with_detail(detail);
                }
                if let Some(&def_sp) = self.ix.type_spans.get(&sty) {
                    d = d.with_related(def_sp, format!("`{}` is defined here", def.name));
                }
                return Err(d);
            };
            // `.name`: the field reference covers the dot and the name
            let name_span = Span {
                end: fsp.end + name.len() as u32,
                ..*fsp
            };
            self.idx_field_ref(sty, i, name_span);
            if let Some(prev) = set_spans[i] {
                return Err(Diag::new(*fsp, format!("Field `{name}` {repeated}."))
                    .with_title("DUPLICATE FIELD")
                    .with_related(prev, format!("`.{name}` was already set here")));
            }
            set_spans[i] = Some(*fsp);
            vals[i] = Some(check(self, v, def.fields[i].1)?);
        }
        (vals.into_iter().zip(&def.fields))
            .map(|(v, (name, fty))| {
                v.ok_or_else(|| {
                    let mut d = Diag::new(span, missing.1(name))
                        .with_title("MISSING FIELD")
                        .with_hint(format!(
                            "Add `.{name} = ...` (of type `{}`).",
                            self.types.show(*fty)
                        ))
                        .with_code(missing.0, &[name]);
                    if let Some(&def_sp) = self.ix.type_spans.get(&sty) {
                        d = d.with_related(def_sp, format!("`{}` is defined here", def.name));
                    }
                    d
                })
            })
            .collect()
    }
}
