//! Conditional call/assignment/return lowering (`passes/conditionals.ts`).

use crate::analysis_cache::{AnalysisCache, CachedPassOutcome};
use crate::pass::PassResult;
use storm_lua_analysis::effects::{ast_same, EffectAnalyzer};
use storm_lua_analysis::resolver::{resolve, BindingKind, Resolution};
use storm_lua_syntax::ast::{Ast, Node, NodeId};
use storm_lua_syntax::size::{measure_size, measure_stmt};

/// Whether user-defined metamethods could exist in this chunk, meaning unary
/// or binary operators (`+`, `-`, `#`, `~`, `..`, etc.) may return `false`/`nil`.
fn may_have_metamethods(ast: &Ast) -> bool {
    ast.strings.contains("setmetatable")
        || ast.strings.contains("debug")
        || ast.strings.contains("_ENV")
        || ast.strings.contains("_G")
}

fn definitely_truthy(ast: &Ast, expression: NodeId, analyzer: &EffectAnalyzer<'_>) -> bool {
    let value = match ast.node(expression) {
        Node::Paren(inner) => *inner,
        _ => expression,
    };
    match ast.node(value) {
        Node::Num(_) | Node::Str(_) | Node::Table(_) | Node::Function(..) => true,
        Node::Bool(value) => *value,
        Node::Un(op, _) => !may_have_metamethods(ast) && matches!(op.as_str(), "-" | "#" | "~"),
        Node::Bin(op, _, _) => {
            !may_have_metamethods(ast)
                && matches!(
                    op.as_str(),
                    "+" | "-" | "*" | "/" | "//" | "%" | "^" | "&" | "|" | "~" | "<<" | ">>" | ".."
                )
        }
        Node::Call(function, args, _) => {
            match analyzer.resolve_builtin_reference(*function).as_deref() {
                // v0.5.0 (`E1`): wrong argument count returns 0 values (`nil`), which is falsy.
                Some("input.getNumber" | "property.getNumber") => {
                    args.len() == 1 && !matches!(ast.node(args[0]), Node::Call(..) | Node::Vararg)
                }
                // In Lua 5.3, 1-arg `math.min(x)` / `math.max(x)` returns `x`
                // unchanged (e.g. `math.min(false) == false`); 2-arg calls whose
                // second arg is a Call/Vararg may expand to 0 values (leaving 1 arg).
                Some("math.max" | "math.min") => {
                    args.len() >= 3
                        || (args.len() == 2
                            && !matches!(ast.node(args[1]), Node::Call(..) | Node::Vararg))
                }
                Some(
                    "math.abs" | "math.floor" | "math.sin" | "math.cos" | "math.tan" | "math.atan"
                    | "math.sqrt" | "string.format",
                ) => true,
                _ => false,
            }
        }
        _ => false,
    }
}

/// Boolean-valued ternary specialization. This is the same shape
/// `boolean_coercion` in literal_folding handles before conditional
/// lowering runs: `c and true or false` evaluates `c` exactly once,
/// adjusts it to one value, and returns a boolean, so it is exactly
/// `not not c`. Conditional lowering runs after constant folding, so
/// ternaries it creates with boolean branches would otherwise keep the
/// longer form. The `(false, true)` pair is deliberately NOT handled:
/// `c and false or true` is constant `true` (the `and`/`or` idiom
/// requires a truthy `yes` value), and lowering never generates it for
/// a false `yes` value (see the `definitely_truthy` guards).
fn bool_ternary(ast: &mut Ast, condition: NodeId, yes: NodeId, no: NodeId) -> Option<NodeId> {
    let yes_value = match ast.node(peel_parens(ast, yes)) {
        Node::Bool(value) => *value,
        _ => return None,
    };
    let no_value = match ast.node(peel_parens(ast, no)) {
        Node::Bool(value) => *value,
        _ => return None,
    };
    if !yes_value || no_value {
        return None;
    }
    let once = ast.un("not", condition);
    Some(ast.un("not", once))
}

fn logical_ternary(ast: &mut Ast, condition: NodeId, yes: NodeId, no: NodeId) -> NodeId {
    if let Some(coerced) = bool_ternary(ast, condition, yes, no) {
        return coerced;
    }
    let conjunction = ast.bin("and", condition, yes);
    ast.bin("or", conjunction, no)
}

struct ConditionalBranches {
    condition: NodeId,
    yes: Option<NodeId>,
    no: Option<NodeId>,
    has_else: bool,
}

fn single_statement(ast: &Ast, block: Option<NodeId>) -> Option<NodeId> {
    let block = block?;
    let Node::Block(statements) = ast.node(block) else {
        return None;
    };
    if statements.len() == 1 {
        Some(statements[0])
    } else {
        None
    }
}

fn extract_branches(ast: &Ast, statement: NodeId) -> Option<ConditionalBranches> {
    let Node::If(arms, else_block) = ast.node(statement) else {
        return None;
    };
    if arms.len() != 1 {
        return None;
    }
    Some(ConditionalBranches {
        condition: arms[0].cond,
        yes: single_statement(ast, Some(arms[0].body)),
        no: single_statement(ast, *else_block),
        has_else: else_block.is_some(),
    })
}

/// Whether `decl_node` is an unconditional top-level statement in `root` that
/// executes before `statement` (or `statement` lives inside a top-level function
/// definition and `decl_node` is an unconditional top-level statement).
fn has_dynamic_env_access(ast: &Ast, root: NodeId) -> bool {
    let mut found = false;
    storm_lua_syntax::ast_utils::walk(ast, root, &mut |n| {
        if let Node::Name(sym) = ast.node(n) {
            if matches!(ast.strings.get(*sym), "_G" | "_ENV") {
                found = true;
            }
        }
    });
    found
}

