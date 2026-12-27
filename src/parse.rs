//! Lexer and parser for build files and those with options.

use crate::simd::ByteSet;
use std::rc::Rc;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    In,
    NotIn,
}

#[derive(Debug)]
pub struct Expr {
    pub line: u32,
    pub kind: ExprKind,
}

#[derive(Debug, Default)]
pub struct Args {
    pub pos: Vec<Expr>,
    pub kw: Vec<(String, Expr)>,
}

#[derive(Debug)]
pub enum ExprKind {
    Str(Rc<str>),
    /// `f'...'`: literal text and variable names, in turn.
    FStr(Vec<(String, Option<String>)>),
    Num(i64),
    Bool(bool),
    Id(String),
    Array(Vec<Expr>),
    Dict(Vec<(Expr, Expr)>),
    Call(String, Args),
    Method(Box<Expr>, String, Args),
    Index(Box<Expr>, Box<Expr>),
    Bin(BinOp, Box<Expr>, Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    Not(Box<Expr>),
    Neg(Box<Expr>),
    Ternary(Box<Expr>, Box<Expr>, Box<Expr>),
}

#[derive(Debug)]
pub enum Stmt {
    Expr(Expr),
    Assign(String, Expr),
    PlusAssign(String, Expr),
    If(Vec<(Expr, Vec<Stmt>)>, Vec<Stmt>),
    Foreach(Vec<String>, Expr, Vec<Stmt>),
    Break,
    Continue,
}

#[derive(Debug)]
pub struct ParseError {
    pub line: u32,
    pub msg: String,
}

type R<T> = Result<T, ParseError>;

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Str(String),
    FStr(String),
    Num(i64),
    Id(String),
    /// Operators, brackets and punctuation.
    P(&'static str),
    Eol,
    Eof,
}

const PUNCT: &[&str] = &[
    "+=", "==", "!=", "<=", ">=", "(", ")", "[", "]", "{", "}", ",", ".", ":", "?", "=", "<", ">", "+", "-", "*", "/",
    "%",
];

const KEYWORDS: &[&str] = &[
    "true", "false", "if", "else", "elif", "endif", "and", "or", "not", "foreach", "endforeach", "in", "continue",
    "break",
];

static LINE_END: ByteSet = ByteSet::new(b"\n");
static STRING_END: ByteSet = ByteSet::new(b"'\\\n");
static NAME: ByteSet = ByteSet::new(b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_");

fn lex(src: &str) -> R<Vec<(Tok, u32)>> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let (mut i, mut line, mut depth) = (0, 1u32, 0i32);
    if b.starts_with(b"\xef\xbb\xbf") {
        return Err(ParseError { line, msg: "the file starts with a UTF-8 byte order mark".into() });
    }
    'next: while i < b.len() {
        let c = b[i];
        match c {
            b' ' | b'\t' | b'\r' => i += 1,
            b'\n' => {
                if depth == 0 {
                    out.push((Tok::Eol, line));
                }
                line += 1;
                i += 1;
            }
            b'#' => i += LINE_END.find(&b[i..]),
            b'\\' => {
                // Continues the line: only blanks and a comment may follow.
                i += 1;
                while i < b.len() && b[i] != b'\n' {
                    if b[i] == b'#' {
                        i += LINE_END.find(&b[i..]);
                        break;
                    }
                    if !b[i].is_ascii_whitespace() {
                        return Err(ParseError { line, msg: "unexpected `\\`".into() });
                    }
                    i += 1;
                }
                i += 1;
                line += 1;
            }
            b'\'' | b'f' if c == b'\'' || b.get(i + 1) == Some(&b'\'') => {
                let start_line = line;
                let is_f = c == b'f';
                if is_f {
                    i += 1;
                }
                let text;
                if b[i..].starts_with(b"'''") {
                    let start = i + 3;
                    let Some(len) = src[start..].find("'''") else {
                        return Err(ParseError { line, msg: "unterminated string".into() });
                    };
                    text = src[start..start + len].replace("\r\n", "\n");
                    line += text.matches('\n').count() as u32;
                    i = start + len + 3;
                } else {
                    let start = i + 1;
                    let mut j = start;
                    loop {
                        j += STRING_END.find(b.get(j..).unwrap_or(&[]));
                        match b.get(j) {
                            Some(b'\\') => j += 2,
                            Some(b'\'') => break,
                            _ => return Err(ParseError { line, msg: "unterminated string".into() }),
                        }
                    }
                    text = unescape(&src[start..j]);
                    i = j + 1;
                }
                out.push((if is_f { Tok::FStr(text) } else { Tok::Str(text) }, start_line));
            }
            b'0'..=b'9' => {
                let start = i;
                while i < b.len() && b[i].is_ascii_alphanumeric() {
                    i += 1;
                }
                let t = src[start..i].to_ascii_lowercase();
                let n = match t.get(..2) {
                    Some("0x") => i64::from_str_radix(&t[2..], 16),
                    Some("0o") => i64::from_str_radix(&t[2..], 8),
                    Some("0b") => i64::from_str_radix(&t[2..], 2),
                    _ => t.parse(),
                };
                out.push((Tok::Num(n.map_err(|_| ParseError { line, msg: format!("bad number `{t}`") })?), line));
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                let start = i;
                i += NAME.skip(&b[i..]);
                out.push((Tok::Id(src[start..i].to_string()), line));
            }
            _ => {
                for p in PUNCT {
                    if b[i..].starts_with(p.as_bytes()) {
                        match *p {
                            "(" | "[" | "{" => depth += 1,
                            ")" | "]" | "}" => depth -= 1,
                            _ => {}
                        }
                        out.push((Tok::P(p), line));
                        i += p.len();
                        continue 'next;
                    }
                }
                let ch = src[i..].chars().next().unwrap_or('?');
                return Err(ParseError { line, msg: format!("unexpected character `{ch}`") });
            }
        }
    }
    out.push((Tok::Eol, line));
    out.push((Tok::Eof, line));
    Ok(out)
}

