//! Numeric constant wrapper merging (`passes/wrapper-functions.ts`).

use crate::fxhash::{FxHashMap as HashMap, FxHashSet as HashSet};

use crate::pass::PassResult;
use crate::scope_rename::{measure_renamed_size, measure_renamed_size_with_resolution};
use storm_lua_analysis::resolver::{resolve, BindingId, BindingKind, Resolution};
use storm_lua_syntax::ast::{Ast, Node, NodeId, SymbolId};
use storm_lua_syntax::numeric::{num_val, short_num};

#[derive(Clone)]
struct Wrapper {
    bid: BindingId,
    declaration: NodeId,
    function: NodeId,
    callee: NodeId,
    values: Vec<f64>,
    arguments: Vec<NodeId>,
}

fn clone_ast(source: &Ast) -> Ast {
    let mut ast = storm_lua_syntax::ast_utils::inherit_ast(source);
    ast.nodes = source.nodes.clone();
    ast
}

fn renamed_size(ast: &Ast, root: NodeId) -> usize {
    measure_renamed_size(ast, root)
}

fn collect_wrappers(ast: &Ast, res: &Resolution) -> Vec<Wrapper> {
    let mut wrappers = Vec::new();
    for (bid, binding) in res.bindings.iter().enumerate().skip(1) {
        let (Some(function), Some(declaration)) = (binding.function_node, binding.decl_node) else {
            continue;
        };
        let Node::Function(parameters, variadic, body) = ast.node(function) else {
            continue;
        };
        if *variadic || !parameters.is_empty() {
            continue;
        }
        let Node::Block(statements) = ast.node(*body) else {
            continue;
        };
        if statements.len() != 1 {
            continue;
        }
        let Node::Callstat(call) = ast.node(statements[0]) else {
            continue;
        };
        let Node::Call(callee, arguments, _) = ast.node(*call) else {
            continue;
        };
        if arguments.is_empty()
            || !arguments
                .iter()
                .all(|argument| matches!(ast.node(*argument), Node::Num(_)))
        {
            continue;
        }
        let values = arguments
            .iter()
            .map(|argument| match ast.node(*argument) {
                Node::Num(value) => num_val(value),
                _ => unreachable!(),
            })
            .collect();
        wrappers.push(Wrapper {
            bid: bid as BindingId,
            declaration,
            function,
            callee: *callee,
            arguments: arguments.clone(),
            values,
        });
    }
    wrappers
}

fn wrapper_references(
    ast: &Ast,
    root: NodeId,
    res: &Resolution,
    wrapper_bids: &HashSet<BindingId>,
) -> (HashMap<BindingId, usize>, HashSet<BindingId>) {
    let mut direct_calls = HashMap::<BindingId, usize>::default();
    let mut allowed_names = HashSet::<NodeId>::default();
    let mut nodes = Vec::new();
    storm_lua_analysis::effects::walk(ast, root, &mut nodes);
    for node in &nodes {
        match ast.node(*node) {
            Node::Call(function, arguments, method)
                if method.is_none()
                    && arguments.is_empty()
                    && matches!(ast.node(*function), Node::Name(_)) =>
            {
                if let Some(bid) = res.node_bid.get(*function as usize).copied().flatten() {
                    if wrapper_bids.contains(&bid) {
                        *direct_calls.entry(bid).or_default() += 1;
                        allowed_names.insert(*function);
                    }
                }
            }
            Node::Funcstat(target, _) if matches!(ast.node(*target), Node::Name(_)) => {
                if let Some(bid) = res.node_bid.get(*target as usize).copied().flatten() {
                    if wrapper_bids.contains(&bid)
                        && res.bindings[bid as usize].decl_node == Some(*node)
                    {
                        allowed_names.insert(*target);
                    }
                }
            }
            _ => {}
        }
    }
    let mut invalid = HashSet::default();
    for node in nodes {
        if allowed_names.contains(&node) || !matches!(ast.node(node), Node::Name(_)) {
            continue;
        }
        if let Some(bid) = res.node_bid.get(node as usize).copied().flatten() {
            if wrapper_bids.contains(&bid) {
                invalid.insert(bid);
            }
        }
    }
    (direct_calls, invalid)
}

