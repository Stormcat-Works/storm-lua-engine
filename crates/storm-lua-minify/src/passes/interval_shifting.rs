//! Interval origin shifting (`passes/interval-shifting.ts`).

use crate::pass::PassResult;
use crate::scope_rename::measure_renamed_size;
use storm_lua_analysis::effects::{ast_same, EffectAnalyzer};
use storm_lua_analysis::resolver::{resolve, BindingId, BindingKind, Resolution};
use storm_lua_syntax::ast::{Ast, Node, NodeId};
use storm_lua_syntax::size::measure_size;

#[derive(Clone)]
struct Candidate {
    point: NodeId,
    name: String,
    block: NodeId,
    statement: usize,
    conditions: Vec<NodeId>,
    width: NodeId,
}

fn clone_ast(source: &Ast) -> Ast {
    let mut ast = storm_lua_syntax::ast_utils::inherit_ast(source);
    ast.nodes = source.nodes.clone();
    ast
}

fn clone_subtree(target: &mut Ast, source: &Ast, node: NodeId) -> NodeId {
    let original = source.node(node).clone();
    let (mapped, _) = storm_lua_syntax::ast_utils::map_children(&original, &mut |child| {
        clone_subtree(target, source, child)
    });
    let copied = target.push(mapped);
    // Pure clone: only child IDs may differ, so share the source origin slot
    // instead of recording a rewrite reason per node.
    target
        .nodes
        .derive_from_clone(copied, &source.nodes, node, "interval-origin-copy");
    copied
}

fn measured(ast: &Ast, root: NodeId, measure_renamed: bool) -> usize {
    if measure_renamed {
        measure_renamed_size(ast, root)
    } else {
        measure_size(ast, root)
    }
}

fn without_parens(ast: &Ast, mut node: NodeId) -> NodeId {
    while let Node::Paren(inner) = ast.node(node) {
        node = *inner;
    }
    node
}

fn and_terms(ast: &Ast, node: NodeId, output: &mut Vec<NodeId>) {
    let node = without_parens(ast, node);
    if let Node::Bin(op, left, right) = ast.node(node) {
        if op == "and" {
            and_terms(ast, *left, output);
            and_terms(ast, *right, output);
            return;
        }
    }
    output.push(node);
}

fn lower_bound(ast: &Ast, res: &Resolution, node: NodeId) -> Option<(NodeId, BindingId)> {
    let node = without_parens(ast, node);
    let Node::Bin(op, left, right) = ast.node(node) else {
        return None;
    };
    let (point, lower) = match op.as_str() {
        ">=" => (*left, without_parens(ast, *right)),
        "<=" => (*right, without_parens(ast, *left)),
        _ => return None,
    };
    if !matches!(ast.node(lower), Node::Name(_)) {
        return None;
    }
    Some((point, res.node_bid.get(lower as usize).copied().flatten()?))
}

fn upper_width(
    ast: &Ast,
    res: &Resolution,
    node: NodeId,
    point: NodeId,
    lower_bid: BindingId,
) -> Option<NodeId> {
    let node = without_parens(ast, node);
    let Node::Bin(op, left, right) = ast.node(node) else {
        return None;
    };
    let (candidate_point, upper) = match op.as_str() {
        "<=" => (*left, without_parens(ast, *right)),
        ">=" => (*right, without_parens(ast, *left)),
        _ => return None,
    };
    if !ast_same(ast, candidate_point, point) {
        return None;
    }
    let Node::Bin(op, left, right) = ast.node(upper) else {
        return None;
    };
    if op != "+" {
        return None;
    }
    let left = without_parens(ast, *left);
    let right = without_parens(ast, *right);
    if matches!(ast.node(left), Node::Name(_))
        && res.node_bid.get(left as usize).copied().flatten() == Some(lower_bid)
    {
        return Some(right);
    }
    if matches!(ast.node(right), Node::Name(_))
        && res.node_bid.get(right as usize).copied().flatten() == Some(lower_bid)
    {
        return Some(left);
    }
    None
}

