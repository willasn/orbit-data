use super::{ColumnInfo, QueryResult, TableInfo};
use crate::config::Connection;
use reqwest::{Client, Method, StatusCode, Url};
use serde_json::{Map, Value};
use std::time::{Duration, Instant};

const META_TIMEOUT: Duration = Duration::from_secs(15);
const QUERY_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_ERROR_CHARS: usize = 2000;
/// 列信息回退到 /api/v1/series 时回看的时间窗口
const SERIES_LOOKBACK_SECS: i64 = 3600;

fn scheme(c: &Connection) -> &str {
    // Prometheus 默认 9090 明文；仅在显式开启 TLS 时使用 https
    if c.tls == Some(true) {
        "https"
    } else {
        "http"
    }
}

fn base_url(c: &Connection) -> Result<Url, String> {
    let host = c.host.trim();
    if host.is_empty() {
        return Err("请填写 Prometheus 主机地址".into());
    }
    let address = if host.contains("://") {
        host.to_owned()
    } else {
        format!("{}://{host}", scheme(c))
    };
    let mut url = Url::parse(&address).map_err(|_| "Prometheus 主机地址无效".to_string())?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return Err(
            "Prometheus 主机仅接受主机名或 http(s)://主机，不允许凭据、路径或查询参数".into(),
        );
    }
    if c.port == 0 {
        return Err("请填写 Prometheus HTTP 端口（默认 9090）".into());
    }
    url.set_port(Some(c.port))
        .map_err(|_| "Prometheus 端口无效".to_string())?;
    Ok(url)
}

fn client(c: &Connection, timeout: Duration) -> Result<Client, String> {
    Client::builder()
        .timeout(timeout)
        // 反向代理使用自签证书或 IP 证书时，可通过连接配置跳过校验
        .danger_accept_invalid_certs(c.tls_skip_verify)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| "无法创建 Prometheus HTTP 客户端".to_string())
}

/// 认证方式：用户名 + 密码走 Basic Auth；仅填密码时作为 Bearer Token
/// （适配 Prometheus 前面的反向代理或 Thanos / Cortex 等网关）。
fn request(
    c: &Connection,
    method: Method,
    path: &str,
    timeout: Duration,
) -> Result<reqwest::RequestBuilder, String> {
    let url = base_url(c)?
        .join(path.trim_start_matches('/'))
        .map_err(|_| "Prometheus 请求地址无效".to_string())?;
    let mut req = client(c, timeout)?.request(method, url);
    let user = c.username.trim();
    let password = c.password.trim();
    if !user.is_empty() {
        req = req.basic_auth(user, Some(password));
    } else if !password.is_empty() {
        req = req.bearer_auth(password);
    }
    Ok(req)
}

fn truncate(text: &str, max_chars: usize) -> String {
    let mut out: String = text.chars().take(max_chars).collect();
    if text.chars().count() > max_chars {
        out.push('…');
    }
    out
}

fn status_error(status: StatusCode, body: &str) -> String {
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        return "Prometheus 认证失败，请检查用户名 / 密码，或在密码中填写 Bearer Token".into();
    }
    let detail = body.trim();
    if detail.is_empty() {
        return format!("Prometheus 请求失败（HTTP {}）", status.as_u16());
    }
    format!(
        "Prometheus 返回错误（HTTP {}）：{}",
        status.as_u16(),
        truncate(detail, MAX_ERROR_CHARS)
    )
}

fn connect_error(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "Prometheus 请求超时，请检查网络或缩小查询范围".into()
    } else if e.is_connect() {
        "无法连接 Prometheus，请检查主机与 HTTP 端口（默认 9090）".into()
    } else {
        "Prometheus HTTP 请求失败".into()
    }
}

async fn send(req: reqwest::RequestBuilder) -> Result<String, String> {
    let response = req.send().await.map_err(|e| connect_error(&e))?;
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(status_error(status, &body));
    }
    Ok(body)
}

async fn get_text(c: &Connection, path: &str, timeout: Duration) -> Result<String, String> {
    send(request(c, Method::GET, path, timeout)?).await
}

