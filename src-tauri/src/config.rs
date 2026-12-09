use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(default)]
pub struct KafkaConfig {
    pub bootstrap_servers: Vec<String>,
    pub security_protocol: String,
    pub sasl_mechanism: String,
    pub ssl_ca_location: String,
    pub ssl_certificate_location: String,
    pub ssl_key_location: String,
    pub client_id: String,
}

/// MQTT 连接参数（协议、会话、TLS 与遗嘱消息）
#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(default)]
pub struct MqttConfig {
    /// mqtt | mqtts | ws | wss
    pub protocol: String,
    pub client_id: String,
    /// 5.0 | 3.1.1
    pub mqtt_version: String,
    pub keep_alive_secs: u16,
    pub clean_start: bool,
    pub session_expiry_secs: u32,
    pub connection_timeout_secs: u16,
    /// WebSocket 路径（仅 ws / wss）
    pub path: String,
    pub ca_file: String,
    pub client_cert_file: String,
    pub client_key_file: String,
    /// mqtts / wss 下跳过服务端证书校验（自签或 IP 证书场景），勾选后客户端证书不生效
    pub insecure_skip_verify: bool,
    pub will_topic: String,
    pub will_payload: String,
    pub will_qos: u8,
    pub will_retain: bool,
}

/// ClickHouse 连接参数（HTTP 接口）
#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(default)]
pub struct ClickHouseConfig {
    /// http | https，默认 http
    pub scheme: String,
}

/// 对象存储（阿里云 OSS / S3 兼容）连接参数
#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(default)]
pub struct OssConfig {
    /// https | http，默认 https
    pub scheme: String,
    /// 可选：STS / 临时凭据 token
    pub sts_token: String,
    /// S3 兼容存储的区域（R2 填 auto，AWS 填如 us-east-1）
    pub region: String,
    /// S3 兼容存储使用 path-style（MinIO 等自建服务建议开启）
    pub path_style: bool,
}

/// 数据库连接配置
#[derive(Serialize, Deserialize, Clone, Default)]
pub struct Connection {
    #[serde(default)]
    pub id: String,
    pub name: String,
    /// mysql | postgres | redis
    pub db_type: String,
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    /// mysql/pg: 默认数据库; redis: 逻辑库编号(0-15)
    #[serde(default)]
    pub database: String,
    /// 展示用颜色(树节点圆点)
    #[serde(default)]
    pub color: String,
    /// 左栏分组名(空串表示未分组)
    #[serde(default)]
    pub group: String,
    #[serde(default)]
    pub kafka: Option<KafkaConfig>,
    #[serde(default)]
    pub mqtt: Option<MqttConfig>,
    #[serde(default)]
    pub oss: Option<OssConfig>,
    #[serde(default)]
    pub clickhouse: Option<ClickHouseConfig>,
    /// 启用 TLS（TCP 类为 SSL/TLS，HTTP 类为 HTTPS）；None 表示沿用各驱动的历史默认行为
    #[serde(default)]
    pub tls: Option<bool>,
    /// 跳过服务器证书校验（自签证书或证书未包含当前访问 IP / 域名时使用）
    /// alias 兼容旧配置字段 es_skip_tls_verify
    #[serde(default, alias = "es_skip_tls_verify")]
    pub tls_skip_verify: bool,
}

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "snake_case")]
pub enum ModelProtocol {
    #[default]
    Openai,
    OpenaiResponses,
    Anthropic,
    Gemini,
}

/// 自定义 AI 模型配置;旧配置缺少协议时默认为 OpenAI 兼容
#[derive(Serialize, Deserialize, Clone, Default)]
pub struct ModelConfig {
    #[serde(default)]
    pub id: String,
    pub name: String,
    pub base_url: String,
    #[serde(default)]
    pub api_key: String,
    pub model: String,
    #[serde(default)]
    pub protocol: ModelProtocol,
    #[serde(default)]
    pub input_tokens: Option<u32>,
    #[serde(default)]
    pub output_tokens: Option<u32>,
    #[serde(default)]
    pub supports_images: bool,
}

/// Git 同步配置
#[derive(Serialize, Deserialize, Clone, Default)]
pub struct SyncConfig {
    #[serde(default)]
    pub remote_url: String,
    /// 留空时使用 main；远程不存在该分支时自动新建
    #[serde(default)]
    pub branch: String,
    /// Git 认证用户名
    #[serde(default)]
    pub username: String,
    /// Git 认证密码或访问令牌
    #[serde(default)]
    pub password: String,
    /// 提交作者邮箱
    #[serde(default)]
    pub email: String,
}

/// 内置 MCP 服务配置
#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct McpConfig {
    /// 上次退出时是否处于运行状态：下次启动自动拉起
    pub enabled: bool,
    pub port: u16,
    /// Bearer Token，空串时首次启动自动生成
    pub token: String,
    /// 只读模式：禁止执行写入类 SQL / Redis 命令
    pub read_only: bool,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port: 8787,
            token: String::new(),
            read_only: false,
        }
    }
}

/// 应用总配置(持久化为 JSON)
#[derive(Serialize, Deserialize, Clone, Default)]
pub struct AppConfig {
    #[serde(default)]
    pub connections: Vec<Connection>,
    #[serde(default)]
    pub models: Vec<ModelConfig>,
    #[serde(default)]
    pub active_model_id: String,
    #[serde(default)]
    pub sync: SyncConfig,
    #[serde(default)]
    pub mcp: McpConfig,
}

/// 配置读写句柄；内部用 Arc 共享，MCP 服务线程可持有同一份配置
#[derive(Clone)]
pub struct ConfigStore {
    inner: Arc<ConfigStoreInner>,
}

struct ConfigStoreInner {
    path: Mutex<PathBuf>,
    write_lock: Mutex<()>,
}

impl ConfigStore {
    pub fn new(mut dir: PathBuf) -> Self {
        let _ = fs::create_dir_all(&dir);
        dir.push("config.json");
        Self {
            inner: Arc::new(ConfigStoreInner {
                path: Mutex::new(dir),
                write_lock: Mutex::new(()),
            }),
        }
    }

    pub fn read(&self) -> Result<AppConfig, String> {
        let p = self.inner.path.lock().unwrap();
        match fs::read_to_string(&*p) {
            Ok(s) => serde_json::from_str(&s).map_err(|e| format!("配置解析失败: {e}")),
            Err(_) => Ok(AppConfig::default()),
        }
    }

    /// 内置同步仓库目录：位于应用配置目录下的 sync-repo，不向用户暴露
    pub fn sync_repo_dir(&self) -> PathBuf {
        let p = self.inner.path.lock().unwrap();
        p.parent()
            .map(|dir| dir.join("sync-repo"))
            .unwrap_or_else(|| PathBuf::from("sync-repo"))
    }

    pub fn write(&self, cfg: &AppConfig) -> Result<(), String> {
        let _g = self.inner.write_lock.lock().unwrap();
        let p = self.inner.path.lock().unwrap();
        let s = serde_json::to_string_pretty(cfg).map_err(|e| format!("配置序列化失败: {e}"))?;
        fs::write(&*p, s).map_err(|e| format!("配置写入失败: {e}"))
    }
}
