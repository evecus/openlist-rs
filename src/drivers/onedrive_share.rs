//! OneDrive 分享链接驱动（对齐 Go 版 drivers/onedrive_sharelink，OpenList 4.2.10）
//!
//! - 凭据：分享 URL + 可选密码
//!   * 无密码：无重定向 GET 分享链接，取 Set-Cookie / Referer(=Location) / authority
//!   * 有密码：解析密码页 `__VIEWSTATE` / `__EVENTVALIDATION` / `inputForm.action`，
//!     POST 密码后取 FedAuth Cookie（对齐 Go getCookiesWithPassword）
//!   * headers 25 分钟 TTL，过期自动刷新（等价于 Go 的 headerTTL + 每小时 cron），
//!     并发刷新合并（singleflight），刷新失败回退缓存；列表请求失败时强制刷新重试一次
//! - 列表：SharePoint `/_api/v2.1/graphql` renderListDataAsStream，
//!   `NextHref` 时改用 `/_api/web/GetListUsingPath(DecodedUrl=@a1)/RenderListDataAsStream` 翻页；
//!   出错返回错误（不再静默返回空列表）；fid = 相对分享根目录的路径（如 `/a/b`）
//! - 文件夹大小：drive API children（页面 `_spPageContextInfo` 中的 driveUrl + driveAccessToken）
//! - 下载：优先解析免 Cookie 直链（.spItemUrl → @content.downloadUrl，或列表中的
//!   @content.downloadUrl，或 download.aspx 302 Location，对齐 Go Link 的 Redirect 分支）；
//!   失败时回退 download.aspx?UniqueId= + Cookie 头（proxy）
//! - 写操作：MakeDir、Put（≤250MB PUT /content，更大走 upload session 10MB 分片）走 drive API；
//!   Move/Rename/Copy/Remove 在 Go 中为 NotImplement，此处同样不支持

use super::aliyundrive_open::iso_to_ms;
use super::{DownloadInfo, PutInput};
use crate::config::Entry;
use regex::Regex;
use reqwest::header::{HeaderMap, LOCATION, SET_COOKIE};
use reqwest::{Client, Method, RequestBuilder};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::io::ReaderStream;

/// 对齐 Go base.UserAgent
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/87.0.4280.88 Safari/537.36";
const ACCEPT_LANGUAGE: &str = "zh-CN,zh;q=0.9,en;q=0.8,en-GB;q=0.7,en-US;q=0.6";
/// 对齐 Go headerTTL
const HEADER_TTL: Duration = Duration::from_secs(25 * 60);
/// 对齐 Go driveTokenTTL
const DRIVE_TOKEN_TTL: Duration = Duration::from_secs(20 * 60);
/// 对齐 Go simpleUploadLimit
const SIMPLE_UPLOAD_LIMIT: u64 = 250 * 1024 * 1024;
/// 对齐 Go uploadSessionChunk
const UPLOAD_SESSION_CHUNK: u64 = 10 * 1024 * 1024;
/// 翻页保护上限（避免服务端异常导致死循环）
const MAX_PAGES: usize = 10_000;
const UNSUPPORTED: &str = "OneDrive 分享链接不支持该操作（Go 版同样未实现）";

/// 对齐 Go getFiles 中的 GraphQL 查询
const GRAPHQL_QUERY: &str = "query (\n        $listServerRelativeUrl: String!,$renderListDataAsStreamParameters: RenderListDataAsStreamParameters!,$renderListDataAsStreamQueryString: String!\n        )\n      {\n      \n      legacy {\n      \n      renderListDataAsStream(\n      listServerRelativeUrl: $listServerRelativeUrl,\n      parameters: $renderListDataAsStreamParameters,\n      queryString: $renderListDataAsStreamQueryString\n      )\n    }\n      \n      \n  perf {\n    executionTime\n    overheadTime\n    parsingTime\n    queryCount\n    validationTime\n    resolvers {\n      name\n      queryCount\n      resolveTime\n      waitTime\n    }\n  }\n    }";

/// 访问分享链接所需的请求头（对齐 Go getHeaders 返回的 http.Header）
#[derive(Debug, Clone, Default)]
struct ShareHeaders {
    cookie: String,
    referer: String,
    authority: String,
}

impl ShareHeaders {
    fn apply(&self, rb: RequestBuilder) -> RequestBuilder {
        let mut rb = rb
            .header("User-Agent", USER_AGENT)
            .header("accept-language", ACCEPT_LANGUAGE);
        if !self.cookie.is_empty() {
            rb = rb.header("Cookie", &self.cookie);
        }
        if !self.referer.is_empty() {
            rb = rb.header("Referer", &self.referer);
        }
        if !self.authority.is_empty() {
            rb = rb.header("authority", &self.authority);
        }
        rb
    }

    /// 代理下载时透传给后端的请求头
    fn to_pairs(&self) -> Vec<(String, String)> {
        let mut v = vec![
            ("User-Agent".to_string(), USER_AGENT.to_string()),
            ("accept-language".to_string(), ACCEPT_LANGUAGE.to_string()),
        ];
        if !self.cookie.is_empty() {
            v.push(("Cookie".to_string(), self.cookie.clone()));
        }
        if !self.referer.is_empty() {
            v.push(("Referer".to_string(), self.referer.clone()));
        }
        v
    }
}

/// drive API 上下文（对齐 Go DriveURL / DriveAccessToken / DriveTokenTime / driveRootPath）
#[derive(Debug, Clone)]
struct DriveCtx {
    drive_url: String,
    token: String,
    root_path: String,
    at: Instant,
}

/// 列表上下文：重定向 URL、download.aspx 前缀、根目录 id 参数
struct ListCtx {
    redirect: String,
    root_pre: String,
}

pub struct OnedriveShare {
    share_url: String,
    password: String,
    /// 跟随重定向的客户端（对齐 Go base.HttpClient）
    http: Client,
    /// 不跟随重定向的客户端（对齐 Go NewNoRedirectCLient）
    http_nr: Client,
    is_sharepoint: bool,
    headers: Mutex<Option<(ShareHeaders, Instant)>>,
    refresh_lock: AsyncMutex<()>,
    download_prefix: Mutex<String>,
    drive: Mutex<Option<DriveCtx>>,
    drive_lock: AsyncMutex<()>,
}

