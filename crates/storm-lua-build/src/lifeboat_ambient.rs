//! Application libraries used by a LifeBoat-style bundle; not a replacement Lua environment.
use crate::link::{count_newlines, LinkedRange};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use storm_lua_analysis::diagnostic::codes;
use storm_lua_analysis::require_scan::find_require_calls;
use storm_lua_analysis::resolver::{for_each_child, resolve, BindingId, BindingKind, Resolution};
use storm_lua_analysis::{AmbientMember, Diagnostic, LuaProject, Range};
use storm_lua_syntax::source_tools::string_bytes;
use storm_lua_syntax::{parse_source_with_positions, Ast, Node, NodeId};

type MemberKey = (String, String);

struct ScanRefs {
    all_members: BTreeSet<MemberKey>,
    eager_members: BTreeSet<MemberKey>,
    namespaces: BTreeSet<String>,
}

impl ScanRefs {
    fn new() -> Self {
        Self {
            all_members: BTreeSet::new(),
            eager_members: BTreeSet::new(),
            namespaces: BTreeSet::new(),
        }
    }
}

#[derive(Default)]
struct HelperCallGraph {
    binding_fns: BTreeMap<BindingId, Vec<NodeId>>,
    eager_called_bids: BTreeSet<BindingId>,
    fn_callees: BTreeMap<NodeId, BTreeSet<BindingId>>,
    fn_ambient_refs: BTreeMap<NodeId, BTreeSet<MemberKey>>,
}

fn unwrap_parens(ast: &Ast, mut node: NodeId) -> NodeId {
    while let Node::Paren(inner) = ast.node(node) {
        node = *inner;
    }
    node
}