fn has_call_or_return_outside_fn(ast: &Ast, node: NodeId) -> bool {
    match ast.node(node) {
        Node::Function(..) => return false,
        Node::Call(..) | Node::Callstat(_) | Node::Return(_) => return true,
        _ => {}
    }
    let mut found = false;
    storm_lua_analysis::resolver::for_each_child(ast, node, &mut |child| {
        if !found && has_call_or_return_outside_fn(ast, child) {
            found = true;
        }
    });
    found
}

fn unconditionally_defined_global(
    ast: &Ast,
    root: NodeId,
    decl_node: NodeId,
    statement: NodeId,
) -> bool {
    if has_dynamic_env_access(ast, root) {
        return false;
    }
    let Node::Block(top_stmts) = ast.node(root) else {
        return false;
    };
    let Some(decl_idx) = top_stmts.iter().position(|&s| s == decl_node) else {
        // Declared inside a conditional/loop/nested function — may be nil at runtime.
        return false;
    };
    // A goto before `decl_idx` could jump past `decl_node`.
    for &s in &top_stmts[..decl_idx] {
        let mut has_goto = false;
        storm_lua_syntax::ast_utils::walk(ast, s, &mut |n| {
            if matches!(ast.node(n), Node::Goto(_)) {
                has_goto = true;
            }
        });
        if has_goto {
            return false;
        }
    }
    // Find which top-level statement contains `statement`.
    let enclosing_idx = top_stmts.iter().position(|&s| {
        if s == statement {
            return true;
        }
        let mut found = false;
        storm_lua_syntax::ast_utils::walk(ast, s, &mut |n| {
            if n == statement {
                found = true;
            }
        });
        found
    });
    match enclosing_idx {
        Some(idx) if idx > decl_idx => true,
        Some(idx) if idx < decl_idx => {
            matches!(
                ast.node(top_stmts[idx]),
                Node::Funcstat(..) | Node::Localfunc(..)
            ) && !top_stmts[..decl_idx]
                .iter()
                .any(|&s| has_call_or_return_outside_fn(ast, s))
        }
        Some(idx) => matches!(
            ast.node(top_stmts[idx]),
            Node::Funcstat(..) | Node::Localfunc(..)
        ),
        None => false,
    }
}

fn known_callable(
    ast: &Ast,
    res: &Resolution,
    analyzer: &EffectAnalyzer<'_>,
    root: NodeId,
    function: NodeId,
    statement: NodeId,
) -> bool {
    if matches!(ast.node(function), Node::Name(_)) {
        if let Some(bid) = res.node_bid.get(function as usize).copied().flatten() {
            let binding = res.binding(bid);
            if binding.function_node.is_some() {
                let writes = res
                    .binding_write_counts
                    .get(bid as usize)
                    .copied()
                    .unwrap_or(0);
                let immutable_func = match binding.kind {
                    BindingKind::Localfunc => writes == 0,
                    BindingKind::Global => {
                        writes == 1
                            && binding.decl_node.is_some_and(|decl| {
                                unconditionally_defined_global(ast, root, decl, statement)
                            })
                    }
                    _ => false,
                };
                if immutable_func {
                    return true;
                }
            }
        }
    }
    analyzer.resolve_builtin_reference(function).is_some()
}

fn lower_different_functions_same_args(
    ast: &mut Ast,
    condition: NodeId,
    yes_function: NodeId,
    yes_args: &[NodeId],
    no_function: NodeId,
    no_args: &[NodeId],
) -> Option<NodeId> {
    if !yes_args
        .iter()
        .zip(no_args)
        .all(|(yes, no)| ast_same(ast, *yes, *no))
    {
        return None;
    }
    let selected = logical_ternary(ast, condition, yes_function, no_function);
    let parenthesized = ast.paren(selected);
    let call = ast.call(parenthesized, yes_args.to_vec(), None);
    Some(ast.callstat(call))
}

fn lower_same_function_different_args(
    ast: &mut Ast,
    condition: NodeId,
    function: NodeId,
    yes_args: &[NodeId],
    no_args: &[NodeId],
    analyzer: &EffectAnalyzer<'_>,
) -> Option<NodeId> {
    let condition_reads = analyzer.effects_for_expr(condition).reads;
    let differing = yes_args
        .iter()
        .zip(no_args)
        .enumerate()
        .filter_map(|(index, (yes, no))| (!ast_same(ast, *yes, *no)).then_some(index))
        .collect::<Vec<_>>();
    if differing.len() != 1 {
        return None;
    }
    let index = differing[0];
    // Lowering `if c then f(1) else f(p()) end` into `f(c and 1 or p())`
    // wraps the final argument inside `and`/`or`, truncating multi-value
    // `Call`/`Vararg` results to a single value.
    if index + 1 == yes_args.len()
        && (matches!(ast.node(yes_args[index]), Node::Call(..) | Node::Vararg)
            || matches!(ast.node(no_args[index]), Node::Call(..) | Node::Vararg))
    {
        return None;
    }
    // In the original form the condition is evaluated before *any* call
    // argument.  In the lowered form it is embedded in an argument, so an
    // earlier argument must not be able to invalidate a value read by the
    // condition (and an unknown call is conservatively considered capable of
    // doing so).
    if yes_args.iter().any(|argument| {
        let effect = analyzer.effects_for_expr(*argument);
        effect.calls
            || effect.ordered
            || effect
                .writes
                .iter()
                .any(|written| condition_reads.contains(written))
    }) {
        return None;
    }
    if !definitely_truthy(ast, yes_args[index], analyzer) {
        return None;
    }
    let mut args = yes_args.to_vec();
    args[index] = logical_ternary(ast, condition, yes_args[index], no_args[index]);
    let call = ast.call(function, args, None);
    Some(ast.callstat(call))
}

