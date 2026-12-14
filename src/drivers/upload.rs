//! 通用分片上传工具（第 3 步 3A，对齐 Go 版 drivers/chunk 与 utils 的公共逻辑）
//!
//! - `spool_and_hash`：把上传流写入临时文件，一边写一边算哈希（md5/sha1/sha256 可选），
//!   避免"整份文件读进内存"（S3、KodBox、Yandex、PikPak 分享等驱动改用它）
//! - `upload_parts`：按分片从临时文件读出，带并发控制与每片重试
//!
//! 断点续传进度（如百度）通过 `crate::config::Store::kv_set/kv_get` 持久化，重启不丢。

use md5::{Digest, Md5};
use sha2::Sha256;
use sha1::Sha1;
use std::path::PathBuf;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

/// 需要计算的哈希集合
#[derive(Debug, Clone, Copy, Default)]
pub struct HashWant {
    pub md5: bool,
    pub sha1: bool,
    pub sha256: bool,
}

/// 落盘结果：临时文件路径 + 大小 + 各哈希（未请求的为 None）
#[allow(dead_code)] // 哈希字段供秒传驱动接入时消费
pub struct SpooledUpload {
    pub path: PathBuf,
    pub size: u64,
    pub md5: Option<String>,
    pub sha1: Option<String>,
    pub sha256: Option<String>,
}

impl SpooledUpload {
    /// 把 reader 流式写入 tmp_path，同时计算 want 中请求的哈希
    pub async fn spool(
        mut reader: std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>,
        tmp_path: PathBuf,
        want: HashWant,
    ) -> Result<Self, String> {
        let mut f = tokio::fs::File::create(&tmp_path)
            .await
            .map_err(|e| format!("创建临时文件失败: {e}"))?;
        let mut md5c = if want.md5 { Some(Md5::new()) } else { None };
        let mut sha1c = if want.sha1 { Some(Sha1::new()) } else { None };
        let mut sha256c = if want.sha256 { Some(Sha256::new()) } else { None };
        let mut size: u64 = 0;
        let mut buf = vec![0u8; 256 * 1024];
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
                .map_err(|e| format!("写临时文件失败: {e}"))?;
            if let Some(c) = &mut md5c {
                c.update(&buf[..n]);
            }
            if let Some(c) = &mut sha1c {
                c.update(&buf[..n]);
            }
            if let Some(c) = &mut sha256c {
                c.update(&buf[..n]);
            }
            size += n as u64;
        }
        f.flush().await.map_err(|e| format!("刷新临时文件失败: {e}"))?;
        Ok(SpooledUpload {
            path: tmp_path,
            size,
            md5: md5c.map(|c| hex::encode(c.finalize())),
            sha1: sha1c.map(|c| hex::encode(c.finalize())),
            sha256: sha256c.map(|c| hex::encode(c.finalize())),
        })
    }

    /// 读取 [offset, offset+len) 分片内容
    #[allow(dead_code)] // 分片上传基础设施，待 S3/KodBox 等驱动接入
    pub async fn read_range(&self, offset: u64, len: u64) -> Result<Vec<u8>, String> {
        let mut f = tokio::fs::File::open(&self.path)
            .await
            .map_err(|e| format!("打开临时文件失败: {e}"))?;
        f.seek(std::io::SeekFrom::Start(offset))
            .await
            .map_err(|e| format!("seek 临时文件失败: {e}"))?;
        let mut buf = vec![0u8; len as usize];
        f.read_exact(&mut buf)
            .await
            .map_err(|e| format!("读取分片失败: {e}"))?;
        Ok(buf)
    }
}

/// 删除临时文件（忽略失败）
pub fn cleanup(path: &PathBuf) {
    let _ = std::fs::remove_file(path);
}

/// 分片上传器：把文件按 part_size 切片，concurrency 并发调用 f(index, offset, len)，
/// 每片失败自动重试最多 3 次；任一片最终失败则整体返回 Err。
///
/// f 是异步闭包（每片上传一次），返回 ()；分片内容由闭包内部按 (offset, len) 自行读取。
#[allow(dead_code)] // 分片上传基础设施，待百度断点续传等驱动接入
pub async fn upload_parts<F, Fut>(
    size: u64,
    part_size: u64,
    concurrency: usize,
    f: F,
) -> Result<(), String>
where
    F: Fn(u64, u64, u64) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    if size == 0 {
        // 空文件：单分片
        return f(0, 0, 0).await;
    }
    let count = size.div_ceil(part_size);
    let concurrency = concurrency.max(1);
    let mut results: Vec<Result<(), String>> = Vec::with_capacity(count as usize);
    for chunk_start in (0..count).step_by(concurrency) {
        let idxs: Vec<u64> = (chunk_start..(chunk_start + concurrency as u64).min(count)).collect();
        let mut batch = Vec::with_capacity(idxs.len());
        for &i in &idxs {
            let offset = i * part_size;
            let len = (size - offset).min(part_size);
            batch.push(upload_one_part(i, offset, len, &f));
        }
        let rs = futures_util::future::join_all(batch).await;
        results.extend(rs);
    }
    for (i, r) in results.iter().enumerate() {
        if let Err(e) = r {
            return Err(format!("分片 {i} 上传失败: {e}"));
        }
    }
    Ok(())
}

/// 单分片上传（带 3 次重试）
#[allow(dead_code)]
async fn upload_one_part<F, Fut>(index: u64, offset: u64, len: u64, f: &F) -> Result<(), String>
where
    F: Fn(u64, u64, u64) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let mut last_err = String::new();
    for attempt in 0..3 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(500 * attempt)).await;
        }
        match f(index, offset, len).await {
            Ok(()) => return Ok(()),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}
