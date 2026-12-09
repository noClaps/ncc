//! Expressions: precedence climbing, postfix chaining and primaries.

use crate::ast::*;
use crate::diag::{Diag, Result, Span};
use crate::lexer::{StrPart, Tok, lex};

use super::{Parser, is_keyword};

impl Parser {
    pub(super) fn no_struct_expr(&mut self) -> Result<Expr> {
        self.with_no_struct(true, Self::expr)
    }

    pub fn expr(&mut self) -> Result<Expr> {
        let mut e = self.binary(0)?;
        loop {
            let start = e.span;
            let kind = if self.eat_kw("else") {
                let fb = if self.at(&Tok::LBrace) {
                    ElseFallback::Block(self.block()?)
                } else {
                    ElseFallback::Expr(Box::new(self.binary(0)?))
                };
                ExprKind::Else(Box::new(e), fb)
            } else if self.eat_kw("catch") {
                let (name, name_span) = self.ident_or_wild()?;
                ExprKind::Catch(Box::new(e), name, name_span, self.block()?)
            } else {
                return Ok(e);
            };
            e = Expr {
                kind,
                span: start.to(self.prev_span()),
            };
        }
    }

    /// The binary operator at the current token and its precedence.
    fn binop_info(&self) -> Option<(BinOp, u8)> {
        let op = match self.peek() {
            Tok::Ident(s) if s == "or" => BinOp::Or,
            Tok::Ident(s) if s == "and" => BinOp::And,
            Tok::Ident(s) if s == "in" => BinOp::In,
            Tok::Eq => BinOp::Eq,
            Tok::Ne => BinOp::Ne,
            Tok::Lt => BinOp::Lt,
            Tok::Gt => BinOp::Gt,
            Tok::Le => BinOp::Le,
            Tok::Ge => BinOp::Ge,
            Tok::Concat => BinOp::Concat,
            Tok::Pipe => BinOp::BitOr,
            Tok::Caret => BinOp::BitXor,
            Tok::Amp => BinOp::BitAnd,
            Tok::Shl => BinOp::Shl,
            Tok::Shr => BinOp::Shr,
            Tok::Plus => BinOp::Add,
            Tok::Minus => BinOp::Sub,
            Tok::Star => BinOp::Mul,
            Tok::Slash => BinOp::Div,
            Tok::Percent => BinOp::Mod,
            Tok::StarStar => BinOp::Pow,
            _ => return None,
        };
        Some((op, op.prec()))
    }

    fn binary(&mut self, min: u8) -> Result<Expr> {
        let mut lhs = self.unary()?;
        let mut last_cmp = false;
        while let Some((op, prec)) = self.binop_info() {
            if prec < min {
                break;
            }
            if prec == BinOp::COMPARE_PREC && last_cmp {
                return Err(Diag::new(
                    self.span(),
                    "Comparison operators cannot be chained.",
                )
                .with_title("SYNTAX PROBLEM")
                .with_hint("Use `and` to combine comparisons, e.g. `a < b and b < c`, or add parentheses."));
            }
            let opsp = self.bump();
            self.check_line_break(opsp, op.symbol())?;
            self.skip_nl();
            // `**` is right-associative
            let rhs = self.binary(if op == BinOp::Pow { prec } else { prec + 1 })?;
            last_cmp = prec == BinOp::COMPARE_PREC;
            let sp = lhs.span.to(rhs.span);
            lhs = Expr {
                kind: ExprKind::Binary(op, Box::new(lhs), Box::new(rhs)),
                span: sp,
            };
        }
        Ok(lhs)
    }

