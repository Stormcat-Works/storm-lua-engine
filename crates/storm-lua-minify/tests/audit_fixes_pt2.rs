//! Differential regression tests for audit fixes Part 2 (A5-001..A5-009).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use mlua::{Lua, MultiValue, Value};
use storm_lua_minify::{compile_code, CompileMode, CompileOptions, NumericMode};

#[derive(Default, Clone, Debug)]
struct HostState {
    in_num: HashMap<i64, f64>,
    in_bool: HashMap<i64, bool>,
    prop_num: HashMap<String, f64>,
    prop_bool: HashMap<String, bool>,
    prop_text: HashMap<String, String>,
    out_num: Vec<(i64, f64)>,
    out_bool: Vec<(i64, bool)>,
    colors: Vec<Vec<f64>>,
}

fn setup_lua(state: Arc<Mutex<HostState>>) -> Lua {
    let lua = Lua::new();
    let globals = lua.globals();

    // input table
    let input = lua.create_table().unwrap();
    {
        let st = state.clone();
        input
            .set(
                "getNumber",
                lua.create_function(move |_, ch: Value| {
                    let idx = match ch {
                        Value::Integer(i) => i,
                        Value::Number(n) if n.is_finite() && n.fract() == 0.0 => n as i64,
                        _ => {
                            return Err(mlua::Error::RuntimeError(
                                "number has no integer representation".to_string(),
                            ))
                        }
                    };
                    Ok(*st.lock().unwrap().in_num.get(&idx).unwrap_or(&0.0))
                })
                .unwrap(),
            )
            .unwrap();
    }
    {
        let st = state.clone();
        input
            .set(
                "getBool",
                lua.create_function(move |_, ch: Value| {
                    let idx = match ch {
                        Value::Integer(i) => i,
                        Value::Number(n) if n.is_finite() && n.fract() == 0.0 => n as i64,
                        _ => {
                            return Err(mlua::Error::RuntimeError(
                                "number has no integer representation".to_string(),
                            ))
                        }
                    };
                    Ok(*st.lock().unwrap().in_bool.get(&idx).unwrap_or(&false))
                })
                .unwrap(),
            )
            .unwrap();
    }
    globals.set("input", input).unwrap();

    // output table
    let output = lua.create_table().unwrap();
    {
        let st = state.clone();
        output
            .set(
                "setNumber",
                lua.create_function(move |_, (ch, val): (i64, f64)| {
                    st.lock().unwrap().out_num.push((ch, val));
                    Ok(())
                })
                .unwrap(),
            )
            .unwrap();
    }
    {
        let st = state.clone();
        output
            .set(
                "setBool",
                lua.create_function(move |_, (ch, val): (i64, bool)| {
                    st.lock().unwrap().out_bool.push((ch, val));
                    Ok(())
                })
                .unwrap(),
            )
            .unwrap();
    }
    globals.set("output", output).unwrap();

    // property table
    let property = lua.create_table().unwrap();
    {
        let st = state.clone();
        property
            .set(
                "getNumber",
                lua.create_function(move |_, name: String| {
                    Ok(*st.lock().unwrap().prop_num.get(&name).unwrap_or(&0.0))
                })
                .unwrap(),
            )
            .unwrap();
    }
    {
        let st = state.clone();
        property
            .set(
                "getBool",
                lua.create_function(move |_, name: String| {
                    Ok(*st.lock().unwrap().prop_bool.get(&name).unwrap_or(&false))
                })
                .unwrap(),
            )
            .unwrap();
    }
    {
        let st = state.clone();
        property
            .set(
                "getText",
                lua.create_function(move |_, name: String| {
                    Ok(st
                        .lock()
                        .unwrap()
                        .prop_text
                        .get(&name)
                        .cloned()
                        .unwrap_or_default())
                })
                .unwrap(),
            )
            .unwrap();
    }
    globals.set("property", property).unwrap();

    // screen table
    let screen = lua.create_table().unwrap();
    {
        let st = state.clone();
        screen
            .set(
                "setColor",
                lua.create_function(move |_, args: MultiValue| {
                    let mut vals = Vec::new();
                    for v in args {
                        match v {
                            Value::Integer(i) => vals.push(i as f64),
                            Value::Number(n) => vals.push(n),
                            _ => {}
                        }
                    }
                    st.lock().unwrap().colors.push(vals);
                    Ok(())
                })
                .unwrap(),
            )
            .unwrap();
    }
    screen
        .set(
            "drawRect",
            lua.create_function(|_, _: MultiValue| Ok(())).unwrap(),
        )
        .unwrap();
    screen
        .set(
            "drawText",
            lua.create_function(|_, _: MultiValue| Ok(())).unwrap(),
        )
        .unwrap();
    screen
        .set("getWidth", lua.create_function(|_, ()| Ok(96)).unwrap())
        .unwrap();
    screen
        .set("getHeight", lua.create_function(|_, ()| Ok(64)).unwrap())
        .unwrap();
    globals.set("screen", screen).unwrap();

    lua
}

