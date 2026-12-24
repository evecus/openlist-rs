# OpenList-rs

用 Rust 重写的 OpenList 最小可用版

## 功能

- **单二进制**：Vue 面板编译期嵌入 exe（rust-embed），分发只需一个文件
- 文件浏览：分页拉取、面包屑导航、文件夹/文件列表（大小、修改时间）
- **视频在线播放**：浏览器内直接播放（后端流式代理，支持 Range 拖动进度）
- 下载：后端代理流式下载（转发 Range，支持断点续传），文件名正确编码
- **面板登录鉴权**：用户名密码 + HttpOnly 会话 Cookie（7 天有效）
- 夸克 `__puus` cookie 滚动更新自动回写；123 网盘 401 自动重登；123 列表接口 700ms 限速（对齐 Go 版）
- **存储启用/禁用**：管理页每张存储卡片附有开关，关闭后该存储从网盘列表隐藏，不影响配置数据
- **多存储驱动**：夸克 / UC / 夸克Open / 夸克TV / UC TV、123网盘 / 123Open / 123Link、阿里云盘（旧）/ 阿里云盘Open / 阿里分享、115网盘 / 115Open / 115分享、百度网盘、天翼云盘、移动云盘、迅雷、蓝奏云、蓝奏云优创 / 飞鸡盘、Terabox、OneDrive / OneDrive分享 / OneDriveAPP、Google Drive / Google Photo、Dropbox、PikPak / PikPak分享、Yandex.Disk、S3 / BunnyCDN、SFTP、FTP、SMB、WebDAV、AList v3、OpenList 挂载 / OpenList 分享、Seafile、可道云 KodBox、Cloudreve V4、虚拟存储（测试）等

## 启动参数

```
openlist.exe [OPTIONS] [COMMAND]

  -a, --addr <ADDR>      监听地址，默认 0.0.0.0；仅本机用 127.0.0.1
  -p, --port <PORT>      监听端口，默认 5244
  -d, --dir <PATH>       数据目录，默认 data（数据库与加密密钥存放于此）

Commands:
  reset-user   重置面板账号为 admin，密码随机生成替换并打印到终端
  set-account  交互式设置面板登录用户名
  set-password 交互式设置面板登录密码
```

面板鉴权始终启用。账号密码持久化在加密数据库中：

- **首次启动**：自动初始化为 `admin` + 随机 8 位密码，密码打印到终端并写入数据库
- **之后启动**：直接读取数据库中的账号密码，不再生成、不再打印
- 忘记密码时用 `reset-user` 重置（admin + 新随机密码），或用 `set-account` / `set-password` 交互式修改
- 面板「设置」页也可在线修改账号和密码（保存后所有会话失效，需重新登录）

示例：

```
# 首次启动：打印随机密码（默认 0.0.0.0:5244，数据目录 data）
openlist-rs.exe

# 局域网开放 + 指定端口和数据目录
openlist-rs.exe -a 0.0.0.0 -p 8080 -d D:\olm

# 忘记密码：重置为 admin + 新随机密码
openlist-rs.exe reset-user -d D:\olm

# 交互式修改用户名 / 密码（同样要带 -d，见下）
openlist-rs.exe set-account -d D:\olm
openlist-rs.exe set-password -d D:\olm
```

- 账号数据持久化到 `<数据目录>/openlist.redb`（redb 嵌入式数据库），写入前用 AES-256-GCM 加密
- 加密密钥为首次启动自动生成的随机 32 字节，存于 `<数据目录>/openlist.key`（Unix 下权限 0600）
  - **密钥与数据库需一起保管**：只拷贝数据库、丢失密钥文件或两者不配套时，数据无法解密（启动会明确报错）
- 从旧的 JSON 版升级：把原来的 `config.json` 放进数据目录即可，首次启动自动导入（原文件保留，确认后手动删除）
- 会话保存在内存中，重启服务后需重新登录

### 命令行重置密码

`reset-user` / `set-account` / `set-password` 三个子命令操作的是 `-d` 指定的那个数据库，
而 `-d` 的默认值是**相对路径 `data`**（不是服务正在使用的目录）。所以：

1. **必须显式指定 `-d`**，且要和服务启动时用同一个目录。不带 `-d` 会在当前目录新建一个空
   数据库并重置它——看起来成功了，实际面板账号一点没改。
