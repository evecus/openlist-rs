//! Terabox 驱动（对齐 Go 版 drivers/terabox，国际版百度网盘）
//!
//! - Cookie 授权；jsToken 从首页抓取（errno 4000023/450016 时重抓重试）
//! - 下载：official = /api/download + sign（RC4 变种签名）→ 不跟随重定向读 Location（对齐 Go NoRedirectClient）；
//!   crack = /api/filemetas 直接拿 dlink
//! - 上传：locateupload（{url_domain_prefix}-data.terabox.com）→ precreate → 落临时文件后分片
//!   superfile2（4MB 起，>4GB 翻倍；md5 校验；失败重试 5 次）→ create，对齐 Go 版
//! - Entry.fid = fs_id；文件 path 存 extra 供 crack 直链 / 写操作使用

use super::{DownloadInfo, PutInput};
use crate::config::Entry;
use base64::Engine;
use md5::{Digest, Md5};
use reqwest::Client;
use serde_json::{json, Value};
use std::sync::Mutex;

const UA: &str = "terabox;1.37.0.7;PC;PC-Windows;10.0.22631;WindowsTeraBox";
const ACCEPT: &str = "application/json, text/plain, */*";
const INITIAL_CHUNK_SIZE: u64 = 4 << 20; // 4MB
const INITIAL_SIZE_THRESHOLD: u64 = 4 << 30; // 4GB
/// 分片上传重试次数（对齐 Go retry.Attempts(5)）
const PART_RETRY: usize = 5;

/// 可选配置（对齐 Go Addition 的 OrderBy / OrderDirection）
#[derive(Debug, Clone, Default)]
pub struct TeraboxOptions {
    /// name / time / size；空 = 不传 order
    pub order_by: String,
    /// asc / desc
    pub order_direction: String,
}

pub struct Terabox {
    cookie: String,
    download_api: String,
    root_path: String,
    http: Client,
    /// 不跟随重定向（official 直链读 Location）
    http_no_redirect: Client,
    /// jsToken（errno 失效时自动重抓）
    js_token: Mutex<String>,
    /// base_url，errno -6 时按响应头 Url-Domain-Prefix 切换
    base_url: Mutex<String>,
    /// url_domain_prefix（上传 locateupload 域名用，对齐 Go 默认 "jp"）
    url_domain_prefix: Mutex<String>,
    order_by: String,
    order_direction: String,
}

impl Terabox {
    pub fn new(cookie: String, download_api: String, root_path: String) -> Self {
        Terabox {
            cookie,
            download_api: if download_api.is_empty() {
                "official".into()
            } else {
                download_api
            },
            root_path: if root_path.trim().is_empty() || root_path.trim() == "0" {
                "/".into()
            } else {
                root_path.trim().to_string()
            },
            http: Client::new(),
            http_no_redirect: Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap_or_else(|_| Client::new()),
            js_token: Mutex::new(String::new()),
            base_url: Mutex::new("https://www.terabox.com".into()),
            url_domain_prefix: Mutex::new("jp".into()),
            // 对齐 Go 默认值：order_by=name, order_direction=asc
            order_by: "name".into(),
            order_direction: "asc".into(),
        }
    }

    /// 排序配置（对齐 Go Addition.OrderBy / OrderDirection）
    pub fn with_options(mut self, opts: TeraboxOptions) -> Self {
        self.order_by = opts.order_by.trim().to_string();
        self.order_direction = opts.order_direction.trim().to_string();
        self
    }

    /// 从首页 HTML 抓 jsToken（对齐 Go 版 resetJsToken）
    async fn reset_js_token(&self) -> Result<(), String> {
        let base = self.base_url.lock().unwrap().clone();
        let resp = self
            .http
            .get(&base)
            .header("Cookie", &self.cookie)
            .header("Accept", ACCEPT)
            .header("User-Agent", UA)
            .header("Referer", &base)
            .header("X-Requested-With", "XMLHttpRequest")
            .send()
            .await
            .map_err(|e| format!("Terabox 获取 jsToken 失败: {e}"))?;
        let html = resp.text().await.unwrap_or_default();
        let token = get_str_between(
            &html,
            "`function%20fn%28a%29%7Bwindow.jsToken%20%3D%20a%7D%3Bfn%28%22",
            "%22%29`",
        );
        if token.is_empty() {
            return Err("Terabox 未能从首页抓到 jsToken，请检查 cookie 是否有效".into());
        }
        *self.js_token.lock().unwrap() = token;
        Ok(())
    }

