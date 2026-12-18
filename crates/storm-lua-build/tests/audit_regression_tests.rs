//! Audit regression tests for v0.5.1 fixes.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;
use storm_lua_analysis::diagnostic::codes;
use storm_lua_analysis::project::{AmbientMember, AmbientNamespace, LuaProject};
use storm_lua_build::addon::{build_addon, AddonBuildOptions};
use storm_lua_build::component::{build_component, ComponentBuildOptions};
use storm_lua_build::lifeboat::{link_lifeboat, strip_development};
use storm_lua_build::link::link_project;
use storm_lua_build::public_api::{
    compile, compile_lifeboat, compile_project, ApiCompileOptions, ApiNumericTolerance,
    ApiProjectCompileOptions,
};
use storm_lua_build::source_map::generate_source_map;
use storm_lua_syntax::parse_source;

fn project_with(entry: &str, modules: &[(&str, &str)]) -> LuaProject {
    LuaProject {
        entry: entry.to_string(),
        modules: modules
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect(),
        ambient: BTreeMap::new(),
    }
}

#[test]
fn c01_single_file_compile_enforces_phase_restrictions() {
    let opts = ApiCompileOptions::default();

    for (src, expected_code) in [
        ("local x = input.getNumber(1)", codes::INPUT_OUTSIDE_ONTICK),
        ("output.setNumber(1, 2)", codes::OUTPUT_OUTSIDE_ONTICK),
        (
            "function onTick() screen.drawRect(0, 0, 10, 10) end",
            codes::SCREEN_OUTSIDE_ONDRAW,
        ),
    ] {
        let res = compile(src, &opts);
        assert!(
            !res.ok,
            "single-file compile should reject `{src}`, got ok=true"
        );
        assert!(
            res.diagnostics.iter().any(|d| d.code == expected_code),
            "expected `{expected_code}` for `{src}`, got {:?}",
            res.diagnostics
        );
    }

    let ok_res = compile(
        "function onTick() output.setNumber(1, input.getNumber(1)) end\nfunction onDraw() screen.drawRect(0, 0, 10, 10) end",
        &opts,
    );
    assert!(
        ok_res.ok,
        "valid script should compile: {:?}",
        ok_res.diagnostics
    );
}

#[test]
fn c04_multi_module_project_phase_check_on_linked_ast() {
    let proj_ok = project_with(
        "main",
        &[
            (
                "lib",
                "return function() output.setNumber(1, input.getNumber(1)) end",
            ),
            (
                "main",
                "local f = require('lib')\nfunction onTick() f() end",
            ),
        ],
    );
    for minify in [false, true] {
        let res = compile_project(
            &proj_ok,
            &ApiProjectCompileOptions {
                minify: Some(minify),
                ..Default::default()
            },
        );
        assert!(
            res.ok,
            "cross-module onTick helper should succeed (minify={minify}): {:?}",
            res.diagnostics
        );
    }

    let proj_bad = project_with(
        "main",
        &[
            (
                "lib",
                "return function() output.setNumber(1, input.getNumber(1)) end",
            ),
            (
                "main",
                "local f = require('lib')\nfunction onDraw() f() end",
            ),
        ],
    );
    for minify in [false, true] {
        let res = compile_project(
            &proj_bad,
            &ApiProjectCompileOptions {
                minify: Some(minify),
                ..Default::default()
            },
        );
        assert!(
            !res.ok,
            "cross-module helper called from onDraw must fail (minify={minify})"
        );
    }
}

#[test]
fn c15_project_compile_checks_used_ambient_modules() {
    let mut ambient = BTreeMap::new();
    ambient.insert(
        "sim".to_string(),
        AmbientNamespace {
            members: BTreeMap::from([(
                "bad".to_string(),
                AmbientMember::Module {
                    source: "return os.clock()".to_string(),
                },
            )]),
        },
    );
    let project = LuaProject {
        entry: "main".to_string(),
        modules: BTreeMap::from([("main".to_string(), "local v = sim.bad".to_string())]),
        ambient,
    };
    let res = compile_project(&project, &ApiProjectCompileOptions::default());
    assert!(
        !res.ok,
        "used ambient with os.clock() must fail compile_project"
    );
    assert!(
        res.diagnostics
            .iter()
            .any(|d| d.code == codes::SW_UNAVAILABLE_GLOBAL),
        "expected sw-unavailable-global, got {:?}",
        res.diagnostics
    );
}

#[test]
fn b01_b02_utf8_bom_links_cleanly_in_all_linkers() {
    let proj = project_with(
        "main",
        &[
            ("dep", "\u{feff}return 42\n"),
            (
                "main",
                "\u{feff}local d = require('dep')\nlocal x = d + 1\n",
            ),
        ],
    );
    let linked = link_project(&proj);
    let code = linked.linked_source.expect("link_project with BOM");
    assert!(
        parse_source(&code).is_ok(),
        "linked BOM source must parse cleanly:\n{code}"
    );

    let lb = link_lifeboat(&proj);
    let lb_code = lb.linked_source.expect("link_lifeboat with BOM");
    assert!(
        parse_source(&lb_code).is_ok(),
        "lifeboat BOM source must parse cleanly:\n{lb_code}"
    );

    let addon = build_addon(&proj, &AddonBuildOptions::default());
    assert!(addon.ok, "addon BOM build failed: {:?}", addon.diagnostics);

    let comp = build_component(&proj, &ComponentBuildOptions::default());
    assert!(
        comp.ok,
        "component BOM build failed: {:?}",
        comp.diagnostics
    );
}