    /// An expression may only continue onto the next line after an operator when it is inside
    /// brackets (`( )`, `[ ]` or a struct literal's `{ }`).
    fn check_line_break(&self, opsp: Span, sym: &str) -> Result<()> {
        if !self.at(&Tok::Newline) || !self.open_brackets(self.stmt_start, self.pos).is_empty() {
            return Ok(());
        }
        let mut j = self.pos;
        while matches!(self.toks[j].tok, Tok::Newline) && j + 1 < self.toks.len() {
            j += 1;
        }
        let continued = !matches!(self.toks[j].tok, Tok::Eof | Tok::RBrace)
            && matches!((self.column(j), self.column(self.stmt_start)), (Some(n), Some(s)) if n > s);
        if continued {
            Err(Diag::new(
                opsp,
                format!("An expression continued on the next line after `{sym}` must be wrapped in parentheses."),
            )
            .with_title("LINE CONTINUATION")
            .with_hint("Wrap the multi-line expression in `(...)` so NC knows it continues onto the next line."))
        } else {
            Err(Diag::new(
                opsp,
                format!("I expected an expression after `{sym}`."),
            )
            .with_title("SYNTAX PROBLEM")
            .with_hint("Add a right-hand operand, or wrap the expression in `(...)` if you meant to continue it on the next line."))
        }
    }

    fn unary(&mut self) -> Result<Expr> {
        let start = self.span();
        let wrap: fn(Box<Expr>) -> ExprKind = match self.peek() {
            Tok::Minus => |e| ExprKind::Unary(UnOp::Neg, e),
            Tok::Bang => |e| ExprKind::Unary(UnOp::BitNot, e),
            Tok::Ident(k) if k == "not" => |e| ExprKind::Unary(UnOp::Not, e),
            Tok::Ident(k) if k == "try" => ExprKind::Try,
            Tok::Ident(k) if k == "async" => ExprKind::Async,
            Tok::Ident(k) if k == "await" => ExprKind::Await,
            _ => return self.postfix(),
        };
        self.bump();
        let e = self.unary()?;
        Ok(Expr {
            kind: wrap(Box::new(e)),
            span: start.to(self.prev_span()),
        })
    }

    fn is_struct_lit_start(&self) -> bool {
        if !self.at(&Tok::LBrace) {
            return false;
        }
        let mut i = 1;
        while matches!(self.peek_n(i), Tok::Newline) {
            i += 1;
        }
        match self.peek_n(i) {
            Tok::Dot => true,
            Tok::RBrace => !self.no_struct,
            _ => false,
        }
    }

    fn postfix(&mut self) -> Result<Expr> {
        let mut e = self.primary()?;
        loop {
            let start = e.span;
            let kind = match self.peek().clone() {
                Tok::LParen => {
                    self.bump();
                    let args = self.with_no_struct(false, |p| p.list(&Tok::RParen, Self::expr))?;
                    ExprKind::Call(Box::new(e), args)
                }
                Tok::LBracket => {
                    self.bump();
                    // `x[i]`, or a slice `x[a:b]` (both bounds are required)
                    let (lo, hi) = self.with_no_struct(false, |p| {
                        let missing = |sp| {
                            Err(Diag::new(sp, "A slice needs both bounds: `x[start:end]`.")
                                .with_title("SYNTAX PROBLEM")
                                .with_hint(
                                    "Write both bounds explicitly, e.g. `x[0:n]` or `x[1:$]`.",
                                ))
                        };
                        p.skip_nl();
                        if p.at(&Tok::Colon) {
                            return missing(p.span());
                        }
                        let lo = Box::new(p.expr()?);
                        p.skip_nl();
                        let mut hi = None;
                        if p.eat(&Tok::Colon) {
                            p.skip_nl();
                            if p.at(&Tok::RBracket) {
                                return missing(p.span());
                            }
                            hi = Some(Box::new(p.expr()?));
                            p.skip_nl();
                        }
                        Ok((lo, hi))
                    })?;
                    self.expect(&Tok::RBracket)?;
                    match hi {
                        Some(hi) => ExprKind::Slice(Box::new(e), lo, hi),
                        None => ExprKind::Index(Box::new(e), lo),
                    }
                }
                Tok::Dot => {
                    self.bump();
                    let (name, _) = self.ident()?;
                    ExprKind::Field(Box::new(e), name)
                }
                Tok::Lt if matches!(e.kind, ExprKind::Ident(_) | ExprKind::Field(..)) => {
                    // speculative generic arguments
                    let cp = self.checkpoint();
                    match self.generic_args() {
                        Ok(args) if matches!(self.peek(), Tok::LParen | Tok::LBrace | Tok::Dot) => {
                            ExprKind::Generic(Box::new(e), args)
                        }
                        _ => {
                            self.restore(cp);
                            return Ok(e);
                        }
                    }
                }
                Tok::LBrace
                    if matches!(
                        e.kind,
                        ExprKind::Ident(_) | ExprKind::Field(..) | ExprKind::Generic(..)
                    ) && self.is_struct_lit_start() =>
                {
                    self.bump();
                    let fields = self.list(&Tok::RBrace, |p| {
                        let fsp = p.expect(&Tok::Dot)?;
                        let (name, _) = p.ident()?;
                        p.expect(&Tok::Assign)?;
                        p.skip_nl();
                        Ok((name, p.expr()?, fsp))
                    })?;
                    ExprKind::Struct(Box::new(e), fields)
                }
                _ => return Ok(e),
            };
            e = Expr {
                kind,
                span: start.to(self.prev_span()),
            };
        }
    }

