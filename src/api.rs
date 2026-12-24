use crate::config::{Account, Credential, Entry};
use crate::drivers::Driver;
use crate::state::AppState;
use axum::{
    body::Body,
    extract::{Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::Response,
    Json,
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::{Arc, OnceLock};

/// 流式代理默认分段并发数（网段单连接限速，多段并发可叠加带宽）
const DEFAULT_STREAM_SEGMENTS: u8 = 4;

/// 从 query string 中读取 JSON 字符串并反序列化为 Value。
/// axum Query 提取器把 URL 参数当纯字符串，所以需要手动 parse。
fn deserialize_json_str<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: Deserializer<'de>,
{
    let s: Option<String> = Option::deserialize(deserializer)?;
    match s {
        None => Ok(None),
        Some(ref raw) if raw.is_empty() => Ok(None),
        Some(raw) => serde_json::from_str(&raw)
            .map(Some)
            .map_err(serde::de::Error::custom),
    }
}

// ---------- 账号管理 ----------

/// 驱动展示名
pub(crate) fn driver_display_name(kind: &str) -> &'static str {
    match kind {
        "quark" => "夸克网盘",
        "quark_uc" => "UC 网盘",
        "123pan" => "123 网盘",
        "aliyundrive_open" => "阿里云盘",
        "baidu_netdisk" => "百度网盘",
        "pan115" => "115 网盘",
        "thunder" => "迅雷网盘",
        "lanzou" => "蓝奏云",
        "pan139" => "移动云盘",
        "cloud189" => "天翼云盘",
        "local" => "本机存储",
        "webdav" => "WebDAV",
        "123pan_share" => "123 分享",
        "weiyun" => "腾讯微云",
        "onedrive" => "OneDrive",
        "google_drive" => "谷歌云盘",
        "s3" => "S3",
        "sftp" => "SFTP",
        "ftp" => "FTP",
        "smb" => "SMB",
        "alist_v3" => "AList V3",
        "github_releases" => "GitHub Releases",
        "pikpak" => "PikPak",
        "pikpak_share" => "PikPak 分享",
        "onedrive_app" => "OneDrive APP",
        "onedrive_share" => "OneDrive 分享",
        "dropbox" => "Dropbox",
        "google_photo" => "Google Photos",
        "openlist" => "OpenList",
        "openlist_share" => "OpenList 分享",
        "virtual" => "虚拟存储",
        "bunny" => "BunnyCDN",
        "yandex_disk" => "Yandex.Disk",
        "seafile" => "Seafile",
        "kodbox" => "可道云",
        "cloudreve_v4" => "Cloudreve V4",
        "terabox" => "Terabox",
        "ilanzou" => "蓝奏云优创",
        _ => "网盘",
    }
}

/// 各驱动的默认根目录 fid（对齐 Go 版各驱动 meta.go 的 DefaultRoot）
pub(crate) fn default_root_fid(driver_kind: &str, cred: &Credential) -> String {
    match driver_kind {
        "pan139" => "/".into(),
        "cloud189" => "-11".into(),
        "local" => match cred {
            Credential::Local { root_path, .. } => root_path.clone(),
            _ => String::new(),
        },
        "webdav" => "/".into(),
        "s3" | "sftp" | "ftp" | "alist_v3" | "github_releases" | "onedrive_app" | "pikpak_share" => "/".into(),
        "openlist" | "openlist_share" | "virtual" | "bunny" | "yandex_disk" | "seafile" | "kodbox" | "cloudreve_v4" | "terabox" => "/".into(),
        "ilanzou" => match cred {
            Credential::Ilanzou { root_folder_id, .. } => {
                if root_folder_id.is_empty() {
                    "0".into()
                } else {
                    root_folder_id.clone()
                }
            }
            _ => "0".into(),
        },
        "smb" => ".".into(),
        "123pan_share" => "0".into(),
        "weiyun" => String::new(),
        // OneDrive 根目录为配置的 root_path（Go 版 DefaultRoot "/" + RootFolderPath）
        "onedrive" => match cred {
            Credential::Onedrive { root_path, .. } => {
                if root_path.is_empty() {
                    "/".into()
                } else {
                    root_path.clone()
                }
            }
            _ => "/".into(),
        },
        // Google Drive 根目录为配置的 root_folder_id（Go 版 DefaultRoot "root"）
        "google_drive" => match cred {
            Credential::GoogleDrive { root_folder_id, .. } => {
                if root_folder_id.is_empty() {
                    "root".into()
                } else {
                    root_folder_id.clone()
                }
            }
            _ => "root".into(),
        },
        // 阿里云盘开放平台根目录固定为 "root"，传 "0" 会 Bad Request
        "aliyundrive_open" => "root".into(),
        "baidu_netdisk" => "/".into(),
        "lanzou" => "-1".into(),
        _ => "0".into(),
    }
}

#[derive(Serialize)]
struct AccountView {
    id: String,
    name: String,
    driver: String,
    server_proxy: bool,
    enabled: bool,
}

/// GET /api/accounts
pub(crate) async fn list_accounts(State(st): State<AppState>) -> Json<Value> {
    let data = st.store.data.lock().unwrap();
    let accounts: Vec<AccountView> = data
        .accounts
        .iter()
        .map(|a| AccountView {
            id: a.id.clone(),
            name: a.name.clone(),
            driver: match a.cred {
                Credential::Quark { .. } => "quark".into(),
                Credential::QuarkUC { .. } => "quark_uc".into(),
                Credential::Pan123 { .. } => "123pan".into(),
                Credential::AliyundriveOpen { .. } => "aliyundrive_open".into(),
                Credential::BaiduNetdisk { .. } => "baidu_netdisk".into(),
                Credential::Pan115 { .. } => "pan115".into(),
                Credential::Thunder { .. } => "thunder".into(),
                Credential::Lanzou { .. } => "lanzou".into(),
                Credential::Yun139 { .. } => "pan139".into(),
                Credential::Cloud189 { .. } => "cloud189".into(),
                Credential::Local { .. } => "local".into(),
                Credential::Webdav { .. } => "webdav".into(),
                Credential::Pan123Share { .. } => "123pan_share".into(),
                Credential::Weiyun { .. } => "weiyun".into(),
                Credential::Onedrive { .. } => "onedrive".into(),
                Credential::GoogleDrive { .. } => "google_drive".into(),
                Credential::S3 { .. } => "s3".into(),
                Credential::Sftp { .. } => "sftp".into(),
                Credential::Ftp { .. } => "ftp".into(),
                Credential::Smb { .. } => "smb".into(),
                Credential::AlistV3 { .. } => "alist_v3".into(),
                Credential::GithubReleases { .. } => "github_releases".into(),
                Credential::PikPak { .. } => "pikpak".into(),
                Credential::OnedriveShare { .. } => "onedrive_share".into(),
                Credential::Dropbox { .. } => "dropbox".into(),
                Credential::GooglePhoto { .. } => "google_photo".into(),
                Credential::Pan115Open { .. } => "pan115_open".into(),
                Credential::Pan115Share { .. } => "pan115_share".into(),
                Credential::Pan123Open { .. } => "pan123_open".into(),
                Credential::Pan123Link { .. } => "pan123_link".into(),
                Credential::Aliyundrive { .. } => "aliyundrive".into(),
                Credential::AliyundriveShare { .. } => "aliyundrive_share".into(),
                Credential::QuarkOpen { .. } => "quark_open".into(),
                Credential::QuarkTv { .. } => "quark_tv".into(),
                Credential::UcTv { .. } => "uc_tv".into(),
                Credential::PikPakShare { .. } => "pikpak_share".into(),
                Credential::OnedriveApp { .. } => "onedrive_app".into(),
                Credential::Openlist { .. } => "openlist".into(),
                Credential::OpenlistShare { .. } => "openlist_share".into(),
                Credential::Virtual { .. } => "virtual".into(),
                Credential::Bunny { .. } => "bunny".into(),
                Credential::YandexDisk { .. } => "yandex_disk".into(),
                Credential::Seafile { .. } => "seafile".into(),
                Credential::Kodbox { .. } => "kodbox".into(),
                Credential::CloudreveV4 { .. } => "cloudreve_v4".into(),
                Credential::Terabox { .. } => "terabox".into(),
                Credential::Ilanzou { .. } => "ilanzou".into(),
            },
            server_proxy: a.server_proxy,
            enabled: a.enabled,
        })
        .collect();
    Json(json!({ "accounts": accounts }))
}

#[derive(Deserialize)]
pub(crate) struct AddAccountReq {
    name: String,
    /// 网盘类型；缺省时按旧逻辑根据凭据字段推断（兼容旧前端）
    #[serde(default)]
    driver: Option<String>,
    // quark / quark_uc / pan115 / lanzou
    cookie: Option<String>,
    // 123pan / thunder
    username: Option<String>,
    password: Option<String>,
    // aliyundrive_open / baidu_netdisk
    refresh_token: Option<String>,
    // aliyundrive_open 可选：default / alipanTV
    #[serde(default)]
    alipan_type: Option<String>,
    // pan139：139 邮箱 Authorization（base64）
    #[serde(default)]
    authorization: Option<String>,
    // local：本机存储挂载目录
    #[serde(default)]
    root_path: Option<String>,
    // webdav：服务器地址（用户名/密码复用 username/password 字段）
    #[serde(default)]
    url: Option<String>,
    // webdav：跳过 TLS 证书校验
    #[serde(default)]
    skip_tls_verify: Option<bool>,
    // 123pan_share：分享 key / 分享密码 / 可选 accesstoken
    #[serde(default)]
    share_key: Option<String>,
    #[serde(default)]
    share_pwd: Option<String>,
    #[serde(default)]
    access_token: Option<String>,
    // weiyun：登录 cookie
    #[serde(default)]
    cookies: Option<String>,
    // cloud189：扫码登录复用上面的 access_token / refresh_token 字段
    // qr_redirect_url 为旧版一次性回调地址（兼容旧配置）
    #[serde(default)]
    qr_redirect_url: Option<String>,
    // onedrive：region（global/cn/us/de），root_path 复用上面的字段
    #[serde(default)]
    region: Option<String>,
    // onedrive：true = SharePoint 站点模式（需配合 site_id）
    #[serde(default)]
    is_sharepoint: bool,
    // onedrive：SharePoint 站点 id
    #[serde(default)]
    site_id: Option<String>,
    // google_drive：根目录文件夹 id（默认 root）
    #[serde(default)]
    root_folder_id: Option<String>,
    // s3
    #[serde(default)]
    bucket: Option<String>,
    #[serde(default)]
    endpoint: Option<String>,
    #[serde(default)]
    access_key_id: Option<String>,
    #[serde(default)]
    secret_access_key: Option<String>,
    #[serde(default)]
    session_token: Option<String>,
    #[serde(default)]
    custom_host: Option<String>,
    #[serde(default)]
    force_path_style: Option<bool>,
    #[serde(default)]
    sign_url_expire: Option<u64>,
    // sftp
    #[serde(default)]
    private_key: Option<String>,
    #[serde(default)]
    passphrase: Option<String>,
    #[serde(default)]
    ignore_symlink_error: Option<bool>,
    // ftp
    #[serde(default)]
    encoding: Option<String>,
    #[serde(default)]
    cwd_list: Option<bool>,
    #[serde(default)]
    address: Option<String>,
    #[serde(default)]
    share_name: Option<String>,
    // alist_v3
    #[serde(default)]
    meta_password: Option<String>,
    #[serde(default)]
    token: Option<String>,
    // github_releases
    #[serde(default)]
    repo_structure: Option<String>,
    #[serde(default)]
    show_all_version: Option<bool>,
    #[serde(default)]
    show_source_code: Option<bool>,
    #[serde(default)]
    gh_proxy: Option<String>,
    #[serde(default)]
    per_page: Option<u32>,
    #[serde(default)]
    max_page: Option<u32>,
    // dropbox / google_photo / pikpak
    #[serde(default)]
    client_id: Option<String>,
    #[serde(default)]
    client_secret: Option<String>,
    #[serde(default)]
    use_online_api: Option<bool>,
    #[serde(default)]
    device_id: Option<String>,
    // 115 share / 123 link / aliyun share / quark open
    // share_pwd 已在上方 123pan_share 段声明，勿重复
    #[serde(default)]
    share_code: Option<String>,
    #[serde(default)]
    receive_code: Option<String>,
    #[serde(default)]
    share_id: Option<String>,
    #[serde(default)]
    origin_urls: Option<String>,
    #[serde(default)]
    uid: Option<u64>,
    #[serde(default)]
    valid_duration: Option<i64>,
    #[serde(default)]
    app_id: Option<String>,
    #[serde(default)]
    sign_key: Option<String>,
    #[serde(default)]
    api_address: Option<String>,
    #[serde(default)]
    link_method: Option<String>,
    #[serde(default)]
    platform: Option<String>,
    #[serde(default)]
    use_transcoding_address: Option<bool>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    tenant_id: Option<String>,
    // ---- 新增驱动（openlist/virtual/bunny/yandex/seafile/kodbox/cloudreve/terabox/ilanzou） ----
    #[serde(default)]
    num_file: Option<u32>,
    #[serde(default)]
    num_folder: Option<u32>,
    #[serde(default)]
    repo_id: Option<String>,
    #[serde(default)]
    repo_pwd: Option<String>,
    #[serde(default)]
    site: Option<String>,
    #[serde(default)]
    download_api: Option<String>,
    // ---- 第 2 步新增：各驱动 Addition 配置（全部可选，缺省时取与 config.rs 一致的默认值） ----
    // 通用排序 / 限速 / UA / 分页（quark / quark_uc / quark_tv / uc_tv / aliyundrive_open / aliyundrive_share / pan115_open / pan115 / pan115_share）
    #[serde(default)]
    order_by: Option<String>,
    #[serde(default)]
    order_direction: Option<String>,
    #[serde(default)]
    page_size: Option<i64>,
    #[serde(default)]
    limit_rate: Option<f64>,
    #[serde(default)]
    user_agent: Option<String>,
    // quark / quark_uc（use_transcoding_address 复用上方字段）
    #[serde(default)]
    only_list_video_file: Option<bool>,
    // aliyundrive_open（client_id / client_secret / use_online_api / root_folder_id 复用上方字段）
    #[serde(default)]
    drive_type: Option<String>,
    #[serde(default)]
    api_url_address: Option<String>,
    #[serde(default)]
    remove_way: Option<String>,
    #[serde(default)]
    rapid_upload: Option<bool>,
    #[serde(default)]
    internal_upload: Option<bool>,
    #[serde(default)]
    livp_download_format: Option<String>,
    #[serde(default)]
    callback_concurrency: Option<usize>,
    // pan123_open
    #[serde(default)]
    upload_thread: Option<u32>,
    #[serde(default)]
    direct_link: Option<bool>,
    #[serde(default)]
    direct_link_private_key: Option<String>,
    #[serde(default)]
    direct_link_valid_duration: Option<i64>,
    // pikpak（platform / root_folder_id 复用上方字段）
    #[serde(default)]
    captcha_token: Option<String>,
    #[serde(default)]
    disable_media_link: Option<bool>,
    #[serde(default)]
    skip_verification: Option<bool>,
    // ---- 第 2 步（part2）新增 ----
    // onedrive / onedrive_app（api_address / client_id / client_secret / custom_host / is_sharepoint / site_id 复用上方字段）
    #[serde(default)]
    redirect_uri: Option<String>,
    #[serde(default)]
    chunk_size: Option<u64>,
    // local
    #[serde(default)]
    recycle_bin_path: Option<String>,
    #[serde(default)]
    show_hidden: Option<bool>,
    #[serde(default)]
    mkdir_perm: Option<String>,
    // virtual
    #[serde(default)]
    max_file_size: Option<u64>,
    #[serde(default)]
    min_file_size: Option<u64>,
    // github_releases
    #[serde(default)]
    show_readme: Option<bool>,
    // ilanzou
    #[serde(default)]
    ip: Option<String>,
    // baidu_netdisk（order_by / order_direction / download_api / use_online_api / api_address / client_id / client_secret / upload_thread / only_list_video_file 复用上方字段）
    #[serde(default)]
    custom_crack_ua: Option<String>,
    #[serde(default)]
    upload_slice_timeout: Option<u64>,
    #[serde(default)]
    upload_api: Option<String>,
    #[serde(default)]
    use_dynamic_upload_api: Option<bool>,
    #[serde(default)]
    custom_upload_part_size: Option<u64>,
    #[serde(default)]
    low_bandwith_upload_mode: Option<bool>,
    // alist_v3 / openlist
    #[serde(default)]
    pass_ip_to_upstream: Option<bool>,
    #[serde(default)]
    pass_ua_to_upstream: Option<bool>,
    #[serde(default)]
    pass_refresh_flag_to_upstream: Option<bool>,
    #[serde(default)]
    forward_archive_requests: Option<bool>,

    /// 服务器代理开关（默认 false = 直链 302）
    #[serde(default)]
    server_proxy: bool,
}

/// POST /api/accounts —— 构建驱动验证凭据后保存
pub(crate) async fn add_account(
    State(st): State<AppState>,
    Json(req): Json<AddAccountReq>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let cookie = req
        .cookie
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let userpass = match (req.username.as_deref().map(str::trim), req.password.as_deref().map(str::trim)) {
        (Some(u), Some(p)) if !u.is_empty() && !p.is_empty() => Some((u.to_string(), p.to_string())),
        _ => None,
    };
    let refresh = req
        .refresh_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());

    // 显式指定驱动优先，否则按凭据字段推断（旧逻辑）
    let kind = req
        .driver
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .or_else(|| {
            if cookie.is_some() {
                Some("quark".into())
            } else if userpass.is_some() {
                Some("123pan".into())
            } else {
                refresh.clone().map(|_| "aliyundrive_open".into())
            }
        })
        .ok_or((
            StatusCode::BAD_REQUEST,
            "缺少凭据：请按所选网盘类型填写对应参数".to_string(),
        ))?;

    let (driver_kind, cred) = match kind.as_str() {
        "quark" => (
            "quark",
            Credential::Quark {
                cookie: cookie.ok_or((StatusCode::BAD_REQUEST, "夸克需要 cookie".to_string()))?,
                order_by: req.order_by.clone().unwrap_or_else(|| "none".into()),
                order_direction: req.order_direction.clone().unwrap_or_else(|| "asc".into()),
                use_transcoding_address: req.use_transcoding_address.unwrap_or(false),
                only_list_video_file: req.only_list_video_file.unwrap_or(false),
            },
        ),
        "quark_uc" | "uc" => (
            "quark_uc",
            Credential::QuarkUC {
                cookie: cookie.ok_or((StatusCode::BAD_REQUEST, "UC 网盘需要 cookie".to_string()))?,
                order_by: req.order_by.clone().unwrap_or_else(|| "none".into()),
                order_direction: req.order_direction.clone().unwrap_or_else(|| "asc".into()),
                use_transcoding_address: req.use_transcoding_address.unwrap_or(false),
                only_list_video_file: req.only_list_video_file.unwrap_or(false),
            },
        ),
        "123pan" => {
            let (u, p) = userpass
                .ok_or((StatusCode::BAD_REQUEST, "123 网盘需要账号密码".to_string()))?;
            (
                "123pan",
                Credential::Pan123 {
                    username: u,
                    password: p,
                    access_token: String::new(),
                    platform: "web".into(),
                },
            )
        }
        // 旧版 "aliyundrive" 走下方独立分支；开放平台仅匹配 open / aliyun 别名
        "aliyundrive_open" | "aliyun" => (
            "aliyundrive_open",
            Credential::AliyundriveOpen {
                refresh_token: refresh.ok_or((
                    StatusCode::BAD_REQUEST,
                    "阿里云盘需要 refresh_token".to_string(),
                ))?,
                access_token: String::new(),
                alipan_type: if req.alipan_type.as_deref() == Some("alipanTV") {
                    "alipanTV".into()
                } else {
                    "default".into()
                },
                drive_type: req.drive_type.clone().unwrap_or_default(),
                root_folder_id: req.root_folder_id.clone().unwrap_or_default(),
                order_by: req.order_by.clone().unwrap_or_default(),
                order_direction: req.order_direction.clone().unwrap_or_default(),
                use_online_api: req.use_online_api.unwrap_or(true),
                api_url_address: req
                    .api_url_address
                    .clone()
                    .unwrap_or_else(|| "https://api.oplist.org/alicloud/renewapi".into()),
                client_id: req.client_id.clone().unwrap_or_default(),
                client_secret: req.client_secret.clone().unwrap_or_default(),
                remove_way: req.remove_way.clone().unwrap_or_else(|| "trash".into()),
                rapid_upload: req.rapid_upload.unwrap_or(false),
                internal_upload: req.internal_upload.unwrap_or(false),
                livp_download_format: req
                    .livp_download_format
                    .clone()
                    .unwrap_or_else(|| "jpeg".into()),
                callback_concurrency: req.callback_concurrency.unwrap_or(1),
            },
        ),
        "baidu_netdisk" | "baidu" => (
            "baidu_netdisk",
            Credential::BaiduNetdisk {
                refresh_token: refresh.ok_or((
                    StatusCode::BAD_REQUEST,
                    "百度网盘需要 refresh_token".to_string(),
                ))?,
                access_token: String::new(),
                order_by: req.order_by.clone().unwrap_or_else(|| "name".into()),
                order_direction: req.order_direction.clone().unwrap_or_else(|| "asc".into()),
                download_api: req.download_api.clone().unwrap_or_else(|| "official".into()),
                // 必须默认 true（与 config.rs 一致）
                use_online_api: req.use_online_api.unwrap_or(true),
                api_address: req
                    .api_address
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "https://api.oplist.org/baiduyun/renewapi".into()),
                client_id: req.client_id.clone().unwrap_or_default(),
                client_secret: req.client_secret.clone().unwrap_or_default(),
                custom_crack_ua: req.custom_crack_ua.clone().unwrap_or_else(|| "netdisk".into()),
                upload_thread: req.upload_thread.unwrap_or(3),
                upload_slice_timeout: req.upload_slice_timeout.unwrap_or(60),
                upload_api: req.upload_api.clone().unwrap_or_else(|| "https://d.pcs.baidu.com".into()),
                use_dynamic_upload_api: req.use_dynamic_upload_api.unwrap_or(true),
                custom_upload_part_size: req.custom_upload_part_size.unwrap_or(0),
                low_bandwith_upload_mode: req.low_bandwith_upload_mode.unwrap_or(false),
                only_list_video_file: req.only_list_video_file.unwrap_or(false),
            },
        ),
        "pan115" | "115" => (
            "pan115",
            Credential::Pan115 {
                cookie: cookie.ok_or((
                    StatusCode::BAD_REQUEST,
                    "115 网盘需要 cookie（含 UID/CID/SEID）".to_string(),
                ))?,
                page_size: req.page_size.unwrap_or(1000),
                limit_rate: req.limit_rate.unwrap_or(2.0),
                user_agent: req.user_agent.clone().unwrap_or_default(),
            },
        ),
        "thunder" | "xunlei" => {
            let (u, p) = userpass
                .ok_or((StatusCode::BAD_REQUEST, "迅雷网盘需要账号密码".to_string()))?;
            (
                "thunder",
                Credential::Thunder {
                    username: u,
                    password: p,
                    refresh_token: String::new(),
                    captcha_token: String::new(),
                    device_id: String::new(),
                },
            )
        }
        "lanzou" | "lanzouyun" => {
            let account = req.username.clone().unwrap_or_default().trim().to_string();
            let password = req.password.clone().unwrap_or_default();
            let cookie = req.cookie.clone().unwrap_or_default().trim().to_string();
            if account.is_empty() && cookie.is_empty() {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "蓝奏云需要账号密码或 cookie".to_string(),
                ));
            }
            ("lanzou", Credential::Lanzou { cookie, account, password })
        }
        "pan139" | "139yun" | "mobile" => {
            let auth = req
                .authorization
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "移动云盘需要 139 Authorization".to_string()))?;
            ("pan139", Credential::Yun139 {
                authorization: auth.to_string(),
                drive_type: "personal_new".into(),
            })
        }
        "cloud189" | "189" | "tianyi" => {
            let access = req.access_token.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("");
            let refresh = req.refresh_token.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("");
            // 兼容旧配置：qr_redirect_url 一次性已失效，但保留字段避免旧账号崩溃
            let qr_redirect = req.qr_redirect_url.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("");
            let (u, p) = if access.is_empty() && qr_redirect.is_empty() {
                userpass
                    .ok_or((StatusCode::BAD_REQUEST, "天翼云盘需要账号密码（或扫码登录）".to_string()))?
            } else {
                // 扫码登录：账号密码可留空，用 token 换取会话
                (
                    req.username.clone().unwrap_or_default(),
                    req.password.clone().unwrap_or_default(),
                )
            };
            ("cloud189", Credential::Cloud189 {
                username: u,
                password: p,
                access_token: access.to_string(),
                refresh_token: refresh.to_string(),
                qr_redirect_url: qr_redirect.to_string(),
                cookie: cookie.clone().unwrap_or_default(),
            })
        }
        "local" => {
            let root_path = req
                .root_path
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "本机存储需要挂载目录路径".to_string()))?;
            ("local", Credential::Local {
                root_path: root_path.to_string(),
                recycle_bin_path: req.recycle_bin_path.clone().unwrap_or_default(),
                show_hidden: req.show_hidden.unwrap_or(true),
                mkdir_perm: req.mkdir_perm.clone().unwrap_or_default(),
            })
        }
        "webdav" => {
            let url = req
                .url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "WebDAV 需要服务器地址".to_string()))?;
            ("webdav", Credential::Webdav {
                url: url.to_string(),
                username: req.username.clone().unwrap_or_default(),
                password: req.password.clone().unwrap_or_default(),
                root_path: req
                    .root_path
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("/")
                    .to_string(),
                skip_tls_verify: req.skip_tls_verify.unwrap_or(false),
            })
        }
        "123pan_share" | "123share" => {
            let share_key = req
                .share_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "123 分享需要 shareKey".to_string()))?;
            ("123pan_share", Credential::Pan123Share {
                share_key: share_key.to_string(),
                share_pwd: req.share_pwd.clone().unwrap_or_default(),
                access_token: req.access_token.clone().unwrap_or_default(),
            })
        }
        "weiyun" => {
            let cookies = req
                .cookies
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "腾讯微云需要登录 cookie".to_string()))?;
            ("weiyun", Credential::Weiyun {
                cookies: cookies.to_string(),
                root_folder_id: String::new(),
                order_by: req.order_by.clone().unwrap_or_else(|| "name".into()),
                order_direction: req.order_direction.clone().unwrap_or_else(|| "asc".into()),
                upload_thread: req.upload_thread.unwrap_or(4),
            })
        }
        "onedrive" => {
            let rt = refresh.ok_or((
                StatusCode::BAD_REQUEST,
                "OneDrive 需要 refresh_token".to_string(),
            ))?;
            ("onedrive", Credential::Onedrive {
                region: req
                    .region
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("global")
                    .to_string(),
                is_sharepoint: req.is_sharepoint,
                site_id: req.site_id.clone().unwrap_or_default(),
                root_path: req
                    .root_path
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("/")
                    .to_string(),
                refresh_token: rt,
                access_token: String::new(),
                use_online_api: req.use_online_api.unwrap_or(true),
                api_address: req.api_address.clone().unwrap_or_default(),
                client_id: req.client_id.clone().unwrap_or_default(),
                client_secret: req.client_secret.clone().unwrap_or_default(),
                redirect_uri: req.redirect_uri.clone().unwrap_or_default(),
                chunk_size: req.chunk_size.unwrap_or(5),
                custom_host: req.custom_host.clone().unwrap_or_default(),
            })
        }
        "google_drive" | "google" | "googledrive" => {
            let rt = refresh.ok_or((
                StatusCode::BAD_REQUEST,
                "Google Drive 需要 refresh_token".to_string(),
            ))?;
            ("google_drive", Credential::GoogleDrive {
                refresh_token: rt,
                access_token: String::new(),
                root_folder_id: req.root_folder_id.clone().unwrap_or_default(),
            })
        }

        "s3" => {
            let bucket = req.bucket.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "S3 需要 bucket".to_string()))?;
            let endpoint = req.endpoint.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "S3 需要 endpoint".to_string()))?;
            let access_key_id = req.access_key_id.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "S3 需要 access_key_id".to_string()))?;
            let secret_access_key = req.secret_access_key.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "S3 需要 secret_access_key".to_string()))?;
            ("s3", Credential::S3 {
                bucket: bucket.to_string(),
                endpoint: endpoint.to_string(),
                region: req.region.clone().unwrap_or_else(|| "us-east-1".into()),
                access_key_id: access_key_id.to_string(),
                secret_access_key: secret_access_key.to_string(),
                session_token: req.session_token.clone().unwrap_or_default(),
                custom_host: req.custom_host.clone().unwrap_or_default(),
                force_path_style: req.force_path_style.unwrap_or(false),
                sign_url_expire: req.sign_url_expire.unwrap_or(4),
                root_path: req.root_path.clone().unwrap_or_else(|| "/".into()),
            })
        }
        "sftp" => {
            let address = req.address.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "SFTP 需要 address".to_string()))?;
            let username = req.username.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "SFTP 需要 username".to_string()))?;
            ("sftp", Credential::Sftp {
                address: address.to_string(),
                username: username.to_string(),
                password: req.password.clone().unwrap_or_default(),
                private_key: req.private_key.clone().unwrap_or_default(),
                passphrase: req.passphrase.clone().unwrap_or_default(),
                root_path: req.root_path.clone().unwrap_or_else(|| "/".into()),
                ignore_symlink_error: req.ignore_symlink_error.unwrap_or(false),
            })
        }
        "ftp" => {
            let address = req.address.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "FTP 需要 address".to_string()))?;
            let username = req.username.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "FTP 需要 username".to_string()))?;
            let password = req.password.clone().unwrap_or_default();
            ("ftp", Credential::Ftp {
                address: address.to_string(),
                username: username.to_string(),
                password,
                encoding: req.encoding.clone().unwrap_or_default(),
                root_path: req.root_path.clone().unwrap_or_else(|| "/".into()),
                cwd_list: req.cwd_list.unwrap_or(false),
            })
        }
        "smb" => {
            let address = req.address.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "SMB 需要 address".to_string()))?;
            let username = req.username.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "SMB 需要 username".to_string()))?;
            let share_name = req.share_name.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "SMB 需要 share_name".to_string()))?;
            ("smb", Credential::Smb {
                address: address.to_string(),
                username: username.to_string(),
                password: req.password.clone().unwrap_or_default(),
                share_name: share_name.to_string(),
                root_path: req.root_path.clone().unwrap_or_default(),
            })
        }
        "alist_v3" => {
            let url = req.url.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "AList V3 需要 url".to_string()))?;
            ("alist_v3", Credential::AlistV3 {
                url: url.to_string(),
                meta_password: req.meta_password.clone().unwrap_or_default(),
                username: req.username.clone().unwrap_or_default(),
                password: req.password.clone().unwrap_or_default(),
                token: req.token.clone().unwrap_or_default(),
                pass_ip_to_upstream: req.pass_ip_to_upstream.unwrap_or(true),
                pass_ua_to_upstream: req.pass_ua_to_upstream.unwrap_or(true),
                pass_refresh_flag_to_upstream: req.pass_refresh_flag_to_upstream.unwrap_or(false),
                forward_archive_requests: req.forward_archive_requests.unwrap_or(true),
            })
        }
        "github_releases" => {
            let repo_structure = req.repo_structure.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "GitHub Releases 需要 repo_structure".to_string()))?;
            ("github_releases", Credential::GithubReleases {
                repo_structure: repo_structure.to_string(),
                token: req.token.clone().unwrap_or_default(),
                show_all_version: req.show_all_version.unwrap_or(false),
                show_source_code: req.show_source_code.unwrap_or(false),
                gh_proxy: req.gh_proxy.clone().unwrap_or_default(),
                per_page: req.per_page.unwrap_or(30),
                max_page: req.max_page.unwrap_or(0),
                show_readme: req.show_readme.unwrap_or(true),
            })
        }
        "pikpak" => {
            let username = req.username.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "PikPak 需要 username".to_string()))?;
            let password = req.password.clone().unwrap_or_default();
            ("pikpak", Credential::PikPak {
                username: username.to_string(),
                password,
                refresh_token: req.refresh_token.clone().unwrap_or_default(),
                access_token: req.access_token.clone().unwrap_or_default(),
                device_id: req.device_id.clone().unwrap_or_default(),
                platform: req.platform.clone().unwrap_or_else(|| "web".into()),
                root_folder_id: req.root_folder_id.clone().unwrap_or_default(),
                captcha_token: req.captcha_token.clone().unwrap_or_default(),
                disable_media_link: req.disable_media_link.unwrap_or(true),
                skip_verification: req.skip_verification.unwrap_or(false),
            })
        }
        "onedrive_share" => {
            let url = req.url.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "OneDrive 分享需要 url".to_string()))?;
            ("onedrive_share", Credential::OnedriveShare {
                url: url.to_string(),
                password: req.password.clone().unwrap_or_default(),
            })
        }
        "dropbox" => {
            let refresh_token = req.refresh_token.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "Dropbox 需要 refresh_token".to_string()))?;
            ("dropbox", Credential::Dropbox {
                refresh_token: refresh_token.to_string(),
                access_token: req.access_token.clone().unwrap_or_default(),
                root_path: req.root_path.clone().unwrap_or_default(),
                use_online_api: req.use_online_api.unwrap_or(true),
                client_id: req.client_id.clone().unwrap_or_default(),
                client_secret: req.client_secret.clone().unwrap_or_default(),
            })
        }
        "google_photo" => {
            let refresh_token = req.refresh_token.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "Google Photos 需要 refresh_token".to_string()))?;
            ("google_photo", Credential::GooglePhoto {
                refresh_token: refresh_token.to_string(),
                access_token: req.access_token.clone().unwrap_or_default(),
                client_id: req.client_id.clone().unwrap_or_default(),
                client_secret: req.client_secret.clone().unwrap_or_default(),
            })
        }
        "pan115_open" | "115_open" => {
            let access_token = req.access_token.clone().unwrap_or_default();
            let refresh_token = req.refresh_token.clone().unwrap_or_default();
            if access_token.is_empty() && refresh_token.is_empty() {
                return Err((StatusCode::BAD_REQUEST, "115 Open 需要 access_token 或 refresh_token".into()));
            }
            ("pan115_open", Credential::Pan115Open {
                access_token,
                refresh_token,
                order_by: req.order_by.clone().unwrap_or_default(),
                order_direction: req.order_direction.clone().unwrap_or_default(),
                limit_rate: req.limit_rate.unwrap_or(1.0),
                page_size: req.page_size.unwrap_or(200),
                user_agent: req.user_agent.clone().unwrap_or_default(),
            })
        }
        "pan115_share" | "115_share" => {
            let share_code = req.share_code.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "115 分享需要 share_code".to_string()))?;
            ("pan115_share", Credential::Pan115Share {
                cookie: req.cookie.clone().unwrap_or_default(),
                share_code: share_code.to_string(),
                receive_code: req.receive_code.clone().unwrap_or_default(),
                page_size: req.page_size.unwrap_or(1000),
                limit_rate: req.limit_rate.unwrap_or(2.0),
                user_agent: req.user_agent.clone().unwrap_or_default(),
            })
        }
        "pan123_open" | "123_open" => {
            ("pan123_open", Credential::Pan123Open {
                client_id: req.client_id.clone().unwrap_or_default(),
                client_secret: req.client_secret.clone().unwrap_or_default(),
                refresh_token: req.refresh_token.clone().unwrap_or_default(),
                access_token: req.access_token.clone().unwrap_or_default(),
                use_online_api: req.use_online_api.unwrap_or(true),
                api_address: req.api_address.clone().unwrap_or_default(),
                upload_thread: req.upload_thread.unwrap_or(3),
                direct_link: req.direct_link.unwrap_or(false),
                direct_link_private_key: req.direct_link_private_key.clone().unwrap_or_default(),
                direct_link_valid_duration: req.direct_link_valid_duration.unwrap_or(30),
            })
        }
        "pan123_link" | "123_link" => {
            let origin_urls = req.origin_urls.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "123PanLink 需要 origin_urls".to_string()))?;
            ("pan123_link", Credential::Pan123Link {
                origin_urls: origin_urls.to_string(),
                private_key: req.private_key.clone().unwrap_or_default(),
                uid: req.uid.unwrap_or(0),
                valid_duration: req.valid_duration.unwrap_or(30),
            })
        }
        "aliyundrive" => {
            let refresh_token = req.refresh_token.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "阿里云盘(旧)需要 refresh_token".to_string()))?;
            ("aliyundrive", Credential::Aliyundrive {
                refresh_token: refresh_token.to_string(),
                access_token: req.access_token.clone().unwrap_or_default(),
            })
        }
        "aliyundrive_share" => {
            let refresh_token = req.refresh_token.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "阿里分享需要 refresh_token".to_string()))?;
            let share_id = req.share_id.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "阿里分享需要 share_id".to_string()))?;
            ("aliyundrive_share", Credential::AliyundriveShare {
                refresh_token: refresh_token.to_string(),
                access_token: req.access_token.clone().unwrap_or_default(),
                share_id: share_id.to_string(),
                share_pwd: req.share_pwd.clone().unwrap_or_default(),
                root_folder_id: req.root_folder_id.clone().unwrap_or_default(),
                order_by: req.order_by.clone().unwrap_or_default(),
                order_direction: req.order_direction.clone().unwrap_or_default(),
            })
        }
        "quark_open" => {
            let refresh_token = req.refresh_token.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "夸克 Open 需要 refresh_token".to_string()))?;
            let app_id = req.app_id.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "夸克 Open 需要 app_id".to_string()))?;
            let sign_key = req.sign_key.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "夸克 Open 需要 sign_key".to_string()))?;
            ("quark_open", Credential::QuarkOpen {
                refresh_token: refresh_token.to_string(),
                access_token: req.access_token.clone().unwrap_or_default(),
                app_id: app_id.to_string(),
                sign_key: sign_key.to_string(),
                use_online_api: req.use_online_api.unwrap_or(true),
                api_address: req.api_address.clone().unwrap_or_default(),
            })
        }
        "quark_tv" => {
            ("quark_tv", Credential::QuarkTv {
                refresh_token: req.refresh_token.clone().unwrap_or_default(),
                access_token: req.access_token.clone().unwrap_or_default(),
                device_id: req.device_id.clone().unwrap_or_default(),
                link_method: req.link_method.clone().unwrap_or_else(|| "download".into()),
                order_by: req.order_by.clone().unwrap_or_else(|| "updated_at".into()),
                order_direction: req.order_direction.clone().unwrap_or_else(|| "desc".into()),
            })
        }
        "uc_tv" => {
            ("uc_tv", Credential::UcTv {
                refresh_token: req.refresh_token.clone().unwrap_or_default(),
                access_token: req.access_token.clone().unwrap_or_default(),
                device_id: req.device_id.clone().unwrap_or_default(),
                link_method: req.link_method.clone().unwrap_or_else(|| "download".into()),
                order_by: req.order_by.clone().unwrap_or_else(|| "updated_at".into()),
                order_direction: req.order_direction.clone().unwrap_or_else(|| "desc".into()),
            })
        }

        "pikpak_share" => {
            let share_id = req.share_id.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "PikPak 分享需要 share_id".to_string()))?;
            ("pikpak_share", Credential::PikPakShare {
                share_id: share_id.to_string(),
                share_pwd: req.share_pwd.clone().unwrap_or_default(),
                platform: req.platform.clone().unwrap_or_else(|| "web".into()),
                device_id: req.device_id.clone().unwrap_or_default(),
                use_transcoding_address: req.use_transcoding_address.unwrap_or(false),
                root_folder_id: req.root_folder_id.clone().unwrap_or_default(),
            })
        }
        "onedrive_app" => {
            let client_id = req.client_id.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "OneDrive APP 需要 client_id".to_string()))?;
            let client_secret = req.client_secret.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "OneDrive APP 需要 client_secret".to_string()))?;
            let email = req.email.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "OneDrive APP 需要用户邮箱 email".to_string()))?;
            ("onedrive_app", Credential::OnedriveApp {
                region: req.region.clone().unwrap_or_else(|| "global".into()),
                client_id: client_id.to_string(),
                client_secret: client_secret.to_string(),
                tenant_id: req.tenant_id.clone().unwrap_or_default(),
                email: email.to_string(),
                custom_host: req.custom_host.clone().unwrap_or_default(),
                root_path: req.root_path.clone().unwrap_or_else(|| "/".into()),
                is_sharepoint: req.is_sharepoint,
                site_id: req.site_id.clone().unwrap_or_default(),
                chunk_size: req.chunk_size.unwrap_or(5),
            })
        }
        "openlist" => {
            let url = req.url.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "OpenList 需要 url".to_string()))?;
            ("openlist", Credential::Openlist {
                url: url.to_string(),
                meta_password: req.meta_password.clone().unwrap_or_default(),
                username: req.username.clone().unwrap_or_default(),
                password: req.password.clone().unwrap_or_default(),
                token: req.token.clone().unwrap_or_default(),
                pass_ip_to_upstream: req.pass_ip_to_upstream.unwrap_or(true),
                pass_ua_to_upstream: req.pass_ua_to_upstream.unwrap_or(true),
                pass_refresh_flag_to_upstream: req.pass_refresh_flag_to_upstream.unwrap_or(false),
                forward_archive_requests: req.forward_archive_requests.unwrap_or(true),
            })
        }
        "openlist_share" => {
            let url = req.url.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "OpenList 分享需要 url".to_string()))?;
            let share_id = req.share_id.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "OpenList 分享需要 share_id".to_string()))?;
            ("openlist_share", Credential::OpenlistShare {
                url: url.to_string(),
                share_id: share_id.to_string(),
                share_pwd: req.share_pwd.clone().unwrap_or_default(),
            })
        }
        "virtual" => {
            ("virtual", Credential::Virtual {
                num_file: req.num_file.unwrap_or(5),
                // 新建时缺省 30（对齐 Go）
                num_folder: req.num_folder.unwrap_or(30),
                max_file_size: req.max_file_size.unwrap_or(1_073_741_824),
                min_file_size: req.min_file_size.unwrap_or(1_048_576),
            })
        }
        "bunny" => {
            let bucket = req.bucket.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "Bunny 需要 bucket".to_string()))?;
            let access_key_id = req.access_key_id.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "Bunny 需要 access_key_id".to_string()))?;
            let secret_access_key = req.secret_access_key.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "Bunny 需要 secret_access_key".to_string()))?;
            ("bunny", Credential::Bunny {
                bucket: bucket.to_string(),
                endpoint: req.endpoint.clone().unwrap_or_default(),
                region: req.region.clone().unwrap_or_else(|| "us-east-1".into()),
                access_key_id: access_key_id.to_string(),
                secret_access_key: secret_access_key.to_string(),
                root_path: req.root_path.clone().unwrap_or_else(|| "/".into()),
            })
        }
        "yandex_disk" => {
            let refresh_token = req.refresh_token.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "Yandex.Disk 需要 refresh_token".to_string()))?;
            ("yandex_disk", Credential::YandexDisk {
                refresh_token: refresh_token.to_string(),
                access_token: req.access_token.clone().unwrap_or_default(),
                use_online_api: req.use_online_api.unwrap_or(true),
                api_address: req.api_address.clone().unwrap_or_default(),
                client_id: req.client_id.clone().unwrap_or_default(),
                client_secret: req.client_secret.clone().unwrap_or_default(),
                root_path: req.root_path.clone().unwrap_or_else(|| "/".into()),
            })
        }
        "seafile" => {
            let address = req.address.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "Seafile 需要 address".to_string()))?;
            ("seafile", Credential::Seafile {
                address: address.to_string(),
                username: req.username.clone().unwrap_or_default(),
                password: req.password.clone().unwrap_or_default(),
                token: req.token.clone().unwrap_or_default(),
                repo_id: req.repo_id.clone().unwrap_or_default(),
                repo_pwd: req.repo_pwd.clone().unwrap_or_default(),
                root_path: req.root_path.clone().unwrap_or_else(|| "/".into()),
            })
        }
        "kodbox" => {
            let address = req.address.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "KodBox 需要 address".to_string()))?;
            ("kodbox", Credential::Kodbox {
                address: address.to_string(),
                username: req.username.clone().unwrap_or_default(),
                password: req.password.clone().unwrap_or_default(),
                root_path: req.root_path.clone().unwrap_or_default(),
            })
        }
        "cloudreve_v4" => {
            let address = req.address.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "Cloudreve V4 需要 address".to_string()))?;
            ("cloudreve_v4", Credential::CloudreveV4 {
                address: address.to_string(),
                username: req.username.clone().unwrap_or_default(),
                password: req.password.clone().unwrap_or_default(),
                access_token: req.access_token.clone().unwrap_or_default(),
                refresh_token: req.refresh_token.clone().unwrap_or_default(),
                root_path: req.root_path.clone().unwrap_or_else(|| "/".into()),
            })
        }
        "terabox" => {
            let cookie = cookie.ok_or((StatusCode::BAD_REQUEST, "Terabox 需要 cookie".to_string()))?;
            ("terabox", Credential::Terabox {
                cookie,
                download_api: req.download_api.clone().unwrap_or_else(|| "official".into()),
                root_path: req.root_path.clone().unwrap_or_else(|| "/".into()),
                order_by: req.order_by.clone().unwrap_or_else(|| "name".into()),
                order_direction: req.order_direction.clone().unwrap_or_else(|| "asc".into()),
            })
        }
        "ilanzou" => {
            let username = req.username.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "蓝奏云优创需要账号".to_string()))?;
            let password = req.password.clone().unwrap_or_default();
            ("ilanzou", Credential::Ilanzou {
                site: req.site.clone().unwrap_or_else(|| "ilanzou".into()),
                username: username.to_string(),
                password,
                root_folder_id: req.root_folder_id.clone().unwrap_or_else(|| "0".into()),
                ip: req.ip.clone().unwrap_or_default(),
            })
        }
        other => {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("不支持的网盘类型: {other}"),
            ))
        }
    };

    // 本机存储的根目录即挂载路径；其余驱动默认根 id 见 default_root_fid
    let root_fid = default_root_fid(driver_kind, &cred);

    let id = uuid::Uuid::new_v4().to_string();
    let driver = Driver::new(&id, &cred, st.store.clone())
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;

    let acc = Account {
        id: id.clone(),
        name: if req.name.trim().is_empty() {
            driver_display_name(driver_kind).to_string()
        } else {
            req.name.trim().to_string()
        },
        cred,
        root_fid,
        server_proxy: req.server_proxy,
        enabled: true,
    };
    {
        let mut data = st.store.data.lock().unwrap();
        data.accounts.push(acc.clone());
        st.store
            .save(&data)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("保存配置失败: {e}")))?;
    }
    st.drivers.lock().unwrap().insert(id.clone(), Arc::new(driver));

    Ok(Json(json!({ "id": id, "name": acc.name, "driver": driver_kind })))
}