/// Prometheus API 统一返回 `{status, data}`；错误时返回 `{status:"error", error}`。
fn parse_api(body: &str) -> Result<Value, String> {
    let value: Value =
        serde_json::from_str(body).map_err(|e| format!("Prometheus 返回的 JSON 无效：{e}"))?;
    match value.get("status").and_then(Value::as_str) {
        Some("success") => Ok(value.get("data").cloned().unwrap_or(Value::Null)),
        Some("error") => {
            let message = value
                .get("error")
                .and_then(Value::as_str)
                .or_else(|| value.get("errorType").and_then(Value::as_str))
                .unwrap_or("未知错误");
            Err(format!("Prometheus 返回错误：{message}"))
        }
        _ => Err("Prometheus 返回格式无效：缺少 status 字段".into()),
    }
}

async fn get_data(
    c: &Connection,
    path: &str,
    params: &[(&str, &str)],
    timeout: Duration,
) -> Result<Value, String> {
    let req = request(c, Method::GET, path, timeout)?;
    let body = send(req.query(params)).await?;
    parse_api(&body)
}

async fn post_data(
    c: &Connection,
    path: &str,
    params: &[(&str, &str)],
    timeout: Duration,
) -> Result<Value, String> {
    let req = request(c, Method::POST, path, timeout)?;
    let body = send(req.form(params)).await?;
    parse_api(&body)
}

fn string_array(value: &Value) -> Result<Vec<String>, String> {
    let Value::Array(items) = value else {
        return Err("Prometheus 返回的列表格式无效".into());
    };
    Ok(items
        .iter()
        .filter_map(|item| item.as_str().map(str::to_owned))
        .collect())
}

/// 标签值转义：反斜杠、双引号与换行
fn escape_label_value(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

fn metric_selector(metric: &str) -> String {
    format!("{{__name__=\"{}\"}}", escape_label_value(metric))
}

fn format_ts(ts: f64) -> String {
    let secs = ts.floor() as i64;
    let nanos = ((ts - secs as f64) * 1_000_000_000.0).round() as u32;
    match chrono::DateTime::<chrono::Utc>::from_timestamp(secs, nanos.min(999_999_999)) {
        Some(dt) => dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        None => ts.to_string(),
    }
}

/// Prometheus 样本值以字符串返回；可解析的数值转成 JSON 数字，NaN / Inf 保留文本
fn prom_value(value: Option<&Value>) -> Value {
    match value {
        None | Some(Value::Null) => Value::Null,
        Some(Value::Number(number)) => Value::Number(number.clone()),
        Some(Value::String(text)) => {
            if matches!(text.as_str(), "NaN" | "+Inf" | "-Inf") {
                return Value::String(text.clone());
            }
            match text.parse::<f64>() {
                Ok(number) if number.is_finite() => serde_json::Number::from_f64(number)
                    .map(Value::Number)
                    .unwrap_or_else(|| Value::String(text.clone())),
                _ => Value::String(text.clone()),
            }
        }
        Some(other) => Value::String(other.to_string()),
    }
}

/// 汇总结果集中出现过的标签名，`__name__` 固定放首列，其余按字母序。
fn ordered_labels<'a>(metrics: impl Iterator<Item = &'a Map<String, Value>>) -> Vec<String> {
    let mut labels: Vec<String> = Vec::new();
    for metric in metrics {
        for key in metric.keys() {
            if !labels.iter().any(|name| name == key) {
                labels.push(key.clone());
            }
        }
    }
    labels.sort();
    if let Some(pos) = labels.iter().position(|name| name == "__name__") {
        labels.remove(pos);
        labels.insert(0, "__name__".to_string());
    }
    labels
}

fn sample_row(labels: &[String], metric: Option<&Map<String, Value>>, sample: &Value) -> Vec<Value> {
    let mut row: Vec<Value> = labels
        .iter()
        .map(|key| {
            metric
                .and_then(|m| m.get(key))
                .map(|value| Value::String(value.as_str().unwrap_or_default().to_string()))
                .unwrap_or(Value::Null)
        })
        .collect();
    let sample = sample.as_array();
    let ts = sample
        .and_then(|pair| pair.first())
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    row.push(Value::String(format_ts(ts)));
    row.push(prom_value(sample.and_then(|pair| pair.get(1))));
    row
}