fn all_name_strings(ast: &Ast, root: NodeId) -> HashSet<&str> {
    let mut names = HashSet::default();
    storm_lua_syntax::ast_utils::walk(ast, root, &mut |node| {
        if let Node::Name(symbol) = ast.node(node) {
            names.insert(ast.strings.get(*symbol));
        }
    });
    names
}

fn remove_declaration(ast: &mut Ast, declaration: NodeId) {
    ast.nodes
        .retain_block_statements(|id| id != declaration, "wrapper-declaration-removal");
}

#[allow(clippy::too_many_arguments)]
fn rewrite_wrapper_calls(
    ast: &mut Ast,
    source: &Ast,
    res: &Resolution,
    root: NodeId,
    a: BindingId,
    b: BindingId,
    keeper_symbol: SymbolId,
    mut argument: impl FnMut(&mut Ast, BindingId) -> NodeId,
) {
    let mut nodes = Vec::new();
    storm_lua_analysis::effects::walk(source, root, &mut nodes);
    for node in nodes.into_iter().rev() {
        let Node::Call(function, arguments, method) = source.node(node) else {
            continue;
        };
        if method.is_some()
            || !arguments.is_empty()
            || !matches!(source.node(*function), Node::Name(_))
        {
            continue;
        }
        let Some(bid) = res.node_bid.get(*function as usize).copied().flatten() else {
            continue;
        };
        if bid != a && bid != b {
            continue;
        }
        let fn_node = ast.push(Node::Name(keeper_symbol));
        ast.nodes.derive_from(
            fn_node,
            &source.nodes,
            *function,
            "merged-wrapper-reference",
        );
        ast.nodes.copy_name_from(
            fn_node,
            storm_lua_syntax::NameSite::Reference,
            &source.nodes,
            *function,
            storm_lua_syntax::NameSite::Reference,
        );
        let arg = argument(ast, bid);
        ast.nodes.rewrite(
            node,
            Node::Call(fn_node, vec![arg], None),
            "merged-wrapper-call",
        );
    }
}

fn same_callee(ast: &Ast, res: &Resolution, a: NodeId, b: NodeId) -> bool {
    super::immutable_values::expression_key(ast, res, a)
        == super::immutable_values::expression_key(ast, res, b)
}

