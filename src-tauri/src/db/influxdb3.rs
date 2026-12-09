use super::{ColumnInfo, QueryResult, TableInfo};
use crate::config::Connection;
use reqwest::{Client, StatusCode, Url};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::time::{Duration, Instant};

const META_TIMEOUT: Duration = Duration::from_secs(15);
const QUERY_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_ERROR_CHARS: usize = 2000;
/// JS Number 可精确表示的最大整数；超出后转字符串，避免前端精度丢失
const MAX_SAFE_INT: i128 = 9_007_199_254_740_991;

fn scheme(c: &Connection) -> &str {
    // InfluxDB 3 Core 默认 8181 明文；仅在显式开启 TLS 时使用 https
    if c.tls == Some(true) {
        "https"
    } else {
        "http"
    }
}

fn base_url(c: &Connection) -> Result<Url, String> {
    let host = c.host.trim();
    if host.is_empty() {
        return Err("请填写 InfluxDB 3 主机地址".into());
    }
    let address = if host.contains("://") {
        host.to_owned()
    } else {
        format!("{}://{host}", scheme(c))
    };
    let mut url = Url::parse(&address).map_err(|_| "InfluxDB 3 主机地址无效".to_string())?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return Err(
            "InfluxDB 3 主机仅接受主机名或 http(s)://主机，不允许凭据、路径或查询参数".into(),
        );
    }
    if c.port == 0 {
        return Err("请填写 InfluxDB 3 HTTP 端口（默认 8181）".into());
    }
    url.set_port(Some(c.port))
        .map_err(|_| "InfluxDB 3 端口无效".to_string())?;
    Ok(url)
}

/// 优先使用密码字段保存 Token，便于复用通用连接表单；用户名仅作兜底
fn token(c: &Connection) -> Result<&str, String> {
    let value = if !c.password.trim().is_empty() {
        c.password.trim()
    } else {
        c.username.trim()
    };
    if value.is_empty() {
        return Err("请填写 InfluxDB 3 Token（以 apiv3_ 开头）".into());
    }
    Ok(value)
}

fn effective_db(c: &Connection, database: &str) -> String {
    let db = if database.trim().is_empty() {
        &c.database
    } else {
        database
    };
    db.trim().to_owned()
}

fn sql_string(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn truncate(text: &str, max_chars: usize) -> String {
    let mut out: String = text.chars().take(max_chars).collect();
    if text.chars().count() > max_chars {
        out.push('…');
    }
    out
}

fn client(c: &Connection, timeout: Duration) -> Result<Client, String> {
    Client::builder()
        .timeout(timeout)
        // 自签证书或证书未包含当前访问 IP / 域名时，可通过连接配置跳过校验
        .danger_accept_invalid_certs(c.tls_skip_verify)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| "无法创建 InfluxDB 3 HTTP 客户端".to_string())
}

fn status_error(status: StatusCode, body: &str) -> String {
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        return "InfluxDB 3 认证失败，请检查 Token（需以 apiv3_ 开头）".into();
    }
    let detail = body.trim();
    if detail.is_empty() {
        return format!("InfluxDB 3 请求失败（HTTP {}）", status.as_u16());
    }
    format!(
        "InfluxDB 3 返回错误（HTTP {}）：{}",
        status.as_u16(),
        truncate(detail, MAX_ERROR_CHARS)
    )
}

fn connect_error(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "InfluxDB 3 请求超时，请检查网络或缩小查询范围".into()
    } else if e.is_connect() {
        "无法连接 InfluxDB 3，请检查主机与 HTTP 端口（默认 8181）".into()
    } else {
        "InfluxDB 3 HTTP 请求失败".into()
    }
}

/// Line Protocol 的有效数据行数（忽略空行与 `#` 注释）
fn count_points(text: &str) -> usize {
    text.lines()
        .filter(|line| {
            let line = line.trim();
            !line.is_empty() && !line.starts_with('#')
        })
        .count()
}