fn call_candidate(
    ast: &mut Ast,
    res: &Resolution,
    analyzer: &EffectAnalyzer<'_>,
    root: NodeId,
    statement: NodeId,
) -> Option<NodeId> {
    let branches = extract_branches(ast, statement)?;
    if !branches.has_else || !analyzer.is_movable(branches.condition) {
        return None;
    }
    let yes = branches.yes?;
    let no = branches.no?;
    let Node::Callstat(yes_expr) = ast.node(yes) else {
        return None;
    };
    let Node::Callstat(no_expr) = ast.node(no) else {
        return None;
    };
    let Node::Call(yes_function, yes_args, yes_method) = ast.node(*yes_expr).clone() else {
        return None;
    };
    let Node::Call(no_function, no_args, no_method) = ast.node(*no_expr).clone() else {
        return None;
    };
    if yes_method.is_some()
        || no_method.is_some()
        || yes_args.len() != no_args.len()
        || !known_callable(ast, res, analyzer, root, yes_function, statement)
        || !known_callable(ast, res, analyzer, root, no_function, statement)
    {
        return None;
    }
    if let Some(candidate) = lower_different_functions_same_args(
        ast,
        branches.condition,
        yes_function,
        &yes_args,
        no_function,
        &no_args,
    ) {
        return Some(candidate);
    }
    if ast_same(ast, yes_function, no_function) {
        return lower_same_function_different_args(
            ast,
            branches.condition,
            yes_function,
            &yes_args,
            &no_args,
            analyzer,
        );
    }
    None
}

/// Peel parenthesized wrappers from an expression node.
fn peel_parens(ast: &Ast, mut id: NodeId) -> NodeId {
    while let Node::Paren(inner) = ast.node(id) {
        id = *inner;
    }
    id
}

fn single_assignment(ast: &Ast, statement: Option<NodeId>) -> Option<(NodeId, NodeId)> {
    let statement = statement?;
    let Node::Assign(targets, expressions) = ast.node(statement) else {
        return None;
    };
    if targets.len() != 1
        || expressions.len() != 1
        || !matches!(ast.node(targets[0]), Node::Name(_))
    {
        return None;
    }
    Some((targets[0], expressions[0]))
}

fn prepend_or(ast: &mut Ast, prefix: NodeId, expression: NodeId) -> NodeId {
    if let Node::Bin(op, left, right) = ast.node(expression).clone() {
        if op == "or" {
            let prefix = prepend_or(ast, prefix, left);
            return ast.bin("or", prefix, right);
        }
    }
    ast.bin("or", prefix, expression)
}

fn flat_logical_ternary(ast: &mut Ast, condition: NodeId, yes: NodeId, no: NodeId) -> NodeId {
    if let Some(coerced) = bool_ternary(ast, condition, yes, no) {
        return coerced;
    }
    let conjunction = ast.bin("and", condition, yes);
    // `or` is associative while preserving left-to-right short-circuit
    // evaluation. Recursively prepend to an already-lowered fallback so long
    // elseif chains do not pay for right-nested parentheses.
    prepend_or(ast, conjunction, no)
}

fn assignment_candidate(
    ast: &mut Ast,
    analyzer: &EffectAnalyzer<'_>,
    statement: NodeId,
) -> Option<NodeId> {
    let Node::If(arms, else_block) = ast.node(statement).clone() else {
        return None;
    };

    // Keep the historical one-arm path unchanged, including its conservative
    // movable-condition proof and no-else self fallback.
    if arms.len() == 1 {
        let branches = extract_branches(ast, statement)?;
        if !analyzer.is_movable(branches.condition) {
            return None;
        }
        let (yes_target, yes_value) = single_assignment(ast, branches.yes)?;
        // Self-fallback special cases (no else only): when the condition
        // is the assignment target itself, or its negation, the ternary
        // `c and v or x` carries a redundant tail. `x and v` evaluates
        // exactly like `if x then x = v end`, and `x or v` exactly like
        // `if not x then x = v end`, for any value v, so no truthiness
        // proof is needed here. The condition's top-level name and the
        // target share one statement with no intervening binding (the
        // body is a single assignment), so equal symbols are the same
        // variable. The printer parenthesizes by precedence, so an
        // `or` value under the `and` form keeps its parentheses.
        if !branches.has_else {
            let Node::Name(target_sym) = ast.node(yes_target) else {
                return None;
            };
            let target_sym = *target_sym;
            let cond = peel_parens(ast, branches.condition);
            match ast.node(cond) {
                Node::Name(sym) if *sym == target_sym => {
                    let value = ast.bin("and", yes_target, yes_value);
                    return Some(ast.assign(vec![yes_target], vec![value]));
                }
                Node::Un(op, operand) if op.as_str() == "not" => {
                    let inner = peel_parens(ast, *operand);
                    if let Node::Name(sym) = ast.node(inner) {
                        if *sym == target_sym {
                            let value = ast.bin("or", yes_target, yes_value);
                            return Some(ast.assign(vec![yes_target], vec![value]));
                        }
                    }
                }
                _ => {}
            }
        }
        if !definitely_truthy(ast, yes_value, analyzer) {
            return None;
        }
        let no = if branches.has_else {
            let (target, value) = single_assignment(ast, branches.no)?;
            if !ast_same(ast, yes_target, target) {
                return None;
            }
            Some(value)
        } else {
            None
        };
        let fallback = no.unwrap_or(yes_target);
        let value = logical_ternary(ast, branches.condition, yes_value, fallback);
        return Some(ast.assign(vec![yes_target], vec![value]));
    }

    // An if/elseif/.../else chain that assigns one plain name in every branch
    // can be represented by one short-circuit expression. Unlike call lowering,
    // the conditions do not need to be movable: the LHS is a plain name (so it
    // has no evaluation effects), and the nested and/or expression evaluates
    // each reached condition/value in exactly the original order. Requiring a
    // final else also avoids introducing a write on the original fall-through
    // path.
    let else_statement = single_statement(ast, else_block)?;
    let (target, else_value) = single_assignment(ast, Some(else_statement))?;
    let mut branches = Vec::with_capacity(arms.len());
    for arm in arms {
        let statement = single_statement(ast, Some(arm.body))?;
        let (arm_target, value) = single_assignment(ast, Some(statement))?;
        if !ast_same(ast, target, arm_target) || !definitely_truthy(ast, value, analyzer) {
            return None;
        }
        branches.push((arm.cond, value));
    }

    let mut value = else_value;
    for (condition, yes) in branches.into_iter().rev() {
        value = flat_logical_ternary(ast, condition, yes, value);
    }
    Some(ast.assign(vec![target], vec![value]))
}

