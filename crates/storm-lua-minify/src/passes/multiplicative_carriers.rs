//! Multiplicative carrier reassociation
//! (`passes/immutable-values.ts::reuseMultiplicativeCarriers`).
//!
//! A stable root product such as `tau=math.pi*2` may replace the same factor
//! subset inside a larger function-local product (`x*math.pi*2` -> `x*tau`).
//! Factor equality includes resolved BindingIds, so shadowed names cannot
//! collide. Each round measures the 48 highest-estimate opportunities after
//! scope renaming and accepts only the smallest strict improvement.

use crate::pass::PassResult;
use crate::scope_rename::measure_renamed_size;
use storm_lua_analysis::effects::EffectAnalyzer;
use storm_lua_analysis::resolver::{resolve, BindingId, BindingKind, Resolution};
use storm_lua_syntax::ast::{Ast, Node, NodeId, SymbolId};
use storm_lua_syntax::size::measure_expr;

#[derive(Clone)]
struct Carrier {
    symbol: SymbolId,
    decl_node: Option<NodeId>,
    factor_keys: Vec<String>,
    expression: NodeId,
    /// Root statement index that binds a global carrier; `None` for local carriers.
    root_index: Option<usize>,
    /// Root statement index that declares a local carrier; `None` for global carriers.
    local_index: Option<usize>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum FnKey {
    Named(BindingId),
    Chain(String),
}

#[derive(Default)]
struct FnRefs {
    keys: std::collections::HashSet<FnKey>,
    dynamic: bool,
}

/// Chunk load-order reachability guard (matching `immutable_values::LoadOrderGuard`):
/// identifies functions that may execute during chunk load up to and including a
/// global carrier's assignment statement, so the carrier is never substituted into
/// a function that could run while the global is still `nil`.
struct LoadOrderGuard {
    fn_scope: std::collections::HashMap<NodeId, FnKey>,
    named_root: std::collections::HashMap<BindingId, usize>,
    chain_root: std::collections::HashMap<String, usize>,
    stmt_refs: Vec<FnRefs>,
    body_refs: std::collections::HashMap<FnKey, FnRefs>,
}

fn chain_key(ast: &Ast, node: NodeId) -> Option<String> {
    match ast.node(node) {
        Node::Name(symbol) => Some(ast.strings.get(*symbol).to_string()),
        Node::Paren(inner) => chain_key(ast, *inner),
        Node::Index(object, key, _) => {
            let Node::Str(field) = ast.node(*key) else {
                return None;
            };
            Some(format!("{}.{}", chain_key(ast, *object)?, field.as_ref()))
        }
        Node::Methodname(object, name) => Some(format!(
            "{}.{}",
            chain_key(ast, *object)?,
            ast.strings.get(*name)
        )),
        _ => None,
    }
}

fn scan_load_refs(
    ast: &Ast,
    resolution: &Resolution,
    analyzer: &EffectAnalyzer<'_>,
    named: &std::collections::HashSet<BindingId>,
    chains: &std::collections::HashSet<String>,
    node: NodeId,
    refs: &mut FnRefs,
) {
    match ast.node(node) {
        Node::Function(..) => return,
        Node::Funcstat(_, _) => return,
        Node::Localfunc(_, _) => return,
        Node::Call(callee, args, _) => {
            let inner = without_parens(ast, *callee);
            if analyzer.resolve_builtin_reference(inner).is_none() {
                let mut matched = false;
                if matches!(ast.node(inner), Node::Name(_)) {
                    if let Some(bid) = node_bid(resolution, inner) {
                        if named.contains(&bid) {
                            refs.keys.insert(FnKey::Named(bid));
                            matched = true;
                        }
                    }
                }
                if !matched {
                    if let Some(chain) = chain_key(ast, inner) {
                        if chains.contains(&chain) {
                            refs.keys.insert(FnKey::Chain(chain));
                            matched = true;
                        }
                    }
                }
                if !matched {
                    refs.dynamic = true;
                }
            }
            for arg in args {
                scan_load_refs(ast, resolution, analyzer, named, chains, *arg, refs);
            }
            return;
        }
        Node::Name(_) => {
            if let Some(bid) = node_bid(resolution, node) {
                if named.contains(&bid) {
                    refs.keys.insert(FnKey::Named(bid));
                }
            }
            return;
        }
        Node::Index(..) | Node::Methodname(..) => {
            if let Some(chain) = chain_key(ast, node) {
                if chains.contains(&chain) {
                    refs.keys.insert(FnKey::Chain(chain));
                }
            }
        }
        _ => {}
    }
    storm_lua_syntax::ast_utils::for_each_child_key(ast, node, &mut |_, child| {
        scan_load_refs(ast, resolution, analyzer, named, chains, child, refs);
    });
}

impl LoadOrderGuard {
    fn analyze(
        ast: &Ast,
        resolution: &Resolution,
        analyzer: &EffectAnalyzer<'_>,
        root: NodeId,
    ) -> Self {
        let mut fn_scope = std::collections::HashMap::new();
        let mut named_root = std::collections::HashMap::<BindingId, usize>::new();
        let mut chain_root = std::collections::HashMap::<String, usize>::new();
        let mut bodies: Vec<(FnKey, NodeId)> = Vec::new();

        #[allow(clippy::too_many_arguments)]
        fn record(
            fn_scope: &mut std::collections::HashMap<NodeId, FnKey>,
            named_root: &mut std::collections::HashMap<BindingId, usize>,
            chain_root: &mut std::collections::HashMap<String, usize>,
            bodies: &mut Vec<(FnKey, NodeId)>,
            function: NodeId,
            key: FnKey,
            body: NodeId,
            root_index: usize,
        ) {
            match &key {
                FnKey::Named(bid) => {
                    named_root
                        .entry(*bid)
                        .and_modify(|idx| *idx = (*idx).min(root_index))
                        .or_insert(root_index);
                }
                FnKey::Chain(name) => {
                    chain_root
                        .entry(name.clone())
                        .and_modify(|idx| *idx = (*idx).min(root_index))
                        .or_insert(root_index);
                }
            }
            fn_scope.insert(function, key.clone());
            bodies.push((key, body));
        }

        #[allow(clippy::too_many_arguments)]
        fn walk_bindings(
            ast: &Ast,
            resolution: &Resolution,
            node: NodeId,
            root_index: usize,
            fn_scope: &mut std::collections::HashMap<NodeId, FnKey>,
            named_root: &mut std::collections::HashMap<BindingId, usize>,
            chain_root: &mut std::collections::HashMap<String, usize>,
            bodies: &mut Vec<(FnKey, NodeId)>,
        ) {
            match ast.node(node) {
                Node::Local(_, expressions) => {
                    let bids = resolution
                        .node_bids
                        .get(node as usize)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    for (bid, expression) in bids.iter().copied().zip(expressions.iter().copied()) {
                        if let Node::Function(_, _, body) = ast.node(expression) {
                            record(
                                fn_scope,
                                named_root,
                                chain_root,
                                bodies,
                                expression,
                                FnKey::Named(bid),
                                *body,
                                root_index,
                            );
                        }
                    }
                }
                Node::Localfunc(_, function) => {
                    let bid = resolution
                        .node_bids
                        .get(node as usize)
                        .and_then(|bids| bids.first().copied())
                        .or_else(|| node_bid(resolution, node));
                    if let (Some(bid), Node::Function(_, _, body)) = (bid, ast.node(*function)) {
                        record(
                            fn_scope,
                            named_root,
                            chain_root,
                            bodies,
                            *function,
                            FnKey::Named(bid),
                            *body,
                            root_index,
                        );
                    }
                }
                Node::Funcstat(target, function) => {
                    if let Node::Function(_, _, body) = ast.node(*function) {
                        if matches!(ast.node(*target), Node::Name(_)) {
                            if let Some(bid) = node_bid(resolution, *target) {
                                record(
                                    fn_scope,
                                    named_root,
                                    chain_root,
                                    bodies,
                                    *function,
                                    FnKey::Named(bid),
                                    *body,
                                    root_index,
                                );
                            }
                        } else if let Some(chain) = chain_key(ast, *target) {
                            record(
                                fn_scope,
                                named_root,
                                chain_root,
                                bodies,
                                *function,
                                FnKey::Chain(chain),
                                *body,
                                root_index,
                            );
                        }
                    }
                }
                Node::Assign(targets, expressions) => {
                    for (target, expression) in
                        targets.iter().copied().zip(expressions.iter().copied())
                    {
                        if let Node::Function(_, _, body) = ast.node(expression) {
                            if matches!(ast.node(target), Node::Name(_)) {
                                if let Some(bid) = node_bid(resolution, target) {
                                    record(
                                        fn_scope,
                                        named_root,
                                        chain_root,
                                        bodies,
                                        expression,
                                        FnKey::Named(bid),
                                        *body,
                                        root_index,
                                    );
                                }
                            } else if let Some(chain) = chain_key(ast, target) {
                                record(
                                    fn_scope,
                                    named_root,
                                    chain_root,
                                    bodies,
                                    expression,
                                    FnKey::Chain(chain),
                                    *body,
                                    root_index,
                                );
                            }
                        }
                    }
                }
                _ => {}
            }
            storm_lua_syntax::ast_utils::for_each_child_key(ast, node, &mut |_, child| {
                walk_bindings(
                    ast, resolution, child, root_index, fn_scope, named_root, chain_root, bodies,
                );
            });
        }

        let stmt_nodes = match ast.node(root) {
            Node::Block(statements) => statements.clone(),
            _ => Vec::new(),
        };
        for (index, statement) in stmt_nodes.iter().enumerate() {
            walk_bindings(
                ast,
                resolution,
                *statement,
                index,
                &mut fn_scope,
                &mut named_root,
                &mut chain_root,
                &mut bodies,
            );
        }

        let named: std::collections::HashSet<BindingId> = named_root.keys().copied().collect();
        let chains: std::collections::HashSet<String> = chain_root.keys().cloned().collect();
        let stmt_refs = stmt_nodes
            .iter()
            .map(|statement| {
                let mut refs = FnRefs::default();
                scan_load_refs(
                    ast, resolution, analyzer, &named, &chains, *statement, &mut refs,
                );
                refs
            })
            .collect();
        let mut body_refs = std::collections::HashMap::<FnKey, FnRefs>::new();
        for (key, body) in &bodies {
            let entry = body_refs.entry(key.clone()).or_default();
            scan_load_refs(ast, resolution, analyzer, &named, &chains, *body, entry);
        }
        Self {
            fn_scope,
            named_root,
            chain_root,
            stmt_refs,
            body_refs,
        }
    }