#[test]
fn b03_lifeboat_promotes_phase_diagnostics_to_errors() {
    for (src, code) in [
        ("local x = input.getNumber(1)", codes::INPUT_OUTSIDE_ONTICK),
        ("output.setNumber(1, 1)", codes::OUTPUT_OUTSIDE_ONTICK),
        (
            "function onTick() screen.drawRect(0, 0, 1, 1) end",
            codes::SCREEN_OUTSIDE_ONDRAW,
        ),
    ] {
        let proj = project_with("main", &[("main", src)]);
        let res = compile_lifeboat(&proj, &ApiProjectCompileOptions::default());
        assert!(!res.ok, "compile_lifeboat must fail on `{src}`");
        assert!(
            res.diagnostics.iter().any(|d| d.code == code),
            "expected `{code}` in lifeboat diagnostics, got {:?}",
            res.diagnostics
        );
    }
}

#[test]
fn b04_lifeboat_canonical_loaded_key() {
    let proj = project_with(
        "main",
        &[
            ("foo.init", "COUNT = (COUNT or 0) + 1"),
            ("main", "require('foo')\nrequire('foo.init')"),
        ],
    );
    let link = link_lifeboat(&proj);
    let code = link.linked_source.expect("lifeboat link");
    assert!(
        code.contains("local key=") && code.contains("[key]"),
        "expected canonical key lookup in __lbloaded:\n{code}"
    );
    assert!(parse_source(&code).is_ok());
}

#[test]
fn b05_lifeboat_loaders_preserve_varargs() {
    let proj = project_with(
        "main",
        &[
            ("dep", "local a = ..."),
            ("main", "local b = ...\nrequire('dep')"),
        ],
    );
    let link = link_lifeboat(&proj);
    let code = link.linked_source.expect("lifeboat vararg link");
    assert!(
        parse_source(&code).is_ok(),
        "lifeboat varargs must parse cleanly:\n{code}"
    );
    let addon = build_addon(&proj, &AddonBuildOptions::default());
    assert!(
        addon.ok,
        "addon vararg build failed: {:?}",
        addon.diagnostics
    );
    let comp = build_component(&proj, &ComponentBuildOptions::default());
    assert!(
        comp.ok,
        "component vararg build failed: {:?}",
        comp.diagnostics
    );
}

#[test]
fn b06_exact_section_frontier_pattern_counts_adjacent_and_bof_eof() {
    // x+x has 2 occurrences of `x`, and BOF/EOF occurrence of `y` has 1
    let src = "y\n---@section EXACT x 2\nlocal kept_x = 1\n---@endsection\n---@section EXACT y 1\nlocal kept_y = 2\n---@endsection\nlocal z = x+x";
    let stripped = strip_development(src).expect("strip_development");
    assert!(
        stripped.contains("kept_x"),
        "EXACT x 2 must count x+x as 2:\n{stripped}"
    );
    assert!(
        stripped.contains("kept_y"),
        "EXACT y 1 must count BOF y as 1:\n{stripped}"
    );
}

#[test]
fn b07_cr_only_and_lfcr_line_endings() {
    let proj_cr = project_with("main", &[("main", "local a = 1\rlocal b = 2\r")]);
    let link_cr = link_project(&proj_cr);
    assert!(link_cr.linked_source.is_some());
    assert!(generate_source_map(&proj_cr, &link_cr).is_some());

    let lb_cr = link_lifeboat(&proj_cr);
    assert!(lb_cr.linked_source.is_some());
    assert!(generate_source_map(&proj_cr, &lb_cr).is_some());

    let proj_lfcr = project_with("main", &[("main", "local a = 1\n\rlocal b = 2\n\r")]);
    let link_lfcr = link_project(&proj_lfcr);
    assert!(link_lfcr.linked_source.is_some());
    assert!(generate_source_map(&proj_lfcr, &link_lfcr).is_some());
}

#[test]
fn b08_false_returning_module_env_isolation_creates_fresh_env() {
    let proj = project_with(
        "main",
        &[
            ("m", "_ENV = {}\nreturn false"),
            ("main", "local a = require('m')\nlocal b = require('m')"),
        ],
    );
    let link = link_project(&proj);
    let code = link.linked_source.expect("link_project");
    assert!(parse_source(&code).is_ok(), "must parse:\n{code}");
    assert!(
        code.contains("local _ENV = __stormmin_link_env"),
        "expected per-invocation fresh _ENV cell:\n{code}"
    );
}

#[test]
fn b09_lifeboat_semantics_and_env_require_checks() {
    // Registered module named `string` must NOT be skipped
    let proj_std = project_with(
        "main",
        &[
            ("string", "CUSTOM_STRING = 1"),
            ("main", "require('string')"),
        ],
    );
    let link_std = link_lifeboat(&proj_std);
    let code_std = link_std.linked_source.expect("registered string module");
    assert!(
        code_std.contains("CUSTOM_STRING = 1"),
        "registered `string` module must be included:\n{code_std}"
    );

    // Missing `require('string')` when NOT registered must fail
    let proj_missing = project_with("main", &[("main", "require('string')")]);
    let link_missing = link_lifeboat(&proj_missing);
    assert!(
        link_missing.linked_source.is_none(),
        "unregistered require('string') must fail"
    );

    // Entry invoked via loaders[entry]() instead of require(entry)
    let proj_entry = project_with("main", &[("main", "require('main')")]);
    let link_entry = link_lifeboat(&proj_entry);
    let code_entry = link_entry.linked_source.expect("cyclic main");
    assert!(
        code_entry.contains("return __lbloaders[\"main\"](...)"),
        "entry must be invoked via loaders table, not require:\n{code_entry}"
    );

    // _ENV = {} inside a module isolates _ENV per loader
    let proj_env = project_with(
        "main",
        &[("m", "_ENV = {}"), ("main", "require('m')\nX = 1")],
    );
    let link_env = link_lifeboat(&proj_env);
    let code_env = link_env.linked_source.expect("env isolated lifeboat");
    assert!(
        code_env.contains("local _ENV=_ENV"),
        "expected local _ENV=_ENV isolation:\n{code_env}"
    );

    // _ENV.require and rebound _ENV with require are rejected
    for src in [
        "local r = _ENV.require\nr('m')",
        "_ENV.require('m')",
        "_ENV['require']('m')",
        "local g = _ENV\nlocal _ENV = {require = function() g.x = 7 end}\nrequire('m')",
    ] {
        let proj = project_with("main", &[("m", "x = 9"), ("main", src)]);
        let link = link_lifeboat(&proj);
        assert!(
            link.linked_source.is_none(),
            "expected LifeBoat rejection for `{src}`"
        );
    }
}

