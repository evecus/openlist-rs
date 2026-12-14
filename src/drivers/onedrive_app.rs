//! OneDrive APP 驱动（对齐 Go 版 drivers/onedrive_app）
//!
//! - 授权：Azure AD 应用 client_credentials（client_id + client_secret + tenant_id），重试 3 次
//! - 挂载对象：
//!   * 默认以组织用户邮箱挂载个人/工作盘：/v1.0/users/{email}/drive/...
//!   * is_sharepoint=true 时挂载 SharePoint 站点默认文档库：/v1.0/sites/{site-id}/drive/...
//!     site_id 支持 `<host>,<siteGuid>,<webGuid>`、`<host>:/sites/<name>`、完整站点 URL，
//!     非逗号形式在 validate 时解析为逗号 id（对齐 Go NormalizeSiteID + resolveSiteID）
//! - 列表/下载走 Microsoft Graph；custom_host 替换下载直链 host
//! - 上传：≤4MB PUT /content；更大走 createUploadSession + Content-Range 分片
//!   （chunk_size MB，默认 5），从上传流逐片读取，不整份读入内存

use super::aliyundrive_open::iso_to_ms;
use super::{DownloadInfo, PutInput};
use crate::config::Entry;
use reqwest::Client;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Mutex;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

/// 对齐 Go 版 Put：size <= 4MB 走 upSmall
const SMALL_UPLOAD_LIMIT: u64 = 4 * 1024 * 1024;
/// 对齐 Go 版 chunk_size 默认 5（MB）
const DEFAULT_CHUNK_SIZE_MB: u64 = 5;
/// 对齐 Go 版 accessToken() 的 3 次重试
const TOKEN_ATTEMPTS: usize = 3;

struct Host {
    oauth: &'static str,
    api: &'static str,
}

fn host(region: &str) -> Host {
    match region {
        "cn" => Host {
            oauth: "https://login.chinacloudapi.cn",
            api: "https://microsoftgraph.chinacloudapi.cn",
        },
        "us" => Host {
            oauth: "https://login.microsoftonline.us",
            api: "https://graph.microsoft.us",
        },
        "de" => Host {
            oauth: "https://login.microsoftonline.de",
            api: "https://graph.microsoft.de",
        },
        _ => Host {
            oauth: "https://login.microsoftonline.com",
            api: "https://graph.microsoft.com",
        },
    }
}