    fn blocked_for(&self, carrier_index: usize) -> std::collections::HashSet<FnKey> {
        let mut blocked = std::collections::HashSet::new();
        let mut queue = Vec::new();
        let mut dynamic = false;
        let mut expanded = false;
        for refs in self.stmt_refs.iter().take(carrier_index + 1) {
            dynamic |= refs.dynamic;
            for key in &refs.keys {
                if blocked.insert(key.clone()) {
                    queue.push(key.clone());
                }
            }
        }
        loop {
            if dynamic && !expanded {
                expanded = true;
                for (bid, index) in &self.named_root {
                    if *index <= carrier_index && blocked.insert(FnKey::Named(*bid)) {
                        queue.push(FnKey::Named(*bid));
                    }
                }
                for (name, index) in &self.chain_root {
                    if *index <= carrier_index && blocked.insert(FnKey::Chain(name.clone())) {
                        queue.push(FnKey::Chain(name.clone()));
                    }
                }
            }
            let Some(key) = queue.pop() else {
                if dynamic && !expanded {
                    continue;
                }
                break;
            };
            if let Some(refs) = self.body_refs.get(&key) {
                dynamic |= refs.dynamic;
                for next in &refs.keys {
                    if blocked.insert(next.clone()) {
                        queue.push(next.clone());
                    }
                }
            }
        }
        blocked
    }