/// GET /api/accounts/{id}/secret —— 返回该账号的凭据明细，仅用于编辑表单回填
///
/// 注意：此接口会返回 cookie / 密码 / refresh_token 等敏感信息，
/// 仅应由已登录的面板管理员在编辑账号时调用（受 /api/accounts 路由已有的鉴权保护）。
pub(crate) async fn get_account_secret(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let data = st.store.data.lock().unwrap();
    let acc = data
        .accounts
        .iter()
        .find(|a| a.id == id)
        .ok_or((StatusCode::NOT_FOUND, "账号不存在".to_string()))?;

    let mut out = json!({
        "id": acc.id,
        "name": acc.name,
        "server_proxy": acc.server_proxy,
    });

    match &acc.cred {
        Credential::Quark { cookie, order_by, order_direction, use_transcoding_address, only_list_video_file } => {
            out["driver"] = json!("quark");
            out["cookie"] = json!(cookie);
            out["order_by"] = json!(order_by);
            out["order_direction"] = json!(order_direction);
            out["use_transcoding_address"] = json!(use_transcoding_address);
            out["only_list_video_file"] = json!(only_list_video_file);
        }
        Credential::QuarkUC { cookie, order_by, order_direction, use_transcoding_address, only_list_video_file } => {
            out["driver"] = json!("quark_uc");
            out["cookie"] = json!(cookie);
            out["order_by"] = json!(order_by);
            out["order_direction"] = json!(order_direction);
            out["use_transcoding_address"] = json!(use_transcoding_address);
            out["only_list_video_file"] = json!(only_list_video_file);
        }
        Credential::Pan123 { username, password, .. } => {
            out["driver"] = json!("123pan");
            out["username"] = json!(username);
            out["password"] = json!(password);
        }
        Credential::AliyundriveOpen {
            refresh_token, alipan_type, drive_type, root_folder_id, order_by, order_direction,
            use_online_api, api_url_address, client_id, client_secret, remove_way,
            rapid_upload, internal_upload, livp_download_format, callback_concurrency, ..
        } => {
            out["driver"] = json!("aliyundrive_open");
            out["refresh_token"] = json!(refresh_token);
            out["alipan_type"] = json!(alipan_type);
            out["drive_type"] = json!(drive_type);
            out["root_folder_id"] = json!(root_folder_id);
            out["order_by"] = json!(order_by);
            out["order_direction"] = json!(order_direction);
            out["use_online_api"] = json!(use_online_api);
            out["api_url_address"] = json!(api_url_address);
            out["client_id"] = json!(client_id);
            out["client_secret"] = json!(client_secret);
            out["remove_way"] = json!(remove_way);
            out["rapid_upload"] = json!(rapid_upload);
            out["internal_upload"] = json!(internal_upload);
            out["livp_download_format"] = json!(livp_download_format);
            out["callback_concurrency"] = json!(callback_concurrency);
        }
        Credential::BaiduNetdisk {
            refresh_token, order_by, order_direction, download_api, use_online_api, api_address, client_id, client_secret, custom_crack_ua, upload_thread, upload_slice_timeout, upload_api, use_dynamic_upload_api, custom_upload_part_size, low_bandwith_upload_mode, only_list_video_file, ..
        } => {
            out["driver"] = json!("baidu_netdisk");
            out["refresh_token"] = json!(refresh_token);
            out["order_by"] = json!(order_by);
            out["order_direction"] = json!(order_direction);
            out["download_api"] = json!(download_api);
            out["use_online_api"] = json!(use_online_api);
            out["api_address"] = json!(api_address);
            out["client_id"] = json!(client_id);
            out["client_secret"] = json!(client_secret);
            out["custom_crack_ua"] = json!(custom_crack_ua);
            out["upload_thread"] = json!(upload_thread);
            out["upload_slice_timeout"] = json!(upload_slice_timeout);
            out["upload_api"] = json!(upload_api);
            out["use_dynamic_upload_api"] = json!(use_dynamic_upload_api);
            out["custom_upload_part_size"] = json!(custom_upload_part_size);
            out["low_bandwith_upload_mode"] = json!(low_bandwith_upload_mode);
            out["only_list_video_file"] = json!(only_list_video_file);
        }
        Credential::Pan115 { cookie, page_size, limit_rate, user_agent } => {
            out["driver"] = json!("pan115");
            out["cookie"] = json!(cookie);
            out["page_size"] = json!(page_size);
            out["limit_rate"] = json!(limit_rate);
            out["user_agent"] = json!(user_agent);
        }
        Credential::Thunder { username, password, .. } => {
            out["driver"] = json!("thunder");
            out["username"] = json!(username);
            out["password"] = json!(password);
        }
        Credential::Lanzou { cookie, account, password } => {
            out["driver"] = json!("lanzou");
            out["cookie"] = json!(cookie);
            out["username"] = json!(account);
            out["password"] = json!(password);
        }
        Credential::Yun139 { authorization, drive_type } => {
            out["driver"] = json!("pan139");
            out["authorization"] = json!(authorization);
            out["drive_type"] = json!(drive_type);
        }
        Credential::Cloud189 { username, password, access_token, refresh_token, qr_redirect_url, cookie } => {
            out["driver"] = json!("cloud189");
            out["username"] = json!(username);
            out["password"] = json!(password);
            out["access_token"] = json!(access_token);
            out["refresh_token"] = json!(refresh_token);
            out["qr_redirect_url"] = json!(qr_redirect_url);
            out["cookie"] = json!(cookie);
        }
        Credential::Local { root_path, recycle_bin_path, show_hidden, mkdir_perm } => {
            out["driver"] = json!("local");
            out["root_path"] = json!(root_path);
            out["recycle_bin_path"] = json!(recycle_bin_path);
            out["show_hidden"] = json!(show_hidden);
            out["mkdir_perm"] = json!(mkdir_perm);
        }
        Credential::Webdav { url, username, password, root_path, skip_tls_verify } => {
            out["driver"] = json!("webdav");
            out["url"] = json!(url);
            out["username"] = json!(username);
            out["password"] = json!(password);
            out["root_path"] = json!(root_path);
            out["skip_tls_verify"] = json!(skip_tls_verify);
        }
        Credential::Pan123Share { share_key, share_pwd, access_token } => {
            out["driver"] = json!("123pan_share");
            out["share_key"] = json!(share_key);
            out["share_pwd"] = json!(share_pwd);
            out["access_token"] = json!(access_token);
        }
        Credential::Weiyun { cookies, root_folder_id, order_by, order_direction, upload_thread } => {
            out["driver"] = json!("weiyun");
            out["cookies"] = json!(cookies);
            out["root_folder_id"] = json!(root_folder_id);
            out["order_by"] = json!(order_by);
            out["order_direction"] = json!(order_direction);
            out["upload_thread"] = json!(upload_thread);
        }
        Credential::Onedrive {
            region, is_sharepoint, site_id, root_path, refresh_token,
            use_online_api, api_address, client_id, client_secret, redirect_uri, chunk_size, custom_host, ..
        } => {
            out["driver"] = json!("onedrive");
            out["region"] = json!(region);
            out["is_sharepoint"] = json!(is_sharepoint);
            out["site_id"] = json!(site_id);
            out["root_path"] = json!(root_path);
            out["refresh_token"] = json!(refresh_token);
            out["use_online_api"] = json!(use_online_api);
            out["api_address"] = json!(api_address);
            out["client_id"] = json!(client_id);
            out["client_secret"] = json!(client_secret);
            out["redirect_uri"] = json!(redirect_uri);
            out["chunk_size"] = json!(chunk_size);
            out["custom_host"] = json!(custom_host);
        }
        Credential::GoogleDrive { refresh_token, root_folder_id, .. } => {
            out["driver"] = json!("google_drive");
            out["refresh_token"] = json!(refresh_token);
            out["root_folder_id"] = json!(root_folder_id);
        }
        Credential::S3 {
            bucket, endpoint, region, access_key_id, secret_access_key,
            session_token, custom_host, force_path_style, sign_url_expire, root_path,
        } => {
            out["driver"] = json!("s3");
            out["bucket"] = json!(bucket);
            out["endpoint"] = json!(endpoint);
            out["region"] = json!(region);
            out["access_key_id"] = json!(access_key_id);
            out["secret_access_key"] = json!(secret_access_key);
            out["session_token"] = json!(session_token);
            out["custom_host"] = json!(custom_host);
            out["force_path_style"] = json!(force_path_style);
            out["sign_url_expire"] = json!(sign_url_expire);
            out["root_path"] = json!(root_path);
        }
        Credential::Sftp {
            address, username, password, private_key, passphrase, root_path, ignore_symlink_error,
        } => {
            out["driver"] = json!("sftp");
            out["address"] = json!(address);
            out["username"] = json!(username);
            out["password"] = json!(password);
            out["private_key"] = json!(private_key);
            out["passphrase"] = json!(passphrase);
            out["root_path"] = json!(root_path);
            out["ignore_symlink_error"] = json!(ignore_symlink_error);
        }
        Credential::Ftp {
            address, username, password, encoding, root_path, cwd_list,
        } => {
            out["driver"] = json!("ftp");
            out["address"] = json!(address);
            out["username"] = json!(username);
            out["password"] = json!(password);
            out["encoding"] = json!(encoding);
            out["root_path"] = json!(root_path);
            out["cwd_list"] = json!(cwd_list);
        }
        Credential::Smb {
            address, username, password, share_name, root_path,
        } => {
            out["driver"] = json!("smb");
            out["address"] = json!(address);
            out["username"] = json!(username);
            out["password"] = json!(password);
            out["share_name"] = json!(share_name);
            out["root_path"] = json!(root_path);
        }
        Credential::AlistV3 {
            url, meta_password, username, password, token,
            pass_ip_to_upstream, pass_ua_to_upstream, pass_refresh_flag_to_upstream, forward_archive_requests,
        } => {
            out["driver"] = json!("alist_v3");
            out["url"] = json!(url);
            out["meta_password"] = json!(meta_password);
            out["username"] = json!(username);
            out["password"] = json!(password);
            out["token"] = json!(token);
            out["pass_ip_to_upstream"] = json!(pass_ip_to_upstream);
            out["pass_ua_to_upstream"] = json!(pass_ua_to_upstream);
            out["pass_refresh_flag_to_upstream"] = json!(pass_refresh_flag_to_upstream);
            out["forward_archive_requests"] = json!(forward_archive_requests);
        }
        Credential::GithubReleases {
            repo_structure, token, show_all_version, show_source_code, gh_proxy, per_page, max_page, show_readme,
        } => {
            out["driver"] = json!("github_releases");
            out["repo_structure"] = json!(repo_structure);
            out["token"] = json!(token);
            out["show_all_version"] = json!(show_all_version);
            out["show_source_code"] = json!(show_source_code);
            out["gh_proxy"] = json!(gh_proxy);
            out["per_page"] = json!(per_page);
            out["max_page"] = json!(max_page);
            out["show_readme"] = json!(show_readme);
        }
        Credential::PikPak {
            username, password, refresh_token, access_token, device_id,
            platform, root_folder_id, captcha_token, disable_media_link, skip_verification,
        } => {
            out["driver"] = json!("pikpak");
            out["username"] = json!(username);
            out["password"] = json!(password);
            out["refresh_token"] = json!(refresh_token);
            out["access_token"] = json!(access_token);
            out["device_id"] = json!(device_id);
            out["platform"] = json!(platform);
            out["root_folder_id"] = json!(root_folder_id);
            out["captcha_token"] = json!(captcha_token);
            out["disable_media_link"] = json!(disable_media_link);
            out["skip_verification"] = json!(skip_verification);
        }
        Credential::OnedriveShare { url, password } => {
            out["driver"] = json!("onedrive_share");
            out["url"] = json!(url);
            out["password"] = json!(password);
        }
        Credential::Dropbox {
            refresh_token, access_token, root_path, use_online_api, client_id, client_secret,
        } => {
            out["driver"] = json!("dropbox");
            out["refresh_token"] = json!(refresh_token);
            out["access_token"] = json!(access_token);
            out["root_path"] = json!(root_path);
            out["use_online_api"] = json!(use_online_api);
            out["client_id"] = json!(client_id);
            out["client_secret"] = json!(client_secret);
        }
        Credential::GooglePhoto {
            refresh_token, access_token, client_id, client_secret,
        } => {
            out["driver"] = json!("google_photo");
            out["refresh_token"] = json!(refresh_token);
            out["access_token"] = json!(access_token);
            out["client_id"] = json!(client_id);
            out["client_secret"] = json!(client_secret);
        }
        Credential::Pan115Open { access_token, refresh_token, order_by, order_direction, limit_rate, page_size, user_agent } => {
            out["driver"] = json!("pan115_open");
            out["access_token"] = json!(access_token);
            out["refresh_token"] = json!(refresh_token);
            out["order_by"] = json!(order_by);
            out["order_direction"] = json!(order_direction);
            out["limit_rate"] = json!(limit_rate);
            out["page_size"] = json!(page_size);
            out["user_agent"] = json!(user_agent);
        }
        Credential::Pan115Share { cookie, share_code, receive_code, page_size, limit_rate, user_agent } => {
            out["driver"] = json!("pan115_share");
            out["cookie"] = json!(cookie);
            out["share_code"] = json!(share_code);
            out["receive_code"] = json!(receive_code);
            out["page_size"] = json!(page_size);
            out["limit_rate"] = json!(limit_rate);
            out["user_agent"] = json!(user_agent);
        }
        Credential::Pan123Open {
            client_id, client_secret, refresh_token, access_token, use_online_api, api_address,
            upload_thread, direct_link, direct_link_private_key, direct_link_valid_duration,
        } => {
            out["driver"] = json!("pan123_open");
            out["client_id"] = json!(client_id);
            out["client_secret"] = json!(client_secret);
            out["refresh_token"] = json!(refresh_token);
            out["access_token"] = json!(access_token);
            out["use_online_api"] = json!(use_online_api);
            out["api_address"] = json!(api_address);
            out["upload_thread"] = json!(upload_thread);
            out["direct_link"] = json!(direct_link);
            out["direct_link_private_key"] = json!(direct_link_private_key);
            out["direct_link_valid_duration"] = json!(direct_link_valid_duration);
        }
        Credential::Pan123Link { origin_urls, private_key, uid, valid_duration } => {
            out["driver"] = json!("pan123_link");
            out["origin_urls"] = json!(origin_urls);
            out["private_key"] = json!(private_key);
            out["uid"] = json!(uid);
            out["valid_duration"] = json!(valid_duration);
        }
        Credential::Aliyundrive { refresh_token, access_token } => {
            out["driver"] = json!("aliyundrive");
            out["refresh_token"] = json!(refresh_token);
            out["access_token"] = json!(access_token);
        }
        Credential::AliyundriveShare {
            refresh_token, access_token, share_id, share_pwd, root_folder_id, order_by, order_direction,
        } => {
            out["driver"] = json!("aliyundrive_share");
            out["refresh_token"] = json!(refresh_token);
            out["access_token"] = json!(access_token);
            out["share_id"] = json!(share_id);
            out["share_pwd"] = json!(share_pwd);
            out["root_folder_id"] = json!(root_folder_id);
            out["order_by"] = json!(order_by);
            out["order_direction"] = json!(order_direction);
        }
        Credential::QuarkOpen { refresh_token, access_token, app_id, sign_key, use_online_api, api_address } => {
            out["driver"] = json!("quark_open");
            out["refresh_token"] = json!(refresh_token);
            out["access_token"] = json!(access_token);
            out["app_id"] = json!(app_id);
            out["sign_key"] = json!(sign_key);
            out["use_online_api"] = json!(use_online_api);
            out["api_address"] = json!(api_address);
        }
        Credential::QuarkTv { refresh_token, access_token, device_id, link_method, order_by, order_direction } => {
            out["driver"] = json!("quark_tv");
            out["refresh_token"] = json!(refresh_token);
            out["access_token"] = json!(access_token);
            out["device_id"] = json!(device_id);
            out["link_method"] = json!(link_method);
            out["order_by"] = json!(order_by);
            out["order_direction"] = json!(order_direction);
        }
        Credential::UcTv { refresh_token, access_token, device_id, link_method, order_by, order_direction } => {
            out["driver"] = json!("uc_tv");
            out["refresh_token"] = json!(refresh_token);
            out["access_token"] = json!(access_token);
            out["device_id"] = json!(device_id);
            out["link_method"] = json!(link_method);
            out["order_by"] = json!(order_by);
            out["order_direction"] = json!(order_direction);
        }
        Credential::PikPakShare {
            share_id, share_pwd, platform, device_id, use_transcoding_address, root_folder_id,
        } => {
            out["driver"] = json!("pikpak_share");
            out["share_id"] = json!(share_id);
            out["share_pwd"] = json!(share_pwd);
            out["platform"] = json!(platform);
            out["device_id"] = json!(device_id);
            out["use_transcoding_address"] = json!(use_transcoding_address);
            out["root_folder_id"] = json!(root_folder_id);
        }
        Credential::OnedriveApp {
            region, client_id, client_secret, tenant_id, email, custom_host, root_path, is_sharepoint, site_id, chunk_size,
        } => {
            out["driver"] = json!("onedrive_app");
            out["region"] = json!(region);
            out["client_id"] = json!(client_id);
            out["client_secret"] = json!(client_secret);
            out["tenant_id"] = json!(tenant_id);
            out["email"] = json!(email);
            out["custom_host"] = json!(custom_host);
            out["root_path"] = json!(root_path);
            out["is_sharepoint"] = json!(is_sharepoint);
            out["site_id"] = json!(site_id);
            out["chunk_size"] = json!(chunk_size);
        }
        Credential::Openlist {
            url, meta_password, username, password, token,
            pass_ip_to_upstream, pass_ua_to_upstream, pass_refresh_flag_to_upstream, forward_archive_requests,
        } => {
            out["driver"] = json!("openlist");
            out["url"] = json!(url);
            out["meta_password"] = json!(meta_password);
            out["username"] = json!(username);
            out["password"] = json!(password);
            out["token"] = json!(token);
            out["pass_ip_to_upstream"] = json!(pass_ip_to_upstream);
            out["pass_ua_to_upstream"] = json!(pass_ua_to_upstream);
            out["pass_refresh_flag_to_upstream"] = json!(pass_refresh_flag_to_upstream);
            out["forward_archive_requests"] = json!(forward_archive_requests);
        }
        Credential::OpenlistShare { url, share_id, share_pwd } => {
            out["driver"] = json!("openlist_share");
            out["url"] = json!(url);
            out["share_id"] = json!(share_id);
            out["share_pwd"] = json!(share_pwd);
        }
        Credential::Virtual { num_file, num_folder, max_file_size, min_file_size } => {
            out["driver"] = json!("virtual");
            out["num_file"] = json!(num_file);
            out["num_folder"] = json!(num_folder);
            out["max_file_size"] = json!(max_file_size);
            out["min_file_size"] = json!(min_file_size);
        }
        Credential::Bunny { bucket, endpoint, region, access_key_id, secret_access_key, root_path } => {
            out["driver"] = json!("bunny");
            out["bucket"] = json!(bucket);
            out["endpoint"] = json!(endpoint);
            out["region"] = json!(region);
            out["access_key_id"] = json!(access_key_id);
            out["secret_access_key"] = json!(secret_access_key);
            out["root_path"] = json!(root_path);
        }
        Credential::YandexDisk { refresh_token, access_token, use_online_api, api_address, client_id, client_secret, root_path } => {
            out["driver"] = json!("yandex_disk");
            out["refresh_token"] = json!(refresh_token);
            out["access_token"] = json!(access_token);
            out["use_online_api"] = json!(use_online_api);
            out["api_address"] = json!(api_address);
            out["client_id"] = json!(client_id);
            out["client_secret"] = json!(client_secret);
            out["root_path"] = json!(root_path);
        }
        Credential::Seafile { address, username, password, token, repo_id, repo_pwd, root_path } => {
            out["driver"] = json!("seafile");
            out["address"] = json!(address);
            out["username"] = json!(username);
            out["password"] = json!(password);
            out["token"] = json!(token);
            out["repo_id"] = json!(repo_id);
            out["repo_pwd"] = json!(repo_pwd);
            out["root_path"] = json!(root_path);
        }
        Credential::Kodbox { address, username, password, root_path } => {
            out["driver"] = json!("kodbox");
            out["address"] = json!(address);
            out["username"] = json!(username);
            out["password"] = json!(password);
            out["root_path"] = json!(root_path);
        }
        Credential::CloudreveV4 { address, username, password, access_token, refresh_token, root_path } => {
            out["driver"] = json!("cloudreve_v4");
            out["address"] = json!(address);
            out["username"] = json!(username);
            out["password"] = json!(password);
            out["access_token"] = json!(access_token);
            out["refresh_token"] = json!(refresh_token);
            out["root_path"] = json!(root_path);
        }
        Credential::Terabox { cookie, download_api, root_path, order_by, order_direction } => {
            out["driver"] = json!("terabox");
            out["cookie"] = json!(cookie);
            out["download_api"] = json!(download_api);
            out["root_path"] = json!(root_path);
            out["order_by"] = json!(order_by);
            out["order_direction"] = json!(order_direction);
        }
        Credential::Ilanzou { site, username, password, root_folder_id, ip } => {
            out["driver"] = json!("ilanzou");
            out["site"] = json!(site);
            out["username"] = json!(username);
            out["password"] = json!(password);
            out["root_folder_id"] = json!(root_folder_id);
            out["ip"] = json!(ip);
        }
    }

    Ok(Json(out))
}

