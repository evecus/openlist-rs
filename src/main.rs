mod api;
mod assets;
mod auth;
mod compat;
mod config;
mod drivers;
mod state;
mod transfer;
mod webdav_server;

use clap::{Parser, Subcommand};
use state::AppState;
use std::io::{BufRead, Write};
use axum::{
    routing::{any, delete, get, patch, post},
    Router,
};

// ---------- CLI ----------

#[derive(Parser, Debug)]
#[command(name = "openlist-rs", version, about = "OpenList Rust 版 - 多网盘浏览下载")]
struct Args {
    /// 监听地址：0.0.0.0 局域网开放，127.0.0.1 仅本机
    #[arg(short = 'a', long, default_value = "0.0.0.0")]
    addr: String,

    /// 监听端口
    #[arg(short = 'p', long, default_value_t = 5244)]
    port: u16,

    /// 数据目录（数据库 openlist.redb 与加密密钥 openlist.key 所在目录）
    #[arg(short = 'd', long, default_value = "data", global = true)]
    dir: String,

    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// 重置面板账号为 admin，密码随机生成替换数据库并打印到终端
    ResetUser,
    /// 交互式设置面板登录用户名（替换数据库中的账号）
    SetAccount,
    /// 交互式设置面板登录密码（替换数据库中的密码）
    SetPassword,
}

#[tokio::main]
async fn main() {
    let args = Args::parse();

    // 账号管理子命令：操作数据库后直接退出，不启动服务
    if let Some(cmd) = args.cmd {
        run_command(cmd, &args.dir);
        return;
    }

    let state = AppState::new(&args.dir);

    // 后台定时刷新令牌：阿里系每 2 小时、139 每 12 小时（对齐 Go internal/bootstrap 定时器）
    spawn_token_refresh(&state);

    let app = Router::new()
        // 自有面板 API
        .route("/api/accounts", get(api::list_accounts).post(api::add_account))
        .route("/api/accounts/{id}", delete(api::del_account).put(api::edit_account))
        .route("/api/accounts/{id}/enabled", patch(api::patch_account_enabled))
        .route("/api/accounts/{id}/secret", get(api::get_account_secret))
        // 夸克/UC TV 扫码登录（添加存储时用）
        .route("/api/quark-tv/qr-begin", post(api::quark_tv_qr_begin))
        .route("/api/quark-tv/qr-poll", post(api::quark_tv_qr_poll))
        // 天翼云盘扫码登录
        .route("/api/cloud189/qr-begin", post(api::cloud189_qr_begin))
        .route("/api/cloud189/qr-poll", post(api::cloud189_qr_poll))
        .route("/api/files", get(api::list_files))
        .route("/api/download", get(api::get_download))
        .route("/api/stream", get(api::stream_file))
        .route(
            "/api/stream/settings",
            get(api::get_stream_settings).post(api::update_stream_settings),
        )
        .route("/api/login", post(auth::login))
        .route("/api/logout", post(auth::logout))
        .route("/api/auth/status", get(auth::auth_status))
        // 面板账号设置（设置页）
        .route("/api/web/user", get(auth::get_web_user))
        .route("/api/web/settings", post(auth::update_web_settings))
        // OpenList 官方 API 兼容层（NovaTV/TVBox 等 AList 协议客户端）
        .route("/api/auth/login", post(compat::compat_login))
        .route("/api/fs/list", post(compat::compat_fs_list))
        .route("/api/fs/get", post(compat::compat_fs_get))
        // 写操作（对齐 Go 版 OpenList 端点）
        .route("/api/fs/mkdir", post(compat::compat_fs_mkdir))
        .route("/api/fs/rename", post(compat::compat_fs_rename))
        .route("/api/fs/move", post(compat::compat_fs_move))
        .route("/api/fs/copy", post(compat::compat_fs_copy))
        // 离线下载任务（网盘 → 本机存储）
        .route("/api/transfer", post(api::transfer_start).get(api::transfer_list))
        .route("/api/transfer/{id}/cancel", post(api::transfer_cancel))
        .route("/api/transfer/{id}/pause", post(api::transfer_pause))
        .route("/api/transfer/{id}", delete(api::transfer_remove))
        .route("/api/fs/remove", post(compat::compat_fs_remove))
        .route("/api/fs/put", post(compat::compat_fs_put))
        .route("/api/fs/form", post(compat::compat_fs_form))
        .route("/api/fs/put/progress", get(compat::compat_fs_put_progress))
        // 第 3 步扩展：容量 / 自定义操作 / 离线下载
        .route("/api/fs/space", post(compat::compat_fs_space))
        .route("/api/fs/other", post(compat::compat_fs_other))
        .route(
            "/api/fs/add_offline_download",
            post(compat::compat_offline_download),
        )
        .route(
            "/api/fs/offline_download/progress",
            get(compat::compat_offline_progress),
        )
        .route("/d/{*path}", get(compat::compat_down))
        .route("/p/{*path}", get(compat::compat_proxy))
        // WebDAV 服务端（只读）：PROPFIND 等扩展方法由 handler 内部分派
        .route("/dav", any(webdav_server::handler))
        .route("/dav/", any(webdav_server::handler))
        .route("/dav/{*path}", any(webdav_server::handler))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth::auth_guard,
        ))
        .fallback(assets::serve_static)
        .with_state(state);

    let addr = format!("{}:{}", args.addr, args.port);
    println!("OpenList 运行中: http://{addr}");
    println!("数据目录: {}", args.dir);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .unwrap_or_else(|e| panic!("监听 {addr} 失败: {e}"));
    axum::serve(listener, app).await.unwrap();
}