    fn is_site_blocked(
        &self,
        blocked: &std::collections::HashSet<FnKey>,
        carrier_index: usize,
        root_stmt_index: usize,
        enclosing_fns: &[NodeId],
    ) -> bool {
        for &fn_node in enclosing_fns {
            match self.fn_scope.get(&fn_node) {
                Some(key) => {
                    if blocked.contains(key) {
                        return true;
                    }
                }
                None => {
                    if root_stmt_index <= carrier_index {
                        return true;
                    }
                }
            }
        }
        false
    }
}

#[derive(Clone)]
struct Opportunity {
    node: NodeId,
    remaining: Vec<NodeId>,
    carrier_symbol: SymbolId,
    carrier_is_global: bool,
    carrier_decl_node: Option<NodeId>,
    definition: NodeId,
    replaced: Vec<NodeId>,
    estimate: usize,
}

fn clone_ast(source: &Ast) -> Ast {
    let mut ast = storm_lua_syntax::ast_utils::inherit_ast(source);
    ast.nodes = source.nodes.clone();
    ast
}

fn measured(ast: &Ast, root: NodeId) -> usize {
    measure_renamed_size(ast, root)
}

fn without_parens(ast: &Ast, mut node: NodeId) -> NodeId {
    while let Node::Paren(inner) = ast.node(node) {
        node = *inner;
    }
    node
}

fn product_factors(ast: &Ast, node: NodeId, output: &mut Vec<NodeId>) {
    let node = without_parens(ast, node);
    if let Node::Bin(operator, left, right) = ast.node(node) {
        if operator == "*" {
            product_factors(ast, *left, output);
            product_factors(ast, *right, output);
            return;
        }
    }
    output.push(node);
}

fn factors(ast: &Ast, node: NodeId) -> Vec<NodeId> {
    let mut output = Vec::new();
    product_factors(ast, node, &mut output);
    output
}

fn node_bid(resolution: &Resolution, node: NodeId) -> Option<BindingId> {
    resolution.node_bid.get(node as usize).copied().flatten()
}

fn stmt_has_top_level_jump(ast: &Ast, node: NodeId) -> bool {
    if matches!(ast.node(node), Node::Function(..)) {
        return false;
    }
    if matches!(ast.node(node), Node::Return(..) | Node::Goto(_)) {
        return true;
    }
    let mut found = false;
    storm_lua_syntax::ast_utils::for_each_child_key(ast, node, &mut |_, child| {
        if !found && stmt_has_top_level_jump(ast, child) {
            found = true;
        }
    });
    found
}

#[derive(Clone, Copy)]
struct ValueBound {
    lower: f64,
    upper: f64,
}

fn finite_value_bound(
    ast: &Ast,
    resolution: &Resolution,
    analyzer: &EffectAnalyzer<'_>,
    initializers: &std::collections::HashMap<BindingId, NodeId>,
    node: NodeId,
    depth: usize,
) -> Option<ValueBound> {
    if depth > 32 {
        return None;
    }
    let bound = match ast.node(without_parens(ast, node)) {
        Node::Num(raw) => {
            let v = storm_lua_syntax::numeric::num_val(raw);
            if !v.is_finite() {
                return None;
            }
            let abs = v.abs();
            ValueBound {
                lower: abs,
                upper: abs,
            }
        }
        Node::Name(_) => {
            let bid = node_bid(resolution, without_parens(ast, node))?;
            let init = *initializers.get(&bid)?;
            finite_value_bound(ast, resolution, analyzer, initializers, init, depth + 1)?
        }
        Node::Index(..)
            if analyzer
                .resolve_builtin_reference(without_parens(ast, node))
                .as_deref()
                == Some("math.pi") =>
        {
            ValueBound {
                lower: std::f64::consts::PI,
                upper: std::f64::consts::PI,
            }
        }
        Node::Call(function, args, None)
            if args.len() == 1
                && matches!(
                    analyzer.resolve_builtin_reference(*function).as_deref(),
                    Some("input.getNumber" | "property.getNumber")
                ) =>
        {
            ValueBound {
                lower: 0.0,
                upper: 1e9,
            }
        }
        Node::Un(op, inner) if op == "-" => {
            finite_value_bound(ast, resolution, analyzer, initializers, *inner, depth + 1)?
        }
        Node::Bin(op, left, right) if matches!(op.as_str(), "+" | "-" | "*") => {
            let l = finite_value_bound(ast, resolution, analyzer, initializers, *left, depth + 1)?;
            let r = finite_value_bound(ast, resolution, analyzer, initializers, *right, depth + 1)?;
            match op.as_str() {
                "+" | "-" => ValueBound {
                    lower: 0.0,
                    upper: l.upper + r.upper,
                },
                "*" => ValueBound {
                    lower: l.lower * r.lower,
                    upper: l.upper * r.upper,
                },
                _ => return None,
            }
        }
        _ => return None,
    };
    (bound.upper.is_finite() && bound.lower.is_finite()).then_some(bound)
}

fn product_factors_safe_to_reassociate(
    ast: &Ast,
    resolution: &Resolution,
    analyzer: &EffectAnalyzer<'_>,
    initializers: &std::collections::HashMap<BindingId, NodeId>,
    product: &[NodeId],
) -> bool {
    if product.is_empty() {
        return false;
    }
    let mut full_upper = 1.0_f64;
    let mut max_subset_upper = 1.0_f64;
    let mut min_nonzero_subset_lower = 1.0_f64;
    let mut has_zero_lower = false;
    for &factor in product {
        let Some(bound) = finite_value_bound(ast, resolution, analyzer, initializers, factor, 0)
        else {
            return false;
        };
        if !bound.upper.is_finite() || bound.upper <= 0.0 || bound.upper >= 1e100 {
            return false;
        }
        if bound.lower == 0.0 {
            has_zero_lower = true;
        } else if bound.lower < 1e-100 {
            return false;
        } else {
            min_nonzero_subset_lower *= bound.lower.min(1.0);
        }
        full_upper *= bound.upper;
        max_subset_upper *= bound.upper.max(1.0);
    }
    if !full_upper.is_finite()
        || full_upper >= 1e150
        || !max_subset_upper.is_finite()
        || max_subset_upper >= 1e150
        || min_nonzero_subset_lower < 1e-100
    {
        return false;
    }
    if has_zero_lower && (max_subset_upper >= 1e100 || min_nonzero_subset_lower < 1e-50) {
        return false;
    }
    true
}

fn collect_initializers(
    ast: &Ast,
    root: NodeId,
    resolution: &Resolution,
) -> std::collections::HashMap<BindingId, NodeId> {
    let mut initializers = std::collections::HashMap::new();
    let Node::Block(statements) = ast.node(root) else {
        return initializers;
    };
    storm_lua_syntax::ast_utils::walk(ast, root, &mut |node| {
        if let Node::Local(_, expressions) = ast.node(node) {
            if let Some(bids) = resolution.node_bids.get(node as usize) {
                for (bid, expression) in bids.iter().zip(expressions) {
                    if resolution.binding_write_counts[*bid as usize] == 0 {
                        initializers.insert(*bid, *expression);
                    }
                }
            }
        }
    });
    for statement in statements {
        if let Node::Assign(targets, expressions) = ast.node(*statement) {
            for (target, expression) in targets.iter().zip(expressions) {
                if matches!(ast.node(*target), Node::Name(_)) {
                    if let Some(bid) = node_bid(resolution, *target) {
                        if resolution.binding_write_counts[bid as usize] == 1 {
                            initializers.insert(bid, *expression);
                        }
                    }
                }
            }
        }
    }
    initializers
}

fn collect_carriers(
    ast: &Ast,
    root: NodeId,
    resolution: &Resolution,
    analyzer: &EffectAnalyzer<'_>,
    initializers: &std::collections::HashMap<BindingId, NodeId>,
) -> Vec<Carrier> {
    let Node::Block(statements) = ast.node(root) else {
        return Vec::new();
    };
    let mut carriers = Vec::new();
    let proof = super::numeric_proof::NumericProof::new(ast, resolution, analyzer, root);
    let mut saw_top_level_jump = false;
    for (stmt_index, statement) in statements.iter().enumerate() {
        let entries = match ast.node(*statement) {
            Node::Local(_, expressions) => {
                let bids = resolution
                    .node_bids
                    .get(*statement as usize)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                if bids.len() != expressions.len() {
                    Vec::new()
                } else {
                    bids.iter()
                        .copied()
                        .zip(expressions.iter().copied())
                        .map(|(bid, expression)| (bid, expression, 0u32, None, Some(stmt_index)))
                        .collect::<Vec<_>>()
                }
            }
            Node::Assign(targets, expressions) if targets.len() == expressions.len() => targets
                .iter()
                .copied()
                .zip(expressions.iter().copied())
                .filter_map(|(target, expression)| {
                    matches!(ast.node(target), Node::Name(_))
                        .then(|| node_bid(resolution, target))
                        .flatten()
                        .map(|bid| (bid, expression, 1u32, Some(stmt_index), None))
                })
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        };

        for (bid, expression, expected_writes, root_index, local_index) in entries {
            if root_index.is_some() && saw_top_level_jump {
                continue;
            }
            let product = factors(ast, expression);
            if proof.value(expression).is_none()
                || !product_factors_safe_to_reassociate(
                    ast,
                    resolution,
                    analyzer,
                    initializers,
                    &product,
                )
                || product.len() < 2
                || resolution
                    .binding_write_counts
                    .get(bid as usize)
                    .copied()
                    .unwrap_or(0)
                    != expected_writes
            {
                continue;
            }
            let binding = &resolution.bindings[bid as usize];
            let effect = analyzer.effects_for_expr(expression);
            if binding.scope != 0
                || binding.fixed
                || effect.calls
                || effect.ordered
                || !effect.writes.is_empty()
                || !effect.stable
            {
                continue;
            }
            carriers.push(Carrier {
                symbol: binding.name,
                decl_node: binding.decl_node,
                expression,
                root_index,
                local_index,
                factor_keys: product
                    .iter()
                    .map(|factor| {
                        crate::passes::immutable_values::expression_key(ast, resolution, *factor)
                    })
                    .collect(),
            });
        }
        if stmt_has_top_level_jump(ast, *statement) {
            saw_top_level_jump = true;
        }
    }
    carriers
}

fn replacement_length(source: &Ast, remaining: &[NodeId], carrier_symbol: SymbolId) -> usize {
    let mut trial = clone_ast(source);
    let carrier = trial.push(Node::Name(carrier_symbol));
    let mut product = remaining[0];
    for factor in remaining.iter().copied().skip(1).chain([carrier]) {
        product = trial.bin("*", product, factor);
    }
    measure_expr(&trial, product)
}

#[allow(clippy::too_many_arguments)]
fn inspect(
    ast: &Ast,
    resolution: &Resolution,
    node: NodeId,
    root_stmt_index: usize,
    enclosing_fns: &mut Vec<NodeId>,
    parent_product: bool,
    carriers: &[Carrier],
    load_order: Option<&LoadOrderGuard>,
    blocked_sets: &[Option<std::collections::HashSet<FnKey>>],
    output: &mut Vec<Opportunity>,
) {
    let inside_function = !enclosing_fns.is_empty();
    if inside_function
        && !parent_product
        && matches!(ast.node(node), Node::Bin(operator, _, _) if operator == "*")
    {
        let product = factors(ast, node);
        let product_keys = product
            .iter()
            .map(|factor| crate::passes::immutable_values::expression_key(ast, resolution, *factor))
            .collect::<Vec<_>>();
        let original_length = measure_expr(ast, node);

        for (carrier_idx, carrier) in carriers.iter().enumerate() {
            if let Some(local_idx) = carrier.local_index {
                if root_stmt_index <= local_idx {
                    continue;
                }
            }
            if let (Some(global_idx), Some(guard), Some(blocked)) = (
                carrier.root_index,
                load_order,
                blocked_sets.get(carrier_idx).and_then(Option::as_ref),
            ) {
                if guard.is_site_blocked(blocked, global_idx, root_stmt_index, enclosing_fns) {
                    continue;
                }
            }
            let mut remaining_indices = (0..product.len()).collect::<Vec<_>>();
            let mut valid = true;
            for wanted in &carrier.factor_keys {
                let Some(position) = remaining_indices
                    .iter()
                    .position(|index| product_keys[*index] == *wanted)
                else {
                    valid = false;
                    break;
                };
                remaining_indices.remove(position);
            }
            if !valid || remaining_indices.is_empty() {
                continue;
            }
            let remaining = remaining_indices
                .iter()
                .map(|index| product[*index])
                .collect::<Vec<_>>();
            let replacement_len = replacement_length(ast, &remaining, carrier.symbol);
            if original_length > replacement_len {
                output.push(Opportunity {
                    node,
                    remaining,
                    carrier_symbol: carrier.symbol,
                    carrier_is_global: carrier.root_index.is_some(),
                    carrier_decl_node: carrier.decl_node,
                    definition: carrier.expression,
                    replaced: product
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| !remaining_indices.contains(i))
                        .map(|(_, n)| *n)
                        .collect(),
                    estimate: original_length - replacement_len,
                });
            }
        }
    }

