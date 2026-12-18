//! Audit regression tests for v0.5.1 fixes.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::{BTreeMap, HashSet};
use storm_lua_analysis::ambient_scan::scan_ambient_refs;
use storm_lua_analysis::analyze::{analyze, AnalyzeMode, AnalyzeOptions};
use storm_lua_analysis::diagnostic::{codes, Severity};
use storm_lua_analysis::effects::EffectAnalyzer;
use storm_lua_analysis::environment_checks;
use storm_lua_analysis::project::{AmbientMember, AmbientNamespace, LuaProject};
use storm_lua_analysis::property_scan::scan_properties;
use storm_lua_analysis::require_scan::find_require_calls;
use storm_lua_analysis::resolver::resolve;
use storm_lua_analysis::structure::analyze_structure;
use storm_lua_analysis::sw_restrict;
use storm_lua_spec::environment::EnvironmentProfile;
use storm_lua_syntax::{parse_source, parse_source_with_positions, Node};

fn scan_phase(source: &str) -> Vec<storm_lua_analysis::Diagnostic> {
    let (ast, root, positions) = parse_source_with_positions(source).expect("valid lua");
    sw_restrict::scan_phase_restrictions("main", &ast, root, &positions, Severity::Warning)
}

#[test]
fn c02_screen_outside_ondraw() {
    let d_top = scan_phase("screen.drawRect(0, 0, 10, 10)");
    assert!(
        d_top.iter().any(|d| d.code == codes::SCREEN_OUTSIDE_ONDRAW),
        "expected screen-outside-ondraw at top level: {d_top:?}"
    );

    let d_tick = scan_phase("function onTick() screen.drawRect(0, 0, 10, 10) end");
    assert!(
        d_tick
            .iter()
            .any(|d| d.code == codes::SCREEN_OUTSIDE_ONDRAW),
        "expected screen-outside-ondraw inside onTick: {d_tick:?}"
    );

    let d_http = scan_phase("function httpReply() screen.drawText(0, 0, 'hi') end");
    assert!(
        d_http
            .iter()
            .any(|d| d.code == codes::SCREEN_OUTSIDE_ONDRAW),
        "expected screen-outside-ondraw inside httpReply: {d_http:?}"
    );

    let d_ok = scan_phase(
        "local function helper() screen.drawRect(0, 0, 10, 10) end\nfunction onDraw() helper() end",
    );
    assert!(d_ok.is_empty(), "unexpected diagnostics: {d_ok:?}");
}

#[test]
fn c03_phase_bypasses_are_detected() {
    // Bracket indexing, parenthesized, method syntax
    for src in [
        r#"x = input["getNumber"](1)"#,
        "x = (input).getNumber(1)",
        "x = input:getNumber()",
        "local o = output; o.setNumber(1, 1)",
        "local t = {input}; x = t[1].getBool(1)",
        "f = output.setBool; f(1, true)",
    ] {
        let diags = scan_phase(src);
        assert!(
            !diags.is_empty(),
            "expected phase violation for `{src}`, got none"
        );
    }

    // Shared helper called from BOTH onTick and onDraw must be flagged
    let shared = scan_phase(
        "local function h() return input.getNumber(1) end\nfunction onTick() h() end\nfunction onDraw() h() end",
    );
    assert!(
        shared.iter().any(|d| d.code == codes::INPUT_OUTSIDE_ONTICK),
        "shared helper called from onDraw must fail: {shared:?}"
    );

    // Direct call to onTick() from onDraw() must be flagged
    let cross_cb = scan_phase(
        "function onTick() return input.getNumber(1) end\nfunction onDraw() onTick() end",
    );
    assert!(
        cross_cb
            .iter()
            .any(|d| d.code == codes::INPUT_OUTSIDE_ONTICK),
        "calling onTick() from onDraw() must fail: {cross_cb:?}"
    );

    // Nested onDraw inside onTick must NOT inherit onTick phase
    let nested_draw =
        scan_phase("function onTick() function onDraw() return input.getNumber(1) end end");
    assert!(
        nested_draw
            .iter()
            .any(|d| d.code == codes::INPUT_OUTSIDE_ONTICK),
        "nested onDraw inside onTick must not inherit onTick phase: {nested_draw:?}"
    );

    // Nested onTick inside onDraw must NOT inherit onDraw phase
    let nested_tick =
        scan_phase("function onDraw() function onTick() screen.drawRect(0, 0, 1, 1) end end");
    assert!(
        nested_tick
            .iter()
            .any(|d| d.code == codes::SCREEN_OUTSIDE_ONDRAW),
        "nested onTick inside onDraw must not inherit onDraw phase: {nested_tick:?}"
    );

    // Local onTick does NOT grant onTick phase
    let local_tick = scan_phase("local function onTick() return input.getNumber(1) end\nonTick()");
    assert!(
        local_tick
            .iter()
            .any(|d| d.code == codes::INPUT_OUTSIDE_ONTICK),
        "local onTick must not grant onTick phase: {local_tick:?}"
    );
}

#[test]
fn c04_phase_false_positives_are_fixed() {
    // Local shadowing of input/output
    let shadow1 = scan_phase("local function f(input, output) return input.x + output.y end");
    assert!(
        shadow1.is_empty(),
        "shadowed params false positive: {shadow1:?}"
    );

    let shadow2 = scan_phase("local input = {x = 1} local y = input.x");
    assert!(
        shadow2.is_empty(),
        "shadowed local false positive: {shadow2:?}"
    );

    // Valid helper forms: local h = function(), onTick = f, M:f()
    let helper_forms = scan_phase(
        "local h = function() return input.getNumber(1) end\n\
         local M = {}\n\
         function M:f() output.setNumber(1, h()) end\n\
         local function tick() M:f() end\n\
         onTick = tick",
    );
    assert!(
        helper_forms.is_empty(),
        "valid helper forms false positive: {helper_forms:?}"
    );

    // Property read at top-level aliased and called ONLY inside onTick is valid
    let alias_ok = scan_phase("local set = output.setNumber\nfunction onTick() set(1, 42) end");
    assert!(
        alias_ok.is_empty(),
        "top-level property read called only inside onTick should be valid: {alias_ok:?}"
    );

    // Calling that alias outside onTick IS flagged
    let alias_bad = scan_phase("local set = output.setNumber\nset(1, 42)");
    assert!(
        alias_bad
            .iter()
            .any(|d| d.code == codes::OUTPUT_OUTSIDE_ONTICK),
        "alias called outside onTick should be flagged: {alias_bad:?}"
    );
}

#[test]
fn c05_env_field_does_not_bypass_environment_checks() {
    let (ast, root, positions) =
        parse_source_with_positions("local t = {} t._ENV = 1 io.open('x')").expect("valid lua");
    let diags = environment_checks::diagnostics(
        &ast,
        root,
        Some(&positions),
        EnvironmentProfile::Game,
        &[],
        &HashSet::new(),
        Severity::Error,
        None,
    );
    assert!(
        diags.iter().any(|d| d.code == codes::SW_UNAVAILABLE_GLOBAL),
        "t._ENV field must not suppress io.open check: {diags:?}"
    );
    assert!(
        environment_checks::lexical_reason(&ast, EnvironmentProfile::Game, &[]).is_none(),
        "t._ENV field must not trigger lexical_reason"
    );
}

#[test]
fn c06_vehicle_unavailable_globals() {
    for src in [
        "local x = utf8.len('a')",
        "local v = _VERSION",
        "setfenv(1, {})",
        "local e = getfenv(1)",
        "local b = bit32.band(1, 2)",
    ] {
        let (ast, root, positions) = parse_source_with_positions(src).expect("valid lua");
        let diags = environment_checks::diagnostics(
            &ast,
            root,
            Some(&positions),
            EnvironmentProfile::Game,
            &[],
            &HashSet::new(),
            Severity::Error,
            None,
        );
        assert!(
            diags.iter().any(|d| d.code == codes::SW_UNAVAILABLE_GLOBAL),
            "expected Vehicle unavailable global for `{src}`, got {diags:?}"
        );
    }
}

#[test]
fn c07_reassigned_function_not_summarized() {
    let (ast, root) =
        parse_source("local function f() return 1 end\nf = function() print(1) end\nlocal x = f()")
            .expect("valid lua");
    let res = resolve(&ast, root);
    let f_bid = res
        .bindings
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, b)| ast.strings.get(b.name) == "f")
        .map(|(i, _)| i as u32)
        .expect("f binding");
    assert!(
        res.binding(f_bid).function_node.is_none(),
        "reassigned function binding must not keep function_node"
    );
    let effects = EffectAnalyzer::new(&ast, &res, root, false);
    let call_node = ast
        .nodes
        .iter()
        .enumerate()
        .find_map(|(i, n)| matches!(n, Node::Call(..)).then_some(i as u32))
        .expect("call node");
    // There are two calls: print(1) and f(); check the last call (f())
    let last_call = ast
        .nodes
        .iter()
        .enumerate()
        .rev()
        .find_map(|(i, n)| matches!(n, Node::Call(..)).then_some(i as u32))
        .expect("last call");
    assert!(
        !effects.is_droppable(last_call),
        "call to reassigned function f() must not be droppable (first call={call_node})"
    );
}

