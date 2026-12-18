//! アドオン、ログ、HTTPのコールドパス要求。ゲームセマンティクスは各プロファイルの所有元に留まります。
use crate::{
    codec, component_host, host,
    script::Script,
    session::{self, convert, outcome},
    value_codec::{self, decimal, invalid, number},
};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
#[cfg(feature = "debug")]
use std::sync::Arc;
use storm_lua_addon::{Addon, AddonConfig, MenuProperty};
use storm_lua_bridge::{BridgeError, Status};
use storm_lua_component::{Component, ComponentConfig, ComponentStatus};
use storm_lua_spec::http::HttpToken;
use storm_lua_vm::{
    logging::LogSource,
    runner::{ErrorKind, VmError},
    value::HostFunction,
};
pub(crate) fn host_error(error: BridgeError) -> VmError {
    VmError::new(
        match error.status {
            Status::Busy => ErrorKind::Busy,
            Status::Limit => ErrorKind::Limit,
            Status::Unsupported => ErrorKind::Unsupported,
            _ => ErrorKind::Host,
        },
        error.message,
    )
}
fn environment(
    request: &Value,
) -> Result<storm_lua_spec::environment::EnvironmentProfile, BridgeError> {
    match request.get("environment") {
        None => Ok(Default::default()),
        Some(value) => serde_json::from_value(value.clone()).map_err(|e| invalid(&e.to_string())),
    }
}
fn bindings(
    request: &Value,
    host_key: u32,
) -> Result<storm_lua_vm::bindings::HostBindings, BridgeError> {
    let mut result = storm_lua_vm::bindings::HostBindings::default();
    let Some(input) = request.get("bindings") else {
        return Ok(result);
    };
    if !input.is_object() {
        return Err(invalid("bindings must be an object"));
    }
    if let Some(values) = input.get("values") {
        for (path, value) in values
            .as_object()
            .ok_or_else(|| invalid("binding values must be an object"))?
        {
            result
                .values
                .insert(path.clone(), value_codec::value(value)?);
        }
    }
    if let Some(functions) = input.get("functions") {
        for path in functions
            .as_array()
            .ok_or_else(|| invalid("binding functions must be a list"))?
        {
            let path = path
                .as_str()
                .ok_or_else(|| invalid("binding path must be text"))?
                .to_owned();
            if host_key == 0 {
                return Err(invalid("missing host binding provider"));
            }
            let name = path.clone();
            let function: HostFunction = std::sync::Arc::new(move |args| {
                let request = json!({"kind":"binding","name":name,"args":args.iter().map(value_codec::encode).collect::<Vec<_>>()});
                let bytes = host::call(host_key, &request).map_err(host_error)?;
                let value = codec::parse(&bytes).map_err(host_error)?;
                value_codec::values(&value).map_err(host_error)
            });
            if result.functions.insert(path, function).is_some() {
                return Err(invalid("duplicate binding path"));
            }
        }
    }
    result.validate(environment(request)?).map_err(convert)?;
    Ok(result)
}
fn require_loader(
    request: &Value,
    host_key: u32,
) -> Result<Option<storm_lua_vm::source::RequireLoader>, BridgeError> {
    match request.get("requireLoader") {
        None | Some(Value::Bool(false)) => Ok(None),
        Some(Value::Bool(true)) => {
            if host_key == 0 {
                return Err(invalid("missing source provider"));
            }
            Ok(Some(storm_lua_vm::source::RequireLoader::new(
                move |name| {
                    let bytes = host::call(host_key, &json!({"kind":"source", "name":name}))
                        .map_err(host_error)?;
                    let result = codec::parse(&bytes).map_err(host_error)?;
                    let name = result["name"]
                        .as_str()
                        .ok_or_else(|| host_error(invalid("source chunk name is missing")))?
                        .to_owned();
                    let source = codec::byte_array(&result["source"]).map_err(host_error)?;
                    let chunk = storm_lua_vm::source::SourceChunk { name, source };
                    chunk.validate()?;
                    Ok(chunk)
                },
            )))
        }
        _ => Err(invalid("requireLoader must be Boolean")),
    }
}
pub(crate) fn create_vehicle(
    instructions: u32,
    memory: u32,
    host_key: u32,
    bytes: &[u8],
) -> Result<usize, BridgeError> {
    let request = codec::parse(bytes)?;
    let properties = match request.get("properties") {
        None => Default::default(),
        Some(value) => {
            codec::properties(&serde_json::to_vec(value).map_err(|e| invalid(&e.to_string()))?)?
        }
    };
    let vm = storm_lua_microcontroller::Microcontroller::new(
        storm_lua_microcontroller::MicrocontrollerConfig {
            limits: session::limits_with_config(instructions, memory, &request)?,
            properties,
            environment: environment(&request)?,
            bindings: bindings(&request, host_key)?,
            require_loader: require_loader(&request, host_key)?,
            control_namespace: match request.get("controlNamespace") {
                None | Some(Value::Null) => None,
                Some(Value::String(name)) => Some(name.clone()),
                _ => return Err(invalid("controlNamespace must be text")),
            },
            random: None,
            deterministic_random: false,
        },
    )
    .map_err(convert)?;
    #[allow(unused_mut)]
    let mut vm = vm;
    match request.get("pausePoll") {
        None | Some(Value::Bool(false)) => {}
        Some(Value::Bool(true)) => {
            if host_key == 0 {
                return Err(invalid("missing pause poll provider"));
            }
            #[cfg(feature = "debug")]
            vm.set_pause_poll(Some(Arc::new(move || {
                // 応答は1バイトの0または1。それ以外を続行や停止に読み替えません。
                match host::call(host_key, &json!({"kind":"pausePoll"}))
                    .map_err(host_error)?
                    .as_slice()
                {
                    [0] => Ok(false),
                    [1] => Ok(true),
                    _ => Err(VmError::new(
                        ErrorKind::Host,
                        "pause poll must answer one byte, 0 or 1",
                    )),
                }
            })))
            .map_err(convert)?;
            #[cfg(not(feature = "debug"))]
            return Err(BridgeError::new(
                Status::Unsupported,
                "debugger was disabled for this build",
            ));
        }
        _ => return Err(invalid("pausePoll must be Boolean")),
    }
    session::insert(Script::Vehicle(Box::new(vm)))
}
pub(crate) fn create_addon(
    instructions: u32,
    memory: u32,
    host_key: u32,
    bytes: &[u8],
) -> Result<usize, BridgeError> {
    let request = codec::parse(bytes)?;
    let entries = request["server"]
        .as_array()
        .ok_or_else(|| invalid("server must contain explicitly provided names"))?;
    if entries.len() > 512 || (!entries.is_empty() && host_key == 0) {
        return Err(invalid("invalid server provider configuration"));
    }
    let mut server = BTreeMap::new();
    for entry in entries {
        let name = entry
            .as_str()
            .ok_or_else(|| invalid("server function name must be text"))?
            .to_owned();
        let method = name.clone();
        let function: HostFunction = std::sync::Arc::new(move |args| {
            let request = json!({"kind":"server","name":method,"args":args.iter().map(value_codec::encode).collect::<Vec<_>>()});
            let bytes = host::call(host_key, &request).map_err(host_error)?;
            let value = codec::parse(&bytes).map_err(host_error)?;
            value_codec::values(&value).map_err(host_error)
        });
        if server.insert(name, function).is_some() {
            return Err(invalid("duplicate server binding name"));
        }
    }
    let savedata = if request["savedata"].is_null() {
        None
    } else {
        Some(value_codec::value(&request["savedata"])?)
    };
    let property_bytes =
        serde_json::to_vec(&request["properties"]).map_err(|e| invalid(&e.to_string()))?;
    let config = AddonConfig {
        limits: session::limits_with_config(instructions, memory, &request)?,
        is_world_create: request["newWorld"]
            .as_bool()
            .ok_or_else(|| invalid("newWorld must be Boolean"))?,
        properties: codec::properties(&property_bytes)?,
        savedata,
        server,
        scoped_server: Vec::new(),
        dev_logs: false,
        random: None,
        deterministic_random: false,
        environment: environment(&request)?,
        bindings: bindings(&request, host_key)?,
        require_loader: require_loader(&request, host_key)?,
    };
    session::insert(Script::Addon(Box::new(
        Addon::new(config).map_err(convert)?,
    )))
}
pub(crate) fn create_component(
    instructions: u32,
    memory: u32,
    host_key: u32,
    bytes: &[u8],
) -> Result<usize, BridgeError> {
    let request = codec::parse(bytes)?;
    match request.get("requireLoader") {
        None | Some(Value::Bool(false)) => {}
        Some(Value::Bool(true)) => {
            return Err(BridgeError::new(
                Status::Unsupported,
                "requireLoader is not supported for component sessions",
            ));
        }
        Some(_) => return Err(invalid("requireLoader must be Boolean")),
    }
    // providers はドメイン名の配列です。実体はホスト登録側にあり、
    // 名前のあるドメインだけが Lua 環境へ登録されます（addon の server と同じ原則）。
    let names = match request.get("providers") {
        None | Some(Value::Null) => Vec::new(),
        Some(value) => value
            .as_array()
            .ok_or_else(|| invalid("providers must be a list of domain names"))?
            .iter()
            .map(|entry| {
                entry
                    .as_str()
                    .ok_or_else(|| invalid("provider domain name must be text"))
                    .map(str::to_owned)
            })
            .collect::<Result<Vec<_>, _>>()?,
    };
    let config = ComponentConfig {
        limits: session::limits_with_config(instructions, memory, &request)?,
        environment: environment(&request)?,
        bindings: bindings(&request, host_key)?,
        // ComponentConfig には require loader の入口が無いため、黙って
        // 無視せず呼び出し側（TS）で明示的に拒否します。
        random: None,
        deterministic_random: false,
        providers: component_host::providers(&names, host_key)?,
    };
    session::insert(Script::Component(Box::new(
        Component::new(config).map_err(convert)?,
    )))
}
pub(crate) fn component(handle: u32, bytes: &[u8]) -> Result<Status, BridgeError> {
    let request = codec::parse(bytes)?;
    session::with(handle, |session| {
        let vm = session.vm.component()?;
        let mut status = Status::Ok;
        let response = match request["action"].as_str() {
            Some("parse") => {
                status = outcome(vm.parse().map_err(convert)?);
                Value::Null
            }
            Some("add_to_simulation") => {
                status = outcome(vm.add_to_simulation().map_err(convert)?);
                Value::Null
            }
            Some("tick") => {
                status = outcome(vm.tick(number(&request["gameTicks"])?).map_err(convert)?);
                Value::Null
            }
            Some("render") => {
                status = outcome(vm.render().map_err(convert)?);
                Value::Null
            }
            Some("remove_from_simulation") => {
                status = outcome(vm.remove_from_simulation().map_err(convert)?);
                Value::Null
            }
            Some("status") => {
                // timeout は数値コードが未確定のため code は null です。
                let (name, code) = match vm.status() {
                    ComponentStatus::Ok => ("ok", Some(0)),
                    ComponentStatus::TickFailed => ("tickFailed", Some(2)),
                    ComponentStatus::LoadFailed => ("loadFailed", Some(3)),
                    ComponentStatus::CallbackFailed => ("callbackFailed", Some(5)),
                    ComponentStatus::TimedOut => ("timedOut", None),
                };
                json!({"status":name,"code":code})
            }
            _ => return Err(invalid("unknown component operation")),
        };
        codec::respond(&response)?;
        Ok(status)
    })
}
fn encode_menu_properties(definitions: impl IntoIterator<Item = (Vec<u8>, MenuProperty)>) -> Value {
    Value::Array(
        definitions
            .into_iter()
            .map(|(label, definition)| match definition {
                MenuProperty::Checkbox(default) => {
                    json!({"kind": "checkbox", "label": label, "default": default})
                }
                MenuProperty::Slider([min, max, increment, default]) => {
                    let mut object = Map::new();
                    object.insert("kind".into(), json!("slider"));
                    object.insert("label".into(), json!(label));
                    object.insert("minBits".into(), json!(format!("{:016x}", min.to_bits())));
                    object.insert("maxBits".into(), json!(format!("{:016x}", max.to_bits())));
                    object.insert(
                        "incrementBits".into(),
                        json!(format!("{:016x}", increment.to_bits())),
                    );
                    object.insert(
                        "defaultBits".into(),
                        json!(format!("{:016x}", default.to_bits())),
                    );
                    for (key, value) in [
                        ("min", min),
                        ("max", max),
                        ("increment", increment),
                        ("default", default),
                    ] {
                        if value.is_finite() {
                            object.insert(key.into(), json!(value));
                        }
                    }
                    Value::Object(object)
                }
            })
            .collect(),
    )
}
pub(crate) fn addon(handle: u32, bytes: &[u8]) -> Result<Status, BridgeError> {
    let request = codec::parse(bytes)?;
    session::with(handle, |session| {
        let vm = session.vm.addon()?;
        let mut status = Status::Ok;
        let response = match request["action"].as_str() {
            Some("start") => {
                status = outcome(vm.start().map_err(convert)?);
                Value::Null
            }
            Some("tick") => {
                status = outcome(
                    vm.tick(value_codec::integer(&request["gameTicks"])?)
                        .map_err(convert)?,
                );
                Value::Null
            }
            Some("dispatch") => {
                let callback = request["callback"]
                    .as_str()
                    .ok_or_else(|| invalid("callback name is missing"))?;
                status = outcome(
                    vm.dispatch(callback, &value_codec::values(&request["arguments"])?)
                        .map_err(convert)?,
                );
                Value::Null
            }
            Some("destroy") => {
                status = outcome(vm.destroy().map_err(convert)?);
                Value::Null
            }
            Some("savedata") => value_codec::encode(&vm.savedata().map_err(convert)?),
            Some("reload") => {
                status = outcome(
                    vm.reload(value_codec::value(&request["savedata"])?)
                        .map_err(convert)?,
                );
                Value::Null
            }
            Some("properties") => encode_menu_properties(vm.property_definitions()),
            _ => return Err(invalid("unknown addon operation")),
        };
        codec::respond(&response)?;
        Ok(status)
    })
}
fn token(value: &Value) -> Result<HttpToken, BridgeError> {
    Ok(HttpToken {
        generation: decimal(&value["generation"])?,
        id: number(&value["id"])?,
    })
}
pub(crate) fn http(handle: u32, bytes: &[u8]) -> Result<Status, BridgeError> {
    let request = codec::parse(bytes)?;
    session::with(handle, |session| {
        let mut status = Status::Ok;
        let response=match request["action"].as_str() {
            Some("drain")=>Value::Array(session.vm.drain_http_requests().into_iter().map(|r| json!({"token":{"generation":r.token.generation.to_string(),"id":r.token.id},"port":r.port,"request":r.request})).collect()),
            Some("reply")=>{
                let reply=codec::byte_array(&request["reply"])?;
                let result=session.vm.http_reply(token(&request["token"])?,&reply);
                session.sync_output();status=outcome(result.map_err(convert)?);Value::Null
            },
            Some("cancel")=>{session.vm.cancel_http(token(&request["token"])?).map_err(convert)?;Value::Null},
            _=>return Err(invalid("unknown HTTP operation")),
        };
        codec::respond(&response)?;
        Ok(status)
    })
}
pub(crate) fn logs(handle: u32, structured: bool) -> Result<Status, BridgeError> {
    session::with(handle, |session| {
        let logs = session.vm.drain_log_records();
        let records: Vec<_> = logs.into_iter().map(|record| {
            if structured {
                let location = record.location.map(|location| json!({"chunk": location.chunk, "line": location.line}));
                json!({"source": match record.source {LogSource::Print => "print", LogSource::Debug => "debug.log"}, "bytes": record.bytes, "location": location})
            } else {
                json!(record.bytes)
            }
        }).collect();
        codec::respond(&Value::Array(records))?;
        Ok(Status::Ok)
    })
}