    if let Node::Function(_, _, body) = ast.node(node) {
        enclosing_fns.push(node);
        inspect(
            ast,
            resolution,
            *body,
            root_stmt_index,
            enclosing_fns,
            false,
            carriers,
            load_order,
            blocked_sets,
            output,
        );
        enclosing_fns.pop();
        return;
    }

    let is_product = matches!(ast.node(node), Node::Bin(operator, _, _) if operator == "*");
    storm_lua_syntax::ast_utils::for_each_child_key(ast, node, &mut |_, child| {
        inspect(
            ast,
            resolution,
            child,
            root_stmt_index,
            enclosing_fns,
            is_product,
            carriers,
            load_order,
            blocked_sets,
            output,
        );
    });
}

fn apply_opportunity(source: &Ast, opportunity: &Opportunity) -> (Ast, NodeId) {
    let mut candidate = clone_ast(source);
    let carrier = candidate.push(Node::Name(opportunity.carrier_symbol));
    super::origins::derive(
        &mut candidate,
        carrier,
        source,
        &opportunity.replaced,
        "multiplicative-carrier-substitution",
    );
    candidate.nodes.relate_from_role(
        carrier,
        &source.nodes,
        opportunity.definition,
        "multiplicative-carrier-definition",
        storm_lua_syntax::explanation::RelationRole::Definition,
    );
    let mut product = opportunity.remaining[0];
    for factor in opportunity
        .remaining
        .iter()
        .copied()
        .skip(1)
        .chain([carrier])
    {
        product = candidate.bin("*", product, factor);
        candidate.nodes.derive_from(
            product,
            &source.nodes,
            opportunity.node,
            "multiplicative-carrier-reassociation",
        );
    }
    let value = candidate.node(product).clone();
    candidate.nodes.rewrite(
        opportunity.node,
        value,
        "multiplicative-carrier-reassociation",
    );
    (candidate, carrier)
}

