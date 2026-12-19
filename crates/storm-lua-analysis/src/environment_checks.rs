//! Shared environment diagnostics. Reflection is valid Lua, not permission to change its meaning.
use crate::{
    diagnostic::{codes, Diagnostic, Range, Severity},
    fxhash::FxHashSet,
    resolver::{resolve, BindingKind},
};
use std::collections::HashSet;
use storm_lua_spec::environment::EnvironmentProfile;
use storm_lua_syntax::{
    ast::{Ast, Node, NodeId},
    ast_utils::walk,
    parser::NodePositions,
};

fn node_references_or_binds_env(ast: &Ast, node: &Node) -> bool {
    match node {
        Node::Name(sym) => ast.strings.get(*sym) == "_ENV",
        Node::Local(names, _) => names.iter().any(|s| ast.strings.get(*s) == "_ENV"),
        Node::Localfunc(name, _) => ast.strings.get(*name) == "_ENV",
        Node::Function(params, _, _) => params.iter().any(|s| ast.strings.get(*s) == "_ENV"),
        Node::Fornum(name, ..) => ast.strings.get(*name) == "_ENV",
        Node::Forin(names, ..) => names.iter().any(|s| ast.strings.get(*s) == "_ENV"),
        _ => false,
    }
}

fn ast_references_or_binds_env(ast: &Ast) -> bool {
    ast.strings.contains("_ENV")
        && ast
            .nodes
            .iter()
            .any(|node| node_references_or_binds_env(ast, node))
}

fn unwrap_parens(ast: &Ast, mut id: NodeId) -> NodeId {
    while let Node::Paren(inner) = ast.node(id) {
        id = *inner;
    }
    id
}

/// Collects AST node IDs that are evaluated under a lexically rebound `_ENV`
/// (excluding an unmutated `local _ENV = _ENV` identity copy, which preserves
/// the enclosing environment).
fn collect_env_rebound_nodes(
    ast: &Ast,
    resolution: &crate::resolver::Resolution,
    root: NodeId,
) -> Option<Vec<bool>> {
    if !ast.strings.contains("_ENV") {
        return None;
    }
    let mut rebound = vec![false; ast.nodes.len()];

    fn visit_node(
        ast: &Ast,
        res: &crate::resolver::Resolution,
        id: NodeId,
        env_rebound: bool,
        rebound: &mut [bool],
    ) -> bool {
        if env_rebound {
            rebound[id as usize] = true;
        }
        match ast.node(id) {
            Node::Block(stmts) => {
                let mut cur_rebound = env_rebound;
                for &stmt in stmts {
                    if cur_rebound {
                        rebound[stmt as usize] = true;
                    }
                    match ast.node(stmt) {
                        Node::Local(names, exprs) => {
                            for &e in exprs {
                                visit_node(ast, res, e, cur_rebound, rebound);
                            }
                            for (idx, &sym) in names.iter().enumerate() {
                                if ast.strings.get(sym) == "_ENV" {
                                    let bid = res.node_bids[stmt as usize].get(idx).copied();
                                    let is_identity_copy = exprs.get(idx).is_some_and(|&e| {
                                        matches!(ast.node(unwrap_parens(ast, e)), Node::Name(s) if ast.strings.get(*s) == "_ENV")
                                    }) && bid.is_some_and(|b| res.binding_write_counts[b as usize] == 0);
                                    if !is_identity_copy {
                                        cur_rebound = true;
                                    }
                                }
                            }
                        }
                        Node::Localfunc(name, func) => {
                            if ast.strings.get(*name) == "_ENV" {
                                cur_rebound = true;
                            }
                            visit_node(ast, res, *func, cur_rebound, rebound);
                        }
                        Node::Assign(vs, es) => {
                            for &v in vs {
                                visit_node(ast, res, v, cur_rebound, rebound);
                            }
                            for &e in es {
                                visit_node(ast, res, e, cur_rebound, rebound);
                            }
                            for &v in vs {
                                if matches!(ast.node(unwrap_parens(ast, v)), Node::Name(s) if ast.strings.get(*s) == "_ENV")
                                {
                                    cur_rebound = true;
                                }
                            }
                        }
                        _ => {
                            visit_node(ast, res, stmt, cur_rebound, rebound);
                        }
                    }
                }
                cur_rebound
            }
            Node::Repeat(body, cond) => {
                // Lua 5.3 lexical scoping: locals declared in `repeat` body
                // remain in scope inside the `until` condition.
                let cond_rebound = visit_node(ast, res, *body, env_rebound, rebound);
                visit_node(ast, res, *cond, cond_rebound, rebound);
                env_rebound
            }
            Node::Function(params, _, body) => {
                let fn_rebound =
                    env_rebound || params.iter().any(|s| ast.strings.get(*s) == "_ENV");
                visit_node(ast, res, *body, fn_rebound, rebound);
                env_rebound
            }
            Node::Fornum(name, start, end, step, body) => {
                visit_node(ast, res, *start, env_rebound, rebound);
                visit_node(ast, res, *end, env_rebound, rebound);
                if let Some(st) = step {
                    visit_node(ast, res, *st, env_rebound, rebound);
                }
                let body_rebound = env_rebound || ast.strings.get(*name) == "_ENV";
                visit_node(ast, res, *body, body_rebound, rebound);
                env_rebound
            }
            Node::Forin(names, exprs, body) => {
                for &e in exprs {
                    visit_node(ast, res, e, env_rebound, rebound);
                }
                let body_rebound =
                    env_rebound || names.iter().any(|s| ast.strings.get(*s) == "_ENV");
                visit_node(ast, res, *body, body_rebound, rebound);
                env_rebound
            }
            _ => {
                storm_lua_syntax::ast_utils::for_each_child(ast, id, &mut |child| {
                    visit_node(ast, res, child, env_rebound, rebound);
                });
                env_rebound
            }
        }
    }

    // If the top-level global `_ENV` itself is mutated (`_ENV = ...` targeting
    // BindingKind::Global), any function may observe the mutated global table.
    let global_env_mutated = resolution.globals.iter().any(|(sym, bid)| {
        ast.strings.get(*sym) == "_ENV"
            && resolution
                .binding_write_counts
                .get(*bid as usize)
                .copied()
                .unwrap_or(0)
                > 0
    });
    visit_node(ast, resolution, root, global_env_mutated, &mut rebound);
    Some(rebound)
}