impl OnedriveShare {
    pub fn new(share_url: String, password: String) -> Self {
        let share_url = share_url.trim().to_string();
        // 对齐 Go Init：URL 含 "-my" 的不是 SharePoint 站点
        let is_sharepoint = !share_url.contains("-my");
        OnedriveShare {
            share_url,
            password,
            http: Client::new(),
            http_nr: Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap_or_else(|_| Client::new()),
            is_sharepoint,
            headers: Mutex::new(None),
            refresh_lock: AsyncMutex::new(()),
            download_prefix: Mutex::new(String::new()),
            drive: Mutex::new(None),
            drive_lock: AsyncMutex::new(()),
        }
    }

    /// 对齐 Go Init：获取初始 headers，失败即报错
    pub async fn validate(&self) -> Result<(), String> {
        self.refresh_headers().await?;
        Ok(())
    }

    // ---------------- headers（Cookie）管理 ----------------

    fn headers_snapshot(&self) -> Option<(ShareHeaders, Instant)> {
        self.headers.lock().unwrap().clone()
    }

    /// 对齐 Go refreshHeaders：singleflight 合并并发刷新
    async fn refresh_headers(&self) -> Result<ShareHeaders, String> {
        let requested = Instant::now();
        let _g = self.refresh_lock.lock().await;
        if let Some((h, at)) = self.headers_snapshot() {
            // 等锁期间已被其他任务刷新，直接复用
            if at >= requested {
                return Ok(h);
            }
        }
        let h = self.fetch_headers().await?;
        *self.headers.lock().unwrap() = Some((h.clone(), Instant::now()));
        Ok(h)
    }

    /// 对齐 Go getValidHeaders：未过期用缓存；过期刷新，刷新失败回退缓存
    async fn valid_headers(&self) -> Result<ShareHeaders, String> {
        if let Some((h, at)) = self.headers_snapshot() {
            if at.elapsed() < HEADER_TTL {
                return Ok(h);
            }
        }
        match self.refresh_headers().await {
            Ok(h) => Ok(h),
            Err(e) => match self.headers_snapshot() {
                Some((h, _)) => Ok(h),
                None => Err(e),
            },
        }
    }

    /// 对齐 Go getHeaders
    async fn fetch_headers(&self) -> Result<ShareHeaders, String> {
        if self.password.is_empty() {
            let resp = ShareHeaders::default()
                .apply(self.http_nr.get(&self.share_url))
                .send()
                .await
                .map_err(|e| format!("访问分享链接失败: {e}"))?;
            let location = location_of(resp.headers());
            if location.is_empty() {
                return Err("分享链接未返回重定向：链接可能已失效或需要密码".into());
            }
            let redirect = resolve_url(&self.share_url, &location);
            let cookie = collect_set_cookies(resp.headers());
            let authority = url::Url::parse(&redirect)
                .ok()
                .map(|u| host_with_port(&u))
                .unwrap_or_default();
            Ok(ShareHeaders {
                cookie,
                referer: redirect,
                authority,
            })
        } else {
            let cookie = self.cookie_with_password().await?;
            let authority = url::Url::parse(&self.share_url)
                .ok()
                .map(|u| host_with_port(&u))
                .unwrap_or_default();
            Ok(ShareHeaders {
                cookie,
                referer: self.share_url.clone(),
                authority,
            })
        }
    }

    /// 对齐 Go getCookiesWithPassword：提交密码表单，取 FedAuth Cookie
    async fn cookie_with_password(&self) -> Result<String, String> {
        let resp = self
            .http
            .get(&self.share_url)
            .header("User-Agent", USER_AGENT)
            .send()
            .await
            .map_err(|e| format!("获取密码页失败: {e}"))?;
        let body = resp
            .text()
            .await
            .map_err(|e| format!("读取密码页失败: {e}"))?;
        let viewstate = find_input_value(&body, "__VIEWSTATE");
        let eventvalidation = find_input_value(&body, "__EVENTVALIDATION");
        let action = find_form_action(&body, "inputForm");
        let link = url::Url::parse(&self.share_url).map_err(|e| format!("分享链接无效: {e}"))?;
        let post_url = if action.starts_with("http://") || action.starts_with("https://") {
            action
        } else if action.is_empty() || action.starts_with('/') {
            // 对齐 Go：scheme://host + action
            format!("{}://{}{}", link.scheme(), host_with_port(&link), action)
        } else {
            link.join(&action)
                .map(|u| u.to_string())
                .unwrap_or_else(|_| format!("{}://{}/{}", link.scheme(), host_with_port(&link), action))
        };
        let form = [
            ("txtPassword", self.password.as_str()),
            ("__EVENTVALIDATION", eventvalidation.as_str()),
            ("__VIEWSTATE", viewstate.as_str()),
            ("__VIEWSTATEENCRYPTED", ""),
        ];
        let resp = self
            .http_nr
            .post(&post_url)
            .header("User-Agent", USER_AGENT)
            .form(&form)
            .send()
            .await
            .map_err(|e| format!("提交分享密码失败: {e}"))?;
        let fed = find_set_cookie(resp.headers(), "FedAuth");
        if fed.is_empty() {
            return Err("分享密码错误（未获得 FedAuth Cookie）".into());
        }
        Ok(format!("FedAuth={fed};"))
    }

    // ---------------- 列表 ----------------

