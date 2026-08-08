//! WebSocket streaming handler.
//!
//! # Endpoints
//!
//! ## `GET /agents/{id}/stream`
//!
//! Start a new workflow execution and stream its events.
//! If a run is already active for this agent, the client is attached as an
//! observer instead (no duplicate execution is started). If the previous run
//! is complete, a new run is started.
//!
//! ## `GET /agents/{id}/observe`
//!
//! Attach to an existing active or completed run as a read-only observer.
//! Replays all events emitted so far, then streams live events until the
//! workflow finishes. Completed/recent run records may also be recovered from
//! the local run store after restart. Returns `workflow_failed` immediately if
//! no run exists.
//!
//! Persistent replay is local-disk best effort only. It does not provide
//! crash-atomic distributed durable execution, and active workflow execution is
//! not resumed after a restart.
//!
//! # Protocol
//!
//! 1. Client connects (WebSocket upgrade).
//! 2. Client sends a single JSON "start" frame:
//!    ```json
//!    { "vars": { "key": "value" } }
//!    ```
//!    `vars` is used only by `/stream` when starting a new run; `/observe`
//!    ignores it.
//! 3. Server streams event frames. Each frame is wrapped in a run envelope;
//!    `seq` starts at `0` for each run and increases by one for every event,
//!    including the terminal event.
//!    ```json
//!    {"run_id":"…","seq":0,"event":{"type":"step_started","step_id":"…","step_name":"…"}}
//!    {"run_id":"…","seq":1,"event":{"type":"step_succeeded","step_id":"…","elapsed_ms":820,"output":{…}}}
//!    {"run_id":"…","seq":2,"event":{"type":"workflow_completed","outputs":{…}}}
//!    ```
//! 4. Server closes the connection after `workflow_completed` or
//!    `workflow_failed`.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::response::IntoResponse;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc};
use tracing::{info, warn};

use rustflow_core::agent::Agent;
use rustflow_core::context::Context;
use rustflow_core::types::{AgentId, Value};
use rustflow_orchestrator::{DefaultStepExecutor, Scheduler, SchedulerEvent};

use crate::state::{AppState, RunStart};

// ── WsEventEnvelope ──────────────────────────────────────────────────────────

/// JSON frame sent from the server to a connected client.
///
/// `seq` is zero-based and monotonic within a single `run_id`. The nested
/// `event` field is the protocol envelope; event payload fields are also
/// mirrored at the top level for older event-shaped clients.
#[derive(Debug, Clone, Deserialize)]
pub struct WsEventEnvelope {
    pub run_id: String,
    pub seq: u64,
    pub event: WsEvent,
}

impl WsEventEnvelope {
    pub fn new(run_id: String, seq: u64, event: WsEvent) -> Self {
        Self { run_id, seq, event }
    }
}

impl Serialize for WsEventEnvelope {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        #[derive(Serialize)]
        struct WireEnvelope<'a> {
            run_id: &'a str,
            seq: u64,
            event: &'a WsEvent,
            #[serde(flatten)]
            legacy_event_fields: &'a WsEvent,
        }

        WireEnvelope {
            run_id: &self.run_id,
            seq: self.seq,
            event: &self.event,
            legacy_event_fields: &self.event,
        }
        .serialize(serializer)
    }
}

// ── WsEvent ───────────────────────────────────────────────────────────────────

/// Event payload nested inside a [`WsEventEnvelope`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WsEvent {
    StepStarted {
        step_id: String,
        step_name: String,
    },
    StepSucceeded {
        step_id: String,
        step_name: String,
        elapsed_ms: u64,
        output: serde_json::Value,
    },
    StepFailed {
        step_id: String,
        step_name: String,
        error: String,
        will_retry: bool,
        attempt: u32,
        elapsed_ms: u64,
    },
    StepRetrying {
        step_id: String,
        step_name: String,
        attempt: u32,
    },
    CircuitBreakerOpened {
        resource: String,
    },
    CircuitBreakerClosed {
        resource: String,
    },
    WorkflowCompleted {
        outputs: serde_json::Value,
    },
    WorkflowFailed {
        error: String,
    },
}

