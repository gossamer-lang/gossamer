//! The language inside `{{ }}`: pipelines of commands over fields, variables,
//! and literals, as Go's `text/template` spells them, and the built-in
//! functions Go's templates carry.

use std::fmt::Write as _;

use crate::text::{Error, FuncMap, MissingKey, Value};

/// Names Go's templates define for every template.
pub(crate) const BUILTINS: &[&str] = &[
    "and", "or", "not", "eq", "ne", "lt", "le", "gt", "ge", "index", "slice", "len", "print",
    "printf", "println", "html", "js", "urlquery", "safe",
];

/// A pipeline: optional variable declarations, then commands joined by `|`,
/// each command's result passed as the last argument of the next.
#[derive(Debug, Clone)]
pub(crate) struct Pipe {
    /// Variables the pipeline declares (`$x :=`) or assigns (`$x =`).
    pub(crate) decl: Vec<String>,
    /// Whether `decl` assigns existing variables rather than declaring.
    pub(crate) assign: bool,
    pub(crate) cmds: Vec<Cmd>,
    /// The value is written through unescaped (`safe`).
    pub(crate) raw: bool,
}

/// One command: a function call, or a single value.
#[derive(Debug, Clone)]
pub(crate) struct Cmd {
    pub(crate) args: Vec<Operand>,
}

#[derive(Debug, Clone)]
pub(crate) enum Operand {
    /// `.` itself.
    Dot,
    /// `.a.b`.
    Field(String),
    /// `$x.a.b`: a variable, then a field path below it.
    Var(String, String),
    Str(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    Nil,
    /// A function name.
    Func(String),
    /// `(pipeline).a.b`.
    Sub(Box<Pipe>, String),
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Field(String),
    Var(String, String),
    Str(String),
    Num(String),
    Ident(String),
    LParen,
    RParen,
    Pipe,
    Declare,
    Assign,
    Comma,
}

/// A token and whether whitespace came before it.
type Spaced = (Tok, bool);

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The field chain `.a.b` starting at `chars[at]`, which is a `.`.
fn field_chain(chars: &[char], mut at: usize) -> (String, usize) {
    let mut path = String::new();
    while at < chars.len() && chars[at] == '.' && at + 1 < chars.len() && is_ident(chars[at + 1]) {
        path.push('.');
        at += 1;
        while at < chars.len() && is_ident(chars[at]) {
            path.push(chars[at]);
            at += 1;
        }
    }
    (path, at)
}

/// The text of the `"`-quoted string whose body starts at `at`, with its
/// escapes read, and the index past its closing quote.
fn quoted(chars: &[char], mut at: usize) -> Result<(String, usize), Error> {
    let mut s = String::new();
    loop {
        let Some(&ch) = chars.get(at) else {
            return Err(Error::Parse("unterminated quoted string".into()));
        };
        at += 1;
        match ch {
            '"' => return Ok((s, at)),
            '\\' => {
                let Some(&esc) = chars.get(at) else {
                    return Err(Error::Parse("unterminated quoted string".into()));
                };
                at += 1;
                s.push(match esc {
                    'n' => '\n',
                    't' => '\t',
                    'r' => '\r',
                    '0' => '\0',
                    other => other,
                });
            }
            other => s.push(other),
        }
    }
}

/// Whether a number starts at `at`: a digit, or a sign before one.
fn starts_number(chars: &[char], at: usize) -> bool {
    let c = chars[at];
    c.is_ascii_digit()
        || ((c == '-' || c == '+') && chars.get(at + 1).is_some_and(char::is_ascii_digit))
}

/// The number or identifier starting at `at`, and the index past it.
fn word(chars: &[char], at: usize) -> (Tok, usize) {
    let mut end = at + 1;
    if starts_number(chars, at) {
        while end < chars.len()
            && (chars[end].is_ascii_alphanumeric() || chars[end] == '.' || chars[end] == '_')
        {
            end += 1;
        }
        return (Tok::Num(chars[at..end].iter().collect()), end);
    }
    while end < chars.len() && is_ident(chars[end]) {
        end += 1;
    }
    (Tok::Ident(chars[at..end].iter().collect()), end)
}

fn lex(src: &str) -> Result<Vec<Spaced>, Error> {
    let chars: Vec<char> = src.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    let mut space = true;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            space = true;
            i += 1;
            continue;
        }
        let tok = match c {
            '|' => {
                i += 1;
                Tok::Pipe
            }
            '(' => {
                i += 1;
                Tok::LParen
            }
            ')' => {
                i += 1;
                Tok::RParen
            }
            ',' => {
                i += 1;
                Tok::Comma
            }
            ':' if chars.get(i + 1) == Some(&'=') => {
                i += 2;
                Tok::Declare
            }
            '=' => {
                i += 1;
                Tok::Assign
            }
            '"' => {
                let (s, next) = quoted(&chars, i + 1)?;
                i = next;
                Tok::Str(s)
            }
            '`' => {
                let start = i + 1;
                let Some(len) = chars[start..].iter().position(|&ch| ch == '`') else {
                    return Err(Error::Parse("unterminated raw quoted string".into()));
                };
                i = start + len + 1;
                Tok::Str(chars[start..start + len].iter().collect())
            }
            '\'' => {
                let Some(&ch) = chars.get(i + 1) else {
                    return Err(Error::Parse("unterminated character constant".into()));
                };
                if chars.get(i + 2) != Some(&'\'') {
                    return Err(Error::Parse("unterminated character constant".into()));
                }
                i += 3;
                Tok::Num((ch as u32).to_string())
            }
            '$' => {
                let mut name = String::from("$");
                i += 1;
                while i < chars.len() && is_ident(chars[i]) {
                    name.push(chars[i]);
                    i += 1;
                }
                let (path, next) = field_chain(&chars, i);
                i = next;
                Tok::Var(name, path)
            }
            '.' => {
                let (path, next) = field_chain(&chars, i);
                if path.is_empty() {
                    i += 1;
                    Tok::Field(".".into())
                } else {
                    i = next;
                    Tok::Field(path)
                }
            }
            _ if starts_number(&chars, i) || is_ident(c) => {
                let (tok, next) = word(&chars, i);
                i = next;
                tok
            }
            other => return Err(Error::Parse(format!("unexpected {other:?} in action"))),
        };
        out.push((tok, space));
        space = false;
    }
    Ok(out)
}

