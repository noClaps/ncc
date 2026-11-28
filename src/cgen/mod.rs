//! C backend: lowers the typed IR into a single C23 translation unit.
//!
//! Ownership discipline: every managed value stored in a variable holds one reference.
//! Expressions yield either *borrowed* C expressions or *owned* temporaries that are
//! registered on the cleanup stack and released at the end of the enclosing statement
//! unless moved. Function arguments are borrowed; return values are owned.

/// `write!` / `writeln!` into a `String`, which cannot fail.
macro_rules! w { ($($a:tt)*) => { write!($($a)*).unwrap() } }
macro_rules! wl { ($($a:tt)*) => { writeln!($($a)*).unwrap() } }

mod body;
mod prune;
mod tidy;
mod types;

use std::collections::{HashMap, HashSet};
use std::fmt::Write;

use crate::ast::{BinOp, UnOp};
use crate::check::{flow, index::elem_of};
use crate::diag::{SourceMap, Span};
use crate::tir::*;
use crate::types::*;
use types::{TypeGen, c_escape_bytes, c_escape_str, c_ident, field_name};

/// The public header: NC's types and the runtime functions C code may call. Extern C files
/// include it as `nc.h`.
pub const HEADER: &str = include_str!("../runtime/nc.h");
/// The runtime implementation, pasted into every generated program after [`HEADER`].
pub const RUNTIME: &str = include_str!("../runtime/nc_impl.h");

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Run,
    Test,
}

struct CVal {
    code: String,
    owned: bool,
}

impl CVal {
    fn b(code: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            owned: false,
        }
    }
}

#[derive(Clone)]
enum CleanKind {
    /// `rl_<helper id>`
    Release(TyId),
    /// a raw runtime object, released by the named function (`nc_cell_release`, ...)
    Raw(&'static str),
    Unlock,
    /// a parameter owned only after a tail call has replaced it (see `tail_call`)
    TailParam(TyId),
}

#[derive(Clone)]
struct Clean {
    var: String,
    kind: CleanKind,
    temp: bool,
    moved: bool,
}

#[derive(Clone)]
struct JumpInfo {
    /// cleanup height to unwind to when breaking
    height: usize,
    brk: String,
    /// for loops: continue label and cleanup height of the body
    cont: Option<(String, usize)>,
    /// result variable for value contexts
    result: Option<(String, TyId)>,
}

pub struct CGen<'p> {
    p: &'p Program,
    sm: &'p SourceMap,
    tg: TypeGen<'p>,
    strs: HashMap<String, String>,
    str_defs: String,
    env_defs: String,
    fut_defs: String,
    funcs_out: String,
    protos: String,
    // per-function state
    body: body::Body,
    ind: usize,
    cleanup: Vec<Clean>,
    tmp: usize,
    func: FuncId,
    jumps: HashMap<JumpId, JumpInfo>,
    /// for each enclosing index or slice, the length that `$` is one less than, and the
    /// location to report an empty sequence at
    dollar: Vec<(String, String)>,
    fut_sites: usize,
    /// generating the program body as C `main` itself: returns become `return 0;` and
    /// errors escaping it end the program
    c_main: bool,
    /// functions used as values (`nc_fn`), which take a closure environment parameter
    value_fns: HashSet<FuncId>,
    /// release build: checks are written out inline instead of calling runtime helpers
    release: bool,
    /// the program uses `@args`, so `main` records `argc`/`argv`
    uses_args: bool,
    embeds: usize,
    /// the current function's self calls in tail position, which jump back to its top
    tail: TailMap<'p>,
    /// Arrays made unique before the loops being generated, which nothing in those loops can
    /// make shared again: their element stores need no copy-on-write check
    unique: Vec<VarRef>,
    /// release builds: `let`s of immutable locals that borrow the value they are given, which
    /// outlives them unchanged, instead of taking a reference of their own (see `borrows`)
    borrowed: HashSet<*const Stmt>,
    /// the managed parameters some tail call replaces, with their types' helper ids: owned by
    /// the function once `tc_own` is set
    tail_own: Vec<(LocalId, TyId)>,
    /// release builds: the C names of the locals whose last use is in the statement being
    /// generated, which hands their reference on instead of retaining it (see `last_uses`)
    moving: HashSet<String>,
}

/// The source of an extern C file: its path as written for `#line`, and its text.
pub struct ExternSource {
    pub path: String,
    pub text: String,
}

/// Generate the program as one C translation unit, with the extern C files pasted in so the C
/// compiler can inline across them. Also returns `nc_gen.h`, for headers the extern files
/// include themselves.
pub fn generate(
    p: &Program,
    sm: &SourceMap,
    mode: Mode,
    release: bool,
    externs: &[ExternSource],
) -> (String, String) {
    let mut g = CGen {
        p,
        sm,
        tg: TypeGen::new(&p.types),
        strs: HashMap::new(),
        str_defs: String::new(),
        env_defs: String::new(),
        fut_defs: String::new(),
        funcs_out: String::new(),
        protos: String::new(),
        body: body::Body::default(),
        ind: 0,
        cleanup: vec![],
        tmp: 0,
        func: 0,
        jumps: HashMap::new(),
        dollar: vec![],
        fut_sites: 0,
        c_main: false,
        value_fns: HashSet::new(),
        release,
        uses_args: false,
        embeds: 0,
        tail: HashMap::new(),
        unique: vec![],
        borrowed: HashSet::new(),
        tail_own: vec![],
        moving: HashSet::new(),
    };
    let mut noreturn: HashSet<String> = (0..p.funcs.len())
        .filter(|&f| p.funcs[f].ret == NEVER)
        .map(|f| g.fname(f))
        .collect();
    noreturn.insert("nc_uncaught".into());
    g.body = body::Body::new(noreturn);
    g.run(mode, externs)
}

