# pluginkit 可扩展设计清单

这份文档记录一次设计评审的结论：把 pluginkit 当作面向 Rust 生态的通用插件机制来看，现有设计里哪些可以继续扩展。评审基于 2026-11-29 的代码（提交 `7d988e2`）。文末的「推进记录」跟踪各项的落地进度。

## 评审范围

- 通读了 `pluginkit` 核心 crate 的全部源码、`pluginkit-build` 命令行工具，以及 `pluginkit-gpui` 的桥接层、描述树协议和渲染器。
- `pluginkit-gpui` 的 dock、logs、theme、tray 只看了模块结构，没有逐行读。
- `cargo test -p pluginkit`：14 个测试套件、200 个测试全部通过。
- Rhai 的状态语义用 `cli_run` 示例实测过（见第 4 项），没有凭文档或记忆下结论。

## 总体判断

现有骨架成套且自洽，下面几项是同类系统里少见的完整设计：

- 权限靠"函数不存在"在引擎构建期落实，缺权限时的报错能反查到该申请哪个权限。
- 任务出站走 `net_decl` 统一门，自定义任务类型绕不过出站声明。
- 插件间并行、插件内串行，卸载会等在途调用跑完。
- 安装走 staging 加 rename，ed25519 签名覆盖清单、入口和函数表，grain 字节码支持不带源码分发。

离通用的生态级插件机制，差距集中在三处：

- **能力模型只管了函数这一条通道。** 经数据跨界的内容（事件、描述树、任务 payload）不受权限约束。
- **生命周期全程急切，没有阶段。** 插件一加载就全部初始化，宿主的配置顺序靠文档约定。
- **宿主与插件之间没有正式契约。** 宿主描述文件只声明权限，其余约定散落在代码和文档里。

## 一、能力边界

### 1. hook 事件是全局广播，没有按插件寻址

**现状**：`call_hook` 按事件名发给全部订阅者（[host.rs](../crates/pluginkit/src/host.rs)）。GPUI 桥用它回投 `ui_event`（[bridge.rs](../crates/pluginkit-gpui/src/bridge.rs)）和 `modal_closed`；`toast_action`、`config_changed` 的约定也是由宿主调用 `call_hook` 广播。

**问题**：

- 控件 id 只在插件内唯一。申请了 `hooks` 权限的插件能收到其他插件面板的全部事件，包括输入框的 `Change` 文本。
- 两个插件有同名控件（比如都有 `id="inc"` 的按钮）时，按示例只判断控件 id 的插件会互相触发。
- `ui_event` 的 payload 里没有归属插件，收到事件的插件无法判断是不是发给自己的。
- hook 只有"通知"一种语义：没有优先级，不能改写 payload，不能否决。

**扩展方向**：

- 定向投递：只调用归属插件登记的钩子。
- 事件登记表声明每个事件的作用域（广播或定向）；定向事件拒绝广播投递。
- 桥接层记住每个面板、modal、页面归属哪个插件，按归属投递。
- 后续再补事件级权限、优先级，以及可改写 payload、可否决的管道语义。

### 2. 权限"申请即授予"

**现状**：加载时直接取 `manifest.permission_set()` 构建引擎（[loader.rs](../crates/pluginkit/src/host/loader.rs)），未知权限只告警。

**问题**：没有用户授权层，所以也没有运行期撤销和升级时重新确认。

**扩展方向**：引入授权集，引擎按"申请 ∩ 已授予"构建。提供清单差异比对函数，升级后新增权限时由宿主决定是否重新确认。撤销后重载该插件即可生效。

### 3. 数据通道不受权限约束

**现状**：

- 描述树的 `image.path` 可以是磁盘上任意文件（[render.rs](../crates/pluginkit-gpui/src/render.rs)），宿主直接按路径读取并显示。
- `x_*` 节点任何有面板权限的插件都能发，宿主渲染器的 `NodeCtx` 里也拿不到来源插件 id。
- 自定义任务 runner 的 payload，除网络外全靠 runner 作者自己校验。

**问题**：权限模型只覆盖"函数"这一条通道，插件经数据（描述树、任务 payload）触发的宿主行为不受约束。

**扩展方向**：把 `net_decl` 推广成通用的资源声明，由任务提交点统一校验。图片改用插件文件沙箱内的相对名。`x_*` 节点可声明所需权限。

### 4. 持久状态没有总量上限

**现状**：实测（Rhai 1.27，用 `cli_run` 示例）脚本能读写顶层变量，且跨调用保留，这才是插件真正的内存状态。`apply_limits`（[plugin.rs](../crates/pluginkit/src/plugin.rs)）限制了单个字符串、数组、map 的大小，没有针对跨调用累积状态的上限。

**问题**：单次调用有操作数上限，但每次调用都能往同一个数组里追加内容，跨调用累积没有配额。storage 和文件都有配额，这里没有。

**扩展方向**：按插件计内存预算，在变量写入处计量，超限报 `Limit` 错误。

## 二、生命周期

### 5. `plugin_init` 身兼三职

