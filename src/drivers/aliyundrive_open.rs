//! 阿里云盘开放平台驱动（对齐 Go 版 drivers/aliyundrive_open，OpenList 4.2.10）
//!
//! - 授权：refresh_token 换 access_token
//!   - use_online_api=true（默认）：走在线刷新 API（api_url_address，默认 api.oplist.org）
//!   - use_online_api=false：用自有 client_id/client_secret 走 /oauth/access_token 本地刷新
//! - 限速：按阿里云用户全局共享（list 3.9/s、link 0.9/s、other 14.9/s，见 Go limiter.go / issue #724）
//! - 列表：POST /adrive/v1.0/openFile/list（marker 分页，limit 200，order_by/order_direction 可配）
//! - 下载：POST /adrive/v1.0/openFile/getDownloadUrl（livp 取 streamsUrl[jpeg|mov]）；
//!   按 user_id 的代理下载并发准入（callback_concurrency，对齐 Go callback.go）
//! - 写操作：/adrive/v1.0/openFile/{create,update,move,copy,recyclebin/trash|delete,complete}，
//!   改名/移动/复制后按 Go removeDuplicateFiles 删除目标目录同名文件
//! - 上传：create（rapid_upload 开启时带 pre_hash，PreHashMatched 再补 proof v1）-> 分片 PUT -> complete；
//!   已知大小时按分片从上传流逐块读取（不整份落盘），仅秒传命中 pre_hash 时才缓存全文件

use super::DownloadInfo;
use crate::config::{Credential, Entry, Store};
use base64::Engine;
use md5::Digest;
use reqwest::{Client, Method};
use serde_json::{json, Value};
use sha1::Sha1;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use uuid::Uuid;

const API_URL: &str = "https://openapi.alipan.com";
/// 对齐 Go 版 api_url_address 默认值
const ONLINE_REFRESH_API: &str = "https://api.oplist.org/alicloud/renewapi";
/// access_token 失效错误码
const TOKEN_EXPIRED_CODES: [&str; 3] = ["AccessTokenInvalid", "AccessTokenExpired", "I400JD"];
/// Go limiter.go：globalLimiterUserID，Init 拿到 user_id 前共用的全局限速器
const GLOBAL_LIMITER_USER_ID: &str = "";
/// Go limiter.go 速率（每秒）
const LIST_RATE_LIMIT: f64 = 3.9;
const LINK_RATE_LIMIT: f64 = 0.9;
const OTHER_RATE_LIMIT: f64 = 14.9;
/// Go callback.go 常量
const DEFAULT_CALLBACK_CONCURRENCY: usize = 1;
const CALLBACK_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(1);
const CALLBACK_REQUEST_ATTEMPTS: u32 = 3;
const CALLBACK_RETRY_BASE_DELAY_MS: u64 = 200;
/// Go uploadPart() InternalUpload 的地址替换
const UPLOAD_PUBLIC_PREFIX: &str = "https://cn-beijing-data.aliyundrive.net/";
const UPLOAD_INTERNAL_PREFIX: &str =
    "http://ccp-bj29-bj-1592982087.oss-cn-beijing-internal.aliyuncs.com/";

// ---------- 限速（对齐 Go limiter.go：golang.org/x/time/rate，burst=1） ----------

/// 单速率令牌桶（burst=1）：相邻两次放行至少间隔 1/rate 秒
pub(crate) struct RateLimiter {
    interval: Duration,
    next: Mutex<Option<Instant>>,
}

impl RateLimiter {
    pub(crate) fn new(per_sec: f64) -> Self {
        RateLimiter {
            interval: Duration::from_secs_f64(1.0 / per_sec),
            next: Mutex::new(None),
        }
    }

    pub(crate) async fn wait(&self) {
        // 先占位再睡眠：锁只在计算时持有，不跨 await
        let at = {
            let mut g = self.next.lock().unwrap();
            let now = Instant::now();
            let at = match *g {
                Some(n) if n > now => n,
                _ => now,
            };
            *g = Some(at + self.interval);
            at
        };
        let now = Instant::now();
        if at > now {
            tokio::time::sleep(at - now).await;
        }
    }
}

/// Go limiterType
#[derive(Clone, Copy, Debug)]
pub(crate) enum LimitType {
    List,
    Link,
    Other,
}

/// Go limiter：list / link / other 三个独立限速器
pub(crate) struct ApiLimiter {
    list: RateLimiter,
    link: RateLimiter,
    other: RateLimiter,
}

impl ApiLimiter {
    pub(crate) fn new() -> Self {
        ApiLimiter {
            list: RateLimiter::new(LIST_RATE_LIMIT),
            link: RateLimiter::new(LINK_RATE_LIMIT),
            other: RateLimiter::new(OTHER_RATE_LIMIT),
        }
    }

    pub(crate) async fn wait(&self, t: LimitType) {
        match t {
            LimitType::List => self.list.wait().await,
            LimitType::Link => self.link.wait().await,
            LimitType::Other => self.other.wait().await,
        }
    }
}

/// Go getLimiterForUser()：同一阿里云用户的所有存储共享一个限速器。
/// Go 用 usedBy 引用计数清理，这里用 Weak：驱动全部释放后自动回收。
fn limiter_for_user(user_id: &str) -> Arc<ApiLimiter> {
    static LIMITERS: OnceLock<Mutex<HashMap<String, Weak<ApiLimiter>>>> = OnceLock::new();
    let map = LIMITERS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut g = map.lock().unwrap();
    g.retain(|_, w| w.strong_count() > 0);
    if let Some(l) = g.get(user_id).and_then(|w| w.upgrade()) {
        return l;
    }
    let l = Arc::new(ApiLimiter::new());
    g.insert(user_id.to_string(), Arc::downgrade(&l));
    l
}

// ---------- 代理下载并发准入（对齐 Go callback.go） ----------

struct CallbackState {
    active: usize,
    next_id: u64,
    /// 注册 id -> 该存储配置的并发上限；生效上限取所有注册中的最小值（Go limitLocked）
    regs: HashMap<u64, usize>,
}

pub(crate) struct CallbackLimiter {
    state: Mutex<CallbackState>,
    notify: tokio::sync::Notify,
}

impl CallbackLimiter {
    fn limit_locked(st: &CallbackState) -> usize {
        st.regs.values().copied().min().unwrap_or(0)
    }
}

/// Go callbackRegistration：Drop 时自动注销（对应 Go Drop() -> unregister）
pub(crate) struct CallbackRegistration {
    limiter: Arc<CallbackLimiter>,
    id: u64,
}

impl Drop for CallbackRegistration {
    fn drop(&mut self) {
        self.limiter.state.lock().unwrap().regs.remove(&self.id);
        self.limiter.notify.notify_waiters();
    }
}

/// Go callbackPermit：持有期间占用一个并发名额，Drop 时释放（对应 release()）
pub struct CallbackPermit {
    limiter: Arc<CallbackLimiter>,
}