fn single_return_value(ast: &Ast, statement: Option<NodeId>) -> Option<NodeId> {
    let statement = statement?;
    let Node::Return(expressions) = ast.node(statement) else {
        return None;
    };
    if expressions.len() != 1 {
        return None;
    }
    let value = expressions[0];
    // A direct call/vararg in the final return slot can produce multiple values.
    // Logical operators always collapse their operands to one value, so lowering
    // those forms would silently change the return arity. Parenthesized calls
    // are already single-valued in Lua and therefore remain eligible.
    if matches!(ast.node(value), Node::Call(..) | Node::Vararg) {
        return None;
    }
    Some(value)
}

fn definitely_truthy_return(ast: &Ast, expression: NodeId) -> bool {
    let value = match ast.node(expression) {
        Node::Paren(inner) => *inner,
        _ => expression,
    };
    match ast.node(value) {
        Node::Num(_) | Node::Str(_) | Node::Table(_) | Node::Function(..) => true,
        Node::Bool(value) => *value,
        Node::Un(op, _) => !may_have_metamethods(ast) && matches!(op.as_str(), "-" | "#" | "~"),
        Node::Bin(op, _, _) => {
            !may_have_metamethods(ast)
                && matches!(
                    op.as_str(),
                    "+" | "-" | "*" | "/" | "//" | "%" | "^" | "&" | "|" | "~" | "<<" | ">>" | ".."
                )
        }
        // Calls are intentionally not inferred here. Besides avoiding a fresh
        // resolver/effect-analysis traversal for this size pass, direct calls
        // in return position can carry multiple values and are rejected by
        // `single_return_value` anyway.
        _ => false,
    }
}

fn logical_return_ternary(ast: &mut Ast, condition: NodeId, yes: NodeId, no: NodeId) -> NodeId {
    if let Some(coerced) = bool_ternary(ast, condition, yes, no) {
        return coerced;
    }
    let conjunction = ast.bin("and", condition, yes);
    // `or` is associative while preserving left-to-right short-circuit
    // evaluation. Flatten a previously lowered fallback so guard-return chains
    // print without a parenthesized right-hand `or` expression.
    if let Node::Bin(op, left, right) = ast.node(no).clone() {
        if op == "or" {
            let prefix = ast.bin("or", conjunction, left);
            return ast.bin("or", prefix, right);
        }
    }
    ast.bin("or", conjunction, no)
}

fn conditional_return_value(
    ast: &mut Ast,
    condition: NodeId,
    yes: NodeId,
    no: NodeId,
) -> Option<NodeId> {
    let mut best: Option<(NodeId, usize)> = None;

    if definitely_truthy_return(ast, yes) {
        let value = logical_return_ternary(ast, condition, yes, no);
        let statement = ast.ret(vec![value]);
        best = Some((statement, measure_stmt(ast, statement)));
    }

    // `not c and no or yes` is the symmetric form. It is useful when the
    // original true-branch may be false/nil but the false-branch is known
    // truthy. Pick the shorter of the two forms when both are valid.
    if definitely_truthy_return(ast, no) {
        let negated = ast.un("not", condition);
        let value = logical_return_ternary(ast, negated, no, yes);
        let statement = ast.ret(vec![value]);
        let length = measure_stmt(ast, statement);
        if best.as_ref().is_none_or(|(_, current)| length < *current) {
            best = Some((statement, length));
        }
    }

    best.map(|(statement, _)| statement)
}

fn full_return_candidate(ast: &mut Ast, statement: NodeId) -> Option<NodeId> {
    let branches = extract_branches(ast, statement)?;
    if !branches.has_else {
        return None;
    }
    let yes = single_return_value(ast, branches.yes)?;
    let no = single_return_value(ast, branches.no)?;
    conditional_return_value(ast, branches.condition, yes, no)
}

fn guard_return_candidate(ast: &mut Ast, statement: NodeId, fallback: NodeId) -> Option<NodeId> {
    let branches = extract_branches(ast, statement)?;
    if branches.has_else {
        return None;
    }
    let yes = single_return_value(ast, branches.yes)?;
    let no = single_return_value(ast, Some(fallback))?;
    conditional_return_value(ast, branches.condition, yes, no)
}