**现状**：首次加载、`enable`、热重载都会重跑 `plugin_init` 并清空 Scope（[loader.rs](../crates/pluginkit/src/host/loader.rs)），内存状态每次归零。`disable` 和熔断禁用不通知插件。

**问题**：一次性初始化和每次激活没有区分，插件无法在禁用时保存状态。GPUI README 的示例在 `plugin_init` 里 `storage_set("count", 0)`，开关一次插件计数就归零。

**扩展方向**：拆成一次性初始化和每次激活两个钩子，补禁用通知和 `plugin_migrate(from_version)`（升级时迁移旧存储）。热重载时把旧 Scope 的变量回填到新实例。

### 6. 宿主的配置阶段是隐含的

**现状**：六个登记接口的文档都写着"须在加载插件之前"（[host.rs](../crates/pluginkit/src/host.rs)），但没有强制。

**问题**：晚调用的结果是对已加载插件静默不生效。

**扩展方向**：改成 builder，构建完成后再登记就报错；或者登记变化时自动重建受影响插件的引擎。

### 7. 调用预算一刀切

**现状**：渲染函数和命令共用 `call_timeout`（默认 500ms），而渲染是在帧内同步调用的。

**问题**：一个慢的渲染函数能卡住宿主一帧最多 500ms。

**扩展方向**：按调用类型给超时，渲染给几毫秒。底层的 `exec.call` 本来就接收 timeout 参数。

## 三、扩展点模型

### 8. 标识符全局唯一，冲突即加载失败

**现状**：命令、面板、modal、页面的 id 先到先得（[registry.rs](../crates/pluginkit/src/registry.rs)），后来的插件整个加载失败。

**问题**：独立作者多了，`settings`、`refresh` 这类名字必然撞，撞上就是一个插件装不上。

**扩展方向**：规范名带插件前缀，短名做别名，由宿主解析冲突。别名规则和冲突策略需要先定。

### 9. 内置种类和自定义种类是两套模型

**现状**：

- 内置种类是 `Registry` 里手写的十个字段加十个 `add_*`。
- `register_extension_kind` 是通用路径，但 `opts` 没有 schema 和文档。
- `register_library_view` 的双权限门只能写在 `gated_when` 里（[host_api.rs](../crates/pluginkit/src/host_api.rs)）。
- 没有 `unregister_*`，插件不能撤销或原地更新贡献。

**扩展方向**：所有种类统一为带 schema 的扩展点，权限支持多个，内置种类成为预置实例，登记返回可撤销的句柄。再进一步，清单可以直接声明菜单和命令，宿主不加载插件就能列出它们，也为懒激活铺路。

### 10. 插件之间没有依赖，也没有互调

**现状**：`version` 不解析（[manifest.rs](../crates/pluginkit/src/manifest.rs)），没有依赖声明，脚本调不了其他插件的命令。

**扩展方向**：`provides` / `requires` 服务声明，宿主按依赖排序加载，提供 `plugin_call`。

### 11. 宿主契约只覆盖权限

**现状**：`HostDescriptor` 只有 `[[permissions]]`（[host_descriptor.rs](../crates/pluginkit/src/host_descriptor.rs)）。任务种类、事件名、`host_call` 名、`x_*` 节点都没处声明，`check` 对它们只能做文本启发式扫描（[pluginkit-build.rs](../crates/pluginkit/src/bin/pluginkit-build.rs)）。宿主用 `EngineHook` 注册的函数进不了 `api_surface()`。

**问题**：宿主提供什么、插件需要什么，两边没有可校验的契约。

**扩展方向**：描述文件扩成带版本的完整宿主清单。给宿主提供声明式注册宏，权限表、文档、缺权限提示自动生成。

## 四、运行时治理

### 12. 一个任务一个线程

**现状**：`submit` 直接 `std::thread::spawn`（[tasks.rs](../crates/pluginkit/src/tasks.rs)），没有并发上限、队列、超时和每插件配额。取消只是丢弃结果，runner 感知不到。

**问题**：插件循环发起任务就是一个循环建线程，取消后后台照样跑完。

**扩展方向**：任务执行器抽象，由宿主注入线程池或 tokio；取消令牌传给 runner；每插件并发上限。上限的默认值和"超限拒绝"还是"排队"需要先定，因为 HTTP runner 自带全局限速，批量任务的 pending 数会长期偏高。

### 13. 熔断一刀切，且不可自愈

**现状**：所有运行期错误同权计入（[error.rs](../crates/pluginkit/src/error.rs)），包括宿主函数拒绝和撞限额。禁用后只能等宿主手动 `enable`。

**问题**：渲染函数连错五帧，整个插件连同正常的命令一起被禁用。

**扩展方向**：按错误类别分别计策，按扩展点隔离（只停出错的面板），冷却后半开探测，策略做成宿主可覆盖的 trait。

### 14. 可观测性只有日志环和 `last_error`

**现状**：没有调用次数、耗时等指标，没有 tracing span。宿主事件只能轮询 `drain_events`。错误是 `Runtime(String)` 这类字符串。

