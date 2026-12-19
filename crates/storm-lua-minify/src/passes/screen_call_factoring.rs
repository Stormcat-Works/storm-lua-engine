//! Ordered repeated screen-setColor call factoring (`scope-and-api.ts`).
//!
//! Literal `screen.setColor(...)` call statements are grouped in first-seen
//! order. Profitable groups are replaced by zero-argument wrappers, and the
//! wrapper subset is selected by exhaustive subset search (<=12 groups) or
//! deterministic greedy search (>12), measured after scope renaming.

use crate::fxhash::FxHashMap as HashMap;

use crate::pass::PassResult;
use crate::scope_rename::{measure_renamed_size, measure_renamed_size_with_resolution};
use storm_lua_analysis::effects::EffectAnalyzer;
use storm_lua_analysis::resolver::{resolve, Resolution};
use storm_lua_syntax::ast::{Ast, Node, NodeId, SymbolId};
use storm_lua_syntax::print::Printer;
use storm_lua_syntax::size::{measure_expr, measure_size};

#[derive(Clone)]
struct Group {
    key: String,
    call: NodeId,
    sites: Vec<NodeId>,
}

fn clone_ast(source: &Ast) -> Ast {
    let mut ast = storm_lua_syntax::ast_utils::inherit_ast(source);
    ast.nodes = source.nodes.clone();
    ast
}

fn literal(ast: &Ast, id: NodeId) -> bool {
    matches!(
        ast.node(id),
        Node::Num(_) | Node::Str(_) | Node::Bool(_) | Node::Nil
    )
}

#[cfg(test)]
fn collect_groups(ast: &Ast, root: NodeId) -> Vec<Group> {
    let resolution = resolve(ast, root);
    let analyzer = EffectAnalyzer::new(ast, &resolution, root, true);
    collect_groups_with_analysis(ast, &analyzer, root)
}

fn collect_groups_with_analysis(
    ast: &Ast,
    analyzer: &EffectAnalyzer<'_>,
    root: NodeId,
) -> Vec<Group> {
    let mut groups = Vec::<Group>::new();
    let mut by_key = HashMap::<String, usize>::default();
    storm_lua_syntax::ast_utils::walk(ast, root, &mut |id| {
        let Node::Callstat(expression) = ast.node(id) else {
            return;
        };
        let Node::Call(function, arguments, _) = ast.node(*expression) else {
            return;
        };
        if analyzer.resolve_builtin_reference(*function).as_deref() != Some("screen.setColor")
            || !arguments.iter().all(|argument| literal(ast, *argument))
        {
            return;
        }
        let key = Printer::new(ast, false).expr_public(*expression);
        if let Some(index) = by_key.get(&key).copied() {
            groups[index].call = *expression; // TS nodes.set(): keep latest equivalent call.
            groups[index].sites.push(id);
        } else {
            let index = groups.len();
            by_key.insert(key.clone(), index);
            groups.push(Group {
                key,
                call: *expression,
                sites: vec![id],
            });
        }
    });
    groups
}

fn eligibility_cost(ast: &Ast, group: &Group) -> bool {
    let count = group.sites.len();
    if count < 3 {
        return false;
    }
    let Node::Call(_, arguments, method) = ast.node(group.call).clone() else {
        return false;
    };
    let mut scratch = clone_ast(ast);
    let a_symbol = scratch.strings.intern("a");
    let b_symbol = scratch.strings.intern("b");
    let a = scratch.push(Node::Name(a_symbol));
    let direct = scratch.push(Node::Call(a, arguments, method));
    let direct_length = measure_expr(&scratch, direct);

    let b_call_name = scratch.push(Node::Name(b_symbol));
    let wrapper_call = scratch.push(Node::Call(b_call_name, Vec::new(), None));
    let wrapper_call_length = measure_expr(&scratch, wrapper_call);

    let callstat = scratch.push(Node::Callstat(direct));
    let body = scratch.push(Node::Block(vec![callstat]));
    let function = scratch.push(Node::Function(Vec::new(), false, body));
    let target = scratch.push(Node::Name(b_symbol));
    let definition = scratch.push(Node::Funcstat(target, function));
    let definition_block = scratch.push(Node::Block(vec![definition]));
    let definition_length = measure_size(&scratch, definition_block);

    count * direct_length.saturating_sub(wrapper_call_length) > definition_length
}