impl Drop for CallbackPermit {
    fn drop(&mut self) {
        {
            let mut st = self.limiter.state.lock().unwrap();
            st.active = st.active.saturating_sub(1);
        }
        self.limiter.notify.notify_waiters();
    }
}

/// Go normalizeCallbackConcurrency()
fn normalize_callback_concurrency(limit: usize) -> usize {
    if limit == 0 {
        DEFAULT_CALLBACK_CONCURRENCY
    } else {
        limit
    }
}

/// Go registerCallbackLimiter()：按 user_id 共享
fn register_callback_limiter(user_id: &str, limit: usize) -> CallbackRegistration {
    static CB: OnceLock<Mutex<HashMap<String, Weak<CallbackLimiter>>>> = OnceLock::new();
    let map = CB.get_or_init(|| Mutex::new(HashMap::new()));
    let limiter = {
        let mut g = map.lock().unwrap();
        g.retain(|_, w| w.strong_count() > 0);
        match g.get(user_id).and_then(|w| w.upgrade()) {
            Some(l) => l,
            None => {
                let l = Arc::new(CallbackLimiter {
                    state: Mutex::new(CallbackState {
                        active: 0,
                        next_id: 0,
                        regs: HashMap::new(),
                    }),
                    notify: tokio::sync::Notify::new(),
                });
                g.insert(user_id.to_string(), Arc::downgrade(&l));
                l
            }
        }
    };
    let id = {
        let mut st = limiter.state.lock().unwrap();
        st.next_id += 1;
        let id = st.next_id;
        st.regs.insert(id, normalize_callback_concurrency(limit));
        id
    };
    limiter.notify.notify_waiters();
    CallbackRegistration { limiter, id }
}

impl CallbackRegistration {
    /// Go acquire()：最多等待 1 秒拿并发名额，超时返回临时容量不足
    async fn acquire(&self) -> Result<CallbackPermit, String> {
        let deadline = tokio::time::Instant::now() + CALLBACK_ACQUIRE_TIMEOUT;
        loop {
            // 先创建 Notified 再检查状态：notify_waiters 对已创建（即便未 poll）的 Notified 生效，避免丢唤醒
            let notified = self.limiter.notify.notified();
            {
                let mut st = self.limiter.state.lock().unwrap();
                if st.active < CallbackLimiter::limit_locked(&st) {
                    st.active += 1;
                    return Ok(CallbackPermit {
                        limiter: self.limiter.clone(),
                    });
                }
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return Err("阿里云盘下载并发已满：timed out waiting for callback admission".into());
            }
        }
    }
}

/// Go isCallbackCapacityRejection()：403 且响应体含 RequestDeniedByCallback + ExceedMaxConcurrency
#[allow(dead_code)]
pub fn is_callback_capacity_rejection(status: u16, body: &str) -> bool {
    status == 403
        && body.contains("RequestDeniedByCallback")
        && body.contains("ExceedMaxConcurrency")
}

// ---------- 配置项 ----------

/// 对齐 Go Addition 中 new() 未覆盖的配置项（通过 with_options 注入）
#[derive(Debug, Clone)]
pub struct AliyundriveOpenOptions {
    /// default / resource / backup；空 = 按 alipan_type 推导（alipanTV 用 resource，其余 default -> resource -> backup 兜底）
    pub drive_type: String,
    /// 根目录 file_id；空 = "root"
    pub root_folder_id: String,
    /// name / size / updated_at / created_at；空 = 不传（服务端默认）
    pub order_by: String,
    /// ASC / DESC；空 = 不传
    pub order_direction: String,
    /// true：走在线刷新 API；false：用 client_id/client_secret 本地刷新
    pub use_online_api: bool,
    /// 在线刷新 API 地址
    pub api_url_address: String,
    pub client_id: String,
    pub client_secret: String,
    /// trash（进回收站）/ delete（彻底删除）
    pub remove_way: String,
    /// 是否尝试秒传（Go 默认 false）
    pub rapid_upload: bool,
    /// 北京 ECS 内网上传
    pub internal_upload: bool,
    /// livp 下载格式：jpeg / mov
    pub livp_download_format: String,
    /// 同一阿里云用户代理下载的最大并发
    pub callback_concurrency: usize,
}

impl Default for AliyundriveOpenOptions {
    fn default() -> Self {
        AliyundriveOpenOptions {
            drive_type: String::new(),
            root_folder_id: String::new(),
            order_by: String::new(),
            order_direction: String::new(),
            use_online_api: true,
            api_url_address: ONLINE_REFRESH_API.to_string(),
            client_id: String::new(),
            client_secret: String::new(),
            remove_way: "trash".to_string(),
            rapid_upload: false,
            internal_upload: false,
            livp_download_format: "jpeg".to_string(),
            callback_concurrency: DEFAULT_CALLBACK_CONCURRENCY,
        }
    }
}

pub struct AliyundriveOpen {
    account_id: String,
    http: Client,
    refresh_token: Mutex<String>,
    access_token: Mutex<String>,
    alipan_type: String,
    drive_id: Mutex<String>,
    user_id: Mutex<String>,
    store: Arc<Store>,
    opts: AliyundriveOpenOptions,
    limiter: Mutex<Arc<ApiLimiter>>,
    callback: Mutex<Option<Arc<CallbackRegistration>>>,
    /// 串行化 token 刷新，避免并发刷新时用旧 refresh_token 互相顶掉
    refresh_lock: tokio::sync::Mutex<()>,
}

/// 上传分片数据来源：上传流（顺序读）或已落盘的临时文件（按偏移读）
enum PartSource {
    Stream(Pin<Box<dyn AsyncRead + Send>>),
    File,
}

/// ISO8601 时间（如 2024-01-02T15:04:05.000Z / +08:00）-> unix 毫秒
pub(crate) fn iso_to_ms(s: &str) -> Option<i64> {
    let num = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    if s.len() < 19 {
        return None;
    }
    let y = num(0..4)?;
    let mo = num(5..7)?;
    let d = num(8..10)?;
    let h = num(11..13)?;
    let mi = num(14..16)?;
    let se = num(17..19)?;
    let ms = num(20..23).unwrap_or(0);
    let mut secs = days_from_civil(y, mo, d) * 86400 + h * 3600 + mi * 60 + se;
    // 时区后缀：Z / +hh:mm / -hh:mm（可能跟在毫秒段之后，需先定位符号位）
    let tz = &s[19..];
    if let Some(pos) = tz.find(['+', '-']) {
        let sign: i64 = if tz.as_bytes()[pos] == b'+' { -1 } else { 1 };
        let nums: Vec<i64> = tz[pos + 1..]
            .split(':')
            .filter_map(|p| p.parse().ok())
            .collect();
        if nums.len() == 2 {
            secs += sign * (nums[0] * 3600 + nums[1] * 60);
        }
    }
    Some(secs * 1000 + ms)
}

