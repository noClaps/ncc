//! `ncc lsp`: a language server over stdio.
//!
//! Every open document is analysed as an entry file, using the in-memory contents of all open
//! documents; the other `.nc` files of the workspace are analysed on demand for workspace-wide
//! requests (symbols, references, rename, call hierarchy).
//!
//! The features are split by area:
//! - `mod.rs`: server loop, document sync, workspace indexing, analysis, request dispatch
//! - `text.rs`: URIs, positions, ranges, workspace edits, AST helpers, diagnostics
//! - `handlers.rs`: hover, definition, symbols, references, highlights, rename, folding, formatting
//! - `complete.rs` & `context.rs`: completion and cursor/slot/receiver context analysis
//! - `calls.rs`: the call at the cursor (signature help) and signature labels
//! - `docs.rs`: doc comments (`///`), keywords and builtin documentation
//! - `hints.rs`: inlay hints and semantic tokens
//! - `nav.rs`: type definition, call hierarchy, selection ranges, document links, file renames
//! - `actions.rs` & `refactor.rs`: code actions, quick fixes, refactorings and lint warnings
//! - `ssr.rs`: structural search and replace, join lines and pulled diagnostics
//! - `tyexpr.rs`: syntactic type matching and substitution for completion and signature help

mod actions;
mod calls;
mod complete;
mod context;
mod docs;
mod handlers;
mod hints;
mod nav;
mod refactor;
mod ssr;
mod text;
mod tyexpr;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use lsp_server::{Connection, Message, Notification, Request, Response};
use lsp_types::notification::{
    DidChangeTextDocument, DidCloseTextDocument, DidOpenTextDocument, DidSaveTextDocument,
    Notification as _,
};
use lsp_types::request::{
    Completion, DocumentSymbolRequest, GotoDefinition, HoverRequest, Request as _,
};
use lsp_types::*;

use crate::ast;
use crate::check::index::{DeclKind, Index};
use crate::diag::{SourceMap, Span, codes};
use crate::lexer::is_ident_byte;
use crate::parser::KEYWORDS;

use docs::BUILTINS;
use text::*;

/// Result of analysing one entry document.
struct Analysis {
    sm: SourceMap,
    index: Index,
    /// the types the index refers to
    types: crate::types::Types,
    /// import alias -> module path, from the last successful load
    imports: HashMap<String, PathBuf>,
    /// declaration index by span
    decl_at: HashMap<Span, usize>,
    /// the program checked without errors (lints run only then, as in the compiler)
    clean: bool,
}

impl Analysis {
    fn show(&self, t: crate::types::TyId) -> String {
        self.types.show(t)
    }

    /// The variants of the enum declared by `d`: name and number of payload values.
    fn variants(&self, d: &crate::check::index::SymDecl) -> Vec<(String, usize)> {
        (d.ty.and_then(|t| self.types.enum_def(t)).into_iter())
            .flat_map(|e| e.variants.iter().map(|(n, ps)| (n.clone(), ps.len())))
            .collect()
    }

    /// The members reachable with `.` on values of type `t`.
    fn members(&self, t: crate::types::TyId) -> Vec<crate::check::index::Member> {
        self.index.members(&self.types, t)
    }

    /// The type of the expression spanning `start..end` in file `fid`.
    fn expr_ty(&self, fid: u32, start: u32, end: u32) -> Option<&crate::check::index::ExprTy> {
        self.index
            .exprs
            .iter()
            .find(|x| x.span.file == fid && x.span.start == start && x.span.end == end)
    }

    /// The innermost expression around offset `off` of file `fid` that satisfies `want`.
    fn expr_around(
        &self,
        fid: u32,
        off: u32,
        want: impl Fn(&crate::check::index::ExprTy) -> bool,
    ) -> Option<&crate::check::index::ExprTy> {
        self.index
            .exprs
            .iter()
            .filter(|e| e.span.file == fid && e.span.start <= off && off < e.span.end && want(e))
            .min_by_key(|e| e.span.end - e.span.start)
    }

    /// The innermost reference at offset `off` of file `fid`.
    fn ref_at(&self, fid: u32, off: u32) -> Option<&crate::check::index::SymRef> {
        self.index
            .refs
            .iter()
            .filter(|r| {
                r.span.file == fid
                    && r.span.start <= off
                    && off <= r.span.end
                    && r.span.end > r.span.start
            })
            .min_by_key(|r| r.span.end - r.span.start)
    }

