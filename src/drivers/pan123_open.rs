//! 123 Open 驱动（对齐 Go 版 drivers/123_open，OpenList 4.2.10）
//!
//! - 授权：在线 renewapi（RefreshToken）> ClientID+ClientSecret > 仅 AccessToken（被动模式）
//! - 列目录：GET https://open-api.123pan.com/api/v2/file/list
//! - 下载：GET /api/v1/file/download_info；直链模式 GET /api/v1/direct-link/url（可选 auth_key 签名）
//! - 上传：/upload/v2/file/create → 分片 multipart POST {servers[0]}/upload/v2/file/slice → 轮询 upload_complete
//! - 每个接口按 Go 版 InitApiInfo 的 QPS 表限流；code=429 时 sleep 500ms 后重试

use super::DownloadInfo;
use crate::config::{Credential, Entry, Store};
use md5::{Digest, Md5};
use reqwest::{Client, Method};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::Semaphore;
use uuid::Uuid;

const API: &str = "https://open-api.123pan.com";
const ONLINE_REFRESH: &str = "https://api.oplist.org/123cloud/renewapi";
const ACCESS_TOKEN_URL: &str = "https://open-api.123pan.com/api/v1/access_token";

/// 对齐 Go 版 util.go 的 InitApiInfo(url, qps) 表；qps=0 表示不限流
const API_QPS: &[(&str, usize)] = &[
    ("/api/v1/user/info", 1),
    ("/api/v2/file/list", 3),
    ("/api/v1/file/download_info", 5),
    ("/api/v1/direct-link/url", 5),
    ("/upload/v1/file/mkdir", 2),
    ("/api/v1/file/move", 1),
    ("/api/v1/file/name", 1),
    ("/api/v1/file/trash", 2),
    ("/upload/v2/file/create", 2),
    ("/upload/v2/file/upload_complete", 0),
    ("/upload/v2/file/sha1_reuse", 2),
    ("/api/v1/offline/download", 1),
    ("/api/v1/offline/download/process", 5),
];

/// 429 最大重试次数（Go 版无限循环，这里加上限防止永久卡死）
const MAX_THROTTLE_RETRY: u32 = 60;
/// sliceSize 缺失时的兜底分片大小（Go 直接使用服务端值，为 0 时会除零）
const FALLBACK_SLICE_SIZE: u64 = 16 * 1024 * 1024;

/// 额外配置项（对齐 Go 版 Addition 中 Rust Credential 尚未包含的字段）
#[derive(Debug, Clone)]
pub struct Pan123OpenOptions {
    /// 上传线程数（Go: UploadThread，默认 3，取值 1..=32）
    pub upload_thread: u32,
    /// 使用直链（Go: DirectLink）
    pub direct_link: bool,
    /// 直链鉴权私钥（Go: DirectLinkPrivateKey），为空则不签名
    pub direct_link_private_key: String,
    /// 直链有效期（分钟，Go: DirectLinkValidDuration，默认 30）
    pub direct_link_valid_duration: i64,
}

impl Default for Pan123OpenOptions {
    fn default() -> Self {
        Pan123OpenOptions {
            upload_thread: 3,
            direct_link: false,
            direct_link_private_key: String::new(),
            direct_link_valid_duration: 30,
        }
    }
}

pub struct Pan123Open {
    account_id: String,
    http: Client,
    client_id: String,
    client_secret: String,
    refresh_token: Mutex<String>,
    access_token: Mutex<String>,
    use_online_api: bool,
    api_address: String,
    /// access_token 到期时刻（来自服务端 expires_in / expiredAt；被动模式为 now+90d）
    expired_at: Mutex<Option<Instant>>,
    /// 串行化刷新，避免并发请求同时刷新（对齐 Go tokenManager.mu）
    refresh_lock: tokio::sync::Mutex<()>,
    /// 每个接口的 QPS 令牌桶（对齐 Go ApiInfo.Require/Release）
    limiters: HashMap<&'static str, Arc<Semaphore>>,
    /// 缓存的用户 UID（直链签名用，对齐 Go d.UID）
    uid: AtomicU64,
    opts: Pan123OpenOptions,
    store: Arc<Store>,
}

/// 分片上传共享上下文
struct SliceCtx<'a> {
    server: &'a str,
    preupload_id: &'a str,
    name: &'a str,
    tmp: &'a Path,
    size: u64,
    slice_size: u64,
}

