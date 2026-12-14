//! FTP 驱动（对齐 Go 版 drivers/ftp，jlaffaye/ftp）
//!
//! 纯 tokio TCP 实现：LIST / RETR(+REST) / STOR / MKD / DELE / RMD / RNFR+RNTO / PWD / CWD。
//! - 控制连接以字节收发，路径按 encoding 编码、列表名按 encoding 解码（对齐 Go mahonia encode/decode）。
//!   UTF-8 / Latin-1 完整支持；GBK 等多字节编码在没有 encoding_rs 依赖时退化为
//!   “严格 UTF-8，非法字节无损转义”（可往返，见 `gbk_decode/gbk_encode` 与变更日志）。
//! - 数据连接：先 EPSV，失败回退 PASV（对齐 jlaffaye openDataConn）；PASV 返回 0.0.0.0
//!   或连不上时改用控制连接的对端地址（NAT 兜底）。
//! - LIST 解析：Unix（含符号链接 `name -> target`、8 列无 group 变体）与 DOS/IIS 格式，解析修改时间。
//! - 删除目录递归（对齐 RemoveDirRecur）；上传 / 下载均流式，不整份入内存。

use super::{DownloadInfo, PutInput};
use crate::config::Entry;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::Mutex;

/// 建连超时（Go: DialWithShutTimeout 10s）
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// 控制连接单行读超时
const CONTROL_READ_TIMEOUT: Duration = Duration::from_secs(60);
/// 流式拷贝缓冲区
const BUF_SIZE: usize = 256 * 1024;

pub struct Ftp {
    address: String,
    username: String,
    password: String,
    codec: Codec,
    root_path: String,
    cwd_list: bool,
    conn: Mutex<Option<FtpConn>>,
}

struct FtpConn {
    control: BufReader<TcpStream>,
    /// EPSV 失败过则本连接后续直接用 PASV
    skip_epsv: bool,
    /// 连接状态不可信（如 CWD 还原失败），本次操作结束后丢弃
    broken: bool,
}

impl Ftp {
    pub fn new(
        address: String,
        username: String,
        password: String,
        encoding: String,
        root_path: String,
        cwd_list: bool,
    ) -> Self {
        let mut address = address.trim().to_string();
        if !address.contains(':') {
            address = format!("{address}:21");
        }
        let root_path = if root_path.trim().is_empty() {
            "/".into()
        } else {
            root_path
        };
        Ftp {
            address,
            username,
            password,
            codec: Codec::from_name(&encoding),
            root_path,
            cwd_list,
            conn: Mutex::new(None),
        }
    }

    pub async fn validate(&self) -> Result<(), String> {
        let mut c = self.connect().await?;
        let r = cmd(&mut c, "NOOP").await?;
        if !(200..300).contains(&r.code) {
            return Err(format!("FTP NOOP 失败: {} {}", r.code, r.message));
        }
        *self.conn.lock().await = Some(c);
        Ok(())
    }

    fn resolve(&self, fid: &str) -> String {
        let fid = fid.trim();
        if fid.is_empty() || fid == "0" || fid == "/" {
            return self.root_path.clone();
        }
        if fid.starts_with('/') {
            fid.to_string()
        } else {
            format!("{}/{}", self.root_path.trim_end_matches('/'), fid)
        }
    }

