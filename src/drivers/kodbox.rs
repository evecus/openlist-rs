//! 可道云 KodBox 驱动（对齐 Go 版 drivers/kodbox）
//!
//! - 地址 + 账号密码登录 /?user/index/loginSubmit 换 accessToken
//! - 响应 code 为 bool（true 成功）或字符串 "10001"（token 过期，重登重试）
//! - 文件操作全部走 form 表单 POST；fid 即 KodBox 内部 path

use super::{DownloadInfo, PutInput};
use crate::config::Entry;
use reqwest::Client;
use serde_json::{json, Value};
use std::sync::Mutex;

pub struct Kodbox {
    address: String,
    http: Client,
    username: String,
    password: String,
    root_path: String,
    authorization: Mutex<String>,
}

impl Kodbox {
    pub fn new(
        address: String,
        username: String,
        password: String,
        root_path: String,
    ) -> Self {
        let address = address.trim().trim_end_matches('/').to_string();
        // 对齐 Go Init：TrimPrefix(FixAndCleanPath(RootFolderPath), "/")
        // —— 规范化后不带前导 '/'，默认空根为 ""
        let root_path = clean_root_path(&root_path);
        Kodbox {
            address,
            http: Client::new(),
            username,
            password,
            root_path,
            authorization: Mutex::new(String::new()),
        }
    }

    fn save_token(&self, token: &str) {
        // 对齐 Go 版：accessToken 仅保存在驱动实例内存中，不落盘
        *self.authorization.lock().unwrap() = token.to_string();
    }

    async fn get_token(&self) -> Result<String, String> {
        let cur = self.authorization.lock().unwrap().clone();
        if !cur.is_empty() {
            return Ok(cur);
        }
        self.login().await
    }

    async fn login(&self) -> Result<String, String> {
        if self.username.is_empty() {
            return Err("KodBox 需要 accessToken 或账号密码".into());
        }
        let url = format!("{}/?user/index/loginSubmit", self.address);
        let resp = self
            .http
            .post(&url)
            .query(&[
                ("name", self.username.as_str()),
                ("password", self.password.as_str()),
            ])
            .send()
            .await
            .map_err(|e| format!("KodBox 登录请求失败: {e}"))?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        if status >= 400 {
            return Err(format!("KodBox 获取 token 失败 ({status}): {}", truncate(&text, 200)));
        }
        let v: Value = serde_json::from_str(&text).map_err(|e| format!("KodBox 响应解析失败: {e}"))?;
        if v.get("code").and_then(|c| c.as_bool()) == Some(false) {
            return Err(format!(
                "KodBox 登录失败: {}",
                v.get("data").and_then(|d| d.as_str()).unwrap_or("未知错误")
            ));
        }
        let token = v
            .get("info")
            .and_then(|i| i.as_str())
            .unwrap_or("")
            .to_string();
        if token.is_empty() {
            return Err("KodBox 登录未返回 accessToken".into());
        }
        self.save_token(&token);
        Ok(token)
    }

    pub async fn validate(&self) -> Result<(), String> {
        self.login().await?;
        Ok(())
    }

    /// 统一请求：accessToken 与业务参数同走 form 表单；code="10001" 时重登重试一次
    async fn request(
        &self,
        pathname: &str,
        form: Vec<(String, String)>,
    ) -> Result<Value, String> {
        let send = |token: String| {
            let mut fields: Vec<(String, String)> =
                vec![("accessToken".into(), token)];
            fields.extend(form.clone());
            self.http
                .post(format!("{}{pathname}", self.address))
                .form(&fields)
        };
        let token = self.get_token().await?;
        let resp = send(token)
            .send()
            .await
            .map_err(|e| format!("KodBox 请求失败: {e}"))?;
        let text = resp.text().await.unwrap_or_default();
        let v: Value = serde_json::from_str(&text).unwrap_or(json!({}));
        // code 为字符串且为 10001 → token 过期，重登再试
        if v.get("code").and_then(|c| c.as_str()) == Some("10001") {
            self.authorization.lock().unwrap().clear();
            let token = self.login().await?;
            let resp = send(token)
                .send()
                .await
                .map_err(|e| format!("KodBox 请求失败: {e}"))?;
            let text = resp.text().await.unwrap_or_default();
            return serde_json::from_str(&text).map_err(|e| format!("解析失败: {e}"));
        }
        Ok(v)
    }