fn reuse_multiplicative_carriers_round(
    source: &Ast,
    resolution: &Resolution,
    analyzer: &EffectAnalyzer<'_>,
    root: NodeId,
    known_baseline: Option<usize>,
    considered: &mut usize,
) -> Option<(Ast, usize)> {
    let initializers = collect_initializers(source, root, resolution);
    let carriers = collect_carriers(source, root, resolution, analyzer, &initializers);
    if carriers.is_empty() {
        return None;
    }
    let load_order = carriers
        .iter()
        .any(|carrier| carrier.root_index.is_some())
        .then(|| LoadOrderGuard::analyze(source, resolution, analyzer, root));
    let blocked_sets: Vec<Option<std::collections::HashSet<FnKey>>> = carriers
        .iter()
        .map(|carrier| {
            carrier
                .root_index
                .and_then(|idx| load_order.as_ref().map(|g| g.blocked_for(idx)))
        })
        .collect();
    let mut opportunities = Vec::new();
    if let Node::Block(statements) = source.node(root) {
        let mut enclosing_fns = Vec::new();
        for (stmt_idx, statement) in statements.iter().enumerate() {
            inspect(
                source,
                resolution,
                *statement,
                stmt_idx,
                &mut enclosing_fns,
                false,
                &carriers,
                load_order.as_ref(),
                &blocked_sets,
                &mut opportunities,
            );
        }
    }
    if opportunities.is_empty() {
        return None;
    }
    opportunities.sort_by_key(|opportunity| std::cmp::Reverse(opportunity.estimate));
    opportunities.truncate(48);

    let proof = super::numeric_proof::NumericProof::new(source, resolution, analyzer, root);
    let tracking = source.nodes.tracks_origins();
    let trial_source = tracking.then(|| storm_lua_syntax::ast_utils::clone_without_origins(source));
    let eval_source = trial_source.as_ref().unwrap_or(source);
    let mut baseline = known_baseline;
    let mut best_untracked: Option<(Ast, usize)> = None;
    let mut best_tracked: Option<(Opportunity, usize)> = None;
    for opportunity in opportunities {
        *considered += 1;
        let opportunity_factors = factors(source, opportunity.node);
        if proof.value(opportunity.node).is_none()
            || !product_factors_safe_to_reassociate(
                source,
                resolution,
                analyzer,
                &initializers,
                &opportunity_factors,
            )
        {
            continue;
        }
        let (candidate, carrier_node) = apply_opportunity(eval_source, &opportunity);
        let candidate_res = resolve(&candidate, root);
        let Some(resolved_bid) = node_bid(&candidate_res, carrier_node) else {
            continue;
        };
        let resolved_binding = &candidate_res.bindings[resolved_bid as usize];
        let carrier_binding_matches = if opportunity.carrier_is_global {
            resolved_binding.kind == BindingKind::Global && resolved_binding.scope == 0
        } else {
            resolved_binding.decl_node == opportunity.carrier_decl_node
        };
        if !carrier_binding_matches {
            continue;
        }
        let candidate_analyzer = EffectAnalyzer::new(&candidate, &candidate_res, root, true);
        let candidate_proof = super::numeric_proof::NumericProof::new(
            &candidate,
            &candidate_res,
            &candidate_analyzer,
            root,
        );
        if candidate_proof.value(opportunity.node).is_none() {
            continue;
        }
        let base_size = *baseline.get_or_insert_with(|| {
            crate::scope_rename::measure_renamed_size_with_resolution(source, resolution, root)
        });
        let size = crate::scope_rename::measure_renamed_size_with_resolution(
            &candidate,
            &candidate_res,
            root,
        );
        if tracking {
            if size < base_size
                && best_tracked
                    .as_ref()
                    .is_none_or(|(_, best_size)| size < *best_size)
            {
                best_tracked = Some((opportunity, size));
            }
        } else if size < base_size
            && best_untracked
                .as_ref()
                .is_none_or(|(_, best_size)| size < *best_size)
        {
            best_untracked = Some((candidate, size));
        }
    }
    if tracking {
        best_tracked.map(|(winner, size)| (apply_opportunity(source, &winner).0, size))
    } else {
        best_untracked
    }
}