/// DELETE /api/accounts/{id}
pub(crate) async fn del_account(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, String)> {
    {
        let mut data = st.store.data.lock().unwrap();
        let before = data.accounts.len();
        data.accounts.retain(|a| a.id != id);
        if data.accounts.len() == before {
            return Err((StatusCode::NOT_FOUND, "账号不存在".into()));
        }
        st.store
            .save(&data)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("保存配置失败: {e}")))?;
    }
    st.drivers.lock().unwrap().remove(&id);
    // 账号已删除，清空其全部目录缓存
    st.list_cache.invalidate_account(&id);
    Ok(Json(json!({ "ok": true })))
}

// ---------- 文件浏览 / 下载 ----------

#[derive(Deserialize)]
pub(crate) struct FilesQuery {
    pub(crate) account: String,
    #[serde(default)]
    pub(crate) fid: Option<String>,
    /// refresh=true 时跳过缓存，直接请求网盘并用结果覆盖缓存
    #[serde(default)]
    pub(crate) refresh: Option<bool>,
}

/// GET /api/files?account=&fid=&refresh=
///
/// 缓存策略（参考 OpenList）：
/// - 默认先查内存缓存（TTL 10 分钟），命中直接返回，不请求网盘
/// - refresh=true 跳过缓存，强制请求网盘并覆盖缓存（前端刷新按钮）
/// - 空结果不缓存，避免刚上传的文件在缓存期内不可见
pub(crate) async fn list_files(
    State(st): State<AppState>,
    Query(q): Query<FilesQuery>,
) -> Result<Json<Value>, (StatusCode, String)> {
    // 禁用的账号不对外提供文件列表
    {
        let data = st.store.data.lock().unwrap();
        if let Some(acc) = data.accounts.iter().find(|a| a.id == q.account) {
            if !acc.enabled {
                return Err((StatusCode::FORBIDDEN, "该存储已禁用".into()));
            }
        }
    }
    let driver = st
        .get_driver(&q.account)
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let fid = q.fid.unwrap_or_else(|| "0".into());
    let refresh = q.refresh.unwrap_or(false);
    let cache_key = format!("{}:{}", q.account, fid);

    // 命中缓存直接返回（refresh 请求跳过）
    if !refresh {
        if let Some(cached) = st.list_cache.get(&cache_key) {
            let mut entries = cached;
            sort_entries(&mut entries);
            return Ok(Json(json!({ "entries": entries })));
        }
    }

    let mut entries = driver
        .list(&fid)
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    sort_entries(&mut entries);
    if !entries.is_empty() {
        st.list_cache.set(&cache_key, entries.clone());
    }
    Ok(Json(json!({ "entries": entries })))
}

