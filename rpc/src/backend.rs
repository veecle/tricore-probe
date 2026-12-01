use crate::protocol::{BreakpointKind, Command};
use anyhow::{bail, Context};
use rust_mcd::{
    breakpoint::TriggerType,
    core::{Core, Trigger},
};
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub trait Backend {
    fn register_group(&mut self, _core: usize, _name: &str) -> anyhow::Result<usize> {
        Ok(0)
    }
    // Only the deterministic mock uses this hook; hardware executes the actual instructions.
    fn arm_mock_payload(&mut self, _completion: u32) {}

    fn execute(&mut self, command: &Command) -> anyhow::Result<Value>;
    fn detach(&mut self) -> anyhow::Result<()>;
}

pub struct Hardware<'a> {
    pub cores: &'a [Core<'a>],
    pub device: String,
    pub core_indices: Vec<usize>,
    pub breakpoints: BTreeMap<u64, (usize, Trigger<'a>)>,
    pub next_id: u64,
}
impl Hardware<'_> {
    fn core(&self, index: usize) -> anyhow::Result<&Core<'_>> {
        let position = self
            .core_indices
            .iter()
            .position(|&id| id == index)
            .context("Core is not selected in this session")?;
        self.cores.get(position).context("Invalid core index")
    }
}
impl Backend for Hardware<'_> {
    fn register_group(&mut self, core: usize, name: &str) -> anyhow::Result<usize> {
        let groups = self.core(core)?.register_groups()?;
        let mut found = None;
        for index in 0..groups.group_count() {
            if groups.get_group(index)?.register(name).is_some() {
                anyhow::ensure!(found.is_none(), "Ambiguous register {name}");
                found = Some(index);
            }
        }
        found.with_context(|| format!("Required register {name} is unavailable"))
    }

    fn execute(&mut self, command: &Command) -> anyhow::Result<Value> {
        match command {
            Command::Spaces(p) => {
                return Ok(json!(self.core(p.core)?.memory_spaces()?.iter().map(|r|json!({"id":r.id,"name":r.name,"start":format!("0x{:x}",r.start),"end":format!("0x{:x}",r.end),"bits_per_unit":r.bits_per_unit})).collect::<Vec<_>>()));
            }
            Command::Status(_) => {
                return Ok(
                    json!({"attached":true,"device":self.device,"cores":self.cores.len(),"core_indices":self.core_indices,"backend":"mcd"}),
                )
            }
            Command::State(p) => {
                let state = self.core(p.core)?.query_state()?;
                return Ok(json!({
                    "state": format!("{:?}", state.state).to_lowercase(),
                    "stop_reason": state.stop_reason,
                    "info": state.info,
                    "hardware_thread_id": state.hw_thread_id,
                    "mcd_trigger_id": state.trigger_id,
                    "events": {
                        "stopped": state.events.stopped,
                        "trigger_changed": state.events.trigger_changed,
                        "memory_changed": state.events.memory_change,
                        "register_changed": state.events.register_changed,
                        "trace_changed": state.events.trace_changed,
                        "channel_pending": state.events.chl_pending
                    }
                }));
            }
            Command::Halt(p) => self.core(p.core)?.stop(false)?,
            Command::NativeTriggers(p) => return Ok(json!(self.core(p.core)?.trigger_ids()?)),
            Command::ResumeGlobal(p) => self.core(p.core)?.run_scoped(true)?,
            Command::Resume(p) => self.core(p.core)?.run()?,
            Command::Step(p) => self.core(p.core)?.step()?,
            Command::ResetClasses(p) => {
                let classes = self.core(p.core)?.get_reset_classes()?
                    .map(|class| Ok(json!({"class":class.index(),"description":class.get_info()?.to_string()})))
                    .collect::<anyhow::Result<Vec<_>>>()?;
                return Ok(json!(classes));
            }
            Command::Reset(p) => {
                let core = self.core(p.core)?;
                let class = core
                    .get_reset_classes()?
                    .find(|class| class.index() == p.class)
                    .context("Unsupported reset class")?;
                core.reset(class, p.halt)?;
            }
            Command::Read(p) => {
                return Ok(
                    json!({"data":self.core(p.core)?.read_memory(p.address.0,p.length,p.space,p.width)?}),
                )
            }
            Command::Write(p) => {
                self.core(p.core)?
                    .write_memory(p.address.0, p.data.clone(), p.space, p.width)?
            }
            Command::RegisterRead(p) => {
                let core = self.core(p.core)?;
                let groups = core.register_groups()?;
                let group = groups.get_group(p.group)?;
                let reg = group.register(&p.name).context("Unknown register")?;
                return Ok(json!({"value":reg.read()?}));
            }
            Command::RegisterWrite(p) => {
                let core = self.core(p.core)?;
                let groups = core.register_groups()?;
                let group = groups.get_group(p.group)?;
                let reg = group.register(&p.name).context("Unknown register")?;
                reg.write(p.value)?;
            }
            Command::ExactIp(p) | Command::Breakpoint(p) => {
                let position = self
                    .core_indices
                    .iter()
                    .position(|&id| id == p.core)
                    .context("Core is not selected in this session")?;
                let core = &self.cores[position];
                let kind = match p.kind {
                    BreakpointKind::Instruction => TriggerType::IP,
                    BreakpointKind::ReadWrite => TriggerType::RW,
                };
                let trigger = if matches!(command, Command::ExactIp(_)) {
                    core.create_exact_ip_breakpoint(p.address.0)?
                } else {
                    core.create_hardware_breakpoint(kind, p.address.0, p.size)?
                };
                let native_id = trigger.id();
                let id = self.next_id;
                self.next_id += 1;
                // Retain the handle even if activation fails, so detach can clean it up.
                self.breakpoints.insert(id, (position, trigger));
                core.activate_triggers().with_context(|| format!("Breakpoint {id} was created but activation failed; remove it or detach before retrying"))?;
                return Ok(if matches!(command, Command::ExactIp(_)) {
                    json!({"id":id, "native_id":native_id})
                } else {
                    json!({"id":id})
                });
            }
            Command::RemoveModel(p) | Command::RemoveBreakpoint(p) => {
                let (index, trigger) = self
                    .breakpoints
                    .get(&p.id)
                    .context("Unknown breakpoint id")?;
                let index = *index;
                if matches!(command, Command::RemoveModel(_)) {
                    trigger.remove_sole_trigger()?;
                    self.breakpoints.remove(&p.id);
                } else {
                    trigger.remove()?;
                    self.breakpoints.remove(&p.id);
                    self.cores[index].activate_triggers()?;
                }
            }
            _ => bail!("Session lifecycle command cannot run as a target operation"),
        }
        Ok(json!({}))
    }
    fn detach(&mut self) -> anyhow::Result<()> {
        let ids: Vec<_> = self.breakpoints.keys().copied().collect();
        for id in ids {
            let (index, trigger) = &self.breakpoints[&id];
            let index = *index;
            trigger.remove()?;
            self.breakpoints.remove(&id);
            self.cores[index].activate_triggers()?;
        }
        Ok(())
    }
}

