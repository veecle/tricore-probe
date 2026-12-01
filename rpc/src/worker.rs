use crate::{
    ipc::{self, Request},
    protocol::{Command, Result, RpcError},
};
use serde_json::{json, Value};
use std::{
    io::{self, Read, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    process::{Child, Command as ProcessCommand, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};
use tokio::sync::oneshot;

pub struct Job {
    owner: Option<String>,
    pub command: Command,
    pub reply: oneshot::Sender<Result<Value>>,
}
#[derive(Clone)]
pub struct Worker {
    pub(crate) sender: SyncSender<Job>,
    pub stopping: Arc<AtomicBool>,
}
#[derive(Clone)]
pub struct WorkerConfig {
    pub executable: PathBuf,
    pub mock: bool,
    pub dll: Option<PathBuf>,
    pub timeout: Duration,
}
impl WorkerConfig {
    pub fn new(mock: bool) -> io::Result<Self> {
        Ok(Self {
            executable: std::env::current_exe()?,
            mock,
            dll: None,
            timeout: Duration::from_secs(30),
        })
    }
}
impl Worker {
    pub fn spawn(mock: bool) -> io::Result<(Self, thread::JoinHandle<()>)> {
        Self::spawn_config(WorkerConfig::new(mock)?)
    }
    pub fn spawn_config(config: WorkerConfig) -> io::Result<(Self, thread::JoinHandle<()>)> {
        if config.timeout.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Worker timeout must be positive",
            ));
        }
        let (sender, receiver) = mpsc::sync_channel::<Job>(64);
        let stopping = Arc::new(AtomicBool::new(false));
        let stop = stopping.clone();
        let handle = thread::Builder::new()
            .name("mcd-supervisor".into())
            .spawn(move || {
                let mut supervisor = Supervisor {
                    process: None,
                    lost: false,
                    generation: 0,
                    config,
                    flash: crate::flash::Manager::default(),
                };
                let mut owner = None;
                while !stop.load(Ordering::Acquire) {
                    supervisor.flash.poll();
                    match receiver.recv_timeout(Duration::from_millis(50)) {
                        Ok(job) => {
                            let result = match authorize(&mut owner, job.owner, &job.command) {
                                Ok(true) => supervisor.call(job.command, &stop),
                                Ok(false) => Ok(json!({})),
                                Err(error) => Err(error),
                            };
                            let _ = job.reply.send(result);
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => (),
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
                if let Some(mut process) = supervisor.process.take() {
                    process.shutdown();
                }
            })?;
        Ok((Self { sender, stopping }, handle))
    }
    pub async fn call(&self, command: Command) -> Result<Value> {
        self.call_owned(command, None).await
    }
    pub(crate) async fn call_owned(&self, command: Command, owner: Option<&str>) -> Result<Value> {
        command.validate()?;
        if self.stopping.load(Ordering::Acquire) {
            return Err(RpcError::new(
                -32003,
                "Server is shutting down; request was not executed",
            ));
        }
        let (reply, receive) = oneshot::channel();
        self.sender
            .try_send(Job {
                command,
                reply,
                owner: owner.map(str::to_owned),
            })
            .map_err(|error| match error {
                mpsc::TrySendError::Full(_) => {
                    RpcError::new(-32002, "Worker queue is full; request was not executed")
                }
                mpsc::TrySendError::Disconnected(_) => {
                    RpcError::new(-32003, "Supervisor unavailable; restart server")
                }
            })?;
        receive.await.map_err(|_| {
            RpcError::new(
                -32003,
                "Supervisor terminated; operation outcome is unknown",
            )
        })?
    }
}
/// Runs on the same FIFO as target operations, including attach and detach.
fn authorize(
    owner: &mut Option<String>,
    caller: Option<String>,
    command: &Command,
) -> Result<bool> {
    if owner.is_some() && *owner != caller {
        return Err(RpcError::new(-32002, "Worker claimed by another caller"));
    }
    match command {
        Command::Claim(_) => {
            let token = caller
                .filter(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                .ok_or_else(|| {
                    RpcError::params("Claim requires a 32-hex-digit X-RPC-Owner header")
                })?;
            *owner = Some(token);
            Ok(false)
        }
        Command::Release(_) => {
            if owner.take().is_none() {
                return Err(RpcError::params("Worker has no active claim"));
            }
            Ok(false)
        }
        _ => Ok(true),
    }
}

struct Supervisor {
    process: Option<Process>,
    lost: bool,
    generation: u64,
    config: WorkerConfig,
    flash: crate::flash::Manager,
}
impl Supervisor {
    fn call(&mut self, command: Command, stop: &AtomicBool) -> Result<Value> {
        self.flash.poll();
        if let Command::FlashStatus(p) = &command {
            return self.flash.status(&p.id);
        }
        if self.flash.busy() {
            if matches!(command, Command::Status(_)) {
                return Ok(
                    json!({"attached":false,"programming":true,"lost":self.lost,"generation":self.generation}),
                );
            }
            return Err(RpcError::new(
                -32005,
                "Flash job running; target operation was not executed",
            ));
        }
        if let Command::FlashProgram(p) = command {
            let prepared = crate::flash::Prepared::new(p, self.config.mock)?;
            if self.process.is_some() {
                // Do not launch the flasher unless native handle cleanup was acknowledged.
                self.call(Command::Detach(crate::protocol::Empty {}), stop)?;
                if let Some(mut process) = self.process.take() {
                    process.shutdown();
                }
            }
            self.lost = true;
            if stop.load(Ordering::Acquire) {
                return Err(RpcError::new(
                    -32003,
                    "Server stopping; flasher was not launched",
                ));
            }
            return self.flash.start(prepared);
        }

        if self
            .process
            .as_mut()
            .is_some_and(|p| p.child.try_wait().map_or(true, |s| s.is_some()))
        {
            self.process.take();
            self.lost = true;
        }
        if self.process.is_none() {
            match command {
                Command::Status(_) | Command::Detach(_) => {
                    return Ok(
                        json!({"attached":false,"lost":self.lost,"generation":self.generation,"backend":if self.config.mock {"mock"} else {"mcd"}}),
                    )
                }
                Command::Attach(_) | Command::Discover(_) => {
                    let process = Process::spawn(&self.config, stop).map_err(|e| {
                        RpcError::new(
                            -32003,
                            format!("Cannot start MCD worker; request was not executed: {e}"),
                        )
                    })?;
                    self.process = Some(process);
                    self.generation += 1;
                }
                _ => {
                    return Err(RpcError::new(
                        if self.lost { -32004 } else { -32001 },
                        if self.lost {
                            "Session lost; request was not executed. Explicitly attach to recover"
                        } else {
                            "No target attached"
                        },
                    ))
                }
            }
        }
        if let Command::Payload(p) = &command {
            if self.config.timeout < Duration::from_millis(p.timeout_ms + 10_000) {
                return Err(RpcError::params("worker-timeout-ms must allow payload timeout_ms plus 10000 ms for setup/restoration"));
            }
        }
        // Discovery after loss is allowed, but cannot implicitly recover the old session.
        if self.lost
            && !matches!(
                command,
                Command::Attach(_) | Command::Discover(_) | Command::Status(_) | Command::Detach(_)
            )
        {
            return Err(RpcError::new(
                -32004,
                "Session lost; request was not executed. Explicitly attach to recover",
            ));
        }
        let attach = matches!(command, Command::Attach(_));
        let status = matches!(command, Command::Status(_) | Command::Attach(_));
        let process = self.process.as_mut().unwrap();
        match process.transact(&Request::Call(command), self.config.timeout, stop) {
            Ok(Ok(mut result)) => {
                if attach {
                    self.lost = false;
                }
                if status {
                    result["worker_pid"] = json!(process.child.id());
                    result["generation"] = json!(self.generation);
                    result["lost"] = json!(self.lost);
                }
                Ok(result)
            }
            Ok(Err(error)) => {
                if error.code == -32004 {
                    self.process.take();
                    self.lost = true;
                }
                Err(error)
            }
            Err(error) => {
                // Never retry an in-flight command, including reads with potential side effects.
                self.process.take();
                self.lost = true;
                let mut error=RpcError::new(-32004,format!("MCD worker failed: {error}. Session lost; operation outcome and target state are unknown. Explicitly attach to recover"));
                error.data = Some(
                    json!({"outcome":"unknown","session_lost":true,"generation":self.generation,"restoration_confirmed":false}),
                );
                Err(error)
            }
        }
    }
}
struct Process {
    child: Child,
    socket: TcpStream,
}
impl Process {
    fn spawn(config: &WorkerConfig, stop: &AtomicBool) -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let mut random = [0; 32];
        getrandom::getrandom(&mut random).map_err(|e| io::Error::other(e.to_string()))?;
        let token: String = random.iter().map(|b| format!("{b:02x}")).collect();
        let mut command = ProcessCommand::new(&config.executable);
        command
            .arg("--worker-address")
            .arg(listener.local_addr()?.to_string())
            .env("TRICORE_RPC_WORKER_TOKEN", &token)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        // Do not inherit a stale backend setting from the shell.
        command.env_remove("TRICORE_RPC_WORKER_MOCK");
        if config.mock {
            command.env("TRICORE_RPC_WORKER_MOCK", "1");
        }
        if let Some(path) = &config.dll {
            command.env("TRICORE_MCD_DLL", path);
        }
        let mut child = command.spawn()?;
        let deadline = Instant::now() + Duration::from_secs(5);
        let connect = (|| -> io::Result<TcpStream> {
            loop {
                check_deadline(deadline, stop)?;
                if child.try_wait()?.is_some() {
                    return Err(io::Error::other("Worker exited during startup"));
                }
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        socket.set_read_timeout(Some(Duration::from_millis(50)))?;
                        socket.set_write_timeout(Some(Duration::from_millis(50)))?;
                        socket.set_nodelay(true)?;
                        let handshake: String = read_deadline(&mut socket, deadline, stop)?;
                        if handshake != token {
                            return Err(io::Error::new(
                                io::ErrorKind::PermissionDenied,
                                "Worker authentication failed",
                            ));
                        }
                        return Ok(socket);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5))
                    }
                    Err(e) => return Err(e),
                }
            }
        })();
        match connect {
            Ok(socket) => Ok(Self { child, socket }),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(e)
            }
        }
    }
    fn transact(
        &mut self,
        request: &Request,
        timeout: Duration,
        stop: &AtomicBool,
    ) -> io::Result<Result<Value>> {
        let deadline = Instant::now() + timeout;
        let bytes = ipc::encode(request)?;
        write_deadline(&mut self.socket, &bytes, deadline, stop)?;
        read_deadline(&mut self.socket, deadline, stop)
    }
    fn shutdown(&mut self) {
        // Give normal cleanup a bounded window, then terminate a stuck vendor process.
        match self.transact(
            &Request::Shutdown,
            Duration::from_secs(2),
            &AtomicBool::new(false),
        ) {
            Ok(Ok(_)) => (),
            other => {
                log::error!("Worker cleanup unconfirmed; target state may need recovery: {other:?}")
            }
        }
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
fn check_deadline(deadline: Instant, stop: &AtomicBool) -> io::Result<()> {
    if stop.load(Ordering::Acquire) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Server stopping",
        ));
    }
    if Instant::now() >= deadline {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "Worker deadline exceeded",
        ));
    }
    Ok(())
}
fn retryable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
    )
}
fn read_exact_deadline(
    stream: &mut TcpStream,
    mut bytes: &mut [u8],
    deadline: Instant,
    stop: &AtomicBool,
) -> io::Result<()> {
    while !bytes.is_empty() {
        check_deadline(deadline, stop)?;
        match stream.read(bytes) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "Worker connection closed",
                ))
            }
            Ok(n) => bytes = &mut bytes[n..],
            Err(e) if retryable(&e) => (),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
