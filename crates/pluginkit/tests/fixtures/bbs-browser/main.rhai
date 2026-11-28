// Lexaloffle BBS 浏览器（纯 rhai）：PICO-8（cat 7）/ Picotron（cat 8）
// 在线浏览、下载、运行。体验对标官方 splore。
//
// 零宿主专用代码——全部构建在通用 rhai 扩展上：
// - task_run("http")     抓取（net_urls 白名单 + 全局礼貌限速）；
//   二进制（缩略图/cart）走 body_b64（原始字节无损），
//   文本（列表页 HTML）走 body；
// - html_select_text     定位列表数据块 script#cart_data_script（rhai-scraper）；
// - find_all / index_of  解析 pdat 数组（站点 JS 的内嵌数据，非 DOM）；
// - base64_decode/is_png 载荷校验（PNG 魔数）；
// - cache_put/cache_path 沙箱落盘（按插件 id 隔离命名空间，已存在直接复用）；
// - host_call("open_rom") 请求宿主装载缓存目录内的 cart。
//
// 任务分派：task_run 第三参 tag 标记发起方（list / thumb / cart-run /
// cart-save / cart-link-run / cart-link-save），on_task_done 按 res.tag
// 分派——不再有 stage 字符串状态机；busy 守卫统一为 task_pending() > 0。
// cart 链的随行上下文（pending_lid / pending_tid）仍走 storage：tag 是
// 提交点的静态字符串，带不了 lid/tid 这类动态数据；404 兜底二段（详情页
// 解析直链）的「去向」编码进 tag 尾缀（-run/-save），不再要 after_cart。
// 缩略图分批按需加载（首批 6 张自动，其余「加载更多」触发）——
// 不预取整页，省流量也不触发站点限速。

// 顶层 const 在 rhai 函数内不可靠（实测 Variable not found），用常量函数
fn BROWSER_UA() {
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";
}
// 顶层 const 在 rhai 函数内不可靠（实测 Variable not found），用常量函数
fn BBS() { "https://www.lexaloffle.com"; }

fn plugin_init() {
    register_page("bbs", "Lexaloffle BBS", "render_bbs");
    register_menu("BBS/浏览 Lexaloffle BBS", "open_bbs");
    register_hook("ui_event", "on_ui_event");
    storage_set("cat", 7);
    storage_set("mode", "hot");
    storage_set("page", 0);
    storage_set("status", "就绪");
    log_info("BBS 浏览器已就绪（纯 rhai 版）");
}

fn open_bbs() {
    ui_open_page("bbs");
    ensure_list();
}

// ---- 状态辅助 ----

// 视图状态与缓存列表是否匹配（切平台/排序/翻页后需重拉）。
fn list_stale() {
    let meta = storage_get("list_meta");
    if is_nil(meta) { return true; }
    meta.cat != storage_get("cat") || meta.mode != storage_get("mode")
        || meta.page != storage_get("page");
}

// ---- 数据流 ----

// busy 守卫一行化（原 `stage != ""`）：stage 的全部非空值（list/thumb/
// cart/cart-link）都对应「有一个已提交、未回投的任务」，故 task_pending()
// 与旧判断语义等价——任务在 drain（回投前）即移出 pending 计数，
// 回调内的续流调用不会被自己的守卫拦住。
fn ensure_list() {
    if task_pending() > 0 { return; }
    if !list_stale() && len(storage_get_or("entries", [])) > 0 {
        // 已就位：只补下一批缺的缩略图
        load_more();
        return;
    }
    fetch_list();
}

fn listing_url() {
    // 站点分页 1-based（page=0 会给空页）；mode 白名单收敛在宿主策略
    let mode = storage_get("mode");
    if mode != "new" { mode = "hot"; }
    `${BBS()}/bbs/?cat=${storage_get("cat")}&sub=2&mode=${mode}&page=${storage_get("page") + 1}`;
}

