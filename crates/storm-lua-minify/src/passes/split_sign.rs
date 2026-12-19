//! Split-sign recomposition elimination (`passes/algebraic-sequences.ts`).
//!
//! Two related rewrites are implemented:
//! - `p=math.max(x,0); x=math.min(x,0); x=p+x` is removed when the old `p`
//!   value cannot be observed later, because the sequence recomposes `x`.
//! - `math.max(x,0)^2*k-math.min(x,0)^2*k` becomes `x*math.abs(x)*k`
//!   when the replacement is shorter.

use crate::analysis_cache::{AnalysisCache, CachedPassOutcome};
use crate::pass::PassResult;
use storm_lua_analysis::effects::{ast_same, EffectAnalyzer};
use storm_lua_analysis::resolver::{resolve, BindingId, Resolution};
use storm_lua_syntax::ast::{Ast, Node, NodeId};
use storm_lua_syntax::numeric::num_val;
use storm_lua_syntax::size::{measure_expr, measure_size};

#[derive(Clone, Copy)]
struct SignedPart {
    target: BindingId,
    value: NodeId,
}

#[derive(Clone, Copy)]
struct SquaredPart {
    value: NodeId,
    factor: Option<NodeId>,
}

fn zero(ast: &Ast, node: NodeId) -> bool {
    matches!(ast.node(node), Node::Num(raw) if num_val(raw) == 0.0)
}

fn node_bid(res: &Resolution, node: NodeId) -> Option<BindingId> {
    res.node_bid.get(node as usize).copied().flatten()
}

fn statement_target_and_expression(
    ast: &Ast,
    res: &Resolution,
    statement: NodeId,
) -> Option<(BindingId, NodeId)> {
    match ast.node(statement) {
        Node::Assign(vs, es)
            if vs.len() == 1 && es.len() == 1 && matches!(ast.node(vs[0]), Node::Name(_)) =>
        {
            Some((node_bid(res, vs[0])?, es[0]))
        }
        Node::Local(names, es) if names.len() == 1 && es.len() == 1 => {
            let bids = res.node_bids.get(statement as usize)?;
            (bids.len() == 1).then_some((bids[0], es[0]))
        }
        _ => None,
    }
}

fn call_operation(
    ast: &Ast,
    analyzer: &EffectAnalyzer<'_>,
    node: NodeId,
    operation: &str,
) -> Option<NodeId> {
    let Node::Call(function, arguments, _) = ast.node(node) else {
        return None;
    };
    if arguments.len() != 2
        || analyzer.resolve_builtin_reference(*function).as_deref()
            != Some(&format!("math.{operation}"))
    {
        return None;
    }
    if zero(ast, arguments[0]) {
        Some(arguments[1])
    } else if zero(ast, arguments[1]) {
        Some(arguments[0])
    } else {
        None
    }
}

fn signed_part(
    ast: &Ast,
    res: &Resolution,
    analyzer: &EffectAnalyzer<'_>,
    statement: NodeId,
    operation: &str,
) -> Option<SignedPart> {
    let (target, expression) = statement_target_and_expression(ast, res, statement)?;
    let value = call_operation(ast, analyzer, expression, operation)?;
    Some(SignedPart { target, value })
}

fn definitely_writes(ast: &Ast, res: &Resolution, node: NodeId, bid: BindingId) -> bool {
    match ast.node(node) {
        Node::Assign(targets, _) => targets.iter().any(|target| {
            matches!(ast.node(*target), Node::Name(_)) && node_bid(res, *target) == Some(bid)
        }),
        Node::Block(statements) => statements
            .iter()
            .any(|statement| definitely_writes(ast, res, *statement, bid)),
        Node::If(arms, Some(else_block)) => {
            arms.iter()
                .all(|arm| definitely_writes(ast, res, arm.body, bid))
                && definitely_writes(ast, res, *else_block, bid)
        }
        _ => false,
    }
}

fn old_value_is_read(ast: &Ast, res: &Resolution, statements: &[NodeId], bid: BindingId) -> bool {
    for statement in statements {
        let mut read = false;
        storm_lua_syntax::ast_utils::walk(ast, *statement, &mut |node| {
            if !read
                && matches!(ast.node(node), Node::Name(_))
                && node_bid(res, node) == Some(bid)
                && !res.node_write.get(node as usize).copied().unwrap_or(false)
            {
                read = true;
            }
        });
        if read {
            return true;
        }
        if definitely_writes(ast, res, *statement, bid) {
            return false;
        }
    }
    false
}

