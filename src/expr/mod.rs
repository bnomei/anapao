//! Deterministic arithmetic expression parse/eval used by transfers and state formulas.
//!
//! Expressions resolve named variables from engine or connection contexts. The
//! runtime is pure given the same expression text and variable map; non-finite
//! results and division by zero are hard errors rather than silent NaNs.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use smallvec::SmallVec;
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Error)]
/// Errors returned by expression parsing/evaluation.
pub enum ExprError {
    #[error("expression is empty")]
    Empty,
    #[error("invalid number literal `{literal}`")]
    InvalidNumber { literal: String },
    #[error("unexpected token `{token}` at byte {position}")]
    UnexpectedToken { token: String, position: usize },
    #[error("unknown variable `{name}`")]
    UnknownVariable { name: String },
    #[error("unknown function `{name}`")]
    UnknownFunction { name: String },
    #[error("function `{name}` arity mismatch: expected {expected}, got {actual}")]
    FunctionArity { name: String, expected: &'static str, actual: usize },
    #[error("division by zero")]
    DivisionByZero,
    #[error("non-finite expression result")]
    NonFiniteResult,
    #[error("expression graph cannot resolve dependencies for: {remaining:?}")]
    GraphUnresolved { remaining: Vec<String> },
}

#[derive(Debug, Clone, Default)]
/// Pure expression evaluator; holds no mutable caches across calls.
pub struct ExprRuntime;

#[derive(Debug, Clone, PartialEq)]
/// Compiled expression AST for repeated deterministic evaluation.
pub(crate) struct CompiledExpr {
    ast: Expr,
}

impl CompiledExpr {
    /// Flattens the expression, turning each variable name into a caller's input.
    pub(crate) fn program<V>(&self, variable: impl Fn(&str) -> V) -> Program<V> {
        let mut builder = ProgramBuilder::new(variable);
        self.ast.rebuild(&mut builder);
        builder.finish()
    }

    /// Evaluates the expression, reading each variable through `resolve`.
    pub(crate) fn evaluate(
        &self,
        mut resolve: impl FnMut(&String) -> Result<f64, ExprError>,
    ) -> Result<f64, ExprError> {
        eval_node(&self.ast, &mut resolve)
    }
}

/// Expression flattened to postfix order for the run loop. Evaluates to the same
/// values and errors as its [`CompiledExpr`], without recursion or name lookups.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Program<V> {
    ops: Box<[Op<V>]>,
    /// Most values the stack ever holds.
    depth: usize,
}

#[derive(Debug, Clone, PartialEq)]
enum Op<V> {
    Number(f64),
    Variable(V),
    Negate,
    Binary(BinaryOp),
    /// Binary operation whose right side is a constant or variable, not the stack top.
    BinaryNumber(BinaryOp, f64),
    BinaryVariable(BinaryOp, V),
    Call {
        name: Function,
        args: usize,
    },
}

impl<V> Program<V> {
    /// Parses an expression, turning each variable name into a caller's input.
    pub(crate) fn parse(expression: &str, variable: impl Fn(&str) -> V) -> Result<Self, ExprError> {
        let mut builder = ProgramBuilder::new(variable);
        parse(expression, &mut builder)?;
        Ok(builder.finish())
    }

    /// Evaluates the program, reading each variable through `resolve`.
    pub(crate) fn evaluate(
        &self,
        resolve: impl Fn(&V) -> Result<f64, ExprError>,
    ) -> Result<f64, ExprError> {
        const INLINE_DEPTH: usize = 8;
        let mut inline = [0.0; INLINE_DEPTH];
        let mut heap = Vec::new();
        let stack = if self.depth <= INLINE_DEPTH {
            inline.as_mut_slice()
        } else {
            heap.resize(self.depth, 0.0);
            heap.as_mut_slice()
        };

        let mut len = 0;
        for op in &self.ops {
            let value = match op {
                Op::Number(value) => *value,
                Op::Variable(variable) => resolve(variable)?,
                Op::Negate => {
                    len -= 1;
                    -stack[len]
                }
                Op::Binary(op) => {
                    len -= 2;
                    op.apply(stack[len], stack[len + 1])?
                }
                Op::BinaryNumber(op, rhs) => {
                    len -= 1;
                    op.apply(stack[len], *rhs)?
                }
                Op::BinaryVariable(op, variable) => {
                    let rhs = finite(resolve(variable)?)?;
                    len -= 1;
                    op.apply(stack[len], rhs)?
                }
                Op::Call { name, args } => {
                    len -= args;
                    name.call(&stack[len..len + args])?
                }
            };
            stack[len] = finite(value)?;
            len += 1;
        }
        Ok(stack[0])
    }
}

impl ExprRuntime {
    /// Creates a new expression runtime.
    pub fn new() -> Self {
        Self
    }

    /// Evaluates one expression against a variable map.
    pub fn evaluate(
        &self,
        expression: &str,
        variables: &BTreeMap<String, f64>,
    ) -> Result<f64, ExprError> {
        self.compile(expression)?.evaluate(|name| named_value(variables, name))
    }

    /// Parses an expression once for reuse across repeated evaluations.
    pub(crate) fn compile(&self, expression: &str) -> Result<CompiledExpr, ExprError> {
        let ast = parse(expression, &mut TreeBuilder)?;
        Ok(CompiledExpr { ast })
    }

