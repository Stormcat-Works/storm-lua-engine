//! Source-size measurement using the same lexical rules as emission.

// Canonical size model。measureSize(root) == Printer::print(root).len、
// measureExpr(node) == Printer::expr(node).len を文字列を組み立てずに長さ計算だけで満たす。
//
// 正確性の根拠: printer.rs（オラクル②で byte parity 確立済み）の出力形状と同一の規則を
// 長さ計算として再現する。tests/measure-size.test.ts の差分化テスト相当を Rust 側でも行う。

use crate::ast::{Ast, Node, NodeId, TableField};
use crate::numeric::{qstr_bracket_key_shape, qstr_shape};
use crate::parser::NameSite;
use crate::print::{
    for_each_block_item, is_int_one_step, plain_name_from_string_literal, render_num,
    trimmed_nil_rhs_len, BlockItem, LocalMember,
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Seg {
    len: usize,
    first: u8,
    last: u8,
    ends_with_num: bool,
}

impl Seg {
    const ZERO: Seg = Seg {
        len: 0,
        first: 0,
        last: 0,
        ends_with_num: false,
    };

    const NIL: Seg = Seg {
        len: 3,
        first: b'n',
        last: b'l',
        ends_with_num: false,
    };

    const TRUE_SHORT: Seg = Seg {
        len: 3,
        first: b'1',
        last: b'0',
        ends_with_num: false,
    };

    const FALSE_SHORT: Seg = Seg {
        len: 3,
        first: b'1',
        last: b'2',
        ends_with_num: false,
    };

    const TRUE_LONG: Seg = Seg {
        len: 4,
        first: b't',
        last: b'e',
        ends_with_num: false,
    };

    const FALSE_LONG: Seg = Seg {
        len: 5,
        first: b'f',
        last: b'e',
        ends_with_num: false,
    };

    const VARARG: Seg = Seg {
        len: 3,
        first: b'.',
        last: b'.',
        ends_with_num: false,
    };

    #[inline(always)]
    const fn byte(b: u8) -> Seg {
        Seg {
            len: 1,
            first: b,
            last: b,
            ends_with_num: false,
        }
    }

    #[inline(always)]
    const fn bytes2(a: u8, b: u8) -> Seg {
        Seg {
            len: 2,
            first: a,
            last: b,
            ends_with_num: false,
        }
    }

    #[inline(always)]
    const fn wrap_parens(self) -> Seg {
        Seg {
            len: self.len + 2,
            first: b'(',
            last: b')',
            ends_with_num: false,
        }
    }
}

// Bit flags for ASCII boundary classification in `needs_len_sep`.
const CLS_IDENT: u8 = 1; // [0-9A-Za-z_]
const CLS_DIGIT: u8 = 2; // [0-9]
const CLS_HEX: u8 = 4; // [0-9A-Fa-f]

const BYTE_CLASS: [u8; 256] = {
    let mut table = [0u8; 256];
    let mut i = 0usize;
    while i < 256 {
        let b = i as u8;
        let mut flags = 0u8;
        if b.is_ascii_alphanumeric() || b == b'_' {
            flags |= CLS_IDENT;
        }
        if b.is_ascii_digit() {
            flags |= CLS_DIGIT;
        }
        if b.is_ascii_hexdigit() {
            flags |= CLS_HEX;
        }
        table[i] = flags;
        i += 1;
    }
    table
};

#[inline(always)]
fn char_to_boundary_byte(c: char) -> u8 {
    if c.is_ascii() {
        c as u8
    } else {
        0x80
    }
}

/// needsSepSeg: 先頭・末尾 1 文字と末尾数値フラグで区切り要否を判定（printer の needs_sep と同一規則）。
#[inline(always)]
fn needs_len_sep(a: Seg, b: Seg) -> bool {
    if a.len == 0 || b.len == 0 {
        return false;
    }
    let x = a.last;
    let y = b.first;
    let cx = BYTE_CLASS[x as usize];
    let cy = BYTE_CLASS[y as usize];
    if (cx & cy & CLS_IDENT) != 0 {
        return true;
    }
    if x == b'-' && y == b'-' {
        return true;
    }
    if x == b'.' && y == b'.' {
        return true;
    }
    if x == b'[' && (y == b'[' || y == b'=') {
        return true;
    }
    // Match the printer's numeric-token boundary (for example `1 ..2`, `1. and`, `0xa ..`).
    if (cx & CLS_DIGIT) != 0 && y == b'.' {
        return true;
    }
    if a.ends_with_num {
        if x == b'.' && (cy & CLS_IDENT) != 0 {
            return true;
        }
        if (cx & CLS_HEX) != 0 && y == b'.' {
            return true;
        }
    }
    false
}

/// Supplies alternate identifier spellings for exact cost-only size measurement.
/// Unmentioned sites retain the spelling stored in the AST.
pub trait SizeNameResolver {
    /// Replacement spelling for one syntactic identifier occurrence.
    /// Returning None keeps the symbol spelling stored in the AST.
    fn replacement(&self, node: NodeId, site: NameSite) -> Option<&str>;
    /// Cost models may replace this call's callee with an identifier. Its
    /// arguments, method name, parentheses and shorthand retain printer rules.
    fn call_target(&self, _call: NodeId) -> Option<&str> {
        None
    }
}

trait NameLookup: Copy {
    fn replacement_borrowed<'s>(self, node: NodeId, site: NameSite) -> Option<&'s str>
    where
        Self: 's;
    fn call_target_borrowed<'s>(self, call: NodeId) -> Option<&'s str>
    where
        Self: 's;
    fn as_resolver<'s>(self) -> Option<&'s dyn SizeNameResolver>
    where
        Self: 's;
}

#[derive(Clone, Copy)]
struct NoNames;

impl NameLookup for NoNames {
    #[inline(always)]
    fn replacement_borrowed<'s>(self, _node: NodeId, _site: NameSite) -> Option<&'s str>
    where
        Self: 's,
    {
        None
    }
    #[inline(always)]
    fn call_target_borrowed<'s>(self, _call: NodeId) -> Option<&'s str>
    where
        Self: 's,
    {
        None
    }
    #[inline(always)]
    fn as_resolver<'s>(self) -> Option<&'s dyn SizeNameResolver>
    where
        Self: 's,
    {
        None
    }
}

#[derive(Clone, Copy)]
struct WithNames<'n>(&'n dyn SizeNameResolver);

