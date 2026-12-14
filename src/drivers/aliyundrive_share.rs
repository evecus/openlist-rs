//! 阿里云盘分享驱动（对齐 Go 版 drivers/aliyundrive_share，OpenList 4.2.10，只读）
//!
//! - 授权：refresh_token（账号级，用于刷新 access_token）+ share_id + 可选 share_pwd
//!   - access_token 每 2 小时刷新一次（Go cron 2h；这里在请求前惰性检查）
//!   - share_token 按 expires_in 过期前主动重取，另在 ShareLinkTokenInvalid 时被动重取
//! - 限速：list 3.9/s、link 0.9/s、other 14.9/s（Go limiter.go，每个存储独立）
//! - 列表：POST https://api.alipan.com/adrive/v3/file/list（只带 x-share-token，不带 Authorization）
//! - 下载：POST https://api.alipan.com/v2/file/get_share_link_download_url
//!   （drive_id + expire_sec=600，直链需带 Referer: https://www.alipan.com/）

use super::aliyundrive_open::{ApiLimiter, LimitType};
use super::DownloadInfo;
use crate::config::{Credential, Entry, Store};
use reqwest::{Client, Method};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const AUTH_URL: &str = "https://auth.alipan.com/v2/account/token";
const SHARE_TOKEN_URL: &str = "https://api.alipan.com/v2/share_link/get_share_token";
const LIST_URL: &str = "https://api.alipan.com/adrive/v3/file/list";
const DOWNLOAD_URL: &str = "https://api.alipan.com/v2/file/get_share_link_download_url";
const CANARY: &str = "client=web,app=share,version=v2.3.1";
const REFERER: &str = "https://www.alipan.com/";
/// Go：直链只有十分钟有效期
const LINK_EXPIRE_SEC: u64 = 600;
/// Go：cron.NewCron(time.Hour * 2) 定时刷新 access_token
const ACCESS_REFRESH_INTERVAL: Duration = Duration::from_secs(2 * 3600);
/// share_token 提前多久主动重取
const SHARE_TOKEN_EARLY: u64 = 300;

/// 对齐 Go Addition 中 new() 未覆盖的配置项（通过 with_options 注入）
#[derive(Debug, Clone, Default)]
pub struct AliyundriveShareOptions {
    /// 根目录 file_id；空 = "root"
    pub root_folder_id: String,
    /// name / size / updated_at / created_at；空 = 不传（服务端默认）
    pub order_by: String,
    /// ASC / DESC；空 = 不传
    pub order_direction: String,
}

pub struct AliyundriveShare {
    account_id: String,
    http: Client,
    refresh_token: Mutex<String>,
    access_token: Mutex<String>,
    share_token: Mutex<String>,
    share_id: String,
    share_pwd: String,
    drive_id: Mutex<String>,
    store: Arc<Store>,
    opts: AliyundriveShareOptions,
    limiter: ApiLimiter,
    /// 上次成功刷新 access_token 的时间
    access_refreshed_at: Mutex<Option<Instant>>,
    /// share_token 需要重取的时间点（按 expires_in 提前 5 分钟）
    share_token_expire: Mutex<Option<Instant>>,
    /// 串行化 token 刷新
    refresh_lock: tokio::sync::Mutex<()>,
}

