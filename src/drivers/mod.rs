pub mod aliyundrive_open;
pub mod baidu_netdisk;
pub mod google_drive;
pub mod lanzou;
pub mod local;
pub mod onedrive;
pub mod pan115;
pub mod pan123;
pub mod pan139;
pub mod pan189;
pub mod cloud189_qr;
pub mod pc_session;
pub mod quark;
pub mod share123;
pub mod thunder;
pub mod webdav;
pub mod weiyun;
pub mod s3;
pub mod sftp;
pub mod ftp;
pub mod smb;
pub mod alist_v3;
pub mod github_releases;
pub mod pikpak;
pub mod onedrive_share;
pub mod dropbox;
pub mod google_photo;
pub mod pan115_open;
pub mod pan115_share;
pub mod pan123_open;
pub mod link123;
pub mod aliyundrive;
pub mod aliyundrive_share;
pub mod quark_open;
pub mod quark_uc_tv;
pub mod pikpak_share;
pub mod onedrive_app;
pub mod openlist_share;
pub mod virtual_driver;
pub mod yandex_disk;
pub mod seafile;
pub mod kodbox;
pub mod cloudreve_v4;
pub mod terabox;
pub mod ilanzou;
pub mod upload;

use crate::config::{Credential, Entry, Store};
use futures_util::StreamExt;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::io::AsyncRead;

/// 直链信息：url + 抓取该直链所需请求头 + 是否需要代理
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct DownloadInfo {
    pub url: String,
    pub headers: Vec<(String, String)>,
    /// true = 浏览器无法直接访问（需要带 Cookie 等头），必须走后端 /api/stream
    pub proxy: bool,
    /// 本机存储专用：非空时后端直接从磁盘流式读取（url 不使用）
    #[serde(skip)]
    pub local_path: Option<String>,
    /// 文件大小（0 = 未知）：proxy 流响应带 Content-Length 用
    pub size: u64,
    /// 直链有效期（秒），0 = 未知
    pub expire: u64,
    /// 该直链是否允许 302 重定向给浏览器
    pub allow_302: bool,
}

/// 上传输入：文件名 + 大小 + 内容流（对齐 Go 版 stream.FileStream 的最小集）
pub struct PutInput {
    pub name: String,
    pub size: u64,
    /// 上传内容流（/api/fs/put 原始 body 或 /api/fs/form 解出的文件流）
    pub reader: Pin<Box<dyn AsyncRead + Send>>,
    /// 文件 md5（可选，秒传用；当前仅 API 层透传，驱动按需消费）
    #[allow(dead_code)]
    pub md5: Option<String>,
    /// 文件 sha1（可选，秒传用）
    pub sha1: Option<String>,
    /// 文件 sha256（可选；当前仅 API 层透传，驱动按需消费）
    #[allow(dead_code)]
    pub sha256: Option<String>,
    /// 修改时间（unix 秒，可选，保留原文件时间）
    pub mod_time: Option<i64>,
}

impl PutInput {
    /// 不带哈希/时间信息的普通上传输入
    pub fn new(
        name: String,
        size: u64,
        reader: Pin<Box<dyn AsyncRead + Send>>,
    ) -> Self {
        PutInput {
            name,
            size,
            reader,
            md5: None,
            sha1: None,
            sha256: None,
            mod_time: None,
        }
    }
}

/// 包装 reader，把已读字节数累加到 progress（上传进度上报）
pub struct ProgressReader<R> {
    inner: R,
    progress: Arc<AtomicU64>,
}

impl<R> ProgressReader<R> {
    pub fn new(inner: R, progress: Arc<AtomicU64>) -> Self {
        ProgressReader { inner, progress }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for ProgressReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let _ = Pin::new(&mut self.inner).poll_read(cx, buf)?;
        let after = buf.filled().len();
        if after > before {
            self.progress
                .fetch_add((after - before) as u64, Ordering::Relaxed);
        }
        std::task::Poll::Ready(Ok(()))
    }
}

pub enum Driver {
    Quark(quark::QuarkOrUC),
    QuarkUC(quark::QuarkOrUC),
    Pan123(pan123::Pan123),
    AliyundriveOpen(aliyundrive_open::AliyundriveOpen),
    BaiduNetdisk(baidu_netdisk::BaiduNetdisk),
    Pan115(pan115::Pan115),
    Thunder(thunder::Thunder),
    Lanzou(lanzou::Lanzou),
    Yun139(pan139::Yun139),
    Cloud189(pan189::Cloud189),
    Local(local::Local),
    Webdav(webdav::Webdav),
    Pan123Share(share123::Pan123Share),
    Weiyun(weiyun::Weiyun),
    Onedrive(onedrive::Onedrive),
    GoogleDrive(google_drive::GoogleDrive),
    S3(s3::S3),
    Sftp(sftp::Sftp),
    Ftp(ftp::Ftp),
    Smb(smb::Smb),
    AlistV3(alist_v3::AlistV3),
    GithubReleases(github_releases::GithubReleases),
    PikPak(pikpak::PikPak),
    OnedriveShare(onedrive_share::OnedriveShare),
    Dropbox(dropbox::Dropbox),
    GooglePhoto(google_photo::GooglePhoto),
    Pan115Open(pan115_open::Pan115Open),
    Pan115Share(pan115_share::Pan115Share),
    Pan123Open(pan123_open::Pan123Open),
    Pan123Link(link123::Pan123Link),
    Aliyundrive(aliyundrive::Aliyundrive),
    AliyundriveShare(aliyundrive_share::AliyundriveShare),
    QuarkOpen(quark_open::QuarkOpen),
    QuarkTv(quark_uc_tv::QuarkUcTv),
    UcTv(quark_uc_tv::QuarkUcTv),
    PikPakShare(pikpak_share::PikPakShare),
    OnedriveApp(onedrive_app::OnedriveApp),
    Openlist(alist_v3::AlistV3),
    OpenlistShare(openlist_share::OpenlistShare),
    Virtual(virtual_driver::Virtual),
    Bunny(s3::S3),
    YandexDisk(yandex_disk::YandexDisk),
    Seafile(seafile::Seafile),
    Kodbox(kodbox::Kodbox),
    CloudreveV4(cloudreve_v4::CloudreveV4),
    Terabox(terabox::Terabox),
    Ilanzou(ilanzou::Ilanzou),
}


