//! Seafile 驱动（对齐 Go 版 drivers/seafile）
//!
//! - 地址 + Token（优先）或账号密码登录 /api2/auth-token/
//! - 根目录三种情况（对齐 Go Init）：
//!   1. 配置了 repoId：根目录 = 该资料库内 root_path
//!   2. 未配置 repoId 且 root_path 为 "/"：根目录 = 资料库列表
//!   3. 未配置 repoId 且 root_path 形如 "/库名/子目录"：按库名匹配资料库，根目录 = 该库内 "/子目录"
//! - Entry.fid 编码为 "{repoId}:{path}"（repoId 为 uuid 不含冒号），根目录 fid = "/"
//! - 加密资料库解密结果缓存：成功 30 分钟内、失败 10 秒内不再请求（对齐 Go decryptLibrary）

use super::{DownloadInfo, PutInput};
use crate::config::{Credential, Entry, Store};
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 解密成功后的缓存时长（Go: 30 分钟）
const DECRYPT_OK_TTL: Duration = Duration::from_secs(30 * 60);
/// 解密失败后的冷却时长（Go: 10 秒）
const DECRYPT_FAIL_TTL: Duration = Duration::from_secs(10);

/// 资料库状态缓存（是否加密 + 最近一次解密结果）
#[derive(Debug, Clone, Default)]
struct RepoState {
    encrypted: Option<bool>,
    /// (是否成功, 时间)
    decrypt: Option<(bool, Instant)>,
}

pub struct Seafile {
    account_id: String,
    address: String,
    http: Client,
    username: String,
    password: String,
    token: Mutex<String>,
    repo_id: String,
    repo_pwd: String,
    /// 已规范化：以 "/" 开头、无尾部 "/"（根为 "/"）
    root_path: String,
    /// 情况 3（按库名定位）解析出的 (repo_id, 库内路径)
    resolved_root: Mutex<Option<(String, String)>>,
    repo_state: Mutex<HashMap<String, RepoState>>,
    store: Arc<Store>,
}