fn construct_translated_candidate(
    source: &Ast,
    root: NodeId,
    res: &Resolution,
    a: &Wrapper,
    b: &Wrapper,
    base: usize,
    parameter_name: &str,
) -> Ast {
    let mut candidate = clone_ast(source);
    let parameter_symbol = candidate.strings.intern(parameter_name);
    let offsets = a
        .values
        .iter()
        .map(|value| *value - a.values[base])
        .collect::<Vec<_>>();
    let mut args = Vec::with_capacity(offsets.len());
    for (argument_index, offset) in offsets.into_iter().enumerate() {
        let first = candidate.nodes.len();
        let parameter = candidate.push(Node::Name(parameter_symbol));
        let expression = if offset == 0.0 {
            parameter
        } else {
            let magnitude = candidate.push(Node::Num(short_num(offset.abs()).into()));
            candidate.push(Node::Bin(
                if offset > 0.0 { "+" } else { "-" }.to_string(),
                parameter,
                magnitude,
            ))
        };
        annotate_wrapper_argument(
            &mut candidate,
            source,
            first,
            &[a.arguments[argument_index], a.arguments[base]],
            "translated-wrapper-argument",
        );
        args.push(expression);
    }
    if let Node::Function(_, variadic, body) = candidate.node(a.function).clone() {
        candidate.nodes.rewrite(
            a.function,
            Node::Function(vec![parameter_symbol], variadic, body),
            "merged-wrapper-function",
        );
        candidate.nodes.relate_from(
            a.function,
            &source.nodes,
            b.function,
            "merged-wrapper-function",
        );
        let Node::Block(statements) = candidate.node(body).clone() else {
            unreachable!()
        };
        let Node::Callstat(call) = candidate.node(statements[0]).clone() else {
            unreachable!()
        };
        let Node::Call(callee, _, method) = candidate.node(call).clone() else {
            unreachable!()
        };
        candidate.nodes.rewrite(
            call,
            Node::Call(callee, args, method),
            "merged-wrapper-body",
        );
        candidate
            .nodes
            .relate_from(call, &source.nodes, b.function, "merged-wrapper-body");
    }
    let keeper_symbol = res.bindings[a.bid as usize].name;
    rewrite_wrapper_calls(
        &mut candidate,
        source,
        res,
        root,
        a.bid,
        b.bid,
        keeper_symbol,
        |ast, bid| {
            let wrapper = if bid == a.bid { a } else { b };
            let value = ast.push(Node::Num(short_num(wrapper.values[base]).into()));
            ast.nodes.derive_from(
                value,
                &source.nodes,
                wrapper.arguments[base],
                "translated-wrapper-actual",
            );
            value
        },
    );
    remove_declaration(&mut candidate, b.declaration);
    candidate
}

fn affine_argument(ast: &mut Ast, parameter_symbol: SymbolId, base: f64, delta: f64) -> NodeId {
    if delta == 0.0 {
        return ast.push(Node::Num(short_num(base).into()));
    }
    let parameter = ast.push(Node::Name(parameter_symbol));
    let magnitude = delta.abs();
    let term = if magnitude == 1.0 {
        parameter
    } else {
        let number = ast.push(Node::Num(short_num(magnitude).into()));
        ast.push(Node::Bin("*".to_string(), parameter, number))
    };
    if base == 0.0 {
        if delta > 0.0 {
            term
        } else {
            ast.push(Node::Un("-".to_string(), term))
        }
    } else {
        let base_node = ast.push(Node::Num(short_num(base).into()));
        ast.push(Node::Bin(
            if delta > 0.0 { "+" } else { "-" }.to_string(),
            base_node,
            term,
        ))
    }
}

fn construct_affine_candidate(
    source: &Ast,
    root: NodeId,
    res: &Resolution,
    a: &Wrapper,
    b: &Wrapper,
    parameter_name: &str,
) -> Ast {
    let mut candidate = clone_ast(source);
    let parameter_symbol = candidate.strings.intern(parameter_name);
    let mut args = Vec::with_capacity(a.values.len());
    for (index, base) in a.values.iter().copied().enumerate() {
        let first = candidate.nodes.len();
        args.push(affine_argument(
            &mut candidate,
            parameter_symbol,
            base,
            b.values[index] - base,
        ));
        annotate_wrapper_argument(
            &mut candidate,
            source,
            first,
            &[a.arguments[index], b.arguments[index]],
            "affine-wrapper-argument",
        );
    }
    if let Node::Function(_, variadic, body) = candidate.node(a.function).clone() {
        candidate.nodes.rewrite(
            a.function,
            Node::Function(vec![parameter_symbol], variadic, body),
            "merged-wrapper-function",
        );
        candidate.nodes.relate_from(
            a.function,
            &source.nodes,
            b.function,
            "merged-wrapper-function",
        );
        let Node::Block(statements) = candidate.node(body).clone() else {
            unreachable!()
        };
        let Node::Callstat(call) = candidate.node(statements[0]).clone() else {
            unreachable!()
        };
        let Node::Call(callee, _, method) = candidate.node(call).clone() else {
            unreachable!()
        };
        candidate.nodes.rewrite(
            call,
            Node::Call(callee, args, method),
            "merged-wrapper-body",
        );
        candidate
            .nodes
            .relate_from(call, &source.nodes, b.function, "merged-wrapper-body");
    }
    let keeper_symbol = res.bindings[a.bid as usize].name;
    rewrite_wrapper_calls(
        &mut candidate,
        source,
        res,
        root,
        a.bid,
        b.bid,
        keeper_symbol,
        |ast, bid| {
            let selector = ast.push(Node::Num(if bid == a.bid { "0" } else { "1" }.into()));
            ast.nodes
                .mark_synthetic(selector, "affine-wrapper-selector");
            selector
        },
    );
    remove_declaration(&mut candidate, b.declaration);
    candidate
}

