//! S3 兼容对象存储（AWS Signature V4）
//!
//! 覆盖 Cloudflare R2 / AWS S3 / MinIO / 腾讯 COS 等 S3 兼容服务。
//! 只做元数据与对象读写，不把对象存储伪装成关系型数据库：
//! 库级 = Bucket，表级 = 对象 / 前缀，无列级，不支持 SQL。
//! 凭据只从本机连接配置读取，日志与错误中不得输出密钥。

use super::oss::{BucketInfo, ObjectInfo, ObjectListResult};
use super::TransferProgressFn;
use crate::config::Connection;
use chrono::{DateTime, Utc};
use futures_util::TryStreamExt;
use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

type HmacSha256 = Hmac<Sha256>;

/// 空请求体的 SHA-256
const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// 连接端点解析结果
struct Endpoint {
    scheme: String,
    /// host[:port]，不含 bucket 前缀
    host: String,
    region: String,
    access_key: String,
    secret: String,
    session_token: String,
    /// true 时使用 `endpoint/bucket/key`，false 时使用 `bucket.endpoint/key`
    path_style: bool,
    /// 跳过 HTTPS 证书校验（自签 / IP 证书）
    skip_tls_verify: bool,
}

impl Endpoint {
    fn of(c: &Connection) -> Result<Self, String> {
        let cfg = c.oss.clone().unwrap_or_default();
        let scheme = if cfg.scheme == "http" { "http" } else { "https" }.to_string();
        let mut host = c.host.trim().to_string();
        if host.is_empty() {
            return Err("请填写 S3 Endpoint（如 s3.amazonaws.com 或 <account>.r2.cloudflarestorage.com）".into());
        }
        // 容忍用户把协议写进 Endpoint
        for p in ["https://", "http://"] {
            if let Some(rest) = host.strip_prefix(p) {
                host = rest.trim_end_matches('/').to_string();
            }
        }
        if !host.contains(':') && c.port != 0 && !((scheme == "https" && c.port == 443) || (scheme == "http" && c.port == 80)) {
            host = format!("{host}:{}", c.port);
        }
        if c.username.trim().is_empty() || c.password.is_empty() {
            return Err("请填写 Access Key ID 与 Secret Access Key".into());
        }
        let mut region = cfg.region.trim().to_string();
        if region.is_empty() {
            // R2 固定 auto，其余按 AWS 默认
            region = if host.contains("r2.cloudflarestorage.com") { "auto".into() } else { "us-east-1".into() };
        }
        Ok(Self {
            scheme,
            host,
            region,
            access_key: c.username.trim().to_string(),
            secret: c.password.clone(),
            session_token: cfg.sts_token.trim().to_string(),
            path_style: cfg.path_style,
            skip_tls_verify: c.tls_skip_verify,
        })
    }

    /// 请求 Host（虚拟主机风格会带 bucket 前缀）
    fn host_for(&self, bucket: &str) -> String {
        if bucket.is_empty() || self.path_style {
            self.host.clone()
        } else {
            format!("{bucket}.{}", self.host)
        }
    }

    /// Canonical URI（已做一次 RFC 3986 编码，保留 `/`）
    fn uri(&self, bucket: &str, key: &str) -> String {
        let key = encode_key(key);
        if self.path_style {
            match (bucket.is_empty(), key.is_empty()) {
                (true, _) => "/".to_string(),
                (false, true) => format!("/{}", encode(bucket)),
                (false, false) => format!("/{}/{}", encode(bucket), key),
            }
        } else if key.is_empty() {
            "/".to_string()
        } else {
            format!("/{key}")
        }
    }

    fn url(&self, bucket: &str, key: &str, params: &[(String, String)]) -> String {
        let q = canonical_query(params);
        let mut url = format!("{}://{}{}", self.scheme, self.host_for(bucket), self.uri(bucket, key));
        if !q.is_empty() {
            url.push('?');
            url.push_str(&q);
        }
        url
    }

    /// 计算请求签名，返回 (x-amz-date, Authorization)
    fn sign(&self, method: &str, bucket: &str, key: &str, params: &[(String, String)], payload_hash: &str) -> (String, String) {
        let now = Utc::now();
        let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
        let date_stamp = now.format("%Y%m%d").to_string();
        let scope = format!("{date_stamp}/{}/s3/aws4_request", self.region);

        let mut headers: Vec<(String, String)> = vec![
            ("host".into(), self.host_for(bucket)),
            ("x-amz-content-sha256".into(), payload_hash.to_string()),
            ("x-amz-date".into(), amz_date.clone()),
        ];
        if !self.session_token.is_empty() {
            headers.push(("x-amz-security-token".into(), self.session_token.clone()));
        }
        headers.sort_by(|a, b| a.0.cmp(&b.0));
        let signed_headers = headers.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>().join(";");
        let canonical_headers = headers.iter().map(|(k, v)| format!("{k}:{v}\n")).collect::<String>();

        let canonical_request = format!(
            "{method}\n{}\n{}\n{canonical_headers}\n{signed_headers}\n{payload_hash}",
            self.uri(bucket, key),
            canonical_query(params),
        );
        let string_to_sign = format!(
            "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
            sha256_hex(canonical_request.as_bytes())
        );
        let signature = hex(&hmac_sha256(&signing_key(&self.secret, &date_stamp, &self.region), &string_to_sign));
        let auth = format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
            self.access_key
        );
        (amz_date, auth)
    }
}