    /// 统一请求（对齐 Go 版 request：errno 4000023/450016 重抓 jsToken 重试一次；
    /// errno -6 按 Url-Domain-Prefix 切换 base_url 与 url_domain_prefix 后重试）
    async fn request(
        &self,
        method: reqwest::Method,
        url_or_path: &str,
        query: Option<Vec<(String, String)>>,
        form: Option<Vec<(String, String)>>,
        body: Option<String>,
    ) -> Result<Value, String> {
        let send = |method: reqwest::Method,
                    query: Option<Vec<(String, String)>>,
                    form: Option<Vec<(String, String)>>,
                    body: Option<String>,
                    js_token: String| {
            let base = self.base_url.lock().unwrap().clone();
            let full_url = if url_or_path.starts_with("https://") {
                url_or_path.to_string()
            } else {
                format!("{base}{url_or_path}")
            };
            let mut req = self
                .http
                .request(method, &full_url)
                .header("Cookie", &self.cookie)
                .header("Accept", ACCEPT)
                .header("User-Agent", UA)
                .header("Referer", base)
                .header("X-Requested-With", "XMLHttpRequest")
                .query(&[
                    ("app_id", "250528"),
                    ("web", "1"),
                    ("channel", "dubox"),
                    ("clienttype", "0"),
                    ("jsToken", js_token.as_str()),
                ]);
            if let Some(q) = &query {
                req = req.query(q);
            }
            if let Some(f) = &form {
                req = req.form(f);
            }
            if let Some(b) = &body {
                req = req.header("Content-Type", "text/plain").body(b.clone());
            }
            req
        };
        if self.js_token.lock().unwrap().is_empty() {
            // Go 版 Init 不预抓 jsToken：这里预抓失败不致命，交给 errno 4000023 分支重抓
            let _ = self.reset_js_token().await;
        }
        // MutexGuard 临时值不能活过 .await（future 必须 Send），先取出 clone
        let js_token = self.js_token.lock().unwrap().clone();
        let resp = send(
            method.clone(),
            query.clone(),
            form.clone(),
            body.clone(),
            js_token,
        )
        .send()
        .await
        .map_err(|e| format!("Terabox 请求失败: {e}"))?;
        let prefix = resp
            .headers()
            .get("Url-Domain-Prefix")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let text = resp.text().await.unwrap_or_default();
        let v: Value = serde_json::from_str(&text).unwrap_or(json!({}));
        let errno = v.get("errno").and_then(|e| e.as_i64()).unwrap_or(0);
        if errno == -6 && !prefix.is_empty() {
            let new_base = format!("https://{prefix}.terabox.com");
            let changed = {
                let mut b = self.base_url.lock().unwrap();
                if *b != new_base {
                    *b = new_base;
                    true
                } else {
                    false
                }
            };
            *self.url_domain_prefix.lock().unwrap() = prefix;
            // 防止服务端反复返回同一前缀导致无限递归
            if changed {
                return Box::pin(self.request(method, url_or_path, query, form, body)).await;
            }
            return Ok(v);
        }
        if errno == 4000023 || errno == 450016 {
            self.reset_js_token().await?;
            let js_token = self.js_token.lock().unwrap().clone();
            let resp = send(method, query, form, body, js_token)
                .send()
                .await
                .map_err(|e| format!("Terabox 请求失败: {e}"))?;
            let text = resp.text().await.unwrap_or_default();
            return serde_json::from_str(&text).map_err(|e| format!("Terabox 响应解析失败: {e}"));
        }
        Ok(v)
    }

    pub async fn validate(&self) -> Result<(), String> {
        let v = self
            .request(reqwest::Method::GET, "/api/check/login", None, None, None)
            .await?;
        let errno = v.get("errno").and_then(|e| e.as_i64()).unwrap_or(-1);
        if errno != 0 {
            if errno == 9000 {
                return Err("Terabox 在当前地区不可用".into());
            }
            return Err(format!("Terabox cookie 校验失败 (errno {errno})"));
        }
        Ok(())
    }

