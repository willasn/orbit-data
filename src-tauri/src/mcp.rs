//! 内置 MCP 服务：以 Streamable HTTP（JSON-RPC 2.0）对外暴露连接与查询能力。
//!
//! 仅监听 127.0.0.1，所有请求需携带 `Authorization: Bearer <token>`。

use crate::config::{AppConfig, ConfigStore, Connection};
use crate::db;
use axum::{
    body::Bytes,
    extract::State,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Router,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

const DEFAULT_PORT: u16 = 8787;
const MAX_PORT_PROBES: u32 = 100;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 64 位十六进制随机 Token（两个 UUID v4）
fn new_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

#[derive(Serialize, Clone)]
pub struct McpStatus {
    pub running: bool,
    pub port: u16,
    pub url: String,
    pub token: String,
    pub read_only: bool,
    pub started_at: Option<u64>,
    /// 端口被占用时自动轮换前的原端口
    pub rotated_from: Option<u16>,
}

struct Running {
    port: u16,
    started_at: u64,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    join: tokio::task::JoinHandle<()>,
}

/// MCP 服务运行时句柄（保存在 Tauri 状态中）
#[derive(Clone, Default)]
pub struct McpRuntime {
    inner: Arc<Mutex<Option<Running>>>,
}

impl McpRuntime {
    fn running_port(&self) -> Option<u16> {
        self.inner.lock().unwrap().as_ref().map(|r| r.port)
    }
}

fn make_status(config: &ConfigStore, runtime: &McpRuntime, rotated_from: Option<u16>) -> McpStatus {
    let cfg = config.read().unwrap_or_default();
    let running = runtime
        .inner
        .lock()
        .unwrap()
        .as_ref()
        .map(|r| (r.port, r.started_at));
    let port = running.map(|(p, _)| p).unwrap_or(cfg.mcp.port);
    McpStatus {
        running: running.is_some(),
        port,
        url: format!("http://127.0.0.1:{port}/mcp"),
        token: cfg.mcp.token,
        read_only: cfg.mcp.read_only,
        started_at: running.map(|(_, t)| t),
        rotated_from,
    }
}

/// 优先使用配置端口；被占用时向后轮换，全部失败则交给系统分配临时端口。
async fn bind_with_rotation(
    preferred: u16,
) -> Result<(tokio::net::TcpListener, u16, Option<u16>), String> {
    let start = if preferred == 0 {
        DEFAULT_PORT
    } else {
        preferred
    };
    let mut last_err = String::new();
    for offset in 0..=MAX_PORT_PROBES {
        let candidate = start as u32 + offset;
        if candidate > u16::MAX as u32 {
            break;
        }
        match tokio::net::TcpListener::bind(("127.0.0.1", candidate as u16)).await {
            Ok(listener) => {
                let port = candidate as u16;
                let rotated = if port != preferred {
                    Some(preferred)
                } else {
                    None
                };
                return Ok((listener, port, rotated));
            }
            Err(e) => last_err = e.to_string(),
        }
    }
    match tokio::net::TcpListener::bind(("127.0.0.1", 0)).await {
        Ok(listener) => {
            let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
            Ok((listener, port, Some(preferred)))
        }
        Err(e) => Err(format!(
            "端口 {preferred} 被占用（{last_err}），自动分配端口也失败：{e}"
        )),
    }
}

/// 启动服务；已在运行时直接返回当前状态。
pub async fn start(config: ConfigStore, runtime: McpRuntime) -> Result<McpStatus, String> {
    if runtime.running_port().is_some() {
        return Ok(make_status(&config, &runtime, None));
    }
    let mut cfg = config.read()?;
    let mut dirty = false;
    if cfg.mcp.token.trim().is_empty() {
        cfg.mcp.token = new_token();
        dirty = true;
    }
    let preferred = if cfg.mcp.port == 0 {
        DEFAULT_PORT
    } else {
        cfg.mcp.port
    };
    let (listener, port, rotated_from) = bind_with_rotation(preferred).await?;
    if cfg.mcp.port != port {
        cfg.mcp.port = port;
        dirty = true;
    }
    if dirty {
        config.write(&cfg)?;
    }

    let app = router(ServerState {
        config: config.clone(),
    });
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let started_at = now_ms();
    let join = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await;
    });
    *runtime.inner.lock().unwrap() = Some(Running {
        port,
        started_at,
        shutdown: Some(tx),
        join,
    });
    Ok(make_status(&config, &runtime, rotated_from))
}