/// Howard Hinnant days_from_civil
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

impl AliyundriveOpen {
    pub fn new(
        account_id: &str,
        refresh_token: String,
        access_token: String,
        alipan_type: String,
        store: Arc<Store>,
    ) -> Self {
        AliyundriveOpen {
            account_id: account_id.to_string(),
            http: Client::new(),
            refresh_token: Mutex::new(refresh_token),
            access_token: Mutex::new(access_token),
            alipan_type,
            drive_id: Mutex::new(String::new()),
            user_id: Mutex::new(String::new()),
            store,
            opts: AliyundriveOpenOptions::default(),
            // Go Init()：拿到 user_id 前先用全局共享限速器
            limiter: Mutex::new(limiter_for_user(GLOBAL_LIMITER_USER_ID)),
            callback: Mutex::new(None),
            refresh_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// 注入 Go Addition 中其余配置项（builder 风格，不改 new() 签名）
    pub fn with_options(mut self, opts: AliyundriveOpenOptions) -> Self {
        let mut opts = opts;
        opts.callback_concurrency = normalize_callback_concurrency(opts.callback_concurrency);
        if opts.livp_download_format.is_empty() {
            opts.livp_download_format = "jpeg".to_string();
        }
        if opts.remove_way.is_empty() {
            opts.remove_way = "trash".to_string();
        }
        // 兼容旧配置：在线模式但地址为空且没有自有 client 时，回落到默认在线地址
        if opts.use_online_api
            && opts.api_url_address.trim().is_empty()
            && (opts.client_id.is_empty() || opts.client_secret.is_empty())
        {
            opts.api_url_address = ONLINE_REFRESH_API.to_string();
        }
        self.opts = opts;
        self
    }

    fn save_tokens(&self, refresh: &str, access: &str) {
        *self.refresh_token.lock().unwrap() = refresh.to_string();
        *self.access_token.lock().unwrap() = access.to_string();
        let (r, a) = (refresh.to_string(), access.to_string());
        let id = self.account_id.clone();
        self.store.update_credential(&id, |cred| {
            if let Credential::AliyundriveOpen {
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

    /// Go d.wait(ctx, typ)
    async fn wait(&self, t: LimitType) {
        let l = self.limiter.lock().unwrap().clone();
        l.wait(t).await;
    }

    /// 根目录 fid 归一："" / "0"（旧配置兜底值）-> root_folder_id（默认 "root"，Go DefaultRoot）
    fn norm_fid<'a>(&'a self, fid: &'a str) -> &'a str {
        match fid {
            "" | "0" => {
                if self.opts.root_folder_id.is_empty() {
                    "root"
                } else {
                    self.opts.root_folder_id.as_str()
                }
            }
            other => other,
        }
    }

    /// 对齐 Go _refreshToken()：在线 API 或本地 client_id/client_secret 刷新，返回 (refresh, access)
    async fn refresh_once(&self) -> Result<(String, String), String> {
        let cur = self.refresh_token.lock().unwrap().clone();
        if self.opts.use_online_api && !self.opts.api_url_address.is_empty() {
            let driver_txt = if self.alipan_type == "alipanTV" {
                "alicloud_tv"
            } else {
                "alicloud_qr"
            };
            let base = self.opts.api_url_address.as_str();
            let sep = if base.contains('?') { '&' } else { '?' };
            let url = format!(
                "{base}{sep}refresh_ui={}&server_use=true&driver_txt={driver_txt}",
                urlencoding(&cur)
            );
            self.wait(LimitType::Other).await;
            let resp = self
                .http
                .get(&url)
                .send()
                .await
                .map_err(|e| format!("刷新阿里云盘 token 失败: {e}"))?;
            let text = resp
                .text()
                .await
                .map_err(|e| format!("刷新响应读取失败: {e}"))?;
            let v: Value = serde_json::from_str(&text).map_err(|e| {
                format!("刷新响应解析失败: {e}; 响应: {}", trunc(&text, 200))
            })?;
            let refresh = json_str(&v, "refresh_token");
            let access = json_str(&v, "access_token");
            if refresh.is_empty() || access.is_empty() {
                let msg = json_str(&v, "text");
                if !msg.is_empty() {
                    return Err(format!("刷新阿里云盘 token 失败: {msg}"));
                }
                return Err(
                    "刷新阿里云盘 token 失败: 在线 API 返回空 token，refresh_token 可能已失效".into(),
                );
            }
            // Go 在线模式不比对 sub（部分在线 API 返回的 token 不是 JWT，比对会误报）
            return Ok((refresh, access));
        }
        // 本地刷新：必须有 client_id 和 client_secret
        if self.opts.client_id.is_empty() || self.opts.client_secret.is_empty() {
            return Err("刷新阿里云盘 token 失败: empty ClientID or ClientSecret".into());
        }
        self.wait(LimitType::Other).await;
        let body = json!({
            "client_id": self.opts.client_id,
            "client_secret": self.opts.client_secret,
            "grant_type": "refresh_token",
            "refresh_token": cur,
        });
        let resp = self
            .http
            .post(format!("{API_URL}/oauth/access_token"))
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("刷新阿里云盘 token 失败: {e}"))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| format!("刷新响应读取失败: {e}"))?;
        let v: Value = serde_json::from_str(&text).map_err(|e| {
            format!(
                "刷新响应解析失败(HTTP {status}): {e}; 响应: {}",
                trunc(&text, 200)
            )
        })?;
        let code = json_str(&v, "code");
        if !code.is_empty() {
            return Err(format!(
                "刷新阿里云盘 token 失败: {}",
                json_str(&v, "message")
            ));
        }
        let refresh = json_str(&v, "refresh_token");
        let access = json_str(&v, "access_token");
        if refresh.is_empty() {
            return Err(format!(
                "刷新阿里云盘 token 失败: refresh token is empty, resp: {}",
                trunc(&text, 200)
            ));
        }
        // 对齐 Go：本地模式校验新旧 refresh_token 的 JWT sub 一致
        let cur_sub = get_sub(&cur)?;
        let new_sub = get_sub(&refresh)?;
        if cur_sub != new_sub {
            return Err("刷新阿里云盘 token 失败: sub not match".into());
        }
        Ok((refresh, access))
    }

    /// 对齐 Go refreshToken()：失败再重试 3 次，成功后回写持久化
    async fn refresh_token(&self) -> Result<(), String> {
        let _g = self.refresh_lock.lock().await;
        let mut res = self.refresh_once().await;
        for _ in 0..3 {
            match &res {
                Ok(_) => break,
                Err(e) => eprintln!("[ali_open] failed to refresh token: {e}"),
            }
            res = self.refresh_once().await;
        }
        let (refresh, access) = res?;
        self.save_tokens(&refresh, &access);
        Ok(())
    }

    /// 对齐 Go 版 requestReturnErrResp：先限速，token 失效自动刷新重试一次
    async fn request(
        &self,
        lt: LimitType,
        method: Method,
        uri: &str,
        body: Option<Value>,
        retried: bool,
    ) -> Result<Value, String> {
        let url = format!("{API_URL}{uri}");
        let mut req = self
            .http
            .request(method.clone(), &url)
            .header("Authorization", format!("Bearer {}", self.access_token()));
        if let Some(b) = &body {
            req = req.json(b);
        }
        self.wait(lt).await;
        let resp = req.send().await.map_err(|e| format!("请求失败: {e}"))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| format!("响应读取失败: {e}"))?;
        // 部分接口（如 trash/delete）可能返回空 body
        let v: Value = if text.trim().is_empty() {
            json!({})
        } else {
            match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(e) => {
                    if status.as_u16() >= 400 {
                        return Err(format!(
                            "阿里云盘接口 HTTP {status}: {}",
                            trunc(&text, 200)
                        ));
                    }
                    return Err(format!("响应解析失败: {e}"));
                }
            }
        };
        let code = v.get("code").and_then(|c| c.as_str()).unwrap_or("");
        if !code.is_empty() {
            if !retried && (TOKEN_EXPIRED_CODES.contains(&code) || self.access_token().is_empty())
            {
                self.refresh_token().await?;
                return Box::pin(self.request(lt, method, uri, body, true)).await;
            }
            let msg = v
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("unknown");
            // 错误串保留 code（put() 依赖 "PreHashMatched" 判断）
            return Err(format!("阿里云盘接口错误({code}): {msg}"));
        }
        if status.as_u16() >= 400 {
            return Err(format!("阿里云盘接口 HTTP {status}"));
        }
        Ok(v)
    }

    /// 对齐 Go 版 Init()：取 drive_id / user_id，切换到按用户共享的限速器并注册下载并发准入
    pub async fn validate(&self) -> Result<(), String> {
        let res = self
            .request(
                LimitType::Other,
                Method::POST,
                "/adrive/v1.0/user/getDriveInfo",
                None,
                false,
            )
            .await?;
        let mut drive_id = String::new();
        if !self.opts.drive_type.is_empty() {
            // Go：d.DriveType + "_drive_id"
            drive_id = json_str(&res, &format!("{}_drive_id", self.opts.drive_type));
        }
        if drive_id.is_empty() {
            // 未配置 drive_type（或该盘不存在）：AlipanType=alipanTV 用资源盘，其余按 default -> resource -> backup 兜底
            let keys: &[&str] = if self.alipan_type == "alipanTV" {
                &["resource_drive_id", "default_drive_id"]
            } else {
                &["default_drive_id", "resource_drive_id", "backup_drive_id"]
            };
            drive_id = keys
                .iter()
                .map(|k| json_str(&res, k))
                .find(|s| !s.is_empty())
                .unwrap_or_default();
        }
        *self.drive_id.lock().unwrap() = drive_id;
        let user_id = json_str(&res, "user_id");
        *self.user_id.lock().unwrap() = user_id.clone();
        // Go：按 user_id 分配限速器（同一用户的多个存储共享）
        *self.limiter.lock().unwrap() = limiter_for_user(&user_id);
        let reg = register_callback_limiter(&user_id, self.opts.callback_concurrency);
        *self.callback.lock().unwrap() = Some(Arc::new(reg));
        Ok(())
    }

    /// 容量查询（对齐 Go GetDetails：/adrive/v1.0/user/getSpaceInfo），返回 (used, total) 字节
    #[allow(dead_code)]
    pub(crate) async fn space_info(&self) -> Result<(u64, u64), String> {
        let res = self
            .request(
                LimitType::Other,
                Method::POST,
                "/adrive/v1.0/user/getSpaceInfo",
                None,
                false,
            )
            .await?;
        let info = res.get("personal_space_info");
        let num = |k: &str| -> u64 {
            info.and_then(|i| i.get(k))
                .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|x| x.max(0) as u64)))
                .unwrap_or(0)
        };
        Ok((num("used_size"), num("total_size")))
    }

    /// 对齐 Go 版 getFiles()：marker 分页
    pub async fn list(&self, parent_file_id: &str) -> Result<Vec<Entry>, String> {
        let parent_file_id = self.norm_fid(parent_file_id).to_string();
        let drive_id = self.drive_id.lock().unwrap().clone();
        let mut files = Vec::new();
        let mut marker = String::new();
        loop {
            let mut body = json!({
                "drive_id": drive_id,
                "limit": 200,
                "marker": marker,
                "parent_file_id": parent_file_id,
            });
            if !self.opts.order_by.is_empty() {
                body["order_by"] = json!(self.opts.order_by);
            }
            if !self.opts.order_direction.is_empty() {
                body["order_direction"] = json!(self.opts.order_direction);
            }
            let resp = self
                .request(
                    LimitType::List,
                    Method::POST,
                    "/adrive/v1.0/openFile/list",
                    Some(body),
                    false,
                )
                .await?;
            let items = resp
                .get("items")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            for f in &items {
                let updated_at = f
                    .get("updated_at")
                    .and_then(|v| v.as_str())
                    .and_then(iso_to_ms);
                // Go fileToObj：name 为空时用 file_name
                let mut name = json_str(f, "name");
                if name.is_empty() {
                    name = json_str(f, "file_name");
                }
                files.push(Entry {
                    fid: json_str(f, "file_id"),
                    name,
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
        Ok(files)
    }

    /// 对齐 Go 版 Link()：POST /adrive/v1.0/openFile/getDownloadUrl（link 限速 0.9/s）
    pub async fn download(&self, e: &Entry) -> Result<DownloadInfo, String> {
        let drive_id = self.drive_id.lock().unwrap().clone();
        let body = json!({
            "drive_id": drive_id,
            "file_id": e.fid,
            "expire_sec": 14400,
        });
        let resp = self
            .request(
                LimitType::Link,
                Method::POST,
                "/adrive/v1.0/openFile/getDownloadUrl",
                Some(body),
                false,
            )
            .await?;
        let mut url = json_str(&resp, "url");
        if url.is_empty() {
            // Go：仅 .livp 允许回落到 streamsUrl[livp_download_format]
            if file_ext(&e.name) != "livp" {
                return Err(format!(
                    "阿里云盘未返回下载直链: {}",
                    trunc(&resp.to_string(), 300)
                ));
            }
            url = resp
                .get("streamsUrl")
                .and_then(|s| s.get(self.opts.livp_download_format.as_str()))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if url.is_empty() {
                return Err(format!(
                    "阿里云盘未返回 livp 的 {} 直链",
                    self.opts.livp_download_format
                ));
            }
        }
        // 直链为 CDN 地址，无附加头即可访问（Go Expiration = 1 分钟，本结构无过期字段）
        Ok(DownloadInfo {
            url,
            headers: vec![],
            proxy: false,
            local_path: None,
            ..Default::default()
        })
    }

    /// 代理下载并发准入（Go callbackRegistration.acquire）：持有返回的 permit 直到响应体读完/关闭
    #[allow(dead_code)]
    pub async fn acquire_download_permit(&self) -> Result<CallbackPermit, String> {
        let reg = self.callback.lock().unwrap().clone();
        match reg {
            Some(r) => r.acquire().await,
            None => Err("callback limiter is unavailable".into()),
        }
    }

    /// 对齐 Go callbackRangeReader()/openCallbackRange()：带并发准入地 GET 直链，
    /// 遇 403 RequestDeniedByCallback/ExceedMaxConcurrency 退避重试（共 3 次，200ms<<n + 抖动）。
    /// headers 由调用方传入（如 Range）。返回响应和 permit，调用方须在响应体消费完前一直持有 permit。
    #[allow(dead_code)]
    pub async fn open_download_range(
        &self,
        url: &str,
        headers: &[(String, String)],
    ) -> Result<(reqwest::Response, CallbackPermit), String> {
        for attempt in 0..CALLBACK_REQUEST_ATTEMPTS {
            let permit = self.acquire_download_permit().await?;
            let mut req = self.http.get(url);
            for (k, v) in headers {
                req = req.header(k.as_str(), v.as_str());
            }
            let resp = req
                .send()
                .await
                .map_err(|e| format!("Aliyun callback request failed: {e}"))?;
            let status = resp.status().as_u16();
            if status < 400 {
                return Ok((resp, permit));
            }
            let body = resp.text().await.unwrap_or_default();
            drop(permit);
            if !is_callback_capacity_rejection(status, &body) {
                let msg = body.trim().replace(url, "<redacted>");
                return Err(format!(
                    "Aliyun callback request failed: HTTP {status}; response: {}",
                    trunc(&msg, 500)
                ));
            }
            if attempt + 1 == CALLBACK_REQUEST_ATTEMPTS {
                return Err(format!(
                    "Aliyun callback concurrency limit rejected {CALLBACK_REQUEST_ATTEMPTS} attempts"
                ));
            }
            let delay_ms = CALLBACK_RETRY_BASE_DELAY_MS << attempt;
            let jitter = {
                use rand::Rng;
                rand::thread_rng().gen_range(0..(delay_ms / 2).max(1))
            };
            tokio::time::sleep(Duration::from_millis(delay_ms + jitter)).await;
        }
        Err("callback attempts exhausted".into())
    }

    // ---------- 写操作（对齐 Go 版 MakeDir/Rename/Move/Copy/Remove） ----------

    /// 对齐 Go 版 MakeDir()：POST /adrive/v1.0/openFile/create
    /// （type=folder，check_name_mode=refuse）
    pub async fn mkdir(&self, parent_fid: &str, name: &str) -> Result<(), String> {
        let drive_id = self.drive_id.lock().unwrap().clone();
        let body = json!({
            "drive_id": drive_id,
            "parent_file_id": self.norm_fid(parent_fid),
            "name": name,
            "type": "folder",
            "check_name_mode": "refuse",
        });
        self.request(
            LimitType::Other,
            Method::POST,
            "/adrive/v1.0/openFile/create",
            Some(body),
            false,
        )
        .await?;
        Ok(())
    }

    /// 对齐 Go 版 Rename()：POST /adrive/v1.0/openFile/update，之后删除父目录中的同名文件
    pub async fn rename(&self, parent_fid: &str, e: &Entry, new_name: &str) -> Result<(), String> {
        let drive_id = self.drive_id.lock().unwrap().clone();
        let body = json!({
            "drive_id": drive_id,
            "file_id": e.fid,
            "name": new_name,
        });
        let resp = self
            .request(
                LimitType::Other,
                Method::POST,
                "/adrive/v1.0/openFile/update",
                Some(body),
                false,
            )
            .await?;
        let mut new_id = json_str(&resp, "file_id");
        if new_id.is_empty() {
            new_id = e.fid.clone();
        }
        if let Err(err) = self
            .remove_duplicate_files(parent_fid, new_name, &new_id)
            .await
        {
            // 对齐 Go：改名已成功，只告警
            eprintln!("[ali_open] Failed to remove duplicate files after rename: {err}");
        }
        Ok(())
    }

    /// 对齐 Go 版 Move()：POST /adrive/v1.0/openFile/move（check_name_mode=ignore），之后删除目标目录同名文件
    pub async fn move_entry(
        &self,
        parent_fid: &str,
        e: &Entry,
        dst_dir_fid: &str,
    ) -> Result<(), String> {
        let drive_id = self.drive_id.lock().unwrap().clone();
        let dst = self.norm_fid(dst_dir_fid).to_string();
        let body = json!({
            "drive_id": drive_id,
            "file_id": e.fid,
            "to_parent_file_id": dst,
            "check_name_mode": "ignore",
        });
        let resp = self
            .request(
                LimitType::Other,
                Method::POST,
                "/adrive/v1.0/openFile/move",
                Some(body),
                false,
            )
            .await?;
        let mut new_id = json_str(&resp, "file_id");
        if new_id.is_empty() {
            new_id = e.fid.clone();
        }
        // 同目录移动不去重（否则可能误删）
        if self.norm_fid(parent_fid) != dst {
            if let Err(err) = self.remove_duplicate_files(&dst, &e.name, &new_id).await {
                eprintln!("[ali_open] Failed to remove duplicate files after move: {err}");
            }
        }
        Ok(())
    }

    /// 对齐 Go 版 Copy()：POST /adrive/v1.0/openFile/copy（auto_rename=false），之后删除目标目录同名文件
    pub async fn copy(
        &self,
        parent_fid: &str,
        e: &Entry,
        dst_dir_fid: &str,
    ) -> Result<(), String> {
        let drive_id = self.drive_id.lock().unwrap().clone();
        let dst = self.norm_fid(dst_dir_fid).to_string();
        let body = json!({
            "drive_id": drive_id,
            "file_id": e.fid,
            "to_parent_file_id": dst,
            "auto_rename": false,
        });
        let resp = self
            .request(
                LimitType::Other,
                Method::POST,
                "/adrive/v1.0/openFile/copy",
                Some(body),
                false,
            )
            .await?;
        let new_id = json_str(&resp, "file_id");
        // 安全保护：拿不到新文件 id（Go 会以空 skipID 删掉所有同名文件，含新副本）或复制到源目录时不去重
        if !new_id.is_empty() && self.norm_fid(parent_fid) != dst {
            if let Err(err) = self.remove_duplicate_files(&dst, &e.name, &new_id).await {
                eprintln!("[ali_open] Failed to remove duplicate files after copy: {err}");
            }
        }
        Ok(())
    }

    /// 对齐 Go removeDuplicateFiles()：删除目录中除 skip_id 外的同名文件
    async fn remove_duplicate_files(
        &self,
        dir_fid: &str,
        name: &str,
        skip_id: &str,
    ) -> Result<(), String> {
        let files = self.list(dir_fid).await?;
        for f in files
            .iter()
            .filter(|f| f.name == name && f.fid != skip_id)
        {
            self.remove(dir_fid, f).await?;
        }
        Ok(())
    }

    /// 对齐 Go 版 Remove()：remove_way=delete 走 /openFile/delete，否则 /openFile/recyclebin/trash
    pub async fn remove(&self, _parent_fid: &str, e: &Entry) -> Result<(), String> {
        let drive_id = self.drive_id.lock().unwrap().clone();
        let body = json!({
            "drive_id": drive_id,
            "file_id": e.fid,
        });
        let uri = if self.opts.remove_way == "delete" {
            "/adrive/v1.0/openFile/delete"
        } else {
            "/adrive/v1.0/openFile/recyclebin/trash"
        };
        self.request(LimitType::Other, Method::POST, uri, Some(body), false)
            .await?;
        Ok(())
    }

    /// 对齐 Go 版 Put() -> upload()：
    /// 1. create（rapid_upload 开启且 >100KB 时带前 1024 字节 pre_hash；PreHashMatched 后缓存全文件补 proof v1 重试）
    /// 2. 非秒传：按 part_info_list 逐片 PUT（每片重试 3 次，超 50 分钟刷新上传地址）
    /// 3. complete
    ///
    /// 已知大小（input.size>0）时从上传流逐片读取，不整份落盘（对齐 Go StreamSectionReader）；
    /// 大小未知（0）时先落临时文件得到真实大小再分片。
    pub async fn put(&self, dst_dir_fid: &str, input: super::PutInput) -> Result<(), String> {
        let dst = self.norm_fid(dst_dir_fid).to_string();
        let super::PutInput {
            name,
            size: declared_size,
            reader,
            md5: _,
            sha1,
            sha256: _,
            mod_time,
        } = input;
        let tmp_path = temp_file_path();
        let _guard = TempFileGuard(tmp_path.clone());

        let size: u64;
        let mut source: PartSource;
        let mut full_sha1: Option<String> = None;
        let mut pre_hash = String::new();
        if declared_size == 0 {
            let (s, pre, full) = spool_and_sha1(reader, &tmp_path).await?;
            size = s;
            pre_hash = pre;
            full_sha1 = Some(full);
            source = PartSource::File;
        } else {
            size = declared_size;
            source = PartSource::Stream(reader);
        }
        let rapid_upload = self.opts.rapid_upload && size > 100 * 1024;
        if rapid_upload {
            if let PartSource::Stream(r) = &mut source {
                // Go：RangeRead(0, 1024) 算 pre_hash；流不可回退，读出的前缀再拼回流头
                let prefix = read_prefix(r, 1024).await?;
                pre_hash = hex::encode(Sha1::digest(&prefix));
                let rest = std::mem::replace(&mut source, PartSource::File);
                if let PartSource::Stream(rest) = rest {
                    let chained = std::io::Cursor::new(prefix).chain(rest);
                    source = PartSource::Stream(Box::pin(chained));
                }
            }
        }

        let drive_id = self.drive_id.lock().unwrap().clone();
        let part_size = cal_part_size(size);
        let count: u64 = size.div_ceil(part_size);
        // PutInput 带修改时间时保留原文件时间，否则用当前 UTC 时间
        let now = iso_now();
        let mtime = mod_time
            .map(iso_from_unix_secs)
            .unwrap_or_else(|| now.clone());
        let mut create_data = json!({
            "drive_id": drive_id,
            "parent_file_id": dst,
            "name": name,
            "type": "file",
            "check_name_mode": "ignore",
            "local_modified_at": mtime,
            "local_created_at": now,
            "part_info_list": make_part_infos(count),
        });
        // 上层带 sha1 时直接用作全文件哈希（秒传免再算）
        if let Some(h) = sha1.filter(|_| rapid_upload) {
            full_sha1 = Some(h);
        }
        if rapid_upload {
            create_data["size"] = json!(size);
            create_data["pre_hash"] = json!(pre_hash);
        }
        let uri = "/adrive/v1.0/openFile/create";
        let resp = match self
            .request(
                LimitType::Other,
                Method::POST,
                uri,
                Some(create_data.clone()),
                false,
            )
            .await
        {
            Ok(v) => v,
            Err(err) => {
                // 对齐 Go：PreHashMatched -> 取全文件 SHA1 + proof v1 后重试 create
                if !rapid_upload || !err.contains("PreHashMatched") {
                    return Err(err);
                }
                if full_sha1.is_none() {
                    // Go CacheFullAndHash：此时才把整个流缓存到临时文件
                    let src = std::mem::replace(&mut source, PartSource::File);
                    if let PartSource::Stream(r) = src {
                        let (actual, _pre, full) = spool_and_sha1(r, &tmp_path).await?;
                        if actual != size {
                            return Err(format!(
                                "阿里云盘上传流长度不符：声明 {size}，实际 {actual}"
                            ));
                        }
                        full_sha1 = Some(full);
                    }
                }
                let proof_code = self.cal_proof_code(&tmp_path, size).await?;
                if let Some(obj) = create_data.as_object_mut() {
                    obj.remove("pre_hash");
                }
                create_data["proof_version"] = json!("v1");
                create_data["content_hash_name"] = json!("sha1");
                create_data["content_hash"] = json!(full_sha1.clone().unwrap_or_default());
                create_data["proof_code"] = json!(proof_code);
                self.request(LimitType::Other, Method::POST, uri, Some(create_data), false)
                    .await?
            }
        };

        let file_id = json_str(&resp, "file_id");
        let upload_id = json_str(&resp, "upload_id");
        let rapid_hit = resp
            .get("rapid_upload")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !rapid_hit {
            // 2. 普通分片上传
            let mut part_info_list = resp
                .get("part_info_list")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let mut offset: u64 = 0;
            let mut pre_time = Instant::now();
            for i in 0..part_info_list.len() {
                // 超过 50 分钟刷新上传地址（对齐 Go）
                if pre_time.elapsed() > Duration::from_secs(50 * 60) {
                    part_info_list = self
                        .get_upload_url(&drive_id, count, &file_id, &upload_id)
                        .await?;
                    pre_time = Instant::now();
                }
                if i >= part_info_list.len() {
                    break; // 刷新后分片数异常，避免越界
                }
                let upload_url = part_info_list[i]
                    .get("upload_url")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if upload_url.is_empty() {
                    return Err(format!("阿里云盘未返回第 {} 片的上传地址", i + 1));
                }
                let remain = size.saturating_sub(offset);
                if remain == 0 {
                    break;
                }
                let this_len = std::cmp::min(part_size, remain);
                // 每片只读一次（流式读或按偏移读临时文件），重试复用内存中的分片
                let data = match &mut source {
                    PartSource::Stream(r) => read_stream_part(r, this_len).await?,
                    PartSource::File => read_temp_part(&tmp_path, offset, this_len).await?,
                };
                // 对齐 Go：每片重试 3 次（退避 1s/2s）
                let mut last_err = String::new();
                for attempt in 0..3u32 {
                    if attempt > 0 {
                        tokio::time::sleep(Duration::from_secs(1 << (attempt - 1))).await;
                    }
                    match self.upload_part(&upload_url, data.clone()).await {
                        Ok(()) => {
                            last_err.clear();
                            break;
                        }
                        Err(e) => last_err = e,
                    }
                }
                if !last_err.is_empty() {
                    return Err(last_err);
                }
                offset += part_size;
            }
        }
        // 3. complete
        let body = json!({
            "drive_id": drive_id,
            "file_id": file_id,
            "upload_id": upload_id,
        });
        self.request(
            LimitType::Other,
            Method::POST,
            "/adrive/v1.0/openFile/complete",
            Some(body),
            false,
        )
        .await?;
        Ok(())
    }

    /// 对齐 Go getUploadUrl()：分片上传地址过期时重新获取
    async fn get_upload_url(
        &self,
        drive_id: &str,
        count: u64,
        file_id: &str,
        upload_id: &str,
    ) -> Result<Vec<Value>, String> {
        let body = json!({
            "drive_id": drive_id,
            "file_id": file_id,
            "part_info_list": make_part_infos(count),
            "upload_id": upload_id,
        });
        let resp = self
            .request(
                LimitType::Other,
                Method::POST,
                "/adrive/v1.0/openFile/getUploadUrl",
                Some(body),
                false,
            )
            .await?;
        Ok(resp
            .get("part_info_list")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default())
    }

    /// 对齐 Go uploadPart()：PUT 分片到 OSS 上传地址，200/409 均算成功；internal_upload 时换内网地址
    async fn upload_part(&self, upload_url: &str, data: Vec<u8>) -> Result<(), String> {
        let url = if self.opts.internal_upload {
            upload_url.replace(UPLOAD_PUBLIC_PREFIX, UPLOAD_INTERNAL_PREFIX)
        } else {
            upload_url.to_string()
        };
        let resp = self
            .http
            .put(&url)
            .body(data)
            .send()
            .await
            .map_err(|e| format!("阿里云盘分片上传失败: {e}"))?;
        let status = resp.status().as_u16();
        if status != 200 && status != 409 {
            let text = resp.text().await.unwrap_or_default();
            return Err(format!(
                "阿里云盘分片上传返回异常状态 {status}: {}",
                trunc(&text, 200)
            ));
        }
        Ok(())
    }

    /// 对齐 Go calProofCode()：按 proof 区间从临时文件读 8 字节做 base64
    async fn cal_proof_code(&self, tmp_path: &Path, size: u64) -> Result<String, String> {
        let (start, end) = proof_range(&self.access_token(), size)?;
        let data = read_temp_part(tmp_path, start, end - start).await?;
        Ok(base64::engine::general_purpose::STANDARD.encode(&data))
    }
}

/// 对齐 Go getSub()：取 JWT payload 中的 sub。
/// Go 用 base64.RawStdEncoding（标准字母表、无填充）；JWT 规范是 base64url 无填充，
/// 两种字母表都尝试（先 Go 的 RawStd，再 RawURL），并容忍末尾 '=' 填充。
fn get_sub(token: &str) -> Result<String, String> {
    let segs: Vec<&str> = token.split('.').collect();
    if segs.len() != 3 {
        return Err("not a jwt token because of invalid segments".into());
    }
    let payload = segs[1].trim_end_matches('=');
    let bytes = base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(payload)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload))
        .map_err(|_| "failed to decode jwt token".to_string())?;
    let v: Value =
        serde_json::from_slice(&bytes).map_err(|_| "failed to decode jwt token".to_string())?;
    // Go utils.Json.Get(bs, "sub").ToString()：非字符串时按 JSON 文本
    Ok(match v.get("sub") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    })
}

