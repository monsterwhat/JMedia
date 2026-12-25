//! Minimal Qute-compatible template engine for the unchanged JMedia HTML templates.
//!
//! The Java backend renders the templates under `assets/templates/*.html` with
//! Quarkus Qute. This module implements the subset those templates use:
//! `{#if cond}` / `{#else if cond}` / `{#else}` / `{/if}`, `{#for x in list}` /
//! `{/for}` (with `x_index`, `x_count`, `x_hasNext`, `x_isFirst`, `x_isLast`),
//! `{#let x = expr}`, `{#include name /}`, `{! comments !}`, and output
//! expressions `{expr}` with dotted/safe navigation, `.size`/`.isEmpty`/method
//! calls, `?:`, ternary `? :`, `&&`/`||`/`!`, comparisons and `+`.
//! Output is HTML-escaped like Qute. Like Quarkus Qute, `{...}` expressions are
//! evaluated even when preceded by `$` (e.g. `${this.profileId}` -> `$<id>`),
//! and lines containing only section/comment tags are removed.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use serde_json::Value;

// ---------------------------------------------------------------- public API

pub struct TemplateEngine {
    dir: PathBuf,
    cache: RwLock<HashMap<String, Arc<Vec<Node>>>>,
}

impl TemplateEngine {
    /// Empty-cache engine (source rendering / tests); use [`TemplateEngine::preload`]
    /// for file-backed templates.
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            cache: RwLock::new(HashMap::new()),
        }
    }

    /// Load and parse every `*.html` template in `dir` asynchronously so request
    /// handling never performs blocking file I/O.
    pub async fn preload(dir: PathBuf) -> Result<Self, String> {
        let mut cache: HashMap<String, Arc<Vec<Node>>> = HashMap::new();
        let mut rd = tokio::fs::read_dir(&dir)
            .await
            .map_err(|e| format!("read templates dir {}: {e}", dir.display()))?;
        while let Ok(Some(entry)) = rd.next_entry().await {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("html") {
                continue;
            }
            let Some(file_name) = path
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_string)
            else {
                continue;
            };
            let source = tokio::fs::read_to_string(&path)
                .await
                .map_err(|e| format!("read template {}: {e}", path.display()))?;
            match parse_template(&source) {
                Ok(nodes) => {
                    cache.insert(file_name, Arc::new(nodes));
                }
                Err(e) => {
                    // Unsupported/dead templates may use Qute features outside this
                    // subset; skip them so the rest of the UI still renders.
                    tracing::warn!("Skipping template {file_name}: parse error: {e}");
                }
            }
        }
        Ok(Self {
            dir,
            cache: RwLock::new(cache),
        })
    }

    /// Render `<dir>/<name>` (a `.html` suffix is appended when missing).
    pub fn render(&self, name: &str, ctx: &Value) -> Result<String, String> {
        let file_name = if name.ends_with(".html") {
            name.to_string()
        } else {
            format!("{name}.html")
        };
        let Some(nodes) = self
            .cache
            .read()
            .ok()
            .and_then(|g| g.get(&file_name).cloned())
        else {
            return Err(format!(
                "template not loaded: {file_name} (dir {})",
                self.dir.display()
            ));
        };
        let mut rctx = RenderCtx::new(ctx);
        let mut out = String::new();
        render_nodes_into(&nodes, &mut rctx, self, &mut out)
            .map_err(|e| format!("template {file_name}: {e}"))?;
        Ok(out)
    }

    /// True when a template with this name was loaded.
    pub fn has(&self, name: &str) -> bool {
        let file_name = if name.ends_with(".html") {
            name.to_string()
        } else {
            format!("{name}.html")
        };
        self.cache
            .read()
            .map(|g| g.contains_key(&file_name))
            .unwrap_or(false)
    }

    /// Render a template from source text (used by tests).
    pub fn render_source(&self, source: &str, ctx: &Value) -> Result<String, String> {
        let nodes = parse_template(source)?;
        let mut rctx = RenderCtx::new(ctx);
        let mut out = String::new();
        render_nodes_into(&nodes, &mut rctx, self, &mut out)?;
        Ok(out)
    }
}
// ---------------------------------------------------------------- AST

#[derive(Debug, Clone)]
enum Node {
    Text(String),
    Expr(Expr),
    If {
        branches: Vec<(Option<Expr>, Vec<Node>)>,
    },
    For {
        var: String,
        iter: Expr,
        body: Vec<Node>,
    },
    Let {
        name: String,
        expr: Expr,
    },
    Include {
        name: String,
        args: Vec<(String, Expr)>,
    },
    /// Qute dummy comment node (renders nothing; marks standalone lines).
    Comment,
    /// Closing marker for `{#let}` blocks (renders nothing; marks standalone lines).
    LetEnd,
}