async fn shutdown(runtime: &McpRuntime) {
    let (tx, join) = {
        let mut guard = runtime.inner.lock().unwrap();
        match guard.take() {
            Some(mut r) => (r.shutdown.take(), Some(r.join)),
            None => (None, None),
        }
    };
    if let Some(tx) = tx {
        let _ = tx.send(());
    }
    if let Some(join) = join {
        let _ = join.await;
    }
}

/// 配置被整体替换后按最新配置重启；服务未运行时不做任何事
pub async fn restart(config: ConfigStore, runtime: McpRuntime) -> Result<(), String> {
    if runtime.running_port().is_none() {
        return Ok(());
    }
    shutdown(&runtime).await;
    start(config, runtime).await.map(|_| ())
}

/// 应用启动时按上次运行状态自动拉起服务
pub async fn autostart(config: ConfigStore, runtime: McpRuntime) {
    if config.read().map(|c| c.mcp.enabled).unwrap_or(false) {
        let _ = start(config, runtime).await;
    }
}

#[tauri::command]
pub fn mcp_status(
    state: tauri::State<'_, ConfigStore>,
    runtime: tauri::State<'_, McpRuntime>,
) -> Result<McpStatus, String> {
    // 首次打开设置页即生成 Token，保证「一键复制配置」拿到可用凭据
    let mut cfg = state.read()?;
    if cfg.mcp.token.trim().is_empty() {
        cfg.mcp.token = new_token();
        state.write(&cfg)?;
    }
    Ok(make_status(&state, &runtime, None))
}

#[tauri::command]
pub async fn mcp_start(
    state: tauri::State<'_, ConfigStore>,
    runtime: tauri::State<'_, McpRuntime>,
) -> Result<McpStatus, String> {
    let status = start(state.inner().clone(), runtime.inner().clone()).await?;
    let mut cfg = state.read()?;
    if !cfg.mcp.enabled {
        cfg.mcp.enabled = true;
        state.write(&cfg)?;
    }
    Ok(status)
}

#[tauri::command]
pub async fn mcp_stop(
    state: tauri::State<'_, ConfigStore>,
    runtime: tauri::State<'_, McpRuntime>,
) -> Result<McpStatus, String> {
    shutdown(&runtime).await;
    let mut cfg = state.read()?;
    if cfg.mcp.enabled {
        cfg.mcp.enabled = false;
        state.write(&cfg)?;
    }
    Ok(make_status(&state, &runtime, None))
}

/// 修改端口 / 只读模式；端口变化且服务运行中时自动重启（遇到占用会轮换）。
#[tauri::command]
pub async fn mcp_update_settings(
    state: tauri::State<'_, ConfigStore>,
    runtime: tauri::State<'_, McpRuntime>,
    port: Option<u16>,
    read_only: Option<bool>,
) -> Result<McpStatus, String> {
    let mut cfg = state.read()?;
    let mut port_changed = false;
    if let Some(p) = port {
        if p == 0 {
            return Err("端口必须在 1-65535 之间".into());
        }
        if p != cfg.mcp.port {
            cfg.mcp.port = p;
            port_changed = true;
        }
    }
    if let Some(ro) = read_only {
        cfg.mcp.read_only = ro;
    }
    let running = runtime.running_port().is_some();
    // 服务未运行时也先探测端口占用，直接落到可用端口
    if port_changed && !running {
        if let Ok((probe, actual, rotated)) = bind_with_rotation(cfg.mcp.port).await {
            drop(probe);
            cfg.mcp.port = actual;
            state.write(&cfg)?;
            return Ok(make_status(&state, &runtime, rotated));
        }
    }
    state.write(&cfg)?;
    if running && port_changed {
        shutdown(&runtime).await;
        return start(state.inner().clone(), runtime.inner().clone()).await;
    }
    Ok(make_status(&state, &runtime, None))
}

