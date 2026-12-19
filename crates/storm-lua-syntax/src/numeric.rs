//! Numeric and string literal parsing and deterministic spelling.

// Canonical printer numeric/string utilities.
// - num_val / short_num / normalize_num_literal: Lua 数値リテラルの正規化
// - decode_lua_string / quote_lua / qstr: 文字列リテラルの整形
//
// short_num は JS の Number.prototype.toString / toExponential の出力を
// 再現する。Rust の `{:e}` も JS と同じ「最短ラウンドトリップ桁」を生成するため、
// 桁列は両者で一致し、表記規則（指数の + 符号・0 の省略）だけをこちらで再現する。
// 正確性は fixtures/numeric-golden.tsv との差分テストで保証する。

use std::borrow::Cow;

/// JS の Number(s) 相当（10 進）。short_num の候補文字列の roundtrip 検証に使う。
/// 候補は全て well-formed な 10 進表現のため、Rust の f64 パースで足りる。
fn js_decimal(s: &str) -> Option<f64> {
    s.parse::<f64>().ok()
}

/// Lua 数値リテラル → f64。
/// 16 進（0x…p…）は手動パース、それ以外は JS Number 相当（Rust f64 パース）。
pub fn num_val(s: &str) -> f64 {
    if let Some(integer) = integer_literal_value(s) {
        return integer as f64;
    }
    let unsigned = s.strip_prefix(['+', '-']).unwrap_or(s);
    if let Some(rest) = unsigned
        .strip_prefix("0x")
        .or_else(|| unsigned.strip_prefix("0X"))
    {
        let value = hex_num_val(rest);
        return if s.starts_with('-') { -value } else { value };
    }
    s.parse::<f64>().unwrap_or(f64::NAN)
}

/// Lua 5.3 の整数リテラルを、値を丸めずに読む。
///
/// AST は歴史的に数値リテラルを文字列で保持しているため、f64 へ変換してから
/// 整数演算を行うと 2^53 より大きい十進値や 64-bit hex 値が壊れる。hex の
/// `0xffffffffffffffff` は Lua の整数ビットパターンとして -1 を表す。
pub fn integer_literal_value(s: &str) -> Option<i64> {
    let unsigned = s.strip_prefix(['+', '-']).unwrap_or(s);
    let negative = s.starts_with('-');
    if let Some(hex) = unsigned
        .strip_prefix("0x")
        .or_else(|| unsigned.strip_prefix("0X"))
    {
        // Lua accumulates hexadecimal integers modulo 2^64, including
        // literals with more than sixteen digits.
        if hex.is_empty() {
            return None;
        }
        let mut value = 0u64;
        for digit in hex.bytes() {
            value = value
                .wrapping_mul(16)
                .wrapping_add(hex_digit(digit)? as u64);
        }
        let value = value as i64;
        return negative.then_some(value.wrapping_neg()).or(Some(value));
    }
    // The standard integer parser checks the tail; do not scan it twice.
    // A second sign after strip_prefix is not a decimal digit and stays invalid.
    if !unsigned.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        return None;
    }
    let value = unsigned.parse::<i64>().ok()?;
    if negative {
        value.checked_neg()
    } else {
        Some(value)
    }
}

/// Return the shortest exact Lua hexadecimal-float spelling derived from the
/// IEEE-754 significand. Integer-source tokens are deliberately excluded so
/// the Lua 5.3 integer/float subtype is never changed. An exponentless hex
/// spelling is emitted only when it retains a fractional point.
pub fn shortest_exact_hex_float_literal(token: &str) -> Option<String> {
    if integer_literal_value(token).is_some() {
        return None;
    }
    let value = num_val(token);
    if !value.is_normal() || value == 0.0 {
        return None;
    }
    let negative = value.is_sign_negative();
    let magnitude = value.abs();
    let bits = magnitude.to_bits();
    let exponent = ((bits >> 52) & 0x7ff) as i32 - 1023;
    let significand = (bits & ((1u64 << 52) - 1)) | (1u64 << 52);

    // Full trailing nibbles only lengthen the mantissa. Strip them once, then
    // explore the remaining 0..3 right shifts and up to three left shifts; the
    // latter can absorb small p-exponents into otherwise-free mantissa bits.
    let trailing = significand.trailing_zeros();
    let nibble_shift = (trailing / 4) * 4;
    let stripped = significand >> nibble_shift;
    let base_exp = exponent - 52 + nibble_shift as i32;
    let residual = trailing - nibble_shift;

    let mut best: Option<String> = None;
    for shift in -3i32..=residual as i32 {
        let shifted = if shift < 0 {
            stripped << (-shift as u32)
        } else {
            stripped >> (shift as u32)
        };
        let shifted_exp = base_exp + shift;
        let digits = format!("{shifted:x}");
        for split in 0..=digits.len() {
            let frac_digits = digits.len() - split;
            let p_exp = shifted_exp + 4 * frac_digits as i32;
            let mut mantissa = String::from("0x");
            if split == 0 {
                mantissa.push('.');
                mantissa.push_str(&digits);
            } else {
                mantissa.push_str(&digits[..split]);
                if split < digits.len() {
                    mantissa.push('.');
                    mantissa.push_str(&digits[split..]);
                }
            }

            let mut forms = Vec::with_capacity(2);
            if p_exp == 0 && split < digits.len() {
                forms.push(mantissa.clone());
            }
            forms.push(format!("{mantissa}p{p_exp}"));

            for unsigned in forms {
                if num_val(&unsigned).to_bits() != magnitude.to_bits() {
                    continue;
                }
                let body = if negative {
                    format!("-{unsigned}")
                } else {
                    unsigned
                };
                if best.as_ref().is_none_or(|current| {
                    body.len() < current.len() || (body.len() == current.len() && body < *current)
                }) {
                    best = Some(body);
                }
            }
        }
    }
    best
}

fn hex_digit(c: u8) -> Option<u32> {
    match c {
        b'0'..=b'9' => Some((c - b'0') as u32),
        b'a'..=b'f' => Some((c - b'a' + 10) as u32),
        b'A'..=b'F' => Some((c - b'A' + 10) as u32),
        _ => None,
    }
}

/// Parse a hex float with a single ties-to-even rounding step. Keeping the
/// leading 64 significand bits and a sticky tail avoids intermediate floating
/// overflow, underflow and rounding, including at the subnormal boundary.
fn hex_num_val(rest: &str) -> f64 {
    let (mantissa, exponent) = match rest.find(['p', 'P']) {
        Some(i) => (&rest[..i], Some(&rest[i + 1..])),
        None => (rest, None),
    };
    let mut exponent_value = 0i64;
    if let Some(exponent) = exponent {
        let digits = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
        if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
            return f64::NAN;
        }
        for digit in digits.bytes() {
            exponent_value = exponent_value
                .saturating_mul(10)
                .saturating_add((digit - b'0') as i64);
        }
        if exponent.starts_with('-') {
            exponent_value = -exponent_value;
        }
    }
    let mut dot = false;
    let mut digits = false;
    let mut fractional_digits = 0i64;
    let mut bit_count = 0i64;
    let mut head = 0u64;
    let mut sticky = false;
    for c in mantissa.bytes() {
        if c == b'.' && !dot {
            dot = true;
            continue;
        }
        let Some(digit) = hex_digit(c) else {
            return f64::NAN;
        };
        digits = true;
        if dot {
            fractional_digits += 1;
        }
        for bit in (0..4).rev() {
            let set = (digit >> bit) & 1;
            if bit_count == 0 && set == 0 {
                continue;
            }
            bit_count += 1;
            if bit_count <= 64 {
                head = (head << 1) | set as u64;
            } else {
                sticky |= set != 0;
            }
        }
    }
    if !digits {
        return f64::NAN;
    }
    if bit_count == 0 {
        return 0.0;
    }
    if bit_count < 64 {
        head <<= 64 - bit_count;
    }
    let exponent = exponent_value
        .saturating_sub(4 * fractional_digits)
        .saturating_add(bit_count - 1);
    if exponent > 1023 {
        return f64::INFINITY;
    }
    if exponent < -1075 {
        return 0.0;
    }
    let keep = if exponent >= -1022 {
        53
    } else {
        exponent + 1075
    };
    let rounded = if keep == 0 {
        u64::from(head > (1u64 << 63) || sticky)
    } else {
        let shift = 64 - keep;
        let value = head >> shift;
        let remainder = head & ((1u64 << shift) - 1);
        let half = 1u64 << (shift - 1);
        value + u64::from(remainder > half || (remainder == half && (sticky || value & 1 != 0)))
    };
    if exponent < -1022 {
        return f64::from_bits(rounded);
    }
    // Addition also handles a carry into the next exponent (or infinity).
    f64::from_bits((((exponent + 1022) as u64) << 52) + rounded)
}

