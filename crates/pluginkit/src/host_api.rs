//! 宿主 API 注册：按能力域拆分的 `register_*` + 引擎构建总装 [`build_engine`]。
//!
//! 新增一个宿主 API 的完整清单：
//! 1. 在对应能力域的 `register_xxx` 里加 `host_fn!`（新能力域就新建一个）；
//! 2. 在 [`crate::capabilities::CAPABILITIES`] 登记（权限校验/诊断提示/文档
//!    自动跟上）；
//! 3. `tests/api_surface.rs` 快照如有变更则核对后更新。
//!
//! 权限哲学不变：没申请权限 = 函数不存在（构建期 gating）。

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use rhai::{Dynamic, Engine};

use crate::capabilities;
use crate::handlers::HandlerTable;
use crate::plugin::{
    HostHandles, LogLevel, ToastAction, UiDelegate, apply_limits, lock, lock_read, lock_write,
    push_log, push_log_kv, script_err, ui_ready,
};
use crate::policy::SandboxPolicy;
use crate::registry::Registry;
use crate::tasks::TaskCenter;

/// 宿主 API 注册宏：收敛「权限判断 + 句柄克隆 + register_fn」三件套样板。
///
/// - `gated`：manifest 未申请 `$perm` 权限 → 函数不存在（构建期 gating）；
/// - `always`：常驻，无需权限；
/// - `gated_when`：自定义布尔门（如 `ui` 权限 **且** UiDelegate 已就绪）。
///
/// `[h, pid]` 声明闭包体里引用的绑定名（宏卫生要求显式传递）：`h` =
/// `Arc<HostHandles>` 克隆，`pid` = 插件 id。参数表 `|a: &str, b: Dynamic|`
/// 与 register_fn 的一致。
macro_rules! host_fn {
    (gated $engine:ident, $perms:expr, $handles:expr, $pid_src:expr, $perm:literal,
     $name:literal, [$h:ident, $pid:ident], move |$($a:ident: $t:ty),*| $($tail:tt)*) => {{
        #![allow(unused_variables)]
        if $perms.contains($perm) {
            let $h = ::std::sync::Arc::clone(&$handles);
            let $pid = ::std::string::ToString::to_string($pid_src);
            $engine.register_fn($name, move |$($a: $t),*| $($tail)*);
        }
    }};
    (always $engine:ident, $handles:expr, $pid_src:expr,
     $name:literal, [$h:ident, $pid:ident], move |$($a:ident: $t:ty),*| $($tail:tt)*) => {{
        #![allow(unused_variables)]
        let $h = ::std::sync::Arc::clone(&$handles);
        let $pid = ::std::string::ToString::to_string($pid_src);
        $engine.register_fn($name, move |$($a: $t),*| $($tail)*);
    }};
    (gated_when $engine:ident, $gate:expr, $handles:expr, $pid_src:expr,
     $name:literal, [$h:ident, $pid:ident], move |$($a:ident: $t:ty),*| $($tail:tt)*) => {{
        #![allow(unused_variables)]
        if $gate {
            let $h = ::std::sync::Arc::clone(&$handles);
            let $pid = ::std::string::ToString::to_string($pid_src);
            $engine.register_fn($name, move |$($a: $t),*| $($tail)*);
        }
    }};
}

