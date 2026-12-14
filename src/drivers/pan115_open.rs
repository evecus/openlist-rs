//! 115 Open 驱动（对齐 Go 版 drivers/115_open + OpenListTeam/115-sdk-go v0.2.6）
//!
//! Go 版依赖 115-sdk-go；本实现直接走 115 开放平台 HTTP：
//! - 刷新：POST https://passportapi.115.com/open/refreshToken
//! - 用户/容量：GET https://proapi.115.com/open/user/info
//! - 列目录：GET https://proapi.115.com/open/ufile/files
//! - 下载：POST https://proapi.115.com/open/ufile/downurl（form pick_code，带 UA）
//! - 写操作：/open/folder/add、/open/ufile/{update,move,copy,delete}
//! - 上传：sha1 + 前 128KB sha1 -> /open/upload/init（秒传 / sign_check 二次校验）
//!   -> /open/upload/get_token 取 OSS STS 凭证 -> 阿里云 OSS Sequential 分片上传
//!   （V1 签名，CompleteMultipartUpload 带 115 callback）
//! - 离线下载：/open/offline/{add_task_urls,del_task,get_task_list}（备用）
//!
//! 鉴权失败按 115 错误码（40140123~40140126，access_token 无效/过期）刷新并重试一次；
//! 刷新后的 token 对回写 store（115 Open 的 refresh_token 一次性，必须持久化）。
//! 所有驱动操作按 limit_rate（默认 1 r/s，对齐 Go LimitRate）限速。

use super::DownloadInfo;
use crate::config::{Credential, Entry, Store};
use base64::Engine;
use reqwest::{Client, Method};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

const REFRESH_URL: &str = "https://passportapi.115.com/open/refreshToken";
const FILE_LIST: &str = "https://proapi.115.com/open/ufile/files";
const DOWN_URL: &str = "https://proapi.115.com/open/ufile/downurl";
const USER_INFO: &str = "https://proapi.115.com/open/user/info";
const FOLDER_ADD: &str = "https://proapi.115.com/open/folder/add";
const FOLDER_INFO: &str = "https://proapi.115.com/open/folder/get_info";
const FILE_UPDATE: &str = "https://proapi.115.com/open/ufile/update";
const FILE_MOVE: &str = "https://proapi.115.com/open/ufile/move";
const FILE_COPY: &str = "https://proapi.115.com/open/ufile/copy";
const FILE_DELETE: &str = "https://proapi.115.com/open/ufile/delete";
const UPLOAD_INIT: &str = "https://proapi.115.com/open/upload/init";
const UPLOAD_TOKEN: &str = "https://proapi.115.com/open/upload/get_token";
const OFFLINE_ADD: &str = "https://proapi.115.com/open/offline/add_task_urls";
const OFFLINE_DEL: &str = "https://proapi.115.com/open/offline/del_task";
const OFFLINE_LIST: &str = "https://proapi.115.com/open/offline/get_task_list";

/// 对齐 Go base.UserAgent（Link 时客户端未带 UA 的兜底值）
pub const DEFAULT_UA: &str = "Mozilla/5.0 (Macintosh; Apple macOS 26_1_0) AppleWebKit/537.36 (KHTML, like Gecko) Safari/537.36 Chrome/142.0.0.0 OpenList/425.6.30";

/// access_token 失效类错误码（格式错误 / 签名校验失败 / 无效或过期 / 校验失败），
/// 命中时刷新 token 后重试一次（对齐 115-sdk-go AuthRequest 的错误码判断）
const AUTH_ERR_CODES: [i64; 4] = [40140123, 40140124, 40140125, 40140126];

const KB: u64 = 1024;
const MB: u64 = 1024 * KB;
const GB: u64 = 1024 * MB;
const TB: u64 = 1024 * GB;
/// 对齐 Go PreHashSize = 128KB
const PRE_HASH_SIZE: u64 = 128 * KB;
/// 分片不超过该大小时读入内存后发送，超过则从临时文件流式发送（显式 Content-Length）
const IN_MEMORY_PART_LIMIT: u64 = 128 * MB;

/// 可选配置（对齐 Go Addition 中除 token 外的字段）
#[derive(Debug, Clone)]
pub struct Pan115OpenOptions {
    /// file_name / file_size / user_utime / file_type；空 = user_utime
    pub order_by: String,
    /// asc / desc；空 = desc
    pub order_direction: String,
    /// 所有 API 请求限速（次/秒），<=0 表示不限速；Go 默认 1
    pub limit_rate: f64,
    /// 列表每页大小，<=0 取 200，上限 1150（对齐 Go Init）
    pub page_size: i64,
    /// 获取直链 / 下载使用的 UA；空 = DEFAULT_UA
    pub user_agent: String,
}

impl Default for Pan115OpenOptions {
    fn default() -> Self {
        Pan115OpenOptions {
            order_by: "user_utime".into(),
            order_direction: "desc".into(),
            limit_rate: 1.0,
            page_size: 200,
            user_agent: String::new(),
        }
    }
}

/// 令牌桶（burst=1）限速器，对齐 Go rate.NewLimiter(rate.Limit(LimitRate), 1)
struct RateLimiter {
    interval: Duration,
    next: tokio::sync::Mutex<tokio::time::Instant>,
}

impl RateLimiter {
    fn new(rate: f64) -> Option<Self> {
        if !rate.is_finite() || rate <= 0.0 {
            return None;
        }
        let secs = (1.0 / rate).min(3600.0);
        Some(RateLimiter {
            interval: Duration::from_secs_f64(secs),
            next: tokio::sync::Mutex::new(tokio::time::Instant::now()),
        })
    }

    async fn wait(&self) {
        let mut next = self.next.lock().await;
        let now = tokio::time::Instant::now();
        let base = if *next > now {
            tokio::time::sleep_until(*next).await;
            *next
        } else {
            now
        };
        *next = base + self.interval;
    }
}

pub struct Pan115Open {
    account_id: String,
    http: Client,
    access_token: Mutex<String>,
    refresh_token: Mutex<String>,
    /// 串行化刷新：refresh_token 一次性，并发刷新会让后到者失败
    refresh_lock: tokio::sync::Mutex<()>,
    page_size: i64,
    order_by: String,
    asc: bool,
    ua: String,
    limiter: Option<RateLimiter>,
    store: Arc<Store>,
}

