//! 百度网盘驱动（对齐 Go 版 drivers/baidu_netdisk，官方 openapi 通道）
//!
//! - 授权：refresh_token 刷新 access_token（默认走 olist 在线刷新 API；
//!   use_online_api=false 时用自有 client_id/client_secret 走 openapi.baidu.com 本地 OAuth 刷新）
//! - 列目录：GET /rest/2.0/xpan/file?method=list（按路径，start/limit 分页，order/desc 可配）
//! - 下载：download_api = official / crack / crack_video（对齐 Go Link 分派）
//!   - official：/xpan/multimedia?method=filemetas&dlink=1，追加 access_token 后取 302，UA "pan.baidu.com"
//!   - crack：/api/filemetas?target=[path]&dlink=1&web=5&origin=dlna，UA custom_crack_ua
//!   - crack_video：/api/mediainfo?type=VideoURL...，UA custom_crack_ua
//! - 写操作：POST /rest/2.0/xpan/file?method=filemanager（rename/move/copy/delete）、
//!   method=create（建目录/建文件）
//! - 上传：precreate -> superfile2 并发分片上传（分片大小按会员等级 getSliceSize，
//!   上传域名 locateupload 动态获取，单片失败重试 3 次，uploadid 过期重新 precreate，
//!   失败时按 content-md5 保存进度供下次断点续传）-> create
//! - 容量：GET /api/quota（space_info，对齐 Go GetDetails）

use super::DownloadInfo;
use crate::config::{Credential, Entry, Store};
use futures_util::StreamExt;
use md5::{Digest, Md5};
use reqwest::{Client, ClientBuilder, Method, redirect};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio_util::io::ReaderStream;
use uuid::Uuid;

const API: &str = "https://pan.baidu.com/rest/2.0";
/// 对齐 Go 版 APIAddress 默认值
const ONLINE_REFRESH_API: &str = "https://api.oplist.org/baiduyun/renewapi";
/// 对齐 Go 版 _refreshToken 本地 OAuth 刷新地址
const OAUTH_TOKEN_API: &str = "https://openapi.baidu.com/oauth/2.0/token";
const DOWNLOAD_UA: &str = "pan.baidu.com";
/// 对齐 Go 版 UPLOAD_FALLBACK_API（UploadAPI 默认值）
const UPLOAD_FALLBACK_API: &str = "https://d.pcs.baidu.com";
/// 对齐 Go 版 requestForUploadUrl 的 apiUrl
const LOCATE_UPLOAD_API: &str = "https://d.pcs.baidu.com/rest/2.0/pcs/file";
const MB: u64 = 1024 * 1024;
/// 对齐 Go 版 DefaultSliceSize / VipSliceSize / SVipSliceSize / MaxSliceNum / SliceStep
const DEFAULT_SLICE_SIZE: u64 = 4 * MB;
const VIP_SLICE_SIZE: u64 = 16 * MB;
const SVIP_SLICE_SIZE: u64 = 32 * MB;
const MAX_SLICE_NUM: u64 = 2048;
const SLICE_STEP: u64 = MB;
/// 对齐 Go 版 Put 内 SliceSize 常量（slice-md5 只算前 256KB）
const SLICE_MD5_SIZE: u64 = 256 * 1024;
/// 对齐 Go 版 DEFAULT_UPLOAD_SLICE_TIMEOUT（单分片上传超时 60s）
const DEFAULT_UPLOAD_SLICE_TIMEOUT: u64 = 60;
/// 对齐 Go 版 UPLOAD_RETRY_COUNT / UPLOAD_RETRY_WAIT_TIME(1s) / UPLOAD_RETRY_MAX_WAIT_TIME(5s)
const UPLOAD_RETRY_COUNT: u32 = 3;
const UPLOAD_RETRY_MAX_WAIT_SECS: u64 = 5;
/// 断点续传进度在内存中的保留时长（Go 版存于进程内缓存）
const UPLOAD_PROGRESS_TTL: Duration = Duration::from_secs(24 * 3600);
/// 对齐 Go 版 ErrUploadIDExpired（uploadid 失效哨兵错误）
const ERR_UPLOADID_EXPIRED: &str = "uploadid expired";
/// 对齐 Go 版 request()：这些 errno 触发 token 刷新
const TOKEN_ERRNOS: [i64; 4] = [111, -6, 20016, 20017];

/// 百度网盘可选配置（对齐 Go 版 Addition；通过 `with_options` 注入，不改 new() 签名）
#[derive(Debug, Clone)]
pub struct BaiduNetdiskOptions {
    /// name / time / size（Go 默认 name）
    pub order_by: String,
    /// asc / desc（Go 默认 asc）
    pub order_direction: String,
    /// official / crack / crack_video（Go 默认 official）
    pub download_api: String,
    /// true = 走在线刷新 API（Go 默认 true）
    pub use_online_api: bool,
    /// 在线刷新 API 地址
    pub api_address: String,
    /// 本地 OAuth 刷新用（use_online_api=false 时必填）
    pub client_id: String,
    pub client_secret: String,
    /// crack / crack_video 下载 UA（Go 默认 netdisk）
    pub custom_crack_ua: String,
    /// 上传并发（1..=32，Go 默认 3）
    pub upload_thread: u32,
    /// 单分片上传超时秒数（Go 默认 60）
    pub upload_slice_timeout: u64,
    /// 上传域名（动态获取失败时的兜底，Go 默认 https://d.pcs.baidu.com）
    pub upload_api: String,
    /// 是否通过 locateupload 动态获取上传域名（Go 默认 true）
    pub use_dynamic_upload_api: bool,
    /// 自定义分片大小（字节，0 = 自动；仅会员生效）
    pub custom_upload_part_size: u64,
    /// 低带宽上传模式（会员按文件大小选择最小可用分片）
    pub low_bandwith_upload_mode: bool,
    /// 只列出视频文件（及目录）
    pub only_list_video_file: bool,
}