    /// 对齐 Go getFiles 前半段：取重定向 URL、download.aspx 前缀与根目录 id
    async fn list_context(&self, headers: &ShareHeaders) -> Result<ListCtx, String> {
        // Go：无密码时仅带 UA 头，有密码时带 d.Headers
        let rb = if self.password.is_empty() {
            ShareHeaders::default().apply(self.http_nr.get(&self.share_url))
        } else {
            headers.apply(self.http_nr.get(&self.share_url))
        };
        let resp = rb
            .send()
            .await
            .map_err(|e| format!("访问分享链接失败: {e}"))?;
        let location = location_of(resp.headers());
        drop(resp);
        if location.is_empty() {
            return Err("分享链接未返回重定向：链接可能已失效或 Cookie 已过期".into());
        }
        let redirect = resolve_url(&self.share_url, &location);
        let root_pre = query_param(&redirect, "id").unwrap_or_default();
        let prefix = if self.is_sharepoint {
            let resp = headers
                .apply(self.http_nr.get(&redirect))
                .send()
                .await
                .map_err(|e| format!("访问 SharePoint 页面失败: {e}"))?;
            let body = resp
                .text()
                .await
                .map_err(|e| format!("读取 SharePoint 页面失败: {e}"))?;
            let template = re_template()
                .captures(&body)
                .and_then(|c| c.get(1))
                .map(|m| m.as_str().replace("\\/", "/").replace("\\u002f", "/"))
                .ok_or_else(|| "SharePoint 页面中未找到 templateUrl".to_string())?;
            let cut = match template.find("?id=") {
                Some(i) => &template[..i],
                None => return Err("templateUrl 格式异常（缺少 ?id=）".into()),
            };
            let cut = match cut.rfind('/') {
                Some(i) => &cut[..i],
                None => cut,
            };
            format!("{cut}/download.aspx?UniqueId=")
        } else {
            match redirect.rfind('/') {
                Some(i) => format!("{}/download.aspx?UniqueId=", &redirect[..i]),
                None => return Err("重定向地址格式异常".into()),
            }
        };
        *self.download_prefix.lock().unwrap() = prefix;
        Ok(ListCtx { redirect, root_pre })
    }

    /// 对齐 Go getFiles：失败时刷新 headers 后重试一次
    async fn get_files(&self, path: &str) -> Result<Vec<Value>, String> {
        match self.get_files_once(path).await {
            Ok(v) => Ok(v),
            Err(e) => {
                self.refresh_headers()
                    .await
                    .map_err(|re| format!("{e}；刷新分享凭据失败: {re}"))?;
                self.get_files_once(path).await
            }
        }
    }

    async fn get_files_once(&self, path: &str) -> Result<Vec<Value>, String> {
        let headers = self.valid_headers().await?;
        let ctx = self.list_context(&headers).await?;
        // Go：params.Get("id") 已解码一次，再 QueryUnescape 一次
        let root_folder = query_unescape(&ctx.root_pre);
        if root_folder.is_empty() {
            return Err("未能解析分享根路径，请确认链接有效".into());
        }
        // 截取到 "Documents"（含）为列表相对路径
        let relative_path = format!(
            "{}Documents",
            root_folder.split("Documents").next().unwrap_or("")
        );
        let relative_url = sp_escape(&relative_path);
        let mut folder = root_folder.clone();
        if path != "/" {
            folder.push_str(path);
        }
        let folder_url = sp_escape(&folder);

        let segs: Vec<&str> = ctx.redirect.split('/').collect();
        if segs.len() <= 3 {
            return Err("重定向地址格式异常".into());
        }
        let api_base = segs[..segs.len() - 3].join("/");

        let body = json!({
            "query": GRAPHQL_QUERY,
            "variables": {
                "listServerRelativeUrl": relative_path,
                "renderListDataAsStreamParameters": {
                    "renderOptions": 5707527,
                    "allowMultipleValueFilterForTaxonomyFields": true,
                    "addRequiredFields": true,
                    "folderServerRelativeUrl": folder,
                },
                "renderListDataAsStreamQueryString": format!(
                    "@a1='{relative_url}'&RootFolder={folder_url}&TryNewExperienceSingle=TRUE"
                ),
            }
        });
        let v = self
            .sp_post(
                &format!("{api_base}/_api/v2.1/graphql"),
                &headers,
                body.to_string(),
            )
            .await?;
        if let Some(errs) = v.get("errors").and_then(|e| e.as_array()) {
            if !errs.is_empty() {
                let msg = errs[0]
                    .get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or("unknown");
                return Err(format!("SharePoint GraphQL 错误: {msg}"));
            }
        }
        let stream = v
            .pointer("/data/legacy/renderListDataAsStream")
            .ok_or_else(|| {
                format!(
                    "SharePoint 列表响应异常: {}",
                    truncate(&v.to_string(), 200)
                )
            })?;
        let mut rows = stream
            .pointer("/ListData/Row")
            .and_then(|r| r.as_array())
            .cloned()
            .unwrap_or_default();
        let mut next_href = str_at(stream, "/ListData/NextHref");
        if !next_href.is_empty() {
            let view_xml = str_at(stream, "/ViewMetadata/ListViewXml");
            let page_body = json!({
                "parameters": {
                    "__metadata": { "type": "SP.RenderListDataParameters" },
                    "RenderOptions": 1216519,
                    "ViewXml": view_xml,
                    "AllowMultipleValueFilterForTaxonomyFields": true,
                    "AddRequiredFields": true,
                }
            })
            .to_string();
            let mut pages = 0usize;
            while !next_href.is_empty() {
                pages += 1;
                if pages > MAX_PAGES {
                    return Err("SharePoint 列表翻页次数超过上限".into());
                }
                let href = format!(
                    "{next_href}&@a1=%27{relative_url}%27&TryNewExperienceSingle=TRUE"
                );
                let url = format!(
                    "{api_base}/_api/web/GetListUsingPath(DecodedUrl=@a1)/RenderListDataAsStream{href}"
                );
                let pv = self.sp_post(&url, &headers, page_body.clone()).await?;
                if let Some(more) = pv.pointer("/ListData/Row").and_then(|r| r.as_array()) {
                    rows.extend(more.iter().cloned());
                }
                next_href = str_at(&pv, "/ListData/NextHref");
            }
        }
        Ok(rows)
    }

