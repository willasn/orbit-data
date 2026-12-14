/// SQL Server 连接器（TDS 协议，基于 tiberius）
///
/// sqlx 自 0.7 起移除 mssql 驱动，SQL Server 走独立连接器，接口与 mysql.rs / pg.rs 保持一致。
/// 层级映射见 CONTEXT_MENU.md 第三节：库级 = database，表级 = schema.table（dbo 省略前缀），列级 = column。
use std::time::{Duration, Instant};
use tiberius::{AuthMethod, Client, ColumnData, Config, EncryptionLevel};
use tokio::net::TcpStream;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};

use super::{ColumnInfo, QueryResult, TableInfo};
use crate::config::Connection;

/// 未限定表名的默认 schema
const DEFAULT_SCHEMA: &str = "dbo";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

type SqlClient = Client<Compat<TcpStream>>;

pub async fn connect(c: &Connection, database: &str) -> Result<SqlClient, String> {
    let db = if !database.is_empty() {
        database.to_string()
    } else if !c.database.is_empty() {
        c.database.clone()
    } else {
        "master".to_string()
    };
    let mut config = Config::new();
    config.host(&c.host);
    config.port(c.port);
    config.database(&db);
    config.authentication(AuthMethod::sql_server(
        c.username.as_str(),
        c.password.as_str(),
    ));
    // TLS：显式关闭时不加密；开启或未设置时保持加密。
    // 未设置 / 勾选跳过校验时接受自签与 IP 证书，否则校验证书链与主机名。
    match c.tls {
        Some(false) => config.encryption(EncryptionLevel::NotSupported),
        Some(true) => {
            config.encryption(EncryptionLevel::Required);
            if c.tls_skip_verify {
                config.trust_cert();
            }
        }
        None => {
            config.encryption(EncryptionLevel::Required);
            config.trust_cert();
        }
    }
    let addr = config.get_addr();
    let tcp = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(&addr))
        .await
        .map_err(|_| format!("SQL Server 连接超时（10 秒）：{addr}"))?
        .map_err(|e| format!("SQL Server 连接失败: {e}"))?;
    tcp.set_nodelay(true)
        .map_err(|e| format!("SQL Server 连接失败: {e}"))?;
    Client::connect(config, tcp.compat_write())
        .await
        .map_err(|e| format!("SQL Server 登录失败: {e}"))
}

/// 执行批处理并取第一个结果集（SQL 编辑器允许一次跑多条语句，只展示首个结果集）
async fn fetch_all(client: &mut SqlClient, sql: &str) -> Result<Vec<tiberius::Row>, String> {
    client
        .simple_query(sql)
        .await
        .map_err(|e| format!("查询失败: {e}"))?
        .into_first_result()
        .await
        .map_err(|e| format!("查询失败: {e}"))
}

fn hex_text(bytes: &[u8]) -> String {
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("0x{hex}")
}

/// 按 chrono 类型读取日期时间列（需 tiberius 的 chrono 特性）
fn chrono_text<'a, T>(row: &'a tiberius::Row, i: usize) -> serde_json::Value
where
    T: tiberius::FromSql<'a> + std::fmt::Display,
{
    match row.try_get::<T, _>(i) {
        Ok(Some(v)) => serde_json::json!(v.to_string()),
        _ => serde_json::Value::Null,
    }
}

