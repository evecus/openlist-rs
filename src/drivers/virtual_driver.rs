//! 虚拟存储（对齐 Go 版 drivers/virtual，测试用途）
//!
//! - 任意目录都生成 num_file 个文件 + num_folder 个文件夹（对齐 Go List：不区分层级，可无限深入；
//!   Go 4.2.10 没有 Depth 配置）
//! - 名称为 10 位随机字母数字（对齐 Go random.String(10)），文件大小在 [min_file_size, max_file_size]
//!   之间随机（对齐 Go random.RangeInt64）。Rust 版以父目录路径为种子生成，
//!   同一目录多次列出结果稳定，便于进入子目录与下载
//! - 下载：Go 返回随机数据流（DummyMFile）。Rust 的 DownloadInfo 只能给 url / local_path，
//!   这里在系统临时目录生成指定大小的稀疏零字节文件（按大小缓存复用），经 local_path 由 api 层流式读取，
//!   支持 Range。内容为全零而非随机字节
//! - 写操作：空操作返回成功（对齐 Go）

use super::DownloadInfo;
use crate::config::Entry;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use std::collections::hash_map::DefaultHasher;
use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

/// Go 默认 max_file_size = 1073741824（1GiB）
pub const DEFAULT_MAX_FILE_SIZE: u64 = 1_073_741_824;
/// Go 默认 min_file_size = 1048576（1MiB）
pub const DEFAULT_MIN_FILE_SIZE: u64 = 1_048_576;

/// 零字节缓存文件最多保留个数（按修改时间淘汰最旧的）
const MAX_CACHED_FILES: usize = 32;

const CHARSET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

/// 虚拟存储可选配置（Go Addition 中 Rust Credential 尚未提供的字段）
#[derive(Debug, Clone)]
pub struct VirtualOptions {
    pub max_file_size: u64,
    pub min_file_size: u64,
}

impl Default for VirtualOptions {
    fn default() -> Self {
        VirtualOptions {
            max_file_size: DEFAULT_MAX_FILE_SIZE,
            min_file_size: DEFAULT_MIN_FILE_SIZE,
        }
    }
}

pub struct Virtual {
    num_file: u32,
    num_folder: u32,
    max_file_size: u64,
    min_file_size: u64,
}

impl Virtual {
    pub fn new(num_file: u32, num_folder: u32) -> Self {
        Virtual {
            num_file,
            num_folder,
            max_file_size: DEFAULT_MAX_FILE_SIZE,
            min_file_size: DEFAULT_MIN_FILE_SIZE,
        }
    }

    /// 注入随机文件大小范围（对齐 Go max_file_size / min_file_size）；min > max 时自动交换
    pub fn with_options(mut self, opts: VirtualOptions) -> Self {
        let (lo, hi) = if opts.min_file_size <= opts.max_file_size {
            (opts.min_file_size, opts.max_file_size)
        } else {
            (opts.max_file_size, opts.min_file_size)
        };
        self.min_file_size = lo;
        self.max_file_size = hi;
        self
    }

    pub fn validate(&self) -> Result<(), String> {
        Ok(())
    }

    fn norm_path(fid: &str) -> String {
        let fid = fid.trim();
        if fid.is_empty() || fid == "0" || fid == "/" {
            "/".to_string()
        } else if fid.starts_with('/') {
            fid.trim_end_matches('/').to_string()
        } else {
            format!("/{}", fid.trim_end_matches('/'))
        }
    }

    fn rand_size(&self, rng: &mut StdRng) -> u64 {
        if self.min_file_size >= self.max_file_size {
            self.min_file_size
        } else {
            rng.gen_range(self.min_file_size..=self.max_file_size)
        }
    }

    pub async fn list(&self, parent_fid: &str) -> Result<Vec<Entry>, String> {
        let path = Self::norm_path(parent_fid);
        let mut hasher = DefaultHasher::new();
        path.hash(&mut hasher);
        let mut rng = StdRng::seed_from_u64(hasher.finish());
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .ok();
        let base = if path == "/" { "" } else { path.as_str() };
        let mut used: HashSet<String> = HashSet::new();
        let mut gen_name = |rng: &mut StdRng| -> String {
            loop {
                let n: String = (0..10)
                    .map(|_| CHARSET[rng.gen_range(0..CHARSET.len())] as char)
                    .collect();
                if used.insert(n.clone()) {
                    return n;
                }
            }
        };
        let mut out = Vec::new();
        // 对齐 Go：先文件后文件夹
        for _ in 0..self.num_file {
            let name = gen_name(&mut rng);
            let size = self.rand_size(&mut rng);
            out.push(Entry {
                fid: format!("{base}/{name}"),
                name,
                size,
                is_dir: false,
                updated_at: now,
                etag: None,
                s3_key_flag: None,
                file_type: None,
                extra: None,
            });
        }
        for _ in 0..self.num_folder {
            let name = gen_name(&mut rng);
            out.push(Entry {
                fid: format!("{base}/{name}"),
                name,
                size: 0,
                is_dir: true,
                updated_at: now,
                etag: None,
                s3_key_flag: None,
                file_type: None,
                extra: None,
            });
        }
        Ok(out)
    }

