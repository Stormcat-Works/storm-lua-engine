//! Lua parsing into the syntax arena, with optional source positions.

// Canonical Lua parser。Phase 0〜1で最終TS版と構造parityを確立済み。

use std::fmt;

use crate::ast::{Ast, IfArm, Node, NodeId, SymbolId, TableField};
use crate::lexer::{LexError, Lexer, TokenKind};

/// A syntactic failure after successful tokenization.
#[derive(Debug)]
pub struct ParseError(pub String);

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl std::error::Error for ParseError {}

/// An identifier occurrence within a parsed node, not an interned symbol.
/// Repeated spellings and shadowed bindings have independent source positions.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum NameSite {
    /// A standalone name expression.
    Reference,
    /// A local declaration or loop binding, in declaration order.
    Binding(u32),
    /// An explicit function parameter, in declaration order (no implicit self).
    Parameter(u32),
    /// An identifier key of a named table field, indexed among all fields.
    Field(u32),
    /// A dot field or colon method name written as an identifier.
    Member,
    /// A goto target or label declaration.
    Label,
}

/// NodeId → (line, col) の位置サイドテーブル。AST 本体（`Ast`）は無位置のまま持たせない。
///
/// **有効範囲はパース直後の AST のみ**。最適化パスはノードを新規 push するため、
/// パス通過後は NodeId の対応が崩れる — 再マッピング・世代管理はここでは実装しない(YAGNI)。
/// パース時の診断と由来情報の初期範囲。最適化後のASTへ無更新で流用しない。
#[derive(Debug, Clone, Default)]
pub struct NodePositions {
    /// index = NodeId。
    positions: Vec<(u32, u32)>,
    spans: Vec<Option<(usize, usize)>>,
    names: Vec<((NodeId, NameSite), (usize, usize))>,
}

impl NodePositions {
    pub(crate) fn name_spans(
        &self,
    ) -> impl Iterator<Item = ((NodeId, NameSite), (usize, usize))> + '_ {
        self.names.iter().copied()
    }

    /// Inclusive/exclusive UTF-8 byte span of a parsed node, valid only on this AST.
    /// A declaration's Function child starts at `(`; a function expression also
    /// includes its `function` keyword. Empty blocks have an empty span.
    pub fn span(&self, id: NodeId) -> Option<(usize, usize)> {
        self.spans.get(id as usize).copied().flatten()
    }
    /// Exact source span of one identifier occurrence inside this parsed node.
    /// Implicit names (such as a method's self argument) have no source occurrence.
    pub fn name_span(&self, id: NodeId, site: NameSite) -> Option<(usize, usize)> {
        self.names
            .binary_search_by_key(&(id, site), |(key, _)| *key)
            .ok()
            .map(|index| self.names[index].1)
    }
    /// Return the one-based line and byte-column for a parsed node, or None for an unknown ID.
    pub fn get(&self, id: NodeId) -> Option<(u32, u32)> {
        self.positions.get(id as usize).copied()
    }
}

// Retain one input buffer rather than allocating each token spelling and then
// cloning punctuation during parsing. Ranges come only from our lexer and stay
// valid for this immutable buffer. The public Parser still owns its input.
#[derive(Clone, Copy, Debug)]
struct ParserToken {
    k: TokenKind,
    p: usize,
    end: usize,
    line: u32,
    col: u32,
}
impl ParserToken {
    fn text<'a>(&self, source: &'a str) -> &'a str {
        &source[self.p..self.end]
    }
}

impl crate::provenance::SeedToken for ParserToken {
    fn position(&self) -> usize {
        self.p
    }
    fn end(&self) -> usize {
        self.end
    }
    fn spelling_is(&self, text: &str, expected: &str) -> Option<bool> {
        text.get(self.p..self.end)
            .map(|spelling| spelling == expected)
    }
}

/// Parser state and the arena it constructs from a source chunk.
pub struct Parser {
    recursion_depth: usize,
    source: Box<str>,
    ts: Vec<ParserToken>,
    i: usize,
    ast: Ast,
    capture_positions: bool,
    capture_ranges: bool,
    positions: Vec<(u32, u32)>,
    spans: Vec<Option<(usize, usize)>>,
    names: Vec<((NodeId, NameSite), (usize, usize))>,
}

const STOPS_END: &[&str] = &["end"];
const STOPS_UNTIL: &[&str] = &["until"];
const STOPS_IF: &[&str] = &["elseif", "else", "end"];

fn bin_prec(v: &str) -> Option<(u32, u32)> {
    Some(match v {
        "or" => (1, 2),
        "and" => (2, 3),
        "<" | ">" | "<=" | ">=" | "~=" | "==" => (3, 4),
        "|" => (4, 5),
        "~" => (5, 6),
        "&" => (6, 7),
        "<<" | ">>" => (7, 8),
        ".." => (9, 8),
        "+" | "-" => (10, 11),
        "*" | "/" | "//" | "%" => (11, 12),
        "^" => (14, 13),
        _ => return None,
    })
}

fn is_unary(v: &str) -> bool {
    matches!(v, "not" | "#" | "-" | "~")
}

impl Parser {
    /// Tokenize the source and prepare an empty parser arena.
    pub fn new(source: &str) -> Result<Self, LexError> {
        let mut lexer = Lexer::new(source);
        let mut ts = Vec::new();
        loop {
            let t = lexer.next_borrowed()?;
            ts.push(ParserToken {
                k: t.k,
                p: t.p,
                end: t.p + t.v.len(),
                line: t.line,
                col: t.col,
            });
            if t.k == TokenKind::Eof {
                break;
            }
        }
        Ok(Self {
            recursion_depth: 0,
            source: source.into(),
            ts,
            i: 0,
            ast: Ast::new(),
            capture_positions: false,
            capture_ranges: false,
            positions: Vec::new(),
            spans: Vec::new(),
            names: Vec::new(),
        })
    }

    /// 位置サイドテーブルを記録するモードで parser を構築する。既定の `new` は
    /// 記録コストを一切払わない（`parse_source` のホットパス — search.rs の
    /// 再パース検証等 — に影響を与えないため）。
    pub fn new_capturing_positions(source: &str) -> Result<Self, LexError> {
        let mut parser = Self::new(source)?;
        let token_count = parser.ts.len();
        parser.capture_positions = true;
        parser.capture_ranges = true;
        parser.positions.reserve(token_count / 2);
        parser.spans.reserve(token_count / 2);
        parser.names.reserve(token_count / 3);
        Ok(parser)
    }

    /// Take ownership of the arena after parsing.
    pub fn into_ast(self) -> Ast {
        self.ast
    }

    /// Take the parsed arena and its optional position side table.
    pub fn into_ast_with_positions(mut self) -> (Ast, NodePositions) {
        if !self.names.is_empty() {
            // Preserve BTreeMap::insert last-write-wins semantics on any
            // duplicate (NodeId, NameSite) key while producing ascending order.
            self.names.reverse();
            self.names.sort_by_key(|(key, _)| *key);
            self.names.dedup_by_key(|(key, _)| *key);
        }
        (
            self.ast,
            NodePositions {
                positions: self.positions,
                spans: self.spans,
                names: self.names,
            },
        )
    }

