//! Blocks, statements and variable declarations.

use crate::ast::*;
use crate::diag::{Diag, Result};
use crate::lexer::Tok;

use super::{Parser, is_keyword};

impl Parser {
    pub(super) fn block(&mut self) -> Result<Block> {
        let start = self.expect(&Tok::LBrace)?;
        self.with_no_struct(false, |p| {
            p.skip_nl();
            let mut stmts = Vec::new();
            while !p.at(&Tok::RBrace) {
                if p.at(&Tok::Eof) {
                    return Err(Diag::new(start, "This `{` block is never closed.")
                        .with_title("UNCLOSED DELIMITER")
                        .with_label("block opened here without a matching `}`")
                        .with_hint("Add a closing `}` for this block."));
                }
                let at = p.pos;
                match p.stmt(false).and_then(|s| p.end_stmt().map(|_| s)) {
                    Ok(s) => stmts.push(s),
                    Err(d) => p.recover(d, at),
                }
            }
            let end = p.bump();
            Ok(Block {
                stmts,
                span: start.to(end),
            })
        })
    }

    fn label(&mut self) -> Option<String> {
        if let (Tok::Ident(name), Tok::Colon) = (self.peek().clone(), self.peek_n(1).clone())
            && !is_keyword(&name)
            && let Tok::Ident(k) = self.peek_n(2)
            && matches!(k.as_str(), "while" | "for" | "if" | "lock")
        {
            self.bump();
            self.bump();
            return Some(name);
        }
        None
    }

    fn break_label(&mut self) -> Result<Option<String>> {
        (self.eat(&Tok::Colon).then(|| Ok(self.ident()?.0))).transpose()
    }

    fn at_stmt_end(&self) -> bool {
        matches!(self.peek(), Tok::Newline | Tok::RBrace | Tok::Eof)
    }

    pub(super) fn stmt(&mut self, public: bool) -> Result<Stmt> {
        let saved_start = self.stmt_start;
        self.stmt_start = self.pos;
        let r = self.stmt_inner(public);
        self.stmt_start = saved_start;
        r
    }

    fn stmt_inner(&mut self, public: bool) -> Result<Stmt> {
        let start = self.span();
        let label = self.label();
        if let Some(label) = label {
            let mut s = self.stmt(false)?;
            match &mut s.kind {
                StmtKind::While { label: l, .. }
                | StmtKind::For { label: l, .. }
                | StmtKind::Lock { label: l, .. } => *l = Some(label),
                StmtKind::Expr(Expr {
                    kind: ExprKind::If(ife),
                    ..
                }) => ife.label = Some(label),
                _ => {
                    return Err(Diag::new(
                        start,
                        "Labels can only be placed on loops (`while`, `for`), `if`, or `lock`.",
                    )
                    .with_title("SYNTAX PROBLEM"));
                }
            }
            return Ok(s);
        }
        let kind = match self.peek().clone() {
            _ if self.eat_kw("return") => {
                if self.at_stmt_end() {
                    StmtKind::Return(None)
                } else {
                    let mut items = vec![self.expr()?];
                    while self.eat(&Tok::Comma) {
                        items.push(self.expr()?);
                    }
                    StmtKind::Return(Some(if items.len() == 1 {
                        items.remove(0)
                    } else {
                        Expr {
                            span: items[0].span.to(self.prev_span()),
                            kind: ExprKind::Tuple(items),
                        }
                    }))
                }
            }
            _ if self.eat_kw("throw") => StmtKind::Throw(self.expr()?),
            _ if self.eat_kw("break") => {
                let label = self.break_label()?;
                let value = (label.is_none() && !self.at_stmt_end()).then(|| self.expr());
                let value = value.transpose()?;
                StmtKind::Break { label, value }
            }
            _ if self.eat_kw("continue") => StmtKind::Continue(self.break_label()?),
            _ if self.eat_kw("assert") => StmtKind::Assert(self.expr()?),
            _ if self.eat_kw("while") => {
                let cond = self.no_struct_expr()?;
                let body = self.block()?;
                StmtKind::While {
                    label: None,
                    cond,
                    body,
                }
            }
            _ if self.eat_kw("for") => {
                let (var, var_span) = self.ident()?;
                self.expect_kw("in")?;
                let iter = self.no_struct_expr()?;
                let body = self.block()?;
                StmtKind::For {
                    label: None,
                    var,
                    var_span,
                    iter,
                    body,
                }
            }
            _ if self.eat_kw("lock") => {
                let (name, name_span) = self.ident()?;
                let body = self.block()?;
                StmtKind::Lock {
                    label: None,
                    name,
                    name_span,
                    body,
                }
            }
            Tok::LBrace => StmtKind::Block(self.block()?),
            Tok::Ident(k) if k == "fn" && matches!(self.peek_n(1), Tok::Ident(_)) => {
                self.bump();
                if matches!(self.peek_n(1), Tok::Assign) {
                    let (name, name_span) = self.ident()?;
                    self.bump();
                    let value = self.expr()?;
                    StmtKind::FnVar {
                        name,
                        name_span,
                        value,
                    }
                } else {
                    let sig = self.fn_sig(false)?;
                    let body = self.block()?;
                    StmtKind::Fn(FnDecl {
                        sig,
                        body,
                        public: false,
                    })
                }
            }
            Tok::Ident(k) if k == "_" && matches!(self.peek_n(1), Tok::Assign) => {
                self.bump();
                self.bump();
                StmtKind::Discard(self.expr()?)
            }
            Tok::Ident(k) if k == "mut" || k == "mutex" => {
                self.bump();
                let targets = self.decl_targets()?;
                self.expect(&Tok::Assign)?;
                let value = self.decl_value();
                StmtKind::VarDecl {
                    public,
                    mutable: k == "mut",
                    mutex: k == "mutex",
                    targets,
                    value,
                }
            }
            _ => {
                // try a declaration first
                let cp = self.checkpoint();
                if let Ok(targets) = self.decl_targets()
                    && self.eat(&Tok::Assign)
                {
                    let value = self.decl_value();
                    StmtKind::VarDecl {
                        public,
                        mutable: false,
                        mutex: false,
                        targets,
                        value,
                    }
                } else {
                    self.restore(cp);
                    let e = self.expr()?;
                    if self.eat(&Tok::Assign) {
                        let value = self.expr()?;
                        StmtKind::Assign { target: e, value }
                    } else {
                        StmtKind::Expr(e)
                    }
                }
            }
        };
        Ok(Stmt {
            kind,
            span: start.to(self.prev_span()),
        })
    }

    fn decl_targets(&mut self) -> Result<Vec<DeclTarget>> {
        let mut out = Vec::new();
        loop {
            let start = self.span();
            let ty = self.parse_type()?;
            let (name, nsp) = self.ident_or_wild()?;
            out.push(DeclTarget {
                ty,
                name,
                span: start.to(nsp),
                name_span: nsp,
            });
            if !self.eat(&Tok::Comma) {
                break;
            }
        }
        Ok(out)
    }
}
