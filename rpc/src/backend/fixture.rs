use super::*;

/// A deliberately small, deterministic target simulator for offline tests.
#[derive(Default)]
pub struct Mock {
    memory: BTreeMap<u64, u8>,
    registers: BTreeMap<String, u32>,
    breakpoints: BTreeMap<u64, u64>,
    next_id: u64,
    pub(super) running: bool,
    payload_completion: Option<u32>,
}
impl Mock {
    pub(super) fn running() -> Self {
        Self {
            running: true,
            ..Self::default()
        }
    }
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