/// 一键更换 Token；服务无需重启（每个请求都会读取最新配置）。
#[tauri::command]
pub async fn mcp_regenerate_token(
    state: tauri::State<'_, ConfigStore>,
    runtime: tauri::State<'_, McpRuntime>,
) -> Result<McpStatus, String> {
    let mut cfg = state.read()?;
    cfg.mcp.token = new_token();
    state.write(&cfg)?;
    Ok(make_status(&state, &runtime, None))
}

#[derive(Clone)]
struct ServerState {
    config: ConfigStore,
}

fn router(state: ServerState) -> Router {
    Router::new()
        .route("/mcp", post(mcp_post).get(mcp_get))
        .route("/health", get(health))
        .fallback(not_found)
        .with_state(state)
}

fn json_response(status: StatusCode, body: Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        body.to_string(),
    )
        .into_response()
}

fn rpc_result(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// 防 DNS rebinding：浏览器页面携带的 Origin 必须是本机来源
fn origin_allowed(headers: &HeaderMap) -> bool {
    let origin = match headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        Some(v) => v,
        None => return true,
    };
    let host = origin.split("://").nth(1).unwrap_or(origin);
    let host = host.split('/').next().unwrap_or(host);
    let hostname = host.rsplit_once(':').map(|(h, _)| h).unwrap_or(host);
    matches!(
        hostname,
        "localhost" | "127.0.0.1" | "[::1]" | "tauri.localhost"
    )
}

fn authorized(config: &ConfigStore, headers: &HeaderMap) -> bool {
    let token = match config.read() {
        Ok(c) => c.mcp.token,
        Err(_) => return false,
    };
    if token.is_empty() {
        return false;
    }
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let bearer = bearer
        .strip_prefix("Bearer ")
        .or_else(|| bearer.strip_prefix("bearer "))
        .unwrap_or("")
        .trim();
    let given = match headers.get("x-orbit-token").and_then(|v| v.to_str().ok()) {
        Some(v) if !v.trim().is_empty() => v.trim(),
        _ => bearer,
    };
    if given.len() != token.len() {
        return false;
    }
    given
        .bytes()
        .zip(token.bytes())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

async fn health() -> Response {
    json_response(
        StatusCode::OK,
        json!({ "ok": true, "name": "orbit-data", "version": env!("CARGO_PKG_VERSION") }),
    )
}

async fn not_found() -> Response {
    json_response(StatusCode::NOT_FOUND, json!({ "error": "not found" }))
}

/// 仅提供 Streamable HTTP（POST）；GET 用于兼容探测，明确拒绝 SSE。
async fn mcp_get() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [
            (header::ALLOW, "POST"),
            (header::CONTENT_TYPE, "application/json; charset=utf-8"),
        ],
        json!({ "error": "该 MCP 服务使用 Streamable HTTP，请以 POST 方式调用 /mcp" }).to_string(),
    )
        .into_response()
}

async fn mcp_post(State(state): State<ServerState>, headers: HeaderMap, body: Bytes) -> Response {
    if !origin_allowed(&headers) {
        return json_response(
            StatusCode::FORBIDDEN,
            rpc_error(Value::Null, -32000, "Origin 不被允许"),
        );
    }
    if !authorized(&state.config, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            [
                (header::CONTENT_TYPE, "application/json; charset=utf-8"),
                (header::WWW_AUTHENTICATE, "Bearer"),
            ],
            rpc_error(
                Value::Null,
                -32001,
                "未授权：请携带 Authorization: Bearer <token>",
            )
            .to_string(),
        )
            .into_response();
    }
    let payload: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                rpc_error(Value::Null, -32700, &format!("JSON 解析失败: {e}")),
            )
        }
    };
    match payload {
        Value::Array(items) => {
            let mut responses = Vec::new();
            for item in items {
                if let Some(v) = handle_rpc(&state, item).await {
                    responses.push(v);
                }
            }
            if responses.is_empty() {
                StatusCode::ACCEPTED.into_response()
            } else {
                json_response(StatusCode::OK, Value::Array(responses))
            }
        }
        other => match handle_rpc(&state, other).await {
            Some(v) => json_response(StatusCode::OK, v),
            None => StatusCode::ACCEPTED.into_response(),
        },
    }
}

