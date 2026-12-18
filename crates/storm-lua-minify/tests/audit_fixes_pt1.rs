//! Differential regression tests for SLE v0.5.1 audit fixes (Minify Part 1: A4-001..A4-015).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use mlua::{Lua, Value};
use storm_lua_minify::{compile_code, CompileMode, CompileOptions, NumericMode};

#[derive(Debug, PartialEq)]
enum EvalResult {
    Ok(Val),
    Err,
}

#[derive(Debug, PartialEq)]
enum Val {
    Nil,
    Bool(bool),
    Int(i64),
    Float(u64), // IEEE 754 bit pattern (preserves -0.0 vs +0.0 and inf/-inf)
    Str(Vec<u8>),
    Table(Vec<(Val, Val)>),
}

fn to_val(v: Value) -> Val {
    match v {
        Value::Nil => Val::Nil,
        Value::Boolean(b) => Val::Bool(b),
        Value::Integer(i) => Val::Int(i),
        Value::Number(f) => Val::Float(if f.is_nan() {
            f64::NAN.to_bits()
        } else {
            f.to_bits()
        }),
        Value::String(s) => Val::Str(s.as_bytes().to_vec()),
        Value::Table(t) => {
            let mut entries = Vec::new();
            for pair in t.pairs::<Value, Value>() {
                let (k, v) = pair.expect("table pair");
                entries.push((to_val(k), to_val(v)));
            }
            entries.sort_by(|a, b| format!("{:?}", a.0).cmp(&format!("{:?}", b.0)));
            Val::Table(entries)
        }
        other => panic!("unexpected Lua return value: {other:?}"),
    }
}

fn eval_lua(code: &str) -> EvalResult {
    let lua = Lua::new();
    match lua.load(code).eval::<Value>() {
        Ok(v) => EvalResult::Ok(to_val(v)),
        Err(_) => EvalResult::Err,
    }
}

fn assert_semantic_equivalence(name: &str, source: &str) {
    let expected = eval_lua(source);
    for (mode_label, mode, numeric_mode) in [
        (
            "Smallest/Tolerant",
            CompileMode::Smallest,
            NumericMode::Tolerant,
        ),
        ("Safe/Exact", CompileMode::Safe, NumericMode::Exact),
    ] {
        let options = CompileOptions {
            mode,
            numeric_mode,
            ..Default::default()
        };
        let compiled = compile_code(source, &options)
            .unwrap_or_else(|e| panic!("[{name}] ({mode_label}) compile_code failed: {e:?}"));
        let actual = eval_lua(&compiled.code);
        assert_eq!(
            actual, expected,
            "[{name}] ({mode_label}) semantic mismatch!\nOriginal:\n{source}\nMinified:\n{}",
            compiled.code
        );
    }
}

#[test]
fn a4_001_specialize_constant_args_multivalue_promotion() {
    assert_semantic_equivalence(
        "A4-001",
        r#"
local function pair() return 10, 20 end
local function f(aa, bb, cc) return {aa, bb, cc} end
local r1 = f(pair(), 2)
local r2 = f(1, 2, 3)
return {r1[1], r1[2], r1[3], r2[1], r2[2], r2[3]}
"#,
    );
}

#[test]
fn a4_002_inline_expression_closure_capture_effectful_arg() {
    assert_semantic_equivalence(
        "A4-002",
        r#"
local x = 0
local function bump() x = x + 1; return x end
local function make(v) return function() return v end end
local fn = make(bump())
return {x, fn(), fn(), x}
"#,
    );
}

#[test]
fn a4_003_inline_expression_multivalue_return_position() {
    assert_semantic_equivalence(
        "A4-003",
        r#"
local function pair() return 10, 20 end
local function id(x) return x end
local a1, b1 = id(pair())
local a2, b2 = id(pair())
return {a1, b1, a2, b2}
"#,
    );
}

#[test]
fn a4_004_inline_expression_short_circuit_effectful_arg() {
    assert_semantic_equivalence(
        "A4-004",
        r#"
local x = 0
local function bump() x = x + 1; return x end
local function run(c)
  local function g(a) return c and a or 99 end
  local r1 = g(bump())
  local r2 = g(bump())
  return {r1, r2, x}
end
return run(false)
"#,
    );
}

#[test]
fn a4_005_inline_expression_unused_effectful_arg() {
    assert_semantic_equivalence(
        "A4-005",
        r#"
local x = 0
local function ignore(a) return 1 end
local function bump() x = x + 1; return x end
local r1 = ignore(bump())
local r2 = ignore(bump())
return {r1, r2, x}
"#,
    );
}