impl Default for BaiduNetdiskOptions {
    fn default() -> Self {
        BaiduNetdiskOptions {
            order_by: "name".into(),
            order_direction: "asc".into(),
            download_api: "official".into(),
            use_online_api: true,
            api_address: ONLINE_REFRESH_API.into(),
            client_id: String::new(),
            client_secret: String::new(),
            custom_crack_ua: "netdisk".into(),
            upload_thread: 3,
            upload_slice_timeout: DEFAULT_UPLOAD_SLICE_TIMEOUT,
            upload_api: UPLOAD_FALLBACK_API.into(),
            use_dynamic_upload_api: true,
            custom_upload_part_size: 0,
            low_bandwith_upload_mode: false,
            only_list_video_file: false,
        }
    }
}

impl BaiduNetdiskOptions {
    /// 对齐 Go 版 Init() 的参数归一（线程数 1..=32、UploadAPI 解析失败回退等）
    fn normalized(mut self) -> Self {
        self.upload_thread = self.upload_thread.clamp(1, 32);
        let api = self.upload_api.trim().trim_end_matches('/').to_string();
        self.upload_api = if api.is_empty() || url::Url::parse(&api).is_err() {
            UPLOAD_FALLBACK_API.to_string()
        } else {
            api
        };
        if !matches!(
            self.download_api.as_str(),
            "official" | "crack" | "crack_video"
        ) {
            self.download_api = "official".into();
        }
        if self.custom_crack_ua.trim().is_empty() {
            self.custom_crack_ua = "netdisk".into();
        }
        if self.upload_slice_timeout == 0 {
            self.upload_slice_timeout = DEFAULT_UPLOAD_SLICE_TIMEOUT;
        }
        self.api_address = self.api_address.trim().to_string();
        self
    }
}

/// create() 参数结构体（参数对齐 Go 版 create(path, size, isdir, uploadid, blockList, mtime, ctime)）
struct CreateArgs<'a> {
    path: &'a str,
    size: u64,
    isdir: i32,
    uploadid: &'a str,
    block_list: &'a str,
    mtime: i64,
    ctime: i64,
}

/// precreate() 参数结构体（参数对齐 Go 版 precreate(path, size, blockList, contentMd5, sliceMd5, ctime, mtime)）
struct PrecreateArgs<'a> {
    path: &'a str,
    size: u64,
    block_list_str: &'a str,
    content_md5: &'a str,
    slice_md5: &'a str,
    ctime: i64,
    mtime: i64,
}

/// 单分片上传共享上下文
#[derive(Clone, Copy)]
struct SliceCtx<'a> {
    upload_url: &'a str,
    path: &'a str,
    uploadid: &'a str,
    file_name: &'a str,
    tmp_path: &'a Path,
}

/// upload_parts() 参数结构体（对齐 Go 版 uploadLoop 内部入参）
struct UploadPartsArgs<'a> {
    ctx: SliceCtx<'a>,
    count: u64,
    slice_size: u64,
    last_block_size: u64,
    pending: &'a mut [i64],
}

/// 断点续传进度（对齐 Go 版 base.SaveUploadProgress 保存的 PrecreateResp）
#[derive(Clone)]
struct SavedProgress {
    uploadid: String,
    block_list: Vec<i64>,
    upload_url: String,
    saved_at: Instant,
}

pub struct BaiduNetdisk {
    account_id: String,
    http: Client,
    http_no_redirect: Client,
    refresh_token: Mutex<String>,
    access_token: Mutex<String>,
    store: Arc<Store>,
    opts: BaiduNetdiskOptions,
    /// 会员类型：0 普通用户、1 普通会员、2 超级会员（对齐 Go vipType，Init 时由 uinfo 获取）
    vip_type: AtomicI64,
    /// token 刷新单飞锁（并发请求同时遇到 token 失效时只刷新一次）
    refresh_lock: tokio::sync::Mutex<()>,
    /// 上传进度缓存：key = 路径 + content-md5 + 分片大小
    upload_progress: Mutex<HashMap<String, SavedProgress>>,
}

impl BaiduNetdisk {
    pub fn new(
        account_id: &str,
        refresh_token: String,
        access_token: String,
        store: Arc<Store>,
    ) -> Self {
        BaiduNetdisk {
            account_id: account_id.to_string(),
            http: Client::new(),
            http_no_redirect: ClientBuilder::new()
                .redirect(redirect::Policy::none())
                .build()
                .unwrap(),
            refresh_token: Mutex::new(refresh_token),
            access_token: Mutex::new(access_token),
            store,
            opts: BaiduNetdiskOptions::default(),
            vip_type: AtomicI64::new(0),
            refresh_lock: tokio::sync::Mutex::new(()),
            upload_progress: Mutex::new(HashMap::new()),
        }
    }

    /// 注入可选配置（对齐 Go 版 Addition）
    pub fn with_options(mut self, opts: BaiduNetdiskOptions) -> Self {
        self.opts = opts.normalized();
        self
    }