/// 写入失败时优先解析服务端逐行错误，避免把整段 JSON 直接抛给用户
fn write_error(status: StatusCode, body: &str) -> String {
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        return "InfluxDB 3 认证失败，请检查 Token（需以 apiv3_ 开头）".into();
    }
    if let Ok(value) = serde_json::from_str::<Value>(body) {
        if let Some(items) = value.get("data").and_then(Value::as_array) {
            let details: Vec<String> = items
                .iter()
                .take(5)
                .filter_map(|item| {
                    let message = item.get("error_message").and_then(Value::as_str)?;
                    let line = item.get("line_number").and_then(Value::as_u64).unwrap_or(0);
                    let original = item
                        .get("original_line")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    Some(if original.is_empty() {
                        format!("第 {line} 行：{message}")
                    } else {
                        format!("第 {line} 行：{message}（{original}）")
                    })
                })
                .collect();
            if !details.is_empty() {
                return format!("Line Protocol 写入失败：{}", details.join("；"));
            }
        }
        if let Some(message) = value.get("error").and_then(Value::as_str) {
            return format!("Line Protocol 写入失败：{message}");
        }
    }
    let detail = body.trim();
    if detail.is_empty() {
        format!("Line Protocol 写入失败（HTTP {}）", status.as_u16())
    } else {
        format!(
            "Line Protocol 写入失败（HTTP {}）：{}",
            status.as_u16(),
            truncate(detail, MAX_ERROR_CHARS)
        )
    }
}

/// 执行 SQL（`/api/v3/query_sql`），SQL 放在 JSON 请求体，避免出现在访问日志的 URL 中
async fn query_raw(
    c: &Connection,
    database: &str,
    sql: &str,
    timeout: Duration,
) -> Result<String, String> {
    let url = base_url(c)?
        .join("api/v3/query_sql")
        .map_err(|_| "InfluxDB 3 请求地址无效".to_string())?;
    let payload = serde_json::json!({
        "q": sql,
        "db": database,
        "format": "json",
    });
    let response = client(c, timeout)?
        .post(url)
        .bearer_auth(token(c)?)
        .json(&payload)
        .send()
        .await
        .map_err(|e| connect_error(&e))?;

    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(status_error(status, &body));
    }
    Ok(body)
}

async fn get_text(c: &Connection, path: &str) -> Result<String, String> {
    let url = base_url(c)?
        .join(path)
        .map_err(|_| "InfluxDB 3 请求地址无效".to_string())?;
    let response = client(c, META_TIMEOUT)?
        .get(url)
        .bearer_auth(token(c)?)
        .send()
        .await
        .map_err(|e| connect_error(&e))?;

    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(status_error(status, &body));
    }
    Ok(body)
}

/// InfluxDB 3 的 JSON 结果是以列名为 key 的对象数组；空结果只返回 `[]`
fn parse_rows(body: &str) -> Result<Vec<Map<String, Value>>, String> {
    if body.trim().is_empty() {
        return Ok(Vec::new());
    }
    let value: Value =
        serde_json::from_str(body).map_err(|e| format!("InfluxDB 3 返回的 JSON 无效: {e}"))?;
    let Value::Array(items) = value else {
        return Err("InfluxDB 3 返回格式不是数组".into());
    };
    items
        .into_iter()
        .map(|item| match item {
            Value::Object(map) => Ok(map),
            _ => Err("InfluxDB 3 返回的行格式无效".to_string()),
        })
        .collect()
}

fn ordered_columns(rows: &[Map<String, Value>]) -> Vec<String> {
    let mut columns: Vec<String> = Vec::new();
    for row in rows {
        for key in row.keys() {
            if !columns.iter().any(|name| name == key) {
                columns.push(key.clone());
            }
        }
    }
    // 时序查询把 time 放在首列，符合 InfluxDB UI 的阅读习惯
    if let Some(pos) = columns.iter().position(|name| name == "time") {
        let time = columns.remove(pos);
        columns.insert(0, time);
    }
    columns
}