#[derive(Debug, Clone)]
enum Expr {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Ident(String),
    Prop {
        base: Box<Expr>,
        name: String,
        safe: bool,
    },
    MethodCall {
        base: Box<Expr>,
        name: String,
        args: Vec<Expr>,
        safe: bool,
    },
    Index {
        base: Box<Expr>,
        index: Box<Expr>,
        safe: bool,
    },
    Not(Box<Expr>),
    Neg(Box<Expr>),
    Binary {
        op: BinOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Elvis {
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Ternary {
        cond: Box<Expr>,
        then: Box<Expr>,
        otherwise: Box<Expr>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BinOp {
    Or,
    And,
    Eq,
    Ne,
    Gt,
    Lt,
    Ge,
    Le,
    Add,
    Sub,
    Mul,
    Div,
}

// ---------------------------------------------------------------- template parser

fn parse_template(source: &str) -> Result<Vec<Node>, String> {
    let mut p = TemplateParser {
        src: source,
        pos: 0,
    };
    let (nodes, term) = p.parse_block(&[])?;
    if let Some(t) = term {
        return Err(format!("unexpected tag `{t:?}`"));
    }
    // Quarkus Qute defaults to `quarkus.qute.remove-standalone-lines=true`.
    if source.contains('\n') {
        Ok(remove_standalone_lines(nodes))
    } else {
        Ok(nodes)
    }
}

#[derive(Debug, Clone)]
enum Term {
    EndIf,
    EndFor,
    EndInclude,
    Else,
    ElseIf(String),
}

struct TemplateParser<'a> {
    src: &'a str,
    pos: usize,
}

impl<'a> TemplateParser<'a> {
    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn find_byte(&self, from: usize, b: u8) -> Option<usize> {
        self.src.as_bytes()[from..]
            .iter()
            .position(|x| *x == b)
            .map(|i| from + i)
    }

    /// Read until the next `}` (tags have no nested braces).
    fn read_tag(&mut self) -> Result<String, String> {
        let start = self.pos;
        let Some(end) = self.find_byte(start, b'}') else {
            return Err("unterminated tag".to_string());
        };
        let content = self.src[start..end].trim().to_string();
        self.pos = end + 1;
        Ok(content)
    }

    fn parse_block(&mut self, stops: &[&str]) -> Result<(Vec<Node>, Option<Term>), String> {
        let mut nodes: Vec<Node> = Vec::new();
        let mut text = String::new();
        macro_rules! flush_text {
            () => {
                if !text.is_empty() {
                    nodes.push(Node::Text(std::mem::take(&mut text)));
                }
            };
        }

        while self.pos < self.src.len() {
            let bytes = self.src.as_bytes();
            let Some(rel) = bytes[self.pos..].iter().position(|b| *b == b'{') else {
                let remaining = &self.src[self.pos..];
                text.push_str(&remaining.replace("\\{", "{").replace("\\}", "}"));
                self.pos = self.src.len();
                break;
            };
            let brace = self.pos + rel;
            // Escaped brace `\{`: literal `{`, not a tag start.
            if brace > self.pos && bytes[brace - 1] == b'\\' {
                let before = &self.src[self.pos..brace - 1];
                text.push_str(&before.replace("\\}", "}"));
                text.push('{');
                self.pos = brace + 1;
                continue;
            }
            let piece = &self.src[self.pos..brace];
            text.push_str(&piece.replace("\\{", "{").replace("\\}", "}"));
            self.pos = brace;
            let after = self.rest();
            if after.starts_with("{!") {
                flush_text!();
                // Qute comment: {! ... !}
                let Some(end) = self.src[self.pos + 2..].find("!}") else {
                    return Err("unterminated comment".to_string());
                };
                self.pos += 2 + end + 2;
                nodes.push(Node::Comment);
                continue;
            }
            if after.starts_with("{#") {
                flush_text!();
                self.pos += 2;
                let tag = self.read_tag()?;
                let first_word = tag.split_whitespace().next().unwrap_or("");
                match first_word {
                    "if" => {
                        let cond_src = tag[first_word.len()..].trim().to_string();
                        let mut branches: Vec<(Option<Expr>, Vec<Node>)> = Vec::new();
                        let mut current_cond = Some(parse_expr(&cond_src)?);
                        loop {
                            let (body, term) = self.parse_block(&["#else", "/if"])?;
                            branches.push((current_cond.clone(), body));
                            match term {
                                Some(Term::ElseIf(cond_src)) => {
                                    current_cond = Some(parse_expr(&cond_src)?);
                                }
                                Some(Term::Else) => {
                                    current_cond = None;
                                }
                                Some(Term::EndIf) | None => break,
                                Some(other) => return Err(format!("unexpected {other:?} in #if")),
                            }
                        }
                        nodes.push(Node::If { branches });
                    }
                    "else" => {
                        let rest = tag[first_word.len()..].trim();
                        if let Some(cond_src) = rest.strip_prefix("if") {
                            if stops.contains(&"#else") {
                                return Ok((
                                    nodes,
                                    Some(Term::ElseIf(cond_src.trim().to_string())),
                                ));
                            }
                            return Err("unexpected #else if".to_string());
                        }
                        if rest.is_empty() && stops.contains(&"#else") {
                            return Ok((nodes, Some(Term::Else)));
                        }
                        return Err(format!("unexpected tag: {tag}"));
                    }
                    "for" => {
                        let rest = tag[first_word.len()..].trim();
                        let Some((var, iter_src)) = rest.split_once(" in ") else {
                            return Err(format!("bad #for tag: {tag}"));
                        };
                        let var = var.trim().to_string();
                        let iter = parse_expr(iter_src.trim())?;
                        let (body, term) = self.parse_block(&["/for"])?;
                        match term {
                            Some(Term::EndFor) | None => {}
                            Some(other) => return Err(format!("unexpected {other:?} in #for")),
                        }
                        nodes.push(Node::For { var, iter, body });
                    }
                    "let" => {
                        let rest = tag[first_word.len()..].trim();
                        let Some((name, expr_src)) = rest.split_once('=') else {
                            return Err(format!("bad #let tag: {tag}"));
                        };
                        let expr = parse_expr(expr_src.trim())?;
                        nodes.push(Node::Let {
                            name: name.trim().to_string(),
                            expr,
                        });
                    }
                    "include" => {
                        let rest = tag[first_word.len()..].trim().to_string();
                        let self_closing = rest.ends_with('/');
                        let body_src = rest.trim_end_matches('/').trim();
                        let parts = split_tag_args(body_src);
                        let name = parts.first().cloned().unwrap_or_default();
                        if name.is_empty() {
                            return Err("empty #include".to_string());
                        }
                        let mut args: Vec<(String, Expr)> = Vec::new();
                        for part in parts.iter().skip(1) {
                            if let Some((key, value_src)) = part.split_once('=') {
                                let key = key.trim();
                                if !key.is_empty() {
                                    args.push((key.to_string(), parse_expr(value_src.trim())?));
                                }
                            }
                        }
                        if !self_closing {
                            // parse and discard the block body until {/include}
                            let (_body, _term) = self.parse_block(&["/include"])?;
                        }
                        nodes.push(Node::Include { name, args });
                    }
                    other => {
                        return Err(format!("unsupported directive {other}"));
                    }
                }
                continue;
            }
            if after.starts_with("{/") {
                flush_text!();
                self.pos += 2;
                let tag = self.read_tag()?;
                let closing = format!("/{}", tag.trim());
                // `{#let}` sections may carry a closing `{/let}` tag; the variable stays
                // visible in the enclosing scope (harmless superset of Qute scoping).
                if closing == "/let" {
                    nodes.push(Node::LetEnd);
                    continue;
                }
                if stops.iter().any(|s| *s == closing) {
                    let term = match closing.as_str() {
                        "/if" => Term::EndIf,
                        "/for" => Term::EndFor,
                        "/include" => Term::EndInclude,
                        _ => return Err(format!("unknown closing tag {closing}")),
                    };
                    return Ok((nodes, Some(term)));
                }
                return Err(format!("unexpected closing tag {closing}"));
            }
            // Plain expression tag: only when the next char can start an expression.
            let next_char = after[1..].chars().next().unwrap_or(' ');
            let is_expr_start = next_char.is_ascii_alphabetic()
                || next_char == '_'
                || next_char == '!'
                || next_char == '('
                || next_char.is_ascii_digit();
            if !is_expr_start {
                text.push('{');
                self.pos += 1;
                continue;
            }
            // find closing brace respecting string literals
            let Some(expr_end) = find_expr_end(self.src, self.pos + 1) else {
                text.push('{');
                self.pos += 1;
                continue;
            };
            let expr_src = self.src[self.pos + 1..expr_end].trim().to_string();
            self.pos = expr_end + 1;
            flush_text!();
            nodes.push(Node::Expr(parse_expr(&expr_src)?));
            continue;
        }
        flush_text!();
        if stops.is_empty() {
            return Ok((nodes, None));
        }
        Ok((nodes, None))
    }
}

/// Handle `{#else}` / `{#else if ...}` terminators: the main loop sees `{#...}`
/// tags; this helper intercepts stop directives before the `#` match.
/// Split a tag's parameter text into whitespace-separated tokens, keeping
/// quoted strings intact (so `title='Hello world'` stays one token).
fn split_tag_args(src: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for c in src.chars() {
        if let Some(q) = quote {
            current.push(c);
            if c == q {
                quote = None;
            }
            continue;
        }
        if c == '\'' || c == '"' {
            quote = Some(c);
            current.push(c);
        } else if c.is_whitespace() {
            if !current.is_empty() {
                parts.push(std::mem::take(&mut current));
            }
        } else {
            current.push(c);
        }
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts
}

fn find_expr_end(src: &str, start: usize) -> Option<usize> {
    let bytes = src.as_bytes();
    let mut i = start;
    let mut quote: Option<u8> = None;
    let mut depth = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) => {
                if b == b'\\' {
                    i += 2;
                    continue;
                }
                if b == q {
                    quote = None;
                }
            }
            None => match b {
                b'\'' | b'"' => quote = Some(b),
                b'(' | b'[' => depth += 1,
                b')' | b']' => depth = depth.saturating_sub(1),
                b'}' if depth == 0 => return Some(i),
                b'{' => return None,
                _ => {}
            },
        }
        i += 1;
    }
    None
}

// ---------------------------------------------------------------- standalone line removal

#[derive(Debug, Clone)]
struct LineText {
    text: String,
    id: usize,
}

#[derive(Debug, Clone)]
enum TNode {
    Text(LineText),
    Expr(Expr),
    Comment,
    Let {
        name: String,
        expr: Expr,
    },
    LetEnd,
    If {
        branches: Vec<(Option<Expr>, Vec<TNode>)>,
    },
    For {
        var: String,
        iter: Expr,
        body: Vec<TNode>,
    },
    Include {
        name: String,
        args: Vec<(String, Expr)>,
    },
}

#[derive(Debug, Clone)]
enum LineTok {
    Text(usize),
    Expr,
    Marker,
    Comment,
}

fn split_line_segments(s: &str, next_id: &mut usize, texts: &mut Vec<String>) -> Vec<TNode> {
    let mut out = Vec::new();
    let mut start = 0usize;
    while let Some(rel) = s[start..].find('\n') {
        let end = start + rel + 1;
        let seg = &s[start..end];
        let id = *next_id;
        *next_id += 1;
        texts.push(seg.to_string());
        out.push(TNode::Text(LineText {
            text: seg.to_string(),
            id,
        }));
        start = end;
    }
    if start < s.len() {
        let seg = &s[start..];
        let id = *next_id;
        *next_id += 1;
        texts.push(seg.to_string());
        out.push(TNode::Text(LineText {
            text: seg.to_string(),
            id,
        }));
    }
    out
}

fn nodes_to_tnodes(nodes: Vec<Node>, next_id: &mut usize, texts: &mut Vec<String>) -> Vec<TNode> {
    let mut out = Vec::new();
    for node in nodes {
        match node {
            Node::Text(s) => out.extend(split_line_segments(&s, next_id, texts)),
            Node::Expr(e) => out.push(TNode::Expr(e)),
            Node::Comment => out.push(TNode::Comment),
            Node::Let { name, expr } => out.push(TNode::Let { name, expr }),
            Node::LetEnd => out.push(TNode::LetEnd),
            Node::If { branches } => out.push(TNode::If {
                branches: branches
                    .into_iter()
                    .map(|(cond, body)| (cond, nodes_to_tnodes(body, next_id, texts)))
                    .collect(),
            }),
            Node::For { var, iter, body } => out.push(TNode::For {
                var,
                iter,
                body: nodes_to_tnodes(body, next_id, texts),
            }),
            Node::Include { name, args } => out.push(TNode::Include { name, args }),
        }
    }
    out
}

fn collect_line_tokens(nodes: &[TNode], cur: &mut Vec<LineTok>, lines: &mut Vec<Vec<LineTok>>) {
    for node in nodes {
        match node {
            TNode::Text(lt) => {
                cur.push(LineTok::Text(lt.id));
                if lt.text.ends_with('\n') {
                    lines.push(std::mem::take(cur));
                }
            }
            TNode::Expr(_) => cur.push(LineTok::Expr),
            TNode::Comment => cur.push(LineTok::Comment),
            TNode::Let { .. } | TNode::LetEnd | TNode::Include { .. } => {
                // A section node is simulated on the line of its start and end tag.
                cur.push(LineTok::Marker);
                cur.push(LineTok::Marker);
            }
            TNode::If { branches } => {
                cur.push(LineTok::Marker);
                for (_, body) in branches {
                    cur.push(LineTok::Marker);
                    collect_line_tokens(body, cur, lines);
                    cur.push(LineTok::Marker);
                }
                cur.push(LineTok::Marker);
            }
            TNode::For { body, .. } => {
                cur.push(LineTok::Marker);
                cur.push(LineTok::Marker);
                collect_line_tokens(body, cur, lines);
                cur.push(LineTok::Marker);
                cur.push(LineTok::Marker);
            }
        }
    }
}

fn tnodes_to_nodes(nodes: Vec<TNode>, removed: &std::collections::HashSet<usize>) -> Vec<Node> {
    let mut out = Vec::new();
    for node in nodes {
        match node {
            TNode::Text(lt) => {
                if !removed.contains(&lt.id) && !lt.text.is_empty() {
                    out.push(Node::Text(lt.text));
                }
            }
            TNode::Expr(e) => out.push(Node::Expr(e)),
            TNode::Comment | TNode::LetEnd => {}
            TNode::Let { name, expr } => out.push(Node::Let { name, expr }),
            TNode::If { branches } => out.push(Node::If {
                branches: branches
                    .into_iter()
                    .map(|(cond, body)| (cond, tnodes_to_nodes(body, removed)))
                    .collect(),
            }),
            TNode::For { var, iter, body } => out.push(Node::For {
                var,
                iter,
                body: tnodes_to_nodes(body, removed),
            }),
            TNode::Include { name, args } => out.push(Node::Include { name, args }),
        }
    }
    out
}

/// Port of Qute's `Parser.readLines` + `isStandalone` + `optimizeNodes`
/// (`removeStandaloneLines=true`): a line containing no output expressions and
/// at least one section/comment marker, whose text nodes are all whitespace, has
/// its text/newline nodes removed while section structure nodes are kept.
fn remove_standalone_lines(nodes: Vec<Node>) -> Vec<Node> {
    let mut next_id = 0usize;
    let mut texts: Vec<String> = Vec::new();
    let tnodes = nodes_to_tnodes(nodes, &mut next_id, &mut texts);
    let mut lines: Vec<Vec<LineTok>> = Vec::new();
    let mut cur: Vec<LineTok> = Vec::new();
    collect_line_tokens(&tnodes, &mut cur, &mut lines);
    if !cur.is_empty() {
        lines.push(cur);
    }
    let mut removed: std::collections::HashSet<usize> = std::collections::HashSet::new();
    for line in &lines {
        let has_marker = line
            .iter()
            .any(|t| matches!(t, LineTok::Marker | LineTok::Comment));
        if !has_marker || line.iter().any(|t| matches!(t, LineTok::Expr)) {
            continue;
        }
        let blank = line.iter().all(|t| match t {
            LineTok::Text(id) => texts[*id].chars().all(char::is_whitespace),
            _ => true,
        });
        if blank {
            for tok in line {
                if let LineTok::Text(id) = tok {
                    removed.insert(*id);
                }
            }
        }
    }
    tnodes_to_nodes(tnodes, &removed)
}

// ---------------------------------------------------------------- expression parser

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Ident(String),
    Num(f64),
    Str(String),
    Op(&'static str),
}

fn tokenize(src: &str) -> Result<Vec<Tok>, String> {
    let mut out = Vec::new();
    let chars: Vec<char> = src.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c == '\'' || c == '"' {
            let quote = c;
            i += 1;
            let mut s = String::new();
            while i < chars.len() && chars[i] != quote {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    i += 1;
                    let esc = chars[i];
                    s.push(match esc {
                        'n' => '\n',
                        't' => '\t',
                        other => other,
                    });
                } else {
                    s.push(chars[i]);
                }
                i += 1;
            }
            if i >= chars.len() {
                return Err(format!("unterminated string in expression: {src}"));
            }
            i += 1;
            out.push(Tok::Str(s));
            continue;
        }
        if c.is_ascii_digit() {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '.') {
                i += 1;
            }
            let num_src: String = chars[start..i].iter().collect();
            let n = num_src
                .parse::<f64>()
                .map_err(|_| format!("bad number {num_src}"))?;
            out.push(Tok::Num(n));
            continue;
        }
        if c.is_alphabetic() || c == '_' || c == '$' {
            let start = i;
            while i < chars.len()
                && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == '$')
            {
                i += 1;
            }
            let ident: String = chars[start..i].iter().collect();
            match ident.as_str() {
                "and" => out.push(Tok::Op("&&")),
                "or" => out.push(Tok::Op("||")),
                _ => out.push(Tok::Ident(ident)),
            }
            continue;
        }
        // operators (longest first); build the 2-char lookahead from chars so
        // non-ASCII identifiers cannot put a byte slice inside a UTF-8 char.
        let rest: String = chars[i..chars.len().min(i + 3)].iter().collect();
        let two: String = rest.chars().take(2).collect();
        let op2 = match two.as_str() {
            "?:" => Some("?:"),
            "?." => Some("?."),
            "==" => Some("=="),
            "!=" => Some("!="),
            ">=" => Some(">="),
            "<=" => Some("<="),
            "&&" => Some("&&"),
            "||" => Some("||"),
            _ => None,
        };
        if let Some(op) = op2 {
            out.push(Tok::Op(op));
            i += 2;
            continue;
        }
        let op1 = match c {
            '?' => Some("?"),
            ':' => Some(":"),
            '.' => Some("."),
            ',' => Some(","),
            '(' => Some("("),
            ')' => Some(")"),
            '[' => Some("["),
            ']' => Some("]"),
            '!' => Some("!"),
            '>' => Some(">"),
            '<' => Some("<"),
            '+' => Some("+"),
            '-' => Some("-"),
            '*' => Some("*"),
            '/' => Some("/"),
            '=' => Some("="),
            _ => None,
        };
        match op1 {
            Some(op) => {
                out.push(Tok::Op(op));
                i += 1;
            }
            None => return Err(format!("unexpected character '{c}' in expression: {src}")),
        }
    }
    Ok(out)
}