fn find_decl_block(ast: &Ast, node: NodeId, target: NodeId) -> Option<(NodeId, usize)> {
    if let Node::Block(stmts) = ast.node(node) {
        if let Some(index) = stmts.iter().position(|&s| s == target) {
            return Some((node, index));
        }
    }
    let mut found = None;
    storm_lua_analysis::resolver::for_each_child(ast, node, &mut |child| {
        if found.is_none() {
            found = find_decl_block(ast, child, target);
        }
    });
    found
}

fn contains_node(ast: &Ast, root: NodeId, target: NodeId) -> bool {
    if root == target {
        return true;
    }
    let mut found = false;
    storm_lua_syntax::ast_utils::walk(ast, root, &mut |n| {
        if n == target {
            found = true;
        }
    });
    found
}

fn has_top_level_call_or_goto_outside_fn(ast: &Ast, node: NodeId, check_calls: bool) -> bool {
    match ast.node(node) {
        Node::Function(..) => return false,
        Node::Goto(_) | Node::Return(_) | Node::Break => return true,
        Node::Call(..) | Node::Callstat(_) if check_calls => return true,
        _ => {}
    }
    let mut found = false;
    storm_lua_analysis::resolver::for_each_child(ast, node, &mut |child| {
        if !found && has_top_level_call_or_goto_outside_fn(ast, child, check_calls) {
            found = true;
        }
    });
    found
}

fn collect_wrapper_calls_with_scope(
    ast: &Ast,
    res: &Resolution,
    node: NodeId,
    b_bid: BindingId,
    scope: storm_lua_analysis::resolver::ScopeId,
    out: &mut Vec<(NodeId, storm_lua_analysis::resolver::ScopeId)>,
) {
    let scope = res
        .node_scope_id
        .get(node as usize)
        .copied()
        .flatten()
        .unwrap_or(scope);
    if let Node::Call(function, arguments, method) = ast.node(node) {
        if method.is_none()
            && arguments.is_empty()
            && matches!(ast.node(*function), Node::Name(_))
            && res.node_bid.get(*function as usize).copied().flatten() == Some(b_bid)
        {
            out.push((*function, scope));
        }
    }
    storm_lua_analysis::resolver::for_each_child(ast, node, &mut |child| {
        collect_wrapper_calls_with_scope(ast, res, child, b_bid, scope, out);
    });
}

fn is_shadowed_at_call(
    res: &Resolution,
    a_bid: BindingId,
    call_scope: storm_lua_analysis::resolver::ScopeId,
) -> bool {
    let a_binding = res.binding(a_bid);
    let a_name = a_binding.name;
    let target_scope = match a_binding.kind {
        BindingKind::Global => 0,
        _ => a_binding.scope,
    };
    let mut cur = Some(call_scope);
    let mut reached_target = false;
    while let Some(sid) = cur {
        let scope = res.scope(sid);
        for &bid in &scope.bindings {
            if bid != a_bid && res.binding(bid).name == a_name {
                return true;
            }
        }
        if sid == target_scope {
            reached_target = true;
            break;
        }
        cur = scope.parent;
    }
    !reached_target
}