pub(crate) fn sort_entries(entries: &mut [Entry]) {
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
}

#[derive(Deserialize)]
pub(crate) struct FileQuery {
    pub(crate) account: String,
    pub(crate) fid: String,
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(default)]
    pub(crate) size: Option<u64>,
    #[serde(default)]
    pub(crate) etag: Option<String>,
    #[serde(default)]
    pub(crate) s3key: Option<String>,
    #[serde(default)]
    pub(crate) ftype: Option<i64>,
    #[serde(default)]
    pub(crate) isdir: Option<bool>,
    /// 驱动私有扩展信息（115 pick_code、百度 fs_id 等），原样透传
    /// query string 中为 JSON 字符串，需自定义反序列化
    #[serde(default, deserialize_with = "deserialize_json_str")]
    pub(crate) extra: Option<serde_json::Value>,
    /// inline=在线播放（Content-Disposition: inline），默认附件下载
    #[serde(default)]
    pub(crate) disp: Option<String>,
}

impl FileQuery {
    fn to_entry(&self) -> Entry {
        Entry {
            fid: self.fid.clone(),
            name: self.name.clone().unwrap_or_default(),
            size: self.size.unwrap_or(0),
            is_dir: self.isdir.unwrap_or(false),
            updated_at: None,
            etag: self.etag.clone(),
            s3_key_flag: self.s3key.clone(),
            file_type: self.ftype,
            extra: self.extra.clone(),
        }
    }
}

/// GET /api/download —— 取直链（返回 url + 是否需代理）
///
/// 代理决策优先级：
/// 1. 账号开启了 server_proxy → 强制走本服务中转
/// 2. 驱动返回 proxy=true（如 115 网盘直链与 UA 绑定）→ 强制走本服务中转
/// 3. 其余情况 → 直链 302，客户端直接访问网盘服务器
pub(crate) async fn get_download(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<FileQuery>,
) -> Result<Json<Value>, (StatusCode, String)> {
    // 取账号的 server_proxy 开关
    let account_server_proxy = {
        let data = st.store.data.lock().unwrap();
        data.accounts
            .iter()
            .find(|a| a.id == q.account)
            .map(|a| a.server_proxy)
            .unwrap_or(false)
    };

    let driver = st
        .get_driver(&q.account)
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let info = driver
        .download(&q.to_entry())
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;

    // 需要代理的条件：账号开关 OR 驱动要求（如 115 UA 绑定直链）
    if account_server_proxy || info.proxy {
        // 将 url 重写为本服务的 /api/stream 端点，让客户端通过本服务中转
        let host = headers
            .get(header::HOST)
            .and_then(|h| h.to_str().ok())
            .unwrap_or("127.0.0.1");
        let proto = headers
            .get("x-forwarded-proto")
            .and_then(|h| h.to_str().ok())
            .unwrap_or("http");
        // 构造 /api/stream 查询参数，原样透传文件元信息（用 form_urlencoded 编码）
        let mut qs = url::form_urlencoded::Serializer::new(String::new());
        qs.append_pair("account", &q.account);
        qs.append_pair("fid", &q.fid);
        qs.append_pair("name", q.name.as_deref().unwrap_or(""));
        qs.append_pair("size", &q.size.unwrap_or(0).to_string());
        qs.append_pair("disp", "inline");
        if let Some(ref etag) = q.etag { qs.append_pair("etag", etag); }
        if let Some(ref s3k) = q.s3key { qs.append_pair("s3key", s3k); }
        if let Some(ft) = q.ftype { qs.append_pair("ftype", &ft.to_string()); }
        if let Some(ref extra) = q.extra {
            qs.append_pair("extra", &extra.to_string());
        }
        let stream_url = format!("{proto}://{host}/api/stream?{}", qs.finish());
        Ok(Json(json!({
            "url": stream_url,
            "proxy": true,
        })))
    } else {
        Ok(Json(json!({
            "url": info.url,
            "proxy": false,
        })))
    }
}

// ---------- 离线下载任务（网盘 → 本机存储） ----------

#[derive(Deserialize)]
pub(crate) struct TransferReq {
    #[serde(default)]
    src_dir: String,
    #[serde(default)]
    dst_dir: String,
    #[serde(default)]
    names: Vec<String>,
}

/// POST /api/transfer —— 提交离线下载任务（可多个文件）
pub(crate) async fn transfer_start(
    State(st): State<AppState>,
    Json(req): Json<TransferReq>,
) -> Result<Json<Value>, (StatusCode, String)> {
    if req.names.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "names 为空".into()));
    }
    let mut ids = Vec::new();
    for name in &req.names {
        match crate::transfer::start_transfer(
            st.clone(), req.src_dir.clone(), req.dst_dir.clone(), name.clone(),
        ).await {
            Ok(id) => ids.push(id),
            Err(e) => return Err((StatusCode::BAD_REQUEST, format!("{name}: {e}"))),
        }
    }
    Ok(Json(json!({ "ok": true, "ids": ids })))
}

/// GET /api/transfer —— 列出所有离线任务
pub(crate) async fn transfer_list(State(st): State<AppState>) -> Json<Value> {
    let tasks = crate::transfer::list_tasks(&st).await;
    Json(json!({ "ok": true, "tasks": tasks }))
}