fn fetch_list() {
    if task_pending() > 0 { return; }
    storage_set("entries", []);
    storage_set("thumbs", #{});
    storage_set("status", "正在加载列表…");
    task_run("http", #{
        method: "GET",
        url: listing_url(),
        headers: #{ "User-Agent": BROWSER_UA() },
    }, "list");
}

// ---- 缩略图分批按需加载 ----

fn lesser(a, b) {
    if a < b { a; } else { b; }
}

fn load_more() {
    if task_pending() > 0 { return; }
    let i = storage_get_or("thumb_next", 0);
    let n = len(storage_get_or("entries", []));
    if i >= n {
        if n > 0 { storage_set("status", `全部缩略图已加载（${n}）`); }
        return;
    }
    storage_set("batch_end", lesser(i + 6, n));
    load_next_thumb();
}

// 批内串行推进：thumb_next 到 batch_end 为止（缓存命中的直接跳过）。
fn load_next_thumb() {
    let i = storage_get_or("thumb_next", 0);
    let end = storage_get_or("batch_end", 0);
    let es = storage_get_or("entries", []);
    let n = len(es);
    if i >= end || i >= n {
        // 批次收尾（原 stage 清位）：进度/按钮态由 render 按
        // thumb_next 是否追平 batch_end 推导，见 render_bbs
        let loaded = len(storage_get_or("thumbs", #{}));
        storage_set("status", `就绪（缩略图 ${loaded}/${n}，其余按需加载）`);
        return;
    }
    let e = es[i];
    let t = storage_get_or("thumbs", #{});
    if !is_nil(t[e.lid]) {
        // 已有缓存路径：跳过
        storage_set("thumb_next", i + 1);
        load_next_thumb();
        return;
    }
    storage_set("status", `加载缩略图 ${i + 1}/${end}…`);
    task_run("http", #{
        method: "GET",
        url: e.thumb_url,
        headers: #{ "User-Agent": BROWSER_UA() },
    }, "thumb");
}

// ---- 缩略图/cart 下载 → 校验 → 落盘 ----

// 二进制下载公共尾段：PNG 校验 + 沙箱落盘，返回本地路径（"" = 失败）。
// 在 on_task_done 内同步调用（host_call 快速返回）。
fn store_binary(name, data_b64) {
    if is_nil(data_b64) || data_b64 == "" {
        return "";
    }
    // 用 is_png_b64（宿主内解码校验）：base64_decode 出的大 blob 会撞
    // 沙箱 max_array_size 限额（rhai 的 array 限额同样约束 BLOB）
    if !is_png_b64(data_b64) {
        log_warn(`内容不是 PNG，丢弃: ${name}`);
        return "";
    }
    let out = host_call("cache_put", #{ name: name, data_b64: data_b64 });
    out.path;
}

// cart 链随行上下文：lid 拼文件名、tid 拼详情页兜底直链。
// tag 是静态字符串带不了动态数据，这两项必须留在 storage。
fn run_cart(i) {
    if task_pending() > 0 { return; }
    let es = storage_get_or("entries", []);
    if i >= len(es) { return; }
    let c = es[i];
    storage_set("pending_lid", c.lid);
    storage_set("pending_tid", c.tid);
    storage_set("status", `下载「${c.title}」…`);
    // 已缓存的直接复用（翻回旧条目零开销）
    let ext = if storage_get("cat") == 8 { "p64.png" } else { "p8.png" };
    let name = `${c.lid}.${ext}`;
    let hit = host_call("cache_path", #{ name: name });
    if !is_nil(hit) {
        launch_cart(hit.path, name);
        return;
    }
    task_run("http", #{
        method: "GET",
        url: `${BBS()}/bbs/cposts/${c.lid.sub_string(0, 2)}/${name}`,
        headers: #{ "User-Agent": BROWSER_UA() },
    }, "cart-run");
}

fn launch_cart(path, name) {
    // 不关页：页面被游戏画面压住（输入门控已保证不拦键鼠手柄），退出
    // 游戏后原样回到浏览位置（entries/thumbs/page 都是独立键）。
    // busy 守卫已改 task_pending()：任务回投即出计数，不存在「忘清
    // stage 导致退出游戏后按钮永久禁用」的问题。
    storage_set("status", `已启动 ${name}`);
    ui_toast("ok", `已启动 ${name}`);
    // 交给宿主：入队后由主循环走正常装载流程（含 rom_loaded 钩子）
    host_call("open_rom", #{ path: path, name: name });
}

// 复制 BBS 页面链接（可分享的 tid 页）
fn copy_link(i) {
    let es = storage_get_or("entries", []);
    if i >= len(es) { return; }
    let c = es[i];
    host_call("clipboard_write", #{ text: `${BBS()}/bbs/?tid=${c.tid}` });
}

// 导出 cart 到游戏库目录（缓存里已下载的直接复制，没有则先下载）
fn save_cart(i) {
    if task_pending() > 0 { return; }
    let es = storage_get_or("entries", []);
    if i >= len(es) { return; }
    let c = es[i];
    let ext = if storage_get("cat") == 8 { "p64.png" } else { "p8.png" };
    let name = `${c.lid}.${ext}`;
    let hit = host_call("cache_path", #{ name: name });
    if !is_nil(hit) {
        export_cart(hit.path, name);
        return;
    }
    // 没下载过：走下载流程，完成后按 tag（cart-save）自动导出
    storage_set("pending_lid", c.lid);
    storage_set("pending_tid", c.tid);
    storage_set("status", `下载「${c.title}」以导出…`);
    task_run("http", #{
        method: "GET",
        url: `${BBS()}/bbs/cposts/${c.lid.sub_string(0, 2)}/${name}`,
        headers: #{ "User-Agent": BROWSER_UA() },
    }, "cart-save");
}

fn export_cart(path, name) {
    let out = host_call("save_to_library", #{ path: path, name: name });
    if is_nil(out) {
        // handler 报错会直接抛出，到不了这里；防御分支保留
        return;
    }
    storage_set("status", `已保存到游戏库：${out.name}`);
    ui_toast("ok", `已保存到游戏库：${out.name}`);
}

// ---- 任务结果（http 响应 #{ok,status,headers,body,body_b64}）----

fn on_task_done(res) {
    // payload 契约：ok=false 时只有 error 键（无 value！）；ok=true 时
    // value 才是 http 响应 map（status/body/body_b64）。直接访问
    // res.value.status 会抛错且只在熔断计数里（无日志，极难排查）。
    let http_status = if res.ok { res.value.status } else { 0 };
    let tag = res.tag;
    if !res.ok || http_status != 200 {
        if tag == "thumb" {
            // 单张缩略图失败（瞬态网络错误/404）不阻断浏览流：跳过继续
            log_warn(`缩略图加载失败，跳过: ${res.error}`);
            storage_set("thumb_next", storage_get_or("thumb_next", 0) + 1);
            load_next_thumb();
            return;
        }
        let msg = if res.ok { `HTTP ${http_status}` } else { res.error };
        storage_set("status", `✗ ${msg}`);
        ui_toast("error", msg);
        log_error(`任务失败: ${msg}`);
        return;
    }
    if tag == "list" {
        on_list_done(res);
    } else if tag == "thumb" {
        on_thumb_done(res);
    } else if tag == "cart-run" || tag == "cart-save" {
        on_cart_done(res, tag);
    } else if tag == "cart-link-run" || tag == "cart-link-save" {
        on_cart_link_done(res, tag);
    }
}

fn on_list_done(res) {
    let es = parse_pdat(res.value.body);
    storage_set("entries", es);
    storage_set("list_meta", #{
        cat: storage_get("cat"),
        mode: storage_get("mode"),
        page: storage_get("page"),
    });
    storage_set("thumb_next", 0);
    // batch_end 一并复位：render 推导「批次进行中」用的是
    // thumb_next < batch_end，不能被上一页残留值污染
    storage_set("batch_end", 0);
    let n = len(es);
    if n == 0 {
        storage_set("status", "这一页没有内容");
        return;
    }
    ui_toast("ok", `BBS 列表已更新：${n} 个 cart`);
    load_more();
}

fn on_thumb_done(res) {
    let i = storage_get_or("thumb_next", 0);
    let e = storage_get_or("entries", [])[i];
    // 载荷校验/落盘失败不阻断浏览流：跳过这张继续
    let name = thumb_name(e.thumb_path);
    let path = store_binary(name, res.value.body_b64);
    if path != "" {
        let t = storage_get_or("thumbs", #{});
        t[e.lid] = path;
        storage_set("thumbs", t);
    } else {
        log_warn(`缩略图跳过: ${e.lid}`);
    }
    storage_set("thumb_next", i + 1);
    load_next_thumb();
}

fn on_cart_done(res, tag) {
    let v = res.value;
    let lid = storage_get("pending_lid");
    let ext = if storage_get("cat") == 8 { "p64.png" } else { "p8.png" };
    let name = `${lid}.${ext}`;
    if v.status == 404 && storage_get_or("pending_tid", 0) > 0 {
        // 兜底：详情页里有权威 cposts 链接（缩略图名与 cart 文件名不一致时）。
        // 去向编码进 tag 尾缀（cart-link-run / cart-link-save），
        // 解析完成后按尾缀还原——替代旧 after_cart 键。
        let link_tag = if tag == "cart-save" { "cart-link-save" } else { "cart-link-run" };
        storage_set("status", `直链 404，从详情页解析「${name}」…`);
        task_run("http", #{
            method: "GET",
            url: `${BBS()}/bbs/?tid=${storage_get("pending_tid")}`,
            headers: #{ "User-Agent": BROWSER_UA() },
        }, link_tag);
        return;
    }
    let path = store_binary(name, v.body_b64);
    if path == "" {
        storage_set("status", `✗ ${name}: 内容校验失败（非 PNG）`);
        ui_toast("error", `${name}: 内容校验失败`);
        return;
    }
    // 下载完成后的去向由发起 tag 决定：cart-run → ▶ 启动；cart-save → 💽 导出到库目录
    if tag == "cart-save" {
        export_cart(path, name);
    } else {
        launch_cart(path, name);
    }
}

fn on_cart_link_done(res, tag) {
    // 详情页解析：CSS 选择器找 cposts 链接（rhai-scraper 的正经用武之地）
    let links = html_select_attr(res.value.body, `a[href*="/bbs/cposts/"]`, "href");
    let ext = if storage_get("cat") == 8 { "p64.png" } else { "p8.png" };
    let lid = storage_get("pending_lid");
    let url = "";
    let i = 0;
    while i < len(links) {
        let tail = `/${lid}.${ext}`;
        let h = links[i];
        if h.len >= tail.len && h.sub_string(h.len - tail.len, tail.len) == tail {
            url = `${BBS()}${h}`;
            break;
        }
        i += 1;
    }
    if url == "" {
        storage_set("status", `✗ 详情页里没有 ${lid}.${ext} 的下载链接`);
        ui_toast("error", `详情页里没有 ${lid}.${ext} 的下载链接`);
        return;
    }
    // 还原去向 tag（cart-link-save → cart-save / cart-link-run → cart-run）
    let retry_tag = if tag == "cart-link-save" { "cart-save" } else { "cart-run" };
    storage_set("status", `重新下载「${lid}.${ext}」…`);
    task_run("http", #{
        method: "GET",
        url: url,
        headers: #{ "User-Agent": BROWSER_UA() },
    }, retry_tag);
}

// ---- pdat 解析（站点列表数据内嵌在 <script id=cart_data_script>）----
// 行布局：['postid', tid, `标题`,"/bbs/thumbs/pico8_{lid}.png",96,64,
//          "日期",大小,"作者","日期2",大小2,"作者2",0,1,0,cat,sub,'0',["tag",…],…]

fn thumb_name(thumb_path) {
    let slash = last_index_of(thumb_path, "/");
    if slash >= 0 { thumb_path.sub_string(slash + 1, thumb_path.len - slash - 1); }
    else { thumb_path; }
}

// 从缩略图路径提取 lid：/bbs/thumbs/pico8_{lid}.png → lid
fn lid_of(thumb_path) {
    let name = thumb_name(thumb_path);
    let n = name.sub_string(0, name.len - 4); // 去 .png
    if n.sub_string(0, 6) == "pico8_" {
        n.sub_string(6, n.len - 6);
    } else if n.sub_string(0, 7) == "pico64_" {
        n.sub_string(7, n.len - 7);
    } else {
        "";
    }
}

// 两端引号剥除（"…"/`…`）
fn strip_quotes(s) {
    let t = trim(s);
    if re_match(t, `(?s)^".*"$`) { return t.sub_string(1, t.len - 2); }
    if re_match(t, "(?s)^`.*`$") { return t.sub_string(1, t.len - 2); }
    t;
}

// 两端逗号剥除（trim 只吃空白；字段切片两端常带分隔逗号）
fn strip_commas(s) {
    trim(re_replace(re_replace(trim(s), "^,+", ""), ",+$", ""));
}

// 单行字段提取。row = `'199763', 160674, \`Hexxa8\`,"/bbs/thumbs/…"…`
fn parse_row(row) {
    // 标题：第一对反引号
    let q1 = row.index_of("`");
    if q1 < 0 { return (); }
    let rest = row.sub_string(q1 + 1, row.len - q1 - 1);
    let q2 = rest.index_of("`");
    if q2 < 0 { return (); }
    let title = rest.sub_string(0, q2);
    // tid：标题前段（`'199763', 160674, `）剥掉收尾逗号后取末段数字
    let head = row.sub_string(0, q1);
    let head2 = trim(head);
    let head2 = if head2.len > 0 && head2.sub_string(head2.len - 1, 1) == "," {
        head2.sub_string(0, head2.len - 1);
    } else {
        head2;
    };
    let c = last_index_of(head2, ",");
    let tid_s = trim(head2.sub_string(c + 1, head2.len - c - 1));
    // 纯数字校验（pdat 数组尾部混有站点 JS，`['…']` 会被当成行——脏行丢弃）
    if !re_match(tid_s, "^[0-9]+$") { return (); }
    let tid = tid_s.parse_int();
    // 缩略图路径
    let t3 = rest.sub_string(q2 + 1, rest.len - q2 - 1);
    let tstart = t3.index_of("/bbs/thumbs/");
    if tstart < 0 { return (); }
    let tend = t3.index_of(".png");
    let thumb_path = t3.sub_string(tstart, tend + 4 - tstart);
    let lid = lid_of(thumb_path);
    if lid == "" { return (); }
    // 日期/大小/作者：thumb 路径（含收尾引号）之后的引号字段
    let t4raw = t3.sub_string(tend + 4, t3.len - tend - 4);
    // 剥掉路径收尾引号，t4 从 `,96,64,"date",…` 开始
    let t4 = if t4raw.len > 0 && t4raw.sub_string(0, 1) == "\"" {
        t4raw.sub_string(1, t4raw.len - 1);
    } else {
        t4raw;
    };
    let marks = find_all(t4, "\"");
    let date = "";
    let size = 0;
    let author = "";
    if len(marks) >= 4 {
        date = t4.sub_string(marks[0] + 1, marks[1] - marks[0] - 1);
        author = t4.sub_string(marks[2] + 1, marks[3] - marks[2] - 1);
        let s = strip_commas(t4.sub_string(marks[1] + 1, marks[2] - marks[1] - 1));
        // 防御：站点字段位移时可能拿到非数字，降级为 0
        if re_match(s, "^[0-9]+$") {
            size = s.parse_int();
        } else {
            log_warn(`size 字段异常，按 0 处理: ${s}`);
        }
    }
    // 标签：字段 17 '0', 之后的 ["…",…]（空数组/缺省 → 空列表）
    let tags = [];
    let tmark = row.index_of("'0',[");
    if tmark >= 0 {
        let seg = row.sub_string(tmark + 5, row.len - tmark - 5);
        let end = seg.index_of("]");
        if end > 0 {
            let body = seg.sub_string(0, end);
            let ps = find_all(body, ",");
            let prev = -1;
            let i = 0;
            while i < len(ps) {
                let tag = strip_quotes(trim(body.sub_string(prev + 1, ps[i] - prev - 1)));
                if tag != "" { tags.push(tag); }
                prev = ps[i];
                i += 1;
            }
            let last = strip_quotes(trim(body.sub_string(prev + 1, body.len - prev - 1)));
            if last != "" { tags.push(last); }
        }
    }
    #{
        lid: lid,
        tid: tid,
        title: title,
        thumb_path: thumb_path,
        thumb_url: `${BBS()}${thumb_path}`,
        author: author,
        date: date,
        size_bytes: size,
        tags: tags,
    };
}

fn parse_pdat(page) {
    // 数据块是站点 JS 内嵌，非 DOM 语义——先用选择器定位 script 再文本扫描
    let scripts = html_select_text(page, "script#cart_data_script");
    if len(scripts) == 0 { return []; }
    let text = scripts[0];
    let i = text.index_of("pdat=[");
    if i < 0 { return []; }
    let seg = text.sub_string(i + 6, text.len - i - 6);
    let starts = find_all(seg, "['");
    let n = len(starts);
    let out = [];
    let k = 0;
    while k < n {
        let start = starts[k];
        let end = seg.len;
        if k + 1 < n { end = starts[k + 1] - 1; }
        // 行体：跳过行首 '[' 与收尾 ']' 前的分隔
        let row = seg.sub_string(start + 1, end - start - 1);
        let e = parse_row(row);
        if !is_nil(e) {
            out.push(e);
        }
        k += 1;
    }
    out;
}

// ---- 视图操作（按钮入口）----

fn set_cat(c) {
    if task_pending() > 0 { return; }
    storage_set("cat", c);
    storage_set("page", 0);
    fetch_list();
}

fn set_mode(m) {
    if task_pending() > 0 { return; }
    storage_set("mode", m);
    storage_set("page", 0);
    fetch_list();
}

fn go_page(delta) {
    if task_pending() > 0 { return; }
    let p = storage_get("page") + delta;
    if p < 0 { return; }
    storage_set("page", p);
    fetch_list();
}

fn refresh() {
    if task_pending() > 0 { return; }
    fetch_list();
}

// ---- 渲染 ----

fn tab(label, id, active) {
    #{
        type: "button",
        id: id,
        label: label,
        kind: if active { "primary" } else { "default" },
    };
}

fn cart_cell(e, i, thumbs) {
    let img = "";
    let p = thumbs[e.lid];
    if !is_nil(p) { img = p; }
    let kb = e.size_bytes / 1024;
    // 下载/加载进行中（有未回投任务）→ 按钮禁用，防重复触发
    let busy = task_pending() > 0;
    // 标签 chips：最多 3 个，超出折叠成数字
    let tags = e.tags;
    if is_nil(tags) { tags = []; }
    let ntags = len(tags);
    let shown = if ntags > 3 { 3 } else { ntags };
    let chips = [];
    let k = 0;
    while k < shown {
        chips.push(#{ type: "chip", text: tags[k] });
        k += 1;
    }
    if ntags > 3 {
        chips.push(#{ type: "chip", text: `+${ntags - 3}` });
    }
    let plat = if storage_get("cat") == 8 { "PICOTRON" } else { "PICO-8" };
    chips.push(#{ type: "chip", text: plat, tone: "accent" });
    #{
        type: "card",
        grow: true,
        children: [
            #{ type: "image", path: img, max_width: 220, max_height: 147 },
            #{ type: "text", text: e.title, strong: true, size: 13 },
            #{ type: "text", text: `${e.author} · ${kb}KB · ${e.date.sub_string(0, 10)}`, muted: true, size: 11 },
            #{ type: "hstack", gap: 4, children: chips },
            #{ type: "hstack", gap: 6, children: [
                #{ type: "button", id: "run-" + i, label: "▶ 运行", kind: "primary", disabled: busy, data: #{ i: i } },
                #{ type: "button", id: "copy-" + i, label: "⧉", disabled: busy, data: #{ i: i } },
                #{ type: "button", id: "save-" + i, label: "💾", disabled: busy, data: #{ i: i } },
            ]},
        ],
    };
}

fn render_bbs() {
    let cat = storage_get("cat");
    let mode = storage_get("mode");
    let page = storage_get("page");
    let t = storage_get_or("thumbs", #{});
    let es = storage_get_or("entries", []);
    let n = len(es);

    let head = #{ type: "hstack", gap: 8, children: [
        tab("PICO-8", "cat-7", cat == 7),
        tab("Picotron", "cat-8", cat == 8),
        #{ type: "divider" },
        tab("热门", "mode-hot", mode == "hot"),
        tab("最新", "mode-new", mode == "new"),
        #{ type: "divider" },
        #{ type: "button", id: "page-prev", label: "‹ 上一页" },
        #{ type: "text", text: `第 ${page + 1} 页`, muted: true },
        #{ type: "button", id: "page-next", label: "下一页 ›" },
        #{ type: "button", id: "refresh", label: "刷新" },
    ]};

    // 3 列网格
    let rows = [];
    let i = 0;
    while i < n {
        let cells = [];
        let j = 0;
        while j < 3 && i < n {
            cells.push(cart_cell(es[i], i, t));
            i += 1;
            j += 1;
        }
        rows.push(#{ type: "hstack", gap: 16, children: cells });
    }
    if n == 0 {
        rows.push(#{ type: "text", text: "暂无内容（加载中或网络不可达）", muted: true });
    }

    // 状态行 + 缩略图批次进度 + 按需加载按钮
    // 「缩略图批次进行中」（原 stage=="thumb"）推导自 thumb_next 未追平
    // batch_end；「空闲」（原 stage==""）推导自 task_pending()==0。
    let mid = [#{ type: "text", text: storage_get("status") }];
    let nxt = storage_get_or("thumb_next", 0);
    let thumb_busy = nxt < storage_get_or("batch_end", 0);
    let idle = task_pending() == 0;
    if thumb_busy && n > 0 {
        mid.push(#{ type: "progress", value: nxt, min: 0.0, max: n });
    }
    if n > 0 && nxt < n && idle {
        mid.push(#{ type: "button", id: "load-thumbs", label: `加载更多缩略图（${nxt}/${n}）` });
    }

    #{
        type: "vstack",
        gap: 12,
        children: [
            head,
            #{ type: "divider" },
            #{ type: "vstack", gap: 6, children: mid },
            #{ type: "vstack", gap: 16, children: rows },
            #{ type: "text", text: "▶ 直接下载并运行；cart 缓存在插件缓存目录。", muted: true },
        ],
    };
}

// ---- UI 事件 ----

fn on_ui_event(ev) {
    let ctl = ev.control;
    if ctl == "cat-7" { set_cat(7); return; }
    if ctl == "cat-8" { set_cat(8); return; }
    if ctl == "mode-hot" { set_mode("hot"); return; }
    if ctl == "mode-new" { set_mode("new"); return; }
    if ctl == "page-prev" { go_page(-1); return; }
    if ctl == "page-next" { go_page(1); return; }
    if ctl == "refresh" { refresh(); return; }
    if ctl == "load-thumbs" { load_more(); return; }
    // 行下标随节点 data 属性回投（api.md 行为契约 (b)），不再
    // sub_string + parse_int 反解控件 id；旧宿主无 data 时静默忽略
    if ctl.sub_string(0, 4) == "run-" {
        if is_nil(ev.data) { return; }
        run_cart(ev.data.i);
        return;
    }
    if ctl.sub_string(0, 5) == "copy-" {
        if is_nil(ev.data) { return; }
        copy_link(ev.data.i);
        return;
    }
    if ctl.sub_string(0, 5) == "save-" {
        if is_nil(ev.data) { return; }
        save_cart(ev.data.i);
        return;
    }
}