/// RFC 3986 编码：保留 A-Z a-z 0-9 - _ . ~
fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(*b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 对象 Key 编码：保留 `/` 作为路径分隔符
fn encode_key(key: &str) -> String {
    key.split('/').map(encode).collect::<Vec<_>>().join("/")
}

/// Canonical Query String：按编码后的键值排序
fn canonical_query(params: &[(String, String)]) -> String {
    let mut pairs: Vec<String> = params
        .iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| format!("{}={}", encode(k), encode(v)))
        .collect();
    pairs.sort();
    pairs.join("&")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex(&hasher.finalize())
}

fn hmac_sha256(key: &[u8], data: &str) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC 支持任意密钥长度");
    mac.update(data.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

fn signing_key(secret: &str, date_stamp: &str, region: &str) -> Vec<u8> {
    let k_date = hmac_sha256(format!("AWS4{secret}").as_bytes(), date_stamp);
    let k_region = hmac_sha256(&k_date, region);
    let k_service = hmac_sha256(&k_region, "s3");
    hmac_sha256(&k_service, "aws4_request")
}

fn client(ep: &Endpoint) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .danger_accept_invalid_certs(ep.skip_tls_verify)
        .build()
        .map_err(|e| format!("初始化 HTTP 客户端失败: {e}"))
}

/// 构造带 SigV4 签名的请求
fn signed(
    ep: &Endpoint,
    client: &reqwest::Client,
    method: reqwest::Method,
    bucket: &str,
    key: &str,
    params: &[(String, String)],
    payload_hash: &str,
) -> reqwest::RequestBuilder {
    let (date, auth) = ep.sign(method.as_str(), bucket, key, params, payload_hash);
    let mut req = client
        .request(method, ep.url(bucket, key, params))
        .header("x-amz-date", date)
        .header("x-amz-content-sha256", payload_hash)
        .header("Authorization", auth);
    if !ep.session_token.is_empty() {
        req = req.header("x-amz-security-token", &ep.session_token);
    }
    req
}

/// 解析 S3 错误 XML：Code + Message
async fn check(resp: reqwest::Response) -> Result<reqwest::Response, String> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let body = resp.text().await.unwrap_or_default();
    let code = tag(&body, "Code").unwrap_or("");
    let msg = tag(&body, "Message").unwrap_or("");
    let hint = match code {
        "InvalidAccessKeyId" => "，请检查 Access Key ID 是否正确或已禁用",
        "SignatureDoesNotMatch" => "，请检查 Secret Access Key、Region 与本机系统时间",
        "AccessDenied" => "，请检查该 Access Key 是否具备 Bucket / 对象权限",
        "NoSuchBucket" => "，请检查 Bucket 名称、Endpoint 与 Region 配置",
        "NoSuchKey" => "，对象不存在或已被删除",
        "BucketAlreadyOwnedByYou" | "BucketAlreadyExists" => "，Bucket 名称已被占用，请更换名称",
        "BucketNotEmpty" => "，Bucket 非空，请先删除全部对象",
        "InvalidBucketName" => "，Bucket 名称不合法（3–63 位小写字母 / 数字 / 点 / 短横线）",
        _ => "",
    };
    if code.is_empty() && msg.is_empty() {
        Err(format!("S3 请求失败（HTTP {}）", status.as_u16()))
    } else {
        Err(format!("{code}: {msg}（HTTP {}）{hint}", status.as_u16()))
    }
}

fn tag<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let s = xml.find(&open)? + open.len();
    let e = xml[s..].find(&close)? + s;
    Some(&xml[s..e])
}

fn blocks<'a>(xml: &'a str, name: &str) -> Vec<&'a str> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(i) = rest.find(&open) {
        let start = i + open.len();
        match rest[start..].find(&close) {
            Some(j) => {
                out.push(&rest[start..start + j]);
                rest = &rest[start + j + close.len()..];
            }
            None => break,
        }
    }
    out
}

/* ────────────────── 操作 ────────────────── */

pub async fn test(c: &Connection) -> Result<String, String> {
    let ep = Endpoint::of(c)?;
    let http = client(&ep)?;
    let bucket = c.database.trim();
    if bucket.is_empty() {
        let buckets = list_buckets(&ep, &http).await?;
        return Ok(format!("连接成功，账号下共 {} 个 Bucket", buckets.len()));
    }
    let req = signed(&ep, &http, reqwest::Method::HEAD, bucket, "", &[], EMPTY_SHA256);
    let resp = req.send().await.map_err(|e| format!("网络请求失败: {e}"))?;
    check(resp).await?;
    Ok(format!("连接成功，Bucket `{bucket}` 可访问"))
}

pub async fn list_bucket_names(c: &Connection) -> Result<Vec<String>, String> {
    let ep = Endpoint::of(c)?;
    let http = client(&ep)?;
    match list_buckets(&ep, &http).await {
        Ok(list) => {
            let mut names: Vec<String> = list.into_iter().map(|b| b.name).collect();
            names.sort();
            Ok(names)
        }
        // 无 ListBuckets 权限但配置了默认 Bucket 时，仍允许浏览该 Bucket
        Err(e) => {
            let fallback = c.database.trim();
            if fallback.is_empty() {
                Err(e)
            } else {
                Ok(vec![fallback.to_string()])
            }
        }
    }
}

async fn list_buckets(ep: &Endpoint, http: &reqwest::Client) -> Result<Vec<BucketInfo>, String> {
    let req = signed(ep, http, reqwest::Method::GET, "", "", &[], EMPTY_SHA256);
    let resp = check(req.send().await.map_err(|e| format!("网络请求失败: {e}"))?).await?;
    let body = resp.text().await.map_err(|e| format!("读取响应失败: {e}"))?;
    Ok(blocks(&body, "Bucket")
        .into_iter()
        .map(|b| BucketInfo {
            name: tag(b, "Name").unwrap_or("").to_string(),
            creation_date: tag(b, "CreationDate").unwrap_or("").to_string(),
        })
        .filter(|b| !b.name.is_empty())
        .collect())
}