async fn handle_rpc(state: &ServerState, req: Value) -> Option<Value> {
    let obj = match req.as_object() {
        Some(o) => o,
        None => return Some(rpc_error(Value::Null, -32600, "无效的 JSON-RPC 请求")),
    };
    let id = obj.get("id").cloned();
    let method = match obj.get("method").and_then(|m| m.as_str()) {
        Some(m) => m,
        None => return Some(rpc_error(id.unwrap_or(Value::Null), -32600, "缺少 method")),
    };
    let params = obj.get("params").cloned().unwrap_or(Value::Null);
    let notification = id.is_none();
    let outcome: Result<Value, (i64, String)> = match method {
        "initialize" => Ok(initialize_result(&params)),
        "notifications/initialized" | "notifications/cancelled" => Ok(Value::Null),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tools() })),
        "tools/call" => call_tool(state, &params).await,
        "resources/list" => Ok(json!({ "resources": [] })),
        "resources/templates/list" => Ok(json!({ "resourceTemplates": [] })),
        "prompts/list" => Ok(json!({ "prompts": [] })),
        _ => Err((-32601, format!("未知方法: {method}"))),
    };
    if notification {
        return None;
    }
    let id = id.unwrap_or(Value::Null);
    Some(match outcome {
        Ok(result) => rpc_result(id, result),
        Err((code, message)) => rpc_error(id, code, &message),
    })
}

fn initialize_result(params: &Value) -> Value {
    let requested = params
        .get("protocolVersion")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let version = match requested {
        "2024-11-05" | "2025-03-26" | "2025-06-18" | "2025-11-25" => requested,
        _ => "2025-06-18",
    };
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": {
            "name": "orbit-data",
            "title": "OrbitData",
            "version": env!("CARGO_PKG_VERSION")
        },
        "instructions": "OrbitData MCP 服务：可列出软件内已保存的数据库连接、查看库表结构与列信息、执行 SQL / Redis 命令，也可以通过 create_connection 调用软件自身的连接能力新建连接。涉及写操作时请先确认用户意图。"
    })
}

fn tools() -> Value {
    json!([
        {
            "name": "list_connections",
            "description": "列出 OrbitData 中已保存的数据库连接（不含密码），返回 id、名称、类型、主机、端口、默认库与分组。后续工具用其中的 id 作为 connection_id。",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "test_connection",
            "description": "对已保存的连接做一次连通性测试。",
            "inputSchema": {
                "type": "object",
                "properties": { "connection_id": { "type": "string", "description": "连接 id" } },
                "required": ["connection_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "create_connection",
            "description": "通过 OrbitData 自身的连接能力创建并保存一个新连接（创建前先做连通性测试）。SQLite 的 database 填文件绝对路径；Kafka / MQTT / OSS 等高级参数请到软件设置中补充。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "db_type": { "type": "string", "description": "mysql | postgres | sqlserver | clickhouse | influxdb3 | prometheus | redis | elasticsearch | milvus | mongodb | neo4j | sqlite | kafka | mqtt | aliyun_oss | s3 | rustfs" },
                    "host": { "type": "string" },
                    "port": { "type": "integer", "minimum": 1, "maximum": 65535 },
                    "username": { "type": "string" },
                    "password": { "type": "string" },
                    "database": { "type": "string", "description": "默认数据库；SQLite 为文件绝对路径" },
                    "tls": { "type": "boolean" },
                    "tls_skip_verify": { "type": "boolean" }
                },
                "required": ["name", "db_type"],
                "additionalProperties": false
            }
        },
        {
            "name": "list_databases",
            "description": "列出连接下的数据库（对象存储返回 Bucket，Redis 返回逻辑库）。",
            "inputSchema": {
                "type": "object",
                "properties": { "connection_id": { "type": "string" } },
                "required": ["connection_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "list_tables",
            "description": "列出指定库中的表 / 集合 / Topic / 键等对象。database 可留空使用连接默认库。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "connection_id": { "type": "string" },
                    "database": { "type": "string" }
                },
                "required": ["connection_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "list_columns",
            "description": "查看表 / 集合 / 索引的列结构与备注。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "connection_id": { "type": "string" },
                    "database": { "type": "string" },
                    "table": { "type": "string" }
                },
                "required": ["connection_id", "table"],
                "additionalProperties": false
            }
        },
        {
            "name": "run_query",
            "description": "执行 SQL 或各数据库的查询语言（MongoDB / Milvus / Elasticsearch / Cypher / PromQL 传对应请求体）。既可用于读取，也可执行写入；只读模式开启时仅允许查询语句。结果以 JSON 返回（columns / rows / row_count / duration_ms）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "connection_id": { "type": "string" },
                    "sql": { "type": "string", "description": "SQL 或该数据源的查询请求" },
                    "database": { "type": "string", "description": "留空使用连接默认库" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 1000, "description": "返回行数上限，默认 200" }
                },
                "required": ["connection_id", "sql"],
                "additionalProperties": false
            }
        },
        {
            "name": "redis_command",
            "description": "在 Redis 连接上执行命令（args 为字符串数组，例如 [\"GET\",\"key\"]）。只读模式下仅允许读命令。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "connection_id": { "type": "string" },
                    "args": { "type": "array", "items": { "type": "string" } }
                },
                "required": ["connection_id", "args"],
                "additionalProperties": false
            }
        }
    ])
}

