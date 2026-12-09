//! Type expressions, generic parameter/argument lists and compile-time integer expressions.

use crate::ast::*;
use crate::diag::{Diag, Result, Span};
use crate::lexer::Tok;

use super::{Parser, is_keyword};

impl Parser {
    /// `<type T, uint N>`
    pub(super) fn type_params(&mut self) -> Result<Vec<GenericParam>> {
        let mut out = Vec::new();
        if self.eat(&Tok::Lt) {
            loop {
                let start = self.span();
                let konst = match self.peek().clone() {
                    Tok::Ident(k) if k == "type" => {
                        self.bump();
                        None
                    }
                    Tok::Ident(k) if matches!(k.as_str(), "int" | "uint" | "byte") => {
                        self.bump();
                        Some(k)
                    }
                    t => {
                        return Err(Diag::new(
                            start,
                            format!(
                                "I expected `type` or a constant's type (`int`, `uint`, or `byte`) \
                                 before a generic parameter, but found {}.",
                                t.describe()
                            ),
                        )
                        .with_title("SYNTAX PROBLEM")
                        .with_hint(
                            "Generic parameters are written like `<type T>` or `<uint N>`.",
                        ));
                    }
                };
                let (name, span) = self.ident()?;
                out.push(GenericParam { name, konst, span });
                if !self.eat(&Tok::Comma) {
                    break;
                }
            }
            self.expect_gt()?;
        }
        Ok(out)
    }

    /// `<A, 3>` after a type or function name: generic arguments.
    pub(super) fn generic_args(&mut self) -> Result<Vec<TypeExpr>> {
        self.expect(&Tok::Lt)?;
        let mut args = vec![self.generic_arg()?];
        while self.eat(&Tok::Comma) {
            args.push(self.generic_arg()?);
        }
        self.expect_gt()?;
        Ok(args)
    }

    /// One argument in a generic argument list: a type, or a constant such as `3` or `N - 1`.
    /// A bare name (`N`) parses as a type; the checker tells constants and types apart.
    fn generic_arg(&mut self) -> Result<TypeExpr> {
        let cp = self.checkpoint();
        if let Ok(c) = self.const_expr()
            && !matches!(c, ConstExpr::Name(..))
            && matches!(self.peek(), Tok::Comma | Tok::Gt | Tok::Shr | Tok::Ge)
        {
            return Ok(TypeExpr::Const(c));
        }
        self.restore(cp);
        self.parse_type()
    }

    /// A compile-time integer: literals, generic constants, `+ - * / %` and parentheses.
    fn const_expr(&mut self) -> Result<ConstExpr> {
        self.const_binary(Self::const_term, |t| match t {
            Tok::Plus => Some(BinOp::Add),
            Tok::Minus => Some(BinOp::Sub),
            _ => None,
        })
    }

    fn const_term(&mut self) -> Result<ConstExpr> {
        self.const_binary(Self::const_atom, |t| match t {
            Tok::Star => Some(BinOp::Mul),
            Tok::Slash => Some(BinOp::Div),
            Tok::Percent => Some(BinOp::Mod),
            _ => None,
        })
    }

    /// Left-associative operators `op` between operands parsed by `operand`.
    fn const_binary(
        &mut self,
        operand: fn(&mut Self) -> Result<ConstExpr>,
        op: fn(&Tok) -> Option<BinOp>,
    ) -> Result<ConstExpr> {
        let mut l = operand(self)?;
        while let Some(o) = op(self.peek()) {
            self.bump();
            let r = operand(self)?;
            l = ConstExpr::Bin(o, Box::new(l), Box::new(r));
        }
        Ok(l)
    }

    fn const_atom(&mut self) -> Result<ConstExpr> {
        let start = self.span();
        match self.peek().clone() {
            Tok::Int(n, _) => Ok(ConstExpr::Int(n, self.bump())),
            Tok::Ident(n) if !is_keyword(&n) => Ok(ConstExpr::Name(n, self.bump())),
            Tok::Minus => {
                self.bump();
                let e = self.const_atom()?;
                Ok(ConstExpr::Neg(Box::new(e), start.to(self.prev_span())))
            }
            Tok::LParen => {
                self.bump();
                let e = self.const_expr()?;
                self.expect(&Tok::RParen)?;
                Ok(ConstExpr::Paren(Box::new(e), start.to(self.prev_span())))
            }
            t => Err(Diag::new(
                start,
                format!(
                    "I expected a compile-time constant, but found {}.",
                    t.describe()
                ),
            )
            .with_title("SYNTAX PROBLEM")
            .with_hint(
                "Use an integer literal, a generic constant parameter, or arithmetic on them.",
            )),
        }
    }