/// 常驻宿主 API：日志 / 时钟 / JSON / 标准库 / host_call / ui_toast。
fn register_core(
    engine: &mut Engine,
    permissions: &HashSet<String>,
    handles: &Arc<HostHandles>,
    plugin_id: &str,
) {
    host_fn!(always engine, handles, plugin_id, "log_info", [h, pid], move |msg: &str| {
        push_log(&h, &pid, LogLevel::Info, msg)
    });
    host_fn!(always engine, handles, plugin_id, "log_warn", [h, pid], move |msg: &str| {
        push_log(&h, &pid, LogLevel::Warn, msg)
    });
    host_fn!(always engine, handles, plugin_id, "log_error", [h, pid], move |msg: &str| {
        push_log(&h, &pid, LogLevel::Error, msg)
    });
    // 结构化日志（roadmap §4.6 log_kv）：kv 为 object map，随条目进宿主
    // 日志面板与落盘。三档 level 收进一个函数（字符串参数），与 ui_toast
    // 的取值风格对齐；非 object map / 未知 level 报脚本错误给行动指引。
    host_fn!(always engine, handles, plugin_id, "log_kv", [h, pid],
    move |level: &str, msg: &str, kv: Dynamic| -> Result<(), Box<rhai::EvalAltResult>> {
        let lvl = match level {
            "info" | "ok" => LogLevel::Info,
            "warn" => LogLevel::Warn,
            "error" => LogLevel::Error,
            _ => {
                return Err(script_err(
                    "log_kv 的 level 只接受 \"info\"/\"warn\"/\"error\"（\"ok\" 视作 info）",
                ));
            }
        };
        let kv_json = crate::json::dynamic_to_json(&kv);
        if !kv_json.is_object() {
            return Err(script_err(
                "log_kv 的 kv 必须是 object map，如 log_kv(\"info\", \"完成\", #{count: 3})",
            ));
        }
        push_log_kv(&h, &pid, lvl, msg, Some(kv_json));
        Ok(())
    });
    engine.register_fn("now_ms", || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    });

    // 插件 toast 通知：经 UiDelegate 转发宿主右下角提示。
    host_fn!(gated_when engine, permissions.contains("ui") && ui_ready(handles),
    handles, plugin_id, "ui_toast", [h, pid],
    move |level: &str, message: &str| {
        let ui = std::sync::Arc::clone(lock_read(&h.ui).as_ref().unwrap());
        ui.toast(&pid, level, message);
    });

    // 带动作按钮的 toast（roadmap §4.6）：actions 是 [{label, id}] 数组，
    // 点击由宿主经 `toast_action` hook 回投 {plugin_id, id, label}——脚本
    // 侧须 register_hook("toast_action", …) 才收得到。数量钳制 1..=3
    // （0 个按钮该用 ui_toast，>3 挤爆右下角卡片）；缺字段/空 label 报
    // 脚本错误，避免宿主渲染出可点击但无语义的按钮。
    host_fn!(gated_when engine, permissions.contains("ui") && ui_ready(handles),
    handles, plugin_id, "ui_toast_actions", [h, pid],
    move |level: &str, message: &str, actions: Dynamic| -> Result<(), Box<rhai::EvalAltResult>> {
        let actions = parse_toast_actions(&actions)?;
        let ui = std::sync::Arc::clone(lock_read(&h.ui).as_ref().unwrap());
        ui.toast_actions(&pid, level, message, &actions);
        Ok(())
    });

    // 插件主动请求重渲染（roadmap §2.2 P0-3）：语义 = 宿主重新调用该插件
    // 全部 render/open_fn。同 ui_toast 的双门（ui 权限 + UiDelegate 就绪）；
    // 宿主没实现 refresh（default no-op）时调用无害，故函数照常注册。
    if permissions.contains("ui") && ui_ready(handles) {
        let h = Arc::clone(handles);
        let pid = plugin_id.to_string();
        engine.register_fn("ui_refresh", move || {
            let ui = std::sync::Arc::clone(lock_read(&h.ui).as_ref().unwrap());
            ui.refresh(&pid);
        });
    }

    // 任务错误守门（roadmap §2.1 P0-2）：on_task_done 的 res.error 是
    // string 或 map 双形态，脚本侧不再 msg.contains(...) 嗅探，统一问
    // err_code 取机器可读的错误码。
    engine.register_fn("err_code", |res: Dynamic| -> String {
        let res = crate::json::dynamic_to_json(&res);
        if res
            .get("ok")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            return String::new();
        }
        match res.get("error") {
            Some(serde_json::Value::String(s)) => s.clone(),
            Some(serde_json::Value::Object(m)) => m
                .get("code")
                .and_then(serde_json::Value::as_str)
                .or_else(|| m.get("message").and_then(serde_json::Value::as_str))
                .unwrap_or_default()
                .to_string(),
            _ => String::new(),
        }
    });

    // 宿主处理器查询入口（常驻；handler 权限在调用点按 manifest 校验，
    // 调用者插件 id 一并下发——handler 可按调用者隔离资源）。
    if !lock_read(&handles.handlers).is_empty() {
        let table = Arc::clone(&handles.handlers);
        let perms = permissions.clone();
        let pid = plugin_id.to_string();
        engine.register_fn(
            "host_call",
            move |name: &str, payload: Dynamic| -> Result<Dynamic, Box<rhai::EvalAltResult>> {
                let payload_json = crate::json::dynamic_to_json(&payload);
                // 先解析后执行：处理器是宿主代码，不在持表锁时跑。
                let target = lock_read(&table).resolve(name, &perms);
                let result = match target {
                    Ok(func) => func(&pid, &payload_json),
                    Err(msg) => Err(msg),
                };
                match result {
                    Ok(v) => Ok(crate::json::json_to_dynamic(&v)),
                    Err(msg) => Err(script_err(msg)),
                }
            },
        );
    }

    // 宿主自定义扩展点登记（宿主登记了种类才存在，与 host_call 同一条件；
    // 种类声明的权限在调用点按 manifest 校验）。两个 arity：匿名登记
    // `register_extension(kind, fn_name, opts)` 与带 id 的
    // `register_extension(kind, id, fn_name, opts)`。
    if !lock_read(&handles.extension_kinds).is_empty() {
        let (h3, perms3, pid3) = (
            Arc::clone(handles),
            permissions.clone(),
            plugin_id.to_string(),
        );
        engine.register_fn(
            "register_extension",
            move |kind: &str,
                  fn_name: &str,
                  opts: Dynamic|
                  -> Result<String, Box<rhai::EvalAltResult>> {
                submit_extension(&h3, &pid3, &perms3, kind, "", fn_name, opts)
            },
        );
        let (h4, perms4, pid4) = (
            Arc::clone(handles),
            permissions.clone(),
            plugin_id.to_string(),
        );
        engine.register_fn(
            "register_extension",
            move |kind: &str,
                  id: &str,
                  fn_name: &str,
                  opts: Dynamic|
                  -> Result<String, Box<rhai::EvalAltResult>> {
                submit_extension(&h4, &pid4, &perms4, kind, id, fn_name, opts)
            },
        );
        // 撤销登记：按 id 摘一条，或把这个种类里自己的登记全摘掉（返回条数）
        let h5 = Arc::clone(handles);
        let pid5 = plugin_id.to_string();
        engine.register_fn(
            "unregister_extension",
            move |kind: &str, id: &str| -> Result<i64, Box<rhai::EvalAltResult>> {
                if !lock_read(&h5.extension_kinds).contains_key(kind) {
                    return Err(script_err(format!("未知的扩展点种类 {kind:?}")));
                }
                Ok(i64::from(
                    lock_write(&h5.registry).remove_extension(&pid5, kind, id),
                ))
            },
        );
        let h6 = Arc::clone(handles);
        let pid6 = plugin_id.to_string();
        engine.register_fn(
            "unregister_extensions",
            move |kind: &str| -> Result<i64, Box<rhai::EvalAltResult>> {
                if !lock_read(&h6.extension_kinds).contains_key(kind) {
                    return Err(script_err(format!("未知的扩展点种类 {kind:?}")));
                }
                Ok(lock_write(&h6.registry).remove_extensions(&pid6, kind) as i64)
            },
        );
    }

    // JSON 解析（HTTP 响应等文本 → object map/array）。解析失败抛脚本错误。
    engine.register_fn(
        "json_parse",
        |text: &str| -> Result<Dynamic, Box<rhai::EvalAltResult>> {
            serde_json::from_str::<serde_json::Value>(text)
                .map(|v| crate::json::json_to_dynamic(&v))
                .map_err(|e| script_err(format!("json_parse 失败: {e}")))
        },
    );

    // 脚本标准库（纯函数：字符串工具 / 路径 / crc32 / json_stringify）。
    crate::stdlib::register(engine);
}

/// `register_extension` 两个 arity 的共用提交点（独立成 fn 而非捕获环境的
/// 闭包，理由同 [`submit_task_checked`]）：种类存在性 → 种类声明的权限 →
/// 登记。带 id 的登记撞上别的插件时 id 自动改成 `<id>@<插件 id>`，同一
/// 插件内重复才报脚本错误。
fn submit_extension(
    h: &Arc<HostHandles>,
    pid: &str,
    perms: &HashSet<String>,
    kind: &str,
    id: &str,
    fn_name: &str,
    opts: Dynamic,
) -> Result<String, Box<rhai::EvalAltResult>> {
    let (missing, opts_schema) = {
        let kinds = lock_read(&h.extension_kinds);
        let Some(decl) = kinds.get(kind) else {
            let mut names: Vec<String> = kinds.keys().cloned().collect();
            names.sort();
            return Err(script_err(format!(
                "未知的扩展点种类 {kind:?}（宿主已登记的种类: {names:?}）"
            )));
        };
        let missing: Vec<String> = decl
            .permissions
            .iter()
            .filter(|p| !perms.contains(*p))
            .cloned()
            .collect();
        (missing, decl.opts_schema.clone())
    };
    if !missing.is_empty() {
        return Err(script_err(format!(
            "扩展点种类 {kind:?} 需要权限 {missing:?}（manifest 没申请，或宿主没有授予）"
        )));
    }
    let opts = crate::json::dynamic_to_json(&opts);
    if !(opts.is_object() || opts.is_null()) {
        return Err(script_err(
            "register_extension 的 opts 必须是 object map（没有选项传 #{} 或 ()）",
        ));
    }
    let opts = if opts.is_null() {
        serde_json::Value::Object(Default::default())
    } else {
        opts
    };
    if let Some(schema) = &opts_schema
        && let Err(e) = crate::schema::validate(schema, &opts)
    {
        return Err(script_err(format!(
            "register_extension 的 opts 不符合种类 {kind:?} 的 schema: {e}"
        )));
    }
    let result = lock_write(&h.registry).add_extension(crate::registry::ExtensionEntry {
        kind: kind.to_string(),
        plugin_id: pid.to_string(),
        id: id.to_string(),
        fn_name: fn_name.to_string(),
        opts,
    });
    registered(h, pid, &format!("扩展点 {kind:?} 的 id"), id, result)
}