/// 单元格解码：直接看 TDS 返回的列数据，避免按类型逐个试探
fn cell(row: &tiberius::Row, i: usize) -> serde_json::Value {
    let data = match row.get_column_data(i) {
        Ok(d) => d,
        Err(_) => return serde_json::Value::Null,
    };
    match data {
        ColumnData::U8(Some(v)) => serde_json::json!(*v),
        ColumnData::I16(Some(v)) => serde_json::json!(*v),
        ColumnData::I32(Some(v)) => serde_json::json!(*v),
        ColumnData::I64(Some(v)) => serde_json::json!(*v),
        ColumnData::F32(Some(v)) => serde_json::json!(*v),
        ColumnData::F64(Some(v)) => serde_json::json!(*v),
        ColumnData::Bit(Some(v)) => serde_json::json!(*v),
        ColumnData::String(Some(v)) => serde_json::json!(v.as_ref()),
        ColumnData::Guid(Some(v)) => serde_json::json!(v.to_string()),
        ColumnData::Binary(Some(v)) => serde_json::json!(hex_text(v.as_ref())),
        ColumnData::Numeric(Some(v)) => serde_json::json!(v.to_string()),
        ColumnData::Xml(Some(v)) => {
            let xml: &str = v.as_ref().as_ref();
            serde_json::json!(xml)
        }
        ColumnData::DateTime(_) | ColumnData::SmallDateTime(_) | ColumnData::DateTime2(_) => {
            chrono_text::<chrono::NaiveDateTime>(row, i)
        }
        ColumnData::Date(_) => chrono_text::<chrono::NaiveDate>(row, i),
        ColumnData::Time(_) => chrono_text::<chrono::NaiveTime>(row, i),
        ColumnData::DateTimeOffset(_) => {
            chrono_text::<chrono::DateTime<chrono::FixedOffset>>(row, i)
        }
        _ => serde_json::Value::Null,
    }
}