fn json_str(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string()
}

/// 小写扩展名（Go utils.Ext）
fn file_ext(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((_, ext)) => ext.to_lowercase(),
        None => String::new(),
    }
}

fn urlencoding(s: &str) -> String {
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

// ---------- 写操作辅助 ----------

/// 从上传流读最多 n 字节前缀（不足 n 时读到 EOF 为止）
async fn read_prefix(
    r: &mut Pin<Box<dyn AsyncRead + Send>>,
    n: usize,
) -> Result<Vec<u8>, String> {
    let mut buf = vec![0u8; n];
    let mut filled = 0usize;
    while filled < n {
        let k = r
            .read(&mut buf[filled..])
            .await
            .map_err(|e| format!("阿里云盘读取上传流失败: {e}"))?;
        if k == 0 {
            break;
        }
        filled += k;
    }
    buf.truncate(filled);
    Ok(buf)
}

/// 从上传流顺序读取一个分片（必须读满 len 字节）
async fn read_stream_part(
    r: &mut Pin<Box<dyn AsyncRead + Send>>,
    len: u64,
) -> Result<Vec<u8>, String> {
    let mut buf = vec![0u8; len as usize];
    r.read_exact(&mut buf)
        .await
        .map_err(|e| format!("阿里云盘读取上传流分片失败（流长度可能小于声明大小）: {e}"))?;
    Ok(buf)
}

/// 对齐 Go makePartInfos()：part_number 从 1 开始
fn make_part_infos(count: u64) -> Vec<Value> {
    (0..count)
        .map(|i| json!({ "part_number": (i + 1) as i64 }))
        .collect()
}

/// 对齐 Go calPartSize()：默认 20MB，按文件大小逐档加大（最大 5GB）
fn cal_part_size(size: u64) -> u64 {
    const MB: u64 = 1024 * 1024;
    const GB: u64 = 1024 * 1024 * 1024;
    const TB: u64 = 1024 * 1024 * 1024 * 1024;
    let mut part_size: u64 = 20 * MB;
    if size > part_size {
        if size > TB {
            part_size = 5 * GB;
        } else if size > 768 * GB {
            part_size = 109_951_163;
        } else if size > 512 * GB {
            part_size = 82_463_373;
        } else if size > 384 * GB {
            part_size = 54_975_582;
        } else if size > 256 * GB {
            part_size = 41_231_687;
        } else if size > 128 * GB {
            part_size = 27_487_791;
        }
    }
    part_size
}

/// 对齐 Go getProofRange()：md5(accessToken) 前 16 个 hex 字符定位 proof 区间 [index, index+8)
fn proof_range(input: &str, size: u64) -> Result<(u64, u64), String> {
    if size == 0 {
        return Ok((0, 0));
    }
    let md5hex = format!("{:x}", md5::Md5::digest(input.as_bytes()));
    let tmp_int = u64::from_str_radix(&md5hex[0..16], 16)
        .map_err(|e| format!("计算 proof 区间失败: {e}"))?;
    let index = tmp_int % size;
    let start = index;
    let end = std::cmp::min(index + 8, size);
    Ok((start, end))
}

/// 当前 UTC 时间，格式对齐 Go "2006-01-02T15:04:05.000Z"
fn iso_now() -> String {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;
    iso_from_unix_ms(now_ms)
}

/// unix 秒 -> 阿里 ISO 格式（含毫秒 UTC）
fn iso_from_unix_secs(secs: i64) -> String {
    iso_from_unix_ms(secs * 1000)
}

fn iso_from_unix_ms(now_ms: i64) -> String {
    let ms = now_ms.rem_euclid(1000);
    let secs = now_ms.div_euclid(1000);
    let (days, sec_of_day) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{ms:03}Z",
        sec_of_day / 3600,
        sec_of_day % 3600 / 60,
        sec_of_day % 60
    )
}