    pub fn parse_type(&mut self) -> Result<TypeExpr> {
        let start = self.span();
        let ty = match self.peek().clone() {
            Tok::Ident(s) if s == "fut" => {
                self.bump();
                let inner = self.parse_type()?;
                return Ok(TypeExpr::Fut(Box::new(inner), start.to(self.prev_span())));
            }
            Tok::LBracket => {
                self.bump();
                let k = self.parse_type()?;
                self.expect(&Tok::RBracket)?;
                // the value type binds all postfix sigils: `[str]int[]` is a map of int arrays
                let v = self.parse_type()?;
                TypeExpr::Map(Box::new(k), Box::new(v), start.to(self.prev_span()))
            }
            _ => self.parse_type_atom()?,
        };
        Ok(self.type_postfix(ty, start))
    }

    fn type_postfix(&mut self, mut ty: TypeExpr, start: Span) -> TypeExpr {
        loop {
            match self.peek() {
                Tok::LBracket => {
                    if *self.peek_n(1) == Tok::RBracket {
                        self.bump();
                        self.bump();
                        ty = TypeExpr::Array(Box::new(ty), None, start.to(self.prev_span()));
                    } else {
                        // `T[3]`, `T[N]`, `T[N - 1]`
                        let cp = self.checkpoint();
                        self.bump();
                        match self.const_expr() {
                            Ok(n) if self.eat(&Tok::RBracket) => {
                                ty = TypeExpr::Array(
                                    Box::new(ty),
                                    Some(n),
                                    start.to(self.prev_span()),
                                );
                            }
                            _ => {
                                self.restore(cp);
                                break;
                            }
                        }
                    }
                }
                Tok::Question => {
                    self.bump();
                    ty = TypeExpr::Optional(Box::new(ty), start.to(self.prev_span()));
                }
                Tok::Bang => {
                    self.bump();
                    ty = TypeExpr::ErrorUnion(Box::new(ty), start.to(self.prev_span()));
                }
                _ => break,
            }
        }
        ty
    }

    fn parse_type_atom(&mut self) -> Result<TypeExpr> {
        let start = self.span();
        match self.peek().clone() {
            Tok::LParen => {
                self.bump();
                if self.at_kw("fn") {
                    self.bump();
                    self.expect(&Tok::LParen)?;
                    let params = self.list(&Tok::RParen, |p| {
                        let ty = p.parse_type()?;
                        // optional parameter name
                        if let Tok::Ident(s) = p.peek()
                            && !is_keyword(s)
                        {
                            p.bump();
                        }
                        Ok(ty)
                    })?;
                    let ret = self.ret_type()?;
                    self.expect(&Tok::RParen)?;
                    return Ok(TypeExpr::Fn(
                        params,
                        ret.map(Box::new),
                        start.to(self.prev_span()),
                    ));
                }
                let tys = self.list(&Tok::RParen, Self::parse_type)?;
                if tys.len() < 2 {
                    return Err(Diag::new(
                        start.to(self.prev_span()),
                        "Tuple types need at least two members.",
                    )
                    .with_title("SYNTAX PROBLEM")
                    .with_hint("Write a tuple type like `(int, str)`, or remove the parentheses for a single type."));
                }
                Ok(TypeExpr::Tuple(tys, start.to(self.prev_span())))
            }
            Tok::Ident(s) if !is_keyword(&s) => {
                self.bump();
                let (module, name) =
                    if self.at(&Tok::Dot) && matches!(self.peek_n(1), Tok::Ident(_)) {
                        self.bump();
                        let (n, _) = self.ident()?;
                        (Some(s), n)
                    } else {
                        (None, s)
                    };
                let args = if self.at(&Tok::Lt) {
                    self.generic_args()?
                } else {
                    vec![]
                };
                Ok(TypeExpr::Named {
                    module,
                    name,
                    args,
                    span: start.to(self.prev_span()),
                })
            }
            t => Err(Diag::new(
                start,
                format!("I expected a type, but found {}.", t.describe()),
            )
            .with_title("SYNTAX PROBLEM")),
        }
    }
}
