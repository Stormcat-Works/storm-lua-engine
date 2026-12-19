//! Canonical lexical resolver。Resolution は AST と別テーブルで保持する。
//!
//! Ast は純粋のまま、bid/bids/scopeId/write を Resolution の並列配列に記録する（D-29）。
//! TS 実装と同一の手順（pos カウンタ・env スタック・scope 生成順・group 割当）を踏むため、
//! binding の decl / last / freq / group と scope の children / refs が byte 一致する。
//!
//! Dense symbol slots plus a scope undo log provide constant-time lookup.
//! A repeat body's bindings remain active through its until condition; function
//! and loop scopes restore the previous slots after resolving their bodies.

use storm_lua_syntax::ast::{Ast, Node, NodeId, SymbolId};

pub type BindingId = u32;
pub type ScopeId = u32;

struct Env {
    bindings: Vec<Option<BindingId>>,
    undo: Vec<(SymbolId, Option<BindingId>)>,
}

impl Env {
    fn new(symbols: usize, undo_cap: usize) -> Self {
        Self {
            bindings: vec![None; symbols],
            undo: Vec::with_capacity(undo_cap),
        }
    }
    #[inline(always)]
    fn bind(&mut self, name: SymbolId, bid: BindingId) {
        let previous = self.bindings[name.0 as usize].replace(bid);
        self.undo.push((name, previous));
    }
    #[inline(always)]
    fn checkpoint(&self) -> usize {
        self.undo.len()
    }
    #[inline]
    fn restore(&mut self, checkpoint: usize) {
        while self.undo.len() > checkpoint {
            if let Some((name, previous)) = self.undo.pop() {
                self.bindings[name.0 as usize] = previous;
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BindingKind {
    Global,
    Local,
    Param,
    Localfunc,
    For,
}

impl BindingKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            BindingKind::Global => "global",
            BindingKind::Local => "local",
            BindingKind::Param => "param",
            BindingKind::Localfunc => "localfunc",
            BindingKind::For => "for",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Binding {
    pub name: SymbolId,
    pub kind: BindingKind,
    pub scope: ScopeId,
    pub fixed: bool,
    pub decl: u32,
    pub last: u32,
    pub freq: u32,
    pub group: u32,
    pub function_node: Option<NodeId>,
    /// TS の binding.declNode 相当（Phase 4 パスが参照）。param では関数ノード、
    /// local/for 系では宣言ステートメント、global では未設定。
    pub decl_node: Option<NodeId>,
}

#[derive(Clone, Debug)]
pub struct Scope {
    pub id: ScopeId,
    pub parent: Option<ScopeId>,
    pub bindings: Vec<BindingId>,
    pub children: Vec<ScopeId>,
    pub refs: Vec<BindingId>,
}

/// パスが参照する解決結果（別テーブル）。各配列の添字は NodeId。
#[derive(Debug)]
pub struct Resolution {
    pub bindings: Vec<Binding>,              // index = bid（0 は未使用）
    pub scopes: Vec<Scope>,                  // index = sid
    pub globals: Vec<(SymbolId, BindingId)>, // 挿入順（決定性）
    pub node_scope_id: Vec<Option<ScopeId>>,
    pub node_bid: Vec<Option<BindingId>>,
    pub node_bids: Vec<Vec<BindingId>>,
    pub node_write: Vec<bool>,
    pub binding_write_counts: Vec<u32>,
}

impl Resolution {
    pub fn binding(&self, bid: BindingId) -> &Binding {
        &self.bindings[bid as usize]
    }
    pub fn scope(&self, sid: ScopeId) -> &Scope {
        &self.scopes[sid as usize]
    }
}

/// Stormworks ランタイムがスクリプト側の write なしに提供するグローバル名。
pub use storm_lua_spec::environment::VEHICLE_ROOTS as API_ROOTS;

pub fn api_roots(name: &str) -> bool {
    API_ROOTS.contains(&name)
}

/// Component Mod プロファイルが提供するグローバル名（spec の COMPONENT_ROOTS が正本）。
pub use storm_lua_spec::environment::COMPONENT_ROOTS;

pub fn component_api_roots(name: &str) -> bool {
    COMPONENT_ROOTS.contains(&name)
}

/// RESERVED = KEYWORDS + 車両/Component のコールバック名。
pub fn reserved(name: &str) -> bool {
    matches!(
        name,
        "and"
            | "break"
            | "do"
            | "else"
            | "elseif"
            | "end"
            | "false"
            | "for"
            | "function"
            | "goto"
            | "if"
            | "in"
            | "local"
            | "nil"
            | "not"
            | "or"
            | "repeat"
            | "return"
            | "then"
            | "true"
            | "until"
            | "while"
    ) || storm_lua_spec::environment::VEHICLE_CALLBACKS.contains(&name)
        || storm_lua_spec::environment::COMPONENT_CALLBACKS.contains(&name)
}

/// TS の forEachChild と同じ順で子ノードを訪問する（キー挿入順。annotate skip は無視）。
/// 順序は `pos` カウンタ（decl/last/freq/refs）を左右するため、parser の構築順と一致させる。
pub use storm_lua_syntax::ast_utils::for_each_child;

struct Ctx<'a> {
    ast: &'a Ast,
    nodes: &'a [Node],
    bindings: Vec<Binding>,
    binding_write_counts: Vec<u32>,
    scopes: Vec<Scope>,
    globals: Vec<(SymbolId, BindingId)>,
    global_lookup: Vec<Option<BindingId>>,
    node_scope_id: Vec<Option<ScopeId>>,
    node_bid: Vec<Option<BindingId>>,
    node_bids: Vec<Vec<BindingId>>,
    node_write: Vec<bool>,
    next_bid: BindingId,
    next_sid: ScopeId,
    pos: u32,
    next_group: u32,
}

impl<'a> Ctx<'a> {
    fn new(ast: &'a Ast) -> Self {
        let n = ast.nodes.len();
        let binding_cap = n / 8 + 16;
        let mut bindings = Vec::with_capacity(binding_cap);
        bindings.push(Binding {
            name: storm_lua_syntax::ast::SymbolId(0),
            kind: BindingKind::Global,
            scope: 0,
            fixed: false,
            decl: 0,
            last: 0,
            freq: 0,
            group: 0,
            function_node: None,
            decl_node: None,
        });
        let mut scopes = Vec::with_capacity(n / 16 + 8);
        scopes.push(Scope {
            id: 0,
            parent: None,
            bindings: Vec::new(),
            children: Vec::new(),
            refs: Vec::with_capacity(n / 8 + 16),
        });
        Self {
            ast,
            nodes: &ast.nodes,
            bindings,
            binding_write_counts: {
                let mut counts = Vec::with_capacity(binding_cap);
                counts.push(0);
                counts
            },
            scopes,
            globals: Vec::with_capacity(32),
            global_lookup: vec![None; ast.strings.symbol_count()],
            node_scope_id: vec![None; n],
            node_bid: vec![None; n],
            node_bids: vec![Vec::new(); n],
            node_write: vec![false; n],
            next_bid: 1,
            next_sid: 1,
            pos: 0,
            next_group: 1,
        }
    }

    #[inline]
    fn new_scope(&mut self, parent: ScopeId) -> ScopeId {
        let id = self.next_sid;
        self.next_sid += 1;
        self.scopes.push(Scope {
            id,
            parent: Some(parent),
            bindings: Vec::new(),
            children: Vec::new(),
            refs: Vec::new(),
        });
        self.scopes[parent as usize].children.push(id);
        id
    }

    #[inline(always)]
    fn group(&mut self) -> u32 {
        let g = self.next_group;
        self.next_group += 1;
        g
    }

    #[inline]
    fn bind(
        &mut self,
        name: SymbolId,
        scope: ScopeId,
        kind: BindingKind,
        fixed: bool,
        group: u32,
        decl_node: Option<NodeId>,
    ) -> BindingId {
        let id = self.next_bid;
        self.next_bid += 1;
        self.pos += 1;
        self.bindings.push(Binding {
            name,
            kind,
            scope,
            fixed,
            decl: self.pos,
            last: self.pos,
            freq: 0,
            group,
            function_node: None,
            decl_node,
        });
        self.binding_write_counts.push(0);
        self.scopes[scope as usize].bindings.push(id);
        id
    }

    #[cold]
    #[inline(never)]
    fn insert_global_bid(&mut self, name: SymbolId) -> BindingId {
        let s = self.ast.strings.get(name);
        let g = self.group();
        let id = self.bind(
            name,
            0,
            BindingKind::Global,
            reserved(s) || api_roots(s),
            g,
            None,
        );
        self.globals.push((name, id));
        self.global_lookup[name.0 as usize] = Some(id);
        id
    }

    #[inline(always)]
    fn lookup(&mut self, name: SymbolId, env: &Env) -> BindingId {
        let idx = name.0 as usize;
        if let Some(bid) = env.bindings[idx] {
            return bid;
        }
        if let Some(bid) = self.global_lookup[idx] {
            return bid;
        }
        self.insert_global_bid(name)
    }

    #[inline(always)]
    fn mark_name_read(&mut self, x: NodeId, name: SymbolId, env: &Env, refs: &mut Vec<BindingId>) {
        self.pos += 1;
        let bid = self.lookup(name, env);
        if self.node_write[x as usize] {
            self.node_write[x as usize] = false;
            if let Some(prev_bid) = self.node_bid[x as usize] {
                self.binding_write_counts[prev_bid as usize] =
                    self.binding_write_counts[prev_bid as usize].saturating_sub(1);
            }
        }
        self.node_bid[x as usize] = Some(bid);
        let b = &mut self.bindings[bid as usize];
        b.freq += 1;
        b.last = self.pos;
        refs.push(bid);
    }

    #[inline(always)]
    fn mark_name_write(&mut self, x: NodeId, name: SymbolId, env: &Env, refs: &mut Vec<BindingId>) {
        self.pos += 1;
        let bid = self.lookup(name, env);
        if self.node_write[x as usize] {
            if let Some(prev_bid) = self.node_bid[x as usize] {
                if prev_bid != bid {
                    self.binding_write_counts[prev_bid as usize] =
                        self.binding_write_counts[prev_bid as usize].saturating_sub(1);
                    self.binding_write_counts[bid as usize] += 1;
                }
            }
        } else {
            self.node_write[x as usize] = true;
            self.binding_write_counts[bid as usize] += 1;
        }
        self.node_bid[x as usize] = Some(bid);
        let b = &mut self.bindings[bid as usize];
        b.freq += 1;
        b.last = self.pos;
        refs.push(bid);
    }

    #[inline(always)]
    fn expr_fast(&mut self, x: NodeId, env: &mut Env, scope: ScopeId, refs: &mut Vec<BindingId>) {
        match &self.nodes[x as usize] {
            Node::Name(sym) => self.mark_name_read(x, *sym, env, refs),
            Node::Num(_) | Node::Str(_) | Node::Nil | Node::Bool(_) | Node::Vararg => {}
            _ => self.expression(x, env, scope, refs),
        }
    }

    fn expression(
        &mut self,
        mut x: NodeId,
        env: &mut Env,
        scope: ScopeId,
        refs: &mut Vec<BindingId>,
    ) {
        loop {
            match &self.nodes[x as usize] {
                Node::Name(sym) => {
                    self.mark_name_read(x, *sym, env, refs);
                    return;
                }
                Node::Num(_) | Node::Str(_) | Node::Nil | Node::Bool(_) | Node::Vararg => return,
                Node::Paren(e) | Node::Un(_, e) | Node::Methodname(e, _) => {
                    x = *e;
                }
                Node::Index(l, r, _) => {
                    let (l, r) = (*l, *r);
                    if matches!(
                        &self.nodes[r as usize],
                        Node::Num(_) | Node::Str(_) | Node::Nil | Node::Bool(_) | Node::Vararg
                    ) {
                        x = l;
                    } else {
                        self.expr_fast(l, env, scope, refs);
                        x = r;
                    }
                }
                Node::Bin(_, l, r) => {
                    let (l, r) = (*l, *r);
                    self.expr_fast(l, env, scope, refs);
                    x = r;
                }
                Node::Call(fn_, args, _) => {
                    let fn_ = *fn_;
                    self.expr_fast(fn_, env, scope, refs);
                    let len = args.len();
                    if len == 0 {
                        return;
                    }
                    for &a in &args[..len - 1] {
                        self.expr_fast(a, env, scope, refs);
                    }
                    x = args[len - 1];
                }
                Node::Table(fs) => {
                    for field in fs {
                        match field {
                            storm_lua_syntax::ast::TableField::Arr(v)
                            | storm_lua_syntax::ast::TableField::Name(_, v) => {
                                self.expr_fast(*v, env, scope, refs);
                            }
                            storm_lua_syntax::ast::TableField::KVar(k, v) => {
                                self.expr_fast(*k, env, scope, refs);
                                self.expr_fast(*v, env, scope, refs);
                            }
                        }
                    }
                    return;
                }
                Node::Function(..) => {
                    self.function_node(x, env, scope);
                    return;
                }
                _ => {
                    let ast = self.ast;
                    for_each_child(ast, x, &mut |q| self.expression(q, env, scope, refs));
                    return;
                }
            }
        }
    }

    #[inline(always)]
    fn lvalue(&mut self, x: NodeId, env: &mut Env, scope: ScopeId, refs: &mut Vec<BindingId>) {
        if let Node::Name(sym) = self.nodes[x as usize] {
            self.mark_name_write(x, sym, env, refs);
        } else {
            self.expression(x, env, scope, refs);
        }
    }

    fn function_node(&mut self, fn_: NodeId, env: &mut Env, parent: ScopeId) {
        let sid = self.new_scope(parent);
        let checkpoint = env.checkpoint();
        let group = self.group();
        let (ps, body) = match &self.nodes[fn_ as usize] {
            Node::Function(ps, _, b) => (ps, *b),
            _ => unreachable!(),
        };
        if !ps.is_empty() {
            let mut bids: Vec<BindingId> = Vec::with_capacity(ps.len());
            for &p in ps {
                let bid = self.bind(p, sid, BindingKind::Param, false, group, Some(fn_));
                env.bind(p, bid);
                bids.push(bid);
            }
            self.node_bids[fn_ as usize] = bids;
        }
        self.node_scope_id[fn_ as usize] = Some(sid);
        self.block_node(body, env, sid, false);
        env.restore(checkpoint);
    }

    fn block_node(&mut self, block: NodeId, env: &mut Env, parent: ScopeId, new_scope: bool) {
        let sid = if new_scope {
            self.new_scope(parent)
        } else {
            parent
        };
        self.node_scope_id[block as usize] = Some(sid);
        let checkpoint = env.checkpoint();
        let ss = match &self.nodes[block as usize] {
            Node::Block(ss) => ss,
            _ => unreachable!(),
        };
        let mut refs = std::mem::take(&mut self.scopes[sid as usize].refs);
        if refs.capacity() == 0 && !ss.is_empty() {
            refs.reserve(ss.len().saturating_mul(2).clamp(4, 64));
        }
        for &s in ss {
            match &self.nodes[s as usize] {
                Node::Local(names, es) => {
                    for &e in es {
                        self.expr_fast(e, env, sid, &mut refs);
                    }
                    let mut bids: Vec<BindingId> = Vec::with_capacity(names.len());
                    let g = self.group();
                    for &name in names {
                        let bid = self.bind(name, sid, BindingKind::Local, false, g, Some(s));
                        env.bind(name, bid);
                        bids.push(bid);
                    }
                    self.node_bids[s as usize] = bids;
                }
                Node::Localfunc(name, fn_) => {
                    let g = self.group();
                    let bid = self.bind(*name, sid, BindingKind::Localfunc, false, g, Some(s));
                    env.bind(*name, bid);
                    self.node_bid[s as usize] = Some(bid);
                    self.bindings[bid as usize].function_node = Some(*fn_);
                    self.function_node(*fn_, env, sid);
                }
                Node::Assign(vs, es) => {
                    for &e in es {
                        self.expr_fast(e, env, sid, &mut refs);
                    }
                    for &v in vs {
                        self.lvalue(v, env, sid, &mut refs);
                    }
                }
                Node::Callstat(e) => self.expr_fast(*e, env, sid, &mut refs),
                Node::Return(es) => {
                    for &e in es {
                        self.expr_fast(e, env, sid, &mut refs);
                    }
                }
                Node::Funcstat(target, fn_) => {
                    self.lvalue(*target, env, sid, &mut refs);
                    if matches!(self.nodes[*target as usize], Node::Name(_)) {
                        if let Some(bid) = self.node_bid[*target as usize] {
                            let is_local = self.bindings[bid as usize].kind == BindingKind::Local;
                            let is_initialized_local = is_local
                                && self.bindings[bid as usize].decl_node.is_some_and(|decl| {
                                    matches!(self.nodes[decl as usize], Node::Local(_, ref es) if {
                                        let expands = es.last().is_some_and(|last| {
                                            matches!(
                                                self.nodes[*last as usize],
                                                Node::Call(..) | Node::Vararg
                                            )
                                        });
                                        self.node_bids[decl as usize]
                                            .iter()
                                            .position(|&b| b == bid)
                                            .is_some_and(|idx| idx < es.len() || expands)
                                    })
                                });
                            // Record unique Funcstat identity; unconditional-dominance / may-throw
                            // checks are enforced separately in EffectAnalyzer and passes.
                            if !is_initialized_local
                                && self.bindings[bid as usize].function_node.is_none()
                            {
                                self.bindings[bid as usize].function_node = Some(*fn_);
                                if !is_local {
                                    self.bindings[bid as usize].decl_node = Some(s);
                                }
                            } else {
                                self.bindings[bid as usize].function_node = None;
                            }
                        }
                    }
                    self.function_node(*fn_, env, sid);
                }
                Node::If(arms, eb) => {
                    for arm in arms {
                        self.expr_fast(arm.cond, env, sid, &mut refs);
                        self.block_node(arm.body, env, sid, true);
                    }
                    if let Some(e) = eb {
                        self.block_node(*e, env, sid, true);
                    }
                }
                Node::While(e, b) => {
                    self.expr_fast(*e, env, sid, &mut refs);
                    self.block_node(*b, env, sid, true);
                }
                Node::Repeat(b, e) => {
                    let csid = self.new_scope(sid);
                    let checkpoint = env.checkpoint();
                    self.node_scope_id[*b as usize] = Some(csid);
                    self.block_node(*b, env, csid, false);
                    let mut crefs = std::mem::take(&mut self.scopes[csid as usize].refs);
                    self.expr_fast(*e, env, csid, &mut crefs);
                    self.scopes[csid as usize].refs = crefs;
                    env.restore(checkpoint);
                }
                Node::Do(b) => {
                    self.block_node(*b, env, sid, true);
                }
                Node::Fornum(name, a, b, c, body) => {
                    self.expr_fast(*a, env, sid, &mut refs);
                    self.expr_fast(*b, env, sid, &mut refs);
                    if let Some(c) = c {
                        self.expr_fast(*c, env, sid, &mut refs);
                    }
                    let csid = self.new_scope(sid);
                    let checkpoint = env.checkpoint();
                    let g = self.group();
                    let bid = self.bind(*name, csid, BindingKind::For, false, g, Some(s));
                    env.bind(*name, bid);
                    self.node_bid[s as usize] = Some(bid);
                    self.node_scope_id[s as usize] = Some(csid);
                    self.block_node(*body, env, csid, false);
                    env.restore(checkpoint);
                }
                Node::Forin(names, es, body) => {
                    for &e in es {
                        self.expr_fast(e, env, sid, &mut refs);
                    }
                    let csid = self.new_scope(sid);
                    let checkpoint = env.checkpoint();
                    let mut bids: Vec<BindingId> = Vec::with_capacity(names.len());
                    let g = self.group();
                    for &name in names {
                        let bid = self.bind(name, csid, BindingKind::For, false, g, Some(s));
                        env.bind(name, bid);
                        bids.push(bid);
                    }
                    self.node_bids[s as usize] = bids;
                    self.node_scope_id[s as usize] = Some(csid);
                    self.block_node(*body, env, csid, false);
                    env.restore(checkpoint);
                }
                _ => {}
            }
        }
        self.scopes[sid as usize].refs = refs;
        if new_scope {
            env.restore(checkpoint);
        }
    }
}

/// 与えられた root に対する Resolution を計算する。
pub fn resolve(ast: &Ast, root: NodeId) -> Resolution {
    let mut ctx = Ctx::new(ast);
    let mut env0 = Env::new(ast.strings.symbol_count(), ast.nodes.len() / 8 + 16);
    ctx.block_node(root, &mut env0, 0, false);
    let binding_write_counts = ctx.binding_write_counts;
    // Clear function_node for any binding that is reassigned or defined more than once,
    // so downstream analyses/optimizers never assume a single immutable function body.
    for (bid, binding) in ctx.bindings.iter_mut().enumerate().skip(1) {
        if binding.function_node.is_none() {
            continue;
        }
        let writes = binding_write_counts[bid];
        let single_def = match binding.kind {
            BindingKind::Localfunc => writes == 0,
            BindingKind::Global => writes == 1,
            BindingKind::Local => {
                // Only valid if the Local had no initializer (including multi-return expansion)
                // and was written exactly once by a same-scope Funcstat.
                let initialized_at_decl = binding.decl_node.is_some_and(|decl| {
                    matches!(ctx.ast.nodes[decl as usize], Node::Local(_, ref es) if {
                        let expands = es.last().is_some_and(|last| {
                            matches!(
                                ctx.ast.nodes[*last as usize],
                                Node::Call(..) | Node::Vararg
                            )
                        });
                        ctx.node_bids[decl as usize]
                            .iter()
                            .position(|&b| b == bid as BindingId)
                            .is_some_and(|idx| idx < es.len() || expands)
                    })
                });
                !initialized_at_decl && writes == 1
            }
            _ => false,
        };
        if !single_def {
            binding.function_node = None;
        }
    }
    Resolution {
        bindings: ctx.bindings,
        scopes: ctx.scopes,
        globals: ctx.globals,
        node_scope_id: ctx.node_scope_id,
        node_bid: ctx.node_bid,
        node_bids: ctx.node_bids,
        node_write: ctx.node_write,
        binding_write_counts,
    }
}
