//! Plain-text templates in Go's `text/template` language.
//!
//! - `{{ .field }}`, `{{ .a.b }}` - a field of the dot; a field the
//!   innermost frame does not hold is read from the frames around it.
//! - `{{ $ }}`, `{{ $x := pipeline }}`, `{{ $x = pipeline }}`, `{{ $x.a }}`
//!   - variables, scoped to the `if`, `with`, or `range` that declares them.
//! - Pipelines: `{{ printf "%s!" .a | upper }}`, `{{ (index .m "k").x }}`.
//! - `{{ if }}`, `{{ else if }}`, `{{ else }}`, `{{ with }}`, `{{ range }}`
//!   (with `$v :=` / `$k, $v :=`), `{{ define }}`, `{{ template }}`, and
//!   `{{ block }}`, a `template` whose body is the default a `define` of the
//!   name replaces.
//! - Go's functions: `and or not eq ne lt le gt ge index slice len print
//!   printf println html js urlquery`, plus `upper lower trim default
//!   html_escape safe` and any a [`FuncMap`] adds. A function nothing
//!   defines is a parse error.
//! - `{{- .x -}}` strips the whitespace around an action; `{{/* .. */}}`
//!   is a comment.
//!
//! Nothing is escaped (use [`crate::html`] when emitting HTML).

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::action::{Env, Pipe};

use thiserror::Error;

/// Dynamic value passed into a template. Mirrors the JSON Value
/// shape so callers can plumb either source through unchanged.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// `null` / missing-key sentinel.
    Null,
    /// Boolean.
    Bool(bool),
    /// 64-bit signed integer.
    Int(i64),
    /// 64-bit floating-point.
    Float(f64),
    /// UTF-8 string.
    String(String),
    /// Ordered sequence.
    Seq(Vec<Value>),
    /// Ordered map keyed by name.
    Map(BTreeMap<String, Value>),
}

impl Value {
    /// Owned string form (used by `{{ .x }}` rendering).
    #[must_use]
    pub fn to_text(&self) -> String {
        match self {
            Value::Null => String::new(),
            Value::Bool(b) => b.to_string(),
            Value::Int(n) => n.to_string(),
            Value::Float(n) => format!("{n}"),
            Value::String(s) => s.clone(),
            Value::Seq(items) => {
                let mut out = String::new();
                for (i, v) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(' ');
                    }
                    out.push_str(&v.to_text());
                }
                out
            }
            // An object writes as Go's `%v` does: `map[key:value ...]`.
            Value::Map(_) => crate::action::display(self),
        }
    }

    /// `if` truthiness, mirroring Go's template semantics.
    #[must_use]
    pub fn truthy(&self) -> bool {
        match self {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::Int(n) => *n != 0,
            Value::Float(n) => *n != 0.0,
            Value::String(s) => !s.is_empty(),
            Value::Seq(items) => !items.is_empty(),
            Value::Map(m) => !m.is_empty(),
        }
    }

    /// Chases a `.a.b.c` lookup, `None` when a step names a key the value
    /// does not hold.
    #[must_use]
    pub fn find(&self, path: &str) -> Option<Value> {
        let mut cursor = self.clone();
        for segment in path.split('.').filter(|s| !s.is_empty()) {
            cursor = match cursor {
                Value::Map(m) => m.get(segment).cloned()?,
                _ => return None,
            };
        }
        Some(cursor)
    }

    /// Chases a `.a.b.c` lookup. Returns [`Value::Null`] for any
    /// missing intermediate.
    #[must_use]
    pub fn lookup(&self, path: &str) -> Value {
        let mut cursor = self.clone();
        for segment in path.split('.').filter(|s| !s.is_empty()) {
            cursor = match cursor {
                Value::Map(m) => m.get(segment).cloned().unwrap_or(Value::Null),
                _ => Value::Null,
            };
        }
        cursor
    }
}

/// Parsed template AST.
#[derive(Debug, Clone)]
pub struct Template {
    nodes: Vec<Node>,
    /// Bodies bound by `{{define "name"}}`, reachable from anywhere in
    /// the template through `{{template "name"}}`.
    defines: std::collections::HashMap<String, Vec<Node>>,
}

#[derive(Debug, Clone)]
enum Node {
    Text(String),
    Substitute(Pipe),
    If {
        cond: Pipe,
        then_body: Vec<Node>,
        else_body: Vec<Node>,
    },
    /// `{{range .xs}}..{{else}}..{{end}}` - renders the body once per
    /// element or map entry, the else branch when there are none.
    Range {
        pipe: Pipe,
        /// `$v` or `$k, $v` the loop declares for each entry.
        vars: Vec<String>,
        body: Vec<Node>,
        else_body: Vec<Node>,
    },
    /// `{{with .x}}..{{else}}..{{end}}` - renders the body with `.x` as
    /// the dot when it is truthy, the else branch otherwise.
    With {
        pipe: Pipe,
        then_body: Vec<Node>,
        else_body: Vec<Node>,
    },
    /// `{{template "name"}}` / `{{template "name" .arg}}` - renders a
    /// template `{{define}}` bound, with the argument as its dot.
    Invoke {
        name: String,
        arg: Option<Pipe>,
    },
}

/// A function a template pipeline calls by name.
pub type TemplateFn = Arc<dyn Fn(&[Value]) -> Result<Value, Error> + Send + Sync>;

/// Registry of named functions usable inside `{{ ... }}`
/// pipelines. Mirrors Go's `template.FuncMap`.
#[derive(Default)]
pub struct FuncMap {
    funcs: std::collections::HashMap<String, TemplateFn>,
}

