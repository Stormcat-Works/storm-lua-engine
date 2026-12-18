//! アダプタが所有するI/Oおよびラスタライザの状態。単一のレジストリによりモード間でのハンドルの衝突を防ぎます。
use crate::script::Script;
use std::{cell::RefCell, sync::Arc};
use storm_lua_bridge::{BridgeError, Registry, Status};
use storm_lua_microcontroller::{Microcontroller, MicrocontrollerConfig};
use storm_lua_spec::{
    abi::IoBuffer,
    draw::{ScreenError, ScreenSink},
    io::CompositeSignal,
    map::{MapProvider, MapRequest},
};
use storm_lua_vm::{
    runner::{ErrorKind, RunOutcome, VmError},
    ExecutionLimits,
};
use storm_screen_raster::raster::ScreenRaster;

pub(crate) struct Session {
    pub(crate) vm: Script,
    pub(crate) io: Option<Box<IoBuffer>>,
    pub(crate) raster: Option<ScreenRaster>,
    pub(crate) epoch: u32,
    pub(crate) replayed: usize,
    pub(crate) drawing: bool,
    map_host: Option<u32>,
}
thread_local! {static SESSIONS:RefCell<Registry<Session>>=RefCell::new(Registry::default());}
/// 位置情報をコールドパスのJSONへ変換します。チャンク名はUTF-8のまま運びます。
fn trace_detail(trace: &storm_lua_vm::runner::ErrorTrace) -> String {
    use storm_lua_vm::runner::LuaErrorStage;
    serde_json::json!({
        "stage": trace.stage.map(|stage| match stage {
            LuaErrorStage::Syntax => "syntax",
            LuaErrorStage::Runtime => "runtime",
            LuaErrorStage::Timeout => "timeout",
        }),
        "location": trace.location.as_ref().map(|location| {
            serde_json::json!({"chunk": location.chunk, "line": location.line})
        }),
        "stack": trace.stack.iter().map(|frame| serde_json::json!({
            "level": frame.level,
            "source": frame.source,
            "line": frame.line,
            "functionName": frame.function_name,
        })).collect::<Vec<_>>(),
    })
    .to_string()
}
pub(crate) fn convert(error: VmError) -> BridgeError {
    let detail = error.trace.as_deref().map(trace_detail);
    let converted = BridgeError::new(
        match error.kind {
            ErrorKind::Busy => Status::Busy,
            ErrorKind::Failed => Status::Failed,
            ErrorKind::Limit => Status::Limit,
            ErrorKind::Lua => Status::Lua,
            ErrorKind::InvalidArgument => Status::InvalidArgument,
            ErrorKind::Unsupported => Status::Unsupported,
            ErrorKind::Host => Status::Host,
        },
        error.to_string(),
    );
    match detail {
        Some(detail) => converted.with_detail(detail),
        None => converted,
    }
}
pub(crate) fn outcome(value: RunOutcome) -> Status {
    match value {
        RunOutcome::Completed => Status::Ok,
        RunOutcome::Suspended => Status::Suspended,
        RunOutcome::Missing => Status::Missing,
    }
}
pub(crate) fn limits(instructions: u32, memory: u32) -> Result<ExecutionLimits, BridgeError> {
    // 0は無制限（RustのExecutionLimits::default()と同じ既定）を表す。
    let instruction_budget = std::num::NonZeroU64::new(u64::from(instructions));
    let lua_memory_bytes = std::num::NonZeroUsize::new(memory as usize).ok_or_else(|| {
        BridgeError::new(Status::InvalidArgument, "memory budget must be nonzero")
    })?;
    if memory > 256 * 1024 * 1024 {
        return Err(BridgeError::new(
            Status::InvalidArgument,
            "Lua memory limit exceeds adapter maximum",
        ));
    }
    Ok(ExecutionLimits {
        instruction_budget,
        lua_memory_bytes: Some(lua_memory_bytes),
        ..ExecutionLimits::default()
    })
}
pub(crate) fn limits_with_config(
    instructions: u32,
    memory: u32,
    request: &serde_json::Value,
) -> Result<ExecutionLimits, BridgeError> {
    let mut base = limits(instructions, memory)?;
    match request.get("timeLimitMs") {
        None => {}
        Some(serde_json::Value::Null) => {
            base.time_limit = None;
        }
        Some(serde_json::Value::Number(value)) => {
            let ms = value
                .as_u64()
                .filter(|ms| *ms >= 1 && *ms <= u64::from(u32::MAX))
                .ok_or_else(|| {
                    BridgeError::new(
                        Status::InvalidArgument,
                        "timeLimitMs must be a positive u32 integer or null",
                    )
                })?;
            base.time_limit = Some(std::time::Duration::from_millis(ms));
        }
        Some(_) => {
            return Err(BridgeError::new(
                Status::InvalidArgument,
                "timeLimitMs must be a positive u32 integer or null",
            ));
        }
    }
    Ok(base)
}
pub(crate) fn insert(vm: Script) -> Result<usize, BridgeError> {
    let io = if matches!(&vm, Script::Vehicle(_)) {
        Some(Box::default())
    } else {
        None
    };
    SESSIONS.with(|registry| {
        let mut registry = registry
            .try_borrow_mut()
            .map_err(|_| BridgeError::new(Status::Busy, "session registry is busy"))?;
        Ok(registry.insert(Session {
            vm,
            io,
            raster: None,
            epoch: 1,
            replayed: 0,
            drawing: false,
            map_host: None,
        })? as usize)
    })
}
pub(crate) fn create(instructions: u32, memory: u32) -> Result<usize, BridgeError> {
    let vm = Microcontroller::new(MicrocontrollerConfig {
        limits: limits(instructions, memory)?,
        ..Default::default()
    })
    .map_err(convert)?;
    insert(Script::Vehicle(Box::new(vm)))
}
pub(crate) fn with<T>(
    handle: u32,
    action: impl FnOnce(&mut Session) -> Result<T, BridgeError>,
) -> Result<T, BridgeError> {
    SESSIONS.with(|registry| {
        let mut registry = registry
            .try_borrow_mut()
            .map_err(|_| BridgeError::new(Status::Busy, "session registry is busy"))?;
        action(registry.get_mut(handle)?)
    })
}
pub(crate) fn dispose(handle: u32) -> Result<Status, BridgeError> {
    SESSIONS.with(|registry| {
        registry
            .try_borrow_mut()
            .map_err(|_| BridgeError::new(Status::Busy, "session registry is busy"))?
            .remove(handle)?;
        Ok(Status::Ok)
    })
}
fn map_provider(key: u32) -> Arc<dyn MapProvider + Send + Sync> {
    // Captures only the numeric host key, so the provider is Send + Sync.
    Arc::new(move |request: &MapRequest| {
        let value = serde_json::json!({"kind":"map","width":request.width,"height":request.height,"center":request.center,"zoom":request.zoom,"colors":request.colors.map(|color|color.map(|c|c.0))});
        crate::host::call(key, &value).map_err(|e| ScreenError::Host(e.message))
    })
}
impl Session {
    pub(crate) fn idle(&self) -> Result<(), BridgeError> {
        if self.vm.is_suspended() {
            Err(BridgeError::new(Status::Busy, "callback is suspended"))
        } else if self.vm.is_failed() {
            Err(BridgeError::new(
                Status::Failed,
                "recreate the VM after failure",
            ))
        } else {
            Ok(())
        }
    }
    pub(crate) fn advance_epoch(&mut self) -> Result<(), BridgeError> {
        self.epoch = self
            .epoch
            .checked_add(1)
            .ok_or_else(|| BridgeError::new(Status::Limit, "frame epoch exhausted"))?;
        Ok(())
    }
    pub(crate) fn sync_output(&mut self) {
        if let (Script::Vehicle(vm), Some(io)) = (&mut self.vm, &mut self.io) {
            if let Some(input) = vm.take_input_changes() {
                io.input_numbers = input.numbers;
                io.input_booleans = input.booleans.map(u8::from);
            }
            let signal = vm.output();
            io.output_numbers = signal.numbers;
            for (dst, src) in io.output_booleans.iter_mut().zip(signal.booleans) {
                *dst = u8::from(src);
            }
        }
    }
    pub(crate) fn io_ptr(&mut self) -> Result<usize, BridgeError> {
        let io = self.io.as_mut().ok_or_else(|| {
            BridgeError::new(Status::InvalidArgument, "addon mode has no Composite I/O")
        })?;
        Ok((&mut **io as *mut IoBuffer) as usize)
    }
    pub(crate) fn set_map_host(&mut self, key: u32) -> Result<Status, BridgeError> {
        self.idle()?;
        self.vm.vehicle()?;
        self.map_host = if key == 0 { None } else { Some(key) };
        if let Some(raster) = &mut self.raster {
            raster.set_map_provider(self.map_host.map(map_provider));
        }
        Ok(Status::Ok)
    }
    pub(crate) fn tick(&mut self) -> Result<Status, BridgeError> {
        self.call_tick("onTick", &[])
    }
    pub(crate) fn call_tick(
        &mut self,
        name: &str,
        arguments: &[storm_lua_vm::value::LuaValue],
    ) -> Result<Status, BridgeError> {
        self.idle()?;
        let io = self.io.as_ref().ok_or_else(|| {
            BridgeError::new(
                Status::InvalidArgument,
                "use addon.tick(gameTicks) for addon mode",
            )
        })?;
        if io.input_booleans.iter().any(|v| *v > 1) {
            return Err(BridgeError::new(
                Status::InvalidArgument,
                "Boolean input must be 0 or 1",
            ));
        }
        let input = CompositeSignal {
            numbers: io.input_numbers,
            booleans: io.input_booleans.map(|v| v == 1),
        };
        self.drawing = false;
        let result = self.vm.vehicle()?.call_tick(name, arguments, &input);
        self.sync_output();
        result.map(outcome).map_err(convert)
    }
    pub(crate) fn draw(&mut self, width: u32, height: u32) -> Result<Status, BridgeError> {
        self.call_draw("onDraw", &[], width, height)
    }
    pub(crate) fn call_draw(
        &mut self,
        name: &str,
        arguments: &[storm_lua_vm::value::LuaValue],
        width: u32,
        height: u32,
    ) -> Result<Status, BridgeError> {
        self.call_draw_with_margin(name, arguments, width, height, 0)
    }
    pub(crate) fn call_draw_with_margin(
        &mut self,
        name: &str,
        arguments: &[storm_lua_vm::value::LuaValue],
        width: u32,
        height: u32,
        margin: u32,
    ) -> Result<Status, BridgeError> {
        self.idle()?;
        self.vm.vehicle()?;
        if width == 0 || height == 0 || width > 4096 || height > 4096 {
            return Err(BridgeError::new(
                Status::InvalidArgument,
                "invalid monitor size",
            ));
        }
        let twice = margin.checked_mul(2).ok_or(ScreenError::InvalidSize)?;
        let output = (
            width.checked_add(twice).ok_or(ScreenError::InvalidSize)?,
            height.checked_add(twice).ok_or(ScreenError::InvalidSize)?,
        );
        let new_raster = if self
            .raster
            .as_ref()
            .is_none_or(|r| r.dimensions() != output || r.margin() != margin)
        {
            let mut raster = ScreenRaster::with_margin(width, height, margin)?;
            raster.set_map_provider(self.map_host.map(map_provider));
            Some(raster)
        } else {
            None
        };
        self.advance_epoch()?;
        if let Some(raster) = new_raster {
            self.raster = Some(raster);
        }
        let raster = self
            .raster
            .as_mut()
            .ok_or_else(|| BridgeError::new(Status::Failed, "missing raster"))?;
        raster.begin_frame();
        self.replayed = 0;
        self.drawing = true;
        let result = self.vm.vehicle()?.call_draw(name, arguments, width, height);
        self.sync_output();
        let replay = self.refresh_frame();
        match result {
            Err(e) => Err(convert(e)),
            Ok(value) => {
                replay?;
                Ok(outcome(value))
            }
        }
    }
    pub(crate) fn refresh_frame(&mut self) -> Result<(), BridgeError> {
        if !self.drawing {
            return Ok(());
        }
        if let (Some(raster), Script::Vehicle(vm)) = (&mut self.raster, &self.vm) {
            let commands = vm.commands();
            for command in commands.iter().skip(self.replayed) {
                raster.submit(command)?;
                self.replayed += 1;
            }
        }
        Ok(())
    }
    pub(crate) fn reset(&mut self) -> Result<Status, BridgeError> {
        self.vm.vehicle()?.reset().map_err(convert)?;
        self.advance_epoch()?;
        self.raster = None;
        self.replayed = 0;
        self.drawing = false;
        if let Some(io) = &mut self.io {
            **io = IoBuffer::default();
        }
        self.sync_output();
        Ok(Status::Ok)
    }
    #[cfg(feature = "debug")]
    pub(crate) fn resume(
        &mut self,
        mode: storm_lua_vm::runner::StepMode,
        carry: bool,
    ) -> Result<Status, BridgeError> {
        self.advance_epoch()?;
        let result = self.vm.resume_with(mode, carry);
        self.sync_output();
        let replay = self.refresh_frame();
        match result {
            Err(e) => Err(convert(e)),
            Ok(value) => {
                replay?;
                Ok(outcome(value))
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::services::create_vehicle;

    #[test]
    fn w02_invalid_draw_dimensions_preserve_epoch_raster_and_drawing_state() {
        let handle = create_vehicle(100_000, 4 * 1024 * 1024, 0, b"{}").expect("create_vehicle");
        let handle = handle as u32;
        with(handle, |s| {
            s.vm.load(b"function onDraw() end", "=w02_test")
                .map_err(convert)
        })
        .expect("load");
        let status = with(handle, |s| s.call_draw("onDraw", &[], 32, 32)).expect("initial draw");
        assert_eq!(status, Status::Ok);

        let (epoch_before, raster_before, drawing_before) = with(handle, |s| {
            Ok((
                s.epoch,
                s.raster.as_ref().map(|r| (r.dimensions(), r.margin())),
                s.drawing,
            ))
        })
        .expect("inspect before");
        assert_eq!(raster_before, Some(((32, 32), 0)));
        assert!(drawing_before);

        // Zero dimensions without margin
        let err = with(handle, |s| s.call_draw("onDraw", &[], 0, 0)).expect_err("0x0 must fail");
        assert_eq!(err.status, Status::InvalidArgument);

        // Zero logical width with non-zero margin
        let err = with(handle, |s| s.call_draw_with_margin("onDraw", &[], 0, 10, 5))
            .expect_err("0x10 margin 5 must fail");
        assert_eq!(err.status, Status::InvalidArgument);

        // Exceeds 4096 logical width
        let err =
            with(handle, |s| s.call_draw("onDraw", &[], 4097, 32)).expect_err("4097x32 must fail");
        assert_eq!(err.status, Status::InvalidArgument);

        // Valid logical dimensions but margin pushes output over 4096
        let err = with(handle, |s| {
            s.call_draw_with_margin("onDraw", &[], 4096, 32, 1)
        })
        .expect_err("4096 + margin 1 must fail");
        assert_eq!(err.status, Status::InvalidArgument);

        let (epoch_after, raster_after, drawing_after) = with(handle, |s| {
            Ok((
                s.epoch,
                s.raster.as_ref().map(|r| (r.dimensions(), r.margin())),
                s.drawing,
            ))
        })
        .expect("inspect after");
        assert_eq!(epoch_after, epoch_before);
        assert_eq!(raster_after, raster_before);
        assert_eq!(drawing_after, drawing_before);

        dispose(handle).expect("dispose");
    }
}
