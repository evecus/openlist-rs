//! GitHub Releases 驱动（对齐 Go 版 drivers/github_releases）
//!
//! - repo_structure: 多行或逗号分隔，形如 `[path:]org/repo`
//! - 默认展示 latest release 的 assets；可选展示全部版本
//! - show_readme（Go 默认 true）：挂载点目录下展示仓库根目录的 README.md / LICENSE*（/repos/{repo}/contents）
//! - show_source_code：展示 Source code (zip) 与 Source code (tar.gz)
//! - 单个仓库请求失败时只告警并跳过，继续处理其他仓库（对齐 Go log.Warnf + continue）
//! - 聚合目录（挂载点的上级目录）累加 release 大小并带时间（对齐 Go releaseSize / releasesTotalSize）
//! - 只读，无上传

use super::{DownloadInfo, PutInput};
use crate::config::Entry;
use reqwest::Client;
use serde_json::Value;

/// 可选配置（Go Addition 中 Rust Credential 尚未提供的字段）
#[derive(Debug, Clone)]
pub struct GithubReleasesOptions {
    /// 展示 README / LICENSE（Go 默认 true）
    pub show_readme: bool,
}

impl Default for GithubReleasesOptions {
    fn default() -> Self {
        GithubReleasesOptions { show_readme: true }
    }
}

pub struct GithubReleases {
    points: Vec<MountPoint>,
    token: String,
    show_all_version: bool,
    show_source_code: bool,
    show_readme: bool,
    gh_proxy: String,
    per_page: u32,
    max_page: u32,
    http: Client,
}

struct MountPoint {
    /// 虚拟挂载路径，如 "/openlist" 或 "/"（已规范化：前导 "/"、无尾部 "/"）
    point: String,
    /// org/repo
    repo: String,
}

impl GithubReleases {
    pub fn new(
        repo_structure: String,
        token: String,
        show_all_version: bool,
        show_source_code: bool,
        gh_proxy: String,
        per_page: u32,
        max_page: u32,
    ) -> Self {
        let points = parse_repos(&repo_structure);
        GithubReleases {
            points,
            token: token.trim().to_string(),
            show_all_version,
            show_source_code,
            show_readme: true,
            gh_proxy: gh_proxy.trim().trim_end_matches('/').to_string(),
            per_page: if per_page == 0 { 30 } else { per_page.min(100) },
            max_page,
            http: Client::new(),
        }
    }

    /// 注入可选配置（show_readme）
    pub fn with_options(mut self, opts: GithubReleasesOptions) -> Self {
        self.show_readme = opts.show_readme;
        self
    }

