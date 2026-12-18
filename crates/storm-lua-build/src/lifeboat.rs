//! LifeBoat-style include-once game builds and explicit comment directives.
//! Language syntax comes from the shared lexer/parser. No script is executed here.
use crate::link::{exclude_blanked_ranges, LinkResult, LinkedRange};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use storm_lua_analysis::resolver::{resolve, BindingKind};
use storm_lua_analysis::{Diagnostic, LuaProject};
use storm_lua_syntax::source_tools::string_bytes;
use storm_lua_syntax::{parse_source_with_positions, Ast, Lexer, Node, NodeId, TokenKind};

const MAX_SOURCE: usize = 2 * 1024 * 1024;
const MAX_MODULES: usize = 2048;
const MANAGED_START: &str = "-- >>> storm-lua-runner:simio";
const MANAGED_END: &str = "-- <<< storm-lua-runner:simio";
#[derive(Clone)]
struct Section {
    start: usize,
    end: usize,
    pattern: String,
    instances: usize,
    simulator: bool,
}
fn blank(bytes: &mut [u8]) {
    for b in bytes {
        if *b != b'\n' && *b != b'\r' {
            *b = b' ';
        }
    }
}
fn escape_pattern(value: &str) -> String {
    let mut out = String::new();
    for c in value.chars() {
        if "^$()%.[]*+-?".contains(c) {
            out.push('%');
        }
        out.push(c);
    }
    out
}
fn sections(source: &str) -> Result<Vec<Section>, String> {
    let mut lexer = Lexer::new(source).with_comment_capture();
    lexer.all().map_err(|e| e.to_string())?;
    let mut stack: Vec<(usize, String, usize, String, bool)> = vec![];
    let mut result = vec![];
    let mut managed = None;
    for comment in lexer.comments() {
        if comment.long {
            continue;
        }
        let line = comment.text.trim_end_matches('\r');
        if line.starts_with(MANAGED_START) {
            if managed.is_some() {
                return Err("nested Sim I/O managed blocks are not valid".into());
            }
            managed = Some(comment.start);
            continue;
        }
        if line == MANAGED_END {
            let start = managed.take().ok_or("unmatched Sim I/O block end")?;
            result.push(Section {
                start,
                end: comment.end,
                pattern: String::new(),
                instances: 1,
                simulator: true,
            });
            continue;
        }
        if let Some(args) = line
            .strip_prefix("---@section")
            .filter(|tail| tail.starts_with(char::is_whitespace))
        {
            let mut args = args.split_whitespace();
            let mut exact = true;
            let first = args.next().ok_or("section identifier is missing")?;
            let identifier = match first {
                "EXACT" => args.next(),
                "PATTERN" => {
                    exact = false;
                    args.next()
                }
                _ => Some(first),
            }
            .ok_or("section identifier is missing")?;
            let mut instances = 1;
            let mut name = "";
            if let Some(next) = args.next() {
                if let Ok(value) = next.parse::<usize>() {
                    instances = value;
                    name = args.next().unwrap_or("");
                } else {
                    name = next;
                }
            }
            if args.next().is_some() {
                return Err("too many section arguments".into());
            }
            if instances > 1_000_000 {
                return Err("section instance threshold exceeds limit".into());
            }
            let pattern = if exact {
                format!("%f[%a%d_]{}%f[^%a%d_]", escape_pattern(identifier))
            } else {
                identifier.to_owned()
            };
            stack.push((
                comment.start,
                pattern,
                instances,
                name.into(),
                identifier == "__LB_SIMULATOR_ONLY__",
            ));
            if stack.len() > 128 {
                return Err("section nesting exceeds 128".into());
            }
        } else if let Some(tail) = line
            .strip_prefix("---@endsection")
            .filter(|tail| tail.is_empty() || tail.starts_with(char::is_whitespace))
        {
            let name = tail.trim();
            let (start, pattern, instances, expected, simulator) =
                stack.pop().ok_or("unmatched endsection")?;
            if name != expected {
                return Err(format!(
                    "endsection name {name:?} does not match {expected:?}"
                ));
            }
            result.push(Section {
                start,
                end: comment.end,
                pattern,
                instances,
                simulator,
            });
        }
    }
    if managed.is_some() {
        return Err("unterminated Sim I/O managed block".into());
    }
    if !stack.is_empty() {
        return Err("unterminated LB section".into());
    }
    result.sort_by_key(|s| s.start);
    Ok(result)
}
/// Remove only development directives while preserving UTF-8 byte offsets and every newline.
/// It is also useful when an IDE needs the game-side static view of a file without optimization.
pub fn strip_development(source: &str) -> Result<String, String> {
    strip_development_recorded(source).map(|(code, _)| code)
}
fn strip_development_recorded(source: &str) -> Result<(String, Vec<Range<usize>>), String> {
    if source.len() > MAX_SOURCE {
        return Err("source exceeds 2 MiB build limit".into());
    }
    let mut out = source.as_bytes().to_vec();
    let mut removed = Vec::new();
    for section in sections(source)? {
        if section.simulator {
            blank(&mut out[section.start..section.end]);
            removed.push(section.start..section.end);
        }
    }
    Ok((String::from_utf8(out).map_err(|e| e.to_string())?, removed))
}
fn countable(source: &str) -> Result<Vec<u8>, String> {
    let mut bytes = source.as_bytes().to_vec();
    let mut lexer = Lexer::new(source).with_comment_capture();
    loop {
        let token = lexer.next().map_err(|e| e.to_string())?;
        if token.k == TokenKind::Eof {
            break;
        }
        if token.k == TokenKind::Str {
            blank(&mut bytes[token.p..lexer.pos()]);
        }
    }
    for comment in lexer.comments() {
        blank(&mut bytes[comment.start..comment.end]);
    }
    Ok(bytes)
}
fn strip_sections(source: &str, removed: &mut Vec<Range<usize>>) -> Result<String, String> {
    let mut source = source.to_owned();
    let mut passes = 0;
    loop {
        let items = sections(&source)?;
        if items.is_empty() {
            return Ok(source);
        }
        if items.len() > 4096 {
            return Err("too many LB sections".into());
        }
        let searchable = countable(&source)?;
        let mut removable = None;
        for section in &items {
            if section.simulator {
                removable = Some(section);
                break;
            }
            // Count each side separately, matching LB's outside-section contract.
            let count = crate::lua_pattern::count(&searchable[..section.start], &section.pattern)?
                + crate::lua_pattern::count(&searchable[section.end..], &section.pattern)?;
            if count < section.instances {
                removable = Some(section);
                break;
            }
        }
        let mut bytes = source.into_bytes();
        if let Some(section) = removable {
            blank(&mut bytes[section.start..section.end]);
            removed.push(section.start..section.end);
        } else {
            let text = std::str::from_utf8(&bytes).map_err(|e| e.to_string())?;
            let mut lexer = Lexer::new(text).with_comment_capture();
            lexer.all().map_err(|e| e.to_string())?;
            let spans: Vec<_> =
                lexer
                    .comments()
                    .iter()
                    .filter(|c| {
                        !c.long
                            && (c.text.strip_prefix("---@section").is_some_and(|t| {
                                t.is_empty() || t.starts_with(char::is_whitespace)
                            }) || c.text.strip_prefix("---@endsection").is_some_and(|t| {
                                t.is_empty() || t.starts_with(char::is_whitespace)
                            }))
                    })
                    .map(|c| (c.start, c.end))
                    .collect();
            for (start, end) in spans {
                blank(&mut bytes[start..end]);
                removed.push(start..end);
            }
            return String::from_utf8(bytes).map_err(|e| e.to_string());
        }
        source = String::from_utf8(bytes).map_err(|e| e.to_string())?;
        passes += 1;
        if passes > 4096 {
            return Err("LB section work limit exceeded".into());
        }
    }
}
fn direct_name(ast: &Ast, id: NodeId, name: &str) -> bool {
    matches!(ast.node(id),Node::Name(symbol) if ast.strings.get(*symbol)==name)
}
pub(crate) fn ast_binds_or_writes_env(
    ast: &Ast,
    resolution: &storm_lua_analysis::resolver::Resolution,
) -> bool {
    for (bid, binding) in resolution.bindings.iter().enumerate().skip(1) {
        if ast.strings.get(binding.name) != "_ENV" {
            continue;
        }
        if binding.kind != BindingKind::Global {
            return true;
        }
        if resolution
            .binding_write_counts
            .get(bid)
            .copied()
            .unwrap_or(0)
            > 0
        {
            return true;
        }
    }
    false
}
fn dependencies(source: &str) -> Result<(Vec<String>, bool), String> {
    let (ast, root, _) = parse_source_with_positions(source).map_err(|e| e.to_string())?;
    let resolution = resolve(&ast, root);
    let mut result = vec![];
    let mut direct = BTreeSet::new();
    for node in &ast.nodes {
        let Node::Call(f, args, method) = node else {
            continue;
        };
        if method.is_some() || !direct_name(&ast, *f, "require") {
            continue;
        }
        if resolution.node_bid[*f as usize]
            .is_some_and(|bid| resolution.binding(bid).kind != BindingKind::Global)
        {
            continue;
        }
        direct.insert(*f);
        if args.len() != 1 {
            return Err("LB game build requires one literal module name".into());
        }
        let Node::Str(raw) = ast.node(args[0]) else {
            return Err("Dynamic require is supported in development, but cannot be exported to a self-contained game script".into());
        };
        result
            .push(String::from_utf8(string_bytes(raw)?).map_err(|_| "require name must be UTF-8")?);
    }
    for (id, node) in ast.nodes.iter().enumerate() {
        if matches!(node,Node::Name(n) if ast.strings.get(*n)=="require")
            && resolution.node_bid[id]
                .is_some_and(|bid| resolution.binding(bid).kind == BindingKind::Global)
            && !direct.contains(&(id as NodeId))
        {
            return Err("An aliased or reflected require cannot be resolved by the game build; use direct literal includes".into());
        }
    }
    for node in &ast.nodes {
        if let Node::Index(obj, key, _) = node {
            let mut base = *obj;
            while let Node::Paren(inner) = ast.node(base) {
                base = *inner;
            }
            if direct_name(&ast, base, "_ENV") {
                let is_require = match ast.node(*key) {
                    Node::Name(sym) => ast.strings.get(*sym) == "require",
                    Node::Str(raw) => string_bytes(raw).is_ok_and(|b| b == b"require"),
                    _ => false,
                };
                if is_require {
                    return Err("An aliased or reflected require cannot be resolved by the game build; use direct literal includes".into());
                }
            }
        }
    }
    if resolution.globals.iter().any(|(name, bid)| {
        ast.strings.get(*name) == "require"
            && resolution
                .binding_write_counts
                .get(*bid as usize)
                .copied()
                .unwrap_or(0)
                > 0
    }) {
        return Err("LB game build cannot replace the include loader".into());
    }
    let env_rebound = ast_binds_or_writes_env(&ast, &resolution);
    if env_rebound && !direct.is_empty() {
        return Err("LB game build cannot resolve require under a rebound _ENV".into());
    }
    Ok((result, env_rebound))
}
fn key_for(project: &LuaProject, name: &str) -> Option<String> {
    if project.modules.contains_key(name) {
        return Some(name.to_owned());
    }
    let init = format!("{name}.init");
    project.modules.contains_key(&init).then_some(init)
}
pub(crate) fn quote(value: &str) -> String {
    let mut out = String::from("\"");
    for b in value.bytes() {
        match b {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            32..=126 => out.push(b as char),
            _ => out.push_str(&format!("\\{b:03}")),
        }
    }
    out.push('"');
    out
}
struct Builder<'a> {
    project: &'a LuaProject,
    sources: BTreeMap<String, String>,
    removed: BTreeMap<String, Vec<Range<usize>>>,
    aliases: BTreeMap<String, String>,
    used: Vec<String>,
    seen: BTreeSet<String>,
    env_isolation: bool,
}
impl Builder<'_> {
    fn visit(&mut self, key: &str) -> Result<(), String> {
        if !self.seen.insert(key.to_owned()) {
            return Ok(());
        }
        if self.seen.len() > MAX_MODULES {
            return Err("too many LB source modules".into());
        }
        let source = self
            .project
            .modules
            .get(key)
            .ok_or_else(|| format!("module not found: {key}"))?;
        let (prepared, removed) = strip_development_recorded(source)?;
        self.removed.insert(key.into(), removed);
        self.used.push(key.into());
        let (deps, env_rebound) = dependencies(&prepared)?;
        if env_rebound {
            self.env_isolation = true;
        }
        for name in deps {
            let resolved = key_for(self.project, &name)
                .ok_or_else(|| format!("module not found: {name} (from {key})"))?;
            self.aliases.insert(name, resolved.clone());
            self.visit(&resolved)?;
        }
        self.sources.insert(key.into(), prepared);
        Ok(())
    }
}
/// Build an include-once program. Each source has private locals; return values are discarded.
/// Original slices are tracked before edits; blanked directives are explicitly unmapped.
pub fn link_lifeboat(project: &LuaProject) -> LinkResult {
    let failure = |diagnostic: Diagnostic| LinkResult {
        diagnostics: vec![diagnostic],
        linked_source: None,
        used_modules: vec![],
        ranges: vec![],
        injected_ambient: BTreeMap::new(),
    };
    let lb_err = |msg: String| Diagnostic::error("lifeboat-build", msg);
    let run = || -> Result<LinkResult, Diagnostic> {
        if project.modules.len() > MAX_MODULES
            || project.modules.values().map(String::len).sum::<usize>() > 8 * MAX_SOURCE
        {
            return Err(lb_err("project exceeds LB build resources".into()));
        }
        for key in project.modules.keys() {
            let root = key.split('.').next().unwrap_or(key);
            if project.ambient.contains_key(root) {
                return Err(lb_err(format!(
                    "module `{key}` collides with ambient namespace `{root}`"
                )));
            }
        }
        let mut builder = Builder {
            project,
            sources: BTreeMap::new(),
            removed: BTreeMap::new(),
            aliases: BTreeMap::new(),
            used: vec![],
            seen: BTreeSet::new(),
            env_isolation: false,
        };
        builder.visit(&project.entry).map_err(&lb_err)?;
        let mut prefix = "__lb".to_string();
        while project.modules.values().any(|s| s.contains(&prefix)) {
            prefix.push('_');
        }
        let loaders = format!("{prefix}loaders");
        let loaded = format!("{prefix}loaded");
        let aliases = format!("{prefix}aliases");
        let mut output = format!(
            "local {loaders},{loaded},{aliases}={{}},{{}},{{}}\nlocal function require(name)\n local key={aliases}[name] or name\n if {loaded}[key] then return end\n {loaded}[key]=true\n local fn={loaders}[key]\n if fn then fn() end\nend\n"
        );
        let mut ranges = vec![];
        let mut removed = Vec::new();
        let injected = crate::lifeboat_ambient::append(
            project,
            &builder.sources,
            &mut output,
            &mut ranges,
            &mut builder.env_isolation,
        )?;
        for (name, key) in &builder.aliases {
            output.push_str(&format!("{aliases}[{}]={}\n", quote(name), quote(key)));
        }
        let env_line = if builder.env_isolation {
            "local _ENV=_ENV\n"
        } else {
            ""
        };
        for key in &builder.used {
            let raw_source = &builder.sources[key];
            let bom_len = if raw_source.starts_with('\u{feff}') {
                '\u{feff}'.len_utf8()
            } else {
                0
            };
            let source = &raw_source[bom_len..];
            output.push_str(&format!(
                "{loaders}[{}]=function(...)\n{env_line}",
                quote(key)
            ));
            if output.ends_with('\n') && source.starts_with('\r') {
                output.push(' ');
            }
            let line = crate::link::count_newlines(&output) + 1;
            let output_start_byte = output.len();
            output.push_str(source);
            let output_end_byte = output.len();
            removed.extend(builder.removed[key].iter().filter_map(|span| {
                let s = span.start.saturating_sub(bom_len);
                let e = span.end.saturating_sub(bom_len);
                (s < e).then_some(output_start_byte + s..output_start_byte + e)
            }));
            let ends_newline = source.ends_with('\n') || source.ends_with('\r');
            if !ends_newline {
                output.push('\n');
            }
            if !source.is_empty() {
                let nl = crate::link::count_newlines(source);
                let output_end_line = if ends_newline {
                    line + nl.saturating_sub(1)
                } else {
                    line + nl
                };
                ranges.push(LinkedRange {
                    output_start_line: line,
                    output_end_line,
                    module: key.clone(),
                    source_start_line: 1,
                    output_start_byte,
                    output_end_byte,
                    source_start_byte: bom_len,
                });
            }
            output.push_str("end\n");
        }
        let entry_q = quote(&project.entry);
        output.push_str(&format!(
            "{loaded}[{entry_q}]=true\nreturn {loaders}[{entry_q}](...)\n",
        ));
        let code = strip_sections(&output, &mut removed).map_err(&lb_err)?;
        let ranges = exclude_blanked_ranges(project, &code, ranges, removed).map_err(&lb_err)?;
        Ok(LinkResult {
            diagnostics: vec![],
            linked_source: Some(code),
            used_modules: builder.used,
            ranges,
            injected_ambient: injected,
        })
    };
    run().unwrap_or_else(failure)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_real_directives_are_removed_and_lines_preserved() {
        let source="local text='---@section __LB_SIMULATOR_ONLY__'\n---@section __LB_SIMULATOR_ONLY__\nprint('DEV')\n---@endsection\nfunction onTick()end";
        let stripped = strip_development(source).unwrap_or_default();
        assert!(stripped.contains("local text='---@section"));
        assert!(!stripped.contains("print('DEV')"));
        assert_eq!(stripped.lines().count(), source.lines().count());
        assert!(strip_development("---@section X\nfoo()\n").is_err());
    }
    #[test]
    fn named_nested_and_pattern_sections_reach_a_fixed_point() {
        let source="---@section unused\nfunction unused() called() end\n---@endsection\n---@section EXACT called 1 c\nfunction called()end\n---@endsection c\n---@section PATTERN used%.%w+ 1 keep\nused={}\n---@endsection keep\nused.run()";
        let result = strip_sections(source, &mut Vec::new()).unwrap_or_default();
        assert!(!result.contains("function unused"));
        assert!(!result.contains("function called"));
        assert!(result.contains("used={}"));
        assert!(!result.contains("---@section"));
    }
    #[test]
    fn dependency_cycles_and_conditional_includes_are_runtime_correct_shapes() {
        let project = LuaProject {
            entry: "main".into(),
            modules: BTreeMap::from([
                ("main".into(), "if true then require('lib')end".into()),
                ("lib".into(), "require('main')\nx=3\nreturn 99".into()),
            ]),
            ambient: BTreeMap::new(),
        };
        let result = link_lifeboat(&project);
        assert!(result.linked_source.is_some(), "{:?}", result.diagnostics);
        assert_eq!(result.used_modules, vec!["main", "lib"]);
    }
}
