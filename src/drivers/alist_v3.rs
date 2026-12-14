//! AList V3 / OpenList 远程挂载（对齐 Go 版 drivers/alist_v3 与 drivers/openlist）
//!
//! 通过对方的 /api/* 接口代理列表与下载；支持用户名密码登录或直接 Token。
//! - Init：GET /api/me，用户名不一致则重新登录后再查；GUEST 身份时校验对方 allow_mounted
//! - 登录得到的新 token 回写 Store（对齐 Go op.MustSaveDriverStorage，需 `with_store` 注入）
//! - List：POST /api/fs/list（refresh 仅在 pass_refresh_flag_to_upstream 打开时透传）
//! - Link：POST /api/fs/get，按配置透传客户端 UA / IP（X-Forwarded-For / X-Real-Ip）
//! - Put：PUT /api/fs/put，流式 body（不整份读入内存、无大小上限）

use super::{DownloadInfo, PutInput};
use crate::config::{Credential, Entry, Store};
use reqwest::Client;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio_util::io::ReaderStream;

/// 对齐 Go 版 base.UserAgent（Link 默认 UA）
const DEFAULT_UA: &str = "Mozilla/5.0 (Macintosh; Apple macOS 26_1_0) AppleWebKit/537.36 (KHTML, like Gecko) Safari/537.36 Chrome/142.0.0.0 OpenList/425.6.30";
/// 对齐 Go model.GUEST
const ROLE_GUEST: i64 = 1;

/// 可选配置（对齐 Go 版 Addition；通过 `with_options` 注入，不改 new() 签名）
#[derive(Debug, Clone)]
pub struct AlistV3Options {
    /// pass_ip_to_upsteam（Go 默认 true）：取直链时透传客户端 IP
    pub pass_ip_to_upstream: bool,
    /// pass_ua_to_upsteam（Go 默认 true）：取直链时透传客户端 UA
    pub pass_ua_to_upstream: bool,
    /// pass_refresh_flag_to_upsteam（仅 openlist 有，Go 默认 false）：列表刷新标志透传
    pub pass_refresh_flag_to_upstream: bool,
    /// forward_archive_requests（Go 默认 true）：压缩包请求转发（第 3 步接入）
    #[allow(dead_code)]
    pub forward_archive_requests: bool,
}

impl Default for AlistV3Options {
    fn default() -> Self {
        AlistV3Options {
            pass_ip_to_upstream: true,
            pass_ua_to_upstream: true,
            pass_refresh_flag_to_upstream: false,
            forward_archive_requests: true,
        }
    }
}

pub struct AlistV3 {
    address: String,
    meta_password: String,
    username: String,
    password: String,
    token: Mutex<String>,
    http: Client,
    opts: AlistV3Options,
    /// (账号 id, Store)：登录拿到新 token 后回写
    store: Option<(String, Arc<Store>)>,
}

impl AlistV3 {
    pub fn new(
        address: String,
        meta_password: String,
        username: String,
        password: String,
        token: String,
    ) -> Self {
        let address = address.trim().trim_end_matches('/').to_string();
        AlistV3 {
            address,
            meta_password,
            username,
            password,
            token: Mutex::new(token),
            http: Client::new(),
            opts: AlistV3Options::default(),
            store: None,
        }
    }

    /// 注入可选配置（对齐 Go 版 Addition）
    pub fn with_options(mut self, opts: AlistV3Options) -> Self {
        self.opts = opts;
        self
    }

    /// 注入 Store，登录得到的新 token 会回写到账号凭据（对齐 Go op.MustSaveDriverStorage）
    pub fn with_store(mut self, account_id: &str, store: Arc<Store>) -> Self {
        self.store = Some((account_id.to_string(), store));
        self
    }