    /// ノード構築ヘルパー。`capture_positions` が有効な場合のみ位置を記録する。
    /// `Ast::push` は Parser 経由でのみ呼ばれる（パス実行はここを通らない）ため、
    /// 記録漏れがなければ `self.positions` は常に `self.ast.nodes` と同じ長さで揃う。
    fn mark(&mut self, id: NodeId, line: u32, col: u32, start: usize) {
        if !self.capture_positions {
            return;
        }
        debug_assert_eq!(
            self.positions.len() as u32,
            id,
            "position side table out of sync with NodeId"
        );
        self.positions.push((line, col));
        self.span_from(id, start);
    }

    fn span_from(&mut self, id: NodeId, start: usize) {
        if self.capture_ranges {
            let end = self.i.checked_sub(1).map_or(start, |i| self.ts[i].end);
            self.spans.resize(self.ast.nodes.len(), None);
            self.spans[id as usize] = Some((start, end.max(start)));
        }
    }

    fn mark_name(&mut self, id: NodeId, site: NameSite, token: usize) {
        if self.capture_ranges {
            let token = &self.ts[token];
            debug_assert_eq!(token.k, TokenKind::Id);
            self.names.push(((id, site), (token.p, token.end)));
        }
    }

    fn record_name_token(&self, tokens: &mut Vec<usize>) {
        if self.capture_ranges {
            tokens.push(self.i);
        }
    }

    fn cur(&self) -> &ParserToken {
        &self.ts[self.i]
    }
    fn cur_v(&self) -> &str {
        self.ts[self.i].text(&self.source)
    }
    fn cur_k(&self) -> TokenKind {
        self.ts[self.i].k
    }
    fn at(&self, v: Option<&str>, k: Option<TokenKind>) -> bool {
        let t = &self.ts[self.i];
        v.is_none_or(|vv| t.text(&self.source) == vv) && k.is_none_or(|kk| t.k == kk)
    }
    fn identifier(&mut self) -> Result<SymbolId, ParseError> {
        if self.cur_k() != TokenKind::Id {
            let token = self.cur();
            return Err(ParseError(format!(
                "expected identifier, got {} at {}:{}",
                token.text(&self.source),
                token.line,
                token.col
            )));
        }
        let token = self.pop(None)?;
        let text = token.text(&self.source);
        Ok(self.ast.strings.intern(text))
    }
    fn pop(&mut self, v: Option<&str>) -> Result<ParserToken, ParseError> {
        let t = self.ts[self.i];
        if let Some(vv) = v {
            if t.text(&self.source) != vv {
                return Err(ParseError(format!(
                    "expected {}, got {} at {}:{}",
                    vv,
                    t.text(&self.source),
                    t.line,
                    t.col
                )));
            }
        }
        self.i += 1;
        Ok(t)
    }
    fn accept(&mut self, v: &str) -> bool {
        if self.cur_v() == v {
            self.i += 1;
            return true;
        }
        false
    }

    fn block(&mut self, stops: &[&str]) -> Result<NodeId, ParseError> {
        if self.recursion_depth >= 128 {
            return Err(ParseError(
                "source nesting exceeds parser limit (128)".into(),
            ));
        }
        self.recursion_depth += 1;
        let result = self.block_inner(stops);
        self.recursion_depth -= 1;
        result
    }

    fn block_inner(&mut self, stops: &[&str]) -> Result<NodeId, ParseError> {
        let (line, col) = (self.cur().line, self.cur().col);
        let start = self.cur().p;
        let mut ss = Vec::new();
        loop {
            if self.cur_k() == TokenKind::Eof {
                break;
            }
            if stops.contains(&self.cur_v()) {
                break;
            }
            if self.accept(";") {
                continue;
            }
            let statement = self.stat()?;
            let is_return = matches!(self.ast.node(statement), Node::Return(_));
            ss.push(statement);
            if is_return {
                // PUC Lua 5.3 grammar: `block ::= {stat} [retstat]`
                // `return` must be the final statement of a block (its own optional
                // single `;` was already consumed by `stat()`).
                if self.cur_k() == TokenKind::Eof || stops.contains(&self.cur_v()) {
                    break;
                }
                let token = self.cur();
                return Err(ParseError(format!(
                    "unexpected '{}' after return at {}:{}",
                    token.text(&self.source),
                    token.line,
                    token.col
                )));
            }
        }
        let id = self.ast.block(ss);
        self.mark(id, line, col, start);
        Ok(id)
    }

