use futures_util::TryStreamExt;
use sqlx::mysql::{MySqlPoolOptions, MySqlRow};
use sqlx::{Column, Executor, Row, Statement, ValueRef};
use std::time::Instant;

use super::{ColumnInfo, QueryResult, TableInfo};
use crate::config::Connection;

fn enc(s: &str) -> String {
    urlencoding::encode(s).into_owned()
}

pub async fn connect(c: &Connection, database: &str) -> Result<sqlx::mysql::MySqlPool, String> {
    let db = if database.is_empty() {
        c.database.clone()
    } else {
        database.to_string()
    };
    let mut url = format!(
        "mysql://{}:{}@{}:{}",
        enc(&c.username),
        enc(&c.password),
        c.host,
        c.port
    );
    if !db.is_empty() {
        url.push('/');
        url.push_str(&enc(&db));
    }
    // TLS：显式开启时要求加密；跳过校验用 REQUIRED（不校验证书 / 主机名），
    // 严格校验用 VERIFY_IDENTITY（支持证书 SAN 中的 IP 地址）
    let ssl_mode = match c.tls {
        Some(true) if c.tls_skip_verify => Some("REQUIRED"),
        Some(true) => Some("VERIFY_IDENTITY"),
        Some(false) => Some("DISABLED"),
        None => None,
    };
    if let Some(mode) = ssl_mode {
        url.push_str(if url.contains('?') { "&" } else { "?" });
        url.push_str("ssl-mode=");
        url.push_str(mode);
    }
    MySqlPoolOptions::new()
        .max_connections(4)
        .acquire_timeout(std::time::Duration::from_secs(10))
        .connect(&url)
        .await
        .map_err(|e| format!("MySQL 连接失败: {e}"))
}