/// Whether kept wrapper `a` is unconditionally defined in the same or an enclosing
/// visible scope before all of `b`'s call sites and is not shadowed at any of them.
fn can_keep_wrapper_for_calls(
    ast: &Ast,
    root: NodeId,
    res: &Resolution,
    a: &Wrapper,
    b: &Wrapper,
) -> bool {
    let Some((decl_block, decl_idx)) = find_decl_block(ast, root, a.declaration) else {
        return false;
    };
    let Node::Block(stmts) = ast.node(decl_block) else {
        return false;
    };
    let a_is_global = matches!(res.binding(a.bid).kind, BindingKind::Global);

    // Reject if a goto before `a.declaration` could jump past its definition.
    for &s in &stmts[..decl_idx] {
        if has_top_level_call_or_goto_outside_fn(ast, s, false) {
            return false;
        }
    }

    // Collect all call-site name nodes of `b` together with their lexical scope.
    let mut b_calls = Vec::new();
    let root_scope = res
        .node_scope_id
        .get(root as usize)
        .copied()
        .flatten()
        .unwrap_or(0);
    collect_wrapper_calls_with_scope(ast, res, root, b.bid, root_scope, &mut b_calls);
    if b_calls.is_empty() {
        return false;
    }

    let has_call_before_decl = stmts[..decl_idx]
        .iter()
        .any(|&s| has_top_level_call_or_goto_outside_fn(ast, s, true));

    for (call_name, call_scope) in b_calls {
        // `decl_block` must enclose every call site of `b`, so `a` cannot be
        // in a sibling `do` block or a conditional branch outside `b`'s calls.
        let Some(call_stmt_idx) = stmts.iter().position(|&s| contains_node(ast, s, call_name))
        else {
            return false;
        };
        if call_stmt_idx < decl_idx {
            // Only a global wrapper can be visible before its declaration, and only
            // when `b`'s call lives inside a function definition and nothing executes
            // a call before `a`'s declaration.
            if !a_is_global
                || has_call_before_decl
                || !matches!(
                    ast.node(stmts[call_stmt_idx]),
                    Node::Funcstat(..) | Node::Localfunc(..)
                )
            {
                return false;
            }
        } else if call_stmt_idx == decl_idx {
            return false;
        }
        if is_shadowed_at_call(res, a.bid, call_scope) {
            return false;
        }
    }
    true
}

