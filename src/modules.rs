//! Loading the module graph from the entry file.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::ast::Module;
use crate::diag::{Diag, Result, Results, SourceMap, Span};
use crate::parser::parse_module_recover;

pub struct LoadedModule {
    pub path: PathBuf,
    pub file: u32,
    pub ast: Rc<Module>,
    /// import alias -> module index
    pub imports: HashMap<String, usize>,
}

#[derive(Default)]
pub struct ModuleGraph {
    pub modules: Vec<LoadedModule>,
    /// Modules ordered so that imports come before importers (entry last).
    pub order: Vec<usize>,
}

pub fn find_root(start: &Path) -> Option<PathBuf> {
    let mut dir = Some(start);
    while let Some(d) = dir {
        if d.join(".nc").join("config.toml").is_file() {
            return Some(d.to_path_buf());
        }
        dir = d.parent();
    }
    None
}

/// Top-level import directories installed in the NC home (`~/.local/share/nc`) rather than a
/// project.
pub const SYSTEM_LIBS: [&str; 2] = ["std", "libc"];

/// The NC home directory, holding `std/` and `libc/`: `$NC_HOME` when set, otherwise
/// `$XDG_DATA_HOME/nc`, falling back to `~/.local/share/nc` (an unset or relative
/// `$XDG_DATA_HOME` is ignored, as the XDG base directory spec requires).
pub fn nc_home() -> Option<PathBuf> {
    let var = |k| std::env::var_os(k).filter(|v| !v.is_empty());
    var("NC_HOME").map(PathBuf::from).or_else(|| {
        var("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|d| d.is_absolute())
            .or_else(|| var("HOME").map(|h| PathBuf::from(h).join(".local/share")))
            .map(|d| d.join("nc"))
    })
}

/// Whether an import path names a module of a system library (`std/x`, `libc/x`).
pub fn is_system_import(path: &str) -> bool {
    path.split_once('/')
        .is_some_and(|(top, _)| SYSTEM_LIBS.contains(&top))
}

/// Whether `path` is a dependency module rather than part of the project: under a project's
/// `.nc/deps` or one of the system libraries in the NC home.
pub fn is_dependency(path: &Path) -> bool {
    let parts: Vec<_> = path
        .components()
        .map(std::path::Component::as_os_str)
        .collect();
    if parts.windows(2).any(|w| w[0] == ".nc" && w[1] == "deps") {
        return true;
    }
    nc_home().is_some_and(|home| {
        SYSTEM_LIBS
            .iter()
            .any(|lib| path.starts_with(home.join(lib)))
    })
}

/// Resolve a relative or project-rooted path (`./x`, `../x`, `.../x`) from `dir`, returning
/// `None` if it has none of those prefixes or needs a project root that cannot be found.
pub fn resolve_prefixed_path(
    dir: &Path,
    path: &str,
    root: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    if let Some(rel) = path.strip_prefix(".../") {
        Some(root()?.join(rel))
    } else if let Some(rel) = path.strip_prefix("./") {
        Some(dir.join(rel))
    } else if path.starts_with("../") {
        Some(dir.join(path))
    } else {
        None
    }
}

/// The file an import path names, from the importing file's directory: `./x` and `../x` are
/// relative, `.../x` is from the project root, `std/x` and `libc/x` are from the NC home
/// (see `nc_home`) and anything else is a dependency. `None` when the path needs the project root
/// (given lazily by `root`) or the NC home and there is none.
pub fn import_file(
    dir: &Path,
    path: &str,
    root: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    let mut p = if is_system_import(path) {
        nc_home()?.join(path)
    } else if path.starts_with("./") || path.starts_with("../") || path.starts_with(".../") {
        resolve_prefixed_path(dir, path, root)?
    } else {
        root()?.join(".nc").join("deps").join(path)
    };
    p.as_mut_os_string().push(".nc");
    Some(p)
}

/// Parsed modules kept between loads (by the language server): a module is parsed again only
/// when its text or its source file id changes.
#[derive(Default)]
pub struct ParseCache {
    /// by path and file id
    modules: HashMap<(PathBuf, u32), Parsed>,
}

/// A module's text, its syntax tree and the parse errors.
type Parsed = (String, Rc<Module>, Vec<Diag>);

/// Load the module graph of `entry`, reading open documents from `overlay` (keyed by canonical
/// path) instead of disk, and reusing (and filling) `cache` when given. Returns the graph of
/// everything that could be loaded with every parse and import error found; fails outright
/// only when the entry file itself cannot be read.
pub fn load_with(
    sm: &mut SourceMap,
    entry: &Path,
    overlay: &HashMap<PathBuf, String>,
    cache: Option<&mut ParseCache>,
) -> Results<(ModuleGraph, Vec<Diag>)> {
    let entry = std::fs::canonicalize(entry).map_err(|e| {
        vec![
            Diag::new(
                Span::default(),
                format!("I could not open `{}`: {e}.", entry.display()),
            )
            .with_title("FILE NOT FOUND"),
        ]
    })?;
    let entry_dir = entry.parent().unwrap().to_path_buf();
    let mut loader = Loader {
        sm,
        entry_dir,
        graph: ModuleGraph::default(),
        by_path: HashMap::new(),
        root: None,
        overlay,
        cache,
        errors: Vec::new(),
    };
    loader.load_one(&entry, None).map_err(|d| vec![d])?;
    let Loader {
        mut graph, errors, ..
    } = loader;
    // order: DFS post-order from the entry
    let mut visited = vec![false; graph.modules.len()];
    fn visit(g: &ModuleGraph, i: usize, visited: &mut Vec<bool>, out: &mut Vec<usize>) {
        if visited[i] {
            return;
        }
        visited[i] = true;
        // imports in source order
        for im in g.modules[i].ast.imports() {
            if let Some(&d) = g.modules[i].imports.get(&im.alias) {
                visit(g, d, visited, out);
            }
        }
        out.push(i);
    }
    let mut order = vec![];
    visit(&graph, 0, &mut visited, &mut order);
    graph.order = order;
    Ok((graph, errors))
}

/// State shared while loading the module graph.
struct Loader<'a> {
    sm: &'a mut SourceMap,
    entry_dir: PathBuf,
    graph: ModuleGraph,
    by_path: HashMap<PathBuf, usize>,
    /// project root (directory holding `.nc/config.toml`), looked up on first use
    root: Option<Option<PathBuf>>,
    overlay: &'a HashMap<PathBuf, String>,
    cache: Option<&'a mut ParseCache>,
    errors: Vec<Diag>,
}