    /// 校验配置；网络探活只对"仓库不存在 / token 无效"报错，限流等临时错误仅告警（Go Init 不请求网络）
    pub async fn validate(&self) -> Result<(), String> {
        if self.points.is_empty() {
            return Err("GitHub Releases 需要至少一条 repo_structure（如 OpenListTeam/OpenList）".into());
        }
        let repo = &self.points[0].repo;
        let (status, body) = match self.api_get(&format!("/repos/{repo}")).await {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[github_releases] 校验仓库 {repo} 时网络请求失败（忽略）: {e}");
                return Ok(());
            }
        };
        if status == 404 {
            return Err(format!("仓库不存在或无权访问: {repo}"));
        }
        if status == 401 {
            return Err(format!("GitHub token 无效 (401): {}", truncate(&body, 200)));
        }
        if !(200..300).contains(&status) {
            eprintln!(
                "[github_releases] 校验仓库 {repo} 返回 {status}（可能被限流，忽略）: {}",
                truncate(&body, 200)
            );
        }
        Ok(())
    }

    async fn api_get(&self, path: &str) -> Result<(u16, String), String> {
        let url = format!("https://api.github.com{path}");
        let mut req = self
            .http
            .get(&url)
            .header("User-Agent", "openlist-rs")
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28");
        if !self.token.is_empty() {
            req = req.header("Authorization", format!("Bearer {}", self.token));
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("GitHub 请求失败: {e}"))?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        Ok((status, text))
    }

    /// 对齐 Go：path = "/" + Trim(dir.GetPath(), "/")
    fn resolve_path(&self, fid: &str) -> String {
        let fid = fid.trim();
        if fid.is_empty() || fid == "0" {
            return "/".into();
        }
        format!("/{}", fid.trim_matches('/'))
    }

    pub async fn list(&self, parent_fid: &str) -> Result<Vec<Entry>, String> {
        let path = self.resolve_path(parent_fid);
        let mut out = Vec::new();

        for point in &self.points {
            let res = if !self.show_all_version {
                self.list_latest(point, &path, &mut out).await
            } else {
                self.list_all_versions(point, &path, &mut out).await
            };
            if let Err(e) = res {
                // 对齐 Go：log.Warnf + continue，单仓库失败不影响整个目录
                eprintln!("[github_releases] 请求仓库 {} 失败，已跳过: {e}", point.repo);
            }
        }
        out.sort_by(|a, b| a.fid.cmp(&b.fid));
        out.dedup_by(|a, b| a.fid == b.fid);
        Ok(out)
    }

    async fn list_latest(
        &self,
        point: &MountPoint,
        path: &str,
        out: &mut Vec<Entry>,
    ) -> Result<(), String> {
        if point.point == path {
            // 当前目录就是仓库挂载点
            // 对齐 Go：无 release（latest 返回 404）时整个仓库跳过
            let Some(rel) = self.fetch_latest(&point.repo).await? else {
                return Ok(());
            };
            self.push_release_assets(point, &rel, "", out);
            if self.show_readme {
                self.push_readme(point, out).await;
            }
            if self.show_source_code {
                self.push_source_code(point, &rel, "", out);
            }
        } else if let Some(name) = next_dir(&point.point, path) {
            // 仓库目录的父目录，聚合显示（累加 release 大小）
            let Some(rel) = self.fetch_latest(&point.repo).await? else {
                return Ok(());
            };
            let size = release_size(&rel);
            let time = time_field(&rel, "created_at");
            push_or_merge_dir(path, &name, size, time, out);
        }
        Ok(())
    }

    async fn list_all_versions(
        &self,
        point: &MountPoint,
        path: &str,
        out: &mut Vec<Entry>,
    ) -> Result<(), String> {
        if point.point == path {
            // 当前目录就是仓库挂载点：版本目录 + README/LICENSE（无 release 时也展示 README）
            let releases = self.fetch_all_releases(&point.repo).await?;
            for rel in &releases {
                let tag = rel
                    .get("tag_name")
                    .and_then(|t| t.as_str())
                    .unwrap_or("unknown")
                    .to_string();
                out.push(Entry {
                    fid: join_path(&point.point, &tag),
                    name: tag,
                    size: release_size(rel),
                    is_dir: true,
                    updated_at: time_field(rel, "created_at"),
                    etag: None,
                    s3_key_flag: None,
                    file_type: None,
                    extra: None,
                });
            }
            if self.show_readme {
                self.push_readme(point, out).await;
            }
        } else if let Some(name) = next_dir(&point.point, path) {
            // 仓库目录的父目录（累加所有 release 大小）
            let releases = self.fetch_all_releases(&point.repo).await?;
            if releases.is_empty() {
                return Ok(());
            }
            let size: u64 = releases.iter().map(release_size).sum();
            let time = time_field(&releases[0], "created_at");
            push_or_merge_dir(path, &name, size, time, out);
        } else if let Some(tag) = next_dir(path, &point.point) {
            // 仓库目录的子目录（某个版本）
            if join_path(&point.point, &tag) != path {
                return Ok(());
            }
            let releases = self.fetch_all_releases(&point.repo).await?;
            if let Some(rel) = releases
                .iter()
                .find(|r| r.get("tag_name").and_then(|t| t.as_str()) == Some(tag.as_str()))
            {
                self.push_release_assets(point, rel, &tag, out);
                if self.show_source_code {
                    self.push_source_code(point, rel, &tag, out);
                }
            }
        }
        Ok(())
    }

    fn base_of(point: &MountPoint, tag: &str) -> String {
        if tag.is_empty() {
            point.point.clone()
        } else {
            join_path(&point.point, tag)
        }
    }

    fn push_release_assets(
        &self,
        point: &MountPoint,
        rel: &Value,
        tag: &str,
        out: &mut Vec<Entry>,
    ) {
        let base = Self::base_of(point, tag);
        let Some(assets) = rel.get("assets").and_then(|a| a.as_array()) else {
            return;
        };
        for a in assets {
            let name = a
                .get("name")
                .and_then(|n| n.as_str())
                .unwrap_or("")
                .to_string();
            if name.is_empty() {
                continue;
            }
            let size = a.get("size").and_then(|s| s.as_u64()).unwrap_or(0);
            let url = a
                .get("browser_download_url")
                .and_then(|u| u.as_str())
                .unwrap_or("")
                .to_string();
            out.push(Entry {
                fid: join_path(&base, &name),
                name,
                size,
                is_dir: false,
                updated_at: time_field(a, "created_at"),
                etag: if url.is_empty() { None } else { Some(url) },
                s3_key_flag: None,
                file_type: None,
                extra: None,
            });
        }
    }

    /// 对齐 Go sourceCodeFiles：zip + tar.gz
    fn push_source_code(&self, point: &MountPoint, rel: &Value, tag: &str, out: &mut Vec<Entry>) {
        let base = Self::base_of(point, tag);
        let time = time_field(rel, "created_at");
        for (name, key) in [
            ("Source code (zip)", "zipball_url"),
            ("Source code (tar.gz)", "tarball_url"),
        ] {
            let Some(url) = rel.get(key).and_then(|u| u.as_str()) else {
                continue;
            };
            if url.is_empty() {
                continue;
            }
            out.push(Entry {
                fid: join_path(&base, name),
                name: name.to_string(),
                size: 0,
                is_dir: false,
                updated_at: time,
                etag: Some(url.to_string()),
                s3_key_flag: None,
                file_type: None,
                extra: None,
            });
        }
    }

    /// 对齐 Go fetchRepoFiles + otherFiles：README.md（忽略大小写）/ LICENSE*；失败只告警
    async fn push_readme(&self, point: &MountPoint, out: &mut Vec<Entry>) {
        let files = match self.fetch_repo_files(&point.repo).await {
            Ok(f) => f,
            Err(e) => {
                eprintln!("[github_releases] 获取 {} 仓库文件失败: {e}", point.repo);
                return;
            }
        };
        for f in &files {
            if f.get("type").and_then(|t| t.as_str()) == Some("dir") {
                continue;
            }
            let name = f.get("name").and_then(|n| n.as_str()).unwrap_or("");
            if name.is_empty() {
                continue;
            }
            if !(name.eq_ignore_ascii_case("README.md") || name.starts_with("LICENSE")) {
                continue;
            }
            let url = f
                .get("download_url")
                .and_then(|u| u.as_str())
                .unwrap_or("")
                .to_string();
            out.push(Entry {
                fid: join_path(&point.point, name),
                name: name.to_string(),
                size: f.get("size").and_then(|s| s.as_u64()).unwrap_or(0),
                is_dir: false,
                updated_at: Some(0), // Go 固定 1970-01-01T00:00:00Z
                etag: if url.is_empty() { None } else { Some(url) },
                s3_key_flag: None,
                file_type: None,
                extra: None,
            });
        }
    }

    async fn fetch_repo_files(&self, repo: &str) -> Result<Vec<Value>, String> {
        let (status, body) = self.api_get(&format!("/repos/{repo}/contents")).await?;
        if status != 200 {
            return Err(format!("获取仓库文件失败 ({status}): {}", truncate(&body, 200)));
        }
        serde_json::from_str::<Vec<Value>>(&body).map_err(|e| format!("解析仓库文件列表: {e}"))
    }

    async fn fetch_latest(&self, repo: &str) -> Result<Option<Value>, String> {
        let (status, body) = self
            .api_get(&format!("/repos/{repo}/releases/latest"))
            .await?;
        if status == 404 {
            // 仓库没有 release
            return Ok(None);
        }
        if !(200..300).contains(&status) {
            return Err(format!("获取 latest release 失败 ({status}): {}", truncate(&body, 200)));
        }
        let v: Value = serde_json::from_str(&body).map_err(|e| format!("解析 release: {e}"))?;
        Ok(Some(v))
    }

    async fn fetch_all_releases(&self, repo: &str) -> Result<Vec<Value>, String> {
        let mut all = Vec::new();
        let mut page = 1u32;
        loop {
            if self.max_page > 0 && page > self.max_page {
                break;
            }
            let (status, body) = self
                .api_get(&format!(
                    "/repos/{repo}/releases?per_page={}&page={page}",
                    self.per_page
                ))
                .await?;
            if !(200..300).contains(&status) {
                return Err(format!("获取 releases 失败 ({status}): {}", truncate(&body, 200)));
            }
            let arr: Vec<Value> =
                serde_json::from_str(&body).map_err(|e| format!("解析 releases: {e}"))?;
            if arr.is_empty() {
                break;
            }
            let n = arr.len();
            all.extend(arr);
            if n < self.per_page as usize {
                break;
            }
            page += 1;
        }
        Ok(all)
    }

    pub async fn download(&self, e: &Entry) -> Result<DownloadInfo, String> {
        if e.is_dir {
            return Err("目录无法下载".into());
        }
        let mut url = e.etag.clone().unwrap_or_default();
        if url.is_empty() {
            return Err("无下载地址（请重新打开目录刷新）".into());
        }
        // 对齐 Go：strings.Replace(url, "https://github.com", gh_proxy, 1)
        if !self.gh_proxy.is_empty() {
            if let Some(rest) = url.strip_prefix("https://github.com/") {
                url = format!("{}/{}", self.gh_proxy, rest);
            }
        }
        Ok(DownloadInfo {
            url,
            headers: vec![],
            proxy: false,
            local_path: None,
            ..Default::default()
        })
    }

    pub async fn mkdir(&self, _: &str, _: &str) -> Result<(), String> {
        Err("GitHub Releases 只读".into())
    }
    pub async fn rename(&self, _: &str, _: &Entry, _: &str) -> Result<(), String> {
        Err("GitHub Releases 只读".into())
    }
    pub async fn move_entry(&self, _: &str, _: &Entry, _: &str) -> Result<(), String> {
        Err("GitHub Releases 只读".into())
    }
    pub async fn copy(&self, _: &str, _: &Entry, _: &str) -> Result<(), String> {
        Err("GitHub Releases 只读".into())
    }
    pub async fn remove(&self, _: &str, _: &Entry) -> Result<(), String> {
        Err("GitHub Releases 只读".into())
    }
    pub async fn put(&self, _: &str, _: PutInput) -> Result<(), String> {
        Err("GitHub Releases 只读".into())
    }
}