fn eval_returns(code: &str) -> Vec<f64> {
    let state = Arc::new(Mutex::new(HostState::default()));
    let lua = setup_lua(state);
    let mv: MultiValue = lua
        .load(code)
        .eval()
        .unwrap_or_else(|e| panic!("Lua eval failed for:\n{code}\nerr: {e}"));
    mv.into_iter()
        .map(|v| match v {
            Value::Integer(i) => i as f64,
            Value::Number(n) => n,
            other => panic!("unexpected return value: {other:?}"),
        })
        .collect()
}

fn run_callbacks(code: &str, init: HostState, call_tick: bool, call_draw: bool) -> HostState {
    let state = Arc::new(Mutex::new(init));
    let lua = setup_lua(state.clone());
    lua.load(code)
        .exec()
        .unwrap_or_else(|e| panic!("Lua load/exec failed for:\n{code}\nerr: {e}"));
    if call_tick {
        let on_tick: mlua::Function = lua.globals().get("onTick").unwrap();
        on_tick
            .call::<()>(())
            .unwrap_or_else(|e| panic!("onTick failed for:\n{code}\nerr: {e}"));
    }
    if call_draw {
        let on_draw: mlua::Function = lua.globals().get("onDraw").unwrap();
        on_draw
            .call::<()>(())
            .unwrap_or_else(|e| panic!("onDraw failed for:\n{code}\nerr: {e}"));
    }
    let out = state.lock().unwrap().clone();
    out
}

fn safe_exact_opts() -> CompileOptions {
    CompileOptions {
        mode: CompileMode::Safe,
        numeric_mode: NumericMode::Exact,
        ..CompileOptions::default()
    }
}

fn licm_opts() -> CompileOptions {
    CompileOptions {
        mode: CompileMode::Smallest,
        numeric_mode: NumericMode::Exact,
        target_size: Some(4096),
        ..CompileOptions::default()
    }
}

// A5-001a: intra-statement invalidation in binary expression
#[test]
fn a5_001a_avail_expr_intra_statement_binop() {
    let src = r#"
local x = 1
local y = x + 100
local function bump()
    x = 200
    return 1
end
local z = bump() + (x + 100)
return z, y
"#;
    let expected = eval_returns(src);
    assert_eq!(expected, vec![301.0, 101.0]);
    for opts in [safe_exact_opts(), CompileOptions::default()] {
        let res = compile_code(src, &opts).expect("compile ok");
        let got = eval_returns(&res.code);
        assert_eq!(got, expected, "diverged for minified: {}", res.code);
    }
}

// A5-001b: invalidation between if/elseif conditions
#[test]
fn a5_001b_avail_expr_elseif_condition() {
    let src = r#"
local x = 1
local y = x + 100
local function bump()
    x = 200
    return false
end
if bump() then
    return 0, y
elseif x + 100 == 300 then
    return 1, y
end
return 2, y
"#;
    let expected = eval_returns(src);
    assert_eq!(expected, vec![1.0, 101.0]);
    for opts in [safe_exact_opts(), CompileOptions::default()] {
        let res = compile_code(src, &opts).expect("compile ok");
        let got = eval_returns(&res.code);
        assert_eq!(got, expected, "diverged for minified: {}", res.code);
    }
}

// A5-001c: invalidation when assignment LHS index has a side-effecting call
#[test]
fn a5_001c_avail_expr_assign_lhs_call() {
    let src = r#"
local x = 1
local y = x + 100
local t = {}
local function bump()
    x = 200
    return 1
end
t[bump()] = x + 100
return t[1], y
"#;
    let expected = eval_returns(src);
    assert_eq!(expected, vec![300.0, 101.0]);
    for opts in [safe_exact_opts(), CompileOptions::default()] {
        let res = compile_code(src, &opts).expect("compile ok");
        let got = eval_returns(&res.code);
        assert_eq!(got, expected, "diverged for minified: {}", res.code);
    }
}

