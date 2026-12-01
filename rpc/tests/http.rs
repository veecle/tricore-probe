use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
    Router,
};
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use tower::ServiceExt;
use tricore_rpc::{router, Worker, WorkerConfig};

struct Server {
    app: Router,
    worker: Worker,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl Server {
    fn new() -> Self {
        let mut config = WorkerConfig::new(true).unwrap();
        config.executable = env!("CARGO_BIN_EXE_tricore-rpc").into();
        let (worker, thread) = Worker::spawn_config(config).unwrap();
        Self {
            app: router(worker.clone()),
            worker,
            thread: Some(thread),
        }
    }
    async fn request(&self, body: impl Into<Body>) -> (StatusCode, Value) {
        self.owned_request(body, None).await
    }
    async fn owned_request(
        &self,
        body: impl Into<Body>,
        owner: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::post("/rpc")
            .header("host", "127.0.0.1:3000")
            .header("content-type", "application/json");
        if let Some(owner) = owner {
            builder = builder.header("x-rpc-owner", owner);
        }
        let request = builder.body(body.into()).unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        (
            status,
            if bytes.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&bytes).unwrap()
            },
        )
    }
    async fn call(&self, method: &str, params: Value) -> Value {
        self.request(json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}).to_string())
            .await
            .1
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.worker.stopping.store(true, Ordering::Release);
        self.thread.take().unwrap().join().unwrap();
    }
}

#[tokio::test]
async fn session_survives_independent_http_requests_and_detaches_explicitly() {
    let server = Server::new();
    assert_eq!(
        server
            .call(
                "memory.read",
                json!({"core":0,"address":"0x1000","length":4})
            )
            .await["error"]["code"],
        -32001
    );
    assert_eq!(
        server.call("session.attach", json!({})).await["result"]["attached"],
        true
    );
    assert_eq!(
        server.call("session.attach", json!({})).await["error"]["code"],
        -32001
    );
    let data: Vec<u8> = (0..8192).map(|i| (i % 251) as u8).collect();
    assert_eq!(
        server
            .call(
                "memory.write",
                json!({"core":0,"address":"0xD0000000","data":data})
            )
            .await["result"],
        json!({})
    );
    assert_eq!(
        server
            .call(
                "memory.read",
                json!({"core":0,"address":"0xD0000000","length":8192})
            )
            .await["result"]["data"],
        json!(data)
    );
    server
        .call(
            "registers.write",
            json!({"core":0,"group":0,"name":"PC","value":4096}),
        )
        .await;
    server.call("core.step", json!({"core":0})).await;
    assert_eq!(
        server
            .call("registers.read", json!({"core":0,"group":0,"name":"PC"}))
            .await["result"]["value"],
        4098
    );
    let bp = server
        .call(
            "breakpoints.add",
            json!({"core":0,"address":"0x1000","size":1,"kind":"instruction"}),
        )
        .await["result"]["id"]
        .clone();
    assert_eq!(
        server.call("breakpoints.remove", json!({"id":bp})).await["result"],
        json!({})
    );
    server.call("core.resume", json!({"core":0})).await;
    assert_eq!(
        server.call("core.state", json!({"core":0})).await["result"]["state"],
        "running"
    );
    server.call("core.halt", json!({"core":0})).await;
    assert_eq!(
        server.call("session.detach", json!({})).await["result"]["attached"],
        false
    );
    assert_eq!(
        server.call("session.status", json!({})).await["result"]["attached"],
        false
    );
    assert_eq!(
        server.call("session.attach", json!({})).await["result"]["attached"],
        true
    );
}

#[tokio::test]
async fn malformed_requests_and_notifications_follow_json_rpc_rules() {
    let server = Server::new();
    assert_eq!(server.request("{").await.1["error"]["code"], -32700);
    assert_eq!(server.request("[]").await.1["error"]["code"], -32600);
    assert_eq!(server.request("42").await.1["error"]["code"], -32600);
    assert_eq!(
        server.call("missing", json!({})).await["error"]["code"],
        -32601
    );
    assert_eq!(
        server.call("memory.read", json!({})).await["error"]["code"],
        -32602
    );
    let notification = json!({"jsonrpc":"2.0","method":"session.attach"});
    assert_eq!(
        server.request(notification.to_string()).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        server.call("session.status", json!({})).await["result"]["attached"],
        true
    );
    let batch = json!([
        {"jsonrpc":"2.0","method":"core.resume","params":{"core":0}},
        {"jsonrpc":"2.0","id":"state","method":"core.state","params":{"core":0}},
        {"jsonrpc":"2.0","id":null,"method":"session.status"},
        false
    ]);
    let response = server.request(batch.to_string()).await.1;
    assert_eq!(response.as_array().unwrap().len(), 3);
    assert_eq!(response[0]["id"], "state");
    assert_eq!(response[0]["result"]["state"], "running");
    assert_eq!(response[1]["id"], Value::Null);
    assert_eq!(response[2]["error"]["code"], -32600);
}

