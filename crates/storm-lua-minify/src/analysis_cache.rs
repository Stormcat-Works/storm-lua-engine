//! Lazy per-AST analysis cache for sequential optimization pipelines.
//!
//! `core_optimize` and `evaluate_candidate_with_verifier` run long sequences of
//! passes over the same AST, most of which are no-ops on any given script or
//! round. Historically each pass rebuilt `resolve(ast, root)`,
//! `EffectAnalyzer::new(ast, &res, root, true)`, and `mutated_builtin_roots`
//! from scratch — and unconditionally cloned `ast` and called `measure_size`
//! even when nothing changed.
//!
//! [`AnalysisCache`] holds `OnceCell`-backed slots for those pure analyses over
//! a single immutable `(&Ast, NodeId)`. Because [`AnalysisEffectsStorage`]
//! borrows `&Ast` and `&Resolution`, Rust's borrow checker statically prevents
//! mutating `ast` while the cache is alive: stale analyses are impossible by
//! construction, with zero `unsafe`.

use std::cell::OnceCell;
use std::collections::HashSet;

use crate::pass::PassResult;
use storm_lua_analysis::effects::{mutated_builtin_roots, EffectAnalyzer};
use storm_lua_analysis::resolver::{resolve, Resolution};
use storm_lua_syntax::ast::{Ast, NodeId};

/// Owned storage for `Resolution` and `mutated_builtin_roots`, declared on the
/// stack right before [`AnalysisEffectsStorage`] so reverse drop order drops
/// the borrowing [`EffectAnalyzer`] first.
pub(crate) struct AnalysisResolutionStorage {
    resolution: OnceCell<Resolution>,
    mutated: OnceCell<HashSet<String>>,
}

impl AnalysisResolutionStorage {
    pub(crate) fn new() -> Self {
        Self {
            resolution: OnceCell::new(),
            mutated: OnceCell::new(),
        }
    }
}

/// Owned storage for lazily built [`EffectAnalyzer`] instances borrowing from
/// `Ast` and [`AnalysisResolutionStorage`].
pub(crate) struct AnalysisEffectsStorage<'a> {
    effects_stable: OnceCell<EffectAnalyzer<'a>>,
    effects_unstable: OnceCell<EffectAnalyzer<'a>>,
}

impl<'a> AnalysisEffectsStorage<'a> {
    pub(crate) fn new() -> Self {
        Self {
            effects_stable: OnceCell::new(),
            effects_unstable: OnceCell::new(),
        }
    }
}

/// Read-only lazy analysis cache bound to one immutable `(Ast, NodeId)`.
pub(crate) struct AnalysisCache<'a> {
    ast: &'a Ast,
    root: NodeId,
    res_storage: &'a AnalysisResolutionStorage,
    effects_storage: &'a AnalysisEffectsStorage<'a>,
}

impl<'a> AnalysisCache<'a> {
    pub(crate) fn new(
        ast: &'a Ast,
        root: NodeId,
        res_storage: &'a AnalysisResolutionStorage,
        effects_storage: &'a AnalysisEffectsStorage<'a>,
    ) -> Self {
        Self {
            ast,
            root,
            res_storage,
            effects_storage,
        }
    }

    #[inline]
    pub(crate) fn ast(&self) -> &'a Ast {
        self.ast
    }

    #[inline]
    pub(crate) fn root(&self) -> NodeId {
        self.root
    }

    pub(crate) fn resolution(&self) -> &'a Resolution {
        self.res_storage
            .resolution
            .get_or_init(|| resolve(self.ast, self.root))
    }

    pub(crate) fn effects(&self) -> &'a EffectAnalyzer<'a> {
        self.effects_with_stable_reads(true)
    }

    pub(crate) fn effects_with_stable_reads(&self, stable_reads: bool) -> &'a EffectAnalyzer<'a> {
        let cell = if stable_reads {
            &self.effects_storage.effects_stable
        } else {
            &self.effects_storage.effects_unstable
        };
        cell.get_or_init(|| {
            EffectAnalyzer::new(self.ast, self.resolution(), self.root, stable_reads)
        })
    }

    pub(crate) fn mutated_builtin_roots(&self) -> &'a HashSet<String> {
        self.res_storage
            .mutated
            .get_or_init(|| mutated_builtin_roots(self.ast, self.resolution(), self.root))
    }
}