#[test]
fn b10_unused_module_colliding_with_ambient_does_not_panic() {
    let mut ambient = BTreeMap::new();
    ambient.insert(
        "sim".to_string(),
        AmbientNamespace {
            members: BTreeMap::from([(
                "a".to_string(),
                AmbientMember::Module {
                    source: "return 1".to_string(),
                },
            )]),
        },
    );
    let proj = LuaProject {
        entry: "main".to_string(),
        modules: BTreeMap::from([
            ("main".to_string(), "local x = sim.a".to_string()),
            ("sim.a".to_string(), "return 2".to_string()),
        ]),
        ambient,
    };
    let res = compile_project(&proj, &ApiProjectCompileOptions::default());
    assert!(!res.ok, "colliding unused module must fail compile_project");

    let lb = link_lifeboat(&proj);
    assert!(
        lb.linked_source.is_none(),
        "colliding module must fail link_lifeboat"
    );
}

#[test]
fn b11_lifeboat_ambient_detects_colon_method_calls() {
    let mut ambient = BTreeMap::new();
    ambient.insert(
        "ns".to_string(),
        AmbientNamespace {
            members: BTreeMap::from([(
                "act".to_string(),
                AmbientMember::Module {
                    source: "return function(self) return 1 end".to_string(),
                },
            )]),
        },
    );
    let proj = LuaProject {
        entry: "main".to_string(),
        modules: BTreeMap::from([("main".to_string(), "local v = ns:act()".to_string())]),
        ambient,
    };
    let lb = link_lifeboat(&proj);
    assert!(
        lb.linked_source.is_some(),
        "lifeboat colon ambient failed: {:?}",
        lb.diagnostics
    );
    assert!(
        lb.injected_ambient
            .get("ns")
            .is_some_and(|m| m.contains(&"act".to_string())),
        "expected ns.act to be injected: {:?}",
        lb.injected_ambient
    );
}

#[test]
fn b12_source_map_disambiguates_dot_and_slash_module_keys() {
    let proj = project_with(
        "main",
        &[
            ("a.b", "return 1"),
            ("a/b", "return 2"),
            ("main", "local x = require('a.b')\nlocal y = require('a/b')"),
        ],
    );
    let link = link_lifeboat(&proj);
    let map_json = generate_source_map(&proj, &link).expect("source map");
    let map: serde_json::Value = serde_json::from_str(&map_json).expect("valid json");
    let sources = map["sources"].as_array().expect("sources array");
    let contents = map["sourcesContent"].as_array().expect("contents array");
    let unique: std::collections::HashSet<&str> =
        sources.iter().filter_map(|v| v.as_str()).collect();
    assert_eq!(
        unique.len(),
        sources.len(),
        "duplicate source paths in map: {sources:?}"
    );
    assert!(
        contents.iter().any(|c| c.as_str() == Some("return 1"))
            && contents.iter().any(|c| c.as_str() == Some("return 2")),
        "both sourcesContent entries must be preserved: {contents:?}"
    );
}

#[test]
fn b13_misc_edge_cases() {
    // ---@section_extra must NOT be stripped
    let src = "---@section_extra keep me\nlocal x = 1";
    let stripped = strip_development(src).expect("strip_development");
    assert!(
        stripped.contains("---@section_extra"),
        "---@section_extra must not be stripped:\n{stripped}"
    );

    // Unclosed capture before trailing $ in lua_pattern (tested via PATTERN section in link_lifeboat)
    let bad_pat = project_with(
        "main",
        &[(
            "main",
            "---@section PATTERN (a$ 1\nlocal x = 1\n---@endsection\na",
        )],
    );
    assert!(
        link_lifeboat(&bad_pat).linked_source.is_none(),
        "unclosed capture before trailing $ must error"
    );

    // NaN search_beam_width and invalid numeric_tolerance rejected
    let nan_beam = compile(
        "local x = 1",
        &ApiCompileOptions {
            search_beam_width: Some(f64::NAN),
            ..Default::default()
        },
    );
    assert!(!nan_beam.ok, "NaN search_beam_width must be rejected");

    for (abs, rel) in [(-0.1, 0.0), (f64::NAN, 0.0), (0.0, f64::INFINITY)] {
        let bad_tol = compile(
            "local x = 1",
            &ApiCompileOptions {
                numeric_tolerance: Some(ApiNumericTolerance { abs, rel }),
                ..Default::default()
            },
        );
        assert!(
            !bad_tol.ok,
            "invalid numeric_tolerance ({abs}, {rel}) must be rejected"
        );
    }
}

// REV1-02: LifeBoat entry call must forward varargs (...) and preserve return values
#[test]
fn rev1_02_lifeboat_entry_preserves_varargs_and_returns() {
    let proj = project_with(
        "main",
        &[
            (
                "main",
                "require('lib')\nlocal a, b = ...\nreturn a + b + LIB_VAL",
            ),
            ("lib", "LIB_VAL = 10"),
        ],
    );
    let linked = link_lifeboat(&proj);
    let src = linked.linked_source.expect("lifeboat link should succeed");
    assert!(
        src.contains("return ") && src.contains("(...)"),
        "expected LifeBoat entry call to return and forward (...), got:\n{src}"
    );
}