fn merge_translated_constant_wrappers_with_analysis(
    source: &Ast,
    res: &Resolution,
    root: NodeId,
) -> crate::analysis_cache::CachedPassOutcome {
    let wrappers = collect_wrappers(source, res);
    if wrappers.len() < 2 {
        return crate::analysis_cache::CachedPassOutcome::unchanged();
    }
    let trial_source_storage = source
        .nodes
        .tracks_origins()
        .then(|| storm_lua_syntax::ast_utils::clone_without_origins(source));
    let trial_source = trial_source_storage.as_ref().unwrap_or(source);
    let wrapper_bids = wrappers
        .iter()
        .map(|wrapper| wrapper.bid)
        .collect::<HashSet<_>>();
    let (calls, invalid) = wrapper_references(source, root, res, &wrapper_bids);
    let original = measure_renamed_size_with_resolution(trial_source, res, root);
    let names = all_name_strings(source, root);
    let mut serial = 0usize;
    let parameter = loop {
        let value = format!("__stormmin_wrapper_{serial}");
        if !names.contains(value.as_str()) {
            break value;
        }
        serial += 1;
    };
    let tracking = source.nodes.tracks_origins();
    let mut best: Option<(Option<Ast>, usize, usize, usize, usize)> = None;
    for left in 0..wrappers.len() {
        for right in left + 1..wrappers.len() {
            let a = &wrappers[left];
            let b = &wrappers[right];
            if invalid.contains(&a.bid)
                || invalid.contains(&b.bid)
                || calls.get(&a.bid).copied().unwrap_or(0) == 0
                || calls.get(&b.bid).copied().unwrap_or(0) == 0
                || !same_callee(trial_source, res, a.callee, b.callee)
                || a.values.len() != b.values.len()
                || !can_keep_wrapper_for_calls(trial_source, root, res, a, b)
            {
                continue;
            }
            for base in 0..a.values.len() {
                if a.values[base] == b.values[base] {
                    continue;
                }
                let offsets = a
                    .values
                    .iter()
                    .map(|value| *value - a.values[base])
                    .collect::<Vec<_>>();
                if !b
                    .values
                    .iter()
                    .enumerate()
                    .all(|(index, value)| *value - b.values[base] == offsets[index])
                {
                    continue;
                }
                let candidate =
                    construct_translated_candidate(trial_source, root, res, a, b, base, &parameter);
                let size = renamed_size(&candidate, root);
                if size < original
                    && best
                        .as_ref()
                        .is_none_or(|(_, best_size, ..)| size < *best_size)
                {
                    best = Some(((!tracking).then_some(candidate), size, left, right, base));
                }
            }
        }
    }
    if let Some((candidate, size, left, right, base)) = best {
        let out = candidate.unwrap_or_else(|| {
            construct_translated_candidate(
                source,
                root,
                res,
                &wrappers[left],
                &wrappers[right],
                base,
                &parameter,
            )
        });
        crate::analysis_cache::CachedPassOutcome::Replaced {
            ast: out,
            result: PassResult {
                root,
                saved: Some((original - size) as u64),
                details: Some(vec!["merged=1".to_string()]),
            },
        }
    } else {
        crate::analysis_cache::CachedPassOutcome::Unchanged {
            saved: Some(0),
            details: Some(vec!["merged=0".to_string()]),
        }
    }
}

pub(crate) fn merge_translated_constant_wrappers_cached(
    cache: &crate::analysis_cache::AnalysisCache<'_>,
) -> crate::analysis_cache::CachedPassOutcome {
    merge_translated_constant_wrappers_with_analysis(cache.ast(), cache.resolution(), cache.root())
}

pub fn merge_translated_constant_wrappers(ast: &mut Ast, root: NodeId) -> PassResult {
    let res = resolve(ast, root);
    match merge_translated_constant_wrappers_with_analysis(ast, &res, root) {
        crate::analysis_cache::CachedPassOutcome::Replaced { ast: out, result } => {
            *ast = out;
            result
        }
        crate::analysis_cache::CachedPassOutcome::Unchanged { saved, details } => PassResult {
            root,
            saved,
            details,
        },
    }
}

