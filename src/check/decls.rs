//! Module-level declarations, struct/enum bodies and function checking.

use std::collections::HashMap;
use std::rc::Rc;

use super::*;

impl Checker {
    fn add_sym(&mut self, m: usize, name: &str, sym: Sym, public: bool, span: Span) -> Result<()> {
        if builtin_type(name).is_some() {
            return Err(Diag::new(
                span,
                format!("`{name}` is a builtin type and cannot be redefined."),
            )
            .with_title("RESERVED TYPE NAME")
            .with_hint(format!("Choose a different name than `{name}`.")));
        }
        if self.is_alias(m, name) {
            return Err(Diag::new(
                span,
                format!("`{name}` is already used as a module alias in this file."),
            )
            .with_title("DUPLICATE NAME")
            .with_hint("Rename either this declaration or the import/extern alias."));
        }
        if self.mods[m].syms.contains_key(name) {
            return Err(
                Diag::new(span, format!("`{name}` is already defined in this module."))
                    .with_title("DUPLICATE DEFINITION")
                    .with_hint(format!(
                        "Rename one of the `{name}` declarations so each has a unique name."
                    )),
            );
        }
        self.mods[m]
            .syms
            .insert(name.to_string(), SymEntry { sym, public });
        Ok(())
    }

    pub(super) fn declare_names(&mut self, m: usize) {
        let ast = Rc::clone(&self.mods[m].ast);
        for (i, it) in ast.items.iter().enumerate() {
            let item_r = match it {
                ast::Item::Fn(f) => {
                    let sym = Sym::Fn {
                        decl: i,
                        func: None,
                    };
                    self.add_sym(m, &f.sig.name, sym, f.public, f.sig.span)
                }
                ast::Item::Struct(s) => {
                    let ty = (s.type_params.is_empty())
                        .then(|| self.types.new_struct(s.name.clone(), None));
                    self.add_sym(m, &s.name, Sym::Struct { decl: i, ty }, s.public, s.span)
                }
                ast::Item::Enum(e) => {
                    let ty = (e.type_params.is_empty())
                        .then(|| self.types.new_enum(e.name.clone(), None));
                    self.add_sym(m, &e.name, Sym::Enum { decl: i, ty }, e.public, e.span)
                }
                ast::Item::Type(t) => {
                    let ty = self.types.new_named(t.name.clone(), VOID);
                    self.add_sym(m, &t.name, Sym::Type(ty), t.public, t.span)
                }
                ast::Item::Extern(e) if self.is_alias(m, &e.alias) => Err(Diag::new(
                    e.span,
                    format!("The alias `{}` is already used in this module.", e.alias),
                )
                .with_title("DUPLICATE ALIAS")
                .with_hint("Give this `extern` block a different alias after `as`.")),
                ast::Item::Extern(e) => {
                    self.mods[m].externs.insert(e.alias.clone(), HashMap::new());
                    Ok(())
                }
                _ => Ok(()),
            };
            self.report(item_r);
        }
    }

    fn idx_type_params(&mut self, tps: &[ast::GenericParam]) {
        for t in tps {
            self.idx_ref(t.span, Some(t.span), t.show());
        }
    }

    /// Index a generic struct or enum (checked only when instantiated) and its type parameters.
    fn idx_generic_decl(&mut self, it: &ast::Item) {
        use index::DeclKind as K;
        let (kw, kind, name, spans, tps, members) = match it {
            ast::Item::Struct(s) => {
                // the fields, for struct literal completions
                let fields = (s.fields.iter())
                    .map(|f| (f.name.clone(), f.show()))
                    .collect();
                let spans = (s.span, s.name_span);
                ("struct", K::Struct, &s.name, spans, &s.type_params, fields)
            }
            ast::Item::Enum(e) => {
                let spans = (e.span, e.name_span);
                ("enum", K::Enum, &e.name, spans, &e.type_params, vec![])
            }
            _ => return,
        };
        self.idx_type_params(tps);
        let detail = format!("{kw} {name}{}", ast::GenericParam::list(tps));
        let Some(d) = self.idx_decl(name, spans.0, spans.1, kind, detail, members) else {
            return;
        };
        d.type_params = tps.iter().map(|t| t.name.clone()).collect();
        if let ast::Item::Struct(s) = it {
            d.field_tys = s.fields.iter().map(|f| f.ty.clone()).collect();
        }
    }