impl<'n> NameLookup for WithNames<'n> {
    #[inline(always)]
    fn replacement_borrowed<'s>(self, node: NodeId, site: NameSite) -> Option<&'s str>
    where
        Self: 's,
    {
        self.0.replacement(node, site)
    }
    #[inline(always)]
    fn call_target_borrowed<'s>(self, call: NodeId) -> Option<&'s str>
    where
        Self: 's,
    {
        self.0.call_target(call)
    }
    #[inline(always)]
    fn as_resolver<'s>(self) -> Option<&'s dyn SizeNameResolver>
    where
        Self: 's,
    {
        Some(self.0)
    }
}

struct SizeCtx<'a, N: NameLookup> {
    ast: &'a Ast,
    nodes: &'a [Node],
    names: N,
    /// `measure_size_with_empty_if_check` 用: 空の arms を持つ if 文を
    /// 走査中に見つけたら立つ（他の計測では常に false のまま）。
    empty_if: std::cell::Cell<bool>,
}

impl<'a, N: NameLookup> SizeCtx<'a, N> {
    #[inline(always)]
    fn new(ast: &'a Ast, names: N) -> Self {
        Self {
            ast,
            nodes: &ast.nodes,
            names,
            empty_if: std::cell::Cell::new(false),
        }
    }

    #[inline(always)]
    fn seg_of(&self, s: &str) -> Seg {
        let bytes = s.as_bytes();
        let len = bytes.len();
        if len == 0 {
            return Seg::ZERO;
        }
        Seg {
            len,
            first: bytes[0],
            last: bytes[len - 1],
            ends_with_num: false,
        }
    }

    #[inline(always)]
    fn seg_of_num(&self, s: &str) -> Seg {
        let bytes = s.as_bytes();
        let len = bytes.len();
        if len == 0 {
            return Seg::ZERO;
        }
        Seg {
            len,
            first: bytes[0],
            last: bytes[len - 1],
            ends_with_num: true,
        }
    }

    #[inline(always)]
    fn raw_name(&self, id: crate::ast::SymbolId) -> &str {
        self.ast.strings.get(id)
    }

    #[inline(always)]
    fn name_seg(&self, node: NodeId, site: NameSite, id: crate::ast::SymbolId) -> Seg {
        if let Some(rep) = self.names.replacement_borrowed(node, site) {
            return self.seg_of(rep);
        }
        self.seg_of(self.raw_name(id))
    }

    #[inline(always)]
    fn qstr_seg(&self, raw: &str) -> Seg {
        let (len, first, last) = qstr_shape(raw);
        Seg {
            len,
            first: char_to_boundary_byte(first),
            last: char_to_boundary_byte(last),
            ends_with_num: false,
        }
    }

    fn bracket_key_seg(&self, id: NodeId) -> Seg {
        if let Node::Str(raw) = &self.nodes[id as usize] {
            let (len, first, last) = qstr_bracket_key_shape(raw);
            let key = Seg {
                len,
                first: char_to_boundary_byte(first),
                last: char_to_boundary_byte(last),
                ends_with_num: false,
            };
            if first == '[' {
                return Seg {
                    len: key.len + 1,
                    first: b' ',
                    last: key.last,
                    ends_with_num: false,
                };
            }
            return key;
        }
        let expr = self.expr_seg(id, 0);
        if expr.len > 0 && expr.first == b'[' {
            Seg {
                len: expr.len + 1,
                first: b' ',
                last: expr.last,
                ends_with_num: expr.ends_with_num,
            }
        } else {
            expr
        }
    }

