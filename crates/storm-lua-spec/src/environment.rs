//! Script-visible environment contracts, shared by runtime and compiler.
use serde::{Deserialize, Serialize};

/// Script-visible functionality, independent from Vehicle/Addon and host debugging.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EnvironmentProfile {
    /// Game-facing API surface. Development helpers are not injected.
    #[default]
    Game,
    /// Explicit embedded/development extensions; not an actual-game compatibility claim.
    Extended,
}

/// Standard global functions installed in the game-facing environment.
/// 実ゲームのbase部分集合は6関数のみで、`select` は両クラスとも不在です（E13）。
pub const GAME_FUNCTIONS: &[&str] = &["ipairs", "next", "pairs", "tonumber", "tostring", "type"];
/// Additional Lua globals exposed only by the extended environment.
pub const EXTENDED_FUNCTIONS: &[&str] = &[
    "assert", "error", "pcall", "xpcall", "unpack", "print", "select",
];
/// Globals absent from the game-facing environment. `debug` exists with `log` only.
/// `require` is handled separately by the static project linker.
pub const GAME_UNAVAILABLE: &[&str] = &[
    "print",
    "pcall",
    "xpcall",
    "error",
    "assert",
    "select",
    "setmetatable",
    "getmetatable",
    "rawget",
    "rawset",
    "rawequal",
    "rawlen",
    "load",
    "loadstring",
    "loadfile",
    "dofile",
    "unpack",
    "os",
    "io",
    "coroutine",
    "collectgarbage",
    "package",
    "_G",
    "utf8",
    "_VERSION",
    "setfenv",
    "getfenv",
    "bit32",
];
/// Globals belonging exclusively to non-Vehicle environments (verified from binary `register_functions()`).
pub const VEHICLE_UNAVAILABLE_CROSS_ENV: &[&str] =
    &["server", "matrix", "g_savedata", "parser", "component"];
/// Globals belonging exclusively to non-Addon environments (verified from binary `register_functions()`).
pub const ADDON_UNAVAILABLE_CROSS_ENV: &[&str] = &[
    "screen",
    "output",
    "input",
    "map",
    "async",
    "parser",
    "component",
];
/// Globals belonging exclusively to non-Component environments (verified from binary `register_functions()`).
pub const COMPONENT_UNAVAILABLE_CROSS_ENV: &[&str] = &[
    "server",
    "g_savedata",
    "property",
    "screen",
    "output",
    "input",
    "map",
    "async",
];
/// Builtin roots visible to a Vehicle script, including the restricted logging table.
pub const VEHICLE_ROOTS: &[&str] = &[
    "math", "input", "output", "property", "screen", "string", "table", "type", "ipairs", "pairs",
    "next", "tonumber", "tostring", "map", "self", "debug", "async",
];
impl EnvironmentProfile {
    /// Whether this selected profile leaves a known Lua builtin absent.
    pub fn is_unavailable(self, name: &str) -> bool {
        GAME_UNAVAILABLE.contains(&name)
            && !(self == Self::Extended && EXTENDED_FUNCTIONS.contains(&name))
    }
    /// Vehicle-specific unavailable globals (shared unavailable builtins plus cross-environment roots).
    pub fn is_vehicle_unavailable(self, name: &str) -> bool {
        self.is_unavailable(name) || VEHICLE_UNAVAILABLE_CROSS_ENV.contains(&name)
    }
    /// Addon-specific unavailable globals (shared unavailable builtins plus cross-environment roots).
    pub fn is_addon_unavailable(self, name: &str) -> bool {
        self.is_unavailable(name) || ADDON_UNAVAILABLE_CROSS_ENV.contains(&name)
    }
    /// Component Mod unavailable globals (shared unavailable builtins plus cross-environment roots).
    pub fn is_component_unavailable(self, name: &str) -> bool {
        self.is_unavailable(name) || COMPONENT_UNAVAILABLE_CROSS_ENV.contains(&name)
    }
    /// Stable wire/profile identifier.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Game => "game",
            Self::Extended => "extended",
        }
    }
}

