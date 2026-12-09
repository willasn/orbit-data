use super::{ColumnInfo, QueryResult, TableInfo};
use crate::config::Connection;
use reqwest::{redirect::Policy, Client, Url};
use serde_json::{json, Map, Value};
use std::time::{Duration, Instant};

const DEFAULT_DB: &str = "neo4j";
const DEFAULT_HTTP_PORT: u16 = 7474;

fn base_url(c: &Connection) -> Result<Url, String> {
    let host = c.host.trim();
    // 在 URL 解析前拒绝路径 / 凭据，避免 host 把请求带到别的端点。
    let authority = host.split_once("://").map(|(_, rest)| rest).unwrap_or(host);
    if authority.is_empty()
        || authority.contains(['/', '?', '#', '@', '\\'])
        || authority.chars().any(char::is_whitespace)
        || authority.chars().any(char::is_control)
    {
        return Err("Neo4j 主机不允许凭据、路径或查询参数".into());
    }
    let address = if host.contains("://") {
        host.to_owned()
    } else {
        format!(
            "{}://{host}",
            if c.tls == Some(true) { "https" } else { "http" }
        )
    };
    let mut url = Url::parse(&address).map_err(|_| "Neo4j 主机地址无效".to_string())?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("Neo4j 主机地址无效，仅允许 http(s)://主机或纯主机名".into());
    }
    let port = if c.port == 0 {
        url.port().unwrap_or(DEFAULT_HTTP_PORT)
    } else {
        c.port
    };
    url.set_port(Some(port))
        .map_err(|_| "Neo4j 端口无效".to_string())?;
    Ok(url)
}

fn endpoint(c: &Connection, database: &str) -> Result<Url, String> {
    let mut url = base_url(c)?;
    let path = if database.trim().is_empty() {
        // 老式端点兼容未配置数据库名的连接
        "/db/data/transaction/commit".to_string()
    } else {
        format!("/db/{}/tx/commit", urlencoding::encode(database.trim()))
    };
    url.set_path(&path);
    Ok(url)
}

fn database_name<'a>(c: &'a Connection, database: &'a str) -> &'a str {
    let name = if database.trim().is_empty() {
        c.database.trim()
    } else {
        database.trim()
    };
    if name.is_empty() {
        DEFAULT_DB
    } else {
        name
    }
}

fn response_error(status: u16, body: &str) -> String {
    let detail = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("errors").and_then(Value::as_array).cloned())
        .filter(|errors| !errors.is_empty())
        .and_then(|errors| {
            errors
                .iter()
                .filter_map(|e| e.get("message").and_then(Value::as_str))
                .map(str::to_owned)
                .next()
        })
        .unwrap_or_else(|| {
            let trimmed = body.trim();
            if trimmed.is_empty() {
                String::new()
            } else {
                format!("：{}", trimmed.chars().take(240).collect::<String>())
            }
        });
    match status {
        401 | 403 => format!("Neo4j 认证失败或权限不足，请检查用户名与密码{detail}"),
        404 => format!("Neo4j 数据库或接口不存在，请检查默认数据库名{detail}"),
        _ => format!("Neo4j 请求失败（HTTP {status}）{detail}"),
    }
}