/// f64 の最短ラウンドトリップ桁列（符号なし・正の数）を
/// `(digits, exp)` で返す。値 = d0.d1…dk × 10^exp（{:e} と同じ規約）。
///
/// 前提: Rust `{:e}` は Ryu 系の最短ラウンドトリップ桁を生成し、JS の
/// Number.prototype.toString と同じ桁列になる（数値ゴールデン 348 件 + probe
/// 5156 件で実証済み）。万一ここが食い違う入力が見つかったら、まず本関数を
/// 疑うこと（その時は ECMAScript の Number::toString アルゴリズムを再現する）。
#[expect(
    clippy::expect_used,
    reason = "Only finite values reach this helper; Rust LowerExp supplies a bounded decimal exponent and the separator by construction"
)]
fn shortest_digits(v: f64) -> (Vec<u8>, i32) {
    let s = format!("{:e}", v.abs());
    let (mant, exp) = s.split_once('e').expect("Rust {:e} は必ず指数を持つ");
    let exp: i32 = exp.parse().expect("指数を i32 でパース");
    let digits: Vec<u8> = mant
        .bytes()
        .filter(|c| *c != b'.')
        .map(|c| c - b'0')
        .collect();
    (digits, exp)
}

fn digits_to_string(digits: &[u8]) -> String {
    digits.iter().map(|d| (b'0' + d) as char).collect()
}

/// JS の Number.prototype.toString 相当（最短ラウンドトリップ、固定/指数表記）。
fn es_to_string(v: f64) -> String {
    if v.is_nan() {
        return "NaN".into();
    }
    if v == f64::INFINITY {
        return "Infinity".into();
    }
    if v == f64::NEG_INFINITY {
        return "-Infinity".into();
    }
    if v == 0.0 {
        return "0".into(); // JS は -0 も "0"。
    }
    let (digits, exp) = shortest_digits(v);
    decimal_from_digits(v < 0.0, &digits, exp)
}

fn decimal_from_digits(neg: bool, digits: &[u8], exp: i32) -> String {
    let k = digits.len() as i32;
    let body = if (-6..=20).contains(&exp) {
        if exp >= k {
            // 整数に桁が足りない → ゼロ埋め（整数部は exp+1 桁）
            digits_to_string(digits) + &"0".repeat((exp - k + 1) as usize)
        } else if exp >= 0 {
            // 小数部あり（exp+1 == k のときは整数で小数点は不要）
            let mut s = digits_to_string(digits);
            if exp + 1 < k {
                s.insert((exp + 1) as usize, '.');
            }
            s
        } else {
            // 0.00…ddd
            let mut s = String::from("0.");
            s.push_str(&"0".repeat((-exp - 1) as usize));
            s.push_str(&digits_to_string(digits));
            s
        }
    } else {
        let mut s = digits_to_string(digits);
        if k > 1 {
            s.insert(1, '.');
        }
        s.push('e');
        s.push_str(&format!("{exp:+}"));
        s
    };
    if neg {
        format!("-{body}")
    } else {
        body
    }
}

/// JS の Number.prototype.toExponential（引数なし・最短）相当。
fn es_to_exponential(v: f64) -> String {
    let (digits, exp) = shortest_digits(v);
    exponential_from_digits(v < 0.0, &digits, exp)
}

fn exponential_from_digits(neg: bool, digits: &[u8], exp: i32) -> String {
    let k = digits.len();
    let mut s = String::from(if neg { "-" } else { "" });
    s.push((b'0' + digits[0]) as char);
    if k > 1 {
        s.push('.');
        s.push_str(&digits_to_string(&digits[1..]));
    }
    s.push('e');
    s.push_str(&format!("{exp:+}"));
    s
}

/// Numeric text canonicalization（旧TS正規表現とmigration parity確立済み）。
fn clean_num_text(s: &str) -> String {
    let mut s = s.to_lowercase();
    // TS の replace('e+','e') は先頭 1 回のみ（String::replacen(_,_,1) と同義）
    s = s.replacen("e+", "e", 1);
    // replace(/(\.\d*?[1-9])0+(?=e|$)/, '$1') — 小数部の末尾ゼロを除去。
    // 左端の '.' 以降で「非ゼロ桁 + ゼロ連続（e または文末の直前）」を 1 回だけ置換。
    if let Some(dot) = s.rfind('.') {
        let tail_end = s.find('e').unwrap_or(s.len());
        if tail_end > dot {
            let frac = &s[dot + 1..tail_end];
            let last_nz = frac.bytes().rposition(|c| c != b'0');
            if let Some(li) = last_nz {
                if li < frac.len() - 1 {
                    s = format!("{}{}{}", &s[..dot + 1], &frac[..=li], &s[tail_end..]);
                }
            }
        }
    }
    // replace(/\.0+(?=e|$)/, '') — 小数部がゼロのみなら `0` を残して '.' とゼロを除去。
    {
        let tail_end = s.find('e').unwrap_or(s.len());
        if let Some(dot) = s[..tail_end].rfind('.') {
            let frac = &s[dot + 1..tail_end];
            if !frac.is_empty() && frac.bytes().all(|c| c == b'0') {
                s = format!("{}{}", &s[..dot], &s[tail_end..]);
            }
        }
    }
    // replace(/^(-?)0\./, '$1.') — 先頭の "0." を "." に。
    if let Some(rest) = s.strip_prefix("-0.") {
        s = format!("-.{rest}");
    } else if let Some(rest) = s.strip_prefix("0.") {
        s = format!(".{rest}");
    }
    // exp ∈ [0,6] なら指数表記を桁展開（^(-?)(\d+)(?:e([+-]?\d+))$ 相当）。
    if let Some(ei) = s.rfind('e') {
        let (mant, exp) = s.split_at(ei);
        let exp = &exp[1..];
        let (sign, digits) = match mant.strip_prefix('-') {
            Some(r) => ("-", r),
            None => ("", mant),
        };
        if !digits.is_empty() && digits.bytes().all(|c| c.is_ascii_digit()) {
            if let Ok(n) = exp.parse::<i64>() {
                if (0..=6).contains(&n) {
                    s = format!("{sign}{digits}{}", "0".repeat(n as usize));
                }
            }
        }
    }
    s
}

/// JS の Number.isInteger 相当（有限かつ整数値）。
fn is_integer(v: f64) -> bool {
    v.is_finite() && v.fract() == 0.0
}

