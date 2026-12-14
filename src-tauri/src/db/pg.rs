use futures_util::TryStreamExt;
use sqlx::postgres::{PgPoolOptions, PgRow};
use sqlx::{Column, Executor, Row, Statement, ValueRef};
use std::sync::Arc;
use std::time::Instant;
use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use super::{ColumnInfo, QueryResult, TableInfo};
use crate::config::Connection;

fn enc(s: &str) -> String {
    urlencoding::encode(s).into_owned()
}

/// 连接句柄：TLS 直连隧道需随连接池一同释放
pub struct PgHandle {
    pool: sqlx::postgres::PgPool,
    tunnel: Option<JoinHandle<()>>,
}

impl std::ops::Deref for PgHandle {
    type Target = sqlx::postgres::PgPool;
    fn deref(&self) -> &Self::Target {
        &self.pool
    }
}

impl Drop for PgHandle {
    fn drop(&mut self) {
        if let Some(task) = self.tunnel.take() {
            task.abort();
        }
    }
}

fn pool_options() -> PgPoolOptions {
    PgPoolOptions::new()
        .max_connections(4)
        .acquire_timeout(std::time::Duration::from_secs(10))
}

fn db_name(c: &Connection, database: &str) -> String {
    if !database.is_empty() {
        database.to_string()
    } else if !c.database.is_empty() {
        c.database.clone()
    } else {
        "postgres".to_string()
    }
}

fn conn_url(c: &Connection, host: &str, port: u16, db: &str, ssl_mode: Option<&str>) -> String {
    let url = format!(
        "postgres://{}:{}@{}:{}/{}",
        enc(&c.username),
        enc(&c.password),
        host,
        port,
        enc(db)
    );
    match ssl_mode {
        Some(mode) => format!("{url}?sslmode={mode}"),
        None => url,
    }
}

pub async fn connect(c: &Connection, database: &str) -> Result<PgHandle, String> {
    let db = db_name(c, database);
    // TLS：require 只加密不校验证书（适配自签 / 未包含当前 IP 的证书），
    // verify-full 同时校验证书链与主机名（支持证书 SAN 中的 IP 地址）
    let ssl_mode = match c.tls {
        Some(true) if c.tls_skip_verify => Some("require"),
        Some(true) => Some("verify-full"),
        Some(false) => Some("disable"),
        None => None,
    };
    let url = conn_url(c, &c.host, c.port, &db, ssl_mode);
    match pool_options().connect(&url).await {
        Ok(pool) => Ok(PgHandle { pool, tunnel: None }),
        // 部分网关在 TLS 终止后要求直接发送 StartupMessage，不支持标准 SSLRequest 协商，
        // 会在收到 8 字节 SSLRequest 时直接断开；此时改走本机 TLS 隧道重试
        Err(e) if c.tls == Some(true) && is_handshake_reset(&e) => {
            connect_via_tls_tunnel(c, &db).await
        }
        Err(e) => Err(format!("PostgreSQL 连接失败: {e}")),
    }
}

fn is_handshake_reset(e: &sqlx::Error) -> bool {
    // 同一类错误在不同平台 / 语言环境下的文案不同：Windows 中文为
    // 「远程主机强迫关闭了一个现有的连接。(os error 10054)」，英文为
    // "An existing connection was forcibly closed by the remote host"。
    // 统一转为小写并按关键字 + Winsock 错误码匹配，避免漏判导致 TLS 隧道不生效。
    let msg = e.to_string().to_lowercase();
    [
        "connection reset by peer",
        "connection reset",
        "connection aborted",
        "unexpected eof",
        "server closed the connection",
        "broken pipe",
        "forcibly closed",
        "远程主机强迫关闭",
        "现有的连接",
        "os error 10053",
        "os error 10054",
    ]
    .iter()
    .any(|k| msg.contains(k))
}

/// 本机随机端口上的 TCP → TLS 转发：sqlx 以明文说 PG 协议，由隧道包进 TLS 通道。
/// 适用于 TLS 终止型代理（先 TLS 握手，之后直接收 StartupMessage）。
async fn connect_via_tls_tunnel(c: &Connection, db: &str) -> Result<PgHandle, String> {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|e| format!("PostgreSQL 连接失败: 无法建立本地 TLS 隧道: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("PostgreSQL 连接失败: 无法获取隧道端口: {e}"))?
        .port();
    let server_name = rustls::pki_types::ServerName::try_from(c.host.clone())
        .map_err(|e| format!("PostgreSQL 连接失败: 主机名非法: {e}"))?;
    let host = c.host.clone();
    let remote_port = c.port;
    let skip_verify = c.tls_skip_verify;
    // 记录隧道内最后一次失败原因：证书校验失败等信息默认会被 sqlx 的
    // 「连接被重置」掩盖，需要在最终错误里回传给用户。
    let tunnel_error = Arc::new(std::sync::Mutex::new(None::<String>));
    let tunnel_error_task = tunnel_error.clone();

    let task = tokio::spawn(async move {
        while let Ok((mut inbound, _)) = listener.accept().await {
            let server_name = server_name.clone();
            let host = host.clone();
            let tunnel_error = tunnel_error_task.clone();
            tokio::spawn(async move {
                let remember = |e: String| {
                    if let Ok(mut slot) = tunnel_error.lock() {
                        *slot = Some(e);
                    }
                };
                let outbound = match TcpStream::connect((host.as_str(), remote_port)).await {
                    Ok(stream) => stream,
                    Err(e) => {
                        remember(format!("连接 {host}:{remote_port} 失败: {e}"));
                        return;
                    }
                };
                let mut stream = match tls_connect(outbound, server_name, skip_verify).await {
                    Ok(stream) => stream,
                    Err(e) => {
                        remember(e);
                        return;
                    }
                };
                let _ = copy_bidirectional(&mut inbound, &mut stream).await;
            });
        }
    });

    let url = conn_url(c, "127.0.0.1", port, db, Some("disable"));
    let pool = match pool_options().connect(&url).await {
        Ok(pool) => pool,
        Err(e) => {
            task.abort();
            let hint = tunnel_error.lock().ok().and_then(|slot| slot.clone());
            return Err(match hint {
                Some(hint) => format!(
                    "PostgreSQL 连接失败: {e}\nTLS 隧道: {hint}\n\
                     若服务端使用自签证书，或证书未包含当前访问的 IP / 域名，请勾选「跳过证书校验」"
                ),
                None => format!("PostgreSQL 连接失败: {e}"),
            });
        }
    };
    Ok(PgHandle {
        pool,
        tunnel: Some(task),
    })
}

async fn tls_connect(
    stream: TcpStream,
    server_name: rustls::pki_types::ServerName<'static>,
    skip_verify: bool,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>, String> {
    let config = tls_client_config(skip_verify)?;
    tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(server_name, stream)
        .await
        .map_err(|e| format!("TLS 握手失败: {e}"))
}

fn tls_client_config(skip_verify: bool) -> Result<rustls::ClientConfig, String> {
    // 显式指定 ring provider：不依赖进程级 install_default（单测环境未安装会 panic）
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = if skip_verify {
        rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| format!("TLS 配置失败: {e}"))?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoVerify))
            .with_no_client_auth()
    } else {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| format!("TLS 配置失败: {e}"))?
            .with_root_certificates(roots)
            .with_no_client_auth()
    };
    Ok(config)
}