**扩展方向**：每次调用包一个 span，事件加唤醒回调，错误带稳定的机器可读代码。

## 五、分发与信任

### 15. 签名和安装都比较单薄

**现状**：

- 签名是单签发者的静态公钥表，没有密钥角色、轮换、吊销和多方会签。域分离串还是 `anyemu-plugin-sig-v1`（[sign.rs](../crates/pluginkit/src/sign.rs)）。
- `install_zip` 是唯一入口，`InstallLimits` 写死为默认值（[install.rs](../crates/pluginkit/src/install.rs)），旧版本目录立即删除，没有回滚。

**扩展方向**：公钥带 id 和角色，加吊销列表；安装来源抽成 trait，补索引文件、带回滚的 `update`，CLI 补 `install` / `list` / `run`。

## 六、结构性方向

### 16. 运行时抽象

**现状**：一切都绑在 Rhai 上。宿主写原生函数必须自己依赖 `rhai`，而库不导出它。清单、权限、注册表、熔断、任务、签名其实与运行时无关。

**扩展方向**：如果要让 WASM 或 dylib 后端复用这套基础设施，需要抽一层运行时 trait。成本最高，建议最后做。

### 17. UI 协议独立成 crate

**现状**：`UiNode` 和事件协议定义在 GPUI 绑定里（[tree.rs](../crates/pluginkit-gpui/src/tree.rs)），换前端就要重写。协议没有版本号；`__close`、`__page`、`x_` 都是魔法约定。每帧整棵树重建重渲染，没有 diff 和长列表虚拟化。GPUI crate 没有提供现成的 `UiDelegate`。

**扩展方向**：抽出前端中立的协议 crate（含校验和一致性测试），协议版本化，按控件 id 做 diff。

## 七、较小的几处

- 配置没有密钥类型，API key 只能明文进 storage。
- 日志环是全局的，没有每插件配额，话多的插件会把别人的日志挤掉。
- UI 文案写死在脚本里，没有本地化和无障碍元数据。
- `register_*` 不校验 handler 函数名是否存在，拼错要到调用时才暴露；编译期已有 AST 和函数表，可以提前拦。

## 八、工程问题

- `rhai-scraper` 和 `rhai-httpx` 是仓库外的 path 依赖（[Cargo.toml](../crates/pluginkit/Cargo.toml)），新 clone 编不过。
- `pluginkit` 没有 feature，`redb`、`zip`、`rhai-httpx`、`rhai-scraper` 都是必选依赖。
- MSRV 1.98 是被 GPUI 抬上去的，只要核心的宿主被迫跟随。
- 核心 crate 里还有 anyemu 的残留：`library` 和 `chrome` 权限、游戏相关的默认事件名、CLI 脚手架模板的标题。

## 建议的顺序

1. **先做事件寻址、命名空间、任务执行器。** 改动小，而且都是多插件、多作者场景下才会暴露的问题，anyemu 单宿主下不会触发。
2. **再做授权集、生命周期钩子、宿主契约。** 这三项决定别的宿主能不能采用。
3. **运行时抽象和 UI 协议独立**，等确定要支持多运行时或多前端再动。

## 推进记录

| 项 | 状态 | 说明 |
| --- | --- | --- |
| 1 事件寻址 | 第一批已做 | 见下文「事件寻址：第一批」；事件级权限、优先级、管道语义未做 |
| 8 命名空间 | 第一批已做 | 见下文「命名空间：第一批」；完全按插件隔离 id 未做 |
| 12 任务执行器 | 第二批已做 | 见下文「任务执行器：第一批」「任务超时」 |
| 2 授权集 | 第一批已做 | 见下文「授权集：第一批」 |
| 5 生命周期钩子 | 第一批已做 | 见下文「生命周期钩子：第一批」；`plugin_init` 拆分、热重载回填状态未做 |
| 11 宿主契约 | 第一批已做 | 见下文「宿主契约：第一批」 |
| 13 熔断 | 第二批已做 | 见下文「熔断：第一批」「按扩展点隔离熔断」；探测失败时插件初始化出错的分类未做 |
| 7 调用预算 | 第一批已做 | 见下文「调用预算：第一批」 |
| 3 数据通道 | 第一批已做 | 见下文「数据通道：第一批」；任务 payload 的内容校验未做 |
| 4 持久状态 | 第一批已做 | 见下文「持久状态：第一批」；单次调用内的瞬时分配未做 |
| 9 扩展点模型 | 第一批已做 | 见下文「扩展点模型：第一批」；内置种类成为预置实例、清单直接声明贡献未做 |
| 10 插件依赖与互调 | 未开始 | |
| 14 可观测性 | 第一批已做 | 见下文「可观测性：第一批」；运行错误内部不再细分，调用排队时间没有计量 |
| 15 签名与安装 | 第一批已做 | 见下文「签名与安装：第一批」；公钥角色与吊销、安装来源抽象、索引文件未做 |
| 16 运行时抽象 | 未开始 | 等确定要支持多运行时再动 |
| 17 UI 协议独立成 crate | 未开始 | 等确定要支持多前端再动 |
| 七、较小的几处 | 未开始 | |
| 八、工程问题 | 未开始 | |