    /// 新建控制连接并登录（对齐 Go `_login`）
    async fn connect(&self) -> Result<FtpConn, String> {
        let stream = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(self.address.as_str()))
            .await
            .map_err(|_| format!("FTP 连接超时 {}", self.address))?
            .map_err(|e| format!("FTP 连接失败 {}: {e}", self.address))?;
        let mut c = FtpConn {
            control: BufReader::new(stream),
            skip_epsv: false,
            broken: false,
        };
        let mut r = read_response(&mut c.control).await?;
        if r.code == 120 {
            // 120 Service ready in nnn minutes：继续等待 220
            r = read_response(&mut c.control).await?;
        }
        if r.code != 220 {
            return Err(format!("FTP 欢迎信息异常: {} {}", r.code, r.message));
        }
        let user = self.codec.encode(&self.username);
        let r = cmd_path(&mut c, "USER", &user).await?;
        if r.code == 331 || r.code == 332 {
            let pass = self.codec.encode(&self.password);
            let r = cmd_path(&mut c, "PASS", &pass).await?;
            if r.code != 230 && r.code != 202 {
                return Err(format!("FTP 登录失败: {} {}", r.code, r.message));
            }
        } else if r.code != 230 {
            return Err(format!("FTP USER 失败: {} {}", r.code, r.message));
        }
        // 二进制模式
        let _ = cmd(&mut c, "TYPE I").await?;
        if self.codec == Codec::Utf8 {
            // 与 jlaffaye 一致尝试开启 UTF8（不支持的服务器回 5xx，忽略）
            let _ = cmd(&mut c, "OPTS UTF8 ON").await?;
        }
        Ok(c)
    }

    /// 在共享控制连接上执行操作（对齐 Go `login()`：NOOP 探活，失败重连；锁内重连 = singleflight）
    async fn with_conn<F, T>(&self, f: F) -> Result<T, String>
    where
        F: for<'a> FnOnce(
                &'a mut FtpConn,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<T, String>> + Send + 'a>,
            > + Send,
        T: Send,
    {
        let mut guard = self.conn.lock().await;
        let need_new = match guard.as_mut() {
            None => true,
            Some(c) => match cmd(c, "NOOP").await {
                Ok(r) => !(200..300).contains(&r.code),
                Err(_) => true,
            },
        };
        if need_new {
            *guard = None;
            *guard = Some(self.connect().await?);
        }
        let c = guard.as_mut().ok_or_else(|| "FTP 未连接".to_string())?;
        let res = f(&mut *c).await;
        let drop_conn = res.is_err() || c.broken;
        if drop_conn {
            *guard = None;
        }
        res
    }

    pub async fn list(&self, parent_fid: &str) -> Result<Vec<Entry>, String> {
        let dir = self.resolve(parent_fid);
        let codec = self.codec;
        let cwd_list = self.cwd_list;
        self.with_conn(move |c| {
            Box::pin(async move { list_dir(c, &dir, codec, cwd_list).await })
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

    /// 流式读取远端文件（对齐 Go Link：每次下载新开连接，`RetrFrom(offset)` 支持 Range）。
    /// 返回 (读取流, 剩余字节数)；流持有独立的控制连接，读完/丢弃即关闭。
    pub async fn open_reader(
        &self,
        e: &Entry,
        offset: u64,
    ) -> Result<(Pin<Box<dyn AsyncRead + Send>>, u64), String> {
        if e.is_dir {
            return Err("目录无法下载".into());
        }
        let remote = self.codec.encode(&self.resolve(&e.fid));
        let mut c = self.connect().await?;
        let data = start_transfer(&mut c, "RETR", Some(remote.as_slice()), offset).await?;
        let reader = RetrReader {
            data,
            _control: c,
        };
        Ok((Box::pin(reader), e.size.saturating_sub(offset)))
    }

    /// api 层目前只接受本地文件：基于 open_reader 分块（256KB）写临时文件，不再整份读入内存
    pub async fn open_stream(&self, e: &Entry) -> Result<(PathBuf, u64), String> {
        let (mut reader, _) = self.open_reader(e, 0).await?;
        let tmp = std::env::temp_dir().join(format!("olrs-ftp-{}", uuid::Uuid::new_v4()));
        let mut local = tokio::fs::File::create(&tmp)
            .await
            .map_err(|err| format!("创建临时文件失败: {err}"))?;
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

    pub async fn mkdir(&self, parent_fid: &str, name: &str) -> Result<(), String> {
        let path = self.codec.encode(&format!(
            "{}/{}",
            self.resolve(parent_fid).trim_end_matches('/'),
            name
        ));
        self.with_conn(move |c| {
            Box::pin(async move {
                let r = cmd_path(c, "MKD", &path).await?;
                if r.code == 257 || r.code == 250 {
                    Ok(())
                } else {
                    Err(format!("MKD 失败: {} {}", r.code, r.message))
                }
            })
        })
        .await
    }

    pub async fn rename(&self, _parent_fid: &str, e: &Entry, new_name: &str) -> Result<(), String> {
        let src = self.resolve(&e.fid);
        let parent = match src.rfind('/') {
            Some(i) => &src[..i],
            None => "",
        };
        let dst = if parent.is_empty() {
            if src.starts_with('/') {
                format!("/{new_name}")
            } else {
                new_name.to_string()
            }
        } else {
            format!("{parent}/{new_name}")
        };
        let src_e = self.codec.encode(&src);
        let dst_e = self.codec.encode(&dst);
        self.with_conn(move |c| Box::pin(async move { rename_raw(c, &src_e, &dst_e).await }))
            .await
    }

    pub async fn move_entry(
        &self,
        _parent_fid: &str,
        e: &Entry,
        dst_dir_fid: &str,
    ) -> Result<(), String> {
        let dst = format!(
            "{}/{}",
            self.resolve(dst_dir_fid).trim_end_matches('/'),
            e.name
        );
        let src = self.resolve(&e.fid);
        let src_e = self.codec.encode(&src);
        let dst_e = self.codec.encode(&dst);
        self.with_conn(move |c| Box::pin(async move { rename_raw(c, &src_e, &dst_e).await }))
            .await
    }

    pub async fn copy(
        &self,
        _parent_fid: &str,
        _e: &Entry,
        _dst_dir_fid: &str,
    ) -> Result<(), String> {
        Err("FTP 不支持服务端复制".into())
    }

    /// 对齐 Go Remove：目录 RemoveDirRecur 递归删除，文件 DELE
    pub async fn remove(&self, _parent_fid: &str, e: &Entry) -> Result<(), String> {
        let path = self.resolve(&e.fid);
        let is_dir = e.is_dir;
        let codec = self.codec;
        let cwd_list = self.cwd_list;
        self.with_conn(move |c| {
            Box::pin(async move {
                if is_dir {
                    remove_dir_recursive(c, &path, codec, cwd_list).await
                } else {
                    let r = cmd_path(c, "DELE", &codec.encode(&path)).await?;
                    if (200..300).contains(&r.code) {
                        Ok(())
                    } else {
                        Err(format!("删除失败: {} {}", r.code, r.message))
                    }
                }
            })
        })
        .await
    }

    /// 对齐 Go Put（conn.Stor）：从 PutInput.reader 逐块读、直接写数据连接
    pub async fn put(&self, dst_dir_fid: &str, input: PutInput) -> Result<(), String> {
        let remote = self.codec.encode(&format!(
            "{}/{}",
            self.resolve(dst_dir_fid).trim_end_matches('/'),
            input.name
        ));
        self.with_conn(move |c| {
            Box::pin(async move {
                let mut input = input;
                let mut data = start_transfer(c, "STOR", Some(remote.as_slice()), 0).await?;
                let mut buf = vec![0u8; BUF_SIZE];
                loop {
                    let n = input
                        .reader
                        .read(&mut buf)
                        .await
                        .map_err(|e| format!("读上传流失败: {e}"))?;
                    if n == 0 {
                        break;
                    }
                    data.write_all(&buf[..n])
                        .await
                        .map_err(|e| format!("写 STOR 数据失败: {e}"))?;
                }
                data.shutdown()
                    .await
                    .map_err(|e| format!("关闭数据连接失败: {e}"))?;
                drop(data);
                finish_transfer(c, "STOR").await
            })
        })
        .await
    }
}

// ───────────────────────── 编码 ─────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Codec {
    /// 空 / utf-8：严格 UTF-8，非法字节无损转义
    Utf8,
    /// iso-8859-1 / latin1：单字节一一映射
    Latin1,
    /// gbk / gb2312 / gb18030 / cp936
    Gbk,
}

impl Codec {
    fn from_name(name: &str) -> Codec {
        let n = name
            .trim()
            .to_ascii_lowercase()
            .replace(['-', '_'], "");
        match n.as_str() {
            "latin1" | "iso88591" | "l1" => Codec::Latin1,
            "gbk" | "gb2312" | "gb18030" | "cp936" | "euccn" => Codec::Gbk,
            // 空 / utf8 / 其他未支持编码：按 UTF-8（无损转义）处理
            _ => Codec::Utf8,
        }
    }

    fn encode(self, s: &str) -> Vec<u8> {
        match self {
            Codec::Utf8 => encode_utf8_escaped(s),
            Codec::Latin1 => encode_latin1(s),
            Codec::Gbk => gbk_encode(s),
        }
    }

    fn decode(self, b: &[u8]) -> String {
        match self {
            Codec::Utf8 => decode_utf8_escaped(b),
            Codec::Latin1 => b.iter().map(|&x| x as char).collect(),
            Codec::Gbk => gbk_decode(b),
        }
    }
}

/// 非法 UTF-8 字节（必为 0x80..=0xFF）映射到私用区 U+10FF80..=U+10FFFF，编码时还原，保证往返
const ESC_BASE: u32 = 0x10FF00;

fn decode_utf8_escaped(mut b: &[u8]) -> String {
    let mut out = String::with_capacity(b.len());
    loop {
        match std::str::from_utf8(b) {
            Ok(s) => {
                out.push_str(s);
                break;
            }
            Err(e) => {
                let valid = e.valid_up_to();
                if let Ok(s) = std::str::from_utf8(&b[..valid]) {
                    out.push_str(s);
                }
                let bad = e.error_len().unwrap_or(b.len() - valid).max(1);
                let end = (valid + bad).min(b.len());
                for &x in &b[valid..end] {
                    if let Some(ch) = char::from_u32(ESC_BASE + x as u32) {
                        out.push(ch);
                    }
                }
                b = &b[end..];
                if b.is_empty() {
                    break;
                }
            }
        }
    }
    out
}

fn encode_utf8_escaped(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut tmp = [0u8; 4];
    for ch in s.chars() {
        let u = ch as u32;
        if (ESC_BASE + 0x80..=ESC_BASE + 0xFF).contains(&u) {
            out.push((u - ESC_BASE) as u8);
        } else {
            out.extend_from_slice(ch.encode_utf8(&mut tmp).as_bytes());
        }
    }
    out
}

fn encode_latin1(s: &str) -> Vec<u8> {
    s.chars()
        .map(|ch| {
            let u = ch as u32;
            if u <= 0xFF {
                u as u8
            } else if (ESC_BASE + 0x80..=ESC_BASE + 0xFF).contains(&u) {
                (u - ESC_BASE) as u8
            } else {
                b'?' // 与 mahonia 一致：无法表示的字符替换为 '?'
            }
        })
        .collect()
}

/// GBK 解码。当前 Cargo.toml 无 encoding_rs，退化为“严格 UTF-8 + 非法字节无损转义”：
/// 服务器若实际发 GBK，中文名显示为私用区字符，但下载/重命名/删除等回传路径时字节原样还原、可正常操作。
/// 主控合并 `encoding_rs = "0.8"` 后，按变更日志把本函数体替换为 `encoding_rs::GBK.decode(b)`。
fn gbk_decode(b: &[u8]) -> String {
    decode_utf8_escaped(b)
}

/// GBK 编码（同上，退化实现：转义字符还原为原字节，其余按 UTF-8）
fn gbk_encode(s: &str) -> Vec<u8> {
    encode_utf8_escaped(s)
}

// ───────────────────────── 控制连接 ─────────────────────────

struct FtpResp {
    code: u16,
    /// 有损解码后的完整响应文本（仅用于错误信息 / 解析 ASCII 字段）
    message: String,
    /// 原始字节（PWD 等需要按服务器编码原样回传的场景）
    raw: Vec<u8>,
}

async fn send_raw(control: &mut BufReader<TcpStream>, bytes: &[u8]) -> Result<(), String> {
    let mut buf = Vec::with_capacity(bytes.len() + 2);
    buf.extend_from_slice(bytes);
    buf.extend_from_slice(b"\r\n");
    control
        .get_mut()
        .write_all(&buf)
        .await
        .map_err(|e| format!("写控制连接失败: {e}"))
}

async fn cmd(c: &mut FtpConn, command: &str) -> Result<FtpResp, String> {
    send_raw(&mut c.control, command.as_bytes()).await?;
    read_response(&mut c.control).await
}

/// 发送 `VERB <已编码路径字节>`
async fn cmd_path(c: &mut FtpConn, verb: &str, arg: &[u8]) -> Result<FtpResp, String> {
    send_cmd_path(&mut c.control, verb, arg).await?;
    read_response(&mut c.control).await
}

async fn send_cmd_path(
    control: &mut BufReader<TcpStream>,
    verb: &str,
    arg: &[u8],
) -> Result<(), String> {
    let mut buf = Vec::with_capacity(verb.len() + 1 + arg.len());
    buf.extend_from_slice(verb.as_bytes());
    buf.push(b' ');
    buf.extend_from_slice(arg);
    send_raw(control, &buf).await
}

async fn read_line_bytes(control: &mut BufReader<TcpStream>) -> Result<Vec<u8>, String> {
    let mut line = Vec::new();
    let n = tokio::time::timeout(CONTROL_READ_TIMEOUT, control.read_until(b'\n', &mut line))
        .await
        .map_err(|_| "读 FTP 响应超时".to_string())?
        .map_err(|e| format!("读 FTP 响应失败: {e}"))?;
    if n == 0 {
        return Err("FTP 控制连接已关闭".into());
    }
    Ok(line)
}

fn parse_code(line: &[u8]) -> Option<u16> {
    if line.len() < 3 || !line[..3].iter().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(
        (line[0] - b'0') as u16 * 100 + (line[1] - b'0') as u16 * 10 + (line[2] - b'0') as u16,
    )
}

/// 读取一条（可能多行的）响应：`xyz-` 开头为多行，直到 `xyz` 后跟非 `-` 的行结束（RFC 959）。
/// 按字节读取，非 UTF-8（如 GBK）响应不会报错。
async fn read_response(control: &mut BufReader<TcpStream>) -> Result<FtpResp, String> {
    let mut raw = Vec::new();
    let (code, multi) = loop {
        let line = read_line_bytes(control).await?;
        if let Some(code) = parse_code(&line) {
            let multi = line.get(3) == Some(&b'-');
            raw.extend_from_slice(&line);
            break (code, multi);
        }
    };
    if multi {
        loop {
            let line = read_line_bytes(control).await?;
            raw.extend_from_slice(&line);
            if parse_code(&line) == Some(code) && line.get(3) != Some(&b'-') {
                break;
            }
        }
    }
    let message = String::from_utf8_lossy(&raw).trim_end().to_string();
    Ok(FtpResp { code, message, raw })
}

async fn connect_timeout(addr: SocketAddr) -> Result<TcpStream, String> {
    tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr))
        .await
        .map_err(|_| format!("数据连接超时 {addr}"))?
        .map_err(|e| format!("数据连接失败 {addr}: {e}"))
}