    fn stat(&mut self) -> Result<NodeId, ParseError> {
        let (line, col) = (self.cur().line, self.cur().col);
        let start = self.cur().p;
        if self.accept("break") {
            let id = self.ast.break_();
            self.mark(id, line, col, start);
            return Ok(id);
        }
        if self.accept("goto") {
            let token = self.i;
            let name = self.identifier()?;
            let id = self.ast.goto_id(name);
            self.mark(id, line, col, start);
            self.mark_name(id, NameSite::Label, token);
            return Ok(id);
        }
        if self.accept("::") {
            let token = self.i;
            let name = self.identifier()?;
            self.pop(Some("::"))?;
            let id = self.ast.label_id(name);
            self.mark(id, line, col, start);
            self.mark_name(id, NameSite::Label, token);
            return Ok(id);
        }
        if self.accept("do") {
            let b = self.block(STOPS_END)?;
            self.pop(Some("end"))?;
            let id = self.ast.do_(b);
            self.mark(id, line, col, start);
            return Ok(id);
        }
        if self.accept("while") {
            let e = self.expr()?;
            self.pop(Some("do"))?;
            let b = self.block(STOPS_END)?;
            self.pop(Some("end"))?;
            let id = self.ast.while_(e, b);
            self.mark(id, line, col, start);
            return Ok(id);
        }
        if self.accept("repeat") {
            let b = self.block(STOPS_UNTIL)?;
            self.pop(Some("until"))?;
            let e = self.expr()?;
            let id = self.ast.repeat(b, e);
            self.mark(id, line, col, start);
            return Ok(id);
        }
        if self.accept("if") {
            let mut arms = Vec::new();
            let mut e = self.expr()?;
            self.pop(Some("then"))?;
            arms.push(IfArm {
                cond: e,
                body: self.block(STOPS_IF)?,
            });
            while self.accept("elseif") {
                e = self.expr()?;
                self.pop(Some("then"))?;
                arms.push(IfArm {
                    cond: e,
                    body: self.block(STOPS_IF)?,
                });
            }
            let eb = if self.accept("else") {
                Some(self.block(STOPS_END)?)
            } else {
                None
            };
            self.pop(Some("end"))?;
            let id = self.ast.if_(arms, eb);
            self.mark(id, line, col, start);
            return Ok(id);
        }
        if self.accept("for") {
            let mut name_tokens = Vec::new();
            self.record_name_token(&mut name_tokens);
            let name = self.identifier()?;
            if self.accept("=") {
                let a = self.expr()?;
                self.pop(Some(","))?;
                let b = self.expr()?;
                let c = if self.accept(",") {
                    Some(self.expr()?)
                } else {
                    None
                };
                self.pop(Some("do"))?;
                let body = self.block(STOPS_END)?;
                self.pop(Some("end"))?;
                let id = self.ast.fornum_id(name, a, b, c, body);
                self.mark(id, line, col, start);
                for (index, token) in name_tokens.into_iter().enumerate() {
                    self.mark_name(id, NameSite::Binding(index as u32), token);
                }
                return Ok(id);
            }
            let mut names = vec![name];
            while self.accept(",") {
                self.record_name_token(&mut name_tokens);
                names.push(self.identifier()?);
            }
            self.pop(Some("in"))?;
            let es = self.expr_list()?;
            self.pop(Some("do"))?;
            let body = self.block(STOPS_END)?;
            self.pop(Some("end"))?;
            let id = self.ast.forin_ids(names, es, body);
            self.mark(id, line, col, start);
            for (index, token) in name_tokens.into_iter().enumerate() {
                self.mark_name(id, NameSite::Binding(index as u32), token);
            }
            return Ok(id);
        }
        if self.accept("function") {
            let target = self.func_name()?;
            let fn_ = self.func_body()?;
            let id = self.ast.funcstat(target, fn_);
            self.mark(id, line, col, start);
            return Ok(id);
        }
        if self.accept("local") {
            if self.accept("function") {
                let token = self.i;
                let name = self.identifier()?;
                let fn_ = self.func_body()?;
                let id = self.ast.localfunc_id(name, fn_);
                self.mark(id, line, col, start);
                self.mark_name(id, NameSite::Binding(0), token);
                return Ok(id);
            }
            let mut name_tokens = Vec::new();
            self.record_name_token(&mut name_tokens);
            let mut names = vec![self.identifier()?];
            while self.accept(",") {
                self.record_name_token(&mut name_tokens);
                names.push(self.identifier()?);
            }
            let es = if self.accept("=") {
                self.expr_list()?
            } else {
                Vec::new()
            };
            let id = self.ast.local_ids(names, es);
            self.mark(id, line, col, start);
            for (index, token) in name_tokens.into_iter().enumerate() {
                self.mark_name(id, NameSite::Binding(index as u32), token);
            }
            return Ok(id);
        }
        if self.accept("return") {
            let next_v = self.cur_v();
            let es = if ["end", "else", "elseif", "until", ";"].contains(&next_v)
                || self.cur_k() == TokenKind::Eof
            {
                Vec::new()
            } else {
                self.expr_list()?
            };
            self.accept(";");
            let id = self.ast.ret(es);
            self.mark(id, line, col, start);
            return Ok(id);
        }
        let first = self.prefix_exp()?;
        if self.ast.node(first).is_call() {
            let id = self.ast.callstat(first);
            self.mark(id, line, col, start);
            return Ok(id);
        }
        let mut vs = vec![first];
        while self.accept(",") {
            vs.push(self.prefix_exp()?);
        }
        self.pop(Some("="))?;
        // 代入先は文法上の var（名前か Index 連鎖）でなければならない。
        // 括弧式 `(x)` や呼出し `f()` を代入先として受理すると、参照
        // 判定が拒否する文を代替判定が通してしまう（T10）。括弧で包ま
        // れた base への Index（`(t).x`）は正当な var であり、対象は
        // 最外のノード形状だけで判定する。
        for target in &vs {
            if !matches!(self.ast.node(*target), Node::Name(_) | Node::Index(..)) {
                return Err(ParseError(format!(
                    "invalid assignment target at {}:{}",
                    line, col
                )));
            }
        }
        let es = self.expr_list()?;
        let id = self.ast.assign(vs, es);
        self.mark(id, line, col, start);
        Ok(id)
    }

    fn func_name(&mut self) -> Result<NodeId, ParseError> {
        let (line, col) = (self.cur().line, self.cur().col);
        let start = self.cur().p;
        let token = self.i;
        let name = self.identifier()?;
        let mut e = self.ast.name_id(name);
        self.mark(e, line, col, start);
        self.mark_name(e, NameSite::Reference, token);
        while self.accept(".") {
            let (line, col) = (self.cur().line, self.cur().col);
            let token = self.i;
            let key_start = self.cur().p;
            let name = self.identifier()?;
            let key = self.dot_key(name);
            self.mark(key, line, col, key_start);
            self.mark_name(key, NameSite::Member, token);
            e = self.ast.index(e, key, true);
            self.mark(e, line, col, start);
        }
        if self.accept(":") {
            let (line, col) = (self.cur().line, self.cur().col);
            let token = self.i;
            let name = self.identifier()?;
            e = self.ast.methodname_id(e, name);
            self.mark(e, line, col, start);
            self.mark_name(e, NameSite::Member, token);
        }
        Ok(e)
    }

    fn func_body(&mut self) -> Result<NodeId, ParseError> {
        let (line, col) = (self.cur().line, self.cur().col);
        let start = self.cur().p;
        self.pop(Some("("))?;
        let mut ps: Vec<SymbolId> = Vec::new();
        let mut parameter_tokens = Vec::new();
        let mut variadic = false;
        if !self.accept(")") {
            if self.accept("...") {
                variadic = true;
                self.pop(Some(")"))?;
            } else {
                self.record_name_token(&mut parameter_tokens);
                ps.push(self.identifier()?);
                loop {
                    if !self.accept(",") {
                        break;
                    }
                    if self.accept("...") {
                        variadic = true;
                        break;
                    }
                    self.record_name_token(&mut parameter_tokens);
                    ps.push(self.identifier()?);
                }
                self.pop(Some(")"))?;
            }
        }
        let b = self.block(STOPS_END)?;
        self.pop(Some("end"))?;
        let id = self.ast.function_ids(ps, variadic, b);
        self.mark(id, line, col, start);
        for (index, token) in parameter_tokens.into_iter().enumerate() {
            self.mark_name(id, NameSite::Parameter(index as u32), token);
        }
        Ok(id)
    }

    fn expr_list(&mut self) -> Result<Vec<NodeId>, ParseError> {
        let mut out = vec![self.expr()?];
        while self.accept(",") {
            out.push(self.expr()?);
        }
        Ok(out)
    }

    fn expr(&mut self) -> Result<NodeId, ParseError> {
        self.expr_min(0)
    }

    fn expr_min(&mut self, minp: u32) -> Result<NodeId, ParseError> {
        if self.recursion_depth >= 128 {
            return Err(ParseError(
                "source nesting exceeds parser limit (128)".into(),
            ));
        }
        self.recursion_depth += 1;
        let result = self.expr_min_inner(minp);
        self.recursion_depth -= 1;
        result
    }