/// POST /api/transfer/{id}/cancel —— 取消任务
pub(crate) async fn transfer_cancel(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, String)> {
    crate::transfer::cancel_task(&st, &id)
        .await
        .map_err(|e| (StatusCode::NOT_FOUND, e))?;
    Ok(Json(json!({ "ok": true })))
}

/// POST /api/transfer/{id}/pause —— 暂停/继续切换
pub(crate) async fn transfer_pause(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let status = crate::transfer::toggle_pause(&st, &id)
        .await
        .map_err(|e| (StatusCode::NOT_FOUND, e))?;
    Ok(Json(json!({ "ok": true, "status": status })))
}

/// DELETE /api/transfer/{id} —— 删除任务记录
pub(crate) async fn transfer_remove(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, String)> {
    crate::transfer::remove_task(&st, &id)
        .await
        .map_err(|e| (StatusCode::NOT_FOUND, e))?;
    Ok(Json(json!({ "ok": true })))
}

/// 从配置读取分段并发数（1-10，默认 4），供各 proxy_stream 调用点使用
pub(crate) fn stream_segments(st: &AppState) -> u8 {
    st.store
        .data
        .lock()
        .unwrap()
        .stream_segments
        .unwrap_or(DEFAULT_STREAM_SEGMENTS)
        .clamp(1, 10)
}

#[cfg(test)]
mod stream_segment_tests {
    use super::*;

    /// 测试用：把 Range 头解析成 mock 服务器实际返回的闭区间。
    fn mock_range(value: &str, len: u64) -> (usize, usize) {
        let last = len.saturating_sub(1);
        match parse_byte_range(value) {
            Some(ByteRange::Closed(s, e)) => (s as usize, e.min(last) as usize),
            Some(ByteRange::Open(s)) => (s.min(last) as usize, last as usize),
            Some(ByteRange::Suffix(n)) => (len.saturating_sub(n) as usize, last as usize),
            None => (0, last as usize),
        }
    }

    #[test]
    fn parse_byte_range_forms() {
        assert_eq!(
            parse_byte_range("bytes=0-999"),
            Some(ByteRange::Closed(0, 999))
        );
        assert_eq!(
            parse_byte_range("bytes=100-199"),
            Some(ByteRange::Closed(100, 199))
        );
        assert_eq!(parse_byte_range(" bytes=0-0 "), Some(ByteRange::Closed(0, 0)));
        assert_eq!(parse_byte_range("bytes=0-"), Some(ByteRange::Open(0)));
        assert_eq!(parse_byte_range("bytes=1024-"), Some(ByteRange::Open(1024)));
        assert_eq!(parse_byte_range("bytes=-65536"), Some(ByteRange::Suffix(65536)));
    }

    #[test]
    fn parse_byte_range_rejects_invalid() {
        assert_eq!(parse_byte_range("bytes=500-100"), None); // start>end
        assert_eq!(parse_byte_range("bytes=0-1,3-4"), None); // 多区间
        assert_eq!(parse_byte_range("bytes=-"), None);
        assert_eq!(parse_byte_range("bytes=-0"), None); // 后缀长度为 0
        assert_eq!(parse_byte_range("items=0-1"), None); // 非 bytes 单位
        assert_eq!(parse_byte_range("garbage"), None);
    }

    #[test]
    fn resolve_range_from_upstream() {
        // 开放区间只发 bytes=N-，结束位置必须从 206 的 Content-Range 推出来
        assert_eq!(
            resolve_range(
                Some(&ByteRange::Open(0)),
                StatusCode::PARTIAL_CONTENT,
                Some("bytes 0-4999/5000"),
                Some(5000),
            ),
            Some((0, 4999))
        );
        assert_eq!(
            resolve_range(
                Some(&ByteRange::Open(1024)),
                StatusCode::PARTIAL_CONTENT,
                Some("bytes 1024-4095/4096"),
                Some(3072),
            ),
            Some((1024, 4095))
        );
        assert_eq!(
            resolve_range(
                Some(&ByteRange::Open(10)),
                StatusCode::PARTIAL_CONTENT,
                Some("bytes 10-19/20"),
                Some(10),
            ),
            Some((10, 19))
        );
        // 服务端忽略 Range 返回 200：仅 bytes=0- 能按整文件处理
        assert_eq!(
            resolve_range(Some(&ByteRange::Open(0)), StatusCode::OK, None, Some(4096)),
            Some((0, 4095))
        );
        // 无 Range 的整文件 GET 也要能解析出完整区间（播放器顺序播放常用）
        assert_eq!(
            resolve_range(None, StatusCode::OK, None, Some(4096)),
            Some((0, 4095))
        );
        assert_eq!(
            resolve_range(Some(&ByteRange::Open(10)), StatusCode::OK, None, Some(4096)),
            None
        );
        assert_eq!(parse_content_range("bytes 5-9/10"), Some((5, 9)));
        assert_eq!(parse_content_range("bytes */10"), None);
    }

    #[test]
    fn segment_blocks_cover_range_exactly() {
        let (start, end) = (100u64, 5 * 1024 * 1024);
        let total = end - start + 1;
        for segments in [1u8, 2, 4, 10] {
            let block = segment_block_size(total, segments);
            assert!((SEGMENT_BLOCK_MIN..=SEGMENT_BLOCK_MAX).contains(&block));
            let count = total.div_ceil(block);
            let mut cur = start;
            let mut covered = 0u64;
            for idx in 0..count {
                let bs = start + idx * block;
                let be = (bs + block - 1).min(end);
                assert_eq!(bs, cur, "segments={segments} 块不连续");
                covered += be - bs + 1;
                cur = be + 1;
            }
            assert_eq!(covered, total, "segments={segments} 未完整覆盖");
            assert_eq!(cur, end + 1, "segments={segments} 结尾不对");
        }
    }

    #[test]
    fn segment_block_size_adapts() {
        assert_eq!(segment_block_size(512 * 1024, 4), 128 * 1024);
        assert_eq!(segment_block_size(2 * 1024 * 1024, 4), 512 * 1024);
        assert_eq!(segment_block_size(64 * 1024 * 1024, 4), SEGMENT_BLOCK_MAX);
        assert_eq!(segment_block_size(10 * 1024, 10), SEGMENT_BLOCK_MIN);
    }

    /// 端到端：起一个支持 Range 的 mock 服务器，验证分段并发拼接的字节
    /// 与单连接请求完全一致（不重、不漏、不乱序）。
    #[tokio::test]
    async fn parallel_segments_match_sequential_bytes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // 1KB 可识别数据：每个字节 = (index % 251) as u8
        const DATA_LEN: usize = 1024;
        let data: Vec<u8> = (0..DATA_LEN).map(|i| (i % 251) as u8).collect();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let data_srv = data.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let d = data_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    // 解析 Range: bytes=start-end
                    let (s, e) = req
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                        .and_then(|l| {
                            let after_colon = l.split_once(':').map(|(_, v)| v).unwrap_or("");
                            Some(mock_range(after_colon.trim(), d.len() as u64))
                        })
                        .unwrap_or((0, d.len() - 1));
                    let (s, e) = (s as usize, (e as usize).min(d.len() - 1));
                    let body = &d[s..=e];
                    let header = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nConnection: close\r\n\r\n",
                        body.len(), s, e, d.len()
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    let _ = sock.write_all(body).await;
                    let _ = sock.flush().await;
                });
            }
        });

        let client = reqwest::Client::new();
        let url = format!("http://{addr}/file");
        let headers: Vec<(String, String)> = vec![];
        let (start, end) = (100u64, 899u64); // 800 字节区间
        use futures_util::StreamExt;
        for segments in [1u8, 2, 3, 4, 7, 10] {
            let stream = fetch_range_stream(&client, &url, &headers, start, end, segments)
                .await
                .expect("分段拉取应成功");
            let chunks: Vec<Result<bytes::Bytes, std::io::Error>> = stream.collect().await;
            let got: Vec<u8> = chunks
                .into_iter()
                .flat_map(|c| c.expect("流不应出错").to_vec())
                .collect();
            let expected = &data[start as usize..=end as usize];
            assert_eq!(got.len(), expected.len(), "segments={segments} 长度不符");
            assert_eq!(got.as_slice(), expected, "segments={segments} 字节不符");
        }
    }

    /// 大 Range（跨多个 chunk）下的流式拼接正确性：
    /// 验证段内多 chunk 逐个发送时，按序重组依然不重不漏。
    #[tokio::test]
    async fn parallel_segments_multi_chunk_ordering() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // 64KB 数据（远大于单 chunk），每个字节可识别
        const DATA_LEN: usize = 65536;
        let data: Vec<u8> = (0..DATA_LEN).map(|i| (i % 251) as u8).collect();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let data_srv = data.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let d = data_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let (s, e) = req
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                        .and_then(|l| {
                            let after_colon = l.split_once(':').map(|(_, v)| v).unwrap_or("");
                            Some(mock_range(after_colon.trim(), d.len() as u64))
                        })
                        .unwrap_or((0, d.len() - 1));
                    let (s, e) = (s as usize, (e as usize).min(d.len() - 1));
                    let body = &d[s..=e];
                    let header = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nConnection: close\r\n\r\n",
                        body.len(), s, e, d.len()
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    // 分多次写，强制产生多个 chunk
                    for piece in body.chunks(1024) {
                        let _ = sock.write_all(piece).await;
                    }
                    let _ = sock.flush().await;
                });
            }
        });

        let client = reqwest::Client::new();
        let url = format!("http://{addr}/file");
        let headers: Vec<(String, String)> = vec![];
        let (start, end) = (0u64, DATA_LEN as u64 - 1); // 整个 64KB
        use futures_util::StreamExt;
        for segments in [2u8, 4, 8] {
            let stream = fetch_range_stream(&client, &url, &headers, start, end, segments)
                .await
                .expect("分段拉取应成功");
            let chunks: Vec<Result<bytes::Bytes, std::io::Error>> = stream.collect().await;
            assert!(!chunks.is_empty(), "segments={segments} 未产生任何数据");
            let got: Vec<u8> = chunks
                .into_iter()
                .flat_map(|c| c.expect("流不应出错").to_vec())
                .collect();
            assert_eq!(got.as_slice(), data.as_slice(), "segments={segments} 大数据拼接不符");
        }
    }

    /// 滚动窗口续块：数据量超过首窗（segments 个 1MB 块）时，
    /// 后续块必须继续拉取，不能只输出首窗就中断。
    #[tokio::test]
    async fn parallel_segments_rolling_window_refills() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        const DATA_LEN: usize = 5 * 1024 * 1024;
        let data: Vec<u8> = (0..DATA_LEN).map(|i| (i % 251) as u8).collect();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let data_srv = data.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let d = data_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let (s, e) = req
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                        .and_then(|l| {
                            let after_colon = l.split_once(':').map(|(_, v)| v).unwrap_or("");
                            Some(mock_range(after_colon.trim(), d.len() as u64))
                        })
                        .unwrap_or((0, d.len() - 1));
                    let body = &d[s..=e];
                    let header = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nConnection: close\r\n\r\n",
                        body.len(), s, e, d.len()
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    let _ = sock.write_all(body).await;
                    let _ = sock.flush().await;
                });
            }
        });

        let client = reqwest::Client::new();
        let url = format!("http://{addr}/file");
        let headers: Vec<(String, String)> = vec![];
        use futures_util::StreamExt;
        for segments in [2u8, 4] {
            let stream =
                fetch_range_stream(&client, &url, &headers, 0, DATA_LEN as u64 - 1, segments)
                    .await
                    .expect("分段拉取应成功");
            let got: Vec<u8> = stream
                .collect::<Vec<_>>()
                .await
                .into_iter()
                .flat_map(|c| c.expect("流不应出错").to_vec())
                .collect();
            assert_eq!(got.len(), DATA_LEN, "segments={segments} 未拉完滚动窗口");
            assert_eq!(got, data, "segments={segments} 字节不符");
        }
    }

    /// 基准：限速 mock 服务器（每连接 ~1MB/s），测不同段数的实际吞吐。
    /// 用于诊断"按序消费 + 小 channel 缓冲是否把并发卡成串行"。
    #[tokio::test]
    async fn bench_segmented_under_per_connection_throttle() {
        use futures_util::StreamExt;
        use std::time::Instant;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // 1MB 数据（足够跨多个 PIECE_SIZE），每连接限速：每 64KB sleep 500ms ≈ 128KB/s
        const DATA_LEN: usize = 1024 * 1024;
        let data: Vec<u8> = (0..DATA_LEN).map(|i| (i % 251) as u8).collect();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let data_srv = data.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let d = data_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let (s, e) = req
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                        .and_then(|l| {
                            let after_colon = l.split_once(':').map(|(_, v)| v).unwrap_or("");
                            Some(mock_range(after_colon.trim(), d.len() as u64))
                        })
                        .unwrap_or((0, d.len() - 1));
                    let (s, e) = (s as usize, (e as usize).min(d.len() - 1));
                    let body = &d[s..=e];
                    let header = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nConnection: close\r\n\r\n",
                        body.len(), s, e, d.len()
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    // 限速发送：每 64KB sleep 500ms ≈ 128KB/s
                    for piece in body.chunks(64 * 1024) {
                        let _ = sock.write_all(piece).await;
                        let _ = sock.flush().await;
                        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    }
                });
            }
        });

        let client = reqwest::Client::new();
        let url = format!("http://{addr}/file");
        let headers: Vec<(String, String)> = vec![];
        let (start, end) = (0u64, DATA_LEN as u64 - 1);

        for segments in [1u8, 2, 4, 8, 10] {
            let t0 = Instant::now();
            let stream = fetch_range_stream(&client, &url, &headers, start, end, segments)
                .await
                .expect("分段拉取应成功");
            let total: usize = stream
                .collect::<Vec<_>>()
                .await
                .into_iter()
                .map(|c| c.expect("流不应出错").len())
                .sum();
            let elapsed = t0.elapsed();
            let mbps = (total as f64 / (1024.0 * 1024.0)) / elapsed.as_secs_f64();
            println!(
                "[bench] segments={segments:2}  bytes={total}  time={:.3}s  speed={mbps:.2} MB/s",
                elapsed.as_secs_f64()
            );
            assert_eq!(total, DATA_LEN, "segments={segments} 字节数不符");
        }
    }

    /// 播放场景基准：模拟播放器连续发小块 Range（每块 BLOCK 字节），
    /// 对比不同段数的首块延迟（起播速度）与整体吞吐。
    /// 同时验证开放式 bytes=0- 的行为（当前 parse_byte_range 不支持 → 单连接）。
    #[tokio::test]
    async fn bench_playback_small_ranges() {
        use futures_util::StreamExt;
        use std::time::Instant;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        const DATA_LEN: usize = 4 * 1024 * 1024;
        const BLOCK: u64 = 512 * 1024; // 播放器典型请求块
        let data: Vec<u8> = (0..DATA_LEN).map(|i| (i % 251) as u8).collect();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let data_srv = data.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let d = data_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let (s, e) = req
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                        .and_then(|l| {
                            let after_colon = l.split_once(':').map(|(_, v)| v).unwrap_or("");
                            Some(mock_range(after_colon.trim(), d.len() as u64))
                        })
                        .unwrap_or((0, d.len() - 1));
                    let (s, e) = (s as usize, (e as usize).min(d.len() - 1));
                    let body = &d[s..=e];
                    let header = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nConnection: close\r\n\r\n",
                        body.len(), s, e, d.len()
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    for piece in body.chunks(64 * 1024) {
                        let _ = sock.write_all(piece).await;
                        let _ = sock.flush().await;
                        tokio::time::sleep(std::time::Duration::from_millis(60)).await; // ~1MB/s
                    }
                });
            }
        });

        let client = reqwest::Client::new();
        let url = format!("http://{addr}/file");
        let headers: Vec<(String, String)> = vec![];

        // 模拟播放器：连续请求 8 个 512KB 块
        for segments in [1u8, 4, 10] {
            let t_all = Instant::now();
            let mut first_block: Option<f64> = None;
            let mut total_bytes = 0usize;
            let mut block_no = 0;
            let mut pos = 0u64;
            while pos < DATA_LEN as u64 {
                let end = (pos + BLOCK - 1).min(DATA_LEN as u64 - 1);
                let t0 = Instant::now();
                let stream = fetch_range_stream(&client, &url, &headers, pos, end, segments)
                    .await
                    .expect("分段拉取应成功");
                let n: usize = stream
                    .collect::<Vec<_>>()
                    .await
                    .into_iter()
                    .map(|c| c.expect("流不应出错").len())
                    .sum();
                if block_no == 0 {
                    first_block = Some(t0.elapsed().as_secs_f64());
                }
                total_bytes += n;
                block_no += 1;
                pos = end + 1;
            }
            let all = t_all.elapsed().as_secs_f64();
            println!(
                "[playback] segments={segments:2}  first_block={:.3}s  total={:.3}s  speed={:.2} MB/s",
                first_block.unwrap(), all, (total_bytes as f64 / (1024.0 * 1024.0)) / all
            );
            assert_eq!(total_bytes, DATA_LEN, "segments={segments} 字节数不符");
        }

        // 播放器起播用的开放区间现在可分段
        assert_eq!(parse_byte_range("bytes=0-"), Some(ByteRange::Open(0)));
    }
}

/// GET /api/stream/settings —— 读取流式代理分段并发数（1-10，默认 4）
pub(crate) async fn get_stream_settings(State(st): State<AppState>) -> Json<Value> {
    Json(json!({ "segments": stream_segments(&st) }))
}

/// POST /api/stream/settings —— 设置流式代理分段并发数（1-10）
pub(crate) async fn update_stream_settings(
    State(st): State<AppState>,
    Json(req): Json<StreamSettingsReq>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let value = req.segments.clamp(1, 10);
    st.store
        .update_stream_segments(value)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("保存失败: {e}")))?;
    Ok(Json(json!({ "ok": true, "segments": value })))
}

#[derive(Deserialize)]
pub(crate) struct StreamSettingsReq {
    segments: u8,
}

/// 单一 Range 的三种形式。播放器起播常用开放区间 `bytes=0-`，
/// 读取 MKV 尾部索引常用后缀区间 `bytes=-65536`，两者都必须支持并发。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ByteRange {
    Closed(u64, u64),
    Open(u64),
    Suffix(u64),
}

/// 解析 `Range: bytes=...`。仅支持单一区间，多区间返回 None 走单连接。
fn parse_byte_range(range: &str) -> Option<ByteRange> {
    let spec = range.trim().strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (s, e) = spec.split_once('-')?;
    let (s, e) = (s.trim(), e.trim());
    if s.is_empty() {
        let n = e.parse::<u64>().ok()?;
        return (n > 0).then_some(ByteRange::Suffix(n));
    }
    let start = s.parse::<u64>().ok()?;
    if e.is_empty() {
        return Some(ByteRange::Open(start));
    }
    let end = e.parse::<u64>().ok()?;
    (start <= end).then_some(ByteRange::Closed(start, end))
}

/// 解析 206 响应的 `Content-Range: bytes start-end/total` 中的实际闭区间。
fn parse_content_range(value: &str) -> Option<(u64, u64)> {
    let rest = value.trim().strip_prefix("bytes ")?;
    let (span, _total) = rest.split_once('/')?;
    let (s, e) = span.split_once('-')?;
    let start = s.parse::<u64>().ok()?;
    let end = e.parse::<u64>().ok()?;
    (start <= end).then_some((start, end))
}