    /// Evaluates a dependency graph of named expressions.
    pub fn evaluate_graph(
        &self,
        graph: &BTreeMap<String, String>,
        base_variables: &BTreeMap<String, f64>,
    ) -> Result<BTreeMap<String, f64>, ExprError> {
        let mut parsed = BTreeMap::<String, Expr>::new();
        let mut deps = BTreeMap::<String, BTreeSet<String>>::new();
        for (name, expression) in graph {
            let ast = self.compile(expression)?.ast;
            let mut refs = BTreeSet::new();
            collect_variable_refs(&ast, &mut refs);
            refs.remove(name);
            deps.insert(name.clone(), refs);
            parsed.insert(name.clone(), ast);
        }

        let mut values = base_variables.clone();
        let mut pending = parsed.keys().cloned().collect::<BTreeSet<_>>();

        while !pending.is_empty() {
            let mut progressed = false;
            let keys = pending.iter().cloned().collect::<Vec<_>>();
            for key in keys {
                let ready = deps
                    .get(&key)
                    .map(|required| required.iter().all(|dep| values.contains_key(dep)))
                    .unwrap_or(true);
                if !ready {
                    continue;
                }

                let ast = parsed.get(&key).expect("pending keys always parsed");
                let value = eval_node(ast, &mut |name| named_value(&values, name))?;
                values.insert(key.clone(), value);
                pending.remove(&key);
                progressed = true;
            }

            if !progressed {
                return Err(ExprError::GraphUnresolved {
                    remaining: pending.into_iter().collect::<Vec<_>>(),
                });
            }
        }

        Ok(values)
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Expr {
    Number(f64),
    Variable(String),
    Unary { op: UnaryOp, value: Box<Expr> },
    Binary { op: BinaryOp, left: Box<Expr>, right: Box<Expr> },
    Call { name: Function, args: Vec<Expr> },
}

impl Expr {
    /// Replays this expression into another builder, as if it were parsed again.
    fn rebuild<B: Builder>(&self, builder: &mut B) -> B::Node {
        match self {
            Expr::Number(value) => builder.number(*value),
            Expr::Variable(name) => builder.variable(name),
            Expr::Unary { op, value } => {
                let value = value.rebuild(builder);
                builder.unary(*op, value)
            }
            Expr::Binary { op, left, right } => {
                let left = left.rebuild(builder);
                let right = right.rebuild(builder);
                builder.binary(*op, left, right)
            }
            Expr::Call { name, args } => {
                let args = args.iter().map(|arg| arg.rebuild(builder)).collect();
                builder.call(name.name(), args)
            }
        }
    }
}

/// Receives the parts of an expression as they are parsed, operands first.
trait Builder {
    type Node;

    fn number(&mut self, value: f64) -> Self::Node;
    fn variable(&mut self, name: &str) -> Self::Node;
    fn unary(&mut self, op: UnaryOp, value: Self::Node) -> Self::Node;
    fn binary(&mut self, op: BinaryOp, left: Self::Node, right: Self::Node) -> Self::Node;
    fn call(&mut self, name: &str, args: Vec<Self::Node>) -> Self::Node;
}

struct TreeBuilder;

impl Builder for TreeBuilder {
    type Node = Expr;

    fn number(&mut self, value: f64) -> Expr {
        Expr::Number(value)
    }

    fn variable(&mut self, name: &str) -> Expr {
        Expr::Variable(name.to_string())
    }

    fn unary(&mut self, op: UnaryOp, value: Expr) -> Expr {
        Expr::Unary { op, value: Box::new(value) }
    }

    fn binary(&mut self, op: BinaryOp, left: Expr, right: Expr) -> Expr {
        Expr::Binary { op, left: Box::new(left), right: Box::new(right) }
    }

    fn call(&mut self, name: &str, args: Vec<Expr>) -> Expr {
        Expr::Call { name: Function::from_name(name), args }
    }
}

/// Emits postfix operations; the nodes themselves carry nothing. Operations on
/// constants are computed here unless they fail, which must wait for evaluation.
struct ProgramBuilder<V, F> {
    variable: F,
    ops: Vec<Op<V>>,
    len: usize,
    depth: usize,
}

impl<V, F: Fn(&str) -> V> ProgramBuilder<V, F> {
    fn new(variable: F) -> Self {
        Self { variable, ops: Vec::new(), len: 0, depth: 0 }
    }

    /// Replaces the last `operands` operations with `result` if all are constants.
    /// An operand that ends in a number is nothing but that number.
    fn fold(
        &mut self,
        operands: usize,
        result: impl FnOnce(&[f64]) -> Result<f64, ExprError>,
    ) -> bool {
        let (Some(first), Some(Op::Number(_))) =
            (self.ops.len().checked_sub(operands), self.ops.last())
        else {
            return false;
        };
        let constants = self.ops[first..]
            .iter()
            .map(|op| match op {
                Op::Number(value) if value.is_finite() => Some(*value),
                _ => None,
            })
            .collect::<Option<SmallVec<[f64; 4]>>>();
        let Some(Ok(value)) = constants.map(|constants| finite(result(&constants)?)) else {
            return false;
        };
        self.ops.truncate(first);
        self.len -= operands;
        self.emit(Op::Number(value), 0);
        true
    }

    /// Appends an operation that replaces `operands` stack values with its result.
    fn emit(&mut self, op: Op<V>, operands: usize) {
        self.ops.push(op);
        self.len = self.len - operands + 1;
        self.depth = self.depth.max(self.len);
    }

    fn finish(self) -> Program<V> {
        Program { ops: self.ops.into_boxed_slice(), depth: self.depth }
    }
}

impl<V, F: Fn(&str) -> V> Builder for ProgramBuilder<V, F> {
    type Node = ();

    fn number(&mut self, value: f64) {
        self.emit(Op::Number(value), 0);
    }

    fn variable(&mut self, name: &str) {
        let variable = (self.variable)(name);
        self.emit(Op::Variable(variable), 0);
    }

    fn unary(&mut self, op: UnaryOp, (): ()) {
        match op {
            UnaryOp::Plus => {}
            UnaryOp::Minus => {
                if !self.fold(1, |values| Ok(-values[0])) {
                    self.emit(Op::Negate, 1);
                }
            }
        }
    }

    fn binary(&mut self, op: BinaryOp, (): (), (): ()) {
        if self.fold(2, |values| op.apply(values[0], values[1])) {
            return;
        }
        self.len -= 1;
        match self.ops.pop() {
            Some(Op::Number(rhs)) if rhs.is_finite() => self.emit(Op::BinaryNumber(op, rhs), 1),
            Some(Op::Variable(rhs)) => self.emit(Op::BinaryVariable(op, rhs), 1),
            rhs => {
                self.len += 1;
                self.ops.extend(rhs);
                self.emit(Op::Binary(op), 2);
            }
        }
    }

    fn call(&mut self, name: &str, args: Vec<()>) {
        let (name, args) = (Function::from_name(name), args.len());
        match (&name, args) {
            (Function::Min, 2) => return self.binary(BinaryOp::Min, (), ()),
            (Function::Max, 2) => return self.binary(BinaryOp::Max, (), ()),
            _ => {}
        }
        if !self.fold(args, |values| name.call(values)) {
            self.emit(Op::Call { name, args }, args);
        }
    }
}

/// Called function, resolved while parsing. Unknown names stay valid until they
/// are evaluated, after their arguments.
#[derive(Clone, PartialEq)]
enum Function {
    Log,
    Ln,
    Exp,
    Abs,
    Floor,
    Ceil,
    Round,
    Sqrt,
    Mod,
    Min,
    Max,
    Pow,
    Clamp,
    Unknown(String),
}

impl Function {
    fn from_name(name: &str) -> Self {
        match name {
            "log" => Self::Log,
            "ln" => Self::Ln,
            "exp" => Self::Exp,
            "abs" => Self::Abs,
            "floor" => Self::Floor,
            "ceil" => Self::Ceil,
            "round" => Self::Round,
            "sqrt" => Self::Sqrt,
            "mod" => Self::Mod,
            "min" => Self::Min,
            "max" => Self::Max,
            "pow" => Self::Pow,
            "clamp" => Self::Clamp,
            _ => Self::Unknown(name.to_string()),
        }
    }

    fn name(&self) -> &str {
        match self {
            Self::Log => "log",
            Self::Ln => "ln",
            Self::Exp => "exp",
            Self::Abs => "abs",
            Self::Floor => "floor",
            Self::Ceil => "ceil",
            Self::Round => "round",
            Self::Sqrt => "sqrt",
            Self::Mod => "mod",
            Self::Min => "min",
            Self::Max => "max",
            Self::Pow => "pow",
            Self::Clamp => "clamp",
            Self::Unknown(name) => name,
        }
    }
}

impl fmt::Debug for Function {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.name(), f)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnaryOp {
    Plus,
    Minus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Greater,
    GreaterEqual,
    Less,
    LessEqual,
    Equal,
    NotEqual,
    /// `min` and `max` calls with two arguments; only programs treat them as operators.
    Min,
    Max,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Token<'a> {
    Number(f64),
    Ident(&'a str),
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
    EqualEqual,
    BangEqual,
    LParen,
    RParen,
    Comma,
    End,
}

impl Token<'_> {
    fn label(&self) -> String {
        match self {
            Token::Number(value) => value.to_string(),
            Token::Ident(name) => name.to_string(),
            Token::Plus => "+".to_string(),
            Token::Minus => "-".to_string(),
            Token::Star => "*".to_string(),
            Token::Slash => "/".to_string(),
            Token::Percent => "%".to_string(),
            Token::Less => "<".to_string(),
            Token::LessEqual => "<=".to_string(),
            Token::Greater => ">".to_string(),
            Token::GreaterEqual => ">=".to_string(),
            Token::EqualEqual => "==".to_string(),
            Token::BangEqual => "!=".to_string(),
            Token::LParen => "(".to_string(),
            Token::RParen => ")".to_string(),
            Token::Comma => ",".to_string(),
            Token::End => "<end>".to_string(),
        }
    }
}

struct Lexer<'a> {
    input: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Lexer<'a> {
    fn new(input: &'a str) -> Self {
        Self { input, bytes: input.as_bytes(), pos: 0 }
    }

    fn next_token(&mut self) -> Result<(Token<'a>, usize), ExprError> {
        self.skip_spaces();
        let position = self.pos;
        let Some(byte) = self.bytes.get(self.pos).copied() else {
            return Ok((Token::End, position));
        };

        let token = match byte {
            b'+' => {
                self.pos += 1;
                Token::Plus
            }
            b'-' => {
                self.pos += 1;
                Token::Minus
            }
            b'*' => {
                self.pos += 1;
                Token::Star
            }
            b'/' => {
                self.pos += 1;
                Token::Slash
            }
            b'%' => {
                self.pos += 1;
                Token::Percent
            }
            b'<' => {
                self.pos += 1;
                if matches!(self.bytes.get(self.pos), Some(b'=')) {
                    self.pos += 1;
                    Token::LessEqual
                } else {
                    Token::Less
                }
            }
            b'>' => {
                self.pos += 1;
                if matches!(self.bytes.get(self.pos), Some(b'=')) {
                    self.pos += 1;
                    Token::GreaterEqual
                } else {
                    Token::Greater
                }
            }
            b'=' => {
                self.pos += 1;
                if matches!(self.bytes.get(self.pos), Some(b'=')) {
                    self.pos += 1;
                    Token::EqualEqual
                } else {
                    return Err(ExprError::UnexpectedToken { token: "=".to_string(), position });
                }
            }
            b'!' => {
                self.pos += 1;
                if matches!(self.bytes.get(self.pos), Some(b'=')) {
                    self.pos += 1;
                    Token::BangEqual
                } else {
                    return Err(ExprError::UnexpectedToken { token: "!".to_string(), position });
                }
            }
            b'(' => {
                self.pos += 1;
                Token::LParen
            }
            b')' => {
                self.pos += 1;
                Token::RParen
            }
            b',' => {
                self.pos += 1;
                Token::Comma
            }
            b'0'..=b'9' | b'.' => self.lex_number()?,
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => self.lex_ident(),
            _ => {
                return Err(ExprError::UnexpectedToken {
                    token: (byte as char).to_string(),
                    position,
                })
            }
        };

        Ok((token, position))
    }

    fn skip_spaces(&mut self) {
        while let Some(byte) = self.bytes.get(self.pos) {
            if byte.is_ascii_whitespace() {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn lex_ident(&mut self) -> Token<'a> {
        let start = self.pos;
        while let Some(byte) = self.bytes.get(self.pos) {
            if byte.is_ascii_alphanumeric() || *byte == b'_' {
                self.pos += 1;
            } else {
                break;
            }
        }
        Token::Ident(&self.input[start..self.pos])
    }

    fn lex_number(&mut self) -> Result<Token<'a>, ExprError> {
        let start = self.pos;
        let mut seen_dot = false;
        let mut seen_exp = false;

        while let Some(byte) = self.bytes.get(self.pos) {
            match *byte {
                b'0'..=b'9' => self.pos += 1,
                b'.' if !seen_dot && !seen_exp => {
                    seen_dot = true;
                    self.pos += 1;
                }
                b'e' | b'E' if !seen_exp => {
                    seen_exp = true;
                    self.pos += 1;
                    if let Some(sign) = self.bytes.get(self.pos) {
                        if *sign == b'+' || *sign == b'-' {
                            self.pos += 1;
                        }
                    }
                }
                _ => break,
            }
        }

        let literal = &self.input[start..self.pos];
        let value = literal
            .parse::<f64>()
            .map_err(|_| ExprError::InvalidNumber { literal: literal.to_string() })?;
        Ok(Token::Number(value))
    }
}

/// Parses an expression into `builder` and returns the node for the whole of it.
fn parse<B: Builder>(expression: &str, builder: &mut B) -> Result<B::Node, ExprError> {
    let trimmed = expression.trim();
    if trimmed.is_empty() {
        return Err(ExprError::Empty);
    }

    let mut lexer = Lexer::new(trimmed);
    let current = lexer.next_token()?;
    Parser { lexer, current, builder }.parse()
}

struct Parser<'a, B> {
    lexer: Lexer<'a>,
    current: (Token<'a>, usize),
    builder: &'a mut B,
}

impl<B: Builder> Parser<'_, B> {
    fn parse(mut self) -> Result<B::Node, ExprError> {
        let expr = self.parse_expression()?;
        if !matches!(self.current.0, Token::End) {
            return Err(ExprError::UnexpectedToken {
                token: self.current.0.label(),
                position: self.current.1,
            });
        }
        Ok(expr)
    }

    fn parse_expression(&mut self) -> Result<B::Node, ExprError> {
        self.parse_comparison()
    }

    fn parse_comparison(&mut self) -> Result<B::Node, ExprError> {
        let mut left = self.parse_additive()?;
        loop {
            let op = match self.current.0 {
                Token::Greater => BinaryOp::Greater,
                Token::GreaterEqual => BinaryOp::GreaterEqual,
                Token::Less => BinaryOp::Less,
                Token::LessEqual => BinaryOp::LessEqual,
                Token::EqualEqual => BinaryOp::Equal,
                Token::BangEqual => BinaryOp::NotEqual,
                _ => break,
            };
            self.bump()?;
            let right = self.parse_additive()?;
            left = self.builder.binary(op, left, right);
        }
        Ok(left)
    }

    fn parse_additive(&mut self) -> Result<B::Node, ExprError> {
        let mut left = self.parse_term()?;
        loop {
            let op = match self.current.0 {
                Token::Plus => BinaryOp::Add,
                Token::Minus => BinaryOp::Sub,
                _ => break,
            };
            self.bump()?;
            let right = self.parse_term()?;
            left = self.builder.binary(op, left, right);
        }
        Ok(left)
    }

    fn parse_term(&mut self) -> Result<B::Node, ExprError> {
        let mut left = self.parse_unary()?;
        loop {
            let op = match self.current.0 {
                Token::Star => BinaryOp::Mul,
                Token::Slash => BinaryOp::Div,
                Token::Percent => BinaryOp::Mod,
                _ => break,
            };
            self.bump()?;
            let right = self.parse_unary()?;
            left = self.builder.binary(op, left, right);
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<B::Node, ExprError> {
        match self.current.0 {
            Token::Plus => {
                self.bump()?;
                let value = self.parse_unary()?;
                Ok(self.builder.unary(UnaryOp::Plus, value))
            }
            Token::Minus => {
                self.bump()?;
                let value = self.parse_unary()?;
                Ok(self.builder.unary(UnaryOp::Minus, value))
            }
            _ => self.parse_primary(),
        }
    }

    fn parse_primary(&mut self) -> Result<B::Node, ExprError> {
        match self.current.0 {
            Token::Number(value) => {
                self.bump()?;
                Ok(self.builder.number(value))
            }
            Token::Ident(name) => {
                self.bump()?;
                if matches!(self.current.0, Token::LParen) {
                    self.bump()?;
                    let mut args = Vec::new();
                    if !matches!(self.current.0, Token::RParen) {
                        loop {
                            args.push(self.parse_expression()?);
                            if matches!(self.current.0, Token::Comma) {
                                self.bump()?;
                                continue;
                            }
                            break;
                        }
                    }
                    self.expect(Token::RParen)?;
                    Ok(self.builder.call(name, args))
                } else {
                    Ok(self.builder.variable(name))
                }
            }
            Token::LParen => {
                self.bump()?;
                let inner = self.parse_expression()?;
                self.expect(Token::RParen)?;
                Ok(inner)
            }
            _ => Err(ExprError::UnexpectedToken {
                token: self.current.0.label(),
                position: self.current.1,
            }),
        }
    }

    fn expect(&mut self, expected: Token) -> Result<(), ExprError> {
        if std::mem::discriminant(&self.current.0) == std::mem::discriminant(&expected) {
            self.bump()
        } else {
            Err(ExprError::UnexpectedToken {
                token: self.current.0.label(),
                position: self.current.1,
            })
        }
    }

    fn bump(&mut self) -> Result<(), ExprError> {
        self.current = self.lexer.next_token()?;
        Ok(())
    }
}

fn named_value(variables: &BTreeMap<String, f64>, name: &String) -> Result<f64, ExprError> {
    variables.get(name).copied().ok_or_else(|| ExprError::UnknownVariable { name: name.clone() })
}

fn eval_node<F>(expr: &Expr, resolve: &mut F) -> Result<f64, ExprError>
where
    F: FnMut(&String) -> Result<f64, ExprError>,
{
    let value = match expr {
        Expr::Number(value) => *value,
        Expr::Variable(variable) => resolve(variable)?,
        Expr::Unary { op, value } => {
            let inner = eval_node(value, resolve)?;
            match op {
                UnaryOp::Plus => inner,
                UnaryOp::Minus => -inner,
            }
        }
        Expr::Binary { op, left, right } => {
            let lhs = eval_node(left, resolve)?;
            let rhs = eval_node(right, resolve)?;
            op.apply(lhs, rhs)?
        }
        Expr::Call { name, args } => {
            let args = args
                .iter()
                .map(|arg| eval_node(arg, resolve))
                .collect::<Result<SmallVec<[f64; 4]>, _>>()?;
            name.call(&args)?
        }
    };

    finite(value)
}

fn finite(value: f64) -> Result<f64, ExprError> {
    if value.is_finite() {
        Ok(value)
    } else {
        Err(ExprError::NonFiniteResult)
    }
}

impl BinaryOp {
    #[inline]
    fn apply(self, lhs: f64, rhs: f64) -> Result<f64, ExprError> {
        Ok(match self {
            BinaryOp::Add => lhs + rhs,
            BinaryOp::Sub => lhs - rhs,
            BinaryOp::Mul => lhs * rhs,
            BinaryOp::Div | BinaryOp::Mod if rhs == 0.0 => return Err(ExprError::DivisionByZero),
            BinaryOp::Div => lhs / rhs,
            BinaryOp::Mod => lhs % rhs,
            BinaryOp::Greater => bool_to_f64(lhs > rhs),
            BinaryOp::GreaterEqual => bool_to_f64(lhs >= rhs),
            BinaryOp::Less => bool_to_f64(lhs < rhs),
            BinaryOp::LessEqual => bool_to_f64(lhs <= rhs),
            BinaryOp::Equal => bool_to_f64(lhs == rhs),
            BinaryOp::NotEqual => bool_to_f64(lhs != rhs),
            BinaryOp::Min => lhs.min(rhs),
            BinaryOp::Max => lhs.max(rhs),
        })
    }
}

impl Function {
    fn call(&self, args: &[f64]) -> Result<f64, ExprError> {
        match self {
            Function::Log => log_fn(args),
            Function::Ln => unary("ln", args, f64::ln),
            Function::Exp => unary("exp", args, f64::exp),
            Function::Abs => unary("abs", args, f64::abs),
            Function::Floor => unary("floor", args, f64::floor),
            Function::Ceil => unary("ceil", args, f64::ceil),
            Function::Round => unary("round", args, f64::round),
            Function::Sqrt => unary("sqrt", args, f64::sqrt),
            Function::Mod => modulo("mod", args),
            Function::Min => binary("min", args, f64::min),
            Function::Max => binary("max", args, f64::max),
            Function::Pow => binary("pow", args, f64::powf),
            // `f64::clamp` panics if min > max; normalize so inverted expr args never panic.
            Function::Clamp => {
                ternary("clamp", args, |value, a, b| value.clamp(a.min(b), a.max(b)))
            }
            Function::Unknown(name) => Err(ExprError::UnknownFunction { name: name.clone() }),
        }
    }
}

fn unary(name: &str, args: &[f64], f: impl FnOnce(f64) -> f64) -> Result<f64, ExprError> {
    if args.len() != 1 {
        return Err(ExprError::FunctionArity {
            name: name.to_string(),
            expected: "1 argument",
            actual: args.len(),
        });
    }
    Ok(f(args[0]))
}

fn binary(name: &str, args: &[f64], f: impl FnOnce(f64, f64) -> f64) -> Result<f64, ExprError> {
    if args.len() != 2 {
        return Err(ExprError::FunctionArity {
            name: name.to_string(),
            expected: "2 arguments",
            actual: args.len(),
        });
    }
    Ok(f(args[0], args[1]))
}

fn ternary(
    name: &str,
    args: &[f64],
    f: impl FnOnce(f64, f64, f64) -> f64,
) -> Result<f64, ExprError> {
    if args.len() != 3 {
        return Err(ExprError::FunctionArity {
            name: name.to_string(),
            expected: "3 arguments",
            actual: args.len(),
        });
    }
    Ok(f(args[0], args[1], args[2]))
}

fn log_fn(args: &[f64]) -> Result<f64, ExprError> {
    match args {
        [value] => Ok(value.log10()),
        [value, base] => Ok(value.log(*base)),
        _ => Err(ExprError::FunctionArity {
            name: "log".to_string(),
            expected: "1 or 2 arguments",
            actual: args.len(),
        }),
    }
}

fn modulo(name: &str, args: &[f64]) -> Result<f64, ExprError> {
    if args.len() != 2 {
        return Err(ExprError::FunctionArity {
            name: name.to_string(),
            expected: "2 arguments",
            actual: args.len(),
        });
    }
    if args[1] == 0.0 {
        return Err(ExprError::DivisionByZero);
    }
    Ok(args[0] % args[1])
}

fn bool_to_f64(value: bool) -> f64 {
    if value {
        1.0
    } else {
        0.0
    }
}

fn collect_variable_refs(expr: &Expr, out: &mut BTreeSet<String>) {
    match expr {
        Expr::Number(_) => {}
        Expr::Variable(name) => {
            out.insert(name.clone());
        }
        Expr::Unary { value, .. } => collect_variable_refs(value, out),
        Expr::Binary { left, right, .. } => {
            collect_variable_refs(left, out);
            collect_variable_refs(right, out);
        }
        Expr::Call { args, .. } => {
            for arg in args {
                collect_variable_refs(arg, out);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{named_value, CompiledExpr, ExprError, ExprRuntime, Program};

    impl ExprRuntime {
        fn evaluate_compiled(
            &self,
            expression: &CompiledExpr,
            variables: &BTreeMap<String, f64>,
        ) -> Result<f64, ExprError> {
            expression.evaluate(|name| named_value(variables, name))
        }

        fn evaluate_compiled_with_resolver(
            &self,
            expression: &CompiledExpr,
            mut resolve: impl FnMut(&str) -> Option<f64>,
        ) -> Result<f64, ExprError> {
            expression.evaluate(|name| {
                resolve(name).ok_or_else(|| ExprError::UnknownVariable { name: name.clone() })
            })
        }
    }

    #[test]
    fn evaluate_supports_whitelisted_math_functions_deterministically() {
        let runtime = ExprRuntime::new();
        let mut vars = BTreeMap::new();
        vars.insert("x".to_string(), 4.0);
        vars.insert("y".to_string(), 3.0);

        let value = runtime
            .evaluate("max(x, y) + pow(2, 3) + floor(2.8) + clamp(-1, 0, 2)", &vars)
            .expect("expression should evaluate");

        assert_eq!(value, 4.0 + 8.0 + 2.0 + 0.0);
    }

    #[test]
    fn evaluate_clamp_with_inverted_bounds_returns_error_free_result() {
        let runtime = ExprRuntime::new();
        let vars = BTreeMap::new();

        assert_eq!(
            runtime.evaluate("clamp(5, 10, 0)", &vars).expect("inverted bounds must not panic"),
            5.0
        );
        assert_eq!(runtime.evaluate("clamp(-3, 10, 0)", &vars).expect("inverted bounds"), 0.0);
        assert_eq!(runtime.evaluate("clamp(99, 10, 0)", &vars).expect("inverted bounds"), 10.0);
        assert_eq!(runtime.evaluate("clamp(5, 0, 10)", &vars).expect("normal bounds"), 5.0);

        let compiled = runtime.compile("clamp(5, hi, lo)").expect("compile");
        let resolved = runtime
            .evaluate_compiled_with_resolver(&compiled, |name| match name {
                "hi" => Some(10.0),
                "lo" => Some(0.0),
                _ => None,
            })
            .expect("resolver clamp with inverted bounds must not panic");
        assert_eq!(resolved, 5.0);
    }

    #[test]
    fn evaluate_supports_extended_math_functions_deterministically() {
        let runtime = ExprRuntime::new();
        let value = runtime
            .evaluate(
                "log(100) + log(8, 2) + ln(exp(1)) + exp(0) + mod(10, 3) + (10 % 4)",
                &BTreeMap::new(),
            )
            .expect("expression should evaluate");

        assert!((value - 10.0).abs() < 1e-12, "expected 10.0, got {value}");
    }

    #[test]
    fn evaluate_supports_comparison_operators_with_numeric_boolean_results() {
        let runtime = ExprRuntime::new();

        assert_eq!(runtime.evaluate("3 > 2", &BTreeMap::new()).expect("comparison"), 1.0);
        assert_eq!(runtime.evaluate("3 >= 3", &BTreeMap::new()).expect("comparison"), 1.0);
        assert_eq!(runtime.evaluate("2 < 1", &BTreeMap::new()).expect("comparison"), 0.0);
        assert_eq!(runtime.evaluate("2 <= 1", &BTreeMap::new()).expect("comparison"), 0.0);
        assert_eq!(runtime.evaluate("2 == 2", &BTreeMap::new()).expect("comparison"), 1.0);
        assert_eq!(runtime.evaluate("2 != 2", &BTreeMap::new()).expect("comparison"), 0.0);
    }

    #[test]
    fn evaluate_comparison_has_lower_precedence_than_arithmetic() {
        let runtime = ExprRuntime::new();
        let value = runtime
            .evaluate("1 + 2 > 2 * 1", &BTreeMap::new())
            .expect("expression should evaluate");
        assert_eq!(value, 1.0);
    }

    #[test]
    fn evaluate_is_case_sensitive_for_variables() {
        let runtime = ExprRuntime::new();
        let mut vars = BTreeMap::new();
        vars.insert("value".to_string(), 5.0);

        let err = runtime.evaluate("Value + 1", &vars).expect_err("case mismatch should fail");
        assert!(matches!(err, ExprError::UnknownVariable { name } if name == "Value"));
    }

    #[test]
    fn evaluate_rejects_unknown_function() {
        let runtime = ExprRuntime::new();
        let vars = BTreeMap::new();
        let err =
            runtime.evaluate("sin(1)", &vars).expect_err("non-whitelisted function should fail");
        assert!(matches!(err, ExprError::UnknownFunction { name } if name == "sin"));
    }

    #[test]
    fn evaluate_rejects_empty_expression() {
        let runtime = ExprRuntime::new();
        let err = runtime.evaluate("   ", &BTreeMap::new()).expect_err("empty input should fail");
        assert!(matches!(err, ExprError::Empty));
    }

    #[test]
    fn evaluate_rejects_invalid_number_literal() {
        let runtime = ExprRuntime::new();
        let err =
            runtime.evaluate("0 + 1e+", &BTreeMap::new()).expect_err("invalid number must fail");
        assert!(matches!(err, ExprError::InvalidNumber { literal } if literal == "1e+"));
    }

    #[test]
    fn evaluate_reports_unexpected_token_with_position() {
        let runtime = ExprRuntime::new();
        let err = runtime.evaluate("1 + )", &BTreeMap::new()).expect_err("parse must fail");
        assert!(
            matches!(err, ExprError::UnexpectedToken { token, position } if token == ")" && position == 4)
        );
    }

    #[test]
    fn evaluate_reports_invalid_first_token_without_panicking() {
        let runtime = ExprRuntime::new();
        let err = runtime.evaluate("@ + 1", &BTreeMap::new()).expect_err("parse must fail");
        assert!(
            matches!(err, ExprError::UnexpectedToken { token, position } if token == "@" && position == 0)
        );
    }

    #[test]
    fn evaluate_reports_single_equals_token_as_unexpected() {
        let runtime = ExprRuntime::new();
        let err = runtime.evaluate("1 = 1", &BTreeMap::new()).expect_err("parse must fail");
        assert!(
            matches!(err, ExprError::UnexpectedToken { token, position } if token == "=" && position == 2)
        );
    }

    #[test]
    fn evaluate_reports_division_by_zero() {
        let runtime = ExprRuntime::new();
        let err = runtime.evaluate("10 / (3 - 3)", &BTreeMap::new()).expect_err("must reject /0");
        assert!(matches!(err, ExprError::DivisionByZero));
    }

    #[test]
    fn evaluate_reports_modulo_by_zero() {
        let runtime = ExprRuntime::new();
        let err = runtime.evaluate("10 % 0", &BTreeMap::new()).expect_err("must reject %0");
        assert!(matches!(err, ExprError::DivisionByZero));

        let err = runtime.evaluate("mod(10, 0)", &BTreeMap::new()).expect_err("must reject mod/0");
        assert!(matches!(err, ExprError::DivisionByZero));
    }

    #[test]
    fn evaluate_reports_non_finite_result() {
        let runtime = ExprRuntime::new();
        let err = runtime.evaluate("sqrt(-1)", &BTreeMap::new()).expect_err("nan must fail");
        assert!(matches!(err, ExprError::NonFiniteResult));
    }

    #[test]
    fn evaluate_reports_function_arity_mismatch() {
        let runtime = ExprRuntime::new();
        let err = runtime.evaluate("max(1)", &BTreeMap::new()).expect_err("arity must fail");
        assert!(matches!(
            err,
            ExprError::FunctionArity { name, expected, actual }
            if name == "max" && expected == "2 arguments" && actual == 1
        ));
    }

    #[test]
    fn evaluate_reports_new_function_arity_mismatch() {
        let runtime = ExprRuntime::new();
        let err = runtime.evaluate("mod(1)", &BTreeMap::new()).expect_err("arity must fail");
        assert!(matches!(
            err,
            ExprError::FunctionArity { name, expected, actual }
            if name == "mod" && expected == "2 arguments" && actual == 1
        ));
    }

    #[test]
    fn evaluate_honors_precedence_and_parentheses() {
        let runtime = ExprRuntime::new();
        let value = runtime
            .evaluate("1 + 2 * (3 + 4) - 5", &BTreeMap::new())
            .expect("expression should evaluate");
        assert_eq!(value, 10.0);
    }

    #[test]
    fn evaluate_graph_resolves_dependencies_in_stable_order() {
        let runtime = ExprRuntime::new();
        let mut graph = BTreeMap::new();
        graph.insert("b".to_string(), "a + 2".to_string());
        graph.insert("a".to_string(), "base + 1".to_string());
        graph.insert("c".to_string(), "max(a, b)".to_string());

        let mut base = BTreeMap::new();
        base.insert("base".to_string(), 3.0);

        let result = runtime.evaluate_graph(&graph, &base).expect("graph should resolve");
        assert_eq!(result.get("a"), Some(&4.0));
        assert_eq!(result.get("b"), Some(&6.0));
        assert_eq!(result.get("c"), Some(&6.0));
    }

    #[test]
    fn evaluate_graph_reports_unresolved_cycles() {
        let runtime = ExprRuntime::new();
        let mut graph = BTreeMap::new();
        graph.insert("a".to_string(), "b + 1".to_string());
        graph.insert("b".to_string(), "a + 1".to_string());

        let err =
            runtime.evaluate_graph(&graph, &BTreeMap::new()).expect_err("cyclic graph should fail");
        assert!(
            matches!(err, ExprError::GraphUnresolved { remaining } if remaining == vec!["a".to_string(), "b".to_string()])
        );
    }

    #[test]
    fn evaluate_graph_allows_self_reference_from_base_variables() {
        let runtime = ExprRuntime::new();
        let graph = BTreeMap::from([("a".to_string(), "a + 2".to_string())]);
        let base = BTreeMap::from([("a".to_string(), 5.0)]);

        let result = runtime.evaluate_graph(&graph, &base).expect("self-reference should resolve");
        assert_eq!(result.get("a"), Some(&7.0));
    }

    #[test]
    fn evaluate_graph_reports_unresolved_external_dependency() {
        let runtime = ExprRuntime::new();
        let graph = BTreeMap::from([("a".to_string(), "missing + 1".to_string())]);

        let err =
            runtime.evaluate_graph(&graph, &BTreeMap::new()).expect_err("missing dep must fail");
        assert!(
            matches!(err, ExprError::GraphUnresolved { remaining } if remaining == vec!["a".to_string()])
        );
    }

    #[test]
    fn compile_and_evaluate_compiled_are_reusable() {
        let runtime = ExprRuntime::new();
        let compiled = runtime.compile("x * 2 + 1").expect("compile expression");

        let vars_a = BTreeMap::from([("x".to_string(), 3.0)]);
        let vars_b = BTreeMap::from([("x".to_string(), 7.0)]);

        assert_eq!(runtime.evaluate_compiled(&compiled, &vars_a).expect("evaluate vars a"), 7.0);
        assert_eq!(runtime.evaluate_compiled(&compiled, &vars_b).expect("evaluate vars b"), 15.0);
    }

    #[test]
    fn evaluate_compiled_with_resolver_supports_lookup() {
        let runtime = ExprRuntime::new();
        let compiled = runtime.compile("max(step + 1, total)").expect("compile expression");
        let value = runtime
            .evaluate_compiled_with_resolver(&compiled, |name| match name {
                "step" => Some(2.0),
                "total" => Some(4.0),
                _ => None,
            })
            .expect("evaluate with resolver");

        assert_eq!(value, 4.0);
    }

    #[test]
    fn evaluate_compiled_with_resolver_covers_whitelisted_function_paths() {
        let runtime = ExprRuntime::new();
        let compiled = runtime
            .compile(
                "log(100) + log(value, base) + ln(exp(1)) + abs(neg) + floor(floor_in) + \
                 ceil(ceil_in) + round(round_in) + sqrt(sqrt_in) + mod(mod_left, mod_right) + \
                 min(left, right) + max(left, right) + pow(pow_base, pow_exp) + \
                 clamp(clamp_value, clamp_min, clamp_max)",
            )
            .expect("compile expression");

        let value = runtime
            .evaluate_compiled_with_resolver(&compiled, |name| match name {
                "value" => Some(8.0),
                "base" => Some(2.0),
                "neg" => Some(-2.0),
                "floor_in" => Some(2.8),
                "ceil_in" => Some(2.1),
                "round_in" => Some(2.6),
                "sqrt_in" => Some(9.0),
                "mod_left" => Some(10.0),
                "mod_right" => Some(3.0),
                "left" => Some(4.0),
                "right" => Some(6.0),
                "pow_base" => Some(2.0),
                "pow_exp" => Some(3.0),
                "clamp_value" => Some(7.0),
                "clamp_min" => Some(0.0),
                "clamp_max" => Some(5.0),
                _ => None,
            })
            .expect("evaluate with resolver");

        assert!((value - 43.0).abs() < 1e-12, "expected 43.0, got {value}");
    }

    #[test]
    fn evaluate_compiled_with_resolver_reports_function_and_lookup_errors() {
        let runtime = ExprRuntime::new();

        let unknown_fn = runtime.compile("sin(step)").expect("compile expression");
        let err = runtime
            .evaluate_compiled_with_resolver(&unknown_fn, |name| (name == "step").then_some(1.0))
            .expect_err("unknown function should fail");
        assert!(matches!(err, ExprError::UnknownFunction { name } if name == "sin"));

        let arity = runtime.compile("max(step)").expect("compile expression");
        let err = runtime
            .evaluate_compiled_with_resolver(&arity, |name| (name == "step").then_some(1.0))
            .expect_err("arity mismatch should fail");
        assert!(matches!(
            err,
            ExprError::FunctionArity { name, expected, actual }
            if name == "max" && expected == "2 arguments" && actual == 1
        ));

        let unknown_var = runtime.compile("step + missing").expect("compile expression");
        let err = runtime
            .evaluate_compiled_with_resolver(&unknown_var, |name| (name == "step").then_some(1.0))
            .expect_err("unknown variable should fail");
        assert!(matches!(err, ExprError::UnknownVariable { name } if name == "missing"));
    }

    #[test]
    fn evaluate_compiled_with_resolver_reports_division_and_non_finite_errors() {
        let runtime = ExprRuntime::new();

        let div_zero = runtime.compile("10 / zero").expect("compile expression");
        let err = runtime
            .evaluate_compiled_with_resolver(&div_zero, |name| (name == "zero").then_some(0.0))
            .expect_err("division by zero should fail");
        assert!(matches!(err, ExprError::DivisionByZero));

        let non_finite = runtime.compile("sqrt(neg)").expect("compile expression");
        let err = runtime
            .evaluate_compiled_with_resolver(&non_finite, |name| (name == "neg").then_some(-1.0))
            .expect_err("non-finite should fail");
        assert!(matches!(err, ExprError::NonFiniteResult));
    }

    #[test]
    fn evaluate_graph_propagates_parse_and_evaluation_failures() {
        let runtime = ExprRuntime::new();
        let parse_graph = BTreeMap::from([("a".to_string(), "1 + )".to_string())]);
        let parse_err = runtime
            .evaluate_graph(&parse_graph, &BTreeMap::new())
            .expect_err("invalid expression should fail");
        assert!(
            matches!(parse_err, ExprError::UnexpectedToken { token, position } if token == ")" && position == 4)
        );

        let eval_graph = BTreeMap::from([("a".to_string(), "1 / 0".to_string())]);
        let eval_err = runtime
            .evaluate_graph(&eval_graph, &BTreeMap::new())
            .expect_err("runtime evaluation should fail");
        assert!(matches!(eval_err, ExprError::DivisionByZero));
    }

    #[test]
    fn evaluate_supports_unary_plus_and_minus() {
        let runtime = ExprRuntime::new();
        let value = runtime
            .evaluate("+2 + -(1 + 2)", &BTreeMap::new())
            .expect("expression should evaluate");
        assert_eq!(value, -1.0);
    }

    #[test]
    fn programs_evaluate_like_the_expressions_they_come_from() {
        let variables = BTreeMap::from([("x".to_string(), 7.5), ("zero".to_string(), 0.0)]);
        let cases = [
            ("2 + 3 * 4", Ok(14.0)),
            ("20 - 6 - 4", Ok(10.0)),
            ("x - 2 / 8", Ok(7.25)),
            ("2 - x", Ok(-5.5)),
            ("(x + 1) * (x - 1)", Ok(55.25)),
            ("--x + +x", Ok(15.0)),
            ("-(2 + 1) * x", Ok(-22.5)),
            ("clamp(x, 10, 1 + 1)", Ok(7.5)),
            ("max(min(x, 3), 1 - 5) % 2", Ok(1.0)),
            ("x > 7 == 1", Ok(1.0)),
            ("1-(2-(3-(4-(5-(6-(7-(8-(9-x))))))))", Ok(-2.5)),
            ("x / (3 - 3)", Err(ExprError::DivisionByZero)),
            ("1 / 0 + missing", Err(ExprError::DivisionByZero)),
            ("missing + 1 / 0", Err(ExprError::UnknownVariable { name: "missing".into() })),
            ("nope(missing)", Err(ExprError::UnknownVariable { name: "missing".into() })),
            ("nope(1, 2)", Err(ExprError::UnknownFunction { name: "nope".into() })),
            ("1e999 * zero", Err(ExprError::NonFiniteResult)),
            ("ln(0)", Err(ExprError::NonFiniteResult)),
        ];
        for (expression, expected) in cases {
            let tree = ExprRuntime::new().compile(expression).expect("expression parses");
            let read = |name: &String| named_value(&variables, name);
            let parsed = Program::parse(expression, str::to_string).expect("program parses");

            assert_eq!(tree.evaluate(read), expected, "tree of `{expression}`");
            assert_eq!(parsed.evaluate(read), expected, "program of `{expression}`");
            assert_eq!(tree.program(str::to_string), parsed, "flattened `{expression}`");
        }
    }

    #[test]
    fn evaluate_reports_bang_without_equals_token_as_unexpected() {
        let runtime = ExprRuntime::new();
        let err = runtime.evaluate("1 + !", &BTreeMap::new()).expect_err("parse must fail");
        assert!(
            matches!(err, ExprError::UnexpectedToken { token, position } if token == "!" && position == 4)
        );
    }

    #[test]
    fn evaluate_reports_unknown_character_token() {
        let runtime = ExprRuntime::new();
        let err = runtime.evaluate("1 + @", &BTreeMap::new()).expect_err("parse must fail");
        assert!(
            matches!(err, ExprError::UnexpectedToken { token, position } if token == "@" && position == 4)
        );
    }
}
