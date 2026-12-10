//! 本地配置文件导入 / 导出：把全部连接与设置打包为单个 JSON 文件。

use crate::config::AppConfig;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

const FORMAT: &str = "orbit-data-config";
const FORMAT_VERSION: u32 = 1;
/// 导入文件大小上限，防止误选大文件造成阻塞
const MAX_IMPORT_BYTES: u64 = 20 * 1024 * 1024;

/// 备份文件外层结构；format / version 用于识别文件类型与兼容性校验
#[derive(Serialize, Deserialize)]
struct Backup {
    format: String,
    version: u32,
    exported_at: u64,
    config: AppConfig,
}

/// 导出 / 导入结果（供界面提示数量）
#[derive(Serialize)]
pub struct TransferOutcome {
    pub connections: usize,
    pub models: usize,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn export(cfg: &AppConfig, path: &Path) -> Result<TransferOutcome, String> {
    let backup = Backup {
        format: FORMAT.into(),
        version: FORMAT_VERSION,
        exported_at: now_ms(),
        config: cfg.clone(),
    };
    let json =
        serde_json::to_string_pretty(&backup).map_err(|e| format!("配置序列化失败: {e}"))?;
    fs::write(path, json).map_err(|e| format!("写入备份文件失败: {e}"))?;
    Ok(TransferOutcome {
        connections: cfg.connections.len(),
        models: cfg.models.len(),
    })
}

/// 读取备份文件并返回完整配置；调用方负责写入配置存储并清理旧会话
pub fn import(path: &Path) -> Result<(AppConfig, TransferOutcome), String> {
    let size = fs::metadata(path)
        .map_err(|e| format!("读取备份文件失败: {e}"))?
        .len();
    if size > MAX_IMPORT_BYTES {
        return Err("备份文件过大，无法导入".into());
    }
    let text = fs::read_to_string(path).map_err(|e| format!("读取备份文件失败: {e}"))?;
    let backup: Backup =
        serde_json::from_str(&text).map_err(|e| format!("解析备份文件失败: {e}"))?;
    if backup.format != FORMAT {
        return Err("不是 OrbitData 配置备份文件".into());
    }
    if backup.version == 0 || backup.version > FORMAT_VERSION {
        return Err(format!("不支持的备份版本: {}", backup.version));
    }
    let outcome = TransferOutcome {
        connections: backup.config.connections.len(),
        models: backup.config.models.len(),
    };
    Ok((backup.config, outcome))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Connection, ModelConfig};

    #[test]
    fn export_import_roundtrip() {
        let dir = std::env::temp_dir().join(format!("orbit-data-transfer-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("backup.json");

        let cfg = AppConfig {
            connections: vec![Connection {
                id: "c1".into(),
                name: "dev".into(),
                db_type: "mysql".into(),
                host: "127.0.0.1".into(),
                port: 3306,
                password: "secret".into(),
                ..Default::default()
            }],
            models: vec![ModelConfig {
                id: "m1".into(),
                name: "test".into(),
                base_url: "https://api.example.com/v1".into(),
                model: "test-model".into(),
                ..Default::default()
            }],
            active_model_id: "m1".into(),
            ..Default::default()
        };

        let exported = export(&cfg, &path).unwrap();
        assert_eq!(exported.connections, 1);
        assert_eq!(exported.models, 1);

        let (loaded, imported) = import(&path).unwrap();
        assert_eq!(imported.connections, 1);
        assert_eq!(imported.models, 1);
        assert_eq!(loaded.connections[0].name, "dev");
        assert_eq!(loaded.connections[0].password, "secret");
        assert_eq!(loaded.models[0].id, "m1");
        assert_eq!(loaded.active_model_id, "m1");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_rejects_other_json() {
        let dir = std::env::temp_dir().join(format!("orbit-data-transfer-bad-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bad.json");
        fs::write(&path, "{\"format\":\"other\",\"version\":1,\"exported_at\":0,\"config\":{}}").unwrap();
        assert!(import(&path).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}