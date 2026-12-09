//! Recursive-descent parser producing [`ast::Module`].

mod expr;
mod stmt;
mod types;

use crate::ast::*;
use crate::diag::{Diag, Result, Span};
use crate::lexer::{StrPart, Tok, Token};

pub const KEYWORDS: &[&str] = &[
    "fn", "return", "if", "else", "while", "for", "in", "break", "continue", "mut", "mutex",
    "lock", "struct", "enum", "type", "import", "as", "extern", "pub", "test", "assert", "true",
    "false", "none", "and", "or", "not", "try", "catch", "throw", "async", "await", "fut",
];

pub fn is_keyword(s: &str) -> bool {
    KEYWORDS.contains(&s)
}

/// A struct or enum body: the name and its span, type parameters, members and closing brace.
type TypeBody<T> = ((String, Span), Vec<GenericParam>, Vec<T>, Span);

/// Saved parser state for speculative backtracking, including any `>>`/`>=` token splits.
#[derive(Clone, Copy)]
struct Checkpoint {
    pos: usize,
    splits: usize,
}

pub struct Parser {
    toks: Vec<Token>,
    pos: usize,
    file: u32,
    /// When set, `Name {` is not parsed as a struct literal unless followed by `.`
    no_struct: bool,
    /// errors recovered from so far
    errors: Vec<Diag>,
    /// source text (for indentation-aware error recovery); empty for sub-parsers
    src: String,
    /// token index where the current statement started
    stmt_start: usize,
    /// set when a statement recovered from an error itself
    recovered: bool,
    /// tokens split by `expect_gt`, with their original value (undone on backtrack)
    splits: Vec<(usize, Token)>,
}

/// Parse a module, recovering from errors at statement boundaries. Returns the items that
/// parsed and every error found.
pub fn parse_module_recover(src: &str, file: u32) -> (Module, Vec<Diag>) {
    let (toks, lex_errors) = crate::lexer::lex_all(src, file, 0);
    parse_tokens(toks, lex_errors, src, file)
}

/// Like `parse_module_recover`, also returning the comment byte ranges from the same lex pass.
pub fn parse_module_with_comments(
    src: &str,
    file: u32,
) -> (Module, Vec<(usize, usize)>, Vec<Diag>) {
    let (toks, lex_errors, comments) = crate::lexer::lex_with_comments(src, file, 0);
    let (m, errors) = parse_tokens(toks, lex_errors, src, file);
    (m, comments, errors)
}

fn parse_tokens(
    toks: Vec<Token>,
    lex_errors: Vec<Diag>,
    src: &str,
    file: u32,
) -> (Module, Vec<Diag>) {
    let mut p = Parser::new(toks, file, src.to_string());
    p.errors = lex_errors;
    let m = p.module();
    let mut errors = p.errors;
    errors.dedup_by(|a, b| a.span == b.span && a.msg == b.msg);
    (m, errors)
}

/// Run `f` on a parser over `src`; its result when it reads all of `src`. For the language
/// server, which reads types and signatures out of code being written.
fn parse_all<T>(src: &str, f: impl FnOnce(&mut Parser) -> Result<T>) -> Option<T> {
    let (toks, errors) = crate::lexer::lex_all(src, 0, 0);
    if !errors.is_empty() {
        return None;
    }
    let mut p = Parser::new(toks, 0, src.to_string());
    let out = f(&mut p).ok()?;
    p.skip_nl();
    p.at(&Tok::Eof).then_some(out)
}

/// `src` as a type: `int[]`, `(fn(T) str)`, `Box<int>`.
pub fn parse_type_text(src: &str) -> Option<TypeExpr> {
    parse_all(src, Parser::parse_type)
}

/// `src` as generic arguments in their brackets: `<int, 3>`.
pub fn parse_generic_args_text(src: &str) -> Option<Vec<TypeExpr>> {
    parse_all(src, Parser::generic_args)
}

/// `src` as a function header: `fn name<type T>(T a) int`, or `fn(int a) str` for a literal.
pub fn parse_fn_header_text(src: &str) -> Option<FnSig> {
    parse_all(src, |p| {
        p.expect_kw("fn")?;
        if matches!(p.peek(), Tok::Ident(_)) {
            return p.fn_sig(false);
        }
        let start = p.span();
        let (params, ret) = p.params_and_ret()?;
        Ok(FnSig {
            name: String::new(),
            type_params: vec![],
            params,
            ret,
            span: start,
        })
    })
}

