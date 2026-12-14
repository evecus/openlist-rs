//! 夸克开放平台驱动（对齐 Go 版 OpenList 4.2.10 drivers/quark_open）
//!
//! - 授权：refresh_token + app_id + sign_key，access_token 在线刷新（driver_txt=quarkyun_oa）
//! - 签名：x-pan-token = sha256(method & pathname & timestamp & signKey)
//! - Init：GET /open/v1/user/info（保存 user_id，上传 proof 需要）
//! - 列目录：POST /open/v1/file/list（filename / file_type="0" / last_page / next_query_cursor）
//! - 直链：POST /open/v1/file/get_download_url，下载需带 Cookie x_pan_client_id / x_pan_access_token
//! - 写操作：/open/v1/dir、/open/v1/file/{rename,move,delete}
//! - 上传：upload_pre（md5+sha1+proof v1）→ get_upload_urls → OSS PUT 分片 → upload_finish

use super::DownloadInfo;
use crate::config::{Credential, Entry, Store};
use base64::Engine;
use md5::Md5;
use reqwest::{Client, Method};
use serde_json::{json, Value};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use uuid::Uuid;

const API: &str = "https://open-api-drive.quark.cn";
const ONLINE_REFRESH: &str = "https://api.oplist.org/quarkyun/renewapi";
const UA: &str = "go-resty/3.0.0-beta.1 (https://resty.dev)";

pub struct QuarkOpen {
    account_id: String,
    http: Client,
    refresh_token: Mutex<String>,
    access_token: Mutex<String>,
    app_id: String,
    sign_key: String,
    use_online_api: bool,
    api_address: String,
    /// 对齐 Go conf.userId：Init 时由 /open/v1/user/info 取得，上传 proof_seed1 需要
    user_id: Mutex<String>,
    store: Arc<Store>,
}

