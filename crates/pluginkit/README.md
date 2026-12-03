# pluginkit

**pluginkit** is the GUI-agnostic core of a plugin system for Rust applications. Plugins are [Rhai](https://crates.io/crates/rhai) scripts. The host embeds a `PluginHost`, loads plugins from a directory or from source, and calls what they register. Every host function a script can call is gated by a permission declared in the plugin manifest: a function the plugin did not ask for does not exist in its engine.

- `PluginHost`: load, unload, reload and toggle plugins; call commands, plugin functions and hooks.
- Extension-point registry: commands, menus, tray items, panels, modals, pages, hooks, plus extension kinds the host defines.
- Sandbox policy and circuit breaker: resource limits, a timeout per call, automatic disable on repeated errors.
- Storage backends (memory, redb, JSON files, or your own) and background task runners.
- Distribution as source or as ed25519-signed grain bytecode, plus the `pluginkit-build` CLI.

```toml
[dependencies]
pluginkit = "0.2"
# Optional feature (enabled by default): `http` (HttpTaskRunner via rhai-httpx)
# pluginkit = { version = "0.2", default-features = false }
```

The full documentation below is in Chinese.

---

## 概览

pluginkit 不依赖任何 GUI 框架。`PluginHost` 是入口，插件的加载、卸载、热重载和启停，扩展点注册表，权限与沙箱策略，错误熔断，存储，后台任务都从它走。一个插件就是一个目录：`plugin.kdl`（或兼容写法 `plugin.toml`）清单加一个 Rhai 入口脚本。宿主只做三件事：建 `PluginHost`，登记自己要开放的能力，加载插件。

## 最小示例

宿主建一个 `PluginHost`，加载一个申请了 `commands` 权限的插件，再调用它注册的命令。从目录加载用 `load_dir`；加载时宿主执行脚本的 `plugin_init()`，注册都写在这个函数里：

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

## 插件清单 plugin.kdl

```kdl
id "http-demo"                   // 唯一标识
name "HTTP 抓取演示"
version "0.1.0"
api_version 1
entry "main.rhai"
permissions "tasks" "net" "storage" "ui"
net_urls "http://127.0.0.1:*/api/*"
author "pluginkit"
description "演示后台抓取任务和结果回投"

config {
    key "columns"
    type "int"
    default 6
    min 1
    max 12
    label "每行磁贴数"
}
```

| 字段 | 说明 |
| --- | --- |
| `id`、`name` | 唯一标识和显示名，都必填。`id` 用小写字母、数字、`-`、`_`，不超过 64 个字符 |
| `version` | 插件自己的版本，宿主只展示；缺省 `"0.1.0"` |
| `api_version` | 目前只接受 `1`，缺省也是 `1` |
| `entry` | 入口脚本，相对插件目录；缺省 `main.rhai` |
| `distribution` | `source`（缺省）或 `grain`，见下文 |
| `permissions` | 申请的权限，见下一节 |
| `net_urls` | 网络出站声明（glob）。非空时脚本只能访问匹配的地址，同时仍受宿主出站策略约束 |
| `config` | `config { … }` 配置项，块内字段：`key`、`type`（`bool` / `int` / `float` / `string` / `enum`）、`default`，可选 `label`、`description`、`min`、`max`、`options`。申请了 `config` 权限就要至少声明一项 |
| `author`、`description` | 展示用，可以省略 |

清单也可以写成 TOML，文件名换成 `plugin.toml`。两种写法字段同名同义，一个插件目录里只能有其中一个：

```toml
id = "http-demo"                   # 唯一标识
name = "HTTP 抓取演示"
version = "0.1.0"
api_version = 1
entry = "main.rhai"
permissions = ["tasks", "net", "storage", "ui"]
net_urls = ["http://127.0.0.1:*/api/*"]
author = "pluginkit"
description = "演示后台抓取任务和结果回投"

[[config]]
key = "columns"
type = "int"
default = 6
min = 1
max = 12
label = "每行磁贴数"
```

### 宿主自定义的清单段

宿主可以在 `plugin.kdl` 顶层放自己的数据块，pluginkit 不解释它，只原样保存。宿主在描述文件里认领节点名，插件在清单里使用它：

```toml
# pluginkit-host.toml
[[manifest_sections]]
name = "site"
```

```kdl
id "http-demo"
name "HTTP 抓取演示"
permissions "tasks" "net"

site "main" {                // 宿主认领的顶层节点
    kind "video"
    fields {
        title "标题"
    }
}
```

`install_host_descriptor` 之后，宿主装载、安装、验签解析清单时都认领这个名字，`host.manifest_of(id)` 拿到的清单里 `manifest.section("site")` 是这个节点的源码原文（从节点名到子节点块的 `}`，前导注释和换行不在内），宿主用自己的 KDL 解析器读它，报错带真实的行号。三条规则：

- **只认领的名字**：没在 `[[manifest_sections]]` 里声明的顶层节点照旧报「未知字段」，写错名字不会悄悄放行；同一个名字写两次报「写了两次」；认领的名字不能和内置字段重名。
- **原样保存**：节点的源码一字不动。`pluginkit-build pack` 出包时 KDL 清单里的段原样写回，签名盖住它。
- **只有 KDL 写法**：`plugin.toml` 带不了清单段，写了 `[[sections]]` 直接报错。

没有宿主在手时（打包、签发、静态工具），把段名传给带 `_with_sections` 的入口：`PluginManifest::parse_kdl_with_sections`、`parse_named_with_sections`、`read_dir_manifest_with_sections`、`sign_dir_with_sections`、`verify_dir_with_sections`、`pack_grain_zip_with_sections`。不带段名的同名函数一律不认领。

## 脚本能用什么

每个权限对应一组函数，清单里申请了才存在：

| 权限 | 脚本函数 |
| --- | --- |
| `commands` | `register_command`、`unregister_command` |
| `menu` | `register_menu`、`unregister_menu`、`register_context_menu`、`unregister_context_menu` |
| `tray` | `register_tray_item`、`unregister_tray_item` |
| `panel` | `register_panel`、`unregister_panel` |
| `modal` | `register_modal`、`unregister_modal`、`ui_open_modal`、`ui_close_modal` |
| `page` | `register_page`、`unregister_page`、`ui_open_page`、`ui_close_page` |
| `chrome` | `register_game_chrome`、`unregister_game_chrome` |
| `hooks` | `register_hook`、`unregister_hook` |
| `storage` | `storage_set`、`storage_get`、`storage_get_or`、`storage_delete`、`storage_keys`、`storage_clear` |
| `config` | `config_get`、`config_set`、`config_all`、`config_reset` |
| `tasks` | `task_run`、`task_pending`、`task_cancel` |
| `net` | 不提供函数；`task_run("http", …)` 另外需要它 |
| `files` | `file_write_b64`、`file_read_b64`、`file_meta`、`file_delete`、`file_list`、`file_copy` |
| `library` | `register_library_view`、`unregister_library_view`，同时需要 `ui` |
| `ui` | `ui_toast`、`ui_toast_actions`、`ui_refresh` |

每个 `register_*` 都有对应的 `unregister_*`，归同一个权限，只能撤销本插件的登记。界面和扩展点按登记时返回的 id 撤销，菜单和 hook 按登记时给的参数撤销；没摘到东西返回 `false`，不报错。`unregister_hook(event, fn)` 返回摘掉的条数。想原地更新一个登记，先撤销再登记。

不用申请的常驻函数：`log_info` / `log_warn` / `log_error` / `log_kv` 写日志，`json_parse` / `json_stringify` / `json_get` 处理 JSON，`re_match` / `re_find` / `re_replace` / `re_split` 是正则，另有 `now_ms`、`sha256_hex`、`crc32`、`register_extension`、`unregister_extension`、`unregister_extensions`。`host_call` 也常驻，每个具名处理器由宿主按权限登记。宿主还可以经 `add_package` / `add_package_gated` 注册外部 Rhai 包（例如 [rhai-scraper](https://crates.io/crates/rhai-scraper)）。

下面是演示插件 `http-demo` 的脚本节选。发起任务后立即返回，结果由宿主回投给 `on_task_done`：

```rhai
fn fetch_games(base_url) {
    let tid = task_run("http", #{
        method: "GET",
        url: base_url + "/api/games",
    });
    log_info("已发起抓取任务 #" + tid);
    tid;
}

// 任务回投入口：#{ task_id, ok, value | error }
fn on_task_done(result) {
    if result.ok {
        let data = json_parse(result.value.body);
        let count = len(data.games);
        ui_toast("ok", "抓取完成：拿到 " + count + " 个游戏");
        storage_set("last_fetch_count", count);
    } else {
        ui_toast("error", "抓取失败：" + result.error);
    }
}
```

`error` 可能是字符串，也可能是带 `code` 的对象；常驻函数 `err_code(result)` 从中取出机器可读的错误码，成功时返回空串。宿主给这类任务设了超时的话，到点没回结果时 `error.code` 是 `timeout`。

## 宿主接入

| 方法 | 作用 |
| --- | --- |
| `load_dir`、`load_source`、`load_source_kdl`、`load_manifest` | 从目录加载；从内存里的清单和脚本加载，清单是 TOML 字符串用 `load_source`，KDL 字符串用 `load_source_kdl`；从已解析的清单和目录加载 |
| `unload`、`disable`、`enable`、`reload_from_dir`、`reload_script` | 卸载、停用、启用、热重载 |
| `call_command`、`call_plugin_fn`、`call_hook` | 调用命令、调用插件函数、广播 hook 事件 |
| `call_plugin_fn_with` | 同上，但用调用方给的墙钟时间片：渲染这类跑在帧里的调用可以给更短的预算 |
| `call_plugin_fn_at` | 同上，但调用归属一个扩展点（界面 id 等）：出错只停这个扩展点，不停整个插件 |
| `tripped_sites`、`clear_tripped`、`site_error_count` | 查熔断中的扩展点、清掉它们（让它重试）、查某个扩展点在熔断窗口内错了几次 |
| `call_hook_to`、`declare_hook_event` | 定向投递 hook 事件；登记事件的投递范围（广播或定向） |
| `registry_snapshot`、`panels`、`pages`、`menus` 等 | 读取插件的登记内容 |
| `drain_events`、`take_logs`、`poll_tasks` | 取走装载事件、插件日志、后台任务结果 |
| `set_event_wake_fn` | 事件队列的唤醒回调：有事件入队就通知，没有帧循环的宿主不必轮询 `drain_events` |
| `call_stats` | 插件的调用统计，按函数给出调用次数、出错次数、累计和最长耗时 |
| `set_host_handler`、`add_engine_hook`、`add_package`、`add_package_gated` | 登记宿主能力：同步的 JSON 处理器，脚本用 `host_call` 调；Rhai 引擎钩子或外部 Rhai `Package`（可按权限门控） |
| `register_permission`、`register_extension_kind`、`register_extension_kind_with` | 声明宿主自己的权限和扩展点种类；后者可以要求多个权限、给 `opts` 声明 schema |
| `set_task_runner`、`add_task_runner`、`set_task_wake_fn` | 登记后台任务执行器；没有帧循环的宿主用唤醒回调 |
| `set_task_executor` | 换任务的后台执行器：默认一任务一线程，可换成线程池或 async 运行时 |
| `set_task_timeout` | 设 / 撤某类任务的超时；也可以写在宿主描述文件的 `[[tasks]]` 里 |
| `set_breaker_policy` | 换熔断策略：哪些错误计入、熔断后是否自动恢复 |
| `set_plugin_grants`、`plugin_grants`、`denied_permissions` | 授权集：引擎按「申请 ∩ 授权」构建，对已加载的插件立即生效 |
| `set_ui_delegate`、`set_files_root` | 界面回调；插件文件沙箱的根目录，不设则文件函数不注册 |
| `install_zip`、`install_zip_signed`、`install_zip_with`、`uninstall` | 从 zip 安装（验签跟随策略、强制验签、自定选项）；卸载并删除目录 |
| `set_install_limits`、`install_limits` | 安装包的解压限额：单文件、总量、条目数 |
| `set_image_roots`、`resolve_image`、`plugin_permissions` | 插件能显示的本地图片范围；判断某张图能不能给某插件显示；读插件当前生效的权限 |

宿主能力一律在加载插件之前登记。下面的策略在默认值上收紧了限额，并把出站网络限制在本机：

```rust,ignore
use std::sync::Arc;
use std::time::Duration;
use pluginkit::net::{HttpTaskRunner, HttpxPolicy};
use pluginkit::{BreakerConfig, PluginHost, SandboxPolicy, UiDelegate};

// 宿主的界面回调：这里只把 toast 打印到终端。
struct PrintUi;
impl UiDelegate for PrintUi {
    fn open_modal(&self, _: &str, _: &str) {}
    fn close_modal(&self, _: &str, _: &str) {}
    fn toast(&self, plugin_id: &str, level: &str, message: &str) {
        println!("[{level}] {plugin_id}: {message}");
    }
}

let policy = SandboxPolicy {
    max_operations: 100_000,
    max_string_size: 1_000,
    max_array_size: 1_000,
    max_call_levels: 16,
    call_timeout: Some(Duration::from_millis(100)),
    ..SandboxPolicy::default()
};
let host = PluginHost::new(policy, BreakerConfig::default());
host.set_ui_delegate(Arc::new(PrintUi));
let http_policy = HttpxPolicy::default()
    .with_min_interval_ms(250)
    .with_allowed_hosts(["127.0.0.1"]);
host.set_task_runner(Arc::new(HttpTaskRunner::new(http_policy)));

// 一个目录一个插件：plugin.kdl + main.rhai
let plugin_id = host.load_dir(std::path::Path::new("plugins/http-demo")).expect("加载插件");
```

能跑的完整版本见仓库里的 `http_demo` 示例。另外几种扩展方式：

- `set_host_handler(名字, 权限, 处理器)` 登记同步查询，脚本侧写 `host_call(名字, payload)`，进出都是 JSON，不需要额外依赖。
- `add_package(pkg)` / `add_package_gated(权限, pkg)` 注册外部 Rhai `Package`（如 `rhai_scraper::ScraperPackage`），无需手写钩子闭包。
- `add_engine_hook` 注册原生函数。钩子签名是 `Fn(&mut rhai::Engine, &EngineCtx)`，`ctx.permissions` 是该插件申请的权限集，照它门控。这条路要求宿主直接依赖 `rhai`，pluginkit 不导出它。
- 宿主的契约写在 `pluginkit-host.toml` 里，用 `install_host_descriptor` 登记进宿主。权限和 hook 事件的投递范围登记后生效；任务类型、`host_call` 处理器和 `x_*` 节点记下名字，脚本用到而宿主没接时，报错能分清是没声明还是声明了没接。`pluginkit-build check` 从插件目录向上找到这个文件，校验脚本里的 `task_run` 类型、`host_call` 处理器、hook 事件名和 `x_*` 节点：

  ```toml
  [[permissions]]
  name = "platform"

  [[tasks]]                      # 宿主注册了执行器的 task_run 类型
  kind = "http"
  timeout_ms = 30000             # 可选：超时；缺省或 0 表示不限

  [[tasks]]                      # 声明了 permission 的类型，插件要有该权限才能提交
  kind = "launch"
  permission = "library"

  [[hook_events]]                # scope 缺省 broadcast，定向事件写 addressed
  name = "ping_back"
  scope = "addressed"

  [[handlers]]                   # host_call 处理器
  name = "library_selected"
  permission = "library"

  [[ui_nodes]]                   # 宿主渲染的私有控件；permission 可选
  type = "x_game_canvas"
  permission = "chrome"

  [[extension_kinds]]            # 宿主自定义扩展点，脚本用 register_extension 登记
  name = "route"
  permissions = ["library", "ui"]   # 全部都要有；只有一个时可写 permission = "…"
  description = "库页的路由入口"

  [extension_kinds.opts_schema]  # 可选：opts 的 schema
  type = "object"
  required = ["pattern"]
  additionalProperties = false

  [extension_kinds.opts_schema.properties]
  pattern = { type = "string" }
  priority = { type = "integer", enum = [0, 1, 2] }
  ```

  扩展点种类也可以用 `register_extension_kind_with(ExtensionKind { … })` 在代码里登记，`host.extension_kinds()` 查到登记过的种类。schema 是 JSON Schema 的一个子集，支持 `type`、`enum`、`required`、`properties`、`additionalProperties`、`items`；用了别的关键字，登记时直接报错，不会悄悄不校验。脚本的 `opts` 不符合 schema 时 `register_extension` 报脚本错误，并指出是哪一项。`pluginkit-build check` 按描述文件校验脚本里的种类名（写错是警告）和它所需的权限（没申请是失败项）。
- 观测：每次脚本调用在 `tracing` 里是一个 DEBUG 级的 span（`pluginkit.call`，字段 `plugin`、`function`），结束时有一条带 `code`（`ok` 或错误码）和 `elapsed_us` 的事件。`PluginError::code()` 给出同样的错误码，日志和指标按它分组，不要匹配错误文案。要数字就用 `host.call_stats(id)`，按函数名取 `CallStats`。

  ```rust,ignore
  let stats = host.call_stats("http-demo").expect("插件已加载");
  let render = &stats.functions["render"];
  println!("渲染 {} 次，平均 {:?}", render.calls, render.avg_time());
  ```

- 存储默认在内存里。要持久化就用 `PluginHost::with_redb_storage`（写入即提交）或 `with_json_storage`（按插件分文件）；`with_storage` 接任何 `StorageStore` 实现。

## 生命周期钩子

脚本可以定义这几个可选函数，宿主在对应时机调用：

| 函数 | 时机 |
| --- | --- |
| `plugin_init()` | 每次激活：加载、重新启用、热重载。扩展点在这里登记，内存状态每次从头开始 |
| `plugin_disable(reason)` | 被禁用之前（手动禁用或熔断）。把内存里的状态存进 storage 的机会，出错不影响禁用 |
| `plugin_shutdown()` | 卸载时 |
| `plugin_migrate(from)` | 版本与上次记录的不同时，在 `plugin_init` 之前调用；首次安装时 `from` 是 `()`。成功后当前版本记在插件存储的保留键 `sys.version` |

顶层变量（入口脚本里的 `let`）是插件的内存状态，宿主调用的那个函数可以读写，调用之间保留；`enable` 和热重载会清空。只有宿主直接调用的函数能看到它们：从它再调别的脚本函数，或从 `plugin_init` 里调，被调的函数里没有这些变量，要改成参数传递。

## 安全模型

- **权限**：在构建引擎时生效。清单没申请的权限，对应的宿主函数不存在；申请了宿主不认识的权限，加载时会告警。宿主设了授权集（`set_plugin_grants`）时，没授予的权限同样不存在，对已加载的插件立即生效。插件升级后新增的权限默认没授予，`permission_diff` 比出新旧清单的差异，宿主据此决定要不要让用户重新确认。
- **沙箱**：操作数、字符串/数组/map 的大小、表达式深度、调用层数都有上限，每次调用受 `call_timeout` 约束，不能加载模块，`eval` 禁用。默认是 100 万次操作、500 毫秒超时。单插件的未回投任务数默认上限 1024（`max_pending_tasks_per_plugin`），超了 `task_run` 同步报错。
- **内存状态**：脚本留在顶层变量里的内容跨调用保留，估算字节数默认上限 1MB（`max_state_bytes`，0 表示不限）。超过后这次调用返回 `Limit` 错误（`kind` 为 `state`），插件的内存状态清空并重新初始化，`plugin_init` 会重新跑。一次调用里建了又丢的大对象不算在里面，要长期保留的数据放 storage 或文件沙箱。
- **任务超时**：`set_task_timeout(kind, Some(时长))` 或描述文件里的 `timeout_ms`。到点还没交回结果的任务，`on_task_done` 收到 `code` 为 `timeout` 的失败，未回投名额立即释放，取消令牌置位，runner 之后才交回的结果丢弃。默认不限。设了超时的宿主会多一条看门狗线程，没有带截止时间的任务时挂起。
- **任务取消**：`task_cancel` 置位取消令牌。runner 覆写 `TaskRunner::run_with_cancel` 并查 `cancel.is_cancelled()` 就能提前收工；没覆写的 runner 照跑完，只是结果不回投。
- **熔断**：滑动窗口内运行错误达到阈值就停掉出错的调用方，默认 60 秒内 5 次。
  - 带归属的调用只停出错的那个扩展点，插件其余部分照常：命令（`call_command`）、hook 事件（`call_hook`）、任务回投，以及宿主用 `call_plugin_fn_at` 标了归属的调用（pluginkit-gpui 渲染面板、modal、页面时标了界面 id）。熔断中的扩展点不再执行脚本，返回 `PluginError::Tripped`，发 `HostEvent::SiteTripped`；用 `tripped_sites` 查，`clear_tripped` 清。
  - 不带归属的调用（`call_plugin_fn`）出错按整个插件计，达到阈值自动禁用插件。
  - 哪些错误计入、熔断后要不要自动恢复由 `BreakerPolicy` 决定（`set_breaker_policy`）。内置的 `ExponentialRecovery` 在冷却后自动恢复，冷却随连续熔断次数翻倍，健康运行满一个窗口后清零。策略的 `isolate` 返回 `false` 可以让某些归属改回按整个插件计。
  - 内存状态超限一律按整个插件计。手动禁用的插件不参与自动恢复。
- **网络**：脚本要先有 `net` 权限；清单的 `net_urls` 非空时只能访问匹配的地址；最后还要过宿主传给 `HttpTaskRunner` 的 `HttpxPolicy` 出站策略。
- **文件**：`files` 函数只在宿主调用 `set_files_root` 之后才注册。
- **图片**：描述树的 `image` 节点只能引用插件自己的文件沙箱和宿主用 `set_image_roots` 放行的目录，`resolve_image` 做这个判断：相对路径按沙箱解析，绝对路径要落在上述目录内，符号链接按指向的真实位置判定。
- **数据通道**：宿主可以在契约里给 `x_*` 控件（`[[ui_nodes]]` 的 `permission`）和任务类型（`[[tasks]]` 的 `permission`）声明所需权限。任务类型在 `task_run` 提交点校验，没有权限同步报错；`x_*` 控件由渲染方校验，pluginkit-gpui 没权限时画占位。
- **钩子事件**：`ui_event`、`modal_closed`、`toast_action`、`config_changed` 是定向事件，只投给归属插件（`call_hook_to`），`call_hook` 对它们拒绝投递。宿主自己登记的事件默认是广播，用 `declare_hook_event` 可以改成定向。
- **标识符撞名**：命令名和面板、modal、页面等的 id 全局唯一。被**其他插件**占用时登记照样成功，id 自动改成 `<id>@<插件 id>`，`register_*` 返回最终 id 并打告警日志；同一插件重复登记同一个 id 才报错。脚本引用自己的登记（如 `ui_open_modal`）要用返回值，不要写死名字。
- **签名**：`plugin.sig` 是 ed25519 签名，覆盖清单（`plugin.kdl` 或 `plugin.toml`）、入口脚本和函数表。宿主把公钥写进 `SandboxPolicy.trusted_signing_keys` 并开启 `require_signed` 之后，`load_dir` 和 `install_zip` 都拒绝被改动过的插件；`install_zip_signed` 无条件验签。
- **安装**：zip 先解压到 staging 目录，验签、清单和入口产物都过了才原子换入最终目录，被拒的包不留任何东西。解压限额由 `set_install_limits` 设，按实际写盘的字节数计。首次安装的插件装载失败时目录保留，下次启动重试；覆盖安装的新版本装载失败时回滚：旧目录、运行中的旧版本、插件存储（新版本的 `plugin_migrate` 可能改过）都恢复成安装前的样子，错误是 `PluginError::UpdateFailed`。不回滚的是新版本往文件沙箱写的东西。装载时机要自己安排的宿主用 `install_zip_with` 把 `load` 关掉，只校验、落盘。

## grain 分发

清单写 `distribution "grain"` 时，入口换成 Rhai grain 字节码 `<entry>.rgrn`，包里不再有源码，另外要有 `<entry>.fns.json` 函数表。grain 模式不支持热重载。这些产物由 `pluginkit-build` 生成：

```sh
pluginkit-build new my-plugin && pluginkit-build check my-plugin   # 脚手架（plugin.kdl）+ 加载前体检
pluginkit-build grain my-plugin        # 源码编译成字节码，并生成函数表
pluginkit-build keygen                 # 生成签发密钥
pluginkit-build sign my-plugin --key-file <seed 文件>   # 写 plugin.sig
pluginkit-build pack my-plugin --out my-plugin.zip --key-file <seed 文件>   # grain 分发包，不含源码
pluginkit-build install my-plugin.zip --root <插件目录>   # 校验并落盘，不装载
pluginkit-build list <插件目录> --trusted-key <公钥 hex>   # 已安装的插件和签名状态
```

`install` 不装载插件：命令行里没有宿主的能力（界面、任务执行器、授权集），装载结果不代表插件在宿主里的表现，宿主启动时用自己的策略装载。给了 `--signed` 就强制验签，要同时给 `--trusted-key`。覆盖安装时它会打印新版本比旧版本多要的权限和出站地址。

`check` 逐项报告清单、权限拼写、入口、脚本编译、签名和 `net_urls`，有不通过的项就返回非零退出码。密钥推荐放文件里走 `--key-file`，不进命令行。不想单独安装工具，可以在仓库里用 `cargo run -p pluginkit --bin pluginkit-build -- <子命令>`；`cargo install pluginkit` 会把 `pluginkit-build` 装进 cargo 的 bin 目录。

## 线程模型

`PluginHost` 是 `Send + Sync`，全部方法都是 `&self`，可以放进 `Arc` 跨线程共享。插件之间并行，单个插件内部串行。Rhai 是同步解释器，一次调用最长 `call_timeout`，异步宿主请把调用放到阻塞线程池上。后台任务的结果由宿主泵送：有帧循环的宿主每帧调一次 `poll_tasks`；没有的设一个 `TaskWakeFn`，结果入队时会收到通知。

## 界面

pluginkit 只记录插件登记了什么，面板、modal 怎么呈现由宿主决定。脚本里的 `ui_toast`、`ui_open_modal` 这些函数走 `UiDelegate` trait，宿主实现后用 `set_ui_delegate` 注入。界面用 GPUI 的话，[pluginkit-gpui](https://crates.io/crates/pluginkit-gpui) 负责渲染插件产出的描述树，并提供停靠布局、菜单和托盘。

## 许可

MIT OR Apache-2.0。