/// Howard Hinnant civil_from_days（days_from_civil 的逆）
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// 临时文件守卫：Drop 时必定删除临时文件（无论成功失败路径）
struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn temp_file_path() -> PathBuf {
    std::env::temp_dir().join(format!("openlist-rs-ali-{}", Uuid::new_v4()))
}

/// 从临时文件按偏移读一段（分片上传 / proof_code 用）
async fn read_temp_part(path: &Path, offset: u64, len: u64) -> Result<Vec<u8>, String> {
    let mut f = tokio::fs::File::open(path)
        .await
        .map_err(|e| format!("阿里云盘打开临时文件失败: {e}"))?;
    f.seek(std::io::SeekFrom::Start(offset))
        .await
        .map_err(|e| format!("阿里云盘临时文件 seek 失败: {e}"))?;
    let mut buf = vec![0u8; len as usize];
    f.read_exact(&mut buf)
        .await
        .map_err(|e| format!("阿里云盘读取临时文件分片失败: {e}"))?;
    Ok(buf)
}

/// 把上传流落到临时文件，单趟同时计算：
/// - 整文件 SHA1（秒传 content_hash）
/// - 前 1024 字节 SHA1（秒传 pre_hash）
async fn spool_and_sha1(
    mut reader: std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>,
    path: &Path,
) -> Result<(u64, String, String), String> {
    let mut f = tokio::fs::File::create(path)
        .await
        .map_err(|e| format!("阿里云盘创建临时文件失败: {e}"))?;
    let mut full = Sha1::new();
    let mut pre = Sha1::new();
    let mut fed_pre: u64 = 0;
    let mut total: u64 = 0;
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .await
            .map_err(|e| format!("阿里云盘读取上传流失败: {e}"))?;
        if n == 0 {
            break;
        }
        f.write_all(&buf[..n])
            .await
            .map_err(|e| format!("阿里云盘写入临时文件失败: {e}"))?;
        full.update(&buf[..n]);
        if fed_pre < 1024 {
            let take = std::cmp::min(n as u64, 1024 - fed_pre) as usize;
            pre.update(&buf[..take]);
            fed_pre += take as u64;
        }
        total += n as u64;
    }
    f.flush()
        .await
        .map_err(|e| format!("阿里云盘临时文件落盘失败: {e}"))?;
    Ok((total, hex::encode(pre.finalize()), hex::encode(full.finalize())))
}