### 已做的部分对宿主的行为变化

这些是默认行为的改变，anyemu 这类现成宿主升级时要跟着看：

- 定向事件（`ui_event`、`modal_closed`、`toast_action`、`config_changed`）只能用 `call_hook_to` 投递，`call_hook` 对它们返回空。
- 描述树的 `image` 节点只能引用插件自己的文件沙箱和 `set_image_roots` 放行的目录，其余显示「图片不可用」。
- `pluginkit-host.toml` 里的 `ui_nodes` 从字符串数组改成 `[[ui_nodes]]` 表；`pluginkit-build check` 对宿主声明了权限而清单没申请的任务类型和 `x_*` 节点算失败。
- 脚本留在顶层变量里的内容默认上限 1MB（`max_state_bytes`），超限的调用报错并重置插件状态。
- 命令、hook 事件、界面的渲染函数出错达到阈值后只停那个扩展点，发 `SiteTripped` 而不是 `AutoDisabled`；只有不带归属的调用出错才禁用整个插件。
- 覆盖安装的新版本装载失败时回滚到旧版本，返回 `PluginError::UpdateFailed`；之前是保留新版本的目录（下次启动重试），而旧目录已删、旧插件已卸载。
- 扩展点种类缺权限时的报错改了措辞：现在是「需要权限 […]（manifest 没申请，或宿主没有授予）」，之前是「需要 manifest permissions 申请 … 权限」。匹配这段文案的宿主要跟着改，按 `PluginError` 的变体判断不受影响。

### 命名空间：第一批

规则：命令名和面板、modal、页面、game chrome、库视图、带 id 的扩展点，id 仍然全局唯一，但撞名的后果从"后加载的插件整个上架失败"改成：

- 被别的插件占用：登记照样成功，id 自动改成 `<id>@<插件 id>`（这个名字也被占就追加 `#2`、`#3`…）。先注册的插件保持原名。
- `register_*` 返回最终采用的 id，脚本引用自己的登记（`ui_open_modal`、树的 `opens_modal`、比较 `ui_event` 的 `panel`）要用返回值，不要写死名字。
- 被自己占用（同一插件重复登记同一个 id）：仍然是脚本错误，初始化失败。
- 改名时打一条告警日志。

没撞名时行为与之前逐字节一致。宿主按短名查找（`call_command("refresh")`、`modal_of("settings")`）拿到的是先注册的那个。

没做的部分：完全按插件隔离 id（两个插件各有一个 `settings`，事件和宿主状态都按 `(插件, id)` 区分）。那需要改 `UiEvent.panel` 的语义和 GPUI 桥里所有按面板 id 建的状态键，是更大的改动。

已知取舍：谁保留短名取决于加载顺序。加载顺序变化时，后加载的插件 id 会跟着变，宿主按 id 持久化的界面状态（如停靠布局）会对不上。

### 任务执行器：第一批

改动：

- 新增 `TaskExecutor` trait（`spawn(job)`）和 `PluginHost::set_task_executor`。任务闭包交给执行器去跑，默认的 `ThreadExecutor` 仍是一任务一线程；宿主传入线程池或 async 运行时的封装后，任务有并发上限。
- 新增 `TaskCancel` 取消令牌。`task_cancel` 置位，`TaskRunner::run_with_cancel` 把令牌传给 runner，覆写它并查 `is_cancelled()` 就能提前收工。没覆写的 runner 行为不变。
- 新增 `SandboxPolicy::max_pending_tasks_per_plugin`（默认 1024）。单插件的未回投任务数达到上限时 `task_run` 同步报错，别的插件不受影响。

默认值为什么取 1024：HTTP runner 自带全局限速（250ms），批量抓取的 pending 数会长期偏高，默认值只兜住"循环 task_run 就是循环建线程"，不约束正常工作负载。需要收紧或放宽的宿主自己调。

### 任务超时

之前任务没有截止时间，runner 卡死时未回投的名额一直占着，插件也等不到结果。

- `PluginHost::set_task_timeout(kind, timeout)` 按任务类型设超时，`None` 撤掉；描述文件 `[[tasks]]` 的 `timeout_ms` 是同一件事的声明式写法（0 或缺省表示不限）。默认不限，行为不变。
- 一条看门狗线程睡到最早的截止时间，把到期的任务结算掉：`on_task_done` 收到 `code` 为 `timeout` 的失败，未回投名额立即释放，取消令牌置位（覆写了 `run_with_cancel` 的 runner 能提前收工），runner 之后才交回的结果丢弃。看门狗只在有任务带截止时间时启动，任务中心销毁时停掉。
- 截止到点时 runner 已经交回结果、只是还没被泵走的，按正常结果处理。用户已经取消的任务不回投超时。

顺带修了一处：`task_run` 返回 `u64`，`task_cancel` 之前只收 `INT`，脚本里直接 `task_cancel(task_run(…))` 会报找不到函数。现在两种类型都收。