fn build_and(ast: &mut Ast, terms: Vec<NodeId>, source: &Ast, original: NodeId) -> NodeId {
    let mut iter = terms.into_iter();
    #[expect(
        clippy::expect_used,
        reason = "Interval candidates contain at least two proven comparison terms before rebuilding the conjunction"
    )]
    let mut result = iter.next().expect("at least two interval terms");
    for term in iter {
        result = ast.bin("and", result, term);
        ast.nodes
            .derive_from(result, &source.nodes, original, "interval-conjunction");
    }
    result
}

/// Returns a conservative finite upper bound on `|node|` when `node` is a
/// provably finite floating-point expression (derived from Stormworks finite
/// numeric host reads) bounded away from overflow and float-precision loss.
fn provably_finite_float_bound(
    ast: &Ast,
    analyzer: &EffectAnalyzer<'_>,
    node: NodeId,
) -> Option<(f64, bool)> {
    let node = without_parens(ast, node);
    match ast.node(node) {
        Node::Call(function, _, None)
            if matches!(
                analyzer.resolve_builtin_reference(*function).as_deref(),
                Some(
                    "input.getNumber"
                        | "property.getNumber"
                        | "screen.getWidth"
                        | "screen.getHeight"
                )
            ) =>
        {
            Some((1e6, true))
        }
        Node::Num(s) => {
            let v = storm_lua_syntax::numeric::num_val(s);
            (v.is_finite() && v.abs() < 1e9).then_some((v.abs(), false))
        }
        Node::Un(op, inner) if op == "-" => provably_finite_float_bound(ast, analyzer, *inner),
        Node::Bin(op, left, right) if matches!(op.as_str(), "+" | "-" | "*") => {
            let (lb, lf) = provably_finite_float_bound(ast, analyzer, *left)?;
            let (rb, rf) = provably_finite_float_bound(ast, analyzer, *right)?;
            let bound = match op.as_str() {
                "+" | "-" => lb + rb,
                "*" => lb * rb,
                _ => return None,
            };
            (bound.is_finite() && bound < 1e12).then_some((bound, lf || rf))
        }
        _ => None,
    }
}

fn is_provably_finite_float_expr(ast: &Ast, analyzer: &EffectAnalyzer<'_>, node: NodeId) -> bool {
    provably_finite_float_bound(ast, analyzer, node).is_some_and(|(_, has_float)| has_float)
}

fn small_exact_integer_bound(
    ast: &Ast,
    analyzer: &EffectAnalyzer<'_>,
    node: NodeId,
    require_non_negative: bool,
) -> Option<f64> {
    let node = without_parens(ast, node);
    match ast.node(node) {
        Node::Num(s) => {
            let v = storm_lua_syntax::numeric::num_val(s);
            (v.is_finite()
                && v.fract() == 0.0
                && v.abs() < 1e9
                && (!require_non_negative || v >= 0.0))
                .then_some(v.abs())
        }
        Node::Call(function, _, None)
            if matches!(
                analyzer.resolve_builtin_reference(*function).as_deref(),
                Some("screen.getWidth" | "screen.getHeight")
            ) =>
        {
            Some(1e6)
        }
        Node::Un(op, inner) if op == "-" && !require_non_negative => {
            small_exact_integer_bound(ast, analyzer, *inner, false)
        }
        Node::Bin(op, left, right) if matches!(op.as_str(), "+" | "-" | "*") => {
            if op == "-" && require_non_negative {
                return None;
            }
            let lb = small_exact_integer_bound(ast, analyzer, *left, require_non_negative)?;
            let rb = small_exact_integer_bound(ast, analyzer, *right, require_non_negative)?;
            let bound = match op.as_str() {
                "+" | "-" => lb + rb,
                "*" => lb * rb,
                _ => return None,
            };
            (bound.is_finite() && bound < 1e12).then_some(bound)
        }
        _ => None,
    }
}

fn is_small_exact_integer_arg(
    ast: &Ast,
    analyzer: &EffectAnalyzer<'_>,
    node: NodeId,
    require_non_negative: bool,
) -> bool {
    small_exact_integer_bound(ast, analyzer, node, require_non_negative).is_some()
}

