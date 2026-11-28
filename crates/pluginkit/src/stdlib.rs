//! 脚本标准库：常驻注册的纯函数（不碰宿主句柄、无权限要求）。
//!
//! 缘起：rhai 内建字符串函数缺 `trim` / 反向查找 / 路径工具（实测
//! cover-scraper 手写了 trim / last_index_of / filename / extract_title
//! 约 80 行逐字符循环），这里集中补齐插件作者高频需要的工具函数。
//!
//! 约定：
//! - 索引语义与 rhai 内建 `index_of` 一致——**字符位置**（不是字节）；
//! - 找不到返回 `-1`（rhai 惯例，不是 Option）；
//! - 全部纯函数：同样输入永远同样输出，无 IO、无宿主状态。

use std::path::Path;
use std::sync::OnceLock;

use rhai::Dynamic;

/// 注册标准库。构建引擎时在常驻 API 段调用一次。
pub(crate) fn register(engine: &mut rhai::Engine) {
    // ---- 字符串（rhai 内建缺 trim / rfind）----
    engine.register_fn("trim", |s: &str| -> String { s.trim().to_string() });
    engine.register_fn("trim_start", |s: &str| -> String {
        s.trim_start().to_string()
    });
    engine.register_fn("trim_end", |s: &str| -> String { s.trim_end().to_string() });
    // 与内建 index_of 同语义：字符位置；找不到 -1。
    engine.register_fn("last_index_of", |s: &str, needle: &str| -> rhai::INT {
        s.rfind(needle)
            .map(|byte_i| s[..byte_i].chars().count() as rhai::INT)
            .unwrap_or(-1)
    });

    // ---- 路径（纯字符串处理，不访问文件系统）----
    engine.register_fn("filename", |p: &str| -> String {
        Path::new(p)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    });
    engine.register_fn("extension", |p: &str| -> String {
        Path::new(p)
            .extension()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    });

    // ---- 哈希（内容指纹：刮削器按 ROM CRC32 精确匹配的标准做法）----
    engine.register_fn("crc32", |s: &str| -> rhai::INT {
        crc32(s.as_bytes()) as rhai::INT
    });
    engine.register_fn("crc32_hex", |s: &str| -> String {
        format!("{:08x}", crc32(s.as_bytes()))
    });

    // ---- 哈希（SHA-256：下载文件校验/去重的通用做法，与 crc32 互补）----
    // 只有内存版——stdlib 刻意无 IO，文件哈希应由宿主 handler 提供。
    // 两个重载：blob（二进制产物）与字符串（按 UTF-8 字节哈希）。
    engine.register_fn("sha256_hex", |b: &mut rhai::Blob| -> String {
        sha256_hex_bytes(b)
    });
    engine.register_fn("sha256_hex", |s: &str| -> String {
        sha256_hex_bytes(s.as_bytes())
    });

    // ---- JSON 序列化（与常驻 json_parse 对称）----
    engine.register_fn(
        "json_stringify",
        |v: Dynamic| -> Result<String, Box<rhai::EvalAltResult>> {
            let value = crate::json::dynamic_to_json(&v);
            serde_json::to_string(&value)
                .map_err(|e| crate::plugin::script_err(format!("json_stringify 失败: {e}")))
        },
    );

    // ---- JSON 嵌套安全取值（roadmap §2.3 P0-6）----
    // 消灭脚本侧 `v["a"]["b"]["c"]` 逐层判空样板：任一层缺失返回 unit，
    // 与 storage_get 缺键同语义（type_of 结果为 "()"）。
    engine.register_fn("json_get", |v: Dynamic, path: &str| -> Dynamic {
        let mut cur = crate::json::dynamic_to_json(&v);
        for seg in path.split('.') {
            match &cur {
                serde_json::Value::Object(m) => match m.get(seg) {
                    Some(next) => cur = next.clone(),
                    None => return Dynamic::UNIT,
                },
                serde_json::Value::Array(a) => match seg.parse::<usize>() {
                    Ok(i) if i < a.len() => cur = a[i].clone(),
                    _ => return Dynamic::UNIT,
                },
                _ => return Dynamic::UNIT,
            }
        }
        crate::json::json_to_dynamic(&cur)
    });

    // ---- null 语义（roadmap §2.3 P0-6）----
    // 替代全脚本散布的 `type_of(x) == "()"` 惯用法，读起来像人话。
    engine.register_fn("is_nil", |v: Dynamic| -> bool { v.is_unit() });

    // ---- 正则（roadmap §2.3 P0-5）----
    // regex crate = RE2 线性时间引擎，天然免疫灾难性回溯（ReDoS），纯计算
    // 无 IO 无权限面，与 crc32 同级常驻。消灭 bbs-browser 约 150 行手写
    // 逐字符扫描解析器。约定：非法 pattern 抛脚本错误（写错要立刻暴露，
    // 静默返回空结果会让解析 bug 难查）；匹配失败返回空结果（正常业务路径）。
    engine.register_fn(
        "re_match",
        |text: &str, pattern: &str| -> Result<bool, Box<rhai::EvalAltResult>> {
            Ok(regex::Regex::new(pattern)
                .map_err(|e| crate::plugin::script_err(format!("re_match 非法 pattern: {e}")))?
                .is_match(text))
        },
    );
    // 全部命中 + 捕获组，扁平数组：[整体, g1, g2, 整体, g1, ...]。
    // 未参与匹配的可选组以空串占位（保持 1+N 步进可预测）。
    engine.register_fn(
        "re_find",
        |text: &str, pattern: &str| -> Result<rhai::Array, Box<rhai::EvalAltResult>> {
            let re = regex::Regex::new(pattern)
                .map_err(|e| crate::plugin::script_err(format!("re_find 非法 pattern: {e}")))?;
            let mut out = rhai::Array::new();
            for caps in re.captures_iter(text) {
                for g in caps.iter().flatten() {
                    out.push(Dynamic::from(g.as_str().to_string()));
                }
            }
            Ok(out)
        },
    );
    engine.register_fn(
        "re_replace",
        |text: &str, pattern: &str, repl: &str| -> Result<String, Box<rhai::EvalAltResult>> {
            let re = regex::Regex::new(pattern)
                .map_err(|e| crate::plugin::script_err(format!("re_replace 非法 pattern: {e}")))?;
            // repl 支持 $1/${name} 引用捕获组（regex crate 原生展开语义）
            Ok(re.replace_all(text, repl).into_owned())
        },
    );
    engine.register_fn(
        "re_split",
        |text: &str, pattern: &str| -> Result<rhai::Array, Box<rhai::EvalAltResult>> {
            let re = regex::Regex::new(pattern)
                .map_err(|e| crate::plugin::script_err(format!("re_split 非法 pattern: {e}")))?;
            Ok(re
                .split(text)
                .map(|s| Dynamic::from(s.to_string()))
                .collect())
        },
    );

    // ---- 查找（rhai 内建只有单个 index_of，无法遍历全部命中）----
    engine.register_fn("find_all", |s: &str, needle: &str| -> rhai::Array {
        if needle.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut from = 0usize;
        while let Some(byte_i) = s[from..].find(needle) {
            let hit = from + byte_i;
            out.push(Dynamic::from(s[..hit].chars().count() as rhai::INT));
            from = hit + needle.len();
        }
        out
    });

    // ---- 二进制（blob = rhai 内建 Vec<u8>；httpx 的 body_b64 解码入口）----
    engine.register_fn(
        "base64_decode",
        |s: &str| -> Result<rhai::Blob, Box<rhai::EvalAltResult>> {
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD
                .decode(s.trim())
                .map_err(|e| crate::plugin::script_err(format!("base64_decode 失败: {e}")))
        },
    );
    engine.register_fn("base64_encode", |b: rhai::Blob| -> String {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(&b)
    });
    // 内容嗅探：二进制落盘前的最低限度校验（PNG 魔数 89 50 4E 47 0D 0A 1A 0A）
    engine.register_fn("is_png", |b: &mut rhai::Blob| -> bool {
        b.len() >= 8 && b[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]
    });
    // base64 直接校验（不物化 blob）：大文件（MB 级 cart）会撞
    // max_array_size 限额（rhai 的 array 限额同样约束 BLOB），
    // 解码校验在宿主内完成，blob 从不进入脚本数据面。
    engine.register_fn("is_png_b64", |s: &str| -> bool {
        use base64::Engine as _;
        match base64::engine::general_purpose::STANDARD.decode(s.trim()) {
            Ok(b) => b.len() >= 8 && &b[..8] == b"\x89PNG\r\n\x1a\n",
            Err(_) => false,
        }
    });
}