    fn decl(&self, span: Span) -> Option<&crate::check::index::SymDecl> {
        self.decl_at.get(&span).map(|&i| &self.index.decls[i])
    }

    /// Where `span` is, in the files of this analysis.
    fn location(&self, span: Span) -> Location {
        let f = self.sm.file(span.file);
        Location::new(path_to_uri(&f.path), file_range(f, span))
    }

    fn file_id(&self, path: &Path) -> Option<u32> {
        self.sm
            .files
            .iter()
            .position(|f| f.path == path)
            .map(|i| i as u32)
    }
}

#[derive(Default)]
struct Server {
    docs: HashMap<PathBuf, String>,
    analyses: HashMap<PathBuf, Analysis>,
    /// the diagnostics found by analysing each entry, by file; a file shows the union of what
    /// every entry found in it
    published: HashMap<PathBuf, Vec<(PathBuf, Diagnostic)>>,
    /// for each file, the entries whose analysis found diagnostics in it (keys of `published`)
    reported_by: HashMap<PathBuf, HashSet<PathBuf>>,
    /// workspace folders, searched for `.nc` files on workspace-wide requests
    roots: Vec<PathBuf>,
    /// whether the workspace's files have been listed for analysis
    workspace_queued: bool,
    /// workspace files still to analyse, in the background
    unindexed: Vec<PathBuf>,
    /// the client accepts snippets in completions
    snippets: bool,
    /// notifications to send after the current message
    outbox: Vec<Notification>,
    /// versions of the open documents
    versions: HashMap<PathBuf, i32>,
    /// the client pulls the diagnostics of open documents (`textDocument/diagnostic`)
    pull: bool,
    /// modules parsed by earlier analyses
    parses: crate::modules::ParseCache,
    /// the syntax tree of each document, for the version (or, when not open, the text) it had
    asts: std::cell::RefCell<HashMap<PathBuf, DocAst>>,
    /// modules each directory's files could import, until files change
    importable: std::cell::RefCell<HashMap<PathBuf, ImportableScan>>,
}