fn known_tool(name: &str) -> bool {
    matches!(
        name,
        "list_connections"
            | "test_connection"
            | "create_connection"
            | "list_databases"
            | "list_tables"
            | "list_columns"
            | "run_query"
            | "redis_command"
    )
}

async fn call_tool(state: &ServerState, params: &Value) -> Result<Value, (i64, String)> {
    let name = params
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or((-32602, "缺少工具名 name".to_string()))?;
    if !known_tool(name) {
        return Err((-32602, format!("未知工具: {name}")));
    }
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let outcome = run_tool(state, name, &args).await;
    Ok(match outcome {
        Ok(text) => json!({ "content": [{ "type": "text", "text": text }] }),
        Err(e) => json!({
            "content": [{ "type": "text", "text": format!("执行失败: {e}") }],
            "isError": true
        }),
    })
}

fn req_str(args: &Value, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("缺少参数 {key}"))
}

fn opt_str(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

fn opt_bool(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(|v| v.as_bool())
}

fn conn_by_id(cfg: &AppConfig, args: &Value) -> Result<Connection, String> {
    let id = req_str(args, "connection_id")?;
    cfg.connections
        .iter()
        .find(|c| c.id == id)
        .cloned()
        .ok_or_else(|| format!("连接不存在: {id}（可先调用 list_connections 查看）"))
}

fn default_port(db_type: &str) -> u16 {
    match db_type {
        "mysql" => 3306,
        "postgres" => 5432,
        "sqlserver" => 1433,
        "clickhouse" => 8123,
        "influxdb3" => 8181,
        "prometheus" => 9090,
        "redis" => 6379,
        "elasticsearch" => 9200,
        "milvus" => 19530,
        "mongodb" => 27017,
        "neo4j" => 7474,
        "kafka" => 9092,
        "mqtt" => 1883,
        "aliyun_oss" | "s3" => 443,
        "rustfs" => 9000,
        _ => 0,
    }
}

/// 去掉前导注释 / 括号后取首关键字
fn first_keyword(sql: &str) -> String {
    let mut rest = sql.trim_start();
    loop {
        if let Some(r) = rest.strip_prefix("--") {
            rest = r
                .split_once('\n')
                .map(|(_, b)| b)
                .unwrap_or("")
                .trim_start();
        } else if let Some(r) = rest.strip_prefix('#') {
            rest = r
                .split_once('\n')
                .map(|(_, b)| b)
                .unwrap_or("")
                .trim_start();
        } else if let Some(r) = rest.strip_prefix("/*") {
            rest = r
                .split_once("*/")
                .map(|(_, b)| b)
                .unwrap_or("")
                .trim_start();
        } else {
            break;
        }
    }
    rest.trim_start_matches('(')
        .trim_start()
        .split(|c: char| c.is_whitespace() || c == '(' || c == ';')
        .next()
        .unwrap_or("")
        .to_ascii_uppercase()
}

fn ensure_read_only_sql(conn: &Connection, sql: &str) -> Result<(), String> {
    // PromQL 本身只读，没有可执行的写入 / DDL
    if conn.db_type == "prometheus" {
        return Ok(());
    }
    const SQL_TYPES: &[&str] = &[
        "mysql",
        "postgres",
        "sqlserver",
        "clickhouse",
        "sqlite",
        "influxdb3",
    ];
    if !SQL_TYPES.contains(&conn.db_type.as_str()) {
        return Err(
            "只读模式仅允许在 SQL 数据库上执行查询；如需其他操作请先在设置中关闭只读".into(),
        );
    }
    const ALLOWED: &[&str] = &[
        "SELECT", "SHOW", "DESCRIBE", "DESC", "EXPLAIN", "WITH", "VALUES", "TABLE", "PRAGMA", "USE",
    ];
    let keyword = first_keyword(sql);
    if ALLOWED.contains(&keyword.as_str()) {
        Ok(())
    } else {
        Err(format!("只读模式下禁止执行 {keyword} 语句"))
    }
}

async fn run_tool(state: &ServerState, name: &str, args: &Value) -> Result<String, String> {
    let cfg = state.config.read()?;
    match name {
        "list_connections" => {
            let list: Vec<Value> = cfg
                .connections
                .iter()
                .map(|c| {
                    json!({
                        "id": c.id,
                        "name": c.name,
                        "db_type": c.db_type,
                        "host": c.host,
                        "port": c.port,
                        "database": c.database,
                        "group": c.group
                    })
                })
                .collect();
            Ok(pretty(json!({ "connections": list })))
        }
        "test_connection" => {
            let conn = conn_by_id(&cfg, args)?;
            let detail = db::test_connection(&conn).await?;
            Ok(format!("连接「{}」可用：{detail}", conn.name))
        }
        "create_connection" => create_connection(state, args).await,
        "list_databases" => {
            let conn = conn_by_id(&cfg, args)?;
            let databases = db::list_databases(&conn).await?;
            Ok(pretty(json!({ "databases": databases })))
        }
        "list_tables" => {
            let conn = conn_by_id(&cfg, args)?;
            let database = opt_str(args, "database").unwrap_or_default();
            let tables = db::list_tables(&conn, &database).await?;
            Ok(pretty(json!({ "tables": tables })))
        }
        "list_columns" => {
            let conn = conn_by_id(&cfg, args)?;
            let database = opt_str(args, "database").unwrap_or_default();
            let table = req_str(args, "table")?;
            let columns = db::list_columns(&conn, &database, &table).await?;
            Ok(pretty(json!({ "columns": columns })))
        }
        "run_query" => {
            let conn = conn_by_id(&cfg, args)?;
            let sql = req_str(args, "sql")?;
            let database = opt_str(args, "database").unwrap_or_else(|| conn.database.clone());
            let limit = args
                .get("limit")
                .and_then(|v| v.as_u64())
                .unwrap_or(200)
                .clamp(1, 1000) as usize;
            if cfg.mcp.read_only {
                ensure_read_only_sql(&conn, &sql)?;
            }
            let result = db::run_query(&conn, &database, &sql, limit).await?;
            Ok(pretty(json!({
                "columns": result.columns,
                "rows": result.rows,
                "row_count": result.row_count,
                "duration_ms": result.duration_ms
            })))
        }
        "redis_command" => {
            let conn = conn_by_id(&cfg, args)?;
            if conn.db_type != "redis" {
                return Err(format!(
                    "该连接类型是 {}，redis_command 仅适用于 Redis",
                    conn.db_type
                ));
            }
            let list = args
                .get("args")
                .and_then(|v| v.as_array())
                .ok_or("缺少参数 args（字符串数组）")?;
            let mut cmd: Vec<String> = Vec::with_capacity(list.len());
            for item in list {
                match item.as_str() {
                    Some(s) => cmd.push(s.to_string()),
                    None => return Err("args 必须是字符串数组".into()),
                }
            }
            if cmd.is_empty() {
                return Err("args 不能为空".into());
            }
            if cfg.mcp.read_only {
                const READ_ONLY: &[&str] = &[
                    "GET",
                    "MGET",
                    "HGET",
                    "HMGET",
                    "HGETALL",
                    "HKEYS",
                    "HVALS",
                    "HLEN",
                    "HEXISTS",
                    "LRANGE",
                    "LLEN",
                    "LINDEX",
                    "SMEMBERS",
                    "SISMEMBER",
                    "SCARD",
                    "SRANDMEMBER",
                    "ZRANGE",
                    "ZREVRANGE",
                    "ZRANGEBYSCORE",
                    "ZSCORE",
                    "ZCARD",
                    "ZCOUNT",
                    "KEYS",
                    "SCAN",
                    "TYPE",
                    "TTL",
                    "PTTL",
                    "EXISTS",
                    "DBSIZE",
                    "INFO",
                    "PING",
                    "ECHO",
                    "STRLEN",
                    "GETRANGE",
                    "XRANGE",
                    "XREVRANGE",
                    "XLEN",
                    "XINFO",
                    "MEMORY",
                    "OBJECT",
                    "COMMAND",
                    "TIME",
                    "RANDOMKEY",
                    "DUMP",
                ];
                let verb = cmd[0].to_ascii_uppercase();
                if !READ_ONLY.contains(&verb.as_str()) {
                    return Err(format!("只读模式下禁止执行 {verb} 命令"));
                }
            }
            db::redis::command(&conn, &cmd).await
        }
        other => Err(format!("未知工具: {other}")),
    }
}

async fn create_connection(state: &ServerState, args: &Value) -> Result<String, String> {
    let name = req_str(args, "name")?;
    let db_type = req_str(args, "db_type")?;
    let port = match args.get("port").and_then(|v| v.as_u64()) {
        Some(p) if (1..=65535).contains(&p) => p as u16,
        Some(_) => return Err("端口必须在 1-65535 之间".into()),
        None => default_port(&db_type),
    };
    let conn = Connection {
        id: String::new(),
        name,
        db_type,
        host: opt_str(args, "host").unwrap_or_default(),
        port,
        username: opt_str(args, "username").unwrap_or_default(),
        password: opt_str(args, "password").unwrap_or_default(),
        database: opt_str(args, "database").unwrap_or_default(),
        color: String::new(),
        group: String::new(),
        kafka: None,
        mqtt: None,
        oss: None,
        clickhouse: None,
        tls: opt_bool(args, "tls"),
        tls_skip_verify: opt_bool(args, "tls_skip_verify").unwrap_or(false),
    };
    let detail = db::test_connection(&conn).await?;
    let mut cfg = state.config.read()?;
    let mut saved = conn;
    saved.id = format!("conn-{}", crate::uuid_like());
    cfg.connections.push(saved.clone());
    state.config.write(&cfg)?;
    Ok(format!(
        "已创建连接「{}」（id: {}，{}:{}），测试通过：{detail}",
        saved.name, saved.id, saved.host, saved.port
    ))
}

fn pretty(value: Value) -> String {
    serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn(db_type: &str) -> Connection {
        Connection {
            db_type: db_type.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn extracts_first_keyword_ignoring_comments_and_parens() {
        assert_eq!(first_keyword("  select * from t"), "SELECT");
        assert_eq!(
            first_keyword("-- 注释\n  /* block */ (WITH x AS (SELECT 1) SELECT * FROM x)"),
            "WITH"
        );
        assert_eq!(first_keyword("/* a */ -- b\nDELETE FROM t"), "DELETE");
    }

    #[test]
    fn read_only_allows_queries_and_blocks_writes() {
        assert!(ensure_read_only_sql(&conn("mysql"), "SELECT 1").is_ok());
        assert!(
            ensure_read_only_sql(&conn("postgres"), "(WITH t AS (SELECT 1) SELECT * FROM t)")
                .is_ok()
        );
        assert!(ensure_read_only_sql(&conn("mysql"), "DELETE FROM t").is_err());
        assert!(ensure_read_only_sql(&conn("mongodb"), "{\"operation\":\"find\"}").is_err());
    }

    #[tokio::test]
    async fn http_roundtrip_auth_and_tools() {
        let dir = std::env::temp_dir().join(format!("orbit-mcp-test-{}", now_ms()));
        let store = ConfigStore::new(dir.clone());
        let probe = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let mut cfg = store.read().unwrap();
        cfg.mcp.token = "test-token".into();
        cfg.mcp.port = port;
        store.write(&cfg).unwrap();

        let runtime = McpRuntime::default();
        let status = start(store.clone(), runtime.clone()).await.unwrap();
        assert!(status.running);
        let url = format!("http://127.0.0.1:{}/mcp", status.port);
        let client = reqwest::Client::new();
        let call = |method: &str, id: Value| json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": {} });

        let resp = client
            .post(&url)
            .json(&call("initialize", json!(1)))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);

        let resp = client
            .post(&url)
            .bearer_auth("test-token")
            .json(&call("initialize", json!(1)))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["result"]["serverInfo"]["name"], "orbit-data");
        assert_eq!(body["result"]["protocolVersion"], "2025-06-18");

        let resp = client
            .post(&url)
            .bearer_auth("test-token")
            .json(&call("tools/list", json!(2)))
            .send()
            .await
            .unwrap();
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["result"]["tools"].as_array().unwrap().len(), 8);

        let resp = client
            .post(&url)
            .bearer_auth("test-token")
            .json(&json!({
                "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": { "name": "list_connections", "arguments": {} }
            }))
            .send()
            .await
            .unwrap();
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["result"]["content"][0]["type"], "text");
        assert!(body["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("connections"));

        // 注册临时 SQLite 连接并通过 MCP 工具实际执行查询
        let db_path = dir.join("test.db");
        let sqlite = rusqlite::Connection::open(&db_path).unwrap();
        sqlite
            .execute_batch(
                "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT);
                 INSERT INTO t (name) VALUES ('orbit');",
            )
            .unwrap();
        drop(sqlite);
        let mut cfg = store.read().unwrap();
        cfg.connections.push(Connection {
            id: "conn-sqlite".into(),
            name: "本地测试".into(),
            db_type: "sqlite".into(),
            database: db_path.to_string_lossy().to_string(),
            ..Default::default()
        });
        store.write(&cfg).unwrap();

        let resp = client
            .post(&url)
            .bearer_auth("test-token")
            .json(&json!({
                "jsonrpc": "2.0", "id": 4, "method": "tools/call",
                "params": {
                    "name": "run_query",
                    "arguments": {
                        "connection_id": "conn-sqlite",
                        "sql": "SELECT name FROM t"
                    }
                }
            }))
            .send()
            .await
            .unwrap();
        let body: Value = resp.json().await.unwrap();
        let text = body["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("\"orbit\""), "查询结果应包含数据: {text}");
        assert!(body["result"]["isError"].is_null());

        let resp = client
            .post(&url)
            .bearer_auth("test-token")
            .json(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 202);

        let resp = client.get(&url).send().await.unwrap();
        assert_eq!(resp.status(), 405);

        shutdown(&runtime).await;
        assert!(!make_status(&store, &runtime, None).running);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn exposes_expected_tools() {
        let list = tools();
        let tools = list.as_array().expect("tools 数组");
        assert_eq!(tools.len(), 8);
        for name in [
            "list_connections",
            "test_connection",
            "create_connection",
            "list_databases",
            "list_tables",
            "list_columns",
            "run_query",
            "redis_command",
        ] {
            assert!(known_tool(name));
            assert!(tools
                .iter()
                .any(|t| t.get("name").and_then(|v| v.as_str()) == Some(name)));
        }
        assert!(!known_tool("drop_everything"));
    }
}