/// Escape sequences as in Python; unknown ones stay as they are.
fn unescape(s: &str) -> String {
    static BACKSLASH: ByteSet = ByteSet::new(b"\\");
    if !BACKSLASH.has_any(s.as_bytes()) {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut it = s.char_indices();
    while let Some((at, c)) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let Some((_, e)) = it.next() else { break };
        let code = |len: usize| s.get(at + 2..at + 2 + len).and_then(|h| u32::from_str_radix(h, 16).ok());
        let simple = match e {
            '\\' => Some('\\'),
            '\'' => Some('\''),
            'a' => Some('\x07'),
            'b' => Some('\x08'),
            'f' => Some('\x0c'),
            'n' => Some('\n'),
            'r' => Some('\r'),
            't' => Some('\t'),
            'v' => Some('\x0b'),
            _ => None,
        };
        if let Some(c) = simple {
            out.push(c);
            continue;
        }
        let hex_len = match e {
            'x' => 2,
            'u' => 4,
            'U' => 8,
            _ => 0,
        };
        if hex_len > 0 {
            if let Some(ch) = code(hex_len).and_then(char::from_u32) {
                out.push(ch);
                for _ in 0..hex_len {
                    it.next();
                }
                continue;
            }
        } else if e.is_digit(8) {
            let digits: String = s[at + 1..].chars().take(3).take_while(|c| c.is_digit(8)).collect();
            if let Some(ch) = u32::from_str_radix(&digits, 8).ok().and_then(char::from_u32) {
                out.push(ch);
                for _ in 1..digits.len() {
                    it.next();
                }
                continue;
            }
        }
        out.push('\\');
        out.push(e);
    }
    out
}

/// Splits `f'...'` at its `@name@`.
fn split_fstring(s: &str) -> Vec<(String, Option<String>)> {
    let mut parts = Vec::new();
    let mut text = String::new();
    let mut rest = s;
    while let Some(at) = rest.find('@') {
        let after = &rest[at + 1..];
        let len = after.find(|c: char| !c.is_ascii_alphanumeric() && c != '_').unwrap_or(after.len());
        let ok = len > 0 && !after.as_bytes()[0].is_ascii_digit() && after[len..].starts_with('@');
        text.push_str(&rest[..at]);
        if ok {
            parts.push((std::mem::take(&mut text), Some(after[..len].to_string())));
            rest = &after[len + 1..];
        } else {
            text.push('@');
            rest = after;
        }
    }
    text.push_str(rest);
    parts.push((text, None));
    parts
}