    /// SharePoint REST POST（Content-Type: application/json;odata=verbose），非 2xx 返回错误
    async fn sp_post(&self, url: &str, headers: &ShareHeaders, body: String) -> Result<Value, String> {
        let resp = headers
            .apply(self.http.post(url))
            .header("Content-Type", "application/json;odata=verbose")
            .body(body)
            .send()
            .await
            .map_err(|e| format!("SharePoint 列表请求失败: {e}"))?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        if !(200..300).contains(&status) {
            return Err(format!(
                "SharePoint 列表接口 HTTP {status}: {}",
                truncate(&text, 200)
            ));
        }
        serde_json::from_str(&text)
            .map_err(|e| format!("SharePoint 列表响应解析失败: {e}: {}", truncate(&text, 200)))
    }

    /// 对齐 Go List：getFiles + 文件夹大小（失败仅忽略）+ fileToObj
    pub async fn list(&self, parent_fid: &str) -> Result<Vec<Entry>, String> {
        let dir = normalize_rel(parent_fid);
        let rows = self.get_files(&dir).await?;
        // Go：获取文件夹大小失败只打 warn
        let sizes = self
            .drive_children_folder_sizes(&dir)
            .await
            .unwrap_or_default();
        Ok(rows
            .iter()
            .filter_map(|r| row_to_entry(r, &dir, &sizes))
            .collect())
    }

    // ---------------- 下载 ----------------

    /// 对齐 Go Link：优先免 Cookie 直链（Redirect 分支），失败回退 download.aspx + 头代理
    pub async fn download(&self, e: &Entry) -> Result<DownloadInfo, String> {
        if e.is_dir {
            return Err("目录无法下载".into());
        }
        let headers = self.valid_headers().await?;
        let mut prefix = self.download_prefix.lock().unwrap().clone();
        if prefix.is_empty() {
            self.list_context(&headers).await?;
            prefix = self.download_prefix.lock().unwrap().clone();
        }
        let raw_id = extra_str(e, "id")
            .filter(|s| !s.is_empty())
            .or_else(|| e.etag.clone())
            .unwrap_or_default();
        // Go：去掉 UniqueId 首尾的花括号
        let uid = raw_id
            .strip_prefix('{')
            .and_then(|s| s.strip_suffix('}'))
            .unwrap_or(&raw_id)
            .to_string();
        if prefix.is_empty() || uid.is_empty() {
            return Err("缺少下载前缀或 UniqueId，请重新打开目录".into());
        }
        let url = format!("{prefix}{uid}");
        if let Ok(direct) = self.resolve_direct(e, &url, &headers).await {
            return Ok(DownloadInfo {
                url: direct,
                headers: vec![],
                proxy: false,
                local_path: None,
                ..Default::default()
            });
        }
        Ok(DownloadInfo {
            url,
            headers: headers.to_pairs(),
            proxy: true,
            local_path: None,
            ..Default::default()
        })
    }

    /// 对齐 Go resolveDirectDownloadURL
    async fn resolve_direct(
        &self,
        e: &Entry,
        raw_url: &str,
        headers: &ShareHeaders,
    ) -> Result<String, String> {
        let mut errs: Vec<String> = Vec::new();
        let sp_item = extra_str(e, "sp_item_url").unwrap_or_default();
        if !sp_item.is_empty() {
            match self.resolve_sp_item(&sp_item, headers).await {
                Ok(u) => return Ok(u),
                Err(x) => errs.push(x),
            }
        }
        let cdl = extra_str(e, "content_download_url").unwrap_or_default();
        if !cdl.is_empty() {
            return Ok(cdl);
        }
        let resp = headers
            .apply(self.http_nr.get(raw_url))
            .send()
            .await
            .map_err(|x| format!("请求 download.aspx 失败: {x}"))?;
        let status = resp.status().as_u16();
        let loc = location_of(resp.headers());
        drop(resp);
        if loc.is_empty() {
            errs.push(format!("download.aspx 未返回重定向（HTTP {status}）"));
            return Err(errs.join("; "));
        }
        Ok(resolve_url(raw_url, &loc))
    }

