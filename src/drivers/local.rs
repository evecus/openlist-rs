//! 本机存储驱动（对齐 Go 版 drivers/local，浏览 + 下载 + 完整写操作）
//!
//! - fid 直接使用本机文件路径（根目录 = 配置的 root_path，初始化时转为绝对路径，对齐 Go filepath.Abs）
//! - list：read_dir 枚举，按名称排序（对齐 Go readDir）；指向目录的符号链接识别为目录（对齐 Go isSymlinkDir）
//! - download：返回 local_path，由 api 层直接从磁盘流式读取（不走 reqwest）
//! - 写操作：mkdir/rename/move/copy/remove/put 全部直接映射到 std::fs / tokio::fs
//! - 所有入口（含 list/download）都做越界检查（词法规范化，不解析符号链接，
//!   以保留"用符号链接把外部目录挂进根目录"的用法，与 Go 行为一致）
//! - 回收站：配置 recycle_bin_path 后删除改为移动到该目录（对齐 Go Remove），通过 `with_options` 注入
//! - space_info()：查询磁盘总容量 / 已用（对齐 Go GetDetails → getDiskUsage）。
//!   无 libc 依赖，Unix 走 `df -Pk`，Windows 走 PowerShell DriveInfo

use super::DownloadInfo;
use crate::config::Entry;
use std::path::{Component, Path, PathBuf};

/// 本机存储可选配置（对齐 Go Addition 中 Rust Credential 尚未提供的字段）
#[derive(Debug, Clone)]
pub struct LocalOptions {
    /// 回收站目录；空或 "delete permanently" 表示永久删除（Go 默认 "delete permanently"）
    pub recycle_bin_path: String,
    /// 是否显示隐藏文件（Go 默认 true）
    pub show_hidden: bool,
    /// 新建目录权限（八进制字符串，Go 默认 "777"；仅 Unix 生效）
    pub mkdir_perm: String,
}

impl Default for LocalOptions {
    fn default() -> Self {
        LocalOptions {
            recycle_bin_path: String::new(),
            show_hidden: true,
            mkdir_perm: String::new(),
        }
    }
}

pub struct Local {
    root_path: String,
    recycle_bin_path: String,
    show_hidden: bool,
    mkdir_perm: u32,
    perm_err: Option<String>,
}

impl Local {
    pub fn new(root_path: String) -> Self {
        Local {
            root_path: absolutize(&root_path),
            recycle_bin_path: String::new(),
            show_hidden: true,
            mkdir_perm: 0o777,
            perm_err: None,
        }
    }

    /// 注入可选配置（回收站 / 隐藏文件 / mkdir 权限）
    pub fn with_options(mut self, opts: LocalOptions) -> Self {
        let rb = opts.recycle_bin_path.trim();
        self.recycle_bin_path = if rb.is_empty() || rb == "delete permanently" {
            String::new()
        } else {
            absolutize(rb)
        };
        self.show_hidden = opts.show_hidden;
        let perm = opts.mkdir_perm.trim();
        if perm.is_empty() {
            self.mkdir_perm = 0o777;
            self.perm_err = None;
        } else {
            match u32::from_str_radix(perm, 8) {
                Ok(v) => {
                    self.mkdir_perm = v;
                    self.perm_err = None;
                }
                Err(e) => {
                    self.mkdir_perm = 0o777;
                    self.perm_err = Some(format!("mkdir_perm 无效（需为八进制，如 755）: {perm}: {e}"));
                }
            }
        }
        self
    }

    /// 对齐 Init()：校验挂载目录存在且为目录、mkdir_perm 合法
    pub fn validate(&self) -> Result<(), String> {
        if let Some(e) = &self.perm_err {
            return Err(e.clone());
        }
        if self.root_path.is_empty() {
            return Err("本机存储路径不能为空".into());
        }
        let p = Path::new(&self.root_path);
        if !p.exists() {
            return Err(format!("本机存储路径不存在: {}", self.root_path));
        }
        if !p.is_dir() {
            return Err(format!("本机存储路径不是目录: {}", self.root_path));
        }
        Ok(())
    }

    /// fid("0"/"") -> 根目录；其余 fid 即目录路径
    fn resolve_dir(&self, fid: &str) -> PathBuf {
        if fid.is_empty() || fid == "0" {
            PathBuf::from(&self.root_path)
        } else {
            PathBuf::from(fid)
        }
    }

