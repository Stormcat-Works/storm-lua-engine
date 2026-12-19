//! Phase 5a: TS `coreOptimize` orchestration parity.
//!
//! Individual pass semantics are Phase 4c's responsibility. This module fixes
//! their exact application order, 16-round fixpoint, seen-signature guard,
//! scope-renamed size gate, rollback, and final pass sequence.

use std::collections::HashSet;

use crate::analysis_cache::{
    AnalysisCache, AnalysisEffectsStorage, AnalysisResolutionStorage, CachedPassOutcome,
};
use crate::config::{pass_enabled, NumericTolerance as ConfigTolerance, PassRecord};
use crate::pass::TraceEntry;
use crate::pass_ids::PassToggles;
use crate::passes;
use storm_lua_syntax::ast::{Ast, NodeId};
use storm_lua_syntax::print::Printer;
use storm_lua_syntax::size::{measure_size, measure_size_with_empty_if_check};

fn folding_tolerance(t: Option<ConfigTolerance>) -> passes::literal_folding::NumericTolerance {
    let t = crate::config::resolve_folding_tolerance(t);
    passes::literal_folding::NumericTolerance {
        abs: t.abs,
        rel: t.rel,
    }
}

fn literal_tolerance(t: Option<ConfigTolerance>) -> ConfigTolerance {
    crate::config::resolve_literal_tolerance(t)
}

fn measured_size(ast: &Ast, root: NodeId, toggles: &PassToggles) -> usize {
    if pass_enabled(toggles, "scope-renaming") {
        crate::scope_rename::measure_renamed_size(ast, root)
    } else {
        measure_size(ast, root)
    }
}

struct CachedStep {
    id: &'static str,
    name: &'static str,
}

const OUTER_STEPS: &[CachedStep] = &[
    CachedStep {
        id: "unwritten-global-nil-propagation",
        name: "unwritten global nil propagation",
    },
    CachedStep {
        id: "constant-folding",
        name: "constant folding",
    },
    CachedStep {
        id: "integer-loop-call-folding",
        name: "integer numeric-for call folding",
    },
    CachedStep {
        id: "color-unpack-specialization",
        name: "color-unpack helper specialization",
    },
    CachedStep {
        id: "constant-argument-specialization",
        name: "constant-argument specialization",
    },
    CachedStep {
        id: "literal-call-folding",
        name: "literal user-function call folding",
    },
    CachedStep {
        id: "split-sign-recomposition-elimination",
        name: "split-sign recomposition elimination",
    },
    CachedStep {
        id: "equivalent-trailing-argument-omission",
        name: "equivalent trailing argument omission",
    },
    CachedStep {
        id: "table-parameter-scalarization",
        name: "table-parameter scalarization",
    },
    CachedStep {
        id: "sparse-boolean-decode-scalarization",
        name: "proof-driven sparse loop-array scalarization",
    },
    CachedStep {
        id: "numeric-boolean-bit-specialization",
        name: "numeric boolean bit specialization",
    },
    CachedStep {
        id: "quotient-remainder-fusion",
        name: "quotient/remainder decode fusion",
    },
    CachedStep {
        id: "quotient-chain-fusion",
        name: "unused-radix quotient chain fusion",
    },
    CachedStep {
        id: "captured-single-use-hoisting",
        name: "captured single-use hoisting",
    },
    CachedStep {
        id: "immutable-global-expression-reuse",
        name: "immutable global expression reuse",
    },
    CachedStep {
        id: "multiplicative-carrier-reassociation",
        name: "multiplicative carrier reassociation",
    },
    CachedStep {
        id: "write-only-table-field-cleanup",
        name: "unread nil field cleanup",
    },
    CachedStep {
        id: "immutable-table-flattening",
        name: "immutable constant-table flattening",
    },
    CachedStep {
        id: "closed-namespace-scalarization",
        name: "closed namespace scalar replacement",
    },
    CachedStep {
        id: "one-use-function-fusion",
        name: "single-use statement/tail function fusion",
    },
    CachedStep {
        id: "expression-helper-inlining",
        name: "whole-program expression helper inlining",
    },
    CachedStep {
        id: "immutable-table-flattening",
        name: "immutable constant-table flattening",
    },
    CachedStep {
        id: "closed-namespace-scalarization",
        name: "closed namespace scalar replacement",
    },
    CachedStep {
        id: "tiny-literal-inlining",
        name: "binding-aware tiny literal inlining",
    },
    CachedStep {
        id: "single-use-local-sinking",
        name: "binding-aware single-use sinking",
    },
    CachedStep {
        id: "signed-expression-factoring",
        name: "signed repeated expression factoring",
    },
    CachedStep {
        id: "dead-local-elimination",
        name: "dead local elimination",
    },
    CachedStep {
        id: "terminal-scope-flattening",
        name: "terminal scope flattening",
    },
];

