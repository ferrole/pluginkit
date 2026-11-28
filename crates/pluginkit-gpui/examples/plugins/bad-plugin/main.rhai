// 坏插件：故意出错，验证错误路径。
// - 面板渲染函数抛错 → 宿主显示错误占位（不影响其他面板）；
// - "boom" 命令连续触发 5 次错误 → 60s 窗口熔断自动禁用。

fn plugin_init() {
    register_panel("boom-panel", "render", "right");
    register_command("boom", "do_boom");
    log_warn("坏插件已加载，别指望它好好干活");
}

fn render() {
    throw "渲染就是会炸";
}

fn do_boom() {
    throw "boom!";
}