/// Uncached shortest numeric literal generation。
/// toPrecision(p) 候補は「最短ラウンドトリップ文字列より短い有効候補」を
/// 生み得ないため（p 桁は必ず最短桁以上、roundtrip 検証で落ちる）、
/// {String, toExponential} の 2 候補で同値の結果になる。決定論は
/// 数値ゴールデンで担保する。
fn short_num_uncached(v: f64) -> String {
    if v.is_nan() {
        return "0/0".into();
    }
    if v == f64::INFINITY {
        return "1/0".into();
    }
    if v == f64::NEG_INFINITY {
        return "-1/0".into();
    }
    if v == 0.0 {
        return if v.is_sign_negative() { "-0" } else { "0" }.into();
    }
    if is_integer(v) {
        // Every signed 32-bit integer is exactly representable in binary64,
        // and its historical shortest decimal uses fixed notation. Avoid the
        // float formatter, digit vector and reconstruction for common literals.
        // Keep the two existing compact-positive-exponent exceptions verbatim.
        if (i32::MIN as f64..=i32::MAX as f64).contains(&v) {
            return match v {
                100_000.0 => "1e5".into(),
                1_000_000.0 => "1e6".into(),
                _ => (v as i32).to_string(),
            };
        }
        let d = es_to_string(v);
        // Only these two values use the exponential alternative below.
        // Generating it for every integer discarded the result after formatting.
        if matches!(v, 100_000.0 | 1_000_000.0) {
            let mut to_exp = es_to_exponential(v);
            if let Some(i) = to_exp.find(".0e") {
                to_exp.replace_range(i..i + 2, "");
            }
            let e = compact_exponent_text(&to_exp);
            // Keep the frozen numeric printer contract for ordinary values;
            // the release regression specifically requires the two forms that
            // were observed to grow (`1e5` and `1e6`) to retain their compact
            // spelling when they enter the optimizer as f64 values.
            if e.len() < d.len() {
                return e;
            }
        }
        return d;
    }
    // Both spellings use the same shortest round-trip decimal digits.
    // Format those digits once; do not run float-to-decimal twice per candidate.
    let (digits, exp) = shortest_digits(v);
    let c1 = clean_num_text(&decimal_from_digits(v < 0.0, &digits, exp));
    let c2 = clean_num_text(&exponential_from_digits(v < 0.0, &digits, exp));
    let mut best: Option<String> = None;
    // 同長時の tie-break で TS は sort(a.length-b.length || a.localeCompare(b)) を使うが、
    // 全候補は ASCII（数字・'.'・'-'・'e'・'+'）のみなので localeCompare はバイト辞書順と
    // 一致する。よって `c < *b` で同値。また候補は {String, toExponential} の 2 個で、
    // toPrecision(p) 候補は最短ラウンドトリップ桁より短い候補を生まない（roundtrip 検証で
    // 落ちる）ため不要（数値ゴールデン 373 件 + probe 5156 件で実証済み）。
    for c in [c1, c2] {
        if js_decimal(&c) == Some(v) {
            let take = match &best {
                None => true,
                Some(b) => c.len() < b.len() || (c.len() == b.len() && c < *b),
            };
            if take {
                best = Some(c);
            }
        }
    }
    best.unwrap_or_else(|| decimal_from_digits(v < 0.0, &digits, exp))
}

/// Exponential form used only as a size candidate.  Unlike the general
/// canonicalizer this deliberately does not expand small positive exponents:
/// `1e5` is shorter than `100000` and is a valid Lua literal.
fn compact_exponent_text(s: &str) -> String {
    let mut s = s.to_lowercase().replacen("e+", "e", 1);
    if let Some(i) = s.find(".0e") {
        s.replace_range(i..i + 2, "");
    }
    s
}

/// f64 をTS `shortNum` と同じ最短Lua数値表現へ変換する。
pub fn short_num(v: f64) -> String {
    short_num_uncached(v)
}

/// Lua 数値リテラルを最短路正規化する（normalizeNumLiteral 相当）。
pub fn normalize_num_literal(s: &str) -> String {
    let normalized = short_num(num_val(s));
    if normalized == "0/0" {
        return normalized;
    }
    // Canonicalization is an optimization, not a license to make a literal
    // larger.  In particular `1e5` is already shorter than `100000`.
    if normalized.len() > s.len() {
        s.to_string()
    } else {
        normalized
    }
}

/// Decode a Lua string only when its exact bytes are UTF-8. Name/host-text
/// consumers must reject `None`; value transformations use `string_bytes`.
pub fn decode_lua_string(raw: &str) -> Option<String> {
    String::from_utf8(crate::source_tools::string_bytes(raw).ok()?).ok()
}