impl Driver {
    /// 由账号构建驱动实例并验证凭据
    pub async fn new(id: &str, cred: &Credential, store: Arc<Store>) -> Result<Self, String> {
        let d = match cred {
            Credential::Quark {
                cookie,
                order_by,
                order_direction,
                use_transcoding_address,
                only_list_video_file,
            } => Driver::Quark(
                quark::QuarkOrUC::new(id, cookie.clone(), store).with_options(quark::QuarkOptions {
                    order_by: order_by.clone(),
                    order_direction: order_direction.clone(),
                    use_transcoding_address: *use_transcoding_address,
                    only_list_video_file: *only_list_video_file,
                }),
            ),
            Credential::QuarkUC {
                cookie,
                order_by,
                order_direction,
                use_transcoding_address,
                only_list_video_file,
            } => Driver::QuarkUC(
                quark::QuarkOrUC::new_uc(id, cookie.clone(), store).with_options(quark::QuarkOptions {
                    order_by: order_by.clone(),
                    order_direction: order_direction.clone(),
                    use_transcoding_address: *use_transcoding_address,
                    only_list_video_file: *only_list_video_file,
                }),
            ),
            Credential::Pan123 {
                username,
                password,
                access_token,
                platform,
            } => Driver::Pan123(pan123::Pan123::new(
                id,
                username.clone(),
                password.clone(),
                access_token.clone(),
                platform.clone(),
                store,
            )),
            Credential::AliyundriveOpen {
                refresh_token,
                access_token,
                alipan_type,
                drive_type,
                root_folder_id,
                order_by,
                order_direction,
                use_online_api,
                api_url_address,
                client_id,
                client_secret,
                remove_way,
                rapid_upload,
                internal_upload,
                livp_download_format,
                callback_concurrency,
            } => Driver::AliyundriveOpen(
                aliyundrive_open::AliyundriveOpen::new(
                    id,
                    refresh_token.clone(),
                    access_token.clone(),
                    alipan_type.clone(),
                    store,
                )
                .with_options(aliyundrive_open::AliyundriveOpenOptions {
                    drive_type: drive_type.clone(),
                    root_folder_id: root_folder_id.clone(),
                    order_by: order_by.clone(),
                    order_direction: order_direction.clone(),
                    use_online_api: *use_online_api,
                    api_url_address: api_url_address.clone(),
                    client_id: client_id.clone(),
                    client_secret: client_secret.clone(),
                    remove_way: remove_way.clone(),
                    rapid_upload: *rapid_upload,
                    internal_upload: *internal_upload,
                    livp_download_format: livp_download_format.clone(),
                    callback_concurrency: *callback_concurrency,
                }),
            ),
            Credential::BaiduNetdisk {
                refresh_token,
                access_token,
                order_by,
                order_direction,
                download_api,
                use_online_api,
                api_address,
                client_id,
                client_secret,
                custom_crack_ua,
                upload_thread,
                upload_slice_timeout,
                upload_api,
                use_dynamic_upload_api,
                custom_upload_part_size,
                low_bandwith_upload_mode,
                only_list_video_file,
            } => Driver::BaiduNetdisk(
                baidu_netdisk::BaiduNetdisk::new(id, refresh_token.clone(), access_token.clone(), store)
                    .with_options(baidu_netdisk::BaiduNetdiskOptions {
                        order_by: order_by.clone(),
                        order_direction: order_direction.clone(),
                        download_api: download_api.clone(),
                        use_online_api: *use_online_api,
                        api_address: api_address.clone(),
                        client_id: client_id.clone(),
                        client_secret: client_secret.clone(),
                        custom_crack_ua: custom_crack_ua.clone(),
                        upload_thread: *upload_thread,
                        upload_slice_timeout: *upload_slice_timeout,
                        upload_api: upload_api.clone(),
                        use_dynamic_upload_api: *use_dynamic_upload_api,
                        custom_upload_part_size: *custom_upload_part_size,
                        low_bandwith_upload_mode: *low_bandwith_upload_mode,
                        only_list_video_file: *only_list_video_file,
                    }),
            ),
            Credential::Pan115 {
                cookie,
                page_size,
                limit_rate,
                user_agent,
            } => Driver::Pan115(pan115::Pan115::new(cookie.clone()).with_options(
                pan115::Pan115Options {
                    page_size: *page_size,
                    limit_rate: *limit_rate,
                    user_agent: user_agent.clone(),
                },
            )),
            Credential::Thunder {
                username,
                password,
                refresh_token,
                captcha_token,
                device_id,
            } => Driver::Thunder(thunder::Thunder::new(
                id,
                username.clone(),
                password.clone(),
                refresh_token.clone(),
                captcha_token.clone(),
                device_id.clone(),
                store,
            )),
            Credential::Lanzou { cookie, account, password } => Driver::Lanzou(lanzou::Lanzou::new(
                cookie.clone(),
                account.clone(),
                password.clone(),
            )),
            Credential::Yun139 {
                authorization,
                drive_type,
            } => Driver::Yun139(pan139::Yun139::new(
                id,
                authorization.clone(),
                drive_type.clone(),
                store,
            )),
            Credential::Cloud189 { username, password, access_token, refresh_token, qr_redirect_url, cookie } => {
                Driver::Cloud189(pan189::Cloud189::new(
                    username.clone(),
                    password.clone(),
                    access_token.clone(),
                    refresh_token.clone(),
                    qr_redirect_url.clone(),
                ).with_cookie(cookie))
            }
            Credential::Local {
                root_path,
                recycle_bin_path,
                show_hidden,
                mkdir_perm,
            } => Driver::Local(local::Local::new(root_path.clone()).with_options(
                local::LocalOptions {
                    recycle_bin_path: recycle_bin_path.clone(),
                    show_hidden: *show_hidden,
                    mkdir_perm: mkdir_perm.clone(),
                },
            )),
            Credential::Webdav {
                url,
                username,
                password,
                root_path,
                skip_tls_verify,
            } => Driver::Webdav(webdav::Webdav::new(
                url.clone(),
                username.clone(),
                password.clone(),
                root_path.clone(),
                *skip_tls_verify,
            )),
            Credential::Pan123Share {
                share_key,
                share_pwd,
                access_token,
            } => Driver::Pan123Share(share123::Pan123Share::new(
                share_key.clone(),
                share_pwd.clone(),
                access_token.clone(),
            )),
            Credential::Weiyun {
                cookies,
                root_folder_id,
                order_by,
                order_direction,
                upload_thread,
            } => Driver::Weiyun(
                weiyun::Weiyun::new(cookies.clone(), root_folder_id.clone())
                    .with_store(id, store.clone())
                    .with_options(weiyun::WeiyunOptions {
                        order_by: order_by.clone(),
                        order_direction: order_direction.clone(),
                        upload_thread: *upload_thread,
                    }),
            ),
            Credential::Onedrive {
                region,
                is_sharepoint,
                site_id,
                root_path,
                refresh_token,
                access_token,
                use_online_api,
                api_address,
                client_id,
                client_secret,
                redirect_uri,
                chunk_size,
                custom_host,
            } => Driver::Onedrive(
                onedrive::Onedrive::new(
                    id,
                    onedrive::OnedriveConfig {
                        region: region.clone(),
                        is_sharepoint: *is_sharepoint,
                        site_id: site_id.clone(),
                        root_path: root_path.clone(),
                        refresh_token: refresh_token.clone(),
                        access_token: access_token.clone(),
                    },
                    store,
                )
                .with_options(onedrive::OnedriveOptions {
                    use_online_api: *use_online_api,
                    api_address: api_address.clone(),
                    client_id: client_id.clone(),
                    client_secret: client_secret.clone(),
                    redirect_uri: redirect_uri.clone(),
                    chunk_size: *chunk_size,
                    custom_host: custom_host.clone(),
                }),
            ),
            Credential::GoogleDrive {
                refresh_token,
                access_token,
                root_folder_id,
            } => Driver::GoogleDrive(google_drive::GoogleDrive::new(
                id,
                refresh_token.clone(),
                access_token.clone(),
                root_folder_id.clone(),
                store,
            )),
            Credential::S3 {
                bucket,
                endpoint,
                region,
                access_key_id,
                secret_access_key,
                session_token,
                custom_host,
                force_path_style,
                sign_url_expire,
                root_path,
            } => Driver::S3(s3::S3::new(
                bucket.clone(),
                endpoint.clone(),
                region.clone(),
                access_key_id.clone(),
                secret_access_key.clone(),
                session_token.clone(),
                custom_host.clone(),
                *force_path_style,
                *sign_url_expire,
                root_path.clone(),
            )),
            Credential::Sftp {
                address,
                username,
                password,
                private_key,
                passphrase,
                root_path,
                ignore_symlink_error,
            } => Driver::Sftp(sftp::Sftp::new(
                address.clone(),
                username.clone(),
                password.clone(),
                private_key.clone(),
                passphrase.clone(),
                root_path.clone(),
                *ignore_symlink_error,
            )),
            Credential::Ftp {
                address,
                username,
                password,
                encoding,
                root_path,
                cwd_list,
            } => Driver::Ftp(ftp::Ftp::new(
                address.clone(),
                username.clone(),
                password.clone(),
                encoding.clone(),
                root_path.clone(),
                *cwd_list,
            )),
            Credential::Smb {
                address,
                username,
                password,
                share_name,
                root_path,
            } => Driver::Smb(smb::Smb::new(
                address.clone(),
                username.clone(),
                password.clone(),
                share_name.clone(),
                root_path.clone(),
            )),
            Credential::AlistV3 {
                url,
                meta_password,
                username,
                password,
                token,
                pass_ip_to_upstream,
                pass_ua_to_upstream,
                pass_refresh_flag_to_upstream,
                forward_archive_requests,
            } => Driver::AlistV3(
                alist_v3::AlistV3::new(
                    url.clone(),
                    meta_password.clone(),
                    username.clone(),
                    password.clone(),
                    token.clone(),
                )
                .with_options(alist_v3::AlistV3Options {
                    pass_ip_to_upstream: *pass_ip_to_upstream,
                    pass_ua_to_upstream: *pass_ua_to_upstream,
                    pass_refresh_flag_to_upstream: *pass_refresh_flag_to_upstream,
                    forward_archive_requests: *forward_archive_requests,
                })
                .with_store(id, store.clone()),
            ),
            Credential::GithubReleases {
                repo_structure,
                token,
                show_all_version,
                show_source_code,
                gh_proxy,
                per_page,
                max_page,
                show_readme,
            } => Driver::GithubReleases(
                github_releases::GithubReleases::new(
                    repo_structure.clone(),
                    token.clone(),
                    *show_all_version,
                    *show_source_code,
                    gh_proxy.clone(),
                    *per_page,
                    *max_page,
                )
                .with_options(github_releases::GithubReleasesOptions {
                    show_readme: *show_readme,
                }),
            ),
            Credential::PikPak {
                username,
                password,
                refresh_token,
                access_token,
                device_id,
                platform,
                root_folder_id,
                captcha_token,
                disable_media_link,
                skip_verification,
            } => Driver::PikPak(
                pikpak::PikPak::new(
                    id,
                    username.clone(),
                    password.clone(),
                    refresh_token.clone(),
                    access_token.clone(),
                    device_id.clone(),
                    store.clone(),
                )
                .with_options(pikpak::PikPakOptions {
                    platform: platform.clone(),
                    root_folder_id: root_folder_id.clone(),
                    captcha_token: captcha_token.clone(),
                    disable_media_link: *disable_media_link,
                    skip_verification: *skip_verification,
                }),
            ),
            Credential::OnedriveShare { url, password } => Driver::OnedriveShare(
                onedrive_share::OnedriveShare::new(url.clone(), password.clone()),
            ),
            Credential::Dropbox {
                refresh_token,
                access_token,
                root_path,
                use_online_api,
                client_id,
                client_secret,
            } => Driver::Dropbox(dropbox::Dropbox::new(
                id,
                refresh_token.clone(),
                access_token.clone(),
                root_path.clone(),
                *use_online_api,
                client_id.clone(),
                client_secret.clone(),
                store.clone(),
            )),
            Credential::GooglePhoto {
                refresh_token,
                access_token,
                client_id,
                client_secret,
            } => Driver::GooglePhoto(google_photo::GooglePhoto::new(
                id,
                refresh_token.clone(),
                access_token.clone(),
                client_id.clone(),
                client_secret.clone(),
                store.clone(),
            )),
            Credential::Pan115Open {
                access_token,
                refresh_token,
                order_by,
                order_direction,
                limit_rate,
                page_size,
                user_agent,
            } => Driver::Pan115Open(
                pan115_open::Pan115Open::new(
                    id,
                    access_token.clone(),
                    refresh_token.clone(),
                    store.clone(),
                )
                .with_options(pan115_open::Pan115OpenOptions {
                    order_by: order_by.clone(),
                    order_direction: order_direction.clone(),
                    limit_rate: *limit_rate,
                    page_size: *page_size,
                    user_agent: user_agent.clone(),
                }),
            ),
            Credential::Pan115Share {
                cookie,
                share_code,
                receive_code,
                page_size,
                limit_rate,
                user_agent,
            } => Driver::Pan115Share(
                pan115_share::Pan115Share::new(
                    cookie.clone(),
                    share_code.clone(),
                    receive_code.clone(),
                )
                .with_options(pan115_share::Pan115ShareOptions {
                    page_size: *page_size,
                    limit_rate: *limit_rate,
                    user_agent: user_agent.clone(),
                }),
            ),
            Credential::Pan123Open {
                client_id,
                client_secret,
                refresh_token,
                access_token,
                use_online_api,
                api_address,
                upload_thread,
                direct_link,
                direct_link_private_key,
                direct_link_valid_duration,
            } => Driver::Pan123Open(
                pan123_open::Pan123Open::new(
                    id,
                    client_id.clone(),
                    client_secret.clone(),
                    refresh_token.clone(),
                    access_token.clone(),
                    *use_online_api,
                    api_address.clone(),
                    store.clone(),
                )
                .with_options(pan123_open::Pan123OpenOptions {
                    upload_thread: *upload_thread,
                    direct_link: *direct_link,
                    direct_link_private_key: direct_link_private_key.clone(),
                    direct_link_valid_duration: *direct_link_valid_duration,
                }),
            ),
            Credential::Pan123Link {
                origin_urls,
                private_key,
                uid,
                valid_duration,
            } => Driver::Pan123Link(link123::Pan123Link::new(
                origin_urls.clone(),
                private_key.clone(),
                *uid,
                *valid_duration,
            )?),
            Credential::Aliyundrive {
                refresh_token,
                access_token,
            } => Driver::Aliyundrive(aliyundrive::Aliyundrive::new(
                id,
                refresh_token.clone(),
                access_token.clone(),
                store.clone(),
            )),
            Credential::AliyundriveShare {
                refresh_token,
                share_id,
                share_pwd,
                root_folder_id,
                order_by,
                order_direction,
                ..
            } => Driver::AliyundriveShare(
                aliyundrive_share::AliyundriveShare::new(
                    id,
                    refresh_token.clone(),
                    share_id.clone(),
                    share_pwd.clone(),
                    store.clone(),
                )
                .with_options(aliyundrive_share::AliyundriveShareOptions {
                    root_folder_id: root_folder_id.clone(),
                    order_by: order_by.clone(),
                    order_direction: order_direction.clone(),
                }),
            ),
            Credential::QuarkOpen {
                refresh_token,
                access_token,
                app_id,
                sign_key,
                use_online_api,
                api_address,
            } => Driver::QuarkOpen(quark_open::QuarkOpen::new(
                id,
                refresh_token.clone(),
                access_token.clone(),
                app_id.clone(),
                sign_key.clone(),
                *use_online_api,
                api_address.clone(),
                store.clone(),
            )),
            Credential::QuarkTv {
                refresh_token,
                access_token,
                device_id,
                link_method,
                order_by,
                order_direction,
            } => Driver::QuarkTv(
                quark_uc_tv::QuarkUcTv::new_quark_tv(
                    id,
                    refresh_token.clone(),
                    access_token.clone(),
                    device_id.clone(),
                    link_method.clone(),
                    store.clone(),
                )
                .with_options(quark_uc_tv::QuarkTvOptions {
                    order_by: order_by.clone(),
                    order_direction: order_direction.clone(),
                }),
            ),
            Credential::UcTv {
                refresh_token,
                access_token,
                device_id,
                link_method,
                order_by,
                order_direction,
            } => Driver::UcTv(
                quark_uc_tv::QuarkUcTv::new_uc_tv(
                    id,
                    refresh_token.clone(),
                    access_token.clone(),
                    device_id.clone(),
                    link_method.clone(),
                    store.clone(),
                )
                .with_options(quark_uc_tv::QuarkTvOptions {
                    order_by: order_by.clone(),
                    order_direction: order_direction.clone(),
                }),
            ),
            Credential::PikPakShare {
                share_id,
                share_pwd,
                platform,
                device_id,
                use_transcoding_address,
                root_folder_id,
            } => Driver::PikPakShare(
                pikpak_share::PikPakShare::new(
                    share_id.clone(),
                    share_pwd.clone(),
                    platform.clone(),
                    device_id.clone(),
                    *use_transcoding_address,
                )
                .with_store(id, store.clone())
                .with_root_id(root_folder_id.clone()),
            ),
            Credential::OnedriveApp {
                region,
                client_id,
                client_secret,
                tenant_id,
                email,
                custom_host,
                root_path,
                is_sharepoint,
                site_id,
                chunk_size,
            } => Driver::OnedriveApp(
                onedrive_app::OnedriveApp::new(
                    region.clone(),
                    client_id.clone(),
                    client_secret.clone(),
                    tenant_id.clone(),
                    email.clone(),
                    custom_host.clone(),
                    root_path.clone(),
                )
                .with_options(onedrive_app::OnedriveAppOptions {
                    is_sharepoint: *is_sharepoint,
                    site_id: site_id.clone(),
                    chunk_size: *chunk_size,
                }),
            ),
            // OpenList 与 AList V3 协议同源（/api/fs/*），直接复用 AlistV3 实现
            Credential::Openlist {
                url,
                meta_password,
                username,
                password,
                token,
                pass_ip_to_upstream,
                pass_ua_to_upstream,
                pass_refresh_flag_to_upstream,
                forward_archive_requests,
            } => Driver::Openlist(
                alist_v3::AlistV3::new(
                    url.clone(),
                    meta_password.clone(),
                    username.clone(),
                    password.clone(),
                    token.clone(),
                )
                .with_options(alist_v3::AlistV3Options {
                    pass_ip_to_upstream: *pass_ip_to_upstream,
                    pass_ua_to_upstream: *pass_ua_to_upstream,
                    pass_refresh_flag_to_upstream: *pass_refresh_flag_to_upstream,
                    forward_archive_requests: *forward_archive_requests,
                })
                .with_store(id, store.clone()),
            ),
            Credential::OpenlistShare {
                url,
                share_id,
                share_pwd,
            } => Driver::OpenlistShare(openlist_share::OpenlistShare::new(
                url.clone(),
                share_id.clone(),
                share_pwd.clone(),
            )),
            Credential::Virtual {
                num_file,
                num_folder,
                max_file_size,
                min_file_size,
            } => Driver::Virtual(
                virtual_driver::Virtual::new(*num_file, *num_folder).with_options(
                    virtual_driver::VirtualOptions {
                        max_file_size: *max_file_size,
                        min_file_size: *min_file_size,
                    },
                ),
            ),
            // BunnyCDN 走 S3 兼容协议，默认端点 https://s3.bunnycdn.com
            Credential::Bunny {
                bucket,
                endpoint,
                region,
                access_key_id,
                secret_access_key,
                root_path,
            } => Driver::Bunny(s3::S3::new(
                bucket.clone(),
                if endpoint.is_empty() {
                    "https://s3.bunnycdn.com".to_string()
                } else {
                    endpoint.clone()
                },
                region.clone(),
                access_key_id.clone(),
                secret_access_key.clone(),
                String::new(),
                String::new(),
                false,
                4,
                root_path.clone(),
            )),
            Credential::YandexDisk {
                refresh_token,
                access_token,
                use_online_api,
                api_address,
                client_id,
                client_secret,
                root_path,
            } => Driver::YandexDisk(yandex_disk::YandexDisk::new(
                id,
                refresh_token.clone(),
                access_token.clone(),
                *use_online_api,
                api_address.clone(),
                client_id.clone(),
                client_secret.clone(),
                root_path.clone(),
                store.clone(),
            )),
            Credential::Seafile {
                address,
                username,
                password,
                token,
                repo_id,
                repo_pwd,
                root_path,
            } => Driver::Seafile(seafile::Seafile::new(
                id,
                address.clone(),
                username.clone(),
                password.clone(),
                token.clone(),
                repo_id.clone(),
                repo_pwd.clone(),
                root_path.clone(),
                store.clone(),
            )),
            Credential::Kodbox {
                address,
                username,
                password,
                root_path,
            } => Driver::Kodbox(kodbox::Kodbox::new(
                address.clone(),
                username.clone(),
                password.clone(),
                root_path.clone(),
            )),
            Credential::CloudreveV4 {
                address,
                username,
                password,
                access_token,
                refresh_token,
                root_path,
            } => Driver::CloudreveV4(cloudreve_v4::CloudreveV4::new(
                id,
                address.clone(),
                username.clone(),
                password.clone(),
                access_token.clone(),
                refresh_token.clone(),
                root_path.clone(),
                store.clone(),
            )),
            Credential::Terabox {
                cookie,
                download_api,
                root_path,
                order_by,
                order_direction,
            } => Driver::Terabox(
                terabox::Terabox::new(cookie.clone(), download_api.clone(), root_path.clone())
                    .with_options(terabox::TeraboxOptions {
                        order_by: order_by.clone(),
                        order_direction: order_direction.clone(),
                    }),
            ),
            Credential::Ilanzou {
                site,
                username,
                password,
                root_folder_id,
                ip,
            } => Driver::Ilanzou(
                ilanzou::Ilanzou::new(
                    id,
                    site.clone(),
                    username.clone(),
                    password.clone(),
                    root_folder_id.clone(),
                    store.clone(),
                )
                .with_ip(ip.clone()),
            ),
        };
        // 统一验证凭据（对齐各驱动 Init()）
        match &d {
            Driver::Quark(x) | Driver::QuarkUC(x) => x.validate().await?,
            Driver::Pan123(x) => x.validate().await?,
            Driver::AliyundriveOpen(x) => x.validate().await?,
            Driver::BaiduNetdisk(x) => x.validate().await?,
            Driver::Pan115(x) => x.validate().await?,
            Driver::Thunder(x) => x.validate().await?,
            Driver::Lanzou(x) => x.validate().await?,
            Driver::Yun139(x) => x.validate().await?,
            Driver::Cloud189(x) => x.validate().await?,
            Driver::Local(x) => x.validate()?,
            Driver::Webdav(x) => x.validate().await?,
            Driver::Pan123Share(x) => x.validate()?,
            Driver::Weiyun(x) => x.validate().await?,
            Driver::Onedrive(x) => x.validate().await?,
            Driver::GoogleDrive(x) => x.validate().await?,
            Driver::S3(x) => x.validate().await?,
            Driver::Sftp(x) => x.validate().await?,
            Driver::Ftp(x) => x.validate().await?,
            Driver::Smb(x) => x.validate().await?,
            Driver::AlistV3(x) => x.validate().await?,
            Driver::GithubReleases(x) => x.validate().await?,
            Driver::PikPak(x) => x.validate().await?,
            Driver::OnedriveShare(x) => x.validate().await?,
            Driver::Dropbox(x) => x.validate().await?,
            Driver::GooglePhoto(x) => x.validate().await?,
            Driver::Pan115Open(x) => x.validate().await?,
            Driver::Pan115Share(x) => x.validate().await?,
            Driver::Pan123Open(x) => x.validate().await?,
            Driver::Pan123Link(x) => x.validate()?,
            Driver::Aliyundrive(x) => x.validate().await?,
            Driver::AliyundriveShare(x) => x.validate().await?,
            Driver::QuarkOpen(x) => x.validate().await?,
            Driver::QuarkTv(x) => x.validate().await?,
            Driver::UcTv(x) => x.validate().await?,
            Driver::PikPakShare(x) => x.validate().await?,
            Driver::OnedriveApp(x) => x.validate().await?,
            Driver::Openlist(x) => x.validate().await?,
            Driver::OpenlistShare(x) => x.validate().await?,
            Driver::Virtual(x) => x.validate()?,
            Driver::Bunny(x) => x.validate().await?,
            Driver::YandexDisk(x) => x.validate().await?,
            Driver::Seafile(x) => x.validate().await?,
            Driver::Kodbox(x) => x.validate().await?,
            Driver::CloudreveV4(x) => x.validate().await?,
            Driver::Terabox(x) => x.validate().await?,
            Driver::Ilanzou(x) => x.validate().await?,
        }
        Ok(d)
    }

