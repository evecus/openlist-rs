use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

// ---------- 数据模型 ----------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "driver", rename_all = "snake_case")]
pub enum Credential {
    Quark {
        cookie: String,
        // ---- 第 2 步新增（对齐 Go quark_uc Addition） ----
        #[serde(default = "default_quark_order_by")]
        order_by: String,
        #[serde(default = "default_order_asc")]
        order_direction: String,
        #[serde(default)]
        use_transcoding_address: bool,
        #[serde(default)]
        only_list_video_file: bool,
    },
    Pan123 {
        username: String,
        password: String,
        #[serde(default)]
        access_token: String,
        #[serde(default = "default_platform")]
        platform: String,
    },
    /// 阿里云盘开放平台（refresh_token 授权）
    AliyundriveOpen {
        refresh_token: String,
        #[serde(default)]
        access_token: String,
        #[serde(default = "default_alipan_type")]
        alipan_type: String,
        // ---- 第 2 步新增（对齐 Go aliyundrive_open Addition） ----
        /// "" | default | resource | backup
        #[serde(default)]
        drive_type: String,
        /// "" = root
        #[serde(default)]
        root_folder_id: String,
        /// "" | name | size | updated_at | created_at
        #[serde(default)]
        order_by: String,
        /// "" | ASC | DESC
        #[serde(default)]
        order_direction: String,
        #[serde(default = "default_true")]
        use_online_api: bool,
        #[serde(default = "default_ali_open_api")]
        api_url_address: String,
        #[serde(default)]
        client_id: String,
        #[serde(default)]
        client_secret: String,
        /// trash | delete
        #[serde(default = "default_ali_remove_way")]
        remove_way: String,
        #[serde(default)]
        rapid_upload: bool,
        #[serde(default)]
        internal_upload: bool,
        /// jpeg | mov
        #[serde(default = "default_livp_format")]
        livp_download_format: String,
        #[serde(default = "default_callback_concurrency")]
        callback_concurrency: usize,
    },
    /// 百度网盘（refresh_token 授权，可用 olist 在线 API 刷新）
    BaiduNetdisk {
        refresh_token: String,
        #[serde(default)]
        access_token: String,
        // ---- 第 2 步新增 ----
        #[serde(default = "default_baidu_order_by")]
        order_by: String,
        #[serde(default = "default_baidu_order_direction")]
        order_direction: String,
        #[serde(default = "default_baidu_download_api")]
        download_api: String,
        /// 必须默认 true：旧配置没有该字段时继续走在线刷新
        #[serde(default = "default_true")]
        use_online_api: bool,
        #[serde(default = "default_baidu_api_address")]
        api_address: String,
        #[serde(default)]
        client_id: String,
        #[serde(default)]
        client_secret: String,
        #[serde(default = "default_baidu_crack_ua")]
        custom_crack_ua: String,
        #[serde(default = "default_baidu_upload_thread")]
        upload_thread: u32,
        #[serde(default = "default_baidu_upload_slice_timeout")]
        upload_slice_timeout: u64,
        #[serde(default = "default_baidu_upload_api")]
        upload_api: String,
        #[serde(default = "default_true")]
        use_dynamic_upload_api: bool,
        /// 字节，0 = 自动
        #[serde(default)]
        custom_upload_part_size: u64,
        #[serde(default)]
        low_bandwith_upload_mode: bool,
        #[serde(default)]
        only_list_video_file: bool,
    },
    /// 115 网盘（cookie：UID/CID/SEID）
    Pan115 {
        cookie: String,
        // ---- 第 2 步新增 ----
        #[serde(default = "default_115_page_size")]
        page_size: i64,
        #[serde(default = "default_115_limit_rate")]
        limit_rate: f64,
        #[serde(default)]
        user_agent: String,
    },
    /// 迅雷网盘（账号密码登录）
    Thunder {
        username: String,
        password: String,
        #[serde(default)]
        refresh_token: String,
        #[serde(default)]
        captcha_token: String,
        #[serde(default)]
        device_id: String,
    },
    /// 蓝奏云（account 模式：账号密码自动登录并续期；cookie 模式：仅填 cookie）
    Lanzou {
        #[serde(default)]
        cookie: String,
        #[serde(default)]
        account: String,
        #[serde(default)]
        password: String,
    },
    /// 中国移动云盘（139，Authorization 授权，即 OpenList 139Yun 的 authorization 字段：
    /// base64("Basic xxx:手机号:token|...")，过期后自动刷新）
    Yun139 {
        authorization: String,
        /// personal_new（新版个人云，默认）或 personal（旧版个人云）
        #[serde(default = "default_yun139_type")]
        drive_type: String,
    },
    /// 天翼云盘（189，账号密码登录或扫码登录）
    Cloud189 {
        username: String,
        password: String,
        /// 扫码登录得到的长期凭据（PC 体系 token，对齐 Go 189pc）
        #[serde(default)]
        access_token: String,
        #[serde(default)]
        refresh_token: String,
        /// 旧版扫码保存的一次性回调地址（已废弃，仅兼容旧配置；下次保存会被 token 取代）
        #[serde(default)]
        qr_redirect_url: String,
        /// 需要验证码时可手工填充登录后的 cookie（填写后优先用 cookie 登录）
        #[serde(default)]
        cookie: String,
    },
    /// UC 网盘（与夸克同源接口，域名不同）
    QuarkUC {
        cookie: String,
        // ---- 第 2 步新增（UC 下转码开关在驱动内部被忽略，与 Go 一致） ----
        #[serde(default = "default_quark_order_by")]
        order_by: String,
        #[serde(default = "default_order_asc")]
        order_direction: String,
        #[serde(default)]
        use_transcoding_address: bool,
        #[serde(default)]
        only_list_video_file: bool,
    },
    /// 本机存储（root_path 为挂载的本地目录）
    Local {
        root_path: String,
        // ---- 第 2 步新增 ----
        /// 回收站目录；空 = 永久删除
        #[serde(default)]
        recycle_bin_path: String,
        /// 显示隐藏文件（Go 默认 true）
        #[serde(default = "default_true")]
        show_hidden: bool,
        /// 新建目录权限（八进制字符串，如 "777"；空 = 0o777）
        #[serde(default)]
        mkdir_perm: String,
    },
    /// WebDAV（客户端模式，挂载其他 WebDAV 服务器）
    Webdav {
        url: String,
        #[serde(default)]
        username: String,
        #[serde(default)]
        password: String,
        #[serde(default = "default_webdav_root")]
        root_path: String,
        /// 跳过 TLS 证书校验（对齐 Go Addition.TlsInsecureSkipVerify）
        #[serde(default)]
        skip_tls_verify: bool,
    },
    /// 123 云盘分享（shareKey + 分享密码，只读）
    Pan123Share {
        share_key: String,
        #[serde(default)]
        share_pwd: String,
        #[serde(default)]
        access_token: String,
    },
    /// 腾讯微云（www.weiyun.com 登录后的 cookie）
    Weiyun {
        cookies: String,
        /// 根目录 dir_key，留空则自动取账号主目录
        #[serde(default)]
        root_folder_id: String,
        // ---- 第 2 步新增 ----
        /// name / size / updated_at
        #[serde(default = "default_order_name")]
        order_by: String,
        /// asc / desc
        #[serde(default = "default_order_asc")]
        order_direction: String,
        /// 上传线程数 4~32
        #[serde(default = "default_weiyun_upload_thread")]
        upload_thread: u32,
    },
    /// OneDrive / SharePoint（对齐 Go 版 drivers/onedrive，refresh_token 授权，
    /// 默认走 olist 在线刷新 API；fid 即网盘内路径）
    Onedrive {
        /// global / cn / us / de（对齐 Go 版 onedriveHostMap）
        #[serde(default = "default_onedrive_region")]
        region: String,
        /// true = SharePoint 站点（需配合 site_id），false = 个人 OneDrive
        #[serde(default)]
        is_sharepoint: bool,
        /// SharePoint 站点 id
        #[serde(default)]
        site_id: String,
        /// 根目录路径（对齐 Go 版 RootFolderPath），默认 "/"
        #[serde(default = "default_onedrive_root")]
        root_path: String,
        refresh_token: String,
        #[serde(default)]
        access_token: String,
        // ---- 第 2 步新增 ----
        /// true = 在线 API 刷新（默认）；false = 用 client_id/secret 本地刷新
        #[serde(default = "default_true")]
        use_online_api: bool,
        /// 在线刷新 API 地址，空则用驱动内置默认
        #[serde(default)]
        api_address: String,
        #[serde(default)]
        client_id: String,
        #[serde(default)]
        client_secret: String,
        #[serde(default)]
        redirect_uri: String,
        /// 分片大小 MB（驱动 <1 时回退 5）
        #[serde(default = "default_onedrive_chunk_size")]
        chunk_size: u64,
        #[serde(default)]
        custom_host: String,
    },
    /// Google Drive（对齐 Go 版 drivers/google_drive，refresh_token 授权，
    /// 默认走 olist 在线刷新 API；下载需 Bearer 头，仅支持服务器代理）
    GoogleDrive {
        refresh_token: String,
        #[serde(default)]
        access_token: String,
        /// 根目录文件夹 id（对齐 Go 版 RootID），留空为 "root"
        #[serde(default)]
        root_folder_id: String,
    },
    /// S3 兼容对象存储（AWS / MinIO / 七牛 / 又拍等）
    S3 {
        bucket: String,
        endpoint: String,
        #[serde(default = "default_s3_region")]
        region: String,
        access_key_id: String,
        secret_access_key: String,
        #[serde(default)]
        session_token: String,
        #[serde(default)]
        custom_host: String,
        #[serde(default)]
        force_path_style: bool,
        #[serde(default = "default_s3_expire")]
        sign_url_expire: u64,
        #[serde(default = "default_s3_root")]
        root_path: String,
    },
    /// SFTP
    Sftp {
        address: String,
        username: String,
        #[serde(default)]
        password: String,
        #[serde(default)]
        private_key: String,
        #[serde(default)]
        passphrase: String,
        #[serde(default = "default_sftp_root")]
        root_path: String,
        #[serde(default)]
        ignore_symlink_error: bool,
    },
    /// FTP
    Ftp {
        address: String,
        username: String,
        password: String,
        #[serde(default)]
        encoding: String,
        #[serde(default = "default_ftp_root")]
        root_path: String,
        #[serde(default)]
        cwd_list: bool,
    },
    /// SMB
    Smb {
        address: String,
        username: String,
        #[serde(default)]
        password: String,
        share_name: String,
        #[serde(default)]
        root_path: String,
    },
    /// AList V3 / OpenList 远程挂载
    AlistV3 {
        /// 对方站点地址，如 https://alist.example.com
        url: String,
        #[serde(default)]
        meta_password: String,
        #[serde(default)]
        username: String,
        #[serde(default)]
        password: String,
        #[serde(default)]
        token: String,
        // ---- 第 2 步新增 ----
        #[serde(default = "default_true")]
        pass_ip_to_upstream: bool,
        #[serde(default = "default_true")]
        pass_ua_to_upstream: bool,
        #[serde(default)]
        pass_refresh_flag_to_upstream: bool,
        #[serde(default = "default_true")]
        forward_archive_requests: bool,
    },
    /// GitHub Releases（只读）
    GithubReleases {
        /// 多行/逗号分隔：`[path:]org/repo`
        repo_structure: String,
        #[serde(default)]
        token: String,
        #[serde(default)]
        show_all_version: bool,
        #[serde(default)]
        show_source_code: bool,
        #[serde(default)]
        gh_proxy: String,
        #[serde(default = "default_gh_per_page")]
        per_page: u32,
        #[serde(default)]
        max_page: u32,
        // ---- 第 2 步新增 ----
        /// 显示 README / LICENSE（Go 默认 true）
        #[serde(default = "default_true")]
        show_readme: bool,
    },