pub(crate) fn reuse_multiplicative_carriers_cached(
    cache: &crate::analysis_cache::AnalysisCache<'_>,
    max_rounds: usize,
) -> crate::analysis_cache::CachedPassOutcome {
    let source = cache.ast();
    let root = cache.root();
    let mut considered = 0usize;
    if max_rounds == 0 {
        return crate::analysis_cache::CachedPassOutcome::Unchanged {
            saved: Some(0),
            details: Some(vec!["reused=0".to_string(), "considered=0".to_string()]),
        };
    }
    let Some((mut current, mut current_size)) = reuse_multiplicative_carriers_round(
        source,
        cache.resolution(),
        cache.effects(),
        root,
        None,
        &mut considered,
    ) else {
        return crate::analysis_cache::CachedPassOutcome::Unchanged {
            saved: Some(0),
            details: Some(vec![
                "reused=0".to_string(),
                format!("considered={considered}"),
            ]),
        };
    };
    let original_size = measured(source, root);
    let mut reused = 1usize;
    for _ in 1..max_rounds {
        let resolution = resolve(&current, root);
        let analyzer = EffectAnalyzer::new(&current, &resolution, root, true);
        let Some((candidate, next_size)) = reuse_multiplicative_carriers_round(
            &current,
            &resolution,
            &analyzer,
            root,
            Some(current_size),
            &mut considered,
        ) else {
            break;
        };
        current = candidate;
        current_size = next_size;
        reused += 1;
    }
    crate::analysis_cache::CachedPassOutcome::Replaced {
        ast: current,
        result: PassResult {
            root,
            saved: Some(original_size.saturating_sub(current_size) as u64),
            details: Some(vec![
                format!("reused={reused}"),
                format!("considered={considered}"),
            ]),
        },
    }
}