/// Result of running a pass against an immutable [`AnalysisCache`].
pub(crate) enum CachedPassOutcome {
    /// The pass left `ast` and `root` completely untouched. The caller can keep
    /// the current [`AnalysisCache`] alive and skip `measure_size` / empty-if
    /// re-verification.
    Unchanged {
        saved: Option<u64>,
        details: Option<Vec<String>>,
    },
    /// The pass produced a modified `Ast` (and possibly a new `root`). The
    /// caller drops [`AnalysisCache`], installs `ast`, and runs post-pass
    /// verification and size measurement.
    Replaced { ast: Ast, result: PassResult },
}

impl CachedPassOutcome {
    #[inline]
    pub(crate) fn unchanged() -> Self {
        Self::Unchanged {
            saved: Some(0),
            details: None,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::config::CompileOptions;
    use crate::search::compile_code;
    use storm_lua_syntax::parser::parse_source;

    #[test]
    fn analysis_cache_lazily_populates_and_reuses_entries() {
        let (ast, root) = parse_source(
            "local a=1 function onTick() local x=input.getNumber(1) output.setNumber(1,x+a) end",
        )
        .expect("parse");
        let res_storage = AnalysisResolutionStorage::new();
        let effects_storage = AnalysisEffectsStorage::new();
        let cache = AnalysisCache::new(&ast, root, &res_storage, &effects_storage);

        let r1 = cache.resolution() as *const _;
        let r2 = cache.resolution() as *const _;
        assert_eq!(r1, r2, "resolution must be cached by pointer identity");

        let e_true_1 = cache.effects() as *const _;
        let e_true_2 = cache.effects_with_stable_reads(true) as *const _;
        assert_eq!(
            e_true_1, e_true_2,
            "stable-read EffectAnalyzer must be cached"
        );

        let e_false_1 = cache.effects_with_stable_reads(false) as *const _;
        let e_false_2 = cache.effects_with_stable_reads(false) as *const _;
        assert_eq!(
            e_false_1, e_false_2,
            "unstable-read EffectAnalyzer must be cached"
        );
        assert_ne!(e_true_1, e_false_1);

        let m1 = cache.mutated_builtin_roots() as *const _;
        let m2 = cache.mutated_builtin_roots() as *const _;
        assert_eq!(m1, m2, "mutated_builtin_roots must be cached");
    }

    #[test]
    fn analysis_cache_preserves_target_and_sourcemap_contracts() {
        let src = r#"
local SCALE = 255
local function clamp(v)
    if v < 0 then return 0 end
    if v > 1 then return 1 end
    return v
end
function onTick()
    local x = input.getNumber(1)
    local y = input.getNumber(2)
    output.setNumber(1, clamp(x) * SCALE + clamp(y) * SCALE)
end
function onDraw()
    local w = screen.getWidth()
    local h = screen.getHeight()
    screen.setColor(255, 255, 255)
    screen.drawRectF(0, 0, w, h)
end
"#;
        let base_opts = CompileOptions {
            target_size: Some(4096),
            ..CompileOptions::default()
        };
        let r_base = compile_code(src, &base_opts).expect("compile without origins");
        let sm_opts = CompileOptions {
            origin_source: Some("test.lua".to_string()),
            ..base_opts
        };
        let r_sm = compile_code(src, &sm_opts).expect("compile with origins");
        assert_eq!(
            r_base.code, r_sm.code,
            "origin-tracked compilation must emit byte-for-byte identical Lua"
        );
        assert_eq!(r_base.stats.candidate_sizes, r_sm.stats.candidate_sizes);
        assert_eq!(r_base.stats.target_met, r_sm.stats.target_met);
        assert!(
            r_sm.origins.is_some(),
            "origin-tracked compilation must populate origins for source maps"
        );
    }
}