/// Attribute only the nodes a candidate created, in `[start, end)`.
///
/// Callers must pass the `end` captured right after candidate construction:
/// nodes created later by the size comparison itself (for example the
/// comparison blocks) are not part of the candidate and must stay
/// unattributed, exactly as before. Attributing only adopted candidates
/// (never rejected ones) is output-invariant: rejected candidates are
/// unreachable from the pass output, and generated origins are derived
/// from the printed output, so their origins are never observed. It
/// removes one slot allocation per rejected candidate node.
fn attribute_conditional_nodes(
    ast: &mut Ast,
    start: usize,
    end: usize,
    statement: NodeId,
    fallback: Option<NodeId>,
    transformation: &str,
) {
    if !ast.nodes.tracks_origins() {
        return;
    }
    let origin = ast.nodes.capture_origin(statement);
    for node in start..end {
        ast.nodes
            .finish_rewrite(node as NodeId, origin.clone(), transformation);
        if let Some(fallback) = fallback {
            ast.nodes
                .relate_within(node as NodeId, fallback, transformation);
        }
    }
}

fn transform_return_node(ast: &mut Ast, id: NodeId, lowered: &mut usize) -> NodeId {
    if matches!(ast.node(id), Node::Block(_)) {
        return transform_return_block(ast, id, lowered);
    }
    let node = ast.node(id).clone();
    let (mapped, changed) = storm_lua_syntax::ast_utils::map_children(&node, &mut |child| {
        transform_return_node(ast, child, lowered)
    });
    if changed {
        ast.nodes.rewrite(id, mapped, "conditional-lowering");
    }
    id
}

fn transform_return_block(ast: &mut Ast, block: NodeId, lowered: &mut usize) -> NodeId {
    let Node::Block(statements) = ast.node(block).clone() else {
        unreachable!()
    };

    let statement_count = statements.len();
    let mut output = Vec::with_capacity(statement_count);
    for (index, statement) in statements.into_iter().enumerate() {
        let statement = transform_return_node(ast, statement, lowered);
        // Lua requires a return to be the final statement in its block. An
        // if/else whose arms return may still precede statements or a label
        // reachable by goto; preserve that wrapper rather than dropping the tail.
        let mut adopted_range: Option<(usize, usize)> = None;
        let candidate = if index + 1 == statement_count {
            let start = ast.nodes.len();
            let candidate = full_return_candidate(ast, statement);
            let end = ast.nodes.len();
            if candidate.is_some() {
                adopted_range = Some((start, end));
            }
            candidate
        } else {
            None
        };
        let selected = if let Some(candidate) = candidate {
            if measure_stmt(ast, candidate) < measure_stmt(ast, statement) {
                *lowered += 1;
                candidate
            } else {
                statement
            }
        } else {
            statement
        };
        if selected != statement {
            if let Some((start, end)) = adopted_range {
                attribute_conditional_nodes(
                    ast,
                    start,
                    end,
                    statement,
                    None,
                    "conditional-return-lowering",
                );
            }
        }
        output.push(selected);
    }

    // A tail such as `if c then return 0 end;return 1` can be shortened to a
    // single return. Walk backwards so repeated guard-return chains collapse in
    // the same pass. Compare synthetic blocks to account for statement
    // separators exactly, rather than assuming a fixed delimiter cost.
    if output.len() >= 2 {
        let mut index = output.len() - 1;
        while index > 0 {
            let first = output[index - 1];
            let second = output[index];
            let start = ast.nodes.len();
            let candidate = guard_return_candidate(ast, first, second);
            let end = ast.nodes.len();
            if let Some(candidate) = candidate {
                let old_block = ast.block(vec![first, second]);
                let new_block = ast.block(vec![candidate]);
                if measure_size(ast, new_block) < measure_size(ast, old_block) {
                    attribute_conditional_nodes(
                        ast,
                        start,
                        end,
                        first,
                        Some(second),
                        "guard-return-lowering",
                    );
                    output[index - 1] = candidate;
                    output.remove(index);
                    *lowered += 1;
                }
            }
            index -= 1;
        }
    }

    ast.nodes
        .rewrite(block, Node::Block(output), "conditional-return-lowering");
    block
}

fn process_returns(ast: &mut Ast, root: NodeId) -> PassResult {
    let original = measure_size(ast, root);
    let mut lowered = 0usize;
    let out = transform_return_node(ast, root, &mut lowered);
    let after = measure_size(ast, out);
    PassResult {
        root: out,
        saved: Some(original.saturating_sub(after) as u64),
        details: Some(if lowered == 0 {
            Vec::new()
        } else {
            vec![format!("lowered={lowered}")]
        }),
    }
}

enum ConditionalKind {
    Calls,
    Assignments,
}

struct ConditionalPass {
    root: NodeId,
    kind: ConditionalKind,
}

fn transform_node(
    ast: &mut Ast,
    res: &Resolution,
    analyzer: &EffectAnalyzer<'_>,
    id: NodeId,
    pass: &ConditionalPass,
    lowered: &mut usize,
) -> NodeId {
    if matches!(ast.node(id), Node::Block(_)) {
        return transform_block(ast, res, analyzer, id, pass, lowered);
    }
    let node = ast.node(id).clone();
    let (mapped, changed) = storm_lua_syntax::ast_utils::map_children(&node, &mut |child| {
        transform_node(ast, res, analyzer, child, pass, lowered)
    });
    if changed {
        ast.nodes.rewrite(id, mapped, "conditional-lowering");
    }
    id
}