fn captured_in_nested_function(ast: &Ast, res: &Resolution, node: NodeId, bid: BindingId) -> bool {
    let mut captured = false;
    storm_lua_syntax::ast_utils::walk(ast, node, &mut |child| {
        if matches!(ast.node(child), Node::Function(..)) {
            storm_lua_syntax::ast_utils::walk(ast, child, &mut |reference| {
                captured |= matches!(ast.node(reference), Node::Name(_))
                    && node_bid(res, reference) == Some(bid);
            });
        }
    });
    captured
}

fn transform_blocks_node(
    target: &mut Ast,
    source: &Ast,
    res: &Resolution,
    analyzer: &EffectAnalyzer<'_>,
    node: NodeId,
    eliminated: &mut usize,
) -> NodeId {
    if matches!(source.node(node), Node::Block(_)) {
        return transform_block(target, source, res, analyzer, node, eliminated);
    }
    let original = source.node(node).clone();
    let (mapped, changed) = storm_lua_syntax::ast_utils::map_children(&original, &mut |child| {
        transform_blocks_node(target, source, res, analyzer, child, eliminated)
    });
    if changed {
        target
            .nodes
            .rewrite(node, mapped, "split-sign-recomposition-elimination");
    }
    node
}

fn transform_block(
    target: &mut Ast,
    source: &Ast,
    res: &Resolution,
    analyzer: &EffectAnalyzer<'_>,
    block: NodeId,
    eliminated: &mut usize,
) -> NodeId {
    let Node::Block(statements) = source.node(block).clone() else {
        unreachable!("transform_block requires a block")
    };
    let nested = statements
        .into_iter()
        .map(|statement| {
            transform_blocks_node(target, source, res, analyzer, statement, eliminated)
        })
        .collect::<Vec<_>>();
    let mut output = Vec::with_capacity(nested.len());
    let mut index = 0usize;
    while index < nested.len() {
        if index + 2 < nested.len() {
            let first = nested[index];
            let second = nested[index + 1];
            let third = nested[index + 2];
            let positive = signed_part(target, res, analyzer, first, "max");
            let negative = signed_part(target, res, analyzer, second, "min");
            if let (Some(positive), Some(negative)) = (positive, negative) {
                let negative_value_is_target = matches!(target.node(negative.value), Node::Name(_))
                    && node_bid(res, negative.value) == Some(negative.target);
                let recomposes = match target.node(third) {
                    Node::Assign(targets, expressions)
                        if targets.len() == 1
                            && expressions.len() == 1
                            && matches!(target.node(targets[0]), Node::Name(_))
                            && node_bid(res, targets[0]) == Some(negative.target) =>
                    {
                        match target.node(expressions[0]) {
                            Node::Bin(op, left, right) if op == "+" => {
                                let term_bid = |term: NodeId| {
                                    matches!(target.node(term), Node::Name(_))
                                        .then(|| node_bid(res, term))
                                        .flatten()
                                };
                                let left_bid = term_bid(*left);
                                let right_bid = term_bid(*right);
                                [left_bid, right_bid].contains(&Some(positive.target))
                                    && [left_bid, right_bid].contains(&Some(negative.target))
                            }
                            _ => false,
                        }
                    }
                    _ => false,
                };
                if positive.target != negative.target
                    && negative_value_is_target
                    && ast_same(target, positive.value, negative.value)
                    && recomposes
                    && res
                        .binding(positive.target)
                        .decl_node
                        .is_some_and(|declaration| nested.contains(&declaration))
                    && res.binding(positive.target).kind
                        == storm_lua_analysis::resolver::BindingKind::Local
                    && !captured_in_nested_function(source, res, block, positive.target)
                    && !old_value_is_read(target, res, &nested[index + 3..], positive.target)
                {
                    *eliminated += 1;
                    index += 3;
                    continue;
                }
            }
        }
        output.push(nested[index]);
        index += 1;
    }
    target.nodes.rewrite(
        block,
        Node::Block(output),
        "split-sign-recomposition-elimination",
    );
    block
}