    pub fn list(&self, parent_fid: &str) -> Result<Vec<Entry>, String> {
        let dir = self.resolve_dir(parent_fid);
        self.ensure_inside_root(&dir)?;
        let rd = std::fs::read_dir(&dir).map_err(|e| format!("读取目录 {} 失败: {e}", dir.display()))?;
        let mut out = Vec::new();
        for entry in rd {
            let Ok(entry) = entry else { continue };
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            // DirEntry::metadata 不跟随符号链接（等价 lstat）
            let Ok(lmeta) = entry.metadata() else { continue };
            if !self.show_hidden && is_hidden(&name, &lmeta) {
                continue;
            }
            // 符号链接：跟随到目标判断是否目录及大小（对齐 Go isSymlinkDir）；
            // 悬空链接按普通文件（链接自身元数据）展示
            let meta = if lmeta.file_type().is_symlink() {
                std::fs::metadata(&path).unwrap_or(lmeta)
            } else {
                lmeta
            };
            let is_dir = meta.is_dir();
            let size = if is_dir { 0 } else { meta.len() };
            let updated_at = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64);
            out.push(Entry {
                fid: path.to_string_lossy().to_string(),
                name,
                size,
                is_dir,
                updated_at,
                etag: None,
                s3_key_flag: None,
                file_type: None,
                extra: None,
            });
        }
        // 对齐 Go readDir：按名称排序
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    pub fn download(&self, e: &Entry) -> Result<DownloadInfo, String> {
        if e.is_dir {
            return Err("目录无法下载".into());
        }
        let p = PathBuf::from(&e.fid);
        self.ensure_inside_root(&p)?;
        if !p.is_file() {
            return Err(format!("文件不存在: {}", e.fid));
        }
        Ok(DownloadInfo {
            url: String::new(),
            headers: vec![],
            proxy: true,
            local_path: Some(e.fid.clone()),
            ..Default::default()
        })
    }

    /// 目标路径是否落在挂载目录内（防逃逸：拒绝 .. 逃出 root_path；词法规范化，不解析符号链接）
    fn ensure_inside_root(&self, p: &Path) -> Result<(), String> {
        if self.root_path.is_empty() {
            return Err("本机存储路径未配置".into());
        }
        let r = lexical_clean(Path::new(&self.root_path));
        let t = lexical_clean(p);
        if t.starts_with(&r) {
            Ok(())
        } else {
            Err(format!("路径越界: {}", p.display()))
        }
    }

