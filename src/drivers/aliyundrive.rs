//! 阿里云盘（旧版 refresh_token 驱动，对齐 Go 4.2.10 drivers/aliyundrive）
//!
//! **已废弃**：原版标记 Deprecated，建议改用 `aliyundrive_open`。
//!
//! - 鉴权：`auth.alipan.com/v2/account/token` 刷新 refresh_token
//! - 设备会话（对齐 Go util.go sign()/createSession()）：
//!   deviceID = sha256(user_id)，同一 32 字节作 secp256k1 私钥；
//!   X-Signature = ECDSA(sha256("{appId}:{deviceID}:{userID}:0"))，r||s||v（low-S）hex；
//!   所有请求带 X-Device-Id / X-Signature / X-Canary / x-request-id；
//!   遇到 DeviceSessionSignatureInvalid（及 UserDeviceOffline）时重新签名并调用
//!   `/users/v1/users/device/create_session` 后重试。
//!   secp256k1 无现成依赖，用已有的 num-bigint 在私有模块 `ecc` 中实现。
//! - 列表：POST /v2/file/list（与 Go getFiles 一致）
//! - 移动/复制：POST /v3/batch（与 Go batch 一致）
//! - 上传：createWithFolders（pre_hash -> PreHashMatched 后带 proof_code 秒传）
//!   -> 10MB 分片 PUT -> /v2/file/complete

use super::DownloadInfo;
use crate::config::{Credential, Entry, Store};
use base64::Engine;
use reqwest::{Client, Method};
use serde_json::{json, Value};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use uuid::Uuid;

const AUTH_URL: &str = "https://auth.alipan.com/v2/account/token";
const API: &str = "https://api.alipan.com";
/// 对齐 Go sign() 的 secpAppID
const SECP_APP_ID: &str = "5dde4e1bdf9e4966b387ba58f4b3fdc3";
/// 对齐 Go request() 的 X-Canary
const X_CANARY: &str = "client=Android,app=adrive,version=v4.1.0";
const CREATE_SESSION_PATH: &str = "/users/v1/users/device/create_session";
const CREATE_WITH_FOLDERS_PATH: &str = "/adrive/v2/file/createWithFolders";
/// access_token 失效错误码（Go 只处理 AccessTokenInvalid，这里多兼容 AccessTokenExpired）
const TOKEN_EXPIRED_CODES: [&str; 2] = ["AccessTokenInvalid", "AccessTokenExpired"];
/// 设备会话签名失效错误码（Go 处理 DeviceSessionSignatureInvalid；UserDeviceOffline 同属会话过期）
const SESSION_INVALID_CODES: [&str; 2] = ["DeviceSessionSignatureInvalid", "UserDeviceOffline"];
/// 单个请求因 token / 会话失效而重试的最大次数（对齐 Go createSession 的 3 次上限）
const MAX_RETRY: u8 = 3;
/// 对齐 Go Put() 的 DEFAULT 分片大小 10MB
const PART_SIZE: u64 = 10_485_760;
/// Go 的 rapid_upload 配置项（默认关闭）在 Rust Credential 中不存在；
/// 上传流本就要落临时文件并计算整文件 SHA1，开销可忽略，这里固定开启秒传探测。
const RAPID_UPLOAD: bool = true;

/// 设备会话状态（对齐 Go global.go State）
#[derive(Clone)]
struct DeviceState {
    device_id: String,
    private_key: [u8; 32],
    public_key_hex: String,
    signature: String,
}

/// 原始响应：HTTP 状态 + 错误码（仅 status >= 400 时解析，对齐 Go resty SetError）+ body
struct RawResp {
    status: u16,
    code: String,
    message: String,
    body: Value,
}

pub struct Aliyundrive {
    account_id: String,
    http: Client,
    refresh_token: Mutex<String>,
    access_token: Mutex<String>,
    drive_id: Mutex<String>,
    user_id: Mutex<String>,
    device: Mutex<Option<DeviceState>>,
    store: Arc<Store>,
}

impl Aliyundrive {
    pub fn new(
        account_id: &str,
        refresh_token: String,
        access_token: String,
        store: Arc<Store>,
    ) -> Self {
        Aliyundrive {
            account_id: account_id.to_string(),
            http: Client::new(),
            refresh_token: Mutex::new(refresh_token),
            access_token: Mutex::new(access_token),
            drive_id: Mutex::new(String::new()),
            user_id: Mutex::new(String::new()),
            device: Mutex::new(None),
            store,
        }
    }

