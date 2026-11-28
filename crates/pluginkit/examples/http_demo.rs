//! HTTP 插件端到端演示。
//!
//! 链路：本地假 API 服务（TcpListener 裸 HTTP）→ demo 插件
//! `task_run("http", …)` → [`HttpTaskRunner`] 后台线程按策略抓取 →
//! `on_task_done` 回投 → 脚本解析 JSON + toast + storage 落地。
//!
//! 同时演示策略白名单：插件故意去抓一个不在白名单的域名，
//! 请求在连接前被拒绝（不会发出任何网络包）。
//!
//! 运行：`cargo run -p pluginkit --example http_demo`

use std::io::{Read, Write};
use std::time::Duration;

use pluginkit::net::HttpTaskRunner;
use pluginkit::plugin::UiDelegate;
use pluginkit::{BreakerConfig, PluginHost, SandboxPolicy};

/// 本地假 API：GET /api/games → JSON 游戏列表。
fn serve_fake_api() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1");
    let port = listener.local_addr().expect("addr").port();
    let body = serde_json::json!({
        "games": [
            { "name": "Super AnyEmu World", "year": 1985 },
            { "name": "Rhai Fighter II", "year": 1991 },
            { "name": "Netroom Kart", "year": 1992 },
        ]
    })
    .to_string();
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf); // 读掉请求头（demo 不解析）
            let _ = stream.write_all(response.as_bytes());
        }
    });
    port
}

/// UiDelegate：toast 直接打印到终端。
struct PrintUi;
impl UiDelegate for PrintUi {
    fn open_modal(&self, _plugin_id: &str, _modal_id: &str) {}
    fn close_modal(&self, _plugin_id: &str, _modal_id: &str) {}
    fn toast(&self, plugin_id: &str, level: &str, message: &str) {
        println!("🎬 toast [{level}] ({plugin_id}): {message}");
    }
}

fn main() {
    // 宿主策略：出站白名单只放本机假 API（SandboxPolicy.net_http）。
    let policy = SandboxPolicy {
        net_http: pluginkit::policy::SandboxPolicy::default()
            .net_http
            .with_allowed_hosts(["127.0.0.1"]),
        ..SandboxPolicy::default()
    };

    let host = PluginHost::new(policy.clone(), BreakerConfig::default());
    host.set_ui_delegate(std::sync::Arc::new(PrintUi));
    // 任务执行器装上 HTTP 抓取（策略与宿主同源：同一份 net_http）
    host.set_task_runner(std::sync::Arc::new(HttpTaskRunner::new(
        policy.net_http.clone(),
    )));

    let plugin_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/demo-plugin");
    let plugin_id = host.load_dir(&plugin_dir).expect("加载 demo 插件");
    println!("✅ 插件已加载: {plugin_id}");

    // 安装确认视图：真实安装器（anyemu PluginCenter）在装/启用前应把
    // 权限 + 网络声明清单展示给用户。这里打印等价内容。
    let manifest = host.manifest_of(&plugin_id).expect("manifest");
    println!("📦 安装确认 —— 权限: {}", manifest.permissions.join(", "));
    if manifest.net_urls().is_empty() {
        println!("🌐 网络声明: （未声明，仍受宿主出站策略约束）");
    } else {
        println!("🌐 网络声明 —— 该插件将访问:");
        for u in manifest.net_urls() {
            println!("     · {u}");
        }
    }
    println!();

    // 1) 正常抓取：走完 task_run → 后台 HTTP → on_task_done 全链路
    let port = serve_fake_api();
    let base = format!("http://127.0.0.1:{port}");
    host.call_plugin_fn(&plugin_id, "fetch_games", &[serde_json::json!(base)])
        .expect("fetch_games");

    // 2) 失败回投演示：声明内、策略内，但目标端口不可达 → on_task_done 失败分支
    host.call_plugin_fn(&plugin_id, "fetch_unreachable", &[])
        .expect("fetch_unreachable");

    // 3) 声明演示：URL 在宿主白名单内但不在插件 net_urls 声明里
    //    （声明只覆盖 /api/*）——提交点同步报错，请求根本不会发出。
    match host.call_plugin_fn(&plugin_id, "fetch_out_of_scope", &[serde_json::json!(base)]) {
        Ok(_) => println!("⚠️ 越界请求竟然提交成功了"),
        Err(e) => println!("🛡  net_urls 声明拦截（同步报错，未发出请求）:\n     {e}\n"),
    }

    // 3) 主线程轮询回投（真实宿主挂在 UI 帧循环/空闲钩子上）
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let outcomes = host.poll_tasks();
        if !outcomes.is_empty() {
            for o in &outcomes {
                println!(
                    "⏱  task #{} ({}) {}",
                    o.task_id,
                    o.kind,
                    if o.ok { "成功" } else { "失败" }
                );
            }
            // 两个任务（成功 + 被拒）都回来就收工
            if host.poll_tasks().is_empty() && host.storage_snapshot().len() >= 3 {
                break;
            }
        }
        if std::time::Instant::now() > deadline {
            println!("⚠️ 超时退出（任务未全部完成）");
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    println!("\n📋 插件日志:");
    for log in host.take_logs() {
        println!("  [{:?}] {}", log.level, log.message);
    }
    println!("\n💾 插件 storage:");
    for ((pid, key), value) in host.storage_snapshot() {
        println!("  {pid}/{key} = {value}");
    }
}
