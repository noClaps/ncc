//! Statement checking.

use super::*;

impl Checker {
    pub fn check_block(&mut self, b: &ast::Block) -> Block {
        self.ix.scopes.push(b.span);
        self.push_scope();
        let mut out = Vec::new();
        for s in &b.stmts {
            // report the error and keep checking the following statements
            let r = self.check_stmt(s, &mut out);
            if r.is_err() && self.editor {
                self.index_failed_stmt(s);
            }
            self.report(r);
        }
        self.pop_scope();
        self.ix.scopes.pop();
        Block { stmts: out }
    }

    /// For the editor: link the variable names in a statement that failed to check to their
    /// declarations, so hover and navigation still work in it. Common in generic bodies checked
    /// with placeholder types, where `value.x` on a `T` fails.
    fn index_failed_stmt(&mut self, s: &ast::Stmt) {
        let mut names: Vec<(String, Span)> = Vec::new();
        crate::ast::visit::stmt_spans(s, &mut |n| {
            if let crate::ast::visit::Node::Expr(e) = n
                && let ast::ExprKind::Ident(name) = &e.kind
            {
                names.push((name.clone(), e.span));
            }
        });
        for (name, span) in names {
            if let Ok(Some((v, _))) = self.resolve_var(&name, span) {
                self.idx_var_ref(v, span);
            } else if let Some(&def) = self.ctx_ref().tspans.get(&name)
                && let Some(&t) = self.ctx_ref().tparams.get(&name)
                && let TyKind::Const(ty, _) = *self.types.kind(t)
            {
                let hover = format!("{} {name}", self.types.show(ty));
                self.idx_ref(span, Some(def), hover);
            }
        }
    }

    pub fn tparams(&self) -> HashMap<String, TyId> {
        self.ctx_ref().tparams.clone()
    }

    pub fn resolve_type_here(&mut self, te: &ast::TypeExpr) -> Result<TyId> {
        let m = self.module();
        let tp = self.tparams();
        self.resolve_type(te, m, &tp)
    }

    pub fn require_throwing(&self, span: Span, what: &str) -> Result<()> {
        let c = self.ctx_ref();
        if !(c.is_main || c.is_test || matches!(self.types.kind(c.ret), TyKind::ErrU(_))) {
            let mut d = Diag::new(
                span,
                format!("{what} can only be used inside a throwing function."),
            )
            .with_title("NOT A THROWING FUNCTION")
            .with_hint("Add `!` to the enclosing function's return type (e.g. `fn f() int!`), or handle the error here with `catch`.")
            .with_code(codes::NEEDS_THROWING, &[]);
            if let Some(&fsp) = self.ix.fn_spans.get(&c.func) {
                d = d.with_related(fsp, "enclosing function does not return an error union");
            }
            return Err(d);
        }
        Ok(())
    }

    /// Declare a variable either as a global (module top level) or a local.
    fn declare_var(
        &mut self,
        name: &str,
        ty: TyId,
        mutable: bool,
        public: bool,
        span: Span,
    ) -> Result<Option<VarRef>> {
        if name == "_" {
            return Ok(None);
        }
        if crate::parser::is_keyword(name) {
            return Err(Diag::new(
                span,
                format!("`{name}` is a reserved keyword and cannot be used as a variable name."),
            )
            .with_title("RESERVED KEYWORD"));
        }
        if self.at_module_level() {
            let g = self.declare_global(name, ty, mutable, span)?;
            self.set_global_public(name, public);
            Ok(Some(VarRef::Global(g)))
        } else {
            if public {
                return Err(Diag::new(span, "Only module-level declarations can be `pub`.")
                    .with_title("INVALID VISIBILITY")
                    .with_hint("Remove `pub`, or move this declaration to the top level of the module."));
            }
            Ok(Some(VarRef::Local(self.declare_local(
                name,
                ty,
                mutable,
                LocalKind::Normal,
                span,
            ))))
        }
    }