struct Parser {
    toks: Vec<(Tok, u32)>,
    at: usize,
}

pub fn parse(src: &str) -> R<Vec<Stmt>> {
    let mut p = Parser { toks: lex(src)?, at: 0 };
    let block = p.block(&[])?;
    if *p.peek() != Tok::Eof {
        return Err(p.unexpected());
    }
    Ok(block)
}

/// A single expression, as in the values of a machine file.
pub fn parse_expr(src: &str) -> R<Expr> {
    let mut p = Parser { toks: lex(src)?, at: 0 };
    let e = p.expr()?;
    while *p.peek() == Tok::Eol {
        p.next();
    }
    if *p.peek() != Tok::Eof {
        return Err(p.unexpected());
    }
    Ok(e)
}

impl Parser {
    fn peek(&self) -> &Tok {
        &self.toks[self.at].0
    }
    fn line(&self) -> u32 {
        self.toks[self.at].1
    }
    fn next(&mut self) -> Tok {
        let t = self.toks[self.at].0.clone();
        if self.at + 1 < self.toks.len() {
            self.at += 1;
        }
        t
    }
    fn unexpected(&self) -> ParseError {
        let what = match self.peek() {
            Tok::Str(_) | Tok::FStr(_) => "string".to_string(),
            Tok::Num(n) => format!("number {n}"),
            Tok::Id(s) => format!("`{s}`"),
            Tok::P(p) => format!("`{p}`"),
            Tok::Eol => "end of line".into(),
            Tok::Eof => "end of file".into(),
        };
        ParseError { line: self.line(), msg: format!("unexpected {what}") }
    }
    fn eat(&mut self, p: &str) -> bool {
        let hit = matches!(self.peek(), Tok::P(q) if *q == p);
        if hit {
            self.next();
        }
        hit
    }
    fn expect(&mut self, p: &str) -> R<()> {
        if self.eat(p) {
            return Ok(());
        }
        let mut e = self.unexpected();
        e.msg += &format!(", expected `{p}`");
        Err(e)
    }
    fn is_kw(&self, k: &str) -> bool {
        matches!(self.peek(), Tok::Id(s) if s == k)
    }
    fn eat_kw(&mut self, k: &str) -> bool {
        let hit = self.is_kw(k);
        if hit {
            self.next();
        }
        hit
    }
    fn expect_kw(&mut self, k: &str) -> R<()> {
        if self.eat_kw(k) {
            return Ok(());
        }
        let mut e = self.unexpected();
        e.msg += &format!(", expected `{k}`");
        Err(e)
    }
    fn eol(&mut self) -> R<()> {
        match self.peek() {
            Tok::Eol => {
                self.next();
                Ok(())
            }
            Tok::Eof => Ok(()),
            _ => Err(self.unexpected()),
        }
    }

    /// Statements up to one of the keywords `end`, which isn't consumed.
    fn block(&mut self, end: &[&str]) -> R<Vec<Stmt>> {
        let mut out = Vec::new();
        loop {
            while *self.peek() == Tok::Eol {
                self.next();
            }
            if *self.peek() == Tok::Eof || end.iter().any(|k| self.is_kw(k)) {
                return Ok(out);
            }
            out.push(self.stmt()?);
            self.eol()?;
        }
    }

    fn stmt(&mut self) -> R<Stmt> {
        if self.eat_kw("if") {
            let mut clauses = Vec::new();
            let mut other = Vec::new();
            loop {
                let cond = self.expr()?;
                self.eol()?;
                clauses.push((cond, self.block(&["elif", "else", "endif"])?));
                if self.eat_kw("elif") {
                    continue;
                }
                if self.eat_kw("else") {
                    self.eol()?;
                    other = self.block(&["endif"])?;
                }
                self.expect_kw("endif")?;
                return Ok(Stmt::If(clauses, other));
            }
        }
        if self.eat_kw("foreach") {
            let mut vars = vec![self.ident()?];
            if self.eat(",") {
                vars.push(self.ident()?);
            }
            self.expect(":")?;
            let items = self.expr()?;
            self.eol()?;
            let body = self.block(&["endforeach"])?;
            self.expect_kw("endforeach")?;
            return Ok(Stmt::Foreach(vars, items, body));
        }
        if self.eat_kw("break") {
            return Ok(Stmt::Break);
        }
        if self.eat_kw("continue") {
            return Ok(Stmt::Continue);
        }
        if let Tok::Id(name) = self.peek().clone() {
            match self.toks[self.at + 1].0 {
                Tok::P("=") => {
                    if KEYWORDS.contains(&name.as_str()) {
                        return Err(self.unexpected());
                    }
                    self.at += 2;
                    return Ok(Stmt::Assign(name, self.expr()?));
                }
                Tok::P("+=") => {
                    if KEYWORDS.contains(&name.as_str()) {
                        return Err(self.unexpected());
                    }
                    self.at += 2;
                    return Ok(Stmt::PlusAssign(name, self.expr()?));
                }
                _ => {}
            }
        }
        Ok(Stmt::Expr(self.expr()?))
    }