/// 按字符截断，避免多字节字符串按字节切片 panic
fn trunc(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

// ---------- 定时刷新（Driver 统一接口）+ 自定义操作 ----------

impl AliyundriveOpen {
    /// 后台定时刷新入口：access_token 临期自动续期
    pub async fn refresh_token_now(&self) -> Result<(), String> {
        self.refresh_token().await
    }

    /// 自定义操作（对齐 Go Other：video_preview / xbyvideo_preview 等）
    /// args: {"method": "video_preview", "file_id": "...", "image_size": ...}
    pub async fn other(
        &self,
        method: &str,
        _query: &Value,
        _header: &Value,
        body: &Value,
    ) -> Result<Value, String> {
        match method {
            "video_preview" | "xbyvideo_preview" => {
                let file_id = body
                    .get("file_id")
                    .or_else(|| _query.get("file_id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if file_id.is_empty() {
                    return Err("缺少 file_id".into());
                }
                let drive_id = self.drive_id.lock().unwrap().clone();
                let api = "/adrive/v1.0/openFile/get_video_preview_playinfo";
                let mut data = json!({
                    "drive_id": drive_id,
                    "file_id": file_id,
                    "category": "live_transcoding",
                    "url_expire_sec": 14400,
                });
                if let Some(template) = body.get("template_id").and_then(|v| v.as_str()) {
                    data["template_id"] = json!(template);
                }
                if let Some(isz) = body.get("image_size").and_then(|v| v.as_i64()) {
                    data["image_size"] = json!(isz);
                }
                self.request(LimitType::Other, Method::POST, api, Some(data), false)
                    .await
            }
            _ => Err(format!("不支持的自定义操作: {method}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{cal_part_size, file_ext, get_sub, iso_to_ms, proof_range};
    use base64::Engine;

    #[test]
    fn test_iso_to_ms() {
        // 2024-01-02T15:04:05.000Z = 1704207845000
        assert_eq!(iso_to_ms("2024-01-02T15:04:05.000Z"), Some(1704207845000));
        // 1970-01-01T00:00:00Z
        assert_eq!(iso_to_ms("1970-01-01T00:00:00Z"), Some(0));
        // +08:00 时区（23:04:05+08:00 = 15:04:05Z）
        assert_eq!(
            iso_to_ms("2024-01-02T23:04:05.000+08:00"),
            Some(1704207845000)
        );
    }

    #[test]
    fn test_get_sub() {
        // payload 含 base64url 专用字符时 STANDARD 解码会失败，需回落到 URL_SAFE_NO_PAD
        let payload = r#"{"sub":"abc>>>???","exp":1}"#;
        let url = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload);
        let tok = format!("h.{url}.s");
        assert_eq!(get_sub(&tok).unwrap(), "abc>>>???");
        let std = base64::engine::general_purpose::STANDARD.encode(r#"{"sub":"x"}"#);
        assert_eq!(get_sub(&format!("h.{std}.s")).unwrap(), "x");
        assert!(get_sub("not-a-jwt").is_err());
    }

    #[test]
    fn test_helpers() {
        assert_eq!(cal_part_size(1), 20 * 1024 * 1024);
        assert_eq!(file_ext("a.LIVP"), "livp");
        assert_eq!(file_ext("noext"), "");
        let (s, e) = proof_range("token", 5).unwrap();
        assert!(s < 5 && e <= 5 && e > s);
        assert_eq!(proof_range("token", 0).unwrap(), (0, 0));
    }
}