fn squared_part(
    ast: &Ast,
    analyzer: &EffectAnalyzer<'_>,
    node: NodeId,
    operation: &str,
) -> Option<SquaredPart> {
    let (power, factor) = match ast.node(node) {
        Node::Bin(op, left, right) if op == "*" => {
            if matches!(ast.node(*left), Node::Bin(power_op, _, _) if power_op == "^") {
                (*left, Some(*right))
            } else if matches!(ast.node(*right), Node::Bin(power_op, _, _) if power_op == "^") {
                (*right, Some(*left))
            } else {
                return None;
            }
        }
        Node::Bin(op, _, _) if op == "^" => (node, None),
        _ => return None,
    };
    let Node::Bin(_, base, exponent) = ast.node(power) else {
        return None;
    };
    if !matches!(ast.node(*exponent), Node::Num(raw) if num_val(raw) == 2.0) {
        return None;
    }
    let value = call_operation(ast, analyzer, *base, operation)?;
    Some(SquaredPart { value, factor })
}

fn expression_size(ast: &Ast, node: NodeId) -> usize {
    measure_expr(ast, node)
}

#[expect(
    clippy::too_many_arguments,
    reason = "The recursive rewrite needs both effect and numeric proofs from the source AST"
)]
fn transform_squares_node(
    target: &mut Ast,
    source: &Ast,
    analyzer: &EffectAnalyzer<'_>,
    proof: &super::numeric_proof::NumericProof<'_>,
    node: NodeId,
    aggressive: bool,
    abs_alias: Option<&str>,
    squared: &mut usize,
) -> NodeId {
    let original = source.node(node).clone();
    let (mapped, changed) = storm_lua_syntax::ast_utils::map_children(&original, &mut |child| {
        transform_squares_node(
            target, source, analyzer, proof, child, aggressive, abs_alias, squared,
        )
    });
    if changed {
        target
            .nodes
            .rewrite(node, mapped, "split-sign-recomposition-elimination");
    }
    if !aggressive {
        return node;
    }
    let Node::Bin(op, left, right) = target.node(node).clone() else {
        return node;
    };
    if op != "-" {
        return node;
    }
    let Some(positive) = squared_part(target, analyzer, left, "max") else {
        return node;
    };
    let Some(negative) = squared_part(target, analyzer, right, "min") else {
        return node;
    };
    if !ast_same(target, positive.value, negative.value)
        || positive.factor.is_some() != negative.factor.is_some()
        || positive
            .factor
            .zip(negative.factor)
            .is_some_and(|(a, b)| !ast_same(target, a, b))
    {
        return node;
    }

    if !analyzer.is_movable(positive.value)
        || positive
            .factor
            .is_some_and(|factor| !analyzer.is_movable(factor))
    {
        return node;
    }
    let Some(number) = proof.value(positive.value) else {
        return node;
    };
    let generated_start = target.nodes.len();
    let value = if matches!(number, super::numeric_proof::Number::Integer(_)) {
        let one = target.num("1.0");
        target.bin("*", positive.value, one)
    } else {
        positive.value
    };
    let abs_function = if let Some(alias) = abs_alias {
        target.name(alias)
    } else {
        let math = target.name("math");
        let key = target.str("\"abs\"");
        target.index(math, key, true)
    };
    let abs_call = target.call(abs_function, vec![value], None);
    let mut replacement = target.bin("*", value, abs_call);
    if let Some(factor) = positive.factor {
        replacement = target.bin("*", replacement, factor);
    }
    if target.nodes.tracks_origins() {
        for id in generated_start..target.nodes.len() {
            super::origins::derive(
                target,
                id as NodeId,
                source,
                &[node],
                "split-sign-square-recomposition",
            );
        }
    }
    if expression_size(target, replacement) >= expression_size(target, node) {
        return node;
    }
    *squared += 1;
    replacement
}

/// Necessary condition for the squares stage to rewrite anything.
///
/// Every successful `squared_part` in the transform traces back to a `^`
/// node in the stage input whose exponent is the number 2 and whose base
/// is a `math.max` (left operand) or `math.min` (right operand) call.
/// The transform's replacements contain no `^` nodes, so a part exposed
/// only through an earlier replacement is still an original `^` node
/// (the extracted value or factor of the inner pattern), and resolving
/// the base call reads only nodes the transform never rewrites. If
/// either operation lacks such a node, `squared_part` can never succeed
/// and the stage provably rewrites nothing.
fn squared_rewrite_possible(ast: &Ast, analyzer: &EffectAnalyzer<'_>, root: NodeId) -> bool {
    let mut has_max = false;
    let mut has_min = false;
    storm_lua_syntax::ast_utils::walk(ast, root, &mut |node| {
        if has_max && has_min {
            return;
        }
        if let Node::Bin(op, base, exponent) = ast.node(node) {
            if op == "^" && matches!(ast.node(*exponent), Node::Num(raw) if num_val(raw) == 2.0) {
                if !has_max && call_operation(ast, analyzer, *base, "max").is_some() {
                    has_max = true;
                }
                if !has_min && call_operation(ast, analyzer, *base, "min").is_some() {
                    has_min = true;
                }
            }
        }
    });
    has_max && has_min
}

