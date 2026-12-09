//! Type resolution, symbol lookup and type predicates.

use std::collections::HashMap;

use super::*;

impl Checker {
    /// Look up a symbol in module `m`, or in an imported module when `module` is given.
    pub fn lookup_sym(
        &self,
        m: usize,
        module: Option<&str>,
        name: &str,
        span: Span,
    ) -> Result<Option<(usize, Sym)>> {
        match module {
            Some(alias) => {
                self.ix
                    .used_aliases
                    .borrow_mut()
                    .insert((m, alias.to_string()));
                let Some(&target) = self.mods[m].imports.get(alias) else {
                    let suggestions = crate::diag::suggest_similar(
                        alias,
                        self.mods[m].imports.keys().map(String::as_str),
                    );
                    let mut d = Diag::new(
                        span,
                        format!("I cannot find an imported module named `{alias}`."),
                    )
                    .with_title("UNKNOWN MODULE");
                    if let Some(detail) = crate::diag::format_suggestions(&suggestions) {
                        d = d.with_detail(detail);
                    }
                    return Err(d);
                };
                match self.mods[target].syms.get(name) {
                    Some(e) if e.public => Ok(Some((target, e.sym.clone()))),
                    Some(_) => Err(Diag::new(
                        span,
                        format!("`{name}` is private in module `{alias}`."),
                    )
                    .with_title("PRIVATE MEMBER")
                    .with_hint(format!(
                        "Add `pub` before `{name}` in module `{alias}` to export it."
                    ))
                    .with_code(codes::NOT_PUBLIC, &[name, alias])),
                    None => {
                        let suggestions = crate::diag::suggest_similar(
                            name,
                            self.mods[target]
                                .syms
                                .iter()
                                .filter(|(_, e)| e.public)
                                .map(|(n, _)| n.as_str()),
                        );
                        let mut d = Diag::new(
                            span,
                            format!("Module `{alias}` has no member named `{name}`."),
                        )
                        .with_title("UNKNOWN MEMBER");
                        if let Some(detail) = crate::diag::format_suggestions(&suggestions) {
                            d = d.with_detail(detail);
                        }
                        Err(d)
                    }
                }
            }
            None => Ok(self.mods[m].syms.get(name).map(|e| (m, e.sym.clone()))),
        }
    }