// REV1-03: multi-module compile_project with module returning table whose method calls output.setNumber from onTick
#[test]
fn rev1_03_multi_module_returned_table_method_in_ontick() {
    let proj = project_with(
        "main",
        &[
            (
                "main",
                "local M = require('m')\nfunction onTick() M.write(1) end\n",
            ),
            (
                "m",
                "local M = {}\nfunction M.write(v) output.setNumber(1, v) end\nreturn M\n",
            ),
        ],
    );
    let res = compile_project(&proj, &ApiProjectCompileOptions::default());
    assert!(
        res.ok,
        "REV1-03 multi-module returned table method called from onTick must succeed: {:?}",
        res.diagnostics
    );
}

// REV2-01: returned table with API field alias across modules and table-binding copy must enforce phase rules
#[test]
fn rev2_01_returned_api_table_and_alias_copy_enforces_phase() {
    let proj_bad = project_with(
        "main",
        &[
            (
                "main",
                "local M = require('m')\nlocal M2 = M\nfunction onDraw() M2.set(1, 1) end\n",
            ),
            ("m", "return { set = output.setNumber }\n"),
        ],
    );
    let res = compile_project(&proj_bad, &ApiProjectCompileOptions::default());
    assert!(
        !res.ok,
        "REV2-01 must reject calling returned output.setNumber field inside onDraw: {:?}",
        res.diagnostics
    );
}

// =========================================================================
// Round-1 Adversarial Review Fixes (Findings 18-24)
// =========================================================================

// F18: LifeBoat cyclic require('main') must mark entry loaded before calling entry loader
#[test]
fn f18_lifeboat_marks_entry_loaded_before_invoking_entry() {
    let proj = project_with(
        "main",
        &[
            ("main", "n = (n or 0) + 1\nrequire('lib')\nreturn n"),
            ("lib", "require('main')"),
        ],
    );
    let linked = link_lifeboat(&proj);
    let code = linked
        .linked_source
        .as_deref()
        .expect("lifeboat link should succeed");
    assert!(parse_source(code).is_ok(), "linked output must parse");
    let loaded_idx = code
        .find("loaded[\"main\"]=true\n")
        .expect("entry must be marked loaded before entry call");
    let call_idx = code
        .find("return __lbloaders[\"main\"](...)")
        .expect("entry loader must be called with varargs and return");
    assert!(
        loaded_idx < call_idx,
        "entry must be marked loaded before calling entry loader:\n{code}"
    );
}

// F19: \n glue + leading \r source slice must not coalesce into \n\r
#[test]
fn f19_link_and_lifeboat_prevent_lfcr_coalescing_on_leading_cr() {
    use storm_lua_build::link::{lookup_source_byte, lookup_source_line};
    use storm_lua_syntax::source_position::LineIndex;

    // 1) link_project with CR-only line endings after require()
    let proj_cr = project_with(
        "main",
        &[
            ("main", "local a = require('lib')\rreturn a\r"),
            ("lib", "\rreturn 1\r"),
        ],
    );
    let link_cr = link_project(&proj_cr);
    let code_cr = link_cr
        .linked_source
        .as_deref()
        .expect("CR link should succeed");
    assert!(parse_source(code_cr).is_ok());
    let idx_cr = LineIndex::new(code_cr);
    let ret_a_pos = code_cr.find("return a").expect("return a present");
    let (ret_a_line, _) = idx_cr.byte_position(ret_a_pos).expect("valid line");
    assert_eq!(
        lookup_source_line(&link_cr.ranges, ret_a_line),
        Some(("main", 2)),
        "CR-only line after require must map to main:2"
    );
    let ret_1_pos = code_cr.find("return 1").expect("return 1 present");
    let (ret_1_line, _) = idx_cr.byte_position(ret_1_pos).expect("valid line");
    assert_eq!(
        lookup_source_line(&link_cr.ranges, ret_1_line),
        Some(("lib", 2)),
        "CR-leading module body must map to lib:2"
    );
    assert!(generate_source_map(&proj_cr, &link_cr).is_some());

    // 2) link_project with CRLF line endings after require() and leading CRLF in entry
    let proj_crlf = project_with(
        "main",
        &[
            ("main", "\r\nlocal a = require('lib')\r\nreturn a\r\n"),
            ("lib", "\r\nreturn 2\r\n"),
        ],
    );
    let link_crlf = link_project(&proj_crlf);
    let code_crlf = link_crlf
        .linked_source
        .as_deref()
        .expect("CRLF link should succeed");
    assert!(parse_source(code_crlf).is_ok());
    let idx_crlf = LineIndex::new(code_crlf);
    let ret_a_crlf = code_crlf.find("return a").expect("return a present");
    let (ret_a_crlf_line, _) = idx_crlf.byte_position(ret_a_crlf).expect("valid line");
    assert_eq!(
        lookup_source_line(&link_crlf.ranges, ret_a_crlf_line),
        Some(("main", 3)),
        "CRLF line after require must map to main:3"
    );
    // Verify no range starts on a preceding generated glue line
    for range in &link_crlf.ranges {
        let (actual_line, _) = idx_crlf
            .byte_position(range.output_start_byte)
            .expect("valid start byte");
        assert_eq!(
            actual_line, range.output_start_line,
            "range output_start_line must match LineIndex at output_start_byte"
        );
    }
    assert!(generate_source_map(&proj_crlf, &link_crlf).is_some());

    // 3) link_lifeboat + lifeboat_ambient with leading \r
    let mut proj_lb = project_with("main", &[("main", "\rlocal x = ns.f()\rreturn x\r")]);
    proj_lb.ambient.insert(
        "ns".into(),
        AmbientNamespace {
            members: BTreeMap::from([(
                "f".into(),
                AmbientMember::Module {
                    source: "\rreturn function() return 7 end\r".into(),
                },
            )]),
        },
    );
    let lb = link_lifeboat(&proj_lb);
    let lb_code = lb
        .linked_source
        .as_deref()
        .expect("lifeboat CR link should succeed");
    assert!(parse_source(lb_code).is_ok());
    let lb_idx = LineIndex::new(lb_code);
    for range in &lb.ranges {
        let (actual_line, _) = lb_idx
            .byte_position(range.output_start_byte)
            .expect("valid start byte");
        assert_eq!(actual_line, range.output_start_line);
        let (mapped_range, src_byte) =
            lookup_source_byte(&lb.ranges, range.output_start_byte).expect("mapped");
        assert_eq!(mapped_range.module, range.module);
        assert_eq!(src_byte, range.source_start_byte);
    }
    let fn_pos = lb_code.find("return function()").expect("ambient body");
    let (fn_line, _) = lb_idx.byte_position(fn_pos).expect("valid line");
    assert_eq!(
        lookup_source_line(&lb.ranges, fn_line),
        Some(("ns.f", 2)),
        "CR-leading ambient body must map to ns.f:2"
    );
    assert!(generate_source_map(&proj_lb, &lb).is_some());
}

