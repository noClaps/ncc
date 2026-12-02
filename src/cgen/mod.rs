//! C backend: lowers the typed IR into a single C23 translation unit.
//!
//! Ownership discipline: every managed value stored in a variable holds one reference.
//! Expressions yield either *borrowed* C expressions or *owned* temporaries that are
//! registered on the cleanup stack and released at the end of the enclosing statement
//! unless moved. Function arguments are borrowed; return values are owned.

/// `write!` / `writeln!` into a `String`, which cannot fail.
macro_rules! w { ($($a:tt)*) => { write!($($a)*).unwrap() } }
macro_rules! wl { ($($a:tt)*) => { writeln!($($a)*).unwrap() } }

mod analysis;
mod body;
mod expr;
mod fmt;
mod ops;
mod pat;
mod prune;
mod stmt;
mod tidy;
mod types;

use std::collections::{HashMap, HashSet};
use std::fmt::Write;

use crate::check::flow;
use crate::diag::{SourceMap, Span};
use crate::tir::*;
use crate::types::*;
use analysis::{TailMap, tail_calls};
use types::{TypeGen, c_escape_str, c_ident};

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

pub(super) struct CVal {
    pub(super) code: String,
    pub(super) owned: bool,
}

impl CVal {
    pub(super) fn b(code: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            owned: false,
        }
    }
}

#[derive(Clone)]
pub(super) enum CleanKind {
    /// `rl_<helper id>`
    Release(TyId),
    /// a raw runtime object, released by the named function (`nc_cell_release`, ...)
    Raw(&'static str),
    Unlock,
    /// a parameter owned only after a tail call has replaced it (see `tail_call`)
    TailParam(TyId),
}

#[derive(Clone)]
pub(super) struct Clean {
    pub(super) var: String,
    pub(super) kind: CleanKind,
    pub(super) temp: bool,
    pub(super) moved: bool,
}

#[derive(Clone)]
pub(super) struct JumpInfo {
    /// cleanup height to unwind to when breaking
    pub(super) height: usize,
    pub(super) brk: String,
    /// for loops: continue label and cleanup height of the body
    pub(super) cont: Option<(String, usize)>,
    /// result variable for value contexts
    pub(super) result: Option<(String, TyId)>,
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
    /// locals of `self.func` captured by nested closures
    captured: HashSet<LocalId>,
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
        captured: HashSet::new(),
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

    pub(super) fn fname(&self, f: FuncId) -> String {
        format!("f{f}_{}", c_ident(&self.p.funcs[f].name))
    }
    pub(super) fn gname(&self, g: GlobalId) -> String {
        format!("g{g}_{}", c_ident(&self.p.globals[g].name))
    }
    pub(super) fn local(&self, l: LocalId) -> &Local {
        &self.p.funcs[self.func].locals[l]
    }
    pub(super) fn lname(&self, l: LocalId) -> String {
        format!("v{l}_{}", c_ident(&self.local(l).name))
    }
    pub(super) fn env_name(&self, f: FuncId) -> String {
        format!("nc_env_{}", self.fname(f))
    }

    /// The source location of a span as a C string literal.
    pub(super) fn loc(&self, span: Span) -> String {
        format!("\"{}\"", c_escape_str(&self.sm.location(span)))
    }

    // ------------------------------------------------------------ output helpers

    /// Write a line, indenting the lines of the blocks it opens or closes.
    pub(super) fn line(&mut self, s: impl AsRef<str>) {
        let s = s.as_ref();
        if s.starts_with('}') {
            self.ind -= 1;
        }
        self.body.line(format!("{}{s}", "  ".repeat(self.ind)));
        if s.ends_with('{') {
            self.ind += 1;
        }
    }

    pub(super) fn fresh(&mut self, prefix: &str) -> String {
        self.tmp += 1;
        format!("{prefix}{}", self.tmp)
    }

    /// The field holding the length of a string (in scalars) or array.
    pub(super) fn len_field(&self, t: TyId) -> &'static str {
        if self.h(t) == STR { "clen" } else { "len" }
    }

    pub(super) fn managed(&self, t: TyId) -> bool {
        self.p.types.is_managed(t)
    }
    pub(super) fn h(&self, t: TyId) -> TyId {
        self.p.types.base(t)
    }