    /// PikPak
    PikPak {
        username: String,
        password: String,
        #[serde(default)]
        refresh_token: String,
        #[serde(default)]
        access_token: String,
        #[serde(default)]
        device_id: String,
        // ---- 第 2 步新增（对齐 Go pikpak Addition） ----
        /// android / web / pc
        #[serde(default = "default_platform")]
        platform: String,
        #[serde(default)]
        root_folder_id: String,
        #[serde(default)]
        captcha_token: String,
        #[serde(default = "default_true")]
        disable_media_link: bool,
        #[serde(default)]
        skip_verification: bool,
    },
    /// OneDrive 分享链接
    OnedriveShare {
        url: String,
        #[serde(default)]
        password: String,
    },
    /// Dropbox
    Dropbox {
        refresh_token: String,
        #[serde(default)]
        access_token: String,
        #[serde(default)]
        root_path: String,
        #[serde(default = "default_true")]
        use_online_api: bool,
        #[serde(default)]
        client_id: String,
        #[serde(default)]
        client_secret: String,
    },
    /// Google Photos
    GooglePhoto {
        refresh_token: String,
        #[serde(default)]
        access_token: String,
        #[serde(default)]
        client_id: String,
        #[serde(default)]
        client_secret: String,
    },
    /// 115 Open（开放平台 access/refresh token）
    Pan115Open {
        access_token: String,
        refresh_token: String,
        // ---- 第 2 步新增 ----
        #[serde(default)]
        order_by: String,
        #[serde(default)]
        order_direction: String,
        #[serde(default = "default_pan115_open_limit_rate")]
        limit_rate: f64,
        #[serde(default = "default_pan115_open_page_size")]
        page_size: i64,
        #[serde(default)]
        user_agent: String,
    },
    /// 115 分享（只读）
    Pan115Share {
        #[serde(default)]
        cookie: String,
        share_code: String,
        #[serde(default)]
        receive_code: String,
        // ---- 第 2 步新增 ----
        #[serde(default = "default_115_page_size")]
        page_size: i64,
        #[serde(default = "default_115_limit_rate")]
        limit_rate: f64,
        #[serde(default)]
        user_agent: String,
    },
    /// 123 Open（开放平台）
    Pan123Open {
        #[serde(default)]
        client_id: String,
        #[serde(default)]
        client_secret: String,
        #[serde(default)]
        refresh_token: String,
        #[serde(default)]
        access_token: String,
        #[serde(default = "default_true")]
        use_online_api: bool,
        #[serde(default)]
        api_address: String,
        // ---- 第 2 步新增（对齐 Go 123_open Addition） ----
        #[serde(default = "default_upload_thread_3")]
        upload_thread: u32,
        #[serde(default)]
        direct_link: bool,
        #[serde(default)]
        direct_link_private_key: String,
        #[serde(default = "default_direct_link_valid_duration")]
        direct_link_valid_duration: i64,
    },
    /// 123PanLink（离线直链树，只读）
    Pan123Link {
        origin_urls: String,
        #[serde(default)]
        private_key: String,
        #[serde(default)]
        uid: u64,
        #[serde(default = "default_123link_duration")]
        valid_duration: i64,
    },
    /// 阿里云盘旧版（已废弃，建议 aliyundrive_open）
    Aliyundrive {
        refresh_token: String,
        #[serde(default)]
        access_token: String,
    },
    /// 阿里云盘分享（只读）
    AliyundriveShare {
        refresh_token: String,
        #[serde(default)]
        access_token: String,
        share_id: String,
        #[serde(default)]
        share_pwd: String,
        // ---- 第 2 步新增 ----
        #[serde(default)]
        root_folder_id: String,
        #[serde(default)]
        order_by: String,
        #[serde(default)]
        order_direction: String,
    },
    /// 夸克开放平台
    QuarkOpen {
        refresh_token: String,
        #[serde(default)]
        access_token: String,
        app_id: String,
        sign_key: String,
        #[serde(default = "default_true")]
        use_online_api: bool,
        #[serde(default)]
        api_address: String,
    },
    /// 夸克 TV（只读）
    QuarkTv {
        #[serde(default)]
        refresh_token: String,
        #[serde(default)]
        access_token: String,
        #[serde(default)]
        device_id: String,
        #[serde(default = "default_link_method")]
        link_method: String,
        // ---- 第 2 步新增 ----
        #[serde(default = "default_tv_order_by")]
        order_by: String,
        #[serde(default = "default_order_desc")]
        order_direction: String,
    },
    /// UC TV（只读）
    UcTv {
        #[serde(default)]
        refresh_token: String,
        #[serde(default)]
        access_token: String,
        #[serde(default)]
        device_id: String,
        #[serde(default = "default_link_method")]
        link_method: String,
        // ---- 第 2 步新增 ----
        #[serde(default = "default_tv_order_by")]
        order_by: String,
        #[serde(default = "default_order_desc")]
        order_direction: String,
    },
    /// PikPak 分享（只读）
    PikPakShare {
        share_id: String,
        #[serde(default)]
        share_pwd: String,
        #[serde(default = "default_platform")]
        platform: String,
        #[serde(default)]
        device_id: String,
        #[serde(default)]
        use_transcoding_address: bool,
        // ---- 第 2 步新增 ----
        #[serde(default)]
        root_folder_id: String,
    },
    /// OneDrive APP（Azure 应用 client_credentials + 用户邮箱）
    OnedriveApp {
        #[serde(default = "default_onedrive_region")]
        region: String,
        client_id: String,
        client_secret: String,
        #[serde(default)]
        tenant_id: String,
        email: String,
        #[serde(default)]
        custom_host: String,
        #[serde(default = "default_onedrive_root")]
        root_path: String,
        // ---- 第 2 步新增 ----
        #[serde(default)]
        is_sharepoint: bool,
        /// <host>,<siteGuid>,<webGuid> / <host>:/sites/<name> / 完整站点 URL
        #[serde(default)]
        site_id: String,
        #[serde(default = "default_onedrive_chunk_size")]
        chunk_size: u64,
    },

