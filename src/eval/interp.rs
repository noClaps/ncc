//! TIR interpreter: statements, expressions, casts and runtime-matching string formatting.

use std::rc::Rc;

use crate::ast::{BinOp, UnOp};
use crate::diag::Span;
use crate::opt::util as opt_util;
use crate::tir::*;
use crate::types::*;

use super::env::Env;
use super::val::*;
use super::{Evaluator, MAX_DEPTH};

/// The value of an `expr_flow` result, returning any control transfer it carries: as the
/// statement's `Flow`, or (with `expr`) as the enclosing expression's.
macro_rules! value {
    ($r:expr) => {
        match $r? {
            Ok(v) => v,
            Err(f) => return Ok(f),
        }
    };
    (expr $r:expr) => {
        match $r? {
            Ok(v) => v,
            Err(f) => return Ok(Err(f)),
        }
    };
}

impl Evaluator<'_> {
    fn call_fn(&mut self, f: FuncId, args: Vec<Val>, caps: &[Val]) -> R<Flow> {
        if !self.pure[f] || self.depth >= MAX_DEPTH {
            return Err(Stop::Unknown);
        }
        let func = &self.p.funcs[f];
        let mut env = Env::new(func.locals.len());
        for (i, a) in func.params.iter().zip(args) {
            env.locals[*i] = Some(a);
        }
        for (li, l) in func.locals.iter().enumerate() {
            if let LocalKind::CapVal(c) = l.kind {
                env.locals[li] = caps.get(c).cloned();
            }
        }
        if let Some(sl) = func.self_local {
            env.locals[sl] = Some(Val::Fn(f, Rc::new(caps.to_vec())));
        }
        self.depth += 1;
        let r = self.block(&func.body, &mut env);
        self.depth -= 1;
        let flow = r?;
        Ok(match flow {
            Flow::Normal => Flow::Return(Val::Void),
            other => other,
        })
    }

    /// Call a function, producing its result value (wrapping error unions).
    fn invoke(&mut self, f: FuncId, args: Vec<Val>, caps: &[Val]) -> R<Val> {
        let ret = self.p.funcs[f].ret;
        let throws = matches!(self.p.types.kind(ret), TyKind::ErrU(_));
        match self.call_fn(f, args, caps)? {
            Flow::Return(v) => Ok(if throws { Val::Ok(Box::new(v)) } else { v }),
            Flow::Throw(e) if throws => Ok(Val::Err(e)),
            _ => Err(Stop::Unknown),
        }
    }

    fn block(&mut self, b: &Block, env: &mut Env) -> R<Flow> {
        for s in &b.stmts {
            match self.stmt(s, env)? {
                Flow::Normal => {}
                f => return Ok(f),
            }
        }
        Ok(Flow::Normal)
    }

    pub(super) fn stmt(&mut self, s: &Stmt, env: &mut Env) -> R<Flow> {
        self.tick()?;
        match &s.kind {
            SK::Let(v, e) => {
                let x = value!(self.expr_flow(e, env));
                env.declare(*v, x)?;
                Ok(Flow::Normal)
            }
            SK::Destructure(ts, e) => {
                let Val::Tuple(items) = value!(self.expr_flow(e, env)) else {
                    return Err(Stop::Unknown);
                };
                for (v, start, count) in ts {
                    env.declare(*v, destructure_part(&items, *start, *count))?;
                }
                Ok(Flow::Normal)
            }
            SK::Assign(p, e) => {
                let x = value!(self.expr_flow(e, env));
                self.assign(p, x, env)?;
                Ok(Flow::Normal)
            }
            SK::Expr(e) => {
                value!(self.expr_flow(e, env));
                Ok(Flow::Normal)
            }
            SK::Return(Some(e)) => Ok(Flow::Return(value!(self.expr_flow(e, env)))),
            SK::Return(None) => Ok(Flow::Return(Val::Void)),
            SK::Throw(e) => match value!(self.expr_flow(e, env)) {
                Val::Str(s) => Ok(Flow::Throw(s)),
                _ => Err(Stop::Unknown),
            },
            SK::Break(id, Some(e)) => Ok(Flow::Break(*id, Some(value!(self.expr_flow(e, env))))),
            SK::Break(id, None) => Ok(Flow::Break(*id, None)),
            SK::Continue(id) => Ok(Flow::Continue(*id)),
            SK::While { id, cond, body } => loop {
                self.tick()?;
                let Val::Bool(c) = value!(self.expr_flow(cond, env)) else {
                    return Err(Stop::Unknown);
                };
                if !c {
                    return Ok(Flow::Normal);
                }
                if let Some(f) = self.loop_body(*id, body, env)? {
                    return Ok(f);
                }
            },
            SK::For {
                id,
                var,
                kind,
                iter,
                body,
            } => {
                let it = value!(self.expr_flow(iter, env));
                let keys: Vec<Val> = match (kind, &it) {
                    (ForKind::Keys, Val::Map(m)) => m.iter().map(|(k, _)| k.clone()).collect(),
                    (ForKind::Index, _) => (0..seq_len(&it)? as u64).map(Val::UInt).collect(),
                    _ => return Err(Stop::Unknown),
                };
                for k in keys {
                    self.tick()?;
                    env.set(*var, k);
                    if let Some(f) = self.loop_body(*id, body, env)? {
                        return Ok(f);
                    }
                }
                Ok(Flow::Normal)
            }
            SK::Lock { .. } | SK::Assert(_) => Err(Stop::Unknown),
            SK::Block(b) => self.block(b, env),
        }
    }

    /// Run one iteration of loop `id`; `Some` is how the loop statement completes.
    fn loop_body(&mut self, id: JumpId, body: &Block, env: &mut Env) -> R<Option<Flow>> {
        Ok(match self.block(body, env)? {
            Flow::Normal => None,
            Flow::Break(j, None) if j == id => Some(Flow::Normal),
            Flow::Continue(j) if j == id => None,
            f => Some(f),
        })
    }

    fn assign(&mut self, p: &Place, v: Val, env: &mut Env) -> R<()> {
        // compute index values first (immutable borrow of env), then mutate
        let mut path = Vec::new();
        let root = self.place_path(p, env, &mut path)?;
        if path.is_empty() {
            // a whole-variable store does not need the old value
            return env.declare(Some(root), v);
        }
        set_path(env.slot(root)?, &path, v)
    }

    fn place_path(&mut self, p: &Place, env: &mut Env, path: &mut Vec<PathStep>) -> R<VarRef> {
        match p {
            Place::Var(v) => Ok(*v),
            Place::Field(b, i) | Place::TupleIndex(b, i) => {
                let r = self.place_path(b, env, path)?;
                path.push(PathStep::Elem(*i));
                Ok(r)
            }
            Place::Index(b, idx, _) => {
                let r = self.place_path(b, env, path)?;
                // `$` refers to the current base value
                let base = read_path(r, path, env)?;
                env.dollar.push(base);
                let i = self.expr(idx, env, false);
                env.dollar.pop();
                path.push(PathStep::Index(i?, idx.span));
                Ok(r)
            }
        }
    }

    /// Evaluate an expression; `Err(flow)` carries a control transfer (return/throw/break).
    fn expr_flow(&mut self, e: &Expr, env: &mut Env) -> R<Result<Val, Flow>> {
        match &e.kind {
            EK::If(i) => self.if_expr(i, env),
            EK::Catch(x, local, b, id) => match value!(expr self.expr_flow(x, env)) {
                Val::Ok(v) => Ok(Ok(*v)),
                Val::Err(msg) => {
                    if let Some(l) = local {
                        env.set(*l, Val::Str(msg));
                    }
                    self.block_value(b, *id, env)
                }
                _ => Err(Stop::Unknown),
            },
            EK::Else(o, fb) => match value!(expr self.expr_flow(o, env)) {
                Val::Some(v) => Ok(Ok(*v)),
                Val::None => match fb {
                    Fallback::Expr(x) => self.expr_flow(x, env),
                    Fallback::Block(b, id) => self.block_value(b, *id, env),
                },
                _ => Err(Stop::Unknown),
            },
            EK::Try(x) => match value!(expr self.expr_flow(x, env)) {
                Val::Ok(v) => Ok(Ok(*v)),
                Val::Err(m) => Ok(Err(Flow::Throw(m))),
                _ => Err(Stop::Unknown),
            },
            _ => {
                // expressions containing control flow in sub-expressions
                if opt_util::may_jump(e) {
                    return Err(Stop::Unknown);
                }
                self.expr(e, env, false).map(Ok)
            }
        }
    }

    fn if_expr(&mut self, i: &If, env: &mut Env) -> R<Result<Val, Flow>> {
        let scrut = match &i.scrutinee {
            Some(s) => Some(value!(expr self.expr_flow(s, env))),
            None => None,
        };
        for arm in &i.arms {
            for p in &arm.patterns {
                let ok = match (&scrut, p) {
                    (_, Pat::Cond(c)) => match self.expr(c, env, false)? {
                        Val::Bool(b) => b,
                        _ => return Err(Stop::Unknown),
                    },
                    (Some(s), p) => self.pat_match(p, s, env)?,
                    (None, Pat::Wild) => true,
                    _ => return Err(Stop::Unknown),
                };
                if ok {
                    return self.block_value(&arm.body, i.id, env);
                }
            }
        }
        Err(Stop::Unknown)
    }

    /// Run a block producing a value with `break <value>` to `id` (void when it completes).
    fn block_value(&mut self, b: &Block, id: JumpId, env: &mut Env) -> R<Result<Val, Flow>> {
        Ok(match self.block(b, env)? {
            Flow::Break(j, v) if j == id => Ok(v.unwrap_or(Val::Void)),
            Flow::Normal => Ok(Val::Void),
            f => Err(f),
        })
    }

    fn pat_match(&mut self, p: &Pat, v: &Val, env: &mut Env) -> R<bool> {
        Ok(match (p, v) {
            (Pat::Wild, _) => true,
            (Pat::Bind(l), v) => {
                env.set(*l, v.clone());
                true
            }
            (Pat::Value(e), v) => {
                let x = self.expr(e, env, false)?;
                val_eq(&x, v)
            }
            (Pat::Tuple(ps), Val::Tuple(xs)) | (Pat::Struct(ps), Val::Struct(xs)) => {
                self.pats_match(ps, xs, env)?
            }
            (Pat::Array(ps), Val::Arr(xs)) => {
                ps.len() == xs.len() && self.pats_match(ps, xs, env)?
            }
            (Pat::Variant(i, ps), Val::Variant(j, xs)) => i == j && self.pats_match(ps, xs, env)?,
            _ => return Err(Stop::Unknown),
        })
    }

    fn pats_match(&mut self, ps: &[Pat], xs: &[Val], env: &mut Env) -> R<bool> {
        for (p, x) in ps.iter().zip(xs) {
            if !self.pat_match(p, x, env)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Evaluate a value expression. With `const_only`, variables are not available.
    pub(super) fn expr(&mut self, e: &Expr, env: &mut Env, const_only: bool) -> R<Val> {
        self.tick()?;
        let span = e.span;
        Ok(match &e.kind {
            EK::Lit(l) => lit_to_val(l),
            EK::None => Val::None,
            EK::Var(VarRef::Local(_)) | EK::If(_) | EK::Else(..) | EK::Catch(..) | EK::Try(_)
                if const_only =>
            {
                return Err(Stop::Unknown);
            }
            EK::Var(VarRef::Local(l)) => env.get(*l)?,
            EK::Var(VarRef::Global(g)) => match env.globals.get(g) {
                Some(v) if !const_only => v.clone(),
                _ => self.gconst.get(g).cloned().ok_or(Stop::Unknown)?,
            },
            EK::FnRef(f) => Val::Fn(*f, Rc::new(vec![])),
            EK::Closure(f) => {
                let func = &self.p.funcs[*f];
                if func.captures.iter().any(|c| c.by_ref)
                    || (const_only && !func.captures.is_empty())
                {
                    return Err(Stop::Unknown);
                }
                let caps = func.captures.iter().map(|c| env.get(c.outer));
                Val::Fn(*f, Rc::new(caps.collect::<R<_>>()?))
            }
            EK::Unary(op, a) => {
                let v = self.expr(a, env, const_only)?;
                match (op, v) {
                    (UnOp::Neg, Val::Int(i)) => {
                        Val::Int(or_panic(i.checked_neg(), "integer overflow", span)?)
                    }
                    (UnOp::Neg, Val::Float(f)) => Val::Float(-f),
                    (UnOp::Not, Val::Bool(b)) => Val::Bool(!b),
                    (UnOp::BitNot, Val::Int(i)) => Val::Int(!i),
                    (UnOp::BitNot, Val::UInt(i)) => Val::UInt(!i),
                    (UnOp::BitNot, Val::Byte(i)) => Val::Byte(!i),
                    _ => return Err(Stop::Unknown),
                }
            }
            EK::Binary(BinOp::And, a, b) => match self.expr(a, env, const_only)? {
                Val::Bool(false) => Val::Bool(false),
                Val::Bool(true) => self.expr(b, env, const_only)?,
                _ => return Err(Stop::Unknown),
            },
            EK::Binary(BinOp::Or, a, b) => match self.expr(a, env, const_only)? {
                Val::Bool(true) => Val::Bool(true),
                Val::Bool(false) => self.expr(b, env, const_only)?,
                _ => return Err(Stop::Unknown),
            },
            EK::Binary(op, a, b) => {
                let x = self.expr(a, env, const_only)?;
                let y = self.expr(b, env, const_only)?;
                binop(*op, x, y, span)?
            }
            EK::Call(c, args) => self.eval_call(c, args, env, const_only)?,
            EK::Cast(x) => {
                let v = self.expr(x, env, const_only)?;
                self.cast(v, x.ty, e.ty, span)?
            }
            EK::ToStr(x) => {
                let v = self.expr(x, env, const_only)?;
                Val::Str(self.to_str(&v, x.ty)?.into())
            }
            EK::Format(parts) => {
                let mut s = String::new();
                for p in parts {
                    match self.expr(p, env, const_only)? {
                        Val::Str(x) => s.push_str(&x),
                        _ => return Err(Stop::Unknown),
                    }
                }
                Val::Str(s.into())
            }
            EK::Field(b, i) | EK::TupleIndex(b, i) => match self.expr(b, env, const_only)? {
                Val::Struct(xs) | Val::Tuple(xs) => xs[*i].clone(),
                _ => return Err(Stop::Unknown),
            },
            EK::Index(b, idx) => self.eval_index(b, idx, span, env, const_only)?,
            EK::Slice(b, lo, hi) => self.eval_slice(b, lo, hi, span, env, const_only)?,
            EK::Dollar => {
                let len = seq_len(env.dollar.last().ok_or(Stop::Unknown)?)?;
                if len == 0 {
                    return panic("`$` used on an empty sequence", span);
                }
                Val::UInt(len as u64 - 1)
            }
            EK::Len(b) => match self.expr(b, env, const_only)? {
                Val::Map(m) => Val::UInt(m.len() as u64),
                v => Val::UInt(seq_len(&v)? as u64),
            },
            EK::Tuple(xs) => Val::Tuple(Rc::new(self.exprs(xs, env, const_only)?)),
            EK::Struct(xs) => Val::Struct(Rc::new(self.exprs(xs, env, const_only)?)),
            EK::Array(xs) => Val::Arr(Rc::new(self.exprs(xs, env, const_only)?)),
            EK::Map(es) => {
                let mut m: Vec<(Val, Val)> = Vec::new();
                for (k, v) in es {
                    let k = self.expr(k, env, const_only)?;
                    let v = self.expr(v, env, const_only)?;
                    map_set(&mut m, k, v);
                }
                Val::Map(Rc::new(m))
            }
            EK::Variant(i, xs) => Val::Variant(*i, Rc::new(self.exprs(xs, env, const_only)?)),
            EK::Some(x) => Val::Some(Box::new(self.expr(x, env, const_only)?)),
            EK::Retype(x) | EK::Unchecked(x) => self.expr(x, env, const_only)?,
            // only release optimisations after the last evaluation create bindings
            EK::Bind(..) => return Err(Stop::Unknown),
            EK::If(_) | EK::Else(..) | EK::Catch(..) | EK::Try(_) => {
                self.expr_flow(e, env)?.map_err(|_| Stop::Unknown)?
            }
            EK::Print(..) | EK::Async(..) | EK::Await(_) | EK::Args | EK::Env => {
                return Err(Stop::Unknown);
            }
            EK::Target => match &self.p.target {
                Some((os, cpu)) => Val::Tuple(Rc::new(vec![
                    Val::Str(os.as_str().into()),
                    Val::Str(cpu.as_str().into()),
                ])),
                None => return Err(Stop::Unknown),
            },
            EK::Embed(bytes, _) => byte_arr(bytes),
        })
    }

    fn eval_call(&mut self, c: &Callee, args: &[Expr], env: &mut Env, const_only: bool) -> R<Val> {
        if const_only && !args.iter().all(|a| self.const_tree(a)) {
            return Err(Stop::Unknown);
        }
        let vs = self.exprs(args, env, const_only)?;
        match c {
            Callee::Direct(f) => self.invoke(*f, vs, &[]),
            Callee::Value(fe) => match self.expr(fe, env, const_only)? {
                Val::Fn(f, caps) => self.invoke(f, vs, &caps),
                _ => Err(Stop::Unknown),
            },
            Callee::Extern(_) => Err(Stop::Unknown),
        }
    }

    fn eval_index(
        &mut self,
        b: &Expr,
        idx: &Expr,
        span: Span,
        env: &mut Env,
        const_only: bool,
    ) -> R<Val> {
        let base = self.expr(b, env, const_only)?;
        env.dollar.push(base.clone());
        let i = self.expr(idx, env, const_only);
        env.dollar.pop();
        let i = i?;
        Ok(match base {
            Val::Map(m) => {
                let found = m.iter().find(|(k, _)| val_eq(k, &i));
                or_panic(found, "key not found in map", span)?.1.clone()
            }
            Val::Arr(a) => {
                let found = a.get(idx_checked(&i, idx.span)? as usize);
                or_panic(found, "index out of bounds", span)?.clone()
            }
            Val::Str(s) => {
                let found = s.chars().nth(idx_checked(&i, idx.span)? as usize);
                Val::Char(or_panic(found, "string index out of bounds", span)? as u32)
            }
            _ => return Err(Stop::Unknown),
        })
    }

    fn eval_slice(
        &mut self,
        b: &Expr,
        lo: &Expr,
        hi: &Expr,
        span: Span,
        env: &mut Env,
        const_only: bool,
    ) -> R<Val> {
        let base = self.expr(b, env, const_only)?;
        env.dollar.push(base.clone());
        let l = self.expr(lo, env, const_only);
        let h = self.expr(hi, env, const_only);
        env.dollar.pop();
        let l = idx_checked(&l?, lo.span)? as usize;
        let len = seq_len(&base)?;
        // inclusive bounds: `l <= h < len`
        let h = idx_checked(&h?, hi.span)? as usize;
        if l > h || h >= len {
            return panic("slice out of bounds", span);
        }
        let end = h + 1;
        Ok(match base {
            Val::Arr(a) => Val::Arr(Rc::new(a[l..end].to_vec())),
            Val::Str(s) => Val::Str(s.chars().skip(l).take(end - l).collect::<String>().into()),
            _ => unreachable!(),
        })
    }

    fn exprs(&mut self, xs: &[Expr], env: &mut Env, const_only: bool) -> R<Vec<Val>> {
        xs.iter().map(|x| self.expr(x, env, const_only)).collect()
    }

    fn cast(&self, v: Val, from: TyId, to: TyId, span: Span) -> R<Val> {
        let t = &self.p.types;
        let to_base = t.base(to);
        if to_base == STR {
            return Ok(Val::Str(self.to_str(&v, from)?.into()));
        }
        Ok(match (v, t.kind(to_base)) {
            (Val::Bool(b), TyKind::Int) => Val::Int(b as i64),
            (Val::Bool(b), TyKind::UInt) => Val::UInt(b as u64),
            (Val::Byte(b), TyKind::Char) => Val::Char(b as u32),
            (Val::Byte(b), TyKind::Int) => Val::Int(b as i64),
            (Val::Byte(b), TyKind::UInt) => Val::UInt(b as u64),
            (Val::Int(i), TyKind::UInt) => {
                if i < 0 {
                    return panic("negative value cannot be converted to uint", span);
                }
                Val::UInt(i as u64)
            }
            (Val::Int(i), TyKind::Float) => Val::Float(i as f64),
            (Val::UInt(u), TyKind::Int) => {
                if u > i64::MAX as u64 {
                    return panic("value out of range for int", span);
                }
                Val::Int(u as i64)
            }
            (Val::UInt(u), TyKind::Float) => Val::Float(u as f64),
            (Val::Float(f), TyKind::Int) => {
                if !(f > -9223372036854775809.0 && f < 9223372036854775808.0) {
                    return panic("float value out of range for int", span);
                }
                Val::Int(f as i64)
            }
            (Val::Float(f), TyKind::UInt) => {
                if !(f > -1.0 && f < 18446744073709551616.0) {
                    return panic("float value out of range for uint", span);
                }
                Val::UInt(f as u64)
            }
            (Val::Char(c), TyKind::Array(_)) => byte_arr(
                char::from_u32(c)
                    .ok_or(Stop::Unknown)?
                    .to_string()
                    .as_bytes(),
            ),
            (Val::Int(i), TyKind::Array(_)) => byte_arr(&i.to_le_bytes()),
            (Val::UInt(i), TyKind::Array(_)) => byte_arr(&i.to_le_bytes()),
            (Val::Float(f), TyKind::Array(_)) => byte_arr(&f.to_bits().to_le_bytes()),
            (Val::Str(s), TyKind::Array(e)) if *e == CHAR => {
                Val::Arr(Rc::new(s.chars().map(|c| Val::Char(c as u32)).collect()))
            }
            (Val::Str(s), TyKind::Array(_)) => byte_arr(s.as_bytes()),
            (v, _) => v,
        })
    }

    /// String conversion matching the C runtime exactly.
    fn to_str(&self, v: &Val, ty: TyId) -> R<String> {
        let mut s = String::new();
        self.str_into(&mut s, v, ty)?;
        Ok(s)
    }

    fn str_into(&self, s: &mut String, v: &Val, ty: TyId) -> R<()> {
        let t = &self.p.types;
        let ty = t.base(ty);
        match (v, t.kind(ty)) {
            (Val::Void, _) => {}
            (Val::Bool(b), _) => s.push_str(if *b { "true" } else { "false" }),
            (Val::Byte(b), _) => s.push_str(&b.to_string()),
            (Val::Int(i), _) => s.push_str(&i.to_string()),
            (Val::UInt(u), _) => s.push_str(&u.to_string()),
            (Val::Float(f), _) => s.push_str(&fmt_float(*f)),
            (Val::Char(c), _) => s.push(char::from_u32(*c).unwrap_or('\u{FFFD}')),
            (Val::Str(x), _) => s.push_str(x),
            (Val::Arr(xs), TyKind::Array(e) | TyKind::Fixed(e, _)) => {
                s.push('[');
                self.items_into(s, xs, |_| (None, *e))?;
                s.push(']');
            }
            (Val::Arr(xs), TyKind::Str) => {
                for x in xs.iter() {
                    self.str_into(s, x, CHAR)?;
                }
            }
            // map iteration order differs from the runtime's hash order: not foldable
            (Val::Map(_), _) => return Err(Stop::Unknown),
            (Val::Tuple(xs), TyKind::Tuple(ts)) => {
                s.push('(');
                self.items_into(s, xs, |i| (None, ts[i]))?;
                s.push(')');
            }
            (Val::Struct(xs), TyKind::Struct(si)) => {
                let def = &t.structs[*si as usize];
                s.push_str(&def.name);
                s.push('{');
                self.items_into(s, xs, |i| (Some(&def.fields[i].0), def.fields[i].1))?;
                s.push('}');
            }
            (Val::Variant(vi, xs), TyKind::Enum(ei)) => {
                let (name, tys) = &t.enums[*ei as usize].variants[*vi];
                s.push_str(&t.enums[*ei as usize].name);
                s.push('.');
                s.push_str(name);
                if !xs.is_empty() {
                    s.push('(');
                    self.items_into(s, xs, |i| (None, tys[i]))?;
                    s.push(')');
                }
            }
            (Val::None, _) => s.push_str("none"),
            (Val::Some(x), TyKind::Opt(i)) | (Val::Ok(x), TyKind::ErrU(i)) => {
                self.str_into(s, x, *i)?
            }
            (Val::Err(m), _) => {
                s.push_str("error: ");
                s.push_str(m);
            }
            _ => return Err(Stop::Unknown),
        }
        Ok(())
    }

    /// Comma-separated values, each with its type and an optional field name (`.name = `).
    fn items_into<'a>(
        &self,
        s: &mut String,
        xs: &[Val],
        item: impl Fn(usize) -> (Option<&'a String>, TyId),
    ) -> R<()> {
        for (i, x) in xs.iter().enumerate() {
            if i > 0 {
                s.push_str(", ");
            }
            let (field, ty) = item(i);
            if let Some(f) = field {
                s.push_str(&format!(".{f} = "));
            }
            self.str_into(s, x, ty)?;
        }
        Ok(())
    }
}
