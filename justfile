# pluginkit 常用命令入口 —— `just` 列出全部 recipe
# 两个 crate 同号发布：just bump x.y.z 升版本号（只改文件，不提交），提交后 just publish
# cargo publish 一律带 --registry crates-io：本机 cargo 配置把 crates-io 换成了镜像源，不带的话 cargo 拒绝发布

set shell := ["bash", "-cu"]
set positional-arguments

root := justfile_directory()

# 默认：列出所有命令
default:
    @just --list

# ── 发布 ────────────────────────────────────────────────

# 两个 crate 一起升版本号并刷新 Cargo.lock（只改文件，不提交）；just bump 0.1.3
bump new_version:
    #!/usr/bin/env bash
    set -euo pipefail
    cd "{{ root }}"
    v="$1"
    if [[ ! "$v" =~ ^[0-9]+\.[0-9]+\.[0-9]+([-.+][0-9A-Za-z.-]+)*$ ]]; then
        echo "版本号格式不对：$v" >&2
        exit 1
    fi
    NEW="$v" perl -0pi -e 's/(\[workspace\.package\]\nversion = ")[^"]*/${1}$ENV{NEW}/' Cargo.toml
    NEW="$v" perl -pi -e 's/^(pluginkit = \{ path = "\.\.\/pluginkit", version = ")[^"]*"/$1$ENV{NEW}"/' crates/pluginkit-gpui/Cargo.toml
    [[ "$(awk '/^\[workspace\.package\]/{f=1; next} f && /^version *=/{print $3; exit}' Cargo.toml)" == "\"$v\"" ]] || { echo "根 Cargo.toml 的 [workspace.package] 下没改到 version = \"$v\"" >&2; exit 1; }
    grep -q -x -F "pluginkit = { path = \"../pluginkit\", version = \"$v\" }" crates/pluginkit-gpui/Cargo.toml || { echo "pluginkit-gpui/Cargo.toml 里没改到对 pluginkit 的版本要求" >&2; exit 1; }
    cargo update --workspace
    git diff --stat

# 统一发布：publish-check → publish-core → publish-gpui，任一步失败即停；第 2 步失败后可单独重跑 just publish-gpui
publish: publish-check publish-core publish-gpui

# 发布前自查：版本号统一 → 没有未提交的改动 → pluginkit 按发布形态 dry-run（不上传）→ 全部特性的测试
publish-check:
    #!/usr/bin/env bash
    set -euo pipefail
    cd "{{ root }}"
    workspace=$(awk '/^\[workspace\.package\]/{f=1; next} f && /^version *=/{gsub(/"/, "", $3); print $3; exit}' Cargo.toml)
    required=$(awk -F'"' '/^pluginkit = \{/{print $4}' crates/pluginkit-gpui/Cargo.toml)
    if [[ "$required" != "$workspace" ]]; then
        echo "版本号不统一：workspace 是 ${workspace}，pluginkit-gpui 要求 pluginkit ${required}（just bump ${workspace} 可对齐）" >&2
        exit 1
    fi
    if [ -n "$(git status --porcelain --untracked-files=no)" ]; then
        echo "有未提交的改动，两个 crate 都要提交后再发布：" >&2
        git status --short --untracked-files=no >&2
        exit 1
    fi
    cargo publish -p pluginkit --dry-run --registry crates-io
    cargo test --workspace --all-features --locked

# 统一发布第 1 步：发 pluginkit。cargo 会等 crates.io 上能查到这个版本才返回，镜像索引还要再晚一点
publish-core:
    cd "{{ root }}" && cargo publish -p pluginkit --registry crates-io

# 统一发布第 2 步：发 pluginkit-gpui。它的发布验证要经本机索引源解析到新版 pluginkit，镜像同步慢就等 10 秒重试（最多 3 分钟），其它错误直接退出
publish-gpui:
    #!/usr/bin/env bash
    set -euo pipefail
    cd "{{ root }}"
    log=$(mktemp)
    trap 'rm -f "$log"' EXIT
    for attempt in {1..18}; do
        if cargo publish -p pluginkit-gpui --registry crates-io 2>&1 | tee "$log"; then
            exit 0
        fi
        if ! grep -q -E 'failed to select a version for the requirement .pluginkit|no matching package named .pluginkit' "$log"; then
            exit 1
        fi
        echo "索引源里还没有新版 pluginkit（第 $attempt 次），10 秒后重试"
        sleep 10
    done
    echo "等了 3 分钟索引源里仍没有新版 pluginkit：确认 just publish-core 成功后，稍后重跑 just publish-gpui" >&2
    exit 1