/// Necessary-condition gate for the whole pass, checked on the input
/// before any resolution or analysis runs.
///
/// Both stages can rewrite only through a successful `call_operation`
/// for `"max"` and for `"min"`: the blocks stage eliminates solely on
/// the `(Some, Some)` pair in `transform_block`, and the squares stage
/// is itself gated on `squared_rewrite_possible`, which needs both
/// operations. `call_operation` succeeds only when the analyzer
/// resolves the callee to `"math.max"` / `"math.min"`, so if no node
/// in the chunk resolves to either text, `eliminated` stays 0, the
/// squares gate stays false, and the pass returns its input untouched.
///
/// Resolution (`EffectAnalyzer::builtin_reference`) builds a dotted
/// text only from a binding's proven alias (for a bare `Name`) or from
/// an `Index` chain whose final member is the decoded value of a
/// literal `Str` key. If any node resolved to `"math.max"`, then
/// either that node is itself an `Index` whose `Str` key decodes to
/// `"max"`, or some binding holds the alias `"math.max"`. Aliases are
/// seeded only with plain API-root names (no dots) and propagated by
/// the root-block fixpoint only from a `Name` (whose binding already
/// holds the alias, so the first holder cannot arise this way) or from
/// an `Index(Name, Str)` right-hand side, whose text splits as
/// `base.member` -- so the first `"math.max"` alias also traces back
/// to an `Index` whose `Str` key decodes to `"max"` in this same AST.
/// The same holds for `"min"`. Computed keys never resolve (the
/// resolver requires `Node::Str` keys), and `_ENV`-mediated spellings
/// keep their base as a prefix (e.g. `"_ENV.math.max"`), never the
/// bare text. A chunk with no `Index` node whose `Str` key decodes to
/// `"max"` or `"min"` therefore provably resolves nothing, and
/// skipping the resolver, the analyzer, both transforms, and the
/// squares gate walk is indistinguishable from running them: the
/// analyzer and resolver operate on a clone, and the untouched-input
/// result (`saved` 0, `eliminated=0`, `squared=0`) is reproduced
/// exactly.
fn split_sign_pattern_present(ast: &Ast, root: NodeId) -> bool {
    let mut present = false;
    storm_lua_syntax::ast_utils::walk(ast, root, &mut |node| {
        if present {
            return;
        }
        if let Node::Index(_, key, _) = ast.node(node) {
            if let Node::Str(raw) = ast.node(*key) {
                if matches!(
                    storm_lua_syntax::numeric::decode_lua_string(raw).as_deref(),
                    Some("max") | Some("min")
                ) {
                    present = true;
                }
            }
        }
    });
    present
}

fn eliminate_split_sign_with_analysis(
    source: &Ast,
    resolution: &Resolution,
    analyzer: &EffectAnalyzer<'_>,
    root: NodeId,
    aggressive: bool,
) -> CachedPassOutcome {
    let mut after_blocks = storm_lua_syntax::ast_utils::inherit_ast(source);
    after_blocks.nodes = source.nodes.clone();
    let mut eliminated = 0usize;
    transform_blocks_node(
        &mut after_blocks,
        source,
        resolution,
        analyzer,
        root,
        &mut eliminated,
    );

    if !aggressive || !squared_rewrite_possible(&after_blocks, analyzer, root) {
        let details = Some(vec![
            format!("eliminated={eliminated}"),
            "squared=0".to_string(),
        ]);
        if eliminated == 0 {
            return CachedPassOutcome::Unchanged {
                saved: Some(0),
                details,
            };
        }
        let original_size = measure_size(source, root);
        let after_size = measure_size(&after_blocks, root);
        return CachedPassOutcome::Replaced {
            ast: after_blocks,
            result: PassResult {
                root,
                saved: Some(original_size.saturating_sub(after_size) as u64),
                details,
            },
        };
    }

    let mut abs_alias: Option<String> = None;
    storm_lua_syntax::ast_utils::walk(source, root, &mut |node| {
        if let Node::Name(symbol) = source.node(node) {
            if analyzer.resolve_builtin_reference(node).as_deref() == Some("math.abs") {
                let name = source.strings.get(*symbol);
                if abs_alias
                    .as_ref()
                    .is_none_or(|best| name.len() < best.len())
                {
                    abs_alias = Some(name.to_string());
                }
            }
        }
    });

    let mut candidate = storm_lua_syntax::ast_utils::inherit_ast(&after_blocks);
    candidate.nodes = after_blocks.nodes.clone();
    let mut squared = 0usize;
    let candidate_root = transform_squares_node(
        &mut candidate,
        &after_blocks,
        analyzer,
        &super::numeric_proof::NumericProof::new(&after_blocks, resolution, analyzer, root),
        root,
        aggressive,
        abs_alias.as_deref(),
        &mut squared,
    );
    let details = Some(vec![
        format!("eliminated={eliminated}"),
        format!("squared={squared}"),
    ]);
    if eliminated == 0
        && squared == 0
        && candidate_root == root
        && candidate.nodes.len() == source.nodes.len()
        && candidate.nodes.generation() == source.nodes.generation()
    {
        return CachedPassOutcome::Unchanged {
            saved: Some(0),
            details,
        };
    }
    let original_size = measure_size(source, root);
    let after_size = measure_size(&candidate, candidate_root);
    CachedPassOutcome::Replaced {
        ast: candidate,
        result: PassResult {
            root: candidate_root,
            saved: Some(original_size.saturating_sub(after_size) as u64),
            details,
        },
    }
}

