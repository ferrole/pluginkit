//! 插件存储后端基准：MemoryStore vs RedbStore。
//!
//! 用法：`cargo run -p pluginkit --example storage_bench`（AGENTS.md 规定
//! 开发调试禁 --release；基准测量不是调试，决策请看 --release 一轮的数据）。
//!
//! 口径说明：
//! - **纯后端对比**：rhai 引擎的脚本层开销（参数转换/权限门/时间片）不进
//!   计时——那是两层后端共享的固定成本，混进来只会稀释倍率信号；
//! - 每个负载先 warmup 一次（页缓存 / 分配器预热），再测 3 轮取**中位数**
//!   （fsync 抖动大，均值会被单次毛刺带偏）；
//! - MemoryStore 的「持久化成本」按 anyemu 现行模式计：整表 serde_json
//!   序列化（storage.json，宿主侧 5s 节流）；RedbStore 天然随写提交，
//!   对应列给出「冷打开耗时」；
//! - redb 文件放 tempfile 目录，进程退出自动清理。

use std::fmt;
use std::time::{Duration, Instant};

use pluginkit::storage::{MemoryStore, RedbStore, StorageMap, StorageStore};

/// ~200B 的小 map 值（playtime 类插件的真实形态：结构化统计对象）。
fn small_value(i: usize) -> serde_json::Value {
    serde_json::json!({
        "game": "goldminer",
        "session": i,
        "seconds": 1234 + i,
        "days": [1, 2, 3, 4, 5],
        "note": "x".repeat(96),
    })
}

/// ~50KB 的大值（缩略图 / 导出快照类负载）。
fn big_value(seed: usize) -> serde_json::Value {
    serde_json::json!({ "blob": "b".repeat(50_000), "seed": seed })
}

fn ns(p: &str, k: usize) -> (String, String) {
    (p.to_string(), format!("key_{k:06}"))
}

/// 计时包装：跑一遍闭包返回耗时（闭包内部自建新鲜后端 + 只圈住操作段）。
fn median_of_3(mut round: impl FnMut() -> Duration) -> Duration {
    round(); // warmup
    let mut samples = [round(), round(), round()];
    samples.sort();
    samples[1]
}

fn fmt_d(d: Duration) -> String {
    let us = d.as_nanos() / 1_000;
    if us < 1_000 {
        format!("{us}µs")
    } else if us < 1_000_000 {
        format!("{:.1}ms", us as f64 / 1_000.0)
    } else {
        format!("{:.2}s", us as f64 / 1_000_000.0)
    }
}

/// 对照表的一行。两侧语义可以不同（如「整表 JSON 序列化」vs「冷打开」），
/// 用 note 说明各自口径。
struct Row {
    op: String,
    memory: Option<Duration>,
    redb: Option<Duration>,
}

impl fmt::Display for Row {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ratio = match (self.memory, self.redb) {
            (Some(m), Some(r)) if m.as_nanos() > 0 => {
                format!("{:>7.1}×", r.as_nanos() as f64 / m.as_nanos() as f64)
            }
            _ => "      -".to_string(),
        };
        writeln!(
            f,
            "{:<34} {:>12} {:>12} {ratio}",
            self.op,
            self.memory.map(fmt_d).unwrap_or_else(|| "-".into()),
            self.redb.map(fmt_d).unwrap_or_else(|| "-".into()),
        )
    }
}

