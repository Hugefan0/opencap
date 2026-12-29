//! Level 1 shaping: text templates with `{{ }}` holes (RFC 0006 §5.3).
//!
//! ```text
//! {"site":"{{channel}}","ts":"{{at | iso}}",
//!  "data":{ {{#each samples}}"{{tag | slug}}":{{value | round 2 | json}}{{#unless @last}},{{/unless}}{{/each}} }}
//! ```
//!
//! A restricted in-house renderer (D-216): no I/O, no user-defined helpers, no recursion, no environment
//! (`{{env.X}}` does not exist, secrets stay out of payloads), a nesting limit and an output size limit. A template is
//! compiled once, at load (a syntax error names the line and column); rendering takes the frame as JSON.
//!
//! Holes are escaped for the content type (`json`: string contents are JSON-escaped, so a tag name with a quote
//! cannot break the document; `csv`: a field with a comma, quote or line break is quoted; `text`: as is). The `json`
//! filter writes a JSON literal and is never escaped again.
//!
//! Scopes: the frame (`at`, `now`, `trigger`, `stream.id`, `resync`, `samples`, `changed`, `count`) and, outside a
//! loop, the fields of the **first sample** (`channel`, `device`, `tag`, `value`, `quality`, `ts`, `unit`, `prev`...;
//! `device.name` and `tag.name` are the same text as `device` and `tag`), so a per-tag frame needs no loop. Inside `{{#each samples}}` the sample is the scope. `{{#each}}`
//! also works on any other array (`changed`; `this` is the item) and has `@index`, `@first`, `@last`.

use std::borrow::Cow;
use std::fmt;

use opentag_core::config::streams::ContentType;
use opentag_core::pyfmt::py_truthy;
use opentag_core::text::csv_field;
use opentag_core::time::{Digits, Timestamp, Zone};
use serde_json::{json, Map, Value as Json};

use crate::units;

const MAX_DEPTH: usize = 16;
/// Default output limit of one render (RFC 0006 §9.2 `output_max_bytes`).
pub const DEFAULT_OUTPUT_MAX: usize = 1 << 20;

/// A syntax error, with where it is (1-based).
#[derive(Debug, Clone, PartialEq)]
pub struct TemplateError {
    pub line: usize,
    pub col: usize,
    pub message: String,
}

impl fmt::Display for TemplateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}, column {}: {}", self.line, self.col, self.message)
    }
}

/// A failure while rendering (a filter given the wrong kind of value, the output limit); the frame is dropped.
#[derive(Debug, Clone, PartialEq)]
pub struct RenderError {
    pub line: usize,
    pub col: usize,
    pub message: String,
}

impl fmt::Display for RenderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}, column {}: {}", self.line, self.col, self.message)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rendered {
    pub text: String,
    /// `precision_loss`: a 64-bit integer above 2^53 went through a numeric filter (RFC 0006 §15 Q3).
    pub warnings: Vec<String>,
}

// ----------------------------------------------------------------------------------------------------- AST

#[derive(Debug, Clone, PartialEq)]
enum Operand {
    /// A dotted path, `@index` and friends included.
    Path(Vec<String>),
    Lit(Json),
}

#[derive(Debug, Clone, PartialEq)]
enum Filter {
    Round(u32),
    Json,
    Iso,
    EpochMs,
    Local(Zone),
    Date(String),
    Slug,
    /// A name as the MQTT output writes it in its topics (`config::slug`), so that a stream can use the same ones.
    TopicLevel,
    Upper,
    Lower,
    Default(Json),
    Rename(Map<String, Json>),
    Unit(String, String),
    Scale(f64, f64),
}

#[derive(Debug, Clone, PartialEq)]
struct Expr {
    base: Operand,
    filters: Vec<Filter>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Cmp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Debug, Clone, PartialEq)]
enum Cond {
    Truthy(Expr),
    Cmp(Expr, Cmp, Expr),
    Not(Box<Cond>),
    And(Box<Cond>, Box<Cond>),
    Or(Box<Cond>, Box<Cond>),
}

#[derive(Debug, Clone, PartialEq)]
enum Node {
    Text(String),
    Hole(Expr, usize, usize),
    Each(Operand, Vec<Node>),
    If(Cond, Vec<Node>, Vec<Node>),
}

/// A compiled template.
#[derive(Debug, Clone, PartialEq)]
pub struct Template {
    nodes: Vec<Node>,
    content: ContentType,
}

// ---------------------------------------------------------------------------------------------- compiling

struct Lexer<'a> {
    src: &'a str,
    pos: usize,
}

impl Lexer<'_> {
    fn at(&self, pos: usize) -> (usize, usize) {
        let before = &self.src[..pos.min(self.src.len())];
        let line = before.matches('\n').count() + 1;
        let col = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
        (line, col)
    }

    fn err(&self, pos: usize, message: impl Into<String>) -> TemplateError {
        let (line, col) = self.at(pos);
        TemplateError { line, col, message: message.into() }
    }
}

