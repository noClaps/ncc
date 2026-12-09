//! Semantic analysis: name resolution, type checking, generic instantiation and lowering
//! of the AST into the typed IR.

mod builtins;
mod calls;
mod decls;
mod expr;
pub mod flow;
mod generics;
pub mod index;
mod ops;
mod pat;
mod stmt;
mod types;

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use crate::ast;
use crate::diag::{Diag, Result, Span, codes};
use crate::modules::ModuleGraph;
use crate::tir::*;
use crate::types::*;

#[derive(Clone, Debug)]
pub enum Sym {
    Fn {
        decl: usize,
        func: Option<FuncId>,
    },
    Struct {
        decl: usize,
        ty: Option<TyId>,
    },
    Enum {
        decl: usize,
        ty: Option<TyId>,
    },
    Type(TyId),
    /// globals with that name, with declaration position (shadowing at top level)
    Globals(Vec<(GlobalId, u32)>),
}

#[derive(Clone, Debug)]
pub struct SymEntry {
    pub sym: Sym,
    pub public: bool,
}

pub struct ModInfo {
    pub ast: Rc<ast::Module>,
    pub file: u32,
    pub path: std::path::PathBuf,
    pub imports: HashMap<String, usize>,
    pub syms: HashMap<String, SymEntry>,
    pub externs: HashMap<String, HashMap<String, ExternId>>,
    /// top-level statements, checked, with whether they belong to the entry module
    pub init: Vec<Stmt>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum JumpKind {
    Loop,
    If,
    Lock,
    /// value-producing context with its value type
    Value(TyId),
}

#[derive(Clone, Debug)]
pub struct JumpCtx {
    pub id: JumpId,
    pub kind: JumpKind,
    pub label: Option<String>,
}

#[derive(Default)]
pub struct FnCtx {
    pub func: FuncId,
    pub locals: Vec<Local>,
    pub scopes: Vec<Vec<(String, LocalId)>>,
    pub captures: Vec<Capture>,
    /// outer local id -> local id in this function
    pub cap_map: HashMap<LocalId, LocalId>,
    pub ret: TyId,
    pub jumps: Vec<JumpCtx>,
    pub module: usize,
    pub tparams: HashMap<String, TyId>,
    /// Where the generic parameters in `tparams` are declared
    pub tspans: HashMap<String, Span>,
    pub is_test: bool,
    /// The module top-level context: declarations at scope depth 1 become globals.
    pub is_main: bool,
    pub self_local: Option<LocalId>,
    /// `$` contexts: types of the bases of enclosing index expressions
    pub dollar: Vec<TyId>,
}

impl FnCtx {
    pub fn new(func: FuncId, module: usize, ret: TyId, tparams: HashMap<String, TyId>) -> Self {
        Self {
            func,
            scopes: vec![vec![]],
            ret,
            module,
            tparams,
            ..Default::default()
        }
    }
}

pub(super) struct PendingFn {
    pub(super) func: FuncId,
    pub(super) module: usize,
    pub(super) decl: ast::FnDecl,
    pub(super) tparams: HashMap<String, TyId>,
}

#[derive(Default)]
pub struct Checker {
    pub mods: Vec<ModInfo>,
    pub types: Types,
    pub funcs: Vec<Option<Func>>,
    /// signatures of reserved functions: (params, ret)
    pub sigs: Vec<(Vec<TyId>, TyId)>,
    pub globals: Vec<Global>,
    pub externs: Vec<Extern>,
    fn_insts: HashMap<(usize, usize, Vec<TyId>), FuncId>,
    type_insts: HashMap<(usize, usize, Vec<TyId>), TyId>,
    pending: Vec<PendingFn>,
    pub fns: Vec<FnCtx>,
    next_jump: JumpId,
    pub never_funcs: HashSet<FuncId>,
    tests: Vec<Test>,
    order: Vec<usize>,
    pub ix: index::IndexState,
    pub errors: Vec<Diag>,
    /// Checking for the language server: also index generic bodies that are never instantiated
    pub editor: bool,
}

/// Check a program, returning the (possibly partial) program, every error found and the
/// symbol index. Statements that failed to check are left out of the program.
///
/// For the language server (`editor`), generic functions that are never instantiated are also
/// checked with placeholder types, so their bodies are indexed; the program must then not be
/// compiled.
pub fn check(graph: ModuleGraph, editor: bool) -> (Program, Vec<Diag>, index::Index) {
    let mut c = Checker {
        mods: graph
            .modules
            .into_iter()
            .map(|m| ModInfo {
                ast: m.ast,
                file: m.file,
                path: m.path,
                imports: m.imports,
                syms: HashMap::new(),
                externs: HashMap::new(),
                init: vec![],
            })
            .collect(),
        types: Types::new(),
        order: graph.order,
        editor,
        ..Default::default()
    };
    let p = c.run();
    c.record_module_facts();
    let mut errors = std::mem::take(&mut c.errors);
    errors.retain(|d| !d.msg.is_empty());
    crate::diag::sort_dedup(&mut errors);
    let mut index = std::mem::take(&mut c.ix.index);
    index.name_refs();
    (p, errors, index)
}

impl Checker {
    /// Public names, imports (and whether they are used) and project membership of each
    /// module, for the unused-code lint.
    fn record_module_facts(&mut self) {
        let used = self.ix.used_aliases.borrow().clone();
        let mut facts = Vec::new();
        for (m, info) in self.mods.iter().enumerate() {
            let dependency = crate::modules::is_dependency(&info.path);
            let mut f = index::ModFacts {
                file: info.file,
                project: !dependency,
                ..Default::default()
            };
            for it in &info.ast.items {
                f.public.extend(it.public_names().into_iter().cloned());
                if let ast::Item::Import(im) = it {
                    let used = used.contains(&(m, im.alias.clone()));
                    f.imports.push((im.alias.clone(), im.alias_span, used));
                }
            }
            facts.push(f);
        }
        self.ix.index.modules = facts;
    }