/// 聚合目录：同名目录累加大小，否则新增
fn push_or_merge_dir(path: &str, name: &str, size: u64, time: Option<i64>, out: &mut Vec<Entry>) {
    let fid = join_path(path, name);
    if let Some(e) = out.iter_mut().find(|e| e.fid == fid) {
        e.size = e.size.saturating_add(size);
        if e.updated_at.is_none() {
            e.updated_at = time;
        }
        return;
    }
    out.push(Entry {
        fid,
        name: name.to_string(),
        size,
        is_dir: true,
        updated_at: time,
        etag: None,
        s3_key_flag: None,
        file_type: None,
        extra: None,
    });
}

fn release_size(rel: &Value) -> u64 {
    rel.get("assets")
        .and_then(|a| a.as_array())
        .map(|arr| {
            arr.iter()
                .map(|a| a.get("size").and_then(|s| s.as_u64()).unwrap_or(0))
                .sum()
        })
        .unwrap_or(0)
}

fn time_field(v: &Value, key: &str) -> Option<i64> {
    v.get(key).and_then(|t| t.as_str()).and_then(rfc3339_ms)
}

/// 解析 GitHub 时间 "2025-01-27T16:10:16Z" → 毫秒时间戳（忽略时区偏移，GitHub 均为 UTC）
fn rfc3339_ms(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.len() < 19 || !s.is_ascii() {
        return None;
    }
    let y: i64 = s.get(0..4)?.parse().ok()?;
    let mo: u32 = s.get(5..7)?.parse().ok()?;
    let d: u32 = s.get(8..10)?.parse().ok()?;
    let h: i64 = s.get(11..13)?.parse().ok()?;
    let mi: i64 = s.get(14..16)?.parse().ok()?;
    let se: i64 = s.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    let days = days_from_civil(y, mo, d);
    Some((days * 86_400 + h * 3600 + mi * 60 + se) * 1000)
}

