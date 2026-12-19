//! require 検出と制限チェック（設計 §3.1）。
//!
//! モジュールチャンクの**トップレベル直下の文**として書かれた次の2形式のみを認識する:
//!
//! - `local NAME = require("KEY")`
//! - `require("KEY")`
//!
//! それ以外の require 使用はすべて診断化する（式の一部 → `require-not-statement`、
//! 関数内/ブロック内 → `require-not-top-level`、引数が文字列リテラル以外 → `require-dynamic`）。
//!
//! ここではキーの存在確認・循環検出（DFS）は行わない（P1b）。

use crate::diagnostic::{codes, Diagnostic, Range};
use crate::resolver::{resolve, BindingKind, Resolution};
use storm_lua_syntax::ast::{Ast, Node, NodeId};
use storm_lua_syntax::ast_utils::for_each_child_key;
use storm_lua_syntax::numeric::decode_lua_string;
use storm_lua_syntax::parser::NodePositions;

/// 有効な require 検出結果（後続 P1b の DFS・静的展開が利用する）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequireSite {
    /// require 呼び出し文字列引数を復号したモジュールキー（照合は完全一致。§2.1）。
    pub key: String,
    /// `local NAME = require(...)` の場合の束縛名。`require(...)` 単独文の場合は None。
    pub binding: Option<String>,
    /// require 呼び出し式（Call ノード）自身の NodeId。
    pub node_id: NodeId,
    /// 診断・Source Map 逆引き用の位置。
    pub range: Option<Range>,
    /// この require を含むトップレベル文（`Local` または `Callstat`）自身の位置。
    /// リンク段（P1b）が静的展開時にソーステキストを文単位でスプライスするために使う
    /// （`range` は呼び出し式の位置であり、`local NAME = ` 部分を含まないため別に持つ）。
    pub stmt_range: Range,
}

struct ScanCtx<'a> {
    ast: &'a Ast,
    resolution: &'a Resolution,
    positions: &'a NodePositions,
    module: &'a str,
    sites: Vec<RequireSite>,
    diagnostics: Vec<Diagnostic>,
}

impl ScanCtx<'_> {
    fn range_of(&self, id: NodeId) -> Option<Range> {
        self.positions
            .get(id)
            .map(|(line, col)| Range::point(line, col))
    }

    fn push_violation(&mut self, code: &'static str, id: NodeId, message: impl Into<String>) {
        self.diagnostics.push(
            Diagnostic::error(code, message)
                .with_module(self.module.to_string())
                .with_range(self.range_of(id)),
        );
    }

    /// `call_id` が require 呼び出し文字列引数の Call ノードであることを前提に、
    /// 引数が単一の文字列リテラルかを検証し、site か `require-dynamic` 診断へ振り分ける。
    /// `stmt_id` はこの require を含むトップレベル文（`Local` または `Callstat`）自身の NodeId。
    fn record_require_call(&mut self, call_id: NodeId, binding: Option<String>, stmt_id: NodeId) {
        let Node::Call(_, args, _) = self.ast.node(call_id) else {
            unreachable!("record_require_call は Call ノードにのみ呼ばれる");
        };
        if args.len() == 1 {
            if let Node::Str(raw) = self.ast.node(args[0]) {
                let Some(key) = decode_lua_string(raw) else {
                    self.push_violation(
                        codes::REQUIRE_DYNAMIC,
                        call_id,
                        "require key must be UTF-8",
                    );
                    return;
                };
                #[expect(
                    clippy::expect_used,
                    reason = "The position table was produced with this AST and the parser marks every top-level statement"
                )]
                let stmt_range = self
                    .range_of(stmt_id)
                    .expect("トップレベル文は parser が常に位置をマークする");
                self.sites.push(RequireSite {
                    key,
                    binding,
                    node_id: call_id,
                    range: self.range_of(call_id),
                    stmt_range,
                });
                return;
            }
        }
        self.push_violation(
            codes::REQUIRE_DYNAMIC,
            call_id,
            "require() argument must be a string literal.",
        );
    }
}