#[tokio::test]
async fn invalid_parameters_do_not_modify_target_or_kill_worker() {
    let server = Server::new();
    server.call("session.attach", json!({})).await;
    for params in [
        json!({"core":0,"address":"0x1000","length":65537}),
        json!({"core":0,"address":"0xffffffffffffffff","length":2}),
        json!({"core":0,"address":-1,"length":4}),
        json!({"core":0,"address":"0x1000","length":0}),
        json!({"core":0,"address":"garbage","length":4}),
    ] {
        assert_eq!(
            server.call("memory.read", params).await["error"]["code"],
            -32602
        );
    }
    assert_eq!(
        server
            .call("core.reset", json!({"core":0,"class":32,"halt":true}))
            .await["error"]["code"],
        -32602
    );
    assert_eq!(
        server.call("core.halt", json!({"core":1})).await["error"]["code"],
        -32000
    );
    assert_eq!(
        server
            .call("registers.read", json!({"core":0,"group":999,"name":"PC"}))
            .await["error"]["code"],
        -32000
    );
    assert_eq!(
        server.call("session.status", json!({})).await["result"]["attached"],
        true
    );
}

#[tokio::test]
async fn browser_origins_and_foreign_hosts_are_rejected() {
    let server = Server::new();
    for (host, origin) in [
        ("attacker.example", None),
        ("127.0.0.1:3000", Some("https://example.com")),
    ] {
        let mut request = Request::post("/rpc")
            .header("host", host)
            .header("content-type", "application/json");
        if let Some(origin) = origin {
            request = request.header("origin", origin);
        }
        let response = server
            .app
            .clone()
            .oneshot(request.body(Body::from("{}")).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
    assert_eq!(
        server.call("session.status", json!({})).await["result"]["attached"],
        false
    );
}

#[tokio::test]
async fn concurrent_clients_share_one_session() {
    let server = Server::new();
    server.call("session.attach", json!({})).await;
    let (a, b) = tokio::join!(
        server.call("memory.write", json!({"core":0,"address":100,"data":[1,2]})),
        server.call("memory.write", json!({"core":0,"address":200,"data":[3,4]}))
    );
    assert!(a.get("error").is_none());
    assert!(b.get("error").is_none());
    assert_eq!(
        server
            .call("memory.read", json!({"core":0,"address":100,"length":2}))
            .await["result"]["data"],
        json!([1, 2])
    );
    assert_eq!(
        server
            .call("memory.read", json!({"core":0,"address":200,"length":2}))
            .await["result"]["data"],
        json!([3, 4])
    );
}

#[tokio::test]
async fn discovers_and_selects_target_without_implicit_attachment() {
    let server = Server::new();
    let discovery = server.call("session.discover", json!({})).await;
    assert_eq!(discovery["result"][0]["targets"][0]["cores"][0]["index"], 0);
    assert_eq!(
        server.call("session.status", json!({})).await["result"]["attached"],
        false
    );
    assert_eq!(
        server.call("session.attach", json!({"adapter":5})).await["error"]["code"],
        -32000
    );
    assert_eq!(
        server
            .call(
                "session.attach",
                json!({"adapter":0,"system":0,"target":0,"cores":[0]})
            )
            .await["result"]["attached"],
        true
    );
    assert_eq!(
        server.call("memory.spaces", json!({"core":0})).await["result"][0]["id"],
        1
    );
    assert_eq!(
        server
            .call(
                "memory.read",
                json!({"core":0,"address":1,"length":4,"width":4})
            )
            .await["error"]["code"],
        -32602
    );
    assert_eq!(
        server
            .call(
                "memory.read",
                json!({"core":0,"address":0,"length":4,"space":99})
            )
            .await["error"]["code"],
        -32000
    );
}

#[tokio::test]
async fn exclusive_operations_preserve_execution_state_and_report_partial_failure() {
    let server = Server::new();
    server.call("session.attach", json!({})).await;
    let operations = json!([
        {"method":"memory.write","params":{"core":0,"address":4096,"data":[7]}},
        {"method":"registers.read","params":{"core":0,"group":0,"name":"missing"}}
    ]);
    for initial_running in [false, true] {
        if initial_running {
            server.call("core.resume", json!({"core":0})).await;
        }
        let response = server
            .call(
                "session.exclusive",
                json!({"halt_cores":[0],"operations":operations}),
            )
            .await;
        assert_eq!(response["error"]["data"]["completed_operations"], 1);
        assert_eq!(response["error"]["data"]["restoration_confirmed"], true);
        assert_eq!(
            server.call("core.state", json!({"core":0})).await["result"]["state"],
            if initial_running { "running" } else { "halted" }
        );
    }
    assert_eq!(
        server
            .call("memory.read", json!({"core":0,"address":4096,"length":1}))
            .await["result"]["data"],
        json!([7])
    );
    assert_eq!(
        server
            .call(
                "session.exclusive",
                json!({"operations":[{"method":"core.resume","params":{"core":0}}]})
            )
            .await["error"]["code"],
        -32602
    );
}

#[tokio::test]
async fn concurrent_client_cannot_interleave_inside_exclusive_operation() {
    let server = Server::new();
    server.call("session.attach", json!({})).await;
    let mut operations = Vec::new();
    for _ in 0..30 {
        operations
            .push(json!({"method":"memory.write","params":{"core":0,"address":0,"data":[1]}}));
        operations.push(json!({"method":"memory.read","params":{"core":0,"address":0,"length":1}}));
    }
    let (exclusive, other) = tokio::join!(
        server.call(
            "session.exclusive",
            json!({"operations":operations,"halt_cores":[0]})
        ),
        server.call("memory.write", json!({"core":0,"address":0,"data":[2]}))
    );
    assert!(other.get("error").is_none());
    let results = exclusive["result"]["results"].as_array().unwrap();
    for i in (1..60).step_by(2) {
        assert_eq!(results[i]["data"], json!([1]));
    }
}

fn kill_worker(pid: u64) {
    #[cfg(unix)]
    let status = std::process::Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status()
        .unwrap();
    #[cfg(windows)]
    let status = std::process::Command::new("taskkill")
        .args(["/F", "/PID", &pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success());
}

#[tokio::test]
async fn native_worker_exit_keeps_http_alive_and_requires_explicit_reattach() {
    let server = Server::new();
    let first = server.call("session.attach", json!({})).await;
    kill_worker(first["result"]["worker_pid"].as_u64().unwrap());
    let response = server
        .call("memory.write", json!({"core":0,"address":0,"data":[9]}))
        .await;
    assert_eq!(response["error"]["code"], -32004);
    assert_eq!(
        server.call("session.status", json!({})).await["result"]["lost"],
        true
    );
    let second = server.call("session.attach", json!({})).await;
    assert_eq!(second["result"]["lost"], false);
    assert!(
        second["result"]["generation"].as_u64().unwrap()
            > first["result"]["generation"].as_u64().unwrap()
    );
    assert_eq!(
        server
            .call("memory.read", json!({"core":0,"address":0,"length":1}))
            .await["result"]["data"],
        json!([0])
    );
}

#[cfg(unix)]
#[tokio::test]
async fn stalled_worker_is_terminated_and_inflight_write_is_not_replayed() {
    let mut config = WorkerConfig::new(true).unwrap();
    config.executable = env!("CARGO_BIN_EXE_tricore-rpc").into();
    config.timeout = std::time::Duration::from_millis(200);
    let (worker, thread) = Worker::spawn_config(config).unwrap();
    let server = Server {
        app: router(worker.clone()),
        worker,
        thread: Some(thread),
    };
    let attach = server.call("session.attach", json!({})).await;
    let pid = attach["result"]["worker_pid"].as_u64().unwrap();
    assert!(std::process::Command::new("kill")
        .args(["-STOP", &pid.to_string()])
        .status()
        .unwrap()
        .success());
    let started = std::time::Instant::now();
    let response = server
        .call("memory.write", json!({"core":0,"address":0,"data":[9]}))
        .await;
    assert_eq!(response["error"]["code"], -32004);
    assert_eq!(response["error"]["data"]["outcome"], "unknown");
    assert!(started.elapsed() < std::time::Duration::from_secs(3));
    assert_eq!(
        server.call("session.status", json!({})).await["result"]["lost"],
        true
    );
    assert_eq!(
        server.call("session.attach", json!({})).await["result"]["attached"],
        true
    );
    assert_eq!(
        server
            .call("memory.read", json!({"core":0,"address":0,"length":1}))
            .await["result"]["data"],
        json!([0])
    );
}

#[tokio::test]
async fn flash_job_detaches_excludes_target_operations_and_requires_reattach() {
    let server = Server::new();
    server
        .call("session.attach", json!({"device":"mock"}))
        .await;
    let invalid=server.call("flash.program",json!({"address":"0xA0100000","data":"xyz","das_id":0,"erase":"affected_sectors","start":false})).await;
    assert_eq!(invalid["error"]["code"], -32602);
    assert_eq!(
        server.call("session.status", json!({})).await["result"]["attached"],
        true
    );
    let p = json!({"address":"0xA0100000","input":"00000000","das_id":0,"erase":"affected_sectors","start":false});
    let job = server.call("flash.program", p.clone()).await["result"].clone();
    assert_eq!(job["state"], "running");
    assert_eq!(job["mock"], true);
    assert_eq!(job["bytes"], 4);
    for (method, params) in [
        ("flash.program", p),
        ("session.attach", json!({})),
        ("session.discover", json!({})),
        ("core.halt", json!({"core":0})),
    ] {
        assert_eq!(server.call(method, params).await["error"]["code"], -32005);
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let status = server.call("flash.status", json!({"id":job["id"]})).await;
        if status["result"]["state"] == "succeeded" {
            assert_eq!(status["result"]["outcome"], "simulated");
            break;
        }
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(
        server.call("core.halt", json!({"core":0})).await["error"]["code"],
        -32004
    );
    assert_eq!(
        server
            .call("session.attach", json!({"device":"mock"}))
            .await["result"]["attached"],
        true
    );
    assert_eq!(
        server.call("flash.status", json!({"id":"missing"})).await["error"]["code"],
        -32006
    );
}

#[tokio::test]
async fn payload_call_mock_restores_context_and_rejects_invalid_input() {
    let server = Server::new();
    server
        .call("session.attach", json!({"device":"mock"}))
        .await;
    server
        .call(
            "registers.write",
            json!({"core":0,"group":0,"name":"PC","value":4096}),
        )
        .await;
    server.call("core.resume", json!({"core":0})).await;
    let p = json!({"core":0,"address":"0x70100000","input":"0090","entry_offset":0,"scratch":{"address":"0x70004000","length":4096},"arguments":{"D4":123},"result_registers":["D2"],"timeout_ms":100,"resume_after":true});
    let result = server.call("payload.call", p.clone()).await;
    assert_eq!(result["result"]["completed"], true, "{result}");
    assert_eq!(result["result"]["mock"], true);
    assert_eq!(result["result"]["original_pc"], 4096);
    assert_eq!(result["result"]["resumed"], true);
    assert_eq!(
        server
            .call("registers.read", json!({"core":0,"group":0,"name":"PC"}))
            .await["result"]["value"],
        4096
    );
    let mut invalid = p;
    invalid["address"] = json!("0xa0000000");
    assert_eq!(
        server.call("payload.call", invalid).await["error"]["code"],
        -32602
    );
    assert_eq!(
        server.call("core.state", json!({"core":0})).await["result"]["state"],
        "running"
    );
}

#[tokio::test]
async fn arm_breakpoint_is_one_worker_operation_and_validates_range() {
    let server = Server::new();
    server
        .call("session.attach", json!({"device":"mock"}))
        .await;
    server.call("core.resume", json!({"core":0})).await;
    let invalid = server
        .call(
            "breakpoints.arm",
            json!({"core":0,"address":"0x1000","size":0,"kind":"instruction"}),
        )
        .await;
    assert_eq!(invalid["error"]["code"], -32602);
    let response = server
        .call(
            "breakpoints.arm",
            json!({"core":0,"address":"0x1000","size":1,"kind":"instruction"}),
        )
        .await;
    assert_eq!(response["result"]["resume_accepted"], true);
    let id = response["result"]["id"].as_u64().unwrap();
    assert_eq!(
        server.call("core.state", json!({"core":0})).await["result"]["state"],
        "running"
    );
    assert_eq!(
        server.call("breakpoints.remove", json!({"id":id})).await["result"],
        json!({})
    );
}

#[tokio::test]
async fn claimed_sequence_uses_generic_trigger_and_run_operations() {
    let server = Server::new();
    let owner = "0123456789abcdef0123456789abcdef";
    let call = |method, params| {
        server.owned_request(
            json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}).to_string(),
            Some(owner),
        )
    };
    assert!(call("session.claim", json!({})).await.1["error"].is_null());
    assert_eq!(
        server.call("session.release", json!({})).await["error"]["code"],
        -32002
    );
    assert_eq!(
        server.call("session.detach", json!({})).await["error"]["code"],
        -32002
    );
    assert_eq!(
        call("session.attach", json!({"device":"mock"})).await.1["result"]["attached"],
        true
    );
    let bp = call(
        "breakpoints.add_exact_ip",
        json!({"core":0,"address":4096,"kind":"instruction","size":1}),
    )
    .await
    .1;
    assert_eq!(
        call("breakpoints.list_native", json!({"core":0})).await.1["result"],
        json!([bp["result"]["native_id"]])
    );
    assert_eq!(
        call("breakpoints.remove_model", json!({"id":bp["result"]["id"]}))
            .await
            .1["result"],
        json!({})
    );
    assert_eq!(
        call("breakpoints.list_native", json!({"core":0})).await.1["result"],
        json!([])
    );
    assert_eq!(
        call("core.resume_global", json!({"core":0})).await.1["result"],
        json!({})
    );
    assert_eq!(
        call("session.release", json!({})).await.1["result"],
        json!({})
    );
    assert_eq!(
        server.call("core.state", json!({"core":0})).await["result"]["state"],
        "running"
    );
}