    pub fn check_stmt(&mut self, s: &ast::Stmt, out: &mut Vec<Stmt>) -> Result<()> {
        use ast::StmtKind as S;
        let span = s.span;
        let push = |out: &mut Vec<Stmt>, kind| out.push(Stmt { kind, span });
        match &s.kind {
            S::VarDecl {
                public,
                mutable,
                mutex,
                targets,
                value,
            } => {
                if let [t] = targets.as_slice() {
                    let ty = self.resolve_type_here(&t.ty)?;
                    if let TyKind::Fut(_) = self.types.kind(ty) {
                        if *mutable {
                            return Err(Diag::new(span, "Futures cannot be mutable.")
                                .with_title("INVALID FUTURE")
                                .with_hint("Remove `mut` from this future declaration."));
                        }
                        if !matches!(value.kind, ast::ExprKind::Async(_)) {
                            return Err(Diag::new(
                                value.span,
                                "A future can only be initialized directly with an `async` function call.",
                            )
                            .with_title("INVALID FUTURE"));
                        }
                        if *mutex {
                            return Err(Diag::new(span, "Futures cannot be placed in a `mutex`.")
                                .with_title("INVALID FUTURE"));
                        }
                    }
                    let v = self.expect_expr(value, ty);
                    let vty = if *mutex {
                        self.types.intern(TyKind::Mutex(ty))
                    } else {
                        ty
                    };
                    // declare the variable even if its value is invalid, to avoid follow-up errors
                    let var = self.declare_var(&t.name, vty, *mutable, *public, t.span)?;
                    push(out, SK::Let(var, v?));
                } else {
                    if *mutex {
                        return Err(Diag::new(span, "A `mutex` cannot be destructured.")
                            .with_title("INVALID DESTRUCTURING"));
                    }
                    let tys = targets
                        .iter()
                        .map(|t| self.resolve_type_here(&t.ty))
                        .collect::<Result<Vec<_>>>()?;
                    // expected type when the value is a literal tuple with one entry per target
                    let v = match &value.kind {
                        ast::ExprKind::Tuple(items) if items.len() == targets.len() => {
                            let tt = self.types.tuple(tys.clone());
                            self.expect_expr(value, tt)
                        }
                        _ => self.check_expr(value, None),
                    };
                    let v = match v {
                        Ok(v) => v,
                        Err(d) => {
                            // declare the targets anyway to avoid follow-up errors
                            for (t, ty) in targets.iter().zip(&tys) {
                                self.declare_var(&t.name, *ty, *mutable, *public, t.span)?;
                            }
                            return Err(d);
                        }
                    };
                    let elems = match self.types.kind(v.ty) {
                        TyKind::Tuple(ts) => ts.clone(),
                        TyKind::Opt(_) => {
                            return Err(Diag::new(
                                value.span,
                                "I cannot destructure an optional tuple without handling `none` first.",
                            )
                            .with_title("TYPE MISMATCH")
                            .with_hint("Unwrap the optional with `else` or match on it with `if` before destructuring."));
                        }
                        _ => {
                            return Err(Diag::new(
                                value.span,
                                format!(
                                    "I cannot destructure a value of type `{}`; expected a tuple.",
                                    self.types.show(v.ty)
                                ),
                            )
                            .with_title("TYPE MISMATCH"));
                        }
                    };
                    let mut parts = Vec::new();
                    let mut i = 0;
                    for (t, ty) in targets.iter().zip(&tys) {
                        // one element, or a run of elements matching a tuple type
                        let count = match self.types.kind(*ty) {
                            _ if elems.get(i) == Some(ty) => 1,
                            TyKind::Tuple(sub) if elems.get(i..i + sub.len()) == Some(sub) => {
                                sub.len()
                            }
                            _ => {
                                return Err(Diag::new(
                                    t.span,
                                    self.destructure_msg(*ty, &elems, i),
                                )
                                .with_title("TYPE MISMATCH"));
                            }
                        };
                        parts.push((t, *ty, i, count));
                        i += count;
                    }
                    if i != elems.len() {
                        return Err(Diag::new(
                            span,
                            format!(
                                "This tuple has {} elements, but only {} are destructured.",
                                elems.len(),
                                i
                            ),
                        )
                        .with_title("DESTRUCTURING MISMATCH")
                        .with_hint("List a target for every element of the tuple (use `_` to ignore ones you don't need)."));
                    }
                    let mut tgts = Vec::new();
                    for (t, ty, start, count) in parts {
                        let var = self.declare_var(&t.name, ty, *mutable, *public, t.span)?;
                        tgts.push((var, start, count));
                    }
                    push(out, SK::Destructure(tgts, v));
                }
            }
            S::FnVar {
                name,
                name_span,
                value,
            } => {
                let ast::ExprKind::FnLit(sig, body) = &value.kind else {
                    return Err(Diag::new(
                        value.span,
                        "I expected a function literal `fn(...) { ... }` here.",
                    )
                    .with_title("TYPE MISMATCH"));
                };
                let (fid, fty) = self.check_nested_fn(sig, body, None)?;
                let var = self.declare_var(name, fty, false, false, *name_span)?;
                push(
                    out,
                    SK::Let(var, Expr::new(EK::Closure(fid), fty, value.span)),
                );
            }
            S::Assign { target, value } => {
                let (place, ty) = self.check_place(target)?;
                let v = self.expect_expr(value, ty)?;
                push(out, SK::Assign(place, v));
            }
            S::Discard(e) => {
                let x = self.check_expr_opts(e, None, false)?;
                if matches!(self.types.kind(x.ty), TyKind::Fut(_)) {
                    return Err(Diag::new(e.span, "Futures cannot be discarded.")
                        .with_title("UNHANDLED FUTURE")
                        .with_hint("Use `await` to wait for the future to complete."));
                }
                push(out, SK::Expr(x));
            }
            S::Expr(e) => {
                let x = self.check_expr_opts(e, None, false)?;
                let ok = x.ty == VOID
                    || x.ty == NEVER
                    || matches!(
                        x.kind,
                        EK::Else(_, Fallback::Block(..)) | EK::Catch(..) | EK::If(_)
                    ) && !matches!(self.types.kind(x.ty), TyKind::ErrU(_));
                if !ok {
                    let ty = self.types.show(x.ty);
                    if let TyKind::ErrU(_) = self.types.kind(x.ty) {
                        return Err(Diag::new(
                            e.span,
                            format!("This expression returns an error union `{ty}` that is never handled."),
                        )
                        .with_title("UNHANDLED ERROR")
                        .with_label(format!("returns `{ty}`"))
                        .with_hint("Handle the error with `catch err { ... }` or propagate it with `try`."));
                    }
                    let (msg, hint) = if matches!(x.kind, EK::Call(..)) {
                        (
                            format!(
                                "The return value of this function call (of type `{ty}`) is not used."
                            ),
                            "Assign it to a variable, or discard it explicitly with `_ = ...`.",
                        )
                    } else {
                        (
                            format!("This expression produces an unused value of type `{ty}`."),
                            "Assign it to a variable, or discard it explicitly with `_ = ...`.",
                        )
                    };
                    return Err(Diag::new(e.span, msg)
                        .with_title("UNUSED VALUE")
                        .with_label(format!("unused `{ty}`"))
                        .with_hint(hint)
                        .with_code(codes::UNUSED_VALUE, &[]));
                }
                push(out, SK::Expr(x));
            }
            S::Return(v) => {
                let c = self.ctx_ref();
                if c.is_main {
                    return Err(
                        Diag::new(span, "`return` can only be used inside a function.")
                            .with_title("INVALID RETURN"),
                    );
                }
                if c.ret == NEVER {
                    return Err(Diag::new(
                        span,
                        "I cannot `return` from a function declared `never`.",
                    )
                    .with_title("INVALID RETURN")
                    .with_hint(
                        "Functions returning `never` must diverge (e.g. loop forever or exit).",
                    ));
                }
                let ret = c.ret;
                let func = c.func;
                let target = match self.types.kind(ret) {
                    TyKind::ErrU(i) => *i,
                    _ => ret,
                };
                let x = match v {
                    None if target != VOID => {
                        let ty = self.types.show(target);
                        let mut d = Diag::new(
                            span,
                            format!("I expected a return value of type `{ty}` here."),
                        )
                        .with_title("MISSING RETURN VALUE")
                        .with_hint(format!(
                            "Write `return <value>` with a value of type `{ty}`."
                        ));
                        if let Some(&fsp) = self.ix.fn_spans.get(&func) {
                            d = d.with_related(
                                fsp,
                                format!("function declared to return `{ty}` here"),
                            );
                        }
                        return Err(d);
                    }
                    None => None,
                    Some(v) if target == VOID => {
                        let mut d = Diag::new(
                            v.span,
                            "This function does not return a value, so `return` cannot take one.",
                        )
                        .with_title("UNEXPECTED RETURN VALUE")
                        .with_hint(
                            "Use bare `return`, or add a return type to the function signature.",
                        );
                        if let Some(&fsp) = self.ix.fn_spans.get(&func) {
                            d = d.with_related(fsp, "function declared without a return type here");
                        }
                        return Err(d);
                    }
                    Some(v) => Some(self.expect_expr(v, target)?),
                };
                push(out, SK::Return(x));
            }
            S::Throw(e) => {
                self.require_throwing(span, "`throw`")?;
                let x = self.check_expr(e, Some(STR))?;
                if x.ty != STR && x.ty != ERROR {
                    let found = self.types.show(x.ty);
                    return Err(Diag::new(
                        e.span,
                        format!("`throw` expects a `str` or `error`, but found `{found}`."),
                    )
                    .with_title("TYPE MISMATCH")
                    .with_label(format!("has type `{found}`")));
                }
                push(out, SK::Throw(x));
            }
            S::Break { label, value } => {
                let jumps = self.ctx_ref().jumps.clone();
                let (id, value) = if let Some(v) = value {
                    let Some(&JumpCtx {
                        id,
                        kind: JumpKind::Value(ty),
                        ..
                    }) = jumps
                        .iter()
                        .rev()
                        .find(|j| matches!(j.kind, JumpKind::Value(_)))
                    else {
                        return Err(Diag::new(
                            span,
                            "`break` with a value can only be used inside a value-producing `if`, `else`, or `catch` block.",
                        )
                        .with_title("INVALID BREAK"));
                    };
                    (id, Some(self.expect_expr(v, ty)?))
                } else if let Some(l) = label {
                    let Some(j) = jumps.iter().rev().find(|j| j.label.as_deref() == Some(l)) else {
                        let suggestions = crate::diag::suggest_similar(
                            l,
                            jumps.iter().filter_map(|j| j.label.as_deref()),
                        );
                        let mut d = Diag::new(
                            span,
                            format!("I cannot find an enclosing label named `{l}`."),
                        )
                        .with_title("UNKNOWN LABEL");
                        if let Some(detail) = crate::diag::format_suggestions(&suggestions) {
                            d = d.with_detail(detail);
                        }
                        return Err(d);
                    };
                    if matches!(j.kind, JumpKind::Value(_)) {
                        return Err(Diag::new(
                            span,
                            format!("Breaking out of `{l}` requires a value."),
                        )
                        .with_title("MISSING BREAK VALUE")
                        .with_hint("Write `break <value>`."));
                    }
                    (j.id, None)
                } else {
                    let Some(j) = jumps
                        .iter()
                        .rev()
                        .find(|j| matches!(j.kind, JumpKind::Loop | JumpKind::Lock))
                    else {
                        return Err(Diag::new(
                            span,
                            "`break` can only be used inside a loop or `lock` block.",
                        )
                        .with_title("INVALID BREAK"));
                    };
                    (j.id, None)
                };
                push(out, SK::Break(id, value));
            }
            S::Continue(label) => {
                let jumps = &self.ctx_ref().jumps;
                let j = match label {
                    Some(l) => match jumps.iter().rev().find(|j| j.label.as_deref() == Some(l)) {
                        Some(j) if j.kind == JumpKind::Loop => j.id,
                        Some(_) => {
                            return Err(Diag::new(
                                span,
                                format!("`{l}` is not a loop, so `continue` cannot jump to it."),
                            )
                            .with_title("INVALID CONTINUE"));
                        }
                        None => {
                            let suggestions = crate::diag::suggest_similar(
                                l,
                                jumps.iter().filter_map(|j| j.label.as_deref()),
                            );
                            let mut d = Diag::new(
                                span,
                                format!("I cannot find an enclosing loop label named `{l}`."),
                            )
                            .with_title("UNKNOWN LABEL");
                            if let Some(detail) = crate::diag::format_suggestions(&suggestions) {
                                d = d.with_detail(detail);
                            }
                            return Err(d);
                        }
                    },
                    None => match jumps.iter().rev().find(|j| j.kind == JumpKind::Loop) {
                        Some(j) => j.id,
                        None => {
                            return Err(Diag::new(
                                span,
                                "`continue` can only be used inside a loop.",
                            )
                            .with_title("INVALID CONTINUE"));
                        }
                    },
                };
                push(out, SK::Continue(j));
            }
            S::While { label, cond, body } => {
                let cond = self.expect_expr(cond, BOOL)?;
                let id = self.new_jump();
                let body = self.check_jump_block(body, id, JumpKind::Loop, label.clone());
                push(out, SK::While { id, cond, body });
            }
            S::For {
                label,
                var,
                var_span,
                iter,
                body,
            } => {
                let iter = self.check_expr(iter, None)?;
                let (kind, vty) = match self.types.kind(iter.ty) {
                    TyKind::Array(_) | TyKind::Fixed(..) | TyKind::Str => (ForKind::Index, UINT),
                    TyKind::Map(k, _) => (ForKind::Keys, *k),
                    _ => {
                        let ts = self.types.show(iter.ty);
                        return Err(Diag::new(
                            iter.span,
                            format!("I cannot iterate over `{ts}` in a `for` loop."),
                        )
                        .with_title("TYPE MISMATCH")
                        .with_label(format!("has type `{ts}`"))
                        .with_hint("`for` loops iterate over arrays, strings, or maps."));
                    }
                };
                let id = self.new_jump();
                self.push_scope();
                self.ix.scopes.push(body.span);
                let var = self.declare_local(var, vty, false, LocalKind::Normal, *var_span);
                self.ix.scopes.pop();
                self.idx_type_hint(*var_span, vty);
                let body = self.check_jump_block(body, id, JumpKind::Loop, label.clone());
                self.pop_scope();
                push(
                    out,
                    SK::For {
                        id,
                        var,
                        kind,
                        iter,
                        body,
                    },
                );
            }
            S::Lock {
                label,
                name,
                name_span,
                body,
            } => {
                let (vr, ty) = self.var_ref(name, *name_span)?;
                let TyKind::Mutex(inner) = *self.types.kind(ty) else {
                    let ts = self.types.show(ty);
                    return Err(Diag::new(
                        *name_span,
                        format!("`{name}` has type `{ts}`, which is not a `mutex`."),
                    )
                    .with_title("TYPE MISMATCH")
                    .with_hint(format!("Declare `{name}` with `mutex` if you want to lock it: `mutex {ts} {name} = ...`.")));
                };
                let mutex = Expr::new(EK::Var(vr), ty, *name_span);
                let id = self.new_jump();
                self.push_scope();
                let alias = self.declare_local(name, inner, true, LocalKind::LockAlias, *name_span);
                let body = self.check_jump_block(body, id, JumpKind::Lock, label.clone());
                self.pop_scope();
                push(
                    out,
                    SK::Lock {
                        id,
                        mutex,
                        alias,
                        body,
                    },
                );
            }
            S::Block(b) => {
                let b = self.check_block(b);
                push(out, SK::Block(b));
            }
            S::Fn(f) => {
                if f.public {
                    return Err(Diag::new(span, "Nested functions cannot be marked `pub`.")
                        .with_title("INVALID VISIBILITY")
                        .with_hint(
                            "Remove `pub`, or move this function to the top level of the module.",
                        ));
                }
                let (fid, fty) = self.check_nested_fn(&f.sig, &f.body, Some(&f.sig.name))?;
                let var = self.declare_var(&f.sig.name, fty, false, false, f.sig.span)?;
                push(
                    out,
                    SK::Let(var, Expr::new(EK::Closure(fid), fty, f.sig.span)),
                );
            }
            S::Assert(e) => {
                if !self.fns.iter().any(|f| f.is_test) {
                    return Err(Diag::new(
                        span,
                        "`assert` can only be used inside a `test` block.",
                    )
                    .with_title("INVALID ASSERT")
                    .with_hint("Move this assertion into a `test \"name\" { ... }` block."));
                }
                let x = self.expect_expr(e, BOOL)?;
                push(out, SK::Assert(x));
            }
        }
        Ok(())
    }