/// `f` がグローバル `require` を参照する `Node::Name("require")` かどうか（ローカル shadowing は除外）。
fn is_global_require_name(ast: &Ast, resolution: &Resolution, f: NodeId) -> bool {
    let Node::Name(sym) = ast.node(f) else {
        return false;
    };
    if ast.strings.get(*sym) != "require" {
        return false;
    }
    resolution.node_bid[f as usize]
        .is_some_and(|bid| resolution.binding(bid).kind == BindingKind::Global)
}

fn unwrap_parens(ast: &Ast, mut id: NodeId) -> NodeId {
    while let Node::Paren(inner) = ast.node(id) {
        id = *inner;
    }
    id
}

fn is_env_carrying_global_require(ast: &Ast, resolution: &Resolution, base: NodeId) -> bool {
    if !matches!(ast.node(base), Node::Name(sym) if ast.strings.get(*sym) == "_ENV") {
        return false;
    }
    let Some(bid) = resolution.node_bid[base as usize] else {
        return false;
    };
    let binding = resolution.binding(bid);
    match binding.kind {
        BindingKind::Global => true,
        BindingKind::Local => {
            let Some(decl) = binding.decl_node else {
                return false;
            };
            let Node::Local(_, es) = ast.node(decl) else {
                return false;
            };
            let Some(idx) = resolution.node_bids[decl as usize]
                .iter()
                .position(|&b| b == bid)
            else {
                return false;
            };
            let Some(&init_expr) = es.get(idx) else {
                return false;
            };
            let init_u = unwrap_parens(ast, init_expr);
            match ast.node(init_u) {
                Node::Name(sym) if ast.strings.get(*sym) == "_ENV" => resolution.node_bid
                    [init_u as usize]
                    .is_some_and(|b| resolution.binding(b).kind == BindingKind::Global),
                Node::Table(fields) => fields.iter().any(|f| match f {
                    storm_lua_syntax::ast::TableField::Name(sym, val) => {
                        ast.strings.get(*sym) == "require"
                            && is_global_require_name(ast, resolution, *val)
                    }
                    storm_lua_syntax::ast::TableField::KVar(k, val) => {
                        matches!(ast.node(unwrap_parens(ast, *k)), Node::Str(raw) if decode_lua_string(raw).as_deref() == Some("require"))
                            && is_global_require_name(ast, resolution, *val)
                    }
                    storm_lua_syntax::ast::TableField::Arr(_) => false,
                }),
                _ => false,
            }
        }
        _ => false,
    }
}

/// `_ENV.require` / `_ENV["require"]` / `(_ENV).require` のような環境テーブル経由の require 参照かどうか。
fn is_env_require_index(ast: &Ast, resolution: &Resolution, id: NodeId) -> bool {
    let id = unwrap_parens(ast, id);
    let Node::Index(obj, key, _) = ast.node(id) else {
        return false;
    };
    let base = unwrap_parens(ast, *obj);
    if !is_env_carrying_global_require(ast, resolution, base) {
        return false;
    }
    let key = unwrap_parens(ast, *key);
    matches!(ast.node(key), Node::Str(raw) if decode_lua_string(raw).as_deref() == Some("require"))
}

