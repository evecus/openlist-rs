//! 离线传输任务：从网盘账号下载文件到本地挂载目录（服务端流式写盘）。
//!
//! 本质是"服务端代下载"：源驱动 download() 拿直链 → reqwest 流式读取 →
//! 追加写本地文件。支持进度、取消、暂停/继续（Range 续传）、删除记录、重试。
//!
//! 任务状态存内存，服务重启即丢失（离线任务不持久化）。

use crate::state::AppState;
use serde::Serialize;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::{Mutex, Notify};

/// 任务状态
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum TransferStatus {
    Running,
    Paused,
    Done,
    Error,
    Canceled,
}

/// 单个离线下载任务
pub(crate) struct TransferTask {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) src_dir: String,
    pub(crate) dst_dir: String,
    pub(crate) size: u64,
    pub(crate) transferred: Arc<AtomicU64>,
    pub(crate) status: Arc<Mutex<TransferStatus>>,
    pub(crate) error: Arc<Mutex<String>>,
    /// 取消标志：后台循环每 chunk 检查一次
    pub(crate) cancel: Arc<AtomicBool>,
    /// 暂停标志 + 唤醒信号
    pub(crate) pause: Arc<AtomicBool>,
    pub(crate) wake: Arc<Notify>,
    pub(crate) handle: StdMutex<Option<tokio::task::JoinHandle<()>>>,
}

/// 任务管理器（全局共享）
#[derive(Default)]
pub(crate) struct TransferManager {
    pub(crate) tasks: Arc<Mutex<HashMap<String, Arc<TransferTask>>>>,
}

/// 任务快照（返回给前端）
#[derive(Debug, Serialize)]
pub(crate) struct TransferView {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) src_dir: String,
    pub(crate) dst_dir: String,
    pub(crate) size: u64,
    pub(crate) transferred: u64,
    pub(crate) status: TransferStatus,
    pub(crate) error: String,
}

impl TransferTask {
    pub(crate) async fn view(&self) -> TransferView {
        TransferView {
            id: self.id.clone(),
            name: self.name.clone(),
            src_dir: self.src_dir.clone(),
            dst_dir: self.dst_dir.clone(),
            size: self.size,
            transferred: self.transferred.load(Ordering::Relaxed),
            status: self.status.lock().await.clone(),
            error: self.error.lock().await.clone(),
        }
    }
}

/// 定位本地目标路径：dst_dir 必须解析到 local 账号。
/// 返回 (本地账号id, 目标目录fid, 完整目标文件路径)
async fn resolve_local_dst(
    st: &AppState,
    dst_dir: &str,
    name: &str,
) -> Result<(String, String, PathBuf), String> {
    let (acc_id, dir_fid) = st.resolve_write_dir(dst_dir).await?;
    // 确认目标账号是 local 驱动
    let accounts = st.store.data.lock().unwrap().accounts.clone();
    let acc = accounts.iter().find(|a| a.id == acc_id)
        .ok_or_else(|| "找不到目标账号".to_string())?;
    let root_path = match &acc.cred {
        crate::config::Credential::Local { root_path, .. } => root_path.clone(),
        _ => return Err("目标必须是本机存储账号".to_string()),
    };
    let dir = if dir_fid.is_empty() || dir_fid == "0" {
        PathBuf::from(root_path)
    } else {
        PathBuf::from(&dir_fid)
    };
    Ok((acc_id, dir_fid, dir.join(name)))
}

/// 等待恢复信号。先拿到 notified future 再检查条件，避免通知丢失导致死锁。
async fn wait_for_resume(task: &Arc<TransferTask>) {
    loop {
        let notified = task.wake.notified();
        // 取消或已恢复：不再等
        if task.cancel.load(Ordering::Relaxed) || !task.pause.load(Ordering::Relaxed) {
            return;
        }
        notified.await;
    }
}