    /// Check a block that jump `id` (a `break`, or `continue` for loops) can leave.
    pub fn check_jump_block(
        &mut self,
        b: &ast::Block,
        id: JumpId,
        kind: JumpKind,
        label: Option<String>,
    ) -> Block {
        self.ctx().jumps.push(JumpCtx { id, kind, label });
        let blk = self.check_block(b);
        self.ctx().jumps.pop();
        blk
    }

    fn destructure_msg(&self, ty: TyId, elems: &[TyId], i: usize) -> String {
        match elems.get(i) {
            Some(e) => format!(
                "cannot destructure element `{}` of the tuple into `{}`",
                self.types.show(*e),
                self.types.show(ty)
            ),
            None => "too many destructuring targets for this tuple".into(),
        }
    }

    /// Check a nested function or function literal; returns its id and function type.
    pub fn check_nested_fn(
        &mut self,
        sig: &ast::FnSig,
        body: &ast::Block,
        name: Option<&str>,
    ) -> Result<(FuncId, TyId)> {
        if !sig.type_params.is_empty() {
            return Err(Diag::new(
                sig.span,
                "Generic functions must be declared at module level.",
            )
            .with_title("INVALID GENERIC")
            .with_hint("Move this generic function to the top level of the module."));
        }
        let m = self.module();
        let tp = self.tparams();
        let (params, ret) = self.resolve_sig(sig, m, &tp)?;
        let fty = self.types.intern(TyKind::Fn(params.clone(), ret));
        let display = name.unwrap_or("fn literal").to_string();
        let fid = self.reserve_decl(sig, params.clone(), ret);
        let parent = self.ctx_ref().func;
        let tspans = self.ctx_ref().tspans.clone();
        let mut ctx = FnCtx::new(fid, m, ret, tp);
        ctx.tspans = tspans;
        self.fns.push(ctx);
        if let Some(n) = name {
            let sl = self.declare_local(n, fty, false, LocalKind::Normal, sig.span);
            self.ctx().self_local = Some(sl);
        }
        let (pids, b, end) = self.check_fn_parts(sig, &params, body, &display);
        let ctx = self.fns.pop().unwrap();
        end?;
        self.finish_fn(ctx, display, pids, b, Some(parent));
        Ok((fid, fty))
    }