    // ---------- Tier 1 / Tier 2 新增驱动（对齐 OpenList-go） ----------

    /// OpenList 远程挂载（协议与 AList V3 同源 /api/fs/*）
    Openlist {
        url: String,
        #[serde(default)]
        meta_password: String,
        #[serde(default)]
        username: String,
        #[serde(default)]
        password: String,
        #[serde(default)]
        token: String,
        // ---- 第 2 步新增 ----
        #[serde(default = "default_true")]
        pass_ip_to_upstream: bool,
        #[serde(default = "default_true")]
        pass_ua_to_upstream: bool,
        #[serde(default)]
        pass_refresh_flag_to_upstream: bool,
        #[serde(default = "default_true")]
        forward_archive_requests: bool,
    },
    /// OpenList 分享链接（只读）
    OpenlistShare {
        url: String,
        share_id: String,
        #[serde(default)]
        share_pwd: String,
    },
    /// 虚拟存储（测试用：生成指定数量的假文件/假文件夹，对齐 Go 版 drivers/virtual）
    Virtual {
        #[serde(default = "default_virtual_num_file")]
        num_file: u32,
        /// 缺省 30（对齐 Go）；只影响缺失该字段的配置
        #[serde(default = "default_virtual_num_folder")]
        num_folder: u32,
        // ---- 第 2 步新增 ----
        #[serde(default = "default_virtual_max_file_size")]
        max_file_size: u64,
        #[serde(default = "default_virtual_min_file_size")]
        min_file_size: u64,
    },
    /// BunnyCDN 对象存储（S3 兼容，默认端点 https://s3.bunnycdn.com）
    Bunny {
        bucket: String,
        #[serde(default)]
        endpoint: String,
        #[serde(default = "default_bunny_region")]
        region: String,
        access_key_id: String,
        secret_access_key: String,
        #[serde(default = "default_s3_root")]
        root_path: String,
    },
    /// Yandex.Disk（refresh_token 授权，默认走 olist 在线刷新 API）
    YandexDisk {
        refresh_token: String,
        #[serde(default)]
        access_token: String,
        #[serde(default = "default_true")]
        use_online_api: bool,
        #[serde(default)]
        api_address: String,
        #[serde(default)]
        client_id: String,
        #[serde(default)]
        client_secret: String,
        #[serde(default = "default_s3_root")]
        root_path: String,
    },
    /// Seafile（地址 + Token 或账号密码；repoId 留空则根目录为资料库列表）
    Seafile {
        address: String,
        #[serde(default)]
        username: String,
        #[serde(default)]
        password: String,
        #[serde(default)]
        token: String,
        #[serde(default)]
        repo_id: String,
        #[serde(default)]
        repo_pwd: String,
        #[serde(default = "default_s3_root")]
        root_path: String,
    },
    /// 可道云 KodBox（地址 + 账号密码登录获取 accessToken）
    Kodbox {
        address: String,
        #[serde(default)]
        username: String,
        #[serde(default)]
        password: String,
        #[serde(default = "default_kodbox_root")]
        root_path: String,
    },
    /// Cloudreve V4（账号密码登录或直接填 access/refresh token）
    CloudreveV4 {
        address: String,
        #[serde(default)]
        username: String,
        #[serde(default)]
        password: String,
        #[serde(default)]
        access_token: String,
        #[serde(default)]
        refresh_token: String,
        #[serde(default = "default_cloudreve_root")]
        root_path: String,
    },
    /// Terabox（国际版百度网盘，cookie 授权）
    Terabox {
        cookie: String,
        /// official（官方 dlink）或 crack（filemetas 直链）
        #[serde(default = "default_terabox_api")]
        download_api: String,
        #[serde(default = "default_s3_root")]
        root_path: String,
        // ---- 第 2 步新增 ----
        /// name / time / size
        #[serde(default = "default_order_name")]
        order_by: String,
        /// asc / desc
        #[serde(default = "default_order_asc")]
        order_direction: String,
    },
    /// 蓝奏云优创 / 飞鸡盘（同一套接口，站点不同）
    Ilanzou {
        /// ilanzou（www.ilanzou.com）或 feijipan（www.feijipan.com）
        #[serde(default = "default_ilanzou_site")]
        site: String,
        username: String,
        password: String,
        #[serde(default = "default_ilanzou_root")]
        root_folder_id: String,
        // ---- 第 2 步新增 ----
        /// X-Forwarded-For（对齐 Go Addition.Ip），留空不发
        #[serde(default)]
        ip: String,
    },

}