fn number(text: &str) -> Result<Operand, Error> {
    let clean: String = text.chars().filter(|&c| c != '_').collect();
    let (neg, body) = match clean.strip_prefix('-') {
        Some(rest) => (true, rest.to_string()),
        None => (false, clean.trim_start_matches('+').to_string()),
    };
    let radix = |prefix: &str, base: u32| {
        body.strip_prefix(prefix)
            .and_then(|digits| i64::from_str_radix(digits, base).ok())
    };
    let int = radix("0x", 16)
        .or_else(|| radix("0X", 16))
        .or_else(|| radix("0o", 8))
        .or_else(|| radix("0b", 2))
        .or_else(|| body.parse::<i64>().ok());
    if let Some(n) = int {
        return Ok(Operand::Int(if neg { -n } else { n }));
    }
    match body.parse::<f64>() {
        Ok(f) => Ok(Operand::Float(if neg { -f } else { f })),
        Err(_) => Err(Error::Parse(format!("bad number syntax: {text:?}"))),
    }
}

struct Parser<'a> {
    toks: Vec<Spaced>,
    at: usize,
    known: &'a dyn Fn(&str) -> bool,
}

impl Parser<'_> {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.at).map(|(t, _)| t)
    }

    fn pipe(&mut self, nested: bool) -> Result<Pipe, Error> {
        let mut decl = Vec::new();
        let mut assign = false;
        // `$a, $b :=` or `$a :=` / `$a =` before the commands.
        let mut look = self.at;
        let mut names = Vec::new();
        while let Some((Tok::Var(name, path), _)) = self.toks.get(look) {
            if !path.is_empty() {
                break;
            }
            names.push(name.clone());
            look += 1;
            match self.toks.get(look).map(|(t, _)| t) {
                Some(Tok::Comma) => look += 1,
                Some(Tok::Declare | Tok::Assign) => break,
                _ => {
                    names.clear();
                    break;
                }
            }
        }
        if !names.is_empty()
            && let Some(tok @ (Tok::Declare | Tok::Assign)) = self.toks.get(look).map(|(t, _)| t)
        {
            assign = *tok == Tok::Assign;
            decl = names;
            self.at = look + 1;
        }
        let mut cmds = Vec::new();
        loop {
            let mut args = Vec::new();
            while let Some(tok) = self.peek() {
                if matches!(tok, Tok::Pipe | Tok::RParen) {
                    break;
                }
                args.push(self.operand()?);
            }
            if args.is_empty() {
                return Err(Error::Parse("missing value for command".into()));
            }
            cmds.push(Cmd { args });
            match self.peek() {
                Some(Tok::Pipe) => self.at += 1,
                Some(Tok::RParen) if nested => break,
                Some(Tok::RParen) => return Err(Error::Parse("unexpected \")\"".into())),
                _ => break,
            }
        }
        let raw = cmds
            .iter()
            .any(|cmd| matches!(cmd.args.first(), Some(Operand::Func(name)) if name == "safe"));
        Ok(Pipe {
            decl,
            assign,
            cmds,
            raw,
        })
    }

    fn operand(&mut self) -> Result<Operand, Error> {
        let (tok, _) = self.toks[self.at].clone();
        self.at += 1;
        Ok(match tok {
            Tok::Field(path) if path == "." => Operand::Dot,
            Tok::Field(path) => Operand::Field(path),
            Tok::Var(name, path) => Operand::Var(name, path),
            Tok::Str(s) => Operand::Str(s),
            Tok::Num(text) => number(&text)?,
            Tok::Ident(name) => match name.as_str() {
                "true" => Operand::Bool(true),
                "false" => Operand::Bool(false),
                "nil" => Operand::Nil,
                _ if (self.known)(&name) => Operand::Func(name),
                _ => return Err(Error::Parse(format!("function {name:?} not defined"))),
            },
            Tok::LParen => {
                let inner = self.pipe(true)?;
                if self.peek() != Some(&Tok::RParen) {
                    return Err(Error::Parse("unclosed left paren".into()));
                }
                self.at += 1;
                // A field chain written right after the `)` reads below it.
                let mut path = String::new();
                if let Some((Tok::Field(chain), false)) = self.toks.get(self.at)
                    && chain != "."
                {
                    path.clone_from(chain);
                    self.at += 1;
                }
                Operand::Sub(Box::new(inner), path)
            }
            other => return Err(Error::Parse(format!("unexpected {other:?} in operand"))),
        })
    }
}

