//! SFTP 驱动（对齐 Go 版 drivers/sftp）
//!
//! 基于 russh + russh-sftp：列表 / 下载流 / 建目录 / 重命名 / 移动 / 删除 / 上传。
//!
//! - 连接复用：缓存一个 SSH + SFTP 会话（对齐 Go 的长连接 client），
//!   操作失败时探活，确认断线才重连并重试一次（对齐 Go `clientReconnectOnConnectionError`）。
//!   建连在缓存锁内完成，并发请求只会建一次连接（对齐 Go singleflight）；建连超时 10s。
//! - 符号链接：ReadLink + Stat 跟随解析；解析目标失败时，开启 ignore_symlink_error
//!   则按链接本身返回，否则整个 List 报错（对齐 Go `fileToObj`）。
//! - 删除目录：递归删除（对齐 Go `removeDirectory`）。
//! - 下载：`open_reader` 直接返回远端文件流（支持起始偏移）；`open_stream`（api 层
//!   目前只接受本地文件路径）基于 `open_reader` 分块写临时文件。

use super::{DownloadInfo, PutInput};
use crate::config::Entry;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Mutex;

/// 建连超时（Go: ssh.ClientConfig.Timeout = 10s）
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// 出错后探活超时
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// 流式拷贝缓冲区
const BUF_SIZE: usize = 256 * 1024;

type BoxFut<T> = Pin<Box<dyn Future<Output = Result<T, String>> + Send>>;

pub struct Sftp {
    address: String,
    username: String,
    password: String,
    private_key: String,
    passphrase: String,
    root_path: String,
    ignore_symlink_error: bool,
    /// 缓存的 SSH/SFTP 会话（None = 尚未连接或已判定断线）
    conn: Mutex<Option<Arc<SftpConn>>>,
}

/// 一个 SSH 连接 + 其上的 SFTP 会话。
/// `_ssh` 必须与 sftp 会话同生命周期保存：Handle 被 drop 后 SSH 连接即关闭。
struct SftpConn {
    sftp: russh_sftp::client::SftpSession,
    _ssh: Mutex<russh::client::Handle<Handler>>,
}

struct Handler;

#[async_trait::async_trait]
impl russh::client::Handler for Handler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        _server_public_key: &russh_keys::key::PublicKey,
    ) -> Result<bool, Self::Error> {
        // 与 Go 一致：InsecureIgnoreHostKey
        Ok(true)
    }
}

/// 远端文件读取流：持有会话引用，保证读取期间 SSH 连接不被释放
struct ConnReader {
    inner: Pin<Box<dyn AsyncRead + Send>>,
    _conn: Arc<SftpConn>,
}

impl AsyncRead for ConnReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        self.get_mut().inner.as_mut().poll_read(cx, buf)
    }
}

impl Sftp {
    pub fn new(
        address: String,
        username: String,
        password: String,
        private_key: String,
        passphrase: String,
        root_path: String,
        ignore_symlink_error: bool,
    ) -> Self {
        let mut address = address.trim().to_string();
        if !address.contains(':') {
            address = format!("{address}:22");
        }
        let root_path = if root_path.trim().is_empty() {
            "/".into()
        } else {
            root_path.trim().to_string()
        };
        Sftp {
            address,
            username,
            password,
            private_key,
            passphrase,
            root_path,
            ignore_symlink_error,
            conn: Mutex::new(None),
        }
    }

    fn resolve(&self, fid: &str) -> String {
        let fid = fid.trim();
        if fid.is_empty() || fid == "0" {
            return self.root_path.clone();
        }
        if fid.starts_with('/') {
            if self.root_path == "/" {
                fid.to_string()
            } else {
                format!("{}{}", self.root_path.trim_end_matches('/'), fid)
            }
        } else {
            format!("{}/{}", self.root_path.trim_end_matches('/'), fid)
        }
    }