    fn ident(&mut self) -> R<String> {
        match self.peek() {
            Tok::Id(s) if !KEYWORDS.contains(&s.as_str()) => {
                let s = s.clone();
                self.next();
                Ok(s)
            }
            _ => Err(self.unexpected()),
        }
    }

    pub fn expr(&mut self) -> R<Expr> {
        let line = self.line();
        let cond = self.or()?;
        if !self.eat("?") {
            return Ok(cond);
        }
        let a = self.expr()?;
        self.expect(":")?;
        let b = self.expr()?;
        Ok(Expr { line, kind: ExprKind::Ternary(Box::new(cond), Box::new(a), Box::new(b)) })
    }

    fn or(&mut self) -> R<Expr> {
        let line = self.line();
        let mut l = self.and()?;
        while self.eat_kw("or") {
            l = Expr { line, kind: ExprKind::Or(Box::new(l), Box::new(self.and()?)) };
        }
        Ok(l)
    }

    fn and(&mut self) -> R<Expr> {
        let line = self.line();
        let mut l = self.comparison()?;
        while self.eat_kw("and") {
            l = Expr { line, kind: ExprKind::And(Box::new(l), Box::new(self.comparison()?)) };
        }
        Ok(l)
    }

    fn comparison(&mut self) -> R<Expr> {
        let line = self.line();
        let l = self.sum()?;
        let op = match self.peek() {
            Tok::P("==") => BinOp::Eq,
            Tok::P("!=") => BinOp::Ne,
            Tok::P("<") => BinOp::Lt,
            Tok::P("<=") => BinOp::Le,
            Tok::P(">") => BinOp::Gt,
            Tok::P(">=") => BinOp::Ge,
            Tok::Id(k) if k == "in" => BinOp::In,
            Tok::Id(k) if k == "not" && matches!(&self.toks[self.at + 1].0, Tok::Id(k) if k == "in") => {
                self.next();
                BinOp::NotIn
            }
            _ => return Ok(l),
        };
        self.next();
        let r = self.sum()?;
        Ok(Expr { line, kind: ExprKind::Bin(op, Box::new(l), Box::new(r)) })
    }

    fn sum(&mut self) -> R<Expr> {
        let line = self.line();
        let mut l = self.product()?;
        loop {
            let op = match self.peek() {
                Tok::P("+") => BinOp::Add,
                Tok::P("-") => BinOp::Sub,
                _ => return Ok(l),
            };
            self.next();
            l = Expr { line, kind: ExprKind::Bin(op, Box::new(l), Box::new(self.product()?)) };
        }
    }

    fn product(&mut self) -> R<Expr> {
        let line = self.line();
        let mut l = self.unary()?;
        loop {
            let op = match self.peek() {
                Tok::P("*") => BinOp::Mul,
                Tok::P("/") => BinOp::Div,
                Tok::P("%") => BinOp::Mod,
                _ => return Ok(l),
            };
            self.next();
            l = Expr { line, kind: ExprKind::Bin(op, Box::new(l), Box::new(self.unary()?)) };
        }
    }

    fn unary(&mut self) -> R<Expr> {
        let line = self.line();
        if self.eat_kw("not") {
            return Ok(Expr { line, kind: ExprKind::Not(Box::new(self.unary()?)) });
        }
        if self.eat("-") {
            return Ok(Expr { line, kind: ExprKind::Neg(Box::new(self.unary()?)) });
        }
        self.postfix()
    }