#[test]
fn a4_006_tail_assign_bare_return() {
    assert_semantic_equivalence(
        "A4-006",
        r#"
local function f() local t = 1; return end
local a = 5
a = f()
return a
"#,
    );
}

#[test]
fn a4_007_inline_single_use_locals_sibling_mutation() {
    assert_semantic_equivalence(
        "A4-007",
        r#"
local function run(x)
  local function bump() x = 10; return 2 end
  local a, b = x, bump()
  local c = a
  return {b, c, x}
end
return run(1)
"#,
    );
}

#[test]
fn a4_008_omit_arguments_multivalue_promotion() {
    assert_semantic_equivalence(
        "A4-008",
        r#"
local function pair() return 10, 20 end
local function f(a, b) if b then return a + b else return a end end
return {f(pair(), false), f(1, 5)}
"#,
    );
}

#[test]
fn a4_009_omit_arguments_reassigned_function() {
    assert_semantic_equivalence(
        "A4-009",
        r#"
local function f(a, b) if b then return a + 1 else return a end end
local function swap(c)
  if c then f = function(a, b) return b == false and 100 or 200 end end
end
swap(true)
return f(1, false)
"#,
    );
}

#[test]
fn a4_010_final_stores_repeated_target_parallel_assign() {
    assert_semantic_equivalence(
        "A4-010",
        r#"
local function run(x) x, x = x, 2; return x end
return run(10)
"#,
    );
}

#[test]
fn a4_011_conditionals_same_fn_multivalue_final_arg() {
    assert_semantic_equivalence(
        "A4-011",
        r#"
local function p() return 10, 20 end
local out = 0
local function f(a, b) out = out + (a or 0) + (b or 0) end
local function run(c) if c then f(1) else f(p()) end end
run(false); run(true)
return out
"#,
    );
}

#[test]
fn a4_012_conditionals_known_callable_reassigned_falsy() {
    assert_semantic_equivalence(
        "A4-012",
        r#"
local out = 0
local function f(x) out = out + x; out = out + 1 end
local function g(x) out = out + x * 10; out = out + 2 end
g(0)
local function run(c, kill)
  if kill then f = false end
  if c then f(1) else g(1) end
end
run(false, false); run(true, true)
return out
"#,
    );
}

#[test]
fn a4_013_conditionals_definitely_truthy_one_arg_math_min() {
    assert_semantic_equivalence(
        "A4-013",
        r#"
local function run(c, y)
  local x
  if c then x = math.min(y) else x = 1 end
  return x
end
return {run(true, false), run(false, 5)}
"#,
    );
}

#[test]
fn a4_014_captured_use_live_outside_if_and_loop() {
    assert_semantic_equivalence(
        "A4-014-if",
        r#"
local t = {10, true}
local val = t[1]; local cond = t[2]
local saved, other, res = 0, 0, 0
if cond then saved = val; other = 1; res = saved end
return {saved, other, res}
"#,
    );
    assert_semantic_equivalence(
        "A4-014-loop",
        r#"
local t = {10, 20, 30}
local saved, other, res, sum = 0, 0, 0, 0
for i = 1, #t do
  local val = t[i]
  sum = sum + saved
  saved = val; other = i; res = saved
end
return {sum, saved, other, res}
"#,
    );
}

#[test]
fn a4_015_literal_folding_unsound_arithmetic_and_unary() {
    assert_semantic_equivalence(
        "A4-015-float-precision",
        r#"
local x = 1 << 60
return x + (-1.0) == x
"#,
    );
    assert_semantic_equivalence(
        "A4-015-float-subtype",
        r#"
local x = 1
local r = x + (-2.0)
return math.type(r)
"#,
    );
    assert_semantic_equivalence(
        "A4-015-float-product-subtype",
        r#"
local x = 1
local y = 3
local r = x + (-2.0) * y
return math.type(r)
"#,
    );
    assert_semantic_equivalence(
        "A4-015-zero-float-sub",
        r#"
local x = 5
return math.type(0.0 - x)
"#,
    );
    assert_semantic_equivalence(
        "A4-015-zero-sub-signed-zero",
        r#"
local x = 0.0
return 1 / (0 - x)
"#,
    );
    assert_semantic_equivalence(
        "A4-015-double-neg-string-coercion",
        r#"
local t = {"5"}
local s = t[1]
return type(- -s)
"#,
    );
    assert_semantic_equivalence(
        "A4-015-double-neg-nil-error",
        r#"
local t = {nil}
local s = t[1]
return - -s
"#,
    );
    assert_semantic_equivalence(
        "A4-015-double-neg-multivalue",
        r#"
local function p() return 1, 2 end
local a, b = - -p()
return {a, b}
"#,
    );
}