    pub fn new_jump(&mut self) -> JumpId {
        self.next_jump += 1;
        self.next_jump
    }

    pub fn report(&mut self, r: Result<()>) {
        // empty messages mark errors that were already reported by the parser
        if let Err(d) = r
            && !d.msg.is_empty()
        {
            self.errors.push(d);
        }
    }

    fn run(&mut self) -> Program {
        // Phase A: declare names
        for m in 0..self.mods.len() {
            self.declare_names(m);
        }
        // Phase B: resolve type definitions and function signatures
        for m in 0..self.mods.len() {
            self.resolve_decls(m);
        }
        // Phase C: top-level statements, module by module in dependency order
        let main_ret = self.types.erru(VOID);
        let main = self.reserve_fn(vec![], main_ret);
        let mut main_ctx = FnCtx::new(main, 0, main_ret, HashMap::new());
        main_ctx.is_main = true;
        self.fns.push(main_ctx);
        let order = self.order.clone();
        for &m in &order {
            self.fns.last_mut().unwrap().module = m;
            self.fns.last_mut().unwrap().scopes = vec![vec![]];
            let ast = Rc::clone(&self.mods[m].ast);
            let mut init = vec![];
            for it in &ast.items {
                if let ast::Item::Stmt(s) = it {
                    let r = self.check_stmt(s, &mut init);
                    self.report(r);
                }
            }
            self.mods[m].init = init;
        }
        let main_ctx = self.fns.pop().unwrap();
        // tests (entry module only are run, but all are checked)
        for m in 0..self.mods.len() {
            let ast = Rc::clone(&self.mods[m].ast);
            for it in &ast.items {
                if let ast::Item::Test(ast::Test { name, body, .. }) = it {
                    let erru = self.types.erru(VOID);
                    let f = self.reserve_fn(vec![], erru);
                    let mut ctx = FnCtx::new(f, m, erru, HashMap::new());
                    ctx.is_test = true;
                    self.fns.push(ctx);
                    let body = self.check_block(body);
                    let ctx = self.fns.pop().unwrap();
                    self.finish_fn(ctx, format!("test {name}"), vec![], body, None);
                    if m == 0 {
                        self.tests.push(Test {
                            name: name.clone(),
                            func: f,
                        });
                    }
                }
            }
        }
        // Phase D: function bodies (including generic instances discovered on the way)
        while let Some(p) = self.pending.pop() {
            self.check_fn_body(p);
        }
        if self.editor {
            self.index_generic_bodies();
        }

        // assemble main
        let main_body = self.assemble_main();
        self.finish_fn(main_ctx, "main".into(), vec![], main_body, None);
        // functions whose checking failed early get empty bodies
        let sigs = &self.sigs;
        let funcs = std::mem::take(&mut self.funcs)
            .into_iter()
            .enumerate()
            .map(|(i, f)| {
                f.unwrap_or_else(|| Func {
                    name: "<invalid>".into(),
                    ret: sigs[i].1,
                    ..Default::default()
                })
            })
            .collect();
        let mut p = Program {
            types: std::mem::take(&mut self.types),
            funcs,
            globals: std::mem::take(&mut self.globals),
            externs: std::mem::take(&mut self.externs),
            main,
            tests: std::mem::take(&mut self.tests),
            target: None,
            entry_file: None,
        };
        crate::shake::run(&mut p, self.mods[0].file);
        p
    }

    // ------------------------------------------------------------ scopes

    pub fn ctx(&mut self) -> &mut FnCtx {
        self.fns.last_mut().unwrap()
    }
    pub fn ctx_ref(&self) -> &FnCtx {
        self.fns.last().unwrap()
    }
    pub fn module(&self) -> usize {
        self.ctx_ref().module
    }

    pub fn push_scope(&mut self) {
        self.ctx().scopes.push(vec![]);
    }
    pub fn pop_scope(&mut self) {
        self.ctx().scopes.pop();
    }

