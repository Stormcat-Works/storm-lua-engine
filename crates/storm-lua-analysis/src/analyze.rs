//! `analyze` API（設計 §5）: パリティ規則 + リント Tier A + `--@storm` 抑制アノテーション。
//!
//! パイプライン(§1)の「解析のみ」区間に相当する。`link_project` と同じ
//! `analyze_structure`（§3/§4 のパリティ規則）を土台にするため、error 診断集合は
//! `link_project` と常に一致する（§5.1 の設計意図そのもの）。

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::diagnostic::{codes, Diagnostic, Range, Severity};
use crate::project::LuaProject;
use crate::structure::analyze_structure;
use crate::sw_restrict;
use storm_lua_syntax::lexer::Lexer;

/// Whether source is checked for a static build or for direct VM execution.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AnalyzeMode {
    /// Existing static require/ambient linkage contract; matches build diagnostics.
    #[default]
    Build,
    /// Independent source chunks with runtime host name resolution.
    Runtime,
}

/// `analyze` のオプション（設計 §5.1）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalyzeOptions {
    /// Runtime mode does not apply static require placement, return-value or dependency rules.
    #[serde(default)]
    pub mode: AnalyzeMode,
    /// Same script-visible profile used by runtime and build.
    #[serde(default)]
    pub environment: storm_lua_spec::environment::EnvironmentProfile,
    /// Host-provided paths, for name diagnostics and conservative compilation.
    #[serde(default)]
    pub host_bindings: Vec<String>,
    /// Language/API assumptions used by diagnostics; currently vehicle only.
    #[serde(default)]
    pub target: crate::CompilerTarget,
    /// 診断コードの抑制リスト。severity: error のコードは抑制できない（§7.2 と同じ制約）。
    #[serde(default)]
    pub disabled_rules: Vec<String>,
}

/// `analyze` の結果（設計 §5.1）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalyzeResult {
    /// false は内部エラーのみ。構文エラーは diagnostics 側で返る（v1 では常に true）。
    pub ok: bool,
    /// Diagnostics collected while processing the input.
    pub diagnostics: Vec<Diagnostic>,
}

/// `--@storm` 行コメント1件を解釈した結果。
enum StormDirective {
    /// `ignore(<code>)`。同一行の該当 code の診断を抑制する。
    Ignore(String),
}

/// `--@storm` プレフィックス以降のテキストを解釈する。未知の指示・引数はサイレント無視せず
/// `Err` として返し、呼び出し側が `unknown-storm-directive` 診断へ変換する（§7.2）。
fn parse_storm_directive(text: &str) -> Result<StormDirective, ()> {
    let rest = text.strip_prefix("--@storm").ok_or(())?.trim();
    let inner = rest
        .strip_prefix("ignore(")
        .and_then(|s| s.strip_suffix(')'));
    let Some(code) = inner else {
        return Err(());
    };
    let code = code.trim();
    if code.is_empty() || !code.chars().all(|c| c == '-' || c.is_ascii_alphanumeric()) {
        return Err(());
    }
    Ok(StormDirective::Ignore(code.to_string()))
}

/// 行ごとの抑制対象 code 集合。キーは `(module, line)`。
type IgnoreTargets = HashMap<(String, u32), HashSet<String>>;