/// (年, 月, 日) → 自 1970-01-01 的天数（Howard Hinnant 算法）
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;
    let m = m as i64;
    let d = d as i64;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn join_path(base: &str, name: &str) -> String {
    let base = base.trim_end_matches('/');
    if base.is_empty() {
        format!("/{name}")
    } else {
        format!("{base}/{name}")
    }
}

fn normalize_point(p: &str) -> String {
    let p = p.trim().trim_matches('/');
    if p.is_empty() {
        "/".to_string()
    } else {
        format!("/{p}")
    }
}

fn parse_repos(s: &str) -> Vec<MountPoint> {
    let mut out = Vec::new();
    for line in s.split(['\n', ',', ';']) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (point, repo) = if let Some((p, r)) = line.split_once(':') {
            let p = p.trim();
            let r = r.trim();
            if r.contains('/') && (p.starts_with('/') || p.is_empty() || !p.contains('/')) {
                (normalize_point(p), r.trim_matches('/').to_string())
            } else {
                ("/".into(), line.to_string())
            }
        } else {
            ("/".into(), line.trim_matches('/').to_string())
        };
        if repo.contains('/') {
            out.push(MountPoint { point, repo });
        }
    }
    if out.len() == 1 && out[0].point != "/" && !s.contains(':') {
        out[0].point = "/".into();
    }
    out
}