/// Why only exact-token compaction is valid for this input/environment.
pub fn lexical_reason(
    ast: &Ast,
    environment: EnvironmentProfile,
    host_bindings: &[String],
) -> Option<&'static str> {
    if ast_references_or_binds_env(ast) {
        Some("explicit _ENV access or rebinding observes global names and values")
    } else if !host_bindings.is_empty() {
        Some("host bindings can replace builtin behavior")
    } else if environment == EnvironmentProfile::Extended {
        Some("extended Lua error handling and host semantics require token-preserving compilation")
    } else {
        None
    }
}

/// Diagnose missing builtin dependencies, preserving local shadowing and explicit nil/type probes.
#[allow(clippy::too_many_arguments)]
pub fn diagnostics(
    ast: &Ast,
    root: NodeId,
    positions: Option<&NodePositions>,
    environment: EnvironmentProfile,
    host_bindings: &[String],
    written_globals: &HashSet<String>,
    severity: Severity,
    module: Option<&str>,
) -> Vec<Diagnostic> {
    diagnostics_for(
        ast,
        root,
        positions,
        environment,
        host_bindings,
        written_globals,
        severity,
        module,
        EnvironmentProfile::is_vehicle_unavailable,
    )
}

/// Addon base-function diagnostics, with the same shadowing and probe rules.
pub fn addon_diagnostics(
    ast: &Ast,
    root: NodeId,
    positions: Option<&NodePositions>,
    environment: EnvironmentProfile,
) -> Vec<Diagnostic> {
    diagnostics_for(
        ast,
        root,
        positions,
        environment,
        &[],
        &HashSet::new(),
        Severity::Error,
        None,
        EnvironmentProfile::is_addon_unavailable,
    )
}