// F20 & F21: invalid-options diagnostic code, compile_lifeboat diagnostics, and Exact-mode tolerance validation
#[test]
fn f20_f21_invalid_options_code_lifeboat_diagnostics_and_exact_mode_validation() {
    use storm_lua_build::public_api::ApiNumericMode;

    // F20a: compile() emits "invalid-options", not "unknown-optimization-pass"
    let bad_beam = ApiCompileOptions {
        search_beam_width: Some(f64::NAN),
        ..Default::default()
    };
    let res = compile("return 1", &bad_beam);
    assert!(!res.ok);
    assert_eq!(res.diagnostics.len(), 1);
    assert_eq!(res.diagnostics[0].code, "invalid-options");

    // F20b: compile_lifeboat() preserves invalid-options diagnostic instead of dropping diagnostics
    let proj = project_with("main", &[("main", "function onTick() end")]);
    let lb_res = compile_lifeboat(
        &proj,
        &ApiProjectCompileOptions {
            compile: bad_beam,
            ..Default::default()
        },
    );
    assert!(!lb_res.ok);
    assert_eq!(lb_res.diagnostics.len(), 1);
    assert_eq!(lb_res.diagnostics[0].code, "invalid-options");

    // F21: numeric_tolerance is validated even when numeric_mode == Exact
    let exact_bad_tol = ApiCompileOptions {
        numeric_mode: Some(ApiNumericMode::Exact),
        numeric_tolerance: Some(ApiNumericTolerance {
            abs: f64::NAN,
            rel: -1.0,
        }),
        ..Default::default()
    };
    let res_exact = compile("return 1", &exact_bad_tol);
    assert!(
        !res_exact.ok,
        "invalid numericTolerance must be rejected even under Exact mode"
    );
    assert_eq!(res_exact.diagnostics.len(), 1);
    assert_eq!(res_exact.diagnostics[0].code, "invalid-options");
}

// F22: LifeBoat ambient transitive deps, ambient _ENV isolation, and parenthesized (NS).foo()
#[test]
fn f22_lifeboat_ambient_transitive_env_and_paren() {
    // 1) Transitive ambient dependency + parenthesized lookup (NS1).a()
    let mut proj = project_with("main", &[("main", "x = (NS1).a()")]);
    proj.ambient.insert(
        "NS1".into(),
        AmbientNamespace {
            members: BTreeMap::from([(
                "a".into(),
                AmbientMember::Module {
                    source: "return function() return NS2.b() end".into(),
                },
            )]),
        },
    );
    proj.ambient.insert(
        "NS2".into(),
        AmbientNamespace {
            members: BTreeMap::from([(
                "b".into(),
                AmbientMember::Module {
                    source: "return function() return 42 end".into(),
                },
            )]),
        },
    );
    let linked = link_lifeboat(&proj);
    let code = linked
        .linked_source
        .as_deref()
        .expect("transitive + paren ambient should link");
    assert!(parse_source(code).is_ok());
    assert!(linked.injected_ambient.contains_key("NS1"));
    assert!(linked.injected_ambient.contains_key("NS2"));
    // NS2 must be initialized before NS1
    let ns2_init = code.find("NS2[\"b\"]=").expect("NS2 initialized");
    let ns1_init = code.find("NS1[\"a\"]=").expect("NS1 initialized");
    assert!(
        ns2_init < ns1_init,
        "NS2 must initialize before NS1:\n{code}"
    );

    // 2) Parenthesized EnvironmentOnly member is rejected
    let mut proj_env_only = project_with("main", &[("main", "x = (NS1).dev()")]);
    proj_env_only.ambient.insert(
        "NS1".into(),
        AmbientNamespace {
            members: BTreeMap::from([("dev".into(), AmbientMember::EnvironmentOnly)]),
        },
    );
    let bad = link_lifeboat(&proj_env_only);
    assert!(
        bad.linked_source.is_none(),
        "parenthesized EnvironmentOnly ambient member must be rejected"
    );

    // 3) Ambient _ENV rebind triggers env_isolation for ambient & user modules
    let mut proj_env = project_with("main", &[("main", "local _ = NS.a\nx = 1")]);
    proj_env.ambient.insert(
        "NS".into(),
        AmbientNamespace {
            members: BTreeMap::from([(
                "a".into(),
                AmbientMember::Module {
                    source: "_ENV = {}\nreturn 1".into(),
                },
            )]),
        },
    );
    let linked_env = link_lifeboat(&proj_env);
    let code_env = linked_env
        .linked_source
        .as_deref()
        .expect("ambient _ENV rebind should link");
    assert!(parse_source(code_env).is_ok());
    assert!(
        code_env.matches("local _ENV=_ENV\n").count() >= 2,
        "both ambient and user modules must be isolated with local _ENV=_ENV:\n{code_env}"
    );
}