impl QuarkOpen {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        account_id: &str,
        refresh_token: String,
        access_token: String,
        app_id: String,
        sign_key: String,
        use_online_api: bool,
        api_address: String,
        store: Arc<Store>,
    ) -> Self {
        QuarkOpen {
            account_id: account_id.to_string(),
            http: Client::new(),
            refresh_token: Mutex::new(refresh_token),
            access_token: Mutex::new(access_token),
            app_id,
            sign_key,
            use_online_api,
            api_address: if api_address.is_empty() {
                ONLINE_REFRESH.to_string()
            } else {
                api_address
            },
            user_id: Mutex::new(String::new()),
            store,
        }
    }

    fn save_tokens(&self, refresh: &str, access: &str) {
        *self.refresh_token.lock().unwrap() = refresh.to_string();
        *self.access_token.lock().unwrap() = access.to_string();
        let (r, a) = (refresh.to_string(), access.to_string());
        let id = self.account_id.clone();
        self.store.update_credential(&id, |cred| {
            if let Credential::QuarkOpen {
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

    /// 对齐 Go generateAuthCookie()
    fn auth_cookie(&self) -> String {
        let access = self.access_token.lock().unwrap().clone();
        format!(
            "x_pan_client_id={}; x_pan_access_token={}",
            self.app_id, access
        )
    }

    /// method & pathname & timestamp & signKey -> sha256 hex（对齐 Go generateReqSign）
    /// 返回 (timestamp, x-pan-token, req_id)
    fn generate_req_sign(&self, method: &str, pathname: &str) -> (String, String, String) {
        let tm = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
            .to_string();
        let token_data = format!("{method}&{pathname}&{tm}&{}", self.sign_key);
        let hash = Sha256::digest(token_data.as_bytes());
        let token = hex::encode(hash);
        let req_id = Uuid::new_v4().to_string();
        (tm, token, req_id)
    }

    /// 对齐 Go refreshToken()：首次失败后再重试 3 次，成功后持久化
    async fn refresh_token(&self) -> Result<(), String> {
        if !self.use_online_api || self.api_address.is_empty() {
            return Err(
                "夸克 Open 本地刷新 token 尚未实现，请启用在线 API（use_online_api）".into(),
            );
        }
        let mut last_err = String::new();
        for _ in 0..4 {
            match self.refresh_token_once().await {
                Ok((refresh, access)) => {
                    self.save_tokens(&refresh, &access);
                    return Ok(());
                }
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }

    /// 对齐 Go _refreshToken()：GET {api_address}?refresh_ui=&server_use=true&driver_txt=quarkyun_oa
    async fn refresh_token_once(&self) -> Result<(String, String), String> {
        let rt = self.refresh_token.lock().unwrap().clone();
        let resp = self
            .http
            .get(&self.api_address)
            .query(&[
                ("refresh_ui", rt.as_str()),
                ("server_use", "true"),
                ("driver_txt", "quarkyun_oa"),
            ])
            .send()
            .await
            .map_err(|e| format!("刷新夸克 Open token 失败: {e}"))?;
        let v: Value = resp
            .json()
            .await
            .map_err(|e| format!("刷新响应解析失败: {e}"))?;
        let get = |k: &str| -> String {
            v.get(k)
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string()
        };
        let refresh = get("refresh_token");
        let access = get("access_token");
        if refresh.is_empty() || access.is_empty() {
            let msg = get("text");
            if !msg.is_empty() {
                return Err(format!("刷新夸克 Open token 失败: {msg}"));
            }
            return Err(
                "刷新夸克 Open token 失败: 在线 API 返回空 token，refresh_token 可能有误".into(),
            );
        }
        Ok((refresh, access))
    }

    async fn request(
        &self,
        method: Method,
        pathname: &str,
        body: Option<Value>,
        retried: bool,
    ) -> Result<Value, String> {
        self.request_with_sign(method, pathname, body, None, retried)
            .await
    }

    /// 对齐 Go request()：可传入手动签名（upload_pre 的 proof 依赖 x-pan-token）
    async fn request_with_sign(
        &self,
        method: Method,
        pathname: &str,
        body: Option<Value>,
        sign: Option<(String, String, String)>,
        retried: bool,
    ) -> Result<Value, String> {
        let (tm, token, req_id) = match sign {
            Some(s) => s,
            None => self.generate_req_sign(method.as_str(), pathname),
        };
        let access = self.access_token.lock().unwrap().clone();
        let url = format!("{API}{pathname}");
        let mut req = self
            .http
            .request(method.clone(), &url)
            .header("Accept", "application/json, text/plain, */*")
            .header("User-Agent", UA)
            .header("x-pan-tm", &tm)
            .header("x-pan-token", &token)
            .header("x-pan-client-id", &self.app_id)
            .query(&[("req_id", req_id.as_str()), ("access_token", access.as_str())]);
        if let Some(b) = &body {
            req = req.json(b);
        }
        let resp = req.send().await.map_err(|e| format!("请求失败: {e}"))?;
        let http_status = resp.status().as_u16();
        let text = resp
            .text()
            .await
            .map_err(|e| format!("读取响应失败: {e}"))?;
        let v: Value = serde_json::from_str(&text)
            .map_err(|e| format!("响应解析失败(HTTP {http_status}): {e}"))?;
        let status = v.get("status").and_then(|s| s.as_i64()).unwrap_or(0);
        let errno = v.get("errno").and_then(|e| e.as_i64()).unwrap_or(0);
        let err_info = v
            .get("error_info")
            .or_else(|| v.get("errorInfo"))
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        // token 过期：刷新后用新签名重试一次（对齐 Go：重试时不复用手动签名）
        if status == -1
            && (errno == 11001 || (errno == 14001 && err_info.contains("access_token")))
            && !retried
        {
            self.refresh_token().await?;
            return Box::pin(self.request_with_sign(method, pathname, body, None, true)).await;
        }
        if http_status >= 400 || status >= 400 || errno != 0 {
            return Err(if err_info.is_empty() {
                format!(
                    "夸克 Open 接口错误(http={http_status}, status={status}, errno={errno})"
                )
            } else {
                err_info
            });
        }
        Ok(v)
    }

    /// 对齐 Go Init()：GET /open/v1/user/info 取 user_id
    async fn fetch_user_id(&self) -> Result<String, String> {
        let v = self
            .request(Method::GET, "/open/v1/user/info", None, false)
            .await?;
        let uid = match v.pointer("/data/user_id") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            _ => String::new(),
        };
        if uid.is_empty() {
            return Err("夸克 Open 获取用户 ID 失败".into());
        }
        *self.user_id.lock().unwrap() = uid.clone();
        Ok(uid)
    }

    async fn ensure_user_id(&self) -> Result<String, String> {
        let cur = self.user_id.lock().unwrap().clone();
        if !cur.is_empty() {
            return Ok(cur);
        }
        self.fetch_user_id().await
    }

    pub async fn validate(&self) -> Result<(), String> {
        if self.refresh_token.lock().unwrap().is_empty() {
            return Err("refresh_token 不能为空".into());
        }
        if self.app_id.is_empty() || self.sign_key.is_empty() {
            return Err("app_id 与 sign_key 不能为空".into());
        }
        if self.access_token.lock().unwrap().is_empty() {
            self.refresh_token().await?;
        }
        self.fetch_user_id().await?;
        Ok(())
    }

    /// 对齐 Go GetFiles()：按 last_page 结束、next_query_cursor 翻页
    pub async fn list(&self, parent_fid: &str) -> Result<Vec<Entry>, String> {
        let parent = if parent_fid.is_empty() {
            "0"
        } else {
            parent_fid
        };
        let mut files = Vec::new();
        let mut cursor: Option<Value> = None;
        loop {
            let mut body = json!({
                "parent_fid": parent,
                "size": 100,
                "sort": "file_name:asc",
            });
            if let Some(c) = &cursor {
                body["query_cursor"] = c.clone();
            }
            let resp = self
                .request(Method::POST, "/open/v1/file/list", Some(body), false)
                .await?;
            let list = resp
                .pointer("/data/file_list")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            for f in &list {
                // Go: IsFolder = file_type == "0"（字符串）；兼容数字形式
                let is_dir = match f.get("file_type") {
                    Some(Value::String(s)) => s == "0",
                    Some(Value::Number(n)) => n.as_i64() == Some(0),
                    _ => false,
                };
                let size = f
                    .get("size")
                    .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|x| x.max(0) as u64)))
                    .unwrap_or(0);
                files.push(Entry {
                    fid: f
                        .get("fid")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    name: f
                        .get("filename")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    size,
                    is_dir,
                    updated_at: f
                        .get("updated_at")
                        .and_then(|v| v.as_i64())
                        .or_else(|| f.get("l_updated_at").and_then(|v| v.as_i64())),
                    etag: None,
                    s3_key_flag: None,
                    file_type: None,
                    extra: None,
                });
            }
            let last_page = resp
                .pointer("/data/last_page")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            if last_page {
                break;
            }
            let next = resp
                .pointer("/data/next_query_cursor")
                .cloned()
                .unwrap_or(Value::Null);
            let token = next
                .get("token")
                .and_then(|t| t.as_str())
                .unwrap_or("")
                .to_string();
            // 防御：非末页却没有游标 token 时，Go 会以相同请求死循环，这里直接结束
            if token.is_empty() {
                break;
            }
            cursor = Some(next);
        }
        Ok(files)
    }

    /// 对齐 Go Link()：POST /open/v1/file/get_download_url，下载需带鉴权 Cookie
    pub async fn download(&self, e: &Entry) -> Result<DownloadInfo, String> {
        if e.is_dir {
            return Err("目录无法下载".into());
        }
        let v = self
            .request(
                Method::POST,
                "/open/v1/file/get_download_url",
                Some(json!({ "fid": e.fid })),
                false,
            )
            .await?;
        let dl = v
            .pointer("/data/download_url")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        if dl.is_empty() {
            return Err("夸克 Open 未返回下载直链".into());
        }
        Ok(DownloadInfo {
            url: dl,
            headers: vec![("Cookie".to_string(), self.auth_cookie())],
            proxy: true,
            local_path: None,
            ..Default::default()
        })
    }

    /// 对齐 Go MakeDir()：POST /open/v1/dir {dir_path, pdir_fid}
    pub async fn mkdir(&self, parent_fid: &str, name: &str) -> Result<(), String> {
        let body = json!({
            "dir_path": name,
            "pdir_fid": parent_fid,
        });
        self.request(Method::POST, "/open/v1/dir", Some(body), false)
            .await?;
        Ok(())
    }

    /// 对齐 Go Rename()：{fid, file_name, conflict_mode: "REUSE"}
    pub async fn rename(&self, _p: &str, e: &Entry, new_name: &str) -> Result<(), String> {
        let body = json!({
            "fid": e.fid,
            "file_name": new_name,
            "conflict_mode": "REUSE",
        });
        self.request(Method::POST, "/open/v1/file/rename", Some(body), false)
            .await?;
        Ok(())
    }

    /// 对齐 Go Move()：{action_type: 1, fid_list, to_pdir_fid}
    pub async fn move_entry(&self, _p: &str, e: &Entry, dst: &str) -> Result<(), String> {
        let body = json!({
            "action_type": 1,
            "fid_list": [e.fid],
            "to_pdir_fid": dst,
        });
        self.request(Method::POST, "/open/v1/file/move", Some(body), false)
            .await?;
        Ok(())
    }

    pub async fn copy(&self, _p: &str, _e: &Entry, _d: &str) -> Result<(), String> {
        Err("夸克 Open 不支持复制".into())
    }

    /// 对齐 Go Remove()：{action_type: 1, fid_list}
    pub async fn remove(&self, _p: &str, e: &Entry) -> Result<(), String> {
        let body = json!({
            "action_type": 1,
            "fid_list": [e.fid],
        });
        self.request(Method::POST, "/open/v1/file/delete", Some(body), false)
            .await?;
        Ok(())
    }

    /// 对齐 Go Put()：md5+sha1 → upload_pre（proof v1，手动签名）→ 秒传判断
    /// → get_upload_urls → 逐片 OSS PUT（重试 3 次，退避 1s/2s）→ upload_finish。
    /// proof 需要随机区间读取、分片重试需要重读 → 先落临时文件边写边算 hash。
    pub async fn put(&self, dst_dir_fid: &str, input: super::PutInput) -> Result<(), String> {
        let tmp_path = temp_file_path();
        let _guard = TempFileGuard(tmp_path.clone());
        let (size, md5_str, sha1_str) = spool_md5_sha1(input.reader, &tmp_path).await?;
        let mime = mime_of(&input.name);
        let user_id = self.ensure_user_id().await?;

        // pre：对齐 Go upPre()，签名手动生成以便 proof_seed1 使用同一 x-pan-token
        let api_path = "/open/v1/file/upload_pre";
        let (tm, x_pan_token, req_id) = self.generate_req_sign("POST", api_path);
        let proof_seed1 = md5_hex(&format!("{user_id}{x_pan_token}"));
        let proof_seed2 = md5_hex(&size.to_string());
        let proof_code1 = proof_code(&tmp_path, &proof_seed1, size).await?;
        let proof_code2 = proof_code(&tmp_path, &proof_seed2, size).await?;
        let now = now_ms();
        let pre_body = json!({
            "file_name": input.name,
            "size": size,
            "format_type": mime,
            "md5": md5_str,
            "sha1": sha1_str,
            "l_created_at": now,
            "l_updated_at": now,
            "pdir_fid": dst_dir_fid,
            "same_path_reuse": true,
            "proof_version": "v1",
            "proof_seed1": proof_seed1,
            "proof_seed2": proof_seed2,
            "proof_code1": proof_code1,
            "proof_code2": proof_code2,
        });
        let pre = self
            .request_with_sign(
                Method::POST,
                api_path,
                Some(pre_body),
                Some((tm, x_pan_token, req_id)),
                false,
            )
            .await?;
        // 秒传
        if pre
            .pointer("/data/finish")
            .and_then(|x| x.as_bool())
            .unwrap_or(false)
        {
            return Ok(());
        }
        let task_id = pre
            .pointer("/data/task_id")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        if task_id.is_empty() {
            return Err("夸克 Open 预上传未返回 task_id".into());
        }
        let part_size = pre
            .pointer("/data/part_size")
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
        if part_size == 0 && size > 0 {
            return Err("夸克 Open 预上传未返回有效 part_size".into());
        }

        // part info：对齐 Go _getPartInfo()，(part_number 从 1 开始, part_size)
        let mut part_info: Vec<(u64, u64)> = Vec::new();
        let mut left = size;
        let mut number: u64 = 1;
        while left > 0 {
            let s = part_size.min(left);
            part_info.push((number, s));
            left -= s;
            number += 1;
        }
        let part_info_json: Vec<Value> = part_info
            .iter()
            .map(|&(n, s)| json!({ "part_number": n, "part_size": s }))
            .collect();

        // upload urls：对齐 Go upUrl()
        let up = self
            .request(
                Method::POST,
                "/open/v1/file/get_upload_urls",
                Some(json!({
                    "task_id": task_id,
                    "part_info_list": part_info_json,
                })),
                false,
            )
            .await?;
        let upload_urls = up
            .pointer("/data/upload_urls")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let oss_date = up
            .pointer("/data/common_headers/X-Oss-Date")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let oss_sha256 = up
            .pointer("/data/common_headers/X-Oss-Content-Sha256")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        // Go 在 upFinish 中要求 partInfo 与 etags 数量一致，这里提前校验
        if upload_urls.len() != part_info.len() {
            return Err(format!(
                "夸克 Open 上传地址数量({})与分片数量({})不一致",
                upload_urls.len(),
                part_info.len()
            ));
        }

        // part up：对齐 Go upPart() + retry.Do(Attempts(3), BackOffDelay, Delay(1s))
        let mut etags: Vec<String> = Vec::with_capacity(part_info.len());
        for (i, u) in upload_urls.iter().enumerate() {
            let (_, psize) = part_info[i];
            let offset = i as u64 * part_size;
            let url = u
                .get("upload_url")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let signature = u
                .pointer("/signature_info/signature")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let mut attempt: u32 = 0;
            let etag = loop {
                let data = read_temp_part(&tmp_path, offset, psize).await?;
                match self
                    .up_part(&url, &signature, &oss_date, &oss_sha256, data)
                    .await
                {
                    Ok(e) => break e,
                    Err(e) => {
                        attempt += 1;
                        if attempt >= 3 {
                            return Err(format!("failed to upload part {i}: {e}"));
                        }
                        tokio::time::sleep(std::time::Duration::from_secs(
                            1u64 << (attempt - 1),
                        ))
                        .await;
                    }
                }
            };
            etags.push(etag);
        }

        // finish：对齐 Go upFinish()
        let finish_list: Vec<Value> = part_info
            .iter()
            .zip(etags.iter())
            .map(|(&(n, s), e)| json!({ "part_number": n, "part_size": s, "etag": e }))
            .collect();
        let fin = self
            .request(
                Method::POST,
                "/open/v1/file/upload_finish",
                Some(json!({
                    "task_id": task_id,
                    "part_info_list": finish_list,
                })),
                false,
            )
            .await?;
        if !fin
            .pointer("/data/finish")
            .and_then(|x| x.as_bool())
            .unwrap_or(false)
        {
            let tid = fin
                .pointer("/data/task_id")
                .and_then(|x| x.as_str())
                .unwrap_or("");
            return Err(format!("upload finish failed, task_id: {tid}"));
        }
        Ok(())
    }

    /// 对齐 Go upPart()：PUT 分片到 OSS，返回 Etag
    async fn up_part(
        &self,
        url: &str,
        signature: &str,
        oss_date: &str,
        oss_sha256: &str,
        data: Vec<u8>,
    ) -> Result<String, String> {
        let resp = self
            .http
            .put(url)
            .header("Authorization", signature)
            .header("X-Oss-Date", oss_date)
            .header("X-Oss-Content-Sha256", oss_sha256)
            .header("User-Agent", "Go-http-client/1.1")
            .body(data)
            .send()
            .await
            .map_err(|e| format!("请求失败: {e}"))?;
        let status = resp.status().as_u16();
        if status != 200 {
            let body = resp.text().await.unwrap_or_default();
            return Err(format!("up status: {status}, error: {body}"));
        }
        Ok(resp
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string())
    }
}

// ---------- 上传辅助 ----------

fn md5_hex(s: &str) -> String {
    hex::encode(Md5::digest(s.as_bytes()))
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

/// 对齐 Go generateProofCode() + getProofRange()：
/// idx = parseUint(md5(seed)[:16], 16) % size，读取 [idx, min(idx+8, size)) 后 base64
async fn proof_code(path: &Path, seed: &str, size: u64) -> Result<String, String> {
    if size == 0 {
        return Ok(String::new());
    }
    let h = md5_hex(seed);
    let tmp = u64::from_str_radix(&h[..16], 16)
        .map_err(|e| format!("夸克 Open proof 解析失败: {e}"))?;
    let start = tmp % size;
    let end = start.saturating_add(8).min(size);
    let buf = read_temp_part(path, start, end - start).await?;
    Ok(base64::engine::general_purpose::STANDARD.encode(buf))
}

/// 临时文件守卫：Drop 时必定删除临时文件（无论成功失败路径）
struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn temp_file_path() -> PathBuf {
    std::env::temp_dir().join(format!("openlist-rs-quark-open-{}", Uuid::new_v4()))
}

/// 按文件扩展名猜测 Content-Type（对齐 Go 版 file.GetMimetype()，未知类型 octet-stream）
fn mime_of(name: &str) -> String {
    let ext = std::path::Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "mp4" => "video/mp4",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "mov" => "video/quicktime",
        "wmv" => "video/x-ms-wmv",
        "flv" => "video/x-flv",
        "ts" => "video/mp2t",
        "webm" => "video/webm",
        "m4v" => "video/x-m4v",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "wav" => "audio/wav",
        "aac" => "audio/aac",
        "ogg" => "audio/ogg",
        "m4a" => "audio/mp4",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "txt" => "text/plain",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "csv" => "text/csv",
        "json" => "application/json",
        "xml" => "application/xml",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "rar" => "application/x-rar-compressed",
        "7z" => "application/x-7z-compressed",
        "tar" => "application/x-tar",
        "gz" => "application/gzip",
        "iso" => "application/x-iso9660-image",
        "apk" => "application/vnd.android.package-archive",
        "exe" => "application/x-msdownload",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "torrent" => "application/x-bittorrent",
        _ => "application/octet-stream",
    }
    .to_string()
}

/// 把上传流落到临时文件，同时计算整文件 md5 与 sha1（对齐 Go Put 里 CacheFullAndWriter 的双 hash）
async fn spool_md5_sha1(
    mut reader: std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>,
    path: &Path,
) -> Result<(u64, String, String), String> {
    let mut f = tokio::fs::File::create(path)
        .await
        .map_err(|e| format!("夸克 Open 创建临时文件失败: {e}"))?;
    let mut md5h = Md5::new();
    let mut sha1h = Sha1::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = reader
            .read(&mut buf)
            .await
            .map_err(|e| format!("夸克 Open 读取上传流失败: {e}"))?;
        if n == 0 {
            break;
        }
        f.write_all(&buf[..n])
            .await
            .map_err(|e| format!("夸克 Open 写入临时文件失败: {e}"))?;
        md5h.update(&buf[..n]);
        sha1h.update(&buf[..n]);
        total += n as u64;
    }
    f.flush()
        .await
        .map_err(|e| format!("夸克 Open 临时文件落盘失败: {e}"))?;
    Ok((
        total,
        hex::encode(md5h.finalize()),
        hex::encode(sha1h.finalize()),
    ))
}

/// 从临时文件读取指定区间（proof 取样与分片重试时重读）
async fn read_temp_part(path: &Path, offset: u64, len: u64) -> Result<Vec<u8>, String> {
    let mut f = tokio::fs::File::open(path)
        .await
        .map_err(|e| format!("夸克 Open 打开临时文件失败: {e}"))?;
    f.seek(std::io::SeekFrom::Start(offset))
        .await
        .map_err(|e| format!("夸克 Open 临时文件 seek 失败: {e}"))?;
    let mut buf = vec![0u8; len as usize];
    f.read_exact(&mut buf)
        .await
        .map_err(|e| format!("夸克 Open 读取临时分片失败: {e}"))?;
    Ok(buf)
}