#[test]
fn c08_table_key_escapes_builtin_root() {
    let (ast, root) =
        parse_source("local t = {[math] = 1}\nlocal x = math.sin(1)").expect("valid lua");
    let res = resolve(&ast, root);
    let effects = EffectAnalyzer::new(&ast, &res, root, false);
    let call_node = ast
        .nodes
        .iter()
        .enumerate()
        .find_map(|(i, n)| matches!(n, Node::Call(..)).then_some(i as u32))
        .expect("math.sin call");
    assert!(
        !effects.is_droppable(call_node),
        "math.sin(1) must not be droppable after {{[math] = 1}}"
    );
}

#[test]
fn c09_colon_method_call_on_pure_function_not_droppable() {
    let (ast, root) =
        parse_source("local function f() return 1 end\nlocal x = f:m()").expect("valid lua");
    let res = resolve(&ast, root);
    let effects = EffectAnalyzer::new(&ast, &res, root, false);
    let call_node = ast
        .nodes
        .iter()
        .enumerate()
        .find_map(|(i, n)| matches!(n, Node::Call(_, _, Some(_))).then_some(i as u32))
        .expect("colon call");
    assert!(
        !effects.is_droppable(call_node),
        "colon call f:m() must not be droppable"
    );
}

#[test]
fn c10_unverified_total_api_wrapper_not_droppable() {
    let (ast, root) =
        parse_source("local function w(x) return math.sin(x) end\nlocal y = w('bad')")
            .expect("valid lua");
    let res = resolve(&ast, root);
    let effects = EffectAnalyzer::new(&ast, &res, root, false);
    let last_call = ast
        .nodes
        .iter()
        .enumerate()
        .rev()
        .find_map(|(i, n)| matches!(n, Node::Call(..)).then_some(i as u32))
        .expect("w('bad') call");
    assert!(
        !effects.is_droppable(last_call),
        "w('bad') calling unverified math.sin(x) must not be droppable"
    );
}

#[test]
fn c11_total_api_trailing_call_or_vararg_not_droppable() {
    for src in [
        "local function g() return 'bad' end\nlocal x = math.max(1, g())",
        "local function f(...) local x = math.min(1, ...) end",
        "local function g() return 'bad' end\nlocal x = math.atan(1, g())",
    ] {
        let (ast, root) = parse_source(src).expect("valid lua");
        let res = resolve(&ast, root);
        let effects = EffectAnalyzer::new(&ast, &res, root, false);
        // Find the math.* call (outermost Call node)
        let math_call = ast
            .nodes
            .iter()
            .enumerate()
            .find_map(|(i, n)| match n {
                Node::Call(callee, _, None) if matches!(ast.node(*callee), Node::Index(..)) => {
                    Some(i as u32)
                }
                _ => None,
            })
            .expect("math call");
        assert!(
            !effects.is_droppable(math_call),
            "math call with trailing call/vararg must not be droppable in `{src}`"
        );
    }
}

#[test]
fn c12_loops_goto_and_non_numeric_fornum_not_droppable() {
    for body in [
        "while true do end",
        "repeat until false",
        "::a:: goto a",
        "local a, b = 'x', 'y'\nfor i = a, b do end",
    ] {
        let src = format!("local function f() {body} end\nlocal x = f()");
        let (ast, root) = parse_source(&src).expect("valid lua");
        let res = resolve(&ast, root);
        let effects = EffectAnalyzer::new(&ast, &res, root, false);
        let call_f = ast
            .nodes
            .iter()
            .enumerate()
            .rev()
            .find_map(|(i, n)| matches!(n, Node::Call(..)).then_some(i as u32))
            .expect("call to f()");
        assert!(
            !effects.is_droppable(call_f),
            "call to function containing `{body}` must not be droppable"
        );
    }
}

#[test]
fn c13_dynamic_property_in_global_function_counts_dynamic() {
    let scan = scan_properties("function f(k) return property.getNumber(k) end");
    assert!(
        scan.dynamic_count >= 1,
        "expected dynamic_count >= 1 for global function param, got {scan:?}"
    );
}

#[test]
fn c14_shadowed_require_and_ambient_and_indirect_require() {
    // Shadowed local require is NOT a module require
    let (ast, root) = parse_source("local function require(x) return x end\nlocal y = require(z)")
        .expect("valid lua");
    let reqs = find_require_calls(&ast, root);
    assert!(
        reqs.is_empty(),
        "shadowed local require should not be scanned: {reqs:?}"
    );

    // Indirect / aliased global require IS diagnosed
    for src in ["local f = require", "local m = (require)('m')"] {
        let (ast, root) = parse_source(src).expect("valid lua");
        let reqs = find_require_calls(&ast, root);
        assert!(
            !reqs.is_empty(),
            "expected indirect/aliased require to be diagnosed for `{src}`"
        );
    }

    // Shadowed ambient root is NOT an ambient usage
    let mut ambient = BTreeMap::new();
    let mut members = BTreeMap::new();
    members.insert(
        "a".to_string(),
        AmbientMember::Module {
            source: "return 1".to_string(),
        },
    );
    ambient.insert("lib".to_string(), AmbientNamespace { members });
    let (ast, root, positions) =
        parse_source_with_positions("local lib = {a = 7}\nreturn lib.a").expect("valid lua");
    let (usages, _) = scan_ambient_refs(&ast, root, &positions, "main", &ambient);
    assert!(
        usages.is_empty(),
        "shadowed local lib must not trigger ambient usage: {usages:?}"
    );
}

#[test]
fn c15_and_b10_ambient_diagnostics_and_unused_collision() {
    let mut ambient = BTreeMap::new();
    let mut members = BTreeMap::new();
    members.insert(
        "bad".to_string(),
        AmbientMember::Module {
            source: "local x = io.open('a') return x".to_string(),
        },
    );
    ambient.insert("sim".to_string(), AmbientNamespace { members });

    // C-15: used ambient module gets sw_restrict/environment diagnostics in analyze()
    let project = LuaProject {
        entry: "main".to_string(),
        modules: BTreeMap::from([("main".to_string(), "local v = sim.bad".to_string())]),
        ambient: ambient.clone(),
    };
    let result = analyze(
        &project,
        &AnalyzeOptions {
            mode: AnalyzeMode::Build,
            environment: EnvironmentProfile::Game,
            ..Default::default()
        },
    );
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.code == codes::SW_UNAVAILABLE_GLOBAL),
        "expected unavailable global diagnostic from used ambient module: {:?}",
        result.diagnostics
    );

    // B-10: unused regular module colliding with ambient namespace is still blocking
    let colliding = LuaProject {
        entry: "main".to_string(),
        modules: BTreeMap::from([
            ("main".to_string(), "local x = 1".to_string()),
            ("sim.bad".to_string(), "return 2".to_string()),
        ]),
        ambient,
    };
    let structural = analyze_structure(&colliding);
    assert!(
        structural.has_blocking_error(&colliding),
        "unused module colliding with ambient root must be blocking: {:?}",
        structural.diagnostics
    );
}

// REV1-01: multi-return initialization and conditional `function f()` must not produce a pure FunctionSummary
#[test]
fn rev1_01_multi_return_and_conditional_funcstat() {
    let src_multi = r#"
local function make()
    return 1, function() output.setNumber(1, 42) end
end
local a, f = make()
local function f_other() return 1 end
if false then f = f_other end
function onTick()
    f()
end
"#;
    let (ast, root) = parse_source(src_multi).expect("valid lua");
    let res = resolve(&ast, root);
    let effects = EffectAnalyzer::new(&ast, &res, root, false);
    let last_call = ast
        .nodes
        .iter()
        .enumerate()
        .rev()
        .find_map(|(i, n)| matches!(n, Node::Call(..)).then_some(i as u32))
        .expect("call to f()");
    assert!(
        !effects.is_droppable(last_call),
        "multi-return initialized local `f()` must not be droppable"
    );

    // Conditional `local f; if cond then function f() return 1 end end`
    let src_cond = r#"
local f
if input.getBool(1) then
    function f() return 1 end
end
function onTick()
    f()
end
"#;
    let (ast2, root2) = parse_source(src_cond).expect("valid lua");
    let res2 = resolve(&ast2, root2);
    let effects2 = EffectAnalyzer::new(&ast2, &res2, root2, false);
    let last_call2 = ast2
        .nodes
        .iter()
        .enumerate()
        .rev()
        .find_map(|(i, n)| matches!(n, Node::Call(..)).then_some(i as u32))
        .expect("call to f()");
    assert!(
        !effects2.is_droppable(last_call2),
        "conditionally assigned `function f()` must not be droppable"
    );
}