/// ui_toast_actions 的 actions 解析（纯函数，可单测）：rhai 数组
/// `[{label, id}]` → ToastAction 列表。经 dynamic_to_json 走统一的
/// JSON 转换层（object map 键序/嵌套语义已在那里钉住），这里只做形状
/// 校验：非数组、数量越界（1..=3）、缺 label/id、空 label 都报脚本
/// 错误——错误消息带正确形态示例，作者照抄即可修。
fn parse_toast_actions(actions: &Dynamic) -> Result<Vec<ToastAction>, Box<rhai::EvalAltResult>> {
    let v = crate::json::dynamic_to_json(actions);
    let arr = v.as_array().ok_or_else(|| {
        script_err("ui_toast_actions 的 actions 必须是数组，如 [#{label: \"重试\", id: \"retry\"}]")
    })?;
    if arr.is_empty() {
        return Err(script_err(
            "ui_toast_actions 的 actions 不能为空（不带按钮请用 ui_toast）",
        ));
    }
    if arr.len() > 3 {
        return Err(script_err(
            "ui_toast_actions 的 actions 最多 3 个（右下角卡片空间有限）",
        ));
    }
    arr.iter()
        .map(|item| {
            let obj = item.as_object().ok_or_else(|| {
                script_err("ui_toast_actions 的每个 action 必须是 #{label: …, id: …} map")
            })?;
            let label = obj
                .get("label")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| script_err("ui_toast_actions 的 action 缺少非空 label 字段"))?
                .to_string();
            let id = obj
                .get("id")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| script_err("ui_toast_actions 的 action 缺少 id 字段"))?
                .to_string();
            Ok(ToastAction { label, id })
        })
        .collect()
}

/// 登记结果 → 脚本返回值：返回最终采用的 id。id 被别的插件占用而改过名时
/// 写告警日志（脚本引用自己的登记要用返回值，如 `ui_open_modal`）。
fn registered(
    h: &HostHandles,
    pid: &str,
    what: &str,
    id: &str,
    result: Result<(String, bool), String>,
) -> Result<String, Box<rhai::EvalAltResult>> {
    match result {
        Ok((final_id, true)) => {
            push_log(
                h,
                pid,
                LogLevel::Warn,
                &format!("{what} {id:?} 已被其他插件占用，本插件的登记改用 {final_id:?}"),
            );
            Ok(final_id)
        }
        Ok((final_id, false)) => Ok(final_id),
        Err(msg) => Err(script_err(msg)),
    }
}

fn register_commands(
    engine: &mut Engine,
    permissions: &HashSet<String>,
    handles: &Arc<HostHandles>,
    plugin_id: &str,
) {
    host_fn!(gated engine, permissions, handles, plugin_id, "commands",
    "register_command", [h, pid], move |name: &str, fn_name: &str| -> Result<String, Box<rhai::EvalAltResult>> {
        let result = lock_write(&h.registry).add_command(crate::registry::CommandEntry {
            plugin_id: pid.to_string(),
            name: name.to_string(),
            fn_name: fn_name.to_string(),
        });
        registered(&h, &pid, "命令名", name, result)
    });
    host_fn!(gated engine, permissions, handles, plugin_id, "commands",
    "unregister_command", [h, pid], move |name: &str| -> bool {
        lock_write(&h.registry).remove_command(&pid, name)
    });
}

fn register_menus(
    engine: &mut Engine,
    permissions: &HashSet<String>,
    handles: &Arc<HostHandles>,
    plugin_id: &str,
) {
    host_fn!(gated engine, permissions, handles, plugin_id, "menu",
    "register_menu", [h, pid], move |path: &str, fn_name: &str| {
        lock_write(&h.registry).add_menu(crate::registry::MenuEntry {
            plugin_id: pid.to_string(),
            path: path.to_string(),
            fn_name: fn_name.to_string(),
            tray: false,
        })
    });
    host_fn!(gated engine, permissions, handles, plugin_id, "menu",
    "unregister_menu", [h, pid], move |path: &str, fn_name: &str| -> bool {
        lock_write(&h.registry).remove_menu(&pid, path, fn_name, false)
    });
    // ROM 右键/卡片菜单条目（点击时宿主传 {path, name} 上下文）
    host_fn!(gated engine, permissions, handles, plugin_id, "menu",
    "register_context_menu", [h, pid], move |label: &str, fn_name: &str| {
        lock_write(&h.registry).add_context_menu(crate::registry::ContextMenuEntry {
            plugin_id: pid.to_string(),
            label: label.to_string(),
            fn_name: fn_name.to_string(),
        })
    });
    host_fn!(gated engine, permissions, handles, plugin_id, "menu",
    "unregister_context_menu", [h, pid], move |label: &str, fn_name: &str| -> bool {
        lock_write(&h.registry).remove_context_menu(&pid, label, fn_name)
    });
}

fn register_tray(
    engine: &mut Engine,
    permissions: &HashSet<String>,
    handles: &Arc<HostHandles>,
    plugin_id: &str,
) {
    host_fn!(gated engine, permissions, handles, plugin_id, "tray",
    "register_tray_item", [h, pid], move |path: &str, fn_name: &str| {
        lock_write(&h.registry).add_menu(crate::registry::MenuEntry {
            plugin_id: pid.to_string(),
            path: path.to_string(),
            fn_name: fn_name.to_string(),
            tray: true,
        })
    });
    host_fn!(gated engine, permissions, handles, plugin_id, "tray",
    "unregister_tray_item", [h, pid], move |path: &str, fn_name: &str| -> bool {
        lock_write(&h.registry).remove_menu(&pid, path, fn_name, true)
    });
}

fn register_panels(
    engine: &mut Engine,
    permissions: &HashSet<String>,
    handles: &Arc<HostHandles>,
    plugin_id: &str,
) {
    host_fn!(gated engine, permissions, handles, plugin_id, "panel",
    "register_panel", [h, pid], move |id: &str, render_fn: &str, zone: &str| -> Result<String, Box<rhai::EvalAltResult>> {
        let result = lock_write(&h.registry).add_panel(crate::registry::PanelEntry {
            plugin_id: pid.to_string(),
            id: id.to_string(),
            render_fn: render_fn.to_string(),
            default_zone: zone.to_string(),
        });
        registered(&h, &pid, "面板 id", id, result)
    });
    host_fn!(gated engine, permissions, handles, plugin_id, "panel",
    "unregister_panel", [h, pid], move |id: &str| -> bool {
        lock_write(&h.registry).remove_panel(&pid, id)
    });
}

fn register_modals(
    engine: &mut Engine,
    permissions: &HashSet<String>,
    handles: &Arc<HostHandles>,
    plugin_id: &str,
) {
    host_fn!(gated engine, permissions, handles, plugin_id, "modal",
    "register_modal", [h, pid], move |id: &str, title: &str, open_fn: &str| -> Result<String, Box<rhai::EvalAltResult>> {
        let result = lock_write(&h.registry).add_modal(crate::registry::ModalEntry {
            plugin_id: pid.to_string(),
            id: id.to_string(),
            title: title.to_string(),
            open_fn: open_fn.to_string(),
        });
        registered(&h, &pid, "modal id", id, result)
    });
    host_fn!(gated engine, permissions, handles, plugin_id, "modal",
    "unregister_modal", [h, pid], move |id: &str| -> bool {
        lock_write(&h.registry).remove_modal(&pid, id)
    });

    // 插件主动打开/关闭自己的 modal：经 UiDelegate 转发宿主 UI。
    // （modal 权限 + 宿主已注册 UiDelegate——没人消费宁可不存在）
    host_fn!(gated_when engine, permissions.contains("modal") && ui_ready(handles),
    handles, plugin_id, "ui_open_modal", [h, pid],
    move |modal_id: &str| {
        let ui = std::sync::Arc::clone(lock_read(&h.ui).as_ref().unwrap());
        ui.open_modal(&pid, modal_id);
    });
    host_fn!(gated_when engine, permissions.contains("modal") && ui_ready(handles),
    handles, plugin_id, "ui_close_modal", [h, pid],
    move |modal_id: &str| {
        let ui = std::sync::Arc::clone(lock_read(&h.ui).as_ref().unwrap());
        ui.close_modal(&pid, modal_id);
    });
}

