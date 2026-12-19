//! Color unpack helper specialization (`passes/misc.ts`).

use std::collections::{HashMap, HashSet};

use crate::analysis_cache::{AnalysisCache, CachedPassOutcome};
use crate::pass::PassResult;
use storm_lua_analysis::effects::{mutated_builtin_roots, EffectAnalyzer};
use storm_lua_analysis::resolver::{resolve, BindingId, BindingKind, Resolution};
use storm_lua_syntax::ast::{Ast, Node, NodeId, TableField};
use storm_lua_syntax::size::measure_size;

#[derive(Clone)]
struct FunctionInfo {
    bid: BindingId,
    function: NodeId,
    declaration: NodeId,
    param_bids: Vec<BindingId>,
}

fn bid_of(res: &Resolution, id: NodeId) -> Option<BindingId> {
    res.node_bid.get(id as usize).copied().flatten()
}

fn clone_ast(source: &Ast) -> Ast {
    let mut ast = storm_lua_syntax::ast_utils::inherit_ast(source);
    ast.nodes = source.nodes.clone();
    ast
}

/// True only when `node` provably evaluates to a single non-nil scalar value
/// without throwing or running side effects. `nil` elements are excluded because
/// in Lua 5.3 + v0.5.0 (`E3`), `table.unpack({255, 0, 0, nil})` passes 3 args
/// (`alpha = 255`), whereas `screen.setColor(255, 0, 0, nil)` passes 4 args with
/// explicit `nil` (`alpha = 0`), and holes like `{255, nil, nil}` change `#t`.
fn non_nil_scalar_element(ast: &Ast, node: NodeId) -> bool {
    match ast.node(node) {
        Node::Num(_) | Node::Str(_) | Node::Bool(_) => true,
        Node::Paren(inner) => non_nil_scalar_element(ast, *inner),
        Node::Un(op, inner) if op == "-" => {
            let mut cur = *inner;
            while let Node::Paren(next) = ast.node(cur) {
                cur = *next;
            }
            matches!(ast.node(cur), Node::Num(_))
        }
        Node::Un(op, inner) if op == "not" => non_nil_scalar_element(ast, *inner),
        _ => false,
    }
}

fn valid_color_array_fields(ast: &Ast, fields: &[TableField]) -> bool {
    fields.iter().all(|field| match field {
        TableField::Arr(value) => non_nil_scalar_element(ast, *value),
        _ => false,
    })
}

fn functions(ast: &Ast, res: &Resolution) -> Vec<FunctionInfo> {
    res.bindings
        .iter()
        .enumerate()
        .skip(1)
        .filter_map(|(bid, binding)| {
            Some(FunctionInfo {
                bid: bid as BindingId,
                function: binding.function_node?,
                declaration: binding.decl_node?,
                param_bids: res
                    .node_bids
                    .get(binding.function_node? as usize)
                    .cloned()
                    .unwrap_or_default(),
            })
        })
        .filter(|info| matches!(ast.node(info.function), Node::Function(..)))
        .collect()
}

fn remove_definition(ast: &mut Ast, declaration: NodeId) {
    ast.nodes
        .retain_block_statements(|id| id != declaration, "color-unpack-declaration-removal");
}