fn safe_width_bound_and_params(
    ast: &Ast,
    res: &Resolution,
    analyzer: &EffectAnalyzer<'_>,
    own_param_bids: &[BindingId],
    node: NodeId,
    width_param_indices: &mut Vec<usize>,
) -> Option<f64> {
    let node = without_parens(ast, node);
    match ast.node(node) {
        Node::Num(s) => {
            let v = storm_lua_syntax::numeric::num_val(s);
            (v.is_finite() && v.fract() == 0.0 && v.abs() < 1e9).then_some(v.abs())
        }
        Node::Name(_) => {
            let bid = res.node_bid.get(node as usize).copied().flatten()?;
            if !matches!(res.binding(bid).kind, BindingKind::Param) {
                return None;
            }
            let idx = own_param_bids.iter().position(|&b| b == bid)?;
            if !width_param_indices.contains(&idx) {
                width_param_indices.push(idx);
            }
            Some(1e12)
        }
        Node::Un(op, inner) if op == "-" => safe_width_bound_and_params(
            ast,
            res,
            analyzer,
            own_param_bids,
            *inner,
            width_param_indices,
        ),
        Node::Bin(op, left, right) if matches!(op.as_str(), "+" | "-" | "*") => {
            let lb = safe_width_bound_and_params(
                ast,
                res,
                analyzer,
                own_param_bids,
                *left,
                width_param_indices,
            )?;
            let rb = safe_width_bound_and_params(
                ast,
                res,
                analyzer,
                own_param_bids,
                *right,
                width_param_indices,
            )?;
            let bound = match op.as_str() {
                "+" | "-" => lb + rb,
                "*" => lb * rb,
                _ => return None,
            };
            (bound.is_finite() && bound < 1e13).then_some(bound)
        }
        Node::Call(function, _, None)
            if matches!(
                analyzer.resolve_builtin_reference(*function).as_deref(),
                Some("screen.getWidth" | "screen.getHeight")
            ) =>
        {
            Some(1e6)
        }
        _ => None,
    }
}

