//! 115 分享驱动（对齐 Go 版 drivers/115_share，只读）
//!
//! - 授权：必须提供 cookie（UID/CID/SEID），对齐 Go login() 的
//!   `missing cookie or qrcode account`（Rust 不支持扫码登录，只能用 cookie）
//! - 列目录：GET https://webapi.115.com/share/snap（offset 分页，page_size 默认 1000）
//! - 下载：对齐 115driver DownloadByShareCodeWithUA：
//!   POST https://proapi.115.com/app/share/downurl?t={unix秒}，form data 为 m115 加密的
//!   {"share_code","receive_code","file_id"}，响应 data 为 m115 加密的直链信息；
//!   取链与下载使用同一个 UA（可通过 with_options 配置）。若加密接口未返回可解密数据，
//!   回退旧版明文 GET 接口（兼容，未确认是否仍可用）
//! - 限速：对齐 Go limit_rate（默认 2 次/秒）

use super::pan115::{m115_decode, m115_encode, random_key, unix_millis, unix_secs, RateLimiter};
use super::DownloadInfo;
use crate::config::Entry;
use reqwest::{Client, Method};
use serde_json::{json, Value};
use std::sync::Mutex;

const API_SHARE_SNAP: &str = "https://webapi.115.com/share/snap";
const API_SHARE_DOWN: &str = "https://proapi.115.com/app/share/downurl";
/// 对齐 Go base.UserAgentNT（列表与 API 请求使用）
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";
/// Go meta.go page_size 默认值
const DEFAULT_PAGE_SIZE: i64 = 1000;
/// Go meta.go limit_rate 默认值
const DEFAULT_LIMIT_RATE: f64 = 2.0;

pub struct Pan115Share {
    http: Client,
    cookie: Mutex<String>,
    share_code: String,
    receive_code: String,
    page_size: i64,
    limiter: RateLimiter,
    /// 取链 / 下载 UA（空 = 使用 UserAgentNT）
    custom_ua: String,
}

/// 115 分享驱动可选配置（对齐 Go Addition 的 page_size / limit_rate，外加取链 UA）
#[derive(Debug, Clone)]
pub struct Pan115ShareOptions {
    /// 列表单页大小；<=0 时回退 1000
    pub page_size: i64,
    /// 接口限速（次/秒）；<=0 表示不限速；Go 默认 2
    pub limit_rate: f64,
    /// 取链与下载使用的 UA；空串表示使用 UserAgentNT
    pub user_agent: String,
}

impl Default for Pan115ShareOptions {
    fn default() -> Self {
        Pan115ShareOptions {
            page_size: DEFAULT_PAGE_SIZE,
            limit_rate: DEFAULT_LIMIT_RATE,
            user_agent: String::new(),
        }
    }
}

impl Pan115Share {
    pub fn new(cookie: String, share_code: String, receive_code: String) -> Self {
        Pan115Share {
            http: Client::new(),
            cookie: Mutex::new(cookie),
            share_code,
            receive_code,
            page_size: DEFAULT_PAGE_SIZE,
            limiter: RateLimiter::new(DEFAULT_LIMIT_RATE),
            custom_ua: String::new(),
        }
    }

    /// builder：应用可选配置（page_size / limit_rate / user_agent），不改 new() 签名
    pub fn with_options(mut self, opts: Pan115ShareOptions) -> Self {
        self.page_size = if opts.page_size <= 0 {
            DEFAULT_PAGE_SIZE
        } else {
            opts.page_size
        };
        self.limiter = RateLimiter::new(opts.limit_rate);
        self.custom_ua = opts.user_agent.trim().to_string();
        self
    }

    fn cookie(&self) -> String {
        self.cookie.lock().unwrap().trim().to_string()
    }

    /// 取链 / 下载 UA（对齐 Go Link：用同一个 UA 取链并放进 Link.Header）
    fn link_ua(&self) -> String {
        if self.custom_ua.is_empty() {
            UA.to_string()
        } else {
            self.custom_ua.clone()
        }
    }