/// 打开数据连接：EPSV 优先，失败回退 PASV（对齐 jlaffaye openDataConn）
async fn open_data(c: &mut FtpConn) -> Result<TcpStream, String> {
    let peer = c
        .control
        .get_ref()
        .peer_addr()
        .map_err(|e| format!("获取控制连接地址失败: {e}"))?;
    if !c.skip_epsv {
        let r = cmd(c, "EPSV").await?;
        let port = if r.code == 229 {
            parse_epsv(&r.message)
        } else {
            None
        };
        match port {
            Some(port) => match connect_timeout(SocketAddr::new(peer.ip(), port)).await {
                Ok(s) => return Ok(s),
                Err(_) => c.skip_epsv = true,
            },
            None => c.skip_epsv = true,
        }
    }
    let r = cmd(c, "PASV").await?;
    if r.code != 227 {
        return Err(format!("PASV 失败: {} {}", r.code, r.message));
    }
    let (ip, port) =
        parse_pasv(&r.message).ok_or_else(|| format!("PASV 解析失败: {}", r.message))?;
    let target = if ip.is_unspecified() {
        peer.ip()
    } else {
        IpAddr::V4(ip)
    };
    match connect_timeout(SocketAddr::new(target, port)).await {
        Ok(s) => Ok(s),
        Err(e) => {
            if target != peer.ip() {
                // NAT 兜底：服务器返回内网地址时改连控制连接对端
                connect_timeout(SocketAddr::new(peer.ip(), port))
                    .await
                    .map_err(|e2| format!("{e}；改用控制连接地址仍失败: {e2}"))
            } else {
                Err(e)
            }
        }
    }
}

