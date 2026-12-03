//! cli-run：插件 headless 运行器（devtools P0-A）。
//!
//! 不启动 GUI：加载插件 → 注入 mock UI / 可选真实 HTTP 任务执行器 →
//! 按序执行 CLI 动作（调用函数/命令/hook/渲染页面）→ 泵任务 →
//! 打印全部日志 → 以结构化退出码收尾。秒级"改脚本→跑→看日志"闭环，
//! 也是 CI 里跑插件回归的基础。
//!
//! 用法：
//! ```text
//! cargo run -p pluginkit --example cli_run -- <plugin_dir> [动作/选项...]
//!
//! 动作（按出现顺序执行，可多次）：
//!   --list                    打印注册表快照（菜单/命令/页面/modal/hook）
//!   --call <fn> [json...]     直接调用插件函数
//!   --command <name> [json...] 调经 register_command 注册的命令
//!   --hook <event> [json]     投递 hook 事件（定向事件投给本插件，其余广播）
//!   --page <id>               渲染声明的 Page（打印 UI 描述树 JSON）
//!   --modal <id>              渲染声明的 modal（打印 UI 描述树 JSON）
//!
//! 选项：
//!   --net                     挂真实 HttpTaskRunner（task_run("http") 真出网）
//!   --host <pluginkit-host.toml>  宿主描述文件（登记宿主自己的权限）；不给则
//!                             从插件目录向上自动找
//!   --timeout <ms>            单次调用墙钟（默认 500）
//!   --task-wait <ms>          任务泵静默判定时长（默认 3000）
//!   --json                    机器可读输出（CI 消费）
//!
//! 退出码：0 成功；1 用法/加载失败；2 动作执行失败。
//!
//! 示例：
//!   cargo run -p pluginkit --example cli_run -- examples/demo-plugin --list
//!   cargo run -p pluginkit --example cli_run -- examples/demo-plugin \
//!       --net --call fetch_games "https://httpbin.org"
//! ```

use std::time::{Duration, Instant};

use pluginkit::{
    BreakerConfig, PluginError, PluginHost, SandboxPolicy, TaskOutcome, TaskRunner, UiDelegate,
};

// ---------------------------------------------------------------------------
// CLI 解析（手写，零第三方依赖）
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum Action {
    List,
    Call { fn_name: String, args: Vec<String> },
    Command { name: String, args: Vec<String> },
    Hook { event: String, payload: String },
    Page { id: String },
    Modal { id: String },
}

struct Args {
    plugin_dir: String,
    actions: Vec<Action>,
    /// --handler <权限>:<名字> <json响应>：注册 canned 宿主 handler
    /// （加载前注入，插件 plugin_init/page 渲染里的 host_call 才能跑通
    /// ——宿主自定义 handler 本来在宿主进程里，headless 这里给假数据）。
    handlers: Vec<(String, String, String)>,
    net: bool,
    /// --host <文件>：宿主描述文件（pluginkit-host.toml）。不给则从插件目录
    /// 向上找——登记宿主自己的权限，申请了它们的插件不会被告「未知权限」。
    host: Option<String>,
    timeout_ms: u64,
    task_wait_ms: u64,
    json: bool,
}

fn usage() -> ! {
    eprintln!(
        "用法: cargo run -p pluginkit --example cli_run -- <plugin_dir> \
         [--list | --call <fn> [json...] | --command <name> [json...] | \
         --hook <event> [json] | --page <id> | --modal <id>] \
         [--handler <权限>:<名字> <json响应>] [--net] [--host <pluginkit-host.toml>] \
         [--timeout ms] [--task-wait ms] [--json]"
    );
    std::process::exit(1);
}