/// A deliberately small, deterministic target simulator for API development.
#[derive(Default)]
pub struct Mock {
    memory: BTreeMap<u64, u8>,
    registers: BTreeMap<String, u32>,
    breakpoints: BTreeMap<u64, u64>,
    next_id: u64,
    running: bool,
    payload_completion: Option<u32>,
}
impl Mock {
    fn core(index: usize) -> anyhow::Result<()> {
        anyhow::ensure!(index == 0, "Invalid core index");
        Ok(())
    }
    fn register(group: usize, name: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            group == 0 && crate::payload::register_names().iter().any(|n| n == name),
            "Unknown register or group"
        );
        Ok(())
    }
}
impl Backend for Mock {
    fn arm_mock_payload(&mut self, completion: u32) {
        self.payload_completion = Some(completion);
    }
    fn execute(&mut self, command: &Command) -> anyhow::Result<Value> {
        match command {
            Command::Spaces(p) => {
                Self::core(p.core)?;
                return Ok(
                    json!([{"id":1,"name":"mock","start":"0x0","end":"0xffffffffffffffff","bits_per_unit":8}]),
                );
            }
            Command::Status(_) => {
                return Ok(
                    json!({"attached":true,"device":"mock","cores":1,"core_indices":[0],"backend":"mock"}),
                )
            }
            Command::State(p) => {
                Self::core(p.core)?;
                return Ok(json!({"state":if self.running {"running"} else {"halted"}}));
            }
            Command::Halt(p) => {
                Self::core(p.core)?;
                self.running = false;
            }
            Command::NativeTriggers(p) => {
                Self::core(p.core)?;
                return Ok(json!(self.breakpoints.keys().collect::<Vec<_>>()));
            }
            Command::ResumeGlobal(p) | Command::Resume(p) => {
                Self::core(p.core)?;
                self.running = true;
                if let Some(completion) = self.payload_completion.take() {
                    self.registers.insert("PC".into(), completion);
                    self.running = false;
                }
            }
            Command::Step(p) => {
                Self::core(p.core)?;
                anyhow::ensure!(!self.running, "Core must be halted");
                let pc = self.registers.entry("PC".into()).or_default();
                *pc = pc.wrapping_add(2);
            }
            Command::ResetClasses(p) => {
                Self::core(p.core)?;
                return Ok(json!([{"class":0,"description":"Mock reset"}]));
            }
            Command::Reset(p) => {
                Self::core(p.core)?;
                anyhow::ensure!(p.class == 0, "Unsupported reset class");
                self.registers.clear();
                self.running = !p.halt;
            }
            Command::Read(p) => {
                anyhow::ensure!(p.space.map_or(true, |id| id == 1), "Unknown memory space");
                Self::core(p.core)?;
                return Ok(
                    json!({"data":(0..p.length).map(|i| self.memory.get(&(p.address.0+i as u64)).copied().unwrap_or(0)).collect::<Vec<_>>()}),
                );
            }
            Command::Write(p) => {
                anyhow::ensure!(p.space.map_or(true, |id| id == 1), "Unknown memory space");
                Self::core(p.core)?;
                for (i, b) in p.data.iter().enumerate() {
                    self.memory.insert(p.address.0 + i as u64, *b);
                }
            }
            Command::RegisterRead(p) => {
                Self::core(p.core)?;
                Self::register(p.group, &p.name)?;
                return Ok(json!({"value":self.registers.get(&p.name).copied().unwrap_or(0)}));
            }
            Command::RegisterWrite(p) => {
                Self::core(p.core)?;
                Self::register(p.group, &p.name)?;
                self.registers.insert(p.name.clone(), p.value);
            }
            Command::ExactIp(p) | Command::Breakpoint(p) => {
                Self::core(p.core)?;
                self.next_id += 1;
                self.breakpoints.insert(self.next_id, p.address.0);
                return Ok(if matches!(command, Command::ExactIp(_)) {
                    json!({"id":self.next_id,"native_id":self.next_id})
                } else {
                    json!({"id":self.next_id})
                });
            }
            Command::RemoveModel(p) | Command::RemoveBreakpoint(p) => {
                if matches!(command, Command::RemoveModel(_)) {
                    anyhow::ensure!(self.breakpoints.len() == 1, "Trigger ownership changed");
                }
                self.breakpoints
                    .remove(&p.id)
                    .context("Unknown breakpoint id")?;
            }
            _ => bail!("Invalid target operation"),
        }
        Ok(json!({}))
    }
    fn detach(&mut self) -> anyhow::Result<()> {
        self.breakpoints.clear();
        Ok(())
    }
}