/// Component Mod base-function diagnostics, with the same shadowing and probe rules.
pub fn component_diagnostics(
    ast: &Ast,
    root: NodeId,
    positions: Option<&NodePositions>,
    environment: EnvironmentProfile,
) -> Vec<Diagnostic> {
    diagnostics_for(
        ast,
        root,
        positions,
        environment,
        &[],
        &HashSet::new(),
        Severity::Error,
        None,
        EnvironmentProfile::is_component_unavailable,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn diagnostics_with_resolution(
    ast: &Ast,
    root: NodeId,
    resolution: &crate::resolver::Resolution,
    positions: Option<&NodePositions>,
    environment: EnvironmentProfile,
    host_bindings: &[String],
    written_globals: &HashSet<String>,
    severity: Severity,
    module: Option<&str>,
) -> Vec<Diagnostic> {
    diagnostics_for_with_resolution(
        ast,
        root,
        resolution,
        positions,
        environment,
        host_bindings,
        written_globals,
        severity,
        module,
        EnvironmentProfile::is_vehicle_unavailable,
    )
}

#[allow(clippy::too_many_arguments)]
fn diagnostics_for(
    ast: &Ast,
    root: NodeId,
    positions: Option<&NodePositions>,
    environment: EnvironmentProfile,
    host_bindings: &[String],
    written_globals: &HashSet<String>,
    severity: Severity,
    module: Option<&str>,
    unavailable: fn(EnvironmentProfile, &str) -> bool,
) -> Vec<Diagnostic> {
    let resolution = resolve(ast, root);
    diagnostics_for_with_resolution(
        ast,
        root,
        &resolution,
        positions,
        environment,
        host_bindings,
        written_globals,
        severity,
        module,
        unavailable,
    )
}

#[allow(clippy::too_many_arguments)]
fn diagnostics_for_with_resolution(
    ast: &Ast,
    root: NodeId,
    resolution: &crate::resolver::Resolution,
    positions: Option<&NodePositions>,
    environment: EnvironmentProfile,
    host_bindings: &[String],
    written_globals: &HashSet<String>,
    severity: Severity,
    module: Option<&str>,
    unavailable: fn(EnvironmentProfile, &str) -> bool,
) -> Vec<Diagnostic> {
    let env_rebound_nodes = collect_env_rebound_nodes(ast, resolution, root);
    let has_env = env_rebound_nodes.is_some();
    let is_env_rebound = |id: NodeId| -> bool {
        env_rebound_nodes
            .as_ref()
            .is_some_and(|nodes| nodes[id as usize])
    };
    let unwrap = |mut id: NodeId| {
        while let Node::Paren(inner) = ast.node(id) {
            id = *inner;
        }
        id
    };
    let external_roots: FxHashSet<&str> = host_bindings
        .iter()
        .filter_map(|p| p.split('.').next())
        .collect();
    let local_written_globals: FxHashSet<&str> = resolution
        .globals
        .iter()
        .filter(|&&(_, bid)| resolution.binding_write_counts[bid as usize] != 0)
        .map(|&(sym, _)| ast.strings.get(sym))
        .collect();
    let is_unrebound_env = |expr_id: NodeId| -> bool {
        if !has_env {
            return false;
        }
        let u = unwrap(expr_id);
        matches!(ast.node(u), Node::Name(sym) if ast.strings.get(*sym) == "_ENV")
            && !is_env_rebound(expr_id)
            && !is_env_rebound(u)
    };
    let debug_suppressed = (!has_env && !ast.strings.contains("debug"))
        || written_globals.contains("debug")
        || external_roots.contains("debug")
        || local_written_globals.contains("debug");

    // Pre-order walk visits every parent (`Bin`, `Call`, `Assign`, `Funcstat`)
    // strictly before its descendants, so `is_probe` and `is_write_index` are
    // populated before any child `Name` or `Index` is checked. Bucket outputs
    // by original pass to preserve exact diagnostic ordering.
    let mut is_probe = vec![false; ast.nodes.len()];
    let mut is_write_index = vec![false; ast.nodes.len()];
    let mut result: Vec<(NodeId, Diagnostic)> = Vec::new();
    let mut env_diags: Vec<(NodeId, Diagnostic)> = Vec::new();
    let mut debug_diags: Vec<(NodeId, Diagnostic)> = Vec::new();

    walk(ast, root, &mut |id| match ast.node(id) {
        Node::Bin(op, a, b) if op == "==" || op == "~=" => {
            if matches!(ast.node(unwrap(*a)), Node::Nil) {
                is_probe[unwrap(*b) as usize] = true;
            }
            if matches!(ast.node(unwrap(*b)), Node::Nil) {
                is_probe[unwrap(*a) as usize] = true;
            }
        }
        Node::Call(f, args, None) if args.len() == 1 => {
            let fu = unwrap(*f);
            if matches!(ast.node(fu), Node::Name(n) if ast.strings.get(*n) == "type") {
                let bid = resolution.node_bid[fu as usize];
                if bid.is_some_and(|b| {
                    resolution.binding(b).kind == BindingKind::Global
                        && resolution.binding_write_counts[b as usize] == 0
                }) {
                    is_probe[unwrap(args[0]) as usize] = true;
                }
            }
        }
        Node::Assign(vs, _) => {
            for &v in vs {
                let vu = unwrap(v);
                if matches!(ast.node(vu), Node::Index(..)) {
                    is_write_index[vu as usize] = true;
                }
            }
        }
        Node::Funcstat(target, _) => {
            let tu = unwrap(*target);
            if matches!(ast.node(tu), Node::Index(..)) {
                is_write_index[tu as usize] = true;
            }
        }
        Node::Name(_) => {
            let Some(bid) = resolution.node_bid.get(id as usize).copied().flatten() else {
                return;
            };
            let binding = resolution.binding(bid);
            if binding.kind != BindingKind::Global || resolution.node_write[id as usize] {
                return;
            }
            let name = ast.strings.get(binding.name);
            if written_globals.contains(name)
                || resolution.binding_write_counts[bid as usize] != 0
                || external_roots.contains(name)
                || is_env_rebound(id)
            {
                return;
            }
            if unavailable(environment, name) {
                result.push((id, Diagnostic {
                    code: codes::SW_UNAVAILABLE_GLOBAL,
                    severity,
                    message: format!("{name} is absent from the {} environment; use an explicit extended environment or define your own binding.", environment.as_str()),
                    module: module.map(str::to_owned),
                    range: positions.and_then(|p| p.get(id)).map(|(line, col)| Range::point(line, col)),
                }));
            }
        }
        Node::Index(object, key, _) => {
            if is_env_rebound(id) {
                return;
            }
            // `_ENV.<unavailable>` / `_ENV["<unavailable>"]` when `_ENV` is not rebound/shadowed.
            if has_env && is_unrebound_env(*object) {
                if let Node::Str(raw_key) = ast.node(unwrap(*key)) {
                    if let Some(name) = storm_lua_syntax::numeric::decode_lua_string(raw_key) {
                        if !written_globals.contains(&name)
                            && !local_written_globals.contains(name.as_str())
                            && !external_roots.contains(name.as_str())
                            && unavailable(environment, &name)
                        {
                            env_diags.push((id, Diagnostic {
                                code: codes::SW_UNAVAILABLE_GLOBAL,
                                severity,
                                message: format!("{name} is absent from the {} environment; use an explicit extended environment or define your own binding.", environment.as_str()),
                                module: module.map(str::to_owned),
                                range: positions.and_then(|p| p.get(id)).map(|(line, col)| Range::point(line, col)),
                            }));
                        }
                    }
                }
            }
            // debug is a real logging-only table, not the Lua standard debug library.
            if !debug_suppressed {
                let key_u = unwrap(*key);
                if let Node::Str(raw_key) = ast.node(key_u) {
                    let obj = unwrap(*object);
                    let is_global_debug = match ast.node(obj) {
                        Node::Name(name) if ast.strings.get(*name) == "debug" => {
                            resolution.node_bid[obj as usize].is_some_and(|bid| {
                                resolution.binding(bid).kind == BindingKind::Global
                                    && resolution.binding_write_counts[bid as usize] == 0
                            })
                        }
                        Node::Index(env_obj, env_key, _) if is_unrebound_env(*env_obj) => {
                            matches!(ast.node(unwrap(*env_key)), Node::Str(raw) if storm_lua_syntax::numeric::decode_lua_string(raw).as_deref() == Some("debug"))
                        }
                        _ => false,
                    };
                    if is_global_debug {
                        let field = storm_lua_syntax::numeric::decode_lua_string(raw_key)
                            .unwrap_or_else(|| format!("[non-UTF-8 key: {raw_key}]"));
                        if field != "log" {
                            debug_diags.push((id, Diagnostic {
                                code: codes::SW_UNAVAILABLE_GLOBAL,
                                severity,
                                message: format!("debug.{field} is absent; scripts can use debug.log only. Host debugging uses the SDK debugger API."),
                                module: module.map(str::to_owned),
                                range: positions.and_then(|p| p.get(id)).map(|(line, col)| Range::point(line, col)),
                            }));
                        }
                    }
                }
            }
        }
        _ => {}
    });
    let mut out = Vec::with_capacity(result.len() + env_diags.len() + debug_diags.len());
    for (id, diag) in result {
        if !is_probe[id as usize] {
            out.push(diag);
        }
    }
    for (id, diag) in env_diags {
        if !is_probe[id as usize] && !is_write_index[id as usize] {
            out.push(diag);
        }
    }
    for (id, diag) in debug_diags {
        if !is_probe[id as usize] {
            out.push(diag);
        }
    }
    out
}

/// Check the optimization entry before any property folding, renaming or early target return.
pub fn validate(
    ast: &Ast,
    root: NodeId,
    environment: EnvironmentProfile,
    host_bindings: &[String],
) -> Result<(), String> {
    let issues = diagnostics(
        ast,
        root,
        None,
        environment,
        host_bindings,
        &HashSet::new(),
        Severity::Error,
        None,
    );
    if let Some(issue) = issues.first() {
        return Err(format!("{}: {}", issue.code, issue.message));
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use storm_lua_syntax::parser::parse_source_with_positions;

    #[test]
    fn component_diagnostics_flag_absent_base_functions() {
        // select は Component 環境にも存在しない（base subset は3系統共通、E13）。
        let (ast, root, positions) =
            parse_source_with_positions("local f = select\n").expect("parse ok");
        let diagnostics =
            component_diagnostics(&ast, root, Some(&positions), EnvironmentProfile::Game);
        assert_eq!(diagnostics.len(), 1);
        assert!(diagnostics[0].message.contains("select"));
        // 存在する base 関数は診断されない。
        let (ast, root, positions) =
            parse_source_with_positions("local f = pairs\nlocal g = string.dump\n")
                .expect("parse ok");
        let diagnostics =
            component_diagnostics(&ast, root, Some(&positions), EnvironmentProfile::Game);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
    }
}