fn merge_affine_constant_wrappers_with_analysis(
    source: &Ast,
    res: &Resolution,
    root: NodeId,
) -> crate::analysis_cache::CachedPassOutcome {
    let wrappers = collect_wrappers(source, res);
    if wrappers.len() < 2 {
        return crate::analysis_cache::CachedPassOutcome::Unchanged {
            saved: Some(0),
            details: Some(vec!["merged=0".to_string()]),
        };
    }
    let trial_source_storage = source
        .nodes
        .tracks_origins()
        .then(|| storm_lua_syntax::ast_utils::clone_without_origins(source));
    let trial_source = trial_source_storage.as_ref().unwrap_or(source);
    let wrapper_bids = wrappers
        .iter()
        .map(|wrapper| wrapper.bid)
        .collect::<HashSet<_>>();
    let (calls, invalid) = wrapper_references(source, root, res, &wrapper_bids);
    let original = measure_renamed_size_with_resolution(trial_source, res, root);
    let names = all_name_strings(source, root);
    let mut serial = 0usize;
    let parameter = loop {
        let value = format!("__stormmin_affine_wrapper_{serial}");
        if !names.contains(value.as_str()) {
            break value;
        }
        serial += 1;
    };
    let tracking = source.nodes.tracks_origins();
    let mut best: Option<(Option<Ast>, usize, usize, usize)> = None;
    for left in 0..wrappers.len() {
        for right in left + 1..wrappers.len() {
            for &(a_index, b_index) in &[(left, right), (right, left)] {
                let a = &wrappers[a_index];
                let b = &wrappers[b_index];
                if invalid.contains(&a.bid)
                    || invalid.contains(&b.bid)
                    || calls.get(&a.bid).copied().unwrap_or(0) == 0
                    || calls.get(&b.bid).copied().unwrap_or(0) == 0
                    || !same_callee(trial_source, res, a.callee, b.callee)
                    || a.values.len() != b.values.len()
                    || !can_keep_wrapper_for_calls(trial_source, root, res, a, b)
                {
                    continue;
                }
                let candidate =
                    construct_affine_candidate(trial_source, root, res, a, b, &parameter);
                let size = renamed_size(&candidate, root);
                if size < original
                    && best
                        .as_ref()
                        .is_none_or(|(_, best_size, ..)| size < *best_size)
                {
                    best = Some(((!tracking).then_some(candidate), size, a_index, b_index));
                }
            }
        }
    }
    if let Some((candidate, size, a_index, b_index)) = best {
        let out = candidate.unwrap_or_else(|| {
            construct_affine_candidate(
                source,
                root,
                res,
                &wrappers[a_index],
                &wrappers[b_index],
                &parameter,
            )
        });
        crate::analysis_cache::CachedPassOutcome::Replaced {
            ast: out,
            result: PassResult {
                root,
                saved: Some((original - size) as u64),
                details: Some(vec!["merged=1".to_string()]),
            },
        }
    } else {
        crate::analysis_cache::CachedPassOutcome::Unchanged {
            saved: Some(0),
            details: Some(vec!["merged=0".to_string()]),
        }
    }
}

pub(crate) fn merge_affine_constant_wrappers_cached(
    cache: &crate::analysis_cache::AnalysisCache<'_>,
) -> crate::analysis_cache::CachedPassOutcome {
    merge_affine_constant_wrappers_with_analysis(cache.ast(), cache.resolution(), cache.root())
}

pub fn merge_affine_constant_wrappers(ast: &mut Ast, root: NodeId) -> PassResult {
    let res = resolve(ast, root);
    match merge_affine_constant_wrappers_with_analysis(ast, &res, root) {
        crate::analysis_cache::CachedPassOutcome::Replaced { ast: out, result } => {
            *ast = out;
            result
        }
        crate::analysis_cache::CachedPassOutcome::Unchanged { saved, details } => PassResult {
            root,
            saved,
            details,
        },
    }
}