/// Parses the pipeline `src`, naming a function `known` does not accept as
/// a parse error.
pub(crate) fn parse_pipe(src: &str, known: &dyn Fn(&str) -> bool) -> Result<Pipe, Error> {
    let toks = lex(src)?;
    if toks.is_empty() {
        return Err(Error::Parse("missing value for command".into()));
    }
    let mut parser = Parser { toks, at: 0, known };
    let pipe = parser.pipe(false)?;
    if parser.at != parser.toks.len() {
        return Err(Error::Parse(format!("unexpected tokens in {src:?}")));
    }
    Ok(pipe)
}

/// What a pipeline is evaluated against: the dot frames, the variables in
/// scope, and the functions.
pub(crate) struct Env<'a> {
    pub(crate) stack: &'a [Value],
    pub(crate) vars: &'a mut Vec<(String, Value)>,
    pub(crate) funcs: &'a FuncMap,
    pub(crate) defaults: &'a FuncMap,
    pub(crate) missing: MissingKey,
}

impl Env<'_> {
    /// Runs `pipe`, declaring or assigning its variables.
    pub(crate) fn run(&mut self, pipe: &Pipe) -> Result<Value, Error> {
        let mut last: Option<Value> = None;
        for cmd in &pipe.cmds {
            last = Some(self.command(cmd, last)?);
        }
        let value = last.unwrap_or(Value::Null);
        if pipe.decl.len() == 1 {
            self.bind(&pipe.decl[0], value.clone(), pipe.assign)?;
        }
        Ok(value)
    }

    /// Declares `name`, or assigns it when `assign` is set.
    pub(crate) fn bind(&mut self, name: &str, value: Value, assign: bool) -> Result<(), Error> {
        if assign {
            let Some(slot) = self.vars.iter_mut().rev().find(|(n, _)| n == name) else {
                return Err(Error::Parse(format!("undefined variable: {name}")));
            };
            slot.1 = value;
        } else {
            self.vars.push((name.to_string(), value));
        }
        Ok(())
    }

    fn var(&self, name: &str) -> Result<Value, Error> {
        self.vars
            .iter()
            .rev()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.clone())
            .ok_or_else(|| Error::Parse(format!("undefined variable: {name}")))
    }

    fn command(&mut self, cmd: &Cmd, last: Option<Value>) -> Result<Value, Error> {
        if let Some(Operand::Func(name)) = cmd.args.first() {
            return self.call(name, &cmd.args[1..], last);
        }
        if cmd.args.len() > 1 || last.is_some() {
            return Err(Error::Parse("can't give argument to non-function".into()));
        }
        self.operand(&cmd.args[0])
    }

    fn operand(&mut self, op: &Operand) -> Result<Value, Error> {
        Ok(match op {
            Operand::Dot => self.stack.last().cloned().unwrap_or(Value::Null),
            Operand::Field(path) => crate::text::resolve_field(self.stack, path, self.missing)?,
            Operand::Var(name, path) => below(&self.var(name)?, path, self.missing)?,
            Operand::Str(s) => Value::String(s.clone()),
            Operand::Int(n) => Value::Int(*n),
            Operand::Float(f) => Value::Float(*f),
            Operand::Bool(b) => Value::Bool(*b),
            Operand::Nil => Value::Null,
            Operand::Func(name) => self.call(name, &[], None)?,
            Operand::Sub(pipe, path) => {
                let mark = self.vars.len();
                let value = self.run(pipe)?;
                self.vars.truncate(mark);
                below(&value, path, self.missing)?
            }
        })
    }

    fn values(&mut self, args: &[Operand], last: Option<Value>) -> Result<Vec<Value>, Error> {
        let mut out = args
            .iter()
            .map(|a| self.operand(a))
            .collect::<Result<Vec<_>, _>>()?;
        out.extend(last);
        Ok(out)
    }

    fn call(&mut self, name: &str, args: &[Operand], last: Option<Value>) -> Result<Value, Error> {
        if let Some(f) = self.funcs.get(name) {
            let values = self.values(args, last)?;
            return f(&values);
        }
        match name {
            // `and` and `or` stop at the argument that decides them.
            "and" | "or" => {
                let want = name == "or";
                let count = args.len() + usize::from(last.is_some());
                if count == 0 {
                    return Err(Error::Parse(format!("wrong number of args for {name}")));
                }
                let mut value = Value::Null;
                for arg in args {
                    value = self.operand(arg)?;
                    if value.truthy() == want {
                        return Ok(value);
                    }
                }
                Ok(last.unwrap_or(value))
            }
            _ if BUILTINS.contains(&name) => {
                let values = self.values(args, last)?;
                builtin(name, &values)
            }
            _ => match self.defaults.get(name) {
                Some(f) => {
                    let values = self.values(args, last)?;
                    f(&values)
                }
                None => Err(Error::Parse(format!("function {name:?} not defined"))),
            },
        }
    }
}

