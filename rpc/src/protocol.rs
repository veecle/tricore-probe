use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const MAX_TRANSFER: usize = 64 * 1024;
pub const MAX_BATCH: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}
impl RpcError {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }
    pub fn params(message: impl Into<String>) -> Self {
        Self::new(-32602, message)
    }
    pub fn backend(error: anyhow::Error) -> Self {
        let mut result = Self::new(-32000, format!("{error:#}"));
        if let Some(failure) = error.downcast_ref::<rust_mcd::TransferFailure>() {
            result.data = Some(
                json!({"completed_bytes":failure.completed,"requested_bytes":failure.requested,"failed_address":format!("0x{:x}",failure.address),"reported_bytes":failure.reported_bytes,"partial_read_discarded":true,"writes_may_have_occurred":true}),
            );
        }
        if let Some(failure) = error.downcast_ref::<crate::backend::ExclusiveFailure>() {
            result.data = Some(failure.details.clone());
        }
        if let Some(failure) = error.downcast_ref::<crate::backend::ArmFailure>() {
            result.data = Some(failure.details.clone());
        }
        if let Some(failure) = error.downcast_ref::<crate::payload::Failure>() {
            result.code = -32007;
            result.data = Some(failure.details.clone());
        }
        result
    }
    pub fn response(&self, id: Value) -> Value {
        json!({"jsonrpc":"2.0", "id":id, "error":self})
    }
}
pub type Result<T> = std::result::Result<T, RpcError>;

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Address(pub u64);
impl<'de> Deserialize<'de> for Address {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        let address = match value {
            Value::Number(n) => n.as_u64(),
            Value::String(s) => s
                .strip_prefix("0x")
                .and_then(|s| u64::from_str_radix(s, 16).ok()),
            _ => None,
        };
        address.map(Self).ok_or_else(|| {
            serde::de::Error::custom("Expected an unsigned integer or 0x-prefixed address")
        })
    }
}

macro_rules! params {
    ($name:ident { $($field:ident : $ty:ty),* $(,)? }) => {
        #[derive(Debug, Deserialize, Serialize)]
        #[serde(deny_unknown_fields)]
        pub struct $name { $(pub $field: $ty),* }
    };
}
params!(Attach { device: Option<String>, adapter: Option<usize>, system: Option<usize>, target: Option<usize>, cores: Option<Vec<usize>> });
params!(Core { core: usize });
params!(Read {
    core: usize,
    address: Address,
    length: usize,
    space: Option<u32>,
    width: Option<u8>
});
params!(Write { core: usize, address: Address, data: Vec<u8>, space: Option<u32>, width: Option<u8> });
params!(RegisterRead {
    core: usize,
    group: usize,
    name: String
});
params!(RegisterWrite {
    core: usize,
    group: usize,
    name: String,
    value: u32
});
params!(Reset {
    core: usize,
    class: u8,
    halt: bool
});
params!(Breakpoint {
    core: usize,
    address: Address,
    kind: BreakpointKind,
    size: u64
});
params!(RemoveBreakpoint { id: u64 });
params!(Empty {});
params!(FlashStatus { id: String });
params!(Exclusive { operations: Vec<Command>, halt_cores: Option<Vec<usize>> });
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BreakpointKind {
    Instruction,
    ReadWrite,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "method", content = "params")]
pub enum Command {
    #[serde(rename = "payload.call")]
    Payload(crate::payload::Call),
    #[serde(rename = "flash.program")]
    FlashProgram(crate::flash::Program),
    #[serde(rename = "flash.status")]
    FlashStatus(FlashStatus),
    #[serde(rename = "session.discover")]
    Discover(Empty),
    #[serde(rename = "session.exclusive")]
    Exclusive(Exclusive),
    #[serde(rename = "memory.spaces")]
    Spaces(Core),
    #[serde(rename = "session.attach")]
    Attach(Attach),
    #[serde(rename = "session.detach")]
    Detach(Empty),
    #[serde(rename = "core.resume_global")]
    ResumeGlobal(Core),
    #[serde(rename = "breakpoints.list_native")]
    NativeTriggers(Core),
    #[serde(rename = "breakpoints.add_exact_ip")]
    ExactIp(Breakpoint),
    #[serde(rename = "breakpoints.remove_model")]
    RemoveModel(RemoveBreakpoint),
    #[serde(rename = "session.claim")]
    Claim(Empty),
    #[serde(rename = "session.release")]
    Release(Empty),
    #[serde(rename = "session.status")]
    Status(Empty),
    #[serde(rename = "core.state")]
    State(Core),
    #[serde(rename = "core.halt")]
    Halt(Core),
    #[serde(rename = "core.resume")]
    Resume(Core),
    #[serde(rename = "core.step")]
    Step(Core),
    #[serde(rename = "core.reset_classes")]
    ResetClasses(Core),
    #[serde(rename = "core.reset")]
    Reset(Reset),
    #[serde(rename = "memory.read")]
    Read(Read),
    #[serde(rename = "memory.write")]
    Write(Write),
    #[serde(rename = "registers.read")]
    RegisterRead(RegisterRead),
    #[serde(rename = "registers.write")]
    RegisterWrite(RegisterWrite),
    #[serde(rename = "breakpoints.add")]
    Breakpoint(Breakpoint),
    #[serde(rename = "breakpoints.arm")]
    ArmBreakpoint(Breakpoint),
    #[serde(rename = "breakpoints.remove")]
    RemoveBreakpoint(RemoveBreakpoint),
}
const METHODS: &[&str] = &[
    "payload.call",
    "flash.program",
    "flash.status",
    "session.discover",
    "session.exclusive",
    "memory.spaces",
    "session.attach",
    "session.detach",
    "core.resume_global",
    "breakpoints.list_native",
    "breakpoints.add_exact_ip",
    "breakpoints.remove_model",
    "session.claim",
    "session.release",
    "session.status",
    "core.state",
    "core.halt",
    "core.resume",
    "core.step",
    "core.reset_classes",
    "core.reset",
    "memory.read",
    "memory.write",
    "registers.read",
    "registers.write",
    "breakpoints.add",
    "breakpoints.arm",
    "breakpoints.remove",
];