// REV1-04, REV1-05: sw_restrict mixed tables, returned API fn, field assign, closure escape
#[test]
fn rev1_04_05_sw_restrict_soundness() {
    // REV1-04: mixed table {set = output.setNumber, helper = fn, draw = screen.drawRect}
    let mixed_src = r#"
local M = {
    set = output.setNumber,
    helper = function() return 1 end,
    draw = screen.drawRect,
}
function onTick()
    M.set(1, M.helper())
    M.draw(0, 0, 1, 1)
end
function onDraw()
    local _ = M.helper()
end
"#;
    let mixed_proj = LuaProject {
        entry: "main".to_string(),
        modules: BTreeMap::from([("main".to_string(), mixed_src.to_string())]),
        ambient: BTreeMap::new(),
    };
    let mixed_res = analyze(
        &mixed_proj,
        &AnalyzeOptions {
            mode: AnalyzeMode::Build,
            environment: EnvironmentProfile::Game,
            ..Default::default()
        },
    );
    assert!(
        mixed_res
            .diagnostics
            .iter()
            .any(|d| d.code == codes::SCREEN_OUTSIDE_ONDRAW),
        "REV1-04 must catch M.draw inside onTick: {:?}",
        mixed_res.diagnostics
    );
    assert!(
        !mixed_res
            .diagnostics
            .iter()
            .any(|d| d.code == codes::OUTPUT_OUTSIDE_ONTICK),
        "REV1-04 must not false-positive on M.helper inside onDraw: {:?}",
        mixed_res.diagnostics
    );

    // REV1-05: returned API fn, field assign, escaping closure arg
    for (label, src) in [
        (
            "returned_api_fn",
            "local function get() return output.setNumber end\nfunction onDraw() get()(1, 1) end\n",
        ),
        (
            "field_assign",
            "local M = {}\nM.f = output.setNumber\nfunction onDraw() M.f(1, 1) end\n",
        ),
        (
            "escaping_closure",
            "local function reg(cb) g = cb end\nfunction onTick() reg(function() output.setNumber(1, 1) end) end\n",
        ),
    ] {
        let p = LuaProject {
            entry: "main".to_string(),
            modules: BTreeMap::from([("main".to_string(), src.to_string())]),
            ambient: BTreeMap::new(),
        };
        let r = analyze(
            &p,
            &AnalyzeOptions {
                mode: AnalyzeMode::Build,
                environment: EnvironmentProfile::Game,
                ..Default::default()
            },
        );
        assert!(
            r.diagnostics
                .iter()
                .any(|d| d.code == codes::OUTPUT_OUTSIDE_ONTICK),
            "REV1-05 ({label}) must flag output outside onTick: {:?}",
            r.diagnostics
        );
    }
}

// REV1-06: _ENV rebinding must be lexically scoped, not chunk-wide
#[test]
fn rev1_06_env_rebind_lexical_scoping() {
    for (label, src) in [
        (
            "identity_env",
            "local _ENV = _ENV\nfunction onTick() io.open('x') end\n",
        ),
        (
            "param_env_other_fn",
            "local function sandbox(_ENV) return foo end\nfunction onTick() os.execute('x') end\n",
        ),
    ] {
        let p = LuaProject {
            entry: "main".to_string(),
            modules: BTreeMap::from([("main".to_string(), src.to_string())]),
            ambient: BTreeMap::new(),
        };
        let r = analyze(
            &p,
            &AnalyzeOptions {
                mode: AnalyzeMode::Build,
                environment: EnvironmentProfile::Game,
                ..Default::default()
            },
        );
        assert!(
            r.diagnostics
                .iter()
                .any(|d| d.code == codes::SW_UNAVAILABLE_GLOBAL),
            "REV1-06 ({label}) must still flag unavailable global: {:?}",
            r.diagnostics
        );
    }
}

// REV1-07: (_ENV).require(...) and local _ENV = {require=require}; _ENV.require(...)
#[test]
fn rev1_07_env_require_paren_and_local_table() {
    for (label, src) in [
        (
            "paren_env_require",
            "local m = (_ENV).require('missing_mod')\n",
        ),
        (
            "local_env_table_require",
            "local _ENV = {require = require}\nlocal m = _ENV.require('missing_mod')\n",
        ),
    ] {
        let p = LuaProject {
            entry: "main".to_string(),
            modules: BTreeMap::from([("main".to_string(), src.to_string())]),
            ambient: BTreeMap::new(),
        };
        let s = analyze_structure(&p);
        assert!(
            s.has_blocking_error(&p),
            "REV1-07 ({label}) must detect require of missing_mod: {:?}",
            s.diagnostics
        );
    }
}

// ============================================================================
// Round-1 Adversarial Review Regression Tests (Findings #5 - #17)
// ============================================================================

fn phase_diags(src: &str) -> Vec<storm_lua_analysis::Diagnostic> {
    let (ast, root, positions) =
        storm_lua_syntax::parse_source_with_positions(src).expect("valid lua");
    storm_lua_analysis::sw_restrict::scan_phase_restrictions(
        "main",
        &ast,
        root,
        &positions,
        storm_lua_analysis::Severity::Warning,
    )
}

#[test]
fn r1_f05_conditional_global_funcstat_and_forward_calls() {
    // Global Funcstat inside if / loop / nested function must not set function_node.
    for (label, src) in [
        (
            "global_in_if",
            "if input.getBool(1) then function f() return 1 end end\nfunction onTick() f() end\n",
        ),
        (
            "global_in_while",
            "while input.getBool(1) do function f() return 1 end end\nfunction onTick() f() end\n",
        ),
        (
            "global_in_nested_fn",
            "function init() function f() return 1 end end\nfunction onTick() f() end\n",
        ),
    ] {
        let (ast, root) = parse_source(src).expect("valid lua");
        let res = resolve(&ast, root);
        let effects = EffectAnalyzer::new(&ast, &res, root, false);
        let last_call = ast
            .nodes
            .iter()
            .enumerate()
            .rev()
            .find_map(|(i, n)| matches!(n, Node::Call(..)).then_some(i as u32))
            .expect("call to f()");
        assert!(
            !effects.is_droppable(last_call),
            "F05 ({label}): call to conditionally defined global f() must not be droppable"
        );
    }

    // Forward call before Funcstat must not be marked droppable.
    for (label, src) in [
        (
            "local_forward_call",
            "local f\nf()\nfunction f() return 1 end\n",
        ),
        ("global_forward_call", "f()\nfunction f() return 1 end\n"),
        (
            "indirect_forward_call",
            "local f\nlocal function g() return f() end\ng()\nfunction f() return 1 end\n",
        ),
    ] {
        let (ast, root) = parse_source(src).expect("valid lua");
        let res = resolve(&ast, root);
        let effects = EffectAnalyzer::new(&ast, &res, root, false);
        let first_call = ast
            .nodes
            .iter()
            .enumerate()
            .find_map(|(i, n)| matches!(n, Node::Call(..)).then_some(i as u32))
            .expect("forward call");
        assert!(
            !effects.is_droppable(first_call),
            "F05 ({label}): forward call before Funcstat must not be droppable"
        );
    }

    // Safe top-level callback calling a top-level helper defined later remains summarizable.
    let safe_src = "function onTick() helper() end\nfunction helper() return 1 end\n";
    let (ast, root) = parse_source(safe_src).expect("valid lua");
    let res = resolve(&ast, root);
    let effects = EffectAnalyzer::new(&ast, &res, root, false);
    let helper_call = ast
        .nodes
        .iter()
        .enumerate()
        .find_map(|(i, n)| matches!(n, Node::Call(..)).then_some(i as u32))
        .expect("helper call");
    assert!(
        effects.is_droppable(helper_call),
        "F05: helper() called only inside onTick should still be droppable"
    );
}