fn specialize_color_unpack_with_analysis(
    source: &Ast,
    res: &Resolution,
    analyzer: &EffectAnalyzer<'_>,
    root: NodeId,
) -> CachedPassOutcome {
    let infos = functions(source, res);

    let mut table_bindings = HashMap::<BindingId, NodeId>::new();
    let mut nodes = Vec::new();
    storm_lua_analysis::effects::walk(source, root, &mut nodes);
    for node in &nodes {
        if let Node::Local(names, expressions) = source.node(*node) {
            if names.len() != expressions.len() {
                continue;
            }
            let bids = res
                .node_bids
                .get(*node as usize)
                .cloned()
                .unwrap_or_default();
            for (index, bid) in bids.into_iter().enumerate() {
                let Some(expression) = expressions.get(index).copied() else {
                    continue;
                };
                let Node::Table(fields) = source.node(expression) else {
                    continue;
                };
                if valid_color_array_fields(source, fields) {
                    table_bindings.insert(bid, expression);
                }
            }
        }
    }

    let mut helpers = HashMap::<BindingId, FunctionInfo>::new();
    for info in &infos {
        let Node::Function(parameters, variadic, body) = source.node(info.function) else {
            continue;
        };
        if parameters.len() != 1 || *variadic || info.param_bids.len() != 1 {
            continue;
        }
        let Node::Block(statements) = source.node(*body) else {
            continue;
        };
        if statements.len() != 1 {
            continue;
        }
        let Node::Callstat(call) = source.node(statements[0]) else {
            continue;
        };
        let Node::Call(function, arguments, _) = source.node(*call) else {
            continue;
        };
        if analyzer.resolve_builtin_reference(*function).as_deref() != Some("screen.setColor")
            || arguments.len() != 1
        {
            continue;
        }
        let Node::Call(unpack_fn, unpack_args, _) = source.node(arguments[0]) else {
            continue;
        };
        if analyzer.resolve_builtin_reference(*unpack_fn).as_deref() != Some("table.unpack")
            || unpack_args.len() != 1
            || !matches!(source.node(unpack_args[0]), Node::Name(_))
            || res.node_bid.get(unpack_args[0] as usize).copied().flatten()
                != Some(info.param_bids[0])
        {
            continue;
        }
        helpers.insert(info.bid, info.clone());
    }

    // A color table binding is safe to constant-unpack only if it is never
    // reassigned, never indexed-written, and never escapes (via local/assign
    // aliasing, table.insert/table.remove/arbitrary calls, table literals,
    // returns, etc.). Only direct read-only positions preserve immutability.
    let mut written_index_nodes = HashSet::<NodeId>::new();
    for node in &nodes {
        match source.node(*node) {
            Node::Assign(targets, _) => {
                for target in targets {
                    if matches!(source.node(*target), Node::Index(..)) {
                        written_index_nodes.insert(*target);
                    }
                }
            }
            Node::Funcstat(target, _) => {
                if matches!(source.node(*target), Node::Index(..)) {
                    written_index_nodes.insert(*target);
                }
            }
            _ => {}
        }
    }
    let mut safe_name_nodes = HashSet::<NodeId>::new();
    for node in &nodes {
        match source.node(*node) {
            Node::Call(function, arguments, None) => {
                if arguments.len() == 1 && matches!(source.node(arguments[0]), Node::Name(_)) {
                    let is_helper = matches!(source.node(*function), Node::Name(_))
                        && bid_of(res, *function).is_some_and(|bid| helpers.contains_key(&bid));
                    if is_helper {
                        safe_name_nodes.insert(arguments[0]);
                    }
                }
                if !arguments.is_empty()
                    && matches!(source.node(arguments[0]), Node::Name(_))
                    && analyzer.resolve_builtin_reference(*function).as_deref()
                        == Some("table.unpack")
                {
                    safe_name_nodes.insert(arguments[0]);
                }
            }
            Node::Index(object, _, _)
                if !written_index_nodes.contains(node)
                    && matches!(source.node(*object), Node::Name(_)) =>
            {
                safe_name_nodes.insert(*object);
            }
            Node::Un(op, operand)
                if op == "#" && matches!(source.node(*operand), Node::Name(_)) =>
            {
                safe_name_nodes.insert(*operand);
            }
            _ => {}
        }
    }
    let mut mutable_tables = HashSet::<BindingId>::new();
    for node in &nodes {
        if !matches!(source.node(*node), Node::Name(_)) {
            continue;
        }
        let Some(bid) = bid_of(res, *node) else {
            continue;
        };
        if !table_bindings.contains_key(&bid) {
            continue;
        }
        if res.node_write.get(*node as usize).copied().unwrap_or(false)
            || !safe_name_nodes.contains(node)
        {
            mutable_tables.insert(bid);
        }
    }
    table_bindings.retain(|bid, _| !mutable_tables.contains(bid));
    if helpers.is_empty() {
        return CachedPassOutcome::unchanged();
    }

    let mut calls = HashMap::<BindingId, usize>::new();
    let mut direct_names = HashSet::<NodeId>::new();
    let mut definition_names = HashSet::<NodeId>::new();
    for node in &nodes {
        match source.node(*node) {
            Node::Call(function, _, _) if matches!(source.node(*function), Node::Name(_)) => {
                if let Some(bid) = res.node_bid.get(*function as usize).copied().flatten() {
                    if helpers.contains_key(&bid) {
                        *calls.entry(bid).or_default() += 1;
                        direct_names.insert(*function);
                    }
                }
            }
            Node::Funcstat(target, _) if matches!(source.node(*target), Node::Name(_)) => {
                if let Some(bid) = res.node_bid.get(*target as usize).copied().flatten() {
                    if helpers.contains_key(&bid) {
                        definition_names.insert(*target);
                    }
                }
            }
            _ => {}
        }
    }
    let mut non_call_refs = HashSet::<BindingId>::new();
    for node in &nodes {
        if !matches!(source.node(*node), Node::Name(_))
            || direct_names.contains(node)
            || definition_names.contains(node)
        {
            continue;
        }
        if let Some(bid) = res.node_bid.get(*node as usize).copied().flatten() {
            if helpers.contains_key(&bid) {
                non_call_refs.insert(bid);
            }
        }
    }

    if helpers.is_empty() {
        return CachedPassOutcome::unchanged();
    }
    // Probe which call sites resolve a synthesized `screen` identifier to the
    // unmutated global `screen` binding (rejecting sites shadowed by `local screen`).
    let mut probe = clone_ast(source);
    let probe_screen_sym = probe.strings.intern("screen");
    let mut site_probes = Vec::<(NodeId, NodeId)>::new();
    for node in &nodes {
        let Node::Callstat(call) = source.node(*node) else {
            continue;
        };
        let Node::Call(function, arguments, _) = source.node(*call) else {
            continue;
        };
        if arguments.len() != 1 || !matches!(source.node(*function), Node::Name(_)) {
            continue;
        }
        let Some(bid) = res.node_bid.get(*function as usize).copied().flatten() else {
            continue;
        };
        if !helpers.contains_key(&bid) {
            continue;
        }
        let probe_name = probe.push(Node::Name(probe_screen_sym));
        let probe_call = probe.push(Node::Call(probe_name, arguments.clone(), None));
        probe.nodes[*node as usize] = Node::Callstat(probe_call);
        site_probes.push((*node, probe_name));
    }
    let unshadowed_sites: HashSet<NodeId> = if site_probes.is_empty() {
        HashSet::new()
    } else {
        let probe_res = resolve(&probe, root);
        site_probes
            .into_iter()
            .filter_map(|(stmt_node, name_node)| {
                let bid = probe_res
                    .node_bid
                    .get(name_node as usize)
                    .copied()
                    .flatten()?;
                let binding = probe_res.binding(bid);
                (binding.kind == BindingKind::Global
                    && probe.strings.get(binding.name) == "screen"
                    && probe_res.binding_write_counts[bid as usize] == 0)
                    .then_some(stmt_node)
            })
            .collect()
    };

    let mut candidate = clone_ast(source);
    let mut replaced = HashMap::<BindingId, usize>::new();
    for node in &nodes {
        if !unshadowed_sites.contains(node) {
            continue;
        }
        let Node::Callstat(call) = source.node(*node) else {
            continue;
        };
        let Node::Call(function, arguments, method) = source.node(*call) else {
            continue;
        };
        if arguments.len() != 1 || !matches!(source.node(*function), Node::Name(_)) {
            continue;
        }
        let Some(bid) = res.node_bid.get(*function as usize).copied().flatten() else {
            continue;
        };
        if !helpers.contains_key(&bid) {
            continue;
        }
        let argument = arguments[0];
        let table = match source.node(argument) {
            Node::Table(fields) if valid_color_array_fields(source, fields) => Some(argument),
            Node::Name(_) => res
                .node_bid
                .get(argument as usize)
                .copied()
                .flatten()
                .and_then(|table_bid| table_bindings.get(&table_bid).copied()),
            _ => None,
        };
        let Some(table) = table else {
            continue;
        };
        let Node::Table(fields) = source.node(table) else {
            continue;
        };
        let args = fields
            .iter()
            .filter_map(|field| match field {
                TableField::Arr(value) => Some(*value),
                _ => None,
            })
            .collect::<Vec<_>>();
        let screen = candidate.strings.intern("screen");
        let screen_name = candidate.push(Node::Name(screen));
        let key = candidate.push(Node::Str(
            storm_lua_syntax::numeric::quote_lua("setColor").into(),
        ));
        let set_color = candidate.push(Node::Index(screen_name, key, true));
        let new_call = candidate.push(Node::Call(set_color, args, *method));
        let info = &helpers[&bid];
        let Node::Function(_, _, body) = source.node(info.function) else {
            unreachable!()
        };
        let Node::Block(stmts) = source.node(*body) else {
            unreachable!()
        };
        let Node::Callstat(original_call) = source.node(stmts[0]) else {
            unreachable!()
        };
        let Node::Call(original_fn, _, _) = source.node(*original_call) else {
            unreachable!()
        };
        candidate.nodes.derive_from(
            set_color,
            &source.nodes,
            *original_fn,
            "color-unpack-callee",
        );
        if let Node::Index(object, member, _) = source.node(*original_fn) {
            candidate
                .nodes
                .derive_from(screen_name, &source.nodes, *object, "color-unpack-callee");
            candidate
                .nodes
                .derive_from(key, &source.nodes, *member, "color-unpack-callee");
        } else {
            candidate.nodes.derive_from(
                screen_name,
                &source.nodes,
                *original_fn,
                "color-unpack-callee-expansion",
            );
            candidate.nodes.derive_from(
                key,
                &source.nodes,
                *original_fn,
                "color-unpack-callee-expansion",
            );
        }
        candidate
            .nodes
            .derive_from(new_call, &source.nodes, *call, "color-unpack-expansion");
        candidate.nodes.relate_from(
            new_call,
            &source.nodes,
            *original_call,
            "color-unpack-helper",
        );
        candidate
            .nodes
            .rewrite(*node, Node::Callstat(new_call), "color-unpack-expansion");
        *replaced.entry(bid).or_default() += 1;
    }
    for (bid, info) in &helpers {
        if !non_call_refs.contains(bid)
            && replaced.get(bid).copied().unwrap_or(0) == calls.get(bid).copied().unwrap_or(0)
        {
            remove_definition(&mut candidate, info.declaration);
        }
    }
    super::locals::eliminate_dead_locals(&mut candidate, root);

    let original_size = measure_size(source, root);
    let new_size = measure_size(&candidate, root);
    if new_size < original_size {
        CachedPassOutcome::Replaced {
            ast: candidate,
            result: PassResult {
                root,
                saved: Some((original_size - new_size) as u64),
                details: None,
            },
        }
    } else {
        CachedPassOutcome::unchanged()
    }
}