impl FuncMap {
    /// Empty `FuncMap`.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a function under `name`.
    pub fn add(
        &mut self,
        name: impl Into<String>,
        f: impl Fn(&[Value]) -> Result<Value, Error> + Send + Sync + 'static,
    ) -> &mut Self {
        self.funcs.insert(name.into(), Arc::new(f));
        self
    }

    /// Looks up a function.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<TemplateFn> {
        self.funcs.get(name).cloned()
    }

    /// Default `FuncMap` with the common helpers
    /// (`upper`/`lower`/`trim`/`len`/`default`/`html_escape`).
    #[must_use]
    pub fn defaults() -> Self {
        let mut m = Self::new();
        m.add("upper", |args| match args.first() {
            Some(Value::String(s)) => Ok(Value::String(s.to_uppercase())),
            Some(v) => Ok(Value::String(v.to_text().to_uppercase())),
            None => Ok(Value::String(String::new())),
        });
        m.add("lower", |args| match args.first() {
            Some(Value::String(s)) => Ok(Value::String(s.to_lowercase())),
            Some(v) => Ok(Value::String(v.to_text().to_lowercase())),
            None => Ok(Value::String(String::new())),
        });
        m.add("trim", |args| match args.first() {
            Some(Value::String(s)) => Ok(Value::String(s.trim().to_string())),
            Some(v) => Ok(Value::String(v.to_text().trim().to_string())),
            None => Ok(Value::String(String::new())),
        });
        m.add("len", |args| match args.first() {
            Some(Value::String(s)) => Ok(Value::Int(s.chars().count() as i64)),
            Some(Value::Seq(items)) => Ok(Value::Int(items.len() as i64)),
            Some(Value::Map(map)) => Ok(Value::Int(map.len() as i64)),
            _ => Ok(Value::Int(0)),
        });
        m.add("default", |args| {
            // `{{ .x | default "fallback" }}` - return arg if .x
            // is falsy / missing, else .x.
            let value = args.first().cloned().unwrap_or(Value::Null);
            let fallback = args.get(1).cloned().unwrap_or(Value::Null);
            if value.truthy() {
                Ok(value)
            } else {
                Ok(fallback)
            }
        });
        m.add("html_escape", |args| {
            let s = args.first().map(Value::to_text).unwrap_or_default();
            let mut out = String::with_capacity(s.len());
            for ch in s.chars() {
                match ch {
                    '<' => out.push_str("&lt;"),
                    '>' => out.push_str("&gt;"),
                    '&' => out.push_str("&amp;"),
                    '"' => out.push_str("&quot;"),
                    '\'' => out.push_str("&#39;"),
                    c => out.push(c),
                }
            }
            Ok(Value::String(out))
        });
        m
    }
}

impl std::fmt::Debug for FuncMap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FuncMap")
            .field("names", &self.funcs.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// Errors raised by the parser / renderer.
#[derive(Debug, Clone, Error)]
pub enum Error {
    /// Source did not parse.
    #[error("template: {0}")]
    Parse(String),
    /// `{{ end }}` arrived without a matching opener (or vice versa).
    #[error("template: unbalanced action: {0}")]
    Unbalanced(String),
    /// A parse error at a place in the source, counted from 1.
    #[error("template:{line}:{column}: {message}")]
    At {
        /// The line of the action that failed.
        line: usize,
        /// The column, in characters, where that action opens.
        column: usize,
        /// What was wrong there.
        message: String,
    },
    /// A field or key the template names is not in the data, under
    /// [`MissingKey::Error`].
    #[error("template: {0}: the data has no such field or key")]
    Missing(String),
}

/// What a field or key the data does not hold renders as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MissingKey {
    /// An error naming the path, so a misspelt field is caught.
    Error,
    /// The empty value: nothing in text, false in a condition.
    #[default]
    Empty,
}

/// Parses a template source whose pipelines call only the built-in
/// functions ([`FuncMap::defaults`]); a pipeline naming any other function
/// is a parse error naming it, its line, and its column.
pub fn parse(source: &str) -> Result<Template, Error> {
    parse_with_funcs(source, &FuncMap::new())
}

/// [`parse`] for a template rendered with `funcs` as well as the built-in
/// functions.
pub fn parse_with_funcs(source: &str, funcs: &FuncMap) -> Result<Template, Error> {
    let defaults = FuncMap::defaults();
    let known = |name: &str| {
        funcs.get(name).is_some()
            || defaults.get(name).is_some()
            || crate::action::BUILTINS.contains(&name)
    };
    let tokens = tokenize(source);
    let mut iter = tokens.into_iter().peekable();
    let mut defines = std::collections::HashMap::new();
    let nodes = parse_block(&mut iter, false, &mut defines, &known)
        .map_err(|(at, e)| locate(source, at, e))?;
    if let Some(Token::Action { at, .. }) = iter.peek() {
        return Err(locate(
            source,
            *at,
            Error::Unbalanced("trailing tokens".into()),
        ));
    }
    Ok(Template { nodes, defines })
}

/// `error` placed at byte `at` of `source`, by line and character column.
fn locate(source: &str, at: usize, error: Error) -> Error {
    let before = &source[..at.min(source.len())];
    let line = before.matches('\n').count() + 1;
    let column = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
    let message = match error {
        Error::Parse(m) => m,
        Error::Unbalanced(m) => format!("unbalanced action: {m}"),
        other => other.to_string(),
    };
    Error::At {
        line,
        column,
        message,
    }
}

