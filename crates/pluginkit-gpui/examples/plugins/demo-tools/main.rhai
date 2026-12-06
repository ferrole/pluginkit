// 演示工具：P1/P2 验收插件。
// rhai 语义：脚本函数看不到顶层 let，可变状态全走宿主 storage。
//
// 事件约定：宿主把 UI 事件回投 `ui_event` 钩子，payload：
//   #{ panel, control, kind: #{ kind: "Click" | "Toggle" | "Change" | "Slide" | "OpenModal", value } }
// 异步任务：task_run(kind, payload) → task_id；宿主 poll 后回投 on_task_done。

fn plugin_init() {
    register_panel("tools", "render", "right");
    register_panel("tasks", "render_tasks", "bottom");
    register_panel("quick", "render_quick", "left");
    register_panel("about", "render_about", "right");
    register_hook("ui_event", "on_ui_event");
    register_command("tools-reset", "do_reset");
    register_menu("插件注入/计数器/清零", "do_reset");
    register_menu("插件注入/计数器/加 10", "add10");
    register_modal("settings", "工具设置", "render_settings");
    register_page("counter-page", "计数器（整页视图）", "render_counter_page");
    // 宿主界面里的扩展点：宿主登记了种类 home_card，主内容区放了一块
    // render_extension_point("home_card")，登记到这个种类的卡片按顺序排进去。
    register_extension("home_card", "counter", "render_card", #{ title: "计数器" });
    // 页签组里的两页：opts 的 label 是页签标题（不给就用登记 id）。
    register_extension("settings_section", "general", "render_general_section", #{ label: "通用" });
    register_extension("settings_section", "hotkeys", "render_hotkeys_section", #{});
    storage_set("count", 0);
    storage_set("auto", false);
    storage_set("volume", 30);
    storage_set("lang", "中文");
    storage_set("note", "");
    storage_set("fetch_result", "");
    storage_set("prog", 0);
    storage_set("picked", "");
    log_info("demo-tools 就绪");
}

fn bump(delta) {
    let n = storage_get("count") + delta;
    storage_set("count", n);
    n;
}

fn add10() {
    bump(10);
}

fn do_reset() {
    storage_set("count", 0);
    log_info("计数已清零");
}

// 渲染：每次状态变化后宿主重新调用，返回描述树。
fn render() {
    #{
        type: "vstack",
        gap: 10,
        children: [
            #{ type: "text", text: "演示工具", strong: true },
            #{ type: "text", text: "计数：" + storage_get("count") },
            #{ type: "hstack", gap: 8, children: [
                #{ type: "button", id: "inc", label: "+1", kind: "primary" },
                #{ type: "button", id: "dec", label: "-1" },
                #{ type: "button", id: "reset", label: "清零", kind: "danger" },
            ]},
            #{ type: "divider" },
            #{ type: "toggle", id: "auto", label: "自动模式", checked: storage_get("auto") },
            #{ type: "slider", id: "vol", value: storage_get("volume"), min: 0, max: 100 },
            #{ type: "select", id: "lang", options: ["中文", "English"], selected: storage_get("lang") },
            #{ type: "input", id: "note", value: storage_get("note"), placeholder: "写点什么…" },
            #{ type: "divider" },
            #{ type: "hstack", gap: 8, children: [
                #{ type: "button", id: "open-settings", label: "设置…", opens_modal: "settings" },
                #{ type: "button", id: "fetch", label: "抓取（异步）" },
                #{ type: "button", id: "open-page", label: "整页视图…" },
            ]},
            #{ type: "text", text: "抓取：" + storage_get("fetch_result"), muted: true },
            #{ type: "text", text: "备注：" + storage_get("note"), muted: true },
            #{ type: "divider" },
            // v1.2 控件三件：grid（行切片网格）/ item（整行可点击条目，
            // data 原样回投）/ icon（Lucide 图标，非法名渲染空占位）
            #{ type: "text", text: "快捷网格（grid/item/icon）", strong: true },
            #{ type: "text", text: "已选：" + storage_get("picked"), muted: true },
            #{ type: "grid", columns: 2, children: [
                #{ type: "item", id: "pick-aa", data: #{ key: "aa", label: "抗锯齿" }, children: [
                    #{ type: "hstack", gap: 6, children: [
                        #{ type: "icon", name: "sparkles", size: 14 },
                        #{ type: "text", text: "抗锯齿" },
                    ]},
                ]},
                #{ type: "item", id: "pick-sound", data: #{ key: "sound", label: "声音输出" }, children: [
                    #{ type: "hstack", gap: 6, children: [
                        #{ type: "icon", name: "music", size: 14 },
                        #{ type: "text", text: "声音输出" },
                    ]},
                ]},
                #{ type: "item", id: "pick-video", data: #{ key: "video", label: "画面滤镜" }, children: [
                    #{ type: "hstack", gap: 6, children: [
                        #{ type: "icon", name: "monitor", size: 14 },
                        #{ type: "text", text: "画面滤镜" },
                    ]},
                ]},
                #{ type: "item", id: "pick-overclock", data: #{ key: "oc", label: "超频" }, children: [
                    #{ type: "hstack", gap: 6, children: [
                        #{ type: "icon", name: "zap", size: 14 },
                        #{ type: "text", text: "超频" },
                    ]},
                ]},
            ]},
            #{ type: "icon", name: "no-such-icon", size: 14 },
        ],
    };
}