    /// 对齐 Go resolveSPItemDownloadURL
    async fn resolve_sp_item(&self, sp_item_url: &str, headers: &ShareHeaders) -> Result<String, String> {
        let resp = headers
            .apply(self.http_nr.get(sp_item_url))
            .header("Accept", "application/json;odata.metadata=minimal")
            .send()
            .await
            .map_err(|e| format!("请求 spItemUrl 失败: {e}"))?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(format!("spItemUrl 元数据请求失败: HTTP {status}"));
        }
        let v: Value = resp
            .json()
            .await
            .map_err(|e| format!("spItemUrl 响应解析失败: {e}"))?;
        let u = v
            .get("@content.downloadUrl")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        if u.is_empty() {
            return Err("spItemUrl 响应缺少 @content.downloadUrl".into());
        }
        Ok(u)
    }

    // ---------------- drive API（写操作 / 文件夹大小） ----------------

    fn drive_snapshot(&self) -> Option<DriveCtx> {
        self.drive.lock().unwrap().clone()
    }

    /// 对齐 Go getValidDriveAccessToken
    async fn drive_ctx(&self) -> Result<DriveCtx, String> {
        if let Some(c) = self.drive_snapshot() {
            if !c.token.is_empty() && c.at.elapsed() < DRIVE_TOKEN_TTL {
                return Ok(c);
            }
        }
        let res = {
            let _g = self.drive_lock.lock().await;
            match self.drive_snapshot() {
                Some(c) if !c.token.is_empty() && c.at.elapsed() < DRIVE_TOKEN_TTL => Ok(c),
                _ => self.refresh_drive_context().await,
            }
        };
        match res {
            Ok(c) => Ok(c),
            Err(e) => match self.drive_snapshot() {
                // Go：刷新失败时沿用缓存 token
                Some(c) if !c.token.is_empty() => Ok(c),
                _ => Err(e),
            },
        }
    }

    /// 对齐 Go refreshDriveContext + refreshDriveContextFromRedirect
    async fn refresh_drive_context(&self) -> Result<DriveCtx, String> {
        let headers = self.valid_headers().await?;
        let resp = headers
            .apply(self.http_nr.get(&self.share_url))
            .send()
            .await
            .map_err(|e| format!("访问分享链接失败: {e}"))?;
        let loc = location_of(resp.headers());
        drop(resp);
        let redirect = if loc.is_empty() {
            self.share_url.clone()
        } else {
            resolve_url(&self.share_url, &loc)
        };
        let resp = headers
            .apply(self.http.get(&redirect))
            .send()
            .await
            .map_err(|e| format!("访问 OneDrive 页面失败: {e}"))?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(format!("OneDrive 页面请求失败: HTTP {status}"));
        }
        let body = resp
            .text()
            .await
            .map_err(|e| format!("读取 OneDrive 页面失败: {e}"))?;
        let (list_url, drive_url, token) = parse_page_context(&body)?;
        let root_path = drive_root_path_from_redirect(&redirect, &list_url);
        let c = DriveCtx {
            drive_url,
            token,
            root_path,
            at: Instant::now(),
        };
        *self.drive.lock().unwrap() = Some(c.clone());
        Ok(c)
    }

    /// 对齐 Go doJSON
    async fn do_json(
        &self,
        method: Method,
        url: &str,
        body: Option<Value>,
    ) -> Result<reqwest::Response, String> {
        let mut rb = self
            .http
            .request(method, url)
            .header("Accept", "application/json;odata.metadata=minimal");
        if let Some(b) = &body {
            rb = rb.json(b);
        }
        rb.send()
            .await
            .map_err(|e| format!("OneDrive drive API 请求失败: {e}"))
    }

    /// 对齐 Go driveChildrenFolderSizes
    async fn drive_children_folder_sizes(&self, dir: &str) -> Result<HashMap<String, u64>, String> {
        let ctx = self.drive_ctx().await?;
        let mut raw = format!(
            "{}/children?$select=name,size,folder",
            drive_path_api_url(&ctx, dir)
        );
        let mut sizes = HashMap::new();
        let mut pages = 0usize;
        while !raw.is_empty() && pages < MAX_PAGES {
            pages += 1;
            let resp = self
                .do_json(Method::GET, &inject_access_token(&raw, &ctx.token), None)
                .await?;
            let status = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            if !(200..300).contains(&status) {
                return Err(format!(
                    "获取子项详情失败: HTTP {status}: {}",
                    truncate(&text, 200)
                ));
            }
            let v: Value = serde_json::from_str(&text).map_err(|e| format!("子项详情解析失败: {e}"))?;
            if let Some(items) = v.get("value").and_then(|x| x.as_array()) {
                for item in items {
                    let is_folder = item.get("folder").map(|f| !f.is_null()).unwrap_or(false);
                    if !is_folder {
                        continue;
                    }
                    let name = item.get("name").and_then(|n| n.as_str()).unwrap_or("");
                    let size = item.get("size").and_then(|s| s.as_u64()).unwrap_or(0);
                    if !name.is_empty() {
                        sizes.insert(name.to_string(), size);
                    }
                }
            }
            raw = str_at(&v, "/@odata.nextLink");
        }
        Ok(sizes)
    }

    /// 对齐 Go GetDetails/driveItemSize：分享根目录 drive item 的 size，返回 (总容量, 已用容量)，
    /// Go 中二者均取该 size。当前统一入口无 GetDetails 分派，先作为私有能力提供
    #[allow(dead_code)]
    async fn space_info(&self) -> Result<(u64, u64), String> {
        let ctx = self.drive_ctx().await?;
        let url = inject_access_token(&drive_path_api_url(&ctx, "/"), &ctx.token);
        let resp = self.do_json(Method::GET, &url, None).await?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        if !(200..300).contains(&status) {
            return Err(format!(
                "获取文件夹详情失败: HTTP {status}: {}",
                truncate(&text, 200)
            ));
        }
        let v: Value =
            serde_json::from_str(&text).map_err(|e| format!("文件夹详情解析失败: {e}"))?;
        let size = v
            .get("size")
            .and_then(|x| x.as_u64().or_else(|| x.as_i64().map(|n| n.max(0) as u64)))
            .unwrap_or(0);
        Ok((size, size))
    }

    /// 对齐 Go MakeDir：drive API POST /children，conflictBehavior=fail
    pub async fn mkdir(&self, parent_fid: &str, name: &str) -> Result<(), String> {
        if name.is_empty() {
            return Err("目录名为空".into());
        }
        let ctx = self.drive_ctx().await?;
        let dir = normalize_rel(parent_fid);
        let url = inject_access_token(
            &format!("{}/children", drive_path_api_url(&ctx, &dir)),
            &ctx.token,
        );
        let body = json!({
            "name": name,
            "folder": {},
            "@microsoft.graph.conflictBehavior": "fail",
        });
        let resp = self.do_json(Method::POST, &url, Some(body)).await?;
        let status = resp.status().as_u16();
        match status {
            200 | 201 => Ok(()),
            409 => Err("同名对象已存在".into()),
            _ => {
                let text = resp.text().await.unwrap_or_default();
                Err(format!(
                    "创建文件夹失败: HTTP {status}: {}",
                    truncate(&text, 200)
                ))
            }
        }
    }

    pub async fn rename(&self, _: &str, _: &Entry, _: &str) -> Result<(), String> {
        Err(UNSUPPORTED.into())
    }
    pub async fn move_entry(&self, _: &str, _: &Entry, _: &str) -> Result<(), String> {
        Err(UNSUPPORTED.into())
    }
    pub async fn copy(&self, _: &str, _: &Entry, _: &str) -> Result<(), String> {
        Err(UNSUPPORTED.into())
    }
    pub async fn remove(&self, _: &str, _: &Entry) -> Result<(), String> {
        Err(UNSUPPORTED.into())
    }

    /// 对齐 Go Put：≤250MB 直接 PUT /content（流式），更大走 upload session 10MB 分片；
    /// 大小未知（size=0）时先落临时文件
    pub async fn put(&self, dst_dir_fid: &str, input: PutInput) -> Result<(), String> {
        let dir = normalize_rel(dst_dir_fid);
        let path = join_path(&dir, &input.name);
        if input.size > 0 {
            return self.put_sized(&path, input.reader, input.size).await;
        }
        let tmp_path = temp_file_path();
        let _guard = TempFileGuard(tmp_path.clone());
        let size = spool_to_temp(input.reader, &tmp_path).await?;
        if size == 0 {
            return self
                .put_sized(&path, Box::pin(tokio::io::empty()), 0)
                .await;
        }
        let f = tokio::fs::File::open(&tmp_path)
            .await
            .map_err(|e| format!("打开临时文件失败: {e}"))?;
        self.put_sized(&path, Box::pin(f), size).await
    }

    async fn put_sized(
        &self,
        path: &str,
        mut reader: Pin<Box<dyn AsyncRead + Send>>,
        size: u64,
    ) -> Result<(), String> {
        let ctx = self.drive_ctx().await?;
        let item_url = drive_path_api_url(&ctx, path);
        if size <= SIMPLE_UPLOAD_LIMIT {
            // 对齐 Go uploadContent：PUT /content?access_token=，ContentLength = size
            let url = inject_access_token(&format!("{item_url}/content"), &ctx.token);
            let body = if size == 0 {
                // 空文件：直接发空 body（Content-Length: 0）
                reqwest::Body::from(Vec::<u8>::new())
            } else {
                reqwest::Body::wrap_stream(ReaderStream::with_capacity(reader, 64 * 1024))
            };
            let resp = self
                .http
                .put(&url)
                .header("Content-Length", size.to_string())
                .body(body)
                .send()
                .await
                .map_err(|e| format!("上传失败: {e}"))?;
            let status = resp.status().as_u16();
            if status == 200 || status == 201 {
                return Ok(());
            }
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("上传失败: HTTP {status}: {}", truncate(&text, 200)));
        }
        // 对齐 Go createUploadInfo（大文件）
        let url = inject_access_token(&format!("{item_url}/createUploadSession"), &ctx.token);
        let body = json!({ "item": { "@microsoft.graph.conflictBehavior": "rename" } });
        let resp = self.do_json(Method::POST, &url, Some(body)).await?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        if !(200..300).contains(&status) {
            return Err(format!(
                "创建上传会话失败: HTTP {status}: {}",
                truncate(&text, 200)
            ));
        }
        let v: Value = serde_json::from_str(&text).map_err(|e| format!("上传会话响应解析失败: {e}"))?;
        let upload_url = str_at(&v, "/uploadUrl");
        if upload_url.is_empty() {
            return Err("上传会话未返回 uploadUrl".into());
        }
        // 对齐 Go uploadToSession：10MB 分片，3 次重试（退避 1s 起）
        let mut finish: u64 = 0;
        while finish < size {
            let byte_size = std::cmp::min(size - finish, UPLOAD_SESSION_CHUNK);
            let mut buf = vec![0u8; byte_size as usize];
            reader
                .read_exact(&mut buf)
                .await
                .map_err(|e| format!("读取上传流失败: {e}"))?;
            put_chunk_with_retry(&self.http, &upload_url, finish, buf, size).await?;
            finish += byte_size;
        }
        Ok(())
    }
}

