mod backend;
pub mod child;
pub mod flash;
mod ipc;
pub mod payload;
pub mod protocol;
mod worker;
pub use worker::{Worker, WorkerConfig};

use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use protocol::{parse_call, RpcError, MAX_BATCH};
use serde_json::{json, Value};

pub fn router(worker: Worker) -> Router {
    Router::new()
        .route("/rpc", post(rpc))
        .layer(DefaultBodyLimit::max(17 * 1024 * 1024))
        .with_state(worker)
}

async fn rpc(State(worker): State<Worker>, headers: HeaderMap, body: Bytes) -> Response {
    // This endpoint is for local scripts. Reject browser origins, including opaque origins.
    if headers.contains_key("origin") {
        return StatusCode::FORBIDDEN.into_response();
    }
    let host = headers
        .get("host")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");
    let loopback_host = host == "localhost"
        || host.starts_with("localhost:")
        || host == "127.0.0.1"
        || host.starts_with("127.0.0.1:")
        || host == "[::1]"
        || host.starts_with("[::1]:");
    if !loopback_host {
        return StatusCode::FORBIDDEN.into_response();
    }
    let content_type = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim();
    if content_type != "application/json" {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    let value: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => {
            return Json(RpcError::new(-32700, "Parse error").response(Value::Null)).into_response()
        }
    };
    let owner = headers.get("x-rpc-owner").and_then(|v| v.to_str().ok());
    match value {
        Value::Array(values) => {
            if values.is_empty() || values.len() > MAX_BATCH {
                return Json(
                    RpcError::new(-32600, "Batch must contain 1..64 calls").response(Value::Null),
                )
                .into_response();
            }
            let mut responses = Vec::new();
            for value in values {
                if let Some(response) = execute(&worker, value, owner).await {
                    responses.push(response);
                }
            }
            if responses.is_empty() {
                StatusCode::NO_CONTENT.into_response()
            } else {
                Json(responses).into_response()
            }
        }
        value => match execute(&worker, value, owner).await {
            Some(response) => Json(response).into_response(),
            None => StatusCode::NO_CONTENT.into_response(),
        },
    }
}
async fn execute(worker: &Worker, value: Value, owner: Option<&str>) -> Option<Value> {
    let call = match parse_call(value) {
        Ok(call) => call,
        Err(response) => return Some(response),
    };
    let result = match call.command {
        Ok(command) => worker.call_owned(command, owner).await,
        Err(error) => Err(error),
    };
    call.id.map(|id| match result {
        Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
        Err(error) => error.response(id),
    })
}

#[cfg(test)]
mod http_tests;