/// `project.modules` の `--@storm` コメントを走査し、行ごとの抑制対象 code 集合と、
/// 未知指示の `unknown-storm-directive` 診断を求める。
/// 構文エラーで `analyze_structure` の modules に載らなかったモジュールは、
/// 以降の解析をスキップする方針（§5.1）に合わせてここでも対象外にする。
fn scan_storm_directives(
    modules: &BTreeMap<String, String>,
    parsed_module_keys: &HashSet<&str>,
) -> (IgnoreTargets, Vec<Diagnostic>) {
    let mut ignore_targets: HashMap<(String, u32), HashSet<String>> = HashMap::new();
    let mut directive_diagnostics = Vec::new();

    for (key, source) in modules {
        if !parsed_module_keys.contains(key.as_str()) {
            continue;
        }
        let mut lexer = Lexer::new(source).with_storm_comment_capture();
        if lexer.all().is_err() {
            // 構文エラーなら analyze_structure 側の syntax-error で既に報告済み
            // （parsed_module_keys に含まれないため通常ここには来ない）。
            continue;
        }
        for comment in lexer.storm_comments() {
            match parse_storm_directive(&comment.text) {
                Ok(StormDirective::Ignore(code)) => {
                    ignore_targets
                        .entry((key.clone(), comment.line))
                        .or_default()
                        .insert(code);
                }
                Err(()) => {
                    directive_diagnostics.push(
                        Diagnostic::error(
                            codes::UNKNOWN_STORM_DIRECTIVE,
                            format!("unrecognized \"--@storm\" directive: \"{}\".", comment.text),
                        )
                        .with_module(key.clone())
                        .with_range(Some(Range::point(comment.line, comment.col))),
                    );
                }
            }
        }
    }

    (ignore_targets, directive_diagnostics)
}

/// `--@storm ignore(<code>)` による抑制を適用する。severity: error は抑制不可（§7.2）。
fn apply_ignore_annotations(
    diagnostics: Vec<Diagnostic>,
    ignore_targets: &IgnoreTargets,
) -> Vec<Diagnostic> {
    diagnostics
        .into_iter()
        .filter(|d| {
            if d.severity == Severity::Error {
                return true;
            }
            let Some(module) = &d.module else {
                return true;
            };
            let Some(range) = &d.range else {
                return true;
            };
            !matches!(
                ignore_targets.get(&(module.clone(), range.line)),
                Some(codes) if codes.contains(d.code)
            )
        })
        .collect()
}

/// `AnalyzeOptions::disabled_rules` による抑制を適用する。severity: error は抑制不可（§5.1）。
fn apply_disabled_rules(
    diagnostics: Vec<Diagnostic>,
    disabled_rules: &[String],
) -> Vec<Diagnostic> {
    if disabled_rules.is_empty() {
        return diagnostics;
    }
    diagnostics
        .into_iter()
        .filter(|d| d.severity == Severity::Error || !disabled_rules.iter().any(|r| r == d.code))
        .collect()
}