    /// Index a struct, enum or named type `ty` declared by `name`.
    fn idx_type_decl(
        &mut self,
        name: &str,
        (span, name_span): (Span, Span),
        kind: index::DeclKind,
        ty: TyId,
        members: Vec<(String, String)>,
    ) {
        let detail = self.type_detail(ty);
        if let Some(d) = self.idx_decl(name, span, name_span, kind, detail, members) {
            d.ty = Some(ty);
        }
    }

    /// Whether `name` is an import or extern block alias in module `m`.
    pub fn is_alias(&self, m: usize, name: &str) -> bool {
        self.mods[m].imports.contains_key(name) || self.mods[m].externs.contains_key(name)
    }

    /// The symbol `name` declares in module `m`, if `declare_names` accepted it.
    fn declared(&self, m: usize, name: &str) -> Option<Sym> {
        self.mods[m].syms.get(name).map(|e| e.sym.clone())
    }

    pub(super) fn resolve_decls(&mut self, m: usize) {
        let ast = Rc::clone(&self.mods[m].ast);
        let none = HashMap::new();
        for it in &ast.items {
            let item_r: Result<()> = (|| {
                match it {
                    ast::Item::Type(t) => {
                        // not declared: its name was rejected, which is reported already
                        let Some(Sym::Type(ty)) = self.declared(m, &t.name) else {
                            return Ok(());
                        };
                        let under = self.resolve_type(&t.ty, m, &none)?;
                        if let TyKind::Named(n) = *self.types.kind(ty) {
                            self.types.named[n as usize].underlying = under;
                        }
                        self.ix.type_spans.insert(ty, t.span);
                        let spans = (t.span, t.name_span);
                        self.idx_type_decl(&t.name, spans, index::DeclKind::Type, ty, vec![]);
                        // reject cycles
                        let mut seen = vec![ty];
                        let mut cur = under;
                        while let TyKind::Named(n) = self.types.kind(cur).clone() {
                            if seen.contains(&cur) {
                                return Err(Diag::new(
                                    t.span,
                                    format!("Type `{}` is defined in terms of itself.", t.name),
                                )
                                .with_title("CYCLIC TYPE")
                                .with_hint("Break the cycle by wrapping the recursive reference in a `struct` or `enum`."));
                            }
                            seen.push(cur);
                            cur = self.types.named[n as usize].underlying;
                        }
                    }
                    ast::Item::Struct(s) if s.type_params.is_empty() => {
                        let Some(Sym::Struct { ty: Some(ty), .. }) = self.declared(m, &s.name)
                        else {
                            return Ok(());
                        };
                        self.fill_struct(ty, s, m, &none)?;
                        let spans = (s.span, s.name_span);
                        self.idx_type_decl(&s.name, spans, index::DeclKind::Struct, ty, vec![]);
                    }
                    ast::Item::Enum(e) if e.type_params.is_empty() => {
                        let Some(Sym::Enum { ty: Some(ty), .. }) = self.declared(m, &e.name) else {
                            return Ok(());
                        };
                        self.fill_enum(ty, e, m, &none)?;
                        let d = self.types.enum_def(ty).unwrap();
                        let members = (d.variants.iter())
                            .map(|v| (v.0.clone(), self.variant_detail(d, v)))
                            .collect();
                        let spans = (e.span, e.name_span);
                        self.idx_type_decl(&e.name, spans, index::DeclKind::Enum, ty, members);
                    }
                    _ => {}
                }
                Ok(())
            })();
            self.report(item_r);
        }
        for it in &ast.items {
            let item_r: Result<()> = (|| {
                match it {
                    ast::Item::Fn(f) if f.sig.type_params.is_empty() => {
                        let (params, ret) = self.resolve_sig(&f.sig, m, &none)?;
                        let sig = self.sig_of(&params, ret, &f.sig);
                        self.idx_fn_decl(&f.sig.name, f.sig.span, None, sig, Some(ret));
                        let id = self.reserve_decl(&f.sig, params, ret);
                        let entry = self.mods[m].syms.get_mut(&f.sig.name);
                        if let Some(Sym::Fn { func, .. }) = entry.map(|e| &mut e.sym) {
                            *func = Some(id);
                        }
                        self.pending.push(PendingFn {
                            func: id,
                            module: m,
                            decl: f.clone(),
                            tparams: HashMap::new(),
                        });
                    }
                    // generic declarations are only checked when instantiated; index
                    // them so that uses link to them (and unused ones are found)
                    ast::Item::Fn(f) => {
                        // `fn map<type I, type O>(I[] arr, (fn(I) O) f) O[]`
                        let sig = index::Sig {
                            type_params: (f.sig.type_params.iter())
                                .map(ast::GenericParam::show)
                                .collect(),
                            params: (f.sig.params.iter())
                                .map(|p| (Some(p.ty.clone()), p.name.clone()))
                                .collect(),
                            ret: f.sig.ret.clone(),
                        };
                        self.idx_type_params(&f.sig.type_params);
                        self.idx_fn_decl(&f.sig.name, f.sig.span, None, sig, None);
                    }
                    ast::Item::Struct(ast::StructDecl { type_params, .. })
                    | ast::Item::Enum(ast::EnumDecl { type_params, .. })
                        if !type_params.is_empty() =>
                    {
                        self.idx_generic_decl(it)
                    }
                    ast::Item::Extern(e) => {
                        let dir = self.mods[m].path.parent().unwrap().to_path_buf();
                        for f in &e.fns {
                            let (params, ret) = self.resolve_sig(&f.sig, m, &none)?;
                            let id = self.externs.len();
                            let sig = self.sig_of(&params, ret, &f.sig);
                            let full = format!("{}.{}", e.alias, f.sig.name);
                            let (detail, _) = sig.label(&full);
                            let (name, span) = (&f.sig.name, f.sig.span);
                            self.idx_fn_decl(name, span, Some(&e.alias), sig, Some(ret));
                            self.ix.extern_decls.insert(id, (f.sig.span, detail));
                            self.externs.push(Extern {
                                name: full,
                                symbol: f.symbol.clone(),
                                params,
                                ret,
                                file: dir.join(&e.path),
                            });
                            let tab = self.mods[m].externs.get_mut(&e.alias).unwrap();
                            if tab.insert(f.sig.name.clone(), id).is_some() {
                                return Err(Diag::new(
                                    f.sig.span,
                                    format!(
                                        "Extern function `{}` is defined more than once in `{}`.",
                                        f.sig.name, e.alias
                                    ),
                                )
                                .with_title("DUPLICATE DEFINITION"));
                            }
                        }
                    }
                    _ => {}
                }
                Ok(())
            })();
            self.report(item_r);
        }
        // reject infinitely sized structs
        for it in &ast.items {
            if let ast::Item::Struct(s) = it
                && let Some(Sym::Struct { ty: Some(ty), .. }) = self.declared(m, &s.name)
            {
                let r = self.check_finite(ty, s.span);
                self.report(r);
            }
        }
    }