const FINAL_STEPS: &[CachedStep] = &[
    CachedStep {
        id: "redundant-setcolor-elimination",
        name: "redundant setColor elimination",
    },
    CachedStep {
        id: "ordered-screen-call-factoring",
        name: "ordered screen-call factoring",
    },
    CachedStep {
        id: "binding-unit-rescaling",
        name: "numeric binding unit rescaling",
    },
    CachedStep {
        id: "interval-origin-shifting",
        name: "interval origin shifting",
    },
    CachedStep {
        id: "constant-wrapper-merging",
        name: "translated constant wrapper merging",
    },
    CachedStep {
        id: "affine-wrapper-merging",
        name: "affine constant wrapper merging",
    },
    CachedStep {
        id: "constant-folding",
        name: "constant folding (final)",
    },
    CachedStep {
        id: "numeric-literal-approximation",
        name: "aggressive numeric literal approximation",
    },
];

fn dispatch_outer_step(
    index: usize,
    cache: &AnalysisCache<'_>,
    aggressive: bool,
    tolerance: passes::literal_folding::NumericTolerance,
    toggles: &PassToggles,
) -> CachedPassOutcome {
    match index {
        0 => passes::global_stores::propagate_unwritten_globals_as_nil_cached(cache),
        1 => passes::literal_folding::fold_expressions_and_simplify_cached(
            cache, aggressive, tolerance,
        ),
        2 => passes::induction_values::fold_integer_induction_calls_cached(cache),
        3 => passes::color_unpack::specialize_color_unpack_helpers_cached(cache),
        4 => passes::inline_functions::specialize_constant_arguments_cached(
            cache,
            aggressive && pass_enabled(toggles, "constant-folding"),
        ),
        5 => passes::inline_functions::fold_literal_function_calls_cached(cache, aggressive),
        6 => passes::split_sign::eliminate_split_sign_recomposition_cached(cache, aggressive),
        7 => passes::omit_arguments::omit_equivalent_trailing_arguments_cached(cache),
        8 => passes::tables::scalarize_table_literal_parameters_cached(cache, 16),
        9 => passes::sparse_boolean::sparse_boolean_decode_scalarization_cached(cache, aggressive),
        10 => passes::boolean_numerics::specialize_numeric_booleans_cached(cache),
        11 => passes::quotient_remainder::fuse_quotient_remainder_with_options_cached(
            cache, aggressive,
        ),
        12 => passes::decode_chains::fuse_quotient_chains_cached(cache),
        13 => {
            passes::captured_use::hoist_captured_single_uses_with_options_cached(cache, aggressive)
        }
        14 => passes::immutable_values::reuse_immutable_values_cached(cache, 16),
        15 => passes::multiplicative_carriers::reuse_multiplicative_carriers_cached(cache, 16),
        16 => passes::tables::remove_write_only_nil_table_fields_cached(cache),
        17 => passes::tables::flatten_immutable_tables_cached(cache, 8),
        18 => passes::tables::scalarize_closed_namespaces_cached(cache, 8),
        19 => {
            passes::inline_functions::inline_one_use_statement_and_tail_functions_cached(cache, 32)
        }
        20 => passes::inline_functions::inline_expression_functions_cached(cache, aggressive, true),
        21 => passes::tables::flatten_immutable_tables_cached(cache, 8),
        22 => passes::tables::scalarize_closed_namespaces_cached(cache, 8),
        23 => passes::locals::inline_tiny_literal_bindings_cached(cache),
        24 => passes::locals::inline_single_use_locals_with_options_cached(cache, aggressive, 16),
        25 => passes::signed_factoring::factor_signed_expressions_cached(cache, aggressive, 16),
        26 => passes::locals::eliminate_dead_locals_cached(cache),
        27 => passes::locals::flatten_terminal_do_blocks_cached(cache),
        _ => unreachable!("outer step out of range"),
    }
}