    pub async fn list(&self, parent_fid: &str) -> Result<Vec<Entry>, String> {
        match self {
            Driver::Quark(d) | Driver::QuarkUC(d) => d.list(parent_fid).await,
            Driver::Pan123(d) => d.list(parent_fid).await,
            Driver::AliyundriveOpen(d) => d.list(parent_fid).await,
            Driver::BaiduNetdisk(d) => d.list(parent_fid).await,
            Driver::Pan115(d) => d.list(parent_fid).await,
            Driver::Thunder(d) => d.list(parent_fid).await,
            Driver::Lanzou(d) => d.list(parent_fid).await,
            Driver::Yun139(d) => d.list(parent_fid).await,
            Driver::Cloud189(d) => d.list(parent_fid).await,
            Driver::Local(d) => d.list(parent_fid),
            Driver::Webdav(d) => d.list(parent_fid).await,
            Driver::Pan123Share(d) => d.list(parent_fid).await,
            Driver::Weiyun(d) => d.list(parent_fid).await,
            Driver::Onedrive(d) => d.list(parent_fid).await,
            Driver::GoogleDrive(d) => d.list(parent_fid).await,
            Driver::S3(d) => d.list(parent_fid).await,
            Driver::Sftp(d) => d.list(parent_fid).await,
            Driver::Ftp(d) => d.list(parent_fid).await,
            Driver::Smb(d) => d.list(parent_fid).await,
            Driver::AlistV3(d) => d.list(parent_fid).await,
            Driver::GithubReleases(d) => d.list(parent_fid).await,
            Driver::PikPak(d) => d.list(parent_fid).await,
            Driver::OnedriveShare(d) => d.list(parent_fid).await,
            Driver::Dropbox(d) => d.list(parent_fid).await,
            Driver::GooglePhoto(d) => d.list(parent_fid).await,
            Driver::Pan115Open(d) => d.list(parent_fid).await,
            Driver::Pan115Share(d) => d.list(parent_fid).await,
            Driver::Pan123Open(d) => d.list(parent_fid).await,
            Driver::Pan123Link(d) => d.list(parent_fid).await,
            Driver::Aliyundrive(d) => d.list(parent_fid).await,
            Driver::AliyundriveShare(d) => d.list(parent_fid).await,
            Driver::QuarkOpen(d) => d.list(parent_fid).await,
            Driver::QuarkTv(d) => d.list(parent_fid).await,
            Driver::UcTv(d) => d.list(parent_fid).await,
            Driver::PikPakShare(d) => d.list(parent_fid).await,
            Driver::OnedriveApp(d) => d.list(parent_fid).await,
            Driver::Openlist(d) => d.list(parent_fid).await,
            Driver::OpenlistShare(d) => d.list(parent_fid).await,
            Driver::Virtual(d) => d.list(parent_fid).await,
            Driver::Bunny(d) => d.list(parent_fid).await,
            Driver::YandexDisk(d) => d.list(parent_fid).await,
            Driver::Seafile(d) => d.list(parent_fid).await,
            Driver::Kodbox(d) => d.list(parent_fid).await,
            Driver::CloudreveV4(d) => d.list(parent_fid).await,
            Driver::Terabox(d) => d.list(parent_fid).await,
            Driver::Ilanzou(d) => d.list(parent_fid).await,
        }
    }