/// 创建 Bucket。除 us-east-1 外的区域需要带 LocationConstraint 请求体。
async fn create_bucket(ep: &Endpoint, http: &reqwest::Client, bucket: &str) -> Result<(), String> {
    if bucket.trim().is_empty() {
        return Err("Bucket 名称不能为空".into());
    }
    let body = if ep.region == "us-east-1" {
        String::new()
    } else {
        format!(
            "<CreateBucketConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><LocationConstraint>{}</LocationConstraint></CreateBucketConfiguration>",
            ep.region
        )
    };
    let payload_hash = sha256_hex(body.as_bytes());
    let mut req = signed(ep, http, reqwest::Method::PUT, bucket, "", &[], &payload_hash)
        .header("Content-Length", body.len().to_string());
    if !body.is_empty() {
        req = req.header("Content-Type", "application/xml").body(body);
    }
    check(req.send().await.map_err(|e| format!("创建 Bucket 请求失败: {e}"))?).await?;
    Ok(())
}

async fn delete_bucket(ep: &Endpoint, http: &reqwest::Client, bucket: &str) -> Result<(), String> {
    if bucket.trim().is_empty() {
        return Err("Bucket 名称不能为空".into());
    }
    let req = signed(ep, http, reqwest::Method::DELETE, bucket, "", &[], EMPTY_SHA256);
    check(req.send().await.map_err(|e| format!("删除 Bucket 请求失败: {e}"))?).await?;
    Ok(())
}

/// 单页原始列表结果（含续页游标）
struct RawPage {
    objects: Vec<ObjectInfo>,
    next_token: Option<String>,
}

async fn fetch_objects(
    ep: &Endpoint,
    http: &reqwest::Client,
    bucket: &str,
    prefix: &str,
    continuation: &str,
    max_keys: u32,
) -> Result<RawPage, String> {
    if bucket.is_empty() {
        return Err("请先选择 Bucket".into());
    }
    let mut params: Vec<(String, String)> = vec![
        ("list-type".into(), "2".into()),
        ("prefix".into(), prefix.to_string()),
        ("delimiter".into(), "/".into()),
        ("max-keys".into(), max_keys.to_string()),
        ("continuation-token".into(), continuation.to_string()),
    ];
    params.retain(|(_, v)| !v.is_empty());
    let req = signed(ep, http, reqwest::Method::GET, bucket, "", &params, EMPTY_SHA256);
    let resp = check(req.send().await.map_err(|e| format!("网络请求失败: {e}"))?).await?;
    let body = resp.text().await.map_err(|e| format!("读取响应失败: {e}"))?;

    let mut objects: Vec<ObjectInfo> = blocks(&body, "Contents")
        .into_iter()
        .map(|o| ObjectInfo {
            key: tag(o, "Key").unwrap_or("").to_string(),
            is_folder: false,
            size: tag(o, "Size").and_then(|v| v.parse().ok()).unwrap_or(0),
            last_modified: tag(o, "LastModified").unwrap_or("").to_string(),
            etag: tag(o, "ETag").unwrap_or("").trim_matches('"').to_string(),
            storage_class: tag(o, "StorageClass").unwrap_or("").to_string(),
        })
        .filter(|o| !o.key.is_empty())
        .collect();
    for cp in blocks(&body, "CommonPrefixes") {
        if let Some(p) = tag(cp, "Prefix") {
            objects.push(ObjectInfo {
                key: p.to_string(),
                is_folder: true,
                ..Default::default()
            });
        }
    }
    let next_token = tag(&body, "NextContinuationToken").map(|s| s.to_string());
    Ok(RawPage { objects, next_token })
}

/* ── 列表索引缓存：排序 / 时间筛选 / 分页在服务端完成，翻页不必重复扫描 ── */

const INDEX_TTL: Duration = Duration::from_secs(30);
const MAX_INDEX_ENTRIES: usize = 16;
/// 单次扫描的对象上限，避免超大 Bucket 长时间阻塞
const MAX_SCAN_OBJECTS: usize = 200_000;
/// 文本预览最多读取的字节数
const MAX_PREVIEW_BYTES: usize = 512 * 1024;

struct IndexEntry {
    created: Instant,
    objects: Vec<ObjectInfo>,
    scan_truncated: bool,
}

fn index_cache() -> &'static Mutex<HashMap<String, IndexEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<String, IndexEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cache_get(key: &str) -> Option<(Vec<ObjectInfo>, bool)> {
    let mut cache = index_cache().lock().ok()?;
    let entry = cache.get(key)?;
    if entry.created.elapsed() > INDEX_TTL {
        cache.remove(key);
        return None;
    }
    Some((entry.objects.clone(), entry.scan_truncated))
}

fn cache_put(key: String, objects: Vec<ObjectInfo>, scan_truncated: bool) {
    let Ok(mut cache) = index_cache().lock() else { return };
    if cache.len() >= MAX_INDEX_ENTRIES {
        cache.clear();
    }
    cache.insert(key, IndexEntry { created: Instant::now(), objects, scan_truncated });
}

/// 对象变动（上传 / 删除）后索引失效
fn cache_clear() {
    if let Ok(mut cache) = index_cache().lock() {
        cache.clear();
    }
}