struct ExprParser {
    toks: Vec<Tok>,
    pos: usize,
}

fn parse_expr(src: &str) -> Result<Expr, String> {
    let toks = tokenize(src)?;
    let mut p = ExprParser { toks, pos: 0 };
    let e = p.parse_elvis()?;
    if p.pos < p.toks.len() {
        return Err(format!("trailing tokens in expression: {src}"));
    }
    Ok(e)
}

impl ExprParser {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }
    fn peek_op(&self, op: &str) -> bool {
        matches!(self.peek(), Some(Tok::Op(o)) if *o == op)
    }
    fn eat_op(&mut self, op: &str) -> bool {
        if self.peek_op(op) {
            self.pos += 1;
            true
        } else {
            false
        }
    }
    fn expect_op(&mut self, op: &str) -> Result<(), String> {
        if self.eat_op(op) {
            Ok(())
        } else {
            Err(format!("expected '{op}' in expression"))
        }
    }

    fn parse_elvis(&mut self) -> Result<Expr, String> {
        let left = self.parse_ternary_cond()?;
        if self.eat_op("?:") {
            let right = self.parse_elvis()?;
            return Ok(Expr::Elvis {
                left: Box::new(left),
                right: Box::new(right),
            });
        }
        Ok(left)
    }

    fn parse_ternary_cond(&mut self) -> Result<Expr, String> {
        let cond = self.parse_or()?;
        if self.eat_op("?") {
            let then = self.parse_elvis()?;
            self.expect_op(":")?;
            let otherwise = self.parse_elvis()?;
            return Ok(Expr::Ternary {
                cond: Box::new(cond),
                then: Box::new(then),
                otherwise: Box::new(otherwise),
            });
        }
        Ok(cond)
    }

    fn parse_or(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_and()?;
        while self.eat_op("||") {
            let right = self.parse_and()?;
            left = Expr::Binary {
                op: BinOp::Or,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_equality()?;
        while self.eat_op("&&") {
            let right = self.parse_equality()?;
            left = Expr::Binary {
                op: BinOp::And,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_equality(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_comparison()?;
        loop {
            let op = if self.eat_op("==") {
                BinOp::Eq
            } else if self.eat_op("!=") {
                BinOp::Ne
            } else {
                break;
            };
            let right = self.parse_comparison()?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_comparison(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_additive()?;
        loop {
            let op = if self.eat_op(">=") {
                BinOp::Ge
            } else if self.eat_op("<=") {
                BinOp::Le
            } else if self.eat_op(">") {
                BinOp::Gt
            } else if self.eat_op("<") {
                BinOp::Lt
            } else {
                break;
            };
            let right = self.parse_additive()?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_additive(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_multiplicative()?;
        loop {
            let op = if self.eat_op("+") {
                BinOp::Add
            } else if self.eat_op("-") {
                BinOp::Sub
            } else {
                break;
            };
            let right = self.parse_multiplicative()?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_multiplicative(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_unary()?;
        loop {
            let op = if self.eat_op("*") {
                BinOp::Mul
            } else if self.eat_op("/") {
                BinOp::Div
            } else {
                break;
            };
            let right = self.parse_unary()?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<Expr, String> {
        if self.eat_op("!") {
            let inner = self.parse_unary()?;
            return Ok(Expr::Not(Box::new(inner)));
        }
        if self.eat_op("-") {
            let inner = self.parse_unary()?;
            return Ok(Expr::Neg(Box::new(inner)));
        }
        self.parse_postfix()
    }

    fn parse_args(&mut self) -> Result<Vec<Expr>, String> {
        let mut args = Vec::new();
        if self.eat_op(")") {
            return Ok(args);
        }
        loop {
            args.push(self.parse_elvis()?);
            if self.eat_op(",") {
                continue;
            }
            self.expect_op(")")?;
            break;
        }
        Ok(args)
    }

    fn parse_postfix(&mut self) -> Result<Expr, String> {
        let mut base = self.parse_primary()?;
        loop {
            if self.eat_op(".") || self.eat_op("?.") {
                let safe = matches!(self.toks.get(self.pos.wrapping_sub(1)), Some(Tok::Op("?.")));
                let Some(Tok::Ident(name)) = self.peek().cloned() else {
                    return Err("expected property name after '.'".to_string());
                };
                self.pos += 1;
                if self.eat_op("(") {
                    let args = self.parse_args()?;
                    base = Expr::MethodCall {
                        base: Box::new(base),
                        name,
                        args,
                        safe,
                    };
                } else {
                    base = Expr::Prop {
                        base: Box::new(base),
                        name,
                        safe,
                    };
                }
            } else if self.eat_op("[") {
                let index = self.parse_elvis()?;
                self.expect_op("]")?;
                base = Expr::Index {
                    base: Box::new(base),
                    index: Box::new(index),
                    safe: false,
                };
            } else {
                break;
            }
        }
        Ok(base)
    }

    fn parse_primary(&mut self) -> Result<Expr, String> {
        let Some(tok) = self.peek().cloned() else {
            return Err("unexpected end of expression".to_string());
        };
        self.pos += 1;
        match tok {
            Tok::Num(n) => Ok(Expr::Num(n)),
            Tok::Str(s) => Ok(Expr::Str(s)),
            Tok::Ident(name) => match name.as_str() {
                "true" => Ok(Expr::Bool(true)),
                "false" => Ok(Expr::Bool(false)),
                "null" => Ok(Expr::Null),
                _ => Ok(Expr::Ident(name)),
            },
            Tok::Op("(") => {
                let e = self.parse_elvis()?;
                self.expect_op(")")?;
                Ok(e)
            }
            Tok::Op(op) => Err(format!("unexpected operator '{op}' in expression")),
        }
    }
}

// ---------------------------------------------------------------- evaluator / renderer

struct RenderCtx {
    scopes: Vec<HashMap<String, Value>>,
}

impl RenderCtx {
    fn new(root: &Value) -> Self {
        let mut map = HashMap::new();
        if let Value::Object(obj) = root {
            for (k, v) in obj {
                map.insert(k.clone(), v.clone());
            }
        }
        Self { scopes: vec![map] }
    }

    fn get(&self, name: &str) -> Option<Value> {
        for scope in self.scopes.iter().rev() {
            if let Some(v) = scope.get(name) {
                return Some(v.clone());
            }
        }
        // Template extension functions passed as `.data("formatDate", fn)`.
        if matches!(
            name,
            "formatDuration"
                | "formatDate"
                | "artworkUrl"
                | "formatDateTime"
                | "formatDateTimeISO"
                | "getProfileInitials"
                | "json"
        ) {
            return Some(Value::String(name.to_string()));
        }
        None
    }

    fn set_local(&mut self, name: &str, value: Value) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(name.to_string(), value);
        }
    }
}

type RenderResult = Result<(), String>;

fn render_nodes_into(
    nodes: &[Node],
    ctx: &mut RenderCtx,
    engine: &TemplateEngine,
    out: &mut String,
) -> RenderResult {
    for node in nodes {
        match node {
            Node::Text(t) => out.push_str(t),
            Node::Expr(e) => {
                let v = eval(e, ctx);
                check_missing(&v)?;
                if let Value::Object(map) = &v
                    && let Some(raw) = map.get("__safe").and_then(Value::as_str)
                {
                    out.push_str(raw);
                } else {
                    out.push_str(&escape_html(&display_value(&v)));
                }
            }
            Node::Let { name, expr } => {
                let v = eval(expr, ctx);
                check_missing(&v)?;
                ctx.set_local(name, v);
            }
            Node::If { branches } => {
                let mut matched = false;
                for (cond, body) in branches {
                    let take = match cond {
                        Some(c) => {
                            let v = eval(c, ctx);
                            check_missing(&v)?;
                            truthy(&v)
                        }
                        None => true,
                    };
                    if take {
                        render_nodes_into(body, ctx, engine, out)?;
                        matched = true;
                        break;
                    }
                }
                let _ = matched;
            }
            Node::For { var, iter, body } => {
                let list = eval(iter, ctx);
                check_missing(&list)?;
                let items: Vec<Value> = match list {
                    Value::Array(arr) => arr,
                    Value::Null => Vec::new(),
                    Value::Object(ref obj) => {
                        if let Some(v) = obj.get("__list") {
                            v.as_array().cloned().unwrap_or_default()
                        } else {
                            // Iterating a map yields Map.Entry-like `{key, value}` values.
                            obj.iter()
                                .filter(|(k, _)| !k.starts_with("__"))
                                .map(|(k, v)| serde_json::json!({ "key": k, "value": v }))
                                .collect()
                        }
                    }
                    other => vec![other],
                };
                let len = items.len();
                let mut scope = HashMap::new();
                for (i, item) in items.into_iter().enumerate() {
                    scope.insert(var.clone(), item);
                    scope.insert(format!("{var}_index"), Value::from(i));
                    scope.insert(format!("{var}_count"), Value::from(i + 1));
                    scope.insert(format!("{var}_hasNext"), Value::Bool(i + 1 < len));
                    scope.insert(format!("{var}_isLast"), Value::Bool(i + 1 == len));
                    scope.insert(format!("{var}_isFirst"), Value::Bool(i == 0));
                    // Quarkus Qute resolves the bare loop metadata `count` in
                    // detailsFragment.html as the zero-based iteration index
                    // (`{#if count < 6}` renders six cast members).
                    scope.insert("count".to_string(), Value::from(i));
                    let item_for_it = scope.get(var).cloned().unwrap_or(Value::Null);
                    scope.insert("it".to_string(), item_for_it);
                    scope.insert("it_index".to_string(), Value::from(i));
                    scope.insert("it_count".to_string(), Value::from(i + 1));
                    scope.insert("it_hasNext".to_string(), Value::Bool(i + 1 < len));
                    ctx.scopes.push(scope.clone());
                    let res = render_nodes_into(body, ctx, engine, out);
                    ctx.scopes.pop();
                    res?;
                }
            }
            Node::Comment | Node::LetEnd => {}
            Node::Include { name, args } => {
                let mut root = root_from_scopes(ctx);
                if !args.is_empty()
                    && let Value::Object(map) = &mut root
                {
                    for (key, expr) in args {
                        let v = eval(expr, ctx);
                        check_missing(&v)?;
                        map.insert(key.clone(), v);
                    }
                }
                let rendered = engine.render(name, &root)?;
                out.push_str(&rendered);
            }
        }
    }
    Ok(())
}

/// Flatten the current scope stack into the value passed to an included template.
fn root_from_scopes(ctx: &RenderCtx) -> Value {
    let mut map = serde_json::Map::new();
    for scope in &ctx.scopes {
        for (k, v) in scope {
            map.insert(k.clone(), v.clone());
        }
    }
    Value::Object(map)
}

fn display_value(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else {
                let f = n.as_f64().unwrap_or(0.0);
                // Java `Double.toString(0.0)` -> "0.0" (resumeTime and other
                // double fields are rendered directly by Qute templates).
                if f.is_finite() && f.fract() == 0.0 {
                    format!("{f:.1}")
                } else {
                    format!("{f}")
                }
            }
        }
        Value::String(s) => s.clone(),
        // Java Qute renders collections/maps via their toString() when output
        // directly (e.g. `{infoSection.cast}` -> `[actor1, actor2]`).
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(|v| match v {
                    Value::Null => "null".to_string(),
                    other => display_value(other),
                })
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .filter(|(k, _)| !k.starts_with("__"))
                .map(|(k, v)| format!("{k}={}", display_value(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty() && !s.eq_ignore_ascii_case("false"),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => {
            if let Some(c) = o.get("__count").and_then(Value::as_i64) {
                c > 0
            } else {
                o.keys().any(|k| !k.starts_with("__"))
            }
        }
    }
}

fn as_number(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

fn missing_value(name: &str) -> Value {
    serde_json::json!({ "__missing": name })
}

fn is_missing_value(v: &Value) -> bool {
    v.as_object().is_some_and(|o| o.contains_key("__missing"))
}

fn check_missing(v: &Value) -> RenderResult {
    if let Some(name) = v
        .as_object()
        .and_then(|o| o.get("__missing"))
        .and_then(Value::as_str)
    {
        return Err(format!("Key \"{name}\" not found in the template data map"));
    }
    Ok(())
}

fn eval(expr: &Expr, ctx: &RenderCtx) -> Value {
    match expr {
        Expr::Null => Value::Null,
        Expr::Bool(b) => Value::Bool(*b),
        Expr::Num(n) => {
            if n.fract() == 0.0 && n.abs() < 9.0e15 {
                Value::from(*n as i64)
            } else {
                serde_json::Number::from_f64(*n)
                    .map(Value::Number)
                    .unwrap_or(Value::Null)
            }
        }
        Expr::Str(s) => Value::String(s.clone()),
        Expr::Ident(name) if name == "this" => root_from_scopes(ctx),
        Expr::Ident(name) => ctx.get(name).unwrap_or_else(|| missing_value(name)),
        Expr::Prop { base, name, safe } => {
            // Qute resolves `this` to the current context object, so
            // `{this.profileId}` reads the root `profileId` data key.
            if let Expr::Ident(ident) = base.as_ref()
                && ident == "this"
            {
                return ctx.get(name).unwrap_or_else(|| missing_value(name));
            }
            let b = eval(base, ctx);
            if is_missing_value(&b) {
                return b;
            }
            if b.is_null() && *safe {
                return Value::Null;
            }
            get_prop(&b, name)
        }
        Expr::MethodCall {
            base,
            name,
            args,
            safe,
        } => {
            let b = eval(base, ctx);
            if is_missing_value(&b) {
                return b;
            }
            if b.is_null() && *safe {
                return Value::Null;
            }
            let mut evaluated: Vec<Value> = Vec::with_capacity(args.len());
            for a in args {
                let v = eval(a, ctx);
                if is_missing_value(&v) {
                    return v;
                }
                evaluated.push(v);
            }
            call_method(&b, name, &evaluated, ctx)
        }
        Expr::Index { base, index, safe } => {
            let b = eval(base, ctx);
            if is_missing_value(&b) {
                return b;
            }
            if b.is_null() && *safe {
                return Value::Null;
            }
            let idx = eval(index, ctx);
            if is_missing_value(&idx) {
                return idx;
            }
            match (&b, &idx) {
                (Value::Array(arr), _) => idx
                    .as_i64()
                    .and_then(|i| arr.get(i.max(0) as usize).cloned())
                    .unwrap_or(Value::Null),
                (Value::Object(obj), Value::String(k)) => {
                    obj.get(k).cloned().unwrap_or(Value::Null)
                }
                _ => Value::Null,
            }
        }
        Expr::Not(inner) => {
            let v = eval(inner, ctx);
            if is_missing_value(&v) {
                v
            } else {
                Value::Bool(!truthy(&v))
            }
        }
        Expr::Neg(inner) => {
            let v = eval(inner, ctx);
            if is_missing_value(&v) {
                return v;
            }
            as_number(&v)
                .map(|n| {
                    serde_json::Number::from_f64(-n)
                        .map(Value::Number)
                        .unwrap_or(Value::Null)
                })
                .unwrap_or(Value::Null)
        }
        Expr::Elvis { left, right } => {
            let l = eval(left, ctx);
            // Qute's `?:` elvis falls back when the left side resolves to null
            // (or a not-found property in strict mode). Empty strings/0/false
            // are non-null values and kept as-is.
            if matches!(l, Value::Null) || is_missing_value(&l) {
                eval(right, ctx)
            } else {
                l
            }
        }
        Expr::Ternary {
            cond,
            then,
            otherwise,
        } => {
            let c = eval(cond, ctx);
            if is_missing_value(&c) {
                return c;
            }
            if truthy(&c) {
                eval(then, ctx)
            } else {
                eval(otherwise, ctx)
            }
        }
        Expr::Binary { op, left, right } => match op {
            BinOp::Or => {
                let l = eval(left, ctx);
                if is_missing_value(&l) || truthy(&l) {
                    l
                } else {
                    eval(right, ctx)
                }
            }
            BinOp::And => {
                let l = eval(left, ctx);
                if is_missing_value(&l) || !truthy(&l) {
                    l
                } else {
                    eval(right, ctx)
                }
            }
            _ => {
                let l = eval(left, ctx);
                if is_missing_value(&l) {
                    return l;
                }
                let r = eval(right, ctx);
                if is_missing_value(&r) {
                    return r;
                }
                eval_binary(*op, &l, &r)
            }
        },
    }
}

fn get_prop(value: &Value, name: &str) -> Value {
    // Qute `.safe` / `.raw`: mark any value for unescaped output.
    if matches!(name, "safe" | "raw") {
        return serde_json::json!({ "__safe": display_value(value) });
    }
    match value {
        Value::Object(obj) => {
            if let Some(v) = obj.get(name) {
                return v.clone();
            }
            let visible_len = obj.keys().filter(|k| !k.starts_with("__")).count();
            let count = obj
                .get("__count")
                .and_then(Value::as_i64)
                .unwrap_or(visible_len as i64);
            match name {
                "size" | "length" => Value::from(count),
                "isEmpty" | "empty" => Value::Bool(count == 0),
                "entrySet" => Value::Array(
                    obj.iter()
                        .filter(|(k, _)| !k.starts_with("__"))
                        .map(|(k, v)| serde_json::json!({ "key": k, "value": v }))
                        .collect(),
                ),
                "keySet" | "keys" => Value::Array(
                    obj.keys()
                        .filter(|k| !k.starts_with("__"))
                        .map(|k| Value::String(k.clone()))
                        .collect(),
                ),
                "values" => Value::Array(
                    obj.iter()
                        .filter(|(k, _)| !k.starts_with("__"))
                        .map(|(_, v)| v.clone())
                        .collect(),
                ),
                _ => Value::Null,
            }
        }
        Value::Array(arr) => match name {
            "size" | "length" => Value::from(arr.len()),
            "isEmpty" | "empty" => Value::Bool(arr.is_empty()),
            "first" => arr.first().cloned().unwrap_or(Value::Null),
            "last" => arr.last().cloned().unwrap_or(Value::Null),
            _ => Value::Null,
        },
        Value::String(s) => match name {
            "size" | "length" => Value::from(s.chars().count()),
            "isEmpty" | "empty" => Value::Bool(s.is_empty()),
            "isBlank" => Value::Bool(s.trim().is_empty()),
            _ => Value::Null,
        },
        Value::Null => Value::Null,
        _ => Value::Null,
    }
}

fn visible_object_len(o: &serde_json::Map<String, Value>) -> i64 {
    o.get("__count")
        .and_then(Value::as_i64)
        .unwrap_or_else(|| o.keys().filter(|k| !k.starts_with("__")).count() as i64)
}

fn parse_dt_naive(s: &str) -> Option<chrono::NaiveDateTime> {
    let s = s.trim();
    if let Ok(d) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some(d.naive_utc());
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, fmt) {
            return Some(dt);
        }
    }
    if let Ok(d) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return d.and_hms_opt(0, 0, 0);
    }
    None
}

fn format_java_datetime(s: &str) -> String {
    use chrono::{Datelike, Timelike};
    let Some(dt) = parse_dt_naive(s) else {
        return String::new();
    };
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let month = MONTHS[(dt.month0() as usize).min(11)];
    let hour24 = dt.hour();
    let hour12 = match hour24 % 12 {
        0 => 12,
        h => h,
    };
    let ampm = if hour24 < 12 { "AM" } else { "PM" };
    format!(
        "{month} {}, {} {hour12}:{:02} {ampm}",
        dt.day(),
        dt.year(),
        dt.minute()
    )
}

fn call_method(base: &Value, name: &str, args: &[Value], ctx: &RenderCtx) -> Value {
    match name {
        "apply" => {
            let arg = args.first().cloned().unwrap_or(Value::Null);
            match base.as_str().unwrap_or("") {
                "getProfileInitials" => {
                    let key = display_value(&arg);
                    let initials = ctx
                        .get("__profileInitials")
                        .and_then(|v| v.get(&key).and_then(Value::as_str).map(str::to_string))
                        .unwrap_or_else(|| "?".to_string());
                    Value::String(initials)
                }
                "json" => {
                    Value::String(serde_json::to_string(&arg).unwrap_or_else(|_| "{}".to_string()))
                }
                "formatDateTime" => {
                    if arg.is_null() {
                        Value::String(String::new())
                    } else {
                        Value::String(format_java_datetime(&display_value(&arg)))
                    }
                }
                "formatDateTimeISO" => {
                    if arg.is_null() {
                        Value::String(String::new())
                    } else {
                        match parse_dt_naive(&display_value(&arg)) {
                            Some(dt) => Value::String(
                                dt.and_utc()
                                    .to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
                            ),
                            None => Value::String(String::new()),
                        }
                    }
                }
                "formatDuration" => {
                    let seconds = as_number(&arg).unwrap_or(0.0) as i64;
                    let m = seconds / 60;
                    let s = seconds % 60;
                    Value::String(format!("{m}:{s:02}"))
                }
                "formatDate" => match &arg {
                    Value::Null => Value::String("Unknown".to_string()),
                    Value::String(s) => {
                        if s.len() >= 10
                            && s.as_bytes().get(4) == Some(&b'-')
                            && s.as_bytes().get(7) == Some(&b'-')
                            && s.is_char_boundary(10)
                        {
                            Value::String(s[..10].to_string())
                        } else {
                            Value::String(s.clone())
                        }
                    }
                    other => Value::String(display_value(other)),
                },
                "artworkUrl" => {
                    if arg.is_null() {
                        Value::String("/logo.png".to_string())
                    } else {
                        Value::String(format!("/api/music/stream/artwork/{}", display_value(&arg)))
                    }
                }
                _ => Value::Null,
            }
        }
        "size" => match base {
            Value::Array(a) => Value::from(a.len()),
            Value::String(s) => Value::from(s.chars().count()),
            Value::Object(o) => Value::from(visible_object_len(o)),
            _ => Value::from(0),
        },
        "isEmpty" | "empty" => match base {
            Value::Array(a) => Value::Bool(a.is_empty()),
            Value::String(s) => Value::Bool(s.is_empty()),
            Value::Object(o) => Value::Bool(visible_object_len(o) == 0),
            Value::Null => Value::Bool(true),
            _ => Value::Bool(false),
        },
        "isBlank" => match base {
            Value::String(s) => Value::Bool(s.trim().is_empty()),
            Value::Null => Value::Bool(true),
            _ => Value::Bool(display_value(base).trim().is_empty()),
        },
        "substring" => {
            let s = display_value(base);
            let chars: Vec<char> = s.chars().collect();
            let start = args.first().and_then(Value::as_i64).unwrap_or(0).max(0) as usize;
            let end = args
                .get(1)
                .and_then(Value::as_i64)
                .map(|e| e.max(0) as usize)
                .unwrap_or(chars.len())
                .min(chars.len());
            let start = start.min(chars.len());
            if start >= end {
                Value::String(String::new())
            } else {
                Value::String(chars[start..end].iter().collect())
            }
        }
        "get" => {
            let idx = args.first().cloned().unwrap_or(Value::Null);
            match base {
                Value::Array(a) => idx
                    .as_i64()
                    .and_then(|i| a.get(i.max(0) as usize).cloned())
                    .unwrap_or(Value::Null),
                Value::Object(o) => idx
                    .as_str()
                    .and_then(|k| o.get(k).cloned())
                    .unwrap_or(Value::Null),
                _ => Value::Null,
            }
        }
        "contains" => {
            let needle = args.first().cloned().unwrap_or(Value::Null);
            match base {
                Value::Array(a) => Value::Bool(a.iter().any(|v| loose_eq(v, &needle))),
                Value::String(s) => Value::Bool(s.contains(&display_value(&needle))),
                _ => Value::Bool(false),
            }
        }
        "replace" => {
            let from = display_value(&args.first().cloned().unwrap_or(Value::Null));
            let to = display_value(&args.get(1).cloned().unwrap_or(Value::Null));
            Value::String(display_value(base).replace(&from, &to))
        }
        "toString" => Value::String(display_value(base)),
        "toLowerCase" => Value::String(display_value(base).to_lowercase()),
        "toUpperCase" => Value::String(display_value(base).to_uppercase()),
        "trim" => Value::String(display_value(base).trim().to_string()),
        "startsWith" => Value::Bool(display_value(base).starts_with(&display_value(
            &args.first().cloned().unwrap_or(Value::Null),
        ))),
        "endsWith" => Value::Bool(display_value(base).ends_with(&display_value(
            &args.first().cloned().unwrap_or(Value::Null),
        ))),
        _ => Value::Null,
    }
}

fn loose_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Null, _) | (_, Value::Null) => false,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Bool(x), _) | (_, Value::Bool(x)) => truthy(a) == *x && truthy(b) == *x,
        _ => {
            if let (Some(x), Some(y)) = (as_number(a), as_number(b)) {
                return (x - y).abs() < f64::EPSILON;
            }
            display_value(a) == display_value(b)
        }
    }
}

fn eval_binary(op: BinOp, l: &Value, r: &Value) -> Value {
    match op {
        BinOp::Eq => Value::Bool(loose_eq(l, r)),
        BinOp::Ne => Value::Bool(!loose_eq(l, r)),
        BinOp::Gt | BinOp::Lt | BinOp::Ge | BinOp::Le => {
            let ord = match (as_number(l), as_number(r)) {
                (Some(x), Some(y)) => x.partial_cmp(&y),
                _ => Some(display_value(l).cmp(&display_value(r))),
            };
            let result = match op {
                BinOp::Gt => matches!(ord, Some(Ordering::Greater)),
                BinOp::Lt => matches!(ord, Some(Ordering::Less)),
                BinOp::Ge => matches!(ord, Some(Ordering::Greater | Ordering::Equal)),
                BinOp::Le => matches!(ord, Some(Ordering::Less | Ordering::Equal)),
                _ => false,
            };
            Value::Bool(result)
        }
        BinOp::Add => match (l, r) {
            (Value::String(_), _) | (_, Value::String(_)) => {
                Value::String(format!("{}{}", display_value(l), display_value(r)))
            }
            _ => {
                let (Some(x), Some(y)) = (as_number(l), as_number(r)) else {
                    return Value::Null;
                };
                let n = x + y;
                if n.fract() == 0.0 && n.abs() < 9.0e15 {
                    Value::from(n as i64)
                } else {
                    serde_json::Number::from_f64(n)
                        .map(Value::Number)
                        .unwrap_or(Value::Null)
                }
            }
        },
        BinOp::Sub | BinOp::Mul | BinOp::Div => {
            let (Some(x), Some(y)) = (as_number(l), as_number(r)) else {
                return Value::Null;
            };
            let n = match op {
                BinOp::Sub => x - y,
                BinOp::Mul => x * y,
                BinOp::Div => {
                    if y == 0.0 {
                        return Value::Null;
                    }
                    x / y
                }
                _ => unreachable!(),
            };
            if n.fract() == 0.0 && n.abs() < 9.0e15 {
                Value::from(n as i64)
            } else {
                serde_json::Number::from_f64(n)
                    .map(Value::Number)
                    .unwrap_or(Value::Null)
            }
        }
        _ => Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn engine() -> TemplateEngine {
        TemplateEngine::new(
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/templates"),
        )
    }

    #[test]
    fn renders_if_for_and_expressions() {
        let src = "{#for s in songs}<div class=\"{#if s.isFlac}is-flac{/if}\" style=\"--i: {s_index}\">{s.title ?: \"Unknown Title\"} - {formatDuration.apply(s.durationSeconds)}</div>{/for}{#if songs.isEmpty}none{#else if songs.size > 1}many{#else}one{/if}";
        let ctx = json!({
            "songs": [
                {"title": "Hello & <World>", "isFlac": true, "durationSeconds": 125},
                {"title": null, "isFlac": false, "durationSeconds": 5}
            ]
        });
        let out = engine().render_source(src, &ctx).unwrap();
        assert!(out.contains(
            "<div class=\"is-flac\" style=\"--i: 0\">Hello &amp; &lt;World&gt; - 2:05</div>"
        ));
        assert!(out.contains("<div class=\"\" style=\"--i: 1\">Unknown Title - 0:05</div>"));
        assert!(out.ends_with("many"));
    }

    #[test]
    fn bare_loop_count_and_collection_rendering_match_qute() {
        let src = "{#for actor in cast}{#if count < 6}{actor}{#if count < 5 && count < cast.size()}, {/if}{/if}{/for}|{info.cast}";
        let ctx = json!({
            "cast": ["A", "B", "C", "D", "E", "F", "G"],
            "info": {"cast": ["A", "B"]}
        });
        let out = engine().render_source(src, &ctx).unwrap();
        assert_eq!(out, "A, B, C, D, E, F|[A, B]");
    }

    #[test]
    fn elvis_only_falls_back_for_null() {
        let ctx = json!({"empty": "", "zero": 0, "flag": false, "missing": null});
        let out = engine()
            .render_source(
                "{empty ?: 'fallback'}|{zero ?: 9}|{flag ?: true}|{missing ?: 'fallback'}",
                &ctx,
            )
            .unwrap();
        assert_eq!(out, "|0|false|fallback");
    }

    #[test]
    fn double_values_render_like_java_double_to_string() {
        let ctx = json!({"zero": 0.0, "half": 4.5, "int": 7});
        assert_eq!(
            engine().render_source("{zero}|{half}|{int}", &ctx).unwrap(),
            "0.0|4.5|7"
        );
    }

    #[test]
    fn js_template_literals_and_loose_numeric_eq() {
        // Java Qute parses `{...}` even after `$`, and `this` resolves to the
        // current context object (observed: `${this.profileId}` -> `$1`).
        let src = "x = `${this.profileId}`; {#if playlistId == 0}zero{/if} {'a': 1}";
        let ctx = json!({"playlistId": "0", "profileId": "1"});
        let out = engine().render_source(src, &ctx).unwrap();
        assert_eq!(out, "x = `$1`; zero {'a': 1}");
    }

    #[test]
    fn standalone_lines_match_quarkus_qute() {
        let src = "A\n  {#if flag}\nB\n  {/if}\nC\n";
        assert_eq!(
            engine().render_source(src, &json!({"flag": true})).unwrap(),
            "A\nB\nC\n"
        );
        // Whitespace before a block end tag belongs to the last branch; Qute's
        // standalone-line pass keeps it in the else branch only.
        let branches = "A\n  {#if flag}\n  B\n  {#else}\n  D\n  {/if}Z\nC\n";
        assert_eq!(
            engine()
                .render_source(branches, &json!({"flag": true}))
                .unwrap(),
            "A\n  B\nZ\nC\n"
        );
        assert_eq!(
            engine()
                .render_source(branches, &json!({"flag": false}))
                .unwrap(),
            "A\n  D\n  Z\nC\n"
        );
        assert_eq!(
            engine()
                .render_source("A\n  {! comment !}\nB\n", &json!({}))
                .unwrap(),
            "A\nB\n"
        );
    }

    #[test]
    fn elvis_ternary_and_count_shim() {
        let src = "{p.songs?.size() ?: 0}|{p.isGlobal ? 'lock' : 'unlock'}|{p.originalLink ? 'Original: ' + p.originalLink : ''}";
        let ctx = json!({"p": {"songs": {"__count": 3}, "isGlobal": false, "originalLink": null}});
        let out = engine().render_source(src, &ctx).unwrap();
        assert_eq!(out, "3|unlock|");
    }

    #[tokio::test]
    async fn real_queue_fragment_renders() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/templates");
        let engine = TemplateEngine::preload(dir).await.unwrap();
        for name in [
            "playlistFragment",
            "playlistView",
            "playlistTableBodyFragment",
            "mobilePlaylistTableBodyFragment",
            "mobileSongItemsFragment",
            "queueFragment",
            "addToPlaylistDialog",
            "searchSuggestionsFragment",
            "searchResultsView",
            "allSongsFragment",
            "historyFragment",
            "mobilePlaylistFragment",
            "mobileQueueFragment",
            "mobileQueueItemsFragment",
            "songDetailFragment",
            "albumArtistFragment",
            "albumFragment",
            "mobileHistoryFragment",
            "mobileHistoryItemsFragment",
            "mobileAlbumGridFragment",
            "mobileAlbumItemsFragment",
            "mobileGenreGridFragment",
            "mobileGenreItemsFragment",
            "mobileGenreGroupGridFragment",
            "mobileGenreFamilyHeaderFragment",
            "mobileGenreFamilySongsFragment",
            "mobilePlaylistGridFragment",
            "mobilePlaylistItemsFragment",
        ] {
            assert!(engine.has(name), "music template {name} failed to parse");
        }
        let ctx = json!({
            "queue": [{"song": {"id": 5, "title": "T", "artist": "A", "isFlac": false}, "index": 0}],
            "currentSong": {"id": 5},
            "totalPages": 1,
            "currentPage": 1,
            "pageNumbers": [1],
            "profileId": 1
        });
        let out = engine.render("queueFragment", &ctx).unwrap();
        assert!(out.contains("current-song-row"));
        assert!(out.contains("data-queue-index=\"0\""));
    }
    #[tokio::test]
    async fn boolean_keywords_escapes_include_args_and_map_helpers() {
        let engine = TemplateEngine::preload(
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/templates"),
        )
        .await
        .unwrap();
        let src = "onclick=\"window.switchSection('seasons', \\{encodedTitle: '{entry.encodedTitle}'\\})\"|{#if a and b}AB{/if}|{#if nope or b}OR{/if}|{#for e in map}{e.key}={e.value.size()};{/for}|{#include videoEntryFragment.html video=v external=false /}";
        let ctx = json!({
            "entry": {"encodedTitle": "Shows%2FTest"},
            "a": true,
            "b": true,
            "nope": false,
            "map": {"x": [1, 2], "y": [3]},
            "v": {
                "id": 4,
                "title": "Pilot",
                "episodeTitle": "Pilot",
                "seasonNumber": 1,
                "episodeNumber": 1,
                "watched": true,
                "watchProgressPercent": 40,
                "durationSeconds": 125
            }
        });
        let out = engine.render_source(src, &ctx).unwrap();
        assert!(out.contains("window.switchSection('seasons', {encodedTitle: 'Shows%2FTest'})"));
        assert!(out.contains("|AB|"));
        assert!(out.contains("OR"));
        assert!(out.contains("x=2;"));
        assert!(out.contains("y=1;"));
        assert!(out.contains("Pilot"));
        assert!(out.contains("2:05"));
    }

    #[test]
    fn apply_helpers_format_datetime_and_initials() {
        let engine = engine();
        let src = "{formatDateTime.apply('2026-12-15T08:45:12.345')}|{formatDateTimeISO.apply('2026-12-15T08:45:12.345')}|{getProfileInitials.apply(7)}|{getProfileInitials.apply(99)}|{name.substring(0, 3)}|{win.replace('\\\\', '/')}";
        let ctx = json!({ "__profileInitials": { "7": "JD" }, "name": "abcdef", "win": "C:\\Media\\Film.mkv" });
        let out = engine.render_source(src, &ctx).unwrap();
        assert_eq!(
            out,
            "Dec 15, 2026 8:45 AM|2026-12-15T08:45:12.345Z|JD|?|abc|C:/Media/Film.mkv"
        );
    }

    #[test]
    fn safe_output_and_is_blank_helper() {
        let engine = engine();
        let ctx = json!({
            "raw": "<b>&\"x\"</b>",
            "blank": "  \t ",
            "filled": " x ",
            "missing": null
        });
        let out = engine
            .render_source(
                "{raw}|{raw.safe}|{blank.isBlank()}|{filled.isBlank()}|{missing.isBlank()}",
                &ctx,
            )
            .unwrap();
        assert_eq!(
            out,
            "&lt;b&gt;&amp;&quot;x&quot;&lt;/b&gt;|<b>&\"x\"</b>|true|false|true"
        );
        // Qute strict rendering: an unknown data key on an output expression
        // is a render error (unless `?:` handles it), not an empty value.
        assert!(engine.render_source("x {missing}", &json!({})).is_err());
        assert_eq!(
            engine
                .render_source("x {missing ?: 'fallback'}", &json!({}))
                .unwrap(),
            "x fallback"
        );
    }

    #[tokio::test]
    async fn video_ui_templates_preload() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/templates");
        let engine = TemplateEngine::preload(dir).await.unwrap();
        for name in [
            "movieListContent.html",
            "movieItemsFragment.html",
            "seriesListContent.html",
            "seriesItemsFragment.html",
            "seasonListContent.html",
            "episodeListContent.html",
            "folderEpisodesContent.html",
            "videoEntryFragment.html",
            "videoHistoryFragment.html",
            "historyItemsFragment.html",
            "videoWatchlistFragment.html",
            "watchlistItemsFragment.html",
            "detailsFragment.html",
            "optimizedHeroFragment.html",
            "subtitleTrackSelector.html",
            "subtitleSettingsComponent.html",
            "suggestionFragment.html",
            "adminSuggestionsFragment.html",
            "requestsFragment.html",
            "now-playing.html",
            "now-playing-carousel.html",
            "adminVideoHistoryFragment.html",
            "adminHistoryItemsFragment.html",
            "liveChannelFragment.html",
            "playbackFragment.html",
            "playbackFragmentCinema.html",
            "collectionListContent.html",
            "collectionItemsFragment.html",
            "collectionEntriesContent.html",
            "editVideoFragment.html",
            "manageFragment.html",
            "optimizeFragment.html",
            "seriesEpisodesFragment.html",
            "needsAttentionFragment.html",
            "externalVideoFragment.html",
        ] {
            assert!(engine.has(name), "template failed to parse: {name}");
        }
    }

    #[test]
    fn tokenizer_rejects_multibyte_operator_without_panic() {
        assert!(tokenize("1 €").is_err());
        assert!(parse_expr("1 €").is_err());
    }
}