    pub async fn download(&self, e: &Entry) -> Result<DownloadInfo, String> {
        match self {
            Driver::Quark(d) | Driver::QuarkUC(d) => d.download(e).await,
            Driver::Pan123(d) => d.download(e).await,
            Driver::AliyundriveOpen(d) => d.download(e).await,
            Driver::BaiduNetdisk(d) => d.download(e).await,
            Driver::Pan115(d) => d.download(e).await,
            Driver::Thunder(d) => d.download(e).await,
            Driver::Lanzou(d) => d.download(e).await,
            Driver::Yun139(d) => d.download(e).await,
            Driver::Cloud189(d) => d.download(e).await,
            Driver::Local(d) => d.download(e),
            Driver::Webdav(d) => d.download(e).await,
            Driver::Pan123Share(d) => d.download(e).await,
            Driver::Weiyun(d) => d.download(e).await,
            Driver::Onedrive(d) => d.download(e).await,
            Driver::GoogleDrive(d) => d.download(e).await,
            Driver::S3(d) => d.download(e).await,
            Driver::Sftp(d) => d.download(e).await,
            Driver::Ftp(d) => d.download(e).await,
            Driver::Smb(d) => d.download(e).await,
            Driver::AlistV3(d) => d.download(e).await,
            Driver::GithubReleases(d) => d.download(e).await,
            Driver::PikPak(d) => d.download(e).await,
            Driver::OnedriveShare(d) => d.download(e).await,
            Driver::Dropbox(d) => d.download(e).await,
            Driver::GooglePhoto(d) => d.download(e).await,
            Driver::Pan115Open(d) => d.download(e).await,
            Driver::Pan115Share(d) => d.download(e).await,
            Driver::Pan123Open(d) => d.download(e).await,
            Driver::Pan123Link(d) => d.download(e).await,
            Driver::Aliyundrive(d) => d.download(e).await,
            Driver::AliyundriveShare(d) => d.download(e).await,
            Driver::QuarkOpen(d) => d.download(e).await,
            Driver::QuarkTv(d) => d.download(e).await,
            Driver::UcTv(d) => d.download(e).await,
            Driver::PikPakShare(d) => d.download(e).await,
            Driver::OnedriveApp(d) => d.download(e).await,
            Driver::Openlist(d) => d.download(e).await,
            Driver::OpenlistShare(d) => d.download(e).await,
            Driver::Virtual(d) => d.download(e).await,
            Driver::Bunny(d) => d.download(e).await,
            Driver::YandexDisk(d) => d.download(e).await,
            Driver::Seafile(d) => d.download(e).await,
            Driver::Kodbox(d) => d.download(e).await,
            Driver::CloudreveV4(d) => d.download(e).await,
            Driver::Terabox(d) => d.download(e).await,
            Driver::Ilanzou(d) => d.download(e).await,
        }
    }

