//! Binary operators, inline checked/unchecked arithmetic, equality and casts.

use crate::ast::{BinOp, UnOp};
use crate::diag::Span;
use crate::opt::util::Writes;
use crate::tir::*;
use crate::types::*;

use super::{CGen, CVal};

impl CGen<'_> {
    pub(super) fn binary(&mut self, op: BinOp, a: &Expr, b: &Expr, ty: TyId, span: Span) -> CVal {
        use BinOp::*;
        if matches!(op, And | Or) {
            let av = self.expr(a);
            let r = self.decl("bool", "l", &av.code);
            let not = if op == And { "" } else { "!" };
            self.line(format!("if ({not}{r}) {{"));
            let h = self.cleanup.len();
            let bv = self.expr(b);
            self.line(format!("{r} = {};", bv.code));
            self.end_stmt(h);
            self.line("}");
            return CVal::b(r);
        }
        let [xv, yv] = <[CVal; 2]>::try_from(self.operands(&[a, b])).ok().unwrap();
        let (mut x, mut y) = (xv.code, yv.code);
        let ot = self.p.types.base(a.ty);
        // operands of an inline C operator keep their 64-bit type
        if s_inline(op, ot) {
            x = typed_int(x, a.ty, &self.p.types);
            y = typed_int(y, b.ty, &self.p.types);
        }
        let loc = self.loc(span);
        let s = match ot {
            INT => "i64",
            UINT => "u64",
            BYTE => "u8",
            _ => "",
        };
        let code = match op {
            // release builds check inline, without a call to the runtime
            Add | Sub | Mul | Div | Mod | Pow | Shl | Shr if !s.is_empty() && self.release => {
                return self.checked_inline(op, a.ty, x, y, &loc);
            }
            // checked integer arithmetic: `nc_add_i64` and so on
            Add | Sub | Mul | Div | Mod | Pow | Shl | Shr if !s.is_empty() => {
                let name = format!("{op:?}").to_lowercase();
                format!("nc_{name}_{s}({x}, {y}, {loc})")
            }
            Pow => format!("pow({x}, {y})"),
            Mod | Shl | Shr | And | Or => unreachable!(),
            Add | Sub | Mul | Div | BitAnd | BitOr | BitXor | Lt | Gt | Le | Ge => {
                format!("({x} {} {y})", op.symbol())
            }
            Eq | Ne if self.p.types.is_prim(a.ty) => {
                format!("({})", self.eq_code(a.ty, &x, &y, op == Ne))
            }
            Eq | Ne => self.eq_code(a.ty, &x, &y, op == Ne),
            Concat => {
                let f = match self.p.types.kind(ot) {
                    TyKind::Str => "nc_str_cat",
                    TyKind::Map(..) => "nc_map_cat",
                    _ => "nc_arr_cat",
                };
                return self.temp(ty, &format!("{f}({x}, {y})"));
            }
            In => {
                let bt = self.p.types.base(b.ty);
                match self.p.types.kind(bt) {
                    TyKind::Str if self.p.types.base(a.ty) == CHAR => {
                        format!("nc_str_has_char({y}, {x})")
                    }
                    TyKind::Str => format!("nc_str_has_str({y}, {x})"),
                    kind => {
                        let f = match kind {
                            TyKind::Map(..) => "nc_map_has",
                            _ => "nc_arr_has",
                        };
                        let c = self.tg.ct(a.ty);
                        let k = self.decl(&c, "k", &x);
                        format!("{f}({y}, &{k})")
                    }
                }
            }
        };
        CVal::b(code)
    }

    /// Checked `x op y` on integers of type `t`, written out as statements (release builds): the
    /// same checks and messages as the runtime's `nc_add_i64` and so on.
    fn checked_inline(&mut self, op: BinOp, t: TyId, x: String, y: String, loc: &str) -> CVal {
        let t = self.p.types.base(t);
        let c = match t {
            INT => "int64_t",
            UINT => "uint64_t",
            _ => "uint8_t",
        };
        let x = typed_int(x, t, &self.p.types);
        let y = typed_int(y, t, &self.p.types);
        let r = self.fresh("ov");
        let ovf = format!("nc_panic(\"integer overflow\", {loc});");
        match op {
            BinOp::Shl | BinOp::Shr => return self.shift_inline(op, t, c, &x, &y, loc),
            BinOp::Pow => return self.pow_inline(t, c, &x, &y, loc),
            BinOp::Add | BinOp::Sub | BinOp::Mul => {
                let ckd = format!("ckd_{}", format!("{op:?}").to_lowercase());
                self.line(format!("{c} {r};"));
                self.line(format!("if ({ckd}(&{r}, {x}, {y})) {ovf}"));
            }
            _ => {
                // the operands are evaluated once each, before the tests
                let a = self.decl(c, "a", &x);
                let b = self.decl(c, "b", &y);
                self.line(format!(
                    "if ({b} == 0) nc_panic(\"division by zero\", {loc});"
                ));
                let sym = op.symbol();
                if t == INT && op == BinOp::Div {
                    self.line(format!("if ({a} == INT64_MIN && {b} == -1) {ovf}"));
                    self.line(format!("{c} {r} = {a} / {b};"));
                } else if t == INT {
                    // `INT64_MIN % -1` is undefined in C; the result is 0
                    self.line(format!("{c} {r} = {b} == -1 ? 0 : {a} % {b};"));
                } else {
                    self.line(format!("{c} {r} = ({c})({a} {sym} {b});"));
                }
            }
        }
        CVal::b(r)
    }

    /// Checked `x << y` or `x >> y` (release builds), as the runtime's `nc_shl_i64` and so on:
    /// the amount must be below the width, and a left shift must not lose bits.
    fn shift_inline(&mut self, op: BinOp, t: TyId, c: &str, x: &str, y: &str, loc: &str) -> CVal {
        let bits: i128 = if t == BYTE { 8 } else { 64 };
        let a = self.decl(c, "a", x);
        let n = match c_int_lit(y) {
            Some(k) if (0..bits).contains(&k) => k.to_string(),
            _ => {
                let n = self.decl(c, "n", y);
                let neg = if t == INT {
                    format!("{n} < 0 || ")
                } else {
                    String::new()
                };
                self.line(format!(
                    "if ({neg}{n} >= {bits}) nc_panic(\"shift amount out of range\", {loc});"
                ));
                n
            }
        };
        let ovf = format!("nc_panic(\"integer overflow\", {loc});");
        let r = self.fresh("sh");
        match (op, t) {
            (BinOp::Shl, INT) => {
                // shifting into the sign bit only keeps 0 and -1 representable
                let big = format!("{n} == 63");
                let big_r = format!("{a} == 0 ? 0 : INT64_MIN");
                match c_int_lit(&n) {
                    Some(63) => {
                        self.line(format!("if ({a} != 0 && {a} != -1) {ovf}"));
                        self.line(format!("int64_t {r} = {big_r};"));
                    }
                    Some(_) => {
                        self.line(format!("int64_t {r};"));
                        self.line(format!("if (ckd_mul(&{r}, {a}, INT64_C(1) << {n})) {ovf}"));
                    }
                    None => {
                        self.line(format!("int64_t {r} = {big} ? ({big_r}) : 0;"));
                        self.line(format!(
                            "if ({big} ? ({a} != 0 && {a} != -1) : ckd_mul(&{r}, {a}, INT64_C(1) << {n})) {ovf}"
                        ));
                    }
                }
            }
            (BinOp::Shr, INT) => {
                // rounds towards negative infinity, without relying on C's signed shift
                self.line(format!(
                    "int64_t {r} = {a} >= 0 ? {a} >> {n} : ~(~{a} >> {n});"
                ));
            }
            (BinOp::Shl, UINT) => {
                self.line(format!("if ({n} > 0 && ({a} >> (64 - {n})) != 0) {ovf}"));
                self.line(format!("uint64_t {r} = {a} << {n};"));
            }
            (BinOp::Shl, _) => {
                self.line(format!("if (((unsigned){a} << {n}) > 0xFF) {ovf}"));
                self.line(format!("uint8_t {r} = (uint8_t)({a} << {n});"));
            }
            _ => self.line(format!("{c} {r} = ({c})({a} >> {n});")),
        }
        CVal::b(r)
    }

    /// Checked `x ** y` on integers (release builds), as the runtime's `nc_pow_i64`: by
    /// squaring, checking each multiplication. A constant exponent is unrolled.
    fn pow_inline(&mut self, t: TyId, c: &str, x: &str, y: &str, loc: &str) -> CVal {
        let ovf = format!("nc_panic(\"integer overflow\", {loc});");
        let r = self.fresh("pw");
        if let Some(k) = c_int_lit(y).filter(|k| (0..=64).contains(k)) {
            // the runtime's loop, run here: multiply by the base at each set bit
            let mut base = self.decl(c, "a", x);
            if k == 0 {
                self.line(format!("{c} {r} = 1;"));
            }
            let mut e = k;
            // the result is 1 until the first set bit: multiplying by it cannot overflow
            let mut first = true;
            while e > 0 {
                if e & 1 == 1 {
                    if first {
                        self.line(format!("{c} {r} = {base};"));
                        first = false;
                    } else {
                        self.line(format!("if (ckd_mul(&{r}, {r}, {base})) {ovf}"));
                    }
                }
                e >>= 1;
                if e > 0 {
                    let sq = self.fresh("sq");
                    self.line(format!("{c} {sq};"));
                    self.line(format!("if (ckd_mul(&{sq}, {base}, {base})) {ovf}"));
                    base = sq;
                }
            }
            return CVal::b(r);
        }
        let a = self.decl(c, "a", x);
        let e = self.decl(c, "e", y);
        if t == INT {
            self.line(format!(
                "if ({e} < 0) nc_panic(\"negative exponent\", {loc});"
            ));
        }
        self.line(format!("{c} {r} = 1;"));
        self.line(format!("while ({e} > 0) {{"));
        self.line(format!("if (({e} & 1) && ckd_mul(&{r}, {r}, {a})) {ovf}"));
        self.line(format!("{e} >>= 1;"));
        self.line(format!("if ({e} > 0 && ckd_mul(&{a}, {a}, {a})) {ovf}"));
        self.line("}");
        CVal::b(r)
    }

    /// An operation whose check the optimiser proved to pass (see `EK::Unchecked`), written as
    /// the plain C operation.
    pub(super) fn unchecked(&mut self, e: &Expr) -> CVal {
        let ints = |t: TyId| matches!(t, INT | UINT | BYTE);
        match &e.kind {
            EK::Binary(
                op @ (BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod),
                a,
                b,
            ) if ints(self.p.types.base(a.ty)) => {
                let [xv, yv] = <[CVal; 2]>::try_from(self.operands(&[a, b])).ok().unwrap();
                let x = typed_int(xv.code, a.ty, &self.p.types);
                let y = typed_int(yv.code, b.ty, &self.p.types);
                let code = format!("({x} {} {y})", op.symbol());
                CVal::b(if self.p.types.base(a.ty) == BYTE {
                    format!("((uint8_t){code})")
                } else {
                    code
                })
            }
            EK::Unary(UnOp::Neg, a) if self.p.types.base(a.ty) == INT => {
                let x = self.expr(a).code;
                CVal::b(format!("(-{})", typed_int(x, a.ty, &self.p.types)))
            }
            EK::Cast(x)
                if matches!(
                    (self.p.types.base(x.ty), self.p.types.base(e.ty)),
                    (INT, UINT) | (UINT, INT)
                ) =>
            {
                let v = self.expr(x).code;
                let c = self.ct(e.ty);
                CVal::b(format!("(({c}){v})"))
            }
            EK::Index(b, idx)
                if matches!(
                    self.p.types.kind(self.p.types.base(b.ty)),
                    TyKind::Array(_) | TyKind::Fixed(..)
                ) =>
            {
                let bv = self.expr(b);
                let bv = self.pin(b, bv, &Writes::of_expr(idx));
                let bn = self.bind(b.ty, &bv);
                let ec = self.ct(e.ty);
                let i = self.expr(idx).code;
                let i = if self.p.types.base(idx.ty) == INT {
                    format!("(uint64_t){i}")
                } else {
                    i
                };
                CVal::b(format!("((({ec} *){bn}->data)[{i}])"))
            }
            _ => self.expr(e),
        }
    }

    /// Whether `x` equals `y`, both of type `t`, or differs if `ne`: binds tighter than `&&`
    /// and `||`, and is an operand of anything else when `t` is not primitive.
    pub(super) fn eq_code(&mut self, t: TyId, x: &str, y: &str, ne: bool) -> String {
        if self.p.types.is_prim(t) {
            format!("{x} {} {y}", if ne { "!=" } else { "==" })
        } else {
            self.tg.need(t);
            format!("{}eq_{}({x}, {y})", if ne { "!" } else { "" }, self.h(t))
        }
    }

    pub(super) fn cast(&mut self, x: &Expr, to: TyId, span: Span) -> CVal {
        let v = self.expr(x);
        let from = self.p.types.base(x.ty);
        let loc = self.loc(span);
        let to_base = self.p.types.base(to);
        if to_base == STR {
            return self.str_of(x.ty, &v.code);
        }
        let tk = self.p.types.kind(to_base);
        let c = &v.code;
        match (from, tk) {
            (BOOL, TyKind::Int | TyKind::UInt) => {
                CVal::b(format!("({})({c} ? 1 : 0)", self.tg.ct(to)))
            }
            (BYTE, TyKind::Char | TyKind::Int | TyKind::UInt) | (INT | UINT, TyKind::Float) => {
                CVal::b(format!("({}){c}", self.tg.ct(to)))
            }
            (INT, TyKind::UInt) if self.release => {
                let x = self.decl("int64_t", "x", c);
                self.line(format!(
                    "if ({x} < 0) nc_panic(\"negative value cannot be converted to uint\", {loc});"
                ));
                CVal::b(format!("((uint64_t){x})"))
            }
            (UINT, TyKind::Int) if self.release => {
                let x = self.decl("uint64_t", "x", c);
                self.line(format!(
                    "if ({x} > (uint64_t)INT64_MAX) nc_panic(\"value out of range for int\", {loc});"
                ));
                CVal::b(format!("((int64_t){x})"))
            }
            (INT, TyKind::UInt) => CVal::b(format!("nc_i64_to_u64({c}, {loc})")),
            (UINT, TyKind::Int) => CVal::b(format!("nc_u64_to_i64({c}, {loc})")),
            (FLOAT, TyKind::Int) => CVal::b(format!("nc_f64_to_i64({c}, {loc})")),
            (FLOAT, TyKind::UInt) => CVal::b(format!("nc_f64_to_u64({c}, {loc})")),
            (CHAR, TyKind::Array(_)) => self.temp(to, &format!("nc_char_bytes({c}, &ti_{BYTE})")),
            (INT, TyKind::Array(_)) => {
                self.temp(to, &format!("nc_u64_le_bytes((uint64_t){c}, &ti_{BYTE})"))
            }
            (UINT, TyKind::Array(_)) => self.temp(to, &format!("nc_u64_le_bytes({c}, &ti_{BYTE})")),
            (FLOAT, TyKind::Array(_)) => {
                let b = self.fresh("fb");
                self.line(format!(
                    "uint64_t {b}; {{ double d_ = {c}; memcpy(&{b}, &d_, 8); }}"
                ));
                self.temp(to, &format!("nc_u64_le_bytes({b}, &ti_{BYTE})"))
            }
            (STR, TyKind::Array(e)) if *e == CHAR => {
                self.temp(to, &format!("nc_str_to_chars({c}, &ti_{CHAR})"))
            }
            (STR, TyKind::Array(_)) => self.temp(
                to,
                &format!("nc_bytes_of({c}->data, {c}->blen, &ti_{BYTE})"),
            ),
            _ => v,
        }
    }
}