fn run_command(cmd: Cmd, dir: &str) {
    match cmd {
        Cmd::ResetUser => {
            let store = open_store(dir);
            let pass = state::random_password();
            store
                .update_web_auth(Some("admin".to_string()), Some(pass.clone()))
                .unwrap_or_else(|e| panic!("写入数据库失败: {e}"));
            println!("面板账号已重置");
            println!("用户名: admin");
            println!("密码: {pass}");
        }
        Cmd::SetAccount => {
            let user = prompt_input("请输入新的面板用户名: ");
            let store = open_store(dir);
            // 数据库尚无密码时补一个随机密码，避免出现“有账号无密码”
            let need_pass = {
                let data = store.data.lock().unwrap();
                data.web_pass.as_deref().map(str::is_empty).unwrap_or(true)
            };
            let pass = if need_pass {
                let p = state::random_password();
                println!("数据库未设置密码，已生成随机密码: {p}");
                Some(p)
            } else {
                None
            };
            store
                .update_web_auth(Some(user), pass)
                .unwrap_or_else(|e| panic!("写入数据库失败: {e}"));
            println!("面板用户名已更新");
        }
        Cmd::SetPassword => {
            let pass = prompt_input("请输入新的面板密码: ");
            let store = open_store(dir);
            // 数据库尚无账号时补默认 admin，避免出现“有密码无账号”
            let need_user = {
                let data = store.data.lock().unwrap();
                data.web_user.as_deref().map(str::is_empty).unwrap_or(true)
            };
            let user = if need_user {
                println!("数据库未设置用户名，已设置为: admin");
                Some("admin".to_string())
            } else {
                None
            };
            store
                .update_web_auth(user, Some(pass))
                .unwrap_or_else(|e| panic!("写入数据库失败: {e}"));
            println!("面板密码已更新");
        }
    }
}

/// 打开数据目录；失败时给出可操作提示并以非零码退出
///
/// 服务运行期间 redb 被独占加锁，此时执行子命令会失败，必须提示先停服务，
/// 否则旧版直接 panic，用户只看到一段 backtrace。
fn open_store(dir: &str) -> config::Store {
    match config::Store::load(dir) {
        Ok(store) => store,
        Err(e) => {
            eprintln!("错误: {e}");
            std::process::exit(1);
        }
    }
}

/// 读取一行终端输入（去除首尾空白），空输入报错退出
fn prompt_input(prompt: &str) -> String {
    print!("{prompt}");
    std::io::stdout().flush().unwrap();
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .unwrap_or_else(|e| panic!("读取输入失败: {e}"));
    let trimmed = line.trim().to_string();
    if trimmed.is_empty() {
        panic!("输入不能为空");
    }
    trimmed
}

/// 后台定时刷新令牌：阿里系（旧版/分享/开放平台）每 2 小时，139 每 12 小时。
/// 仅对已启用账号操作；单个账号失败只打印，不影响其他账号。
fn spawn_token_refresh(state: &AppState) {
    use crate::config::Credential;
    let st = state.clone();
    tokio::spawn(async move {
        const ALI_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2 * 3600);
        const P139_INTERVAL: std::time::Duration = std::time::Duration::from_secs(12 * 3600);
        let mut ali = tokio::time::interval(ALI_INTERVAL);
        ali.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut p139 = tokio::time::interval(P139_INTERVAL);
        p139.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ali.tick().await; // 首个 tick 立即返回，跳过（启动时不刷）
        p139.tick().await;
        loop {
            tokio::select! {
                _ = ali.tick() => refresh_accounts(&st, |kind| matches!(kind, "aliyundrive" | "aliyundrive_share" | "aliyundrive_open")).await,
                _ = p139.tick() => refresh_accounts(&st, |kind| kind == "pan139").await,
            }
        }
    });

    async fn refresh_accounts<F: Fn(&str) -> bool>(st: &AppState, want: F) {
        let accounts: Vec<(String, &'static str)> = {
            let data = st.store.data.lock().unwrap();
            data.accounts
                .iter()
                .filter(|a| a.enabled)
                .filter_map(|a| {
                    let kind = match &a.cred {
                        Credential::Yun139 { .. } => "pan139",
                        Credential::Aliyundrive { .. } => "aliyundrive",
                        Credential::AliyundriveShare { .. } => "aliyundrive_share",
                        Credential::AliyundriveOpen { .. } => "aliyundrive_open",
                        _ => "",
                    };
                    if kind.is_empty() {
                        None
                    } else {
                        Some((a.id.clone(), kind))
                    }
                })
                .collect()
        };
        for (id, kind) in accounts {
            if !want(kind) {
                continue;
            }
            let Ok(driver) = st.get_driver(&id).await else {
                continue;
            };
            if let Err(e) = driver.refresh_tokens().await {
                eprintln!("定时刷新令牌失败（{kind} {id}）: {e}");
            }
        }
    }
}