/// 跳过服务器证书校验（对齐 sqlx 的 sslmode=require）
#[derive(Debug)]
struct NoVerify;

impl rustls::client::danger::ServerCertVerifier for NoVerify {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn format_pg_interval(v: &sqlx::postgres::types::PgInterval) -> String {
    let mut parts = Vec::new();
    if v.months != 0 {
        parts.push(format!("{} mons", v.months));
    }
    if v.days != 0 {
        parts.push(format!("{} days", v.days));
    }
    let micros = v.microseconds;
    let sign = if micros < 0 { "-" } else { "" };
    let abs = micros.unsigned_abs();
    let secs = abs / 1_000_000;
    let frac = abs % 1_000_000;
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    let time = if frac == 0 {
        format!("{sign}{h:02}:{m:02}:{s:02}")
    } else {
        format!("{sign}{h:02}:{m:02}:{s:02}.{frac:06}")
    };
    parts.push(time);
    parts.join(" ")
}

fn cell(row: &PgRow, i: usize) -> serde_json::Value {
    let raw = match row.try_get_raw(i) {
        Ok(v) => v,
        Err(_) => return serde_json::Value::Null,
    };
    if raw.is_null() {
        return serde_json::Value::Null;
    }
    macro_rules! try_get {
        ($t:ty, $conv:expr) => {
            if let Ok(Some(v)) = row.try_get::<Option<$t>, _>(i) {
                let f: fn($t) -> serde_json::Value = $conv;
                return f(v);
            }
        };
    }
    // 按 PostgreSQL 实际类型逐一尝试；int2 / int4 不会自动按 i64 解码，必须单列。
    try_get!(i16, |v| serde_json::json!(v));
    try_get!(i32, |v| serde_json::json!(v));
    try_get!(i64, |v| serde_json::json!(v));
    try_get!(f32, |v| serde_json::json!(v));
    try_get!(f64, |v| serde_json::json!(v));
    try_get!(bool, |v| serde_json::json!(v));
    try_get!(rust_decimal::Decimal, |v| serde_json::json!(v.to_string()));
    try_get!(uuid::Uuid, |v| serde_json::json!(v.to_string()));
    try_get!(chrono::DateTime<chrono::Utc>, |v| serde_json::json!(v.to_rfc3339()));
    try_get!(chrono::DateTime<chrono::FixedOffset>, |v| serde_json::json!(v.to_rfc3339()));
    try_get!(chrono::NaiveDateTime, |v| serde_json::json!(v.to_string()));
    try_get!(chrono::NaiveDate, |v| serde_json::json!(v.to_string()));
    try_get!(chrono::NaiveTime, |v| serde_json::json!(v.to_string()));
    try_get!(sqlx::postgres::types::PgInterval, |v| serde_json::json!(
        format_pg_interval(&v)
    ));
    try_get!(serde_json::Value, |v| v);
    try_get!(String, |v| serde_json::json!(v));
    // PostgreSQL 数组类型（text[] / int2[] / int4[] / int8[] / float4[] / float8[] / bool[] / uuid[]）
    try_get!(Vec<String>, |v| serde_json::json!(v));
    try_get!(Vec<i16>, |v| serde_json::json!(v));
    try_get!(Vec<i32>, |v| serde_json::json!(v));
    try_get!(Vec<i64>, |v| serde_json::json!(v));
    try_get!(Vec<f32>, |v| serde_json::json!(v));
    try_get!(Vec<f64>, |v| serde_json::json!(v));
    try_get!(Vec<bool>, |v| serde_json::json!(v));
    try_get!(Vec<uuid::Uuid>, |v| serde_json::json!(v));
    if let Ok(bytes) = row.try_get::<Vec<u8>, _>(i) {
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        return serde_json::json!(format!("0x{hex}"));
    }
    // 枚举 / XML / 自定义域等 sqlx 未内建解码的类型：读取原始字节，
    // 可打印文本按字符串展示，否则按十六进制展示，避免整列显示成 NULL。
    if let Ok(bytes) = row.try_get_unchecked::<Vec<u8>, _>(i) {
        if let Ok(text) = std::str::from_utf8(&bytes) {
            if !text.is_empty() && text.chars().all(|c| !c.is_control() || c == '\n' || c == '\t') {
                return serde_json::json!(text);
            }
        }
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        return serde_json::json!(format!("0x{hex}"));
    }
    serde_json::Value::Null
}

pub async fn test(c: &Connection) -> Result<String, String> {
    let pool = connect(c, "").await?;
    sqlx::query("SELECT 1")
        .execute(&*pool)
        .await
        .map_err(|e| format!("测试查询失败: {e}"))?;
    Ok("连接成功".into())
}

pub async fn list_databases(c: &Connection) -> Result<Vec<String>, String> {
    let pool = connect(c, "").await?;
    let rows =
        sqlx::query("SELECT datname FROM pg_database WHERE NOT datistemplate ORDER BY datname")
            .fetch_all(&*pool)
            .await
            .map_err(|e| format!("获取数据库列表失败: {e}"))?;
    Ok(rows
        .iter()
        .map(|r| cell(r, 0).as_str().unwrap_or_default().to_string())
        .collect())
}

/// 表 / 视图 / 物化视图列表：覆盖当前 schema 之外的用户 schema，非当前 schema 用 `schema.table` 展示
pub async fn list_tables(c: &Connection, database: &str) -> Result<Vec<TableInfo>, String> {
    let pool = connect(c, database).await?;
    let rows = sqlx::query(
        "SELECT CASE WHEN n.nspname = COALESCE(current_schema(), 'public') \
                     THEN cl.relname ELSE n.nspname || '.' || cl.relname END AS name, \
                CASE cl.relkind WHEN 'v' THEN 'view' WHEN 'm' THEN 'matview' ELSE 'table' END AS type, \
                obj_description(cl.oid, 'pg_class') AS comment \
         FROM pg_catalog.pg_class cl \
         JOIN pg_catalog.pg_namespace n ON n.oid = cl.relnamespace \
         WHERE cl.relkind IN ('r', 'p', 'v', 'm', 'f') \
           AND n.nspname NOT IN ('pg_catalog', 'information_schema') \
           AND n.nspname NOT LIKE 'pg\\_toast%' AND n.nspname NOT LIKE 'pg\\_temp%' \
         ORDER BY (n.nspname <> COALESCE(current_schema(), 'public')), n.nspname, cl.relname",
    )
    .fetch_all(&*pool)
    .await
    .map_err(|e| format!("获取表列表失败: {e}"))?;
    Ok(rows
        .iter()
        .map(|r| TableInfo {
            name: cell(r, 0).as_str().unwrap_or_default().to_string(),
            table_type: cell(r, 1).as_str().unwrap_or("table").to_string(),
            comment: cell(r, 2).as_str().unwrap_or_default().to_string(),
        })
        .collect())
}

pub async fn list_columns(
    c: &Connection,
    database: &str,
    table: &str,
) -> Result<Vec<ColumnInfo>, String> {
    let pool = connect(c, database).await?;
    // 非当前 schema 的表以 schema.table 形式传入，拆开后按 schema 精确定位
    let (schema, name) = match table.split_once('.') {
        Some((s, t)) if !s.is_empty() && !t.is_empty() => (Some(s), t),
        _ => (None, table),
    };
    let rows = sqlx::query(
        "SELECT a.attname::text AS column_name, \
                pg_catalog.format_type(a.atttypid, a.atttypmod) AS data_type, \
                CASE WHEN a.attnotnull THEN 'NO' ELSE 'YES' END AS is_nullable, \
                CASE WHEN pk.attnum IS NOT NULL THEN 'PRI' ELSE '' END AS column_key, \
                COALESCE(pg_catalog.col_description(a.attrelid, a.attnum), '') AS comment \
         FROM pg_catalog.pg_attribute a \
         JOIN pg_catalog.pg_class cl ON cl.oid = a.attrelid \
         JOIN pg_catalog.pg_namespace n ON n.oid = cl.relnamespace \
         LEFT JOIN ( \
           SELECT i.indrelid, unnest(i.indkey::smallint[]) AS attnum \
           FROM pg_catalog.pg_index i WHERE i.indisprimary \
         ) pk ON pk.indrelid = a.attrelid AND pk.attnum = a.attnum \
         WHERE cl.relname = $1 \
           AND n.nspname = COALESCE($2, COALESCE(current_schema(), 'public')) \
           AND a.attnum > 0 AND NOT a.attisdropped \
         ORDER BY a.attnum",
    )
    .bind(name)
    .bind(schema)
    .fetch_all(&*pool)
    .await
    .map_err(|e| format!("获取列信息失败: {e}"))?;
    Ok(rows
        .iter()
        .map(|r| ColumnInfo {
            name: cell(r, 0).as_str().unwrap_or_default().to_string(),
            data_type: cell(r, 1).as_str().unwrap_or_default().to_string(),
            nullable: cell(r, 2)
                .as_str()
                .map(|s| s.eq_ignore_ascii_case("YES"))
                .unwrap_or(false),
            key: cell(r, 3).as_str().unwrap_or_default().to_string(),
            comment: cell(r, 4).as_str().unwrap_or_default().to_string(),
        })
        .collect())
}

pub async fn query(
    c: &Connection,
    database: &str,
    sql: &str,
    limit: usize,
) -> Result<QueryResult, String> {
    let pool = connect(c, database).await?;
    let start = Instant::now();
    // 先用 prepare 拿到结果列描述：0 行结果也能显示表头（否则前端只能展示空白）。
    let described: Vec<String> = match (&*pool).prepare(sql).await {
        Ok(stmt) => stmt.columns().iter().map(|col| col.name().to_string()).collect(),
        Err(_) => Vec::new(),
    };
    // 流式读取，达到行数上限即停止：避免大表 / 无 LIMIT 查询把全部结果读进内存。
    let mut stream = sqlx::query(sql).fetch(&*pool);
    let mut columns = Vec::new();
    let mut out: Vec<Vec<serde_json::Value>> = Vec::new();
    while let Some(row) = stream
        .try_next()
        .await
        .map_err(|e| format!("查询失败: {e}"))?
    {
        if out.len() >= limit {
            break;
        }
        if columns.is_empty() {
            columns = row
                .columns()
                .iter()
                .map(|col| col.name().to_string())
                .collect();
        }
        out.push((0..columns.len()).map(|i| cell(&row, i)).collect());
    }
    if columns.is_empty() {
        columns = described;
    }
    Ok(QueryResult {
        columns,
        row_count: out.len(),
        rows: out,
        duration_ms: start.elapsed().as_millis() as u64,
    })
}

/// 按主键批量提交结果集修改：同一事务内逐行 UPDATE，失败整体回滚
pub async fn update_rows(
    c: &Connection,
    database: &str,
    table: &str,
    rows: &[super::RowUpdate],
) -> Result<usize, String> {
    let target = super::qualified_name(super::Quote::Double, "", table);
    let pool = connect(c, database).await?;
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| format!("开启事务失败: {e}"))?;
    let mut affected = 0usize;
    for row in rows {
        let sql = super::update_statement(
            "UPDATE",
            &target,
            "SET",
            row,
            super::Quote::Double,
            false,
            false,
            true,
        )?;
        let result = sqlx::query(&sql)
            .execute(&mut *tx)
            .await
            .map_err(|e| format!("更新失败: {e}"))?;
        affected += result.rows_affected() as usize;
    }
    tx.commit()
        .await
        .map_err(|e| format!("提交事务失败: {e}"))?;
    Ok(affected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{GridCell, RowUpdate};
    use serde_json::json;

    fn conn_from_env() -> Option<Connection> {
        let host = std::env::var("PG_TEST_HOST").ok()?;
        Some(Connection {
            id: "pg-live-test".into(),
            name: "PostgreSQL 测试".into(),
            db_type: "postgres".into(),
            host,
            port: std::env::var("PG_TEST_PORT")
                .ok()
                .and_then(|p| p.parse().ok())
                .unwrap_or(5432),
            username: std::env::var("PG_TEST_USER").unwrap_or_default(),
            password: std::env::var("PG_TEST_PASSWORD").unwrap_or_default(),
            database: std::env::var("PG_TEST_DATABASE").unwrap_or_else(|_| "postgres".into()),
            tls: Some(
                std::env::var("PG_TEST_TLS")
                    .map(|v| v == "1")
                    .unwrap_or(false),
            ),
            tls_skip_verify: std::env::var("PG_TEST_TLS_SKIP_VERIFY")
                .map(|v| v == "1")
                .unwrap_or(false),
            ..Default::default()
        })
    }

    async fn exec(c: &Connection, db: &str, sql: &str) {
        query(c, db, sql, 1)
            .await
            .unwrap_or_else(|e| panic!("执行失败: {sql}\n{e}"));
    }

    /// 真实实例联调：通过 PG_TEST_HOST 等环境变量提供连接信息，默认跳过。
    /// 覆盖：连接测试 / 库列表 / 表-视图-物化视图 / 列元数据(类型/主键/注释) / 查询与取值 /
    /// 结果集按主键更新 / 结构 SQL / 索引 SQL / EXPLAIN / 行计数 / 建库删库 / 建表删表。
    /// 测试夹具保留在 orbitdata_it schema 中，便于人工复核。
    #[tokio::test]
    #[ignore = "需要 PG_TEST_HOST 指向真实 PostgreSQL 实例"]
    async fn live_smoke() {
        let Some(c) = conn_from_env() else {
            return;
        };
        let db = c.database.clone();

        assert_eq!(test(&c).await.expect("连接测试失败"), "连接成功");
        let version = query(&c, &db, "SELECT version()", 1)
            .await
            .expect("版本查询失败");
        println!(
            "PostgreSQL 版本: {}",
            version.rows[0][0].as_str().unwrap_or_default()
        );

        let dbs = list_databases(&c).await.expect("库列表失败");
        assert!(dbs.contains(&db), "库列表缺少 {db}: {dbs:?}");

        // 夹具：跨 schema 的表 / 视图 / 物化视图 / 注释 / 索引 / 多类型列
        for sql in [
            "DROP MATERIALIZED VIEW IF EXISTS orbitdata_it.orbitdata_pg_mv",
            "DROP VIEW IF EXISTS orbitdata_it.orbitdata_pg_view",
            "DROP TABLE IF EXISTS orbitdata_it.orbitdata_pg_types",
            "DROP TABLE IF EXISTS public.orbitdata_pg_public",
            "DROP SCHEMA IF EXISTS orbitdata_it CASCADE",
            "CREATE SCHEMA orbitdata_it",
            "CREATE TABLE orbitdata_it.orbitdata_pg_types (\
               id bigserial PRIMARY KEY, name varchar(64) NOT NULL, price numeric(10,2), \
               active boolean DEFAULT true, created_at timestamptz DEFAULT now(), \
               payload jsonb, tags text[])",
            "COMMENT ON TABLE orbitdata_it.orbitdata_pg_types IS '类型测试表'",
            "COMMENT ON COLUMN orbitdata_it.orbitdata_pg_types.price IS '单价'",
            "CREATE INDEX orbitdata_pg_types_name_idx ON orbitdata_it.orbitdata_pg_types (name)",
            "INSERT INTO orbitdata_it.orbitdata_pg_types (name, price, active, payload, tags) VALUES \
               ('alpha', 12.50, true, '{\"k\": 1}'::jsonb, ARRAY['a','b']), \
               ('beta', NULL, false, NULL, NULL)",
            "CREATE VIEW orbitdata_it.orbitdata_pg_view AS SELECT id, name FROM orbitdata_it.orbitdata_pg_types",
            "CREATE MATERIALIZED VIEW orbitdata_it.orbitdata_pg_mv AS \
               SELECT count(*)::bigint AS total FROM orbitdata_it.orbitdata_pg_types",
            "CREATE TABLE public.orbitdata_pg_public (id int PRIMARY KEY, note text)",
        ] {
            exec(&c, &db, sql).await;
        }

        // 表 / 视图 / 物化视图
        let tables = list_tables(&c, &db).await.expect("表列表失败");
        let kind_of = |name: &str| {
            tables
                .iter()
                .find(|t| t.name == name)
                .map(|t| t.table_type.as_str())
                .unwrap_or_else(|| {
                    panic!(
                        "缺少 {name}: {:?}",
                        tables.iter().map(|t| &t.name).collect::<Vec<_>>()
                    )
                })
        };
        assert_eq!(kind_of("orbitdata_it.orbitdata_pg_types"), "table");
        assert_eq!(kind_of("orbitdata_it.orbitdata_pg_view"), "view");
        assert_eq!(kind_of("orbitdata_it.orbitdata_pg_mv"), "matview");
        // 当前 schema 的表不带前缀，非当前 schema 带 schema 前缀
        let cur_schema = query(&c, &db, "SELECT current_schema()", 1)
            .await
            .expect("current_schema 失败")
            .rows[0][0]
            .as_str()
            .unwrap_or("public")
            .to_string();
        let public_ref = if cur_schema == "public" {
            "orbitdata_pg_public".to_string()
        } else {
            "public.orbitdata_pg_public".to_string()
        };
        assert_eq!(kind_of(&public_ref), "table");

        // 列元数据：类型 / 可空 / 主键 / 注释
        let cols = list_columns(&c, &db, "orbitdata_it.orbitdata_pg_types")
            .await
            .expect("列信息失败");
        let col = |name: &str| {
            cols.iter()
                .find(|c| c.name == name)
                .unwrap_or_else(|| panic!("缺少列 {name}"))
        };
        assert_eq!(cols.len(), 7);
        assert_eq!(col("id").data_type, "bigint");
        assert_eq!(col("id").key, "PRI");
        assert!(!col("id").nullable);
        assert_eq!(col("name").data_type, "character varying(64)");
        assert!(!col("name").nullable);
        assert_eq!(col("price").data_type, "numeric(10,2)");
        assert_eq!(col("price").comment, "单价");
        assert_eq!(col("payload").data_type, "jsonb");
        assert_eq!(col("tags").data_type, "text[]");
        // 不带 schema 前缀时按当前 schema 查（公开表）
        let public_cols = list_columns(&c, &db, &public_ref)
            .await
            .expect("公开表列信息失败");
        assert_eq!(public_cols.len(), 2);
        assert_eq!(public_cols[0].key, "PRI");

        // 查询：多类型取值 + 行数上限
        let result = query(
            &c,
            &db,
            "SELECT id, name, price, active, payload, tags FROM orbitdata_it.orbitdata_pg_types ORDER BY id",
            100,
        )
        .await
        .expect("查询失败");
        assert_eq!(result.row_count, 2);
        assert_eq!(result.columns[1], "name");
        assert_eq!(result.rows[0][1], serde_json::json!("alpha"));
        assert_eq!(result.rows[0][2], serde_json::json!("12.50"));
        assert_eq!(result.rows[0][3], serde_json::json!(true));
        assert_eq!(result.rows[0][4], serde_json::json!({"k": 1}));
        assert_eq!(result.rows[0][5], serde_json::json!(["a", "b"]));
        let limited = query(
            &c,
            &db,
            "SELECT id FROM orbitdata_it.orbitdata_pg_types ORDER BY id",
            1,
        )
        .await
        .expect("限量查询失败");
        assert_eq!(limited.row_count, 1);

        // 结果集按主键更新（非 public schema 的限定名）
        let affected = update_rows(
            &c,
            &db,
            "orbitdata_it.orbitdata_pg_types",
            &[RowUpdate {
                keys: vec![GridCell {
                    column: "id".into(),
                    value: serde_json::json!(1),
                }],
                values: vec![GridCell {
                    column: "name".into(),
                    value: serde_json::json!("alpha-updated"),
                }],
            }],
        )
        .await
        .expect("更新失败");
        assert_eq!(affected, 1);
        let updated = query(
            &c,
            &db,
            "SELECT name FROM orbitdata_it.orbitdata_pg_types WHERE id = 1",
            1,
        )
        .await
        .expect("回查失败");
        assert_eq!(updated.rows[0][0], serde_json::json!("alpha-updated"));

        // 右键菜单：查看结构 / 索引 / EXPLAIN / 行计数
        let structure = query(
            &c,
            &db,
            "SELECT column_name, data_type, is_nullable, column_default \
             FROM information_schema.columns \
             WHERE table_schema = 'orbitdata_it' AND table_name = 'orbitdata_pg_types' \
             ORDER BY ordinal_position",
            100,
        )
        .await
        .expect("查看结构失败");
        assert_eq!(structure.row_count, 7);
        let indexes = query(
            &c,
            &db,
            "SELECT indexname, indexdef FROM pg_indexes \
             WHERE schemaname = 'orbitdata_it' AND tablename = 'orbitdata_pg_types' ORDER BY indexname",
            100,
        )
        .await
        .expect("索引查询失败");
        assert!(indexes
            .rows
            .iter()
            .any(|r| r[0] == serde_json::json!("orbitdata_pg_types_pkey")));
        assert!(indexes
            .rows
            .iter()
            .any(|r| r[0] == serde_json::json!("orbitdata_pg_types_name_idx")));
        let plan = query(
            &c,
            &db,
            "EXPLAIN SELECT * FROM orbitdata_it.orbitdata_pg_types",
            100,
        )
        .await
        .expect("EXPLAIN 失败");
        assert!(plan.row_count > 0);
        let count = query(
            &c,
            &db,
            "SELECT COUNT(*) FROM orbitdata_it.orbitdata_pg_types",
            1,
        )
        .await
        .expect("行计数失败");
        assert_eq!(count.rows[0][0], serde_json::json!(2));

        // 建库 / 删库 / 建表 / 删表
        exec(&c, &db, "DROP DATABASE IF EXISTS orbitdata_pg_itdb").await;
        exec(&c, &db, "CREATE DATABASE orbitdata_pg_itdb").await;
        let dbs = list_databases(&c).await.expect("库列表失败");
        assert!(dbs.contains(&"orbitdata_pg_itdb".to_string()));
        exec(&c, &db, "DROP DATABASE orbitdata_pg_itdb").await;
        exec(
            &c,
            &db,
            "CREATE TABLE orbitdata_it.orbitdata_pg_created (id serial PRIMARY KEY, v text)",
        )
        .await;
        let tables = list_tables(&c, &db).await.expect("表列表失败");
        assert!(tables
            .iter()
            .any(|t| t.name == "orbitdata_it.orbitdata_pg_created"));
        exec(&c, &db, "DROP TABLE orbitdata_it.orbitdata_pg_created").await;
    }

    /// 演示数据：在 orbitdata_demo schema 下建表 / 视图 / 物化视图 / 索引并写入样例数据，
    /// 另在 public 下留一张表用于验证「当前 schema 不带前缀」的展示。可重复执行（先删后建）。
    #[tokio::test]
    #[ignore = "需要 PG_TEST_HOST 指向真实 PostgreSQL 实例"]
    async fn seed_demo_data() {
        let Some(c) = conn_from_env() else {
            return;
        };
        let db = c.database.clone();

        for sql in [
            "DROP SCHEMA IF EXISTS orbitdata_demo CASCADE",
            "CREATE SCHEMA orbitdata_demo",
            "CREATE TABLE orbitdata_demo.customers (\
               id serial PRIMARY KEY, name text NOT NULL, email text UNIQUE, \
               level text NOT NULL DEFAULT 'basic', balance numeric(12,2) NOT NULL DEFAULT 0, \
               tags text[], active boolean NOT NULL DEFAULT true, profile jsonb, \
               created_at timestamptz NOT NULL DEFAULT now())",
            "COMMENT ON TABLE orbitdata_demo.customers IS '演示客户表'",
            "COMMENT ON COLUMN orbitdata_demo.customers.level IS '客户等级：basic / silver / gold'",
            "COMMENT ON COLUMN orbitdata_demo.customers.balance IS '账户余额（元）'",
            "CREATE TABLE orbitdata_demo.orders (\
               id bigserial PRIMARY KEY, customer_id int NOT NULL REFERENCES orbitdata_demo.customers(id), \
               amount numeric(12,2) NOT NULL, status text NOT NULL, \
               created_at timestamptz NOT NULL DEFAULT now())",
            "COMMENT ON COLUMN orbitdata_demo.orders.status IS '订单状态：pending / paid / shipped / done / cancelled'",
            "CREATE INDEX orbitdata_demo_orders_customer_idx ON orbitdata_demo.orders (customer_id)",
            "INSERT INTO orbitdata_demo.customers (name, email, level, balance, tags, active, profile) \
             SELECT '客户' || i, 'user' || i || '@example.com', \
                    (ARRAY['basic','silver','gold'])[1 + i % 3], \
                    round((random() * 10000)::numeric, 2), \
                    ARRAY['tag' || (i % 5), 'demo'], i % 7 <> 0, \
                    jsonb_build_object('city', (ARRAY['北京','上海','深圳','杭州','成都'])[1 + i % 5], 'age', 20 + i % 40) \
             FROM generate_series(1, 30) AS i",
            "INSERT INTO orbitdata_demo.orders (customer_id, amount, status, created_at) \
             SELECT 1 + (i % 30), round((random() * 500 + 10)::numeric, 2), \
                    (ARRAY['pending','paid','shipped','done','cancelled'])[1 + i % 5], \
                    now() - (i || ' hours')::interval \
             FROM generate_series(1, 120) AS i",
            "CREATE VIEW orbitdata_demo.v_customer_stats AS \
             SELECT c.id, c.name, c.level, count(o.id) AS order_count, \
                    COALESCE(sum(o.amount), 0)::numeric(14,2) AS total_amount \
             FROM orbitdata_demo.customers c \
             LEFT JOIN orbitdata_demo.orders o ON o.customer_id = c.id \
             GROUP BY c.id, c.name, c.level",
            "CREATE MATERIALIZED VIEW orbitdata_demo.mv_daily_orders AS \
             SELECT date_trunc('day', created_at)::date AS day, count(*) AS order_count, \
                    sum(amount)::numeric(14,2) AS amount \
             FROM orbitdata_demo.orders GROUP BY 1",
            "CREATE INDEX mv_daily_orders_day_idx ON orbitdata_demo.mv_daily_orders (day)",
            "DROP TABLE IF EXISTS public.orbitdata_demo_public",
            "CREATE TABLE public.orbitdata_demo_public (\
               id int PRIMARY KEY, note text, updated_at timestamptz DEFAULT now())",
            "INSERT INTO public.orbitdata_demo_public (id, note) \
             SELECT i, '当前 schema 演示数据 #' || i FROM generate_series(1, 5) AS i",
        ] {
            exec(&c, &db, sql).await;
        }

        let tables = list_tables(&c, &db).await.expect("表列表失败");
        let has = |name: &str, kind: &str| {
            let t = tables.iter().find(|t| t.name == name);
            assert_eq!(
                t.map(|t| t.table_type.as_str()),
                Some(kind),
                "缺少 {name}（{kind}）"
            );
        };
        has("orbitdata_demo.customers", "table");
        has("orbitdata_demo.orders", "table");
        has("orbitdata_demo.v_customer_stats", "view");
        has("orbitdata_demo.mv_daily_orders", "matview");

        let count = |sql: &'static str| async {
            query(&c, &db, sql, 1).await.expect("计数失败").rows[0][0].clone()
        };
        assert_eq!(
            count("SELECT COUNT(*) FROM orbitdata_demo.customers").await,
            serde_json::json!(30)
        );
        assert_eq!(
            count("SELECT COUNT(*) FROM orbitdata_demo.orders").await,
            serde_json::json!(120)
        );
        assert_eq!(
            count("SELECT COUNT(*) FROM orbitdata_demo.v_customer_stats").await,
            serde_json::json!(30)
        );
        assert_eq!(
            count("SELECT COUNT(*) FROM orbitdata_demo.mv_daily_orders").await,
            serde_json::json!(6)
        );

        let cols = list_columns(&c, &db, "orbitdata_demo.customers")
            .await
            .expect("列信息失败");
        assert_eq!(cols.len(), 9);
        assert_eq!(cols[0].key, "PRI");
        assert_eq!(cols[3].comment, "客户等级：basic / silver / gold");

        println!(
            "演示数据已就绪：schema=orbitdata_demo，customers 30 行 / orders 120 行 / 视图 1 / 物化视图 1；public.orbitdata_demo_public 5 行"
        );
    }