2. **必须先停服务。** redb 是独占锁，服务运行时打开同一个数据库会失败
   （新版明确提示先停服务，旧版直接 panic 吐 backtrace）。

正确顺序：

```
# 以 OpenWrt 为例；Windows / Linux 同理，先停掉正在运行的进程
service openlist-rs stop

# -d 必须指向服务实际使用的数据目录（用相对路径会改错库）
openlist-rs set-password -d /etc/openlist-rs    # 自己输入新密码
openlist-rs reset-user   -d /etc/openlist-rs    # 随机生成并打印新密码
openlist-rs set-account  -d /etc/openlist-rs    # 改用户名

service openlist-rs start
```

新密码只写入加密数据库，不会以任何明文形式落盘，也没有额外的备份文件。

### 数据目录必须持久

OpenWrt / ImmortalWrt 上 `/var` 是 `/tmp` 的符号链接（tmpfs），重启即清空。
放在 `/var/...` 下每次重启都会丢失数据库和密钥，核心只能重新生成随机密码——
表现就是「运行一段时间后密码莫名其妙登录不了」。

用 `/etc/openlist-rs`，大容量需求放 `/mnt/<挂载点>/openlist-rs`。
数据目录落在 tmpfs / ramfs 上时，启动会打印警告。

## 运行

启动后访问 `http://<addr>:<port>`（默认 http://0.0.0.0:5244，本机用 http://127.0.0.1:5244）。

## WebDAV 服务端（只读）

可用 WebDAV 客户端直接挂载本服务：

- 地址：`http://<addr>:<port>/dav/`（注意末尾斜杠）
- 用户名 / 密码：面板账号（与登录面板相同）
- macOS 访达：前往 → 连接服务器 → 输入上述地址
- Windows：映射网络驱动器 → 输入上述地址

支持 `OPTIONS` / `PROPFIND`（Depth 0、1）/ `GET` / `HEAD`，因此可浏览、下载、在线打开；Range 断点续传可用。**当前为只读**：`PUT` / `MKCOL` / `DELETE` / `MOVE` / `COPY` / `LOCK` 等写方法返回 405，`Depth: infinity` 返回 403。

安全提示：WebDAV 走 HTTP Basic 认证，明文 http 下密码会被编码而非加密传输，请仅在局域网使用，或在前面加 TLS 反向代理。

## 开发