fn default_alipan_type() -> String {
    "default".to_string()
}

fn default_platform() -> String {
    "web".to_string()
}

fn default_yun139_type() -> String {
    "personal_new".to_string()
}

fn default_webdav_root() -> String {
    "/".to_string()
}

fn default_onedrive_region() -> String {
    "global".to_string()
}

fn default_onedrive_root() -> String {
    "/".to_string()
}

fn default_s3_region() -> String { "us-east-1".to_string() }
fn default_gh_per_page() -> u32 { 30 }
fn default_true() -> bool { true }
fn default_123link_duration() -> i64 { 30 }
fn default_link_method() -> String { "download".to_string() }
fn default_s3_expire() -> u64 { 4 }
fn default_s3_root() -> String { "/".to_string() }
fn default_sftp_root() -> String { "/".to_string() }
fn default_ftp_root() -> String { "/".to_string() }
fn default_virtual_num_file() -> u32 { 5 }
fn default_bunny_region() -> String { "us-east-1".to_string() }
fn default_kodbox_root() -> String { "".to_string() }
fn default_cloudreve_root() -> String { "/".to_string() }
fn default_terabox_api() -> String { "official".to_string() }
fn default_ilanzou_site() -> String { "ilanzou".to_string() }
fn default_ilanzou_root() -> String { "0".to_string() }
// ---- 第 2 步新增默认值 ----
fn default_ali_open_api() -> String { "https://api.oplist.org/alicloud/renewapi".to_string() }
fn default_ali_remove_way() -> String { "trash".to_string() }
fn default_livp_format() -> String { "jpeg".to_string() }
fn default_callback_concurrency() -> usize { 1 }
fn default_upload_thread_3() -> u32 { 3 }
fn default_direct_link_valid_duration() -> i64 { 30 }
fn default_quark_order_by() -> String { "none".to_string() }
fn default_order_asc() -> String { "asc".to_string() }
fn default_tv_order_by() -> String { "updated_at".to_string() }
fn default_order_desc() -> String { "desc".to_string() }
fn default_115_page_size() -> i64 { 1000 }
fn default_115_limit_rate() -> f64 { 2.0 }
fn default_pan115_open_limit_rate() -> f64 { 1.0 }
fn default_pan115_open_page_size() -> i64 { 200 }
// ---- 第 2 步（part2）新增默认值 ----
fn default_onedrive_chunk_size() -> u64 { 5 }
fn default_virtual_num_folder() -> u32 { 30 }
fn default_virtual_max_file_size() -> u64 { 1_073_741_824 }
fn default_virtual_min_file_size() -> u64 { 1_048_576 }
fn default_order_name() -> String { "name".to_string() }
fn default_weiyun_upload_thread() -> u32 { 4 }
fn default_baidu_order_by() -> String { "name".to_string() }
fn default_baidu_order_direction() -> String { "asc".to_string() }
fn default_baidu_download_api() -> String { "official".to_string() }
fn default_baidu_api_address() -> String { "https://api.oplist.org/baiduyun/renewapi".to_string() }
fn default_baidu_crack_ua() -> String { "netdisk".to_string() }
fn default_baidu_upload_thread() -> u32 { 3 }
fn default_baidu_upload_slice_timeout() -> u64 { 60 }
fn default_baidu_upload_api() -> String { "https://d.pcs.baidu.com".to_string() }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Account {
    pub id: String,
    pub name: String,
    #[serde(flatten)]
    pub cred: Credential,
    #[serde(default = "default_root")]
    pub root_fid: String,
    /// 服务器代理开关：true = 所有下载经本服务中转；false = 直接 302 跳转真实链接
    #[serde(default)]
    pub server_proxy: bool,
    /// 启用开关：false = 在网盘列表中隐藏此存储；默认 true
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

fn default_enabled() -> bool {
    true
}

fn default_root() -> String {
    "0".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Config {
    pub accounts: Vec<Account>,
    /// 面板登录用户名（None/空 = 首次启动时初始化为 admin）
    #[serde(default)]
    pub web_user: Option<String>,
    /// 面板登录密码（None/空 = 首次启动时随机生成并打印到终端）
    #[serde(default)]
    pub web_pass: Option<String>,
    /// 流式代理的分段并发数（1-10，默认 4）。
    /// 网盘 CDN 常对单连接限速，多段并发可叠加带宽；0/None 表示默认 4。
    #[serde(default)]
    pub stream_segments: Option<u8>,
}

/// 文件条目（驱动无关的统一模型）
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Entry {
    pub fid: String,
    pub name: String,
    pub size: u64,
    pub is_dir: bool,
    /// 毫秒时间戳
    #[serde(default)]
    pub updated_at: Option<i64>,
    // 123pan 下载接口需要的额外字段
    #[serde(default)]
    pub etag: Option<String>,
    #[serde(default)]
    pub s3_key_flag: Option<String>,
    #[serde(default)]
    pub file_type: Option<i64>,
    /// 驱动私有扩展字段（下载时需要而 list 才能拿到的信息），
    /// 前端/兼容层需原样透传（如 115 pick_code、百度 fs_id、蓝奏云分享信息等）
    #[serde(default)]
    pub extra: Option<serde_json::Value>,
}

// ---------- 持久化（redb + AES-256-GCM） ----------

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use rand::RngCore;
use redb::{Database, TableDefinition};

/// 配置表：单行 "config"，value = nonce(12B) || AES-256-GCM 密文
const CONFIG_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("config");
const CONFIG_ROW: &str = "config";
/// 通用 KV 表（断点续传进度、ilanzou Token 等），value = nonce(12B) || 密文
const KV_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("kv");
const NONCE_LEN: usize = 12;
const KEY_LEN: usize = 32;
/// AES-GCM 认证标签长度
const TAG_LEN: usize = 16;

pub struct Store {
    db: Database,
    key: [u8; KEY_LEN],
    pub data: Mutex<Config>,
}

impl Store {
    /// 打开数据目录：数据库 openlist.redb、密钥文件 openlist.key（缺失则自动生成）
    /// 库中无数据且目录存在旧版 config.json 时自动导入一次
    ///
    /// 返回 `Err` 而非 panic：CLI 子命令在服务运行时需要给出可操作的提示。
    pub fn load(dir: &str) -> Result<Self, String> {
        let dir = PathBuf::from(dir.trim());
        if dir.as_os_str().is_empty() {
            return Err("数据目录不能为空".to_string());
        }
        if let Err(e) = std::fs::create_dir_all(&dir) {
            return Err(format!("无法创建数据目录 {}: {e}", dir.display()));
        }
        if detect_ephemeral(&dir) {
            eprintln!(
                "警告: 数据目录 {} 位于 tmpfs 等易失文件系统（OpenWrt 上 /var 即 /tmp），\n\
                 重启后账号与密码全部丢失，且每次启动都会重新生成随机密码。\n\
                 请改用持久目录，如 /etc/openlist-rs（详见 README「数据目录必须持久」）。",
                dir.display()
            );
        }
        let key = load_or_create_key(&dir)?;
        let db_path = dir.join("openlist.redb");
        // redb 独占加锁：服务运行期间再次打开同一数据库会失败
        let db = Database::create(&db_path).map_err(|e| match e {
            redb::DatabaseError::DatabaseAlreadyOpen => format!(
                "{} 正被运行中的 openlist-rs 占用，请先停止服务再执行本命令：\n\
                 \x20 service openlist-rs stop\n\
                 执行完再启动：service openlist-rs start",
                db_path.display()
            ),
            other => format!("无法打开数据库 {}: {other}", db_path.display()),
        })?;

        let raw: Option<Vec<u8>> = (|| {
            let txn = db.begin_read().ok()?;
            let table = txn.open_table(CONFIG_TABLE).ok()?;
            table.get(CONFIG_ROW).ok()?.map(|v| v.value().to_vec())
        })();

        let data = match raw {
            Some(blob) => decrypt(&key, &blob)
                .and_then(|plain| {
                    serde_json::from_slice::<Config>(&plain)
                        .map_err(|e| format!("JSON 解析失败: {e}"))
                })
                .map_err(|e| {
                    format!(
                        "数据库读取失败（{e}）：密钥文件可能与数据库不匹配，或数据已损坏: {}",
                        db_path.display()
                    )
                })?,
            None => import_legacy(&dir).unwrap_or_default(),
        };

        Ok(Store {
            db,
            key,
            data: Mutex::new(data),
        })
    }

    pub fn save(&self, cfg: &Config) -> std::io::Result<()> {
        let plain = serde_json::to_vec(cfg)?;
        let blob = encrypt(&self.key, &plain).map_err(io_err)?;
        let txn = self.db.begin_write().map_err(io_err)?;
        {
            let mut table = txn.open_table(CONFIG_TABLE).map_err(io_err)?;
            table
                .insert(CONFIG_ROW, blob.as_slice())
                .map_err(io_err)?;
        }
        txn.commit().map_err(io_err)?;
        Ok(())
    }

    /// 驱动回写 cookie / token
    pub fn update_credential(&self, id: &str, f: impl FnOnce(&mut Credential)) {
        let mut data = self.data.lock().unwrap();
        if let Some(acc) = data.accounts.iter_mut().find(|a| a.id == id) {
            f(&mut acc.cred);
            let _ = self.save(&data);
        }
    }

    /// 更新流式代理分段并发数（1-10），加密持久化到数据库
    pub fn update_stream_segments(&self, value: u8) -> std::io::Result<()> {
        let mut data = self.data.lock().unwrap();
        data.stream_segments = Some(value.clamp(1, 10));
        self.save(&data)
    }

    /// 更新面板登录账号/密码（None 表示保持该项不变），加密持久化到数据库
    pub fn update_web_auth(&self, user: Option<String>, pass: Option<String>) -> std::io::Result<()> {
        let mut data = self.data.lock().unwrap();
        if user.is_some() {
            data.web_user = user;
        }
        if pass.is_some() {
            data.web_pass = pass;
        }
        self.save(&data)
    }

    // ---------- 通用 KV（进度持久化 / Token 持久化，AES 加密落盘） ----------

    /// 读取 KV；不存在返回 None
    pub fn kv_get(&self, key: &str) -> Option<String> {
        let raw: Option<Vec<u8>> = (|| {
            let txn = self.db.begin_read().ok()?;
            let table = txn.open_table(KV_TABLE).ok()?;
            table.get(key).ok()?.map(|v| v.value().to_vec())
        })();
        let blob = raw?;
        decrypt(&self.key, &blob).ok().and_then(|plain| String::from_utf8(plain).ok())
    }

    /// 写入 KV（加密），失败静默返回（进度持久化不阻塞上传）
    pub fn kv_set(&self, key: &str, value: &str) {
        let Ok(blob) = encrypt(&self.key, value.as_bytes()) else {
            return;
        };
        if let Ok(txn) = self.db.begin_write() {
            {
                if let Ok(mut table) = txn.open_table(KV_TABLE) {
                    let _ = table.insert(key, blob.as_slice());
                }
            }
            let _ = txn.commit();
        }
    }

}

fn io_err<E: std::fmt::Display>(e: E) -> std::io::Error {
    std::io::Error::other(e.to_string())
}

/// 数据目录是否位于易失文件系统（重启后内容全部丢失）。
///
/// OpenWrt / ImmortalWrt 上 `/var` 是指向 `/tmp` 的符号链接，因此必须先解析
/// 真实路径再比对挂载表；落在 tmpfs / ramfs 上即视为易失。
fn detect_ephemeral(path: &Path) -> bool {
    let Ok(mounts) = std::fs::read_to_string("/proc/mounts") else {
        // 非 Linux 或读不到挂载表：按持久处理，避免误报
        return false;
    };
    let target = path
        .canonicalize()
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned();
    ephemeral_for_mounts(&mounts, &target)
}

/// 按挂载表判断路径是否易失；挂载表中没有覆盖该路径的条目时按持久处理。
///
/// 取**最长匹配**的挂载点决定文件系统类型：嵌套挂载时更具体的挂载点才是真正
/// 存放数据的那个。例如无盘启动下 `tmpfs /` 覆盖一切，但 `/overlay` 是真实 flash，
/// 位于 `/overlay` 之下的目录必须判定为持久。
fn ephemeral_for_mounts(mounts: &str, target: &str) -> bool {
    let mut best: Option<(usize, &str)> = None;
    for line in mounts.lines() {
        let mut it = line.split_whitespace();
        let (Some(_dev), Some(mount), Some(fstype)) = (it.next(), it.next(), it.next()) else {
            continue;
        };
        let covered = mount == "/"
            || target == mount
            || target
                .strip_prefix(mount)
                .is_some_and(|rest| rest.starts_with('/'));
        if covered && best.map(|(len, _)| mount.len() > len).unwrap_or(true) {
            best = Some((mount.len(), fstype));
        }
    }
    best.is_some_and(|(_, fstype)| matches!(fstype, "tmpfs" | "ramfs"))
}

fn encrypt(key: &[u8; KEY_LEN], plain: &[u8]) -> Result<Vec<u8>, String> {
    let cipher = Aes256Gcm::new(key.into());
    let mut nonce = [0u8; NONCE_LEN];
    rand::thread_rng().fill_bytes(&mut nonce);
    let ct = cipher
        .encrypt(Nonce::from_slice(&nonce), plain)
        .map_err(|_| "加密失败".to_string())?;
    let mut blob = nonce.to_vec();
    blob.extend_from_slice(&ct);
    Ok(blob)
}

fn decrypt(key: &[u8; KEY_LEN], blob: &[u8]) -> Result<Vec<u8>, String> {
    if blob.len() < NONCE_LEN + TAG_LEN {
        return Err("数据长度不足".into());
    }
    let (nonce, ct) = blob.split_at(NONCE_LEN);
    let cipher = Aes256Gcm::new(key.into());
    cipher
        .decrypt(Nonce::from_slice(nonce), ct)
        .map_err(|_| "解密失败".to_string())
}

/// 读取 openlist.key；不存在则生成随机 32 字节密钥并写回（Unix 下权限 0600）
fn load_or_create_key(dir: &Path) -> Result<[u8; KEY_LEN], String> {
    let path = dir.join("openlist.key");
    if path.exists() {
        let s = std::fs::read_to_string(&path)
            .map_err(|e| format!("无法读取密钥文件 {}: {e}", path.display()))?;
        let bytes = hex::decode(s.trim())
            .map_err(|e| format!("密钥文件 {} 不是合法 hex: {e}", path.display()))?;
        bytes
            .try_into()
            .map_err(|_| format!("密钥文件 {} 长度错误（需 64 位 hex 字符）", path.display()))
    } else {
        let mut key = [0u8; KEY_LEN];
        rand::thread_rng().fill_bytes(&mut key);
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts
            .open(&path)
            .map_err(|e| format!("无法创建密钥文件 {}: {e}", path.display()))?;
        use std::io::Write;
        f.write_all(hex::encode(key).as_bytes())
            .map_err(|e| format!("无法写入密钥文件 {}: {e}", path.display()))?;
        println!("已生成加密密钥文件: {}", path.display());
        Ok(key)
    }
}

/// 导入旧版 config.json（升级后首次运行触发）；原文件保留，确认无误后可手动删除
fn import_legacy(dir: &Path) -> Option<Config> {
    let path = dir.join("config.json");
    let bytes = std::fs::read(&path).ok()?;
    match serde_json::from_slice::<Config>(&bytes) {
        Ok(cfg) => {
            println!(
                "已从旧版 config.json 导入 {} 个账号；原文件保留在 {}，确认无误后可手动删除",
                cfg.accounts.len(),
                path.display()
            );
            Some(cfg)
        }
        Err(e) => {
            eprintln!("旧版 config.json 解析失败，已忽略: {e}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ephemeral_for_mounts;

    /// 取自 ImmortalWrt（UBI + overlayfs）的真实挂载表
    const OPENWRT_MOUNTS: &str = "\
tmpfs /tmp tmpfs rw,nosuid,noatime 0 0
/dev/ubi0_2 /overlay ubifs rw,noatime 0 0
overlayfs:/overlay / overlay rw,noatime 0 0
tmpfs /dev tmpfs rw,nosuid 0 0
devpts /dev/pts devpts rw,nosuid 0 0
/dev/sda1 /mnt/sdb1 exfat rw,relatime 0 0
";

    /// 无盘启动：根就是 tmpfs，只有 /overlay 落到真实 flash
    const TMPFS_ROOT_MOUNTS: &str = "tmpfs / tmpfs rw 0 0\n/dev/ubi0_2 /overlay ubifs rw 0 0";

    #[test]
    fn openwrt_tmpfs_dir_is_ephemeral_and_etc_is_not() {
        // 旧默认值 /var/lib/openlist-rs：/var 是 /tmp 的符号链接，解析后命中 tmpfs
        assert!(ephemeral_for_mounts(OPENWRT_MOUNTS, "/tmp/lib/openlist-rs"));
        // 新默认值 /etc/openlist-rs：最长覆盖挂载点是 / overlay（ubifs），持久
        assert!(!ephemeral_for_mounts(OPENWRT_MOUNTS, "/etc/openlist-rs"));
        // USB 挂载同样持久
        assert!(!ephemeral_for_mounts(OPENWRT_MOUNTS, "/mnt/sdb1/openlist-rs"));
    }

    #[test]
    fn longest_matching_mount_decides_type() {
        // /dev 是 tmpfs，但更长的 /dev/pts 是 devpts：必须取最长匹配
        assert!(!ephemeral_for_mounts(OPENWRT_MOUNTS, "/dev/pts"));
        assert!(ephemeral_for_mounts(OPENWRT_MOUNTS, "/dev/shm"));
        // 前缀匹配要落在路径分隔符上，/tmpx 不属于 /tmp
        assert!(!ephemeral_for_mounts(OPENWRT_MOUNTS, "/tmpx/data"));
    }

    #[test]
    fn tmpfs_root_is_ephemeral_but_real_mount_is_not() {
        assert!(ephemeral_for_mounts(TMPFS_ROOT_MOUNTS, "/etc/openlist-rs"));
        assert!(!ephemeral_for_mounts(TMPFS_ROOT_MOUNTS, "/overlay/upper/etc"));
    }
}