async fn statement(c: &Connection, database: &str, cypher: &str) -> Result<Value, String> {
    if cypher.trim().is_empty() {
        return Err("Cypher 语句不能为空".into());
    }
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(30))
        .danger_accept_invalid_certs(c.tls_skip_verify)
        .redirect(Policy::none())
        .build()
        .map_err(|_| "无法创建 Neo4j HTTP 客户端".to_string())?;
    let mut req = client.post(endpoint(c, database)?).json(&json!({
        "statements": [{ "statement": cypher }],
    }));
    if !c.username.is_empty() {
        req = req.basic_auth(&c.username, Some(&c.password));
    }
    let response = req.send().await.map_err(|error| {
        if error.is_timeout() {
            "Neo4j 请求超时".to_string()
        } else if error.is_connect() {
            "无法连接 Neo4j，请检查地址、端口和 HTTPS 配置".to_string()
        } else {
            "Neo4j HTTP 请求失败".to_string()
        }
    })?;
    let status = response.status().as_u16();
    let body = response
        .text()
        .await
        .map_err(|_| "读取 Neo4j 响应失败".to_string())?;
    if !(200..300).contains(&status) {
        return Err(response_error(status, &body));
    }
    let value: Value =
        serde_json::from_str(&body).map_err(|_| "Neo4j 返回的内容不是有效 JSON".to_string())?;
    if let Some(errors) = value.get("errors").and_then(Value::as_array) {
        if !errors.is_empty() {
            let messages: Vec<String> = errors
                .iter()
                .map(|e| {
                    e.get("message")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| e.to_string())
                })
                .collect();
            return Err(format!("Neo4j Cypher 执行失败：{}", messages.join("；")));
        }
    }
    Ok(value)
}

fn results(value: &Value) -> Result<&[Value], String> {
    value
        .get("results")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| "Neo4j 响应缺少 results 字段".into())
}

fn first_column(value: &Value) -> Result<Vec<String>, String> {
    let rows = results(value)?
        .first()
        .and_then(|r| r.get("data"))
        .and_then(Value::as_array)
        .ok_or_else(|| "Neo4j 元数据响应格式无效".to_string())?;
    rows.iter()
        .map(|entry| {
            entry
                .get("row")
                .and_then(Value::as_array)
                .and_then(|row| row.first())
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| "Neo4j 元数据条目缺少名称".to_string())
        })
        .collect()
}

pub async fn test(c: &Connection) -> Result<String, String> {
    statement(c, database_name(c, ""), "RETURN 1 AS probe").await?;
    Ok("Neo4j HTTP API 连接成功".into())
}

pub async fn list_databases(c: &Connection) -> Result<Vec<String>, String> {
    // SHOW DATABASES 是系统数据库的管理命令，必须发往 system 库；
    // 旧版本或受限账号不支持时退回当前默认库，至少保证对象树可用。
    match statement(
        c,
        "system",
        "SHOW DATABASES YIELD name RETURN name ORDER BY name",
    )
    .await
    {
        Ok(value) => first_column(&value),
        Err(_) => Ok(vec![database_name(c, "").to_owned()]),
    }
}

pub async fn list_tables(c: &Connection, database: &str) -> Result<Vec<TableInfo>, String> {
    let db = database_name(c, database);
    let labels = first_column(
        &statement(
            c,
            db,
            "CALL db.labels() YIELD label RETURN label ORDER BY label",
        )
        .await?,
    )?;
    let types = first_column(
        &statement(
            c,
            db,
            "CALL db.relationshipTypes() YIELD relationshipType RETURN relationshipType ORDER BY relationshipType",
        )
        .await?,
    )?;
    let mut tables: Vec<TableInfo> = labels
        .into_iter()
        .map(|name| TableInfo {
            name,
            table_type: "node".into(),
            comment: String::new(),
        })
        .chain(types.into_iter().map(|name| TableInfo {
            name,
            table_type: "relationship".into(),
            comment: String::new(),
        }))
        .collect();
    tables.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(tables)
}

fn schema_columns(value: &Value) -> Vec<ColumnInfo> {
    let rows = results(value)
        .ok()
        .and_then(|r| r.first())
        .and_then(|r| r.get("data"))
        .and_then(Value::as_array);
    let Some(rows) = rows else { return Vec::new() };
    rows.iter()
        .filter_map(|entry| {
            let row = entry.get("row")?.as_array()?;
            let name = row.first()?.as_str()?.to_owned();
            let types = row
                .get(1)
                .and_then(Value::as_array)
                .map(|types| {
                    types
                        .iter()
                        .map(|t| t.as_str().unwrap_or(&t.to_string()).to_owned())
                        .collect::<Vec<_>>()
                        .join(" | ")
                })
                .unwrap_or_default();
            let mandatory = row.get(2).and_then(Value::as_bool).unwrap_or(false);
            Some(ColumnInfo {
                name,
                data_type: types,
                nullable: !mandatory,
                key: String::new(),
                comment: String::new(),
            })
        })
        .collect()
}