    fn resolve(&self, fid: &str) -> String {
        let fid = fid.trim();
        if fid.is_empty() || fid == "0" {
            self.root_path.clone()
        } else {
            fid.to_string()
        }
    }

    /// 分页列目录（对齐 Go 版 getFiles，含 order / desc 排序参数）
    async fn get_files(&self, dir: &str) -> Result<Vec<Value>, String> {
        let mut page = 1;
        let num = 100;
        let mut out = Vec::new();
        loop {
            let mut q: Vec<(String, String)> = vec![("dir".into(), dir.to_string())];
            if !self.order_by.is_empty() {
                q.push(("order".into(), self.order_by.clone()));
                if self.order_direction == "desc" {
                    q.push(("desc".into(), "1".into()));
                }
            }
            q.push(("page".into(), page.to_string()));
            q.push(("num".into(), num.to_string()));
            let v = self
                .request(reqwest::Method::GET, "/api/list", Some(q), None, None)
                .await?;
            let errno = v.get("errno").and_then(|e| e.as_i64()).unwrap_or(-1);
            if errno == 9000 {
                return Err("Terabox 在当前地区不可用".into());
            }
            if errno != 0 {
                return Err(format!("Terabox 列表失败 (errno {errno})"));
            }
            let list = v
                .get("list")
                .and_then(|l| l.as_array())
                .cloned()
                .unwrap_or_default();
            if list.is_empty() {
                break;
            }
            out.extend(list);
            page += 1;
        }
        Ok(out)
    }

    pub async fn list(&self, parent_fid: &str) -> Result<Vec<Entry>, String> {
        let dir = self.resolve(parent_fid);
        let files = self.get_files(&dir).await?;
        let mut out = Vec::new();
        for f in files {
            let name = f
                .get("server_filename")
                .and_then(|n| n.as_str())
                .unwrap_or("")
                .to_string();
            if name.is_empty() {
                continue;
            }
            let is_dir = f.get("isdir").and_then(|d| d.as_i64()) == Some(1);
            let size = f.get("size").and_then(|s| s.as_u64()).unwrap_or(0);
            let fs_id = f
                .get("fs_id")
                .and_then(|i| i.as_i64())
                .unwrap_or(0)
                .to_string();
            let path = f.get("path").and_then(|p| p.as_str()).unwrap_or("").to_string();
            let mtime = f.get("server_mtime").and_then(|m| m.as_i64()).map(|s| s * 1000);
            out.push(Entry {
                fid: fs_id,
                name,
                size: if is_dir { 0 } else { size },
                is_dir,
                updated_at: mtime,
                etag: None,
                s3_key_flag: None,
                file_type: None,
                extra: Some(json!({ "path": path })),
            });
        }
        Ok(out)
    }

    fn file_path(&self, e: &Entry) -> String {
        e.extra
            .as_ref()
            .and_then(|x| x.get("path"))
            .and_then(|p| p.as_str())
            .unwrap_or("")
            .to_string()
    }

    /// RC4 变种签名（对齐 Go 版 sign）
    fn rc4_sign(s1: &str, s2: &str) -> String {
        let mut a = [0u32; 256];
        let mut p = [0u32; 256];
        let s1b = s1.as_bytes();
        let v = s1b.len();
        for q in 0..256 {
            a[q] = if v == 0 { 0 } else { s1b[q % v] as u32 };
            p[q] = q as u32;
        }
        let mut u = 0u32;
        for q in 0..256 {
            u = (u + p[q] + a[q]) % 256;
            p.swap(q, u as usize);
        }
        let mut o: Vec<u8> = Vec::with_capacity(s2.len());
        let (mut i, mut u2) = (0u32, 0u32);
        for ch in s2.bytes() {
            i = (i + 1) % 256;
            u2 = (u2 + p[i as usize]) % 256;
            p.swap(i as usize, u2 as usize);
            let k = p[((p[i as usize] + p[u2 as usize]) % 256) as usize];
            o.push(ch ^ (k as u8));
        }
        base64::engine::general_purpose::STANDARD.encode(o)
    }