#[test]
fn r1_f06_fornum_zero_step_and_forin_unconditional_may_throw() {
    for (label, src) in [
        ("fornum_zero_int", "for i = 1, 10, 0 do end\n"),
        ("fornum_zero_float", "for i = 1, 10, 0.0 do end\n"),
        ("fornum_neg_zero", "for i = 1, 10, -0 do end\n"),
        ("fornum_zero_str", "for i = 1, 10, '0' do end\n"),
        ("fornum_zero_hex", "for i = 1, 10, 0x0 do end\n"),
        (
            "fornum_unknown_step",
            "local s = x\nfor i = 1, 10, s do end\n",
        ),
        (
            "forin_pure_local_iter",
            "local function iter() return 1 end\nfor k in iter do end\n",
        ),
        ("forin_total_api_iter", "for k in math.abs, 'x' do end\n"),
    ] {
        let (ast, root) = parse_source(src).expect("valid lua");
        let res = resolve(&ast, root);
        let effects = EffectAnalyzer::new(&ast, &res, root, false);
        let loop_id = ast
            .nodes
            .iter()
            .enumerate()
            .find_map(|(i, n)| matches!(n, Node::Fornum(..) | Node::Forin(..)).then_some(i as u32))
            .expect("loop node");
        let eff = effects.effects_for_statement(loop_id);
        assert!(
            eff.may_throw,
            "F06 ({label}): loop statement must have may_throw == true: {eff:?}"
        );
    }

    // Valid non-zero numeric literal step remains non-throwing when body is pure/empty.
    for src in [
        "for i = 1, 10, 1 do end\n",
        "for i = 1, 10 do end\n",
        "for i = 1, 10, '2' do end\n",
    ] {
        let (ast, root) = parse_source(src).expect("valid lua");
        let res = resolve(&ast, root);
        let effects = EffectAnalyzer::new(&ast, &res, root, false);
        let loop_id = ast
            .nodes
            .iter()
            .enumerate()
            .find_map(|(i, n)| matches!(n, Node::Fornum(..)).then_some(i as u32))
            .expect("fornum");
        let eff = effects.effects_for_statement(loop_id);
        assert!(
            !eff.may_throw,
            "F06: non-zero literal step Fornum with empty body should have may_throw == false: {src}"
        );
    }
}

#[test]
fn r1_f07_static_index_key_ignores_variable_names() {
    let src_bracket_var = r#"
local t = { k = output.setNumber, safe = math.abs }
local k = "safe"
function onDraw()
    t[k](-1)
end
"#;
    let diags = phase_diags(src_bracket_var);
    assert!(
        diags.is_empty(),
        "F07: variable bracket key t[k] must not be confused with field 'k': {diags:?}"
    );

    let src_kvar_table = r#"
local k = "other"
local t = { [k] = output.setNumber }
function onDraw()
    t.k(1, 1)
end
"#;
    let diags2 = phase_diags(src_kvar_table);
    assert!(
        diags2.is_empty(),
        "F07: dynamic table key {{ [k] = ... }} must not bind literal field 'k': {diags2:?}"
    );
}

#[test]
fn r1_f08_mixed_array_tables_tracked_per_index() {
    let src_mixed = r#"
local apis = { input, screen }
function onTick()
    apis[1].getNumber(1)
    apis[2].drawRect(0, 0, 1, 1)
end
function onDraw()
    apis[2].drawRect(0, 0, 1, 1)
    apis[1].getNumber(1)
end
"#;
    let diags = phase_diags(src_mixed);
    assert!(
        diags.iter().any(|d| d.code == codes::SCREEN_OUTSIDE_ONDRAW),
        "F08: apis[2].drawRect in onTick must be flagged: {diags:?}"
    );
    assert!(
        diags.iter().any(|d| d.code == codes::INPUT_OUTSIDE_ONTICK),
        "F08: apis[1].getNumber in onDraw must be flagged: {diags:?}"
    );
    assert_eq!(
        diags.len(),
        2,
        "F08: expected exactly 2 diagnostics: {diags:?}"
    );

    let src_mixed_fn = r#"
local fns = { math.abs, output.setNumber }
function onDraw()
    fns[1](-5)
    fns[2](1, 1)
end
"#;
    let diags2 = phase_diags(src_mixed_fn);
    assert_eq!(
        diags2.iter().map(|d| d.code).collect::<Vec<_>>(),
        vec![codes::OUTPUT_OUTSIDE_ONTICK],
        "F08: only fns[2] should be flagged, not fns[1]: {diags2:?}"
    );
}

#[test]
fn r1_f09_escaping_closures_in_tables_and_returns_are_controlled() {
    for (label, src) in [
        (
            "array_table_closure",
            "local saved\nfunction onTick()\n  saved = { function() output.setNumber(1, 1) end }\nend\n",
        ),
        (
            "dynamic_key_table_closure",
            "local saved, k = nil, 1\nfunction onTick()\n  saved = { [k] = function() output.setNumber(1, 1) end }\nend\n",
        ),
        (
            "nested_table_closure",
            "local saved\nfunction onTick()\n  saved = { nested = { function() output.setNumber(1, 1) end } }\nend\n",
        ),
        (
            "returned_closure",
            "local function mk()\n  return function() output.setNumber(1, 1) end\nend\nfunction onTick()\n  local f = mk()\nend\n",
        ),
    ] {
        let diags = phase_diags(src);
        assert!(
            diags.iter().any(|d| d.code == codes::OUTPUT_OUTSIDE_ONTICK),
            "F09 ({label}): escaping closure must be flagged: {diags:?}"
        );
    }
}

#[test]
fn r1_f10_env_api_and_colon_calls_on_aliased_fields() {
    for (label, src) in [
        (
            "env_dot_output",
            "function onDraw() _ENV.output.setNumber(1, 1) end\n",
        ),
        (
            "env_bracket_output",
            "function onDraw() _ENV['output'].setNumber(1, 1) end\n",
        ),
        (
            "colon_aliased_field",
            "local t = { set = output.setNumber }\nfunction onDraw() t:set(1, 1) end\n",
        ),
    ] {
        let diags = phase_diags(src);
        assert!(
            diags.iter().any(|d| d.code == codes::OUTPUT_OUTSIDE_ONTICK),
            "F10 ({label}): must detect output outside onTick: {diags:?}"
        );
    }

    // Shadowed local _ENV must not false-positive.
    let shadowed = "function onDraw()\n  local _ENV = { output = { setNumber = function() end } }\n  _ENV.output.setNumber(1, 1)\nend\n";
    let diags = phase_diags(shadowed);
    assert!(
        diags.is_empty(),
        "F10: shadowed local _ENV must not false-positive: {diags:?}"
    );
}

#[test]
fn r1_f11_env_unavailable_global_and_paren_debug() {
    for (label, src) in [
        (
            "env_dot_pcall",
            "function onTick() _ENV.pcall(function() end) end\n",
        ),
        (
            "env_bracket_io",
            "function onTick() _ENV['io'].open('x') end\n",
        ),
        ("paren_debug", "function onTick() (debug).getinfo(1) end\n"),
        (
            "env_debug_getinfo",
            "function onTick() _ENV.debug.getinfo(1) end\n",
        ),
    ] {
        let p = LuaProject {
            entry: "main".to_string(),
            modules: BTreeMap::from([("main".to_string(), src.to_string())]),
            ambient: BTreeMap::new(),
        };
        let r = analyze(
            &p,
            &AnalyzeOptions {
                mode: AnalyzeMode::Build,
                environment: EnvironmentProfile::Game,
                ..Default::default()
            },
        );
        assert!(
            r.diagnostics
                .iter()
                .any(|d| d.code == codes::SW_UNAVAILABLE_GLOBAL),
            "F11 ({label}): must flag sw-unavailable-global: {:?}",
            r.diagnostics
        );
    }

    // Valid debug.log via parens or _ENV, and rebound local _ENV, must not be flagged.
    for (label, src) in [
        (
            "paren_debug_log",
            "function onTick() (debug).log('ok') end\n",
        ),
        (
            "env_debug_log",
            "function onTick() _ENV.debug.log('ok') end\n",
        ),
        (
            "rebound_local_env",
            "local _ENV = { pcall = function() end }\n_ENV.pcall(function() end)\n",
        ),
    ] {
        let p = LuaProject {
            entry: "main".to_string(),
            modules: BTreeMap::from([("main".to_string(), src.to_string())]),
            ambient: BTreeMap::new(),
        };
        let r = analyze(
            &p,
            &AnalyzeOptions {
                mode: AnalyzeMode::Build,
                environment: EnvironmentProfile::Game,
                ..Default::default()
            },
        );
        assert!(
            !r.diagnostics
                .iter()
                .any(|d| d.code == codes::SW_UNAVAILABLE_GLOBAL),
            "F11 ({label}): must not false-positive: {:?}",
            r.diagnostics
        );
    }
}

#[test]
fn r1_f12_reassigned_api_binding_and_field_no_false_positive() {
    for (label, src) in [
        (
            "reassigned_local_across_phases",
            r#"
local fn
function onTick()
    fn = output.setNumber
    fn(1, 1)
end
function onDraw()
    fn = screen.drawRect
    fn(0, 0, 1, 1)
end
"#,
        ),
        (
            "reassigned_field_across_phases",
            r#"
local t = {}
function onTick()
    t.fn = output.setNumber
    t.fn(1, 1)
end
function onDraw()
    t.fn = screen.drawRect
    t.fn(0, 0, 1, 1)
end
"#,
        ),
        (
            "reassigned_to_non_api",
            r#"
local fn
function onTick()
    fn = output.setNumber
    fn(1, 1)
end
function onDraw()
    fn = math.abs
    fn(-1)
end
"#,
        ),
    ] {
        let diags = phase_diags(src);
        assert!(
            diags.is_empty(),
            "F12 ({label}): reassigned binding/field across phases must not false-positive: {diags:?}"
        );
    }
}