    /// 对齐 Go 版 Init()：
    /// 1. GET /me；2. 配置的用户名与当前用户不一致则 login 后再 GET /me；
    /// 3. 当前为 GUEST 时检查对方 /api/public/settings 的 allow_mounted
    pub async fn validate(&self) -> Result<(), String> {
        let me = self.me().await?;
        let cur_user = me
            .pointer("/data/username")
            .and_then(|u| u.as_str())
            .unwrap_or("");
        if self.username.trim() != cur_user {
            self.login().await?;
        }
        let me = self.me().await?;
        if is_guest(me.pointer("/data/role")) {
            let url = format!("{}/api/public/settings", self.address);
            let resp = self
                .http
                .get(&url)
                .send()
                .await
                .map_err(|e| format!("AList 读取站点设置失败: {e}"))?;
            let text = resp.text().await.unwrap_or_default();
            let v: Value = serde_json::from_str(&text).unwrap_or(json!({}));
            let allow = match v.pointer("/data/allow_mounted") {
                Some(Value::String(s)) => s == "true",
                Some(Value::Bool(b)) => *b,
                _ => false,
            };
            if !allow {
                return Err("the site does not allow mounted（对方站点未允许游客挂载，请填写 token 或用户名密码）".into());
            }
        }
        Ok(())
    }

    async fn me(&self) -> Result<Value, String> {
        self.api_ok("GET", "/me", None)
            .await
            .map_err(|e| format!("AList 连接失败（如需鉴权请填写 token 或 username/password）: {e}"))
    }

    /// 对齐 Go 版 login()：POST /api/auth/login，新 token 写回内存与 Store
    async fn login(&self) -> Result<(), String> {
        if self.username.trim().is_empty() {
            return Ok(());
        }
        let url = format!("{}/api/auth/login", self.address);
        let resp = self
            .http
            .post(&url)
            .json(&json!({
                "username": self.username,
                "password": self.password,
            }))
            .send()
            .await
            .map_err(|e| format!("AList 登录请求失败: {e}"))?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        let v: Value = serde_json::from_str(&text).unwrap_or(json!({}));
        let code = v.get("code").and_then(|c| c.as_i64()).unwrap_or(status as i64);
        if code != 200 {
            return Err(format!(
                "AList 登录失败: {}",
                v.get("message")
                    .and_then(|m| m.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| truncate(&text, 200))
            ));
        }
        let token = v
            .pointer("/data/token")
            .and_then(|t| t.as_str())
            .unwrap_or("")
            .to_string();
        if token.is_empty() {
            return Err("AList 登录未返回 token".into());
        }
        *self.token.lock().await = token.clone();
        self.persist_token(&token);
        Ok(())
    }

    /// 新 token 回写 Store（AlistV3 / Openlist 两种凭据共用本实现）
    fn persist_token(&self, new_token: &str) {
        if let Some((id, store)) = &self.store {
            let t = new_token.to_string();
            store.update_credential(id, move |cred| match cred {
                Credential::AlistV3 { token, .. } | Credential::Openlist { token, .. } => {
                    *token = t;
                }
                _ => {}
            });
        }
    }