    async fn gen_sign(&self) -> Result<String, String> {
        let v = self
            .request(reqwest::Method::GET, "/api/home/info", None, None, None)
            .await?;
        let sign3 = v
            .pointer("/data/sign3")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string();
        let sign1 = v
            .pointer("/data/sign1")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string();
        if sign3.is_empty() {
            return Err("Terabox /api/home/info 未返回 sign3".into());
        }
        Ok(Self::rc4_sign(&sign3, &sign1))
    }

    pub async fn download(&self, e: &Entry) -> Result<DownloadInfo, String> {
        if e.is_dir {
            return Err("目录无法下载".into());
        }
        if self.download_api == "crack" {
            // /api/filemetas 直链
            let path = self.file_path(e);
            if path.is_empty() {
                return Err("Terabox crack 直链需要文件 path（请重新刷新目录）".into());
            }
            let target = serde_json::to_string(&vec![path]).unwrap_or_default();
            let v = self
                .request(
                    reqwest::Method::GET,
                    "/api/filemetas",
                    Some(vec![
                        ("target".into(), target),
                        ("dlink".into(), "1".into()),
                        ("origin".into(), "dlna".into()),
                    ]),
                    None,
                    None,
                )
                .await?;
            let url = v
                .pointer("/info/0/dlink")
                .and_then(|u| u.as_str())
                .unwrap_or("")
                .to_string();
            if url.is_empty() {
                return Err("Terabox 未返回 dlink".into());
            }
            return Ok(DownloadInfo {
                url,
                headers: vec![("User-Agent".into(), UA.into())],
                proxy: true,
                local_path: None,
                ..Default::default()
            });
        }
        // official：/api/download + sign → 不跟随重定向，读 Location（对齐 Go linkOfficial）
        let sign = self.gen_sign().await?;
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let v = self
            .request(
                reqwest::Method::GET,
                "/api/download",
                Some(vec![
                    ("type".into(), "dlink".into()),
                    ("fidlist".into(), format!("[{}]", e.fid)),
                    ("sign".into(), sign),
                    ("vip".into(), "2".into()),
                    ("timestamp".into(), ts.to_string()),
                ]),
                None,
                None,
            )
            .await?;
        let dlink = v
            .pointer("/dlink/0/dlink")
            .and_then(|u| u.as_str())
            .unwrap_or("")
            .to_string();
        if dlink.is_empty() {
            let errno = v.get("errno").and_then(|x| x.as_i64()).unwrap_or(0);
            return Err(format!("Terabox fid {} 未返回 dlink (errno {errno})", e.fid));
        }
        let resp = self
            .http_no_redirect
            .get(&dlink)
            .header("Cookie", &self.cookie)
            .header("User-Agent", UA)
            .send()
            .await
            .map_err(|e| format!("Terabox 解析直链失败: {e}"))?;
        let status = resp.status();
        let location = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|l| l.to_str().ok())
            .unwrap_or("")
            .to_string();
        // 只取响应头，不读 body（drop 即关闭连接）
        drop(resp);
        let url = if !location.is_empty() {
            location
        } else if status.is_success() {
            // 没有重定向：dlink 本身即可下载（Go 此时会得到空 URL，这里兜底用 dlink）
            dlink
        } else {
            return Err(format!("Terabox 解析直链失败 (HTTP {})", status.as_u16()));
        };
        Ok(DownloadInfo {
            url,
            headers: vec![("User-Agent".into(), UA.into())],
            proxy: true,
            local_path: None,
            ..Default::default()
        })
    }

    pub async fn mkdir(&self, parent_fid: &str, name: &str) -> Result<(), String> {
        let path = join_path(&self.resolve(parent_fid), name);
        let v = self
            .request(
                reqwest::Method::POST,
                "/api/create",
                Some(vec![("a".into(), "commit".into())]),
                Some(vec![
                    ("path".into(), path),
                    ("isdir".into(), "1".into()),
                    ("block_list".into(), "[]".into()),
                ]),
                None,
            )
            .await?;
        let errno = v.get("errno").and_then(|e| e.as_i64()).unwrap_or(-1);
        if errno != 0 {
            return Err(format!("Terabox 创建文件夹失败 (errno {errno})"));
        }
        Ok(())
    }

    /// 对齐 Go manage：filelist 经 JSON 序列化（正确转义）后 encodeURIComponent
    async fn manage(&self, opera: &str, filelist: Value) -> Result<(), String> {
        let marshal =
            serde_json::to_string(&filelist).map_err(|e| format!("Terabox 序列化 filelist 失败: {e}"))?;
        let data = format!("async=0&filelist={}&ondup=newcopy", urlencode(&marshal));
        let v = self
            .request(
                reqwest::Method::POST,
                "/api/filemanager",
                Some(vec![
                    ("onnest".into(), "fail".into()),
                    ("opera".into(), opera.into()),
                ]),
                None,
                Some(data),
            )
            .await?;
        let errno = v.get("errno").and_then(|e| e.as_i64()).unwrap_or(-1);
        if errno != 0 {
            return Err(format!("Terabox 操作失败 (errno {errno})"));
        }
        Ok(())
    }

    fn require_path(&self, e: &Entry) -> Result<String, String> {
        let path = self.file_path(e);
        if path.is_empty() {
            return Err("Terabox 缺少文件 path（请重新刷新目录）".into());
        }
        Ok(path)
    }

    pub async fn rename(&self, _parent_fid: &str, e: &Entry, new_name: &str) -> Result<(), String> {
        let path = self.require_path(e)?;
        self.manage("rename", json!([{ "path": path, "newname": new_name }]))
            .await
    }

    pub async fn move_entry(
        &self,
        _parent_fid: &str,
        e: &Entry,
        dst_dir_fid: &str,
    ) -> Result<(), String> {
        let path = self.require_path(e)?;
        let dest = self.resolve(dst_dir_fid);
        self.manage(
            "move",
            json!([{ "path": path, "dest": dest, "newname": e.name }]),
        )
        .await
    }

    pub async fn copy(
        &self,
        _parent_fid: &str,
        e: &Entry,
        dst_dir_fid: &str,
    ) -> Result<(), String> {
        let path = self.require_path(e)?;
        let dest = self.resolve(dst_dir_fid);
        self.manage(
            "copy",
            json!([{ "path": path, "dest": dest, "newname": e.name }]),
        )
        .await
    }

    pub async fn remove(&self, _parent_fid: &str, e: &Entry) -> Result<(), String> {
        let path = self.require_path(e)?;
        self.manage("delete", json!([path])).await
    }

    /// 上传单个分片（对齐 Go post_multipart：经 request 公共头/公共 query（含 jsToken），
    /// method/path/uploadid/partseq 放 query），返回服务端 md5
    async fn upload_part(
        &self,
        host: &str,
        path_enc: &str,
        upload_id: &str,
        partseq: usize,
        file_name: &str,
        data: &[u8],
    ) -> Result<String, String> {
        let url = format!("https://{host}/rest/2.0/pcs/superfile2");
        let js_token = self.js_token.lock().unwrap().clone();
        let base = self.base_url.lock().unwrap().clone();
        let partseq_s = partseq.to_string();
        let form = reqwest::multipart::Form::new().part(
            "file",
            reqwest::multipart::Part::bytes(data.to_vec()).file_name(file_name.to_string()),
        );
        let resp = self
            .http
            .post(&url)
            .header("Cookie", &self.cookie)
            .header("Accept", ACCEPT)
            .header("User-Agent", UA)
            .header("Referer", base)
            .header("X-Requested-With", "XMLHttpRequest")
            .query(&[
                ("app_id", "250528"),
                ("web", "1"),
                ("channel", "dubox"),
                ("clienttype", "0"),
                ("jsToken", js_token.as_str()),
            ])
            .query(&[
                ("method", "upload"),
                ("path", path_enc),
                ("uploadid", upload_id),
                ("partseq", partseq_s.as_str()),
            ])
            .multipart(form)
            .send()
            .await
            .map_err(|e| format!("Terabox 分片上传失败: {e}"))?;
        let text = resp.text().await.unwrap_or_default();
        let v: Value = serde_json::from_str(&text).unwrap_or(json!({}));
        let errno = v.get("errno").and_then(|e| e.as_i64()).unwrap_or(0);
        if errno == 4000023 || errno == 450016 {
            // 对齐 Go request：jsToken 失效时重抓，由外层重试
            let _ = self.reset_js_token().await;
            return Err(format!("Terabox 分片 {partseq} jsToken 失效 (errno {errno})"));
        }
        Ok(v.get("md5").and_then(|m| m.as_str()).unwrap_or("").to_string())
    }

    pub async fn put(&self, dst_dir_fid: &str, input: PutInput) -> Result<(), String> {
        use tokio::io::AsyncReadExt;
        let target_path = self.resolve(dst_dir_fid);
        let raw_path = join_path(&target_path, &input.name);
        let file_name = input.name.clone();

        // 0. locateupload（对齐 Go：https://{url_domain_prefix}-data.terabox.com）
        let prefix = self.url_domain_prefix.lock().unwrap().clone();
        let locate_url =
            format!("https://{prefix}-data.terabox.com/rest/2.0/pcs/file?method=locateupload");
        let locate = self
            .http
            .get(&locate_url)
            .header("User-Agent", UA)
            .send()
            .await
            .map_err(|e| format!("Terabox locateupload 失败: {e}"))?;
        let locate_v: Value = locate
            .json()
            .await
            .map_err(|e| format!("Terabox locateupload 解析失败: {e}"))?;
        let upload_host = locate_v
            .get("host")
            .and_then(|h| h.as_str())
            .unwrap_or("")
            .to_string();
        if upload_host.is_empty() {
            return Err(format!("Terabox locateupload 未返回 host: {locate_v}"));
        }

        // 落临时文件（对齐 Go CacheFullAndWriter），不整份读入内存
        let tmp_path = std::env::temp_dir()
            .join(format!("openlist-rs-terabox-{}", uuid::Uuid::new_v4()));
        let _guard = TempFileGuard(tmp_path.clone());
        let stream_size = spool_to_temp(input.reader, &tmp_path).await?;

        // 1. precreate
        let block_list = if stream_size > INITIAL_CHUNK_SIZE {
            "[\"5910a591dd8fc18c32a8f3df4fdc1761\",\"a5fc157d78e6ad1c7e114b056c92821e\"]"
        } else {
            "[\"5910a591dd8fc18c32a8f3df4fdc1761\"]"
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let pre = self
            .request(
                reqwest::Method::POST,
                "/api/precreate",
                None,
                Some(vec![
                    ("path".into(), raw_path.clone()),
                    ("autoinit".into(), "1".into()),
                    ("target_path".into(), target_path.clone()),
                    ("block_list".into(), block_list.into()),
                    ("local_mtime".into(), now.to_string()),
                    ("file_limit_switch_v34".into(), "true".into()),
                ]),
                None,
            )
            .await?;
        let pre_errno = pre.get("errno").and_then(|e| e.as_i64()).unwrap_or(-1);
        if pre_errno != 0 {
            return Err(format!("Terabox precreate 失败 (errno {pre_errno})"));
        }
        if pre.get("return_type").and_then(|r| r.as_i64()) == Some(2) {
            // 秒传成功
            return Ok(());
        }
        let upload_id = pre
            .get("uploadid")
            .and_then(|u| u.as_str())
            .unwrap_or("")
            .to_string();
        if upload_id.is_empty() {
            return Err("Terabox precreate 未返回 uploadid".into());
        }

        // 2. 分片上传（对齐 Go calculateChunkSize / md5 校验 / retry 5 次）
        let path_enc = urlencode(&raw_path); // Go: encodeURIComponent(rawPath) 放 query
        let chunk_size = calculate_chunk_size(stream_size).max(1);
        let count = std::cmp::max(1, stream_size.div_ceil(chunk_size)) as usize;
        let mut f = tokio::fs::File::open(&tmp_path)
            .await
            .map_err(|e| format!("Terabox 打开临时文件失败: {e}"))?;
        let mut left = stream_size;
        let mut upload_block_list: Vec<String> = Vec::with_capacity(count);
        for partseq in 0..count {
            let byte_size = std::cmp::min(left, chunk_size);
            left -= byte_size;
            let mut byte_data = vec![0u8; byte_size as usize];
            if byte_size > 0 {
                f.read_exact(&mut byte_data)
                    .await
                    .map_err(|e| format!("Terabox 读取临时文件失败: {e}"))?;
            }
            let mut h = Md5::new();
            h.update(&byte_data);
            let local_md5 = hex::encode(h.finalize());
            let mut last_err = String::new();
            let mut ok = false;
            for attempt in 0..PART_RETRY {
                if attempt > 0 {
                    // retry-go 默认 100ms 固定间隔
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
                match self
                    .upload_part(&upload_host, &path_enc, &upload_id, partseq, &file_name, &byte_data)
                    .await
                {
                    Ok(rsp_md5) if rsp_md5 == local_md5 => {
                        ok = true;
                        break;
                    }
                    Ok(rsp_md5) => {
                        last_err = format!(
                            "Terabox 分片 {partseq} md5 校验不一致（本地 {local_md5} / 服务端 {rsp_md5}）"
                        );
                    }
                    Err(e) => last_err = e,
                }
            }
            if !ok {
                return Err(last_err);
            }
            upload_block_list.push(local_md5);
        }

        // 3. create
        let block_str = serde_json::to_string(&upload_block_list).unwrap_or_default();
        let create = self
            .request(
                reqwest::Method::POST,
                "/api/create",
                Some(vec![
                    ("isdir".into(), "0".into()),
                    ("rtype".into(), "1".into()),
                ]),
                Some(vec![
                    ("path".into(), raw_path),
                    ("size".into(), stream_size.to_string()),
                    ("uploadid".into(), upload_id),
                    ("target_path".into(), target_path),
                    ("block_list".into(), block_str),
                    ("local_mtime".into(), now.to_string()),
                ]),
                None,
            )
            .await?;
        let create_errno = create.get("errno").and_then(|e| e.as_i64()).unwrap_or(-1);
        if create_errno != 0 {
            return Err(format!("Terabox create 失败 (errno {create_errno})"));
        }
        Ok(())
    }
}

/// 对齐 Go calculateChunkSize：<4MB 用文件大小；>4GB 时分片与阈值同步翻倍
fn calculate_chunk_size(stream_size: u64) -> u64 {
    let mut chunk = INITIAL_CHUNK_SIZE;
    let mut threshold = INITIAL_SIZE_THRESHOLD;
    if stream_size < chunk {
        return stream_size;
    }
    while stream_size > threshold {
        chunk <<= 1;
        threshold <<= 1;
    }
    chunk
}

/// 对齐 Go stdpath.Join(dir, name)
fn join_path(dir: &str, name: &str) -> String {
    format!("{}/{}", dir.trim_end_matches('/'), name.trim_matches('/'))
}

/// 临时文件守卫：Drop 时删除
struct TempFileGuard(std::path::PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// 把上传流落到临时文件，返回实际字节数
async fn spool_to_temp(
    mut reader: std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>,
    path: &std::path::Path,
) -> Result<u64, String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut f = tokio::fs::File::create(path)
        .await
        .map_err(|e| format!("Terabox 创建临时文件失败: {e}"))?;
    let mut buf = vec![0u8; 256 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = reader
            .read(&mut buf)
            .await
            .map_err(|e| format!("读上传流失败: {e}"))?;
        if n == 0 {
            break;
        }
        f.write_all(&buf[..n])
            .await
            .map_err(|e| format!("Terabox 写临时文件失败: {e}"))?;
        total += n as u64;
    }
    f.flush()
        .await
        .map_err(|e| format!("Terabox 临时文件落盘失败: {e}"))?;
    Ok(total)
}

fn get_str_between(raw: &str, start: &str, end: &str) -> String {
    let s = match raw.find(start) {
        Some(i) => &raw[i + start.len()..],
        None => return String::new(),
    };
    match s.find(end) {
        Some(j) => s[..j].to_string(),
        None => String::new(),
    }
}

/// 对齐 Go encodeURIComponent（url.QueryEscape 后 + → %20）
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_chunk_size() {
        assert_eq!(calculate_chunk_size(100), 100);
        assert_eq!(calculate_chunk_size(4 << 20), 4 << 20);
        assert_eq!(calculate_chunk_size(4 << 30), 4 << 20);
        assert_eq!(calculate_chunk_size((4 << 30) + 1), 8 << 20);
    }

    #[test]
    fn test_filelist_escape() {
        let v = json!([{ "path": "/a\"b\\c", "newname": "x\"y" }]);
        let s = serde_json::to_string(&v).unwrap();
        let back: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(back[0]["path"], "/a\"b\\c");
        assert_eq!(back[0]["newname"], "x\"y");
    }
}