impl Parser {
    fn new(toks: Vec<Token>, file: u32, src: String) -> Self {
        Self {
            toks,
            pos: 0,
            file,
            no_struct: false,
            errors: vec![],
            src,
            stmt_start: 0,
            recovered: false,
            splits: vec![],
        }
    }

    fn checkpoint(&self) -> Checkpoint {
        Checkpoint {
            pos: self.pos,
            splits: self.splits.len(),
        }
    }

    fn restore(&mut self, cp: Checkpoint) {
        self.pos = cp.pos;
        for (i, t) in self.splits.drain(cp.splits..).rev() {
            self.toks[i] = t;
        }
    }

    /// Run `f` with struct literals allowed (`no_struct` false) or not, restoring the setting.
    fn with_no_struct<T>(&mut self, no_struct: bool, f: impl FnOnce(&mut Self) -> T) -> T {
        let saved = std::mem::replace(&mut self.no_struct, no_struct);
        let r = f(self);
        self.no_struct = saved;
        r
    }

    /// Comma-separated items up to `close` (consumed), with newlines allowed around them and
    /// an optional trailing comma.
    fn list<T>(
        &mut self,
        close: &Tok,
        mut item: impl FnMut(&mut Self) -> Result<T>,
    ) -> Result<Vec<T>> {
        let mut out = Vec::new();
        self.skip_nl();
        while !self.at(close) {
            out.push(item(self)?);
            self.skip_nl();
            if !self.eat(&Tok::Comma) {
                break;
            }
            self.skip_nl();
        }
        self.expect(close)?;
        Ok(out)
    }

    fn peek(&self) -> &Tok {
        &self.toks[self.pos].tok
    }
    fn peek_n(&self, n: usize) -> &Tok {
        let i = (self.pos + n).min(self.toks.len() - 1);
        &self.toks[i].tok
    }
    fn span(&self) -> Span {
        self.toks[self.pos].span
    }
    fn prev_span(&self) -> Span {
        self.toks[self.pos.saturating_sub(1)].span
    }
    fn bump(&mut self) -> Span {
        let sp = self.span();
        if self.pos < self.toks.len() - 1 {
            self.pos += 1;
        }
        sp
    }
    fn at(&self, t: &Tok) -> bool {
        self.peek() == t
    }
    fn at_kw(&self, kw: &str) -> bool {
        matches!(self.peek(), Tok::Ident(s) if s == kw)
    }
    /// Consume the current token if `at` (a check of it) holds.
    fn bump_if(&mut self, at: bool) -> bool {
        if at {
            self.bump();
        }
        at
    }
    fn eat(&mut self, t: &Tok) -> bool {
        self.bump_if(self.at(t))
    }
    fn eat_kw(&mut self, kw: &str) -> bool {
        self.bump_if(self.at_kw(kw))
    }
    fn expect(&mut self, t: &Tok) -> Result<Span> {
        if self.at(t) {
            Ok(self.bump())
        } else {
            Err(Diag::new(
                self.span(),
                format!(
                    "I expected {}, but found {}.",
                    t.describe(),
                    self.peek().describe()
                ),
            )
            .with_title("SYNTAX PROBLEM")
            .with_label(format!("expected {} here", t.describe())))
        }
    }
    fn expect_kw(&mut self, kw: &str) -> Result<()> {
        if self.eat_kw(kw) {
            Ok(())
        } else {
            Err(Diag::new(
                self.span(),
                format!("I expected `{kw}`, but found {}.", self.peek().describe()),
            )
            .with_title("SYNTAX PROBLEM")
            .with_label(format!("expected `{kw}` here")))
        }
    }
    /// Expect `>`, splitting `>>` / `>=` tokens when needed.
    fn expect_gt(&mut self) -> Result<()> {
        match self.peek().clone() {
            Tok::Gt => self.expect(&Tok::Gt).map(drop),
            // keep what follows the `>`: `>>` -> `>`, `>=` -> `=`
            t @ (Tok::Shr | Tok::Ge) => {
                self.splits.push((self.pos, self.toks[self.pos].clone()));
                let tok = &mut self.toks[self.pos];
                tok.tok = if t == Tok::Shr { Tok::Gt } else { Tok::Assign };
                tok.span.start += 1;
                Ok(())
            }
            t => Err(Diag::new(
                self.span(),
                format!(
                    "I expected `>` to close the generic list, but found {}.",
                    t.describe()
                ),
            )
            .with_title("SYNTAX PROBLEM")
            .with_label("expected `>` here")),
        }
    }
    fn ident(&mut self) -> Result<(String, Span)> {
        match self.peek().clone() {
            Tok::Ident(s) if !is_keyword(&s) => {
                let sp = self.bump();
                Ok((s, sp))
            }
            t => Err(Diag::new(
                self.span(),
                format!("I expected an identifier, but found {}.", t.describe()),
            )
            .with_title("SYNTAX PROBLEM")),
        }
    }
    /// An identifier, or `_`.
    fn ident_or_wild(&mut self) -> Result<(String, Span)> {
        if self.at_kw("_") {
            return Ok(("_".into(), self.bump()));
        }
        self.ident()
    }
    fn skip_nl(&mut self) {
        while self.at(&Tok::Newline) {
            self.bump();
        }
    }
    /// Parse a declaration's value. On error the error is recorded and the statement is
    /// skipped, but the declaration is kept (with an `Error` value) so that its variables
    /// still exist and later uses don't report follow-up errors.
    fn decl_value(&mut self) -> Expr {
        let at = self.span();
        match self.expr() {
            Ok(e) => e,
            Err(d) => {
                let start = self.stmt_start;
                self.recover(d, start);
                self.recovered = true;
                Expr {
                    kind: ExprKind::Error,
                    span: at,
                }
            }
        }
    }