/// Named callbacks keep phase/budget behavior in the Microcontroller owner.
pub(crate) fn vehicle(handle: u32, bytes: &[u8]) -> Result<Status, BridgeError> {
    let request = codec::parse(bytes)?;
    if request["action"] == "properties" {
        return session::with(handle, |session| {
            let entries: Vec<_> = session
                .vm
                .vehicle()?
                .properties()
                .iter()
                .map(|(label, value)| {
                use storm_lua_spec::property::PropertyValue;
                match value {
                    PropertyValue::Number(n) => json!({"label":label,"kind":"number","bits":format!("{:016x}",n.to_bits())}),
                    PropertyValue::Bool(b) => json!({"label":label,"kind":"bool","value":b}),
                    PropertyValue::Text(bytes) => json!({"label":label,"kind":"text","bytes":bytes}),
                }
            }).collect();
            codec::respond(&json!(entries))?;
            Ok(Status::Ok)
        });
    }
    // 1件の設定と削除。ラベルはバイト列のまま渡し、アイドル中かどうかはVehicleが判定します。
    if request["action"] == "setProperty" {
        let (label, value) = codec::property_entry(&request["entry"])?;
        return session::with(handle, |session| {
            session
                .vm
                .vehicle()?
                .set_property(&label, value)
                .map_err(session::convert)?;
            codec::respond(&Value::Null)?;
            Ok(Status::Ok)
        });
    }
    if request["action"] == "removeProperty" {
        let label = codec::byte_array(&request["label"])?;
        return session::with(handle, |session| {
            let removed = session
                .vm
                .vehicle()?
                .remove_property(&label)
                .map_err(session::convert)?;
            codec::respond(&json!(removed))?;
            Ok(Status::Ok)
        });
    }
    let name = request["name"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 1024 && !s.contains('\0'))
        .ok_or_else(|| {
            invalid("callback name must be nonempty text without NUL, at most 1024 bytes")
        })?;
    let arguments = value_codec::values(&request["arguments"])?;
    session::with(handle, |session| {
        let status = match request["action"].as_str() {
            Some("callTick") => session.call_tick(name, &arguments)?,
            Some("callDraw") => session.call_draw_with_margin(
                name,
                &arguments,
                number(&request["width"])?,
                number(&request["height"])?,
                request.get("margin").map(number).transpose()?.unwrap_or(0),
            )?,
            _ => return Err(invalid("unknown vehicle operation")),
        };
        codec::respond(&Value::Null)?;
        Ok(status)
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn bug_t1_08_create_component_rejects_require_loader_explicitly() {
        // Normal TS wire format passes `"requireLoader": false`; omitted is also valid.
        let ok_handle = create_component(
            100_000,
            4 * 1024 * 1024,
            0,
            br#"{"environment":"game","requireLoader":false,"bindings":{"values":{},"functions":[]},"providers":[]}"#,
        )
        .expect("requireLoader:false must succeed");
        session::dispose(ok_handle as u32).expect("dispose");

        // Passing `"requireLoader": true` at the WASM ABI boundary must be explicitly rejected,
        // never silently ignored!
        let err = create_component(
            100_000,
            4 * 1024 * 1024,
            1,
            br#"{"environment":"extended","requireLoader":true,"bindings":{"values":{},"functions":[]},"providers":[]}"#,
        )
        .expect_err("requireLoader:true must be rejected for component sessions");
        assert!(
            matches!(err.status, Status::Unsupported | Status::InvalidArgument),
            "unexpected status: {:?}",
            err.status
        );
        assert!(
            err.message.contains("requireLoader"),
            "unexpected message: {}",
            err.message
        );

        // Non-boolean `"requireLoader"` must also be rejected.
        let bad_type = create_component(
            100_000,
            4 * 1024 * 1024,
            0,
            br#"{"environment":"game","requireLoader":"yes","providers":[]}"#,
        )
        .expect_err("non-boolean requireLoader must be rejected");
        assert_eq!(bad_type.status, Status::InvalidArgument);
    }

    #[test]
    fn w01_menu_property_slider_preserves_non_finite_and_negative_zero_bits() {
        let handle = create_addon(
            100_000,
            4 * 1024 * 1024,
            0,
            br#"{"environment":"game","newWorld":true,"properties":[],"server":[]}"#,
        )
        .expect("create_addon");
        let handle = handle as u32;
        let script = br#"
            v1 = property.slider("special", 0/0, math.huge, -math.huge, -0.0)
            v2 = property.slider("finite", 1.5, 10.25, 0.5, 2.0)
        "#;
        session::with(handle, |s| {
            s.vm.load(script, "=w01_test").map_err(session::convert)
        })
        .expect("load");
        let status = addon(handle, br#"{"action":"properties"}"#).expect("properties");
        assert_eq!(status, Status::Ok);
        assert!(storm_lua_bridge::response_len() > 0);
        let parsed = session::with(handle, |s| {
            Ok(encode_menu_properties(s.vm.addon()?.property_definitions()))
        })
        .expect("encode properties");
        // Verify JSON serialization round-trip preserves all fields without turning them into null.
        let serialized = serde_json::to_vec(&parsed).expect("serialize");
        let parsed: serde_json::Value = serde_json::from_slice(&serialized).expect("valid json");
        let items = parsed.as_array().expect("array");
        assert_eq!(items.len(), 2);

        let find = |name: &[u8]| {
            items
                .iter()
                .find(|item| {
                    item["label"].as_array().is_some_and(|arr| {
                        arr.iter()
                            .filter_map(Value::as_u64)
                            .eq(name.iter().map(|&b| u64::from(b)))
                    })
                })
                .expect("menu property found")
        };
        let special = find(b"special");
        assert_eq!(special["kind"], "slider");
        let decode = |key: &str| {
            let bits = special[key].as_str().expect("hex bits");
            assert_eq!(bits.len(), 16);
            f64::from_bits(u64::from_str_radix(bits, 16).expect("hex"))
        };
        assert!(decode("minBits").is_nan());
        assert_eq!(decode("maxBits"), f64::INFINITY);
        assert_eq!(decode("incrementBits"), f64::NEG_INFINITY);
        assert_eq!(decode("defaultBits").to_bits(), (-0.0_f64).to_bits());

        let finite = find(b"finite");
        assert_eq!(
            finite["minBits"].as_str().unwrap(),
            format!("{:016x}", 1.5_f64.to_bits())
        );
        assert_eq!(
            finite["maxBits"].as_str().unwrap(),
            format!("{:016x}", 10.25_f64.to_bits())
        );
        assert_eq!(
            finite["incrementBits"].as_str().unwrap(),
            format!("{:016x}", 0.5_f64.to_bits())
        );
        assert_eq!(
            finite["defaultBits"].as_str().unwrap(),
            format!("{:016x}", 2.0_f64.to_bits())
        );

        session::dispose(handle).expect("dispose");
    }

    #[test]
    fn sle16_slider_emits_finite_numeric_fields_and_omits_non_finite() {
        let encoded = encode_menu_properties([
            (
                b"gain".to_vec(),
                MenuProperty::Slider([0.0, 10.0, 1.0, 5.0]),
            ),
            (
                b"nonfinite".to_vec(),
                MenuProperty::Slider([f64::NAN, f64::INFINITY, f64::NEG_INFINITY, f64::NAN]),
            ),
            (
                b"mixed".to_vec(),
                MenuProperty::Slider([f64::NAN, f64::INFINITY, 0.25, -0.0]),
            ),
        ]);
        let items = encoded.as_array().expect("array");
        assert_eq!(items.len(), 3);

        let finite = items[0].as_object().expect("finite object");
        assert_eq!(finite["min"].as_f64(), Some(0.0));
        assert_eq!(finite["max"].as_f64(), Some(10.0));
        assert_eq!(finite["increment"].as_f64(), Some(1.0));
        assert_eq!(finite["default"].as_f64(), Some(5.0));
        assert_eq!(
            finite["minBits"].as_str(),
            Some(format!("{:016x}", 0.0_f64.to_bits()).as_str())
        );
        assert_eq!(
            finite["maxBits"].as_str(),
            Some(format!("{:016x}", 10.0_f64.to_bits()).as_str())
        );
        assert_eq!(
            finite["incrementBits"].as_str(),
            Some(format!("{:016x}", 1.0_f64.to_bits()).as_str())
        );
        assert_eq!(
            finite["defaultBits"].as_str(),
            Some(format!("{:016x}", 5.0_f64.to_bits()).as_str())
        );

        let nonfinite = items[1].as_object().expect("nonfinite object");
        for key in ["min", "max", "increment", "default"] {
            assert!(
                !nonfinite.contains_key(key),
                "non-finite field `{key}` must be omitted"
            );
        }
        assert!(f64::from_bits(
            u64::from_str_radix(nonfinite["minBits"].as_str().unwrap(), 16).unwrap()
        )
        .is_nan());
        assert_eq!(
            f64::from_bits(
                u64::from_str_radix(nonfinite["maxBits"].as_str().unwrap(), 16).unwrap()
            ),
            f64::INFINITY
        );
        assert_eq!(
            f64::from_bits(
                u64::from_str_radix(nonfinite["incrementBits"].as_str().unwrap(), 16).unwrap()
            ),
            f64::NEG_INFINITY
        );
        assert!(f64::from_bits(
            u64::from_str_radix(nonfinite["defaultBits"].as_str().unwrap(), 16).unwrap()
        )
        .is_nan());

        let mixed = items[2].as_object().expect("mixed object");
        assert!(!mixed.contains_key("min"));
        assert!(!mixed.contains_key("max"));
        assert_eq!(mixed["increment"].as_f64(), Some(0.25));
        assert_eq!(mixed["default"].as_f64(), Some(-0.0));
        assert_eq!(
            mixed["defaultBits"].as_str(),
            Some(format!("{:016x}", (-0.0_f64).to_bits()).as_str())
        );
    }
}