/// 对齐 Go GetNextDir：whole 位于 base 之下时返回 base 下一级目录名（带路径边界检查）
fn next_dir(whole: &str, base: &str) -> Option<String> {
    let base = format!("{}/", base.trim_end_matches('/'));
    let rest = whole.strip_prefix(base.as_str())?;
    let rest = rest.trim_start_matches('/');
    let seg = rest.split('/').next()?;
    if seg.is_empty() {
        None
    } else {
        Some(seg.to_string())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_next_dir() {
        assert_eq!(next_dir("/a/b", "/"), Some("a".into()));
        assert_eq!(next_dir("/a/b", "/a"), Some("b".into()));
        assert_eq!(next_dir("/abc", "/ab"), None);
        assert_eq!(next_dir("/a", "/a"), None);
    }

    #[test]
    fn test_parse_repos() {
        let p = parse_repos("OpenListTeam/OpenList\n/tools/:a/b");
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].point, "/");
        assert_eq!(p[1].point, "/tools");
        assert_eq!(p[1].repo, "a/b");
    }

    #[test]
    fn test_time() {
        assert_eq!(rfc3339_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(rfc3339_ms("2024-01-01T00:00:00Z"), Some(19_723 * 86_400 * 1000));
    }

    #[test]
    fn test_truncate_cjk() {
        assert_eq!(truncate("中文中文", 3), "中文中…");
    }
}