    fn save_tokens(&self, refresh: &str, access: &str) {
        *self.refresh_token.lock().unwrap() = refresh.to_string();
        *self.access_token.lock().unwrap() = access.to_string();
        let (r, a) = (refresh.to_string(), access.to_string());
        let id = self.account_id.clone();
        self.store.update_credential(&id, |cred| {
            if let Credential::Aliyundrive {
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

    /// 对齐 Go refreshToken()
    async fn refresh(&self) -> Result<(), String> {
        let body = json!({
            "refresh_token": self.refresh_token.lock().unwrap().clone(),
            "grant_type": "refresh_token",
        });
        let resp = self
            .http
            .post(AUTH_URL)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("刷新 token 失败: {e}"))?;
        let v: Value = resp
            .json()
            .await
            .map_err(|e| format!("刷新响应解析失败: {e}"))?;
        if let Some(code) = v.get("code").and_then(|c| c.as_str()) {
            if !code.is_empty() {
                let msg = v.get("message").and_then(|m| m.as_str()).unwrap_or("unknown");
                return Err(format!("刷新 token 失败({code}): {msg}"));
            }
        }
        let refresh = v
            .get("refresh_token")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let access = v
            .get("access_token")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        if refresh.is_empty() || access.is_empty() {
            return Err("刷新 token 返回空（旧版驱动已废弃，建议改用 aliyundrive_open）".into());
        }
        self.save_tokens(&refresh, &access);
        Ok(())
    }

    // ---------- 设备会话签名（对齐 Go Init / sign / createSession） ----------

    /// 对齐 Go Init()：deviceID = sha256(user_id) 的 hex；私钥 = 同一 32 字节；并完成首次签名
    fn init_device(&self, user_id: &str) -> Result<(), String> {
        let hash = Sha256::digest(user_id.as_bytes());
        let device_id = hex::encode(hash);
        let mut private_key = [0u8; 32];
        private_key.copy_from_slice(&hash);
        let public_key = ecc::public_key(&private_key).ok_or("生成阿里云盘设备公钥失败")?;
        let mut st = DeviceState {
            device_id,
            private_key,
            public_key_hex: hex::encode(public_key),
            signature: String::new(),
        };
        st.signature = sign_device(&st, user_id)?;
        *self.device.lock().unwrap() = Some(st);
        Ok(())
    }

    /// 对齐 Go sign()：重新计算 X-Signature
    fn resign(&self) -> Result<(), String> {
        let user_id = self.user_id.lock().unwrap().clone();
        let cur = self.device.lock().unwrap().clone();
        match cur {
            Some(mut st) => {
                st.signature = sign_device(&st, &user_id)?;
                *self.device.lock().unwrap() = Some(st);
                Ok(())
            }
            None => {
                if user_id.is_empty() {
                    return Err("阿里云盘(旧)设备状态未初始化（缺少 user_id）".into());
                }
                self.init_device(&user_id)
            }
        }
    }

    fn create_session_body(&self, public_key_hex: &str) -> Value {
        json!({
            "deviceName": "samsung",
            "modelName": "SM-G9810",
            "nonce": 0,
            "pubKey": public_key_hex,
            "refreshToken": self.refresh_token.lock().unwrap().clone(),
        })
    }

    /// 对齐 Go createSession()：先重新签名，再 POST /users/v1/users/device/create_session
    async fn create_session(&self) -> Result<(), String> {
        self.resign()?;
        let pub_hex = self
            .device
            .lock()
            .unwrap()
            .as_ref()
            .map(|d| d.public_key_hex.clone())
            .ok_or("阿里云盘(旧)设备状态未初始化")?;
        let body = self.create_session_body(&pub_hex);
        let mut r = self
            .send(Method::POST, CREATE_SESSION_PATH, Some(&body))
            .await?;
        if TOKEN_EXPIRED_CODES.contains(&r.code.as_str()) {
            // Go 经 d.request 发送，token 失效会先刷新再重试；refreshToken 已变，需重建 body
            self.refresh().await?;
            let body = self.create_session_body(&pub_hex);
            r = self
                .send(Method::POST, CREATE_SESSION_PATH, Some(&body))
                .await?;
        }
        if !r.code.is_empty() {
            return Err(format!(
                "阿里云盘(旧)创建设备会话失败({}): {}",
                r.code, r.message
            ));
        }
        if r.status >= 400 {
            return Err(format!("阿里云盘(旧)创建设备会话失败: HTTP {}", r.status));
        }
        if r.body.get("success").and_then(|v| v.as_bool()) == Some(false) {
            return Err(format!(
                "阿里云盘(旧)创建设备会话失败: {}",
                trunc(&r.body.to_string(), 200)
            ));
        }
        Ok(())
    }

    // ---------- 请求封装（对齐 Go request()） ----------

    /// 发送单次请求，带齐 Go 的全部请求头；body 为空时发送 "{}"（对齐 Go）
    async fn send(&self, method: Method, path: &str, body: Option<&Value>) -> Result<RawResp, String> {
        let url = format!("{API}{path}");
        let access = self.access_token.lock().unwrap().clone();
        let device = self.device.lock().unwrap().clone();
        let mut req = self
            .http
            .request(method, &url)
            .header("Authorization", format!("Bearer {access}"))
            .header("content-type", "application/json")
            .header("origin", "https://www.alipan.com")
            .header("Referer", "https://alipan.com/")
            .header("x-request-id", Uuid::new_v4().to_string())
            .header("X-Canary", X_CANARY);
        if let Some(d) = &device {
            req = req
                .header("X-Device-Id", d.device_id.as_str())
                .header("X-Signature", d.signature.as_str());
        }
        let payload = match body {
            Some(b) => b.clone(),
            None => json!({}),
        };
        req = req.json(&payload);
        let resp = req.send().await.map_err(|e| format!("请求失败: {e}"))?;
        let status = resp.status().as_u16();
        let text = resp
            .text()
            .await
            .map_err(|e| format!("读取响应失败: {e}"))?;
        // 部分接口（如 recyclebin/trash）成功时返回 202/204 空 body
        let v: Value = if text.trim().is_empty() {
            json!({})
        } else {
            match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(e) => {
                    if status >= 400 {
                        return Err(format!(
                            "阿里云盘(旧)接口 HTTP {status}: {}",
                            trunc(&text, 200)
                        ));
                    }
                    return Err(format!("响应解析失败: {e}"));
                }
            }
        };
        let (code, message) = if status >= 400 {
            (
                v.get("code").and_then(|c| c.as_str()).unwrap_or("").to_string(),
                v.get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or("unknown")
                    .to_string(),
            )
        } else {
            (String::new(), String::new())
        };
        Ok(RawResp {
            status,
            code,
            message,
            body: v,
        })
    }

    /// token 失效 -> 刷新重试；会话签名失效 -> create_session 重试（最多 MAX_RETRY 次）。
    /// 其它错误码原样返回 RawResp（上传需要识别 PreHashMatched）。
    async fn request_resp(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<RawResp, String> {
        let mut attempt: u8 = 0;
        loop {
            let r = self.send(method.clone(), path, body.as_ref()).await?;
            if r.code.is_empty() {
                if r.status >= 400 {
                    return Err(format!("阿里云盘(旧)接口 bad status code {}", r.status));
                }
                return Ok(r);
            }
            if attempt < MAX_RETRY {
                if TOKEN_EXPIRED_CODES.contains(&r.code.as_str()) {
                    attempt += 1;
                    self.refresh().await?;
                    continue;
                }
                if SESSION_INVALID_CODES.contains(&r.code.as_str()) {
                    attempt += 1;
                    self.create_session().await?;
                    continue;
                }
            }
            return Ok(r);
        }
    }

    async fn request(&self, method: Method, path: &str, body: Option<Value>) -> Result<Value, String> {
        let r = self.request_resp(method, path, body).await?;
        if !r.code.is_empty() {
            return Err(format!(
                "阿里云盘(旧)接口错误({}): {}；若持续失败请改用 aliyundrive_open",
                r.code, r.message
            ));
        }
        Ok(r.body)
    }

    /// 对齐 Go Init()：无条件刷新 token -> /v2/user/get 取 drive_id/user_id -> 初始化设备签名
    pub async fn validate(&self) -> Result<(), String> {
        if self.refresh_token.lock().unwrap().is_empty() {
            return Err("refresh_token 不能为空".into());
        }
        self.refresh().await?;
        let res = self.request(Method::POST, "/v2/user/get", None).await?;
        let drive_id = res
            .get("default_drive_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let user_id = res
            .get("user_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if drive_id.is_empty() || user_id.is_empty() {
            return Err("阿里云盘(旧)未返回 default_drive_id / user_id".into());
        }
        *self.drive_id.lock().unwrap() = drive_id;
        *self.user_id.lock().unwrap() = user_id.clone();
        self.init_device(&user_id)?;
        Ok(())
    }

    /// 对齐 Go getFiles()：POST /v2/file/list，marker 分页
    pub async fn list(&self, parent_fid: &str) -> Result<Vec<Entry>, String> {
        let parent = norm_fid(parent_fid);
        let drive_id = self.drive_id.lock().unwrap().clone();
        let mut files = Vec::new();
        let mut marker = String::new();
        loop {
            // Rust 无 order_by/order_direction 配置，沿用 updated_at DESC
            let body = json!({
                "drive_id": drive_id,
                "fields": "*",
                "image_thumbnail_process": "image/resize,w_400/format,jpeg",
                "image_url_process": "image/resize,w_1920/format,jpeg",
                "limit": 200,
                "marker": marker,
                "order_by": "updated_at",
                "order_direction": "DESC",
                "parent_file_id": parent,
                "video_thumbnail_process": "video/snapshot,t_0,f_jpg,ar_auto,w_300",
                "url_expire_sec": 14400,
            });
            let resp = self
                .request(Method::POST, "/v2/file/list", Some(body))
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
                    .and_then(super::aliyundrive_open::iso_to_ms);
                files.push(Entry {
                    fid: f
                        .get("file_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    name: f.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    size: f.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
                    is_dir: f.get("type").and_then(|v| v.as_str()) == Some("folder"),
                    updated_at,
                    etag: None,
                    s3_key_flag: None,
                    file_type: None,
                    extra: None,
                });
            }
            marker = resp
                .get("next_marker")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if marker.is_empty() {
                break;
            }
        }
        Ok(files)
    }

    /// 对齐 Go Link()：POST /v2/file/get_download_url，Referer https://www.alipan.com/
    pub async fn download(&self, e: &Entry) -> Result<DownloadInfo, String> {
        let drive_id = self.drive_id.lock().unwrap().clone();
        let body = json!({
            "drive_id": drive_id,
            "file_id": e.fid,
            "expire_sec": 14400,
        });
        let resp = self
            .request(Method::POST, "/v2/file/get_download_url", Some(body))
            .await?;
        let url = resp
            .get("url")
            .or_else(|| resp.get("download_url"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if url.is_empty() {
            return Err("阿里云盘(旧)未返回下载直链".into());
        }
        Ok(DownloadInfo {
            url,
            headers: vec![("Referer".into(), "https://www.alipan.com/".into())],
            proxy: false,
            local_path: None,
            ..Default::default()
        })
    }

    /// 对齐 Go MakeDir()
    pub async fn mkdir(&self, parent_fid: &str, name: &str) -> Result<(), String> {
        let drive_id = self.drive_id.lock().unwrap().clone();
        let body = json!({
            "check_name_mode": "refuse",
            "drive_id": drive_id,
            "name": name,
            "parent_file_id": norm_fid(parent_fid),
            "type": "folder",
        });
        self.request(Method::POST, CREATE_WITH_FOLDERS_PATH, Some(body))
            .await?;
        Ok(())
    }

    /// 对齐 Go Rename()
    pub async fn rename(&self, _p: &str, e: &Entry, new_name: &str) -> Result<(), String> {
        let drive_id = self.drive_id.lock().unwrap().clone();
        let body = json!({
            "check_name_mode": "refuse",
            "drive_id": drive_id,
            "file_id": e.fid,
            "name": new_name,
        });
        self.request(Method::POST, "/v3/file/update", Some(body))
            .await?;
        Ok(())
    }

    /// 对齐 Go Move()：/v3/batch 包一层 /file/move
    pub async fn move_entry(&self, _p: &str, e: &Entry, dst: &str) -> Result<(), String> {
        self.batch(&e.fid, norm_fid(dst), "/file/move").await
    }

    /// 对齐 Go Copy()：/v3/batch 包一层 /file/copy
    pub async fn copy(&self, _p: &str, e: &Entry, dst: &str) -> Result<(), String> {
        self.batch(&e.fid, norm_fid(dst), "/file/copy").await
    }

    /// 对齐 Go Remove()：/v2/recyclebin/trash（成功时可能返回空 body，send 已兼容）
    pub async fn remove(&self, _p: &str, e: &Entry) -> Result<(), String> {
        let drive_id = self.drive_id.lock().unwrap().clone();
        let body = json!({
            "drive_id": drive_id,
            "file_id": e.fid,
        });
        self.request(Method::POST, "/v2/recyclebin/trash", Some(body))
            .await?;
        Ok(())
    }

    /// 对齐 Go batch()：responses[0].status 在 [100, 400) 视为成功
    async fn batch(&self, src_id: &str, dst_id: &str, url: &str) -> Result<(), String> {
        let drive_id = self.drive_id.lock().unwrap().clone();
        let body = json!({
            "requests": [{
                "headers": { "Content-Type": "application/json" },
                "method": "POST",
                "id": src_id,
                "body": {
                    "drive_id": drive_id,
                    "file_id": src_id,
                    "to_drive_id": drive_id,
                    "to_parent_file_id": dst_id,
                },
                "url": url,
            }],
            "resource": "file",
        });
        let res = self.request(Method::POST, "/v3/batch", Some(body)).await?;
        let status = res
            .pointer("/responses/0/status")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        if (100..400).contains(&status) {
            return Ok(());
        }
        Err(format!(
            "阿里云盘(旧)批量操作失败: {}",
            trunc(&res.to_string(), 300)
        ))
    }

    /// 对齐 Go Put()：
    /// 1. createWithFolders（check_name_mode=overwrite，10MB 分片的 part_info_list）
    ///    秒传：先带 pre_hash；命中 PreHashMatched 后带 content_hash + proof_code 再 create，
    ///    返回 rapid_upload=true 即完成
    /// 2. 按 part_info_list 逐片 PUT upload_url
    /// 3. /v2/file/complete，校验返回 file_id 一致
    ///
    /// proof_code 需按随机偏移读 8 字节 → 先把 reader 落临时文件，边写边算 SHA1 / pre_hash。
    pub async fn put(&self, dst_dir_fid: &str, input: super::PutInput) -> Result<(), String> {
        let dst = norm_fid(dst_dir_fid).to_string();
        let tmp_path = temp_file_path();
        let _guard = TempFileGuard(tmp_path.clone());
        let (size, pre_hash, full_sha1) = spool_and_sha1(input.reader, &tmp_path).await?;

        let drive_id = self.drive_id.lock().unwrap().clone();
        let count: u64 = size.div_ceil(PART_SIZE);
        let part_info_list: Vec<Value> = (1..=count)
            .map(|i| json!({ "part_number": i }))
            .collect();
        let mut req_body = json!({
            "check_name_mode": "overwrite",
            "drive_id": drive_id,
            "name": input.name,
            "parent_file_id": dst,
            "part_info_list": part_info_list,
            "size": size,
            "type": "file",
        });
        if RAPID_UPLOAD {
            req_body["pre_hash"] = json!(pre_hash);
        } else {
            req_body["content_hash_name"] = json!("none");
            req_body["proof_version"] = json!("v1");
        }

        let first = self
            .request_resp(Method::POST, CREATE_WITH_FOLDERS_PATH, Some(req_body.clone()))
            .await?;
        let resp: Value = if first.code.is_empty() {
            first.body
        } else if RAPID_UPLOAD && first.code == "PreHashMatched" {
            if let Some(obj) = req_body.as_object_mut() {
                obj.remove("pre_hash");
            }
            req_body["content_hash"] = json!(full_sha1);
            req_body["content_hash_name"] = json!("sha1");
            req_body["proof_version"] = json!("v1");
            let proof_code = self.proof_code(&tmp_path, size).await?;
            req_body["proof_code"] = json!(proof_code);
            let second = self
                .request_resp(Method::POST, CREATE_WITH_FOLDERS_PATH, Some(req_body))
                .await?;
            if !second.code.is_empty() {
                return Err(format!(
                    "阿里云盘(旧)创建上传任务失败({}): {}",
                    second.code, second.message
                ));
            }
            if second
                .body
                .get("rapid_upload")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                return Ok(());
            }
            second.body
        } else {
            return Err(format!(
                "阿里云盘(旧)创建上传任务失败({}): {}",
                first.code, first.message
            ));
        };

        let file_id = resp
            .get("file_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let upload_id = resp
            .get("upload_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if file_id.is_empty() {
            return Err(format!(
                "阿里云盘(旧)创建上传任务未返回 file_id: {}",
                trunc(&resp.to_string(), 200)
            ));
        }
        let parts = resp
            .get("part_info_list")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        if (parts.len() as u64) < count {
            return Err(format!(
                "阿里云盘(旧)返回分片数 {} 少于所需 {}",
                parts.len(),
                count
            ));
        }
        for (i, part) in parts.iter().enumerate() {
            let offset = i as u64 * PART_SIZE;
            if offset >= size {
                break;
            }
            let len = std::cmp::min(PART_SIZE, size - offset);
            // Rust 无 internal_upload 配置，固定使用公网 upload_url
            let upload_url = part
                .get("upload_url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if upload_url.is_empty() {
                return Err(format!("阿里云盘(旧)未返回第 {} 片的上传地址", i + 1));
            }
            let data = read_temp_part(&tmp_path, offset, len).await?;
            self.upload_part(&upload_url, data).await?;
        }

        let body = json!({
            "drive_id": drive_id,
            "file_id": file_id,
            "upload_id": upload_id,
        });
        let res = self
            .request(Method::POST, "/v2/file/complete", Some(body))
            .await?;
        if res.get("file_id").and_then(|v| v.as_str()) == Some(file_id.as_str()) {
            return Ok(());
        }
        Err(format!(
            "阿里云盘(旧)上传完成校验失败: {}",
            trunc(&res.to_string(), 300)
        ))
    }

    /// PUT 分片到 OSS 签名地址（不带 Content-Type，与 Go http.NewRequest 一致）；2xx/409 视为成功
    async fn upload_part(&self, upload_url: &str, data: Vec<u8>) -> Result<(), String> {
        let resp = self
            .http
            .put(upload_url)
            .body(data)
            .send()
            .await
            .map_err(|e| format!("阿里云盘(旧)分片上传失败: {e}"))?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) && status != 409 {
            let text = resp.text().await.unwrap_or_default();
            return Err(format!(
                "阿里云盘(旧)分片上传返回异常状态 {status}: {}",
                trunc(&text, 200)
            ));
        }
        Ok(())
    }

    /// 对齐 Go Put() 中 proof_code 计算：
    /// r = int(md5(access_token)[:16], 16)；o = r mod size；读 [o, min(o+8, size)) 做 base64
    async fn proof_code(&self, path: &Path, size: u64) -> Result<String, String> {
        if size == 0 {
            return Ok(String::new());
        }
        let access = self.access_token.lock().unwrap().clone();
        let md5hex = hex::encode(md5::Md5::digest(access.as_bytes()));
        let r = u64::from_str_radix(&md5hex[..16], 16)
            .map_err(|e| format!("计算 proof_code 失败: {e}"))?;
        let start = r % size;
        let len = std::cmp::min(8, size - start);
        let data = read_temp_part(path, start, len).await?;
        Ok(base64::engine::general_purpose::STANDARD.encode(&data))
    }
}

/// 对齐 Go sign()：sha256("{secpAppID}:{deviceID}:{userID}:0") 后 secp256k1 签名，r||s||v hex
fn sign_device(st: &DeviceState, user_id: &str) -> Result<String, String> {
    let data = format!("{SECP_APP_ID}:{}:{}:{}", st.device_id, user_id, 0);
    let mut hash = [0u8; 32];
    hash.copy_from_slice(&Sha256::digest(data.as_bytes()));
    let sig = ecc::sign(&st.private_key, &hash).ok_or("阿里云盘(旧)设备签名失败")?;
    Ok(hex::encode(sig))
}

/// secp256k1 ECDSA（纯 Rust，基于已有依赖 num-bigint 的仿射坐标实现）。
///
/// 对齐 Go dustinxie/ecc：`ScalarBaseMult` 生成公钥，`SignBytes(priv, hash, RecID|LowerS)`
/// 输出 r(32) || s(32) || v(1)，s 规范为 low-S（s > n/2 时取 n - s 并翻转 v）。
/// 注意：非常数时间实现；此处私钥由公开的 user_id 派生（与 Go 一致），不构成额外泄露面。
mod ecc {
    use num_bigint::BigUint;
    use rand::RngCore;

    const P_HEX: &[u8] = b"FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFEFFFFFC2F";
    const N_HEX: &[u8] = b"FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFEBAAEDCE6AF48A03BBFD25E8CD0364141";
    const GX_HEX: &[u8] = b"79BE667EF9DCBBAC55A06295CE870B07029BFCDB2DCE28D959F2815B16F81798";
    const GY_HEX: &[u8] = b"483ADA7726A3C4655DA4FBFC0E1108A8FD17B448A68554199C47D08FFB10D4B8";

    /// 仿射坐标点；无穷远点用 `Option::None` 表示
    #[derive(Clone, PartialEq, Debug)]
    pub(super) struct Point {
        pub(super) x: BigUint,
        pub(super) y: BigUint,
    }

    pub(super) struct Curve {
        pub(super) p: BigUint,
        pub(super) n: BigUint,
        pub(super) g: Point,
    }

    fn big(hex: &[u8]) -> BigUint {
        BigUint::parse_bytes(hex, 16).expect("secp256k1 常量非法")
    }

    pub(super) fn curve() -> Curve {
        Curve {
            p: big(P_HEX),
            n: big(N_HEX),
            g: Point {
                x: big(GX_HEX),
                y: big(GY_HEX),
            },
        }
    }

    /// (a - b) mod m
    fn mod_sub(a: &BigUint, b: &BigUint, m: &BigUint) -> BigUint {
        let a = a % m;
        let b = b % m;
        (a + m - b) % m
    }

    /// m 为素数：费马小定理求逆 a^(m-2) mod m
    pub(super) fn mod_inv(a: &BigUint, m: &BigUint) -> BigUint {
        let e = m.clone() - BigUint::from(2u32);
        a.modpow(&e, m)
    }

    /// 点加（含倍点），曲线 y^2 = x^3 + 7（a = 0）
    pub(super) fn add(c: &Curve, a: &Option<Point>, b: &Option<Point>) -> Option<Point> {
        let (pa, pb) = match (a, b) {
            (None, _) => return b.clone(),
            (_, None) => return a.clone(),
            (Some(pa), Some(pb)) => (pa, pb),
        };
        let p = &c.p;
        let zero = BigUint::from(0u32);
        let lambda = if pa.x == pb.x {
            if pa.y != pb.y || pa.y == zero {
                return None; // P + (-P) = O
            }
            // λ = 3x^2 / 2y
            let num = (BigUint::from(3u32) * &pa.x % p) * &pa.x % p;
            let den = (BigUint::from(2u32) * &pa.y) % p;
            num * mod_inv(&den, p) % p
        } else {
            // λ = (y2 - y1) / (x2 - x1)
            let num = mod_sub(&pb.y, &pa.y, p);
            let den = mod_sub(&pb.x, &pa.x, p);
            num * mod_inv(&den, p) % p
        };
        let x3 = mod_sub(&mod_sub(&(&lambda * &lambda), &pa.x, p), &pb.x, p);
        let y3 = mod_sub(&(&lambda * &mod_sub(&pa.x, &x3, p)), &pa.y, p);
        Some(Point { x: x3, y: y3 })
    }

    /// 标量乘（高位优先 double-and-add）
    pub(super) fn mul(c: &Curve, k: &BigUint, pt: &Point) -> Option<Point> {
        let base = Some(pt.clone());
        let mut acc: Option<Point> = None;
        for byte in k.to_bytes_be() {
            for i in (0..8u32).rev() {
                acc = add(c, &acc, &acc);
                if (byte >> i) & 1 == 1 {
                    acc = add(c, &acc, &base);
                }
            }
        }
        acc
    }

    /// 大端左补零到 32 字节
    fn to_32(v: &BigUint) -> [u8; 32] {
        let b = v.to_bytes_be();
        let mut out = [0u8; 32];
        let n = b.len().min(32);
        out[32 - n..].copy_from_slice(&b[b.len() - n..]);
        out
    }

    /// 对齐 Go PublicKeyToBytes：X(32) || Y(32)，不带 0x04 前缀
    pub(super) fn public_key(priv_key: &[u8]) -> Option<[u8; 64]> {
        let c = curve();
        let d = BigUint::from_bytes_be(priv_key) % &c.n;
        if d == BigUint::from(0u32) {
            return None;
        }
        let q = mul(&c, &d, &c.g)?;
        let mut out = [0u8; 64];
        out[..32].copy_from_slice(&to_32(&q.x));
        out[32..].copy_from_slice(&to_32(&q.y));
        Some(out)
    }

    /// ECDSA 签名（随机 k，与 Go crypto/ecdsa 一样非确定性），输出 r || s || v
    pub(super) fn sign(priv_key: &[u8], hash: &[u8]) -> Option<[u8; 65]> {
        let c = curve();
        let zero = BigUint::from(0u32);
        let d = BigUint::from_bytes_be(priv_key) % &c.n;
        if d == zero {
            return None;
        }
        // hash 为 32 字节，与 n 位长相同，无需截断
        let e = BigUint::from_bytes_be(hash) % &c.n;
        let half_n = c.n.clone() >> 1usize;
        let mut rng = rand::thread_rng();
        for _ in 0..64 {
            let mut kb = [0u8; 32];
            rng.fill_bytes(&mut kb);
            let k = BigUint::from_bytes_be(&kb);
            if k == zero || k >= c.n {
                continue;
            }
            let r_pt = match mul(&c, &k, &c.g) {
                Some(p) => p,
                None => continue,
            };
            let r = &r_pt.x % &c.n;
            if r == zero {
                continue;
            }
            let sum = (&r * &d + &e) % &c.n;
            let s = mod_inv(&k, &c.n) * sum % &c.n;
            if s == zero {
                continue;
            }
            let mut v: u8 = r_pt.y.to_bytes_be().last().map(|b| *b & 1).unwrap_or(0);
            if r_pt.x >= c.n {
                v |= 2;
            }
            let s = if s > half_n {
                v ^= 1;
                &c.n - &s
            } else {
                s
            };
            let mut out = [0u8; 65];
            out[..32].copy_from_slice(&to_32(&r));
            out[32..64].copy_from_slice(&to_32(&s));
            out[64] = v;
            return Some(out);
        }
        None
    }
}

// ---------- 辅助函数（与 aliyundrive_open 同款，私有复制以免跨文件依赖） ----------

/// 根目录 fid 归一（"" / "0" -> "root"）
fn norm_fid(fid: &str) -> &str {
    match fid {
        "" | "0" => "root",
        other => other,
    }
}

/// 临时文件守卫：Drop 时删除
struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn temp_file_path() -> PathBuf {
    std::env::temp_dir().join(format!("openlist-rs-alidrive-{}", Uuid::new_v4()))
}

/// 从临时文件按偏移读一段
async fn read_temp_part(path: &Path, offset: u64, len: u64) -> Result<Vec<u8>, String> {
    let mut f = tokio::fs::File::open(path)
        .await
        .map_err(|e| format!("阿里云盘(旧)打开临时文件失败: {e}"))?;
    f.seek(std::io::SeekFrom::Start(offset))
        .await
        .map_err(|e| format!("阿里云盘(旧)临时文件 seek 失败: {e}"))?;
    let mut buf = vec![0u8; len as usize];
    f.read_exact(&mut buf)
        .await
        .map_err(|e| format!("阿里云盘(旧)读取临时文件失败: {e}"))?;
    Ok(buf)
}

/// 上传流落临时文件，同时计算整文件 SHA1（content_hash）与前 1024 字节 SHA1（pre_hash）
async fn spool_and_sha1(
    mut reader: std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>,
    path: &Path,
) -> Result<(u64, String, String), String> {
    let mut f = tokio::fs::File::create(path)
        .await
        .map_err(|e| format!("阿里云盘(旧)创建临时文件失败: {e}"))?;
    let mut full = Sha1::new();
    let mut pre = Sha1::new();
    let mut fed_pre: u64 = 0;
    let mut total: u64 = 0;
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .await
            .map_err(|e| format!("阿里云盘(旧)读取上传流失败: {e}"))?;
        if n == 0 {
            break;
        }
        f.write_all(&buf[..n])
            .await
            .map_err(|e| format!("阿里云盘(旧)写入临时文件失败: {e}"))?;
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
        .map_err(|e| format!("阿里云盘(旧)临时文件落盘失败: {e}"))?;
    Ok((total, hex::encode(pre.finalize()), hex::encode(full.finalize())))
}

/// 按字符截断
fn trunc(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

// ---------- 定时刷新（Driver 统一接口） ----------

impl Aliyundrive {
    /// 后台定时刷新入口（对齐 Go 定时器每 2 小时强制刷新一次）
    pub async fn refresh_token_now(&self) -> Result<(), String> {
        self.refresh().await
    }
}

#[cfg(test)]
mod tests {
    use super::ecc;
    use num_bigint::BigUint;

    fn hexbig(s: &str) -> BigUint {
        BigUint::parse_bytes(s.as_bytes(), 16).unwrap()
    }

    #[test]
    fn pubkey_of_two() {
        let mut k = [0u8; 32];
        k[31] = 2;
        let pk = ecc::public_key(&k).unwrap();
        assert_eq!(
            hex::encode(&pk[..32]),
            "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5"
        );
        assert_eq!(
            hex::encode(&pk[32..]),
            "1ae168fea63dc339a3c58419466ceaeef7f632653266d0e1236431a950cfe52a"
        );
    }

    #[test]
    fn order_times_g_is_infinity() {
        let c = ecc::curve();
        assert!(ecc::mul(&c, &c.n, &c.g).is_none());
    }

    #[test]
    fn sign_then_verify() {
        let c = ecc::curve();
        let priv_key = [7u8; 32];
        let hash = [9u8; 32];
        let sig = ecc::sign(&priv_key, &hash).unwrap();
        let r = BigUint::from_bytes_be(&sig[..32]);
        let s = BigUint::from_bytes_be(&sig[32..64]);
        // low-S
        assert!(s <= (c.n.clone() >> 1usize));
        let pk = ecc::public_key(&priv_key).unwrap();
        let q = ecc::Point {
            x: BigUint::from_bytes_be(&pk[..32]),
            y: BigUint::from_bytes_be(&pk[32..]),
        };
        let e = BigUint::from_bytes_be(&hash) % &c.n;
        let w = ecc::mod_inv(&s, &c.n);
        let u1 = &e * &w % &c.n;
        let u2 = &r * &w % &c.n;
        let x = ecc::add(&c, &ecc::mul(&c, &u1, &c.g), &ecc::mul(&c, &u2, &q)).unwrap();
        assert_eq!(&x.x % &c.n, r);
        assert_eq!(hexbig("1"), BigUint::from(1u32));
    }
}