    fn create_dir_all_perm(&self, p: &Path) -> std::io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(self.mkdir_perm)
                .create(p)
        }
        #[cfg(not(unix))]
        {
            std::fs::create_dir_all(p)
        }
    }

    /// 对齐 MakeDir：父目录 + 名称 -> MkdirAll(perm)
    pub fn mkdir(&self, parent_fid: &str, name: &str) -> Result<(), String> {
        let dir = self.resolve_dir(parent_fid);
        let target = dir.join(name);
        self.ensure_inside_root(&target)?;
        self.create_dir_all_perm(&target)
            .map_err(|e| format!("创建目录 {} 失败: {e}", target.display()))
    }

    /// 对齐 Rename：std::fs::rename
    pub fn rename(&self, _parent_fid: &str, e: &Entry, new_name: &str) -> Result<(), String> {
        if new_name.contains(['/', '\\']) {
            return Err("名称不能包含路径分隔符".into());
        }
        let src = PathBuf::from(&e.fid);
        self.ensure_inside_root(&src)?;
        let dst = match src.parent() {
            Some(p) => p.join(new_name),
            None => return Err("无法解析父目录".into()),
        };
        self.ensure_inside_root(&dst)?;
        std::fs::rename(&src, &dst)
            .map_err(|e| format!("重命名 {} -> {} 失败: {e}", src.display(), dst.display()))
    }

    /// 对齐 Move：IsSubPath 检查 + rename；仅跨设备时降级为 copy + delete
    /// （Go 跨设备返回 NotImplement 交给上层移动任务，Rust 无任务层，就地完成）
    pub fn move_entry(
        &self,
        parent_fid: &str,
        e: &Entry,
        dst_dir_fid: &str,
    ) -> Result<(), String> {
        let _ = parent_fid;
        let src = PathBuf::from(&e.fid);
        let dst_dir = self.resolve_dir(dst_dir_fid);
        let dst = dst_dir.join(&e.name);
        self.ensure_inside_root(&src)?;
        self.ensure_inside_root(&dst)?;
        if is_sub_path(&src, &dst) {
            return Err("目标文件夹是源文件夹的子文件夹".into());
        }
        if dst.symlink_metadata().is_ok() {
            return Err(format!("目标已存在: {}", dst.display()));
        }
        match std::fs::rename(&src, &dst) {
            Ok(()) => Ok(()),
            Err(err) if is_cross_device(&err) => {
                if let Err(ce) = self.copy_entry(&src, &dst) {
                    let _ = remove_path(&dst);
                    return Err(ce);
                }
                remove_path(&src).map_err(|err| format!("移动后清理源失败: {err}"))
            }
            Err(err) => Err(format!(
                "移动 {} -> {} 失败: {err}",
                src.display(),
                dst.display()
            )),
        }
    }

    /// 对齐 Copy：IsSubPath 检查（防无限递归）；文件逐字节复制；目录递归复制；符号链接复制链接本身
    pub fn copy(&self, _parent_fid: &str, e: &Entry, dst_dir_fid: &str) -> Result<(), String> {
        let src = PathBuf::from(&e.fid);
        let dst_dir = self.resolve_dir(dst_dir_fid);
        let dst = dst_dir.join(&e.name);
        self.ensure_inside_root(&src)?;
        self.ensure_inside_root(&dst)?;
        if is_sub_path(&src, &dst) {
            return Err("目标文件夹是源文件夹的子文件夹".into());
        }
        if dst.symlink_metadata().is_ok() {
            return Err(format!("目标已存在: {}", dst.display()));
        }
        self.copy_entry(&src, &dst)
    }

    /// 递归复制；使用 lstat，不跟随符号链接（避免链接成环导致无限递归，对齐 Go tryCopy/copySymlink）
    fn copy_entry(&self, src: &Path, dst: &Path) -> Result<(), String> {
        let meta = std::fs::symlink_metadata(src)
            .map_err(|e| format!("读取 {} 信息失败: {e}", src.display()))?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            return copy_symlink(src, dst);
        }
        if ft.is_dir() {
            self.create_dir_all_perm(dst)
                .map_err(|e| format!("创建目录 {} 失败: {e}", dst.display()))?;
            let rd = std::fs::read_dir(src)
                .map_err(|e| format!("读取目录 {} 失败: {e}", src.display()))?;
            for item in rd {
                let Ok(item) = item else { continue };
                let child_src = item.path();
                let child_dst = dst.join(item.file_name());
                self.copy_entry(&child_src, &child_dst)?;
            }
            Ok(())
        } else if ft.is_file() {
            std::fs::copy(src, dst)
                .map(|_| ())
                .map_err(|e| format!("复制 {} -> {} 失败: {e}", src.display(), dst.display()))
        } else {
            Err(format!("不支持复制特殊文件（设备/管道等）: {}", src.display()))
        }
    }

    /// 对齐 Remove：未配置回收站时永久删除；配置了则移动到回收站（保留相对目录结构，同名加时间戳）
    pub fn remove(&self, _parent_fid: &str, e: &Entry) -> Result<(), String> {
        let p = PathBuf::from(&e.fid);
        self.ensure_inside_root(&p)?;
        if lexical_clean(&p) == lexical_clean(Path::new(&self.root_path)) {
            return Err("不能删除存储根目录".into());
        }
        // 回收站内的对象直接永久删除，避免回收站套回收站
        let permanent = self.recycle_bin_path.is_empty()
            || is_sub_path(Path::new(&self.recycle_bin_path), &p);
        if permanent {
            return remove_path(&p).map_err(|err| {
                if e.is_dir {
                    format!("删除目录失败: {err}")
                } else {
                    format!("删除文件失败: {err}")
                }
            });
        }
        self.move_to_recycle(&p, &e.name)
    }

    fn move_to_recycle(&self, p: &Path, name: &str) -> Result<(), String> {
        let root = lexical_clean(Path::new(&self.root_path));
        let clean = lexical_clean(p);
        let parent = clean.parent().unwrap_or(root.as_path());
        let rel = parent
            .strip_prefix(&root)
            .map(|r| r.to_path_buf())
            .unwrap_or_default();
        let rb_dir = PathBuf::from(&self.recycle_bin_path).join(rel);
        if !rb_dir.exists() {
            std::fs::create_dir_all(&rb_dir)
                .map_err(|e| format!("创建回收站目录 {} 失败: {e}", rb_dir.display()))?;
        }
        let obj_name = clean
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| name.to_string());
        let mut dst = rb_dir.join(&obj_name);
        if dst.symlink_metadata().is_ok() {
            dst = rb_dir.join(format!("{obj_name}_{}", timestamp_now()));
        }
        match std::fs::rename(p, &dst) {
            Ok(()) => Ok(()),
            Err(err) if is_cross_device(&err) => {
                if let Err(ce) = self.copy_entry(p, &dst) {
                    let _ = remove_path(&dst);
                    return Err(format!("移动到回收站失败: {ce}"));
                }
                remove_path(p).map_err(|err| format!("移动到回收站后清理源失败: {err}"))
            }
            Err(err) => Err(format!("移动到回收站失败: {err}")),
        }
    }

    /// 对齐 Put：流式写盘（进度由调用方的 ProgressReader 统计）；失败时删除半截文件
    pub async fn put(&self, dst_dir_fid: &str, input: super::PutInput) -> Result<(), String> {
        use tokio::io::AsyncWriteExt;
        if input.name.contains(['/', '\\']) {
            return Err("文件名不能包含路径分隔符".into());
        }
        let dir = self.resolve_dir(dst_dir_fid);
        let target = dir.join(&input.name);
        self.ensure_inside_root(&target)?;
        let mut reader = input.reader;
        let mut file = tokio::fs::File::create(&target)
            .await
            .map_err(|e| format!("创建文件 {} 失败: {e}", target.display()))?;
        let res = match tokio::io::copy(&mut reader, &mut file).await {
            Ok(_) => file
                .flush()
                .await
                .map_err(|e| format!("刷新文件失败: {e}")),
            Err(e) => Err(format!("写入文件失败: {e}")),
        };
        drop(file);
        if let Err(e) = res {
            let _ = tokio::fs::remove_file(&target).await;
            return Err(e);
        }
        Ok(())
    }

    /// 对齐 GetDetails / getDiskUsage：返回 (总容量, 已用容量)，单位字节
    pub async fn space_info(&self) -> Result<(u64, u64), String> {
        if self.root_path.is_empty() {
            return Err("本机存储路径未配置".into());
        }
        #[cfg(unix)]
        {
            let out = tokio::process::Command::new("df")
                .arg("-Pk")
                .arg(&self.root_path)
                .output()
                .await
                .map_err(|e| format!("执行 df 失败: {e}"))?;
            if !out.status.success() {
                return Err(format!(
                    "df 执行失败: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
            let text = String::from_utf8_lossy(&out.stdout).to_string();
            parse_df(&text).ok_or_else(|| "解析 df 输出失败".to_string())
        }
        #[cfg(windows)]
        {
            let root = self.root_path.replace('\'', "''");
            let script = format!(
                "$d = New-Object System.IO.DriveInfo([System.IO.Path]::GetPathRoot('{root}')); \"$($d.TotalSize) $($d.TotalFreeSpace)\""
            );
            let out = tokio::process::Command::new("powershell")
                .arg("-NoProfile")
                .arg("-NonInteractive")
                .arg("-Command")
                .arg(script.as_str())
                .output()
                .await
                .map_err(|e| format!("执行 powershell 失败: {e}"))?;
            let text = String::from_utf8_lossy(&out.stdout).to_string();
            let mut it = text.split_whitespace();
            let total = it.next().and_then(|s| s.parse::<u64>().ok());
            let free = it.next().and_then(|s| s.parse::<u64>().ok());
            match (total, free) {
                (Some(t), Some(f)) => Ok((t, t.saturating_sub(f))),
                _ => Err(format!("解析磁盘容量失败: {}", text.trim())),
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            Err("当前平台不支持查询磁盘容量".into())
        }
    }
}

/// 相对路径转绝对路径（对齐 Go filepath.Abs），并做词法清理；空字符串保持为空
fn absolutize(p: &str) -> String {
    let p = p.trim();
    if p.is_empty() {
        return String::new();
    }
    let pb = PathBuf::from(p);
    let abs = if pb.is_absolute() || pb.has_root() {
        pb
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(pb),
            Err(_) => pb,
        }
    };
    lexical_clean(&abs).to_string_lossy().to_string()
}

/// 词法规范化：去掉 "." 、处理 ".."（不访问文件系统、不解析符号链接）
fn lexical_clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c.as_os_str()),
        }
    }
    out
}