fn make_candidate(source: &Ast, root: NodeId, groups: &[Group], chosen: &[usize]) -> Ast {
    if chosen.is_empty() {
        return clone_ast(source);
    }
    let mut candidate = clone_ast(source);
    let mut aliases = Vec::<SymbolId>::with_capacity(chosen.len());
    for index in 0..chosen.len() {
        aliases.push(candidate.strings.fresh(&format!("__sc{index}")));
    }

    for (alias_index, group_index) in chosen.iter().copied().enumerate() {
        let symbol = aliases[alias_index];
        for site in &groups[group_index].sites {
            let function = candidate.push(Node::Name(symbol));
            let call = candidate.push(Node::Call(function, Vec::new(), None));
            // This invocation still belongs to its own original call site.
            let Node::Callstat(original) = source.node(*site) else {
                unreachable!()
            };
            candidate.nodes.derive_from(
                function,
                &source.nodes,
                *original,
                "screen-call-helper-reference",
            );
            candidate.nodes.derive_from(
                call,
                &source.nodes,
                *original,
                "screen-call-helper-invocation",
            );
            candidate
                .nodes
                .rewrite(*site, Node::Callstat(call), "screen-call-factoring");
        }
    }

    let mut definitions = Vec::<NodeId>::with_capacity(chosen.len());
    for (alias_index, group_index) in chosen.iter().copied().enumerate() {
        let symbol = aliases[alias_index];
        // The source call node is immutable and structurally equivalent for every
        // occurrence in the group, so sharing it into the wrapper body is safe.
        let callstat = candidate.push(Node::Callstat(groups[group_index].call));
        let group = &groups[group_index];
        let original = group.sites[group.sites.len() - 1];
        candidate
            .nodes
            .derive_from(callstat, &source.nodes, original, "screen-call-shared-body");
        candidate.nodes.relate_many_from(
            callstat,
            &source.nodes,
            &group.sites,
            "screen-call-shared-body",
        );
        let body = candidate.push(Node::Block(vec![callstat]));
        let function = candidate.push(Node::Function(Vec::new(), false, body));
        let target = candidate.push(Node::Name(symbol));
        let definition = candidate.push(Node::Funcstat(target, function));
        for node in [body, function, target, definition] {
            candidate
                .nodes
                .mark_synthetic(node, "screen-call-helper-definition");
        }
        definitions.push(definition);
    }

    if let Node::Block(statements) = candidate.node(root).clone() {
        definitions.extend(statements);
        candidate.nodes.rewrite(
            root,
            Node::Block(definitions),
            "screen-call-helper-insertion",
        );
    }
    candidate
}

fn measured(ast: &Ast, root: NodeId) -> usize {
    measure_renamed_size(ast, root)
}

// With at most 32 bindings including every possible wrapper, all renamed
// bindings fit the 53 single-character names even when fixed names occupy
// part of that alphabet. Changing frequency/rank therefore cannot change any
// identifier length. Multi-argument calls also retain their lexical boundary
// characters when replaced by helper calls. In this domain the exact complete
// renamed cost is additive, so measure each marginal cost just once.
fn independent_subset_costs(
    source: &Ast,
    root: NodeId,
    groups: &[Group],
    eligible: &[usize],
    baseline: usize,
) -> Option<Vec<isize>> {
    let all = make_candidate(source, root, groups, eligible);
    if resolve(&all, root).bindings.len() > 32 || eligible.iter().any(|index| !matches!(source.node(groups[*index].call), Node::Call(_, args, None) if args.len() >= 2)) { return None; }
    Some(
        eligible
            .iter()
            .map(|index| {
                measured(&make_candidate(source, root, groups, &[*index]), root) as isize
                    - baseline as isize
            })
            .collect(),
    )
}