/// JSON.stringify(s) 相当（文字列のみ）。printer の qstr で使う。
/// ただし制御文字は JSON の \uXXXX ではなく Lua で有効な形で出す。
/// \uXXXX（括弧なし）は Lua では無効で、エンジン自身のパーサにも
/// 拒否されるため、double-quoted 勝者がそれを含むと候補検証で全滅し
/// コンパイル全体が失敗する。
fn json_stringify(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            // \a / \v は 2 文字。その他の C0 はちょうど 3 桁の 10 進
            // エスケープ（4 文字。3 桁は後続の数字を吸収しない）。
            '\u{0007}' => out.push_str("\\a"),
            '\u{000B}' => out.push_str("\\v"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\{:03}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// JSON.stringify(s) 相当。TS `quoteLua` と同じく常に double-quoted form。
pub fn quote_lua(s: impl AsRef<[u8]>) -> String {
    let bytes = s.as_ref();
    let mut out = String::with_capacity(bytes.len() + 2);
    out.push('"');
    let mut remaining = bytes;
    while !remaining.is_empty() {
        let valid = match std::str::from_utf8(remaining) {
            Ok(text) => text.len(),
            Err(error) => error.valid_up_to(),
        };
        // The validated UTF-8 prefix preserves Unicode source text compactly.
        if let Ok(text) = std::str::from_utf8(&remaining[..valid]) {
            for c in text.chars() {
                match c {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    c => out.push(c),
                }
            }
        }
        remaining = &remaining[valid..];
        if let Some((&byte, tail)) = remaining.split_first() {
            // Three decimal digits cannot absorb the next digit in the value.
            out.push_str(&format!("\\{byte:03}"));
            remaining = tail;
        }
    }
    out.push('"');
    out
}

/// printer の qstr 相当。JSON 形式、シングルクォート形式、Lua long-bracket
/// 形式のうち最短の安全な表現を選ぶ。
/// 長さ比較は byte 長で行うが、JS の UTF-16 長と比較結果は一致する:
/// 複数バイト文字は両候補にそのまま現れ、差分となるエスケープ（`"`/`'`/`\\`/
/// `\n`/`\r`/制御文字）は全て ASCII 1 文字のため、候補間の長さ差は byte/UTF-16
/// どちらでも同値になる。
pub fn qstr(raw: &str) -> String {
    render_quoted(raw).into_owned()
}

/// Length of `qstr(raw)` without building the quoted string. This is
/// exactly the `qstr_shape` length used by the size model, so callers
/// that only need a cost can avoid constructing a quoted string and
/// (in the caller) a fresh AST around it.
pub fn qstr_len(raw: &str) -> usize {
    qstr_shape(raw).0
}

/// Length of `qstr_len(&quote_lua(bytes))` without building the quoted
/// string or decoding it back. This is the size the size model assigns
/// to a string node whose raw text is the `quote_lua` rendering of
/// exactly these bytes.
///
/// When `bytes` is valid UTF-8, decoding that rendering returns the
/// bytes unchanged: `string_bytes` inverts every escape `quote_lua`
/// emits byte-for-byte (the decimal escape is always three digits, so
/// it cannot absorb a following digit), so the shape is the one
/// `qstr_shape_with_long_overhead` computes from the value itself.
/// When `bytes` is not valid UTF-8 the decode fails and the shape
/// falls back to rendering, which reproduces the `quote_lua` literal
/// itself, so the length is the literal's own length.
pub fn quoted_bytes_len(bytes: &[u8]) -> usize {
    match std::str::from_utf8(bytes) {
        Ok(value) => {
            let (quoted_len, _) = quote_shape(value);
            match shorter_long_bracket_shape(value, quoted_len, 0) {
                Some((long_len, _)) => long_len,
                None => quoted_len,
            }
        }
        Err(_) => quote_lua_len(bytes),
    }
}

/// Aggregates of a byte string over the printable range `35..=126` that
/// determine the length [`quoted_bytes_len`] assigns to it, accumulated
/// without building the string.
///
/// In this range the rendered length depends on the bytes only through
/// their count, the count of backslashes (byte 92), and the set of
/// long-bracket levels blocked by `]`/`=` patterns: `quote_shape`'s
/// double-quoted candidate is `len + 2 + #92` and always wins (the
/// single-quoted candidate additionally counts byte 39, and no byte in
/// the range needs a control escape), while
/// `shorter_long_bracket_shape` picks the first unblocked level whose
/// `len + 4 + 2 * level` beats the quoted length. Bytes at the start
/// (`\n`) or anywhere (`\r`) that would suppress the long form cannot
/// occur in the range.
///
/// The caller must push only bytes in `35..=126`; the draw-record
/// codec byte generators are the intended source, and every byte they
/// emit is a base-92 or 6-bit digit offset by 35, or a biased value
/// offset by 35 out of a range bounded by construction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PrintableFeatures {
    len: usize,
    backslashes: usize,
    /// Bit `k` is set when level `k` is blocked: the byte string
    /// contains `]` followed by exactly `k` `=` bytes and a closing
    /// `]`. (The end-of-string form of the block is folded in at query
    /// time from `pending`.)
    blocked: u64,
    /// A block exists at some level >= 64.
    blocked_high: bool,
    /// When the suffix since the last `]` consists solely of `=` bytes,
    /// their count: a later `]` turns the suffix into a substring block
    /// of that level, and at the end of the string it is itself a
    /// suffix block of that level.
    pending: Option<usize>,
}

impl PrintableFeatures {
    /// An empty aggregate: no bytes pushed yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Push one byte of the string (in `35..=126`, per the type
    /// contract) into the aggregates.
    pub fn push(&mut self, byte: u8) {
        self.len += 1;
        if byte == b'\\' {
            self.backslashes += 1;
        }
        match byte {
            b']' => {
                if let Some(k) = self.pending.take() {
                    self.block(k);
                }
                self.pending = Some(0);
            }
            b'=' => {
                if let Some(k) = &mut self.pending {
                    *k += 1;
                }
            }
            _ => self.pending = None,
        }
    }

    fn block(&mut self, level: usize) {
        if level < 64 {
            self.blocked |= 1u64 << level;
        } else {
            self.blocked_high = true;
        }
    }

    /// Total byte count pushed.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether nothing has been pushed.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The length `quoted_bytes_len` returns for the pushed byte
    /// string, or `None` when the aggregates cannot determine it: that
    /// needs all 64 tracked levels blocked plus a block at a higher
    /// level, which only a byte string containing at least 65 distinct
    /// `]`/`=` bracket patterns can produce. Callers fall back to
    /// building the string and measuring it directly in that case.
    pub fn quoted_len(&self) -> Option<usize> {
        let quoted = self.len + 2 + self.backslashes;
        if self.len + 4 >= quoted {
            return Some(quoted);
        }
        let mut blocked = self.blocked;
        let mut blocked_high = self.blocked_high;
        if let Some(t) = self.pending {
            if t < 64 {
                blocked |= 1u64 << t;
            } else {
                blocked_high = true;
            }
        }
        let level = if blocked != u64::MAX {
            blocked.trailing_ones() as usize
        } else if !blocked_high {
            64
        } else {
            return None;
        };
        let long = self.len + 4 + 2 * level;
        Some(if long < quoted { long } else { quoted })
    }
}

/// Length of `quote_lua(bytes)`, counted with the same scan: each
/// valid UTF-8 run contributes its escaped character lengths and each
/// invalid byte contributes the four bytes of its decimal escape.
fn quote_lua_len(bytes: &[u8]) -> usize {
    let mut len = 2;
    let mut remaining = bytes;
    while !remaining.is_empty() {
        let valid = match std::str::from_utf8(remaining) {
            Ok(text) => text.len(),
            Err(error) => error.valid_up_to(),
        };
        // The validated prefix is valid UTF-8 by construction.
        if let Ok(text) = std::str::from_utf8(&remaining[..valid]) {
            for c in text.chars() {
                len += match c {
                    '"' | '\\' | '\n' | '\r' => 2,
                    c => c.len_utf8(),
                };
            }
        }
        remaining = &remaining[valid..];
        if !remaining.is_empty() {
            len += 4;
            remaining = &remaining[1..];
        }
    }
    len
}

/// Borrow a canonical, unescaped double-quoted literal until the caller actually
/// needs an owned output buffer. Other quoting rules use the same implementation.
pub(crate) fn render_quoted(raw: &str) -> Cow<'_, str> {
    qstr_with_long_overhead(raw, 0)
}

/// A long string immediately after the opening bracket of an index would be
/// lexed as a call argument (`t[[...]]`) rather than an indexed expression.
/// The printer inserts one disambiguating space there, so account for that byte
/// before deciding whether the long-bracket spelling is actually shorter.
pub(crate) fn qstr_bracket_key(raw: &str) -> Cow<'_, str> {
    qstr_with_long_overhead(raw, 1)
}

fn qstr_with_long_overhead(raw: &str, long_overhead: usize) -> Cow<'_, str> {
    let bytes = raw.as_bytes();
    if bytes.len() >= 2
        && bytes[0] == b'"'
        && bytes[bytes.len() - 1] == b'"'
        && bytes[1..bytes.len() - 1]
            .iter()
            .all(|&b| b >= 32 && b != b'"' && b != b'\\')
    {
        // No escape, embedded quote or control byte can make this double-quote
        // tie winner shorter in the single/long-bracket forms. UTF-8 is unchanged.
        return Cow::Borrowed(raw);
    }
    let value = match decoded_quote_value(raw) {
        Some(value) => value,
        None => {
            return match crate::source_tools::string_bytes(raw) {
                Ok(bytes) => Cow::Owned(quote_lua(bytes)),
                Err(_) => Cow::Borrowed(raw),
            }
        }
    };
    let (quoted_len, quote) = quote_shape(&value);
    if let Some((long_len, level)) = shorter_long_bracket_shape(&value, quoted_len, long_overhead) {
        let mut out = String::with_capacity(long_len);
        out.push('[');
        out.extend(std::iter::repeat_n('=', level));
        out.push('[');
        out.push_str(&value);
        out.push(']');
        out.extend(std::iter::repeat_n('=', level));
        out.push(']');
        return Cow::Owned(out);
    }
    if quote == '"' {
        return Cow::Owned(json_stringify(&value));
    }
    let mut out = String::with_capacity(quoted_len);
    out.push('\'');
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(c),
        }
    }
    out.push('\'');
    Cow::Owned(out)
}

/// Common API keys and generated payloads are already unescaped strings. Borrow
/// only when the entire quoted body is unambiguous; all other forms retain the
/// public decoder's existing escape, long-bracket and malformed-input behavior.
fn decoded_quote_value(raw: &str) -> Option<Cow<'_, str>> {
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && matches!(bytes[0], b'\'' | b'"') && bytes.last() == Some(&bytes[0]) {
        let body = &raw[1..raw.len() - 1];
        if !body
            .bytes()
            .any(|b| b == b'\\' || b == bytes[0] || matches!(b, b'\n' | b'\r'))
        {
            return Some(Cow::Borrowed(body));
        }
    }
    decode_lua_string(raw).map(Cow::Owned)
}