    /// 校验 cookie 至少包含 UID/CID/SEID（对齐 Credential.FromCookie）
    fn check_cookie_format(&self) -> Result<(), String> {
        let cookie = self.cookie();
        if cookie.is_empty() {
            return Err(
                "115 分享需要登录：cookie 不能为空（Go 版要求 cookie 或扫码 token，Rust 版仅支持 cookie，请填写包含 UID/CID/SEID 的 115 cookie）"
                    .into(),
            );
        }
        let (mut uid, mut cid, mut seid) = (false, false, false);
        for item in cookie.split(';') {
            let Some((k, v)) = item.trim().split_once('=') else {
                continue;
            };
            if v.trim().is_empty() {
                continue;
            }
            match k.trim().to_uppercase().as_str() {
                "UID" => uid = true,
                "CID" => cid = true,
                "SEID" => seid = true,
                _ => {}
            }
        }
        if !(uid && cid && seid) {
            return Err("115 分享 cookie 无效：缺少 UID/CID/SEID".into());
        }
        Ok(())
    }

    fn check_state(v: &Value) -> Result<(), String> {
        if v.get("state") == Some(&Value::Bool(false)) {
            let msg = v
                .get("error")
                .or_else(|| v.get("message"))
                .or_else(|| v.get("msg"))
                .and_then(|m| m.as_str())
                .unwrap_or("unknown");
            let errno = coerce_str(v.get("errno").or_else(|| v.get("errNo")));
            return Err(format!("115 分享接口错误(errno={errno}): {msg}"));
        }
        Ok(())
    }

    async fn request(
        &self,
        method: Method,
        url: &str,
        query: &[(&str, String)],
        ua: &str,
    ) -> Result<Value, String> {
        let mut req = self
            .http
            .request(method, url)
            .header("User-Agent", ua)
            .header("Referer", "https://115.com/");
        let c = self.cookie();
        if !c.is_empty() {
            req = req.header("Cookie", c);
        }
        if !query.is_empty() {
            req = req.query(query);
        }
        let resp = req.send().await.map_err(|e| format!("请求失败: {e}"))?;
        let status = resp.status();
        let v: Value = resp
            .json()
            .await
            .map_err(|e| format!("响应解析失败(HTTP {status}): {e}"))?;
        Self::check_state(&v)?;
        Ok(v)
    }

    /// 对齐 Go login()：GetShareSnap 探测分享 -> 必须有 cookie -> LoginCheck
    pub async fn validate(&self) -> Result<(), String> {
        if self.share_code.trim().is_empty() {
            return Err("share_code 不能为空".into());
        }
        // cookie 必填（先做本地格式校验，给出清晰错误）
        self.check_cookie_format()?;
        // 探测分享（对齐 GetShareSnap(shareCode, receiveCode, "")）
        self.request(
            Method::GET,
            API_SHARE_SNAP,
            &[
                ("share_code", self.share_code.clone()),
                ("receive_code", self.receive_code.clone()),
                ("cid", "0".into()),
                ("limit", "1".into()),
                ("offset", "0".into()),
            ],
            UA,
        )
        .await
        .map_err(|e| format!("115 分享获取失败（请检查 share_code / receive_code）: {e}"))?;
        // 对齐 LoginCheck：cookie 登录状态检查（与 pan115 一致使用 my.115.com status 接口）
        let url = format!("{}&_={}", super::pan115::API_STATUS_CHECK, unix_millis());
        let v = self
            .request(Method::GET, &url, &[], UA)
            .await
            .map_err(|e| format!("115 分享 cookie 登录校验失败: {e}"))?;
        if v.get("state") != Some(&Value::Bool(true)) {
            return Err("115 分享 cookie 已失效，请重新获取".into());
        }
        Ok(())
    }