    /// 新建一个 SSH 连接并打开 SFTP 子系统（对齐 Go `_initClient`）
    async fn connect(&self) -> Result<SftpConn, String> {
        let config = Arc::new(russh::client::Config::default());
        let mut session = tokio::time::timeout(
            CONNECT_TIMEOUT,
            russh::client::connect(config, self.address.as_str(), Handler),
        )
        .await
        .map_err(|_| format!("SSH 连接超时 {}", self.address))?
        .map_err(|e| format!("SSH 连接失败 {}: {e}", self.address))?;

        // russh 0.45: authenticate_* 返回 Result<bool, Error>（无 .success()）
        let auth_ok = if !self.private_key.trim().is_empty() {
            let key_data = self.private_key.clone();
            let key = if self.passphrase.is_empty() {
                russh_keys::decode_secret_key(&key_data, None)
            } else {
                russh_keys::decode_secret_key(&key_data, Some(&self.passphrase))
            }
            .map_err(|e| format!("解析私钥失败: {e}"))?;
            session
                .authenticate_publickey(&self.username, Arc::new(key))
                .await
                .map_err(|e| format!("公钥认证失败: {e}"))?
        } else {
            session
                .authenticate_password(&self.username, &self.password)
                .await
                .map_err(|e| format!("密码认证失败: {e}"))?
        };
        if !auth_ok {
            return Err("SFTP 认证失败（用户名/密码/私钥）".into());
        }

        let channel = session
            .channel_open_session()
            .await
            .map_err(|e| format!("打开 channel 失败: {e}"))?;
        channel
            .request_subsystem(true, "sftp")
            .await
            .map_err(|e| format!("请求 sftp 子系统失败: {e}"))?;
        let sftp = russh_sftp::client::SftpSession::new(channel.into_stream())
            .await
            .map_err(|e| format!("SFTP 握手失败: {e}"))?;
        Ok(SftpConn {
            sftp,
            _ssh: Mutex::new(session),
        })
    }

    /// 取缓存会话；没有则建连（锁内建连 = singleflight）
    async fn get_conn(&self) -> Result<Arc<SftpConn>, String> {
        let mut guard = self.conn.lock().await;
        if let Some(c) = guard.as_ref() {
            return Ok(c.clone());
        }
        let c = Arc::new(self.connect().await?);
        *guard = Some(c.clone());
        Ok(c)
    }

    /// 丢弃指定的会话（仅当缓存里仍是它时，避免把别人刚重连的新会话踢掉）
    async fn invalidate(&self, old: &Arc<SftpConn>) {
        let mut guard = self.conn.lock().await;
        let same = guard.as_ref().map(|c| Arc::ptr_eq(c, old)).unwrap_or(false);
        if same {
            *guard = None;
        }
    }

    /// 探活：一次 realpath(".") 往返
    async fn is_alive(c: &SftpConn) -> bool {
        matches!(
            tokio::time::timeout(PROBE_TIMEOUT, c.sftp.canonicalize(".")).await,
            Ok(Ok(_))
        )
    }

    /// 取一个可用会话：缓存会话探活失败则重连
    async fn get_live_conn(&self) -> Result<Arc<SftpConn>, String> {
        let c = self.get_conn().await?;
        if Self::is_alive(&c).await {
            return Ok(c);
        }
        self.invalidate(&c).await;
        self.get_conn().await
    }

    /// 在缓存会话上执行操作；失败且确认连接已断时重连并重试一次
    async fn with_sftp<F, T>(&self, f: F) -> Result<T, String>
    where
        F: Fn(Arc<SftpConn>) -> BoxFut<T> + Send + Sync,
        T: Send + 'static,
    {
        let c = self.get_conn().await?;
        match f(c.clone()).await {
            Ok(v) => Ok(v),
            Err(e) => {
                if Self::is_alive(&c).await {
                    return Err(e);
                }
                self.invalidate(&c).await;
                let c2 = self.get_conn().await?;
                f(c2).await
            }
        }
    }

    pub async fn validate(&self) -> Result<(), String> {
        if self.username.trim().is_empty() {
            return Err("SFTP 需要 username".into());
        }
        if self.password.is_empty() && self.private_key.is_empty() {
            return Err("SFTP 需要 password 或 private_key".into());
        }
        // 配置可能变更：丢弃旧会话，强制按当前配置重新建连
        *self.conn.lock().await = None;
        self.with_sftp(|c| -> BoxFut<()> {
            Box::pin(async move {
                let _ = c
                    .sftp
                    .read_dir(".")
                    .await
                    .map_err(|e| format!("SFTP 列目录失败: {e}"))?;
                Ok::<(), String>(())
            })
        })
        .await
    }