// A5-002: synthesize_pure_call_carriers must not treat bool/text host reads as numeric
// for math.* and must not hoist out of short-circuited and/or RHS
#[test]
fn a5_002_synth_short_circuit_bool_in_math() {
    let src = r#"
function onTick()
    local c = input.getBool(2)
    local a = c and math.sin(input.getBool(1)) or 1
    local b = c and math.sin(input.getBool(1)) or 2
    local d = c and math.sin(input.getBool(1)) or 3
    output.setNumber(1, a + b + d)
end
"#;
    let mut init = HostState::default();
    init.in_bool.insert(1, true);
    init.in_bool.insert(2, false);

    let expected = run_callbacks(src, init.clone(), true, false);
    assert_eq!(expected.out_num, vec![(1, 6.0)]);
    for opts in [safe_exact_opts(), CompileOptions::default()] {
        let res = compile_code(src, &opts).expect("compile ok");
        let got = run_callbacks(&res.code, init.clone(), true, false);
        assert_eq!(got.out_num, expected.out_num, "minified: {}", res.code);
    }
}

// A5-003: callback_slots must not relocate helper across captured top-level local
#[test]
fn a5_003_callback_slots_captured_local_after_callback() {
    let mut globals_decl = String::new();
    let mut globals_sum = String::new();
    for i in 0..55 {
        globals_decl.push_str(&format!("g{i} = {i}\n"));
        globals_sum.push_str(&format!(" + g{i}"));
    }
    let src = format!(
        r#"
{globals_decl}
secret = 999
function onTick()
    local s = helperTick(1) + helperTick(2) + helperTick(3) + helperTick(4)
            + helperTick(5) + helperTick(6) + helperTick(7) + helperTick(8)
            {globals_sum} + secret
    output.setNumber(1, s)
end
local secret = property.getNumber("sec")
function helperTick(x)
    local t = x + secret
    if t > 50 then t = t * 2 end
    return t + secret
end
function helperDraw(y)
    screen.setColor(255, y, 0)
    screen.drawRect(1, y, 10, 10)
    screen.drawText(1, y, "hi")
end
function onDraw()
    helperDraw(1) helperDraw(2) helperDraw(3) helperDraw(4)
    helperDraw(5) helperDraw(6) helperDraw(7) helperDraw(8)
end
"#
    );
    let mut init = HostState::default();
    init.prop_num.insert("sec".to_string(), 7.0);

    let expected = run_callbacks(&src, init.clone(), true, true);
    for opts in [safe_exact_opts(), CompileOptions::default()] {
        let res = compile_code(&src, &opts).expect("compile ok");
        let got = run_callbacks(&res.code, init.clone(), true, true);
        assert_eq!(got.out_num, expected.out_num, "minified: {}", res.code);
    }
}

// A5-004a: color_unpack must detect local aliases
#[test]
fn a5_004a_color_unpack_local_alias() {
    let src = r#"
local function setCol(c) screen.setColor(table.unpack(c)) end
local red = {255, 0, 0}
local alias = red
alias[1] = 10
function onDraw() setCol(red) end
"#;
    let expected = run_callbacks(src, HostState::default(), false, true);
    assert_eq!(expected.colors, vec![vec![10.0, 0.0, 0.0]]);
    for opts in [safe_exact_opts(), CompileOptions::default()] {
        let res = compile_code(src, &opts).expect("compile ok");
        let got = run_callbacks(&res.code, HostState::default(), false, true);
        assert_eq!(got.colors, expected.colors, "minified: {}", res.code);
    }
}

// A5-004b: color_unpack must detect table.insert / escape mutations
#[test]
fn a5_004b_color_unpack_table_insert() {
    let src = r#"
local function setCol(c) screen.setColor(table.unpack(c)) end
local red = {255, 0, 0}
table.insert(red, 128)
function onDraw() setCol(red) end
"#;
    let expected = run_callbacks(src, HostState::default(), false, true);
    assert_eq!(expected.colors, vec![vec![255.0, 0.0, 0.0, 128.0]]);
    for opts in [safe_exact_opts(), CompileOptions::default()] {
        let res = compile_code(src, &opts).expect("compile ok");
        let got = run_callbacks(&res.code, HostState::default(), false, true);
        assert_eq!(got.colors, expected.colors, "minified: {}", res.code);
    }
}