/// The index of the `}}` that closes a hole starting at `from` (just after `{{`): outside string literals, and
/// after the braces of an object literal argument are balanced.
fn hole_end(src: &str, from: usize) -> Option<usize> {
    let b = src.as_bytes();
    let (mut i, mut depth, mut in_str) = (from, 0usize, false);
    while i < b.len() {
        match b[i] {
            b'\\' if in_str => i += 1,
            b'"' => in_str = !in_str,
            b'{' if !in_str => depth += 1,
            b'}' if !in_str => {
                if depth == 0 && b.get(i + 1) == Some(&b'}') {
                    return Some(i);
                }
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
        i += 1;
    }
    None
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Word(String),
    Str(String),
    Num(f64, bool),
    Obj(Map<String, Json>),
    Pipe,
    Op(Cmp),
}

fn tokenize(lx: &Lexer, base: usize, text: &str) -> Result<Vec<(Tok, usize)>, TemplateError> {
    let b: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    // `base` is the byte offset of `text` in the source: positions for errors are approximate to the token start
    let pos = |i: usize| base + text.char_indices().nth(i).map_or(text.len(), |(o, _)| o);
    while i < b.len() {
        let c = b[i];
        if c.is_whitespace() {
            i += 1;
        } else if c == '|' {
            out.push((Tok::Pipe, pos(i)));
            i += 1;
        } else if c == '"' {
            let start = i;
            i += 1;
            let mut s = String::new();
            loop {
                match b.get(i) {
                    None => return Err(lx.err(pos(start), "a string is not closed")),
                    Some('"') => break,
                    Some('\\') => {
                        i += 1;
                        match b.get(i) {
                            Some('n') => s.push('\n'),
                            Some('t') => s.push('\t'),
                            Some('"') => s.push('"'),
                            Some('\\') => s.push('\\'),
                            _ => return Err(lx.err(pos(i), "unknown escape in a string (use \\n \\t \\\" \\\\)")),
                        }
                    }
                    Some(ch) => s.push(*ch),
                }
                i += 1;
            }
            i += 1;
            out.push((Tok::Str(s), pos(start)));
        } else if c == '{' {
            let start = i;
            let mut depth = 0usize;
            let mut in_str = false;
            let mut j = i;
            while j < b.len() {
                match b[j] {
                    '\\' if in_str => j += 1,
                    '"' => in_str = !in_str,
                    '{' if !in_str => depth += 1,
                    '}' if !in_str => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            if j >= b.len() {
                return Err(lx.err(pos(start), "an object is not closed"));
            }
            let raw: String = b[start..=j].iter().collect();
            match serde_json::from_str::<Json>(&raw) {
                Ok(Json::Object(m)) => out.push((Tok::Obj(m), pos(start))),
                _ => return Err(lx.err(pos(start), "an object argument must be JSON, like {\"FLOW_1\":\"flow\"}")),
            }
            i = j + 1;
        } else if matches!(c, '=' | '!' | '<' | '>') {
            let two = b.get(i + 1) == Some(&'=');
            let (op, n) = match (c, two) {
                ('=', true) => (Cmp::Eq, 2),
                ('!', true) => (Cmp::Ne, 2),
                ('<', true) => (Cmp::Le, 2),
                ('>', true) => (Cmp::Ge, 2),
                ('<', false) => (Cmp::Lt, 1),
                ('>', false) => (Cmp::Gt, 1),
                _ => return Err(lx.err(pos(i), format!("unexpected {c:?}; comparisons are == != < <= > >="))),
            };
            out.push((Tok::Op(op), pos(i)));
            i += n;
        } else if c.is_ascii_digit() || (c == '-' && b.get(i + 1).is_some_and(|d| d.is_ascii_digit())) {
            let start = i;
            i += 1;
            while i < b.len() && (b[i].is_ascii_digit() || b[i] == '.') {
                i += 1;
            }
            let s: String = b[start..i].iter().collect();
            let n: f64 = s.parse().map_err(|_| lx.err(pos(start), format!("{s:?} is not a number")))?;
            out.push((Tok::Num(n, !s.contains('.')), pos(start)));
        } else if c.is_alphanumeric() || matches!(c, '_' | '@' | '.') {
            let start = i;
            while i < b.len() && (b[i].is_alphanumeric() || matches!(b[i], '_' | '@' | '.' | '-')) {
                i += 1;
            }
            out.push((Tok::Word(b[start..i].iter().collect()), pos(start)));
        } else {
            return Err(lx.err(pos(i), format!("unexpected character {c:?}")));
        }
    }
    Ok(out)
}

fn operand(lx: &Lexer, t: &(Tok, usize)) -> Result<Operand, TemplateError> {
    Ok(match &t.0 {
        Tok::Str(s) => Operand::Lit(json!(s)),
        Tok::Num(n, int) => Operand::Lit(if *int && n.abs() < 9e15 { json!(*n as i64) } else { json!(n) }),
        Tok::Word(w) if w == "true" => Operand::Lit(json!(true)),
        Tok::Word(w) if w == "false" => Operand::Lit(json!(false)),
        Tok::Word(w) if w == "null" => Operand::Lit(Json::Null),
        Tok::Word(w) => {
            if w.split('.').any(str::is_empty) && w != "." {
                return Err(lx.err(t.1, format!("{w:?} is not a path")));
            }
            Operand::Path(if w == "." { vec!["this".into()] } else { w.split('.').map(String::from).collect() })
        }
        _ => return Err(lx.err(t.1, "a value was expected here")),
    })
}

fn lit_arg(lx: &Lexer, t: Option<&(Tok, usize)>, filter: &str, at: usize) -> Result<Json, TemplateError> {
    match t {
        Some((Tok::Str(s), _)) => Ok(json!(s)),
        Some((Tok::Num(n, int), _)) => Ok(if *int { json!(*n as i64) } else { json!(n) }),
        Some((Tok::Word(w), _)) if w == "true" || w == "false" => Ok(json!(w == "true")),
        Some((Tok::Word(w), _)) if w == "null" => Ok(Json::Null),
        _ => Err(lx.err(
            at,
            format!("the filter {filter} needs a literal argument (a string, a number, true, false or null)"),
        )),
    }
}

fn parse_filters(lx: &Lexer, toks: &[(Tok, usize)], mut i: usize) -> Result<(Vec<Filter>, usize), TemplateError> {
    let mut filters = Vec::new();
    while let Some((Tok::Pipe, at)) = toks.get(i) {
        let Some((Tok::Word(name), nat)) = toks.get(i + 1) else {
            return Err(lx.err(*at, "a filter name must follow '|'"));
        };
        i += 2;
        let mut args: Vec<&(Tok, usize)> = Vec::new();
        while let Some(t) = toks.get(i) {
            if matches!(t.0, Tok::Pipe | Tok::Op(_))
                || matches!(&t.0, Tok::Word(w) if matches!(w.as_str(), "and" | "or"))
            {
                break;
            }
            args.push(t);
            i += 1;
        }
        let want = |n: usize| -> Result<(), TemplateError> {
            if args.len() == n {
                Ok(())
            } else {
                Err(lx.err(*nat, format!("the filter {name} takes {n} argument(s), not {}", args.len())))
            }
        };
        let s_arg = |k: usize| match lit_arg(lx, args.get(k).copied(), name, *nat)? {
            Json::String(s) => Ok(s),
            _ => Err(lx.err(*nat, format!("argument {} of {name} must be a string", k + 1))),
        };
        let n_arg = |k: usize| match lit_arg(lx, args.get(k).copied(), name, *nat)? {
            Json::Number(n) => Ok(n.as_f64().unwrap_or(0.0)),
            _ => Err(lx.err(*nat, format!("argument {} of {name} must be a number", k + 1))),
        };
        let f = match name.as_str() {
            "round" => {
                want(1)?;
                let n = n_arg(0)?;
                if !(0.0..=15.0).contains(&n) || n.fract() != 0.0 {
                    return Err(lx.err(*nat, "round takes a whole number of decimals from 0 to 15"));
                }
                Filter::Round(n as u32)
            }
            "json" => {
                want(0)?;
                Filter::Json
            }
            "iso" => {
                want(0)?;
                Filter::Iso
            }
            "epoch_ms" => {
                want(0)?;
                Filter::EpochMs
            }
            "slug" => {
                want(0)?;
                Filter::Slug
            }
            "topic_level" => {
                want(0)?;
                Filter::TopicLevel
            }
            "upper" => {
                want(0)?;
                Filter::Upper
            }
            "lower" => {
                want(0)?;
                Filter::Lower
            }
            "local" => {
                want(1)?;
                let z = s_arg(0)?;
                Filter::Local(z.parse::<Zone>().map_err(|_| lx.err(*nat, format!("unknown time zone {z:?}")))?)
            }
            "date" => {
                want(1)?;
                let f = s_arg(0)?;
                // a format that cannot be used is found now, not at the first frame
                if Timestamp::UNIX_EPOCH.strftime(&f).is_none() {
                    return Err(lx.err(*nat, format!("{f:?} is not a date format (strftime)")));
                }
                Filter::Date(f)
            }
            "default" => {
                want(1)?;
                Filter::Default(lit_arg(lx, args.first().copied(), name, *nat)?)
            }
            "rename" => {
                want(1)?;
                match args[0] {
                    (Tok::Obj(m), _) => Filter::Rename(m.clone()),
                    _ => return Err(lx.err(*nat, "rename takes a JSON object, like {\"FLOW_1\":\"flow\"}")),
                }
            }
            "unit" => {
                want(2)?;
                let (a, b) = (s_arg(0)?, s_arg(1)?);
                if !units::known_pair(&a, &b) {
                    return Err(lx.err(*nat, format!("no conversion from {a:?} to {b:?} in the unit table")));
                }
                Filter::Unit(a, b)
            }
            "scale" => {
                want(2)?;
                Filter::Scale(n_arg(0)?, n_arg(1)?)
            }
            other => return Err(lx.err(*nat, format!("unknown filter {other:?}"))),
        };
        filters.push(f);
    }
    Ok((filters, i))
}

fn parse_expr(lx: &Lexer, toks: &[(Tok, usize)], i: usize) -> Result<(Expr, usize), TemplateError> {
    let first = toks.get(i).ok_or_else(|| lx.err(toks.last().map_or(0, |t| t.1), "a value was expected here"))?;
    let base = operand(lx, first)?;
    let (filters, next) = parse_filters(lx, toks, i + 1)?;
    Ok((Expr { base, filters }, next))
}

fn parse_cond(lx: &Lexer, toks: &[(Tok, usize)], at: usize) -> Result<Cond, TemplateError> {
    fn or(lx: &Lexer, t: &[(Tok, usize)], i: usize) -> Result<(Cond, usize), TemplateError> {
        let (mut left, mut i) = and(lx, t, i)?;
        while matches!(t.get(i), Some((Tok::Word(w), _)) if w == "or") {
            let (right, n) = and(lx, t, i + 1)?;
            left = Cond::Or(Box::new(left), Box::new(right));
            i = n;
        }
        Ok((left, i))
    }
    fn and(lx: &Lexer, t: &[(Tok, usize)], i: usize) -> Result<(Cond, usize), TemplateError> {
        let (mut left, mut i) = unary(lx, t, i)?;
        while matches!(t.get(i), Some((Tok::Word(w), _)) if w == "and") {
            let (right, n) = unary(lx, t, i + 1)?;
            left = Cond::And(Box::new(left), Box::new(right));
            i = n;
        }
        Ok((left, i))
    }
    fn unary(lx: &Lexer, t: &[(Tok, usize)], i: usize) -> Result<(Cond, usize), TemplateError> {
        if matches!(t.get(i), Some((Tok::Word(w), _)) if w == "not") {
            let (c, n) = unary(lx, t, i + 1)?;
            return Ok((Cond::Not(Box::new(c)), n));
        }
        let (l, i) = parse_expr(lx, t, i)?;
        if let Some((Tok::Op(op), _)) = t.get(i) {
            let (r, n) = parse_expr(lx, t, i + 1)?;
            return Ok((Cond::Cmp(l, *op, r), n));
        }
        Ok((Cond::Truthy(l), i))
    }
    if toks.is_empty() {
        return Err(lx.err(at, "a condition was expected here"));
    }
    let (c, i) = or(lx, toks, 0)?;
    match toks.get(i) {
        None => Ok(c),
        Some((_, p)) => Err(lx.err(*p, "unexpected text after the condition")),
    }
}

enum Closer {
    End,
    Else,
    Close(String),
}

fn parse_nodes(lx: &mut Lexer, depth: usize, in_block: bool) -> Result<(Vec<Node>, Closer), TemplateError> {
    if depth > MAX_DEPTH {
        return Err(lx.err(lx.pos, format!("blocks are nested deeper than {MAX_DEPTH}")));
    }
    let mut nodes = Vec::new();
    let mut text = String::new();
    loop {
        let rest = &lx.src[lx.pos..];
        // `\{{` is a literal `{{`
        let Some(i) = rest.find("{{") else {
            text.push_str(rest);
            lx.pos = lx.src.len();
            if !text.is_empty() {
                nodes.push(Node::Text(text));
            }
            return Ok((nodes, Closer::End));
        };
        if rest[..i].ends_with('\\') {
            text.push_str(&rest[..i - 1]);
            text.push_str("{{");
            lx.pos += i + 2;
            continue;
        }
        text.push_str(&rest[..i]);
        let open = lx.pos + i;
        let inner_start = open + 2;
        let end = hole_end(lx.src, inner_start).ok_or_else(|| lx.err(open, "a '{{' is not closed by '}}'"))?;
        let inner = &lx.src[inner_start..end];
        lx.pos = end + 2;
        if !text.is_empty() {
            nodes.push(Node::Text(std::mem::take(&mut text)));
        }
        let trimmed = inner.trim();
        let lead = inner.len() - inner.trim_start().len();
        let body_at = inner_start + lead;
        if trimmed.starts_with('!') {
            continue; // a comment
        }
        if let Some(block) = trimmed.strip_prefix('#') {
            let (kind, args) = block.split_once(char::is_whitespace).unwrap_or((block, ""));
            let args_at = body_at + 1 + kind.len();
            let toks = tokenize(lx, args_at, args)?;
            match kind {
                "each" => {
                    if toks.len() != 1 {
                        return Err(lx.err(open, "#each takes one array, like {{#each samples}}"));
                    }
                    let op = operand(lx, &toks[0])?;
                    let (body, closer) = parse_nodes(lx, depth + 1, true)?;
                    match closer {
                        Closer::Close(k) if k == "each" => nodes.push(Node::Each(op, body)),
                        _ => return Err(lx.err(open, "{{#each}} is not closed by {{/each}}")),
                    }
                }
                "if" | "unless" => {
                    let mut cond = parse_cond(lx, &toks, open)?;
                    if kind == "unless" {
                        cond = Cond::Not(Box::new(cond));
                    }
                    let (then, closer) = parse_nodes(lx, depth + 1, true)?;
                    let (els, closer) = match closer {
                        Closer::Else => parse_nodes(lx, depth + 1, true)?,
                        c => (Vec::new(), c),
                    };
                    match closer {
                        Closer::Close(k) if k == kind => nodes.push(Node::If(cond, then, els)),
                        _ => return Err(lx.err(open, format!("{{{{#{kind}}}}} is not closed by {{{{/{kind}}}}}"))),
                    }
                }
                other => return Err(lx.err(open, format!("unknown block #{other} (blocks are #each, #if, #unless)"))),
            }
            continue;
        }
        if let Some(name) = trimmed.strip_prefix('/') {
            return if in_block {
                Ok((nodes, Closer::Close(name.trim().to_string())))
            } else {
                Err(lx.err(open, format!("{{{{/{}}}}} closes a block that was not opened", name.trim())))
            };
        }
        if trimmed == "else" {
            return if in_block { Ok((nodes, Closer::Else)) } else { Err(lx.err(open, "{{else}} outside a block")) };
        }
        let toks = tokenize(lx, body_at, trimmed)?;
        if toks.is_empty() {
            return Err(lx.err(open, "an empty {{ }}"));
        }
        let (expr, n) = parse_expr(lx, &toks, 0)?;
        if n < toks.len() {
            return Err(lx.err(toks[n].1, "unexpected text in the hole (a filter needs '|' before it)"));
        }
        let (line, col) = lx.at(open);
        nodes.push(Node::Hole(expr, line, col));
    }
}

impl Template {
    /// Compile `src`. The content type decides how holes are escaped.
    pub fn compile(src: &str, content: ContentType) -> Result<Template, TemplateError> {
        let mut lx = Lexer { src, pos: 0 };
        let (nodes, closer) = parse_nodes(&mut lx, 0, false)?;
        match closer {
            Closer::End => Ok(Template { nodes, content }),
            _ => Err(lx.err(lx.pos, "unexpected block end")),
        }
    }

    /// Render with the frame JSON (see [`crate::frame::Frame::to_json`]). `output_max` bounds the text.
    pub fn render(&self, frame: &Json, output_max: usize) -> Result<Rendered, RenderError> {
        let mut r = Renderer { out: String::new(), max: output_max, warnings: Vec::new(), content: self.content };
        let first = frame.get("samples").and_then(Json::as_array).and_then(|a| a.first());
        let mut scopes = vec![Scope::Root { frame, first }];
        r.nodes(&self.nodes, &mut scopes)?;
        r.warnings.sort();
        r.warnings.dedup();
        Ok(Rendered { text: r.out, warnings: r.warnings })
    }
}

// ----------------------------------------------------------------------------------------------- rendering

enum Scope<'a> {
    /// The frame, and the first sample whose fields answer when the frame has no such name.
    Root { frame: &'a Json, first: Option<&'a Json> },
    /// One item of an `#each`, with its position.
    Item { value: &'a Json, index: usize, count: usize },
}

static NULL: Json = Json::Null;

struct Renderer {
    out: String,
    max: usize,
    warnings: Vec<String>,
    content: ContentType,
}

fn num(v: &Json) -> Option<f64> {
    v.as_f64()
}

fn loose_eq(a: &Json, b: &Json) -> bool {
    match (num(a), num(b)) {
        (Some(x), Some(y)) => x == y,
        _ => a == b,
    }
}

fn slug(s: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for c in s.chars().flat_map(char::to_lowercase) {
        if c.is_alphanumeric() || c == '_' {
            if dash && !out.is_empty() {
                out.push('-');
            }
            dash = false;
            out.push(c);
        } else {
            dash = true;
        }
    }
    out
}

fn display(v: &Json) -> Option<String> {
    Some(match v {
        Json::Null => String::new(),
        Json::Bool(b) => b.to_string(),
        Json::Number(n) => n.to_string(),
        Json::String(s) => s.clone(),
        Json::Object(o) => o.get("name").and_then(Json::as_str)?.to_string(),
        Json::Array(_) => return None,
    })
}

fn to_time(v: &Json) -> Option<Timestamp> {
    match v {
        Json::String(s) => Timestamp::parse(s).ok(),
        Json::Number(n) => Timestamp::from_unix_millis(n.as_i64()?),
        _ => None,
    }
}

/// What an expression gives: a JSON value, or text that is already in its final form (the `json` filter).
enum Out<'a> {
    Val(Cow<'a, Json>),
    Raw(String),
}

impl Renderer {
    fn err(&self, at: (usize, usize), message: impl Into<String>) -> RenderError {
        RenderError { line: at.0, col: at.1, message: message.into() }
    }

    fn push(&mut self, s: &str, at: (usize, usize)) -> Result<(), RenderError> {
        if self.out.len() + s.len() > self.max {
            return Err(self.err(at, format!("the output is larger than the limit of {} bytes", self.max)));
        }
        self.out.push_str(s);
        Ok(())
    }

    fn lookup<'a>(&self, scopes: &[Scope<'a>], path: &[String]) -> Cow<'a, Json> {
        let head = path[0].as_str();
        let top = scopes.last().expect("a scope");
        match (head, top) {
            ("@index", Scope::Item { index, .. }) => return Cow::Owned(json!(index)),
            ("@first", Scope::Item { index, .. }) => return Cow::Owned(json!(*index == 0)),
            ("@last", Scope::Item { index, count, .. }) => return Cow::Owned(json!(index + 1 == *count)),
            ("@index" | "@first" | "@last", _) => return Cow::Borrowed(&NULL),
            ("this", Scope::Item { value, .. }) => return Cow::Borrowed(value),
            ("this", Scope::Root { frame, .. }) => return Cow::Borrowed(frame),
            _ => {}
        }
        // the innermost scope that has the name; the root answers for the frame, then for its first sample
        let mut found: Option<Cow<'a, Json>> = None;
        for sc in scopes.iter().rev() {
            match sc {
                Scope::Item { value, .. } => {
                    if let Some(v) = value.get(head) {
                        found = Some(Cow::Borrowed(v));
                        break;
                    }
                }
                Scope::Root { frame, first } => {
                    found = match head {
                        "now" => frame.get("at").map(Cow::Borrowed),
                        "stream" => Some(Cow::Owned(json!({"id": frame.get("stream").cloned().unwrap_or(Json::Null)}))),
                        "count" => {
                            Some(Cow::Owned(json!(frame.get("samples").and_then(Json::as_array).map_or(0, Vec::len))))
                        }
                        _ => frame.get(head).or_else(|| first.and_then(|f| f.get(head))).map(Cow::Borrowed),
                    };
                    break;
                }
            }
        }
        let Some(mut cur) = found else { return Cow::Borrowed(&NULL) };
        for key in &path[1..] {
            // `{{device.name}}`, `{{tag.name}}`, `{{channel.name}}`: the name of a thing is the text itself
            if matches!(&*cur, Json::String(_)) && key == "name" {
                return cur;
            }
            let next: Option<Cow<'a, Json>> = match cur {
                Cow::Borrowed(v) => match v {
                    Json::Object(o) => o.get(key).map(Cow::Borrowed),
                    Json::Array(a) => key.parse::<usize>().ok().and_then(|i| a.get(i)).map(Cow::Borrowed),
                    _ => None,
                },
                Cow::Owned(v) => match v {
                    Json::Object(o) => o.get(key).cloned().map(Cow::Owned),
                    Json::Array(a) => key.parse::<usize>().ok().and_then(|i| a.get(i)).cloned().map(Cow::Owned),
                    _ => None,
                },
            };
            match next {
                Some(n) => cur = n,
                None => return Cow::Borrowed(&NULL),
            }
        }
        cur
    }

    fn operand<'a>(&self, scopes: &[Scope<'a>], o: &Operand) -> Cow<'a, Json> {
        match o {
            Operand::Lit(v) => Cow::Owned(v.clone()),
            Operand::Path(p) => self.lookup(scopes, p),
        }
    }

    fn expr<'a>(&mut self, scopes: &[Scope<'a>], e: &Expr, at: (usize, usize)) -> Result<Out<'a>, RenderError> {
        let mut cur = Out::Val(self.operand(scopes, &e.base));
        for f in &e.filters {
            cur = self.filter(f, cur, at)?;
        }
        Ok(cur)
    }

    fn filter<'a>(&mut self, f: &Filter, input: Out<'a>, at: (usize, usize)) -> Result<Out<'a>, RenderError> {
        let v: Json = match input {
            Out::Val(v) => v.into_owned(),
            Out::Raw(s) => Json::String(s),
        };
        let number = |this: &mut Self, name: &str| -> Result<f64, RenderError> {
            if let Some(i) = v.as_i64().map(|i| i.unsigned_abs()).or(v.as_u64()) {
                if i > (1u64 << 53) {
                    this.warnings.push("precision_loss".into());
                }
            }
            num(&v).ok_or_else(|| this.err(at, format!("{name} needs a number, got {}", kind(&v))))
        };
        let val = |j: Json| Out::Val(Cow::Owned(j));
        Ok(match f {
            Filter::Json => Out::Raw(match &v {
                Json::Number(n) if n.as_f64().is_some_and(|f| !f.is_finite()) => "null".into(),
                other => serde_json::to_string(other).unwrap_or_else(|_| "null".into()),
            }),
            Filter::Round(n) => {
                // a frame mixes types (a bool, a string, a tag never read): only floats are rounded
                if !v.is_f64() {
                    val(v)
                } else {
                    let x = number(self, "round")?;
                    let p = 10f64.powi(*n as i32);
                    let r = (x * p).round() / p;
                    val(serde_json::Number::from_f64(r).map_or(Json::Null, Json::Number))
                }
            }
            Filter::Scale(a, b) => {
                let x = number(self, "scale")?;
                val(serde_json::Number::from_f64(x * a + b).map_or(Json::Null, Json::Number))
            }
            Filter::Unit(from, to) => {
                let x = number(self, "unit")?;
                let r = units::convert(x, from, to).map_err(|m| self.err(at, m))?;
                val(serde_json::Number::from_f64(r).map_or(Json::Null, Json::Number))
            }
            Filter::Iso | Filter::EpochMs | Filter::Local(_) | Filter::Date(_) => {
                if v.is_null() {
                    return Ok(val(Json::Null));
                }
                let t = to_time(&v)
                    .ok_or_else(|| self.err(at, format!("a time filter needs a timestamp, got {}", kind(&v))))?;
                match f {
                    Filter::Iso => val(json!(t.rfc3339(Digits::Millis))),
                    Filter::EpochMs => val(json!(t.unix_millis())),
                    Filter::Local(tz) => val(json!(tz.at(t).rfc3339(Digits::Millis))),
                    Filter::Date(fmt) => val(json!(t.strftime(fmt))),
                    _ => unreachable!(),
                }
            }
            Filter::Slug | Filter::TopicLevel | Filter::Upper | Filter::Lower => {
                let s =
                    display(&v).ok_or_else(|| self.err(at, format!("a text filter needs text, got {}", kind(&v))))?;
                val(json!(match f {
                    Filter::Slug => slug(&s),
                    Filter::TopicLevel => opentag_core::config::slug(&s),
                    Filter::Upper => s.to_uppercase(),
                    _ => s.to_lowercase(),
                }))
            }
            Filter::Default(d) => {
                let empty = v.is_null() || v.as_str().is_some_and(str::is_empty);
                val(if empty { d.clone() } else { v })
            }
            Filter::Rename(map) => match display(&v) {
                Some(s) => val(map.get(&s).cloned().unwrap_or(Json::String(s))),
                None => val(v),
            },
        })
    }

    fn cond(&mut self, scopes: &[Scope], c: &Cond, at: (usize, usize)) -> Result<bool, RenderError> {
        let val = |this: &mut Self, e: &Expr| -> Result<Json, RenderError> {
            Ok(match this.expr(scopes, e, at)? {
                Out::Val(v) => v.into_owned(),
                Out::Raw(s) => Json::String(s),
            })
        };
        Ok(match c {
            Cond::Truthy(e) => py_truthy(&val(self, e)?),
            Cond::Not(c) => !self.cond(scopes, c, at)?,
            Cond::And(a, b) => self.cond(scopes, a, at)? && self.cond(scopes, b, at)?,
            Cond::Or(a, b) => self.cond(scopes, a, at)? || self.cond(scopes, b, at)?,
            Cond::Cmp(l, op, r) => {
                let (l, r) = (val(self, l)?, val(self, r)?);
                match op {
                    Cmp::Eq => loose_eq(&l, &r),
                    Cmp::Ne => !loose_eq(&l, &r),
                    _ => {
                        let ord = match (num(&l), num(&r), l.as_str(), r.as_str()) {
                            (Some(a), Some(b), _, _) => a.partial_cmp(&b),
                            (_, _, Some(a), Some(b)) => Some(a.cmp(b)),
                            _ => None,
                        };
                        let Some(ord) = ord else { return Ok(false) };
                        match op {
                            Cmp::Lt => ord.is_lt(),
                            Cmp::Le => ord.is_le(),
                            Cmp::Gt => ord.is_gt(),
                            _ => ord.is_ge(),
                        }
                    }
                }
            }
        })
    }

    fn escape(&self, s: &str) -> String {
        match self.content {
            ContentType::Text => s.to_string(),
            ContentType::Json => {
                let q = serde_json::to_string(s).unwrap_or_default();
                q[1..q.len() - 1].to_string()
            }
            ContentType::Csv => csv_field(s).into_owned(),
        }
    }

    fn nodes<'a>(&mut self, nodes: &[Node], scopes: &mut Vec<Scope<'a>>) -> Result<(), RenderError> {
        for n in nodes {
            match n {
                Node::Text(t) => self.push(t, (0, 0))?,
                Node::Hole(e, line, col) => {
                    let at = (*line, *col);
                    let text = match self.expr(scopes, e, at)? {
                        Out::Raw(s) => s,
                        Out::Val(v) => {
                            let s = display(&v).ok_or_else(|| {
                                self.err(at, format!("a {} cannot be written into the text; use | json", kind(&v)))
                            })?;
                            self.escape(&s)
                        }
                    };
                    self.push(&text, at)?;
                }
                Node::Each(op, body) => {
                    let items: &'a [Json] = match self.operand(scopes, op) {
                        Cow::Borrowed(Json::Array(a)) => a,
                        Cow::Borrowed(Json::Null) => &[],
                        other => {
                            return Err(self.err((0, 0), format!("#each needs an array, got {}", kind(&other))));
                        }
                    };
                    let count = items.len();
                    for (i, item) in items.iter().enumerate() {
                        scopes.push(Scope::Item { value: item, index: i, count });
                        let r = self.nodes(body, scopes);
                        scopes.pop();
                        r?;
                    }
                }
                Node::If(c, then, els) => {
                    let branch = if self.cond(scopes, c, (0, 0))? { then } else { els };
                    self.nodes(branch, scopes)?;
                }
            }
        }
        Ok(())
    }
}