fn vector_result(result: &Value, limit: usize) -> Result<(Vec<String>, Vec<Vec<Value>>), String> {
    let items = result
        .as_array()
        .ok_or_else(|| "Prometheus 返回的向量结果格式无效".to_string())?;
    let labels = ordered_labels(items.iter().filter_map(|item| {
        item.get("metric").and_then(Value::as_object)
    }));
    let mut columns = labels.clone();
    columns.push("time".into());
    columns.push("value".into());
    let mut rows = Vec::new();
    for item in items {
        if rows.len() >= limit {
            break;
        }
        let Some(sample) = item.get("value") else {
            continue;
        };
        rows.push(sample_row(
            &labels,
            item.get("metric").and_then(Value::as_object),
            sample,
        ));
    }
    Ok((columns, rows))
}

fn matrix_result(result: &Value, limit: usize) -> Result<(Vec<String>, Vec<Vec<Value>>), String> {
    let items = result
        .as_array()
        .ok_or_else(|| "Prometheus 返回的矩阵结果格式无效".to_string())?;
    let labels = ordered_labels(items.iter().filter_map(|item| {
        item.get("metric").and_then(Value::as_object)
    }));
    let mut columns = labels.clone();
    columns.push("time".into());
    columns.push("value".into());
    let mut rows = Vec::new();
    'items: for item in items {
        let metric = item.get("metric").and_then(Value::as_object);
        let Some(values) = item.get("values").and_then(Value::as_array) else {
            continue;
        };
        for sample in values {
            if rows.len() >= limit {
                break 'items;
            }
            rows.push(sample_row(&labels, metric, sample));
        }
    }
    Ok((columns, rows))
}

fn scalar_result(data: &Value, limit: usize) -> Result<(Vec<String>, Vec<Vec<Value>>), String> {
    let sample = data
        .get("result")
        .ok_or_else(|| "Prometheus 返回的标量结果格式无效".to_string())?;
    if limit == 0 {
        return Ok((vec!["time".into(), "value".into()], Vec::new()));
    }
    Ok((
        vec!["time".into(), "value".into()],
        vec![sample_row(&[], None, sample)],
    ))
}

fn rows_from_result(data: &Value, limit: usize) -> Result<(Vec<String>, Vec<Vec<Value>>), String> {
    match data.get("resultType").and_then(Value::as_str) {
        Some("vector") => vector_result(data.get("result").unwrap_or(&Value::Null), limit),
        Some("matrix") => matrix_result(data.get("result").unwrap_or(&Value::Null), limit),
        Some("scalar") | Some("string") => scalar_result(data, limit),
        Some(other) => Err(format!("暂不支持 Prometheus 结果类型：{other}")),
        None => Err("Prometheus 返回结果缺少 resultType".into()),
    }
}

pub async fn test(c: &Connection) -> Result<String, String> {
    // /-/ready 在原生 Prometheus 可用；Thanos / VictoriaMetrics 等兼容实现可能没有该端点，
    // 此时退回到最通用的 /api/v1/query 探测，同时验证认证是否通过。
    let ready_ok = matches!(
        get_text(c, "/-/ready", META_TIMEOUT).await,
        Ok(body) if body.to_ascii_lowercase().contains("ready")
    );
    if !ready_ok {
        get_data(c, "/api/v1/query", &[("query", "1")], META_TIMEOUT).await?;
    }
    // 版本信息仅用于更友好的提示，旧版本不支持该接口时忽略
    let version = match get_text(c, "/api/v1/status/buildinfo", META_TIMEOUT).await {
        Ok(body) => parse_api(&body)
            .ok()
            .and_then(|data| data.get("version").and_then(Value::as_str).map(str::to_owned)),
        Err(_) => None,
    };
    Ok(match version {
        Some(version) => format!("Prometheus 连接成功（v{version}）"),
        None => "Prometheus 连接成功".into(),
    })
}

/// Prometheus 没有库层级，指标（metric）直挂连接
pub async fn list_databases(_c: &Connection) -> Result<Vec<String>, String> {
    Ok(vec![])
}