    /// Resolve a variable name to a reference (without the mutex access check).
    pub fn resolve_var(&mut self, name: &str, span: Span) -> Result<Option<(VarRef, TyId)>> {
        if let Some(l) = self.lookup_local(name, span)? {
            let ty = self.ctx_ref().locals[l].ty;
            return Ok(Some((VarRef::Local(l), ty)));
        }
        let m = self.module();
        if let Some(SymEntry {
            sym: Sym::Globals(list),
            ..
        }) = self.mods[m].syms.get(name)
        {
            let in_main = self.fns.len() == 1 && self.ctx_ref().is_main;
            let g = Self::pick_global(list, span.start, span.file == self.mods[m].file || in_main);
            return Ok(Some((VarRef::Global(g), self.globals[g].ty)));
        }
        Ok(None)
    }

    /// The variable `name` at `span`, which must exist.
    fn var_ref(&mut self, name: &str, span: Span) -> Result<(VarRef, TyId)> {
        let Some((v, ty)) = self.resolve_var(name, span)? else {
            let mut names: Vec<&str> = Vec::new();
            for ctx in &self.fns {
                for scope in &ctx.scopes {
                    for (n, _) in scope {
                        names.push(n.as_str());
                    }
                }
            }
            let m = self.module();
            for (n, e) in &self.mods[m].syms {
                if matches!(e.sym, Sym::Globals(_)) {
                    names.push(n.as_str());
                }
            }
            let suggestions = crate::diag::suggest_similar(name, names);
            let mut d = Diag::new(span, format!("I cannot find a variable named `{name}`."))
                .with_title("NAMING ERROR")
                .with_label("not found in this scope")
                .with_code(codes::UNKNOWN_NAME, &[name]);
            if let Some(detail) = crate::diag::format_suggestions(&suggestions) {
                d = d.with_detail(detail);
            }
            return Err(d);
        };
        self.idx_var_ref(v, span);
        Ok((v, ty))
    }

