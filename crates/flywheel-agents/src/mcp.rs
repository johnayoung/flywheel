use crate::errors::AgentError;
use serde_json::{Map, Value};

pub const PROJECT_MCP_CONFIG: &str = ".mcp.json";

pub fn select_project_mcp_servers(
    working_directory: &std::path::Path,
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