impl Pan115Open {
    pub fn new(
        account_id: &str,
        access_token: String,
        refresh_token: String,
        store: Arc<Store>,
    ) -> Self {
        let opts = Pan115OpenOptions::default();
        Pan115Open {
            account_id: account_id.to_string(),
            http: Client::new(),
            access_token: Mutex::new(access_token),
            refresh_token: Mutex::new(refresh_token),
            refresh_lock: tokio::sync::Mutex::new(()),
            page_size: opts.page_size,
            order_by: opts.order_by.clone(),
            asc: false,
            ua: DEFAULT_UA.to_string(),
            limiter: RateLimiter::new(opts.limit_rate),
            store,
        }
    }

    /// 应用可选配置（builder 风格，不改变 new() 签名）
    pub fn with_options(mut self, opts: Pan115OpenOptions) -> Self {
        self.order_by = if opts.order_by.trim().is_empty() {
            "user_utime".into()
        } else {
            opts.order_by.trim().to_string()
        };
        self.asc = opts.order_direction.trim().eq_ignore_ascii_case("asc");
        self.page_size = if opts.page_size <= 0 {
            200
        } else {
            opts.page_size.min(1150)
        };
        self.ua = if opts.user_agent.trim().is_empty() {
            DEFAULT_UA.to_string()
        } else {
            opts.user_agent.trim().to_string()
        };
        self.limiter = RateLimiter::new(opts.limit_rate);
        self
    }

    /// 单独设置 UA（builder 风格）
    #[allow(dead_code)]
    pub fn with_user_agent(mut self, ua: String) -> Self {
        if !ua.trim().is_empty() {
            self.ua = ua.trim().to_string();
        }
        self
    }

    /// 单独设置限速（builder 风格），<=0 表示不限速
    #[allow(dead_code)]
    pub fn with_limit_rate(mut self, rate: f64) -> Self {
        self.limiter = RateLimiter::new(rate);
        self
    }

    /// 对齐 Go WaitLimit
    async fn wait_limit(&self) {
        if let Some(l) = &self.limiter {
            l.wait().await;
        }
    }

    /// 对齐 Go onTokenRefreshed：空值保留旧 token，并持久化到 store
    fn save_tokens(&self, access: &str, refresh: &str) {
        if !access.is_empty() {
            *self.access_token.lock().unwrap() = access.to_string();
        }
        if !refresh.is_empty() {
            *self.refresh_token.lock().unwrap() = refresh.to_string();
        }
        let a = self.access_token.lock().unwrap().clone();
        let r = self.refresh_token.lock().unwrap().clone();
        let id = self.account_id.clone();
        self.store.update_credential(&id, |cred| {
            if let Credential::Pan115Open {
                access_token,
                refresh_token,
                ..
            } = cred
            {
                *access_token = a.clone();
                *refresh_token = r.clone();
            }
        });
    }

    async fn refresh(&self) -> Result<(), String> {
        let rt = self.refresh_token.lock().unwrap().clone();
        if rt.is_empty() {
            return Err("refresh_token 为空".into());
        }
        let resp = self
            .http
            .post(REFRESH_URL)
            .form(&[("refresh_token", rt.as_str())])
            .send()
            .await
            .map_err(|e| format!("刷新 115 Open token 失败: {e}"))?;
        let text = resp
            .text()
            .await
            .map_err(|e| format!("刷新响应读取失败: {e}"))?;
        let v: Value = serde_json::from_str(&text).map_err(|e| {
            format!("刷新响应解析失败: {e}: {}", truncate_chars(&text, 200))
        })?;
        if let Some((code, msg)) = api_error(&v) {
            return Err(format!("刷新 115 Open token 失败(code={code}): {msg}"));
        }
        // 兼容 {data:{access_token,refresh_token}} 与顶层字段
        let data = match v.get("data") {
            Some(d) if d.is_object() => d.clone(),
            _ => v.clone(),
        };
        let access = data
            .get("access_token")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let refresh = data
            .get("refresh_token")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        if access.is_empty() {
            let msg = err_msg(&v);
            return Err(format!(
                "刷新 115 Open token 失败: {}",
                if msg.is_empty() { "unknown" } else { msg.as_str() }
            ));
        }
        // refresh 为空时 save_tokens 保留旧值（对齐 onTokenRefreshed）
        self.save_tokens(&access, &refresh);
        Ok(())
    }

    /// 鉴权失败后刷新：串行化，且若其它请求已刷新过（当前 token 与失败时使用的不同）则跳过
    async fn refresh_after_auth_error(&self, used_token: &str) -> Result<(), String> {
        let _g = self.refresh_lock.lock().await;
        let cur = self.access_token.lock().unwrap().clone();
        if !cur.is_empty() && cur != used_token {
            return Ok(());
        }
        self.refresh().await
    }