fn call_sites_safe_for_params(
    ast: &Ast,
    root: NodeId,
    res: &Resolution,
    analyzer: &EffectAnalyzer<'_>,
    lower_bid: BindingId,
    width: NodeId,
) -> bool {
    let Some(fn_node) = res.binding(lower_bid).decl_node else {
        return false;
    };
    let Some(param_bids) = res.node_bids.get(fn_node as usize) else {
        return false;
    };
    let Some(lower_idx) = param_bids.iter().position(|&b| b == lower_bid) else {
        return false;
    };
    let mut width_param_indices = Vec::new();
    if safe_width_bound_and_params(
        ast,
        res,
        analyzer,
        param_bids,
        width,
        &mut width_param_indices,
    )
    .is_none()
    {
        return false;
    }
    let fn_bids: Vec<BindingId> = res
        .bindings
        .iter()
        .enumerate()
        .skip(1)
        .filter_map(|(bid, b)| (b.function_node == Some(fn_node)).then_some(bid as BindingId))
        .collect();
    if fn_bids.is_empty() {
        return false;
    }
    let mut allowed_name_nodes = std::collections::HashSet::new();
    let mut safe = true;
    storm_lua_syntax::ast_utils::walk(ast, root, &mut |node| {
        if !safe {
            return;
        }
        match ast.node(node) {
            Node::Funcstat(target, _) if matches!(ast.node(*target), Node::Name(_)) => {
                allowed_name_nodes.insert(*target);
            }
            Node::Call(callee, args, None) => {
                let callee_inner = without_parens(ast, *callee);
                if matches!(ast.node(callee_inner), Node::Name(_)) {
                    if let Some(cbid) = res.node_bid.get(callee_inner as usize).copied().flatten() {
                        if fn_bids.contains(&cbid) {
                            allowed_name_nodes.insert(callee_inner);
                            if args.get(lower_idx).is_none_or(|&arg| {
                                !is_small_exact_integer_arg(ast, analyzer, arg, true)
                            }) {
                                safe = false;
                                return;
                            }
                            for &widx in &width_param_indices {
                                if args.get(widx).is_none_or(|&arg| {
                                    !is_small_exact_integer_arg(ast, analyzer, arg, false)
                                }) {
                                    safe = false;
                                    return;
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    });
    if !safe {
        return false;
    }
    storm_lua_syntax::ast_utils::walk(ast, root, &mut |node| {
        if !safe {
            return;
        }
        if matches!(ast.node(node), Node::Name(_)) {
            if let Some(bid) = res.node_bid.get(node as usize).copied().flatten() {
                if fn_bids.contains(&bid) && !allowed_name_nodes.contains(&node) {
                    safe = false;
                }
            }
        }
    });
    safe
}

fn ast_mentions_nonfinite(ast: &Ast, analyzer: &EffectAnalyzer<'_>, root: NodeId) -> bool {
    let mut found = false;
    storm_lua_syntax::ast_utils::walk(ast, root, &mut |node| {
        if found {
            return;
        }
        if analyzer.resolve_builtin_reference(node).as_deref() == Some("math.huge") {
            found = true;
            return;
        }
        match ast.node(node) {
            Node::Name(sym)
                if matches!(
                    ast.strings.get(*sym),
                    "setmetatable" | "_G" | "_ENV" | "debug"
                ) =>
            {
                found = true;
            }
            Node::Num(s) => {
                let v = storm_lua_syntax::numeric::num_val(s);
                if !v.is_finite() || v.abs() >= 1e12 {
                    found = true;
                }
            }
            Node::Bin(op, _, right) if op == "/" => {
                if let Node::Num(s) = ast.node(without_parens(ast, *right)) {
                    if storm_lua_syntax::numeric::num_val(s) == 0.0 {
                        found = true;
                    }
                }
            }
            _ => {}
        }
    });
    found
}

fn collect_candidates(
    ast: &Ast,
    root: NodeId,
    res: &Resolution,
    analyzer: &EffectAnalyzer<'_>,
) -> Vec<Candidate> {
    if ast_mentions_nonfinite(ast, analyzer, root) {
        return Vec::new();
    }
    let mut blocks = Vec::new();
    storm_lua_syntax::ast_utils::walk(ast, root, &mut |node| {
        if matches!(ast.node(node), Node::Block(_)) {
            blocks.push(node);
        }
    });
    let mut candidates = Vec::new();
    for block in blocks {
        let Node::Block(statements) = ast.node(block) else {
            continue;
        };
        for (statement, node) in statements.iter().enumerate() {
            let Node::Return(expressions) = ast.node(*node) else {
                continue;
            };
            if expressions.len() != 1 {
                continue;
            }
            let mut conditions = Vec::new();
            and_terms(ast, expressions[0], &mut conditions);
            if conditions.len() < 2 {
                continue;
            }
            let Some((point, bid)) = lower_bound(ast, res, conditions[0]) else {
                continue;
            };
            if !is_provably_finite_float_expr(ast, analyzer, point) {
                continue;
            }
            let binding = res.binding(bid);
            if !matches!(binding.kind, BindingKind::Param) || binding.fixed {
                continue;
            }
            let Some(width) = upper_width(ast, res, conditions[1], point, bid) else {
                continue;
            };
            if !call_sites_safe_for_params(ast, root, res, analyzer, bid, width) {
                continue;
            }
            let point_effect = analyzer.effects_for_expr(point);
            let width_effect = analyzer.effects_for_expr(width);
            if point_effect.calls
                || point_effect.ordered
                || !point_effect.writes.is_empty()
                || !point_effect.stable
                || width_effect.calls
                || width_effect.ordered
                || !width_effect.writes.is_empty()
                || width_effect.reads.contains(&bid)
            {
                continue;
            }
            let mut uses = 0usize;
            let mut has_write = false;
            storm_lua_syntax::ast_utils::walk(ast, root, &mut |item| {
                if matches!(ast.node(item), Node::Name(_))
                    && res.node_bid.get(item as usize).copied().flatten() == Some(bid)
                {
                    uses += 1;
                    has_write |= res.node_write.get(item as usize).copied().unwrap_or(false);
                }
            });
            if uses != 2 || has_write {
                continue;
            }
            candidates.push(Candidate {
                point,
                name: ast.strings.get(binding.name).to_string(),
                block,
                statement,
                conditions,
                width,
            });
        }
    }
    candidates
}

fn apply_candidate(source: &Ast, candidate: &Candidate) -> Ast {
    let mut ast = clone_ast(source);
    let point = clone_subtree(&mut ast, source, candidate.point);
    let lower_for_subtraction = ast.name(&candidate.name);
    let shifted = ast.bin("-", point, lower_for_subtraction);
    let assign_target = ast.name(&candidate.name);
    let assignment = ast.assign(vec![assign_target], vec![shifted]);

    let lower_for_zero = ast.name(&candidate.name);
    let zero = ast.num("0");
    let first = ast.bin(">=", lower_for_zero, zero);
    let lower_for_width = ast.name(&candidate.name);
    let width = clone_subtree(&mut ast, source, candidate.width);
    let second = ast.bin("<=", lower_for_width, width);
    let mut conditions = vec![first, second];
    conditions.extend(
        candidate
            .conditions
            .iter()
            .skip(2)
            .map(|condition| clone_subtree(&mut ast, source, *condition)),
    );
    let Node::Block(original_statements) = source.node(candidate.block) else {
        unreachable!()
    };
    let original_return = original_statements[candidate.statement];
    let Node::Return(original_expressions) = source.node(original_return) else {
        unreachable!()
    };
    let expression = build_and(&mut ast, conditions, source, original_expressions[0]);
    let replacement = ast.push(Node::Return(vec![expression]));
    let Node::Block(statements) = ast.node(candidate.block).clone() else {
        unreachable!()
    };
    let mut statements = statements;
    statements[candidate.statement] = replacement;
    statements.insert(candidate.statement, assignment);
    let Node::Bin(op, l, r) = source.node(without_parens(source, candidate.conditions[0])) else {
        unreachable!()
    };
    let lower = if op == ">=" { *r } else { *l };
    for name in [
        lower_for_subtraction,
        assign_target,
        lower_for_zero,
        lower_for_width,
    ] {
        ast.nodes
            .derive_from(name, &source.nodes, lower, "shifted-interval-binding");
    }
    super::origins::derive(
        &mut ast,
        shifted,
        source,
        &[candidate.point, lower],
        "interval-origin-subtraction",
    );
    ast.nodes
        .mark_synthetic(assignment, "interval-origin-storage");
    super::origins::derive(
        &mut ast,
        zero,
        source,
        &[candidate.point, lower],
        "interval-zero-bound",
    );
    ast.nodes.derive_from(
        first,
        &source.nodes,
        candidate.conditions[0],
        "interval-lower-bound",
    );
    ast.nodes.derive_from(
        second,
        &source.nodes,
        candidate.conditions[1],
        "interval-upper-bound",
    );
    ast.nodes.derive_from(
        replacement,
        &source.nodes,
        original_return,
        "shifted-interval-return",
    );
    ast.nodes.rewrite(
        candidate.block,
        Node::Block(statements),
        "interval-origin-shifting",
    );
    ast
}

fn shift_interval_origins_round(
    source: &Ast,
    res: &Resolution,
    analyzer: &EffectAnalyzer<'_>,
    root: NodeId,
    measure_renamed: bool,
    known_baseline: Option<usize>,
    considered: &mut usize,
) -> Option<(Ast, usize)> {
    let candidates = collect_candidates(source, root, res, analyzer);
    if candidates.is_empty() {
        return None;
    }
    let baseline = known_baseline.unwrap_or_else(|| {
        if measure_renamed {
            crate::scope_rename::measure_renamed_size_with_resolution(source, res, root)
        } else {
            measure_size(source, root)
        }
    });
    let tracking = source.nodes.tracks_origins();
    let trial_source = tracking.then(|| storm_lua_syntax::ast_utils::clone_without_origins(source));
    let eval_source = trial_source.as_ref().unwrap_or(source);
    let mut best_untracked: Option<(Ast, usize)> = None;
    let mut best_tracked: Option<(Candidate, usize)> = None;
    for candidate in candidates.into_iter().take(32) {
        *considered += 1;
        let transformed = apply_candidate(eval_source, &candidate);
        let size = measured(&transformed, root, measure_renamed);
        if tracking {
            if size < baseline && best_tracked.as_ref().is_none_or(|entry| size < entry.1) {
                best_tracked = Some((candidate, size));
            }
        } else if size < baseline && best_untracked.as_ref().is_none_or(|entry| size < entry.1) {
            best_untracked = Some((transformed, size));
        }
    }
    if tracking {
        best_tracked.map(|(winner, size)| (apply_candidate(source, &winner), size))
    } else {
        best_untracked
    }
}

pub(crate) fn shift_interval_origins_with_options_cached(
    cache: &crate::analysis_cache::AnalysisCache<'_>,
    aggressive: bool,
    measure_renamed: bool,
    max_rounds: usize,
) -> crate::analysis_cache::CachedPassOutcome {
    if !aggressive || max_rounds == 0 {
        return crate::analysis_cache::CachedPassOutcome::unchanged();
    }
    let source = cache.ast();
    let root = cache.root();
    let mut considered = 0usize;
    let Some((mut current, mut current_size)) = shift_interval_origins_round(
        source,
        cache.resolution(),
        cache.effects(),
        root,
        measure_renamed,
        None,
        &mut considered,
    ) else {
        return crate::analysis_cache::CachedPassOutcome::Unchanged {
            saved: Some(0),
            details: if considered == 0 {
                None
            } else {
                Some(vec![
                    "shifted=0".to_string(),
                    format!("considered={considered}"),
                ])
            },
        };
    };
    let original = measured(source, root, measure_renamed);
    let mut shifted = 1usize;
    for _ in 1..max_rounds {
        let res = resolve(&current, root);
        let analyzer = EffectAnalyzer::new(&current, &res, root, true);
        let Some((transformed, next_size)) = shift_interval_origins_round(
            &current,
            &res,
            &analyzer,
            root,
            measure_renamed,
            Some(current_size),
            &mut considered,
        ) else {
            break;
        };
        current = transformed;
        current_size = next_size;
        shifted += 1;
    }
    crate::analysis_cache::CachedPassOutcome::Replaced {
        ast: current,
        result: PassResult {
            root,
            saved: Some(original.saturating_sub(current_size) as u64),
            details: Some(vec![
                format!("shifted={shifted}"),
                format!("considered={considered}"),
            ]),
        },
    }
}

pub fn shift_interval_origins_with_options(
    ast: &mut Ast,
    root: NodeId,
    aggressive: bool,
    measure_renamed: bool,
    max_rounds: usize,
) -> PassResult {
    if !aggressive || max_rounds == 0 {
        return PassResult {
            root,
            saved: Some(0),
            details: None,
        };
    }
    let mut considered = 0usize;
    let res = resolve(ast, root);
    let analyzer = EffectAnalyzer::new(ast, &res, root, true);
    let Some((mut current, mut current_size)) = shift_interval_origins_round(
        ast,
        &res,
        &analyzer,
        root,
        measure_renamed,
        None,
        &mut considered,
    ) else {
        return PassResult {
            root,
            saved: Some(0),
            details: if considered == 0 {
                None
            } else {
                Some(vec![
                    "shifted=0".to_string(),
                    format!("considered={considered}"),
                ])
            },
        };
    };
    let original = measured(ast, root, measure_renamed);
    let mut shifted = 1usize;
    for _ in 1..max_rounds {
        let res = resolve(&current, root);
        let analyzer = EffectAnalyzer::new(&current, &res, root, true);
        let Some((transformed, next_size)) = shift_interval_origins_round(
            &current,
            &res,
            &analyzer,
            root,
            measure_renamed,
            Some(current_size),
            &mut considered,
        ) else {
            break;
        };
        current = transformed;
        current_size = next_size;
        shifted += 1;
    }
    *ast = current;
    PassResult {
        root,
        saved: Some(original.saturating_sub(current_size) as u64),
        details: Some(vec![
            format!("shifted={shifted}"),
            format!("considered={considered}"),
        ]),
    }
}

pub fn shift_interval_origins(ast: &mut Ast, root: NodeId) -> PassResult {
    shift_interval_origins_with_options(ast, root, true, true, 4)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::provenance_audit_support::parse_source;
    use crate::provenance_audit_support::Printer;

    fn output(source: &str) -> String {
        let (mut ast, root) = parse_source(source).expect("parse");
        let result = shift_interval_origins(&mut ast, root);
        Printer::new(&ast, false).output(result.root)
    }

    #[test]
    fn shifts_two_sided_interval_to_zero_origin() {
        let source = "function inside(lower,width)return input.getNumber(1)>=lower and input.getNumber(1)<=lower+width end";
        let out = output(source);
        assert!(out.contains("lower=input.getNumber(1)-lower"), "{out}");
        assert!(out.contains("return lower>=0 and lower<=width"), "{out}");
    }

    #[test]
    fn requires_exactly_two_parameter_uses() {
        let source = "function inside(lower,point,width)return point>=lower and point<=lower+width and lower>1 end";
        assert!(!output(source).contains("lower=point-lower"));
    }

    #[test]
    fn rejects_width_that_depends_on_lower() {
        let source =
            "function inside(lower,point)return point>=lower and point<=lower+(lower+1)end";
        assert!(!output(source).contains("lower=point-lower"));
    }

    #[test]
    fn rejects_string_large_int_cancellation_and_overflow_inputs() {
        for source in [
            r#"function inside(lower,width)return input.getNumber(1)>=lower and input.getNumber(1)<=lower+width end x=inside("5",10)"#,
            "function inside(lower,width)return input.getNumber(1)>=lower and input.getNumber(1)<=lower+width end x=inside(9007199254740993,0)",
            "function inside(lower,width)return input.getNumber(1)>=lower and input.getNumber(1)<=lower+width end x=inside(-1e16,1e16)",
            "function inside(lower,width)return input.getNumber(1)>=lower and input.getNumber(1)<=lower+width end x=inside(1e309,1)",
            "function inside(lower,width)return input.getNumber(1)*1e11*1e11>=lower and input.getNumber(1)*1e11*1e11<=lower+width end",
            r#"local inside=function(lower,width)return input.getNumber(1)>=lower and input.getNumber(1)<=lower+width end x=inside("5",10)"#,
            r#"function inside(lower,width)return input.getNumber(1)>=lower and input.getNumber(1)<=lower+width end local g=inside x=g("5",10)"#,
            "function inside(lower,width)return input.getNumber(1)>=lower and input.getNumber(1)<=lower+width end x=inside(-1e8*1e8,1e8*1e8)",
            "function inside(lower,width)return input.getNumber(1)>=lower and input.getNumber(1)<=lower+width end x=inside(.7,.3)",
            "function inside(lower,width)return input.getNumber(1)>=lower and input.getNumber(1)<=lower+width end x=inside(-10,10)",
        ] {
            let out = output(source);
            assert!(!out.contains("lower=input.getNumber(1)"), "{source} -> {out}");
        }
    }

    #[test]
    fn rejects_compound_width_outer_param_and_dynamic_env_bypass() {
        for source in [
            r#"function inside(lower,width)return input.getNumber(1)>=lower and input.getNumber(1)<=lower+(width+0)end x=inside(1,"5")"#,
            r#"function inside(lower,width)return input.getNumber(1)>=lower and input.getNumber(1)<=lower+(-width)end x=inside(1,"5")"#,
            r#"function inside(lower,w1,w2)return input.getNumber(1)>=lower and input.getNumber(1)<=lower+(w1+w2)end x=inside(1,2,"5")"#,
            "function inside(lower,w1,w2)return input.getNumber(1)>=lower and input.getNumber(1)<=lower+(w1*w2)end x=inside(1,1e8,1e8)",
            r#"function outer(width)local function inside(lower)return input.getNumber(1)>=lower and input.getNumber(1)<=lower+width end return inside(1)end x=outer("5")"#,
            r#"function inside(lower,width)return input.getNumber(1)>=lower and input.getNumber(1)<=lower+width end x=_G.inside("5",10)"#,
            r#"function inside(lower,width)return input.getNumber(1)>=lower and input.getNumber(1)<=lower+width end x=_ENV.inside(-1e16,1e16)"#,
            "function inside(lower,width)return input.getNumber(1)>=lower and input.getNumber(1)<=lower+width end local d=debug",
        ] {
            let out = output(source);
            assert!(!out.contains("lower=input.getNumber(1)"), "{source} -> {out}");
        }
    }
}