fn factor_repeated_screen_calls_with_analysis(
    source: &Ast,
    resolution: &Resolution,
    analyzer: &EffectAnalyzer<'_>,
    root: NodeId,
) -> crate::analysis_cache::CachedPassOutcome {
    let groups = collect_groups_with_analysis(source, analyzer, root);
    let eligible = groups
        .iter()
        .enumerate()
        .filter_map(|(index, group)| eligibility_cost(source, group).then_some(index))
        .collect::<Vec<_>>();
    if eligible.is_empty() {
        return crate::analysis_cache::CachedPassOutcome::unchanged();
    }
    let trial_source_storage = source
        .nodes
        .tracks_origins()
        .then(|| storm_lua_syntax::ast_utils::clone_without_origins(source));
    let trial_source = trial_source_storage.as_ref().unwrap_or(source);

    let baseline = measure_renamed_size_with_resolution(trial_source, resolution, root);
    let tracking = source.nodes.tracks_origins();
    let mut chosen = Vec::<usize>::new();
    let mut best_ast: Option<Ast> = None;
    let mut best_length = baseline;

    if eligible.len() <= 12 {
        if let Some(costs) =
            independent_subset_costs(trial_source, root, &groups, &eligible, baseline)
        {
            for mask in 1usize..(1usize << eligible.len()) {
                let length = baseline as isize
                    + costs
                        .iter()
                        .enumerate()
                        .filter_map(|(bit, cost)| ((mask & (1usize << bit)) != 0).then_some(*cost))
                        .sum::<isize>();
                if length < best_length as isize {
                    chosen = eligible
                        .iter()
                        .enumerate()
                        .filter_map(|(bit, group)| {
                            ((mask & (1usize << bit)) != 0).then_some(*group)
                        })
                        .collect();
                    best_length = length as usize;
                }
            }
            if !tracking && !chosen.is_empty() {
                best_ast = Some(make_candidate(trial_source, root, &groups, &chosen));
            }
        } else {
            for mask in 1usize..(1usize << eligible.len()) {
                let subset = eligible
                    .iter()
                    .enumerate()
                    .filter_map(|(bit, group)| ((mask & (1usize << bit)) != 0).then_some(*group))
                    .collect::<Vec<_>>();
                let trial = make_candidate(trial_source, root, &groups, &subset);
                let length = measured(&trial, root);
                if length < best_length {
                    chosen = subset;
                    if !tracking {
                        best_ast = Some(trial);
                    }
                    best_length = length;
                }
            }
        }
    } else {
        loop {
            let mut next: Option<(Vec<usize>, Ast, usize)> = None;
            for group in &eligible {
                if chosen.contains(group) {
                    continue;
                }
                let mut subset = chosen.clone();
                subset.push(*group);
                let trial = make_candidate(trial_source, root, &groups, &subset);
                let length = measured(&trial, root);
                if length < best_length
                    && next
                        .as_ref()
                        .is_none_or(|(_, _, next_length)| length < *next_length)
                {
                    next = Some((subset, trial, length));
                }
            }
            let Some((subset, trial, length)) = next else {
                break;
            };
            chosen = subset;
            if !tracking {
                best_ast = Some(trial);
            }
            best_length = length;
        }
    }

    if chosen.is_empty() {
        return crate::analysis_cache::CachedPassOutcome::unchanged();
    }
    let out = if let Some(best_ast) = best_ast {
        best_ast
    } else {
        make_candidate(source, root, &groups, &chosen)
    };
    crate::analysis_cache::CachedPassOutcome::Replaced {
        ast: out,
        result: PassResult {
            root,
            saved: Some(baseline.saturating_sub(best_length) as u64),
            details: Some(
                chosen
                    .iter()
                    .map(|group| {
                        format!(
                            "call={};uses={}",
                            groups[*group].key,
                            groups[*group].sites.len()
                        )
                    })
                    .collect(),
            ),
        },
    }
}

pub(crate) fn factor_repeated_screen_calls_cached(
    cache: &crate::analysis_cache::AnalysisCache<'_>,
) -> crate::analysis_cache::CachedPassOutcome {
    factor_repeated_screen_calls_with_analysis(
        cache.ast(),
        cache.resolution(),
        cache.effects(),
        cache.root(),
    )
}