    #[inline(always)]
    fn cat_seg(&self, a: Seg, b: Seg) -> Seg {
        if b.len == 0 {
            return a;
        }
        if a.len == 0 {
            return b;
        }
        let sep = usize::from(needs_len_sep(a, b));
        Seg {
            len: a.len + sep + b.len,
            first: a.first,
            last: b.last,
            ends_with_num: b.ends_with_num,
        }
    }

    #[inline(always)]
    fn concat_segs(&self, parts: &[Seg]) -> Seg {
        let mut len = 0usize;
        let mut first = 0u8;
        let mut last = 0u8;
        let mut ends_with_num = false;
        for &p in parts {
            if p.len == 0 {
                continue;
            }
            if len == 0 {
                first = p.first;
            }
            last = p.last;
            ends_with_num = p.ends_with_num;
            len += p.len;
        }
        Seg {
            len,
            first,
            last,
            ends_with_num,
        }
    }

    #[inline(always)]
    fn join_comma_segs(&self, parts: impl IntoIterator<Item = Seg>) -> Seg {
        let mut len = 0usize;
        let mut first = 0u8;
        let mut last = 0u8;
        let mut ends_with_num = false;
        let mut has_first = false;
        for (i, p) in parts.into_iter().enumerate() {
            if i > 0 {
                len += 1;
            }
            if !has_first && p.len > 0 {
                first = p.first;
                has_first = true;
            }
            last = p.last;
            ends_with_num = p.ends_with_num;
            len += p.len;
        }
        Seg {
            len,
            first,
            last,
            ends_with_num,
        }
    }

    fn block_seg(&self, id: NodeId) -> Seg {
        let Node::Block(ss) = &self.nodes[id as usize] else {
            unreachable!()
        };
        let mut len = 0usize;
        let mut first = 0u8;
        let mut last = 0u8;
        let mut ends_with_num = false;
        let mut has_first = false;
        let mut previous: Option<Seg> = None;
        let mut accumulate = |p: Seg| {
            if let Some(prev) = previous {
                let sep = (p.len > 0 && p.first == b'(') || needs_len_sep(prev, p);
                if sep {
                    len += 1;
                }
            }
            if !has_first && p.len > 0 {
                first = p.first;
                has_first = true;
            }
            if p.len > 0 {
                last = p.last;
                ends_with_num = p.ends_with_num;
                len += p.len;
            }
            // Preserve the immediate predecessor even when its print is empty.
            previous = Some(p);
        };
        if let Some(resolver) = self.names.as_resolver() {
            enum Grouped<'a> {
                Single(NodeId),
                Merged(Vec<LocalMember<'a>>),
            }
            let mut items: Vec<Grouped<'a>> = Vec::new();
            for_each_block_item(self.ast, ss, Some(resolver), |item| match item {
                BlockItem::Single(statement) => items.push(Grouped::Single(statement)),
                BlockItem::Merged(members) if members.len() == 1 => {
                    items.push(Grouped::Single(members[0].stmt));
                }
                BlockItem::Merged(members) => items.push(Grouped::Merged(members.to_vec())),
            });
            for item in items {
                let p = match item {
                    Grouped::Single(statement) => self.stat_seg(statement),
                    Grouped::Merged(members) => self.merged_local_seg(&members),
                };
                accumulate(p);
            }
        } else {
            for_each_block_item(self.ast, ss, None, |item| {
                let p = match item {
                    BlockItem::Single(statement) => self.stat_seg(statement),
                    BlockItem::Merged(members) if members.len() == 1 => {
                        self.stat_seg(members[0].stmt)
                    }
                    BlockItem::Merged(members) => self.merged_local_seg(members),
                };
                accumulate(p);
            });
        }
        Seg {
            len,
            first,
            last,
            ends_with_num,
        }
    }