impl Loader<'_> {
    fn load_one(&mut self, path: &Path, from: Option<Span>) -> Result<usize> {
        if let Some(&i) = self.by_path.get(path) {
            return Ok(i);
        }
        let text = match self.overlay.get(path) {
            Some(t) => Ok(t.clone()),
            None => std::fs::read_to_string(path),
        }
        .map_err(|e| {
            Diag::new(
                from.unwrap_or_default(),
                format!("I could not read module `{}`: {e}.", path.display()),
            )
            .with_title("IMPORT PROBLEM")
        })?;
        let file = self.sm.add(path.to_path_buf(), text);
        let text = &self.sm.file(file).text;
        let key = (path.to_path_buf(), file);
        let cached = (self.cache.as_deref())
            .and_then(|c| c.modules.get(&key))
            .filter(|(t, ..)| t == text);
        let (ast, parse_errors) = match cached {
            Some((_, ast, errs)) => (Rc::clone(ast), errs.clone()),
            None => {
                let (ast, errs) = parse_module_recover(text, file);
                let ast = Rc::new(ast);
                if let Some(c) = self.cache.as_deref_mut() {
                    (c.modules).insert(key, (text.clone(), Rc::clone(&ast), errs.clone()));
                }
                (ast, errs)
            }
        };
        self.errors.extend(parse_errors);
        let idx = self.graph.modules.len();
        self.by_path.insert(path.to_path_buf(), idx);
        self.graph.modules.push(LoadedModule {
            path: path.to_path_buf(),
            file,
            ast,
            imports: HashMap::new(),
        });
        let imports: Vec<_> = self.graph.modules[idx].ast.imports().cloned().collect();
        let dir = path.parent().unwrap().to_path_buf();
        let mut import_spans: HashMap<String, Span> = HashMap::new();
        for im in imports {
            let root = &mut self.root;
            let entry_dir = &self.entry_dir;
            let target = import_file(&dir, &im.path, || {
                root.get_or_insert_with(|| find_root(entry_dir)).clone()
            });
            let Some(target) = target else {
                let d = if is_system_import(&im.path) {
                    Diag::new(
                        im.span,
                        format!("I cannot resolve the system import `{}`.", im.path),
                    )
                    .with_title("IMPORT PROBLEM")
                    .with_hint(
                        "Neither `$NC_HOME` nor `$HOME` is set, so I cannot locate the NC standard library.",
                    )
                } else {
                    Diag::new(
                        im.span,
                        format!(
                            "I cannot resolve the project import `{}` because no `.nc/config.toml` was found in `{}` or any parent directory.",
                            im.path,
                            self.entry_dir.display()
                        ),
                    )
                    .with_title("IMPORT PROBLEM")
                    .with_hint("Run `ncc init` at your project root, or use a relative path starting with `./` or `../`.")
                };
                self.errors.push(d);
                continue;
            };
            let Ok(target) = std::fs::canonicalize(&target) else {
                self.errors.push(
                    Diag::new(
                        im.span,
                        format!("I cannot find a module for `{}`.", im.path),
                    )
                    .with_title("MISSING MODULE")
                    .with_detail(format!("I looked for it at:\n\n    {}", target.display()))
                    .with_hint("Check the spelling of the import path, or create that `.nc` file.")
                    .with_code(
                        crate::diag::codes::MISSING_MODULE,
                        &[&im.path, &target.to_string_lossy()],
                    ),
                );
                continue;
            };
            if let Some(&prev) = import_spans.get(&im.alias) {
                self.errors.push(
                    Diag::new(
                        im.span,
                        format!("The import alias `{}` is already used in this file.", im.alias),
                    )
                    .with_title("DUPLICATE IMPORT")
                    .with_related(prev, format!("`{}` was first imported here", im.alias))
                    .with_hint(
                        "Give one of these imports a different alias after `as`, or remove the duplicate.",
                    ),
                );
                continue;
            }
            match self.load_one(&target, Some(im.span)) {
                Ok(m) => {
                    import_spans.insert(im.alias.clone(), im.span);
                    self.graph.modules[idx].imports.insert(im.alias.clone(), m);
                }
                Err(d) => self.errors.push(d),
            }
        }
        Ok(idx)
    }
}