pub fn reuse_multiplicative_carriers_with_options(
    ast: &mut Ast,
    root: NodeId,
    max_rounds: usize,
) -> PassResult {
    let mut considered = 0usize;
    if max_rounds == 0 {
        return PassResult {
            root,
            saved: Some(0),
            details: Some(vec!["reused=0".to_string(), "considered=0".to_string()]),
        };
    }
    let resolution = resolve(ast, root);
    let analyzer = EffectAnalyzer::new(ast, &resolution, root, true);
    let Some((mut current, mut current_size)) = reuse_multiplicative_carriers_round(
        ast,
        &resolution,
        &analyzer,
        root,
        None,
        &mut considered,
    ) else {
        return PassResult {
            root,
            saved: Some(0),
            details: Some(vec![
                "reused=0".to_string(),
                format!("considered={considered}"),
            ]),
        };
    };
    let original_size = measured(ast, root);
    let mut reused = 1usize;
    for _ in 1..max_rounds {
        let resolution = resolve(&current, root);
        let analyzer = EffectAnalyzer::new(&current, &resolution, root, true);
        let Some((candidate, next_size)) = reuse_multiplicative_carriers_round(
            &current,
            &resolution,
            &analyzer,
            root,
            Some(current_size),
            &mut considered,
        ) else {
            break;
        };
        current = candidate;
        current_size = next_size;
        reused += 1;
    }
    *ast = current;
    PassResult {
        root,
        saved: Some(original_size.saturating_sub(current_size) as u64),
        details: Some(vec![
            format!("reused={reused}"),
            format!("considered={considered}"),
        ]),
    }
}