// F23: metadataTag stripping on single-line --[[MYTAG]] and CR-only --[[MYTAG\r...]]
#[test]
fn f23_metadata_tag_single_line_and_cr_only() {
    for src in [
        "--[[MYTAG]]\nfunction onTick() end\n",
        "--[=[MYTAG]=]\nfunction onTick() end\n",
        "--[[MYTAG\rauthor=test\r]]\rfunction onTick() end\r",
    ] {
        let proj = project_with("main", &[("main", src)]);
        let res = compile_project(
            &proj,
            &ApiProjectCompileOptions {
                metadata_tag: Some("MYTAG".into()),
                minify: Some(false),
                ..Default::default()
            },
        );
        assert!(
            res.ok,
            "metadata build should succeed for {src:?}: {:?}",
            res.diagnostics
        );
        let code = res.code.as_deref().expect("code present");
        assert!(
            !code.contains("MYTAG"),
            "metadata comment should be stripped for {src:?}, got:\n{code}"
        );
    }
}

// F24: build_addon & build_component remap end_line and BOM col accurately
#[test]
fn f24_addon_and_component_remap_end_line_and_bom_col() {
    // Leading BOM + unavailable global on line 1 (triggers error diagnostic with range)
    let proj = project_with("main", &[("main", "\u{feff}os.execute('x')\n")]);

    let addon_res = build_addon(&proj, &AddonBuildOptions::default());
    assert!(!addon_res.ok);
    let addon_diag = addon_res
        .diagnostics
        .iter()
        .find(|d| d.range.is_some())
        .expect("addon diagnostic with range");
    assert_eq!(addon_diag.module.as_deref(), Some("main"));
    let r = addon_diag.range.expect("range");
    assert_eq!(r.line, 1);
    // Byte col after 3-byte UTF-8 BOM is 4 (1-based)
    assert_eq!(r.col, 4, "addon col must account for 3-byte BOM");
    if let Some(end_line) = r.end_line {
        assert_eq!(
            end_line, 1,
            "addon end_line must be remapped to original line 1"
        );
    }

    let comp_res = build_component(&proj, &ComponentBuildOptions::default());
    assert!(!comp_res.ok);
    let comp_diag = comp_res
        .diagnostics
        .iter()
        .find(|d| d.range.is_some())
        .expect("component diagnostic with range");
    assert_eq!(comp_diag.module.as_deref(), Some("main"));
    let cr = comp_diag.range.expect("range");
    assert_eq!(cr.line, 1);
    assert_eq!(cr.col, 4, "component col must account for 3-byte BOM");
    if let Some(end_line) = cr.end_line {
        assert_eq!(
            end_line, 1,
            "component end_line must be remapped to original line 1"
        );
    }
}

// SLE-07: LifeBoat mandatory Game-mode phase/environment errors cannot be suppressed
// by warning-only `--@storm ignore(...)` comments.
#[test]
fn sle_07_lifeboat_ignore_annotation_cannot_suppress_game_errors() {
    let proj = project_with(
        "main",
        &[(
            "main",
            "output.setNumber(1, 1) --@storm ignore(output-outside-ontick)\n",
        )],
    );
    let opts = ApiProjectCompileOptions {
        compile: ApiCompileOptions {
            environment: storm_lua_spec::environment::EnvironmentProfile::Game,
            ..Default::default()
        },
        minify: Some(false),
        ..Default::default()
    };
    let res = compile_lifeboat(&proj, &opts);
    assert!(
        !res.ok,
        "LifeBoat Game-mode build must fail even with --@storm ignore(output-outside-ontick)"
    );
    assert!(
        res.diagnostics
            .iter()
            .any(|d| d.code == "output-outside-ontick"
                && d.severity == storm_lua_analysis::Severity::Error),
        "expected output-outside-ontick error, got: {:?}",
        res.diagnostics
    );

    let proj_global = project_with(
        "main",
        &[(
            "main",
            "local t = os.clock() --@storm ignore(sw-unavailable-global)\n",
        )],
    );
    let res_global = compile_lifeboat(&proj_global, &opts);
    assert!(
        !res_global.ok,
        "LifeBoat Game-mode build must fail even with --@storm ignore(sw-unavailable-global)"
    );
    assert!(
        res_global
            .diagnostics
            .iter()
            .any(|d| d.code == "sw-unavailable-global"
                && d.severity == storm_lua_analysis::Severity::Error),
        "expected sw-unavailable-global error, got: {:?}",
        res_global.diagnostics
    );
}

// SLE-08: Unreachable modules must not pollute `written_globals` to defeat
// vehicle environment validation (including when `minify: false`).
#[test]
fn sle_08_unreachable_module_does_not_defeat_environment_validation() {
    let proj = project_with(
        "main",
        &[
            ("main", "server.foo()\n"),
            ("unused", "server = { foo = function() end }\n"),
        ],
    );
    let opts = ApiProjectCompileOptions {
        compile: ApiCompileOptions {
            environment: storm_lua_spec::environment::EnvironmentProfile::Game,
            ..Default::default()
        },
        minify: Some(false),
        ..Default::default()
    };
    let res = compile_project(&proj, &opts);
    assert!(
        !res.ok,
        "unreachable module writing `server` must not allow `server.foo()` in main"
    );
    assert!(
        res.diagnostics
            .iter()
            .any(|d| d.code == "sw-unavailable-global"
                && d.severity == storm_lua_analysis::Severity::Error),
        "expected sw-unavailable-global error, got: {:?}",
        res.diagnostics
    );
}