/// 对齐 Go utils.IsSubPath：sub 等于 base 或位于 base 之下
fn is_sub_path(base: &Path, sub: &Path) -> bool {
    lexical_clean(sub).starts_with(lexical_clean(base))
}

/// 跨设备 rename 错误（Unix EXDEV=18；Windows ERROR_NOT_SAME_DEVICE=17）
fn is_cross_device(err: &std::io::Error) -> bool {
    match err.raw_os_error() {
        #[cfg(unix)]
        Some(18) => true,
        #[cfg(windows)]
        Some(17) => true,
        _ => false,
    }
}

/// 删除路径：真实目录递归删除；符号链接/文件只删除自身（不跟随链接）
fn remove_path(p: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(p)?;
    let ft = meta.file_type();
    if ft.is_dir() {
        std::fs::remove_dir_all(p)
    } else if ft.is_symlink() {
        // Windows 目录符号链接需 remove_dir
        std::fs::remove_file(p).or_else(|_| std::fs::remove_dir(p))
    } else {
        std::fs::remove_file(p)
    }
}

/// 复制符号链接本身；相对链接改写为绝对目标，保证复制后仍指向同一对象
fn copy_symlink(src: &Path, dst: &Path) -> Result<(), String> {
    let target = std::fs::read_link(src)
        .map_err(|e| format!("读取符号链接 {} 失败: {e}", src.display()))?;
    let target = match src.parent() {
        Some(p) if !target.is_absolute() => p.join(&target),
        _ => target,
    };
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&target, dst)
            .map_err(|e| format!("创建符号链接 {} 失败: {e}", dst.display()))
    }
    #[cfg(windows)]
    {
        let is_dir = std::fs::metadata(&target).map(|m| m.is_dir()).unwrap_or(false);
        let r = if is_dir {
            std::os::windows::fs::symlink_dir(&target, dst)
        } else {
            std::os::windows::fs::symlink_file(&target, dst)
        };
        r.map_err(|e| format!("创建符号链接 {} 失败: {e}", dst.display()))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, dst);
        Err("当前平台不支持复制符号链接".into())
    }
}