    fn expr_min_inner(&mut self, minp: u32) -> Result<NodeId, ParseError> {
        let tok = self.ts[self.i];
        let mut left: NodeId;
        if is_unary(tok.text(&self.source)) {
            self.pop(None)?;
            let e = self.expr_min(12)?;
            left = self.ast.un(tok.text(&self.source), e);
            self.mark(left, tok.line, tok.col, tok.p);
        } else if self.accept("nil") {
            left = self.ast.nil();
            self.mark(left, tok.line, tok.col, tok.p);
        } else if self.accept("true") {
            left = self.ast.bool_(true);
            self.mark(left, tok.line, tok.col, tok.p);
        } else if self.accept("false") {
            left = self.ast.bool_(false);
            self.mark(left, tok.line, tok.col, tok.p);
        } else if self.accept("...") {
            left = self.ast.vararg();
            self.mark(left, tok.line, tok.col, tok.p);
        } else if tok.k == TokenKind::Num {
            self.pop(None)?;
            left = self.ast.num(tok.text(&self.source));
            self.mark(left, tok.line, tok.col, tok.p);
        } else if tok.k == TokenKind::Str {
            self.pop(None)?;
            left = self.ast.str(tok.text(&self.source));
            self.mark(left, tok.line, tok.col, tok.p);
        } else if self.accept("function") {
            left = self.func_body()?;
            self.span_from(left, tok.p);
        } else if self.at(Some("{"), None) {
            left = self.table()?;
        } else {
            left = self.prefix_exp()?;
        }
        while let Some((lp, rp)) = bin_prec(self.cur_v()) {
            if lp < minp {
                break;
            }
            let op_tok = *self.cur();
            self.pop(None)?;
            let r = self.expr_min(rp)?;
            left = self.ast.bin(op_tok.text(&self.source), left, r);
            self.mark(left, op_tok.line, op_tok.col, tok.p);
        }
        Ok(left)
    }

    fn table(&mut self) -> Result<NodeId, ParseError> {
        let (line, col) = (self.cur().line, self.cur().col);
        let start = self.cur().p;
        self.pop(Some("{"))?;
        let mut fs: Vec<TableField> = Vec::new();
        let mut field_tokens = Vec::new();
        loop {
            if self.accept("}") {
                break;
            }
            if self.accept("[") {
                let k = self.expr()?;
                self.pop(Some("]"))?;
                self.pop(Some("="))?;
                let v = self.expr()?;
                fs.push(TableField::KVar(k, v));
            } else if self.cur_k() == TokenKind::Id
                && self
                    .ts
                    .get(self.i + 1)
                    .is_some_and(|t| t.text(&self.source) == "=")
            {
                if self.capture_ranges {
                    field_tokens.push((fs.len(), self.i));
                }
                let k = self.identifier()?;
                self.pop(Some("="))?;
                let v = self.expr()?;
                fs.push(TableField::Name(k, v));
            } else {
                let v = self.expr()?;
                fs.push(TableField::Arr(v));
            }
            if !(self.accept(",") || self.accept(";")) {
                self.pop(Some("}"))?;
                break;
            }
            if self.accept("}") {
                break;
            }
        }
        let id = self.ast.table(fs);
        self.mark(id, line, col, start);
        for (index, token) in field_tokens {
            self.mark_name(id, NameSite::Field(index as u32), token);
        }
        Ok(id)
    }

    fn prefix_exp(&mut self) -> Result<NodeId, ParseError> {
        let (line0, col0) = (self.cur().line, self.cur().col);
        let start = self.cur().p;
        let mut e: NodeId;
        if self.at(None, Some(TokenKind::Id)) {
            let token = self.i;
            let name = self.identifier()?;
            e = self.ast.name_id(name);
            self.mark(e, line0, col0, start);
            self.mark_name(e, NameSite::Reference, token);
        } else if self.accept("(") {
            let inner = self.expr()?;
            e = self.ast.paren(inner);
            self.pop(Some(")"))?;
            self.mark(e, line0, col0, start);
        } else {
            let t = self.cur();
            return Err(ParseError(format!(
                "expected expression at {}:{}, got {}",
                t.line,
                t.col,
                t.text(&self.source)
            )));
        }
        loop {
            let (line, col) = (self.cur().line, self.cur().col);
            if self.accept("[") {
                let key = self.expr()?;
                self.pop(Some("]"))?;
                e = self.ast.index(e, key, false);
                self.mark(e, line, col, start);
            } else if self.accept(".") {
                let token = self.i;
                let key_start = self.cur().p;
                let name = self.identifier()?;
                let key = self.dot_key(name);
                self.mark(key, line, col, key_start);
                self.mark_name(key, NameSite::Member, token);
                e = self.ast.index(e, key, true);
                self.mark(e, line, col, start);
            } else if self.accept(":") {
                let token = self.i;
                let method_sym = self.identifier()?;
                let args = self.args()?;
                e = self.ast.call(e, args, Some(method_sym));
                self.mark(e, line, col, start);
                self.mark_name(e, NameSite::Member, token);
            } else if self.at(Some("("), None)
                || self.at(Some("{"), None)
                || self.at(None, Some(TokenKind::Str))
            {
                let args = self.args()?;
                e = self.ast.call(e, args, None);
                self.mark(e, line, col, start);
            } else {
                break;
            }
        }
        Ok(e)
    }

    fn args(&mut self) -> Result<Vec<NodeId>, ParseError> {
        if self.accept("(") {
            if self.accept(")") {
                return Ok(Vec::new());
            }
            let es = self.expr_list()?;
            self.pop(Some(")"))?;
            return Ok(es);
        }
        if self.at(Some("{"), None) {
            return Ok(vec![self.table()?]);
        }
        let tok = *self.cur();
        if tok.k == TokenKind::Str {
            self.pop(None)?;
            let s = self.ast.str(tok.text(&self.source));
            self.mark(s, tok.line, tok.col, tok.p);
            return Ok(vec![s]);
        }
        Err(ParseError(format!(
            "function arguments expected at {}:{}, got {}",
            tok.line,
            tok.col,
            tok.text(&self.source)
        )))
    }

    /// Parse a complete chunk and return the root block ID.
    pub fn parse(&mut self) -> Result<NodeId, ParseError> {
        let root = self.block(&[])?;
        if self.cur_k() != TokenKind::Eof {
            return Err(ParseError("trailing input".to_string()));
        }
        let mut pending = vec![(root, 0usize)];
        while let Some((node, depth)) = pending.pop() {
            if depth > 256 {
                return Err(ParseError(
                    "syntax tree nesting exceeds parser limit (256)".into(),
                ));
            }
            crate::ast_utils::for_each_child(&self.ast, node, &mut |child| {
                pending.push((child, depth + 1))
            });
        }
        Ok(root)
    }
    /// ドットキー `"name"` を Str ノード化する。短い識別子（128バイト以下）は
    /// 引用符付き形をスタックバッファ上で組み立てて Arc 化するため、
    /// `quote_lua` の一時 String 確保が不要になる。長い識別子は従来経路へ fallback する。
    fn dot_key(&mut self, name: SymbolId) -> NodeId {
        let s = self.ast.strings.get(name);
        if s.len() + 2 <= 130 {
            let mut buf = [0u8; 130];
            buf[0] = b'"';
            buf[1..1 + s.len()].copy_from_slice(s.as_bytes());
            buf[1 + s.len()] = b'"';
            // `s` は &str のためバッファ内容は必ず有効な UTF-8 だが、万一の場合は従来経路へ
            // fallback する（expect は repo の clippy 設定で禁止されているため使わない）。
            match std::str::from_utf8(&buf[..s.len() + 2]) {
                Ok(quoted) => self.ast.str(quoted),
                Err(_) => {
                    let quoted = quote_lua(self.ast.strings.get(name));
                    self.ast.str(&quoted)
                }
            }
        } else {
            let quoted = quote_lua(self.ast.strings.get(name));
            self.ast.str(&quoted)
        }
    }
}

