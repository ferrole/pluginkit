//! HTTP 任务执行器：`task_run("http", …)` 的宿主侧实现与 `net_urls` 校验。
//!
//! 启用 `http` feature（默认开启）时提供 `HttpTaskRunner`：包装
//! `rhai_httpx::HttpxPackage`，在后台线程（[`crate::tasks::TaskRunner`] 约定）
//! 按宿主配置的 `HttpxPolicy` 执行 HTTP 请求。任务发起在
//! 脚本所在线程只提交不阻塞；结果经 `on_task_done(task_id, #{ok, value|error})`
//! 回投。
//!
//! payload（JSON object）：
//! ```json
//! { "method": "GET", "url": "…", "headers": {"K": "V"}, "body": "…", "timeout_secs": 3 }
//! ```
//! `method`/`url` 必填，其余可选。结果 value（JSON object）：
//! ```json
//! { "ok": true, "status": 200, "status_text": "OK", "url": "…", "headers": {"…": "…"},
//!   "body": "…", "body_b64": "…" }
//! ```
//! `body` 是 UTF-8 lossy 文本；二进制载荷（图片/文件下载）必须走
//! `body_b64`（原始字节无损的 base64，配合 stdlib `base64_decode`）。
//!
//! # URL 出站声明（manifest `net_urls`）
//!
//! `net` 权限之上，插件可在 manifest 里声明要访问的 URL 模式清单
//! （[`PluginManifest::net_urls`](crate::manifest::PluginManifest::net_urls)），
//! 安装/启用界面把它作为「该插件将访问」清单展示给用户。声明非空时，
//! `task_run("http", …)` 在提交点校验 URL 必须匹配至少一条模式，否则
//! 同步报错（请求根本不会发出）。
//!
//! 模式格式 `scheme://host[:port][/path-glob]`：
//! - scheme 只允许 `http`/`https`（字面量）；
//! - host 段支持 glob（`*`/`?`，大小写不敏感），如 `api.github.com`、
//!   `127.0.0.1:*`、`*.example.com`；
//! - path 段可选，支持 glob；**不写 path = 该主机任意路径**。匹配对象是
//!   「path + query」整体。
//!
//! 分层职责：声明（插件向用户的承诺，提交点校验）∩ 出站策略
//! （`HttpxPolicy`，宿主的全局底线：白名单/超时/大小限额，
//! runner 侧强制）。重定向后的跳转不受声明约束、仍受宿主策略约束——
//! 宿主策略收敛时（如只放行白名单主机）这条残余面是安全的。

#[cfg(feature = "http")]
pub use rhai_httpx::HttpxPolicy;

#[cfg(feature = "http")]
use serde_json::{Value, json};

#[cfg(feature = "http")]
use crate::tasks::TaskRunner;

/// 权限门控由 [`crate::host_api`] 的 task_run 注册点做（看 manifest 是否
/// 申请 `net`）；这里只认 kind。
pub const HTTP_TASK_KIND: &str = "http";

/// 校验 manifest `net_urls` 的一条 URL 模式格式（加载期调用）。
pub fn validate_url_pattern(pat: &str) -> Result<(), String> {
    let (scheme, rest) = pat.split_once("://").ok_or("缺少 ://")?;
    if scheme != "http" && scheme != "https" {
        return Err(format!("scheme 只允许 http/https，得到 {scheme:?}"));
    }
    let host = rest.split('/').next().unwrap_or("");
    if host.is_empty() {
        return Err("host 段为空".into());
    }
    if host.contains('@') {
        return Err("host 段不允许 userinfo（user@host）".into());
    }
    Ok(())
}

struct ParsedHttpUrl {
    scheme: String,
    host_port: String,
    path_query: String,
}