### 事件寻址：第一批

改动：

- 新增 `HookScope`（`Broadcast` / `Addressed`）和 `PluginHost::declare_hook_event`，宿主可登记事件的投递范围。默认把 `ui_event`、`modal_closed`、`toast_action`、`config_changed` 定为定向，其余默认事件是广播。
- 新增 `PluginHost::call_hook_to(plugin_id, event, payload)`，只调归属插件登记的钩子。
- `call_hook` 遇到定向事件时返回空并打 `tracing::warn!`，不再广播。
- GPUI 桥记住每个渲染过的面板、modal、页面的归属插件（`render_panel`、`render_modal`、`render_page`、`render_plain_tree`、`render_scrolled_fn` 五个入口），`dispatch_standard` 按归属投递 `ui_event`。归属未知的界面丢弃事件并告警。
- `close_modal` 的 `modal_closed` 按注册表查归属插件后定向投递。
- `cli_run` 的 `--hook` 对定向事件投给当前加载的插件。

宿主需要跟着改的调用点：

- toast 按钮点击：`call_hook("toast_action", …)` 改为 `call_hook_to(plugin_id, "toast_action", …)`。
- 配置改动：`call_hook("config_changed", …)` 改为 `call_hook_to(plugin_id, "config_changed", …)`。
- 宿主自己写的 `call_hook("ui_event", …)` 改为 `call_hook_to(面板归属插件, …)`，或者改走 `dispatch_standard`。

不改的后果：这些调用会返回空并告警，对应的插件功能失效。

没做的部分：事件级权限、优先级、可改写 payload 和可否决的管道语义。

### 授权集：第一批

改动：

- 新增 `PluginHost::set_plugin_grants(plugin_id, Some(授权集))`，`None` 表示全部授予。引擎按「清单申请 ∩ 宿主授予」构建，没授予的权限对应的宿主函数不存在。没设授权集时行为与之前一致。
- 对已加载的插件立即生效：重建引擎，活跃的重新初始化并重新登记扩展点，禁用的只换引擎。重新初始化失败时插件留在禁用态。
- 新增 `plugin_grants`、`denied_permissions`。
- 脚本调用被拒权限下的函数时，报错写明「宿主没有授予」，而不是「清单没申请」。
- 新增 `permission_diff(旧清单, 新清单)` 和 `PermissionDiff`，比出升级新增的权限和出站地址。

宿主的接入方式：安装或升级时读新旧清单，`permission_diff` 显示差异，用户批准后把批准的权限交给 `set_plugin_grants`。授权集不会自动跟随新增的权限，升级后新增的权限默认没授予。授权集的持久化由宿主负责。

没做的部分：授权集没有通配或分组；安装流程（`install_zip`）不自动处理升级时的重新确认，由宿主调用 `permission_diff`。

### 生命周期钩子：第一批

新增两个可选的脚本函数：

- `plugin_disable(reason)`：手动禁用和熔断自动禁用之前调用，插件可以把内存里的状态存进 storage。出错只记日志，不影响禁用。
- `plugin_migrate(from)`：清单版本与上次记录的不同时，在 `plugin_init` 之前调用，首次安装时 `from` 是 `()`。成功后把当前版本记进插件存储的保留键 `sys.version`。迁移出错的插件不上架。没定义这个函数的插件不写保留键。

没做的部分：`plugin_init` 仍然在每次激活时重跑（加载、`enable`、热重载），一次性初始化和每次激活没有拆开；热重载时内存状态仍然丢失。

### 宿主契约：第一批

`pluginkit-host.toml` 从只声明权限扩成宿主的完整契约，四类新内容：

- `[[tasks]]`：宿主注册了执行器的 `task_run` 类型（`kind`、`description`，可选 `permission`）。
- `[[hook_events]]`：宿主触发的 hook 事件和投递范围（`scope` 缺省 `broadcast`，定向写 `addressed`）。
- `[[handlers]]`：`host_call` 处理器（`name`、`permission`、`description`）。
- `[[ui_nodes]]`：宿主渲染的 `x_*` 私有控件（`type`，可选 `permission`、`description`）。

改动的行为：

- 新增 `PluginHost::install_host_descriptor`。权限和 hook 事件的投递范围登记后生效；任务类型和处理器名进运行期报错，脚本用到而宿主没接时，报错分清「宿主描述里声明了，但没注册执行器」和「不在宿主声明的类型里」。`HostDescriptor::install` 仍然可用，只是不保存描述文件。
- `pluginkit-build check` 按描述文件校验脚本：`task_run` 的类型和 `host_call` 的处理器写错是失败项（运行期一定报错），hook 事件名和 `x_*` 节点写错是警告项。没有描述文件时跳过，并如实说明。

没做的部分：宿主 id 与版本（插件清单声明自己面向哪个宿主）；宿主用 `EngineHook` 注册的原生函数仍然进不了 `api_surface()`；宿主声明式注册宏。

### 持久状态：第一批