fn parse_time(v: &str, label: &str) -> Result<Option<DateTime<Utc>>, String> {
    let v = v.trim();
    if v.is_empty() {
        return Ok(None);
    }
    DateTime::parse_from_rfc3339(v)
        .map(|d| Some(d.with_timezone(&Utc)))
        .map_err(|_| format!("{label}格式不正确，请使用 ISO 8601（如 2026-01-01T00:00:00Z）"))
}

fn object_time(o: &ObjectInfo) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(o.last_modified.trim())
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

fn in_range(o: &ObjectInfo, start: Option<DateTime<Utc>>, end: Option<DateTime<Utc>>) -> bool {
    if o.is_folder || (start.is_none() && end.is_none()) {
        return true;
    }
    let Some(t) = object_time(o) else { return true };
    start.map_or(true, |s| t >= s) && end.map_or(true, |e| t <= e)
}

fn sort_objects(list: &mut [ObjectInfo], sort: &str) {
    let by_name = sort.starts_with("name");
    let desc = sort.ends_with("desc");
    list.sort_by(|a, b| {
        if a.is_folder != b.is_folder {
            return if a.is_folder { Ordering::Less } else { Ordering::Greater };
        }
        let ord = if by_name {
            a.key.cmp(&b.key)
        } else {
            let ta = object_time(a);
            let tb = object_time(b);
            ta.cmp(&tb).then_with(|| a.key.cmp(&b.key))
        };
        if desc { ord.reverse() } else { ord }
    });
}

/// 扫描前缀下全部对象并按时间区间过滤（S3 列表接口不支持时间范围与排序，只能在本地聚合）
async fn scan_objects(
    ep: &Endpoint,
    http: &reqwest::Client,
    bucket: &str,
    prefix: &str,
    start: Option<DateTime<Utc>>,
    end: Option<DateTime<Utc>>,
) -> Result<(Vec<ObjectInfo>, bool), String> {
    let mut token = String::new();
    let mut objects: Vec<ObjectInfo> = Vec::new();
    let mut scanned = 0usize;
    loop {
        let page = fetch_objects(ep, http, bucket, prefix, &token, 1000).await?;
        scanned += page.objects.len();
        objects.extend(page.objects.into_iter().filter(|o| in_range(o, start, end)));
        let Some(next) = page.next_token else { break };
        if scanned >= MAX_SCAN_OBJECTS {
            return Ok((objects, true));
        }
        token = next;
    }
    Ok((objects, false))
}

#[allow(clippy::too_many_arguments)]
async fn list_page(
    c: &Connection,
    ep: &Endpoint,
    http: &reqwest::Client,
    bucket: &str,
    prefix: &str,
    start_raw: &str,
    end_raw: &str,
    sort: &str,
    page: u32,
    page_size: u32,
    refresh: bool,
) -> Result<ObjectListResult, String> {
    if bucket.is_empty() {
        return Err("请先选择 Bucket".into());
    }
    let start = parse_time(start_raw, "开始时间")?;
    let end = parse_time(end_raw, "结束时间")?;
    if let (Some(s), Some(e)) = (start, end) {
        if s > e {
            return Err("开始时间不能晚于结束时间".into());
        }
    }
    let key = format!("s3|{}|{}|{}|{start_raw}|{end_raw}", c.id, bucket, prefix);
    let cached = if refresh { None } else { cache_get(&key) };
    let (mut objects, scan_truncated) = match cached {
        Some(hit) => hit,
        None => {
            let scanned = scan_objects(ep, http, bucket, prefix, start, end).await?;
            cache_put(key, scanned.0.clone(), scanned.1);
            scanned
        }
    };

    sort_objects(&mut objects, sort);
    let page_size = page_size.clamp(1, 1000);
    let total = objects.len();
    let total_pages = (total + page_size as usize - 1) / page_size as usize;
    let total_pages = total_pages.max(1);
    let page = page.max(1).min(total_pages as u32);
    let begin = (page as usize - 1) * page_size as usize;
    let objects: Vec<ObjectInfo> = objects.into_iter().skip(begin).take(page_size as usize).collect();
    Ok(ObjectListResult {
        prefix: prefix.to_string(),
        objects,
        total,
        page,
        page_size,
        scan_truncated,
    })
}

/// 读取文本类对象内容用于在线预览；超出上限的部分截断
async fn get_object_text(ep: &Endpoint, http: &reqwest::Client, bucket: &str, key: &str) -> Result<Value, String> {
    if bucket.is_empty() || key.is_empty() {
        return Err("Bucket 与对象 Key 不能为空".into());
    }
    let req = signed(ep, http, reqwest::Method::GET, bucket, key, &[], EMPTY_SHA256);
    let mut resp = check(req.send().await.map_err(|e| format!("网络请求失败: {e}"))?).await?;
    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let size = resp.content_length().unwrap_or(0);
    let mut buf: Vec<u8> = Vec::new();
    let mut truncated = false;
    while let Some(chunk) = resp.chunk().await.map_err(|e| format!("读取对象内容失败: {e}"))? {
        let room = MAX_PREVIEW_BYTES.saturating_sub(buf.len());
        if chunk.len() > room {
            buf.extend_from_slice(&chunk[..room]);
            truncated = true;
            break;
        }
        buf.extend_from_slice(&chunk);
        if buf.len() >= MAX_PREVIEW_BYTES {
            truncated = true;
            break;
        }
    }
    Ok(serde_json::json!({
        "key": key,
        "content_type": content_type,
        "size": size,
        "text": String::from_utf8_lossy(&buf),
        "truncated": truncated,
    }))
}