用 [just](https://github.com/casey/just#installation) 统一构建入口（前端产物在编译期嵌入二进制，故必须先构建前端）：

```
just dev          # 一条命令同时起前后端（Ctrl-C 一起停）
just build        # 前端 npm build → 后端 cargo build
just release      # 前端 npm build → 后端 cargo build --release
just test         # cargo test --workspace
just check        # cargo clippy
```

也可以单独启动前后端（两个终端）：

```
just dev-backend  # 后端，对齐 vite 代理端口 5299
just dev-web      # 前端 vite dev server（/api 代理到 5299）
```

不用 just 也可以手动执行等价命令：

```
# 后端（Windows 需 x86_64-pc-windows-gnu 工具链 + MinGW，见 ~/.cargo/config.toml）
cargo run -- -p 5299

# 前端（另开终端）
cd web
npm install
npm run dev     # 开发模式，/api 代理到 5299
npm run build   # 产物输出 web/dist/，cargo 编译时嵌入
```

## OpenList 官方 API 兼容层（TVBox / AList 客户端接入）

实现 AList 协议三个核心端点，NovaTV 等客户端可直接把它当 OpenList 服务器添加：

| 端点 | 说明 |
|---|---|
| POST `/api/auth/login` | `{username,password,otp_code}` → `data.token` |
| POST `/api/fs/list` | `{path,page,per_page,...}` + `Authorization: <token>` 头 |
| POST `/api/fs/get` | 返回 `raw_url`（指向本服务 `/p` 代理） |
| GET `/d/{*path}` / `/p/{*path}` | 官方同款下载/代理路径，支持 Range |

路径规则：根目录 `/` 下列出各账号文件夹（以备注名命名），进入即浏览对应网盘。响应结构与 OpenList 4.2.6 对齐（HTTP 200 + `{code,message,data}`、`type` 枚举 0未知/1文件夹/2视频/3音频、`raw_url` 为绝对地址）。

NovaTV 接入：设置里添加 OpenList → 服务器地址填本服务地址 → 用户名密码填启动参数里的面板账号。

## API（自有面板接口）

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/api/auth/status` | 查询是否启用鉴权（鉴权始终启用） |
| POST | `/api/login` | 面板登录 `{username, password}`，成功设置会话 Cookie |
| POST | `/api/logout` | 退出登录 |
| GET | `/api/web/user` | 当前面板登录用户名（设置页回填） |
| POST | `/api/web/settings` | 修改面板用户名/密码 `{username?, password?}`，成功后清空全部会话 |
| GET | `/api/accounts` | 列出账号（含 `enabled` 状态） |
| POST | `/api/accounts` | 添加账号 |
| PUT | `/api/accounts/{id}` | 编辑账号凭据（重新验证） |
| PATCH | `/api/accounts/{id}/enabled` | 切换启用/禁用 `{enabled: bool}`（不重验证） |
| DELETE | `/api/accounts/{id}` | 删除账号 |
| GET | `/api/files?account=&fid=` | 列目录（fid 默认 `0` = 根目录） |
| GET | `/api/download?account=&fid=&...` | 取直链（返回 url + 是否需代理） |
| GET | `/api/stream?account=&fid=&name=&...&disp=inline` | 代理流式下载；`disp=inline` 用于在线播放 |

## 架构

```
openlist-rs/
├── src/
│   ├── main.rs           CLI 参数（clap）+ 路由组装
│   ├── state.rs          AppState（配置/驱动缓存/会话/路径索引）
│   ├── auth.rs           面板鉴权：中间件 + login/logout/status
│   ├── api.rs            自有面板 API（账号/文件/流式代理）
│   ├── compat.rs         OpenList 官方 API 兼容层（AList 协议）
│   ├── assets.rs         rust-embed 嵌入 web/dist + SPA 静态服务
│   ├── config.rs         账号持久化（redb + AES-256-GCM）+ 统一文件模型 Entry
│   └── drivers/
│       ├── mod.rs              Driver 枚举（所有驱动统一入口）
│       ├── quark.rs            夸克（cookie 模式）
│       ├── quark_open.rs       夸克 Open API
│       ├── quark_uc_tv.rs      夸克TV / UC TV
│       ├── pan123.rs           123网盘（cookie 模式）
│       ├── pan123_open.rs      123 Open API
│       ├── link123.rs          123Link 直链
│       ├── aliyundrive.rs      阿里云盘（旧版 token）
│       ├── aliyundrive_open.rs 阿里云盘 Open API
│       ├── aliyundrive_share.rs阿里云盘分享（只读）
│       ├── pan115.rs           115网盘（cookie 模式）
│       ├── pan115_open.rs      115 Open API
│       ├── pan115_share.rs     115 分享（只读）
│       └── ...                 百度、天翼、移动、迅雷、蓝奏云、OneDrive、Google Drive、S3、SFTP 等
├── web/                  Vue 3 + Vite 面板（登录页 / 文件浏览 / 视频播放器）
├── luci-app-openlist-rs/ OpenWrt / LuCI 管理插件（rpcd + 页面 + ipk/apk 打包）
└── .github/workflows/release.yml   推送 v* 标签自动构建 Linux amd64/arm64 发布
```

## 发布

推送标签自动触发 GitHub Actions 构建 Linux 静态二进制（musl，TLS 用 rustls，无 openssl 依赖）：

```
git tag v0.1.0
git push origin v0.1.0
```

产物：`openlist-rs-linux-amd64.tar.gz` / `openlist-rs-linux-arm64.tar.gz`（附 sha256）。

## OpenWrt / LuCI 插件

`luci-app-openlist-rs/` 提供 LuCI 管理页面：`Services -> OpenList-rs`，可安装/校验程序二进制、管理 procd 服务、修改 `-a/-p/-d` 运行参数并查看日志。插件从上面的 release 资产下载二进制并校验 SHA256，WebUI 已嵌入二进制，无需单独部署。详见 [`luci-app-openlist-rs/README.md`](./luci-app-openlist-rs/README.md)。

本地打包与校验：

```
cd luci-app-openlist-rs
scripts/build-luci-package.sh 0.1.0 dist
scripts/check.sh
scripts/integration-check.sh
scripts/release-check.sh 0.1.0 dist
```

根 CI 的 `luci` job 会执行静态检查与打包集成检查；推送 `v*` 标签时 `luci-release.yml` 会把 `.ipk` / `.apk` 发布到 Release。
