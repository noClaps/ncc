//! String formatting, string builders and direct printing.

use crate::ast::BinOp;
use crate::tir::*;
use crate::types::*;

use super::types::c_escape_bytes;
use super::{CGen, CVal};

enum Piece<'e> {
    Text(String),
    Value(&'e Expr),
}

fn flatten<'e>(e: &'e Expr, out: &mut Vec<Piece<'e>>) {
    if let Some(t) = lit_text(e) {
        return out.push(Piece::Text(t));
    }
    match &e.kind {
        EK::Format(parts) => parts.iter().for_each(|p| flatten(p, out)),
        EK::ToStr(x) => flatten(x, out),
        // the pieces of a string concatenation are written one after the other
        EK::Binary(BinOp::Concat, a, b) if a.ty == STR && b.ty == STR => {
            flatten(a, out);
            flatten(b, out);
        }
        _ => out.push(Piece::Value(e)),
    }
}

impl CGen<'_> {
    /// Declare a new string builder holding the string forms of `parts`.
    pub(super) fn new_sb(&mut self, parts: &[Expr]) -> String {
        let sb = self.fresh("sb");
        self.line(format!("nc_sb {sb} = nc_sb_new();"));
        let mut text = String::new();
        for p in parts {
            self.fmt_into(&sb, p, &mut text);
        }
        self.put_text(&sb, &mut text);
        sb
    }

    /// Print `args` straight to the stream, without building the line in a string builder,
    /// when they are literal text, integers, booleans and strings (directly, interpolated or
    /// concatenated).
    /// Runs of everything but strings are one `fprintf`, strings are written with `fwrite`,
    /// and the stream is locked around more than one call, so concurrent prints still don't
    /// mix. Returns whether it did.
    pub(super) fn print_direct(&mut self, to: PrintTo, nl: bool, args: &[Expr]) -> bool {
        let mut pieces = vec![];
        for a in args {
            flatten(a, &mut pieces);
        }
        if nl {
            pieces.push(Piece::Text("\n".into()));
        }
        let simple = |t: TyId| {
            matches!(
                self.p.types.kind(self.p.types.base(t)),
                TyKind::Int | TyKind::UInt | TyKind::Byte | TyKind::Bool | TyKind::Str
            )
        };
        if !pieces
            .iter()
            .all(|p| matches!(p, Piece::Text(_)) || matches!(p, Piece::Value(e) if simple(e.ty)))
        {
            return false;
        }
        let exprs: Vec<&Expr> = (pieces.iter())
            .filter_map(|p| match p {
                Piece::Value(e) => Some(*e),
                Piece::Text(_) => None,
            })
            .collect();
        let mut vals = self.operands(&exprs).into_iter();
        let f = if to == PrintTo::Stderr {
            self.line("fflush(stdout);");
            "stderr"
        } else {
            "stdout"
        };
        // calls of one `fprintf` (format and arguments) or of `fwrite` (data and length)
        let mut calls: Vec<String> = vec![];
        let (mut fmt, mut fargs) = (String::new(), Vec::<String>::new());
        let flush = |fmt: &mut String, fargs: &mut Vec<String>, calls: &mut Vec<String>| {
            if fmt.is_empty() {
                return;
            }
            if fargs.is_empty() {
                let n = fmt.replace("%%", "%");
                let lit = c_escape_bytes(n.as_bytes());
                calls.push(format!("fwrite(\"{lit}\", 1, {}, {f});", n.len()));
            } else {
                let lit = c_escape_bytes(fmt.as_bytes());
                calls.push(format!("fprintf({f}, \"{lit}\", {});", fargs.join(", ")));
            }
            fmt.clear();
            fargs.clear();
        };
        for p in &pieces {
            match p {
                Piece::Text(t) => fmt.push_str(&t.replace('%', "%%")),
                Piece::Value(e) => {
                    let v = vals.next().unwrap().code;
                    match self.p.types.kind(self.p.types.base(e.ty)) {
                        TyKind::Int => {
                            fmt.push_str("%lld");
                            fargs.push(format!("(long long){v}"));
                        }
                        TyKind::UInt | TyKind::Byte => {
                            fmt.push_str("%llu");
                            fargs.push(format!("(unsigned long long){v}"));
                        }
                        TyKind::Bool => {
                            fmt.push_str("%s");
                            fargs.push(format!("({v} ? \"true\" : \"false\")"));
                        }
                        _ => {
                            flush(&mut fmt, &mut fargs, &mut calls);
                            let sv = self.bind(e.ty, &CVal::b(v));
                            calls.push(format!("fwrite({sv}->data, 1, (size_t){sv}->blen, {f});"));
                        }
                    }
                }
            }
        }
        flush(&mut fmt, &mut fargs, &mut calls);
        let lock = calls.len() > 1;
        if lock {
            self.line(format!("flockfile({f});"));
        }
        for c in calls {
            self.line(c);
        }
        if lock {
            self.line(format!("funlockfile({f});"));
        }
        true
    }

    /// Write the literal text gathered by `fmt_into` into the string builder `sb`.
    fn put_text(&mut self, sb: &str, text: &mut String) {
        if !text.is_empty() {
            let lit = c_escape_bytes(text.as_bytes());
            self.line(format!("nc_sb_put(&{sb}, \"{lit}\", {});", text.len()));
            text.clear();
        }
    }

    /// The string form of a value of type `ty`.
    pub(super) fn str_of(&mut self, ty: TyId, code: &str) -> CVal {
        let sb = self.new_sb(&[]);
        self.str_into(&sb, ty, code);
        self.temp(STR, &format!("nc_sb_finish(&{sb})"))
    }

    /// Append the string form of `e` to the string builder `sb`, writing the parts of string
    /// conversions and interpolations straight into it instead of building each separately.
    /// Literal text is gathered in `text`, so adjacent literals are written with one call.
    fn fmt_into(&mut self, sb: &str, e: &Expr, text: &mut String) {
        if let Some(s) = lit_text(e) {
            text.push_str(&s);
            return;
        }
        match &e.kind {
            EK::Format(parts) => {
                for p in parts {
                    self.fmt_into(sb, p, text);
                }
            }
            EK::ToStr(x) => self.fmt_into(sb, x, text),
            _ => {
                self.put_text(sb, text);
                let v = self.expr(e);
                self.str_into(sb, e.ty, &v.code);
            }
        }
    }

    /// Append the string form of a value to a string builder.
    fn str_into(&mut self, sb: &str, ty: TyId, code: &str) {
        self.tg.need(ty);
        let h = self.h(ty);
        self.line(format!("st_{h}(&{sb}, {code});"));
    }
}

/// The printed text of a literal argument, if it is one.
pub(super) fn lit_text(e: &Expr) -> Option<String> {
    match &e.kind {
        EK::Lit(Lit::Str(s)) => Some(s.clone()),
        EK::Lit(Lit::Int(i)) => Some(i.to_string()),
        EK::Lit(Lit::UInt(u)) => Some(u.to_string()),
        EK::Lit(Lit::Byte(b)) => Some(b.to_string()),
        EK::Lit(Lit::Bool(b)) => Some(b.to_string()),
        EK::Lit(Lit::Char(c)) => char::from_u32(*c).map(|c| c.to_string()),
        EK::Lit(Lit::Float(f)) => Some(crate::eval::fmt_float(*f)),
        EK::Retype(x) => lit_text(x),
        _ => None,
    }
}