新增 `SandboxPolicy::max_state_bytes`（默认 1MB，0 表示不限）：单个插件跨调用留在顶层变量里的内容，估算字节数不能超过它。

- 每次调用插件函数后量一遍。字符串、blob、map 的键加内容长度，数组和 map 计入子项，柯里化的函数指针计入它带的参数（闭包捕获的变量存在这里）。嵌套超过 100 层的状态按超限处理，避免量深嵌套结构时爆栈。
- 超限的调用返回 `PluginError::Limit { kind: "state" }`，插件的内存状态清空并重新初始化：重跑顶层脚本和 `plugin_init`，扩展点撤掉后重新登记，等同刚装载。这个错误计入熔断，反复超限的插件会被停掉。
- `plugin_init` 跑完后也量一次，初始化就超限的插件不上架。

为什么超限后要清空而不是只报错：之后的调用照样执行、照样往状态里写，只报错挡不住继续增长。也考虑过每次调用前给状态留快照、超限时回滚，实测它让写大状态的调用慢一倍（写时复制），还让执行期间的值处于共享状态，放弃了。

没做的部分：单次调用内的瞬时分配。一次调用里建一个大数组再丢掉，量不到，它受操作数和单个值的大小限额约束，但这两个限额乘起来仍然很大。

量状态的成本与状态大小成正比，实测约 6ns 一个元素：10k 个元素的状态每次调用多花 60 微秒。状态很小（常见情况）时可以忽略。

### 数据通道：第一批

之前权限只管函数：`image.path` 可以指向磁盘上任意文件，`x_*` 节点任何插件都能发，任务类型也不看权限。这一批把三条数据通道接到权限上。

图片：

- 新增 `PluginHost::set_image_roots(roots)` 和 `PluginHost::resolve_image(plugin_id, path)`。插件能显示的本地图片只有两处：自己的文件沙箱（`set_files_root` 下的 `<插件 id>/`）和宿主放行的目录。相对路径按沙箱解析，绝对路径要落在上述目录内，符号链接按指向的真实位置判定。
- GPUI 桥在面板、modal、页面和 `render_plain_tree` 渲染前改写树里的 `image.path`：放行的换成规范化后的绝对路径，其余清空（画「图片不可用」）并告警一次。宿主自己拿树去调 `render_node` 不经过这一步。
- 放行结果在宿主里缓存。实测 200 张图逐帧解析要 8.5 毫秒（每张都要 realpath 候选路径、沙箱和放行目录），封面墙会掉帧；缓存后一轮 0.13 毫秒。改沙箱根或放行目录时缓存作废。

`x_*` 节点：描述文件里从字符串数组改成表数组，可以声明所需权限：

```toml
[[ui_nodes]]
type = "x_game_canvas"
permission = "chrome"
```

GPUI 桥渲染时查插件当前生效的权限（清单申请的减去授权集没给的），没有就画占位并告警一次。没声明 `permission` 的控件行为不变。新增 `PluginHost::plugin_permissions` 供渲染方查生效权限。

任务类型：`[[tasks]]` 可以写 `permission`，`task_run` 提交点校验，没有该权限同步报错。

`pluginkit-build check` 跟着改：宿主给任务类型或 `x_*` 节点声明了权限、而清单没申请的，是失败项。

宿主需要跟着改的调用点：

- 插件显示的图片如果不在插件自己的文件沙箱里（如宿主代管的封面缓存），宿主要调 `set_image_roots` 放行该目录，否则这些图片变成「图片不可用」。
- `pluginkit-host.toml` 里的 `ui_nodes = ["x_…"]` 改成 `[[ui_nodes]]` 表。

没做的部分：任务 payload 的内容校验（runner 作者仍自己负责）。

没做的部分：宿主 id 与版本（插件清单声明自己面向哪个宿主）；宿主用 `EngineHook` 注册的原生函数仍然进不了 `api_surface()`；宿主声明式注册宏。

### 熔断：第一批

改动：

- 新增 `BreakerPolicy` trait 和 `PluginHost::set_breaker_policy`。`count` 决定一次运行错误是否计入（不计入的照常进日志和 `last_error`），`recover_after` 决定熔断后多久自动恢复。不安装就是默认行为。
- 新增内置策略 `ExponentialRecovery`：冷却结束后插件自动恢复（重跑顶层和 `plugin_init`，重新登记扩展点），恢复后的调用就是探测，再错重新熔断。冷却随连续熔断次数翻倍，上限 64 倍；插件健康运行满一个熔断窗口后退避清零。
- 冷却是否到期在两个地方检查：每次调用插件时，以及 `poll_tasks` 每次调用时。没有帧循环、不泵任务的宿主，只要之后还有调用到达也能恢复。没有待恢复的插件时 `poll_tasks` 的这部分是 O(1)。
- 恢复时发 `HostEvent::Enabled`，没有新增事件变体。
- 手动禁用的插件不参与自动恢复；手动 `enable` 清零退避。

没做的部分：探测失败时插件初始化出错的分类。

### 按扩展点隔离熔断

之前所有运行错误都记在插件名下，渲染函数连错五次，整个插件连同正常的命令一起被禁用。

