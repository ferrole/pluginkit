# pluginkit

**pluginkit** is a plugin system for Rust applications. Plugins are [Rhai](https://crates.io/crates/rhai) scripts that run in a sandbox and declare, in a manifest, which capabilities they need. The application that embeds the engine (the host) decides what to expose and what to do with what plugins register. The core crate has no GUI dependency; `pluginkit-gpui` is the binding that renders plugin-built UI in GPUI. The reference host anyemu builds its plugin system on it.

- **Permission-gated script API**: a host function the plugin did not ask for does not exist in its engine.
- **Sandbox**: operation and size limits, a wall-clock timeout per call, modules blocked, `eval` disabled.
- **Circuit breaker**: a plugin that keeps failing is disabled automatically, and a script error never crashes the host.
- **Host extensions**: `host_call` handlers, background task runners, native Rhai engine hooks, custom storage backends.
- **Distribution**: source plugins, or ed25519-signed grain bytecode packages that ship without the source.

```toml
[dependencies]
pluginkit = "0.3"       # engine core
pluginkit-gpui = "0.3"  # optional: GPUI binding
```

The full documentation below is in Chinese.

---

## 简介

pluginkit 是一套给 Rust 应用用的插件系统。插件用 Rhai 脚本写，在沙箱里运行；嵌入引擎的应用叫宿主，开放哪些能力、插件登记的内容怎么用，都由宿主决定。核心 crate 不依赖任何 GUI 框架，GPUI 的绑定单独放在 `pluginkit-gpui`。参考宿主是 anyemu。

## 三个 crate

| crate | 作用 | 依赖 |
| --- | --- | --- |
| [`pluginkit`](crates/pluginkit) | 引擎核心：加载/卸载/热重载、扩展点注册表、权限与沙箱、错误熔断、存储、后台任务、grain 分发与 ed25519 签名 | 可选 feature：`http`（[rhai-httpx](https://crates.io/crates/rhai-httpx)，默认开启）；其它 Rhai 包（如 [rhai-scraper](https://crates.io/crates/rhai-scraper)）由宿主经 `add_package` / `add_package_gated` 按需注册 |
| [`pluginkit-build`](crates/pluginkit-build) | 插件工具：脚手架、加载前体检、grain 编译与打包、安装、列出和试运行。既是库，也带同名的命令行 `pluginkit-build` | `pluginkit` |
| [`pluginkit-gpui`](crates/pluginkit-gpui) | GPUI 绑定：把插件产出的 UI 描述树渲染成 gpui 元素，把交互事件回投给插件；附带停靠布局、菜单、托盘和日志视图 | `pluginkit`、[gpui-kit](https://crates.io/crates/gpui-kit) 0.12 |

## 从 crates.io 使用

```toml
[dependencies]
pluginkit = "0.3"        # 引擎核心，不带界面依赖
pluginkit-gpui = "0.3"   # 需要界面时再加
```

只要引擎、不要界面，只加第一行。`pluginkit` 默认开启 `http`（`HttpTaskRunner` / `rhai-httpx`），不需要时可以关闭：

```toml
pluginkit = { version = "0.3", default-features = false }
```

其它 Rhai 包（例如 `rhai-scraper`）由宿主自己加依赖，加载插件前调 `host.add_package(...)` 或 `host.add_package_gated("权限", ...)` 注册。

需要系统托盘时打开 `pluginkit-gpui` 的 `tray` feature：

```toml
pluginkit-gpui = { version = "0.3", features = ["tray"] }
```

要在宿主里直接做插件的加载前体检、安装和列出，加 `pluginkit-build`。它的逻辑都在库里，返回结构化的结果；命令行只是加上参数解析和打印：

```toml
pluginkit-build = "0.3"  # 插件工具：check / install / list_installed / new_plugin 等
```

```rust,ignore
use pluginkit_build::{check, CheckOptions};

let report = check(plugin_dir, CheckOptions::default());
if report.has_errors() {
    println!("{}", report.summary());
}
for item in &report.items {
    println!("{item}");
}
```

## 最小示例

宿主建一个 `PluginHost`，加载一个申请了 `commands` 权限的插件，再调用它注册的命令：

```rust,ignore
use pluginkit::{BreakerConfig, PluginHost, SandboxPolicy};

let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
host.load_source_kdl(
    r#"id "hello"
       name "Hello"
       version "0.1.0"
       api_version 1
       permissions "commands""#,
    r#"fn plugin_init() { register_command("hi", "say_hi"); }
       fn say_hi() { "你好"; }"#,
).unwrap();

let v = host.call_command("hi", &[]).unwrap();
assert_eq!(v, serde_json::json!("你好"));
```

插件目录的布局、清单字段、脚本能用的函数、沙箱与签名，见 [pluginkit 的说明](crates/pluginkit)；描述树协议和 GPUI 接入步骤见 [pluginkit-gpui 的说明](crates/pluginkit-gpui)；插件工具的各个函数见 [pluginkit-build](crates/pluginkit-build)。

## 开发与测试

克隆仓库后，在根目录运行：

```sh
cargo test -p pluginkit
cargo test -p pluginkit-build
cargo test -p pluginkit-gpui
cargo clippy --workspace --all-targets
```

`pluginkit-gpui` 的测试使用 GPUI 无头测试窗口：不开可见窗口，但照常绘制，并注入真实的鼠标事件。这类测试面向 macOS，其他平台没有验证过。

## 示例

```sh
# 无界面运行器：加载插件、列注册表、调函数，不开 GUI
cargo run -p pluginkit --example cli_run -- crates/pluginkit/examples/demo-plugin --list
# 起一个本地假 API，演示后台抓取任务和结果回投
cargo run -p pluginkit --example http_demo
# 存储后端基准：MemoryStore 对 RedbStore
cargo run -p pluginkit --example storage_bench
# 示例宿主：面板停靠、modal、菜单、异步任务、热重载
cargo run -p pluginkit-gpui --example plugin_demo
cargo run -p pluginkit-gpui --example plugin_demo --features tray
```

## 最低 Rust 版本

三个 crate 的 `rust-version` 都是 1.100。这个下限来自 `pluginkit-gpui` 的 GPUI 依赖，`pluginkit` 核心与它对齐。

## 许可

MIT OR Apache-2.0，见 [LICENSE-MIT](LICENSE-MIT) 和 [LICENSE-APACHE](LICENSE-APACHE)。