// ---------------- 辅助函数 ----------------

/// 对齐 Go uploadSessionChunk + retry.Do(Attempts 3, BackOffDelay 1s)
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
                    format!("分片上传服务端错误: {status}")
                } else {
                    format!("分片上传失败: HTTP {status}: {}", truncate(&text, 200))
                };
            }
            Err(e) => last_err = format!("分片上传失败: {e}"),
        }
    }
    Err(last_err)
}

/// 对齐 Go fileToObj
fn row_to_entry(row: &Value, dir: &str, folder_sizes: &HashMap<String, u64>) -> Option<Entry> {
    let name = row
        .get("FileLeafRef")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if name.is_empty() {
        return None;
    }
    let is_dir = match row.get("FSObjType") {
        Some(Value::String(s)) => s.trim() == "1",
        Some(v) => v.as_i64() == Some(1),
        None => false,
    };
    let mut size = match row.get("File_x0020_Size") {
        Some(Value::String(s)) => s.trim().parse::<u64>().unwrap_or(0),
        Some(v) => v.as_u64().unwrap_or(0),
        None => 0,
    };
    if is_dir {
        if let Some(s) = folder_sizes.get(&name) {
            size = *s;
        }
    }
    let unique = row
        .get("UniqueId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let updated_at = row
        .get("Modified.")
        .and_then(|v| v.as_str())
        .and_then(iso_to_ms);
    let sp_item_url = row.get(".spItemUrl").and_then(|v| v.as_str()).unwrap_or("");
    let cdl = row
        .get("@content.downloadUrl")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    Some(Entry {
        fid: join_path(dir, &name),
        name,
        size,
        is_dir,
        updated_at,
        etag: if unique.is_empty() {
            None
        } else {
            Some(unique.clone())
        },
        s3_key_flag: None,
        file_type: None,
        extra: Some(json!({
            "id": unique,
            "sp_item_url": sp_item_url,
            "content_download_url": cdl,
        })),
    })
}

fn extra_str(e: &Entry, key: &str) -> Option<String> {
    e.extra
        .as_ref()
        .and_then(|x| x.get(key))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

fn str_at(v: &Value, pointer: &str) -> String {
    v.pointer(pointer)
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string()
}

/// 目录 fid 归一化为相对分享根目录的路径：""/"0"/"/" → "/"，其余保证以 "/" 开头、无尾 "/"
fn normalize_rel(fid: &str) -> String {
    let f = fid.trim();
    if f.is_empty() || f == "0" || f == "/" {
        return "/".to_string();
    }
    let f = f.trim_end_matches('/');
    if f.is_empty() {
        return "/".to_string();
    }
    if f.starts_with('/') {
        f.to_string()
    } else {
        format!("/{f}")
    }
}

fn join_path(dir: &str, name: &str) -> String {
    if dir.is_empty() || dir == "/" {
        format!("/{name}")
    } else {
        format!("{}/{name}", dir.trim_end_matches('/'))
    }
}

/// 对齐 Go utils.FixAndCleanPath：以 "/" 开头、折叠重复 "/"、处理 "." / ".."
fn clean_path(p: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    format!("/{}", parts.join("/"))
}

/// 对齐 Go drivePathAPIURL
fn drive_path_api_url(ctx: &DriveCtx, path: &str) -> String {
    let full = clean_path(&format!("{}/{}", ctx.root_path, path));
    if full == "/" {
        format!("{}/root", ctx.drive_url)
    } else {
        format!("{}/root:{}:", ctx.drive_url, encode_path(&full))
    }
}

/// 对齐 Go injectAccessToken：把 access_token 写入查询参数
fn inject_access_token(raw: &str, token: &str) -> String {
    if token.is_empty() {
        return raw.to_string();
    }
    let tok = token.strip_prefix("access_token=").unwrap_or(token);
    match url::Url::parse(raw) {
        Ok(mut u) => {
            let pairs: Vec<(String, String)> = u
                .query_pairs()
                .filter(|(k, _)| *k != "access_token")
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            {
                let mut q = u.query_pairs_mut();
                q.clear();
                for (k, v) in &pairs {
                    q.append_pair(k, v);
                }
                q.append_pair("access_token", tok);
            }
            u.to_string()
        }
        Err(_) => raw.to_string(),
    }
}

/// 对齐 Go driveRootPathFromRedirect
fn drive_root_path_from_redirect(redirect: &str, list_url: &str) -> String {
    let id = query_param(redirect, "id").unwrap_or_default();
    if id.is_empty() || list_url.is_empty() || id == list_url {
        return "/".to_string();
    }
    let trimmed = list_url.trim_end_matches('/');
    let prefix = format!("{trimmed}/");
    if id.starts_with(&prefix) {
        clean_path(&id[trimmed.len()..])
    } else {
        "/".to_string()
    }
}

/// 对齐 Go parsePageContext：返回 (listUrl, driveUrl, driveAccessToken)
fn parse_page_context(body: &str) -> Result<(String, String, String), String> {
    let cap = re_page_ctx()
        .captures(body)
        .and_then(|c| c.get(1))
        .ok_or_else(|| "页面中未找到 _spPageContextInfo".to_string())?;
    let v: Value = serde_json::from_str(cap.as_str())
        .map_err(|e| format!("_spPageContextInfo 解析失败: {e}"))?;
    let list_url = v
        .get("listUrl")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let drive = v.get("driveInfo");
    let get = |k: &str| -> String {
        drive
            .and_then(|d| d.get(k))
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string()
    };
    let drive_url = get(".driveUrl");
    let token = get(".driveAccessToken");
    if drive_url.is_empty() {
        return Err("页面上下文中缺少 driveUrl".into());
    }
    if token.is_empty() {
        return Err("页面上下文中缺少 driveAccessToken".into());
    }
    Ok((list_url, drive_url, token))
}

fn re_template() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"templateUrl":"(.*?)""#).unwrap())
}

fn re_page_ctx() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?s)var _spPageContextInfo=(\{.*?\});_spPageContextInfo").unwrap()
    })
}