    /// Mutexes are only accessed through `lock`.
    pub fn reject_mutex(&self, name: &str, ty: TyId, span: Span) -> Result<()> {
        if let TyKind::Mutex(_) = self.types.kind(ty) {
            return Err(Diag::new(
                span,
                format!("`{name}` is a `mutex` and cannot be accessed directly."),
            )
            .with_title("MUTEX ACCESS")
            .with_hint(format!("Lock it first with `lock {name} {{ ... }}`.")));
        }
        Ok(())
    }

    fn check_place(&mut self, e: &ast::Expr) -> Result<(Place, TyId)> {
        use ast::ExprKind as E;
        match &e.kind {
            E::Ident(name) => {
                let (v, ty) = self.var_ref(name, e.span)?;
                self.reject_mutex(name, ty, e.span)?;
                let (mutable, param, def_span) = match v {
                    VarRef::Local(l) => {
                        let f = self.ctx_ref().func;
                        let loc = &self.ctx_ref().locals[l];
                        (
                            loc.mutable,
                            loc.kind == LocalKind::Param,
                            self.ix.local_spans.get(&(f, l)).copied(),
                        )
                    }
                    VarRef::Global(g) => (
                        self.globals[g].mutable,
                        false,
                        self.ix.global_spans.get(&g).copied(),
                    ),
                };
                if param && !mutable {
                    let mut d = Diag::new(
                        e.span,
                        format!("I cannot assign to function parameter `{name}` because it is immutable."),
                    )
                    .with_title("IMMUTABLE PARAMETER")
                    .with_label("cannot reassign immutable parameter")
                    .with_hint("Mark the parameter with `mut` in the function signature if you want to modify it.");
                    if let Some(sp) = def_span {
                        d = d.with_related(sp, format!("`{name}` was declared without `mut` here"));
                    }
                    return Err(d);
                }
                if !mutable {
                    let mut d = Diag::new(
                        e.span,
                        format!("I cannot assign to `{name}` because it is immutable."),
                    )
                    .with_title("IMMUTABLE VARIABLE")
                    .with_label("cannot reassign immutable variable")
                    .with_hint(format!(
                        "Declare `{name}` with `mut` if you want to modify it."
                    ))
                    .with_code(codes::IMMUTABLE, &[]);
                    if let Some(sp) = def_span {
                        d = d.with_related(sp, format!("`{name}` was declared without `mut` here"));
                    }
                    return Err(d);
                }
                Ok((Place::Var(v), ty))
            }
            E::Field(base, name) => {
                let (p, ty) = self.check_place(base)?;
                let def = self.types.struct_def(ty);
                match def.and_then(|d| d.fields.iter().position(|(n, _)| n == name)) {
                    Some(i) => {
                        let ft = def.unwrap().fields[i].1;
                        self.idx_field_ref(ty, i, e.span);
                        Ok((Place::Field(Box::new(p), i), ft))
                    }
                    None if name == "len" && def.is_none() => Err(Diag::new(
                        e.span,
                        "`.len` is read-only and cannot be assigned to.",
                    )
                    .with_title("INVALID ASSIGNMENT")),
                    None => {
                        let ts = self.types.show(ty);
                        let mut d =
                            Diag::new(e.span, format!("`{ts}` has no field named `{name}`."))
                                .with_title("UNKNOWN FIELD");
                        if let Some(def) = def {
                            let suggestions = crate::diag::suggest_similar(
                                name,
                                def.fields.iter().map(|(n, _)| n.as_str()),
                            );
                            if let Some(detail) = crate::diag::format_suggestions(&suggestions) {
                                d = d.with_detail(detail);
                            }
                        }
                        Err(d)
                    }
                }
            }
            E::Index(base, idx) => {
                let (p, ty) = self.check_place(base)?;
                Ok(match self.check_index(idx, ty, e.span)? {
                    (Index::Tuple(i), t) => (Place::TupleIndex(Box::new(p), i), t),
                    (Index::Key(i), t) => (Place::Index(Box::new(p), Box::new(i), false), t),
                })
            }
            _ => Err(Diag::new(e.span, "This expression cannot be assigned to.")
                .with_title("INVALID ASSIGNMENT")
                .with_hint(
                    "You can only assign to mutable variables, struct fields, or indexed elements.",
                )),
        }
    }

