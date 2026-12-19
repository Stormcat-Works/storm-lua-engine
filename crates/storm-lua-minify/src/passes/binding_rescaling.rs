//! Binding unit rescaling (`passes/binding-rescaling.ts`).
//!
//! A one-write finite numeric binding can be stored divided by an integer
//! factor. Reads are compensated by multiplication, while matching quotient
//! sites lose the division entirely. Exact bit/index/for/pack routes disable
//! the transformation.

use std::collections::HashMap;

use crate::analysis_cache::{AnalysisCache, CachedPassOutcome};
use crate::pass::PassResult;
use crate::scope_rename::measure_renamed_size;
use storm_lua_analysis::effects::EffectAnalyzer;
use storm_lua_analysis::resolver::{resolve, BindingId, Resolution};
use storm_lua_syntax::ast::{Ast, Node, NodeId};
use storm_lua_syntax::numeric::{num_val, short_num};
use storm_lua_syntax::size::measure_size;

const EXACT_BINARY: &[&str] = &["&", "|", "~", "<<", ">>"];

#[derive(Clone)]
struct Initializer {
    statement: NodeId,
    expression_index: usize,
    bid: BindingId,
    name: String,
    value: f64,
}

#[derive(Clone)]
struct Candidate {
    initializer: Initializer,
    divisor: f64,
    divisor_expression: NodeId,
    estimate: usize,
}

fn measured(ast: &Ast, root: NodeId, measure_renamed: bool) -> usize {
    if measure_renamed {
        measure_renamed_size(ast, root)
    } else {
        measure_size(ast, root)
    }
}

fn count_bid(ast: &Ast, res: &Resolution, node: NodeId, bid: BindingId) -> usize {
    let mut count = usize::from(
        matches!(ast.node(node), Node::Name(_))
            && res.node_bid.get(node as usize).copied().flatten() == Some(bid),
    );
    storm_lua_analysis::resolver::for_each_child(ast, node, &mut |child| {
        count += count_bid(ast, res, child, bid);
    });
    count
}

fn direct_product_factor(ast: &Ast, res: &Resolution, node: NodeId, bid: BindingId) -> bool {
    let Node::Bin(op, left, right) = ast.node(node) else {
        return false;
    };
    op == "*"
        && ((matches!(ast.node(*left), Node::Name(_))
            && res.node_bid.get(*left as usize).copied().flatten() == Some(bid))
            || (matches!(ast.node(*right), Node::Name(_))
                && res.node_bid.get(*right as usize).copied().flatten() == Some(bid)))
}

fn exact_use(
    ast: &Ast,
    res: &Resolution,
    analyzer: &EffectAnalyzer<'_>,
    node: NodeId,
    bid: BindingId,
    exact: bool,
) -> bool {
    if matches!(ast.node(node), Node::Name(_)) {
        return res.node_bid.get(node as usize).copied().flatten() == Some(bid) && exact;
    }
    let exact_call = if let Node::Call(function, _, _) = ast.node(node) {
        matches!(
            analyzer.resolve_builtin_reference(*function).as_deref(),
            Some("string.pack" | "string.unpack" | "math.type" | "tostring")
        )
    } else {
        false
    };
    let mut found = false;
    storm_lua_syntax::ast_utils::for_each_child_key(ast, node, &mut |key, child| {
        if found || (matches!(ast.node(node), Node::Assign(..)) && key == "vs") {
            return;
        }
        let child_exact = exact
            || exact_call
            || matches!(ast.node(node), Node::Bin(op, _, _) if EXACT_BINARY.contains(&op.as_str()))
            || (matches!(ast.node(node), Node::Fornum(..)) && matches!(key, "a" | "b" | "c"))
            || (matches!(ast.node(node), Node::Index(..)) && key == "key");
        found = exact_use(ast, res, analyzer, child, bid, child_exact);
    });
    found
}