    /// 统一容量查询（对齐 Go GetDetails）：返回 Some((已用, 总量)) 字节数；不支持的驱动返回 Ok(None)。
    /// 注意各驱动 space_info 的元组顺序不同：
    /// aliyundrive_open / baidu_netdisk / weiyun / ilanzou 为 (used, total)；
    /// local / pikpak / pan115_open 为 (total, used)，这里交换。
    /// pan115 / onedrive / onedrive_share 的 space_info 是驱动私有方法，此处无法调用，暂返回 None。
    /// 暂未接入 API。
    #[allow(dead_code)]
    pub async fn space_info(&self) -> Result<Option<(u64, u64)>, String> {
        match self {
            Driver::AliyundriveOpen(d) => d.space_info().await.map(Some),
            Driver::BaiduNetdisk(d) => d.space_info().await.map(Some),
            Driver::Weiyun(d) => d.space_info().await.map(Some),
            Driver::Ilanzou(d) => d.space_info().await.map(Some),
            Driver::Local(d) => d.space_info().await.map(|(total, used)| Some((used, total))),
            Driver::PikPak(d) => d.space_info().await.map(|(total, used)| Some((used, total))),
            Driver::Pan115Open(d) => d.space_info().await.map(|(total, used)| Some((used, total))),
            _ => Ok(None),
        }
    }

    /// 新建文件夹（对齐 Go 版 MakeDir）
    pub async fn mkdir(&self, parent_fid: &str, name: &str) -> Result<(), String> {
        match self {
            Driver::Quark(d) | Driver::QuarkUC(d) => d.mkdir(parent_fid, name).await,
            Driver::Pan123(d) => d.mkdir(parent_fid, name).await,
            Driver::AliyundriveOpen(d) => d.mkdir(parent_fid, name).await,
            Driver::BaiduNetdisk(d) => d.mkdir(parent_fid, name).await,
            Driver::Pan115(d) => d.mkdir(parent_fid, name).await,
            Driver::Thunder(d) => d.mkdir(parent_fid, name).await,
            Driver::Lanzou(d) => d.mkdir(parent_fid, name).await,
            Driver::Yun139(d) => d.mkdir(parent_fid, name).await,
            Driver::Cloud189(d) => d.mkdir(parent_fid, name).await,
            Driver::Local(d) => d.mkdir(parent_fid, name),
            Driver::Webdav(d) => d.mkdir(parent_fid, name).await,
            Driver::Pan123Share(d) => d.mkdir(parent_fid, name).await,
            Driver::Weiyun(d) => d.mkdir(parent_fid, name).await,
            Driver::Onedrive(d) => d.mkdir(parent_fid, name).await,
            Driver::GoogleDrive(d) => d.mkdir(parent_fid, name).await,
            Driver::S3(d) => d.mkdir(parent_fid, name).await,
            Driver::Sftp(d) => d.mkdir(parent_fid, name).await,
            Driver::Ftp(d) => d.mkdir(parent_fid, name).await,
            Driver::Smb(d) => d.mkdir(parent_fid, name).await,
            Driver::AlistV3(d) => d.mkdir(parent_fid, name).await,
            Driver::GithubReleases(d) => d.mkdir(parent_fid, name).await,
            Driver::PikPak(d) => d.mkdir(parent_fid, name).await,
            Driver::OnedriveShare(d) => d.mkdir(parent_fid, name).await,
            Driver::Dropbox(d) => d.mkdir(parent_fid, name).await,
            Driver::GooglePhoto(d) => d.mkdir(parent_fid, name).await,
            Driver::Pan115Open(d) => d.mkdir(parent_fid, name).await,
            Driver::Pan115Share(d) => d.mkdir(parent_fid, name).await,
            Driver::Pan123Open(d) => d.mkdir(parent_fid, name).await,
            Driver::Pan123Link(d) => d.mkdir(parent_fid, name).await,
            Driver::Aliyundrive(d) => d.mkdir(parent_fid, name).await,
            Driver::AliyundriveShare(d) => d.mkdir(parent_fid, name).await,
            Driver::QuarkOpen(d) => d.mkdir(parent_fid, name).await,
            Driver::QuarkTv(d) => d.mkdir(parent_fid, name).await,
            Driver::UcTv(d) => d.mkdir(parent_fid, name).await,
            Driver::PikPakShare(d) => d.mkdir(parent_fid, name).await,
            Driver::OnedriveApp(d) => d.mkdir(parent_fid, name).await,
            Driver::Openlist(d) => d.mkdir(parent_fid, name).await,
            Driver::OpenlistShare(d) => d.mkdir(parent_fid, name).await,
            Driver::Virtual(d) => d.mkdir(parent_fid, name).await,
            Driver::Bunny(d) => d.mkdir(parent_fid, name).await,
            Driver::YandexDisk(d) => d.mkdir(parent_fid, name).await,
            Driver::Seafile(d) => d.mkdir(parent_fid, name).await,
            Driver::Kodbox(d) => d.mkdir(parent_fid, name).await,
            Driver::CloudreveV4(d) => d.mkdir(parent_fid, name).await,
            Driver::Terabox(d) => d.mkdir(parent_fid, name).await,
            Driver::Ilanzou(d) => d.mkdir(parent_fid, name).await,
        }
    }

