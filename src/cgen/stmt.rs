//! Statements, variables, assignments, places and operand evaluation order.

use std::collections::HashSet;

use crate::ast::BinOp;
use crate::check::{flow, index::elem_of};
use crate::opt::util::Writes;
use crate::tir::*;
use crate::types::*;

use super::analysis::stores_into;
use super::types::field_name;
use super::{CGen, CVal, CleanKind, JumpInfo, is_simple, negate, tail_release};

impl CGen<'_> {
    // ------------------------------------------------------------ variables

    pub(super) fn var_access(&mut self, v: VarRef) -> String {
        match v {
            VarRef::Global(g) => self.gname(g),
            VarRef::Local(l) => {
                let loc = self.local(l).clone();
                let n = self.lname(l);
                let c = self.tg.ct(loc.ty);
                match loc.kind {
                    LocalKind::Normal | LocalKind::Param => {
                        if loc.boxed {
                            format!("(*({c} *){n}->val)")
                        } else {
                            n
                        }
                    }
                    LocalKind::CapVal(i) => format!("E->c{i}"),
                    LocalKind::CapRef(i) => format!("(*({c} *)E->c{i}->val)"),
                    LocalKind::LockAlias => format!("(*{n})"),
                }
            }
        }
    }

    /// Declare a new variable for a `let` target and initialise it with an owned value.
    pub(super) fn declare(&mut self, v: VarRef, value: String) {
        match v {
            VarRef::Global(g) => {
                // re-running an initialiser releases the previous value
                self.store_release("", &self.gname(g), self.p.globals[g].ty, &value);
            }
            VarRef::Local(l) => {
                let loc = self.local(l).clone();
                let n = self.lname(l);
                let c = self.ct(loc.ty);
                if loc.boxed {
                    let h = self.h(loc.ty);
                    self.line(format!("nc_cell *{n} = nc_cell_new(&ti_{h});"));
                    self.line(format!("*({c} *){n}->val = {value};"));
                    self.push_clean(n, CleanKind::Raw("nc_cell_release"), false);
                } else {
                    self.line(format!("{c} {n} = {value};"));
                    self.line(format!("(void){n};"));
                    if self.managed(loc.ty) {
                        self.push_clean(n, CleanKind::Release(self.h(loc.ty)), false);
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------ statements

    fn block_stmts(&mut self, b: &Block) {
        self.mark_borrows(&b.stmts);
        self.stmts(b.stmts.iter());
    }

    /// Statements in sequence. An array stays unique after a store into it, through the
    /// statements that cannot share it again (release builds).
    pub(super) fn stmts<'s>(&mut self, stmts: impl Iterator<Item = &'s Stmt>) {
        let mark = self.unique.len();
        let stmts: Vec<&Stmt> = stmts.collect();
        for (k, s) in stmts.iter().copied().enumerate() {
            if self.release {
                self.moving = self.last_uses(&stmts[..k], s, &stmts[k + 1..]);
            }
            if self.release && self.unique.len() > mark {
                let run = self.unique.split_off(mark);
                let kept = self.keep_unique(s, run);
                self.unique.extend(kept);
            }
            self.stmt(s);
            self.moving.clear();
            if !self.release {
                continue;
            }
            // what the statement stored into, or a loop made unique before it
            let after = match s.kind {
                SK::While { .. } | SK::For { .. } => self.unique_in_loop(s),
                _ => stores_into(s).into_iter().collect(),
            };
            for v in after {
                if !self.unique.contains(&v) && self.unique_fn(v).is_some() {
                    self.unique.push(v);
                }
            }
        }
        self.unique.truncate(mark);
    }

    pub(super) fn block(&mut self, b: &Block) {
        self.line("{");
        let h = self.cleanup.len();
        self.block_stmts(b);
        self.end_scope(h);
        self.line("}");
    }

    fn stmt(&mut self, s: &Stmt) {
        let h = self.cleanup.len();
        if let Some(args) = self.tail.get(&std::ptr::from_ref(s)).copied() {
            self.tail_call(args);
            // the jump left the statement: its temporaries are released already
            self.cleanup.truncate(h);
            return;
        }
        let unique_mark = self.unique.len();
        if self.release && matches!(s.kind, SK::While { .. } | SK::For { .. }) {
            for v in self.unique_in_loop(s) {
                if self.unique.contains(&v) {
                    continue;
                }
                let a = self.var_access(v);
                let f = self.unique_fn(v).unwrap();
                self.line(format!("{f}(&{a});"));
                self.unique.push(v);
            }
        }
        self.stmt_kind(s, h);
        self.unique.truncate(unique_mark);
    }

    fn stmt_kind(&mut self, s: &Stmt, h: usize) {
        match &s.kind {
            SK::Let(v, e) => self.gen_let(s, *v, e),
            SK::Destructure(targets, e) => {
                let val = self.expr(e);
                let tv = self.bind(e.ty, &val);
                let TyKind::Tuple(elems) = self.p.types.kind(self.p.types.base(e.ty)) else {
                    unreachable!()
                };
                for (var, start, count) in targets {
                    let Some(var) = var else { continue };
                    let parts: Vec<String> = (*start..start + count)
                        .map(|k| self.own(CVal::b(format!("{tv}.f{k}")), elems[k]))
                        .collect();
                    let code = if *count == 1 {
                        parts[0].clone()
                    } else {
                        let c = self.ct(self.p.var_ty(self.func, *var));
                        format!("({c}){{{}}}", parts.join(", "))
                    };
                    self.declare(*var, code);
                }
            }
            SK::Assign(place, e) => self.assign(place, e),
            SK::Expr(e) => {
                let v = self.expr(e);
                if !v.owned
                    && !v.code.is_empty()
                    && e.ty != VOID
                    && e.ty != NEVER
                    && !is_simple(&v.code)
                {
                    self.line(format!("(void)({});", v.code));
                }
            }
            SK::Return(v) => self.gen_return(v.as_ref()),
            SK::Throw(e) => {
                let val = self.expr(e);
                let o = self.own(val, STR);
                self.return_err(&o);
            }
            SK::Break(id, v) => {
                let j = self.jumps[id].clone();
                if let Some(e) = v {
                    let (rv, rty) = j.result.clone().unwrap();
                    let val = self.expr(e);
                    if e.ty != NEVER {
                        self.store(Some(&rv), val, rty);
                    }
                }
                self.unwind_to(j.height);
                self.line(format!("goto {};", j.brk));
            }
            SK::Continue(id) => {
                let j = self.jumps[id].clone();
                let (lbl, height) = j.cont.unwrap();
                self.unwind_to(height);
                self.line(format!("goto {lbl};"));
            }
            SK::While { id, cond, body } => {
                self.line("for (;;) {");
                let hh = self.cleanup.len();
                self.line("{");
                let c = self.expr(cond);
                if self.cleanup.len() == hh {
                    // nothing to release: test the condition directly
                    self.line(format!("if ({}) break;", negate(&c.code)));
                } else {
                    let cv = self.decl("bool", "c", &c.code);
                    self.end_stmt(hh);
                    self.line(format!("if (!{cv}) break;"));
                }
                self.line("}");
                let (brk, cont) = self.jump(*id, h, Some(hh), None);
                self.block(body);
                self.line(format!("{cont}:;"));
                self.line("}");
                self.line(format!("{brk}:;"));
            }
            SK::For {
                id,
                var,
                kind,
                iter,
                body,
            } => self.gen_for(*id, *var, kind, iter, body, h),
            SK::Lock {
                id,
                mutex,
                alias,
                body,
            } => {
                let inner = self.local(*alias).ty;
                let ic = self.tg.ct(inner);
                self.line("{");
                let m = self.expr(mutex);
                let mv = self.fresh("mx");
                self.line(format!("nc_mutex *{mv} = {};", m.code));
                self.line(format!("pthread_mutex_lock(&{mv}->mu);"));
                self.push_clean(mv.clone(), CleanKind::Unlock, false);
                let an = self.lname(*alias);
                self.line(format!("{ic} *{an} = ({ic} *){mv}->val;"));
                let (brk, _) = self.jump(*id, h, None, None);
                self.block(body);
                self.end_scope(h);
                self.line("}");
                self.line(format!("{brk}:;"));
            }
            SK::Block(b) => self.block(b),
            SK::Assert(e) => {
                let c = self.expr(e);
                let loc = self.loc(s.span);
                self.line(format!("if (!({})) nc_assert_fail({loc});", c.code));
            }
        }
        self.end_stmt(h);
    }

    fn gen_let(&mut self, s: &Stmt, v: Option<VarRef>, e: &Expr) {
        let val = self.expr(e);
        let Some(var) = v else { return };
        if e.ty == NEVER {
            return;
        }
        let vty = self.p.types.base(self.p.var_ty(self.func, var));
        if let TyKind::Mutex(inner) = *self.p.types.kind(vty)
            && !matches!(self.p.types.kind(self.p.types.base(e.ty)), TyKind::Mutex(_))
        {
            let o = self.own(val, inner);
            let ih = self.h(inner);
            let ic = self.ct(inner);
            let m = self.fresh("m");
            self.line(format!("nc_mutex *{m} = nc_mutex_new(&ti_{ih});"));
            self.line(format!("*({ic} *){m}->val = {o};"));
            self.declare(var, m);
        } else if !val.owned && self.borrowed.contains(&std::ptr::from_ref(s)) {
            let VarRef::Local(l) = var else {
                unreachable!()
            };
            let n = self.lname(l);
            let c = self.ct(e.ty);
            self.line(format!("{c} {n} = {};", val.code));
            self.line(format!("(void){n};"));
        } else {
            let o = self.own(val, e.ty);
            self.declare(var, o);
        }
    }

    fn gen_return(&mut self, v: Option<&Expr>) {
        let fret = self.p.funcs[self.func].ret;
        if let Some(e) = v {
            let val = self.expr(e);
            let o = self.own(val, e.ty);
            let rc = self.tg.ct(fret);
            let wrap = |o: &str| match self.p.types.kind(fret) {
                TyKind::ErrU(_) => format!("({rc}){{NULL, {o}}}"),
                _ => o.to_string(),
            };
            // nothing to release: return the value directly
            if self.cleanup.iter().all(|c| c.moved) {
                self.line(format!("return {};", wrap(&o)));
            } else {
                let r = self.decl(&rc, "r", &wrap(&o));
                self.unwind_to(0);
                self.line(format!("return {r};"));
            }
        } else {
            self.unwind_to(0);
            if self.c_main {
                self.line("return 0;");
            } else if let TyKind::ErrU(_) = self.p.types.kind(fret) {
                let rc = self.tg.ct(fret);
                self.line(format!("return ({rc}){{0}};"));
            } else {
                self.line("return;");
            }
        }
    }

    fn gen_for(
        &mut self,
        id: JumpId,
        var: LocalId,
        kind: &ForKind,
        iter: &Expr,
        body: &Block,
        h: usize,
    ) {
        self.line("{");
        // only the length, or the keys of a map, is read from the iterated value, before
        // the body runs: it needs no reference of its own, which would also make the
        // body's element stores copy the whole array
        let it = self.expr(iter);
        let sv = self.bind(iter.ty, &it);
        let n = self.fresh("n");
        let i = self.fresh("i");
        // the loop variable's type and value
        let (vc, vval) = match kind {
            ForKind::Index => {
                let len = self.len_field(iter.ty);
                self.line(format!("uint64_t {n} = (uint64_t){sv}->{len};"));
                ("uint64_t".to_string(), i.clone())
            }
            ForKind::Keys => {
                let kt = self.local(var).ty;
                let kh = self.h(kt);
                let kc = self.ct(kt);
                let keys = self.fresh("keys");
                self.line(format!("nc_arr *{keys} = nc_map_keys({sv}, &ti_{kh});"));
                self.push_clean(keys.clone(), CleanKind::Raw("nc_arr_release"), false);
                self.line(format!("uint64_t {n} = (uint64_t){keys}->len;"));
                let val = format!("(({kc} *){keys}->data)[{i}]");
                (kc, val)
            }
        };
        let vn = self.lname(var);
        if matches!(kind, ForKind::Index) && !self.local(var).mutable {
            // the index is the loop variable itself
            self.line(format!("for (uint64_t {vn} = 0; {vn} < {n}; {vn}++) {{"));
        } else {
            self.line(format!("for (uint64_t {i} = 0; {i} < {n}; {i}++) {{"));
            self.line(format!("{vc} {vn} = {vval};"));
            self.line(format!("(void){vn};"));
        }
        let (brk, cont) = self.jump(id, h, Some(self.cleanup.len()), None);
        self.block(body);
        self.line(format!("{cont}:;"));
        self.line("}");
        self.end_scope(h);
        self.line("}");
        self.line(format!("{brk}:;"));
    }

    /// A call of the current function in tail position: replace the parameters with the
    /// arguments and jump back to the top of the function, instead of growing the stack.
    fn tail_call(&mut self, args: &[Expr]) {
        let prog = self.p;
        let params = &prog.funcs[self.func].params;
        // evaluate every argument before any parameter changes, as a call would; a parameter
        // passed back in its own position is left as it is
        let mut vals = Vec::new();
        for (a, &p) in args.iter().zip(params) {
            if matches!(a.kind, EK::Var(VarRef::Local(l)) if l == p) {
                continue;
            }
            let ty = self.local(p).ty;
            let v = self.expr(a);
            let o = self.own(v, ty);
            let c = self.ct(ty);
            let n = self.decl(&c, "a", &o);
            vals.push((self.lname(p), n));
        }
        // the bottom of the cleanup stack holds the owned parameters (see `gen_fn`)
        let own = self.tail_own.clone();
        self.unwind_to(own.len());
        for &(p, h) in &own {
            let n = self.lname(p);
            if vals.iter().any(|(v, _)| *v == n) {
                self.line(tail_release(&n, h));
            } else {
                // still borrowed from the caller on the first tail call
                self.line(format!("if (!tc_own) {n} = rt_{h}({n});"));
            }
        }
        if !own.is_empty() {
            self.line("tc_own = true;");
        }
        for (p, v) in vals {
            self.line(format!("{p} = {v};"));
        }
        self.line("goto tc;");
    }

    /// Store `v` (of type `ty`) in the result variable `r`, if there is one.
    pub(super) fn store(&mut self, r: Option<&str>, v: CVal, ty: TyId) {
        if let Some(r) = r {
            let o = self.own(v, ty);
            self.line(format!("{r} = {o};"));
        }
    }

    /// Return the error `err` (an owned string) from the current function.
    pub(super) fn return_err(&mut self, err: &str) {
        let er = self.fresh("err");
        self.line(format!("nc_str *{er} = {err};"));
        self.unwind_to(0);
        if self.c_main {
            // `unreachable()` marks the end for `tidy`, which then drops it again
            self.line(format!("nc_uncaught({er});"));
            self.line("unreachable();");
            return;
        }
        let rc = self.tg.ct(self.p.funcs[self.func].ret);
        self.line(format!("return ({rc}){{.err = {er}}};"));
    }

    /// Register a jump target: a loop or `lock`, or a value-producing `if`, `else` or `catch`
    /// block storing its value in `result`. Breaking unwinds the cleanups to `height` and
    /// continuing (loops) to `cont`; returns the break and continue labels.
    pub(super) fn jump(
        &mut self,
        id: JumpId,
        height: usize,
        cont: Option<usize>,
        result: Option<(String, TyId)>,
    ) -> (String, String) {
        let (brk, cont_lbl) = (format!("brk_{id}"), format!("cont_{id}"));
        let info = JumpInfo {
            height,
            brk: brk.clone(),
            cont: cont.map(|h| (cont_lbl.clone(), h)),
            result,
        };
        self.jumps.insert(id, info);
        (brk, cont_lbl)
    }

    // ------------------------------------------------------------ assignment

    fn assign(&mut self, place: &Place, e: &Expr) {
        // string element assignment
        if let Place::Index(base, idx, _) = place {
            let bty = self.place_ty(base);
            if self.p.types.base(bty) == STR {
                let val = self.expr(e);
                let cv = self.bind(CHAR, &val);
                let p = self.place_ptr(base);
                let i = self.index_value(idx);
                let loc = self.loc(e.span);
                if self.release {
                    let sp = self.decl("nc_str **", "sp", &p);
                    let i = self.bounds_check(&i, &format!("(*{sp})->clen"), &loc, "string index");
                    self.line(format!("nc_str_set_u({sp}, {i}, {cv});"));
                } else {
                    self.line(format!("nc_str_set({p}, {i}, {cv}, {loc});"));
                }
                return;
            }
        }
        let ty = self.place_ty(place);
        if e.ty == NEVER {
            self.expr(e);
            return;
        }
        if self.append_in_place(place, ty, e) {
            return;
        }
        let val = self.expr(e);
        let o = self.own(val, ty);
        let c = self.ct(ty);
        // a place without indexing is a plain lvalue: assign to it directly
        if let Some(lv) = self.place_lvalue(place) {
            return self.store_release("", &lv, ty, &o);
        }
        // a literal can be stored after the place is computed; anything else runs first
        let nv = if matches!(e.kind, EK::Lit(_)) {
            o
        } else {
            self.decl(&c, "nv", &o)
        };
        let p = self.place_ptr(place);
        if self.managed(ty) {
            self.store_release(&format!("{c} *p_ = {p}; "), "*p_", ty, &nv);
        } else {
            self.line(format!("*{p} = {nv};"));
        }
    }

    /// `x = x <> e` on a dynamic array or string, where `x` is a place without indexing: the
    /// value of `e` is appended to `x` in place when `x` is the only reference to it, instead of
    /// copying both into a new one, so that a loop of appends takes linear time. An array
    /// literal `[a, b]` is pushed element by element, without building it. The result is the
    /// same as the copy's provided `e` cannot change `x`, which is read before `e` runs.
    fn append_in_place(&mut self, place: &Place, ty: TyId, e: &Expr) -> bool {
        let EK::Binary(BinOp::Concat, l, r) = &e.kind else {
            return false;
        };
        let is_str = match self.p.types.kind(self.p.types.base(ty)) {
            TyKind::Str => true,
            TyKind::Array(_) => false,
            _ => return false,
        };
        if l.ty != ty || r.ty == NEVER || !same_place(place, l) {
            return false;
        }
        let Some(root) = flow::place_root(place) else {
            return false;
        };
        let w = Writes::of_expr(r);
        let shared = match root {
            VarRef::Local(v) => !self.p.funcs[self.func].locals[v].unshared(),
            VarRef::Global(_) => true,
        };
        if w.vars.contains(&root) || w.calls && shared {
            return false;
        }
        let Some(lv) = self.place_lvalue(place) else {
            return false;
        };
        if let EK::Array(items) = &r.kind
            && !items.is_empty()
        {
            let vals = self.owned_all(items);
            let ec = self.ct(elem_of(&self.p.types, ty).unwrap());
            // unless that was done before the loop
            if !matches!(place, Place::Var(v) if self.unique.contains(v)) {
                self.line(format!("nc_arr_unique(&{lv});"));
            }
            self.line(format!("nc_arr_reserve({lv}, {});", vals.len()));
            // the room is there: the elements are written straight in
            for v in vals {
                self.line(format!("(({ec} *){lv}->data)[{lv}->len++] = {v};"));
            }
            return true;
        }
        // interpolated text is built and appended without becoming a string of its own,
        // unless building it reads the string
        let mut read = HashSet::new();
        crate::opt::util::reads(r, &mut read);
        if let EK::Format(parts) = &r.kind
            && is_str
            && !read.contains(&root)
        {
            let sb = self.new_sb(parts);
            self.line(format!("nc_str_sb_into(&{lv}, &{sb});"));
            return true;
        }
        let y = self.expr(r);
        let f = if is_str {
            "nc_str_cat_into"
        } else {
            "nc_arr_cat_into"
        };
        self.line(format!("{f}(&{lv}, {});", y.code));
        true
    }

    /// `lv = v;`, releasing the old value when `ty` is managed; `pre` declares what `lv` uses.
    fn store_release(&mut self, pre: &str, lv: &str, ty: TyId, v: &str) {
        if self.managed(ty) {
            let (c, h) = (self.tg.ct(ty), self.h(ty));
            self.line(format!(
                "{{ {pre}{c} old_ = {lv}; {lv} = {v}; rl_{h}(old_); }}"
            ));
        } else {
            self.line(format!("{lv} = {v};"));
        }
    }

    fn place_ty(&self, p: &Place) -> TyId {
        match p {
            Place::Var(v) => self.p.var_ty(self.func, *v),
            Place::Field(b, i) => self.place_field(b, *i).1,
            Place::TupleIndex(b, i) => match self.p.types.kind(self.p.types.base(self.place_ty(b)))
            {
                TyKind::Tuple(ts) => ts[*i],
                _ => unreachable!(),
            },
            Place::Index(b, _, _) => elem_of(&self.p.types, self.place_ty(b)).unwrap(),
        }
    }

    /// Field `i` (name and type) of the struct at place `b`.
    fn place_field(&self, b: &Place, i: usize) -> &(String, TyId) {
        &self
            .p
            .types
            .struct_def(self.p.types.base(self.place_ty(b)))
            .unwrap()
            .fields[i]
    }

    /// The place as a C lvalue, when reaching it needs no code (no indexing).
    fn place_lvalue(&mut self, p: &Place) -> Option<String> {
        match p {
            Place::Var(v) => Some(self.var_access(*v)),
            Place::Field(b, i) => {
                let fname = field_name(&self.place_field(b, *i).0);
                let b = self.place_lvalue(b)?;
                Some(format!("{b}.{fname}"))
            }
            Place::TupleIndex(b, i) => {
                let b = self.place_lvalue(b)?;
                Some(format!("{b}.f{i}"))
            }
            Place::Index(..) => None,
        }
    }

    /// C expression for a pointer to the place's storage, making containers unique on the way.
    fn place_ptr(&mut self, p: &Place) -> String {
        match p {
            Place::Var(v) => format!("&{}", self.var_access(*v)),
            Place::Field(b, i) => {
                let fname = field_name(&self.place_field(b, *i).0);
                let bp = self.place_ptr(b);
                format!("&({bp})->{fname}")
            }
            Place::TupleIndex(b, i) => {
                let bp = self.place_ptr(b);
                format!("&({bp})->f{i}")
            }
            Place::Index(b, idx, in_bounds) => {
                let t = self.place_ty(b);
                let et = self.place_ty(p);
                let ec = self.ct(et);
                // the container's address, and the container: a variable that is a plain C
                // variable is used as it is, anything else through a pointer
                let (bpv, arr) = match **b {
                    Place::Var(v)
                        if self.release
                            && let a = self.var_access(v)
                            && a.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') =>
                    {
                        (format!("&{a}"), a)
                    }
                    _ => {
                        let bp = self.place_ptr(b);
                        let bpv = self.fresh("pp");
                        let bc = self.tg.ct(t);
                        self.line(format!("{bc} *{bpv} = {bp};"));
                        let arr = format!("(*{bpv})");
                        (bpv, arr)
                    }
                };
                if let TyKind::Map(k, _) = *self.p.types.kind(self.p.types.base(t)) {
                    let kv = self.expr(idx);
                    let c = self.tg.ct(k);
                    let kn = self.decl(&c, "k", &kv.code);
                    // unless the map was made unique before the loop
                    if matches!(**b, Place::Var(v) if self.unique.contains(&v)) {
                        format!("(({ec} *)nc_map_slot_u({arr}, &{kn}))")
                    } else {
                        format!("(({ec} *)nc_map_slot({bpv}, &{kn}))")
                    }
                } else if self.release {
                    let i = self.dollar_index(format!("{arr}->len"), idx);
                    let loc = self.loc(idx.span);
                    let len = format!("{arr}->len");
                    let i = if *in_bounds {
                        i
                    } else {
                        self.bounds_check(&i, &len, &loc, "index")
                    };
                    // the array is copied first if it is shared, as `nc_arr_slot` does, unless
                    // that was done before the loop
                    if !matches!(**b, Place::Var(v) if self.unique.contains(&v)) {
                        self.line(format!("nc_arr_unique({bpv});"));
                    }
                    format!("((({ec} *){arr}->data) + {i})")
                } else {
                    let i = self.dollar_index(format!("(*{bpv})->len"), idx);
                    let loc = self.loc(idx.span);
                    format!("(({ec} *)nc_arr_slot({bpv}, {i}, {loc}))")
                }
            }
        }
    }

    /// Check (release builds, inline) that index `i` is within the array `arr`; returns the
    /// index, held in a variable when it is not one already.
    pub(super) fn bounds_check(&mut self, i: &str, len: &str, loc: &str, what: &str) -> String {
        let i = self.simple_u64(i, "ix");
        self.line(format!(
            "if ({i} >= (uint64_t){len}) nc_panic(\"{what} out of bounds\", {loc});"
        ));
        i
    }

    /// `code`, a `uint64_t`, as a name or literal: held in a new variable when it is not one.
    pub(super) fn simple_u64(&mut self, code: &str, prefix: &str) -> String {
        if is_simple(code) {
            code.to_string()
        } else {
            self.decl("uint64_t", prefix, code)
        }
    }

    /// An index into a sequence of length `len`, where `$` is the last index.
    pub(super) fn dollar_index(&mut self, len: String, idx: &Expr) -> String {
        let loc = self.loc(idx.span);
        self.dollar.push((len, loc));
        let i = self.index_value(idx);
        self.dollar.pop();
        i
    }

    /// Owned values of expressions (for aggregate initialisers).
    pub(super) fn owned_all(&mut self, items: &[Expr]) -> Vec<String> {
        let vals = self.operands(&items.iter().collect::<Vec<_>>());
        vals.into_iter()
            .zip(items)
            .map(|(v, it)| self.own(v, it.ty))
            .collect()
    }

    /// Values of `items`, evaluated in order. The C of a value can read variables after the
    /// code of later items has run, so a value that a later item may change (by assigning a
    /// variable it reads, or by a call when it reads a global or shared local) is held in a
    /// temporary of its own first, retained if it is managed.
    pub(super) fn operands(&mut self, items: &[&Expr]) -> Vec<CVal> {
        // what the items after each one may change
        let mut later = vec![Writes::default(); items.len()];
        for i in (0..items.len().saturating_sub(1)).rev() {
            let mut w = later[i + 1].clone();
            w.add_expr(items[i + 1]);
            later[i] = w;
        }
        let mut out = Vec::with_capacity(items.len());
        for (e, w) in items.iter().zip(&later) {
            let v = self.expr(e);
            out.push(self.pin(e, v, w));
        }
        out
    }

    /// `v`, the value of `e`, held in a temporary when code that may change `w` runs before
    /// it is used (see `operands`).
    pub(super) fn pin(&mut self, e: &Expr, v: CVal, w: &Writes) -> CVal {
        if v.owned || e.ty == NEVER || !self.may_change(e, w) {
            return v;
        }
        if self.managed(e.ty) {
            let o = self.own(v, e.ty);
            return self.temp(e.ty, &o);
        }
        let c = self.ct(e.ty);
        CVal::b(self.decl(&c, "o", &v.code))
    }

    /// Whether code that may change `w` can change the value of `e`.
    fn may_change(&self, e: &Expr, w: &Writes) -> bool {
        if w.vars.is_empty() && !w.calls {
            return false;
        }
        let mut reads = HashSet::new();
        crate::opt::util::reads(e, &mut reads);
        reads.into_iter().any(|v| {
            w.vars.contains(&v)
                || w.calls
                    && match v {
                        VarRef::Global(g) => self.p.globals[g].mutable,
                        VarRef::Local(l) => !self.p.funcs[self.func].locals[l].unshared(),
                    }
        })
    }

    /// Evaluate an index (int or uint) into a uint64 expression.
    pub(super) fn index_value(&mut self, idx: &Expr) -> String {
        let v = self.expr(idx);
        if self.p.types.base(idx.ty) == INT {
            let loc = self.loc(idx.span);
            // a literal that is not negative needs no test
            if v.code.bytes().all(|b| b.is_ascii_digit()) {
                return v.code;
            }
            if self.release {
                let x = self.decl("int64_t", "ix", &v.code);
                self.line(format!("if ({x} < 0) nc_panic(\"negative index\", {loc});"));
                return format!("(uint64_t){x}");
            }
            format!("nc_index({}, {loc})", v.code)
        } else {
            v.code
        }
    }
}

/// Whether `e` reads exactly the place `p` (which has no indexing).
fn same_place(p: &Place, e: &Expr) -> bool {
    match (p, &e.kind) {
        (Place::Var(v), EK::Var(w)) => v == w,
        (Place::Field(b, i), EK::Field(x, j)) | (Place::TupleIndex(b, i), EK::TupleIndex(x, j)) => {
            i == j && same_place(b, x)
        }
        _ => false,
    }
}