#[test]
fn r1_f13_multi_return_api_callback_alias_and_reexport_fixpoint() {
    // Multi-return API: second return value is output.setNumber.
    let src_multi = r#"
local function get()
    return nil, output.setNumber
end
local _, setter = get()
function onDraw()
    setter(1, 1)
end
"#;
    let diags = phase_diags(src_multi);
    assert!(
        diags.iter().any(|d| d.code == codes::OUTPUT_OUTSIDE_ONTICK),
        "F13: multi-return API must be detected in onDraw: {diags:?}"
    );

    // Callback alias: `local alias = tick_impl; onTick = alias`.
    let src_alias = r#"
local function tick_impl()
    return input.getNumber(1)
end
local alias = tick_impl
onTick = alias
"#;
    let diags2 = phase_diags(src_alias);
    assert!(
        diags2.is_empty(),
        "F13: `local alias = tick_impl; onTick = alias` must not false-positive: {diags2:?}"
    );

    // Multi-hop linked-module re-export registered in reverse order (requires fixpoint).
    let src_reexport = r#"
local __stormmin_link_modules = {}
__stormmin_link_modules["reexport"] = { function()
    local base = __stormmin_link_modules["base"][2]
    return base
end }
__stormmin_link_modules["base"] = { function()
    local function tick() return input.getNumber(1) end
    return { tick = tick }
end }
local m = __stormmin_link_modules["reexport"][2]
onTick = m.tick
"#;
    let diags3 = phase_diags(src_reexport);
    assert!(
        diags3.is_empty(),
        "F13: fixpoint linked-module re-export into onTick must not false-positive: {diags3:?}"
    );
}

#[test]
fn r1_f14_sync_non_escaping_callback_helper_preserves_phase() {
    let src_safe = r#"
local function withColor(r, g, b, fn)
    screen.setColor(r, g, b)
    fn()
end
function onDraw()
    withColor(255, 0, 0, function()
        screen.drawRect(0, 0, 10, 10)
    end)
end
"#;
    let diags = phase_diags(src_safe);
    assert!(
        diags.is_empty(),
        "F14: synchronous non-escaping helper must preserve onDraw phase: {diags:?}"
    );

    // Escaping helper must still flag.
    let src_escape = r#"
local saved
local function reg(fn)
    saved = fn
end
function onDraw()
    reg(function()
        screen.drawRect(0, 0, 10, 10)
    end)
end
"#;
    let diags2 = phase_diags(src_escape);
    assert!(
        diags2
            .iter()
            .any(|d| d.code == codes::SCREEN_OUTSIDE_ONDRAW),
        "F14: escaping helper must still flag closure: {diags2:?}"
    );
}

#[test]
fn r1_f15_property_scan_escaped_local_helper_counts_dynamic() {
    let src = r#"
local function get_prop(k)
    return property.getNumber(k)
end
local alias = get_prop
function onTick()
    local x = alias(dynamic_key)
end
"#;
    let scan = scan_properties(src);
    assert!(
        scan.dynamic_count >= 1,
        "F15: aliased/escaped local helper must count dynamic_count >= 1: {scan:?}"
    );

    // Non-escaping direct-only helper still resolves static keys with dynamic_count == 0.
    let src_direct = r#"
local function get_prop(k)
    return property.getNumber(k)
end
function onTick()
    local x = get_prop("Speed")
end
"#;
    let scan2 = scan_properties(src_direct);
    assert_eq!(scan2.numbers, vec!["Speed"]);
    assert_eq!(scan2.dynamic_count, 0);
}

#[test]
fn r1_f16_analyze_ambient_phase_written_globals_and_reachability() {
    let mut ambient = BTreeMap::new();
    let mut members = BTreeMap::new();
    members.insert(
        "draw_helper".to_string(),
        AmbientMember::Module {
            source: "AMBIENT_GLOBAL = 1\nreturn function() screen.drawRect(0, 0, 10, 10) end"
                .to_string(),
        },
    );
    members.insert(
        "unused_bad".to_string(),
        AmbientMember::Module {
            source: "return io.open('x')".to_string(),
        },
    );
    ambient.insert("lib".to_string(), AmbientNamespace { members });

    let project = LuaProject {
        entry: "main".to_string(),
        modules: BTreeMap::from([
            (
                "main".to_string(),
                "local d = lib.draw_helper\nfunction onDraw() d() local v = AMBIENT_GLOBAL end\n"
                    .to_string(),
            ),
            (
                "unreachable_mod".to_string(),
                "local b = lib.unused_bad\nreturn b\n".to_string(),
            ),
        ]),
        ambient,
    };

    let result = analyze(
        &project,
        &AnalyzeOptions {
            mode: AnalyzeMode::Build,
            environment: EnvironmentProfile::Game,
            ..Default::default()
        },
    );
    assert!(
        !result
            .diagnostics
            .iter()
            .any(|d| d.code == codes::SCREEN_OUTSIDE_ONDRAW),
        "F16: ambient library helper must not trigger standalone screen-outside-ondraw: {:?}",
        result.diagnostics
    );
    assert!(
        !result
            .diagnostics
            .iter()
            .any(|d| d.code == codes::UNDEFINED_GLOBAL && d.message.contains("AMBIENT_GLOBAL")),
        "F16: global written by used ambient module must be in written_globals: {:?}",
        result.diagnostics
    );
    assert!(
        !result
            .diagnostics
            .iter()
            .any(|d| d.code == codes::SW_UNAVAILABLE_GLOBAL),
        "F16: ambient module referenced only by unreachable module must not be scanned: {:?}",
        result.diagnostics
    );
}

#[test]
fn r1_f17_require_scan_and_ambient_scan_env_edge_cases() {
    // 1. Paren-wrapped key in _ENV[("require")]("missing_mod")
    let p1 = LuaProject {
        entry: "main".to_string(),
        modules: BTreeMap::from([(
            "main".to_string(),
            "local m = _ENV[('require')]('missing_mod')\n".to_string(),
        )]),
        ambient: BTreeMap::new(),
    };
    let s1 = analyze_structure(&p1);
    assert!(
        s1.has_blocking_error(&p1),
        "F17: _ENV[('require')] must be flagged: {:?}",
        s1.diagnostics
    );

    // 2. Shadowed _ENV local/param must not trigger require violation
    for (label, src) in [
        (
            "shadowed_local_env",
            "local _ENV = {}\nlocal m = _ENV.require('x')\n",
        ),
        (
            "shadowed_param_env",
            "local function f(_ENV) return _ENV.require('x') end\n",
        ),
        (
            "paren_nil_probe",
            "if (require) == nil or (_ENV.require) == nil then end\n",
        ),
        (
            "paren_env_table",
            "local _ENV = ({ require = require })\nlocal x = 1\n",
        ),
    ] {
        let p = LuaProject {
            entry: "main".to_string(),
            modules: BTreeMap::from([("main".to_string(), src.to_string())]),
            ambient: BTreeMap::new(),
        };
        let s = analyze_structure(&p);
        assert!(
            !s.has_blocking_error(&p),
            "F17 ({label}): must not false-positive: {:?}",
            s.diagnostics
        );
    }

    // 3. ambient_scan: _ENV.<ambient_root> is detected, shadowed _ENV is ignored
    let mut ambient = BTreeMap::new();
    let mut members = BTreeMap::new();
    members.insert(
        "foo".to_string(),
        AmbientMember::Module {
            source: "return 1".to_string(),
        },
    );
    ambient.insert("sim".to_string(), AmbientNamespace { members });

    let p_env_amb = LuaProject {
        entry: "main".to_string(),
        modules: BTreeMap::from([(
            "main".to_string(),
            "local s = _ENV.sim\n_ENV['sim'] = {}\n".to_string(),
        )]),
        ambient: ambient.clone(),
    };
    let s_amb = analyze_structure(&p_env_amb);
    assert!(
        s_amb
            .diagnostics
            .iter()
            .any(|d| d.code == codes::AMBIENT_ROOT_ESCAPES),
        "F17: _ENV.sim must trigger ambient-root-escapes: {:?}",
        s_amb.diagnostics
    );
    assert!(
        s_amb
            .diagnostics
            .iter()
            .any(|d| d.code == codes::AMBIENT_ASSIGNED),
        "F17: _ENV['sim'] = {{}} must trigger ambient-assigned: {:?}",
        s_amb.diagnostics
    );

    let p_shadow_amb = LuaProject {
        entry: "main".to_string(),
        modules: BTreeMap::from([(
            "main".to_string(),
            "local _ENV = {}\nlocal s = _ENV.sim\n".to_string(),
        )]),
        ambient,
    };
    let s_shadow = analyze_structure(&p_shadow_amb);
    assert!(
        s_shadow.diagnostics.is_empty(),
        "F17: shadowed _ENV.sim must not trigger ambient diagnostics: {:?}",
        s_shadow.diagnostics
    );
}

