//! Runtime values, operators, path updates and literal conversions for compile-time evaluation.

use std::rc::Rc;

use crate::ast::BinOp;
use crate::diag::Span;
use crate::tir::*;
use crate::types::*;

use super::env::Env;

#[derive(Clone, Debug, PartialEq)]
pub enum Val {
    Void,
    Bool(bool),
    Byte(u8),
    Int(i64),
    UInt(u64),
    Float(f64),
    Char(u32),
    Str(Rc<str>),
    Arr(Rc<Vec<Self>>),
    /// insertion-ordered association list
    Map(Rc<Vec<(Self, Self)>>),
    Tuple(Rc<Vec<Self>>),
    Struct(Rc<Vec<Self>>),
    Variant(usize, Rc<Vec<Self>>),
    None,
    Some(Box<Self>),
    Ok(Box<Self>),
    Err(Rc<str>),
    /// function value: function id and captured values (by value only)
    Fn(FuncId, Rc<Vec<Self>>),
}

/// Why evaluation stopped.
pub(super) enum Stop {
    /// The program would panic: message and location.
    Panic(String, Span),
    /// Evaluation is not possible at compile time (impure operation, budget exhausted, ...).
    Unknown,
}

pub(super) enum Flow {
    Normal,
    Return(Val),
    Throw(Rc<str>),
    Break(JumpId, Option<Val>),
    Continue(JumpId),
}

pub(super) type R<T> = Result<T, Stop>;

pub(super) enum PathStep {
    Elem(usize),
    Index(Val, Span),
}

pub(super) fn panic<T>(msg: &str, span: Span) -> R<T> {
    Err(Stop::Panic(msg.to_string(), span))
}

/// The value in `v`, or a panic with `msg` when there is none.
pub(super) fn or_panic<T>(v: Option<T>, msg: &str, span: Span) -> R<T> {
    v.map_or_else(|| panic(msg, span), Ok)
}

/// The length of an array or (in characters) a string.
pub(super) fn seq_len(v: &Val) -> R<usize> {
    match v {
        Val::Arr(a) => Ok(a.len()),
        Val::Str(s) => Ok(s.chars().count()),
        _ => Err(Stop::Unknown),
    }
}

pub(super) fn set_path(slot: &mut Val, path: &[PathStep], v: Val) -> R<()> {
    if path.is_empty() {
        *slot = v;
        return Ok(());
    }
    match (&path[0], slot) {
        (PathStep::Elem(i), Val::Tuple(xs) | Val::Struct(xs)) => {
            set_path(&mut Rc::make_mut(xs)[*i], &path[1..], v)
        }
        (PathStep::Index(i, isp), Val::Arr(xs)) => {
            let k = idx_checked(i, *isp)? as usize;
            let slot = or_panic(Rc::make_mut(xs).get_mut(k), "index out of bounds", *isp)?;
            set_path(slot, &path[1..], v)
        }
        (PathStep::Index(k, _), Val::Map(m)) => {
            let m = Rc::make_mut(m);
            if let Some(pos) = m.iter().position(|(kk, _)| val_eq(kk, k)) {
                set_path(&mut m[pos].1, &path[1..], v)
            } else if path.len() == 1 {
                m.push((k.clone(), v));
                Ok(())
            } else {
                Err(Stop::Unknown)
            }
        }
        (PathStep::Index(i, isp), Val::Str(s)) if path.len() == 1 => {
            let k = idx_checked(i, *isp)? as usize;
            let Val::Char(c) = v else {
                return Err(Stop::Unknown);
            };
            let mut chars: Vec<char> = s.chars().collect();
            let slot = or_panic(chars.get_mut(k), "string index out of bounds", *isp)?;
            *slot = char::from_u32(c).ok_or(Stop::Unknown)?;
            *s = chars.into_iter().collect::<String>().into();
            Ok(())
        }
        _ => Err(Stop::Unknown),
    }
}

pub(super) fn read_path(r: VarRef, path: &[PathStep], env: &Env) -> R<Val> {
    let mut cur = env.var(r)?;
    for st in path {
        cur = match (st, &cur) {
            (PathStep::Elem(i), Val::Tuple(xs) | Val::Struct(xs)) => xs[*i].clone(),
            (PathStep::Index(k, _), Val::Map(m)) => m
                .iter()
                .find(|(kk, _)| val_eq(kk, k))
                .map(|x| x.1.clone())
                .ok_or(Stop::Unknown)?,
            (PathStep::Index(i, sp), Val::Arr(a)) => a
                .get(idx_checked(i, *sp)? as usize)
                .cloned()
                .ok_or(Stop::Unknown)?,
            _ => return Err(Stop::Unknown),
        };
    }
    Ok(cur)
}