/// Analyzer-free shape gate for the refreshed-analysis path in
/// `transform_block`. Returns false only when the candidate builder for
/// `kind` is guaranteed to return None on shape grounds alone (its
/// analyzer-free early exits): the statement is not an `if`, a required
/// branch body is not a single statement, or a required branch statement
/// does not have the single-assignment / call-statement shape. When this
/// returns true the caller runs the exact original refreshed evaluation,
/// so pass output is unchanged; the gate only skips building a fresh
/// whole-arena resolution and effect analysis for statements whose
/// candidate cannot exist.
fn candidate_shape_possible(ast: &Ast, statement: NodeId, kind: &ConditionalKind) -> bool {
    let Node::If(arms, else_block) = ast.node(statement) else {
        return false;
    };
    match kind {
        ConditionalKind::Calls => {
            if arms.len() != 1 || else_block.is_none() {
                return false;
            }
            let yes = single_statement(ast, Some(arms[0].body));
            let no = single_statement(ast, *else_block);
            matches!(
                (yes, no),
                (Some(yes), Some(no))
                    if matches!(ast.node(yes), Node::Callstat(_))
                        && matches!(ast.node(no), Node::Callstat(_))
            )
        }
        ConditionalKind::Assignments => {
            if arms.len() == 1 {
                if single_assignment(ast, single_statement(ast, Some(arms[0].body))).is_none() {
                    return false;
                }
                if else_block.is_some()
                    && single_assignment(ast, single_statement(ast, *else_block)).is_none()
                {
                    return false;
                }
                true
            } else {
                if single_assignment(ast, single_statement(ast, *else_block)).is_none() {
                    return false;
                }
                arms.iter().all(|arm| {
                    single_assignment(ast, single_statement(ast, Some(arm.body))).is_some()
                })
            }
        }
    }
}

fn transform_block(
    ast: &mut Ast,
    res: &Resolution,
    analyzer: &EffectAnalyzer<'_>,
    block: NodeId,
    pass: &ConditionalPass,
    lowered: &mut usize,
) -> NodeId {
    let Node::Block(statements) = ast.node(block).clone() else {
        unreachable!()
    };
    let mut output = Vec::with_capacity(statements.len());
    for statement in statements {
        let previous = *lowered;
        let statement = transform_node(ast, res, analyzer, statement, pass, lowered);
        let start = ast.nodes.len();
        let candidate = if *lowered != previous
            && candidate_shape_possible(ast, statement, &pass.kind)
        {
            // Descendant lowering may add expressions referenced by this statement.
            // The original analyzer owns an older arena and cannot inspect them.
            let source = ast.clone();
            let current_resolution = resolve(&source, pass.root);
            let current_analyzer =
                EffectAnalyzer::new(&source, &current_resolution, pass.root, true);
            match pass.kind {
                ConditionalKind::Calls => call_candidate(
                    ast,
                    &current_resolution,
                    &current_analyzer,
                    pass.root,
                    statement,
                ),
                ConditionalKind::Assignments => {
                    assignment_candidate(ast, &current_analyzer, statement)
                }
            }
        } else {
            match pass.kind {
                ConditionalKind::Calls => call_candidate(ast, res, analyzer, pass.root, statement),
                ConditionalKind::Assignments => assignment_candidate(ast, analyzer, statement),
            }
        };
        let transformation = match pass.kind {
            ConditionalKind::Calls => "conditional-call-lowering",
            ConditionalKind::Assignments => "conditional-assignment-lowering",
        };
        let end = ast.nodes.len();
        let selected = if let Some(candidate) = candidate {
            let old_len = measure_stmt(ast, statement);
            let new_len = measure_stmt(ast, candidate);
            if new_len < old_len {
                *lowered += 1;
                candidate
            } else {
                statement
            }
        } else {
            statement
        };
        if selected != statement {
            attribute_conditional_nodes(ast, start, end, statement, None, transformation);
        }
        output.push(selected);
    }
    let statements = output;
    ast.nodes
        .rewrite(block, Node::Block(statements), "conditional-lowering");
    block
}

fn process(ast: &mut Ast, root: NodeId, kind: ConditionalKind) -> PassResult {
    let original = measure_size(ast, root);
    let source_nodes = ast.nodes.clone();
    let mut source = storm_lua_syntax::ast_utils::inherit_ast(ast);
    source.nodes = source_nodes;
    let res = resolve(&source, root);
    let analyzer = EffectAnalyzer::new(&source, &res, root, true);
    let mut lowered = 0usize;
    let pass = ConditionalPass { root, kind };
    let out = transform_node(ast, &res, &analyzer, root, &pass, &mut lowered);
    let after = measure_size(ast, out);
    PassResult {
        root: out,
        saved: Some(original.saturating_sub(after) as u64),
        details: Some(if lowered == 0 {
            Vec::new()
        } else {
            vec![format!("lowered={lowered}")]
        }),
    }
}

fn process_cached(cache: &AnalysisCache<'_>, kind: ConditionalKind) -> CachedPassOutcome {
    let source = cache.ast();
    let root = cache.root();
    let res = cache.resolution();
    let analyzer = cache.effects();
    let mut target = storm_lua_syntax::ast_utils::inherit_ast(source);
    target.nodes = source.nodes.clone();
    let mut lowered = 0usize;
    let pass = ConditionalPass { root, kind };
    let out = transform_node(&mut target, res, analyzer, root, &pass, &mut lowered);
    if lowered == 0 {
        if target.nodes.len() == source.nodes.len()
            && target.nodes.generation() == source.nodes.generation()
        {
            return CachedPassOutcome::Unchanged {
                saved: Some(0),
                details: Some(Vec::new()),
            };
        }
        return CachedPassOutcome::Replaced {
            ast: target,
            result: PassResult {
                root: out,
                saved: Some(0),
                details: Some(Vec::new()),
            },
        };
    }
    let original = measure_size(source, root);
    let after = measure_size(&target, out);
    CachedPassOutcome::Replaced {
        ast: target,
        result: PassResult {
            root: out,
            saved: Some(original.saturating_sub(after) as u64),
            details: Some(vec![format!("lowered={lowered}")]),
        },
    }
}