/// `229 Entering Extended Passive Mode (|||6446|)`
fn parse_epsv(msg: &str) -> Option<u16> {
    let start = msg.find('(')?;
    let end = msg[start..].find(')')? + start;
    let inner = &msg[start + 1..end];
    let delim = inner.chars().next()?;
    let parts: Vec<&str> = inner.split(delim).collect();
    parts.get(3)?.trim().parse().ok()
}

/// `227 Entering Passive Mode (h1,h2,h3,h4,p1,p2)`（括号可省略）
fn parse_pasv(msg: &str) -> Option<(Ipv4Addr, u16)> {
    let body = msg.get(3..).unwrap_or("");
    for piece in body.split(|ch: char| !(ch.is_ascii_digit() || ch == ',')) {
        let nums: Vec<u8> = piece
            .split(',')
            .filter_map(|s| s.trim().parse::<u8>().ok())
            .collect();
        if piece.split(',').count() == 6 && nums.len() == 6 {
            let ip = Ipv4Addr::new(nums[0], nums[1], nums[2], nums[3]);
            let port = nums[4] as u16 * 256 + nums[5] as u16;
            return Some((ip, port));
        }
    }
    None
}

/// 打开数据连接 →（可选 REST offset）→ 发送命令，期待 1xx，返回数据连接。
/// 顺序与 jlaffaye cmdDataConnFrom 一致：先建数据连接，再 REST，再 RETR/STOR/LIST。
async fn start_transfer(
    c: &mut FtpConn,
    verb: &str,
    arg: Option<&[u8]>,
    rest: u64,
) -> Result<TcpStream, String> {
    let data = open_data(c).await?;
    if rest > 0 {
        let r = cmd(c, &format!("REST {rest}")).await?;
        if r.code != 350 {
            return Err(format!("REST 失败（服务器不支持断点）: {} {}", r.code, r.message));
        }
    }
    match arg {
        Some(a) => send_cmd_path(&mut c.control, verb, a).await?,
        None => send_raw(&mut c.control, verb.as_bytes()).await?,
    }
    let r = read_response(&mut c.control).await?;
    if r.code != 150 && r.code != 125 {
        return Err(format!("{verb} 失败: {} {}", r.code, r.message));
    }
    Ok(data)
}