impl Seafile {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        account_id: &str,
        address: String,
        username: String,
        password: String,
        token: String,
        repo_id: String,
        repo_pwd: String,
        root_path: String,
        store: Arc<Store>,
    ) -> Self {
        let address = address.trim().trim_end_matches('/').to_string();
        Seafile {
            account_id: account_id.to_string(),
            address,
            http: Client::new(),
            username: username.trim().to_string(),
            password,
            token: Mutex::new(token.trim().to_string()),
            repo_id: repo_id.trim().to_string(),
            repo_pwd,
            root_path: clean_path(&root_path),
            resolved_root: Mutex::new(None),
            repo_state: Mutex::new(HashMap::new()),
            store,
        }
    }

    fn save_token(&self, token: &str) {
        *self.token.lock().unwrap() = token.to_string();
        let t = token.to_string();
        let id = self.account_id.clone();
        self.store.update_credential(&id, |cred| {
            if let Credential::Seafile { token, .. } = cred {
                *token = t.clone();
            }
        });
    }

    /// 账号密码换 Token（POST /api2/auth-token/）
    async fn login(&self) -> Result<String, String> {
        let url = format!("{}/api2/auth-token/", self.address);
        let resp = self
            .http
            .post(&url)
            .form(&[("username", self.username.as_str()), ("password", self.password.as_str())])
            .send()
            .await
            .map_err(|e| format!("Seafile 登录请求失败: {e}"))?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        if status >= 400 {
            return Err(format!("Seafile 获取 token 失败 ({status}): {}", truncate(&text, 200)));
        }
        let v: Value = serde_json::from_str(&text).map_err(|e| format!("Seafile 响应解析失败: {e}"))?;
        let token = v
            .get("token")
            .and_then(|t| t.as_str())
            .unwrap_or("")
            .to_string();
        if token.is_empty() {
            return Err("Seafile 登录未返回 token".into());
        }
        Ok(token)
    }

    /// Token 优先；否则账号密码换 Token
    async fn get_token(&self) -> Result<String, String> {
        let cur = self.token.lock().unwrap().clone();
        if !cur.is_empty() {
            return Ok(cur);
        }
        if self.username.is_empty() {
            return Err("Seafile 需要 token 或账号密码".into());
        }
        let token = self.login().await?;
        self.save_token(&token);
        Ok(token)
    }

    /// 401 后重新获取 token：
    /// - 配置了账号密码：重新登录并写回（不先清空，登录失败时保留原 token）
    /// - 只配置了 token：不清空用户配置的 token，直接报错（对齐 Go：Token 模式只复用该 Token）
    async fn relogin(&self) -> Result<String, String> {
        if self.username.is_empty() {
            return Err(
                "Seafile token 无效或已过期（401），且未配置账号密码无法自动重新登录，请更新 token"
                    .into(),
            );
        }
        let token = self.login().await?;
        self.save_token(&token);
        Ok(token)
    }

    pub async fn validate(&self) -> Result<(), String> {
        self.get_token().await?;
        if !self.repo_id.is_empty() {
            // 对齐 Go Init：getLibraryInfo(repoId)
            let (status, _) = self
                .request(
                    reqwest::Method::GET,
                    &format!("/api2/repos/{}/", self.repo_id),
                    None,
                    None,
                )
                .await?;
            if status >= 400 {
                return Err(format!("Seafile 资料库 {} 不存在或无权限 ({status})", self.repo_id));
            }
        } else if self.root_path.len() > 1 {
            // 对齐 Go Init：按库名定位根目录，找不到则报错
            self.root().await?;
        } else {
            let (status, _) = self
                .request(reqwest::Method::GET, "/api2/repos/", None, None)
                .await?;
            if status >= 400 {
                return Err(format!("Seafile 连接失败 ({status})"));
            }
        }
        Ok(())
    }

    /// 带授权请求；401 时重新获取 token 重试一次（对齐 Go request 的 2 次循环）
    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        query: Option<Vec<(String, String)>>,
        form: Option<Vec<(String, String)>>,
    ) -> Result<(u16, String), String> {
        let auth = self.get_token().await?;
        let url = if path.starts_with("http") {
            path.to_string()
        } else {
            format!("{}{path}", self.address)
        };
        let send = |token: String| {
            let mut req = self
                .http
                .request(method.clone(), &url)
                .header("Authorization", format!("Token {token}"));
            if let Some(q) = &query {
                req = req.query(q);
            }
            if let Some(f) = &form {
                req = req.form(f);
            }
            req
        };
        let resp = send(auth)
            .send()
            .await
            .map_err(|e| format!("Seafile 请求失败: {e}"))?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        if status == 401 {
            let auth = self.relogin().await?;
            let resp = send(auth)
                .send()
                .await
                .map_err(|e| format!("Seafile 请求失败: {e}"))?;
            let status2 = resp.status().as_u16();
            let text2 = resp.text().await.unwrap_or_default();
            return Ok((status2, text2));
        }
        Ok((status, text))
    }

    /// 拉取资料库列表（同时缓存每个库的 encrypted 标记）
    async fn fetch_libraries(&self) -> Result<Vec<Value>, String> {
        let (status, text) = self
            .request(reqwest::Method::GET, "/api2/repos/", None, None)
            .await?;
        if status >= 400 {
            return Err(format!("Seafile 资料库列表失败 ({status}): {}", truncate(&text, 200)));
        }
        let arr: Value = serde_json::from_str(&text).map_err(|e| format!("解析失败: {e}"))?;
        let items = arr.as_array().cloned().unwrap_or_default();
        {
            let mut st = self.repo_state.lock().unwrap();
            for f in &items {
                let id = f.get("id").and_then(|i| i.as_str()).unwrap_or("");
                if id.is_empty() {
                    continue;
                }
                if let Some(enc) = f.get("encrypted").and_then(|b| b.as_bool()) {
                    st.entry(id.to_string()).or_default().encrypted = Some(enc);
                }
            }
        }
        Ok(items)
    }

    /// 根目录解析：Some((repo, path)) = 落在某资料库内；None = 资料库列表层
    async fn root(&self) -> Result<Option<(String, String)>, String> {
        if !self.repo_id.is_empty() {
            return Ok(Some((self.repo_id.clone(), self.root_path.clone())));
        }
        if self.root_path.len() <= 1 {
            return Ok(None);
        }
        if let Some(r) = self.resolved_root.lock().unwrap().clone() {
            return Ok(Some(r));
        }
        // 对齐 Go Init：CutPrefix(RootFolderPath[1:], library.Name)
        let libs = self.fetch_libraries().await?;
        let rel = &self.root_path[1..]; // root_path 以 ASCII '/' 开头，按字节切安全
        for lib in libs {
            let name = lib.get("name").and_then(|n| n.as_str()).unwrap_or("");
            let id = lib.get("id").and_then(|i| i.as_str()).unwrap_or("");
            if name.is_empty() || id.is_empty() {
                continue;
            }
            let Some(rest) = rel.strip_prefix(name) else { continue };
            let p = if rest.is_empty() {
                "/".to_string()
            } else if rest.starts_with('/') {
                rest.to_string()
            } else {
                continue;
            };
            let r = (id.to_string(), p);
            *self.resolved_root.lock().unwrap() = Some(r.clone());
            return Ok(Some(r));
        }
        Err(format!("Seafile 未找到根目录 {} 对应的资料库", self.root_path))
    }

    /// 解析 fid → (repo_id, path)；根目录按配置推导（repo 为空表示资料库列表层）
    async fn parse(&self, fid: &str) -> Result<(String, String), String> {
        let fid = fid.trim();
        if fid.is_empty() || fid == "0" || fid == "/" {
            return Ok(self
                .root()
                .await?
                .unwrap_or_else(|| (String::new(), "/".to_string())));
        }
        Ok(match fid.split_once(':') {
            Some((repo, path)) => (repo.to_string(), clean_path(path)),
            None => (fid.to_string(), "/".to_string()),
        })
    }

    fn make_fid(repo: &str, path: &str) -> String {
        format!("{repo}:{path}")
    }

    /// 加密资料库解密（对齐 Go 版 decryptLibrary，含结果缓存）
    async fn decrypt_library(&self, repo_id: &str) -> Result<(), String> {
        let cached = self
            .repo_state
            .lock()
            .unwrap()
            .get(repo_id)
            .cloned()
            .unwrap_or_default();
        let encrypted = match cached.encrypted {
            Some(b) => b,
            None => {
                let (status, text) = self
                    .request(
                        reqwest::Method::GET,
                        &format!("/api2/repos/{repo_id}/"),
                        None,
                        None,
                    )
                    .await?;
                if status >= 400 {
                    return Err(format!("Seafile 资料库 {repo_id} 信息获取失败 ({status})"));
                }
                let v: Value = serde_json::from_str(&text).unwrap_or(json!({}));
                let b = v.get("encrypted").and_then(|b| b.as_bool()).unwrap_or(false);
                self.repo_state
                    .lock()
                    .unwrap()
                    .entry(repo_id.to_string())
                    .or_default()
                    .encrypted = Some(b);
                b
            }
        };
        if !encrypted {
            return Ok(());
        }
        if self.repo_pwd.is_empty() {
            return Err("资料库已加密，请在配置中填写 repo_pwd".into());
        }
        if let Some((ok, at)) = cached.decrypt {
            let elapsed = at.elapsed();
            if ok && elapsed <= DECRYPT_OK_TTL {
                return Ok(());
            }
            if !ok && elapsed <= DECRYPT_FAIL_TTL {
                return Err("资料库密码不正确".into());
            }
        }
        let res = self
            .request(
                reqwest::Method::POST,
                &format!("/api2/repos/{repo_id}/"),
                None,
                Some(vec![("password".into(), self.repo_pwd.clone())]),
            )
            .await;
        let ok = matches!(&res, Ok((status, text)) if *status < 400 && text.contains("success"));
        self.repo_state
            .lock()
            .unwrap()
            .entry(repo_id.to_string())
            .or_default()
            .decrypt = Some((ok, Instant::now()));
        match res {
            Err(e) => Err(e),
            Ok(_) if !ok => Err("资料库密码不正确".into()),
            Ok(_) => Ok(()),
        }
    }

    pub async fn list(&self, parent_fid: &str) -> Result<Vec<Entry>, String> {
        let (repo, path) = self.parse(parent_fid).await?;
        // 根目录且未定位到资料库：列出资料库
        if repo.is_empty() {
            let items = self.fetch_libraries().await?;
            let mut out = Vec::new();
            for f in &items {
                let name = f.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string();
                let id = f.get("id").and_then(|i| i.as_str()).unwrap_or("").to_string();
                if name.is_empty() || id.is_empty() {
                    continue;
                }
                let mtime = f.get("mtime").and_then(|m| m.as_i64()).map(|s| s * 1000);
                out.push(Entry {
                    fid: Self::make_fid(&id, "/"),
                    name,
                    size: 0,
                    is_dir: true,
                    updated_at: mtime,
                    etag: None,
                    s3_key_flag: None,
                    file_type: None,
                    extra: None,
                });
            }
            return Ok(out);
        }

        // 进入具体资料库：加密库先解密（有缓存）
        self.decrypt_library(&repo).await?;

        // 查询路径与子项路径统一使用解析后的 path（根目录时已是 root_path / 库内子目录），
        // 修复：旧实现子项用 "/" 拼接，丢失 root_path 前缀
        let (status, text) = self
            .request(
                reqwest::Method::GET,
                &format!("/api2/repos/{repo}/dir/"),
                Some(vec![("p".into(), path.clone())]),
                None,
            )
            .await?;
        if status >= 400 {
            return Err(format!("Seafile 列表失败 ({status}): {}", truncate(&text, 200)));
        }
        let arr: Value = serde_json::from_str(&text).map_err(|e| format!("解析失败: {e}"))?;
        let mut out = Vec::new();
        if let Some(items) = arr.as_array() {
            for f in items {
                let name = f.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string();
                if name.is_empty() {
                    continue;
                }
                let typ = f.get("type").and_then(|t| t.as_str()).unwrap_or("file");
                let is_dir = typ == "dir";
                let size = f.get("size").and_then(|s| s.as_u64()).unwrap_or(0);
                let mtime = f.get("mtime").and_then(|m| m.as_i64()).map(|s| s * 1000);
                let item_path = join_path(&path, &name);
                out.push(Entry {
                    fid: Self::make_fid(&repo, &item_path),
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
        Ok(out)
    }

    pub async fn download(&self, e: &Entry) -> Result<DownloadInfo, String> {
        if e.is_dir {
            return Err("目录无法下载".into());
        }
        let (repo, path) = self.parse(&e.fid).await?;
        if repo.is_empty() {
            return Err("无效的文件标识".into());
        }
        let (status, text) = self
            .request(
                reqwest::Method::GET,
                &format!("/api2/repos/{repo}/file/"),
                Some(vec![
                    ("p".into(), path),
                    ("reuse".into(), "1".into()),
                ]),
                None,
            )
            .await?;
        if status >= 400 {
            return Err(format!("Seafile 获取下载链接失败 ({status}): {}", truncate(&text, 200)));
        }
        let url = text.trim().trim_matches('"').to_string();
        if url.is_empty() {
            return Err("Seafile 未返回下载链接".into());
        }
        Ok(DownloadInfo {
            url,
            headers: vec![],
            proxy: false,
            local_path: None,
            ..Default::default()
        })
    }

    pub async fn mkdir(&self, parent_fid: &str, name: &str) -> Result<(), String> {
        let (repo, path) = self.parse(parent_fid).await?;
        if repo.is_empty() {
            return Err("请在资料库内创建文件夹".into());
        }
        let dir_path = join_path(&path, name.trim_matches('/'));
        let (status, text) = self
            .request(
                reqwest::Method::POST,
                &format!("/api2/repos/{repo}/dir/"),
                Some(vec![("p".into(), dir_path)]),
                Some(vec![("operation".into(), "mkdir".into())]),
            )
            .await?;
        if status >= 400 {
            return Err(format!("Seafile 创建文件夹失败 ({status}): {}", truncate(&text, 200)));
        }
        Ok(())
    }

    pub async fn rename(&self, _parent_fid: &str, e: &Entry, new_name: &str) -> Result<(), String> {
        let (repo, path) = self.parse(&e.fid).await?;
        if repo.is_empty() {
            return Err("不支持重命名资料库列表根目录".into());
        }
        let (status, text) = self
            .request(
                reqwest::Method::POST,
                &format!("/api2/repos/{repo}/file/"),
                Some(vec![("p".into(), path)]),
                Some(vec![
                    ("operation".into(), "rename".into()),
                    ("newname".into(), new_name.into()),
                ]),
            )
            .await?;
        if status >= 400 {
            return Err(format!("Seafile 重命名失败 ({status}): {}", truncate(&text, 200)));
        }
        Ok(())
    }

    pub async fn move_entry(
        &self,
        _parent_fid: &str,
        e: &Entry,
        dst_dir_fid: &str,
    ) -> Result<(), String> {
        let (repo, path) = self.parse(&e.fid).await?;
        let (dst_repo, dst_path) = self.parse(dst_dir_fid).await?;
        if repo.is_empty() || dst_repo.is_empty() {
            return Err("请在资料库内移动".into());
        }
        let (status, text) = self
            .request(
                reqwest::Method::POST,
                &format!("/api2/repos/{repo}/file/"),
                Some(vec![("p".into(), path)]),
                Some(vec![
                    ("operation".into(), "move".into()),
                    ("dst_repo".into(), dst_repo),
                    ("dst_dir".into(), dst_path),
                ]),
            )
            .await?;
        if status >= 400 {
            return Err(format!("Seafile 移动失败 ({status}): {}", truncate(&text, 200)));
        }
        Ok(())
    }

    pub async fn copy(
        &self,
        _parent_fid: &str,
        e: &Entry,
        dst_dir_fid: &str,
    ) -> Result<(), String> {
        let (repo, path) = self.parse(&e.fid).await?;
        let (dst_repo, dst_path) = self.parse(dst_dir_fid).await?;
        if repo.is_empty() || dst_repo.is_empty() {
            return Err("请在资料库内复制".into());
        }
        let (status, text) = self
            .request(
                reqwest::Method::POST,
                &format!("/api2/repos/{repo}/file/"),
                Some(vec![("p".into(), path)]),
                Some(vec![
                    ("operation".into(), "copy".into()),
                    ("dst_repo".into(), dst_repo),
                    ("dst_dir".into(), dst_path),
                ]),
            )
            .await?;
        if status >= 400 {
            return Err(format!("Seafile 复制失败 ({status}): {}", truncate(&text, 200)));
        }
        Ok(())
    }

    pub async fn remove(&self, _parent_fid: &str, e: &Entry) -> Result<(), String> {
        let (repo, path) = self.parse(&e.fid).await?;
        if repo.is_empty() {
            return Err("不支持删除资料库列表根目录".into());
        }
        let (status, text) = self
            .request(
                reqwest::Method::DELETE,
                &format!("/api2/repos/{repo}/file/"),
                Some(vec![("p".into(), path)]),
                None,
            )
            .await?;
        if status >= 400 {
            return Err(format!("Seafile 删除失败 ({status}): {}", truncate(&text, 200)));
        }
        Ok(())
    }

    /// 对齐 Go Put：GET upload-link → multipart（parent_dir / replace=1 / file）流式上传，不整份读入内存
    pub async fn put(&self, dst_dir_fid: &str, input: PutInput) -> Result<(), String> {
        use tokio_util::io::ReaderStream;
        let (repo, path) = self.parse(dst_dir_fid).await?;
        if repo.is_empty() {
            return Err("请上传到具体资料库内".into());
        }
        // 1. 取 upload-link
        let (status, text) = self
            .request(
                reqwest::Method::GET,
                &format!("/api2/repos/{repo}/upload-link/"),
                Some(vec![("p".into(), path.clone())]),
                None,
            )
            .await?;
        if status >= 400 {
            return Err(format!("Seafile 获取上传链接失败 ({status}): {}", truncate(&text, 200)));
        }
        let mut upload_link = text.trim().trim_matches('"').to_string();
        if upload_link.is_empty() {
            return Err("Seafile 未返回上传链接".into());
        }
        if !upload_link.starts_with("http") {
            upload_link = format!("{}{upload_link}", self.address);
        }

        // 2. 流式 multipart 上传（对齐 Go 版 SetFileReader）
        let token = self.get_token().await?;
        let size = input.size;
        let body = reqwest::Body::wrap_stream(ReaderStream::with_capacity(input.reader, 64 * 1024));
        let part = if size > 0 {
            reqwest::multipart::Part::stream_with_length(body, size)
        } else {
            reqwest::multipart::Part::stream(body)
        }
        .file_name(input.name.clone());
        let form = reqwest::multipart::Form::new()
            .text("parent_dir", path)
            .text("replace", "1")
            .part("file", part);
        let resp = self
            .http
            .post(&upload_link)
            .header("Authorization", format!("Token {token}"))
            .multipart(form)
            .send()
            .await
            .map_err(|e| format!("Seafile 上传失败: {e}"))?;
        let status = resp.status().as_u16();
        if status >= 400 {
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("Seafile 上传失败 ({status}): {}", truncate(&text, 200)));
        }
        Ok(())
    }
}

/// 按字符边界截断（避免中文 panic）
fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let t: String = s.chars().take(n).collect();
        format!("{t}…")
    }
}

/// 对齐 Go utils.FixAndCleanPath：补前导 "/"，处理 "." / ".."，去尾部 "/"
fn clean_path(p: &str) -> String {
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
    if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    }
}

fn join_path(base: &str, sub: &str) -> String {
    let base = base.trim_end_matches('/');
    let sub = sub.trim_matches('/');
    if sub.is_empty() {
        if base.is_empty() {
            "/".to_string()
        } else {
            base.to_string()
        }
    } else if base.is_empty() {
        format!("/{sub}")
    } else {
        format!("{base}/{sub}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_clean_path() {
        assert_eq!(clean_path(""), "/");
        assert_eq!(clean_path("/"), "/");
        assert_eq!(clean_path("lib/sub/"), "/lib/sub");
        assert_eq!(clean_path("/a/./b/../c"), "/a/c");
    }

    #[test]
    fn test_join_path() {
        assert_eq!(join_path("/", "a"), "/a");
        assert_eq!(join_path("/root", "a"), "/root/a");
    }

    #[test]
    fn test_truncate_cjk() {
        assert_eq!(truncate("中文字符", 2), "中文…");
    }
}