    pub async fn list(&self, parent_fid: &str) -> Result<Vec<Entry>, String> {
        let path = self.resolve(parent_fid);
        let ignore = self.ignore_symlink_error;
        let root = self.root_path.clone();
        self.with_sftp(move |c| -> BoxFut<Vec<Entry>> {
            let path = path.clone();
            let root = root.clone();
            Box::pin(async move {
                let entries = c
                    .sftp
                    .read_dir(&path)
                    .await
                    .map_err(|e| format!("SFTP list {path}: {e}"))?;
                let mut out = Vec::new();
                for ent in entries {
                    let name = ent.file_name();
                    if name == "." || name == ".." {
                        continue;
                    }
                    let meta = ent.metadata();
                    let link_is_dir = meta.file_type().is_dir();
                    let link_size = meta.size.unwrap_or(0);
                    let link_mtime = meta.mtime;
                    if !meta.file_type().is_symlink() {
                        out.push(entry_from(
                            &root,
                            &path,
                            &name,
                            link_is_dir,
                            link_size,
                            link_mtime,
                        ));
                        continue;
                    }
                    // 符号链接：ReadLink + Stat（对齐 Go fileToObj）
                    let full = join_path(&path, &name);
                    let target = c
                        .sftp
                        .read_link(&full)
                        .await
                        .map_err(|e| format!("SFTP readlink {full}: {e}"))?;
                    let target = if target.starts_with('/') {
                        target
                    } else {
                        join_path(&path, &target)
                    };
                    match c.sftp.metadata(&target).await {
                        Ok(m) => out.push(entry_from(
                            &root,
                            &path,
                            &name,
                            m.file_type().is_dir(),
                            m.size.unwrap_or(0),
                            m.mtime,
                        )),
                        Err(err) => {
                            if ignore {
                                // Go: IgnoreSymlinkError 时按链接自身属性返回
                                out.push(entry_from(
                                    &root,
                                    &path,
                                    &name,
                                    link_is_dir,
                                    link_size,
                                    link_mtime,
                                ));
                            } else {
                                return Err(format!(
                                    "SFTP 解析符号链接 {full} -> {target} 失败: {err}"
                                ));
                            }
                        }
                    }
                }
                Ok::<Vec<Entry>, String>(out)
            })
        })
        .await
    }

    pub async fn download(&self, e: &Entry) -> Result<DownloadInfo, String> {
        if e.is_dir {
            return Err("目录无法下载".into());
        }
        Ok(DownloadInfo {
            url: String::new(),
            headers: vec![],
            proxy: true,
            local_path: None,
            ..Default::default()
        })
    }

    /// 流式读取远端文件（对齐 Go Link 的 RangeReader）：从 `offset` 开始，
    /// 返回 (读取流, 剩余字节数)。流持有会话引用，可直接交给 HTTP 响应体。
    pub async fn open_reader(
        &self,
        e: &Entry,
        offset: u64,
    ) -> Result<(Pin<Box<dyn AsyncRead + Send>>, u64), String> {
        if e.is_dir {
            return Err("目录无法下载".into());
        }
        let remote = self.resolve(&e.fid);
        let c = self.get_live_conn().await?;
        let mut file = c
            .sftp
            .open(&remote)
            .await
            .map_err(|err| format!("SFTP open {remote}: {err}"))?;
        if offset > 0 {
            file.seek(std::io::SeekFrom::Start(offset))
                .await
                .map_err(|err| format!("SFTP seek {remote}: {err}"))?;
        }
        let reader = ConnReader {
            inner: Box::pin(file),
            _conn: c,
        };
        Ok((Box::pin(reader), e.size.saturating_sub(offset)))
    }

    /// api 层目前只接受本地文件：基于 open_reader 分块（256KB）写入临时文件
    pub async fn open_stream(&self, e: &Entry) -> Result<(PathBuf, u64), String> {
        let (mut reader, _) = self.open_reader(e, 0).await?;
        let tmp = std::env::temp_dir().join(format!("olrs-sftp-{}", uuid::Uuid::new_v4()));
        let mut local = tokio::fs::File::create(&tmp)
            .await
            .map_err(|err| format!("创建临时文件: {err}"))?;
        match copy_chunked(&mut reader, &mut local).await {
            Ok(n) => {
                let _ = local.flush().await;
                Ok((tmp, n))
            }
            Err(err) => {
                drop(local);
                let _ = tokio::fs::remove_file(&tmp).await;
                Err(err)
            }
        }
    }

