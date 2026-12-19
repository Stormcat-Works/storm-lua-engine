//! Stormworks 固有制限の検出（v0.6.0）。
//!
//! Stormworks のサンドボックスは標準 Lua の一部しか提供しない（利用可能なルートは
//! `resolver::API_ROOTS` が正本）。また `input.`/`output.` は `onTick` コールバックの
//! 中でしか使えず、`screen.` は `onDraw` コールバックの中でしか使えない。
//!
//! 検出ロジックはここに一箇所だけ実装し、severity は呼び出し側が指定する:
//! - `analyze()` → `Severity::Warning`（リンター警告。実行は妨げない。`--@storm ignore`/
//!   `disabledRules` で抑制可能）
//! - `compile()` / `compile_project()` / `buildLifeboat()` → `Severity::Error`
//!
//! 標準機能の可否は単一ソース・プロジェクト双方の共通environment契約で検査する。

use std::collections::{HashSet as StdHashSet, VecDeque};

use crate::fxhash::{FxHashMap as HashMap, FxHashSet as HashSet};

use crate::diagnostic::{codes, Diagnostic, Range, Severity};
use crate::project::ModuleAnalysis;
use crate::resolver::{resolve, BindingId, BindingKind, Resolution};
use storm_lua_syntax::ast::{Ast, Node, NodeId, TableField};
use storm_lua_syntax::ast_utils::{for_each_child_key, walk};
use storm_lua_syntax::numeric::decode_lua_string;
use storm_lua_syntax::parser::NodePositions;

/// Known absent game-facing globals; shared with runtime environment construction.
pub use storm_lua_spec::environment::GAME_UNAVAILABLE as UNAVAILABLE_LUA_BUILTINS;

/// Whether a standard global is absent from the game profile.
pub fn is_unavailable_builtin(name: &str) -> bool {
    storm_lua_spec::environment::EnvironmentProfile::Game.is_unavailable(name)
}

fn diagnostic(
    severity: Severity,
    code: &'static str,
    message: impl Into<String>,
    module: &str,
    range: Option<Range>,
) -> Diagnostic {
    Diagnostic {
        code,
        severity,
        message: message.into(),
        module: Some(module.to_string()),
        range,
    }
}

/// `sw-unavailable-global`: 既知の Stormworks 非搭載ビルトインへのグローバル読み取り参照。
fn unavailable_global_diagnostics(
    key: &str,
    analysis: &ModuleAnalysis,
    written_globals: &StdHashSet<String>,
    severity: Severity,
) -> Vec<Diagnostic> {
    crate::environment_checks::diagnostics(
        &analysis.ast,
        analysis.root,
        Some(&analysis.positions),
        storm_lua_spec::environment::EnvironmentProfile::Game,
        &[],
        written_globals,
        severity,
        Some(key),
    )
}

const PHASE_TICK: u8 = 1;
const PHASE_DRAW: u8 = 2;
const PHASE_OTHER: u8 = 4;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum EffectivePhase {
    Tick,
    Draw,
    Other,
}