pub fn factor_repeated_screen_calls(ast: &mut Ast, root: NodeId) -> PassResult {
    let resolution = resolve(ast, root);
    let analyzer = EffectAnalyzer::new(ast, &resolution, root, true);
    match factor_repeated_screen_calls_with_analysis(ast, &resolution, &analyzer, root) {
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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::provenance_audit_support::{parse_source, Printer};

    #[test]
    fn factors_profitable_repeated_color_call() {
        let source = "function onDraw()screen.setColor(123,234,56,78)screen.drawText(0,0,'a')screen.setColor(123,234,56,78)screen.drawText(0,6,'b')screen.setColor(123,234,56,78)screen.drawText(0,12,'c')screen.setColor(123,234,56,78)screen.drawText(0,18,'d')screen.setColor(123,234,56,78)end";
        let (mut ast, root) = parse_source(source).unwrap();
        let result = factor_repeated_screen_calls(&mut ast, root);
        let output = Printer::new(&ast, false).output(result.root);
        assert!(output.contains("__sc0"), "{output}");
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod provenance_trial_tests {
    use super::*;
    use storm_lua_syntax::provenance::GeneratedOrigins;
    use storm_lua_syntax::{parse_source, parse_source_with_origins};

    #[test]
    fn cost_trials_replay_full_origins_for_exhaustive_greedy_and_no_op_choices() {
        // Three groups exercise subset enumeration; thirteen exercise the greedy
        // path. A single use is intentionally unprofitable and must stay intact.
        for (count, repeats) in [(3, 5), (13, 5), (1, 1)] {
            let calls = (0..count)
                .map(|i| format!("screen.setColor({},234,56,78) ", 100 + i))
                .collect::<String>();
            let source = format!("function onDraw(){}end", calls.repeat(repeats));
            let (tracked, root) = parse_source_with_origins("cost-trial.lua", &source).unwrap();
            let groups = collect_groups(&tracked, root);
            assert_eq!(groups.len(), count);
            let before = serde_json::to_vec(&tracked).unwrap();
            let mut actual = tracked.clone();
            let result = factor_repeated_screen_calls(&mut actual, root);
            let (mut plain, plain_root) = parse_source(&source).unwrap();
            let plain_result = factor_repeated_screen_calls(&mut plain, plain_root);
            assert!(actual == plain);
            assert_eq!(result.saved, plain_result.saved);
            assert_eq!(result.details, plain_result.details);
            let selected = result
                .details
                .as_deref()
                .unwrap_or_default()
                .iter()
                .map(|detail| {
                    groups
                        .iter()
                        .position(|g| format!("call={};uses={}", g.key, g.sites.len()) == *detail)
                        .unwrap()
                })
                .collect::<Vec<_>>();
            if repeats > 1 {
                assert!(!selected.is_empty());
            } else {
                assert!(selected.is_empty());
            }
            let expected = make_candidate(&tracked, root, &groups, &selected);
            // The complete arena serialization includes all reasons, dispositions,
            // typed relations and inline context, including currently unused nodes.
            assert_eq!(
                serde_json::to_vec(&actual).unwrap(),
                serde_json::to_vec(&expected).unwrap()
            );
            assert_eq!(serde_json::to_vec(&tracked).unwrap(), before);
            for zero in [false, true] {
                let printed = Printer::new(&actual, zero).output_with_positions(root);
                let expected = Printer::new(&expected, zero).output_with_positions(root);
                let origins = GeneratedOrigins::from_print(&actual, &printed).unwrap();
                origins.validate_for_code(&printed.code).unwrap();
                assert_eq!(origins.unknown_bytes(), 0);
                assert_eq!(printed.code, expected.code);
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod review_cost_regression {
    use super::*;
    #[test]
    fn additive_cost_matches_every_exhaustive_subset() {
        for groups_count in [1, 3, 6, 9, 12] {
            for prefix in ["", "local a,b,c=1,2,3 __sc0=42 __sc1=43 "] {
                let mut source = prefix.to_owned();
                source.push_str("function onDraw()");
                for group in 0..groups_count {
                    for _ in 0..5 {
                        source.push_str(&format!(
                            "screen.setColor({},{},{})",
                            100 + group,
                            180 + group,
                            200 + group
                        ));
                    }
                }
                source.push_str("end");
                let (ast, root) = storm_lua_syntax::parser::parse_source(&source).unwrap();
                let groups = collect_groups(&ast, root);
                let eligible = (0..groups.len()).collect::<Vec<_>>();
                let baseline = measured(&ast, root);
                let costs =
                    independent_subset_costs(&ast, root, &groups, &eligible, baseline).unwrap();
                for mask in 0usize..1 << groups_count {
                    let subset = eligible
                        .iter()
                        .copied()
                        .filter(|i| mask & (1 << i) != 0)
                        .collect::<Vec<_>>();
                    let predicted =
                        baseline as isize + subset.iter().map(|i| costs[*i]).sum::<isize>();
                    assert_eq!(
                        predicted as usize,
                        measured(&make_candidate(&ast, root, &groups, &subset), root),
                        "groups={groups_count} mask={mask} prefix={prefix}"
                    );
                }
            }
        }
    }
}