async fn finish_transfer(c: &mut FtpConn, verb: &str) -> Result<(), String> {
    let r = read_response(&mut c.control).await?;
    if r.code == 226 || r.code == 250 {
        Ok(())
    } else {
        Err(format!("{verb} 完成失败: {} {}", r.code, r.message))
    }
}

async fn read_transfer(c: &mut FtpConn, verb: &str, arg: Option<&[u8]>) -> Result<Vec<u8>, String> {
    let mut data = start_transfer(c, verb, arg, 0).await?;
    let mut buf = Vec::new();
    data.read_to_end(&mut buf)
        .await
        .map_err(|e| format!("读 {verb} 数据失败: {e}"))?;
    drop(data);
    finish_transfer(c, verb).await?;
    Ok(buf)
}

async fn rename_raw(c: &mut FtpConn, src: &[u8], dst: &[u8]) -> Result<(), String> {
    let r = cmd_path(c, "RNFR", src).await?;
    if r.code != 350 {
        return Err(format!("RNFR 失败: {} {}", r.code, r.message));
    }
    let r = cmd_path(c, "RNTO", dst).await?;
    if r.code == 250 {
        Ok(())
    } else {
        Err(format!("RNTO 失败: {} {}", r.code, r.message))
    }
}

/// `257 "/a ""b"" c" is current directory` → 原始字节 `/a "b" c`
fn parse_pwd(raw: &[u8]) -> Option<Vec<u8>> {
    let start = raw.iter().position(|&b| b == b'"')? + 1;
    let mut out = Vec::new();
    let mut i = start;
    while i < raw.len() {
        if raw[i] == b'"' {
            if raw.get(i + 1) == Some(&b'"') {
                out.push(b'"');
                i += 2;
                continue;
            }
            return Some(out);
        }
        out.push(raw[i]);
        i += 1;
    }
    None
}