impl AliyundriveShare {
    pub fn new(
        account_id: &str,
        refresh_token: String,
        share_id: String,
        share_pwd: String,
        store: Arc<Store>,
    ) -> Self {
        AliyundriveShare {
            account_id: account_id.to_string(),
            http: Client::new(),
            refresh_token: Mutex::new(refresh_token),
            access_token: Mutex::new(String::new()),
            share_token: Mutex::new(String::new()),
            share_id,
            share_pwd,
            drive_id: Mutex::new(String::new()),
            store,
            opts: AliyundriveShareOptions::default(),
            limiter: ApiLimiter::new(),
            access_refreshed_at: Mutex::new(None),
            share_token_expire: Mutex::new(None),
            refresh_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// 注入 RootID / order_by / order_direction（builder 风格，不改 new() 签名）
    pub fn with_options(mut self, opts: AliyundriveShareOptions) -> Self {
        self.opts = opts;
        self
    }

    fn save_tokens(&self, refresh: &str, access: &str) {
        *self.refresh_token.lock().unwrap() = refresh.to_string();
        *self.access_token.lock().unwrap() = access.to_string();
        let (r, a) = (refresh.to_string(), access.to_string());
        let id = self.account_id.clone();
        self.store.update_credential(&id, |cred| {
            if let Credential::AliyundriveShare {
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

    fn root_id(&self) -> &str {
        if self.opts.root_folder_id.is_empty() {
            "root"
        } else {
            self.opts.root_folder_id.as_str()
        }
    }

    /// 对齐 Go refreshToken()（other 限速）
    async fn refresh_access_token(&self) -> Result<(), String> {
        let body = json!({
            "refresh_token": self.refresh_token.lock().unwrap().clone(),
            "grant_type": "refresh_token",
        });
        self.limiter.wait(LimitType::Other).await;
        let resp = self
            .http
            .post(AUTH_URL)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("刷新 token 失败: {e}"))?;
        let v: Value = resp
            .json()
            .await
            .map_err(|e| format!("刷新响应解析失败: {e}"))?;
        if let Some(code) = v.get("code").and_then(|c| c.as_str()) {
            if !code.is_empty() {
                let msg = v
                    .get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or("unknown");
                return Err(format!("刷新 token 失败({code}): {msg}"));
            }
        }
        let refresh = json_str(&v, "refresh_token");
        let access = json_str(&v, "access_token");
        if refresh.is_empty() || access.is_empty() {
            return Err("刷新 token 返回空".into());
        }
        self.save_tokens(&refresh, &access);
        *self.access_refreshed_at.lock().unwrap() = Some(Instant::now());
        Ok(())
    }

    /// 对齐 Go getShareToken()（other 限速），并记录 expires_in 以便过期前重取
    async fn get_share_token(&self) -> Result<(), String> {
        let mut data = json!({ "share_id": self.share_id });
        if !self.share_pwd.is_empty() {
            data["share_pwd"] = json!(self.share_pwd);
        }
        self.limiter.wait(LimitType::Other).await;
        let resp = self
            .http
            .post(SHARE_TOKEN_URL)
            .json(&data)
            .send()
            .await
            .map_err(|e| format!("获取 share_token 失败: {e}"))?;
        let v: Value = resp
            .json()
            .await
            .map_err(|e| format!("share_token 响应解析失败: {e}"))?;
        if let Some(code) = v.get("code").and_then(|c| c.as_str()) {
            if !code.is_empty() {
                let msg = v
                    .get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or("unknown");
                return Err(format!("获取 share_token 失败({code}): {msg}"));
            }
        }
        let st = json_str(&v, "share_token");
        if st.is_empty() {
            return Err("share_token 为空".into());
        }
        let expires_in = v.get("expires_in").and_then(|x| x.as_u64()).unwrap_or(0);
        let expire_at = if expires_in > 0 {
            let lead = expires_in.saturating_sub(SHARE_TOKEN_EARLY).max(60);
            Some(Instant::now() + Duration::from_secs(lead))
        } else {
            None
        };
        *self.share_token.lock().unwrap() = st;
        *self.share_token_expire.lock().unwrap() = expire_at;
        Ok(())
    }

    fn need_access_refresh(&self) -> bool {
        let at = *self.access_refreshed_at.lock().unwrap();
        matches!(at, Some(t) if t.elapsed() >= ACCESS_REFRESH_INTERVAL)
            || self.access_token.lock().unwrap().is_empty()
    }

    fn need_share_refresh(&self) -> bool {
        if self.share_token.lock().unwrap().is_empty() {
            return true;
        }
        let exp = *self.share_token_expire.lock().unwrap();
        matches!(exp, Some(t) if Instant::now() >= t)
    }

    /// 定时/过期刷新（替代 Go 的 2h cron）：请求前惰性检查 access_token 与 share_token。
    /// 刷新失败只告警（与 Go cron 一致），后续请求若报 token 失效会再被动刷新。
    async fn ensure_tokens(&self) {
        if !self.need_access_refresh() && !self.need_share_refresh() {
            return;
        }
        let _g = self.refresh_lock.lock().await;
        if self.need_access_refresh() {
            if let Err(e) = self.refresh_access_token().await {
                eprintln!("[ali_share] 定时刷新 access_token 失败: {e}");
            }
        }
        if self.need_share_refresh() {
            if let Err(e) = self.get_share_token().await {
                eprintln!("[ali_share] 重取 share_token 失败: {e}");
            }
        }
    }

    /// 对齐 Go request()/getFiles() 的请求：
    /// - with_auth=true（下载等，Go request）：带 Authorization；AccessTokenInvalid 刷新 access_token，
    ///   ShareLinkTokenInvalid 重取 share_token
    /// - with_auth=false（列表，Go getFiles）：不带 Authorization；两种错误都只重取 share_token
    ///
    /// Go 递归重试无上限，这里最多重试一次避免死循环。
    async fn request(
        &self,
        lt: LimitType,
        method: Method,
        url: &str,
        body: Option<Value>,
        with_auth: bool,
        retried: bool,
    ) -> Result<Value, String> {
        self.ensure_tokens().await;
        let share_tok = self.share_token.lock().unwrap().clone();
        let mut req = self
            .http
            .request(method.clone(), url)
            .header("content-type", "application/json")
            .header("X-Canary", CANARY)
            .header("x-share-token", &share_tok);
        if with_auth {
            let access = self.access_token.lock().unwrap().clone();
            req = req.header("Authorization", format!("Bearer\t{access}"));
        }
        if let Some(b) = &body {
            req = req.json(b);
        } else {
            req = req.json(&json!({}));
        }
        self.limiter.wait(lt).await;
        let resp = req.send().await.map_err(|e| format!("请求失败: {e}"))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| format!("响应读取失败: {e}"))?;
        let v: Value = serde_json::from_str(&text).map_err(|e| {
            let snippet: String = text.chars().take(200).collect();
            format!("响应解析失败(HTTP {status}): {e}; 响应: {snippet}")
        })?;
        let code = v.get("code").and_then(|c| c.as_str()).unwrap_or("");
        if !code.is_empty() {
            if !retried && (code == "AccessTokenInvalid" || code == "ShareLinkTokenInvalid") {
                {
                    let _g = self.refresh_lock.lock().await;
                    if with_auth && code == "AccessTokenInvalid" {
                        self.refresh_access_token().await?;
                    } else {
                        self.get_share_token().await?;
                    }
                }
                return Box::pin(self.request(lt, method, url, body, with_auth, true)).await;
            }
            let msg = v
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("unknown");
            return Err(format!("阿里分享接口错误({code}): {msg}"));
        }
        Ok(v)
    }

    /// 对齐 Go Init()：refreshToken + getShareToken
    pub async fn validate(&self) -> Result<(), String> {
        if self.share_id.is_empty() {
            return Err("share_id 不能为空".into());
        }
        if self.refresh_token.lock().unwrap().is_empty() {
            return Err("refresh_token 不能为空".into());
        }
        let _g = self.refresh_lock.lock().await;
        self.refresh_access_token().await?;
        self.get_share_token().await?;
        Ok(())
    }

    /// 对齐 Go getFiles()：参数 image_thumbnail_process / image_url_process / limit=200 /
    /// order_by / order_direction / parent_file_id / share_id / video_thumbnail_process / marker
    pub async fn list(&self, parent_fid: &str) -> Result<Vec<Entry>, String> {
        let parent = match parent_fid {
            "" | "0" => self.root_id().to_string(),
            other => other.to_string(),
        };
        let mut files = Vec::new();
        let mut first_drive_id = String::new();
        let mut marker = String::new();
        loop {
            let mut body = json!({
                "image_thumbnail_process": "image/resize,w_160/format,jpeg",
                "image_url_process": "image/resize,w_1920/format,jpeg",
                "limit": 200,
                "parent_file_id": parent,
                "share_id": self.share_id,
                "video_thumbnail_process": "video/snapshot,t_1000,f_jpg,ar_auto,w_300",
                "marker": marker,
            });
            if !self.opts.order_by.is_empty() {
                body["order_by"] = json!(self.opts.order_by);
            }
            if !self.opts.order_direction.is_empty() {
                body["order_direction"] = json!(self.opts.order_direction);
            }
            let resp = self
                .request(LimitType::List, Method::POST, LIST_URL, Some(body), false, false)
                .await?;
            let items = resp
                .get("items")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            for f in &items {
                if first_drive_id.is_empty() {
                    first_drive_id = json_str(f, "drive_id");
                }
                let updated_at = f
                    .get("updated_at")
                    .and_then(|v| v.as_str())
                    .and_then(super::aliyundrive_open::iso_to_ms);
                files.push(Entry {
                    fid: json_str(f, "file_id"),
                    name: json_str(f, "name"),
                    size: f.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
                    is_dir: f.get("type").and_then(|v| v.as_str()) == Some("folder"),
                    updated_at,
                    etag: None,
                    s3_key_flag: None,
                    file_type: None,
                    extra: None,
                });
            }
            marker = json_str(&resp, "next_marker");
            if marker.is_empty() {
                break;
            }
        }
        // Go：len(files)>0 && DriveId=="" 时取 files[0].DriveId
        if !first_drive_id.is_empty() {
            let mut d = self.drive_id.lock().unwrap();
            if d.is_empty() {
                *d = first_drive_id;
            }
        }
        Ok(files)
    }

    /// 对齐 Go Link()：drive_id + file_id + expire_sec=600 + share_id，返回带 Referer 的直链
    pub async fn download(&self, e: &Entry) -> Result<DownloadInfo, String> {
        if e.is_dir {
            return Err("目录无法下载".into());
        }
        // drive_id 由列表获得；进程重启后直接下载（未列过目录）时先列一次根目录补齐
        let no_drive_id = self.drive_id.lock().unwrap().is_empty();
        if no_drive_id {
            let root = self.root_id().to_string();
            if let Err(err) = self.list(&root).await {
                eprintln!("[ali_share] 获取 drive_id 失败: {err}");
            }
        }
        let drive_id = self.drive_id.lock().unwrap().clone();
        let body = json!({
            "drive_id": drive_id,
            "file_id": e.fid,
            "expire_sec": LINK_EXPIRE_SEC,
            "share_id": self.share_id,
        });
        let resp = self
            .request(LimitType::Link, Method::POST, DOWNLOAD_URL, Some(body), true, false)
            .await?;
        let mut url = json_str(&resp, "download_url");
        if url.is_empty() {
            url = json_str(&resp, "url");
        }
        if url.is_empty() {
            return Err("阿里分享未返回下载直链".into());
        }
        // Go Link.Header：Referer（CDN 校验）；直链 302 时浏览器无法附带，需要时可开 server_proxy
        Ok(DownloadInfo {
            url,
            headers: vec![("Referer".to_string(), REFERER.to_string())],
            proxy: false,
            local_path: None,
            ..Default::default()
        })
    }

    pub async fn mkdir(&self, _p: &str, _n: &str) -> Result<(), String> {
        Err("阿里云盘分享为只读驱动，不支持此操作".into())
    }
    pub async fn rename(&self, _p: &str, _e: &Entry, _n: &str) -> Result<(), String> {
        Err("阿里云盘分享为只读驱动，不支持此操作".into())
    }
    pub async fn move_entry(&self, _p: &str, _e: &Entry, _d: &str) -> Result<(), String> {
        Err("阿里云盘分享为只读驱动，不支持此操作".into())
    }
    pub async fn copy(&self, _p: &str, _e: &Entry, _d: &str) -> Result<(), String> {
        Err("阿里云盘分享为只读驱动，不支持此操作".into())
    }
    pub async fn remove(&self, _p: &str, _e: &Entry) -> Result<(), String> {
        Err("阿里云盘分享为只读驱动，不支持此操作".into())
    }
    pub async fn put(&self, _d: &str, _input: super::PutInput) -> Result<(), String> {
        Err("阿里云盘分享为只读驱动，不支持此操作".into())
    }
}

fn json_str(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string()
}

// ---------- 定时刷新（Driver 统一接口） ----------

impl AliyundriveShare {
    /// 后台定时刷新入口：access_token / share_token 临期自动续期
    pub async fn refresh_share_token_now(&self) -> Result<(), String> {
        self.ensure_tokens().await;
        Ok(())
    }
}