/// `LuaProject` を解析する（設計 §5）。構文エラーで throw しない/`ok:false` にしない
/// （編集中呼び出しが前提。§5.1）。パリティ規則（§3/§4）は `link_project` と同じ診断を返す。
pub fn analyze(project: &LuaProject, options: &AnalyzeOptions) -> AnalyzeResult {
    if (!options.host_bindings.is_empty()
        && options.environment != storm_lua_spec::environment::EnvironmentProfile::Extended)
        || options
            .host_bindings
            .iter()
            .any(|p| !storm_lua_spec::environment::valid_binding_path(p))
    {
        return AnalyzeResult {
            ok: false,
            diagnostics: vec![Diagnostic::error(
                codes::INVALID_ENVIRONMENT,
                "Host bindings require the extended environment and valid dot-separated names.",
            )],
        };
    }
    if options.mode == AnalyzeMode::Runtime && !project.ambient.is_empty() {
        return AnalyzeResult {
            ok: false,
            diagnostics: vec![Diagnostic::error(
                codes::INVALID_ENVIRONMENT,
                "Runtime analysis uses explicit hostBindings, not build-time ambient injection.",
            )],
        };
    }
    let (mut diagnostics, modules, ambient_modules, reachable_modules) =
        if options.mode == AnalyzeMode::Runtime {
            let validation = crate::project::validate_runtime_project(project);
            let reachable: HashSet<String> = validation.modules.keys().cloned().collect();
            (
                validation.diagnostics,
                validation.modules,
                validation.ambient_modules,
                reachable,
            )
        } else {
            let structural = analyze_structure(project);
            (
                structural.diagnostics,
                structural.modules,
                structural.ambient_modules,
                structural.reachable_modules,
            )
        };

    let mut ambient_roots: HashSet<String> = project.ambient.keys().cloned().collect();
    ambient_roots.extend(
        options
            .host_bindings
            .iter()
            .filter_map(|p| p.split('.').next())
            .map(str::to_owned),
    );
    let mut used_ambient_keys: HashSet<(String, String)> = HashSet::new();
    let mut ambient_queue: std::collections::VecDeque<(String, String)> =
        std::collections::VecDeque::new();
    for (key, analysis) in &modules {
        if !reachable_modules.contains(key) {
            continue;
        }
        for usage in &analysis.ambient_usages {
            let pair = (usage.root.clone(), usage.member.clone());
            if ambient_modules.contains_key(&pair) && used_ambient_keys.insert(pair.clone()) {
                ambient_queue.push_back(pair);
            }
        }
    }
    while let Some(pair) = ambient_queue.pop_front() {
        if let Some(analysis) = ambient_modules.get(&pair) {
            for usage in &analysis.ambient_usages {
                let next = (usage.root.clone(), usage.member.clone());
                if ambient_modules.contains_key(&next) && used_ambient_keys.insert(next.clone()) {
                    ambient_queue.push_back(next);
                }
            }
        }
    }

    let module_resolutions: Vec<crate::resolver::Resolution> = modules
        .values()
        .map(|analysis| crate::resolver::resolve(&analysis.ast, analysis.root))
        .collect();
    let mut written_globals = std::collections::HashSet::new();
    for (analysis, res) in modules.values().zip(&module_resolutions) {
        crate::lint::collect_written_global_names_into(analysis, res, &mut written_globals);
    }
    for (_, analysis) in ambient_modules
        .iter()
        .filter(|(pair, _)| used_ambient_keys.contains(*pair))
    {
        let res = crate::resolver::resolve(&analysis.ast, analysis.root);
        crate::lint::collect_written_global_names_into(analysis, &res, &mut written_globals);
    }

    for ((key, analysis), res) in modules.iter().zip(&module_resolutions) {
        diagnostics.extend(crate::lint::lint_module_with_resolution(
            key,
            analysis,
            res,
            &written_globals,
            &ambient_roots,
        ));
        diagnostics.extend(sw_restrict::scan_module_in_environment_with_resolution(
            key,
            analysis,
            res,
            &written_globals,
            Severity::Warning,
            options.environment,
            &options.host_bindings,
        ));
        if let Some(reason) = crate::environment_checks::lexical_reason(
            &analysis.ast,
            options.environment,
            &options.host_bindings,
        ) {
            diagnostics.push(
                Diagnostic::warning(
                    codes::CONSERVATIVE_MINIFICATION,
                    format!("Minification will preserve tokens: {reason}."),
                )
                .with_module(key.clone()),
            );
        }
    }

    for (pair, analysis) in &ambient_modules {
        if !used_ambient_keys.contains(pair) {
            continue;
        }
        let label = format!("{}.{}", pair.0, pair.1);
        // Ambient library modules do not define onTick/onDraw themselves, so run
        // environment/unavailable-global checks without standalone phase scanning.
        diagnostics.extend(crate::environment_checks::diagnostics(
            &analysis.ast,
            analysis.root,
            Some(&analysis.positions),
            options.environment,
            &options.host_bindings,
            &written_globals,
            Severity::Warning,
            Some(&label),
        ));
    }

    let parsed_module_keys: HashSet<&str> = modules.keys().map(String::as_str).collect();
    let (ignore_targets, directive_diagnostics) =
        scan_storm_directives(&project.modules, &parsed_module_keys);
    diagnostics = apply_ignore_annotations(diagnostics, &ignore_targets);
    diagnostics.extend(directive_diagnostics);

    diagnostics = apply_disabled_rules(diagnostics, &options.disabled_rules);

    AnalyzeResult {
        ok: true,
        diagnostics,
    }
}