/// 把请求的 Range 结合上游响应解析成实际可拉取的闭区间。
/// `bytes=N-` 的结束位置只能从上游 `Content-Range`（或 200 的 Content-Length）得出。
fn resolve_range(
    requested: Option<&ByteRange>,
    status: StatusCode,
    content_range: Option<&str>,
    content_length: Option<u64>,
) -> Option<(u64, u64)> {
    if status == StatusCode::PARTIAL_CONTENT {
        return content_range.and_then(parse_content_range);
    }
    if status == StatusCode::OK {
        let len = content_length?;
        if len == 0 {
            return None;
        }
        return match requested {
            None | Some(ByteRange::Open(0)) => Some((0, len - 1)),
            _ => None,
        };
    }
    None
}

/// 段内发送的固定小块大小。reqwest 的 chunk() 实测可达 ~500KB（TCP buffer 指数增长），
/// 直接按 chunk 个数做 channel 容量会导致实际内存不可控。统一切成小块后，
/// 每段 channel 内存有硬上限 = CHUNK_BUF × PIECE_SIZE = 8 × 64KB = 512KB。
const PIECE_SIZE: usize = 64 * 1024;
/// 每段 channel 缓冲的小块数量（8 × 64KB = 512KB/段）。
/// 10 段峰值 ~5MB，OpenWrt 158MB 可用内存下安全。
const CHUNK_BUF: usize = 8;

/// 单个块请求的目标字节数。小 Range 按段数切小以降低起播延迟，
/// 大 Range 用 1MB 块减少请求数；最小 128KB，避免无意义的碎片请求。
const SEGMENT_BLOCK_MIN: u64 = 128 * 1024;
const SEGMENT_BLOCK_MAX: u64 = 1024 * 1024;

fn segment_block_size(total: u64, segments: u8) -> u64 {
    let n = u64::from(segments.max(1));
    total.div_ceil(n).clamp(SEGMENT_BLOCK_MIN, SEGMENT_BLOCK_MAX)
}

type RangeChunk = Result<bytes::Bytes, std::io::Error>;

/// 启动一个块请求：请求阶段结果通过 oneshot 上报，数据通过有界 channel 边读边发。
fn spawn_range_task(
    client: reqwest::Client,
    url: String,
    headers: Vec<(String, String)>,
    seg_start: u64,
    seg_end: u64,
) -> (
    tokio::sync::mpsc::Receiver<RangeChunk>,
    tokio::sync::oneshot::Receiver<Result<(), String>>,
) {
    let (tx, rx) = tokio::sync::mpsc::channel(CHUNK_BUF);
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let expected = seg_end - seg_start + 1;
        let resp: Result<reqwest::Response, String> = async {
            let mut req = client
                .get(&url)
                .header(header::ACCEPT_ENCODING, "identity");
            for (k, v) in &headers {
                req = req.header(k.as_str(), v.as_str());
            }
            let resp = req
                .header(header::RANGE, format!("bytes={seg_start}-{seg_end}"))
                .send()
                .await
                .map_err(|e| format!("分段 {seg_start}-{seg_end} 请求失败: {e}"))?;
            if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
                return Err(format!(
                    "分段 {seg_start}-{seg_end} 返回 HTTP {}",
                    resp.status().as_u16()
                ));
            }
            if let Some(v) = resp.headers().get(header::CONTENT_RANGE) {
                let v = v.to_str().unwrap_or("");
                if parse_content_range(v) != Some((seg_start, seg_end)) {
                    return Err(format!(
                        "分段 {seg_start}-{seg_end} Content-Range 不符: {v}"
                    ));
                }
            }
            Ok(resp)
        }
        .await;

        let mut resp = match resp {
            Ok(resp) => {
                // 首窗会 await ready；后续块的 ready 接收端已丢弃，发送失败不能中止数据
                let _ = ready_tx.send(Ok(()));
                resp
            }
            Err(e) => {
                let _ = ready_tx.send(Err(e.clone()));
                // 后续窗口中的块没有等待 oneshot，错误必须同时送到数据流
                let _ = tx.send(Err(std::io::Error::other(e))).await;
                return;
            }
        };

        let mut sent = 0u64;
        loop {
            match resp.chunk().await {
                Ok(Some(chunk)) => {
                    sent += chunk.len() as u64;
                    if sent > expected {
                        let _ = tx
                            .send(Err(std::io::Error::other(format!(
                                "分段 {seg_start}-{seg_end} 超长"
                            ))))
                            .await;
                        return;
                    }
                    let mut off = 0;
                    while off < chunk.len() {
                        let end = (off + PIECE_SIZE).min(chunk.len());
                        if tx.send(Ok(chunk.slice(off..end))).await.is_err() {
                            return; // 客户端断开
                        }
                        off = end;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    let _ = tx
                        .send(Err(std::io::Error::other(format!(
                            "分段 {seg_start}-{seg_end} 读取失败: {e}"
                        ))))
                        .await;
                    return;
                }
            }
        }
        if sent != expected {
            let _ = tx
                .send(Err(std::io::Error::other(format!(
                    "分段 {seg_start}-{seg_end} 长度不符: 期望 {expected} 实际 {sent}"
                ))))
                .await;
        }
    });
    (rx, ready_rx)
}

/// 分段并发拉取一个 Range：滚动窗口内最多 `segments` 个块同时下载，按序输出。
///
/// 块大小自适应：`总长/段数` 限制在 128KB~1MB。这样播放器发来的
/// `bytes=0-` 或 512KB 小块也能被拆成多连接并发，而不是退化成单连接。
///
/// 错误处理：
/// 1. 初始窗口握手失败 → 返回 Err，调用方降级单连接；
/// 2. 后续块失败/长度不符 → 流输出 io::Error（响应已开始，播放器会重发 Range）。
async fn fetch_range_stream(
    client: &reqwest::Client,
    url: &str,
    headers: &[(String, String)],
    start: u64,
    end: u64,
    segments: u8,
) -> Result<impl futures_util::Stream<Item = RangeChunk>, (StatusCode, String)> {
    let total = end - start + 1;
    let block = segment_block_size(total, segments);
    let block_count = total.div_ceil(block);
    let window = u64::from(segments.max(1)).min(block_count) as usize;

    let mut queue: VecDeque<tokio::sync::mpsc::Receiver<RangeChunk>> =
        VecDeque::with_capacity(window);
    let mut ready_rxs = Vec::with_capacity(window);
    for block_idx in 0..window as u64 {
        let seg_start = start + block_idx * block;
        let seg_end = (seg_start + block - 1).min(end);
        let (rx, ready_rx) = spawn_range_task(
            client.clone(),
            url.to_string(),
            headers.to_vec(),
            seg_start,
            seg_end,
        );
        queue.push_back(rx);
        ready_rxs.push(ready_rx);
    }

    // 首窗握手：任一请求失败立即返回 Err，让 proxy_stream 降级单连接。
    for (idx, ready_rx) in ready_rxs.into_iter().enumerate() {
        match ready_rx.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err((StatusCode::BAD_GATEWAY, e)),
            Err(_) => {
                return Err((StatusCode::BAD_GATEWAY, format!("分段 {idx} 任务已取消")));
            }
        }
    }

    struct Window {
        client: reqwest::Client,
        url: String,
        headers: Vec<(String, String)>,
        start: u64,
        end: u64,
        block: u64,
        block_count: u64,
        next: u64,
        queue: VecDeque<tokio::sync::mpsc::Receiver<RangeChunk>>,
    }

    let state = Window {
        client: client.clone(),
        url: url.to_string(),
        headers: headers.to_vec(),
        start,
        end,
        block,
        block_count,
        next: window as u64,
        queue,
    };

    Ok(futures_util::stream::unfold(state, |mut st| async move {
        loop {
            let item = match st.queue.front_mut() {
                Some(rx) => rx.recv().await,
                None => return None,
            };
            match item {
                Some(Ok(bytes)) => return Some((Ok(bytes), st)),
                Some(Err(e)) => {
                    st.queue.clear();
                    st.next = st.block_count;
                    return Some((Err(e), st));
                }
                None => {
                    st.queue.pop_front();
                    if st.next < st.block_count {
                        let seg_start = st.start + st.next * st.block;
                        let seg_end = (seg_start + st.block - 1).min(st.end);
                        let (rx, _ready) = spawn_range_task(
                            st.client.clone(),
                            st.url.clone(),
                            st.headers.clone(),
                            seg_start,
                            seg_end,
                        );
                        st.queue.push_back(rx);
                        st.next += 1;
                    }
                }
            }
        }
    }))
}

/// fetch_range_stream 的 Body 包装。
async fn fetch_range_segments(
    client: &reqwest::Client,
    url: &str,
    headers: &[(String, String)],
    start: u64,
    end: u64,
    segments: u8,
) -> Result<Body, (StatusCode, String)> {
    let stream = fetch_range_stream(client, url, headers, start, end, segments).await?;
    Ok(Body::from_stream(stream))
}

/// 手动跟随重定向的共享 Client：复用连接池，分段请求不必反复 TCP/TLS 握手。
fn proxy_http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

/// 共享的流式代理：拉直链 -> 转发 Range -> 回写头 + Content-Disposition
/// 本机存储例外：local_path 非空时直接从磁盘流式读取，不走 reqwest
pub(crate) async fn proxy_stream(
    driver: &Arc<Driver>,
    e: &Entry,
    headers: &HeaderMap,
    disp: &str,
    segments: u8,
) -> Result<Response, (StatusCode, String)> {
    let (ua, ip) = crate::compat::client_ua_ip(headers);
    let info = driver
        .download_with_client(e, ua, ip)
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, format!("获取直链失败: {e}")))?;

    if let Some(path) = &info.local_path {
        return serve_local_file(path, e, headers, disp).await;
    }

    // FTP / SFTP（第 2 步）：驱动直接给出远端读取流（open_reader 支持起始偏移），不落临时文件。
    // 大小未知（e.size == 0）时仍走下方 open_stream 落盘分支兜底；SMB 不变。
    {
        use crate::drivers::Driver as D;
        if matches!(driver.as_ref(), D::Ftp(_) | D::Sftp(_)) && e.size > 0 {
            use tokio::io::AsyncReadExt;
            let total = e.size;
            let raw_range = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
            // bytes=-N（最后 N 字节）：parse_range 对后缀形式只返回占位值，这里单独换算
            let suffix = raw_range
                .and_then(|r| r.strip_prefix("bytes="))
                .map(|r| r.split(',').next().unwrap_or("").trim())
                .and_then(|r| r.strip_prefix('-'))
                .and_then(|n| n.trim().parse::<u64>().ok())
                .filter(|n| *n > 0);
            let range = match suffix {
                Some(n) => Some((total.saturating_sub(n), total - 1)),
                None => raw_range
                    .and_then(parse_range)
                    .map(|(s, en)| (s.min(total.saturating_sub(1)), en.min(total.saturating_sub(1)))),
            }
            .filter(|(s, en)| s <= en && *s < total);
            let (status, start, end, content_length) = match range {
                Some((s, en)) => (StatusCode::PARTIAL_CONTENT, s, en, en - s + 1),
                None => (StatusCode::OK, 0u64, total.saturating_sub(1), total),
            };
            let opened = match driver.as_ref() {
                D::Ftp(d) => d.open_reader(e, start).await,
                D::Sftp(d) => d.open_reader(e, start).await,
                _ => Err("不支持的驱动".to_string()),
            };
            let (reader, _remain) = opened.map_err(|err| (StatusCode::BAD_GATEWAY, err))?;
            let stream =
                tokio_util::io::ReaderStream::with_capacity(reader.take(content_length), 256 * 1024);
            let mut resp = Response::builder().status(status);
            if status == StatusCode::PARTIAL_CONTENT {
                resp = resp.header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{total}"));
            }
            resp = resp
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::CONTENT_LENGTH, content_length)
                .header(header::CONTENT_TYPE, content_type_by_ext(&e.name));
            let fname = if e.name.is_empty() { "download" } else { &e.name };
            let encoded: String = fname
                .bytes()
                .map(|b| {
                    if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                        (b as char).to_string()
                    } else {
                        format!("%{b:02X}")
                    }
                })
                .collect();
            resp = resp.header(
                header::CONTENT_DISPOSITION,
                format!("{disp}; filename*=UTF-8''{encoded}"),
            );
            return resp
                .body(Body::from_stream(stream))
                .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, format!("构建响应失败: {err}")));
        }
    }

    // FTP / SFTP / SMB：无 HTTP 直链，走协议 open_stream → 临时文件 → Range 响应
    {
        use crate::drivers::Driver as D;
        let proto_tmp = match driver.as_ref() {
            D::Ftp(d) => Some(d.open_stream(e).await),
            D::Sftp(d) => Some(d.open_stream(e).await),
            D::Smb(d) => Some(d.open_stream(e).await),
            _ => None,
        };
        if let Some(res) = proto_tmp {
            let (path, _len) = res.map_err(|e| (StatusCode::BAD_GATEWAY, e))?;
            let resp = serve_local_file(&path.to_string_lossy(), e, headers, disp).await;
            let _ = tokio::fs::remove_file(&path).await;
            return resp;
        }
    }

    // 115 等网盘的直链需要携带特定 User-Agent，且可能经过 HTTP 重定向。
    // reqwest 默认重定向时会剥离非标准 header（包括自定义 User-Agent），
    // 导致 115 服务器在跳转后返回 403 / 无效响应。
    // 解决方案：禁用自动重定向，手动跟随，每一跳都附带完整自定义头。
    let client = proxy_http_client();

    // 手动跟随重定向（最多 10 跳），每跳都带上 info.headers
    let range_val = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let range_spec = range_val.as_deref().and_then(parse_byte_range);
    let mut current_url = info.url.clone();
    let mut redirect_count = 0usize;
    let upstream = loop {
        if redirect_count > 10 {
            return Err((StatusCode::BAD_GATEWAY, "重定向次数超限".into()));
        }
        let mut req = client
            .get(&current_url)
            .header(header::ACCEPT_ENCODING, "identity");
        for (k, v) in &info.headers {
            req = req.header(k.as_str(), v.as_str());
        }
        if let Some(ref range) = range_val {
            req = req.header(header::RANGE, range.as_str());
        }
        let resp = req
            .send()
            .await
            .map_err(|e| (StatusCode::BAD_GATEWAY, format!("拉取直链失败: {e}")))?;
        let status = resp.status().as_u16();
        if status == 301 || status == 302 || status == 307 || status == 308 {
            let location = resp
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string())
                .ok_or_else(|| (StatusCode::BAD_GATEWAY, "重定向缺少 Location".to_string()))?;
            current_url = location;
            redirect_count += 1;
            continue;
        }
        break resp;
    };
    let status = upstream.status();
    let mut resp_builder = Response::builder()
        .status(StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::OK));
    for h in [
        header::CONTENT_LENGTH,
        header::CONTENT_RANGE,
        header::CONTENT_TYPE,
        header::ACCEPT_RANGES,
        header::ETAG,
        header::LAST_MODIFIED,
    ] {
        if let Some(v) = upstream.headers().get(&h) {
            resp_builder = resp_builder.header(&h, v);
        }
    }
    // Content-Disposition：inline 在线播放 / attachment 附件下载
    let fname = if e.name.is_empty() { "download" } else { &e.name };
    let encoded: String = fname
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    resp_builder = resp_builder.header(
        header::CONTENT_DISPOSITION,
        format!("{disp}; filename*=UTF-8''{encoded}"),
    );

    // 播放器起播常发开放区间 `bytes=0-`，其结束位置要从上游 Content-Range 解析。
    let actual_range = resolve_range(
        range_spec.as_ref(),
        status,
        upstream
            .headers()
            .get(header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok()),
        upstream
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok()),
    );

    // 分段并发：segments>1 且区间足够大时，滚动窗口多连接拉取再按序拼接。
    // 无 Range 的整文件 GET 也分段：mpv 等播放器起播时就是顺序 GET，不分段仍是单连接。
    let body = match actual_range {
        Some((rs, re)) if segments > 1 && re - rs + 1 > SEGMENT_BLOCK_MIN => {
            match fetch_range_segments(client, &current_url, &info.headers, rs, re, segments).await
            {
                Ok(b) => {
                    // 分段已接手，丢掉未消费的原始响应，避免它继续占连接/带宽
                    drop(upstream);
                    b
                }
                Err(e) => {
                    eprintln!("[stream] 分段并发失败，降级单连接: {:?}", e);
                    Body::from_stream(upstream.bytes_stream())
                }
            }
        }
        _ => Body::from_stream(upstream.bytes_stream()),
    };
    resp_builder
        .body(body)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("构建响应失败: {e}")))
}

/// 本机存储流式读取：支持 Range 断点/拖动播放（对齐 proxy_stream 的响应头行为）
async fn serve_local_file(
    path: &str,
    e: &Entry,
    headers: &HeaderMap,
    disp: &str,
) -> Result<Response, (StatusCode, String)> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};

    let file = tokio::fs::File::open(path).await.map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            (StatusCode::NOT_FOUND, "文件不存在".into())
        } else {
            (StatusCode::INTERNAL_SERVER_ERROR, format!("打开文件失败: {err}"))
        }
    })?;
    let total = file
        .metadata()
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("读取文件信息失败: {e}")))?
        .len();

    // 解析 Range: bytes=start-end / bytes=start- / bytes=-suffix
    let range = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_range)
        .map(|(start, end)| (start.min(total.saturating_sub(1)), end.min(total.saturating_sub(1))))
        .filter(|(start, end)| start <= end && *start < total);

    let (status, start, end, content_length) = match range {
        Some((start, end)) => (StatusCode::PARTIAL_CONTENT, start, end, end - start + 1),
        None => (StatusCode::OK, 0u64, total.saturating_sub(1), total),
    };

    let mut file = file;
    file.seek(std::io::SeekFrom::Start(start))
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("定位文件失败: {e}")))?;
    let stream = tokio_util::io::ReaderStream::with_capacity(
        file.take(content_length),
        64 * 1024,
    );

    let mut resp = Response::builder().status(status);
    if status == StatusCode::PARTIAL_CONTENT {
        resp = resp.header(
            header::CONTENT_RANGE,
            format!("bytes {start}-{end}/{total}"),
        );
    }
    resp = resp
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, content_length)
        .header(header::CONTENT_TYPE, content_type_by_ext(&e.name));

    // Content-Disposition：inline 在线播放 / attachment 附件下载
    let fname = if e.name.is_empty() { "download" } else { &e.name };
    let encoded: String = fname
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    resp = resp.header(
        header::CONTENT_DISPOSITION,
        format!("{disp}; filename*=UTF-8''{encoded}"),
    );

    resp.body(Body::from_stream(stream))
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("构建响应失败: {e}")))
}