    /// Size of a merged `local` run, mirroring `Printer::merged_local`:
    /// one `local` keyword, every member's names joined by commas, and
    /// every member's kept initializers joined by commas.
    fn merged_local_seg(&self, members: &[LocalMember<'_>]) -> Seg {
        let name_parts = members.iter().flat_map(|member| {
            member.names.iter().enumerate().map(|(index, name)| {
                self.name_seg(member.stmt, NameSite::Binding(index as u32), *name)
            })
        });
        let has_values = members.iter().any(|member| !member.kept.is_empty());
        if !has_values {
            self.concat_segs(&[self.seg_of("local "), self.join_comma_segs(name_parts)])
        } else {
            let value_parts = members
                .iter()
                .flat_map(|member| member.kept.iter())
                .map(|expr| self.expr_seg(*expr, 0));
            let values_seg = self.join_comma_segs(value_parts);
            let names_seg = self.join_comma_segs(name_parts);
            self.concat_segs(&[
                self.seg_of("local "),
                names_seg,
                Seg::byte(b'='),
                values_seg,
            ])
        }
    }

    fn target_seg(&self, id: NodeId) -> Seg {
        if let Node::Methodname(obj, name) = &self.nodes[id as usize] {
            return self.concat_segs(&[
                self.expr_seg(*obj, 0),
                Seg::byte(b':'),
                self.seg_of(self.raw_name(*name)),
            ]);
        }
        self.expr_seg(id, 0)
    }

    fn fn_header_seg(&self, prefix: &str, fn_id: NodeId) -> Seg {
        let Node::Function(ps, var, _) = &self.nodes[fn_id as usize] else {
            unreachable!()
        };
        let params = ps
            .iter()
            .enumerate()
            .map(|(index, p)| self.name_seg(fn_id, NameSite::Parameter(index as u32), *p));
        let var_extra = if *var {
            if ps.is_empty() {
                "..."
            } else {
                ",..."
            }
        } else {
            ""
        };
        self.concat_segs(&[
            self.seg_of(prefix),
            self.join_comma_segs(params),
            self.seg_of(var_extra),
            Seg::byte(b')'),
        ])
    }

    fn function_expr_seg(&self, id: NodeId) -> Seg {
        let Node::Function(_, _, b) = &self.nodes[id as usize] else {
            unreachable!()
        };
        let h = self.fn_header_seg("function(", id);
        self.cat_seg(h, self.cat_seg(self.block_seg(*b), self.seg_of("end")))
    }

    fn function_tail_seg(&self, id: NodeId) -> Seg {
        let Node::Function(_, _, b) = &self.nodes[id as usize] else {
            unreachable!()
        };
        let h = self.fn_header_seg("(", id);
        self.cat_seg(h, self.cat_seg(self.block_seg(*b), self.seg_of("end")))
    }

    fn expr_seg(&self, id: NodeId, parent: u8) -> Seg {
        let node = &self.nodes[id as usize];
        if parent == 15 {
            match node {
                Node::Name(_) | Node::Paren(_) | Node::Index(..) | Node::Call(..) => {}
                _ => return self.expr_seg(id, 0).wrap_parens(),
            }
        }
        match node {
            Node::Name(sym) => self.name_seg(id, NameSite::Reference, *sym),
            Node::Num(v) => {
                let bytes = v.as_bytes();
                if !bytes.is_empty()
                    && bytes.len() <= 15
                    && (bytes.len() == 1 || bytes[0] != b'0')
                    && bytes.iter().all(u8::is_ascii_digit)
                {
                    return Seg {
                        len: bytes.len(),
                        first: bytes[0],
                        last: bytes[bytes.len() - 1],
                        ends_with_num: true,
                    };
                }
                let text = render_num(v);
                let segment = self.seg_of_num(&text);
                if (text.contains('/') && parent > 11) || (text.starts_with('-') && parent >= 14) {
                    segment.wrap_parens()
                } else {
                    segment
                }
            }
            Node::Bin(op, l, r) => {
                // Single-pass operator decode: (lp, rp, right_assoc, needs_sep_check, op_seg)
                let (lp, rp, right_assoc, needs_sep_check, op_seg) = match op.as_bytes() {
                    b"+" => (10u8, 11u8, false, false, Seg::byte(b'+')),
                    b"-" => (10, 11, false, true, Seg::byte(b'-')),
                    b"*" => (11, 12, false, false, Seg::byte(b'*')),
                    b"/" => (11, 12, false, false, Seg::byte(b'/')),
                    b"%" => (11, 12, false, false, Seg::byte(b'%')),
                    b"//" => (11, 12, false, false, Seg::bytes2(b'/', b'/')),
                    b"==" => (3, 4, false, true, Seg::bytes2(b'=', b'=')),
                    b"~=" => (3, 4, false, false, Seg::bytes2(b'~', b'=')),
                    b"<" => (3, 4, false, false, Seg::byte(b'<')),
                    b">" => (3, 4, false, false, Seg::byte(b'>')),
                    b"<=" => (3, 4, false, false, Seg::bytes2(b'<', b'=')),
                    b">=" => (3, 4, false, false, Seg::bytes2(b'>', b'=')),
                    b"and" => (
                        2,
                        3,
                        false,
                        true,
                        Seg {
                            len: 3,
                            first: b'a',
                            last: b'd',
                            ends_with_num: false,
                        },
                    ),
                    b"or" => (1, 2, false, true, Seg::bytes2(b'o', b'r')),
                    b".." => (9, 8, true, true, Seg::bytes2(b'.', b'.')),
                    b"^" => (14, 13, true, false, Seg::byte(b'^')),
                    b"|" => (4, 5, false, false, Seg::byte(b'|')),
                    b"~" => (5, 6, false, false, Seg::byte(b'~')),
                    b"&" => (6, 7, false, false, Seg::byte(b'&')),
                    b"<<" => (7, 8, false, false, Seg::bytes2(b'<', b'<')),
                    b">>" => (7, 8, false, false, Seg::bytes2(b'>', b'>')),
                    _ => (0, 0, false, true, self.seg_of(op)),
                };
                let mut l_s = self.expr_seg(*l, lp);
                if right_assoc {
                    if let Node::Bin(child_op, ..) = &self.nodes[*l as usize] {
                        if child_op == op {
                            l_s = l_s.wrap_parens();
                        }
                    }
                }
                let r_s = self.expr_seg(*r, rp);
                let s = if !needs_sep_check && l_s.len > 0 && r_s.len > 0 {
                    Seg {
                        len: l_s.len + op_seg.len + r_s.len,
                        first: l_s.first,
                        last: r_s.last,
                        ends_with_num: r_s.ends_with_num,
                    }
                } else {
                    self.cat_seg(self.cat_seg(l_s, op_seg), r_s)
                };
                if lp < parent {
                    s.wrap_parens()
                } else {
                    s
                }
            }
            Node::Index(obj, key, _) => {
                let obj_s = self.expr_seg(*obj, 15);
                if let Node::Str(kv) = &self.nodes[*key as usize] {
                    if let Some(k) = plain_name_from_string_literal(kv) {
                        let k_s = self.seg_of(&k);
                        if obj_s.len > 0 && k_s.len > 0 {
                            return Seg {
                                len: obj_s.len + 1 + k_s.len,
                                first: obj_s.first,
                                last: k_s.last,
                                ends_with_num: false,
                            };
                        }
                        return self.concat_segs(&[obj_s, Seg::byte(b'.'), k_s]);
                    }
                }
                let key_s = self.bracket_key_seg(*key);
                if obj_s.len > 0 {
                    Seg {
                        len: obj_s.len + 2 + key_s.len,
                        first: obj_s.first,
                        last: b']',
                        ends_with_num: false,
                    }
                } else {
                    Seg {
                        len: 2 + key_s.len,
                        first: b'[',
                        last: b']',
                        ends_with_num: false,
                    }
                }
            }
            Node::Call(fn_, args, method) => {
                let fn_s = if let Some(target) = self.names.call_target_borrowed(id) {
                    self.seg_of(target)
                } else {
                    self.expr_seg(*fn_, 15)
                };
                let j = self.expr_list_seg(args);
                if args.len() == 1
                    && matches!(self.nodes[args[0] as usize], Node::Str(_) | Node::Table(_))
                {
                    return if let Some(m) = method {
                        self.concat_segs(&[
                            fn_s,
                            Seg::byte(b':'),
                            self.seg_of(self.raw_name(*m)),
                            j,
                        ])
                    } else if fn_s.len > 0 && j.len > 0 {
                        Seg {
                            len: fn_s.len + j.len,
                            first: fn_s.first,
                            last: j.last,
                            ends_with_num: j.ends_with_num,
                        }
                    } else {
                        self.concat_segs(&[fn_s, j])
                    };
                }
                if let Some(m) = method {
                    self.concat_segs(&[
                        fn_s,
                        Seg::byte(b':'),
                        self.seg_of(self.raw_name(*m)),
                        Seg::byte(b'('),
                        j,
                        Seg::byte(b')'),
                    ])
                } else if fn_s.len > 0 {
                    Seg {
                        len: fn_s.len + 2 + j.len,
                        first: fn_s.first,
                        last: b')',
                        ends_with_num: false,
                    }
                } else {
                    Seg {
                        len: 2 + j.len,
                        first: b'(',
                        last: b')',
                        ends_with_num: false,
                    }
                }
            }
            Node::Un(op, e) => {
                let s = self.cat_seg(self.seg_of(op), self.expr_seg(*e, 12));
                if 12 < parent {
                    s.wrap_parens()
                } else {
                    s
                }
            }
            Node::Str(v) => self.qstr_seg(v),
            Node::Nil => Seg::NIL,
            Node::Bool(b) => {
                if parent <= 3 {
                    if *b {
                        Seg::TRUE_SHORT
                    } else {
                        Seg::FALSE_SHORT
                    }
                } else if *b {
                    Seg::TRUE_LONG
                } else {
                    Seg::FALSE_LONG
                }
            }
            Node::Vararg => Seg::VARARG,
            Node::Paren(e) => self.expr_seg(*e, 0).wrap_parens(),
            Node::Table(fs) => {
                let f_segs = fs.iter().map(|f| match f {
                    TableField::Arr(v) => self.expr_seg(*v, 0),
                    TableField::Name(k, v) => self.concat_segs(&[
                        self.seg_of(self.raw_name(*k)),
                        Seg::byte(b'='),
                        self.expr_seg(*v, 0),
                    ]),
                    TableField::KVar(k, v) => {
                        if let Node::Str(raw) = &self.nodes[*k as usize] {
                            if let Some(key) = plain_name_from_string_literal(raw) {
                                return self.concat_segs(&[
                                    self.seg_of(&key),
                                    Seg::byte(b'='),
                                    self.expr_seg(*v, 0),
                                ]);
                            }
                        }
                        let key = self.bracket_key_seg(*k);
                        self.concat_segs(&[
                            Seg::byte(b'['),
                            key,
                            Seg::byte(b']'),
                            Seg::byte(b'='),
                            self.expr_seg(*v, 0),
                        ])
                    }
                });
                let inner = self.join_comma_segs(f_segs);
                Seg {
                    len: inner.len + 2,
                    first: b'{',
                    last: b'}',
                    ends_with_num: false,
                }
            }
            Node::Function { .. } => self.function_expr_seg(id),
            _ => unreachable!("unknown expression node in size"),
        }
    }

    #[inline(always)]
    fn expr_list_seg(&self, ids: &[NodeId]) -> Seg {
        if ids.is_empty() {
            return Seg::ZERO;
        }
        if ids.len() == 1 {
            return self.expr_seg(ids[0], 0);
        }
        self.join_comma_segs(ids.iter().map(|a| self.expr_seg(*a, 0)))
    }

    fn stat_seg(&self, id: NodeId) -> Seg {
        let node = &self.nodes[id as usize];
        match node {
            Node::Break => self.seg_of("break"),
            Node::Goto(name) => {
                self.concat_segs(&[self.seg_of("goto "), self.seg_of(self.raw_name(*name))])
            }
            Node::Label(name) => self.concat_segs(&[
                self.seg_of("::"),
                self.seg_of(self.raw_name(*name)),
                self.seg_of("::"),
            ]),
            Node::Do(b) => self.cat_seg(
                self.cat_seg(self.seg_of("do"), self.block_seg(*b)),
                self.seg_of("end"),
            ),
            Node::While(e, b) => {
                let head = self.cat_seg(self.seg_of("while"), self.expr_seg(*e, 0));
                let head = self.cat_seg(head, self.seg_of("do"));
                self.cat_seg(self.cat_seg(head, self.block_seg(*b)), self.seg_of("end"))
            }
            Node::Repeat(b, e) => {
                let head = self.cat_seg(self.seg_of("repeat"), self.block_seg(*b));
                let tail = self.cat_seg(self.seg_of("until"), self.expr_seg(*e, 0));
                self.cat_seg(head, tail)
            }
            Node::If(arms, eb) => {
                if arms.is_empty() {
                    // 空 if は不変条件違反として呼び出し側が検出できるよう
                    // 記録して打ち切る（arms[0] を引くとここで panic する）。
                    self.empty_if.set(true);
                    return Seg::ZERO;
                }
                let c0 = arms[0].cond;
                let b0 = arms[0].body;
                let head = self.cat_seg(self.seg_of("if"), self.expr_seg(c0, 0));
                let head = self.cat_seg(head, self.seg_of("then"));
                let mut out = self.cat_seg(head, self.block_seg(b0));
                for arm in arms.iter().skip(1) {
                    out = self.cat_seg(out, self.seg_of("elseif"));
                    out = self.cat_seg(out, self.expr_seg(arm.cond, 0));
                    out = self.cat_seg(out, self.seg_of("then"));
                    out = self.cat_seg(out, self.block_seg(arm.body));
                }
                if let Some(e) = eb {
                    let is_empty = matches!(
                        &self.nodes[*e as usize],
                        Node::Block(statements) if statements.is_empty()
                    );
                    if !is_empty {
                        out = self.cat_seg(out, self.seg_of("else"));
                        out = self.cat_seg(out, self.block_seg(*e));
                    }
                }
                self.cat_seg(out, self.seg_of("end"))
            }
            Node::Fornum(name, a, b, c, body) => {
                let step = match c {
                    Some(step) if !is_int_one_step(self.ast, *step) => {
                        self.concat_segs(&[Seg::byte(b','), self.expr_seg(*step, 0)])
                    }
                    _ => Seg::ZERO,
                };
                let header = self.concat_segs(&[
                    self.seg_of("for "),
                    self.name_seg(id, NameSite::Binding(0), *name),
                    Seg::byte(b'='),
                    self.expr_seg(*a, 0),
                    Seg::byte(b','),
                    self.expr_seg(*b, 0),
                    step,
                ]);
                let header = self.cat_seg(header, self.seg_of("do"));
                self.cat_seg(
                    self.cat_seg(header, self.block_seg(*body)),
                    self.seg_of("end"),
                )
            }
            Node::Forin(names, es, body) => {
                let n_segs = names
                    .iter()
                    .enumerate()
                    .map(|(index, n)| self.name_seg(id, NameSite::Binding(index as u32), *n));
                let e_segs = es.iter().map(|e| self.expr_seg(*e, 0));
                let header = self.concat_segs(&[
                    self.seg_of("for "),
                    self.join_comma_segs(n_segs),
                    self.seg_of(" in"),
                ]);
                let header = self.cat_seg(header, self.join_comma_segs(e_segs));
                let header = self.cat_seg(header, self.seg_of("do"));
                self.cat_seg(
                    self.cat_seg(header, self.block_seg(*body)),
                    self.seg_of("end"),
                )
            }
            Node::Funcstat(target, fn_) => self.concat_segs(&[
                self.seg_of("function "),
                self.target_seg(*target),
                self.function_tail_seg(*fn_),
            ]),
            Node::Localfunc(name, fn_) => self.concat_segs(&[
                self.seg_of("local function "),
                self.name_seg(id, NameSite::Binding(0), *name),
                self.function_tail_seg(*fn_),
            ]),
            Node::Local(names, es) => {
                let n_segs = names
                    .iter()
                    .enumerate()
                    .map(|(index, n)| self.name_seg(id, NameSite::Binding(index as u32), *n));
                let keep = trimmed_nil_rhs_len(self.ast, names.len(), es, true);
                if keep == 0 {
                    self.concat_segs(&[self.seg_of("local "), self.join_comma_segs(n_segs)])
                } else {
                    self.concat_segs(&[
                        self.seg_of("local "),
                        self.join_comma_segs(n_segs),
                        Seg::byte(b'='),
                        self.expr_list_seg(&es[..keep]),
                    ])
                }
            }
            Node::Return(es) => {
                if es.is_empty() {
                    return self.seg_of("return");
                }
                self.cat_seg(self.seg_of("return"), self.expr_list_seg(es))
            }
            Node::Callstat(e) => self.expr_seg(*e, 0),
            Node::Assign(vs, es) => {
                let keep = trimmed_nil_rhs_len(self.ast, vs.len(), es, false);
                self.concat_segs(&[
                    self.expr_list_seg(vs),
                    Seg::byte(b'='),
                    self.expr_list_seg(&es[..keep]),
                ])
            }
            _ => unreachable!("unknown statement node in size"),
        }
    }

    fn measure_size(&self, root: NodeId) -> usize {
        self.block_seg(root).len
    }
}

/// `measure_size` と同時に、空の arms を持つ if 文が木に残っていないかも
/// 返す。サイズ計測は到達可能な全ての文を走査するため、不変条件検査を
/// 同じ走査に同乗させられる（従来は `walk` による独立した全木走査で
/// 検査していた）。空 if がある場合のサイズ値は不変条件違反で呼び出し側が
/// 破棄するため、意味を持たない。
pub fn measure_size_with_empty_if_check(ast: &Ast, root: NodeId) -> (usize, bool) {
    let ctx = SizeCtx::new(ast, NoNames);
    let size = ctx.measure_size(root);
    (size, ctx.empty_if.get())
}

/// measureSize 相当。root は block ノードであること。
pub fn measure_size(ast: &Ast, root: NodeId) -> usize {
    SizeCtx::new(ast, NoNames).measure_size(root)
}

/// measureExpr 相当。単一式のサイズを返す。
pub fn measure_expr(ast: &Ast, id: NodeId) -> usize {
    SizeCtx::new(ast, NoNames).expr_seg(id, 0).len
}

/// 文単位のサイズ（デバッグ・テスト用）。
pub fn measure_stmt(ast: &Ast, id: NodeId) -> usize {
    SizeCtx::new(ast, NoNames).stat_seg(id).len
}

/// Exact size using alternate spellings for selected identifier occurrences.
/// This avoids constructing a renamed AST for cost-only measurements.
pub fn measure_size_with_names(ast: &Ast, root: NodeId, names: &dyn SizeNameResolver) -> usize {
    SizeCtx::new(ast, WithNames(names)).measure_size(root)
}

/// Statement size with explicit identifier/callee substitutions, without AST mutation.
pub fn measure_stmt_with_names(ast: &Ast, node: NodeId, names: &dyn SizeNameResolver) -> usize {
    SizeCtx::new(ast, WithNames(names)).stat_seg(node).len
}
/// Expression size with explicit identifier/callee substitutions, without AST mutation.
pub fn measure_expr_with_names(ast: &Ast, node: NodeId, names: &dyn SizeNameResolver) -> usize {
    SizeCtx::new(ast, WithNames(names)).expr_seg(node, 0).len
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::ast::Node;
    use crate::parser::parse_source;

    #[test]
    fn empty_if_check_matches_measure_size_on_valid_trees() {
        for source in [
            "if true then return 1 end",
            "local x = 1\nif x then x = 2 else x = 3 end\nreturn x",
            "while true do if false then break end end",
        ] {
            let (ast, root) = parse_source(source).expect("parse ok");
            let (size, empty) = measure_size_with_empty_if_check(&ast, root);
            assert_eq!(size, measure_size(&ast, root), "{source}");
            assert!(!empty, "{source}");
        }
    }

    #[test]
    fn empty_if_check_detects_emptied_if_without_panicking() {
        let (mut ast, root) = parse_source("if true then return 1 end").expect("parse ok");
        let mut targets = vec![];
        crate::ast_utils::walk(&ast, root, &mut |id| {
            if matches!(ast.node(id), Node::If(_, _)) {
                targets.push(id);
            }
        });
        assert_eq!(targets.len(), 1);
        let eb = match ast.node(targets[0]) {
            Node::If(_, eb) => *eb,
            _ => unreachable!(),
        };
        ast.nodes[targets[0] as usize] = Node::If(vec![], eb);
        let (_size, empty) = measure_size_with_empty_if_check(&ast, root);
        assert!(empty);
    }

    fn assert_measure_matches_print(source: &str) {
        let (ast, root) = parse_source(source).expect("parse ok");
        let printed = crate::print::Printer::new(&ast, false).output(root);
        assert_eq!(
            measure_size(&ast, root),
            printed.len(),
            "measure/print diverged for {source:?}: printed {printed:?}"
        );
    }

    /// Regression: the printer merges a run of consecutive `local`
    /// statements into one statement at block level (and drops dead `if`
    /// statements before grouping), but size measurement counted every
    /// statement separately, overcounting each merged run by one
    /// `local ` per extra member (StormMin v0.4.0 regression cycle:
    /// printed 35 / measured 41 on the minimal case). Measurement must
    /// mirror the printer's block pipeline exactly, including every
    /// condition that blocks a merge.
    #[test]
    fn measure_matches_print_for_block_level_merges() {
        for source in [
            // Plain mergeable runs.
            "local a=1 local b=2 return a+b",
            "local a=1 local b=2 local c=3 return a+b+c",
            "local a=1 local b return a",
            "function f() local a=1 local b=2 return a+b end return f()",
            "do local a=1 local b=2 end return 0",
            "if x then local a=1 local b=2 end return 0",
            // Trailing literal nils are trimmed before the merge decision.
            "local a=1,nil local b=2 return b",
            // A dead `if` between locals is dropped before grouping.
            "local a=1 if true then end local b=2 return a+b",
            "if 1 then end return 2",
            // Merge blocked: repeated name.
            "local a=1 local a=2 return a",
            // Merge blocked: an initializer mentions an earlier group name.
            "local a=1 local b=a return b",
            // Merge blocked: first member is not exactly one value per name.
            "local a,b=1 local c=2 return c",
            // Merge blocked: empty member after a call initializer.
            "local a=f() local b return a",
            // Runs do not cross other statements.
            "local a=1 a=3 local b=2 return b",
        ] {
            assert_measure_matches_print(source);
        }
    }

    /// The block-level transforms are the known divergence class; this
    /// sweep pins measure == printed length across the statement and
    /// expression constructs the size model covers, so a future printer
    /// or size change that reopens a divergence fails here.
    #[test]
    fn measure_matches_print_across_constructs() {
        for source in [
            "local t={1,2,x=3,[\"k\"]=4} return t.x",
            "local s=\"a\"..\"b\" return s",
            "local s=\"a\\nb\" return s",
            "for i=1,10,2 do print(i) end",
            "for k,v in pairs({}) do print(k,v) end",
            "while true do break end",
            "repeat local x=1 until x>0",
            "if a then return 1 elseif b then return 2 else return 3 end",
            "local f=function(a,...) return a end return f(1,2)",
            "goto skip ::skip:: return",
            "local a,b,c=1,2 return a",
            "x={f(1),g(2)} return x",
            "a.b.c(1):d(2) return a",
            "return 1,2,3",
            "local a=-1 local b=2^-3 return a+b",
            "local x=1 (print)(x)",
            "local a=1 local b=2 return function() return a+b end",
        ] {
            assert_measure_matches_print(source);
        }
    }

    #[test]
    fn s07_measure_size_matches_printer_for_empty_else_step_one_and_left_nested_right_assoc() {
        for src in [
            "if x then y() else end",
            "for i=1,10,1 do x=i end",
            "for i=1,10,(1) do x=i end",
            "for i=1,10,0x1 do x=i end",
            "for i=1,10,1.0 do x=i end",
        ] {
            let (ast, root) = crate::parser::parse_source(src).unwrap();
            let printed = crate::print::Printer::new(&ast, false).output(root);
            assert_eq!(
                measure_size(&ast, root),
                printed.len(),
                "mismatch for {src:?} -> {printed:?}"
            );
        }

        // Bare left-nested `..` and `^` (without Paren wrapper)
        for op in ["..", "^"] {
            let mut ast = Ast::new();
            let a = ast.name("a");
            let b = ast.name("b");
            let c = ast.name("c");
            let inner = ast.bin(op, a, b);
            let outer = ast.bin(op, inner, c);
            let ret = ast.ret(vec![outer]);
            let root = ast.block(vec![ret]);
            let printed = crate::print::Printer::new(&ast, false).output(root);
            assert_eq!(
                measure_size(&ast, root),
                printed.len(),
                "mismatch for bare left-nested {op}: {printed:?}"
            );
        }
    }

    #[test]
    fn r1_measure_size_matches_printer_after_concat_numeric_boundary() {
        for src in [
            "return x .. 1. and 2",
            "return x .. 0x1. and 2",
            "return x .. 0x10000000000000a .. y",
            "return x .. a .. y",
        ] {
            assert_measure_matches_print(src);
        }
    }
}
