//! Streamable HTTP and Stdio MCP client for Nio, including NIOCM_MCP_URL and .nio/mcp.json discovery.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub name: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
}

impl McpServerConfig {
    pub fn is_stdio(&self) -> bool {
        self.command
            .as_deref()
            .is_some_and(|cmd| !cmd.trim().is_empty())
    }

    pub fn is_valid(&self) -> bool {
        self.is_stdio() || !self.url.trim().is_empty()
    }

    pub fn cache_key(&self) -> String {
        if self.is_stdio() {
            format!("stdio:{}", self.name)
        } else {
            format!("http:{}", self.url)
        }
    }
}

#[derive(Clone, Debug)]
pub enum McpTransport {
    Http {
        url: String,
        token: Option<String>,
    },
    Stdio {
        command: String,
        args: Vec<String>,
        env: HashMap<String, String>,
    },
}

#[derive(Clone, Debug)]
pub struct DiscoveredMcpTool {
    pub qualified_name: String,
    pub remote_name: String,
    pub transport: McpTransport,
    pub description: String,
    pub input_schema: Value,
}

static MCP_TOOL_CACHE: LazyLock<Mutex<HashMap<String, Vec<DiscoveredMcpTool>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static MCP_ERROR_CACHE: LazyLock<Mutex<HashMap<String, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Deserialize)]
struct McpServersWrapper {
    #[serde(rename = "mcpServers", default)]
    mcp_servers: HashMap<String, McpServerEntry>,
}

#[derive(Deserialize)]
struct McpServerEntry {
    #[serde(default)]
    url: String,
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: HashMap<String, String>,
}

pub fn parse_mcp_config_bytes(bytes: &[u8]) -> Vec<McpServerConfig> {
    if let Ok(list) = serde_json::from_slice::<Vec<McpServerConfig>>(bytes) {
        return list.into_iter().filter(McpServerConfig::is_valid).collect();
    }
    if let Ok(wrapper) = serde_json::from_slice::<McpServersWrapper>(bytes) {
        let mut list: Vec<McpServerConfig> = wrapper
            .mcp_servers
            .into_iter()
            .map(|(name, entry)| McpServerConfig {
                name,
                url: entry.url,
                token: entry.token,
                command: entry.command,
                args: entry.args,
                env: entry.env,
            })
            .filter(McpServerConfig::is_valid)
            .collect();
        list.sort_by(|a, b| a.name.cmp(&b.name));
        return list;
    }
    Vec::new()
}

pub fn configured_mcp_servers_for_root(root: Option<&Path>) -> Vec<McpServerConfig> {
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
                command: None,
                args: Vec::new(),
                env: HashMap::new(),
            });
        }
    }

    let cwd = std::env::current_dir().ok();
    let project_root = root.or(cwd.as_deref());
    if let Some(proj) = project_root {
        let proj_cfg = proj.join(".nio").join("mcp.json");
        if let Ok(bytes) = std::fs::read(&proj_cfg) {
            for srv in parse_mcp_config_bytes(&bytes) {
                if !servers.iter().any(|s| s.name == srv.name) {
                    servers.push(srv);
                }
            }
        }
    }

    if let Some(home) = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(std::path::PathBuf::from)
    {
        let cfg_path = home.join(".nio").join("mcp.json");
        if let Ok(bytes) = std::fs::read(&cfg_path) {
            for srv in parse_mcp_config_bytes(&bytes) {
                if !servers.iter().any(|s| s.name == srv.name) {
                    servers.push(srv);
                }
            }
        }
    }
    servers
}