规则：

- 调用可以带归属，即一个扩展点的名字。带归属的调用出错只记到它名下，窗口内达到阈值只停这个扩展点；不带归属的出错仍按整个插件计。
- 自带归属的调用：命令（`call_command`）、hook 事件（`call_hook`）、任务回投。宿主自己的调用用 `PluginHost::call_plugin_fn_at` 标归属；pluginkit-gpui 渲染面板、modal、页面时标界面 id。`call_plugin_fn` 不带归属。
- 扩展点熔断后不再执行脚本，返回 `PluginError::Tripped`，发 `HostEvent::SiteTripped`，插件保持启用、登记不动。`tripped_sites` 查熔断中的扩展点，`clear_tripped` 清掉让它重试，`site_error_count` 查某个扩展点离阈值还有多远。
- 冷却和探测沿用 `BreakerPolicy::recover_after`：冷却到期后的下一次调用是探测，成功就清零，失败立即重新熔断、冷却翻倍。探测在调用时进行，不经过 `poll_tasks`。
- `BreakerPolicy::isolate` 让宿主把某些归属改回按整个插件计。
- 内存状态超限一律按整个插件计：状态已经整个清空，不是某个扩展点的问题。
- `error_count_of` 现在把各扩展点窗口内的错误数也加进去。

这是默认行为的改变：之前命令或 hook 出错达到阈值会禁用整个插件并发 `AutoDisabled`，现在只停那个命令或事件、发 `SiteTripped`。宿主如果监听 `AutoDisabled` 来提示用户，需要同时处理 `SiteTripped`；要恢复原来的行为，安装一个 `isolate` 返回 `false` 的策略。

没做的部分：按错误类别分别计策（现在的 `BreakerPolicy::count` 只能决定计不计入）。

### 调用预算：第一批

- 新增 `PluginHost::call_plugin_fn_with(plugin_id, fn_name, args, timeout)`，用调用方给的墙钟时间片，`None` 表示不限时。
- GPUI 桥新增 `set_render_timeout`：面板、modal、页面和带参渲染口的调用用它，不设就用 `SandboxPolicy::call_timeout`。默认不设，行为不变。

没做的部分：按调用类型在策略里配置（现在只能由调用方逐次传）；每类调用的操作数上限。

### 可观测性：第一批

改动：

- 每次脚本调用一个 tracing span：`pluginkit.call`（DEBUG，target `pluginkit`），字段是插件 id 和函数名。调用结束时在 span 里发一条 DEBUG 事件，带 `code`（`ok` 或错误码）和 `elapsed_us`。宿主的调用、命令、hook、任务回投和生命周期钩子都经过同一个执行入口，所以都有 span。
- 新增 `PluginHost::call_stats(plugin_id)`，返回 `PluginStats`：按函数名分组的 `CallStats`，每个函数有调用次数、出错次数、其中计入熔断的次数、累计执行时间和单次最长执行时间，`total()` 给出合计。生命周期钩子也算在内。
- 新增 `PluginError::code()`：稳定的机器可读错误码，比如 `timeout`、`limit.state`、`tripped`、`not_loaded`。`At` 包装取内层的码。
- 新增 `PluginHost::set_event_wake_fn`：每入队一个 `HostEvent` 就调一次；装上时队列里已有积压就补发一次。和 `set_task_wake_fn` 是同一套用法。

几处需要知道的细节：

- 统计表在执行锁之外，调用进行中也读得到，不必排在一次进行中的脚本调用后面。在途的那一次要等它结束才记上。
- 时长是脚本执行的墙钟时间，不含排队等执行锁的时间。
- 装载和热重载之后从头计。`enable`、换授权集、熔断恢复后的重新初始化都不清零，这时 `plugin_init` 的次数会累加。
- 内存状态超限的调用，脚本本身跑完了，是宿主在它之后报的错。统计里按出错计，不然一个每次都超限的函数看起来从没出过错。
- 唤醒回调在产生事件的线程上同步调用，这时可能正持着该插件的执行锁（扩展点熔断的事件在记录错误时发出）。回调里可以 `drain_events`，有测试覆盖；不要再调插件。
- 没装 tracing 订阅者时 span 不构建，每次调用多的是两次读时钟和一次统计表加锁。装了对 `pluginkit` 开 DEBUG 的订阅者之后，渲染函数每帧一条 span 加一条事件，日志量跟着帧率走。

没做的部分：`Runtime` 内部不再细分，宿主函数拒绝、脚本 `throw`、类型错误都还是 `runtime`，因为宿主函数只能用 `script_err` 抛字符串；调用排队时间；按扩展点的统计（现在按函数名，一个函数被多个界面共用时看不出是哪个界面）。

### 签名与安装：第一批

这一批只动安装。签名那一半（公钥带 id 和角色、吊销列表、多方会签、换掉 `anyemu-plugin-sig-v1` 域分离串）要先定信任模型，换域分离串还会让已签发的包全部失效，没有动。

改动：