pub(crate) fn eliminate_split_sign_recomposition_cached(
    cache: &AnalysisCache<'_>,
    aggressive: bool,
) -> CachedPassOutcome {
    let source = cache.ast();
    let root = cache.root();
    if !split_sign_pattern_present(source, root) {
        return CachedPassOutcome::Unchanged {
            saved: Some(0),
            details: Some(vec!["eliminated=0".to_string(), "squared=0".to_string()]),
        };
    }
    eliminate_split_sign_with_analysis(
        source,
        cache.resolution(),
        cache.effects(),
        root,
        aggressive,
    )
}

pub fn eliminate_split_sign_recomposition(
    ast: &mut Ast,
    root: NodeId,
    aggressive: bool,
) -> PassResult {
    if !split_sign_pattern_present(ast, root) {
        return PassResult {
            root,
            saved: Some(0),
            details: Some(vec!["eliminated=0".to_string(), "squared=0".to_string()]),
        };
    }
    let resolution = resolve(ast, root);
    let analyzer = EffectAnalyzer::new(ast, &resolution, root, true);
    match eliminate_split_sign_with_analysis(ast, &resolution, &analyzer, root, aggressive) {
        CachedPassOutcome::Replaced { ast: out, result } => {
            ast.nodes = out.nodes;
            ast.strings = out.strings;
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

    fn output(source: &str, aggressive: bool) -> String {
        let (mut ast, root) = parse_source(source).expect("parse");
        let result = eliminate_split_sign_recomposition(&mut ast, root, aggressive);
        Printer::new(&ast, false).output(result.root)
    }

    #[test]
    fn removes_split_and_recomposition_sequence() {
        let source = "function onTick()local x=input.getNumber(1)local p=math.max(x,0)x=math.min(x,0)x=p+x output.setNumber(1,x)end";
        assert_eq!(
            output(source, true),
            "function onTick()local x=input.getNumber(1)output.setNumber(1,x)end"
        );
    }

    #[test]
    fn keeps_sequence_when_positive_part_is_read_later() {
        let source =
            "x=input.getNumber(1)p=math.max(x,0)x=math.min(x,0)x=p+x output.setNumber(1,p)";
        assert!(output(source, true).contains("p=math.max"));
    }

    #[test]
    fn rewrites_squared_split_parts_through_abs() {
        let source = "x=input.getNumber(1)y=math.max(x,0)^2*3-math.min(x,0)^2*3";
        assert_eq!(
            output(source, true),
            "x=input.getNumber(1)y=x*math.abs(x)*3"
        );
    }

    #[test]
    fn lone_squared_part_is_not_rewritten() {
        let source = "x=input.getNumber(1)y=math.max(x,0)^2*3";
        assert!(output(source, true).contains("math.max(x,0)^2*3"));
    }

    #[test]
    fn squared_rewrite_requires_aggressive_mode() {
        let source = "x=input.getNumber(1)y=math.max(x,0)^2*3-math.min(x,0)^2*3";
        assert!(output(source, false).contains("math.max"));
    }

    fn pattern_of(source: &str) -> bool {
        let (ast, root) = parse_source(source).expect("parse");
        split_sign_pattern_present(&ast, root)
    }

    #[test]
    fn pattern_gate_detects_literal_member_spellings() {
        // Direct, bracket, escaped, alias-mediated and nested spellings
        // all contain an Index node whose Str key decodes to max/min.
        for source in [
            "x=math.max(1,2)",
            "x=math.min(1,2)",
            "x=math[\"max\"](1,2)",
            "x=math[\"m\\97x\"](1,2)",
            "f=math.max x=f(1,2)",
            "g=math h=g.max x=h(1,2)",
            "local m=math x=m.max(1,2)",
            "x=_ENV.math.max(1,2)",
            "local t={} t.max=math.max x=t.max(1,2)",
            "function onTick() p=math.max(x,0) end",
        ] {
            assert!(pattern_of(source), "pattern missing in {source}");
        }
    }

    #[test]
    fn pattern_gate_absent_without_literal_member() {
        for source in [
            "x=math.floor(1.5)",
            "local k=\"ma\"..\"x\" x=math[k](1,2)",
            "x=math.maximize(1,2)",
            "x=math[\"maximize\"](1,2)",
            "local max=5 x=max+1",
            "x=math.abs(-1)",
            "s=\"max\" output.setString(1,s)",
            "local t={max=3}",
            "x=input.getNumber(1) output.setNumber(1,x)",
        ] {
            assert!(!pattern_of(source), "unexpected pattern in {source}");
        }
    }

    #[test]
    fn resolution_to_max_or_min_implies_pattern() {
        // Resolver audit, empirical side: across direct, aliased,
        // shadowed, dynamic and _ENV-mediated spellings, whenever the
        // analyzer resolves any node to "math.max" / "math.min", the
        // syntactic pattern must be present in the same AST.
        let sources = [
            "x=math.max(1,2)",
            "x=math.min(1,2)",
            "x=math[\"max\"](1,2)",
            "x=math[\"m\\97x\"](1,2)",
            "f=math.max x=f(1,2)",
            "f=math.min x=f(1,2)",
            "g=math h=g.max x=h(1,2)",
            "g=math.max h=g x=h(1,2)",
            "local m=math x=m.max(1,2)",
            "x=_ENV.math.max(1,2)",
            "local t={} t.max=math.max x=t.max(1,2)",
            "function onTick() p=math.max(x,0) end",
            "x=math.floor(1.5)",
            "local k=\"ma\"..\"x\" x=math[k](1,2)",
            "x=math.maximize(1,2)",
            "local math={max=function(a,b) return a end} x=math.max(1,2)",
            "math={} x=math.max(1,2)",
            "local max=math.max x=max(1,2)",
            "x=math.abs(-1)",
            "local t={max=3} x=t.max",
        ];
        for source in sources {
            let (ast, root) = parse_source(source).expect("parse");
            let resolution = resolve(&ast, root);
            let analyzer = EffectAnalyzer::new(&ast, &resolution, root, true);
            let mut resolved = false;
            storm_lua_syntax::ast_utils::walk(&ast, root, &mut |node| {
                if matches!(
                    analyzer.resolve_builtin_reference(node).as_deref(),
                    Some("math.max") | Some("math.min")
                ) {
                    resolved = true;
                }
            });
            if resolved {
                assert!(
                    split_sign_pattern_present(&ast, root),
                    "resolution without pattern in {source}"
                );
            }
        }
    }

    #[test]
    fn rewrites_through_root_assign_aliases() {
        // The analyzer proves single-write root aliases, so both stages
        // fire through them; the gate must not suppress these (the
        // pattern is present at the alias definition sites).
        let source = "f=math.max g=math.min function onTick()local x=input.getNumber(1)local p=f(x,0)x=g(x,0)x=p+x output.setNumber(1,x)end";
        assert_eq!(
            output(source, true),
            "f=math.max g=math.min function onTick()local x=input.getNumber(1)output.setNumber(1,x)end"
        );
        let source = "f=math.max g=math.min x=input.getNumber(1)y=f(x,0)^2*3-g(x,0)^2*3";
        assert_eq!(
            output(source, true),
            "f=math.max g=math.min x=input.getNumber(1)y=x*math.abs(x)*3"
        );
    }

    #[test]
    fn local_root_alias_is_not_resolved() {
        // Locals are never aliased by the analyzer, so nothing fires;
        // the output must stay exactly the input.
        let source = "local m=math function onTick()local x=input.getNumber(1)local p=m.max(x,0)x=m.min(x,0)x=p+x output.setNumber(1,x)end";
        assert_eq!(output(source, true), source);
    }
}