// 右区第二个面板：多面板 tab 切换演示 + 宿主私有控件（x_*）演示。
// x_demo_badge 由宿主通过 set_node_renderer 注册，插件只写数据协议；
// x_nothing 故意未注册，宿主画「未在宿主注册」错误占位（不 crash）。
fn render_about() {
    #{
        type: "vstack", gap: 8,
        children: [
            #{ type: "text", text: "关于", strong: true },
            #{ type: "text", text: "demo-tools v0.1.0", muted: true },
            #{ type: "text", text: "右区多面板 → tab 条切换", muted: true },
            #{ type: "x_demo_badge", id: "badge", label: "宿主扩展", color: 0x4C8DFF },
            #{ type: "x_nothing", id: "ghost" },
        ],
    };
}

// 左区停靠面板：验证标题条 chevron 贴 dock 边（左）。
// padding: true = 四边留宿主主题的标准留白（宿主在 Theme.padding 里定）。
fn render_quick() {
    #{
        type: "vstack", gap: 8, padding: true,
        children: [
            #{ type: "text", text: "快捷操作", strong: true },
            #{ type: "button", id: "inc", label: "计数 +1" },
            #{ type: "text", text: "（左区演示面板）", muted: true },
        ],
    };
}

// 注入宿主主内容区扩展点（home_card）的卡片：渲染函数无参，返回一棵描述树。
// padding: 12 = 四边各留 12px，脚本自己定，不看宿主主题。
// 这里的控件事件同样回投 ui_event，ev.panel 是 "home_card/demo-tools/counter"。
fn render_card() {
    #{
        type: "vstack", gap: 8, padding: 12,
        children: [
            #{ type: "text", text: "插件卡片 · 计数器", strong: true },
            #{ type: "hstack", gap: 8, children: [
                #{ type: "text", text: "计数：" + storage_get("count") },
                #{ type: "button", id: "card-inc", label: "+1", kind: "primary" },
            ]},
        ],
    };
}

// 底部停靠面板：进度条演示（progress 控件）。
fn render_tasks() {
    #{
        type: "vstack",
        gap: 8,
        children: [
            #{ type: "hstack", gap: 8, children: [
                #{ type: "button", id: "prog-up", label: "+10%" },
                #{ type: "button", id: "prog-reset", label: "归零" },
            ]},
            #{ type: "progress", value: storage_get("prog"), min: 0, max: 100,
               label: "模拟任务进度：" + storage_get("prog") + "%" },
        ],
    };
}