pub(crate) fn lower_conditional_calls_cached(cache: &AnalysisCache<'_>) -> CachedPassOutcome {
    process_cached(cache, ConditionalKind::Calls)
}

pub(crate) fn lower_conditional_assignments_cached(cache: &AnalysisCache<'_>) -> CachedPassOutcome {
    process_cached(cache, ConditionalKind::Assignments)
}

pub(crate) fn lower_conditional_returns_cached(cache: &AnalysisCache<'_>) -> CachedPassOutcome {
    let source = cache.ast();
    let root = cache.root();
    let mut target = storm_lua_syntax::ast_utils::inherit_ast(source);
    target.nodes = source.nodes.clone();
    let mut lowered = 0usize;
    let out = transform_return_node(&mut target, root, &mut lowered);
    if lowered == 0 {
        return CachedPassOutcome::Unchanged {
            saved: Some(0),
            details: Some(Vec::new()),
        };
    }
    let original = measure_size(source, root);
    let after = measure_size(&target, out);
    CachedPassOutcome::Replaced {
        ast: target,
        result: PassResult {
            root: out,
            saved: Some(original.saturating_sub(after) as u64),
            details: Some(vec![format!("lowered={lowered}")]),
        },
    }
}

pub fn lower_conditional_calls(ast: &mut Ast, root: NodeId) -> PassResult {
    process(ast, root, ConditionalKind::Calls)
}

pub fn lower_conditional_assignments(ast: &mut Ast, root: NodeId) -> PassResult {
    process(ast, root, ConditionalKind::Assignments)
}

