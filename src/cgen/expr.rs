//! Expression lowering, indexing, slicing, maps, closures, calls and async tasks.

use std::fmt::Write;

use crate::ast::UnOp;
use crate::diag::Span;
use crate::opt::util::Writes;
use crate::tir::*;
use crate::types::*;

use super::fmt::lit_text;
use super::ops::typed_int;
use super::types::{c_escape_bytes, c_escape_str, field_name};
use super::{CGen, CVal};

impl CGen<'_> {
    fn lit_str(&mut self, s: &str) -> String {
        if let Some(n) = self.strs.get(s) {
            return n.clone();
        }
        let n = format!("ls{}", self.strs.len());
        let clen = s.chars().count();
        wl!(
            self.str_defs,
            "static nc_str {n} = {{-1, {}, {clen}, \"{}\", 0}};",
            s.len(),
            c_escape_bytes(s.as_bytes())
        );
        self.strs.insert(s.to_string(), n.clone());
        n
    }

    fn zero(&mut self, ty: TyId) -> String {
        let c = self.ct(ty);
        format!("({c}){{0}}")
    }

    pub(super) fn expr(&mut self, e: &Expr) -> CVal {
        let ty = e.ty;
        match &e.kind {
            EK::Lit(l) => CVal::b(match l {
                Lit::Bool(b) => b.to_string(),
                Lit::Byte(b) => format!("(uint8_t){b}"),
                // small literals are written bare: C converts them to the 64-bit type they
                // meet, except as operands of an inline operator (see `typed_int`)
                Lit::Int(i) if i32::try_from(*i).is_ok() => i.to_string(),
                Lit::Int(i) if *i == i64::MIN => "INT64_MIN".into(),
                Lit::Int(i) => format!("INT64_C({i})"),
                Lit::UInt(u) if *u <= i32::MAX as u64 => u.to_string(),
                Lit::UInt(u) => format!("UINT64_C({u})"),
                Lit::Float(f) => c_float(*f),
                Lit::Char(c) => format!("(uint32_t){c}"),
                Lit::Str(s) => format!("(&{})", self.lit_str(s)),
            }),
            EK::None if self.p.types.opt_boxed(ty) => CVal::b("(nc_cell *)NULL"),
            EK::None => CVal::b(self.zero(ty)),
            EK::Var(v) => CVal::b(self.var_access(*v)),
            EK::FnRef(f) => CVal::b(format!("(nc_fn){{(void *){}, NULL}}", self.fname(*f))),
            EK::Closure(f) => self.closure(*f),
            EK::Unary(op, a) => {
                let mut v = self.expr(a);
                v.code = typed_int(v.code, a.ty, &self.p.types);
                let loc = self.loc(e.span);
                let b = self.p.types.base(ty);
                // a negated literal stays an expression (see `is_plain_value`)
                if (*op, b) == (UnOp::Neg, INT) && self.release && !matches!(a.kind, EK::Lit(_)) {
                    let x = self.decl("int64_t", "x", &v.code);
                    self.line(format!(
                        "if ({x} == INT64_MIN) nc_panic(\"integer overflow\", {loc});"
                    ));
                    return CVal::b(format!("(-{x})"));
                }
                CVal::b(match (op, b) {
                    (UnOp::Neg, INT) => format!("nc_neg_i64({}, {loc})", v.code),
                    (UnOp::Neg, _) => format!("(-{})", v.code),
                    (UnOp::Not, _) => format!("(!{})", v.code),
                    (UnOp::BitNot, BYTE) => format!("((uint8_t)~{})", v.code),
                    (UnOp::BitNot, _) => format!("(~{})", v.code),
                })
            }
            EK::Binary(op, a, b) => self.binary(*op, a, b, ty, e.span),
            EK::Call(c, args) => self.call(c, args, ty),
            EK::Print(to, nl, args) if args.iter().all(|a| lit_text(a).is_some()) => {
                self.gen_print_lit(*to, *nl, args)
            }
            EK::Print(to, nl, args) if self.release && self.print_direct(*to, *nl, args) => {
                CVal::b("")
            }
            EK::Print(to, nl, args) => {
                let sb = self.new_sb(args);
                self.line(format!(
                    "nc_sb_write(&{sb}, {}, {});",
                    *to == PrintTo::Stderr,
                    nl
                ));
                CVal::b("")
            }
            EK::Cast(x) => self.cast(x, ty, e.span),
            EK::ToStr(x) => {
                let v = self.expr(x);
                self.str_of(x.ty, &v.code)
            }
            EK::Format(parts) => {
                let sb = self.new_sb(parts);
                self.temp(STR, &format!("nc_sb_finish(&{sb})"))
            }
            EK::Field(b, i) => {
                let v = self.expr(b);
                let def = self.p.types.struct_def(self.h(b.ty)).unwrap();
                CVal::b(format!("({}).{}", v.code, field_name(&def.fields[*i].0)))
            }
            EK::TupleIndex(b, i) => {
                let v = self.expr(b);
                CVal::b(format!("({}).f{i}", v.code))
            }
            EK::Index(b, idx) => self.gen_index(b, idx, ty, e.span),
            EK::Slice(b, lo, hi) => self.gen_slice(b, lo, hi, ty, e.span),
            EK::Dollar => match self.dollar.last().cloned() {
                None => CVal::b("0"),
                Some((len, loc)) if self.release => {
                    let n = self.decl("uint64_t", "dl", &format!("(uint64_t)({len})"));
                    self.line(format!(
                        "if ({n} == 0) nc_panic(\"`$` used on an empty sequence\", {loc});"
                    ));
                    CVal::b(format!("({n} - 1)"))
                }
                Some((len, loc)) => CVal::b(format!("nc_dollar({len}, {loc})")),
            },
            EK::Len(b) => {
                let v = self.expr(b);
                let len = self.len_field(b.ty);
                CVal::b(format!("((uint64_t)({})->{len})", v.code))
            }
            EK::Tuple(items) | EK::Struct(items) => {
                let mut parts = self.owned_all(items);
                let c = self.ct(ty);
                if parts.is_empty() {
                    parts.push("0".into());
                }
                self.temp(ty, &format!("({c}){{{}}}", parts.join(", ")))
            }
            EK::Array(items) => {
                let et = self.p.types.elem(ty).unwrap();
                let eh = self.h(et);
                let ec = self.ct(et);
                if items.is_empty() {
                    return self.temp(ty, &format!("nc_arr_new(&ti_{eh}, 0)"));
                }
                let parts = self.owned_all(items);
                let init = format!("({ec}[]){{{}}}", parts.join(", "));
                self.temp(ty, &format!("nc_arr_of(&ti_{eh}, {}, {init})", parts.len()))
            }
            EK::Map(entries) => self.gen_map(entries, ty),
            EK::Variant(idx, payload) => {
                if !self.p.types.enum_has_payload(self.p.types.base(ty)) {
                    return CVal::b(format!("UINT32_C({idx})"));
                }
                let parts = self.owned_all(payload);
                self.tg.need(ty);
                let name = self.tg.mangle(ty);
                let mut init = format!(".tag = {idx}");
                for (k, p) in parts.iter().enumerate() {
                    w!(init, ", .u.v{idx}.p{k} = {p}");
                }
                self.temp(
                    ty,
                    &format!("nc_obj(&(nc_{name}){{{init}}}, sizeof(nc_{name}))"),
                )
            }
            EK::Some(x) => {
                if x.ty == NEVER {
                    self.expr(x);
                    return CVal::b(self.zero(ty));
                }
                let v = self.expr(x);
                let o = self.own(v, x.ty);
                if self.p.types.opt_boxed(self.p.types.base(ty)) {
                    let ih = self.h(x.ty);
                    let ic = self.ct(x.ty);
                    let c = self.temp(ty, &format!("nc_cell_new(&ti_{ih})"));
                    self.line(format!("*({ic} *){}->val = {o};", c.code));
                    c
                } else {
                    let c = self.ct(ty);
                    self.owned(ty, format!("({c}){{true, {o}}}"))
                }
            }
            EK::Retype(x) => self.expr(x),
            EK::Unchecked(x) => self.unchecked(x),
            EK::Bind(l, x) => {
                let v = self.expr(x);
                let c = self.ct(self.local(*l).ty);
                let n = self.lname(*l);
                self.line(format!("{c} {n} = {};", v.code));
                CVal::b(n)
            }
            EK::If(i) => self.if_expr(i, ty),
            EK::Else(o, fb) => self.else_expr(o, fb, ty),
            EK::Catch(x, local, b, id) => self.catch_expr(x, *local, b, *id, ty),
            EK::Try(x) => {
                let v = self.expr(x);
                let rv = self.bind(x.ty, &v);
                self.line(format!("if ({rv}.err) {{"));
                self.return_err(&format!("nc_str_rt({rv}.err)"));
                self.line("}");
                if ty == VOID {
                    return CVal::b("(nc_void)0");
                }
                CVal::b(format!("{rv}.val"))
            }
            EK::Async(c, args) => self.async_call(c, args, ty),
            EK::Args | EK::Env => {
                self.tg.need(STR);
                let f = if matches!(e.kind, EK::Args) {
                    "args"
                } else {
                    "environ"
                };
                self.temp(ty, &format!("nc_{f}(&ti_{STR})"))
            }
            EK::Target => {
                let (os, cpu) = self
                    .p
                    .target
                    .clone()
                    .expect("target is detected before code generation");
                let (os, cpu) = (self.lit_str(&os), self.lit_str(&cpu));
                let c = self.ct(ty);
                CVal::b(format!("(({c}){{&{os}, &{cpu}}})"))
            }
            EK::Embed(bytes, path) => self.gen_embed(bytes, path),
            EK::Await(x) => {
                let v = self.expr(x);
                let c = self.ct(ty);
                let r = format!("(*({c} *)nc_fut_await({}))", v.code);
                if ty == VOID {
                    self.line(format!("(void){r};"));
                    return CVal::b("(nc_void)0");
                }
                let o = self.own(CVal::b(r), ty);
                self.owned(ty, o)
            }
        }
    }

    fn gen_print_lit(&mut self, to: PrintTo, nl: bool, args: &[Expr]) -> CVal {
        // everything is known at compile time: write the finished text directly
        let mut text: String = args.iter().map(|a| lit_text(a).unwrap()).collect();
        if nl {
            text.push('\n');
        }
        if !text.is_empty() {
            let lit = c_escape_bytes(text.as_bytes());
            if to == PrintTo::Stderr {
                self.line("fflush(stdout);");
                self.line(format!("fwrite(\"{lit}\", 1, {}, stderr);", text.len()));
            } else if text.ends_with('\n') && !text.contains('\0') {
                // `puts` appends the newline itself
                let body = c_escape_bytes(&text.as_bytes()[..text.len() - 1]);
                self.line(format!("puts(\"{body}\");"));
            } else {
                self.line(format!("fwrite(\"{lit}\", 1, {}, stdout);", text.len()));
            }
        }
        CVal::b("")
    }

    fn gen_index(&mut self, b: &Expr, idx: &Expr, ty: TyId, span: Span) -> CVal {
        let bv = self.expr(b);
        let bv = self.pin(b, bv, &Writes::of_expr(idx));
        let bn = self.bind(b.ty, &bv);
        let ec = self.ct(ty);
        let loc = self.loc(span);
        CVal::b(match *self.p.types.kind(self.p.types.base(b.ty)) {
            TyKind::Map(k, _) => {
                let kv = self.expr(idx);
                let c = self.tg.ct(k);
                let kn = self.decl(&c, "k", &kv.code);
                format!("(*({ec} *)nc_map_get({bn}, &{kn}, {loc}))")
            }
            TyKind::Str if self.release => {
                let i = self.dollar_index(format!("{bn}->clen"), idx);
                let len = format!("{bn}->clen");
                let i = self.bounds_check(&i, &len, &loc, "string index");
                // ASCII strings index their bytes directly
                format!(
                    "({bn}->blen == {bn}->clen ? (uint32_t)(unsigned char){bn}->data[{i}] : nc_str_at_u({bn}, {i}))"
                )
            }
            TyKind::Str => {
                let i = self.dollar_index(format!("{bn}->clen"), idx);
                format!("nc_str_at({bn}, {i}, {loc})")
            }
            _ if self.release => {
                let i = self.dollar_index(format!("{bn}->len"), idx);
                let len = format!("{bn}->len");
                let i = self.bounds_check(&i, &len, &loc, "index");
                format!("((({ec} *){bn}->data)[{i}])")
            }
            _ => {
                let i = self.dollar_index(format!("{bn}->len"), idx);
                format!("(*({ec} *)nc_arr_at({bn}, {i}, {loc}))")
            }
        })
    }

    fn gen_slice(&mut self, b: &Expr, lo: &Expr, hi: &Expr, ty: TyId, span: Span) -> CVal {
        let bv = self.expr(b);
        let mut w = Writes::of_expr(lo);
        w.add_expr(hi);
        let bv = self.pin(b, bv, &w);
        let bn = self.bind(b.ty, &bv);
        let len = self.len_field(b.ty);
        let loc = self.loc(span);
        self.dollar.push((format!("{bn}->{len}"), loc.clone()));
        let l = self.index_value(lo);
        let h = self.index_value(hi);
        self.dollar.pop();
        let f = if self.h(b.ty) == STR {
            "nc_str"
        } else {
            "nc_arr"
        };
        if self.release {
            let l = self.simple_u64(&l, "lo");
            let h = self.simple_u64(&h, "hi");
            self.line(format!(
                "if ({l} > {h} || {h} >= (uint64_t){bn}->{len}) nc_panic(\"slice out of bounds\", {loc});"
            ));
            return self.temp(ty, &format!("{f}_slice_u({bn}, {l}, {h})"));
        }
        self.temp(ty, &format!("{f}_slice({bn}, {l}, {h}, {loc})"))
    }

    fn gen_map(&mut self, entries: &[(Expr, Expr)], ty: TyId) -> CVal {
        let TyKind::Map(k, v) = *self.p.types.kind(self.h(ty)) else {
            unreachable!()
        };
        let (kh, vh) = (self.h(k), self.h(v));
        let (kc, vc) = (self.ct(k), self.ct(v));
        let m = self.temp(
            ty,
            &format!("nc_map_new(&ti_{kh}, &ti_{vh}, {})", entries.len()),
        );
        for (ke, ve) in entries {
            let [kv, vv] = <[CVal; 2]>::try_from(self.operands(&[ke, ve]))
                .ok()
                .unwrap();
            let vo = self.own(vv, v);
            self.line(format!(
                "{{ {kc} k_ = {}; {vc} v_ = {vo}; nc_map_set(&{}, &k_, &v_); }}",
                kv.code, m.code
            ));
        }
        m
    }

    fn gen_embed(&mut self, bytes: &[u8], path: &std::path::Path) -> CVal {
        // an immortal array over the file's bytes, embedded with C23 `#embed`
        self.tg.need(BYTE);
        let n = self.embeds;
        self.embeds += 1;
        let len = bytes.len();
        if len == 0 {
            wl!(
                self.str_defs,
                "static nc_arr nc_embed{n} = {{-1, 0, 0, &ti_{BYTE}, NULL}};"
            );
        } else {
            let p = c_escape_str(&path.display().to_string());
            wl!(
                self.str_defs,
                "static const uint8_t nc_embed{n}_data[] = {{\n#embed \"{p}\"\n}};\nstatic nc_arr nc_embed{n} = {{-1, {len}, {len}, &ti_{BYTE}, (void *)nc_embed{n}_data}};"
            );
        }
        CVal::b(format!("(&nc_embed{n})"))
    }

    fn closure(&mut self, f: FuncId) -> CVal {
        let func = &self.p.funcs[f];
        let fname = self.fname(f);
        if func.captures.is_empty() {
            return CVal::b(format!("(nc_fn){{(void *){fname}, NULL}}"));
        }
        let en = self.env_name(f);
        let ev = self.fresh("env");
        self.line(format!(
            "struct {en} *{ev} = nc_alloc(sizeof(struct {en}));"
        ));
        self.line(format!("atomic_init(&{ev}->h.rc, 1);"));
        self.line(format!("{ev}->h.drop = {en}_drop;"));
        for (ci, cap) in func.captures.clone().iter().enumerate() {
            let outer = self.local(cap.outer).clone();
            if cap.by_ref {
                let cell = match outer.kind {
                    LocalKind::CapRef(j) => format!("E->c{j}"),
                    _ => self.lname(cap.outer),
                };
                self.line(format!("{ev}->c{ci} = nc_cell_rt({cell});"));
            } else {
                let acc = self.var_access(VarRef::Local(cap.outer));
                let o = self.own(CVal::b(acc), outer.ty);
                self.line(format!("{ev}->c{ci} = {o};"));
            }
        }
        let fnty = self.fn_type_of(f);
        self.temp(fnty, &format!("(nc_fn){{(void *){fname}, &{ev}->h}}"))
    }

    fn fn_type_of(&self, f: FuncId) -> TyId {
        let k = TyKind::Fn(self.param_tys(f), self.p.funcs[f].ret);
        self.p.types.lookup(&k).expect("function type is interned")
    }

    fn param_tys(&self, f: FuncId) -> Vec<TyId> {
        let func = &self.p.funcs[f];
        func.params.iter().map(|p| func.locals[*p].ty).collect()
    }

    fn callee_params(&self, c: &Callee) -> Vec<TyId> {
        match c {
            Callee::Direct(f) => self.param_tys(*f),
            Callee::Extern(x) => self.p.externs[*x].params.clone(),
            Callee::Value(f) => match self.p.types.kind(self.p.types.base(f.ty)) {
                TyKind::Fn(ps, _) => ps.clone(),
                _ => unreachable!(),
            },
        }
    }

    /// The C call of `c` with `args`; `fv` is the C value of a `Callee::Value`.
    fn call_code(&mut self, c: &Callee, fv: &str, args: Vec<String>) -> String {
        match c {
            Callee::Direct(f) => {
                let env = self.value_fns.contains(f).then(|| "NULL".to_string());
                let all: Vec<String> = env.into_iter().chain(args).collect();
                format!("{}({})", self.fname(*f), all.join(", "))
            }
            Callee::Extern(x) => format!("{}({})", self.p.externs[*x].symbol, args.join(", ")),
            Callee::Value(f) => {
                self.tg.need(f.ty);
                let fp = self.tg.fp_type(f.ty);
                let mut all = vec![format!("{fv}.env")];
                all.extend(args);
                format!("(({fp}){fv}.fp)({})", all.join(", "))
            }
        }
    }

    fn call(&mut self, c: &Callee, args: &[Expr], ty: TyId) -> CVal {
        let mut items: Vec<&Expr> = args.iter().collect();
        if let Callee::Value(f) = c {
            items.insert(0, f);
        }
        let mut vals = self.operands(&items).into_iter();
        let fv = match c {
            Callee::Value(f) => {
                let v = vals.next().unwrap();
                self.bind(f.ty, &v)
            }
            _ => String::new(),
        };
        let mut avs = Vec::new();
        for ((a, pt), v) in args.iter().zip(self.callee_params(c)).zip(vals) {
            avs.push(if a.ty == NEVER { self.zero(pt) } else { v.code });
        }
        let call = self.call_code(c, &fv, avs);
        if ty == NEVER {
            self.line(format!("{call};"));
            self.line("unreachable();");
            return CVal::b("0");
        }
        if ty == VOID {
            self.line(format!("{call};"));
            return CVal::b("(nc_void)0");
        }
        self.temp(ty, &call)
    }

    fn async_call(&mut self, c: &Callee, args: &[Expr], ty: TyId) -> CVal {
        let TyKind::Fut(rt) = *self.p.types.kind(self.p.types.base(ty)) else {
            unreachable!()
        };
        self.fut_sites += 1;
        let sname = format!("nc_fut_site{}", self.fut_sites);
        let params = self.callee_params(c);
        let rc = self.ct(rt);
        // struct definition
        let mut def = format!("struct {sname} {{\n  nc_fut h;\n  nc_fn fn;\n");
        for (i, p) in params.iter().enumerate() {
            let pc = self.ct(*p);
            wl!(def, "  {pc} a{i};");
        }
        wl!(def, "  {rc} result;\n}};");
        // run function
        let call_args = (0..params.len()).map(|i| format!("s->a{i}")).collect();
        let call = self.call_code(c, "s->fn", call_args);
        let store = if rt == VOID {
            format!("{call};")
        } else {
            format!("s->result = {call};")
        };
        wl!(
            def,
            "static void {sname}_run(nc_fut *f) {{\n  struct {sname} *s = (struct {sname} *)f;\n  {store}\n}}"
        );
        let mut drop = format!(
            "static void {sname}_drop(nc_fut *f) {{\n  struct {sname} *s = (struct {sname} *)f;\n  nc_fn_release(s->fn);\n"
        );
        for (i, p) in params.iter().enumerate() {
            if self.managed(*p) {
                wl!(drop, "  rl_{}(s->a{i});", self.h(*p));
            }
        }
        if self.managed(rt) {
            wl!(drop, "  if (s->h.state == 2) rl_{}(s->result);", self.h(rt));
        }
        drop.push_str("}\n");
        self.fut_defs.push_str(&def);
        self.fut_defs.push_str(&drop);
        // call site
        let fnv = match c {
            Callee::Value(f) => {
                let v = self.expr(f);
                self.own(v, f.ty)
            }
            _ => "(nc_fn){NULL, NULL}".to_string(),
        };
        let sv = self.fresh("fs");
        self.line(format!(
            "struct {sname} *{sv} = nc_zalloc(sizeof(struct {sname}));"
        ));
        self.line(format!(
            "nc_fut_init(&{sv}->h, {sname}_run, {sname}_drop, &{sv}->result);"
        ));
        self.line(format!("{sv}->fn = {fnv};"));
        for (i, a) in args.iter().enumerate() {
            let v = self.expr(a);
            let o = self.own(v, a.ty);
            self.line(format!("{sv}->a{i} = {o};"));
        }
        self.line(format!("nc_fut_submit(&{sv}->h);"));
        self.temp(ty, &format!("&{sv}->h"))
    }
}

fn c_float(f: f64) -> String {
    if f.is_nan() {
        return "NAN".into();
    }
    if f.is_infinite() {
        return if f < 0.0 {
            "(-INFINITY)".into()
        } else {
            "INFINITY".into()
        };
    }
    let s = format!("{f:?}");
    if s.contains('.') || s.contains('e') {
        s
    } else {
        format!("{s}.0")
    }
}