pub fn reuse_multiplicative_carriers(ast: &mut Ast, root: NodeId) -> PassResult {
    reuse_multiplicative_carriers_with_options(ast, root, 16)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::provenance_audit_support::parse_source;
    use crate::provenance_audit_support::Printer;

    fn output(source: &str) -> String {
        let (mut ast, root) = parse_source(source).expect("parse");
        let result = reuse_multiplicative_carriers(&mut ast, root);
        Printer::new(&ast, false).output(result.root)
    }

    #[test]
    fn reuses_product_factor_subset() {
        let source = "tau=math.pi*2 function onTick()local x=input.getNumber(1)output.setNumber(1,x*math.pi*2)output.setNumber(2,x*math.pi*2)end";
        let code = output(source);
        assert!(code.contains("x*tau"), "{code}");
        assert_eq!(code.matches("math.pi*2").count(), 1, "{code}");
    }

    #[test]
    fn respects_shadowed_factor_bindings() {
        let source = "tau=math.pi*2 function onTick()local math={pi=3}local x=input.getNumber(1)output.setNumber(1,x*math.pi*2)end";
        assert_eq!(
            output(source),
            "tau=math.pi*2 function onTick()local math,x={pi=3},input.getNumber(1)output.setNumber(1,x*math.pi*2)end"
        );
    }

    #[test]
    fn requires_a_remaining_factor() {
        let source = "tau=math.pi*2 function onTick()output.setNumber(1,math.pi*2)end";
        assert_eq!(output(source), source);
    }

    #[test]
    fn ignores_reassigned_carrier() {
        let source = "tau=math.pi*2 tau=1 function onTick()local x=input.getNumber(1)output.setNumber(1,x*math.pi*2)end";
        assert_eq!(output(source), source);
    }

    #[test]
    fn skips_when_carrier_symbol_is_shadowed_at_use_site() {
        let source = "tau=math.pi*2 function onTick()local tau=999 local x=input.getNumber(1)output.setNumber(1,x*math.pi*2)end";
        assert!(!output(source).contains("x*tau"), "{}", output(source));
    }

    #[test]
    fn skips_overflowing_float_carrier() {
        let source =
            "local c=1e200*1e200 function onTick()local x=0.0 output.setNumber(1,x*1e200*1e200)end";
        assert!(!output(source).contains("x*c"), "{}", output(source));
    }

    #[test]
    fn skips_global_carrier_after_early_top_level_return() {
        let source = r#"function onTick()local x=input.getNumber(1)output.setNumber(1,x*math.pi*2)end if property.getBool("early")then return end tau=math.pi*2"#;
        assert!(!output(source).contains("x*tau"), "{}", output(source));
    }

    #[test]
    fn skips_underflowing_float_carrier() {
        for source in [
            "local c=1e-200*1e-200 function onTick()local x=1e200 output.setNumber(1,x*1e-200*1e-200)end",
            "local c=1e-100*1e-100 function onTick()local x=1e200 output.setNumber(1,x*1e-100*1e-100)end",
        ] {
            assert!(!output(source).contains("x*c"), "{source} -> {}", output(source));
        }
    }

    #[test]
    fn skips_opportunity_whose_full_product_can_overflow_or_cancel_with_zero() {
        for source in [
            "local a=1e100 local b=1e-100 local c=a*b function onTick()output.setNumber(1,1e250*a*b)end",
            "local a=1e90 local b=1e-90 local c=a*b function onTick()output.setNumber(1,1e250*a*b)end",
            "local a=1e60 local b=1e-60 local c=a*b function onTick()local x=input.getNumber(1)-input.getNumber(2)output.setNumber(1,x*a*b)end",
        ] {
            let out = output(source);
            assert!(!out.contains("*c"), "{source} -> {out}");
        }
    }

    #[test]
    fn still_reuses_normal_stormworks_host_products() {
        let source = "local width=input.getNumber(1)local height=input.getNumber(2)local area=width*height function onTick()local scale=input.getNumber(3)output.setNumber(1,scale*width*height)output.setNumber(2,scale*width*height)end";
        let out = output(source);
        assert!(out.contains("scale*area"), "{out}");
    }
}
