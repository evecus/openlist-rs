# 统一构建入口：前端产物由 rust-embed 编译期嵌入，必须先构建前端再构建后端。
# 安装 just：https://github.com/casey/just#installation

# 列出所有命令
_default:
    @just --list

# 前端构建（CI 与本地统一入口）
web:
    cd web && npm install --no-audit --no-fund && npm run build

# 开发态：一条命令同时起前后端（Ctrl-C 一起停止）
# 用 shell 后台进程 + wait，不依赖 just 的 [parallel]（它只并行多个 recipe，不并行 recipe 内的行）
dev:
    #!/usr/bin/env bash
    trap 'kill $(jobs -p) 2>/dev/null' INT TERM
    cargo run -- -p 5299 &
    (cd web && npm run dev) &
    wait

# 开发态后端：对齐 vite 代理端口 5299
dev-backend:
    cargo run -- -p 5299

# 开发态前端：vite dev server，/api 代理到 5299
dev-web:
    cd web && npm run dev

# 构建 debug（前端 → 后端；额外参数透传给 cargo，如 just build --target xxx）
build *args:
    just web
    cargo build {{args}}

# 构建 release（前端 → 后端；额外参数透传给 cargo，如 just release --target xxx）
release *args:
    just web
    cargo build --release {{args}}

# 运行测试（额外参数透传给 cargo test）
test *args:
    cargo test --workspace {{args}}

# 代码检查（额外参数透传给 cargo clippy）
check *args:
    cargo clippy {{args}}

# 清理构建产物
clean:
    cargo clean
    rm -rf web/dist