    async fn api(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        headers: &[(String, String)],
    ) -> Result<(u16, String), String> {
        let url = format!("{}/api{path}", self.address);
        let token = self.token.lock().await.clone();
        let mut req = match method {
            "GET" => self.http.get(&url),
            "POST" => self.http.post(&url),
            "PUT" => self.http.put(&url),
            _ => self.http.request(
                reqwest::Method::from_bytes(method.as_bytes()).unwrap_or(reqwest::Method::GET),
                &url,
            ),
        };
        if !token.is_empty() {
            req = req.header("Authorization", token);
        }
        for (k, v) in headers {
            req = req.header(k.as_str(), v.as_str());
        }
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("AList 请求失败: {e}"))?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        // 统一解析业务 code
        if let Ok(v) = serde_json::from_str::<Value>(&text) {
            let code = v.get("code").and_then(|c| c.as_i64()).unwrap_or(200);
            if code == 401 || code == 403 {
                return Ok((401, text));
            }
            if code != 200 && status < 400 {
                return Ok((code as u16, text));
            }
        }
        Ok((status, text))
    }

    async fn api_ok(&self, method: &str, path: &str, body: Option<Value>) -> Result<Value, String> {
        self.api_ok_with_headers(method, path, body, &[]).await
    }

    /// 对齐 Go 版 request()：401/403 时重新登录并重试一次
    async fn api_ok_with_headers(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        headers: &[(String, String)],
    ) -> Result<Value, String> {
        let (code, text) = self.api(method, path, body.clone(), headers).await?;
        if code == 401 || code == 403 {
            self.login().await?;
            let (code2, text2) = self.api(method, path, body, headers).await?;
            if code2 != 200 {
                return Err(format!("AList API 失败 ({code2}): {}", truncate(&text2, 300)));
            }
            return serde_json::from_str(&text2).map_err(|e| format!("解析失败: {e}"));
        }
        if code != 200 {
            return Err(format!("AList API 失败 ({code}): {}", truncate(&text, 300)));
        }
        serde_json::from_str(&text).map_err(|e| format!("解析失败: {e}"))
    }

    fn resolve(&self, fid: &str) -> String {
        let fid = fid.trim();
        if fid.is_empty() || fid == "0" {
            return "/".into();
        }
        if fid.starts_with('/') {
            fid.to_string()
        } else {
            format!("/{fid}")
        }
    }

    pub async fn list(&self, parent_fid: &str) -> Result<Vec<Entry>, String> {
        self.list_with_refresh(parent_fid, false).await
    }

    /// 对齐 Go 版 List()：refresh = PassRefreshFlagToUpsteam && args.Refresh
    /// （供上层在用户强制刷新时调用；未接入前 list() 恒传 false）
    pub async fn list_with_refresh(&self, parent_fid: &str, refresh: bool) -> Result<Vec<Entry>, String> {
        let path = self.resolve(parent_fid);
        let v = self
            .api_ok(
                "POST",
                "/fs/list",
                Some(json!({
                    "path": path,
                    "password": self.meta_password,
                    "page": 1,
                    "per_page": 0,
                    "refresh": self.opts.pass_refresh_flag_to_upstream && refresh,
                })),
            )
            .await?;
        let content = v
            .pointer("/data/content")
            .and_then(|c| c.as_array())
            .cloned()
            .unwrap_or_default();
        let mut out = Vec::new();
        for f in content {
            let name = f.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string();
            if name.is_empty() {
                continue;
            }
            let is_dir = f.get("is_dir").and_then(|b| b.as_bool()).unwrap_or(false);
            let size = f.get("size").and_then(|s| s.as_u64()).unwrap_or(0);
            let fid = if path == "/" {
                format!("/{name}")
            } else {
                format!("{path}/{name}")
            };
            out.push(Entry {
                fid,
                name,
                size: if is_dir { 0 } else { size },
                is_dir,
                // 对齐 Go：Modified / Created / HashInfo / Thumb
                updated_at: f
                    .get("modified")
                    .and_then(|m| m.as_str())
                    .and_then(parse_rfc3339_ms),
                etag: None,
                s3_key_flag: None,
                file_type: None,
                extra: obj_extra(&f),
            });
        }
        Ok(out)
    }

    pub async fn download(&self, e: &Entry) -> Result<DownloadInfo, String> {
        self.download_with_client(e, None, None).await
    }

    /// 对齐 Go 版 Link()：默认 UA = base.UserAgent；pass_ua_to_upstream 时用客户端 UA，
    /// pass_ip_to_upstream 时加 X-Forwarded-For / X-Real-Ip。
    /// 统一接口 download(e) 拿不到客户端信息，需上层（api.rs）改调本函数才能真正透传。
    pub async fn download_with_client(
        &self,
        e: &Entry,
        client_ua: Option<&str>,
        client_ip: Option<&str>,
    ) -> Result<DownloadInfo, String> {
        if e.is_dir {
            return Err("目录无法下载".into());
        }
        let mut headers: Vec<(String, String)> =
            vec![("User-Agent".to_string(), DEFAULT_UA.to_string())];
        if self.opts.pass_ua_to_upstream {
            if let Some(ua) = client_ua.map(str::trim).filter(|s| !s.is_empty()) {
                headers[0].1 = ua.to_string();
            }
        }
        if self.opts.pass_ip_to_upstream {
            if let Some(ip) = client_ip.map(str::trim).filter(|s| !s.is_empty()) {
                headers.push(("X-Forwarded-For".to_string(), ip.to_string()));
                headers.push(("X-Real-Ip".to_string(), ip.to_string()));
            }
        }
        let path = self.resolve(&e.fid);
        let v = self
            .api_ok_with_headers(
                "POST",
                "/fs/get",
                Some(json!({
                    "path": path,
                    "password": self.meta_password,
                })),
                &headers,
            )
            .await?;
        let url = v
            .pointer("/data/raw_url")
            .and_then(|u| u.as_str())
            .unwrap_or("")
            .to_string();
        if url.is_empty() {
            return Err("AList 未返回 raw_url".into());
        }
        Ok(DownloadInfo {
            url,
            headers: vec![],
            proxy: false,
            local_path: None,
            ..Default::default()
        })
    }

    pub async fn mkdir(&self, parent_fid: &str, name: &str) -> Result<(), String> {
        let path = format!(
            "{}/{}",
            self.resolve(parent_fid).trim_end_matches('/'),
            name.trim_matches('/')
        );
        self.api_ok("POST", "/fs/mkdir", Some(json!({ "path": path })))
            .await?;
        Ok(())
    }

    pub async fn rename(&self, _parent_fid: &str, e: &Entry, new_name: &str) -> Result<(), String> {
        self.api_ok(
            "POST",
            "/fs/rename",
            Some(json!({
                "path": self.resolve(&e.fid),
                "name": new_name,
            })),
        )
        .await?;
        Ok(())
    }

    pub async fn move_entry(
        &self,
        _parent_fid: &str,
        e: &Entry,
        dst_dir_fid: &str,
    ) -> Result<(), String> {
        let src = self.resolve(&e.fid);
        self.api_ok(
            "POST",
            "/fs/move",
            Some(json!({
                "src_dir": parent_dir(&src),
                "dst_dir": self.resolve(dst_dir_fid),
                "names": [e.name],
            })),
        )
        .await?;
        Ok(())
    }

    pub async fn copy(
        &self,
        _parent_fid: &str,
        e: &Entry,
        dst_dir_fid: &str,
    ) -> Result<(), String> {
        let src = self.resolve(&e.fid);
        self.api_ok(
            "POST",
            "/fs/copy",
            Some(json!({
                "src_dir": parent_dir(&src),
                "dst_dir": self.resolve(dst_dir_fid),
                "names": [e.name],
            })),
        )
        .await?;
        Ok(())
    }

    pub async fn remove(&self, _parent_fid: &str, e: &Entry) -> Result<(), String> {
        let path = self.resolve(&e.fid);
        self.api_ok(
            "POST",
            "/fs/remove",
            Some(json!({
                "dir": parent_dir(&path),
                "names": [e.name],
            })),
        )
        .await?;
        Ok(())
    }

    /// 对齐 Go 版 Put()：PUT /api/fs/put，body 为上传流（流式转发，不落内存、无大小上限），
    /// 头部 Authorization / File-Path（百分号编码，对方 PathUnescape）/ Password / As-Task=false /
    /// Content-Length。Rust 的 PutInput 不带哈希，X-File-Md5/Sha1/Sha256 无从获取故不发送。
    /// 401/403：对齐 Go，重新登录后本次仍返回错误（流已消费无法重放）。
    pub async fn put(&self, dst_dir_fid: &str, input: PutInput) -> Result<(), String> {
        let file_path = format!(
            "{}/{}",
            self.resolve(dst_dir_fid).trim_end_matches('/'),
            input.name
        );
        let size = input.size;
        let url = format!("{}/api/fs/put", self.address);
        let token = self.token.lock().await.clone();
        let mut req = self
            .http
            .put(&url)
            .header("File-Path", urlencoding_path(&file_path))
            .header("Password", &self.meta_password)
            .header("As-Task", "false")
            .header("Content-Length", size.to_string());
        if !token.is_empty() {
            req = req.header("Authorization", token);
        }
        let body = reqwest::Body::wrap_stream(ReaderStream::with_capacity(input.reader, 64 * 1024));
        let resp = req
            .body(body)
            .send()
            .await
            .map_err(|e| format!("AList 上传失败: {e}"))?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        let v: Value = serde_json::from_str(&text).unwrap_or(json!({}));
        let code = v.get("code").and_then(|c| c.as_i64()).unwrap_or(status as i64);
        if code == 401 || code == 403 || status == 401 || status == 403 {
            self.login().await?;
            return Err("AList 上传鉴权失败（已重新登录，请重试上传）".into());
        }
        if status >= 400 {
            return Err(format!("AList 上传失败 (HTTP {status}): {}", truncate(&text, 300)));
        }
        if code != 200 {
            return Err(format!(
                "AList 上传失败: {}",
                v.get("message")
                    .and_then(|m| m.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| truncate(&text, 300))
            ));
        }
        Ok(())
    }
}

