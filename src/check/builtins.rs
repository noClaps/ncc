//! Builtin functions (`@print`, `@as`, `@args`, `@env`, `@target`, `@embed`).

use super::*;
use crate::ast::ExprKind as E;

impl Checker {
    pub(super) fn check_builtin(
        &mut self,
        name: &str,
        ty: Option<&ast::TypeExpr>,
        args: &[ast::Expr],
        span: Span,
    ) -> Result<Expr> {
        match name {
            "print" | "println" | "eprint" | "eprintln" => {
                let mut xs = Vec::new();
                for a in args {
                    let x = self.check_expr(a, None)?;
                    self.require_plain(x.ty, a.span, "cannot be printed")?;
                    xs.push(x);
                }
                let to = if name.starts_with('e') {
                    PrintTo::Stderr
                } else {
                    PrintTo::Stdout
                };
                Ok(Expr::new(
                    EK::Print(to, name.ends_with("ln"), xs),
                    VOID,
                    span,
                ))
            }
            "as" => {
                let Some(te) = ty else {
                    return Err(Diag::new(span, "`@as` expects a target type and a value.")
                        .with_title("BUILTIN ERROR")
                        .with_hint("Write `@as(TargetType, value)`."));
                };
                if args.len() != 1 {
                    return Err(Diag::new(
                        span,
                        "`@as` expects a target type and a single value: `@as(T, value)`.",
                    )
                    .with_title("BUILTIN ERROR"));
                }
                let t = self.resolve_type_here(te)?;
                let x = self.check_expr(&args[0], Some(t))?;
                self.check_cast(x, t, span)
            }
            "args" | "env" | "target" => {
                if ty.is_some() || !args.is_empty() {
                    return Err(Diag::new(span, format!("`@{name}` takes no arguments."))
                        .with_title("TOO MANY ARGUMENTS")
                        .with_hint(format!("Call it as `@{name}()`.")));
                }
                let (kind, ty) = match name {
                    "args" => (EK::Args, self.types.array(STR)),
                    "env" => (EK::Env, self.types.intern(TyKind::Map(STR, STR))),
                    _ => (EK::Target, self.types.tuple(vec![STR, STR])),
                };
                Ok(Expr::new(kind, ty, span))
            }
            "embed" => {
                let [arg] = args else {
                    return Err(Diag::new(
                        span,
                        "`@embed` expects a single path: `@embed(\"./file\")`.",
                    )
                    .with_title("BUILTIN ERROR"));
                };
                let path = match &arg.kind {
                    E::Str(segs) if let [ast::StrSeg::Lit(s)] = segs.as_slice() => s,
                    _ => {
                        return Err(Diag::new(
                            arg.span,
                            "`@embed` paths must be plain string literals.",
                        )
                        .with_title("BUILTIN ERROR")
                        .with_hint(
                            "Remove any string interpolation or variables from the `@embed` path.",
                        ));
                    }
                };
                let file = self.resolve_embed_path(path, arg.span)?;
                let bytes = std::fs::read(&file).map_err(|e| {
                    Diag::new(
                        arg.span,
                        format!("I could not read `{}`: {e}.", file.display()),
                    )
                    .with_title("EMBED ERROR")
                })?;
                let ty = self.types.array(BYTE);
                Ok(Expr::new(
                    EK::Embed(std::rc::Rc::new(bytes), file),
                    ty,
                    span,
                ))
            }
            _ => {
                let suggestions = crate::diag::suggest_similar(
                    name,
                    [
                        "print", "println", "eprint", "eprintln", "as", "args", "env", "target",
                        "embed",
                    ],
                );
                let mut d = Diag::new(span, format!("I do not know a builtin named `@{name}`."))
                    .with_title("UNKNOWN BUILTIN");
                if let Some(detail) = crate::diag::format_suggestions(
                    &suggestions
                        .iter()
                        .map(|s| format!("@{s}"))
                        .collect::<Vec<_>>(),
                ) {
                    d = d.with_detail(detail);
                }
                Err(d)
            }
        }
    }

