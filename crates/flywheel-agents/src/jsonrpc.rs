use crate::errors::AgentError;
use crate::events::RunRecorder;
use crate::hosts::StdinWriter;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::oneshot;

pub const PROTOCOL: &str = "jsonrpc";
pub const METHOD_NOT_FOUND: i64 = -32601;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    Response {
        id: u64,
        result: Result<Value, RpcError>,
    },
    Request {
        id: Value,
        method: String,
        params: Map<String, Value>,
    },
    Notification {
        method: String,
        params: Map<String, Value>,
    },
}

pub fn parse_incoming(obj: &Map<String, Value>) -> Option<Incoming> {
    let id = obj.get("id").filter(|id| !id.is_null());
    if let Some(method) = obj.get("method").and_then(Value::as_str) {
        let method = method.to_string();
        let params = match obj.get("params") {
            Some(Value::Object(params)) => params.clone(),
            _ => Map::new(),
        };
        return Some(match id {
            Some(id) => Incoming::Request {
                id: id.clone(),
                method,
                params,
            },
            None => Incoming::Notification { method, params },
        });
    }
    let id = id?.as_u64()?;
    let result = match (obj.get("result"), obj.get("error")) {
        (_, Some(error)) if !error.is_null() => Err(RpcError {
            code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
            message: error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown error")
                .to_string(),
        }),
        (Some(result), _) => Ok(result.clone()),
        (None, _) => return None,
    };
    Some(Incoming::Response { id, result })
}

type Waiter = oneshot::Sender<Result<Value, String>>;

struct Pending {
    closed: Option<String>,
    waiters: HashMap<u64, Waiter>,
}

pub struct RpcChannel {
    writer: StdinWriter,
    recorder: Arc<RunRecorder>,
    pending: Mutex<Pending>,
    counter: AtomicU64,
    timeout: Duration,
}

impl std::fmt::Debug for RpcChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RpcChannel")
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl RpcChannel {
    pub fn new(writer: StdinWriter, recorder: Arc<RunRecorder>, timeout: Duration) -> Self {
        Self {
            writer,
            recorder,
            pending: Mutex::new(Pending {
                closed: None,
                waiters: HashMap::new(),
            }),
            counter: AtomicU64::new(0),
            timeout,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self, frame: Value, native_type: Option<&str>) -> Result<(), AgentError> {
        self.writer.write_line(frame.to_string())?;
        self.recorder
            .emit_raw(PROTOCOL, "stdin", frame, native_type);
        Ok(())
    }

    fn next_id(&self) -> u64 {
        self.counter.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn send(&self, method: &str, params: Value) -> Result<u64, AgentError> {
        let id = self.next_id();
        self.write(
            json!({"id": id, "method": method, "params": params}),
            Some(method),
        )?;
        Ok(id)
    }

    pub fn notify(&self, method: &str) -> Result<(), AgentError> {
        self.write(json!({"method": method}), Some(method))
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value, AgentError> {
        let id = self.next_id();
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.lock();
            if let Some(reason) = &pending.closed {
                return Err(AgentError::ControlRequest(format!(
                    "cannot send {method}: {reason}"
                )));
            }
            pending.waiters.insert(id, tx);
        }
        let frame = json!({"id": id, "method": method, "params": params});
        if let Err(err) = self.write(frame, Some(method)) {
            self.lock().waiters.remove(&id);
            return Err(AgentError::ControlRequest(format!(
                "could not send {method}: {err}"
            )));
        }
        match tokio::time::timeout(self.timeout, rx).await {
            Ok(Ok(Ok(value))) => Ok(value),
            Ok(Ok(Err(message))) => Err(AgentError::ControlRequest(format!(
                "{method} rejected: {message}"
            ))),
            Ok(Err(_)) => Err(AgentError::ControlRequest(format!(
                "agent exited before answering {method}"
            ))),
            Err(_) => {
                self.lock().waiters.remove(&id);
                Err(AgentError::ControlRequest(format!(
                    "control request timeout: {method} ({}s)",
                    self.timeout.as_secs_f64()
                )))
            }
        }
    }

    pub fn resolve(&self, id: u64, result: Result<Value, RpcError>) -> bool {
        let waiter = self.lock().waiters.remove(&id);
        waiter.is_some_and(|tx| tx.send(result.map_err(|e| e.message)).is_ok())
    }

    pub fn respond(&self, id: &Value, result: Result<Value, RpcError>) -> Result<(), AgentError> {
        let frame = match result {
            Ok(result) => json!({"id": id, "result": result}),
            Err(error) => {
                json!({"id": id, "error": {"code": error.code, "message": error.message}})
            }
        };
        self.write(frame, None)
    }

    pub fn close(&self, reason: &str) {
        let waiters = {
            let mut pending = self.lock();
            pending.closed.get_or_insert_with(|| reason.to_string());
            std::mem::take(&mut pending.waiters)
        };
        for tx in waiters.into_values() {
            drop(tx.send(Err(reason.to_string())));
        }
        self.writer.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(value: Value) -> Option<Incoming> {
        parse_incoming(value.as_object().unwrap())
    }

    #[test]
    fn frames_classify_by_shape() {
        assert_eq!(
            parse(json!({"id": 3, "result": {"ok": true}})),
            Some(Incoming::Response {
                id: 3,
                result: Ok(json!({"ok": true}))
            })
        );
        assert_eq!(
            parse(json!({"id": 4, "error": {"code": -32600, "message": "no"}})),
            Some(Incoming::Response {
                id: 4,
                result: Err(RpcError {
                    code: -32600,
                    message: "no".into()
                })
            })
        );
        assert!(matches!(
            parse(json!({"id": 0, "method": "ask", "params": {}})),
            Some(Incoming::Request { .. })
        ));
        assert!(matches!(
            parse(json!({"method": "note"})),
            Some(Incoming::Notification { .. })
        ));
    }

    #[test]
    fn unusable_frames_are_not_guessed_at() {
        assert_eq!(parse(json!({"id": 5})), None);
        assert_eq!(parse(json!({"id": "text", "result": {}})), None);
        assert_eq!(parse(json!({"x": 1})), None);
    }
}