fn chunk_observes_number_subtype(ast: &Ast, node: NodeId) -> bool {
    match ast.node(node) {
        Node::Bin(op, _, _) if op == ".." => return true,
        Node::Call(_, _, Some(method)) if ast.strings.get(*method) == "format" => return true,
        Node::Name(sym) => {
            if matches!(
                ast.strings.get(*sym),
                "tostring" | "print" | "setmetatable" | "_G" | "_ENV" | "debug" | "math" | "string"
            ) {
                return true;
            }
            return false;
        }
        Node::Index(obj, key, _) => {
            if let (Node::Name(obj_sym), Node::Str(raw)) = (ast.node(*obj), ast.node(*key)) {
                let base = ast.strings.get(*obj_sym);
                let field = storm_lua_syntax::numeric::decode_lua_string(raw);
                if base == "math" {
                    return field.as_deref() == Some("type");
                }
                if base == "string" {
                    return field.as_deref() == Some("format");
                }
            }
        }
        _ => {}
    }
    let mut found = false;
    storm_lua_analysis::resolver::for_each_child(ast, node, &mut |child| {
        if !found && chunk_observes_number_subtype(ast, child) {
            found = true;
        }
    });
    found
}

fn contains_bid_read(ast: &Ast, res: &Resolution, node: NodeId, bid: BindingId) -> bool {
    let mut found = false;
    storm_lua_syntax::ast_utils::walk(ast, node, &mut |n| {
        if !found
            && matches!(ast.node(n), Node::Name(_))
            && !res.node_write.get(n as usize).copied().unwrap_or(false)
            && res.node_bid.get(n as usize).copied().flatten() == Some(bid)
        {
            found = true;
        }
    });
    found
}

fn contains_goto(ast: &Ast, node: NodeId) -> bool {
    let mut found = false;
    storm_lua_syntax::ast_utils::walk(ast, node, &mut |n| {
        if matches!(ast.node(n), Node::Goto(_)) {
            found = true;
        }
    });
    found
}

/// Require the single-write `Assign` to be an unconditional top-level statement in
/// `root` (not inside `if`/loop/nested function), with no `goto` before it and no
/// read of `bid` before it (including in its own RHS).
fn assign_dominates_all_reads(
    ast: &Ast,
    res: &Resolution,
    root: NodeId,
    stmt: NodeId,
    bid: BindingId,
) -> bool {
    let Node::Block(top_stmts) = ast.node(root) else {
        return false;
    };
    let Some(decl_idx) = top_stmts.iter().position(|&s| s == stmt) else {
        return false;
    };
    for &s in &top_stmts[..decl_idx] {
        if contains_goto(ast, s) || contains_bid_read(ast, res, s, bid) {
            return false;
        }
    }
    if let Node::Assign(targets, expressions) = ast.node(stmt) {
        if expressions
            .iter()
            .any(|&expr| contains_bid_read(ast, res, expr, bid))
            || targets
                .iter()
                .any(|&target| contains_bid_read(ast, res, target, bid))
        {
            return false;
        }
    }
    true
}

fn uses_floor_or_mod_on_bid(ast: &Ast, res: &Resolution, root: NodeId, bid: BindingId) -> bool {
    let mut found = false;
    storm_lua_syntax::ast_utils::walk(ast, root, &mut |node| {
        if found {
            return;
        }
        if let Node::Bin(op, left, right) = ast.node(node) {
            if matches!(op.as_str(), "//" | "%")
                && (count_bid(ast, res, *left, bid) > 0 || count_bid(ast, res, *right, bid) > 0)
            {
                found = true;
            }
        }
    });
    found
}

fn scaled_name(ast: &mut Ast, candidate: &Candidate) -> NodeId {
    ast.name(&candidate.initializer.name)
}

fn divisor_node(ast: &mut Ast, candidate: &Candidate) -> NodeId {
    ast.num(&short_num(candidate.divisor))
}

fn compensated_name(ast: &mut Ast, candidate: &Candidate) -> NodeId {
    let name = scaled_name(ast, candidate);
    let divisor = divisor_node(ast, candidate);
    ast.bin("*", name, divisor)
}

fn rewrite_numerator(
    target: &mut Ast,
    source: &Ast,
    res: &Resolution,
    node: NodeId,
    candidate: &Candidate,
) -> NodeId {
    if matches!(source.node(node), Node::Name(_))
        && res.node_bid.get(node as usize).copied().flatten() == Some(candidate.initializer.bid)
    {
        let name = scaled_name(target, candidate);
        target
            .nodes
            .derive_from(name, &source.nodes, node, "rescaled-name");
        return name;
    }
    if count_bid(source, res, node, candidate.initializer.bid) == 0 {
        return rewrite_node(target, source, res, node, candidate, false);
    }
    let original = source.node(node).clone();
    let (mapped, _) = storm_lua_syntax::ast_utils::map_children(&original, &mut |child| {
        rewrite_numerator(target, source, res, child, candidate)
    });
    let copy = target.push(mapped);
    target
        .nodes
        .derive_from(copy, &source.nodes, node, "binding-unit-rescaling");
    copy
}