/// Returns true when an `_ENV` initializer/RHS expression preserves the global
/// `require` binding (`_ENV` identity copy or `{ require = require }` table,
/// while the enclosing `_ENV` is not already rebound).
fn env_expr_preserves_global_require(
    ast: &Ast,
    resolution: &Resolution,
    expr: Option<NodeId>,
    outer_rebound: bool,
) -> bool {
    if outer_rebound {
        return false;
    }
    let Some(expr) = expr else {
        return false;
    };
    let init_u = unwrap_parens(ast, expr);
    match ast.node(init_u) {
        Node::Name(sym) if ast.strings.get(*sym) == "_ENV" => true,
        Node::Table(fields) => fields.iter().any(|f| match f {
            storm_lua_syntax::ast::TableField::Name(sym, val) => {
                ast.strings.get(*sym) == "require" && is_global_require_name(ast, resolution, *val)
            }
            storm_lua_syntax::ast::TableField::KVar(k, val) => {
                matches!(ast.node(unwrap_parens(ast, *k)), Node::Str(raw) if decode_lua_string(raw).as_deref() == Some("require"))
                    && is_global_require_name(ast, resolution, *val)
            }
            storm_lua_syntax::ast::TableField::Arr(_) => false,
        }),
        _ => false,
    }
}

/// require 呼び出し（`Call` かつ method なし かつ関数名がグローバル `require`）かどうか。
/// アクティブなレキシカル `_ENV` が差し替えられている場合、裸の `require` は `_ENV.require` となるため除外する。
fn is_require_call(ast: &Ast, resolution: &Resolution, id: NodeId, env_rebound: bool) -> bool {
    !env_rebound
        && matches!(ast.node(id), Node::Call(f, _, method) if method.is_none() && is_global_require_name(ast, resolution, *f))
}

/// トップレベル外（関数内・if/for/while/do ブロック内）の式木を走査し、
/// require 呼び出しや間接参照を診断する。
/// `Function` に出会ったら本体ブロックを `visit_block(is_top_level=false)` として処理する。
fn is_require_nil_probe(ast: &Ast, resolution: &Resolution, id: NodeId, env_rebound: bool) -> bool {
    let Node::Bin(op, lhs, rhs) = ast.node(id) else {
        return false;
    };
    if !matches!(op.as_str(), "==" | "~=") {
        return false;
    }
    let lhs = unwrap_parens(ast, *lhs);
    let rhs = unwrap_parens(ast, *rhs);
    let lhs_req = !env_rebound
        && (is_global_require_name(ast, resolution, lhs)
            || is_env_require_index(ast, resolution, lhs));
    let rhs_req = !env_rebound
        && (is_global_require_name(ast, resolution, rhs)
            || is_env_require_index(ast, resolution, rhs));
    (lhs_req && matches!(ast.node(rhs), Node::Nil))
        || (rhs_req && matches!(ast.node(lhs), Node::Nil))
}

fn scan_env_table_expr(ctx: &mut ScanCtx, id: NodeId, is_top_level: bool, env_rebound: bool) {
    let id_u = unwrap_parens(ctx.ast, id);
    let Node::Table(fields) = ctx.ast.node(id_u) else {
        scan_expr(ctx, id, is_top_level, env_rebound);
        return;
    };
    let fields = fields.clone();
    for field in fields {
        match field {
            storm_lua_syntax::ast::TableField::Name(sym, val) => {
                if !env_rebound
                    && ctx.ast.strings.get(sym) == "require"
                    && is_global_require_name(ctx.ast, ctx.resolution, val)
                {
                    continue;
                }
                scan_expr(ctx, val, is_top_level, env_rebound);
            }
            storm_lua_syntax::ast::TableField::KVar(k, v) => {
                scan_expr(ctx, k, is_top_level, env_rebound);
                scan_expr(ctx, v, is_top_level, env_rebound);
            }
            storm_lua_syntax::ast::TableField::Arr(v) => {
                scan_expr(ctx, v, is_top_level, env_rebound);
            }
        }
    }
}

