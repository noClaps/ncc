//! Generic instantiation and compile-time integer constant evaluation.

use std::collections::HashMap;
use std::rc::Rc;

use super::*;

/// Checked `i128` arithmetic shared by constant type expressions and constant slice bounds.
pub(super) fn const_binop(op: ast::BinOp, x: i128, y: i128) -> Option<i128> {
    match op {
        ast::BinOp::Add => x.checked_add(y),
        ast::BinOp::Sub => x.checked_sub(y),
        ast::BinOp::Mul => x.checked_mul(y),
        ast::BinOp::Div if y != 0 => x.checked_div(y),
        ast::BinOp::Mod if y != 0 => x.checked_rem(y),
        _ => None,
    }
}

impl Checker {
    pub fn instantiate_fn(
        &mut self,
        m: usize,
        decl: usize,
        args: Vec<TyId>,
        span: Span,
    ) -> Result<FuncId> {
        let ast = Rc::clone(&self.mods[m].ast);
        let ast::Item::Fn(f) = &ast.items[decl] else {
            unreachable!()
        };
        let (args, tp) = self.bind_generics(&f.sig.name, &f.sig.type_params, args, span)?;
        let key = (m, decl, args.clone());
        if let Some(&f) = self.fn_insts.get(&key) {
            return Ok(f);
        }
        let (params, ret) = self
            .resolve_sig(&f.sig, m, &tp)
            .map_err(|d| self.in_instance(d, &f.sig.name, &args, span))?;
        let id = self.reserve_decl(&f.sig, params, ret);
        self.fn_insts.insert(key, id);
        // generic bodies are type-checked at instantiation; check right away so that errors
        // point at the instantiation that caused them.
        let inst = self.types_name(&f.sig.name, &args);
        let mut decl = f.clone();
        decl.sig.name = inst.clone();
        let before = self.errors.len();
        self.check_nested_body(PendingFn {
            func: id,
            module: m,
            decl,
            tparams: tp,
        });
        for d in &mut self.errors[before..] {
            d.push_related(span, format!("In instantiation `{inst}` here"));
        }
        Ok(id)
    }

    /// Match generic arguments to parameters: types to `type T`, constants to `uint N`.
    /// Constants are checked against their declared type and retagged with it.
    fn bind_generics(
        &mut self,
        name: &str,
        params: &[ast::GenericParam],
        args: Vec<TyId>,
        span: Span,
    ) -> Result<(Vec<TyId>, HashMap<String, TyId>)> {
        if params.len() != args.len() {
            let noun = if params.len() == 1 {
                "generic argument"
            } else {
                "generic arguments"
            };
            return Err(Diag::new(
                span,
                format!(
                    "`{name}` expects {} {noun}, but got {}.",
                    params.len(),
                    args.len()
                ),
            )
            .with_title("GENERIC ARGUMENT MISMATCH"));
        }
        let mut out = Vec::new();
        let mut tp = HashMap::new();
        for (p, a) in params.iter().zip(args) {
            let a = match (&p.konst, self.types.kind(a).clone()) {
                (None, TyKind::Const(_, v)) => {
                    return Err(Diag::new(
                        span,
                        format!(
                            "`{}` is a type parameter of `{name}`, but `{v}` is a constant.",
                            p.name
                        ),
                    )
                    .with_title("GENERIC ARGUMENT MISMATCH")
                    .with_related(p.span, format!("`type {}` declared here", p.name)));
                }
                (None, _) => a,
                (Some(k), TyKind::Const(_, v)) => {
                    let ty = builtin_type(k).unwrap_or(UINT);
                    let (lo, hi) = match ty {
                        BYTE => (0, 255),
                        INT => (i64::MIN as i128, i64::MAX as i128),
                        _ => (0, u64::MAX as i128),
                    };
                    if v < lo || v > hi {
                        return Err(Diag::new(
                            span,
                            format!("`{v}` is out of range for `{k} {}` of `{name}`.", p.name),
                        )
                        .with_title("CONSTANT OUT OF RANGE")
                        .with_related(p.span, format!("`{k} {}` declared here", p.name)));
                    }
                    self.types.intern(TyKind::Const(ty, v))
                }
                (Some(k), _) => {
                    return Err(Diag::new(
                        span,
                        format!(
                            "`{} {}` of `{name}` is a constant parameter, but `{}` is a type.",
                            k,
                            p.name,
                            self.types.show(a)
                        ),
                    )
                    .with_title("GENERIC ARGUMENT MISMATCH")
                    .with_related(p.span, format!("`{k} {}` declared here", p.name)));
                }
            };
            tp.insert(p.name.clone(), a);
            out.push(a);
        }
        Ok((out, tp))
    }

