//! OneDrive / SharePoint 驱动（对齐 Go 版 drivers/onedrive，浏览/下载/写操作）
//!
//! - 授权：refresh_token 刷新 access_token。默认走 olist 在线刷新 API
//!   （use_online_api=true + api_address），也支持自有应用 client_id/client_secret
//!   本地刷新（use_online_api=false，POST {oauth}/common/oauth2/v2.0/token），整体重试 3 次
//! - 寻址：fid 即网盘内路径（对齐 Go 版按 path 寻址），根目录 = root_path（默认 /）
//! - 列目录：GET /v1.0/{me|sites/{siteId}}/drive/root:/path:/children
//!   （$top=1000，@odata.nextLink 翻页）
//! - 下载：GET 文件元数据取 @microsoft.graph.downloadUrl（预鉴权直链，无需附加头），
//!   配置 custom_host 时替换直链 host（对齐 Go 版 Link）
//! - 写操作：/children 建目录、PATCH 移动/重命名、/copy 复制、DELETE 删除；
//!   上传：≤4MB PUT /content 直传，更大走 createUploadSession + Content-Range 分片 PUT
//!   （分片大小 chunk_size MB，默认 5；直接从上传流逐片读取，不整份读入内存）
//! - region：global / cn / us / de（对齐 Go 版 onedriveHostMap）

use super::DownloadInfo;
use super::aliyundrive_open::iso_to_ms;
use crate::config::{Credential, Entry, Store};
use reqwest::{Client, Method};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

/// 对齐 Go 版 api_url_address 默认值（在线刷新 API）
const ONLINE_REFRESH_API: &str = "https://api.oplist.org/onedrive/renewapi";
/// 对齐 Go 版 redirect_uri 默认值
const DEFAULT_REDIRECT_URI: &str = "https://api.oplist.org/onedrive/callback";
/// children 列表查询参数（对齐 Go 版 getFiles）
const CHILDREN_QUERY: &str =
    "?$top=1000&$expand=thumbnails($select=medium)&$select=id,name,size,fileSystemInfo,content.downloadUrl,file,parentReference";
/// access_token 失效错误码（对齐 Go 版 Request 的 InvalidAuthenticationToken 重试）
const TOKEN_EXPIRED_CODE: &str = "InvalidAuthenticationToken";
/// 简单上传（PUT /content）大小上限（对齐 Go 版 Put：size <= 4MB 走 upSmall）
const SMALL_UPLOAD_LIMIT: u64 = 4 * 1024 * 1024;
/// 默认分片大小 MB（对齐 Go 版 chunk_size 默认 5，Init 中 <1 时回退 5）
const DEFAULT_CHUNK_SIZE_MB: u64 = 5;
/// 刷新 token 整体重试次数（对齐 Go 版 refreshToken 的 3 次循环）
const REFRESH_ATTEMPTS: usize = 3;

pub struct Onedrive {
    account_id: String,
    http: Client,
    region: String,
    is_sharepoint: bool,
    site_id: String,
    root_path: String,
    refresh_token: Mutex<String>,
    access_token: Mutex<String>,
    store: Arc<Store>,
    // ---- with_options 可选项（对齐 Go 版 Addition） ----
    use_online_api: bool,
    api_address: String,
    client_id: String,
    client_secret: String,
    redirect_uri: String,
    /// 分片大小（字节）
    chunk_size: u64,
    custom_host: String,
}

/// region -> (oauth host, graph api host)，对齐 Go 版 onedriveHostMap
fn host_of(region: &str) -> (&'static str, &'static str) {
    match region {
        "cn" => (
            "https://login.chinacloudapi.cn",
            "https://microsoftgraph.chinacloudapi.cn",
        ),
        "us" => (
            "https://login.microsoftonline.us",
            "https://graph.microsoft.us",
        ),
        "de" => (
            "https://login.microsoftonline.de",
            "https://graph.microsoft.de",
        ),
        // 默认 global
        _ => (
            "https://login.microsoftonline.com",
            "https://graph.microsoft.com",
        ),
    }
}