impl Template {
    /// Parses `source` directly, returning a [`Template`].
    pub fn from_source(source: &str) -> Result<Self, Error> {
        parse(source)
    }

    /// Renders the template against `data` with no `FuncMap`.
    pub fn render(&self, data: &Value) -> Result<String, Error> {
        let empty = FuncMap::new();
        self.render_with_funcs(data, &empty)
    }

    /// Renders the template against `data`, resolving pipeline
    /// function calls through `funcs`. Functions not in
    /// `funcs` fall through to the built-in set
    /// ([`FuncMap::defaults`]). Use [`FuncMap::defaults`] +
    /// [`FuncMap::add`] to extend with custom helpers.
    pub fn render_with_funcs(&self, data: &Value, funcs: &FuncMap) -> Result<String, Error> {
        self.render_with(data, funcs, None)
    }

    /// Renders with an optional [`ValueEscaper`] applied to every
    /// substituted value. The HTML engine renders this AST with one, so a
    /// value inside `if`, `range`, `with`, or `template` is escaped by the
    /// context it lands in.
    pub fn render_with(
        &self,
        data: &Value,
        funcs: &FuncMap,
        escaper: Option<ValueEscaper<'_>>,
    ) -> Result<String, Error> {
        self.render_with_missing(data, funcs, escaper, MissingKey::Empty)
    }

    /// [`Self::render_with`], with what a field the data does not hold
    /// renders as.
    pub fn render_with_missing(
        &self,
        data: &Value,
        funcs: &FuncMap,
        escaper: Option<ValueEscaper<'_>>,
        missing: MissingKey,
    ) -> Result<String, Error> {
        let defaults = FuncMap::defaults();
        let ctx = RenderCtx {
            funcs,
            defaults: &defaults,
            defines: &self.defines,
            escaper,
            missing,
        };
        let mut sink = Sink {
            out: String::with_capacity(64),
            literal: String::new(),
        };
        let mut vars = vec![("$".to_string(), data.clone())];
        render_nodes(
            &self.nodes,
            std::slice::from_ref(data),
            &mut vars,
            &ctx,
            &mut sink,
        )?;
        Ok(sink.out)
    }
}

/// Renders `source` against a data context given as JSON text: objects as
/// maps, arrays as sequences, numbers, strings, booleans, and `null`. No
/// escaping is applied, so this is for configuration, code, and mail text,
/// not HTML.
///
/// # Errors
/// JSON text that does not parse, or a template that does not.
pub fn render_json(source: &str, json_data: &str) -> Result<String, Error> {
    render(source, &json_to_value(json_data)?)
}

/// The template value the JSON `text` describes; empty text is `null`.
///
/// # Errors
/// The text is not JSON.
pub fn json_to_value(text: &str) -> Result<Value, Error> {
    if text.trim().is_empty() {
        return Ok(Value::Null);
    }
    let v: serde_json::Value =
        serde_json::from_str(text).map_err(|e| Error::Parse(format!("template data: {e}")))?;
    Ok(json_value(&v))
}

fn json_value(v: &serde_json::Value) -> Value {
    match v {
        serde_json::Value::Null => Value::Null,
        serde_json::Value::Bool(b) => Value::Bool(*b),
        serde_json::Value::Number(n) => n
            .as_i64()
            .map_or_else(|| Value::Float(n.as_f64().unwrap_or(0.0)), Value::Int),
        serde_json::Value::String(s) => Value::String(s.clone()),
        serde_json::Value::Array(items) => Value::Seq(items.iter().map(json_value).collect()),
        serde_json::Value::Object(map) => {
            let mut m = std::collections::BTreeMap::new();
            for (k, val) in map {
                m.insert(k.clone(), json_value(val));
            }
            Value::Map(m)
        }
    }
}

/// Convenience renderer with no custom funcs.
pub fn render(source: &str, data: &Value) -> Result<String, Error> {
    let tpl = parse(source)?;
    tpl.render(data)
}

/// Convenience renderer with a [`FuncMap`].
pub fn render_with_funcs(source: &str, data: &Value, funcs: &FuncMap) -> Result<String, Error> {
    let tpl = parse_with_funcs(source, funcs)?;
    tpl.render_with_funcs(data, funcs)
}

/// Writes the rendered template into `out`. Useful for streaming.
pub fn render_to(template: &Template, data: &Value, out: &mut String) -> Result<(), Error> {
    let empty = FuncMap::new();
    out.push_str(&template.render_with(data, &empty, None)?);
    Ok(())
}

#[derive(Debug, Clone)]
enum Token {
    Text(String),
    Action {
        body: String,
        trim_left: bool,
        trim_right: bool,
        /// Byte offset of the action's `{{`.
        at: usize,
    },
}

