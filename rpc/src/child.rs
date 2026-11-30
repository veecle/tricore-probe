//! Entry point for the persistent vendor-library subprocess. Never runs in HTTP handlers.
use crate::{
    backend::{exclusive, Backend, Hardware, Mock},
    ipc::{self, Request},
    protocol::{Attach, Command, Empty, Result, RpcError},
};
use serde_json::{json, Value};
use std::{collections::BTreeMap, net::TcpStream};

type Reply = Result<Value>;

pub fn run(address: &str) -> anyhow::Result<()> {
    let token = std::env::var("TRICORE_RPC_WORKER_TOKEN")?;
    // Ctrl+C belongs to the supervisor; do not interrupt restoration halfway through.
    ctrlc::set_handler(|| {})?;
    let mut socket = TcpStream::connect(address)?;
    ipc::write(&mut socket, &token)?;
    let mock = std::env::var_os("TRICORE_RPC_WORKER_MOCK").is_some();
    while let Ok(request) = ipc::read::<Request>(&mut socket) {
        let command = match request {
            Request::Shutdown => {
                send(&mut socket, Ok(json!({"shutdown":true})))?;
                return Ok(());
            }
            Request::Call(command) => command,
        };
        if let Err(error) = command.validate() {
            send(&mut socket, Err(error))?;
            continue;
        }
        match command {
            Command::Attach(params) => {
                if mock {
                    let valid = params.device.as_deref().map_or(true, |s| s == "mock")
                        && params.adapter.map_or(true, |i| i == 0)
                        && params.system.map_or(true, |i| i == 0)
                        && params.target.map_or(true, |i| i == 0)
                        && params.cores.as_ref().map_or(true, |c| c == &[0]);
                    if !valid {
                        send(
                            &mut socket,
                            Err(RpcError::new(
                                -32000,
                                "Mock target is adapter/system/device/core 0, named mock",
                            )),
                        )?;
                        continue;
                    }
                    let exit = attached(&mut socket, &mut Mock::default())?;
                    send(&mut socket, Ok(json!({"attached":false})))?;
                    if exit {
                        return Ok(());
                    }
                } else if hardware(&mut socket, params)? {
                    return Ok(());
                }
            }
            Command::Discover(_) => send(
                &mut socket,
                if mock {
                    Ok(
                        json!([{"adapter":0,"name":"mock","targets":[{"system":0,"device":0,"system_name":"mock","device_name":"mock","cores":[{"index":0,"name":"CPU0"}]}]}]),
                    )
                } else {
                    discover().map_err(RpcError::backend)
                },
            )?,
            Command::Status(_) | Command::Detach(_) => send(
                &mut socket,
                Ok(json!({"attached":false,"backend":if mock {"mock"} else {"mcd"}})),
            )?,
            _ => send(
                &mut socket,
                Err(RpcError::new(-32001, "No target attached")),
            )?,
        }
    }
    Ok(())
}
fn send(socket: &mut TcpStream, reply: Reply) -> std::io::Result<()> {
    ipc::write(socket, &reply)
}

fn scan() -> anyhow::Result<Vec<rust_mcd::connection::ServerInfo>> {
    anyhow::ensure!(
        cfg!(target_os = "windows"),
        "MCD hardware backend requires Windows or the Windows executable under Wine"
    );
    rust_mcd::library::try_init()?;
    let result = rust_mcd::connection::Scan::new().map(|s| s.servers().collect());
    // Enumeration produces only copied descriptors, no open system/core handles.
    unsafe {
        rust_mcd::library::exit();
    }
    result
}
fn discover() -> anyhow::Result<Value> {
    let mut adapters = Vec::new();
    for (adapter, info) in scan()?.iter().enumerate() {
        rust_mcd::library::try_init()?;
        // targets() owns server/library cleanup, including failed enumeration.
        match info.targets() {
            Ok(targets)=>adapters.push(json!({"adapter":adapter,"name":info.acc_hw(),"targets":targets.iter().map(|t|json!({"system":t.system_index,"device":t.device_index,"system_name":t.system,"device_name":t.device,"cores":t.cores.iter().enumerate().map(|(i,name)|json!({"index":i,"name":name})).collect::<Vec<_>>()})).collect::<Vec<_>>()})),
            Err(error)=>adapters.push(json!({"adapter":adapter,"name":info.acc_hw(),"targets":[],"error":format!("{error:#}")})),
        }
    }
    Ok(json!(adapters))
}
fn hardware(socket: &mut TcpStream, params: Attach) -> anyhow::Result<bool> {
    let connect = || -> anyhow::Result<_> {
        let adapters = scan()?;
        let info = if let Some(index) = params.adapter {
            *adapters
                .get(index)
                .ok_or_else(|| anyhow::anyhow!("Adapter index out of range"))?
        } else {
            let matches: Vec<_> = adapters
                .iter()
                .filter(|i| {
                    params
                        .device
                        .as_ref()
                        .map_or(true, |filter| i.acc_hw().contains(filter))
                })
                .collect();
            anyhow::ensure!(
                matches.len() == 1,
                "Found {} matching adapters; specify adapter or device filter",
                matches.len()
            );
            *matches[0]
        };
        rust_mcd::library::try_init()?;
        let system = info.connect_selected(params.system, params.target)?;
        let indices = params
            .cores
            .unwrap_or_else(|| (0..system.core_count()).collect());
        anyhow::ensure!(
            indices.iter().all(|&i| i < system.core_count()),
            "Core index out of range"
        );
        Ok((system, info.acc_hw().to_owned(), indices))
    };
    let (system, device, indices) = match connect() {
        Ok(value) => value,
        Err(error) => {
            send(socket, Err(RpcError::backend(error)))?;
            return Ok(false);
        }
    };
    let cores = match indices
        .iter()
        .map(|&i| system.get_core(i))
        .collect::<anyhow::Result<Vec<_>>>()
    {
        Ok(value) => value,
        Err(error) => {
            send(socket, Err(RpcError::backend(error)))?;
            return Ok(false);
        }
    };
    let mut backend = Hardware {
        cores: &cores,
        device,
        core_indices: indices,
        breakpoints: BTreeMap::new(),
        next_id: 1,
    };
    let result = attached(socket, &mut backend);
    drop(backend);
    let mut cleanup_errors = Vec::new();
    for core in cores {
        if let Err(error) = core.close() {
            cleanup_errors.push(format!("{error:#}"));
        }
    }
    if let Err(error) = system.close() {
        cleanup_errors.push(format!("{error:#}"));
    }
    if !cleanup_errors.is_empty() {
        let mut error=RpcError::new(-32004,"Session closed but handle cleanup failed; target state is unconfirmed. Explicitly attach to recover");
        error.data = Some(
            json!({"cleanup_errors":cleanup_errors,"session_lost":true,"restoration_confirmed":false}),
        );
        send(socket, Err(error))?;
        return Ok(true);
    }
    // Acknowledge detach only after handles have been closed.
    let shutdown = result?;
    send(socket, Ok(json!({"attached":false})))?;
    Ok(shutdown)
}