/// `value` read at the field path `path` below it.
fn below(value: &Value, path: &str, missing: MissingKey) -> Result<Value, Error> {
    if path.is_empty() {
        return Ok(value.clone());
    }
    match (value.find(path), missing) {
        (Some(v), _) => Ok(v),
        (None, MissingKey::Error) => Err(Error::Missing(path.to_string())),
        (None, MissingKey::Empty) => Ok(Value::Null),
    }
}

fn arity(name: &str, args: &[Value], want: usize) -> Result<(), Error> {
    if args.len() == want {
        Ok(())
    } else {
        Err(Error::Parse(format!(
            "wrong number of args for {name}: want {want} got {}",
            args.len()
        )))
    }
}

fn builtin(name: &str, args: &[Value]) -> Result<Value, Error> {
    match name {
        "not" => {
            arity(name, args, 1)?;
            Ok(Value::Bool(!args[0].truthy()))
        }
        "eq" => {
            if args.len() < 2 {
                return Err(Error::Parse("missing argument for comparison".into()));
            }
            let mut found = false;
            for other in &args[1..] {
                found |= equal(&args[0], other)?;
            }
            Ok(Value::Bool(found))
        }
        "ne" => {
            arity(name, args, 2)?;
            Ok(Value::Bool(!equal(&args[0], &args[1])?))
        }
        "lt" | "le" | "gt" | "ge" => {
            arity(name, args, 2)?;
            let order = compare(&args[0], &args[1])?;
            Ok(Value::Bool(match name {
                "lt" => order.is_lt(),
                "le" => order.is_le(),
                "gt" => order.is_gt(),
                _ => order.is_ge(),
            }))
        }
        "index" => {
            let Some((first, keys)) = args.split_first() else {
                return Err(Error::Parse("wrong number of args for index".into()));
            };
            let mut cur = first.clone();
            for key in keys {
                cur = index(&cur, key)?;
            }
            Ok(cur)
        }
        "slice" => slice(args),
        "len" => {
            arity(name, args, 1)?;
            match &args[0] {
                Value::String(s) => Ok(Value::Int(s.len() as i64)),
                Value::Seq(items) => Ok(Value::Int(items.len() as i64)),
                Value::Map(map) => Ok(Value::Int(map.len() as i64)),
                other => Err(Error::Parse(format!("len of {}", kind(other)))),
            }
        }
        "print" => Ok(Value::String(sprint(args, false))),
        "println" => Ok(Value::String(sprint(args, true))),
        "printf" => {
            let Some((Value::String(format), rest)) = args.split_first() else {
                return Err(Error::Parse("printf needs a format string".into()));
            };
            Ok(Value::String(sprintf(format, rest)))
        }
        "html" => Ok(Value::String(escape_html(&sprint(args, false)))),
        "js" => Ok(Value::String(escape_js(&sprint(args, false)))),
        "urlquery" => Ok(Value::String(escape_query(&sprint(args, false)))),
        "safe" => Ok(args.last().cloned().unwrap_or(Value::Null)),
        _ => Err(Error::Parse(format!("function {name:?} not defined"))),
    }
}