/// 后台传输任务主体：外层循环处理暂停/继续，每轮从文件当前大小续传。
async fn run_transfer(
    st: AppState,
    task: Arc<TransferTask>,
    dst_path: PathBuf,
) {
    let progress_key = format!("transfer:{}", task.id);
    st.upload_progress
        .lock()
        .unwrap()
        .insert(progress_key.clone(), task.transferred.clone());

    let result = loop {
        if task.cancel.load(Ordering::Relaxed) {
            break Err("任务已取消".to_string());
        }
        // 暂停：断开连接，等唤醒。继续时重新从文件末尾续传。
        if task.pause.load(Ordering::Relaxed) {
            wait_for_resume(&task).await;
            continue;
        }

        match transfer_session(&st, &task, &dst_path).await {
            Ok(TransferSessionOutcome::Finished) => break Ok(()),
            Ok(TransferSessionOutcome::Paused) => {
                // 取消会让 session 也返回 Paused，先检查；否则等恢复信号
                if task.cancel.load(Ordering::Relaxed) {
                    break Err("任务已取消".to_string());
                }
                wait_for_resume(&task).await;
                continue;
            }
            Err(e) => break Err(e),
        }
    };

    st.upload_progress.lock().unwrap().remove(&progress_key);

    let final_status = match result {
        Ok(()) => TransferStatus::Done,
        Err(_e) if task.cancel.load(Ordering::Relaxed) => TransferStatus::Canceled,
        Err(e) => {
            *task.error.lock().await = e;
            TransferStatus::Error
        }
    };
    *task.status.lock().await = final_status;
}

enum TransferSessionOutcome {
    Finished,
    Paused,
}

/// 一轮传输：从目标文件当前大小处发 Range 请求，边读边追加写。
/// 暂停/取消时立即断开（真省流量），返回 Paused 交给外层循环等待。
async fn transfer_session(
    st: &AppState,
    task: &Arc<TransferTask>,
    dst_path: &PathBuf,
) -> Result<TransferSessionOutcome, String> {
    // 以文件实际大小为准（暂停/取消/重试后都正确）
    let already = tokio::fs::metadata(dst_path).await
        .map(|m| m.len())
        .unwrap_or(0);
    task.transferred.store(already, Ordering::Relaxed);

    let path = format!("{}/{}", task.src_dir, task.name);
    let (src_acc, _parent_fid, entry) = st.resolve_write_entry(&path).await?;
    if already >= entry.size && entry.size > 0 {
        return Ok(TransferSessionOutcome::Finished);
    }
    let driver = st.get_driver(&src_acc).await?;
    let info = driver.download(&entry).await?;

    // 本机存储源：从已读位置跳过
    let mut source: Box<dyn futures_util::Stream<Item = Result<bytes::Bytes, std::io::Error>> + Send + Unpin> =
        if let Some(local_path) = info.local_path {
            use tokio::io::AsyncSeekExt;
            let mut file = tokio::fs::File::open(&local_path).await
                .map_err(|e| format!("打开源文件失败: {e}"))?;
            file.seek(std::io::SeekFrom::Start(already)).await
                .map_err(|e| format!("定位源文件失败: {e}"))?;
            let reader = tokio_util::io::ReaderStream::new(file);
            Box::new(reader.map_err(std::io::Error::other))
        } else {
            // 远端：HTTP Range 续传
            let client = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|e| format!("构建 HTTP 客户端失败: {e}"))?;
            let mut url = info.url.clone();
            let mut redirects = 0usize;
            let resp = loop {
                if redirects > 10 {
                    return Err("重定向次数超限".into());
                }
                let mut req = client.get(&url);
                for (k, v) in &info.headers {
                    req = req.header(k.as_str(), v.as_str());
                }
                if already > 0 {
                    req = req.header(reqwest::header::RANGE, format!("bytes={already}-"));
                }
                let resp = req.send().await.map_err(|e| format!("拉取直链失败: {e}"))?;
                let status = resp.status().as_u16();
                if matches!(status, 301 | 302 | 307 | 308) {
                    url = resp.headers().get(reqwest::header::LOCATION)
                        .and_then(|v| v.to_str().ok())
                        .ok_or_else(|| "重定向缺少 Location".to_string())?.to_string();
                    redirects += 1;
                    continue;
                }
                break resp;
            };
            if !resp.status().is_success() {
                return Err(format!("下载 HTTP {}", resp.status().as_u16()));
            }
            Box::new(resp.bytes_stream().map_err(std::io::Error::other))
        };

    use futures_util::{StreamExt, TryStreamExt};
    use tokio::io::AsyncWriteExt;

    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dst_path)
        .await
        .map_err(|e| format!("打开目标文件失败: {e}"))?;

    while let Some(chunk) = source.next().await {
        if task.cancel.load(Ordering::Relaxed) || task.pause.load(Ordering::Relaxed) {
            file.flush().await.ok();
            return Ok(TransferSessionOutcome::Paused);
        }
        let chunk = chunk.map_err(|e| format!("读取源数据失败: {e}"))?;
        file.write_all(&chunk).await.map_err(|e| format!("写入本地文件失败: {e}"))?;
        task.transferred.fetch_add(chunk.len() as u64, Ordering::Relaxed);
    }
    file.flush().await.map_err(|e| format!("刷新文件失败: {e}"))?;
    Ok(TransferSessionOutcome::Finished)
}