// A5-005: induction_values must not replace Callstat math.floor(i) with bare `i`
#[test]
fn a5_005_induction_values_callstat() {
    let src = r#"
for i = 1, 5 do
    math.floor(i)
end
return 42
"#;
    let expected = eval_returns(src);
    assert_eq!(expected, vec![42.0]);
    for opts in [safe_exact_opts(), CompileOptions::default()] {
        let res = compile_code(src, &opts).expect("compile ok");
        let got = eval_returns(&res.code);
        assert_eq!(got, expected, "minified: {}", res.code);
    }
}

// A5-006: loop_invariant must not hoist local between goto and ::label::
#[test]
fn a5_006_licm_goto_scope() {
    let src = r#"
function onTick()
    local skip = input.getBool(1)
    if skip then goto done end
    for i = 1, 5 do
        local x = input.getNumber(1)
        output.setNumber(i, x)
    end
    ::done::
    output.setNumber(10, 1)
end
"#;
    let mut init = HostState::default();
    init.in_bool.insert(1, true);
    let expected = run_callbacks(src, init.clone(), true, false);
    assert_eq!(expected.out_num, vec![(10, 1.0)]);
    // Directly verify loop_invariant::hoist_loop_invariant_host_reads does not
    // hoist a local between `goto done` and `::done::`.
    let (mut ast, root) = storm_lua_syntax::parse_source(src).expect("parse ok");
    let pass_res =
        storm_lua_minify::passes::loop_invariant::hoist_loop_invariant_host_reads(&mut ast, root);
    assert_eq!(
        pass_res.saved,
        Some(0),
        "LICM must not hoist across goto->label"
    );
    let printed = storm_lua_syntax::Printer::new(&ast, false).output(pass_res.root);
    let got_pass = run_callbacks(&printed, init.clone(), true, false);
    assert_eq!(got_pass.out_num, expected.out_num, "LICM output: {printed}");

    for opts in [safe_exact_opts(), CompileOptions::default(), licm_opts()] {
        let res = compile_code(src, &opts).expect("compile ok");
        let got = run_callbacks(&res.code, init.clone(), true, false);
        assert_eq!(got.out_num, expected.out_num, "minified: {}", res.code);
    }
}

// A5-007: loop_invariant must not hoist non-integer input.getNumber(1.5) out of 0-trip loop
#[test]
fn a5_007_licm_float_channel_zero_trip() {
    let src = r#"
function onTick()
    for i = 1, 0 do
        local x = input.getNumber(1.5)
        output.setNumber(i, x)
    end
    output.setNumber(1, 99)
end
"#;
    let expected = run_callbacks(src, HostState::default(), true, false);
    assert_eq!(expected.out_num, vec![(1, 99.0)]);
    for opts in [licm_opts(), safe_exact_opts(), CompileOptions::default()] {
        let res = compile_code(src, &opts).expect("compile ok");
        let got = run_callbacks(&res.code, HostState::default(), true, false);
        assert_eq!(got.out_num, expected.out_num, "minified: {}", res.code);
    }
}

// A5-008: multiplicative_carriers must not substitute global carrier into load-reachable function
#[test]
fn a5_008_multiplicative_carriers_load_order() {
    let src = r#"
scale = property.getNumber("s")
local function calc()
    local a = property.getNumber("a")
    return a * math.pi * scale + a * math.pi * scale + a * math.pi * scale + a * math.pi * scale
end
local r = calc()
tau = math.pi * scale
function onTick()
    output.setNumber(1, r + tau + calc())
end
"#;
    let mut init = HostState::default();
    init.prop_num.insert("s".to_string(), 3.0);
    init.prop_num.insert("a".to_string(), 16.5);

    let expected = run_callbacks(src, init.clone(), true, false);
    for opts in [safe_exact_opts(), CompileOptions::default()] {
        let res = compile_code(src, &opts).expect("compile ok");
        let got = run_callbacks(&res.code, init.clone(), true, false);
        assert_eq!(got.out_num.len(), expected.out_num.len());
        assert!(
            (got.out_num[0].1 - expected.out_num[0].1).abs() < 1e-6,
            "minified: {}",
            res.code
        );
    }
}

