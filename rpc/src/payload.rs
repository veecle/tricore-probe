//! Controlled TC1.6 SRAM function calls. No promise of application-wide rollback.
use crate::{
    backend::Backend,
    protocol::{self as p, Address, Command},
};
use anyhow::{ensure, Context};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Scratch {
    pub address: Address,
    pub length: usize,
}
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Call {
    pub core: usize,
    pub address: Address,
    pub input: String,
    pub entry_offset: usize,
    pub scratch: Scratch,
    #[serde(default)]
    pub arguments: BTreeMap<String, u32>,
    pub result_registers: Vec<String>,
    pub timeout_ms: u64,
    pub resume_after: bool,
}
// TC1.6 SYS ISYNC (0x13 << 22 | 0x0d), RR CALLI A15 (15 << 8 | 0x2d),
// SB J +0. Source: Infineon TC1.6 vol.2, ISYNC/CALLI/J instruction encodings.
// PSPR avoids instruction-cache aliases; ISYNC flushes pipeline, not I-cache.
const TRAMPOLINE: [u8; 10] = [0x0d, 0x00, 0xc0, 0x04, 0x2d, 0x0f, 0, 0, 0x3c, 0];
const CSA_COUNT: usize = 16;
const CSA_BYTES: usize = CSA_COUNT * 64;
const CANARY: [u8; 64] = [0xa5; 64];
pub(crate) struct Plan {
    image: Vec<u8>,
    trampoline: u32,
    completion: u32,
    entry: u32,
    stack: u32,
    csa: u32,
    trap_table: u32,
}
fn csa_pointer(address: u32) -> u32 {
    ((address >> 28) << 16) | ((address >> 6) & 0xffff)
}
pub(crate) fn register_names() -> Vec<String> {
    (0..16)
        .map(|i| format!("D{i}"))
        .chain((0..16).map(|i| format!("A{i}")))
        .chain(
            ["PCXI", "FCX", "LCX", "BTV", "PSW", "ICR", "PC"]
                .into_iter()
                .map(str::to_owned),
        )
        .collect()
}
impl Call {
    pub(crate) fn plan(&self) -> anyhow::Result<Plan> {
        ensure!(
            self.core <= 2,
            "Supported core indices: 0..2 (TC1.6 AURIX global scratchpad mapping)"
        );
        ensure!(
            !self.input.is_empty()
                && self.input.len() <= 32 * 1024
                && self.input.len() % 4 == 0
                && self.input.bytes().all(|b| b.is_ascii_hexdigit()),
            "input must be 2..16384 bytes of hex, with whole 16-bit instructions"
        );
        let mut image: Vec<u8> = self
            .input
            .as_bytes()
            .chunks_exact(2)
            .map(|b| u8::from_str_radix(std::str::from_utf8(b).unwrap(), 16).unwrap())
            .collect();
        ensure!(
            self.address.0 % 4 == 0
                && self.entry_offset % 2 == 0
                && self.entry_offset < image.len(),
            "Code address must be 4-byte aligned; entry_offset must be aligned and inside input"
        );
        ensure!(
            (1..=10_000).contains(&self.timeout_ms),
            "timeout_ms must be 1..10000"
        );
        ensure!(
            self.address.0 <= u32::MAX as u64,
            "Code address must fit in 32 bits"
        );
        let base = (7 - self.core as u64) << 28;
        // Deliberately conservative common windows, not a chip-size autodetector.
        let after_trampoline = self
            .address
            .0
            .checked_add(((image.len() + 3) & !3) as u64 + TRAMPOLINE.len() as u64)
            .context("Code address overflow")?;
        let trap_table = (after_trampoline + 255) & !255;
        let code_end = trap_table + 256;
        ensure!(
            self.address.0 >= base + 0x100000 && code_end <= base + 0x104000,
            "Payload plus trampoline must fit in the selected core's first 16 KiB of global PSPR"
        );
        let scratch_end = self
            .scratch
            .address
            .0
            .checked_add(self.scratch.length as u64)
            .context("Scratch overflow")?;
        ensure!(
            self.scratch.address.0 % 64 == 0
                && self.scratch.length % 64 == 0
                && (4096..=65536).contains(&self.scratch.length),
            "scratch must be 64-byte aligned and 4096..65536 bytes"
        );
        ensure!(
            self.scratch.address.0 >= base && scratch_end <= base + 0x30000,
            "Scratch must fit in the selected core's first 192 KiB of global DSPR"
        );
        for name in self.arguments.keys() {
            ensure!(
                ["D4", "D5", "D6", "D7", "A4", "A5", "A6", "A7"].contains(&name.as_str()),
                "Only D4..D7 and A4..A7 argument registers are supported"
            );
        }
        ensure!(
            !self.result_registers.is_empty() && self.result_registers.len() <= 16,
            "Select 1..16 result registers"
        );
        for name in &self.result_registers {
            ensure!(
                register_names()[..32].contains(name),
                "Result must be a data/address register"
            );
        }
        image.resize((image.len() + 3) & !3, 0);
        let trampoline = self.address.0 as u32 + image.len() as u32;
        image.extend_from_slice(&TRAMPOLINE);
        image.resize((trap_table - self.address.0) as usize + 256, 0);
        // Each TC1.6 trap class has a 32-byte vector. Park in J +0 until host timeout/halt.
        // Do not enter the interrupted application's trap handlers with a private context.
        for class in 0..8 {
            image[(trap_table - self.address.0) as usize + class * 32] = 0x3c;
        }
        Ok(Plan {
            image,
            trampoline,
            completion: trampoline + 8,
            entry: self.address.0 as u32 + self.entry_offset as u32,
            stack: scratch_end as u32,
            csa: self.scratch.address.0 as u32,
            trap_table: trap_table as u32,
        })
    }
}
#[derive(Debug)]
pub struct Failure {
    pub details: Value,
}
impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Payload call failed; inspect error.data before recovery")
    }
}
impl std::error::Error for Failure {}
fn state(b: &mut dyn Backend, core: usize) -> anyhow::Result<String> {
    Ok(b.execute(&Command::State(p::Core { core }))?["state"]
        .as_str()
        .context("Missing state")?
        .into())
}
fn stopped(s: &str) -> bool {
    matches!(s, "halted" | "debug")
}
fn halt(b: &mut dyn Backend, core: usize) -> anyhow::Result<()> {
    if stopped(&state(b, core)?) {
        return Ok(());
    }
    b.execute(&Command::Halt(p::Core { core }))?;
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if stopped(&state(b, core)?) {
            return Ok(());
        }
        ensure!(Instant::now() < deadline, "Halt confirmation timed out");
        std::thread::sleep(Duration::from_millis(2));
    }
}
fn read_reg(
    b: &mut dyn Backend,
    core: usize,
    groups: &BTreeMap<String, usize>,
    name: &str,
) -> anyhow::Result<u32> {
    Ok(b.execute(&Command::RegisterRead(p::RegisterRead {
        core,
        group: groups[name],
        name: name.into(),
    }))?["value"]
        .as_u64()
        .context("Missing register value")? as u32)
}
fn write_reg(
    b: &mut dyn Backend,
    core: usize,
    groups: &BTreeMap<String, usize>,
    name: &str,
    value: u32,
) -> anyhow::Result<()> {
    b.execute(&Command::RegisterWrite(p::RegisterWrite {
        core,
        group: groups[name],
        name: name.into(),
        value,
    }))?;
    ensure!(
        (read_reg(b, core, groups, name)? & if name == "ICR" { 0x80ff } else { u32::MAX })
            == (value & if name == "ICR" { 0x80ff } else { u32::MAX }),
        "Register {name} readback mismatch"
    );
    Ok(())
}
fn read_mem(
    b: &mut dyn Backend,
    core: usize,
    address: u32,
    length: usize,
) -> anyhow::Result<Vec<u8>> {
    let result = b.execute(&Command::Read(p::Read {
        core,
        address: Address(address as u64),
        length,
        space: None,
        width: Some(1),
    }))?;
    Ok(serde_json::from_value(result["data"].clone())?)
}
fn write_mem(b: &mut dyn Backend, core: usize, address: u32, data: Vec<u8>) -> anyhow::Result<()> {
    b.execute(&Command::Write(p::Write {
        core,
        address: Address(address as u64),
        data: data.clone(),
        space: None,
        width: Some(1),
    }))?;
    ensure!(
        read_mem(b, core, address, data.len())? == data,
        "SRAM readback mismatch"
    );
    Ok(())
}
pub fn execute(b: &mut dyn Backend, call: &Call) -> anyhow::Result<Value> {
    let plan = call.plan()?;
    let mut saved = BTreeMap::new();
    let mut groups = BTreeMap::new();
    let mut breakpoint = None;
    let mut phase = "preflight";
    let mut touched = false;
    let mut restored = false;
    let mut original_running = false;
    let operation = (|| -> anyhow::Result<Value> {
        // Resolve every required register before stopping or modifying the target.
        for name in register_names() {
            groups.insert(name.clone(), b.register_group(call.core, &name)?);
        }
        let initial = state(b, call.core)?;
        ensure!(
            initial == "running" || stopped(&initial),
            "Cannot call payload from unknown state"
        );
        original_running = initial == "running";
        touched = true;
        phase = "halt";
        halt(b, call.core)?;
        phase = "snapshot";
        for name in register_names() {
            saved.insert(name.clone(), read_reg(b, call.core, &groups, &name)?);
        }
        phase = "prepare";
        // Reserved code/scratch may be clobbered and are intentionally not restored.
        // Reject obvious collisions with the interrupted stack/CSA even if the caller misreserved them.
        let canonical = |a: u32| match a >> 28 {
            0xd => (((7 - call.core) as u32) << 28) | (a & 0x0fff_ffff),
            0xc => (((7 - call.core) as u32) << 28) | 0x0010_0000 | (a & 0x000f_ffff),
            _ => a,
        };
        let in_scratch = |a: u32| {
            let a = canonical(a);
            a as u64 >= call.scratch.address.0
                && (a as u64) < call.scratch.address.0 + call.scratch.length as u64
        };
        let csa_addr = |v: u32| ((v >> 16) & 15) << 28 | (v & 0xffff) << 6;
        ensure!(
            !in_scratch(saved["A10"])
                && canonical(saved["A10"]) as u64
                    != call.scratch.address.0 + call.scratch.length as u64
                && !in_scratch(csa_addr(saved["PCXI"]))
                && !in_scratch(csa_addr(saved["FCX"]))
                && !in_scratch(csa_addr(saved["LCX"])),
            "Scratch overlaps current stack or CSA pointers"
        );
        ensure!(
            !(canonical(saved["PC"]) as u64 >= call.address.0
                && (canonical(saved["PC"]) as u64) < call.address.0 + plan.image.len() as u64),
            "Payload overlaps original PC"
        );
        write_mem(b, call.core, call.address.0 as u32, plan.image.clone())?;
        let mut scratch = vec![0; call.scratch.length];
        for i in 0..CSA_COUNT - 1 {
            scratch[i * 64..i * 64 + 4]
                .copy_from_slice(&csa_pointer(plan.csa + (i as u32 + 1) * 64).to_le_bytes());
        }
        scratch[CSA_BYTES..CSA_BYTES + 64].copy_from_slice(&CANARY);
        write_mem(b, call.core, plan.csa, scratch)?;
        let bp = b.execute(&Command::ExactIp(p::Breakpoint {
            core: call.core,
            address: Address(plan.completion as u64),
            kind: p::BreakpointKind::Instruction,
            size: 1,
        }))?;
        breakpoint = Some(bp["id"].as_u64().context("Missing breakpoint ID")?);
        // TC1.6 ICR.IE is bit 15. Keep priority; do not service or reconfigure watchdogs.
        for (name, value) in [
            ("ICR", saved["ICR"] & !(1 << 15)),
            ("PCXI", 0),
            ("BTV", plan.trap_table),
            ("FCX", csa_pointer(plan.csa)),
            ("LCX", csa_pointer(plan.csa + (CSA_COUNT as u32 - 2) * 64)),
            ("PSW", (saved["PSW"] & !0xff) | 0x7f),
            ("A10", plan.stack),
            ("A15", plan.entry),
        ] {
            write_reg(b, call.core, &groups, name, value)?;
        }
        for (name, &value) in &call.arguments {
            write_reg(b, call.core, &groups, name, value)?;
        }
        write_reg(b, call.core, &groups, "PC", plan.trampoline)?;
        phase = "execute";
        #[cfg(test)]
        b.arm_mock_payload(plan.completion);
        let deadline = Instant::now() + Duration::from_millis(call.timeout_ms);
        b.execute(&Command::Resume(p::Core { core: call.core }))?;
        loop {
            let current = state(b, call.core)?;
            if stopped(&current) {
                ensure!(
                    read_reg(b, call.core, &groups, "PC")? == plan.completion,
                    "Unexpected stop outside completion breakpoint"
                );
                break;
            }
            ensure!(current == "running", "Unexpected core state {current}");
            ensure!(Instant::now() < deadline, "Payload execution timed out");
            std::thread::sleep(Duration::from_millis(1));
        }
        phase = "check_return";
        ensure!(
            read_reg(b, call.core, &groups, "PCXI")? == 0
                && read_reg(b, call.core, &groups, "FCX")? == csa_pointer(plan.csa)
                && read_reg(b, call.core, &groups, "A10")? == plan.stack,
            "Payload did not restore its call context/stack"
        );
        ensure!(
            read_reg(b, call.core, &groups, "ICR")? & 0x80ff == saved["ICR"] & 0xff,
            "Payload changed interrupt configuration"
        );
        ensure!(
            read_mem(b, call.core, plan.csa + CSA_BYTES as u32, 64)? == CANARY,
            "Payload stack guard corrupted"
        );
        let mut results = BTreeMap::new();
        for name in &call.result_registers {
            results.insert(name.clone(), read_reg(b, call.core, &groups, name)?);
        }
        phase = "restore";
        b.execute(&Command::RemoveModel(p::RemoveBreakpoint {
            id: breakpoint.unwrap(),
        }))?;
        breakpoint = None;
        for name in register_names() {
            write_reg(b, call.core, &groups, &name, saved[&name])?;
        }
        restored = true;
        let resume = original_running && call.resume_after;
        if resume {
            phase = "resume";
            b.execute(&Command::Resume(p::Core { core: call.core }))?;
            ensure!(
                state(b, call.core)? == "running",
                "Application resume not confirmed"
            );
        }
        Ok(
            json!({"completed":true,"results":results,"original_pc":saved["PC"],"original_running":original_running,"context_restored":true,"resumed":resume,"completion_pc":plan.completion,"scratch_restored":false,"watchdogs_modified":false}),
        )
    })();
    match operation {
        Ok(result) => Ok(result),
        Err(error) => {
            // Never restore/resume after uncertain execution. Preserve snapshot in the error for manual recovery.
            let halt_result = if touched {
                Some(halt(b, call.core))
            } else {
                None
            };
            let halted = halt_result.as_ref().is_some_and(|r| r.is_ok());
            let stopped_pc = if halted && groups.contains_key("PC") {
                read_reg(b, call.core, &groups, "PC").ok()
            } else {
                None
            };
            let trap_class = stopped_pc
                .filter(|pc| *pc >= plan.trap_table && *pc < plan.trap_table + 256)
                .map(|pc| (pc - plan.trap_table) / 32);
            let cleanup = if halted {
                breakpoint.map(|id| b.execute(&Command::RemoveModel(p::RemoveBreakpoint { id })))
            } else {
                None
            };
            Err(Failure{details:json!({"phase":phase,"stopped_pc":stopped_pc,"trap_class":trap_class,"error":format!("{error:#}"),"halted":halted,"halt_error":halt_result.and_then(|r|r.err()).map(|e|format!("{e:#}")),"context_restored":restored,"resumed":false,"saved_registers":saved,"register_groups":groups,"breakpoint_id":breakpoint,"breakpoint_cleanup_error":cleanup.and_then(|r|r.err()).map(|e|format!("{e:#}")),"scratch_restored":false,"outcome":"unknown"})}.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::Mock;
    fn params() -> Call {
        serde_json::from_value(json!({"core":0,"address":"0x70100000","input":"0090","entry_offset":0,"scratch":{"address":"0x70004000","length":4096},"arguments":{"D4":123},"result_registers":["D2"],"timeout_ms":20,"resume_after":true})).unwrap()
    }
    struct TestBackend {
        inner: Mock,
        mode: &'static str,
        armed: bool,
        resumes: usize,
    }
    impl TestBackend {
        fn new(mode: &'static str, running: bool) -> Self {
            let mut b = Self {
                inner: Mock::default(),
                mode,
                armed: false,
                resumes: 0,
            };
            for (i, name) in register_names().into_iter().enumerate() {
                b.inner
                    .execute(&Command::RegisterWrite(p::RegisterWrite {
                        core: 0,
                        group: 0,
                        name,
                        value: 0x1000 + i as u32,
                    }))
                    .unwrap();
            }
            if running {
                b.inner
                    .execute(&Command::Resume(p::Core { core: 0 }))
                    .unwrap();
            }
            b
        }
    }
    impl Backend for TestBackend {
        fn arm_mock_payload(&mut self, completion: u32) {
            self.armed = true;
            if self.mode != "timeout" {
                self.inner.arm_mock_payload(if self.mode == "wrong_pc" {
                    completion + 2
                } else {
                    completion
                });
            }
        }
        fn execute(&mut self, c: &Command) -> anyhow::Result<Value> {
            if let Command::RegisterWrite(p) = c {
                if self.mode == "restore_failure" && self.armed && p.name == "PC" {
                    anyhow::bail!("Injected restoration failure");
                }
            }
            let result = self.inner.execute(c)?;
            if matches!(c, Command::Resume(_)) {
                self.resumes += 1;
                if self.armed && self.resumes == 1 {
                    if self.mode == "trap" {
                        let table = self.inner.execute(&Command::RegisterRead(p::RegisterRead {
                            core: 0,
                            group: 0,
                            name: "BTV".into(),
                        }))?["value"]
                            .as_u64()
                            .unwrap() as u32;
                        self.inner
                            .execute(&Command::RegisterWrite(p::RegisterWrite {
                                core: 0,
                                group: 0,
                                name: "PC".into(),
                                value: table + 64,
                            }))?;
                    }
                    self.inner
                        .execute(&Command::RegisterWrite(p::RegisterWrite {
                            core: 0,
                            group: 0,
                            name: "D2".into(),
                            value: 456,
                        }))?;
                    if self.mode == "guard" {
                        self.inner.execute(&Command::Write(p::Write {
                            core: 0,
                            address: Address(0x70004400),
                            data: vec![0],
                            space: None,
                            width: None,
                        }))?;
                    }
                }
            }
            Ok(result)
        }
        fn detach(&mut self) -> anyhow::Result<()> {
            self.inner.detach()
        }
    }
    fn snapshot(b: &mut dyn Backend) -> BTreeMap<String, u32> {
        let groups = register_names().into_iter().map(|n| (n, 0)).collect();
        register_names()
            .into_iter()
            .map(|n| {
                let v = read_reg(b, 0, &groups, &n).unwrap();
                (n, v)
            })
            .collect()
    }
    #[test]
    fn restores_every_saved_register_and_captures_results_before_restoration() {
        let mut b = TestBackend::new("success", true);
        let before = snapshot(&mut b);
        let result = execute(&mut b, &params()).unwrap();
        assert_eq!(result["results"]["D2"], 456);
        assert_eq!(result["context_restored"], true);
        assert_eq!(result["resumed"], true);
        assert_eq!(snapshot(&mut b), before);
        assert_eq!(b.resumes, 2);
        assert_eq!(state(&mut b, 0).unwrap(), "running");
    }
    #[test]
    fn originally_halted_and_explicit_no_resume_stay_halted() {
        for (running, resume_after) in [(false, true), (true, false)] {
            let mut b = TestBackend::new("success", running);
            let mut p = params();
            p.resume_after = resume_after;
            assert_eq!(execute(&mut b, &p).unwrap()["resumed"], false);
            assert_eq!(state(&mut b, 0).unwrap(), "halted");
            assert_eq!(b.resumes, 1);
        }
    }
    #[test]
    fn timeout_unexpected_stop_guard_and_restoration_failure_never_resume_application() {
        for mode in ["timeout", "wrong_pc", "guard", "restore_failure", "trap"] {
            let mut b = TestBackend::new(mode, true);
            let before = snapshot(&mut b);
            let e = execute(&mut b, &params()).unwrap_err();
            let details = &e.downcast_ref::<Failure>().unwrap().details;
            assert_eq!(details["halted"], true, "{mode}");
            assert_eq!(details["resumed"], false);
            if mode == "trap" {
                assert_eq!(details["trap_class"], 2);
            }
            assert_eq!(details["context_restored"], false);
            assert_eq!(details["saved_registers"], json!(before));
            assert_eq!(b.resumes, 1);
            assert_eq!(state(&mut b, 0).unwrap(), "halted");
        }
    }
    #[test]
    fn layout_encoding_and_invalid_ranges() {
        let p = params();
        let plan = p.plan().unwrap();
        assert_eq!(
            u32::from_le_bytes(plan.image[4..8].try_into().unwrap()),
            0x04c0000d
        );
        assert_eq!(
            u32::from_le_bytes(plan.image[8..12].try_into().unwrap()),
            0x00000f2d
        );
        assert_eq!(plan.completion, 0x7010000c);
        assert_eq!(plan.trap_table % 256, 0);
        for class in 0..8 {
            assert_eq!(
                &plan.image[(plan.trap_table - 0x70100000) as usize + class * 32..][..2],
                &[0x3c, 0]
            );
        }
        assert_eq!(csa_pointer(0x70004000), 0x70000 | 0x100);
        for address in [
            0x80000000,
            0xa0000000,
            0xd0000000,
            0x70104000,
            0x60100000,
            u64::MAX - 20,
        ] {
            let mut p = params();
            p.address = Address(address);
            assert!(p.plan().is_err());
        }
        let mut p = params();
        p.scratch.address = Address(0x70010000);
        assert!(p.plan().is_ok());
        let mut p = params();
        p.scratch.address = Address(0x70030000);
        assert!(p.plan().is_err());
        let mut p = params();
        p.arguments.insert("PC".into(), 0);
        assert!(p.plan().is_err());
        let mut p = params();
        p.input = "éé".into();
        assert!(p.plan().is_err());
    }
}