fn kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "nil",
        Value::Bool(_) => "bool",
        Value::Int(_) => "int",
        Value::Float(_) => "float",
        Value::String(_) => "string",
        Value::Seq(_) => "slice",
        Value::Map(_) => "map",
    }
}

fn equal(a: &Value, b: &Value) -> Result<bool, Error> {
    Ok(match (a, b) {
        (Value::Int(x), Value::Float(y)) | (Value::Float(y), Value::Int(x)) => (*x as f64) == *y,
        (Value::Seq(_) | Value::Map(_), _) | (_, Value::Seq(_) | Value::Map(_)) => {
            return Err(Error::Parse(format!(
                "incompatible types for comparison: {} and {}",
                kind(a),
                kind(b)
            )));
        }
        (Value::Null, other) | (other, Value::Null) => matches!(other, Value::Null),
        _ if std::mem::discriminant(a) != std::mem::discriminant(b) => {
            return Err(Error::Parse(format!(
                "incompatible types for comparison: {} and {}",
                kind(a),
                kind(b)
            )));
        }
        _ => a == b,
    })
}

fn compare(a: &Value, b: &Value) -> Result<std::cmp::Ordering, Error> {
    let number = |v: &Value| match v {
        Value::Int(n) => Some(*n as f64),
        Value::Float(f) => Some(*f),
        _ => None,
    };
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => Ok(x.cmp(y)),
        (Value::String(x), Value::String(y)) => Ok(x.cmp(y)),
        _ => match (number(a), number(b)) {
            (Some(x), Some(y)) => x
                .partial_cmp(&y)
                .ok_or_else(|| Error::Parse("comparison of NaN".into())),
            _ => Err(Error::Parse(format!(
                "incompatible types for comparison: {} and {}",
                kind(a),
                kind(b)
            ))),
        },
    }
}

