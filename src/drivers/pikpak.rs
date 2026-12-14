//! PikPak 驱动（对齐 Go 4.2.10 drivers/pikpak）
//!
//! - 平台：web / android / pc（各自的 client_id / client_secret / client_version / algorithms）
//! - 授权：refresh_token 优先；错误码 4126 时用 username/password 登录；登录前先走
//!   `/v1/shield/captcha/init` 拿 captcha_token（captcha_sign = 多轮 MD5，前缀 `1.`）
//! - 请求重试：4122/4121/16 刷新 access_token；9 刷新 captcha_token；10 视为限流
//! - 列表：drive/v1/files?parent_id=
//! - 下载：文件详情 web_content_link / medias（disable_media_link 控制）
//! - 写：建目录、重命名、移动、复制、删除（回收站）、上传（GCID + OSS PutObject / 分片上传）
//! - 备用：space_info（/drive/v1/about）、离线下载（UPLOAD_TYPE_URL / drive/v1/tasks）

use super::{DownloadInfo, PutInput};
use crate::config::{Credential, Entry, Store};
use base64::Engine;
use futures_util::{StreamExt, TryStreamExt};
use hmac::{Hmac, Mac};
use reqwest::Client;
use serde_json::{json, Map, Value};
use sha1::{Digest, Sha1};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

const USER_API: &str = "https://user.mypikpak.net";
const DRIVE_API: &str = "https://api-drive.mypikpak.net";
/// Go GetDetails 使用的是 .com 域名
const DRIVE_API_COM: &str = "https://api-drive.mypikpak.com";

const OSS_USER_AGENT: &str =
    "aliyun-sdk-android/2.9.13(Linux/Android 14/M2004j7ac;UKQ1.231108.001)";
const OSS_THREADS: usize = 10;
const MB: u64 = 1024 * 1024;
const GB: u64 = 1024 * MB;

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

const ANDROID_CLIENT_ID: &str = "YNxT9w7GMdWvEOKa";
const ANDROID_CLIENT_SECRET: &str = "dbw2OtmVEeuUvIptb1Coyg";
const ANDROID_CLIENT_VERSION: &str = "1.53.2";
const ANDROID_PACKAGE_NAME: &str = "com.pikcloud.pikpak";
const ANDROID_SDK_VERSION: &str = "2.0.6.206003";
const WEB_CLIENT_ID: &str = "YUMx5nI8ZU8Ap8pm";
const WEB_CLIENT_SECRET: &str = "dbw2OtmVEeuUvIptb1Coyg";
const WEB_CLIENT_VERSION: &str = "2.0.0";
const WEB_PACKAGE_NAME: &str = "mypikpak.com";
const PC_CLIENT_ID: &str = "YvtoWO6GNHiuCl7x";
const PC_CLIENT_SECRET: &str = "1NIH5R1IEe2pAxZE3hv3uA";
const PC_CLIENT_VERSION: &str = "undefined"; // 2.6.11.4955
const PC_PACKAGE_NAME: &str = "mypikpak.com";

const WEB_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/117.0.0.0 Safari/537.36";
const PC_USER_AGENT: &str = "MainWindow Mozilla/5.0 (Windows NT 10.0; WOW64) AppleWebKit/537.36 (KHTML, like Gecko) PikPak/2.6.11.4955 Chrome/100.0.4896.160 Electron/18.3.15 Safari/537.36";

struct PlatformCfg {
    client_id: &'static str,
    client_secret: &'static str,
    client_version: &'static str,
    package_name: &'static str,
    algorithms: &'static [&'static str],
}

fn platform_cfg(platform: &str) -> PlatformCfg {
    match platform {
        "android" => PlatformCfg {
            client_id: ANDROID_CLIENT_ID,
            client_secret: ANDROID_CLIENT_SECRET,
            client_version: ANDROID_CLIENT_VERSION,
            package_name: ANDROID_PACKAGE_NAME,
            algorithms: &ANDROID_ALGORITHMS,
        },
        "pc" => PlatformCfg {
            client_id: PC_CLIENT_ID,
            client_secret: PC_CLIENT_SECRET,
            client_version: PC_CLIENT_VERSION,
            package_name: PC_PACKAGE_NAME,
            algorithms: &PC_ALGORITHMS,
        },
        _ => PlatformCfg {
            client_id: WEB_CLIENT_ID,
            client_secret: WEB_CLIENT_SECRET,
            client_version: WEB_CLIENT_VERSION,
            package_name: WEB_PACKAGE_NAME,
            algorithms: &WEB_ALGORITHMS,
        },
    }
}

/// 额外配置项（对齐 Go Addition 中 Rust Credential 尚未包含的字段）
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct PikPakOptions {
    /// android / web / pc，默认 web
    pub platform: String,
    /// 根目录 ID（Go driver.RootID），默认 ""（网盘根）
    pub root_folder_id: String,
    /// 初始 captcha_token（仅在没有 refresh_token 时使用，对齐 Go）
    pub captcha_token: String,
    /// 默认 true：不使用 medias 转码/缓存链接
    pub disable_media_link: bool,
    /// 忽略 captcha 返回的人机验证 URL
    pub skip_verification: bool,
}

impl Default for PikPakOptions {
    fn default() -> Self {
        PikPakOptions {
            platform: "web".into(),
            root_folder_id: String::new(),
            captcha_token: String::new(),
            disable_media_link: true,
            skip_verification: false,
        }
    }
}

pub struct PikPak {
    account_id: String,
    http: Client,
    username: String,
    password: String,
    platform: String,
    root_folder_id: String,
    disable_media_link: bool,
    skip_verification: bool,
    init_captcha_token: String,
    refresh_token: Mutex<String>,
    access_token: Mutex<String>,
    device_id: Mutex<String>,
    captcha_token: Mutex<String>,
    user_id: Mutex<String>,
    user_agent: Mutex<String>,
    store: Arc<Store>,
}