    fn end_stmt(&mut self) -> Result<()> {
        if std::mem::take(&mut self.recovered) {
            // the statement already skipped to the start of the next one
            return Ok(());
        }
        match self.peek() {
            Tok::Newline => {
                self.skip_nl();
                Ok(())
            }
            Tok::RBrace | Tok::Eof => Ok(()),
            t => Err(Diag::new(
                self.span(),
                format!(
                    "I expected the end of the statement, but found {}.",
                    t.describe()
                ),
            )
            .with_title("SYNTAX PROBLEM")
            .with_hint("Put each statement on its own line.")),
        }
    }

    // ---------------------------------------------------------------- items

    fn module(&mut self) -> Module {
        let mut items = Vec::new();
        self.skip_nl();
        while !self.at(&Tok::Eof) {
            let start = self.pos;
            let r = self.item(&mut items).and_then(|_| self.end_stmt());
            if let Err(d) = r {
                self.recover(d, start);
            }
        }
        Module { items }
    }

    /// Column (in bytes) of a token, or None when the source is unavailable.
    fn column(&self, tok: usize) -> Option<usize> {
        if self.src.is_empty() {
            return None;
        }
        let off = (self.toks[tok].span.start as usize).min(self.src.len());
        Some(off - self.src[..off].rfind('\n').map_or(0, |i| i + 1))
    }

    /// Brackets opened between `from` and `to` (token indices) that are still unclosed.
    fn open_brackets(&self, from: usize, to: usize) -> Vec<usize> {
        let mut open = Vec::new();
        for (i, t) in self.toks[from..to].iter().enumerate() {
            match t.tok {
                Tok::LParen | Tok::LBracket | Tok::LBrace => open.push(from + i),
                Tok::RParen | Tok::RBracket | Tok::RBrace => {
                    open.pop();
                }
                _ => {}
            }
        }
        open
    }

    /// Skip to the end of the line, past brackets opened on it (`depth` were already open).
    fn skip_line(&mut self, mut depth: i32) {
        loop {
            match self.peek() {
                Tok::Eof => break,
                Tok::Newline if depth <= 0 => {
                    self.skip_nl();
                    break;
                }
                Tok::LBrace | Tok::LParen | Tok::LBracket => depth += 1,
                Tok::RBrace if depth <= 0 => break,
                Tok::RBrace | Tok::RParen | Tok::RBracket => depth -= 1,
                _ => {}
            }
            self.bump();
        }
    }