pub fn lower_conditional_returns(ast: &mut Ast, root: NodeId) -> PassResult {
    process_returns(ast, root)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::provenance_audit_support::parse_source;
    use crate::provenance_audit_support::Printer;

    fn output(source: &str, calls: bool) -> String {
        let (mut ast, root) = parse_source(source).expect("parse");
        let result = if calls {
            lower_conditional_calls(&mut ast, root)
        } else {
            lower_conditional_assignments(&mut ast, root)
        };
        Printer::new(&ast, false).output(result.root)
    }

    fn return_output(source: &str) -> String {
        let (mut ast, root) = parse_source(source).expect("parse");
        let result = lower_conditional_returns(&mut ast, root);
        Printer::new(&ast, false).output(result.root)
    }

    #[test]
    fn rejected_call_candidate_leaves_output_unchanged() {
        // Same function with many differing arguments: the ternary form
        // repeats the long condition once per argument and loses the size
        // comparison, so the candidate is rejected. The output must stay
        // exactly the input statement (no partial lowering).
        let source = "if veryLongConditionName then output.setNumber(1,2,3,4,5,6) else output.setNumber(1,7,8,9,10,11) end";
        let code = output(source, true);
        assert_eq!(
            code,
            "if veryLongConditionName then output.setNumber(1,2,3,4,5,6)else output.setNumber(1,7,8,9,10,11)end"
        );
    }

    #[test]
    fn nested_calls_refresh_analysis_after_child_lowering() {
        let source = "if a then if b then output.setNumber(1,2) else output.setNumber(1,3) end else output.setNumber(1,4) end";
        let out = output(source, true);
        assert_eq!(
            out,
            "if a then output.setNumber(1,b and 2 or 3)else output.setNumber(1,4)end"
        );
        storm_lua_syntax::parse_source(&out).expect("lowered nested calls remain valid");
    }

    #[test]
    fn lowers_same_call_with_one_truthy_argument() {
        let out = output(
            "if x then output.setNumber(1,2) else output.setNumber(1,3) end",
            true,
        );
        assert_eq!(out, "output.setNumber(1,x and 2 or 3)");
    }

    #[test]
    fn preserves_effectful_conditions() {
        let source = "if f() then output.setNumber(1,2) else output.setNumber(1,3) end";
        let (ast, root) = parse_source(source).expect("parse");
        let expected = Printer::new(&ast, false).output(root);
        assert_eq!(output(source, true), expected);
    }

    #[test]
    fn lowers_assignment_with_self_fallback() {
        assert_eq!(output("if c then x=1 end", false), "x=c and 1 or x");
    }

    #[test]
    fn lowers_self_condition_assignment_without_redundant_tail() {
        // Condition is the target itself: the `or x` tail is redundant.
        assert_eq!(output("if x then x=1 end", false), "x=x and 1");
        // Negated target condition: the whole ternary collapses to `or`.
        assert_eq!(output("if not x then x=1 end", false), "x=x or 1");
        // Neither form needs a truthiness proof for the value.
        assert_eq!(output("if x then x=y end", false), "x=x and y");
        assert_eq!(output("if not x then x=y end", false), "x=x or y");
        // Parenthesized conditions peel to the same forms.
        assert_eq!(output("if (x) then x=1 end", false), "x=x and 1");
        assert_eq!(output("if not (x) then x=1 end", false), "x=x or 1");
    }

    #[test]
    fn keeps_ternary_for_else_branches_and_other_conditions() {
        // With an else branch the fallback is a real value, not the target.
        assert_eq!(
            output("if c then x=1 else x=2 end", false),
            "x=c and 1 or 2"
        );
        // A different condition name still needs the full ternary.
        assert_eq!(output("if c then x=1 end", false), "x=c and 1 or x");
    }

    #[test]
    fn rejects_false_yes_value() {
        let out = output("if c then x=false else x=true end", false);
        assert!(out.starts_with("if c then"), "{out}");
    }

    #[test]
    fn lowers_boolean_assignment_ternary_to_double_negation() {
        assert_eq!(
            output("if c then x=true else x=false end", false),
            "x=not not c"
        );
    }

    #[test]
    fn lowers_boolean_call_argument_ternary_to_double_negation() {
        assert_eq!(
            output(
                "if c then output.setBool(1,true) else output.setBool(1,false) end",
                true,
            ),
            "output.setBool(1,not not c)"
        );
    }

    #[test]
    fn lowers_boolean_return_ternary_to_double_negation() {
        assert_eq!(
            return_output("if c then return true else return false end"),
            "return not not c"
        );
    }

    #[test]
    fn lowers_boolean_elseif_chain_inner_ternary() {
        assert_eq!(
            output(
                "if a then x=true elseif b then x=true else x=false end",
                false,
            ),
            "x=a and 1>0 or not not b"
        );
    }

    #[test]
    fn lowers_elseif_assignment_chain_to_one_expression() {
        assert_eq!(
            output(
                "if a then x=1 elseif b then x=2 elseif c then x=3 else x=4 end",
                false,
            ),
            "x=a and 1 or b and 2 or c and 3 or 4"
        );
    }

    #[test]
    fn lowers_elseif_chain_with_effectful_conditions_in_order() {
        assert_eq!(
            output("if f() then x=1 elseif g() then x=2 else x=3 end", false,),
            "x=f()and 1 or g()and 2 or 3"
        );
    }

    #[test]
    fn rejects_elseif_chain_with_falsy_nonfinal_value() {
        let source = "if a then x=false elseif b then x=2 else x=3 end";
        let (ast, root) = parse_source(source).expect("parse");
        let expected = Printer::new(&ast, false).output(root);
        assert_eq!(output(source, false), expected);
    }

    #[test]
    fn rejects_elseif_chain_that_assigns_different_targets() {
        let source = "if a then x=1 elseif b then y=2 else x=3 end";
        let (ast, root) = parse_source(source).expect("parse");
        let expected = Printer::new(&ast, false).output(root);
        assert_eq!(output(source, false), expected);
    }

    #[test]
    fn lowers_if_else_returns_with_truthy_true_branch() {
        assert_eq!(
            return_output("if c then return 1 else return 2 end"),
            "return c and 1 or 2"
        );
    }

    #[test]
    fn lowers_guard_return_tail_and_chains() {
        assert_eq!(
            return_output("if a then return 0 end;if b then return 1 end;return-1"),
            "return a and 0 or b and 1 or-1"
        );
    }

    #[test]
    fn uses_inverted_form_when_only_false_branch_is_truthy() {
        assert_eq!(
            return_output("if c then return false else return 1 end"),
            "return not c and 1 or 1>2"
        );
    }

    #[test]
    fn preserves_effectful_condition_evaluation() {
        assert_eq!(
            return_output("if f() then return 1 else return 2 end"),
            "return f()and 1 or 2"
        );
    }

    #[test]
    fn rejects_direct_multivalue_calls_in_either_branch() {
        for source in [
            "if c then return f() else return 1 end",
            "if c then return 1 else return f() end",
            "if c then return 1 end;return f()",
        ] {
            let (ast, root) = parse_source(source).expect("parse");
            let expected = Printer::new(&ast, false).output(root);
            assert_eq!(return_output(source), expected, "{source}");
        }
    }

    #[test]
    fn rejects_multi_expression_returns() {
        let source = "if c then return 1,2 else return 3 end";
        let (ast, root) = parse_source(source).expect("parse");
        let expected = Printer::new(&ast, false).output(root);
        assert_eq!(return_output(source), expected);
    }

    #[test]
    fn rejects_two_arg_math_min_with_trailing_call() {
        let source = "local function nothing() end local function f(v) return v end if c then f(math.min(false, nothing())) else f(99) end";
        let out = output(source, true);
        assert!(out.contains("if c then"), "{out}");
    }

    #[test]
    fn rejects_operator_truthiness_when_setmetatable_present() {
        let source = "local t=setmetatable({},{__add=function()return false end}) if c then res=t+1 else res=42 end";
        let out = output(source, false);
        assert!(out.contains("if c then"), "{out}");
    }

    #[test]
    fn rejects_conditionally_defined_global_callable() {
        let source = "local function g(x) res=x end local function run(flag) if flag then function f(x) res=x+10 end end if true then f(1) else g(1) end end";
        let out = output(source, true);
        assert!(out.contains("else g(1)end"), "{out}");
    }

    #[test]
    fn rejects_global_callable_when_called_before_decl_or_env_mutated() {
        let called_early = "local function g(x) res=x end local function run() if true then f(1) else g(1) end end run() function f(x) res=x+10 end";
        let out_early = output(called_early, true);
        assert!(out_early.contains("else g(1)end"), "{out_early}");

        let env_write = "local function g(x) res=x end function f(x) res=x+10 end _G.f=nil if true then f(1) else g(1) end";
        let out_env = output(env_write, true);
        assert!(out_env.contains("else g(1)end"), "{out_env}");
    }
}