// This range consists only of the newly built single argument expression.
// The synthetic parameter is storage; constants and arithmetic derive from
// the selected original wrapper arguments, not from the whole function body.
fn annotate_wrapper_argument(
    target: &mut Ast,
    source: &Ast,
    first: usize,
    inputs: &[NodeId],
    reason: &str,
) {
    if !target.nodes.tracks_origins() {
        return;
    }
    let complete = inputs.iter().all(|&n| source.nodes.has_origin(n));
    for id in first..target.nodes.len() {
        let id = id as NodeId;
        if matches!(target.node(id), Node::Name(_)) {
            target.nodes.mark_synthetic(id, "merged-wrapper-parameter");
        } else if complete {
            target
                .nodes
                .derive_from(id, &source.nodes, inputs[0], reason);
            target
                .nodes
                .relate_many_from(id, &source.nodes, &inputs[1..], reason);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::provenance_audit_support::parse_source;
    use crate::provenance_audit_support::Printer;

    #[test]
    fn translated_wrappers_merge() {
        let source = "function dark()screen.setColor(45,45,55)end function bg()screen.setColor(60,60,70)end function onDraw()dark()bg()dark()bg()dark()bg()end";
        let (mut ast, root) = parse_source(source).unwrap();
        let result = merge_translated_constant_wrappers(&mut ast, root);
        assert!(result.saved.unwrap_or(0) > 0);
        let out = Printer::new(&ast, false).output(root);
        assert!(out.contains("function dark("), "{out}");
    }

    #[test]
    fn affine_wrappers_merge() {
        let source = "function warm()screen.setColor(180,180,200)end function dark()screen.setColor(35,30,30)end function onDraw()warm()dark()warm()dark()warm()dark()end";
        let (mut ast, root) = parse_source(source).unwrap();
        let result = merge_affine_constant_wrappers(&mut ast, root);
        assert!(result.saved.unwrap_or(0) > 0);
    }

    #[test]
    fn rejects_kept_wrapper_out_of_scope_conditional_or_shadowed() {
        let cases = [
            "do local function a() f(101,201,301) end a() a() a() end local function b() f(100,200,300) end b() b() b()",
            "if cond then function a() f(101,201,301) end a() a() a() end function b() f(100,200,300) end b() b() b()",
            "local function a() f(101,201,301) end local function b() f(100,200,300) end do local b=99 a() a() a() end do local a=99 b() b() b() end",
            "function run() b() b() b() end if cond then return end function a() f(101,201,301) end function b() f(100,200,300) end a() a() a()",
            "while true do function run() b() b() b() end if cond then break end function a() f(101,201,301) end function b() f(100,200,300) end a() a() a() end",
        ];
        for source in cases {
            let (mut ast1, root1) = parse_source(source).unwrap();
            let res1 = merge_translated_constant_wrappers(&mut ast1, root1);
            assert_eq!(res1.saved, Some(0), "translated should reject: {source}");
            let (mut ast2, root2) = parse_source(source).unwrap();
            let res2 = merge_affine_constant_wrappers(&mut ast2, root2);
            assert_eq!(res2.saved, Some(0), "affine should reject: {source}");
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod provenance_trial_tests {
    use super::*;
    use storm_lua_syntax::provenance::GeneratedOrigins;
    use storm_lua_syntax::{parse_source, parse_source_with_origins, Printer};

    #[test]
    fn wrapper_winner_replay_preserves_relations_with_multiple_candidates_and_missing_data() {
        let source="function first()screen.setColor(45,45,55)end function second()screen.setColor(60,60,70)end function third()screen.setColor(180,180,200)end function onDraw()first()second()third()first()second()third()first()second()third()end";
        for transform in [
            merge_translated_constant_wrappers,
            merge_affine_constant_wrappers,
        ] {
            for missing in [false, true] {
                let (mut original, root) =
                    parse_source_with_origins("wrappers.lua", source).unwrap();
                if missing {
                    for i in 0..original.nodes.len() {
                        let value = original.nodes[i].clone();
                        original.nodes[i] = value;
                    }
                }
                let before = serde_json::to_vec(&original).unwrap();
                let mut actual = original.clone();
                let result = transform(&mut actual, root);
                let (mut plain, plain_root) = parse_source(source).unwrap();
                let plain_result = transform(&mut plain, plain_root);
                assert!(
                    result.saved.unwrap_or(0) > 0,
                    "fixture must adopt a real merge"
                );
                assert_eq!(result.saved, plain_result.saved);
                assert_eq!(result.details, plain_result.details);
                assert!(actual == plain);
                assert_eq!(serde_json::to_vec(&original).unwrap(), before);
                let printed = Printer::new(&actual, false).output_with_positions(root);
                let origins = GeneratedOrigins::from_print(&actual, &printed).unwrap();
                origins.validate_for_code(&printed.code).unwrap();
                if missing {
                    assert!(
                        origins.unknown_bytes() > 0,
                        "syntax-only trials must not manufacture original positions"
                    );
                } else {
                    assert_eq!(origins.unknown_bytes(), 0);
                    assert!(!origins.dispositions.is_empty());
                    assert!(origins.origins.iter().any(|o| !o.related.is_empty()));
                }
            }
        }
    }
}