#[allow(clippy::too_many_arguments)]
fn walk_ambient_refs(
    project: &LuaProject,
    ast: &Ast,
    resolution: &Resolution,
    node: NodeId,
    current_fn: Option<NodeId>,
    used: &mut BTreeMap<String, BTreeSet<String>>,
    refs: &mut ScanRefs,
    helpers: &mut HelperCallGraph,
) -> Result<(), Diagnostic> {
    let record_member = |namespace: &str,
                         member: String,
                         used: &mut BTreeMap<String, BTreeSet<String>>,
                         refs: &mut ScanRefs,
                         helpers: &mut HelperCallGraph|
     -> Result<(), Diagnostic> {
        let Some(ambient) = project.ambient.get(namespace) else {
            return Ok(());
        };
        match ambient.members.get(&member) {
            Some(AmbientMember::Module { .. }) => {
                used.entry(namespace.into())
                    .or_default()
                    .insert(member.clone());
                refs.namespaces.insert(namespace.into());
                let key = (namespace.into(), member);
                refs.all_members.insert(key.clone());
                match current_fn {
                    None => {
                        refs.eager_members.insert(key);
                    }
                    Some(fn_id) => {
                        helpers
                            .fn_ambient_refs
                            .entry(fn_id)
                            .or_default()
                            .insert(key);
                    }
                }
                Ok(())
            }
            Some(AmbientMember::EnvironmentOnly) => Err(Diagnostic::error(
                "lifeboat-build",
                format!(
                    "development-only API {namespace}.{member} remains outside a removed section"
                ),
            )),
            None => Err(Diagnostic::error(
                "lifeboat-build",
                format!("unknown ambient member {namespace}.{member}"),
            )),
        }
    };

    match ast.node(node) {
        Node::Localfunc(_, fn_node) => {
            let fn_id = unwrap_parens(ast, *fn_node);
            if matches!(ast.node(fn_id), Node::Function(..)) {
                if let Some(bid) = resolution.node_bid.get(node as usize).copied().flatten() {
                    helpers.binding_fns.entry(bid).or_default().push(fn_id);
                }
            }
        }
        Node::Local(_, exprs) => {
            if let Some(bids) = resolution.node_bids.get(node as usize) {
                for (&bid, &expr) in bids.iter().zip(exprs) {
                    let fn_id = unwrap_parens(ast, expr);
                    if matches!(ast.node(fn_id), Node::Function(..)) {
                        helpers.binding_fns.entry(bid).or_default().push(fn_id);
                    }
                }
            }
        }
        Node::Assign(targets, exprs) => {
            for (&target, &expr) in targets.iter().zip(exprs) {
                if matches!(ast.node(target), Node::Name(_)) {
                    let fn_id = unwrap_parens(ast, expr);
                    if matches!(ast.node(fn_id), Node::Function(..)) {
                        if let Some(bid) =
                            resolution.node_bid.get(target as usize).copied().flatten()
                        {
                            helpers.binding_fns.entry(bid).or_default().push(fn_id);
                        }
                    }
                }
            }
        }
        Node::Funcstat(target, fn_node) => {
            if matches!(ast.node(*target), Node::Name(_)) {
                let fn_id = unwrap_parens(ast, *fn_node);
                if matches!(ast.node(fn_id), Node::Function(..)) {
                    if let Some(bid) = resolution.node_bid.get(*target as usize).copied().flatten()
                    {
                        helpers.binding_fns.entry(bid).or_default().push(fn_id);
                    }
                }
            }
        }
        Node::Index(object, key, _) => {
            let base = unwrap_parens(ast, *object);
            if let Node::Name(name) = ast.node(base) {
                let namespace = ast.strings.get(*name);
                if project.ambient.contains_key(namespace)
                    && !resolution.node_bid[base as usize]
                        .is_some_and(|bid| resolution.binding(bid).kind != BindingKind::Global)
                {
                    let Node::Str(raw) = ast.node(*key) else {
                        return Err(Diagnostic::error(
                            "lifeboat-build",
                            format!("dynamic ambient lookup in {namespace} is not exportable"),
                        ));
                    };
                    let member = String::from_utf8(
                        string_bytes(raw)
                            .map_err(|e| Diagnostic::error("lifeboat-build", e.to_string()))?,
                    )
                    .map_err(|_| {
                        Diagnostic::error("lifeboat-build", "ambient member name must be UTF-8")
                    })?;
                    record_member(namespace, member, used, refs, helpers)?;
                }
            }
        }
        Node::Call(object, args, Some(method_sym)) => {
            let base = unwrap_parens(ast, *object);
            if let Node::Name(name) = ast.node(base) {
                let namespace = ast.strings.get(*name);
                if project.ambient.contains_key(namespace)
                    && !resolution.node_bid[base as usize]
                        .is_some_and(|bid| resolution.binding(bid).kind != BindingKind::Global)
                {
                    let member = ast.strings.get(*method_sym).to_string();
                    record_member(namespace, member, used, refs, helpers)?;
                }
            }
            walk_ambient_refs(
                project, ast, resolution, *object, current_fn, used, refs, helpers,
            )?;
            for &arg in args {
                walk_ambient_refs(
                    project, ast, resolution, arg, current_fn, used, refs, helpers,
                )?;
            }
            return Ok(());
        }
        Node::Call(callee, args, None) => {
            let inner = unwrap_parens(ast, *callee);
            if let Node::Function(_, _, body) = ast.node(inner) {
                // Immediately-invoked function expression executes eagerly in the current context.
                walk_ambient_refs(
                    project, ast, resolution, *body, current_fn, used, refs, helpers,
                )?;
            } else {
                if matches!(ast.node(inner), Node::Name(_)) {
                    if let Some(bid) = resolution.node_bid.get(inner as usize).copied().flatten() {
                        match current_fn {
                            None => {
                                helpers.eager_called_bids.insert(bid);
                            }
                            Some(fn_id) => {
                                helpers.fn_callees.entry(fn_id).or_default().insert(bid);
                            }
                        }
                    }
                }
                walk_ambient_refs(
                    project, ast, resolution, *callee, current_fn, used, refs, helpers,
                )?;
            }
            for &arg in args {
                walk_ambient_refs(
                    project, ast, resolution, arg, current_fn, used, refs, helpers,
                )?;
            }
            return Ok(());
        }
        Node::Function(_, _, body) => {
            walk_ambient_refs(
                project,
                ast,
                resolution,
                *body,
                Some(node),
                used,
                refs,
                helpers,
            )?;
            return Ok(());
        }
        _ => {}
    }

    let mut children = Vec::new();
    for_each_child(ast, node, &mut |child| children.push(child));
    for child in children {
        walk_ambient_refs(
            project, ast, resolution, child, current_fn, used, refs, helpers,
        )?;
    }
    Ok(())
}