pub fn run() -> ExitCode {
    let (connection, io_threads) = Connection::stdio();
    let mut caps = ServerCapabilities {
        text_document_sync: Some(TextDocumentSyncCapability::Options(
            TextDocumentSyncOptions {
                open_close: Some(true),
                change: Some(TextDocumentSyncKind::INCREMENTAL),
                save: Some(TextDocumentSyncSaveOptions::Supported(true)),
                ..Default::default()
            },
        )),
        hover_provider: Some(HoverProviderCapability::Simple(true)),
        definition_provider: Some(OneOf::Left(true)),
        declaration_provider: Some(DeclarationCapability::Simple(true)),
        type_definition_provider: Some(TypeDefinitionProviderCapability::Simple(true)),
        document_symbol_provider: Some(OneOf::Left(true)),
        completion_provider: Some(CompletionOptions {
            trigger_characters: Some(vec![".".into(), "@".into(), "\"".into(), "/".into()]),
            ..Default::default()
        }),
        inlay_hint_provider: Some(OneOf::Left(true)),
        code_lens_provider: Some(CodeLensOptions {
            resolve_provider: Some(false),
        }),
        semantic_tokens_provider: Some(SemanticTokensServerCapabilities::SemanticTokensOptions(
            SemanticTokensOptions {
                legend: hints::legend(),
                full: Some(SemanticTokensFullOptions::Bool(true)),
                range: Some(true),
                ..Default::default()
            },
        )),
        call_hierarchy_provider: Some(CallHierarchyServerCapability::Simple(true)),
        selection_range_provider: Some(SelectionRangeProviderCapability::Simple(true)),
        document_link_provider: Some(DocumentLinkOptions {
            resolve_provider: Some(false),
            work_done_progress_options: Default::default(),
        }),
        document_range_formatting_provider: Some(OneOf::Left(true)),
        document_on_type_formatting_provider: Some(DocumentOnTypeFormattingOptions {
            first_trigger_character: "}".into(),
            more_trigger_character: None,
        }),
        workspace: Some(WorkspaceServerCapabilities {
            workspace_folders: None,
            file_operations: Some(WorkspaceFileOperationsServerCapabilities {
                will_rename: Some(FileOperationRegistrationOptions {
                    filters: vec![FileOperationFilter {
                        scheme: Some("file".into()),
                        pattern: FileOperationPattern {
                            glob: "**/*.nc".into(),
                            matches: Some(FileOperationPatternKind::File),
                            options: None,
                        },
                    }],
                }),
                ..Default::default()
            }),
        }),
        references_provider: Some(OneOf::Left(true)),
        document_highlight_provider: Some(OneOf::Left(true)),
        rename_provider: Some(OneOf::Right(RenameOptions {
            prepare_provider: Some(true),
            work_done_progress_options: Default::default(),
        })),
        signature_help_provider: Some(SignatureHelpOptions {
            trigger_characters: Some(vec!["(".into(), ",".into()]),
            ..Default::default()
        }),
        folding_range_provider: Some(FoldingRangeProviderCapability::Simple(true)),
        workspace_symbol_provider: Some(OneOf::Left(true)),
        code_action_provider: Some(CodeActionProviderCapability::Options(CodeActionOptions {
            code_action_kinds: Some(vec![
                CodeActionKind::QUICKFIX,
                CodeActionKind::REFACTOR_EXTRACT,
                CodeActionKind::REFACTOR_INLINE,
                CodeActionKind::REFACTOR_REWRITE,
                CodeActionKind::SOURCE_ORGANIZE_IMPORTS,
            ]),
            ..Default::default()
        })),
        document_formatting_provider: Some(OneOf::Left(true)),
        ..Default::default()
    };
    let r = (|| -> Result<(), Box<dyn std::error::Error + Sync + Send>> {
        let (id, params) = connection.initialize_start()?;
        let mut server = Server::default();
        if let Ok(p) = serde_json::from_value::<InitializeParams>(params) {
            server.init(p);
        }
        // clients that pull diagnostics get them on request (and not pushed as well)
        if server.pull {
            caps.diagnostic_provider =
                Some(DiagnosticServerCapabilities::Options(DiagnosticOptions {
                    identifier: Some("ncc".into()),
                    inter_file_dependencies: true,
                    workspace_diagnostics: false,
                    ..Default::default()
                }));
        }
        let init = serde_json::json!({
            "capabilities": caps,
            "serverInfo": { "name": "ncc", "version": env!("CARGO_PKG_VERSION") },
        });
        connection.initialize_finish(id, init)?;
        // (`initialize_finish` has consumed the `initialized` notification)
        // diagnostics for the whole workspace, not only open files: its files are analysed a
        // few at a time while no message is waiting
        server.queue_workspace();
        let mut waiting = std::collections::VecDeque::new();
        loop {
            // take what has arrived, so that a burst of notifications is handled at once
            while let Ok(m) = connection.receiver.try_recv() {
                waiting.push_back(m);
            }
            // workspace files nothing asked for yet are analysed a few at a time, and only once
            // the client has been quiet for a moment
            if waiting.is_empty() && !server.unindexed.is_empty() {
                match connection.receiver.recv_timeout(DEBOUNCE) {
                    Ok(m) => waiting.push_back(m),
                    Err(e) if e.is_disconnected() => break,
                    Err(_) => {
                        server.index_some(4);
                        for out in std::mem::take(&mut server.outbox) {
                            connection.sender.send(Message::Notification(out))?;
                        }
                        continue;
                    }
                }
            }
            let Some(msg) = waiting
                .pop_front()
                .or_else(|| connection.receiver.recv().ok())
            else {
                break;
            };
            match msg {
                Message::Request(req) => {
                    if connection.handle_shutdown(&req)? {
                        break;
                    }
                    let id = req.id.clone();
                    let method = req.method.clone();
                    // a bug in one feature answers that request with an error instead of
                    // stopping the server
                    let resp = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        server.request(req)
                    }))
                    .unwrap_or_else(|_| {
                        Response::new_err(
                            id,
                            lsp_server::ErrorCode::InternalError as i32,
                            format!("internal error while handling `{method}`"),
                        )
                    });
                    connection.sender.send(Message::Response(resp))?;
                }
                Message::Notification(n) => {
                    // edits arrive in bursts: take the notifications already waiting too
                    let mut batch = vec![n];
                    while let Some(Message::Notification(_)) = waiting.front() {
                        let Some(Message::Notification(n)) = waiting.pop_front() else {
                            unreachable!()
                        };
                        batch.push(n);
                    }
                    // typing sends an edit per key: wait a moment for the next one, unless a
                    // request is waiting for the analysis
                    while waiting.is_empty()
                        && batch
                            .last()
                            .is_some_and(|n| n.method == DidChangeTextDocument::METHOD)
                    {
                        match connection.receiver.recv_timeout(DEBOUNCE) {
                            Ok(Message::Notification(n)) => batch.push(n),
                            Ok(m) => waiting.push_back(m),
                            Err(_) => break,
                        }
                    }
                    let outs = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        server.notifications(batch)
                    }))
                    .unwrap_or_default();
                    server.outbox.splice(0..0, outs);
                }
                Message::Response(_) => {}
            }
            for out in std::mem::take(&mut server.outbox) {
                connection.sender.send(Message::Notification(out))?;
            }
        }
        Ok(())
    })();
    drop(connection);
    let _ = io_threads.join();
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: language server failed: {e}");
            ExitCode::FAILURE
        }
    }
}