impl Pan123Open {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        account_id: &str,
        client_id: String,
        client_secret: String,
        refresh_token: String,
        access_token: String,
        use_online_api: bool,
        api_address: String,
        store: Arc<Store>,
    ) -> Self {
        let api_address = if api_address.is_empty() {
            ONLINE_REFRESH.to_string()
        } else {
            api_address
        };
        // 对齐 Go Init：有主动刷新手段时首个请求刷新（expired_at=None 视为过期）；
        // 否则为被动模式，默认 90 天有效（jwt exp 不可靠），只在 401 时报错。
        let proactive = (use_online_api && !refresh_token.is_empty() && !api_address.is_empty())
            || (!client_id.is_empty() && !client_secret.is_empty());
        let expired_at = if proactive {
            None
        } else {
            Some(Instant::now() + Duration::from_secs(90 * 24 * 3600))
        };
        let mut limiters = HashMap::new();
        for (path, qps) in API_QPS {
            if *qps > 0 {
                limiters.insert(*path, Arc::new(Semaphore::new(*qps)));
            }
        }
        Pan123Open {
            account_id: account_id.to_string(),
            http: Client::new(),
            client_id,
            client_secret,
            refresh_token: Mutex::new(refresh_token),
            access_token: Mutex::new(access_token),
            use_online_api,
            api_address,
            expired_at: Mutex::new(expired_at),
            refresh_lock: tokio::sync::Mutex::new(()),
            limiters,
            uid: AtomicU64::new(0),
            opts: Pan123OpenOptions::default(),
            store,
        }
    }

    /// 设置额外配置项（上传线程、直链模式等），不改变 new() 签名
    pub fn with_options(mut self, opts: Pan123OpenOptions) -> Self {
        let mut opts = opts;
        if opts.upload_thread < 1 || opts.upload_thread > 32 {
            opts.upload_thread = 3;
        }
        if opts.direct_link_valid_duration <= 0 {
            opts.direct_link_valid_duration = 30;
        }
        self.opts = opts;
        self
    }

    fn save_tokens(&self, refresh: Option<&str>, access: &str) {
        *self.access_token.lock().unwrap() = access.to_string();
        if let Some(r) = refresh {
            *self.refresh_token.lock().unwrap() = r.to_string();
        }
        let r = self.refresh_token.lock().unwrap().clone();
        let a = access.to_string();
        let id = self.account_id.clone();
        self.store.update_credential(&id, |cred| {
            if let Credential::Pan123Open {
                refresh_token,
                access_token,
                ..
            } = cred
            {
                *refresh_token = r.clone();
                *access_token = a.clone();
            }
        });
    }

    fn set_expire_unix(&self, exp_unix: i64) {
        let secs = exp_unix - unix_now();
        let at = Instant::now() + Duration::from_secs(secs.max(0) as u64);
        *self.expired_at.lock().unwrap() = Some(at);
    }

    /// 对齐 Go 版 flushAccessToken()
    async fn flush_access_token(&self) -> Result<(), String> {
        let rt = self.refresh_token.lock().unwrap().clone();
        // 1) 在线 renewapi：返回 access_token / refresh_token / expires_in
        if self.use_online_api && !rt.is_empty() && !self.api_address.is_empty() {
            let url = format!(
                "{}?refresh_ui={}&server_use=true&driver_txt=123cloud_oa",
                self.api_address,
                urlencoding::encode(&rt)
            );
            let resp = self
                .http
                .get(&url)
                .send()
                .await
                .map_err(|e| format!("刷新 123 Open token 失败: {e}"))?;
            let v: Value = resp
                .json()
                .await
                .map_err(|e| format!("刷新响应解析失败: {e}"))?;
            let gs = |k: &str| {
                v.get(k)
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string()
            };
            let access = gs("access_token");
            let refresh = gs("refresh_token");
            if access.is_empty() || refresh.is_empty() {
                // Go: error_description > text > message > error
                let mut msg = gs("error_description");
                for k in ["text", "message", "error"] {
                    if msg.is_empty() {
                        msg = gs(k);
                    }
                }
                if msg.is_empty() {
                    return Err("刷新 123 Open token 失败: 在线接口返回的 access_token 或 refresh_token 为空".into());
                }
                return Err(format!("刷新 123 Open token 失败: {msg}"));
            }
            let expires_in = v
                .get("expires_in")
                .and_then(|x| x.as_i64().or_else(|| x.as_str().and_then(|s| s.parse().ok())))
                .unwrap_or(0);
            if expires_in <= 0 {
                return Err("刷新 123 Open token 失败: 在线接口返回的 expires_in 无效".into());
            }
            self.save_tokens(Some(&refresh), &access);
            self.set_expire_unix(unix_now() + expires_in);
            return Ok(());
        }
        // 2) 开发者 API：返回 code/message/data{accessToken, expiredAt(RFC3339)}
        if !self.client_id.is_empty() && !self.client_secret.is_empty() {
            let body = json!({
                "clientID": self.client_id,
                "clientSecret": self.client_secret,
            });
            let resp = self
                .http
                .post(ACCESS_TOKEN_URL)
                .header("platform", "open_platform")
                .header("Content-Type", "application/json")
                .json(&body)
                .send()
                .await
                .map_err(|e| format!("获取 access_token 失败: {e}"))?;
            let v: Value = resp
                .json()
                .await
                .map_err(|e| format!("响应解析失败: {e}"))?;
            let code = v.get("code").and_then(|c| c.as_i64()).unwrap_or(-1);
            if code != 0 {
                let msg = v
                    .get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or("unknown");
                return Err(format!("获取 access_token 失败(code={code}): {msg}"));
            }
            let access = v
                .pointer("/data/accessToken")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let expired_at = v
                .pointer("/data/expiredAt")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            if access.is_empty() || expired_at.is_empty() {
                return Err("开发者 API 返回的 accessToken/expiredAt 为空".into());
            }
            let exp = parse_rfc3339_unix(&expired_at)
                .ok_or_else(|| format!("解析 token 过期时间失败: {expired_at}"))?;
            self.save_tokens(None, &access);
            self.set_expire_unix(exp);
            return Ok(());
        }
        Err("无有效授权方式：AccessToken 已失效，请配置 ClientID+ClientSecret 或 RefreshToken".into())
    }

    /// 未过期（提前 5 分钟视为过期，对齐 Go）的现有 token
    fn valid_token(&self) -> Option<String> {
        let tok = self.access_token.lock().unwrap().clone();
        if tok.is_empty() {
            return None;
        }
        let exp = *self.expired_at.lock().unwrap();
        match exp {
            Some(t) if Instant::now() + Duration::from_secs(300) < t => Some(tok),
            _ => None,
        }
    }

    /// 对齐 Go 版 getAccessToken(forceRefresh)
    async fn get_token(&self, force: bool) -> Result<String, String> {
        if !force {
            if let Some(t) = self.valid_token() {
                return Ok(t);
            }
        }
        let _guard = self.refresh_lock.lock().await;
        if !force {
            // 等锁期间可能已被其他请求刷新
            if let Some(t) = self.valid_token() {
                return Ok(t);
            }
        }
        self.flush_access_token().await?;
        let tok = self.access_token.lock().unwrap().clone();
        Ok(tok)
    }

    /// 对齐 Go 版 Request()：QPS 限流 + 401 强制刷新重试 + 429 sleep 500ms 重试
    async fn request(
        &self,
        method: Method,
        path: &str,
        query: Option<&[(String, String)]>,
        body: Option<Value>,
    ) -> Result<Value, String> {
        let url = format!("{API}{path}");
        let limiter = self.limiters.get(path).cloned();
        let mut refreshed = false;
        let mut throttled = 0u32;
        loop {
            let token = self.get_token(false).await?;
            let mut req = self
                .http
                .request(method.clone(), &url)
                .header("authorization", format!("Bearer {token}"))
                .header("platform", "open_platform")
                .header("Content-Type", "application/json");
            if let Some(q) = query {
                req = req.query(q);
            }
            if let Some(b) = &body {
                req = req.json(b);
            }
            // Require：拿到令牌才发请求
            let permit = match &limiter {
                Some(s) => Some(
                    s.clone()
                        .acquire_owned()
                        .await
                        .map_err(|e| format!("限流器异常: {e}"))?,
                ),
                None => None,
            };
            let sent = req.send().await;
            let result = match sent {
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    resp.text().await.map(|t| (status, t))
                }
                Err(e) => Err(e),
            };
            // Release：令牌在请求结束 1 秒后归还（对齐 Go time.AfterFunc(time.Second)）
            if let Some(p) = permit {
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    drop(p);
                });
            }
            let (http_status, text) = result.map_err(|e| format!("请求失败: {e}"))?;
            let v: Option<Value> = serde_json::from_str(&text).ok();
            let code = v
                .as_ref()
                .and_then(|v| v.get("code"))
                .and_then(|c| c.as_i64())
                .unwrap_or(if http_status == 429 { 429 } else { -1 });
            if code == 0 {
                if let Some(v) = v {
                    return Ok(v);
                }
            }
            if code == 401 && !refreshed {
                // 强制刷新 token 后重试一次
                refreshed = true;
                self.get_token(true).await?;
                continue;
            }
            if code == 429 || http_status == 429 {
                throttled += 1;
                if throttled > MAX_THROTTLE_RETRY {
                    return Err(format!("123 Open 接口 {path} 请求过于频繁(429)，重试次数已用尽"));
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
                continue;
            }
            let msg = match &v {
                Some(v) => v
                    .get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or("unknown")
                    .to_string(),
                None => format!("HTTP {http_status}: {}", truncate_chars(&text, 200)),
            };
            return Err(format!("123 Open 接口错误(code={code}): {msg}"));
        }
    }

    pub async fn validate(&self) -> Result<(), String> {
        self.get_token(false).await?;
        let v = self
            .request(Method::GET, "/api/v1/user/info", None, None)
            .await?;
        if let Some(uid) = v.pointer("/data/uid").and_then(|x| x.as_u64()) {
            self.uid.store(uid, Ordering::Relaxed);
        }
        Ok(())
    }

    /// 对齐 Go 版 getUID()：直链签名用
    async fn get_uid(&self) -> Result<u64, String> {
        let cached = self.uid.load(Ordering::Relaxed);
        if cached != 0 {
            return Ok(cached);
        }
        let v = self
            .request(Method::GET, "/api/v1/user/info", None, None)
            .await?;
        let uid = v
            .pointer("/data/uid")
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
        if uid == 0 {
            return Err("123 Open 获取用户 UID 失败".into());
        }
        self.uid.store(uid, Ordering::Relaxed);
        Ok(uid)
    }

    pub async fn list(&self, parent_fid: &str) -> Result<Vec<Entry>, String> {
        let parent: i64 = parent_fid.parse().unwrap_or(0);
        let mut files = Vec::new();
        let mut last_file_id: i64 = 0;
        loop {
            // 对齐 Go getFiles()：trashed 参数已失效，仍按 Go 传递，再遍历过滤
            let query = vec![
                ("parentFileId".into(), parent.to_string()),
                ("limit".into(), "100".into()),
                ("lastFileId".into(), last_file_id.to_string()),
                ("trashed".into(), "false".into()),
                ("searchMode".into(), String::new()),
                ("searchData".into(), String::new()),
            ];
            let resp = self
                .request(Method::GET, "/api/v2/file/list", Some(&query), None)
                .await?;
            let list = resp
                .pointer("/data/fileList")
                .or_else(|| resp.pointer("/data/FileList"))
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            for f in &list {
                let trashed = f
                    .get("trashed")
                    .or_else(|| f.get("Trashed"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                if trashed != 0 {
                    continue;
                }
                let ftype = f
                    .get("type")
                    .or_else(|| f.get("Type"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                let fid = f
                    .get("fileId")
                    .or_else(|| f.get("FileId"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                // Go: updateAt 为 "2006-01-02 15:04:05"，无时区，按 UTC+8 解析
                let updated_at = f
                    .get("updateAt")
                    .and_then(|v| v.as_str())
                    .and_then(parse_cst_datetime_ms);
                files.push(Entry {
                    fid: fid.to_string(),
                    name: f
                        .get("filename")
                        .or_else(|| f.get("FileName"))
                        .or_else(|| f.get("fileName"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    size: f
                        .get("size")
                        .or_else(|| f.get("Size"))
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0),
                    is_dir: ftype == 1,
                    updated_at,
                    etag: f
                        .get("etag")
                        .or_else(|| f.get("Etag"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string()),
                    s3_key_flag: f
                        .get("s3KeyFlag")
                        .or_else(|| f.get("S3KeyFlag"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string()),
                    file_type: Some(ftype),
                    extra: None,
                });
            }
            last_file_id = resp
                .pointer("/data/lastFileId")
                .or_else(|| resp.pointer("/data/LastFileId"))
                .and_then(|v| v.as_i64())
                .unwrap_or(-1);
            if last_file_id == -1 || list.is_empty() {
                break;
            }
        }
        Ok(files)
    }

    /// 对齐 Go 版 Link()：DirectLink 模式走 /api/v1/direct-link/url（可选私钥签名），否则 download_info
    pub async fn download(&self, e: &Entry) -> Result<DownloadInfo, String> {
        if e.is_dir {
            return Err("目录无法下载".into());
        }
        let file_id: i64 = e.fid.parse().unwrap_or(0);
        if self.opts.direct_link {
            let query = vec![("fileID".into(), file_id.to_string())];
            let resp = self
                .request(Method::GET, "/api/v1/direct-link/url", Some(&query), None)
                .await?;
            let url = resp
                .pointer("/data/url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if url.is_empty() {
                return Err("123 Open 未返回直链地址（请确认已开通直链空间）".into());
            }
            let url = if self.opts.direct_link_private_key.is_empty() {
                url
            } else {
                let uid = self.get_uid().await?;
                sign_url(
                    &url,
                    &self.opts.direct_link_private_key,
                    uid,
                    self.opts.direct_link_valid_duration * 60,
                )?
            };
            return Ok(DownloadInfo {
                url,
                headers: vec![],
                proxy: false,
                local_path: None,
                ..Default::default()
            });
        }
        let query = vec![("fileId".into(), file_id.to_string())];
        let resp = self
            .request(Method::GET, "/api/v1/file/download_info", Some(&query), None)
            .await?;
        let url = resp
            .pointer("/data/downloadUrl")
            .or_else(|| resp.pointer("/data/DownloadUrl"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if url.is_empty() {
            return Err("123 Open 未返回下载直链".into());
        }
        Ok(DownloadInfo {
            url,
            headers: vec![],
            proxy: true,
            local_path: None,
            ..Default::default()
        })
    }

    pub async fn mkdir(&self, parent_fid: &str, name: &str) -> Result<(), String> {
        let parent: i64 = parent_fid.parse().unwrap_or(0);
        // 对齐 Go：parentID 以字符串传递
        let body = json!({
            "parentID": parent.to_string(),
            "name": name,
        });
        self.request(Method::POST, "/upload/v1/file/mkdir", None, Some(body))
            .await?;
        Ok(())
    }

    pub async fn rename(&self, _p: &str, e: &Entry, new_name: &str) -> Result<(), String> {
        let body = json!({
            "fileId": e.fid.parse::<i64>().unwrap_or(0),
            "fileName": new_name,
        });
        self.request(Method::PUT, "/api/v1/file/name", None, Some(body))
            .await?;
        Ok(())
    }

    pub async fn move_entry(&self, _p: &str, e: &Entry, dst: &str) -> Result<(), String> {
        let body = json!({
            "fileIDs": [e.fid.parse::<i64>().unwrap_or(0)],
            "toParentFileID": dst.parse::<i64>().unwrap_or(0),
        });
        self.request(Method::POST, "/api/v1/file/move", None, Some(body))
            .await?;
        Ok(())
    }

    /// 对齐 Go 版 Copy()：用源文件 etag 调 create 尝试秒传，reuse 即复制成功，否则不支持
    pub async fn copy(&self, _p: &str, e: &Entry, dst: &str) -> Result<(), String> {
        if e.is_dir {
            return Err("123 Open 不支持复制目录".into());
        }
        let etag = e.etag.clone().unwrap_or_default();
        if etag.is_empty() {
            return Err("123 Open 不支持复制操作（缺少源文件 etag）".into());
        }
        let parent = parse_fid(dst)?;
        let resp = self.create(parent, &e.name, &etag, e.size, 2, false).await?;
        if resp
            .pointer("/data/reuse")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            return Ok(());
        }
        Err("123 Open 不支持复制操作（秒传未命中）".into())
    }

    pub async fn remove(&self, _p: &str, e: &Entry) -> Result<(), String> {
        let body = json!({
            "fileIDs": [e.fid.parse::<i64>().unwrap_or(0)],
        });
        self.request(Method::POST, "/api/v1/file/trash", None, Some(body))
            .await?;
        Ok(())
    }

    /// 对齐 Go 版 create()：POST /upload/v2/file/create
    async fn create(
        &self,
        parent: i64,
        filename: &str,
        etag: &str,
        size: u64,
        duplicate: i64,
        contain_dir: bool,
    ) -> Result<Value, String> {
        self.request(
            Method::POST,
            "/upload/v2/file/create",
            None,
            Some(json!({
                "parentFileId": parent,
                "filename": filename,
                "etag": etag.to_lowercase(),
                "size": size,
                "duplicate": duplicate,
                "containDir": contain_dir,
            })),
        )
        .await
    }

    /// 对齐 Go 版 Put()：
    /// md5（流式落临时文件边写边算）→ create（reuse 且 fileID≠0 即秒传）→
    /// 按 sliceSize 分片并发上传（UploadThread，单片重试 3 次，退避 1s/2s，带 sliceMD5）→
    /// 轮询 upload_complete 最多 60 次（间隔 1s）。
    pub async fn put(&self, dst_dir_fid: &str, input: super::PutInput) -> Result<(), String> {
        let parent = parse_fid(dst_dir_fid)?;
        let name = input.name.clone();
        let tmp = temp_file_path();
        let _guard = TempFileGuard(tmp.clone());
        let (size, etag) = spool_md5(input.reader, &tmp).await?;

        // 1. 创建文件（duplicate=2：同名覆盖，对齐 Go）
        let create = self.create(parent, &name, &etag, size, 2, false).await?;
        let reuse = create
            .pointer("/data/reuse")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let file_id = create
            .pointer("/data/fileID")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        if reuse && file_id != 0 {
            return Ok(());
        }
        let preupload_id = create
            .pointer("/data/preuploadID")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if preupload_id.is_empty() {
            return Err("123 Open 创建上传任务失败: 未返回 preuploadID".into());
        }
        let server = create
            .pointer("/data/servers/0")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim_end_matches('/')
            .to_string();
        if server.is_empty() {
            return Err("123 Open 创建上传任务失败: 未返回上传服务器".into());
        }
        let slice_size = create
            .pointer("/data/sliceSize")
            .and_then(|v| v.as_u64())
            .filter(|s| *s > 0)
            .unwrap_or(FALLBACK_SLICE_SIZE);

        // 2. 分片上传
        let ctx = SliceCtx {
            server: &server,
            preupload_id: &preupload_id,
            name: &name,
            tmp: &tmp,
            size,
            slice_size,
        };
        self.upload_slices(&ctx).await?;

        // 3. 上传完毕：completed=false 时间隔 1 秒继续轮询（错误码未知，忽略错误继续轮询，对齐 Go）
        for _ in 0..60 {
            if let Ok(v) = self
                .request(
                    Method::POST,
                    "/upload/v2/file/upload_complete",
                    None,
                    Some(json!({ "preuploadID": preupload_id })),
                )
                .await
            {
                let completed = v
                    .pointer("/data/completed")
                    .and_then(|x| x.as_bool())
                    .unwrap_or(false);
                let fid = v
                    .pointer("/data/fileID")
                    .and_then(|x| x.as_i64())
                    .unwrap_or(0);
                if completed && fid != 0 {
                    return Ok(());
                }
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        Err("123 Open 上传完成确认超时(upload complete timeout)".into())
    }

    /// 并发上传所有分片（并发度 = min(分片数, UploadThread)），任一分片最终失败即中止
    async fn upload_slices(&self, ctx: &SliceCtx<'_>) -> Result<(), String> {
        use futures_util::stream::{self, StreamExt};
        let nums = if ctx.size == 0 {
            0
        } else {
            ctx.size.div_ceil(ctx.slice_size)
        };
        if nums == 0 {
            return Ok(());
        }
        let threads = std::cmp::max(
            1,
            std::cmp::min(nums, self.opts.upload_thread as u64) as usize,
        );
        let this = self;
        let mut s = stream::iter(0..nums)
            .map(move |idx| this.upload_slice_with_retry(ctx, idx))
            .buffer_unordered(threads);
        while let Some(r) = s.next().await {
            r?;
        }
        Ok(())
    }

    /// 单分片：重试 3 次，退避 1s/2s（对齐 Go retry.Attempts(3)+BackOffDelay）
    async fn upload_slice_with_retry(&self, ctx: &SliceCtx<'_>, idx: u64) -> Result<(), String> {
        let mut last_err = String::new();
        for attempt in 0..3u64 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_secs(1 << (attempt - 1))).await;
            }
            match self.upload_slice(ctx, idx).await {
                Ok(()) => return Ok(()),
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }

    /// 对齐 Go 版 Upload() 中单片逻辑：multipart(preuploadID, sliceNo, sliceMD5, slice)
    async fn upload_slice(&self, ctx: &SliceCtx<'_>, idx: u64) -> Result<(), String> {
        let part_no = idx + 1; // 分片号从 1 开始
        let offset = idx * ctx.slice_size;
        let len = std::cmp::min(ctx.slice_size, ctx.size - offset);
        let data = read_temp_part(ctx.tmp, offset, len).await?;
        let slice_md5 = hex::encode(Md5::digest(&data));
        let token = self.get_token(false).await?;
        let part = reqwest::multipart::Part::bytes(data)
            .file_name(format!("{}.part{}", ctx.name, part_no))
            .mime_str("application/octet-stream")
            .map_err(|e| format!("构造分片表单失败: {e}"))?;
        let form = reqwest::multipart::Form::new()
            .text("preuploadID", ctx.preupload_id.to_string())
            .text("sliceNo", part_no.to_string())
            .text("sliceMD5", slice_md5)
            .part("slice", part);
        let resp = self
            .http
            .post(format!("{}/upload/v2/file/slice", ctx.server))
            .header("Authorization", format!("Bearer {token}"))
            .header("Platform", "open_platform")
            .multipart(form)
            .send()
            .await
            .map_err(|e| format!("分片 {part_no} 上传失败: {e}"))?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        if status != 200 {
            return Err(format!(
                "分片 {part_no} 上传失败, status={status}, body={}",
                truncate_chars(&text, 200)
            ));
        }
        let v: Value = serde_json::from_str(&text)
            .map_err(|e| format!("分片 {part_no} 响应解析失败: {e}"))?;
        let code = v.get("code").and_then(|c| c.as_i64()).unwrap_or(-1);
        if code != 0 {
            let msg = v
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("unknown");
            return Err(format!("分片 {part_no} 上传失败(code={code}): {msg}"));
        }
        Ok(())
    }
}

// ---------- 工具函数 ----------

fn parse_fid(s: &str) -> Result<i64, String> {
    if s.is_empty() {
        return Ok(0);
    }
    s.parse::<i64>()
        .map_err(|_| format!("123 Open 目录 ID 非法: {s}"))
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 按字符边界截断（避免中文切片 panic）
fn truncate_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Howard Hinnant days_from_civil：(年, 月, 日) -> epoch 天数
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// 解析 "YYYY-MM-DD?HH:MM:SS" 前 19 个字符 -> (y, m, d, h, mi, s)
fn parse_ymdhms(s: &str) -> Option<(i64, i64, i64, i64, i64, i64)> {
    let b = s.as_bytes();
    if b.len() < 19 || !b[..19].is_ascii() {
        return None;
    }
    if b[4] != b'-' || b[7] != b'-' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    if !matches!(b[10], b'T' | b't' | b' ') {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<i64> { s.get(r)?.parse::<i64>().ok() };
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, se) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    Some((y, mo, d, h, mi, se))
}

/// 解析 RFC3339（如 "2025-03-23T15:48:37+08:00" / "...Z" / 带小数秒）为 unix 秒（对齐 Go time.Parse(time.RFC3339)）
fn parse_rfc3339_unix(s: &str) -> Option<i64> {
    let s = s.trim();
    let (y, mo, d, h, mi, se) = parse_ymdhms(s)?;
    let mut rest = s.get(19..)?;
    if let Some(r) = rest.strip_prefix('.') {
        let digits = r.bytes().take_while(|c| c.is_ascii_digit()).count();
        rest = r.get(digits..)?;
    }
    let offset: i64 = if rest.eq_ignore_ascii_case("z") {
        0
    } else {
        let sign = match *rest.as_bytes().first()? {
            b'+' => 1,
            b'-' => -1,
            _ => return None,
        };
        let t = rest.get(1..)?.replace(':', "");
        if t.len() != 4 {
            return None;
        }
        let oh: i64 = t.get(0..2)?.parse().ok()?;
        let om: i64 = t.get(2..4)?.parse().ok()?;
        sign * (oh * 3600 + om * 60)
    };
    Some(days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + se - offset)
}

/// 解析 "2006-01-02 15:04:05"（无时区，按 UTC+8）为毫秒时间戳（对齐 Go File.ModTime）
fn parse_cst_datetime_ms(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.len() != 19 {
        return None;
    }
    let (y, mo, d, h, mi, se) = parse_ymdhms(s)?;
    let secs = days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + se - 8 * 3600;
    Some(secs * 1000)
}

/// 严格的百分号解码（Go url.URL.Path 为解码后路径）
fn percent_decode(s: &str) -> String {
    fn hexval(c: u8) -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    }
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hexval(b[i + 1]), hexval(b[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 对齐 Go 版 SignURL()：auth_key = ts-rand-uid-md5(path-ts-rand-uid-privateKey)，rand 为去掉 '-' 的 UUID
fn sign_url(origin: &str, private_key: &str, uid: u64, valid_secs: i64) -> Result<String, String> {
    let mut u = url::Url::parse(origin).map_err(|e| format!("直链 URL 解析失败: {e}"))?;
    let ts = unix_now() + valid_secs;
    let rand = Uuid::new_v4().simple().to_string();
    let path = percent_decode(u.path());
    let unsigned = format!("{path}-{ts}-{rand}-{uid}-{private_key}");
    let digest = hex::encode(Md5::digest(unsigned.as_bytes()));
    let auth_key = format!("{ts}-{rand}-{uid}-{digest}");
    u.query_pairs_mut().append_pair("auth_key", &auth_key);
    Ok(u.to_string())
}

/// 临时文件守卫：Drop 时删除临时文件（无论成功失败）
struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn temp_file_path() -> PathBuf {
    std::env::temp_dir().join(format!("openlist-rs-123open-{}", Uuid::new_v4()))
}

/// 把上传流落到临时文件并同时计算整文件 md5（对齐 Go stream.CacheFullAndHash(MD5)）
async fn spool_md5(
    mut reader: std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>,
    path: &Path,
) -> Result<(u64, String), String> {
    let mut f = tokio::fs::File::create(path)
        .await
        .map_err(|e| format!("123 Open 创建临时文件失败: {e}"))?;
    let mut h = Md5::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = reader
            .read(&mut buf)
            .await
            .map_err(|e| format!("123 Open 读取上传流失败: {e}"))?;
        if n == 0 {
            break;
        }
        f.write_all(&buf[..n])
            .await
            .map_err(|e| format!("123 Open 写入临时文件失败: {e}"))?;
        h.update(&buf[..n]);
        total += n as u64;
    }
    f.flush()
        .await
        .map_err(|e| format!("123 Open 临时文件落盘失败: {e}"))?;
    Ok((total, hex::encode(h.finalize())))
}

/// 从临时文件读取指定区间（每次重试重读，内存占用 ≤ 并发数 × 分片大小）
async fn read_temp_part(path: &Path, offset: u64, len: u64) -> Result<Vec<u8>, String> {
    let mut f = tokio::fs::File::open(path)
        .await
        .map_err(|e| format!("123 Open 打开临时文件失败: {e}"))?;
    f.seek(std::io::SeekFrom::Start(offset))
        .await
        .map_err(|e| format!("123 Open 临时文件 seek 失败: {e}"))?;
    let mut buf = vec![0u8; len as usize];
    f.read_exact(&mut buf)
        .await
        .map_err(|e| format!("123 Open 读取临时分片失败: {e}"))?;
    Ok(buf)
}

// 简易 urlencoding
mod urlencoding {
    pub fn encode(s: &str) -> String {
        let mut out = String::new();
        for b in s.bytes() {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    out.push(b as char)
                }
                _ => out.push_str(&format!("%{b:02X}")),
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_rfc3339() {
        // 2025-03-23T07:48:37Z == 1742716117
        assert_eq!(parse_rfc3339_unix("2025-03-23T15:48:37+08:00"), Some(1742716117));
        assert_eq!(parse_rfc3339_unix("2025-03-23T07:48:37Z"), Some(1742716117));
        assert_eq!(parse_rfc3339_unix("2025-03-23T07:48:37.123Z"), Some(1742716117));
        assert_eq!(parse_rfc3339_unix("bad"), None);
    }

    #[test]
    fn test_parse_cst() {
        assert_eq!(
            parse_cst_datetime_ms("2025-03-23 15:48:37"),
            Some(1742716117 * 1000)
        );
    }

    #[test]
    fn test_percent_decode() {
        assert_eq!(percent_decode("/a%20b/%E4%B8%AD.mp4"), "/a b/中.mp4");
        assert_eq!(percent_decode("/x%2"), "/x%2");
        assert_eq!(percent_decode("/x%41"), "/xA");
    }
}

// ---------- 离线下载（对齐 Go 版 drivers/123_open util.go createOfflineDownloadTask/queryOfflineDownloadStatus） ----------

impl Pan123Open {
    /// 添加离线任务：POST /api/v1/offline/download
    pub async fn offline_download(&self, url: &str, dst_dir_fid: &str) -> Result<(), String> {
        let body = json!({
            "url": url,
            "dirID": dst_dir_fid,
        });
        let resp = self
            .request(Method::POST, "/api/v1/offline/download", None, Some(body))
            .await?;
        let task_id = resp
            .pointer("/data/taskID")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        if task_id == 0 {
            return Err("离线提交失败: 空任务 id".into());
        }
        Ok(())
    }

    /// 离线任务列表：逐任务查 process（Open API 只有单任务查询接口）
    pub async fn offline_list(&self) -> Result<Vec<super::OfflineTask>, String> {
        // Open 平台无批量列表接口，返回空列表占位（进度由提交方轮询 process 查询）
        let _ = self;
        Ok(Vec::new())
    }

    /// 查询单个离线任务进度：GET /api/v1/offline/download/process?taskID=
    pub async fn offline_process(&self, task_id: i64) -> Result<(f64, i64), String> {
        let resp = self
            .request(
                Method::GET,
                "/api/v1/offline/download/process",
                Some(&[("taskID".to_string(), task_id.to_string())]),
                None,
            )
            .await?;
        let process = resp.pointer("/data/process").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let status = resp.pointer("/data/status").and_then(|v| v.as_i64()).unwrap_or(0);
        Ok((process, status))
    }
}