fn tokenize(source: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let bytes = source.as_bytes();
    let mut cursor = 0;
    let mut text_start = 0;
    while cursor < bytes.len() {
        if cursor + 1 < bytes.len() && bytes[cursor] == b'{' && bytes[cursor + 1] == b'{' {
            let action_start = cursor;
            if cursor > text_start {
                tokens.push(Token::Text(
                    String::from_utf8_lossy(&bytes[text_start..cursor]).into_owned(),
                ));
            }
            let mut body_start = cursor + 2;
            let mut trim_left = false;
            if body_start < bytes.len() && bytes[body_start] == b'-' {
                trim_left = true;
                body_start += 1;
                if body_start < bytes.len() && bytes[body_start].is_ascii_whitespace() {
                    body_start += 1;
                }
            }
            let mut end = body_start;
            while end + 1 < bytes.len() {
                if bytes[end] == b'}' && bytes[end + 1] == b'}' {
                    break;
                }
                if end + 2 < bytes.len()
                    && bytes[end] == b'-'
                    && bytes[end + 1] == b'}'
                    && bytes[end + 2] == b'}'
                {
                    break;
                }
                end += 1;
            }
            let mut trim_right = false;
            let mut body_end = end;
            if end + 2 < bytes.len()
                && bytes[end] == b'-'
                && bytes[end + 1] == b'}'
                && bytes[end + 2] == b'}'
            {
                trim_right = true;
                if body_end > body_start && bytes[body_end - 1].is_ascii_whitespace() {
                    body_end -= 1;
                }
                cursor = end + 3;
            } else if end + 1 < bytes.len() && bytes[end] == b'}' && bytes[end + 1] == b'}' {
                cursor = end + 2;
            } else {
                tokens.push(Token::Text(
                    String::from_utf8_lossy(&bytes[text_start..]).into_owned(),
                ));
                return tokens;
            }
            let body = String::from_utf8_lossy(&bytes[body_start..body_end])
                .trim()
                .to_string();
            tokens.push(Token::Action {
                body,
                trim_left,
                trim_right,
                at: action_start,
            });
            text_start = cursor;
        } else {
            cursor += 1;
        }
    }
    if text_start < bytes.len() {
        tokens.push(Token::Text(
            String::from_utf8_lossy(&bytes[text_start..]).into_owned(),
        ));
    }
    apply_trims(&mut tokens);
    tokens
}

fn apply_trims(tokens: &mut [Token]) {
    let mut i = 0;
    while i < tokens.len() {
        let (trim_left, trim_right) = if let Token::Action {
            trim_left,
            trim_right,
            ..
        } = &tokens[i]
        {
            (*trim_left, *trim_right)
        } else {
            (false, false)
        };
        if trim_left && i > 0 {
            if let Token::Text(t) = &mut tokens[i - 1] {
                while t.ends_with(|c: char| c.is_whitespace()) {
                    t.pop();
                }
            }
        }
        if trim_right && i + 1 < tokens.len() {
            if let Token::Text(t) = &mut tokens[i + 1] {
                let trimmed = t
                    .trim_start_matches(|c: char| c.is_whitespace())
                    .to_string();
                *t = trimmed;
            }
        }
        i += 1;
    }
}

fn parse_block<I>(
    tokens: &mut std::iter::Peekable<I>,
    inside_block: bool,
    defines: &mut std::collections::HashMap<String, Vec<Node>>,
    known: &dyn Fn(&str) -> bool,
) -> Result<Vec<Node>, (usize, Error)>
where
    I: Iterator<Item = Token>,
{
    let mut nodes = Vec::new();
    while let Some(tok) = tokens.peek() {
        match tok {
            Token::Text(_) => {
                if let Some(Token::Text(t)) = tokens.next() {
                    nodes.push(Node::Text(t));
                }
            }
            Token::Action { body, at, .. } => {
                let body = body.clone();
                let at = *at;
                let trimmed = body.trim();
                if trimmed == "end" || trimmed == "else" || trimmed.starts_with("else ") {
                    if !inside_block {
                        return Err((at, Error::Unbalanced(trimmed.to_string())));
                    }
                    return Ok(nodes);
                }
                tokens.next();
                if trimmed.starts_with("/*") && trimmed.ends_with("*/") {
                    continue;
                }
                if let Some(rest) = trimmed.strip_prefix("if ") {
                    nodes.push(parse_if(rest, at, tokens, defines, known)?);
                } else if let Some(rest) = trimmed.strip_prefix("range ") {
                    let mut pipe = pipe_at(rest, at, known)?;
                    if pipe.assign || pipe.decl.len() > 2 {
                        return Err((
                            at,
                            Error::Parse("range can only declare $v or $k, $v".into()),
                        ));
                    }
                    let vars = std::mem::take(&mut pipe.decl);
                    let body = parse_block(tokens, true, defines, known)?;
                    let else_body = parse_else(tokens, at, "range", defines, known)?;
                    nodes.push(Node::Range {
                        pipe,
                        vars,
                        body,
                        else_body,
                    });
                } else if let Some(rest) = trimmed.strip_prefix("with ") {
                    nodes.push(parse_with(rest, at, tokens, defines, known)?);
                } else if let Some(rest) = trimmed.strip_prefix("define ") {
                    let name = unquote(rest.trim());
                    let body = parse_block(tokens, true, defines, known)?;
                    expect_end(tokens, at, "define")?;
                    // A definition contributes no output where it is
                    // written; it is reachable by name from anywhere.
                    defines.insert(name, body);
                } else if let Some(rest) = trimmed.strip_prefix("template ") {
                    let (name, arg) = invocation(rest, at, known)?;
                    nodes.push(Node::Invoke { name, arg });
                } else if let Some(rest) = trimmed.strip_prefix("block ") {
                    // `block` is `define` plus `template` where it stands. Its
                    // body is a default: a `define` of the name, before or
                    // after it, replaces the body, as Go's does.
                    let (name, arg) = invocation(rest, at, known)?;
                    let body = parse_block(tokens, true, defines, known)?;
                    expect_end(tokens, at, "block")?;
                    defines.entry(name.clone()).or_insert(body);
                    nodes.push(Node::Invoke { name, arg });
                } else {
                    nodes.push(Node::Substitute(pipe_at(trimmed, at, known)?));
                }
            }
        }
    }
    Ok(nodes)
}