    /// 重命名（对齐 Go 版 Rename）
    pub async fn rename(&self, parent_fid: &str, e: &Entry, new_name: &str) -> Result<(), String> {
        match self {
            Driver::Quark(d) | Driver::QuarkUC(d) => d.rename(parent_fid, e, new_name).await,
            Driver::Pan123(d) => d.rename(parent_fid, e, new_name).await,
            Driver::AliyundriveOpen(d) => d.rename(parent_fid, e, new_name).await,
            Driver::BaiduNetdisk(d) => d.rename(parent_fid, e, new_name).await,
            Driver::Pan115(d) => d.rename(parent_fid, e, new_name).await,
            Driver::Thunder(d) => d.rename(parent_fid, e, new_name).await,
            Driver::Lanzou(d) => d.rename(parent_fid, e, new_name).await,
            Driver::Yun139(d) => d.rename(parent_fid, e, new_name).await,
            Driver::Cloud189(d) => d.rename(parent_fid, e, new_name).await,
            Driver::Local(d) => d.rename(parent_fid, e, new_name),
            Driver::Webdav(d) => d.rename(parent_fid, e, new_name).await,
            Driver::Pan123Share(d) => d.rename(parent_fid, e, new_name).await,
            Driver::Weiyun(d) => d.rename(parent_fid, e, new_name).await,
            Driver::Onedrive(d) => d.rename(parent_fid, e, new_name).await,
            Driver::GoogleDrive(d) => d.rename(parent_fid, e, new_name).await,
            Driver::S3(d) => d.rename(parent_fid, e, new_name).await,
            Driver::Sftp(d) => d.rename(parent_fid, e, new_name).await,
            Driver::Ftp(d) => d.rename(parent_fid, e, new_name).await,
            Driver::Smb(d) => d.rename(parent_fid, e, new_name).await,
            Driver::AlistV3(d) => d.rename(parent_fid, e, new_name).await,
            Driver::GithubReleases(d) => d.rename(parent_fid, e, new_name).await,
            Driver::PikPak(d) => d.rename(parent_fid, e, new_name).await,
            Driver::OnedriveShare(d) => d.rename(parent_fid, e, new_name).await,
            Driver::Dropbox(d) => d.rename(parent_fid, e, new_name).await,
            Driver::GooglePhoto(d) => d.rename(parent_fid, e, new_name).await,
            Driver::Pan115Open(d) => d.rename(parent_fid, e, new_name).await,
            Driver::Pan115Share(d) => d.rename(parent_fid, e, new_name).await,
            Driver::Pan123Open(d) => d.rename(parent_fid, e, new_name).await,
            Driver::Pan123Link(d) => d.rename(parent_fid, e, new_name).await,
            Driver::Aliyundrive(d) => d.rename(parent_fid, e, new_name).await,
            Driver::AliyundriveShare(d) => d.rename(parent_fid, e, new_name).await,
            Driver::QuarkOpen(d) => d.rename(parent_fid, e, new_name).await,
            Driver::QuarkTv(d) => d.rename(parent_fid, e, new_name).await,
            Driver::UcTv(d) => d.rename(parent_fid, e, new_name).await,
            Driver::PikPakShare(d) => d.rename(parent_fid, e, new_name).await,
            Driver::OnedriveApp(d) => d.rename(parent_fid, e, new_name).await,
            Driver::Openlist(d) => d.rename(parent_fid, e, new_name).await,
            Driver::OpenlistShare(d) => d.rename(parent_fid, e, new_name).await,
            Driver::Virtual(d) => d.rename(parent_fid, e, new_name).await,
            Driver::Bunny(d) => d.rename(parent_fid, e, new_name).await,
            Driver::YandexDisk(d) => d.rename(parent_fid, e, new_name).await,
            Driver::Seafile(d) => d.rename(parent_fid, e, new_name).await,
            Driver::Kodbox(d) => d.rename(parent_fid, e, new_name).await,
            Driver::CloudreveV4(d) => d.rename(parent_fid, e, new_name).await,
            Driver::Terabox(d) => d.rename(parent_fid, e, new_name).await,
            Driver::Ilanzou(d) => d.rename(parent_fid, e, new_name).await,
        }
    }