/// quoteLua = JSON.stringify 相当。引数は Lua 識別子（ASCII）のみなので `"name"` 形式で一致する。
fn quote_lua(name: &str) -> String {
    format!("\"{}\"", name)
}

/// Parse one Lua source chunk without collecting diagnostic positions.
pub fn parse_source(source: &str) -> Result<(Ast, NodeId), ParserError> {
    let mut parser = Parser::new(source).map_err(ParserError::Lex)?;
    let root = parser.parse().map_err(ParserError::Parse)?;
    Ok((parser.into_ast(), root))
}

/// `parse_source` に加えて位置サイドテーブル（NodeId → line/col）を返す。
/// パース時の診断と由来情報の初期範囲。最適化後のASTへ無更新で流用しない。`compile()` のホットパスは
/// 記録コストなしの `parse_source` のまま変えない。
pub fn parse_source_with_positions(
    source: &str,
) -> Result<(Ast, NodeId, NodePositions), ParserError> {
    let mut parser = Parser::new_capturing_positions(source).map_err(ParserError::Lex)?;
    let root = parser.parse().map_err(ParserError::Parse)?;
    let (ast, positions) = parser.into_ast_with_positions();
    Ok((ast, root, positions))
}

/// Parse the same AST while recording only diagnostic line/byte-column points.
/// Name and expression byte spans are intentionally absent; use the full
/// position/origin parser for source maps or exact-range tooling.
pub fn parse_source_with_diagnostic_positions(
    source: &str,
) -> Result<(Ast, NodeId, NodePositions), ParserError> {
    let mut parser = Parser::new(source).map_err(ParserError::Lex)?;
    parser.capture_positions = true;
    let root = parser.parse().map_err(ParserError::Parse)?;
    let (ast, positions) = parser.into_ast_with_positions();
    Ok((ast, root, positions))
}

/// Parse and initialize opt-in origins. The source name is a label, not a filesystem path.
/// Origin tables follow candidate clones and are invalidated by unannotated writes.
pub fn parse_source_with_origins(name: &str, source: &str) -> Result<(Ast, NodeId), String> {
    parse_source_with_conditional_origins(name, source, |_| true)
}

/// Parse exactly once with positions, then initialize AST origins only if the
/// caller will use AST transformations. A lexical-only path can retain its own
/// token copies without first constructing and discarding a full origin arena.
/// The predicate observes a successfully parsed immutable AST and runs once.
pub fn parse_source_with_conditional_origins(
    name: &str,
    source: &str,
    track: impl FnOnce(&Ast) -> bool,
) -> Result<(Ast, NodeId), String> {
    parse_source_with_origin_positions(name, source, track).map(|(ast, root, _)| (ast, root))
}

/// Retained lexer tokens for deferred AST origin seeding after caller gates pass.
#[doc(hidden)]
pub struct DeferredOriginSeed {
    tokens: Vec<ParserToken>,
}

impl DeferredOriginSeed {
    /// Populate AST provenance slots once the caller has verified that AST-based
    /// optimization will proceed.
    pub fn seed_into(
        self,
        ast: &mut Ast,
        positions: &NodePositions,
        name: &str,
        source: &str,
    ) -> Result<(), String> {
        let origins = crate::provenance::ArenaOrigins::seed_with_tokens(
            ast,
            positions,
            name,
            source,
            &self.tokens,
        )?;
        ast.nodes.set_provenance(origins);
        Ok(())
    }
}

/// Parse once while deferring `ArenaOrigins` construction until caller inspection
/// and legality checks succeed. When `capture_ranges_unless_env` is true and no
/// `_ENV` identifier token appears in the source, node/name spans are captured
/// for subsequent `DeferredOriginSeed::seed_into`; when `_ENV` is present, only
/// diagnostic points are recorded because lexical compilation never uses AST origins.
#[doc(hidden)]
pub fn parse_source_for_inspection(
    source: &str,
    capture_ranges_unless_env: bool,
) -> Result<(Ast, NodeId, NodePositions, DeferredOriginSeed), String> {
    let mut parser = Parser::new(source).map_err(|error| ParserError::Lex(error).to_string())?;
    let token_count = parser.ts.len();
    parser.capture_positions = true;
    parser.positions.reserve(token_count / 2);
    if capture_ranges_unless_env
        && !parser
            .ts
            .iter()
            .any(|token| token.k == TokenKind::Id && token.text(source) == "_ENV")
    {
        parser.capture_ranges = true;
        parser.spans.reserve(token_count / 2);
        parser.names.reserve(token_count / 3);
    }
    let root = parser
        .parse()
        .map_err(|error| ParserError::Parse(error).to_string())?;
    let tokens = std::mem::take(&mut parser.ts);
    let (ast, positions) = parser.into_ast_with_positions();
    Ok((ast, root, positions, DeferredOriginSeed { tokens }))
}

/// Parse once, retaining diagnostic points as well as optional source origins.
/// The returned positions refer only to this original immutable parsed arena,
/// not to later transformed nodes. This serves consumers inspecting the input
/// before transferring the same arena to the compiler.
pub fn parse_source_with_origin_positions(
    name: &str,
    source: &str,
    track: impl FnOnce(&Ast) -> bool,
) -> Result<(Ast, NodeId, NodePositions), String> {
    let mut parser = Parser::new_capturing_positions(source)
        .map_err(|error| ParserError::Lex(error).to_string())?;
    let root = parser
        .parse()
        .map_err(|error| ParserError::Parse(error).to_string())?;
    // The parser already lexed the whole source into its token stream; hand
    // those tokens to seeding instead of lexing the same text a second time.
    let tokens = std::mem::take(&mut parser.ts);
    let (mut ast, positions) = parser.into_ast_with_positions();
    if track(&ast) {
        let origins = crate::provenance::ArenaOrigins::seed_with_tokens(
            &ast, &positions, name, source, &tokens,
        )?;
        ast.nodes.set_provenance(origins);
    }
    Ok((ast, root, positions))
}

/// Distinguishes lexical and syntactic source failures.
#[derive(Debug)]
pub enum ParserError {
    /// Tokenization failed.
    Lex(LexError),
    /// The token stream is not a valid Lua chunk.
    Parse(ParseError),
}

impl fmt::Display for ParserError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParserError::Lex(e) => write!(f, "{}", e),
            ParserError::Parse(e) => write!(f, "{}", e),
        }
    }
}
impl std::error::Error for ParserError {}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod position_tests {
    use super::*;
    use crate::ast::Node;

    fn find<F: Fn(&Node) -> bool>(ast: &Ast, pred: F) -> Vec<NodeId> {
        (0..ast.nodes.len() as NodeId)
            .filter(|&id| pred(ast.node(id)))
            .collect()
    }