async fn head_object(ep: &Endpoint, http: &reqwest::Client, bucket: &str, key: &str) -> Result<Value, String> {
    let req = signed(ep, http, reqwest::Method::HEAD, bucket, key, &[], EMPTY_SHA256);
    let resp = check(req.send().await.map_err(|e| format!("网络请求失败: {e}"))?).await?;
    let h = resp.headers();
    let get = |name: &str| h.get(name).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    Ok(serde_json::json!({
        "key": key,
        "size": get("content-length").parse::<u64>().unwrap_or(0),
        "content_type": get("content-type"),
        "etag": get("etag").trim_matches('"').to_string(),
        "last_modified": get("last-modified"),
        "storage_class": get("x-amz-storage-class"),
        "content_md5": get("content-md5"),
    }))
}

async fn delete_object(ep: &Endpoint, http: &reqwest::Client, bucket: &str, key: &str) -> Result<(), String> {
    if key.is_empty() {
        return Err("对象 Key 不能为空".into());
    }
    let req = signed(ep, http, reqwest::Method::DELETE, bucket, key, &[], EMPTY_SHA256);
    check(req.send().await.map_err(|e| format!("网络请求失败: {e}"))?).await?;
    Ok(())
}

/// 生成临时下载地址（SigV4 预签名 URL）
fn presign_url(ep: &Endpoint, bucket: &str, key: &str, expires_secs: i64) -> Result<Value, String> {
    if bucket.is_empty() || key.is_empty() {
        return Err("Bucket 与对象 Key 不能为空".into());
    }
    let expires = expires_secs.clamp(60, 604_800);
    let now = Utc::now();
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date_stamp = now.format("%Y%m%d").to_string();
    let scope = format!("{date_stamp}/{}/s3/aws4_request", ep.region);

    let mut params: Vec<(String, String)> = vec![
        ("X-Amz-Algorithm".into(), "AWS4-HMAC-SHA256".into()),
        ("X-Amz-Credential".into(), format!("{}/{scope}", ep.access_key)),
        ("X-Amz-Date".into(), amz_date.clone()),
        ("X-Amz-Expires".into(), expires.to_string()),
        ("X-Amz-SignedHeaders".into(), "host".into()),
    ];
    if !ep.session_token.is_empty() {
        params.push(("X-Amz-Security-Token".into(), ep.session_token.clone()));
    }
    let query = canonical_query(&params);
    let canonical_request = format!(
        "GET\n{}\n{query}\nhost:{}\n\nhost\nUNSIGNED-PAYLOAD",
        ep.uri(bucket, key),
        ep.host_for(bucket)
    );
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );
    let signature = hex(&hmac_sha256(&signing_key(&ep.secret, &date_stamp, &ep.region), &string_to_sign));
    let url = format!(
        "{}://{}{}?{query}&X-Amz-Signature={signature}",
        ep.scheme,
        ep.host_for(bucket),
        ep.uri(bucket, key)
    );
    Ok(serde_json::json!({
        "url": url,
        "expires_at": (now.timestamp() + expires) * 1000,
    }))
}