    async fn request(
        &self,
        method: Method,
        url: &str,
        query: Option<&[(String, String)]>,
        form: Option<&[(&str, String)]>,
        headers: &[(&str, String)],
    ) -> Result<Value, String> {
        let mut retried = false;
        loop {
            let token = self.access_token.lock().unwrap().clone();
            let mut req = self
                .http
                .request(method.clone(), url)
                .header("Authorization", format!("Bearer {token}"));
            for (k, v) in headers {
                req = req.header(*k, v.as_str());
            }
            if let Some(q) = query {
                req = req.query(q);
            }
            if let Some(f) = form {
                req = req.form(f);
            }
            let resp = req.send().await.map_err(|e| format!("请求失败: {e}"))?;
            let status = resp.status();
            let text = resp
                .text()
                .await
                .map_err(|e| format!("响应读取失败: {e}"))?;
            let v: Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(e) => {
                    if status.as_u16() == 401 && !retried {
                        self.refresh_after_auth_error(&token).await?;
                        retried = true;
                        continue;
                    }
                    return Err(format!(
                        "响应解析失败(HTTP {status}): {e}: {}",
                        truncate_chars(&text, 200)
                    ));
                }
            };
            let err = api_error(&v);
            let is_auth = status.as_u16() == 401
                || err
                    .as_ref()
                    .map(|(c, _)| AUTH_ERR_CODES.contains(c))
                    .unwrap_or(false);
            if is_auth && !retried {
                self.refresh_after_auth_error(&token).await?;
                retried = true;
                continue;
            }
            if let Some((code, msg)) = err {
                return Err(format!(
                    "115 Open 接口错误(code={code}): {}",
                    if msg.is_empty() { "unknown" } else { msg.as_str() }
                ));
            }
            if !status.is_success() {
                return Err(format!("115 Open HTTP {status}"));
            }
            return Ok(v);
        }
    }

    /// 对齐 Go Init：access_token 为空先刷新，再调 UserInfo 校验
    pub async fn validate(&self) -> Result<(), String> {
        if self.access_token.lock().unwrap().is_empty()
            && self.refresh_token.lock().unwrap().is_empty()
        {
            return Err("access_token 与 refresh_token 不能同时为空".into());
        }
        if self.access_token.lock().unwrap().is_empty() {
            let _g = self.refresh_lock.lock().await;
            if self.access_token.lock().unwrap().is_empty() {
                self.refresh().await?;
            }
        }
        self.request(Method::GET, USER_INFO, None, None, &[])
            .await?;
        Ok(())
    }

    /// 对齐 Go GetDetails：返回 (总空间, 已用空间) 字节数
    pub async fn space_info(&self) -> Result<(u64, u64), String> {
        let resp = self
            .request(Method::GET, USER_INFO, None, None, &[])
            .await?;
        let info = resp
            .pointer("/data/rt_space_info")
            .ok_or_else(|| "115 Open 用户信息缺少 rt_space_info".to_string())?;
        let total = val_u64(info.pointer("/all_total/size"))
            .ok_or_else(|| "115 Open 总空间解析失败".to_string())?;
        let used = val_u64(info.pointer("/all_use/size"))
            .ok_or_else(|| "115 Open 已用空间解析失败".to_string())?;
        Ok((total, used))
    }

    pub async fn list(&self, parent_fid: &str) -> Result<Vec<Entry>, String> {
        let cid = norm_cid(parent_fid);
        let mut files = Vec::new();
        let mut offset: i64 = 0;
        let limit = self.page_size.clamp(1, 1150);
        loop {
            self.wait_limit().await;
            let q = vec![
                ("cid".into(), cid.clone()),
                ("limit".into(), limit.to_string()),
                ("offset".into(), offset.to_string()),
                ("show_dir".into(), "1".into()),
                ("o".into(), self.order_by.clone()),
                ("asc".into(), if self.asc { "1" } else { "0" }.to_string()),
            ];
            let resp = self
                .request(Method::GET, FILE_LIST, Some(&q), None, &[])
                .await?;
            let list = resp
                .get("data")
                .and_then(|v| v.as_array())
                .cloned()
                .or_else(|| {
                    resp.pointer("/data/list")
                        .and_then(|v| v.as_array())
                        .cloned()
                })
                .unwrap_or_default();
            let count = val_i64(resp.get("count").or_else(|| resp.pointer("/data/count")))
                .unwrap_or(list.len() as i64);
            for f in &list {
                files.push(file_to_entry(f));
            }
            offset += list.len() as i64;
            if list.is_empty() || offset >= count {
                break;
            }
        }
        Ok(files)
    }

    /// 对齐 Go Link：POST downurl（pick_code + UA），按 data[file_id].url.url 取直链
    pub async fn download(&self, e: &Entry) -> Result<DownloadInfo, String> {
        if e.is_dir {
            return Err("目录无法下载".into());
        }
        let pick = e
            .extra
            .as_ref()
            .and_then(|v| v.get("pick_code"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if pick.is_empty() {
            return Err("115 Open 下载失败：缺少 pick_code".into());
        }
        self.wait_limit().await;
        let form = [("pick_code", pick)];
        let resp = self
            .request(
                Method::POST,
                DOWN_URL,
                None,
                Some(&form),
                &[("User-Agent", self.ua.clone())],
            )
            .await?;
        let pick_url = |v: &Value| -> Option<String> {
            v.pointer("/url/url")
                .and_then(|x| x.as_str())
                .or_else(|| v.get("url").and_then(|x| x.as_str()))
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
        };
        let url = resp
            .get("data")
            .and_then(|d| {
                // 优先 data[file_id]（对齐 Go resp[obj.GetID()]）
                if let Some(u) = d.get(e.fid.as_str()).and_then(pick_url) {
                    return Some(u);
                }
                if let Some(u) = pick_url(d) {
                    return Some(u);
                }
                d.as_object()
                    .and_then(|obj| obj.values().find_map(pick_url))
            })
            .unwrap_or_default();
        if url.is_empty() {
            return Err("115 Open 未返回下载直链".into());
        }
        Ok(DownloadInfo {
            url,
            headers: vec![("User-Agent".into(), self.ua.clone())],
            proxy: true,
            local_path: None,
            ..Default::default()
        })
    }

    /// 对齐 Go Get：按挂载内路径获取对象（GetFolderInfoByPath，失败/无时间时回落到父目录列表查找）
    /// 返回 Ok(None) 表示不存在（对齐 errs.ObjectNotFound）
    #[allow(dead_code)]
    async fn get_by_path(&self, path: &str) -> Result<Option<Entry>, String> {
        self.wait_limit().await;
        let path = join_path("/", path);
        let form = [("path", path.clone())];
        let resp = self
            .request(Method::POST, FOLDER_INFO, None, Some(&form), &[])
            .await;
        let resp = match resp {
            Ok(v) => v,
            // API 级错误（state=false）视为不存在（对齐 Go errors.As(err, &apiErr)）
            Err(e) if e.starts_with("115 Open 接口错误") => return Ok(None),
            Err(e) => return Err(e),
        };
        let data = match resp.get("data") {
            Some(Value::Array(a)) if a.is_empty() => {
                // SDK ErrObjectNotFound：空数组 -> 从父目录列表查找
                return self.get_from_parent(&path, "").await;
            }
            Some(Value::Array(a)) => a[0].clone(),
            Some(d) if d.is_object() => d.clone(),
            _ => return Ok(None),
        };
        let fid = coerce_str(data.get("file_id"));
        if fid.is_empty() {
            return Ok(None);
        }
        let is_dir = coerce_str(data.get("file_category")) == "0";
        let utime = val_i64(data.get("utime")).unwrap_or(0);
        let pick = coerce_str(data.get("pick_code"));
        let sha1 = coerce_str(data.get("sha1"));
        if !is_dir && utime <= 0 {
            return self.get_from_parent(&path, &fid).await;
        }
        let mut extra = serde_json::Map::new();
        if !pick.is_empty() {
            extra.insert("pick_code".into(), json!(pick));
        }
        if !sha1.is_empty() {
            extra.insert("sha1".into(), json!(sha1));
        }
        Ok(Some(Entry {
            fid,
            name: coerce_str(data.get("file_name")),
            size: val_u64(data.get("size_byte")).unwrap_or(0),
            is_dir,
            updated_at: if utime > 0 { Some(to_millis(utime)) } else { None },
            etag: None,
            s3_key_flag: None,
            file_type: None,
            extra: if extra.is_empty() {
                None
            } else {
                Some(Value::Object(extra))
            },
        }))
    }

    /// 对齐 Go getFromParent：列父目录，按 id（非空）或文件名匹配
    #[allow(dead_code)]
    async fn get_from_parent(&self, path: &str, id: &str) -> Result<Option<Entry>, String> {
        let path = join_path("/", path);
        let (parent, name) = split_path(&path);
        let mut parent_id = "0".to_string();
        if parent != "/" {
            self.wait_limit().await;
            let form = [("path", parent.clone())];
            let resp = self
                .request(Method::POST, FOLDER_INFO, None, Some(&form), &[])
                .await?;
            let pid = match resp.get("data") {
                Some(Value::Array(a)) if a.is_empty() => None,
                Some(Value::Array(a)) => Some(coerce_str(a[0].get("file_id"))),
                Some(d) if d.is_object() => Some(coerce_str(d.get("file_id"))),
                _ => None,
            };
            match pid {
                Some(p) if !p.is_empty() => parent_id = p,
                _ => {
                    let parent_obj = Box::pin(self.get_from_parent(&parent, "")).await?;
                    match parent_obj {
                        Some(o) => parent_id = o.fid,
                        None => return Ok(None),
                    }
                }
            }
        }
        let files = self.list(&parent_id).await?;
        Ok(files
            .into_iter()
            .find(|f| (!id.is_empty() && f.fid == id) || (id.is_empty() && f.name == name)))
    }

    /// 对齐 Go MakeDir（SDK Mkdir：pid + file_name）
    pub async fn mkdir(&self, parent_fid: &str, name: &str) -> Result<(), String> {
        self.wait_limit().await;
        let form = [
            ("pid", norm_cid(parent_fid)),
            ("file_name", name.to_string()),
        ];
        self.request(Method::POST, FOLDER_ADD, None, Some(&form), &[])
            .await?;
        Ok(())
    }

    pub async fn rename(&self, _p: &str, e: &Entry, new_name: &str) -> Result<(), String> {
        self.wait_limit().await;
        let form = [
            ("file_id", e.fid.clone()),
            ("file_name", new_name.to_string()),
        ];
        self.request(Method::POST, FILE_UPDATE, None, Some(&form), &[])
            .await?;
        Ok(())
    }

    pub async fn move_entry(&self, _p: &str, e: &Entry, dst: &str) -> Result<(), String> {
        self.wait_limit().await;
        let form = [("file_ids", e.fid.clone()), ("to_cid", norm_cid(dst))];
        self.request(Method::POST, FILE_MOVE, None, Some(&form), &[])
            .await?;
        Ok(())
    }

    /// 对齐 Go Copy：pid + file_id + nodupli=1
    pub async fn copy(&self, _p: &str, e: &Entry, dst: &str) -> Result<(), String> {
        self.wait_limit().await;
        let form = [
            ("file_id", e.fid.clone()),
            ("pid", norm_cid(dst)),
            ("nodupli", "1".to_string()),
        ];
        self.request(Method::POST, FILE_COPY, None, Some(&form), &[])
            .await?;
        Ok(())
    }

    /// 对齐 Go Remove：file_ids + parent_id（Go 用 obj.Pid；此处优先调用方传入的父目录，空时用 list 记录的 pid）
    pub async fn remove(&self, parent_fid: &str, e: &Entry) -> Result<(), String> {
        self.wait_limit().await;
        let parent = if parent_fid.is_empty() {
            e.extra
                .as_ref()
                .and_then(|v| v.get("pid"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("0")
                .to_string()
        } else {
            parent_fid.to_string()
        };
        let form = [("file_ids", e.fid.clone()), ("parent_id", parent)];
        self.request(Method::POST, FILE_DELETE, None, Some(&form), &[])
            .await?;
        Ok(())
    }

    // ---------- 上传（对齐 Go Put + upload.go multpartUpload） ----------

    /// 对齐 Go Put：落临时文件计算 sha1/前 128KB sha1 -> UploadInit（秒传/二次校验）
    /// -> UploadGetToken -> OSS 分片上传（Complete 时带 callback）
    pub async fn put(&self, dst_dir_fid: &str, input: super::PutInput) -> Result<(), String> {
        self.wait_limit().await;
        let cid = norm_cid(dst_dir_fid);
        let name = input.name.clone();
        let expected = input.size;
        let tmp = temp_file_path();
        let _guard = TempFileGuard(tmp.clone());
        let (size, sha1_full, sha1_pre) = spool_and_sha1(input.reader, &tmp).await?;
        if expected > 0 && size != expected {
            return Err(format!(
                "115 Open 上传失败：读取到 {size} 字节，与声明大小 {expected} 不一致"
            ));
        }
        let sha1_full = sha1_full.to_uppercase();
        let sha1_pre = sha1_pre.to_uppercase();

        // 1. Init
        let mut init = self
            .upload_init(&name, size, &cid, &sha1_full, &sha1_pre, None)
            .await?;
        let mut status = val_i64(init.get("status")).unwrap_or(0);
        if status == 2 {
            return Ok(());
        }
        // 2. two way verify（status 6/7/8：sign_check = "start-end"，闭区间 sha1）
        if [6, 7, 8].contains(&status) {
            let sign_check = coerce_str(init.get("sign_check"));
            let sign_key = coerce_str(init.get("sign_key"));
            let (s, e) = sign_check
                .split_once('-')
                .ok_or_else(|| format!("115 Open sign_check 格式非法: {sign_check}"))?;
            let start: u64 = s
                .trim()
                .parse()
                .map_err(|_| format!("115 Open sign_check 起始位置非法: {sign_check}"))?;
            let end: u64 = e
                .trim()
                .parse()
                .map_err(|_| format!("115 Open sign_check 结束位置非法: {sign_check}"))?;
            if end < start {
                return Err(format!("115 Open sign_check 区间非法: {sign_check}"));
            }
            let sign_val = sha1_range_upper(&tmp, start, end).await?;
            init = self
                .upload_init(
                    &name,
                    size,
                    &cid,
                    &sha1_full,
                    &sha1_pre,
                    Some((sign_key, sign_val)),
                )
                .await?;
            status = val_i64(init.get("status")).unwrap_or(0);
            if status == 2 {
                return Ok(());
            }
        }
        let params = OssParams::from_init(&init)?;
        // 3. get upload token
        let token = self.upload_get_token().await?;
        // 4. upload
        self.multipart_upload(&tmp, size, token, &params).await
    }

    /// 对齐 SDK UploadInit：POST /open/upload/init，返回 data 对象
    async fn upload_init(
        &self,
        name: &str,
        size: u64,
        cid: &str,
        sha1: &str,
        pre_sha1: &str,
        sign: Option<(String, String)>,
    ) -> Result<Value, String> {
        let mut form: Vec<(&str, String)> = vec![
            ("file_name", name.to_string()),
            ("file_size", size.to_string()),
            ("target", format!("U_1_{cid}")),
            ("fileid", sha1.to_string()),
            ("preid", pre_sha1.to_string()),
        ];
        if let Some((k, v)) = sign {
            form.push(("sign_key", k));
            form.push(("sign_val", v));
        }
        let resp = self
            .request(Method::POST, UPLOAD_INIT, None, Some(&form), &[])
            .await?;
        Ok(first_object(resp.get("data")).unwrap_or_else(|| json!({})))
    }

    /// 对齐 SDK UploadGetToken：GET /open/upload/get_token
    async fn upload_get_token(&self) -> Result<OssToken, String> {
        let resp = self
            .request(Method::GET, UPLOAD_TOKEN, None, None, &[])
            .await?;
        let d = first_object(resp.get("data"))
            .ok_or_else(|| "115 Open 上传凭证响应缺少 data".to_string())?;
        let get = |keys: &[&str]| -> String {
            keys.iter()
                .map(|k| coerce_str(d.get(*k)))
                .find(|s| !s.is_empty())
                .unwrap_or_default()
        };
        let tok = OssToken {
            endpoint: get(&["endpoint", "Endpoint"]),
            access_key_id: get(&["AccessKeyId", "access_key_id", "accessKeyId"]),
            access_key_secret: get(&["AccessKeySecret", "access_key_secret", "accessKeySecret"]),
            security_token: get(&["SecurityToken", "security_token", "securityToken"]),
        };
        if tok.endpoint.is_empty() || tok.access_key_id.is_empty() || tok.access_key_secret.is_empty()
        {
            return Err("115 Open 上传凭证不完整".into());
        }
        Ok(tok)
    }

    /// 对齐 retryExpiredToken 中的 refresh：限速后重新取 STS 凭证
    async fn refresh_oss_token(&self) -> Result<OssToken, String> {
        self.wait_limit().await;
        self.upload_get_token().await
    }

    /// 对齐 Go multpartUpload：InitiateMultipartUpload(Sequential) -> 顺序 UploadPart
    /// （每片 3 次重试，退避 1s/2s；SecurityTokenExpired 时刷新凭证重试该操作）
    /// -> CompleteMultipartUpload(callback, callback_var)
    async fn multipart_upload(
        &self,
        tmp: &Path,
        size: u64,
        mut token: OssToken,
        params: &OssParams,
    ) -> Result<(), String> {
        let b64 = base64::engine::general_purpose::STANDARD;
        let cb_headers = [
            ("x-oss-callback", b64.encode(params.callback.as_bytes())),
            ("x-oss-callback-var", b64.encode(params.callback_var.as_bytes())),
        ];

        if size == 0 {
            // 空文件无法分片：按 Go singleUpload（PutObject + callback）直传
            let r = self
                .oss_with_token_retry(&mut token, |t| {
                    self.oss_send(
                        t,
                        params,
                        Method::PUT,
                        "",
                        &cb_headers,
                        Some("application/octet-stream"),
                        OssBody::Bytes(Vec::new()),
                    )
                })
                .await?;
            return check_oss_callback(r.0, &r.2);
        }

        // InitiateMultipartUpload：oss.Sequential() -> ?sequential&uploads
        let (status, _, body) = self
            .oss_with_token_retry(&mut token, |t| {
                self.oss_send(
                    t,
                    params,
                    Method::POST,
                    "sequential&uploads",
                    &[],
                    Some("application/octet-stream"),
                    OssBody::Bytes(Vec::new()),
                )
            })
            .await?;
        if !(200..300).contains(&status) {
            return Err(format!(
                "115 Open OSS 初始化分片上传失败: HTTP {status} {}",
                truncate_chars(&body, 300)
            ));
        }
        let upload_id = extract_xml_tag(&body, "UploadId")
            .ok_or_else(|| format!("115 Open OSS 未返回 UploadId: {}", truncate_chars(&body, 300)))?;

        let chunk = cal_part_size(size);
        let part_num = size.div_ceil(chunk);
        let mut parts: Vec<(u64, String)> = Vec::with_capacity(part_num as usize);
        for i in 1..=part_num {
            let offset = (i - 1) * chunk;
            let part_size = if i == part_num { size - offset } else { chunk };
            let query = format!("partNumber={i}&uploadId={upload_id}");
            let mut last_err = String::new();
            let mut etag: Option<String> = None;
            for attempt in 0..3u32 {
                if attempt > 0 {
                    // retry.BackOffDelay + Delay(1s)：1s、2s
                    tokio::time::sleep(Duration::from_secs(1u64 << (attempt - 1))).await;
                }
                let res = self
                    .oss_with_token_retry(&mut token, |t| {
                        self.oss_send(
                            t,
                            params,
                            Method::PUT,
                            &query,
                            &[],
                            None,
                            OssBody::File {
                                path: tmp,
                                offset,
                                len: part_size,
                            },
                        )
                    })
                    .await;
                match res {
                    Ok((st, tag, _)) if (200..300).contains(&st) => match tag {
                        Some(t) => {
                            etag = Some(t);
                            break;
                        }
                        None => last_err = "响应缺少 ETag".into(),
                    },
                    Ok((st, _, body2)) => {
                        last_err = format!("HTTP {st} {}", truncate_chars(&body2, 300))
                    }
                    Err(e) => last_err = e,
                }
            }
            let etag = etag.ok_or_else(|| {
                format!("115 Open OSS 分片 {i}/{part_num} 上传失败: {last_err}")
            })?;
            parts.push((i, etag));
        }

        let mut xml = String::from("<CompleteMultipartUpload>");
        for (num, etag) in &parts {
            xml.push_str(&format!(
                "<Part><PartNumber>{num}</PartNumber><ETag>{}</ETag></Part>",
                xml_escape(etag)
            ));
        }
        xml.push_str("</CompleteMultipartUpload>");
        let query = format!("uploadId={upload_id}");
        let (status, _, body) = self
            .oss_with_token_retry(&mut token, |t| {
                self.oss_send(
                    t,
                    params,
                    Method::POST,
                    &query,
                    &cb_headers,
                    Some("application/xml"),
                    OssBody::Bytes(xml.clone().into_bytes()),
                )
            })
            .await?;
        check_oss_callback(status, &body)
    }

    /// 对齐 retryExpiredToken：仅当 OSS 返回 SecurityTokenExpired 时刷新凭证并重试一次该操作
    async fn oss_with_token_retry<F, Fut>(
        &self,
        token: &mut OssToken,
        op: F,
    ) -> Result<(u16, Option<String>, String), String>
    where
        F: Fn(OssToken) -> Fut,
        Fut: std::future::Future<Output = Result<(u16, Option<String>, String), String>>,
    {
        let r = op(token.clone()).await?;
        if r.0 == 403 && r.2.contains("SecurityTokenExpired") {
            *token = self.refresh_oss_token().await?;
            return op(token.clone()).await;
        }
        Ok(r)
    }

    /// OSS V1 签名请求（对齐 aliyun-oss-go-sdk）：
    /// VERB\nContent-MD5\nContent-Type\nDate\nCanonicalizedOSSHeaders + /bucket/object[?subresource]
    /// 返回 (HTTP 状态, ETag, 响应体文本)
    #[allow(clippy::too_many_arguments)]
    async fn oss_send(
        &self,
        token: OssToken,
        params: &OssParams,
        method: Method,
        sub_query: &str,
        extra_oss_headers: &[(&str, String)],
        content_type: Option<&str>,
        body: OssBody<'_>,
    ) -> Result<(u16, Option<String>, String), String> {
        let date = gmt_http_date();
        let mut oss_headers: Vec<(String, String)> = Vec::new();
        if !token.security_token.is_empty() {
            oss_headers.push(("x-oss-security-token".into(), token.security_token.clone()));
        }
        for (k, v) in extra_oss_headers {
            oss_headers.push((k.to_ascii_lowercase(), v.clone()));
        }
        oss_headers.sort();
        let mut canonical = String::new();
        for (k, v) in &oss_headers {
            canonical.push_str(&format!("{k}:{v}\n"));
        }
        let resource = if sub_query.is_empty() {
            format!("/{}/{}", params.bucket, params.object)
        } else {
            format!("/{}/{}?{}", params.bucket, params.object, sub_query)
        };
        let ct = content_type.unwrap_or("");
        let string_to_sign = format!(
            "{}\n\n{}\n{}\n{}{}",
            method.as_str(),
            ct,
            date,
            canonical,
            resource
        );
        let sig = base64::engine::general_purpose::STANDARD.encode(hmac_sha1(
            token.access_key_secret.as_bytes(),
            string_to_sign.as_bytes(),
        ));

        let (scheme, host) = split_endpoint(&token.endpoint);
        let mut url = format!(
            "{scheme}://{}.{host}/{}",
            params.bucket,
            escape_url_path(&params.object)
        );
        if !sub_query.is_empty() {
            url.push('?');
            url.push_str(sub_query);
        }
        let mut req = self
            .http
            .request(method, &url)
            .header("Date", date)
            .header(
                "Authorization",
                format!("OSS {}:{}", token.access_key_id, sig),
            );
        for (k, v) in &oss_headers {
            req = req.header(k.as_str(), v.as_str());
        }
        if !ct.is_empty() {
            req = req.header("Content-Type", ct);
        }
        req = match body {
            OssBody::Bytes(b) => req.body(b),
            OssBody::File { path, offset, len } => {
                let mut f = tokio::fs::File::open(path)
                    .await
                    .map_err(|e| format!("115 Open 打开临时文件失败: {e}"))?;
                f.seek(std::io::SeekFrom::Start(offset))
                    .await
                    .map_err(|e| format!("115 Open 临时文件 seek 失败: {e}"))?;
                if len <= IN_MEMORY_PART_LIMIT {
                    let mut data = vec![0u8; len as usize];
                    f.read_exact(&mut data)
                        .await
                        .map_err(|e| format!("115 Open 读取分片失败: {e}"))?;
                    req.body(data)
                } else {
                    let stream =
                        tokio_util::io::ReaderStream::with_capacity(f.take(len), 256 * 1024);
                    req.header(reqwest::header::CONTENT_LENGTH, len.to_string())
                        .body(reqwest::Body::wrap_stream(stream))
                }
            }
        };
        let resp = req
            .send()
            .await
            .map_err(|e| format!("115 Open OSS 请求失败: {e}"))?;
        let status = resp.status().as_u16();
        let etag = resp
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let text = resp
            .text()
            .await
            .map_err(|e| format!("115 Open OSS 响应读取失败: {e}"))?;
        Ok((status, etag, text))
    }

    // ---------- 离线下载（对齐 Go OfflineDownload / DeleteOfflineTask / OfflineList，备用） ----------

    /// 添加离线任务，返回各任务 info_hash
    #[allow(dead_code)]
    async fn offline_download(&self, uris: &[String], dst_fid: &str) -> Result<Vec<String>, String> {
        self.wait_limit().await;
        let form = [
            ("urls", uris.join("\n")),
            ("wp_path_id", norm_cid(dst_fid)),
        ];
        let resp = self
            .request(Method::POST, OFFLINE_ADD, None, Some(&form), &[])
            .await?;
        let mut hashes = Vec::new();
        if let Some(arr) = resp.get("data").and_then(|d| d.as_array()) {
            for t in arr {
                let ok = match t.get("state") {
                    Some(Value::Bool(b)) => *b,
                    _ => true,
                };
                let h = coerce_str(t.get("info_hash"));
                if !ok {
                    return Err(format!(
                        "115 Open 添加离线任务失败: {} ({})",
                        err_msg(t),
                        coerce_str(t.get("url"))
                    ));
                }
                if !h.is_empty() {
                    hashes.push(h);
                }
            }
        }
        Ok(hashes)
    }

    /// 删除离线任务
    #[allow(dead_code)]
    async fn delete_offline_task(&self, info_hash: &str, delete_files: bool) -> Result<(), String> {
        self.wait_limit().await;
        let form = [
            ("info_hash", info_hash.to_string()),
            (
                "del_source_file",
                if delete_files { "1" } else { "0" }.to_string(),
            ),
        ];
        self.request(Method::POST, OFFLINE_DEL, None, Some(&form), &[])
            .await?;
        Ok(())
    }

    /// 离线任务列表（Go 固定取第 1 页），返回 data 原样（含 tasks / count / page_count）
    #[allow(dead_code)]
    async fn offline_list(&self, page: u32) -> Result<Value, String> {
        self.wait_limit().await;
        let q = vec![("page".to_string(), page.max(1).to_string())];
        let resp = self
            .request(Method::GET, OFFLINE_LIST, Some(&q), None, &[])
            .await?;
        Ok(resp.get("data").cloned().unwrap_or(Value::Null))
    }
}

// ---------- OSS 辅助类型 ----------

#[derive(Debug, Clone)]
struct OssToken {
    endpoint: String,
    access_key_id: String,
    access_key_secret: String,
    security_token: String,
}

struct OssParams {
    bucket: String,
    object: String,
    callback: String,
    callback_var: String,
}

impl OssParams {
    /// 解析 UploadInit 的 bucket / object / callback{callback, callback_var}
    fn from_init(init: &Value) -> Result<Self, String> {
        let bucket = coerce_str(init.get("bucket"));
        let object = coerce_str(init.get("object"));
        if bucket.is_empty() || object.is_empty() {
            return Err(format!(
                "115 Open 上传初始化未返回 OSS 信息: {}",
                truncate_chars(&init.to_string(), 300)
            ));
        }
        let cb = first_object(init.get("callback")).unwrap_or_else(|| json!({}));
        let callback = coerce_str(cb.get("callback"));
        let callback_var = coerce_str(cb.get("callback_var"));
        Ok(OssParams {
            bucket,
            object: object.trim_start_matches('/').to_string(),
            callback,
            callback_var,
        })
    }
}

enum OssBody<'a> {
    Bytes(Vec<u8>),
    File { path: &'a Path, offset: u64, len: u64 },
}

/// 对齐 Go calPartSize
fn cal_part_size(file_size: u64) -> u64 {
    let mut part = 20 * MB;
    if file_size > part {
        if file_size > TB {
            part = 5 * GB;
        } else if file_size > 768 * GB {
            part = 109_951_163;
        } else if file_size > 512 * GB {
            part = 82_463_373;
        } else if file_size > 384 * GB {
            part = 54_975_582;
        } else if file_size > 256 * GB {
            part = 41_231_687;
        } else if file_size > 128 * GB {
            part = 27_487_791;
        }
    }
    part
}

/// Complete/PutObject 带 callback 的结果检查：200 成功（回调体 state=false 视为失败），
/// 203 = OSS 回调 115 失败
fn check_oss_callback(status: u16, body: &str) -> Result<(), String> {
    if status == 200 {
        if let Ok(v) = serde_json::from_str::<Value>(body) {
            if let Some((code, msg)) = api_error(&v) {
                return Err(format!("115 Open 上传回调失败(code={code}): {msg}"));
            }
        }
        return Ok(());
    }
    Err(format!(
        "115 Open OSS 完成上传失败: HTTP {status} {}",
        truncate_chars(body, 300)
    ))
}

fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let s = xml.find(&open)? + open.len();
    let e = xml[s..].find(&close)? + s;
    Some(xml[s..e].trim().to_string()).filter(|v| !v.is_empty())
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// "http://oss-cn-shenzhen.aliyuncs.com" -> ("http", "oss-cn-shenzhen.aliyuncs.com")
fn split_endpoint(ep: &str) -> (String, String) {
    let ep = ep.trim().trim_end_matches('/');
    if let Some(r) = ep.strip_prefix("https://") {
        ("https".into(), r.to_string())
    } else if let Some(r) = ep.strip_prefix("http://") {
        ("http".into(), r.to_string())
    } else {
        ("https".into(), ep.to_string())
    }
}

/// HMAC-SHA1（OSS V1 签名）
fn hmac_sha1(key: &[u8], msg: &[u8]) -> Vec<u8> {
    use hmac::{Hmac, Mac};
    use sha1::Sha1;
    let mut mac = Hmac::<Sha1>::new_from_slice(key).expect("HMAC 接受任意长度 key");
    mac.update(msg);
    mac.finalize().into_bytes().to_vec()
}

/// URL path 段转义（保留 '/'）
fn escape_url_path(s: &str) -> String {
    s.split('/')
        .map(|seg| {
            let mut out = String::with_capacity(seg.len());
            for &b in seg.as_bytes() {
                match b {
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                        out.push(b as char)
                    }
                    _ => out.push_str(&format!("%{b:02X}")),
                }
            }
            out
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// RFC1123 GMT 时间（OSS Date 头）
fn gmt_http_date() -> String {
    const WDAY: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MON: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let wday = (days.rem_euclid(7) + 4) % 7; // 1970-01-01 是周四
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{}, {:02} {} {} {:02}:{:02}:{:02} GMT",
        WDAY[wday as usize],
        d,
        MON[(m - 1) as usize],
        y,
        h,
        mi,
        s
    )
}

// ---------- 临时文件（边写边算整文件 sha1 + 前 128KB sha1） ----------

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn temp_file_path() -> PathBuf {
    std::env::temp_dir().join(format!("openlist-rs-115open-{}", uuid::Uuid::new_v4()))
}

/// 把上传流落到临时文件；返回 (实际大小, 整文件 sha1 hex, 前 min(size,128KB) sha1 hex)
/// 对齐 Go stream.CacheFullAndHash + PreHash
async fn spool_and_sha1(
    mut reader: std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>,
    path: &Path,
) -> Result<(u64, String, String), String> {
    use sha1::{Digest, Sha1};
    let mut f = tokio::fs::File::create(path)
        .await
        .map_err(|e| format!("115 Open 创建临时文件失败: {e}"))?;
    let mut full = Sha1::new();
    let mut pre = Sha1::new();
    let mut pre_left: u64 = PRE_HASH_SIZE;
    let mut buf = vec![0u8; 256 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = reader
            .read(&mut buf)
            .await
            .map_err(|e| format!("115 Open 读取上传流失败: {e}"))?;
        if n == 0 {
            break;
        }
        f.write_all(&buf[..n])
            .await
            .map_err(|e| format!("115 Open 写入临时文件失败: {e}"))?;
        full.update(&buf[..n]);
        if pre_left > 0 {
            let take = (n as u64).min(pre_left) as usize;
            pre.update(&buf[..take]);
            pre_left -= take as u64;
        }
        total += n as u64;
    }
    f.flush()
        .await
        .map_err(|e| format!("115 Open 临时文件落盘失败: {e}"))?;
    let full_hex = hex::encode(full.finalize());
    let pre_hex = if pre_left > 0 {
        // 不足 128KB：前缀哈希即整文件哈希
        full_hex.clone()
    } else {
        hex::encode(pre.finalize())
    };
    Ok((total, full_hex, pre_hex))
}

/// 读取临时文件闭区间 [start, end] 的大写 sha1（对齐 sign_check 二次校验）
async fn sha1_range_upper(path: &Path, start: u64, end: u64) -> Result<String, String> {
    use sha1::{Digest, Sha1};
    let mut f = tokio::fs::File::open(path)
        .await
        .map_err(|e| format!("115 Open 打开临时文件失败: {e}"))?;
    f.seek(std::io::SeekFrom::Start(start))
        .await
        .map_err(|e| format!("115 Open 临时文件 seek 失败: {e}"))?;
    let mut left = end - start + 1;
    let mut h = Sha1::new();
    let mut buf = vec![0u8; 64 * 1024];
    while left > 0 {
        let want = (buf.len() as u64).min(left) as usize;
        let n = f
            .read(&mut buf[..want])
            .await
            .map_err(|e| format!("115 Open 读取临时文件失败: {e}"))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        left -= n as u64;
    }
    Ok(hex::encode(h.finalize()).to_uppercase())
}

// ---------- 通用解析 ----------

fn file_to_entry(f: &Value) -> Entry {
    let file_id = coerce_str(f.get("fid").or_else(|| f.get("file_id")));
    let (entry_fid, is_dir) = if file_id.is_empty() {
        (coerce_str(f.get("cid")), true)
    } else {
        // fc: "0"=dir "1"=file
        let fc = coerce_str(f.get("fc").or_else(|| f.get("file_category")));
        (file_id, fc == "0")
    };
    let name = coerce_str(f.get("fn").or_else(|| f.get("file_name")).or_else(|| f.get("n")));
    let size = val_u64(f.get("fs").or_else(|| f.get("file_size")).or_else(|| f.get("s")))
        .unwrap_or(0);
    let pick = coerce_str(f.get("pc").or_else(|| f.get("pick_code")));
    let sha1 = coerce_str(f.get("sha1"));
    let pid = coerce_str(f.get("pid"));
    let updated_at = val_i64(f.get("upt").or_else(|| f.get("user_utime")))
        .filter(|s| *s > 0)
        .map(to_millis);
    let mut extra = serde_json::Map::new();
    if !pick.is_empty() {
        extra.insert("pick_code".into(), json!(pick));
    }
    if !sha1.is_empty() {
        extra.insert("sha1".into(), json!(sha1));
    }
    if !pid.is_empty() {
        extra.insert("pid".into(), json!(pid));
    }
    Entry {
        fid: entry_fid,
        name,
        size,
        is_dir,
        updated_at,
        etag: None,
        s3_key_flag: None,
        file_type: None,
        extra: if extra.is_empty() {
            None
        } else {
            Some(Value::Object(extra))
        },
    }
}

/// 115 Open 统一错误判断：state 为 false/0，或 code 非 0
fn api_error(v: &Value) -> Option<(i64, String)> {
    let state_bad = match v.get("state") {
        Some(Value::Bool(b)) => !*b,
        Some(Value::Number(n)) => n.as_i64() == Some(0),
        _ => false,
    };
    let code = val_i64(v.get("code")).unwrap_or(0);
    if state_bad || code != 0 {
        Some((code, err_msg(v)))
    } else {
        None
    }
}

fn err_msg(v: &Value) -> String {
    for k in ["message", "error", "msg"] {
        if let Some(s) = v.get(k).and_then(|m| m.as_str()) {
            if !s.is_empty() {
                return s.to_string();
            }
        }
    }
    String::new()
}

/// data 为对象时原样返回；为数组时取第一个对象
fn first_object(v: Option<&Value>) -> Option<Value> {
    match v {
        Some(Value::Object(_)) => v.cloned(),
        Some(Value::Array(a)) => a.iter().find(|x| x.is_object()).cloned(),
        _ => None,
    }
}

fn val_i64(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::String(s)) => {
            let s = s.trim();
            s.parse::<i64>()
                .ok()
                .or_else(|| s.parse::<f64>().ok().map(|f| f as i64))
        }
        _ => None,
    }
}

fn val_u64(v: Option<&Value>) -> Option<u64> {
    val_i64(v).map(|x| x.max(0) as u64)
}

/// 秒/毫秒时间戳统一为毫秒
fn to_millis(s: i64) -> i64 {
    if s > 1_000_000_000_000 {
        s
    } else {
        s * 1000
    }
}

/// 空父目录 ID 视为根目录 "0"（对齐 Go DefaultRoot）
fn norm_cid(fid: &str) -> String {
    if fid.is_empty() {
        "0".to_string()
    } else {
        fid.to_string()
    }
}

/// 简易路径拼接 + 规范化（对齐 stdpath.Join，结果以 '/' 开头）
fn join_path(base: &str, p: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in base.split('/').chain(p.split('/')) {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    format!("/{}", parts.join("/"))
}

/// "/a/b/c" -> ("/a/b", "c")；"/c" -> ("/", "c")
fn split_path(p: &str) -> (String, String) {
    match p.rfind('/') {
        Some(0) => ("/".into(), p[1..].to_string()),
        Some(i) => (p[..i].to_string(), p[i + 1..].to_string()),
        None => ("/".into(), p.to_string()),
    }
}

/// 按字符边界截断（避免中文 panic）
fn truncate_chars(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(n).collect();
        out.push('…');
        out
    }
}

fn coerce_str(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

// ---------- 离线下载（Driver 统一接口，内部复用前面的备用实现） ----------

impl Pan115Open {
    /// 添加离线任务（单 URL）
    pub async fn offline_download_url(&self, url: &str, dst_dir_fid: &str) -> Result<(), String> {
        self.offline_download(&[url.to_string()], dst_dir_fid).await?;
        Ok(())
    }

    /// 离线任务列表（第 1 页）
    pub async fn offline_task_list(&self) -> Result<Vec<super::OfflineTask>, String> {
        let data = self.offline_list(1).await?;
        let tasks = data
            .get("tasks")
            .and_then(|t| t.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(tasks
            .iter()
            .map(|t| {
                let status = t
                    .get("status")
                    .and_then(|s| s.as_i64())
                    .unwrap_or(-1);
                super::OfflineTask {
                    task_id: t
                        .get("info_hash")
                        .and_then(|s| s.as_str())
                        .unwrap_or("")
                        .to_string(),
                    name: t
                        .get("name")
                        .and_then(|s| s.as_str())
                        .unwrap_or("")
                        .to_string(),
                    size: t.get("size").and_then(|s| s.as_u64()).unwrap_or(0),
                    progress: t
                        .get("progress")
                        .and_then(|s| s.as_str())
                        .and_then(|s| s.trim().trim_end_matches('%').parse::<f64>().ok())
                        .or_else(|| t.get("progress").and_then(|s| s.as_f64()))
                        .unwrap_or(0.0),
                    status: match status {
                        2 => "succeeded",
                        -1 | 4 | 11 => "failed",
                        0 | 1 => "working",
                        _ => "pending",
                    }
                    .to_string(),
                    message: String::new(),
                }
            })
            .collect())
    }
}