    /// Resolve an `@embed` path like a relative import: `./` and `../` from the current file,
    /// `.../` from the project root.
    fn resolve_embed_path(&self, path: &str, span: Span) -> Result<std::path::PathBuf> {
        if !(path.starts_with("./") || path.starts_with("../") || path.starts_with(".../")) {
            return Err(Diag::new(
                span,
                "`@embed` paths must start with `./`, `../`, or `.../`.",
            )
            .with_title("INVALID EMBED PATH")
            .with_hint(
                "Use `./` or `../` relative to this file, or `.../` relative to the project root.",
            ));
        }
        let m = self.module();
        let dir = self.mods[m].path.parent().unwrap().to_path_buf();
        let Some(file) =
            crate::modules::resolve_prefixed_path(&dir, path, || crate::modules::find_root(&dir))
        else {
            return Err(Diag::new(
                span,
                format!(
                    "I cannot resolve `{path}` because no `.nc/config.toml` was found in `{}` or any parent directory.",
                    dir.display()
                ),
            )
            .with_title("EMBED ERROR")
            .with_hint("Run `ncc init` at your project root, or use a relative `./` path."));
        };
        if !file.is_file() {
            return Err(
                Diag::new(span, format!("I cannot find the file `{path}` to embed."))
                    .with_title("MISSING FILE")
                    .with_detail(format!("I looked for it at:\n\n    {}", file.display())),
            );
        }
        Ok(file)
    }

    fn check_cast(&mut self, x: Expr, t: TyId, span: Span) -> Result<Expr> {
        let retype = |x: Expr| Ok(Expr::new(EK::Retype(Box::new(x)), t, span));
        if x.ty == t {
            return Ok(x);
        }
        // nominal types and their underlying type
        let underlying = |a: TyId| match self.types.kind(a) {
            TyKind::Named(n) => Some(self.types.named[*n as usize].underlying),
            _ => None,
        };
        if underlying(t) == Some(x.ty) || underlying(x.ty) == Some(t) {
            return retype(x);
        }
        let from = self.types.kind(x.ty).clone();
        let to = self.types.kind(t).clone();
        let bytes = self.types.array(BYTE);
        let chars = self.types.array(CHAR);
        let ok = match (&from, &to) {
            (TyKind::Fixed(e, _), TyKind::Array(f)) if e == f => return retype(x),
            (TyKind::Array(_), TyKind::Fixed(..)) => {
                return Err(Diag::new(
                    span,
                    "I cannot convert a dynamic array to a fixed-size array.",
                )
                .with_title("INVALID CONVERSION")
                .with_hint("Dynamic arrays have a length only known at run time."));
            }
            // to a string (the value must be printable, checked below)
            (
                TyKind::Fixed(..)
                | TyKind::Bool
                | TyKind::Byte
                | TyKind::Char
                | TyKind::Int
                | TyKind::UInt
                | TyKind::Float
                | TyKind::Enum(_)
                | TyKind::Map(..)
                | TyKind::Struct(_)
                | TyKind::Tuple(_),
                TyKind::Str,
            ) => true,
            (TyKind::Bool | TyKind::Float, TyKind::Int | TyKind::UInt)
            | (TyKind::Byte, TyKind::Char | TyKind::Int | TyKind::UInt)
            | (TyKind::Int, TyKind::UInt | TyKind::Float)
            | (TyKind::UInt, TyKind::Int | TyKind::Float) => true,
            // to bytes (and a string to chars)
            (TyKind::Char | TyKind::Int | TyKind::UInt | TyKind::Float, _) => t == bytes,
            (TyKind::Str, _) => t == bytes || t == chars,
            _ => false,
        };
        if !ok {
            return Err(Diag::new(
                span,
                format!(
                    "I cannot convert `{}` to `{}` with `@as`.",
                    self.types.show(x.ty),
                    self.types.show(t)
                ),
            )
            .with_title("INVALID CONVERSION"));
        }
        if to == TyKind::Str {
            self.require_plain(x.ty, span, "cannot be converted to a string")?;
        }
        Ok(Expr::new(EK::Cast(Box::new(x)), t, span))
    }
}