    /// 校验业务 code（bool true = 成功）
    fn check(v: &Value) -> Result<(), String> {
        match v.get("code") {
            Some(Value::Bool(true)) => Ok(()),
            _ => Err(format!(
                "KodBox 操作失败: {}",
                v.get("data")
                    .map(|d| match d {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    })
                    .unwrap_or_else(|| "未知错误".into())
            )),
        }
    }

    /// fid → KodBox path（根 = root_path，对齐 Go：不带前导 '/'，空根传 ""）
    fn resolve(&self, fid: &str) -> String {
        let fid = fid.trim();
        if fid.is_empty() || fid == "0" || fid == "/" {
            return self.root_path.clone();
        }
        fid.to_string()
    }

    pub async fn list(&self, parent_fid: &str) -> Result<Vec<Entry>, String> {
        let path = self.resolve(parent_fid);
        let v = self
            .request("/?explorer/list/path", vec![("path".into(), path)])
            .await?;
        Self::check(&v)?;
        let mut out = Vec::new();
        for key in ["folderList", "fileList"] {
            if let Some(items) = v.get("data").and_then(|d| d.get(key)).and_then(|x| x.as_array()) {
                for f in items {
                    let name = f.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string();
                    let fpath = f.get("path").and_then(|p| p.as_str()).unwrap_or("").to_string();
                    if name.is_empty() || fpath.is_empty() {
                        continue;
                    }
                    let is_dir = key == "folderList"
                        || f.get("type").and_then(|t| t.as_str()) == Some("folder");
                    let size = f.get("size").and_then(|s| s.as_u64()).unwrap_or(0);
                    let mtime = f.get("modifyTime").and_then(|t| t.as_i64()).map(|s| s * 1000);
                    out.push(Entry {
                        fid: fpath,
                        name,
                        size: if is_dir { 0 } else { size },
                        is_dir,
                        updated_at: mtime,
                        etag: None,
                        s3_key_flag: None,
                        file_type: None,
                        extra: None,
                    });
                }
            }
        }
        Ok(out)
    }

    pub async fn download(&self, e: &Entry) -> Result<DownloadInfo, String> {
        if e.is_dir {
            return Err("目录无法下载".into());
        }
        let token = self.get_token().await?;
        let url = format!(
            "{}/?explorer/index/fileOut&path={}&download=1&accessToken={}",
            self.address,
            urlencode(&self.resolve(&e.fid)),
            urlencode(&token)
        );
        Ok(DownloadInfo {
            url,
            headers: vec![],
            proxy: false,
            local_path: None,
            ..Default::default()
        })
    }

    pub async fn mkdir(&self, parent_fid: &str, name: &str) -> Result<(), String> {
        // 对齐 Go filepath.Join(parent, name)：parent 为空时不加前导 '/'
        let parent = self.resolve(parent_fid);
        let parent = parent.trim_end_matches('/');
        let name = name.trim_matches('/');
        let new_dir = if parent.is_empty() {
            name.to_string()
        } else {
            format!("{parent}/{name}")
        };
        let v = self
            .request("/?explorer/index/mkdir", vec![("path".into(), new_dir)])
            .await?;
        Self::check(&v)
    }

    pub async fn rename(&self, _parent_fid: &str, e: &Entry, new_name: &str) -> Result<(), String> {
        let v = self
            .request(
                "/?explorer/index/pathRename",
                vec![
                    ("path".into(), self.resolve(&e.fid)),
                    ("newName".into(), new_name.into()),
                ],
            )
            .await?;
        Self::check(&v)
    }