    /// 既定の `parse_source` は位置サイドテーブルを一切作らない
    /// (search.rs の再パース検証等ホットパスの挙動・性能を変えない)。
    #[test]
    fn parse_source_is_unaffected() {
        let source = "local a = 1\nlocal b = a + 2\n";
        let (ast, root) = parse_source(source).expect("parse ok");
        assert!(matches!(ast.node(root), Node::Block(_)));
    }

    /// 複数行にまたがるトップレベル文の位置が正確であること。
    #[test]
    fn top_level_statement_positions_span_multiple_lines() {
        let source = "local a = 1\nlocal b = 2\n";
        let (ast, _root, positions) = parse_source_with_positions(source).expect("parse ok");
        let locals = find(&ast, |n| matches!(n, Node::Local(..)));
        assert_eq!(locals.len(), 2);
        assert_eq!(positions.get(locals[0]), Some((1, 1)));
        assert_eq!(positions.get(locals[1]), Some((2, 1)));
    }

    /// 行頭(インデント)・行中の双方でノード位置が正確であること。
    #[test]
    fn statement_and_operator_positions_are_accurate_at_line_start_and_mid_line() {
        let source = "  if x > 10 then\n    y = 1\n  end\n";
        let (ast, _root, positions) = parse_source_with_positions(source).expect("parse ok");
        // if 文はインデント後の行頭 (line 1, col 3)
        let ifs = find(&ast, |n| matches!(n, Node::If(..)));
        assert_eq!(positions.get(ifs[0]), Some((1, 3)));
        // 比較演算子 `>` は行中 (line 1, col 8)
        let bins = find(&ast, |n| matches!(n, Node::Bin(op, _, _) if op == ">"));
        assert_eq!(positions.get(bins[0]), Some((1, 8)));
        // 代入文 `y = 1` はネストしたブロック内・インデント後の行頭 (line 2, col 5)
        let assigns = find(&ast, |n| matches!(n, Node::Assign(..)));
        assert_eq!(positions.get(assigns[0]), Some((2, 5)));
    }

    /// ネスト構造(関数定義の中の if)でも内側ノードの位置が正確であること。
    #[test]
    fn nested_function_and_if_positions_are_accurate() {
        let source = "function f()\n  if true then\n    return 1\n  end\nend\n";
        let (ast, _root, positions) = parse_source_with_positions(source).expect("parse ok");
        let funcstats = find(&ast, |n| matches!(n, Node::Funcstat(..)));
        assert_eq!(positions.get(funcstats[0]), Some((1, 1)));
        let ifs = find(&ast, |n| matches!(n, Node::If(..)));
        assert_eq!(positions.get(ifs[0]), Some((2, 3)));
        let rets = find(&ast, |n| matches!(n, Node::Return(..)));
        assert_eq!(positions.get(rets[0]), Some((3, 5)));
    }

    /// 未知の NodeId には位置がない(範囲外は None、パニックしない)。
    #[test]
    fn unknown_node_id_returns_none() {
        let (_ast, _root, positions) = parse_source_with_positions("x = 1\n").expect("parse ok");
        assert_eq!(positions.get(u32::MAX), None);
    }

    /// Source positions cover all nodes in a nested, synthetic program.
    #[test]
    fn side_table_covers_every_node_in_nested_program() {
        let source = "local x={a=1} function onTick() for i=1,8 do if i%2==0 then x.a=x.a+i end end output.setNumber(1,x.a) end";
        let (ast, _, positions) =
            parse_source_with_positions(source).expect("synthetic program parses");
        for id in 0..ast.nodes.len() as NodeId {
            assert!(
                positions.get(id).is_some(),
                "missing position for node {id}"
            );
        }
    }
}

#[cfg(test)]
mod identifier_tests {
    use super::parse_source;
    #[test]
    fn rejects_non_names_at_identifier_positions() {
        for source in [
            "local =",
            "local 1",
            "local function true()end",
            "function false()end",
            "function f(1)end",
            "for true=1,3 do end",
            "goto 3",
            "::true::",
            "a.3()",
            "a:3()",
        ] {
            assert!(
                parse_source(source).is_err(),
                "accepted invalid identifier: {source}"
            );
        }
    }
}