/// 解析 "bytes=start-end" 形式的 Range 头（不含多区间）
fn parse_range(s: &str) -> Option<(u64, u64)> {
    let rest = s.strip_prefix("bytes=")?;
    // 仅取第一个区间
    let first = rest.split(',').next()?.trim();
    let (start_s, end_s) = first.split_once('-')?;
    let total_max = u64::MAX;
    match (start_s.trim().parse::<u64>(), end_s.trim().parse::<u64>()) {
        (Ok(start), Ok(end)) if start <= end => Some((start, end)),
        (Ok(start), Err(_)) => Some((start, total_max)),
        // bytes=-suffix：最后 suffix 字节，start 待调用方结合 total 修正（这里先返回 0 占位）
        (Err(_), Ok(suffix)) if suffix > 0 => Some((total_max.saturating_sub(suffix), total_max)),
        _ => None,
    }
}

/// 按扩展名粗略推断 Content-Type（在线播放场景）
fn content_type_by_ext(name: &str) -> &'static str {
    let ext = name.rsplit('.').next().unwrap_or("").to_lowercase();
    match ext.as_str() {
        "mp4" | "m4v" => "video/mp4",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "avi" => "video/x-msvideo",
        "mov" => "video/quicktime",
        "flv" => "video/x-flv",
        "ts" => "video/mp2t",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "ogg" | "opus" => "audio/ogg",
        "m4a" => "audio/mp4",
        "wav" => "audio/wav",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "txt" | "md" | "log" | "srt" | "ass" | "vtt" => "text/plain; charset=utf-8",
        "html" | "htm" => "text/html; charset=utf-8",
        "json" => "application/json",
        _ => "application/octet-stream",
    }
}

/// GET /api/stream —— 面板用流式下载/播放
pub(crate) async fn stream_file(
    State(st): State<AppState>,
    Query(q): Query<FileQuery>,
    headers: HeaderMap,
) -> Result<Response, (StatusCode, String)> {
    let driver = st
        .get_driver(&q.account)
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let disp = if q.disp.as_deref() == Some("inline") {
        "inline"
    } else {
        "attachment"
    };
    proxy_stream(&driver, &q.to_entry(), &headers, disp, stream_segments(&st)).await
}

/// PUT /api/accounts/{id} —— 编辑已有账号（替换凭据 + 名称 + server_proxy）
///
/// 流程：先删旧驱动缓存，用新凭据重新验证，验证成功后原地替换配置，保持 id 不变。
pub(crate) async fn edit_account(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<AddAccountReq>,
) -> Result<Json<Value>, (StatusCode, String)> {
    // 确认账号存在
    {
        let data = st.store.data.lock().unwrap();
        if !data.accounts.iter().any(|a| a.id == id) {
            return Err((StatusCode::NOT_FOUND, "账号不存在".into()));
        }
    }

    let cookie = req
        .cookie
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let userpass = match (req.username.as_deref().map(str::trim), req.password.as_deref().map(str::trim)) {
        (Some(u), Some(p)) if !u.is_empty() && !p.is_empty() => Some((u.to_string(), p.to_string())),
        _ => None,
    };
    let refresh = req
        .refresh_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());

    let kind = req
        .driver
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .ok_or((StatusCode::BAD_REQUEST, "缺少网盘类型".to_string()))?;

    let (driver_kind, cred) = match kind.as_str() {
        "quark" => (
            "quark",
            Credential::Quark {
                cookie: cookie.ok_or((StatusCode::BAD_REQUEST, "夸克需要 cookie".to_string()))?,
                order_by: req.order_by.clone().unwrap_or_else(|| "none".into()),
                order_direction: req.order_direction.clone().unwrap_or_else(|| "asc".into()),
                use_transcoding_address: req.use_transcoding_address.unwrap_or(false),
                only_list_video_file: req.only_list_video_file.unwrap_or(false),
            },
        ),
        "quark_uc" | "uc" => (
            "quark_uc",
            Credential::QuarkUC {
                cookie: cookie.ok_or((StatusCode::BAD_REQUEST, "UC 网盘需要 cookie".to_string()))?,
                order_by: req.order_by.clone().unwrap_or_else(|| "none".into()),
                order_direction: req.order_direction.clone().unwrap_or_else(|| "asc".into()),
                use_transcoding_address: req.use_transcoding_address.unwrap_or(false),
                only_list_video_file: req.only_list_video_file.unwrap_or(false),
            },
        ),
        "123pan" => {
            let (u, p) = userpass
                .ok_or((StatusCode::BAD_REQUEST, "123 网盘需要账号密码".to_string()))?;
            (
                "123pan",
                Credential::Pan123 {
                    username: u,
                    password: p,
                    access_token: String::new(),
                    platform: "web".into(),
                },
            )
        }
        // 旧版 "aliyundrive" 走下方独立分支；开放平台仅匹配 open / aliyun 别名
        "aliyundrive_open" | "aliyun" => (
            "aliyundrive_open",
            Credential::AliyundriveOpen {
                refresh_token: refresh.ok_or((
                    StatusCode::BAD_REQUEST,
                    "阿里云盘需要 refresh_token".to_string(),
                ))?,
                access_token: String::new(),
                alipan_type: if req.alipan_type.as_deref() == Some("alipanTV") {
                    "alipanTV".into()
                } else {
                    "default".into()
                },
                drive_type: req.drive_type.clone().unwrap_or_default(),
                root_folder_id: req.root_folder_id.clone().unwrap_or_default(),
                order_by: req.order_by.clone().unwrap_or_default(),
                order_direction: req.order_direction.clone().unwrap_or_default(),
                use_online_api: req.use_online_api.unwrap_or(true),
                api_url_address: req
                    .api_url_address
                    .clone()
                    .unwrap_or_else(|| "https://api.oplist.org/alicloud/renewapi".into()),
                client_id: req.client_id.clone().unwrap_or_default(),
                client_secret: req.client_secret.clone().unwrap_or_default(),
                remove_way: req.remove_way.clone().unwrap_or_else(|| "trash".into()),
                rapid_upload: req.rapid_upload.unwrap_or(false),
                internal_upload: req.internal_upload.unwrap_or(false),
                livp_download_format: req
                    .livp_download_format
                    .clone()
                    .unwrap_or_else(|| "jpeg".into()),
                callback_concurrency: req.callback_concurrency.unwrap_or(1),
            },
        ),
        "baidu_netdisk" | "baidu" => (
            "baidu_netdisk",
            Credential::BaiduNetdisk {
                refresh_token: refresh.ok_or((
                    StatusCode::BAD_REQUEST,
                    "百度网盘需要 refresh_token".to_string(),
                ))?,
                access_token: String::new(),
                order_by: req.order_by.clone().unwrap_or_else(|| "name".into()),
                order_direction: req.order_direction.clone().unwrap_or_else(|| "asc".into()),
                download_api: req.download_api.clone().unwrap_or_else(|| "official".into()),
                // 必须默认 true（与 config.rs 一致）
                use_online_api: req.use_online_api.unwrap_or(true),
                api_address: req
                    .api_address
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "https://api.oplist.org/baiduyun/renewapi".into()),
                client_id: req.client_id.clone().unwrap_or_default(),
                client_secret: req.client_secret.clone().unwrap_or_default(),
                custom_crack_ua: req.custom_crack_ua.clone().unwrap_or_else(|| "netdisk".into()),
                upload_thread: req.upload_thread.unwrap_or(3),
                upload_slice_timeout: req.upload_slice_timeout.unwrap_or(60),
                upload_api: req.upload_api.clone().unwrap_or_else(|| "https://d.pcs.baidu.com".into()),
                use_dynamic_upload_api: req.use_dynamic_upload_api.unwrap_or(true),
                custom_upload_part_size: req.custom_upload_part_size.unwrap_or(0),
                low_bandwith_upload_mode: req.low_bandwith_upload_mode.unwrap_or(false),
                only_list_video_file: req.only_list_video_file.unwrap_or(false),
            },
        ),
        "pan115" | "115" => (
            "pan115",
            Credential::Pan115 {
                cookie: cookie.ok_or((
                    StatusCode::BAD_REQUEST,
                    "115 网盘需要 cookie（含 UID/CID/SEID）".to_string(),
                ))?,
                page_size: req.page_size.unwrap_or(1000),
                limit_rate: req.limit_rate.unwrap_or(2.0),
                user_agent: req.user_agent.clone().unwrap_or_default(),
            },
        ),
        "thunder" | "xunlei" => {
            let (u, p) = userpass
                .ok_or((StatusCode::BAD_REQUEST, "迅雷网盘需要账号密码".to_string()))?;
            (
                "thunder",
                Credential::Thunder {
                    username: u,
                    password: p,
                    refresh_token: String::new(),
                    captcha_token: String::new(),
                    device_id: String::new(),
                },
            )
        }
        "lanzou" | "lanzouyun" => {
            let account = req.username.clone().unwrap_or_default().trim().to_string();
            let password = req.password.clone().unwrap_or_default();
            let cookie = req.cookie.clone().unwrap_or_default().trim().to_string();
            if account.is_empty() && cookie.is_empty() {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "蓝奏云需要账号密码或 cookie".to_string(),
                ));
            }
            ("lanzou", Credential::Lanzou { cookie, account, password })
        }
        "pan139" | "139yun" | "mobile" => {
            let auth = req
                .authorization
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "移动云盘需要 139 Authorization".to_string()))?;
            ("pan139", Credential::Yun139 {
                authorization: auth.to_string(),
                drive_type: "personal_new".into(),
            })
        }
        "cloud189" | "189" | "tianyi" => {
            let access = req.access_token.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("");
            let refresh = req.refresh_token.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("");
            // 兼容旧配置：qr_redirect_url 一次性已失效，但保留字段避免旧账号崩溃
            let qr_redirect = req.qr_redirect_url.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("");
            let (u, p) = if access.is_empty() && qr_redirect.is_empty() {
                userpass
                    .ok_or((StatusCode::BAD_REQUEST, "天翼云盘需要账号密码（或扫码登录）".to_string()))?
            } else {
                // 扫码登录：账号密码可留空，用 token 换取会话
                (
                    req.username.clone().unwrap_or_default(),
                    req.password.clone().unwrap_or_default(),
                )
            };
            ("cloud189", Credential::Cloud189 {
                username: u,
                password: p,
                access_token: access.to_string(),
                refresh_token: refresh.to_string(),
                qr_redirect_url: qr_redirect.to_string(),
                cookie: cookie.clone().unwrap_or_default(),
            })
        }
        "local" => {
            let root_path = req
                .root_path
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "本机存储需要挂载目录路径".to_string()))?;
            ("local", Credential::Local {
                root_path: root_path.to_string(),
                recycle_bin_path: req.recycle_bin_path.clone().unwrap_or_default(),
                show_hidden: req.show_hidden.unwrap_or(true),
                mkdir_perm: req.mkdir_perm.clone().unwrap_or_default(),
            })
        }
        "webdav" => {
            let url = req
                .url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "WebDAV 需要服务器地址".to_string()))?;
            ("webdav", Credential::Webdav {
                url: url.to_string(),
                username: req.username.clone().unwrap_or_default(),
                password: req.password.clone().unwrap_or_default(),
                root_path: req
                    .root_path
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("/")
                    .to_string(),
                skip_tls_verify: req.skip_tls_verify.unwrap_or(false),
            })
        }
        "123pan_share" | "123share" => {
            let share_key = req
                .share_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "123 分享需要 shareKey".to_string()))?;
            ("123pan_share", Credential::Pan123Share {
                share_key: share_key.to_string(),
                share_pwd: req.share_pwd.clone().unwrap_or_default(),
                access_token: req.access_token.clone().unwrap_or_default(),
            })
        }
        "weiyun" => {
            let cookies = req
                .cookies
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "腾讯微云需要登录 cookie".to_string()))?;
            ("weiyun", Credential::Weiyun {
                cookies: cookies.to_string(),
                root_folder_id: String::new(),
                order_by: req.order_by.clone().unwrap_or_else(|| "name".into()),
                order_direction: req.order_direction.clone().unwrap_or_else(|| "asc".into()),
                upload_thread: req.upload_thread.unwrap_or(4),
            })
        }
        "onedrive" => {
            let rt = refresh.ok_or((
                StatusCode::BAD_REQUEST,
                "OneDrive 需要 refresh_token".to_string(),
            ))?;
            ("onedrive", Credential::Onedrive {
                region: req
                    .region
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("global")
                    .to_string(),
                is_sharepoint: req.is_sharepoint,
                site_id: req.site_id.clone().unwrap_or_default(),
                root_path: req
                    .root_path
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("/")
                    .to_string(),
                refresh_token: rt,
                access_token: String::new(),
                use_online_api: req.use_online_api.unwrap_or(true),
                api_address: req.api_address.clone().unwrap_or_default(),
                client_id: req.client_id.clone().unwrap_or_default(),
                client_secret: req.client_secret.clone().unwrap_or_default(),
                redirect_uri: req.redirect_uri.clone().unwrap_or_default(),
                chunk_size: req.chunk_size.unwrap_or(5),
                custom_host: req.custom_host.clone().unwrap_or_default(),
            })
        }
        "google_drive" | "google" | "googledrive" => {
            let rt = refresh.ok_or((
                StatusCode::BAD_REQUEST,
                "Google Drive 需要 refresh_token".to_string(),
            ))?;
            ("google_drive", Credential::GoogleDrive {
                refresh_token: rt,
                access_token: String::new(),
                root_folder_id: req.root_folder_id.clone().unwrap_or_default(),
            })
        }

        "s3" => {
            let bucket = req.bucket.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "S3 需要 bucket".to_string()))?;
            let endpoint = req.endpoint.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "S3 需要 endpoint".to_string()))?;
            let access_key_id = req.access_key_id.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "S3 需要 access_key_id".to_string()))?;
            let secret_access_key = req.secret_access_key.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "S3 需要 secret_access_key".to_string()))?;
            ("s3", Credential::S3 {
                bucket: bucket.to_string(),
                endpoint: endpoint.to_string(),
                region: req.region.clone().unwrap_or_else(|| "us-east-1".into()),
                access_key_id: access_key_id.to_string(),
                secret_access_key: secret_access_key.to_string(),
                session_token: req.session_token.clone().unwrap_or_default(),
                custom_host: req.custom_host.clone().unwrap_or_default(),
                force_path_style: req.force_path_style.unwrap_or(false),
                sign_url_expire: req.sign_url_expire.unwrap_or(4),
                root_path: req.root_path.clone().unwrap_or_else(|| "/".into()),
            })
        }
        "sftp" => {
            let address = req.address.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "SFTP 需要 address".to_string()))?;
            let username = req.username.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "SFTP 需要 username".to_string()))?;
            ("sftp", Credential::Sftp {
                address: address.to_string(),
                username: username.to_string(),
                password: req.password.clone().unwrap_or_default(),
                private_key: req.private_key.clone().unwrap_or_default(),
                passphrase: req.passphrase.clone().unwrap_or_default(),
                root_path: req.root_path.clone().unwrap_or_else(|| "/".into()),
                ignore_symlink_error: req.ignore_symlink_error.unwrap_or(false),
            })
        }
        "ftp" => {
            let address = req.address.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "FTP 需要 address".to_string()))?;
            let username = req.username.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "FTP 需要 username".to_string()))?;
            let password = req.password.clone().unwrap_or_default();
            ("ftp", Credential::Ftp {
                address: address.to_string(),
                username: username.to_string(),
                password,
                encoding: req.encoding.clone().unwrap_or_default(),
                root_path: req.root_path.clone().unwrap_or_else(|| "/".into()),
                cwd_list: req.cwd_list.unwrap_or(false),
            })
        }
        "smb" => {
            let address = req.address.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "SMB 需要 address".to_string()))?;
            let username = req.username.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "SMB 需要 username".to_string()))?;
            let share_name = req.share_name.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "SMB 需要 share_name".to_string()))?;
            ("smb", Credential::Smb {
                address: address.to_string(),
                username: username.to_string(),
                password: req.password.clone().unwrap_or_default(),
                share_name: share_name.to_string(),
                root_path: req.root_path.clone().unwrap_or_default(),
            })
        }
        "alist_v3" => {
            let url = req.url.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "AList V3 需要 url".to_string()))?;
            ("alist_v3", Credential::AlistV3 {
                url: url.to_string(),
                meta_password: req.meta_password.clone().unwrap_or_default(),
                username: req.username.clone().unwrap_or_default(),
                password: req.password.clone().unwrap_or_default(),
                token: req.token.clone().unwrap_or_default(),
                pass_ip_to_upstream: req.pass_ip_to_upstream.unwrap_or(true),
                pass_ua_to_upstream: req.pass_ua_to_upstream.unwrap_or(true),
                pass_refresh_flag_to_upstream: req.pass_refresh_flag_to_upstream.unwrap_or(false),
                forward_archive_requests: req.forward_archive_requests.unwrap_or(true),
            })
        }
        "github_releases" => {
            let repo_structure = req.repo_structure.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "GitHub Releases 需要 repo_structure".to_string()))?;
            ("github_releases", Credential::GithubReleases {
                repo_structure: repo_structure.to_string(),
                token: req.token.clone().unwrap_or_default(),
                show_all_version: req.show_all_version.unwrap_or(false),
                show_source_code: req.show_source_code.unwrap_or(false),
                gh_proxy: req.gh_proxy.clone().unwrap_or_default(),
                per_page: req.per_page.unwrap_or(30),
                max_page: req.max_page.unwrap_or(0),
                show_readme: req.show_readme.unwrap_or(true),
            })
        }
        "pikpak" => {
            let username = req.username.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "PikPak 需要 username".to_string()))?;
            let password = req.password.clone().unwrap_or_default();
            ("pikpak", Credential::PikPak {
                username: username.to_string(),
                password,
                refresh_token: req.refresh_token.clone().unwrap_or_default(),
                access_token: req.access_token.clone().unwrap_or_default(),
                device_id: req.device_id.clone().unwrap_or_default(),
                platform: req.platform.clone().unwrap_or_else(|| "web".into()),
                root_folder_id: req.root_folder_id.clone().unwrap_or_default(),
                captcha_token: req.captcha_token.clone().unwrap_or_default(),
                disable_media_link: req.disable_media_link.unwrap_or(true),
                skip_verification: req.skip_verification.unwrap_or(false),
            })
        }
        "onedrive_share" => {
            let url = req.url.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "OneDrive 分享需要 url".to_string()))?;
            ("onedrive_share", Credential::OnedriveShare {
                url: url.to_string(),
                password: req.password.clone().unwrap_or_default(),
            })
        }
        "dropbox" => {
            let refresh_token = req.refresh_token.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "Dropbox 需要 refresh_token".to_string()))?;
            ("dropbox", Credential::Dropbox {
                refresh_token: refresh_token.to_string(),
                access_token: req.access_token.clone().unwrap_or_default(),
                root_path: req.root_path.clone().unwrap_or_default(),
                use_online_api: req.use_online_api.unwrap_or(true),
                client_id: req.client_id.clone().unwrap_or_default(),
                client_secret: req.client_secret.clone().unwrap_or_default(),
            })
        }
        "google_photo" => {
            let refresh_token = req.refresh_token.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "Google Photos 需要 refresh_token".to_string()))?;
            ("google_photo", Credential::GooglePhoto {
                refresh_token: refresh_token.to_string(),
                access_token: req.access_token.clone().unwrap_or_default(),
                client_id: req.client_id.clone().unwrap_or_default(),
                client_secret: req.client_secret.clone().unwrap_or_default(),
            })
        }
        "pan115_open" | "115_open" => {
            let access_token = req.access_token.clone().unwrap_or_default();
            let refresh_token = req.refresh_token.clone().unwrap_or_default();
            if access_token.is_empty() && refresh_token.is_empty() {
                return Err((StatusCode::BAD_REQUEST, "115 Open 需要 access_token 或 refresh_token".into()));
            }
            ("pan115_open", Credential::Pan115Open {
                access_token,
                refresh_token,
                order_by: req.order_by.clone().unwrap_or_default(),
                order_direction: req.order_direction.clone().unwrap_or_default(),
                limit_rate: req.limit_rate.unwrap_or(1.0),
                page_size: req.page_size.unwrap_or(200),
                user_agent: req.user_agent.clone().unwrap_or_default(),
            })
        }
        "pan115_share" | "115_share" => {
            let share_code = req.share_code.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "115 分享需要 share_code".to_string()))?;
            ("pan115_share", Credential::Pan115Share {
                cookie: req.cookie.clone().unwrap_or_default(),
                share_code: share_code.to_string(),
                receive_code: req.receive_code.clone().unwrap_or_default(),
                page_size: req.page_size.unwrap_or(1000),
                limit_rate: req.limit_rate.unwrap_or(2.0),
                user_agent: req.user_agent.clone().unwrap_or_default(),
            })
        }
        "pan123_open" | "123_open" => {
            ("pan123_open", Credential::Pan123Open {
                client_id: req.client_id.clone().unwrap_or_default(),
                client_secret: req.client_secret.clone().unwrap_or_default(),
                refresh_token: req.refresh_token.clone().unwrap_or_default(),
                access_token: req.access_token.clone().unwrap_or_default(),
                use_online_api: req.use_online_api.unwrap_or(true),
                api_address: req.api_address.clone().unwrap_or_default(),
                upload_thread: req.upload_thread.unwrap_or(3),
                direct_link: req.direct_link.unwrap_or(false),
                direct_link_private_key: req.direct_link_private_key.clone().unwrap_or_default(),
                direct_link_valid_duration: req.direct_link_valid_duration.unwrap_or(30),
            })
        }
        "pan123_link" | "123_link" => {
            let origin_urls = req.origin_urls.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "123PanLink 需要 origin_urls".to_string()))?;
            ("pan123_link", Credential::Pan123Link {
                origin_urls: origin_urls.to_string(),
                private_key: req.private_key.clone().unwrap_or_default(),
                uid: req.uid.unwrap_or(0),
                valid_duration: req.valid_duration.unwrap_or(30),
            })
        }
        "aliyundrive" => {
            let refresh_token = req.refresh_token.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "阿里云盘(旧)需要 refresh_token".to_string()))?;
            ("aliyundrive", Credential::Aliyundrive {
                refresh_token: refresh_token.to_string(),
                access_token: req.access_token.clone().unwrap_or_default(),
            })
        }
        "aliyundrive_share" => {
            let refresh_token = req.refresh_token.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "阿里分享需要 refresh_token".to_string()))?;
            let share_id = req.share_id.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "阿里分享需要 share_id".to_string()))?;
            ("aliyundrive_share", Credential::AliyundriveShare {
                refresh_token: refresh_token.to_string(),
                access_token: req.access_token.clone().unwrap_or_default(),
                share_id: share_id.to_string(),
                share_pwd: req.share_pwd.clone().unwrap_or_default(),
                root_folder_id: req.root_folder_id.clone().unwrap_or_default(),
                order_by: req.order_by.clone().unwrap_or_default(),
                order_direction: req.order_direction.clone().unwrap_or_default(),
            })
        }
        "quark_open" => {
            let refresh_token = req.refresh_token.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "夸克 Open 需要 refresh_token".to_string()))?;
            let app_id = req.app_id.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "夸克 Open 需要 app_id".to_string()))?;
            let sign_key = req.sign_key.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "夸克 Open 需要 sign_key".to_string()))?;
            ("quark_open", Credential::QuarkOpen {
                refresh_token: refresh_token.to_string(),
                access_token: req.access_token.clone().unwrap_or_default(),
                app_id: app_id.to_string(),
                sign_key: sign_key.to_string(),
                use_online_api: req.use_online_api.unwrap_or(true),
                api_address: req.api_address.clone().unwrap_or_default(),
            })
        }
        "quark_tv" => {
            ("quark_tv", Credential::QuarkTv {
                refresh_token: req.refresh_token.clone().unwrap_or_default(),
                access_token: req.access_token.clone().unwrap_or_default(),
                device_id: req.device_id.clone().unwrap_or_default(),
                link_method: req.link_method.clone().unwrap_or_else(|| "download".into()),
                order_by: req.order_by.clone().unwrap_or_else(|| "updated_at".into()),
                order_direction: req.order_direction.clone().unwrap_or_else(|| "desc".into()),
            })
        }
        "uc_tv" => {
            ("uc_tv", Credential::UcTv {
                refresh_token: req.refresh_token.clone().unwrap_or_default(),
                access_token: req.access_token.clone().unwrap_or_default(),
                device_id: req.device_id.clone().unwrap_or_default(),
                link_method: req.link_method.clone().unwrap_or_else(|| "download".into()),
                order_by: req.order_by.clone().unwrap_or_else(|| "updated_at".into()),
                order_direction: req.order_direction.clone().unwrap_or_else(|| "desc".into()),
            })
        }

        "pikpak_share" => {
            let share_id = req.share_id.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "PikPak 分享需要 share_id".to_string()))?;
            ("pikpak_share", Credential::PikPakShare {
                share_id: share_id.to_string(),
                share_pwd: req.share_pwd.clone().unwrap_or_default(),
                platform: req.platform.clone().unwrap_or_else(|| "web".into()),
                device_id: req.device_id.clone().unwrap_or_default(),
                use_transcoding_address: req.use_transcoding_address.unwrap_or(false),
                root_folder_id: req.root_folder_id.clone().unwrap_or_default(),
            })
        }
        "onedrive_app" => {
            let client_id = req.client_id.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "OneDrive APP 需要 client_id".to_string()))?;
            let client_secret = req.client_secret.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "OneDrive APP 需要 client_secret".to_string()))?;
            let email = req.email.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "OneDrive APP 需要用户邮箱 email".to_string()))?;
            ("onedrive_app", Credential::OnedriveApp {
                region: req.region.clone().unwrap_or_else(|| "global".into()),
                client_id: client_id.to_string(),
                client_secret: client_secret.to_string(),
                tenant_id: req.tenant_id.clone().unwrap_or_default(),
                email: email.to_string(),
                custom_host: req.custom_host.clone().unwrap_or_default(),
                root_path: req.root_path.clone().unwrap_or_else(|| "/".into()),
                is_sharepoint: req.is_sharepoint,
                site_id: req.site_id.clone().unwrap_or_default(),
                chunk_size: req.chunk_size.unwrap_or(5),
            })
        }
        "openlist" => {
            let url = req.url.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "OpenList 需要 url".to_string()))?;
            ("openlist", Credential::Openlist {
                url: url.to_string(),
                meta_password: req.meta_password.clone().unwrap_or_default(),
                username: req.username.clone().unwrap_or_default(),
                password: req.password.clone().unwrap_or_default(),
                token: req.token.clone().unwrap_or_default(),
                pass_ip_to_upstream: req.pass_ip_to_upstream.unwrap_or(true),
                pass_ua_to_upstream: req.pass_ua_to_upstream.unwrap_or(true),
                pass_refresh_flag_to_upstream: req.pass_refresh_flag_to_upstream.unwrap_or(false),
                forward_archive_requests: req.forward_archive_requests.unwrap_or(true),
            })
        }
        "openlist_share" => {
            let url = req.url.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "OpenList 分享需要 url".to_string()))?;
            let share_id = req.share_id.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "OpenList 分享需要 share_id".to_string()))?;
            ("openlist_share", Credential::OpenlistShare {
                url: url.to_string(),
                share_id: share_id.to_string(),
                share_pwd: req.share_pwd.clone().unwrap_or_default(),
            })
        }
        "virtual" => {
            ("virtual", Credential::Virtual {
                num_file: req.num_file.unwrap_or(5),
                // 新建时缺省 30（对齐 Go）
                num_folder: req.num_folder.unwrap_or(30),
                max_file_size: req.max_file_size.unwrap_or(1_073_741_824),
                min_file_size: req.min_file_size.unwrap_or(1_048_576),
            })
        }
        "bunny" => {
            let bucket = req.bucket.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "Bunny 需要 bucket".to_string()))?;
            let access_key_id = req.access_key_id.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "Bunny 需要 access_key_id".to_string()))?;
            let secret_access_key = req.secret_access_key.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "Bunny 需要 secret_access_key".to_string()))?;
            ("bunny", Credential::Bunny {
                bucket: bucket.to_string(),
                endpoint: req.endpoint.clone().unwrap_or_default(),
                region: req.region.clone().unwrap_or_else(|| "us-east-1".into()),
                access_key_id: access_key_id.to_string(),
                secret_access_key: secret_access_key.to_string(),
                root_path: req.root_path.clone().unwrap_or_else(|| "/".into()),
            })
        }
        "yandex_disk" => {
            let refresh_token = req.refresh_token.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "Yandex.Disk 需要 refresh_token".to_string()))?;
            ("yandex_disk", Credential::YandexDisk {
                refresh_token: refresh_token.to_string(),
                access_token: req.access_token.clone().unwrap_or_default(),
                use_online_api: req.use_online_api.unwrap_or(true),
                api_address: req.api_address.clone().unwrap_or_default(),
                client_id: req.client_id.clone().unwrap_or_default(),
                client_secret: req.client_secret.clone().unwrap_or_default(),
                root_path: req.root_path.clone().unwrap_or_else(|| "/".into()),
            })
        }
        "seafile" => {
            let address = req.address.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "Seafile 需要 address".to_string()))?;
            ("seafile", Credential::Seafile {
                address: address.to_string(),
                username: req.username.clone().unwrap_or_default(),
                password: req.password.clone().unwrap_or_default(),
                token: req.token.clone().unwrap_or_default(),
                repo_id: req.repo_id.clone().unwrap_or_default(),
                repo_pwd: req.repo_pwd.clone().unwrap_or_default(),
                root_path: req.root_path.clone().unwrap_or_else(|| "/".into()),
            })
        }
        "kodbox" => {
            let address = req.address.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "KodBox 需要 address".to_string()))?;
            ("kodbox", Credential::Kodbox {
                address: address.to_string(),
                username: req.username.clone().unwrap_or_default(),
                password: req.password.clone().unwrap_or_default(),
                root_path: req.root_path.clone().unwrap_or_default(),
            })
        }
        "cloudreve_v4" => {
            let address = req.address.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "Cloudreve V4 需要 address".to_string()))?;
            ("cloudreve_v4", Credential::CloudreveV4 {
                address: address.to_string(),
                username: req.username.clone().unwrap_or_default(),
                password: req.password.clone().unwrap_or_default(),
                access_token: req.access_token.clone().unwrap_or_default(),
                refresh_token: req.refresh_token.clone().unwrap_or_default(),
                root_path: req.root_path.clone().unwrap_or_else(|| "/".into()),
            })
        }
        "terabox" => {
            let cookie = cookie.ok_or((StatusCode::BAD_REQUEST, "Terabox 需要 cookie".to_string()))?;
            ("terabox", Credential::Terabox {
                cookie,
                download_api: req.download_api.clone().unwrap_or_else(|| "official".into()),
                root_path: req.root_path.clone().unwrap_or_else(|| "/".into()),
                order_by: req.order_by.clone().unwrap_or_else(|| "name".into()),
                order_direction: req.order_direction.clone().unwrap_or_else(|| "asc".into()),
            })
        }
        "ilanzou" => {
            let username = req.username.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "蓝奏云优创需要账号".to_string()))?;
            let password = req.password.clone().unwrap_or_default();
            ("ilanzou", Credential::Ilanzou {
                site: req.site.clone().unwrap_or_else(|| "ilanzou".into()),
                username: username.to_string(),
                password,
                root_folder_id: req.root_folder_id.clone().unwrap_or_else(|| "0".into()),
                ip: req.ip.clone().unwrap_or_default(),
            })
        }
        other => {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("不支持的网盘类型: {other}"),
            ))
        }
    };

    // 用新凭据验证（复用 Driver::new，失败则拒绝保存）
    let new_driver = Driver::new(&id, &cred, st.store.clone())
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;

    let new_name = if req.name.trim().is_empty() {
        driver_display_name(driver_kind).to_string()
    } else {
        req.name.trim().to_string()
    };

    // 原地替换配置，id 保持不变
    {
        let mut data = st.store.data.lock().unwrap();
        if let Some(acc) = data.accounts.iter_mut().find(|a| a.id == id) {
            acc.name = new_name.clone();
            // 根目录 fid 随驱动同步更新（本机存储 = 挂载路径，其余 = 驱动默认根 id）
            acc.root_fid = default_root_fid(driver_kind, &cred);
            acc.cred = cred;
            acc.server_proxy = req.server_proxy;
        }
        st.store
            .save(&data)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("保存配置失败: {e}")))?;
    }

    // 替换驱动缓存
    st.drivers.lock().unwrap().insert(id.clone(), Arc::new(new_driver));
    // 凭据已变更，清空该账号全部目录缓存，避免展示旧数据
    st.list_cache.invalidate_account(&id);

    Ok(Json(json!({ "id": id, "name": new_name, "driver": driver_kind })))
}