fn re_input() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?is)<input\b[^>]*>").unwrap())
}

fn re_form() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?is)<form\b[^>]*>").unwrap())
}

fn re_attr() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"(?s)([A-Za-z_:][-A-Za-z0-9_:.]*)\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'>]+))"#)
            .unwrap()
    })
}

/// 解析单个标签的属性（键小写，值做 HTML 实体解码，对齐 html.Parse 行为）
fn tag_attrs(tag: &str) -> HashMap<String, String> {
    let mut m = HashMap::new();
    for cap in re_attr().captures_iter(tag) {
        let key = cap
            .get(1)
            .map(|k| k.as_str().to_ascii_lowercase())
            .unwrap_or_default();
        let val = cap
            .get(2)
            .or_else(|| cap.get(3))
            .or_else(|| cap.get(4))
            .map(|v| v.as_str())
            .unwrap_or("");
        m.entry(key).or_insert_with(|| html_unescape(val));
    }
    m
}

/// 按 id 查找 <input> 的 value（对齐 Go findInputFields）
fn find_input_value(html: &str, id: &str) -> String {
    for m in re_input().find_iter(html) {
        let a = tag_attrs(m.as_str());
        if a.get("id").map(|s| s.as_str()) == Some(id) {
            return a.get("value").cloned().unwrap_or_default();
        }
    }
    String::new()
}

/// 按 id 查找 <form> 的 action
fn find_form_action(html: &str, id: &str) -> String {
    for m in re_form().find_iter(html) {
        let a = tag_attrs(m.as_str());
        if a.get("id").map(|s| s.as_str()) == Some(id) {
            return a.get("action").cloned().unwrap_or_default();
        }
    }
    String::new()
}

/// 常见 HTML 实体解码（&amp; &lt; &gt; &quot; &apos; &#NN; &#xHH;）
fn html_unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let after = &rest[i..];
        let mut consumed = false;
        if let Some(semi) = after.find(';') {
            if semi <= 10 {
                let ent = &after[1..semi];
                let decoded: Option<char> = match ent {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    _ => {
                        if let Some(hex) = ent.strip_prefix("#x").or_else(|| ent.strip_prefix("#X")) {
                            u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
                        } else if let Some(dec) = ent.strip_prefix('#') {
                            dec.parse::<u32>().ok().and_then(char::from_u32)
                        } else {
                            None
                        }
                    }
                };
                if let Some(c) = decoded {
                    out.push(c);
                    rest = &after[semi + 1..];
                    consumed = true;
                }
            }
        }
        if !consumed {
            out.push('&');
            rest = &after[1..];
        }
    }
    out.push_str(rest);
    out
}