    fn postfix(&mut self) -> R<Expr> {
        let mut e = self.atom()?;
        loop {
            let line = self.line();
            if self.eat(".") {
                let name = self.ident()?;
                self.expect("(")?;
                let args = self.args()?;
                e = Expr { line, kind: ExprKind::Method(Box::new(e), name, args) };
            } else if self.eat("[") {
                let i = self.expr()?;
                self.expect("]")?;
                e = Expr { line, kind: ExprKind::Index(Box::new(e), Box::new(i)) };
            } else {
                return Ok(e);
            }
        }
    }

    /// Arguments after `(`, up to and with `)`.
    fn args(&mut self) -> R<Args> {
        let mut args = Args::default();
        while !self.eat(")") {
            let kw = match (self.peek(), &self.toks[self.at + 1].0) {
                (Tok::Id(k), Tok::P(":")) => Some(k.clone()),
                _ => None,
            };
            if let Some(k) = kw {
                self.at += 2;
                let v = self.expr()?;
                args.kw.push((k, v));
            } else {
                args.pos.push(self.expr()?);
            }
            if !self.eat(",") {
                self.expect(")")?;
                break;
            }
        }
        Ok(args)
    }

    fn atom(&mut self) -> R<Expr> {
        let line = self.line();
        let kind = match self.peek().clone() {
            Tok::Str(s) => {
                self.next();
                ExprKind::Str(s.into())
            }
            Tok::FStr(s) => {
                self.next();
                ExprKind::FStr(split_fstring(&s))
            }
            Tok::Num(n) => {
                self.next();
                ExprKind::Num(n)
            }
            Tok::Id(s) if s == "true" || s == "false" => {
                self.next();
                ExprKind::Bool(s == "true")
            }
            Tok::Id(_) => {
                let name = self.ident()?;
                if self.eat("(") { ExprKind::Call(name, self.args()?) } else { ExprKind::Id(name) }
            }
            Tok::P("(") => {
                self.next();
                let e = self.expr()?;
                self.expect(")")?;
                return Ok(e);
            }
            Tok::P("[") => {
                self.next();
                let mut items = Vec::new();
                while !self.eat("]") {
                    items.push(self.expr()?);
                    if !self.eat(",") {
                        self.expect("]")?;
                        break;
                    }
                }
                ExprKind::Array(items)
            }
            Tok::P("{") => {
                self.next();
                let mut items = Vec::new();
                while !self.eat("}") {
                    let k = self.expr()?;
                    self.expect(":")?;
                    items.push((k, self.expr()?));
                    if !self.eat(",") {
                        self.expect("}")?;
                        break;
                    }
                }
                ExprKind::Dict(items)
            }
            _ => return Err(self.unexpected()),
        };
        Ok(Expr { line, kind })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dbg(src: &str) -> String {
        format!("{:?}", parse(src).unwrap())
    }

    #[test]
    fn strings() {
        assert_eq!(unescape(r"a\n\t\'\\\x41\u0042\101\q"), "a\n\t'\\ABA\\q");
        assert_eq!(
            split_fstring("a@b@c@d @e@"),
            vec![("a".into(), Some("b".into())), ("c@d ".into(), Some("e".into())), (String::new(), None)]
        );
        assert!(dbg("x = '''a\\n\nb'''").contains("\"a\\\\n\\nb\""));
    }

    #[test]
    fn precedence() {
        assert!(dbg("x = 1 + 2 * 3").contains("Bin(Add, Expr { line: 1, kind: Num(1) }"));
        assert!(dbg("x = not a == b").contains("Bin(Eq, Expr { line: 1, kind: Not"));
        assert!(dbg("x = a not in b").contains("NotIn"));
        assert!(dbg("x = c ? 1 : d ? 2 : 3").contains("Ternary"));
    }

    #[test]
    fn statements() {
        let s = parse("if a\n x += 1\nelif b\nelse\n y = 2\nendif\nforeach k, v : {'a': 1}\n f(k, n: v)\nendforeach\n");
        assert_eq!(s.unwrap().len(), 2);
        assert_eq!(parse("a = [1,\n 2, # c\n]\nb = 1 \\\n + 2\n").unwrap().len(), 2);
        assert_eq!(parse("a = 1\nb = (\n").unwrap_err().line, 3);
        assert!(parse("a = 1 2").is_err());
    }
}