/// 通用单元格解码:按类型链依次尝试
fn cell(row: &MySqlRow, i: usize) -> serde_json::Value {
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
    try_get!(i8, |v| serde_json::json!(v));
    try_get!(i16, |v| serde_json::json!(v));
    try_get!(i32, |v| serde_json::json!(v));
    try_get!(i64, |v| serde_json::json!(v));
    try_get!(u8, |v| serde_json::json!(v));
    try_get!(u16, |v| serde_json::json!(v));
    try_get!(u32, |v| serde_json::json!(v));
    try_get!(u64, |v| serde_json::json!(v));
    try_get!(f64, |v| serde_json::json!(v));
    try_get!(f32, |v| serde_json::json!(v));
    try_get!(bool, |v| serde_json::json!(v));
    try_get!(rust_decimal::Decimal, |v| serde_json::json!(v.to_string()));
    try_get!(String, |v| serde_json::json!(v));
    // DATETIME 优先按无时区的 NaiveDateTime 展示；TIMESTAMP 才回退到 UTC 时间。
    try_get!(chrono::NaiveDateTime, |v| serde_json::json!(v.to_string()));
    try_get!(chrono::NaiveDate, |v| serde_json::json!(v.to_string()));
    try_get!(chrono::NaiveTime, |v| serde_json::json!(v.to_string()));
    try_get!(chrono::DateTime<chrono::Utc>, |v| serde_json::json!(v.to_rfc3339()));
    try_get!(serde_json::Value, |v| v);
    if let Ok(bytes) = row.try_get::<Vec<u8>, _>(i) {
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        return serde_json::json!(format!("0x{hex}"));
    }
    // 未内建解码的类型（如部分空间类型 / 新版本类型）：原始字节可读则按文本，
    // 否则按十六进制展示，避免整列显示成 NULL。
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

fn metadata_text(row: &MySqlRow, i: usize) -> String {
    if let Ok(Some(value)) = row.try_get::<Option<String>, _>(i) {
        return value;
    }
    row.try_get::<Option<Vec<u8>>, _>(i)
        .ok()
        .flatten()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default()
}

pub async fn test(c: &Connection) -> Result<String, String> {
    let pool = connect(c, "").await?;
    sqlx::query("SELECT 1")
        .execute(&pool)
        .await
        .map_err(|e| format!("测试查询失败: {e}"))?;
    Ok("连接成功".into())
}

pub async fn list_databases(c: &Connection) -> Result<Vec<String>, String> {
    let pool = connect(c, "").await?;
    let rows = sqlx::query("SHOW DATABASES")
        .fetch_all(&pool)
        .await
        .map_err(|e| format!("获取数据库列表失败: {e}"))?;
    Ok(rows.iter().map(|r| metadata_text(r, 0)).collect())
}

pub async fn list_tables(c: &Connection, database: &str) -> Result<Vec<TableInfo>, String> {
    let db = if database.is_empty() {
        c.database.clone()
    } else {
        database.to_string()
    };
    let pool = connect(c, &db).await?;
    let sql = format!(
        "SELECT TABLE_NAME, TABLE_TYPE, TABLE_COMMENT \
         FROM information_schema.tables \
         WHERE TABLE_SCHEMA = '{}' ORDER BY TABLE_NAME",
        db.replace('\'', "''")
    );
    let rows = sqlx::query(&sql)
        .fetch_all(&pool)
        .await
        .map_err(|e| format!("获取表列表失败: {e}"))?;
    Ok(rows
        .iter()
        .map(|r| TableInfo {
            name: metadata_text(r, 0),
            table_type: metadata_text(r, 1)
                .to_lowercase()
                .replace("base table", "table"),
            comment: metadata_text(r, 2),
        })
        .collect())
}

pub async fn list_columns(
    c: &Connection,
    database: &str,
    table: &str,
) -> Result<Vec<ColumnInfo>, String> {
    // 表名带库前缀（如 otherdb.t）时按前缀定位，便于跨库查询的补全与结果编辑；
    // 与 PostgreSQL 的 schema.table 约定保持一致。
    let (db, table) = match table.split_once('.') {
        Some((db, table)) if !db.is_empty() && !table.is_empty() => {
            (db.to_string(), table.to_string())
        }
        _ => (
            if database.is_empty() {
                c.database.clone()
            } else {
                database.to_string()
            },
            table.to_string(),
        ),
    };
    let pool = connect(c, &db).await?;
    let sql = format!(
        "SHOW FULL COLUMNS FROM `{}`.`{}`",
        db.replace('`', "``"),
        table.replace('`', "``")
    );
    let rows = sqlx::query(&sql)
        .fetch_all(&pool)
        .await
        .map_err(|e| format!("获取列信息失败: {e}"))?;
    Ok(rows
        .iter()
        .map(|r| ColumnInfo {
            name: metadata_text(r, 0),
            data_type: metadata_text(r, 1),
            nullable: metadata_text(r, 3).eq_ignore_ascii_case("YES"),
            key: metadata_text(r, 4),
            comment: metadata_text(r, 8),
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
    let is_column_structure = sql
        .trim_start()
        .to_ascii_uppercase()
        .starts_with("SHOW FULL COLUMNS ");
    // SHOW FULL COLUMNS 不展示 Privileges 列（内容长且无用）
    let visible = |names: &[String]| -> Vec<usize> {
        names
            .iter()
            .enumerate()
            .filter(|(_, name)| !is_column_structure || name.as_str() != "Privileges")
            .map(|(i, _)| i)
            .collect()
    };
    // 先用 prepare 拿到结果列描述：0 行结果也能显示表头。
    let described: Vec<String> = match (&pool).prepare(sql).await {
        Ok(stmt) => stmt
            .columns()
            .iter()
            .map(|col| col.name().to_string())
            .collect(),
        Err(_) => Vec::new(),
    };
    // 流式读取，达到行数上限即停止：避免大表 / 无 LIMIT 查询把全部结果读进内存。
    let mut stream = sqlx::query(sql).fetch(&pool);
    let mut columns: Vec<String> = Vec::new();
    let mut indices: Vec<usize> = Vec::new();
    let mut out: Vec<Vec<serde_json::Value>> = Vec::new();
    while let Some(row) = stream
        .try_next()
        .await
        .map_err(|e| format!("查询失败: {e}"))?
    {
        if out.len() >= limit {
            break;
        }
        if columns.is_empty() && out.is_empty() {
            let names: Vec<String> = row
                .columns()
                .iter()
                .map(|col| col.name().to_string())
                .collect();
            indices = visible(&names);
            columns = indices.iter().map(|&i| names[i].clone()).collect();
        }
        out.push(
            indices
                .iter()
                .map(|&i| {
                    if is_column_structure {
                        if row.try_get_raw(i).map(|v| v.is_null()).unwrap_or(true) {
                            serde_json::Value::Null
                        } else {
                            serde_json::json!(metadata_text(&row, i))
                        }
                    } else {
                        cell(&row, i)
                    }
                })
                .collect(),
        );
    }
    if columns.is_empty() && !described.is_empty() {
        indices = visible(&described);
        columns = indices.iter().map(|&i| described[i].clone()).collect();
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
    let db = if database.is_empty() {
        c.database.clone()
    } else {
        database.to_string()
    };
    let target = super::qualified_name(super::Quote::Backtick, &db, table);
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
            super::Quote::Backtick,
            true,
            false,
            false,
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
    use serde_json::{json, Value};

    fn conn_from_env() -> Option<Connection> {
        let host = std::env::var("MYSQL_TEST_HOST").ok()?;
        Some(Connection {
            id: "mysql-live-test".into(),
            name: "MySQL 测试".into(),
            db_type: "mysql".into(),
            host,
            port: std::env::var("MYSQL_TEST_PORT")
                .ok()
                .and_then(|p| p.parse().ok())
                .unwrap_or(3306),
            username: std::env::var("MYSQL_TEST_USER").unwrap_or_default(),
            password: std::env::var("MYSQL_TEST_PASSWORD").unwrap_or_default(),
            database: std::env::var("MYSQL_TEST_DATABASE").unwrap_or_else(|_| "appdb".into()),
            tls: std::env::var("MYSQL_TEST_TLS")
                .ok()
                .map(|v| v == "1"),
            tls_skip_verify: std::env::var("MYSQL_TEST_TLS_SKIP_VERIFY")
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

    fn column_index(r: &QueryResult, name: &str) -> usize {
        r.columns
            .iter()
            .position(|c| c.eq_ignore_ascii_case(name))
            .unwrap_or_else(|| panic!("结果缺少列 {name}: {:?}", r.columns))
    }

    fn text(v: &Value) -> String {
        match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        }
    }

    /// 真实实例全量联调：通过 MYSQL_TEST_HOST 等环境变量提供连接信息，默认跳过。
    /// 覆盖：连接测试 / 库列表 / 表-视图-注释 / 列元数据(类型/主键/注释) /
    /// 多类型取值与 NULL / 0 行结果表头 / 行数上限 / SHOW FULL COLUMNS /
    /// 结果集按主键更新与事务回滚 / 索引 / EXPLAIN / 行计数 / 建库删库 / 建表删表 /
    /// 中文与保留字标识符。测试库 `orbitdata_it` 会重建并保留，便于人工复核。
    #[tokio::test]
    #[ignore = "需要 MYSQL_TEST_HOST 指向真实 MySQL 实例"]
    async fn live_full_feature_flow() {
        let Some(c) = conn_from_env() else {
            return;
        };
        let server_db = c.database.clone();
        const IT_DB: &str = "orbitdata_it";

        assert_eq!(test(&c).await.expect("连接测试失败"), "连接成功");
        let version = query(&c, "", "SELECT VERSION()", 1)
            .await
            .expect("版本查询失败");
        println!("MySQL 版本: {}", text(&version.rows[0][0]));

        // 连接失败路径：错误密码应返回明确错误
        let mut bad = c.clone();
        bad.password = format!("{}-wrong", c.password);
        let err = test(&bad).await.expect_err("错误密码不应连接成功");
        assert!(err.contains("MySQL 连接失败"), "错误信息应包含连接失败: {err}");

        let dbs = list_databases(&c).await.expect("库列表失败");
        assert!(dbs.contains(&server_db), "库列表缺少 {server_db}: {dbs:?}");

        // 重建独立测试库，不触碰既有业务库
        exec(&c, "", &format!("DROP DATABASE IF EXISTS `{IT_DB}`")).await;
        exec(
            &c,
            "",
            &format!(
                "CREATE DATABASE `{IT_DB}` CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci"
            ),
        )
        .await;
        let dbs = list_databases(&c).await.expect("库列表失败");
        assert!(dbs.contains(&IT_DB.to_string()), "新建库未出现在库列表");

        for sql in [
            format!(
                "CREATE TABLE `{IT_DB}`.`orbitdata_types` (\
                   `id` BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,\
                   `name` VARCHAR(64) NOT NULL COMMENT '名称',\
                   `price` DECIMAL(12,2) NULL,\
                   `ratio` DOUBLE NULL,\
                   `active` TINYINT(1) NOT NULL DEFAULT 1,\
                   `big_u` BIGINT UNSIGNED NULL,\
                   `payload` JSON NULL,\
                   `born` DATE NULL,\
                   `wake` TIME NULL,\
                   `created_at` DATETIME(3) NULL,\
                   `updated_at` TIMESTAMP NULL DEFAULT CURRENT_TIMESTAMP,\
                   `kind` ENUM('a','b') NULL,\
                   `flags` SET('x','y') NULL,\
                   `bits` BIT(8) NULL,\
                   `note` TEXT NULL,\
                   `blob_col` BLOB NULL,\
                   PRIMARY KEY (`id`),\
                   UNIQUE KEY `uk_name` (`name`),\
                   KEY `idx_price` (`price`)\
                 ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COMMENT='类型测试表'"
            ),
            format!(
                "INSERT INTO `{IT_DB}`.`orbitdata_types` \
                 (name, price, ratio, active, big_u, payload, born, wake, created_at, kind, flags, bits, note, blob_col) \
                 VALUES ('alpha''s \\\\ \"quote\" 😀', 12.50, 1.25, 1, 18446744073709551615, \
                         '{{\"k\": 1, \"中文\": \"值\"}}', '2024-02-29', '23:59:59', \
                         '2024-01-02 03:04:05.678', 'a', 'x,y', b'10101010', '中文备注\\n换行', X'00FF10')"
            ),
            format!(
                "INSERT INTO `{IT_DB}`.`orbitdata_types` (name, active) VALUES ('beta', 0)"
            ),
            format!(
                "CREATE OR REPLACE VIEW `{IT_DB}`.`orbitdata_types_view` AS \
                 SELECT id, name, price FROM `{IT_DB}`.`orbitdata_types`"
            ),
        ] {
            exec(&c, IT_DB, &sql).await;
        }

        // 对象树：表 / 视图 / 表注释
        let tables = list_tables(&c, IT_DB).await.expect("表列表失败");
        let find = |name: &str| {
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
        assert_eq!(find("orbitdata_types").table_type, "table");
        assert_eq!(find("orbitdata_types").comment, "类型测试表");
        assert_eq!(find("orbitdata_types_view").table_type, "view");
        assert_eq!(find("orbitdata_types_view").name, "orbitdata_types_view");

        // 列元数据：名称 / 类型 / 可空 / 主键 / 注释
        let cols = list_columns(&c, IT_DB, "orbitdata_types")
            .await
            .expect("列信息失败");
        let col = |name: &str| {
            cols.iter()
                .find(|c| c.name == name)
                .unwrap_or_else(|| panic!("缺少列 {name}"))
        };
        assert_eq!(cols.len(), 16);
        assert_eq!(col("id").key, "PRI");
        assert!(!col("id").nullable);
        assert_eq!(col("name").data_type, "varchar(64)");
        assert!(!col("name").nullable);
        assert_eq!(col("name").comment, "名称");
        assert_eq!(col("price").data_type, "decimal(12,2)");
        assert!(col("price").nullable);
        assert_eq!(col("big_u").data_type, "bigint unsigned");
        assert_eq!(col("payload").data_type, "json");
        assert_eq!(col("kind").data_type, "enum('a','b')");
        assert_eq!(col("flags").data_type, "set('x','y')");
        assert_eq!(col("bits").data_type, "bit(8)");
        assert_eq!(col("blob_col").data_type, "blob");
        assert_eq!(col("created_at").data_type, "datetime(3)");

        // 查询：中文 / emoji / 引号 / 反斜杠 / 无符号大整数 / JSON / 日期时间 / 枚举 / 位 / 二进制
        let r = query(
            &c,
            IT_DB,
            "SELECT id, name, price, ratio, active, big_u, payload, born, wake, created_at, \
                    kind, flags, bits, note, blob_col \
             FROM orbitdata_types ORDER BY id",
            100,
        )
        .await
        .expect("查询失败");
        assert_eq!(r.row_count, 2);
        assert_eq!(r.rows[0][0], json!(1));
        assert_eq!(
            r.rows[0][1],
            json!("alpha's \\ \"quote\" 😀"),
            "中文 / emoji / 引号 / 反斜杠应原样返回"
        );
        assert_eq!(r.rows[0][2], json!("12.50"));
        assert_eq!(r.rows[0][3], json!(1.25));
        assert_eq!(r.rows[0][4], json!(1));
        assert_eq!(
            r.rows[0][5],
            json!(18446744073709551615u64),
            "BIGINT UNSIGNED 超出 i64 时不能溢出或变成 NULL"
        );
        let payload = text(&r.rows[0][6]);
        assert!(payload.contains("\"k\"") && payload.contains("中文"), "JSON: {payload}");
        assert_eq!(r.rows[0][7], json!("2024-02-29"));
        assert_eq!(r.rows[0][8], json!("23:59:59"));
        assert!(
            text(&r.rows[0][9]).starts_with("2024-01-02 03:04:05.678"),
            "DATETIME(3): {:?}",
            r.rows[0][9]
        );
        assert_eq!(r.rows[0][10], json!("a"));
        assert_eq!(r.rows[0][11], json!("x,y"));
        assert_eq!(r.rows[0][12], json!(170), "BIT(8) 应按整数值返回: {:?}", r.rows[0][12]);
        assert_eq!(r.rows[0][13], json!("中文备注\n换行"));
        assert_eq!(r.rows[0][14], json!("0x00ff10"), "BLOB: {:?}", r.rows[0][14]);
        // 第二行 NULL 值
        for idx in [2usize, 3, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14] {
            assert_eq!(r.rows[1][idx], Value::Null, "第 {idx} 列应为 NULL");
        }

        // 0 行结果也要返回表头（前端结果表格可展示列与「0 行」）
        let empty = query(
            &c,
            IT_DB,
            "SELECT id, name FROM orbitdata_types WHERE 1 = 0",
            100,
        )
        .await
        .expect("空结果查询失败");
        assert_eq!(empty.row_count, 0);
        assert_eq!(empty.columns, vec!["id", "name"]);

        // 行数上限
        let limited = query(
            &c,
            IT_DB,
            "SELECT id FROM orbitdata_types ORDER BY id",
            1,
        )
        .await
        .expect("限量查询失败");
        assert_eq!(limited.row_count, 1);

        // SHOW FULL COLUMNS：隐藏 Privileges 列，其余字段保留
        let structure = query(&c, IT_DB, "SHOW FULL COLUMNS FROM orbitdata_types", 100)
            .await
            .expect("SHOW FULL COLUMNS 失败");
        assert_eq!(structure.row_count, 16);
        assert!(
            !structure.columns.iter().any(|c| c == "Privileges"),
            "不应展示 Privileges: {:?}",
            structure.columns
        );
        assert!(structure.columns.iter().any(|c| c == "Field"));
        assert!(structure.columns.iter().any(|c| c == "Comment"));

        // 结果集按主键更新：中文 / 引号 / 反斜杠 / NULL
        let affected = update_rows(
            &c,
            IT_DB,
            "orbitdata_types",
            &[RowUpdate {
                keys: vec![GridCell {
                    column: "id".into(),
                    value: json!(2),
                }],
                values: vec![
                    GridCell {
                        column: "name".into(),
                        value: json!("beta-updated"),
                    },
                    GridCell {
                        column: "note".into(),
                        value: json!("a'b\\c"),
                    },
                    GridCell {
                        column: "price".into(),
                        value: Value::Null,
                    },
                    GridCell {
                        column: "payload".into(),
                        value: json!({"k": 2}),
                    },
                ],
            }],
        )
        .await
        .expect("结果集更新失败");
        assert_eq!(affected, 1);
        let updated = query(
            &c,
            IT_DB,
            "SELECT name, note, price, payload FROM orbitdata_types WHERE id = 2",
            1,
        )
        .await
        .expect("回查失败");
        assert_eq!(updated.rows[0][0], json!("beta-updated"));
        assert_eq!(updated.rows[0][1], json!("a'b\\c"));
        assert_eq!(updated.rows[0][2], Value::Null);
        assert!(
            text(&updated.rows[0][3]).contains("\"k\""),
            "JSON 更新: {:?}",
            updated.rows[0][3]
        );

        // 事务回滚：第一行成功、第二行唯一键冲突，整体回滚
        let err = update_rows(
            &c,
            IT_DB,
            "orbitdata_types",
            &[
                RowUpdate {
                    keys: vec![GridCell {
                        column: "id".into(),
                        value: json!(1),
                    }],
                    values: vec![GridCell {
                        column: "name".into(),
                        value: json!("rollback-probe"),
                    }],
                },
                RowUpdate {
                    keys: vec![GridCell {
                        column: "id".into(),
                        value: json!(2),
                    }],
                    values: vec![GridCell {
                        column: "name".into(),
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
            IT_DB,
            "SELECT name FROM orbitdata_types WHERE id = 1",
            1,
        )
        .await
        .expect("回滚回查失败");
        assert_ne!(after.rows[0][0], json!("rollback-probe"), "事务应整体回滚");

        // NULL 定位条件：生成 IS NULL，影响 0 行且不报错
        let affected = update_rows(
            &c,
            IT_DB,
            "orbitdata_types",
            &[RowUpdate {
                keys: vec![GridCell {
                    column: "id".into(),
                    value: Value::Null,
                }],
                values: vec![GridCell {
                    column: "note".into(),
                    value: json!("never"),
                }],
            }],
        )
        .await
        .expect("NULL 条件更新不应报错");
        assert_eq!(affected, 0);

        // 索引 / EXPLAIN / 行计数
        let indexes = query(&c, IT_DB, "SHOW INDEX FROM orbitdata_types", 100)
            .await
            .expect("索引查询失败");
        let key_col = column_index(&indexes, "Key_name");
        let keys: Vec<String> = indexes
            .rows
            .iter()
            .map(|r| text(&r[key_col]))
            .collect();
        for expect in ["PRIMARY", "uk_name", "idx_price"] {
            assert!(keys.iter().any(|k| k == expect), "缺少索引 {expect}: {keys:?}");
        }
        let plan = query(&c, IT_DB, "EXPLAIN SELECT * FROM orbitdata_types", 100)
            .await
            .expect("EXPLAIN 失败");
        assert!(plan.row_count > 0);
        let count = query(&c, IT_DB, "SELECT COUNT(*) AS total FROM orbitdata_types", 1)
            .await
            .expect("行计数失败");
        assert_eq!(count.rows[0][0], json!(2));

        // 表 / 视图 DDL（右键「查看 DDL」）
        let table_ddl = query(&c, IT_DB, "SHOW CREATE TABLE orbitdata_types", 1)
            .await
            .expect("SHOW CREATE TABLE 失败");
        assert_eq!(table_ddl.row_count, 1);
        let ddl_text = table_ddl.rows[0]
            .iter()
            .map(text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(ddl_text.contains("CREATE TABLE"), "DDL: {ddl_text}");
        assert!(ddl_text.contains("uk_name"), "DDL 应包含索引: {ddl_text}");
        let view_ddl = query(&c, IT_DB, "SHOW CREATE VIEW orbitdata_types_view", 1)
            .await
            .expect("SHOW CREATE VIEW 失败");
        let view_text = view_ddl.rows[0]
            .iter()
            .map(text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(view_text.contains("VIEW"), "视图 DDL: {view_text}");

        // 中文 / 保留字标识符，验证限定名与更新语句的转义
        exec(
            &c,
            IT_DB,
            "CREATE TABLE `订单` (`select` INT PRIMARY KEY, `中文列` VARCHAR(20))",
        )
        .await;
        exec(&c, IT_DB, "INSERT INTO `订单` VALUES (1, '初始')").await;
        let cn_cols = list_columns(&c, IT_DB, "订单").await.expect("中文表列信息失败");
        assert_eq!(cn_cols.len(), 2);
        assert_eq!(cn_cols[0].name, "select");
        assert_eq!(cn_cols[0].key, "PRI");
        let affected = update_rows(
            &c,
            IT_DB,
            "订单",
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
        let cn = query(&c, IT_DB, "SELECT `中文列` FROM `订单`", 1)
            .await
            .expect("中文表回查失败");
        assert_eq!(cn.rows[0][0], json!("已修改"));

        // 建库 / 建表 / TRUNCATE / 删表 / 删库
        exec(&c, "", "DROP DATABASE IF EXISTS `orbitdata_it_extra`").await;
        exec(
            &c,
            "",
            "CREATE DATABASE `orbitdata_it_extra` CHARACTER SET utf8mb4",
        )
        .await;
        let dbs = list_databases(&c).await.expect("库列表失败");
        assert!(dbs.contains(&"orbitdata_it_extra".to_string()));
        exec(
            &c,
            "orbitdata_it_extra",
            "CREATE TABLE cross_db (id INT PRIMARY KEY, v VARCHAR(20))",
        )
        .await;
        exec(
            &c,
            "orbitdata_it_extra",
            "INSERT INTO cross_db VALUES (1, '跨库')",
        )
        .await;
        // 带库前缀的列信息（跨库查询补全 / 结果编辑）
        let cross_cols = list_columns(&c, IT_DB, "orbitdata_it_extra.cross_db")
            .await
            .expect("跨库列信息失败");
        assert_eq!(cross_cols.len(), 2);
        let cross = query(
            &c,
            IT_DB,
            "SELECT v FROM orbitdata_it_extra.cross_db",
            1,
        )
        .await
        .expect("跨库查询失败");
        assert_eq!(cross.rows[0][0], json!("跨库"));
        exec(
            &c,
            IT_DB,
            "CREATE TABLE orbitdata_created (id INT PRIMARY KEY AUTO_INCREMENT, v VARCHAR(20))",
        )
        .await;
        exec(&c, IT_DB, "INSERT INTO orbitdata_created (v) VALUES ('x'), ('y')").await;
        exec(&c, IT_DB, "TRUNCATE TABLE orbitdata_created").await;
        let zero = query(&c, IT_DB, "SELECT COUNT(*) FROM orbitdata_created", 1)
            .await
            .expect("TRUNCATE 后计数失败");
        assert_eq!(zero.rows[0][0], json!(0));
        exec(&c, IT_DB, "DROP TABLE orbitdata_created").await;
        exec(&c, "", "DROP DATABASE orbitdata_it_extra").await;

        // 错误路径：不存在的表
        let err = match query(&c, IT_DB, "SELECT * FROM no_such_table", 10).await {
            Ok(_) => panic!("不存在的表不应查询成功"),
            Err(e) => e,
        };
        assert!(err.contains("查询失败"), "错误信息: {err}");

        if c.tls == Some(true) {
            let ssl = query(&c, IT_DB, "SHOW STATUS LIKE 'Ssl_cipher'", 5)
                .await
                .expect("TLS 状态查询失败");
            assert!(
                !ssl.rows.is_empty() && !text(&ssl.rows[0][1]).is_empty(),
                "启用 TLS 但连接未加密: {:?}",
                ssl.rows
            );
        }

        println!(
            "MySQL 全量联调通过：测试库 {IT_DB}（orbitdata_types 2 行 / 视图 1 / 订单 1 行）已保留"
        );
    }
}