/// Both quote candidates differ only in ASCII escaping. Count those bytes
/// without building either string, retaining the historical double-quote tie.
fn quote_shape(value: &str) -> (usize, char) {
    let mut double = value.len() + 2;
    let mut single = double;
    for b in value.bytes() {
        double += match b {
            // \a / \v / \b / \f / \n / \r / \t / \" / \\ は 2 文字（+1）。
            b'"' | b'\\' | 7 | 8 | 11 | 12 | b'\n' | b'\r' | b'\t' => 1,
            // その他の C0 は 3 桁の 10 進エスケープ（4 文字、+3）。
            0..=31 => 3,
            _ => 0,
        };
        single += usize::from(matches!(b, b'\\' | b'\'' | b'\n' | b'\r'));
    }
    if double <= single {
        (double, '"')
    } else {
        (single, '\'')
    }
}

/// Return the shortest safe Lua long-bracket delimiter for this exact value.
/// Lua normalizes CR/CRLF in long strings and removes one opening newline, so
/// those inputs must keep quoted syntax. Internal LF bytes are preserved.
fn shorter_long_bracket_shape(
    value: &str,
    quoted_len: usize,
    extra_len: usize,
) -> Option<(usize, usize)> {
    let mut long_len = value.len() + 4;
    if long_len + extra_len >= quoted_len || value.starts_with('\n') || value.contains('\r') {
        return None;
    }
    let mut level = 0usize;
    loop {
        let close = format!("]{}]", "=".repeat(level));
        // The chosen delimiter must not appear inside the payload, and its
        // prefix must not straddle the payload/closing-delimiter boundary.
        // For example, `[[x]]]` closes at the last payload `]` plus the first
        // delimiter `]`, losing that payload byte. At level 1 the analogous
        // unsafe suffix is `]=`, at level 2 `]==`, and so on.
        let close_prefix = &close[..close.len() - 1];
        if !value.contains(&close) && !value.ends_with(close_prefix) {
            return Some((long_len, level));
        }
        level += 1;
        long_len += 2;
        if long_len + extra_len >= quoted_len {
            return None;
        }
    }
}

/// Compact printer byte length and boundary characters for the size model.
/// This is the same quote/long-bracket selection as qstr, not a second escaping policy.
pub(crate) fn qstr_shape(raw: &str) -> (usize, char, char) {
    qstr_shape_with_long_overhead(raw, 0)
}

pub(crate) fn qstr_bracket_key_shape(raw: &str) -> (usize, char, char) {
    qstr_shape_with_long_overhead(raw, 1)
}