    /// An error if the struct `ty` contains itself by value. Optionals that contain themselves
    /// are boxed; arrays, maps and enums are on the heap.
    pub(super) fn check_finite(&self, ty: TyId, span: Span) -> Result<()> {
        let fields = &self.types.struct_def(ty).unwrap().fields;
        if (fields.iter()).any(|f| self.types.contains_by_value(f.1, ty, false, &mut vec![])) {
            let ts = self.types.show(ty);
            return Err(Diag::new(
                span,
                format!(
                    "Struct `{ts}` contains itself by value, which would give it infinite size."
                ),
            )
            .with_title("INFINITE TYPE")
            .with_hint(format!(
                "Make the recursive field optional (`{ts}?`) or store it in an array (`{ts}[]`)."
            )));
        }
        Ok(())
    }

    pub(super) fn fill_struct(
        &mut self,
        ty: TyId,
        s: &ast::StructDecl,
        m: usize,
        tp: &HashMap<String, TyId>,
    ) -> Result<()> {
        let mut fields = Vec::new();
        for (k, f) in s.fields.iter().enumerate() {
            if let Some(prev) = s.fields[..k].iter().find(|g| g.name == f.name) {
                return Err(Diag::new(
                    f.span,
                    format!(
                        "Struct `{}` has more than one field named `{}`.",
                        s.name, f.name
                    ),
                )
                .with_title("DUPLICATE FIELD")
                .with_related(prev.span, format!("`{}` was first defined here", f.name)));
            }
            let t = self.resolve_type(&f.ty, m, tp)?;
            if !self.storable(t) {
                let ts = self.types.show(t);
                return Err(
                    Diag::new(f.span, format!("Struct fields cannot have type `{ts}`."))
                        .with_title("INVALID FIELD TYPE"),
                );
            }
            fields.push((f.name.clone(), t));
        }
        let spans = s.fields.iter().map(|f| f.span).collect();
        self.ix.index.field_spans.insert(ty, spans);
        self.ix.type_spans.insert(ty, s.span);
        for ((name, t), f) in fields.iter().zip(&s.fields) {
            let detail = format!("{} {name}", self.types.show(*t));
            self.idx_decl(name, f.span, f.span, index::DeclKind::Field, detail, vec![]);
        }
        if let TyKind::Struct(i) = *self.types.kind(ty) {
            self.types.structs[i as usize].fields = fields;
        }
        Ok(())
    }

