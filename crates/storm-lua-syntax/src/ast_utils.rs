//! AST traversal and structural rewrite operations.

// Canonical arena AST traversal/rewrite utilities.
//
// mapNode / mapBlocks / walk を NodeId arena に対して実装する。
//
// 構造共有（restricted in-place, D-29）: パスは `&Ast → &mut Ast` を一度だけ deep コピー
// した後、NodeId を維持したままノードを書き換える。map_node は子を再帰的に写し、
// 子が変わったら自分のスロット（NodeId）をそのまま再利用して書換えるため、
// NodeId が構造のダンダリング（親→子参照）を生まない。fn が新ノードを返す場合は
// arena 末尾へ push して返す。

use crate::ast::{Ast, IfArm, Node, NodeId, SymbolId, TableField};

#[inline(always)]
fn is_leaf(node: &Node) -> bool {
    matches!(
        node,
        Node::Break
            | Node::Goto(_)
            | Node::Label(_)
            | Node::Nil
            | Node::Bool(_)
            | Node::Vararg
            | Node::Num(_)
            | Node::Str(_)
            | Node::Name(_)
    )
}

// Internal walkers snapshot child IDs up front so callbacks may inspect or
// mutate parent slots, while avoiding heap allocations for copy-only and small
// common node shapes. Unknown low-level operator spellings retain an owned
// snapshot and are never normalized.
enum ChildSnapshot {
    Unary(std::borrow::Cow<'static, str>, NodeId),
    Binary(std::borrow::Cow<'static, str>, NodeId, NodeId),
    Do(NodeId),
    While(NodeId, NodeId),
    Repeat(NodeId, NodeId),
    Funcstat(NodeId, NodeId),
    Localfunc(SymbolId, NodeId),
    Callstat(NodeId),
    Paren(NodeId),
    Index(NodeId, NodeId, bool),
    Methodname(NodeId, SymbolId),
    Fornum(SymbolId, NodeId, NodeId, Option<NodeId>, NodeId),
    Assign1(NodeId, NodeId),
    Return0,
    Return1(NodeId),
    CallSmall(NodeId, [NodeId; 4], u8, Option<SymbolId>),
    If1(NodeId, NodeId, Option<NodeId>),
    BlockSmall([NodeId; 8], u8),
    Other(Node),
}

#[inline]
fn operator_snapshot(op: &str) -> std::borrow::Cow<'static, str> {
    use std::borrow::Cow;
    match op {
        "+" => Cow::Borrowed("+"),
        "-" => Cow::Borrowed("-"),
        "*" => Cow::Borrowed("*"),
        "/" => Cow::Borrowed("/"),
        "//" => Cow::Borrowed("//"),
        "%" => Cow::Borrowed("%"),
        "^" => Cow::Borrowed("^"),
        ".." => Cow::Borrowed(".."),
        "==" => Cow::Borrowed("=="),
        "~=" => Cow::Borrowed("~="),
        "<" => Cow::Borrowed("<"),
        ">" => Cow::Borrowed(">"),
        "<=" => Cow::Borrowed("<="),
        ">=" => Cow::Borrowed(">="),
        "and" => Cow::Borrowed("and"),
        "or" => Cow::Borrowed("or"),
        "not" => Cow::Borrowed("not"),
        "#" => Cow::Borrowed("#"),
        "~" => Cow::Borrowed("~"),
        "&" => Cow::Borrowed("&"),
        "|" => Cow::Borrowed("|"),
        "<<" => Cow::Borrowed("<<"),
        ">>" => Cow::Borrowed(">>"),
        _ => Cow::Owned(op.to_owned()),
    }
}

impl ChildSnapshot {
    #[inline]
    fn new(node: &Node) -> Self {
        match node {
            Node::Un(op, child) => Self::Unary(operator_snapshot(op), *child),
            Node::Bin(op, left, right) => Self::Binary(operator_snapshot(op), *left, *right),
            Node::Do(b) => Self::Do(*b),
            Node::While(e, b) => Self::While(*e, *b),
            Node::Repeat(b, e) => Self::Repeat(*b, *e),
            Node::Funcstat(t, f) => Self::Funcstat(*t, *f),
            Node::Localfunc(s, f) => Self::Localfunc(*s, *f),
            Node::Callstat(e) => Self::Callstat(*e),
            Node::Paren(e) => Self::Paren(*e),
            Node::Index(o, k, dot) => Self::Index(*o, *k, *dot),
            Node::Methodname(o, s) => Self::Methodname(*o, *s),
            Node::Fornum(s, a, b, c, body) => Self::Fornum(*s, *a, *b, *c, *body),
            Node::Assign(vs, es) if vs.len() == 1 && es.len() == 1 => Self::Assign1(vs[0], es[0]),
            Node::Return(es) if es.is_empty() => Self::Return0,
            Node::Return(es) if es.len() == 1 => Self::Return1(es[0]),
            Node::Call(func, args, method) if args.len() <= 4 => {
                let mut buf = [0u32; 4];
                buf[..args.len()].copy_from_slice(args);
                Self::CallSmall(*func, buf, args.len() as u8, *method)
            }
            Node::If(arms, eb) if arms.len() == 1 => Self::If1(arms[0].cond, arms[0].body, *eb),
            Node::Block(ss) if ss.len() <= 8 => {
                let mut buf = [0u32; 8];
                buf[..ss.len()].copy_from_slice(ss);
                Self::BlockSmall(buf, ss.len() as u8)
            }
            _ => Self::Other(node.clone()),
        }
    }