    /// Evaluate a compile-time integer (an array size or a generic constant argument).
    pub fn const_value(&self, c: &ast::ConstExpr, tp: &HashMap<String, TyId>) -> Result<i128> {
        use ast::ConstExpr as C;
        Ok(match c {
            C::Int(n, sp) => i128::try_from(*n).map_err(|_| {
                Diag::new(*sp, "This compile-time constant is too large.")
                    .with_title("CONSTANT OUT OF RANGE")
            })?,
            C::Name(n, sp) => match tp.get(n).map(|t| self.types.kind(*t)) {
                Some(TyKind::Const(_, v)) => *v,
                Some(_) => {
                    return Err(Diag::new(*sp, format!("`{n}` is a type, not a constant."))
                        .with_title("TYPE MISMATCH"));
                }
                None => {
                    let suggestions = crate::diag::suggest_similar(
                        n,
                        tp.iter()
                            .filter(|(_, t)| matches!(self.types.kind(**t), TyKind::Const(..)))
                            .map(|(k, _)| k.as_str()),
                    );
                    let mut d = Diag::new(*sp, format!("I cannot find a constant named `{n}`."))
                        .with_title("UNKNOWN CONSTANT");
                    if let Some(detail) = crate::diag::format_suggestions(&suggestions) {
                        d = d.with_detail(detail);
                    }
                    return Err(d);
                }
            },
            C::Neg(e, _) => -self.const_value(e, tp)?,
            C::Paren(e, _) => self.const_value(e, tp)?,
            C::Bin(op, a, b) => {
                let (x, y) = (self.const_value(a, tp)?, self.const_value(b, tp)?);
                if matches!(op, ast::BinOp::Div | ast::BinOp::Mod) && y == 0 {
                    return Err(Diag::new(
                        c.span(),
                        format!("Division by zero in compile-time constant `{}`.", c.show()),
                    )
                    .with_title("CONSTANT EVALUATION"));
                }
                match const_binop(*op, x, y) {
                    Some(r) if i64::MIN as i128 <= r && r <= u64::MAX as i128 => r,
                    _ => {
                        return Err(Diag::new(
                            c.span(),
                            format!("Compile-time constant `{}` overflows.", c.show()),
                        )
                        .with_title("CONSTANT OVERFLOW"));
                    }
                }
            }
        })
    }

    /// A generic argument: a type, or a constant (`3`, `N - 1`, or a bare constant `N`).
    pub fn resolve_targ(
        &mut self,
        te: &ast::TypeExpr,
        m: usize,
        tp: &HashMap<String, TyId>,
    ) -> Result<TyId> {
        match te {
            ast::TypeExpr::Const(c) => {
                let v = self.const_value(c, tp)?;
                Ok(self.types.intern(TyKind::Const(INT, v)))
            }
            ast::TypeExpr::Named {
                module: None,
                name,
                args,
                ..
            } if args.is_empty()
                && tp
                    .get(name)
                    .is_some_and(|t| matches!(self.types.kind(*t), TyKind::Const(..))) =>
            {
                Ok(tp[name])
            }
            _ => self.resolve_type(te, m, tp),
        }
    }

    /// Point at the instantiation an error in a generic declaration came from.
    fn in_instance(&self, mut d: Diag, name: &str, args: &[TyId], at: Span) -> Diag {
        let inst = self.types_name(name, args);
        d.push_related(at, format!("In instantiation `{inst}` here"));
        d
    }

    /// For the editor: check each generic function that was never instantiated once, with
    /// its type parameters as opaque types named after them and its constants as placeholder
    /// values, so that hover, completion and navigation work inside the body. Errors are
    /// discarded: operations that need a real type (`value.x` on a `T`) just aren't indexed.
    pub(super) fn index_generic_bodies(&mut self) {
        for m in 0..self.mods.len() {
            let ast = Rc::clone(&self.mods[m].ast);
            for (decl, it) in ast.items.iter().enumerate() {
                let ast::Item::Fn(f) = it else { continue };
                let instantiated = self.fn_insts.keys().any(|k| (k.0, k.1) == (m, decl));
                if f.sig.type_params.is_empty() || instantiated {
                    continue;
                }
                let mut tp = HashMap::new();
                let mut consts = Vec::new();
                for p in &f.sig.type_params {
                    let t = match p.konst.as_deref() {
                        None => self.types.new_struct(p.name.clone(), None),
                        Some(k) => {
                            let ty = builtin_type(k).unwrap_or(UINT);
                            let v = sym_const(consts.len()).filter(|_| ty != BYTE).unwrap_or(64);
                            consts.push(p.name.clone());
                            self.types.intern(TyKind::Const(ty, v))
                        }
                    };
                    tp.insert(p.name.clone(), t);
                }
                self.types.sym_consts = consts;
                let before = self.errors.len();
                if let Ok((params, ret)) = self.resolve_sig(&f.sig, m, &tp) {
                    let id = self.reserve_decl(&f.sig, params, ret);
                    self.check_nested_body(PendingFn {
                        func: id,
                        module: m,
                        decl: f.clone(),
                        tparams: tp,
                    });
                }
                self.errors.truncate(before);
                self.types.sym_consts.clear();
                self.ix.index.editor_only.push(f.body.span);
            }
        }
    }

    fn types_name(&self, base: &str, args: &[TyId]) -> String {
        format!("{base}<{}>", self.types.show_list(args))
    }

    pub(super) fn instantiate_type(
        &mut self,
        m: usize,
        decl: usize,
        args: Vec<TyId>,
        span: Span,
    ) -> Result<TyId> {
        let ast = Rc::clone(&self.mods[m].ast);
        let item = &ast.items[decl];
        let (tparams, name) = match item {
            ast::Item::Struct(s) => (&s.type_params, &s.name),
            ast::Item::Enum(e) => (&e.type_params, &e.name),
            _ => unreachable!(),
        };
        let (args, tp) = self.bind_generics(name, tparams, args, span)?;
        let key = (m, decl, args.clone());
        if let Some(&t) = self.type_insts.get(&key) {
            return Ok(t);
        }
        let display = self.types_name(name, &args);
        let generic = Some((name.clone(), args.clone()));
        let ty = match item {
            ast::Item::Struct(_) => self.types.new_struct(display, generic),
            _ => self.types.new_enum(display, generic),
        };
        self.type_insts.insert(key, ty);
        let filled = match item {
            ast::Item::Struct(s) => self.fill_struct(ty, s, m, &tp),
            ast::Item::Enum(e) => self.fill_enum(ty, e, m, &tp),
            _ => unreachable!(),
        };
        filled.map_err(|d| self.in_instance(d, name, &args, span))?;
        if let ast::Item::Struct(_) = item {
            self.check_finite(ty, span)?;
        }
        Ok(ty)
    }
}