impl PikPak {
    pub fn new(
        account_id: &str,
        username: String,
        password: String,
        refresh_token: String,
        access_token: String,
        device_id: String,
        store: Arc<Store>,
    ) -> Self {
        // Go：默认 DeviceID = MD5(username+password)；都为空时退回随机值，避免所有账号共用同一 ID
        let device_id = if !device_id.trim().is_empty() {
            device_id.trim().to_string()
        } else if username.is_empty() && password.is_empty() {
            Uuid::new_v4().to_string().replace('-', "")
        } else {
            md5_hex(&format!("{username}{password}"))
        };
        let d = PikPak {
            account_id: account_id.to_string(),
            http: Client::new(),
            username,
            password,
            platform: "web".into(),
            root_folder_id: String::new(),
            disable_media_link: true,
            skip_verification: false,
            init_captcha_token: String::new(),
            refresh_token: Mutex::new(refresh_token),
            access_token: Mutex::new(access_token),
            device_id: Mutex::new(device_id),
            captcha_token: Mutex::new(String::new()),
            user_id: Mutex::new(String::new()),
            user_agent: Mutex::new(String::new()),
            store,
        };
        d.update_user_agent("");
        d
    }

    /// builder：设置 platform / root_folder_id / captcha_token / disable_media_link / skip_verification
    #[allow(dead_code)]
    pub fn with_options(mut self, opts: PikPakOptions) -> Self {
        let p = opts.platform.trim().to_ascii_lowercase();
        self.platform = match p.as_str() {
            "android" | "pc" | "web" => p,
            _ => "web".into(),
        };
        self.root_folder_id = opts.root_folder_id.trim().to_string();
        self.init_captcha_token = opts.captcha_token.trim().to_string();
        self.disable_media_link = opts.disable_media_link;
        self.skip_verification = opts.skip_verification;
        self.update_user_agent("");
        self
    }

    /// 对齐 Go Init 中的 UserAgent 设置（android 的 deviceID 参数用 MD5(username+password)，与 Go 一致）
    fn update_user_agent(&self, user_id: &str) {
        let ua = match self.platform.as_str() {
            "android" => build_custom_user_agent(
                &md5_hex(&format!("{}{}", self.username, self.password)),
                ANDROID_CLIENT_ID,
                ANDROID_PACKAGE_NAME,
                ANDROID_SDK_VERSION,
                ANDROID_CLIENT_VERSION,
                ANDROID_PACKAGE_NAME,
                user_id,
            ),
            "pc" => PC_USER_AGENT.to_string(),
            _ => WEB_USER_AGENT.to_string(),
        };
        *self.user_agent.lock().unwrap() = ua;
    }

    fn save_tokens(&self, refresh: &str, access: &str) {
        *self.refresh_token.lock().unwrap() = refresh.to_string();
        *self.access_token.lock().unwrap() = access.to_string();
        let id = self.account_id.clone();
        let r = refresh.to_string();
        let a = access.to_string();
        let d = self.device_id.lock().unwrap().clone();
        self.store.update_credential(&id, |c| {
            if let Credential::PikPak {
                refresh_token,
                access_token,
                device_id,
                ..
            } = c
            {
                *refresh_token = r;
                *access_token = a;
                *device_id = d;
            }
        });
    }

    /// 对齐 Go Init：DeviceID 为空时回写默认值
    fn persist_device_id(&self) {
        let id = self.account_id.clone();
        let d = self.device_id.lock().unwrap().clone();
        self.store.update_credential(&id, |c| {
            if let Credential::PikPak { device_id, .. } = c {
                if device_id.trim().is_empty() {
                    *device_id = d;
                }
            }
        });
    }

    /// Go Common.GetCaptchaSign
    fn captcha_sign(&self) -> (String, String) {
        let cfg = platform_cfg(&self.platform);
        let device = self.device_id.lock().unwrap().clone();
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
            .to_string();
        let mut s = format!(
            "{}{}{}{}{}",
            cfg.client_id, cfg.client_version, cfg.package_name, device, timestamp
        );
        for algo in cfg.algorithms {
            s = md5_hex(&format!("{s}{algo}"));
        }
        (timestamp, format!("1.{s}"))
    }

    /// Go RefreshCaptchaTokenAtLogin（登录后）
    async fn refresh_captcha_at_login(&self, action: &str, user_id: &str) -> Result<(), String> {
        let cfg = platform_cfg(&self.platform);
        let (timestamp, sign) = self.captcha_sign();
        let mut meta = Map::new();
        meta.insert("client_version".into(), json!(cfg.client_version));
        meta.insert("package_name".into(), json!(cfg.package_name));
        meta.insert("user_id".into(), json!(user_id));
        meta.insert("timestamp".into(), json!(timestamp));
        meta.insert("captcha_sign".into(), json!(sign));
        self.refresh_captcha_token(action, meta).await
    }

    /// Go RefreshCaptchaTokenInLogin（登录时）
    async fn refresh_captcha_in_login(&self, action: &str, username: &str) -> Result<(), String> {
        let cfg = platform_cfg(&self.platform);
        let mut meta = Map::new();
        let is_email = regex::Regex::new(
            r"[0-9A-Za-z_]+([-+.][0-9A-Za-z_]+)*@[0-9A-Za-z_]+([-.][0-9A-Za-z_]+)*\.[0-9A-Za-z_]+([-.][0-9A-Za-z_]+)*",
        )
        .map(|r| r.is_match(username))
        .unwrap_or(false);
        if is_email {
            meta.insert("email".into(), json!(username));
        } else if username.len() >= 11 && username.len() <= 18 {
            meta.insert("phone_number".into(), json!(username));
        } else {
            meta.insert("username".into(), json!(username));
        }
        let (timestamp, sign) = self.captcha_sign();
        meta.insert("client_version".into(), json!(cfg.client_version));
        meta.insert("package_name".into(), json!(cfg.package_name));
        meta.insert("timestamp".into(), json!(timestamp));
        meta.insert("captcha_sign".into(), json!(sign));
        self.refresh_captcha_token(action, meta).await
    }