    /// Record an error and skip to the start of the next statement.
    fn recover(&mut self, d: Diag, start: usize) {
        let err_tok = self.pos.min(self.toks.len() - 1);
        let open = self.open_brackets(start, err_tok);
        // If the statement broke on a later line (e.g. an unclosed bracket swallowed the
        // newline) and that line is indented no deeper than the statement itself, the line is
        // most likely a new statement: resume there instead of skipping it.
        let line_start = (start + 1..=err_tok)
            .rev()
            .find(|&i| self.toks[i - 1].tok == Tok::Newline && self.toks[i].tok != Tok::Newline);
        if let (Some(i), Some(sc)) = (line_start, self.column(start))
            && self.column(i).is_some_and(|c| c <= sc)
        {
            // report the bracket that was left open rather than the token after it
            let d = match open.iter().rev().find(|&&b| b < i) {
                Some(&b) => {
                    let (what, close) = match self.toks[b].tok {
                        Tok::LParen => ("(", ")"),
                        Tok::LBracket => ("[", "]"),
                        _ => ("{", "}"),
                    };
                    Diag::new(self.toks[b].span, format!("This `{what}` is never closed."))
                        .with_title("UNCLOSED DELIMITER")
                        .with_label(format!("opened here without a matching `{close}`"))
                        .with_hint(format!("Add a matching `{close}` to close this `{what}`."))
                }
                None => d,
            };
            self.errors.push(d);
            self.pos = i;
            return;
        }
        self.errors.push(d);
        // skip to the end of the statement, including brackets it already opened
        self.skip_line(open.len() as i32);
        if self.pos == start && !self.at(&Tok::Eof) {
            self.bump();
            self.skip_nl();
        }
        // lines indented deeper than the broken statement belong to it
        if let Some(sc) = self.column(start) {
            while !matches!(self.peek(), Tok::Eof | Tok::RBrace)
                && self.column(self.pos).is_some_and(|c| c > sc)
            {
                self.skip_line(0);
            }
        }
    }

    fn item(&mut self, items: &mut Vec<Item>) -> Result<()> {
        self.stmt_start = self.pos;
        let start = self.span();
        let public = self.eat_kw("pub");
        if self.at_kw("import") {
            if public {
                return Err(Diag::new(start, "Imports cannot be marked `pub`.")
                    .with_title("SYNTAX PROBLEM")
                    .with_hint("Remove `pub` from this `import` block."));
            }
            self.bump();
            self.expect(&Tok::LBrace)?;
            self.skip_nl();
            while !self.at(&Tok::RBrace) {
                let sp = self.span();
                let path = self.plain_string("import path")?;
                self.expect_kw("as")?;
                let (alias, asp) = self.ident()?;
                items.push(Item::Import(Import {
                    path,
                    alias,
                    span: sp.to(asp),
                    alias_span: asp,
                }));
                self.eat(&Tok::Comma);
                self.skip_nl();
            }
            self.bump();
            return Ok(());
        }
        let item = if self.at_kw("extern") {
            if public {
                return Err(Diag::new(start, "Extern blocks cannot be marked `pub`.")
                    .with_title("SYNTAX PROBLEM")
                    .with_hint("Remove `pub` from this `extern` block."));
            }
            self.bump();
            let path = self.plain_string("extern path")?;
            self.expect_kw("as")?;
            let (alias, alias_span) = self.ident()?;
            self.expect(&Tok::LBrace)?;
            self.skip_nl();
            let mut fns = Vec::new();
            while !self.at(&Tok::RBrace) {
                if self.at_kw("pub") {
                    return Err(Diag::new(
                        self.span(),
                        "Functions in `extern` blocks cannot be marked `pub`.",
                    )
                    .with_title("SYNTAX PROBLEM")
                    .with_hint(
                        "Wrap an extern function in a `pub fn` if you want to re-export it.",
                    ));
                }
                self.expect_kw("fn")?;
                let sig = self.fn_sig(true)?;
                self.expect(&Tok::Assign)?;
                let symbol = self.plain_string("extern symbol")?;
                fns.push(ExternFn { sig, symbol });
                self.end_stmt()?;
            }
            let end = self.bump();
            Item::Extern(ExternDecl {
                path,
                alias,
                fns,
                span: start.to(end),
                alias_span,
            })
        } else if self.at_kw("struct") {
            let ((name, name_span), type_params, fields, end) = self.type_body(Self::param)?;
            Item::Struct(StructDecl {
                name,
                type_params,
                fields,
                public,
                span: start.to(end),
                name_span,
            })
        } else if self.at_kw("enum") {
            let ((name, name_span), type_params, variants, end) = self.type_body(|p| {
                let (name, span) = p.ident()?;
                let payload = if p.eat(&Tok::LParen) {
                    p.list(&Tok::RParen, Self::parse_type)?
                } else {
                    vec![]
                };
                Ok(Variant {
                    name,
                    payload,
                    span,
                })
            })?;
            Item::Enum(EnumDecl {
                name,
                type_params,
                variants,
                public,
                span: start.to(end),
                name_span,
            })
        } else if self.at_kw("type") {
            self.bump();
            let (name, name_span) = self.ident()?;
            self.expect(&Tok::Assign)?;
            let ty = self.parse_type()?;
            Item::Type(TypeDecl {
                name,
                ty,
                public,
                span: start.to(self.prev_span()),
                name_span,
            })
        } else if self.at_kw("fn")
            && matches!(self.peek_n(1), Tok::Ident(_))
            && !matches!(self.peek_n(2), Tok::Assign)
        {
            self.bump();
            let sig = self.fn_sig(false)?;
            let body = self.block()?;
            Item::Fn(FnDecl { sig, body, public })
        } else if self.at_kw("test") {
            if public {
                return Err(Diag::new(start, "Tests cannot be marked `pub`.")
                    .with_title("SYNTAX PROBLEM")
                    .with_hint("Remove `pub` from this `test` block."));
            }
            self.bump();
            let name_span = self.span();
            let name = self.plain_string("test name")?;
            let body = self.block()?;
            Item::Test(Test {
                name,
                body,
                span: start.to(self.prev_span()),
                name_span,
            })
        } else {
            let stmt = self.stmt(public)?;
            if public && !matches!(stmt.kind, StmtKind::VarDecl { .. }) {
                return Err(Diag::new(start, "Only declarations can be marked `pub`.")
                    .with_title("SYNTAX PROBLEM")
                    .with_hint("`pub` can be placed on top-level `fn`, `struct`, `enum`, `type`, or variable declarations."));
            }
            Item::Stmt(stmt)
        };
        items.push(item);
        Ok(())
    }

