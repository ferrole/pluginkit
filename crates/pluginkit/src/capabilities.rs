//! 能力（capability）表：权限 → 宿主函数清单的唯一真源。
//!
//! 用途：
//! - manifest 权限校验（未知权限给出警告，见 [`permission_known`]）；
//! - 脚本调用缺失函数时的诊断提示（"Function not found" 反查所需权限）；
//! - API 面枚举与文档生成（[`crate::api_surface`]）。
//!
//! 两张表：内置的 [`CAPABILITIES`] 是常量、随 crate 发布，只放任何宿主都用
//! 得上的能力；宿主自己的权限（引擎钩子注册的原生函数、host_call 处理器、
//! 自定义扩展点种类）在 [`HostPermissions`] 里运行期登记，通常写在宿主描述
//! 文件里（见 [`crate::host_descriptor`]），静态工具读同一份文件校验拼写。
//! 宿主没登记的自定义权限只警告不拒绝。

use std::collections::BTreeMap;

/// 一个能力域：一个 manifest 权限名 + 它开启的全部脚本函数。
#[derive(Debug, Clone, Copy)]
pub struct Capability {
    /// manifest `permissions` 里申请的名字。
    pub permission: &'static str,
    /// 申请该权限后脚本可用的宿主函数。
    pub functions: &'static [&'static str],
    /// 一句话说明（文档生成用）。
    pub description: &'static str,
}

/// 全部能力域。新增宿主 API 时：注册函数 + 在这里登记一行，三处消费点
/// （校验 / 提示 / 文档）自动跟上。
pub const CAPABILITIES: &[Capability] = &[
    Capability {
        permission: "commands",
        functions: &["register_command", "unregister_command"],
        description: "注册全局命令（命令名全局唯一），宿主经 call_command 路由",
    },
    Capability {
        permission: "menu",
        functions: &[
            "register_menu",
            "unregister_menu",
            "register_context_menu",
            "unregister_context_menu",
        ],
        description: "注册菜单项与上下文菜单条目（path 形如 分组/子组/条目）",
    },
    Capability {
        permission: "tray",
        functions: &["register_tray_item", "unregister_tray_item"],
        description: "注册托盘菜单条目",
    },
    Capability {
        permission: "panel",
        functions: &["register_panel", "unregister_panel"],
        description: "注册停靠面板（渲染函数返回 UI 描述树）",
    },
    Capability {
        permission: "modal",
        functions: &[
            "register_modal",
            "unregister_modal",
            "ui_open_modal",
            "ui_close_modal",
        ],
        description: "声明弹窗并可在脚本里主动打开/关闭",
    },
    Capability {
        permission: "page",
        functions: &[
            "register_page",
            "unregister_page",
            "ui_open_page",
            "ui_close_page",
        ],
        description: "声明平铺页面（整页视图，宿主提供返回按钮，支持手柄导航）并可在脚本里主动打开/关闭",
    },
    Capability {
        permission: "chrome",
        functions: &["register_game_chrome", "unregister_game_chrome"],
        description: "注册游戏界面 chrome 槽位（宿主在游戏运行页渲染插件返回的描述树，画布占位 x_game_canvas 由宿主替换渲染）",
    },
    Capability {
        permission: "hooks",
        functions: &["register_hook", "unregister_hook"],
        description: "订阅宿主生命周期/事件钩子",
    },
    Capability {
        permission: "storage",
        functions: &[
            "storage_set",
            "storage_get",
            "storage_get_or",
            "storage_delete",
            "storage_keys",
            "storage_clear",
        ],
        description: "插件私有 KV 存储（按插件 id 命名空间隔离，跨调用/重启保持）",
    },
    Capability {
        permission: "config",
        functions: &["config_get", "config_set", "config_all", "config_reset"],
        description: "插件配置参数：manifest [[config]] 声明 schema（键/类型/默认值/界/枚举），脚本经 config_* 读写；宿主据此渲染设置界面，用户改动经 config_changed hook 实时回投。值持久化在插件私有 KV 的保留前缀下",
    },
    Capability {
        permission: "tasks",
        functions: &["task_run", "task_pending", "task_cancel"],
        description: "后台异步任务（结果经宿主 poll_tasks 回投 on_task_done；task_run 可带 tag 标记发起方）",
    },
    Capability {
        permission: "files",
        functions: &[
            "file_write_b64",
            "file_read_b64",
            "file_meta",
            "file_delete",
            "file_list",
            "file_copy",
        ],
        description: "插件沙箱文件目录（宿主管的 <root>/<插件 id>/，配额默认 200 个文件/单文件 20MB/总量 200MB；file_copy 导出通道还需宿主注册导出处理器，目标白名单由宿主定）",
    },
    Capability {
        permission: "net",
        functions: &[],
        description: "网络出站：task_run(\"http\", …) 及 runner 声明为网络类的全部后台任务（net_decl 统一门；宿主需装任务执行器，如 HttpTaskRunner + HttpxPolicy：白名单/超时/大小限额 + manifest net_urls 声明）",
    },
    Capability {
        permission: "library",
        functions: &["register_library_view", "unregister_library_view"],
        description: "游戏库联动（宿主自定义，host_call 处理器按此权限 gating）：library_selected（库页当前选中）、open_rom（启动缓存目录内的 cart，或 library_path 精确命中游戏库索引的条目）、close_game（结束当前游戏）、save_to_library（导出到游戏库目录）。register_library_view（注册游戏库列表视图提供者）另需同时申请 ui 权限（双门）",
    },
    Capability {
        permission: "ui",
        functions: &["ui_toast", "ui_toast_actions", "ui_refresh"],
        description: "主动弹 toast 通知（可带动作按钮，点击经 toast_action hook 回投）、请求宿主重渲染本插件 UI（需宿主已注册 UI 回调桥）。register_library_view（库列表视图提供者）还须同时申请 library 权限（双门，登记在 library 名下）",
    },
];