impl Server {
    fn init(&mut self, p: InitializeParams) {
        let td = p.capabilities.text_document.as_ref();
        self.pull = td.is_some_and(|t| t.diagnostic.is_some());
        let item = td.and_then(|t| t.completion.as_ref()?.completion_item.as_ref());
        self.snippets = item.and_then(|c| c.snippet_support).unwrap_or(false);
        self.roots = (p.workspace_folders.unwrap_or_default().iter())
            .filter_map(|f| uri_to_path(&f.uri))
            .collect();
    }

    /// List the workspace's `.nc` files (once), to analyse so that workspace-wide requests and
    /// diagnostics cover the files that are not open.
    fn queue_workspace(&mut self) {
        if self.workspace_queued {
            return;
        }
        self.workspace_queued = true;
        let mut files = Vec::new();
        for root in self.roots.clone() {
            collect_nc_files(&root, false, &mut files, &mut vec![], 0);
        }
        self.unindexed = (files.into_iter().take(1000))
            .map(|f| std::fs::canonicalize(&f).unwrap_or(f))
            .collect();
    }

    /// Analyse up to `n` of the workspace files not analysed yet.
    fn index_some(&mut self, n: usize) {
        self.queue_workspace();
        let mut files = Vec::new();
        while files.len() < n
            && let Some(f) = self.unindexed.pop()
        {
            if !self.analyses.contains_key(&f) {
                files.push(f);
            }
        }
        let out = self.refresh(files);
        self.outbox.extend(out);
    }

    /// The diagnostics of a file: the union of what every analysis found in it.
    fn diagnostics_of(&self, file: &Path) -> Vec<Diagnostic> {
        let diags = (self.reported_by.get(file).into_iter().flatten())
            .flat_map(|entry| self.published.get(entry).into_iter().flatten())
            .filter(|(f, _)| f == file)
            .map(|(_, d)| d.clone())
            .collect();
        sort_diagnostics(diags)
    }

    /// Modules `file` could import, as (name, import path), best first.
    fn importable_modules(&self, file: &Path) -> Importable {
        let Some(dir) = file.parent() else {
            return std::rc::Rc::new([]);
        };
        let mut cache = self.importable.borrow_mut();
        // files appearing, going or being renamed change their directory
        let fresh = cache
            .get(dir)
            .is_some_and(|c| c.dirs.iter().all(|(t, d)| modified(d) == *t));
        if !fresh {
            let (modules, dirs) = actions::importable_modules(dir);
            let scan = ImportableScan {
                modules: modules.into(),
                dirs: dirs.into_iter().map(|d| (modified(&d), d)).collect(),
            };
            cache.insert(dir.to_path_buf(), scan);
        }
        let all = std::rc::Rc::clone(&cache[dir].modules);
        drop(cache);
        // a file does not import itself
        let me = file
            .file_stem()
            .map(|n| format!("./{}", n.to_string_lossy()));
        if all.iter().any(|(_, p)| Some(p) == me.as_ref()) {
            all.iter()
                .filter(|(_, p)| Some(p) != me.as_ref())
                .cloned()
                .collect()
        } else {
            all
        }
    }