    pub(super) fn fill_enum(
        &mut self,
        ty: TyId,
        e: &ast::EnumDecl,
        m: usize,
        tp: &HashMap<String, TyId>,
    ) -> Result<()> {
        let mut variants = Vec::new();
        for (k, v) in e.variants.iter().enumerate() {
            if let Some(prev) = e.variants[..k].iter().find(|w| w.name == v.name) {
                return Err(Diag::new(
                    v.span,
                    format!(
                        "Enum `{}` has more than one variant named `{}`.",
                        e.name, v.name
                    ),
                )
                .with_title("DUPLICATE VARIANT")
                .with_related(prev.span, format!("`{}` was first defined here", v.name)));
            }
            let ts = (v.payload.iter())
                .map(|t| self.resolve_type(t, m, tp))
                .collect::<Result<_>>()?;
            variants.push((v.name.clone(), ts));
        }
        let spans = e.variants.iter().map(|v| v.span).collect();
        self.ix.index.variant_spans.insert(ty, spans);
        self.ix.type_spans.insert(ty, e.span);
        if let TyKind::Enum(i) = *self.types.kind(ty) {
            self.types.enums[i as usize].variants = variants;
        }
        let ename = self.types.show(ty);
        for ast::Variant { name, span, .. } in &e.variants {
            let detail = format!("{ename}.{name}");
            self.idx_decl(name, *span, *span, index::DeclKind::Variant, detail, vec![]);
        }
        Ok(())
    }

    pub fn resolve_sig(
        &mut self,
        sig: &ast::FnSig,
        m: usize,
        tp: &HashMap<String, TyId>,
    ) -> Result<(Vec<TyId>, TyId)> {
        let mut params = Vec::new();
        for p in &sig.params {
            let t = self.resolve_type(&p.ty, m, tp)?;
            if matches!(
                self.types.kind(t),
                TyKind::Void | TyKind::Never | TyKind::Fut(_)
            ) {
                return Err(Diag::new(
                    p.span,
                    format!(
                        "Function parameters cannot have type `{}`.",
                        self.types.show(t)
                    ),
                )
                .with_title("INVALID PARAMETER TYPE"));
            }
            params.push(t);
        }
        let ret = (sig.ret.as_ref()).map_or(Ok(VOID), |t| self.resolve_type(t, m, tp))?;
        let value = match self.types.kind(ret) {
            TyKind::ErrU(i) => *i,
            _ => ret,
        };
        if matches!(self.types.kind(value), TyKind::Fut(_)) {
            return Err(
                Diag::new(sig.span, "Futures cannot be returned from functions.")
                    .with_title("INVALID RETURN TYPE")
                    .with_hint(
                        "Use `await` inside the function and return the awaited value instead.",
                    ),
            );
        }
        Ok((params, ret))
    }