// =========================================================================
// Round-2 Regression Tests (R2-1 .. R2-5)
// =========================================================================

#[test]
fn r2_1_collect_dominated_funcstats_respects_early_return_and_break() {
    let find_first_call = |ast: &storm_lua_syntax::ast::Ast,
                           root: storm_lua_syntax::ast::NodeId| {
        let mut found = None;
        storm_lua_syntax::ast_utils::walk(ast, root, &mut |id| {
            if found.is_none() && matches!(ast.node(id), storm_lua_syntax::ast::Node::Call(..)) {
                found = Some(id);
            }
        });
        found.expect("expected Call node")
    };

    // Early return before global Funcstat: `f()` in `onTick` must NOT be droppable.
    let src_early_ret = "function onTick()
    local _ = f()
end
if cond then return end
function f() return 1 end
";
    let (ast, root) = storm_lua_syntax::parser::parse_source(src_early_ret).expect("parse");
    let res = storm_lua_analysis::resolver::resolve(&ast, root);
    let ea = storm_lua_analysis::effects::EffectAnalyzer::new(&ast, &res, root, false);
    assert!(
        !ea.is_droppable(find_first_call(&ast, root)),
        "R2-1: early return before global Funcstat must prevent droppable summary"
    );

    // Early return before local Funcstat inside enclosing function.
    let src_local_ret = "local function outer(c)
    local f
    local function g() return f() end
    if c then return g end
    function f() return 1 end
    return g
end
";
    let (ast2, root2) = storm_lua_syntax::parser::parse_source(src_local_ret).expect("parse");
    let res2 = storm_lua_analysis::resolver::resolve(&ast2, root2);
    let ea2 = storm_lua_analysis::effects::EffectAnalyzer::new(&ast2, &res2, root2, false);
    assert!(
        !ea2.is_droppable(find_first_call(&ast2, root2)),
        "R2-1: early return before local Funcstat must prevent droppable summary"
    );

    // `break` inside a nested loop before a Funcstat in the outer block does NOT exit the outer block.
    let src_nested_break = "for i = 1, 2 do
    if i == 1 then break end
end
function f() return 1 end
local _ = f()
";
    let (ast3, root3) = storm_lua_syntax::parser::parse_source(src_nested_break).expect("parse");
    let res3 = storm_lua_analysis::resolver::resolve(&ast3, root3);
    let ea3 = storm_lua_analysis::effects::EffectAnalyzer::new(&ast3, &res3, root3, false);
    assert!(
        ea3.is_droppable(find_first_call(&ast3, root3)),
        "R2-1: break inside nested loop must not falsely disqualify dominated Funcstat"
    );
}

#[test]
fn r2_2_fornum_rejects_ulp_stagnation_and_hex_subnormal_underflow() {
    let find_last_call = |ast: &storm_lua_syntax::ast::Ast, root: storm_lua_syntax::ast::NodeId| {
        let mut found = None;
        storm_lua_syntax::ast_utils::walk(ast, root, &mut |id| {
            if matches!(ast.node(id), storm_lua_syntax::ast::Node::Call(..)) {
                found = Some(id);
            }
        });
        found.expect("expected Call node")
    };

    for (label, code) in [
        (
            "ulp stagnation 1e20",
            "local function hang() for i = 1e20, 1e20, 1 do end end
local _ = hang()
",
        ),
        (
            "overflow inf 1e999",
            "local function hang() for i = 1e999, 1e999, 1 do end end
local _ = hang()
",
        ),
        (
            "hex subnormal underflow to 0.0",
            "local function hang() for i = 1, 10, 0x0.0000000000000000000001p-1000 do end end
local _ = hang()
",
        ),
        (
            "hex zero 0x0p0",
            "local function hang() for i = 1, 10, 0x0p0 do end end
local _ = hang()
",
        ),
    ] {
        let (ast, root) = storm_lua_syntax::parser::parse_source(code).expect("parse");
        let res = storm_lua_analysis::resolver::resolve(&ast, root);
        let ea = storm_lua_analysis::effects::EffectAnalyzer::new(&ast, &res, root, false);
        assert!(
            !ea.is_droppable(find_last_call(&ast, root)),
            "R2-2 ({label}): non-terminating Fornum must NOT be droppable"
        );
    }

    // Normal bounded numeric for loop remains droppable.
    let ok_src = "local function ok() for i = 1, 10, 1 do end return 1 end
local _ = ok()
";
    let (ast_ok, root_ok) = storm_lua_syntax::parser::parse_source(ok_src).expect("parse");
    let res_ok = storm_lua_analysis::resolver::resolve(&ast_ok, root_ok);
    let ea_ok = storm_lua_analysis::effects::EffectAnalyzer::new(&ast_ok, &res_ok, root_ok, false);
    assert!(
        ea_ok.is_droppable(find_last_call(&ast_ok, root_ok)),
        "R2-2: bounded integer Fornum should remain droppable"
    );
}

#[test]
fn r2_3_method_implicit_self_offset_in_sync_callback_param() {
    // Escaping parameter `a` (index 0 in AST params, arg_idx 1 in dot call `M.tricky(M, cb)`).
    let bypass_src = "local M = {}
local saved
function M:tricky(a, b)
    saved = a
end
function onTick()
    M.tricky(M, function() output.setNumber(1, 1) end)
end
function onDraw()
    saved()
end
";
    let diags = phase_diags(bypass_src);
    assert!(
        diags.iter().any(|d| d.code == codes::OUTPUT_OUTSIDE_ONTICK),
        "R2-3: escaping closure passed to M.tricky(M, cb) must be flagged: {:?}",
        diags
    );

    // Legitimate non-escaping sync callback at arg_idx 2 -> AST param index 1 (`cb`).
    let ok_src = "local M = {}
function M:withColor(color, cb)
    screen.setColor(color, 0, 0)
    cb()
end
function onDraw()
    M.withColor(M, 255, function() screen.drawRect(0, 0, 10, 10) end)
end
";
    let ok_diags = phase_diags(ok_src);
    assert!(
        ok_diags.is_empty(),
        "R2-3: non-escaping sync callback via M.withColor(M, 255, cb) must not false-positive: {:?}",
        ok_diags
    );
}

#[test]
fn r2_4_transitive_conflict_invalidation_and_table_literal_field_overwrite() {
    // Transitive conflict: `fn` is conflicted -> `local g = fn` must also be invalidated.
    let trans_src = "local fn
function onTick()
    fn = output.setNumber
end
function onDraw()
    fn = math.abs
    local g = fn
    g(-1)
end
";
    let d1 = phase_diags(trans_src);
    assert!(
        d1.is_empty(),
        "R2-4: transitive alias of conflicted binding must not false-positive: {:?}",
        d1
    );

    // Table-literal field overwrite: `t = { set = output.setNumber }` then `t = { set = math.abs }`.
    let overwrite_src = "local t = { set = output.setNumber }
function onDraw()
    t = { set = math.abs }
    t.set(-1)
end
";
    let d2 = phase_diags(overwrite_src);
    assert!(
        d2.is_empty(),
        "R2-4: overwritten table-literal field must not false-positive: {:?}",
        d2
    );

    // Empty table init followed by field write must still be detected!
    let still_caught_src = "local t = {}
t.set = output.setNumber
function onDraw()
    t.set(1, 1)
end
";
    let d3 = phase_diags(still_caught_src);
    assert!(
        d3.iter().any(|d| d.code == codes::OUTPUT_OUTSIDE_ONTICK),
        "R2-4: `t = {{}}; t.set = output.setNumber` must still be caught: {:?}",
        d3
    );
}

#[test]
fn r2_5_parenthesized_trailing_call_truncates_multi_return() {
    let src = "local function get_api()
    return nil, output.setNumber
end
function onDraw()
    local _, f = (get_api())
    if f then f(1, 1) end
end
";
    let diags = phase_diags(src);
    assert!(
        diags.is_empty(),
        "R2-5: parenthesized `(get_api())` truncates to 1 return value; slot 2 is nil: {:?}",
        diags
    );
}