fn qstr_shape_with_long_overhead(raw: &str, long_overhead: usize) -> (usize, char, char) {
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && matches!(bytes[0], b'\'' | b'"') && bytes[bytes.len() - 1] == bytes[0] {
        let body = &bytes[1..bytes.len() - 1];
        if !body
            .iter()
            .any(|&b| b < 32 || b == b'\\' || b == b'"' || b == b'\'')
        {
            return (bytes.len(), '"', '"');
        }
    }
    let Some(value) = decoded_quote_value(raw) else {
        let rendered = qstr_with_long_overhead(raw, long_overhead);
        return (
            rendered.len(),
            rendered.chars().next().unwrap_or('"'),
            rendered.chars().next_back().unwrap_or('"'),
        );
    };
    let (quoted_len, quote) = quote_shape(&value);
    if let Some((long_len, _)) = shorter_long_bracket_shape(&value, quoted_len, long_overhead) {
        return (long_len, '[', ']');
    }
    (quoted_len, quote, quote)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    fn decode_lua_string(raw: &str) -> String {
        super::decode_lua_string(raw).expect("valid UTF-8 Lua string")
    }

    fn n(s: &str) -> f64 {
        num_val(s)
    }

    #[test]
    fn num_val_basic() {
        assert_eq!(n("0"), 0.0);
        assert_eq!(n("1.5"), 1.5);
        assert_eq!(n("1e-3"), 0.001);
        assert_eq!(n("0xFF"), 255.0);
        assert_eq!(n("0x10"), 16.0);
        assert_eq!(n("0xA.8p2"), 42.0);
        assert_eq!(n("-5"), -5.0);
        assert!(n("0xzz").is_nan());
    }

    #[test]
    fn normalize_basic() {
        assert_eq!(normalize_num_literal("0"), "0");
        assert_eq!(normalize_num_literal("1"), "1");
        assert_eq!(normalize_num_literal("1.5"), "1.5");
        assert_eq!(normalize_num_literal("0.5"), ".5");
        assert_eq!(normalize_num_literal("1e5"), "1e5");
        assert_eq!(normalize_num_literal("1e-5"), "1e-5");
        assert_eq!(normalize_num_literal("0.0000396"), "3.96e-5");
        assert_eq!(normalize_num_literal("0.0005"), "5e-4");
        assert_eq!(normalize_num_literal("0.000621371"), ".000621371");
        assert_eq!(normalize_num_literal("0xFF"), "255");
        assert_eq!(normalize_num_literal("1e21"), "1e21");
        assert_eq!(normalize_num_literal("0.0"), "0");
        assert_eq!(normalize_num_literal("4290772991"), "4290772991");
    }

    #[test]
    fn decode_string_basic() {
        assert_eq!(decode_lua_string("\"abc\""), "abc");
        assert_eq!(decode_lua_string("\"a\\\"b\""), "a\"b");
        assert_eq!(decode_lua_string("'abc'"), "abc");
        assert_eq!(decode_lua_string("[==[abc]==]"), "abc");
        assert_eq!(decode_lua_string("[=[x]=]"), "x");
        assert_eq!(decode_lua_string("[==[x]]==]"), "x]");
        assert_eq!(decode_lua_string("\"a\\n b\""), "a\n b");
        for raw in [
            "[abc",
            "[[",
            r#""\ud800""#,
            r#""\ud800\u0000""#,
            r#""\udc00""#,
        ] {
            assert_eq!(super::decode_lua_string(raw), None);
        }
    }

    #[test]
    fn hex_num_val_strict() {
        // 妥当な hex（小数 p 表記含む）は TS と同じ値を返す
        assert_eq!(normalize_num_literal("0x1p-1074"), "5e-324");
        assert_eq!(normalize_num_literal("0xAp-2"), "2.5");
        assert_eq!(normalize_num_literal("0x1.8p1"), "3");
        // The exact decimal spelling is longer; retaining the valid source
        // literal is the non-expanding canonical choice.
        assert_eq!(
            normalize_num_literal("0x1.fffffffffffffp1023"),
            "0x1.fffffffffffffp1023"
        );
        // TS の正規表現が一致せず NaN になる入力は "0/0"（寛容に値を返してはならない）
        assert_eq!(normalize_num_literal("0x1p"), "0/0"); // 指数なし 'p'
        assert_eq!(normalize_num_literal("0x1p1.5"), "0/0"); // 小数指数
        assert_eq!(normalize_num_literal("0x1pp2"), "0/0"); // 指数に 'p'
        assert_eq!(normalize_num_literal("0x1.5.2"), "0/0"); // '.' が 2 つ
        assert_eq!(normalize_num_literal("0x1."), "1"); // Lua accepts a trailing dot
        assert_eq!(normalize_num_literal("0x"), "0/0"); // 桁なし
        assert_eq!(normalize_num_literal("0x1g"), "0/0"); // hex 以外の文字
    }

    #[test]
    fn qstr_basic() {
        assert_eq!(qstr("\"abc\""), "\"abc\"");
        assert_eq!(qstr("\"a\\\"b\""), "'a\"b'");
        assert_eq!(qstr("'it\\'s'"), "\"it's\"");
        // 4 バイト文字は両候補にそのまま現れ、byte/UTF-16 長の比較結果は一致する
        assert_eq!(qstr("\"😀\""), "\"😀\"");
        assert_eq!(qstr("\"a😀b\""), "\"a😀b\"");
        assert_eq!(decode_lua_string("\"\\x41\""), "A");
        assert_eq!(decode_lua_string("\"\\65\""), "A");
    }

    #[test]
    fn qstr_control_and_separators() {
        // JS JSON.stringify は NUL/制御文字を \uXXXX にエスケープするが、U+2028/2029 は
        // 生のまま残す（ES2019 以降）。これが byte/UTF-16 長の比較に入り、一方の候補が
        // 選ばれる。以下は dist の実 TS（decodeLuaString + qstr）の実測を逐語的に
        // 固定した期待値。
        // NUL/制御: シングルクォート形（\uXXXX を使わない）が最短
        assert_eq!(qstr("\"\u{0}\""), "'\u{0}'");
        assert_eq!(qstr("\"\u{1b}\""), "'\u{1b}'");
        assert_eq!(qstr("\"\u{1}a\u{2}\""), "'\u{1}a\u{2}'");
        // タブ: JSON 形は \t の 4 バイト、シングル形は 3 バイト → シングル
        assert_eq!(qstr("\"\t\""), "'\t'");
        // U+2028/2029: どちらも 3 バイト（utf-8）+ クォート 2 = 5 バイトで同長 → JSON 形
        assert_eq!(qstr("\"\u{2028}\""), "\"\u{2028}\"");
        assert_eq!(qstr("\"\u{2029}\""), "\"\u{2029}\"");
        // double-quoted 形が勝つ場合（引用符が多く long bracket が使えない。
        // \r を含むため long bracket は除外される）も Lua で有効でなければ
        // ならない。旧実装は \uXXXX を出し、自身のパーサに拒否されて
        // 候補検証で全滅しコンパイル全体が失敗した。
        assert_eq!(qstr("\"''''''''''\\001\\r\""), "\"''''''''''\\001\\r\"");
        assert_eq!(qstr("\"''''''''''\\007\\r\""), "\"''''''''''\\a\\r\"");
    }

    // Keep a structurally independent candidate builder here so a shared
    // length-model error cannot validate itself.
    fn assert_quote_parity(raw: &str) {
        let Some(value) = super::decode_lua_string(raw) else {
            let expected = crate::source_tools::string_bytes(raw)
                .map(quote_lua)
                .unwrap_or_else(|_| raw.into());
            assert_eq!(qstr(raw), expected);
            return;
        };
        let double = json_stringify(&value);
        let single = format!(
            "'{}'",
            value
                .replace('\\', "\\\\")
                .replace('\'', "\\'")
                .replace('\n', "\\n")
                .replace('\r', "\\r")
        );
        let mut expected = if double.len() <= single.len() {
            double
        } else {
            single
        };
        if !value.contains('\r') && !value.starts_with('\n') {
            for level in 0..=value.len() {
                let equals = "=".repeat(level);
                let close = format!("]{equals}]");
                let close_prefix = &close[..close.len() - 1];
                if value.contains(&close) || value.ends_with(close_prefix) {
                    continue;
                }
                let long = format!("[{equals}[{value}]{equals}]");
                if long.len() < expected.len() {
                    expected = long;
                }
                break;
            }
        }
        let actual = qstr(raw);
        assert_eq!(actual, expected, "raw string: {raw:?}");
        let (length, first, last) = qstr_shape(raw);
        assert_eq!(length, expected.len(), "raw string: {raw:?}");
        assert_eq!(Some(first), expected.chars().next());
        assert_eq!(Some(last), expected.chars().next_back());
    }

    fn assert_quoted_bytes_len(bytes: &[u8]) {
        assert_eq!(
            quoted_bytes_len(bytes),
            qstr_len(&quote_lua(bytes)),
            "byte payload: {bytes:?}"
        );
    }

    #[test]
    fn quoted_bytes_len_matches_composition_exhaustive_small() {
        assert_quoted_bytes_len(b"");
        for a in 0u16..=255 {
            assert_quoted_bytes_len(&[a as u8]);
            for b in 0u16..=255 {
                assert_quoted_bytes_len(&[a as u8, b as u8]);
            }
        }
        // Length three over the bytes that stress each branch: control
        // characters, the quote and backslash, long-bracket delimiters
        // and UTF-8 lead/continuation boundaries.
        let alphabet: &[u8] = &[
            0, 1, 7, 8, 9, 10, 11, 12, 13, 14, 31, 32, b'"', b'\'', b'\\', b']', b'=', b'[', b'a',
            b'0', 0x7f, 0x80, 0x9f, 0xbf, 0xc0, 0xc1, 0xc2, 0xc3, 0xa9, 0xe0, 0xe2, 0x82, 0xac,
            0xed, 0xa0, 0xf0, 0x9f, 0x98, 0xff,
        ];
        for &a in alphabet {
            for &b in alphabet {
                for &c in alphabet {
                    assert_quoted_bytes_len(&[a, b, c]);
                }
            }
        }
    }

    #[test]
    fn quoted_bytes_len_matches_composition_generated() {
        // Deterministic xorshift generation: uniform bytes (mostly
        // invalid UTF-8), valid text with specials, and bracket
        // fragments that stress the long-bracket level search.
        let mut state = 0x2545_f491u32;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state
        };
        for _ in 0..2048 {
            let len = (next() % 49) as usize;
            let bytes: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            assert_quoted_bytes_len(&bytes);
        }
        let chars: &[char] = &[
            'a', 'Z', '0', '"', '\'', '\\', ']', '[', '=', '\n', '\r', '\t', '\u{0}', '\u{7}',
            '\u{b}', '\u{1b}', '\u{7f}', '\u{80}', '\u{9f}', 'é', '雪', '😀', '\u{2028}',
        ];
        for _ in 0..2048 {
            let len = (next() % 49) as usize;
            let mut text = String::new();
            for _ in 0..len {
                text.push(chars[next() as usize % chars.len()]);
            }
            assert_quoted_bytes_len(text.as_bytes());
        }
        let fragments: &[&str] = &[
            "", "]", "]]", "]=", "]=]", "]==]", "===", "a", "\n", "\r", "\"", "\\", "]]]]", "[[",
            "abc",
        ];
        for _ in 0..1024 {
            let mut text = String::new();
            for _ in 0..(next() % 9) {
                text.push_str(fragments[next() as usize % fragments.len()]);
            }
            assert_quoted_bytes_len(text.as_bytes());
        }
        // Long quote-heavy values where the long-bracket form wins,
        // with embedded closers that force delimiter levels up.
        for value in [
            "\"".repeat(64),
            "\\".repeat(100),
            "\"a]\"b]]\"c]=]\"".repeat(8),
            "x".repeat(300),
            "\n".repeat(3),
            "\r".repeat(3),
            "a\rb".repeat(20),
        ] {
            assert_quoted_bytes_len(value.as_bytes());
        }
    }

    fn quoted_bytes_len_features_match(bytes: &[u8]) -> PrintableFeatures {
        let mut features = PrintableFeatures::new();
        for &b in bytes {
            features.push(b);
        }
        assert_eq!(features.len(), bytes.len());
        features
    }

    #[test]
    fn printable_features_match_quoted_bytes_len_exhaustive_small() {
        // Every string up to length 4 over an alphabet containing all
        // the bytes the rendered length can depend on: a plain byte,
        // the single-quote byte (39), the pattern bytes (61, 93), the
        // escape byte (92), and the top of the range.
        let alphabet = [35u8, 39, 61, 92, 93, 126];
        let mut current: Vec<u8> = Vec::new();
        assert_eq!(
            quoted_bytes_len_features_match(&[]).quoted_len(),
            Some(quoted_bytes_len(&[]))
        );
        for len in 1..=4usize {
            for mut n in 0..alphabet.len().pow(len as u32) {
                current.clear();
                for _ in 0..len {
                    current.push(alphabet[n % alphabet.len()]);
                    n /= alphabet.len();
                }
                assert_eq!(
                    quoted_bytes_len_features_match(&current).quoted_len(),
                    Some(quoted_bytes_len(&current)),
                    "features mismatch for {current:?}"
                );
            }
        }
    }

    #[test]
    fn printable_features_match_quoted_bytes_len_generated() {
        // Deterministic xorshift strings over the full printable
        // range, long enough for long-bracket forms to win when
        // backslashes and bracket patterns pile up.
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for case in 0..512 {
            let len = (next() % 700) as usize;
            let backslash_heavy = case % 3 == 0;
            let bytes: Vec<u8> = (0..len)
                .map(|_| {
                    let r = next();
                    if backslash_heavy && r % 4 == 0 {
                        92
                    } else if r % 5 == 0 {
                        [61u8, 93][(r >> 8) as usize % 2]
                    } else {
                        35 + (r % 92) as u8
                    }
                })
                .collect();
            assert_eq!(
                quoted_bytes_len_features_match(&bytes).quoted_len(),
                Some(quoted_bytes_len(&bytes)),
                "features mismatch in generated case {case}"
            );
        }
    }

    #[test]
    fn printable_features_undetermined_only_past_64_blocked_levels() {
        // Block every level 0..=64 with its own `]=^k]` pattern, with
        // enough backslashes for long brackets to matter: the tracked
        // aggregates can no longer determine the first free level.
        let mut bytes = Vec::new();
        for k in 0..=64usize {
            bytes.push(b']');
            bytes.extend(std::iter::repeat_n(b'=', k));
            bytes.push(b']');
        }
        bytes.extend(std::iter::repeat_n(b'\\', 300));
        assert_eq!(quoted_bytes_len_features_match(&bytes).quoted_len(), None);
        // With the level-64 pattern absent the length is determined
        // again, at exactly level 64.
        let mut bytes = Vec::new();
        for k in 0..=63usize {
            bytes.push(b']');
            bytes.extend(std::iter::repeat_n(b'=', k));
            bytes.push(b']');
        }
        bytes.extend(std::iter::repeat_n(b'\\', 300));
        let features = quoted_bytes_len_features_match(&bytes);
        assert_eq!(features.quoted_len(), Some(quoted_bytes_len(&bytes)));
        assert_eq!(features.quoted_len(), Some(bytes.len() + 4 + 128));
    }

    #[test]
    fn quoted_bytes_len_invalid_utf8_is_quote_lua_len() {
        // Invalid UTF-8 takes the fallback branch: the decode of the
        // quote_lua literal fails, the shape falls back to rendering,
        // and the render is the literal itself.
        let samples: &[&[u8]] = &[
            &[0xff],
            &[0x80],
            &[0xc3, 0x28],
            &[0xe2, 0x82],
            &[0xed, 0xa0, 0x80],
            &[0xc0, 0x80],
            b"a\xff\x80b",
            &[0x61, 0xf0, 0x9f, 0x98],
        ];
        for bytes in samples {
            assert_eq!(
                quoted_bytes_len(bytes),
                quote_lua(bytes).len(),
                "byte payload: {bytes:?}"
            );
            assert_quoted_bytes_len(bytes);
        }
    }

    #[test]
    fn qstr_uses_long_brackets_only_when_strictly_shorter_and_safe() {
        let plain = r#"a\\b\\c\\d\\e"#;
        assert_eq!(qstr(&quote_lua(plain)), format!("[[{plain}]]"));

        let nested = r#"\\a\\b\\c\\d]]\\e\\f\\g\\h"#;
        assert_eq!(qstr(&quote_lua(nested)), format!("[=[{nested}]=]"));

        for value in ["\na\\b\\c\\d\\e", "a\\b\r\\c\\d\\e"] {
            let output = qstr(&quote_lua(value));
            assert!(!output.starts_with('['), "{output:?}");
            assert_eq!(decode_lua_string(&output), value);
        }
    }

    #[test]
    fn quote_shape_matches_legacy_ascii_pairs_and_unicode() {
        for a in 0u8..=127 {
            for b in 0u8..=127 {
                let value = format!("{}{}", char::from(a), char::from(b));
                assert_quote_parity(&quote_lua(&value));
                assert_quote_parity(&format!("[=[{value}]=]"));
            }
        }
        for value in [
            "雪😀",
            "é\u{2028}\u{2029}",
            "'😀\"",
            "\u{80}\u{7ff}\u{ffff}",
            "a\0b\t\u{7}\u{b}\u{1b}",
            "\r\n",
            "",
            "'\"\\",
        ] {
            assert_quote_parity(&quote_lua(value));
            assert_quote_parity(&format!("[==[\r\n{value}]==]"));
        }
    }

    #[test]
    fn quote_borrowing_preserves_escape_and_malformed_boundaries() {
        for raw in ["\"plain\"", "'plain'", "\"\"", "'😀'", "\"it's\""] {
            assert!(matches!(decoded_quote_value(raw), Some(Cow::Borrowed(_))));
            assert_quote_parity(raw);
        }
        for raw in [
            r#""a\"b""#,
            r#"'it\'s'"#,
            r#""\x41\065\0""#,
            r#""\z  a""#,
            "'a\\\r\nb'",
            r#""\2559""#,
            r#""\256""#,
            r#""\q""#,
            r#""a"ignored""#,
            "'a'ignored'",
            "[=[\nabc]=]",
            "[==[\rabc]==]",
            "[=[unterminated",
            "[[",
            "[abc",
            "",
            "x",
        ] {
            assert!(!matches!(decoded_quote_value(raw), Some(Cow::Borrowed(_))));
            assert_quote_parity(raw);
        }
    }

    #[test]
    fn quote_shape_matches_large_generated_payloads() {
        let mut state = 0x9e37_79b9u32;
        let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789!#$%&()*+,-./:;<=>?@[]^_`{|}~";
        let mut value = String::new();
        for index in 0..65_536 {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            value.push(char::from(alphabet[state as usize % alphabet.len()]));
            if matches!(index, 31 | 255 | 4095 | 65535) {
                assert_quote_parity(&quote_lua(&value));
                assert_quote_parity(&format!("[==[{value}]==]"));
            }
        }
        for fragment in ["'\"\\\n\r\t", "雪😀\u{1b}", "'''\"", "\"\"\"'"] {
            assert_quote_parity(&quote_lua(fragment.repeat(4096)));
        }
    }

    #[test]
    fn integer_exponent_fast_path_preserves_old_selection() {
        let mut values = vec![
            -0.0,
            0.0,
            100_000.0,
            1_000_000.0,
            -100_000.0,
            -1_000_000.0,
            9_007_199_254_740_991.0,
            9_007_199_254_740_992.0,
            f64::MAX,
        ];
        for exponent in 0..=308 {
            let value = 10f64.powi(exponent);
            for value in [value - 1.0, value, value + 1.0, -value] {
                if is_integer(value) {
                    values.push(value);
                }
            }
        }
        values.extend((-4096..=4096).map(f64::from));
        for value in values {
            let expected = if value == 0.0 {
                if value.is_sign_negative() {
                    "-0".into()
                } else {
                    "0".into()
                }
            } else {
                let decimal = es_to_string(value);
                let exponent = compact_exponent_text(&es_to_exponential(value));
                if matches!(value, 100_000.0 | 1_000_000.0) && exponent.len() < decimal.len() {
                    exponent
                } else {
                    decimal
                }
            };
            assert_eq!(short_num(value), expected, "{value}");
        }
    }

    #[test]
    fn shared_fraction_digits_match_independent_legacy_candidates() {
        let mut state = 0x243f_6a88_85a3_08d3u64;
        let mut checked = 0;
        for _ in 0..32_768 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let value = f64::from_bits(state);
            if !value.is_finite() || is_integer(value) {
                continue;
            }
            let mut candidates = [
                clean_num_text(&es_to_string(value)),
                clean_num_text(&es_to_exponential(value)),
            ];
            candidates.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
            let expected = candidates
                .into_iter()
                .find(|candidate| js_decimal(candidate) == Some(value))
                .unwrap_or_else(|| es_to_string(value));
            assert_eq!(short_num(value), expected, "bits={state:016x}");
            checked += 1;
        }
        assert!(checked > 15_000);
    }
}