    /// `struct` or `enum` (at the keyword) `Name<params> { member, ... }`: the name, type
    /// parameters, members and the closing brace's span.
    fn type_body<T>(
        &mut self,
        mut member: impl FnMut(&mut Self) -> Result<T>,
    ) -> Result<TypeBody<T>> {
        self.bump();
        let name = self.ident()?;
        let type_params = self.type_params()?;
        self.expect(&Tok::LBrace)?;
        self.skip_nl();
        let mut members = Vec::new();
        while !self.at(&Tok::RBrace) {
            members.push(member(self)?);
            self.eat(&Tok::Comma);
            self.end_stmt()?;
        }
        Ok((name, type_params, members, self.bump()))
    }

    fn plain_string(&mut self, what: &str) -> Result<String> {
        let t = self.peek().clone();
        let sp = self.bump();
        match t {
            Tok::Str(parts) => match parts.as_slice() {
                [StrPart::Lit(s)] => Ok(s.clone()),
                _ => Err(
                    Diag::new(sp, format!("A {what} must be a plain string literal."))
                        .with_title("SYNTAX PROBLEM")
                        .with_hint("Remove any `{...}` interpolation from this string."),
                ),
            },
            t => Err(Diag::new(
                sp,
                format!("I expected a {what} string, but found {}.", t.describe()),
            )
            .with_title("SYNTAX PROBLEM")),
        }
    }

    /// After `fn`: `name<type T>(params) ret`
    fn fn_sig(&mut self, is_extern: bool) -> Result<FnSig> {
        let (name, sp) = self.ident()?;
        let type_params = if is_extern {
            vec![]
        } else {
            self.type_params()?
        };
        let (params, ret) = self.params_and_ret()?;
        Ok(FnSig {
            name,
            type_params,
            params,
            ret,
            span: sp,
        })
    }

    fn params_and_ret(&mut self) -> Result<(Vec<Param>, Option<TypeExpr>)> {
        self.expect(&Tok::LParen)?;
        let params = self.list(&Tok::RParen, Self::param)?;
        let ret = self.ret_type()?;
        Ok((params, ret))
    }

    /// A parameter or struct field: `T name`
    fn param(&mut self) -> Result<Param> {
        let ty = self.parse_type()?;
        let (name, span) = self.ident()?;
        Ok(Param { ty, name, span })
    }

    fn ret_type(&mut self) -> Result<Option<TypeExpr>> {
        match self.peek() {
            Tok::LBrace | Tok::Assign | Tok::Newline | Tok::RParen | Tok::Eof => Ok(None),
            Tok::Bang => {
                let sp = self.bump();
                let void = TypeExpr::Named {
                    module: None,
                    name: "void".into(),
                    args: vec![],
                    span: sp,
                };
                Ok(Some(TypeExpr::ErrorUnion(Box::new(void), sp)))
            }
            _ => Ok(Some(self.parse_type()?)),
        }
    }
}