    pub fn reserve_fn(&mut self, params: Vec<TyId>, ret: TyId) -> FuncId {
        self.funcs.push(None);
        self.sigs.push((params, ret));
        self.funcs.len() - 1
    }

    /// Reserve a declared function, recording what the index needs of its signature.
    pub fn reserve_decl(&mut self, sig: &ast::FnSig, params: Vec<TyId>, ret: TyId) -> FuncId {
        let id = self.reserve_fn(params, ret);
        if is_never_ret(sig) {
            self.never_funcs.insert(id);
        }
        self.ix.fn_spans.insert(id, sig.span);
        self.ix
            .fn_params
            .insert(id, sig.params.iter().map(|p| p.name.clone()).collect());
        id
    }

    /// Check a function body from inside another one (a generic instance).
    pub(super) fn check_nested_body(&mut self, p: PendingFn) {
        let saved = std::mem::take(&mut self.fns);
        self.check_fn_body(p);
        self.fns = saved;
    }

    pub fn finish_fn(
        &mut self,
        ctx: FnCtx,
        name: String,
        params: Vec<LocalId>,
        body: Block,
        parent: Option<FuncId>,
    ) {
        let ret = self.sigs[ctx.func].1;
        self.funcs[ctx.func] = Some(Func {
            name,
            params,
            ret,
            locals: ctx.locals,
            captures: ctx.captures,
            body,
            parent,
            self_local: ctx.self_local,
        });
    }

    pub(super) fn check_fn_body(&mut self, p: PendingFn) {
        let (params, ret) = self.sigs[p.func].clone();
        let mut ctx = FnCtx::new(p.func, p.module, ret, p.tparams);
        ctx.tspans = (p.decl.sig.type_params.iter())
            .map(|t| (t.name.clone(), t.span))
            .collect();
        self.fns.push(ctx);
        let decl = &p.decl;
        let (pids, body, end) = self.check_fn_parts(&decl.sig, &params, &decl.body, &decl.sig.name);
        self.report(end);
        let ctx = self.fns.pop().unwrap();
        self.finish_fn(ctx, p.decl.sig.name, pids, body, None);
    }

    /// Declare the parameters and check the body of the function on top of `fns`. Also returns
    /// an error when the end of the body is reachable but must not be.
    pub fn check_fn_parts(
        &mut self,
        sig: &ast::FnSig,
        params: &[TyId],
        body: &ast::Block,
        name: &str,
    ) -> (Vec<LocalId>, Block, Result<()>) {
        self.ix.scopes.push(body.span);
        let pids = (sig.params.iter().zip(params))
            .map(|(p, &ty)| self.declare_local(&p.name, ty, false, LocalKind::Param, p.span))
            .collect();
        self.ix.scopes.pop();
        let before = self.errors.len();
        let body = self.check_block(body);
        let ret = self.ctx_ref().ret;
        let needs_value = match self.types.kind(ret) {
            TyKind::Void => false,
            TyKind::ErrU(i) => *i != VOID,
            _ => true,
        };
        // a missing-return error would only be noise when statements failed to check
        let end = if self.errors.len() > before || !flow::block_completes(&body) {
            Ok(())
        } else if ret == NEVER {
            Err(Diag::new(
                sig.span,
                format!("Function `{name}` is declared `never`, but its body can reach the end."),
            )
            .with_title("NEVER FUNCTION RETURNS")
            .with_hint("Make sure every path diverges (loops forever or calls a `never` function), or change the return type."))
        } else if needs_value {
            let ret_ty = match self.types.kind(ret) {
                TyKind::ErrU(i) => self.types.show(*i),
                _ => self.types.show(ret),
            };
            Err(Diag::new(
                sig.span,
                format!("Function `{name}` does not return a value on every path."),
            )
            .with_title("MISSING RETURN")
            .with_hint(format!(
                "Add a `return <value>` of type `{ret_ty}` for every path through `{name}`."
            )))
        } else {
            Ok(())
        };
        (pids, body, end)
    }
}

fn is_never_ret(sig: &ast::FnSig) -> bool {
    matches!(&sig.ret, Some(ast::TypeExpr::Named { module: None, name, args, .. }) if name == "never" && args.is_empty())
}