pub fn configured_mcp_servers() -> Vec<McpServerConfig> {
    configured_mcp_servers_for_root(None)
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

fn spawn_stdio_mcp(
    command: &str,
    args: &[String],
    env: &HashMap<String, String>,
) -> Result<std::process::Child, String> {
    let mut cmd = Command::new(command);
    cmd.args(args)
        .envs(env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    match cmd.spawn() {
        Ok(child) => Ok(child),
        Err(err) if cfg!(windows) && err.kind() == std::io::ErrorKind::NotFound => {
            let mut fallback = Command::new("cmd");
            fallback
                .arg("/C")
                .arg(command)
                .args(args)
                .envs(env)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            fallback
                .spawn()
                .map_err(|e| format!("failed to start stdio MCP `{command}`: {e}"))
        }
        Err(err) => Err(format!("failed to start stdio MCP `{command}`: {err}")),
    }
}

fn read_jsonrpc_response(
    reader: &mut BufReader<std::process::ChildStdout>,
    expected_id: i64,
) -> Result<Value, String> {
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .map_err(|e| format!("reading stdio MCP output: {e}"))?;
        if n == 0 {
            return Err(format!(
                "stdio MCP closed before responding to id {expected_id}"
            ));
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(trimmed)
            && val.get("id").and_then(Value::as_i64) == Some(expected_id)
        {
            if let Some(err) = val.get("error") {
                return Err(format!("MCP error: {err}"));
            }
            return Ok(val);
        }
    }
}

fn stdio_mcp_request(
    command: &str,
    args: &[String],
    env: &HashMap<String, String>,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    let mut child = spawn_stdio_mcp(command, args, env)?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "stdio MCP stdin unavailable".to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "stdio MCP stdout unavailable".to_string())?;
    let mut reader = BufReader::new(stdout);

    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "nio", "version": env!("CARGO_PKG_VERSION") }
        }
    });
    writeln!(stdin, "{init_req}").map_err(|e| format!("writing MCP initialize: {e}"))?;
    stdin
        .flush()
        .map_err(|e| format!("flushing MCP initialize: {e}"))?;
    let _ = read_jsonrpc_response(&mut reader, 1)?;

    let initialized_notif = json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    });
    writeln!(stdin, "{initialized_notif}").map_err(|e| format!("writing MCP initialized: {e}"))?;

    let req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": method,
        "params": params
    });
    writeln!(stdin, "{req}").map_err(|e| format!("writing MCP {method}: {e}"))?;
    stdin
        .flush()
        .map_err(|e| format!("flushing MCP {method}: {e}"))?;
    let result = read_jsonrpc_response(&mut reader, 2);

    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    result
}

fn parse_tools_array(
    server_name: &str,
    transport: &McpTransport,
    list_resp: &Value,
) -> Vec<DiscoveredMcpTool> {
    let tools = list_resp["result"]["tools"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::new();
    for t in tools {
        let Some(remote_name) = t["name"].as_str().map(str::to_string) else {
            continue;
        };
        let qualified_name = format!("mcp__{server_name}__{remote_name}");
        let description = t["description"].as_str().unwrap_or("").to_string();
        let input_schema = t
            .get("inputSchema")
            .cloned()
            .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
        out.push(DiscoveredMcpTool {
            qualified_name,
            remote_name,
            transport: transport.clone(),
            description,
            input_schema,
        });
    }
    out
}

async fn discover_server_tools(server: &McpServerConfig) -> Result<Vec<DiscoveredMcpTool>, String> {
    if let Some(command) = server
        .command
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
    {
        let cmd = command.to_string();
        let args = server.args.clone();
        let env = server.env.clone();
        let server_name = server.name.clone();
        let transport = McpTransport::Stdio {
            command: cmd.clone(),
            args: args.clone(),
            env: env.clone(),
        };
        let list_resp = tokio::task::spawn_blocking(move || {
            stdio_mcp_request(&cmd, &args, &env, "tools/list", json!({}))
        })
        .await
        .map_err(|e| format!("stdio MCP task failed: {e}"))??;
        return Ok(parse_tools_array(&server_name, &transport, &list_resp));
    }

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

    let transport = McpTransport::Http {
        url: server.url.clone(),
        token: server.token.clone(),
    };
    Ok(parse_tools_array(&server.name, &transport, &list_resp))
}

pub fn cached_mcp_tools() -> Vec<DiscoveredMcpTool> {
    let servers = configured_mcp_servers();
    if servers.is_empty() {
        return Vec::new();
    }
    let mut all = Vec::new();
    for srv in &servers {
        let key = srv.cache_key();
        let cached = MCP_TOOL_CACHE
            .lock()
            .ok()
            .and_then(|map| map.get(&key).cloned());
        if let Some(items) = cached {
            all.extend(items);
            continue;
        }
        let srv_clone = srv.clone();
        let fetched = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?;
            rt.block_on(discover_server_tools(&srv_clone))
        })
        .join()
        .map_err(|_| "MCP discovery thread panicked".to_string())
        .and_then(|res| res);
        match fetched {
            Ok(items) => {
                if let Ok(mut errs) = MCP_ERROR_CACHE.lock() {
                    errs.remove(&key);
                }
                if let Ok(mut map) = MCP_TOOL_CACHE.lock() {
                    map.insert(key, items.clone());
                }
                all.extend(items);
            }
            Err(err) => {
                if let Ok(mut errs) = MCP_ERROR_CACHE.lock() {
                    errs.insert(key.clone(), err);
                }
                if let Ok(mut map) = MCP_TOOL_CACHE.lock() {
                    map.insert(key, Vec::new());
                }
            }
        }
    }
    all
}