fn encode_path(path: &str) -> String {
    if path.is_empty() || path == "/" {
        return String::new();
    }
    let path = path.trim_start_matches('/');
    path.split('/')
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

/// 对齐 Go 版 NormalizeSiteID：把各种 SharePoint 站点标识归一为 /sites/{site-id} 可用的形式
///
/// - `contoso.sharepoint.com,<siteGuid>,<webGuid>` → 原样
/// - `contoso.sharepoint.com:/sites/<name>[/:]` → `contoso.sharepoint.com:/sites/<name>:`
/// - `https://contoso.sharepoint.com/sites/<name>` → 同上
/// - `https://contoso.sharepoint.com` / `contoso.sharepoint.com[/]` → `contoso.sharepoint.com`
pub fn normalize_site_id(site_id: &str) -> String {
    let site_id = site_id.trim();
    if site_id.is_empty() {
        return String::new();
    }
    let (host, path): (String, String);
    if site_id.starts_with("https://") || site_id.starts_with("http://") {
        match url::Url::parse(site_id) {
            Ok(u) => {
                let h = match u.host_str() {
                    Some(h) if !h.is_empty() => h.to_string(),
                    _ => return site_id.to_string(),
                };
                host = match u.port() {
                    Some(p) => format!("{h}:{p}"),
                    None => h,
                };
                path = u.path().to_string();
            }
            Err(_) => return site_id.to_string(),
        }
    } else if let Some((h, p)) = site_id.split_once(":/") {
        host = h.to_string();
        path = p.to_string();
    } else {
        // 已解析的复合 ID 或纯主机名
        return site_id.strip_suffix('/').unwrap_or(site_id).to_string();
    }
    let path = path.trim_matches(|c| c == '/' || c == ':');
    if !path.is_empty() {
        format!("{host}:/{path}:")
    } else {
        host
    }
}

/// 可选配置（对齐 Go 版 Addition 中 is_sharepoint / site_id / chunk_size），经 `with_options` 注入
#[derive(Debug, Clone, Default)]
pub struct OnedriveAppOptions {
    pub is_sharepoint: bool,
    pub site_id: String,
    /// 分片大小（MB），<1 时回退 5（对齐 Go Init）
    pub chunk_size: u64,
}

pub struct OnedriveApp {
    region: String,
    client_id: String,
    client_secret: String,
    tenant_id: String,
    email: String,
    custom_host: String,
    root_path: String,
    http: Client,
    access_token: Mutex<String>,
    is_sharepoint: bool,
    /// 站点 id（validate 时解析为逗号形式后回写到内存）
    site_id: Mutex<String>,
    /// 分片大小（字节）
    chunk_size: u64,
}

impl OnedriveApp {
    pub fn new(
        region: String,
        client_id: String,
        client_secret: String,
        tenant_id: String,
        email: String,
        custom_host: String,
        root_path: String,
    ) -> Self {
        let region = if region.is_empty() {
            "global".into()
        } else {
            region
        };
        let root_path = if root_path.is_empty() {
            "/".into()
        } else {
            root_path
        };
        OnedriveApp {
            region,
            client_id,
            client_secret,
            tenant_id,
            email,
            custom_host: custom_host.trim().to_string(),
            root_path,
            http: Client::new(),
            access_token: Mutex::new(String::new()),
            is_sharepoint: false,
            site_id: Mutex::new(String::new()),
            chunk_size: DEFAULT_CHUNK_SIZE_MB * 1024 * 1024,
        }
    }

    /// 注入可选配置（builder 风格，不改变 new() 签名）
    pub fn with_options(mut self, opts: OnedriveAppOptions) -> Self {
        self.is_sharepoint = opts.is_sharepoint;
        *self.site_id.lock().unwrap() = opts.site_id.trim().to_string();
        let mb = if opts.chunk_size < 1 {
            DEFAULT_CHUNK_SIZE_MB
        } else {
            opts.chunk_size
        };
        self.chunk_size = mb * 1024 * 1024;
        self
    }

    fn site_id(&self) -> String {
        self.site_id.lock().unwrap().clone()
    }

    /// 对齐 Go 版 GetMetaUrl(false, path)
    fn meta_url(&self, path: &str) -> String {
        let h = host(&self.region);
        let base = if self.is_sharepoint {
            format!(
                "{}/v1.0/sites/{}/drive/root",
                h.api,
                normalize_site_id(&self.site_id())
            )
        } else {
            format!(
                "{}/v1.0/users/{}/drive/root",
                h.api,
                urlencoding_encode(&self.email)
            )
        };
        if path.is_empty() || path == "/" {
            base
        } else {
            format!("{base}:/{}:", encode_path(path))
        }
    }

    /// 对齐 Go 版 accessToken()：最多 3 次
    async fn access_token(&self) -> Result<(), String> {
        let mut last = String::new();
        for _ in 0..TOKEN_ATTEMPTS {
            match self.access_token_once().await {
                Ok(()) => return Ok(()),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    async fn access_token_once(&self) -> Result<(), String> {
        let h = host(&self.region);
        let tenant = if self.tenant_id.is_empty() {
            "common"
        } else {
            &self.tenant_id
        };
        let url = format!("{}/{}/oauth2/token", h.oauth, tenant);
        let resource = format!("{}/", h.api);
        let scope = format!("{}/.default", h.api);
        let resp = self
            .http
            .post(&url)
            .form(&[
                ("grant_type", "client_credentials"),
                ("client_id", self.client_id.as_str()),
                ("client_secret", self.client_secret.as_str()),
                ("resource", resource.as_str()),
                ("scope", scope.as_str()),
            ])
            .send()
            .await
            .map_err(|e| format!("OnedriveAPP token: {e}"))?;
        let text = resp.text().await.unwrap_or_default();
        let v: Value = serde_json::from_str(&text).unwrap_or(json!({}));
        if let Some(err) = v.get("error").and_then(|e| e.as_str()) {
            if !err.is_empty() {
                return Err(format!(
                    "OnedriveAPP token 失败: {} {}",
                    err,
                    v.get("error_description")
                        .and_then(|d| d.as_str())
                        .unwrap_or("")
                ));
            }
        }
        let at = v
            .get("access_token")
            .and_then(|t| t.as_str())
            .filter(|t| !t.is_empty())
            .ok_or_else(|| format!("OnedriveAPP 无 access_token: {}", truncate(&text, 300)))?;
        *self.access_token.lock().unwrap() = at.to_string();
        Ok(())
    }

    async fn ensure_token(&self) -> Result<String, String> {
        let t = self.access_token.lock().unwrap().clone();
        if t.is_empty() {
            self.access_token().await?;
            return Ok(self.access_token.lock().unwrap().clone());
        }
        Ok(t)
    }

    /// 对齐 Go 版 Request()：401 / InvalidAuthenticationToken 时重新取 token 重试一次
    async fn request(&self, method: &str, url: &str, body: Option<Value>) -> Result<Value, String> {
        let mut token = self.ensure_token().await?;
        for attempt in 0..2 {
            let mut req = match method {
                "POST" => self.http.post(url),
                "PUT" => self.http.put(url),
                "PATCH" => self.http.patch(url),
                "DELETE" => self.http.delete(url),
                _ => self.http.get(url),
            };
            req = req.header("Authorization", format!("Bearer {token}"));
            if let Some(ref b) = body {
                req = req.json(b);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| format!("OnedriveAPP 请求失败: {e}"))?;
            let status = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            let v: Value = serde_json::from_str(&text).unwrap_or(json!({}));
            if status == 401 && attempt == 0 {
                self.access_token().await?;
                token = self.access_token.lock().unwrap().clone();
                continue;
            }
            if let Some(code) = v.pointer("/error/code").and_then(|c| c.as_str()) {
                if code == "InvalidAuthenticationToken" && attempt == 0 {
                    self.access_token().await?;
                    token = self.access_token.lock().unwrap().clone();
                    continue;
                }
                let msg = v
                    .pointer("/error/message")
                    .and_then(|m| m.as_str())
                    .unwrap_or(code);
                return Err(format!("OnedriveAPP: {msg}"));
            }
            if !(200..300).contains(&status) && !text.is_empty() {
                return Err(format!("OnedriveAPP HTTP {status}: {}", truncate(&text, 300)));
            }
            if !(200..300).contains(&status) {
                return Err(format!("OnedriveAPP HTTP {status}"));
            }
            return Ok(v);
        }
        Err("OnedriveAPP 认证失败".into())
    }

    /// 对齐 Go 版 resolveSiteID：路径形式的站点标识解析为逗号分隔的 site id
    async fn resolve_site_id(&self) -> Result<(), String> {
        let sid = normalize_site_id(&self.site_id());
        if sid.contains(',') {
            *self.site_id.lock().unwrap() = sid;
            return Ok(());
        }
        let h = host(&self.region);
        let url = format!("{}/v1.0/sites/{}?$select=id", h.api, sid);
        let v = self.request("GET", &url, None).await?;
        let id = v
            .get("id")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        if id.is_empty() {
            return Err(format!("OnedriveAPP 无法解析 SharePoint 站点 {sid:?}"));
        }
        *self.site_id.lock().unwrap() = id;
        Ok(())
    }

    /// 对齐 Go 版 Init()
    pub async fn validate(&self) -> Result<(), String> {
        if self.client_id.is_empty() || self.client_secret.is_empty() {
            return Err("OnedriveAPP 需要 client_id / client_secret".into());
        }
        if self.is_sharepoint && self.site_id().is_empty() {
            return Err("OnedriveAPP 启用 SharePoint 时需要填写 site_id".into());
        }
        if !self.is_sharepoint && self.email.is_empty() {
            return Err("OnedriveAPP 需要用户邮箱 email".into());
        }
        if self.is_sharepoint {
            let n = normalize_site_id(&self.site_id());
            *self.site_id.lock().unwrap() = n;
        }
        self.access_token().await?;
        if self.is_sharepoint {
            self.resolve_site_id().await?;
        }
        let url = format!("{}/children?$top=1", self.meta_url(&self.root_path));
        let _ = self.request("GET", &url, None).await?;
        Ok(())
    }

    fn abs_path(&self, fid: &str) -> String {
        let fid = fid.trim();
        if fid.is_empty() || fid == "0" || fid == "/" || fid == "root" {
            self.root_path.clone()
        } else if fid.starts_with('/') {
            fid.to_string()
        } else {
            let root = self.root_path.trim_end_matches('/');
            if root.is_empty() || root == "/" {
                format!("/{fid}")
            } else {
                format!("{root}/{fid}")
            }
        }
    }

    fn child_path(dir: &str, name: &str) -> String {
        if dir == "/" || dir.is_empty() {
            format!("/{name}")
        } else {
            format!("{}/{}", dir.trim_end_matches('/'), name)
        }
    }

    /// 对齐 Go 版 getFiles()：children + nextLink 翻页，File 为空即目录
    pub async fn list(&self, parent_fid: &str) -> Result<Vec<Entry>, String> {
        let path = self.abs_path(parent_fid);
        let mut out = Vec::new();
        let mut next = format!(
            "{}/children?$top=1000&$expand=thumbnails($select=medium)&$select=id,name,size,lastModifiedDateTime,content.downloadUrl,file,folder,parentReference",
            self.meta_url(&path)
        );
        while !next.is_empty() {
            let v = self.request("GET", &next, None).await?;
            let values = v
                .get("value")
                .and_then(|x| x.as_array())
                .cloned()
                .unwrap_or_default();
            for f in values {
                let name = f
                    .get("name")
                    .and_then(|n| n.as_str())
                    .unwrap_or("")
                    .to_string();
                if name.is_empty() {
                    continue;
                }
                // 对齐 Go fileToObj：IsFolder = File == nil
                let is_dir = f.get("file").is_none();
                let size = f.get("size").and_then(|s| s.as_u64()).unwrap_or(0);
                let child_path = Self::child_path(&path, &name);
                let id = f
                    .get("id")
                    .and_then(|i| i.as_str())
                    .unwrap_or("")
                    .to_string();
                let updated_at = f
                    .get("lastModifiedDateTime")
                    .and_then(|x| x.as_str())
                    .and_then(iso_to_ms);
                out.push(Entry {
                    fid: child_path.clone(),
                    name,
                    size: if is_dir { 0 } else { size },
                    is_dir,
                    updated_at,
                    etag: None,
                    s3_key_flag: None,
                    file_type: None,
                    extra: Some(json!({ "id": id, "path": child_path })),
                });
            }
            next = v
                .get("@odata.nextLink")
                .and_then(|l| l.as_str())
                .unwrap_or("")
                .to_string();
        }
        Ok(out)
    }

    /// 对齐 Go 版 Link()
    pub async fn download(&self, e: &Entry) -> Result<DownloadInfo, String> {
        if e.is_dir {
            return Err("目录无法下载".into());
        }
        let path = self.abs_path(&e.fid);
        let url = self.meta_url(&path);
        let v = self.request("GET", &url, None).await?;
        if v.get("file").is_none() {
            return Err("目标不是文件，无法下载".into());
        }
        let mut link = v
            .get("@microsoft.graph.downloadUrl")
            .or_else(|| v.get("@content.downloadUrl"))
            .and_then(|u| u.as_str())
            .unwrap_or("")
            .to_string();
        if link.is_empty() {
            return Err("OnedriveAPP 未返回下载链接".into());
        }
        if !self.custom_host.is_empty() {
            link = replace_host(&link, &self.custom_host)?;
        }
        Ok(DownloadInfo {
            url: link,
            headers: vec![],
            proxy: false,
            local_path: None,
            ..Default::default()
        })
    }

    pub async fn mkdir(&self, parent_fid: &str, name: &str) -> Result<(), String> {
        let path = self.abs_path(parent_fid);
        let url = format!("{}/children", self.meta_url(&path));
        self.request(
            "POST",
            &url,
            Some(json!({
                "name": name,
                "folder": {},
                "@microsoft.graph.conflictBehavior": "rename"
            })),
        )
        .await?;
        Ok(())
    }

    pub async fn rename(&self, _parent_fid: &str, e: &Entry, new_name: &str) -> Result<(), String> {
        let path = self.abs_path(&e.fid);
        let url = self.meta_url(&path);
        // Go 版额外带 parentReference.id=ParentID（不变更父目录），仅改 name 等效
        self.request("PATCH", &url, Some(json!({ "name": new_name })))
            .await?;
        Ok(())
    }

    /// 取目录元数据（id / parentReference.driveId），对齐 Go 版 GetFile
    async fn get_item(&self, fid: &str) -> Result<Value, String> {
        let path = self.abs_path(fid);
        self.request("GET", &self.meta_url(&path), None).await
    }

    /// 对齐 Go 版 Move：PATCH parentReference{id}, name
    pub async fn move_entry(
        &self,
        _parent_fid: &str,
        e: &Entry,
        dst_dir_fid: &str,
    ) -> Result<(), String> {
        let path = self.abs_path(&e.fid);
        let dst = self.get_item(dst_dir_fid).await?;
        let dst_id = dst.get("id").and_then(|x| x.as_str()).unwrap_or("");
        if dst_id.is_empty() {
            return Err("OnedriveAPP 未获取到目标目录 id".into());
        }
        let url = self.meta_url(&path);
        self.request(
            "PATCH",
            &url,
            Some(json!({
                "parentReference": { "id": dst_id, "path": "" },
                "name": e.name
            })),
        )
        .await?;
        Ok(())
    }

    /// 对齐 Go 版 Copy：POST /copy，parentReference{driveId, id}
    pub async fn copy(&self, _parent_fid: &str, e: &Entry, dst_dir_fid: &str) -> Result<(), String> {
        let path = self.abs_path(&e.fid);
        let dst = self.get_item(dst_dir_fid).await?;
        let dst_id = dst.get("id").and_then(|x| x.as_str()).unwrap_or("");
        if dst_id.is_empty() {
            return Err("OnedriveAPP 未获取到目标目录 id".into());
        }
        let drive_id = dst
            .pointer("/parentReference/driveId")
            .and_then(|x| x.as_str())
            .unwrap_or("");
        let url = format!("{}/copy", self.meta_url(&path));
        self.request(
            "POST",
            &url,
            Some(json!({
                "parentReference": { "driveId": drive_id, "id": dst_id },
                "name": e.name
            })),
        )
        .await?;
        Ok(())
    }

    pub async fn remove(&self, _parent_fid: &str, e: &Entry) -> Result<(), String> {
        let path = self.abs_path(&e.fid);
        let url = self.meta_url(&path);
        self.request("DELETE", &url, None).await?;
        Ok(())
    }

    /// 对齐 Go 版 Put：≤4MB upSmall，否则 upBig（upload session 分片）。
    /// 已知大小时直接从流逐片读取；大小未知（size=0）时先落临时文件
    pub async fn put(&self, dst_dir_fid: &str, input: PutInput) -> Result<(), String> {
        let path = self.abs_path(dst_dir_fid);
        let file_path = Self::child_path(&path, &input.name);
        if input.size > 0 {
            return self.put_sized(&file_path, input.reader, input.size).await;
        }
        let tmp_path = temp_file_path();
        let _guard = TempFileGuard(tmp_path.clone());
        let size = spool_to_temp(input.reader, &tmp_path).await?;
        if size == 0 {
            return self.put_small(&file_path, Vec::new()).await;
        }
        let f = tokio::fs::File::open(&tmp_path)
            .await
            .map_err(|e| format!("OnedriveAPP 打开临时文件失败: {e}"))?;
        self.put_sized(&file_path, Box::pin(f), size).await
    }

    async fn put_sized(
        &self,
        file_path: &str,
        mut reader: Pin<Box<dyn AsyncRead + Send>>,
        size: u64,
    ) -> Result<(), String> {
        if size <= SMALL_UPLOAD_LIMIT {
            let mut buf = vec![0u8; size as usize];
            if size > 0 {
                reader
                    .read_exact(&mut buf)
                    .await
                    .map_err(|e| format!("OnedriveAPP 读流失败: {e}"))?;
            }
            self.put_small(file_path, buf).await
        } else {
            self.put_big(file_path, reader, size).await
        }
    }

    /// 对齐 Go 版 upSmall：PUT {item}/content，token 失效刷新重试一次
    async fn put_small(&self, file_path: &str, data: Vec<u8>) -> Result<(), String> {
        let url = format!("{}/content", self.meta_url(file_path));
        let mut token = self.ensure_token().await?;
        let mut last_err = String::new();
        for attempt in 0..2 {
            let resp = self
                .http
                .put(&url)
                .header("Authorization", format!("Bearer {token}"))
                .header("Content-Type", "application/octet-stream")
                .body(data.clone())
                .send()
                .await
                .map_err(|e| format!("OnedriveAPP 上传: {e}"))?;
            let st = resp.status().as_u16();
            if (200..300).contains(&st) {
                return Ok(());
            }
            let text = resp.text().await.unwrap_or_default();
            let expired = st == 401
                || serde_json::from_str::<Value>(&text)
                    .ok()
                    .and_then(|v| {
                        v.pointer("/error/code")
                            .and_then(|c| c.as_str())
                            .map(|c| c == "InvalidAuthenticationToken")
                    })
                    .unwrap_or(false);
            last_err = format!("OnedriveAPP 上传失败 ({st}): {}", truncate(&text, 300));
            if expired && attempt == 0 {
                self.access_token().await?;
                token = self.access_token.lock().unwrap().clone();
                continue;
            }
            break;
        }
        Err(last_err)
    }

    /// 对齐 Go 版 upBig：createUploadSession + 按 chunk_size 分片 PUT（重试 3 次，退避 1s 起）
    async fn put_big(
        &self,
        file_path: &str,
        mut reader: Pin<Box<dyn AsyncRead + Send>>,
        size: u64,
    ) -> Result<(), String> {
        let url = format!("{}/createUploadSession", self.meta_url(file_path));
        let v = self
            .request("POST", &url, Some(json!({ "item": {} })))
            .await?;
        let upload_url = v
            .get("uploadUrl")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        if upload_url.is_empty() {
            return Err("OnedriveAPP 未返回 uploadUrl".into());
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
                .map_err(|e| format!("OnedriveAPP 读流失败: {e}"))?;
            put_chunk_with_retry(&self.http, &upload_url, finish, buf, size).await?;
            finish += byte_size;
        }
        Ok(())
    }
}

/// 分片 PUT 到 upload session（无需 Authorization；200/201/202 成功）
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
                    format!("OnedriveAPP 分片上传服务端错误: {status}")
                } else {
                    format!("OnedriveAPP 分片上传失败 ({status}): {}", truncate(&text, 300))
                };
            }
            Err(e) => last_err = format!("OnedriveAPP 分片上传失败: {e}"),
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

fn urlencoding_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'@' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 按字符截断（避免多字节字符边界 panic）
fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n).collect::<String>())
    }
}