fn rewrite_node(
    target: &mut Ast,
    source: &Ast,
    res: &Resolution,
    node: NodeId,
    candidate: &Candidate,
    assignment_target: bool,
) -> NodeId {
    if !assignment_target
        && matches!(source.node(node), Node::Name(_))
        && res.node_bid.get(node as usize).copied().flatten() == Some(candidate.initializer.bid)
    {
        let first = target.nodes.len();
        let compensated = compensated_name(target, candidate);
        if source.nodes.tracks_origins() {
            for id in first..target.nodes.len() {
                let id = id as NodeId;
                let original = if matches!(target.node(id), Node::Num(_)) {
                    candidate.divisor_expression
                } else {
                    node
                };
                target
                    .nodes
                    .derive_from(id, &source.nodes, original, "rescaled-read-compensation");
            }
        }
        return compensated;
    }
    if let Node::Bin(op, left, right) = source.node(node) {
        if op == "/" {
            if let Node::Num(raw) = source.node(*right) {
                if num_val(raw) == candidate.divisor
                    && count_bid(source, res, *left, candidate.initializer.bid) == 1
                    && ((matches!(source.node(*left), Node::Name(_))
                        && res.node_bid.get(*left as usize).copied().flatten()
                            == Some(candidate.initializer.bid))
                        || direct_product_factor(source, res, *left, candidate.initializer.bid))
                {
                    let result = rewrite_numerator(target, source, res, *left, candidate);
                    target.nodes.relate_from(
                        result,
                        &source.nodes,
                        node,
                        "rescaled-quotient-elision",
                    );
                    return result;
                }
            }
        }
    }
    if let Node::Assign(targets, expressions) = source.node(node).clone() {
        let targets = targets
            .into_iter()
            .map(|child| rewrite_node(target, source, res, child, candidate, true))
            .collect::<Vec<_>>();
        let mut expressions = expressions
            .into_iter()
            .map(|child| rewrite_node(target, source, res, child, candidate, false))
            .collect::<Vec<_>>();
        if node == candidate.initializer.statement {
            let value = target.num(&short_num(candidate.initializer.value / candidate.divisor));
            let Node::Assign(_, originals) = source.node(node) else {
                unreachable!()
            };
            let original = originals[candidate.initializer.expression_index];
            if source.nodes.has_origin(original)
                && source.nodes.has_origin(candidate.divisor_expression)
            {
                target
                    .nodes
                    .derive_from(value, &source.nodes, original, "rescaled-initializer");
                target.nodes.relate_from(
                    value,
                    &source.nodes,
                    candidate.divisor_expression,
                    "rescaled-initializer",
                );
            }
            expressions[candidate.initializer.expression_index] = value;
        }
        let copy = target.push(Node::Assign(targets, expressions));
        target
            .nodes
            .derive_from(copy, &source.nodes, node, "binding-unit-rescaling");
        return copy;
    }
    let original = source.node(node).clone();
    let (mapped, _) = storm_lua_syntax::ast_utils::map_children(&original, &mut |child| {
        rewrite_node(target, source, res, child, candidate, false)
    });
    let copy = target.push(mapped);
    target
        .nodes
        .derive_from(copy, &source.nodes, node, "binding-unit-rescaling");
    copy
}

fn apply_candidate(
    source: &Ast,
    root: NodeId,
    res: &Resolution,
    candidate: &Candidate,
) -> (Ast, NodeId) {
    let mut target = storm_lua_syntax::ast_utils::inherit_ast(source);
    let root = rewrite_node(&mut target, source, res, root, candidate, false);
    (target, root)
}