// A5-009: interval_shifting must not flip boolean on math.huge or i64 wraparound
#[test]
fn a5_009_interval_shifting_huge_and_i64_wrap() {
    let src = r#"
local function inBox(a, b, c, d, e, x, w)
    return a + b + c + d + e >= x and a + b + c + d + e <= x + w
end
function onTick()
    local u = input.getNumber(1)
    local r1 = inBox(-9223372036854775800, 0, 0, 0, 0, 9223372036854775800, 100)
    local r2 = inBox(math.huge, 0, 0, 0, 0, math.huge, 100)
    local r3 = inBox(u, 1, 2, 3, 4, 0, 100)
    local r4 = inBox(u + 1, 2, 3, 4, 5, 1, 50)
    local r5 = inBox(u + 2, 3, 4, 5, 6, 2, 40)
    local r6 = inBox(u + 3, 4, 5, 6, 7, 3, 30)
    output.setBool(1, r1)
    output.setBool(2, r2)
    output.setBool(3, r3 and r4 and r5 and r6)
end
"#;
    let mut init = HostState::default();
    init.in_num.insert(1, 50.0);

    let expected = run_callbacks(src, init.clone(), true, false);
    assert_eq!(expected.out_bool, vec![(1, false), (2, true), (3, false)]);
    for opts in [safe_exact_opts(), CompileOptions::default()] {
        let res = compile_code(src, &opts).expect("compile ok");
        let got = run_callbacks(&res.code, init.clone(), true, false);
        assert_eq!(got.out_bool, expected.out_bool, "minified: {}", res.code);
    }
}

// R1-01, R1-02, R1-03: scratch_coalescing must respect intervening side effects,
// allocating expression identity (tables/closures), and repeated parallel targets.
#[test]
fn r1_01_02_03_scratch_coalescing_soundness() {
    // R1-01: intervening side effect mutating expression between duplicates
    let src_side_effect = r#"
local x = 10
local function bump()
    x = x + 10
    return 0
end
local function sink(a, b, c)
    output.setNumber(1, a)
    output.setNumber(2, c)
end
function onTick()
    x = input.getNumber(1)
    sink(x + 100, bump(), x + 100)
end
"#;
    let mut init = HostState::default();
    init.in_num.insert(1, 10.0);
    let expected = run_callbacks(src_side_effect, init.clone(), true, false);
    assert_eq!(expected.out_num, vec![(1, 110.0), (2, 120.0)]);
    for opts in [safe_exact_opts(), CompileOptions::default()] {
        let res = compile_code(src_side_effect, &opts).expect("compile ok");
        let got = run_callbacks(&res.code, init.clone(), true, false);
        assert_eq!(
            got.out_num, expected.out_num,
            "R1-01 minified: {}",
            res.code
        );
    }

    // R1-02: distinct table / closure allocations must preserve object identity
    let src_alloc = r#"
local function check(a, b, c, d)
    output.setBool(1, a == b)
    output.setBool(2, c == d)
end
function onTick()
    check({1, 2, 3}, {1, 2, 3}, function() return 1 end, function() return 1 end)
end
"#;
    let expected_alloc = run_callbacks(src_alloc, HostState::default(), true, false);
    assert_eq!(expected_alloc.out_bool, vec![(1, false), (2, false)]);
    for opts in [safe_exact_opts(), CompileOptions::default()] {
        let res = compile_code(src_alloc, &opts).expect("compile ok");
        let got = run_callbacks(&res.code, HostState::default(), true, false);
        assert_eq!(
            got.out_bool, expected_alloc.out_bool,
            "R1-02 minified: {}",
            res.code
        );
    }

    // R1-03: repeated targets in parallel assignment
    let src_dup_target = r#"
function onTick()
    local a = input.getNumber(1)
    local b = input.getNumber(2)
    a, a = b + 100, b + 100
    output.setNumber(1, a)
end
"#;
    let mut init3 = HostState::default();
    init3.in_num.insert(1, 5.0);
    init3.in_num.insert(2, 7.0);
    let expected3 = run_callbacks(src_dup_target, init3.clone(), true, false);
    for opts in [safe_exact_opts(), CompileOptions::default()] {
        let res = compile_code(src_dup_target, &opts).expect("compile ok");
        let got = run_callbacks(&res.code, init3.clone(), true, false);
        assert_eq!(
            got.out_num, expected3.out_num,
            "R1-03 minified: {}",
            res.code
        );
    }
}