pub fn refresh_mcp_cache() {
    if let Ok(mut map) = MCP_TOOL_CACHE.lock() {
        map.clear();
    }
    if let Ok(mut errs) = MCP_ERROR_CACHE.lock() {
        errs.clear();
    }
}

pub fn mcp_status_summary(root: Option<&Path>, refresh: bool) -> String {
    if refresh {
        refresh_mcp_cache();
    }
    let servers = configured_mcp_servers_for_root(root);
    if servers.is_empty() {
        return "No MCP servers configured. Set NIOCM_MCP_URL or add ~/.nio/mcp.json or .nio/mcp.json.".to_string();
    }
    let tools = cached_mcp_tools();
    let errs = MCP_ERROR_CACHE
        .lock()
        .map(|m| m.clone())
        .unwrap_or_default();
    let mut lines = Vec::new();
    for srv in &servers {
        let kind = if srv.is_stdio() {
            format!(
                "stdio: {} {}",
                srv.command.as_deref().unwrap_or(""),
                srv.args.join(" ")
            )
            .trim()
            .to_string()
        } else {
            format!("http: {}", srv.url)
        };
        let key = srv.cache_key();
        let prefix = format!("mcp__{}__", srv.name);
        let srv_tools: Vec<&str> = tools
            .iter()
            .filter(|t| t.qualified_name.starts_with(&prefix))
            .map(|t| t.remote_name.as_str())
            .collect();
        if let Some(err) = errs.get(&key) {
            lines.push(format!("- {} ({kind}) -> error: {err}", srv.name));
        } else {
            lines.push(format!(
                "- {} ({kind}) -> {} tool(s){}",
                srv.name,
                srv_tools.len(),
                if srv_tools.is_empty() {
                    String::new()
                } else {
                    format!(": {}", srv_tools.join(", "))
                }
            ));
        }
    }
    lines.join("\n")
}

pub fn find_mcp_tool(qualified_name: &str) -> Option<DiscoveredMcpTool> {
    cached_mcp_tools()
        .into_iter()
        .find(|t| t.qualified_name == qualified_name)
}

pub async fn call_mcp_tool(tool: &DiscoveredMcpTool, arguments: Value) -> Result<String, String> {
    let resp = match &tool.transport {
        McpTransport::Http { url, token } => {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(60))
                .build()
                .map_err(|e| e.to_string())?;
            let (_, resp) = post_mcp(
                &client,
                url,
                token.as_deref(),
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
            resp
        }
        McpTransport::Stdio { command, args, env } => {
            let cmd = command.clone();
            let args = args.clone();
            let env = env.clone();
            let remote_name = tool.remote_name.clone();
            tokio::task::spawn_blocking(move || {
                stdio_mcp_request(
                    &cmd,
                    &args,
                    &env,
                    "tools/call",
                    json!({
                        "name": remote_name,
                        "arguments": arguments
                    }),
                )
            })
            .await
            .map_err(|e| format!("stdio MCP task failed: {e}"))??
        }
    };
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

        let sse =
            "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"ok\":true}}\n\n";
        let v2 = parse_mcp_jsonrpc_body(sse).unwrap();
        assert_eq!(v2["result"]["ok"], true);
    }

    #[test]
    fn parses_both_array_and_mcp_servers_object_configs() {
        let array_cfg = br#"[{"name":"niocm","url":"http://127.0.0.1:4100/mcp"}]"#;
        let parsed_arr = parse_mcp_config_bytes(array_cfg);
        assert_eq!(parsed_arr.len(), 1);
        assert_eq!(parsed_arr[0].name, "niocm");
        assert!(!parsed_arr[0].is_stdio());

        let obj_cfg = br#"{"mcpServers":{"gh":{"command":"npx","args":["-y","@modelcontextprotocol/server-github"]}}}"#;
        let parsed_obj = parse_mcp_config_bytes(obj_cfg);
        assert_eq!(parsed_obj.len(), 1);
        assert_eq!(parsed_obj[0].name, "gh");
        assert!(parsed_obj[0].is_stdio());
        assert_eq!(parsed_obj[0].args.len(), 2);
    }
}
