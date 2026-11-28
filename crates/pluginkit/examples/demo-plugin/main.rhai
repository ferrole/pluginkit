// HTTP 抓取演示插件。
//
// 展示三层能力协作：
// - tasks: task_run 立即返回 id，不阻塞 UI 主线程；
// - net:   "http" 任务类型的额外权限门（没申请 = 同步报错）；
// - storage/ui: 结果落地 + toast 通知。

// 宿主（example）调用：发起抓取，返回 task_id。
fn fetch_games(base_url) {
    let tid = task_run("http", #{
        method: "GET",
        url: base_url + "/api/games",
    });
    log_info("已发起抓取任务 #" + tid + " → " + base_url + "/api/games");
    tid
}

// 失败回投演示：URL 在声明与宿主策略范围内，但端口没服务监听——
// 请求正常发出，连接失败以 ok=false 回投（异步路径）。
fn fetch_unreachable() {
    let tid = task_run("http", #{
        method: "GET",
        url: "http://127.0.0.1:1/api/games",
    });
    log_info("已发起不可达抓取任务 #" + tid + "（连接失败，走 on_task_done 失败分支）");
    tid
}

// 声明演示：URL 在宿主白名单内（127.0.0.1），但不在插件自己声明的
// net_urls（只声明了 /api/*）里——提交点同步报错，请求根本不会发出。
fn fetch_out_of_scope(base_url) {
    let tid = task_run("http", #{
        method: "GET",
        url: base_url + "/admin/secrets",
    });
    log_info("已发起越界抓取任务 #" + tid + "（应被 net_urls 声明拒绝）");
    tid
}

// 任务回投入口：#{ task_id, ok, value | error }
fn on_task_done(result) {
    if result.ok {
        let data = json_parse(result.value.body);
        let count = len(data.games);
        ui_toast("ok", "抓取完成：拿到 " + count + " 个游戏（HTTP " + result.value.status + "）");
        storage_set("last_fetch_count", count);
        // 取第一个游戏名展示 —— 插件拿到的是纯数据，怎么呈现自己定
        if count > 0 {
            storage_set("first_game", data.games[0].name);
        }
    } else {
        ui_toast("error", "抓取失败：" + result.error);
        storage_set("last_error", result.error);
    }
}
