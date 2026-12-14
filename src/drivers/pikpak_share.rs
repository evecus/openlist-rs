//! PikPak 分享驱动（对齐 Go 4.2.10 drivers/pikpak_share，只读）
//!
//! - 凭据：share_id + 可选 share_pwd；platform = android/web/pc
//! - 初始化：刷新 captcha_token，有密码时 GET /drive/v1/share 换 pass_code_token
//! - 请求：错误码 9（captcha 过期）自动刷新 captcha 后重试；10 视为限流
//! - 列表：GET /drive/v1/share/detail
//! - 下载：GET /drive/v1/share/file_info → web_content_link / medias
//! - device_id：配置为空时按 MD5(share_id + share_pwd) 确定性派生（Go 用 +time.Now() 后持久化；
//!   这里不依赖持久化也能保持稳定）；若通过 `with_store` 注入了 Store，则同时回写到配置

use super::{DownloadInfo, PutInput};
use crate::config::{Credential, Entry, Store};
use reqwest::Client;
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use std::sync::{Arc, Mutex};

const DRIVE_API: &str = "https://api-drive.mypikpak.net";
const USER_API: &str = "https://user.mypikpak.net";

const WEB_CLIENT_ID: &str = "YUMx5nI8ZU8Ap8pm";
const WEB_CLIENT_VERSION: &str = "2.0.0";
const WEB_PACKAGE: &str = "mypikpak.com";
const WEB_ALGORITHMS: [&str; 15] = [
    "C9qPpZLN8ucRTaTiUMWYS9cQvWOE",
    "+r6CQVxjzJV6LCV",
    "F",
    "pFJRC",
    "9WXYIDGrwTCz2OiVlgZa90qpECPD6olt",
    "/750aCr4lm/Sly/c",
    "RB+DT/gZCrbV",
    "",
    "CyLsf7hdkIRxRm215hl",
    "7xHvLi2tOYP0Y92b",
    "ZGTXXxu8E/MIWaEDB+Sm/",
    "1UI3",
    "E7fP5Pfijd+7K+t6Tg/NhuLq0eEUVChpJSkrKxpO",
    "ihtqpG6FMt65+Xk+tWUH2",
    "NhXXU9rg4XXdzo7u5o",
];

const ANDROID_CLIENT_ID: &str = "YNxT9w7GMdWvEOKa";
const ANDROID_CLIENT_VERSION: &str = "1.53.2";
const ANDROID_PACKAGE: &str = "com.pikcloud.pikpak";
const ANDROID_SDK_VERSION: &str = "2.0.6.206003";
const ANDROID_ALGORITHMS: [&str; 8] = [
    "SOP04dGzk0TNO7t7t9ekDbAmx+eq0OI1ovEx",
    "nVBjhYiND4hZ2NCGyV5beamIr7k6ifAsAbl",
    "Ddjpt5B/Cit6EDq2a6cXgxY9lkEIOw4yC1GDF28KrA",
    "VVCogcmSNIVvgV6U+AochorydiSymi68YVNGiz",
    "u5ujk5sM62gpJOsB/1Gu/zsfgfZO",
    "dXYIiBOAHZgzSruaQ2Nhrqc2im",
    "z5jUTBSIpBN9g4qSJGlidNAutX6",
    "KJE2oveZ34du/g1tiimm",
];

const PC_CLIENT_ID: &str = "YvtoWO6GNHiuCl7x";
const PC_CLIENT_VERSION: &str = "undefined";
const PC_PACKAGE: &str = "mypikpak.com";
const PC_ALGORITHMS: [&str; 10] = [
    "KHBJ07an7ROXDoK7Db",
    "G6n399rSWkl7WcQmw5rpQInurc1DkLmLJqE",
    "JZD1A3M4x+jBFN62hkr7VDhkkZxb9g3rWqRZqFAAb",
    "fQnw/AmSlbbI91Ik15gpddGgyU7U",
    "/Dv9JdPYSj3sHiWjouR95NTQff",
    "yGx2zuTjbWENZqecNI+edrQgqmZKP",
    "ljrbSzdHLwbqcRn",
    "lSHAsqCkGDGxQqqwrVu",
    "TsWXI81fD1",
    "vk7hBjawK/rOSrSWajtbMk95nfgf3",
];

const WEB_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/117.0.0.0 Safari/537.36";
const PC_USER_AGENT: &str = "MainWindow Mozilla/5.0 (Windows NT 10.0; WOW64) AppleWebKit/537.36 (KHTML, like Gecko) PikPak/2.6.11.4955 Chrome/100.0.4896.160 Electron/18.3.15 Safari/537.36";