fn main() {
    println!("== 插件存储后端基准（纯后端对比，不含 rhai 脚本层开销）==");
    println!("   口径：每负载 warmup 1 次 + 3 轮取中位数；值 = ~200B map\n");

    let mut rows: Vec<Row> = Vec::new();

    // ---------------- 顺序写（值 ~200B map）----------------
    for n in [100usize, 1_000, 5_000] {
        let mem = median_of_3(|| {
            let mut store = MemoryStore::new();
            let t = Instant::now();
            for i in 0..n {
                store.set(ns("p", i), small_value(i));
            }
            t.elapsed()
        });
        let redb = median_of_3(|| {
            // 每轮新鲜文件：排除「复用同一 db 的页缓存红利」，贴近首启真实写入
            let tmp = tempfile::tempdir().unwrap();
            let mut store = RedbStore::open(&tmp.path().join("b.redb")).unwrap();
            let t = Instant::now();
            for i in 0..n {
                store.set(ns("p", i), small_value(i));
            }
            t.elapsed()
        });
        rows.push(Row {
            op: format!("顺序写 {n} 键（~200B map）"),
            memory: Some(mem),
            redb: Some(redb),
        });
    }

    // ---------------- 顺序读全表（1000 键）----------------
    // 预填充在计时外：两后端同一起点。读全表走 snapshot()（宿主落盘 /
    // devtools 展示的同一条路径）。
    let prefill = |store: &mut dyn StorageStore| {
        for i in 0..1_000 {
            store.set(ns("p", i), small_value(i));
        }
    };
    let mem = median_of_3(|| {
        let mut store = MemoryStore::new();
        prefill(&mut store);
        let t = Instant::now();
        let snap: StorageMap = store.snapshot();
        std::hint::black_box(&snap);
        t.elapsed()
    });
    let redb = median_of_3(|| {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = RedbStore::open(&tmp.path().join("b.redb")).unwrap();
        prefill(&mut store);
        let t = Instant::now();
        let snap: StorageMap = store.snapshot();
        std::hint::black_box(&snap);
        t.elapsed()
    });
    rows.push(Row {
        op: "顺序读全表 1000 键".into(),
        memory: Some(mem),
        redb: Some(redb),
    });

    // ---------------- 点读 1000 次（全部命中）----------------
    let mem = median_of_3(|| {
        let mut store = MemoryStore::new();
        prefill(&mut store);
        let t = Instant::now();
        for i in 0..1_000 {
            let _ = store.get(&ns("p", i % 1_000));
        }
        t.elapsed()
    });
    let redb = median_of_3(|| {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = RedbStore::open(&tmp.path().join("b.redb")).unwrap();
        prefill(&mut store);
        let t = Instant::now();
        for i in 0..1_000 {
            let _ = store.get(&ns("p", i % 1_000));
        }
        t.elapsed()
    });
    rows.push(Row {
        op: "点读 1000 次（全命中）".into(),
        memory: Some(mem),
        redb: Some(redb),
    });

    // ---------------- 更新 1000 次（读改写回，playtime 真实模式）----------------
    let bump = |v: &serde_json::Value| {
        let mut v = v.clone();
        if let Some(o) = v.as_object_mut() {
            o.insert("seconds".into(), serde_json::json!(9999));
        }
        v
    };
    let mem = median_of_3(|| {
        let mut store = MemoryStore::new();
        prefill(&mut store);
        let t = Instant::now();
        for i in 0..1_000 {
            let k = ns("p", i);
            if let Some(v) = store.get(&k) {
                store.set(k, bump(&v));
            }
        }
        t.elapsed()
    });
    let redb = median_of_3(|| {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = RedbStore::open(&tmp.path().join("b.redb")).unwrap();
        prefill(&mut store);
        let t = Instant::now();
        for i in 0..1_000 {
            let k = ns("p", i);
            if let Some(v) = store.get(&k) {
                store.set(k, bump(&v));
            }
        }
        t.elapsed()
    });
    rows.push(Row {
        op: "更新 1000 次（读改写回，playtime 模式）".into(),
        memory: Some(mem),
        redb: Some(redb),
    });

    // ---------------- 持久化成本 ----------------
    // MemoryStore：整表 serde_json 序列化到 String（anyemu storage.json 模式，
    // 宿主侧 5s 节流——每次落盘都要付一次全表序列化）。
    // RedbStore：写操作即提交，没有独立「落盘」动作；对应给「冷打开已有 db」。
    // 与 anyemu save_storage 同款编码：键拼成 "plugin\u{1}key" 的 JSON 对象
    let mem = median_of_3(|| {
        let mut store = MemoryStore::new();
        prefill(&mut store);
        let t = Instant::now();
        let map: serde_json::Map<String, serde_json::Value> = store
            .snapshot()
            .into_iter()
            .map(|((p, k), v)| (format!("{p}\u{1}{k}"), v))
            .collect();
        let s = serde_json::to_string(&map).unwrap();
        std::hint::black_box(&s);
        t.elapsed()
    });
    // 冷打开：先建一个已填充的 db（计时外），计时只圈 open。
    let cold_open = || {
        let tmp = tempfile::tempdir().unwrap();
        {
            let mut store = RedbStore::open(&tmp.path().join("b.redb")).unwrap();
            prefill(&mut store);
        }
        let t = Instant::now();
        let store = RedbStore::open(&tmp.path().join("b.redb")).unwrap();
        std::hint::black_box(&store);
        t.elapsed()
    };
    let redb = median_of_3(cold_open);
    rows.push(Row {
        op: "持久化成本（mem=整表JSON序列化 / redb=冷打开）".into(),
        memory: Some(mem),
        redb: Some(redb),
    });

    // ---------------- 冷启动恢复 ----------------
    // MemoryStore：从 JSON 反序列化整表；RedbStore：open + 100 次点读。
    // 与 anyemu 的恢复同款：JSON 对象 → 按 \u{1} 切回 (plugin_id, key)
    let mem = median_of_3(|| {
        let mut store = MemoryStore::new();
        prefill(&mut store);
        let map: serde_json::Map<String, serde_json::Value> = store
            .snapshot()
            .into_iter()
            .map(|((p, k), v)| (format!("{p}\u{1}{k}"), v))
            .collect();
        let json = serde_json::to_string(&map).unwrap();
        let t = Instant::now();
        let parsed: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&json).unwrap();
        let restored: StorageMap = parsed
            .into_iter()
            .map(|(joined, v)| {
                let (p, k) = joined.split_once('\u{1}').unwrap();
                ((p.to_string(), k.to_string()), v)
            })
            .collect();
        let storage = MemoryStore::from_map(restored);
        std::hint::black_box(&storage);
        t.elapsed()
    });
    let redb = median_of_3(|| {
        let tmp = tempfile::tempdir().unwrap();
        {
            let mut store = RedbStore::open(&tmp.path().join("b.redb")).unwrap();
            prefill(&mut store);
        }
        let t = Instant::now();
        let store = RedbStore::open(&tmp.path().join("b.redb")).unwrap();
        for i in 0..100 {
            let _ = store.get(&ns("p", i));
        }
        t.elapsed()
    });
    rows.push(Row {
        op: "冷启动恢复（mem=JSON反序列化 / redb=open+100点读）".into(),
        memory: Some(mem),
        redb: Some(redb),
    });

    // ---------------- 大值场景：50 键 × 50KB ----------------
    let big_prefill = |store: &mut dyn StorageStore| {
        for i in 0..50 {
            store.set(ns("big", i), big_value(i));
        }
    };
    let mem = median_of_3(|| {
        let mut store = MemoryStore::new();
        let t = Instant::now();
        big_prefill(&mut store);
        t.elapsed()
    });
    let redb = median_of_3(|| {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = RedbStore::open(&tmp.path().join("b.redb")).unwrap();
        let t = Instant::now();
        big_prefill(&mut store);
        t.elapsed()
    });
    rows.push(Row {
        op: "大值写 50 键 × 50KB".into(),
        memory: Some(mem),
        redb: Some(redb),
    });
    let mem = median_of_3(|| {
        let mut store = MemoryStore::new();
        big_prefill(&mut store);
        let t = Instant::now();
        let snap: StorageMap = store.snapshot();
        std::hint::black_box(&snap);
        t.elapsed()
    });
    let redb = median_of_3(|| {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = RedbStore::open(&tmp.path().join("b.redb")).unwrap();
        big_prefill(&mut store);
        let t = Instant::now();
        let snap: StorageMap = store.snapshot();
        std::hint::black_box(&snap);
        t.elapsed()
    });
    rows.push(Row {
        op: "大值读全表 50 键".into(),
        memory: Some(mem),
        redb: Some(redb),
    });

    // ---------------- 输出对照表 ----------------
    println!(
        "{:<34} {:>12} {:>12} {:>8}",
        "操作", "MemoryStore", "RedbStore", "倍率"
    );
    println!("{}", "-".repeat(72));
    for r in &rows {
        print!("{r}");
    }
    println!(
        "\n注：倍率 = RedbStore / MemoryStore；redb 的写含每次提交的 fsync（写慢是 ACID 的价格）。"
    );
}