fn dispatch_final_step(
    index: usize,
    cache: &AnalysisCache<'_>,
    aggressive: bool,
    measure_renamed: bool,
    tolerance: passes::literal_folding::NumericTolerance,
    numeric_literal_tolerance: ConfigTolerance,
) -> CachedPassOutcome {
    match index {
        0 => passes::screen_setcolor::eliminate_redundant_setcolors_cached(cache),
        1 => passes::screen_call_factoring::factor_repeated_screen_calls_cached(cache),
        2 => passes::binding_rescaling::rescale_bindings_with_options_cached(
            cache,
            aggressive,
            measure_renamed,
            4,
        ),
        3 => passes::interval_shifting::shift_interval_origins_with_options_cached(
            cache,
            aggressive,
            measure_renamed,
            4,
        ),
        4 => passes::wrapper_functions::merge_translated_constant_wrappers_cached(cache),
        5 => passes::wrapper_functions::merge_affine_constant_wrappers_cached(cache),
        6 => passes::literal_folding::fold_expressions_and_simplify_cached(
            cache, aggressive, tolerance,
        ),
        7 => passes::numeric_literals::shorten_numeric_literals_with_options_cached(
            cache,
            aggressive,
            numeric_literal_tolerance,
        ),
        _ => unreachable!("final step out of range"),
    }
}

