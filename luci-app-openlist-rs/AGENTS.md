# AGENTS.md

## Repository Background

`luci-app-openlist-rs` 是 OpenList-rs 的 OpenWrt LuCI 管理插件，位于 `openlist-rs` 仓库内的子目录。它提供 LuCI 页面和 rpcd 后端，用于安装、校验和管理 OpenList-rs 单二进制。

本目录不包含 Rust 核心源码，也不构建核心二进制。核心由上游 GitHub Releases 分发；LuCI 插件负责下载、SHA256 校验、安装和服务管理。

## Main Responsibilities

- LuCI 页面：overview、core、configuration、logs、settings。
- rpcd 后端：状态查询、服务控制、二进制安装 / 上传 / 修复重装 / 移除、UCI 参数读写、日志读取。
- 架构映射契约：`root/usr/share/openlist-rs/targets.json`，把 OpenWrt 架构映射到 release asset。
- 本地打包：生成 `ipk` 和 `apk` 产物。
- 国际化：简体中文翻译作为 `luci-i18n-openlist-rs-zh-cn` 单独打包。

## Boundaries

- 前端页面必须通过 ubus `luci.openlistrs` 调用 rpcd，不得在 LuCI JavaScript 中执行 shell 操作。
- 下载的核心二进制必须校验 SHA256；归档内容必须只含 `openlist-rs` 普通文件。
- GitHub token、下载代理等敏感值不得回显到 UI、日志或 RPC 错误中。
- 配置写入前必须校验地址、端口和数据目录；数据目录删除前必须做路径安全检查。
- 兼容 `opkg` / `ipk` 与 `apk` 两种 OpenWrt 包环境。

## Key Paths

- `htdocs/luci-static/resources/view/openlist-rs/`：LuCI JavaScript 页面。
- `root/usr/libexec/rpcd/luci.openlistrs`：rpcd shell 后端。
- `root/usr/share/luci/menu.d/luci-app-openlist-rs.json`：菜单。
- `root/usr/share/rpcd/acl.d/luci-app-openlist-rs.json`：ACL。
- `root/etc/config/openlist-rs`：UCI 默认配置。
- `root/etc/init.d/openlist-rs`：procd 服务脚本。
- `po/zh_Hans/openlist-rs.po`：简体中文翻译。
- `scripts/build-luci-package.sh`：本地打包入口。
- `scripts/check.sh`、`scripts/integration-check.sh`、`scripts/release-check.sh`：本地校验入口。
- 根目录 `.github/workflows/ci.yml` 的 `luci` job 与 `.github/workflows/luci-release.yml`：唯一的 CI 与发布入口，LuCI 插件目录内不放 workflow。

## Common Validation

```sh
scripts/check.sh
scripts/integration-check.sh
```

## Commit Notes

沿用 openlist-rs 仓库的 Conventional Commit 风格。修改配置写入、服务控制、下载校验或日志读取时，需要同步检查 rpcd ACL、前端调用点和上述校验脚本。