fn index(value: &Value, key: &Value) -> Result<Value, Error> {
    match (value, key) {
        (Value::Seq(items), Value::Int(i)) => usize::try_from(*i)
            .ok()
            .and_then(|i| items.get(i).cloned())
            .ok_or_else(|| Error::Parse(format!("index out of range: {i}"))),
        (Value::String(s), Value::Int(i)) => usize::try_from(*i)
            .ok()
            .and_then(|i| s.as_bytes().get(i).copied())
            .map(|b| Value::Int(i64::from(b)))
            .ok_or_else(|| Error::Parse(format!("index out of range: {i}"))),
        (Value::Map(map), key) => Ok(map.get(&key.to_text()).cloned().unwrap_or(Value::Null)),
        (Value::Null, _) => Err(Error::Parse("index of untyped nil".into())),
        (other, key) => Err(Error::Parse(format!(
            "can't index item of type {} with {}",
            kind(other),
            kind(key)
        ))),
    }
}

fn slice(args: &[Value]) -> Result<Value, Error> {
    let Some((first, bounds)) = args.split_first() else {
        return Err(Error::Parse("wrong number of args for slice".into()));
    };
    let len = match first {
        Value::Seq(items) => items.len(),
        Value::String(s) => s.len(),
        other => {
            return Err(Error::Parse(format!(
                "can't slice item of type {}",
                kind(other)
            )));
        }
    };
    let bound = |i: usize, default: usize| -> Result<usize, Error> {
        match bounds.get(i) {
            None => Ok(default),
            Some(Value::Int(n)) => usize::try_from(*n)
                .ok()
                .filter(|&n| n <= len)
                .ok_or_else(|| Error::Parse(format!("index out of range: {n}"))),
            Some(other) => Err(Error::Parse(format!(
                "cannot index slice with {}",
                kind(other)
            ))),
        }
    };
    if bounds.len() > 2 {
        return Err(Error::Parse("too many slice indexes".into()));
    }
    let (lo, hi) = (bound(0, 0)?, bound(1, len)?);
    if lo > hi {
        return Err(Error::Parse(format!("invalid slice index: {lo} > {hi}")));
    }
    match first {
        Value::Seq(items) => Ok(Value::Seq(items[lo..hi].to_vec())),
        Value::String(s) => s
            .get(lo..hi)
            .map(|t| Value::String(t.to_string()))
            .ok_or_else(|| Error::Parse("slice of a string inside a character".into())),
        _ => unreachable!("checked above"),
    }
}

/// `fmt.Sprint` / `fmt.Sprintln`: a space between operands where neither is
/// a string, or between every operand with a newline after them.
fn sprint(args: &[Value], line: bool) -> String {
    let mut out = String::new();
    for (i, arg) in args.iter().enumerate() {
        if i > 0
            && (line
                || !matches!(arg, Value::String(_)) && !matches!(args[i - 1], Value::String(_)))
        {
            out.push(' ');
        }
        out.push_str(&display(arg));
    }
    if line {
        out.push('\n');
    }
    out
}

/// A value as `%v` writes it.
pub(crate) fn display(value: &Value) -> String {
    match value {
        Value::Null => "<no value>".to_string(),
        Value::Seq(items) => {
            let parts: Vec<String> = items.iter().map(display).collect();
            format!("[{}]", parts.join(" "))
        }
        Value::Map(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{k}:{}", display(v)))
                .collect();
            format!("map[{}]", parts.join(" "))
        }
        other => other.to_text(),
    }
}

/// What the `+` and space flags put before a number that is not negative;
/// `+` wins when both are written.
#[derive(Default, PartialEq)]
enum SignFlag {
    #[default]
    None,
    Plus,
    Space,
}

/// How a value shorter than the width is padded: `-` pads on the right and
/// wins over `0`, which pads a number with zeros after its sign.
#[derive(Default, PartialEq)]
enum PadFlag {
    #[default]
    Spaces,
    Left,
    Zeros,
}