pub(super) fn idx_checked(v: &Val, span: Span) -> R<u64> {
    match v {
        Val::UInt(u) => Ok(*u),
        Val::Int(i) if *i >= 0 => Ok(*i as u64),
        Val::Int(_) => panic("negative index", span),
        _ => Err(Stop::Unknown),
    }
}

pub(super) fn map_set(m: &mut Vec<(Val, Val)>, k: Val, v: Val) {
    if let Some(e) = m.iter_mut().find(|(kk, _)| val_eq(kk, &k)) {
        e.1 = v;
    } else {
        m.push((k, v));
    }
}

/// Structural equality with IEEE semantics for floats.
pub(super) fn val_eq(a: &Val, b: &Val) -> bool {
    match (a, b) {
        (Val::Float(x), Val::Float(y)) => x == y,
        (Val::Arr(x), Val::Arr(y))
        | (Val::Tuple(x), Val::Tuple(y))
        | (Val::Struct(x), Val::Struct(y)) => {
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(a, b)| val_eq(a, b))
        }
        (Val::Variant(i, x), Val::Variant(j, y)) => {
            i == j && x.iter().zip(y.iter()).all(|(a, b)| val_eq(a, b))
        }
        (Val::Map(x), Val::Map(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.iter().any(|(k2, v2)| val_eq(k, k2) && val_eq(v, v2)))
        }
        (Val::Some(x), Val::Some(y)) | (Val::Ok(x), Val::Ok(y)) => val_eq(x, y),
        (Val::Fn(..), _) => false,
        _ => a == b,
    }
}

pub(super) fn lit_to_val(l: &Lit) -> Val {
    match l {
        Lit::Bool(b) => Val::Bool(*b),
        Lit::Byte(b) => Val::Byte(*b),
        Lit::Int(i) => Val::Int(*i),
        Lit::UInt(u) => Val::UInt(*u),
        Lit::Float(f) => Val::Float(*f),
        Lit::Char(c) => Val::Char(*c),
        Lit::Str(s) => Val::Str(s.as_str().into()),
    }
}

/// Is this expression a tree of literals (suitable as constant call arguments)?
pub(super) fn is_lit_tree(e: &Expr) -> bool {
    match &e.kind {
        EK::Lit(_) | EK::None | EK::FnRef(_) => true,
        EK::Tuple(xs) | EK::Array(xs) | EK::Struct(xs) | EK::Variant(_, xs) => {
            xs.iter().all(is_lit_tree)
        }
        EK::Map(es) => es.iter().all(|(k, v)| is_lit_tree(k) && is_lit_tree(v)),
        EK::Some(x) | EK::Retype(x) => is_lit_tree(x),
        _ => false,
    }
}

/// The elements of an array literal (fixed or dynamic).
pub(super) fn array_lit(e: &Expr) -> Option<&[Expr]> {
    match &e.kind {
        EK::Array(xs) => Some(xs),
        EK::Retype(x) => array_lit(x),
        _ => None,
    }
}