    /// The C type of `t`, making sure it is declared.
    pub(super) fn ct(&mut self, t: TyId) -> String {
        self.tg.need(t);
        self.tg.ct(t)
    }

    pub(super) fn push_clean(&mut self, var: String, kind: CleanKind, temp: bool) {
        self.cleanup.push(Clean {
            var,
            kind,
            temp,
            moved: false,
        });
    }

    /// Declare a temporary holding an owned value.
    pub(super) fn temp(&mut self, ty: TyId, init: &str) -> CVal {
        let c = self.ct(ty);
        let v = self.decl(&c, "t", init);
        self.owned_temp(v, ty)
    }

    /// An owned value: in a temporary when it needs releasing, otherwise as is.
    pub(super) fn owned(&mut self, ty: TyId, code: String) -> CVal {
        if self.managed(ty) {
            self.temp(ty, &code)
        } else {
            CVal::b(code)
        }
    }

    /// The temporary variable `v`, released at the end of the statement if `ty` is managed.
    pub(super) fn owned_temp(&mut self, v: String, ty: TyId) -> CVal {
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
    pub(super) fn bind(&mut self, ty: TyId, v: &CVal) -> String {
        if is_simple(&v.code) {
            return v.code.clone();
        }
        let c = self.tg.ct(ty);
        self.decl(&c, "b", &v.code)
    }

    /// Declare a new variable of C type `c`, named after `prefix`, holding `init`.
    pub(super) fn decl(&mut self, c: &str, prefix: &str, init: &str) -> String {
        let n = self.fresh(prefix);
        self.line(format!("{c} {n} = {init};"));
        n
    }

    /// Obtain an owned reference to the value (moving temporaries, retaining borrows).
    pub(super) fn own(&mut self, v: CVal, ty: TyId) -> String {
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
    pub(super) fn unwind_to(&mut self, height: usize) {
        let codes: Vec<String> = (self.cleanup[height..].iter().rev())
            .filter(|c| !c.moved)
            .map(release_code)
            .collect();
        for code in codes {
            self.line(code);
        }
    }

    /// Release and pop temporaries above `height`, keeping variables.
    pub(super) fn end_stmt(&mut self, height: usize) {
        let entries = self.cleanup.split_off(height);
        for c in entries.iter().rev().filter(|c| c.temp && !c.moved) {
            self.line(release_code(c));
        }
        self.cleanup.extend(entries.into_iter().filter(|c| !c.temp));
    }

    /// Release and pop everything above `height` (end of scope).
    pub(super) fn end_scope(&mut self, height: usize) {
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

    fn gen_env_struct(&mut self, i: FuncId, f: &Func) {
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

    fn gen_fn(&mut self, i: FuncId, init_body: Option<(&str, Vec<&'p Stmt>)>) {
        let f = &self.p.funcs[i];
        self.func = i;
        self.body.clear();
        self.ind = 1;
        self.cleanup.clear();
        self.jumps.clear();
        self.dollar.clear();
        self.borrowed.clear();
        self.captured = (self.p.funcs.iter())
            .filter(|g| g.parent == Some(i))
            .flat_map(|g| g.captures.iter().map(|c| c.outer))
            .collect();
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
        if !f.captures.is_empty() && !is_init {
            self.gen_env_struct(i, f);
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
}

/// The negation of the C condition `c`.
pub(super) fn negate(c: &str) -> String {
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

pub(super) fn is_simple(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(crate::lexer::is_ident_byte)
}

/// Whether `s` is a C identifier.
pub(super) fn is_ident(s: &str) -> bool {
    is_simple(s) && !s.as_bytes()[0].is_ascii_digit()
}

/// Whether the line includes `nc.h` or `nc_gen.h`, whose contents the generated C already has.
fn is_nc_include(l: &str) -> bool {
    include_target(l).is_some_and(|t| t == "\"nc.h\"" || t == "\"nc_gen.h\"")
}

/// What an `#include` line names, quotes or brackets included.
pub(super) fn include_target(l: &str) -> Option<&str> {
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
pub(super) fn tail_release(var: &str, h: TyId) -> String {
    format!("if (tc_own) rl_{h}({var});")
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
