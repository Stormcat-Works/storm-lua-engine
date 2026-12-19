//! Canonical effect analysis implementation.
//!
//! Effects / mergeEffects / effectKey と EffectAnalyzer（apiAliases fixpoint 8 周、
//! summaries fixpoint 20 周）を TS と同一手順で実装する。決定性のため reads/writes は
//! ソート済み配列で保持し、ダンプ時はビッド昇順（＝挿入順）で扱う。

use crate::fxhash::{FxHashMap, FxHashSet};
#[cfg(test)]
use crate::resolver::api_roots;
use crate::resolver::{for_each_child, BindingId, BindingKind, Resolution, API_ROOTS};
use storm_lua_syntax::ast::{Ast, Node, NodeId};

#[derive(Clone, Debug, PartialEq)]
pub struct Effects {
    pub reads: Vec<BindingId>,
    pub writes: Vec<BindingId>,
    pub calls: bool,
    pub ordered: bool,
    pub may_throw: bool,
    pub stable: bool,
}

pub fn empty_effects() -> Effects {
    Effects {
        reads: Vec::new(),
        writes: Vec::new(),
        calls: false,
        ordered: false,
        may_throw: false,
        stable: true,
    }
}

/// マージ後も決定性を保つため、reads/writes は昇順ソート済みのユニーク配列で返す。
pub fn merge_effects(xs: &[Effects]) -> Effects {
    let read_capacity = xs.iter().map(|x| x.reads.len()).sum();
    let write_capacity = xs.iter().map(|x| x.writes.len()).sum();
    let mut z = Effects {
        reads: Vec::with_capacity(read_capacity),
        writes: Vec::with_capacity(write_capacity),
        calls: false,
        ordered: false,
        may_throw: false,
        stable: true,
    };
    for x in xs {
        z.reads.extend_from_slice(&x.reads);
        z.writes.extend_from_slice(&x.writes);
        z.calls |= x.calls;
        z.ordered |= x.ordered;
        z.may_throw |= x.may_throw;
        z.stable &= x.stable;
    }
    z.reads.sort_unstable();
    z.reads.dedup();
    z.writes.sort_unstable();
    z.writes.dedup();
    z
}

/// Internal accumulation may contain duplicate bindings. Normalize only at an
/// analysis boundary, rather than allocating and sorting at every AST edge.
fn normalize_effects_in_place(e: &mut Effects) {
    e.reads.sort_unstable();
    e.reads.dedup();
    e.writes.sort_unstable();
    e.writes.dedup();
}

fn normalize_effects(mut e: Effects) -> Effects {
    normalize_effects_in_place(&mut e);
    e
}

/// Reset `out` to the empty-effects state (keeping its vector capacities)
/// before a borrowing query refills it. Matches `empty_effects()` field
/// for field, so a refilled accumulator is indistinguishable from a
/// freshly allocated one.
fn refill_effects(out: &mut Effects) {
    out.reads.clear();
    out.writes.clear();
    out.calls = false;
    out.ordered = false;
    out.may_throw = false;
    out.stable = true;
}

pub fn effect_key(e: &Effects) -> String {
    let reads: Vec<String> = e.reads.iter().map(u32::to_string).collect();
    let writes: Vec<String> = e.writes.iter().map(u32::to_string).collect();
    format!(
        "{}|{}|{}{}{}{}",
        reads.join(","),
        writes.join(","),
        u8::from(e.calls),
        u8::from(e.ordered),
        u8::from(e.may_throw),
        u8::from(e.stable)
    )
}

/// TS `walk()` の Preorder 順（キー挿入順の再帰トラバーサル。bid/bids/scopeId/write は
/// ノードを含まないため forEachChild と同一の子順序になる）。
pub fn walk(ast: &Ast, id: NodeId, out: &mut Vec<NodeId>) {
    out.push(id);
    for_each_child(ast, id, &mut |c| walk(ast, c, out));
}

// Public compatibility lists and the private lookup share one declaration.
// Classification uses the proven builtin's two borrowed name components rather
// than testing each full vocabulary entry with repeated prefix comparisons.
macro_rules! builtin_set {
    ($list:ident,$lookup:ident;[$(($root:literal,$member:literal)),* $(,)?];[$($global:literal),* $(,)?])=>{
        pub const $list:&[&str]=&[$(concat!($root,".",$member),)*$($global),*];
        fn $lookup(reference:&BuiltinReference<'_>)->bool {
            match reference.parts() {
                $(($root,Some($member))=>true,)*
                $(($global,None)=>true,)*
                _=>false,
            }
        }
    };
}
builtin_set!(PURE_API,is_pure_api;[("math","pi"),("math","sin"),("math","cos"),("math","tan"),("math","atan"),("math","sqrt"),("math","abs"),("math","max"),("math","min"),("math","floor"),("input","getNumber"),("input","getBool"),("property","getNumber"),("property","getBool"),("string","pack"),("string","unpack"),("string","format"),("table","unpack")];["type","tonumber","tostring"]);
builtin_set!(TOTAL_API,is_total_api;[("input","getNumber"),("input","getBool"),("property","getNumber"),("property","getBool"),("math","abs"),("math","max"),("math","min"),("math","floor"),("math","sin"),("math","cos"),("math","tan"),("math","atan")];["type","tostring"]);
builtin_set!(EFFECT_API,is_effect_api;[("output","setNumber"),("output","setBool")];[]);

#[derive(Clone, Debug, PartialEq)]
pub struct FunctionSummary {
    pub pure: bool,
    pub total: bool,
    pub reads: Vec<BindingId>,
    pub writes: Vec<BindingId>,
    pub calls: bool,
    pub ordered: bool,
    pub may_throw: bool,
    pub stable: bool,
}

impl FunctionSummary {
    fn from_effects(e: Effects) -> Self {
        Self {
            pure: !e.calls && !e.ordered && e.writes.is_empty(),
            total: !e.may_throw,
            reads: e.reads,
            writes: e.writes,
            calls: e.calls,
            ordered: e.ordered,
            may_throw: e.may_throw,
            stable: e.stable,
        }
    }
    fn same_effect_key(&self, e: &Effects) -> bool {
        self.reads == e.reads
            && self.writes == e.writes
            && self.calls == e.calls
            && self.ordered == e.ordered
            && self.may_throw == e.may_throw
            && self.stable == e.stable
    }
}

// A proven builtin reference keeps its root/alias and last member separate.
// Calls usually use a single quoted member, so effect classification need not
// allocate either a decoded key or a concatenated qualified name.
struct BuiltinReference<'a> {
    base: std::borrow::Cow<'a, str>,
    member: Option<std::borrow::Cow<'a, str>>,
}
impl<'a> BuiltinReference<'a> {
    fn parts(&self) -> (&str, Option<&str>) {
        match self.member.as_deref() {
            Some(member) => (self.base.as_ref(), Some(member)),
            None => self
                .base
                .split_once('.')
                .map_or((self.base.as_ref(), None), |(root, member)| {
                    (root, Some(member))
                }),
        }
    }

    fn is(&self, name: &str) -> bool {
        match &self.member {
            None => self.base == name,
            Some(member) => name
                .strip_prefix(self.base.as_ref())
                .and_then(|suffix| suffix.strip_prefix('.'))
                .is_some_and(|suffix| suffix == member.as_ref()),
        }
    }
    fn starts_with(&self, prefix: &str) -> bool {
        self.base.starts_with(prefix)
            || self.member.as_ref().is_some_and(|member| {
                prefix
                    .strip_prefix(self.base.as_ref())
                    .and_then(|tail| tail.strip_prefix('.'))
                    .is_some_and(|tail| member.starts_with(tail))
            })
    }
    fn into_text(self) -> std::borrow::Cow<'a, str> {
        match self.member {
            None => self.base,
            Some(member) => std::borrow::Cow::Owned(format!("{}.{}", self.base, member)),
        }
    }
}
fn borrowed_member(raw: &str) -> Option<std::borrow::Cow<'_, str>> {
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && matches!(bytes[0], b'\'' | b'"') && bytes.last() == Some(&bytes[0]) {
        let inner = &raw[1..raw.len() - 1];
        if !inner.as_bytes().contains(&b'\\') {
            return Some(std::borrow::Cow::Borrowed(inner));
        }
    }
    decode_lua_string(raw).map(std::borrow::Cow::Owned)
}

/// Whether a binding's declaration itself defines a value: a
/// `local function`, or a `local` whose name position has an
/// initializer expression. Such a definition is invisible to
/// `binding_write_counts` (declaration names are not writes), so
/// the alias fixpoint -- which counts definitions by writes --
/// must account for it separately.
fn binding_has_initialized_decl(ast: &Ast, res: &Resolution, bid: BindingId) -> bool {
    let Some(binding) = res.bindings.get(bid as usize) else {
        return false;
    };
    let Some(decl) = binding.decl_node else {
        return false;
    };
    match ast.node(decl) {
        Node::Localfunc(..) => true,
        Node::Local(_, exprs) => {
            let expands = exprs
                .last()
                .is_some_and(|last| matches!(ast.node(*last), Node::Call(..) | Node::Vararg));
            res.node_bids
                .get(decl as usize)
                .and_then(|bids| bids.iter().position(|candidate| *candidate == bid))
                .map(|idx| idx < exprs.len() || expands)
                .unwrap_or(false)
        }
        _ => false,
    }
}

/// Dominance context for root-block alias definitions: for each direct
/// statement of the root block, the set of bindings read in that and all
/// earlier statements (reads inside nested functions count at their
/// definition statement), plus whether the block's non-function subtrees
/// contain a Goto or Label. An alias taken from an assignment holds
/// only after that assignment executes, so it may be registered only
/// when no read of the target binding occurs in the defining statement
/// or any earlier one and chunk-level control flow cannot skip the
/// assignment. Shared by both analyzer constructions so the guard is
/// identical by construction.
struct RootBlockAliasContext {
    /// 1-based statement index of the first read of each `BindingId` in the
    /// root block (`0` = never read in the root block).
    first_read_stmt_plus_one: Vec<u32>,
    has_goto_or_label: bool,
}

impl RootBlockAliasContext {
    #[inline]
    fn is_read_at_or_before(&self, bid: BindingId, stmt_index: usize) -> bool {
        let first = self.first_read_stmt_plus_one[bid as usize];
        first != 0 && (first - 1) as usize <= stmt_index
    }
}

#[cfg(test)]
fn root_block_alias_context(ast: &Ast, res: &Resolution, root: NodeId) -> RootBlockAliasContext {
    fn collect(
        ast: &Ast,
        res: &Resolution,
        node: NodeId,
        in_function: bool,
        stmt_plus_one: u32,
        first_read: &mut [u32],
        has_goto_or_label: &mut bool,
    ) {
        match ast.node(node) {
            Node::Name(_) => {
                if let Some(bid) = res.node_bid[node as usize] {
                    if !res.node_write[node as usize] && first_read[bid as usize] == 0 {
                        first_read[bid as usize] = stmt_plus_one;
                    }
                }
            }
            Node::Goto(_) | Node::Label(_) if !in_function => {
                *has_goto_or_label = true;
            }
            _ => {}
        }
        let in_function = in_function || matches!(ast.node(node), Node::Function(..));
        for_each_child(ast, node, &mut |child| {
            collect(
                ast,
                res,
                child,
                in_function,
                stmt_plus_one,
                first_read,
                has_goto_or_label,
            )
        });
    }
    let mut context = RootBlockAliasContext {
        first_read_stmt_plus_one: vec![0; res.bindings.len()],
        has_goto_or_label: false,
    };
    if let Node::Block(ss) = ast.node(root) {
        for (stmt_index, &s) in ss.iter().enumerate() {
            collect(
                ast,
                res,
                s,
                false,
                (stmt_index + 1) as u32,
                &mut context.first_read_stmt_plus_one,
                &mut context.has_goto_or_label,
            );
        }
    }
    context
}

/// Collect `BindingId`s of `Funcstat`-defined functions (`Global` or `Local`)
/// whose defining `Funcstat` dominates all reads of the binding in its block:
/// - The defining block has no `Goto`/`Label` outside nested functions.
/// - No direct (non-function-deferred) read of the binding occurs before the `Funcstat`.
/// - If a read occurs inside an earlier nested function, no call/forin executes
///   outside nested functions before the `Funcstat` (which could invoke that closure).
#[cfg(test)]
fn collect_dominated_funcstats(ast: &Ast, res: &Resolution, root: NodeId) -> Vec<bool> {
    collect_dominated_funcstats_fast(ast, res, root, true, None)
}