    fn save_tokens(&self, refresh: &str, access: &str) {
        *self.refresh_token.lock().unwrap() = refresh.to_string();
        *self.access_token.lock().unwrap() = access.to_string();
        let (r, a) = (refresh.to_string(), access.to_string());
        let id = self.account_id.clone();
        self.store.update_credential(&id, |cred| {
            if let Credential::BaiduNetdisk {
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

    /// 对齐 Go 版 refreshToken()：仅当返回 EmptyToken（本地 OAuth 未返回 refresh_token）时再试一次
    async fn refresh_token(&self) -> Result<(), String> {
        match self.refresh_token_once().await {
            Err((true, _)) => self.refresh_token_once().await.map_err(|(_, e)| e),
            other => other.map_err(|(_, e)| e),
        }
    }

    /// 对齐 Go 版 _refreshToken()。错误元组第一个元素 = 是否为 EmptyToken
    async fn refresh_token_once(&self) -> Result<(), (bool, String)> {
        let cur = self.refresh_token.lock().unwrap().clone();
        // 在线 API 刷新（无需 ClientID / ClientSecret）
        if self.opts.use_online_api && !self.opts.api_address.is_empty() {
            let resp = self
                .http
                .get(&self.opts.api_address)
                .query(&[
                    ("refresh_ui", cur.as_str()),
                    ("server_use", "true"),
                    ("driver_txt", "baiduyun_go"),
                ])
                .send()
                .await
                .map_err(|e| (false, format!("刷新百度网盘 token 失败: {e}")))?;
            let v: Value = resp
                .json()
                .await
                .map_err(|e| (false, format!("刷新响应解析失败: {e}")))?;
            let refresh = str_field(&v, "refresh_token");
            let access = str_field(&v, "access_token");
            if refresh.is_empty() || access.is_empty() {
                let text = str_field(&v, "text");
                if !text.is_empty() {
                    return Err((false, format!("刷新百度网盘 token 失败: {text}")));
                }
                return Err((
                    false,
                    "在线 API 返回空 token，refresh_token 可能有误或已失效".into(),
                ));
            }
            self.save_tokens(&refresh, &access);
            return Ok(());
        }
        // 本地 OAuth 刷新
        if self.opts.client_id.is_empty() || self.opts.client_secret.is_empty() {
            return Err((false, "未配置 client_id / client_secret（use_online_api=false 时必填）".into()));
        }
        let resp = self
            .http
            .get(OAUTH_TOKEN_API)
            .query(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", cur.as_str()),
                ("client_id", self.opts.client_id.as_str()),
                ("client_secret", self.opts.client_secret.as_str()),
            ])
            .send()
            .await
            .map_err(|e| (false, format!("刷新百度网盘 token 失败: {e}")))?;
        let v: Value = resp
            .json()
            .await
            .map_err(|e| (false, format!("刷新响应解析失败: {e}")))?;
        let err = str_field(&v, "error");
        if !err.is_empty() {
            let desc = str_field(&v, "error_description");
            return Err((false, format!("{err} : {desc}")));
        }
        let refresh = str_field(&v, "refresh_token");
        if refresh.is_empty() {
            return Err((true, "百度网盘 OAuth 返回空 refresh_token".into()));
        }
        let access = str_field(&v, "access_token");
        self.save_tokens(&refresh, &access);
        Ok(())
    }

    /// 单飞刷新：若别的请求已经刷新过（token 已变化）则不再重复刷新
    async fn refresh_if_unchanged(&self, used_token: &str) -> Result<(), String> {
        let _g = self.refresh_lock.lock().await;
        if self.access_token() != used_token {
            return Ok(());
        }
        self.refresh_token().await
    }

    /// 对齐 Go 版 request()：retry.Do 最多 3 次（BackOff 1s/2s，网络错误也重试）；
    /// errno 111/-6/20016/20017 刷新 token（刷新失败不可恢复，直接返回）后重试；
    /// crack_video 模式下 errno 31023 视为成功。method / query / form 在重试时原样保留。
    async fn request(
        &self,
        method: Method,
        url: &str,
        params: &[(String, String)],
        form: Option<&[(String, String)]>,
    ) -> Result<Value, String> {
        let mut last_err = String::new();
        for attempt in 0..3u32 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_secs(1u64 << (attempt - 1))).await;
            }
            let token = self.access_token();
            let mut req = self
                .http
                .request(method.clone(), url)
                .query(&[("access_token", token.as_str())])
                .query(params);
            if let Some(f) = form {
                req = req.form(f);
            }
            let resp = match req.send().await {
                Ok(r) => r,
                Err(e) => {
                    last_err = format!("请求失败: {e}");
                    continue;
                }
            };
            let text = match resp.text().await {
                Ok(t) => t,
                Err(e) => {
                    last_err = format!("读取响应失败: {e}");
                    continue;
                }
            };
            let v: Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(e) => {
                    last_err = format!("响应解析失败: {e}");
                    continue;
                }
            };
            // 对齐 Go：utils.Json.Get(body, "errno").ToInt()，缺失视为 0
            let errno = v.get("errno").and_then(|x| x.as_i64()).unwrap_or(0);
            if errno == 0 {
                return Ok(v);
            }
            if TOKEN_ERRNOS.contains(&errno) {
                self.refresh_if_unchanged(&token).await?;
            }
            if errno == 31023 && self.opts.download_api == "crack_video" {
                return Ok(v);
            }
            last_err = format!(
                "百度网盘接口错误(errno={errno})，详见 https://pan.baidu.com/union/doc/"
            );
        }
        Err(last_err)
    }

    async fn get(&self, pathname: &str, params: &[(String, String)]) -> Result<Value, String> {
        self.request(Method::GET, &format!("{API}{pathname}"), params, None)
            .await
    }

    /// 对齐 Go 版 postForm()
    async fn post_form(
        &self,
        pathname: &str,
        params: &[(String, String)],
        form: &[(String, String)],
    ) -> Result<Value, String> {
        self.request(Method::POST, &format!("{API}{pathname}"), params, Some(form))
            .await
    }

    /// 对齐 Go 版 Init()：GET /xpan/nas?method=uinfo 验证 token 并读取 vip_type
    pub async fn validate(&self) -> Result<(), String> {
        if self.access_token().is_empty() {
            self.refresh_token().await?;
        }
        let v = self
            .get("/xpan/nas", &[("method".into(), "uinfo".into())])
            .await?;
        let vip = v
            .get("vip_type")
            .and_then(|x| {
                x.as_i64()
                    .or_else(|| x.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
            })
            .unwrap_or(0);
        self.vip_type.store(vip, Ordering::Relaxed);
        Ok(())
    }

    /// 对齐 Go 版 getFiles()：目录 fid 即网盘路径，start/limit 分页
    pub async fn list(&self, dir: &str) -> Result<Vec<Entry>, String> {
        // 根目录为 "/"（Go 版 DefaultRoot）；旧配置里可能存了兜底值 "0"
        let dir = normalize_fid(dir);
        let mut files = Vec::new();
        let mut start: i64 = 0;
        let limit: i64 = 1000;
        loop {
            let mut params: Vec<(String, String)> = vec![
                ("method".into(), "list".into()),
                ("dir".into(), dir.to_string()),
                ("web".into(), "web".into()),
            ];
            // 对齐 Go：OrderBy 非空才传 order，desc 时追加 desc=1
            if !self.opts.order_by.is_empty() {
                params.push(("order".into(), self.opts.order_by.clone()));
                if self.opts.order_direction == "desc" {
                    params.push(("desc".into(), "1".into()));
                }
            }
            params.push(("start".into(), start.to_string()));
            params.push(("limit".into(), limit.to_string()));
            let resp = self.get("/xpan/file", &params).await?;
            let list = resp
                .get("list")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            if list.is_empty() {
                break;
            }
            for f in &list {
                let is_dir = f.get("isdir").and_then(|v| v.as_i64()).unwrap_or(0) == 1;
                // 对齐 Go OnlyListVideoFile：只保留目录与 category==1（视频）
                if self.opts.only_list_video_file {
                    let category = f.get("category").and_then(|v| v.as_i64()).unwrap_or(0);
                    if !is_dir && category != 1 {
                        continue;
                    }
                }
                let path = f.get("path").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let fs_id = f.get("fs_id").and_then(|v| v.as_i64()).unwrap_or(0);
                let mut name = f
                    .get("server_filename")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                // 对齐 Go fileToObj：server_filename 为空时取路径 base
                if name.is_empty() {
                    name = path.rsplit('/').next().unwrap_or("").to_string();
                }
                files.push(Entry {
                    // fid = 完整路径（下载/列目录都以路径为键）
                    fid: path,
                    name,
                    size: f.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
                    is_dir,
                    updated_at: f.get("server_mtime").and_then(|v| v.as_i64()).map(|s| s * 1000),
                    etag: None,
                    s3_key_flag: None,
                    file_type: None,
                    // 下载 filemetas / mediainfo 需要 fs_id
                    extra: Some(json!({ "fsid": fs_id.to_string() })),
                });
            }
            if (list.len() as i64) < limit {
                break;
            }
            start += limit;
        }
        Ok(files)
    }

    /// 对齐 Go 版 Link()：按 download_api 分派
    pub async fn download(&self, e: &Entry) -> Result<DownloadInfo, String> {
        match self.opts.download_api.as_str() {
            "crack" => self.link_crack(e).await,
            "crack_video" => self.link_crack_video(e).await,
            _ => self.link_official(e).await,
        }
    }

    /// 对齐 Go 版 linkOfficial()
    async fn link_official(&self, e: &Entry) -> Result<DownloadInfo, String> {
        let fsid = entry_fsid(e);
        if fsid.is_empty() {
            return Err("缺少文件 fs_id（请从文件列表发起下载）".into());
        }
        let params = vec![
            ("method".into(), "filemetas".into()),
            ("fsids".into(), format!("[{fsid}]")),
            ("dlink".into(), "1".into()),
        ];
        let resp = self.get("/xpan/multimedia", &params).await?;
        let dlink = resp
            .pointer("/list/0/dlink")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if dlink.is_empty() {
            return Err("百度网盘未返回 dlink".into());
        }
        let u = format!("{}&access_token={}", dlink, urlencode(&self.access_token()));
        // 跟随一次 302 拿真实直链
        let res = self
            .http_no_redirect
            .head(&u)
            .header("User-Agent", DOWNLOAD_UA)
            .send()
            .await
            .map_err(|e| format!("获取直链失败: {e}"))?;
        let final_url = res
            .headers()
            .get("location")
            .and_then(|l| l.to_str().ok())
            .unwrap_or(&u)
            .to_string();
        Ok(DownloadInfo {
            url: final_url,
            headers: vec![("User-Agent".into(), DOWNLOAD_UA.into())],
            proxy: true,
            local_path: None,
            ..Default::default()
        })
    }

    /// 对齐 Go 版 linkCrack()：GET https://pan.baidu.com/api/filemetas
    async fn link_crack(&self, e: &Entry) -> Result<DownloadInfo, String> {
        let target = serde_json::to_string(&[e.fid.as_str()]).unwrap_or_default();
        let params: Vec<(String, String)> = vec![
            ("target".into(), target),
            ("dlink".into(), "1".into()),
            ("web".into(), "5".into()),
            ("origin".into(), "dlna".into()),
        ];
        let v = self
            .request(Method::GET, "https://pan.baidu.com/api/filemetas", &params, None)
            .await?;
        let dlink = v
            .pointer("/info/0/dlink")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        if dlink.is_empty() {
            return Err("百度网盘（crack）未返回 dlink".into());
        }
        Ok(DownloadInfo {
            url: dlink,
            headers: vec![("User-Agent".into(), self.opts.custom_crack_ua.clone())],
            proxy: true,
            local_path: None,
            ..Default::default()
        })
    }

    /// 对齐 Go 版 linkCrackVideo()：GET https://pan.baidu.com/api/mediainfo
    async fn link_crack_video(&self, e: &Entry) -> Result<DownloadInfo, String> {
        let fsid = entry_fsid(e);
        let params: Vec<(String, String)> = vec![
            ("type".into(), "VideoURL".into()),
            ("path".into(), e.fid.clone()),
            ("fs_id".into(), fsid),
            ("devuid".into(), "0%1".into()),
            ("clienttype".into(), "1".into()),
            ("channel".into(), "android_15_25010PN30C_bd-netdisk_1523a".into()),
            ("nom3u8".into(), "1".into()),
            ("dlink".into(), "1".into()),
            ("media".into(), "1".into()),
            ("origin".into(), "dlna".into()),
        ];
        let v = self
            .request(Method::GET, "https://pan.baidu.com/api/mediainfo", &params, None)
            .await?;
        let dlink = v
            .pointer("/info/dlink")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        if dlink.is_empty() {
            return Err("百度网盘（crack_video）未返回 dlink".into());
        }
        Ok(DownloadInfo {
            url: dlink,
            headers: vec![("User-Agent".into(), self.opts.custom_crack_ua.clone())],
            proxy: true,
            local_path: None,
            ..Default::default()
        })
    }

    /// 对齐 Go 版 quota() / GetDetails()：返回 (used, total) 字节数
    #[allow(dead_code)]
    pub async fn space_info(&self) -> Result<(u64, u64), String> {
        let v = self
            .request(Method::GET, "https://pan.baidu.com/api/quota", &[], None)
            .await?;
        let total = v.get("total").and_then(|x| x.as_u64()).unwrap_or(0);
        let used = v.get("used").and_then(|x| x.as_u64()).unwrap_or(0);
        Ok((used, total))
    }

    /// 对齐 Go 版 create()：POST /xpan/file?method=create
    async fn create(&self, args: CreateArgs<'_>) -> Result<Value, String> {
        let CreateArgs {
            path,
            size,
            isdir,
            uploadid,
            block_list,
            mtime,
            ctime,
        } = args;
        let params = vec![("method".to_string(), "create".to_string())];
        let mut form = vec![
            ("path".to_string(), path.to_string()),
            ("size".to_string(), size.to_string()),
            ("isdir".to_string(), isdir.to_string()),
            ("rtype".to_string(), "3".to_string()),
        ];
        if mtime != 0 && ctime != 0 {
            join_time(&mut form, ctime, mtime);
        }
        if !uploadid.is_empty() {
            form.push(("uploadid".to_string(), uploadid.to_string()));
        }
        if !block_list.is_empty() {
            form.push(("block_list".to_string(), block_list.to_string()));
        }
        self.post_form("/xpan/file", &params, &form).await
    }

    /// 对齐 Go 版 manage()：POST /xpan/file?method=filemanager&opera=..
    async fn manage(&self, opera: &str, filelist: Value) -> Result<(), String> {
        let params = vec![
            ("method".to_string(), "filemanager".to_string()),
            ("opera".to_string(), opera.to_string()),
        ];
        let form = vec![
            ("async".to_string(), "0".to_string()),
            (
                "filelist".to_string(),
                serde_json::to_string(&filelist).unwrap_or_default(),
            ),
            ("ondup".to_string(), "fail".to_string()),
        ];
        self.post_form("/xpan/file", &params, &form).await?;
        Ok(())
    }

    // ---------- 写操作（对齐 Go 版 MakeDir/Rename/Move/Copy/Remove） ----------

    /// 对齐 Go 版 MakeDir()：create(path, 0, isdir=1, ...)
    pub async fn mkdir(&self, parent_fid: &str, name: &str) -> Result<(), String> {
        let path = join_path(normalize_fid(parent_fid), name);
        self.create(CreateArgs {
            path: &path,
            size: 0,
            isdir: 1,
            uploadid: "",
            block_list: "",
            mtime: 0,
            ctime: 0,
        })
        .await?;
        Ok(())
    }

    /// 对齐 Go 版 Rename()：manage("rename", [{path, newname}])
    pub async fn rename(&self, _parent_fid: &str, e: &Entry, new_name: &str) -> Result<(), String> {
        self.manage(
            "rename",
            json!([{ "path": e.fid, "newname": new_name }]),
        )
        .await
    }

    /// 对齐 Go 版 Move()：manage("move", [{path, dest, newname}])
    pub async fn move_entry(
        &self,
        _parent_fid: &str,
        e: &Entry,
        dst_dir_fid: &str,
    ) -> Result<(), String> {
        self.manage(
            "move",
            json!([{
                "path": e.fid,
                "dest": normalize_fid(dst_dir_fid),
                "newname": e.name,
            }]),
        )
        .await
    }

    /// 对齐 Go 版 Copy()：manage("copy", [{path, dest, newname}])
    pub async fn copy(
        &self,
        _parent_fid: &str,
        e: &Entry,
        dst_dir_fid: &str,
    ) -> Result<(), String> {
        self.manage(
            "copy",
            json!([{
                "path": e.fid,
                "dest": normalize_fid(dst_dir_fid),
                "newname": e.name,
            }]),
        )
        .await
    }

    /// 对齐 Go 版 Remove()：manage("delete", [path, ..])
    pub async fn remove(&self, _parent_fid: &str, e: &Entry) -> Result<(), String> {
        self.manage("delete", json!([e.fid])).await
    }

    /// 对齐 Go 版 getSliceSize()：普通用户 4MB；会员 16MB / 超级会员 32MB；
    /// 支持自定义分片（仅会员，夹在 [4MB, 会员上限]）与低带宽模式（从 4MB 起按 1MB 步进，
    /// 取能让分片数 ≤ 2048 的最小分片）
    fn get_slice_size(&self, filesize: u64) -> u64 {
        let vip = self.vip_type.load(Ordering::Relaxed);
        let custom = self.opts.custom_upload_part_size;
        if vip == 0 {
            // 非会员固定 4MB（超过 2048 片 Go 仅告警）
            return DEFAULT_SLICE_SIZE;
        }
        if custom != 0 {
            if custom < DEFAULT_SLICE_SIZE {
                return DEFAULT_SLICE_SIZE;
            }
            if vip == 1 && custom > VIP_SLICE_SIZE {
                return VIP_SLICE_SIZE;
            }
            if vip == 2 && custom > SVIP_SLICE_SIZE {
                return SVIP_SLICE_SIZE;
            }
            return custom;
        }
        let max_slice_size = match vip {
            1 => VIP_SLICE_SIZE,
            2 => SVIP_SLICE_SIZE,
            _ => DEFAULT_SLICE_SIZE,
        };
        if self.opts.low_bandwith_upload_mode {
            let mut size = DEFAULT_SLICE_SIZE;
            while size <= max_slice_size {
                if filesize <= MAX_SLICE_NUM * size {
                    return size;
                }
                size += SLICE_STEP;
            }
        }
        max_slice_size
    }

    /// 对齐 Go 版 getUploadUrl()：动态获取上传域名，失败回退 upload_api
    async fn get_upload_url(&self, path: &str, uploadid: &str) -> String {
        if !self.opts.use_dynamic_upload_api || uploadid.is_empty() {
            return self.opts.upload_api.clone();
        }
        match self.locate_upload(path, uploadid).await {
            Ok(u) => u,
            Err(_) => self.opts.upload_api.clone(),
        }
    }

    /// 对齐 Go 版 requestForUploadUrl()：GET d.pcs.baidu.com/rest/2.0/pcs/file?method=locateupload
    async fn locate_upload(&self, path: &str, uploadid: &str) -> Result<String, String> {
        let params: Vec<(String, String)> = vec![
            ("method".into(), "locateupload".into()),
            ("appid".into(), "250528".into()),
            ("path".into(), path.to_string()),
            ("uploadid".into(), uploadid.to_string()),
            ("upload_version".into(), "2.0".into()),
        ];
        let v = self
            .request(Method::GET, LOCATE_UPLOAD_API, &params, None)
            .await?;
        let first_server = |key: &str| -> String {
            v.get(key)
                .and_then(|a| a.as_array())
                .and_then(|a| a.first())
                .and_then(|s| s.get("server"))
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .trim()
                .to_string()
        };
        let mut u = first_server("servers");
        if u.is_empty() {
            u = first_server("bak_servers");
        }
        if u.is_empty() {
            return Err("upload URL is empty".into());
        }
        if !u.starts_with("http://") && !u.starts_with("https://") {
            u = format!("https://{u}");
        }
        Ok(u.trim_end_matches('/').to_string())
    }

    fn load_progress(&self, key: &str) -> Option<SavedProgress> {
        let mut m = self.upload_progress.lock().unwrap();
        m.retain(|_, p| p.saved_at.elapsed() < UPLOAD_PROGRESS_TTL);
        m.get(key).cloned()
    }

    fn save_progress(&self, key: &str, uploadid: &str, block_list: &[i64], upload_url: &str) {
        let mut m = self.upload_progress.lock().unwrap();
        m.insert(
            key.to_string(),
            SavedProgress {
                uploadid: uploadid.to_string(),
                block_list: block_list.to_vec(),
                upload_url: upload_url.to_string(),
                saved_at: Instant::now(),
            },
        );
    }

    fn clear_progress(&self, key: &str) {
        self.upload_progress.lock().unwrap().remove(key);
    }

    /// 对齐 Go 版 Put()：
    /// 1. 落临时文件，同时算整文件 md5 / 前 256KB md5 / 逐片 md5（分片大小按会员等级）
    /// 2. 有已保存进度则断点续传，否则 precreate（带 content-md5/slice-md5，return_type=2 即秒传）
    /// 3. superfile2 并发分片上传（upload_thread 路；单片失败重试 3 次；上传域名 locateupload 动态获取；
    ///    uploadid 过期则重新 precreate 后重来，最多两轮；任何失败都保存进度）
    /// 4. create（带 uploadid + block_list）落库，成功后清理进度
    ///
    /// 注：Rust 版上传流不带 hash，Go 的 PutRapid 在流无 md5 时直接跳过，故此处同样不做
    /// 预先秒传尝试（precreate 本身已包含服务端 md5 秒传判定）。
    pub async fn put(&self, dst_dir_fid: &str, input: super::PutInput) -> Result<(), String> {
        let path = join_path(normalize_fid(dst_dir_fid), &input.name);
        let file_name = input.name.clone();
        let declared_size = input.size;
        let tmp_path = temp_file_path();
        let _guard = TempFileGuard(tmp_path.clone());
        let mut slice_size = self.get_slice_size(declared_size);
        let spooled = spool_baidu(input.reader, &tmp_path, slice_size).await?;
        let size = spooled.total;
        // 对齐 Go：百度网盘不允许上传空文件
        if size < 1 {
            return Err("百度网盘不允许上传空文件".into());
        }
        let mut block_list = spooled.block_list;
        // 声明大小与实际不符导致分片大小变化时，按实际大小重算逐片 md5
        let real_slice_size = self.get_slice_size(size);
        if real_slice_size != slice_size {
            slice_size = real_slice_size;
            block_list = compute_block_list(&tmp_path, slice_size).await?;
        }
        let count = size.div_ceil(slice_size);
        let last_block_size = match size % slice_size {
            0 => slice_size,
            r => r,
        };
        let content_md5 = spooled.file_md5;
        let slice_md5 = spooled.slice_md5;
        let block_list_str = serde_json::to_string(&block_list).unwrap_or_default();
        // Go 用文件 mtime/ctime；上传流没有时间信息，用当前时间
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let (mtime, ctime) = (now, now);
        let progress_key = format!("{path}\n{content_md5}\n{slice_size}");

        // step.1 尝试读取已保存进度；没有进度则预上传
        let (mut uploadid, mut pending, mut upload_url) = match self.load_progress(&progress_key) {
            Some(p) => (p.uploadid, p.block_list, p.upload_url),
            None => {
                let pre = self
                    .precreate(PrecreateArgs {
                        path: &path,
                        size,
                        block_list_str: &block_list_str,
                        content_md5: &content_md5,
                        slice_md5: &slice_md5,
                        ctime,
                        mtime,
                    })
                    .await?;
                if pre.return_type == 2 {
                    // 秒传命中（服务端 md5 匹配）
                    return Ok(());
                }
                (pre.uploadid, pre.block_list, String::new())
            }
        };

        // step.2 上传分片（最多两轮，uploadid 过期则重新 precreate 后全量重传）
        let mut uploaded = false;
        for _round in 0..2 {
            if upload_url.is_empty() {
                upload_url = self.get_upload_url(&path, &uploadid).await;
            }
            let ctx = SliceCtx {
                upload_url: &upload_url,
                path: &path,
                uploadid: &uploadid,
                file_name: &file_name,
                tmp_path: &tmp_path,
            };
            let res = self
                .upload_parts(UploadPartsArgs {
                    ctx,
                    count,
                    slice_size,
                    last_block_size,
                    pending: &mut pending,
                })
                .await;
            match res {
                Ok(()) => {
                    uploaded = true;
                    break;
                }
                Err(err) => {
                    // 对齐 Go：所有错误都保存进度（只保留未完成分片）
                    pending.retain(|s| *s >= 0);
                    self.save_progress(&progress_key, &uploadid, &pending, &upload_url);
                    if err != ERR_UPLOADID_EXPIRED {
                        return Err(err);
                    }
                    // uploadid 过期：重新 precreate（不带 md5），所有分片重传
                    let new_pre = self
                        .precreate(PrecreateArgs {
                            path: &path,
                            size,
                            block_list_str: &block_list_str,
                            content_md5: "",
                            slice_md5: "",
                            ctime,
                            mtime,
                        })
                        .await?;
                    if new_pre.return_type == 2 {
                        self.clear_progress(&progress_key);
                        return Ok(());
                    }
                    uploadid = new_pre.uploadid;
                    pending = new_pre.block_list;
                    upload_url.clear();
                    // 覆盖旧进度
                    self.save_progress(&progress_key, &uploadid, &pending, &upload_url);
                }
            }
        }
        if !uploaded {
            return Err("百度网盘分片上传失败：uploadid 连续失效，请重试".into());
        }

        // step.3 创建文件
        self.create(CreateArgs {
            path: &path,
            size,
            isdir: 0,
            uploadid: &uploadid,
            block_list: &block_list_str,
            mtime,
            ctime,
        })
        .await?;
        // 上传成功清理进度
        self.clear_progress(&progress_key);
        Ok(())
    }

    /// 对齐 Go 版 precreate()：POST /xpan/file?method=precreate
    async fn precreate(&self, args: PrecreateArgs<'_>) -> Result<PrecreateInfo, String> {
        let PrecreateArgs {
            path,
            size,
            block_list_str,
            content_md5,
            slice_md5,
            ctime,
            mtime,
        } = args;
        let params = vec![("method".to_string(), "precreate".to_string())];
        let mut form = vec![
            ("path".to_string(), path.to_string()),
            ("size".to_string(), size.to_string()),
            ("isdir".to_string(), "0".to_string()),
            ("autoinit".to_string(), "1".to_string()),
            ("rtype".to_string(), "3".to_string()),
            ("block_list".to_string(), block_list_str.to_string()),
        ];
        // 只有首次上传才带 content-md5 / slice-md5（对齐 Go）
        if !content_md5.is_empty() && !slice_md5.is_empty() {
            form.push(("content-md5".to_string(), content_md5.to_string()));
            form.push(("slice-md5".to_string(), slice_md5.to_string()));
        }
        join_time(&mut form, ctime, mtime);
        let v = self.post_form("/xpan/file", &params, &form).await?;
        Ok(PrecreateInfo {
            return_type: v.get("return_type").and_then(|x| x.as_i64()).unwrap_or(0),
            uploadid: v
                .get("uploadid")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            block_list: v
                .get("block_list")
                .and_then(|x| x.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_i64()).collect())
                .unwrap_or_default(),
        })
    }

    /// 对齐 Go 版 uploadLoop 内的 errgroup：按 upload_thread 并发上传待传分片；
    /// 成功的分片在 pending 中标记 -1；任一分片最终失败则停止调度并返回该错误
    async fn upload_parts(&self, args: UploadPartsArgs<'_>) -> Result<(), String> {
        let UploadPartsArgs {
            ctx,
            count,
            slice_size,
            last_block_size,
            pending,
        } = args;
        let jobs: Vec<(usize, i64)> = pending
            .iter()
            .enumerate()
            .filter(|(_, p)| **p >= 0)
            .map(|(i, p)| (i, *p))
            .collect();
        if jobs.is_empty() {
            return Ok(());
        }
        let threads = self.opts.upload_thread.clamp(1, 32) as usize;
        let mut stream = Box::pin(
            futures_util::stream::iter(jobs)
                .map(move |(i, partseq)| async move {
                    let offset = partseq as u64 * slice_size;
                    let size = if partseq as u64 + 1 == count {
                        last_block_size
                    } else {
                        slice_size
                    };
                    (i, self.upload_slice_retry(ctx, partseq, offset, size).await)
                })
                .buffer_unordered(threads),
        );
        let mut first_err: Option<String> = None;
        while let Some((i, r)) = stream.next().await {
            match r {
                Ok(()) => pending[i] = -1, // 对齐 Go：已传分片标记 -1
                Err(e) => {
                    first_err = Some(e);
                    break;
                }
            }
        }
        // 丢弃 stream 即取消其余在途分片（对齐 errgroup 出错取消 ctx）
        drop(stream);
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// 单片重试：3 次，退避 1s/2s（上限 5s）；uploadid 过期不重试（对齐 Go retry.RetryIf）
    async fn upload_slice_retry(
        &self,
        ctx: SliceCtx<'_>,
        partseq: i64,
        offset: u64,
        size: u64,
    ) -> Result<(), String> {
        let mut last_err = String::new();
        for attempt in 0..UPLOAD_RETRY_COUNT {
            if attempt > 0 {
                let secs = std::cmp::min(1u64 << (attempt - 1), UPLOAD_RETRY_MAX_WAIT_SECS);
                tokio::time::sleep(Duration::from_secs(secs)).await;
            }
            match self.upload_slice(ctx, partseq, offset, size).await {
                Ok(()) => return Ok(()),
                Err(e) if e == ERR_UPLOADID_EXPIRED => return Err(e),
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }

    /// 对齐 Go 版 uploadSlice()：POST {upload_url}/rest/2.0/pcs/superfile2，
    /// multipart 手工拼装（head + 临时文件分片区间流 + tail，不整片读入内存），
    /// query 带 method/access_token/type/path/uploadid/partseq，响应按 uploadid 失效 / error_code / errno 判定
    async fn upload_slice(
        &self,
        ctx: SliceCtx<'_>,
        partseq: i64,
        offset: u64,
        size: u64,
    ) -> Result<(), String> {
        let boundary = format!("openlistrs{}", Uuid::new_v4().simple());
        // 对齐 Go mw.CreateFormFile 的转义与固定 Content-Type
        let escaped = ctx
            .file_name
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        let head = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{escaped}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        );
        let tail = format!("\r\n--{boundary}--\r\n");
        let content_length = head.len() as u64 + size + tail.len() as u64;

        let mut f = tokio::fs::File::open(ctx.tmp_path)
            .await
            .map_err(|e| format!("百度网盘打开临时文件失败: {e}"))?;
        f.seek(std::io::SeekFrom::Start(offset))
            .await
            .map_err(|e| format!("百度网盘临时文件 seek 失败: {e}"))?;
        let reader = std::io::Cursor::new(head.into_bytes())
            .chain(f.take(size))
            .chain(std::io::Cursor::new(tail.into_bytes()));
        let body = reqwest::Body::wrap_stream(ReaderStream::with_capacity(reader, 64 * 1024));

        let params = [
            ("method".to_string(), "upload".to_string()),
            ("access_token".to_string(), self.access_token()),
            ("type".to_string(), "tmpfile".to_string()),
            ("path".to_string(), ctx.path.to_string()),
            ("uploadid".to_string(), ctx.uploadid.to_string()),
            ("partseq".to_string(), partseq.to_string()),
        ];
        let url = format!("{}/rest/2.0/pcs/superfile2", ctx.upload_url);
        let resp = self
            .http
            .post(&url)
            .query(&params)
            .header(
                "Content-Type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .header("Content-Length", content_length.to_string())
            .timeout(Duration::from_secs(self.opts.upload_slice_timeout))
            .body(body)
            .send()
            .await
            .map_err(|e| format!("上传百度网盘分片失败: {e}"))?;
        let text = resp
            .text()
            .await
            .map_err(|e| format!("读取百度网盘分片响应失败: {e}"))?;
        let lower = text.to_lowercase();
        // 对齐 Go：uploadid 失效检测
        if lower.contains("uploadid")
            && (lower.contains("invalid")
                || lower.contains("expired")
                || lower.contains("not found"))
        {
            return Err(ERR_UPLOADID_EXPIRED.to_string());
        }
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let err_code = v.get("error_code").and_then(|x| x.as_i64()).unwrap_or(0);
        let errno = v.get("errno").and_then(|x| x.as_i64()).unwrap_or(0);
        if err_code != 0 || errno != 0 {
            return Err(format!(
                "上传百度网盘分片失败，响应={}",
                trunc(&text, 200)
            ));
        }
        Ok(())
    }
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

/// 取 JSON 字符串字段（缺失返回空串）
fn str_field(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string()
}

/// 取 list 时写入 extra 的 fs_id
fn entry_fsid(e: &Entry) -> String {
    e.extra
        .as_ref()
        .and_then(|x| x.get("fsid"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

// ---------- 写操作辅助 ----------

/// 根目录归一（对齐 list()："" / "0" -> "/"）
fn normalize_fid(fid: &str) -> &str {
    match fid {
        "" | "0" => "/",
        other => other,
    }
}

/// 路径拼接（对齐 Go stdpath.Join：百度 fid 即网盘绝对路径）
fn join_path(dir: &str, name: &str) -> String {
    let dir = dir.trim_end_matches('/');
    if dir.is_empty() {
        format!("/{name}")
    } else {
        format!("{dir}/{name}")
    }
}

/// 对齐 Go joinTime()：表单追加 local_ctime / local_mtime
fn join_time(form: &mut Vec<(String, String)>, ctime: i64, mtime: i64) {
    form.push(("local_mtime".to_string(), mtime.to_string()));
    form.push(("local_ctime".to_string(), ctime.to_string()));
}

/// 对齐 Go PrecreateResp 的 Rust 版最小集
struct PrecreateInfo {
    return_type: i64,
    uploadid: String,
    block_list: Vec<i64>,
}

/// 临时文件守卫：Drop 时必定删除临时文件（无论成功失败路径）
struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn temp_file_path() -> PathBuf {
    std::env::temp_dir().join(format!("openlist-rs-baidu-{}", Uuid::new_v4()))
}

/// 落盘结果：总大小 + 整文件 md5 + 前 256KB md5 + 逐片（slice_size）md5 列表
struct BaiduSpool {
    total: u64,
    file_md5: String,
    slice_md5: String,
    block_list: Vec<String>,
}

/// 把上传流落到临时文件，单趟边写边算全部 hash（对齐 Go Put 的 MultiWriter 三路 md5）：
/// - 整文件 md5（content-md5）
/// - 前 256KB md5（slice-md5，LimitWriter 语义）
/// - 每个 slice_size 分片的 md5（block_list）
async fn spool_baidu(
    mut reader: std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>,
    path: &Path,
    slice_size: u64,
) -> Result<BaiduSpool, String> {
    let mut f = tokio::fs::File::create(path)
        .await
        .map_err(|e| format!("百度网盘创建临时文件失败: {e}"))?;
    let mut file_md5 = Md5::new();
    let mut slice_md5 = Md5::new();
    let mut slice_fed: u64 = 0;
    let mut block_md5 = Md5::new();
    let mut fed_in_block: u64 = 0;
    let mut block_list: Vec<String> = Vec::new();
    let mut total: u64 = 0;
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .await
            .map_err(|e| format!("百度网盘读取上传流失败: {e}"))?;
        if n == 0 {
            break;
        }
        f.write_all(&buf[..n])
            .await
            .map_err(|e| format!("百度网盘写入临时文件失败: {e}"))?;
        file_md5.update(&buf[..n]);
        // 前 256KB（对齐 Go LimitWriter）
        if slice_fed < SLICE_MD5_SIZE {
            let take = std::cmp::min(n as u64, SLICE_MD5_SIZE - slice_fed) as usize;
            slice_md5.update(&buf[..take]);
            slice_fed += take as u64;
        }
        // 逐片 md5（处理跨读块边界）
        let mut off = 0usize;
        while off < n {
            let in_block = total % slice_size;
            let take = std::cmp::min((n - off) as u64, slice_size - in_block) as usize;
            block_md5.update(&buf[off..off + take]);
            total += take as u64;
            off += take;
            fed_in_block += take as u64;
            if in_block + take as u64 == slice_size {
                block_list.push(hex::encode(block_md5.finalize_reset()));
                fed_in_block = 0;
            }
        }
    }
    f.flush()
        .await
        .map_err(|e| format!("百度网盘临时文件落盘失败: {e}"))?;
    // 末尾不满一片的分片（对齐 Go lastBlockSize 语义）
    if fed_in_block > 0 {
        block_list.push(hex::encode(block_md5.finalize()));
    }
    Ok(BaiduSpool {
        total,
        file_md5: hex::encode(file_md5.finalize()),
        slice_md5: hex::encode(slice_md5.finalize()),
        block_list,
    })
}

/// 从临时文件按指定分片大小重算逐片 md5（声明大小与实际不符、分片大小变化时使用）
async fn compute_block_list(path: &Path, slice_size: u64) -> Result<Vec<String>, String> {
    let mut f = tokio::fs::File::open(path)
        .await
        .map_err(|e| format!("百度网盘打开临时文件失败: {e}"))?;
    let mut list = Vec::new();
    let mut h = Md5::new();
    let mut in_block: u64 = 0;
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f
            .read(&mut buf)
            .await
            .map_err(|e| format!("百度网盘读取临时文件失败: {e}"))?;
        if n == 0 {
            break;
        }
        let mut off = 0usize;
        while off < n {
            let take = std::cmp::min((n - off) as u64, slice_size - in_block) as usize;
            h.update(&buf[off..off + take]);
            off += take;
            in_block += take as u64;
            if in_block == slice_size {
                list.push(hex::encode(h.finalize_reset()));
                in_block = 0;
            }
        }
    }
    if in_block > 0 {
        list.push(hex::encode(h.finalize()));
    }
    Ok(list)
}

/// 按字符截断，避免多字节字符串按字节切片 panic
fn trunc(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}