pub async fn list_tables(c: &Connection, _database: &str) -> Result<Vec<TableInfo>, String> {
    let data = get_data(
        c,
        "/api/v1/label/__name__/values",
        &[],
        META_TIMEOUT,
    )
    .await?;
    let mut names = string_array(&data)?;
    names.retain(|name| !name.trim().is_empty());
    names.sort();
    names.dedup();
    Ok(names
        .into_iter()
        .map(|name| TableInfo {
            name,
            table_type: "table".into(),
            comment: String::new(),
        })
        .collect())
}

pub async fn list_columns(
    c: &Connection,
    _database: &str,
    table: &str,
) -> Result<Vec<ColumnInfo>, String> {
    let metric = table.trim();
    if metric.is_empty() {
        return Err("未指定指标名".into());
    }
    let selector = metric_selector(metric);
    let mut labels: Vec<String> = Vec::new();

    // 2.24+ 支持按 match[] 过滤 label 名，比拉取全部 series 更轻量
    if let Ok(data) = get_data(
        c,
        "/api/v1/labels",
        &[("match[]", selector.as_str())],
        META_TIMEOUT,
    )
    .await
    {
        labels = string_array(&data).unwrap_or_default();
    }

    // 旧版本忽略 match[] 或指标暂时无数据时，回退到最近一小时的 series
    if labels.is_empty() {
        let now = chrono::Utc::now().timestamp();
        let start = (now - SERIES_LOOKBACK_SECS).to_string();
        let end = now.to_string();
        if let Ok(Value::Array(items)) = get_data(
            c,
            "/api/v1/series",
            &[
                ("match[]", selector.as_str()),
                ("start", start.as_str()),
                ("end", end.as_str()),
            ],
            META_TIMEOUT,
        )
        .await
        {
            for metric in items.iter().filter_map(Value::as_object) {
                for key in metric.keys() {
                    if !labels.iter().any(|name| name == key) {
                        labels.push(key.clone());
                    }
                }
            }
        }
    }

    labels.sort();
    if let Some(pos) = labels.iter().position(|name| name == "__name__") {
        labels.remove(pos);
    }
    labels.insert(0, "__name__".to_string());
    Ok(labels
        .into_iter()
        .map(|name| ColumnInfo {
            key: if name == "__name__" { "PRI".into() } else { String::new() },
            data_type: "label".into(),
            nullable: true,
            comment: String::new(),
            name,
        })
        .collect())
}