    /// Import paths of modules named `name` that `file` could import.
    fn find_modules(&self, file: &Path, name: &str) -> Vec<String> {
        (self.importable_modules(file).iter())
            .filter(|(n, _)| n == name)
            .map(|(_, p)| p.clone())
            .collect()
    }

    /// Files whose analysis includes `path` (they import it, directly or not).
    fn dependents(&self, path: &Path) -> Vec<PathBuf> {
        self.analyses
            .iter()
            .filter(|(e, a)| e.as_path() != path && a.sm.files.iter().any(|f| f.path == path))
            .map(|(e, _)| e.clone())
            .collect()
    }

    /// Analyse entry files and publish the diagnostics of every file they touch.
    fn refresh(&mut self, entries: Vec<PathBuf>) -> Vec<Notification> {
        let mut touched: HashSet<PathBuf> = HashSet::new();
        let mut done = HashSet::new();
        for entry in entries {
            if !done.insert(entry.clone()) {
                continue;
            }
            for (f, _) in self.published.remove(&entry).unwrap_or_default() {
                if let Some(entries) = self.reported_by.get_mut(&f) {
                    entries.remove(&entry);
                    if entries.is_empty() {
                        self.reported_by.remove(&f);
                    }
                }
                touched.insert(f);
            }
            touched.insert(entry.clone());
            if !self.docs.contains_key(&entry) && !entry.is_file() {
                // deleted: forget it
                self.analyses.remove(&entry);
                continue;
            }
            let diags = self.analyze(&entry);
            for (f, _) in &diags {
                touched.insert(f.clone());
                (self.reported_by.entry(f.clone()).or_default()).insert(entry.clone());
            }
            self.published.insert(entry, diags);
        }
        touched.retain(|f| !(self.pull && self.docs.contains_key(f)));
        (touched.iter())
            .map(|file| {
                let version = self.versions.get(file).copied();
                publish(file, self.diagnostics_of(file), version)
            })
            .collect()
    }

    /// The syntax tree of the document at `path`, whose text is `text`: parsed once per
    /// version of an open document (analysing it parses it), and once per text otherwise.
    fn module_of(&self, path: &Path, text: &str) -> std::rc::Rc<ast::Module> {
        let version = self.versions.get(path).copied();
        let mut asts = self.asts.borrow_mut();
        if let Some((v, t, module)) = asts.get(path)
            && *v == version
            && (version.is_some() || t.as_deref() == Some(text))
        {
            return std::rc::Rc::clone(module);
        }
        let module = std::rc::Rc::new(crate::parser::parse_module_recover(text, 0).0);
        // files that are not open are kept with their text: not too many of them
        if version.is_none() && asts.len() >= 64 {
            asts.retain(|_, (v, ..)| v.is_some());
        }
        let text = version.is_none().then(|| text.to_string());
        asts.insert(
            path.to_path_buf(),
            (version, text, std::rc::Rc::clone(&module)),
        );
        module
    }