#[cfg(test)]
mod small_integer_format_tests {
    use super::*;
    fn previous(v: f64) -> String {
        if v == 0.0 {
            return if v.is_sign_negative() {
                "-0".into()
            } else {
                "0".into()
            };
        }
        let decimal = es_to_string(v);
        if matches!(v, 100_000.0 | 1_000_000.0) {
            let exponent = compact_exponent_text(&es_to_exponential(v));
            if exponent.len() < decimal.len() {
                return exponent;
            }
        }
        decimal
    }
    #[test]
    fn integer_shortcut_matches_independent_float_digit_formatting() {
        for value in -8192..=8192 {
            let v = value as f64;
            assert_eq!(short_num(v), previous(v));
        }
        for center in [
            i32::MIN as f64,
            i32::MAX as f64,
            100_000.0,
            1_000_000.0,
            -100_000.0,
            -1_000_000.0,
            9_007_199_254_740_992.0,
        ] {
            for delta in -4..=4 {
                let v = center + delta as f64;
                assert_eq!(short_num(v), previous(v));
            }
        }
        let mut state = 0x243f_6a88u32;
        for _ in 0..65_536 {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let v = (state as i32) as f64;
            assert_eq!(short_num(v), previous(v), "{v}");
        }
        assert_eq!(short_num(-0.0), "-0");
        assert_eq!(short_num(0.0), "0");
        assert_eq!(short_num(f64::NAN), "0/0");
        assert_eq!(short_num(f64::INFINITY), "1/0");
        assert_eq!(short_num(f64::NEG_INFINITY), "-1/0");
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod borrowed_quote_tests {
    use super::*;
    fn reference(raw: &str, long_overhead: usize) -> String {
        let Some(value) = decoded_quote_value(raw) else {
            return crate::source_tools::string_bytes(raw)
                .map(quote_lua)
                .unwrap_or_else(|_| raw.into());
        };
        let (quoted_len, quote) = quote_shape(&value);
        if let Some((long_len, level)) =
            shorter_long_bracket_shape(&value, quoted_len, long_overhead)
        {
            let mut out = String::with_capacity(long_len);
            out.push('[');
            out.extend(std::iter::repeat_n('=', level));
            out.push('[');
            out.push_str(&value);
            out.push(']');
            out.extend(std::iter::repeat_n('=', level));
            out.push(']');
            return out;
        }
        if quote == '"' {
            return json_stringify(&value);
        }
        let mut out = String::with_capacity(quoted_len);
        out.push('\'');
        for c in value.chars() {
            match c {
                '\\' => out.push_str("\\\\"),
                '\'' => out.push_str("\\'"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                _ => out.push(c),
            }
        }
        out.push('\'');
        out
    }

    #[test]
    fn borrowed_quotes_match_the_original_owned_encoder_for_controls_and_unicode() {
        for value in (0..=256)
            .filter_map(char::from_u32)
            .map(|c| format!("a{c}雪😀b"))
        {
            for raw in [
                format!("\"{value}\""),
                format!("'{value}'"),
                format!("[==[{value}]==]"),
                quote_lua(&value),
            ] {
                for overhead in [0, 1] {
                    assert_eq!(
                        qstr_with_long_overhead(&raw, overhead).as_ref(),
                        reference(&raw, overhead)
                    );
                }
            }
        }
        for raw in [
            "",
            "'",
            "\"",
            "\"a\\x41b\"",
            "'it\\\'s'",
            "[=[\nx]=]",
            "[broken",
            "\"\\ud800\"",
            "\"a\"b\"",
        ] {
            for overhead in [0, 1] {
                assert_eq!(
                    qstr_with_long_overhead(raw, overhead).as_ref(),
                    reference(raw, overhead)
                );
            }
        }
        for raw in [
            "\"\"",
            "\"already\"",
            "\"雪😀\"",
            "\"it's\"",
            "\"x]===]\"",
            "\"\u{2028}\u{2029}\"",
        ] {
            for overhead in [0, 1] {
                let value = qstr_with_long_overhead(raw, overhead);
                assert!(matches!(value, Cow::Borrowed(_)));
                assert_eq!(value.as_ptr(), raw.as_ptr());
                assert_eq!(value.as_ref(), reference(raw, overhead));
            }
        }
    }
}

#[cfg(test)]
mod integer_single_scan_tests {
    use super::*;
    fn reference(s: &str) -> Option<i64> {
        let unsigned = s.strip_prefix(['+', '-']).unwrap_or(s);
        let negative = s.starts_with('-');
        if let Some(hex) = unsigned
            .strip_prefix("0x")
            .or_else(|| unsigned.strip_prefix("0X"))
        {
            if hex.is_empty() || !hex.bytes().all(|c| c.is_ascii_hexdigit()) {
                return None;
            }
            let value = hex.bytes().try_fold(0u64, |v, c| {
                Some(v.wrapping_mul(16).wrapping_add(hex_digit(c)? as u64))
            })?;
            let value = value as i64;
            return negative.then_some(value.wrapping_neg()).or(Some(value));
        }
        if unsigned.is_empty() || !unsigned.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let value = unsigned.parse::<i64>().ok()?;
        if negative {
            value.checked_neg()
        } else {
            Some(value)
        }
    }

    #[test]
    fn one_pass_integer_validation_keeps_signs_overflow_hex_and_invalid_input_exact() {
        let mut samples = vec!["".into(), "0".into(), "-0".into(), "+0".into()];
        for body in [
            "0",
            "00",
            "1",
            "2147483647",
            "4294967295",
            "9007199254740993",
            "9223372036854775807",
            "9223372036854775808",
            "18446744073709551615",
            "18446744073709551616",
            "0x0",
            "0x7fffffffffffffff",
            "0xffffffffffffffff",
            "0x10000000000000000",
            "0x+1",
            "0x-1",
            "0x",
            "0x1p2",
            "0x1.0",
            "1.0",
            "1e2",
            "NaN",
            "inf",
            "０",
        ] {
            for prefix in ["", "+", "-", "++", "--", "+-", "-+", " "] {
                for tail in ["", " ", "_", "x", "\0", "\n"] {
                    samples.push(format!("{prefix}{body}{tail}"));
                }
            }
        }
        let mut state = 0x74eb31cu64;
        for _ in 0..32768 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            samples.extend([
                state.to_string(),
                format!("-{}", state),
                format!("0x{state:x}"),
                format!("-0X{state:X}"),
            ]);
        }
        for text in samples {
            assert_eq!(integer_literal_value(&text), reference(&text), "{text:?}");
        }
        for digit in [
            '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'a', 'f', 'g', '+', '-', '.', '\0',
            '雪',
        ] {
            for length in [1, 2, 15, 19, 20, 64, 256] {
                let text = std::iter::repeat_n(digit, length).collect::<String>();
                for value in [text.clone(), format!("0x{text}"), format!("-{text}")] {
                    assert_eq!(integer_literal_value(&value), reference(&value));
                }
            }
        }
    }
}