#[derive(Debug)]
pub struct ArmFailure {
    pub details: Value,
}
impl std::fmt::Display for ArmFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Breakpoint arm failed; inspect error.data for phase and retained breakpoint"
        )
    }
}
impl std::error::Error for ArmFailure {}

/// Halt, create/activate and resume without intervening HTTP requests.
/// On failure, retain any trigger for removal/detach and never retry resume.
pub fn arm_breakpoint(
    backend: &mut dyn Backend,
    params: crate::protocol::Breakpoint,
) -> anyhow::Result<Value> {
    use crate::protocol::Core;
    let core = params.core;
    let mut phase = "initial_state";
    let mut breakpoint_id = None;
    let mut creation_attempted = false;
    let started = std::time::Instant::now();
    let mut timings = serde_json::Map::new();
    let operation = (|| -> anyhow::Result<()> {
        let initial = backend.execute(&Command::State(Core { core }))?;
        anyhow::ensure!(
            initial["state"] == "running",
            "Core must be running before arming; observed {}",
            initial["state"]
        );
        phase = "halt";
        backend.execute(&Command::Halt(Core { core }))?;
        timings.insert(
            "halt_return_ms".into(),
            json!(started.elapsed().as_secs_f64() * 1000.0),
        );
        phase = "confirm_halted";
        wait_state(backend, core, false)?;
        timings.insert(
            "halt_confirmed_ms".into(),
            json!(started.elapsed().as_secs_f64() * 1000.0),
        );
        phase = "create_activate";
        creation_attempted = true;
        let result = backend.execute(&Command::Breakpoint(params))?;
        breakpoint_id = Some(result["id"].as_u64().context("Missing breakpoint ID")?);
        timings.insert(
            "activated_ms".into(),
            json!(started.elapsed().as_secs_f64() * 1000.0),
        );
        phase = "resume";
        backend.execute(&Command::Resume(Core { core }))?;
        timings.insert(
            "resume_return_ms".into(),
            json!(started.elapsed().as_secs_f64() * 1000.0),
        );
        // It may already have hit by the next state query. Do not require a
        // running sample here, and do not issue a second resume.
        Ok(())
    })();
    if let Err(error) = operation {
        return Err(ArmFailure {
            details: json!({"phase":phase,"error":format!("{error:#}"),
            "breakpoint_id":breakpoint_id,"creation_attempted":creation_attempted,
            "resume_retried":false,"timings_ms":timings,
            "elapsed_ms":started.elapsed().as_secs_f64()*1000.0}),
        }
        .into());
    }
    Ok(json!({"id":breakpoint_id,"resume_accepted":true,"timings_ms":timings}))
}