    /// 对齐 Go List：GetShareSnapWithUA(UserAgentNT) 首页 + offset 翻页，直到 count
    pub async fn list(&self, parent_fid: &str) -> Result<Vec<Entry>, String> {
        self.limiter.wait().await;
        let cid = if parent_fid.is_empty() {
            "0"
        } else {
            parent_fid
        };
        let mut files = Vec::new();
        let mut offset: i64 = 0;
        let limit = if self.page_size <= 0 {
            DEFAULT_PAGE_SIZE
        } else {
            self.page_size
        };
        loop {
            let resp = self
                .request(
                    Method::GET,
                    API_SHARE_SNAP,
                    &[
                        ("share_code", self.share_code.clone()),
                        ("receive_code", self.receive_code.clone()),
                        ("cid", cid.to_string()),
                        ("limit", limit.to_string()),
                        ("offset", offset.to_string()),
                    ],
                    UA,
                )
                .await?;
            let list = resp
                .pointer("/data/list")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let count = coerce_i64(resp.pointer("/data/count")).unwrap_or(list.len() as i64);
            for f in &list {
                // is_file: 0=dir, 1=file（对齐 ShareFile / transFunc）
                let is_file = coerce_i64(f.get("is_file").or_else(|| f.get("fc"))).unwrap_or(1);
                let is_dir = is_file == 0;
                let fid = if is_dir {
                    coerce_str(f.get("cid").or_else(|| f.get("category_id")))
                } else {
                    coerce_str(f.get("fid").or_else(|| f.get("file_id")))
                };
                let name = coerce_str(f.get("n").or_else(|| f.get("file_name")));
                let size = if is_dir {
                    0
                } else {
                    coerce_i64(f.get("s").or_else(|| f.get("file_size")))
                        .filter(|n| *n >= 0)
                        .unwrap_or(0) as u64
                };
                let updated_at = coerce_i64(f.get("t").or_else(|| f.get("update_time")))
                    .map(|s| if s > 1_000_000_000_000 { s } else { s * 1000 });
                let pick_code = coerce_str(f.get("pc").or_else(|| f.get("pick_code")));
                let sha1 = coerce_str(f.get("sha").or_else(|| f.get("sha1")));
                files.push(Entry {
                    fid,
                    name,
                    size,
                    is_dir,
                    updated_at,
                    etag: None,
                    s3_key_flag: None,
                    file_type: None,
                    extra: if !pick_code.is_empty() || !sha1.is_empty() {
                        Some(json!({ "pick_code": pick_code, "sha1": sha1 }))
                    } else {
                        None
                    },
                });
            }
            offset += list.len() as i64;
            if list.is_empty() || offset >= count {
                break;
            }
        }
        Ok(files)
    }

    /// 对齐 115driver DownloadByShareCodeWithUA：m115 加密 POST app/share/downurl
    async fn fetch_share_url_m115(&self, file_id: &str, ua: &str) -> Result<String, String> {
        let key = random_key();
        let params = json!({
            "share_code": self.share_code,
            "receive_code": self.receive_code,
            "file_id": file_id,
        })
        .to_string();
        let encoded = m115_encode(params.as_bytes(), &key);
        let url = format!("{API_SHARE_DOWN}?t={}", unix_secs());
        let mut req = self
            .http
            .request(Method::POST, &url)
            .header("User-Agent", ua)
            .form(&[("data", encoded)]);
        let c = self.cookie();
        if !c.is_empty() {
            req = req.header("Cookie", c);
        }
        let resp = req.send().await.map_err(|e| format!("请求失败: {e}"))?;
        let v: Value = resp
            .json()
            .await
            .map_err(|e| format!("响应解析失败: {e}"))?;
        Self::check_state(&v)?;
        let enc = match v.get("data") {
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            Some(other) => {
                // 少数情况下 data 直接是明文对象
                return extract_share_url(other)
                    .ok_or_else(|| "115 分享未返回下载直链".to_string());
            }
            None => return Err("115 分享取链响应缺少 data".into()),
        };
        let raw = m115_decode(&enc, &key)?;
        let dv: Value = serde_json::from_slice(&raw)
            .map_err(|e| format!("115 分享直链解密结果解析失败: {e}"))?;
        extract_share_url(&dv).ok_or_else(|| "115 分享未返回下载直链".to_string())
    }