/// Validate a dot-separated host binding path. Environment and lifecycle ownership stay with the SDK.
pub fn valid_binding_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 128
        && path.split('.').all(|part| {
            part != "_ENV"
                && part != "_G"
                && !part.is_empty()
                && part.bytes().enumerate().all(|(i, b)| {
                    b == b'_' || b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit())
                })
        })
}

/// Builtin roots visible to a Component Mod script, including the restricted logging table.
pub const COMPONENT_ROOTS: &[&str] = &[
    "math",
    "string",
    "table",
    "debug",
    "matrix",
    "parser",
    "component",
    "ipairs",
    "next",
    "pairs",
    "tonumber",
    "tostring",
    "type",
];
/// Vehicle callbacks invoked externally, not ordinary dead global functions.
pub const VEHICLE_CALLBACKS: &[&str] = &["onTick", "onDraw", "httpReply"];
/// Component Mod callbacks invoked externally, not ordinary dead global functions.
pub const COMPONENT_CALLBACKS: &[&str] = &[
    "onParse",
    "onAddToSimulation",
    "onTick",
    "onRender",
    "onRemoveFromSimulation",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_unavailable_includes_absent_lua_53_and_51_globals() {
        for name in ["utf8", "_VERSION", "setfenv", "getfenv", "bit32"] {
            assert!(
                GAME_UNAVAILABLE.contains(&name),
                "{name} must be in GAME_UNAVAILABLE"
            );
            assert!(EnvironmentProfile::Game.is_unavailable(name));
            assert!(EnvironmentProfile::Extended.is_unavailable(name));
        }
    }

    #[test]
    fn vehicle_unavailable_flags_base_and_cross_env_globals() {
        for name in [
            "server",
            "matrix",
            "g_savedata",
            "parser",
            "component",
            "utf8",
            "os",
        ] {
            assert!(
                EnvironmentProfile::Game.is_vehicle_unavailable(name),
                "expected {name} to be unavailable in Vehicle"
            );
        }
        for name in [
            "screen", "output", "input", "map", "async", "property", "math",
        ] {
            assert!(
                !EnvironmentProfile::Game.is_vehicle_unavailable(name),
                "expected {name} to be available in Vehicle"
            );
        }
        assert!(!EnvironmentProfile::Extended.is_vehicle_unavailable("pcall"));
        assert!(EnvironmentProfile::Extended.is_vehicle_unavailable("server"));
    }

    #[test]
    fn addon_unavailable_flags_base_and_cross_env_globals() {
        for name in [
            "screen",
            "output",
            "input",
            "map",
            "async",
            "parser",
            "component",
            "_VERSION",
            "io",
        ] {
            assert!(
                EnvironmentProfile::Game.is_addon_unavailable(name),
                "expected {name} to be unavailable in Addon"
            );
        }
        for name in ["server", "matrix", "g_savedata", "property", "math"] {
            assert!(
                !EnvironmentProfile::Game.is_addon_unavailable(name),
                "expected {name} to be available in Addon"
            );
        }
        assert!(!EnvironmentProfile::Extended.is_addon_unavailable("pcall"));
        assert!(EnvironmentProfile::Extended.is_addon_unavailable("screen"));
    }

    #[test]
    fn component_unavailable_flags_base_and_cross_env_globals() {
        for name in [
            "server",
            "g_savedata",
            "property",
            "screen",
            "output",
            "input",
            "map",
            "async",
            "bit32",
        ] {
            assert!(
                EnvironmentProfile::Game.is_component_unavailable(name),
                "expected {name} to be unavailable in Component"
            );
        }
        for name in ["matrix", "parser", "component", "math", "string"] {
            assert!(
                !EnvironmentProfile::Game.is_component_unavailable(name),
                "expected {name} to be available in Component"
            );
        }
        assert!(!EnvironmentProfile::Extended.is_component_unavailable("pcall"));
        assert!(EnvironmentProfile::Extended.is_component_unavailable("server"));
    }
}