fn register_pages(
    engine: &mut Engine,
    permissions: &HashSet<String>,
    handles: &Arc<HostHandles>,
    plugin_id: &str,
) {
    host_fn!(gated engine, permissions, handles, plugin_id, "page",
    "register_page", [h, pid], move |id: &str, title: &str, open_fn: &str| -> Result<String, Box<rhai::EvalAltResult>> {
        let result = lock_write(&h.registry).add_page(crate::registry::PageEntry {
            plugin_id: pid.to_string(),
            id: id.to_string(),
            title: title.to_string(),
            open_fn: open_fn.to_string(),
        });
        registered(&h, &pid, "page id", id, result)
    });
    host_fn!(gated engine, permissions, handles, plugin_id, "page",
    "unregister_page", [h, pid], move |id: &str| -> bool {
        lock_write(&h.registry).remove_page(&pid, id)
    });

    // 插件主动打开/关闭自己的平铺页面：经 UiDelegate 转发宿主 UI。
    // （page 权限 + 宿主已注册 UiDelegate——没人消费宁可不存在）
    host_fn!(gated_when engine, permissions.contains("page") && ui_ready(handles),
    handles, plugin_id, "ui_open_page", [h, pid],
    move |page_id: &str| {
        let ui = std::sync::Arc::clone(lock_read(&h.ui).as_ref().unwrap());
        ui.open_page(&pid, page_id);
    });
    host_fn!(gated_when engine, permissions.contains("page") && ui_ready(handles),
    handles, plugin_id, "ui_close_page", [h, pid],
    move |page_id: &str| {
        let ui = std::sync::Arc::clone(lock_read(&h.ui).as_ref().unwrap());
        ui.close_page(&pid, page_id);
    });
}

/// 游戏界面 chrome 槽位（ui-customization.md §2 / P1）：宿主在游戏运行
/// 页渲染插件描述树层，画布占位 `x_game_canvas` 由宿主替换渲染——插件
/// 拿不到画布句柄。
///
/// 两个 arity（rhai 按参数个数分派，同 task_run 先例）：
/// - arity-2：`register_game_chrome(id, render_fn)`
/// - arity-3：`register_game_chrome(id, render_fn, prefs_fn)`，prefs_fn
///   返回 `#{ hide: ["status_bar", …] }`；传 "" 或 () 视为未提供。
fn register_chrome(
    engine: &mut Engine,
    permissions: &HashSet<String>,
    handles: &Arc<HostHandles>,
    plugin_id: &str,
) {
    host_fn!(gated engine, permissions, handles, plugin_id, "chrome",
    "unregister_game_chrome", [h, pid], move |id: &str| -> bool {
        lock_write(&h.registry).remove_game_chrome(&pid, id)
    });
    host_fn!(gated engine, permissions, handles, plugin_id, "chrome",
    "register_game_chrome", [h, pid], move |id: &str, render_fn: &str| -> Result<String, Box<rhai::EvalAltResult>> {
        let result = lock_write(&h.registry).add_game_chrome(crate::registry::GameChromeEntry {
            plugin_id: pid.to_string(),
            id: id.to_string(),
            render_fn: render_fn.to_string(),
            prefs_fn: None,
        });
        registered(&h, &pid, "game chrome id", id, result)
    });
    host_fn!(gated engine, permissions, handles, plugin_id, "chrome",
    "register_game_chrome", [h, pid], move |id: &str, render_fn: &str, prefs_fn: Dynamic| -> Result<String, Box<rhai::EvalAltResult>> {
        // prefs_fn 双形态归一：空串与 ()（脚本不想要可选参时的惯用占位）
        // 都视为未提供。
        let prefs_fn = if prefs_fn.is_unit() {
            String::new()
        } else {
            prefs_fn.into_string().map_err(|_| {
                script_err("register_game_chrome 的 prefs_fn 必须是字符串函数名（无则传 \"\" 或 ()）")
            })?
        };
        let result = lock_write(&h.registry).add_game_chrome(crate::registry::GameChromeEntry {
            plugin_id: pid.to_string(),
            id: id.to_string(),
            render_fn: render_fn.to_string(),
            prefs_fn: (!prefs_fn.is_empty()).then_some(prefs_fn),
        });
        registered(&h, &pid, "game chrome id", id, result)
    });
}

/// 游戏库列表视图提供者（ui-customization.md §3 / P2）：插件整体接管
/// 库页「游戏列表区」的布局与视觉。
///
/// **双权限门**（`gated_when`，无单权限能表达「读写库数据 + 画 UI」的
/// 组合）：manifest 须同时申请 `library`（快照数据 + open_rom 启动链路）
/// **和** `ui`（描述树渲染与 ui_event 回投）才存在该函数——只申请其一
/// 时函数不存在（构建期 gating，与权限哲学一致）。capability 表把它
/// 登记在 `library` 名下（permission_for_fn 单权限反查取首个命中，
/// 提示文案里说明双门）。
fn register_library_views(
    engine: &mut Engine,
    permissions: &HashSet<String>,
    handles: &Arc<HostHandles>,
    plugin_id: &str,
) {
    host_fn!(gated_when engine,
    permissions.contains("library") && permissions.contains("ui"),
    handles, plugin_id, "register_library_view",
    [h, pid], move |id: &str, label: &str, render_fn: &str| -> Result<String, Box<rhai::EvalAltResult>> {
        let result = lock_write(&h.registry).add_library_view(crate::registry::LibraryViewEntry {
            plugin_id: pid.to_string(),
            id: id.to_string(),
            label: label.to_string(),
            render_fn: render_fn.to_string(),
            owns_filter_row: false,
        });
        registered(&h, &pid, "库视图 id", id, result)
    });
    // 4 参重载（rhai 按参数个数分派，3 参老插件不受影响）：opts =
    // #{ owns_filter_row: true } 声明视图自绘平台筛选行——宿主内置筛选
    // chips 让位，平台切换由快照 platforms/filter + set_library_filter 承接。
    host_fn!(gated_when engine,
    permissions.contains("library") && permissions.contains("ui"),
    handles, plugin_id, "register_library_view",
    [h, pid], move |id: &str, label: &str, render_fn: &str, opts: rhai::Dynamic| -> Result<String, Box<rhai::EvalAltResult>> {
        let opts = crate::json::dynamic_to_json(&opts);
        let owns_filter_row = opts
            .get("owns_filter_row")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let result = lock_write(&h.registry).add_library_view(crate::registry::LibraryViewEntry {
            plugin_id: pid.to_string(),
            id: id.to_string(),
            label: label.to_string(),
            render_fn: render_fn.to_string(),
            owns_filter_row,
        });
        registered(&h, &pid, "库视图 id", id, result)
    });
    host_fn!(gated_when engine,
    permissions.contains("library") && permissions.contains("ui"),
    handles, plugin_id, "unregister_library_view",
    [h, pid], move |id: &str| -> bool {
        lock_write(&h.registry).remove_library_view(&pid, id)
    });
}