/// Convert a value back into an IR expression (literals only).
pub(super) fn val_expr(v: &Val, ty: TyId, span: Span, t: &Types) -> Option<Expr> {
    let b = t.base(ty);
    let items = |xs: &[Val], tys: &mut dyn Iterator<Item = TyId>| -> Option<Vec<Expr>> {
        xs.iter()
            .zip(tys)
            .map(|(x, et)| val_expr(x, et, span, t))
            .collect()
    };
    let kind = match (v, t.kind(b)) {
        (Val::Bool(x), _) => EK::Lit(Lit::Bool(*x)),
        (Val::Byte(x), _) => EK::Lit(Lit::Byte(*x)),
        (Val::Int(x), _) => EK::Lit(Lit::Int(*x)),
        (Val::UInt(x), _) => EK::Lit(Lit::UInt(*x)),
        (Val::Float(x), _) => EK::Lit(Lit::Float(*x)),
        (Val::Char(x), _) => EK::Lit(Lit::Char(*x)),
        (Val::Str(s), _) if b == STR || b == ERROR => EK::Lit(Lit::Str(s.to_string())),
        (Val::None, TyKind::Opt(_)) => EK::None,
        (Val::Some(x), TyKind::Opt(i)) => EK::Some(Box::new(val_expr(x, *i, span, t)?)),
        (Val::Tuple(xs), TyKind::Tuple(ts)) => EK::Tuple(items(xs, &mut ts.iter().copied())?),
        (Val::Struct(xs), TyKind::Struct(si)) => {
            let fs = &t.structs[*si as usize].fields;
            EK::Struct(items(xs, &mut fs.iter().map(|f| f.1))?)
        }
        (Val::Arr(xs), _) if b != STR => EK::Array(items(xs, &mut std::iter::repeat(t.elem(b)?))?),
        (Val::Map(es), TyKind::Map(kt, vt)) => EK::Map(
            es.iter()
                .map(|(k, v)| Some((val_expr(k, *kt, span, t)?, val_expr(v, *vt, span, t)?)))
                .collect::<Option<Vec<_>>>()?,
        ),
        (Val::Variant(i, xs), TyKind::Enum(ei)) => {
            let ps = &t.enums[*ei as usize].variants[*i].1;
            EK::Variant(*i, items(xs, &mut ps.iter().copied())?)
        }
        _ => return None,
    };
    Some(Expr { kind, ty, span })
}