impl From<SchedulerEvent> for WsEvent {
    fn from(event: SchedulerEvent) -> Self {
        match event {
            SchedulerEvent::StepStarted { step_id, step_name } => {
                WsEvent::StepStarted { step_id, step_name }
            }
            SchedulerEvent::StepSucceeded {
                step_id,
                step_name,
                elapsed,
                output,
            } => WsEvent::StepSucceeded {
                step_id,
                step_name,
                elapsed_ms: elapsed.as_millis() as u64,
                output,
            },
            SchedulerEvent::StepFailed {
                step_id,
                step_name,
                error,
                will_retry,
                attempt,
                elapsed,
            } => WsEvent::StepFailed {
                step_id,
                step_name,
                error,
                will_retry,
                attempt,
                elapsed_ms: elapsed.as_millis() as u64,
            },
            SchedulerEvent::StepRetrying {
                step_id,
                step_name,
                attempt,
            } => WsEvent::StepRetrying {
                step_id,
                step_name,
                attempt,
            },
            SchedulerEvent::CircuitBreakerOpened { resource } => {
                WsEvent::CircuitBreakerOpened { resource }
            }
            SchedulerEvent::CircuitBreakerClosed { resource } => {
                WsEvent::CircuitBreakerClosed { resource }
            }
        }
    }
}

// ── StartMessage ──────────────────────────────────────────────────────────────

/// The single JSON message the client sends before execution begins.
#[derive(Debug, Deserialize, Default)]
pub struct StartMessage {
    /// Input variables (used only when starting a new run).
    #[serde(default)]
    pub vars: HashMap<String, serde_json::Value>,
}

// ── Handlers ──────────────────────────────────────────────────────────────────

/// `GET /agents/{id}/stream` — start or join a run and stream events.
pub async fn stream_agent(
    State(state): State<AppState>,
    Path(id): Path<String>,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| async move {
        if let Err(e) = run_socket(socket, state, id, false).await {
            warn!("WebSocket (stream) error: {e}");
        }
    })
}

/// `GET /agents/{id}/observe` — observe an existing run (read-only).
pub async fn observe_agent(
    State(state): State<AppState>,
    Path(id): Path<String>,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| async move {
        if let Err(e) = run_socket(socket, state, id, true).await {
            warn!("WebSocket (observe) error: {e}");
        }
    })
}

// ── Core socket logic ─────────────────────────────────────────────────────────

async fn run_socket(
    mut socket: WebSocket,
    state: AppState,
    id: String,
    observe_only: bool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    info!(agent_id = %id, observe_only, "WebSocket session started");

    // 1. Read the start message (vars only matter for new runs).
    let start: StartMessage = match socket.recv().await {
        Some(Ok(Message::Text(text))) => match parse_start_message(&text) {
            Ok(start) => start,
            Err(error) => {
                send_start_error(&mut socket, error).await?;
                return Ok(());
            }
        },
        Some(Ok(Message::Close(_))) | None => {
            info!(agent_id = %id, "client disconnected before sending start message");
            return Ok(());
        }
        Some(Ok(_)) => {
            send_start_error(&mut socket, "start message must be a JSON text frame").await?;
            return Ok(());
        }
        Some(Err(e)) => return Err(e.into()),
    };

    // 2. Either observe an existing run or atomically create a new run.
    let subscription = if observe_only {
        match state.observe_run(&id).await {
            Some(subscription) => subscription,
            None => {
                let msg = serde_json::to_string(&WsEventEnvelope::new(
                    uuid::Uuid::new_v4().to_string(),
                    0,
                    WsEvent::WorkflowFailed {
                        error: format!("no run found for agent '{id}'"),
                    },
                ))?;
                let _ = socket.send(Message::Text(msg.into())).await;
                return Ok(());
            }
        }
    } else {
        match state.start_or_observe_run(id.clone()).await {
            RunStart::Started(subscription) => {
                // Existing runs can be observed even if the agent is later
                // deleted. A fresh run still needs a current agent definition.
                let agent_id = AgentId::new(&id);
                match state.get_agent(&agent_id).await {
                    Some(agent) => {
                        let state_bg = state.clone();
                        let id_bg = id.clone();
                        let vars = start.vars;
                        tokio::spawn(async move {
                            run_workflow_bg(state_bg, id_bg, agent, vars).await;
                        });
                    }
                    None => {
                        state
                            .finish_run(
                                &id,
                                WsEvent::WorkflowFailed {
                                    error: format!("agent '{id}' not found"),
                                },
                            )
                            .await;
                    }
                }
                subscription
            }
            RunStart::Existing(subscription) => subscription,
        }
    };

    // 3. Replay buffered events, then stream live events until terminal.
    forward_to_socket(
        socket,
        subscription.events,
        subscription.done,
        subscription.receiver,
    )
    .await?;

    info!(agent_id = %id, "WebSocket session closed");
    Ok(())
}