fn parse_http_url(url: &str) -> Result<ParsedHttpUrl, String> {
    let (scheme_raw, rest) = url
        .split_once("://")
        .ok_or_else(|| format!("URL {url:?} 无法解析: 缺少 ://"))?;
    let scheme = scheme_raw.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(format!("只允许 http/https，得到 {scheme:?}"));
    }
    let rest = rest.split('#').next().unwrap_or(rest);
    let (authority, path_query) = match rest.find(['/', '?']) {
        Some(idx) if rest.as_bytes()[idx] == b'/' => (&rest[..idx], rest[idx..].to_string()),
        Some(idx) => (&rest[..idx], format!("/{}", &rest[idx..])),
        None => (rest, "/".to_string()),
    };
    let host_port_raw = authority
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(authority);
    if host_port_raw.is_empty()
        || host_port_raw
            .bytes()
            .any(|b| b.is_ascii_control() || b == b' ')
    {
        return Err(format!("URL {url:?} 无法解析: host 非法"));
    }
    let (host, port_str) = if host_port_raw.starts_with('[') {
        let end = host_port_raw
            .find(']')
            .ok_or_else(|| format!("URL {url:?} 无法解析: IPv6 缺少 ]"))?;
        let host = &host_port_raw[..=end];
        let tail = &host_port_raw[end + 1..];
        if tail.is_empty() {
            (host, None)
        } else if let Some(p) = tail.strip_prefix(':') {
            (host, Some(p))
        } else {
            return Err(format!("URL {url:?} 无法解析: 端口格式非法"));
        }
    } else if let Some((h, p)) = host_port_raw.rsplit_once(':') {
        (h, Some(p))
    } else {
        (host_port_raw, None)
    };
    if host.is_empty() || (!host.starts_with('[') && host.contains(':')) {
        return Err(format!("URL {url:?} 无法解析: host 非法"));
    }
    let port = match port_str {
        None | Some("") => None,
        Some(p) => {
            let n = p
                .parse::<u16>()
                .map_err(|_| format!("URL {url:?} 无法解析: 端口 {p:?} 非法"))?;
            if (scheme == "http" && n == 80) || (scheme == "https" && n == 443) {
                None
            } else {
                Some(n)
            }
        }
    };
    let host_port = match port {
        Some(p) => format!("{host}:{p}"),
        None => host.to_string(),
    };
    Ok(ParsedHttpUrl {
        scheme,
        host_port,
        path_query,
    })
}

/// URL 是否匹配声明模式清单。空清单 = 不在 URL 层限制（Ok）。
pub fn url_allowed(patterns: &[String], url: &str) -> Result<(), String> {
    if patterns.is_empty() {
        return Ok(());
    }
    let parsed = parse_http_url(url)?;

    for pat in patterns {
        let (pscheme, rest) = pat
            .split_once("://")
            .ok_or_else(|| format!("模式 {pat:?} 缺少 ://（manifest 校验应已拦住）"))?;
        if pscheme != parsed.scheme {
            continue;
        }
        let (phost, ppath) = match rest.split_once('/') {
            // split_once 吃掉了分隔符，补回前导 '/' 与 URL path 对齐
            Some((h, p)) => (h, Some(format!("/{p}"))),
            None => (rest, None), // 不写 path = 任意路径
        };
        if !glob(
            phost.to_ascii_lowercase().as_bytes(),
            parsed.host_port.to_ascii_lowercase().as_bytes(),
        ) {
            continue;
        }
        if let Some(pp) = ppath
            && !glob(pp.as_bytes(), parsed.path_query.as_bytes())
        {
            continue;
        }
        return Ok(());
    }
    Err(format!(
        "URL {url:?} 不在插件声明的 net_urls 清单内（声明: {patterns:?}）；安装前用户只批准了这些地址"
    ))
}