#[cfg(test)]
mod variadic_parameter_tests {
    use super::parse_source;
    #[test]
    fn variadic_only_parameters_consume_the_closing_parenthesis() {
        for source in [
            "local f=function(...)return ... end",
            "function onTick(...)end",
            "local function forward(...)return (...)end",
            "function named(first,...)return first,... end",
        ] {
            assert!(
                parse_source(source).is_ok(),
                "rejected valid variadic parameters: {source}"
            );
        }
        for source in [
            "function f(...,x)end",
            "function f(... end",
            "function f(a,...,b)end",
        ] {
            assert!(
                parse_source(source).is_err(),
                "accepted malformed variadic parameters: {source}"
            );
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod provenance_span_tests {
    use super::*;
    use crate::ast::Node;

    fn text<'a>(source: &'a str, positions: &NodePositions, id: NodeId) -> &'a str {
        let (start, end) = positions.span(id).expect("every parsed node has a span");
        &source[start..end]
    }

    fn name<'a>(source: &'a str, positions: &NodePositions, id: NodeId, site: NameSite) -> &'a str {
        let (start, end) = positions
            .name_span(id, site)
            .expect("explicit name occurrence");
        &source[start..end]
    }

    #[test]
    fn expression_spans_cover_operands_not_just_operator_points() {
        let source = "result = -(left + 2) * obj.field[3]:method(foo, '雪😀')";
        let (ast, _, positions) = parse_source_with_positions(source).unwrap();
        let mut checked = 0;
        for (i, node) in ast.nodes.iter().enumerate() {
            let id = i as NodeId;
            match node {
                Node::Bin(op, ..) if op == "+" => {
                    assert_eq!(text(source, &positions, id), "left + 2");
                    assert_eq!(
                        positions.get(id),
                        Some((1, source.find('+').unwrap() as u32 + 1))
                    );
                    checked += 1;
                }
                Node::Bin(op, ..) if op == "*" => {
                    assert_eq!(
                        text(source, &positions, id),
                        "-(left + 2) * obj.field[3]:method(foo, '雪😀')"
                    );
                    checked += 1;
                }
                Node::Paren(_) => {
                    assert_eq!(text(source, &positions, id), "(left + 2)");
                    checked += 1;
                }
                Node::Un(_, _) => {
                    assert_eq!(text(source, &positions, id), "-(left + 2)");
                    checked += 1;
                }
                Node::Call(_, _, Some(_)) => {
                    assert_eq!(
                        text(source, &positions, id),
                        "obj.field[3]:method(foo, '雪😀')"
                    );
                    assert_eq!(name(source, &positions, id, NameSite::Member), "method");
                    checked += 1;
                }
                Node::Index(_, _, dot) => {
                    assert_eq!(
                        text(source, &positions, id),
                        if *dot { "obj.field" } else { "obj.field[3]" }
                    );
                    checked += 1;
                }
                _ => {}
            }
        }
        assert_eq!(checked, 7);
    }

    #[test]
    fn each_occurrence_of_a_shared_symbol_has_its_own_span() {
        let source = "local x=1 do local x=x+1 end output.setNumber(1,x)";
        let (ast, _, positions) = parse_source_with_positions(source).unwrap();
        let mut ranges = Vec::new();
        for (i, node) in ast.nodes.iter().enumerate() {
            let id = i as NodeId;
            match node {
                Node::Local(_, _) => {
                    ranges.push(positions.name_span(id, NameSite::Binding(0)).unwrap())
                }
                Node::Name(symbol) if ast.strings.get(*symbol) == "x" => {
                    ranges.push(positions.name_span(id, NameSite::Reference).unwrap())
                }
                _ => {}
            }
        }
        ranges.sort_unstable();
        ranges.dedup();
        assert_eq!(ranges.len(), 4);
        assert_eq!(
            ranges.iter().map(|&(start, _)| start).collect::<Vec<_>>(),
            source
                .match_indices('x')
                .map(|(offset, _)| offset)
                .collect::<Vec<_>>()
        );
        for (start, end) in ranges {
            assert_eq!(&source[start..end], "x");
        }
    }

    #[test]
    fn declarations_parameters_fields_and_methods_have_named_slots() {
        let source = "local first,second=1,2\nlocal function localfn(arg,other,...)return arg end\nfunction obj.part:method(param,...) return param end\nfor index=1,2 do end\nfor key,value in pairs(values)do end\nlocal t={7,field=1,[3]=2,other=4}\n::again:: goto again\n";
        let (ast, _, positions) = parse_source_with_positions(source).unwrap();
        let mut counts = [0; 7];
        for (i, node) in ast.nodes.iter().enumerate() {
            let id = i as NodeId;
            match node {
                Node::Local(names, _) if names.len() == 2 => {
                    assert_eq!(name(source, &positions, id, NameSite::Binding(0)), "first");
                    assert_eq!(name(source, &positions, id, NameSite::Binding(1)), "second");
                    counts[0] += 1;
                }
                Node::Localfunc(_, _) => {
                    assert_eq!(
                        name(source, &positions, id, NameSite::Binding(0)),
                        "localfn"
                    );
                    counts[1] += 1;
                }
                Node::Function(params, _, _) => {
                    for (index, param) in params.iter().enumerate() {
                        assert_eq!(
                            name(source, &positions, id, NameSite::Parameter(index as u32)),
                            ast.strings.get(*param)
                        );
                    }
                    assert_eq!(
                        positions.name_span(id, NameSite::Parameter(params.len() as u32)),
                        None
                    );
                    counts[2] += 1;
                }
                Node::Methodname(_, _) => {
                    assert_eq!(name(source, &positions, id, NameSite::Member), "method");
                    counts[3] += 1;
                }
                Node::Fornum(..) => {
                    assert_eq!(name(source, &positions, id, NameSite::Binding(0)), "index");
                    counts[4] += 1;
                }
                Node::Forin(_, _, _) => {
                    assert_eq!(name(source, &positions, id, NameSite::Binding(0)), "key");
                    assert_eq!(name(source, &positions, id, NameSite::Binding(1)), "value");
                    counts[4] += 1;
                }
                Node::Table(_) => {
                    assert_eq!(name(source, &positions, id, NameSite::Field(1)), "field");
                    assert_eq!(name(source, &positions, id, NameSite::Field(3)), "other");
                    assert_eq!(positions.name_span(id, NameSite::Field(0)), None);
                    assert_eq!(positions.name_span(id, NameSite::Field(2)), None);
                    counts[5] += 1;
                }
                Node::Label(_) | Node::Goto(_) => {
                    assert_eq!(name(source, &positions, id, NameSite::Label), "again");
                    counts[6] += 1;
                }
                _ => {}
            }
        }
        assert_eq!(counts, [1, 1, 2, 1, 2, 1, 2]);
    }

    #[test]
    fn unicode_crlf_function_and_empty_blocks_stay_on_real_boundaries() {
        let source = "-- 😀雪\r\nlocal f=function(a) return '雪😀',a end\r\ndo end\r\n";
        let (ast, _, positions) = parse_source_with_positions(source).unwrap();
        let mut empty = 0;
        let mut functions = 0;
        for (i, node) in ast.nodes.iter().enumerate() {
            let (start, end) = positions.span(i as NodeId).unwrap();
            assert!(start <= end && end <= source.len());
            assert!(source.is_char_boundary(start) && source.is_char_boundary(end));
            if matches!(node, Node::Function(..)) {
                assert_eq!(&source[start..end], "function(a) return '雪😀',a end");
                functions += 1;
            }
            if matches!(node, Node::Block(statements) if statements.is_empty()) {
                assert_eq!(start, end);
                assert!(source[start..].starts_with("end"));
                empty += 1;
            }
        }
        assert_eq!((functions, empty), (1, 1));
        for source in ["", "  -- comment\r\n"] {
            let (_, root, positions) = parse_source_with_positions(source).unwrap();
            assert_eq!(positions.span(root), Some((source.len(), source.len())));
        }
    }

    #[test]
    fn tracking_does_not_change_ast_or_default_printer_and_is_opt_in() {
        for source in [
            "local a,b=1,2 return a+b",
            "function obj:m(x,...) return x,... end",
            "local t={a=1}; t.a=t['a']+1",
            "return function(...)return ... end",
        ] {
            let (ast, root) = parse_source(source).unwrap();
            let (tracked, tracked_root, positions) = parse_source_with_positions(source).unwrap();
            assert!(ast == tracked);
            assert_eq!(root, tracked_root);
            assert_eq!(positions.spans.len(), ast.nodes.len());
            for zero in [false, true] {
                assert_eq!(
                    crate::print::Printer::new(&ast, zero).output(root),
                    crate::print::Printer::new(&tracked, zero).output(root)
                );
            }
            let mut parser = Parser::new(source).unwrap();
            parser.parse().unwrap();
            let (_, omitted) = parser.into_ast_with_positions();
            assert!(
                omitted.positions.is_empty()
                    && omitted.spans.is_empty()
                    && omitted.names.is_empty()
            );
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod conditional_origin_tests {
    use super::*;
    use std::cell::Cell;
    #[test]
    fn conditional_source_tracking_uses_the_same_parse_and_complete_origins() {
        for source in [
            "",
            "-- comment",
            "local _ENV=_ENV return 2*3",
            "local text='_ENV' return text",
            "-- 雪😀\r\nfunction f(x)return x+1 end\r\n",
        ] {
            let (mut expected, root, positions) = parse_source_with_positions(source).unwrap();
            let tokens = Lexer::new(source).all_borrowed().unwrap();
            let origin = crate::provenance::ArenaOrigins::seed_with_tokens(
                &expected,
                &positions,
                "original.lua",
                source,
                &tokens,
            )
            .unwrap();
            expected.nodes.set_provenance(origin);
            let called = Cell::new(0);
            let (actual, actual_root) =
                parse_source_with_conditional_origins("original.lua", source, |ast| {
                    called.set(called.get() + 1);
                    assert!(!ast.nodes.tracks_origins());
                    true
                })
                .unwrap();
            assert_eq!(called.get(), 1);
            assert_eq!(actual_root, root);
            assert_eq!(
                serde_json::to_value(actual).unwrap(),
                serde_json::to_value(expected).unwrap()
            );
            let (plain, plain_root) = parse_source(source).unwrap();
            let (untracked, untracked_root) =
                parse_source_with_conditional_origins("original.lua", source, |_| false).unwrap();
            assert_eq!(plain_root, untracked_root);
            assert_eq!(
                serde_json::to_value(untracked).unwrap(),
                serde_json::to_value(plain).unwrap()
            );
        }
        let called = Cell::new(false);
        assert!(
            parse_source_with_conditional_origins("error.lua", "local =", |_| {
                called.set(true);
                false
            })
            .is_err()
        );
        assert!(
            !called.get(),
            "failed parses must not invoke a selection predicate"
        );
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod diagnostic_point_tests {
    use super::*;
    #[test]
    fn line_only_positions_equal_full_positions_without_collecting_unused_ranges() {
        for source in [
            "",
            "-- comment",
            "local x=1 function f(a,...)if a then return x+a else return ... end end",
            "local t={x=3,['雪']=4} function t:f(a)return self.x+a end",
            "-- 😀雪\r\nfunction onTick()debug.traceback()end\r\n",
            "for i=1,8 do local v=2 end",
        ] {
            let (expected, root, full) = parse_source_with_positions(source).unwrap();
            let (actual, actual_root, points) =
                parse_source_with_diagnostic_positions(source).unwrap();
            assert_eq!(actual_root, root);
            assert_eq!(
                serde_json::to_value(&actual).unwrap(),
                serde_json::to_value(&expected).unwrap()
            );
            for id in 0..actual.nodes.len() {
                assert_eq!(points.get(id as u32), full.get(id as u32));
            }
            assert!(points.spans.is_empty());
            assert!(points.names.is_empty());
        }
        for source in ["local =", "function f( end", "'unclosed"] {
            assert_eq!(
                parse_source_with_diagnostic_positions(source)
                    .err()
                    .unwrap()
                    .to_string(),
                parse_source_with_positions(source)
                    .err()
                    .unwrap()
                    .to_string()
            );
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod source_token_storage_tests {
    use super::*;
    #[test]
    fn range_tokens_reproduce_owned_lexer_spelling_kind_and_positions() {
        for source in [
            "",
            "-- only comment\r\n",
            "-- 😀雪\r\nlocal value=0x10;return value,'escaped\\nstring',[==[long\ntext]==]",
            "local t={a=1,[ [=[key]=] ]=2};function obj:method(x,...)return -x^2,1 .. 'a',... end",
            "\u{feff}function onTick()output.setNumber(1,2*3)end",
        ] {
            let expected = Lexer::new(source).all().unwrap();
            let parser = Parser::new(source).unwrap();
            assert_eq!(parser.ts.len(), expected.len());
            for (a, b) in parser.ts.iter().zip(&expected) {
                assert_eq!(
                    (a.k, a.text(&parser.source), a.p, a.line, a.col),
                    (b.k, b.v.as_str(), b.p, b.line, b.col)
                );
                assert_eq!(a.end, b.p + b.v.len());
            }
            let mut consumed = parser;
            for token in expected {
                let at = consumed.pop(None).unwrap();
                assert_eq!(at.text(&consumed.source), token.v);
            }
        }
    }
    #[test]
    fn parser_remains_owned_after_caller_drops_or_edits_input() {
        let mut input = String::from("local x=1;function f(v)return v+x end");
        let mut parser = Parser::new_capturing_positions(&input).unwrap();
        input.clear();
        input.push_str("local =");
        drop(input);
        let root = parser.parse().unwrap();
        let (ast, positions) = parser.into_ast_with_positions();
        assert!(matches!(ast.node(root), crate::Node::Block(_)));
        assert_eq!(
            positions.span(root),
            Some((0, "local x=1;function f(v)return v+x end".len()))
        );
        assert_eq!(
            crate::Printer::new(&ast, false).output(root),
            "local x=1 function f(v)return v+x end"
        );
    }
    #[test]
    fn lexical_errors_still_precede_syntax_errors_and_have_the_same_message() {
        for input in [
            "local = 'unterminated",
            "return [=[open",
            "local x=1 @",
            "--[=[unfinished",
        ] {
            let expected = Lexer::new(input).all().unwrap_err().to_string();
            let actual = match Parser::new(input) {
                Ok(_) => panic!("invalid lexical input accepted"),
                Err(e) => e.to_string(),
            };
            assert_eq!(actual, expected);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod audit_regression_tests {
    use super::*;
    use crate::print::Printer;

    #[test]
    fn s01_string_call_consumes_only_single_string_literal() {
        let (ast, root) = parse_source(r#"return f"a" .. "b""#).unwrap();
        let Node::Block(stmts) = ast.node(root) else {
            panic!("expected block");
        };
        let Node::Return(vals) = ast.node(stmts[0]) else {
            panic!("expected return");
        };
        let Node::Bin(op, left, right) = ast.node(vals[0]) else {
            panic!("expected binary .. at top level");
        };
        assert_eq!(op.as_str(), "..");
        assert!(matches!(ast.node(*left), Node::Call(_, args, None) if args.len() == 1));
        assert!(matches!(ast.node(*right), Node::Str(_)));

        // Method call with string literal followed by binary operator
        let (ast2, root2) = parse_source(r#"return o:m"a" .. "b""#).unwrap();
        let printed2 = Printer::new(&ast2, false).output(root2);
        let (ast2_rt, root2_rt) = parse_source(&printed2).unwrap();
        assert_eq!(Printer::new(&ast2_rt, false).output(root2_rt), printed2);

        // Parenthesized string call round-trips safely without swallowing `.. "b"`
        let (ast3, root3) = parse_source(r#"return f("a") .. "b""#).unwrap();
        let printed3 = Printer::new(&ast3, false).output(root3);
        let (ast3_rt, root3_rt) = parse_source(&printed3).unwrap();
        let Node::Block(s3) = ast3_rt.node(root3_rt) else {
            panic!("expected block");
        };
        let Node::Return(v3) = ast3_rt.node(s3[0]) else {
            panic!("expected return");
        };
        assert!(matches!(ast3_rt.node(v3[0]), Node::Bin(op, _, _) if op.as_str() == ".."));

        // Invalid method call arguments must be rejected
        assert!(parse_source("o:m 123").is_err());
        assert!(parse_source("o:m x").is_err());
    }

    #[test]
    fn s08_return_terminates_block() {
        for bad in [
            "return 1 x = 2",
            "return 1; local x = 2",
            "do return 1 local a = 2 end",
            "function f() return 1; return 2 end",
            "return 7;;",
        ] {
            assert!(
                parse_source(bad).is_err(),
                "expected ParseError for statement after return: {bad}"
            );
        }
        for good in [
            "return 1",
            "return 1;",
            "if x then return 1 else return 2 end",
            "if x then return 1; elseif y then return 2; end",
            "repeat return 1 until true",
            "do return end",
        ] {
            assert!(
                parse_source(good).is_ok(),
                "expected valid return block: {good}"
            );
        }
    }
}