#[derive(Debug)]
pub struct ExclusiveFailure {
    pub details: Value,
}
impl std::fmt::Display for ExclusiveFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f,"Exclusive operation failed; inspect error.data for completed operations and restoration results")
    }
}
impl std::error::Error for ExclusiveFailure {}

/// One worker command owns this entire sequence; HTTP batches do not provide this guarantee.
pub fn exclusive(
    backend: &mut dyn Backend,
    params: &crate::protocol::Exclusive,
) -> anyhow::Result<Value> {
    use crate::protocol::{Command, Core};
    let mut restore = Vec::new();
    let mut attempted = Vec::new();
    let mut results = Vec::new();
    let operation = (|| -> anyhow::Result<()> {
        // Read all initial states before changing any core.
        for &core in params.halt_cores.as_deref().unwrap_or(&[]) {
            let state = backend.execute(&Command::State(Core { core }))?;
            match state["state"].as_str() {
                Some("running") => restore.push(core),
                Some("halted" | "debug") => (),
                _ => bail!("Cannot preserve unknown core state for core {core}"),
            }
        }
        for &core in &restore {
            attempted.push(core);
            backend.execute(&Command::Halt(Core { core }))?;
            wait_state(backend, core, false)?;
        }
        for op in &params.operations {
            results.push(backend.execute(op)?);
        }
        Ok(())
    })();
    let mut cleanup = Vec::new();
    // A failed halt may already have stopped the core. Untouched cores are left alone.
    for core in attempted {
        let result = backend
            .execute(&Command::Resume(Core { core }))
            .and_then(|_| wait_state(backend, core, true));
        cleanup.push(json!({"core":core,"restored":result.is_ok(),"error":result.err().map(|e|format!("{e:#}"))}));
    }
    let restoration_ok = cleanup.iter().all(|c| c["restored"] == true);
    let details = json!({"results":results,"completed_operations":results.len(),"operation_error":operation.as_ref().err().map(|e|format!("{e:#}")),"restoration":cleanup,"restoration_confirmed":restoration_ok,"rollback":false});
    if operation.is_err() || !restoration_ok {
        return Err(ExclusiveFailure { details }.into());
    }
    Ok(details)
}
fn wait_state(backend: &mut dyn Backend, core: usize, running: bool) -> anyhow::Result<()> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let state = backend.execute(&Command::State(crate::protocol::Core { core }))?;
        let state = state["state"].as_str().context("Missing core state")?;
        if (running && state == "running") || (!running && matches!(state, "halted" | "debug")) {
            return Ok(());
        }
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "Timed out confirming core {core} state"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct FaultBackend {
        inner: Mock,
        fail_halt: bool,
        fail_resume: bool,
        resume_calls: usize,
    }
    impl Backend for FaultBackend {
        fn execute(&mut self, command: &Command) -> anyhow::Result<Value> {
            match command {
                Command::Halt(_) if self.fail_halt => {
                    self.inner.execute(command)?;
                    bail!("Lost halt acknowledgement");
                }
                Command::Resume(_) => {
                    self.resume_calls += 1;
                    if self.fail_resume {
                        bail!("Resume failed");
                    }
                }
                _ => (),
            }
            self.inner.execute(command)
        }
        fn detach(&mut self) -> anyhow::Result<()> {
            self.inner.detach()
        }
    }
    fn operation() -> crate::protocol::Exclusive {
        crate::protocol::Exclusive {
            halt_cores: Some(vec![0]),
            operations: vec![Command::State(crate::protocol::Core { core: 0 })],
        }
    }
    #[test]
    fn failed_halt_still_restores_original_running_state() {
        let mut backend = FaultBackend {
            inner: Mock::default(),
            fail_halt: true,
            fail_resume: false,
            resume_calls: 0,
        };
        backend.inner.running = true;
        let error = exclusive(&mut backend, &operation()).unwrap_err();
        assert_eq!(backend.resume_calls, 1);
        assert!(backend.inner.running);
        assert_eq!(
            error.downcast_ref::<ExclusiveFailure>().unwrap().details["restoration_confirmed"],
            true
        );
    }
    #[test]
    fn restoration_failure_is_reported_even_after_successful_reads() {
        let mut backend = FaultBackend {
            inner: Mock::default(),
            fail_halt: false,
            fail_resume: true,
            resume_calls: 0,
        };
        backend.inner.running = true;
        let error = exclusive(&mut backend, &operation()).unwrap_err();
        let details = &error.downcast_ref::<ExclusiveFailure>().unwrap().details;
        assert_eq!(details["completed_operations"], 1);
        assert_eq!(details["restoration_confirmed"], false);
        assert!(!backend.inner.running);
    }
    #[test]
    fn originally_halted_core_is_never_resumed() {
        let mut backend = FaultBackend {
            inner: Mock::default(),
            fail_halt: false,
            fail_resume: true,
            resume_calls: 0,
        };
        exclusive(&mut backend, &operation()).unwrap();
        assert_eq!(backend.resume_calls, 0);
    }
    #[test]
    fn initial_state_failure_does_not_change_any_core() {
        let mut backend = FaultBackend {
            inner: Mock::default(),
            fail_halt: false,
            fail_resume: false,
            resume_calls: 0,
        };
        backend.inner.running = true;
        let mut operation = operation();
        operation.halt_cores = Some(vec![0, 99]);
        assert!(exclusive(&mut backend, &operation).is_err());
        assert_eq!(backend.resume_calls, 0);
        assert!(backend.inner.running);
    }
}

