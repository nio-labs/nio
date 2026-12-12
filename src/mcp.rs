//! Streamable HTTP MCP client for Nio, including automatic NIOCM_MCP_URL discovery.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub token: Option<String>,
}

#[derive(Clone, Debug)]
pub struct DiscoveredMcpTool {
    pub qualified_name: String,
    pub remote_name: String,
    pub server_url: String,
    pub token: Option<String>,
    pub description: String,
    pub input_schema: Value,
}

static MCP_TOOL_CACHE: LazyLock<Mutex<HashMap<String, Vec<DiscoveredMcpTool>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn configured_mcp_servers() -> Vec<McpServerConfig> {
    let mut servers = Vec::new();
    if let Ok(url) = std::env::var("NIOCM_MCP_URL") {
        let trimmed = url.trim();
        if !trimmed.is_empty() {
            let token = std::env::var("NIOCM_TOKEN")
                .ok()
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty());
            servers.push(McpServerConfig {
                name: "niocm".to_string(),
                url: trimmed.to_string(),
                token,
            });
        }
    }
    if let Some(home) = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(std::path::PathBuf::from)
    {
        let cfg_path = home.join(".nio").join("mcp.json");
        if let Ok(bytes) = std::fs::read(&cfg_path)
            && let Ok(parsed) = serde_json::from_slice::<Vec<McpServerConfig>>(&bytes)
        {
            for srv in parsed {
                if !srv.url.trim().is_empty() && !servers.iter().any(|s| s.name == srv.name) {
                    servers.push(srv);
                }
            }
        }
    }
    servers
}

pub fn parse_mcp_jsonrpc_body(body: &str) -> Result<Value, String> {
    let trimmed = body.trim();
    if trimmed.starts_with('{') {
        return serde_json::from_str(trimmed).map_err(|e| format!("invalid MCP JSON: {e}"));
    }
    // Streamable HTTP may respond with text/event-stream ("data: {...}")
    let mut last_json: Option<Value> = None;
    for line in trimmed.lines() {
        let line = line.trim();
        if let Some(payload) = line.strip_prefix("data:") {
            let data = payload.trim();
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            if let Ok(val) = serde_json::from_str::<Value>(data) {
                last_json = Some(val);
            }
        }
    }
    last_json.ok_or_else(|| "empty or unparseable MCP response".to_string())
}

async fn post_mcp(
    client: &reqwest::Client,
    url: &str,
    token: Option<&str>,
    session_id: Option<&str>,
    body: Value,
) -> Result<(Option<String>, Value), String> {
    let mut req = client
        .post(url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .json(&body);
    if let Some(tok) = token {
        req = req.bearer_auth(tok);
    }
    if let Some(sid) = session_id {
        req = req.header("Mcp-Session-Id", sid);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("MCP request to {url} failed: {e}"))?;
    let next_sid = resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        return Err(format!("MCP HTTP {status}: {text}"));
    }
    let text = resp
        .text()
        .await
        .map_err(|e| format!("reading MCP response: {e}"))?;
    let parsed = parse_mcp_jsonrpc_body(&text)?;
    if let Some(err) = parsed.get("error") {
        return Err(format!("MCP error: {err}"));
    }
    Ok((next_sid, parsed))
}

async fn discover_server_tools(server: &McpServerConfig) -> Result<Vec<DiscoveredMcpTool>, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;
    let (sid, _) = post_mcp(
        &client,
        &server.url,
        server.token.as_deref(),
        None,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "nio", "version": env!("CARGO_PKG_VERSION") }
            }
        }),
    )
    .await?;

    let (_, list_resp) = post_mcp(
        &client,
        &server.url,
        server.token.as_deref(),
        sid.as_deref(),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        }),
    )
    .await?;

    let tools = list_resp["result"]["tools"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::new();
    for t in tools {
        let Some(remote_name) = t["name"].as_str().map(str::to_string) else {
            continue;
        };
        let qualified_name = format!("mcp__{}__{}", server.name, remote_name);
        let description = t["description"].as_str().unwrap_or("").to_string();
        let input_schema = t
            .get("inputSchema")
            .cloned()
            .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
        out.push(DiscoveredMcpTool {
            qualified_name,
            remote_name,
            server_url: server.url.clone(),
            token: server.token.clone(),
            description,
            input_schema,
        });
    }
    Ok(out)
}

pub fn cached_mcp_tools() -> Vec<DiscoveredMcpTool> {
    let servers = configured_mcp_servers();
    if servers.is_empty() {
        return Vec::new();
    }
    let mut all = Vec::new();
    for srv in &servers {
        let cached = MCP_TOOL_CACHE
            .lock()
            .ok()
            .and_then(|map| map.get(&srv.url).cloned());
        if let Some(items) = cached {
            all.extend(items);
            continue;
        }
        let srv_clone = srv.clone();
        let fetched = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .ok()?;
            rt.block_on(discover_server_tools(&srv_clone)).ok()
        })
        .join()
        .ok()
        .flatten()
        .unwrap_or_default();
        if let Ok(mut map) = MCP_TOOL_CACHE.lock() {
            map.insert(srv.url.clone(), fetched.clone());
        }
        all.extend(fetched);
    }
    all
}

pub fn find_mcp_tool(qualified_name: &str) -> Option<DiscoveredMcpTool> {
    cached_mcp_tools()
        .into_iter()
        .find(|t| t.qualified_name == qualified_name)
}

pub async fn call_mcp_tool(tool: &DiscoveredMcpTool, arguments: Value) -> Result<String, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| e.to_string())?;
    let (_, resp) = post_mcp(
        &client,
        &tool.server_url,
        tool.token.as_deref(),
        None,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": tool.remote_name,
                "arguments": arguments
            }
        }),
    )
    .await?;
    let content = resp["result"]["content"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    if !content.is_empty() {
        return Ok(content);
    }
    Ok(resp["result"].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_json_and_sse_mcp_responses() {
        let plain = r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[]}}"#;
        let v1 = parse_mcp_jsonrpc_body(plain).unwrap();
        assert_eq!(v1["id"], 1);

        let sse = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"ok\":true}}\n\n";
        let v2 = parse_mcp_jsonrpc_body(sse).unwrap();
        assert_eq!(v2["result"]["ok"], true);
    }
}