fn parse_start_message(text: &str) -> Result<StartMessage, &'static str> {
    serde_json::from_str(text).map_err(|_| "invalid start message: expected {\"vars\": {...}}")
}

async fn send_start_error(
    socket: &mut WebSocket,
    error: impl Into<String>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let msg = serde_json::to_string(&WsEventEnvelope::new(
        uuid::Uuid::new_v4().to_string(),
        0,
        WsEvent::WorkflowFailed {
            error: error.into(),
        },
    ))?;
    socket.send(Message::Text(msg.into())).await?;
    Ok(())
}

// ── Background executor ───────────────────────────────────────────────────────

/// Run a workflow to completion, emitting all events into the shared run store.
/// The task is completely independent of any WebSocket connection.
async fn run_workflow_bg(
    state: AppState,
    id: String,
    agent: Agent,
    vars: HashMap<String, serde_json::Value>,
) {
    // Build context.
    let mut ctx = Context::for_agent(agent.id.clone());
    for (key, value) in vars {
        ctx.set_var(key, Value::from(value));
    }

    // Bridge sync scheduler callbacks → async state via an mpsc channel.
    let (tx, mut rx) = mpsc::unbounded_channel::<WsEvent>();

    // Forward task: drains the mpsc and writes to the run store.
    let state_fwd = state.clone();
    let id_fwd = id.clone();
    let fwd_task = tokio::spawn(async move {
        while let Some(event) = rx.recv().await {
            state_fwd.emit_run_event(&id_fwd, event).await;
        }
    });

    let executor = Arc::new(DefaultStepExecutor::new(
        Arc::clone(&state.llm_gateway),
        Arc::clone(&state.tool_registry),
    ));
    let scheduler =
        Scheduler::new(executor).with_circuit_breaker(Arc::clone(&state.circuit_breakers));

    let result = scheduler
        .run_with_events(&agent.steps, ctx, move |event| {
            let _ = tx.send(WsEvent::from(event));
        })
        .await;

    // Wait for all mid-run events to be flushed before writing the terminal.
    let _ = fwd_task.await;

    let terminal = match result {
        Ok(ctx) => {
            let outputs: serde_json::Map<String, serde_json::Value> = ctx
                .step_outputs
                .iter()
                .map(|(k, v)| (k.clone(), v.inner().clone()))
                .collect();
            WsEvent::WorkflowCompleted {
                outputs: serde_json::Value::Object(outputs),
            }
        }
        Err(e) => WsEvent::WorkflowFailed {
            error: e.to_string(),
        },
    };

    state.finish_run(&id, terminal).await;
}

// ── Event forwarding ──────────────────────────────────────────────────────────