// 平铺页面（Page）：宿主整页渲染（返回按钮由宿主提供，id 为 "__close"
// 的按钮同样由宿主拦截关闭）。手柄 A 确认按钮、B 关闭页面。
fn render_counter_page() {
    #{
        type: "vstack",
        gap: 10,
        children: [
            #{ type: "text", text: "这是插件声明的平铺页面（Page）", strong: true },
            #{ type: "text", text: "整页替换当前视图 · 宿主提供返回按钮 · 支持手柄导航", muted: true },
            #{ type: "text", text: "计数：" + storage_get("count") },
            #{ type: "hstack", gap: 8, children: [
                #{ type: "button", id: "page-inc", label: "+1", kind: "primary" },
                #{ type: "button", id: "page-reset", label: "清零" },
            ]},
            #{ type: "divider" },
            #{ type: "button", id: "__close", label: "返回" },
        ],
    };
}

// modal：宿主 overlay 渲染；id 为 "__close" 的按钮由宿主拦截关闭。
fn render_settings() {
    #{
        type: "vstack",
        gap: 10,
        children: [
            #{ type: "text", text: "这里的一切都是插件脚本渲染的", muted: true },
            #{ type: "toggle", id: "auto", label: "自动模式", checked: storage_get("auto") },
            #{ type: "slider", id: "vol", value: storage_get("volume"), min: 0, max: 100 },
            #{ type: "divider" },
            #{ type: "hstack", gap: 8, children: [
                #{ type: "button", id: "__close", label: "完成", kind: "primary" },
            ]},
        ],
    };
}

fn on_ui_event(ev) {
    let ctl = ev.control;
    let k = ev.kind.kind;
    if k == "Click" {
        if ctl == "inc" {
            bump(1);
        } else if ctl == "dec" {
            bump(-1);
        } else if ctl == "reset" {
            do_reset();
        } else if ctl == "prog-up" {
            let p = storage_get("prog") + 10;
            storage_set("prog", if p > 100 { 100 } else { p });
        } else if ctl == "prog-reset" {
            storage_set("prog", 0);
        } else if ctl == "fetch" {
            task_run("fake-fetch", #{ url: "https://example.dev/roms" });
            storage_set("fetch_result", "抓取中…");
            log_info("已发起异步抓取");
        } else if ctl == "open-page" {
            ui_open_page("counter-page");
            log_info("已打开整页视图");
        } else if ctl == "page-inc" {
            bump(1);
        } else if ctl == "page-reset" {
            do_reset();
        } else if ctl == "card-inc" {
            bump(1);
        } else if ctl.sub_string(0, 5) == "pick-" {
            // item 点击：data 原样回投（不再从 id 反解业务上下文）
            storage_set("picked", ev.data.label);
            log_info(`选中条目 ${ctl}：${ev.data.label}`);
        }
    } else if k == "Toggle" {
        storage_set("auto", ev.kind.value);
        log_info(`自动模式 = ${ev.kind.value}`);
    } else if k == "Change" {
        if ctl == "lang" {
            storage_set("lang", ev.kind.value);
        } else if ctl == "note" {
            storage_set("note", ev.kind.value);
        }
    } else if k == "Slide" {
        storage_set("volume", ev.kind.value);
    }
}

// 异步任务回投：#{ task_id, ok, value | error }
fn on_task_done(res) {
    if res.ok {
        storage_set("fetch_result", `抓取完成：「${res.value.title}」 ${res.value.bytes}B`);
        log_info(`任务 #${res.task_id} 完成`);
    } else {
        storage_set("fetch_result", "抓取失败: " + res.error);
    }
}

// 页签组（settings_section）里的「通用」页。
fn render_general_section() {
    #{
        type: "vstack", gap: 10, padding: true,
        children: [
            #{ type: "text", text: "通用设置", strong: true },
            #{ type: "toggle", id: "section-auto", label: "启动时自动扫描", checked: storage_get_or("auto", false) },
            #{ type: "slider", id: "section-volume", value: storage_get_or("volume", 30), min: 0, max: 100 },
        ],
    }
}

// 页签组里没给 label 的一页：页签标题就是登记 id。
fn render_hotkeys_section() {
    #{
        type: "vstack", gap: 8, padding: true,
        children: [
            #{ type: "text", text: "快捷键", strong: true },
            #{ type: "button", id: "section-clear", label: "清零计数器", kind: "primary" },
        ],
    }
}
