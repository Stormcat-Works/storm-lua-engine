//! Phase 5b: whole-program structural/candidate search parity with TS `compileSource`.
//! Public packaging/report metadata belongs to Phase 6; this module owns the
//! candidate graph, beam pruning, reparse validation, and deterministic winner.

use crate::analysis_cache::{
    AnalysisCache, AnalysisEffectsStorage, AnalysisResolutionStorage, CachedPassOutcome,
};
use crate::config::{
    pass_enabled, resolve_pass_toggles, CompileMode, CompileOptions, NumericMode, NumericTolerance,
    PassRecord, SearchMode,
};
use crate::orchestration::core_optimize;
use crate::pass_ids::{pass_index, PassToggles, OPTIMIZATION_PASS_IDS};
use crate::passes;
use crate::scope_rename::scope_rename_fast;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use storm_lua_syntax::ast::{Ast, NodeId};
use storm_lua_syntax::parser::parse_source;
use storm_lua_syntax::print::Printer;
use storm_lua_syntax::provenance::{
    DeferredGeneratedOrigins, GeneratedOrigins, LexicalCopiedOrigins,
};
use storm_lua_syntax::size::measure_size;

#[derive(Clone, Serialize, Deserialize)]
struct Variant {
    name: String,
    ast: Ast,
    root: NodeId,
    passes: Vec<PassRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Candidate {
    origins: Option<Arc<DeferredGeneratedOrigins>>,
    lexical_origins: Option<Arc<LexicalCopiedOrigins>>,
    structural: String,
    layout: String,
    code: String,
    size: usize,
    order: usize,
    passes: Vec<PassRecord>,
    aliases: Vec<String>,
    zero_cost_newlines: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateSize {
    pub structural: String,
    pub layout: String,
    pub size: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchStats {
    pub candidates: usize,
    pub attempted: usize,
    pub parse_rejected: usize,
    pub semantic_rejected: usize,
    pub core_variants: usize,
    pub structural_variants: usize,
    pub structural_explored: usize,
    pub structural_names: Vec<String>,
    pub winner_structural: String,
    pub winner_layout: String,
    pub candidate_sizes: Vec<CandidateSize>,
    /// OBJ-2 target. `None` means canonical OBJ-1 size minimization.
    pub target_size: Option<usize>,
    pub target_met: bool,
    /// True when OBJ-2 returned before exhaustive search completed.
    pub stopped_early: bool,
    /// Deterministic anytime checkpoints completed by the OBJ-2 scheduler.
    pub checkpoints: usize,
    /// Last OBJ-2 stage reached. `None` for OBJ-1.
    pub stage: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CompileCodeResult {
    /// Final-code provenance when requested. Unknown ranges remain explicit;
    /// not every transformation has been annotated yet, so this is not a full map.
    pub origins: Option<GeneratedOrigins>,
    #[doc(hidden)]
    pub lexical_origins: Option<Arc<LexicalCopiedOrigins>>,
    pub code: String,
    pub stats: SearchStats,
    pub passes: Vec<PassRecord>,
    pub api_aliases: Vec<String>,
    pub property_reads_hardcoded: usize,
    pub zero_cost_newlines: u32,
}

impl CompileCodeResult {
    fn materialize_lexical_origins(mut self) -> Self {
        if self.origins.is_none() {
            if let Some(lexical) = self.lexical_origins.take() {
                let lexical = match Arc::try_unwrap(lexical) {
                    Ok(value) => value,
                    Err(shared) => shared.as_ref().clone(),
                };
                self.origins = Some(lexical.into_generated());
            }
        } else {
            self.lexical_origins = None;
        }
        self
    }
}

fn renamed_size(ast: &Ast, root: NodeId, toggles: &PassToggles) -> usize {
    if pass_enabled(toggles, "scope-renaming") {
        crate::scope_rename::measure_renamed_size(ast, root)
    } else {
        measure_size(ast, root)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct PassMask {
    low: u64,
    high: u64,
}

impl PassMask {
    fn from_toggles(toggles: &PassToggles) -> Self {
        let mut mask = Self { low: 0, high: 0 };
        for (index, &id) in OPTIMIZATION_PASS_IDS.iter().enumerate() {
            if pass_enabled(toggles, id) {
                if index < 64 {
                    mask.low |= 1_u64 << index;
                } else {
                    mask.high |= 1_u64 << (index - 64);
                }
            }
        }
        mask
    }

    #[inline]
    fn enabled(&self, id: &str) -> bool {
        let Some(index) = pass_index(id) else {
            return false;
        };
        if index < 64 {
            self.low & (1_u64 << index) != 0
        } else {
            self.high & (1_u64 << (index - 64)) != 0
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct CandidateJob {
    lexical_origins: Option<LexicalCopiedOrigins>,
    lexical_source: Option<String>,
    variant: Variant,
    aggressive: bool,
    toggles: PassMask,
    numeric_tolerance: Option<NumericTolerance>,
    exact_safe_constant_folding: bool,
    zero_cost_newlines: bool,
    order_base: usize,
    /// True only for target-size compilation. Target-free compilation must
    /// never see the speed layouts, so its winner is unchanged.
    target_speed: bool,
    /// Target character budget for target-size compilation, if any. Used
    /// only for winner-preserving layout pruning in
    /// evaluate_candidate_with_verifier; target-free jobs carry None.
    target_size: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchContext {
    lexical: bool,
    lexical_target: Option<usize>,
    property_reads_hardcoded: usize,
    core_variants: usize,
    structural_variants: usize,
    structural_names: Vec<String>,
    // Canonical jobs already evaluated by target search. The encoded context
    // carries these across the Worker boundary so they are never run twice.
    completed_batches: Vec<CandidateBatch>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateBatch {
    candidates: Vec<Candidate>,
    attempted: usize,
    parse_rejected: usize,
    semantic_rejected: usize,
}

/// Result of target search over the canonical candidate set. `NeedsFullSearch`
/// exports only remaining jobs plus the already evaluated batches. `Stopped`
/// means a checkpoint budget ended or the canonical search completed unmet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SatisficingStatus {
    Satisfied,
    Stopped,
    NeedsFullSearch,
}

#[derive(Clone)]
pub struct SatisficingAttempt {
    pub status: SatisficingStatus,
    pub result: CompileCodeResult,
    fallback: Option<(SearchContext, Vec<CandidateJob>)>,
}

impl std::fmt::Debug for SatisficingAttempt {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SatisficingAttempt")
            .field("status", &self.status)
            .field("result", &self.result)
            .finish()
    }
}

impl PartialEq for SatisficingAttempt {
    fn eq(&self, other: &Self) -> bool {
        self.status == other.status && self.result == other.result
    }
}

// Probe a bounded prefix in the coordinator, then send only the remaining
// canonical jobs to the Worker pool. This is a deterministic work budget, not
// a wall-clock limit. Completed batches stay in the search context.
const SATISFICING_MAX_CANDIDATE_JOBS: usize = 2;

/// 環境検証・ロード合法性検査・字句ルート判定を 1 回だけ実行した結果。
///
/// 検査入口と `parse_for_search` は seed 投入の判断のためにこれらの検査を
/// 先行実行する。結果を下流へ引き渡すことで、`prepare_search_from_parsed` と
/// `try_satisficing_from_parsed` が同じ検査を再実行せずに済む。特に
/// `check_load_legality` はソース全体の再パースを伴い、大型ソースでは
/// コンパイル全体の 4 割前後を占めるため、二重実行は大きな回帰になる。
#[derive(Clone, Copy)]
struct SearchPrelude {
    lexical: bool,
}

fn run_search_prelude(
    source: &str,
    ast: &Ast,
    root: NodeId,
    options: &CompileOptions,
) -> Result<SearchPrelude, String> {
    storm_lua_analysis::environment_checks::validate(
        ast,
        root,
        options.environment,
        &options.host_bindings,
    )?;
    // Load legality is judged on the source program, before any pass can
    // remove or move the constructs it depends on (candidates S10/S14).
    // The verdict mirrors the project VM's load path (dialect rewrite +
    // PUC parse), so programs the VM accepts pass unchanged.
    storm_lua_vm::load_legality::check_load_legality(source.as_bytes())?;
    Ok(SearchPrelude {
        lexical: storm_lua_analysis::environment_checks::lexical_reason(
            ast,
            options.environment,
            &options.host_bindings,
        )
        .is_some(),
    })
}

fn search_prelude(
    source: &str,
    ast: &Ast,
    root: NodeId,
    options: &CompileOptions,
    prelude: Option<SearchPrelude>,
) -> Result<SearchPrelude, String> {
    match prelude {
        Some(prelude) => Ok(prelude),
        None => run_search_prelude(source, ast, root, options),
    }
}

fn parse_for_search(
    source: &str,
    options: &CompileOptions,
) -> Result<(Ast, NodeId, Option<SearchPrelude>), String> {
    // These options select lexical-only compilation independently of the AST.
    // Keep the normal parse/validation but skip unused source-range collection.
    if options.environment == storm_lua_spec::environment::EnvironmentProfile::Extended
        || !options.host_bindings.is_empty()
    {
        let (ast, root) = parse_source(source).map_err(|error| error.to_string())?;
        return Ok((ast, root, None));
    }
    if let Some(name) = &options.origin_source {
        let (mut ast, root, positions, seed) =
            storm_lua_syntax::parser::parse_source_for_inspection(source, true)?;
        let prelude = run_search_prelude(source, &ast, root, options)?;
        if !prelude.lexical {
            seed.seed_into(&mut ast, &positions, name, source)?;
        }
        Ok((ast, root, Some(prelude)))
    } else {
        let (ast, root) = parse_source(source).map_err(|error| error.to_string())?;
        Ok((ast, root, None))
    }
}

fn print_untracked(ast: &Ast, root: NodeId, zero: bool) -> (String, u32) {
    let mut printer = Printer::new(ast, zero);
    let code = printer.output(root);
    (code, printer.newline_count())
}

pub fn prepare_search(
    source: &str,
    options: &CompileOptions,
) -> Result<(SearchContext, Vec<CandidateJob>), String> {
    prepare_search_with_dedup(source, options, true)
}

fn prepare_lexical(
    source: &str,
    ast: Ast,
    root: NodeId,
    options: &CompileOptions,
) -> Result<(SearchContext, Vec<CandidateJob>), String> {
    // Local-only renaming applies only to the _ENV lexical reason: the
    // other lexical reasons (host bindings, Extended environment) exist
    // precisely to preserve tokens, so they keep the unrenamed output.
    // Globals stay fixed (they can be observed through _ENV); only
    // locals are renamed, at the token level, with a re-lex verification
    // inside the renamed emitter and a fallback to the unrenamed output.
    let rename_plan = if options.environment
        != storm_lua_spec::environment::EnvironmentProfile::Extended
        && options.host_bindings.is_empty()
        && ast.strings.contains("_ENV")
    {
        crate::lexical_rename::lexical_rename_plan(source).filter(|plan| !plan.is_empty())
    } else {
        None
    };
    let (code, lexical_origins) = if let Some(name) = &options.origin_source {
        let (code, origins) = match &rename_plan {
            Some(plan) => storm_lua_syntax::print::lexical_minify_renamed_with_compact_origins(
                name, source, plan,
            )
            .map_err(|error| error.to_string())?,
            None => storm_lua_syntax::print::lexical_minify_with_compact_origins(name, source)
                .map_err(|error| error.to_string())?,
        };
        (code, Some(origins))
    } else {
        let code = match &rename_plan {
            Some(plan) => storm_lua_syntax::print::lexical_minify_renamed(source, plan)
                .map_err(|error| error.to_string())?,
            None => storm_lua_syntax::print::lexical_minify(source)
                .map_err(|error| error.to_string())?,
        };
        (code, None)
    };
    // `parse_for_search` already accepted the original program. The lexical
    // emitter then re-lexes its output and requires the exact same token kind,
    // spelling and source line sequence before returning it. Lua parsing is a
    // function of that token stream; building and immediately discarding a
    // second AST here cannot discover a new syntax failure. Avoid that complete
    // parser/arena pass on the conservative route.
    Ok((
        SearchContext {
            lexical: true,
            lexical_target: options.target_size,
            property_reads_hardcoded: 0,
            core_variants: 0,
            structural_variants: 1,
            structural_names: vec!["lexical".into()],
            completed_batches: Vec::new(),
        },
        vec![CandidateJob {
            lexical_origins,
            lexical_source: Some(code),
            variant: Variant {
                name: "lexical".into(),
                ast,
                root,
                passes: Vec::new(),
            },
            aggressive: false,
            toggles: PassMask { low: 0, high: 0 },
            numeric_tolerance: None,
            exact_safe_constant_folding: false,
            zero_cost_newlines: false,
            order_base: 0,
            target_speed: false,
            target_size: None,
        }],
    ))
}

fn prepare_search_with_dedup(
    source: &str,
    options: &CompileOptions,
    deduplicate: bool,
) -> Result<(SearchContext, Vec<CandidateJob>), String> {
    options.validate_pass_toggles()?;
    let (parsed_ast, parsed_root, prelude) = parse_for_search(source, options)?;
    prepare_search_from_parsed(
        source,
        options,
        deduplicate,
        parsed_ast,
        parsed_root,
        prelude,
    )
}

fn prepare_search_from_parsed(
    source: &str,
    options: &CompileOptions,
    deduplicate: bool,
    parsed_ast: Ast,
    parsed_root: NodeId,
    prelude: Option<SearchPrelude>,
) -> Result<(SearchContext, Vec<CandidateJob>), String> {
    let prelude = search_prelude(source, &parsed_ast, parsed_root, options, prelude)?;
    if prelude.lexical {
        return prepare_lexical(source, parsed_ast, parsed_root, options);
    }
    let (base_ast, base_root, property_reads_hardcoded) =
        passes::property_reads::transform_property_reads(
            &parsed_ast,
            parsed_root,
            options.property.as_ref(),
        );
    prepare_search_from_base(
        options,
        base_ast,
        base_root,
        property_reads_hardcoded,
        deduplicate,
    )
}

struct TrackedCoreState {
    ast: Ast,
    root: NodeId,
    passes: Vec<PassRecord>,
    aggressive: bool,
    toggles: PassMask,
    numeric_tolerance: Option<NumericTolerance>,
    exact_safe_constant_folding: bool,
    zero_cost_newlines: bool,
    target_speed: bool,
}

fn build_tracked_structural_variant(
    winner_structural: &str,
    tracked: TrackedCoreState,
) -> Option<Variant> {
    let TrackedCoreState {
        mut ast,
        root,
        passes,
        ..
    } = tracked;
    match winner_structural {
        "optimized:locals" => Some(Variant {
            name: winner_structural.to_string(),
            ast,
            root,
            passes,
        }),
        "optimized:root-global" => {
            let r = passes::root_globals::globalize_root_locals(&mut ast, root);
            Some(Variant {
                name: winner_structural.to_string(),
                ast,
                root: r.root,
                passes,
            })
        }
        "optimized:function-global" => {
            let r = passes::function_globalization::globalize_function_locals(&mut ast, root, 0);
            Some(Variant {
                name: winner_structural.to_string(),
                ast,
                root: r.root,
                passes,
            })
        }
        "optimized:all-global" => {
            let r1 = passes::root_globals::globalize_root_locals(&mut ast, root);
            let r2 =
                passes::function_globalization::globalize_function_locals(&mut ast, r1.root, 0);
            Some(Variant {
                name: winner_structural.to_string(),
                ast,
                root: r2.root,
                passes,
            })
        }
        other => {
            let freq = other
                .strip_prefix("optimized:hybrid-f")
                .and_then(|s| s.parse::<u32>().ok())?;
            let r1 = passes::root_globals::globalize_root_locals(&mut ast, root);
            let r2 =
                passes::function_globalization::globalize_function_locals(&mut ast, r1.root, freq);
            Some(Variant {
                name: winner_structural.to_string(),
                ast,
                root: r2.root,
                passes,
            })
        }
    }
}

fn attach_deferred_origins(
    result: &mut CompileCodeResult,
    tracked: TrackedCoreState,
    source: &str,
    options: &CompileOptions,
) -> Result<(), String> {
    if result.origins.is_some() || result.lexical_origins.is_some() {
        return Ok(());
    }
    let winner_structural = result.stats.winner_structural.clone();
    let winner_layout = result.stats.winner_layout.clone();
    let aggressive = tracked.aggressive;
    let toggles = tracked.toggles;
    let numeric_tolerance = tracked.numeric_tolerance;
    let exact_safe_constant_folding = tracked.exact_safe_constant_folding;
    let zero_cost_newlines = tracked.zero_cost_newlines;
    let target_speed = tracked.target_speed;

    if let Some(variant) = build_tracked_structural_variant(&winner_structural, tracked) {
        let tracked_job = CandidateJob {
            lexical_origins: None,
            lexical_source: None,
            variant,
            aggressive,
            toggles,
            numeric_tolerance,
            exact_safe_constant_folding,
            zero_cost_newlines,
            order_base: 0,
            target_speed,
            target_size: None,
        };
        let mut no_verifier = None;
        let batch = evaluate_candidate_internal(
            tracked_job,
            &mut no_verifier,
            Some(winner_layout.as_str()),
        )?;
        if let Some(replayed) = batch
            .candidates
            .into_iter()
            .find(|c| c.layout == winner_layout && c.code == result.code)
        {
            if let Some(deferred) = replayed.origins {
                let origins = match Arc::try_unwrap(deferred) {
                    Ok(value) => value.into_owned(),
                    Err(shared) => shared.get().clone(),
                };
                origins.validate_for_code(&result.code)?;
                result.origins = Some(origins);
                return Ok(());
            }
        }
    }

    // Defensive fallback: rebuild tracked AST from source and run full tracked
    // evaluation of the winning structural variant so correctness is guaranteed.
    let (parsed_ast, parsed_root, _) = parse_for_search(source, options)?;
    let (base_ast, base_root, property_reads_hardcoded) =
        passes::property_reads::transform_property_reads(
            &parsed_ast,
            parsed_root,
            options.property.as_ref(),
        );
    let (_, jobs, _) = prepare_search_from_base_internal(
        options,
        base_ast,
        base_root,
        property_reads_hardcoded,
        false,
        false,
    )?;
    if let Some(mut job) = jobs
        .into_iter()
        .find(|j| j.variant.name == winner_structural)
    {
        job.target_size = None;
        let mut no_verifier = None;
        let batch = evaluate_candidate_internal(job, &mut no_verifier, None)?;
        if let Some(replayed) = batch
            .candidates
            .into_iter()
            .find(|c| c.layout == winner_layout && c.code == result.code)
        {
            if let Some(deferred) = replayed.origins {
                let origins = match Arc::try_unwrap(deferred) {
                    Ok(value) => value.into_owned(),
                    Err(shared) => shared.get().clone(),
                };
                origins.validate_for_code(&result.code)?;
                result.origins = Some(origins);
                return Ok(());
            }
        }
    }
    Err("deferred origin replay failed to match winning candidate".into())
}

fn prepare_search_from_base(
    options: &CompileOptions,
    base_ast: storm_lua_syntax::ast::Ast,
    base_root: NodeId,
    property_reads_hardcoded: usize,
    deduplicate: bool,
) -> Result<(SearchContext, Vec<CandidateJob>), String> {
    let (context, jobs, _) = prepare_search_from_base_internal(
        options,
        base_ast,
        base_root,
        property_reads_hardcoded,
        deduplicate,
        false,
    )?;
    Ok((context, jobs))
}

fn prepare_search_from_base_internal(
    options: &CompileOptions,
    mut base_ast: storm_lua_syntax::ast::Ast,
    base_root: NodeId,
    property_reads_hardcoded: usize,
    deduplicate: bool,
    defer_origins: bool,
) -> Result<(SearchContext, Vec<CandidateJob>, Option<TrackedCoreState>), String> {
    let aggressive = options.mode == CompileMode::Smallest;
    let exact_safe_constant_folding = options.numeric_mode == NumericMode::Exact
        && pass_enabled(&options.pass_toggles, "constant-folding");
    let toggles = resolve_pass_toggles(&options.pass_toggles, options.numeric_mode);
    let mut initial_passes = if property_reads_hardcoded > 0 {
        vec![PassRecord {
            name: "property hardcoding".into(),
            saved: None,
            detail: Some(format!("{{\"replaced\":{property_reads_hardcoded}}}")),
            elapsed_ms: None,
        }]
    } else {
        Vec::new()
    };
    if pass_enabled(&toggles, "exact-numeric-literal-pooling") {
        let canonical =
            passes::numeric_literals::canonicalize_exact_float_literals(&mut base_ast, base_root);
        if canonical.saved.unwrap_or(0) > 0 {
            initial_passes.push(PassRecord {
                name: "exact numeric literal pooling".into(),
                saved: canonical.saved.map(|saved| saved as i64),
                detail: canonical.details.map(|parts| parts.join(";")),
                elapsed_ms: None,
            });
        }
    }

    let mut optimized_ast = base_ast;
    let mut optimized_passes = initial_passes;
    let optimized_root = core_optimize(
        &mut optimized_ast,
        base_root,
        aggressive,
        &mut optimized_passes,
        &toggles,
        options.numeric_tolerance,
        None,
    );
    let job_toggles_preview = PassMask::from_toggles(&toggles);
    let (search_core_ast, tracked_core) = if defer_origins && optimized_ast.nodes.tracks_origins() {
        let untracked = storm_lua_syntax::ast_utils::clone_without_origins(&optimized_ast);
        let tracked = TrackedCoreState {
            ast: optimized_ast,
            root: optimized_root,
            passes: optimized_passes.clone(),
            aggressive,
            toggles: job_toggles_preview,
            numeric_tolerance: options.numeric_tolerance,
            exact_safe_constant_folding,
            zero_cost_newlines: options.zero_cost_newlines,
            target_speed: options.target_size.is_some(),
        };
        (untracked, Some(tracked))
    } else {
        (optimized_ast, None)
    };
    let core_variants = vec![Variant {
        name: "optimized".into(),
        ast: search_core_ast,
        root: optimized_root,
        passes: optimized_passes,
    }];

    let core_variants_len = core_variants.len();
    let mut structural = Vec::<Variant>::new();
    let root_global_enabled = pass_enabled(&toggles, "root-local-globalization");
    let func_global_enabled = pass_enabled(&toggles, "function-local-globalization");
    let hybrid_enabled = pass_enabled(&toggles, "hybrid-function-local-globalization");
    for variant in core_variants {
        let Variant {
            name: variant_name,
            ast: variant_ast,
            root: variant_root,
            passes: variant_passes,
        } = variant;

        let root_global = if root_global_enabled {
            let mut ast = variant_ast.clone();
            let result = passes::root_globals::globalize_root_locals(&mut ast, variant_root);
            Some((ast, result.root))
        } else {
            None
        };

        let func_global_variant = if func_global_enabled {
            let mut ast = variant_ast.clone();
            let result = passes::function_globalization::globalize_function_locals(
                &mut ast,
                variant_root,
                0,
            );
            Some(Variant {
                name: format!("{variant_name}:function-global"),
                ast,
                root: result.root,
                passes: variant_passes.clone(),
            })
        } else {
            None
        };

        // Move `variant_ast` into the `locals` variant (no clone).
        structural.push(Variant {
            name: format!("{variant_name}:locals"),
            ast: variant_ast,
            root: variant_root,
            passes: variant_passes.clone(),
        });

        if let Some((root_ast, root_root)) = root_global {
            if let Some(func_variant) = func_global_variant {
                let mut all_ast = root_ast.clone();
                let all = passes::function_globalization::globalize_function_locals(
                    &mut all_ast,
                    root_root,
                    0,
                );
                let all_root = all.root;

                let mut hybrids = Vec::new();
                if hybrid_enabled {
                    for minimum_frequency in [2_u32, 3, 5, 8] {
                        let mut hybrid_ast = root_ast.clone();
                        let hybrid = passes::function_globalization::globalize_function_locals(
                            &mut hybrid_ast,
                            root_root,
                            minimum_frequency,
                        );
                        hybrids.push(Variant {
                            name: format!("{variant_name}:hybrid-f{minimum_frequency}"),
                            ast: hybrid_ast,
                            root: hybrid.root,
                            passes: variant_passes.clone(),
                        });
                    }
                }

                // Preserve exact candidate order: root-global, function-global, all-global, hybrids.
                structural.push(Variant {
                    name: format!("{variant_name}:root-global"),
                    ast: root_ast,
                    root: root_root,
                    passes: variant_passes.clone(),
                });
                structural.push(func_variant);
                structural.push(Variant {
                    name: format!("{variant_name}:all-global"),
                    ast: all_ast,
                    root: all_root,
                    passes: variant_passes,
                });
                structural.extend(hybrids);
            } else {
                structural.push(Variant {
                    name: format!("{variant_name}:root-global"),
                    ast: root_ast,
                    root: root_root,
                    passes: variant_passes,
                });
            }
        } else if let Some(func_variant) = func_global_variant {
            structural.push(func_variant);
        }
    }

    let requested = options.search_beam_width.clamp(1, 16) as usize;
    let structural_total = structural.len();
    let mut searched_structural = structural;
    // A target is a size objective, not permission to discard candidates.
    // Unmet targets must retain the exhaustive winner even when the caller
    // carries a fast-search preference. Target-free fast mode keeps its bound.
    if options.target_size.is_none()
        && options.search_mode == SearchMode::Fast
        && searched_structural.len() > requested
    {
        let mut ranked = searched_structural
            .into_iter()
            .enumerate()
            .map(|(index, candidate)| {
                let estimated = renamed_size(&candidate.ast, candidate.root, &toggles);
                (estimated, index, candidate)
            })
            .collect::<Vec<_>>();
        ranked.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
        searched_structural = ranked
            .into_iter()
            .take(requested)
            .map(|(_, _, candidate)| candidate)
            .collect();
    }
    // Deduplicate structurally identical jobs after beam selection. Compare
    // the complete arena and interner, not printed text or an approximate hash.
    // Options are shared by all jobs here. The first occurrence retains the
    // original tie order; we skip duplicate work, not a distinct optimization.
    let mut unique = Vec::<Variant>::with_capacity(searched_structural.len());
    for variant in searched_structural {
        if !deduplicate
            || !unique
                .iter()
                .any(|v| v.root == variant.root && v.ast == variant.ast)
        {
            unique.push(variant);
        }
    }
    let searched_structural = unique;
    let structural_names = searched_structural
        .iter()
        .map(|variant| variant.name.clone())
        .collect::<Vec<_>>();
    let job_toggles = PassMask::from_toggles(&toggles);
    // Extra layouts exist only in target-size mode: the localized
    // alias layout and, on top of it, the LICM layout, each with a full
    // S1 variant, a first-group-only partial S1 variant, an MR
    // variant, an SMC variant, a first-group-only partial SMC
    // variant, composite S1+SMC / MR+SMC variants (SMC on top of
    // the S1 / MR layout, offered only when both passes fire), and
    // partial composite variants (full S1 / MR with first-group-only
    // SMC, offered only when the full composite cached more than
    // one SMC group).
    // Order bases
    // must stay disjoint across jobs even when a job produces no LICM
    // layout.
    let layouts_per_job = if job_toggles.enabled("api-alias-optimization") {
        if options.target_size.is_some() {
            20
        } else {
            2
        }
    } else {
        1
    };
    let jobs = searched_structural
        .into_iter()
        .enumerate()
        .map(|(index, variant)| CandidateJob {
            lexical_origins: None,
            lexical_source: None,
            variant,
            aggressive,
            toggles: job_toggles,
            numeric_tolerance: options.numeric_tolerance,
            exact_safe_constant_folding,
            zero_cost_newlines: options.zero_cost_newlines,
            order_base: index * layouts_per_job,
            target_speed: options.target_size.is_some(),
            target_size: options.target_size,
        })
        .collect::<Vec<_>>();
    Ok((
        SearchContext {
            lexical: false,
            // The target is part of the search specification: winner
            // selection ranks by speed within the target only when the
            // context carries it. The context crosses serialization to
            // Worker routes, so dropping the target here silently changed
            // the winner on the resume route (plain size minimization
            // instead of target ranking). `prepare_lexical` already
            // carries `options.target_size` the same way.
            lexical_target: options.target_size,
            property_reads_hardcoded,
            core_variants: core_variants_len,
            structural_variants: structural_total,
            structural_names,
            completed_batches: Vec::new(),
        },
        jobs,
        tracked_core,
    ))
}

fn run_cached_pass_sequence<F>(ast: &mut Ast, root: &mut NodeId, count: usize, mut dispatch: F)
where
    F: FnMut(usize, &AnalysisCache<'_>) -> CachedPassOutcome,
{
    let mut step = 0usize;
    while step < count {
        let mut pending: Option<(Ast, NodeId)> = None;
        {
            let res_storage = AnalysisResolutionStorage::new();
            let effects_storage = AnalysisEffectsStorage::new();
            let cache = AnalysisCache::new(ast, *root, &res_storage, &effects_storage);
            while step < count {
                let current = step;
                step += 1;
                if let CachedPassOutcome::Replaced { ast: next, result } = dispatch(current, &cache)
                {
                    pending = Some((next, result.root));
                    break;
                }
            }
        }
        if let Some((next, next_root)) = pending {
            *ast = next;
            *root = next_root;
        }
    }
}

fn run_relaxed_carrier_pair_from_cache(
    cache: &AnalysisCache<'_>,
    enable_reuse: bool,
) -> Option<(Ast, NodeId)> {
    let mut owned_ast: Option<Ast> = None;
    let mut current_root = cache.root();

    if enable_reuse {
        if let CachedPassOutcome::Replaced { ast, result } =
            passes::available_expressions::reuse_available_expressions_barrier_relaxed_cached(cache)
        {
            let reused_count = result
                .details
                .as_ref()
                .and_then(|details| details.first())
                .and_then(|detail| detail.strip_prefix("reused="))
                .and_then(|count| count.parse::<usize>().ok())
                .unwrap_or(0);
            if reused_count > 0 {
                current_root = result.root;
                owned_ast = Some(ast);
            }
        }
    }

    if let Some(mut ast) = owned_ast {
        let relaxed = passes::available_expressions::synthesize_pure_call_carriers_relaxed_barrier(
            &mut ast,
            current_root,
        );
        return Some((ast, relaxed.root));
    }

    if let CachedPassOutcome::Replaced { ast, result } =
        passes::available_expressions::synthesize_pure_call_carriers_relaxed_barrier_cached(cache)
    {
        let relaxed_count = result
            .details
            .as_ref()
            .and_then(|details| details.first())
            .and_then(|detail| detail.strip_prefix("synthesized="))
            .and_then(|count| count.parse::<usize>().ok())
            .unwrap_or(0);
        if relaxed_count > 0 {
            return Some((ast, result.root));
        }
    }

    None
}

struct SpeedLayoutNames {
    base: &'static str,
    s1_smc: &'static str,
    s1_smc_partial: &'static str,
    s1: &'static str,
    s1_partial: &'static str,
    mr_smc: &'static str,
    mr_smc_partial: &'static str,
    mr: &'static str,
    smc: &'static str,
    smc_partial: &'static str,
}

const LOCALIZED_LAYOUT_NAMES: SpeedLayoutNames = SpeedLayoutNames {
    base: "joint-api-local",
    s1_smc: "joint-api-local-s1-smc",
    s1_smc_partial: "joint-api-local-s1-smc-partial",
    s1: "joint-api-local-s1",
    s1_partial: "joint-api-local-s1-partial",
    mr_smc: "joint-api-local-mr-smc",
    mr_smc_partial: "joint-api-local-mr-smc-partial",
    mr: "joint-api-local-mr",
    smc: "joint-api-local-smc",
    smc_partial: "joint-api-local-smc-partial",
};

const LICM_LAYOUT_NAMES: SpeedLayoutNames = SpeedLayoutNames {
    base: "joint-api-local-licm",
    s1_smc: "joint-api-local-licm-s1-smc",
    s1_smc_partial: "joint-api-local-licm-s1-smc-partial",
    s1: "joint-api-local-licm-s1",
    s1_partial: "joint-api-local-licm-s1-partial",
    mr_smc: "joint-api-local-licm-mr-smc",
    mr_smc_partial: "joint-api-local-licm-mr-smc-partial",
    mr: "joint-api-local-licm-mr",
    smc: "joint-api-local-licm-smc",
    smc_partial: "joint-api-local-licm-smc-partial",
};

fn push_localized_speed_layouts(
    layouts: &mut Vec<(&'static str, Ast, NodeId, Vec<String>)>,
    base_ast: Ast,
    base_root: NodeId,
    aliases: Vec<String>,
    names: SpeedLayoutNames,
) {
    let mut derived = Vec::<(&'static str, Ast, NodeId, Vec<String>)>::new();
    {
        let speed_resolution = storm_lua_analysis::resolver::resolve(&base_ast, base_root);
        let speed_effects = storm_lua_analysis::effects::EffectAnalyzer::new(
            &base_ast,
            &speed_resolution,
            base_root,
            true,
        );
        let speed_mutated = storm_lua_analysis::effects::mutated_builtin_roots(
            &base_ast,
            &speed_resolution,
            base_root,
        );
        let speed_analysis = passes::speed_analysis::SpeedAnalysis {
            resolution: &speed_resolution,
            effects: &speed_effects,
            mutated: &speed_mutated,
        };

        let (s1_out, s1_cached, _) =
            passes::single_member_cache::try_cache_single_member_calls_post_alias_with_analysis(
                &base_ast,
                base_root,
                &speed_analysis,
            );
        if s1_cached > 0 {
            if let Some(s1_ast) = s1_out {
                let s1_res = storm_lua_analysis::resolver::resolve(&s1_ast, base_root);
                let (s1_smc_out, s1_smc_cached, s1_smc) =
                    passes::straightline_member_reads::try_cache_straightline_member_reads_with_resolution(
                        &s1_ast,
                        base_root,
                        &s1_res,
                    );
                if s1_smc_cached > 0 {
                    if let Some(s1_smc_ast) = s1_smc_out {
                        derived.push((names.s1_smc, s1_smc_ast, s1_smc.root, aliases.clone()));
                    }
                }
                if s1_smc_cached > 1 {
                    let (s1_smc_partial_out, s1_smc_partial_cached, s1_smc_partial) =
                        passes::straightline_member_reads::try_cache_straightline_member_reads_partial_with_resolution(
                            &s1_ast,
                            base_root,
                            &s1_res,
                        );
                    if s1_smc_partial_cached > 0 {
                        if let Some(s1_smc_partial_ast) = s1_smc_partial_out {
                            derived.push((
                                names.s1_smc_partial,
                                s1_smc_partial_ast,
                                s1_smc_partial.root,
                                aliases.clone(),
                            ));
                        }
                    }
                }
                derived.push((names.s1, s1_ast, base_root, aliases.clone()));
            }
        }
        if s1_cached > 1 {
            let (s1_partial_out, s1_partial_cached, s1_partial) =
                passes::single_member_cache::try_cache_single_member_calls_post_alias_partial_with_analysis(
                    &base_ast,
                    base_root,
                    &speed_analysis,
                );
            if s1_partial_cached > 0 {
                if let Some(s1_partial_ast) = s1_partial_out {
                    derived.push((
                        names.s1_partial,
                        s1_partial_ast,
                        s1_partial.root,
                        aliases.clone(),
                    ));
                }
            }
        }

        let (mr_out, mr_cached, mr) =
            passes::loop_member_reads::try_cache_loop_member_reads_with_analysis(
                &base_ast,
                base_root,
                &speed_analysis,
            );
        if mr_cached > 0 {
            if let Some(mr_ast) = mr_out {
                let mr_res = storm_lua_analysis::resolver::resolve(&mr_ast, mr.root);
                let (mr_smc_out, mr_smc_cached, mr_smc) =
                    passes::straightline_member_reads::try_cache_straightline_member_reads_with_resolution(
                        &mr_ast,
                        mr.root,
                        &mr_res,
                    );
                if mr_smc_cached > 0 {
                    if let Some(mr_smc_ast) = mr_smc_out {
                        derived.push((names.mr_smc, mr_smc_ast, mr_smc.root, aliases.clone()));
                    }
                }
                if mr_smc_cached > 1 {
                    let (mr_smc_partial_out, mr_smc_partial_cached, mr_smc_partial) =
                        passes::straightline_member_reads::try_cache_straightline_member_reads_partial_with_resolution(
                            &mr_ast,
                            mr.root,
                            &mr_res,
                        );
                    if mr_smc_partial_cached > 0 {
                        if let Some(mr_smc_partial_ast) = mr_smc_partial_out {
                            derived.push((
                                names.mr_smc_partial,
                                mr_smc_partial_ast,
                                mr_smc_partial.root,
                                aliases.clone(),
                            ));
                        }
                    }
                }
                derived.push((names.mr, mr_ast, mr.root, aliases.clone()));
            }
        }

        let (smc_out, smc_cached, smc) =
            passes::straightline_member_reads::try_cache_straightline_member_reads_with_resolution(
                &base_ast,
                base_root,
                &speed_resolution,
            );
        if smc_cached > 0 {
            if let Some(smc_ast) = smc_out {
                derived.push((names.smc, smc_ast, smc.root, aliases.clone()));
            }
        }
        if smc_cached > 1 {
            let (smc_partial_out, smc_partial_cached, smc_partial) =
                passes::straightline_member_reads::try_cache_straightline_member_reads_partial_with_resolution(
                    &base_ast,
                    base_root,
                    &speed_resolution,
                );
            if smc_partial_cached > 0 {
                if let Some(smc_partial_ast) = smc_partial_out {
                    derived.push((
                        names.smc_partial,
                        smc_partial_ast,
                        smc_partial.root,
                        aliases.clone(),
                    ));
                }
            }
        }
    }
    layouts.push((names.base, base_ast, base_root, aliases));
    layouts.extend(derived);
}

fn push_targeted_speed_layout(
    layouts: &mut Vec<(&'static str, Ast, NodeId, Vec<String>)>,
    base_ast: Ast,
    base_root: NodeId,
    aliases: Vec<String>,
    names: SpeedLayoutNames,
    target_layout: &str,
) {
    if target_layout == names.base {
        layouts.push((names.base, base_ast, base_root, aliases));
        return;
    }
    if target_layout == names.smc {
        let speed_resolution = storm_lua_analysis::resolver::resolve(&base_ast, base_root);
        let (smc_out, smc_cached, smc) =
            passes::straightline_member_reads::try_cache_straightline_member_reads_with_resolution(
                &base_ast,
                base_root,
                &speed_resolution,
            );
        if smc_cached > 0 {
            if let Some(smc_ast) = smc_out {
                layouts.push((names.smc, smc_ast, smc.root, aliases));
            }
        }
        return;
    }
    if target_layout == names.smc_partial {
        let speed_resolution = storm_lua_analysis::resolver::resolve(&base_ast, base_root);
        let (smc_partial_out, smc_partial_cached, smc_partial) =
            passes::straightline_member_reads::try_cache_straightline_member_reads_partial_with_resolution(
                &base_ast,
                base_root,
                &speed_resolution,
            );
        if smc_partial_cached > 0 {
            if let Some(smc_partial_ast) = smc_partial_out {
                layouts.push((
                    names.smc_partial,
                    smc_partial_ast,
                    smc_partial.root,
                    aliases,
                ));
            }
        }
        return;
    }

    let speed_resolution = storm_lua_analysis::resolver::resolve(&base_ast, base_root);
    let speed_effects = storm_lua_analysis::effects::EffectAnalyzer::new(
        &base_ast,
        &speed_resolution,
        base_root,
        true,
    );
    let speed_mutated =
        storm_lua_analysis::effects::mutated_builtin_roots(&base_ast, &speed_resolution, base_root);
    let speed_analysis = passes::speed_analysis::SpeedAnalysis {
        resolution: &speed_resolution,
        effects: &speed_effects,
        mutated: &speed_mutated,
    };

    if target_layout == names.s1
        || target_layout == names.s1_smc
        || target_layout == names.s1_smc_partial
    {
        let (s1_out, s1_cached, _) =
            passes::single_member_cache::try_cache_single_member_calls_post_alias_with_analysis(
                &base_ast,
                base_root,
                &speed_analysis,
            );
        if s1_cached > 0 {
            if let Some(s1_ast) = s1_out {
                if target_layout == names.s1 {
                    layouts.push((names.s1, s1_ast, base_root, aliases));
                } else if target_layout == names.s1_smc {
                    let s1_res = storm_lua_analysis::resolver::resolve(&s1_ast, base_root);
                    let (s1_smc_out, s1_smc_cached, s1_smc) =
                        passes::straightline_member_reads::try_cache_straightline_member_reads_with_resolution(
                            &s1_ast,
                            base_root,
                            &s1_res,
                        );
                    if s1_smc_cached > 0 {
                        if let Some(s1_smc_ast) = s1_smc_out {
                            layouts.push((names.s1_smc, s1_smc_ast, s1_smc.root, aliases));
                        }
                    }
                } else {
                    let s1_res = storm_lua_analysis::resolver::resolve(&s1_ast, base_root);
                    let (s1_smc_partial_out, s1_smc_partial_cached, s1_smc_partial) =
                        passes::straightline_member_reads::try_cache_straightline_member_reads_partial_with_resolution(
                            &s1_ast,
                            base_root,
                            &s1_res,
                        );
                    if s1_smc_partial_cached > 0 {
                        if let Some(s1_smc_partial_ast) = s1_smc_partial_out {
                            layouts.push((
                                names.s1_smc_partial,
                                s1_smc_partial_ast,
                                s1_smc_partial.root,
                                aliases,
                            ));
                        }
                    }
                }
            }
        }
        return;
    }

    if target_layout == names.s1_partial {
        let (s1_partial_out, s1_partial_cached, s1_partial) =
            passes::single_member_cache::try_cache_single_member_calls_post_alias_partial_with_analysis(
                &base_ast,
                base_root,
                &speed_analysis,
            );
        if s1_partial_cached > 0 {
            if let Some(s1_partial_ast) = s1_partial_out {
                layouts.push((names.s1_partial, s1_partial_ast, s1_partial.root, aliases));
            }
        }
        return;
    }

    if target_layout == names.mr
        || target_layout == names.mr_smc
        || target_layout == names.mr_smc_partial
    {
        let (mr_out, mr_cached, mr) =
            passes::loop_member_reads::try_cache_loop_member_reads_with_analysis(
                &base_ast,
                base_root,
                &speed_analysis,
            );
        if mr_cached > 0 {
            if let Some(mr_ast) = mr_out {
                if target_layout == names.mr {
                    layouts.push((names.mr, mr_ast, mr.root, aliases));
                } else if target_layout == names.mr_smc {
                    let mr_res = storm_lua_analysis::resolver::resolve(&mr_ast, mr.root);
                    let (mr_smc_out, mr_smc_cached, mr_smc) =
                        passes::straightline_member_reads::try_cache_straightline_member_reads_with_resolution(
                            &mr_ast,
                            mr.root,
                            &mr_res,
                        );
                    if mr_smc_cached > 0 {
                        if let Some(mr_smc_ast) = mr_smc_out {
                            layouts.push((names.mr_smc, mr_smc_ast, mr_smc.root, aliases));
                        }
                    }
                } else {
                    let mr_res = storm_lua_analysis::resolver::resolve(&mr_ast, mr.root);
                    let (mr_smc_partial_out, mr_smc_partial_cached, mr_smc_partial) =
                        passes::straightline_member_reads::try_cache_straightline_member_reads_partial_with_resolution(
                            &mr_ast,
                            mr.root,
                            &mr_res,
                        );
                    if mr_smc_partial_cached > 0 {
                        if let Some(mr_smc_partial_ast) = mr_smc_partial_out {
                            layouts.push((
                                names.mr_smc_partial,
                                mr_smc_partial_ast,
                                mr_smc_partial.root,
                                aliases,
                            ));
                        }
                    }
                }
            }
        }
    }
}

fn evaluate_candidate_with_verifier(
    job: CandidateJob,
    verify_candidate: &mut Option<&mut dyn FnMut(&str) -> bool>,
) -> Result<CandidateBatch, String> {
    evaluate_candidate_internal(job, verify_candidate, None)
}

fn evaluate_candidate_internal(
    mut job: CandidateJob,
    verify_candidate: &mut Option<&mut dyn FnMut(&str) -> bool>,
    only_layout: Option<&str>,
) -> Result<CandidateBatch, String> {
    if let Some(code) = job.lexical_source.take() {
        if let Some(verify) = verify_candidate.as_deref_mut() {
            if !verify(&code) {
                return Ok(CandidateBatch {
                    candidates: Vec::new(),
                    attempted: 1,
                    parse_rejected: 0,
                    semantic_rejected: 1,
                });
            }
        }
        // This job is consumed, not shared. Retain the already completed
        // lexical code and mapping vectors rather than cloning both payloads.
        let size = target_char_size(&code);
        return Ok(CandidateBatch {
            candidates: vec![Candidate {
                origins: None,
                lexical_origins: job.lexical_origins.map(Arc::new),
                structural: "lexical".into(),
                layout: "tokens".into(),
                code,
                size,
                order: 0,
                passes: Vec::new(),
                aliases: Vec::new(),
                zero_cost_newlines: 0,
            }],
            attempted: 1,
            parse_rejected: 0,
            semantic_rejected: 0,
        });
    }
    let mut candidates = Vec::<Candidate>::new();
    let mut attempted = 0usize;
    let mut parse_rejected = 0usize;
    let mut semantic_rejected = 0usize;

    let CandidateJob {
        lexical_origins: _,
        lexical_source: _,
        variant: structural_candidate,
        aggressive,
        toggles,
        numeric_tolerance,
        exact_safe_constant_folding,
        zero_cost_newlines,
        order_base,
        target_speed,
        target_size,
    } = job;
    let structural_name = structural_candidate.name;
    let structural_passes = structural_candidate.passes;
    let mut ast = structural_candidate.ast;
    let mut root = structural_candidate.root;

    run_cached_pass_sequence(&mut ast, &mut root, 23, |step, cache| match step {
        0 if toggles.enabled("destructive-radix-helper-synthesis") => {
            passes::radix_helpers::synthesize_destructive_radix_helpers_cached(cache, aggressive, 4)
        }
        1 if toggles.enabled("destructive-radix-terminal-reuse") => {
            passes::radix_helpers::reuse_terminal_radix_quotients_cached(cache, aggressive, 8)
        }
        2 if toggles.enabled("coefficient-carrier-synthesis") => {
            passes::coefficient_carriers::synthesize_coefficient_carriers_cached(
                cache, aggressive, 8,
            )
        }
        3 if toggles.enabled("destructive-result-globalization") => {
            passes::destructive_results::globalize_destructive_results_with_options_cached(
                cache, aggressive, 8,
            )
        }
        4 if toggles.enabled("ordered-screen-loop-synthesis") => {
            let periodic = toggles.enabled("periodic-screen-loop-synthesis");
            passes::screen_loops::synthesize_screen_loops_cached(cache, periodic)
        }
        5 if toggles.enabled("redundant-output-store-elimination") => {
            passes::output_stores::eliminate_redundant_output_stores_cached(cache)
        }
        6 if toggles.enabled("negated-comparison-inversion") => {
            passes::negated_comparison::invert_negated_comparisons_cached(cache)
        }
        7 if toggles.enabled("straightline-arithmetic-cse") => {
            passes::arithmetic_cse::cse_straightline_arithmetic_cached(cache)
        }
        8 if toggles.enabled("output-sequence-loop-synthesis") => {
            passes::output_loops::synthesize_output_loops_cached(cache)
        }
        9 if toggles.enabled("uniform-table-fill-scalarization") => {
            passes::uniform_tables::scalarize_uniform_fill_tables_cached(cache)
        }
        10 if toggles.enabled("global-store-cleanup") => {
            passes::global_stores::cleanup_global_stores_with_options_cached(cache, aggressive)
        }
        11 if toggles.enabled("equal-scratch-value-coalescing") => {
            passes::scratch_coalescing::coalesce_equal_scratch_values_cached(cache)
        }
        12 if toggles.enabled("single-use-global-forwarding") => {
            passes::single_use_forwarding::forward_single_use_globals_cached(cache)
        }
        13 if toggles.enabled("temporary-global-packing") => {
            passes::temporary_globals::pack_temporary_globals_cached(cache)
        }
        14 if toggles.enabled("global-store-cleanup") => {
            passes::global_stores::cleanup_global_stores_with_options_cached(cache, aggressive)
        }
        15 if toggles.enabled("immutable-carrier-synthesis") => {
            passes::immutable_synthesis::synthesize_immutable_carriers_with_options_cached(
                cache, aggressive, 8,
            )
        }
        16 if toggles.enabled("available-expression-reuse") => {
            passes::available_expressions::reuse_available_expressions_cached(cache)
        }
        17 if toggles.enabled("pure-call-carrier-synthesis") => {
            passes::available_expressions::synthesize_pure_call_carriers_cached(cache)
        }
        18 if toggles.enabled("literal-call-folding") => {
            passes::inline_functions::fold_literal_function_calls_cached(cache, aggressive)
        }
        19 if toggles.enabled("split-sign-recomposition-elimination") => {
            passes::split_sign::eliminate_split_sign_recomposition_cached(cache, aggressive)
        }
        20 if toggles.enabled("else-default-hoisting") => {
            passes::default_hoisting::hoist_else_defaults_with_options_cached(cache, aggressive, 8)
        }
        21 if toggles.enabled("screen-button-outlining") => {
            passes::screen_buttons::outline_screen_buttons_cached(cache, aggressive)
        }
        22 if toggles.enabled("callback-exclusive-function-slotting") => {
            passes::callback_slots::slot_callback_exclusive_functions_cached(cache)
        }
        _ => CachedPassOutcome::unchanged(),
    });

    let phase_ast = ast;
    let phase_root = root;
    let mut layouts = Vec::<(&'static str, Ast, NodeId, Vec<String>)>::new();
    // Target-size only: the joint-api layout and the localized layout
    // run the alias pass over the same phase tree (the localized base is
    // the phase tree unless relaxed carrier synthesis replaces it
    // below), so the pass's first analysis — origin-less clone,
    // resolution, effect analysis, builtin-use scan — is built once
    // here and shared by both calls. The analysis is a deterministic
    // pure function of the source tree and root, and a deep clone
    // carries identical node/symbol tables, so the shared values equal
    // what each call would compute on its own; no selection or output
    // changes (see passes::api_aliases::ApiAliasAnalysis).
    let want_none = only_layout.is_none_or(|target| target == "none");
    let want_joint_api = only_layout.is_none_or(|target| target == "joint-api");
    let want_barrier_relaxed = only_layout.is_none_or(|target| {
        target == "none-barrier-relaxed" || target == "joint-api-barrier-relaxed"
    });
    let want_localized = only_layout.is_none_or(|target| {
        target == LOCALIZED_LAYOUT_NAMES.base
            || (target.starts_with("joint-api-local-")
                && !target.starts_with("joint-api-local-licm"))
    });
    let want_licm = only_layout.is_none_or(|target| {
        target == LICM_LAYOUT_NAMES.base || target.starts_with("joint-api-local-licm-")
    });
    let alias_shared_source =
        if only_layout.is_none() && target_speed && toggles.enabled("api-alias-optimization") {
            Some(storm_lua_syntax::ast_utils::clone_without_origins(
                &phase_ast,
            ))
        } else {
            None
        };
    let alias_shared_resolution = alias_shared_source
        .as_ref()
        .map(|source| storm_lua_analysis::resolver::resolve(source, phase_root));
    let alias_analysis = match (&alias_shared_source, &alias_shared_resolution) {
        (Some(source), Some(resolution)) => Some(passes::api_aliases::ApiAliasAnalysis::new(
            source, resolution, phase_root,
        )),
        _ => None,
    };
    if want_none {
        if toggles.enabled("scope-renaming") {
            let renamed = scope_rename_fast(&phase_ast, phase_root);
            layouts.push(("none", renamed.ast, renamed.root, Vec::new()));
        } else {
            layouts.push(("none", phase_ast.clone(), phase_root, Vec::new()));
        }
    }
    if want_joint_api && toggles.enabled("api-alias-optimization") {
        let mut alias_ast = phase_ast.clone();
        let alias = match &alias_analysis {
            Some(analysis) => passes::api_aliases::optimize_api_aliases_with_analysis(
                &mut alias_ast,
                phase_root,
                analysis,
            ),
            None => passes::api_aliases::optimize_api_aliases(&mut alias_ast, phase_root),
        };
        let aliases = alias.details.clone().unwrap_or_default();
        layouts.push(("joint-api", alias_ast, alias.root, aliases));
    }
    // Target-free only: barrier-relaxed carrier synthesis as *additional*
    // layout candidates, not as a phase replacement. Cycles 42/44 showed
    // that relaxing the strict synthesis barrier in place perturbs
    // downstream alias selection and moves the size-minimal winner
    // (+14 characters on two corpus files, -6 on one). The scratch clone
    // is adopted only when synthesis fires, and target-free selection is
    // plain size minimization (see select_best_candidates), so the new
    // candidates can only win when they are smaller; the previous layouts
    // stay available and the winner size never regresses. Ties keep the
    // earlier layout (the new layouts are pushed last), so same-size
    // speed wins are deliberately left for a later decision. In
    // target-size mode this block is skipped: the target layouts already
    // run the relaxed-barrier synthesis on their scratch clones.
    // Lazily populated shared analysis over `(&phase_ast, phase_root)` for
    // barrier-relaxed carrier synthesis/reuse and LICM, avoiding speculative
    // `phase_ast.clone()` and redundant `resolve()`/`EffectAnalyzer::new()` calls
    // when those passes find no opportunities.
    {
        let phase_res_storage = AnalysisResolutionStorage::new();
        let phase_effects_storage = AnalysisEffectsStorage::new();
        let phase_cache = AnalysisCache::new(
            &phase_ast,
            phase_root,
            &phase_res_storage,
            &phase_effects_storage,
        );

        if !target_speed && toggles.enabled("pure-call-carrier-synthesis") && want_barrier_relaxed {
            let outcome =
                passes::available_expressions::synthesize_pure_call_carriers_barrier_relaxed_cached(
                    &phase_cache,
                );
            if let CachedPassOutcome::Replaced {
                ast: relaxed_ast,
                result: relaxed,
            } = outcome
            {
                let relaxed_count = relaxed
                    .details
                    .as_ref()
                    .and_then(|details| details.first())
                    .and_then(|detail| detail.strip_prefix("synthesized="))
                    .and_then(|count| count.parse::<usize>().ok())
                    .unwrap_or(0);
                if relaxed_count > 0 {
                    let api_enabled = toggles.enabled("api-alias-optimization");
                    if toggles.enabled("scope-renaming") {
                        let renamed = scope_rename_fast(&relaxed_ast, relaxed.root);
                        layouts.push((
                            "none-barrier-relaxed",
                            renamed.ast,
                            renamed.root,
                            Vec::new(),
                        ));
                        if api_enabled {
                            let mut alias_ast = relaxed_ast;
                            let alias = passes::api_aliases::optimize_api_aliases(
                                &mut alias_ast,
                                relaxed.root,
                            );
                            let aliases = alias.details.clone().unwrap_or_default();
                            layouts.push((
                                "joint-api-barrier-relaxed",
                                alias_ast,
                                alias.root,
                                aliases,
                            ));
                        }
                    } else if api_enabled {
                        let mut alias_ast = relaxed_ast.clone();
                        let alias =
                            passes::api_aliases::optimize_api_aliases(&mut alias_ast, relaxed.root);
                        let aliases = alias.details.clone().unwrap_or_default();
                        layouts.push((
                            "none-barrier-relaxed",
                            relaxed_ast,
                            relaxed.root,
                            Vec::new(),
                        ));
                        layouts.push(("joint-api-barrier-relaxed", alias_ast, alias.root, aliases));
                    } else {
                        layouts.push((
                            "none-barrier-relaxed",
                            relaxed_ast,
                            relaxed.root,
                            Vec::new(),
                        ));
                    }
                }
            }
        }
        if target_speed && toggles.enabled("api-alias-optimization") && want_localized {
            let (mut alias_ast, alias_root, alias_base_shared) =
                if toggles.enabled("pure-call-carrier-synthesis") {
                    match run_relaxed_carrier_pair_from_cache(
                        &phase_cache,
                        toggles.enabled("available-expression-reuse"),
                    ) {
                        Some((relaxed_ast, relaxed_root)) => (relaxed_ast, relaxed_root, false),
                        None => (phase_ast.clone(), phase_root, alias_analysis.is_some()),
                    }
                } else {
                    (phase_ast.clone(), phase_root, alias_analysis.is_some())
                };
            let alias = match &alias_analysis {
                Some(analysis) if alias_base_shared => {
                    passes::api_aliases::optimize_api_aliases_localized_with_analysis(
                        &mut alias_ast,
                        alias_root,
                        analysis,
                    )
                }
                _ => {
                    passes::api_aliases::optimize_api_aliases_localized(&mut alias_ast, alias_root)
                }
            };
            let aliases = alias.details.clone().unwrap_or_default();
            if let Some(target_layout) = only_layout {
                push_targeted_speed_layout(
                    &mut layouts,
                    alias_ast,
                    alias.root,
                    aliases,
                    LOCALIZED_LAYOUT_NAMES,
                    target_layout,
                );
            } else {
                push_localized_speed_layouts(
                    &mut layouts,
                    alias_ast,
                    alias.root,
                    aliases,
                    LOCALIZED_LAYOUT_NAMES,
                );
            }
        }
        if target_speed && toggles.enabled("api-alias-optimization") && want_licm {
            let (licm_out, hoisted, licm) =
                passes::loop_invariant::try_hoist_loop_invariant_host_reads_cached(&phase_cache);
            if hoisted > 0 {
                if let Some(mut licm_ast) = licm_out {
                    let mut licm_root = licm.root;
                    if toggles.enabled("pure-call-carrier-synthesis") {
                        let licm_res_storage = AnalysisResolutionStorage::new();
                        let licm_effects_storage = AnalysisEffectsStorage::new();
                        let licm_cache = AnalysisCache::new(
                            &licm_ast,
                            licm_root,
                            &licm_res_storage,
                            &licm_effects_storage,
                        );
                        if let Some((relaxed_ast, relaxed_root)) =
                            run_relaxed_carrier_pair_from_cache(
                                &licm_cache,
                                toggles.enabled("available-expression-reuse"),
                            )
                        {
                            licm_ast = relaxed_ast;
                            licm_root = relaxed_root;
                        }
                    }
                    let alias = passes::api_aliases::optimize_api_aliases_localized(
                        &mut licm_ast,
                        licm_root,
                    );
                    let aliases = alias.details.clone().unwrap_or_default();
                    if let Some(target_layout) = only_layout {
                        push_targeted_speed_layout(
                            &mut layouts,
                            licm_ast,
                            alias.root,
                            aliases,
                            LICM_LAYOUT_NAMES,
                            target_layout,
                        );
                    } else {
                        push_localized_speed_layouts(
                            &mut layouts,
                            licm_ast,
                            alias.root,
                            aliases,
                            LICM_LAYOUT_NAMES,
                        );
                    }
                }
            }
        }
    }
    drop(alias_analysis);
    drop(alias_shared_resolution);
    drop(alias_shared_source);

    let mut best_fitting_rank: Option<usize> = None;
    for (layout_index, (layout, mut candidate_ast, mut candidate_root, aliases)) in
        layouts.into_iter().enumerate()
    {
        if let Some(target_layout) = only_layout {
            if layout != target_layout {
                continue;
            }
        }
        // Winner-preserving target-size pruning (option B full search):
        // selection sorts fitting candidates by (fits, speed rank, size,
        // order). Once this job holds an accepted fitting candidate of
        // rank r, a later layout with a worse rank can never win: it
        // loses on rank if it fits, and on fits if it does not. The
        // beating candidate stays in this batch, so it also survives
        // global selection. Nothing is pruned before a fitting candidate
        // exists, so the nothing-fits fallback (plain size minimization)
        // is unaffected. Evaluated layouts keep their layout-index order.
        if target_size.is_some() {
            if let Some(best) = best_fitting_rank {
                if target_speed_rank(layout) > best {
                    continue;
                }
            }
        }
        let mut candidate_passes = structural_passes.clone();
        attempted += 1;
        let order = order_base + layout_index;
        let fold_tol = {
            let resolved = crate::config::resolve_folding_tolerance(numeric_tolerance);
            passes::literal_folding::NumericTolerance {
                abs: resolved.abs,
                rel: resolved.rel,
            }
        };
        if !toggles.enabled("constant-folding") && exact_safe_constant_folding {
            if toggles.enabled("one-use-expression-helper-reversal") {
                let r = passes::inline_functions::inline_one_use_expression_helpers(
                    &mut candidate_ast,
                    candidate_root,
                    aggressive,
                );
                candidate_root = r.root;
            }
            let result = passes::literal_folding::fold_exact_safe_control_flow(
                &mut candidate_ast,
                candidate_root,
            );
            candidate_root = result.root;
            if result.saved.unwrap_or(0) > 0 || result.details.is_some() {
                candidate_passes.push(PassRecord {
                    name: "constant folding".into(),
                    saved: result.saved.map(|saved| saved as i64),
                    detail: Some("exact-safe literal truthiness/control-flow subset".into()),
                    elapsed_ms: None,
                });
            }
            run_cached_pass_sequence(
                &mut candidate_ast,
                &mut candidate_root,
                14,
                |step, cache| match step {
                    0 if toggles.enabled("terminal-scope-flattening") => {
                        passes::locals::flatten_terminal_do_blocks_cached(cache)
                    }
                    1 if toggles.enabled("split-sign-recomposition-elimination") => {
                        passes::split_sign::eliminate_split_sign_recomposition_cached(
                            cache, aggressive,
                        )
                    }
                    2 if toggles.enabled("conditional-call-lowering") => {
                        passes::conditionals::lower_conditional_calls_cached(cache)
                    }
                    3 if toggles.enabled("conditional-assignment-lowering") => {
                        passes::conditionals::lower_conditional_assignments_cached(cache)
                    }
                    4 if toggles.enabled("conditional-return-lowering") => {
                        passes::conditionals::lower_conditional_returns_cached(cache)
                    }
                    5 if toggles.enabled("final-dead-store-elimination") => {
                        passes::final_stores::eliminate_overwritten_assignments_with_options_cached(
                            cache, aggressive,
                        )
                    }
                    6 if toggles.enabled("global-store-cleanup") => {
                        passes::global_stores::remove_unread_global_stores_cached(cache)
                    }
                    7 if toggles.enabled("quotient-chain-fusion") => {
                        passes::decode_chains::fuse_quotient_chains_cached(cache)
                    }
                    8 if toggles.enabled("split-sign-recomposition-elimination") => {
                        passes::split_sign::eliminate_split_sign_recomposition_cached(
                            cache, aggressive,
                        )
                    }
                    9 if toggles.enabled("available-expression-reuse") => {
                        passes::available_expressions::reuse_available_expressions_cached(cache)
                    }
                    10 if toggles.enabled("pure-call-carrier-synthesis") => {
                        passes::available_expressions::synthesize_pure_call_carriers_cached(cache)
                    }
                    11 if toggles.enabled("binding-unit-rescaling") => {
                        passes::binding_rescaling::rescale_bindings_with_options_cached(
                            cache, aggressive, false, 4,
                        )
                    }
                    12 if toggles.enabled("final-dead-store-elimination") => {
                        passes::final_stores::eliminate_overwritten_assignments_with_options_cached(
                            cache, aggressive,
                        )
                    }
                    13 if toggles.enabled("redundant-parentheses-elimination") => {
                        passes::parentheses::remove_redundant_parentheses_cached(cache)
                    }
                    _ => CachedPassOutcome::unchanged(),
                },
            );
        } else {
            run_cached_pass_sequence(
                &mut candidate_ast,
                &mut candidate_root,
                15,
                |step, cache| match step {
                    0 if toggles.enabled("one-use-expression-helper-reversal") => {
                        passes::inline_functions::inline_one_use_expression_helpers_cached(
                            cache, aggressive,
                        )
                    }
                    1 if toggles.enabled("constant-folding") => {
                        passes::literal_folding::fold_expressions_and_simplify_cached(
                            cache, aggressive, fold_tol,
                        )
                    }
                    2 if toggles.enabled("split-sign-recomposition-elimination") => {
                        passes::split_sign::eliminate_split_sign_recomposition_cached(
                            cache, aggressive,
                        )
                    }
                    3 if toggles.enabled("conditional-call-lowering") => {
                        passes::conditionals::lower_conditional_calls_cached(cache)
                    }
                    4 if toggles.enabled("conditional-assignment-lowering") => {
                        passes::conditionals::lower_conditional_assignments_cached(cache)
                    }
                    5 if toggles.enabled("conditional-return-lowering") => {
                        passes::conditionals::lower_conditional_returns_cached(cache)
                    }
                    6 if toggles.enabled("final-dead-store-elimination") => {
                        passes::final_stores::eliminate_overwritten_assignments_with_options_cached(
                            cache, aggressive,
                        )
                    }
                    7 if toggles.enabled("global-store-cleanup") => {
                        passes::global_stores::remove_unread_global_stores_cached(cache)
                    }
                    8 if toggles.enabled("quotient-chain-fusion") => {
                        passes::decode_chains::fuse_quotient_chains_cached(cache)
                    }
                    9 if toggles.enabled("split-sign-recomposition-elimination") => {
                        passes::split_sign::eliminate_split_sign_recomposition_cached(
                            cache, aggressive,
                        )
                    }
                    10 if toggles.enabled("available-expression-reuse") => {
                        passes::available_expressions::reuse_available_expressions_cached(cache)
                    }
                    11 if toggles.enabled("pure-call-carrier-synthesis") => {
                        passes::available_expressions::synthesize_pure_call_carriers_cached(cache)
                    }
                    12 if toggles.enabled("binding-unit-rescaling") => {
                        passes::binding_rescaling::rescale_bindings_with_options_cached(
                            cache, aggressive, false, 4,
                        )
                    }
                    13 if toggles.enabled("final-dead-store-elimination") => {
                        passes::final_stores::eliminate_overwritten_assignments_with_options_cached(
                            cache, aggressive,
                        )
                    }
                    14 if toggles.enabled("redundant-parentheses-elimination") => {
                        passes::parentheses::remove_redundant_parentheses_cached(cache)
                    }
                    _ => CachedPassOutcome::unchanged(),
                },
            );
        }

        let ast_sig = |ast: &Ast, root: NodeId| (ast.nodes.generation(), ast.nodes.len(), root);
        let mut layout_sig = ast_sig(&candidate_ast, candidate_root);
        let mut layout_res: Option<storm_lua_analysis::resolver::Resolution> = None;
        let mut layout_closed: Option<bool> = None;

        if aggressive && toggles.enabled("closed-table-field-renaming") {
            let res = layout_res.get_or_insert_with(|| {
                storm_lua_analysis::resolver::resolve(&candidate_ast, candidate_root)
            });
            let (r, is_closed) = passes::closed_fields::rename_closed_fields_with_resolution(
                &mut candidate_ast,
                candidate_root,
                res,
            );
            candidate_root = r.root;
            let new_sig = ast_sig(&candidate_ast, candidate_root);
            if r.saved.unwrap_or(0) > 0 || new_sig != layout_sig {
                layout_sig = new_sig;
                layout_res = None;
                layout_closed = None;
            } else {
                layout_closed = Some(is_closed);
            }
            if r.saved.unwrap_or(0) > 0 {
                candidate_passes.push(PassRecord {
                    name: "closed table field renaming".into(),
                    saved: r.saved.map(|saved| saved as i64),
                    detail: r.details.map(|parts| parts.join(";")),
                    elapsed_ms: None,
                });
            }
        }
        if aggressive && toggles.enabled("closed-namespace-devirtualization") {
            let cur_sig = ast_sig(&candidate_ast, candidate_root);
            if cur_sig != layout_sig {
                layout_sig = cur_sig;
                layout_res = None;
                layout_closed = None;
            }
            let r = passes::namespace_functions::devirtualize_closed_namespaces_with_cache(
                &mut candidate_ast,
                candidate_root,
                toggles.enabled("scope-renaming"),
                &mut layout_res,
                &mut layout_closed,
            );
            candidate_root = r.root;
            let new_sig = ast_sig(&candidate_ast, candidate_root);
            if r.saved.unwrap_or(0) > 0 || new_sig != layout_sig {
                layout_sig = new_sig;
                layout_res = None;
                layout_closed = None;
            }
            if r.saved.unwrap_or(0) > 0 {
                candidate_passes.push(PassRecord {
                    name: "closed namespace devirtualization".into(),
                    saved: r.saved.map(|saved| saved as i64),
                    detail: r.details.map(|parts| parts.join(";")),
                    elapsed_ms: None,
                });
            }
        }
        if aggressive && toggles.enabled("repeated-draw-sequence-outlining") {
            let cur_sig = ast_sig(&candidate_ast, candidate_root);
            if cur_sig != layout_sig {
                layout_sig = cur_sig;
                layout_res = None;
                layout_closed = None;
            }
            let r = passes::draw_sequences::outline_draw_sequences_with_cache(
                &mut candidate_ast,
                candidate_root,
                toggles.enabled("scope-renaming"),
                layout_res.as_ref(),
                &mut layout_closed,
            );
            candidate_root = r.root;
            let new_sig = ast_sig(&candidate_ast, candidate_root);
            if r.saved.unwrap_or(0) > 0 || new_sig != layout_sig {
                layout_sig = new_sig;
                layout_res = None;
                layout_closed = None;
            }
            if r.saved.unwrap_or(0) > 0 {
                candidate_passes.push(PassRecord {
                    name: "repeated draw sequence outlining".into(),
                    saved: r.saved.map(|x| x as i64),
                    detail: r.details.map(|parts| parts.join(";")),
                    elapsed_ms: None,
                });
            }
        }
        let polish_blocks_globalize = target_speed
            && (layout == "joint-api-local"
                || layout == "joint-api-local-licm"
                || layout == "joint-api-local-s1"
                || layout == "joint-api-local-licm-s1"
                || layout == "joint-api-local-s1-partial"
                || layout == "joint-api-local-licm-s1-partial"
                || layout == "joint-api-local-mr"
                || layout == "joint-api-local-licm-mr"
                || layout == "joint-api-local-smc"
                || layout == "joint-api-local-licm-smc"
                || layout == "joint-api-local-smc-partial"
                || layout == "joint-api-local-licm-smc-partial"
                || layout == "joint-api-local-s1-smc"
                || layout == "joint-api-local-licm-s1-smc"
                || layout == "joint-api-local-mr-smc"
                || layout == "joint-api-local-licm-mr-smc"
                || layout == "joint-api-local-s1-smc-partial"
                || layout == "joint-api-local-licm-s1-smc-partial"
                || layout == "joint-api-local-mr-smc-partial"
                || layout == "joint-api-local-licm-mr-smc-partial");

        let apply_final_pooling = |ast: &mut Ast,
                                   mut root: NodeId,
                                   passes: &mut Vec<PassRecord>,
                                   base_unchanged: bool|
         -> NodeId {
            let mut pooling_changed = false;
            if aggressive && toggles.enabled("exact-numeric-literal-pooling") {
                let r = passes::literal_pool::pool_numeric_literals(
                    ast,
                    root,
                    toggles.enabled("scope-renaming"),
                );
                root = r.root;
                if r.saved.unwrap_or(0) > 0 {
                    pooling_changed = true;
                    passes.push(PassRecord {
                        name: "exact numeric literal pooling".into(),
                        saved: r.saved.map(|saved| saved as i64),
                        detail: r.details.map(|parts| parts.join(";")),
                        elapsed_ms: None,
                    });
                }
            }
            if aggressive && toggles.enabled("exact-string-literal-pooling") {
                let r = passes::string_pool::pool_string_literals(
                    ast,
                    root,
                    toggles.enabled("scope-renaming"),
                );
                root = r.root;
                if r.saved.unwrap_or(0) > 0 {
                    pooling_changed = true;
                    passes.push(PassRecord {
                        name: "exact string literal pooling".into(),
                        saved: r.saved.map(|saved| saved as i64),
                        detail: r.details.map(|parts| parts.join(";")),
                        elapsed_ms: None,
                    });
                }
            }
            if aggressive && toggles.enabled("adjacent-local-declaration-packing") {
                let (cached_res, cached_closed) =
                    if base_unchanged && !pooling_changed && ast_sig(ast, root) == layout_sig {
                        (layout_res.as_ref(), layout_closed)
                    } else {
                        (None, None)
                    };
                let r = passes::adjacent_locals::pack_adjacent_locals_with_cache(
                    ast,
                    root,
                    toggles.enabled("scope-renaming"),
                    cached_res,
                    cached_closed,
                );
                root = r.root;
                if r.saved.unwrap_or(0) > 0 {
                    passes.push(PassRecord {
                        name: "adjacent local declaration packing".into(),
                        saved: r.saved.map(|n| n as i64),
                        detail: r.details.map(|d| d.join(";")),
                        elapsed_ms: None,
                    });
                }
            }
            root
        };

        let (candidate_ast, candidate_root, candidate_passes, printed_compact, final_size) =
            if candidate_ast.nodes.tracks_origins()
                && aggressive
                && toggles.enabled("ordered-draw-record-packing")
                && passes::draw_records::has_eligible_draws(&candidate_ast, candidate_root)
            {
                // Evaluate up to 6 draw-record packing variants and post-draw
                // polish steps on an untracked clone first, then execute only
                // the single winning variant on the provenance-tracked arena.
                let untracked_base =
                    storm_lua_syntax::ast_utils::clone_without_origins(&candidate_ast);
                let (tagged_variants, replay_cache) =
                    passes::draw_records::record_variants_tagged_with_closed_gate(
                        &untracked_base,
                        candidate_root,
                        toggles.enabled("scope-renaming"),
                        layout_closed,
                    );
                let mut best_choice = None;
                let mut final_size = usize::MAX;
                for (kind, mut trial_ast, r) in tagged_variants {
                    let mut trial_root = r.root;
                    let mut trial_passes = candidate_passes.clone();
                    if r.saved.unwrap_or(0) > 0 {
                        trial_passes.push(PassRecord {
                            name: "ordered draw record packing".into(),
                            saved: r.saved.map(|x| x as i64),
                            detail: r.details.map(|parts| parts.join(";")),
                            elapsed_ms: None,
                        });
                    }
                    let drawing_changed = trial_passes.iter().any(|p| {
                        p.name == "ordered draw record packing"
                            || p.name == "repeated draw sequence outlining"
                    });
                    let mut globalize_saved = None;
                    let mut inline_saved = None;
                    if drawing_changed {
                        for (id, _display) in [
                            (
                                "root-local-globalization",
                                "post-draw root local globalization",
                            ),
                            (
                                "one-use-function-fusion",
                                "post-draw single-use function fusion",
                            ),
                        ] {
                            if !toggles.enabled(id)
                                || (polish_blocks_globalize && id == "root-local-globalization")
                            {
                                continue;
                            }
                            let before = target_char_size(
                                &Printer::new(&trial_ast, false).output(trial_root),
                            );
                            let mut polished = trial_ast.clone();
                            let result = if id == "root-local-globalization" {
                                passes::root_globals::globalize_root_locals(
                                    &mut polished,
                                    trial_root,
                                )
                            } else {
                                passes::inline_functions::inline_one_use_statement_and_tail_functions(
                                    &mut polished,
                                    trial_root,
                                    32,
                                )
                            };
                            let mut root = result.root;
                            if toggles.enabled("scope-renaming") {
                                let renamed =
                                    crate::scope_rename::scope_rename_fast(&polished, root);
                                polished = renamed.ast;
                                root = renamed.root;
                            }
                            let after =
                                target_char_size(&Printer::new(&polished, false).output(root));
                            if after < before {
                                trial_ast = polished;
                                trial_root = root;
                                let saved = (before - after) as i64;
                                if id == "root-local-globalization" {
                                    globalize_saved = Some(saved);
                                } else {
                                    inline_saved = Some(saved);
                                }
                            }
                        }
                    }
                    let mut dummy_passes = Vec::new();
                    let trial_unchanged = r.saved.unwrap_or(0) == 0
                        && globalize_saved.is_none()
                        && inline_saved.is_none();
                    trial_root = apply_final_pooling(
                        &mut trial_ast,
                        trial_root,
                        &mut dummy_passes,
                        trial_unchanged,
                    );
                    let compact = Printer::new(&trial_ast, false).output(trial_root);
                    let size = target_char_size(&compact);
                    if size < final_size {
                        final_size = size;
                        best_choice = Some((kind, globalize_saved, inline_saved, compact));
                    }
                }
                #[expect(
                    clippy::expect_used,
                    reason = "record_variants_tagged always returns at least one variant"
                )]
                let (win_kind, globalize_saved, inline_saved, compact) =
                    best_choice.expect("at least one draw variant");
                let r = passes::draw_records::apply_variant(
                    &mut candidate_ast,
                    candidate_root,
                    toggles.enabled("scope-renaming"),
                    win_kind,
                    replay_cache,
                );
                candidate_root = r.root;
                if r.saved.unwrap_or(0) > 0 {
                    candidate_passes.push(PassRecord {
                        name: "ordered draw record packing".into(),
                        saved: r.saved.map(|x| x as i64),
                        detail: r.details.map(|parts| parts.join(";")),
                        elapsed_ms: None,
                    });
                }
                if let Some(saved) = globalize_saved {
                    let result = passes::root_globals::globalize_root_locals(
                        &mut candidate_ast,
                        candidate_root,
                    );
                    candidate_root = result.root;
                    if toggles.enabled("scope-renaming") {
                        let renamed =
                            crate::scope_rename::scope_rename_fast(&candidate_ast, candidate_root);
                        candidate_ast = renamed.ast;
                        candidate_root = renamed.root;
                    }
                    candidate_passes.push(PassRecord {
                        name: "post-draw root local globalization".into(),
                        saved: Some(saved),
                        detail: None,
                        elapsed_ms: None,
                    });
                }
                if let Some(saved) = inline_saved {
                    let result =
                        passes::inline_functions::inline_one_use_statement_and_tail_functions(
                            &mut candidate_ast,
                            candidate_root,
                            32,
                        );
                    candidate_root = result.root;
                    if toggles.enabled("scope-renaming") {
                        let renamed =
                            crate::scope_rename::scope_rename_fast(&candidate_ast, candidate_root);
                        candidate_ast = renamed.ast;
                        candidate_root = renamed.root;
                    }
                    candidate_passes.push(PassRecord {
                        name: "post-draw single-use function fusion".into(),
                        saved: Some(saved),
                        detail: None,
                        elapsed_ms: None,
                    });
                }
                let replay_unchanged = r.saved.unwrap_or(0) == 0
                    && globalize_saved.is_none()
                    && inline_saved.is_none();
                candidate_root = apply_final_pooling(
                    &mut candidate_ast,
                    candidate_root,
                    &mut candidate_passes,
                    replay_unchanged,
                );
                debug_assert_eq!(
                    Printer::new(&candidate_ast, false).output(candidate_root),
                    compact
                );
                (
                    candidate_ast,
                    candidate_root,
                    candidate_passes,
                    compact,
                    final_size,
                )
            } else {
                let drawing_variants =
                    if aggressive && toggles.enabled("ordered-draw-record-packing") {
                        passes::draw_records::record_variants_with_closed_gate(
                            &candidate_ast,
                            candidate_root,
                            toggles.enabled("scope-renaming"),
                            layout_closed,
                        )
                    } else {
                        vec![(
                            candidate_ast,
                            crate::pass::PassResult {
                                root: candidate_root,
                                saved: Some(0),
                                details: None,
                            },
                        )]
                    };
                let mut final_variant = None;
                let mut final_size = usize::MAX;
                for (mut candidate_ast, r) in drawing_variants {
                    let mut candidate_root = r.root;
                    let mut candidate_passes = candidate_passes.clone();
                    if r.saved.unwrap_or(0) > 0 {
                        candidate_passes.push(PassRecord {
                            name: "ordered draw record packing".into(),
                            saved: r.saved.map(|x| x as i64),
                            detail: r.details.map(|parts| parts.join(";")),
                            elapsed_ms: None,
                        });
                    }
                    // Drawing compression creates helpers after structural search. Give
                    // those new bindings the same two existing cleanup opportunities, but
                    // retain the unpolished candidate unless its FINAL renamed text wins.
                    // No recursive compile/search and no additional optimization toggle.
                    let passes_before_polish = candidate_passes.len();
                    let drawing_changed = candidate_passes.iter().any(|p| {
                        p.name == "ordered draw record packing"
                            || p.name == "repeated draw sequence outlining"
                    });
                    if aggressive && drawing_changed {
                        for (id, display) in [
                            (
                                "root-local-globalization",
                                "post-draw root local globalization",
                            ),
                            (
                                "one-use-function-fusion",
                                "post-draw single-use function fusion",
                            ),
                        ] {
                            if !toggles.enabled(id)
                                || (polish_blocks_globalize && id == "root-local-globalization")
                            {
                                continue;
                            }
                            let before = target_char_size(
                                &Printer::new(&candidate_ast, false).output(candidate_root),
                            );
                            if candidate_ast.nodes.tracks_origins() {
                                let mut trial = storm_lua_syntax::ast_utils::clone_without_origins(
                                    &candidate_ast,
                                );
                                let res = if id == "root-local-globalization" {
                                    passes::root_globals::globalize_root_locals(
                                        &mut trial,
                                        candidate_root,
                                    )
                                } else {
                                    passes::inline_functions::inline_one_use_statement_and_tail_functions(
                                        &mut trial,
                                        candidate_root,
                                        32,
                                    )
                                };
                                let mut trial_root = res.root;
                                if toggles.enabled("scope-renaming") {
                                    let renamed =
                                        crate::scope_rename::scope_rename_fast(&trial, trial_root);
                                    trial = renamed.ast;
                                    trial_root = renamed.root;
                                }
                                let after = target_char_size(
                                    &Printer::new(&trial, false).output(trial_root),
                                );
                                if after < before {
                                    let result = if id == "root-local-globalization" {
                                        passes::root_globals::globalize_root_locals(
                                            &mut candidate_ast,
                                            candidate_root,
                                        )
                                    } else {
                                        passes::inline_functions::inline_one_use_statement_and_tail_functions(
                                            &mut candidate_ast,
                                            candidate_root,
                                            32,
                                        )
                                    };
                                    candidate_root = result.root;
                                    if toggles.enabled("scope-renaming") {
                                        let renamed = crate::scope_rename::scope_rename_fast(
                                            &candidate_ast,
                                            candidate_root,
                                        );
                                        candidate_ast = renamed.ast;
                                        candidate_root = renamed.root;
                                    }
                                    candidate_passes.push(PassRecord {
                                        name: display.into(),
                                        saved: Some((before - after) as i64),
                                        detail: None,
                                        elapsed_ms: None,
                                    });
                                }
                            } else {
                                let mut polished = candidate_ast.clone();
                                let result = if id == "root-local-globalization" {
                                    passes::root_globals::globalize_root_locals(
                                        &mut polished,
                                        candidate_root,
                                    )
                                } else {
                                    passes::inline_functions::inline_one_use_statement_and_tail_functions(
                                        &mut polished,
                                        candidate_root,
                                        32,
                                    )
                                };
                                let mut root = result.root;
                                if toggles.enabled("scope-renaming") {
                                    let renamed =
                                        crate::scope_rename::scope_rename_fast(&polished, root);
                                    polished = renamed.ast;
                                    root = renamed.root;
                                }
                                let after =
                                    target_char_size(&Printer::new(&polished, false).output(root));
                                if after < before {
                                    candidate_ast = polished;
                                    candidate_root = root;
                                    candidate_passes.push(PassRecord {
                                        name: display.into(),
                                        saved: Some((before - after) as i64),
                                        detail: None,
                                        elapsed_ms: None,
                                    });
                                }
                            }
                        }
                    }
                    let variant_unchanged =
                        r.saved.unwrap_or(0) == 0 && candidate_passes.len() == passes_before_polish;
                    candidate_root = apply_final_pooling(
                        &mut candidate_ast,
                        candidate_root,
                        &mut candidate_passes,
                        variant_unchanged,
                    );
                    let compact = Printer::new(&candidate_ast, false).output(candidate_root);
                    let size = target_char_size(&compact);
                    if size < final_size {
                        final_size = size;
                        final_variant =
                            Some((candidate_ast, candidate_root, candidate_passes, compact));
                    }
                }
                #[expect(
                    clippy::expect_used,
                    reason = "The final-variant list includes the unmodified valid candidate; a realizable source size is below usize::MAX"
                )]
                let (candidate_ast, candidate_root, candidate_passes, compact) =
                    final_variant.expect("at least one final variant");
                (
                    candidate_ast,
                    candidate_root,
                    candidate_passes,
                    compact,
                    final_size,
                )
            };

        let (code, newline_count) = if zero_cost_newlines {
            print_untracked(&candidate_ast, candidate_root, true)
        } else {
            (printed_compact.clone(), 0)
        };
        if parse_source(&code).is_err() {
            parse_rejected += 1;
            continue;
        }
        if let Some(verify) = verify_candidate.as_deref_mut() {
            // The external verifier contract uses compact Lua even when the
            // selected output requests zero-cost newlines.
            if !verify(&printed_compact) {
                semantic_rejected += 1;
                continue;
            }
        }
        let size = if zero_cost_newlines {
            target_char_size(&code)
        } else {
            final_size
        };
        if size != final_size {
            return Err("zero-cost newline printer changed size".into());
        }
        let origins =
            DeferredGeneratedOrigins::from_ast(candidate_ast, candidate_root, zero_cost_newlines);
        if let Some(target) = target_size {
            if size <= target {
                let rank = target_speed_rank(layout);
                if best_fitting_rank.is_none_or(|best| rank < best) {
                    best_fitting_rank = Some(rank);
                }
            }
        }
        candidates.push(Candidate {
            origins: origins.map(Arc::new),
            lexical_origins: None,
            structural: structural_name.clone(),
            layout: layout.to_string(),
            code,
            size,
            order,
            passes: candidate_passes,
            aliases,
            zero_cost_newlines: newline_count,
        });
    }

    Ok(CandidateBatch {
        candidates,
        attempted,
        parse_rejected,
        semantic_rejected,
    })
}

pub fn evaluate_candidate(job: CandidateJob) -> Result<CandidateBatch, String> {
    let mut verifier = None;
    evaluate_candidate_with_verifier(job, &mut verifier)
}

/// Target-size speed rank of a layout, shared by winner selection and by
/// winner-preserving layout pruning in evaluate_candidate_with_verifier.
/// Lower is faster; layouts outside the speed family rank last.
fn target_speed_rank(layout: &str) -> usize {
    match layout {
        "joint-api-local-licm-s1-smc" => 0,
        "joint-api-local-licm-mr-smc" => 1,
        "joint-api-local-licm-s1-smc-partial" => 2,
        "joint-api-local-licm-mr-smc-partial" => 3,
        "joint-api-local-licm-s1" => 4,
        "joint-api-local-licm-s1-partial" => 5,
        "joint-api-local-licm-mr" => 6,
        "joint-api-local-licm-smc" => 7,
        "joint-api-local-licm-smc-partial" => 8,
        "joint-api-local-licm" => 9,
        "joint-api-local-s1-smc" => 10,
        "joint-api-local-mr-smc" => 11,
        "joint-api-local-s1-smc-partial" => 12,
        "joint-api-local-mr-smc-partial" => 13,
        "joint-api-local-s1" => 14,
        "joint-api-local-s1-partial" => 15,
        "joint-api-local-mr" => 16,
        "joint-api-local-smc" => 17,
        "joint-api-local-smc-partial" => 18,
        "joint-api-local" => 19,
        "joint-api" => 20,
        _ => 21,
    }
}

fn select_best_candidates(
    context: SearchContext,
    mut candidates: Vec<Candidate>,
    attempted: usize,
    parse_rejected: usize,
    semantic_rejected: usize,
) -> Result<CompileCodeResult, String> {
    let candidate_count = candidates.len();
    if candidates.is_empty() {
        return Err("No semantically valid optimization candidate survived verification.".into());
    }
    // Target-size compilation (OBJ-2) prioritizes generated-code runtime
    // speed within the target, not minimal size: among candidates that fit
    // the target, the LICM layout beats the localized alias layout, which
    // beats the global alias layout, which beats every other layout; the
    // S1 layouts sit above their non-S1 counterparts (LICM+S1 above
    // LICM, local+S1 above local), since the S1 layout is its base
    // layout plus per-iteration table-lookup savings; a partial S1
    // layout sits between its full S1 layout and its base layout, so
    // it can only win when the full layout exceeds the target; the MR
    // layouts sit above their base layouts but below the S1 layouts; the
    // SMC layouts sit above their base layouts but below the MR layouts
    // (an MR saving scales with trip count, an SMC saving does not); a
    // partial SMC layout sits between its full SMC layout and its base
    // layout, so it can only win when the full layout exceeds the
    // target; ties fall back to size, then order. Composite S1+SMC /
    // MR+SMC layouts sit above both of their components; a partial
    // composite (full S1/MR with first-group-only SMC) sits directly
    // below its full composite, so it can only win when the full
    // composite exceeds the target.
    // When nothing fits the target, selection is plain size minimization,
    // exactly as in target-free compilation. This ranking is only reachable
    // with a target: target-free contexts carry lexical_target None (the
    // lexical path has a single candidate, so its ranking is unchanged).
    let speed_rank = target_speed_rank;
    // The sort key is (over-target, speed rank, size, order): fitting
    // candidates always sort before over-target ones, so a speed variant
    // that exceeds the target can never beat a fitting candidate. When
    // nothing fits, the rank is ignored and plain size minimization applies.
    if let Some(target) = context.lexical_target {
        candidates.sort_by(|a, b| {
            let key = |candidate: &Candidate| {
                let over = candidate.size > target;
                (
                    over,
                    if over {
                        0
                    } else {
                        speed_rank(&candidate.layout)
                    },
                    candidate.size,
                    candidate.order,
                )
            };
            key(a).cmp(&key(b))
        });
    } else {
        candidates.sort_by(|a, b| a.size.cmp(&b.size).then(a.order.cmp(&b.order)));
    }
    let candidate_sizes = candidates
        .iter()
        .map(|candidate| CandidateSize {
            structural: candidate.structural.clone(),
            layout: candidate.layout.clone(),
            size: candidate.size,
        })
        .collect::<Vec<_>>();
    let best = candidates.remove(0);
    let origins = best.origins.map(|value| match Arc::try_unwrap(value) {
        Ok(value) => value.into_owned(),
        Err(shared) => shared.get().clone(),
    });
    let lexical_origins = best.lexical_origins;
    if let Some(origins) = &origins {
        origins.validate_for_code(&best.code)?;
    }
    if let Some(origins) = &lexical_origins {
        origins.validate_for_code(&best.code)?;
    }
    let lexical_target_met = context
        .lexical_target
        .is_some_and(|target| best.size <= target);
    Ok(CompileCodeResult {
        origins,
        lexical_origins,
        code: best.code,
        passes: best.passes,
        api_aliases: best.aliases,
        property_reads_hardcoded: context.property_reads_hardcoded,
        zero_cost_newlines: best.zero_cost_newlines,
        stats: SearchStats {
            candidates: candidate_count,
            attempted,
            parse_rejected,
            semantic_rejected,
            core_variants: context.core_variants,
            structural_variants: context.structural_variants,
            structural_explored: context.structural_names.len(),
            structural_names: context.structural_names,
            winner_structural: best.structural,
            winner_layout: best.layout,
            candidate_sizes,
            target_size: context.lexical_target,
            target_met: lexical_target_met,
            stopped_early: false,
            checkpoints: usize::from(context.lexical),
            stage: context.lexical.then(|| "lexical".into()),
        },
    })
}

fn select_best_compact(
    mut context: SearchContext,
    mut batches: Vec<CandidateBatch>,
) -> Result<CompileCodeResult, String> {
    batches.append(&mut context.completed_batches);
    let attempted = batches.iter().map(|batch| batch.attempted).sum();
    let parse_rejected = batches.iter().map(|batch| batch.parse_rejected).sum();
    let semantic_rejected = batches.iter().map(|batch| batch.semantic_rejected).sum();
    let candidates = batches
        .into_iter()
        .flat_map(|batch| batch.candidates)
        .collect::<Vec<_>>();
    select_best_candidates(
        context,
        candidates,
        attempted,
        parse_rejected,
        semantic_rejected,
    )
}

pub fn select_best(
    context: SearchContext,
    batches: Vec<CandidateBatch>,
) -> Result<CompileCodeResult, String> {
    select_best_compact(context, batches).map(CompileCodeResult::materialize_lexical_origins)
}

fn target_char_size(code: &str) -> usize {
    storm_lua_syntax::source_position::utf16_len(code)
}

fn render_variant_candidate(
    variant: &Variant,
    toggles: &PassToggles,
    zero_cost_newlines: bool,
    order: usize,
) -> Result<Candidate, String> {
    let (candidate_ast, candidate_root) = if pass_enabled(toggles, "scope-renaming") {
        let renamed = scope_rename_fast(&variant.ast, variant.root);
        (renamed.ast, renamed.root)
    } else {
        (variant.ast.clone(), variant.root)
    };
    let (code, newline_count) = print_untracked(&candidate_ast, candidate_root, zero_cost_newlines);
    if parse_source(&code).is_err() {
        return Err("satisficing checkpoint failed reparse validation".into());
    }
    let size = target_char_size(&code);
    let origins =
        DeferredGeneratedOrigins::from_ast(candidate_ast, candidate_root, zero_cost_newlines);
    Ok(Candidate {
        origins: origins.map(Arc::new),
        lexical_origins: None,
        structural: variant.name.clone(),
        layout: "none".into(),
        code,
        size,
        order,
        passes: variant.passes.clone(),
        aliases: Vec::new(),
        zero_cost_newlines: newline_count,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_satisficing_result(
    property_reads_hardcoded: usize,
    candidates: &[Candidate],
    attempted: usize,
    parse_rejected: usize,
    semantic_rejected: usize,
    structural_total: usize,
    structural_names: &[String],
    target_size: usize,
    target_met: bool,
    stopped_early: bool,
    checkpoints: usize,
    stage: &str,
) -> Result<CompileCodeResult, String> {
    let context = SearchContext {
        lexical: false,
        lexical_target: Some(target_size),
        property_reads_hardcoded,
        core_variants: 1,
        structural_variants: structural_total,
        structural_names: structural_names.to_vec(),
        completed_batches: Vec::new(),
    };
    let mut result = select_best_candidates(
        context,
        candidates.to_vec(),
        attempted,
        parse_rejected,
        semantic_rejected,
    )?;
    result.stats.target_size = Some(target_size);
    result.stats.target_met = target_met;
    result.stats.stopped_early = stopped_early;
    result.stats.checkpoints = checkpoints;
    result.stats.stage = Some(stage.to_string());
    Ok(result)
}

/// Run deterministic target search. Checkpoints record progress and honor
/// the optional checkpoint budget, but a fitting candidate no longer ends
/// the search: under the 2026-10-30 satisficing decision (option B) the
/// search continues to the speed layouts and the winner is the fastest
/// fitting candidate. All later work uses the same core and candidates as
/// target-free search. No wall-clock measurements affect scheduling or
/// candidate selection.
fn try_satisficing_compact(
    source: &str,
    options: &CompileOptions,
    max_checkpoints: Option<usize>,
) -> Result<SatisficingAttempt, String> {
    options.validate_pass_toggles()?;
    // `target_size` presence is validated here; the value itself is read
    // again by `try_satisficing_from_parsed`.
    let _target_size = options
        .target_size
        .ok_or("try_satisficing requires target_size")?;
    // A source-fit result is no longer guaranteed to be the identity copy
    // (option B: the fastest fitting optimized candidate wins instead), so
    // always parse for search: the winning optimized candidate needs its
    // tracked origins. Hardcoded properties retain full tracking as before.
    let (parsed_ast, parsed_root, prelude) = parse_for_search(source, options)?;
    try_satisficing_from_parsed(
        source,
        options,
        max_checkpoints,
        parsed_ast,
        parsed_root,
        prelude,
    )
}
pub fn try_satisficing(
    source: &str,
    options: &CompileOptions,
    max_checkpoints: Option<usize>,
) -> Result<SatisficingAttempt, String> {
    let mut attempt = try_satisficing_compact(source, options, max_checkpoints)?;
    attempt.result = attempt.result.materialize_lexical_origins();
    Ok(attempt)
}

fn try_satisficing_from_parsed(
    source: &str,
    options: &CompileOptions,
    max_checkpoints: Option<usize>,
    parsed_ast: Ast,
    parsed_root: NodeId,
    prelude: Option<SearchPrelude>,
) -> Result<SatisficingAttempt, String> {
    let (attempt, _) = try_satisficing_from_parsed_internal(
        source,
        options,
        max_checkpoints,
        parsed_ast,
        parsed_root,
        prelude,
        false,
    )?;
    Ok(attempt)
}

fn try_satisficing_from_parsed_internal(
    source: &str,
    options: &CompileOptions,
    max_checkpoints: Option<usize>,
    parsed_ast: Ast,
    parsed_root: NodeId,
    prelude: Option<SearchPrelude>,
    defer_origins: bool,
) -> Result<(SatisficingAttempt, Option<TrackedCoreState>), String> {
    let target_size = options
        .target_size
        .ok_or("try_satisficing requires target_size")?;
    let resolved_toggles = resolve_pass_toggles(&options.pass_toggles, options.numeric_mode);
    // 前段で検査済みなら再実行しない（入口と parse_for_search が引き渡す）。
    let prelude = search_prelude(source, &parsed_ast, parsed_root, options, prelude)?;
    if prelude.lexical {
        let (context, jobs) = prepare_lexical(source, parsed_ast, parsed_root, options)?;
        let batches = jobs
            .into_iter()
            .map(evaluate_candidate)
            .collect::<Result<Vec<_>, _>>()?;
        let result = select_best_compact(context, batches)?;
        return Ok((
            SatisficingAttempt {
                status: if result.stats.target_met {
                    SatisficingStatus::Satisfied
                } else {
                    SatisficingStatus::Stopped
                },
                result,
                fallback: None,
            },
            None,
        ));
    }
    let (base_ast, base_root, property_reads_hardcoded) =
        passes::property_reads::transform_property_reads(
            &parsed_ast,
            parsed_root,
            options.property.as_ref(),
        );
    let initial_passes = if property_reads_hardcoded > 0 {
        vec![PassRecord {
            name: "property hardcoding".into(),
            saved: None,
            detail: Some(format!("{{\"replaced\":{property_reads_hardcoded}}}")),
            elapsed_ms: None,
        }]
    } else {
        Vec::new()
    };

    let mut explored = Vec::<Candidate>::new();
    let mut attempted = 0usize;
    let mut parse_rejected = 0usize;
    let mut semantic_rejected = 0usize;
    let mut checkpoints = 0usize;
    let mut structural_names = Vec::<String>::new();
    let mut structural_total = 0usize;

    // Checkpoints no longer return on a fitting candidate (option B):
    // they only count progress and honor the caller's checkpoint budget.
    // The final winner is selected after the full search completes.
    macro_rules! checkpoint {
        ($stage:expr) => {{
            checkpoints += 1;
            if max_checkpoints.is_some_and(|limit| checkpoints >= limit) {
                let result = build_satisficing_result(
                    property_reads_hardcoded,
                    &explored,
                    attempted,
                    parse_rejected,
                    semantic_rejected,
                    structural_total,
                    &structural_names,
                    target_size,
                    false,
                    true,
                    checkpoints,
                    $stage,
                )?;
                return Ok((
                    SatisficingAttempt {
                        status: SatisficingStatus::Stopped,
                        result,
                        fallback: None,
                    },
                    None,
                ));
            }
        }};
    }

    // The source itself is the first anytime candidate when no property read had to
    // be hardcoded. Fitting the target no longer ends the search: the source
    // remains the fallback winner only when no optimized candidate fits.
    // Property hardcode mode instead emits the transformed
    // AST first so the requested option is still honored.
    if property_reads_hardcoded == 0 {
        explored.push(Candidate {
            origins: options.origin_source.as_ref().map(|name| {
                Arc::new(DeferredGeneratedOrigins::ready(GeneratedOrigins::identity(
                    name, source,
                )))
            }),
            lexical_origins: None,
            structural: "target:source".into(),
            layout: "source".into(),
            code: source.to_string(),
            size: target_char_size(source),
            order: 0,
            passes: Vec::new(),
            aliases: Vec::new(),
            zero_cost_newlines: 0,
        });
    } else {
        let property_variant = Variant {
            name: "target:property".into(),
            ast: base_ast.clone(),
            root: base_root,
            passes: initial_passes.clone(),
        };
        let mut unrenamed_toggles = resolved_toggles.clone();
        unrenamed_toggles.insert("scope-renaming", false);
        explored.push(render_variant_candidate(
            &property_variant,
            &unrenamed_toggles,
            options.zero_cost_newlines,
            0,
        )?);
    }
    attempted += 1;
    checkpoint!("source");

    // Next cheapest candidate: property transform + scope rename only.
    let base_variant = Variant {
        name: "target:base".into(),
        ast: base_ast.clone(),
        root: base_root,
        passes: initial_passes.clone(),
    };
    explored.push(render_variant_candidate(
        &base_variant,
        &resolved_toggles,
        options.zero_cost_newlines,
        1,
    )?);
    attempted += 1;
    checkpoint!("base");

    // Prepare the canonical core and deduplicated structural jobs exactly once.
    // Do not optimize separate cheap/balanced arenas and then restart from base:
    // unmet large drawing inputs otherwise pay for the expensive chains again.
    let (mut context, jobs, tracked_core) = prepare_search_from_base_internal(
        options,
        base_ast,
        base_root,
        property_reads_hardcoded,
        true,
        defer_origins && max_checkpoints.is_none(),
    )?;
    structural_total = context.structural_variants;
    let mut ranked = jobs
        .into_iter()
        .map(|job| {
            let direct = render_variant_candidate(
                &job.variant,
                &resolved_toggles,
                options.zero_cost_newlines,
                job.order_base,
            )?;
            Ok((direct.size, direct.order, direct, job))
        })
        .collect::<Result<Vec<_>, String>>()?;
    // Rank direct candidates by their actual size, retaining canonical order on
    // ties. The job itself keeps its canonical order for full-search selection.
    ranked.sort_by(|left, right| left.0.cmp(&right.0).then(left.1.cmp(&right.1)));
    let mut ranked = ranked.into_iter();
    for _ in 0..SATISFICING_MAX_CANDIDATE_JOBS {
        let Some((_, _, direct, job)) = ranked.next() else {
            break;
        };
        structural_names.push(job.variant.name.clone());
        explored.push(direct);
        attempted += 1;
        checkpoint!("structural");

        let batch = evaluate_candidate(job)?;
        attempted += batch.attempted;
        parse_rejected += batch.parse_rejected;
        semantic_rejected += batch.semantic_rejected;
        explored.extend(batch.candidates.iter().cloned());
        context.completed_batches.push(batch);
        if ranked.len() == 0 {
            // Finishing the last canonical job is completion, not an early
            // stop, even when it is also the first point reaching the target.
            checkpoints += 1;
            break;
        }
        checkpoint!("candidate");
    }
    let remaining_jobs = ranked.map(|(_, _, _, job)| job).collect::<Vec<_>>();
    if remaining_jobs.is_empty() {
        context.lexical_target = Some(target_size);
        let mut result = finalize_satisficing_fallback(
            select_best_compact(context, Vec::new())?,
            target_size,
            checkpoints,
        );
        if let Some(tracked) = tracked_core {
            attach_deferred_origins(&mut result, tracked, source, options)?;
        }
        return Ok((
            SatisficingAttempt {
                status: if result.stats.target_met {
                    SatisficingStatus::Satisfied
                } else {
                    SatisficingStatus::Stopped
                },
                result,
                fallback: None,
            },
            None,
        ));
    }
    let result = build_satisficing_result(
        property_reads_hardcoded,
        &explored,
        attempted,
        parse_rejected,
        semantic_rejected,
        structural_total,
        &structural_names,
        target_size,
        false,
        false,
        checkpoints,
        "canonical-prefix-complete",
    )?;
    Ok((
        SatisficingAttempt {
            status: SatisficingStatus::NeedsFullSearch,
            result,
            fallback: Some((context, remaining_jobs)),
        },
        tracked_core,
    ))
}

pub fn take_satisficing_fallback(
    attempt: &mut SatisficingAttempt,
) -> Option<(SearchContext, Vec<CandidateJob>)> {
    attempt.fallback.take()
}

/// Annotate a canonical full-search fallback as the terminal OBJ-2 result.
pub fn finalize_satisficing_fallback(
    mut result: CompileCodeResult,
    target_size: usize,
    prior_checkpoints: usize,
) -> CompileCodeResult {
    result.stats.target_size = Some(target_size);
    result.stats.target_met = target_char_size(&result.code) <= target_size;
    result.stats.stopped_early = false;
    result.stats.checkpoints += prior_checkpoints;
    if result.stats.winner_structural != "lexical" {
        result.stats.stage = Some("full-search".into());
    }
    result
}

pub fn encode_candidate_job(job: &CandidateJob) -> Result<Vec<u8>, String> {
    crate::job_codec::encode(job)
        .map_err(|error| format!("failed to encode candidate job: {error}"))
}

pub fn decode_and_evaluate_candidate_job(bytes: &[u8]) -> Result<CandidateBatch, String> {
    let job: CandidateJob = crate::job_codec::decode(bytes)
        .map_err(|error| format!("failed to decode candidate job: {error}"))?;
    if (job.variant.root as usize) >= job.variant.ast.nodes.len()
        || !matches!(
            job.variant.ast.node(job.variant.root),
            storm_lua_syntax::ast::Node::Block(_)
        )
    {
        return Err(
            "failed to decode candidate job: variant root is not a valid Block node".into(),
        );
    }
    evaluate_candidate(job)
}

pub fn encode_search_context(context: &SearchContext) -> Result<Vec<u8>, String> {
    crate::job_codec::encode(context)
        .map_err(|error| format!("failed to encode search context: {error}"))
}

pub fn decode_search_context(bytes: &[u8]) -> Result<SearchContext, String> {
    crate::job_codec::decode(bytes)
        .map_err(|error| format!("failed to decode search context: {error}"))
}

fn prepare_search_from_parsed_deferred(
    source: &str,
    options: &CompileOptions,
    deduplicate: bool,
    parsed_ast: Ast,
    parsed_root: NodeId,
    prelude: Option<SearchPrelude>,
) -> Result<(SearchContext, Vec<CandidateJob>, Option<TrackedCoreState>), String> {
    let prelude = search_prelude(source, &parsed_ast, parsed_root, options, prelude)?;
    if prelude.lexical {
        let (context, jobs) = prepare_lexical(source, parsed_ast, parsed_root, options)?;
        return Ok((context, jobs, None));
    }
    let (base_ast, base_root, property_reads_hardcoded) =
        passes::property_reads::transform_property_reads(
            &parsed_ast,
            parsed_root,
            options.property.as_ref(),
        );
    prepare_search_from_base_internal(
        options,
        base_ast,
        base_root,
        property_reads_hardcoded,
        deduplicate,
        true,
    )
}

fn compile_code_obj1(source: &str, options: &CompileOptions) -> Result<CompileCodeResult, String> {
    options.validate_pass_toggles()?;
    let (parsed_ast, parsed_root, prelude) = parse_for_search(source, options)?;
    let (context, jobs, tracked_core) = prepare_search_from_parsed_deferred(
        source,
        options,
        true,
        parsed_ast,
        parsed_root,
        prelude,
    )?;
    let batches = jobs
        .into_iter()
        .map(evaluate_candidate)
        .collect::<Result<Vec<_>, _>>()?;
    let mut result = select_best_compact(context, batches)?;
    if let Some(tracked) = tracked_core {
        attach_deferred_origins(&mut result, tracked, source, options)?;
    }
    Ok(result)
}

/// Compile without an external semantic verifier. `target_size` activates
/// OBJ-2 target search within canonical search (checkpoints record progress;
/// a fitting candidate does not stop the search); absence of a target
/// preserves OBJ-1.
#[doc(hidden)]
pub fn compile_code_compact(
    source: &str,
    options: &CompileOptions,
) -> Result<CompileCodeResult, String> {
    let Some(target_size) = options.target_size else {
        return compile_code_obj1(source, options);
    };
    options.validate_pass_toggles()?;
    let (parsed_ast, parsed_root, prelude) = parse_for_search(source, options)?;
    let (attempt, tracked_core) = try_satisficing_from_parsed_internal(
        source,
        options,
        None,
        parsed_ast,
        parsed_root,
        prelude,
        true,
    )?;
    finish_target_attempt(attempt, tracked_core, target_size, source, options)
}

pub fn compile_code(source: &str, options: &CompileOptions) -> Result<CompileCodeResult, String> {
    compile_code_compact(source, options).map(CompileCodeResult::materialize_lexical_origins)
}

fn finish_target_attempt(
    mut attempt: SatisficingAttempt,
    tracked_core: Option<TrackedCoreState>,
    target_size: usize,
    source: &str,
    options: &CompileOptions,
) -> Result<CompileCodeResult, String> {
    match attempt.status {
        SatisficingStatus::Satisfied | SatisficingStatus::Stopped => Ok(attempt.result),
        SatisficingStatus::NeedsFullSearch => {
            let prior_checkpoints = attempt.result.stats.checkpoints;
            let (mut context, jobs) = take_satisficing_fallback(&mut attempt)
                .ok_or("satisficing fallback preparation missing")?;
            context.lexical_target = Some(target_size);
            let batches = jobs
                .into_iter()
                .map(evaluate_candidate)
                .collect::<Result<Vec<_>, _>>()?;
            let result = select_best_compact(context, batches)?;
            let mut result = finalize_satisficing_fallback(result, target_size, prior_checkpoints);
            if let Some(tracked) = tracked_core {
                attach_deferred_origins(&mut result, tracked, source, options)?;
            }
            Ok(result)
        }
    }
}

/// Compile while allowing the host to inspect the original parsed source once.
/// Inspection is read-only and happens before any transformation; its positions
/// are diagnostic points on this arena. The compiler retains the same validation,
/// candidate order and final result as `compile_code`. If parsing fails, the
/// callback is not invoked. No state is cached between compilations.
#[doc(hidden)]
pub fn compile_code_with_fallible_inspection_compact(
    source: &str,
    options: &CompileOptions,
    inspect: impl FnOnce(&Ast, NodeId, &storm_lua_syntax::parser::NodePositions) -> bool,
) -> Result<CompileCodeResult, String> {
    options.validate_pass_toggles()?;
    let lexical_options = options.environment
        == storm_lua_spec::environment::EnvironmentProfile::Extended
        || !options.host_bindings.is_empty();
    let want_ast_origins = options.origin_source.is_some() && !lexical_options;
    let (mut ast, root, positions, origin_seed) =
        storm_lua_syntax::parser::parse_source_for_inspection(source, want_ast_origins)?;
    if !inspect(&ast, root, &positions) {
        return Err("source inspection rejected compilation".into());
    }
    let prelude = run_search_prelude(source, &ast, root, options)?;
    if !prelude.lexical {
        if let Some(name) = options.origin_source.as_deref() {
            origin_seed.seed_into(&mut ast, &positions, name, source)?;
        }
    }
    // The origins own their ranges. Do not retain the original diagnostic/name
    // indexes or lexer tokens throughout every candidate search after seeding.
    drop(positions);
    if let Some(target) = options.target_size {
        let (attempt, tracked_core) = try_satisficing_from_parsed_internal(
            source,
            options,
            None,
            ast,
            root,
            Some(prelude),
            true,
        )?;
        finish_target_attempt(attempt, tracked_core, target, source, options)
    } else {
        let (context, jobs, tracked_core) =
            prepare_search_from_parsed_deferred(source, options, true, ast, root, Some(prelude))?;
        let batches = jobs
            .into_iter()
            .map(evaluate_candidate)
            .collect::<Result<Vec<_>, _>>()?;
        let mut result = select_best_compact(context, batches)?;
        if let Some(tracked) = tracked_core {
            attach_deferred_origins(&mut result, tracked, source, options)?;
        }
        Ok(result)
    }
}

#[doc(hidden)]
pub fn compile_code_with_source_inspection_compact(
    source: &str,
    options: &CompileOptions,
    inspect: impl FnOnce(&Ast, NodeId, &storm_lua_syntax::parser::NodePositions),
) -> Result<CompileCodeResult, String> {
    compile_code_with_fallible_inspection_compact(source, options, |ast, root, positions| {
        inspect(ast, root, positions);
        true
    })
}

pub fn compile_code_with_source_inspection(
    source: &str,
    options: &CompileOptions,
    inspect: impl FnOnce(&Ast, NodeId, &storm_lua_syntax::parser::NodePositions),
) -> Result<CompileCodeResult, String> {
    compile_code_with_source_inspection_compact(source, options, inspect)
        .map(CompileCodeResult::materialize_lexical_origins)
}

/// Native/Node candidate verification hook. Verification remains sequential so
/// callback invocation order stays compatible with the TS oracle.
pub fn compile_code_with_verifier(
    source: &str,
    options: &CompileOptions,
    mut verify_candidate: Option<&mut dyn FnMut(&str) -> bool>,
) -> Result<CompileCodeResult, String> {
    // FnMut verifiers may keep state: preserve every historical invocation,
    // including identical candidates. Only the no-verifier path deduplicates.
    options.validate_pass_toggles()?;
    let (parsed_ast, parsed_root, prelude) = parse_for_search(source, options)?;
    let (context, jobs, tracked_core) = prepare_search_from_parsed_deferred(
        source,
        options,
        verify_candidate.is_none(),
        parsed_ast,
        parsed_root,
        prelude,
    )?;
    let mut batches = Vec::with_capacity(jobs.len());
    for job in jobs {
        batches.push(evaluate_candidate_with_verifier(
            job,
            &mut verify_candidate,
        )?);
    }
    let mut result = select_best_compact(context, batches)?;
    if let Some(tracked) = tracked_core {
        attach_deferred_origins(&mut result, tracked, source, options)?;
    }
    let result = if let Some(target_size) = options.target_size {
        finalize_satisficing_fallback(result, target_size, 0)
    } else {
        result
    };
    Ok(result.materialize_lexical_origins())
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::field_reassign_with_default
)]
mod phase7_serialization_tests {
    use super::*;

    const TARGET_PROBE_SOURCE: &str = "function onTick()output.setNumber(1,1)output.setNumber(2,2)output.setNumber(3,3)output.setNumber(4,4)output.setBool(1,true)output.setBool(2,false)output.setBool(3,true)output.setBool(4,false)end";

    /// Target-size compilation evaluates one extra layout (the localized
    /// alias layout) per api-alias job. Tests that compare a target-mode
    /// result against the target-free candidate set must therefore strip
    /// the localized entries and add the extra attempts back.
    fn without_local_layouts(sizes: &[CandidateSize]) -> Vec<CandidateSize> {
        sizes
            .iter()
            .filter(|size| size.layout != "joint-api-local")
            .cloned()
            .collect()
    }

    fn alias_job_count(source: &str, options: &CompileOptions) -> usize {
        prepare_search(source, options)
            .unwrap()
            .1
            .iter()
            .filter(|job| job.toggles.enabled("api-alias-optimization"))
            .count()
    }

    #[test]
    fn target_size_prefers_localized_aliases_within_budget() {
        let free = compile_code(TARGET_PROBE_SOURCE, &CompileOptions::default()).unwrap();
        let free_size = target_char_size(&free.code);
        assert_eq!(free.stats.winner_layout, "joint-api");
        // A target that fits the localized layout selects it, even though
        // it is longer than the global-alias winner.
        let mut options = CompileOptions::default();
        options.target_size = Some(free_size + 12);
        let localized = compile_code(TARGET_PROBE_SOURCE, &options).unwrap();
        assert_eq!(localized.stats.winner_layout, "joint-api-local");
        assert!(target_char_size(&localized.code) <= free_size + 12);
        // Zero-cost newlines put a newline after the `local` keyword.
        assert!(localized.code.starts_with("local"));
        assert!(localized.stats.target_met);
        // A target that fits only the global layout must not select the
        // localized layout, even though it ranks first on speed: the
        // target is a hard budget cap.
        let mut options = CompileOptions::default();
        options.target_size = Some(free_size);
        let capped = compile_code(TARGET_PROBE_SOURCE, &options).unwrap();
        assert_eq!(capped.stats.winner_layout, "joint-api");
        assert!(target_char_size(&capped.code) <= free_size);
        assert!(capped.stats.target_met);
        // Target-free compilation is unchanged: the localized layout is
        // never generated, so the winner stays the global alias layout.
        assert!(!free.code.starts_with("local"));
    }

    /// Relaxed carrier synthesis inside the target-size localized
    /// layout: three straight-line `screen.getHeight()` calls are
    /// rejected by the strict gate (their aliased form is only three
    /// characters, so the carrier definition costs more characters
    /// than it saves), but within a target budget speed outranks
    /// size, so the localized layout synthesizes one carrier and
    /// calls it once instead of three times. The capped case checks
    /// that the relaxed layout, at one character over the free
    /// winner, never beats a fitting candidate.
    #[test]
    fn target_size_relaxed_carrier_layout_within_budget() {
        let source = "function onDraw()screen.drawText(0,0,screen.getHeight()+screen.getHeight()+screen.getHeight())end";
        let free = compile_code(source, &CompileOptions::default()).unwrap();
        assert_eq!(free.stats.winner_layout, "joint-api");
        let free_size = target_char_size(&free.code);
        let mut options = CompileOptions::default();
        options.target_size = Some(free_size + 5);
        let relaxed = compile_code(source, &options).unwrap();
        assert_eq!(relaxed.stats.winner_layout, "joint-api-local");
        assert!(relaxed.stats.target_met);
        assert!(target_char_size(&relaxed.code) <= free_size + 5);
        assert_eq!(relaxed.code.matches("getHeight()").count(), 1);
        parse_source(&relaxed.code).expect("relaxed carrier winner reparses");
        let mut options = CompileOptions::default();
        options.target_size = Some(free_size);
        let capped = compile_code(source, &options).unwrap();
        assert_eq!(capped.stats.winner_layout, "joint-api");
        assert!(capped.stats.target_met);
        assert!(target_char_size(&capped.code) <= free_size);
    }

    /// Target-size barrier relaxation (reuse): two straight-line
    /// `screen.getWidth()` calls separated by an unknown call keep two
    /// calls in the target-free winner (the alias definition is the only
    /// `screen.getWidth` text), but the target-size localized layout
    /// reuses the carrier across the barrier and wins with a single
    /// direct call inside the budget.
    #[test]
    fn target_size_barrier_relaxed_reuse_wins_within_budget() {
        let source = "function onDraw()local w=screen.getWidth()foo()local h=screen.getWidth()screen.drawRect(0,0,w,h)end";
        let free = compile_code(source, &CompileOptions::default()).unwrap();
        assert_eq!(free.stats.winner_layout, "joint-api");
        assert_eq!(free.code.matches("screen.getWidth()").count(), 0);
        let free_size = target_char_size(&free.code);
        let mut options = CompileOptions::default();
        options.target_size = Some(free_size + 2);
        let relaxed = compile_code(source, &options).unwrap();
        assert_eq!(relaxed.stats.winner_layout, "joint-api-local");
        assert!(relaxed.stats.target_met);
        assert!(target_char_size(&relaxed.code) <= free_size + 2);
        assert_eq!(relaxed.code.matches("screen.getWidth()").count(), 1);
        parse_source(&relaxed.code).expect("barrier-relaxed winner reparses");
    }

    /// Target-size barrier relaxation (synthesis): two straight-line
    /// `math.fmod` calls separated by a stateful call keep two calls in
    /// the target-free winner, but the target-size localized layout
    /// synthesizes one barrier-stable carrier and wins with a single
    /// call inside the budget.
    #[test]
    fn target_size_barrier_relaxed_synth_wins_within_budget() {
        let source = "function onTick()x=math.fmod(5.5,2)a=math.random(10)y=math.fmod(5.5,2)output.setNumber(1,x+y)end";
        let free = compile_code(source, &CompileOptions::default()).unwrap();
        assert_eq!(free.stats.winner_layout, "joint-api");
        assert_eq!(free.code.matches("math.fmod(5.5,2)").count(), 0);
        let free_size = target_char_size(&free.code);
        let mut options = CompileOptions::default();
        options.target_size = Some(free_size + 3);
        let relaxed = compile_code(source, &options).unwrap();
        assert_eq!(relaxed.stats.winner_layout, "joint-api-local");
        assert!(relaxed.stats.target_met);
        assert!(target_char_size(&relaxed.code) <= free_size + 3);
        assert_eq!(relaxed.code.matches("math.fmod(5.5,2)").count(), 1);
        parse_source(&relaxed.code).expect("barrier-relaxed winner reparses");
    }

    /// Target-free barrier-relaxed synthesis as an additional candidate
    /// (cycle 45): three straight-line `math.fmod` calls separated by
    /// unknown calls keep three calls in the target-free winner without
    /// the new layouts (joint-api, 97 characters), but the
    /// barrier-relaxed candidate collapses them into one carrier and
    /// wins at 91 characters. The previous layouts stay available, so a
    /// candidate like this can only win when it is smaller.
    #[test]
    fn target_free_barrier_relaxed_synth_candidate_wins() {
        let source = "function onTick()x=math.fmod(5.5,2)foo()y=math.fmod(5.5,2)foo()z=math.fmod(5.5,2)output.setNumber(1,x+y+z)end";
        let free = compile_code(source, &CompileOptions::default()).unwrap();
        assert_eq!(free.stats.winner_layout, "none-barrier-relaxed");
        assert_eq!(target_char_size(&free.code), 91);
        assert_eq!(free.code.matches("math.fmod(5.5,2)").count(), 1);
        parse_source(&free.code).expect("barrier-relaxed winner reparses");
    }

    /// Full-search winner selection for the LICM+S1 layout: with a
    /// generous target every candidate fits, so the combined layout
    /// (speed rank 0: LICM hoists the host reads and S1 caches the
    /// single math.min callee) beats the LICM-only layout. The
    /// capped case below checks that an over-target LICM layout never
    /// beats a fitting candidate.
    #[test]
    fn target_size_prefers_licm_layout_within_budget() {
        let source = "local s=0 function onTick() local t=0 for i=1,200 do t=t+input.getNumber(1)*2+input.getNumber(2)*3+math.min(i,50)*0.5 end s=t output.setNumber(1,t) output.setBool(1,t>100) end";
        let mut options = CompileOptions::default();
        options.target_size = Some(1000);
        let (mut context, jobs) = prepare_search(source, &options).unwrap();
        let batches = jobs
            .into_iter()
            .map(evaluate_candidate)
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        context.lexical_target = Some(1000);
        let result = select_best_compact(context, batches).unwrap();
        assert_eq!(result.stats.winner_layout, "joint-api-local-licm-s1");
        assert!(result.stats.target_met);
        parse_source(&result.code).expect("licm winner reparses");
    }

    #[test]
    fn target_size_cap_excludes_licm_layout_over_budget() {
        let source = "local s=0 function onTick() local t=0 for i=1,200 do t=t+input.getNumber(1)*2+input.getNumber(2)*3+math.min(i,50)*0.5 end s=t output.setNumber(1,t) output.setBool(1,t>100) end";
        // The localized alias layout for this source is 146 characters;
        // every LICM layout is longer, so at this target the localized
        // layout must win and the LICM layout must not, even though it
        // ranks first on speed among fitting candidates.
        let mut options = CompileOptions::default();
        options.target_size = Some(146);
        let (mut context, jobs) = prepare_search(source, &options).unwrap();
        let batches = jobs
            .into_iter()
            .map(evaluate_candidate)
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        context.lexical_target = Some(146);
        let result = select_best_compact(context, batches).unwrap();
        assert_eq!(result.stats.winner_layout, "joint-api-local");
        assert!(target_char_size(&result.code) <= 146);
        assert!(result.stats.target_met);
    }

    #[test]
    fn candidate_size_uses_the_public_utf16_billing_unit() {
        assert_eq!(target_char_size("aあ😀"), 4);
        assert_ne!(target_char_size("aあ😀"), "aあ😀".len());
    }

    #[test]
    fn satisficing_checkpoint_budget_returns_best_so_far() {
        let source = "function onTick()output.setNumber(1,1+2)end";
        let options = CompileOptions {
            target_size: Some(0),
            ..CompileOptions::default()
        };
        let attempt = try_satisficing(source, &options, Some(1)).expect("target attempt");
        assert_eq!(attempt.status, SatisficingStatus::Stopped);
        assert!(!attempt.result.stats.target_met);
        assert!(attempt.result.stats.stopped_early);
        assert_eq!(attempt.result.stats.checkpoints, 1);
        assert_eq!(attempt.result.stats.stage.as_deref(), Some("source"));
        assert_eq!(attempt.result.stats.candidates, 1);
        assert_eq!(attempt.result.code, source);
        parse_source(&attempt.result.code).expect("best-so-far output reparses");
    }

    #[test]
    fn satisficing_source_fit_continues_to_full_search() {
        let source = "function onTick()end\n";
        let options = CompileOptions {
            target_size: Some(source.encode_utf16().count()),
            ..CompileOptions::default()
        };
        let result = compile_code(source, &options).expect("already satisfied");
        // Option B: the fitting source does not stop the search; the
        // winner is the printed form and the search runs to completion.
        assert_eq!(result.code, "function\nonTick()end");
        assert!(result.stats.target_met);
        assert!(!result.stats.stopped_early);
        assert_eq!(result.stats.stage.as_deref(), Some("full-search"));
        assert!(result.stats.checkpoints >= 2);
    }

    #[test]
    fn satisficing_continues_past_fitting_checkpoint_to_full_search() {
        let source = "function onTick()output.setNumber(1,1+2)end";
        let options = CompileOptions {
            target_size: Some(41),
            ..CompileOptions::default()
        };
        let result = compile_code(source, &options).expect("target compile");
        // Option B: the fitting structural candidate does not stop the
        // search, but it still wins here because no speed layout fits 41.
        assert_eq!(result.code, "function\nonTick()output.setNumber(1,3)end");
        assert!(result.stats.target_met);
        assert!(!result.stats.stopped_early);
        assert_eq!(result.stats.stage.as_deref(), Some("full-search"));
    }

    #[test]
    fn satisficing_full_fallback_reports_unmet_target() {
        let source = "function onTick()output.setNumber(1,1+2)end";
        let options = CompileOptions {
            target_size: Some(0),
            ..CompileOptions::default()
        };
        let result = compile_code(source, &options).expect("full fallback");
        assert!(!result.stats.target_met);
        assert!(!result.stats.stopped_early);
        assert_eq!(result.stats.stage.as_deref(), Some("full-search"));
        assert!(result.stats.checkpoints >= 1);
        assert_eq!(result.code, "function\nonTick()output.setNumber(1,3)end");
    }

    const RESUME_SOURCE: &str = "local total=0
        function onTick()
          local x=input.getNumber(1) local y=input.getNumber(2)
          total=total+x+y output.setNumber(1,total+x+x+y)
        end
        function onDraw()
          local w=screen.getWidth()
          screen.drawLine(0,0,w,w) screen.drawText(1,1,total)
        end";

    #[test]
    fn missed_target_resumes_canonical_jobs_without_repeating_evaluated_prefix() {
        let options = CompileOptions {
            target_size: Some(0),
            ..Default::default()
        };
        let (canonical_context, canonical_jobs) = prepare_search(RESUME_SOURCE, &options).unwrap();
        assert!(
            canonical_jobs.len() > SATISFICING_MAX_CANDIDATE_JOBS,
            "fixture must actually exercise a remaining Worker batch"
        );
        let expected = select_best(
            canonical_context,
            canonical_jobs
                .clone()
                .into_iter()
                .map(|job| evaluate_candidate(job).unwrap())
                .collect(),
        )
        .unwrap();
        let mut attempt = try_satisficing(RESUME_SOURCE, &options, None).unwrap();
        assert_eq!(attempt.status, SatisficingStatus::NeedsFullSearch);
        let (context, remaining) = take_satisficing_fallback(&mut attempt).unwrap();
        assert_eq!(
            context.completed_batches.len(),
            SATISFICING_MAX_CANDIDATE_JOBS
        );
        assert_eq!(
            context.completed_batches.len() + remaining.len(),
            canonical_jobs.len()
        );
        let completed_orders = context
            .completed_batches
            .iter()
            .flat_map(|batch| batch.candidates.iter().map(|candidate| candidate.order))
            .collect::<std::collections::HashSet<_>>();
        let mut remaining_batches = Vec::new();
        for job in remaining.into_iter().rev() {
            let batch =
                decode_and_evaluate_candidate_job(&encode_candidate_job(&job).unwrap()).unwrap();
            assert!(batch
                .candidates
                .iter()
                .all(|c| !completed_orders.contains(&c.order)));
            remaining_batches.push(batch);
        }
        // Completed candidates survive context serialization to another worker.
        let decoded = decode_search_context(&encode_search_context(&context).unwrap()).unwrap();
        assert_eq!(
            decoded.completed_batches.len(),
            context.completed_batches.len()
        );
        let actual = select_best(decoded, remaining_batches).unwrap();
        assert_eq!(actual.code, expected.code);
        assert_eq!(actual.stats, expected.stats);
        assert_eq!(actual.api_aliases, expected.api_aliases);
    }

    /// Finish a target search through the checkpoint/resume route: run the
    /// bounded prefix, cross the same serialization boundary the Worker
    /// route uses, evaluate the remaining jobs, and select from the decoded
    /// context. This mirrors `finishTargetSearch` in the WASM adapter.
    fn split_route_result(source: &str, options: &CompileOptions) -> CompileCodeResult {
        let mut attempt = try_satisficing(source, options, None).unwrap();
        match attempt.status {
            SatisficingStatus::NeedsFullSearch => {
                let prior_checkpoints = attempt.result.stats.checkpoints;
                let (context, jobs) = take_satisficing_fallback(&mut attempt).unwrap();
                let context =
                    decode_search_context(&encode_search_context(&context).unwrap()).unwrap();
                let batches = jobs
                    .into_iter()
                    .map(|job| {
                        decode_and_evaluate_candidate_job(&encode_candidate_job(&job).unwrap())
                            .unwrap()
                    })
                    .collect::<Vec<_>>();
                let result = select_best(context, batches).unwrap();
                finalize_satisficing_fallback(
                    result,
                    options.target_size.unwrap(),
                    prior_checkpoints,
                )
            }
            _ => attempt.result,
        }
    }

    /// Regression: with a met target, the checkpoint/resume route selected
    /// a different winner than one-shot compilation. The canonical context
    /// built by `prepare_search_from_base` dropped the target, so selection
    /// through the serialized context fell back to plain size minimization
    /// (smallest fitting candidate) while the one-shot route, which sets
    /// the target on the context itself, applied target ranking (fastest
    /// fitting candidate). Same inputs must give the same winner through
    /// every route of the public API.
    #[test]
    fn target_split_route_matches_one_shot_winner() {
        let licm_source = "local s=0 function onTick() local t=0 for i=1,200 do t=t+input.getNumber(1)*2+input.getNumber(2)*3+math.min(i,50)*0.5 end s=t output.setNumber(1,t) output.setBool(1,t>100) end";
        let cases: &[(&str, CompileOptions)] = &[
            (
                licm_source,
                CompileOptions {
                    target_size: Some(1000),
                    ..Default::default()
                },
            ),
            (
                RESUME_SOURCE,
                CompileOptions {
                    target_size: Some(8192),
                    ..Default::default()
                },
            ),
            (
                RESUME_SOURCE,
                CompileOptions {
                    target_size: Some(8192),
                    mode: CompileMode::Smallest,
                    numeric_mode: NumericMode::Tolerant,
                    search_mode: SearchMode::Exhaustive,
                    zero_cost_newlines: true,
                    ..Default::default()
                },
            ),
        ];
        for (source, options) in cases {
            // The fixture must actually split: a bounded prefix runs in the
            // coordinator and the remaining jobs cross to the Worker route.
            let probe = try_satisficing(source, options, None).unwrap();
            assert_eq!(probe.status, SatisficingStatus::NeedsFullSearch);
            let one_shot = compile_code(source, options).unwrap();
            let split = split_route_result(source, options);
            assert_eq!(split.code, one_shot.code, "winner code diverged");
            assert_eq!(
                split.stats.winner_structural, one_shot.stats.winner_structural,
                "winner structural diverged"
            );
            assert_eq!(
                split.stats.winner_layout, one_shot.stats.winner_layout,
                "winner layout diverged"
            );
            assert_eq!(
                split.stats.candidate_sizes, one_shot.stats.candidate_sizes,
                "candidate size table diverged"
            );
            assert_eq!(split.stats.target_met, one_shot.stats.target_met);
            assert_eq!(split.api_aliases, one_shot.api_aliases);
        }
    }

    /// The canonical context returned by `prepare_search` must carry the
    /// target so that direct `select_best` completion (the `finishSearch`
    /// style route) applies the same winner ranking as one-shot compile.
    #[test]
    fn prepare_search_context_carries_the_target() {
        let source = "local s=0 function onTick() local t=0 for i=1,200 do t=t+input.getNumber(1)*2+input.getNumber(2)*3+math.min(i,50)*0.5 end s=t output.setNumber(1,t) output.setBool(1,t>100) end";
        let options = CompileOptions {
            target_size: Some(1000),
            ..Default::default()
        };
        let (context, jobs) = prepare_search(source, &options).unwrap();
        let batches = jobs
            .into_iter()
            .map(evaluate_candidate)
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let canonical = select_best(context, batches).unwrap();
        let one_shot = compile_code(source, &options).unwrap();
        assert_eq!(canonical.code, one_shot.code);
        assert_eq!(canonical.stats.winner_layout, one_shot.stats.winner_layout);
        assert_eq!(
            canonical.stats.candidate_sizes,
            one_shot.stats.candidate_sizes
        );
        assert_eq!(canonical.stats.target_size, Some(1000));
        assert!(canonical.stats.target_met);
    }

    #[test]
    fn target_miss_preserves_full_search_for_modes_and_property_specialization() {
        use crate::config::{PropertyConfig, PropertyMode};
        for numeric_mode in [NumericMode::Exact, NumericMode::Tolerant] {
            for mode in [CompileMode::Safe, CompileMode::Smallest] {
                for search_mode in [SearchMode::Fast, SearchMode::Exhaustive] {
                    let options = CompileOptions {
                        numeric_mode,
                        mode,
                        search_mode,
                        zero_cost_newlines: false,
                        property: Some(PropertyConfig {
                            mode: PropertyMode::Hardcode,
                            numbers: Some(std::collections::BTreeMap::from([("gain".into(), 1.5)])),
                            bools: None,
                            texts: None,
                        }),
                        ..Default::default()
                    };
                    let source = format!("gain=property.getNumber('gain')\n{RESUME_SOURCE}");
                    let baseline = compile_code(
                        &source,
                        &CompileOptions {
                            search_mode: SearchMode::Exhaustive,
                            ..options.clone()
                        },
                    )
                    .unwrap();
                    let alias_jobs = alias_job_count(
                        &source,
                        &CompileOptions {
                            target_size: Some(0),
                            ..options.clone()
                        },
                    );
                    let target = compile_code(
                        &source,
                        &CompileOptions {
                            target_size: Some(0),
                            ..options
                        },
                    )
                    .unwrap();
                    assert_eq!(
                        target.code, baseline.code,
                        "{numeric_mode:?}/{mode:?}/{search_mode:?}"
                    );
                    assert_eq!(
                        without_local_layouts(&target.stats.candidate_sizes),
                        baseline.stats.candidate_sizes
                    );
                    assert_eq!(
                        target.stats.attempted,
                        baseline.stats.attempted + alias_jobs
                    );
                    assert_eq!(
                        target.property_reads_hardcoded,
                        baseline.property_reads_hardcoded
                    );
                    assert!(!target.stats.target_met);
                    assert!(!target.stats.stopped_early);
                }
            }
        }
    }

    #[test]
    fn unmet_fast_target_retains_the_exhaustive_candidate_set() {
        let maximum = CompileOptions::default();
        let (_, canonical) = prepare_search(RESUME_SOURCE, &maximum).unwrap();
        assert!(canonical.len() > 2);
        let fast = CompileOptions {
            search_mode: SearchMode::Fast,
            search_beam_width: 1,
            ..maximum.clone()
        };
        assert_eq!(prepare_search(RESUME_SOURCE, &fast).unwrap().1.len(), 1);
        let expected = compile_code(RESUME_SOURCE, &maximum).unwrap();
        for beam in [1, 4, 16] {
            for limit in [0, target_char_size(&expected.code) - 1] {
                let options = CompileOptions {
                    target_size: Some(limit),
                    search_beam_width: beam,
                    ..fast.clone()
                };
                let alias_jobs = alias_job_count(RESUME_SOURCE, &options);
                let actual = compile_code(RESUME_SOURCE, &options).unwrap();
                assert_eq!(actual.code, expected.code);
                assert_eq!(
                    without_local_layouts(&actual.stats.candidate_sizes),
                    expected.stats.candidate_sizes
                );
                assert_eq!(
                    actual.stats.attempted,
                    expected.stats.attempted + alias_jobs
                );
                assert!(!actual.stats.target_met);
                assert!(!actual.stats.stopped_early);
            }
        }
    }

    #[test]
    fn completed_single_job_target_miss_does_not_export_work_again() {
        let source = "function onDraw()screen.drawRectF(1,2,3,4)end";
        let options = CompileOptions {
            target_size: Some(0),
            ..Default::default()
        };
        let mut attempt = try_satisficing(source, &options, None).unwrap();
        assert_eq!(attempt.status, SatisficingStatus::Stopped);
        assert!(take_satisficing_fallback(&mut attempt).is_none());
        let baseline = compile_code(source, &CompileOptions::default()).unwrap();
        assert_eq!(attempt.result.code, baseline.code);
        let alias_jobs = alias_job_count(source, &options);
        assert_eq!(
            attempt.result.stats.attempted,
            baseline.stats.attempted + alias_jobs
        );
        assert_eq!(attempt.result.stats.stage.as_deref(), Some("full-search"));
        assert!(!attempt.result.stats.stopped_early);
    }

    #[test]
    fn target_search_winner_reports_utf16_size() {
        let source = "-- 日本語😀\nfunction onTick()end";
        let options = CompileOptions {
            target_size: Some(source.encode_utf16().count()),
            ..CompileOptions::default()
        };
        let result = compile_code(source, &options).unwrap();
        // Option B: the comment is stripped by the winning candidate, so
        // the reported size is the winner's UTF-16 length, not the source's.
        assert_eq!(result.code, "function\nonTick()end");
        assert_eq!(
            result.stats.candidate_sizes[0].size,
            result.code.encode_utf16().count()
        );
        assert!(result.stats.target_met);
    }

    #[test]
    fn target_reached_by_the_last_canonical_job_is_not_an_early_stop() {
        let body = (0..64)
            .map(|i| format!("screen.drawRectF({},{},3,4)", i % 32, i / 32))
            .collect::<Vec<_>>()
            .join("\n");
        let source = format!("function onDraw()\n{body}\nend");
        let options = CompileOptions::default();
        let expected = compile_code(&source, &options).unwrap();
        let target = target_char_size(&expected.code);
        let (_, jobs) = prepare_search(&source, &options).unwrap();
        assert_eq!(jobs.len(), 1);
        let toggles = resolve_pass_toggles(&options.pass_toggles, options.numeric_mode);
        let direct = render_variant_candidate(&jobs[0].variant, &toggles, true, 0).unwrap();
        assert!(
            target_char_size(&direct.code) > target,
            "fixture must need the final candidate chain"
        );
        let actual = compile_code(
            &source,
            &CompileOptions {
                target_size: Some(target),
                ..options
            },
        )
        .unwrap();
        assert_eq!(actual.code, expected.code);
        assert_eq!(
            without_local_layouts(&actual.stats.candidate_sizes),
            expected.stats.candidate_sizes
        );
        assert!(actual.stats.target_met);
        assert!(!actual.stats.stopped_early);
        assert_eq!(actual.stats.stage.as_deref(), Some("full-search"));
    }

    #[test]
    fn candidate_job_binary_roundtrip_preserves_result() {
        let source = "function onTick()local a=input.getNumber(1)output.setNumber(1,a+1)end";
        let options = CompileOptions::default();
        let (context, jobs) = prepare_search(source, &options).expect("prepare");
        assert!(!jobs.is_empty());
        let direct = evaluate_candidate(jobs[0].clone()).expect("direct");
        let bytes = encode_candidate_job(&jobs[0]).expect("encode job");
        let roundtrip = decode_and_evaluate_candidate_job(&bytes).expect("roundtrip");
        assert_eq!(direct.candidates.len(), roundtrip.candidates.len());
        assert_eq!(direct.attempted, roundtrip.attempted);
        assert_eq!(direct.parse_rejected, roundtrip.parse_rejected);
        for (left, right) in direct.candidates.iter().zip(roundtrip.candidates.iter()) {
            assert_eq!(left.code, right.code);
            assert_eq!(left.size, right.size);
            assert_eq!(left.order, right.order);
            assert_eq!(left.structural, right.structural);
            assert_eq!(left.layout, right.layout);
        }
        let context_bytes = encode_search_context(&context).expect("encode context");
        let decoded = decode_search_context(&context_bytes).expect("decode context");
        assert_eq!(decoded.structural_names, context.structural_names);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod identity_origin_tests {
    use super::*;
    use crate::config::{PropertyConfig, PropertyMode};

    #[test]
    fn source_sized_target_continues_to_fastest_fitting_winner() {
        // Option B: a fitting source is no longer returned unexamined.
        // The winner must fit, its origins must validate for the winner
        // code, and it is the identity copy only when no optimized
        // candidate fits (the fallback). The folded first input pins that
        // optimization actually happens instead of an identity return.
        for source in [
            "function onTick()output.setNumber(1,2*3)end",
            "-- 😀雪\r\nfunction onTick()\r\n output.setNumber(1,2)\r\nend\r\n",
            "-- comment-only source",
            "",
        ] {
            for zero in [false, true] {
                let config = CompileOptions {
                    target_size: Some(8192),
                    origin_source: Some("input.lua".into()),
                    zero_cost_newlines: zero,
                    ..Default::default()
                };
                let result = try_satisficing(source, &config, None).unwrap().result;
                assert!(result.stats.target_met);
                assert!(!result.stats.stopped_early);
                if !zero && source == "function onTick()output.setNumber(1,2*3)end" {
                    assert_eq!(result.code, "function onTick()output.setNumber(1,6)end");
                }
                let origins = result.origins.unwrap();
                origins.validate_for_code(&result.code).unwrap();
                if result.stats.winner_structural == "target:source" {
                    assert_eq!(result.code, source);
                    assert_eq!(origins, GeneratedOrigins::identity("input.lua", source));
                }
            }
        }
        let config = CompileOptions {
            target_size: Some(8192),
            origin_source: Some("input.lua".into()),
            ..Default::default()
        };
        assert!(try_satisficing("local =", &config, None).is_err());
        assert!(
            try_satisficing("function onTick()pcall(function()end)end", &config, None).is_err()
        );
    }

    #[test]
    fn property_and_lexical_paths_are_not_mistaken_for_identity_copies() {
        let source = "function onTick()output.setNumber(1,property.getNumber('value'))end";
        let mut config = CompileOptions {
            target_size: Some(8192),
            origin_source: Some("input.lua".into()),
            property: Some(PropertyConfig {
                mode: PropertyMode::Hardcode,
                numbers: Some(std::collections::BTreeMap::from([("value".into(), 7.0)])),
                bools: None,
                texts: None,
            }),
            ..Default::default()
        };
        let result = try_satisficing(source, &config, None).unwrap().result;
        assert_ne!(result.code, source);
        assert!(!result.code.contains("getNumber"));
        let origins = result.origins.unwrap();
        origins.validate_for_code(&result.code).unwrap();
        assert_eq!(origins.unknown_bytes(), 0);
        config.property.as_mut().unwrap().mode = PropertyMode::Runtime;
        let result = try_satisficing(source, &config, None).unwrap().result;
        // Option B: the fitting source no longer wins by default; the
        // winner must still fit and its origins must validate for it.
        assert!(result.stats.target_met);
        assert!(!result.stats.stopped_early);
        let origins = result.origins.unwrap();
        origins.validate_for_code(&result.code).unwrap();
        if result.stats.winner_structural == "target:source" {
            assert_eq!(result.code, source);
            assert_eq!(origins, GeneratedOrigins::identity("input.lua", source));
        }
        config.property = None;
        let source = "local _ENV=_ENV -- not identity\nfunction onTick()output.setNumber(1,2)end";
        let result = try_satisficing(source, &config, None).unwrap().result;
        assert_eq!(result.stats.winner_structural, "lexical");
        let (expected_code, expected_origins) =
            storm_lua_syntax::print::lexical_minify_with_origins("input.lua", source).unwrap();
        assert_eq!(result.code, expected_code);
        assert_eq!(result.origins.unwrap(), expected_origins);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod shared_single_source_tests {
    use super::*;
    use std::cell::Cell;
    fn without_timings(mut value: CompileCodeResult) -> CompileCodeResult {
        // Compare all result fields except elapsed times of distinct executions.
        for pass in &mut value.passes {
            pass.elapsed_ms = None;
        }
        value
    }
    #[test]
    fn inspected_compilation_matches_the_original_entry_for_each_registered_pass_input() {
        for id in crate::pass_ids::OPTIMIZATION_PASS_IDS {
            let text = crate::provenance_pass_matrix::fixture(id);
            for target_size in [None, Some(0), Some(8192)] {
                for origin_source in [None, Some("controller.lua".into())] {
                    let options = CompileOptions {
                        target_size,
                        origin_source,
                        ..Default::default()
                    };
                    let expected = compile_code(&text, &options).unwrap();
                    let calls = Cell::new(0);
                    let actual = compile_code_with_source_inspection(
                        &text,
                        &options,
                        |ast, root, positions| {
                            calls.set(calls.get() + 1);
                            assert!(positions.get(root).is_some());
                            let (plain, plain_root) = parse_source(&text).unwrap();
                            assert_eq!(plain_root, root);
                            assert!(&plain == ast);
                        },
                    )
                    .unwrap();
                    assert_eq!(calls.get(), 1);
                    assert_eq!(
                        without_timings(actual),
                        without_timings(expected),
                        "pass={id},target={target_size:?}"
                    );
                }
            }
        }
    }
    #[test]
    fn inspected_error_and_conservative_paths_preserve_results_and_original_points() {
        for source in [
            "",
            "local =",
            "function onTick()pcall(function()end)end",
            "local _ENV=_ENV\r\nfunction onTick()output.setNumber(1,2)end",
            "-- 雪😀\r\nfunction onDraw()screen.drawText(1,1,'雪')end",
        ] {
            for target_size in [None, Some(8192)] {
                let options = CompileOptions {
                    target_size,
                    origin_source: Some("source.lua".into()),
                    ..Default::default()
                };
                let expected = compile_code(source, &options);
                let actual = compile_code_with_source_inspection(
                    source,
                    &options,
                    |ast, root, positions| {
                        let (plain, plain_root, plain_points) =
                            storm_lua_syntax::parser::parse_source_with_positions(source).unwrap();
                        assert_eq!(root, plain_root);
                        assert!(&plain == ast);
                        for node in 0..ast.nodes.len() {
                            assert_eq!(positions.get(node as u32), plain_points.get(node as u32));
                        }
                    },
                );
                match (actual, expected) {
                    (Ok(a), Ok(b)) => assert_eq!(without_timings(a), without_timings(b)),
                    (Err(a), Err(b)) => assert_eq!(a, b),
                    pair => panic!("result mismatch: {pair:?}"),
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod owned_lexical_candidate_tests {
    use super::*;
    #[test]
    fn lexical_job_transfers_its_exact_buffers_and_preserves_verifier_decisions() {
        let source = "local _ENV=_ENV -- 雪😀\r\nfunction onTick()output.setNumber(1,2)end\r\n";
        for mapped in [false, true] {
            let config = CompileOptions {
                origin_source: mapped.then(|| "lexical.lua".into()),
                ..Default::default()
            };
            let (_, mut jobs) = prepare_search(source, &config).unwrap();
            assert_eq!(jobs.len(), 1);
            let job = jobs.pop().unwrap();
            let code_pointer = job.lexical_source.as_ref().unwrap().as_ptr();
            let map_pointer = job.lexical_origins.as_ref().map(|o| o.tokens.as_ptr());
            let expected_code = job.lexical_source.as_ref().unwrap().clone();
            let expected_origins = job.lexical_origins.clone();
            let mut calls = Vec::new();
            let mut verify = |text: &str| {
                calls.push(text.to_string());
                true
            };
            let batch = evaluate_candidate_with_verifier(job, &mut Some(&mut verify)).unwrap();
            assert_eq!(calls, vec![expected_code.clone()]);
            assert_eq!(batch.attempted, 1);
            assert_eq!(batch.parse_rejected, 0);
            assert_eq!(batch.semantic_rejected, 0);
            let candidate = &batch.candidates[0];
            assert_eq!(candidate.code, expected_code);
            assert_eq!(
                candidate.code.as_ptr(),
                code_pointer,
                "consuming a job must not duplicate its completed source"
            );
            assert_eq!(
                candidate
                    .lexical_origins
                    .as_ref()
                    .map(|o| o.tokens.as_ptr()),
                map_pointer,
                "completed compact token vectors must move unchanged"
            );
            assert_eq!(
                candidate.lexical_origins.as_deref(),
                expected_origins.as_ref()
            );
            assert!(candidate.origins.is_none());
            let (_, mut jobs) = prepare_search(source, &config).unwrap();
            let mut rejected = 0;
            let mut reject = |text: &str| {
                assert_eq!(text, expected_code);
                rejected += 1;
                false
            };
            let batch =
                evaluate_candidate_with_verifier(jobs.pop().unwrap(), &mut Some(&mut reject))
                    .unwrap();
            assert_eq!(rejected, 1);
            assert!(batch.candidates.is_empty());
            assert_eq!(batch.semantic_rejected, 1);
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::field_reassign_with_default
)]
mod load_legality_gate_tests {
    use super::*;

    // 候補S10 の真の核: ラベル後にバリア局所変数を使う形は VM も拒否する。
    const USED_BARRIER: &str = "local a = 1 goto done local b = 2 ::done:: return a + b";
    // 第210ラウンドの方言規則: ラベル後に参照されないバリアは VM が受理する。
    const UNUSED_BARRIER: &str = "local a = 1 goto done local b = 2 ::done:: return a";
    // 候補S14: 死んだ関数の `...` 誤用（洗浄前は VM が拒否する）。
    const DEADFN_VARARG: &str = "local function f() return ... end return 1";
    // 候補S14 機構B: ループ内で一度だけ呼ばれる関数の break。
    const FUSION_BREAK: &str =
        "local i = 0 while i < 1 do i = i + 1 local function f() break end f() end return i";
    // 候補S14 機構Bの vararg 版: 呼ばれた非可変長関数の `return ...`。
    const FUSION_VARARG: &str = "local function f(a) return ... end return f(1)";

    fn locals_201() -> String {
        let mut s = String::from("local function f() local ");
        s.push_str(
            &(1..=201)
                .map(|i| format!("v{i}"))
                .collect::<Vec<_>>()
                .join(", "),
        );
        s.push_str(" = 1 return v201 end return f()");
        s
    }

    #[test]
    fn gate_rejects_vm_illegal_sources() {
        for src in [USED_BARRIER, DEADFN_VARARG, FUSION_BREAK, FUSION_VARARG] {
            assert!(
                compile_code(src, &CompileOptions::default()).is_err(),
                "expected rejection: {src}"
            );
        }
        let s = locals_201();
        assert!(
            compile_code(&s, &CompileOptions::default()).is_err(),
            "expected rejection: 201 locals"
        );
    }

    #[test]
    fn gate_accepts_vm_legal_sources() {
        for src in [
            UNUSED_BARRIER,
            "local a = 1 return a",
            "local function f() goto l local x = 5 ::l:: end return f()",
        ] {
            assert!(
                compile_code(src, &CompileOptions::default()).is_ok(),
                "expected acceptance: {src}"
            );
        }
    }

    #[test]
    fn gate_applies_on_target_path() {
        let mut options = CompileOptions::default();
        options.target_size = Some(64);
        assert!(
            compile_code(USED_BARRIER, &options).is_err(),
            "target path must reject too"
        );
        assert!(
            compile_code(UNUSED_BARRIER, &options).is_ok(),
            "target path must accept dialect-legal sources"
        );
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod deferred_origin_parity_tests {
    use super::*;

    #[test]
    fn deferred_origins_match_full_tracked_search_for_smallest_and_target() {
        let source = "\
function onTick()
    local a = input.getNumber(1) + input.getNumber(2)
    local b = input.getNumber(1) * 2 + input.getNumber(2) * 3
    for i = 1, 4 do
        output.setNumber(i, math.floor(a + b + i))
    end
    output.setBool(1, a > 0)
    output.setBool(2, b > 0)
end";

        for target_size in [None, Some(4096)] {
            let options = CompileOptions {
                mode: CompileMode::Smallest,
                target_size,
                origin_source: Some("deferred_parity.lua".into()),
                ..CompileOptions::default()
            };

            let deferred = compile_code(source, &options).unwrap();
            let (ctx, jobs) = prepare_search(source, &options).unwrap();
            let batches = jobs
                .into_iter()
                .map(evaluate_candidate)
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            let mut reference = select_best(ctx, batches).unwrap();
            if let Some(t) = target_size {
                reference = finalize_satisficing_fallback(reference, t, deferred.stats.checkpoints);
            }

            assert_eq!(deferred.code, reference.code);
            assert_eq!(deferred.origins, reference.origins);
            assert_eq!(deferred.api_aliases, reference.api_aliases);
            assert_eq!(
                deferred.stats.winner_structural,
                reference.stats.winner_structural
            );
            assert_eq!(deferred.stats.winner_layout, reference.stats.winner_layout);
            assert_eq!(
                deferred.stats.candidate_sizes,
                reference.stats.candidate_sizes
            );
            assert_eq!(deferred.stats.target_met, reference.stats.target_met);
        }
    }
}