/// Float formatting identical to the runtime's `nc_sb_f64`.
pub fn fmt_float(v: f64) -> String {
    if v.is_nan() {
        return "nan".into();
    }
    if v.is_infinite() {
        return if v < 0.0 { "-inf".into() } else { "inf".into() };
    }
    // shortest round-trip digits via Rust's formatting
    let sci = format!("{v:e}");
    let (mant, exp) = sci.split_once('e').unwrap();
    let exp: i32 = exp.parse().unwrap();
    let neg = mant.starts_with('-');
    let digits: String = mant.chars().filter(char::is_ascii_digit).collect();
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    if (-5..17).contains(&exp) {
        // place the decimal point
        if exp < 0 {
            out.push_str("0.");
            out.push_str(&"0".repeat((-exp - 1) as usize));
            out.push_str(&digits);
        } else if digits.len() > exp as usize + 1 {
            let (int, frac) = digits.split_at(exp as usize + 1);
            out.push_str(&format!("{int}.{frac}"));
        } else {
            out.push_str(&digits);
            out.push_str(&"0".repeat(exp as usize + 1 - digits.len()));
            out.push_str(".0");
        }
    } else {
        out.push_str(&digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        out.push(if exp < 0 { '-' } else { '+' });
        out.push_str(&format!("{:02}", exp.abs()));
    }
    out
}

pub(super) fn byte_arr(bytes: &[u8]) -> Val {
    Val::Arr(Rc::new(bytes.iter().map(|b| Val::Byte(*b)).collect()))
}

/// Part `start..start + count` of a destructured tuple: one value, or a tuple of several.
pub(super) fn destructure_part(items: &[Val], start: usize, count: usize) -> Val {
    if count == 1 {
        items[start].clone()
    } else {
        Val::Tuple(Rc::new(items[start..start + count].to_vec()))
    }
}

/// An operator on integers of `bits` bits, computed exactly in `i128` and checked against
/// their range: `mk` makes the value, `None` when it is out of range.
fn int_op(
    op: BinOp,
    (a, b): (i128, i128),
    bits: i128,
    span: Span,
    mk: impl Fn(i128) -> Option<Val>,
) -> R<Val> {
    use BinOp::*;
    let fit = |v: Option<i128>| or_panic(v.filter(|v| mk(*v).is_some()), "integer overflow", span);
    if matches!(op, Div | Mod) && b == 0 {
        return panic("division by zero", span);
    }
    if matches!(op, Shl | Shr) && !(0..bits).contains(&b) {
        return panic("shift amount out of range", span);
    }
    let v = match op {
        Add => a.checked_add(b),
        Sub => a.checked_sub(b),
        Mul => a.checked_mul(b),
        Div => Some(a / b),
        Mod => Some(a % b),
        Pow if b < 0 => return panic("negative exponent", span),
        Pow => Some(match a {
            0 | 1 if b == 0 => 1,
            0 | 1 => a,
            -1 => 1 - 2 * (b % 2),
            // any other base overflows within `bits` steps
            _ => {
                let mut r: i128 = 1;
                for _ in 0..b {
                    r = fit(r.checked_mul(a))?;
                }
                r
            }
        }),
        Shl => Some(a << b),
        Shr => Some(a >> b),
        BitAnd => Some(a & b),
        BitOr => Some(a | b),
        BitXor => Some(a ^ b),
        _ => return ord(op, a, b),
    };
    or_panic(v.and_then(&mk), "integer overflow", span)
}

/// An ordering comparison.
fn ord<T: PartialOrd>(op: BinOp, a: T, b: T) -> R<Val> {
    Ok(Val::Bool(match op {
        BinOp::Lt => a < b,
        BinOp::Gt => a > b,
        BinOp::Le => a <= b,
        BinOp::Ge => a >= b,
        _ => return Err(Stop::Unknown),
    }))
}

pub(super) fn binop(op: BinOp, x: Val, y: Val, span: Span) -> R<Val> {
    use BinOp::*;
    Ok(match (op, x, y) {
        (Eq, a, b) => Val::Bool(val_eq(&a, &b)),
        (Ne, a, b) => Val::Bool(!val_eq(&a, &b)),
        (Concat, Val::Str(a), Val::Str(b)) => Val::Str(format!("{a}{b}").into()),
        (Concat, Val::Arr(a), Val::Arr(b)) => {
            let mut v = (*a).clone();
            v.extend(b.iter().cloned());
            Val::Arr(Rc::new(v))
        }
        (Concat, Val::Map(a), Val::Map(b)) => {
            let mut v = (*a).clone();
            for (k, x) in b.iter() {
                map_set(&mut v, k.clone(), x.clone());
            }
            Val::Map(Rc::new(v))
        }
        (In, a, Val::Arr(b)) => Val::Bool(b.iter().any(|x| val_eq(x, &a))),
        (In, a, Val::Map(b)) => Val::Bool(b.iter().any(|(k, _)| val_eq(k, &a))),
        (In, Val::Char(c), Val::Str(s)) => {
            Val::Bool(char::from_u32(c).is_some_and(|c| s.contains(c)))
        }
        (In, Val::Str(a), Val::Str(s)) => Val::Bool(s.contains(&*a)),
        (op, Val::Int(a), Val::Int(b)) => int_op(op, (a.into(), b.into()), 64, span, |v| {
            v.try_into().ok().map(Val::Int)
        })?,
        (op, Val::UInt(a), Val::UInt(b)) => int_op(op, (a.into(), b.into()), 64, span, |v| {
            v.try_into().ok().map(Val::UInt)
        })?,
        (op, Val::Byte(a), Val::Byte(b)) => int_op(op, (a.into(), b.into()), 8, span, |v| {
            v.try_into().ok().map(Val::Byte)
        })?,
        (op, Val::Float(a), Val::Float(b)) => match op {
            Add => Val::Float(a + b),
            Sub => Val::Float(a - b),
            Mul => Val::Float(a * b),
            Div => Val::Float(a / b),
            Pow => Val::Float(a.powf(b)),
            _ => ord(op, a, b)?,
        },
        (op, Val::Char(a), Val::Char(b)) => ord(op, a, b)?,
        _ => return Err(Stop::Unknown),
    })
}

/// Number of nodes in a value.
pub(super) fn val_size(v: &Val) -> usize {
    1 + match v {
        Val::Arr(xs) | Val::Tuple(xs) | Val::Struct(xs) | Val::Variant(_, xs) => {
            xs.iter().map(val_size).sum()
        }
        Val::Map(m) => m.iter().map(|(k, v)| val_size(k) + val_size(v)).sum(),
        Val::Some(x) | Val::Ok(x) => val_size(x),
        _ => 0,
    }
}

/// Whether a value's literal costs no allocation, so copying it into each use is free.
pub(super) fn cheap(v: &Val) -> bool {
    match v {
        Val::Arr(_) | Val::Map(_) | Val::Variant(..) | Val::Fn(..) => false,
        Val::Tuple(xs) | Val::Struct(xs) => xs.iter().all(cheap),
        Val::Some(x) | Val::Ok(x) => cheap(x),
        _ => true,
    }
}