/// 构造参数（避免 8 参构造函数触发 clippy::too_many_arguments）
pub struct OnedriveConfig {
    pub region: String,
    pub is_sharepoint: bool,
    pub site_id: String,
    pub root_path: String,
    pub refresh_token: String,
    pub access_token: String,
}

/// 可选配置（对齐 Go 版 Addition 中 use_online_api / api_url_address / client_id /
/// client_secret / redirect_uri / chunk_size / custom_host），通过 `with_options` 注入
#[derive(Debug, Clone)]
pub struct OnedriveOptions {
    /// true = 在线 API 刷新（默认）；false = 用 client_id/secret 本地刷新
    pub use_online_api: bool,
    /// 在线刷新 API 地址，空则用默认 https://api.oplist.org/onedrive/renewapi
    pub api_address: String,
    pub client_id: String,
    pub client_secret: String,
    /// 本地刷新时的 redirect_uri，空则用默认 https://api.oplist.org/onedrive/callback
    pub redirect_uri: String,
    /// 分片大小（MB），<1 时回退 5（对齐 Go Init）
    pub chunk_size: u64,
    /// 下载直链自定义 host（对齐 Go 版 custom_host）
    pub custom_host: String,
}

impl Default for OnedriveOptions {
    fn default() -> Self {
        OnedriveOptions {
            use_online_api: true,
            api_address: ONLINE_REFRESH_API.to_string(),
            client_id: String::new(),
            client_secret: String::new(),
            redirect_uri: DEFAULT_REDIRECT_URI.to_string(),
            chunk_size: DEFAULT_CHUNK_SIZE_MB,
            custom_host: String::new(),
        }
    }
}

impl Onedrive {
    pub fn new(account_id: &str, cfg: OnedriveConfig, store: Arc<Store>) -> Self {
        Onedrive {
            account_id: account_id.to_string(),
            http: Client::new(),
            region: cfg.region,
            is_sharepoint: cfg.is_sharepoint,
            site_id: cfg.site_id,
            root_path: cfg.root_path,
            refresh_token: Mutex::new(cfg.refresh_token),
            access_token: Mutex::new(cfg.access_token),
            store,
            use_online_api: true,
            api_address: ONLINE_REFRESH_API.to_string(),
            client_id: String::new(),
            client_secret: String::new(),
            redirect_uri: DEFAULT_REDIRECT_URI.to_string(),
            chunk_size: DEFAULT_CHUNK_SIZE_MB * 1024 * 1024,
            custom_host: String::new(),
        }
    }

    /// 注入可选配置（builder 风格，不改变 new() 签名）
    pub fn with_options(mut self, opts: OnedriveOptions) -> Self {
        self.use_online_api = opts.use_online_api;
        let api = opts.api_address.trim().to_string();
        // 字段缺省/留空时回退默认地址（对齐 Go 版 default tag）
        self.api_address = if api.is_empty() {
            ONLINE_REFRESH_API.to_string()
        } else {
            api
        };
        self.client_id = opts.client_id.trim().to_string();
        self.client_secret = opts.client_secret.trim().to_string();
        let ru = opts.redirect_uri.trim().to_string();
        self.redirect_uri = if ru.is_empty() {
            DEFAULT_REDIRECT_URI.to_string()
        } else {
            ru
        };
        // 对齐 Go Init：ChunkSize < 1 时回退 5
        let mb = if opts.chunk_size < 1 {
            DEFAULT_CHUNK_SIZE_MB
        } else {
            opts.chunk_size
        };
        self.chunk_size = mb * 1024 * 1024;
        self.custom_host = opts.custom_host.trim().to_string();
        self
    }