/// 按函数名反查所需权限（宿主常驻函数不在表内，返回 None）。
pub fn permission_for_fn(fn_name: &str) -> Option<&'static str> {
    CAPABILITIES
        .iter()
        .find(|c| c.functions.contains(&fn_name))
        .map(|c| c.permission)
}

/// 内置的全部权限名（去重；当前一一对应，无跨域权限）。宿主登记的
/// 另见 [`HostPermissions`]。
pub fn known_permissions() -> impl Iterator<Item = &'static str> {
    CAPABILITIES.iter().map(|c| c.permission)
}

/// 权限是否已知：内置表或宿主登记表。
pub fn permission_known(host: &HostPermissions, permission: &str) -> bool {
    known_permissions().any(|k| k == permission) || host.contains(permission)
}

/// 调用某函数所需的权限：内置表优先，其次宿主登记（诊断提示用）。
pub fn required_permission<'a>(host: &'a HostPermissions, fn_name: &str) -> Option<&'a str> {
    permission_for_fn(fn_name).or_else(|| host.permission_for_fn(fn_name))
}

/// 宿主登记的权限（[`CAPABILITIES`] 之外的补充，运行期增补）。
#[derive(Debug, Clone, Default)]
pub struct HostPermissions {
    entries: BTreeMap<String, HostPermission>,
}

/// 一条宿主权限登记，也是宿主描述文件（[`crate::HostDescriptor`]）里
/// `[[permissions]]` 的一项。
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct HostPermission {
    /// manifest `permissions` 里申请的名字。
    pub name: String,
    /// 它门控的宿主函数名：脚本漏申请时「Function not found」的诊断提示
    /// 据此指向这个权限。
    #[serde(default)]
    pub functions: Vec<String>,
    #[serde(default)]
    pub description: String,
}

impl HostPermissions {
    /// 登记或覆盖。
    pub fn register(&mut self, permission: &str, functions: &[&str], description: &str) {
        self.entries.insert(
            permission.to_string(),
            HostPermission {
                name: permission.to_string(),
                functions: functions.iter().map(|f| f.to_string()).collect(),
                description: description.to_string(),
            },
        );
    }

    /// 尚未登记、也不是内置权限时补一条空登记（已有登记保留宿主给的
    /// 描述与函数表）。
    pub fn register_if_new(&mut self, permission: &str) {
        if !permission_known(self, permission) {
            self.register(permission, &[], "");
        }
    }

    pub fn contains(&self, permission: &str) -> bool {
        self.entries.contains_key(permission)
    }