// SLE-09: LifeBoat ambient sources must reject `require(...)` with `require-in-ambient`.
#[test]
fn sle_09_lifeboat_ambient_rejects_require() {
    let mut ambient = BTreeMap::new();
    ambient.insert(
        "Lib".to_string(),
        AmbientNamespace {
            members: BTreeMap::from([(
                "helper".to_string(),
                AmbientMember::Module {
                    source: "require('dep') return 7".to_string(),
                },
            )]),
        },
    );
    let proj = LuaProject {
        entry: "main".to_string(),
        modules: BTreeMap::from([
            ("main".to_string(), "x = Lib.helper\n".to_string()),
            ("dep".to_string(), "y = 1\n".to_string()),
        ]),
        ambient,
    };
    let link = link_lifeboat(&proj);
    assert!(
        link.linked_source.is_none(),
        "LifeBoat link must fail when ambient member calls require()"
    );
    assert!(
        link.diagnostics
            .iter()
            .any(|d| d.code == "require-in-ambient"
                && d.severity == storm_lua_analysis::Severity::Error),
        "expected require-in-ambient error, got: {:?}",
        link.diagnostics
    );
}

// SLE-12: LifeBoat extended mode must permit top-level phase calls (matching normal build).
#[test]
fn sle_12_lifeboat_extended_mode_permits_top_level_phase_calls() {
    let proj = project_with("main", &[("main", "output.setNumber(1, 1)\n")]);
    let opts = ApiProjectCompileOptions {
        compile: ApiCompileOptions {
            environment: storm_lua_spec::environment::EnvironmentProfile::Extended,
            ..Default::default()
        },
        minify: Some(false),
        ..Default::default()
    };
    let res = compile_lifeboat(&proj, &opts);
    assert!(
        res.ok,
        "LifeBoat extended mode must permit output.setNumber(1, 1): {:?}",
        res.diagnostics
    );
    assert!(res.code.is_some());
}

// SLE-13: LifeBoat ambient members initialize in member-level topological dependency order
// (within and across namespaces), allow mutually recursive functions, and reject eager cycles.
#[test]
fn sle_13_lifeboat_ambient_member_topological_order_and_cycle_detection() {
    // 1) Same-namespace reverse alphabetical dependency: Lib.a depends eagerly on Lib.z.
    let mut ambient = BTreeMap::new();
    ambient.insert(
        "Lib".to_string(),
        AmbientNamespace {
            members: BTreeMap::from([
                (
                    "a".to_string(),
                    AmbientMember::Module {
                        source: "return Lib.z + 1".to_string(),
                    },
                ),
                (
                    "z".to_string(),
                    AmbientMember::Module {
                        source: "return 41".to_string(),
                    },
                ),
            ]),
        },
    );
    let proj = LuaProject {
        entry: "main".to_string(),
        modules: BTreeMap::from([("main".to_string(), "RESULT = Lib.a\n".to_string())]),
        ambient,
    };
    let link = link_lifeboat(&proj);
    let code = link
        .linked_source
        .as_deref()
        .expect("same-namespace topo sort should succeed");
    let pos_z = code.find("Lib[\"z\"]=").expect("Lib.z emitted");
    let pos_a = code.find("Lib[\"a\"]=").expect("Lib.a emitted");
    assert!(
        pos_z < pos_a,
        "Lib.z must initialize before Lib.a, got:\n{code}"
    );

    // 2) Cross-namespace member ordering: A.first -> B.val -> A.base.
    let mut cross_ambient = BTreeMap::new();
    cross_ambient.insert(
        "A".to_string(),
        AmbientNamespace {
            members: BTreeMap::from([
                (
                    "first".to_string(),
                    AmbientMember::Module {
                        source: "return B.val + 1".to_string(),
                    },
                ),
                (
                    "base".to_string(),
                    AmbientMember::Module {
                        source: "return 20".to_string(),
                    },
                ),
            ]),
        },
    );
    cross_ambient.insert(
        "B".to_string(),
        AmbientNamespace {
            members: BTreeMap::from([(
                "val".to_string(),
                AmbientMember::Module {
                    source: "return A.base * 2".to_string(),
                },
            )]),
        },
    );
    let cross_proj = LuaProject {
        entry: "main".to_string(),
        modules: BTreeMap::from([("main".to_string(), "RESULT = A.first\n".to_string())]),
        ambient: cross_ambient,
    };
    let cross_link = link_lifeboat(&cross_proj);
    let cross_code = cross_link
        .linked_source
        .as_deref()
        .expect("cross-namespace member topo sort should succeed");
    let p_base = cross_code.find("A[\"base\"]=").expect("A.base");
    let p_val = cross_code.find("B[\"val\"]=").expect("B.val");
    let p_first = cross_code.find("A[\"first\"]=").expect("A.first");
    assert!(
        p_base < p_val && p_val < p_first,
        "expected A.base < B.val < A.first, got:\n{cross_code}"
    );

    // 3) Mutually recursive function members (deferred references) remain valid.
    let mut rec_ambient = BTreeMap::new();
    rec_ambient.insert(
        "Lib".to_string(),
        AmbientNamespace {
            members: BTreeMap::from([
                (
                    "even".to_string(),
                    AmbientMember::Module {
                        source: "return function(n) return n == 0 or Lib.odd(n - 1) end"
                            .to_string(),
                    },
                ),
                (
                    "odd".to_string(),
                    AmbientMember::Module {
                        source: "return function(n) return n ~= 0 and Lib.even(n - 1) end"
                            .to_string(),
                    },
                ),
            ]),
        },
    );
    let rec_proj = LuaProject {
        entry: "main".to_string(),
        modules: BTreeMap::from([("main".to_string(), "RESULT = Lib.even(4)\n".to_string())]),
        ambient: rec_ambient,
    };
    let rec_link = link_lifeboat(&rec_proj);
    assert!(
        rec_link.linked_source.is_some(),
        "mutually recursive deferred ambient functions must succeed: {:?}",
        rec_link.diagnostics
    );

    // 4) Eager initialization cycle must emit a clear build diagnostic.
    let mut cyc_ambient = BTreeMap::new();
    cyc_ambient.insert(
        "Lib".to_string(),
        AmbientNamespace {
            members: BTreeMap::from([
                (
                    "a".to_string(),
                    AmbientMember::Module {
                        source: "return Lib.b + 1".to_string(),
                    },
                ),
                (
                    "b".to_string(),
                    AmbientMember::Module {
                        source: "return Lib.a + 1".to_string(),
                    },
                ),
            ]),
        },
    );
    let cyc_proj = LuaProject {
        entry: "main".to_string(),
        modules: BTreeMap::from([("main".to_string(), "RESULT = Lib.a\n".to_string())]),
        ambient: cyc_ambient,
    };
    let cyc_link = link_lifeboat(&cyc_proj);
    assert!(
        cyc_link.linked_source.is_none(),
        "eager ambient member cycle must fail link_lifeboat"
    );
    assert!(
        cyc_link
            .diagnostics
            .iter()
            .any(|d| d.severity == storm_lua_analysis::Severity::Error
                && d.message.contains("cyclic ambient")),
        "expected cyclic ambient diagnostic, got: {:?}",
        cyc_link.diagnostics
    );
}