#[test]
fn r3_1_fornum_integer_wraparound_not_droppable() {
    let find_last_call = |ast: &storm_lua_syntax::ast::Ast, _root: u32| -> u32 {
        ast.nodes
            .iter()
            .enumerate()
            .rev()
            .find_map(|(i, n)| {
                matches!(n, storm_lua_syntax::ast::Node::Call(..)).then_some(i as u32)
            })
            .expect("call node")
    };

    for (label, code) in [
        (
            "positive i64 wraparound with step 4096",
            "local function hang() for i = 9223372036854775000, 9223372036854775807, 4096 do end end
local _ = hang()
",
        ),
        (
            "negative i64 wraparound with step -4096",
            "local function hang() for i = -9223372036854775000, -9223372036854775808, -4096 do end end
local _ = hang()
",
        ),
        (
            "clamped float limit 1e30 with integer start and step",
            "local function hang() for i = 1, 1e30, 4096 do end end
local _ = hang()
",
        ),
    ] {
        let (ast, root) = storm_lua_syntax::parser::parse_source(code).expect("parse");
        let res = storm_lua_analysis::resolver::resolve(&ast, root);
        let ea = storm_lua_analysis::effects::EffectAnalyzer::new(&ast, &res, root, false);
        assert!(
            !ea.is_droppable(find_last_call(&ast, root)),
            "R3-1 ({label}): wrapping Fornum must NOT be droppable"
        );
    }

    let ok_src = "local function ok() for i = 1, 100, 2 do end return 1 end
local _ = ok()
";
    let (ast_ok, root_ok) = storm_lua_syntax::parser::parse_source(ok_src).expect("parse");
    let res_ok = storm_lua_analysis::resolver::resolve(&ast_ok, root_ok);
    let ea_ok = storm_lua_analysis::effects::EffectAnalyzer::new(&ast_ok, &res_ok, root_ok, false);
    assert!(
        ea_ok.is_droppable(find_last_call(&ast_ok, root_ok)),
        "R3-1: normal bounded Fornum should remain droppable"
    );
}

#[test]
fn r3_2_non_literal_helper_reassignment_invalidates_phase_binding() {
    let repro = "local saved
local function defer(cb) saved = cb end
local function run(cb) cb() end
run = defer
function onDraw() run(function() screen.drawRect(0, 0, 1, 1) end) end
function onTick() if saved then saved() end end
";
    let d1 = phase_diags(repro);
    assert!(
        !d1.is_empty(),
        "R3-2: reassigned helper `run = defer` must NOT preserve onDraw phase for callback: {:?}",
        d1
    );

    // Subsequent Node::Function reassignment must not resurrect invalidated binding.
    let resurrect = "local saved
local function defer(cb) saved = cb end
local function run(cb) cb() end
run = defer
run = function(cb) cb() end
function onDraw() run(function() screen.drawRect(0, 0, 1, 1) end) end
function onTick() if saved then saved() end end
";
    let d2 = phase_diags(resurrect);
    assert!(
        !d2.is_empty(),
        "R3-2: subsequent function literal must not resurrect invalidated binding: {:?}",
        d2
    );

    // Table field reassignment `M.run = defer` must also invalidate.
    let field_repro = "local saved
local function defer(cb) saved = cb end
local M = {}
function M.run(cb) cb() end
M.run = defer
function onDraw() M.run(function() screen.drawRect(0, 0, 1, 1) end) end
function onTick() if saved then saved() end end
";
    let d3 = phase_diags(field_repro);
    assert!(
        !d3.is_empty(),
        "R3-2: reassigned table helper `M.run = defer` must NOT preserve onDraw phase: {:?}",
        d3
    );

    // Unreassigned sync helper remains clean.
    let clean = "local function run(cb) cb() end
function onDraw() run(function() screen.drawRect(0, 0, 1, 1) end) end
";
    let d4 = phase_diags(clean);
    assert!(
        d4.is_empty(),
        "R3-2: unreassigned sync helper should remain clean: {:?}",
        d4
    );
}

#[test]
fn r3_3_conflict_invalidation_propagates_through_fn_returns() {
    let repro = "local fn
local function get() return fn end
local g
function onTick() fn = output.setNumber end
function onDraw() fn = math.abs; g = get(); g(-1) end
";
    let d1 = phase_diags(repro);
    assert!(
        d1.is_empty(),
        "R3-3: conflicted `fn` returned via `get()` must invalidate `g = get()`: {:?}",
        d1
    );

    // Unconflicted `get()` returning `output.setNumber` must still be caught in `onDraw`.
    let caught = "local fn = output.setNumber
local function get() return fn end
local g
function onDraw() g = get(); g(1, 0) end
";
    let d2 = phase_diags(caught);
    assert!(
        !d2.is_empty(),
        "R3-3: unconflicted `get()` returning output.setNumber must still be flagged: {:?}",
        d2
    );
}

#[test]
fn r3_4_table_reassignment_omitting_key_or_call_rhs_invalidates_fields() {
    for (label, code) in [
        (
            "call RHS `t = other_tbl()`",
            "local function other_tbl() return { set = math.abs } end
local t
function onTick() t = { set = output.setNumber } end
function onDraw() t = other_tbl(); t.set(-1) end
",
        ),
        (
            "table literal omitting key `t = { other = 1 }`",
            "local t
function onTick() t = { set = output.setNumber } end
function onDraw() t = { other = 1 }; t.set(-1) end
",
        ),
        (
            "empty table reassignment `t = {}`",
            "local t
function onTick() t = { set = output.setNumber } end
function onDraw() t = {}; t.set(-1) end
",
        ),
    ] {
        let d = phase_diags(code);
        assert!(
            d.is_empty(),
            "R3-4 ({label}): reassigned table must invalidate `t.set`: {:?}",
            d
        );
    }

    // Single-initialization `local t = {}; t.set = output.setNumber` must still be caught.
    let single_init = "local t = {}
t.set = output.setNumber
function onDraw() t.set(1, 0) end
";
    let d_ok = phase_diags(single_init);
    assert!(
        !d_ok.is_empty(),
        "R3-4: single-init `local t = {{}}; t.set = output.setNumber` must still be flagged: {:?}",
        d_ok
    );
}

#[test]
fn r4_1_reassigned_getter_invalidates_fn_returns() {
    let repro = "local function get_safe() return math.abs end
local function get() return output.setNumber end
function onDraw()
  get = get_safe
  get()(-1)
end
";
    let d1 = phase_diags(repro);
    assert!(
        d1.is_empty(),
        "R4-1: reassigned getter `get = get_safe` must invalidate `fn_returns`: {:?}",
        d1
    );

    let field_repro = "local function get_safe() return math.abs end
local M = {}
function M.get() return output.setNumber end
function onDraw()
  M.get = get_safe
  M.get()(-1)
end
";
    let d2 = phase_diags(field_repro);
    assert!(
        d2.is_empty(),
        "R4-1: reassigned table getter `M.get = get_safe` must invalidate `fn_returns`: {:?}",
        d2
    );

    let table_overwrite =
        "local function other() return { get = function() return math.abs end } end
local M = {}
function M.get() return output.setNumber end
function onDraw()
  M = other()
  M.get()(-1)
end
";
    let d3 = phase_diags(table_overwrite);
    assert!(
        d3.is_empty(),
        "R4-1: overwritten table `M = other()` must invalidate `M.get` `fn_returns`: {:?}",
        d3
    );

    // Unreassigned getter must still be caught.
    let caught = "local function get() return output.setNumber end
function onDraw()
  get()(1, 0)
end
";
    let d4 = phase_diags(caught);
    assert!(
        !d4.is_empty(),
        "R4-1: unreassigned getter returning `output.setNumber` must still be flagged: {:?}",
        d4
    );
}

#[test]
fn sle05_fornum_interior_half_ulp_tie_not_droppable() {
    let find_last_call = |ast: &storm_lua_syntax::ast::Ast| -> u32 {
        ast.nodes
            .iter()
            .enumerate()
            .rev()
            .find_map(|(i, n)| {
                matches!(n, storm_lua_syntax::ast::Node::Call(..)).then_some(i as u32)
            })
            .expect("call node")
    };

    // Passes endpoint checks (9007199254740991.0 + 1.0 != start and 9007199254740994.0 + 1.0 != limit
    // in float? Actually 9007199254740992.0 + 1.0 == 9007199254740992.0 stalls in the interior!).
    let stall_src =
        "local function hang() for i = 9007199254740991.0, 9007199254740994.0, 1.0 do end end
local _ = hang()
";
    let (ast, root) = storm_lua_syntax::parser::parse_source(stall_src).expect("parse");
    let res = storm_lua_analysis::resolver::resolve(&ast, root);
    let ea = storm_lua_analysis::effects::EffectAnalyzer::new(&ast, &res, root, false);
    assert!(
        !ea.is_droppable(find_last_call(&ast)),
        "SLE-05: interior half-ULP tie Fornum must NOT be droppable"
    );

    // Normal bounded float loop remains droppable.
    let ok_src = "local function ok() for i = 0.0, 10.0, 0.5 do end return 1 end
local _ = ok()
";
    let (ast_ok, root_ok) = storm_lua_syntax::parser::parse_source(ok_src).expect("parse");
    let res_ok = storm_lua_analysis::resolver::resolve(&ast_ok, root_ok);
    let ea_ok = storm_lua_analysis::effects::EffectAnalyzer::new(&ast_ok, &res_ok, root_ok, false);
    assert!(
        ea_ok.is_droppable(find_last_call(&ast_ok)),
        "SLE-05: normal bounded float Fornum should remain droppable"
    );
}

