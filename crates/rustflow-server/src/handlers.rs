use std::collections::HashMap;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tracing::{info, warn};

use rustflow_core::agent::Agent;
use rustflow_core::context::Context;
use rustflow_core::step::{Step, StepKind};
use rustflow_core::types::{AgentId, Value};
use rustflow_orchestrator::{DefaultStepExecutor, Scheduler};

use crate::error::{ApiError, ApiResult};
use crate::state::AppState;

// ── Request / response shapes ─────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct CreateAgentRequest {
    pub name: String,
    pub description: Option<String>,
    pub steps: Vec<Step>,
}

#[derive(Debug, Serialize)]
pub struct AgentSummary {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub step_count: usize,
    pub created_at: String,
}

impl From<&Agent> for AgentSummary {
    fn from(agent: &Agent) -> Self {
        Self {
            id: agent.id.as_str().to_string(),
            name: agent.name.clone(),
            description: agent.description.clone(),
            step_count: agent.steps.len(),
            created_at: agent.created_at.to_rfc3339(),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct RunAgentRequest {
    /// Optional input variables to inject into the execution context.
    #[serde(default)]
    pub vars: HashMap<String, serde_json::Value>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct AgentCapabilities {
    pub agent_id: String,
    pub step_count: usize,
    pub tools: Vec<String>,
    pub llm_models: Vec<LlmCapability>,
}

#[derive(Debug, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct LlmCapability {
    pub provider: String,
    pub model: String,
}

// ── Handlers ─────────────────────────────────────────────────────────────────

/// POST /agents — Create a new agent.
pub async fn create_agent(
    State(state): State<AppState>,
    Json(req): Json<CreateAgentRequest>,
) -> ApiResult<(StatusCode, Json<serde_json::Value>)> {
    let mut agent = Agent::new(req.name, req.steps);
    if let Some(desc) = req.description {
        agent = agent.with_description(desc);
    }

    let id = agent.id.as_str().to_string();
    info!(agent_id = %id, "creating agent");

    state.upsert_agent(agent).await;

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "id": id,
            "message": "agent created",
        })),
    ))
}

/// GET /agents — List all agents.
pub async fn list_agents(State(state): State<AppState>) -> ApiResult<Json<serde_json::Value>> {
    let agents = state.list_agents().await;
    let summaries: Vec<AgentSummary> = agents.iter().map(AgentSummary::from).collect();
    let count = summaries.len();
    Ok(Json(json!({ "agents": summaries, "count": count })))
}

/// GET /agents/:id — Fetch a single agent.
pub async fn get_agent(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let agent_id = AgentId::new(&id);
    let agent = state
        .get_agent(&agent_id)
        .await
        .ok_or_else(|| ApiError::NotFound(format!("agent '{id}' not found")))?;

    Ok(Json(
        serde_json::to_value(&agent).map_err(|e| ApiError::Internal(e.to_string()))?,
    ))
}