impl<'p> CGen<'p> {
    fn run(&mut self, mode: Mode, externs: &[ExternSource]) -> (String, String) {
        for f in &self.p.funcs {
            for st in &f.body.stmts {
                flow::visit_stmt(st, &mut |e: &Expr| {
                    if let EK::FnRef(g) | EK::Closure(g) = e.kind {
                        self.value_fns.insert(g);
                    }
                    if matches!(e.kind, EK::Args) {
                        self.uses_args = true;
                    }
                });
            }
        }
        // primitive helpers are always available
        for t in [VOID, BOOL, BYTE, INT, UINT, FLOAT, CHAR, STR, ERROR] {
            self.tg.need(t);
        }
        // signatures
        for (i, f) in self.p.funcs.iter().enumerate() {
            if mode == Mode::Run && i == self.p.main {
                continue;
            }
            let proto = self.fn_proto(i, f);
            wl!(self.protos, "{proto};");
        }
        for x in &self.p.externs {
            let ps = c_params(x.params.iter().map(|t| self.tg.ct(*t)).collect());
            let rc = self.tg.ret_ct(x.ret);
            wl!(
                self.protos,
                "{rc} {}({ps}); /* extern {} */",
                x.symbol,
                x.name
            );
            for t in x.params.iter().chain([&x.ret]) {
                self.tg.need(*t);
            }
        }
        // globals
        let mut globals = String::new();
        for (i, gl) in self.p.globals.iter().enumerate() {
            let c = self.ct(gl.ty);
            // the C name already carries the source name unless it had to be mangled
            if c_ident(&gl.name) == gl.name {
                wl!(globals, "static {c} {};", self.gname(i));
            } else {
                wl!(globals, "static {c} {}; /* {} */", self.gname(i), gl.name);
            }
        }
        // function bodies
        for i in 0..self.p.funcs.len() {
            // in run mode the program body is C `main` itself
            self.c_main = mode == Mode::Run && i == self.p.main;
            self.gen_fn(i, None);
            self.c_main = false;
        }
        // test-mode initialiser: only statements writing globals
        let entry = match mode {
            Mode::Run => String::new(),
            Mode::Test => {
                let main = &self.p.funcs[self.p.main];
                let stmts = main
                    .body
                    .stmts
                    .iter()
                    .filter(|s| {
                        let mut w = HashSet::new();
                        flow::writes_stmt(s, &mut w);
                        !w.is_empty()
                    })
                    .collect();
                let proto = format!("static {} nc_test_init(void)", self.tg.ct(main.ret));
                wl!(self.protos, "{proto};");
                self.gen_fn(self.p.main, Some(("nc_test_init", stmts)));
                self.test_main()
            }
        };
        let types_section = format!("{}{}", self.tg.decls, self.tg.late_decls);
        let out = [
            HEADER,
            RUNTIME,
            &types_section,
            &self.tg.protos,
            "\n",
            &self.tg.bodies,
            &self.str_defs,
            &self.protos,
            &self.env_defs,
            &self.fut_defs,
            "\n",
            &globals,
            "\n",
            &self.funcs_out,
            &entry,
        ]
        .concat();
        // header for extern C files
        let header = format!(
            "/* Generated by ncc: NC types for extern implementations. */\n#ifndef NC_GEN_H\n#define NC_GEN_H\n#include \"nc.h\"\n{types_section}\n#endif\n"
        );
        // keep what the extern files name; a header of their own may name anything public
        let mut roots: Vec<String> = Vec::new();
        if externs.iter().any(|x| local_includes(&x.text)) {
            roots.extend(prune::public_api(RUNTIME));
        }
        for x in externs {
            roots.extend(idents(&x.text).map(String::from));
        }
        // `-std=c23` makes glibc declare only ISO C; `_DEFAULT_SOURCE` brings back POSIX
        // (`flockfile`, ...). It must precede every include, so it stays out of pruning.
        // Other C libraries (macOS, the BSDs) ignore it and declare POSIX anyway
        let body = prune::prune(&out, &roots);
        let posix = if body.contains("#include") || !externs.is_empty() {
            "#ifndef _DEFAULT_SOURCE\n#define _DEFAULT_SOURCE\n#endif\n"
        } else {
            ""
        };
        let mut pruned = format!("/* Generated by ncc. */\n{posix}{body}");
        if !externs.is_empty() {
            // `nc.h` and `nc_gen.h` are already here: make nested includes of them empty, and
            // provide the standard headers `nc.h` includes
            pruned.push_str("\n/* ------------------------------------------------------------------ extern implementations */\n");
            pruned.push_str("#define NC_RUNTIME_H\n#define NC_GEN_H\n");
            for h in ["stdatomic.h", "stdbool.h", "stddef.h", "stdint.h"] {
                wl!(pruned, "#include <{h}>");
            }
        }
        for x in externs {
            wl!(pruned, "#line 1 \"{}\"", c_escape_str(&x.path));
            for l in x.text.lines() {
                // blank the line rather than drop it, keeping `#line` numbering right
                if !is_nc_include(l) {
                    pruned.push_str(l);
                }
                pruned.push('\n');
            }
        }
        (pruned, header)
    }

    /// `main`'s parameters and the code recording them (only when `@args` is used).
    fn main_params(&self) -> (&'static str, &'static str) {
        if self.uses_args {
            (
                "int argc, char **argv",
                "  nc_argc = argc;\n  nc_argv = argv;\n",
            )
        } else {
            ("void", "")
        }
    }

    fn test_main(&mut self) -> String {
        let erru = self.tg.ct(self.p.funcs[self.p.main].ret);
        let (params, init) = self.main_params();
        let mut s = format!(
            "int main({params}) {{\n{init}  nc_test_runner_init();\n  int passed = 0, failed = 0;\n  {{\n    {erru} r = nc_test_init();\n    if (r.err) nc_uncaught(r.err);\n  }}\n"
        );
        for t in &self.p.tests {
            let name = c_escape_str(&t.name);
            wl!(
                s,
                "  {{\n    jmp_buf jb;\n    nc_test_jmp = &jb;\n    if (setjmp(jb) == 0) {{\n      {erru} r = {}();\n      nc_test_jmp = NULL;\n      fflush(stderr);\n      if (r.err) {{ printf(\"FAIL {name}: %.*s\\n\", (int)r.err->blen, r.err->data); failed++; }}\n      else {{ printf(\"PASS {name}\\n\"); passed++; }}\n    }} else {{\n      nc_test_jmp = NULL;\n      printf(\"FAIL {name}: %s\\n\", nc_test_msg);\n      failed++;\n    }}\n    fflush(stdout);\n  }}",
                self.fname(t.func)
            );
        }
        s + "  printf(\"%d passed, %d failed\\n\", passed, failed);\n  return failed ? 1 : 0;\n}\n"
    }

    // ------------------------------------------------------------ naming

    fn fname(&self, f: FuncId) -> String {
        format!("f{f}_{}", c_ident(&self.p.funcs[f].name))
    }
    fn gname(&self, g: GlobalId) -> String {
        format!("g{g}_{}", c_ident(&self.p.globals[g].name))
    }
    fn local(&self, l: LocalId) -> &Local {
        &self.p.funcs[self.func].locals[l]
    }
    fn lname(&self, l: LocalId) -> String {
        format!("v{l}_{}", c_ident(&self.local(l).name))
    }
    fn env_name(&self, f: FuncId) -> String {
        format!("nc_env_{}", self.fname(f))
    }

    /// The source location of a span as a C string literal.
    fn loc(&self, span: Span) -> String {
        format!("\"{}\"", c_escape_str(&self.sm.location(span)))
    }

    // ------------------------------------------------------------ output helpers

    /// Write a line, indenting the lines of the blocks it opens or closes.
    fn line(&mut self, s: impl AsRef<str>) {
        let s = s.as_ref();
        if s.starts_with('}') {
            self.ind -= 1;
        }
        self.body.line(format!("{}{s}", "  ".repeat(self.ind)));
        if s.ends_with('{') {
            self.ind += 1;
        }
    }

    fn fresh(&mut self, prefix: &str) -> String {
        self.tmp += 1;
        format!("{prefix}{}", self.tmp)
    }