/// 元数据列读成字符串
fn text(row: &tiberius::Row, i: usize) -> String {
    match cell(row, i) {
        serde_json::Value::String(s) => s,
        serde_json::Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// SQL 字符串字面量（标识符用 OBJECT_ID 解析，这里只用于少量固定查询）
fn lit(s: &str) -> String {
    format!("N'{}'", s.replace('\'', "''"))
}

pub async fn test(c: &Connection) -> Result<String, String> {
    let mut client = connect(c, "").await?;
    client
        .simple_query("SELECT 1")
        .await
        .map_err(|e| format!("测试查询失败: {e}"))?
        .into_first_result()
        .await
        .map_err(|e| format!("测试查询失败: {e}"))?;
    Ok("连接成功".into())
}

pub async fn list_databases(c: &Connection) -> Result<Vec<String>, String> {
    let mut client = connect(c, "").await?;
    // 排除 master / model / msdb / tempdb 四个系统库，只列在线且当前登录可访问的库
    let rows = fetch_all(
        &mut client,
        "SELECT name FROM sys.databases \
         WHERE state = 0 AND database_id > 4 AND HAS_DBACCESS(name) = 1 ORDER BY name",
    )
    .await?;
    Ok(rows
        .iter()
        .map(|r| text(r, 0))
        .filter(|s| !s.is_empty())
        .collect())
}

pub async fn list_tables(c: &Connection, database: &str) -> Result<Vec<TableInfo>, String> {
    let mut client = connect(c, database).await?;
    // type: U = 用户表, V = 视图；非 dbo 的表带 schema 前缀，便于后续限定查询
    let rows = fetch_all(
        &mut client,
        "SELECT s.name AS schema_name, o.name AS object_name, \
         CASE o.type WHEN 'V' THEN 'view' ELSE 'table' END AS object_type, \
         CAST(ep.value AS NVARCHAR(4000)) AS comment \
         FROM sys.objects o INNER JOIN sys.schemas s ON s.schema_id = o.schema_id \
         LEFT JOIN sys.extended_properties ep \
           ON ep.class = 1 AND ep.major_id = o.object_id AND ep.minor_id = 0 AND ep.name = 'MS_Description' \
         WHERE o.type IN ('U', 'V') AND o.is_ms_shipped = 0 \
         ORDER BY s.name, o.name",
    )
    .await?;
    Ok(rows
        .iter()
        .map(|r| {
            let schema = text(r, 0);
            let name = text(r, 1);
            TableInfo {
                name: if schema.eq_ignore_ascii_case(DEFAULT_SCHEMA) {
                    name
                } else {
                    format!("{schema}.{name}")
                },
                table_type: text(r, 2),
                comment: text(r, 3),
            }
        })
        .filter(|t| !t.name.is_empty())
        .collect())
}

pub async fn list_columns(
    c: &Connection,
    database: &str,
    table: &str,
) -> Result<Vec<ColumnInfo>, String> {
    if table.trim().is_empty() {
        return Err("未指定表".into());
    }
    let mut client = connect(c, database).await?;
    // 表级节点名可能是 schema.table，统一交给 OBJECT_ID 解析，避免手拼标识符
    let sql = format!(
        "SELECT c.name AS column_name, \
         CASE \
           WHEN t.name IN ('nchar', 'nvarchar') THEN t.name + '(' + CASE WHEN c.max_length = -1 THEN 'max' ELSE CONVERT(varchar(10), c.max_length / 2) END + ')' \
           WHEN t.name IN ('char', 'varchar', 'binary', 'varbinary') THEN t.name + '(' + CASE WHEN c.max_length = -1 THEN 'max' ELSE CONVERT(varchar(10), c.max_length) END + ')' \
           WHEN t.name IN ('decimal', 'numeric') THEN t.name + '(' + CONVERT(varchar(10), c.precision) + ',' + CONVERT(varchar(10), c.scale) + ')' \
           WHEN t.name IN ('datetime2', 'datetimeoffset', 'time') THEN t.name + '(' + CONVERT(varchar(10), c.scale) + ')' \
           ELSE t.name \
         END AS data_type, \
         CASE WHEN c.is_nullable = 1 THEN 'YES' ELSE 'NO' END AS is_nullable, \
         CASE WHEN pk.column_id IS NOT NULL THEN 'PRI' ELSE '' END AS column_key, \
         ISNULL(CONVERT(nvarchar(4000), ep.value), '') AS column_comment \
         FROM sys.columns c \
         INNER JOIN sys.types t ON t.user_type_id = c.user_type_id \
         LEFT JOIN sys.extended_properties ep ON ep.class = 1 AND ep.name = 'MS_Description' \
           AND ep.major_id = c.object_id AND ep.minor_id = c.column_id \
         LEFT JOIN ( \
           SELECT ic.object_id, ic.column_id FROM sys.index_columns ic \
           INNER JOIN sys.indexes i ON i.object_id = ic.object_id AND i.index_id = ic.index_id \
           WHERE i.is_primary_key = 1 \
         ) pk ON pk.object_id = c.object_id AND pk.column_id = c.column_id \
         WHERE c.object_id = OBJECT_ID({}) \
         ORDER BY c.column_id",
        lit(table)
    );
    let rows = fetch_all(&mut client, &sql).await?;
    Ok(rows
        .iter()
        .map(|r| ColumnInfo {
            name: text(r, 0),
            data_type: text(r, 1),
            nullable: text(r, 2).eq_ignore_ascii_case("YES"),
            key: text(r, 3),
            comment: text(r, 4),
        })
        .collect())
}

fn to_query_result(rows: &[tiberius::Row], limit: usize, start: Instant) -> QueryResult {
    let columns: Vec<String> = rows
        .first()
        .map(|r| {
            r.columns()
                .iter()
                .map(|col| col.name().to_string())
                .collect()
        })
        .unwrap_or_default();
    let mut out: Vec<Vec<serde_json::Value>> = Vec::new();
    for row in rows.iter().take(limit) {
        out.push((0..columns.len()).map(|i| cell(row, i)).collect());
    }
    QueryResult {
        columns,
        row_count: out.len(),
        rows: out,
        duration_ms: start.elapsed().as_millis() as u64,
    }
}

/// SQL Server 要求 SET SHOWPLAN 语句独占一个批处理：
/// 前端模板生成的 `SET SHOWPLAN_ALL ON;\nSELECT …` 需拆成两次提交，否则服务端报 1067。
fn split_showplan_batch(sql: &str) -> Option<&str> {
    let trimmed = sql.trim_start();
    if !trimmed
        .get(.."SET SHOWPLAN_ALL ON".len())
        .is_some_and(|head| head.eq_ignore_ascii_case("SET SHOWPLAN_ALL ON"))
    {
        return None;
    }
    let tail = trimmed["SET SHOWPLAN_ALL ON".len()..].trim_start();
    Some(tail.strip_prefix(';').unwrap_or(tail).trim_start())
}

pub async fn query(
    c: &Connection,
    database: &str,
    sql: &str,
    limit: usize,
) -> Result<QueryResult, String> {
    let mut client = connect(c, database).await?;
    let start = Instant::now();
    if let Some(rest) = split_showplan_batch(sql) {
        if rest.is_empty() {
            return Err("SET SHOWPLAN_ALL ON 后需要提供查询语句".into());
        }
        exec(&mut client, "SET SHOWPLAN_ALL ON").await?;
        let outcome = fetch_all(&mut client, rest).await;
        let _ = exec(&mut client, "SET SHOWPLAN_ALL OFF").await;
        return Ok(to_query_result(&outcome?, limit, start));
    }
    let rows = fetch_all(&mut client, sql).await?;
    Ok(to_query_result(&rows, limit, start))
}

/// 简单执行一条不取结果集的语句
async fn exec(client: &mut SqlClient, sql: &str) -> Result<u64, String> {
    client
        .simple_query(sql)
        .await
        .map_err(|e| format!("更新失败: {e}"))?
        .into_results()
        .await
        .map(|sets| sets.iter().flat_map(|rows| rows.iter()).count() as u64)
        .map_err(|e| format!("更新失败: {e}"))
}

/// 按主键批量提交结果集修改：显式事务内逐行 UPDATE，失败整体回滚
pub async fn update_rows(
    c: &Connection,
    database: &str,
    table: &str,
    rows: &[super::RowUpdate],
) -> Result<usize, String> {
    let target = super::qualified_name(super::Quote::Bracket, "", table);
    let mut client = connect(c, database).await?;
    exec(&mut client, "BEGIN TRANSACTION").await?;
    let mut affected = 0usize;
    for row in rows {
        let sql = match super::update_statement(
            "UPDATE",
            &target,
            "SET",
            row,
            super::Quote::Bracket,
            false,
            true,
            false,
        ) {
            Ok(sql) => sql,
            Err(e) => {
                let _ = exec(&mut client, "ROLLBACK TRANSACTION").await;
                return Err(e);
            }
        };
        let outcome: Result<(), String> = match client.simple_query(&sql).await {
            Ok(stream) => stream
                .into_results()
                .await
                .map(|_| ())
                .map_err(|e| format!("更新失败: {e}")),
            Err(e) => Err(format!("更新失败: {e}")),
        };
        if let Err(e) = outcome {
            let _ = exec(&mut client, "ROLLBACK TRANSACTION").await;
            return Err(e);
        }
        affected += 1;
    }
    exec(&mut client, "COMMIT TRANSACTION").await?;
    Ok(affected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{qualified_name, quote_ident, update_statement, GridCell, Quote, RowUpdate};
    use serde_json::{json, Value};

    fn conn_from_env() -> Option<Connection> {
        let host = std::env::var("ORBIT_MSSQL_TEST_HOST").ok()?;
        Some(Connection {
            id: "mssql-live-test".into(),
            name: "SQL Server 测试".into(),
            db_type: "sqlserver".into(),
            host,
            port: std::env::var("ORBIT_MSSQL_TEST_PORT")
                .ok()
                .and_then(|p| p.parse().ok())
                .unwrap_or(1433),
            username: std::env::var("ORBIT_MSSQL_TEST_USERNAME").unwrap_or_default(),
            password: std::env::var("ORBIT_MSSQL_TEST_PASSWORD").unwrap_or_default(),
            database: std::env::var("ORBIT_MSSQL_TEST_DATABASE")
                .unwrap_or_else(|_| "orbitdata_test".into()),
            tls: Some(
                std::env::var("ORBIT_MSSQL_TEST_TLS")
                    .map(|v| v == "1")
                    .unwrap_or(true),
            ),
            tls_skip_verify: std::env::var("ORBIT_MSSQL_TEST_SKIP_VERIFY")
                .map(|v| v == "1")
                .unwrap_or(true),
            ..Default::default()
        })
    }

    fn update(id: Value, column: &str, value: Value) -> RowUpdate {
        RowUpdate {
            keys: vec![GridCell {
                column: "id".into(),
                value: id,
            }],
            values: vec![GridCell {
                column: column.into(),
                value,
            }],
        }
    }

    #[test]
    fn literals_and_binary_text_are_safe() {
        assert_eq!(lit("O'Brien"), "N'O''Brien'");
        assert_eq!(hex_text(&[0x00, 0x01, 0xff]), "0x0001ff");
    }

    #[test]
    fn showplan_batch_is_split_before_execution() {
        assert_eq!(
            split_showplan_batch("SET SHOWPLAN_ALL ON;\nSELECT TOP (1) [id] FROM t"),
            Some("SELECT TOP (1) [id] FROM t")
        );
        assert_eq!(split_showplan_batch("SELECT 1"), None);
        assert_eq!(split_showplan_batch("SET SHOWPLAN_ALL ON"), Some(""));
    }

    #[test]
    fn bracket_update_uses_sql_server_quoting() {
        let sql = update_statement(
            "UPDATE",
            &qualified_name(Quote::Bracket, "", "dbo.orbitdata_test_rows"),
            "SET",
            &update(json!(1), "note", json!("测试")),
            Quote::Bracket,
            false,
            true,
            false,
        )
        .unwrap();
        assert_eq!(
            sql,
            "UPDATE [dbo].[orbitdata_test_rows] SET [note] = N'测试' WHERE [id] = 1"
        );
    }

    #[tokio::test]
    async fn live_full_feature_flow() {
        let Some(c) = conn_from_env() else {
            eprintln!("未设置 ORBIT_MSSQL_TEST_HOST，跳过 SQL Server 集成测试");
            return;
        };
        const TABLE: &str = "orbitdata_test_rows";

        // 1. 连接测试与库列表；测试库不存在时创建并保留
        let master = Connection {
            database: "master".into(),
            ..c.clone()
        };
        assert!(test(&master).await.unwrap().contains("成功"));
        let db = if c.database.is_empty() {
            "orbitdata_test".to_string()
        } else {
            c.database.clone()
        };
        let qualified_db = quote_ident(Quote::Bracket, &db);
        let _ = query(
            &master,
            "",
            &format!(
                "IF DB_ID({}) IS NULL CREATE DATABASE {qualified_db}",
                lit(&db)
            ),
            1,
        )
        .await
        .unwrap();
        assert!(test(&c).await.unwrap().contains("成功"));
        assert!(list_databases(&c)
            .await
            .unwrap()
            .iter()
            .any(|name| name == &db));

        // 2. 建表 / 插入测试数据；重复运行保持幂等，数据保留在服务器
        let target = format!("dbo.{}", quote_ident(Quote::Bracket, TABLE));
        let _ = query(
            &c,
            &db,
            &format!(
                "IF OBJECT_ID(N'dbo.{TABLE}', N'U') IS NULL \
                 CREATE TABLE dbo.[{TABLE}] ( \
                   [id] INT IDENTITY(1,1) NOT NULL CONSTRAINT [PK_{TABLE}] PRIMARY KEY, \
                   [name] NVARCHAR(100) NOT NULL, \
                   [note] NVARCHAR(200) NULL, \
                   [score] DECIMAL(10,2) NULL, \
                   [payload] VARBINARY(16) NULL, \
                   [created_at] DATETIME2(0) NOT NULL \
                     CONSTRAINT [DF_{TABLE}_created_at] DEFAULT (SYSUTCDATETIME()) \
                 )"
            ),
            1,
        )
        .await
        .unwrap();
        for (name, note, score) in [
            ("Alpha", "首条测试数据", "12.34"),
            ("Beta", "第二条测试数据", "56.78"),
        ] {
            let _ = query(
                &c,
                &db,
                &format!(
                    "IF NOT EXISTS (SELECT 1 FROM {target} WHERE [name] = N'{name}') \
                     INSERT INTO {target} ([name], [note], [score], [payload]) \
                     VALUES (N'{name}', N'{note}', {score}, 0x0102)"
                ),
                1,
            )
            .await
            .unwrap();
        }
        let _ = query(
            &c,
            &db,
            &format!(
                "IF NOT EXISTS ( \
                   SELECT 1 FROM sys.extended_properties \
                   WHERE class = 1 AND major_id = OBJECT_ID(N'dbo.{TABLE}') \
                     AND minor_id = COLUMNPROPERTY(OBJECT_ID(N'dbo.{TABLE}'), N'note', 'ColumnId') \
                     AND name = N'MS_Description' \
                 ) EXEC sys.sp_addextendedproperty \
                   @name = N'MS_Description', @value = N'测试备注列', \
                   @level0type = N'SCHEMA', @level0name = N'dbo', \
                   @level1type = N'TABLE', @level1name = N'{TABLE}', \
                   @level2type = N'COLUMN', @level2name = N'note'"
            ),
            1,
        )
        .await
        .unwrap();

        // 3. 对象树：库 / 表 / 字段（主键、类型、可空、注释）
        let tables = list_tables(&c, &db).await.unwrap();
        assert!(tables
            .iter()
            .any(|t| t.name == TABLE && t.table_type == "table"));
        let columns = list_columns(&c, &db, &format!("dbo.{TABLE}"))
            .await
            .unwrap();
        let column = |name: &str| columns.iter().find(|col| col.name == name).unwrap();
        assert_eq!(column("id").key, "PRI");
        assert!(column("id").data_type.contains("int"));
        assert!(!column("name").nullable);
        assert!(column("note").nullable);
        assert_eq!(column("note").comment, "测试备注列");
        assert!(column("score").data_type.contains("decimal"));
        assert!(column("payload").data_type.contains("varbinary"));

        // 4. SQL 执行：TOP 方言、limit 截断、数值 / 二进制 / 时间单元格解码
        let result = query(
            &c,
            &db,
            &format!(
                "SELECT TOP (10) [id], [name], [note], [score], [payload], [created_at] \
                 FROM {target} WHERE [name] IN (N'Alpha', N'Beta') ORDER BY [id]"
            ),
            100,
        )
        .await
        .unwrap();
        assert_eq!(result.row_count, 2);
        assert_eq!(
            result.columns,
            ["id", "name", "note", "score", "payload", "created_at"]
        );
        assert_eq!(result.rows[0][1], json!("Alpha"));
        assert_eq!(result.rows[0][3], json!("12.34"));
        assert_eq!(result.rows[0][4], json!("0x0102"));
        assert!(result.rows[0][5].as_str().is_some_and(|s| !s.is_empty()));
        let alpha_id = result.rows[0][0].clone();
        let limited = query(
            &c,
            &db,
            &format!("SELECT TOP (10) [id] FROM {target} ORDER BY [id]"),
            1,
        )
        .await
        .unwrap();
        assert_eq!(limited.row_count, 1);

        // 5. 执行计划方言：SHOWPLAN_ALL（SQL Server 无 EXPLAIN）
        let plan = query(
            &c,
            &db,
            &format!("SET SHOWPLAN_ALL ON;\nSELECT TOP (1) [id] FROM {target}"),
            100,
        )
        .await
        .unwrap();
        assert!(plan.row_count > 0);
        assert!(plan.columns.iter().any(|name| name == "StmtText"));

        // 6. 结果集编辑：成功提交并保留修改；错误语句整体回滚
        assert_eq!(
            update_rows(
                &c,
                &db,
                "dbo.orbitdata_test_rows",
                &[update(alpha_id.clone(), "note", json!("测试更新"))]
            )
            .await
            .unwrap(),
            1
        );
        let invalid = update(alpha_id, "not_a_column", json!("x"));
        assert!(update_rows(&c, &db, "dbo.orbitdata_test_rows", &[invalid])
            .await
            .is_err());
        let after = query(
            &c,
            &db,
            &format!("SELECT TOP (1) [note] FROM {target} WHERE [name] = N'Alpha'"),
            10,
        )
        .await
        .unwrap();
        assert_eq!(after.rows[0][0], json!("测试更新"));
    }
}