/// 列目录（对齐 Go List：CwdList 时先 CWD 进入、列完 CWD 回原目录；过滤 . / .. / 含 '/' 的名字）
async fn list_dir(
    c: &mut FtpConn,
    dir: &str,
    codec: Codec,
    cwd_list: bool,
) -> Result<Vec<Entry>, String> {
    let dir_enc = codec.encode(dir);
    let data = if cwd_list {
        let r = cmd(c, "PWD").await?;
        let orig = if r.code == 257 { parse_pwd(&r.raw) } else { None };
        let orig = orig.ok_or_else(|| format!("PWD 失败: {} {}", r.code, r.message))?;
        let r = cmd_path(c, "CWD", &dir_enc).await?;
        if r.code != 250 && r.code != 200 {
            return Err(format!("CWD 失败: {} {}", r.code, r.message));
        }
        let res = read_transfer(c, "LIST", None).await;
        let restored = match cmd_path(c, "CWD", &orig).await {
            Ok(r) => r.code == 250 || r.code == 200,
            Err(_) => false,
        };
        if !restored {
            // Go: 还原失败则丢弃连接（d.conn = nil），本次结果照常返回
            c.broken = true;
        }
        res?
    } else {
        read_transfer(c, "LIST", Some(dir_enc.as_slice())).await?
    };
    let now = now_secs();
    let mut out = Vec::new();
    for line in data.split(|&b| b == b'\n') {
        let text = codec.decode(line);
        if let Some(e) = parse_list_line(&text, dir, now) {
            if e.name != "." && e.name != ".." && !e.name.contains('/') {
                out.push(e);
            }
        }
    }
    Ok(out)
}

/// 递归删除目录（对齐 jlaffaye RemoveDirRecur）：迭代 DFS，先删文件，再按逆序 RMD
async fn remove_dir_recursive(
    c: &mut FtpConn,
    root: &str,
    codec: Codec,
    cwd_list: bool,
) -> Result<(), String> {
    let mut stack = vec![root.to_string()];
    let mut dirs: Vec<String> = Vec::new();
    while let Some(dir) = stack.pop() {
        let entries = list_dir(c, &dir, codec, cwd_list).await?;
        for en in entries {
            if en.is_dir {
                stack.push(en.fid);
            } else {
                let r = cmd_path(c, "DELE", &codec.encode(&en.fid)).await?;
                if !(200..300).contains(&r.code) {
                    return Err(format!("DELE {} 失败: {} {}", en.fid, r.code, r.message));
                }
            }
        }
        dirs.push(dir);
    }
    for dir in dirs.iter().rev() {
        let r = cmd_path(c, "RMD", &codec.encode(dir)).await?;
        if !(200..300).contains(&r.code) {
            return Err(format!("RMD {dir} 失败: {} {}", r.code, r.message));
        }
    }
    Ok(())
}

/// RETR 数据流：同时持有控制连接，读取期间连接不被关闭
struct RetrReader {
    data: TcpStream,
    _control: FtpConn,
}

impl AsyncRead for RetrReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().data).poll_read(cx, buf)
    }
}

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
            .map_err(|e| format!("读 RETR 数据失败: {e}"))?;
        if n == 0 {
            break;
        }
        w.write_all(&buf[..n])
            .await
            .map_err(|e| format!("写临时文件失败: {e}"))?;
        total += n as u64;
    }
    Ok(total)
}