fn attached(socket: &mut TcpStream, backend: &mut dyn Backend) -> anyhow::Result<bool> {
    send(
        socket,
        backend
            .execute(&Command::Status(Empty {}))
            .map_err(RpcError::backend),
    )?;
    loop {
        let request = match ipc::read::<Request>(socket) {
            Ok(request) => request,
            Err(error) => {
                let cleanup = backend.detach();
                if let Err(cleanup) = cleanup {
                    log::error!("Cleanup after IPC disconnect failed: {cleanup:#}");
                }
                return Err(error.into());
            }
        };
        let command = match request {
            Request::Shutdown => {
                if let Err(error) = backend.detach() {
                    log::error!("Shutdown cleanup failed: {error:#}");
                    return Err(error);
                }
                return Ok(true);
            }
            Request::Call(command) => command,
        };
        if let Err(error) = command.validate() {
            send(socket, Err(error))?;
            continue;
        }
        let result = match command {
            Command::Attach(_) | Command::Discover(_) => Err(RpcError::new(
                -32001,
                "Already attached; detach before selecting or discovering targets",
            )),
            Command::Detach(_) => match backend.detach() {
                Ok(()) => return Ok(false),
                Err(error) => Err(RpcError::backend(error)),
            },
            Command::Payload(ref p) => {
                crate::payload::execute(backend, p).map_err(RpcError::backend)
            }
            Command::Exclusive(ref p) => exclusive(backend, p).map_err(RpcError::backend),
            Command::ArmBreakpoint(p) => {
                crate::backend::arm_breakpoint(backend, p).map_err(RpcError::backend)
            }
            ref command => backend.execute(command).map_err(RpcError::backend),
        };
        send(socket, result)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct RetryCleanup {
        inner: Mock,
        attempts: usize,
    }
    impl Backend for RetryCleanup {
        fn execute(&mut self, c: &Command) -> anyhow::Result<Value> {
            self.inner.execute(c)
        }
        fn detach(&mut self) -> anyhow::Result<()> {
            self.attempts += 1;
            anyhow::ensure!(self.attempts > 1, "Injected breakpoint cleanup failure");
            self.inner.detach()
        }
    }
    #[test]
    fn recoverable_cleanup_error_keeps_session_available_for_retry() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        client
            .set_read_timeout(Some(std::time::Duration::from_secs(3)))
            .unwrap();
        let (mut socket, _) = listener.accept().unwrap();
        let thread = std::thread::spawn(move || {
            let mut backend = RetryCleanup {
                inner: Mock::default(),
                attempts: 0,
            };
            assert!(!attached(&mut socket, &mut backend).unwrap());
            backend.attempts
        });
        let greeting: Reply = ipc::read(&mut client).unwrap();
        assert_eq!(greeting.unwrap()["attached"], true);
        ipc::write(&mut client, &Request::Call(Command::Detach(Empty {}))).unwrap();
        let failed: Reply = ipc::read(&mut client).unwrap();
        assert_eq!(failed.unwrap_err().code, -32000);
        ipc::write(&mut client, &Request::Call(Command::Status(Empty {}))).unwrap();
        let status: Reply = ipc::read(&mut client).unwrap();
        assert_eq!(status.unwrap()["attached"], true);
        ipc::write(&mut client, &Request::Call(Command::Detach(Empty {}))).unwrap();
        assert_eq!(thread.join().unwrap(), 2);
    }
}