fn property_columns(value: &Value) -> Vec<ColumnInfo> {
    first_column(value)
        .unwrap_or_default()
        .into_iter()
        .map(|name| ColumnInfo {
            name,
            data_type: "any".into(),
            nullable: true,
            key: String::new(),
            comment: String::new(),
        })
        .collect()
}

pub async fn list_columns(
    c: &Connection,
    database: &str,
    table: &str,
) -> Result<Vec<ColumnInfo>, String> {
    let db = database_name(c, database);
    let literal = Value::String(table.to_owned()).to_string();
    let mut columns = Vec::new();
    // 节点属性与关系属性可能共用同名标签；Schema 过程不可用时再退回全局 propertyKeys。
    for cypher in [
        format!(
            "CALL db.schema.nodeTypeProperties() YIELD nodeLabels, propertyName, propertyTypes, mandatory WHERE {literal} IN nodeLabels RETURN propertyName, propertyTypes, mandatory ORDER BY propertyName"
        ),
        format!(
            "CALL db.schema.relationshipTypeProperties() YIELD relType, propertyName, propertyTypes, mandatory WHERE relType = {literal} RETURN propertyName, propertyTypes, mandatory ORDER BY propertyName"
        ),
    ] {
        if let Ok(value) = statement(c, db, &cypher).await {
            columns.extend(schema_columns(&value));
        }
    }
    if columns.is_empty() {
        let value = statement(
            c,
            db,
            "CALL db.propertyKeys() YIELD propertyKey RETURN propertyKey ORDER BY propertyKey",
        )
        .await?;
        columns = property_columns(&value);
    }
    columns.sort_by(|a, b| a.name.cmp(&b.name));
    columns.dedup_by(|a, b| a.name == b.name);
    Ok(columns)
}

fn big_integer(value: &serde_json::Number) -> Value {
    if let Some(i) = value.as_i64() {
        if i.unsigned_abs() <= 9_007_199_254_740_992 {
            return Value::Number(value.clone());
        }
        return Value::String(i.to_string());
    }
    if let Some(u) = value.as_u64() {
        if u <= 9_007_199_254_740_992 {
            return Value::Number(value.clone());
        }
        return Value::String(u.to_string());
    }
    Value::String(value.to_string())
}

fn entity_cell(object: &Map<String, Value>) -> Option<Value> {
    if !object.contains_key("properties") {
        return None;
    }
    let mut map = Map::new();
    if let Some(labels) = object.get("labels") {
        map.insert("kind".into(), Value::String("node".into()));
        map.insert("labels".into(), labels.clone());
    } else if let Some(kind) = object.get("type").and_then(Value::as_str) {
        map.insert("kind".into(), Value::String("relationship".into()));
        map.insert("type".into(), Value::String(kind.to_owned()));
    } else {
        return None;
    }
    if let Some(props) = object.get("properties") {
        map.insert("properties".into(), props.clone());
    }
    if let Some(id) = object.get("elementId").or_else(|| object.get("identity")) {
        map.insert("id".into(), id.clone());
    }
    Some(Value::String(
        serde_json::to_string(&Value::Object(map)).unwrap_or_default(),
    ))
}

fn cell(value: &Value) -> Value {
    match value {
        Value::Null | Value::Bool(_) | Value::String(_) => value.clone(),
        Value::Number(n) => big_integer(n),
        Value::Object(object) => entity_cell(object).unwrap_or_else(|| {
            Value::String(serde_json::to_string(value).unwrap_or_else(|_| value.to_string()))
        }),
        Value::Array(_) => {
            Value::String(serde_json::to_string(value).unwrap_or_else(|_| value.to_string()))
        }
    }
}