fn kind(v: &Json) -> &'static str {
    match v {
        Json::Null => "nothing (null)",
        Json::Bool(_) => "a boolean",
        Json::Number(_) => "a number",
        Json::String(_) => "text",
        Json::Array(_) => "a list",
        Json::Object(_) => "an object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame() -> Json {
        json!({"trigger": "on_change", "at": "2026-12-01T10:00:00.250Z", "resync": false, "stream": "plant-a-json",
          "samples": [
            {"channel": "Plant A", "device": "PLC1", "tag": "FLOW_1", "path": "Plant A/PLC1/FLOW_1", "dtype": "float32",
             "value": 12.5678, "quality": "good", "ts": "2026-12-01T10:00:00.200Z", "unit": "m3/h",
             "prev": {"value": 12.1, "quality": "good", "ts": "2026-12-01T09:59:59.200Z"}},
            {"channel": "Plant A", "device": "PLC1", "tag": "Pumps.P \"1\"", "path": "Plant A/PLC1/Pumps.P \"1\"", "dtype": "bool",
             "value": true, "quality": "good", "ts": "2026-12-01T10:00:00.100Z"},
            {"channel": "Plant A", "device": "PLC1", "tag": "TEMP", "path": "Plant A/PLC1/TEMP", "dtype": "float32",
             "value": 100.0, "quality": "bad", "ts": "2026-12-01T10:00:00.000Z", "unit": "degC"}],
          "changed": ["Plant A/PLC1/FLOW_1", "Plant A/PLC1/TEMP"]})
    }

    fn render(src: &str, ct: ContentType) -> String {
        Template::compile(src, ct)
            .unwrap_or_else(|e| panic!("{src}: {e}"))
            .render(&frame(), DEFAULT_OUTPUT_MAX)
            .unwrap_or_else(|e| panic!("{src}: {e}"))
            .text
    }

    fn json_out(src: &str) -> String {
        render(src, ContentType::Json)
    }

    #[test]
    fn the_rfc_example_golden() {
        let src = r#"{"site":"{{channel}}","device":"{{device.name}}","ts":"{{at | iso}}",
 "data":{ {{#each samples}}"{{tag | slug}}":{{value | round 2 | json}}{{#unless @last}},{{/unless}}{{/each}} }}"#;
        assert_eq!(
            json_out(src),
            "{\"site\":\"Plant A\",\"device\":\"PLC1\",\"ts\":\"2026-12-01T10:00:00.250Z\",\n \"data\":{ \"flow_1\":12.57,\"pumps-p-1\":true,\"temp\":100.0 }}"
        );
        // and it is valid JSON
        let v: Json = serde_json::from_str(&json_out(src)).unwrap();
        assert_eq!(v["data"]["flow_1"], json!(12.57));
    }

    #[test]
    fn root_scope_is_the_first_sample() {
        assert_eq!(
            json_out("{{channel}}|{{device.name}}|{{tag.name}}|{{tag}}|{{value}}|{{quality}}|{{unit}}|{{ts}}"),
            "Plant A|PLC1|FLOW_1|FLOW_1|12.5678|good|m3/h|2026-12-01T10:00:00.200Z"
        );
        assert_eq!(
            json_out("{{stream.id}} {{trigger}} {{now}} {{count}} {{resync}}"),
            "plant-a-json on_change 2026-12-01T10:00:00.250Z 3 false"
        );
        assert_eq!(json_out("{{prev.value}} {{prev.quality}}"), "12.1 good");
        assert_eq!(json_out("{{nothing.at.all}}|{{prev.nothing}}"), "|");
    }

    #[test]
    fn loops_and_conditions() {
        assert_eq!(
            json_out(
                "{{#each samples}}{{@index}}:{{tag}}{{#if @first}}!{{/if}}{{#if @last}}.{{else}},{{/if}}{{/each}}"
            ),
            "0:FLOW_1!,1:Pumps.P \\\"1\\\",2:TEMP."
        );
        assert_eq!(
            json_out("{{#each samples}}{{#if quality == \"good\"}}{{tag}} {{/if}}{{/each}}"),
            "FLOW_1 Pumps.P \\\"1\\\" "
        );
        assert_eq!(json_out("{{#each samples}}{{#unless quality == \"good\"}}{{tag}}{{/unless}}{{/each}}"), "TEMP");
        assert_eq!(json_out("{{#each samples}}{{#if value > 50}}{{tag}}{{/if}}{{/each}}"), "TEMP");
        assert_eq!(
            json_out("{{#each samples}}{{#if value >= 12.5678 and quality == \"good\"}}{{tag}}{{/if}}{{/each}}"),
            "FLOW_1"
        );
        assert_eq!(
            json_out("{{#each samples}}{{#if dtype == \"bool\" or not unit}}[{{tag}}]{{/if}}{{/each}}"),
            "[Pumps.P \\\"1\\\"]"
        );
        assert_eq!(json_out("{{#if prev}}has prev{{else}}no prev{{/if}}"), "has prev");
        assert_eq!(json_out("{{#each changed}}{{this}};{{/each}}"), "Plant A/PLC1/FLOW_1;Plant A/PLC1/TEMP;");
        // numbers compare as numbers
        assert_eq!(json_out("{{#if count == 3}}three{{/if}}{{#if count != 3.0}}no{{/if}}"), "three");
        // a missing list is an empty loop
        assert_eq!(json_out("[{{#each nothing}}x{{/each}}]"), "[]");
        // nested loops see the outer scope
        assert_eq!(json_out("{{#each changed}}{{#each samples}}{{@index}}{{/each}}|{{/each}}"), "012|012|");
    }

    #[test]
    fn escaping_follows_the_content_type() {
        let t = "{{#each samples}}{{tag}};{{/each}}";
        assert_eq!(render(t, ContentType::Json), "FLOW_1;Pumps.P \\\"1\\\";TEMP;");
        assert_eq!(render(t, ContentType::Csv), "FLOW_1;\"Pumps.P \"\"1\"\"\";TEMP;");
        assert_eq!(render(t, ContentType::Text), "FLOW_1;Pumps.P \"1\";TEMP;");
        // the json filter is literal in every content type
        assert_eq!(render("{{tag | json}}", ContentType::Csv), "\"FLOW_1\"");
        // a tag name cannot break a JSON document
        let doc = format!("{{\"k\":\"{}\"}}", json_out("{{#each samples}}{{#if @index == 1}}{{tag}}{{/if}}{{/each}}"));
        assert_eq!(serde_json::from_str::<Json>(&doc).unwrap()["k"], json!("Pumps.P \"1\""));
        // line breaks and backslashes in a value
        let f = json!({"samples": [{"channel": "c", "device": "d", "tag": "t", "value": "a\nb\\c"}]});
        let out = Template::compile("{{value}}", ContentType::Json).unwrap().render(&f, 100).unwrap().text;
        assert_eq!(out, "a\\nb\\\\c");
        let out = Template::compile("{{value}}", ContentType::Csv).unwrap().render(&f, 100).unwrap().text;
        assert_eq!(out, "\"a\nb\\c\"");
    }

    #[test]
    fn filters() {
        assert_eq!(json_out("{{value | round 0}}|{{value | round 1}}|{{value | round 3}}"), "13.0|12.6|12.568");
        assert_eq!(json_out("{{count | round 2}}"), "3", "an integer is left alone");
        assert_eq!(
            json_out("{{channel | round 2}}|{{nothing | round 2}}"),
            "Plant A|",
            "so is anything that is not a float"
        );
        assert_eq!(json_out("{{at | epoch_ms}}"), "1796119200250");
        assert_eq!(json_out("{{at | local \"Asia/Kolkata\"}}"), "2026-12-01T15:30:00.250+05:30");
        assert_eq!(json_out("{{at | date \"%Y-%m-%d %H:%M\"}}"), "2026-12-01 10:00");
        assert_eq!(json_out("{{channel | upper}}/{{channel | lower}}/{{channel | slug}}"), "PLANT A/plant a/plant-a");
        assert_eq!(json_out("{{nothing | default \"n/a\"}}|{{unit | default \"-\"}}"), "n/a|m3/h");
        assert_eq!(
            json_out("{{tag | rename {\"FLOW_1\":\"flow\"}}}|{{channel | rename {\"x\":\"y\"}}}"),
            "flow|Plant A"
        );
        assert_eq!(
            json_out("{{#each samples}}{{#if unit == \"degC\"}}{{value | unit \"degC\" \"degF\"}}{{/if}}{{/each}}"),
            "212.0"
        );
        assert_eq!(json_out("{{value | scale 2 1 | round 1}}"), "26.1");
        assert_eq!(json_out("{{ value | round 1 | json }}"), "12.6", "spaces inside the hole");
        assert_eq!(
            json_out("{{nothing | json}}|{{channel | json}}|{{prev | json}}"),
            "null|\"Plant A\"|{\"value\":12.1,\"quality\":\"good\",\"ts\":\"2026-12-01T09:59:59.200Z\"}"
        );
        assert!(json_out("{{samples | json}}").starts_with("[{\"channel\":\"Plant A\""));
        // slug of awkward names
        assert_eq!(slug("  Ünït  7 / x__y--"), "ünït-7-x__y");
    }

    #[test]
    fn precision_loss_is_reported() {
        let f = json!({"samples": [{"channel": "c", "device": "d", "tag": "t", "value": 9007199254740993u64}]});
        let t = Template::compile("{{value}} {{value | scale 1 0}}", ContentType::Json).unwrap();
        let r = t.render(&f, 1000).unwrap();
        assert_eq!(r.text.split(' ').next(), Some("9007199254740993"), "unfiltered it is exact");
        assert_eq!(r.warnings, ["precision_loss"]);
        let r = Template::compile("{{value}}", ContentType::Json).unwrap().render(&f, 1000).unwrap();
        assert!(r.warnings.is_empty());
    }

    #[test]
    fn syntax_errors_name_line_and_column() {
        let e = |src: &str| Template::compile(src, ContentType::Json).unwrap_err();
        let err = e("line one\n  {{value | nosuch}}");
        assert_eq!((err.line, err.col), (2, 13), "{err}");
        assert!(err.message.contains("unknown filter"), "{err}");
        assert!(e("{{value").message.contains("not closed"));
        assert!(e("{{#each samples}}x").message.contains("not closed by {{/each}}"));
        assert!(e("{{#if a}}x{{/each}}").message.contains("not closed by {{/if}}"));
        assert!(e("x{{/if}}").message.contains("not opened"));
        assert!(e("{{else}}").message.contains("outside a block"));
        assert!(e("{{#foo a}}{{/foo}}").message.contains("unknown block"));
        assert!(e("{{}}").message.contains("empty"));
        assert!(e("{{value | round}}").message.contains("takes 1 argument"));
        assert!(e("{{value | round 99}}").message.contains("0 to 15"));
        assert!(e("{{value | local \"Mars/Base\"}}").message.contains("unknown time zone"));
        assert!(e("{{value | unit \"bar\" \"degC\"}}").message.contains("no conversion"));
        assert!(e("{{value | rename 5}}").message.contains("JSON object"));
        assert!(e("{{value round 2}}").message.contains("'|'"));
        assert!(e("{{\"open}}").message.contains("not closed"));
        assert!(e("{{#if value ==}}x{{/if}}").message.contains("value was expected"));
        assert!(e("{{#each a b}}{{/each}}").message.contains("one array"));
        assert!(e("{{env.HOME}}x{{value | env}}").message.contains("unknown filter"));
        // nesting limit
        let deep = "{{#if a}}".repeat(20) + &"{{/if}}".repeat(20);
        assert!(e(&deep).message.contains("nested deeper"));
        // an escaped brace is text
        assert_eq!(json_out("a \\{{ b }} c"), "a {{ b }} c");
        // a comment is nothing
        assert_eq!(json_out("a{{! a note }}b"), "ab");
    }

    #[test]
    fn render_errors_are_clear_and_bounded() {
        let run = |src: &str| Template::compile(src, ContentType::Json).unwrap().render(&frame(), 64);
        let e = run("{{channel | scale 2 0}}").unwrap_err();
        assert!(e.message.contains("scale needs a number, got text"), "{e}");
        assert_eq!((e.line, e.col), (1, 1));
        assert!(run("{{samples}}").unwrap_err().message.contains("a list cannot be written"));
        assert!(run("{{prev}}").unwrap_err().message.contains("an object cannot be written"));
        assert!(run("{{channel | iso}}").unwrap_err().message.contains("needs a timestamp"));
        assert!(run("{{#each channel}}x{{/each}}").unwrap_err().message.contains("#each needs an array"));
        let e = run("{{#each samples}}{{#each samples}}{{#each samples}}0123456789{{/each}}{{/each}}{{/each}}")
            .unwrap_err();
        assert!(e.message.contains("larger than the limit of 64 bytes"), "{e}");
        // the limit also holds for one big literal
        assert!(run(&"x".repeat(100)).is_err());
        assert!(run("fine").is_ok());
    }

    #[test]
    fn nothing_outside_the_frame_is_reachable() {
        // no environment, no host objects, no helpers: every name is a frame field or empty
        for src in ["{{env.HOME}}", "{{process.pid}}", "{{self}}", "{{globalThis}}", "{{constructor}}", "{{__proto__}}"]
        {
            assert_eq!(json_out(src), "", "{src}");
        }
    }
}