- 新增 `PluginHost::set_install_limits`，安装包的解压限额不再写死为默认值。限额按实际写盘的字节数计，不按 zip 头部声明的大小；实测 zip 库本身按头部大小读并校验 CRC，大小写错的包在读的时候就被拒了，这一层是多一道保险，不是修了一个能被利用的漏洞。解压中途出错（限额或 IO）现在会清掉 staging 目录，之前 IO 错误会把 staging 留在插件根目录下。
- 覆盖安装的新版本装载失败时回滚：拿掉新版本的目录，把旧目录改回来，插件存储换回安装前的内容，再把旧版本装回来。错误是 `PluginError::UpdateFailed`，`restored` 为 `None` 表示旧版本已经恢复，有值表示恢复也失败了。首次安装的装载失败不变：目录保留，下次启动重试。
- 新增 `PluginHost::install_zip_with(zip, root, options)`，`InstallOptions` 有两个开关：`require_signature`（无条件验签）和 `load`（落盘后装载）。`install_zip`、`install_zip_signed` 是它的两个预设。
- 新增 `PluginHost::replace_plugin_storage`，把某插件的存储整体换掉，对任何存储后端都生效。回滚用它撤掉新版本 `plugin_migrate` 的改动，宿主导入或撤销数据也可以用。
- `pluginkit-build` 补了 `install` 和 `list`。`install` 只校验、落盘，不装载；覆盖安装时打印新版本比旧版本多要的权限和出站地址。`list` 列出已安装插件的版本、分发形态和签名状态。

几处需要知道的细节：

- 装载前先给插件存储留快照，因为失败的装载可能已经跑过新版本的 `plugin_migrate`。回滚把存储整个换回去，包括它写进保留键 `sys.version` 的版本号。
- 回滚只覆盖插件目录、运行中的插件和插件存储。新版本在 `plugin_init` 或迁移里往文件沙箱写的文件、发出去的网络请求不撤。
- `install` 不装载是有意的：命令行里没有界面、任务执行器、授权集，依赖这些的插件在这里 `plugin_init` 必然失败，升级时会被回滚，可它在真正的宿主里是好的。

没做的部分：公钥 id、角色和吊销列表；安装来源抽成 trait（现在只认本地 zip）；索引文件；`run` 子命令（`cli_run` 示例已经能加载插件目录并调用函数）；安装中途崩溃留下的 `.old-*`、`.staging-*` 目录没有人清理，回滚也要进程活着才做得到。

### 扩展点模型：第一批

改动：

- 插件可以撤销自己的登记。每个 `register_*` 对应一个 `unregister_*`，归同一个权限：`unregister_command`、`unregister_menu`、`unregister_context_menu`、`unregister_tray_item`、`unregister_panel`、`unregister_modal`、`unregister_page`、`unregister_game_chrome`、`unregister_library_view`、`unregister_hook`，宿主自定义扩展点是 `unregister_extension(kind, id)` 和 `unregister_extensions(kind)`。
- 自定义扩展点种类从「种类名 → 一个权限」改成结构化的 `ExtensionKind`：名字、多个权限、`opts` 的 schema、说明。`register_extension_kind(kind, permission)` 保持不变，`register_extension_kind_with` 登记完整的声明，`extension_kinds()` 查登记过的种类。
- 宿主描述文件新增 `[[extension_kinds]]`，`install_host_descriptor` 登记它。`pluginkit-build check` 据此校验脚本里的 `register_extension`：种类不在描述文件里是警告，所需的权限没申请是失败项。

撤销的规则：

- 只能摘本插件的登记。摘别的插件的、或本来就没登记过的，返回 `false`，不报错。
- 界面和扩展点按登记时返回的最终 id 撤销。菜单、托盘项和上下文菜单按登记时给的参数撤销，同一个插件重复登记过同一条就一起摘掉。`unregister_hook(event, fn)` 返回摘掉的条数。
- 撤销后空出来的短名不会自动还给别的插件：a 撤掉 `settings` 之后，b 的 `settings@b` 还叫这个名字。
- 匿名的扩展点登记没有 id，只能用 `unregister_extensions(kind)` 连同该种类里自己的其他登记一起摘掉。

schema 的取舍：

- 是 JSON Schema 的一个子集：`type`、`enum`、`required`、`properties`、`additionalProperties`、`items`，外加不参与校验的 `description`。
- 用了子集之外的关键字，登记种类时直接报错，而不是悄悄放过。否则宿主写了 `minLength` 却没有生效，还以为校验过了。
- 报错指出是哪一项、差在哪，比如 `opts.priority 应为 integer，实际是 string`。

没做的部分：内置的十种扩展点还是注册表里各自的类型和 `add_*`，没有成为通用路径的预置实例；清单直接声明菜单和命令（不加载插件就能列出，为懒激活铺路）；登记不返回可撤销的句柄，现在靠 id 或登记参数撤销；`pluginkit-build check` 不校验脚本里 `opts` 字面量是否符合 schema；`register_library_view` 的双权限门还是手写在引擎构建里，只有自定义种类能声明多个权限。