/// The quoted name and the optional pipeline of a `template` or `block`
/// action at byte `at`.
fn invocation(
    rest: &str,
    at: usize,
    known: &dyn Fn(&str) -> bool,
) -> Result<(String, Option<Pipe>), (usize, Error)> {
    let rest = rest.trim();
    let Some((name, arg)) = rest.strip_prefix('"').and_then(|r| r.split_once('"')) else {
        return Err((at, Error::Parse("template name must be quoted".into())));
    };
    let arg = arg.trim();
    let arg = if arg.is_empty() {
        None
    } else {
        Some(pipe_at(arg, at, known)?)
    };
    Ok((name.to_string(), arg))
}

/// The pipeline `text` of the action at byte `at`.
fn pipe_at(text: &str, at: usize, known: &dyn Fn(&str) -> bool) -> Result<Pipe, (usize, Error)> {
    crate::action::parse_pipe(text, known).map_err(|e| (at, e))
}

/// Consumes the `{{end}}` closing a `what` opened at byte `at`.
fn expect_end<I>(
    tokens: &mut std::iter::Peekable<I>,
    at: usize,
    what: &str,
) -> Result<(), (usize, Error)>
where
    I: Iterator<Item = Token>,
{
    match tokens.next() {
        Some(Token::Action { body, .. }) if body.trim() == "end" => Ok(()),
        _ => Err((at, Error::Unbalanced(format!("expected end after {what}")))),
    }
}

/// The `{{else}}` branch after a body, through its `{{end}}`.
fn parse_else<I>(
    tokens: &mut std::iter::Peekable<I>,
    at: usize,
    what: &str,
    defines: &mut std::collections::HashMap<String, Vec<Node>>,
    known: &dyn Fn(&str) -> bool,
) -> Result<Vec<Node>, (usize, Error)>
where
    I: Iterator<Item = Token>,
{
    let mut else_body = Vec::new();
    if let Some(Token::Action { body, .. }) = tokens.peek()
        && body.trim() == "else"
    {
        tokens.next();
        else_body = parse_block(tokens, true, defines, known)?;
    }
    expect_end(tokens, at, what)?;
    Ok(else_body)
}

/// `{{if cond}}`, its branches, and the `{{end}}` it shares with any
/// `{{else if}}` after it.
fn parse_if<I>(
    cond: &str,
    at: usize,
    tokens: &mut std::iter::Peekable<I>,
    defines: &mut std::collections::HashMap<String, Vec<Node>>,
    known: &dyn Fn(&str) -> bool,
) -> Result<Node, (usize, Error)>
where
    I: Iterator<Item = Token>,
{
    let cond = pipe_at(cond, at, known)?;
    let then_body = parse_block(tokens, true, defines, known)?;
    let else_body = match tokens.peek() {
        Some(Token::Action {
            body, at: else_at, ..
        }) if body.trim().starts_with("else if ") => {
            let (rest, else_at) = (body.trim()["else if ".len()..].to_string(), *else_at);
            tokens.next();
            vec![parse_if(&rest, else_at, tokens, defines, known)?]
        }
        _ => parse_else(tokens, at, "if", defines, known)?,
    };
    Ok(Node::If {
        cond,
        then_body,
        else_body,
    })
}

/// `{{with pipeline}}`, its branches, and the `{{end}}` it shares with any
/// `{{else with}}` after it.
fn parse_with<I>(
    text: &str,
    at: usize,
    tokens: &mut std::iter::Peekable<I>,
    defines: &mut std::collections::HashMap<String, Vec<Node>>,
    known: &dyn Fn(&str) -> bool,
) -> Result<Node, (usize, Error)>
where
    I: Iterator<Item = Token>,
{
    let pipe = pipe_at(text, at, known)?;
    let then_body = parse_block(tokens, true, defines, known)?;
    let else_body = match tokens.peek() {
        Some(Token::Action {
            body, at: else_at, ..
        }) if body.trim().starts_with("else with ") => {
            let (rest, else_at) = (body.trim()["else with ".len()..].to_string(), *else_at);
            tokens.next();
            vec![parse_with(&rest, else_at, tokens, defines, known)?]
        }
        _ => parse_else(tokens, at, "with", defines, known)?,
    };
    Ok(Node::With {
        pipe,
        then_body,
        else_body,
    })
}

/// Strips one layer of matching double quotes, for a `{{define "x"}}` or
/// `{{template "x"}}` name.
fn unquote(text: &str) -> String {
    text.strip_prefix('"')
        .and_then(|t| t.strip_suffix('"'))
        .unwrap_or(text)
        .to_string()
}

/// The field path `path` (`.a.b`) of the dot. The innermost frame that
/// holds the path answers; a `null` there lets an outer frame's value
/// through, as an empty field does.
pub(crate) fn resolve_field(
    stack: &[Value],
    path: &str,
    missing: MissingKey,
) -> Result<Value, Error> {
    let rest = path.trim_start_matches('.');
    let mut held = false;
    for frame in stack.iter().rev() {
        match frame.find(rest) {
            Some(Value::Null) => held = true,
            Some(value) => return Ok(value),
            None => {}
        }
    }
    match (held, missing) {
        (false, MissingKey::Error) => Err(Error::Missing(path.to_string())),
        _ => Ok(Value::Null),
    }
}

/// Transforms one substituted value before it is written out.
///
/// The first argument is the literal template text emitted so far, which
/// is what decides the context the value lands in - HTML text, an
/// attribute, a URL, a script. Literal text only: an already-escaped
/// value cannot change the context of the one after it, and including it
/// would let data steer the classifier.
///
/// The third argument is whether the substitution asked to be written
/// through unescaped (`{{ safe .x }}`).
///
/// The HTML engine supplies one so `if`, `range`, `with`, and `template`
/// all escape by context; the text engine supplies none and writes the
/// value through.
pub type ValueEscaper<'a> = &'a dyn Fn(&str, &str, bool) -> String;