    /// 旧版明文 GET 接口（回退用，未确认是否仍可用）
    async fn fetch_share_url_plain(&self, file_id: &str, ua: &str) -> Result<String, String> {
        let resp = self
            .request(
                Method::GET,
                API_SHARE_DOWN,
                &[
                    ("share_code", self.share_code.clone()),
                    ("receive_code", self.receive_code.clone()),
                    ("file_id", file_id.to_string()),
                ],
                ua,
            )
            .await?;
        resp.get("data")
            .and_then(extract_share_url)
            .ok_or_else(|| "115 分享未返回下载直链".to_string())
    }

    /// 对齐 Go Link：WaitLimit -> DownloadByShareCodeWithUA(ua, ...) -> Header 只带同一个 UA
    pub async fn download(&self, e: &Entry) -> Result<DownloadInfo, String> {
        if e.is_dir {
            return Err("目录无法下载".into());
        }
        self.limiter.wait().await;
        let ua = self.link_ua();
        let url = match self.fetch_share_url_m115(&e.fid, &ua).await {
            Ok(u) => u,
            Err(m115_err) => match self.fetch_share_url_plain(&e.fid, &ua).await {
                Ok(u) => u,
                Err(plain_err) => {
                    return Err(format!(
                        "115 分享取链失败: {m115_err}（明文接口回退: {plain_err}）"
                    ))
                }
            },
        };
        if url.is_empty() {
            return Err("115 分享未返回下载直链".into());
        }
        // 115 CDN 按取链 UA 校验，浏览器直连会用自己的 UA，故仍走后端代理并带同一 UA
        Ok(DownloadInfo {
            url,
            headers: vec![("User-Agent".into(), ua)],
            proxy: true,
            local_path: None,
            ..Default::default()
        })
    }

    pub async fn mkdir(&self, _p: &str, _n: &str) -> Result<(), String> {
        Err("115 分享为只读驱动，不支持此操作".into())
    }
    pub async fn rename(&self, _p: &str, _e: &Entry, _n: &str) -> Result<(), String> {
        Err("115 分享为只读驱动，不支持此操作".into())
    }
    pub async fn move_entry(&self, _p: &str, _e: &Entry, _d: &str) -> Result<(), String> {
        Err("115 分享为只读驱动，不支持此操作".into())
    }
    pub async fn copy(&self, _p: &str, _e: &Entry, _d: &str) -> Result<(), String> {
        Err("115 分享为只读驱动，不支持此操作".into())
    }
    pub async fn remove(&self, _p: &str, _e: &Entry) -> Result<(), String> {
        Err("115 分享为只读驱动，不支持此操作".into())
    }
    pub async fn put(&self, _d: &str, _input: super::PutInput) -> Result<(), String> {
        Err("115 分享为只读驱动，不支持此操作".into())
    }
}

/// 从直链响应中提取 url：兼容 {url:{url}} / {url:"..."} / {<fid>:{url:{url}}}
fn extract_share_url(d: &Value) -> Option<String> {
    let direct = d
        .pointer("/url/url")
        .and_then(|x| x.as_str())
        .or_else(|| d.get("url").and_then(|x| x.as_str()))
        .filter(|s| !s.is_empty());
    if let Some(u) = direct {
        return Some(u.to_string());
    }
    if let Some(obj) = d.as_object() {
        for v in obj.values() {
            if let Some(u) = v
                .pointer("/url/url")
                .and_then(|x| x.as_str())
                .or_else(|| v.get("url").and_then(|x| x.as_str()))
                .filter(|s| !s.is_empty())
            {
                return Some(u.to_string());
            }
        }
    }
    None
}

fn coerce_str(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// Value 转 i64（兼容数字 / 数字字符串）
fn coerce_i64(v: Option<&Value>) -> Option<i64> {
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