fn rescale_round(
    source: &Ast,
    current_root: NodeId,
    res: &Resolution,
    analyzer: &EffectAnalyzer<'_>,
    measure_renamed: bool,
    considered: &mut usize,
) -> Option<(Ast, NodeId)> {
    // ⚡ Bolt: Cache a flat vector of AST nodes directly with a single traversal (`walk`)
    // to avoid repeatedly running a full recursive tree traversal during write counting,
    // initializer discovery, and per-initializer divisor scans, significantly reducing
    // recursive calls and AST walk overhead.
    let mut ast_nodes = Vec::new();
    storm_lua_syntax::ast_utils::walk(source, current_root, &mut |node| {
        ast_nodes.push(node);
    });

    let mut writes = vec![0u32; res.bindings.len()];
    for &node in &ast_nodes {
        if matches!(source.node(node), Node::Name(_))
            && res.node_write.get(node as usize).copied().unwrap_or(false)
        {
            if let Some(bid) = res.node_bid.get(node as usize).copied().flatten() {
                writes[bid as usize] += 1;
            }
        }
    }
    let mut initializers = Vec::new();
    for &node in &ast_nodes {
        let Node::Assign(targets, expressions) = source.node(node) else {
            continue;
        };
        for index in 0..targets.len() {
            let Some(target) = targets.get(index) else {
                continue;
            };
            let Some(expression) = expressions.get(index) else {
                continue;
            };
            if !matches!(source.node(*target), Node::Name(_)) {
                continue;
            }
            let Node::Num(raw) = source.node(*expression) else {
                continue;
            };
            let Some(bid) = res.node_bid.get(*target as usize).copied().flatten() else {
                continue;
            };
            if let Some(iv) = storm_lua_syntax::numeric::integer_literal_value(raw) {
                if iv.unsigned_abs() > (1u64 << 53) || (iv as f64) as i64 != iv {
                    continue;
                }
            }
            let value = num_val(raw);
            let binding = res.binding(bid);
            if binding.fixed
                || !value.is_finite()
                || value == 0.0
                || writes.get(bid as usize).copied().unwrap_or(0) != 1
                || !assign_dominates_all_reads(source, res, current_root, node, bid)
            {
                continue;
            }
            initializers.push(Initializer {
                statement: node,
                expression_index: index,
                bid,
                name: source.strings.get(binding.name).to_string(),
                value,
            });
        }
    }

    let mut candidates = Vec::new();
    for initializer in initializers {
        if exact_use(source, res, analyzer, current_root, initializer.bid, false) {
            continue;
        }
        let mut divisors = HashMap::<u64, (f64, usize, NodeId)>::new();
        for &node in &ast_nodes {
            let Node::Bin(op, left, right) = source.node(node) else {
                continue;
            };
            if op != "/"
                || count_bid(source, res, *left, initializer.bid) != 1
                || !((matches!(source.node(*left), Node::Name(_))
                    && res.node_bid.get(*left as usize).copied().flatten()
                        == Some(initializer.bid))
                    || direct_product_factor(source, res, *left, initializer.bid))
            {
                continue;
            }
            let Node::Num(raw) = source.node(*right) else {
                continue;
            };
            if let Some(dv) = storm_lua_syntax::numeric::integer_literal_value(raw) {
                if dv.unsigned_abs() > (1u64 << 53) || (dv as f64) as i64 != dv {
                    continue;
                }
            }
            let divisor = num_val(raw);
            if !divisor.is_finite() || divisor.fract() != 0.0 || divisor.abs() < 2.0 {
                continue;
            }
            let scaled = initializer.value / divisor;
            if !scaled.is_finite()
                || (scaled * divisor) != initializer.value
                || (num_val(&short_num(scaled)) * divisor) != initializer.value
            {
                continue;
            }
            if scaled.fract() != 0.0
                && uses_floor_or_mod_on_bid(source, res, current_root, initializer.bid)
            {
                continue;
            }
            let entry = divisors
                .entry(divisor.to_bits())
                .or_insert((divisor, 0usize, *right));
            entry.1 += 1;
        }
        for (_, (divisor, removable, divisor_expression)) in divisors {
            candidates.push(Candidate {
                initializer: initializer.clone(),
                divisor,
                divisor_expression,
                estimate: removable * (short_num(divisor).len() + 1),
            });
        }
    }
    if candidates.is_empty() {
        return None;
    }
    candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.estimate));
    let baseline = if measure_renamed {
        crate::scope_rename::measure_renamed_size_with_resolution(source, res, current_root)
    } else {
        measure_size(source, current_root)
    };
    let tracking = source.nodes.tracks_origins();
    let trial_source = tracking.then(|| storm_lua_syntax::ast_utils::clone_without_origins(source));
    let eval_source = trial_source.as_ref().unwrap_or(source);
    let mut best_untracked: Option<(Ast, NodeId, usize)> = None;
    let mut best_tracked: Option<(Candidate, usize)> = None;
    for candidate in candidates.into_iter().take(32) {
        *considered += 1;
        let (transformed, transformed_root) =
            apply_candidate(eval_source, current_root, res, &candidate);
        let size = measured(&transformed, transformed_root, measure_renamed);
        if tracking {
            if size < baseline && best_tracked.as_ref().is_none_or(|entry| size < entry.1) {
                best_tracked = Some((candidate, size));
            }
        } else if size < baseline && best_untracked.as_ref().is_none_or(|entry| size < entry.2) {
            best_untracked = Some((transformed, transformed_root, size));
        }
    }

    if tracking {
        best_tracked.map(|(winner, _)| apply_candidate(source, current_root, res, &winner))
    } else {
        best_untracked.map(|(transformed, transformed_root, _)| (transformed, transformed_root))
    }
}