    #[inline]
    fn map<F: FnMut(NodeId) -> NodeId + ?Sized>(self, f: &mut F) -> Option<Node> {
        match self {
            Self::Unary(op, child) => {
                let next = f(child);
                (next != child).then(|| Node::Un(op.into_owned(), next))
            }
            Self::Binary(op, left, right) => {
                let a = f(left);
                let b = f(right);
                (a != left || b != right).then(|| Node::Bin(op.into_owned(), a, b))
            }
            Self::Do(b) => {
                let nb = f(b);
                (nb != b).then_some(Node::Do(nb))
            }
            Self::While(e, b) => {
                let ne = f(e);
                let nb = f(b);
                (ne != e || nb != b).then_some(Node::While(ne, nb))
            }
            Self::Repeat(b, e) => {
                let nb = f(b);
                let ne = f(e);
                (nb != b || ne != e).then_some(Node::Repeat(nb, ne))
            }
            Self::Funcstat(t, fn_) => {
                let nt = f(t);
                let nf = f(fn_);
                (nt != t || nf != fn_).then_some(Node::Funcstat(nt, nf))
            }
            Self::Localfunc(s, fn_) => {
                let nf = f(fn_);
                (nf != fn_).then_some(Node::Localfunc(s, nf))
            }
            Self::Callstat(e) => {
                let ne = f(e);
                (ne != e).then_some(Node::Callstat(ne))
            }
            Self::Paren(e) => {
                let ne = f(e);
                (ne != e).then_some(Node::Paren(ne))
            }
            Self::Index(o, k, dot) => {
                let no = f(o);
                let nk = f(k);
                (no != o || nk != k).then_some(Node::Index(no, nk, dot))
            }
            Self::Methodname(o, s) => {
                let no = f(o);
                (no != o).then_some(Node::Methodname(no, s))
            }
            Self::Fornum(s, a, b, c, body) => {
                let na = f(a);
                let nb = f(b);
                let nc = c.map(&mut *f);
                let nbody = f(body);
                (na != a || nb != b || nc != c || nbody != body)
                    .then_some(Node::Fornum(s, na, nb, nc, nbody))
            }
            Self::Assign1(v, e) => {
                let nv = f(v);
                let ne = f(e);
                (nv != v || ne != e).then(|| Node::Assign(vec![nv], vec![ne]))
            }
            Self::Return0 => None,
            Self::Return1(e) => {
                let ne = f(e);
                (ne != e).then(|| Node::Return(vec![ne]))
            }
            Self::CallSmall(func, mut args, len, method) => {
                let nfunc = f(func);
                let mut changed = nfunc != func;
                let n = len as usize;
                for slot in &mut args[..n] {
                    let mapped = f(*slot);
                    changed |= mapped != *slot;
                    *slot = mapped;
                }
                changed.then(|| Node::Call(nfunc, args[..n].to_vec(), method))
            }
            Self::If1(cond, body, eb) => {
                let nc = f(cond);
                let nb = f(body);
                let neb = eb.map(f);
                (nc != cond || nb != body || neb != eb)
                    .then(|| Node::If(vec![IfArm { cond: nc, body: nb }], neb))
            }
            Self::BlockSmall(mut ss, len) => {
                let mut changed = false;
                let n = len as usize;
                for slot in &mut ss[..n] {
                    let mapped = f(*slot);
                    changed |= mapped != *slot;
                    *slot = mapped;
                }
                changed.then(|| Node::Block(ss[..n].to_vec()))
            }
            Self::Other(node) => {
                let (node, changed) = map_owned_children(node, f);
                changed.then_some(node)
            }
        }
    }
}

/// 全ノードを写す（TS mapNode）。
/// 子を再帰的に写してから fn_ を現在ノードへ適用し、その戻り id を返す。
#[inline]
pub fn map_node(
    ast: &mut Ast,
    id: NodeId,
    fn_: &mut dyn FnMut(&mut Ast, NodeId) -> NodeId,
) -> NodeId {
    map_node_impl(ast, id, fn_)
}

fn map_node_impl<F: FnMut(&mut Ast, NodeId) -> NodeId + ?Sized>(
    ast: &mut Ast,
    id: NodeId,
    fn_: &mut F,
) -> NodeId {
    if is_leaf(ast.node(id)) {
        return fn_(ast, id);
    }
    let snapshot = ChildSnapshot::new(ast.node(id));
    if let Some(node) = snapshot.map(&mut |c| map_node_impl(ast, c, fn_)) {
        ast.nodes.rewrite(id, node, "child-rewrite");
    }
    fn_(ast, id)
}

/// block ノードにのみ block_fn を適用する（TS mapBlocks）。
/// root 自体は適用対象とせず、入れ子の block にのみ適用する。
#[inline]
pub fn map_blocks(
    ast: &mut Ast,
    id: NodeId,
    block_fn: &mut dyn FnMut(&mut Ast, NodeId) -> NodeId,
) -> NodeId {
    map_blocks_impl(ast, id, block_fn)
}

fn map_blocks_impl<F: FnMut(&mut Ast, NodeId) -> NodeId + ?Sized>(
    ast: &mut Ast,
    id: NodeId,
    block_fn: &mut F,
) -> NodeId {
    if is_leaf(ast.node(id)) {
        return id;
    }
    let snapshot = ChildSnapshot::new(ast.node(id));
    if let Some(node) = snapshot.map(&mut |c| apply_blocks(ast, c, block_fn)) {
        ast.nodes.rewrite(id, node, "child-rewrite");
    }
    id
}

/// block のとき block_fn、それ以外は子を再帰的に写す。
fn apply_blocks<F: FnMut(&mut Ast, NodeId) -> NodeId + ?Sized>(
    ast: &mut Ast,
    id: NodeId,
    block_fn: &mut F,
) -> NodeId {
    if matches!(ast.nodes[id as usize], Node::Block(_)) {
        block_fn(ast, id)
    } else {
        if is_leaf(ast.node(id)) {
            return id;
        }
        let snapshot = ChildSnapshot::new(ast.node(id));
        if let Some(node) = snapshot.map(&mut |c| apply_blocks(ast, c, block_fn)) {
            ast.nodes.rewrite(id, node, "child-rewrite");
        }
        id
    }
}

/// Rewrite a borrowed node without mutating its source. Single-pass mapping
/// avoids cloning vectors only to overwrite their elements immediately after.
#[inline]
pub fn map_children(node: &Node, f: &mut dyn FnMut(NodeId) -> NodeId) -> (Node, bool) {
    let mut changed = false;
    let mut visit = |id: NodeId| -> NodeId {
        let mapped = f(id);
        changed |= mapped != id;
        mapped
    };
    let out = match node {
        Node::Block(ids) => Node::Block(ids.iter().map(|&id| visit(id)).collect()),
        Node::Local(names, ids) => {
            Node::Local(names.clone(), ids.iter().map(|&id| visit(id)).collect())
        }
        Node::Return(ids) => Node::Return(ids.iter().map(|&id| visit(id)).collect()),
        Node::Do(id) => Node::Do(visit(*id)),
        Node::Localfunc(s, id) => Node::Localfunc(*s, visit(*id)),
        Node::Callstat(id) => Node::Callstat(visit(*id)),
        Node::Function(ps, var, id) => Node::Function(ps.clone(), *var, visit(*id)),
        Node::Un(op, id) => Node::Un(op.clone(), visit(*id)),
        Node::Paren(id) => Node::Paren(visit(*id)),
        Node::Methodname(id, s) => Node::Methodname(visit(*id), *s),
        Node::While(a, b) => Node::While(visit(*a), visit(*b)),
        Node::Repeat(a, b) => Node::Repeat(visit(*a), visit(*b)),
        Node::Funcstat(a, b) => Node::Funcstat(visit(*a), visit(*b)),
        Node::Bin(op, a, b) => Node::Bin(op.clone(), visit(*a), visit(*b)),
        Node::Index(a, b, dot) => Node::Index(visit(*a), visit(*b), *dot),
        Node::If(arms, otherwise) => {
            let mut new_arms = Vec::with_capacity(arms.len());
            for arm in arms {
                let cond = visit(arm.cond);
                let body = visit(arm.body);
                new_arms.push(IfArm { cond, body });
            }
            let new_else = otherwise.map(&mut visit);
            Node::If(new_arms, new_else)
        }
        Node::Fornum(s, a, b, c, body) => {
            let na = visit(*a);
            let nb = visit(*b);
            let nc = c.map(&mut visit);
            let nbody = visit(*body);
            Node::Fornum(*s, na, nb, nc, nbody)
        }
        Node::Forin(names, values, body) => {
            let new_values = values.iter().map(|&v| visit(v)).collect();
            let new_body = visit(*body);
            Node::Forin(names.clone(), new_values, new_body)
        }
        Node::Assign(targets, values) => {
            let new_targets = targets.iter().map(|&t| visit(t)).collect();
            let new_values = values.iter().map(|&v| visit(v)).collect();
            Node::Assign(new_targets, new_values)
        }
        Node::Table(fields) => {
            let mut new_fields = Vec::with_capacity(fields.len());
            for field in fields {
                match field {
                    TableField::Arr(v) => new_fields.push(TableField::Arr(visit(*v))),
                    TableField::Name(k, v) => new_fields.push(TableField::Name(*k, visit(*v))),
                    TableField::KVar(k, v) => {
                        let nk = visit(*k);
                        let nv = visit(*v);
                        new_fields.push(TableField::KVar(nk, nv));
                    }
                }
            }
            Node::Table(new_fields)
        }
        Node::Call(function, args, method) => {
            let new_fn = visit(*function);
            let new_args = args.iter().map(|&a| visit(a)).collect();
            Node::Call(new_fn, new_args, *method)
        }
        Node::Break
        | Node::Goto(_)
        | Node::Label(_)
        | Node::Nil
        | Node::Bool(_)
        | Node::Vararg
        | Node::Num(_)
        | Node::Str(_)
        | Node::Name(_) => node.clone(),
    };
    (out, changed)
}

/// Reuse the snapshot's vectors/strings while rewriting its child IDs. Never
/// move a live arena slot out: callbacks can inspect or modify the parent slot.
#[inline]
fn map_owned_children<F: FnMut(NodeId) -> NodeId + ?Sized>(
    mut node: Node,
    f: &mut F,
) -> (Node, bool) {
    let mut changed = false;
    let mut visit = |id: &mut NodeId| {
        let mapped = f(*id);
        changed |= mapped != *id;
        *id = mapped;
    };
    match &mut node {
        Node::Block(ids) | Node::Local(_, ids) | Node::Return(ids) => {
            for id in ids {
                visit(id);
            }
        }
        Node::Do(id)
        | Node::Localfunc(_, id)
        | Node::Callstat(id)
        | Node::Function(_, _, id)
        | Node::Un(_, id)
        | Node::Paren(id)
        | Node::Methodname(id, _) => visit(id),
        Node::While(a, b)
        | Node::Repeat(a, b)
        | Node::Funcstat(a, b)
        | Node::Bin(_, a, b)
        | Node::Index(a, b, _) => {
            visit(a);
            visit(b);
        }
        Node::If(arms, otherwise) => {
            for arm in arms {
                visit(&mut arm.cond);
                visit(&mut arm.body);
            }
            if let Some(body) = otherwise {
                visit(body);
            }
        }
        Node::Fornum(_, a, b, c, body) => {
            visit(a);
            visit(b);
            if let Some(c) = c {
                visit(c);
            }
            visit(body);
        }
        Node::Forin(_, values, body) => {
            for value in values {
                visit(value);
            }
            visit(body);
        }
        Node::Assign(targets, values) => {
            for target in targets {
                visit(target);
            }
            for value in values {
                visit(value);
            }
        }
        Node::Table(fields) => {
            for field in fields {
                match field {
                    TableField::Arr(value) | TableField::Name(_, value) => visit(value),
                    TableField::KVar(key, value) => {
                        visit(key);
                        visit(value);
                    }
                }
            }
        }
        Node::Call(function, args, _) => {
            visit(function);
            for arg in args {
                visit(arg);
            }
        }
        Node::Break
        | Node::Goto(_)
        | Node::Label(_)
        | Node::Nil
        | Node::Bool(_)
        | Node::Vararg
        | Node::Num(_)
        | Node::Str(_)
        | Node::Name(_) => {}
    }
    (node, changed)
}

/// 全ノードを走査する。根ノードを含めて fn_ を呼ぶ。
#[inline]
pub fn walk<F: FnMut(NodeId) + ?Sized>(ast: &Ast, root: NodeId, fn_: &mut F) {
    walk_rec(ast, root, fn_);
}

/// TS `Object.entries(node)` と同じフィールド順・キーで子を列挙する。
/// パス内の親コンテキスト判定（parentKey）に使う。メタデータキー
/// （bid/bids/scopeId/write）は Rust では Resolution 側に持つため含めない。
#[inline]
pub fn for_each_child_key(ast: &Ast, id: NodeId, f: &mut dyn FnMut(&'static str, NodeId)) {
    let node = &ast.nodes[id as usize];
    match node {
        Node::Block(ss) => {
            for s in ss {
                f("ss", *s);
            }
        }
        Node::Break
        | Node::Goto(_)
        | Node::Label(_)
        | Node::Nil
        | Node::Bool(_)
        | Node::Vararg
        | Node::Num(_)
        | Node::Str(_)
        | Node::Name(_) => {}
        Node::Do(b) => f("b", *b),
        Node::While(e, b) => {
            f("e", *e);
            f("b", *b);
        }
        Node::Repeat(b, e) => {
            f("b", *b);
            f("e", *e);
        }
        Node::If(arms, eb) => {
            for arm in arms {
                f("c", arm.cond);
                f("b", arm.body);
            }
            if let Some(e) = eb {
                f("eb", *e);
            }
        }
        Node::Fornum(_, a, b, c, body) => {
            f("a", *a);
            f("b", *b);
            if let Some(c) = c {
                f("c", *c);
            }
            f("body", *body);
        }
        Node::Forin(_, es, body) => {
            for e in es {
                f("es", *e);
            }
            f("body", *body);
        }
        Node::Funcstat(target, fn_) => {
            f("target", *target);
            f("fn", *fn_);
        }
        Node::Localfunc(_, fn_) => f("fn", *fn_),
        Node::Local(_, es) => {
            for e in es {
                f("es", *e);
            }
        }
        Node::Return(es) => {
            for e in es {
                f("es", *e);
            }
        }
        Node::Callstat(e) => f("e", *e),
        Node::Assign(vs, es) => {
            for v in vs {
                f("vs", *v);
            }
            for e in es {
                f("es", *e);
            }
        }
        Node::Function(_, _, b) => f("b", *b),
        Node::Table(fs) => {
            for field in fs {
                match field {
                    crate::ast::TableField::Arr(v) => f("fs", *v),
                    crate::ast::TableField::Name(_, v) => f("fs", *v),
                    crate::ast::TableField::KVar(k, v) => {
                        f("fs", *k);
                        f("fs", *v);
                    }
                }
            }
        }
        Node::Un(_, e) => f("e", *e),
        Node::Bin(_, l, r) => {
            f("l", *l);
            f("r", *r);
        }
        Node::Paren(e) => f("e", *e),
        Node::Call(fn_, args, _) => {
            f("fn", *fn_);
            for a in args {
                f("args", *a);
            }
        }
        Node::Index(obj, key, _) => {
            f("obj", *obj);
            f("key", *key);
        }
        Node::Methodname(obj, _) => f("obj", *obj),
    }
}

fn walk_rec<F: FnMut(NodeId) + ?Sized>(ast: &Ast, id: NodeId, fn_: &mut F) {
    fn_(id);
    crate::ast_utils::for_each_child(ast, id, &mut |c| walk_rec(ast, c, fn_));
}

/// 新しい Ast を作り、元の Interner の文字列集合を順序どおり引き継ぐ
/// （SymbolId の整合を保つ。Interner は挿入順で id を割り当てるため）。
pub fn inherit_ast(source: &Ast) -> Ast {
    Ast {
        nodes: source.nodes.empty_like(),
        strings: source.strings.clone(),
    }
}

/// Syntax-only clone for disposable size/ranking trials. It deliberately drops
/// provenance while preserving all NodeId/SymbolId values.
pub fn clone_without_origins(source: &Ast) -> Ast {
    Ast {
        nodes: source.nodes.clone_without_origins(),
        strings: source.strings.clone(),
    }
}

/// Visit direct AST children in evaluation/structural order.
#[inline]
pub fn for_each_child<F: FnMut(NodeId) + ?Sized>(ast: &Ast, id: NodeId, f: &mut F) {
    let node = &ast.nodes[id as usize];
    match node {
        Node::Block(ss) => {
            for s in ss {
                f(*s);
            }
        }
        Node::Break
        | Node::Goto(_)
        | Node::Label(_)
        | Node::Nil
        | Node::Bool(_)
        | Node::Vararg
        | Node::Num(_)
        | Node::Str(_)
        | Node::Name(_) => {}
        Node::Do(b) => f(*b),
        Node::While(e, b) => {
            f(*e);
            f(*b);
        }
        Node::Repeat(b, e) => {
            f(*b);
            f(*e);
        }
        Node::If(arms, eb) => {
            for arm in arms {
                f(arm.cond);
                f(arm.body);
            }
            if let Some(e) = eb {
                f(*e);
            }
        }
        Node::Fornum(_, a, b, c, body) => {
            f(*a);
            f(*b);
            if let Some(c) = c {
                f(*c);
            }
            f(*body);
        }
        Node::Forin(_, es, body) => {
            for e in es {
                f(*e);
            }
            f(*body);
        }
        Node::Funcstat(target, fn_) => {
            f(*target);
            f(*fn_);
        }
        Node::Localfunc(_, fn_) => f(*fn_),
        Node::Local(_, es) => {
            for e in es {
                f(*e);
            }
        }
        Node::Return(es) => {
            for e in es {
                f(*e);
            }
        }
        Node::Callstat(e) => f(*e),
        Node::Assign(vs, es) => {
            for v in vs {
                f(*v);
            }
            for e in es {
                f(*e);
            }
        }
        Node::Function(_, _, b) => f(*b),
        Node::Table(fs) => {
            for field in fs {
                match field {
                    crate::ast::TableField::Arr(v) => f(*v),
                    crate::ast::TableField::Name(_, v) => f(*v),
                    crate::ast::TableField::KVar(k, v) => {
                        f(*k);
                        f(*v);
                    }
                }
            }
        }
        Node::Un(_, e) => f(*e),
        Node::Bin(_, l, r) => {
            f(*l);
            f(*r);
        }
        Node::Paren(e) => f(*e),
        Node::Call(fn_, args, _) => {
            f(*fn_);
            for a in args {
                f(*a);
            }
        }
        Node::Index(obj, key, _) => {
            f(*obj);
            f(*key);
        }
        Node::Methodname(obj, _) => f(*obj),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod leaf_snapshot_tests {
    use super::*;
    use crate::provenance::GeneratedOrigins;
    use crate::{parse_source_with_origins, Printer};
    fn old_node(
        ast: &mut Ast,
        id: NodeId,
        callback: &mut dyn FnMut(&mut Ast, NodeId) -> NodeId,
    ) -> NodeId {
        let node = ast.nodes[id as usize].clone();
        let (node, changed) = map_owned_children(node, &mut |child| old_node(ast, child, callback));
        if changed {
            ast.nodes.rewrite(id, node, "child-rewrite");
        }
        callback(ast, id)
    }
    fn old_blocks(
        ast: &mut Ast,
        id: NodeId,
        callback: &mut dyn FnMut(&mut Ast, NodeId) -> NodeId,
    ) -> NodeId {
        let node = ast.nodes[id as usize].clone();
        let (node, changed) =
            map_owned_children(node, &mut |child| old_apply(ast, child, callback));
        if changed {
            ast.nodes.rewrite(id, node, "child-rewrite");
        }
        id
    }
    fn old_apply(
        ast: &mut Ast,
        id: NodeId,
        callback: &mut dyn FnMut(&mut Ast, NodeId) -> NodeId,
    ) -> NodeId {
        if matches!(ast.nodes[id as usize], Node::Block(_)) {
            callback(ast, id)
        } else {
            old_blocks(ast, id, callback)
        }
    }
    fn exercise(ast: &Ast, root: NodeId, blocks: bool, mode: u32) {
        let mut before = ast.clone();
        let mut after = ast.clone();
        let mut logs = [Vec::new(), Vec::new()];
        let mut roots = [0, 0];
        for (index, target) in [&mut before, &mut after].into_iter().enumerate() {
            let mut callback = |current: &mut Ast, id: NodeId| {
                logs[index].push((id, serde_json::to_value(current.node(id)).unwrap()));
                if mode == 1 {
                    if let Node::Num(value) = current.node(id) {
                        let value = value.clone();
                        let next = current.push(Node::Num(value));
                        current.nodes.derive_from(next, &ast.nodes, id, "copy");
                        return next;
                    }
                }
                if mode == 2 && id != root {
                    // Mutating a parent without changing a child's ID must not
                    // be lost through a stale snapshot when walking that parent.
                    let old = current.node(root).clone();
                    if let Node::Block(mut statements) = old {
                        statements.truncate(1);
                        current
                            .nodes
                            .rewrite(root, Node::Block(statements), "parent-edit");
                    }
                }
                if mode == 3 && matches!(current.node(id), Node::Block(_)) {
                    let copy = current.node(id).clone();
                    let next = current.push(copy);
                    current
                        .nodes
                        .derive_from(next, &ast.nodes, id, "block-copy");
                    return next;
                }
                id
            };
            roots[index] = match (index, blocks) {
                (0, false) => old_node(target, root, &mut callback),
                (0, true) => old_blocks(target, root, &mut callback),
                (_, false) => map_node(target, root, &mut callback),
                (_, true) => map_blocks(target, root, &mut callback),
            };
        }
        assert_eq!(roots[0], roots[1]);
        assert_eq!(logs[0], logs[1]);
        assert_eq!(
            serde_json::to_value(&before).unwrap(),
            serde_json::to_value(&after).unwrap()
        );
        let p = Printer::new(&before, false).output_with_positions(roots[0]);
        let q = Printer::new(&after, false).output_with_positions(roots[1]);
        assert_eq!(p.code, q.code);
        assert_eq!(
            GeneratedOrigins::from_print(&before, &p),
            GeneratedOrigins::from_print(&after, &q)
        );
    }
    #[test]
    fn leaf_elision_preserves_visit_order_mutable_parent_callbacks_and_exact_origins() {
        for text in [
            "local x=1 local y='雪😀' function f(a,...)if a then return x,... else return y end end output.setNumber(1,f(true))",
            "local t={a=1,[2]=3,4} for i=1,3 do t[i]=i end while false do break end repeat t.a=t.a+1 until true",
            "do local x=2 do output.setNumber(1,x)end end return false,nil",
            "",
        ] {
            let (ast,root)=parse_source_with_origins("tree.lua",text).unwrap();
            for blocks in [false,true] {for mode in 0..4 {exercise(&ast,root,blocks,mode);}}
        }
    }
}

#[cfg(test)]
mod operator_snapshot_tests {
    use super::*;
    #[test]
    fn private_snapshot_never_normalizes_operator_spelling_or_reorders_children() {
        for op in [
            "+",
            "-",
            "*",
            "/",
            "//",
            "%",
            "^",
            "..",
            "==",
            "~=",
            "<",
            ">",
            "<=",
            ">=",
            "and",
            "or",
            "not",
            "#",
            "~",
            "&",
            "|",
            "<<",
            ">>",
            "",
            "unexpected",
            "雪😀",
        ] {
            let binary = Node::Bin(op.to_owned(), 7, 11);
            let mut visits = Vec::new();
            assert!(ChildSnapshot::new(&binary)
                .map(&mut |child| {
                    visits.push(child);
                    child
                })
                .is_none());
            assert_eq!(visits, [7, 11]);
            visits.clear();
            let changed = ChildSnapshot::new(&binary).map(&mut |child| {
                visits.push(child);
                child + 1
            });
            assert!(matches!(changed,Some(Node::Bin(ref text,8,12)) if text==op));
            assert_eq!(visits, [7, 11]);
            let unary = Node::Un(op.to_owned(), 5);
            assert!(ChildSnapshot::new(&unary).map(&mut |child| child).is_none());
            assert!(
                matches!(ChildSnapshot::new(&unary).map(&mut |child|child+1),Some(Node::Un(ref text,6)) if text==op)
            );
        }
    }
}

#[cfg(test)]
#[allow(clippy::type_complexity)]
mod ast_utils_signature_tests {
    use super::{for_each_child_key, map_blocks, map_children, map_node};
    use crate::ast::{Ast, Node, NodeId};

    #[test]
    fn ast_utils_public_signatures_preserved() {
        let _a: fn(&mut Ast, NodeId, &mut dyn FnMut(&mut Ast, NodeId) -> NodeId) -> NodeId =
            map_node;
        let _b: fn(&mut Ast, NodeId, &mut dyn FnMut(&mut Ast, NodeId) -> NodeId) -> NodeId =
            map_blocks;
        let _c: fn(&Node, &mut dyn FnMut(NodeId) -> NodeId) -> (Node, bool) = map_children;
        let _d: fn(&Ast, NodeId, &mut dyn FnMut(&'static str, NodeId)) = for_each_child_key;
    }
}