pub async fn query(
    c: &Connection,
    _database: &str,
    promql: &str,
    limit: usize,
) -> Result<QueryResult, String> {
    let promql = promql.trim();
    if promql.is_empty() {
        return Err("请输入要执行的 PromQL".into());
    }
    let started = Instant::now();
    let data = post_data(
        c,
        "/api/v1/query",
        &[("query", promql)],
        QUERY_TIMEOUT,
    )
    .await
    .map_err(|e| {
        if e.starts_with("Prometheus 返回错误") {
            format!("PromQL 执行失败：{e}")
        } else {
            e
        }
    })?;
    let (columns, rows) = rows_from_result(&data, limit)?;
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

    fn conn(host: &str, port: u16) -> Connection {
        Connection {
            host: host.into(),
            port,
            ..Default::default()
        }
    }

    #[test]
    fn base_url_uses_http_scheme_and_port() {
        let mut c = conn("127.0.0.1", 9090);
        assert_eq!(base_url(&c).unwrap().as_str(), "http://127.0.0.1:9090/");
        c.tls = Some(true);
        assert_eq!(base_url(&c).unwrap().as_str(), "https://127.0.0.1:9090/");
        c.host = "https://prom.example.com".into();
        assert_eq!(base_url(&c).unwrap().as_str(), "https://prom.example.com:9090/");
        c.host = "http://example.com/path".into();
        assert!(base_url(&c).is_err());
        c.host = "user@example.com".into();
        assert!(base_url(&c).is_err());
        assert!(base_url(&conn("", 9090)).is_err());
        assert!(base_url(&conn("127.0.0.1", 0)).is_err());
    }

    #[test]
    fn parses_api_success_and_error() {
        assert_eq!(
            parse_api(r#"{"status":"success","data":["up","go_goroutines"]}"#).unwrap(),
            json!(["up", "go_goroutines"])
        );
        let err = parse_api(r#"{"status":"error","errorType":"bad_data","error":"parse error"}"#)
            .unwrap_err();
        assert!(err.contains("parse error"));
        assert!(parse_api("not json").is_err());
    }

    #[test]
    fn converts_prometheus_values() {
        assert_eq!(prom_value(Some(&json!("12.5"))), json!(12.5));
        assert_eq!(prom_value(Some(&json!("NaN"))), json!("NaN"));
        assert_eq!(prom_value(Some(&json!("+Inf"))), json!("+Inf"));
        assert_eq!(prom_value(Some(&json!("-3"))), json!(-3.0));
        assert_eq!(prom_value(None), Value::Null);
    }

    #[test]
    fn builds_vector_rows_with_label_columns() {
        let data = json!({
            "resultType": "vector",
            "result": [
                {"metric": {"__name__": "up", "job": "api", "instance": "a:9090"}, "value": [1700000000.5, "1"]},
                {"metric": {"__name__": "up", "job": "api"}, "value": [1700000001, "0"]}
            ]
        });
        let (columns, rows) = rows_from_result(&data, 500).unwrap();
        assert_eq!(columns, vec!["__name__", "instance", "job", "time", "value"]);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0][0], json!("up"));
        assert_eq!(rows[0][1], json!("a:9090"));
        assert_eq!(rows[0][2], json!("api"));
        assert_eq!(rows[0][3], json!("2023-11-14T22:13:20.500Z"));
        assert_eq!(rows[0][4], json!(1.0));
        // 缺失标签保持 null，避免被误认为空字符串
        assert_eq!(rows[1][1], Value::Null);
    }

    #[test]
    fn flattens_matrix_and_applies_limit() {
        let data = json!({
            "resultType": "matrix",
            "result": [
                {
                    "metric": {"__name__": "http_requests_total", "code": "200"},
                    "values": [[1700000000, "3"], [1700000060, "4"], [1700000120, "5"]]
                }
            ]
        });
        let (columns, rows) = rows_from_result(&data, 2).unwrap();
        assert_eq!(columns, vec!["__name__", "code", "time", "value"]);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0][2], json!("2023-11-14T22:13:20.000Z"));
        assert_eq!(rows[1][3], json!(4.0));
    }

    #[test]
    fn parses_scalar_result() {
        let data = json!({"resultType": "scalar", "result": [1700000000, "42"]});
        let (columns, rows) = rows_from_result(&data, 500).unwrap();
        assert_eq!(columns, vec!["time", "value"]);
        assert_eq!(rows, vec![vec![json!("2023-11-14T22:13:20.000Z"), json!(42.0)]]);
    }

    #[tokio::test]
    #[ignore = "requires a live Prometheus endpoint"]
    async fn prometheus_live_roundtrip() {
        let Ok(host) = std::env::var("ORBIT_PROMETHEUS_TEST_HOST") else {
            return;
        };
        let c = Connection {
            id: "prometheus-live-test".into(),
            name: "Prometheus 测试".into(),
            db_type: "prometheus".into(),
            host,
            port: std::env::var("ORBIT_PROMETHEUS_TEST_PORT")
                .ok()
                .and_then(|p| p.parse().ok())
                .unwrap_or(9090),
            username: std::env::var("ORBIT_PROMETHEUS_TEST_USERNAME").unwrap_or_default(),
            password: std::env::var("ORBIT_PROMETHEUS_TEST_PASSWORD").unwrap_or_default(),
            tls: Some(
                std::env::var("ORBIT_PROMETHEUS_TEST_TLS")
                    .map(|v| v == "1")
                    .unwrap_or(false),
            ),
            tls_skip_verify: std::env::var("ORBIT_PROMETHEUS_TEST_SKIP_VERIFY")
                .map(|v| v == "1")
                .unwrap_or(false),
            ..Default::default()
        };
        test(&c).await.unwrap();
        let tables = list_tables(&c, "").await.unwrap();
        let Some(metric) = tables.first().map(|t| t.name.clone()) else {
            return;
        };
        let columns = list_columns(&c, "", &metric).await.unwrap();
        assert!(!columns.is_empty());
        let result = query(&c, "", &metric, 5).await.unwrap();
        assert!(result.row_count <= 5);
    }
}