    /// A file's text: the open document's, or what is on disk.
    fn text_of(&self, path: &Path) -> Option<std::borrow::Cow<'_, str>> {
        match self.docs.get(path) {
            Some(t) => Some(std::borrow::Cow::Borrowed(t)),
            None => std::fs::read_to_string(path)
                .ok()
                .map(std::borrow::Cow::Owned),
        }
    }

    /// A document's path and text.
    fn source(&self, uri: &Uri) -> Option<(PathBuf, std::borrow::Cow<'_, str>)> {
        let path = uri_to_path(uri)?;
        let text = self.text_of(&path)?;
        Some((path, text))
    }

    /// The analysis of a document, when it was made from the document's current text: its
    /// file id and that text.
    fn fresh(&self, uri: &Uri) -> Option<(&Analysis, u32, &str)> {
        let (a, fid, text) = self.analysis(uri)?;
        if let Some(cur) = self.docs.get(&uri_to_path(uri)?)
            && cur != text
        {
            return None;
        }
        Some((a, fid, text))
    }

    /// The last analysis of a document: its file id and the text it analysed.
    fn analysis(&self, uri: &Uri) -> Option<(&Analysis, u32, &str)> {
        let path = uri_to_path(uri)?;
        let a = self.analyses.get(&path)?;
        let fid = a.file_id(&path)?;
        Some((a, fid, &a.sm.file(fid).text))
    }

    // ------------------------------------------------------------------ notifications

    /// Handle notifications that arrived together, analysing what they change once.
    fn notifications(&mut self, ns: Vec<Notification>) -> Vec<Notification> {
        let mut changed = Vec::new();
        for n in ns {
            if n.method == "workspace/didChangeWatchedFiles" {
                // files changed outside the editor
                let Ok(p) = serde_json::from_value::<DidChangeWatchedFilesParams>(n.params) else {
                    continue;
                };
                changed.extend(
                    (p.changes.iter().filter_map(|c| uri_to_path(&c.uri)))
                        .filter(|p| !self.docs.contains_key(p)),
                );
            } else if n.method == DidSaveTextDocument::METHOD {
                // the document was analysed as it is in the editor already
            } else if let Some(path) = self.sync_document(n) {
                changed.push(path);
            }
        }
        if changed.is_empty() {
            return vec![];
        }
        // the changed files, what imports them, and open documents with an import that did not
        // resolve (it may resolve now)
        let mut entries = changed.clone();
        for path in &changed {
            entries.extend(self.dependents(path));
        }
        entries.extend(
            (self.docs.keys())
                .filter(|d| {
                    self.published.get(*d).is_some_and(|ds| {
                        ds.iter()
                            .any(|(_, d)| diag_code(d) == codes::MISSING_MODULE)
                    })
                })
                .cloned(),
        );
        self.refresh(entries)
    }

    /// Apply a document open, change, save or close; returns the document's path.
    fn sync_document(&mut self, n: Notification) -> Option<PathBuf> {
        fn params<T: serde::de::DeserializeOwned>(n: Notification) -> Option<T> {
            serde_json::from_value(n.params).ok()
        }
        Some(match n.method.as_str() {
            DidOpenTextDocument::METHOD => {
                let p: DidOpenTextDocumentParams = params(n)?;
                let path = uri_to_path(&p.text_document.uri)?;
                self.docs.insert(path.clone(), p.text_document.text);
                self.versions.insert(path.clone(), p.text_document.version);
                path
            }
            DidChangeTextDocument::METHOD => {
                let p: DidChangeTextDocumentParams = params(n)?;
                let path = uri_to_path(&p.text_document.uri)?;
                let mut text = self.docs.remove(&path).unwrap_or_default();
                for change in p.content_changes {
                    match change.range {
                        Some(r) => {
                            let (s, e) =
                                (pos_to_offset(&text, r.start), pos_to_offset(&text, r.end));
                            text.replace_range(s.min(e)..e, &change.text);
                        }
                        None => text = change.text,
                    }
                }
                self.docs.insert(path.clone(), text);
                self.versions.insert(path.clone(), p.text_document.version);
                path
            }
            DidCloseTextDocument::METHOD => {
                let p: DidCloseTextDocumentParams = params(n)?;
                let path = uri_to_path(&p.text_document.uri)?;
                self.docs.remove(&path);
                self.versions.remove(&path);
                self.asts.borrow_mut().remove(&path);
                // the file is now analysed as it is on disk (or forgotten when it is not)
                path
            }
            _ => return None,
        })
    }

    /// Analyse an entry file; returns diagnostics per file.
    fn analyze(&mut self, entry: &Path) -> Vec<(PathBuf, Diagnostic)> {
        let mut sm = SourceMap::default();
        let mut warnings = Vec::new();
        let mut index = None;
        let mut imports = HashMap::new();
        let mut clean = false;
        let mut entry_ast = None;
        let mut types = crate::types::Types::default();
        let mut loops = crate::lint::Loops::default();
        let errors =
            match crate::modules::load_with(&mut sm, entry, &self.docs, Some(&mut self.parses)) {
                Err(errs) => errs,
                Ok((graph, mut errors)) => {
                    let loaded = errors.is_empty();
                    entry_ast = Some(std::rc::Rc::clone(&graph.modules[0].ast));
                    for (alias, &m) in &graph.modules[0].imports {
                        imports.insert(alias.clone(), graph.modules[m].path.clone());
                    }
                    let (mut p, errs, ix) = crate::check::check(graph, true);
                    clean = loaded && errs.is_empty();
                    errors.extend(errs);
                    if let Err(errs) = crate::eval::Evaluator::run(&mut p, &sm, false) {
                        errors.extend(errs);
                    }
                    if clean {
                        warnings = crate::lint::race_warnings(&p);
                        loops = crate::lint::loops(&p, &sm);
                    }
                    index = Some(ix);
                    types = std::mem::take(&mut p.types);
                    errors
                }
            };
        use DiagnosticSeverity as Sev;
        let tag = |sev, code| move |d| (d, sev, code);
        // loops that never end are information; the code after one is faded: unreachable
        // code is a warning in debug builds and an error in release builds (lints, and so
        // `loops`, only run on programs that loaded)
        let diags = (errors.into_iter().map(tag(Sev::ERROR, None)))
            .chain(warnings.into_iter().map(tag(Sev::WARNING, None)))
            .chain(
                loops
                    .infinite
                    .into_iter()
                    .map(tag(Sev::INFORMATION, Some("infinite-loop"))),
            )
            .chain(
                (loops.unreachable.into_iter()).map(tag(Sev::WARNING, Some("unreachable-code"))),
            );
        let mut out: Vec<_> = (diags.filter(|_| !sm.files.is_empty()))
            .map(|(d, sev, code)| {
                let faded = code == Some("unreachable-code");
                let tags = faded.then(|| vec![DiagnosticTag::UNNECESSARY]);
                to_diagnostic(&sm, d, sev, code, tags)
            })
            .collect();
        // keep the previous index when the file did not load
        if let Some(index) = index {
            let decl_at = index
                .decls
                .iter()
                .enumerate()
                .map(|(i, d)| (d.span, i))
                .collect();
            let a = Analysis {
                sm,
                index,
                types,
                imports,
                decl_at,
                clean,
            };
            // the entry's syntax tree, as loaded: also what requests on this version use
            if let (Some(ast), Some(f)) = (entry_ast, a.sm.files.first()) {
                let version = self.versions.get(entry).copied();
                let text = version.is_none().then(|| f.text.clone());
                out.extend(actions::warnings(&a, entry, &ast));
                (self.asts.borrow_mut()).insert(entry.to_path_buf(), (version, text, ast));
            }
            self.analyses.insert(entry.to_path_buf(), a);
        }
        out
    }

    // ------------------------------------------------------------------ requests

    fn request(&mut self, req: Request) -> Response {
        let id = req.id.clone();
        if matches!(
            req.method.as_str(),
            "workspace/symbol"
                | "textDocument/codeLens"
                | "workspace/willRenameFiles"
                | "experimental/ssr"
                | "textDocument/references"
                | "textDocument/rename"
                | "callHierarchy/incomingCalls"
        ) {
            self.index_some(usize::MAX);
        }
        let params = req.params;
        let result = match req.method.as_str() {
            HoverRequest::METHOD => handle(params, |p| self.hover(p)),
            GotoDefinition::METHOD | "textDocument/declaration" => {
                handle(params, |p| self.definition(p))
            }
            DocumentSymbolRequest::METHOD => handle(params, |p| self.symbols(p)),
            Completion::METHOD => handle(params, |p| self.completion(p)),
            "textDocument/references" => handle(params, |p| self.references(p)),
            "textDocument/documentHighlight" => handle(params, |p| self.highlights(p)),
            "textDocument/prepareRename" => handle(params, |p| self.prepare_rename(p)),
            "textDocument/rename" => handle_fallible(params, |p| self.rename(p)),
            "textDocument/signatureHelp" => handle(params, |p| self.signature_help(p)),
            "textDocument/foldingRange" => handle(params, |p| self.folding(p)),
            "workspace/symbol" => handle(params, |p| self.workspace_symbols(p)),
            "textDocument/formatting" => handle(params, |p: DocumentFormattingParams| {
                self.formatting(&p.text_document.uri, None)
            }),
            "textDocument/codeAction" => handle(params, |p| self.code_actions(p)),
            "textDocument/typeDefinition" => handle(params, |p| self.type_definition(p)),
            "textDocument/inlayHint" => handle(params, |p| self.inlay_hints(p)),
            "textDocument/semanticTokens/full" => handle(params, |p: SemanticTokensParams| {
                self.semantic_tokens(&p.text_document.uri, None)
            }),
            "textDocument/semanticTokens/range" => {
                handle(params, |p: SemanticTokensRangeParams| {
                    self.semantic_tokens(&p.text_document.uri, Some(p.range))
                })
            }
            "textDocument/prepareCallHierarchy" => {
                handle(params, |p| self.prepare_call_hierarchy(p))
            }
            "callHierarchy/incomingCalls" => handle(params, |p| self.incoming_calls(p)),
            "callHierarchy/outgoingCalls" => handle(params, |p| self.outgoing_calls(p)),
            "textDocument/selectionRange" => handle(params, |p| self.selection_ranges(p)),
            "textDocument/documentLink" => handle(params, |p| self.document_links(p)),
            "workspace/willRenameFiles" => handle(params, |p| self.will_rename_files(p)),
            "textDocument/onTypeFormatting" => handle(params, |p| self.on_type_formatting(p)),
            // the parsed syntax tree, for debugging (like rust-analyzer's "view syntax tree")
            "ncc/syntaxTree" => Ok(serde_json::from_value::<TextDocumentIdentifier>(
                params.get("textDocument").cloned().unwrap_or_default(),
            )
            .ok()
            .and_then(|d| {
                let (path, text) = self.source(&d.uri)?;
                let module = self.module_of(&path, &text);
                Some(serde_json::Value::String(format!("{module:#?}")))
            })),
            "textDocument/codeLens" => handle(params, |p| self.code_lenses(p)),
            "textDocument/diagnostic" => handle(params, |p| self.pull_diagnostics(p)),
            "experimental/joinLines" => handle(params, |p| self.join_lines(p)),
            "experimental/ssr" => handle_fallible(params, |p| self.ssr(p)),
            "textDocument/rangeFormatting" => handle(params, |p: DocumentRangeFormattingParams| {
                self.formatting(&p.text_document.uri, Some(p.range))
            }),
            method => {
                let msg = format!("unsupported request `{method}`");
                return Response::new_err(id, lsp_server::ErrorCode::MethodNotFound as i32, msg);
            }
        };
        let msg = match result {
            Ok(Some(v)) => return Response::new_ok(id, v),
            Ok(None) => "invalid parameters".into(),
            Err(msg) => msg,
        };
        Response::new_err(id, lsp_server::ErrorCode::InvalidParams as i32, msg)
    }
}