    /// 对齐 Go MkdirAll：逐级创建，已存在的目录跳过
    pub async fn mkdir(&self, parent_fid: &str, name: &str) -> Result<(), String> {
        let path = join_path(&self.resolve(parent_fid), name);
        self.with_sftp(move |c| -> BoxFut<()> {
            let path = path.clone();
            Box::pin(async move {
                if let Ok(m) = c.sftp.metadata(&path).await {
                    if m.file_type().is_dir() {
                        return Ok(());
                    }
                    return Err(format!("SFTP mkdir: {path} 已存在且不是目录"));
                }
                let absolute = path.starts_with('/');
                let mut cur = String::new();
                for comp in path.split('/').filter(|s| !s.is_empty()) {
                    if absolute || !cur.is_empty() {
                        cur.push('/');
                    }
                    cur.push_str(comp);
                    match c.sftp.metadata(&cur).await {
                        Ok(m) if m.file_type().is_dir() => continue,
                        Ok(_) => return Err(format!("SFTP mkdir: {cur} 不是目录")),
                        Err(_) => {
                            c.sftp
                                .create_dir(&cur)
                                .await
                                .map_err(|e| format!("SFTP mkdir {cur}: {e}"))?;
                        }
                    }
                }
                Ok::<(), String>(())
            })
        })
        .await
    }

    pub async fn rename(&self, _parent_fid: &str, e: &Entry, new_name: &str) -> Result<(), String> {
        let src = self.resolve(&e.fid);
        let parent = src.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
        let dst = if parent.is_empty() {
            format!("/{new_name}")
        } else {
            format!("{parent}/{new_name}")
        };
        self.with_sftp(move |c| -> BoxFut<()> {
            let (src, dst) = (src.clone(), dst.clone());
            Box::pin(async move {
                c.sftp
                    .rename(&src, &dst)
                    .await
                    .map_err(|e| format!("SFTP rename: {e}"))?;
                Ok::<(), String>(())
            })
        })
        .await
    }

    pub async fn move_entry(
        &self,
        _parent_fid: &str,
        e: &Entry,
        dst_dir_fid: &str,
    ) -> Result<(), String> {
        let src = self.resolve(&e.fid);
        let dst = join_path(&self.resolve(dst_dir_fid), &e.name);
        self.with_sftp(move |c| -> BoxFut<()> {
            let (src, dst) = (src.clone(), dst.clone());
            Box::pin(async move {
                c.sftp
                    .rename(&src, &dst)
                    .await
                    .map_err(|e| format!("SFTP move: {e}"))?;
                Ok::<(), String>(())
            })
        })
        .await
    }

    /// Go 为 NotSupport；Rust 额外保留文件级复制（流式读出再写入）
    pub async fn copy(
        &self,
        _parent_fid: &str,
        e: &Entry,
        dst_dir_fid: &str,
    ) -> Result<(), String> {
        let src = self.resolve(&e.fid);
        let dst = join_path(&self.resolve(dst_dir_fid), &e.name);
        if e.is_dir {
            return Err("SFTP 暂不支持目录复制".into());
        }
        self.with_sftp(move |c| -> BoxFut<()> {
            let (src, dst) = (src.clone(), dst.clone());
            Box::pin(async move {
                let mut rf = c
                    .sftp
                    .open(&src)
                    .await
                    .map_err(|e| format!("open src: {e}"))?;
                let mut wf = c
                    .sftp
                    .create(&dst)
                    .await
                    .map_err(|e| format!("create dst: {e}"))?;
                copy_chunked(&mut rf, &mut wf).await?;
                wf.shutdown()
                    .await
                    .map_err(|e| format!("SFTP close dst: {e}"))?;
                Ok::<(), String>(())
            })
        })
        .await
    }