fn parse_args() -> Args {
    let mut argv = std::env::args().skip(1).peekable();
    let Some(plugin_dir) = argv.next() else {
        usage();
    };
    let mut out = Args {
        plugin_dir,
        actions: Vec::new(),
        handlers: Vec::new(),
        net: false,
        host: None,
        timeout_ms: 500,
        task_wait_ms: 3000,
        json: false,
    };
    // 取 token；跳过 flag 的场景由 peek + next 协调（peekable 可回推）
    let next_flag = |argv: &mut std::iter::Peekable<std::iter::Skip<std::env::Args>>| -> String {
        match argv.next() {
            Some(t) => t,
            None => usage(),
        }
    };
    // 连续取到下一个 --flag 为止的 token 序列（JSON 参数逐个给）
    let take_tokens =
        |argv: &mut std::iter::Peekable<std::iter::Skip<std::env::Args>>| -> Vec<String> {
            let mut v = Vec::new();
            while let Some(t) = argv.peek() {
                if t.starts_with("--") {
                    break;
                }
                v.push(argv.next().unwrap());
            }
            v
        };

    while let Some(tok) = argv.next() {
        match tok.as_str() {
            "--list" => out.actions.push(Action::List),
            "--handler" => {
                // head: <权限>:<名字>；tail[0]：canned JSON 响应（忽略参数，
                // 同名 mock 对一切 payload 返回同一份数据——够页面渲染用）
                let head = next_flag(&mut argv);
                let json = match argv.next() {
                    Some(j) if !j.starts_with("--") => j,
                    _ => usage(),
                };
                let Some((perm, name)) = head.split_once(':') else {
                    eprintln!("--handler 的目标是 <权限>:<名字>，如 platform:platform_dirs");
                    usage();
                };
                out.handlers
                    .push((perm.to_string(), name.to_string(), json));
            }
            "--call" | "--command" | "--hook" | "--page" | "--modal" => {
                let head = next_flag(&mut argv);
                let tail = take_tokens(&mut argv);
                match tok.as_str() {
                    "--call" => out.actions.push(Action::Call {
                        fn_name: head,
                        args: tail,
                    }),
                    "--command" => out.actions.push(Action::Command {
                        name: head,
                        args: tail,
                    }),
                    "--hook" => {
                        if tail.len() > 1 {
                            eprintln!("--hook 只接受一个 JSON payload");
                            usage();
                        }
                        out.actions.push(Action::Hook {
                            event: head,
                            payload: tail.into_iter().next().unwrap_or_else(|| "{}".into()),
                        })
                    }
                    "--page" => out.actions.push(Action::Page { id: head }),
                    "--modal" => out.actions.push(Action::Modal { id: head }),
                    _ => unreachable!(),
                }
            }
            "--net" => out.net = true,
            "--host" => out.host = Some(next_flag(&mut argv)),
            "--timeout" => {
                out.timeout_ms = next_flag(&mut argv).parse().unwrap_or_else(|_| usage());
            }
            "--task-wait" => {
                out.task_wait_ms = next_flag(&mut argv).parse().unwrap_or_else(|_| usage());
            }
            "--json" => out.json = true,
            other => {
                eprintln!("未知参数 {other:?}");
                usage();
            }
        }
    }
    if out.actions.is_empty() {
        // 没给动作 = 只加载 + 跑 plugin_init（最小冒烟）
        out.actions.push(Action::List);
    }
    out
}

// ---------------------------------------------------------------------------
// CLI 侧宿主注入：no-op UI（记录请求）+ 可选真实 HTTP 任务执行器
// ---------------------------------------------------------------------------

struct CliUi;
impl UiDelegate for CliUi {
    fn open_modal(&self, plugin_id: &str, modal_id: &str) {
        eprintln!("[ui] {plugin_id} 请求打开 modal {modal_id:?}");
    }
    fn toast(&self, plugin_id: &str, level: &str, message: &str) {
        eprintln!("[ui] {plugin_id} toast[{level}] {message}");
    }
    fn close_modal(&self, plugin_id: &str, modal_id: &str) {
        eprintln!("[ui] {plugin_id} 关闭 modal {modal_id:?}");
    }
    fn open_page(&self, plugin_id: &str, page_id: &str) {
        eprintln!("[ui] {plugin_id} 请求打开 page {page_id:?}");
    }
    fn close_page(&self, plugin_id: &str, page_id: &str) {
        eprintln!("[ui] {plugin_id} 关闭 page {page_id:?}");
    }
}

/// 未启用 --net 时的占位执行器：让 task_run 的失败语义在 CLI 里可见。
struct NoNetRunner;
impl TaskRunner for NoNetRunner {
    fn run(
        &self,
        _kind: &str,
        _payload: &serde_json::Value,
    ) -> Result<serde_json::Value, serde_json::Value> {
        Err("CLI 未启用 --net，没有真实任务执行器".into())
    }
    fn supports(&self, kind: &str) -> bool {
        eprintln!("[task] {kind:?} 被拒绝（CLI 未启用 --net）");
        false
    }
}

// ---------------------------------------------------------------------------
// 输出层：人类可读 / JSON 双通道
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Report {
    logs: Vec<serde_json::Value>,
    calls: Vec<serde_json::Value>,
}

impl Report {
    fn log(&mut self, level: &str, plugin: &str, msg: &str) {
        eprintln!("[{level}] [{plugin}] {msg}");
        self.logs
            .push(serde_json::json!({"level": level, "plugin": plugin, "message": msg}));
    }
}