/// How long the server waits for the next message before analysing: an edit for the next
/// edit, and workspace indexing for the client to go quiet.
const DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(20);

/// A document's syntax tree: the version it was parsed at when open, its text when not.
type DocAst = (Option<i32>, Option<String>, std::rc::Rc<ast::Module>);

/// Modules that can be imported, as (name, import path).
type Importable = std::rc::Rc<[(String, String)]>;

/// Importable modules found by scanning directories, valid while none of them changes.
struct ImportableScan {
    modules: Importable,
    /// the directories scanned, after their modification times when scanned
    dirs: Vec<(Option<std::time::SystemTime>, PathBuf)>,
}

fn modified(dir: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(dir).and_then(|m| m.modified()).ok()
}

/// What a request's handler gives: its serialized result, `None` for parameters that do not
/// deserialize, or an error message.
type Handled = Result<Option<serde_json::Value>, String>;

/// Deserialize a request's parameters, run its handler and serialize the result.
fn handle<P: serde::de::DeserializeOwned, R: serde::Serialize>(
    params: serde_json::Value,
    f: impl FnOnce(P) -> R,
) -> Handled {
    handle_fallible(params, |p| Ok(f(p)))
}

/// Like `handle`, for a handler that can reject its parameters with a message.
fn handle_fallible<P: serde::de::DeserializeOwned, R: serde::Serialize>(
    params: serde_json::Value,
    f: impl FnOnce(P) -> Result<R, String>,
) -> Handled {
    let Ok(p) = serde_json::from_value(params) else {
        return Ok(None);
    };
    Ok(Some(serde_json::to_value(f(p)?).unwrap()))
}