/// Whether `binary` writes `op` on operands of type `ot` as an inline C operator rather than
/// a function call.
fn s_inline(op: BinOp, ot: TyId) -> bool {
    use BinOp::*;
    match op {
        Add | Sub | Mul | Div | Mod | Pow | Shl | Shr => !matches!(ot, INT | UINT | BYTE),
        BitAnd | BitOr | BitXor | Lt | Gt | Le | Ge | Eq | Ne => true,
        And | Or | Concat | In => false,
    }
}

/// A bare integer literal `code` of type `ty` with its C type made explicit, for use where
/// C would otherwise compute in `int`.
pub(super) fn typed_int(code: String, ty: TyId, types: &Types) -> String {
    let digits = code.strip_prefix('-').unwrap_or(&code);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return code;
    }
    match types.base(ty) {
        INT => format!("INT64_C({code})"),
        UINT => format!("UINT64_C({code})"),
        _ => code,
    }
}

/// The value of a C integer literal as written by the backend (`5`, `INT64_C(5)`,
/// `UINT64_C(5)`, `(uint8_t)5`).
fn c_int_lit(code: &str) -> Option<i128> {
    let inner = code
        .strip_prefix("INT64_C(")
        .or_else(|| code.strip_prefix("UINT64_C("))
        .and_then(|c| c.strip_suffix(')'))
        .or_else(|| code.strip_prefix("(uint8_t)"))
        .unwrap_or(code);
    let digits = inner.strip_prefix('-').unwrap_or(inner);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    inner.parse().ok()
}
