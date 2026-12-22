use crate::errors::AgentError;
use crate::events::RunRecorder;
use crate::hosts::{DEFAULT_KILL_GRACE, RunningProcess, StdinWriter};
use crate::models::AgentExit;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::Instant;

pub const PROTOCOL: &str = "jsonrpc";
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcError {
    pub fn method_not_found(message: String) -> Self {
        Self {
            code: METHOD_NOT_FOUND,
            message,
            data: None,
        }
    }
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
            data: error.get("data").filter(|data| !data.is_null()).cloned(),
        }),
        (Some(result), _) => Ok(result.clone()),
        (None, _) => return None,
    };
    Some(Incoming::Response { id, result })
}

pub fn frame_id(obj: &Map<String, Value>) -> Option<u64> {
    obj.get("id").and_then(Value::as_u64)
}

pub fn no_result(agent: &str, step: &str) -> AgentError {
    AgentError::AgentProtocol(format!("{agent} answered {step} without a result"))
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
    versioned: bool,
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
            versioned: false,
        }
    }

    pub fn with_version_field(mut self) -> Self {
        self.versioned = true;
        self
    }

    fn lock(&self) -> MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn write(
        &self,
        mut frame: Value,
        recorded: Option<Value>,
        native_type: Option<&str>,
    ) -> Result<(), AgentError> {
        if self.versioned {
            frame["jsonrpc"] = json!("2.0");
        }
        self.writer.write_line(frame.to_string())?;
        if let Some(params) = recorded {
            frame["params"] = params;
        }
        self.recorder
            .emit_raw(PROTOCOL, "stdin", frame, native_type);
        Ok(())
    }

    fn next_id(&self) -> u64 {
        self.counter.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn send(&self, method: &str, params: Value) -> Result<u64, AgentError> {
        self.send_recorded(method, params, None)
    }

    pub fn send_recorded(
        &self,
        method: &str,
        params: Value,
        recorded: Option<Value>,
    ) -> Result<u64, AgentError> {
        let id = self.next_id();
        self.write(
            json!({"id": id, "method": method, "params": params}),
            recorded,
            Some(method),
        )?;
        Ok(id)
    }

    pub fn notify(&self, method: &str, params: Option<Value>) -> Result<(), AgentError> {
        let mut frame = json!({"method": method});
        if let Some(params) = params {
            frame["params"] = params;
        }
        self.write(frame, None, Some(method))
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
        if let Err(err) = self.write(frame, None, Some(method)) {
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
        self.write(frame, None, None)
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

struct Handshake {
    agent: &'static str,
    timeout: Duration,
    deadline: Instant,
}

pub struct RpcProcess {
    process: Box<dyn RunningProcess>,
    recorder: Arc<RunRecorder>,
    rpc: Arc<RpcChannel>,
    exit_grace: Duration,
    handshake: Option<Handshake>,
    finished: bool,
    eof: bool,
}

impl RpcProcess {
    pub fn new(
        process: Box<dyn RunningProcess>,
        recorder: Arc<RunRecorder>,
        rpc: Arc<RpcChannel>,
        exit_grace: Duration,
    ) -> Self {
        Self {
            process,
            recorder,
            rpc,
            exit_grace,
            handshake: None,
            finished: false,
            eof: false,
        }
    }

    pub fn with_handshake_timeout(mut self, agent: &'static str, timeout: Duration) -> Self {
        self.handshake = Some(Handshake {
            agent,
            timeout,
            deadline: Instant::now() + timeout,
        });
        self
    }

    pub fn is_finished(&self) -> bool {
        self.finished
    }

    pub fn finish(&mut self, reason: &str) {
        self.finished = true;
        self.rpc.close(reason);
    }

    pub fn fail(&mut self) {
        self.eof = true;
        self.rpc.close("agent stream failed");
    }

    pub fn record(&self, line: &str, native_type: Option<&str>) {
        self.recorder.emit_raw(
            PROTOCOL,
            "stdout",
            Value::String(line.to_string()),
            native_type,
        );
    }

    pub async fn next_frame(
        &mut self,
        awaited: Option<&str>,
    ) -> Result<Option<String>, AgentError> {
        while !self.eof {
            let read = if self.finished {
                match tokio::time::timeout(self.exit_grace, self.process.next_line()).await {
                    Ok(read) => read,
                    Err(_) => {
                        self.process.kill(DEFAULT_KILL_GRACE).await;
                        Ok(None)
                    }
                }
            } else if let Some((step, handshake)) = awaited.zip(self.handshake.as_ref()) {
                match tokio::time::timeout_at(handshake.deadline, self.process.next_line()).await {
                    Ok(read) => read,
                    Err(_) => Err(AgentError::AgentStartup(format!(
                        "{} did not finish its handshake within {}s: no usable answer to {step}",
                        handshake.agent,
                        handshake.timeout.as_secs_f64()
                    ))),
                }
            } else {
                self.process.next_line().await
            };
            match read {
                Ok(Some(line)) => {
                    let line = line.trim();
                    if !line.is_empty() {
                        return Ok(Some(line.to_string()));
                    }
                }
                Ok(None) => {
                    self.eof = true;
                    self.rpc.close("agent stdout closed");
                }
                Err(err) => {
                    self.fail();
                    return Err(err);
                }
            }
        }
        Ok(None)
    }

    pub async fn cancel(&mut self) {
        self.rpc.close("run cancelled");
        self.process.kill(DEFAULT_KILL_GRACE).await;
    }

    pub async fn wait(&mut self) -> AgentExit {
        if self.finished {
            match tokio::time::timeout(self.exit_grace, self.process.wait()).await {
                Ok(exit) => return exit,
                Err(_) => self.process.kill(DEFAULT_KILL_GRACE).await,
            }
        }
        self.process.wait().await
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
                    message: "no".into(),
                    data: None,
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