#[cfg(test)]
mod arm_tests {
    use super::*;
    use crate::protocol::{Address, Breakpoint};

    struct Probe {
        inner: Mock,
        calls: Vec<&'static str>,
        fail: Option<&'static str>,
        immediate_hit: bool,
    }
    impl Backend for Probe {
        fn execute(&mut self, command: &Command) -> anyhow::Result<Value> {
            let name = match command {
                Command::State(_) => "state",
                Command::Halt(_) => "halt",
                Command::Breakpoint(_) => "create",
                Command::Resume(_) => "resume",
                _ => "other",
            };
            self.calls.push(name);
            let result = self.inner.execute(command)?;
            if self.fail == Some(name) {
                bail!("Injected {name} failure");
            }
            if name == "resume" && self.immediate_hit {
                self.inner.running = false;
            }
            Ok(result)
        }
        fn detach(&mut self) -> anyhow::Result<()> {
            self.inner.detach()
        }
    }
    fn params() -> Breakpoint {
        Breakpoint {
            core: 0,
            address: Address(0x80001000),
            size: 1,
            kind: BreakpointKind::Instruction,
        }
    }
    fn probe() -> Probe {
        let inner = Mock {
            running: true,
            ..Mock::default()
        };
        Probe {
            inner,
            calls: vec![],
            fail: None,
            immediate_hit: false,
        }
    }
    #[test]
    fn arms_in_order_and_accepts_immediate_hit_without_resuming_again() {
        let mut b = probe();
        b.immediate_hit = true;
        let result = arm_breakpoint(&mut b, params()).unwrap();
        assert!(result["id"].is_u64());
        assert_eq!(result["resume_accepted"], true);
        assert_eq!(b.calls, ["state", "halt", "state", "create", "resume"]);
        assert!(!b.inner.running);
    }
    #[test]
    fn failures_report_phase_and_never_retry_or_resume_after_setup_error() {
        for (failure, phase) in [
            ("state", "initial_state"),
            ("halt", "halt"),
            ("create", "create_activate"),
            ("resume", "resume"),
        ] {
            let mut b = probe();
            b.fail = Some(failure);
            let err = arm_breakpoint(&mut b, params()).unwrap_err();
            let details = &err.downcast_ref::<ArmFailure>().unwrap().details;
            assert_eq!(details["phase"], phase);
            assert_eq!(
                b.calls.iter().filter(|&&c| c == "resume").count(),
                usize::from(failure == "resume")
            );
            if failure == "resume" {
                assert!(details["breakpoint_id"].is_u64());
            }
            if failure == "create" {
                assert_eq!(details["creation_attempted"], true);
            }
        }
    }
    #[test]
    fn already_stopped_target_is_untouched() {
        let mut b = probe();
        b.inner.running = false;
        assert!(arm_breakpoint(&mut b, params()).is_err());
        assert_eq!(b.calls, ["state"]);
        assert!(!b.inner.running);
    }
}