// SLE-13 edge cases:
// 1) Self-recursive ambient function (`NS.z` calling `NS.z`) does not trigger fallback
//    or break ordering of `NS.a` calling an eager local `init()` referencing `NS.b`.
// 2) Eager mutual initialization cycle through local helper functions is rejected.
#[test]
fn sle_13_self_recursive_ambient_and_eager_local_helper_cycles() {
    // Case 1: unrelated self-recursive `NS.z` alongside `NS.a` calling local `init()` -> `NS.b`
    let mut ambient = BTreeMap::new();
    ambient.insert(
        "NS".to_string(),
        AmbientNamespace {
            members: BTreeMap::from([
                (
                    "a".to_string(),
                    AmbientMember::Module {
                        source: "local function init() return NS.b + 1 end return init()"
                            .to_string(),
                    },
                ),
                (
                    "b".to_string(),
                    AmbientMember::Module {
                        source: "return 41".to_string(),
                    },
                ),
                (
                    "z".to_string(),
                    AmbientMember::Module {
                        source:
                            "return function(n) if n <= 0 then return 0 end return NS.z(n - 1) end"
                                .to_string(),
                    },
                ),
            ]),
        },
    );
    let proj = LuaProject {
        entry: "main".to_string(),
        modules: BTreeMap::from([("main".to_string(), "R = NS.a + NS.z(2)\n".to_string())]),
        ambient,
    };
    let link = link_lifeboat(&proj);
    let code = link
        .linked_source
        .as_deref()
        .expect("self-recursive NS.z + eager local helper NS.a -> NS.b must succeed");
    let pos_b = code.find("NS[\"b\"]=").expect("NS.b emitted");
    let pos_a = code.find("NS[\"a\"]=").expect("NS.a emitted");
    assert!(
        pos_b < pos_a,
        "NS.b must initialize before NS.a, got:\n{code}"
    );

    // Case 2: eager mutual cycle through local helper functions (both `local function` and `local f = function`)
    let mut cyc_ambient = BTreeMap::new();
    cyc_ambient.insert(
        "NS".to_string(),
        AmbientNamespace {
            members: BTreeMap::from([
                (
                    "a".to_string(),
                    AmbientMember::Module {
                        source: "local function step() return NS.b + 1 end local function init() return step() end return init()"
                            .to_string(),
                    },
                ),
                (
                    "b".to_string(),
                    AmbientMember::Module {
                        source: "local init = function() return NS.a + 1 end return init()"
                            .to_string(),
                    },
                ),
            ]),
        },
    );
    let cyc_proj = LuaProject {
        entry: "main".to_string(),
        modules: BTreeMap::from([("main".to_string(), "R = NS.a\n".to_string())]),
        ambient: cyc_ambient,
    };
    let cyc_link = link_lifeboat(&cyc_proj);
    assert!(
        cyc_link.linked_source.is_none(),
        "eager mutual cycle through local helpers must fail link_lifeboat"
    );
    assert!(
        cyc_link
            .diagnostics
            .iter()
            .any(|d| d.severity == storm_lua_analysis::Severity::Error
                && d.message.contains("cyclic ambient")),
        "expected cyclic ambient diagnostic, got: {:?}",
        cyc_link.diagnostics
    );
}

#[test]
fn sle13_eager_self_cycle_fails_with_cyclic_diagnostic() {
    let mut ambient = BTreeMap::new();
    ambient.insert(
        "NS".to_string(),
        AmbientNamespace {
            members: BTreeMap::from([(
                "a".to_string(),
                AmbientMember::Module {
                    source: "return NS.a + 1".to_string(),
                },
            )]),
        },
    );
    let proj = LuaProject {
        entry: "main".to_string(),
        modules: BTreeMap::from([("main".to_string(), "R = NS.a\n".to_string())]),
        ambient,
    };
    let link = link_lifeboat(&proj);
    assert!(
        link.linked_source.is_none(),
        "eager self-cycle must fail link_lifeboat"
    );
    assert!(
        link.diagnostics
            .iter()
            .any(|d| d.severity == storm_lua_analysis::Severity::Error
                && d.message.contains("cyclic ambient")
                && d.message.contains("NS.a")),
        "expected cyclic ambient diagnostic mentioning NS.a, got: {:?}",
        link.diagnostics
    );
}