fn scan_source(
    project: &LuaProject,
    source: &str,
    used: &mut BTreeMap<String, BTreeSet<String>>,
    env_isolation: &mut bool,
    ambient_member_label: Option<&str>,
) -> Result<ScanRefs, Diagnostic> {
    let (ast, root, positions) = parse_source_with_positions(source)
        .map_err(|e| Diagnostic::error("lifeboat-build", e.to_string()))?;
    let resolution = resolve(&ast, root);
    if let Some(label) = ambient_member_label {
        if crate::lifeboat::ast_binds_or_writes_env(&ast, &resolution) {
            *env_isolation = true;
        }
        let require_calls = find_require_calls(&ast, root);
        if let Some(&call_id) = require_calls.first() {
            let range = positions
                .get(call_id)
                .map(|(line, col)| Range::point(line, col));
            return Err(Diagnostic::error(
                codes::REQUIRE_IN_AMBIENT,
                "require() is not allowed inside an ambient namespace member's source.",
            )
            .with_module(label.to_string())
            .with_range(range));
        }
    }
    let mut refs = ScanRefs::new();
    let mut helpers = HelperCallGraph::default();
    walk_ambient_refs(
        project,
        &ast,
        &resolution,
        root,
        None,
        used,
        &mut refs,
        &mut helpers,
    )?;

    // Propagate eager ambient references through local/assigned helper functions
    // transitively called from eager top-level code.
    let mut eager_fns: BTreeSet<NodeId> = BTreeSet::new();
    let mut worklist: VecDeque<NodeId> = VecDeque::new();
    for bid in &helpers.eager_called_bids {
        if let Some(fns) = helpers.binding_fns.get(bid) {
            for &fn_id in fns {
                if eager_fns.insert(fn_id) {
                    worklist.push_back(fn_id);
                }
            }
        }
    }
    while let Some(fn_id) = worklist.pop_front() {
        if let Some(amb_refs) = helpers.fn_ambient_refs.get(&fn_id) {
            refs.eager_members.extend(amb_refs.iter().cloned());
        }
        if let Some(callees) = helpers.fn_callees.get(&fn_id) {
            for callee_bid in callees {
                if let Some(fns) = helpers.binding_fns.get(callee_bid) {
                    for &callee_fn in fns {
                        if eager_fns.insert(callee_fn) {
                            worklist.push_back(callee_fn);
                        }
                    }
                }
            }
        }
    }

    Ok(refs)
}

/// Topologically sort `members` using Kahn's algorithm with deterministic
/// alphabetical tie-breaking. Returns `Ok(order)` if acyclic, or `Err(remaining)`
/// containing the members participating in or blocked by a cycle.
fn topo_sort_members(
    members: &BTreeSet<MemberKey>,
    deps: &BTreeMap<MemberKey, BTreeSet<MemberKey>>,
) -> Result<Vec<MemberKey>, Vec<MemberKey>> {
    let mut in_degree: BTreeMap<MemberKey, usize> =
        members.iter().cloned().map(|k| (k, 0usize)).collect();
    let mut dependents: BTreeMap<MemberKey, Vec<MemberKey>> = BTreeMap::new();
    for member in members {
        if let Some(member_deps) = deps.get(member) {
            for dep in member_deps {
                if !members.contains(dep) {
                    continue;
                }
                if let Some(deg) = in_degree.get_mut(member) {
                    *deg += 1;
                }
                dependents
                    .entry(dep.clone())
                    .or_default()
                    .push(member.clone());
            }
        }
    }
    let mut ready: BTreeSet<MemberKey> = in_degree
        .iter()
        .filter(|(_, deg)| **deg == 0)
        .map(|(k, _)| k.clone())
        .collect();
    let mut order = Vec::with_capacity(members.len());
    while let Some(next) = ready.pop_first() {
        order.push(next.clone());
        if let Some(children) = dependents.get(&next) {
            for child in children {
                if let Some(deg) = in_degree.get_mut(child) {
                    *deg -= 1;
                    if *deg == 0 {
                        ready.insert(child.clone());
                    }
                }
            }
        }
    }
    if order.len() == members.len() {
        Ok(order)
    } else {
        let remaining = in_degree
            .into_iter()
            .filter_map(|(k, deg)| (deg > 0).then_some(k))
            .collect();
        Err(remaining)
    }
}