#[derive(Deserialize)]
pub(crate) struct PatchEnabledReq {
    enabled: bool,
}

/// PATCH /api/accounts/{id}/enabled —— 切换存储启用/禁用状态（不重验证凭据）
pub(crate) async fn patch_account_enabled(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<PatchEnabledReq>,
) -> Result<Json<Value>, (StatusCode, String)> {
    {
        let mut data = st.store.data.lock().unwrap();
        let acc = data
            .accounts
            .iter_mut()
            .find(|a| a.id == id)
            .ok_or((StatusCode::NOT_FOUND, "账号不存在".to_string()))?;
        acc.enabled = req.enabled;
        st.store
            .save(&data)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("保存配置失败: {e}")))?;
    }
    Ok(Json(json!({ "id": id, "enabled": req.enabled })))
}

// ============================================================================
// 天翼云盘（189）扫码登录（对齐 Go 版 189pc 的 getUUID / qrcodeLoginState）
// 两段式：qr-begin 返回二维码内容 + token，qr-poll 轮询扫码结果并返回 redirectUrl。
// ============================================================================

const CLOUD189_QR_TTL_SECS: u64 = 5 * 60;

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// POST /api/cloud189/qr-begin —— 获取扫码二维码
pub(crate) async fn cloud189_qr_begin(
    State(st): State<AppState>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let session = crate::drivers::cloud189_qr::QrSession::begin()
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, e))?;
    let token = uuid::Uuid::new_v4().to_string();
    {
        let mut map = st.cloud189_qr_sessions.lock().unwrap();
        // 顺手清理过期会话
        let now = now_secs();
        map.retain(|_, (_, created)| now.saturating_sub(*created) < CLOUD189_QR_TTL_SECS);
        map.insert(token.clone(), (Arc::new(session), now));
    }
    let qr_data = map_qr_data(&st, &token).ok_or_else(|| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "扫码会话丢失".to_string(),
        )
    })?;
    Ok(Json(json!({
        "qr_data": qr_data,
        "qr_token": token,
    })))
}

fn map_qr_data(st: &AppState, token: &str) -> Option<String> {
    let map = st.cloud189_qr_sessions.lock().unwrap();
    map.get(token).map(|(s, _)| s.qr_data().to_string())
}

#[derive(Debug, Deserialize)]
pub(crate) struct Cloud189QrPollReq {
    qr_token: String,
}

/// POST /api/cloud189/qr-poll —— 轮询扫码状态
/// pending=等待扫码/确认；ok=成功并返回 redirect_url；expired/失败返回错误
pub(crate) async fn cloud189_qr_poll(
    State(st): State<AppState>,
    Json(req): Json<Cloud189QrPollReq>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let session = {
        let map = st.cloud189_qr_sessions.lock().unwrap();
        match map.get(&req.qr_token) {
            Some((s, created)) if now_secs().saturating_sub(*created) < CLOUD189_QR_TTL_SECS => {
                s.clone()
            }
            _ => return Err((StatusCode::GONE, "二维码已过期，请刷新后重试".into())),
        }
    };
    match session.check_state().await {
        Ok(None) => Ok(Json(json!({ "status": "pending" }))),
        Ok(Some(tokens)) => {
            st.cloud189_qr_sessions
                .lock()
                .unwrap()
                .remove(&req.qr_token);
            Ok(Json(json!({
                "status": "ok",
                "access_token": tokens.access_token,
                "refresh_token": tokens.refresh_token,
            })))
        }
        Err(e) => {
            st.cloud189_qr_sessions
                .lock()
                .unwrap()
                .remove(&req.qr_token);
            Err((StatusCode::BAD_GATEWAY, e))
        }
    }
}

// ============================================================================
// 夸克 / UC TV 扫码登录（供 Web 面板「添加存储」内嵌二维码使用）
// 对齐 Go 版 quark_uc_tv 的 getLoginCode / getCode / getRefreshTokenByTV。
// ============================================================================

#[derive(Debug, Deserialize)]
pub(crate) struct TvQrBeginReq {
    /// quark_tv | uc_tv
    driver: String,
    /// 可选：复用已有 device_id；留空则新生成
    #[serde(default)]
    device_id: Option<String>,
}

/// POST /api/quark-tv/qr-begin —— 获取登录二维码内容
pub(crate) async fn quark_tv_qr_begin(
    Json(req): Json<TvQrBeginReq>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let conf = crate::drivers::quark_uc_tv::conf_for(&req.driver)
        .ok_or((StatusCode::BAD_REQUEST, "driver 必须是 quark_tv 或 uc_tv".to_string()))?;
    let login = crate::drivers::quark_uc_tv::TvLogin::new(
        conf,
        req.device_id.clone().unwrap_or_default(),
    );
    match login.qr_begin().await {
        Ok(qr) => Ok(Json(json!({
            "qr_data": qr.qr_data,
            "query_token": qr.query_token,
            "device_id": qr.device_id,
        }))),
        Err(e) => Err((StatusCode::BAD_GATEWAY, e)),
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct TvQrPollReq {
    driver: String,
    query_token: String,
    device_id: String,
}

/// POST /api/quark-tv/qr-poll —— 轮询扫码结果；未扫码返回 pending
pub(crate) async fn quark_tv_qr_poll(
    Json(req): Json<TvQrPollReq>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let conf = crate::drivers::quark_uc_tv::conf_for(&req.driver)
        .ok_or((StatusCode::BAD_REQUEST, "driver 必须是 quark_tv 或 uc_tv".to_string()))?;
    let login = crate::drivers::quark_uc_tv::TvLogin::new(conf, req.device_id.clone());
    match login.qr_poll(&req.query_token).await {
        Ok(poll) => Ok(Json(json!({
            "status": poll.status,
            "refresh_token": poll.refresh_token,
            "access_token": poll.access_token,
        }))),
        Err(e) => Err((StatusCode::BAD_GATEWAY, e)),
    }
}