impl EffectivePhase {
    fn from_mask(mask: u8) -> Self {
        match mask {
            PHASE_TICK => Self::Tick,
            PHASE_DRAW => Self::Draw,
            _ => Self::Other,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PhaseApi {
    Input,
    Output,
    Screen,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ApiValue {
    /// Root table itself (`input`, `output`, `screen`).
    Table(PhaseApi),
    /// A member function of the root table (`input.getNumber`, `output.setBool`, `screen.drawRect`).
    Member(PhaseApi),
    /// A table containing the root table (e.g. `local t = {input}`).
    Container(PhaseApi),
    /// The unshadowed global `_ENV` table.
    Env,
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
enum FieldKey {
    Str(String),
    Int(usize),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum AliasSlot {
    #[default]
    Unset,
    Value(ApiValue),
    Conflict,
}

impl AliasSlot {
    fn merge(&mut self, val: ApiValue) -> bool {
        match *self {
            AliasSlot::Unset => {
                *self = AliasSlot::Value(val);
                true
            }
            AliasSlot::Value(existing) if existing == val => false,
            AliasSlot::Value(_) => {
                *self = AliasSlot::Conflict;
                true
            }
            AliasSlot::Conflict => false,
        }
    }

    fn value(self) -> Option<ApiValue> {
        match self {
            AliasSlot::Value(v) => Some(v),
            AliasSlot::Unset | AliasSlot::Conflict => None,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
enum FnKey {
    Binding(BindingId),
    Field(BindingId, String),
}

fn unwrap_parens(ast: &Ast, mut id: NodeId) -> NodeId {
    while let Node::Paren(inner) = ast.node(id) {
        id = *inner;
    }
    id
}

fn is_global_name(ast: &Ast, res: &Resolution, id: NodeId, target: &str) -> bool {
    let id = unwrap_parens(ast, id);
    let Node::Name(sym) = ast.node(id) else {
        return false;
    };
    if ast.strings.get(*sym) != target {
        return false;
    }
    res.node_bid[id as usize].is_some_and(|bid| res.binding(bid).kind == BindingKind::Global)
}

fn fn_key_of(ast: &Ast, res: &Resolution, target: NodeId) -> Option<FnKey> {
    let target = unwrap_parens(ast, target);
    match ast.node(target) {
        Node::Name(_) => res.node_bid[target as usize].map(FnKey::Binding),
        Node::Index(base, key, _) => {
            let base = unwrap_parens(ast, *base);
            if let (Node::Name(_), Node::Str(raw)) =
                (ast.node(base), ast.node(unwrap_parens(ast, *key)))
            {
                let bid = res.node_bid[base as usize]?;
                Some(FnKey::Field(bid, decode_lua_string(raw)?))
            } else {
                None
            }
        }
        Node::Methodname(base, sym) => {
            let base = unwrap_parens(ast, *base);
            if let Node::Name(_) = ast.node(base) {
                let bid = res.node_bid[base as usize]?;
                Some(FnKey::Field(bid, ast.strings.get(*sym).to_string()))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Extract the first expression of a `return ...` from a linked module wrapper function body, if any.
fn module_wrapper_return_expr(ast: &Ast, fn_id: NodeId) -> Option<NodeId> {
    let Node::Function(_, _, body) = ast.node(fn_id) else {
        return None;
    };
    let Node::Block(stmts) = ast.node(*body) else {
        return None;
    };
    let mut ret_expr = None;
    for &stmt in stmts {
        if let Node::Return(es) = ast.node(stmt) {
            if let Some(&first) = es.first() {
                ret_expr = Some(first);
            }
        }
    }
    ret_expr
}

/// Detect linked-module wrapper registration:
/// `REG["key"] = { function(...) ... end }`
fn linked_module_reg_entry(ast: &Ast, lhs: NodeId, rhs: NodeId) -> Option<(String, NodeId)> {
    let Node::Index(reg_obj, key_node, false) = ast.node(lhs) else {
        return None;
    };
    let Node::Name(reg_sym) = ast.node(*reg_obj) else {
        return None;
    };
    if !ast.strings.get(*reg_sym).starts_with("__stormmin_link_") {
        return None;
    }
    let Node::Str(raw_key) = ast.node(*key_node) else {
        return None;
    };
    let key = decode_lua_string(raw_key)?;
    let Node::Table(fields) = ast.node(unwrap_parens(ast, rhs)) else {
        return None;
    };
    if fields.len() != 1 {
        return None;
    }
    let TableField::Arr(fn_id) = fields[0] else {
        return None;
    };
    if matches!(ast.node(fn_id), Node::Function(..)) {
        Some((key, fn_id))
    } else {
        None
    }
}

/// Detect linked-module value load: `REG["key"][2]`.
fn linked_module_load_key(ast: &Ast, expr: NodeId) -> Option<String> {
    let Node::Index(inner, idx_node, false) = ast.node(unwrap_parens(ast, expr)) else {
        return None;
    };
    let Node::Num(num) = ast.node(*idx_node) else {
        return None;
    };
    if num.as_ref() != "2" {
        return None;
    }
    let Node::Index(reg_obj, key_node, false) = ast.node(*inner) else {
        return None;
    };
    let Node::Name(reg_sym) = ast.node(*reg_obj) else {
        return None;
    };
    if !ast.strings.get(*reg_sym).starts_with("__stormmin_link_") {
        return None;
    }
    let Node::Str(raw_key) = ast.node(*key_node) else {
        return None;
    };
    decode_lua_string(raw_key)
}

fn insert_fn_binding(
    map: &mut HashMap<FnKey, NodeId>,
    ambiguous: &mut HashSet<FnKey>,
    key: FnKey,
    fn_id: NodeId,
) -> bool {
    if ambiguous.contains(&key) {
        return false;
    }
    match map.get(&key) {
        None => {
            map.insert(key, fn_id);
            true
        }
        Some(&existing) if existing == fn_id => false,
        Some(_) => {
            map.remove(&key);
            ambiguous.insert(key);
            true
        }
    }
}

/// Mark any `Node::Function` directly contained inside a table literal or `return`
/// expression (including nested tables/parens, without crossing into nested function bodies)
/// as controlled so it does not silently inherit an enclosing callback phase.
fn mark_escaping_closures_controlled(ast: &Ast, id: NodeId, controlled_fns: &mut HashSet<NodeId>) {
    match ast.node(id) {
        Node::Function(..) => {
            controlled_fns.insert(id);
        }
        _ => {
            let mut children = Vec::new();
            for_each_child_key(ast, id, &mut |_k, child| children.push(child));
            for child in children {
                mark_escaping_closures_controlled(ast, child, controlled_fns);
            }
        }
    }
}

fn bind_table_function_fields(
    ast: &Ast,
    res: &Resolution,
    table_id: NodeId,
    owner_bid: BindingId,
    map: &mut HashMap<FnKey, NodeId>,
    ambiguous: &mut HashSet<FnKey>,
    bound_fns: &mut HashSet<NodeId>,
) -> bool {
    let Node::Table(fields) = ast.node(unwrap_parens(ast, table_id)) else {
        return false;
    };
    let mut changed = false;
    for field in fields {
        let (field_name, val_id) = match field {
            TableField::Name(sym, v) => (ast.strings.get(*sym).to_string(), *v),
            TableField::KVar(k, v) => {
                if let Node::Str(raw) = ast.node(unwrap_parens(ast, *k)) {
                    let Some(name) = decode_lua_string(raw) else {
                        continue;
                    };
                    (name, *v)
                } else {
                    continue;
                }
            }
            TableField::Arr(_) => continue,
        };
        let val = unwrap_parens(ast, val_id);
        if matches!(ast.node(val), Node::Function(..)) {
            if insert_fn_binding(map, ambiguous, FnKey::Field(owner_bid, field_name), val) {
                changed = true;
            }
            bound_fns.insert(val);
        } else if let Some(val_key) = fn_key_of(ast, res, val) {
            if let Some(&fn_id) = map.get(&val_key) {
                if insert_fn_binding(map, ambiguous, FnKey::Field(owner_bid, field_name), fn_id) {
                    changed = true;
                }
            }
        }
    }
    changed
}

fn copy_fn_binding_and_fields(
    bindings: &mut HashMap<FnKey, NodeId>,
    ambiguous: &mut HashSet<FnKey>,
    src_key: &FnKey,
    dst_key: FnKey,
) -> bool {
    let mut changed = false;
    if let Some(&fn_id) = bindings.get(src_key) {
        if insert_fn_binding(bindings, ambiguous, dst_key.clone(), fn_id) {
            changed = true;
        }
    }
    if let (FnKey::Binding(src_bid), FnKey::Binding(dst_bid)) = (src_key, &dst_key) {
        let field_entries: Vec<(String, NodeId)> = bindings
            .iter()
            .filter_map(|(k, &fn_id)| match k {
                FnKey::Field(b, field) if b == src_bid => Some((field.clone(), fn_id)),
                _ => None,
            })
            .collect();
        for (field, fn_id) in field_entries {
            if insert_fn_binding(bindings, ambiguous, FnKey::Field(*dst_bid, field), fn_id) {
                changed = true;
            }
        }
    }
    changed
}

struct PhaseGraph {
    /// Function node -> bitmask of phases (`PHASE_TICK`, `PHASE_DRAW`, `PHASE_OTHER`).
    fn_masks: HashMap<NodeId, u8>,
    /// All function nodes that are bound to a named callback/binding, escaping table/return,
    /// or module wrapper (their phase is determined strictly by `fn_masks`, never inherited).
    controlled_fns: HashSet<NodeId>,
    /// Unique static function bindings (`FnKey` -> `Node::Function`).
    bindings: HashMap<FnKey, NodeId>,
    /// Function nodes defined via colon method syntax (`function M:f(...)`), which take an
    /// implicit leading `self` parameter absent from `Node::Function::params`.
    method_fns: HashSet<NodeId>,
}

fn collect_calls_in_body(
    ast: &Ast,
    res: &Resolution,
    id: NodeId,
    out_keys: &mut Vec<FnKey>,
    out_iifes: &mut Vec<NodeId>,
) {
    match ast.node(id) {
        Node::Function(..) => {
            // Do not cross into nested function bodies.
        }
        Node::Call(callee, args, method) => {
            let callee_id = *callee;
            let unwrapped = unwrap_parens(ast, callee_id);
            if let Some(method_sym) = method {
                if let Node::Name(_) = ast.node(unwrapped) {
                    if let Some(bid) = res.node_bid[unwrapped as usize] {
                        out_keys.push(FnKey::Field(bid, ast.strings.get(*method_sym).to_string()));
                    }
                }
            } else if matches!(ast.node(unwrapped), Node::Function(..)) {
                out_iifes.push(unwrapped);
            } else if let Some(key) = fn_key_of(ast, res, unwrapped) {
                out_keys.push(key);
            }
            collect_calls_in_body(ast, res, callee_id, out_keys, out_iifes);
            for &a in args {
                collect_calls_in_body(ast, res, a, out_keys, out_iifes);
            }
        }
        _ => {
            let mut children = Vec::new();
            for_each_child_key(ast, id, &mut |_k, child| children.push(child));
            for child in children {
                collect_calls_in_body(ast, res, child, out_keys, out_iifes);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn propagate_linked_module_load_to_key(
    ast: &Ast,
    res: &Resolution,
    linked_modules: &HashMap<String, NodeId>,
    bindings: &mut HashMap<FnKey, NodeId>,
    ambiguous: &mut HashSet<FnKey>,
    controlled_fns: &mut HashSet<NodeId>,
    dst_key: FnKey,
    expr: NodeId,
) -> bool {
    let expr_u = unwrap_parens(ast, expr);
    let Some(mod_key) = linked_module_load_key(ast, expr_u) else {
        return false;
    };
    let Some(&wrapper_fn) = linked_modules.get(&mod_key) else {
        return false;
    };
    let Some(ret_expr) = module_wrapper_return_expr(ast, wrapper_fn) else {
        return false;
    };
    let ret = unwrap_parens(ast, ret_expr);
    if matches!(ast.node(ret), Node::Function(..)) {
        controlled_fns.insert(ret);
        insert_fn_binding(bindings, ambiguous, dst_key, ret)
    } else if matches!(ast.node(ret), Node::Table(..)) {
        if let FnKey::Binding(dst_bid) = dst_key {
            bind_table_function_fields(ast, res, ret, dst_bid, bindings, ambiguous, controlled_fns)
        } else {
            false
        }
    } else if let Some(ret_key) = fn_key_of(ast, res, ret) {
        copy_fn_binding_and_fields(bindings, ambiguous, &ret_key, dst_key)
    } else {
        false
    }
}

fn build_phase_graph(ast: &Ast, res: &Resolution, root: NodeId) -> PhaseGraph {
    let mut bindings: HashMap<FnKey, NodeId> = HashMap::default();
    let mut ambiguous: HashSet<FnKey> = HashSet::default();
    let mut invalidated_keys: HashSet<FnKey> = HashSet::default();
    let mut invalidated_tables: HashSet<BindingId> = HashSet::default();
    let mut controlled_fns: HashSet<NodeId> = HashSet::default();
    let mut method_fns: HashSet<NodeId> = HashSet::default();
    let mut linked_modules: HashMap<String, NodeId> = HashMap::default();
    let mut fn_masks: HashMap<NodeId, u8> = HashMap::default();
    let mut local_and_assign_nodes: Vec<NodeId> = Vec::new();

    // Pass 1: collect all function definitions, linked module wrappers, escaping
    // table/return closures, and direct callback definitions.
    walk(ast, root, &mut |id| match ast.node(id) {
        Node::Localfunc(_, fn_) => {
            let fn_id = *fn_;
            if matches!(ast.node(fn_id), Node::Function(..)) {
                controlled_fns.insert(fn_id);
                if let Some(bid) = res.node_bid[id as usize] {
                    insert_fn_binding(&mut bindings, &mut ambiguous, FnKey::Binding(bid), fn_id);
                }
            }
        }
        Node::Funcstat(target, fn_) => {
            let (target_id, fn_id) = (*target, *fn_);
            if matches!(ast.node(fn_id), Node::Function(..)) {
                controlled_fns.insert(fn_id);
                if matches!(
                    ast.node(unwrap_parens(ast, target_id)),
                    Node::Methodname(..)
                ) {
                    method_fns.insert(fn_id);
                }
                if is_global_name(ast, res, target_id, "onTick") {
                    *fn_masks.entry(fn_id).or_insert(0) |= PHASE_TICK;
                } else if is_global_name(ast, res, target_id, "onDraw") {
                    *fn_masks.entry(fn_id).or_insert(0) |= PHASE_DRAW;
                } else if is_global_name(ast, res, target_id, "httpReply") {
                    *fn_masks.entry(fn_id).or_insert(0) |= PHASE_OTHER;
                }
                if let Some(key) = fn_key_of(ast, res, target_id) {
                    insert_fn_binding(&mut bindings, &mut ambiguous, key, fn_id);
                }
            }
        }
        Node::Table(_) | Node::Return(_) => {
            mark_escaping_closures_controlled(ast, id, &mut controlled_fns);
        }
        Node::Local(_, es) => {
            local_and_assign_nodes.push(id);
            let bids = &res.node_bids[id as usize];
            for (i, &bid) in bids.iter().enumerate() {
                if let Some(&e) = es.get(i) {
                    let unwrapped = unwrap_parens(ast, e);
                    if matches!(ast.node(unwrapped), Node::Function(..)) {
                        controlled_fns.insert(unwrapped);
                        insert_fn_binding(
                            &mut bindings,
                            &mut ambiguous,
                            FnKey::Binding(bid),
                            unwrapped,
                        );
                    } else if let Node::Table(fields) = ast.node(unwrapped) {
                        bind_table_function_fields(
                            ast,
                            res,
                            unwrapped,
                            bid,
                            &mut bindings,
                            &mut ambiguous,
                            &mut controlled_fns,
                        );
                        for field in fields {
                            let (name_opt, val_node) = match field {
                                TableField::Name(sym, v) => {
                                    (Some(ast.strings.get(*sym).to_string()), *v)
                                }
                                TableField::KVar(k, v) => (
                                    match static_index_key(ast, *k) {
                                        Some(FieldKey::Str(s)) => Some(s),
                                        _ => None,
                                    },
                                    *v,
                                ),
                                TableField::Arr(_) => (None, 0),
                            };
                            if let Some(fname) = name_opt {
                                let vu = unwrap_parens(ast, val_node);
                                if !matches!(ast.node(vu), Node::Function(..) | Node::Nil) {
                                    invalidated_keys.insert(FnKey::Field(bid, fname));
                                }
                            }
                        }
                    } else if linked_module_load_key(ast, unwrapped).is_none()
                        && !matches!(ast.node(unwrapped), Node::Nil)
                    {
                        invalidated_keys.insert(FnKey::Binding(bid));
                        invalidated_tables.insert(bid);
                    }
                } else if !es.is_empty() {
                    // Multi-return overflow slot (e.g. `local a, run = f()`).
                    invalidated_keys.insert(FnKey::Binding(bid));
                    invalidated_tables.insert(bid);
                }
            }
        }
        Node::Assign(vs, es) => {
            local_and_assign_nodes.push(id);
            for (i, &v) in vs.iter().enumerate() {
                if let Some(&e) = es.get(i) {
                    if let Some((mod_key, wrapper_fn)) = linked_module_reg_entry(ast, v, e) {
                        linked_modules.insert(mod_key, wrapper_fn);
                        controlled_fns.insert(wrapper_fn);
                        *fn_masks.entry(wrapper_fn).or_insert(0) |= PHASE_OTHER;
                        continue;
                    }
                    let unwrapped = unwrap_parens(ast, e);
                    if matches!(ast.node(unwrapped), Node::Function(..)) {
                        controlled_fns.insert(unwrapped);
                        if is_global_name(ast, res, v, "onTick") {
                            *fn_masks.entry(unwrapped).or_insert(0) |= PHASE_TICK;
                        } else if is_global_name(ast, res, v, "onDraw") {
                            *fn_masks.entry(unwrapped).or_insert(0) |= PHASE_DRAW;
                        } else if is_global_name(ast, res, v, "httpReply") {
                            *fn_masks.entry(unwrapped).or_insert(0) |= PHASE_OTHER;
                        }
                        if let Some(key) = fn_key_of(ast, res, v) {
                            insert_fn_binding(&mut bindings, &mut ambiguous, key, unwrapped);
                        }
                    } else if let Node::Table(fields) = ast.node(unwrapped) {
                        if let Some(FnKey::Binding(bid)) = fn_key_of(ast, res, v) {
                            bind_table_function_fields(
                                ast,
                                res,
                                unwrapped,
                                bid,
                                &mut bindings,
                                &mut ambiguous,
                                &mut controlled_fns,
                            );
                            for field in fields {
                                let (name_opt, val_node) = match field {
                                    TableField::Name(sym, val) => {
                                        (Some(ast.strings.get(*sym).to_string()), *val)
                                    }
                                    TableField::KVar(k, val) => (
                                        match static_index_key(ast, *k) {
                                            Some(FieldKey::Str(s)) => Some(s),
                                            _ => None,
                                        },
                                        *val,
                                    ),
                                    TableField::Arr(_) => (None, 0),
                                };
                                if let Some(fname) = name_opt {
                                    let vu = unwrap_parens(ast, val_node);
                                    if !matches!(ast.node(vu), Node::Function(..) | Node::Nil) {
                                        invalidated_keys.insert(FnKey::Field(bid, fname));
                                    }
                                }
                            }
                        } else if let Some(key) = fn_key_of(ast, res, v) {
                            invalidated_keys.insert(key);
                        }
                    } else if linked_module_load_key(ast, unwrapped).is_none() {
                        if let Some(key) = fn_key_of(ast, res, v) {
                            if let FnKey::Binding(bid) = &key {
                                invalidated_tables.insert(*bid);
                            }
                            invalidated_keys.insert(key);
                        }
                    }
                } else if let Some(key) = fn_key_of(ast, res, v) {
                    if let FnKey::Binding(bid) = &key {
                        invalidated_tables.insert(*bid);
                    }
                    invalidated_keys.insert(key);
                }
            }
        }
        _ => {}
    });

    // Pass 2: fixpoint propagation for linked-module loads/re-exports.
    if !linked_modules.is_empty() {
        for _ in 0..8 {
            let mut changed = false;
            for &id in &local_and_assign_nodes {
                match ast.node(id) {
                    Node::Local(_, es) => {
                        let bids = &res.node_bids[id as usize];
                        for (i, &e) in es.iter().enumerate() {
                            let Some(&bid) = bids.get(i) else {
                                continue;
                            };
                            if propagate_linked_module_load_to_key(
                                ast,
                                res,
                                &linked_modules,
                                &mut bindings,
                                &mut ambiguous,
                                &mut controlled_fns,
                                FnKey::Binding(bid),
                                e,
                            ) {
                                changed = true;
                            }
                        }
                    }
                    Node::Assign(vs, es) => {
                        for (&v, &e) in vs.iter().zip(es.iter()) {
                            if linked_module_reg_entry(ast, v, e).is_some() {
                                continue;
                            }
                            if let Some(dst_key) = fn_key_of(ast, res, v) {
                                if propagate_linked_module_load_to_key(
                                    ast,
                                    res,
                                    &linked_modules,
                                    &mut bindings,
                                    &mut ambiguous,
                                    &mut controlled_fns,
                                    dst_key,
                                    e,
                                ) {
                                    changed = true;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            if !changed {
                break;
            }
        }
    }

    // Resolve function aliases (`local alias = tick_impl; onTick = alias`) for callback seeding
    // without relaxing indirect value-passing call checks inside function bodies.
    let mut callback_aliases = bindings.clone();
    let mut callback_ambiguous = ambiguous.clone();

    // Invalidate any helper binding or table field that was also assigned a non-function
    // RHS (e.g. `run = defer`, `t.run = x`, `t = other`) so `PhaseGraph.bindings` never
    // retains a stale helper target, even if a later `Node::Function` assignment exists.
    for key in &invalidated_keys {
        bindings.remove(key);
        ambiguous.insert(key.clone());
    }
    if !invalidated_tables.is_empty() {
        let stale_fields: Vec<FnKey> = bindings
            .keys()
            .filter(|k| matches!(k, FnKey::Field(bid, _) if invalidated_tables.contains(bid)))
            .cloned()
            .collect();
        for key in stale_fields {
            bindings.remove(&key);
            ambiguous.insert(key);
        }
    }
    for _ in 0..8 {
        let mut changed = false;
        for &id in &local_and_assign_nodes {
            match ast.node(id) {
                Node::Local(_, es) => {
                    let bids = &res.node_bids[id as usize];
                    for (i, &e) in es.iter().enumerate() {
                        let Some(&bid) = bids.get(i) else {
                            continue;
                        };
                        let eu = unwrap_parens(ast, e);
                        if matches!(ast.node(eu), Node::Table(..)) {
                            if bind_table_function_fields(
                                ast,
                                res,
                                eu,
                                bid,
                                &mut callback_aliases,
                                &mut callback_ambiguous,
                                &mut controlled_fns,
                            ) {
                                changed = true;
                            }
                        } else if let Some(src_key) = fn_key_of(ast, res, eu) {
                            if copy_fn_binding_and_fields(
                                &mut callback_aliases,
                                &mut callback_ambiguous,
                                &src_key,
                                FnKey::Binding(bid),
                            ) {
                                changed = true;
                            }
                        }
                    }
                }
                Node::Assign(vs, es) => {
                    for (&v, &e) in vs.iter().zip(es.iter()) {
                        if linked_module_reg_entry(ast, v, e).is_some() {
                            continue;
                        }
                        if let Some(dst_key) = fn_key_of(ast, res, v) {
                            let eu = unwrap_parens(ast, e);
                            if let Some(src_key) = fn_key_of(ast, res, eu) {
                                if copy_fn_binding_and_fields(
                                    &mut callback_aliases,
                                    &mut callback_ambiguous,
                                    &src_key,
                                    dst_key,
                                ) {
                                    changed = true;
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if !changed {
            break;
        }
    }

    // Seed callback re-assignments (`onTick = alias`, `onDraw = m.draw`, etc.) after alias fixpoint.
    for &id in &local_and_assign_nodes {
        if let Node::Assign(vs, es) = ast.node(id) {
            for (v, &e) in vs.iter().zip(es.iter()) {
                let seed_mask = if is_global_name(ast, res, *v, "onTick") {
                    PHASE_TICK
                } else if is_global_name(ast, res, *v, "onDraw") {
                    PHASE_DRAW
                } else if is_global_name(ast, res, *v, "httpReply") {
                    PHASE_OTHER
                } else {
                    0
                };
                if seed_mask != 0 {
                    if let Some(rhs_key) = fn_key_of(ast, res, e) {
                        if let Some(&fn_id) = callback_aliases.get(&rhs_key) {
                            *fn_masks.entry(fn_id).or_insert(0) |= seed_mask;
                        }
                    }
                }
            }
        }
    }

    // Pass 3: propagate caller phases across the static call graph to fixpoint.
    let mut queue: VecDeque<NodeId> = VecDeque::new();

    // Seed calls from top-level chunk (PHASE_OTHER).
    let mut top_keys = Vec::new();
    let mut top_iifes = Vec::new();
    collect_calls_in_body(ast, res, root, &mut top_keys, &mut top_iifes);
    for key in top_keys {
        if let Some(&callee_fn) = bindings.get(&key) {
            let entry = fn_masks.entry(callee_fn).or_insert(0);
            if (*entry & PHASE_OTHER) == 0 {
                *entry |= PHASE_OTHER;
                queue.push_back(callee_fn);
            }
        }
    }
    for iife in top_iifes {
        let entry = fn_masks.entry(iife).or_insert(0);
        if (*entry & PHASE_OTHER) == 0 {
            *entry |= PHASE_OTHER;
            queue.push_back(iife);
        }
    }

    for &fn_id in fn_masks.keys() {
        queue.push_back(fn_id);
    }

    while let Some(fn_id) = queue.pop_front() {
        let mask = fn_masks.get(&fn_id).copied().unwrap_or(0);
        if mask == 0 {
            continue;
        }
        let Node::Function(_, _, body) = ast.node(fn_id) else {
            continue;
        };
        let mut keys = Vec::new();
        let mut iifes = Vec::new();
        collect_calls_in_body(ast, res, *body, &mut keys, &mut iifes);
        for key in keys {
            if let Some(&callee_fn) = bindings.get(&key) {
                let entry = fn_masks.entry(callee_fn).or_insert(0);
                let new_mask = *entry | mask;
                if new_mask != *entry {
                    *entry = new_mask;
                    queue.push_back(callee_fn);
                }
            }
        }
        for iife in iifes {
            let entry = fn_masks.entry(iife).or_insert(0);
            let new_mask = *entry | mask;
            if new_mask != *entry {
                *entry = new_mask;
                queue.push_back(iife);
            }
        }
    }

    PhaseGraph {
        fn_masks,
        controlled_fns,
        bindings,
        method_fns,
    }
}

struct ApiAliases {
    bindings: Vec<AliasSlot>,
    fields: HashMap<(BindingId, FieldKey), AliasSlot>,
    fn_returns: HashMap<(FnKey, usize), AliasSlot>,
    /// Whether global `input`, `output`, `screen` are unwritten (not shadowed by script global).
    global_api_available: [bool; 3],
}

impl ApiAliases {
    fn env_api(&self, name: &str) -> Option<ApiValue> {
        match name {
            "input" if self.global_api_available[0] => Some(ApiValue::Table(PhaseApi::Input)),
            "output" if self.global_api_available[1] => Some(ApiValue::Table(PhaseApi::Output)),
            "screen" if self.global_api_available[2] => Some(ApiValue::Table(PhaseApi::Screen)),
            _ => None,
        }
    }
}

fn static_index_key(ast: &Ast, key: NodeId) -> Option<FieldKey> {
    match ast.node(unwrap_parens(ast, key)) {
        Node::Str(raw) => storm_lua_syntax::numeric::decode_lua_string(raw).map(FieldKey::Str),
        Node::Num(raw) => raw
            .parse::<usize>()
            .ok()
            .filter(|&n| n >= 1)
            .map(FieldKey::Int),
        _ => None,
    }
}

fn eval_api_value(
    ast: &Ast,
    res: &Resolution,
    aliases: &ApiAliases,
    id: NodeId,
) -> Option<ApiValue> {
    let id = unwrap_parens(ast, id);
    match ast.node(id) {
        Node::Name(_) => {
            let bid = res.node_bid[id as usize]?;
            aliases.bindings[bid as usize].value()
        }
        Node::Index(obj, key, _) => {
            let obj_u = unwrap_parens(ast, *obj);
            if let Some(k) = static_index_key(ast, *key) {
                if eval_api_value(ast, res, aliases, obj_u) == Some(ApiValue::Env) {
                    if let FieldKey::Str(name) = &k {
                        return aliases.env_api(name);
                    }
                }
                if let Node::Name(_) = ast.node(obj_u) {
                    if let Some(bid) = res.node_bid[obj_u as usize] {
                        if let Some(&slot) = aliases.fields.get(&(bid, k.clone())) {
                            return slot.value();
                        }
                    }
                } else if let Node::Table(fields) = ast.node(obj_u) {
                    let mut arr_idx = 1usize;
                    for field in fields {
                        match field {
                            TableField::Name(sym, val) => {
                                if matches!(&k, FieldKey::Str(s) if s == ast.strings.get(*sym)) {
                                    return eval_api_value(ast, res, aliases, *val);
                                }
                            }
                            TableField::KVar(fk, val) => {
                                if static_index_key(ast, *fk).as_ref() == Some(&k) {
                                    return eval_api_value(ast, res, aliases, *val);
                                }
                            }
                            TableField::Arr(val) => {
                                if k == FieldKey::Int(arr_idx) {
                                    return eval_api_value(ast, res, aliases, *val);
                                }
                                arr_idx += 1;
                            }
                        }
                    }
                }
            }
            match eval_api_value(ast, res, aliases, *obj)? {
                ApiValue::Table(api) => Some(ApiValue::Member(api)),
                ApiValue::Container(api) => Some(ApiValue::Table(api)),
                ApiValue::Member(_) | ApiValue::Env => None,
            }
        }
        Node::Call(callee, _, None) => {
            let key = fn_key_of(ast, res, *callee)?;
            aliases.fn_returns.get(&(key, 0)).and_then(|s| s.value())
        }
        Node::Table(fields) => {
            // Only collapse array/unnamed entries to a table-wide ApiValue when ALL
            // array elements evaluate to the exact same API (e.g. `{input}`), so mixed
            // arrays like `{input, screen}` or `{math.abs, output.setNumber}` are
            // tracked per-index in `aliases.fields` without collapsing or shadowing.
            let mut uniform: Option<ApiValue> = None;
            let mut arr_count = 0usize;
            for field in fields {
                if let TableField::Arr(v) = field {
                    arr_count += 1;
                    let elem = match eval_api_value(ast, res, aliases, *v) {
                        Some(ApiValue::Table(api)) => ApiValue::Container(api),
                        Some(ApiValue::Member(api)) => ApiValue::Table(api),
                        _ => return None,
                    };
                    match uniform {
                        None => uniform = Some(elem),
                        Some(prev) if prev == elem => {}
                        Some(_) => return None,
                    }
                }
            }
            if arr_count > 0 {
                uniform
            } else {
                None
            }
        }
        _ => None,
    }
}

fn record_table_literal_fields(
    ast: &Ast,
    res: &Resolution,
    aliases: &mut ApiAliases,
    bid: BindingId,
    expr: NodeId,
) -> bool {
    let Node::Table(fields) = ast.node(unwrap_parens(ast, expr)) else {
        return false;
    };
    let mut changed = false;
    let fields = fields.clone();
    let mut arr_idx = 1usize;
    for field in fields {
        let (field_key, val_node) = match field {
            TableField::Name(sym, v) => (Some(FieldKey::Str(ast.strings.get(sym).to_string())), v),
            TableField::KVar(k, v) => (static_index_key(ast, k), v),
            TableField::Arr(v) => {
                let idx = arr_idx;
                arr_idx += 1;
                (Some(FieldKey::Int(idx)), v)
            }
        };
        if let Some(fkey) = field_key {
            if let Some(val) = eval_api_value(ast, res, aliases, val_node) {
                if aliases.fields.entry((bid, fkey)).or_default().merge(val) {
                    changed = true;
                }
            }
        }
    }
    changed
}

fn collect_returned_api_values(
    ast: &Ast,
    res: &Resolution,
    aliases: &ApiAliases,
    body: NodeId,
    out: &mut HashMap<usize, AliasSlot>,
) {
    match ast.node(body) {
        Node::Function(..) => {}
        Node::Return(es) => {
            for (idx, &e) in es.iter().enumerate() {
                if let Some(val) = eval_api_value(ast, res, aliases, e) {
                    out.entry(idx).or_default().merge(val);
                }
            }
        }
        _ => {
            for_each_child_key(ast, body, &mut |_k, child| {
                collect_returned_api_values(ast, res, aliases, child, out);
            });
        }
    }
}

fn record_fn_return_values(
    ast: &Ast,
    res: &Resolution,
    aliases: &mut ApiAliases,
    fn_key: &FnKey,
    body: NodeId,
) -> bool {
    let mut returned: HashMap<usize, AliasSlot> = HashMap::default();
    collect_returned_api_values(ast, res, aliases, body, &mut returned);
    let mut changed = false;
    for (idx, slot) in returned {
        if let Some(val) = slot.value() {
            if aliases
                .fn_returns
                .entry((fn_key.clone(), idx))
                .or_default()
                .merge(val)
            {
                changed = true;
            }
        } else if slot == AliasSlot::Conflict {
            let entry = aliases.fn_returns.entry((fn_key.clone(), idx)).or_default();
            if *entry != AliasSlot::Conflict {
                *entry = AliasSlot::Conflict;
                changed = true;
            }
        }
    }
    changed
}

fn copy_binding_fields(aliases: &mut ApiAliases, src_bid: BindingId, dst_bid: BindingId) -> bool {
    let entries: Vec<(FieldKey, AliasSlot)> = aliases
        .fields
        .iter()
        .filter(|((b, _), _)| *b == src_bid)
        .map(|((_, k), &v)| (k.clone(), v))
        .collect();
    let mut changed = false;
    for (k, slot) in entries {
        if let Some(val) = slot.value() {
            if aliases.fields.entry((dst_bid, k)).or_default().merge(val) {
                changed = true;
            }
        }
    }
    changed
}

fn propagate_binding_api(
    ast: &Ast,
    res: &Resolution,
    linked_modules: &HashMap<String, NodeId>,
    aliases: &mut ApiAliases,
    bid: BindingId,
    expr: NodeId,
) -> bool {
    let mut changed = false;
    let expr_u = unwrap_parens(ast, expr);
    if record_table_literal_fields(ast, res, aliases, bid, expr_u) {
        changed = true;
    }
    if let Node::Name(_) = ast.node(expr_u) {
        if let Some(src_bid) = res.node_bid[expr_u as usize] {
            if copy_binding_fields(aliases, src_bid, bid) {
                changed = true;
            }
        }
    }
    if let Some(mod_key) = linked_module_load_key(ast, expr_u) {
        if let Some(&wrapper_fn) = linked_modules.get(&mod_key) {
            if let Some(ret_expr) = module_wrapper_return_expr(ast, wrapper_fn) {
                let ret_u = unwrap_parens(ast, ret_expr);
                if record_table_literal_fields(ast, res, aliases, bid, ret_u) {
                    changed = true;
                }
                if let Node::Name(_) = ast.node(ret_u) {
                    if let Some(ret_bid) = res.node_bid[ret_u as usize] {
                        if copy_binding_fields(aliases, ret_bid, bid) {
                            changed = true;
                        }
                    }
                }
                if let Some(val) = eval_api_value(ast, res, aliases, ret_u) {
                    if aliases.bindings[bid as usize].merge(val) {
                        changed = true;
                    }
                }
            }
        }
    }
    if let Some(val) = eval_api_value(ast, res, aliases, expr_u) {
        if aliases.bindings[bid as usize].merge(val) {
            changed = true;
        }
    }
    changed
}

fn eval_rhs_api_for_slot(
    ast: &Ast,
    res: &Resolution,
    linked_modules: &HashMap<String, NodeId>,
    aliases: &ApiAliases,
    es: &[NodeId],
    idx: usize,
) -> Option<ApiValue> {
    if let Some(&e) = es.get(idx) {
        let eu = unwrap_parens(ast, e);
        if let Some(mod_key) = linked_module_load_key(ast, eu) {
            if let Some(&wrapper_fn) = linked_modules.get(&mod_key) {
                if let Some(ret_expr) = module_wrapper_return_expr(ast, wrapper_fn) {
                    if let Some(v) = eval_api_value(ast, res, aliases, ret_expr) {
                        return Some(v);
                    }
                }
            }
        }
        return eval_api_value(ast, res, aliases, eu);
    }
    if let Some(&last) = es.last() {
        // Parenthesizing a trailing call `(f())` truncates multi-return values to 1 in Lua,
        // so do not unwrap parentheses when resolving overflow slots (`idx >= es.len()`).
        if let Node::Call(callee, _, None) = ast.node(last) {
            let key = fn_key_of(ast, res, *callee)?;
            let ret_idx = idx - (es.len() - 1);
            return aliases
                .fn_returns
                .get(&(key, ret_idx))
                .and_then(|s| s.value());
        }
    }
    None
}

fn compute_api_aliases(ast: &Ast, res: &Resolution, root: NodeId) -> ApiAliases {
    let mut global_api_available = [true; 3];
    for (bid, binding) in res.bindings.iter().enumerate().skip(1) {
        if binding.kind == BindingKind::Global && res.binding_write_counts[bid] != 0 {
            match ast.strings.get(binding.name) {
                "input" => global_api_available[0] = false,
                "output" => global_api_available[1] = false,
                "screen" => global_api_available[2] = false,
                _ => {}
            }
        }
    }

    let mut aliases = ApiAliases {
        bindings: vec![AliasSlot::Unset; res.bindings.len()],
        fields: HashMap::default(),
        fn_returns: HashMap::default(),
        global_api_available,
    };
    for (bid, binding) in res.bindings.iter().enumerate().skip(1) {
        if binding.kind == BindingKind::Global && res.binding_write_counts[bid] == 0 {
            let name = ast.strings.get(binding.name);
            aliases.bindings[bid] = match name {
                "input" => AliasSlot::Value(ApiValue::Table(PhaseApi::Input)),
                "output" => AliasSlot::Value(ApiValue::Table(PhaseApi::Output)),
                "screen" => AliasSlot::Value(ApiValue::Table(PhaseApi::Screen)),
                "_ENV" => AliasSlot::Value(ApiValue::Env),
                _ => AliasSlot::Unset,
            };
        }
    }

    let mut linked_modules: HashMap<String, NodeId> = HashMap::default();
    let mut whole_binding_writes: Vec<usize> = vec![0; res.bindings.len()];
    let mut stmt_nodes: Vec<NodeId> = Vec::new();
    walk(ast, root, &mut |id| match ast.node(id) {
        Node::Local(_, es) => {
            stmt_nodes.push(id);
            let bids = &res.node_bids[id as usize];
            for (i, &bid) in bids.iter().enumerate() {
                if let Some(&e) = es.get(i) {
                    if !matches!(ast.node(unwrap_parens(ast, e)), Node::Nil) {
                        whole_binding_writes[bid as usize] += 1;
                    }
                } else if !es.is_empty() {
                    whole_binding_writes[bid as usize] += 1;
                }
            }
        }
        Node::Assign(vs, es) => {
            stmt_nodes.push(id);
            for (v, &e) in vs.iter().zip(es.iter()) {
                if let Some((mod_key, wrapper_fn)) = linked_module_reg_entry(ast, *v, e) {
                    linked_modules.insert(mod_key, wrapper_fn);
                }
            }
            for (i, &v) in vs.iter().enumerate() {
                let vu = unwrap_parens(ast, v);
                if let Node::Name(_) = ast.node(vu) {
                    if let Some(bid) = res.node_bid[vu as usize] {
                        let is_nil = es
                            .get(i)
                            .is_some_and(|&e| matches!(ast.node(unwrap_parens(ast, e)), Node::Nil));
                        if !is_nil {
                            whole_binding_writes[bid as usize] += 1;
                        }
                    }
                }
            }
        }
        Node::Localfunc(..) | Node::Funcstat(..) => {
            stmt_nodes.push(id);
        }
        _ => {}
    });

    for _ in 0..8 {
        let mut changed = false;
        for &id in &stmt_nodes {
            match ast.node(id) {
                Node::Local(_, es) => {
                    let bids = &res.node_bids[id as usize];
                    for (i, &bid) in bids.iter().enumerate() {
                        if let Some(&e) = es.get(i) {
                            if propagate_binding_api(
                                ast,
                                res,
                                &linked_modules,
                                &mut aliases,
                                bid,
                                e,
                            ) {
                                changed = true;
                            }
                            if let Node::Function(_, _, body) = ast.node(unwrap_parens(ast, e)) {
                                if record_fn_return_values(
                                    ast,
                                    res,
                                    &mut aliases,
                                    &FnKey::Binding(bid),
                                    *body,
                                ) {
                                    changed = true;
                                }
                            }
                        } else if let Some(val) =
                            eval_rhs_api_for_slot(ast, res, &linked_modules, &aliases, es, i)
                        {
                            if aliases.bindings[bid as usize].merge(val) {
                                changed = true;
                            }
                        }
                    }
                }
                Node::Localfunc(_, fn_) => {
                    if let Some(bid) = res.node_bid[id as usize] {
                        if let Node::Function(_, _, body) = ast.node(*fn_) {
                            if record_fn_return_values(
                                ast,
                                res,
                                &mut aliases,
                                &FnKey::Binding(bid),
                                *body,
                            ) {
                                changed = true;
                            }
                        }
                    }
                }
                Node::Funcstat(target, fn_) => {
                    if let Some(key) = fn_key_of(ast, res, *target) {
                        if let Node::Function(_, _, body) = ast.node(*fn_) {
                            if record_fn_return_values(ast, res, &mut aliases, &key, *body) {
                                changed = true;
                            }
                        }
                    }
                }
                Node::Assign(vs, es) => {
                    for (i, &v) in vs.iter().enumerate() {
                        let vu = unwrap_parens(ast, v);
                        if let Some(&e) = es.get(i) {
                            match ast.node(vu) {
                                Node::Name(_) => {
                                    if let Some(bid) = res.node_bid[vu as usize] {
                                        if propagate_binding_api(
                                            ast,
                                            res,
                                            &linked_modules,
                                            &mut aliases,
                                            bid,
                                            e,
                                        ) {
                                            changed = true;
                                        }
                                        if let Node::Function(_, _, body) =
                                            ast.node(unwrap_parens(ast, e))
                                        {
                                            if record_fn_return_values(
                                                ast,
                                                res,
                                                &mut aliases,
                                                &FnKey::Binding(bid),
                                                *body,
                                            ) {
                                                changed = true;
                                            }
                                        }
                                    }
                                }
                                Node::Index(obj, key, _) => {
                                    let obju = unwrap_parens(ast, *obj);
                                    if let (Node::Name(_), Some(fkey)) =
                                        (ast.node(obju), static_index_key(ast, *key))
                                    {
                                        if let Some(bid) = res.node_bid[obju as usize] {
                                            if let Some(val) = eval_api_value(ast, res, &aliases, e)
                                            {
                                                if aliases
                                                    .fields
                                                    .entry((bid, fkey))
                                                    .or_default()
                                                    .merge(val)
                                                {
                                                    changed = true;
                                                }
                                            }
                                        }
                                    }
                                }
                                _ => {}
                            }
                        } else if let Some(val) =
                            eval_rhs_api_for_slot(ast, res, &linked_modules, &aliases, es, i)
                        {
                            match ast.node(vu) {
                                Node::Name(_) => {
                                    if let Some(bid) = res.node_bid[vu as usize] {
                                        if aliases.bindings[bid as usize].merge(val) {
                                            changed = true;
                                        }
                                    }
                                }
                                Node::Index(obj, key, _) => {
                                    let obju = unwrap_parens(ast, *obj);
                                    if let (Node::Name(_), Some(fkey)) =
                                        (ast.node(obju), static_index_key(ast, *key))
                                    {
                                        if let Some(bid) = res.node_bid[obju as usize] {
                                            if aliases
                                                .fields
                                                .entry((bid, fkey))
                                                .or_default()
                                                .merge(val)
                                            {
                                                changed = true;
                                            }
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if !changed {
            break;
        }
    }

    fn collect_fn_return_conflicts(
        ast: &Ast,
        res: &Resolution,
        aliases: &ApiAliases,
        fn_key: &FnKey,
        body: NodeId,
        out: &mut Vec<(FnKey, usize)>,
    ) {
        match ast.node(body) {
            Node::Function(..) => {}
            Node::Return(es) => {
                for (idx, &e) in es.iter().enumerate() {
                    if matches!(ast.node(unwrap_parens(ast, e)), Node::Nil) {
                        continue;
                    }
                    if let Some(cur) = aliases
                        .fn_returns
                        .get(&(fn_key.clone(), idx))
                        .and_then(|s| s.value())
                    {
                        if eval_api_value(ast, res, aliases, e) != Some(cur) {
                            out.push((fn_key.clone(), idx));
                        }
                    }
                }
            }
            _ => {
                for_each_child_key(ast, body, &mut |_k, child| {
                    collect_fn_return_conflicts(ast, res, aliases, fn_key, child, out);
                });
            }
        }
    }

    // Invalidate any binding, table field, or function return slot that is also
    // written/returned with a non-API or conflicting value (e.g. `fn = output.setNumber`
    // in `onTick`, `fn = math.abs` in `onDraw`), iterating to fixpoint so transitive
    // aliases (`local g = fn`, `g = get()`, `local u = t`) and overwritten tables
    // (`t = { set = math.abs }`, `t = { other = 1 }`, `t = {}`, `t = other_tbl()`)
    // are invalidated too.
    let invalidate_fn_returns_for_key =
        |key: &FnKey, aliases: &ApiAliases, out: &mut Vec<(FnKey, usize)>| {
            for ((k, idx), slot) in &aliases.fn_returns {
                if k == key && slot.value().is_some() {
                    out.push((k.clone(), *idx));
                }
            }
        };
    let invalidate_table_fn_returns =
        |bid: BindingId, aliases: &ApiAliases, out: &mut Vec<(FnKey, usize)>| {
            for ((k, idx), slot) in &aliases.fn_returns {
                if matches!(k, FnKey::Field(b, _) if *b == bid) && slot.value().is_some() {
                    out.push((k.clone(), *idx));
                }
            }
        };

    for _ in 0..8 {
        let mut binding_conflicts: Vec<BindingId> = Vec::new();
        let mut field_conflicts: Vec<(BindingId, FieldKey)> = Vec::new();
        let mut fn_return_conflicts: Vec<(FnKey, usize)> = Vec::new();
        let check_table_field_overwrites =
            |bid: BindingId,
             expr: NodeId,
             aliases: &ApiAliases,
             field_conflicts: &mut Vec<(BindingId, FieldKey)>,
             fn_return_conflicts: &mut Vec<(FnKey, usize)>| {
                let eu = unwrap_parens(ast, expr);
                match ast.node(eu) {
                    Node::Table(fields) => {
                        let mut present_keys: HashSet<FieldKey> = HashSet::default();
                        let mut arr_idx = 1usize;
                        for field in fields {
                            let (fkey_opt, val_node) = match field {
                                TableField::Name(sym, v) => {
                                    (Some(FieldKey::Str(ast.strings.get(*sym).to_string())), *v)
                                }
                                TableField::KVar(k, v) => (static_index_key(ast, *k), *v),
                                TableField::Arr(v) => {
                                    let idx = arr_idx;
                                    arr_idx += 1;
                                    (Some(FieldKey::Int(idx)), *v)
                                }
                            };
                            let Some(fkey) = fkey_opt else {
                                continue;
                            };
                            present_keys.insert(fkey.clone());
                            let val_u = unwrap_parens(ast, val_node);
                            if matches!(ast.node(val_u), Node::Nil) {
                                continue;
                            }
                            if let FieldKey::Str(fname) = &fkey {
                                let fk = FnKey::Field(bid, fname.clone());
                                if let Node::Function(_, _, body) = ast.node(val_u) {
                                    collect_fn_return_conflicts(
                                        ast,
                                        res,
                                        aliases,
                                        &fk,
                                        *body,
                                        fn_return_conflicts,
                                    );
                                } else {
                                    invalidate_fn_returns_for_key(
                                        &fk,
                                        aliases,
                                        fn_return_conflicts,
                                    );
                                }
                            }
                            if let Some(cur) = aliases
                                .fields
                                .get(&(bid, fkey.clone()))
                                .and_then(|s| s.value())
                            {
                                if eval_api_value(ast, res, aliases, val_node) != Some(cur) {
                                    field_conflicts.push((bid, fkey));
                                }
                            }
                        }
                        if whole_binding_writes[bid as usize] > 1 {
                            for ((b, fkey), slot) in &aliases.fields {
                                if *b == bid
                                    && slot.value().is_some()
                                    && !present_keys.contains(fkey)
                                {
                                    field_conflicts.push((bid, fkey.clone()));
                                }
                            }
                            for ((k, idx), slot) in &aliases.fn_returns {
                                if let FnKey::Field(b, fname) = k {
                                    if *b == bid
                                        && slot.value().is_some()
                                        && !present_keys.contains(&FieldKey::Str(fname.clone()))
                                    {
                                        fn_return_conflicts.push((k.clone(), *idx));
                                    }
                                }
                            }
                        }
                    }
                    Node::Name(_) => {
                        if let Some(src_bid) = res.node_bid[eu as usize] {
                            for ((b, fkey), slot) in &aliases.fields {
                                if *b != bid {
                                    continue;
                                }
                                let Some(cur) = slot.value() else {
                                    continue;
                                };
                                if aliases
                                    .fields
                                    .get(&(src_bid, fkey.clone()))
                                    .and_then(|s| s.value())
                                    != Some(cur)
                                {
                                    field_conflicts.push((bid, fkey.clone()));
                                }
                            }
                            for ((k, idx), slot) in &aliases.fn_returns {
                                if let FnKey::Field(b, fname) = k {
                                    if *b != bid {
                                        continue;
                                    }
                                    let Some(cur) = slot.value() else {
                                        continue;
                                    };
                                    if aliases
                                        .fn_returns
                                        .get(&(FnKey::Field(src_bid, fname.clone()), *idx))
                                        .and_then(|s| s.value())
                                        != Some(cur)
                                    {
                                        fn_return_conflicts.push((k.clone(), *idx));
                                    }
                                }
                            }
                        }
                    }
                    _ => {
                        if linked_module_load_key(ast, eu).is_none()
                            && !matches!(ast.node(eu), Node::Nil)
                        {
                            for ((b, fkey), slot) in &aliases.fields {
                                if *b == bid && slot.value().is_some() {
                                    field_conflicts.push((bid, fkey.clone()));
                                }
                            }
                            invalidate_table_fn_returns(bid, aliases, fn_return_conflicts);
                        }
                    }
                }
            };
        for &id in &stmt_nodes {
            match ast.node(id) {
                Node::Localfunc(_, fn_) => {
                    if let Some(bid) = res.node_bid[id as usize] {
                        if let Node::Function(_, _, body) = ast.node(*fn_) {
                            collect_fn_return_conflicts(
                                ast,
                                res,
                                &aliases,
                                &FnKey::Binding(bid),
                                *body,
                                &mut fn_return_conflicts,
                            );
                        }
                    }
                }
                Node::Funcstat(target, fn_) => {
                    if let Some(key) = fn_key_of(ast, res, *target) {
                        if let Node::Function(_, _, body) = ast.node(*fn_) {
                            collect_fn_return_conflicts(
                                ast,
                                res,
                                &aliases,
                                &key,
                                *body,
                                &mut fn_return_conflicts,
                            );
                        }
                    }
                }
                Node::Local(_, es) => {
                    let bids = &res.node_bids[id as usize];
                    for (i, &bid) in bids.iter().enumerate() {
                        if let Some(&e) = es.get(i) {
                            check_table_field_overwrites(
                                bid,
                                e,
                                &aliases,
                                &mut field_conflicts,
                                &mut fn_return_conflicts,
                            );
                            let eu = unwrap_parens(ast, e);
                            if let Node::Function(_, _, body) = ast.node(eu) {
                                collect_fn_return_conflicts(
                                    ast,
                                    res,
                                    &aliases,
                                    &FnKey::Binding(bid),
                                    *body,
                                    &mut fn_return_conflicts,
                                );
                            } else if !matches!(ast.node(eu), Node::Nil)
                                && linked_module_load_key(ast, eu).is_none()
                            {
                                invalidate_fn_returns_for_key(
                                    &FnKey::Binding(bid),
                                    &aliases,
                                    &mut fn_return_conflicts,
                                );
                            }
                        } else if !es.is_empty() {
                            invalidate_fn_returns_for_key(
                                &FnKey::Binding(bid),
                                &aliases,
                                &mut fn_return_conflicts,
                            );
                            invalidate_table_fn_returns(bid, &aliases, &mut fn_return_conflicts);
                        }
                        let Some(cur) = aliases.bindings[bid as usize].value() else {
                            continue;
                        };
                        if let Some(&e) = es.get(i) {
                            if matches!(ast.node(unwrap_parens(ast, e)), Node::Nil) {
                                continue;
                            }
                            if eval_rhs_api_for_slot(ast, res, &linked_modules, &aliases, es, i)
                                != Some(cur)
                            {
                                binding_conflicts.push(bid);
                            }
                        }
                    }
                }
                Node::Assign(vs, es) => {
                    for (i, &v) in vs.iter().enumerate() {
                        let vu = unwrap_parens(ast, v);
                        if let Some(&e) = es.get(i) {
                            let eu = unwrap_parens(ast, e);
                            if matches!(ast.node(eu), Node::Nil) {
                                continue;
                            }
                            if let Some(key) = fn_key_of(ast, res, vu) {
                                if let Node::Function(_, _, body) = ast.node(eu) {
                                    collect_fn_return_conflicts(
                                        ast,
                                        res,
                                        &aliases,
                                        &key,
                                        *body,
                                        &mut fn_return_conflicts,
                                    );
                                } else if linked_module_load_key(ast, eu).is_none() {
                                    invalidate_fn_returns_for_key(
                                        &key,
                                        &aliases,
                                        &mut fn_return_conflicts,
                                    );
                                }
                            }
                        } else if !es.is_empty() {
                            if let Some(key) = fn_key_of(ast, res, vu) {
                                invalidate_fn_returns_for_key(
                                    &key,
                                    &aliases,
                                    &mut fn_return_conflicts,
                                );
                            }
                        }
                        match ast.node(vu) {
                            Node::Name(_) => {
                                if let Some(bid) = res.node_bid[vu as usize] {
                                    if let Some(&e) = es.get(i) {
                                        check_table_field_overwrites(
                                            bid,
                                            e,
                                            &aliases,
                                            &mut field_conflicts,
                                            &mut fn_return_conflicts,
                                        );
                                    } else if !es.is_empty() {
                                        for ((b, fkey), slot) in &aliases.fields {
                                            if *b == bid && slot.value().is_some() {
                                                field_conflicts.push((bid, fkey.clone()));
                                            }
                                        }
                                        invalidate_table_fn_returns(
                                            bid,
                                            &aliases,
                                            &mut fn_return_conflicts,
                                        );
                                    }
                                    if let Some(cur) = aliases.bindings[bid as usize].value() {
                                        if eval_rhs_api_for_slot(
                                            ast,
                                            res,
                                            &linked_modules,
                                            &aliases,
                                            es,
                                            i,
                                        ) != Some(cur)
                                        {
                                            binding_conflicts.push(bid);
                                        }
                                    }
                                }
                            }
                            Node::Index(obj, key, _) => {
                                let obju = unwrap_parens(ast, *obj);
                                if let (Node::Name(_), Some(fkey)) =
                                    (ast.node(obju), static_index_key(ast, *key))
                                {
                                    if let Some(bid) = res.node_bid[obju as usize] {
                                        if let Some(cur) = aliases
                                            .fields
                                            .get(&(bid, fkey.clone()))
                                            .and_then(|s| s.value())
                                        {
                                            if eval_rhs_api_for_slot(
                                                ast,
                                                res,
                                                &linked_modules,
                                                &aliases,
                                                es,
                                                i,
                                            ) != Some(cur)
                                            {
                                                field_conflicts.push((bid, fkey));
                                            }
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        let mut changed = false;
        for bid in binding_conflicts {
            if aliases.bindings[bid as usize] != AliasSlot::Conflict {
                aliases.bindings[bid as usize] = AliasSlot::Conflict;
                changed = true;
            }
        }
        for key in field_conflicts {
            if aliases.fields.get(&key) != Some(&AliasSlot::Conflict) {
                aliases.fields.insert(key, AliasSlot::Conflict);
                changed = true;
            }
        }
        for key in fn_return_conflicts {
            if aliases.fn_returns.get(&key) != Some(&AliasSlot::Conflict) {
                aliases.fn_returns.insert(key, AliasSlot::Conflict);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    aliases
}

/// Returns `true` if `callee_fn_id` only invokes its `arg_idx`-th parameter
/// synchronously (never writes it, captures it in a nested function, stores it,
/// returns it, or passes it as an argument to another call).
fn is_sync_non_escaping_callback_param(
    ast: &Ast,
    res: &Resolution,
    callee_fn_id: NodeId,
    arg_idx: usize,
) -> bool {
    let Node::Function(params, _, body) = ast.node(callee_fn_id) else {
        return false;
    };
    if arg_idx >= params.len() {
        return false;
    }
    let Some(&param_bid) = res.node_bids[callee_fn_id as usize].get(arg_idx) else {
        return false;
    };
    if res.binding_write_counts[param_bid as usize] != 0 {
        return false;
    }

    let mut allowed_nodes: HashSet<NodeId> = HashSet::default();
    let mut escaped = false;

    fn collect_allowed(ast: &Ast, id: NodeId, allowed: &mut HashSet<NodeId>) {
        match ast.node(id) {
            Node::Function(..) => {}
            Node::Call(callee, args, None) => {
                let cu = unwrap_parens(ast, *callee);
                if matches!(ast.node(cu), Node::Name(_)) {
                    allowed.insert(cu);
                }
                collect_allowed(ast, *callee, allowed);
                for &a in args {
                    collect_allowed(ast, a, allowed);
                }
            }
            Node::If(arms, else_b) => {
                for arm in arms {
                    let cu = unwrap_parens(ast, arm.cond);
                    if matches!(ast.node(cu), Node::Name(_)) {
                        allowed.insert(cu);
                    }
                    collect_allowed(ast, arm.cond, allowed);
                    collect_allowed(ast, arm.body, allowed);
                }
                if let Some(eb) = else_b {
                    collect_allowed(ast, *eb, allowed);
                }
            }
            Node::Un(op, inner) if op.as_str() == "not" => {
                let iu = unwrap_parens(ast, *inner);
                if matches!(ast.node(iu), Node::Name(_)) {
                    allowed.insert(iu);
                }
                collect_allowed(ast, *inner, allowed);
            }
            Node::Bin(op, lhs, rhs) if matches!(op.as_str(), "==" | "~=") => {
                let lu = unwrap_parens(ast, *lhs);
                let ru = unwrap_parens(ast, *rhs);
                if matches!(ast.node(ru), Node::Nil) && matches!(ast.node(lu), Node::Name(_)) {
                    allowed.insert(lu);
                }
                if matches!(ast.node(lu), Node::Nil) && matches!(ast.node(ru), Node::Name(_)) {
                    allowed.insert(ru);
                }
                collect_allowed(ast, *lhs, allowed);
                collect_allowed(ast, *rhs, allowed);
            }
            _ => {
                for_each_child_key(ast, id, &mut |_k, child| {
                    collect_allowed(ast, child, allowed);
                });
            }
        }
    }

    fn check_uses(
        ast: &Ast,
        res: &Resolution,
        id: NodeId,
        param_bid: BindingId,
        in_nested_fn: bool,
        allowed: &HashSet<NodeId>,
        escaped: &mut bool,
    ) {
        if *escaped {
            return;
        }
        match ast.node(id) {
            Node::Name(_) => {
                if res.node_bid[id as usize] == Some(param_bid)
                    && (in_nested_fn || !allowed.contains(&id))
                {
                    *escaped = true;
                }
            }
            Node::Function(..) => {
                for_each_child_key(ast, id, &mut |_k, child| {
                    check_uses(ast, res, child, param_bid, true, allowed, escaped);
                });
            }
            _ => {
                for_each_child_key(ast, id, &mut |_k, child| {
                    check_uses(ast, res, child, param_bid, in_nested_fn, allowed, escaped);
                });
            }
        }
    }

    collect_allowed(ast, *body, &mut allowed_nodes);
    check_uses(
        ast,
        res,
        *body,
        param_bid,
        false,
        &allowed_nodes,
        &mut escaped,
    );
    !escaped
}

struct PhaseScanCtx<'a> {
    ast: &'a Ast,
    res: &'a Resolution,
    positions: &'a NodePositions,
    module: &'a str,
    severity: Severity,
    graph: &'a PhaseGraph,
    aliases: &'a ApiAliases,
    diagnostics: Vec<Diagnostic>,
}

impl PhaseScanCtx<'_> {
    fn push(&mut self, code: &'static str, id: NodeId, message: impl Into<String>) {
        let range = self
            .positions
            .get(id)
            .map(|(line, col)| Range::point(line, col));
        self.diagnostics
            .push(diagnostic(self.severity, code, message, self.module, range));
    }

    fn check_api_call(&mut self, call_id: NodeId, api: PhaseApi, phase: EffectivePhase) {
        match api {
            PhaseApi::Input if phase != EffectivePhase::Tick => {
                self.push(
                    codes::INPUT_OUTSIDE_ONTICK,
                    call_id,
                    "\"input.*\" can only be called inside onTick().",
                );
            }
            PhaseApi::Output if phase != EffectivePhase::Tick => {
                self.push(
                    codes::OUTPUT_OUTSIDE_ONTICK,
                    call_id,
                    "\"output.*\" can only be called inside onTick().",
                );
            }
            PhaseApi::Screen if phase != EffectivePhase::Draw => {
                self.push(
                    codes::SCREEN_OUTSIDE_ONDRAW,
                    call_id,
                    "\"screen.*\" can only be called inside onDraw().",
                );
            }
            _ => {}
        }
    }
}

fn scan_phase_node(ctx: &mut PhaseScanCtx, id: NodeId, phase: EffectivePhase) {
    match ctx.ast.node(id) {
        Node::Function(_, _, body) => {
            let next_phase = if ctx.graph.controlled_fns.contains(&id) {
                EffectivePhase::from_mask(ctx.graph.fn_masks.get(&id).copied().unwrap_or(0))
            } else {
                phase
            };
            scan_phase_node(ctx, *body, next_phase);
        }
        Node::Call(callee, args, method) => {
            let (callee_id, args, method) = (*callee, args.clone(), *method);
            if let Some(method_sym) = method {
                if let Some(ApiValue::Table(api)) =
                    eval_api_value(ctx.ast, ctx.res, ctx.aliases, callee_id)
                {
                    ctx.check_api_call(id, api, phase);
                } else {
                    let method_name = ctx.ast.strings.get(method_sym).to_string();
                    let callee_u = unwrap_parens(ctx.ast, callee_id);
                    if let Node::Name(_) = ctx.ast.node(callee_u) {
                        if let Some(bid) = ctx.res.node_bid[callee_u as usize] {
                            if let Some(ApiValue::Member(api)) = ctx
                                .aliases
                                .fields
                                .get(&(bid, FieldKey::Str(method_name)))
                                .and_then(|s| s.value())
                            {
                                ctx.check_api_call(id, api, phase);
                            }
                        }
                    } else if let Node::Table(fields) = ctx.ast.node(callee_u) {
                        for field in fields {
                            match field {
                                TableField::Name(sym, val)
                                    if ctx.ast.strings.get(*sym) == method_name =>
                                {
                                    if let Some(ApiValue::Member(api)) =
                                        eval_api_value(ctx.ast, ctx.res, ctx.aliases, *val)
                                    {
                                        ctx.check_api_call(id, api, phase);
                                    }
                                    break;
                                }
                                TableField::KVar(fk, val)
                                    if static_index_key(ctx.ast, *fk)
                                        == Some(FieldKey::Str(method_name.clone())) =>
                                {
                                    if let Some(ApiValue::Member(api)) =
                                        eval_api_value(ctx.ast, ctx.res, ctx.aliases, *val)
                                    {
                                        ctx.check_api_call(id, api, phase);
                                    }
                                    break;
                                }
                                _ => {}
                            }
                        }
                    }
                }
            } else if let Some(ApiValue::Member(api)) =
                eval_api_value(ctx.ast, ctx.res, ctx.aliases, callee_id)
            {
                // `input.getBool()` / `input.getNumber()` with 0 args returns early in Stormworks
                // before checking the onTick phase.
                if !(api == PhaseApi::Input && args.is_empty()) {
                    ctx.check_api_call(id, api, phase);
                }
            }
            scan_phase_node(ctx, callee_id, phase);
            let known_callee_fn = if let Some(method_sym) = method {
                let base_u = unwrap_parens(ctx.ast, callee_id);
                if let Node::Name(_) = ctx.ast.node(base_u) {
                    ctx.res.node_bid[base_u as usize].and_then(|bid| {
                        ctx.graph
                            .bindings
                            .get(&FnKey::Field(
                                bid,
                                ctx.ast.strings.get(method_sym).to_string(),
                            ))
                            .copied()
                    })
                } else {
                    None
                }
            } else {
                fn_key_of(ctx.ast, ctx.res, callee_id)
                    .and_then(|k| ctx.graph.bindings.get(&k).copied())
            };
            for (arg_idx, a) in args.into_iter().enumerate() {
                let au = unwrap_parens(ctx.ast, a);
                if matches!(ctx.ast.node(au), Node::Function(..))
                    && !ctx.graph.controlled_fns.contains(&au)
                {
                    // If the callee is a known function that only invokes this parameter
                    // synchronously without escaping it, preserve the caller's phase.
                    let arg_phase = if known_callee_fn.is_some_and(|fn_id| {
                        let is_method_def = ctx.graph.method_fns.contains(&fn_id);
                        let is_colon_call = method.is_some();
                        let effective_idx = match (is_colon_call, is_method_def) {
                            (false, false) | (true, true) => Some(arg_idx),
                            (false, true) => arg_idx.checked_sub(1),
                            (true, false) => arg_idx.checked_add(1),
                        };
                        effective_idx.is_some_and(|pidx| {
                            is_sync_non_escaping_callback_param(ctx.ast, ctx.res, fn_id, pidx)
                        })
                    }) {
                        phase
                    } else {
                        EffectivePhase::Other
                    };
                    scan_phase_node(ctx, a, arg_phase);
                } else {
                    scan_phase_node(ctx, a, phase);
                }
            }
        }
        _ => {
            let mut children = Vec::new();
            for_each_child_key(ctx.ast, id, &mut |_k, child| children.push(child));
            for child in children {
                scan_phase_node(ctx, child, phase);
            }
        }
    }
}

/// Phase-restriction scan (`input.*`/`output.*` outside `onTick`, `screen.*` outside `onDraw`)
/// on any parsed AST (single file or linked project).
pub fn scan_phase_restrictions(
    key: &str,
    ast: &Ast,
    root: NodeId,
    positions: &NodePositions,
    severity: Severity,
) -> Vec<Diagnostic> {
    let res = resolve(ast, root);
    scan_phase_restrictions_with_resolution(key, ast, root, &res, positions, severity)
}

pub(crate) fn scan_phase_restrictions_with_resolution(
    key: &str,
    ast: &Ast,
    root: NodeId,
    res: &Resolution,
    positions: &NodePositions,
    severity: Severity,
) -> Vec<Diagnostic> {
    let graph = build_phase_graph(ast, res, root);
    let aliases = compute_api_aliases(ast, res, root);
    let mut ctx = PhaseScanCtx {
        ast,
        res,
        positions,
        module: key,
        severity,
        graph: &graph,
        aliases: &aliases,
        diagnostics: Vec::new(),
    };
    scan_phase_node(&mut ctx, root, EffectivePhase::Other);
    ctx.diagnostics
}

fn on_tick_scope_diagnostics(
    key: &str,
    analysis: &ModuleAnalysis,
    severity: Severity,
) -> Vec<Diagnostic> {
    scan_phase_restrictions(
        key,
        &analysis.ast,
        analysis.root,
        &analysis.positions,
        severity,
    )
}

/// モジュール `key` に Stormworks 固有制限の検出をすべて実行する。
/// `written_globals` は `lint::collect_written_global_names` によるプロジェクト全体の
/// グローバル書き込み集合（自前定義された名前を `sw-unavailable-global` の対象外にするため）。
pub fn scan_module(
    key: &str,
    analysis: &ModuleAnalysis,
    written_globals: &StdHashSet<String>,
    severity: Severity,
) -> Vec<Diagnostic> {
    let mut out = unavailable_global_diagnostics(key, analysis, written_globals, severity);
    out.extend(on_tick_scope_diagnostics(key, analysis, severity));
    out
}

/// Profile-aware restrictions used by both editing diagnostics and project builds.
pub fn scan_module_in_environment(
    key: &str,
    analysis: &ModuleAnalysis,
    written_globals: &StdHashSet<String>,
    severity: Severity,
    environment: storm_lua_spec::environment::EnvironmentProfile,
    host_bindings: &[String],
) -> Vec<Diagnostic> {
    let mut out = crate::environment_checks::diagnostics(
        &analysis.ast,
        analysis.root,
        Some(&analysis.positions),
        environment,
        host_bindings,
        written_globals,
        severity,
        Some(key),
    );
    out.extend(on_tick_scope_diagnostics(key, analysis, severity));
    out
}

pub(crate) fn scan_module_in_environment_with_resolution(
    key: &str,
    analysis: &ModuleAnalysis,
    resolution: &Resolution,
    written_globals: &StdHashSet<String>,
    severity: Severity,
    environment: storm_lua_spec::environment::EnvironmentProfile,
    host_bindings: &[String],
) -> Vec<Diagnostic> {
    let mut out = crate::environment_checks::diagnostics_with_resolution(
        &analysis.ast,
        analysis.root,
        resolution,
        Some(&analysis.positions),
        environment,
        host_bindings,
        written_globals,
        severity,
        Some(key),
    );
    out.extend(scan_phase_restrictions_with_resolution(
        key,
        &analysis.ast,
        analysis.root,
        resolution,
        &analysis.positions,
        severity,
    ));
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::require_scan::scan_requires;
    use std::collections::HashSet;
    use storm_lua_syntax::parser::parse_source_with_positions;

    fn analysis(source: &str) -> ModuleAnalysis {
        let (ast, root, positions) = parse_source_with_positions(source).expect("parse ok");
        let (requires, require_diagnostics) = scan_requires(&ast, root, &positions, "m");
        assert!(
            require_diagnostics.is_empty(),
            "unexpected require diagnostics: {:?}",
            require_diagnostics
                .iter()
                .map(|d| d.code)
                .collect::<Vec<_>>()
        );
        ModuleAnalysis {
            ast,
            root,
            positions,
            requires,
            ambient_usages: Vec::new(),
        }
    }

    fn codes_of(diagnostics: &[Diagnostic]) -> Vec<&'static str> {
        diagnostics.iter().map(|d| d.code).collect()
    }

    fn scan_warning(source: &str) -> Vec<Diagnostic> {
        let a = analysis(source);
        scan_module("m", &a, &StdHashSet::new(), Severity::Warning)
    }

    // --- sw-unavailable-global ---

    #[test]
    fn flags_pcall_reference_as_warning() {
        let diagnostics = scan_warning("function onTick()\n  pcall(function() end)\nend\n");
        assert_eq!(codes_of(&diagnostics), vec![codes::SW_UNAVAILABLE_GLOBAL]);
        assert_eq!(diagnostics[0].severity, Severity::Warning);
    }

    #[test]
    fn typo_global_is_not_flagged_by_sw_restrict() {
        let diagnostics = scan_warning("function onTick()\n  local x = pcaal\n  return x\nend\n");
        assert!(diagnostics.is_empty(), "{:?}", codes_of(&diagnostics));
    }

    #[test]
    fn self_defined_global_of_same_name_is_not_flagged() {
        let a = analysis("print = function(x) end\nprint(1)\n");
        let written: HashSet<String> = ["print".to_string()].into_iter().collect();
        let diagnostics = scan_module("m", &a, &written, Severity::Warning);
        assert!(diagnostics.is_empty(), "{:?}", codes_of(&diagnostics));
    }

    #[test]
    fn each_read_occurrence_is_reported() {
        let diagnostics = scan_warning(
            "function onTick()\n  local a = pcall\n  local b = pcall\n  return a, b\nend\n",
        );
        assert_eq!(
            codes_of(&diagnostics),
            vec![codes::SW_UNAVAILABLE_GLOBAL, codes::SW_UNAVAILABLE_GLOBAL]
        );
    }

    // --- input/output outside onTick ---

    #[test]
    fn flags_input_reference_at_top_level() {
        let diagnostics = scan_warning("local x = input.getNumber(1)\nreturn x\n");
        assert_eq!(codes_of(&diagnostics), vec![codes::INPUT_OUTSIDE_ONTICK]);
    }

    #[test]
    fn flags_output_reference_in_on_draw() {
        let diagnostics = scan_warning("function onDraw()\n  output.setNumber(1, 2)\nend\n");
        assert_eq!(codes_of(&diagnostics), vec![codes::OUTPUT_OUTSIDE_ONTICK]);
    }

    #[test]
    fn does_not_flag_input_inside_on_tick_funcstat_form() {
        let diagnostics =
            scan_warning("function onTick()\n  local x = input.getNumber(1)\n  return x\nend\n");
        assert!(diagnostics.is_empty(), "{:?}", codes_of(&diagnostics));
    }

    #[test]
    fn does_not_flag_output_inside_on_tick_assign_form() {
        let diagnostics = scan_warning("onTick = function()\n  output.setNumber(1, 2)\nend\n");
        assert!(diagnostics.is_empty(), "{:?}", codes_of(&diagnostics));
    }

    #[test]
    fn does_not_flag_reference_inside_nested_function_within_on_tick() {
        let diagnostics = scan_warning(
            "function onTick()\n  local function helper()\n    return input.getNumber(1)\n  end\n  helper()\nend\n",
        );
        assert!(diagnostics.is_empty(), "{:?}", codes_of(&diagnostics));
    }

    #[test]
    fn does_not_flag_reference_inside_function_reachable_from_on_tick() {
        let diagnostics = scan_warning(
            "function helper()\n  return input.getNumber(1)\nend\nfunction onTick()\n  helper()\nend\n",
        );
        assert!(diagnostics.is_empty(), "{:?}", codes_of(&diagnostics));
    }

    #[test]
    fn does_not_flag_reference_reachable_via_two_hop_call() {
        let diagnostics = scan_warning(
            "function inner()\n  return input.getNumber(1)\nend\nfunction outer()\n  return inner()\nend\nfunction onTick()\n  outer()\nend\n",
        );
        assert!(diagnostics.is_empty(), "{:?}", codes_of(&diagnostics));
    }

    #[test]
    fn does_not_flag_reference_reachable_via_local_function_and_local_form() {
        let diagnostics = scan_warning(
            "local function helper()\n  return input.getNumber(1)\nend\nonTick = function()\n  helper()\nend\n",
        );
        assert!(diagnostics.is_empty(), "{:?}", codes_of(&diagnostics));
    }

    #[test]
    fn does_not_flag_reference_reachable_via_table_field_call() {
        let diagnostics = scan_warning(
            "M = {}\nfunction M.helper()\n  return input.getNumber(1)\nend\nfunction onTick()\n  M.helper()\nend\n",
        );
        assert!(diagnostics.is_empty(), "{:?}", codes_of(&diagnostics));
    }

    #[test]
    fn flags_reference_inside_function_never_called_from_on_tick() {
        let diagnostics = scan_warning(
            "function helper()\n  return input.getNumber(1)\nend\nfunction onTick()\nend\n",
        );
        assert_eq!(codes_of(&diagnostics), vec![codes::INPUT_OUTSIDE_ONTICK]);
    }

    #[test]
    fn flags_reference_when_function_value_is_passed_around_instead_of_called_by_name() {
        let diagnostics = scan_warning(
            "function helper()\n  return input.getNumber(1)\nend\nfunction onTick()\n  local f = helper\n  f()\nend\n",
        );
        assert_eq!(codes_of(&diagnostics), vec![codes::INPUT_OUTSIDE_ONTICK]);
    }

    #[test]
    fn severity_error_is_honored_for_compile_project_call_site() {
        let a = analysis("local x = input.getNumber(1)\nreturn x\n");
        let diagnostics = scan_module("m", &a, &StdHashSet::new(), Severity::Error);
        assert_eq!(diagnostics[0].severity, Severity::Error);
    }
}