impl Command {
    pub fn validate(&self) -> Result<()> {
        if let Self::Payload(p) = self {
            p.plan().map_err(|e| RpcError::params(e.to_string()))?;
        }
        if let Self::FlashProgram(p) = self {
            p.decode()?;
        }
        if let Self::Attach(p) = self {
            if let Some(cores) = &p.cores {
                validate_cores(cores)?;
            }
            if p.adapter.is_some() && p.device.is_some() {
                return Err(RpcError::params(
                    "Choose adapter index or device filter, not both",
                ));
            }
        }
        if let Self::Exclusive(p) = self {
            if p.operations.is_empty() || p.operations.len() > MAX_BATCH {
                return Err(RpcError::params(
                    "Exclusive operation requires 1..64 operations",
                ));
            }
            if let Some(cores) = &p.halt_cores {
                validate_cores(cores)?;
            }
            let mut read_bytes = 0;
            for op in &p.operations {
                if !matches!(
                    op,
                    Self::State(_)
                        | Self::Spaces(_)
                        | Self::Read(_)
                        | Self::Write(_)
                        | Self::RegisterRead(_)
                        | Self::RegisterWrite(_)
                ) {
                    return Err(RpcError::params(
                        "Exclusive operations accept only memory, register and state operations",
                    ));
                }
                op.validate()?;
                if let Self::Read(p) = op {
                    read_bytes += p.length;
                }
            }
            if read_bytes > 1024 * 1024 {
                return Err(RpcError::params("Exclusive read output exceeds 1 MiB"));
            }
        }
        let access = match self {
            Self::Read(p) => Some((p.address.0, p.length, p.width)),
            Self::Write(p) => Some((p.address.0, p.data.len(), p.width)),
            _ => None,
        };
        if let Some((address, length, Some(width))) = access {
            if !matches!(width, 1 | 2 | 4)
                || address % width as u64 != 0
                || length % width as usize != 0
            {
                return Err(RpcError::params(
                    "Access width must be 1, 2 or 4 with aligned address and length",
                ));
            }
        }
        let range = match self {
            Self::Read(p) => Some((p.address.0, p.length)),
            Self::Write(p) => Some((p.address.0, p.data.len())),
            _ => None,
        };
        if let Some((address, length)) = range {
            if length == 0
                || length > MAX_TRANSFER
                || address.checked_add((length - 1) as u64).is_none()
            {
                return Err(RpcError::params(
                    "Transfer must be 1..65536 bytes and address range must not overflow",
                ));
            }
        }
        if let Self::Reset(p) = self {
            if p.class >= 32 {
                return Err(RpcError::params("Reset class must be 0..31"));
            }
        }
        if let Self::ExactIp(p) = self {
            if !matches!(p.kind, BreakpointKind::Instruction) || p.size != 1 {
                return Err(RpcError::params(
                    "Exact instruction breakpoint requires kind=instruction and size=1",
                ));
            }
        }
        if let Self::Breakpoint(p) | Self::ArmBreakpoint(p) = self {
            if p.size == 0 || p.address.0.checked_add(p.size - 1).is_none() {
                return Err(RpcError::params("Invalid breakpoint range"));
            }
        }
        Ok(())
    }
}

pub struct Call {
    pub id: Option<Value>,
    pub command: Result<Command>,
}

pub fn parse_call(value: Value) -> std::result::Result<Call, Value> {
    let invalid = || RpcError::new(-32600, "Invalid Request").response(Value::Null);
    let object = value.as_object().ok_or_else(invalid)?;
    if object.get("jsonrpc") != Some(&json!("2.0"))
        || !object.get("method").is_some_and(Value::is_string)
    {
        return Err(invalid());
    }
    let id = object.get("id").cloned();
    if id
        .as_ref()
        .is_some_and(|id| !(id.is_string() || id.is_number() || id.is_null()))
    {
        return Err(invalid());
    }
    if object
        .get("params")
        .is_some_and(|p| !(p.is_object() || p.is_array()))
    {
        return Err(invalid());
    }
    let method = object["method"].as_str().unwrap();
    let command = if !METHODS.contains(&method) {
        Err(RpcError::new(-32601, "Method not found"))
    } else {
        serde_json::from_value::<Command>(
            json!({"method":method, "params":object.get("params").cloned().unwrap_or(json!({}))}),
        )
        .map_err(|e| RpcError::params(e.to_string()))
        .and_then(|c| {
            c.validate()?;
            Ok(c)
        })
    };
    Ok(Call { id, command })
}

fn validate_cores(cores: &[usize]) -> Result<()> {
    let unique: std::collections::BTreeSet<_> = cores.iter().collect();
    if cores.is_empty() || cores.len() > 64 || unique.len() != cores.len() {
        return Err(RpcError::params(
            "Core selection requires 1..64 unique core indices",
        ));
    }
    Ok(())
}