/// The flags, width, and precision written between a `%` and its verb.
#[derive(Default)]
struct VerbSpec {
    sign: SignFlag,
    pad: PadFlag,
    width: usize,
    precision: Option<usize>,
}

impl VerbSpec {
    /// Reads the flags, width, and precision `chars` starts with.
    fn read(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Self {
        let mut spec = Self::default();
        while let Some(&flag) = chars.peek() {
            match flag {
                '-' => spec.pad = PadFlag::Left,
                '0' if spec.pad != PadFlag::Left => spec.pad = PadFlag::Zeros,
                '0' => {}
                '+' => spec.sign = SignFlag::Plus,
                ' ' if spec.sign != SignFlag::Plus => spec.sign = SignFlag::Space,
                ' ' => {}
                _ => break,
            }
            chars.next();
        }
        spec.width = digits(chars).parse().unwrap_or(0);
        if chars.peek() == Some(&'.') {
            chars.next();
            spec.precision = Some(digits(chars).parse().unwrap_or(0));
        }
        spec
    }

    /// `text` with the sign the flags ask for when it is not negative.
    fn sign(&self, text: String, negative: bool) -> String {
        match self.sign {
            _ if negative => text,
            SignFlag::Plus => format!("+{text}"),
            SignFlag::Space => format!(" {text}"),
            SignFlag::None => text,
        }
    }

    /// Writes `body`, padded to the width as the flags say, to `out`.
    fn pad(&self, out: &mut String, body: &str, verb: char) {
        let len = body.chars().count();
        if len >= self.width {
            out.push_str(body);
        } else if self.pad == PadFlag::Left {
            out.push_str(body);
            out.extend(std::iter::repeat_n(' ', self.width - len));
        } else if self.pad == PadFlag::Zeros && !matches!(verb, 's' | 'v' | 'q' | 't' | 'c') {
            let (head, rest) = match body.strip_prefix(['-', '+', ' ']) {
                Some(rest) => (&body[..1], rest),
                None => ("", body),
            };
            out.push_str(head);
            out.extend(std::iter::repeat_n('0', self.width - len));
            out.push_str(rest);
        } else {
            out.extend(std::iter::repeat_n(' ', self.width - len));
            out.push_str(body);
        }
    }
}

/// The run of ASCII digits `chars` starts with.
fn digits(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> String {
    let mut out = String::new();
    while let Some(&d) = chars.peek().filter(|d| d.is_ascii_digit()) {
        out.push(d);
        chars.next();
    }
    out
}

/// `fmt.Sprintf` over the verbs a template uses: `%v %s %q %d %f %e %g %t
/// %x %X %o %b %c %%`, with the flags `- + 0` and space, a width, and a
/// precision.
fn sprintf(format: &str, args: &[Value]) -> String {
    let mut out = String::new();
    let mut chars = format.chars().peekable();
    let mut next = args.iter();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let spec = VerbSpec::read(&mut chars);
        let Some(verb) = chars.next() else {
            out.push_str("%!(NOVERB)");
            break;
        };
        if verb == '%' {
            out.push('%');
            continue;
        }
        let Some(arg) = next.next() else {
            let _ = write!(out, "%!{verb}(MISSING)");
            continue;
        };
        spec.pad(&mut out, &format_verb(verb, arg, &spec), verb);
    }
    for extra in next {
        let _ = write!(out, "%!(EXTRA {})", display(extra));
    }
    out
}

/// `arg` written by `verb`, before padding.
fn format_verb(verb: char, arg: &Value, spec: &VerbSpec) -> String {
    match verb {
        'v' | 's' => {
            let text = display(arg);
            match spec.precision {
                Some(p) if verb == 's' => text.chars().take(p).collect(),
                _ => text,
            }
        }
        'q' => format!("{:?}", display(arg)),
        't' => match arg {
            Value::Bool(b) => b.to_string(),
            other => format!("%!t({})", display(other)),
        },
        'd' => match arg {
            Value::Int(n) => spec.sign(n.to_string(), *n < 0),
            other => format!("%!d({})", display(other)),
        },
        'c' => match arg {
            Value::Int(n) => u32::try_from(*n)
                .ok()
                .and_then(char::from_u32)
                .map_or_else(|| format!("%!c({n})"), String::from),
            other => format!("%!c({})", display(other)),
        },
        'x' | 'X' | 'o' | 'b' => format_radix(verb, arg, spec),
        'f' | 'F' | 'e' | 'E' | 'g' | 'G' => format_float(verb, arg, spec),
        other => format!("%!{other}({})", display(arg)),
    }
}

/// An integer in hex, octal, or binary, or a string's bytes in hex.
fn format_radix(verb: char, arg: &Value, spec: &VerbSpec) -> String {
    match arg {
        Value::Int(n) => {
            let magnitude = n.unsigned_abs();
            let digits = match verb {
                'x' => format!("{magnitude:x}"),
                'X' => format!("{magnitude:X}"),
                'o' => format!("{magnitude:o}"),
                _ => format!("{magnitude:b}"),
            };
            spec.sign(if *n < 0 { format!("-{digits}") } else { digits }, *n < 0)
        }
        Value::String(s) if verb == 'x' || verb == 'X' => s
            .bytes()
            .map(|b| {
                if verb == 'x' {
                    format!("{b:02x}")
                } else {
                    format!("{b:02X}")
                }
            })
            .collect(),
        other => format!("%!{verb}({})", display(other)),
    }
}

/// A number as `%f`, `%e`, or `%g` writes it.
fn format_float(verb: char, arg: &Value, spec: &VerbSpec) -> String {
    let f = match arg {
        Value::Int(n) => *n as f64,
        Value::Float(f) => *f,
        _ => return format!("%!{verb}({})", display(arg)),
    };
    let text = match verb {
        'f' | 'F' => format!("{f:.*}", spec.precision.unwrap_or(6)),
        'e' | 'E' => {
            let text = go_exponent(&format!("{f:.*e}", spec.precision.unwrap_or(6)));
            if verb == 'E' {
                text.to_uppercase()
            } else {
                text
            }
        }
        _ => match spec.precision {
            Some(p) => format!("{:.*}", p.saturating_sub(1), f),
            None => format!("{f}"),
        },
    };
    spec.sign(text, f.is_sign_negative())
}

/// Rust's `1.5e0` written as Go writes it: `1.5e+00`.
fn go_exponent(text: &str) -> String {
    let Some((mantissa, exp)) = text.split_once('e') else {
        return text.to_string();
    };
    let (sign, digits) = match exp.strip_prefix('-') {
        Some(d) => ('-', d),
        None => ('+', exp),
    };
    format!("{mantissa}e{sign}{digits:0>2}")
}

/// Go's `html` template function.
fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&#34;"),
            '\'' => out.push_str("&#39;"),
            '\0' => out.push('\u{FFFD}'),
            c => out.push(c),
        }
    }
    out
}