fn md5_hex(s: &str) -> String {
    let mut h = md5::Md5::new();
    h.update(s.as_bytes());
    hex::encode(h.finalize())
}

fn sha1_hex(s: &str) -> String {
    let mut h = Sha1::new();
    h.update(s.as_bytes());
    hex::encode(h.finalize())
}

struct PlatformCfg {
    client_id: &'static str,
    client_version: &'static str,
    package_name: &'static str,
    algorithms: &'static [&'static str],
}

fn platform_cfg(platform: &str) -> PlatformCfg {
    match platform {
        "android" => PlatformCfg {
            client_id: ANDROID_CLIENT_ID,
            client_version: ANDROID_CLIENT_VERSION,
            package_name: ANDROID_PACKAGE,
            algorithms: &ANDROID_ALGORITHMS,
        },
        "pc" => PlatformCfg {
            client_id: PC_CLIENT_ID,
            client_version: PC_CLIENT_VERSION,
            package_name: PC_PACKAGE,
            algorithms: &PC_ALGORITHMS,
        },
        _ => PlatformCfg {
            client_id: WEB_CLIENT_ID,
            client_version: WEB_CLIENT_VERSION,
            package_name: WEB_PACKAGE,
            algorithms: &WEB_ALGORITHMS,
        },
    }
}

/// Go generateDeviceSign
fn generate_device_sign(device_id: &str, package_name: &str) -> String {
    let sha = sha1_hex(&format!("{device_id}{package_name}1appkey"));
    let m = md5_hex(&sha);
    format!("div101.{device_id}{m}")
}

/// Go BuildCustomUserAgent
fn build_custom_user_agent(
    device_id: &str,
    client_id: &str,
    app_name: &str,
    sdk_version: &str,
    client_version: &str,
    package_name: &str,
    user_id: &str,
) -> String {
    let device_sign = generate_device_sign(device_id, package_name);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mut s = String::new();
    s.push_str(&format!("ANDROID-{app_name}/{client_version} "));
    s.push_str("protocolVersion/200 ");
    s.push_str("accesstype/ ");
    s.push_str(&format!("clientid/{client_id} "));
    s.push_str(&format!("clientversion/{client_version} "));
    s.push_str("action_type/ ");
    s.push_str("networktype/WIFI ");
    s.push_str("sessionid/ ");
    s.push_str(&format!("deviceid/{device_id} "));
    s.push_str("providername/NONE ");
    s.push_str(&format!("devicesign/{device_sign} "));
    s.push_str("refresh_token/ ");
    s.push_str(&format!("sdkversion/{sdk_version} "));
    s.push_str(&format!("datetime/{now_ms} "));
    s.push_str(&format!("usrno/{user_id} "));
    s.push_str(&format!("appname/android-{app_name} "));
    s.push_str("session_origin/ ");
    s.push_str("grant_type/ ");
    s.push_str("appid/ ");
    s.push_str("clientip/ ");
    s.push_str("devicename/Xiaomi_M2004j7ac ");
    s.push_str("osversion/13 ");
    s.push_str("platformversion/10 ");
    s.push_str("accessmode/ ");
    s.push_str("devicemodel/M2004J7AC ");
    s
}

/// Go GetAction：METHOD:/path（去掉 host、query、fragment）
fn get_action(method: &str, url: &str) -> String {
    let rest = match url.find("://") {
        Some(i) => &url[i + 3..],
        None => url,
    };
    let path = match rest.find('/') {
        Some(i) => &rest[i..],
        None => "",
    };
    let end = path.find(['?', '#']).unwrap_or(path.len());
    let path = path[..end].trim_end_matches('/');
    format!("{method}:{path}")
}

fn err_text(v: &Value, text: &str) -> String {
    v.get("error_description")
        .and_then(|e| e.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| v.get("error").and_then(|e| e.as_str()))
        .map(|s| s.to_string())
        .unwrap_or_else(|| truncate(text, 300))
}