    /// The field holding the length of a string (in scalars) or array.
    fn len_field(&self, t: TyId) -> &'static str {
        if self.h(t) == STR { "clen" } else { "len" }
    }

    fn managed(&self, t: TyId) -> bool {
        self.p.types.is_managed(t)
    }
    fn h(&self, t: TyId) -> TyId {
        self.p.types.base(t)
    }

    /// The C type of `t`, making sure it is declared.
    fn ct(&mut self, t: TyId) -> String {
        self.tg.need(t);
        self.tg.ct(t)
    }

    fn push_clean(&mut self, var: String, kind: CleanKind, temp: bool) {
        self.cleanup.push(Clean {
            var,
            kind,
            temp,
            moved: false,
        });
    }

    /// Declare a temporary holding an owned value.
    fn temp(&mut self, ty: TyId, init: &str) -> CVal {
        let c = self.ct(ty);
        let v = self.decl(&c, "t", init);
        self.owned_temp(v, ty)
    }

    /// An owned value: in a temporary when it needs releasing, otherwise as is.
    fn owned(&mut self, ty: TyId, code: String) -> CVal {
        if self.managed(ty) {
            self.temp(ty, &code)
        } else {
            CVal::b(code)
        }
    }

    /// The temporary variable `v`, released at the end of the statement if `ty` is managed.
    fn owned_temp(&mut self, v: String, ty: TyId) -> CVal {
        if !self.managed(ty) {
            return CVal::b(v);
        }
        self.push_clean(v.clone(), CleanKind::Release(self.h(ty)), true);
        CVal {
            code: v,
            owned: true,
        }
    }

    /// Materialise a value into a plain (non-owning) variable so it can be referenced repeatedly.
    fn bind(&mut self, ty: TyId, v: &CVal) -> String {
        if is_simple(&v.code) {
            return v.code.clone();
        }
        let c = self.tg.ct(ty);
        self.decl(&c, "b", &v.code)
    }

    /// Declare a new variable of C type `c`, named after `prefix`, holding `init`.
    fn decl(&mut self, c: &str, prefix: &str, init: &str) -> String {
        let n = self.fresh(prefix);
        self.line(format!("{c} {n} = {init};"));
        n
    }

    /// Obtain an owned reference to the value (moving temporaries, retaining borrows).
    fn own(&mut self, v: CVal, ty: TyId) -> String {
        if !self.managed(ty) {
            return v.code;
        }
        if v.owned
            && let Some(c) = self
                .cleanup
                .iter_mut()
                .rev()
                .find(|c| c.var == v.code && c.temp && !c.moved)
        {
            c.moved = true;
            return v.code;
        }
        // a local at its last use hands its reference on
        if self.moving.remove(&v.code)
            && let Some(c) = (self.cleanup.iter_mut().rev()).find(|c| {
                c.var == v.code && !c.temp && !c.moved && matches!(c.kind, CleanKind::Release(_))
            })
        {
            c.moved = true;
            return v.code;
        }
        // a string literal is static, and its reference count is never changed
        if self.release && is_static_str(&v.code) {
            return v.code;
        }
        format!("rt_{}({})", self.h(ty), v.code)
    }

    /// Emit releases for all live entries above `height` (without popping them).
    fn unwind_to(&mut self, height: usize) {
        let codes: Vec<String> = (self.cleanup[height..].iter().rev())
            .filter(|c| !c.moved)
            .map(release_code)
            .collect();
        for code in codes {
            self.line(code);
        }
    }

    /// Release and pop temporaries above `height`, keeping variables.
    fn end_stmt(&mut self, height: usize) {
        let entries = self.cleanup.split_off(height);
        for c in entries.iter().rev().filter(|c| c.temp && !c.moved) {
            self.line(release_code(c));
        }
        self.cleanup.extend(entries.into_iter().filter(|c| !c.temp));
    }

    /// Release and pop everything above `height` (end of scope).
    fn end_scope(&mut self, height: usize) {
        self.unwind_to(height);
        self.cleanup.truncate(height);
    }

    // ------------------------------------------------------------ functions

    fn fn_proto(&mut self, i: FuncId, f: &Func) -> String {
        let ret = f.ret;
        let rc = self.tg.ret_ct(ret);
        self.tg.need(ret);
        let mut ps = if self.value_fns.contains(&i) {
            vec!["nc_env *env".to_string()]
        } else {
            vec![]
        };
        self.func = i;
        for &p in &f.params {
            let t = f.locals[p].ty;
            let c = self.ct(t);
            ps.push(format!("{c} {}", self.lname(p)));
        }
        // the checker ensures a `never` function cannot return
        let noreturn = if f.ret == NEVER { "[[noreturn]] " } else { "" };
        format!("{noreturn}static {rc} {}({})", self.fname(i), c_params(ps))
    }

    fn gen_fn(&mut self, i: FuncId, init_body: Option<(&str, Vec<&'p Stmt>)>) {
        let f = &self.p.funcs[i];
        self.func = i;
        self.body.clear();
        self.ind = 1;
        self.cleanup.clear();
        self.jumps.clear();
        self.dollar.clear();
        let mut proto = self.fn_proto(i, f);
        if self.c_main {
            let (params, init) = self.main_params();
            proto = format!("int main({params})");
            for l in init.lines() {
                self.body.line(l.to_string());
            }
        }
        let is_init = init_body.is_some();
        let stmts = match init_body {
            Some((name, b)) => {
                proto = proto.replacen(&self.fname(i), name, 1);
                b
            }
            None => f.body.stmts.iter().collect(),
        };
        // environment struct
        if !f.captures.is_empty() && !is_init {
            let en = self.env_name(i);
            let mut s = format!("struct {en} {{\n  nc_env h;\n");
            let mut drop = String::new();
            let parent = &self.p.funcs[f.parent.unwrap()];
            for (ci, cap) in f.captures.iter().enumerate() {
                let outer = &parent.locals[cap.outer];
                self.tg.need(outer.ty);
                let (c, release) = if cap.by_ref {
                    ("nc_cell *".to_string(), Some("nc_cell_release".to_string()))
                } else {
                    let c = format!("{} ", self.tg.ct(outer.ty));
                    (
                        c,
                        (self.managed(outer.ty)).then(|| format!("rl_{}", self.h(outer.ty))),
                    )
                };
                wl!(s, "  {c}c{ci}; /* {} */", outer.name);
                if let Some(r) = release {
                    wl!(drop, "  {r}(e->c{ci});");
                }
            }
            s.push_str("};\n");
            self.env_defs.push_str(&s);
            if drop.is_empty() {
                wl!(
                    self.env_defs,
                    "static void {en}_drop(nc_env *e_) {{ (void)e_; }}"
                );
            } else {
                wl!(
                    self.env_defs,
                    "static void {en}_drop(nc_env *e_) {{\n  struct {en} *e = (struct {en} *)e_;\n{drop}}}"
                );
            }
            self.line(format!("struct {en} *E = (struct {en} *)env;"));
        }
        if self.value_fns.contains(&i) && !is_init {
            self.line("(void)env;");
        }
        if let Some(sl) = f.self_local {
            let n = self.lname(sl);
            let fname = self.fname(i);
            self.line(format!("nc_fn {n} = {{(void *){fname}, env}};"));
            self.line(format!("(void){n};"));
        }
        let ret = f.ret;
        // self calls in tail position become a jump to the end of a loop around the body
        let (tail, replaced) = if self.c_main || is_init {
            (HashMap::new(), vec![])
        } else {
            tail_calls(i, f, &self.p.types)
        };
        self.tail = tail;
        let looped = !self.tail.is_empty();
        // parameters are borrowed from the caller, but the arguments of a tail call are owned
        // by this function until the next one replaces them or it returns
        self.tail_own = (f.params.iter().zip(replaced))
            .filter(|&(&p, r)| r && self.managed(f.locals[p].ty))
            .map(|(&p, _)| (p, self.h(f.locals[p].ty)))
            .collect();
        let h = self.cleanup.len();
        if !self.tail_own.is_empty() {
            self.line("bool tc_own = false;");
        }
        for (p, th) in self.tail_own.clone() {
            self.push_clean(self.lname(p), CleanKind::TailParam(th), false);
        }
        if looped {
            self.line("for (;;) {");
        } else if !is_init {
            // a tail call replaces the parameters a local could borrow from
            self.mark_borrows(&f.body.stmts);
        }
        self.stmts(stmts.into_iter());
        self.end_scope(h);
        // implicit return (falling off the end of C `main` returns 0)
        match self.p.types.kind(ret) {
            _ if self.c_main => {}
            TyKind::Void => {
                if looped {
                    self.line("return;");
                }
            }
            TyKind::ErrU(_) => {
                let c = self.tg.ct(ret);
                self.line(format!("return ({c}){{0}};"));
            }
            _ => self.line("unreachable();"),
        }
        if looped {
            self.line("tc:;");
            self.line("}");
        }
        let body_text = tidy::tidy(&self.body.take());
        let name = if is_init { "test initialiser" } else { &f.name };
        // the C name already carries the source name unless it had to be mangled
        if !self.c_main && (is_init || c_ident(name) != name) {
            wl!(self.funcs_out, "/* {} */", name.replace("*/", "* /"));
        }
        wl!(self.funcs_out, "{proto} {{\n{body_text}}}\n");
    }

    // ------------------------------------------------------------ variables

    fn var_access(&mut self, v: VarRef) -> String {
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
    fn declare(&mut self, v: VarRef, value: String) {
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

    /// Note the `let`s among `stmts`, a block's, whose locals borrow their value (release
    /// builds).
    fn mark_borrows(&mut self, stmts: &[Stmt]) {
        if self.release {
            for (k, s) in stmts.iter().enumerate() {
                if let SK::Let(Some(VarRef::Local(l)), e) = &s.kind
                    && self.borrows(*l, e, &stmts[k + 1..])
                {
                    self.borrowed.insert(std::ptr::from_ref(s));
                }
            }
        }
    }

    /// Statements in sequence. An array stays unique after a store into it, through the
    /// statements that cannot share it again (release builds).
    fn stmts<'s>(&mut self, stmts: impl Iterator<Item = &'s Stmt>) {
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

    /// The C names of the locals that statement `s` uses for the last time, handing their
    /// reference on (`let x = y`, `x = y`, `return y`, `break y`, or `y` as an item of a
    /// literal there, pushes included) instead of retaining it and releasing it at the end
    /// of the scope. Each is declared by one of the statements `before` it in its block, read
    /// once by `s` and not at all `after` it. `s` cannot jump between taking the reference
    /// and storing it, and the local is not boxed or captured.
    fn last_uses(&self, before: &[&Stmt], s: &Stmt, after: &[&Stmt]) -> HashSet<String> {
        let mut out = HashSet::new();
        let root = match &s.kind {
            SK::Let(_, e) | SK::Assign(Place::Var(_), e) => e,
            SK::Return(Some(e)) | SK::Break(_, Some(e)) => e,
            _ => return out,
        };
        if self.tail.contains_key(&std::ptr::from_ref(s)) || flow::has_nested_blocks(s) {
            return out;
        }
        let mut jumps = false;
        flow::visit_expr(root, &mut |x| jumps |= matches!(x.kind, EK::Try(_)));
        if jumps {
            return out;
        }
        let mut cands = vec![];
        moved_items(root, &mut cands);
        let f = &self.p.funcs[self.func];
        for l in cands {
            let loc = &f.locals[l];
            let declared = before
                .iter()
                .any(|b| matches!(b.kind, SK::Let(Some(VarRef::Local(x)), _) if x == l));
            let captured = (self.p.funcs.iter())
                .filter(|g| g.parent == Some(self.func))
                .any(|g| g.captures.iter().any(|c| c.outer == l));
            let v = VarRef::Local(l);
            let used = |st: &Stmt| {
                let w = crate::opt::util::Writes::of_stmt(st);
                let mut n = 0;
                flow::visit_stmt(st, &mut |x| {
                    n += matches!(x.kind, EK::Var(y) if y == v) as usize
                });
                n + w.vars.contains(&v) as usize
            };
            if declared
                && loc.kind == LocalKind::Normal
                && !loc.boxed
                && !captured
                && self.managed(loc.ty)
                && used(s) == 1
                && after.iter().all(|st| used(st) == 0)
            {
                out.insert(self.lname(l));
            }
        }
        out
    }

    /// Whether local `l`, declared with the value of `e` and in scope for `rest`, can borrow
    /// that value instead of retaining it. `e` reads a variable, or an element or field of
    /// one, which was declared before `l` and so outlives it, and which `rest` cannot change,
    /// so the value stays referenced by it. `l` is never assigned, boxed or captured, and code
    /// that keeps its value (a store, a call argument, a `return`) retains it as it does any
    /// variable's.
    fn borrows(&self, l: LocalId, e: &Expr, rest: &[Stmt]) -> bool {
        let loc = &self.p.funcs[self.func].locals[l];
        if loc.mutable || loc.kind != LocalKind::Normal || loc.boxed || !self.managed(e.ty) {
            return false;
        }
        let captured = (self.p.funcs.iter())
            .filter(|g| g.parent == Some(self.func))
            .any(|g| g.captures.iter().any(|c| c.outer == l));
        if captured {
            return false;
        }
        fn root(p: &Program, e: &Expr) -> Option<VarRef> {
            match &e.kind {
                EK::Var(v) => Some(*v),
                EK::Unchecked(x) | EK::Field(x, _) | EK::TupleIndex(x, _) => root(p, x),
                EK::Index(b, _)
                    if matches!(
                        p.types.kind(p.types.base(b.ty)),
                        TyKind::Array(_) | TyKind::Fixed(..)
                    ) =>
                {
                    root(p, b)
                }
                _ => None,
            }
        }
        let Some(a) = root(self.p, e) else {
            return false;
        };
        let shared = match a {
            VarRef::Local(x) => !self.p.funcs[self.func].locals[x].unshared(),
            VarRef::Global(_) => true,
        };
        let w = crate::opt::util::Writes::of_stmts(rest);
        !w.vars.contains(&a) && !(shared && w.calls)
    }

    fn block(&mut self, b: &Block) {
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

    /// The runtime function making variable `v`'s array or map unique (copy-on-write).
    fn unique_fn(&self, v: VarRef) -> Option<&'static str> {
        match self
            .p
            .types
            .kind(self.p.types.base(self.p.var_ty(self.func, v)))
        {
            TyKind::Array(_) | TyKind::Fixed(..) => Some("nc_arr_unique"),
            TyKind::Map(..) => Some("nc_map_unique"),
            _ => None,
        }
    }

    /// The arrays and maps a loop stores elements into whose copy-on-write check can be made once,
    /// before the loop: a copy that is never written is not observable, and nothing in the
    /// loop can share the array again. It is only indexed, sliced, measured and iterated
    /// there, never read whole or assigned, it is declared outside the loop, and when it is a
    /// global or a shared local, the loop calls nothing. Checking uniqueness is an atomic
    /// acquire load, which on every iteration keeps the CPU from overlapping iterations.
    fn unique_in_loop(&self, s: &Stmt) -> Vec<VarRef> {
        let mut stores = Vec::new();
        flow::visit_stmts(s, &mut |s| {
            if let Some(v) = stores_into(s)
                && !stores.contains(&v)
            {
                stores.push(v);
            }
        });
        self.keep_unique(s, stores)
    }

    /// The arrays among `vs` that `s` cannot share: it only indexes, slices, measures and
    /// iterates them, stores elements into them or pushes onto them, and when one is a global
    /// or a shared local, it calls nothing. One that is unique before `s` still is after it.
    fn keep_unique(&self, s: &Stmt, mut vs: Vec<VarRef>) -> Vec<VarRef> {
        let mut bad = HashSet::new();
        let mut appends: HashMap<VarRef, usize> = HashMap::new();
        flow::visit_stmts(s, &mut |s| match &s.kind {
            SK::Assign(Place::Var(v), e) if pushes_onto(*v, e) => {
                *appends.entry(*v).or_default() += 1;
            }
            SK::Assign(Place::Var(v), _) | SK::Let(Some(v), _) => {
                bad.insert(*v);
            }
            SK::Destructure(ts, _) => bad.extend(ts.iter().filter_map(|t| t.0)),
            _ => {}
        });
        vs.retain(|v| !bad.contains(v) && self.unique_fn(*v).is_some());
        if vs.is_empty() {
            return vs;
        }
        let calls = crate::opt::util::Writes::of_stmt(s).calls;
        // reads that cannot share the array
        let mut reads: HashMap<VarRef, (usize, usize)> = HashMap::new();
        flow::visit_stmt(s, &mut |e| match &e.kind {
            EK::Var(v) => reads.entry(*v).or_default().0 += 1,
            EK::Index(b, _) | EK::Slice(b, _, _) | EK::Len(b) => {
                if let EK::Var(v) = b.kind {
                    reads.entry(v).or_default().1 += 1;
                }
            }
            _ => {}
        });
        flow::visit_stmts(s, &mut |s| {
            if let SK::For { iter, .. } = &s.kind
                && let EK::Var(v) = iter.kind
            {
                reads.entry(v).or_default().1 += 1;
            }
        });
        vs.retain(|v| {
            let (all, ok) = reads.get(v).copied().unwrap_or_default();
            let ok = ok + appends.get(v).copied().unwrap_or(0);
            let shared = match v {
                VarRef::Local(l) => !self.p.funcs[self.func].locals[*l].unshared(),
                VarRef::Global(_) => true,
            };
            all == ok && !(shared && calls)
        });
        vs
    }

    fn stmt_kind(&mut self, s: &Stmt, h: usize) {
        match &s.kind {
            SK::Let(v, e) => {
                let val = self.expr(e);
                if let Some(var) = *v
                    && e.ty != NEVER
                {
                    if let TyKind::Mutex(inner) = *self.p.types.kind(self.p.var_ty(self.func, var))
                        && !matches!(self.p.types.kind(e.ty), TyKind::Mutex(_))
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
            }
            SK::Destructure(targets, e) => {
                let val = self.expr(e);
                let tv = self.bind(e.ty, &val);
                let TyKind::Tuple(elems) = self.p.types.kind(e.ty) else {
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
            SK::Return(v) => {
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
            } => {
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
                        let kt = self.local(*var).ty;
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
                let vn = self.lname(*var);
                if matches!(kind, ForKind::Index) && !self.local(*var).mutable {
                    // the index is the loop variable itself
                    self.line(format!("for (uint64_t {vn} = 0; {vn} < {n}; {vn}++) {{"));
                } else {
                    self.line(format!("for (uint64_t {i} = 0; {i} < {n}; {i}++) {{"));
                    self.line(format!("{vc} {vn} = {vval};"));
                    self.line(format!("(void){vn};"));
                }
                let (brk, cont) = self.jump(*id, h, Some(self.cleanup.len()), None);
                self.block(body);
                self.line(format!("{cont}:;"));
                self.line("}");
                self.end_scope(h);
                self.line("}");
                self.line(format!("{brk}:;"));
            }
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
    fn store(&mut self, r: Option<&str>, v: CVal, ty: TyId) {
        if let Some(r) = r {
            let o = self.own(v, ty);
            self.line(format!("{r} = {o};"));
        }
    }

    /// Return the error `err` (an owned string) from the current function.
    fn return_err(&mut self, err: &str) {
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
    fn jump(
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
        let w = crate::opt::util::Writes::of_expr(r);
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
            Place::TupleIndex(b, i) => match self.p.types.kind(self.place_ty(b)) {
                TyKind::Tuple(ts) => ts[*i],
                _ => unreachable!(),
            },
            Place::Index(b, _, _) => elem_of(&self.p.types, self.place_ty(b)).unwrap(),
        }
    }

    /// Field `i` (name and type) of the struct at place `b`.
    fn place_field(&self, b: &Place, i: usize) -> &(String, TyId) {
        &self.p.types.struct_def(self.place_ty(b)).unwrap().fields[i]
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
                if let TyKind::Map(k, _) = *self.p.types.kind(t) {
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
    fn bounds_check(&mut self, i: &str, len: &str, loc: &str, what: &str) -> String {
        let i = self.simple_u64(i, "ix");
        self.line(format!(
            "if ({i} >= (uint64_t){len}) nc_panic(\"{what} out of bounds\", {loc});"
        ));
        i
    }

    /// `code`, a `uint64_t`, as a name or literal: held in a new variable when it is not one.
    fn simple_u64(&mut self, code: &str, prefix: &str) -> String {
        if is_simple(code) {
            code.to_string()
        } else {
            self.decl("uint64_t", prefix, code)
        }
    }

    /// An index into a sequence of length `len`, where `$` is the last index.
    fn dollar_index(&mut self, len: String, idx: &Expr) -> String {
        let loc = self.loc(idx.span);
        self.dollar.push((len, loc));
        let i = self.index_value(idx);
        self.dollar.pop();
        i
    }

    /// Owned values of expressions (for aggregate initialisers).
    fn owned_all(&mut self, items: &[Expr]) -> Vec<String> {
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
    fn operands(&mut self, items: &[&Expr]) -> Vec<CVal> {
        use crate::opt::util::Writes;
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
    fn pin(&mut self, e: &Expr, v: CVal, w: &crate::opt::util::Writes) -> CVal {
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
    fn may_change(&self, e: &Expr, w: &crate::opt::util::Writes) -> bool {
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
    fn index_value(&mut self, idx: &Expr) -> String {
        let v = self.expr(idx);
        if idx.ty == INT {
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

    // ------------------------------------------------------------ expressions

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

    fn expr(&mut self, e: &Expr) -> CVal {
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
                // everything is known at compile time: write the finished text directly
                let mut text: String = args.iter().map(|a| lit_text(a).unwrap()).collect();
                if *nl {
                    text.push('\n');
                }
                if !text.is_empty() {
                    let lit = c_escape_bytes(text.as_bytes());
                    if *to == PrintTo::Stderr {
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
            EK::Index(b, idx) => {
                let bv = self.expr(b);
                let bv = self.pin(b, bv, &crate::opt::util::Writes::of_expr(idx));
                let bn = self.bind(b.ty, &bv);
                let ec = self.ct(ty);
                let loc = self.loc(e.span);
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
            EK::Slice(b, lo, hi) => {
                let bv = self.expr(b);
                let mut w = crate::opt::util::Writes::of_expr(lo);
                w.add_expr(hi);
                let bv = self.pin(b, bv, &w);
                let bn = self.bind(b.ty, &bv);
                let len = self.len_field(b.ty);
                let loc = self.loc(e.span);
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
            EK::Map(entries) => {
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
                    let kv = self.expr(ke);
                    let vv = self.expr(ve);
                    let vo = self.own(vv, v);
                    self.line(format!(
                        "{{ {kc} k_ = {}; {vc} v_ = {vo}; nc_map_set(&{}, &k_, &v_); }}",
                        kv.code, m.code
                    ));
                }
                m
            }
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
            EK::Embed(bytes, path) => {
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

    /// Declare a new string builder holding the string forms of `parts`.
    fn new_sb(&mut self, parts: &[Expr]) -> String {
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
    fn print_direct(&mut self, to: PrintTo, nl: bool, args: &[Expr]) -> bool {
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
    fn str_of(&mut self, ty: TyId, code: &str) -> CVal {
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
            Callee::Value(f) => match self.p.types.kind(f.ty) {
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
        let TyKind::Fut(rt) = *self.p.types.kind(ty) else {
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

    fn binary(&mut self, op: BinOp, a: &Expr, b: &Expr, ty: TyId, span: Span) -> CVal {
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
            Eq | Ne if self.is_prim(a.ty) => format!("({})", self.eq_code(a.ty, &x, &y, op == Ne)),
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
                    TyKind::Str if a.ty == CHAR => format!("nc_str_has_char({y}, {x})"),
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
    fn unchecked(&mut self, e: &Expr) -> CVal {
        let ints = |t: TyId| matches!(t, INT | UINT | BYTE);
        match &e.kind {
            EK::Binary(
                op @ (BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod),
                a,
                b,
            ) if ints(self.p.types.base(a.ty)) => {
                let x = self.expr(a).code;
                let y = self.expr(b).code;
                let x = typed_int(x, a.ty, &self.p.types);
                let y = typed_int(y, b.ty, &self.p.types);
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
    fn eq_code(&mut self, t: TyId, x: &str, y: &str, ne: bool) -> String {
        if self.is_prim(t) {
            format!("{x} {} {y}", if ne { "!=" } else { "==" })
        } else {
            self.tg.need(t);
            format!("{}eq_{}({x}, {y})", if ne { "!" } else { "" }, self.h(t))
        }
    }

    fn is_prim(&self, t: TyId) -> bool {
        let b = self.p.types.base(t);
        matches!(b, BOOL | BYTE | INT | UINT | FLOAT | CHAR)
            || matches!(self.p.types.kind(b), TyKind::Enum(_)) && !self.p.types.enum_has_payload(b)
    }

    fn cast(&mut self, x: &Expr, to: TyId, span: Span) -> CVal {
        let v = self.expr(x);
        let from = self.p.types.base(x.ty);
        let loc = self.loc(span);
        let tk = self.p.types.kind(to);
        if to == STR {
            return self.str_of(x.ty, &v.code);
        }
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

    // ------------------------------------------------------------ control-flow expressions

    fn result_var(&mut self, ty: TyId) -> Option<String> {
        if ty == VOID || ty == NEVER {
            return None;
        }
        let c = self.ct(ty);
        Some(self.decl(&c, "res", "{0}"))
    }

    fn finish_result(&mut self, r: Option<String>, ty: TyId) -> CVal {
        match r {
            Some(r) => self.owned_temp(r, ty),
            None => CVal::b("(nc_void)0"),
        }
    }

    fn if_expr(&mut self, i: &If, ty: TyId) -> CVal {
        let r = self.result_var(ty);
        let h = self.cleanup.len();
        let (end, _) = self.jump(i.id, h, None, r.clone().map(|r| (r, ty)));
        self.line("{");
        let scrut = match &i.scrutinee {
            Some(s) => {
                let v = self.expr(s);
                Some((self.bind(s.ty, &v), s.ty))
            }
            None => None,
        };
        for (ai, arm) in i.arms.iter().enumerate() {
            let next = self.fresh("arm");
            let body_lbl = self.fresh("body");
            self.line("{");
            let ha = self.cleanup.len();
            let n = arm.patterns.len();
            for (k, p) in arm.patterns.iter().enumerate() {
                let fail = if k + 1 == n {
                    next.clone()
                } else {
                    format!("{body_lbl}_alt{k}")
                };
                // The checker proved the `if` exhaustive, so when control reaches the last
                // pattern it matches; patterns that match everything need no test either.
                let last = ai + 1 == i.arms.len() && k + 1 == n;
                if last || (scrut.is_some() && irrefutable(p)) {
                    if n > 1 && k + 1 < n {
                        self.line(format!("goto {body_lbl};"));
                        self.line(format!("{body_lbl}_alt{k}:;"));
                    }
                    continue;
                }
                let hp = self.cleanup.len();
                match (p, &scrut) {
                    (Pat::Cond(c), _) => {
                        let v = self.expr(c);
                        if self.cleanup.len() == hp {
                            self.line(format!("if ({}) goto {fail};", negate(&v.code)));
                        } else {
                            let cv = self.decl("bool", "c", &v.code);
                            self.end_stmt(hp);
                            self.line(format!("if (!{cv}) goto {fail};"));
                        }
                    }
                    (_, Some((sv, st))) if let Some(fails) = self.pat_fails(p, sv, *st) => {
                        if !fails.is_empty() {
                            self.line(format!("if ({}) goto {fail};", fails.join(" || ")));
                        }
                    }
                    (_, Some((sv, st))) => {
                        self.line("{");
                        let ok = self.decl("bool", "ok", "true");
                        self.pat_test(p, sv, *st, &ok);
                        self.end_stmt(hp);
                        self.line(format!("if (!{ok}) goto {fail};"));
                        self.line("}");
                    }
                    (Pat::Wild, None) => {}
                    _ => unreachable!(),
                }
                if n > 1 {
                    self.line(format!("goto {body_lbl};"));
                    if k + 1 < n {
                        self.line(format!("{body_lbl}_alt{k}:;"));
                    }
                }
            }
            if n > 1 {
                self.line(format!("{body_lbl}:;"));
            }
            // bindings
            if let Some((sv, st)) = &scrut {
                for p in &arm.patterns {
                    self.pat_bind(p, sv, *st);
                }
            }
            self.block(&arm.body);
            self.end_scope(ha);
            self.line(format!("goto {end};"));
            self.line("}");
            self.line(format!("{next}:;"));
        }
        // exhaustive: unreachable, but keep C happy
        self.line("unreachable();");
        self.end_scope(h);
        self.line("}");
        self.line(format!("{end}:;"));
        self.finish_result(r, ty)
    }

    /// The test for the pattern as a list of C comparisons any of which holds when it does not
    /// match the subject `sv`, in evaluation order; `None` when a value in it needs statements
    /// to compute.
    fn pat_fails(&mut self, p: &Pat, sv: &str, st: TyId) -> Option<Vec<String>> {
        let st = self.p.types.base(st);
        match p {
            Pat::Wild | Pat::Bind(_) => return Some(vec![]),
            Pat::Cond(_) => unreachable!(),
            Pat::Value(e) => {
                // computing anything else may emit statements, which must run only once the
                // earlier parts of the pattern have matched
                if !is_plain_value(e) {
                    return None;
                }
                let (out, clean) = (self.body.len(), self.cleanup.len());
                let v = self.expr(e);
                debug_assert!(self.body.len() == out && self.cleanup.len() == clean);
                return Some(vec![self.eq_code(st, sv, &v.code, true)]);
            }
            _ => {}
        }
        let shape = self.pat_shape(p, sv, st);
        let mut conds: Vec<String> = shape
            .map(|(a, b)| format!("{a} != {b}"))
            .into_iter()
            .collect();
        for (sp, ssv, sty) in self.pat_parts(p, sv, st) {
            conds.extend(self.pat_fails(sp, &ssv, sty)?);
        }
        Some(conds)
    }

    /// Emit code clearing `ok` when the pattern does not match the subject `sv`.
    fn pat_test(&mut self, p: &Pat, sv: &str, st: TyId, ok: &str) {
        let st = self.p.types.base(st);
        match p {
            Pat::Wild | Pat::Bind(_) => return,
            Pat::Cond(_) => unreachable!(),
            Pat::Value(e) => {
                self.line(format!("if ({ok}) {{"));
                let v = self.expr(e);
                let eq = self.eq_code(st, sv, &v.code, false);
                self.line(format!("{ok} = {eq};"));
                self.line("}");
                return;
            }
            _ => {}
        }
        if let Some((a, b)) = self.pat_shape(p, sv, st) {
            self.line(format!("if ({a} != {b}) {ok} = false;"));
        }
        for (sp, ssv, sty) in self.pat_parts(p, sv, st) {
            if matches!(sp, Pat::Wild | Pat::Bind(_)) {
                continue;
            }
            self.line(format!("if ({ok}) {{"));
            self.pat_test(sp, &ssv, sty, ok);
            self.line("}");
        }
    }

    /// The test an array or variant pattern makes on the subject `sv` itself, before testing its
    /// parts: that the two sides are equal.
    fn pat_shape(&self, p: &Pat, sv: &str, st: TyId) -> Option<(String, String)> {
        match p {
            Pat::Array(ps) if matches!(self.p.types.kind(st), TyKind::Array(_)) => {
                Some((format!("{sv}->len"), ps.len().to_string()))
            }
            Pat::Variant(idx, _) if !self.p.types.enum_has_payload(st) => {
                Some((sv.to_string(), idx.to_string()))
            }
            Pat::Variant(idx, _) => Some((format!("{sv}->tag"), idx.to_string())),
            _ => None,
        }
    }

    fn pat_bind(&mut self, p: &Pat, sv: &str, st: TyId) {
        if let Pat::Bind(l) = p {
            let ty = self.local(*l).ty;
            let o = self.own(CVal::b(sv.to_string()), ty);
            self.declare(VarRef::Local(*l), o);
            return;
        }
        let st = self.p.types.base(st);
        for (sp, ssv, sty) in self.pat_parts(p, sv, st) {
            self.pat_bind(sp, &ssv, sty);
        }
    }

    /// The sub-patterns of a tuple, struct, array or variant pattern on the subject `sv` (of
    /// base type `st`), each with its part of the subject and that part's type.
    fn pat_parts<'a>(&mut self, p: &'a Pat, sv: &str, st: TyId) -> Vec<(&'a Pat, String, TyId)> {
        let types = &self.p.types;
        match p {
            Pat::Tuple(ps) => {
                let TyKind::Tuple(ts) = types.kind(st) else {
                    unreachable!()
                };
                (ps.iter().zip(ts).enumerate())
                    .map(|(k, (sp, t))| (sp, format!("({sv}).f{k}"), *t))
                    .collect()
            }
            Pat::Struct(ps) => (ps.iter().zip(&types.struct_def(st).unwrap().fields))
                .map(|(sp, (name, t))| (sp, format!("({sv}).{}", field_name(name)), *t))
                .collect(),
            Pat::Array(ps) => {
                let et = types.elem(st).unwrap();
                let ec = self.tg.ct(et);
                (ps.iter().enumerate())
                    .map(|(k, sp)| (sp, format!("(({ec} *){sv}->data)[{k}]"), et))
                    .collect()
            }
            Pat::Variant(idx, ps) if !ps.is_empty() => {
                let payload = &types.enum_def(st).unwrap().variants[*idx].1;
                (ps.iter().zip(payload).enumerate())
                    .map(|(k, (sp, t))| (sp, format!("{sv}->u.v{idx}.p{k}"), *t))
                    .collect()
            }
            _ => vec![],
        }
    }

    fn else_expr(&mut self, o: &Expr, fb: &Fallback, ty: TyId) -> CVal {
        let ov = self.expr(o);
        let on = self.bind(o.ty, &ov);
        let r = self.result_var(ty);
        let boxed = self.p.types.opt_boxed(self.p.types.base(o.ty));
        let (has, val) = if boxed {
            let ic = self.tg.ct(ty);
            (format!("({on} != NULL)"), format!("(*({ic} *){on}->val)"))
        } else {
            (format!("{on}.has"), format!("{on}.val"))
        };
        self.line(format!("if ({has}) {{"));
        self.store(r.as_deref(), CVal::b(val), ty);
        self.line("} else {");
        let h = self.cleanup.len();
        match fb {
            Fallback::Expr(x) => {
                let v = self.expr(x);
                if x.ty != NEVER {
                    self.store(r.as_deref(), v, ty);
                }
                self.end_stmt(h);
            }
            Fallback::Block(b, id) => {
                let (end, _) = self.jump(*id, h, None, r.clone().map(|r| (r, ty)));
                self.block(b);
                self.line(format!("{end}:;"));
            }
        }
        self.line("}");
        self.finish_result(r, ty)
    }

    fn catch_expr(
        &mut self,
        x: &Expr,
        local: Option<LocalId>,
        b: &Block,
        id: JumpId,
        ty: TyId,
    ) -> CVal {
        let xv = self.expr(x);
        let xn = self.bind(x.ty, &xv);
        let r = self.result_var(ty);
        self.line(format!("if ({xn}.err) {{"));
        let h = self.cleanup.len();
        if let Some(l) = local {
            self.declare(VarRef::Local(l), format!("nc_str_rt({xn}.err)"));
        }
        let (end, _) = self.jump(id, h, None, r.clone().map(|r| (r, ty)));
        self.block(b);
        self.end_scope(h);
        self.line(format!("goto {end};"));
        self.line("}");
        self.store(r.as_deref(), CVal::b(format!("{xn}.val")), ty);
        self.line(format!("{end}:;"));
        self.finish_result(r, ty)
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
fn typed_int(code: String, ty: TyId, types: &Types) -> String {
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

/// The negation of the C condition `c`.
fn negate(c: &str) -> String {
    if wrapped(c) {
        format!("!{c}")
    } else {
        format!("!({c})")
    }
}

/// Whether `c` is a single parenthesised expression or a plain name.
fn wrapped(c: &str) -> bool {
    if is_simple(c) {
        return true;
    }
    let Some(inner) = c.strip_prefix('(').and_then(|c| c.strip_suffix(')')) else {
        return false;
    };
    // the opening parenthesis must close only at the very end
    let mut depth = 0i32;
    for b in inner.bytes() {
        match b {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            b'"' | b'\'' => return false,
            _ => {}
        }
    }
    depth == 0
}

/// Whether the expression compiles to a C expression without emitting statements.
fn is_plain_value(e: &Expr) -> bool {
    match &e.kind {
        EK::Lit(_) | EK::None | EK::Var(_) => true,
        EK::Unary(_, x) => matches!(x.kind, EK::Lit(_)),
        _ => false,
    }
}

/// Whether the pattern matches every value of its type.
fn irrefutable(p: &Pat) -> bool {
    match p {
        Pat::Wild | Pat::Bind(_) => true,
        Pat::Tuple(ps) | Pat::Struct(ps) => ps.iter().all(irrefutable),
        Pat::Value(_) | Pat::Cond(_) | Pat::Array(_) | Pat::Variant(..) => false,
    }
}

fn is_simple(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(crate::lexer::is_ident_byte)
}

/// Whether `s` is a C identifier.
fn is_ident(s: &str) -> bool {
    is_simple(s) && !s.as_bytes()[0].is_ascii_digit()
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

/// The printed text of a literal argument, if it is one.
fn lit_text(e: &Expr) -> Option<String> {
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

/// Whether the line includes `nc.h` or `nc_gen.h`, whose contents the generated C already has.
fn is_nc_include(l: &str) -> bool {
    include_target(l).is_some_and(|t| t == "\"nc.h\"" || t == "\"nc_gen.h\"")
}

/// What an `#include` line names, quotes or brackets included.
fn include_target(l: &str) -> Option<&str> {
    let rest = l.trim_start().strip_prefix('#')?.trim_start();
    Some(rest.strip_prefix("include")?.trim())
}

/// Whether the C source includes a header of its own (`#include "..."` other than NC's).
fn local_includes(src: &str) -> bool {
    src.lines()
        .any(|l| include_target(l).is_some_and(|t| t.starts_with('"')) && !is_nc_include(l))
}

/// The identifiers in C source (and some words from its comments and strings, which only
/// keep a little more of the runtime).
pub(super) fn idents(src: &str) -> impl Iterator<Item = &str> {
    src.split(|c: char| !(c == '_' || c.is_ascii_alphanumeric()))
        .filter(|w| w.starts_with(|c: char| c == '_' || c.is_ascii_alphabetic()))
}

fn release_code(c: &Clean) -> String {
    match c.kind {
        CleanKind::Raw(f) => format!("{f}({});", c.var),
        CleanKind::Release(h) => format!("rl_{h}({});", c.var),
        CleanKind::Unlock => format!("pthread_mutex_unlock(&{}->mu);", c.var),
        CleanKind::TailParam(h) => tail_release(&c.var, h),
    }
}

/// Release the parameter `var` (of helper id `h`) if a tail call made the function own it.
fn tail_release(var: &str, h: TyId) -> String {
    format!("if (tc_own) rl_{h}({var});")
}

/// The statements of function `fid` that call it in tail position, with the call's arguments:
/// their result, or their lack of one, is what the function returns, so the call can reuse the
/// frame. Calls inside a `lock` are left alone, since the lock must be held during them.
/// Also returns, for each parameter, whether some tail call passes it a new value.
fn tail_calls<'a>(fid: FuncId, f: &'a Func, types: &Types) -> (TailMap<'a>, Vec<bool>) {
    let (throws, void) = match types.kind(f.ret) {
        TyKind::ErrU(i) => (true, *i == VOID),
        _ => (false, f.ret == VOID),
    };
    let mut scan = TailScan {
        fid,
        f,
        throws,
        void,
        ifs: vec![],
        out: HashMap::new(),
        replaced: vec![false; f.params.len()],
    };
    scan.block(&f.body, true);
    (scan.out, scan.replaced)
}

/// Tail statements (see `tail_calls`) and the arguments of their self calls.
type TailMap<'a> = HashMap<*const Stmt, &'a [Expr]>;

struct TailScan<'a> {
    fid: FuncId,
    f: &'a Func,
    /// the function can throw, so its tail calls are `try`'d
    throws: bool,
    /// the function returns nothing (besides perhaps an error)
    void: bool,
    /// the `if`s whose value is returned
    ifs: Vec<JumpId>,
    out: TailMap<'a>,
    /// per parameter: some tail call passes it something other than itself
    replaced: Vec<bool>,
}

impl<'a> TailScan<'a> {
    /// The arguments of a self call, wrapped in `try` exactly when the function can throw.
    fn self_call<'e>(&self, e: &'e Expr) -> Option<&'e [Expr]> {
        let call = match &e.kind {
            EK::Try(x) if self.throws => x,
            _ if self.throws => return None,
            _ => e,
        };
        let EK::Call(c, args) = &call.kind else {
            return None;
        };
        let me = match c {
            Callee::Direct(g) => *g == self.fid,
            Callee::Value(v) => {
                matches!(v.kind, EK::Var(VarRef::Local(l)) if Some(l) == self.f.self_local)
            }
            Callee::Extern(_) => false,
        };
        (me && args.iter().all(|a| a.ty != NEVER)).then_some(args)
    }

    /// `tail`: the block's last statement is in tail position.
    fn block(&mut self, b: &'a Block, tail: bool) {
        for (k, s) in b.stmts.iter().enumerate() {
            let last = tail && k + 1 == b.stmts.len();
            // the value the function returns after this statement, if it is in tail position
            let returned = match &s.kind {
                SK::Return(Some(e)) => Some(e),
                SK::Break(id, Some(e)) if self.ifs.contains(id) => Some(e),
                // the result is discarded, then the function returns: only when there is none
                SK::Expr(e) if last && self.void || self.f.ret == NEVER => Some(e),
                _ => None,
            };
            if let Some(args) = returned.and_then(|e| self.self_call(e)) {
                for (r, (a, &p)) in self
                    .replaced
                    .iter_mut()
                    .zip(args.iter().zip(&self.f.params))
                {
                    *r |= !matches!(a.kind, EK::Var(VarRef::Local(l)) if l == p);
                }
                self.out.insert(std::ptr::from_ref(s), args);
                continue;
            }
            // a returned `if`: its `break`s with a value are in tail position
            let returned_if = match returned.map(|e| &e.kind) {
                Some(EK::If(i)) => Some(i),
                _ => None,
            };
            let stmt_if = match &s.kind {
                SK::Expr(Expr {
                    kind: EK::If(i), ..
                }) => Some(i),
                _ => None,
            };
            if let Some(i) = returned_if.or(stmt_if) {
                let n = self.ifs.len();
                self.ifs.extend(returned_if.map(|i| i.id));
                for arm in &i.arms {
                    self.block(&arm.body, last);
                }
                self.ifs.truncate(n);
                continue;
            }
            match &s.kind {
                SK::Block(b) => self.block(b, last),
                SK::While { body, .. } | SK::For { body, .. } => self.block(body, false),
                _ => {}
            }
        }
    }
}

/// A C parameter list: `void` when there are none.
fn c_params(ps: Vec<String>) -> String {
    if ps.is_empty() {
        "void".into()
    } else {
        ps.join(", ")
    }
}

/// Whether `code` is a string literal, `(&ls3)` (see `lit_str`).
fn is_static_str(code: &str) -> bool {
    code.strip_prefix("(&ls")
        .and_then(|c| c.strip_suffix(')'))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// The variable `s` stores an element into (`v[i] = e`) or pushes onto (`v = v <> [..]`, see
/// `append_in_place`, which reads `v` only to push onto it).
fn stores_into(s: &Stmt) -> Option<VarRef> {
    match &s.kind {
        SK::Assign(Place::Var(v), e) if pushes_onto(*v, e) => Some(*v),
        SK::Assign(Place::Index(b, _, _), _) => match **b {
            Place::Var(v) => Some(v),
            _ => None,
        },
        _ => None,
    }
}

/// Whether `e`, assigned to `v`, is `v <> [..]` with a non-empty literal that does not read
/// `v` whole: the statement pushes onto `v` and leaves it as unique as it was.
fn pushes_onto(v: VarRef, e: &Expr) -> bool {
    let EK::Binary(BinOp::Concat, l, r) = &e.kind else {
        return false;
    };
    let EK::Array(items) = &r.kind else {
        return false;
    };
    matches!(l.kind, EK::Var(x) if x == v) && !items.is_empty()
}

/// The locals read at positions of `e` whose value `e` takes over: `e` itself, the items of a
/// literal, and those of an array literal pushed onto an array (`a <> [..]`).
fn moved_items(e: &Expr, out: &mut Vec<LocalId>) {
    match &e.kind {
        EK::Var(VarRef::Local(l)) => out.push(*l),
        EK::Array(xs) | EK::Tuple(xs) | EK::Struct(xs) | EK::Variant(_, xs) => {
            xs.iter().for_each(|x| moved_items(x, out));
        }
        EK::Some(x) | EK::Retype(x) => moved_items(x, out),
        EK::Binary(BinOp::Concat, _, r) if matches!(r.kind, EK::Array(_)) => moved_items(r, out),
        _ => {}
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