    /// 移动（对齐 Go 版 Move）
    pub async fn move_entry(
        &self,
        parent_fid: &str,
        e: &Entry,
        dst_dir_fid: &str,
    ) -> Result<(), String> {
        match self {
            Driver::Quark(d) | Driver::QuarkUC(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::Pan123(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::AliyundriveOpen(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::BaiduNetdisk(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::Pan115(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::Thunder(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::Lanzou(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::Yun139(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::Cloud189(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::Local(d) => d.move_entry(parent_fid, e, dst_dir_fid),
            Driver::Webdav(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::Pan123Share(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::Weiyun(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::Onedrive(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::GoogleDrive(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::S3(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::Sftp(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::Ftp(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::Smb(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::AlistV3(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::GithubReleases(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::PikPak(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::OnedriveShare(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::Dropbox(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::GooglePhoto(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::Pan115Open(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::Pan115Share(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::Pan123Open(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::Pan123Link(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::Aliyundrive(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::AliyundriveShare(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::QuarkOpen(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::QuarkTv(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::UcTv(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::PikPakShare(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::OnedriveApp(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::Openlist(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::OpenlistShare(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::Virtual(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::Bunny(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::YandexDisk(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::Seafile(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::Kodbox(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::CloudreveV4(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::Terabox(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
            Driver::Ilanzou(d) => d.move_entry(parent_fid, e, dst_dir_fid).await,
        }
    }

    /// 复制（对齐 Go 版 Copy；蓝奏云不支持）
    pub async fn copy(
        &self,
        parent_fid: &str,
        e: &Entry,
        dst_dir_fid: &str,
    ) -> Result<(), String> {
        match self {
            Driver::Quark(d) | Driver::QuarkUC(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::Pan123(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::AliyundriveOpen(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::BaiduNetdisk(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::Pan115(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::Thunder(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::Lanzou(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::Yun139(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::Cloud189(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::Local(d) => d.copy(parent_fid, e, dst_dir_fid),
            Driver::Webdav(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::Pan123Share(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            // 微云不支持原生复制，回退框架复制（先下载再上传，对齐 Go CanCopy=false 路径）
            Driver::Weiyun(_) => self.framework_copy(parent_fid, e, dst_dir_fid).await,
            Driver::Onedrive(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::GoogleDrive(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::S3(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::Sftp(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::Ftp(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::Smb(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::AlistV3(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::GithubReleases(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::PikPak(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::OnedriveShare(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::Dropbox(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::GooglePhoto(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::Pan115Open(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::Pan115Share(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::Pan123Open(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::Pan123Link(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::Aliyundrive(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::AliyundriveShare(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::QuarkOpen(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::QuarkTv(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::UcTv(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::PikPakShare(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::OnedriveApp(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::Openlist(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::OpenlistShare(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::Virtual(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::Bunny(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::YandexDisk(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::Seafile(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::Kodbox(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::CloudreveV4(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            Driver::Terabox(d) => d.copy(parent_fid, e, dst_dir_fid).await,
            // 蓝奏云优创不支持原生复制，回退框架复制
            Driver::Ilanzou(_) => self.framework_copy(parent_fid, e, dst_dir_fid).await,
        }
    }

    /// 删除（对齐 Go 版 Remove）
    pub async fn remove(&self, parent_fid: &str, e: &Entry) -> Result<(), String> {
        match self {
            Driver::Quark(d) | Driver::QuarkUC(d) => d.remove(parent_fid, e).await,
            Driver::Pan123(d) => d.remove(parent_fid, e).await,
            Driver::AliyundriveOpen(d) => d.remove(parent_fid, e).await,
            Driver::BaiduNetdisk(d) => d.remove(parent_fid, e).await,
            Driver::Pan115(d) => d.remove(parent_fid, e).await,
            Driver::Thunder(d) => d.remove(parent_fid, e).await,
            Driver::Lanzou(d) => d.remove(parent_fid, e).await,
            Driver::Yun139(d) => d.remove(parent_fid, e).await,
            Driver::Cloud189(d) => d.remove(parent_fid, e).await,
            Driver::Local(d) => d.remove(parent_fid, e),
            Driver::Webdav(d) => d.remove(parent_fid, e).await,
            Driver::Pan123Share(d) => d.remove(parent_fid, e).await,
            Driver::Weiyun(d) => d.remove(parent_fid, e).await,
            Driver::Onedrive(d) => d.remove(parent_fid, e).await,
            Driver::GoogleDrive(d) => d.remove(parent_fid, e).await,
            Driver::S3(d) => d.remove(parent_fid, e).await,
            Driver::Sftp(d) => d.remove(parent_fid, e).await,
            Driver::Ftp(d) => d.remove(parent_fid, e).await,
            Driver::Smb(d) => d.remove(parent_fid, e).await,
            Driver::AlistV3(d) => d.remove(parent_fid, e).await,
            Driver::GithubReleases(d) => d.remove(parent_fid, e).await,
            Driver::PikPak(d) => d.remove(parent_fid, e).await,
            Driver::OnedriveShare(d) => d.remove(parent_fid, e).await,
            Driver::Dropbox(d) => d.remove(parent_fid, e).await,
            Driver::GooglePhoto(d) => d.remove(parent_fid, e).await,
            Driver::Pan115Open(d) => d.remove(parent_fid, e).await,
            Driver::Pan115Share(d) => d.remove(parent_fid, e).await,
            Driver::Pan123Open(d) => d.remove(parent_fid, e).await,
            Driver::Pan123Link(d) => d.remove(parent_fid, e).await,
            Driver::Aliyundrive(d) => d.remove(parent_fid, e).await,
            Driver::AliyundriveShare(d) => d.remove(parent_fid, e).await,
            Driver::QuarkOpen(d) => d.remove(parent_fid, e).await,
            Driver::QuarkTv(d) => d.remove(parent_fid, e).await,
            Driver::UcTv(d) => d.remove(parent_fid, e).await,
            Driver::PikPakShare(d) => d.remove(parent_fid, e).await,
            Driver::OnedriveApp(d) => d.remove(parent_fid, e).await,
            Driver::Openlist(d) => d.remove(parent_fid, e).await,
            Driver::OpenlistShare(d) => d.remove(parent_fid, e).await,
            Driver::Virtual(d) => d.remove(parent_fid, e).await,
            Driver::Bunny(d) => d.remove(parent_fid, e).await,
            Driver::YandexDisk(d) => d.remove(parent_fid, e).await,
            Driver::Seafile(d) => d.remove(parent_fid, e).await,
            Driver::Kodbox(d) => d.remove(parent_fid, e).await,
            Driver::CloudreveV4(d) => d.remove(parent_fid, e).await,
            Driver::Terabox(d) => d.remove(parent_fid, e).await,
            Driver::Ilanzou(d) => d.remove(parent_fid, e).await,
        }
    }

    /// 上传文件（对齐 Go 版 Put）。内容流被消耗；
    /// 上传进度由调用方在 reader 外包 ProgressReader 统计，驱动不感知。
    pub async fn put(&self, dst_dir_fid: &str, input: PutInput) -> Result<(), String> {
        match self {
            Driver::Quark(d) | Driver::QuarkUC(d) => d.put(dst_dir_fid, input).await,
            Driver::Pan123(d) => d.put(dst_dir_fid, input).await,
            Driver::AliyundriveOpen(d) => d.put(dst_dir_fid, input).await,
            Driver::BaiduNetdisk(d) => d.put(dst_dir_fid, input).await,
            Driver::Pan115(d) => d.put(dst_dir_fid, input).await,
            Driver::Thunder(d) => d.put(dst_dir_fid, input).await,
            Driver::Lanzou(d) => d.put(dst_dir_fid, input).await,
            Driver::Yun139(d) => d.put(dst_dir_fid, input).await,
            Driver::Cloud189(d) => d.put(dst_dir_fid, input).await,
            Driver::Local(d) => d.put(dst_dir_fid, input).await,
            Driver::Webdav(d) => d.put(dst_dir_fid, input).await,
            Driver::Pan123Share(d) => d.put(dst_dir_fid, input).await,
            Driver::Weiyun(d) => d.put(dst_dir_fid, input).await,
            Driver::Onedrive(d) => d.put(dst_dir_fid, input).await,
            Driver::GoogleDrive(d) => d.put(dst_dir_fid, input).await,
            Driver::S3(d) => d.put(dst_dir_fid, input).await,
            Driver::Sftp(d) => d.put(dst_dir_fid, input).await,
            Driver::Ftp(d) => d.put(dst_dir_fid, input).await,
            Driver::Smb(d) => d.put(dst_dir_fid, input).await,
            Driver::AlistV3(d) => d.put(dst_dir_fid, input).await,
            Driver::GithubReleases(d) => d.put(dst_dir_fid, input).await,
            Driver::PikPak(d) => d.put(dst_dir_fid, input).await,
            Driver::OnedriveShare(d) => d.put(dst_dir_fid, input).await,
            Driver::Dropbox(d) => d.put(dst_dir_fid, input).await,
            Driver::GooglePhoto(d) => d.put(dst_dir_fid, input).await,
            Driver::Pan115Open(d) => d.put(dst_dir_fid, input).await,
            Driver::Pan115Share(d) => d.put(dst_dir_fid, input).await,
            Driver::Pan123Open(d) => d.put(dst_dir_fid, input).await,
            Driver::Pan123Link(d) => d.put(dst_dir_fid, input).await,
            Driver::Aliyundrive(d) => d.put(dst_dir_fid, input).await,
            Driver::AliyundriveShare(d) => d.put(dst_dir_fid, input).await,
            Driver::QuarkOpen(d) => d.put(dst_dir_fid, input).await,
            Driver::QuarkTv(d) => d.put(dst_dir_fid, input).await,
            Driver::UcTv(d) => d.put(dst_dir_fid, input).await,
            Driver::PikPakShare(d) => d.put(dst_dir_fid, input).await,
            Driver::OnedriveApp(d) => d.put(dst_dir_fid, input).await,
            Driver::Openlist(d) => d.put(dst_dir_fid, input).await,
            Driver::OpenlistShare(d) => d.put(dst_dir_fid, input).await,
            Driver::Virtual(d) => d.put(dst_dir_fid, input).await,
            Driver::Bunny(d) => d.put(dst_dir_fid, input).await,
            Driver::YandexDisk(d) => d.put(dst_dir_fid, input).await,
            Driver::Seafile(d) => d.put(dst_dir_fid, input).await,
            Driver::Kodbox(d) => d.put(dst_dir_fid, input).await,
            Driver::CloudreveV4(d) => d.put(dst_dir_fid, input).await,
            Driver::Terabox(d) => d.put(dst_dir_fid, input).await,
            Driver::Ilanzou(d) => d.put(dst_dir_fid, input).await,
        }
    }
}

// ============================================================
// 第 3 步扩展：客户端信息透传 / 按路径取文件 / 自定义操作 / 离线下载
// ============================================================

/// 离线下载任务状态（对齐 Go offline_download 工具的轻量投影）
#[derive(Debug, Clone, serde::Serialize)]
pub struct OfflineTask {
    pub task_id: String,
    pub name: String,
    pub size: u64,
    /// 0-100
    pub progress: f64,
    /// pending | working | succeeded | failed
    pub status: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub message: String,
}

impl Driver {
    /// 取直链（带客户端信息透传）：上层把请求 UA / 客户端 IP 传进来，
    /// AList/OpenList 上游按 UA/IP 发链、115 按 UA 绑链都依赖它生效。
    pub async fn download_with_client(
        &self,
        e: &Entry,
        client_ua: Option<&str>,
        client_ip: Option<&str>,
    ) -> Result<DownloadInfo, String> {
        match self {
            Driver::AlistV3(d) | Driver::Openlist(d) => {
                d.download_with_client(e, client_ua, client_ip).await
            }
            _ => self.download(e).await,
        }
    }

    /// 按路径取文件（对齐 Go Getter 接口）：路径相对存储根目录。
    #[allow(dead_code)]
    /// 基于 fid 的驱动（夸克/阿里/115 等）不支持，返回 Err；
    /// 路径型驱动（fid 即路径）通用实现：列父目录匹配子项名。
    pub async fn get_by_path(&self, path: &str) -> Result<Entry, String> {
        let path = path.trim().trim_matches('/');
        if path.is_empty() {
            return Err("路径为空".into());
        }
        match self {
            Driver::Local(_)
            | Driver::Webdav(_)
            | Driver::S3(_)
            | Driver::Bunny(_)
            | Driver::Sftp(_)
            | Driver::Ftp(_)
            | Driver::Smb(_)
            | Driver::AlistV3(_)
            | Driver::Openlist(_)
            | Driver::YandexDisk(_)
            | Driver::Seafile(_)
            | Driver::Kodbox(_)
            | Driver::CloudreveV4(_)
            | Driver::Terabox(_)
            | Driver::Onedrive(_) => {
                let (parent, name) = match path.rfind('/') {
                    Some(i) => (&path[..i], &path[i + 1..]),
                    None => ("", path),
                };
                let parent_fid = if parent.is_empty() {
                    // 根目录 fid 由各驱动 resolve 处理：直接列根
                    String::new()
                } else {
                    parent.to_string()
                };
                let children = if parent_fid.is_empty() {
                    // 根目录 fid：路径型驱动的 list("") 需要先规范化根，
                    // 这里统一走 drivers 自身约定（local/webdav/s3 等根为 "/" 或 "."）
                    self.list(&self.path_root_fid()).await?
                } else {
                    self.list(&parent_fid).await?
                };
                children
                    .into_iter()
                    .find(|c| c.name == name)
                    .ok_or_else(|| format!("路径不存在: /{path}"))
            }
            _ => Err("当前存储不支持按路径取文件".into()),
        }
    }

    /// 路径型驱动的根目录 fid（对齐 default_root_fid 的约定）
    fn path_root_fid(&self) -> String {
        match self {
            Driver::Smb(_) => ".".into(),
            _ => "/".into(),
        }
    }

    /// 自定义操作（对齐 Go Other 接口）：如阿里 video_preview、夸克转码等。
    /// 不支持的驱动返回 Err("当前存储不支持自定义操作")。
    pub async fn other(
        &self,
        method: &str,
        query: &serde_json::Value,
        header: &serde_json::Value,
        body: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        match self {
            Driver::AliyundriveOpen(d) => {
                d.other(method, query, header, body).await
            }
            _ => Err("当前存储不支持自定义操作".into()),
        }
    }

    /// 离线下载：把 URL 加入对应网盘的离线任务（115/115Open/123/123Open/PikPak/迅雷）。
    /// 不支持的驱动返回 Err("当前存储不支持离线下载")。
    pub async fn offline_download(&self, url: &str, dst_dir_fid: &str) -> Result<(), String> {
        match self {
            Driver::Pan115(d) => d.offline_download(url, dst_dir_fid).await,
            Driver::Pan115Open(d) => d.offline_download_url(url, dst_dir_fid).await,
            Driver::Pan123(d) => d.offline_download(url, dst_dir_fid).await,
            Driver::Pan123Open(d) => d.offline_download(url, dst_dir_fid).await,
            Driver::PikPak(d) => d.offline_download_url(url, dst_dir_fid).await,
            Driver::Thunder(d) => d.offline_download(url, dst_dir_fid).await,
            _ => Err("当前存储不支持离线下载".into()),
        }
    }

    /// 离线任务列表（进度查询）；不支持的驱动返回 Err
    pub async fn offline_list(&self) -> Result<Vec<OfflineTask>, String> {
        match self {
            Driver::Pan115(d) => d.offline_list().await,
            Driver::Pan115Open(d) => d.offline_task_list().await,
            Driver::Pan123(d) => d.offline_list().await,
            Driver::Pan123Open(d) => d.offline_list().await,
            Driver::PikPak(d) => d.offline_task_list().await,
            Driver::Thunder(d) => d.offline_list().await,
            _ => Err("当前存储不支持离线下载".into()),
        }
    }

    /// 后台定时刷新令牌（139 每 12 小时 / 阿里系每 2 小时）。
    /// 仅对实现了刷新的驱动生效；其余驱动静默跳过。
    pub async fn refresh_tokens(&self) -> Result<(), String> {
        match self {
            Driver::Yun139(d) => d.refresh_auth().await,
            Driver::Aliyundrive(d) => d.refresh_token_now().await,
            Driver::AliyundriveShare(d) => d.refresh_share_token_now().await,
            Driver::AliyundriveOpen(d) => d.refresh_token_now().await,
            _ => Ok(()),
        }
    }
}

impl Driver {
    /// 框架复制（对齐 Go 版 OpenList 不支持 Copy 的驱动回退逻辑）：
    /// 下载源文件到临时文件 -> 驱动 put 到目标目录
    pub async fn framework_copy(
        &self,
        _parent_fid: &str,
        e: &Entry,
        dst_dir_fid: &str,
    ) -> Result<(), String> {
        if e.is_dir {
            return Err("目录暂不支持跨驱动/框架复制".into());
        }
        let info = self.download(e).await?;
        let tmp_path = std::env::temp_dir().join(format!("openlist-rs-copy-{}", uuid::Uuid::new_v4()));
        if let Some(path) = &info.local_path {
            // 本机存储：直接磁盘复制
            let mut src = tokio::fs::File::open(path)
                .await
                .map_err(|err| format!("打开源文件失败: {err}"))?;
            let mut dst = tokio::fs::File::create(&tmp_path)
                .await
                .map_err(|err| format!("创建临时文件失败: {err}"))?;
            tokio::io::copy(&mut src, &mut dst)
                .await
                .map_err(|err| format!("磁盘复制失败: {err}"))?;
        } else {
            let mut req = reqwest::Client::new().get(&info.url);
            for (k, v) in &info.headers {
                req = req.header(k, v);
            }
            let resp = req
                .send()
                .await
                .map_err(|err| format!("下载源文件失败: {err}"))?
                .error_for_status()
                .map_err(|err| format!("下载源文件失败: {err}"))?;
            let mut f = tokio::fs::File::create(&tmp_path)
                .await
                .map_err(|err| format!("创建临时文件失败: {err}"))?;
            // reqwest 字节流错误类型是 reqwest::Error，转成 io::Error 后用 StreamReader 接到 tokio copy
            let stream = resp
                .bytes_stream()
                .map(|r| r.map_err(|err| std::io::Error::other(err.to_string())));
            let mut reader = tokio_util::io::StreamReader::new(stream);
            tokio::io::copy(&mut reader, &mut f)
                .await
                .map_err(|err| format!("下载源文件失败: {err}"))?;
            use tokio::io::AsyncWriteExt;
            f.flush()
                .await
                .map_err(|err| format!("刷新临时文件失败: {err}"))?;
        }
        let size = tokio::fs::metadata(&tmp_path)
            .await
            .map(|m| m.len())
            .unwrap_or(0);
        let file = tokio::fs::File::open(&tmp_path)
            .await
            .map_err(|err| format!("打开临时文件失败: {err}"))?;
        let input = PutInput::new(e.name.clone(), size, Box::pin(file));
        let r = self.put(dst_dir_fid, input).await;
        let _ = tokio::fs::remove_file(&tmp_path).await;
        r
    }
}
