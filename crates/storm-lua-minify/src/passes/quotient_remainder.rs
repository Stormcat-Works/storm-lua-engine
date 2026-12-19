//! Quotient/remainder fusion (`passes/misc.ts::fuseQuotientRemainder`).
//!
//! Rewrites adjacent statements of the form
//! `r=x%d; x=(x-r)/d` into `r=x%d; x=x//d`. Nested blocks are processed
//! before their parent block, matching TypeScript `mapBlocks` order. The
//! transformed tree is accepted only when its compact byte size decreases.

use crate::analysis_cache::{AnalysisCache, CachedPassOutcome};
use crate::pass::PassResult;
use storm_lua_analysis::effects::ast_same;
use storm_lua_analysis::resolver::{resolve, BindingId, Resolution};
use storm_lua_syntax::ast::{Ast, Node, NodeId};
use storm_lua_syntax::size::measure_size;

fn unparen(ast: &Ast, mut id: NodeId) -> NodeId {
    while let Node::Paren(inner) = ast.node(id) {
        id = *inner;
    }
    id
}

fn node_bid(res: &Resolution, id: NodeId) -> Option<BindingId> {
    res.node_bid.get(id as usize).copied().flatten()
}

fn first_assignment(ast: &Ast, res: &Resolution, statement: NodeId) -> Option<(BindingId, NodeId)> {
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

fn matching_pair(
    ast: &Ast,
    res: &Resolution,
    first: NodeId,
    second: NodeId,
) -> Option<(NodeId, NodeId, NodeId)> {
    let (remainder_bid, first_expression) = first_assignment(ast, res, first)?;
    let Node::Assign(second_targets, second_expressions) = ast.node(second) else {
        return None;
    };
    if second_targets.len() != 1
        || second_expressions.len() != 1
        || !matches!(ast.node(second_targets[0]), Node::Name(_))
    {
        return None;
    }
    let source_bid = node_bid(res, second_targets[0])?;
    if source_bid == remainder_bid {
        return None;
    }

    let modulo = unparen(ast, first_expression);
    let quotient = unparen(ast, second_expressions[0]);
    let Node::Bin(modulo_op, modulo_lhs, modulo_rhs) = ast.node(modulo) else {
        return None;
    };
    if modulo_op != "%"
        || !matches!(ast.node(*modulo_lhs), Node::Name(_))
        || node_bid(res, *modulo_lhs) != Some(source_bid)
        || !matches!(ast.node(*modulo_rhs), Node::Num(_))
    {
        return None;
    }

    let Node::Bin(quotient_op, quotient_lhs, quotient_rhs) = ast.node(quotient) else {
        return None;
    };
    if quotient_op != "/" || !ast_same(ast, *modulo_rhs, *quotient_rhs) {
        return None;
    }
    let subtraction = unparen(ast, *quotient_lhs);
    let Node::Bin(subtraction_op, subtraction_lhs, subtraction_rhs) = ast.node(subtraction) else {
        return None;
    };
    if subtraction_op != "-"
        || !matches!(ast.node(*subtraction_lhs), Node::Name(_))
        || node_bid(res, *subtraction_lhs) != Some(source_bid)
        || !matches!(ast.node(*subtraction_rhs), Node::Name(_))
        || node_bid(res, *subtraction_rhs) != Some(remainder_bid)
    {
        return None;
    }

    // A nonnegative, exactly represented integer remains in this range after
    // repeated division. This proof excludes MIN subtraction overflow and
    // float remainder/cancellation rounding. Unknown operands stay unchanged.
    let binding = res.binding(source_bid);
    let declaration = binding.decl_node?;
    let Node::Local(_, values) = ast.node(declaration) else {
        return None;
    };
    let index = res.node_bids[declaration as usize]
        .iter()
        .position(|bid| *bid == source_bid)?;
    let Node::Num(initial) = ast.node(*values.get(index)?) else {
        return None;
    };
    let Node::Num(divisor) = ast.node(*modulo_rhs) else {
        return None;
    };
    let initial = storm_lua_syntax::numeric::integer_literal_value(initial)?;
    let divisor = storm_lua_syntax::numeric::integer_literal_value(divisor)?;
    if !(0..=9_007_199_254_740_992).contains(&initial)
        || !(1..=9_007_199_254_740_992).contains(&divisor)
        || res.binding_write_counts[source_bid as usize] != 1
    {
        return None;
    }
    Some((second_targets[0], *modulo_lhs, *modulo_rhs))
}

fn transform_node(ast: &mut Ast, res: &Resolution, id: NodeId, fused: &mut usize) -> NodeId {
    if matches!(ast.node(id), Node::Block(_)) {
        return transform_block(ast, res, id, fused);
    }
    let node = ast.node(id).clone();
    let (mapped, changed) = storm_lua_syntax::ast_utils::map_children(&node, &mut |child| {
        transform_node(ast, res, child, fused)
    });
    if changed {
        ast.nodes.rewrite(id, mapped, "quotient-remainder-fusion");
    }
    id
}

fn transform_block(ast: &mut Ast, res: &Resolution, block_id: NodeId, fused: &mut usize) -> NodeId {
    let Node::Block(statements) = ast.node(block_id).clone() else {
        unreachable!("transform_block requires a block")
    };
    let nested = statements
        .into_iter()
        .map(|statement| transform_node(ast, res, statement, fused))
        .collect::<Vec<_>>();
    let mut output = Vec::with_capacity(nested.len());
    let mut index = 0usize;
    while index < nested.len() {
        let first = nested[index];
        if let Some(&second) = nested.get(index + 1) {
            if let Some((target, source, divisor)) = matching_pair(ast, res, first, second) {
                let floor_division = ast.bin("//", source, divisor);
                let Node::Assign(_, expressions) = ast.node(second) else {
                    unreachable!()
                };
                let original_expression = expressions[0];
                super::origins::within(
                    ast,
                    floor_division,
                    &[original_expression, source, divisor],
                    "quotient-remainder-fusion",
                );
                ast.nodes
                    .relate_within(floor_division, first, "quotient-remainder-fusion");
                let replacement = ast.assign(vec![target], vec![floor_division]);
                super::origins::within(ast, replacement, &[second], "quotient-remainder-fusion");
                output.push(first);
                output.push(replacement);
                *fused += 1;
                index += 2;
                continue;
            }
        }
        output.push(first);
        index += 1;
    }
    ast.nodes
        .rewrite(block_id, Node::Block(output), "quotient-remainder-fusion");
    block_id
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

fn fuse_quotient_remainder_with_resolution(
    source: &Ast,
    resolution: &Resolution,
    root: NodeId,
) -> CachedPassOutcome {
    let mut candidate = storm_lua_syntax::ast_utils::inherit_ast(source);
    candidate.nodes = source.nodes.clone();
    let mut fused = 0usize;
    transform_node(&mut candidate, resolution, root, &mut fused);
    if fused == 0 {
        return CachedPassOutcome::Unchanged {
            saved: Some(0),
            details: Some(Vec::new()),
        };
    }
    let original_size = measure_size(source, root);
    let candidate_size = measure_size(&candidate, root);
    let details = Some(vec![format!("fused={fused}")]);
    if candidate_size < original_size {
        CachedPassOutcome::Replaced {
            ast: candidate,
            result: PassResult {
                root,
                saved: Some((original_size - candidate_size) as u64),
                details,
            },
        }
    } else {
        CachedPassOutcome::Unchanged {
            saved: Some(0),
            details,
        }
    }
}

pub(crate) fn fuse_quotient_remainder_with_options_cached(
    cache: &AnalysisCache<'_>,
    aggressive: bool,
) -> CachedPassOutcome {
    let source = cache.ast();
    let root = cache.root();
    if !aggressive || chunk_observes_number_subtype(source, root) {
        return CachedPassOutcome::Unchanged {
            saved: Some(0),
            details: Some(Vec::new()),
        };
    }
    fuse_quotient_remainder_with_resolution(source, cache.resolution(), root)
}

pub fn fuse_quotient_remainder_with_options(
    ast: &mut Ast,
    root: NodeId,
    aggressive: bool,
) -> PassResult {
    if !aggressive || chunk_observes_number_subtype(ast, root) {
        return PassResult {
            root,
            saved: Some(0),
            details: Some(Vec::new()),
        };
    }
    let resolution = resolve(ast, root);
    match fuse_quotient_remainder_with_resolution(ast, &resolution, root) {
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

pub fn fuse_quotient_remainder(ast: &mut Ast, root: NodeId) -> PassResult {
    fuse_quotient_remainder_with_options(ast, root, true)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::provenance_audit_support::parse_source;
    use crate::provenance_audit_support::Printer;

    fn output(source: &str) -> String {
        let (mut ast, root) = parse_source(source).expect("parse");
        let result = fuse_quotient_remainder(&mut ast, root);
        Printer::new(&ast, false).output(result.root)
    }

    #[test]
    fn fuses_adjacent_quotient_and_remainder() {
        assert_eq!(
            output("local x=12345 r=x%10\nx=(x-r)/10"),
            "local x=12345 r=x%10 x=x//10"
        );
    }

    #[test]
    fn supports_local_remainder_binding() {
        assert_eq!(
            output("local x=12345 local r=x%16\nx=(x-r)/16"),
            "local x=12345 local r=x%16 x=x//16"
        );
    }

    #[test]
    fn requires_same_literal_divisor() {
        assert_eq!(output("r=x%10\nx=(x-r)/8"), "r=x%10 x=(x-r)/8");
    }

    #[test]
    fn requires_adjacent_statements() {
        assert_eq!(output("r=x%10\ny=1\nx=(x-r)/10"), "r=x%10 y=1 x=(x-r)/10");
    }

    #[test]
    fn safe_mode_does_not_fuse_quotient_remainder() {
        let (mut ast, root) = parse_source("r=x%10\nx=(x-r)/10").expect("parse");
        let result = fuse_quotient_remainder_with_options(&mut ast, root, false);
        assert_eq!(
            Printer::new(&ast, false).output(result.root),
            "r=x%10 x=(x-r)/10"
        );
    }

    #[test]
    fn skips_when_subtype_or_metatable_observable() {
        for source in [
            "local x=12345 r=x%10 x=(x-r)/10 t=math.type(x)",
            "local x=12345 r=x%10 x=(x-r)/10 s=tostring(x)",
            "local x=12345 r=x%10 x=(x-r)/10 m=setmetatable({}, {})",
            "local x=12345 r=x%10 x=(x-r)/10 s=''..x",
            "local x=12345 r=x%10 x=(x-r)/10 s=string.format('%s',x)",
            "local m=math local x=12345 r=x%10 x=(x-r)/10 t=m.type(x)",
            "local x=12345 r=x%10 x=(x-r)/10 g=_G",
            "local x=12345 r=x%10 x=(x-r)/10 s=('%s'):format(x)",
            "local x=12345 r=x%10 x=(x-r)/10 print(x)",
        ] {
            assert!(
                output(source).contains("x=(x-r)/10"),
                "should not fuse: {source} -> {}",
                output(source)
            );
        }
    }

    #[test]
    fn exact_mode_disables_quotient_remainder_fusion() {
        let toggles = crate::config::resolve_pass_toggles(
            &crate::pass_ids::PassToggles::new(),
            crate::config::NumericMode::Exact,
        );
        assert!(!crate::config::pass_enabled(
            &toggles,
            "quotient-remainder-fusion"
        ));
        let options = crate::config::CompileOptions {
            numeric_mode: crate::config::NumericMode::Exact,
            ..Default::default()
        };
        let compiled = crate::search::compile_code(
            "local x=12345 local r=x%10 x=(x-r)/10 return x*0x4000000000000000>0",
            &options,
        )
        .expect("compile");
        assert!(!compiled.code.contains("//"), "{}", compiled.code);
    }
}