// ───────────────────────── LIST 解析 ─────────────────────────

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 按空白切出前 n 个字段，返回 (字段, 剩余部分)；剩余部分内部空格原样保留（文件名可含空格）
fn split_fields(s: &str, n: usize) -> Option<(Vec<&str>, &str)> {
    let is_ws = |c: char| c == ' ' || c == '\t';
    let mut fields = Vec::with_capacity(n);
    let mut rest = s;
    for _ in 0..n {
        rest = rest.trim_start_matches(is_ws);
        if rest.is_empty() {
            return None;
        }
        let end = rest.find(is_ws).unwrap_or(rest.len());
        fields.push(&rest[..end]);
        rest = &rest[end..];
    }
    Some((fields, rest.trim_start_matches(is_ws)))
}

fn parse_list_line(line: &str, parent: &str, now: i64) -> Option<Entry> {
    let line = line
        .trim_end_matches(['\r', '\n'])
        .trim_start();
    if line.trim().is_empty() {
        return None;
    }
    let first = line.chars().next()?;
    if matches!(first, 'd' | '-' | 'l') {
        if let Some(e) = parse_unix(line, parent, now) {
            return Some(e);
        }
    }
    parse_dos(line, parent)
}

/// (size, month, day, 时间或年份, name)；n=8 为标准 9 列，n=7 为无 group 的 8 列变体
fn unix_fields(line: &str, n: usize) -> Option<(u64, u32, u32, &str, &str)> {
    let (f, rest) = split_fields(line, n)?;
    let size: u64 = f[n - 4].parse().ok()?;
    let month = month_of(f[n - 3])?;
    let day: u32 = f[n - 2].parse().ok()?;
    if rest.is_empty() || !(1..=31).contains(&day) {
        return None;
    }
    Some((size, month, day, f[n - 1], rest))
}

fn parse_unix(line: &str, parent: &str, now: i64) -> Option<Entry> {
    let kind = line.chars().next()?;
    let (size, month, day, ty, rest) = unix_fields(line, 8).or_else(|| unix_fields(line, 7))?;
    let name = if kind == 'l' {
        // 符号链接：`name -> target` 只取 name（jlaffaye 同样拆分；类型按文件处理）
        match rest.find(" -> ") {
            Some(i) => &rest[..i],
            None => rest,
        }
    } else {
        rest
    };
    if name.is_empty() {
        return None;
    }
    let is_dir = kind == 'd';
    let ts = unix_time(month, day, ty, now);
    Some(make_entry(parent, name, is_dir, size, ts))
}

/// `Mon DD HH:MM`（近半年，年份取今年，若晚于当前则取去年）或 `Mon DD YYYY`
fn unix_time(month: u32, day: u32, ty: &str, now: i64) -> Option<i64> {
    if let Some((h, m)) = ty.split_once(':') {
        let h: u32 = h.parse().ok()?;
        let m: u32 = m.parse().ok()?;
        if h > 23 || m > 59 {
            return None;
        }
        let year = year_of(now);
        let t = epoch_secs(year, month, day, h, m);
        if t > now + 86400 {
            Some(epoch_secs(year - 1, month, day, h, m))
        } else {
            Some(t)
        }
    } else {
        let year: i64 = ty.parse().ok()?;
        Some(epoch_secs(year, month, day, 0, 0))
    }
}

/// DOS/IIS：`MM-DD-YY  HH:MMAM  <DIR>  name` 或 `MM-DD-YY  HH:MMPM  12345 name`
fn parse_dos(line: &str, parent: &str) -> Option<Entry> {
    let (f, rest) = split_fields(line, 3)?;
    if rest.is_empty() {
        return None;
    }
    let (y, mo, d) = parse_dos_date(f[0])?;
    let (h, mi) = parse_dos_time(f[1])?;
    let (is_dir, size) = if f[2].eq_ignore_ascii_case("<DIR>") {
        (true, 0u64)
    } else {
        (false, f[2].replace(',', "").parse::<u64>().ok()?)
    };
    Some(make_entry(
        parent,
        rest,
        is_dir,
        size,
        Some(epoch_secs(y, mo, d, h, mi)),
    ))
}

fn parse_dos_date(s: &str) -> Option<(i64, u32, u32)> {
    let parts: Vec<&str> = s.split(['-', '/']).collect();
    if parts.len() != 3 {
        return None;
    }
    let (y, m, d) = if parts[0].len() == 4 {
        // YYYY-MM-DD
        (
            parts[0].parse::<i64>().ok()?,
            parts[1].parse::<u32>().ok()?,
            parts[2].parse::<u32>().ok()?,
        )
    } else {
        // MM-DD-YY / MM-DD-YYYY
        let y: i64 = parts[2].parse().ok()?;
        let y = if parts[2].len() <= 2 {
            if y < 70 {
                2000 + y
            } else {
                1900 + y
            }
        } else {
            y
        };
        (y, parts[0].parse::<u32>().ok()?, parts[1].parse::<u32>().ok()?)
    };
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    Some((y, m, d))
}

