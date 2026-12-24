# luci-app-openlist-rs

OpenList-rs 的 OpenWrt / LuCI 管理插件。安装后在 LuCI 出现 `Services -> OpenList-rs`，用于安装程序二进制、管理 procd 服务、修改运行参数以及查看日志。

本目录位于 `openlist-rs` 仓库内的 `luci-app-openlist-rs/`，与 Rust 源码分离：程序单二进制由 GitHub Releases 分发，LuCI 插件只负责下载、校验、安装和运行管理。

## 功能页面

- `Overview`：程序 / 服务状态、开机启动、WebUI 入口及当前监听参数；Start / Stop / Restart / Enable / Disable。
- `Core`：从 GitHub Releases 安装（SHA256 校验）、上传 `.tar.gz` 或单个二进制离线安装、修复重装、移除程序。
- `Configuration`：设置 `-a` 监听地址、`-p` 端口、`-d` 数据目录，支持保存并重启服务。
- `Logs`：从 `logread` 过滤 `openlist-rs` 日志，支持刷新、暂停和清空视图。
- `Settings`：设置 release 仓库、下载代理、GitHub token、是否写入系统日志。Token 与代理只写不回显。

## 默认路径

| 项目 | 路径 |
|---|---|
| 二进制 | `/usr/bin/openlist-rs` |
| UCI 配置 | `/etc/config/openlist-rs` |
| 数据目录 | `/etc/openlist-rs`（含 `openlist.redb` + `openlist.key`） |
| 服务脚本 | `/etc/init.d/openlist-rs` |
| rpcd 后端 | `/usr/libexec/rpcd/luci.openlistrs` |
| 架构映射 | `/usr/share/openlist-rs/targets.json` |
| LuCI 页面 | `/www/luci-static/resources/view/openlist-rs/` |
| 菜单 | `Services -> OpenList-rs` |

WebUI 已由 `rust-embed` 编译进二进制，无需单独部署静态文件。

## 为什么数据目录在 `/etc`

OpenWrt / ImmortalWrt 上 `/var` 是指向 `/tmp` 的符号链接，属于 tmpfs。
把数据目录放在 `/var/lib/...` 下，每次重启数据库和加密密钥一起消失，
核心会重新生成随机面板密码，表现为「运行一段时间后密码莫名其妙登录不了」。

`/etc` 位于 overlay（ubifs/squashfs+overlay）之上，重启不丢，
并且是本机其他常驻服务的惯例位置（`/etc/nikki`、`/etc/vnt2_config`、官方 Go 版 `/etc/openlist`）。

`/lib/upgrade/keep.d/luci-app-openlist-rs` 声明了该目录，`sysupgrade` 备份会包含它。
如需把数据放到 USB 等大容量介质，可在页面里改成 `/mnt/...` 下的路径（同样持久）。

**与官方 OpenList 包共存**：本插件刻意使用 `openlist-rs` 命名空间（UCI 配置、ubus 对象 `luci.openlistrs`、view 目录、菜单节点），不会占用 `openlist` 包的 `/etc/config/openlist` 或 `luci-app-openlist` 的 `view/openlist/`。两者可以同时安装；如果设备上已装官方包，本插件不会触发 apk 的 `trying to overwrite ... owned by` 冲突。

## 构建与安装

用 OpenWrt buildroot 时，把本目录放到 `feeds/luci/applications/luci-app-openlist-rs`（或普通 package 目录），执行：

```
./scripts/feeds update -a && ./scripts/feeds install -a
make menuconfig   # LuCI -> Applications -> luci-app-openlist-rs
make package/luci-app-openlist-rs/compile
```

也可以在本目录直接生成 `ipk` / `apk` 包（需要 `tar`、`gzip`、`node`、`sha256sum`）：

```
scripts/build-luci-package.sh 0.1.0 dist
```

产物：

- `luci-app-openlist-rs_0.1.0-r1_all.ipk` / `.apk`
- `luci-i18n-openlist-rs-zh-cn_0.1.0-r1_all.ipk` / `.apk`（简体中文）
- `sha256sums.txt`

在路由器上安装：

```
opkg install ./luci-app-openlist-rs_0.1.0-r1_all.ipk
opkg install ./luci-i18n-openlist-rs-zh-cn_0.1.0-r1_all.ipk
```

apk 系统（OpenWrt 24.10+ / 25.x）需要用 `--allow-untrusted` 安装本地第三方包：

```
apk add --allow-untrusted --no-network ./luci-app-openlist-rs_0.1.0-r1_all.apk
apk add --allow-untrusted --no-network ./luci-i18n-openlist-rs-zh-cn_0.1.0-r1_all.apk
```

**关于 LuCI 网页上传 apk 报 `ERROR: /tmp/upload.apk: UNTRUSTED signature`**：这是 apk 的签名策略，不是安装包损坏。LuCI 的 Software 页面上传时执行的是 `apk add /tmp/upload.apk`，没有带信任参数，因此第三方包会被拒绝。两种解决办法：

1. **保留报错窗口**，复制里面的命令到 SSH，补上参数后执行：
   ```
   apk add --allow-untrusted /tmp/upload.apk
   ```
   文件仍在 `/tmp/upload.apk`，无需重新上传。