    /// The index `idx` into a value of type `ty` (at `span`), and the type of the element.
    pub(super) fn check_index(
        &mut self,
        idx: &ast::Expr,
        ty: TyId,
        span: Span,
    ) -> Result<(Index, TyId)> {
        match self.types.kind(ty).clone() {
            TyKind::Tuple(ts) => {
                let i = tuple_index(idx, ts.len())?;
                Ok((Index::Tuple(i), ts[i]))
            }
            TyKind::Map(k, v) => Ok((Index::Key(self.expect_expr(idx, k)?), v)),
            TyKind::Array(_) | TyKind::Fixed(..) | TyKind::Str => {
                let el = self.types.elem(ty).unwrap();
                Ok((Index::Key(self.seq_index(idx, ty)?), el))
            }
            _ => Err(Diag::new(
                span,
                format!(
                    "I cannot index into a value of type `{}`.",
                    self.types.show(ty)
                ),
            )
            .with_title("INVALID INDEX")
            .with_hint("Only arrays, strings, maps, and tuples can be indexed.")),
        }
    }

    /// Index into an array or string; `$` refers to the base's last index.
    pub fn seq_index(&mut self, idx: &ast::Expr, base_ty: TyId) -> Result<Expr> {
        self.ctx().dollar.push(base_ty);
        let r = self.check_expr(idx, None);
        self.ctx().dollar.pop();
        let i = r?;
        if i.ty != INT && i.ty != UINT {
            let found = self.types.show(i.ty);
            return Err(Diag::new(
                idx.span,
                format!("Indexes must be `int` or `uint`, but found `{found}`."),
            )
            .with_title("TYPE MISMATCH")
            .with_label(format!("has type `{found}`")));
        }
        Ok(i)
    }
}

/// A checked index: a tuple element, or a key or position.
pub(super) enum Index {
    Tuple(usize),
    Key(Expr),
}

fn tuple_index(idx: &ast::Expr, len: usize) -> Result<usize> {
    match idx.kind {
        ast::ExprKind::Int(v, _) if (v as usize) < len => Ok(v as usize),
        ast::ExprKind::Int(v, _) => Err(Diag::new(
            idx.span,
            format!("Tuple index `{v}` is out of range for a tuple with {len} elements."),
        )
        .with_title("INDEX OUT OF BOUNDS")
        .with_hint(format!(
            "Valid indices for this tuple are 0 through {}.",
            len - 1
        ))),
        _ => Err(
            Diag::new(idx.span, "Tuple indices must be integer literals.")
                .with_title("INVALID TUPLE INDEX")
                .with_hint("Write a literal index like `t[0]` or `t[1]`."),
        ),
    }
}
