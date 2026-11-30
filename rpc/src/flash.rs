//! External flasher jobs. All state is owned by the serialized supervisor.
use crate::protocol::{Address, Result, RpcError};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use tempfile::TempDir;

const MAX_BYTES: usize = 8 * 1024 * 1024;
const LOG_LIMIT: u64 = 4 * 1024 * 1024;
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Program {
    pub address: Address,
    #[serde(alias = "input")]
    pub data: String,
    pub das_id: u32,
    pub erase: Erase,
    pub start: bool,
    pub timeout_ms: Option<u64>,
}
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Erase {
    AffectedSectors,
    Off,
}
impl Program {
    pub(crate) fn decode(&self) -> Result<Vec<u8>> {
        if self.data.is_empty()
            || self.data.len() > MAX_BYTES * 2
            || self.data.len() % 2 != 0
            || !self.data.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(RpcError::params(
                "data/input must contain 1..8388608 bytes as contiguous hex pairs, without 0x",
            ));
        }
        let length = self.data.len() / 2;
        if self
            .address
            .0
            .checked_add(length as u64 - 1)
            .map_or(true, |end| end > u32::MAX as u64)
        {
            return Err(RpcError::params(
                "Flash image must fit in the 32-bit address space",
            ));
        }
        if !(1..=600_000).contains(&self.timeout_ms.unwrap_or(120_000)) {
            return Err(RpcError::params("timeout_ms must be 1..600000"));
        }
        Ok(self
            .data
            .as_bytes()
            .chunks_exact(2)
            .map(|p| {
                let digit = |b: u8| {
                    if b <= b'9' {
                        b - b'0'
                    } else {
                        b.to_ascii_lowercase() - b'a' + 10
                    }
                };
                (digit(p[0]) << 4) | digit(p[1])
            })
            .collect())
    }
}
fn record(address: u16, kind: u8, data: &[u8], output: &mut String) {
    use std::fmt::Write;
    let mut sum = (data.len() as u8)
        .wrapping_add((address >> 8) as u8)
        .wrapping_add(address as u8)
        .wrapping_add(kind);
    write!(output, ":{:02X}{address:04X}{kind:02X}", data.len()).unwrap();
    for byte in data {
        sum = sum.wrapping_add(*byte);
        write!(output, "{byte:02X}").unwrap();
    }
    writeln!(output, "{:02X}", sum.wrapping_neg()).unwrap();
}
fn intel_hex(address: u32, data: &[u8]) -> String {
    let mut output = String::new();
    let mut offset = 0;
    let mut previous_upper = None;
    while offset < data.len() {
        let current = address as u64 + offset as u64;
        let upper = (current >> 16) as u16;
        if previous_upper != Some(upper) {
            record(0, 4, &upper.to_be_bytes(), &mut output);
            previous_upper = Some(upper);
        }
        let low = current as u16;
        let length = (data.len() - offset).min(16).min(65536 - low as usize);
        record(low, 0, &data[offset..offset + length], &mut output);
        offset += length;
    }
    record(0, 1, &[], &mut output);
    output
}
fn error(e: impl std::fmt::Display) -> RpcError {
    RpcError::new(-32006, format!("Flasher: {e}"))
}