    /// 真实实例类型与边界联调：通过 PG_TEST_HOST 等环境变量提供连接信息，默认跳过。
    /// 覆盖：int2 / int4 / int8 / real / double / numeric / bool / text / uuid / json /
    /// jsonb / timestamp / timestamptz / date / time / interval / bytea / 多维数组 /
    /// 枚举 / 自定义 schema 表视图物化视图 / 0 行结果表头 / 行数上限 /
    /// 结果集更新与事务回滚 / 中文与保留字标识符 / 建库删库 / 错误路径。
    /// 测试 schema `orbitdata_it2` 会重建并保留，便于人工复核。
    #[tokio::test]
    #[ignore = "需要 PG_TEST_HOST 指向真实 PostgreSQL 实例"]
    async fn live_type_and_edge_flow() {
        let Some(c) = conn_from_env() else {
            return;
        };
        let db = c.database.clone();

        assert_eq!(test(&c).await.expect("连接测试失败"), "连接成功");
        let version = query(&c, &db, "SELECT version()", 1)
            .await
            .expect("版本查询失败");
        println!(
            "PostgreSQL 版本: {}",
            version.rows[0][0].as_str().unwrap_or_default()
        );
        let dbs = list_databases(&c).await.expect("库列表失败");
        assert!(dbs.contains(&db), "库列表缺少 {db}: {dbs:?}");
        assert!(
            !dbs.iter().any(|d| d == "template0" || d == "template1"),
            "模板库不应出现在库列表: {dbs:?}"
        );

        // 连接失败路径：错误的库名 / 密码应返回明确错误
        let mut bad_db = c.clone();
        bad_db.database = "orbitdata_no_such_db".into();
        let err = test(&bad_db).await.expect_err("不存在的库不应连接成功");
        assert!(err.contains("PostgreSQL 连接失败"), "错误信息: {err}");
        let mut bad_pw = c.clone();
        bad_pw.password = format!("{}-wrong", c.password);
        let err = test(&bad_pw).await.expect_err("错误密码不应连接成功");
        assert!(err.contains("PostgreSQL 连接失败"), "错误信息: {err}");

        for sql in [
            "DROP SCHEMA IF EXISTS orbitdata_it2 CASCADE",
            "CREATE SCHEMA orbitdata_it2",
            "CREATE TYPE orbitdata_it2.mood AS ENUM ('happy', 'sad')",
            "CREATE TABLE orbitdata_it2.orbitdata_pg_types (\
               id bigserial PRIMARY KEY, i2 smallint, i4 integer, i8 bigint, \
               f4 real, f8 double precision, num numeric(18,4), flag boolean, \
               txt text, vc varchar(20), uid uuid, js json, jsb jsonb, \
               ts timestamp, tstz timestamptz, d date, t time, iv interval, \
               bin bytea, arr_i2 smallint[], arr_i4 integer[], arr_i8 bigint[], \
               arr_text text[], arr_uuid uuid[], mood orbitdata_it2.mood)",
            "COMMENT ON TABLE orbitdata_it2.orbitdata_pg_types IS 'PG 类型测试表'",
            "COMMENT ON COLUMN orbitdata_it2.orbitdata_pg_types.txt IS '文本列备注'",
            "INSERT INTO orbitdata_it2.orbitdata_pg_types (\
               i2, i4, i8, f4, f8, num, flag, txt, vc, uid, js, jsb, ts, tstz, d, t, iv, bin, \
               arr_i2, arr_i4, arr_i8, arr_text, arr_uuid, mood) VALUES (\
               -32768, 2147483647, 9223372036854775807, 1.5, 2.25, 1234.5678, true, \
               '中文 test ''quote'' \\ backslash', 'vc-值', \
               '123e4567-e89b-12d3-a456-426614174000', \
               '{\"k\": 1, \"中文\": \"值\"}', '{\"a\": [1, 2], \"b\": true}'::jsonb, \
               '2024-01-02 03:04:05.678', '2024-01-02 03:04:05.678+08', \
               '2024-02-29', '23:59:59.123456', '1 year 2 mons 3 days 04:05:06.789', \
               decode('00ff10', 'hex'), ARRAY[-1, 2], ARRAY[3, 4], ARRAY[5, 6], \
               ARRAY['a', '中文'], ARRAY['123e4567-e89b-12d3-a456-426614174001'::uuid], 'happy')",
            "CREATE VIEW orbitdata_it2.orbitdata_pg_view AS \
               SELECT id, txt FROM orbitdata_it2.orbitdata_pg_types",
            "CREATE MATERIALIZED VIEW orbitdata_it2.orbitdata_pg_mv AS \
               SELECT count(*)::bigint AS total FROM orbitdata_it2.orbitdata_pg_types",
            "CREATE UNIQUE INDEX orbitdata_pg_types_vc_uidx ON orbitdata_it2.orbitdata_pg_types (vc)",
        ] {
            exec(&c, &db, sql).await;
        }

        let tables = list_tables(&c, &db).await.expect("表列表失败");
        let kind_of = |name: &str| {
            tables
                .iter()
                .find(|t| t.name == name)
                .unwrap_or_else(|| {
                    panic!(
                        "缺少 {name}: {:?}",
                        tables.iter().map(|t| &t.name).collect::<Vec<_>>()
                    )
                })
        };
        assert_eq!(kind_of("orbitdata_it2.orbitdata_pg_types").table_type, "table");
        assert_eq!(
            kind_of("orbitdata_it2.orbitdata_pg_types").comment,
            "PG 类型测试表"
        );
        assert_eq!(kind_of("orbitdata_it2.orbitdata_pg_view").table_type, "view");
        assert_eq!(
            kind_of("orbitdata_it2.orbitdata_pg_mv").table_type,
            "matview"
        );

        let cols = list_columns(&c, &db, "orbitdata_it2.orbitdata_pg_types")
            .await
            .expect("列信息失败");
        let col = |name: &str| {
            cols.iter()
                .find(|c| c.name == name)
                .unwrap_or_else(|| panic!("缺少列 {name}"))
        };
        assert_eq!(cols.len(), 25);
        assert_eq!(col("id").key, "PRI");
        assert!(!col("id").nullable);
        assert_eq!(col("i2").data_type, "smallint");
        assert_eq!(col("num").data_type, "numeric(18,4)");
        assert_eq!(col("f4").data_type, "real");
        assert_eq!(col("tstz").data_type, "timestamp with time zone");
        assert_eq!(col("t").data_type, "time without time zone");
        assert_eq!(col("iv").data_type, "interval");
        assert_eq!(col("bin").data_type, "bytea");
        assert_eq!(col("arr_i2").data_type, "smallint[]");
        assert_eq!(col("arr_text").data_type, "text[]");
        assert_eq!(col("mood").data_type, "orbitdata_it2.mood");
        assert_eq!(col("txt").comment, "文本列备注");

        let r = query(
            &c,
            &db,
            "SELECT * FROM orbitdata_it2.orbitdata_pg_types",
            100,
        )
        .await
        .expect("类型查询失败");
        assert_eq!(r.row_count, 1);
        assert_eq!(r.columns.len(), 25);
        // 逐类型断言，防止未知类型被静默解码为 NULL
        for (name, value) in r.columns.iter().zip(r.rows[0].iter()) {
            assert_ne!(*value, serde_json::Value::Null, "列 {name} 被解码为 NULL");
        }
        assert_eq!(r.rows[0][1], json!(-32768));
        assert_eq!(r.rows[0][2], json!(2147483647));
        assert_eq!(r.rows[0][3], json!(9223372036854775807i64));
        assert_eq!(r.rows[0][4], json!(1.5));
        assert_eq!(r.rows[0][5], json!(2.25));
        assert_eq!(r.rows[0][6], json!("1234.5678"));
        assert_eq!(r.rows[0][7], json!(true));
        assert_eq!(r.rows[0][8], json!("中文 test 'quote' \\ backslash"));
        assert_eq!(r.rows[0][10], json!("123e4567-e89b-12d3-a456-426614174000"));
        assert_eq!(r.rows[0][11], json!({"k": 1, "中文": "值"}));
        assert_eq!(r.rows[0][12], json!({"a": [1, 2], "b": true}));
        assert!(r.rows[0][13].as_str().unwrap_or("").starts_with("2024-01-02 03:04:05.678"));
        assert!(
            r.rows[0][14].as_str().unwrap_or("").starts_with("2024-01-01T19:04:05.678"),
            "timestamptz: {:?}",
            r.rows[0][14]
        );
        assert_eq!(r.rows[0][15], json!("2024-02-29"));
        assert_eq!(r.rows[0][16], json!("23:59:59.123456"));
        let interval = r.rows[0][17].as_str().unwrap_or("");
        assert!(
            interval.contains("14 mons") && interval.contains("3 days") && interval.contains("04:05:06.789"),
            "interval: {interval}"
        );
        assert_eq!(r.rows[0][18], json!("0x00ff10"));
        assert_eq!(r.rows[0][19], json!([-1, 2]));
        assert_eq!(r.rows[0][20], json!([3, 4]));
        assert_eq!(r.rows[0][21], json!([5, 6]));
        assert_eq!(r.rows[0][22], json!(["a", "中文"]));
        assert_eq!(
            r.rows[0][23],
            json!(["123e4567-e89b-12d3-a456-426614174001"])
        );
        assert_eq!(r.rows[0].last(), Some(&json!("happy")), "枚举应按文本展示");

        // 0 行结果也返回表头
        let empty = query(
            &c,
            &db,
            "SELECT id, txt, arr_text FROM orbitdata_it2.orbitdata_pg_types WHERE false",
            100,
        )
        .await
        .expect("空结果查询失败");
        assert_eq!(empty.row_count, 0);
        assert_eq!(empty.columns, vec!["id", "txt", "arr_text"]);

        // 行数上限
        let limited = query(
            &c,
            &db,
            "SELECT id FROM orbitdata_it2.orbitdata_pg_types",
            1,
        )
        .await
        .expect("限量查询失败");
        assert_eq!(limited.row_count, 1);

        // 结果集更新：文本 / NULL / 布尔
        let affected = update_rows(
            &c,
            &db,
            "orbitdata_it2.orbitdata_pg_types",
            &[RowUpdate {
                keys: vec![GridCell {
                    column: "id".into(),
                    value: json!(1),
                }],
                values: vec![
                    GridCell {
                        column: "txt".into(),
                        value: json!("改后的文本"),
                    },
                    GridCell {
                        column: "num".into(),
                        value: serde_json::Value::Null,
                    },
                    GridCell {
                        column: "flag".into(),
                        value: json!(false),
                    },
                    GridCell {
                        column: "jsb".into(),
                        value: json!({"c": 3}),
                    },
                ],
            }],
        )
        .await
        .expect("结果集更新失败");
        assert_eq!(affected, 1);
        let updated = query(
            &c,
            &db,
            "SELECT txt, num, flag, jsb FROM orbitdata_it2.orbitdata_pg_types WHERE id = 1",
            1,
        )
        .await
        .expect("回查失败");
        assert_eq!(updated.rows[0][0], json!("改后的文本"));
        assert_eq!(updated.rows[0][1], serde_json::Value::Null);
        assert_eq!(updated.rows[0][2], json!(false));
        assert_eq!(updated.rows[0][3], json!({"c": 3}));

        // 事务回滚：第二行触发唯一键冲突，第一行的修改必须回滚
        exec(
            &c,
            &db,
            "INSERT INTO orbitdata_it2.orbitdata_pg_types (txt, vc) VALUES ('second', 'second-vc')",
        )
        .await;
        let err = update_rows(
            &c,
            &db,
            "orbitdata_it2.orbitdata_pg_types",
            &[
                RowUpdate {
                    keys: vec![GridCell {
                        column: "id".into(),
                        value: json!(1),
                    }],
                    values: vec![GridCell {
                        column: "vc".into(),
                        value: json!("rollback-probe"),
                    }],
                },
                RowUpdate {
                    keys: vec![GridCell {
                        column: "id".into(),
                        value: json!(2),
                    }],
                    values: vec![GridCell {
                        column: "vc".into(),
                        value: json!("rollback-probe"),
                    }],
                },
            ],
        )
        .await
        .expect_err("唯一键冲突应返回错误");
        assert!(err.contains("更新失败"), "错误信息: {err}");
        let after = query(
            &c,
            &db,
            "SELECT vc FROM orbitdata_it2.orbitdata_pg_types WHERE id = 1",
            1,
        )
        .await
        .expect("回滚回查失败");
        assert_ne!(after.rows[0][0], json!("rollback-probe"), "事务应整体回滚");

        // NULL 定位条件：UPDATE ... WHERE "id" IS NULL，影响 0 行
        let affected = update_rows(
            &c,
            &db,
            "orbitdata_it2.orbitdata_pg_types",
            &[RowUpdate {
                keys: vec![GridCell {
                    column: "id".into(),
                    value: serde_json::Value::Null,
                }],
                values: vec![GridCell {
                    column: "txt".into(),
                    value: json!("never"),
                }],
            }],
        )
        .await
        .expect("NULL 条件更新不应报错");
        assert_eq!(affected, 0);

        // 索引 / EXPLAIN / 行计数
        let indexes = query(
            &c,
            &db,
            "SELECT indexname FROM pg_indexes \
             WHERE schemaname = 'orbitdata_it2' AND tablename = 'orbitdata_pg_types' \
             ORDER BY indexname",
            100,
        )
        .await
        .expect("索引查询失败");
        let names: Vec<String> = indexes
            .rows
            .iter()
            .map(|r| r[0].as_str().unwrap_or_default().to_string())
            .collect();
        assert!(
            names.iter().any(|n| n == "orbitdata_pg_types_pkey"),
            "缺少主键索引: {names:?}"
        );
        assert!(
            names.iter().any(|n| n == "orbitdata_pg_types_vc_uidx"),
            "缺少唯一索引: {names:?}"
        );
        let plan = query(
            &c,
            &db,
            "EXPLAIN SELECT * FROM orbitdata_it2.orbitdata_pg_types",
            100,
        )
        .await
        .expect("EXPLAIN 失败");
        assert!(plan.row_count > 0);
        let count = query(
            &c,
            &db,
            "SELECT COUNT(*) FROM orbitdata_it2.orbitdata_pg_types",
            1,
        )
        .await
        .expect("行计数失败");
        assert_eq!(count.rows[0][0], json!(2));

        // 中文 / 保留字标识符
        exec(
            &c,
            &db,
            "CREATE TABLE orbitdata_it2.\"订单\" (\"select\" int PRIMARY KEY, \"中文列\" text)",
        )
        .await;
        exec(
            &c,
            &db,
            "INSERT INTO orbitdata_it2.\"订单\" VALUES (1, '初始')",
        )
        .await;
        let cn_cols = list_columns(&c, &db, "orbitdata_it2.订单")
            .await
            .expect("中文表列信息失败");
        assert_eq!(cn_cols.len(), 2);
        assert_eq!(cn_cols[0].name, "select");
        assert_eq!(cn_cols[0].key, "PRI");
        let affected = update_rows(
            &c,
            &db,
            "orbitdata_it2.订单",
            &[RowUpdate {
                keys: vec![GridCell {
                    column: "select".into(),
                    value: json!(1),
                }],
                values: vec![GridCell {
                    column: "中文列".into(),
                    value: json!("已修改"),
                }],
            }],
        )
        .await
        .expect("中文表更新失败");
        assert_eq!(affected, 1);
        let cn = query(
            &c,
            &db,
            "SELECT \"中文列\" FROM orbitdata_it2.\"订单\"",
            1,
        )
        .await
        .expect("中文表回查失败");
        assert_eq!(cn.rows[0][0], json!("已修改"));

        // 建库 / 删库 / 建表 / 删表
        exec(&c, &db, "DROP DATABASE IF EXISTS orbitdata_pg_itdb2").await;
        exec(&c, &db, "CREATE DATABASE orbitdata_pg_itdb2").await;
        let dbs = list_databases(&c).await.expect("库列表失败");
        assert!(dbs.contains(&"orbitdata_pg_itdb2".to_string()));
        exec(&c, &db, "DROP DATABASE orbitdata_pg_itdb2").await;
        exec(
            &c,
            &db,
            "CREATE TABLE orbitdata_it2.orbitdata_pg_created (id serial PRIMARY KEY, v text)",
        )
        .await;
        let tables = list_tables(&c, &db).await.expect("表列表失败");
        assert!(tables
            .iter()
            .any(|t| t.name == "orbitdata_it2.orbitdata_pg_created"));
        exec(&c, &db, "DROP TABLE orbitdata_it2.orbitdata_pg_created").await;

        // 错误路径：不存在的表
        let err = match query(&c, &db, "SELECT * FROM orbitdata_it2.no_such_table", 10).await
        {
            Ok(_) => panic!("不存在的表不应查询成功"),
            Err(e) => e,
        };
        assert!(err.contains("查询失败"), "错误信息: {err}");

        println!(
            "PG 类型与边界联调通过：schema orbitdata_it2（orbitdata_pg_types 2 行 / 视图 1 / 物化视图 1 / 订单 1 行）已保留"
        );
    }
}