fn register_hooks(
    engine: &mut Engine,
    permissions: &HashSet<String>,
    handles: &Arc<HostHandles>,
    plugin_id: &str,
) {
    host_fn!(gated engine, permissions, handles, plugin_id, "hooks",
    "register_hook", [h, pid], move |event: &str, fn_name: &str| {
        {
            let known = lock_read(&h.known_events);
            if !known.contains_key(event) {
                let names: Vec<&str> = known.keys().map(String::as_str).collect();
                crate::plugin::push_log(
                    &h,
                    &pid,
                    LogLevel::Warn,
                    &format!(
                        "hook 事件 {event:?} 不在宿主已知事件列表（{names:?}），可能永远不会触发"
                    ),
                );
            }
        }
        lock_write(&h.registry).add_hook(crate::registry::HookEntry {
            plugin_id: pid.to_string(),
            event: event.to_string(),
            fn_name: fn_name.to_string(),
        })
    });
    // 撤销订阅：同一个 (event, fn_name) 登记过几次就摘掉几条，返回条数
    host_fn!(gated engine, permissions, handles, plugin_id, "hooks",
    "unregister_hook", [h, pid], move |event: &str, fn_name: &str| -> i64 {
        lock_write(&h.registry).remove_hooks(&pid, event, fn_name) as i64
    });
}

fn register_storage(
    engine: &mut Engine,
    permissions: &HashSet<String>,
    handles: &Arc<HostHandles>,
    plugin_id: &str,
    max_keys: usize,
    max_value_size: usize,
) {
    host_fn!(gated engine, permissions, handles, plugin_id, "storage",
    "storage_set", [h, pid], move |key: &str, value: Dynamic| -> Result<(), Box<rhai::EvalAltResult>> {
        let v = crate::json::dynamic_to_json(&value);
        // 配额：引擎限额管不到宿主侧 HashMap，这里单独设防
        // （500ms 时间片内能塞几百 MB，失控插件会把宿主内存吃穿）。
        let size = serde_json::to_string(&v).map(|s| s.len()).unwrap_or(usize::MAX);
        if size > max_value_size {
            return Err(script_err(format!(
                "storage_set 值过大（{size} 字节 > 上限 {max_value_size}）"
            )));
        }
        let mut store = lock(&h.storage);
        let ns = (pid.to_string(), key.to_string());
        let existed = store.contains_key(&ns);
        if !existed && store.count_keys_for(&pid) >= max_keys {
            return Err(script_err(format!(
                "storage 键数达到上限 {max_keys}（先 storage_delete 或 storage_clear）"
            )));
        }
        store.set(ns, v);
        Ok(())
    });
    host_fn!(gated engine, permissions, handles, plugin_id, "storage",
    "storage_get", [h, pid], move |key: &str| -> Dynamic {
        // 后端 trait 返回自有所有权 Value（redb 反序列化天然是值拷贝），
        // 借 json_to_dynamic 需要 &Value，先 as_ref 对齐
        lock(&h.storage)
            .get(&(pid.to_string(), key.to_string()))
            .as_ref()
            .map(crate::json::json_to_dynamic)
            .unwrap_or(Dynamic::UNIT)
    });
    // 缺键返回 default（roadmap §2.3 P0-6）：消灭两个真实插件里散布的
    // 「storage_get 后 type_of 判 unit 再归一化」三行样板。键存在但值为
    // null 时返回 null（存储的是写入值，不做二次语义）。
    host_fn!(gated engine, permissions, handles, plugin_id, "storage",
    "storage_get_or", [h, pid], move |key: &str, default: Dynamic| -> Dynamic {
        lock(&h.storage)
            .get(&(pid.to_string(), key.to_string()))
            .as_ref()
            .map(crate::json::json_to_dynamic)
            .unwrap_or(default)
    });
    host_fn!(gated engine, permissions, handles, plugin_id, "storage",
    "storage_delete", [h, pid], move |key: &str| -> bool {
        lock(&h.storage)
            .delete(&(pid.to_string(), key.to_string()))
    });
    // （无参闭包过不了 host_fn! 宏的参数表模式，直接注册）
    if permissions.contains("storage") {
        let h = Arc::clone(handles);
        let pid = plugin_id.to_string();
        engine.register_fn("storage_keys", move || -> Dynamic {
            let keys: Vec<Dynamic> = lock(&h.storage)
                .keys_for(&pid)
                .into_iter()
                .map(Dynamic::from)
                .collect();
            Dynamic::from(keys)
        });
    }
    if permissions.contains("storage") {
        let h = Arc::clone(handles);
        let pid = plugin_id.to_string();
        engine.register_fn("storage_clear", move || -> rhai::INT {
            lock(&h.storage).retain_plugin(&pid) as rhai::INT
        });
    }
}

/// 插件配置（`config` 权限 + manifest `[[config]]` 声明）：脚本侧读写
/// 入口。值层校验/存储键前缀见 [`crate::config`]；持久化与 storage_*
/// 共用同一后端（配额/节流刷盘/检查器全复用），键名空间隔离。
/// `config_schema` 是 manifest 声明的克隆（注册期捕获，'static 闭包要求）。
fn register_config(
    engine: &mut Engine,
    permissions: &HashSet<String>,
    handles: &Arc<HostHandles>,
    plugin_id: &str,
    config_schema: Vec<crate::manifest::ConfigItem>,
    max_value_size: usize,
) {
    // 每个 host_fn! 各自 clone 一份 schema（move 闭包 'static 要求）。
    let get_schema = config_schema.clone();
    host_fn!(gated engine, permissions, handles, plugin_id, "config",
    "config_get", [h, pid], move |key: &str| -> Result<Dynamic, Box<rhai::EvalAltResult>> {
        let config_schema = &get_schema;
        let Some(item) = config_schema.iter().find(|i| i.key == key) else {
            return Err(script_err(format!(
                "config_get: 键 {key:?} 未在 manifest [[config]] 声明（声明的键: {:?}）",
                config_schema.iter().map(|i| i.key.as_str()).collect::<Vec<_>>()
            )));
        };
        let v = lock(&h.storage)
            .get(&(pid.to_string(), crate::config::storage_key(key)))
            .unwrap_or_else(|| crate::config::default_json(item));
        Ok(crate::json::json_to_dynamic(&v))
    });
    let set_schema = config_schema.clone();
    host_fn!(gated engine, permissions, handles, plugin_id, "config",
    "config_set", [h, pid], move |key: &str, value: Dynamic| -> Result<(), Box<rhai::EvalAltResult>> {
        let config_schema = &set_schema;
        let Some(item) = config_schema.iter().find(|i| i.key == key) else {
            return Err(script_err(format!(
                "config_set: 键 {key:?} 未在 manifest [[config]] 声明（声明的键: {:?}）",
                config_schema.iter().map(|i| i.key.as_str()).collect::<Vec<_>>()
            )));
        };
        let v = crate::json::dynamic_to_json(&value);
        crate::config::validate_value(item, &v).map_err(script_err)?;
        let size = serde_json::to_string(&v).map(|s| s.len()).unwrap_or(usize::MAX);
        if size > max_value_size {
            return Err(script_err(format!(
                "config_set 值过大（{size} 字节 > 上限 {max_value_size}）"
            )));
        }
        lock(&h.storage).set((pid.to_string(), crate::config::storage_key(key)), v);
        Ok(())
    });
    // 全部已声明键的当前值（未写入的键回默认值）——插件「恢复出厂」前
    // 的快照、UI 汇总展示都从这里拿。
    if permissions.contains("config") {
        let h = Arc::clone(handles);
        let pid = plugin_id.to_string();
        let schema = config_schema.clone();
        engine.register_fn("config_all", move || -> Dynamic {
            let store = lock(&h.storage);
            let mut map = serde_json::Map::new();
            for item in &schema {
                let v = store
                    .get(&(pid.clone(), crate::config::storage_key(&item.key)))
                    .unwrap_or_else(|| crate::config::default_json(item));
                map.insert(item.key.clone(), v);
            }
            crate::json::json_to_dynamic(&serde_json::Value::Object(map))
        });
        // 恢复全部声明键的默认值（删 cfg.* 写入），返回删除数。
        let h = Arc::clone(handles);
        let pid = plugin_id.to_string();
        let schema = config_schema.clone();
        engine.register_fn("config_reset", move || -> rhai::INT {
            let mut store = lock(&h.storage);
            let mut n = 0;
            for item in &schema {
                if store.delete(&(pid.clone(), crate::config::storage_key(&item.key))) {
                    n += 1;
                }
            }
            n as rhai::INT
        });
    }
}