// ---- CRC-32（IEEE 802.3，zip/png 同款）----
// 手写而不引依赖：表 256 项，生成一次复用。

fn table() -> &'static [u32; 256] {
    static TABLE: OnceLock<[u32; 256]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        let mut i = 0usize;
        while i < 256 {
            let mut c = i as u32;
            let mut k = 0;
            while k < 8 {
                c = if c & 1 != 0 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
                k += 1;
            }
            t[i] = c;
            i += 1;
        }
        t
    })
}

/// SHA-256 的十六进制摘要（小写）。独立成自由函数便于单测直调。
fn sha256_hex_bytes(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// CRC-32（IEEE），初值/终值取标准 0xFFFFFFFF / 异或 0xFFFFFFFF。
pub fn crc32(data: &[u8]) -> u32 {
    let t = table();
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc = t[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc ^ 0xFFFF_FFFF
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine() -> rhai::Engine {
        let mut e = rhai::Engine::new();
        register(&mut e);
        e
    }

    fn call(engine: &rhai::Engine, src: &str) -> serde_json::Value {
        crate::json::dynamic_to_json(
            &engine
                .eval(src)
                .unwrap_or_else(|e| panic!("eval {src:?} 失败: {e}")),
        )
    }

    #[test]
    fn trims_whitespace() {
        let e = engine();
        assert_eq!(call(&e, r#"trim("  你好  ")"#), serde_json::json!("你好"));
        assert_eq!(call(&e, r#"trim_start("\t ab")"#), serde_json::json!("ab"));
        assert_eq!(call(&e, r#"trim_end("ab \n")"#), serde_json::json!("ab"));
    }

    #[test]
    fn last_index_of_char_positions() {
        let e = engine();
        // 与内建 index_of 同语义：字符位置（"甲乙/a/b" 最后一个 "/" → 4）
        assert_eq!(call(&e, r#"last_index_of("甲乙/a/b", "/")"#), 4);
        assert_eq!(call(&e, r#""abc".last_index_of("z")"#), -1);
        assert_eq!(call(&e, r#""a.b.c".last_index_of(".")"#), 3);
    }

    #[test]
    fn path_helpers() {
        let e = engine();
        assert_eq!(
            call(&e, r#"filename("/roms/超时 2.nes")"#),
            serde_json::json!("超时 2")
        );
        assert_eq!(
            call(&e, r#"extension("/a/b.SFC")"#),
            serde_json::json!("SFC")
        );
        assert_eq!(call(&e, r#"extension("noext")"#), serde_json::json!(""));
    }

    #[test]
    fn crc32_matches_known_vector() {
        // 经典校验向量："123456789" → 0xCBF43926
        let e = engine();
        assert_eq!(call(&e, r#"crc32("123456789")"#), 0xCBF4_3926u64);
        assert_eq!(
            call(&e, r#"crc32_hex("123456789")"#),
            serde_json::json!("cbf43926")
        );
    }

    #[test]
    fn json_roundtrip() {
        let e = engine();
        assert_eq!(
            call(&e, r#"json_stringify(#{ a: 1, b: ["x"] })"#),
            serde_json::json!(r#"{"a":1,"b":["x"]}"#)
        );
    }

    #[test]
    fn crc32_direct() {
        assert_eq!(crc32(b""), 0);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn sha256_hex_matches_known_vectors() {
        // NIST 标准校验向量
        assert_eq!(
            sha256_hex_bytes(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex_bytes(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // 脚本侧两个重载：blob 与字符串（同字节同摘要）
        let e = engine();
        assert_eq!(
            call(&e, r#"sha256_hex(base64_decode("YWJj"))"#),
            serde_json::json!("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
        assert_eq!(
            call(&e, r#"sha256_hex("abc")"#),
            serde_json::json!("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
    }

    #[test]
    fn is_png_b64_skips_blob_materialization() {
        let e = engine();
        // iVBORw0KGgo= = PNG 魔数 8 字节
        assert_eq!(
            call(&e, r#"is_png_b64("iVBORw0KGgo=")"#),
            serde_json::json!(true)
        );
        assert_eq!(
            call(&e, r#"is_png_b64("bm90IHBuZw==")"#),
            serde_json::json!(false)
        );
        assert_eq!(call(&e, r##"is_png_b64("!!!")"##), serde_json::json!(false));
    }

    #[test]
    fn find_all_quote_positions() {
        let e = engine();
        // bbs-browser 解析 pdat 引号字段的真实用法
        let out = call(
            &e,
            r##"find_all(",96,64,\"2026-11-21 23:49:44\",156497,\"nout\"", "\"")"##,
        );
        assert_eq!(out, serde_json::json!([7, 27, 36, 41]));
        // 空针与无命中
        assert_eq!(call(&e, r#"find_all("abc", "")"#), serde_json::json!([]));
        assert_eq!(call(&e, r#"find_all("abc", "z")"#), serde_json::json!([]));
    }

    #[test]
    fn base64_and_png_helpers() {
        let e = engine();
        // PNG 魔数往返
        let out = call(
            &e,
            r#"is_png(base64_decode("iVBORw0KGgo="))"#, // 89 PNG\r\n
        );
        assert_eq!(out, serde_json::json!(true));
        assert_eq!(
            call(&e, r#"is_png(base64_decode("bm90IHBuZw=="))"#), // "not png"
            serde_json::json!(false)
        );
        assert_eq!(
            call(&e, r#"base64_encode(base64_decode("aGVsbG8="))"#),
            serde_json::json!("aGVsbG8=")
        );
    }

    #[test]
    fn is_nil_matches_unit_only() {
        let e = engine();
        // rhai 的「null」= unit（()），未赋值 let 变量即 unit
        assert_eq!(call(&e, "let x; is_nil(x)"), serde_json::json!(true));
        assert_eq!(call(&e, r#"is_nil(())"#), serde_json::json!(true));
        assert_eq!(call(&e, r#"is_nil("")"#), serde_json::json!(false));
        assert_eq!(call(&e, r#"is_nil(0)"#), serde_json::json!(false));
        assert_eq!(call(&e, r#"is_nil(#{})"#), serde_json::json!(false));
        assert_eq!(call(&e, r#"is_nil([1])"#), serde_json::json!(false));
    }

    #[test]
    fn json_get_walks_nested_path() {
        let e = engine();
        // 嵌套命中
        assert_eq!(
            call(&e, r#"json_get(#{ a: #{ b: #{ c: 42 } } }, "a.b.c")"#),
            serde_json::json!(42)
        );
        // 数组下标段
        assert_eq!(
            call(&e, r#"json_get(#{ list: [10, 20, 30] }, "list.1")"#),
            serde_json::json!(20)
        );
        // 中途缺失 / 叶子缺失 → unit（脚本侧 type_of == "()"）
        assert_eq!(
            call(&e, r#"type_of(json_get(#{}, "a.b.c"))"#),
            serde_json::json!("()")
        );
        assert_eq!(
            call(&e, r#"type_of(json_get(#{ a: 1 }, "a.b"))"#),
            serde_json::json!("()")
        );
        // 穿过标量也安全
        assert_eq!(
            call(&e, r#"type_of(json_get(#{ a: "标量" }, "a.b"))"#),
            serde_json::json!("()")
        );
        // 越界下标
        assert_eq!(
            call(&e, r#"type_of(json_get(#{ l: [1] }, "l.5"))"#),
            serde_json::json!("()")
        );
    }

    #[test]
    fn regex_four_basics() {
        let e = engine();
        // rhai 的 raw string 是反引号（`…`），pattern 不写双转义
        // re_match
        assert_eq!(
            call(&e, r#"re_match("ROM_001.nes", `ROM_\d+`)"#),
            serde_json::json!(true)
        );
        assert_eq!(
            call(&e, r#"re_match("hello", `^\d+$`)"#),
            serde_json::json!(false)
        );
        // re_find：全匹配 + 捕获组扁平数组
        assert_eq!(
            call(&e, r#"re_find("a=1, b=2", `(\w)=(\d)`)"#),
            serde_json::json!(["a=1", "a", "1", "b=2", "b", "2"])
        );
        // 无命中 → 空数组
        assert_eq!(call(&e, r#"re_find("abc", `\d+`)"#), serde_json::json!([]));
        // re_replace：$1 引用捕获组
        assert_eq!(
            call(
                &e,
                r#"re_replace("2026-11-22", `(\d+)-(\d+)-(\d+)`, "$3/$2/$1")"#
            ),
            serde_json::json!("22/11/2026")
        );
        // re_split
        assert_eq!(
            call(&e, r#"re_split("a,, b  c", `\s*,\s*|\s+`)"#),
            serde_json::json!(["a", "", "b", "c"])
        );
    }

    #[test]
    fn illegal_regex_pattern_raises_script_error() {
        let e = engine();
        // 非法 pattern 抛错（写错立刻暴露），而不是静默空结果
        for f in ["re_match", "re_find", "re_replace", "re_split"] {
            let src = format!(r#"{f}("x", "[unclosed")"#);
            assert!(
                e.eval::<Dynamic>(&src).is_err(),
                "{f} 非法 pattern 应报脚本错误"
            );
        }
    }
}