fn cell(value: Option<&Value>) -> Value {
    match value {
        None | Some(Value::Null) => Value::Null,
        Some(Value::String(text)) => Value::String(text.clone()),
        Some(Value::Number(number)) => {
            let big = number
                .as_i64()
                .map(|v| (v as i128).abs() > MAX_SAFE_INT)
                .unwrap_or(false)
                || number
                    .as_u64()
                    .map(|v| v as i128 > MAX_SAFE_INT)
                    .unwrap_or(false);
            if big {
                Value::String(number.to_string())
            } else {
                Value::Number(number.clone())
            }
        }
        Some(Value::Bool(flag)) => Value::Bool(*flag),
        Some(other) => Value::String(other.to_string()),
    }
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

async fn fetch_rows(
    c: &Connection,
    database: &str,
    sql: &str,
) -> Result<Vec<Map<String, Value>>, String> {
    let body = query_raw(c, database, sql, META_TIMEOUT).await?;
    parse_rows(&body)
}

fn parse_databases(body: &str) -> Result<Vec<String>, String> {
    if body.trim().is_empty() {
        return Ok(Vec::new());
    }
    let value: Value =
        serde_json::from_str(body).map_err(|e| format!("InfluxDB 3 返回的数据库列表无效: {e}"))?;
    let Value::Array(items) = value else {
        return Err("InfluxDB 3 返回的数据库列表格式无效".into());
    };
    let mut names = Vec::new();
    for item in items {
        let name = match &item {
            Value::String(text) => text.clone(),
            Value::Object(map) => map
                .values()
                .find_map(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            _ => String::new(),
        };
        if !name.is_empty() {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

/// 通过 `/api/v3/write_lp` 写入 Line Protocol；返回提交的数据行数（服务端不返回行数）
pub async fn write(
    c: &Connection,
    database: &str,
    lines: &str,
    precision: &str,
) -> Result<usize, String> {
    let db = effective_db(c, database);
    if db.is_empty() {
        return Err("请选择 InfluxDB 3 数据库".into());
    }
    let body = lines.trim();
    if body.is_empty() {
        return Err("请输入 Line Protocol 数据".into());
    }
    let points = count_points(body);
    if points == 0 {
        return Err("没有可写入的数据行（空行和 # 注释会被忽略）".into());
    }
    let precision = if precision.trim().is_empty() {
        "ns"
    } else {
        precision.trim()
    };
    let url = base_url(c)?
        .join("api/v3/write_lp")
        .map_err(|_| "InfluxDB 3 请求地址无效".to_string())?;
    let response = client(c, QUERY_TIMEOUT)?
        .post(url)
        .query(&[("db", db.as_str()), ("precision", precision)])
        .bearer_auth(token(c)?)
        .header(reqwest::header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(body.to_owned())
        .send()
        .await
        .map_err(|e| connect_error(&e))?;

    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(write_error(status, &body));
    }
    Ok(points)
}

pub async fn test(c: &Connection) -> Result<String, String> {
    let db = effective_db(c, "");
    let db = if db.is_empty() {
        "_internal".to_string()
    } else {
        db
    };
    let body = query_raw(c, &db, "SELECT 1 AS ok", META_TIMEOUT).await?;
    parse_rows(&body)?;
    Ok("InfluxDB 3 连接成功".into())
}

pub async fn list_databases(c: &Connection) -> Result<Vec<String>, String> {
    let body = get_text(c, "api/v3/configure/database?format=json").await?;
    parse_databases(&body)
}

pub async fn list_tables(c: &Connection, database: &str) -> Result<Vec<TableInfo>, String> {
    let db = effective_db(c, database);
    if db.is_empty() {
        return Err("请选择 InfluxDB 3 数据库".into());
    }
    let rows = fetch_rows(
        c,
        &db,
        "SELECT table_name, table_type FROM information_schema.tables \
         WHERE table_schema = 'iox' ORDER BY table_name",
    )
    .await?;
    Ok(rows
        .iter()
        .filter_map(|row| {
            let name = row.get("table_name").map(value_text).unwrap_or_default();
            if name.is_empty() {
                return None;
            }
            let table_type = row.get("table_type").map(value_text).unwrap_or_default();
            Some(TableInfo {
                name,
                table_type: if table_type.eq_ignore_ascii_case("VIEW") {
                    "view".into()
                } else {
                    "table".into()
                },
                comment: String::new(),
            })
        })
        .collect())
}

/// time / tag / field 角色：取自 system.influxdb_schema，用于列备注与主键标记
async fn schema_roles(c: &Connection, db: &str, table: &str) -> HashMap<String, String> {
    let sql = format!(
        "SELECT key, data_type FROM system.influxdb_schema WHERE measurement = {}",
        sql_string(table)
    );
    match fetch_rows(c, db, &sql).await {
        Ok(rows) => rows
            .iter()
            .filter_map(|row| {
                let key = row.get("key").map(value_text).unwrap_or_default();
                let role = row.get("data_type").map(value_text).unwrap_or_default();
                if key.is_empty() {
                    None
                } else {
                    Some((key, role))
                }
            })
            .collect(),
        // 旧版本没有 schema 视图时不影响列信息展示
        Err(_) => HashMap::new(),
    }
}

pub async fn list_columns(
    c: &Connection,
    database: &str,
    table: &str,
) -> Result<Vec<ColumnInfo>, String> {
    let db = effective_db(c, database);
    if db.is_empty() {
        return Err("请选择 InfluxDB 3 数据库".into());
    }
    let sql = format!(
        "SELECT column_name, data_type, is_nullable FROM information_schema.columns \
         WHERE table_schema = 'iox' AND table_name = {} ORDER BY ordinal_position",
        sql_string(table)
    );
    let rows = fetch_rows(c, &db, &sql).await?;
    let roles = schema_roles(c, &db, table).await;
    Ok(rows
        .iter()
        .filter_map(|row| {
            let name = row.get("column_name").map(value_text).unwrap_or_default();
            if name.is_empty() {
                return None;
            }
            let role = roles.get(&name).cloned().unwrap_or_default();
            Some(ColumnInfo {
                data_type: row.get("data_type").map(value_text).unwrap_or_default(),
                nullable: row
                    .get("is_nullable")
                    .map(value_text)
                    .map(|v| v.eq_ignore_ascii_case("YES"))
                    .unwrap_or(true),
                // time 是每个 series 的排序键，用通用 PK 标记展示
                key: if role == "time" {
                    "PRI".into()
                } else {
                    String::new()
                },
                comment: role,
                name,
            })
        })
        .collect())
}

pub async fn query(
    c: &Connection,
    database: &str,
    sql: &str,
    limit: usize,
) -> Result<QueryResult, String> {
    let sql = sql.trim();
    if sql.is_empty() {
        return Err("请输入要执行的 SQL".into());
    }
    let db = effective_db(c, database);
    if db.is_empty() {
        return Err("请先在工具栏选择 InfluxDB 3 数据库".into());
    }
    let started = Instant::now();
    let body = query_raw(c, &db, sql, QUERY_TIMEOUT).await?;
    let rows = parse_rows(&body)?;
    let columns = ordered_columns(&rows);
    let rows: Vec<Vec<Value>> = rows
        .iter()
        .take(limit)
        .map(|row| columns.iter().map(|name| cell(row.get(name))).collect())
        .collect();
    Ok(QueryResult {
        columns,
        row_count: rows.len(),
        rows,
        duration_ms: started.elapsed().as_millis() as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn conn(port: u16, tls: Option<bool>) -> Connection {
        Connection {
            db_type: "influxdb3".into(),
            host: "127.0.0.1".into(),
            port,
            username: String::new(),
            password: "apiv3_test".into(),
            database: "orbit_test".into(),
            tls,
            ..Default::default()
        }
    }

    #[test]
    fn builds_http_url_and_respects_tls() {
        let url = base_url(&conn(8181, None)).unwrap();
        assert_eq!(url.as_str(), "http://127.0.0.1:8181/");
        let url = base_url(&conn(8181, Some(true))).unwrap();
        assert_eq!(url.as_str(), "https://127.0.0.1:8181/");
        let mut c = conn(8181, None);
        c.host = "https://influx.example.com".into();
        // host 中显式带协议时以 host 为准
        let url = base_url(&c).unwrap();
        assert_eq!(url.as_str(), "https://influx.example.com:8181/");
    }

    #[test]
    fn rejects_invalid_hosts_and_port() {
        let mut c = conn(8181, None);
        c.host = "http://user:pass@127.0.0.1".into();
        assert!(base_url(&c).is_err());
        c.host = "http://127.0.0.1/dashboard".into();
        assert!(base_url(&c).is_err());
        assert!(base_url(&conn(0, None)).is_err());
    }

    #[test]
    fn token_prefers_password_then_username() {
        let mut c = conn(8181, None);
        assert_eq!(token(&c).unwrap(), "apiv3_test");
        c.password = "  ".into();
        c.username = " apiv3_from_user ".into();
        assert_eq!(token(&c).unwrap(), "apiv3_from_user");
        c.username = String::new();
        assert!(token(&c).is_err());
    }

    #[test]
    fn parses_rows_and_orders_time_first() {
        let body = r#"[{"host":"alpha","temp":21.5,"time":"2023-11-14T22:13:20"},
            {"host":"beta","temp":23.1,"time":"2023-11-14T22:13:21","online":true}]"#;
        let rows = parse_rows(body).unwrap();
        assert_eq!(rows.len(), 2);
        let columns = ordered_columns(&rows);
        assert_eq!(columns, vec!["time", "host", "temp", "online"]);

        let result = (|| -> Result<QueryResult, String> {
            let started = Instant::now();
            let rows = parse_rows(body)?;
            let columns = ordered_columns(&rows);
            let rows: Vec<Vec<Value>> = rows
                .iter()
                .take(1)
                .map(|row| columns.iter().map(|name| cell(row.get(name))).collect())
                .collect();
            Ok(QueryResult {
                columns,
                row_count: rows.len(),
                rows,
                duration_ms: started.elapsed().as_millis() as u64,
            })
        })()
        .unwrap();
        assert_eq!(result.row_count, 1);
        assert_eq!(result.rows[0][0], json!("2023-11-14T22:13:20"));
        assert_eq!(result.rows[0][2], json!(21.5));
    }

    #[test]
    fn empty_body_and_non_array_are_handled() {
        assert!(parse_rows("").unwrap().is_empty());
        assert!(parse_rows("{}").is_err());
    }

    #[test]
    fn serializes_special_cells() {
        assert_eq!(cell(None), Value::Null);
        assert_eq!(cell(Some(&json!(true))), json!(true));
        assert_eq!(cell(Some(&json!(42))), json!(42));
        // 超出 JS 安全整数范围时转字符串
        assert_eq!(
            cell(Some(&json!(18446744073709551615u64))),
            json!("18446744073709551615")
        );
        assert_eq!(cell(Some(&json!({"a":1}))), json!("{\"a\":1}"));
    }

    #[test]
    fn parses_database_list() {
        let body = r#"[{"iox::database":"_internal"},{"iox::database":"orbit_test"}]"#;
        assert_eq!(
            parse_databases(body).unwrap(),
            vec!["_internal", "orbit_test"]
        );
        assert!(parse_databases("[]").unwrap().is_empty());
        assert!(parse_databases("{}").is_err());
    }

    #[test]
    fn escapes_sql_strings() {
        assert_eq!(sql_string("a'b"), "'a''b'");
    }

    #[test]
    fn counts_line_protocol_points() {
        let body = "sensor,host=a v=1 1\n\n# comment\nsensor,host=b v=2";
        assert_eq!(count_points(body), 2);
        assert_eq!(count_points("  \n# only\n"), 0);
    }

    #[test]
    fn parses_line_protocol_write_errors() {
        let body = r#"{"error":"partial write of line protocol occurred","data":[{"error_message":"No fields were provided","line_number":1,"original_line":"bad line"}]}"#;
        let message = write_error(StatusCode::BAD_REQUEST, body);
        assert!(message.contains("第 1 行"));
        assert!(message.contains("No fields were provided"));
        assert!(write_error(StatusCode::UNAUTHORIZED, "").contains("认证失败"));
    }

    /// 真实环境联调：仅在设置 INFLUXDB3_TEST_HOST 时执行，凭据只从环境变量读取
    #[tokio::test]
    async fn live_smoke() {
        let Ok(host) = std::env::var("INFLUXDB3_TEST_HOST") else {
            return;
        };
        if host.is_empty() {
            return;
        }
        let c = Connection {
            db_type: "influxdb3".into(),
            host,
            port: std::env::var("INFLUXDB3_TEST_PORT")
                .ok()
                .and_then(|p| p.parse().ok())
                .unwrap_or(8181),
            password: std::env::var("INFLUXDB3_TEST_TOKEN").unwrap_or_default(),
            database: std::env::var("INFLUXDB3_TEST_DB").unwrap_or_else(|_| "orbit_test".into()),
            ..Default::default()
        };
        println!("test: {}", crate::db::test_connection(&c).await.unwrap());
        let dbs = crate::db::list_databases(&c).await.unwrap();
        println!("dbs: {dbs:?}");
        assert!(dbs.iter().any(|db| db == &c.database));
        let tables = crate::db::list_tables(&c, &c.database).await.unwrap();
        println!(
            "tables: {:?}",
            tables
                .iter()
                .map(|t| format!("{}:{}", t.name, t.table_type))
                .collect::<Vec<_>>()
        );
        assert!(tables.iter().any(|t| t.name == "sensor"));
        let cols = crate::db::list_columns(&c, &c.database, "sensor")
            .await
            .unwrap();
        println!(
            "columns: {:?}",
            cols.iter()
                .map(|col| format!(
                    "{} {} key={} role={}",
                    col.name, col.data_type, col.key, col.comment
                ))
                .collect::<Vec<_>>()
        );
        let result = crate::db::run_query(
            &c,
            &c.database,
            "SELECT * FROM sensor ORDER BY time LIMIT 5",
            500,
        )
        .await
        .unwrap();
        println!("query columns: {:?}", result.columns);
        println!("query rows: {:?}", result.rows);
        assert_eq!(result.columns.first().map(String::as_str), Some("time"));
        assert!(!result.rows.is_empty());
        let explained =
            crate::db::run_query(&c, &c.database, "EXPLAIN SELECT * FROM sensor LIMIT 1", 10)
                .await
                .unwrap();
        assert!(explained.row_count > 0);
        let written = crate::influxdb3_write(
            c.clone(),
            c.database.clone(),
            "sensor,host=smoke,region=test temp=20.5 1700000099000000000".into(),
            Some("ns".into()),
        )
        .await
        .unwrap();
        assert_eq!(written, 1);
        let smoke = crate::db::run_query(
            &c,
            &c.database,
            "SELECT COUNT(*) AS total FROM sensor WHERE host = 'smoke'",
            10,
        )
        .await
        .unwrap();
        println!("smoke count: {:?}", smoke.rows);
        assert_eq!(smoke.rows[0][0], json!(1));
        let err = crate::influxdb3_write(
            c.clone(),
            c.database.clone(),
            "this is not line protocol".into(),
            Some("ns".into()),
        )
        .await
        .unwrap_err();
        println!("write error: {err}");
        assert!(err.contains("第 1 行"));
        println!("LIVE_SMOKE_OK");
    }
}