pub(crate) fn specialize_color_unpack_helpers_cached(
    cache: &AnalysisCache<'_>,
) -> CachedPassOutcome {
    let mutated = cache.mutated_builtin_roots();
    if mutated.contains("screen") || mutated.contains("table") {
        return CachedPassOutcome::unchanged();
    }
    specialize_color_unpack_with_analysis(
        cache.ast(),
        cache.resolution(),
        cache.effects(),
        cache.root(),
    )
}

pub fn specialize_color_unpack_helpers(ast: &mut Ast, root: NodeId) -> PassResult {
    let res = resolve(ast, root);
    let mutated = mutated_builtin_roots(ast, &res, root);
    if mutated.contains("screen") || mutated.contains("table") {
        return PassResult {
            root,
            saved: Some(0),
            details: None,
        };
    }
    let analyzer = EffectAnalyzer::new(ast, &res, root, true);
    match specialize_color_unpack_with_analysis(ast, &res, &analyzer, root) {
        CachedPassOutcome::Replaced { ast: out, result } => {
            *ast = out;
            result
        }
        CachedPassOutcome::Unchanged { saved, details } => PassResult {
            root,
            saved,
            details,
        },
    }
}
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::provenance_audit_support::parse_source;
    use crate::provenance_audit_support::Printer;

    #[test]
    fn expands_array_color_helper() {
        let (mut ast, root) = parse_source(
            "local function color(c)screen.setColor(table.unpack(c))end function onDraw()color({1,2,3})end",
        )
        .unwrap();
        specialize_color_unpack_helpers(&mut ast, root);
        let out = Printer::new(&ast, false).output(root);
        assert!(out.contains("screen.setColor(1,2,3)"), "{out}");
    }

    #[test]
    fn keeps_helper_definition_for_function_value_reference() {
        let (mut ast, root) = parse_source(
            "local function color(c)screen.setColor(table.unpack(c))end g=color function onDraw()color({1,2,3})g({4,5,6})end",
        )
        .unwrap();
        specialize_color_unpack_helpers(&mut ast, root);
        let out = Printer::new(&ast, false).output(root);
        assert!(out.contains("function color"), "{out}");
        assert!(out.contains("g=color"), "{out}");
    }
}