pub async fn query(
    c: &Connection,
    database: &str,
    cypher: &str,
    limit: usize,
) -> Result<QueryResult, String> {
    let started = Instant::now();
    let value = statement(c, database_name(c, database), cypher).await?;
    let mut columns = Vec::new();
    let mut rows = Vec::new();
    let cap = limit.clamp(1, 1000);
    for result in results(&value)? {
        if let Some(fields) = result.get("columns").and_then(Value::as_array) {
            for field in fields {
                let name = field
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| field.to_string());
                if !columns.contains(&name) {
                    columns.push(name);
                }
            }
        }
        let Some(data) = result.get("data").and_then(Value::as_array) else {
            continue;
        };
        for entry in data {
            if rows.len() >= cap {
                break;
            }
            let Some(row) = entry.get("row").and_then(Value::as_array) else {
                continue;
            };
            rows.push(row.iter().map(cell).collect::<Vec<_>>());
        }
    }
    Ok(QueryResult {
        row_count: rows.len(),
        rows,
        columns,
        duration_ms: started.elapsed().as_millis() as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn conn_from_env() -> Option<Connection> {
        let host = std::env::var("ORBIT_NEO4J_TEST_HOST").ok()?;
        Some(Connection {
            id: "neo4j-live-test".into(),
            name: "Neo4j 测试".into(),
            db_type: "neo4j".into(),
            host,
            port: std::env::var("ORBIT_NEO4J_TEST_PORT")
                .ok()
                .and_then(|p| p.parse().ok())
                .unwrap_or(7474),
            username: std::env::var("ORBIT_NEO4J_TEST_USERNAME").unwrap_or_default(),
            password: std::env::var("ORBIT_NEO4J_TEST_PASSWORD").unwrap_or_default(),
            database: std::env::var("ORBIT_NEO4J_TEST_DATABASE").unwrap_or_else(|_| "neo4j".into()),
            tls: Some(
                std::env::var("ORBIT_NEO4J_TEST_TLS")
                    .map(|v| v == "1")
                    .unwrap_or(false),
            ),
            tls_skip_verify: std::env::var("ORBIT_NEO4J_TEST_SKIP_VERIFY")
                .map(|v| v == "1")
                .unwrap_or(false),
            ..Default::default()
        })
    }

    #[test]
    fn base_url_uses_http_scheme_and_port() {
        let mut c = Connection {
            host: "127.0.0.1".into(),
            port: 7474,
            ..Default::default()
        };
        assert_eq!(base_url(&c).unwrap().as_str(), "http://127.0.0.1:7474/");
        c.tls = Some(true);
        assert_eq!(base_url(&c).unwrap().as_str(), "https://127.0.0.1:7474/");
        c.host = "http://example.com/path".into();
        assert!(base_url(&c).is_err());
        c.host = "user@example.com".into();
        assert!(base_url(&c).is_err());
    }

    #[test]
    fn endpoint_routes_by_database() {
        let c = Connection {
            host: "example.com".into(),
            port: 7474,
            ..Default::default()
        };
        assert_eq!(
            endpoint(&c, "neo4j").unwrap().as_str(),
            "http://example.com:7474/db/neo4j/tx/commit"
        );
        assert_eq!(
            endpoint(&c, "system").unwrap().as_str(),
            "http://example.com:7474/db/system/tx/commit"
        );
        assert_eq!(
            endpoint(&c, "").unwrap().as_str(),
            "http://example.com:7474/db/data/transaction/commit"
        );
    }

    #[test]
    fn cells_flatten_graph_objects_and_protect_integers() {
        let value = json!({
            "elementId": "4:abc:1",
            "labels": ["Person"],
            "properties": { "name": "Ada", "age": 36 }
        });
        let rendered = cell(&value).as_str().unwrap().to_owned();
        assert!(rendered.contains("\"kind\":\"node\""));
        assert!(rendered.contains("\"name\":\"Ada\""));
        assert!(cell(&json!([1, 2])).is_string());
        assert!(cell(&json!(9_007_199_254_740_993_i64)).is_string());
        assert_eq!(cell(&json!(42)), json!(42));
    }

    #[test]
    fn metadata_parses_names_and_schema_types() {
        let value = json!({
            "results": [{ "columns": ["label"], "data": [
                { "row": ["Person"] }, { "row": ["Company"] }
            ] }], "errors": []
        });
        assert_eq!(first_column(&value).unwrap(), ["Person", "Company"]);
        let schema = json!({
            "results": [{ "data": [
                { "row": ["name", ["STRING"], false] }
            ] }], "errors": []
        });
        let columns = schema_columns(&schema);
        assert_eq!(columns[0].name, "name");
        assert_eq!(columns[0].data_type, "STRING");
        assert!(columns[0].nullable);
    }

    #[tokio::test]
    async fn live_full_feature_flow() {
        let Some(c) = conn_from_env() else { return };
        const LABEL: &str = "OrbitDataTest";
        const REL: &str = "ORBIT_DEMO";

        // 1. 连接测试与库列表
        assert!(test(&c).await.unwrap().contains("成功"));
        assert!(list_databases(&c)
            .await
            .unwrap()
            .iter()
            .any(|n| n == "neo4j"));

        // 2. 写入测试数据并保留（幂等 MERGE，可重复运行）
        statement(&c, "neo4j", &format!(
            "MERGE (a:{LABEL} {{id: 1, name: 'Alpha'}}) MERGE (b:{LABEL} {{id: 2, name: 'Beta'}}) MERGE (a)-[:{REL} {{since: 2026}}]->(b)"
        )).await.unwrap();

        // 3. 对象树：节点标签 / 关系类型 / 属性字段
        let tables = list_tables(&c, "neo4j").await.unwrap();
        assert!(tables
            .iter()
            .any(|t| t.name == LABEL && t.table_type == "node"));
        assert!(tables
            .iter()
            .any(|t| t.name == REL && t.table_type == "relationship"));
        let columns = list_columns(&c, "neo4j", LABEL).await.unwrap();
        assert!(columns.iter().any(|col| col.name == "id"));
        assert!(columns.iter().any(|col| col.name == "name"));

        // 4. Cypher 查询：标量、节点折叠与行数限制
        let result = query(
            &c,
            "neo4j",
            &format!("MATCH (n:{LABEL}) RETURN n.id AS id, n.name AS name, n AS node ORDER BY id"),
            100,
        )
        .await
        .unwrap();
        assert_eq!(result.row_count, 2);
        assert!(result.columns.contains(&"node".to_string()));
        // Neo4j 3.x HTTP 行格式直接返回属性 map，4+/5 返回带 labels/properties 的实体对象
        let node_cell = result.rows[0][2].as_str().unwrap();
        assert!(node_cell.contains("\"kind\":\"node\"") || node_cell.contains("Alpha"));
        let limited = query(
            &c,
            "neo4j",
            &format!("MATCH (n:{LABEL}) RETURN n.id AS id ORDER BY id"),
            1,
        )
        .await
        .unwrap();
        assert_eq!(limited.row_count, 1);

        // 5. 关系查询与写入确认（写后还原，保留原始数据）
        let rel = query(
            &c,
            "neo4j",
            &format!("MATCH ()-[r:{REL}]->() RETURN r.since AS since, r AS edge"),
            10,
        )
        .await
        .unwrap();
        assert_eq!(rel.row_count, 1);
        let edge_cell = rel.rows[0][1].as_str().unwrap();
        assert!(edge_cell.contains("\"kind\":\"relationship\"") || edge_cell.contains("2026"));
        statement(
            &c,
            "neo4j",
            &format!("MATCH (n:{LABEL} {{id: 1}}) SET n.name = 'Alpha (updated)' RETURN n.name"),
        )
        .await
        .unwrap();
        statement(
            &c,
            "neo4j",
            &format!("MATCH (n:{LABEL} {{id: 1}}) SET n.name = 'Alpha' RETURN n.name"),
        )
        .await
        .unwrap();
        println!("Neo4j 全流程测试通过：标签 {LABEL} 与关系 {REL}（2 个节点、1 条边）已保留");
    }
}