    pub fn resolve_type(
        &mut self,
        te: &ast::TypeExpr,
        m: usize,
        tp: &HashMap<String, TyId>,
    ) -> Result<TyId> {
        use ast::TypeExpr as T;
        Ok(match te {
            T::Named {
                module,
                name,
                args,
                span,
            } => {
                if module.is_none() {
                    if let Some(t) = tp.get(name) {
                        if let TyKind::Const(..) = self.types.kind(*t) {
                            return Err(Diag::new(
                                *span,
                                format!("`{name}` is a constant, not a type."),
                            )
                            .with_title("TYPE MISMATCH"));
                        }
                        if !args.is_empty() {
                            return Err(Diag::new(
                                *span,
                                "Type parameters cannot take type arguments.",
                            )
                            .with_title("UNEXPECTED TYPE ARGUMENTS"));
                        }
                        return Ok(*t);
                    }
                    if let Some(b) = builtin_type(name) {
                        if !args.is_empty() {
                            return Err(Diag::new(
                                *span,
                                format!("The builtin type `{name}` does not take type arguments."),
                            )
                            .with_title("UNEXPECTED TYPE ARGUMENTS"));
                        }
                        return Ok(b);
                    }
                }
                let targs = (args.iter()).map(|a| self.resolve_targ(a, m, tp));
                let targs = targs.collect::<Result<Vec<_>>>()?;
                let resolved = match self.lookup_sym(m, module.as_deref(), name, *span)? {
                    Some((dm, Sym::Struct { decl, ty: None } | Sym::Enum { decl, ty: None })) => {
                        if targs.is_empty() {
                            return Err(Diag::new(
                                *span,
                                format!("The generic type `{name}` requires type arguments."),
                            )
                            .with_title("MISSING TYPE ARGUMENTS")
                            .with_hint(format!(
                                "Write `{name}<...>` with its generic arguments."
                            )));
                        }
                        self.instantiate_type(dm, decl, targs, *span)?
                    }
                    Some((
                        _,
                        Sym::Struct { ty: Some(t), .. }
                        | Sym::Enum { ty: Some(t), .. }
                        | Sym::Type(t),
                    )) => {
                        if !targs.is_empty() {
                            return Err(Diag::new(
                                *span,
                                format!(
                                    "`{name}` is not generic and does not take type arguments."
                                ),
                            )
                            .with_title("UNEXPECTED TYPE ARGUMENTS"));
                        }
                        t
                    }
                    Some(_) => {
                        return Err(Diag::new(*span, format!("`{name}` is not a type."))
                            .with_title("NAMING ERROR"));
                    }
                    None => {
                        let mut cands: Vec<&str> = vec![
                            "int", "uint", "byte", "float", "bool", "char", "str", "void", "error",
                            "never",
                        ];
                        for (n, &t) in tp {
                            if !matches!(self.types.kind(t), TyKind::Const(..)) {
                                cands.push(n.as_str());
                            }
                        }
                        for (n, e) in &self.mods[m].syms {
                            if matches!(e.sym, Sym::Struct { .. } | Sym::Enum { .. } | Sym::Type(_))
                            {
                                cands.push(n.as_str());
                            }
                        }
                        let suggestions = crate::diag::suggest_similar(name, cands);
                        let mut d =
                            Diag::new(*span, format!("I cannot find a type named `{name}`."))
                                .with_title("UNKNOWN TYPE")
                                .with_label("unknown type")
                                .with_code(codes::UNKNOWN_TYPE, &[name]);
                        if let Some(detail) = crate::diag::format_suggestions(&suggestions) {
                            d = d.with_detail(detail);
                        }
                        return Err(d);
                    }
                };
                // `m.Name<T>`: the name follows the module
                let at = span.start + module.as_ref().map_or(0, |m| m.len() as u32 + 1);
                let name_span = Span {
                    start: at,
                    end: at + name.len() as u32,
                    ..*span
                };
                self.idx_type_ref(resolved, *span, name_span);
                resolved
            }
            T::Array(e, n, sp) => {
                let et = self.resolve_type(e, m, tp)?;
                self.check_elem_type(et, *sp)?;
                match n {
                    None => self.types.array(et),
                    Some(n) => {
                        let v = self.const_value(n, tp)?;
                        if v < 0 || v > u32::MAX as i128 {
                            return Err(Diag::new(
                                n.span(),
                                format!(
                                    "Array size `{}` evaluates to {v}, which is not a valid size.",
                                    n.show()
                                ),
                            )
                            .with_title("INVALID ARRAY SIZE")
                            .with_hint("Fixed-size array lengths must be non-negative integers."));
                        }
                        self.types.intern(TyKind::Fixed(et, v as u64))
                    }
                }
            }
            T::Map(k, v, sp) => {
                let kt = self.resolve_type(k, m, tp)?;
                let vt = self.resolve_type(v, m, tp)?;
                self.check_elem_type(vt, *sp)?;
                self.require_plain(kt, *sp, "cannot be used as a map key")?;
                self.types.intern(TyKind::Map(kt, vt))
            }
            T::Tuple(ts, sp) => {
                let mut out = Vec::new();
                for t in ts {
                    let x = self.resolve_type(t, m, tp)?;
                    self.check_elem_type(x, *sp)?;
                    out.push(x);
                }
                self.types.tuple(out)
            }
            T::Fn(ps, r, _) => {
                let out = (ps.iter()).map(|p| self.resolve_type(p, m, tp));
                let out = out.collect::<Result<_>>()?;
                let r = (r.as_ref()).map_or(Ok(VOID), |r| self.resolve_type(r, m, tp))?;
                self.types.intern(TyKind::Fn(out, r))
            }
            T::Optional(i, sp) | T::ErrorUnion(i, sp) | T::Fut(i, sp) => {
                let it = self.resolve_type(i, m, tp)?;
                let k = self.types.kind(it);
                let (bad, what, wrap) = match te {
                    T::Optional(..) => (
                        matches!(k, TyKind::Void | TyKind::ErrU(_)),
                        "cannot be optional",
                        TyKind::Opt(it),
                    ),
                    T::ErrorUnion(..) => (
                        matches!(k, TyKind::ErrU(_)),
                        "cannot be an error union",
                        TyKind::ErrU(it),
                    ),
                    _ => (matches!(k, TyKind::Fut(_)), "", TyKind::Fut(it)),
                };
                if bad || matches!(k, TyKind::Never | TyKind::Mutex(_)) {
                    let s = self.types.show(it);
                    return Err(Diag::new(
                        *sp,
                        match what {
                            "" => format!("`fut {s}` is not a valid future type."),
                            _ => format!("`{s}` {what}."),
                        },
                    )
                    .with_title("INVALID TYPE"));
                }
                self.types.intern(wrap)
            }
            T::Const(c) => {
                return Err(Diag::new(
                    c.span(),
                    format!("`{}` is a constant, not a type.", c.show()),
                )
                .with_title("TYPE MISMATCH"));
            }
        })
    }

    /// Whether values of type `t` can be stored in containers and struct fields.
    pub(super) fn storable(&self, t: TyId) -> bool {
        !matches!(
            self.types.kind(t),
            TyKind::Void | TyKind::Never | TyKind::Mutex(_) | TyKind::Fut(_)
        )
    }

    fn check_elem_type(&self, t: TyId, sp: Span) -> Result<()> {
        if self.storable(t) {
            return Ok(());
        }
        Err(Diag::new(
            sp,
            format!("`{}` cannot be stored in a container.", self.types.show(t)),
        )
        .with_title("INVALID ELEMENT TYPE"))
    }

    /// Types supporting `==` and conversion to `str` (printing, format strings): those with no
    /// functions, futures, mutexes, `void` or `never` (except as the value of `!void`).
    pub fn plain(&self, t: TyId) -> bool {
        self.plain_in(t, &mut vec![])
    }

    /// An error saying "`t` <what>" unless `t` is plain.
    pub fn require_plain(&self, t: TyId, span: Span, what: &str) -> Result<()> {
        if self.plain(t) {
            return Ok(());
        }
        Err(Diag::new(span, format!("`{}` {what}.", self.types.show(t))).with_title("INVALID TYPE"))
    }

    fn plain_in(&self, t: TyId, seen: &mut Vec<TyId>) -> bool {
        if seen.contains(&t) {
            return true;
        }
        let ty = &self.types;
        match ty.kind(t) {
            TyKind::Fn(..) | TyKind::Fut(_) | TyKind::Mutex(_) | TyKind::Void | TyKind::Never => {
                false
            }
            TyKind::ErrU(e) if *e == VOID => true,
            TyKind::Named(_) => self.plain_in(ty.base(t), seen),
            _ => {
                seen.push(t);
                let r = ty.components(t).into_iter().all(|c| self.plain_in(c, seen));
                seen.pop();
                r
            }
        }
    }
}