// ---------- 上传辅助：大小未知时落临时文件 ----------

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn temp_file_path() -> PathBuf {
    std::env::temp_dir().join(format!("openlist-rs-onedrive-app-{}", uuid::Uuid::new_v4()))
}

async fn spool_to_temp(
    mut reader: Pin<Box<dyn AsyncRead + Send>>,
    path: &Path,
) -> Result<u64, String> {
    let mut f = tokio::fs::File::create(path)
        .await
        .map_err(|e| format!("OnedriveAPP 创建临时文件失败: {e}"))?;
    let mut buf = vec![0u8; 256 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = reader
            .read(&mut buf)
            .await
            .map_err(|e| format!("OnedriveAPP 读流失败: {e}"))?;
        if n == 0 {
            break;
        }
        f.write_all(&buf[..n])
            .await
            .map_err(|e| format!("OnedriveAPP 写临时文件失败: {e}"))?;
        total += n as u64;
    }
    f.flush()
        .await
        .map_err(|e| format!("OnedriveAPP 临时文件落盘失败: {e}"))?;
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::{normalize_site_id, truncate, OnedriveApp, OnedriveAppOptions};

    #[test]
    fn test_normalize_site_id() {
        let full = "contoso.sharepoint.com,11111111-2222-3333-4444-555555555555,66666666-7777-8888-9999-aaaaaaaaaaaa";
        assert_eq!(normalize_site_id(full), full);
        assert_eq!(
            normalize_site_id("https://contoso.sharepoint.com/sites/team"),
            "contoso.sharepoint.com:/sites/team:"
        );
        assert_eq!(
            normalize_site_id("https://contoso.sharepoint.com/sites/team/"),
            "contoso.sharepoint.com:/sites/team:"
        );
        assert_eq!(normalize_site_id("https://contoso.sharepoint.com/"), "contoso.sharepoint.com");
        assert_eq!(normalize_site_id("https://contoso.sharepoint.com"), "contoso.sharepoint.com");
        assert_eq!(normalize_site_id("contoso.sharepoint.com"), "contoso.sharepoint.com");
        assert_eq!(normalize_site_id("contoso.sharepoint.com/"), "contoso.sharepoint.com");
        assert_eq!(
            normalize_site_id("contoso.sharepoint.com:/sites/team"),
            "contoso.sharepoint.com:/sites/team:"
        );
        assert_eq!(
            normalize_site_id("contoso.sharepoint.com:/sites/team/:"),
            "contoso.sharepoint.com:/sites/team:"
        );
        assert_eq!(normalize_site_id("contoso.sharepoint.com:/"), "contoso.sharepoint.com");
        assert_eq!(
            normalize_site_id("  contoso.sharepoint.com:/sites/team:  "),
            "contoso.sharepoint.com:/sites/team:"
        );
        assert_eq!(normalize_site_id(""), "");
    }

    #[test]
    fn test_meta_url() {
        let d = OnedriveApp::new(
            "global".into(),
            "id".into(),
            "secret".into(),
            "".into(),
            "user@contoso.com".into(),
            "".into(),
            "/".into(),
        );
        assert_eq!(
            d.meta_url("/dir"),
            "https://graph.microsoft.com/v1.0/users/user@contoso.com/drive/root:/dir:"
        );
        let sp = OnedriveApp::new(
            "global".into(),
            "id".into(),
            "secret".into(),
            "".into(),
            "".into(),
            "".into(),
            "/".into(),
        )
        .with_options(OnedriveAppOptions {
            is_sharepoint: true,
            site_id: "contoso.sharepoint.com,1,2".into(),
            chunk_size: 0,
        });
        assert_eq!(
            sp.meta_url("/"),
            "https://graph.microsoft.com/v1.0/sites/contoso.sharepoint.com,1,2/drive/root"
        );
        assert_eq!(
            sp.meta_url("/a b.txt"),
            "https://graph.microsoft.com/v1.0/sites/contoso.sharepoint.com,1,2/drive/root:/a%20b.txt:"
        );
    }

    #[test]
    fn test_truncate_utf8() {
        assert_eq!(truncate("中文中文", 2), "中文…");
        assert_eq!(truncate("abc", 5), "abc");
    }
}