/// Go's `js` template function.
fn escape_js(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '"' => out.push_str("\\\""),
            '<' => out.push_str("\\u003C"),
            '>' => out.push_str("\\u003E"),
            '&' => out.push_str("\\u0026"),
            '=' => out.push_str("\\u003D"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04X}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

/// Go's `urlquery` template function: query escaping, a space as `+`.
fn escape_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(b));
            }
            b' ' => out.push('+'),
            _ => {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

/// The entries `range` walks in `value`, as `(key, element)` pairs: a
/// sequence by position, a map by key in key order, and an integer `n` as
/// `0..n`. `None` for a value `range` cannot walk.
pub(crate) fn range_entries(value: &Value) -> Option<Vec<(Value, Value)>> {
    match value {
        Value::Seq(items) => Some(
            items
                .iter()
                .enumerate()
                .map(|(i, v)| (Value::Int(i as i64), v.clone()))
                .collect(),
        ),
        Value::Map(map) => Some(
            map.iter()
                .map(|(k, v)| (Value::String(k.clone()), v.clone()))
                .collect(),
        ),
        Value::Int(n) => Some(
            (0..*n.max(&0))
                .map(|i| (Value::Int(i), Value::Int(i)))
                .collect(),
        ),
        Value::Null => Some(Vec::new()),
        _ => None,
    }
}