/// Runs a sequence of cached passes, sharing a single lazy `(Resolution, EffectAnalyzer)`
/// `AnalysisCache` across all consecutive no-op passes and statically dropping/rebuilding
/// the cache whenever a pass mutates the AST.
///
/// When `rollback_snapshot` is `Some`, the pre-sequence AST is moved into it via
/// `std::mem::replace` on the first mutation (zero upfront `Ast::clone()`).
#[allow(clippy::too_many_arguments)]
fn run_cached_steps<D>(
    ast: &mut Ast,
    root: &mut NodeId,
    raw_size: &mut usize,
    steps: &[CachedStep],
    toggles: &PassToggles,
    passes_out: &mut Vec<PassRecord>,
    trace: &mut Option<&mut dyn FnMut(TraceEntry)>,
    context: &str,
    mut rollback_snapshot: Option<&mut Option<Ast>>,
    mut dispatch: D,
) where
    D: FnMut(usize, &AnalysisCache<'_>) -> CachedPassOutcome,
{
    let mut cached_empty_if: Option<bool> = None;
    let mut step = 0usize;
    while step < steps.len() {
        let mut pending: Option<(&'static str, f64, Ast, crate::pass::PassResult)> = None;
        {
            let res_storage = AnalysisResolutionStorage::new();
            let effects_storage = AnalysisEffectsStorage::new();
            let cache = AnalysisCache::new(ast, *root, &res_storage, &effects_storage);

            while step < steps.len() {
                let entry = &steps[step];
                let current_index = step;
                step += 1;
                if !pass_enabled(toggles, entry.id) {
                    continue;
                }
                let before = *raw_size;
                // 表示専用の実測経過時間（CLAUDE.md §6: 探索判断・順位付けには使用しない）。
                // 意味論は `core::run_pass` のドキュメントコメントを参照。
                let started_at = web_time::Instant::now();
                let outcome = dispatch(current_index, &cache);
                let elapsed_ms = started_at.elapsed().as_secs_f64() * 1000.0;

                match outcome {
                    CachedPassOutcome::Unchanged { saved, details } => {
                        // No AST mutation occurred: check empty-if invariant once per unchanged
                        // AST state and keep `AnalysisCache` warm for the next pass.
                        let has_empty_if = *cached_empty_if
                            .get_or_insert_with(|| measure_size_with_empty_if_check(ast, *root).1);
                        assert!(!has_empty_if, "invalid empty if after {}", entry.name);
                        if details.as_ref().is_some_and(|d| !d.is_empty()) {
                            passes_out.push(PassRecord {
                                name: entry.name.to_string(),
                                saved: Some(saved.map(|v| v as i64).unwrap_or(0)),
                                detail: details.map(|d| format!("{d:?}")),
                                elapsed_ms: Some(elapsed_ms),
                            });
                        }
                        if let Some(callback) = trace.as_deref_mut() {
                            callback(TraceEntry {
                                context: format!("core {context}"),
                                name: entry.name.to_string(),
                                before_size: before,
                                after_size: before,
                                code: Printer::new(ast, false).output(*root),
                            });
                        }
                    }
                    CachedPassOutcome::Replaced { ast: next, result } => {
                        pending = Some((entry.name, elapsed_ms, next, result));
                        break;
                    }
                }
            }
        }

        if let Some((name, elapsed_ms, next, result)) = pending {
            let before = *raw_size;
            let prev = std::mem::replace(ast, next);
            if let Some(slot) = rollback_snapshot.as_deref_mut() {
                if slot.is_none() {
                    *slot = Some(prev);
                }
            }
            *root = result.root;
            // 空 if の不変条件検査はサイズ計測の走査に同乗させる（旧実装は walk に
            // よる独立した全木走査で検査していた。計測値・panics の文言は同一）。
            let (after, has_empty_if) = measure_size_with_empty_if_check(ast, *root);
            assert!(!has_empty_if, "invalid empty if after {name}");
            cached_empty_if = Some(false);
            let saved = result
                .saved
                .map(|v| v as i64)
                .unwrap_or(before as i64 - after as i64);
            if after != before || result.details.as_ref().is_some_and(|d| !d.is_empty()) {
                passes_out.push(PassRecord {
                    name: name.to_string(),
                    saved: Some(saved),
                    detail: result.details.map(|d| format!("{d:?}")),
                    elapsed_ms: Some(elapsed_ms),
                });
            }
            if let Some(callback) = trace.as_deref_mut() {
                callback(TraceEntry {
                    context: format!("core {context}"),
                    name: name.to_string(),
                    before_size: before,
                    after_size: after,
                    code: Printer::new(ast, false).output(*root),
                });
            }
            *raw_size = after;
        }
    }
}

/// Canonical OBJ-1 core optimizer. The 16-round limit is part of the frozen
/// deterministic search contract.
pub fn core_optimize(
    ast: &mut Ast,
    root: NodeId,
    aggressive: bool,
    passes_out: &mut Vec<PassRecord>,
    toggles: &PassToggles,
    numeric_tolerance: Option<ConfigTolerance>,
    trace: Option<&mut dyn FnMut(TraceEntry)>,
) -> NodeId {
    core_optimize_with_round_limit(
        ast,
        root,
        aggressive,
        passes_out,
        toggles,
        numeric_tolerance,
        16,
        trace,
    )
}

/// Core optimizer with a deterministic outer-round budget. Target-driven and
/// target-free compilation share the canonical core; timing never changes it.
#[allow(clippy::too_many_arguments)]
pub fn core_optimize_with_round_limit(
    ast: &mut Ast,
    root: NodeId,
    aggressive: bool,
    passes_out: &mut Vec<PassRecord>,
    toggles: &PassToggles,
    numeric_tolerance: Option<ConfigTolerance>,
    max_outer_rounds: usize,
    mut trace: Option<&mut dyn FnMut(TraceEntry)>,
) -> NodeId {
    let tolerance = folding_tolerance(numeric_tolerance);
    let numeric_literal_tolerance = literal_tolerance(numeric_tolerance);
    let mut root = root;
    let mut raw_size = measure_size(ast, root);
    let mut renamed_size_cache: Option<usize> = None;
    let mut seen = HashSet::<String>::new();

    for outer in 0..max_outer_rounds {
        // On outer == 0, `seen` is empty so the signature cannot collide yet;
        // defer printing until we actually mutate and might enter outer == 1.
        if outer > 0 {
            let signature = Printer::new(ast, false).output(root);
            if !seen.insert(signature) {
                break;
            }
        }
        let mut iter_ast: Option<Ast> = None;
        let iter_root = root;
        let iter_raw_size = raw_size;
        let passes_start = passes_out.len();
        let context = format!("outer={outer}");

        run_cached_steps(
            ast,
            &mut root,
            &mut raw_size,
            OUTER_STEPS,
            toggles,
            passes_out,
            &mut trace,
            &context,
            Some(&mut iter_ast),
            |index, cache| dispatch_outer_step(index, cache, aggressive, tolerance, toggles),
        );

        let Some(prev_ast) = iter_ast else {
            // No pass mutated the AST in this round: `after == before` is guaranteed.
            break;
        };

        if outer == 0 {
            seen.insert(Printer::new(&prev_ast, false).output(iter_root));
        }

        let before = renamed_size_cache
            .take()
            .unwrap_or_else(|| measured_size(&prev_ast, iter_root, toggles));
        let after = measured_size(ast, root, toggles);
        if after > before {
            *ast = prev_ast;
            root = iter_root;
            raw_size = iter_raw_size;
            passes_out.truncate(passes_start);
            break;
        }
        if after == before {
            break;
        }
        renamed_size_cache = Some(after);
    }

    let measure_renamed = pass_enabled(toggles, "scope-renaming");
    run_cached_steps(
        ast,
        &mut root,
        &mut raw_size,
        FINAL_STEPS,
        toggles,
        passes_out,
        &mut trace,
        "final",
        None,
        |index, cache| {
            dispatch_final_step(
                index,
                cache,
                aggressive,
                measure_renamed,
                tolerance,
                numeric_literal_tolerance,
            )
        },
    );
    root
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::config::resolve_pass_toggles;
    use crate::pass_ids::pass_id_for_record_name;
    use storm_lua_syntax::parser::parse_source;

    /// `core_optimize` が発行する全 `PassRecord.name` は
    /// `pass_ids::PASS_RECORD_NAMES` で id へ解決できなければならない
    /// （`ap!`/`final_ap!` 呼び出しサイトと表の drift を検出する）。
    #[test]
    fn all_produced_pass_record_names_resolve_to_pass_ids() {
        let source = "local value=3 function onTick() local x=input.getNumber(1) local unused=5 output.setNumber(1,x+value+0) end";
        for aggressive in [false, true] {
            let (mut ast, root) = parse_source(source).expect("parse ok");
            let toggles =
                resolve_pass_toggles(&Default::default(), crate::config::NumericMode::Tolerant);
            let mut passes_out = Vec::new();
            core_optimize(
                &mut ast,
                root,
                aggressive,
                &mut passes_out,
                &toggles,
                None,
                None,
            );
            assert!(!passes_out.is_empty(), "expected at least one pass record");
            for record in &passes_out {
                assert!(
                    pass_id_for_record_name(&record.name).is_some(),
                    "PassRecord.name {:?} has no entry in PASS_RECORD_NAMES (aggressive={aggressive})",
                    record.name
                );
            }
        }
    }
}