/// 与 rhai-httpx 同语义的迭代式 glob：`*` = 任意串，`?` = 单个字符。
fn glob(pat: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0usize, 0usize);
    let (mut star, mut after_star) = (None::<usize>, 0usize);
    while t < text.len() {
        if p < pat.len() && (pat[p] == b'?' || pat[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pat.len() && pat[p] == b'*' {
            star = Some(p);
            after_star = t;
            p += 1;
        } else if let Some(s) = star {
            p = s + 1;
            after_star += 1;
            t = after_star;
        } else {
            return false;
        }
    }
    while p < pat.len() && pat[p] == b'*' {
        p += 1;
    }
    p == pat.len()
}

/// 按策略执行插件 HTTP 任务的后台执行器。
///
/// 由宿主经 `PluginHost::add_task_runner("http", ...)` 挂载，跑在任务后台线程，`Send + Sync`。
#[cfg(feature = "http")]
pub struct HttpTaskRunner {
    pkg: rhai_httpx::HttpxPackage,
}

#[cfg(feature = "http")]
impl Default for HttpTaskRunner {
    fn default() -> Self {
        // 默认带 250ms 礼貌限速，避免批量抓取触发目标站限流
        Self::new(HttpxPolicy::default().with_min_interval_ms(250))
    }
}

#[cfg(feature = "http")]
impl HttpTaskRunner {
    pub fn new(policy: HttpxPolicy) -> Self {
        Self {
            pkg: rhai_httpx::HttpxPackage::with_policy(policy),
        }
    }

    /// 把脚本 payload 翻译成 [`rhai_httpx::HttpxRequest`] 并执行。
    fn run_request(&self, payload: &Value) -> Result<Value, String> {
        let method = payload["method"]
            .as_str()
            .ok_or("payload 缺少 \"method\" 字符串")?;
        let url = payload["url"]
            .as_str()
            .ok_or("payload 缺少 \"url\" 字符串")?;
        let mut req = rhai_httpx::HttpxRequest {
            method: method.to_string(),
            url: url.to_string(),
            ..rhai_httpx::HttpxRequest::get("")
        };
        if let Some(body) = payload["body"].as_str() {
            req.body = Some(body.to_string());
        }
        if let Some(secs) = payload["timeout_secs"].as_u64() {
            req.timeout = Some(std::time::Duration::from_secs(secs));
        }
        if let Some(headers) = payload["headers"].as_object() {
            for (k, v) in headers {
                let Some(v) = v.as_str() else {
                    return Err(format!("headers.{k} 必须是字符串"));
                };
                req.headers.push((k.clone(), v.to_string()));
            }
        }

        let resp = self.pkg.send(&req).map_err(|e| e.to_string())?;
        use base64::Engine as _;
        Ok(json!({
            "ok": resp.ok(),
            "status": resp.status,
            "status_text": resp.status_text,
            "url": resp.url,
            "headers": dedup_headers(&resp.headers),
            "body": resp.body,
            // 二进制载荷（图片/cart 等）：body 是 lossy 文本会损坏，走 b64
            "body_b64": base64::engine::general_purpose::STANDARD.encode(&resp.body_bytes),
        }))
    }
}

/// 重复响应头合并为 `a, b`（与 rhai 包侧的 map 表现一致）。
#[cfg(feature = "http")]
fn dedup_headers(headers: &[(String, String)]) -> serde_json::Map<String, Value> {
    let mut out = serde_json::Map::new();
    for (k, v) in headers {
        out.entry(k.clone())
            .and_modify(|prev| {
                if let Value::String(s) = prev {
                    *s = format!("{s}, {v}");
                }
            })
            .or_insert_with(|| json!(v));
    }
    out
}

#[cfg(feature = "http")]
impl TaskRunner for HttpTaskRunner {
    fn run(&self, kind: &str, payload: &Value) -> Result<Value, Value> {
        match kind {
            // HTTP 错误信息是纯文本，包成 JSON string（结构化错误的兼容形态）
            HTTP_TASK_KIND => self.run_request(payload).map_err(Value::String),
            _ => Err(format!("未知任务类型 {kind:?}").into()),
        }
    }

    // 出站声明（roadmap §2.1 P1-3）："http" 是唯一的网络 kind，声明
    // payload 的 url——提交点据此统一执行 net 权限 + net_urls 校验
    // （原 host_api 特判删除后由这里提供同等行为）。
    fn net_decl(&self, kind: &str, payload: &Value) -> Option<String> {
        (kind == HTTP_TASK_KIND)
            .then_some(payload["url"].as_str())
            .flatten()
            .map(str::to_string)
    }

    fn supports(&self, kind: &str) -> bool {
        kind == HTTP_TASK_KIND
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::SandboxPolicy;
    #[cfg(feature = "http")]
    use crate::tasks::TaskCenter;
    use crate::tasks::TaskRunner;
    use serde_json::{Value, json};

    /// 本地裸 HTTP 服务器：每个连接回一段固定响应。
    #[cfg(feature = "http")]
    fn serve(response: &'static [u8]) -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = [0u8; 4096];
                let _ = std::io::Read::read(&mut stream, &mut buf);
                let _ = std::io::Write::write_all(&mut stream, response);
            }
        });
        port
    }

    #[cfg(feature = "http")]
    fn host_with(policy: SandboxPolicy) -> crate::host::PluginHost {
        let h = crate::host::PluginHost::new(policy, crate::policy::BreakerConfig::default());
        h.set_task_runner(std::sync::Arc::new(HttpTaskRunner::new(
            rhai_httpx::HttpxPolicy::default(),
        )));
        h
    }

    #[cfg(feature = "http")]
    #[test]
    fn runner_end_to_end() {
        let port = serve(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 3\r\nConnection: close\r\n\r\nhi!",
        );
        let runner = HttpTaskRunner::new(rhai_httpx::HttpxPolicy::default());
        assert!(runner.supports("http"));
        assert!(!runner.supports("http-get")); // 设计里只留一个 kind
        let v = runner
            .run(
                "http",
                &json!({ "method": "GET", "url": format!("http://127.0.0.1:{port}/x") }),
            )
            .unwrap();
        assert_eq!(v["status"], 200);
        assert_eq!(v["body"], "hi!");
        assert_eq!(v["headers"]["content-type"], "text/plain");
    }

    #[cfg(feature = "http")]
    #[test]
    fn runner_policy_blocks() {
        let runner = HttpTaskRunner::new(
            rhai_httpx::HttpxPolicy::default().with_allowed_hosts(["example.com"]),
        );
        let err = runner
            .run(
                "http",
                &json!({ "method": "GET", "url": "http://127.0.0.1:1/" }),
            )
            .unwrap_err();
        // Err 已升为 Value（结构化错误）：HTTP 错误信息是纯文本，落 JSON string
        let err = err.as_str().unwrap_or_default();
        assert!(err.contains("allowlist"), "{err}");
    }

    #[cfg(feature = "http")]
    #[test]
    fn task_flow_via_plugin_host() {
        let port = serve(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
        let h = host_with(SandboxPolicy::default());
        h.load_source(
            r#"
id = "net-demo"
name = "net-demo"
version = "0.1.0"
api_version = 1
permissions = ["tasks", "net", "storage"]
"#,
            r#"
fn start(url) {
    task_run("http", #{ method: "GET", url: url })
}
fn on_task_done(result) {
    if result.ok { storage_set("status", result.value.body); }
    else { storage_set("status", "ERR:" + result.error); }
}
"#,
        )
        .unwrap();

        let url = format!("http://127.0.0.1:{port}/api");
        let _tid = h
            .call_plugin_fn("net-demo", "start", &[json!(url)])
            .unwrap();

        for _ in 0..100 {
            if !h.poll_tasks().is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let store = h.storage_snapshot();
        assert_eq!(store[&("net-demo".into(), "status".into())], json!("ok"));
    }

    #[cfg(feature = "http")]
    #[test]
    fn net_task_kind_requires_net_permission() {
        let port = serve(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        // 只申请 tasks 不申请 net：task_run("http", …) 必须同步报错
        let h = host_with(SandboxPolicy::default());
        h.load_source(
            r#"
id = "no-net"
name = "no-net"
version = "0.1.0"
api_version = 1
permissions = ["tasks"]
"#,
            r#"
fn start(url) {
    task_run("http", #{ method: "GET", url: url })
}
"#,
        )
        .unwrap();
        let err = h
            .call_plugin_fn(
                "no-net",
                "start",
                &[json!(format!("http://127.0.0.1:{port}/"))],
            )
            .unwrap_err();
        assert!(err.to_string().contains("net"), "{err}");
    }

    #[test]
    fn url_pattern_validation_and_matching() {
        assert!(validate_url_pattern("https://api.github.com/repos/*").is_ok());
        assert!(validate_url_pattern("http://127.0.0.1:*").is_ok());
        assert!(validate_url_pattern("ftp://example.com").is_err());
        assert!(validate_url_pattern("api.github.com").is_err()); // 缺 scheme
        assert!(validate_url_pattern("http://").is_err()); // 空 host
        assert!(validate_url_pattern("http://user@example.com").is_err());

        let declared = vec![
            "https://api.github.com/repos/*".to_string(),
            "http://127.0.0.1:*/api/*".to_string(),
            "https://example.com".to_string(), // 不写 path = 任意路径
        ];
        let ok = [
            "https://api.github.com/repos/foo/releases",
            "http://127.0.0.1:53153/api/games",
            "https://example.com/anything?with=query",
        ];
        for u in ok {
            assert!(url_allowed(&declared, u).is_ok(), "{u} 应匹配");
        }
        let bad = [
            "http://api.github.com/repos/x",   // scheme 不符（声明只给了 https）
            "https://api.github.com/issues/1", // path 不符
            "https://evil.example.com/x",      // host 不符
            "ftp://example.com/file",          // scheme 越界
            "https://example.com.evil.io/x",   // 后缀伪装
        ];
        for u in bad {
            assert!(url_allowed(&declared, u).is_err(), "{u} 应被拒");
        }
        // 空声明 = 不在 URL 层限制
        assert!(url_allowed(&[], "https://anything.io/x").is_ok());
        // 非法 URL 在有声明时报错（不 panic）
        assert!(url_allowed(&declared, "not-a-url").is_err());
    }

    #[cfg(feature = "http")]
    #[test]
    fn declared_urls_enforced_at_submit() {
        let port = serve(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
        let h = host_with(SandboxPolicy::default());
        // 声明只覆盖 /api/* 路径
        h.load_source(
            &format!(
                r#"
id = "scoped"
name = "scoped"
version = "0.1.0"
api_version = 1
net_urls = ["http://127.0.0.1:{port}/api/*"]
permissions = ["tasks", "net", "storage"]
"#
            ),
            r#"
fn start(url) { task_run("http", #{ method: "GET", url: url }) }
fn on_task_done(result) { storage_set("status", if result.ok { result.value.body } else { "ERR" }); }
"#,
        )
        .unwrap();

        // 声明范围内：正常走通
        h.call_plugin_fn(
            "scoped",
            "start",
            &[json!(format!("http://127.0.0.1:{port}/api/games"))],
        )
        .unwrap();
        for _ in 0..100 {
            if !h.poll_tasks().is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let store = h.storage_snapshot();
        assert_eq!(store[&("scoped".into(), "status".into())], json!("ok"));

        // 声明范围外（宿主策略其实允许 127.0.0.1）：提交点同步拒绝，不发请求
        let err = h
            .call_plugin_fn(
                "scoped",
                "start",
                &[json!(format!("http://127.0.0.1:{port}/admin"))],
            )
            .unwrap_err();
        assert!(err.to_string().contains("net_urls"), "{err}");
    }

    /// TaskCenter 直接提交（绕过权限门控）也应能跑通：宿主自行
    /// set_task_runner 的场景。
    #[cfg(feature = "http")]
    #[test]
    fn task_center_smoke() {
        let tc = TaskCenter::new();
        tc.runner
            .write()
            .unwrap()
            .replace(std::sync::Arc::new(HttpTaskRunner::new(
                rhai_httpx::HttpxPolicy::default(),
            )));
        let port =
            serve(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        let id = tc
            .submit(
                "p",
                "http",
                json!({ "method": "GET", "url": format!("http://127.0.0.1:{port}/") }),
                "",
            )
            .unwrap();
        for _ in 0..100 {
            if !tc.drain().is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let _ = id;
    }

    // -----------------------------------------------------------------
    // net_decl 统一门（roadmap §2.1 P1-3）：定制 kind 与内置 "http"
    // 走同一道 net 权限 + net_urls 白名单。三个分支各一测。
    // -----------------------------------------------------------------

    /// 定制 runner："cdn-fetch" 经 net_decl 声明 payload url（网络任务），
    /// "local-copy" 返回 None（非网络任务）。
    struct MixedRunner;
    impl TaskRunner for MixedRunner {
        fn run(&self, kind: &str, _payload: &Value) -> Result<Value, Value> {
            Ok(json!({ "kind": kind }))
        }
        fn supports(&self, kind: &str) -> bool {
            matches!(kind, "cdn-fetch" | "local-copy")
        }
        fn net_decl(&self, kind: &str, payload: &Value) -> Option<String> {
            match kind {
                "cdn-fetch" => payload["url"].as_str().map(str::to_string),
                _ => None,
            }
        }
    }

    fn host_with_mixed() -> crate::host::PluginHost {
        let h = crate::host::PluginHost::new(
            SandboxPolicy::default(),
            crate::policy::BreakerConfig::default(),
        );
        // 精确注册（roadmap §4.4 注册表路径），不走兜底
        h.add_task_runner("cdn-fetch", std::sync::Arc::new(MixedRunner));
        h.add_task_runner("local-copy", std::sync::Arc::new(MixedRunner));
        h
    }

    /// 分支一：定制 kind 带 net_decl 但没申请 net 权限 → 提交点同步拒绝。
    #[test]
    fn custom_net_kind_requires_net_permission() {
        let h = host_with_mixed();
        h.load_source(
            r#"
id = "no-net"
name = "no-net"
version = "0.1.0"
api_version = 1
permissions = ["tasks", "storage", "commands"]
"#,
            r#"
fn plugin_init() { register_command("go", "do_go"); }
fn do_go() { let id = task_run("cdn-fetch", #{ url: "https://cdn.example.com/a.png" }); storage_set("submitted", true); id; }
fn on_task_done(res) { storage_set("got", res.ok); }
"#,
        )
        .unwrap();
        let err = h.call_command("go", &[]).unwrap_err();
        assert!(err.to_string().contains("net"), "{err}");
        // 报错即不发任务：storage_set 是 task_run 之后的语句，未执行
        assert!(
            !h.storage_snapshot()
                .contains_key(&("no-net".into(), "submitted".into()))
        );
    }

    /// 分支二：有 net 权限但 URL 不在 net_urls 白名单 → 提交点拒绝。
    #[test]
    fn custom_net_kind_url_must_match_declared() {
        let h = host_with_mixed();
        h.load_source(
            r#"
id = "scoped"
name = "scoped"
version = "0.1.0"
api_version = 1
net_urls = ["https://cdn.example.com/*"]
permissions = ["tasks", "net", "storage", "commands"]
"#,
            r#"
fn plugin_init() { register_command("go", "do_go"); }
fn do_go() { task_run("cdn-fetch", #{ url: "https://evil.example.net/a.png" }); }
fn on_task_done(res) { storage_set("got", res.ok); }
"#,
        )
        .unwrap();
        let err = h.call_command("go", &[]).unwrap_err();
        assert!(err.to_string().contains("net_urls"), "{err}");
    }

    /// 分支三：net_decl 返回 None 的 kind 不受 net 门约束（无 net 权限
    /// 也照常发任务、结果正常回投）。
    #[test]
    fn non_net_kind_unrestricted() {
        let h = host_with_mixed();
        h.load_source(
            r#"
id = "local"
name = "local"
version = "0.1.0"
api_version = 1
permissions = ["tasks", "storage", "commands"]
"#,
            r#"
fn plugin_init() { register_command("go", "do_go"); }
fn do_go() { task_run("local-copy", #{ from: "a", to: "b" }); }
fn on_task_done(res) { storage_set("got_kind", res.value.kind); }
"#,
        )
        .unwrap();
        h.call_command("go", &[]).unwrap();
        for _ in 0..100 {
            if !h.poll_tasks().is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(
            h.storage_snapshot()[&("local".into(), "got_kind".into())],
            json!("local-copy")
        );
    }

    /// HttpTaskRunner::net_decl：http kind 声明 payload url，其他 kind None。
    #[cfg(feature = "http")]
    #[test]
    fn http_runner_net_decl() {
        let runner = HttpTaskRunner::new(rhai_httpx::HttpxPolicy::default());
        assert_eq!(
            runner.net_decl("http", &json!({ "url": "https://x.test/a" })),
            Some("https://x.test/a".to_string())
        );
        assert_eq!(runner.net_decl("http", &json!({})), None);
        assert_eq!(
            runner.net_decl("other", &json!({ "url": "https://x.test" })),
            None
        );
    }
}