    /// The expressions of a list after its first one (`, b, c)`), up to `close` (consumed).
    fn rest_of_list<T>(
        &mut self,
        first: T,
        close: &Tok,
        mut item: impl FnMut(&mut Self) -> Result<T>,
    ) -> Result<Vec<T>> {
        let mut items = vec![first];
        while self.eat(&Tok::Comma) {
            self.skip_nl();
            if self.at(close) {
                break;
            }
            items.push(item(self)?);
            self.skip_nl();
        }
        self.expect(close)?;
        Ok(items)
    }

    fn primary(&mut self) -> Result<Expr> {
        let start = self.span();
        let t = self.peek().clone();
        // tokens that are a whole expression
        let leaf = match &t {
            Tok::Int(v, u) => Some(ExprKind::Int(*v, *u)),
            Tok::Float(f) => Some(ExprKind::Float(*f)),
            Tok::Char(c) => Some(ExprKind::Char(*c)),
            Tok::Dollar => Some(ExprKind::Dollar),
            Tok::Ident(k) => match k.as_str() {
                "true" => Some(ExprKind::Bool(true)),
                "false" => Some(ExprKind::Bool(false)),
                "none" => Some(ExprKind::None),
                "_" => Some(ExprKind::Wildcard),
                _ => None,
            },
            _ => None,
        };
        if let Some(kind) = leaf {
            return Ok(Expr {
                kind,
                span: self.bump(),
            });
        }
        let kind = match t {
            Tok::Str(parts) => {
                self.bump();
                let mut segs = Vec::new();
                for p in parts {
                    match p {
                        StrPart::Lit(s) => segs.push(StrSeg::Lit(s)),
                        StrPart::Expr(text, off) => {
                            let toks = lex(&text, self.file, off)?;
                            let mut sub = Self::new(toks, self.file, String::new());
                            sub.skip_nl();
                            let e = sub.expr()?;
                            sub.skip_nl();
                            if !sub.at(&Tok::Eof) {
                                return Err(Diag::new(
                                    sub.span(),
                                    "I ran into unexpected tokens inside this string interpolation.",
                                )
                                .with_title("SYNTAX PROBLEM")
                                .with_hint("A `{...}` interpolation must contain a single expression."));
                            }
                            segs.push(StrSeg::Expr(e));
                        }
                    }
                }
                ExprKind::Str(segs)
            }
            Tok::Builtin(name) => {
                self.bump();
                self.expect(&Tok::LParen)?;
                let mut ty = None;
                if name == "as" {
                    self.skip_nl();
                    ty = Some(self.parse_type()?);
                    self.skip_nl();
                    if !self.at(&Tok::RParen) {
                        self.expect(&Tok::Comma)?;
                    }
                }
                let args = self.list(&Tok::RParen, Self::expr)?;
                ExprKind::Builtin(name, ty, args)
            }
            Tok::LParen => {
                self.bump();
                self.with_no_struct(false, |p| {
                    p.skip_nl();
                    let first = p.expr()?;
                    p.skip_nl();
                    if p.at(&Tok::Comma) {
                        return Ok(ExprKind::Tuple(p.rest_of_list(
                            first,
                            &Tok::RParen,
                            Self::expr,
                        )?));
                    }
                    p.expect(&Tok::RParen)?;
                    // keep the inner node, with the span widened to the parentheses
                    Ok(first.kind)
                })?
            }
            Tok::LBracket => {
                self.bump();
                self.with_no_struct(false, |p| {
                    p.skip_nl();
                    if p.eat(&Tok::RBracket) {
                        return Ok(ExprKind::Array(vec![]));
                    }
                    let first = p.expr()?;
                    p.skip_nl();
                    if !p.eat(&Tok::Colon) {
                        return Ok(ExprKind::Array(p.rest_of_list(
                            first,
                            &Tok::RBracket,
                            Self::expr,
                        )?));
                    }
                    p.skip_nl();
                    let v = p.expr()?;
                    p.skip_nl();
                    let entries = p.rest_of_list((first, v), &Tok::RBracket, |p| {
                        let k = p.expr()?;
                        p.skip_nl();
                        p.expect(&Tok::Colon)?;
                        p.skip_nl();
                        Ok((k, p.expr()?))
                    })?;
                    Ok(ExprKind::Map(entries))
                })?
            }
            Tok::Ident(k) => match k.as_str() {
                "fn" => {
                    self.bump();
                    let (params, ret) = self.params_and_ret()?;
                    let sig = FnSig {
                        name: String::new(),
                        type_params: vec![],
                        params,
                        ret,
                        span: start,
                    };
                    let body = self.block()?;
                    ExprKind::FnLit(Box::new(sig), body)
                }
                "if" => {
                    self.bump();
                    let scrutinee = if self.at(&Tok::LBrace) {
                        None
                    } else {
                        Some(self.no_struct_expr()?)
                    };
                    self.expect(&Tok::LBrace)?;
                    let arms = self.with_no_struct(false, |p| {
                        p.skip_nl();
                        let mut arms = Vec::new();
                        while !p.at(&Tok::RBrace) {
                            let asp = p.span();
                            let mut patterns = vec![p.expr()?];
                            while p.eat(&Tok::Comma) {
                                p.skip_nl();
                                patterns.push(p.expr()?);
                            }
                            p.expect(&Tok::Arrow)?;
                            let body = p.block()?;
                            arms.push(Arm {
                                patterns,
                                body,
                                span: asp.to(p.prev_span()),
                            });
                            p.eat(&Tok::Comma);
                            p.skip_nl();
                        }
                        p.bump();
                        Ok(arms)
                    })?;
                    ExprKind::If(Box::new(IfExpr {
                        label: None,
                        scrutinee,
                        arms,
                        span: start.to(self.prev_span()),
                    }))
                }
                _ if is_keyword(&k) => {
                    return Err(Diag::new(
                        start,
                        format!("I ran into an unexpected keyword `{k}`."),
                    )
                    .with_title("SYNTAX PROBLEM"));
                }
                _ => {
                    self.bump();
                    ExprKind::Ident(k)
                }
            },
            t => {
                return Err(Diag::new(
                    start,
                    format!("I expected an expression, but found {}.", t.describe()),
                )
                .with_title("SYNTAX PROBLEM"));
            }
        };
        Ok(Expr {
            kind,
            span: start.to(self.prev_span()),
        })
    }
}