fn parse_dos_time(s: &str) -> Option<(u32, u32)> {
    let up = s.to_ascii_uppercase();
    let pm = up.ends_with("PM");
    let am = up.ends_with("AM");
    let core = up.trim_end_matches("PM").trim_end_matches("AM");
    let (h, m) = core.split_once(':')?;
    let mut h: u32 = h.parse().ok()?;
    let m: u32 = m.get(..2).unwrap_or(m).parse().ok()?;
    if pm && h < 12 {
        h += 12;
    } else if am && h == 12 {
        h = 0;
    }
    if h > 23 || m > 59 {
        return None;
    }
    Some((h, m))
}

fn month_of(s: &str) -> Option<u32> {
    let m = match s.to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };
    Some(m)
}

/// 公历日期 → 1970-01-01 起的天数（Howard Hinnant days_from_civil）
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;
    let m = m as i64;
    let d = d as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// 按 UTC 计算（jlaffaye 默认 location 为 UTC）
fn epoch_secs(y: i64, mo: u32, d: u32, h: u32, mi: u32) -> i64 {
    days_from_civil(y, mo, d) * 86400 + h as i64 * 3600 + mi as i64 * 60
}

fn year_of(secs: i64) -> i64 {
    let days = secs.div_euclid(86400);
    let mut y = 1970 + days / 365;
    while days_from_civil(y, 1, 1) > days {
        y -= 1;
    }
    while days_from_civil(y + 1, 1, 1) <= days {
        y += 1;
    }
    y
}

fn make_entry(parent: &str, name: &str, is_dir: bool, size: u64, ts: Option<i64>) -> Entry {
    Entry {
        fid: format!("{}/{}", parent.trim_end_matches('/'), name),
        name: name.to_string(),
        size: if is_dir { 0 } else { size },
        is_dir,
        updated_at: ts.map(|t| t * 1000),
        etag: None,
        s3_key_flag: None,
        file_type: None,
        extra: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_line() {
        let e = parse_list_line(
            "-rw-r--r--   1 ftp ftp      1234 Jan 02  2020 my file.txt",
            "/a",
            now_secs(),
        )
        .unwrap();
        assert_eq!(e.name, "my file.txt");
        assert_eq!(e.size, 1234);
        assert!(!e.is_dir);
        assert_eq!(e.fid, "/a/my file.txt");
        assert_eq!(e.updated_at, Some(epoch_secs(2020, 1, 2, 0, 0) * 1000));
    }

    #[test]
    fn unix_symlink_and_no_group() {
        let e = parse_list_line("lrwxrwxrwx 1 0 0 7 Mar 3 10:00 lnk -> target", "/", now_secs())
            .unwrap();
        assert_eq!(e.name, "lnk");
        let e = parse_list_line("drwxr-xr-x 2 owner 4096 Mar 3 2021 dir", "/", now_secs()).unwrap();
        assert!(e.is_dir);
        assert_eq!(e.name, "dir");
    }

    #[test]
    fn dos_lines() {
        let d = parse_list_line("02-15-21  03:04PM       <DIR>          Sub Dir", "/", 0).unwrap();
        assert!(d.is_dir);
        assert_eq!(d.name, "Sub Dir");
        let f = parse_list_line("02-15-21  12:04AM              1,024 a b.txt", "/", 0).unwrap();
        assert!(!f.is_dir);
        assert_eq!(f.size, 1024);
        assert_eq!(f.name, "a b.txt");
        assert_eq!(f.updated_at, Some(epoch_secs(2021, 2, 15, 0, 4) * 1000));
    }

    #[test]
    fn codec_roundtrip() {
        let raw: &[u8] = &[0xD6, 0xD0, 0xCE, 0xC4, b'.', b't']; // GBK “中文.t”
        for codec in [Codec::Utf8, Codec::Latin1, Codec::Gbk] {
            assert_eq!(codec.encode(&codec.decode(raw)), raw);
        }
        assert_eq!(Codec::Utf8.encode("中文"), "中文".as_bytes());
    }

    #[test]
    fn pasv_epsv() {
        assert_eq!(
            parse_pasv("227 Entering Passive Mode (192,168,1,2,4,1)."),
            Some((Ipv4Addr::new(192, 168, 1, 2), 1025))
        );
        assert_eq!(parse_epsv("229 Entering Extended Passive Mode (|||6446|)"), Some(6446));
        assert_eq!(parse_pwd(b"257 \"/a \"\"b\"\"\" ok"), Some(b"/a \"b\"".to_vec()));
    }
}