/// 对齐 Go path.Dir
fn parent_dir(path: &str) -> String {
    match path.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(i) => path[..i].to_string(),
    }
}

/// role 兼容 alist_v3（[]int）与 openlist（int）两种格式
fn is_guest(role: Option<&Value>) -> bool {
    match role {
        Some(Value::Number(n)) => n.as_i64() == Some(ROLE_GUEST),
        Some(Value::Array(a)) => a.iter().any(|x| x.as_i64() == Some(ROLE_GUEST)),
        _ => false,
    }
}

/// 列表对象的缩略图 / 哈希 / 创建时间放入 extra（Entry 无对应字段）
pub(crate) fn obj_extra(f: &Value) -> Option<Value> {
    let thumb = f.get("thumb").and_then(|x| x.as_str()).unwrap_or("");
    let hashinfo = f.get("hashinfo").and_then(|x| x.as_str()).unwrap_or("");
    let created = f
        .get("created")
        .and_then(|x| x.as_str())
        .and_then(parse_rfc3339_ms);
    let hash_ok = !hashinfo.is_empty() && hashinfo != "null";
    if thumb.is_empty() && !hash_ok && created.is_none() {
        return None;
    }
    let mut m = serde_json::Map::new();
    if !thumb.is_empty() {
        m.insert("thumb".into(), Value::String(thumb.to_string()));
    }
    if hash_ok {
        m.insert("hashinfo".into(), Value::String(hashinfo.to_string()));
    }
    if let Some(c) = created {
        m.insert("created".into(), json!(c));
    }
    Some(Value::Object(m))
}