    fn data_arr(path: &str, name: &str) -> String {
        format!("[{{\"path\": \"{path}\", \"name\": \"{name}\"}}]")
    }

    pub async fn move_entry(
        &self,
        _parent_fid: &str,
        e: &Entry,
        dst_dir_fid: &str,
    ) -> Result<(), String> {
        let v = self
            .request(
                "/?explorer/index/pathCuteTo",
                vec![
                    ("dataArr".into(), Self::data_arr(&self.resolve(&e.fid), &e.name)),
                    ("path".into(), self.resolve(dst_dir_fid)),
                ],
            )
            .await?;
        Self::check(&v)
    }

    pub async fn copy(
        &self,
        _parent_fid: &str,
        e: &Entry,
        dst_dir_fid: &str,
    ) -> Result<(), String> {
        let v = self
            .request(
                "/?explorer/index/pathCopyTo",
                vec![
                    ("dataArr".into(), Self::data_arr(&self.resolve(&e.fid), &e.name)),
                    ("path".into(), self.resolve(dst_dir_fid)),
                ],
            )
            .await?;
        Self::check(&v)
    }

    pub async fn remove(&self, _parent_fid: &str, e: &Entry) -> Result<(), String> {
        let v = self
            .request(
                "/?explorer/index/pathDelete",
                vec![
                    ("dataArr".into(), Self::data_arr(&self.resolve(&e.fid), &e.name)),
                    ("shiftDelete".into(), "1".into()),
                ],
            )
            .await?;
        Self::check(&v)
    }

    pub async fn put(&self, dst_dir_fid: &str, mut input: PutInput) -> Result<(), String> {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        let mut tmp = [0u8; 64 * 1024];
        loop {
            let n = input
                .reader
                .read(&mut tmp)
                .await
                .map_err(|e| format!("读上传流失败: {e}"))?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if buf.len() > 500 * 1024 * 1024 {
                return Err("单文件上传暂限 500MB".into());
            }
        }
        // 对齐 Go request()+Put：accessToken 作为表单字段（SetFormData）与 path、file
        // 同在 multipart 表单中，而不是 HTTP 头；code="10001" 时重登并重试一次
        let path = self.resolve(dst_dir_fid);
        let url = format!("{}/?explorer/upload/fileUpload", self.address);
        let name = input.name.clone();
        let send = |token: String, data: Vec<u8>| {
            let part = reqwest::multipart::Part::bytes(data).file_name(name.clone());
            let form = reqwest::multipart::Form::new()
                .text("accessToken", token)
                .text("path", path.clone())
                .part("file", part);
            self.http.post(&url).multipart(form)
        };
        let token = self.get_token().await?;
        let resp = send(token, buf.clone())
            .send()
            .await
            .map_err(|e| format!("KodBox 上传失败: {e}"))?;
        let text = resp.text().await.unwrap_or_default();
        let mut v: Value = serde_json::from_str(&text).unwrap_or(json!({}));
        if v.get("code").and_then(|c| c.as_str()) == Some("10001") {
            self.authorization.lock().unwrap().clear();
            let token = self.login().await?;
            let resp = send(token, buf)
                .send()
                .await
                .map_err(|e| format!("KodBox 上传失败: {e}"))?;
            let text = resp.text().await.unwrap_or_default();
            v = serde_json::from_str(&text).unwrap_or(json!({}));
        }
        Self::check(&v)
    }
}

/// 对齐 Go utils.FixAndCleanPath + TrimPrefix("/")：
/// 统一分隔符、折叠多余 '/'、处理 "." 与 ".."，结果不带前导/尾随 '/'
fn clean_root_path(p: &str) -> String {
    let p = p.trim().replace('\\', "/");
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
    parts.join("/")
}

fn truncate(s: &str, n: usize) -> String {
    if s.len() <= n {
        s.to_string()
    } else {
        // 回退到 UTF-8 字符边界，避免中文错误信息切片 panic
        let mut end = n;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &s[..end])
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