#[cfg(windows)]
fn is_hidden(_name: &str, meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    // FILE_ATTRIBUTE_HIDDEN
    meta.file_attributes() & 0x2 != 0
}

#[cfg(not(windows))]
fn is_hidden(name: &str, _meta: &std::fs::Metadata) -> bool {
    name.starts_with('.')
}

/// 解析 `df -Pk` 输出 → (总容量, 已用) 字节
#[cfg(unix)]
fn parse_df(text: &str) -> Option<(u64, u64)> {
    // 跳过表头；设备名过长时可能折行，合并后按"三个数字 + 百分比"定位
    let line = text.lines().skip(1).collect::<Vec<_>>().join(" ");
    let toks: Vec<&str> = line.split_whitespace().collect();
    for i in 0..toks.len().saturating_sub(3) {
        if let (Ok(total), Ok(used), Ok(_avail)) = (
            toks[i].parse::<u64>(),
            toks[i + 1].parse::<u64>(),
            toks[i + 2].parse::<u64>(),
        ) {
            if toks[i + 3].ends_with('%') {
                return Some((total.saturating_mul(1024), used.saturating_mul(1024)));
            }
        }
    }
    None
}

/// 当前时间 "YYYYmmddHHMMSS"（UTC；对齐 Go 回收站同名后缀格式 20060102150405）
fn timestamp_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86400);
    let sod = secs.rem_euclid(86400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}{m:02}{d:02}{:02}{:02}{:02}",
        sod / 3600,
        (sod % 3600) / 60,
        sod % 60
    )
}

/// 天数（自 1970-01-01）→ (年, 月, 日)，Howard Hinnant 算法
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = (if z >= 0 { z } else { z - 146_096 }) / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolve_dir() {
        let d = Local::new("/tmp/root".into());
        assert_eq!(d.resolve_dir("0"), PathBuf::from("/tmp/root"));
        assert_eq!(d.resolve_dir(""), PathBuf::from("/tmp/root"));
        assert_eq!(d.resolve_dir("/tmp/root/sub"), PathBuf::from("/tmp/root/sub"));
    }

    #[test]
    fn test_bounds() {
        let d = Local::new("/tmp/root".into());
        assert!(d.ensure_inside_root(Path::new("/tmp/root/a/b")).is_ok());
        assert!(d.ensure_inside_root(Path::new("/tmp/root/../etc/passwd")).is_err());
        assert!(d.ensure_inside_root(Path::new("/tmp/rootx")).is_err());
    }

    #[test]
    fn test_sub_path() {
        assert!(is_sub_path(Path::new("/a/b"), Path::new("/a/b/c")));
        assert!(is_sub_path(Path::new("/a/b"), Path::new("/a/b")));
        assert!(!is_sub_path(Path::new("/a/b"), Path::new("/a/bc")));
    }

    #[cfg(unix)]
    #[test]
    fn test_parse_df() {
        let s = "Filesystem     1024-blocks      Used Available Capacity Mounted on\n/dev/sda1        100 40 60      40% /\n";
        assert_eq!(parse_df(s), Some((100 * 1024, 40 * 1024)));
    }

    #[test]
    fn test_civil() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_723), (2024, 1, 1));
    }
}