/// 两个 arity 的 task_run 共用的提交点：net 门控 + URL 白名单 + submit。
/// 独立成 fn（而非捕获环境的闭包）——register_fn 要求 'static，闭包会
/// 借用局部 net_urls；独成函数也避免重载之间复制权限校验逻辑（漏一处
/// 就是安全洞）。
#[allow(clippy::too_many_arguments)]
fn submit_task_checked(
    net_granted: bool,
    declared_urls: &[String],
    h: &Arc<HostHandles>,
    pid: &str,
    perms: &HashSet<String>,
    kind: &str,
    payload: Dynamic,
    tag: &str,
) -> Result<u64, Box<rhai::EvalAltResult>> {
    // 宿主描述文件给这类任务声明了权限（如启动游戏要 library）：提交点
    // 统一校验，runner 作者不必各自设防。
    if let Some(permission) = h.tasks.required_permission(kind)
        && !perms.contains(&permission)
    {
        return Err(script_err(format!(
            "任务类型 {kind:?} 需要 manifest permissions 申请 {permission:?} 权限"
        )));
    }
    let mut payload = crate::json::dynamic_to_json(&payload);
    crate::tasks::inject_plugin_id(&mut payload, pid);
    // 出站声明统一门（roadmap §2.1 P1-3，安全修复）：不再特判
    // HTTP_TASK_KIND——runner 经 net_decl 自己声明该任务要访问的 URL
    // （None = 非网络任务），提交点统一执行 net 权限 + net_urls 白名单
    // 两道门。宿主定制 kind（cover-scraper 的数据源类）从此绕不过
    // 出站声明：插件对用户承诺的域名清单对全部网络任务生效。
    if let Some(url) = h
        .tasks
        .resolve_runner(kind)
        .and_then(|r| r.net_decl(kind, &payload))
    {
        if !net_granted {
            return Err(script_err(format!(
                "任务类型 {kind:?} 需要 manifest permissions 申请 \"net\" 权限"
            )));
        }
        if let Err(e) = crate::net::url_allowed(declared_urls, &url) {
            return Err(script_err(e));
        }
    }
    h.tasks.submit(pid, kind, payload, tag).map_err(script_err)
}

fn register_tasks(
    engine: &mut Engine,
    permissions: &HashSet<String>,
    handles: &Arc<HostHandles>,
    plugin_id: &str,
    net_urls: &[String],
) {
    // 网络类任务 kind 额外要求 "net" 权限：由 runner 的 net_decl 声明
    // 该任务要访问的 URL，提交点（submit_task_checked）统一校验——无
    // net 权限的插件调了同步报错，与权限 gating 哲学一致：报错信息给
    // 行动指引。
    let net_granted = permissions.contains("net");
    // manifest net_urls 声明（空 = 不在 URL 层限制）：提交点校验，
    // 越权请求根本不会发出去。（两份克隆：两个 task_run 重载的闭包
    // 都是 'static，各持一份。）
    let declared_urls: Vec<String> = net_urls.to_vec();
    let urls2: Vec<String> = net_urls.to_vec();
    let perms1 = permissions.clone();
    let perms2 = permissions.clone();
    // task_run 立即返回 id，不阻塞 UI；结果由宿主 poll_tasks 回投 on_task_done。
    // 两个闭包各自 move 一份白名单（'static 要求，无法共享借用）。
    host_fn!(gated engine, permissions, handles, plugin_id, "tasks",
    "task_run", [h, pid], move |kind: &str, payload: Dynamic| -> Result<u64, Box<rhai::EvalAltResult>> {
        submit_task_checked(
            net_granted,
            &declared_urls,
            &h,
            &pid,
            &perms1,
            kind,
            payload,
            "",
        )
    });
    // arity-3 重载（rhai 按参数个数分派，roadmap §2.1 P0-1）：tag 标记发起
    // 方，on_task_done 的 res.tag 分派回调——替代两个真实插件逼出的 stage
    // 字符串状态机。旧 arity-2 调用不变（tag 记空串）。
    host_fn!(gated engine, permissions, handles, plugin_id, "tasks",
    "task_run", [h, pid], move |kind: &str, payload: Dynamic, tag: &str| -> Result<u64, Box<rhai::EvalAltResult>> {
        submit_task_checked(net_granted, &urls2, &h, &pid, &perms2, kind, payload, tag)
    });
    // 本插件未回投任务数（roadmap §2.1 P1-2）：配合 tag 后
    // 「busy = 有 pending 任务」成为一行守卫，替换 stage 判断。
    // （无参闭包过不了 host_fn! 宏的参数表模式，直接注册，同 storage_keys。）
    if permissions.contains("tasks") {
        let h = Arc::clone(handles);
        let pid = plugin_id.to_string();
        engine.register_fn("task_pending", move || -> rhai::INT {
            h.tasks.pending_count(&pid) as rhai::INT
        });
    }
    // 只能取消自己的未完成任务；已完成的任务取消 = 丢弃尚未回投的结果。
    // 参数取 INT（脚本侧 task_run 的返回值经 storage 往返就是 INT），
    // 负值直接报 false。
    host_fn!(gated engine, permissions, handles, plugin_id, "tasks",
    "task_cancel", [h, pid], move |task_id: rhai::INT| -> bool {
        task_id >= 0 && h.tasks.cancel(&pid, task_id as u64)
    });
    // `task_run` 返回的就是 u64：直接 task_cancel(task_run(…)) 不必先转类型
    host_fn!(gated engine, permissions, handles, plugin_id, "tasks",
    "task_cancel", [h, pid], move |task_id: u64| -> bool {
        h.tasks.cancel(&pid, task_id)
    });
}