fn main() {
    let args = parse_args();
    let policy = SandboxPolicy {
        call_timeout: Some(Duration::from_millis(args.timeout_ms)),
        ..SandboxPolicy::default()
    };
    let mut host = PluginHost::new(policy.clone(), BreakerConfig::default());

    // 宿主描述文件：显式 --host，否则从插件目录向上找 pluginkit-host.toml。
    let descriptor: Result<Option<(std::path::PathBuf, pluginkit::HostDescriptor)>, String> =
        match &args.host {
            Some(path) => std::fs::read_to_string(path)
                .map_err(|e| format!("宿主描述文件 {path} 读取失败: {e}"))
                .and_then(|src| {
                    pluginkit::HostDescriptor::parse(&src)
                        .map_err(|e| format!("宿主描述文件 {path} {e}"))
                })
                .map(|descriptor| Some((std::path::PathBuf::from(path), descriptor))),
            None => pluginkit::HostDescriptor::discover(std::path::Path::new(&args.plugin_dir))
                .map_err(|e| format!("宿主描述文件无效: {e}")),
        };
    let descriptor = match descriptor {
        Ok(descriptor) => descriptor,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    if let Some((path, descriptor)) = &descriptor {
        host.install_host_descriptor(descriptor);
        eprintln!("宿主描述: {}", path.display());
    }

    // --handler：加载前注入 canned 宿主 handler（plugin_init 可能就查）
    for (perm, name, json) in &args.handlers {
        let canned: serde_json::Value =
            serde_json::from_str(json).unwrap_or_else(|_| serde_json::Value::String(json.clone()));
        host.set_host_handler(
            name,
            perm,
            std::sync::Arc::new(move |_pid: &str, _payload: &serde_json::Value| Ok(canned.clone())),
        );
    }

    // UI 委托须在加载前注册（ui_* 宿主函数按条件存在）
    host.set_ui_delegate(std::sync::Arc::new(CliUi));
    host.set_task_runner(std::sync::Arc::new(NoNetRunner));

    // 加载（manifest 解析 / 编译 / plugin_init 任一步失败 → exit 1）
    let plugin_id = match host.load_dir(std::path::Path::new(&args.plugin_dir)) {
        Ok(id) => id,
        Err(e) => {
            eprintln!("加载失败: {e}");
            std::process::exit(1);
        }
    };
    eprintln!("已加载插件 {plugin_id}（来自 {}）", args.plugin_dir);

    // --net：换真实 HTTP 执行器（含 net_urls 白名单门）
    if args.net {
        #[cfg(feature = "http")]
        {
            host.set_task_runner(std::sync::Arc::new(pluginkit::HttpTaskRunner::default()));
        }
        #[cfg(not(feature = "http"))]
        {
            eprintln!("--net 需要开启 pluginkit 的 http feature");
            std::process::exit(1);
        }
    }

    let mut report = Report::default();
    let mut failed = false;

    for action in &args.actions {
        let r = run_action(&mut host, &plugin_id, action, &mut report);
        if let Err(e) = r {
            eprintln!("动作 {action:?} 失败: {e}");
            report
                .calls
                .push(serde_json::json!({"action": format!("{action:?}"), "ok": false, "error": e.to_string()}));
            failed = true;
            break; // 首个失败即停：后面的动作多半依赖前面
        }
        // 每个动作后泵任务：等 on_task_done 回投链走完
        pump_tasks(&mut host, args.task_wait_ms, &mut report);
    }

    // 日志收集（含加载期）
    for entry in host.drain_logs() {
        let level = match entry.level {
            pluginkit::LogLevel::Info => "INFO",
            pluginkit::LogLevel::Warn => "WARN",
            pluginkit::LogLevel::Error => "ERROR",
        };
        report.log(level, &entry.plugin_id, &entry.message);
    }

    if args.json {
        println!(
            "{}",
            serde_json::json!({
                "plugin": plugin_id,
                "ok": !failed,
                "calls": report.calls,
                "logs": report.logs,
            })
        );
    }

    std::process::exit(if failed { 2 } else { 0 });
}

fn run_action(
    host: &mut PluginHost,
    _plugin_id: &str,
    action: &Action,
    report: &mut Report,
) -> Result<(), PluginError> {
    fn parse_json_args(raw: &[String]) -> Result<Vec<serde_json::Value>, PluginError> {
        raw.iter()
            .map(|s| {
                serde_json::from_str(s)
                    .map_err(|e| PluginError::Manifest(format!("参数不是合法 JSON: {s:?}: {e}")))
            })
            .collect()
    }
    fn show(ok: &str, v: serde_json::Value) {
        println!(
            "{ok} = {}",
            serde_json::to_string_pretty(&v).unwrap_or_default()
        );
    }

    match action {
        Action::List => {
            let reg = host.registry_snapshot();
            println!("== 注册表快照 ==");
            for c in reg.commands() {
                println!("command   {:<18} → {}::{}", c.name, c.plugin_id, c.fn_name);
            }
            for m in reg.menus() {
                println!(
                    "menu      {:<18} → {}::{}{}",
                    m.path,
                    m.plugin_id,
                    m.fn_name,
                    if m.tray { " [tray]" } else { "" }
                );
            }
            for p in reg.panels() {
                println!("panel     {:<18} → {}::{}", p.id, p.plugin_id, p.render_fn);
            }
            for m in reg.modals() {
                println!("modal     {:<18} → {}::{}", m.id, m.plugin_id, m.open_fn);
            }
            for p in reg.pages() {
                println!("page      {:<18} → {}::{}", p.id, p.plugin_id, p.open_fn);
            }
            for cm in reg.context_menus() {
                println!(
                    "ctx-menu  {:<18} → {}::{}",
                    cm.label, cm.plugin_id, cm.fn_name
                );
            }
            for h in reg.hooks() {
                println!("hook      {:<18} → {}::{}", h.event, h.plugin_id, h.fn_name);
            }
            Ok(())
        }
        Action::Call { fn_name, args } => {
            let jargs = parse_json_args(args)?;
            let v = host.call_plugin_fn(_plugin_id, fn_name, &jargs)?;
            report.calls.push(serde_json::json!({
                "action": "call", "fn": fn_name, "ok": true, "value": v
            }));
            show(fn_name, v);
            Ok(())
        }
        Action::Command { name, args } => {
            let jargs = parse_json_args(args)?;
            let v = host.call_command(name, &jargs)?;
            report.calls.push(serde_json::json!({
                "action": "command", "name": name, "ok": true, "value": v
            }));
            show(name, v);
            Ok(())
        }
        Action::Hook { event, payload } => {
            let p: serde_json::Value = serde_json::from_str(payload)
                .map_err(|e| PluginError::Manifest(format!("--hook payload 不是合法 JSON: {e}")))?;
            // 定向事件（ui_event 等）投给当前加载的这个插件，其余广播
            let outcomes = match host.hook_scope(event) {
                Some(pluginkit::HookScope::Addressed) => host.call_hook_to(_plugin_id, event, p),
                _ => host.call_hook(event, p),
            };
            let vals: Vec<serde_json::Value> = outcomes
                .iter()
                .map(|o| match &o.result {
                    Ok(v) => serde_json::json!({"plugin": o.plugin_id, "ok": true, "value": v}),
                    Err(e) => serde_json::json!({"plugin": o.plugin_id, "ok": false, "error": e.to_string()}),
                })
                .collect();
            report.calls.push(
                serde_json::json!({"action": "hook", "event": event, "ok": true, "outcomes": vals}),
            );
            println!("{event} → {} 个订阅者", vals.len());
            Ok(())
        }
        Action::Page { id } => {
            let Some(page) = host.page_of(id) else {
                return Err(PluginError::FnMissing(format!("page {id:?} 未声明")));
            };
            let v = host.call_plugin_fn(&page.plugin_id, &page.open_fn, &[])?;
            report.calls.push(serde_json::json!({
                "action": "page", "id": id, "ok": true, "tree": v
            }));
            show(&format!("page {id} 描述树"), v);
            Ok(())
        }
        Action::Modal { id } => {
            let Some(m) = host.modal_of(id) else {
                return Err(PluginError::FnMissing(format!("modal {id:?} 未声明")));
            };
            let v = host.call_plugin_fn(&m.plugin_id, &m.open_fn, &[])?;
            report.calls.push(serde_json::json!({
                "action": "modal", "id": id, "ok": true, "tree": v
            }));
            show(&format!("modal {id} 描述树"), v);
            Ok(())
        }
    }
}

/// 任务泵：复刻宿主主循环语义。循环 poll_tasks 直到回投链静默
/// （连续 quiet 期无新 outcome）或总时长到 task_wait 上限。
fn pump_tasks(host: &mut PluginHost, task_wait_ms: u64, report: &mut Report) {
    let quiet = Duration::from_millis(400); // 单轮回投静默判定
    let deadline =
        Instant::now() + Duration::from_millis(task_wait_ms.max(quiet.as_millis() as u64));
    let mut last = Instant::now();
    loop {
        let outcomes: Vec<TaskOutcome> = host.poll_tasks();
        if !outcomes.is_empty() {
            last = Instant::now();
            for o in &outcomes {
                let head = if o.ok { "ok" } else { "fail" };
                eprintln!(
                    "[task] #{} {head} {} = {}",
                    o.task_id,
                    o.kind,
                    serde_json::to_string(&o.value).unwrap_or_default()
                );
                report.calls.push(serde_json::json!({
                    "action": "task_done", "task_id": o.task_id, "kind": o.kind,
                    "ok": o.ok, "value": o.value
                }));
            }
        }
        if last.elapsed() >= quiet || Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}