    pub fn declare_local(
        &mut self,
        name: &str,
        ty: TyId,
        mutable: bool,
        kind: LocalKind,
        span: Span,
    ) -> LocalId {
        let ctx = self.ctx();
        let id = ctx.locals.len();
        ctx.locals.push(Local {
            name: name.to_string(),
            ty,
            mutable,
            kind,
            boxed: false,
        });
        if name != "_" {
            ctx.scopes.last_mut().unwrap().push((name.to_string(), id));
        }
        let func = ctx.func;
        self.ix.local_spans.insert((func, id), span);
        let scope = self.ix.scopes.last().copied();
        let param = kind == LocalKind::Param;
        self.idx_var_decl(name, span, ty, mutable, param, scope);
        id
    }

    /// Whether a declaration in the current scope should create a global.
    pub fn at_module_level(&self) -> bool {
        let c = self.ctx_ref();
        self.fns.len() == 1 && c.is_main && c.scopes.len() == 1
    }

    pub fn declare_global(
        &mut self,
        name: &str,
        ty: TyId,
        mutable: bool,
        span: Span,
    ) -> Result<GlobalId> {
        let m = self.module();
        let id = self.globals.len();
        self.globals.push(Global {
            name: name.to_string(),
            ty,
            mutable,
        });
        self.ix.global_spans.insert(id, span);
        self.idx_var_decl(name, span, ty, mutable, false, None);
        match self.mods[m].syms.get_mut(name) {
            Some(SymEntry {
                sym: Sym::Globals(list),
                ..
            }) => list.push((id, span.start)),
            Some(_) => {
                return Err(Diag::new(
                    span,
                    format!("`{name}` is already defined in this module."),
                )
                .with_title("DUPLICATE DEFINITION"));
            }
            None => {
                if self.is_alias(m, name) {
                    return Err(Diag::new(
                        span,
                        format!("`{name}` is already used as a module alias."),
                    )
                    .with_title("DUPLICATE NAME"));
                }
                self.mods[m].syms.insert(
                    name.to_string(),
                    SymEntry {
                        sym: Sym::Globals(vec![(id, span.start)]),
                        public: false,
                    },
                );
            }
        }
        Ok(id)
    }

    pub fn set_global_public(&mut self, name: &str, public: bool) {
        let m = self.module();
        if let Some(e) = self.mods[m].syms.get_mut(name) {
            e.public = e.public || public;
        }
    }

    /// Resolve a local variable name, capturing through enclosing functions as needed.
    pub fn lookup_local(&mut self, name: &str, span: Span) -> Result<Option<LocalId>> {
        let top = self.fns.len() - 1;
        let found = (0..=top).rev().find_map(|d| {
            let mut names = self.fns[d].scopes.iter().rev().flat_map(|s| s.iter().rev());
            names.find(|(n, _)| n == name).map(|&(_, id)| (d, id))
        });
        let Some((d, mut id)) = found else {
            return Ok(None);
        };
        if d == top {
            return Ok(Some(id));
        }
        // module-level functions are never nested in another function context
        for k in d + 1..=top {
            let outer = &self.fns[k - 1].locals[id];
            if outer.kind == LocalKind::LockAlias {
                return Err(Diag::new(
                    span,
                    format!("`{name}` is locked in an enclosing scope and cannot be captured by a nested function."),
                )
                .with_title("INVALID CAPTURE")
                .with_hint("Read the value into a local variable before the nested function, or lock the mutex inside it."));
            }
            // mutable variables are captured by reference
            let (by_ref, oty) = (outer.mutable, outer.ty);
            if by_ref {
                self.fns[k - 1].locals[id].boxed = true;
            }
            let inner = &mut self.fns[k];
            if let Some(&l) = inner.cap_map.get(&id) {
                id = l;
                continue;
            }
            let ci = inner.captures.len();
            inner.captures.push(Capture { outer: id, by_ref });
            let lid = inner.locals.len();
            inner.locals.push(Local {
                name: name.to_string(),
                ty: oty,
                mutable: by_ref,
                kind: if by_ref {
                    LocalKind::CapRef(ci)
                } else {
                    LocalKind::CapVal(ci)
                },
                boxed: false,
            });
            inner.cap_map.insert(id, lid);
            let (of, inf) = (self.fns[k - 1].func, self.fns[k].func);
            if let Some(sp) = self.ix.local_spans.get(&(of, id)).copied() {
                self.ix.local_spans.insert((inf, lid), sp);
            }
            id = lid;
        }
        Ok(Some(id))
    }

    /// Pick the global for a name: the latest declaration at or before `pos`, else the first.
    pub fn pick_global(list: &[(GlobalId, u32)], pos: u32, same_file: bool) -> GlobalId {
        if same_file {
            list.iter()
                .rev()
                .find(|(_, p)| *p <= pos)
                .unwrap_or(&list[0])
                .0
        } else {
            list.last().unwrap().0
        }
    }

    /// Every module's initialisers, in module order. `shake` then drops the imported ones
    /// that initialise nothing the program uses.
    fn assemble_main(&mut self) -> Block {
        let stmts = (self.order.iter())
            .flat_map(|&m| self.mods[m].init.iter().cloned())
            .collect();
        Block { stmts }
    }
}