/// 流式计算本地文件 SHA-256（SigV4 需要请求体哈希）
async fn sha256_file(
    path: &str,
    key: &str,
    total: u64,
    progress: Option<&TransferProgressFn>,
) -> Result<String, String> {
    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|e| format!("打开本地文件失败: {e}"))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut read: u64 = 0;
    let mut last = Instant::now();
    let mut last_bytes: u64 = 0;
    loop {
        let n = file.read(&mut buf).await.map_err(|e| format!("读取本地文件失败: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        read += n as u64;
        let now = Instant::now();
        let elapsed = now.duration_since(last).as_secs_f64();
        if elapsed >= 0.2 || read >= total {
            if let Some(cb) = progress {
                cb(key, "hashing", read, total, (read - last_bytes) as f64 / elapsed.max(0.001));
            }
            last = now;
            last_bytes = read;
        }
    }
    Ok(hex(&hasher.finalize()))
}

async fn upload_file(
    ep: &Endpoint,
    http: &reqwest::Client,
    bucket: &str,
    key: &str,
    local_path: &str,
    progress: Option<&TransferProgressFn>,
) -> Result<Value, String> {
    if bucket.is_empty() || key.is_empty() {
        return Err("Bucket 与对象 Key 不能为空".into());
    }
    let meta = tokio::fs::metadata(local_path)
        .await
        .map_err(|e| format!("读取本地文件失败: {e}"))?;
    if !meta.is_file() {
        return Err("请选择本地文件而不是目录".into());
    }
    let content_type = mime_guess::from_path(local_path)
        .first_or_octet_stream()
        .to_string();
    let payload_hash = sha256_file(local_path, key, meta.len(), progress).await?;

    let file = tokio::fs::File::open(local_path)
        .await
        .map_err(|e| format!("打开本地文件失败: {e}"))?;
    // 每 200ms 汇报一次已发送字节与瞬时速度；读流受 reqwest 背压约束，可近似视为已上传量
    let total = meta.len();
    let key_owned = key.to_string();
    let progress_cb = progress.cloned();
    let mut sent: u64 = 0;
    let mut last = Instant::now();
    let mut last_bytes: u64 = 0;
    let stream = tokio_util::io::ReaderStream::new(file).inspect_ok(move |chunk| {
        sent += chunk.len() as u64;
        let now = Instant::now();
        let elapsed = now.duration_since(last).as_secs_f64();
        if elapsed >= 0.2 || sent >= total {
            if let Some(cb) = &progress_cb {
                cb(&key_owned, "transfer", sent, total, (sent - last_bytes) as f64 / elapsed.max(0.001));
            }
            last = now;
            last_bytes = sent;
        }
    });
    let body = reqwest::Body::wrap_stream(stream.map_err(std::io::Error::other));

    let req = signed(ep, http, reqwest::Method::PUT, bucket, key, &[], &payload_hash)
        .header("Content-Type", &content_type)
        .header("Content-Length", meta.len().to_string())
        .body(body);
    let resp = check(req.send().await.map_err(|e| format!("上传请求失败: {e}"))?).await?;
    Ok(serde_json::json!({
        "key": key,
        "etag": resp.headers().get("etag").and_then(|v| v.to_str().ok()).unwrap_or("").trim_matches('"'),
        "size": meta.len(),
        "content_type": content_type,
    }))
}

async fn download_file(
    ep: &Endpoint,
    http: &reqwest::Client,
    bucket: &str,
    key: &str,
    local_path: &str,
) -> Result<Value, String> {
    if bucket.is_empty() || key.is_empty() {
        return Err("Bucket 与对象 Key 不能为空".into());
    }
    let req = signed(ep, http, reqwest::Method::GET, bucket, key, &[], EMPTY_SHA256);
    let mut resp = check(req.send().await.map_err(|e| format!("下载请求失败: {e}"))?).await?;
    let total = resp.content_length().unwrap_or(0);
    let mut file = tokio::fs::File::create(local_path)
        .await
        .map_err(|e| format!("创建本地文件失败: {e}"))?;
    let mut written: u64 = 0;
    while let Some(chunk) = resp.chunk().await.map_err(|e| format!("下载中断: {e}"))? {
        file.write_all(&chunk).await.map_err(|e| format!("写入本地文件失败: {e}"))?;
        written += chunk.len() as u64;
    }
    file.flush().await.map_err(|e| format!("写入本地文件失败: {e}"))?;
    Ok(serde_json::json!({ "key": key, "path": local_path, "size": written, "total": total }))
}

/* ────────────────── 命令入口 ────────────────── */

fn str_field(v: &Value, name: &str) -> String {
    v.get(name).and_then(|x| x.as_str()).unwrap_or("").to_string()
}

/// 元数据类操作：list_buckets / list_objects / get_object_text / head_object / delete_object / presign_url
pub async fn request(c: &Connection, req: Value) -> Result<Value, String> {
    let ep = Endpoint::of(c)?;
    let http = client(&ep)?;
    let action = str_field(&req, "action");
    match action.as_str() {
        "list_buckets" => {
            let buckets = list_buckets(&ep, &http).await?;
            Ok(serde_json::to_value(buckets).map_err(|e| e.to_string())?)
        }
        "create_bucket" => {
            create_bucket(&ep, &http, &str_field(&req, "bucket")).await?;
            cache_clear();
            Ok(serde_json::json!({ "ok": true }))
        }
        "delete_bucket" => {
            delete_bucket(&ep, &http, &str_field(&req, "bucket")).await?;
            cache_clear();
            Ok(serde_json::json!({ "ok": true }))
        }
        "list_objects" => {
            let result = list_page(
                c,
                &ep,
                &http,
                &str_field(&req, "bucket"),
                &str_field(&req, "prefix"),
                &str_field(&req, "start_time"),
                &str_field(&req, "end_time"),
                &str_field(&req, "sort"),
                req.get("page").and_then(|v| v.as_u64()).unwrap_or(1).max(1) as u32,
                req.get("page_size").and_then(|v| v.as_u64()).unwrap_or(100).clamp(1, 1000) as u32,
                req.get("refresh").and_then(|v| v.as_bool()).unwrap_or(false),
            )
            .await?;
            Ok(serde_json::to_value(result).map_err(|e| e.to_string())?)
        }
        "get_object_text" => get_object_text(&ep, &http, &str_field(&req, "bucket"), &str_field(&req, "key")).await,
        "head_object" => head_object(&ep, &http, &str_field(&req, "bucket"), &str_field(&req, "key")).await,
        "delete_object" => {
            let result = delete_object(&ep, &http, &str_field(&req, "bucket"), &str_field(&req, "key")).await;
            cache_clear();
            result?;
            Ok(serde_json::json!({ "ok": true }))
        }
        "presign_url" => presign_url(
            &ep,
            &str_field(&req, "bucket"),
            &str_field(&req, "key"),
            req.get("expires_secs").and_then(|v| v.as_i64()).unwrap_or(3600),
        ),
        other => Err(format!("不支持的 S3 操作: {other}")),
    }
}

/// 文件传输：upload_file / download_file
pub async fn transfer(
    c: &Connection,
    req: Value,
    progress: Option<TransferProgressFn>,
) -> Result<Value, String> {
    let ep = Endpoint::of(c)?;
    let http = client(&ep)?;
    let action = str_field(&req, "action");
    let bucket = str_field(&req, "bucket");
    let key = str_field(&req, "key");
    let path = str_field(&req, "local_path");
    match action.as_str() {
        "upload_file" => {
            let result = upload_file(&ep, &http, &bucket, &key, &path, progress.as_ref()).await;
            cache_clear();
            result
        }
        "download_file" => download_file(&ep, &http, &bucket, &key, &path).await,
        other => Err(format!("不支持的 S3 传输操作: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Connection, OssConfig};
    use serde_json::json;

    fn conn(db_type: &str, scheme: &str, path_style: bool) -> Connection {
        Connection {
            id: "test".into(),
            name: "test".into(),
            db_type: db_type.into(),
            host: "127.0.0.1".into(),
            port: 9000,
            username: "admin".into(),
            password: "secret".into(),
            database: "orbit-test".into(),
            oss: Some(OssConfig {
                scheme: scheme.into(),
                sts_token: String::new(),
                region: "us-east-1".into(),
                path_style,
            }),
            ..Default::default()
        }
    }

    #[test]
    fn encodes_object_keys_per_segment() {
        assert_eq!(encode_key("a b/c+d.txt"), "a%20b/c%2Bd.txt");
        assert_eq!(encode_key("/leading//slash"), "/leading//slash");
        assert_eq!(
            encode_key("中文/文件.txt"),
            "%E4%B8%AD%E6%96%87/%E6%96%87%E4%BB%B6.txt"
        );
    }

    #[test]
    fn canonical_query_sorts_and_skips_empty_values() {
        let params = vec![
            ("prefix".to_string(), "b/".to_string()),
            ("list-type".to_string(), "2".to_string()),
            ("continuation-token".to_string(), String::new()),
            ("max-keys".to_string(), "1000".to_string()),
        ];
        assert_eq!(
            canonical_query(&params),
            "list-type=2&max-keys=1000&prefix=b%2F"
        );
    }

    #[test]
    fn rustfs_endpoint_uses_path_style_and_http() {
        let ep = Endpoint::of(&conn("rustfs", "http", true)).unwrap();
        assert_eq!(ep.scheme, "http");
        assert_eq!(ep.region, "us-east-1");
        assert_eq!(ep.host, "127.0.0.1:9000");
        assert_eq!(ep.uri("bucket", "dir/file.txt"), "/bucket/dir/file.txt");
        assert_eq!(ep.host_for("bucket"), "127.0.0.1:9000");
        assert_eq!(
            ep.url("bucket", "dir/file.txt", &[]),
            "http://127.0.0.1:9000/bucket/dir/file.txt"
        );
    }

    #[test]
    fn s3_virtual_host_style_still_supported() {
        let ep = Endpoint::of(&conn("s3", "https", false)).unwrap();
        assert_eq!(ep.uri("bucket", "dir/file.txt"), "/dir/file.txt");
        assert_eq!(ep.host_for("bucket"), "bucket.127.0.0.1:9000");
    }

    /// 真实 RustFS 端到端测试：需显式设置环境变量后手动运行，测试 Bucket 与对象会保留。
    ///
    /// RUSTFS_ENDPOINT=http://180.184.172.234:9010 \
    /// RUSTFS_ACCESS_KEY=... RUSTFS_SECRET_KEY=... \
    /// cargo test --lib rustfs_live_roundtrip -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "requires a live RustFS endpoint"]
    async fn rustfs_live_roundtrip() {
        let raw = std::env::var("RUSTFS_ENDPOINT").expect("缺少 RUSTFS_ENDPOINT");
        let ak = std::env::var("RUSTFS_ACCESS_KEY").expect("缺少 RUSTFS_ACCESS_KEY");
        let sk = std::env::var("RUSTFS_SECRET_KEY").expect("缺少 RUSTFS_SECRET_KEY");
        let bucket = std::env::var("RUSTFS_BUCKET").unwrap_or_else(|_| "orbit-rustfs-test".into());
        let region = std::env::var("RUSTFS_REGION").unwrap_or_else(|_| "us-east-1".into());

        let (scheme, rest) = if let Some(v) = raw.strip_prefix("http://") {
            ("http", v)
        } else if let Some(v) = raw.strip_prefix("https://") {
            ("https", v)
        } else {
            ("http", raw.as_str())
        };
        let rest = rest.trim_end_matches('/');
        let (host, port) = match rest.rsplit_once(':') {
            Some((h, p)) if p.parse::<u16>().is_ok() => (h.to_string(), p.parse().unwrap()),
            _ => (rest.to_string(), if scheme == "https" { 443 } else { 9000 }),
        };

        let conn = Connection {
            id: "rustfs-live".into(),
            name: "RustFS Live".into(),
            db_type: "rustfs".into(),
            host,
            port,
            username: ak,
            password: sk,
            database: bucket.clone(),
            oss: Some(OssConfig {
                scheme: scheme.into(),
                sts_token: String::new(),
                region,
                path_style: true,
            }),
            ..Default::default()
        };

        // 1. ListBuckets：不存在则创建，已存在则复用（保证可重复运行）
        let buckets = request(&conn, json!({ "action": "list_buckets" }))
            .await
            .unwrap();
        let exists = buckets
            .as_array()
            .map(|list| {
                list.iter()
                    .any(|b| b.get("name").and_then(|v| v.as_str()) == Some(bucket.as_str()))
            })
            .unwrap_or(false);
        if !exists {
            request(
                &conn,
                json!({ "action": "create_bucket", "bucket": bucket }),
            )
            .await
            .expect("创建 Bucket 失败");
            println!("已创建测试 Bucket: {bucket}");
        } else {
            println!("复用测试 Bucket: {bucket}");
        }

        // 2. 连接测试（HEAD Bucket）
        let detail = test(&conn).await.expect("连接测试失败");
        println!("连接测试: {detail}");
        let detail = crate::db::test_connection(&conn)
            .await
            .expect("db::test_connection 分发失败");
        println!("分发测试: {detail}");
        let databases = crate::db::list_databases(&conn)
            .await
            .expect("db::list_databases 分发失败");
        assert!(
            databases.iter().any(|d| d == &bucket),
            "Bucket 未出现在连接树中"
        );

        // 3. 上传测试对象
        let key = "orbit-data/rustfs-smoke.txt";
        let content = "OrbitData RustFS live smoke test\n中文内容校验\n";
        let stamp = std::process::id();
        let local = std::env::temp_dir().join(format!("orbit-rustfs-upload-{stamp}.txt"));
        std::fs::write(&local, content).unwrap();
        let uploaded = transfer(
            &conn,
            json!({
                "action": "upload_file",
                "bucket": bucket,
                "key": key,
                "local_path": local.to_string_lossy(),
            }),
            None,
        )
        .await
        .expect("上传失败");
        println!("上传完成: {uploaded}");
        let _ = std::fs::remove_file(&local);

        // 4. HeadObject
        let head = request(
            &conn,
            json!({ "action": "head_object", "bucket": bucket, "key": key }),
        )
        .await
        .expect("HeadObject 失败");
        assert_eq!(
            head.get("size").and_then(|v| v.as_u64()),
            Some(content.len() as u64)
        );

        // 5. ListObjects（前缀过滤）
        let list = request(
            &conn,
            json!({
                "action": "list_objects",
                "bucket": bucket,
                "prefix": "orbit-data/",
                "page": 1,
                "page_size": 100,
                "sort": "name-asc",
                "refresh": true,
            }),
        )
        .await
        .expect("ListObjects 失败");
        assert!(
            list.get("objects")
                .and_then(|v| v.as_array())
                .map(|items| items
                    .iter()
                    .any(|o| o.get("key").and_then(|v| v.as_str()) == Some(key)))
                .unwrap_or(false),
            "列出的对象中没有 {key}"
        );

        // 6. GetObject 文本预览
        let text = request(
            &conn,
            json!({ "action": "get_object_text", "bucket": bucket, "key": key }),
        )
        .await
        .expect("GetObject 失败");
        assert_eq!(text.get("text").and_then(|v| v.as_str()), Some(content));

        // 7. 预签名 URL（匿名 GET）
        let signed = request(
            &conn,
            json!({ "action": "presign_url", "bucket": bucket, "key": key, "expires_secs": 900 }),
        )
        .await
        .expect("生成预签名 URL 失败");
        let url = signed.get("url").and_then(|v| v.as_str()).unwrap();
        let http = reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .build()
            .unwrap();
        let body = http
            .get(url)
            .send()
            .await
            .expect("预签名 GET 请求失败")
            .text()
            .await
            .unwrap();
        assert_eq!(body, content);

        // 8. 下载对象
        let downloaded = std::env::temp_dir().join(format!("orbit-rustfs-download-{stamp}.txt"));
        transfer(
            &conn,
            json!({
                "action": "download_file",
                "bucket": bucket,
                "key": key,
                "local_path": downloaded.to_string_lossy(),
            }),
            None,
        )
        .await
        .expect("下载失败");
        assert_eq!(std::fs::read_to_string(&downloaded).unwrap(), content);
        let _ = std::fs::remove_file(&downloaded);

        // 9. DeleteObject：另建临时对象并删除，保留主测试对象
        let del_key = "orbit-data/delete-me.txt";
        let tmp_local = std::env::temp_dir().join(format!("orbit-rustfs-delete-{stamp}.txt"));
        std::fs::write(&tmp_local, "temporary object").unwrap();
        transfer(
            &conn,
            json!({
                "action": "upload_file",
                "bucket": bucket,
                "key": del_key,
                "local_path": tmp_local.to_string_lossy(),
            }),
            None,
        )
        .await
        .expect("上传待删除对象失败");
        let _ = std::fs::remove_file(&tmp_local);
        request(
            &conn,
            json!({ "action": "delete_object", "bucket": bucket, "key": del_key }),
        )
        .await
        .expect("DeleteObject 失败");
        let after = request(
            &conn,
            json!({
                "action": "list_objects",
                "bucket": bucket,
                "prefix": "orbit-data/",
                "page": 1,
                "page_size": 100,
                "sort": "name-asc",
                "refresh": true,
            }),
        )
        .await
        .expect("删除后 ListObjects 失败");
        assert!(
            after
                .get("objects")
                .and_then(|v| v.as_array())
                .map(|items| !items
                    .iter()
                    .any(|o| o.get("key").and_then(|v| v.as_str()) == Some(del_key)))
                .unwrap_or(true),
            "DeleteObject 后对象仍然存在"
        );
        assert!(
            request(
                &conn,
                json!({ "action": "head_object", "bucket": bucket, "key": del_key })
            )
            .await
            .is_err(),
            "DeleteObject 后 HeadObject 不应成功"
        );

        // 10. 临时 Bucket 创建 / 删除（不保留）
        let tmp_bucket = format!("orbit-rustfs-tmp-{stamp}");
        request(
            &conn,
            json!({ "action": "create_bucket", "bucket": tmp_bucket }),
        )
        .await
        .expect("创建临时 Bucket 失败");
        let listed = request(&conn, json!({ "action": "list_buckets" }))
            .await
            .unwrap();
        assert!(
            listed
                .as_array()
                .map(|list| list
                    .iter()
                    .any(|b| b.get("name").and_then(|v| v.as_str()) == Some(tmp_bucket.as_str())))
                .unwrap_or(false),
            "新建的临时 Bucket 未出现在列表中"
        );
        request(
            &conn,
            json!({ "action": "delete_bucket", "bucket": tmp_bucket }),
        )
        .await
        .expect("删除临时 Bucket 失败");
        let listed = request(&conn, json!({ "action": "list_buckets" }))
            .await
            .unwrap();
        assert!(
            listed
                .as_array()
                .map(|list| !list
                    .iter()
                    .any(|b| b.get("name").and_then(|v| v.as_str()) == Some(tmp_bucket.as_str())))
                .unwrap_or(true),
            "删除后临时 Bucket 仍然存在"
        );

        println!("RustFS 端到端测试通过，测试对象已保留: {bucket}/{key}");
    }
}