    /// 对齐 Go remove/removeDirectory：目录递归删除；目标不存在视为成功
    pub async fn remove(&self, _parent_fid: &str, e: &Entry) -> Result<(), String> {
        let path = self.resolve(&e.fid);
        self.with_sftp(move |c| -> BoxFut<()> {
            let path = path.clone();
            Box::pin(async move {
                // 用 lstat（不跟随）：指向目录的符号链接只删链接本身，不递归清空目标
                let meta = match c.sftp.symlink_metadata(&path).await {
                    Ok(m) => m,
                    Err(_) => return Ok(()), // Go: Stat 失败直接返回 nil
                };
                if !meta.file_type().is_dir() {
                    c.sftp
                        .remove_file(&path)
                        .await
                        .map_err(|e| format!("SFTP rm {path}: {e}"))?;
                    return Ok(());
                }
                // 迭代 DFS：先删文件，最后按访问逆序删目录（子目录先于父目录）
                let mut stack = vec![path.clone()];
                let mut dirs: Vec<String> = Vec::new();
                while let Some(dir) = stack.pop() {
                    let entries = c
                        .sftp
                        .read_dir(&dir)
                        .await
                        .map_err(|e| format!("SFTP list {dir}: {e}"))?;
                    for ent in entries {
                        let name = ent.file_name();
                        if name == "." || name == ".." {
                            continue;
                        }
                        let full = join_path(&dir, &name);
                        if ent.metadata().file_type().is_dir() {
                            stack.push(full);
                        } else {
                            c.sftp
                                .remove_file(&full)
                                .await
                                .map_err(|e| format!("SFTP rm {full}: {e}"))?;
                        }
                    }
                    dirs.push(dir);
                }
                for dir in dirs.iter().rev() {
                    c.sftp
                        .remove_dir(dir)
                        .await
                        .map_err(|e| format!("SFTP rmdir {dir}: {e}"))?;
                }
                Ok::<(), String>(())
            })
        })
        .await
    }

    /// 对齐 Go Put：Create + 流式拷贝（PutInput.reader 逐块读，不整份入内存）
    pub async fn put(&self, dst_dir_fid: &str, mut input: PutInput) -> Result<(), String> {
        let path = join_path(&self.resolve(dst_dir_fid), &input.name);
        // 上传流不可重放，不能失败重试：先探活拿到可用会话
        let c = self.get_live_conn().await?;
        let mut wf = c
            .sftp
            .create(&path)
            .await
            .map_err(|e| format!("SFTP create: {e}"))?;
        let mut buf = vec![0u8; BUF_SIZE];
        let res: Result<(), String> = async {
            loop {
                let n = input
                    .reader
                    .read(&mut buf)
                    .await
                    .map_err(|e| format!("读流: {e}"))?;
                if n == 0 {
                    break;
                }
                wf.write_all(&buf[..n])
                    .await
                    .map_err(|e| format!("SFTP write: {e}"))?;
            }
            wf.shutdown()
                .await
                .map_err(|e| format!("SFTP close: {e}"))?;
            Ok::<(), String>(())
        }
        .await;
        if let Err(err) = res {
            // 尽力清理半成品文件
            drop(wf);
            let _ = c.sftp.remove_file(&path).await;
            if !Self::is_alive(&c).await {
                self.invalidate(&c).await;
            }
            return Err(err);
        }
        Ok(())
    }
}

/// 分块拷贝（256KB），返回总字节数
async fn copy_chunked<R, W>(r: &mut R, w: &mut W) -> Result<u64, String>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buf = vec![0u8; BUF_SIZE];
    let mut total = 0u64;
    loop {
        let n = r
            .read(&mut buf)
            .await
            .map_err(|e| format!("SFTP read: {e}"))?;
        if n == 0 {
            break;
        }
        w.write_all(&buf[..n])
            .await
            .map_err(|e| format!("写入失败: {e}"))?;
        total += n as u64;
    }
    Ok(total)
}

fn join_path(parent: &str, name: &str) -> String {
    if parent == "/" {
        format!("/{name}")
    } else {
        format!("{}/{name}", parent.trim_end_matches('/'))
    }
}

fn entry_from(
    root: &str,
    parent: &str,
    name: &str,
    is_dir: bool,
    size: u64,
    mtime: Option<u32>,
) -> Entry {
    let full = join_path(parent, name);
    let fid = if root == "/" {
        full.clone()
    } else if let Some(rest) = full.strip_prefix(root.trim_end_matches('/')) {
        if rest.is_empty() {
            "/".into()
        } else {
            rest.to_string()
        }
    } else {
        full.clone()
    };
    Entry {
        fid,
        name: name.to_string(),
        size: if is_dir { 0 } else { size },
        is_dir,
        // SFTP mtime 为秒级 Unix 时间，Entry 用毫秒
        updated_at: mtime.map(|t| t as i64 * 1000),
        etag: None,
        s3_key_flag: None,
        file_type: None,
        extra: None,
    }
}