pub(crate) struct Prepared {
    directory: TempDir,
    executable: PathBuf,
    params: Program,
    mock: bool,
    length: usize,
}
impl Prepared {
    pub fn new(params: Program, mock: bool) -> Result<Self> {
        let data = params.decode()?;
        let executable = std::env::var_os("AURIX_FLASHER_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(r"C:\Infineon\AURIXFlasherSoftwareTool\AURIXFlasher.exe")
            });
        if !mock && !executable.is_file() {
            return Err(error(
                "Set AURIX_FLASHER_PATH to the installed AURIXFlasher.exe",
            ));
        }
        let directory = tempfile::tempdir().map_err(error)?;
        fs::write(
            directory.path().join("input.hex"),
            intel_hex(params.address.0 as u32, &data),
        )
        .map_err(error)?;
        Ok(Self {
            directory,
            executable,
            params,
            mock,
            length: data.len(),
        })
    }
    fn command(&self) -> Command {
        let mut c = Command::new(&self.executable);
        c.arg("-hex")
            .arg(self.directory.path().join("input.hex"))
            .arg("-id")
            .arg(self.params.das_id.to_string())
            .args([
                "-ver",
                "on",
                "-start",
                if self.params.start { "on" } else { "off" },
            ])
            .arg("-log")
            .arg(self.directory.path().join("flasher.xml"));
        // Documented default erases the areas selected by the image; never use -erase all.
        if matches!(self.params.erase, Erase::Off) {
            c.args(["-erase", "off"]);
        }
        c
    }
}
struct Active {
    child: Option<Child>,
    prepared: Prepared,
    began: Instant,
    result: Value,
}
impl Drop for Active {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
#[derive(Default)]
pub(crate) struct Manager {
    active: Option<Active>,
    completed: VecDeque<Value>,
}
impl Manager {
    pub fn busy(&self) -> bool {
        self.active.is_some()
    }
    pub fn start(&mut self, prepared: Prepared) -> Result<Value> {
        if self.busy() {
            return Err(error("Another job is running"));
        }
        let mut random = [0u8; 16];
        getrandom::getrandom(&mut random).map_err(error)?;
        let id: String = random.iter().map(|b| format!("{b:02x}")).collect();
        let child = if prepared.mock {
            None
        } else {
            let out = File::create(prepared.directory.path().join("stdout.log")).map_err(error)?;
            let err = File::create(prepared.directory.path().join("stderr.log")).map_err(error)?;
            Some(
                prepared
                    .command()
                    .stdin(Stdio::null())
                    .stdout(out)
                    .stderr(err)
                    .spawn()
                    .map_err(error)?,
            )
        };
        let result = json!({"id":id,"state":"running","mock":prepared.mock,"address":format!("0x{:08x}",prepared.params.address.0),"bytes":prepared.length,"das_id":prepared.params.das_id,"erase":prepared.params.erase,"start":prepared.params.start,"verification_requested":true,"outcome":"unknown","reattach_required":true});
        self.active = Some(Active {
            child,
            prepared,
            began: Instant::now(),
            result: result.clone(),
        });
        Ok(result)
    }
    pub fn poll(&mut self) {
        let Some(active) = self.active.as_mut() else {
            return;
        };
        let elapsed = active.began.elapsed();
        let excessive = ["stdout.log", "stderr.log", "flasher.xml"].iter().any(|n| {
            fs::metadata(active.prepared.directory.path().join(n))
                .is_ok_and(|m| m.len() > LOG_LIMIT)
        });
        let expired =
            elapsed >= Duration::from_millis(active.prepared.params.timeout_ms.unwrap_or(120_000));
        let finish = if excessive || expired {
            Some((
                "failed",
                "unknown",
                None,
                if excessive {
                    "Log limit exceeded; programming may be incomplete".to_owned()
                } else {
                    "Flasher timed out; programming may be incomplete".to_owned()
                },
            ))
        } else if let Some(child) = active.child.as_mut() {
            match child.try_wait() {
                Ok(Some(status)) => Some((
                    if status.success() {
                        "succeeded"
                    } else {
                        "failed"
                    },
                    if status.success() {
                        "flasher_reported_success"
                    } else {
                        "unknown"
                    },
                    status.code(),
                    String::new(),
                )),
                Ok(None) => None,
                Err(e) => Some(("failed", "unknown", None, e.to_string())),
            }
        } else if elapsed >= Duration::from_millis(1000) {
            Some(("succeeded", "simulated", Some(0), String::new()))
        } else {
            None
        };
        if let Some((state, outcome, code, message)) = finish {
            // Retain exclusive ownership until the direct child has actually exited.
            if let Some(child) = active.child.as_mut() {
                if child.try_wait().ok().flatten().is_none() {
                    let _ = child.kill();
                    if child.try_wait().ok().flatten().is_none() {
                        return;
                    }
                }
            }
            let mut active = self.active.take().unwrap();
            active.result["state"] = json!(state);
            active.result["outcome"] = json!(outcome);
            active.result["exit_code"] = json!(code);
            active.result["message"] = json!(message);
            active.result["elapsed_ms"] = json!(elapsed.as_millis() as u64);
            add_logs(&mut active);
            self.completed.push_back(active.result.clone());
            if self.completed.len() > 32 {
                self.completed.pop_front();
            }
        }
    }
    pub fn status(&mut self, id: &str) -> Result<Value> {
        self.poll();
        if let Some(active) = self.active.as_mut() {
            if active.result["id"] == id {
                add_logs(active);
                return Ok(active.result.clone());
            }
        }
        self.completed
            .iter()
            .find(|r| r["id"] == id)
            .cloned()
            .ok_or_else(|| error("Unknown or expired job ID"))
    }
}
fn add_logs(active: &mut Active) {
    for (key, filename) in [
        ("stdout", "stdout.log"),
        ("stderr", "stderr.log"),
        ("log", "flasher.xml"),
    ] {
        let value = (|| -> std::io::Result<String> {
            let mut file = File::open(active.prepared.directory.path().join(filename))?;
            let size = file.metadata()?.len();
            file.seek(SeekFrom::Start(size.saturating_sub(16384)))?;
            let mut bytes = Vec::new();
            file.take(16384).read_to_end(&mut bytes)?;
            Ok(String::from_utf8_lossy(&bytes).into_owned())
        })()
        .unwrap_or_default();
        active.result[key] = json!(value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn params() -> Program {
        Program {
            address: Address(0xa0100000),
            data: "00000000".into(),
            das_id: 2,
            erase: Erase::AffectedSectors,
            start: false,
            timeout_ms: None,
        }
    }
    #[test]
    fn hex_records_preserve_addresses_bytes_and_checksums_across_boundary() {
        let bytes: Vec<u8> = (0..80).collect();
        let hex = intel_hex(0xa000fff7, &bytes);
        let mut upper = 0u32;
        let mut recovered = Vec::new();
        let mut eof = false;
        for line in hex.lines() {
            let raw: Vec<u8> = (1..line.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&line[i..i + 2], 16).unwrap())
                .collect();
            assert_eq!(raw.iter().fold(0u8, |s, b| s.wrapping_add(*b)), 0);
            assert_eq!(raw.len(), raw[0] as usize + 5);
            match raw[3] {
                4 => upper = u16::from_be_bytes([raw[4], raw[5]]) as u32 * 65536,
                0 => {
                    let low = u16::from_be_bytes([raw[1], raw[2]]) as u32;
                    assert_eq!(upper + low, 0xa000fff7 + recovered.len() as u32);
                    assert!(low + raw[0] as u32 <= 65536);
                    recovered.extend_from_slice(&raw[4..raw.len() - 1]);
                }
                1 => eof = true,
                _ => panic!("Unexpected record"),
            }
        }
        assert!(eof);
        assert_eq!(recovered, bytes);
        assert_eq!(
            intel_hex(u32::MAX, &[0xff]),
            ":02000004FFFFFC\n:01FFFF00FF02\n:00000001FF\n"
        );
    }
    #[test]
    fn validation_and_command_options_are_explicit() {
        for data in ["", "0", "0x00", "gg", "00 00", "é"] {
            let mut p = params();
            p.data = data.into();
            assert!(p.decode().is_err());
        }
        let mut p = params();
        p.address = Address(u32::MAX as u64);
        assert!(p.decode().is_err());
        p.address = Address(0);
        p.timeout_ms = Some(0);
        assert!(p.decode().is_err());
        let prepared = Prepared::new(params(), true).unwrap();
        let args: Vec<_> = prepared
            .command()
            .get_args()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert!(args.windows(2).any(|a| a == ["-id", "2"]));
        assert!(args.windows(2).any(|a| a == ["-ver", "on"]));
        assert!(args.windows(2).any(|a| a == ["-start", "off"]));
        assert!(!args.iter().any(|a| a == "-erase" || a == "all"));
        let mut p = params();
        p.erase = Erase::Off;
        p.start = true;
        let prepared = Prepared::new(p, true).unwrap();
        let args: Vec<_> = prepared
            .command()
            .get_args()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert!(args.windows(2).any(|a| a == ["-erase", "off"]));
        assert!(args.windows(2).any(|a| a == ["-start", "on"]));
    }
    #[cfg(unix)]
    fn fake(script: &str, timeout: u64) -> Prepared {
        use std::os::unix::fs::PermissionsExt;
        let mut p = params();
        p.timeout_ms = Some(timeout);
        let mut prepared = Prepared::new(p, true).unwrap();
        let executable = prepared.directory.path().join("fake flasher");
        fs::write(&executable, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        prepared.executable = executable;
        prepared.mock = false;
        prepared
    }
    #[cfg(unix)]
    fn finish(manager: &mut Manager, id: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let status = manager.status(id).unwrap();
            if status["state"] != "running" {
                return status;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    #[cfg(unix)]
    #[test]
    fn subprocess_reports_output_exit_failure_and_timeout_without_replay() {
        let mut manager = Manager::default();
        let job = manager
            .start(fake("cat \"$2\"; echo diagnostic >&2; exit 0", 2000))
            .unwrap();
        let done = finish(&mut manager, job["id"].as_str().unwrap());
        assert_eq!(done["state"], "succeeded");
        assert_eq!(done["outcome"], "flasher_reported_success");
        assert!(done["stdout"].as_str().unwrap().contains(":02000004A0104A"));
        assert!(done["stderr"].as_str().unwrap().contains("diagnostic"));
        let job = manager
            .start(fake("echo failure >&2; exit 7", 2000))
            .unwrap();
        let done = finish(&mut manager, job["id"].as_str().unwrap());
        assert_eq!(done["state"], "failed");
        assert_eq!(done["exit_code"], 7);
        let job = manager.start(fake("exec sleep 10", 40)).unwrap();
        assert!(manager
            .start(Prepared::new(params(), true).unwrap())
            .is_err());
        let done = finish(&mut manager, job["id"].as_str().unwrap());
        assert_eq!(done["state"], "failed");
        assert_eq!(done["outcome"], "unknown");
        assert!(done["message"].as_str().unwrap().contains("timed out"));
        assert!(!manager.busy());
    }
    #[cfg(unix)]
    #[test]
    fn excessive_output_is_bounded_and_spawn_failure_leaves_no_job() {
        let mut manager = Manager::default();
        let job = manager
            .start(fake(
                "dd if=/dev/zero bs=1048576 count=5 2>/dev/null; exec sleep 10",
                2000,
            ))
            .unwrap();
        let done = finish(&mut manager, job["id"].as_str().unwrap());
        assert_eq!(done["state"], "failed");
        assert!(done["message"].as_str().unwrap().contains("Log limit"));
        assert_eq!(done["stdout"].as_str().unwrap().len(), 16384);
        let mut prepared = Prepared::new(params(), true).unwrap();
        prepared.mock = false;
        prepared.executable = prepared.directory.path().join("does-not-exist");
        assert!(manager.start(prepared).is_err());
        assert!(!manager.busy());
    }
}