    /// 对齐 Go Link（随机数据流）→ Rust：指定大小的零字节临时文件，经 local_path 流式读取
    pub async fn download(&self, e: &Entry) -> Result<DownloadInfo, String> {
        if e.is_dir {
            return Err("目录无法下载".into());
        }
        let path = zero_file(e.size).await?;
        Ok(DownloadInfo {
            url: String::new(),
            headers: vec![],
            proxy: true,
            local_path: Some(path),
            ..Default::default()
        })
    }

    pub async fn mkdir(&self, _parent_fid: &str, _name: &str) -> Result<(), String> {
        Ok(())
    }

    pub async fn rename(&self, _parent_fid: &str, _e: &Entry, _new_name: &str) -> Result<(), String> {
        Ok(())
    }

    pub async fn move_entry(
        &self,
        _parent_fid: &str,
        _e: &Entry,
        _dst_dir_fid: &str,
    ) -> Result<(), String> {
        Ok(())
    }

    pub async fn copy(
        &self,
        _parent_fid: &str,
        _e: &Entry,
        _dst_dir_fid: &str,
    ) -> Result<(), String> {
        Ok(())
    }

    pub async fn remove(&self, _parent_fid: &str, _e: &Entry) -> Result<(), String> {
        Ok(())
    }

    pub async fn put(&self, _dst_dir_fid: &str, _input: super::PutInput) -> Result<(), String> {
        Ok(())
    }
}

/// 生成（或复用）指定大小的稀疏零字节文件，返回其路径
async fn zero_file(size: u64) -> Result<String, String> {
    let dir = std::env::temp_dir().join("openlist-rs-virtual");
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| format!("创建虚拟存储临时目录失败: {e}"))?;
    let path = dir.join(format!("zero_{size}.bin"));
    if is_ready(&path, size).await {
        return Ok(path.to_string_lossy().to_string());
    }
    prune_cache(&dir);
    let tmp = dir.join(format!("zero_{size}.{:016x}.tmp", rand::random::<u64>()));
    {
        let f = tokio::fs::File::create(&tmp)
            .await
            .map_err(|e| format!("创建虚拟文件失败: {e}"))?;
        // set_len 扩展出的区域读出为 0；多数文件系统上为稀疏文件，不实际占用磁盘
        if let Err(e) = f.set_len(size).await {
            drop(f);
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(format!("设置虚拟文件大小失败: {e}"));
        }
    }
    if let Err(e) = tokio::fs::rename(&tmp, &path).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        // 并发下载时可能已被其他请求生成（Windows 上目标被占用时 rename 失败）
        if !is_ready(&path, size).await {
            return Err(format!("生成虚拟文件失败: {e}"));
        }
    }
    Ok(path.to_string_lossy().to_string())
}

async fn is_ready(path: &Path, size: u64) -> bool {
    matches!(tokio::fs::metadata(path).await, Ok(m) if m.is_file() && m.len() == size)
}

/// 缓存文件超过上限时按修改时间删除最旧的（尽力而为；正在被读取的文件在 Unix 上删除不影响读取）
fn prune_cache(dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for item in rd.flatten() {
        let name = item.file_name().to_string_lossy().to_string();
        if !name.starts_with("zero_") {
            continue;
        }
        let Ok(meta) = item.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
        files.push((mtime, item.path()));
    }
    if files.len() < MAX_CACHED_FILES {
        return;
    }
    files.sort_by_key(|a| a.0);
    let remove_n = files.len() + 1 - MAX_CACHED_FILES;
    for (_, p) in files.into_iter().take(remove_n) {
        let _ = std::fs::remove_file(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_list_stable_and_nested() {
        let v = Virtual::new(3, 2).with_options(VirtualOptions {
            max_file_size: 100,
            min_file_size: 10,
        });
        let a = v.list("/").await.unwrap();
        let b = v.list("0").await.unwrap();
        assert_eq!(a.len(), 5);
        assert_eq!(
            a.iter().map(|e| e.fid.clone()).collect::<Vec<_>>(),
            b.iter().map(|e| e.fid.clone()).collect::<Vec<_>>()
        );
        for e in a.iter().filter(|e| !e.is_dir) {
            assert!(e.size >= 10 && e.size <= 100);
        }
        let sub = a.iter().find(|e| e.is_dir).unwrap();
        let children = v.list(&sub.fid).await.unwrap();
        assert_eq!(children.len(), 5);
        assert!(children[0].fid.starts_with(&format!("{}/", sub.fid)));
    }
}