/// 解析 RFC3339 时间（如 2024-05-01T12:34:56.789+08:00 / ...Z）为毫秒时间戳；
/// Go 零值（0001-01-01）或格式不符返回 None
pub(crate) fn parse_rfc3339_ms(s: &str) -> Option<i64> {
    let s = s.trim();
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || (b[10] != b'T' && b[10] != b't' && b[10] != b' ')
        || b[13] != b':' || b[16] != b':'
    {
        return None;
    }
    let num = |a: usize, z: usize| -> Option<i64> { s.get(a..z)?.parse::<i64>().ok() };
    let (year, month, day) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (hour, min, sec) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    if year <= 1 || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let mut rest = s.get(19..)?;
    let mut millis: i64 = 0;
    if let Some(frac) = rest.strip_prefix('.') {
        let digits: String = frac.chars().take_while(|c| c.is_ascii_digit()).collect();
        let ms_str: String = digits.chars().chain("000".chars()).take(3).collect();
        millis = ms_str.parse::<i64>().unwrap_or(0);
        rest = &frac[digits.len()..];
    }
    let offset_secs: i64 = if rest.is_empty() || rest == "Z" || rest == "z" {
        0
    } else {
        let sign = match rest.as_bytes()[0] {
            b'+' => 1,
            b'-' => -1,
            _ => return None,
        };
        let tz = &rest[1..];
        let oh = tz.get(0..2)?.parse::<i64>().ok()?;
        let om = match tz.get(2..3) {
            Some(":") => tz.get(3..5)?.parse::<i64>().ok()?,
            Some(_) => tz.get(2..4)?.parse::<i64>().ok()?,
            None => 0,
        };
        sign * (oh * 3600 + om * 60)
    };
    let days = days_from_civil(year, month, day);
    let secs = days * 86400 + hour * 3600 + min * 60 + sec - offset_secs;
    Some(secs * 1000 + millis)
}

/// 公历日期 -> 自 1970-01-01 起的天数（Howard Hinnant 算法）
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// 按字符截断，避免中文等多字节字符按字节切片 panic
fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(n).collect();
        out.push('…');
        out
    }
}

fn urlencoding_path(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}