fn collect_dominated_funcstats_fast(
    ast: &Ast,
    res: &Resolution,
    root: NodeId,
    scan_nested_blocks: bool,
    root_has_goto_or_label: Option<bool>,
) -> Vec<bool> {
    let nodes: &[Node] = &ast.nodes;
    let mut dominated = vec![false; res.bindings.len()];
    if !scan_nested_blocks && root_has_goto_or_label == Some(true) {
        return dominated;
    }

    struct ScanState {
        direct_reads: Vec<u32>,
        fn_reads: Vec<u32>,
        local_decls: Vec<u32>,
        local_decls_stack: Vec<BindingId>,
        generation: u32,
    }

    fn count_candidate_funcstats(
        nodes: &[Node],
        res: &Resolution,
        stmts: &[NodeId],
        allow_global: bool,
    ) -> usize {
        let mut count = 0usize;
        for &s in stmts {
            match &nodes[s as usize] {
                Node::Do(inner) => {
                    if let Node::Block(inner_stmts) = &nodes[*inner as usize] {
                        count += count_candidate_funcstats(nodes, res, inner_stmts, allow_global);
                    }
                }
                Node::Funcstat(target, _) => {
                    if matches!(nodes[*target as usize], Node::Name(_)) {
                        if let Some(bid) = res.node_bid[*target as usize] {
                            let binding = &res.bindings[bid as usize];
                            if binding.function_node.is_some()
                                && matches!(binding.kind, BindingKind::Local | BindingKind::Global)
                                && (binding.kind == BindingKind::Local || allow_global)
                            {
                                count += 1;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        count
    }

    fn subtree_has_goto_or_label(ast: &Ast, nodes: &[Node], node: NodeId) -> bool {
        match &nodes[node as usize] {
            Node::Function(..)
            | Node::Name(_)
            | Node::Num(_)
            | Node::Str(_)
            | Node::Nil
            | Node::Bool(_)
            | Node::Vararg
            | Node::Break => return false,
            Node::Goto(_) | Node::Label(_) => return true,
            _ => {}
        }
        let mut found = false;
        for_each_child(ast, node, &mut |child| {
            if !found && subtree_has_goto_or_label(ast, nodes, child) {
                found = true;
            }
        });
        found
    }

    struct StmtInfoCtx<'a> {
        nodes: &'a [Node],
        res: &'a Resolution,
        generation: u32,
        direct_reads: &'a mut [u32],
        fn_reads: &'a mut [u32],
        has_exec: &'a mut bool,
        has_early_exit: &'a mut bool,
    }

    impl<'a> StmtInfoCtx<'a> {
        #[inline(always)]
        fn record_name(&mut self, node: NodeId, in_function: bool) {
            if let Some(bid) = self.res.node_bid[node as usize] {
                if !self.res.node_write[node as usize] {
                    if in_function {
                        self.fn_reads[bid as usize] = self.generation;
                    } else {
                        self.direct_reads[bid as usize] = self.generation;
                    }
                }
            }
        }

        fn visit(&mut self, mut node: NodeId, in_function: bool, in_loop: bool) {
            loop {
                match &self.nodes[node as usize] {
                    Node::Name(_) => {
                        self.record_name(node, in_function);
                        return;
                    }
                    Node::Num(_)
                    | Node::Str(_)
                    | Node::Nil
                    | Node::Bool(_)
                    | Node::Vararg
                    | Node::Goto(_)
                    | Node::Label(_) => return,
                    Node::Break => {
                        if !in_function && !in_loop {
                            *self.has_early_exit = true;
                        }
                        return;
                    }
                    Node::Paren(e)
                    | Node::Un(_, e)
                    | Node::Methodname(e, _)
                    | Node::Callstat(e) => {
                        node = *e;
                    }
                    Node::Bin(_, l, r) | Node::Index(l, r, _) => {
                        let (l, r) = (*l, *r);
                        self.visit(l, in_function, in_loop);
                        node = r;
                    }
                    Node::Call(callee, args, _) => {
                        if !in_function {
                            *self.has_exec = true;
                        }
                        let callee = *callee;
                        self.visit(callee, in_function, in_loop);
                        let len = args.len();
                        if len == 0 {
                            return;
                        }
                        for &arg in &args[..len - 1] {
                            self.visit(arg, in_function, in_loop);
                        }
                        node = args[len - 1];
                    }
                    Node::Function(_, _, body) => {
                        self.visit(*body, true, in_loop);
                        return;
                    }
                    Node::Block(ss) => {
                        for &s in ss {
                            self.visit(s, in_function, in_loop);
                        }
                        return;
                    }
                    Node::Assign(vs, es) => {
                        for &v in vs {
                            self.visit(v, in_function, in_loop);
                        }
                        for &e in es {
                            self.visit(e, in_function, in_loop);
                        }
                        return;
                    }
                    Node::Local(_, es) => {
                        for &e in es {
                            self.visit(e, in_function, in_loop);
                        }
                        return;
                    }
                    Node::Return(es) => {
                        if !in_function {
                            *self.has_early_exit = true;
                        }
                        for &e in es {
                            self.visit(e, in_function, in_loop);
                        }
                        return;
                    }
                    Node::If(arms, eb) => {
                        for arm in arms {
                            self.visit(arm.cond, in_function, in_loop);
                            self.visit(arm.body, in_function, in_loop);
                        }
                        if let Some(eb) = eb {
                            node = *eb;
                        } else {
                            return;
                        }
                    }
                    Node::While(cond, body) => {
                        let (cond, body) = (*cond, *body);
                        self.visit(cond, in_function, true);
                        self.visit(body, in_function, true);
                        return;
                    }
                    Node::Repeat(body, cond) => {
                        let (body, cond) = (*body, *cond);
                        self.visit(body, in_function, true);
                        self.visit(cond, in_function, true);
                        return;
                    }
                    Node::Do(body) => {
                        node = *body;
                    }
                    Node::Localfunc(_, fn_node) => {
                        node = *fn_node;
                    }
                    Node::Funcstat(target, fn_node) => {
                        let (target, fn_node) = (*target, *fn_node);
                        self.visit(target, in_function, in_loop);
                        node = fn_node;
                    }
                    Node::Fornum(_, a, b, c, body) => {
                        let (a, b, c, body) = (*a, *b, *c, *body);
                        self.visit(a, in_function, true);
                        self.visit(b, in_function, true);
                        if let Some(c) = c {
                            self.visit(c, in_function, true);
                        }
                        self.visit(body, in_function, true);
                        return;
                    }
                    Node::Forin(_, es, body) => {
                        if !in_function {
                            *self.has_exec = true;
                        }
                        for &e in es {
                            self.visit(e, in_function, true);
                        }
                        self.visit(*body, in_function, true);
                        return;
                    }
                    Node::Table(fields) => {
                        for field in fields {
                            match field {
                                storm_lua_syntax::ast::TableField::Arr(v)
                                | storm_lua_syntax::ast::TableField::Name(_, v) => {
                                    self.visit(*v, in_function, in_loop);
                                }
                                storm_lua_syntax::ast::TableField::KVar(k, v) => {
                                    self.visit(*k, in_function, in_loop);
                                    self.visit(*v, in_function, in_loop);
                                }
                            }
                        }
                        return;
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_unconditional_stmts(
        nodes: &[Node],
        res: &Resolution,
        stmts: &[NodeId],
        allow_global: bool,
        generation: u32,
        state: &mut ScanState,
        had_exec_before: &mut bool,
        had_early_exit: &mut bool,
        remaining: &mut usize,
        dominated: &mut [bool],
    ) {
        let checkpoint = state.local_decls_stack.len();
        for &s in stmts {
            if *had_early_exit || *remaining == 0 {
                break;
            }
            match &nodes[s as usize] {
                Node::Local(_, _) => {
                    if let Some(bids) = res.node_bids.get(s as usize) {
                        for &bid in bids {
                            if state.local_decls[bid as usize] != generation {
                                state.local_decls[bid as usize] = generation;
                                state.local_decls_stack.push(bid);
                            }
                        }
                    }
                }
                Node::Do(inner) => {
                    if let Node::Block(inner_stmts) = &nodes[*inner as usize] {
                        scan_unconditional_stmts(
                            nodes,
                            res,
                            inner_stmts,
                            allow_global,
                            generation,
                            state,
                            had_exec_before,
                            had_early_exit,
                            remaining,
                            dominated,
                        );
                        continue;
                    }
                }
                Node::Funcstat(target, _) => {
                    if matches!(nodes[*target as usize], Node::Name(_)) {
                        if let Some(bid) = res.node_bid[*target as usize] {
                            let binding = &res.bindings[bid as usize];
                            if binding.function_node.is_some()
                                && matches!(binding.kind, BindingKind::Local | BindingKind::Global)
                                && (binding.kind == BindingKind::Local || allow_global)
                            {
                                *remaining -= 1;
                                let kind_ok = match binding.kind {
                                    BindingKind::Global => allow_global,
                                    BindingKind::Local => {
                                        state.local_decls[bid as usize] == generation
                                    }
                                    _ => false,
                                };
                                if kind_ok
                                    && !*had_early_exit
                                    && state.direct_reads[bid as usize] != generation
                                    && !(*had_exec_before
                                        && state.fn_reads[bid as usize] == generation)
                                {
                                    dominated[bid as usize] = true;
                                }
                                if *remaining == 0 {
                                    break;
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
            let mut ctx = StmtInfoCtx {
                nodes,
                res,
                generation,
                direct_reads: &mut state.direct_reads,
                fn_reads: &mut state.fn_reads,
                has_exec: had_exec_before,
                has_early_exit: had_early_exit,
            };
            ctx.visit(s, false, false);
        }
        for bid in state.local_decls_stack.drain(checkpoint..) {
            state.local_decls[bid as usize] = 0;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn visit_blocks(
        ast: &Ast,
        nodes: &[Node],
        res: &Resolution,
        node: NodeId,
        is_root: bool,
        root_has_goto_or_label: Option<bool>,
        state: &mut ScanState,
        dominated: &mut [bool],
    ) {
        match &nodes[node as usize] {
            Node::Name(_)
            | Node::Num(_)
            | Node::Str(_)
            | Node::Nil
            | Node::Bool(_)
            | Node::Vararg
            | Node::Break
            | Node::Goto(_)
            | Node::Label(_) => return,
            Node::Block(stmts) => {
                let mut remaining = count_candidate_funcstats(nodes, res, stmts, is_root);
                if remaining > 0 {
                    let has_goto = if is_root {
                        root_has_goto_or_label.unwrap_or_else(|| {
                            stmts
                                .iter()
                                .any(|&s| subtree_has_goto_or_label(ast, nodes, s))
                        })
                    } else {
                        stmts
                            .iter()
                            .any(|&s| subtree_has_goto_or_label(ast, nodes, s))
                    };
                    if !has_goto {
                        state.generation += 1;
                        let generation = state.generation;
                        let mut had_exec_before = false;
                        let mut had_early_exit = false;
                        scan_unconditional_stmts(
                            nodes,
                            res,
                            stmts,
                            is_root,
                            generation,
                            state,
                            &mut had_exec_before,
                            &mut had_early_exit,
                            &mut remaining,
                            dominated,
                        );
                    }
                }
            }
            _ => {}
        }
        for_each_child(ast, node, &mut |child| {
            visit_blocks(ast, nodes, res, child, false, None, state, dominated);
        });
    }

    let mut state = ScanState {
        direct_reads: vec![0; res.bindings.len()],
        fn_reads: vec![0; res.bindings.len()],
        local_decls: vec![0; res.bindings.len()],
        local_decls_stack: Vec::new(),
        generation: 0,
    };
    if scan_nested_blocks {
        visit_blocks(
            ast,
            nodes,
            res,
            root,
            true,
            root_has_goto_or_label,
            &mut state,
            &mut dominated,
        );
    } else if let Node::Block(stmts) = &nodes[root as usize] {
        let mut remaining = count_candidate_funcstats(nodes, res, stmts, true);
        if remaining > 0 {
            let has_goto = root_has_goto_or_label.unwrap_or_else(|| {
                stmts
                    .iter()
                    .any(|&s| subtree_has_goto_or_label(ast, nodes, s))
            });
            if !has_goto {
                state.generation += 1;
                let generation = state.generation;
                let mut had_exec_before = false;
                let mut had_early_exit = false;
                scan_unconditional_stmts(
                    nodes,
                    res,
                    stmts,
                    true,
                    generation,
                    &mut state,
                    &mut had_exec_before,
                    &mut had_early_exit,
                    &mut remaining,
                    &mut dominated,
                );
            }
        }
    }
    dominated
}

/// API tables lose builtin identity when mutated through any known alias or
/// passed as table values to unknown code. This is shared by effect analysis
/// and the lightweight alias collector used by field renaming.
const _: () = assert!(API_ROOTS.len() <= 64);

#[inline]
fn api_root_index(name: &str) -> Option<usize> {
    API_ROOTS.iter().position(|&root_name| root_name == name)
}

#[inline]
fn alias_base(nodes: &[Node], res: &Resolution, mut node: NodeId) -> Option<BindingId> {
    loop {
        match &nodes[node as usize] {
            Node::Name(_) => return res.node_bid[node as usize],
            Node::Paren(inner) | Node::Methodname(inner, _) | Node::Index(inner, _, _) => {
                node = *inner
            }
            _ => return None,
        }
    }
}

#[inline]
fn alias_named_base(nodes: &[Node], res: &Resolution, mut node: NodeId) -> Option<BindingId> {
    while let Node::Paren(inner) = nodes[node as usize] {
        node = inner;
    }
    matches!(nodes[node as usize], Node::Name(_))
        .then(|| res.node_bid[node as usize])
        .flatten()
}

fn push_value_base_edges(
    nodes: &[Node],
    res: &Resolution,
    node: NodeId,
    to: BindingId,
    edges: &mut Vec<(BindingId, BindingId)>,
) {
    match &nodes[node as usize] {
        Node::Paren(inner) => push_value_base_edges(nodes, res, *inner, to, edges),
        Node::Bin(op, l, r) if matches!(op.as_str(), "and" | "or") => {
            push_value_base_edges(nodes, res, *l, to, edges);
            push_value_base_edges(nodes, res, *r, to, edges);
        }
        _ => {
            if let Some(from) = alias_base(nodes, res, node) {
                edges.push((to, from));
            }
        }
    }
}

fn push_named_value_bases(
    nodes: &[Node],
    res: &Resolution,
    node: NodeId,
    out: &mut Vec<BindingId>,
) {
    match &nodes[node as usize] {
        Node::Paren(inner) => push_named_value_bases(nodes, res, *inner, out),
        Node::Bin(op, l, r) if matches!(op.as_str(), "and" | "or") => {
            push_named_value_bases(nodes, res, *l, out);
            push_named_value_bases(nodes, res, *r, out);
        }
        _ => {
            if let Some(bid) = alias_named_base(nodes, res, node) {
                out.push(bid);
            }
        }
    }
}

fn push_target_bases(nodes: &[Node], res: &Resolution, node: NodeId, out: &mut Vec<BindingId>) {
    match &nodes[node as usize] {
        Node::Name(_) => {
            if let Some(bid) = res.node_bid[node as usize] {
                out.push(bid);
            }
        }
        Node::Paren(inner) | Node::Methodname(inner, _) | Node::Index(inner, _, _) => {
            push_target_bases(nodes, res, *inner, out)
        }
        Node::Bin(op, l, r) if matches!(op.as_str(), "and" | "or") => {
            push_target_bases(nodes, res, *l, out);
            push_target_bases(nodes, res, *r, out);
        }
        _ => {}
    }
}

#[inline]
fn record_mutated_root_node(
    nodes: &[Node],
    res: &Resolution,
    node: NodeId,
    edges: &mut Vec<(BindingId, BindingId)>,
    mutated: &mut Vec<BindingId>,
) {
    match &nodes[node as usize] {
        Node::Local(_, values) => {
            for (&bid, &value) in res.node_bids[node as usize].iter().zip(values) {
                push_value_base_edges(nodes, res, value, bid, edges);
            }
        }
        Node::Assign(targets, values) => {
            for &target in targets {
                if matches!(
                    nodes[target as usize],
                    Node::Index(..) | Node::Methodname(..)
                ) {
                    push_target_bases(nodes, res, target, mutated);
                }
            }
            for (&target, &value) in targets.iter().zip(values) {
                if !matches!(nodes[target as usize], Node::Name(_)) {
                    push_named_value_bases(nodes, res, value, mutated);
                } else if let Some(to) = alias_base(nodes, res, target) {
                    push_value_base_edges(nodes, res, value, to, edges);
                }
            }
        }
        Node::Funcstat(target, _) if !matches!(nodes[*target as usize], Node::Name(_)) => {
            push_target_bases(nodes, res, *target, mutated);
        }
        Node::Call(_, args, _) | Node::Return(args) => {
            for &arg in args {
                push_named_value_bases(nodes, res, arg, mutated);
            }
        }
        Node::Forin(_, expressions, _) => {
            for &value in expressions.iter().skip(1) {
                push_named_value_bases(nodes, res, value, mutated);
            }
        }
        Node::Table(fields) => {
            for field in fields {
                match field {
                    storm_lua_syntax::TableField::Arr(v)
                    | storm_lua_syntax::TableField::Name(_, v) => {
                        push_named_value_bases(nodes, res, *v, mutated);
                    }
                    storm_lua_syntax::TableField::KVar(k, v) => {
                        push_named_value_bases(nodes, res, *k, mutated);
                        push_named_value_bases(nodes, res, *v, mutated);
                    }
                }
            }
        }
        _ => {}
    }
}

fn solve_mutated_roots_mask(
    aliases: &mut [u64],
    edges: &[(BindingId, BindingId)],
    mutated: &[BindingId],
) -> u64 {
    loop {
        let mut changed = false;
        for &(to, from) in edges {
            let from_mask = aliases[from as usize];
            if from_mask != 0 {
                let target = &mut aliases[to as usize];
                let next = *target | from_mask;
                if next != *target {
                    *target = next;
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    let mut mutated_mask = 0u64;
    for &bid in mutated {
        mutated_mask |= aliases[bid as usize];
    }
    mutated_mask
}

fn mutated_builtin_roots_mask(ast: &Ast, res: &Resolution, root: NodeId) -> u64 {
    let mut aliases = vec![0u64; res.bindings.len()];
    let mut has_any_api_root = false;
    for (bid, binding) in res.bindings.iter().enumerate().skip(1) {
        if binding.kind == BindingKind::Global {
            if let Some(idx) = api_root_index(ast.strings.get(binding.name)) {
                aliases[bid] = 1u64 << idx;
                has_any_api_root = true;
            }
        }
    }
    if !has_any_api_root {
        return 0;
    }
    let nodes: &[Node] = &ast.nodes;
    let mut edges = Vec::new();
    let mut mutated = Vec::new();
    storm_lua_syntax::ast_utils::walk(ast, root, &mut |node| {
        record_mutated_root_node(nodes, res, node, &mut edges, &mut mutated);
    });
    solve_mutated_roots_mask(&mut aliases, &edges, &mutated)
}

pub fn mutated_builtin_roots(
    ast: &Ast,
    res: &Resolution,
    root: NodeId,
) -> std::collections::HashSet<String> {
    let mask = mutated_builtin_roots_mask(ast, res, root);
    let mut out = std::collections::HashSet::with_capacity(mask.count_ones() as usize);
    for (idx, &name) in API_ROOTS.iter().enumerate() {
        if (mask & (1u64 << idx)) != 0 {
            out.insert(name.to_string());
        }
    }
    out
}

/// Statically proven Vehicle callback phase for an AST node.
///
/// In v0.5.0 (`E4`), `input.*` / `output.*` raise a runtime Lua error outside
/// `onTick`, and `screen.*` raises a runtime Lua error outside `onDraw`.
/// Nodes whose execution is not statically confined to a single host callback
/// remain [`CallbackPhase::Unknown`], where phase-restricted APIs must be
/// treated as `may_throw = true`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CallbackPhase {
    #[default]
    Unknown,
    TickOnly,
    DrawOnly,
}

fn compute_callback_phases(
    ast: &Ast,
    res: &Resolution,
    root: NodeId,
    writes: &[u32],
) -> Vec<CallbackPhase> {
    let nodes: &[Node] = &ast.nodes;
    let mut node_phase = vec![CallbackPhase::Unknown; nodes.len()];
    if (root as usize) >= nodes.len() || !matches!(nodes[root as usize], Node::Block(_)) {
        return node_phase;
    }
    let mut on_tick_bid: Option<BindingId> = None;
    let mut on_draw_bid: Option<BindingId> = None;
    let mut forbidden_global = vec![false; res.bindings.len()];
    for (bid_idx, binding) in res.bindings.iter().enumerate().skip(1) {
        let name = ast.strings.get(binding.name);
        if name == "_ENV" {
            return node_phase;
        }
        if binding.kind == BindingKind::Global {
            match name {
                "onTick" if writes[bid_idx] > 0 => on_tick_bid = Some(bid_idx as BindingId),
                "onDraw" if writes[bid_idx] > 0 => on_draw_bid = Some(bid_idx as BindingId),
                "_G" | "rawget" | "rawset" | "load" | "loadstring" => {
                    forbidden_global[bid_idx] = true;
                }
                _ => {}
            }
        }
    }
    if on_tick_bid.is_none() && on_draw_bid.is_none() {
        return node_phase;
    }

    struct PhaseScan<'a> {
        ast: &'a Ast,
        nodes: &'a [Node],
        res: &'a Resolution,
        on_tick_bid: Option<BindingId>,
        on_draw_bid: Option<BindingId>,
        forbidden_global: &'a [bool],
        aborted: bool,
        on_tick_read: bool,
        on_draw_read: bool,
        on_tick_fns: Vec<NodeId>,
        on_draw_fns: Vec<NodeId>,
        on_tick_valid: bool,
        on_draw_valid: bool,
        non_call_ref: Vec<bool>,
        direct_fn_nodes: FxHashSet<NodeId>,
        non_direct_fn_refs: Vec<(NodeId, usize)>,
        direct_calls: Vec<(BindingId, Option<NodeId>)>,
    }

    impl<'a> PhaseScan<'a> {
        fn check_assign_target(
            &mut self,
            bid: BindingId,
            target_bid: Option<BindingId>,
            exprs: &[NodeId],
            idx: usize,
            is_tick: bool,
        ) {
            if target_bid != Some(bid) {
                return;
            }
            let earlier_clean = exprs
                .iter()
                .take(idx)
                .all(|&e| !matches!(self.nodes[e as usize], Node::Call(..) | Node::Vararg));
            match exprs.get(idx) {
                Some(&expr)
                    if earlier_clean && matches!(self.nodes[expr as usize], Node::Function(..)) =>
                {
                    if is_tick {
                        self.on_tick_fns.push(expr);
                    } else {
                        self.on_draw_fns.push(expr);
                    }
                }
                _ => {
                    if is_tick {
                        self.on_tick_valid = false;
                    } else {
                        self.on_draw_valid = false;
                    }
                }
            }
        }

        fn visit(
            &mut self,
            mut nid: NodeId,
            enclosing_fn: Option<NodeId>,
            mut is_direct_callee_or_def: bool,
        ) {
            loop {
                if self.aborted {
                    return;
                }
                match &self.nodes[nid as usize] {
                    Node::Name(sid) => {
                        if let Some(bid) = self.res.node_bid[nid as usize] {
                            let b = bid as usize;
                            if self.forbidden_global[b] {
                                self.aborted = true;
                                return;
                            }
                            if !self.res.node_write[nid as usize] {
                                if self.on_tick_bid == Some(bid) {
                                    self.on_tick_read = true;
                                } else if self.on_draw_bid == Some(bid) {
                                    self.on_draw_read = true;
                                }
                            }
                            if self.res.bindings[b].function_node.is_some() {
                                if is_direct_callee_or_def {
                                    self.direct_fn_nodes.insert(nid);
                                } else {
                                    self.non_direct_fn_refs.push((nid, b));
                                }
                            }
                        } else if self.ast.strings.get(*sid) == "_ENV" {
                            self.aborted = true;
                        }
                        return;
                    }
                    Node::Num(_)
                    | Node::Str(_)
                    | Node::Nil
                    | Node::Bool(_)
                    | Node::Vararg
                    | Node::Break
                    | Node::Goto(_)
                    | Node::Label(_) => return,
                    Node::Paren(e)
                    | Node::Un(_, e)
                    | Node::Methodname(e, _)
                    | Node::Callstat(e)
                    | Node::Do(e)
                    | Node::Localfunc(_, e) => {
                        nid = *e;
                        is_direct_callee_or_def = false;
                    }
                    Node::Bin(_, l, r) | Node::Index(l, r, _) => {
                        let (l, r) = (*l, *r);
                        self.visit(l, enclosing_fn, false);
                        nid = r;
                        is_direct_callee_or_def = false;
                    }
                    Node::Call(callee, args, method) => {
                        let (callee, is_direct) = (
                            *callee,
                            method.is_none()
                                && matches!(self.nodes[*callee as usize], Node::Name(_)),
                        );
                        if is_direct {
                            if let Some(bid) = self.res.node_bid[callee as usize] {
                                if self.res.bindings[bid as usize].function_node.is_some() {
                                    self.direct_calls.push((bid, enclosing_fn));
                                }
                            }
                        }
                        self.visit(callee, enclosing_fn, is_direct);
                        let len = args.len();
                        if len == 0 {
                            return;
                        }
                        for &arg in &args[..len - 1] {
                            self.visit(arg, enclosing_fn, false);
                        }
                        nid = args[len - 1];
                        is_direct_callee_or_def = false;
                    }
                    Node::Funcstat(target, fn_node) => {
                        let (target, fn_node) = (*target, *fn_node);
                        let target_is_name = matches!(self.nodes[target as usize], Node::Name(_));
                        if target_is_name {
                            let target_bid = self.res.node_bid[target as usize];
                            if let Some(bid) = self.on_tick_bid {
                                if target_bid == Some(bid) {
                                    if matches!(self.nodes[fn_node as usize], Node::Function(..)) {
                                        self.on_tick_fns.push(fn_node);
                                    } else {
                                        self.on_tick_valid = false;
                                    }
                                }
                            }
                            if let Some(bid) = self.on_draw_bid {
                                if target_bid == Some(bid) {
                                    if matches!(self.nodes[fn_node as usize], Node::Function(..)) {
                                        self.on_draw_fns.push(fn_node);
                                    } else {
                                        self.on_draw_valid = false;
                                    }
                                }
                            }
                        }
                        self.visit(target, enclosing_fn, target_is_name);
                        nid = fn_node;
                        is_direct_callee_or_def = false;
                    }
                    Node::Assign(targets, exprs) => {
                        for (idx, &target) in targets.iter().enumerate() {
                            if matches!(self.nodes[target as usize], Node::Name(_)) {
                                let target_bid = self.res.node_bid[target as usize];
                                if let Some(bid) = self.on_tick_bid {
                                    self.check_assign_target(bid, target_bid, exprs, idx, true);
                                }
                                if let Some(bid) = self.on_draw_bid {
                                    self.check_assign_target(bid, target_bid, exprs, idx, false);
                                }
                            }
                        }
                        for &target in targets {
                            self.visit(target, enclosing_fn, false);
                        }
                        for &expr in exprs {
                            self.visit(expr, enclosing_fn, false);
                        }
                        return;
                    }
                    Node::Function(_, _, body) => {
                        self.visit(*body, Some(nid), false);
                        return;
                    }
                    Node::Block(ss) => {
                        for &s in ss {
                            self.visit(s, enclosing_fn, false);
                        }
                        return;
                    }
                    Node::Local(_, es) | Node::Return(es) => {
                        for &e in es {
                            self.visit(e, enclosing_fn, false);
                        }
                        return;
                    }
                    Node::If(arms, eb) => {
                        for arm in arms {
                            self.visit(arm.cond, enclosing_fn, false);
                            self.visit(arm.body, enclosing_fn, false);
                        }
                        if let Some(eb) = eb {
                            nid = *eb;
                            is_direct_callee_or_def = false;
                        } else {
                            return;
                        }
                    }
                    Node::While(a, b) | Node::Repeat(a, b) => {
                        let (a, b) = (*a, *b);
                        self.visit(a, enclosing_fn, false);
                        nid = b;
                        is_direct_callee_or_def = false;
                    }
                    Node::Fornum(_, a, b, c, body) => {
                        let (a, b, c, body) = (*a, *b, *c, *body);
                        self.visit(a, enclosing_fn, false);
                        self.visit(b, enclosing_fn, false);
                        if let Some(c) = c {
                            self.visit(c, enclosing_fn, false);
                        }
                        nid = body;
                        is_direct_callee_or_def = false;
                    }
                    Node::Forin(_, es, body) => {
                        let body = *body;
                        for &e in es {
                            self.visit(e, enclosing_fn, false);
                        }
                        nid = body;
                        is_direct_callee_or_def = false;
                    }
                    Node::Table(fields) => {
                        for field in fields {
                            match field {
                                storm_lua_syntax::ast::TableField::Arr(v)
                                | storm_lua_syntax::ast::TableField::Name(_, v) => {
                                    self.visit(*v, enclosing_fn, false);
                                }
                                storm_lua_syntax::ast::TableField::KVar(k, v) => {
                                    self.visit(*k, enclosing_fn, false);
                                    self.visit(*v, enclosing_fn, false);
                                }
                            }
                        }
                        return;
                    }
                }
            }
        }
    }

    let mut scan = PhaseScan {
        ast,
        nodes,
        res,
        on_tick_bid,
        on_draw_bid,
        forbidden_global: &forbidden_global,
        aborted: false,
        on_tick_read: false,
        on_draw_read: false,
        on_tick_fns: Vec::new(),
        on_draw_fns: Vec::new(),
        on_tick_valid: true,
        on_draw_valid: true,
        non_call_ref: vec![false; res.bindings.len()],
        direct_fn_nodes: FxHashSet::default(),
        non_direct_fn_refs: Vec::new(),
        direct_calls: Vec::new(),
    };
    scan.visit(root, None, false);
    if scan.aborted {
        return node_phase;
    }

    let mut fn_phase: FxHashMap<NodeId, CallbackPhase> = FxHashMap::default();
    let tick_first = match (on_tick_bid, on_draw_bid) {
        (Some(t), Some(d)) => t <= d,
        _ => true,
    };
    let insert_tick = |fn_phase: &mut FxHashMap<NodeId, CallbackPhase>, fns: Vec<NodeId>| {
        if let Some(bid) = on_tick_bid {
            if !scan.on_tick_read
                && scan.on_tick_valid
                && fns.len() == writes[bid as usize] as usize
            {
                for fn_node in fns {
                    fn_phase.insert(fn_node, CallbackPhase::TickOnly);
                }
            }
        }
    };
    let insert_draw = |fn_phase: &mut FxHashMap<NodeId, CallbackPhase>, fns: Vec<NodeId>| {
        if let Some(bid) = on_draw_bid {
            if !scan.on_draw_read
                && scan.on_draw_valid
                && fns.len() == writes[bid as usize] as usize
            {
                for fn_node in fns {
                    fn_phase.insert(fn_node, CallbackPhase::DrawOnly);
                }
            }
        }
    };
    if tick_first {
        insert_tick(&mut fn_phase, scan.on_tick_fns);
        insert_draw(&mut fn_phase, scan.on_draw_fns);
    } else {
        insert_draw(&mut fn_phase, scan.on_draw_fns);
        insert_tick(&mut fn_phase, scan.on_tick_fns);
    }

    if fn_phase.is_empty() {
        return node_phase;
    }

    let mut non_call_ref = scan.non_call_ref;
    for (nid, b) in scan.non_direct_fn_refs {
        if !scan.direct_fn_nodes.contains(&nid) {
            non_call_ref[b] = true;
        }
    }

    let mut helper_fns: Vec<(BindingId, NodeId)> = Vec::new();
    let mut is_helper = vec![false; res.bindings.len()];
    for (bid_idx, binding) in res.bindings.iter().enumerate().skip(1) {
        let Some(fn_node) = binding.function_node else {
            continue;
        };
        if fn_phase.contains_key(&fn_node) || non_call_ref[bid_idx] {
            continue;
        }
        let eligible = match binding.kind {
            BindingKind::Localfunc => writes[bid_idx] == 0,
            BindingKind::Local => writes[bid_idx] == 0,
            BindingKind::Global => {
                let name = ast.strings.get(binding.name);
                let is_host_entrypoint = name == "httpReply"
                    || (name.starts_with("on")
                        && name.as_bytes().get(2).is_some_and(u8::is_ascii_uppercase));
                !is_host_entrypoint && writes[bid_idx] == 1
            }
            _ => false,
        };
        if eligible {
            is_helper[bid_idx] = true;
            helper_fns.push((bid_idx as BindingId, fn_node));
        }
    }

    if !helper_fns.is_empty() {
        // Populate helper call sites directly from the fused PhaseScan pass.
        let mut helper_call_containers: Vec<Vec<Option<NodeId>>> =
            vec![Vec::new(); res.bindings.len()];
        let mut helper_fn_to_bid: FxHashMap<NodeId, BindingId> =
            FxHashMap::with_capacity_and_hasher(helper_fns.len(), Default::default());
        for &(bid, fn_node) in &helper_fns {
            helper_fn_to_bid.entry(fn_node).or_insert(bid);
        }
        for (bid, container) in scan.direct_calls {
            if is_helper[bid as usize] {
                helper_call_containers[bid as usize].push(container);
            }
        }

        // Monotonic fixpoint over helper call sites: None = unreached so far,
        // Some(TickOnly / DrawOnly / Unknown) = joined phase of reached callers.
        let mut helper_state: Vec<Option<CallbackPhase>> = vec![None; res.bindings.len()];
        let join_phase =
            |acc: Option<CallbackPhase>, incoming: CallbackPhase| -> Option<CallbackPhase> {
                Some(match acc {
                    None => incoming,
                    Some(prev) if prev == incoming => prev,
                    Some(_) => CallbackPhase::Unknown,
                })
            };
        for _ in 0..=helper_fns.len() {
            let mut changed = false;
            for &(bid, fn_node) in &helper_fns {
                let sites = &helper_call_containers[bid as usize];
                if sites.is_empty() {
                    continue;
                }
                let mut next = helper_state[bid as usize];
                for &container in sites {
                    let caller_phase = match container {
                        None => Some(CallbackPhase::Unknown),
                        Some(caller_fn) => {
                            if let Some(&root_p) = fn_phase.get(&caller_fn) {
                                Some(root_p)
                            } else {
                                // Find if `caller_fn` is itself one of `helper_fns`.
                                helper_fn_to_bid
                                    .get(&caller_fn)
                                    .map_or(Some(CallbackPhase::Unknown), |&caller_bid| {
                                        helper_state[caller_bid as usize]
                                    })
                            }
                        }
                    };
                    if let Some(cp) = caller_phase {
                        next = join_phase(next, cp);
                    }
                }
                if next != helper_state[bid as usize] {
                    helper_state[bid as usize] = next;
                    if let Some(resolved) = next {
                        fn_phase.insert(fn_node, resolved);
                    }
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        for &(bid, fn_node) in &helper_fns {
            let resolved = helper_state[bid as usize].unwrap_or(CallbackPhase::Unknown);
            fn_phase.insert(fn_node, resolved);
        }
    }

    fn stamp_phases(
        nodes: &[Node],
        mut node: NodeId,
        mut current: CallbackPhase,
        fn_phase: &FxHashMap<NodeId, CallbackPhase>,
        out: &mut [CallbackPhase],
    ) {
        loop {
            out[node as usize] = current;
            match &nodes[node as usize] {
                Node::Name(_)
                | Node::Num(_)
                | Node::Str(_)
                | Node::Nil
                | Node::Bool(_)
                | Node::Vararg
                | Node::Break
                | Node::Goto(_)
                | Node::Label(_) => return,
                Node::Paren(e)
                | Node::Un(_, e)
                | Node::Methodname(e, _)
                | Node::Callstat(e)
                | Node::Do(e)
                | Node::Localfunc(_, e) => {
                    node = *e;
                }
                Node::Bin(_, l, r)
                | Node::Index(l, r, _)
                | Node::While(l, r)
                | Node::Repeat(l, r)
                | Node::Funcstat(l, r) => {
                    let (l, r) = (*l, *r);
                    stamp_phases(nodes, l, current, fn_phase, out);
                    node = r;
                }
                Node::Function(_, _, body) => {
                    current = fn_phase
                        .get(&node)
                        .copied()
                        .unwrap_or(CallbackPhase::Unknown);
                    node = *body;
                }
                Node::Call(callee, args, _) => {
                    let callee = *callee;
                    stamp_phases(nodes, callee, current, fn_phase, out);
                    let len = args.len();
                    if len == 0 {
                        return;
                    }
                    for &arg in &args[..len - 1] {
                        stamp_phases(nodes, arg, current, fn_phase, out);
                    }
                    node = args[len - 1];
                }
                Node::Block(ss) => {
                    for &s in ss {
                        stamp_phases(nodes, s, current, fn_phase, out);
                    }
                    return;
                }
                Node::Local(_, es) | Node::Return(es) => {
                    for &e in es {
                        stamp_phases(nodes, e, current, fn_phase, out);
                    }
                    return;
                }
                Node::Assign(vs, es) => {
                    for &v in vs {
                        stamp_phases(nodes, v, current, fn_phase, out);
                    }
                    for &e in es {
                        stamp_phases(nodes, e, current, fn_phase, out);
                    }
                    return;
                }
                Node::If(arms, eb) => {
                    for arm in arms {
                        stamp_phases(nodes, arm.cond, current, fn_phase, out);
                        stamp_phases(nodes, arm.body, current, fn_phase, out);
                    }
                    if let Some(eb) = eb {
                        node = *eb;
                    } else {
                        return;
                    }
                }
                Node::Fornum(_, a, b, c, body) => {
                    let (a, b, c, body) = (*a, *b, *c, *body);
                    stamp_phases(nodes, a, current, fn_phase, out);
                    stamp_phases(nodes, b, current, fn_phase, out);
                    if let Some(c) = c {
                        stamp_phases(nodes, c, current, fn_phase, out);
                    }
                    node = body;
                }
                Node::Forin(_, es, body) => {
                    let body = *body;
                    for &e in es {
                        stamp_phases(nodes, e, current, fn_phase, out);
                    }
                    node = body;
                }
                Node::Table(fields) => {
                    for field in fields {
                        match field {
                            storm_lua_syntax::ast::TableField::Arr(v)
                            | storm_lua_syntax::ast::TableField::Name(_, v) => {
                                stamp_phases(nodes, *v, current, fn_phase, out);
                            }
                            storm_lua_syntax::ast::TableField::KVar(k, v) => {
                                stamp_phases(nodes, *k, current, fn_phase, out);
                                stamp_phases(nodes, *v, current, fn_phase, out);
                            }
                        }
                    }
                    return;
                }
            }
        }
    }
    stamp_phases(
        nodes,
        root,
        CallbackPhase::Unknown,
        &fn_phase,
        &mut node_phase,
    );
    node_phase
}

pub struct EffectAnalyzer<'a> {
    ast: &'a Ast,
    nodes: &'a [Node],
    res: &'a Resolution,
    root: NodeId,
    pub stable_reads: bool,
    /// bid → 実ノード。bindings の function_node から構築（bid 昇順）。
    pub functions: Vec<Option<NodeId>>,
    /// bid → summary（bid 昇順）。未確定関数は None 以外の初期値を持つ。
    pub summaries: Vec<Option<FunctionSummary>>,
    /// bid → エイリアス名（挿入順の決定性のため Vec で保持。dump はこの順で出力）。
    pub api_alias_order: Vec<(BindingId, String)>,
    api_alias_map: Vec<Option<String>>,
    writes: Vec<u32>,
    node_phase: std::sync::OnceLock<Vec<CallbackPhase>>,
    summary_has_unverified_total_api: Vec<bool>,
}

impl<'a> EffectAnalyzer<'a> {
    pub fn new(ast: &'a Ast, res: &'a Resolution, root: NodeId, stable_reads: bool) -> Self {
        let mut writes = vec![0u32; res.bindings.len()];
        let mut analyzer = Self {
            ast,
            nodes: &ast.nodes,
            res,
            root,
            stable_reads,
            functions: vec![None; res.bindings.len()],
            summaries: vec![None; res.bindings.len()],
            api_alias_order: Vec::new(),
            api_alias_map: vec![None; res.bindings.len()],
            writes: Vec::new(),
            node_phase: std::sync::OnceLock::new(),
            summary_has_unverified_total_api: vec![false; res.bindings.len()],
        };

        // Precompute API root indices per binding once, then fuse occurrence
        // seeding, mutated-root edge collection, and root-block dominance into
        // one preorder traversal of `root`.
        let num_bindings = res.bindings.len();
        let mut binding_api_root_idx = vec![u8::MAX; num_bindings];
        let mut aliases = vec![0u64; num_bindings];
        let mut has_any_api_root = false;
        for (bid, binding) in res.bindings.iter().enumerate().skip(1) {
            if binding.kind == BindingKind::Global {
                if let Some(idx) = api_root_index(ast.strings.get(binding.name)) {
                    binding_api_root_idx[bid] = idx as u8;
                    aliases[bid] = 1u64 << idx;
                    has_any_api_root = true;
                }
            }
        }

        let mut alias_context = RootBlockAliasContext {
            first_read_stmt_plus_one: vec![0; num_bindings],
            has_goto_or_label: false,
        };
        let mut edges = Vec::new();
        let mut mutated = Vec::new();
        {
            struct FusedVisit<'a, 'b> {
                analyzer: &'b mut EffectAnalyzer<'a>,
                has_any_api_root: bool,
                binding_api_root_idx: &'b [u8],
                writes: &'b mut [u32],
                first_read: &'b mut [u32],
                has_goto_or_label: &'b mut bool,
                edges: &'b mut Vec<(BindingId, BindingId)>,
                mutated: &'b mut Vec<BindingId>,
            }

            impl<'a, 'b> FusedVisit<'a, 'b> {
                fn visit(&mut self, mut node: NodeId, in_function: bool, stmt_plus_one: u32) {
                    loop {
                        let n = &self.analyzer.nodes[node as usize];
                        match n {
                            Node::Name(symbol) => {
                                if let Some(bid) = self.analyzer.res.node_bid[node as usize] {
                                    let b = bid as usize;
                                    if self.analyzer.res.node_write[node as usize] {
                                        self.writes[b] += 1;
                                    } else if stmt_plus_one != 0 && self.first_read[b] == 0 {
                                        self.first_read[b] = stmt_plus_one;
                                    }
                                    if self.writes[b] == 0
                                        && self.binding_api_root_idx[b] != u8::MAX
                                        && self.analyzer.api_alias_map[b].is_none()
                                    {
                                        let binding = &self.analyzer.res.bindings[b];
                                        let name = self.analyzer.ast.strings.get(*symbol);
                                        if name != "self"
                                            && self.analyzer.ast.strings.get(binding.name) == name
                                        {
                                            self.analyzer.api_alias_set(bid, name.to_owned());
                                        }
                                    }
                                }
                                return;
                            }
                            Node::Goto(_) | Node::Label(_) => {
                                if stmt_plus_one != 0 && !in_function {
                                    *self.has_goto_or_label = true;
                                }
                                return;
                            }
                            Node::Num(_)
                            | Node::Str(_)
                            | Node::Nil
                            | Node::Bool(_)
                            | Node::Vararg
                            | Node::Break => return,
                            Node::Paren(e)
                            | Node::Un(_, e)
                            | Node::Methodname(e, _)
                            | Node::Callstat(e)
                            | Node::Do(e)
                            | Node::Localfunc(_, e) => {
                                node = *e;
                            }
                            Node::Bin(_, l, r)
                            | Node::Index(l, r, _)
                            | Node::While(l, r)
                            | Node::Repeat(l, r) => {
                                let (l, r) = (*l, *r);
                                self.visit(l, in_function, stmt_plus_one);
                                node = r;
                            }
                            Node::Function(_, _, body) => {
                                self.visit(*body, true, stmt_plus_one);
                                return;
                            }
                            Node::Block(ss) => {
                                for &s in ss {
                                    self.visit(s, in_function, stmt_plus_one);
                                }
                                return;
                            }
                            Node::If(arms, eb) => {
                                for arm in arms {
                                    self.visit(arm.cond, in_function, stmt_plus_one);
                                    self.visit(arm.body, in_function, stmt_plus_one);
                                }
                                if let Some(eb) = eb {
                                    node = *eb;
                                } else {
                                    return;
                                }
                            }
                            Node::Fornum(_, a, b, c, body) => {
                                let (a, b, c, body) = (*a, *b, *c, *body);
                                self.visit(a, in_function, stmt_plus_one);
                                self.visit(b, in_function, stmt_plus_one);
                                if let Some(c) = c {
                                    self.visit(c, in_function, stmt_plus_one);
                                }
                                node = body;
                            }
                            Node::Local(_, es) | Node::Return(es) => {
                                if self.has_any_api_root {
                                    record_mutated_root_node(
                                        self.analyzer.nodes,
                                        self.analyzer.res,
                                        node,
                                        self.edges,
                                        self.mutated,
                                    );
                                }
                                for &e in es {
                                    self.visit(e, in_function, stmt_plus_one);
                                }
                                return;
                            }
                            Node::Assign(vs, es) => {
                                if self.has_any_api_root {
                                    record_mutated_root_node(
                                        self.analyzer.nodes,
                                        self.analyzer.res,
                                        node,
                                        self.edges,
                                        self.mutated,
                                    );
                                }
                                for &v in vs {
                                    self.visit(v, in_function, stmt_plus_one);
                                }
                                for &e in es {
                                    self.visit(e, in_function, stmt_plus_one);
                                }
                                return;
                            }
                            Node::Funcstat(target, fn_node) => {
                                if self.has_any_api_root {
                                    record_mutated_root_node(
                                        self.analyzer.nodes,
                                        self.analyzer.res,
                                        node,
                                        self.edges,
                                        self.mutated,
                                    );
                                }
                                let (target, fn_node) = (*target, *fn_node);
                                self.visit(target, in_function, stmt_plus_one);
                                node = fn_node;
                            }
                            Node::Call(callee, args, _) => {
                                if self.has_any_api_root {
                                    record_mutated_root_node(
                                        self.analyzer.nodes,
                                        self.analyzer.res,
                                        node,
                                        self.edges,
                                        self.mutated,
                                    );
                                }
                                let callee = *callee;
                                self.visit(callee, in_function, stmt_plus_one);
                                let len = args.len();
                                if len == 0 {
                                    return;
                                }
                                for &arg in &args[..len - 1] {
                                    self.visit(arg, in_function, stmt_plus_one);
                                }
                                node = args[len - 1];
                            }
                            Node::Forin(_, es, body) => {
                                if self.has_any_api_root {
                                    record_mutated_root_node(
                                        self.analyzer.nodes,
                                        self.analyzer.res,
                                        node,
                                        self.edges,
                                        self.mutated,
                                    );
                                }
                                let body = *body;
                                for &e in es {
                                    self.visit(e, in_function, stmt_plus_one);
                                }
                                node = body;
                            }
                            Node::Table(fields) => {
                                if self.has_any_api_root {
                                    record_mutated_root_node(
                                        self.analyzer.nodes,
                                        self.analyzer.res,
                                        node,
                                        self.edges,
                                        self.mutated,
                                    );
                                }
                                for field in fields {
                                    match field {
                                        storm_lua_syntax::ast::TableField::Arr(v)
                                        | storm_lua_syntax::ast::TableField::Name(_, v) => {
                                            self.visit(*v, in_function, stmt_plus_one);
                                        }
                                        storm_lua_syntax::ast::TableField::KVar(k, v) => {
                                            self.visit(*k, in_function, stmt_plus_one);
                                            self.visit(*v, in_function, stmt_plus_one);
                                        }
                                    }
                                }
                                return;
                            }
                        }
                    }
                }
            }

            let mut fv = FusedVisit {
                analyzer: &mut analyzer,
                has_any_api_root,
                binding_api_root_idx: &binding_api_root_idx,
                writes: &mut writes,
                first_read: &mut alias_context.first_read_stmt_plus_one,
                has_goto_or_label: &mut alias_context.has_goto_or_label,
                edges: &mut edges,
                mutated: &mut mutated,
            };
            if let Node::Block(ss) = &ast.nodes[root as usize] {
                for (stmt_index, &s) in ss.iter().enumerate() {
                    fv.visit(s, false, (stmt_index + 1) as u32);
                }
            } else {
                fv.visit(root, false, 0);
            }
        }

        let mutated_mask = if has_any_api_root {
            solve_mutated_roots_mask(&mut aliases, &edges, &mutated)
        } else {
            0
        };
        analyzer.api_alias_order.retain(|(bid, _)| {
            let idx = binding_api_root_idx[*bid as usize];
            let is_mutated = idx != u8::MAX && (mutated_mask & (1u64 << idx)) != 0;
            if writes[*bid as usize] == 0 && !is_mutated {
                true
            } else {
                analyzer.api_alias_map[*bid as usize] = None;
                false
            }
        });

        // apiAliases fixpoint（8 周）
        if let Node::Block(ss) = &ast.nodes[root as usize] {
            for _ in 0..8 {
                let mut changed = false;
                for (stmt_index, &s) in ss.iter().enumerate() {
                    let Node::Assign(vs, es) = &ast.nodes[s as usize] else {
                        continue;
                    };
                    for (index, &target) in vs.iter().enumerate() {
                        let expression = es.get(index);
                        let Some(expression) = expression else {
                            continue;
                        };
                        let Node::Name(_) = ast.nodes[target as usize] else {
                            continue;
                        };
                        let Some(tbid) = res.node_bid[target as usize] else {
                            continue;
                        };
                        if writes[tbid as usize] != 1 {
                            continue;
                        }
                        // A binding whose declaration carries an
                        // initializer (a `local` with an initial
                        // value at its position, or a `local
                        // function`) has a definition the write
                        // count does not see: this Assign is then
                        // its second definition, and an alias taken
                        // from it would not hold before the
                        // assignment. The single-definition rule is
                        // only sound when the Assign is the binding's
                        // sole definition.
                        if binding_has_initialized_decl(ast, res, tbid) {
                            continue;
                        }
                        // Dominance: the alias holds only after this
                        // assignment executes. A read of the target
                        // binding in this or any earlier top-level
                        // statement can observe the previous value,
                        // and a chunk-level Goto/Label can skip the
                        // assignment entirely, so neither shape may
                        // register an alias.
                        if alias_context.has_goto_or_label
                            || alias_context.is_read_at_or_before(tbid, stmt_index)
                        {
                            continue;
                        }
                        // Borrow already-proven names while testing this fixed
                        // point. An unchanged target needs no cloned/assembled
                        // qualified name; allocate only for an actual update.
                        let alias = match &ast.nodes[*expression as usize] {
                            Node::Name(_) => res.node_bid[*expression as usize]
                                .and_then(|bid| analyzer.api_alias_get(bid))
                                .map(|name| BuiltinReference {
                                    base: std::borrow::Cow::Borrowed(name),
                                    member: None,
                                }),
                            Node::Index(obj, key, _) => {
                                if let (Node::Name(_), Node::Str(raw)) =
                                    (ast.node(*obj), ast.node(*key))
                                {
                                    res.node_bid[*obj as usize]
                                        .and_then(|bid| analyzer.api_alias_get(bid))
                                        .and_then(|base| {
                                            Some(BuiltinReference {
                                                base: std::borrow::Cow::Borrowed(base),
                                                member: Some(borrowed_member(raw)?),
                                            })
                                        })
                                } else {
                                    None
                                }
                            }
                            _ => None,
                        };
                        if let Some(alias) = alias {
                            if analyzer
                                .api_alias_get(tbid)
                                .is_none_or(|current| !alias.is(current))
                            {
                                let owned = alias.into_text().into_owned();
                                analyzer.api_alias_set(tbid, owned);
                                changed = true;
                            }
                        }
                    }
                }
                if !changed {
                    break;
                }
            }
        }

        analyzer.writes = writes;

        // functions / summaries（bid 昇順。TS は bindings Map の挿入順＝bid 順）
        let mut function_bindings = Vec::new();
        let mut has_non_localfunc = false;
        let mut has_local_funcstat = false;
        for (bid, binding) in res.bindings.iter().enumerate().skip(1) {
            let single_def = match binding.kind {
                BindingKind::Localfunc => res.binding_write_counts[bid] == 0,
                BindingKind::Global | BindingKind::Local => {
                    res.binding_write_counts[bid] == 1
                        && !binding_has_initialized_decl(ast, res, bid as BindingId)
                }
                _ => false,
            };
            if single_def {
                if let Some(fn_) = binding.function_node {
                    analyzer.functions[bid] = Some(fn_);
                    function_bindings.push((bid as BindingId, fn_));
                    if binding.kind != BindingKind::Localfunc {
                        has_non_localfunc = true;
                        if binding.kind == BindingKind::Local {
                            has_local_funcstat = true;
                        }
                    }
                }
            }
        }
        if function_bindings.is_empty() {
            return analyzer;
        }
        let dominated_funcstats = if has_non_localfunc {
            Some(collect_dominated_funcstats_fast(
                ast,
                res,
                root,
                has_local_funcstat,
                Some(alias_context.has_goto_or_label),
            ))
        } else {
            None
        };
        for &(bid, _) in &function_bindings {
            let non_dominated = res.bindings[bid as usize].kind != BindingKind::Localfunc
                && dominated_funcstats
                    .as_ref()
                    .is_none_or(|dom| !dom[bid as usize]);
            analyzer.summaries[bid as usize] = Some(FunctionSummary {
                pure: false,
                total: false,
                reads: Vec::new(),
                writes: Vec::new(),
                calls: false,
                ordered: false,
                may_throw: non_dominated,
                stable: true,
            });
        }
        // A summary depends only on this immutable body, the fixed alias table
        // and summaries read through direct calls. Every such call records its
        // callee binding in Effects.reads, even before its summary has stabilized.
        // Keep a conservative read-dependency set from the first evaluation;
        // repeated rounds may skip a body only while those versions are unchanged.
        let mut versions = vec![0u32; res.bindings.len()];
        let mut dependencies: Vec<Option<Vec<(BindingId, u32)>>> =
            (0..function_bindings.len()).map(|_| None).collect();
        let mut converged = false;
        for _ in 0..20 {
            let mut changed = false;
            // The worklist retains binding order, round count and immediate
            // summary updates. Non-function bindings cannot enter this fixpoint.
            for (function_index, &(bid, fn_)) in function_bindings.iter().enumerate() {
                if dependencies[function_index].as_ref().is_some_and(|deps| {
                    deps.iter()
                        .all(|&(callee, version)| versions[callee as usize] == version)
                }) {
                    continue;
                }
                // functions は「関数ノード」を保持（TS の b.functionNode）。本体 block を開く。
                let body = match &ast.nodes[fn_ as usize] {
                    Node::Function(_, _, b) => *b,
                    _ => unreachable!(),
                };
                let mut e = analyzer.block_effects(body, Some(bid));
                if res.bindings[bid as usize].kind != BindingKind::Localfunc
                    && dominated_funcstats
                        .as_ref()
                        .is_none_or(|dom| !dom[bid as usize])
                {
                    e.may_throw = true;
                }
                match &mut dependencies[function_index] {
                    Some(deps) => {
                        for (callee, version) in deps {
                            *version = versions[*callee as usize];
                        }
                    }
                    slot @ None => {
                        *slot = Some(
                            e.reads
                                .iter()
                                .copied()
                                .filter(|&callee| analyzer.functions[callee as usize].is_some())
                                .map(|callee| (callee, versions[callee as usize]))
                                .collect(),
                        );
                    }
                }
                // TS は effectKey のみで変化判定する（pure/total は effectKey の比較対象外）。
                // 初期値と同一の効果なら更新されず、pure=false total=false が残る。
                // summaries は fixpoint 開始前に全関数 bid へ Some を注入済みのため None はない。
                #[expect(
                    clippy::expect_used,
                    reason = "Every function-body binding is initialized before the fixed-point loop; no user callback runs during analysis"
                )]
                let old = analyzer.summaries[bid as usize]
                    .as_ref()
                    .expect("summaries は初期化済み");
                if !old.same_effect_key(&e) {
                    analyzer.summaries[bid as usize] = Some(FunctionSummary::from_effects(e));
                    versions[bid as usize] += 1;
                    changed = true;
                }
            }
            if !changed {
                converged = true;
                break;
            }
        }
        analyzer.downgrade_unproven_summaries(converged);
        analyzer.compute_unverified_total_api_summaries();

        analyzer
    }

    /// Downgrade summaries whose totality the fixpoint could not prove.
    ///
    /// The fixpoint starts from optimistic initial values
    /// (may_throw = false, calls = false) and recomputes body effects
    /// through the current summaries of direct callees. Along a recursive
    /// call cycle that optimism is self-confirming: a self-recursive
    /// function reads its own still-initial summary, so every body on the
    /// cycle can come out pure and total even though a recursive call may
    /// not return at all (unbounded recursion ends in a stack overflow).
    /// Elimination consumers trusted that totality and dropped live
    /// recursive calls (candidate W, w9 cycle 67).
    ///
    /// A function is downgraded when it sits on, or can reach, a cycle
    /// in the direct-call graph -- edges are the function bindings a
    /// summary reads, the same dependency notion the fixpoint tracks --
    /// because non-return propagates to every caller. Functions that
    /// only reach acyclic summaries keep their proven bits. If the
    /// fixpoint hit its round cap without converging, unstabilized
    /// summaries may still hold optimistic bits, so all are downgraded.
    fn downgrade_unproven_summaries(&mut self, converged: bool) {
        let count = self.res.bindings.len();
        // Out-degree within the function-only call graph, plus the
        // reverse (caller) edges used by the peeling below.
        let mut out_degree = vec![0usize; count];
        let mut callers: Vec<Vec<BindingId>> = vec![Vec::new(); count];
        for (bid, function) in self.functions.iter().enumerate() {
            if function.is_none() {
                continue;
            }
            let Some(summary) = &self.summaries[bid] else {
                continue;
            };
            let mut callees: Vec<BindingId> = summary
                .reads
                .iter()
                .copied()
                .filter(|&callee| self.functions[callee as usize].is_some())
                .collect();
            callees.sort_unstable();
            callees.dedup();
            out_degree[bid] = callees.len();
            for callee in callees {
                callers[callee as usize].push(bid as BindingId);
            }
        }
        // Peel functions that cannot reach a cycle: repeatedly remove
        // sinks. Whatever remains unpeeled can reach a recursive cycle.
        let mut peeled = vec![false; count];
        let mut stack: Vec<BindingId> = (0..count)
            .filter(|&bid| self.functions[bid].is_some() && out_degree[bid] == 0)
            .map(|bid| bid as BindingId)
            .collect();
        while let Some(bid) = stack.pop() {
            if peeled[bid as usize] {
                continue;
            }
            peeled[bid as usize] = true;
            for &caller in &callers[bid as usize] {
                out_degree[caller as usize] -= 1;
                if out_degree[caller as usize] == 0 {
                    stack.push(caller);
                }
            }
        }
        for (bid, summary) in self.summaries.iter_mut().enumerate() {
            if self.functions[bid].is_none() || (converged && peeled[bid]) {
                continue;
            }
            if let Some(summary) = summary {
                summary.pure = false;
                summary.total = false;
                summary.calls = true;
                summary.may_throw = true;
            }
        }
    }

    fn api_alias_get(&self, bid: BindingId) -> Option<&String> {
        self.api_alias_map[bid as usize].as_ref()
    }
    fn api_alias_set(&mut self, bid: BindingId, alias: String) {
        if self.api_alias_map[bid as usize].is_none() {
            self.api_alias_order.push((bid, alias.clone()));
        }
        self.api_alias_map[bid as usize] = Some(alias);
    }

    /// Statically proven Vehicle callback phase at `id` (`Unknown` unless
    /// certified inside `onTick` or `onDraw`).
    pub fn callback_phase(&self, id: NodeId) -> CallbackPhase {
        let phases = self
            .node_phase
            .get_or_init(|| compute_callback_phases(self.ast, self.res, self.root, &self.writes));
        phases
            .get(id as usize)
            .copied()
            .unwrap_or(CallbackPhase::Unknown)
    }

    fn is_lua_integer_literal(&self, id: NodeId) -> bool {
        match self.ast.node(id) {
            Node::Num(raw) => storm_lua_syntax::numeric::integer_literal_value(raw).is_some(),
            Node::Paren(inner) => self.is_lua_integer_literal(*inner),
            Node::Un(op, inner) if op == "-" => self.is_lua_integer_literal(*inner),
            _ => false,
        }
    }

    /// True when `id` is a `Node::Name` resolving to an unmutated integer
    /// numeric-for loop variable (`Node::Fornum` with integer `start` and
    /// `step`), which Lua 5.3 `OP_FORPREP` guarantees is a `LUA_TNUMINT`
    /// (`i64`) on every iteration.
    pub fn is_unmutated_fornum_counter(&self, id: NodeId) -> bool {
        let Node::Name(_) = self.ast.node(id) else {
            return false;
        };
        let Some(bid) = self.res.node_bid.get(id as usize).copied().flatten() else {
            return false;
        };
        let binding = self.res.binding(bid);
        binding.kind == BindingKind::For
            && self
                .res
                .binding_write_counts
                .get(bid as usize)
                .copied()
                .unwrap_or(1)
                == 0
            && binding
                .decl_node
                .is_some_and(|decl| match self.ast.node(decl) {
                    Node::Fornum(_, start, _, step, _) => {
                        self.is_lua_integer_literal(*start)
                            && step.is_none_or(|s| self.is_lua_integer_literal(s))
                    }
                    _ => false,
                })
    }

    /// 証明済み single-write エイリアスのみを通してビルトイン root/member を解決する。
    pub fn resolve_builtin_reference(&self, x: NodeId) -> Option<String> {
        self.builtin_reference(x)
            .map(|value| value.into_text().into_owned())
    }
    fn body_has_unverified_total_api(&self, body: NodeId) -> bool {
        let mut stack = vec![body];
        while let Some(node) = stack.pop() {
            if matches!(self.ast.node(node), Node::Function(..)) {
                continue;
            }
            if let Node::Call(function, args, None) = self.ast.node(node) {
                if let Some(full) = self.builtin_reference(*function) {
                    if is_total_api(&full) && !self.total_api_args_acceptable(&full, args) {
                        return true;
                    }
                }
            }
            for_each_child(self.ast, node, &mut |child| stack.push(child));
        }
        false
    }

    fn compute_unverified_total_api_summaries(&mut self) {
        let count = self.res.bindings.len();
        for bid in 1..count {
            let Some(fn_node) = self.functions[bid] else {
                continue;
            };
            let Node::Function(_, _, body) = &self.ast.nodes[fn_node as usize] else {
                continue;
            };
            if self.body_has_unverified_total_api(*body) {
                self.summary_has_unverified_total_api[bid] = true;
            }
        }
        loop {
            let mut changed = false;
            for bid in 1..count {
                if self.summary_has_unverified_total_api[bid] || self.functions[bid].is_none() {
                    continue;
                }
                let Some(summary) = &self.summaries[bid] else {
                    continue;
                };
                if summary
                    .reads
                    .iter()
                    .any(|&callee| self.summary_has_unverified_total_api[callee as usize])
                {
                    self.summary_has_unverified_total_api[bid] = true;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
    }

    #[inline]
    fn builtin_reference(&self, x: NodeId) -> Option<BuiltinReference<'_>> {
        match &self.nodes[x as usize] {
            Node::Name(_) => Some(BuiltinReference {
                base: std::borrow::Cow::Borrowed(
                    self.api_alias_get(self.res.node_bid[x as usize]?)?,
                ),
                member: None,
            }),
            Node::Index(obj, key, _) => {
                let Node::Str(raw) = &self.nodes[*key as usize] else {
                    return None;
                };
                if let Node::Name(_) = &self.nodes[*obj as usize] {
                    let base = self.api_alias_get(self.res.node_bid[*obj as usize]?)?;
                    return Some(BuiltinReference {
                        base: std::borrow::Cow::Borrowed(base),
                        member: Some(borrowed_member(raw)?),
                    });
                }
                let base = self.builtin_reference(*obj)?.into_text();
                Some(BuiltinReference {
                    base,
                    member: Some(borrowed_member(raw)?),
                })
            }
            _ => None,
        }
    }

    /// Whether a call proven to name a TOTAL_API builtin can still throw
    /// on its arguments alone. Every TOTAL_API entry needs at least one
    /// argument, and the math members additionally reject statically
    /// non-numeric arguments (Lua coerces only numbers and numeric
    /// strings) in the positions the implementation actually checks:
    /// the first argument for the unary members, both fixed arguments
    /// for atan (whose optional second argument is checked unless
    /// nil), and every argument for max/min — which also fail when a
    /// number is compared against a string, since lua_compare applies
    /// no coercion. A trailing Call/Vararg may expand to zero values,
    /// so an argument count resting on it proves nothing. Argument
    /// shapes whose type is not statically known stay unjudged,
    /// matching the catalog's standing contract for dynamic values.
    fn total_api_call_throws(&self, full: &BuiltinReference<'_>, args: &[NodeId]) -> bool {
        if !is_total_api(full) {
            return true;
        }
        let fixed = match args.last() {
            Some(&last) if matches!(self.ast.node(last), Node::Call(..) | Node::Vararg) => {
                args.len() - 1
            }
            _ => args.len(),
        };
        if fixed == 0 {
            return true;
        }
        let (root, member) = full.parts();
        if root == "math" {
            match member {
                Some("max" | "min") => {
                    for &arg in &args[..fixed] {
                        if self.statically_non_numeric(arg) == Some(true) {
                            return true;
                        }
                    }
                    // max/min also compare their arguments pairwise
                    // with lua_compare, which applies no numeric
                    // coercion: a number compared against any string
                    // fails, even against a numeric string (which the
                    // check above accepts as numeric).
                    let has_number = args[..fixed].iter().any(|&arg| self.statically_number(arg));
                    let has_string = args[..fixed].iter().any(|&arg| self.statically_string(arg));
                    if has_number && has_string {
                        return true;
                    }
                }
                Some("atan") => {
                    // atan's optional second argument is type-checked
                    // like the first when it is present and not nil
                    // (luaL_optnumber substitutes a default for nil).
                    for &arg in &args[..1] {
                        if self.statically_non_numeric(arg) == Some(true) {
                            return true;
                        }
                    }
                    if fixed >= 2
                        && !self.statically_nil(args[1])
                        && self.statically_non_numeric(args[1]) == Some(true)
                    {
                        return true;
                    }
                }
                _ => {
                    // The remaining unary members consume only the
                    // first argument; extra arguments are ignored.
                    for &arg in &args[..1] {
                        if self.statically_non_numeric(arg) == Some(true) {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    /// Whether the expression is statically a number (a numeric string
    /// does not count: comparisons do not coerce).
    fn statically_number(&self, x: NodeId) -> bool {
        match self.ast.node(x) {
            Node::Num(_) => true,
            Node::Paren(inner) => self.statically_number(*inner),
            Node::Un(op, inner) if op.as_str() == "-" => self.statically_number(*inner),
            _ => false,
        }
    }

    /// Whether the expression is statically a string.
    fn statically_string(&self, x: NodeId) -> bool {
        match self.ast.node(x) {
            Node::Str(_) => true,
            Node::Paren(inner) => self.statically_string(*inner),
            Node::Bin(op, _, _) if op.as_str() == ".." => true,
            _ => false,
        }
    }

    /// Whether the expression is statically nil.
    fn statically_nil(&self, x: NodeId) -> bool {
        match self.ast.node(x) {
            Node::Nil => true,
            Node::Paren(inner) => self.statically_nil(*inner),
            _ => false,
        }
    }

    /// Merge the effects of the implicit iterator call a generic-for
    /// performs each step: a proven builtin classifies like a direct
    /// call, a known local iterator contributes its summary, and
    /// anything else is an unknown call.
    fn iterator_call_into<const READS: bool>(&self, iter: NodeId, e: &mut Effects) {
        if let Some(full) = self.builtin_reference(iter) {
            if full.starts_with("screen.")
                && !full.is("screen.getWidth")
                && !full.is("screen.getHeight")
            {
                e.calls = true;
                e.ordered = true;
                if !e.may_throw && self.callback_phase(iter) != CallbackPhase::DrawOnly {
                    e.may_throw = true;
                }
                e.stable = false;
                return;
            }
            if is_pure_api(&full) {
                if !e.may_throw
                    && (!is_total_api(&full)
                        || (full.starts_with("input.")
                            && self.callback_phase(iter) != CallbackPhase::TickOnly))
                {
                    e.may_throw = true;
                }
                e.stable &= self.stable_reads
                    || (!full.starts_with("input.") && !full.starts_with("property."));
                return;
            }
            if is_effect_api(&full) {
                e.calls = true;
                if !e.may_throw && self.callback_phase(iter) != CallbackPhase::TickOnly {
                    e.may_throw = true;
                }
                e.stable = false;
                return;
            }
        }
        if let (Node::Name(_), Some(bid)) = (
            &self.ast.nodes[iter as usize],
            self.res.node_bid[iter as usize],
        ) {
            if let Some(s) = &self.summaries[bid as usize] {
                if READS {
                    e.reads.extend_from_slice(&s.reads);
                }
                e.writes.extend_from_slice(&s.writes);
                e.calls |= s.calls;
                e.ordered |= s.ordered;
                e.may_throw |= s.may_throw;
                e.stable &= s.stable;
                return;
            }
        }
        e.calls = true;
        e.may_throw = true;
        e.stable = false;
    }

    /// テーブルコンストラクタのキーとして静的に合法と証明できるか。
    /// リテラル（文字列・数値・真偽値・テーブル・関数）は常に合法な
    /// キーであり、nil は常に違法、それ以外は実行時に決まるため
    /// 保守的に「証明できない」として扱う（Q03）。
    fn statically_legal_table_key(&self, x: NodeId) -> bool {
        match self.ast.node(x) {
            Node::Str(_) | Node::Num(_) | Node::Bool(_) | Node::Table(_) | Node::Function(..) => {
                true
            }
            Node::Paren(inner) => self.statically_legal_table_key(*inner),
            _ => false,
        }
    }

    /// Some(true) when the expression is statically a value the numeric
    /// builtins reject, Some(false) when it is statically numeric, None
    /// when its type is not statically known.
    fn statically_non_numeric(&self, x: NodeId) -> Option<bool> {
        match self.ast.node(x) {
            Node::Num(_) => Some(false),
            Node::Str(raw) => decode_lua_string(raw).map(|s| !lua_numeric_string(&s)),
            Node::Nil | Node::Bool(_) | Node::Table(_) | Node::Function(..) => Some(true),
            Node::Paren(inner) => self.statically_non_numeric(*inner),
            Node::Un(op, inner) if op.as_str() == "-" => self.statically_non_numeric(*inner),
            _ => None,
        }
    }

    /// Parses a statically known finite Lua numeric literal or numeric string
    /// into its IEEE-754 `f64` value (using the exact Lua hex/decimal parser so
    /// subnormal underflow to `0.0` and overflow to `inf` are observed).
    fn statically_numeric_f64(&self, x: NodeId) -> Option<f64> {
        match self.ast.node(x) {
            Node::Num(raw) => {
                let v = storm_lua_syntax::numeric::num_val(raw);
                v.is_finite().then_some(v)
            }
            Node::Str(raw) => {
                let decoded = decode_lua_string(raw)?;
                if !lua_numeric_string(&decoded) {
                    return None;
                }
                let t = decoded.trim_matches(|c: char| {
                    matches!(c, ' ' | '\t' | '\n' | '\u{b}' | '\u{c}' | '\r')
                });
                let v = storm_lua_syntax::numeric::num_val(t);
                v.is_finite().then_some(v)
            }
            Node::Paren(inner) => self.statically_numeric_f64(*inner),
            Node::Un(op, inner) if op.as_str() == "-" => {
                self.statically_numeric_f64(*inner).map(|v| -v)
            }
            _ => None,
        }
    }

    /// True only when `for i = a, b, c do` is statically guaranteed to terminate
    /// without throwing: finite numeric bounds, non-zero finite step, no
    /// floating-point ULP stagnation (`start + step != start && limit + step != limit`),
    /// and no Lua 5.3 64-bit signed integer `OP_FORLOOP` wraparound near `i64::MAX`/`i64::MIN`.
    fn fornum_statically_terminates(&self, a: NodeId, b: NodeId, c: Option<NodeId>) -> bool {
        let Some(start) = self.statically_numeric_f64(a) else {
            return false;
        };
        let Some(limit) = self.statically_numeric_f64(b) else {
            return false;
        };
        let Some(step) = c.map_or(Some(1.0), |s| self.statically_numeric_f64(s)) else {
            return false;
        };
        if step == 0.0 {
            return false;
        }
        let next_start = start + step;
        let next_limit = limit + step;
        if !(next_start.is_finite()
            && next_limit.is_finite()
            && next_start != start
            && next_limit != limit)
        {
            return false;
        }
        // Guard against interior IEEE-754 half-ULP ties (e.g.
        // `for i = 9007199254740991.0, 9007199254740994.0, 1.0 do end`,
        // which passes endpoint checks but stalls at `2^53`).
        let max_abs = start.abs().max(limit.abs());
        if step.abs() <= max_abs * f64::EPSILON {
            return false;
        }
        // Lua 5.3 integer `for` uses wrapping 64-bit signed addition (`i + step`).
        // Because `ULP(2^63) == 2048.0`, a large step like `4096` passes the `f64`
        // ULP check above even when `i + step` wraps past `i64::MAX`/`i64::MIN`
        // (including when `forlimit` clamps a float limit such as `-9223372036854775808`
        // or `1e30` to `i64::MIN`/`i64::MAX`). Reject any limit within `|step| + 2048.0`
        // of the 64-bit signed wrap boundary in the direction of `step`.
        if step > 0.0 && limit >= (i64::MAX as f64) - step - 2048.0 {
            return false;
        }
        if step < 0.0 && limit <= (i64::MIN as f64) - step + 2048.0 {
            return false;
        }
        true
    }

    // A single accumulator avoids a Vec<Effects> and two binding-vector
    // allocations per expression. No results are cached across mutable summary
    // fixpoint iterations or changes to the public stable_reads setting.
    #[inline(always)]
    fn expr_into_fast<const READS: bool>(&self, x: NodeId, e: &mut Effects) {
        match &self.nodes[x as usize] {
            Node::Name(_) => {
                if READS {
                    if let Some(bid) = self.res.node_bid[x as usize] {
                        e.reads.push(bid);
                    }
                }
            }
            Node::Num(_)
            | Node::Str(_)
            | Node::Nil
            | Node::Bool(_)
            | Node::Vararg
            | Node::Function(..) => {}
            _ => self.expr_into::<READS>(x, e),
        }
    }

    fn expr_into<const READS: bool>(&self, mut x: NodeId, e: &mut Effects) {
        loop {
            match &self.nodes[x as usize] {
                Node::Name(_) => {
                    if READS {
                        if let Some(bid) = self.res.node_bid[x as usize] {
                            e.reads.push(bid);
                        }
                    }
                    return;
                }
                Node::Num(_)
                | Node::Str(_)
                | Node::Nil
                | Node::Bool(_)
                | Node::Vararg
                | Node::Function(..) => return,
                Node::Paren(inner) => {
                    x = *inner;
                }
                Node::Un(op, inner) => {
                    if !e.may_throw && matches!(op.as_str(), "-" | "#" | "~") {
                        e.may_throw = true;
                    }
                    x = *inner;
                }
                Node::Bin(op, l, r) => {
                    if !e.may_throw && !matches!(op.as_str(), "and" | "or" | "==" | "~=") {
                        e.may_throw = true;
                    }
                    let (l, r) = (*l, *r);
                    self.expr_into_fast::<READS>(l, e);
                    x = r;
                }
                Node::Index(obj, key, _) => {
                    e.may_throw = true;
                    let (obj, key) = (*obj, *key);
                    if matches!(
                        &self.nodes[key as usize],
                        Node::Num(_)
                            | Node::Str(_)
                            | Node::Nil
                            | Node::Bool(_)
                            | Node::Vararg
                            | Node::Function(..)
                    ) {
                        x = obj;
                    } else {
                        self.expr_into_fast::<READS>(obj, e);
                        x = key;
                    }
                }
                Node::Table(fs) => {
                    for f in fs {
                        match f {
                            storm_lua_syntax::ast::TableField::Arr(v)
                            | storm_lua_syntax::ast::TableField::Name(_, v) => {
                                self.expr_into_fast::<READS>(*v, e);
                            }
                            storm_lua_syntax::ast::TableField::KVar(k, v) => {
                                self.expr_into_fast::<READS>(*k, e);
                                self.expr_into_fast::<READS>(*v, e);
                                // コンストラクタ自身の格納も投げうる: キーが
                                // nil（や NaN）だと `table index is nil` で
                                // エラーになる（Q03）。静的に合法と証明できる
                                // リテラルキー以外のキーは送出可能として扱う。
                                if !e.may_throw && !self.statically_legal_table_key(*k) {
                                    e.may_throw = true;
                                }
                            }
                        }
                    }
                    return;
                }
                Node::Call(function, args, method) => {
                    if method.is_some() {
                        self.expr_into_fast::<READS>(*function, e);
                        for &arg in args {
                            self.expr_into_fast::<READS>(arg, e);
                        }
                        e.calls = true;
                        e.may_throw = true;
                        e.stable = false;
                        return;
                    }
                    let full = match &self.nodes[*function as usize] {
                        Node::Name(_) => {
                            let bid = self.res.node_bid[*function as usize];
                            if READS {
                                if let Some(b) = bid {
                                    e.reads.push(b);
                                }
                            }
                            bid.and_then(|b| self.api_alias_get(b))
                                .map(|base| BuiltinReference {
                                    base: std::borrow::Cow::Borrowed(base),
                                    member: None,
                                })
                        }
                        Node::Index(obj, key, _)
                            if matches!(self.nodes[*obj as usize], Node::Name(_))
                                && matches!(self.nodes[*key as usize], Node::Str(_)) =>
                        {
                            let obj_bid = self.res.node_bid[*obj as usize];
                            if READS {
                                if let Some(b) = obj_bid {
                                    e.reads.push(b);
                                }
                            }
                            let res_ref =
                                obj_bid
                                    .and_then(|b| self.api_alias_get(b))
                                    .and_then(|base| {
                                        let Node::Str(raw) = &self.nodes[*key as usize] else {
                                            unreachable!()
                                        };
                                        Some(BuiltinReference {
                                            base: std::borrow::Cow::Borrowed(base),
                                            member: Some(borrowed_member(raw)?),
                                        })
                                    });
                            if res_ref.is_none() {
                                e.may_throw = true;
                            }
                            res_ref
                        }
                        _ => {
                            let full = self.builtin_reference(*function);
                            // A proven builtin's callee lookup is total. Only suppress the
                            // callee's throw bit, never a previous sibling's or argument's.
                            let preceding_throw = e.may_throw;
                            self.expr_into::<READS>(*function, e);
                            if full.is_some() {
                                e.may_throw = preceding_throw;
                            }
                            full
                        }
                    };
                    for &arg in args {
                        self.expr_into_fast::<READS>(arg, e);
                    }
                    if let Some(full) = &full {
                        if full.starts_with("screen.")
                            && !full.is("screen.getWidth")
                            && !full.is("screen.getHeight")
                        {
                            e.calls = true;
                            e.ordered = true;
                            if !e.may_throw && self.callback_phase(x) != CallbackPhase::DrawOnly {
                                e.may_throw = true;
                            }
                            e.stable = false;
                            return;
                        }
                        if is_pure_api(full) {
                            if !e.may_throw
                                && (self.total_api_call_throws(full, args)
                                    || (full.starts_with("input.")
                                        && self.callback_phase(x) != CallbackPhase::TickOnly))
                            {
                                e.may_throw = true;
                            }
                            e.stable &= self.stable_reads
                                || (!full.starts_with("input.") && !full.starts_with("property."));
                            return;
                        }
                        if is_effect_api(full) {
                            e.calls = true;
                            if !e.may_throw && self.callback_phase(x) != CallbackPhase::TickOnly {
                                e.may_throw = true;
                            }
                            e.stable = false;
                            return;
                        }
                    }
                    if let (Node::Name(_), Some(bid)) = (
                        &self.nodes[*function as usize],
                        self.res.node_bid[*function as usize],
                    ) {
                        if let Some(s) = &self.summaries[bid as usize] {
                            if READS {
                                e.reads.extend_from_slice(&s.reads);
                            }
                            e.writes.extend_from_slice(&s.writes);
                            e.calls |= s.calls;
                            e.ordered |= s.ordered;
                            e.may_throw |= s.may_throw;
                            e.stable &= s.stable;
                            return;
                        }
                    }
                    e.calls = true;
                    e.may_throw = true;
                    e.stable = false;
                    return;
                }
                _ => {
                    for_each_child(self.ast, x, &mut |q| self.expr_into::<READS>(q, e));
                    return;
                }
            }
        }
    }

    #[cfg(test)]
    fn allocating_expr_into<const READS: bool>(&self, x: NodeId, e: &mut Effects) {
        match &self.ast.nodes[x as usize] {
            Node::Name(_) => {
                if let Some(bid) = self.res.node_bid[x as usize] {
                    if READS {
                        e.reads.push(bid);
                    }
                }
            }
            Node::Num(_)
            | Node::Str(_)
            | Node::Nil
            | Node::Bool(_)
            | Node::Vararg
            | Node::Function(..) => {}
            Node::Paren(x) => self.allocating_expr_into::<READS>(*x, e),
            Node::Table(fs) => {
                for f in fs {
                    match f {
                        storm_lua_syntax::ast::TableField::Arr(v)
                        | storm_lua_syntax::ast::TableField::Name(_, v) => {
                            self.allocating_expr_into::<READS>(*v, e);
                        }
                        storm_lua_syntax::ast::TableField::KVar(k, v) => {
                            self.allocating_expr_into::<READS>(*k, e);
                            self.allocating_expr_into::<READS>(*v, e);
                        }
                    }
                }
            }
            Node::Index(obj, key, _) => {
                self.allocating_expr_into::<READS>(*obj, e);
                self.allocating_expr_into::<READS>(*key, e);
                e.may_throw = true;
            }
            Node::Un(op, x) => {
                self.allocating_expr_into::<READS>(*x, e);
                e.may_throw |= matches!(op.as_str(), "-" | "#" | "~");
            }
            Node::Bin(op, l, r) => {
                self.allocating_expr_into::<READS>(*l, e);
                self.allocating_expr_into::<READS>(*r, e);
                e.may_throw |= !matches!(op.as_str(), "and" | "or" | "==" | "~=");
            }
            Node::Call(function, args, _) => {
                let full = self.resolve_builtin_reference(*function);
                // A proven builtin's callee lookup is total. Only suppress the
                // callee's throw bit, never a previous sibling's or argument's.
                let preceding_throw = e.may_throw;
                self.allocating_expr_into::<READS>(*function, e);
                if full.is_some() {
                    e.may_throw = preceding_throw;
                }
                for &arg in args {
                    self.allocating_expr_into::<READS>(arg, e);
                }
                if let Some(full) = full.as_deref() {
                    if full.starts_with("screen.")
                        && full != "screen.getWidth"
                        && full != "screen.getHeight"
                    {
                        e.calls = true;
                        e.ordered = true;
                        e.may_throw |= self.callback_phase(x) != CallbackPhase::DrawOnly;
                        e.stable = false;
                        return;
                    }
                    if PURE_API.contains(&full) {
                        let reference = BuiltinReference {
                            base: std::borrow::Cow::Borrowed(full),
                            member: None,
                        };
                        e.may_throw |= self.total_api_call_throws(&reference, args)
                            || (full.starts_with("input.")
                                && self.callback_phase(x) != CallbackPhase::TickOnly);
                        e.stable &= self.stable_reads
                            || (!full.starts_with("input.") && !full.starts_with("property."));
                        return;
                    }
                    if EFFECT_API.contains(&full) {
                        e.calls = true;
                        e.may_throw |= self.callback_phase(x) != CallbackPhase::TickOnly;
                        e.stable = false;
                        return;
                    }
                }
                if let (Node::Name(_), Some(bid)) = (
                    &self.ast.nodes[*function as usize],
                    self.res.node_bid[*function as usize],
                ) {
                    if let Some(s) = &self.summaries[bid as usize] {
                        if READS {
                            e.reads.extend_from_slice(&s.reads);
                        }
                        e.writes.extend_from_slice(&s.writes);
                        e.calls |= s.calls;
                        e.ordered |= s.ordered;
                        e.may_throw |= s.may_throw;
                        e.stable &= s.stable;
                        return;
                    }
                }
                e.calls = true;
                e.may_throw = true;
                e.stable = false;
            }
            _ => for_each_child(self.ast, x, &mut |q| {
                self.allocating_expr_into::<READS>(q, e)
            }),
        }
    }

    fn statement_into<const READS: bool>(&self, statement: NodeId, e: &mut Effects) {
        match &self.ast.nodes[statement as usize] {
            Node::Local(_, es) => {
                for &x in es {
                    self.expr_into::<READS>(x, e);
                }
                // A declaration is a definition: consumers that track
                // per-binding writes must see the declared bids, like
                // an Assign to the same names. Without this, a pass
                // checking intervening writes (captured-use hoisting,
                // candidate Z in cycle 67) could move a use of the
                // binding to before its declaration, which then
                // overwrote the moved value.
                if let Some(bids) = self.res.node_bids.get(statement as usize) {
                    e.writes.extend(bids.iter().copied());
                }
            }
            Node::Return(es) => {
                for &x in es {
                    self.expr_into::<READS>(x, e);
                }
            }
            Node::Assign(vs, es) => {
                for &x in es {
                    self.expr_into::<READS>(x, e);
                }
                for &v in vs {
                    if let Node::Name(_) = self.ast.nodes[v as usize] {
                        if let Some(bid) = self.res.node_bid[v as usize] {
                            e.writes.push(bid);
                        }
                    } else {
                        // Preserve the existing lvalue analysis contract: only
                        // reads/calls are merged and an indexed store may throw.
                        let mut target = empty_effects();
                        self.expr_into::<READS>(v, &mut target);
                        if READS {
                            e.reads.extend(target.reads);
                        }
                        e.calls |= target.calls;
                        e.may_throw = true;
                    }
                }
            }
            Node::Callstat(x) => self.expr_into::<READS>(*x, e),
            Node::If(arms, otherwise) => {
                for arm in arms {
                    self.expr_into::<READS>(arm.cond, e);
                    self.block_into::<READS>(arm.body, e);
                }
                if let Some(body) = otherwise {
                    self.block_into::<READS>(*body, e);
                }
            }
            Node::While(condition, body) => {
                self.expr_into::<READS>(*condition, e);
                self.block_into::<READS>(*body, e);
                e.may_throw = true;
            }
            Node::Repeat(body, condition) => {
                self.block_into::<READS>(*body, e);
                self.expr_into::<READS>(*condition, e);
                e.may_throw = true;
            }
            Node::Goto(_) => {
                e.may_throw = true;
            }
            Node::Do(body) => self.block_into::<READS>(*body, e),
            Node::Fornum(_, a, b, c, body) => {
                self.expr_into::<READS>(*a, e);
                self.expr_into::<READS>(*b, e);
                if let Some(c) = c {
                    self.expr_into::<READS>(*c, e);
                }
                if !self.fornum_statically_terminates(*a, *b, *c) {
                    e.may_throw = true;
                }
                self.block_into::<READS>(*body, e);
            }
            Node::Forin(_, es, body) => {
                for &x in es {
                    self.expr_into::<READS>(x, e);
                }
                // The generic-for protocol calls the iterator itself
                // (with the state and control values) once per step;
                // count that implicit call's effects as well.
                if let Some(&iter) = es.first() {
                    self.iterator_call_into::<READS>(iter, e);
                }
                // Termination of a generic-for loop is unprovable in general,
                // and even pure/TOTAL_API iterators can hang or throw on their
                // implicit state/control arguments.
                e.may_throw = true;
                self.block_into::<READS>(*body, e);
            }
            Node::Funcstat(target, _) => {
                // A function statement is an assignment to its target:
                // consumers that track per-binding writes (available
                // expressions, forwarding, dead-store analysis) must see
                // the definition as a write, like an Assign to the same
                // target. The body does not execute at definition time,
                // so its effects are not merged.
                match &self.ast.nodes[*target as usize] {
                    Node::Name(_) => {
                        if let Some(bid) = self.res.node_bid[*target as usize] {
                            e.writes.push(bid);
                        }
                    }
                    _ => {
                        // Preserve the Assign lvalue contract for indexed
                        // targets: only reads/calls are merged and an
                        // indexed store may throw.
                        let mut target_effects = empty_effects();
                        self.expr_into::<READS>(*target, &mut target_effects);
                        if READS {
                            e.reads.extend(target_effects.reads);
                        }
                        e.calls |= target_effects.calls;
                        e.may_throw = true;
                    }
                }
            }
            Node::Localfunc(..) => {
                // The resolver records the defined binding on the
                // statement node itself.
                if let Some(bid) = self.res.node_bid[statement as usize] {
                    e.writes.push(bid);
                }
            }
            _ => {}
        }
    }

    fn block_into<const READS: bool>(&self, block: NodeId, e: &mut Effects) {
        let Node::Block(statements) = &self.ast.nodes[block as usize] else {
            unreachable!()
        };
        for &statement in statements {
            self.statement_into::<READS>(statement, e);
        }
    }

    fn expr_effects(&self, x: NodeId, _current_fn: Option<BindingId>) -> Effects {
        let mut e = empty_effects();
        self.expr_effects_into(x, &mut e);
        e
    }

    fn expr_effects_into(&self, x: NodeId, out: &mut Effects) {
        refill_effects(out);
        self.expr_into::<true>(x, out);
        normalize_effects_in_place(out);
    }

    fn statement_effects(&self, statement: NodeId, _current_fn: Option<BindingId>) -> Effects {
        let mut e = empty_effects();
        self.statement_effects_into(statement, &mut e);
        e
    }

    fn statement_effects_into(&self, statement: NodeId, out: &mut Effects) {
        refill_effects(out);
        self.statement_into::<true>(statement, out);
        normalize_effects_in_place(out);
    }

    fn block_effects(&self, block: NodeId, _current_fn: Option<BindingId>) -> Effects {
        let mut e = empty_effects();
        self.block_into::<true>(block, &mut e);
        normalize_effects(e)
    }

    /// Public read-only view of expression effects for optimization passes.
    pub fn effects_for_expr(&self, x: NodeId) -> Effects {
        self.expr_effects(x, None)
    }

    /// Borrowing-output form of [`Self::effects_for_expr`]: the result is
    /// written into the caller-owned `out` accumulator (its previous
    /// contents are discarded, its vector capacities are kept), so a hot
    /// loop can reuse one accumulator instead of allocating two binding
    /// vectors per query. The value is computed fresh from the analyzer's
    /// current state on every call -- public analysis state (`summaries`,
    /// `stable_reads`, ...) stays mutable and no result is ever cached
    /// across calls.
    pub fn effects_for_expr_into(&self, x: NodeId, out: &mut Effects) {
        self.expr_effects_into(x, out);
    }

    /// Public read-only view of statement effects for optimization passes.
    pub fn effects_for_statement(&self, statement: NodeId) -> Effects {
        self.statement_effects(statement, None)
    }

    /// Borrowing-output form of [`Self::effects_for_statement`]; see
    /// [`Self::effects_for_expr_into`] for the contract.
    pub fn effects_for_statement_into(&self, statement: NodeId, out: &mut Effects) {
        self.statement_effects_into(statement, out);
    }

    pub fn is_pure(&self, x: NodeId) -> bool {
        // Queries use the same effect rules without collecting/sorting binding
        // reads that their boolean answer cannot observe. Writes are retained.
        let mut e = empty_effects();
        self.expr_into::<false>(x, &mut e);
        !e.calls && !e.ordered && e.writes.is_empty()
    }

    pub fn is_movable(&self, x: NodeId) -> bool {
        let mut e = empty_effects();
        self.expr_into::<false>(x, &mut e);
        !e.calls && !e.ordered && e.writes.is_empty() && !e.may_throw && e.stable
    }

    /// Whether a call proven to name a TOTAL_API builtin has only
    /// arguments that statically cannot make it throw. This is the
    /// acceptance mirror of `total_api_call_throws`: that oracle answers
    /// "definitely throws" and deliberately leaves dynamically typed
    /// arguments unjudged, so it cannot ground a may-throw claim.
    fn total_api_args_acceptable(&self, full: &BuiltinReference<'_>, args: &[NodeId]) -> bool {
        let has_trailing_multi = args
            .last()
            .is_some_and(|&last| matches!(self.ast.node(last), Node::Call(..) | Node::Vararg));
        let fixed = if has_trailing_multi {
            args.len() - 1
        } else {
            args.len()
        };
        if fixed == 0 {
            return false;
        }
        let (root, member) = full.parts();
        match (root, member) {
            ("type", None) | ("tostring", None) => true,
            ("math", Some("max" | "min")) => {
                !has_trailing_multi && args[..fixed].iter().all(|&arg| self.statically_number(arg))
            }
            ("math", Some("atan")) => {
                self.statically_non_numeric(args[0]) == Some(false)
                    && if fixed >= 2 {
                        self.statically_nil(args[1])
                            || self.statically_non_numeric(args[1]) == Some(false)
                    } else {
                        !has_trailing_multi
                    }
            }
            ("math", Some(_)) => self.statically_non_numeric(args[0]) == Some(false),
            ("input" | "property", Some(_)) => self.statically_non_numeric(args[0]) == Some(false),
            _ => false,
        }
    }

    /// Whether the expression may be dropped entirely (never evaluated)
    /// when its value is unused. Stronger than `is_movable`: the
    /// may_throw bit is fed by `total_api_call_throws`, a
    /// definitely-throws oracle that leaves dynamically typed arguments
    /// unjudged, so a TOTAL_API call with an argument of unknown static
    /// type is recorded as non-throwing even though a nil or
    /// non-numeric dynamic value makes it throw at run time
    /// (candidate O, w9 cycle 66). Elimination consumers must use this
    /// predicate; movement and duplication consumers keep `is_movable`,
    /// since the expression still runs exactly once there.
    pub fn is_droppable(&self, x: NodeId) -> bool {
        if !self.is_movable(x) {
            return false;
        }
        let mut stack = vec![x];
        while let Some(node) = stack.pop() {
            if matches!(self.ast.node(node), Node::Function(..)) {
                continue;
            }
            if let Node::Call(function, args, method) = self.ast.node(node) {
                if method.is_some() {
                    return false;
                }
                if let Some(full) = self.builtin_reference(*function) {
                    if is_total_api(&full) && !self.total_api_args_acceptable(&full, args) {
                        return false;
                    }
                } else if let (Node::Name(_), Some(bid)) = (
                    &self.ast.nodes[*function as usize],
                    self.res.node_bid[*function as usize],
                ) {
                    if self.summary_has_unverified_total_api[bid as usize] {
                        return false;
                    }
                }
            }
            for_each_child(self.ast, node, &mut |child| stack.push(child));
        }
        true
    }
}

pub fn decode_lua_string(s: &str) -> Option<String> {
    storm_lua_syntax::numeric::decode_lua_string(s)
}

/// Lua 5.3 string-to-number coercion acceptance for a decoded string:
/// optional surrounding whitespace and sign, then a decimal or
/// hexadecimal numeral. Spellings a Rust parser would accept but Lua
/// rejects (such as "inf" or "nan") are refused.
fn lua_numeric_string(s: &str) -> bool {
    let t = s.trim_matches(|c: char| matches!(c, ' ' | '\t' | '\n' | '\u{b}' | '\u{c}' | '\r'));
    if t.is_empty() {
        return false;
    }
    let unsigned = t.strip_prefix(['+', '-']).unwrap_or(t);
    if let Some(hex) = unsigned
        .strip_prefix("0x")
        .or_else(|| unsigned.strip_prefix("0X"))
    {
        let (mantissa, exp) = match hex.find(['p', 'P']) {
            Some(i) => (&hex[..i], Some(&hex[i + 1..])),
            None => (hex, None),
        };
        let mantissa_ok = mantissa.bytes().any(|b| b.is_ascii_hexdigit())
            && mantissa.bytes().all(|b| b.is_ascii_hexdigit() || b == b'.')
            && mantissa.matches('.').count() <= 1;
        let exp_ok = exp.is_none_or(|e| {
            let e = e.strip_prefix(['+', '-']).unwrap_or(e);
            !e.is_empty() && e.bytes().all(|b| b.is_ascii_digit())
        });
        return mantissa_ok && exp_ok;
    }
    t.bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-'))
        && t.parse::<f64>().is_ok()
}

/// `semanticExpressionKey`: scopeId/bids/write を除外した直列化キー。
/// Rust はこれらを Resolution 配列で持つため、ノードのカノニカルダンプをキーとする。
/// `astSame` は同一 AST 内の 2 ノードの等価判定に使う（mutual AST のみ、cross-ast 不可）。
pub fn semantic_key(ast: &Ast, id: NodeId) -> String {
    storm_lua_syntax::dump::dump(ast, id)
}

/// `astSame`: 2 ノード（同一 Ast 内）の意味等価性。
pub fn ast_same(ast: &Ast, a: NodeId, b: NodeId) -> bool {
    storm_lua_syntax::dump::same(ast, a, b)
}

/// `countBindingUses`: サブツリー内の read/write 使用回数を bid ごとに数える。
pub fn count_binding_uses(
    ast: &Ast,
    res: &Resolution,
    id: NodeId,
) -> (
    std::collections::HashMap<u32, u32>,
    std::collections::HashMap<u32, u32>,
) {
    let mut reads: std::collections::HashMap<u32, u32> = std::collections::HashMap::new();
    let mut writes: std::collections::HashMap<u32, u32> = std::collections::HashMap::new();
    fn collect(
        ast: &Ast,
        res: &Resolution,
        node: NodeId,
        reads: &mut std::collections::HashMap<u32, u32>,
        writes: &mut std::collections::HashMap<u32, u32>,
    ) {
        if let Node::Name(_) = ast.node(node) {
            if let Some(bid) = res.node_bid[node as usize] {
                let target = if res.node_write[node as usize] {
                    &mut *writes
                } else {
                    &mut *reads
                };
                *target.entry(bid).or_insert(0) += 1;
            }
        }
        for_each_child(ast, node, &mut |child| {
            collect(ast, res, child, reads, writes)
        });
    }
    collect(ast, res, id, &mut reads, &mut writes);
    (reads, writes)
}

/// `containsBinding`: サブツリー内に bid への参照が存在するか。
pub fn contains_binding(ast: &Ast, res: &Resolution, id: NodeId, bid: u32) -> bool {
    if matches!(ast.node(id), Node::Name(_)) && res.node_bid[id as usize] == Some(bid) {
        return true;
    }
    let mut found = false;
    for_each_child(ast, id, &mut |child| {
        if !found {
            found = contains_binding(ast, res, child, bid);
        }
    });
    found
}

#[cfg(test)]
impl<'a> EffectAnalyzer<'a> {
    fn reference_new(ast: &'a Ast, res: &'a Resolution, root: NodeId, stable_reads: bool) -> Self {
        // writes カウント: name.write の件数
        let mut writes = vec![0u32; res.bindings.len()];
        let mut nodes: Vec<NodeId> = Vec::new();
        walk(ast, root, &mut nodes);
        for &nid in &nodes {
            if let Node::Name(_) = ast.nodes[nid as usize] {
                if let Some(bid) = res.node_bid[nid as usize] {
                    if res.node_write[nid as usize] {
                        writes[bid as usize] += 1;
                    }
                }
            }
        }

        let mut analyzer = Self {
            ast,
            nodes: &ast.nodes,
            res,
            root,
            stable_reads,
            functions: vec![None; res.bindings.len()],
            summaries: vec![None; res.bindings.len()],
            api_alias_order: Vec::new(),
            api_alias_map: vec![None; res.bindings.len()],
            writes: Vec::new(),
            node_phase: std::sync::OnceLock::new(),
            summary_has_unverified_total_api: vec![false; res.bindings.len()],
        };

        // 未解決・未 write の global API root だけがビルトイン。
        for &nid in &nodes {
            if let Node::Name(sid) = ast.nodes[nid as usize] {
                let name = ast.strings.get(sid);
                let Some(bid) = res.node_bid[nid as usize] else {
                    continue;
                };
                if !api_roots(name) || name == "self" || writes[bid as usize] != 0 {
                    continue;
                }
                let b = &res.bindings[bid as usize];
                if b.kind == BindingKind::Global && ast.strings.get(b.name) == name {
                    analyzer.api_alias_set(bid, name.to_string());
                }
            }
        }

        // apiAliases fixpoint（8 周）
        let alias_context = root_block_alias_context(ast, res, root);
        if let Node::Block(ss) = &ast.nodes[root as usize] {
            for _ in 0..8 {
                let mut changed = false;
                for (stmt_index, &s) in ss.iter().enumerate() {
                    let Node::Assign(vs, es) = &ast.nodes[s as usize] else {
                        continue;
                    };
                    for (index, &target) in vs.iter().enumerate() {
                        let expression = es.get(index);
                        let Some(expression) = expression else {
                            continue;
                        };
                        let Node::Name(_) = ast.nodes[target as usize] else {
                            continue;
                        };
                        let Some(tbid) = res.node_bid[target as usize] else {
                            continue;
                        };
                        if writes[tbid as usize] != 1 {
                            continue;
                        }
                        // A binding whose declaration carries an
                        // initializer (a `local` with an initial
                        // value at its position, or a `local
                        // function`) has a definition the write
                        // count does not see: this Assign is then
                        // its second definition, and an alias taken
                        // from it would not hold before the
                        // assignment. The single-definition rule is
                        // only sound when the Assign is the binding's
                        // sole definition.
                        if binding_has_initialized_decl(ast, res, tbid) {
                            continue;
                        }
                        // Dominance: the alias holds only after this
                        // assignment executes. A read of the target
                        // binding in this or any earlier top-level
                        // statement can observe the previous value,
                        // and a chunk-level Goto/Label can skip the
                        // assignment entirely, so neither shape may
                        // register an alias.
                        if alias_context.has_goto_or_label
                            || alias_context.is_read_at_or_before(tbid, stmt_index)
                        {
                            continue;
                        }
                        let alias: Option<String> = match &ast.nodes[*expression as usize] {
                            Node::Name(_) => {
                                if let Some(bid) = res.node_bid[*expression as usize] {
                                    analyzer.api_alias_get(bid).cloned()
                                } else {
                                    None
                                }
                            }
                            Node::Index(obj, key, _) => {
                                if let (Node::Name(_), Node::Str(ksid)) =
                                    (&ast.nodes[*obj as usize], &ast.nodes[*key as usize])
                                {
                                    let base = if let Some(bid) = res.node_bid[*obj as usize] {
                                        analyzer.api_alias_get(bid)
                                    } else {
                                        None
                                    };
                                    base.and_then(|base| {
                                        Some(format!("{}.{}", base, decode_lua_string(ksid)?))
                                    })
                                } else {
                                    None
                                }
                            }
                            _ => None,
                        };
                        if let Some(alias) = alias {
                            if analyzer.api_alias_get(tbid) != Some(&alias) {
                                analyzer.api_alias_set(tbid, alias);
                                changed = true;
                            }
                        }
                    }
                }
                if !changed {
                    break;
                }
            }
        }

        analyzer.node_phase =
            std::sync::OnceLock::from(compute_callback_phases(ast, res, root, &writes));
        analyzer.writes = writes;

        // functions / summaries（bid 昇順。TS は bindings Map の挿入順＝bid 順）
        let dominated_funcstats = collect_dominated_funcstats(ast, res, root);
        for bid in 1..res.bindings.len() as BindingId {
            let binding = &res.bindings[bid as usize];
            let single_def = match binding.kind {
                BindingKind::Localfunc => res.binding_write_counts[bid as usize] == 0,
                BindingKind::Global | BindingKind::Local => {
                    res.binding_write_counts[bid as usize] == 1
                        && !binding_has_initialized_decl(ast, res, bid)
                }
                _ => false,
            };
            if single_def {
                if let Some(fn_) = binding.function_node {
                    analyzer.functions[bid as usize] = Some(fn_);
                }
            }
        }
        for bid in 1..res.bindings.len() as BindingId {
            if analyzer.functions[bid as usize].is_some() {
                let non_dominated = res.bindings[bid as usize].kind != BindingKind::Localfunc
                    && !dominated_funcstats[bid as usize];
                analyzer.summaries[bid as usize] = Some(FunctionSummary {
                    pure: false,
                    total: false,
                    reads: Vec::new(),
                    writes: Vec::new(),
                    calls: false,
                    ordered: false,
                    may_throw: non_dominated,
                    stable: true,
                });
            }
        }
        let mut converged = false;
        for _ in 0..20 {
            let mut changed = false;
            for bid in 1..res.bindings.len() as BindingId {
                let Some(fn_) = analyzer.functions[bid as usize] else {
                    continue;
                };
                // functions は「関数ノード」を保持（TS の b.functionNode）。本体 block を開く。
                let body = match &ast.nodes[fn_ as usize] {
                    Node::Function(_, _, b) => *b,
                    _ => unreachable!(),
                };
                let mut e = analyzer.block_effects(body, Some(bid));
                if res.bindings[bid as usize].kind != BindingKind::Localfunc
                    && !dominated_funcstats[bid as usize]
                {
                    e.may_throw = true;
                }
                // TS は effectKey のみで変化判定する（pure/total は effectKey の比較対象外）。
                // 初期値と同一の効果なら更新されず、pure=false total=false が残る。
                // summaries は fixpoint 開始前に全関数 bid へ Some を注入済みのため None はない。
                #[expect(
                    clippy::expect_used,
                    reason = "Every function-body binding is initialized before the fixed-point loop; no user callback runs during analysis"
                )]
                let old = analyzer.summaries[bid as usize]
                    .as_ref()
                    .expect("summaries は初期化済み");
                if !old.same_effect_key(&e) {
                    analyzer.summaries[bid as usize] = Some(FunctionSummary::from_effects(e));
                    changed = true;
                }
            }
            if !changed {
                converged = true;
                break;
            }
        }
        analyzer.downgrade_unproven_summaries(converged);
        analyzer.compute_unverified_total_api_summaries();

        analyzer
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod construction_reuse_tests {
    use super::*;
    use std::fmt::Write as _;
    fn compare(source: &str) {
        let (ast, root) = storm_lua_syntax::parse_source(source).unwrap();
        let res = crate::resolver::resolve(&ast, root);
        compare_parsed(&ast, &res, root);
    }
    fn compare_parsed(ast: &Ast, res: &Resolution, root: NodeId) {
        for stable in [false, true] {
            let mut a = EffectAnalyzer::reference_new(ast, res, root, stable);
            let mut b = EffectAnalyzer::new(ast, res, root, stable);
            assert_eq!(a.functions, b.functions);
            assert_eq!(a.summaries, b.summaries);
            assert_eq!(a.api_alias_order, b.api_alias_order);
            assert_eq!(a.api_alias_map, b.api_alias_map);
            for setting in [stable, !stable] {
                a.stable_reads = setting;
                b.stable_reads = setting;
                for id in 0..ast.nodes.len() as u32 {
                    assert_eq!(a.effects_for_expr(id), b.effects_for_expr(id));
                    let full = b.effects_for_expr(id);
                    let pure = !full.calls && !full.ordered && full.writes.is_empty();
                    assert_eq!(b.is_pure(id), pure);
                    assert_eq!(b.is_movable(id), pure && !full.may_throw && full.stable);
                    assert_eq!(a.effects_for_statement(id), b.effects_for_statement(id));
                    assert_eq!(
                        a.resolve_builtin_reference(id),
                        b.resolve_builtin_reference(id)
                    );
                }
            }
            // Public summaries remain mutable, so no expression result may be
            // cached across user-visible changes of the analysis state.
            if let Some(i) = a.summaries.iter().position(Option::is_some) {
                a.summaries[i] = None;
                b.summaries[i] = None;
                assert_eq!(a.effects_for_expr(root), b.effects_for_expr(root));
                let full = b.effects_for_expr(root);
                let pure = !full.calls && !full.ordered && full.writes.is_empty();
                assert_eq!(b.is_pure(root), pure);
                assert_eq!(b.is_movable(root), pure && !full.may_throw && full.stable);
            }
        }
    }
    #[test]
    fn alias_order_and_function_fixpoints_match_original_construction() {
        for source in [
            "",
            "function onTick() output.setNumber(1,input.getNumber(1)) output.setNumber(2,input.getNumber(2))end",
            "i=input g=i.getNumber function read()return g(1)end function onTick()output.setNumber(1,read())end",
            "a=b b=c c=d d=e e=f f=g g=h h=input x=a.getNumber function onTick()output.setNumber(1,x(2))end",
            "function a(x)if x then return b(x-1)end end function b(x)return a(x)end function onTick()a(3)end",
            "local function a()return 1 end local function b()return a()end local v=b() function onTick()output.setNumber(1,v)end",
            "input={} local screen={} function f()screen.drawText(0,0,'shadow')end function onTick() f()end",
            "screen=screen function onDraw()screen.drawLine(0,0,1,1)end",
        ] {compare(source);}
        for n in [1, 16, 128] {
            compare(&format!(
                "function onDraw(){}end",
                "screen.drawLine(0,0,1,1) ".repeat(n)
            ));
            compare(&format!(
                "{}function f(x)return x end function onTick()output.setNumber(1,f(2))end",
                (0..n).fold(String::new(), |mut acc, i| {
                    write!(acc, "v{i}={i} ").unwrap();
                    acc
                })
            ));
        }
    }
    #[test]
    fn fused_seeding_preserves_late_writes_shadowing_and_subroot_scope() {
        for source in [
            "i=input o=output input={} function onTick()o.setNumber(1,i.getNumber(1))end",
            "i=input input=input output=output local math={} function f()return i.getNumber(2)end",
            "input={} do local before=input.getNumber(1) output.setNumber(1,before)end",
            "local input={} do i=input end function f()return input.value end",
            "function f()return math.sin(1)end math={} local x=f()",
        ] {
            let (ast, root) = storm_lua_syntax::parse_source(source).unwrap();
            let res = crate::resolver::resolve(&ast, root);
            compare_parsed(&ast, &res, root);
            for (id, node) in ast.nodes.iter().enumerate() {
                if matches!(node, Node::Block(_)) {
                    compare_parsed(&ast, &res, id as NodeId);
                }
            }
        }
    }
    #[test]
    fn shared_child_occurrences_are_counted_without_including_unreachable_nodes() {
        let (mut ast, root) =
            storm_lua_syntax::parse_source("i=input x=i.getNumber(1) output.setNumber(1,x)")
                .unwrap();
        let statements = match ast.node(root) {
            Node::Block(values) => values.clone(),
            _ => panic!("fixture root"),
        };
        let mut repeated = statements.clone();
        repeated.extend_from_slice(&statements);
        ast.nodes[root as usize] = Node::Block(repeated);
        let symbol = ast.strings.intern("input");
        let unreachable = ast.push(Node::Name(symbol));
        let mut res = crate::resolver::resolve(&ast, root);
        // An unrelated arena slot must not become a reachable builtin, even if
        // a low-level caller supplies a resolved binding for it.
        res.node_write[unreachable as usize] = true;
        let input_bid = res
            .bindings
            .iter()
            .position(|binding| {
                binding.kind == BindingKind::Global && ast.strings.get(binding.name) == "input"
            })
            .unwrap() as BindingId;
        res.node_bid[unreachable as usize] = Some(input_bid);
        compare_parsed(&ast, &res, root);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod borrowed_builtin_tests {
    use super::*;
    use std::borrow::Cow;
    #[test]
    fn split_path_comparisons_preserve_exact_and_prefix_string_semantics() {
        let names = PURE_API
            .iter()
            .chain(TOTAL_API)
            .chain(EFFECT_API)
            .copied()
            .chain([
                "screen.getWidth",
                "screen.getHeight",
                "screen.drawText",
                "screen.",
                "screen..",
                "screen.a.b",
                "screen.雪😀",
                "input.",
                "property.",
                "",
                ".",
            ])
            .collect::<Vec<_>>();
        for &base in &names {
            for member in [
                None,
                Some(""),
                Some("getNumber"),
                Some("sin"),
                Some("getWidth"),
                Some("getHeight"),
                Some("drawText"),
                Some("a.b"),
                Some("雪😀"),
                Some("\0"),
            ] {
                let r = BuiltinReference {
                    base: Cow::Borrowed(base),
                    member: member.map(Cow::Borrowed),
                };
                let text = member.map_or_else(|| base.to_owned(), |key| format!("{base}.{key}"));
                for &name in &names {
                    assert_eq!(r.is(name), text == name, "{text:?} vs {name:?}");
                }
                for prefix in ["screen.", "input.", "property.", "screen", "s", "", "."] {
                    assert_eq!(r.starts_with(prefix), text.starts_with(prefix));
                }
                assert_eq!(r.into_text(), text);
            }
        }
        for raw in [
            "'sin'",
            "\"drawText\"",
            "'雪😀'",
            "'a.b'",
            "'s\\105n'",
            "'\\0'",
            "[=[getWidth]=]",
            "[[\nvalue]]",
            "'a\\z \n b'",
            "'a\\\nb'",
            "unquoted",
        ] {
            assert_eq!(
                borrowed_member(raw).as_deref(),
                decode_lua_string(raw).as_deref()
            );
        }
        assert!(matches!(borrowed_member("'sin'"), Some(Cow::Borrowed(_))));
    }
    #[test]
    fn borrowed_classification_matches_allocating_effects_with_aliases_shadowing_and_summaries() {
        let mut sources=vec![
            "i=input get=i.getNumber function f(v)return math.sin(v)end function onTick()output.setNumber(1,f(get(1)))end".to_owned(),
            "i=input i={} function f()return i.getNumber(1)end".to_owned(),
            "local input={} function f()return input.getNumber(1)end".to_owned(),
            "m=math s=m['s\\105n'] function f(x)return s(x)end".to_owned(),
            "s=screen function f()return s.getWidth()+s.getHeight()end function onDraw()s.drawText(0,0,'a')end".to_owned(),
            "function f()local x=unknown()return table.unpack({1}),string['format']('%s',x)end".to_owned(),
            "function a()return b()end function b()return a()end x=a()".to_owned(),
            "math.foo.bar(1) screen['a.b'](2) screen['getWidth.more'](3) input['']()".to_owned(),
        ];
        for name in PURE_API.iter().chain(TOTAL_API).chain(EFFECT_API).chain(
            [
                "screen.drawText",
                "screen.getWidth",
                "screen.getHeight",
                "math.notBuiltin",
                "input.getNumber.extra",
            ]
            .iter(),
        ) {
            sources.push(format!(
                "function f(x)return {name}(x,1)end function onTick()f(input.getNumber(1))end"
            ));
        }
        for source in sources {
            let (ast, root) = storm_lua_syntax::parse_source(&source).unwrap();
            let res = crate::resolver::resolve(&ast, root);
            let mut analyzer = EffectAnalyzer::new(&ast, &res, root, true);
            for stable in [true, false] {
                analyzer.stable_reads = stable;
                for round in 0..2 {
                    if round == 1 {
                        for summary in analyzer.summaries.iter_mut().flatten() {
                            summary.calls = !summary.calls;
                            summary.may_throw = !summary.may_throw;
                            summary.writes.push(1);
                        }
                    }
                    for (id, _) in ast.nodes.iter().enumerate() {
                        let mut expected = empty_effects();
                        analyzer.allocating_expr_into::<true>(id as NodeId, &mut expected);
                        assert_eq!(
                            analyzer.effects_for_expr(id as NodeId),
                            normalize_effects(expected.clone()),
                            "source={source}, node={id}"
                        );
                        assert_eq!(
                            analyzer.is_pure(id as NodeId),
                            !expected.calls && !expected.ordered && expected.writes.is_empty()
                        );
                        assert_eq!(
                            analyzer.is_movable(id as NodeId),
                            !expected.calls
                                && !expected.ordered
                                && expected.writes.is_empty()
                                && !expected.may_throw
                                && expected.stable
                        );
                    }
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod summary_dependency_tests {
    use super::*;
    use std::fmt::Write as _;
    fn compare(source: &str) {
        let (ast, root) = storm_lua_syntax::parse_source(source).unwrap();
        let res = crate::resolver::resolve(&ast, root);
        for stable in [false, true] {
            let a = EffectAnalyzer::reference_new(&ast, &res, root, stable);
            let mut b = EffectAnalyzer::new(&ast, &res, root, stable);
            assert_eq!(a.functions, b.functions);
            assert_eq!(
                a.summaries, b.summaries,
                "summary iteration result differs for {source}"
            );
            assert_eq!(a.api_alias_order, b.api_alias_order);
            assert_eq!(a.api_alias_map, b.api_alias_map);
            for id in 0..ast.nodes.len() as NodeId {
                assert_eq!(a.effects_for_expr(id), b.effects_for_expr(id));
                assert_eq!(a.effects_for_statement(id), b.effects_for_statement(id));
            }
            b.stable_reads = !stable;
            // The constructor's dependency state must not survive into mutable
            // public queries, including edits to summaries made by callers.
            for summary in &mut b.summaries {
                *summary = None;
            }
            let mut expected = EffectAnalyzer::reference_new(&ast, &res, root, !stable);
            for summary in &mut expected.summaries {
                *summary = None;
            }
            for id in 0..ast.nodes.len() as NodeId {
                assert_eq!(expected.effects_for_expr(id), b.effects_for_expr(id));
            }
        }
    }
    #[test]
    fn dependent_summaries_keep_order_round_limit_cycles_and_initial_values() {
        for count in [1, 2, 7, 19, 20, 21, 32] {
            for reversed in [false, true] {
                for cycle in [false, true] {
                    let mut declarations = (0..count)
                        .map(|i| {
                            let body = if i + 1 < count {
                                format!("return f{}(x)", i + 1)
                            } else if cycle {
                                "if x>0 then return f0(x-1)end output.setNumber(1,x)".to_string()
                            } else {
                                "output.setNumber(1,input.getNumber(1)) return x".to_string()
                            };
                            format!("function f{i}(x) {body} end ")
                        })
                        .collect::<Vec<_>>();
                    if reversed {
                        declarations.reverse();
                    }
                    compare(&(declarations.concat() + "function onTick()f0(2)end"));
                }
            }
        }
        for source in [
            "function empty()end function a()return empty end function b()return a()end",
            "function a()return b()end function b()return c()end function c()return a()end",
            "function f()local function hidden()return g()end return hidden end function g()return f()end",
            "function f()return 1 end function g()tab[f()]=2 end function h()g()end",
            "g=math.sin function g(x)return h(x)end function h(x)return input.getNumber(x)end function onTick()g(1)end",
            "function a()return 1 end function b(a)return a()end function onTick()b(a)end",
            "function a()return b()end function b()return math.sin(1)end b=input.getNumber function onTick()a()end",
        ] {compare(source);}
    }
    #[test]
    fn summaries_of_multiple_independent_bodies_and_nested_blocks_stay_exact() {
        for n in [1, 8, 48] {
            let mut source = String::new();
            for i in 0..n {
                write!(
                    source,
                    "function f{i}(x)do local v=x+{i} if v then output.setNumber(1,v)end end end "
                )
                .unwrap();
            }
            source.push_str("function onTick()f0(2)end");
            compare(&source);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod binding_query_tests {
    use super::*;
    fn verify(ast: &Ast, root: NodeId) {
        let res = crate::resolver::resolve(ast, root);
        for id in 0..ast.nodes.len() as NodeId {
            let mut sequence = Vec::new();
            walk(ast, id, &mut sequence);
            let mut reads = std::collections::HashMap::new();
            let mut writes = std::collections::HashMap::new();
            for &node in &sequence {
                if matches!(ast.node(node), Node::Name(_)) {
                    if let Some(bid) = res.node_bid[node as usize] {
                        *if res.node_write[node as usize] {
                            &mut writes
                        } else {
                            &mut reads
                        }
                        .entry(bid)
                        .or_insert(0) += 1;
                    }
                }
            }
            assert_eq!(count_binding_uses(ast, &res, id), (reads, writes));
            for bid in 0..res.bindings.len() as u32 + 1 {
                let expected = sequence.iter().any(|&node| {
                    matches!(ast.node(node), Node::Name(_))
                        && res.node_bid[node as usize] == Some(bid)
                });
                assert_eq!(contains_binding(ast, &res, id, bid), expected);
            }
        }
    }
    #[test]
    fn allocation_free_queries_preserve_occurrences_subroots_and_absent_bindings() {
        for source in [
            "local x=1 y=x do local x=2 y=x end output.setNumber(1,y)",
            "local t={} local function f(x) for i=1,3 do t[x+i]=x end return t end function onTick()output.setNumber(1,f(1)[1])end",
            "a=1 if input.getBool(1)then a=a+1 else a=0 end ::again:: for k,v in pairs(tab)do tab[k]=v end",
        ] {
            let (mut ast,root)=storm_lua_syntax::parse_source(source).unwrap();verify(&ast,root);
            if let Node::Block(statements)=ast.node(root) {
                let mut repeated=statements.clone();repeated.extend_from_slice(statements);
                ast.nodes[root as usize]=Node::Block(repeated);
            }
            verify(&ast,root);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod borrowed_alias_propagation_tests {
    use super::*;
    #[test]
    fn unchanged_aliases_preserve_eight_round_limit_order_and_decoded_members() {
        for depth in [1, 2, 7, 8, 9, 16] {
            for reversed in [false, true] {
                for member in [
                    "getNumber",
                    "get\\x4eumber",
                    "get\\078umber",
                    "雪😀",
                    "a.b",
                    "",
                ] {
                    let mut parts = (0..depth)
                        .map(|i| format!("a{i}=a{} ", i + 1))
                        .collect::<Vec<_>>();
                    parts.push(format!("a{depth}=input "));
                    if reversed {
                        parts.reverse();
                    }
                    let source=format!("{} g=a0['{member}'] h=g function f()return h(1)end function onTick()output.setNumber(1,f())end",parts.concat());
                    let (ast, root) = storm_lua_syntax::parse_source(&source).unwrap();
                    let res = crate::resolver::resolve(&ast, root);
                    for stable in [false, true] {
                        let a = EffectAnalyzer::reference_new(&ast, &res, root, stable);
                        let b = EffectAnalyzer::new(&ast, &res, root, stable);
                        assert_eq!(a.api_alias_order, b.api_alias_order);
                        assert_eq!(a.api_alias_map, b.api_alias_map);
                        assert_eq!(a.summaries, b.summaries);
                        for id in 0..ast.nodes.len() as u32 {
                            assert_eq!(a.effects_for_expr(id), b.effects_for_expr(id));
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod builtin_membership_tests {
    use super::*;
    use std::borrow::Cow;
    fn check(reference: &BuiltinReference<'_>) {
        assert_eq!(
            is_pure_api(reference),
            PURE_API.iter().any(|n| reference.is(n))
        );
        assert_eq!(
            is_total_api(reference),
            TOTAL_API.iter().any(|n| reference.is(n))
        );
        assert_eq!(
            is_effect_api(reference),
            EFFECT_API.iter().any(|n| reference.is(n))
        );
    }
    #[test]
    fn exact_component_matches_cover_aliases_nested_paths_and_lookalikes() {
        let mut values = PURE_API
            .iter()
            .chain(TOTAL_API)
            .chain(EFFECT_API)
            .map(|s| s.to_string())
            .collect::<Vec<_>>();
        for v in [
            "",
            "screen.getWidth",
            "screen.getHeight",
            "screen.drawText",
            "custom.input.getNumber",
            "math.sin.extra",
            "math.",
            ".sin",
            "雪",
            "math.雪",
            "math..sin",
            "input.getNumber\0",
            "Type",
            "type.",
        ] {
            values.push(v.into());
        }
        for value in &values {
            for text in [
                value.clone(),
                format!("x{value}"),
                format!("{value}x"),
                value.to_uppercase(),
            ] {
                check(&BuiltinReference {
                    base: Cow::Borrowed(&text),
                    member: None,
                });
                for (offset, ch) in text.char_indices().filter(|(_, c)| *c == '.') {
                    assert_eq!(ch, '.');
                    check(&BuiltinReference {
                        base: Cow::Borrowed(&text[..offset]),
                        member: Some(Cow::Borrowed(&text[offset + 1..])),
                    });
                }
            }
        }
        for root in [
            "input",
            "math",
            "property",
            "screen",
            "table",
            "string",
            "",
            "custom",
            "input.getNumber",
        ] {
            for member in values.iter().map(String::as_str).chain([
                "getNumber",
                "getBool",
                "sin",
                "sqrt",
                "floor",
                "abs",
                "getText",
                "getWidth",
                "setNumber",
                "pack",
                "unpack",
                "format",
            ]) {
                check(&BuiltinReference {
                    base: Cow::Borrowed(root),
                    member: Some(Cow::Borrowed(member)),
                });
            }
        }
    }
    #[test]
    fn public_lists_remain_in_the_existing_order() {
        assert_eq!(
            PURE_API,
            [
                "math.pi",
                "math.sin",
                "math.cos",
                "math.tan",
                "math.atan",
                "math.sqrt",
                "math.abs",
                "math.max",
                "math.min",
                "math.floor",
                "input.getNumber",
                "input.getBool",
                "property.getNumber",
                "property.getBool",
                "string.pack",
                "string.unpack",
                "string.format",
                "table.unpack",
                "type",
                "tonumber",
                "tostring"
            ]
        );
        assert_eq!(
            TOTAL_API,
            [
                "input.getNumber",
                "input.getBool",
                "property.getNumber",
                "property.getBool",
                "math.abs",
                "math.max",
                "math.min",
                "math.floor",
                "math.sin",
                "math.cos",
                "math.tan",
                "math.atan",
                "type",
                "tostring"
            ]
        );
        assert_eq!(EFFECT_API, ["output.setNumber", "output.setBool"]);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod alias_definition_count_tests {
    use super::*;

    /// The builtin spelling resolved at the (single) call of `f`
    /// inside function `g`, asserting both analyzer constructions
    /// agree on the alias map.
    fn call_resolution(source: &str) -> Option<String> {
        let (ast, root) = storm_lua_syntax::parse_source(source).unwrap();
        let res = crate::resolver::resolve(&ast, root);
        let mut found = None;
        for id in 0..ast.nodes.len() as u32 {
            if let Node::Call(function, _, _) = ast.node(id) {
                if let Node::Name(_) = ast.node(*function) {
                    let bid = res.node_bid[*function as usize].unwrap();
                    if ast.strings.get(res.binding(bid).name) == "f" {
                        found = Some(*function);
                    }
                }
            }
        }
        let callee = found.expect("a call of f");
        let a = EffectAnalyzer::reference_new(&ast, &res, root, false);
        let b = EffectAnalyzer::new(&ast, &res, root, false);
        assert_eq!(a.api_alias_map, b.api_alias_map);
        b.resolve_builtin_reference(callee)
    }

    #[test]
    fn initialized_local_reassigned_once_gets_no_alias() {
        // The local's initializer is a first definition the write
        // count does not see; the single counted Assign is a second
        // definition, so no alias may be taken from it.
        assert_eq!(
            call_resolution("local f=string.sub f=string.find function g() return f('a',1) end"),
            None
        );
    }

    #[test]
    fn localfunc_reassigned_once_gets_no_alias() {
        assert_eq!(
            call_resolution("local function f() end f=string.sub function g() return f('a',1) end"),
            None
        );
    }

    #[test]
    fn uninitialized_local_assigned_once_keeps_alias() {
        assert_eq!(
            call_resolution("local f f=string.sub function g() return f('a',1) end"),
            Some("string.sub".to_string())
        );
    }

    #[test]
    fn local_without_initializer_at_its_position_keeps_alias() {
        // `local a,f=1`: f's position has no initializer, so the
        // Assign is still its sole definition.
        assert_eq!(
            call_resolution("local a,f=1 f=string.sub function g() return f('a',1) end"),
            Some("string.sub".to_string())
        );
    }

    #[test]
    fn global_assigned_once_keeps_alias() {
        assert_eq!(
            call_resolution("f=string.sub function g() return f('a',1) end"),
            Some("string.sub".to_string())
        );
    }

    #[test]
    fn use_before_assignment_gets_no_alias() {
        // Codex correctness review run #2, finding 5: the call reads
        // the binding before the single assignment executes, so the
        // later value must not be propagated back to it.
        assert_eq!(
            call_resolution("local x=f(2.5) f=math.floor return x"),
            None
        );
    }

    #[test]
    fn chunk_level_goto_gets_no_alias() {
        // A chunk-level goto can skip the defining assignment, so
        // textual statement order alone proves no dominance.
        assert_eq!(
            call_resolution("f=math.floor goto skip ::skip:: function g() return f(2.5) end"),
            None
        );
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod mutated_builtin_roots_tests {
    use super::*;

    fn mutated(source: &str) -> std::collections::HashSet<String> {
        let (ast, root) = storm_lua_syntax::parse_source(source).unwrap();
        let res = crate::resolver::resolve(&ast, root);
        mutated_builtin_roots(&ast, &res, root)
    }

    #[test]
    fn and_or_alias_write_marks_builtin_root_mutated() {
        // Codex correctness review run #2, finding 4: the alias reaches
        // `math` only through an and/or chain, so the write through it
        // must still mark the root as mutated.
        let m = mutated("local m=input.getBool(0) and math or {} m.abs=function(x) return 99 end");
        assert!(m.contains("math"), "{m:?}");
    }

    #[test]
    fn plain_alias_write_still_marks_root() {
        let m = mutated("local m=math m.abs=function(x) return 99 end");
        assert!(m.contains("math"), "{m:?}");
    }

    #[test]
    fn and_or_value_passed_to_call_escapes() {
        let m = mutated("local m=input.getBool(0) and math or {} print(m)");
        assert!(m.contains("math"), "{m:?}");
    }

    #[test]
    fn and_or_alias_of_plain_tables_does_not_mark_builtin() {
        let m = mutated("local m=input.getBool(0) and {} or {} m.abs=function(x) return 99 end");
        assert!(!m.contains("math"), "{m:?}");
    }

    #[test]
    fn generic_for_state_value_escapes_to_iterator() {
        // w6 cycle 50: the generic-for state is passed to the iterator
        // function on every step, so a builtin root in that position
        // escapes exactly like a call argument; a write through the
        // iterator's parameter must mark the root as mutated.
        let m = mutated(
            "local function it(m) m.floor=function(x) return 100 end end for _ in it, math do end",
        );
        assert!(m.contains("math"), "{m:?}");
    }

    #[test]
    fn generic_for_control_value_escapes_to_iterator() {
        // The control value (third expression) is the iterator's
        // second argument on the first step.
        let m = mutated(
            "local function it(s, m) m.floor=function(x) return 100 end end \
             for _ in it, nil, math do end",
        );
        assert!(m.contains("math"), "{m:?}");
    }

    #[test]
    fn generic_for_state_alias_escapes_to_iterator() {
        let m = mutated("local mm=math local function it(m) end for _ in it, mm do end");
        assert!(m.contains("math"), "{m:?}");
    }

    #[test]
    fn generic_for_over_user_table_does_not_mark_builtin() {
        // Iterating a plain table (as state, or through pairs) passes
        // no builtin root to the iterator, so unrelated builtin reads
        // stay unmutated.
        let m = mutated(
            "local t={} local function it(m) m.x=1 end for _ in it, t do end \
             for k, v in pairs(t) do end local u=math.floor(1.5)",
        );
        assert!(!m.contains("math"), "{m:?}");
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod total_api_argument_tests {
    use super::*;

    /// The call's own totality judgment (argument subexpressions' own
    /// effects are not part of this predicate).
    fn call_may_throw(source: &str) -> bool {
        let (ast, root) = storm_lua_syntax::parse_source(source).unwrap();
        let res = crate::resolver::resolve(&ast, root);
        let analyzer = EffectAnalyzer::new(&ast, &res, root, false);
        let mut verdict = None;
        for id in 0..ast.nodes.len() as u32 {
            if let Node::Call(f, args, _) = ast.node(id) {
                let full = analyzer.builtin_reference(*f).expect("a builtin call");
                verdict = Some(analyzer.total_api_call_throws(&full, args));
            }
        }
        verdict.expect("a call")
    }

    #[test]
    fn statically_throwing_total_calls_are_not_total() {
        // Codex correctness review run #2, finding 10: a TOTAL_API
        // classification must not erase errors the arguments provably
        // raise.
        assert!(call_may_throw("local u=math.floor(nil)"));
        assert!(call_may_throw("local u=math.abs({})"));
        assert!(call_may_throw("local u=type()"));
        assert!(call_may_throw("local u=math.max()"));
        assert!(call_may_throw("local u=math.floor('x')"));
        assert!(call_may_throw("local u=tostring()"));
    }

    #[test]
    fn valid_total_calls_stay_total() {
        assert!(!call_may_throw("local u=math.floor(2.5)"));
        assert!(!call_may_throw("local u=math.abs(-1)"));
        assert!(!call_may_throw("local u=math.floor('3')"));
        assert!(!call_may_throw("local u=type(1)"));
        assert!(!call_may_throw("local u=math.max(1,2)"));
        // Dynamic arguments stay unjudged under the catalog contract.
        assert!(!call_may_throw("local u=math.floor(x)"));
    }

    #[test]
    fn atan_second_argument_is_type_checked() {
        // Codex correctness review run #3, finding 10: atan's optional
        // second argument is not ignored — a non-nil non-numeric value
        // fails its luaL_optnumber check.
        assert!(call_may_throw("local u=math.atan(1, {})"));
        assert!(call_may_throw("local u=math.atan(1, 'x')"));
        assert!(!call_may_throw("local u=math.atan(1, 2)"));
        assert!(!call_may_throw("local u=math.atan(1, nil)"));
        assert!(!call_may_throw("local u=math.atan(1)"));
    }

    #[test]
    fn max_min_reject_number_string_pairs() {
        // lua_compare applies no coercion, so a number compared
        // against a string fails even when the string is numeric.
        assert!(call_may_throw("local u=math.max(1, '2')"));
        assert!(call_may_throw("local u=math.min('2', 1)"));
        assert!(call_may_throw("local u=math.max(1, 'x')"));
        assert!(!call_may_throw("local u=math.max('3', '2')"));
    }

    #[test]
    fn unary_members_still_ignore_extra_arguments() {
        assert!(!call_may_throw("local u=math.floor(1, {})"));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod forin_iterator_effect_tests {
    use super::*;

    fn forin_node(ast: &Ast) -> NodeId {
        (0..ast.nodes.len() as u32)
            .find(|&id| matches!(ast.node(id), Node::Forin(..)))
            .expect("a generic for")
    }

    #[test]
    fn local_iterator_summary_flows_into_forin() {
        // Codex correctness review run #2, finding 6: the implicit
        // iterator call's writes are part of the loop statement's
        // effects.
        let (ast, root) = storm_lua_syntax::parse_source(
            "local x=0 local function it() x=1 end for _ in it do end",
        )
        .unwrap();
        let res = crate::resolver::resolve(&ast, root);
        let analyzer = EffectAnalyzer::new(&ast, &res, root, false);
        let e = analyzer.effects_for_statement(forin_node(&ast));
        // The name x has two binding instances (chunk scope and the
        // function's captured scope); the summary records the latter.
        let x_written = (0..res.bindings.len() as u32)
            .filter(|&bid| ast.strings.get(res.binding(bid).name) == "x")
            .any(|bid| e.writes.contains(&bid));
        assert!(x_written, "{e:?}");
    }

    #[test]
    fn unknown_iterator_is_an_unknown_call() {
        let (ast, root) = storm_lua_syntax::parse_source("for _ in it do end").unwrap();
        let res = crate::resolver::resolve(&ast, root);
        let analyzer = EffectAnalyzer::new(&ast, &res, root, false);
        let e = analyzer.effects_for_statement(forin_node(&ast));
        assert!(e.calls && e.may_throw, "{e:?}");
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod funcstat_statement_write_tests {
    use super::*;

    #[test]
    fn funcstat_records_write_to_its_target_binding() {
        // A function statement is an assignment to its target; effect
        // consumers that track per-binding writes must see it.
        let (ast, root) =
            storm_lua_syntax::parse_source("function h() return 1 end local x = h()").unwrap();
        let res = crate::resolver::resolve(&ast, root);
        let analyzer = EffectAnalyzer::new(&ast, &res, root, false);
        let funcstat = (0..ast.nodes.len() as u32)
            .find(|&id| matches!(ast.node(id), Node::Funcstat(..)))
            .expect("a funcstat");
        let Node::Funcstat(target, _) = ast.node(funcstat) else {
            unreachable!()
        };
        let bid = res.node_bid[*target as usize].expect("target binding");
        let e = analyzer.effects_for_statement(funcstat);
        assert!(e.writes.contains(&bid), "{e:?}");
    }

    #[test]
    fn localfunc_records_write_to_its_own_binding() {
        let (ast, root) =
            storm_lua_syntax::parse_source("local function h() return 1 end local x = h()")
                .unwrap();
        let res = crate::resolver::resolve(&ast, root);
        let analyzer = EffectAnalyzer::new(&ast, &res, root, false);
        let localfunc = (0..ast.nodes.len() as u32)
            .find(|&id| matches!(ast.node(id), Node::Localfunc(..)))
            .expect("a localfunc");
        let bid = res.node_bid[localfunc as usize].expect("own binding");
        let e = analyzer.effects_for_statement(localfunc);
        assert!(e.writes.contains(&bid), "{e:?}");
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod borrowing_form_tests {
    use super::*;

    const SOURCES: [&str; 4] = [
        "local x=0 function f(a) x=a return x end function onTick() output.setNumber(1,f(2)) end",
        "a=b b=c c=d x=a.getNumber function onTick() output.setNumber(1,x(2)) end",
        "for i=1,3 do t[i]=i end while q do q=p() end repeat r() until s",
        "local t={} function t.m(v) return v*2 end local y=t.m(21)",
    ];

    #[test]
    fn into_forms_match_owned_forms_for_all_nodes_with_reused_accumulator() {
        for source in SOURCES {
            let (ast, root) = storm_lua_syntax::parse_source(source).unwrap();
            let res = crate::resolver::resolve(&ast, root);
            let analyzer = EffectAnalyzer::new(&ast, &res, root, true);
            // One accumulator reused for every query of both forms,
            // starting from a deliberately non-empty state.
            let mut out = Effects {
                reads: vec![u32::MAX],
                writes: vec![u32::MAX, u32::MAX],
                calls: true,
                ordered: true,
                may_throw: true,
                stable: false,
            };
            for id in 0..ast.nodes.len() as NodeId {
                analyzer.effects_for_statement_into(id, &mut out);
                assert_eq!(
                    out,
                    analyzer.effects_for_statement(id),
                    "stmt {id} {source}"
                );
                analyzer.effects_for_expr_into(id, &mut out);
                assert_eq!(out, analyzer.effects_for_expr(id), "expr {id} {source}");
            }
        }
    }

    #[test]
    fn into_forms_observe_public_state_mutations() {
        // The borrowing forms must not cache: edits to the public
        // analysis state between calls are reflected immediately,
        // exactly as with the owned forms.
        let source = "local x=0 local function it() x=1 end for _ in it do end";
        let (ast, root) = storm_lua_syntax::parse_source(source).unwrap();
        let res = crate::resolver::resolve(&ast, root);
        let mut analyzer = EffectAnalyzer::new(&ast, &res, root, false);
        let mut out = empty_effects();
        analyzer.effects_for_statement_into(root, &mut out);
        let before = out.clone();

        analyzer.stable_reads = true;
        if let Some(i) = analyzer.summaries.iter().position(Option::is_some) {
            analyzer.summaries[i] = None;
        }
        analyzer.effects_for_statement_into(root, &mut out);
        let mut expected = EffectAnalyzer::new(&ast, &res, root, true);
        if expected.summaries.len() == analyzer.summaries.len() {
            expected.summaries = analyzer.summaries.clone();
        }
        assert_eq!(out, expected.effects_for_statement(root));
        let _ = before;
    }

    #[test]
    fn local_env_and_host_on_entrypoints_are_not_certified_as_tick_only() {
        for source in [
            "local _ENV = custom\nfunction onTick()\n  local x = input.getNumber(1)\nend",
            "local function wrap(_ENV)\n  function onTick()\n    local x = input.getNumber(1)\n  end\nend",
            "function onRender()\n  local x = input.getNumber(1)\nend\nfunction onTick()\n  if false then onRender() end\nend",
            "function onCustomCommand()\n  local x = input.getNumber(1)\nend\nfunction onTick()\n  if false then onCustomCommand() end\nend",
        ] {
            let (ast, root) = storm_lua_syntax::parse_source(source).unwrap();
            let res = crate::resolver::resolve(&ast, root);
            let analyzer = EffectAnalyzer::new(&ast, &res, root, true);
            let mut found = false;
            storm_lua_syntax::ast_utils::walk(&ast, root, &mut |id| {
                if let Node::Call(callee, _, _) = ast.node(id) {
                    if analyzer.resolve_builtin_reference(*callee).as_deref()
                        == Some("input.getNumber")
                    {
                        found = true;
                        assert_eq!(
                            analyzer.callback_phase(id),
                            CallbackPhase::Unknown,
                            "unexpected phase certification in: {source}"
                        );
                        assert!(
                            analyzer.effects_for_expr(id).may_throw,
                            "expected may_throw in: {source}"
                        );
                    }
                }
            });
            assert!(found, "did not find input.getNumber call in: {source}");
        }
    }
}

#[cfg(test)]
mod effect_analyzer_trait_tests {
    use super::EffectAnalyzer;

    #[test]
    fn effect_analyzer_is_sync_and_ref_unwind_safe() {
        fn assert_traits<T: Sync + std::panic::RefUnwindSafe>() {}
        assert_traits::<EffectAnalyzer<'static>>();
    }
}