/// GET /agents/:id/capabilities — List the external capabilities used by an agent.
pub async fn get_agent_capabilities(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<AgentCapabilities>> {
    let agent_id = AgentId::new(&id);
    let agent = state
        .get_agent(&agent_id)
        .await
        .ok_or_else(|| ApiError::NotFound(format!("agent '{id}' not found")))?;

    let mut tools = Vec::new();
    let mut llm_models = Vec::new();
    for step in &agent.steps {
        match &step.kind {
            StepKind::Tool(config) => tools.push(config.tool.clone()),
            StepKind::Llm(config) => llm_models.push(LlmCapability {
                provider: config.provider.clone(),
                model: config.model.clone(),
            }),
        }
    }
    tools.sort();
    tools.dedup();
    llm_models.sort();
    llm_models.dedup();

    Ok(Json(AgentCapabilities {
        agent_id: id,
        step_count: agent.steps.len(),
        tools,
        llm_models,
    }))
}

/// DELETE /agents/:id — Delete an agent.
pub async fn delete_agent(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let agent_id = AgentId::new(&id);
    match state.delete_agent(&agent_id).await {
        Some(_) => {
            info!(agent_id = %id, "agent deleted");
            Ok(Json(json!({ "message": format!("agent '{id}' deleted") })))
        }
        None => {
            warn!(agent_id = %id, "attempted to delete non-existent agent");
            Err(ApiError::NotFound(format!("agent '{id}' not found")))
        }
    }
}

/// POST /agents/:id/run — Execute an agent's workflow.
pub async fn run_agent(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<RunAgentRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    let agent_id = AgentId::new(&id);
    let agent = state
        .get_agent(&agent_id)
        .await
        .ok_or_else(|| ApiError::NotFound(format!("agent '{id}' not found")))?;

    info!(agent_id = %id, "running agent");

    // Build execution context with input variables.
    let mut ctx = Context::for_agent(agent.id.clone());
    for (key, value) in req.vars {
        ctx.set_var(key, Value::from(value));
    }

    // Create executor and scheduler.
    let executor = Arc::new(DefaultStepExecutor::new(
        Arc::clone(&state.llm_gateway),
        Arc::clone(&state.tool_registry),
    ));
    let scheduler =
        Scheduler::new(executor).with_circuit_breaker(Arc::clone(&state.circuit_breakers));

    // Run the workflow.
    let result_ctx = scheduler
        .run(&agent.steps, ctx)
        .await
        .map_err(|e| ApiError::Internal(format!("execution failed: {e}")))?;

    // Collect outputs.
    let outputs: serde_json::Map<String, serde_json::Value> = result_ctx
        .step_outputs
        .iter()
        .map(|(k, v)| (k.clone(), v.inner().clone()))
        .collect();

    Ok(Json(json!({
        "agent_id": id,
        "status": "completed",
        "outputs": outputs,
    })))
}

/// GET /health — Health check.
pub async fn health() -> Json<serde_json::Value> {
    Json(json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustflow_core::circuit_breaker::{CbState, CircuitBreakerConfig, CircuitBreakerRegistry};
    use rustflow_llm::LlmGateway;
    use rustflow_tools::ToolRegistry;

    #[tokio::test]
    async fn test_get_agent_capabilities_lists_unique_external_dependencies() {
        let state = AppState::new();
        let agent = Agent::with_id(
            "capability-test",
            "Capability Test",
            vec![
                Step::new_tool(
                    "fetch",
                    "Fetch",
                    "http",
                    serde_json::json!({"secret": "hidden"}),
                ),
                Step::new_tool(
                    "fetch-again",
                    "Fetch Again",
                    "http",
                    serde_json::Value::Null,
                ),
                Step::new_llm(
                    "summarize",
                    "Summarize",
                    "openai",
                    "gpt-4.1",
                    "private prompt",
                ),
            ],
        );
        state.upsert_agent(agent).await;

        let Json(capabilities) =
            get_agent_capabilities(State(state), Path("capability-test".to_string()))
                .await
                .unwrap();

        assert_eq!(capabilities.agent_id, "capability-test");
        assert_eq!(capabilities.step_count, 3);
        assert_eq!(capabilities.tools, vec!["http"]);
        assert_eq!(
            capabilities.llm_models,
            vec![LlmCapability {
                provider: "openai".to_string(),
                model: "gpt-4.1".to_string(),
            }]
        );
        let json = serde_json::to_string(&capabilities).unwrap();
        assert!(!json.contains("private prompt"));
        assert!(!json.contains("hidden"));
    }

    #[tokio::test]
    async fn test_get_agent_capabilities_returns_not_found() {
        let result =
            get_agent_capabilities(State(AppState::new()), Path("missing".to_string())).await;

        assert!(matches!(result, Err(ApiError::NotFound(_))));
    }

    #[tokio::test]
    async fn test_run_agent_uses_state_circuit_breaker_registry() {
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
        state.upsert_agent(agent).await;

        let result = run_agent(
            State(state),
            Path(id),
            Json(RunAgentRequest {
                vars: HashMap::new(),
            }),
        )
        .await;

        assert!(result.is_err());
        assert_eq!(
            circuit_breakers
                .get("missing_tool")
                .expect("breaker should be created")
                .cb_state(),
            CbState::Open
        );
    }
}