pub(crate) fn rescale_bindings_with_options_cached(
    cache: &AnalysisCache<'_>,
    aggressive: bool,
    measure_renamed: bool,
    max_rounds: usize,
) -> CachedPassOutcome {
    if !aggressive || max_rounds == 0 || chunk_observes_number_subtype(cache.ast(), cache.root()) {
        return CachedPassOutcome::unchanged();
    }
    let source = cache.ast();
    let root = cache.root();
    let mut considered = 0usize;
    let Some((mut current_ast, mut current_root)) = rescale_round(
        source,
        root,
        cache.resolution(),
        cache.effects(),
        measure_renamed,
        &mut considered,
    ) else {
        let details = if considered == 0 {
            None
        } else {
            Some(vec![
                "rescaled=0".to_string(),
                format!("considered={considered}"),
            ])
        };
        return CachedPassOutcome::Unchanged {
            saved: Some(0),
            details,
        };
    };
    let original = measured(source, root, measure_renamed);
    let mut rescaled = 1usize;
    for _ in 1..max_rounds {
        let res = resolve(&current_ast, current_root);
        let analyzer = EffectAnalyzer::new(&current_ast, &res, current_root, true);
        let Some((next_ast, next_root)) = rescale_round(
            &current_ast,
            current_root,
            &res,
            &analyzer,
            measure_renamed,
            &mut considered,
        ) else {
            break;
        };
        current_ast = next_ast;
        current_root = next_root;
        rescaled += 1;
    }
    let after = measured(&current_ast, current_root, measure_renamed);
    CachedPassOutcome::Replaced {
        ast: current_ast,
        result: PassResult {
            root: current_root,
            saved: Some(original.saturating_sub(after) as u64),
            details: Some(vec![
                format!("rescaled={rescaled}"),
                format!("considered={considered}"),
            ]),
        },
    }
}