    /// Go refreshCaptchaToken：POST /v1/shield/captcha/init
    async fn refresh_captcha_token(&self, action: &str, meta: Map<String, Value>) -> Result<(), String> {
        let cfg = platform_cfg(&self.platform);
        let device = self.device_id.lock().unwrap().clone();
        let captcha = self.captcha_token.lock().unwrap().clone();
        let access = self.access_token.lock().unwrap().clone();
        let ua = self.user_agent.lock().unwrap().clone();
        let body = json!({
            "action": action,
            "captcha_token": captcha,
            "client_id": cfg.client_id,
            "device_id": device,
            "meta": Value::Object(meta),
            "redirect_uri": "xlaccsdk01://xbase.cloud/callback?state=harbor",
        });
        let mut req = self
            .http
            .post(format!(
                "{USER_API}/v1/shield/captcha/init?client_id={}",
                cfg.client_id
            ))
            .header("User-Agent", ua)
            .header("X-Device-ID", device)
            .header("X-Captcha-Token", captcha);
        if !access.is_empty() {
            req = req.header("Authorization", format!("Bearer {access}"));
        }
        let resp = req
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("PikPak captcha 请求失败: {e}"))?;
        let text = resp.text().await.unwrap_or_default();
        let v: Value = serde_json::from_str(&text).unwrap_or(json!({}));
        let code = v.get("error_code").and_then(|c| c.as_i64()).unwrap_or(0);
        if code != 0 {
            return Err(format!("PikPak captcha 失败: {}", err_text(&v, &text)));
        }
        let url = v.get("url").and_then(|u| u.as_str()).unwrap_or("");
        if !url.is_empty() && !self.skip_verification {
            return Err(format!(
                "need verify: <a target=\"_blank\" href=\"{url}\">Click Here</a>"
            ));
        }
        let token = v
            .get("captcha_token")
            .and_then(|t| t.as_str())
            .unwrap_or("")
            .to_string();
        *self.captcha_token.lock().unwrap() = token;
        Ok(())
    }

    async fn login(&self) -> Result<(), String> {
        if self.username.trim().is_empty() || self.password.is_empty() {
            return Err("PikPak 需要 username/password 或有效 refresh_token".into());
        }
        // 清掉过期 access_token，避免 captcha 请求带上失效的 bearer（对齐 Go）
        *self.access_token.lock().unwrap() = String::new();
        let url = format!("{USER_API}/v1/auth/signin");
        self.refresh_captcha_in_login(&get_action("POST", &url), &self.username)
            .await?;
        let cfg = platform_cfg(&self.platform);
        let captcha = self.captcha_token.lock().unwrap().clone();
        let ua = self.user_agent.lock().unwrap().clone();
        let resp = self
            .http
            .post(format!("{url}?client_id={}", cfg.client_id))
            .header("User-Agent", ua)
            .json(&json!({
                "captcha_token": captcha,
                "client_id": cfg.client_id,
                "client_secret": cfg.client_secret,
                "username": self.username,
                "password": self.password,
            }))
            .send()
            .await
            .map_err(|e| format!("PikPak 登录失败: {e}"))?;
        let text = resp.text().await.unwrap_or_default();
        let v: Value = serde_json::from_str(&text).unwrap_or(json!({}));
        let code = v.get("error_code").and_then(|c| c.as_i64()).unwrap_or(0);
        if code != 0 {
            return Err(format!("PikPak 登录失败: {}", err_text(&v, &text)));
        }
        let access = v.get("access_token").and_then(|x| x.as_str()).unwrap_or("");
        let refresh = v.get("refresh_token").and_then(|x| x.as_str()).unwrap_or("");
        if access.is_empty() || refresh.is_empty() {
            return Err(format!(
                "PikPak 登录失败: 服务器返回空 token: {}",
                truncate(&text, 300)
            ));
        }
        if let Some(sub) = v.get("sub").and_then(|s| s.as_str()) {
            *self.user_id.lock().unwrap() = sub.to_string();
        }
        self.save_tokens(refresh, access);
        Ok(())
    }

    async fn refresh(&self) -> Result<(), String> {
        let rt = self.refresh_token.lock().unwrap().clone();
        if rt.is_empty() {
            return self.login().await;
        }
        let cfg = platform_cfg(&self.platform);
        let url = format!("{USER_API}/v1/auth/token?client_id={}", cfg.client_id);
        let resp = self
            .http
            .post(&url)
            .json(&json!({
                "client_id": cfg.client_id,
                "client_secret": cfg.client_secret,
                "grant_type": "refresh_token",
                "refresh_token": rt,
            }))
            .send()
            .await
            .map_err(|e| format!("PikPak 刷新 token 失败: {e}"))?;
        let text = resp.text().await.unwrap_or_default();
        let v: Value = serde_json::from_str(&text).unwrap_or(json!({}));
        let err_code = v.get("error_code").and_then(|c| c.as_i64()).unwrap_or(0);
        if err_code != 0 {
            // Go：仅 4126（refresh_token 失效）才回退到账号密码登录
            if err_code == 4126 {
                if self.username.trim().is_empty() || self.password.is_empty() {
                    return Err("PikPak refresh_token 已失效，请重新提供 refresh_token".into());
                }
                return self.login().await;
            }
            return Err(format!("PikPak 刷新 token 失败: {}", err_text(&v, &text)));
        }
        let access = v.get("access_token").and_then(|x| x.as_str()).unwrap_or("");
        let refresh = v.get("refresh_token").and_then(|x| x.as_str()).unwrap_or("");
        if access.is_empty() || refresh.is_empty() {
            return Err(format!(
                "PikPak 刷新失败: 服务器返回空 token: {}",
                truncate(&text, 300)
            ));
        }
        if let Some(sub) = v.get("sub").and_then(|s| s.as_str()) {
            *self.user_id.lock().unwrap() = sub.to_string();
        }
        self.save_tokens(refresh, access);
        Ok(())
    }

    async fn ensure_token(&self) -> Result<(), String> {
        let empty = self.access_token.lock().unwrap().is_empty();
        if empty {
            self.refresh().await?;
        }
        Ok(())
    }

    /// 对齐 Go request：带 UA / X-Device-ID / X-Captcha-Token / Authorization，按错误码重试
    async fn request(&self, method: &str, url: &str, body: Option<Value>) -> Result<Value, String> {
        self.ensure_token().await?;
        let is_auth_url = url.contains("/v1/auth/") || url.contains("/v1/shield/captcha/");
        let mut last_err = String::new();
        for _attempt in 0..3 {
            let token = self.access_token.lock().unwrap().clone();
            let device = self.device_id.lock().unwrap().clone();
            let captcha = self.captcha_token.lock().unwrap().clone();
            let ua = self.user_agent.lock().unwrap().clone();
            let m = reqwest::Method::from_bytes(method.as_bytes()).unwrap_or(reqwest::Method::GET);
            let mut req = self
                .http
                .request(m, url)
                .header("User-Agent", ua)
                .header("X-Device-ID", device)
                .header("X-Captcha-Token", captcha);
            if !token.is_empty() {
                req = req.header("Authorization", format!("Bearer {token}"));
            }
            if let Some(ref b) = body {
                req = req.json(b);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| format!("PikPak 请求失败: {e}"))?;
            let status = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            let v: Value = serde_json::from_str(&text).unwrap_or(json!({}));
            let err_code = v.get("error_code").and_then(|c| c.as_i64()).unwrap_or(0);
            match err_code {
                0 => {
                    if status == 401 && !is_auth_url {
                        self.refresh().await?;
                        last_err = "HTTP 401".into();
                        continue;
                    }
                    if !(200..300).contains(&status) && !text.is_empty() {
                        return Err(format!("PikPak HTTP ({status}): {}", truncate(&text, 300)));
                    }
                    return Ok(v);
                }
                4122 | 4121 | 16 => {
                    if is_auth_url {
                        return Err(format!("PikPak 错误: {}", err_text(&v, &text)));
                    }
                    // access_token 过期：刷新后重试
                    self.refresh().await?;
                    last_err = err_text(&v, &text);
                    continue;
                }
                9 => {
                    // captcha_token 过期：刷新后重试
                    if url.contains("/v1/shield/captcha/") {
                        return Err(format!("PikPak 错误: {}", err_text(&v, &text)));
                    }
                    let uid = self.user_id.lock().unwrap().clone();
                    self.refresh_captcha_at_login(&get_action(method, url), &uid)
                        .await?;
                    last_err = err_text(&v, &text);
                    continue;
                }
                10 => {
                    let desc = v
                        .get("error_description")
                        .and_then(|e| e.as_str())
                        .unwrap_or("操作频繁");
                    return Err(format!("PikPak 操作频繁: {desc}"));
                }
                _ => return Err(format!("PikPak 错误: {}", err_text(&v, &text))),
            }
        }
        Err(format!("PikPak 请求重试次数过多: {last_err}"))
    }

    /// 对齐 Go Init
    pub async fn validate(&self) -> Result<(), String> {
        self.persist_device_id();
        let has_rt = !self.refresh_token.lock().unwrap().is_empty();
        if !self.init_captcha_token.is_empty() && !has_rt {
            *self.captcha_token.lock().unwrap() = self.init_captcha_token.clone();
        }
        if has_rt {
            self.refresh().await?;
        } else {
            self.login().await?;
        }
        // 获取 CaptchaToken
        let uid = self.user_id.lock().unwrap().clone();
        let action = get_action("GET", &format!("{DRIVE_API}/drive/v1/files"));
        self.refresh_captcha_at_login(&action, &uid).await?;
        // 更新 UserAgent（android 带 user_id）
        if self.platform == "android" {
            self.update_user_agent(&uid);
        }
        let root = self.resolve_id("");
        let _ = self
            .request(
                "GET",
                &format!(
                    "{DRIVE_API}/drive/v1/files?parent_id={}&limit=1",
                    url_encode(&root)
                ),
                None,
            )
            .await?;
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
        loop {
            let mut url = format!(
                "{DRIVE_API}/drive/v1/files?parent_id={}&thumbnail_size=SIZE_LARGE&with_audit=true&limit=100&filters=%7B%22phase%22%3A%7B%22eq%22%3A%22PHASE_TYPE_COMPLETE%22%7D%2C%22trashed%22%3A%7B%22eq%22%3Afalse%7D%7D",
                url_encode(&parent)
            );
            if !page_token.is_empty() {
                url.push_str(&format!("&page_token={}", url_encode(&page_token)));
            }
            let v = self.request("GET", &url, None).await?;
            let files = v
                .get("files")
                .and_then(|f| f.as_array())
                .cloned()
                .unwrap_or_default();
            for f in files {
                let id = f.get("id").and_then(|i| i.as_str()).unwrap_or("").to_string();
                let name = f.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string();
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
                let updated_at = f
                    .get("modified_time")
                    .and_then(|t| t.as_str())
                    .and_then(parse_rfc3339_ms);
                out.push(Entry {
                    fid: id,
                    name,
                    size: if is_dir { 0 } else { size },
                    is_dir,
                    updated_at,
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
        // Go：DisableMediaLink=false 时 usage=CACHE 并优先 medias[0]
        let usage = if self.disable_media_link { "FETCH" } else { "CACHE" };
        let url = format!(
            "{DRIVE_API}/drive/v1/files/{}?_magic=2021&usage={usage}&thumbnail_size=SIZE_LARGE",
            url_encode(&e.fid)
        );
        let v = self.request("GET", &url, None).await?;
        let mut link = v
            .get("web_content_link")
            .and_then(|u| u.as_str())
            .unwrap_or("")
            .to_string();
        let media_link = v
            .get("medias")
            .and_then(|m| m.as_array())
            .and_then(|m| m.first())
            .and_then(|m| m.pointer("/link/url"))
            .and_then(|u| u.as_str())
            .unwrap_or("")
            .to_string();
        if !self.disable_media_link && !media_link.is_empty() {
            link = media_link;
        } else if link.is_empty() {
            // Go 此时返回空 URL；这里退回 medias 以免无链接
            link = media_link;
        }
        if link.is_empty() {
            return Err("PikPak 未返回下载链接".into());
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
        let parent = self.resolve_id(parent_fid);
        self.request(
            "POST",
            &format!("{DRIVE_API}/drive/v1/files"),
            Some(json!({
                "kind": "drive#folder",
                "name": name,
                "parent_id": parent,
            })),
        )
        .await?;
        Ok(())
    }

    pub async fn rename(&self, _parent_fid: &str, e: &Entry, new_name: &str) -> Result<(), String> {
        self.request(
            "PATCH",
            &format!("{DRIVE_API}/drive/v1/files/{}", url_encode(&e.fid)),
            Some(json!({ "name": new_name })),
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
        let dst = self.resolve_id(dst_dir_fid);
        self.request(
            "POST",
            &format!("{DRIVE_API}/drive/v1/files:batchMove"),
            Some(json!({
                "ids": [e.fid],
                "to": { "parent_id": dst },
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
        let dst = self.resolve_id(dst_dir_fid);
        self.request(
            "POST",
            &format!("{DRIVE_API}/drive/v1/files:batchCopy"),
            Some(json!({
                "ids": [e.fid],
                "to": { "parent_id": dst },
            })),
        )
        .await?;
        Ok(())
    }

    pub async fn remove(&self, _parent_fid: &str, e: &Entry) -> Result<(), String> {
        self.request(
            "POST",
            &format!("{DRIVE_API}/drive/v1/files:batchTrash"),
            Some(json!({ "ids": [e.fid] })),
        )
        .await?;
        Ok(())
    }

    /// 对齐 Go Put：落临时文件（Go CacheFullAndHash）→ 流式算 GCID → 创建上传任务 →
    /// ≤10MB OSS PutObject，>10MB OSS 分片上传（SplitFile，10 并发，每片重试 3 次）
    pub async fn put(&self, dst_dir_fid: &str, mut input: PutInput) -> Result<(), String> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let tmp = std::env::temp_dir().join(format!("olrs-pikpak-{}", Uuid::new_v4()));
        let _guard = TempFileGuard(tmp.clone());
        let mut file = tokio::fs::File::create(&tmp)
            .await
            .map_err(|e| format!("创建临时文件: {e}"))?;
        let mut size = 0u64;
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = input
                .reader
                .read(&mut buf)
                .await
                .map_err(|e| format!("读流: {e}"))?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n])
                .await
                .map_err(|e| format!("写临时文件: {e}"))?;
            size += n as u64;
        }
        file.flush().await.map_err(|e| format!("写临时文件: {e}"))?;
        drop(file);
        drop(buf);

        let gcid = gcid_file(&tmp, size).await?;
        let parent = self.resolve_id(dst_dir_fid);
        let name = input.name.clone();

        let v = self
            .request(
                "POST",
                &format!("{DRIVE_API}/drive/v1/files"),
                Some(json!({
                    "kind": "drive#file",
                    "name": name,
                    "size": size,
                    "hash": gcid,
                    "upload_type": "UPLOAD_TYPE_RESUMABLE",
                    "objProvider": { "provider": "UPLOAD_TYPE_UNKNOWN" },
                    "parent_id": parent,
                    "folder_type": "NORMAL",
                })),
            )
            .await?;

        // 秒传成功
        let params = match v.get("resumable") {
            None | Some(Value::Null) => return Ok(()),
            Some(r) => r.get("params").cloned().ok_or("PikPak 无 resumable.params")?,
        };
        let pstr = |k: &str| -> String {
            params
                .get(k)
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string()
        };
        let access_key = pstr("access_key_id");
        let secret = pstr("access_key_secret");
        let bucket = pstr("bucket");
        let key = pstr("key");
        let security_token = pstr("security_token");
        // web 端返回 endpoint 为 mypikpak.net；android 端返回 vip-lixian-07.mypikpak.net，Go 强制改为 mypikpak.net
        let endpoint = if self.platform == "android" {
            "mypikpak.net".to_string()
        } else {
            pstr("endpoint")
        };
        if access_key.is_empty() || bucket.is_empty() || key.is_empty() || endpoint.is_empty() {
            return Err(format!("OSS 参数不完整: {params}"));
        }
        let oss = OssTarget::new(&endpoint, bucket, key, access_key, secret, security_token);

        if size <= 10 * MB {
            self.oss_put_object(&oss, &tmp, size).await
        } else {
            self.oss_multipart(&oss, &tmp, size).await
        }
    }

    /// Go UploadByOSS：单次 PutObject（流式读取临时文件）
    async fn oss_put_object(&self, oss: &OssTarget, path: &Path, size: u64) -> Result<(), String> {
        let file = tokio::fs::File::open(path)
            .await
            .map_err(|e| format!("打开临时文件: {e}"))?;
        let body = reqwest::Body::wrap_stream(tokio_util::io::ReaderStream::with_capacity(
            file,
            256 * 1024,
        ));
        let resp = oss
            .request(&self.http, reqwest::Method::PUT, "", "application/octet-stream")
            .header("Content-Length", size.to_string())
            .body(body)
            .send()
            .await
            .map_err(|e| format!("OSS PutObject: {e}"))?;
        let st = resp.status().as_u16();
        if !(200..300).contains(&st) {
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("OSS PutObject ({st}): {}", truncate(&text, 300)));
        }
        Ok(())
    }

    /// Go UploadByMultipart：InitiateMultipartUpload → 并发 UploadPart → CompleteMultipartUpload
    async fn oss_multipart(&self, oss: &OssTarget, path: &Path, size: u64) -> Result<(), String> {
        let chunks = split_file(size)?;

        // 1. InitiateMultipartUpload
        let resp = oss
            .request(&self.http, reqwest::Method::POST, "uploads", "application/octet-stream")
            .header("Content-Length", "0")
            .body(Vec::<u8>::new())
            .send()
            .await
            .map_err(|e| format!("OSS InitiateMultipartUpload: {e}"))?;
        let st = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        if !(200..300).contains(&st) {
            return Err(format!(
                "OSS InitiateMultipartUpload ({st}): {}",
                truncate(&text, 300)
            ));
        }
        let re = regex::Regex::new(r"<UploadId>([^<]+)</UploadId>").map_err(|e| e.to_string())?;
        let upload_id = match re.captures(&text) {
            Some(c) => c[1].to_string(),
            None => return Err(format!("OSS 未返回 UploadId: {}", truncate(&text, 300))),
        };

        // 2. UploadPart（10 并发）
        let uid: &str = upload_id.as_str();
        let parts_res: Result<Vec<(u32, String)>, String> = futures_util::stream::iter(chunks)
            .map(move |c| self.oss_upload_part(oss, path, uid, c))
            .buffer_unordered(OSS_THREADS)
            .try_collect()
            .await;
        let mut parts = match parts_res {
            Ok(p) => p,
            Err(e) => {
                // 尽力取消分片任务
                let _ = oss
                    .request(
                        &self.http,
                        reqwest::Method::DELETE,
                        &format!("uploadId={uid}"),
                        "",
                    )
                    .send()
                    .await;
                return Err(e);
            }
        };
        parts.sort_by_key(|p| p.0);

        // 3. CompleteMultipartUpload
        let mut xml = String::from("<CompleteMultipartUpload>");
        for (n, etag) in &parts {
            xml.push_str(&format!(
                "<Part><PartNumber>{n}</PartNumber><ETag>{}</ETag></Part>",
                xml_escape(etag)
            ));
        }
        xml.push_str("</CompleteMultipartUpload>");
        let resp = oss
            .request(
                &self.http,
                reqwest::Method::POST,
                &format!("uploadId={uid}"),
                "application/xml",
            )
            .body(xml)
            .send()
            .await
            .map_err(|e| format!("OSS CompleteMultipartUpload: {e}"))?;
        let st = resp.status().as_u16();
        if !(200..300).contains(&st) {
            let text = resp.text().await.unwrap_or_default();
            return Err(format!(
                "OSS CompleteMultipartUpload ({st}): {}",
                truncate(&text, 300)
            ));
        }
        Ok(())
    }

    /// 单个分片：从临时文件 offset 处流式读取 size 字节，失败重试 3 次（对齐 Go）
    async fn oss_upload_part(
        &self,
        oss: &OssTarget,
        path: &Path,
        upload_id: &str,
        c: Chunk,
    ) -> Result<(u32, String), String> {
        use tokio::io::{AsyncReadExt, AsyncSeekExt};
        let sub = format!("partNumber={}&uploadId={}", c.number, upload_id);
        let mut last = String::new();
        for _retry in 0..3 {
            let mut f = match tokio::fs::File::open(path).await {
                Ok(f) => f,
                Err(e) => {
                    last = format!("打开临时文件: {e}");
                    continue;
                }
            };
            if let Err(e) = f.seek(std::io::SeekFrom::Start(c.offset)).await {
                last = format!("seek: {e}");
                continue;
            }
            let body = reqwest::Body::wrap_stream(tokio_util::io::ReaderStream::with_capacity(
                f.take(c.size),
                256 * 1024,
            ));
            match oss
                .request(&self.http, reqwest::Method::PUT, &sub, "application/octet-stream")
                .header("Content-Length", c.size.to_string())
                .body(body)
                .send()
                .await
            {
                Ok(resp) => {
                    let st = resp.status().as_u16();
                    if (200..300).contains(&st) {
                        let etag = resp
                            .headers()
                            .get("ETag")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        if !etag.is_empty() {
                            return Ok((c.number, etag));
                        }
                        last = "响应缺少 ETag".into();
                    } else {
                        let t = resp.text().await.unwrap_or_default();
                        last = format!("HTTP {st}: {}", truncate(&t, 300));
                    }
                }
                Err(e) => last = e.to_string(),
            }
        }
        Err(format!("上传第 {} 个分片时出现错误：{last}", c.number))
    }

    /// 对齐 Go GetDetails：返回 (总空间, 已用空间)，单位字节
    #[allow(dead_code)]
    pub async fn space_info(&self) -> Result<(u64, u64), String> {
        let v = self
            .request("GET", &format!("{DRIVE_API_COM}/drive/v1/about"), None)
            .await?;
        let get = |k: &str| -> Result<u64, String> {
            v.pointer(&format!("/quota/{k}"))
                .and_then(|x| {
                    x.as_str()
                        .and_then(|s| s.trim().parse::<u64>().ok())
                        .or_else(|| x.as_u64())
                })
                .ok_or_else(|| format!("PikPak about 缺少/无法解析 quota.{k}"))
        };
        let total = get("limit")?;
        let used = get("usage")?;
        Ok((total, used))
    }

    /// 对齐 Go OfflineDownload：新建离线下载任务（POST /drive/v1/files，UPLOAD_TYPE_URL），返回 task 对象
    #[allow(dead_code)]
    async fn offline_download(
        &self,
        file_url: &str,
        parent_fid: &str,
        file_name: &str,
    ) -> Result<Value, String> {
        let parent = self.resolve_id(parent_fid);
        let v = self
            .request(
                "POST",
                &format!("{DRIVE_API}/drive/v1/files"),
                Some(json!({
                    "kind": "drive#file",
                    "name": file_name,
                    "upload_type": "UPLOAD_TYPE_URL",
                    "url": { "url": file_url },
                    "parent_id": parent,
                    "folder_type": "",
                })),
            )
            .await?;
        Ok(v.get("task").cloned().unwrap_or(Value::Null))
    }

    /// 对齐 Go OfflineList：GET /drive/v1/tasks
    #[allow(dead_code)]
    async fn offline_list(&self, next_page_token: &str, phase: &[&str]) -> Result<Vec<Value>, String> {
        let phases: Vec<&str> = if phase.is_empty() {
            vec![
                "PHASE_TYPE_RUNNING",
                "PHASE_TYPE_ERROR",
                "PHASE_TYPE_COMPLETE",
                "PHASE_TYPE_PENDING",
            ]
        } else {
            phase.to_vec()
        };
        let filters = json!({ "phase": { "in": phases.join(",") } }).to_string();
        let url = format!(
            "{DRIVE_API}/drive/v1/tasks?type=offline&thumbnail_size=SIZE_SMALL&limit=10000&page_token={}&with=reference_resource&filters={}",
            url_encode(next_page_token),
            url_encode(&filters)
        );
        let v = self.request("GET", &url, None).await?;
        Ok(v.get("tasks")
            .and_then(|t| t.as_array())
            .cloned()
            .unwrap_or_default())
    }

    /// 对齐 Go DeleteOfflineTasks：DELETE /drive/v1/tasks
    #[allow(dead_code)]
    async fn delete_offline_tasks(&self, task_ids: &[String], delete_files: bool) -> Result<(), String> {
        let url = format!(
            "{DRIVE_API}/drive/v1/tasks?task_ids={}&delete_files={}",
            url_encode(&task_ids.join(",")),
            delete_files
        );
        self.request("DELETE", &url, None).await?;
        Ok(())
    }
}

/// 阿里云 OSS V1 签名请求（对齐 aliyun-oss-go-sdk 的虚拟主机风格 + HMAC-SHA1）
struct OssTarget {
    base_url: String,
    bucket: String,
    key: String,
    access_key: String,
    secret: String,
    security_token: String,
}

impl OssTarget {
    fn new(
        endpoint: &str,
        bucket: String,
        key: String,
        access_key: String,
        secret: String,
        security_token: String,
    ) -> Self {
        let ep = endpoint.trim().trim_end_matches('/');
        // Go SDK：endpoint 无 scheme 时默认 http://
        let (scheme, host) = if let Some(h) = ep.strip_prefix("https://") {
            ("https", h)
        } else if let Some(h) = ep.strip_prefix("http://") {
            ("http", h)
        } else {
            ("http", ep)
        };
        let host = if host.starts_with(&format!("{bucket}.")) {
            host.to_string()
        } else {
            format!("{bucket}.{host}")
        };
        OssTarget {
            base_url: format!("{scheme}://{host}"),
            bucket,
            key,
            access_key,
            secret,
            security_token,
        }
    }

    fn sign(&self, verb: &str, content_type: &str, date: &str, sub_resource: &str) -> String {
        let mut s = format!("{verb}\n\n{content_type}\n{date}\n");
        if !self.security_token.is_empty() {
            s.push_str("x-oss-security-token:");
            s.push_str(&self.security_token);
            s.push('\n');
        }
        s.push_str(&format!("/{}/{}", self.bucket, self.key));
        if !sub_resource.is_empty() {
            s.push('?');
            s.push_str(sub_resource);
        }
        let mut mac = Hmac::<Sha1>::new_from_slice(self.secret.as_bytes())
            .expect("HMAC 接受任意长度密钥");
        mac.update(s.as_bytes());
        let sig = base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes());
        format!("OSS {}:{}", self.access_key, sig)
    }

    fn request(
        &self,
        http: &Client,
        method: reqwest::Method,
        sub_resource: &str,
        content_type: &str,
    ) -> reqwest::RequestBuilder {
        let date = httpdate_now();
        let auth = self.sign(method.as_str(), content_type, &date, sub_resource);
        let mut url = format!("{}/{}", self.base_url, encode_key(&self.key));
        if !sub_resource.is_empty() {
            url.push('?');
            url.push_str(sub_resource);
        }
        let mut req = http
            .request(method, url)
            .header("Date", date)
            .header("Authorization", auth)
            .header("User-Agent", OSS_USER_AGENT);
        if !content_type.is_empty() {
            req = req.header("Content-Type", content_type);
        }
        if !self.security_token.is_empty() {
            req = req.header("X-OSS-Security-Token", self.security_token.clone());
        }
        req
    }
}

#[derive(Debug, Clone, Copy)]
struct Chunk {
    number: u32,
    offset: u64,
    size: u64,
}

/// Go SplitFile：<iGB 分 i*100 片（i=1..9），>9GB 分 1000 片；单片 <1MB 时改为按 1MB 切
fn split_file(size: u64) -> Result<Vec<Chunk>, String> {
    let mut chunks = Vec::new();
    for i in 1..10u64 {
        if size < i * GB {
            chunks = split_by_part_num(size, i * 100)?;
            break;
        }
    }
    if size > 9 * GB {
        chunks = split_by_part_num(size, 1000)?;
    }
    // Go 在恰好 9GB 时 chunks 为空会 panic，这里兜底按 1000 片
    if chunks.is_empty() {
        chunks = split_by_part_num(size, 1000)?;
    }
    if chunks[0].size < MB {
        chunks = split_by_part_size(size, MB)?;
    }
    Ok(chunks)
}

fn split_by_part_num(size: u64, num: u64) -> Result<Vec<Chunk>, String> {
    if num == 0 || num > 10000 {
        return Err("chunkNum invalid".into());
    }
    if num > size {
        return Err("oss: chunkNum invalid".into());
    }
    let base = size / num;
    Ok((0..num)
        .map(|i| Chunk {
            number: (i + 1) as u32,
            offset: i * base,
            size: if i == num - 1 { base + size % num } else { base },
        })
        .collect())
}

fn split_by_part_size(size: u64, chunk_size: u64) -> Result<Vec<Chunk>, String> {
    if chunk_size == 0 {
        return Err("chunkSize invalid".into());
    }
    let n = size / chunk_size;
    if n >= 10000 {
        return Err("Too many parts, please increase part size".into());
    }
    let mut chunks: Vec<Chunk> = (0..n)
        .map(|i| Chunk {
            number: (i + 1) as u32,
            offset: i * chunk_size,
            size: chunk_size,
        })
        .collect();
    if !size.is_multiple_of(chunk_size) {
        chunks.push(Chunk {
            number: chunks.len() as u32 + 1,
            offset: chunks.len() as u64 * chunk_size,
            size: size % chunk_size,
        });
    }
    Ok(chunks)
}

/// 退出 put 时删除临时文件
struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// 对齐 Go hash_extend.GCID（块大小 256KB 起，size/块 > 512 时翻倍，上限 2MB；外层 SHA1）。流式读文件。
async fn gcid_file(path: &Path, size: u64) -> Result<String, String> {
    use tokio::io::AsyncReadExt;
    let mut psize: u64 = 0x40000;
    while (size as f64) / (psize as f64) > 512.0 && psize < 0x20_0000 {
        psize <<= 1;
    }
    let block = psize as usize;
    let mut f = tokio::fs::File::open(path)
        .await
        .map_err(|e| format!("打开临时文件: {e}"))?;
    let mut outer = Sha1::new();
    let mut buf = vec![0u8; block];
    loop {
        let mut filled = 0usize;
        while filled < block {
            let n = f
                .read(&mut buf[filled..])
                .await
                .map_err(|e| format!("读临时文件: {e}"))?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        if filled == 0 {
            break;
        }
        let mut inner = Sha1::new();
        inner.update(&buf[..filled]);
        outer.update(inner.finalize());
        if filled < block {
            break;
        }
    }
    Ok(hex::encode(outer.finalize()).to_uppercase())
}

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

fn url_encode(s: &str) -> String {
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

/// OSS object key 编码（保留 /）
fn encode_key(key: &str) -> String {
    key.split('/').map(url_encode).collect::<Vec<_>>().join("/")
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// 解析 RFC3339（如 2023-08-15T10:20:30.123+08:00 / ...Z）为毫秒时间戳
fn parse_rfc3339_ms(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.len() < 19 || !s.is_ascii() {
        return None;
    }
    let b = s.as_bytes();
    let num = |a: usize, z: usize| -> Option<i64> { s.get(a..z)?.parse::<i64>().ok() };
    let (y, mo, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (h, mi, se) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    let mut idx = 19usize;
    let mut ms = 0i64;
    if idx < b.len() && b[idx] == b'.' {
        idx += 1;
        let st = idx;
        while idx < b.len() && b[idx].is_ascii_digit() {
            idx += 1;
        }
        let mut f3: String = s[st..idx].chars().take(3).collect();
        while f3.len() < 3 {
            f3.push('0');
        }
        ms = f3.parse().unwrap_or(0);
    }
    let mut offset = 0i64;
    if idx < b.len() {
        match b[idx] {
            b'Z' | b'z' => {}
            b'+' | b'-' => {
                let sign = if b[idx] == b'+' { 1 } else { -1 };
                let oh = num(idx + 1, idx + 3)?;
                let om = num(idx + 4, idx + 6).unwrap_or(0);
                offset = sign * (oh * 3600 + om * 60);
            }
            _ => return None,
        }
    }
    let days = days_from_civil(y, mo, d);
    Some((days * 86400 + h * 3600 + mi * 60 + se - offset) * 1000 + ms)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn httpdate_now() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // 1970-01-01 是星期四：days[0] = Thu，索引 = 天数 % 7（原实现多加了 4，星期错位）
    let days = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    let months = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let day_idx = (secs / 86400) % 7;
    let mut rem = secs;
    let mut days_since = rem / 86400;
    rem %= 86400;
    let h = rem / 3600;
    let m = (rem % 3600) / 60;
    let s = rem % 60;
    let mut year = 1970i32;
    loop {
        let diy = if is_leap(year) { 366 } else { 365 };
        if days_since < diy {
            break;
        }
        days_since -= diy;
        year += 1;
    }
    let md = [
        31,
        if is_leap(year) { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let mut month = 0usize;
    while month < 12 && days_since >= md[month] {
        days_since -= md[month];
        month += 1;
    }
    let day = days_since + 1;
    format!(
        "{}, {:02} {} {:04} {:02}:{:02}:{:02} GMT",
        days[day_idx as usize], day, months[month], year, h, m, s
    )
}

fn is_leap(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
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

// ---------- 离线下载（对齐 Go 版 drivers/pikpak/driver.go OfflineDownload/OfflineList） ----------

impl PikPak {
    /// 添加离线任务：POST /drive/v1/files（upload_type=UPLOAD_TYPE_URL）
    pub async fn offline_download_url(&self, url: &str, dst_dir_fid: &str) -> Result<(), String> {
        let body = json!({
            "kind": "drive#file",
            "name": "",
            "upload_type": "UPLOAD_TYPE_URL",
            "url": { "url": url },
            "parent_id": dst_dir_fid,
            "folder_type": "",
        });
        let resp = self
            .request("POST", &format!("{DRIVE_API}/drive/v1/files"), Some(body))
            .await?;
        // task 字段（params.phase 等）暂不深究，非空即成功
        resp.get("task")
            .ok_or_else(|| "离线提交失败: 无 task".to_string())?;
        Ok(())
    }

    /// 离线任务列表：GET /drive/v1/tasks?type=offline
    pub async fn offline_task_list(&self) -> Result<Vec<super::OfflineTask>, String> {
        let url = format!(
            "{DRIVE_API}/drive/v1/tasks?type=offline&thumbnail_size=SIZE_SMALL&limit=100&page_token=&with=reference_resource"
        );
        let resp = self.request("GET", &url, None).await?;
        let tasks = resp
            .get("tasks")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(tasks
            .iter()
            .map(|t| {
                let phase = t.get("phase").and_then(|v| v.as_str()).unwrap_or("");
                super::OfflineTask {
                    task_id: t
                        .get("id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    name: t
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    size: t
                        .get("file_size")
                        .and_then(|v| v.as_str())
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(0),
                    progress: t.get("progress").and_then(|v| v.as_f64()).unwrap_or(0.0),
                    status: match phase {
                        "PHASE_TYPE_COMPLETE" => "succeeded",
                        "PHASE_TYPE_ERROR" => "failed",
                        "PHASE_TYPE_RUNNING" => "working",
                        _ => "pending",
                    }
                    .to_string(),
                    message: t
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                }
            })
            .collect())
    }
}