fn scan_expr(ctx: &mut ScanCtx, id: NodeId, is_top_level: bool, env_rebound: bool) {
    if let Node::Function(params, _, body) = ctx.ast.node(id) {
        let fn_rebound = env_rebound || params.iter().any(|s| ctx.ast.strings.get(*s) == "_ENV");
        let body = *body;
        visit_block(ctx, body, false, fn_rebound);
        return;
    }
    if is_require_nil_probe(ctx.ast, ctx.resolution, id, env_rebound) {
        return;
    }
    if is_require_call(ctx.ast, ctx.resolution, id, env_rebound) {
        let code = if is_top_level {
            codes::REQUIRE_NOT_STATEMENT
        } else {
            codes::REQUIRE_NOT_TOP_LEVEL
        };
        let message = if is_top_level {
            "require() must be its own statement (`require(\"key\")` or `local x = require(\"key\")`)."
        } else {
            "require() is only recognized as a top-level statement of the module chunk."
        };
        ctx.push_violation(code, id, message);
        // Recurse into arguments only (do not double-report the callee `Name("require")`).
        if let Node::Call(_, args, _) = ctx.ast.node(id) {
            let args = args.clone();
            for arg in args {
                scan_expr(ctx, arg, is_top_level, env_rebound);
            }
        }
        return;
    }
    if !env_rebound
        && (is_global_require_name(ctx.ast, ctx.resolution, id)
            || is_env_require_index(ctx.ast, ctx.resolution, id))
    {
        let code = if is_top_level {
            codes::REQUIRE_NOT_STATEMENT
        } else {
            codes::REQUIRE_NOT_TOP_LEVEL
        };
        ctx.push_violation(
            code,
            id,
            "require cannot be aliased, reassigned, or called indirectly; use top-level `require(\"key\")` or `local x = require(\"key\")`.",
        );
        return;
    }
    let mut children = Vec::new();
    for_each_child_key(ctx.ast, id, &mut |_key, child| children.push(child));
    for child in children {
        scan_expr(ctx, child, is_top_level, env_rebound);
    }
}