#[test]
fn sle10_bracket_notation_cross_phase_function_call() {
    let repro = r#"local m = { send = function() output.setNumber(1, 1) end }
function onTick() m.send() end
function onDraw() m["send"]() end
"#;
    let d1 = phase_diags(repro);
    assert!(
        d1.iter().any(|d| d.code == codes::OUTPUT_OUTSIDE_ONTICK),
        "SLE-10: `m[\"send\"]()` in onDraw must flag output.setNumber: {:?}",
        d1
    );

    // Paren-wrapped string literal key `m[("send")]()` must also be caught.
    let paren_repro = r#"local m = { send = function() output.setNumber(1, 1) end }
function onDraw() m[("send")]() end
"#;
    let d2 = phase_diags(paren_repro);
    assert!(
        d2.iter().any(|d| d.code == codes::OUTPUT_OUTSIDE_ONTICK),
        "SLE-10: `m[(\"send\")]()` in onDraw must flag output.setNumber: {:?}",
        d2
    );

    // Bracket call in the valid phase (onTick) must stay clean.
    let ok_src = r#"local m = { send = function() output.setNumber(1, 1) end }
function onTick() m["send"]() end
"#;
    let d3 = phase_diags(ok_src);
    assert!(
        d3.is_empty(),
        "SLE-10: `m[\"send\"]()` in onTick should remain clean: {:?}",
        d3
    );
}

#[test]
fn sle11_custom_env_require_not_treated_as_global_require() {
    use storm_lua_analysis::require_scan::{find_require_calls, scan_requires};
    use storm_lua_syntax::parser::parse_source_with_positions;

    for (label, code) in [
        (
            "top-level local _ENV with custom require",
            r#"local _ENV = { require = function() return 7 end }
local v = require("m")
return v
"#,
        ),
        (
            "function(_ENV) parameter shadowing",
            r#"local function f(_ENV)
  return require("m")
end
"#,
        ),
        (
            "for _ENV numeric loop",
            r#"for _ENV = 1, 1 do
  local v = require("m")
end
"#,
        ),
        (
            "repeat local _ENV until require",
            r#"repeat
  local _ENV = { require = function() return true end }
until require("m")
"#,
        ),
    ] {
        let (ast, root, pos) = parse_source_with_positions(code).expect("parse");
        let (sites, diags) = scan_requires(&ast, root, &pos, "main");
        assert!(
            sites.is_empty() && diags.is_empty(),
            "SLE-11 ({label}): custom `_ENV.require` must NOT be recorded or flagged: sites={sites:?} diags={diags:?}"
        );
        let ambient_hits = find_require_calls(&ast, root);
        assert!(
            ambient_hits.is_empty(),
            "SLE-11 ({label}): find_require_calls must ignore custom `_ENV.require`: {ambient_hits:?}"
        );
    }

    // Identity copy `local _ENV = _ENV` still preserves global require.
    let id_copy = r#"local _ENV = _ENV
local m = require("helper")
"#;
    let (ast, root, pos) = parse_source_with_positions(id_copy).expect("parse");
    let (sites, diags) = scan_requires(&ast, root, &pos, "main");
    assert!(
        sites.len() == 1 && sites[0].key == "helper" && diags.is_empty(),
        "SLE-11: `local _ENV = _ENV` must preserve global require: sites={sites:?} diags={diags:?}"
    );
}

#[test]
fn sle14_sync_callback_through_colon_calls_preserves_phase() {
    // 1. Colon call on `function M:run(cb)` (implicit self).
    let colon_method = "local M = {}
function M:run(cb) cb() end
function onTick() M:run(function() output.setNumber(1, 1) end) end
";
    let d1 = phase_diags(colon_method);
    assert!(
        d1.is_empty(),
        "SLE-14: colon call `M:run(cb)` on `function M:run(cb)` must preserve onTick phase: {:?}",
        d1
    );

    // 2. Colon call on `M.run = function(self, cb)` (explicit self at param 0, cb at param 1).
    let colon_explicit_self = "local M = {}
M.run = function(self, cb) cb() end
function onTick() M:run(function() output.setNumber(1, 1) end) end
";
    let d2 = phase_diags(colon_explicit_self);
    assert!(
        d2.is_empty(),
        "SLE-14: colon call `M:run(cb)` on `M.run = function(self, cb)` must preserve onTick phase: {:?}",
        d2
    );

    // 3. Colon call on escaping method `function M:defer(cb)` must still flag!
    let colon_escaping = "local M = {}
local saved
function M:defer(cb) saved = cb end
function onTick() M:defer(function() output.setNumber(1, 1) end) end
";
    let d3 = phase_diags(colon_escaping);
    assert!(
        d3.iter().any(|d| d.code == codes::OUTPUT_OUTSIDE_ONTICK),
        "SLE-14: colon call to escaping method `M:defer(cb)` must STILL flag: {:?}",
        d3
    );

    // 4. Colon call on `M.bad = function(cb, extra) cb() end` where `extra` escapes:
    // `M:bad(fn)` passes `fn` to `extra` (param 1), NOT `cb` (param 0), so it MUST flag!
    let colon_self_shift_escape = "local M = {}
local saved
M.bad = function(self, cb) saved = cb end
function onTick() M:bad(function() output.setNumber(1, 1) end) end
";
    let d4 = phase_diags(colon_self_shift_escape);
    assert!(
        d4.iter().any(|d| d.code == codes::OUTPUT_OUTSIDE_ONTICK),
        "SLE-14: colon call to `function(self, cb)` where `cb` escapes must STILL flag: {:?}",
        d4
    );
}

#[test]
fn sle15_repeat_until_env_scope_in_environment_checks() {
    // `server` is unavailable in Component profile, but inside `repeat local _ENV = { server = true } until server`
    // the `until` condition sees the rebound `_ENV`.
    let ok_src = "repeat local _ENV = { server = true } until server\n";
    let (ast, root, pos) = parse_source_with_positions(ok_src).expect("parse");
    let diags = environment_checks::diagnostics(
        &ast,
        root,
        Some(&pos),
        EnvironmentProfile::Game,
        &[],
        &HashSet::new(),
        Severity::Error,
        None,
    );
    assert!(
        diags.is_empty(),
        "SLE-15: `until server` after `local _ENV = ...` in repeat body must NOT be flagged: {:?}",
        diags
    );

    // After `repeat ... until ...` finishes, the outer `_ENV` is active again so `server` IS flagged.
    let after_src = "repeat local _ENV = { server = true } until server\nlocal x = server\n";
    let (ast2, root2, pos2) = parse_source_with_positions(after_src).expect("parse");
    let diags2 = environment_checks::diagnostics(
        &ast2,
        root2,
        Some(&pos2),
        EnvironmentProfile::Game,
        &[],
        &HashSet::new(),
        Severity::Error,
        None,
    );
    assert!(
        !diags2.is_empty(),
        "SLE-15: `server` after `repeat ... until` must still be flagged: {:?}",
        diags2
    );
}

#[test]
fn fin_a_require_scan_env_assign_index_and_funcstat() {
    use storm_lua_analysis::require_scan::{find_require_calls, scan_requires};

    // 1. `_ENV = { require = require, x = 2 }; local m = require("m")` preserves global require.
    let assign_preserve = r#"_ENV = { require = require, x = 2 }
local m = require("m")
"#;
    let (ast, root, pos) = parse_source_with_positions(assign_preserve).expect("parse");
    let (sites, diags) = scan_requires(&ast, root, &pos, "main");
    assert!(
        sites.len() == 1 && sites[0].key == "m" && diags.is_empty(),
        "FIN-A-1: `_ENV = {{ require = require, x = 2 }}` must preserve global require: sites={sites:?} diags={diags:?}"
    );

    // 2. `_ENV.require("foo")` after `_ENV = { require = fn }` or `local _ENV = _ENV; _ENV = {}`
    // must NOT be treated as global require (both scan_requires and find_require_calls).
    for (label, code) in [
        (
            "assign custom _ENV then _ENV.require",
            r#"_ENV = { require = function() return 1 end }
local x = _ENV.require("foo")
"#,
        ),
        (
            "local _ENV = _ENV then reassign _ENV = {} then _ENV.require",
            r#"local _ENV = _ENV
_ENV = {}
local x = _ENV.require("foo")
"#,
        ),
        (
            "funcstat targeting _ENV",
            r#"function _ENV() end
local x = require("foo")
local y = _ENV.require("foo")
"#,
        ),
    ] {
        let (ast, root, pos) = parse_source_with_positions(code).expect("parse");
        let (sites, diags) = scan_requires(&ast, root, &pos, "main");
        assert!(
            sites.is_empty() && diags.is_empty(),
            "FIN-A ({label}): must not record or flag require: sites={sites:?} diags={diags:?}"
        );
        let ambient_hits = find_require_calls(&ast, root);
        assert!(
            ambient_hits.is_empty(),
            "FIN-A ({label}): find_require_calls must ignore rebound _ENV: {ambient_hits:?}"
        );
    }
}