/// files 能力域（roadmap §2.4）：每插件一个宿主管的沙箱目录。
///
/// 双重 gating（与 ui_ready 同哲学——没人消费宁可不存在）：
/// - `files` 权限 **且** 宿主已 `set_files_root` → 基础文件函数存在；
/// - 再加宿主已 `set_file_export_handler` → `file_copy` 导出函数存在。
///
/// 两处都须在加载插件前配置（引擎构建期读条件）。
fn register_files(
    engine: &mut Engine,
    permissions: &HashSet<String>,
    handles: &Arc<HostHandles>,
    plugin_id: &str,
    policy: &SandboxPolicy,
    files_root: Option<PathBuf>,
) {
    let Some(root) = files_root else {
        return;
    };
    if !permissions.contains("files") {
        return;
    }
    let store = Arc::new(crate::files::FileStore::new(root, policy));
    let store_write = Arc::clone(&store);
    host_fn!(gated engine, permissions, handles, plugin_id, "files",
    "file_write_b64", [h, pid], move |name: &str, b64: &str| -> Result<(), Box<rhai::EvalAltResult>> {
        use base64::Engine as _;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| script_err(format!("file_write_b64: base64 解码失败: {e}")))?;
        store_write.write(&pid, name, &bytes).map_err(script_err)
    });
    // 每个 'static 闭包各持一份 Arc 克隆（同 register_tasks 的 urls2 模式）
    let store_read = Arc::clone(&store);
    // 不存在返回 ()（unit），存在返回 b64 字符串——脚本用 is_nil 判分叉
    host_fn!(gated engine, permissions, handles, plugin_id, "files",
    "file_read_b64", [h, pid], move |name: &str| -> Dynamic {
        use base64::Engine as _;
        match store_read.read(&pid, name) {
            Some(bytes) => {
                Dynamic::from(base64::engine::general_purpose::STANDARD.encode(bytes))
            }
            None => Dynamic::UNIT,
        }
    });
    let store_meta = Arc::clone(&store);
    // #{ exists: bool, size: i64 }——size 走 i64，脚本侧数值比较不踩 u64 边界
    host_fn!(gated engine, permissions, handles, plugin_id, "files",
    "file_meta", [h, pid], move |name: &str| -> Dynamic {
        let (exists, size) = store_meta.meta(&pid, name);
        crate::json::json_to_dynamic(&serde_json::json!({ "exists": exists, "size": size }))
    });
    let store_del = Arc::clone(&store);
    host_fn!(gated engine, permissions, handles, plugin_id, "files",
    "file_delete", [h, pid], move |name: &str| -> Result<bool, Box<rhai::EvalAltResult>> {
        store_del.delete(&pid, name).map_err(script_err)
    });
    // （无参闭包过不了 host_fn! 宏的参数表模式，直接注册，同 storage_keys。）
    if permissions.contains("files") {
        let store = Arc::clone(&store);
        let pid = plugin_id.to_string();
        engine.register_fn("file_list", move || -> Dynamic {
            let names: Vec<Dynamic> = store.list(&pid).into_iter().map(Dynamic::from).collect();
            Dynamic::from(names)
        });
    }

    // 导出通道：目标合法性（白名单目录等）完全由宿主 handler 负责，
    // core 不猜——没注册 handler 就连函数都不存在。
    if let Some(handler) = lock_read(&handles.file_export).clone() {
        let pid = plugin_id.to_string();
        engine.register_fn(
            "file_copy",
            move |name: &str, dest_path: &str| -> Result<(), Box<rhai::EvalAltResult>> {
                crate::files::FileStore::validate_name(name).map_err(script_err)?;
                handler(&pid, name, Path::new(dest_path)).map_err(script_err)
            },
        );
    }
}

/// 按策略构建沙箱引擎并注册权限门控的宿主 API。
///
/// 网络出站声明与 `[[config]]` 取自 `manifest`（前者供 `task_run("http", …)`
/// 提交点校验）。`timer` 是该插件专属的墙钟计时器（同插件调用串行，所以
/// 每插件一个就够）。最后把引擎交给宿主的 [`EngineHook`]。
pub(crate) fn build_engine(
    policy: &SandboxPolicy,
    manifest: &crate::manifest::PluginManifest,
    permissions: &HashSet<String>,
    handles: &Arc<HostHandles>,
    timer: &Arc<crate::plugin::EngineTimer>,
) -> Engine {
    let mut engine = Engine::new();
    let plugin_id = manifest.id.as_str();

    // ---- 资源限额 + 编译期封锁 ----
    apply_limits(&mut engine, policy);

    // ---- 时间片：超时中止当前调用 ----
    let timer = Arc::clone(timer);
    engine.on_progress(move |_ops| timer.progress_check());

    // ---- 模块封锁 ----
    if policy.block_modules {
        engine.set_module_resolver(rhai::module_resolvers::DummyModuleResolver::new());
    }

    // ---- 各能力域注册 ----
    register_core(&mut engine, permissions, handles, plugin_id);
    // HTML CSS 选择器（rhai-scraper）：纯计算、无 IO 无权限面，常驻注册。
    use rhai::packages::Package;
    rhai_scraper::ScraperPackage.register_into_engine(&mut engine);
    register_commands(&mut engine, permissions, handles, plugin_id);
    register_menus(&mut engine, permissions, handles, plugin_id);
    register_tray(&mut engine, permissions, handles, plugin_id);
    register_panels(&mut engine, permissions, handles, plugin_id);
    register_modals(&mut engine, permissions, handles, plugin_id);
    register_pages(&mut engine, permissions, handles, plugin_id);
    register_chrome(&mut engine, permissions, handles, plugin_id);
    register_library_views(&mut engine, permissions, handles, plugin_id);
    register_hooks(&mut engine, permissions, handles, plugin_id);
    register_storage(
        &mut engine,
        permissions,
        handles,
        plugin_id,
        policy.max_storage_keys,
        policy.max_storage_value_size,
    );
    register_config(
        &mut engine,
        permissions,
        handles,
        plugin_id,
        manifest.config.to_vec(),
        policy.max_storage_value_size,
    );
    register_tasks(
        &mut engine,
        permissions,
        handles,
        plugin_id,
        &manifest.net_urls,
    );
    // files 能力域（roadmap §2.4）：沙箱根目录在引擎构建期读取——
    // 宿主 set_files_root 须在加载插件之前。
    let files_root = lock_read(&handles.files_root).clone();
    register_files(
        &mut engine,
        permissions,
        handles,
        plugin_id,
        policy,
        files_root,
    );

    // ---- 宿主引擎钩子（pluginkit 自身 API 之后，见 EngineHook）----
    let ctx = EngineCtx {
        plugin_id,
        manifest,
        permissions,
    };
    let hooks = lock_read(&handles.engine_hooks).clone();
    for hook in &hooks {
        hook(&mut engine, &ctx);
    }

    engine
}

/// 引擎钩子的入参：正在为之构建引擎的那个插件。
pub struct EngineCtx<'a> {
    pub plugin_id: &'a str,
    pub manifest: &'a crate::manifest::PluginManifest,
    /// manifest 申请的权限集。宿主函数照 pluginkit 同一哲学门控：没申请
    /// 权限就不注册（函数不存在，而不是注册了再拦）。
    pub permissions: &'a HashSet<String>,
}