/// ブロック直下の文を1つずつ判定する。`is_top_level` はこのブロックが
/// モジュールチャンクのルートブロックそのものかどうか（ネストしたら常に false）。
/// ブロック末尾時点での `_ENV` 差し替え状態（`repeat ... until` 条件のスコープ継承用）を返す。
fn visit_block(ctx: &mut ScanCtx, block_id: NodeId, is_top_level: bool, env_rebound: bool) -> bool {
    let Node::Block(stmts) = ctx.ast.node(block_id) else {
        unreachable!("visit_block は Block ノードにのみ呼ばれる");
    };
    let stmts = stmts.clone();
    let mut cur_rebound = env_rebound;
    for stmt_id in stmts {
        match ctx.ast.node(stmt_id) {
            Node::Callstat(e) => {
                let e = *e;
                if is_require_call(ctx.ast, ctx.resolution, e, cur_rebound) {
                    if is_top_level {
                        ctx.record_require_call(e, None, stmt_id);
                    } else {
                        ctx.push_violation(
                            codes::REQUIRE_NOT_TOP_LEVEL,
                            e,
                            "require() is only recognized as a top-level statement of the module chunk.",
                        );
                    }
                } else {
                    scan_expr(ctx, e, is_top_level, cur_rebound);
                }
            }
            Node::Local(names, es) => {
                let names = names.clone();
                let es = es.clone();
                if names.len() == 1
                    && es.len() == 1
                    && is_require_call(ctx.ast, ctx.resolution, es[0], cur_rebound)
                {
                    let binding = ctx.ast.strings.get(names[0]).to_string();
                    if is_top_level {
                        ctx.record_require_call(es[0], Some(binding), stmt_id);
                    } else {
                        ctx.push_violation(
                            codes::REQUIRE_NOT_TOP_LEVEL,
                            es[0],
                            "require() is only recognized as a top-level statement of the module chunk.",
                        );
                    }
                    if ctx.ast.strings.get(names[0]) == "_ENV" {
                        cur_rebound = true;
                    }
                } else {
                    for (idx, &e) in es.iter().enumerate() {
                        let is_env_binding = names
                            .get(idx)
                            .is_some_and(|sym| ctx.ast.strings.get(*sym) == "_ENV");
                        if is_env_binding {
                            scan_env_table_expr(ctx, e, is_top_level, cur_rebound);
                        } else {
                            scan_expr(ctx, e, is_top_level, cur_rebound);
                        }
                    }
                    for (idx, &sym) in names.iter().enumerate() {
                        if ctx.ast.strings.get(sym) == "_ENV"
                            && !env_expr_preserves_global_require(
                                ctx.ast,
                                ctx.resolution,
                                es.get(idx).copied(),
                                cur_rebound,
                            )
                        {
                            cur_rebound = true;
                        }
                    }
                }
            }
            Node::Do(b) => {
                let b = *b;
                visit_block(ctx, b, false, cur_rebound);
            }
            Node::While(e, b) => {
                let (e, b) = (*e, *b);
                scan_expr(ctx, e, is_top_level, cur_rebound);
                visit_block(ctx, b, false, cur_rebound);
            }
            Node::Repeat(b, e) => {
                let (b, e) = (*b, *e);
                let cond_rebound = visit_block(ctx, b, false, cur_rebound);
                scan_expr(ctx, e, is_top_level, cond_rebound);
            }
            Node::If(arms, eb) => {
                let arms = arms.clone();
                let eb = *eb;
                for arm in arms {
                    scan_expr(ctx, arm.cond, is_top_level, cur_rebound);
                    visit_block(ctx, arm.body, false, cur_rebound);
                }
                if let Some(eb) = eb {
                    visit_block(ctx, eb, false, cur_rebound);
                }
            }
            Node::Fornum(name, a, b, c, body) => {
                let (name, a, b, c, body) = (*name, *a, *b, *c, *body);
                scan_expr(ctx, a, is_top_level, cur_rebound);
                scan_expr(ctx, b, is_top_level, cur_rebound);
                if let Some(c) = c {
                    scan_expr(ctx, c, is_top_level, cur_rebound);
                }
                let body_rebound = cur_rebound || ctx.ast.strings.get(name) == "_ENV";
                visit_block(ctx, body, false, body_rebound);
            }
            Node::Forin(names, es, body) => {
                let names = names.clone();
                let es = es.clone();
                let body = *body;
                for e in es {
                    scan_expr(ctx, e, is_top_level, cur_rebound);
                }
                let body_rebound =
                    cur_rebound || names.iter().any(|s| ctx.ast.strings.get(*s) == "_ENV");
                visit_block(ctx, body, false, body_rebound);
            }
            Node::Funcstat(target, fn_) => {
                let (target, fn_) = (*target, *fn_);
                scan_expr(ctx, target, is_top_level, cur_rebound);
                scan_expr(ctx, fn_, is_top_level, cur_rebound);
                if matches!(ctx.ast.node(unwrap_parens(ctx.ast, target)), Node::Name(sym) if ctx.ast.strings.get(*sym) == "_ENV")
                {
                    cur_rebound = true;
                }
            }
            Node::Localfunc(name, fn_) => {
                let (name, fn_) = (*name, *fn_);
                if ctx.ast.strings.get(name) == "_ENV" {
                    cur_rebound = true;
                }
                scan_expr(ctx, fn_, is_top_level, cur_rebound);
            }
            Node::Return(es) => {
                let es = es.clone();
                for e in es {
                    scan_expr(ctx, e, is_top_level, cur_rebound);
                }
            }
            Node::Assign(vs, es) => {
                let vs = vs.clone();
                let es = es.clone();
                for v in &vs {
                    scan_expr(ctx, *v, is_top_level, cur_rebound);
                }
                for (idx, &e) in es.iter().enumerate() {
                    let is_env_target = vs.get(idx).is_some_and(|v| {
                        matches!(ctx.ast.node(unwrap_parens(ctx.ast, *v)), Node::Name(sym) if ctx.ast.strings.get(*sym) == "_ENV")
                    });
                    if is_env_target {
                        scan_env_table_expr(ctx, e, is_top_level, cur_rebound);
                    } else {
                        scan_expr(ctx, e, is_top_level, cur_rebound);
                    }
                }
                for (idx, &v) in vs.iter().enumerate() {
                    if matches!(ctx.ast.node(unwrap_parens(ctx.ast, v)), Node::Name(sym) if ctx.ast.strings.get(*sym) == "_ENV")
                        && !env_expr_preserves_global_require(
                            ctx.ast,
                            ctx.resolution,
                            es.get(idx).copied(),
                            cur_rebound,
                        )
                    {
                        cur_rebound = true;
                    }
                }
            }
            Node::Break | Node::Goto(_) | Node::Label(_) => {}
            _ => unreachable!("ブロック直下に現れない文種別"),
        }
    }
    cur_rebound
}