/// Replay past events to `socket`, then stream live ones until the workflow
/// terminates or the client disconnects.
async fn forward_to_socket(
    mut socket: WebSocket,
    past: Vec<WsEventEnvelope>,
    done: bool,
    mut rx: broadcast::Receiver<WsEventEnvelope>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // Replay buffered events.
    for event in &past {
        let msg = serde_json::to_string(event)?;
        if socket.send(Message::Text(msg.into())).await.is_err() {
            return Ok(()); // client disconnected mid-replay
        }
    }

    if done {
        // All events (including terminal) already replayed.
        let _ = socket.send(Message::Close(None)).await;
        return Ok(());
    }

    // Stream live events.
    loop {
        tokio::select! {
            result = rx.recv() => {
                match result {
                    Ok(event) => {
                        let is_terminal = matches!(
                            &event.event,
                            WsEvent::WorkflowCompleted { .. } | WsEvent::WorkflowFailed { .. }
                        );
                        let msg = serde_json::to_string(&event)?;
                        if socket.send(Message::Text(msg.into())).await.is_err() {
                            break; // client disconnected — scheduler keeps running
                        }
                        if is_terminal {
                            let _ = socket.send(Message::Close(None)).await;
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        warn!("Observer lagged by {n} messages — disconnecting");
                        break;
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        // Sender dropped before terminal arrived — shouldn't happen normally.
                        break;
                    }
                }
            }
            client_msg = socket.recv() => {
                match client_msg {
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(Message::Ping(data))) => {
                        let _ = socket.send(Message::Pong(data)).await;
                    }
                    _ => {}
                }
            }
        }
    }

    Ok(())
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use rustflow_core::circuit_breaker::{CbState, CircuitBreakerConfig, CircuitBreakerRegistry};
    use rustflow_core::step::Step;
    use rustflow_llm::LlmGateway;
    use rustflow_tools::ToolRegistry;
    use std::time::Duration;

    fn make_step_succeeded() -> SchedulerEvent {
        SchedulerEvent::StepSucceeded {
            step_id: "step-1".to_string(),
            step_name: "My Step".to_string(),
            elapsed: Duration::from_millis(820),
            output: serde_json::json!({"result": "ok"}),
        }
    }

    #[test]
    fn test_ws_event_step_started_serializes() {
        let event = WsEvent::StepStarted {
            step_id: "fetch".to_string(),
            step_name: "Fetch Data".to_string(),
        };
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["type"], "step_started");
        assert_eq!(json["step_id"], "fetch");
        assert_eq!(json["step_name"], "Fetch Data");
    }

    #[test]
    fn test_ws_event_step_succeeded_serializes() {
        let event = WsEvent::StepSucceeded {
            step_id: "s1".to_string(),
            step_name: "Step 1".to_string(),
            elapsed_ms: 820,
            output: serde_json::json!({"content": "hello"}),
        };
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["type"], "step_succeeded");
        assert_eq!(json["elapsed_ms"], 820);
        assert_eq!(json["output"]["content"], "hello");
    }

    #[test]
    fn test_ws_event_step_failed_serializes() {
        let event = WsEvent::StepFailed {
            step_id: "s2".to_string(),
            step_name: "Step 2".to_string(),
            error: "timeout".to_string(),
            will_retry: true,
            attempt: 1,
            elapsed_ms: 5000,
        };
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["type"], "step_failed");
        assert_eq!(json["will_retry"], true);
        assert_eq!(json["attempt"], 1);
    }

    #[test]
    fn test_ws_event_workflow_completed_serializes() {
        let outputs = serde_json::json!({"step-1": "result"});
        let event = WsEvent::WorkflowCompleted { outputs };
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["type"], "workflow_completed");
        assert_eq!(json["outputs"]["step-1"], "result");
    }

    #[test]
    fn test_ws_event_workflow_failed_serializes() {
        let event = WsEvent::WorkflowFailed {
            error: "step exhausted retries".to_string(),
        };
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["type"], "workflow_failed");
        assert_eq!(json["error"], "step exhausted retries");
    }

    #[test]
    fn test_ws_event_circuit_breaker_opened_serializes() {
        let event = WsEvent::CircuitBreakerOpened {
            resource: "ollama".to_string(),
        };
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["type"], "circuit_breaker_opened");
        assert_eq!(json["resource"], "ollama");
    }

    #[test]
    fn test_ws_event_envelope_serializes_event_payload() {
        let envelope = WsEventEnvelope::new(
            "run-1".to_string(),
            0,
            WsEvent::StepStarted {
                step_id: "fetch".to_string(),
                step_name: "Fetch Data".to_string(),
            },
        );

        let json = serde_json::to_value(&envelope).unwrap();

        assert_eq!(json["run_id"], "run-1");
        assert_eq!(json["seq"], 0);
        assert_eq!(json["event"]["type"], "step_started");
        assert_eq!(json["event"]["step_id"], "fetch");
        assert_eq!(json["type"], "step_started");
        assert_eq!(json["step_id"], "fetch");
    }

    #[test]
    fn test_from_scheduler_event_step_started() {
        let se = SchedulerEvent::StepStarted {
            step_id: "a".to_string(),
            step_name: "A".to_string(),
        };
        let ws = WsEvent::from(se);
        assert!(matches!(ws, WsEvent::StepStarted { .. }));
        let json = serde_json::to_value(&ws).unwrap();
        assert_eq!(json["type"], "step_started");
    }

    #[test]
    fn test_from_scheduler_event_step_succeeded() {
        let ws = WsEvent::from(make_step_succeeded());
        assert!(matches!(
            ws,
            WsEvent::StepSucceeded {
                elapsed_ms: 820,
                ..
            }
        ));
        let json = serde_json::to_value(&ws).unwrap();
        assert_eq!(json["elapsed_ms"], 820);
        assert_eq!(json["output"]["result"], "ok");
    }

    #[test]
    fn test_from_scheduler_event_step_failed() {
        let se = SchedulerEvent::StepFailed {
            step_id: "b".to_string(),
            step_name: "B".to_string(),
            error: "boom".to_string(),
            will_retry: false,
            attempt: 3,
            elapsed: Duration::from_secs(1),
        };
        let ws = WsEvent::from(se);
        assert!(matches!(
            ws,
            WsEvent::StepFailed {
                will_retry: false,
                attempt: 3,
                ..
            }
        ));
    }

    #[test]
    fn test_from_scheduler_event_step_retrying() {
        let se = SchedulerEvent::StepRetrying {
            step_id: "c".to_string(),
            step_name: "C".to_string(),
            attempt: 2,
        };
        let ws = WsEvent::from(se);
        assert!(matches!(ws, WsEvent::StepRetrying { attempt: 2, .. }));
    }

    #[test]
    fn test_from_scheduler_event_cb_opened() {
        let se = SchedulerEvent::CircuitBreakerOpened {
            resource: "http".to_string(),
        };
        let ws = WsEvent::from(se);
        let json = serde_json::to_value(&ws).unwrap();
        assert_eq!(json["type"], "circuit_breaker_opened");
        assert_eq!(json["resource"], "http");
    }

    #[test]
    fn test_from_scheduler_event_cb_closed() {
        let se = SchedulerEvent::CircuitBreakerClosed {
            resource: "http".to_string(),
        };
        let ws = WsEvent::from(se);
        let json = serde_json::to_value(&ws).unwrap();
        assert_eq!(json["type"], "circuit_breaker_closed");
    }

    #[test]
    fn test_start_message_deserializes_with_vars() {
        let json = r#"{"vars": {"topic": "Rust", "lang": "en"}}"#;
        let msg = parse_start_message(json).unwrap();
        assert_eq!(msg.vars.len(), 2);
        assert_eq!(msg.vars["topic"], "Rust");
    }

    #[test]
    fn test_start_message_deserializes_empty() {
        let msg = parse_start_message("{}").unwrap();
        assert!(msg.vars.is_empty());
    }

    #[test]
    fn test_start_message_rejects_invalid_json() {
        assert!(parse_start_message(r#"{"vars": "#).is_err());
    }

    #[test]
    fn test_start_message_rejects_non_object_vars() {
        assert!(parse_start_message(r#"{"vars": ["not", "an", "object"]}"#).is_err());
    }

    #[test]
    fn test_start_message_ignores_unknown_fields() {
        let msg = parse_start_message(r#"{"vars": {"topic": "Rust"}, "future": true}"#).unwrap();
        assert_eq!(msg.vars["topic"], "Rust");
    }

    #[test]
    fn test_start_message_default() {
        let msg = StartMessage::default();
        assert!(msg.vars.is_empty());
    }

    #[tokio::test]
    async fn test_ws_background_execution_uses_state_circuit_breaker_registry() {
        let circuit_breakers = Arc::new(CircuitBreakerRegistry::with_default_config(
            CircuitBreakerConfig {
                failure_threshold: 1,
                success_threshold: 1,
                timeout_ms: 60_000,
            },
        ));
        let state = AppState::with_services_and_circuit_breakers(
            LlmGateway::new(),
            ToolRegistry::new(),
            Arc::clone(&circuit_breakers),
        );
        let agent = Agent::new(
            "breaker-test",
            vec![Step::new_tool(
                "missing",
                "Missing Tool",
                "missing_tool",
                serde_json::Value::Null,
            )],
        );
        let id = agent.id.as_str().to_string();
        state.create_run(id.clone()).await;

        run_workflow_bg(state, id, agent, HashMap::new()).await;

        assert_eq!(
            circuit_breakers
                .get("missing_tool")
                .expect("breaker should be created")
                .cb_state(),
            CbState::Open
        );
    }
}