pub(crate) fn append(
    project: &LuaProject,
    sources: &BTreeMap<String, String>,
    output: &mut String,
    ranges: &mut Vec<LinkedRange>,
    env_isolation: &mut bool,
) -> Result<BTreeMap<String, Vec<String>>, Diagnostic> {
    let mut used: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut direct_namespaces: BTreeSet<String> = BTreeSet::new();
    for source in sources.values() {
        let refs = scan_source(project, source, &mut used, env_isolation, None)?;
        direct_namespaces.extend(refs.namespaces);
    }
    // Transitive closure over injected ambient namespaces, their _ENV usage,
    // require-in-ambient checks, and member-level initialization dependencies.
    let mut scanned_namespaces: BTreeSet<String> = BTreeSet::new();
    let mut queue: VecDeque<String> = direct_namespaces.into_iter().collect();
    let mut members: BTreeSet<MemberKey> = BTreeSet::new();
    let mut all_deps: BTreeMap<MemberKey, BTreeSet<MemberKey>> = BTreeMap::new();
    let mut eager_deps: BTreeMap<MemberKey, BTreeSet<MemberKey>> = BTreeMap::new();
    while let Some(namespace) = queue.pop_front() {
        if !scanned_namespaces.insert(namespace.clone()) {
            continue;
        }
        for (name, member) in &project.ambient[&namespace].members {
            let AmbientMember::Module { source } = member else {
                continue;
            };
            let label = format!("{namespace}.{name}");
            let refs = scan_source(project, source, &mut used, env_isolation, Some(&label))?;
            for dep in &refs.namespaces {
                if !scanned_namespaces.contains(dep) {
                    queue.push_back(dep.clone());
                }
            }
            let key = (namespace.clone(), name.clone());
            members.insert(key.clone());
            // Exclude deferred self-references from `all_deps` so a normal
            // self-recursive function (e.g. `NS.z` calling `NS.z`) does not
            // create a self-loop that forces the entire graph to fall back to
            // `eager_deps`, while keeping eager self-references intact.
            let mut non_self_all = refs.all_members;
            if !refs.eager_members.contains(&key) {
                non_self_all.remove(&key);
            }
            all_deps.insert(key.clone(), non_self_all);
            eager_deps.insert(key, refs.eager_members);
        }
    }
    // Always validate eager initialization order first so eager cycles (including
    // eager self-cycles) fail with a clear build diagnostic; then prefer full
    // member dependency order when acyclic.
    let eager_order = topo_sort_members(&members, &eager_deps).map_err(|cycle| {
        let cycle_list = cycle
            .iter()
            .map(|(ns, name)| format!("{ns}.{name}"))
            .collect::<Vec<_>>()
            .join(", ");
        Diagnostic::error(
            "lifeboat-build",
            format!("cyclic ambient member initialization: {cycle_list}"),
        )
    })?;
    let member_order = topo_sort_members(&members, &all_deps).unwrap_or(eager_order);
    // Declare all used ambient tables first so mutual references resolve.
    for namespace in &scanned_namespaces {
        output.push_str(&format!(
            "local {namespace}={{}}
"
        ));
    }
    let mut injected: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (namespace, name) in &member_order {
        let Some(AmbientMember::Module { source }) = project.ambient[namespace].members.get(name)
        else {
            continue;
        };
        let env_line = if *env_isolation {
            "local _ENV=_ENV
"
        } else {
            ""
        };
        output.push_str(&format!(
            "{namespace}[{}]=(function(...)
{env_line}",
            crate::lifeboat::quote(name)
        ));
        let (body, source_start_byte) = match source.strip_prefix('\u{feff}') {
            Some(rest) => (rest, '\u{feff}'.len_utf8()),
            None => (source.as_str(), 0),
        };
        if output.ends_with('\n') && body.starts_with('\r') {
            output.push(' ');
        }
        let line = 1 + count_newlines(output);
        let output_start_byte = output.len();
        output.push_str(body);
        let output_end_byte = output.len();
        if !body.ends_with('\n') && !body.ends_with('\r') {
            output.push('\n');
        }
        if !body.is_empty() {
            let nl = count_newlines(body);
            let out_end = if body.ends_with('\n') || body.ends_with('\r') {
                line + nl.saturating_sub(1)
            } else {
                line + nl
            };
            ranges.push(LinkedRange {
                output_start_line: line,
                output_end_line: out_end,
                module: format!("{namespace}.{name}"),
                source_start_line: 1,
                output_start_byte,
                output_end_byte,
                source_start_byte,
            });
        }
        output.push_str("end)()\n");
        if used.get(namespace).is_some_and(|m| !m.is_empty()) {
            injected
                .entry(namespace.clone())
                .or_default()
                .push(name.clone());
        }
    }
    Ok(injected)
}