/// ambient モジュールソース内の require 呼び出しをすべて検出する（位置・文形式を問わない）。
/// ambient の source 内での require は形式に関わらず一律禁止（設計 §4.2）であり、
/// 通常モジュールの `scan_requires` のような2文形式チェックは行わない。
pub fn find_require_calls(ast: &Ast, root: NodeId) -> Vec<NodeId> {
    let resolution = resolve(ast, root);
    let mut found = Vec::new();
    fn visit(
        ast: &Ast,
        res: &Resolution,
        id: NodeId,
        env_rebound: bool,
        found: &mut Vec<NodeId>,
    ) -> bool {
        if !env_rebound
            && (is_global_require_name(ast, res, id) || is_env_require_index(ast, res, id))
        {
            found.push(id);
        }
        match ast.node(id) {
            Node::Block(stmts) => {
                let mut cur_rebound = env_rebound;
                for &stmt in stmts {
                    match ast.node(stmt) {
                        Node::Local(names, es) => {
                            for &e in es {
                                visit(ast, res, e, cur_rebound, found);
                            }
                            for (idx, &sym) in names.iter().enumerate() {
                                if ast.strings.get(sym) == "_ENV"
                                    && !env_expr_preserves_global_require(
                                        ast,
                                        res,
                                        es.get(idx).copied(),
                                        cur_rebound,
                                    )
                                {
                                    cur_rebound = true;
                                }
                            }
                        }
                        Node::Localfunc(name, func) => {
                            if ast.strings.get(*name) == "_ENV" {
                                cur_rebound = true;
                            }
                            visit(ast, res, *func, cur_rebound, found);
                        }
                        Node::Funcstat(target, func) => {
                            visit(ast, res, *target, cur_rebound, found);
                            visit(ast, res, *func, cur_rebound, found);
                            if matches!(ast.node(unwrap_parens(ast, *target)), Node::Name(s) if ast.strings.get(*s) == "_ENV")
                            {
                                cur_rebound = true;
                            }
                        }
                        Node::Assign(vs, es) => {
                            for &v in vs {
                                visit(ast, res, v, cur_rebound, found);
                            }
                            for &e in es {
                                visit(ast, res, e, cur_rebound, found);
                            }
                            for (idx, &v) in vs.iter().enumerate() {
                                if matches!(ast.node(unwrap_parens(ast, v)), Node::Name(s) if ast.strings.get(*s) == "_ENV")
                                    && !env_expr_preserves_global_require(
                                        ast,
                                        res,
                                        es.get(idx).copied(),
                                        cur_rebound,
                                    )
                                {
                                    cur_rebound = true;
                                }
                            }
                        }
                        _ => {
                            visit(ast, res, stmt, cur_rebound, found);
                        }
                    }
                }
                cur_rebound
            }
            Node::Repeat(body, cond) => {
                let cond_rebound = visit(ast, res, *body, env_rebound, found);
                visit(ast, res, *cond, cond_rebound, found);
                env_rebound
            }
            Node::Function(params, _, body) => {
                let fn_rebound =
                    env_rebound || params.iter().any(|s| ast.strings.get(*s) == "_ENV");
                visit(ast, res, *body, fn_rebound, found);
                env_rebound
            }
            Node::Fornum(name, a, b, c, body) => {
                visit(ast, res, *a, env_rebound, found);
                visit(ast, res, *b, env_rebound, found);
                if let Some(c) = c {
                    visit(ast, res, *c, env_rebound, found);
                }
                let body_rebound = env_rebound || ast.strings.get(*name) == "_ENV";
                visit(ast, res, *body, body_rebound, found);
                env_rebound
            }
            Node::Forin(names, es, body) => {
                for &e in es {
                    visit(ast, res, e, env_rebound, found);
                }
                let body_rebound =
                    env_rebound || names.iter().any(|s| ast.strings.get(*s) == "_ENV");
                visit(ast, res, *body, body_rebound, found);
                env_rebound
            }
            _ => {
                let mut children = Vec::new();
                for_each_child_key(ast, id, &mut |_k, child| children.push(child));
                for child in children {
                    visit(ast, res, child, env_rebound, found);
                }
                env_rebound
            }
        }
    }
    visit(ast, &resolution, root, false, &mut found);
    found
}