    /// 某宿主函数归属的权限（登记时列在 `functions` 里的）。
    pub fn permission_for_fn(&self, fn_name: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|(_, p)| p.functions.iter().any(|f| f == fn_name))
            .map(|(permission, _)| permission.as_str())
    }

    /// 全部登记（按键排序）。
    pub fn iter(&self) -> impl Iterator<Item = (&str, &HostPermission)> {
        self.entries.iter().map(|(k, v)| (k.as_str(), v))
    }
}

/// 常驻宿主函数（无需权限）。文档生成与"函数是否属于插件 API"判断用。
pub const ALWAYS_FUNCTIONS: &[&str] = &[
    "log_info",
    "log_warn",
    "log_error",
    "log_kv",
    "now_ms",
    "json_parse",
    "json_stringify",
    "host_call",
    // 脚本标准库（纯函数，见 stdlib）
    "trim",
    "trim_start",
    "trim_end",
    "last_index_of",
    "filename",
    "extension",
    "crc32",
    "crc32_hex",
    "sha256_hex",
    // 任务错误守门（on_task_done res.error 双形态的统一出口）
    "err_code",
    // 宿主自定义扩展点登记：函数本身常驻，按种类在调用点查它声明的权限
    // （宿主须先登记种类，见 PluginHost::register_extension_kind）
    "register_extension",
    "unregister_extension",
    "unregister_extensions",
    // null 语义与 JSON 嵌套取值
    "is_nil",
    "json_get",
    // 正则四件套（RE2 线性时间，免疫 ReDoS）
    "re_match",
    "re_find",
    "re_replace",
    "re_split",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_covers_registered_gated_fns() {
        // 门控函数必须全部登记在表里，否则 FnMissing 提示与校验会漏。
        // 新增门控 API 忘了登记 → 这里炸。
        let gated = [
            "register_command",
            "register_menu",
            "register_context_menu",
            "register_tray_item",
            "register_panel",
            "register_modal",
            "ui_open_modal",
            "ui_close_modal",
            "register_page",
            "register_game_chrome",
            "register_library_view",
            "ui_open_page",
            "ui_close_page",
            "register_hook",
            "storage_set",
            "storage_get",
            "storage_get_or",
            "storage_delete",
            "storage_keys",
            "storage_clear",
            "config_get",
            "config_set",
            "config_all",
            "config_reset",
            "task_run",
            "task_pending",
            "task_cancel",
            "file_write_b64",
            "file_read_b64",
            "file_meta",
            "file_delete",
            "file_list",
            "file_copy",
            "ui_toast",
            "ui_toast_actions",
            "ui_refresh",
            "unregister_hook",
        ];
        for f in gated {
            assert!(permission_for_fn(f).is_some(), "函数 {f} 未登记进能力表");
        }
    }

    #[test]
    fn permissions_unique() {
        let mut seen = std::collections::HashSet::new();
        for c in CAPABILITIES {
            assert!(seen.insert(c.permission), "权限 {} 重复登记", c.permission);
        }
    }

    #[test]
    fn host_permissions_extend_known_set_and_hints() {
        let mut host = HostPermissions::default();
        assert!(!permission_known(&host, "math"));
        assert_eq!(required_permission(&host, "host_add"), None);

        host.register("math", &["host_add", "host_mul"], "宿主数学函数");
        assert!(permission_known(&host, "math"));
        assert_eq!(required_permission(&host, "host_add"), Some("math"));
        // 内置表优先：宿主往内置权限名下加函数，不改变内置函数的归属
        host.register("storage", &["host_kvsync"], "宿主 KV 同步");
        assert_eq!(required_permission(&host, "storage_set"), Some("storage"));
        assert_eq!(required_permission(&host, "host_kvsync"), Some("storage"));

        // 补登记：已登记 / 内置的保留原样，其余补空登记
        host.register_if_new("math");
        let math = host.iter().find(|(k, _)| *k == "math").unwrap().1;
        assert_eq!(math.functions, ["host_add", "host_mul"]);
        host.register_if_new("commands");
        assert!(!host.contains("commands"));
        host.register_if_new("web");
        assert!(permission_known(&host, "web"));
    }
}