fn write_deadline(
    stream: &mut TcpStream,
    mut bytes: &[u8],
    deadline: Instant,
    stop: &AtomicBool,
) -> io::Result<()> {
    while !bytes.is_empty() {
        check_deadline(deadline, stop)?;
        match stream.write(bytes) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "Worker connection closed",
                ))
            }
            Ok(n) => bytes = &bytes[n..],
            Err(e) if retryable(&e) => (),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
fn read_deadline<T: serde::de::DeserializeOwned>(
    stream: &mut TcpStream,
    deadline: Instant,
    stop: &AtomicBool,
) -> io::Result<T> {
    let mut header = [0; 4];
    read_exact_deadline(stream, &mut header, deadline, stop)?;
    let size = u32::from_le_bytes(header) as usize;
    if size > ipc::MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "IPC frame too large",
        ));
    }
    let mut body = vec![0; size];
    read_exact_deadline(stream, &mut body, deadline, stop)?;
    Ok(serde_json::from_slice(&body)?)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Empty;

    #[tokio::test]
    async fn full_queue_and_shutdown_reject_without_execution() {
        let (sender, _receiver) = mpsc::sync_channel(1);
        let worker = Worker {
            sender,
            stopping: Arc::new(AtomicBool::new(false)),
        };
        let (reply, _) = oneshot::channel();
        worker
            .sender
            .try_send(Job {
                owner: None,
                command: Command::Status(Empty {}),
                reply,
            })
            .unwrap();
        assert_eq!(
            worker
                .call(Command::Status(Empty {}))
                .await
                .unwrap_err()
                .code,
            -32002
        );
        worker.stopping.store(true, Ordering::Release);
        assert_eq!(
            worker
                .call(Command::Status(Empty {}))
                .await
                .unwrap_err()
                .code,
            -32003
        );
    }

    #[tokio::test]
    async fn disconnected_worker_returns_error() {
        let (sender, receiver) = mpsc::sync_channel(1);
        drop(receiver);
        let worker = Worker {
            sender,
            stopping: Arc::new(AtomicBool::new(false)),
        };
        assert_eq!(
            worker
                .call(Command::Status(Empty {}))
                .await
                .unwrap_err()
                .code,
            -32003
        );
    }
}