/// モジュール `module` のパース済み AST から require 検出を行う。
/// 戻り値は (有効な require site 一覧, 制限違反の診断一覧)。
pub fn scan_requires(
    ast: &Ast,
    root: NodeId,
    positions: &NodePositions,
    module: &str,
) -> (Vec<RequireSite>, Vec<Diagnostic>) {
    if !ast.strings.contains("require") && !ast.strings.contains("_ENV") {
        return (Vec::new(), Vec::new());
    }
    let resolution = resolve(ast, root);
    let mut ctx = ScanCtx {
        ast,
        resolution: &resolution,
        positions,
        module,
        sites: Vec::new(),
        diagnostics: Vec::new(),
    };
    visit_block(&mut ctx, root, true, false);
    (ctx.sites, ctx.diagnostics)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::diagnostic::Severity;
    use storm_lua_syntax::parser::parse_source_with_positions;

    fn scan(source: &str) -> (Vec<RequireSite>, Vec<Diagnostic>) {
        let (ast, root, positions) = parse_source_with_positions(source).expect("parse ok");
        scan_requires(&ast, root, &positions, "m")
    }

    fn codes_of(diagnostics: &[Diagnostic]) -> Vec<&'static str> {
        diagnostics.iter().map(|d| d.code).collect()
    }

    // --- 2つの正規形の検出 ---

    #[test]
    fn detects_binding_form_with_key_and_position() {
        // Call ノードの位置は開き括弧 `(` の位置（parser の mark 仕様どおり）。
        // "require(" の '(' は 1-based で列8。
        let (sites, diagnostics) = scan("require(\"lib.util\")\n");
        assert!(diagnostics.is_empty(), "{:?}", codes_of(&diagnostics));
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0].key, "lib.util");
        assert_eq!(sites[0].binding, None);
        assert_eq!(sites[0].range.map(|r| (r.line, r.col)), Some((1, 8)));
    }

    #[test]
    fn detects_binding_form_with_binding_name() {
        let (sites, diagnostics) = scan("local util = require(\"lib.util\")\n");
        assert!(diagnostics.is_empty(), "{:?}", codes_of(&diagnostics));
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0].key, "lib.util");
        assert_eq!(sites[0].binding.as_deref(), Some("util"));
    }

    #[test]
    fn detects_bare_statement_form_without_parens() {
        let (sites, diagnostics) = scan("require \"lib.side_effect\"\n");
        assert!(diagnostics.is_empty(), "{:?}", codes_of(&diagnostics));
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0].key, "lib.side_effect");
        assert_eq!(sites[0].binding, None);
    }

    #[test]
    fn detects_multiple_top_level_requires_in_order() {
        let (sites, diagnostics) =
            scan("local a = require(\"a\")\nrequire(\"b\")\nlocal c = require(\"c\")\n");
        assert!(diagnostics.is_empty());
        assert_eq!(
            sites.iter().map(|s| s.key.as_str()).collect::<Vec<_>>(),
            vec!["a", "b", "c"]
        );
    }

    // --- require-not-statement: 式の一部 ---

    #[test]
    fn flags_method_chain_after_require_as_not_statement() {
        let (sites, diagnostics) = scan("require(\"x\").f()\n");
        assert!(sites.is_empty());
        assert_eq!(codes_of(&diagnostics), vec![codes::REQUIRE_NOT_STATEMENT]);
    }

    #[test]
    fn flags_multi_value_local_as_not_statement() {
        let (sites, diagnostics) = scan("local a, b = require(\"x\"), 1\n");
        assert!(sites.is_empty());
        assert_eq!(codes_of(&diagnostics), vec![codes::REQUIRE_NOT_STATEMENT]);
    }

    #[test]
    fn flags_assignment_of_require_result_as_not_statement() {
        let (sites, diagnostics) = scan("a = require(\"x\")\n");
        assert!(sites.is_empty());
        assert_eq!(codes_of(&diagnostics), vec![codes::REQUIRE_NOT_STATEMENT]);
    }

    // --- require-not-top-level: 関数内・ブロック内 ---

    #[test]
    fn flags_require_inside_if_block_as_not_top_level() {
        let (sites, diagnostics) = scan("if true then\n  local a = require(\"x\")\nend\n");
        assert!(sites.is_empty());
        assert_eq!(codes_of(&diagnostics), vec![codes::REQUIRE_NOT_TOP_LEVEL]);
    }

    #[test]
    fn flags_require_inside_function_body_as_not_top_level() {
        let (sites, diagnostics) = scan("function f()\n  require(\"x\")\nend\n");
        assert!(sites.is_empty());
        assert_eq!(codes_of(&diagnostics), vec![codes::REQUIRE_NOT_TOP_LEVEL]);
    }

    #[test]
    fn flags_require_inside_do_block_as_not_top_level() {
        let (sites, diagnostics) = scan("do\n  require(\"x\")\nend\n");
        assert!(sites.is_empty());
        assert_eq!(codes_of(&diagnostics), vec![codes::REQUIRE_NOT_TOP_LEVEL]);
    }

    #[test]
    fn flags_require_inside_local_function_as_not_top_level() {
        let (sites, diagnostics) = scan("local function f()\n  require(\"x\")\nend\n");
        assert!(sites.is_empty());
        assert_eq!(codes_of(&diagnostics), vec![codes::REQUIRE_NOT_TOP_LEVEL]);
    }

    // --- require-dynamic: 引数が文字列リテラルでない ---

    #[test]
    fn flags_dynamic_argument_in_binding_form() {
        let (sites, diagnostics) = scan("local key = \"x\"\nlocal a = require(key)\n");
        assert!(sites.is_empty());
        assert_eq!(codes_of(&diagnostics), vec![codes::REQUIRE_DYNAMIC]);
    }

    #[test]
    fn flags_dynamic_argument_in_bare_form() {
        let (sites, diagnostics) = scan("local key = \"x\"\nrequire(key)\n");
        assert!(sites.is_empty());
        assert_eq!(codes_of(&diagnostics), vec![codes::REQUIRE_DYNAMIC]);
    }

    // --- severity ---

    #[test]
    fn require_violations_are_errors() {
        let (_sites, diagnostics) = scan("require(v)\n");
        assert_eq!(diagnostics[0].severity, Severity::Error);
        assert_eq!(diagnostics[0].module.as_deref(), Some("m"));
    }

    // --- 非 require 呼び出しは無視される ---

    #[test]
    fn does_not_flag_unrelated_calls_or_local_require_name() {
        let (sites, diagnostics) = scan("local x = foo(\"a\")\nfoo.require(\"b\")\n");
        assert!(sites.is_empty());
        assert!(diagnostics.is_empty(), "{:?}", codes_of(&diagnostics));
    }
}