pub fn rescale_bindings_with_options(
    ast: &mut Ast,
    root: NodeId,
    aggressive: bool,
    measure_renamed: bool,
    max_rounds: usize,
) -> PassResult {
    if !aggressive || max_rounds == 0 || chunk_observes_number_subtype(ast, root) {
        return PassResult {
            root,
            saved: Some(0),
            details: None,
        };
    }
    let mut current_root = root;
    let mut rescaled = 0usize;
    let mut considered = 0usize;
    let mut original: Option<usize> = None;
    for _ in 0..max_rounds {
        let res = resolve(ast, current_root);
        let analyzer = EffectAnalyzer::new(ast, &res, current_root, true);
        let Some((transformed, transformed_root)) = rescale_round(
            ast,
            current_root,
            &res,
            &analyzer,
            measure_renamed,
            &mut considered,
        ) else {
            break;
        };
        if original.is_none() {
            original = Some(measured(ast, root, measure_renamed));
        }
        *ast = transformed;
        current_root = transformed_root;
        rescaled += 1;
    }
    let saved = match original {
        Some(orig) => orig.saturating_sub(measured(ast, current_root, measure_renamed)) as u64,
        None => 0,
    };
    PassResult {
        root: current_root,
        saved: Some(saved),
        details: if rescaled == 0 && considered == 0 {
            None
        } else {
            Some(vec![
                format!("rescaled={rescaled}"),
                format!("considered={considered}"),
            ])
        },
    }
}
pub fn rescale_bindings(ast: &mut Ast, root: NodeId) -> PassResult {
    rescale_bindings_with_options(ast, root, true, true, 4)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::provenance_audit_support::parse_source;
    use crate::provenance_audit_support::Printer;

    fn output(source: &str) -> String {
        let (mut ast, root) = parse_source(source).expect("parse");
        let result = rescale_bindings(&mut ast, root);
        Printer::new(&ast, false).output(result.root)
    }

    #[test]
    fn stores_binding_in_divided_units() {
        let source = "size=192 function onTick()x=input.getNumber(1)output.setNumber(1,(size/2+x*size/2)//1)output.setNumber(2,size)end";
        let out = output(source);
        assert!(out.contains("size=96"), "{out}");
        assert!(!out.contains("size/2"), "{out}");
        assert!(out.contains("size*2"), "{out}");
    }

    #[test]
    fn rejects_bit_exact_route() {
        let source = "size=192 function onTick()output.setNumber(1,(size/2)&255)end";
        assert!(!output(source).contains("size=96"));
    }

    #[test]
    fn requires_single_write_initializer() {
        let source = "size=192 size=96 output.setNumber(1,size/2)";
        assert!(!output(source).contains("size=48"));
    }

    #[test]
    fn rejects_non_dominating_assign_in_branch_or_after_read() {
        let conditional = "if cond then size=192 end function onTick()x=input.getNumber(1)output.setNumber(1,size/2+x*size/2)output.setNumber(2,size/2)end";
        assert!(!output(conditional).contains("size=96"));

        let earlier_read = "prev=size size=192 function onTick()x=input.getNumber(1)output.setNumber(1,size/2+x*size/2)output.setNumber(2,size/2)end";
        assert!(!output(earlier_read).contains("size=96"));
    }

    #[test]
    fn rejects_inexact_roundtrip_and_subtype_observation() {
        // 1/49 * 49 != 1 in IEEE 754
        let inexact =
            "v=1 function onTick()output.setNumber(1,v/49+v/49+v/49+v/49)output.setNumber(2,v)end";
        assert!(output(inexact).contains("v=1"), "{}", output(inexact));

        // math.type / tostring can observe float vs integer subtype changes
        let with_math_type = "size=192 function onTick()x=input.getNumber(1)output.setNumber(1,size/2+x*size/2)t=math.type(size/2)end";
        assert!(output(with_math_type).contains("size=192"));

        let with_tostring = "size=192 function onTick()x=input.getNumber(1)output.setNumber(1,size/2+x*size/2)s=tostring(size/2)end";
        assert!(output(with_tostring).contains("size=192"));

        // Concat, string.format, aliased math, and _G/_ENV/debug also observe subtype/global
        for src in [
            "size=192 function onTick()x=input.getNumber(1)output.setNumber(1,size/2+x*size/2)s=''..(size/2)end",
            "size=192 function onTick()x=input.getNumber(1)output.setNumber(1,size/2+x*size/2)s=string.format('%s',size/2)end",
            "local m=math size=192 function onTick()x=input.getNumber(1)output.setNumber(1,size/2+x*size/2)t=m.type(size/2)end",
            "size=192 function onTick()x=input.getNumber(1)output.setNumber(1,size/2+x*size/2)v=_G.size end",
            "size=192 function onTick()x=input.getNumber(1)output.setNumber(1,size/2+x*size/2)s=('%s'):format(size/2)end",
            "size=192 function onTick()x=input.getNumber(1)output.setNumber(1,size/2+x*size/2)print(size/2)end",
        ] {
            assert!(output(src).contains("size=192"), "{src} -> {}", output(src));
        }

        // 64-bit integer literal > 2^53 must not lose precision through f64
        let large_int = "v=9007199254740993 function onTick()output.setNumber(1,v/2+v/2+v/2)output.setNumber(2,v)end";
        assert!(
            output(large_int).contains("9007199254740993"),
            "{}",
            output(large_int)
        );

        // LHS target sub-expression reading `size` before assignment completes
        let lhs_read = "t[size],size=1,192 function onTick()x=input.getNumber(1)output.setNumber(1,size/2+x*size/2)output.setNumber(2,size/2)end";
        assert!(output(lhs_read).contains("192"), "{}", output(lhs_read));
    }
}