/// 创建并启动一个离线下载任务。返回任务 id。
pub(crate) async fn start_transfer(
    st: AppState,
    src_dir: String,
    dst_dir: String,
    name: String,
) -> Result<String, String> {
    let path = format!("{}/{}", src_dir.trim_end_matches('/'), name);
    let (_, _, entry) = st.resolve_write_entry(&path).await?;
    if entry.is_dir {
        return Err("离线下载暂不支持目录（请先选文件）".into());
    }
    let (_, _, dst_path) = resolve_local_dst(&st, &dst_dir, &name).await?;

    let id = uuid::Uuid::new_v4().to_string();
    let task = Arc::new(TransferTask {
        id: id.clone(),
        name: name.clone(),
        src_dir,
        dst_dir,
        size: entry.size,
        transferred: Arc::new(AtomicU64::new(0)),
        status: Arc::new(Mutex::new(TransferStatus::Running)),
        error: Arc::new(Mutex::new(String::new())),
        cancel: Arc::new(AtomicBool::new(false)),
        pause: Arc::new(AtomicBool::new(false)),
        wake: Arc::new(Notify::new()),
        handle: StdMutex::new(None),
    });

    let run_st = st.clone();
    let run_task = task.clone();
    let handle = tokio::spawn(async move {
        run_transfer(run_st, run_task, dst_path).await;
    });
    *task.handle.lock().unwrap() = Some(handle);

    st.transfers.tasks.lock().await.insert(id.clone(), task);
    Ok(id)
}

/// 取消任务：设置取消标志并唤醒可能暂停的等待
pub(crate) async fn cancel_task(st: &AppState, id: &str) -> Result<(), String> {
    let tasks = st.transfers.tasks.lock().await;
    let task = tasks.get(id).ok_or_else(|| "任务不存在".to_string())?;
    task.cancel.store(true, Ordering::Relaxed);
    task.wake.notify_waiters();
    Ok(())
}

/// 暂停/继续切换
pub(crate) async fn toggle_pause(st: &AppState, id: &str) -> Result<TransferStatus, String> {
    let tasks = st.transfers.tasks.lock().await;
    let task = tasks.get(id).ok_or_else(|| "任务不存在".to_string())?;
    let mut status = task.status.lock().await;
    let current = status.clone();
    let new_status = match &current {
        TransferStatus::Running => {
            task.pause.store(true, Ordering::Relaxed);
            TransferStatus::Paused
        }
        TransferStatus::Paused => {
            task.pause.store(false, Ordering::Relaxed);
            task.wake.notify_waiters();
            TransferStatus::Running
        }
        other => other.clone(),
    };
    if new_status != current {
        *status = new_status.clone();
    }
    Ok(new_status)
}

/// 删除任务记录（先取消，再从 Map 移除）
pub(crate) async fn remove_task(st: &AppState, id: &str) -> Result<(), String> {
    let mut tasks = st.transfers.tasks.lock().await;
    let task = tasks.remove(id).ok_or_else(|| "任务不存在".to_string())?;
    task.cancel.store(true, Ordering::Relaxed);
    task.wake.notify_waiters();
    if let Some(handle) = task.handle.lock().unwrap().take() {
        handle.abort();
    }
    Ok(())
}

/// 列出所有任务快照（最新的在前）
pub(crate) async fn list_tasks(st: &AppState) -> Vec<TransferView> {
    let tasks = st.transfers.tasks.lock().await;
    let mut out = Vec::with_capacity(tasks.len());
    for task in tasks.values() {
        out.push(task.view().await);
    }
    out
}