    fn save_tokens(&self, refresh: &str, access: &str) {
        *self.refresh_token.lock().unwrap() = refresh.to_string();
        *self.access_token.lock().unwrap() = access.to_string();
        let (r, a) = (refresh.to_string(), access.to_string());
        let id = self.account_id.clone();
        self.store.update_credential(&id, |cred| {
            if let Credential::Onedrive {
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

    fn access_token(&self) -> String {
        self.access_token.lock().unwrap().clone()
    }

    /// 对齐 Go 版 refreshToken()：整体重试 3 次
    async fn refresh_token(&self) -> Result<(), String> {
        let mut last_err = String::new();
        for _ in 0..REFRESH_ATTEMPTS {
            match self.refresh_token_once().await {
                Ok(()) => return Ok(()),
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }

    /// 对齐 Go 版 _refreshToken()：在线 API 或本地 client_id/secret 刷新
    async fn refresh_token_once(&self) -> Result<(), String> {
        let cur = self.refresh_token.lock().unwrap().clone();
        if self.use_online_api && !self.api_address.is_empty() {
            // 在线 API：GET {api}?refresh_ui=..&server_use=true&driver_txt=onedrive_pr
            let sep = if self.api_address.contains('?') { '&' } else { '?' };
            let url = format!(
                "{}{sep}refresh_ui={}&server_use=true&driver_txt=onedrive_pr",
                self.api_address,
                urlencode(&cur)
            );
            let resp = self
                .http
                .get(&url)
                .send()
                .await
                .map_err(|e| format!("刷新 OneDrive token 失败: {e}"))?;
            let text = resp
                .text()
                .await
                .map_err(|e| format!("刷新响应读取失败: {e}"))?;
            let v: Value = serde_json::from_str(&text)
                .map_err(|e| format!("刷新响应解析失败: {e}: {}", trunc200(&text)))?;
            let refresh = v
                .get("refresh_token")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let access = v
                .get("access_token")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            if refresh.is_empty() || access.is_empty() {
                let msg = v
                    .get("text")
                    .and_then(|x| x.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("在线 API 返回空 token，refresh_token 可能已失效");
                return Err(format!("刷新 OneDrive token 失败: {msg}"));
            }
            self.save_tokens(&refresh, &access);
            return Ok(());
        }
        // 本地客户端刷新（对齐 Go：ClientID/ClientSecret 不能为空）
        if self.client_id.is_empty() || self.client_secret.is_empty() {
            return Err("OneDrive 未启用在线 API 时必须填写 client_id 与 client_secret".into());
        }
        let (oauth, _) = host_of(&self.region);
        let url = format!("{oauth}/common/oauth2/v2.0/token");
        let resp = self
            .http
            .post(&url)
            .form(&[
                ("grant_type", "refresh_token"),
                ("client_id", self.client_id.as_str()),
                ("client_secret", self.client_secret.as_str()),
                ("redirect_uri", self.redirect_uri.as_str()),
                ("refresh_token", cur.as_str()),
            ])
            .send()
            .await
            .map_err(|e| format!("刷新 OneDrive token 失败: {e}"))?;
        let text = resp
            .text()
            .await
            .map_err(|e| format!("刷新响应读取失败: {e}"))?;
        let v: Value = serde_json::from_str(&text)
            .map_err(|e| format!("刷新响应解析失败: {e}: {}", trunc200(&text)))?;
        let err = v.get("error").and_then(|x| x.as_str()).unwrap_or("");
        if !err.is_empty() {
            let desc = v
                .get("error_description")
                .and_then(|x| x.as_str())
                .unwrap_or(err);
            return Err(format!("刷新 OneDrive token 失败: {desc}"));
        }
        let refresh = v
            .get("refresh_token")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let access = v
            .get("access_token")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        if refresh.is_empty() {
            // 对齐 Go：errs.EmptyToken
            return Err("刷新 OneDrive token 失败: 返回空 token".into());
        }
        self.save_tokens(&refresh, &access);
        Ok(())
    }

    /// drive 本身的 URL（/me/drive 或 /sites/{id}/drive），对齐 Go 版 getDrive
    fn drive_url(&self) -> String {
        let (_, api) = host_of(&self.region);
        if self.is_sharepoint {
            format!("{api}/v1.0/sites/{}/drive", self.site_id)
        } else {
            format!("{api}/v1.0/me/drive")
        }
    }

    /// 对齐 Go 版 GetMetaUrl(false, path)：按 region + 是否 SharePoint 生成元数据 URL，
    /// path 为 "/" 时返回 drive root 本身，否则返回 root:/path: 形式
    fn meta_url(&self, path: &str) -> String {
        let p = encode_path(path);
        let base = format!("{}/root", self.drive_url());
        if p.is_empty() || p == "/" {
            base
        } else {
            format!("{base}:{p}:")
        }
    }

    /// 对齐 Go 版 Request()：InvalidAuthenticationToken（及 401）自动刷新重试一次。
    /// 统一委托给 request_write，重试时保留原 method 与 body（修复原先重试写死 GET 的隐患）
    async fn request(&self, method: Method, url: &str, retried: bool) -> Result<Value, String> {
        self.request_write(method, url, None, retried).await
    }

    /// 对齐 Go 版 Init()：刷新 token 并验证（取 drive 信息）
    pub async fn validate(&self) -> Result<(), String> {
        if self.is_sharepoint && self.site_id.is_empty() {
            return Err("SharePoint 模式需要填写 site_id".into());
        }
        // 对齐 Go Init：挂载时总是先刷新 token（顺带轮换 refresh_token 并落盘）
        self.refresh_token().await?;
        let url = self.drive_url();
        self.request(Method::GET, &url, false).await?;
        Ok(())
    }

    /// 对齐 Go 版 getDrive() + GetDetails()：返回 (总容量, 已用容量) 字节数。
    /// 当前统一入口无 GetDetails 分派，先作为私有能力提供
    #[allow(dead_code)]
    async fn space_info(&self) -> Result<(u64, u64), String> {
        let url = self.drive_url();
        let v = self.request(Method::GET, &url, false).await?;
        let num = |p: &str| -> u64 {
            v.pointer(p)
                .and_then(|x| x.as_u64().or_else(|| x.as_i64().map(|n| n.max(0) as u64)))
                .unwrap_or(0)
        };
        Ok((num("/quota/total"), num("/quota/used")))
    }

    /// 对齐 Go 版 getFiles()：children 接口 + @odata.nextLink 翻页，
    /// Entry.fid = 网盘内完整路径（父路径 + 名称）
    pub async fn list(&self, parent_fid: &str) -> Result<Vec<Entry>, String> {
        // 根目录 = root_path（对齐 Go 版 DefaultRoot "/" + RootFolderPath）；
        // 旧配置里可能存了兜底值 "0"
        let dir: String = self.normalize_dir(parent_fid);
        let mut files = Vec::new();
        // 首个 URL 由路径构造，后续直接使用服务端返回的 nextLink（绝对地址）
        let mut next_link = format!("{}{CHILDREN_QUERY}", self.meta_url(&dir));
        loop {
            let resp = self.request(Method::GET, &next_link, false).await?;
            let items = resp
                .get("value")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            for f in &items {
                let name = f
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let updated_at = f
                    .pointer("/fileSystemInfo/lastModifiedDateTime")
                    .and_then(|v| v.as_str())
                    .and_then(iso_to_ms);
                files.push(Entry {
                    fid: join_path(&dir, &name),
                    name,
                    size: f.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
                    // 对齐 Go 版 fileToObj：File 字段存在为文件，否则为文件夹
                    is_dir: f.get("file").is_none(),
                    updated_at,
                    etag: None,
                    s3_key_flag: None,
                    file_type: None,
                    extra: None,
                });
            }
            next_link = resp
                .get("@odata.nextLink")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if next_link.is_empty() {
                break;
            }
        }
        Ok(files)
    }

    /// 对齐 Go 版 Link()：取文件元数据中的 @microsoft.graph.downloadUrl，
    /// 配置 custom_host 时替换直链 host
    pub async fn download(&self, e: &Entry) -> Result<DownloadInfo, String> {
        let f = self
            .request(Method::GET, &self.meta_url(&e.fid), false)
            .await?;
        if f.get("file").is_none() {
            return Err("目标不是文件，无法下载".into());
        }
        let mut url = f
            .get("@microsoft.graph.downloadUrl")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if url.is_empty() {
            return Err("OneDrive 未返回下载直链".into());
        }
        if !self.custom_host.is_empty() {
            url = replace_host(&url, &self.custom_host)?;
        }
        // downloadUrl 为预鉴权直链，浏览器可直接访问
        Ok(DownloadInfo {
            url,
            headers: vec![],
            proxy: false,
            local_path: None,
            ..Default::default()
        })
    }

    // ---------- 写操作（对齐 Go 版 MakeDir/Move/Rename/Copy/Remove/Put） ----------

    /// 目录 fid 归一化：""/"0" -> root_path（对齐 list()）
    fn normalize_dir(&self, fid: &str) -> String {
        match fid {
            "" | "0" => self.root_path.clone(),
            other => other.to_string(),
        }
    }

    /// 通用请求：带 Authorization 与可选 JSON 体，InvalidAuthenticationToken/401
    /// 自动刷新重试一次（对齐 Go 版 Request()），重试保留原 method/body，
    /// 返回解析后的响应体（空响应为 Null）
    async fn request_write(
        &self,
        method: Method,
        url: &str,
        body: Option<Value>,
        retried: bool,
    ) -> Result<Value, String> {
        let mut req = self
            .http
            .request(method.clone(), url)
            .header("Authorization", format!("Bearer {}", self.access_token()));
        if let Some(b) = &body {
            req = req.json(b);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("请求失败: {e}"))?;
        let status = resp.status().as_u16();
        let text = resp
            .text()
            .await
            .map_err(|e| format!("读取响应失败: {e}"))?;
        let v: Value = if text.trim().is_empty() {
            Value::Null
        } else {
            match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(e) => {
                    if status == 401 && !retried {
                        self.refresh_token().await?;
                        return Box::pin(self.request_write(method, url, body, true)).await;
                    }
                    return Err(format!("响应解析失败: {e}: {}", trunc200(&text)));
                }
            }
        };
        let code = v
            .pointer("/error/code")
            .and_then(|c| c.as_str())
            .unwrap_or("")
            .to_string();
        if !code.is_empty() {
            if code == TOKEN_EXPIRED_CODE && !retried {
                self.refresh_token().await?;
                return Box::pin(self.request_write(method, url, body, true)).await;
            }
            let msg = v
                .pointer("/error/message")
                .and_then(|m| m.as_str())
                .unwrap_or("unknown");
            return Err(format!("OneDrive 接口错误({code}): {msg}"));
        }
        if status == 401 && !retried {
            self.refresh_token().await?;
            return Box::pin(self.request_write(method, url, body, true)).await;
        }
        if status >= 400 {
            return Err(format!("OneDrive 接口 HTTP {status}"));
        }
        Ok(v)
    }

    /// 对齐 MakeDir：POST {parent}/children，同名自动重命名
    pub async fn mkdir(&self, parent_fid: &str, name: &str) -> Result<(), String> {
        if name.is_empty() {
            return Err("目录名为空".into());
        }
        let dir = self.normalize_dir(parent_fid);
        let url = format!("{}/children", self.meta_url(&dir));
        let data = json!({
            "name": name,
            "folder": {},
            "@microsoft.graph.conflictBehavior": "rename",
        });
        self.request_write(Method::POST, &url, Some(data), false)
            .await?;
        Ok(())
    }

    /// 对齐 Move：PATCH src，parentReference 指向目标目录。
    /// Go 版用内存中的目录 id；本实现按路径寻址，先 GET 目标目录元数据取 id
    pub async fn move_entry(
        &self,
        _parent_fid: &str,
        e: &Entry,
        dst_dir_fid: &str,
    ) -> Result<(), String> {
        let dst_dir = self.normalize_dir(dst_dir_fid);
        let dst = self
            .request(Method::GET, &self.meta_url(&dst_dir), false)
            .await?;
        let dst_id = dst
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if dst_id.is_empty() {
            return Err("OneDrive 未获取到目标目录 id".into());
        }
        let data = json!({
            "parentReference": { "id": dst_id, "path": "" },
            "name": e.name,
        });
        let url = self.meta_url(&e.fid);
        self.request_write(Method::PATCH, &url, Some(data), false)
            .await?;
        Ok(())
    }

    /// 对齐 Rename：PATCH src，body 为 {parentReference:{id}, name}。
    /// Go 版取条目 ParentID；本实现按路径寻址，先 GET 父目录元数据取 id
    pub async fn rename(&self, parent_fid: &str, e: &Entry, new_name: &str) -> Result<(), String> {
        if new_name.is_empty() {
            return Err("新名称为空".into());
        }
        let parent = self.normalize_dir(parent_fid);
        let meta = self
            .request(Method::GET, &self.meta_url(&parent), false)
            .await?;
        let mut pid = meta
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if pid.is_empty() {
            // 对齐 Go 版：parentID 为空时回退 "root"
            pid = "root".to_string();
        }
        let data = json!({
            "parentReference": { "id": pid },
            "name": new_name,
        });
        let url = self.meta_url(&e.fid);
        self.request_write(Method::PATCH, &url, Some(data), false)
            .await?;
        Ok(())
    }

    /// 对齐 Copy：POST src/copy，parentReference 带 driveId + 目标目录 id（异步操作）
    pub async fn copy(&self, _parent_fid: &str, e: &Entry, dst_dir_fid: &str) -> Result<(), String> {
        let dst_dir = self.normalize_dir(dst_dir_fid);
        let dst = self
            .request(Method::GET, &self.meta_url(&dst_dir), false)
            .await?;
        let dst_id = dst
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if dst_id.is_empty() {
            return Err("OneDrive 未获取到目标目录 id".into());
        }
        let drive_id = dst
            .pointer("/parentReference/driveId")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let data = json!({
            "parentReference": { "driveId": drive_id, "id": dst_id },
            "name": e.name,
        });
        let url = format!("{}/copy", self.meta_url(&e.fid));
        self.request_write(Method::POST, &url, Some(data), false)
            .await?;
        Ok(())
    }

    /// 对齐 Remove：DELETE src
    pub async fn remove(&self, _parent_fid: &str, e: &Entry) -> Result<(), String> {
        let url = self.meta_url(&e.fid);
        self.request_write(Method::DELETE, &url, None, false).await?;
        Ok(())
    }

    /// 对齐 Put：≤4MB PUT /content 直传；更大走 createUploadSession + 分片 PUT。
    /// 已知大小时直接从上传流逐片读取（内存占用 ≤ 1 个分片）；
    /// 大小未知（size=0）时先落临时文件得到真实大小，再按同样流程上传
    pub async fn put(&self, dst_dir_fid: &str, input: super::PutInput) -> Result<(), String> {
        let dir = self.normalize_dir(dst_dir_fid);
        let filepath = join_path(&dir, &input.name);
        if input.size > 0 {
            return self.put_sized(&filepath, input.reader, input.size).await;
        }
        // 大小未知：落临时文件（守卫负责删除）
        let tmp_path = temp_file_path();
        let _guard = TempFileGuard(tmp_path.clone());
        let size = spool_to_temp(input.reader, &tmp_path).await?;
        if size == 0 {
            return self.put_small(&filepath, Vec::new()).await;
        }
        let f = tokio::fs::File::open(&tmp_path)
            .await
            .map_err(|e| format!("OneDrive 打开临时文件失败: {e}"))?;
        self.put_sized(&filepath, Box::pin(f), size).await
    }

    /// 已知大小的上传分流（对齐 Go Put：size <= 4MB → upSmall，否则 upBig）
    async fn put_sized(
        &self,
        filepath: &str,
        reader: Pin<Box<dyn AsyncRead + Send>>,
        size: u64,
    ) -> Result<(), String> {
        if size <= SMALL_UPLOAD_LIMIT {
            let data = read_exact_n(reader, size).await?;
            self.put_small(filepath, data).await
        } else {
            self.put_big(filepath, reader, size).await
        }
    }

    /// 对齐 upSmall：PUT {item}/content，body 为文件内容
    async fn put_small(&self, filepath: &str, data: Vec<u8>) -> Result<(), String> {
        let url = format!("{}/content", self.meta_url(filepath));
        let mut last_err = String::new();
        for attempt in 0..2 {
            if attempt > 0 {
                // 对齐 Go Request()：token 失效刷新后重试一次
                self.refresh_token().await?;
            }
            let resp = self
                .http
                .put(&url)
                .header("Authorization", format!("Bearer {}", self.access_token()))
                .body(data.clone())
                .send()
                .await
                .map_err(|e| format!("OneDrive 上传失败: {e}"))?;
            let status = resp.status().as_u16();
            if (200..300).contains(&status) {
                return Ok(());
            }
            let text = resp.text().await.unwrap_or_default();
            let code = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| {
                    let code = v.pointer("/error/code")?.as_str()?.to_string();
                    let msg = v
                        .pointer("/error/message")
                        .and_then(|m| m.as_str())
                        .unwrap_or("unknown")
                        .to_string();
                    Some((code, msg))
                });
            let token_expired = match &code {
                Some((c, _)) => c == TOKEN_EXPIRED_CODE,
                None => status == 401,
            };
            if token_expired && attempt == 0 {
                last_err = format!("OneDrive 上传返回 HTTP {status}（token 失效）");
                continue;
            }
            last_err = match code {
                Some((c, m)) if !c.is_empty() => format!("OneDrive 上传失败({c}): {m}"),
                _ => format!("OneDrive 上传返回 HTTP {status}: {}", trunc200(&text)),
            };
            break;
        }
        Err(last_err)
    }

    /// 对齐 upBig：createUploadSession 取 uploadUrl，按 chunk_size 分片带 Content-Range PUT。
    /// 分片直接从 reader 顺序读取；上传 URL 为预鉴权直链，无需 Authorization；
    /// 200/201/202 成功，失败重试 3 次（1s 起指数退避，对齐 retry.BackOffDelay）
    async fn put_big(
        &self,
        filepath: &str,
        mut reader: Pin<Box<dyn AsyncRead + Send>>,
        size: u64,
    ) -> Result<(), String> {
        // 注：Go 版会附带 fileSystemInfo 时间戳（取自上传流的元数据），本实现的
        // PutInput 无时间信息，省略该字段避免覆盖云端 mtime
        let url = format!("{}/createUploadSession", self.meta_url(filepath));
        let v = self
            .request_write(Method::POST, &url, Some(json!({ "item": {} })), false)
            .await?;
        let upload_url = v
            .get("uploadUrl")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        if upload_url.is_empty() {
            return Err("OneDrive 未返回 uploadUrl".into());
        }
        let chunk = if self.chunk_size == 0 {
            DEFAULT_CHUNK_SIZE_MB * 1024 * 1024
        } else {
            self.chunk_size
        };
        let mut finish: u64 = 0;
        while finish < size {
            let byte_size = std::cmp::min(size - finish, chunk);
            let mut buf = vec![0u8; byte_size as usize];
            reader
                .read_exact(&mut buf)
                .await
                .map_err(|e| format!("OneDrive 读取上传流失败: {e}"))?;
            put_chunk_with_retry(&self.http, &upload_url, finish, buf, size).await?;
            finish += byte_size;
        }
        Ok(())
    }
}

/// 分片 PUT 到 upload session（对齐 Go upBig 的 retry.Do：3 次，BackOffDelay 1s 起）
async fn put_chunk_with_retry(
    http: &Client,
    upload_url: &str,
    start: u64,
    data: Vec<u8>,
    total: u64,
) -> Result<(), String> {
    let len = data.len() as u64;
    if len == 0 {
        return Ok(());
    }
    let range = format!("bytes {}-{}/{}", start, start + len - 1, total);
    let mut last_err = String::new();
    for attempt in 0..3u32 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_secs(1u64 << (attempt - 1))).await;
        }
        match http
            .put(upload_url)
            .header("Content-Range", &range)
            .body(data.clone())
            .send()
            .await
        {
            Ok(resp) => {
                let status = resp.status().as_u16();
                if matches!(status, 200..=202) {
                    return Ok(());
                }
                let text = resp.text().await.unwrap_or_default();
                last_err = if (500..=504).contains(&status) {
                    format!("OneDrive 分片上传服务端错误: {status}")
                } else {
                    format!("OneDrive 分片上传返回 HTTP {status}: {}", trunc200(&text))
                };
            }
            Err(e) => last_err = format!("OneDrive 分片上传失败: {e}"),
        }
    }
    Err(last_err)
}

/// 对齐 Go 版 Link 的 custom_host：解析直链并替换 host（可带端口）
fn replace_host(raw: &str, host: &str) -> Result<String, String> {
    let mut u = url::Url::parse(raw).map_err(|e| format!("解析下载直链失败: {e}"))?;
    let (h, port): (&str, Option<u16>) = match host.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() && !h.contains(':') && !h.starts_with('[') => {
            match p.parse::<u16>() {
                Ok(n) => (h, Some(n)),
                Err(_) => (host, None),
            }
        }
        _ => (host, None),
    };
    u.set_host(Some(h))
        .map_err(|e| format!("custom_host 无效: {e}"))?;
    if port.is_some() {
        u.set_port(port)
            .map_err(|_| "custom_host 端口无效".to_string())?;
    }
    Ok(u.to_string())
}

/// 拼接子路径（fid = 网盘内路径）
fn join_path(dir: &str, name: &str) -> String {
    if dir.is_empty() || dir == "/" {
        format!("/{name}")
    } else {
        format!("{}/{name}", dir.trim_end_matches('/'))
    }
}

/// 对齐 Go 版 utils.EncodePath：按路径段做百分号编码（保留 "/"）
fn encode_path(p: &str) -> String {
    p.split('/')
        .map(|seg| {
            let mut out = String::new();
            for b in seg.bytes() {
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

fn urlencode(s: &str) -> String {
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

/// 错误信息里附带的原始响应片段（按字符截断，避免 UTF-8 边界 panic）
fn trunc200(s: &str) -> String {
    s.chars().take(200).collect()
}

// ---------- 上传辅助：临时文件落盘 ----------

/// 临时文件守卫：Drop 时必定删除临时文件（无论成功失败路径）
struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn temp_file_path() -> PathBuf {
    std::env::temp_dir().join(format!("openlist-rs-onedrive-{}", Uuid::new_v4()))
}

/// 把上传流落到临时文件并返回实际大小
async fn spool_to_temp(
    mut reader: Pin<Box<dyn AsyncRead + Send>>,
    path: &Path,
) -> Result<u64, String> {
    let mut f = tokio::fs::File::create(path)
        .await
        .map_err(|e| format!("OneDrive 创建临时文件失败: {e}"))?;
    let mut buf = vec![0u8; 256 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = reader
            .read(&mut buf)
            .await
            .map_err(|e| format!("OneDrive 读取上传流失败: {e}"))?;
        if n == 0 {
            break;
        }
        f.write_all(&buf[..n])
            .await
            .map_err(|e| format!("OneDrive 写入临时文件失败: {e}"))?;
        total += n as u64;
    }
    f.flush()
        .await
        .map_err(|e| format!("OneDrive 临时文件落盘失败: {e}"))?;
    Ok(total)
}

/// 从上传流精确读取 n 字节（小文件内存直传用，n ≤ 4MB）
async fn read_exact_n(
    mut reader: Pin<Box<dyn AsyncRead + Send>>,
    n: u64,
) -> Result<Vec<u8>, String> {
    let mut buf = vec![0u8; n as usize];
    if n > 0 {
        reader
            .read_exact(&mut buf)
            .await
            .map_err(|e| format!("OneDrive 读取上传流失败: {e}"))?;
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::{encode_path, join_path, replace_host};

    #[test]
    fn test_encode_path() {
        assert_eq!(encode_path("/"), "/");
        assert_eq!(encode_path("/a/b/c.txt"), "/a/b/c.txt");
        // 空格、#、% 需要编码，"/" 保留
        assert_eq!(encode_path("/my docs/a#b%.mp4"), "/my%20docs/a%23b%25.mp4");
        assert_eq!(encode_path("/中文/名.txt"), "/%E4%B8%AD%E6%96%87/%E5%90%8D.txt");
    }

    #[test]
    fn test_join_path() {
        assert_eq!(join_path("/", "a.txt"), "/a.txt");
        assert_eq!(join_path("/docs", "a.txt"), "/docs/a.txt");
        assert_eq!(join_path("/docs/", "a.txt"), "/docs/a.txt");
    }

    #[test]
    fn test_replace_host() {
        assert_eq!(
            replace_host("https://a.sharepoint.com/x?y=1", "cdn.example.com").unwrap(),
            "https://cdn.example.com/x?y=1"
        );
        assert_eq!(
            replace_host("https://a.sharepoint.com/x", "cdn.example.com:8443").unwrap(),
            "https://cdn.example.com:8443/x"
        );
    }
}