/// Everything a render pass carries that does not change as it descends.
struct RenderCtx<'a> {
    funcs: &'a FuncMap,
    defaults: &'a FuncMap,
    defines: &'a std::collections::HashMap<String, Vec<Node>>,
    escaper: Option<ValueEscaper<'a>>,
    missing: MissingKey,
}

/// Output being assembled, plus the literal text an escaper classifies by.
struct Sink {
    out: String,
    literal: String,
}

fn render_nodes(
    nodes: &[Node],
    stack: &[Value],
    vars: &mut Vec<(String, Value)>,
    ctx: &RenderCtx<'_>,
    sink: &mut Sink,
) -> Result<(), Error> {
    for node in nodes {
        match node {
            Node::Text(t) => {
                sink.out.push_str(t);
                sink.literal.push_str(t);
            }
            Node::Substitute(pipe) => {
                let value = run(pipe, stack, vars, ctx)?;
                // A declaration or assignment writes nothing.
                if !pipe.decl.is_empty() {
                    continue;
                }
                let text = value.to_text();
                match ctx.escaper {
                    Some(escape) => sink.out.push_str(&escape(&sink.literal, &text, pipe.raw)),
                    None => sink.out.push_str(&text),
                }
            }
            Node::If {
                cond,
                then_body,
                else_body,
            } => {
                let mark = vars.len();
                let value = run(cond, stack, vars, ctx)?;
                let body = if value.truthy() { then_body } else { else_body };
                let rendered = render_nodes(body, stack, vars, ctx, sink);
                vars.truncate(mark);
                rendered?;
            }
            Node::With {
                pipe,
                then_body,
                else_body,
            } => {
                let mark = vars.len();
                let value = run(pipe, stack, vars, ctx)?;
                let rendered = if value.truthy() {
                    let mut child_stack: Vec<Value> = stack.to_vec();
                    child_stack.push(value);
                    render_nodes(then_body, &child_stack, vars, ctx, sink)
                } else {
                    render_nodes(else_body, stack, vars, ctx, sink)
                };
                vars.truncate(mark);
                rendered?;
            }
            Node::Invoke { name, arg } => {
                render_invoke(name, arg.as_ref(), stack, vars, ctx, sink)?;
            }
            Node::Range {
                pipe,
                vars: names,
                body,
                else_body,
            } => {
                let mark = vars.len();
                let value = run(pipe, stack, vars, ctx)?;
                let Some(entries) = crate::action::range_entries(&value) else {
                    vars.truncate(mark);
                    return Err(Error::Parse(format!(
                        "range can't iterate over {}",
                        value.to_text()
                    )));
                };
                let rendered = if entries.is_empty() {
                    render_nodes(else_body, stack, vars, ctx, sink)
                } else {
                    let mut result = Ok(());
                    for (key, item) in entries {
                        vars.truncate(mark);
                        match names.as_slice() {
                            [v] => vars.push((v.clone(), item.clone())),
                            [k, v] => {
                                vars.push((k.clone(), key));
                                vars.push((v.clone(), item.clone()));
                            }
                            _ => {}
                        }
                        let mut child_stack: Vec<Value> = stack.to_vec();
                        child_stack.push(item);
                        result = render_nodes(body, &child_stack, vars, ctx, sink);
                        if result.is_err() {
                            break;
                        }
                    }
                    result
                };
                vars.truncate(mark);
                rendered?;
            }
        }
    }
    Ok(())
}

/// `{{ template "name" pipe }}`: the define `name` rendered with the pipe's
/// value as both `.` and `$`, or with the current dot when there is no pipe.
fn render_invoke(
    name: &str,
    arg: Option<&Pipe>,
    stack: &[Value],
    vars: &mut Vec<(String, Value)>,
    ctx: &RenderCtx<'_>,
    sink: &mut Sink,
) -> Result<(), Error> {
    let Some(body) = ctx.defines.get(name) else {
        return Err(Error::Parse(format!("template {name:?} is not defined")));
    };
    let Some(pipe) = arg else {
        let dot = stack.last().cloned().unwrap_or(Value::Null);
        let mut own = vec![("$".to_string(), dot)];
        return render_nodes(body, stack, &mut own, ctx, sink);
    };
    let value = run(pipe, stack, vars, ctx)?;
    let mut own = vec![("$".to_string(), value.clone())];
    let mut child_stack: Vec<Value> = stack.to_vec();
    child_stack.push(value);
    render_nodes(body, &child_stack, &mut own, ctx, sink)
}