/// 按字符边界截断（避免中文 panic）
fn truncate(s: &str, n: usize) -> String {
    if s.len() <= n {
        return s.to_string();
    }
    let mut end = n;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

pub struct PikPakShare {
    share_id: String,
    share_pwd: String,
    platform: String,
    device_id: String,
    /// device_id 是否由本驱动派生（配置为空）
    device_id_derived: bool,
    use_transcoding: bool,
    root_folder_id: String,
    user_agent: String,
    http: Client,
    captcha_token: Mutex<String>,
    pass_code_token: Mutex<String>,
    /// 可选：用于回写 device_id（account_id, store）
    store: Option<(String, Arc<Store>)>,
}

impl PikPakShare {
    pub fn new(
        share_id: String,
        share_pwd: String,
        platform: String,
        device_id: String,
        use_transcoding: bool,
    ) -> Self {
        let p = platform.trim().to_ascii_lowercase();
        let platform = match p.as_str() {
            "android" | "pc" | "web" => p,
            _ => "web".to_string(),
        };
        // Go 默认 MD5(ShareId+SharePwd+time) 并持久化；这里没有 store 句柄时
        // 用确定性派生 MD5(share_id+share_pwd)，保证重启后 device_id 不变
        let (device_id, device_id_derived) = if device_id.trim().is_empty() {
            (md5_hex(&format!("{}{}", share_id.trim(), share_pwd)), true)
        } else {
            (device_id.trim().to_string(), false)
        };
        let user_agent = match platform.as_str() {
            "android" => build_custom_user_agent(
                &device_id,
                ANDROID_CLIENT_ID,
                ANDROID_PACKAGE,
                ANDROID_SDK_VERSION,
                ANDROID_CLIENT_VERSION,
                ANDROID_PACKAGE,
                "",
            ),
            "pc" => PC_USER_AGENT.to_string(),
            _ => WEB_USER_AGENT.to_string(),
        };
        PikPakShare {
            share_id: share_id.trim().to_string(),
            share_pwd,
            platform,
            device_id,
            device_id_derived,
            use_transcoding,
            root_folder_id: String::new(),
            user_agent,
            http: Client::new(),
            captcha_token: Mutex::new(String::new()),
            pass_code_token: Mutex::new(String::new()),
            store: None,
        }
    }

    /// builder：注入 Store 以回写派生出的 device_id（对齐 Go op.MustSaveDriverStorage）
    #[allow(dead_code)]
    pub fn with_store(mut self, account_id: &str, store: Arc<Store>) -> Self {
        self.store = Some((account_id.to_string(), store));
        self
    }

    /// builder：根目录 ID（Go driver.RootID），默认 ""
    #[allow(dead_code)]
    pub fn with_root_id(mut self, root_folder_id: String) -> Self {
        self.root_folder_id = root_folder_id.trim().to_string();
        self
    }

    fn persist_device_id(&self) {
        if !self.device_id_derived {
            return;
        }
        if let Some((id, store)) = &self.store {
            let d = self.device_id.clone();
            store.update_credential(id, |c| {
                if let Credential::PikPakShare { device_id, .. } = c {
                    if device_id.trim().is_empty() {
                        *device_id = d;
                    }
                }
            });
        }
    }

    fn captcha_sign(&self) -> (String, String) {
        let cfg = platform_cfg(&self.platform);
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
            .to_string();
        let mut str_ = format!(
            "{}{}{}{}{}",
            cfg.client_id, cfg.client_version, cfg.package_name, self.device_id, timestamp
        );
        for algo in cfg.algorithms {
            str_ = md5_hex(&format!("{str_}{algo}"));
        }
        (timestamp, format!("1.{str_}"))
    }

    /// Go RefreshCaptchaToken(action, "")：POST /v1/shield/captcha/init
    async fn refresh_captcha(&self, action: &str) -> Result<(), String> {
        let cfg = platform_cfg(&self.platform);
        let (timestamp, captcha_sign) = self.captcha_sign();
        let captcha = self.captcha_token.lock().unwrap().clone();
        let body = json!({
            "action": action,
            "captcha_token": captcha,
            "client_id": cfg.client_id,
            "device_id": self.device_id,
            "meta": {
                "client_version": cfg.client_version,
                "package_name": cfg.package_name,
                "user_id": "",
                "timestamp": timestamp,
                "captcha_sign": captcha_sign,
            }
        });
        let resp = self
            .http
            .post(format!("{USER_API}/v1/shield/captcha/init"))
            .header("User-Agent", self.user_agent.as_str())
            .header("X-Client-ID", cfg.client_id)
            .header("X-Device-ID", self.device_id.as_str())
            .header("X-Captcha-Token", captcha)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("PikPakShare captcha: {e}"))?;
        let text = resp.text().await.unwrap_or_default();
        let v: Value = serde_json::from_str(&text).unwrap_or(json!({}));
        let code = v.get("error_code").and_then(|c| c.as_i64()).unwrap_or(0);
        if code != 0 {
            return Err(format!("PikPakShare captcha 失败: {}", err_text(&v, &text)));
        }
        let token = v
            .get("captcha_token")
            .and_then(|t| t.as_str())
            .unwrap_or("")
            .to_string();
        if token.is_empty() {
            return Err(format!("PikPakShare 无 captcha_token: {}", truncate(&text, 300)));
        }
        *self.captcha_token.lock().unwrap() = token;
        Ok(())
    }

    /// Go getSharePassToken：GET /drive/v1/share?share_id&pass_code&thumbnail_size&limit
    async fn get_pass_token(&self) -> Result<(), String> {
        if self.share_pwd.is_empty() {
            return Ok(());
        }
        let url = format!(
            "{DRIVE_API}/drive/v1/share?share_id={}&pass_code={}&thumbnail_size=SIZE_LARGE&limit=100",
            urlencoding_encode(&self.share_id),
            urlencoding_encode(&self.share_pwd),
        );
        let v = self.request("GET", &url, None).await?;
        let token = v
            .get("pass_code_token")
            .and_then(|t| t.as_str())
            .unwrap_or("")
            .to_string();
        *self.pass_code_token.lock().unwrap() = token;
        Ok(())
    }

    /// 对齐 Go request：错误码 9 刷新 captcha 后重试（最多 3 次），10 为限流
    async fn request(&self, method: &str, url: &str, body: Option<Value>) -> Result<Value, String> {
        let cfg = platform_cfg(&self.platform);
        let mut last_err = String::new();
        for _attempt in 0..3 {
            let captcha = self.captcha_token.lock().unwrap().clone();
            let mut req = match method {
                "POST" => self.http.post(url),
                _ => self.http.get(url),
            };
            req = req
                .header("User-Agent", self.user_agent.as_str())
                .header("X-Client-ID", cfg.client_id)
                .header("X-Device-ID", self.device_id.as_str())
                .header("X-Captcha-Token", captcha);
            if let Some(ref b) = body {
                req = req.json(b);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| format!("PikPakShare 请求失败: {e}"))?;
            let status = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            let v: Value = serde_json::from_str(&text).unwrap_or(json!({}));
            let err_code = v.get("error_code").and_then(|c| c.as_i64()).unwrap_or(0);
            match err_code {
                0 => {
                    if !(200..300).contains(&status) && !text.is_empty() {
                        return Err(format!(
                            "PikPakShare HTTP ({status}): {}",
                            truncate(&text, 300)
                        ));
                    }
                    return Ok(v);
                }
                9 => {
                    // captcha_token 过期：刷新后重试
                    self.refresh_captcha(&get_action(method, url)).await?;
                    last_err = err_text(&v, &text);
                    continue;
                }
                10 => {
                    let desc = v
                        .get("error_description")
                        .and_then(|e| e.as_str())
                        .unwrap_or("操作频繁");
                    return Err(format!("PikPakShare 操作频繁: {desc}"));
                }
                _ => return Err(format!("PikPakShare 错误: {}", err_text(&v, &text))),
            }
        }
        Err(format!("PikPakShare captcha 刷新后仍失败: {last_err}"))
    }

    /// 对齐 Go Init
    pub async fn validate(&self) -> Result<(), String> {
        if self.share_id.is_empty() {
            return Err("PikPakShare share_id 不能为空".into());
        }
        self.persist_device_id();
        let action = get_action("GET", &format!("{DRIVE_API}/drive/v1/share:batch_file_info"));
        self.refresh_captcha(&action).await?;
        self.get_pass_token().await?;
        let _ = self.list("").await?;
        Ok(())
    }

    fn resolve_id(&self, fid: &str) -> String {
        let fid = fid.trim();
        if fid.is_empty() || fid == "0" || fid == "/" {
            self.root_folder_id.clone()
        } else {
            fid.trim_start_matches('/').to_string()
        }
    }

    pub async fn list(&self, parent_fid: &str) -> Result<Vec<Entry>, String> {
        let parent = self.resolve_id(parent_fid);
        let mut out = Vec::new();
        let mut page_token = String::new();
        let mut pass_retried = false;
        loop {
            let pass = self.pass_code_token.lock().unwrap().clone();
            let mut url = format!(
                "{DRIVE_API}/drive/v1/share/detail?share_id={}&parent_id={}&thumbnail_size=SIZE_LARGE&with_audit=true&limit=100&filters=%7B%22phase%22%3A%7B%22eq%22%3A%22PHASE_TYPE_COMPLETE%22%7D%2C%22trashed%22%3A%7B%22eq%22%3Afalse%7D%7D&pass_code_token={}",
                urlencoding_encode(&self.share_id),
                urlencoding_encode(&parent),
                urlencoding_encode(&pass),
            );
            if !page_token.is_empty() {
                url.push_str(&format!("&page_token={}", urlencoding_encode(&page_token)));
            }
            let v = self.request("GET", &url, None).await?;
            let status = v
                .get("share_status")
                .and_then(|s| s.as_str())
                .unwrap_or("OK");
            if status == "PASS_CODE_EMPTY" || status == "PASS_CODE_ERROR" {
                // Go 会无限递归重试；这里只重取一次 pass token 并从头重列，避免死循环
                if pass_retried {
                    return Err(format!("PikPakShare 提取码无效: {status}"));
                }
                self.get_pass_token().await?;
                pass_retried = true;
                page_token.clear();
                out.clear();
                continue;
            }
            if status != "OK" && !status.is_empty() {
                let text = v
                    .get("share_status_text")
                    .and_then(|t| t.as_str())
                    .unwrap_or(status);
                return Err(format!("PikPakShare 状态: {text}"));
            }
            let files = v
                .get("files")
                .and_then(|f| f.as_array())
                .cloned()
                .unwrap_or_default();
            for f in files {
                let id = f.get("id").and_then(|i| i.as_str()).unwrap_or("").to_string();
                let name = f
                    .get("name")
                    .and_then(|n| n.as_str())
                    .unwrap_or("")
                    .to_string();
                let kind = f.get("kind").and_then(|k| k.as_str()).unwrap_or("");
                let is_dir = kind == "drive#folder" || kind.contains("folder");
                let size: u64 = f
                    .get("size")
                    .and_then(|s| {
                        s.as_str()
                            .and_then(|x| x.parse().ok())
                            .or_else(|| s.as_u64())
                    })
                    .unwrap_or(0);
                if id.is_empty() || name.is_empty() {
                    continue;
                }
                out.push(Entry {
                    fid: id,
                    name,
                    size: if is_dir { 0 } else { size },
                    is_dir,
                    updated_at: None,
                    etag: None,
                    s3_key_flag: None,
                    file_type: None,
                    extra: None,
                });
            }
            page_token = v
                .get("next_page_token")
                .and_then(|t| t.as_str())
                .unwrap_or("")
                .to_string();
            if page_token.is_empty() {
                break;
            }
        }
        Ok(out)
    }

    pub async fn download(&self, e: &Entry) -> Result<DownloadInfo, String> {
        if e.is_dir {
            return Err("目录无法下载".into());
        }
        let pass = self.pass_code_token.lock().unwrap().clone();
        let url = format!(
            "{DRIVE_API}/drive/v1/share/file_info?share_id={}&file_id={}&pass_code_token={}",
            urlencoding_encode(&self.share_id),
            urlencoding_encode(&e.fid),
            urlencoding_encode(&pass),
        );
        let v = self.request("GET", &url, None).await?;
        let info = v.get("file_info").unwrap_or(&v);
        let mut link = info
            .get("web_content_link")
            .and_then(|u| u.as_str())
            .unwrap_or("")
            .to_string();
        if link.is_empty() {
            if let Some(medias) = info.get("medias").and_then(|m| m.as_array()) {
                if self.use_transcoding && medias.len() > 1 {
                    link = medias[1]
                        .pointer("/link/url")
                        .and_then(|u| u.as_str())
                        .unwrap_or("")
                        .to_string();
                } else if let Some(first) = medias.first() {
                    link = first
                        .pointer("/link/url")
                        .and_then(|u| u.as_str())
                        .unwrap_or("")
                        .to_string();
                }
            }
        }
        if link.is_empty() {
            return Err("PikPakShare 未返回下载链接".into());
        }
        Ok(DownloadInfo {
            url: link,
            headers: vec![],
            proxy: false,
            local_path: None,
            ..Default::default()
        })
    }

    pub async fn mkdir(&self, _: &str, _: &str) -> Result<(), String> {
        Err("PikPak 分享为只读驱动，不支持此操作".into())
    }
    pub async fn rename(&self, _: &str, _: &Entry, _: &str) -> Result<(), String> {
        Err("PikPak 分享为只读驱动，不支持此操作".into())
    }
    pub async fn move_entry(&self, _: &str, _: &Entry, _: &str) -> Result<(), String> {
        Err("PikPak 分享为只读驱动，不支持此操作".into())
    }
    pub async fn copy(&self, _: &str, _: &Entry, _: &str) -> Result<(), String> {
        Err("PikPak 分享为只读驱动，不支持此操作".into())
    }
    pub async fn remove(&self, _: &str, _: &Entry) -> Result<(), String> {
        Err("PikPak 分享为只读驱动，不支持此操作".into())
    }
    pub async fn put(&self, _: &str, _: PutInput) -> Result<(), String> {
        Err("PikPak 分享为只读驱动，不支持此操作".into())
    }
}

fn urlencoding_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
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