2. 直接 SSH 上传包后用上面的 `apk add --allow-untrusted` 命令安装。

opkg 系统（`ipk` 包）没有这个限制。

若菜单未出现，执行 `/etc/init.d/rpcd restart`。

## 程序安装说明

LuCI 读取 `targets.json` 把 OpenWrt 的 `uname -m` 映射为 release asset：

- `x86_64` / `amd64` → `openlist-rs-linux-amd64.tar.gz`
- `aarch64` / `arm64` → `openlist-rs-linux-arm64.tar.gz`

发布包来自 `core_repository`，**源码不写死任何仓库名**：CI 构建时由 `GITHUB_REPOSITORY` / `OPENLIST_CORE_REPOSITORY` 注入实际仓库（写入打包后的 UCI 默认配置及 `/usr/share/openlist-rs/core-repository` 元数据），因此上游与 fork 构建会自动指向各自的仓库；本地构建需显式传入环境变量。版本取 `releases/latest`，也支持在 Core 页面手动填写 tag（只允许字母、数字、`.`、`_`、`-`）。解析最新版本时先查 GitHub API；API 不可用（限流 / 网络不通）时自动从 `github.com/<repo>/releases/latest` 的重定向提取 tag。

下载 `.tar.gz` 及其 `.sha256` 后先校验摘要，再检查归档只含 `openlist-rs` 普通文件，最后检查 ELF 魔数并原子替换二进制。配置代理或 token 时必须安装 `curl`；否则可用 `uclient-fetch` / `wget` 走直连。

**下载加速**：Settings 页的 `Download mirror` 可填一个 URL 前缀（如 `https://ghfast.top/`），发布归档会自动拼成 `<镜像前缀>https://github.com/...`。SHA256 校验文件始终从 GitHub 官方下载（仅几十字节），因此镜像即使返回被篡改的二进制也过不了校验。镜像同时用于 tag 解析的重定向 fallback。

上传安装接受官方 `.tar.gz` 或单个 `openlist-rs` ELF 二进制，适合离线环境。上传路径限制在 `/tmp/openlist-core-upload-*`，后端不回显 token、代理或镜像配置。安装/移除操作期间持有锁，避免并发操作互相覆盖。

## 安全与边界

- 前端只通过 ubus `luci.openlistrs` 调用 rpcd，不在 JavaScript 中执行 shell 命令。
- rpcd 校验监听地址、端口（1-65535）和数据目录；数据目录只允许 `/var/lib`、`/mnt`、`/overlay`、`/srv`、`/opt` 下的绝对路径，拒绝父路径引用。
- 服务操作会写一条 tag 为 `luci-app-openlist-rs` 的审计日志，无论成功或失败。
- 插件不提供版本升级入口：Core 页面只负责首次安装、上传安装、修复重装和移除。需要换版本时在 Core 页面填写目标 tag 重新安装，或用上传安装替换二进制。
- 同时兼容 `opkg` / `ipk` 与 `apk` 包环境。
- 监听地址支持 IPv4、主机名与 IPv6；IPv6 时生成的 WebUI 地址会带方括号。

## 已知限制

- 只支持 OpenList-rs 已发布的 Linux musl 资产（`x86_64` / `aarch64`），其他架构需通过上传安装。
- 日志页过滤 `logread` 中含 `openlist-rs` 的行，依赖服务输出写入系统日志（Settings 中可关闭，关闭后日志页不再有新内容）。
- 面板账号由 OpenList-rs 自身管理（首次启动随机密码、`reset-user` 等），本插件不提供账号管理入口；忘记密码请在路由器上用 CLI 重置。
- 会话与面板数据位于数据目录，`openlist.redb` 与 `openlist.key` 必须一起备份，否则无法解密。

## 校验

```
scripts/check.sh
scripts/integration-check.sh
scripts/release-check.sh 0.1.0 dist
```

`check.sh` 检查 JS / JSON 语法、翻译完整性、rpcd 方法与 ACL 一致性、RPC 参数名与后端声明一致性、参数校验和凭据不回显；`integration-check.sh` 构建 `ipk` / `apk` 并检查归档成员；`release-check.sh` 按指定版本构建、校验产物并复核 `sha256sums.txt`。

## CI

CI 已接入 openlist-rs 根目录：

- `.github/workflows/ci.yml` 的 `luci` job：每次 workflow 运行执行静态检查、打包和集成检查，并上传包产物。
- `.github/workflows/luci-release.yml`：推送 `v*` 标签或手动触发时运行 `release-check.sh`，把 `.ipk` / `.apk` / `sha256sums.txt` 发布到对应 GitHub Release。

LuCI 插件目录内不放 workflow，全部由仓库根目录的 CI 统一管理。

## 验证状态

已在本地完成：JS/JSON 语法、翻译完整性、rpcd 方法与 ACL 一致性、参数校验与凭据不回显、`ipk`/`apk` 打包与归档校验、模拟 GitHub Release 的下载安装流程（含校验和不匹配、恶意归档、非法 tag 的拒绝路径）。

尚未验证：真实 OpenWrt 设备上的安装与菜单显示、LuCI 页面实际渲染、真实 GitHub Release 下载。
