use crate::errors::AgentError;
use crate::options::{is_unset, refuse};
use serde_json::{Map, Value};
use std::path::Path;

pub const PROJECT_MCP_CONFIG: &str = ".mcp.json";

pub fn select_project_mcp_servers(
    working_directory: &Path,
    names: &[Value],
) -> Result<Map<String, Value>, AgentError> {
    let path = working_directory.join(PROJECT_MCP_CONFIG);
    let unusable = |detail: String| {
        AgentError::UnsupportedCapability(format!(
            "mcp_servers names MCP servers to load from {}, but {detail}",
            path.display()
        ))
    };
    let text = std::fs::read_to_string(&path)
        .map_err(|err| unusable(format!("it cannot be read: {err}")))?;
    let parsed: Value = serde_json::from_str(&text)
        .map_err(|err| unusable(format!("it is not valid JSON: {err}")))?;
    let Some(Value::Object(declared)) = parsed.get("mcpServers") else {
        return Err(unusable("it has no \"mcpServers\" object".to_string()));
    };
    let mut selected = Map::new();
    let mut missing = Vec::new();
    for name in names {
        let Some(name) = name.as_str().filter(|n| !n.is_empty()) else {
            return Err(unusable(format!(
                "the entry {name} is not a server name string"
            )));
        };
        match declared.get(name) {
            Some(server) => {
                selected.insert(name.to_string(), server.clone());
            }
            None => missing.push(name.to_string()),
        }
    }
    if !missing.is_empty() {
        let mut available: Vec<&str> = declared.keys().map(String::as_str).collect();
        available.sort_unstable();
        return Err(unusable(format!(
            "it does not declare {} (declared: {})",
            missing.join(", "),
            if available.is_empty() {
                "none".to_string()
            } else {
                available.join(", ")
            }
        )));
    }
    Ok(selected)
}

pub fn declared_mcp_servers(
    agent: &str,
    value: &Value,
    cwd: &Path,
) -> Result<Map<String, Value>, AgentError> {
    match value {
        _ if is_unset(value) => Ok(Map::new()),
        Value::Object(servers) => Ok(servers.clone()),
        Value::Array(names) => select_project_mcp_servers(cwd, names),
        Value::String(source) => read_mcp_config(agent, source, cwd),
        Value::Null | Value::Bool(_) | Value::Number(_) => Err(refuse(
            agent,
            "mcp_servers",
            &format!("expected names, an object or a config path, got {value}"),
        )),
    }
}

fn read_mcp_config(
    agent: &str,
    source: &str,
    cwd: &Path,
) -> Result<Map<String, Value>, AgentError> {
    let trimmed = source.trim();
    let text = if trimmed.starts_with('{') {
        trimmed.to_string()
    } else {
        std::fs::read_to_string(cwd.join(trimmed)).map_err(|err| {
            refuse(
                agent,
                "mcp_servers",
                &format!("{trimmed} cannot be read: {err}"),
            )
        })?
    };
    let parsed: Value = serde_json::from_str(&text).map_err(|err| {
        refuse(
            agent,
            "mcp_servers",
            &format!("the config is not valid JSON: {err}"),
        )
    })?;
    match parsed.get("mcpServers") {
        Some(Value::Object(servers)) => Ok(servers.clone()),
        _ => Err(refuse(
            agent,
            "mcp_servers",
            "the config has no \"mcpServers\" object",
        )),
    }
}

pub fn has_placeholder(value: &Value) -> bool {
    match value {
        Value::String(text) => text.contains("${"),
        Value::Array(items) => items.iter().any(has_placeholder),
        Value::Object(map) => map.values().any(has_placeholder),
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}