/// 引擎钩子：宿主在每个插件的引擎构建期拿到引擎，注册自己的原生函数
/// （`register_fn` / 自定义类型 / 静态模块…）。限额、模块封锁、时间片都已
/// 套好；pluginkit 自身的宿主 API 已注册完——同名同参数个数的注册会覆盖
/// 它，一般别这么做。原生函数向脚本报错用 [`script_err`]（运行时错误，
/// 计入该插件的熔断）。
///
/// 比 `host_call` 处理器多出来的能力：原生类型签名（不必 JSON 进出）、
/// `&mut` 参数（如 blob 原地改写）、自定义类型；代价是宿主要直接依赖 rhai。
pub type EngineHook = Arc<dyn Fn(&mut Engine, &EngineCtx<'_>) + Send + Sync>;

struct NoopUi;
impl UiDelegate for NoopUi {
    fn open_modal(&self, _plugin_id: &str, _modal_id: &str) {}
    fn toast(&self, _plugin_id: &str, _level: &str, _message: &str) {}
    fn close_modal(&self, _plugin_id: &str, _modal_id: &str) {}
}

/// 枚举完整 API 面：权限组 → 函数签名（排序）。
///
/// 用途：生成插件作者文档（docs/plugin-system/design/api.md）、
/// `tests/api_surface.rs` 防漂移快照。宿主常驻函数归入 `"always"` 组。
pub fn api_surface(policy: &SandboxPolicy) -> BTreeMap<String, Vec<String>> {
    let handles = Arc::new(HostHandles {
        registry: Arc::new(RwLock::new(Registry::new())),
        storage: Arc::new(std::sync::Mutex::new(Box::new(
            crate::storage::MemoryStore::new(),
        ))),
        logs: Arc::new(std::sync::Mutex::new(Default::default())),
        log_cap: 1000,
        tasks: Arc::new(TaskCenter::new()),
        handlers: Arc::new(RwLock::new(HandlerTable::default())),
        ui: RwLock::new(None),
        known_events: RwLock::new(crate::plugin::default_known_events()),
        // files 组也要撑开完整面：给占位 root + dummy 导出处理器
        // （路径只是注册条件，函数不会真正执行）。
        files_root: RwLock::new(Some(PathBuf::from("/tmp/pluginkit-api-surface-files"))),
        image_roots: RwLock::new(Vec::new()),
        image_cache: RwLock::new(HashMap::new()),
        file_export: RwLock::new(Some(Arc::new(
            |_pid: &str, _name: &str, _dest: &std::path::Path| Ok(()),
        ))),
        engine_hooks: RwLock::new(Vec::new()),
        host_permissions: RwLock::new(Default::default()),
        extension_kinds: RwLock::new(HashMap::from([(
            "example".to_string(),
            crate::registry::ExtensionKind {
                name: "example".to_string(),
                permissions: vec!["example".to_string()],
                opts_schema: None,
                description: String::new(),
            },
        )])),
        grants: RwLock::new(HashMap::new()),
        descriptor: RwLock::new(None),
        breaker_policy: RwLock::new(Arc::new(crate::policy::DefaultBreakerPolicy)),
    });
    // host_call / register_extension / ui_* 是条件注册：给 dummy handler、
    // dummy 种类 + Noop delegate 撑开完整面。
    lock_write(&handles.handlers).set(
        "example",
        "example",
        Arc::new(|_pid: &str, _p: &serde_json::Value| Ok(serde_json::Value::Null)),
    );
    *lock_write(&handles.ui) = Some(Arc::new(NoopUi));

    let perms: HashSet<String> = capabilities::known_permissions()
        .map(str::to_string)
        .chain(std::iter::once("example".to_string()))
        .collect();
    let timer = Arc::new(crate::plugin::EngineTimer::new());
    let manifest = crate::manifest::PluginManifest {
        id: "api-surface".into(),
        name: "api-surface".into(),
        ..crate::manifest::PluginManifest::default()
    };
    let engine = build_engine(policy, &manifest, &perms, &handles, &timer);

    let mut grouped: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for sig in engine.gen_fn_signatures(false) {
        let name = sig.split(['(', ' ']).next().unwrap_or_default();
        let group = capabilities::permission_for_fn(name)
            .map(str::to_string)
            .unwrap_or_else(|| "always".to_string());
        grouped.entry(group).or_default().insert(sig);
    }
    grouped
        .into_iter()
        .map(|(k, v)| (k, v.into_iter().collect()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_surface_groups_by_permission() {
        let surface = api_surface(&SandboxPolicy::default());
        assert!(
            surface["commands"]
                .iter()
                .any(|s| s.starts_with("register_command"))
        );
        assert!(
            surface["storage"]
                .iter()
                .any(|s| s.starts_with("storage_set"))
        );
        assert!(surface["tasks"].iter().any(|s| s.starts_with("task_run")));
        // files 组（roadmap §2.4）：六个文件函数 + 导出通道齐备
        for f in [
            "file_write_b64",
            "file_read_b64",
            "file_meta",
            "file_delete",
            "file_list",
            "file_copy",
        ] {
            assert!(
                surface["files"].iter().any(|s| s.starts_with(f)),
                "files 组缺 {f}: {:?}",
                surface.get("files")
            );
        }
        assert!(surface["always"].iter().any(|s| s.starts_with("log_info")));
        // 门控函数不得混进 always。register_extension 不在其中：函数本身
        // 常驻，权限按种类在调用点查（宿主登记了种类才注册）。
        for cap in capabilities::CAPABILITIES {
            for f in cap.functions {
                assert!(
                    !surface["always"]
                        .iter()
                        .any(|s| s.starts_with(&format!("{f}("))),
                    "门控函数 {f} 混进了 always 组"
                );
            }
        }
    }

    /// ui_toast_actions 的 actions 解析：合法双按钮 + 五类拒绝（非数组 /
    /// 空数组 / 超 3 个 / 缺 id / 空 label）。
    #[test]
    fn toast_actions_parse_clamps_and_rejects() {
        let acts = parse_toast_actions(&crate::json::json_to_dynamic(&serde_json::json!([
            { "label": "重试", "id": "retry" },
            { "label": "忽略", "id": "ignore" }
        ])))
        .unwrap();
        assert_eq!(
            acts,
            vec![
                ToastAction {
                    label: "重试".into(),
                    id: "retry".into()
                },
                ToastAction {
                    label: "忽略".into(),
                    id: "ignore".into()
                }
            ]
        );
        // 非数组
        assert!(parse_toast_actions(&Dynamic::from(1)).is_err());
        // 空数组（该用 ui_toast）
        assert!(parse_toast_actions(&Dynamic::from(Vec::<Dynamic>::new())).is_err());
        // 超 3 个
        let four = serde_json::json!([
            { "label": "a", "id": "1" },
            { "label": "b", "id": "2" },
            { "label": "c", "id": "3" },
            { "label": "d", "id": "4" }
        ]);
        assert!(parse_toast_actions(&crate::json::json_to_dynamic(&four)).is_err());
        // 缺 id
        assert!(
            parse_toast_actions(&crate::json::json_to_dynamic(
                &serde_json::json!([{ "label": "x" }])
            ))
            .is_err()
        );
        // 空 label
        assert!(
            parse_toast_actions(&crate::json::json_to_dynamic(
                &serde_json::json!([{ "label": "", "id": "x" }])
            ))
            .is_err()
        );
    }
}