fn location_of(h: &HeaderMap) -> String {
    h.get(LOCATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string()
}

/// 汇总所有 Set-Cookie 的 name=value（Go 仅取首个 Set-Cookie 原值，这里取全部更稳妥）
fn collect_set_cookies(h: &HeaderMap) -> String {
    let mut out: Vec<String> = Vec::new();
    for v in h.get_all(SET_COOKIE).iter() {
        if let Ok(s) = v.to_str() {
            let kv = s.split(';').next().unwrap_or("").trim();
            if kv.contains('=') {
                out.push(kv.to_string());
            }
        }
    }
    out.join("; ")
}

fn find_set_cookie(h: &HeaderMap, name: &str) -> String {
    for v in h.get_all(SET_COOKIE).iter() {
        if let Ok(s) = v.to_str() {
            let kv = s.split(';').next().unwrap_or("").trim();
            if let Some((k, val)) = kv.split_once('=') {
                if k.trim() == name && !val.is_empty() {
                    return val.to_string();
                }
            }
        }
    }
    String::new()
}

fn host_with_port(u: &url::Url) -> String {
    let h = u.host_str().unwrap_or("");
    match u.port() {
        Some(p) => format!("{h}:{p}"),
        None => h.to_string(),
    }
}

fn resolve_url(base: &str, loc: &str) -> String {
    if loc.starts_with("http://") || loc.starts_with("https://") {
        return loc.to_string();
    }
    url::Url::parse(base)
        .and_then(|b| b.join(loc))
        .map(|u| u.to_string())
        .unwrap_or_else(|_| loc.to_string())
}

/// 取查询参数（form-urlencoded 解码一次，对齐 Go url.ParseQuery）
fn query_param(u: &str, key: &str) -> Option<String> {
    let q = u.split_once('?').map(|(_, q)| q).unwrap_or("");
    let q = q.split('#').next().unwrap_or("");
    url::form_urlencoded::parse(q.as_bytes())
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v.into_owned())
}

/// 对齐 Go url.QueryUnescape（'+' → 空格，%XX 解码；非法转义原样保留）
fn query_unescape(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = |b: u8| -> Option<u8> {
                    match b {
                        b'0'..=b'9' => Some(b - b'0'),
                        b'a'..=b'f' => Some(b - b'a' + 10),
                        b'A'..=b'F' => Some(b - b'A' + 10),
                        _ => None,
                    }
                };
                match (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                    (Some(h), Some(l)) => {
                        out.push(h * 16 + l);
                        i += 3;
                    }
                    _ => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 对齐 Go url.QueryEscape 后再把 "_"→%5F、"-"→%2D
fn sp_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'~' => out.push(b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 按路径段百分号编码（保留 "/"），对齐 Go utils.EncodePath(path, true)
fn encode_path(p: &str) -> String {
    p.split('/')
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

/// 按字符截断（避免多字节字符边界 panic）
fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n).collect::<String>())
    }
}

// ---------------- 上传辅助：大小未知时落临时文件 ----------------

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn temp_file_path() -> PathBuf {
    std::env::temp_dir().join(format!("openlist-rs-odshare-{}", uuid::Uuid::new_v4()))
}

async fn spool_to_temp(
    mut reader: Pin<Box<dyn AsyncRead + Send>>,
    path: &Path,
) -> Result<u64, String> {
    let mut f = tokio::fs::File::create(path)
        .await
        .map_err(|e| format!("创建临时文件失败: {e}"))?;
    let mut buf = vec![0u8; 256 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = reader
            .read(&mut buf)
            .await
            .map_err(|e| format!("读取上传流失败: {e}"))?;
        if n == 0 {
            break;
        }
        f.write_all(&buf[..n])
            .await
            .map_err(|e| format!("写入临时文件失败: {e}"))?;
        total += n as u64;
    }
    f.flush()
        .await
        .map_err(|e| format!("临时文件落盘失败: {e}"))?;
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_and_join() {
        assert_eq!(normalize_rel(""), "/");
        assert_eq!(normalize_rel("0"), "/");
        assert_eq!(normalize_rel("/a/b/"), "/a/b");
        assert_eq!(normalize_rel("a"), "/a");
        assert_eq!(join_path("/", "x"), "/x");
        assert_eq!(join_path("/a", "x"), "/a/x");
    }

    #[test]
    fn test_escape_unescape() {
        assert_eq!(sp_escape("/personal/a_b-c/Documents"), "%2Fpersonal%2Fa%5Fb%2Dc%2FDocuments");
        assert_eq!(sp_escape("a b"), "a+b");
        assert_eq!(query_unescape("%2Fa%20b+c%E4%B8%AD"), "/a b c中");
        assert_eq!(query_unescape("100%"), "100%");
        assert_eq!(query_unescape("%2F"), "/");
    }

    #[test]
    fn test_drive_root_path() {
        let r = "https://x-my.sharepoint.com/personal/u/_layouts/15/onedrive.aspx?id=%2Fpersonal%2Fu%2FDocuments%2Fshare%2Fsub";
        assert_eq!(drive_root_path_from_redirect(r, "/personal/u/Documents"), "/share/sub");
        assert_eq!(drive_root_path_from_redirect(r, "/personal/u/Documents/share/sub"), "/");
        assert_eq!(drive_root_path_from_redirect(r, "/other"), "/");
    }

    #[test]
    fn test_html_parse() {
        let html = r#"<form method="post" action="/personal/u/_layouts/15/guestaccess.aspx?share=abc&amp;x=1" id="inputForm"><input type="hidden" name="__VIEWSTATE" id="__VIEWSTATE" value="/wEPDw+=" /><input id='__EVENTVALIDATION' value='ev1'></form>"#;
        assert_eq!(find_input_value(html, "__VIEWSTATE"), "/wEPDw+=");
        assert_eq!(find_input_value(html, "__EVENTVALIDATION"), "ev1");
        assert_eq!(
            find_form_action(html, "inputForm"),
            "/personal/u/_layouts/15/guestaccess.aspx?share=abc&x=1"
        );
        assert_eq!(html_unescape("a&#39;b&#x41;&zz;中"), "a'bA&zz;中");
    }

    #[test]
    fn test_inject_token() {
        let u = inject_access_token("https://h/_api/v2.0/drives/x/root:/a%20b:/children?$select=name", "access_token=tok");
        assert!(u.contains("access_token=tok"));
        assert!(u.contains("root:/a%20b:/children"));
    }

    #[test]
    fn test_truncate_utf8() {
        assert_eq!(truncate("中文中文", 2), "中文…");
    }
}