/// Evaluates `pipe` against the dot frames `stack` and the variables `vars`.
fn run(
    pipe: &Pipe,
    stack: &[Value],
    vars: &mut Vec<(String, Value)>,
    ctx: &RenderCtx<'_>,
) -> Result<Value, Error> {
    Env {
        stack,
        vars,
        funcs: ctx.funcs,
        defaults: ctx.defaults,
        missing: ctx.missing,
    }
    .run(pipe)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(entries: &[(&str, Value)]) -> Value {
        let mut m = BTreeMap::new();
        for (k, v) in entries {
            m.insert((*k).to_string(), v.clone());
        }
        Value::Map(m)
    }

    #[test]
    fn renders_plain_text() {
        let out = render("hello world", &Value::Null).unwrap();
        assert_eq!(out, "hello world");
    }

    #[test]
    fn an_object_renders_as_go_writes_it() {
        let post = map(&[("title", Value::String("b".into())), ("n", Value::Int(2))]);
        let data = map(&[("posts", Value::Seq(vec![post.clone()])), ("post", post)]);
        assert_eq!(render("{{ .post }}", &data).unwrap(), "map[n:2 title:b]");
        assert_eq!(
            render("{{ index .posts 0 }}", &data).unwrap(),
            "map[n:2 title:b]"
        );
    }

    #[test]
    fn substitutes_field() {
        let data = map(&[("name", Value::String("gossamer".into()))]);
        let out = render("hello {{ .name }}", &data).unwrap();
        assert_eq!(out, "hello gossamer");
    }

    #[test]
    fn handles_if_else() {
        let yes = map(&[("ok", Value::Bool(true))]);
        let no = map(&[("ok", Value::Bool(false))]);
        let tpl = "{{ if .ok }}YES{{ else }}NO{{ end }}";
        assert_eq!(render(tpl, &yes).unwrap(), "YES");
        assert_eq!(render(tpl, &no).unwrap(), "NO");
    }

    #[test]
    fn handles_range_over_seq() {
        let data = map(&[(
            "items",
            Value::Seq(vec![
                Value::String("a".into()),
                Value::String("b".into()),
                Value::String("c".into()),
            ]),
        )]);
        let tpl = "{{ range .items }}[{{ . }}]{{ end }}";
        assert_eq!(render(tpl, &data).unwrap(), "[a][b][c]");
    }

    #[test]
    fn range_else_renders_when_there_is_nothing_to_walk() {
        let tpl = "{{ range .items }}[{{ . }}]{{ else }}none{{ end }}";
        let some = map(&[("items", Value::Seq(vec![Value::Int(1), Value::Int(2)]))]);
        let empty = map(&[("items", Value::Seq(Vec::new()))]);
        let no_entries = map(&[("items", map(&[]))]);
        assert_eq!(render(tpl, &some).unwrap(), "[1][2]");
        assert_eq!(render(tpl, &empty).unwrap(), "none");
        assert_eq!(render(tpl, &no_entries).unwrap(), "none");
    }

    #[test]
    fn whitespace_trim_works() {
        let data = map(&[("x", Value::Int(42))]);
        let tpl = "before  {{- .x -}}  after";
        assert_eq!(render(tpl, &data).unwrap(), "before42after");
    }

    #[test]
    fn comments_are_dropped() {
        let out = render("a{{/* comment */}}b", &Value::Null).unwrap();
        assert_eq!(out, "ab");
    }

    #[test]
    fn nested_lookup() {
        let inner = map(&[("name", Value::String("nested".into()))]);
        let outer = map(&[("user", inner)]);
        let out = render("hi {{ .user.name }}", &outer).unwrap();
        assert_eq!(out, "hi nested");
    }

    // --- P1 template parity: FuncMap + pipelines ----------------

    #[test]
    fn pipeline_uppercase_works() {
        let data = map(&[("name", Value::String("ada".into()))]);
        let out = render("hi {{ .name | upper }}", &data).unwrap();
        assert_eq!(out, "hi ADA");
    }

    #[test]
    fn pipeline_chained_functions() {
        let data = map(&[("name", Value::String("  Ada  ".into()))]);
        let out = render("[{{ .name | trim | lower }}]", &data).unwrap();
        assert_eq!(out, "[ada]");
    }

    #[test]
    fn pipeline_default_falls_back_when_empty() {
        let data = map(&[("name", Value::String(String::new()))]);
        let out = render("hi {{ .name | default \"anon\" }}", &data).unwrap();
        // Note: default's second arg "anon" is a literal string.
        assert_eq!(out, "hi anon");
    }

    #[test]
    fn pipeline_len_counts_seq() {
        let data = map(&[(
            "items",
            Value::Seq(vec![Value::Int(1), Value::Int(2), Value::Int(3)]),
        )]);
        let out = render("{{ .items | len }}", &data).unwrap();
        assert_eq!(out, "3");
    }

    #[test]
    fn pipeline_html_escape_protects_metachars() {
        let data = map(&[("body", Value::String("<b>hi</b>".into()))]);
        let out = render("{{ .body | html_escape }}", &data).unwrap();
        assert_eq!(out, "&lt;b&gt;hi&lt;/b&gt;");
    }

    #[test]
    fn custom_func_via_funcmap() {
        let mut fm = FuncMap::new();
        fm.add("exclaim", |args| {
            let s = args.first().map(Value::to_text).unwrap_or_default();
            Ok(Value::String(format!("{s}!")))
        });
        let tpl = parse_with_funcs("{{ .name | exclaim }}", &fm).unwrap();
        let data = map(&[("name", Value::String("hi".into()))]);
        let out = tpl.render_with_funcs(&data, &fm).unwrap();
        assert_eq!(out, "hi!");
    }

    #[test]
    fn an_unknown_function_is_a_parse_error_naming_it_and_its_place() {
        let err = parse("<h1>\n  {{ .x | not_a_real_func }}</h1>").unwrap_err();
        assert_eq!(
            err.to_string(),
            Error::At {
                line: 2,
                column: 3,
                message: "function \"not_a_real_func\" not defined".to_string(),
            }
            .to_string()
        );
        for nested in [
            "{{if .ok}}{{ .x | nope }}{{end}}",
            "{{range .xs}}{{ . | nope }}{{end}}",
            "{{with .x}}{{else}}{{ .y | nope }}{{end}}",
            "{{define \"t\"}}{{ .x | nope }}{{end}}",
        ] {
            assert!(parse(nested).is_err(), "{nested}");
        }
        assert!(parse("{{ .x | upper | trim }}").is_ok());
    }

    #[test]
    fn pipeline_passes_through_when_no_stages() {
        // Just a substitution - no pipeline functions.
        let data = map(&[("x", Value::String("plain".into()))]);
        let out = render("{{ .x }}", &data).unwrap();
        assert_eq!(out, "plain");
    }

    #[test]
    fn render_with_funcs_helper_works() {
        let mut fm = FuncMap::new();
        fm.add("double", |args| match args.first() {
            Some(Value::Int(n)) => Ok(Value::Int(n * 2)),
            _ => Ok(Value::Null),
        });
        let data = map(&[("n", Value::Int(21))]);
        let out = render_with_funcs("{{ .n | double }}", &data, &fm).unwrap();
        assert_eq!(out, "42");
    }

    fn data() -> Value {
        json_to_value(
            r#"{"a": "x", "on": false, "n": 3, "items": [{"n": 1}, {"n": 2}],
                "root": "R", "m": {"k": "v", "j": "w"}, "f": 1.5}"#,
        )
        .expect("json")
    }

    fn go(src: &str) -> String {
        parse(src)
            .and_then(|t| t.render(&data()))
            .unwrap_or_else(|e| format!("error: {e}"))
    }

    #[test]
    fn a_block_renders_its_body_until_a_define_replaces_it() {
        assert_eq!(go(r#"<{{block "t" .}}[{{.a}}]{{end}}>"#), "<[x]>");
        assert_eq!(
            go(r#"<{{block "t" .}}[{{.a}}]{{end}}>{{define "t"}}({{.a}}){{end}}"#),
            "<(x)>"
        );
        assert_eq!(
            go(r#"{{define "t"}}({{.a}}){{end}}<{{block "t" .}}[{{.a}}]{{end}}>"#),
            "<(x)>"
        );
        assert_eq!(
            go(r#"{{block "t" .}}[{{.a}}]{{end}} {{template "t" .}}"#),
            "[x] [x]"
        );
        assert!(go("{{block t .}}x{{end}}").starts_with("error"));
        assert!(go(r#"{{block "t" .}}x"#).starts_with("error"));
    }

    #[test]
    fn comparison_and_logic_functions_follow_go() {
        assert_eq!(go(r#"{{if eq .a "x"}}EQ{{end}}"#), "EQ");
        assert_eq!(go(r#"{{eq .a "y" "x"}}"#), "true");
        assert_eq!(
            go("{{ne .n 3}} {{lt .n 4}} {{le .n 3}} {{gt .f 1}} {{ge .n 9}}"),
            "false true true true false"
        );
        assert_eq!(
            go("{{not .on}} {{and .a .root}} {{or .on .a}} {{and .on .a}}"),
            "true R x false"
        );
        assert_eq!(go("{{if and .a (not .on)}}both{{end}}"), "both");
    }

    #[test]
    fn index_slice_len_and_printf_follow_go() {
        assert_eq!(go(r#"{{index .m "k"}} {{index .items 1 | len}}"#), "v 1");
        assert_eq!(
            go(r#"{{(index .items 0).n}} {{slice "hello" 1 3}} {{len .items}}"#),
            "1 el 2"
        );
        assert_eq!(
            go(r#"{{printf "%s!" .a}} {{printf "%03d|%-4s|%.2f|%x|%q" .n .a .f 255 .a}}"#),
            "x! 003|x   |1.50|ff|\"x\""
        );
        assert_eq!(
            go(r#"{{print .n "a" 2}} {{.a | printf "<%s>"}}"#),
            "3a2 <x>"
        );
        assert_eq!(
            go(r#"{{html "<a&b>"}} {{urlquery "a b&c"}} {{js "it's"}}"#),
            "&lt;a&amp;b&gt; a+b%26c it\\'s"
        );
    }

    #[test]
    fn variables_are_scoped_and_dollar_is_the_data() {
        assert_eq!(go("{{range .items}}{{$.root}}{{.n}}{{end}}"), "R1R2");
        assert_eq!(go("{{$x := .a}}{{$x}}{{$x = .root}}{{$x}}"), "xR");
        assert_eq!(
            go("{{range $i, $v := .items}}{{$i}}{{$v.n}},{{end}}"),
            "01,12,"
        );
        assert_eq!(go("{{range $v := .items}}{{$v.n}}{{end}}"), "12");
        assert_eq!(
            go("{{range $k, $v := .m}}{{$k}}={{$v}};{{end}}"),
            "j=w;k=v;"
        );
        assert_eq!(go("{{range .m}}{{.}}{{end}}"), "wv");
        assert_eq!(go("{{range 3}}{{.}}{{end}}"), "012");
        assert_eq!(go("{{with $y := .a}}{{$y}}{{end}}"), "x");
        assert!(go("{{if .a}}{{$z := 1}}{{end}}{{$z}}").starts_with("error"));
    }

    #[test]
    fn else_if_and_else_with_chain() {
        let src = "{{if eq .n 1}}one{{else if eq .n 3}}three{{else}}other{{end}}";
        assert_eq!(go(src), "three");
        assert_eq!(go("{{with .missing}}a{{else with .a}}{{.}}{{end}}"), "x");
    }

    #[test]
    fn an_unknown_function_or_a_bad_pipeline_is_an_error() {
        assert!(go("{{nosuchfunc .a}}").contains("nosuchfunc"));
        assert!(go("{{.a .root}}").starts_with("error"));
        assert!(go("{{lt .a 1}}").starts_with("error"));
    }
}
