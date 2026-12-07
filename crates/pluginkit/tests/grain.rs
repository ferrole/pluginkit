//! grain 字节码分发模式端到端：源码 → 字节码 → load_dir → 调用，超时/熔断/
//! 验签护栏在 VM 路径下必须与 source 模式等效。

use std::io::Read as _;
use std::path::Path;
use std::time::Duration;

use pluginkit::plugin::build_probe_engine;
use pluginkit::sign::{self, SignatureStatus};
use pluginkit::{BreakerConfig, PluginError, PluginHost, PluginManifest, SandboxPolicy};
use rhai::grain::Compiler;

const DEMO_SCRIPT: &str = r#"
fn plugin_init() { register_command("demo", "demo_run"); }
fn demo_run(n) {
    let total = 0;
    for i in 0..n { total += i; }
    let doubled = [];
    for x in [1, 2, 3] { doubled.push(x * 2); }
    #{
        total: total,
        doubled: doubled,
        greeting: `hi ${"grain"}`,
        nested: #{ a: [1, #{ b: true }] },
    }
}
fn optional_hook() { 42 }
"#;

/// manifest，distribution 可选（缺省 source）。
fn manifest(distribution: &str) -> String {
    let dist = if distribution.is_empty() {
        String::new()
    } else {
        format!("distribution = \"{distribution}\"\n")
    };
    format!(
        r#"id = "demo"
name = "Demo"
version = "0.1.0"
api_version = 1
permissions = ["commands"]
{dist}"#
    )
}

/// 与 pluginkit-build 工具同一套逻辑：源码 → .rgrn + 函数表 sidecar。
/// 返回（artifact 路径, fns 路径）。
fn compile_to_grain(
    dir: &Path,
    entry: &str,
    script: &str,
) -> (std::path::PathBuf, std::path::PathBuf) {
    let engine = build_probe_engine(&SandboxPolicy::default());
    let ast = engine.compile(script).expect("源码编译失败");
    let program = Compiler::new().compile(&ast);
    assert_eq!(
        program.residual_count(),
        0,
        "测试脚本必须全量降级（first_unsupported: {:?}）",
        program.first_unsupported()
    );
    let bytes = program.write().expect("写出字节码失败");
    let artifact = dir.join(format!("{entry}.rgrn"));
    std::fs::write(&artifact, &bytes).unwrap();
    let fns: Vec<sign::FnEntry> = ast
        .iter_functions()
        .map(|f| sign::FnEntry {
            name: f.name.to_string(),
            argc: f.params.len(),
        })
        .collect();
    let fns_path = dir.join(format!("{entry}.fns.json"));
    std::fs::write(&fns_path, serde_json::to_vec_pretty(&fns).unwrap()).unwrap();
    (artifact, fns_path)
}

/// 落一个完整可加载的 grain 插件目录，返回目录路径。
fn make_grain_plugin(dir: &Path) -> std::path::PathBuf {
    let plugin_dir = dir.join("demo");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    std::fs::write(plugin_dir.join("plugin.toml"), manifest("grain")).unwrap();
    compile_to_grain(&plugin_dir, "main.rhai", DEMO_SCRIPT);
    plugin_dir
}

#[test]
fn grain_roundtrip_call_and_has_fn() {
    let tmp = tempfile::tempdir().unwrap();
    let plugin_dir = make_grain_plugin(tmp.path());

    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    let id = host.load_dir(&plugin_dir).expect("grain 插件加载失败");
    assert_eq!(id, "demo");

    // 命令分发、数据结构、字符串插值经 VM 后语义正确
    let v = host.call_command("demo", &[serde_json::json!(10)]).unwrap();
    assert_eq!(v["total"], serde_json::json!(45));
    assert_eq!(v["doubled"], serde_json::json!([2, 4, 6]));
    assert_eq!(v["greeting"], serde_json::json!("hi grain"));
    assert_eq!(v["nested"], serde_json::json!({ "a": [1, { "b": true }] }));

    // has_fn：函数表 sidecar 生效（可选回调存在与否可查）
    assert_eq!(host.plugin_has_fn("demo", "optional_hook"), Some(true));
    assert_eq!(host.plugin_has_fn("demo", "no_such_fn"), Some(false));
}

/// grain 模式没有 AST：登记类宿主函数按 sidecar 函数表校验 handler。
#[test]
fn grain_registration_checks_the_sidecar_fn_table() {
    let tmp = tempfile::tempdir().unwrap();
    let plugin_dir = tmp.path().join("demo");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    std::fs::write(plugin_dir.join("plugin.toml"), manifest("grain")).unwrap();
    compile_to_grain(
        &plugin_dir,
        "main.rhai",
        r#"fn plugin_init() { register_command("demo", "demo_runn"); }
           fn demo_run() { 1; }"#,
    );
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    let err = host
        .load_dir(&plugin_dir)
        .expect_err("handler 不存在应加载失败");
    assert!(err.to_string().contains(r#""demo_runn" 不存在"#), "{err}");
}

#[test]
fn grain_fn_ptr_to_native_hof_reports_clear_error() {
    // 已知边界（rhai `Vm::call_fn` 不安装 FN_PTR wrapper）：闭包传给原生
    // 高阶函数时运行期报 Function not found，错误里带 grain 专属提示。
    let tmp = tempfile::tempdir().unwrap();
    let plugin_dir = tmp.path().join("hof");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    std::fs::write(
        plugin_dir.join("plugin.toml"),
        manifest("grain").replace("id = \"demo\"", "id = \"hof\""),
    )
    .unwrap();
    compile_to_grain(
        &plugin_dir,
        "main.rhai",
        r#"
fn plugin_init() { register_command("hof", "hof_run"); }
fn hof_run() { map([1, 2, 3], |x| x * 2) }
"#,
    );

    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    host.load_dir(&plugin_dir).unwrap();
    let err = host
        .call_command("hof", &[])
        .expect_err("FN_PTR 逃逸必须报错");
    let msg = err.to_string();
    assert!(msg.contains("anon$"), "应报闭包函数缺失: {msg}");
    assert!(msg.contains("for 循环"), "应带 grain 改写提示: {msg}");
}

#[test]
fn grain_source_mode_default_backcompat() {
    // 老 manifest 无 distribution 字段 = source，行为不变
    let tmp = tempfile::tempdir().unwrap();
    let plugin_dir = tmp.path().join("src-plugin");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    std::fs::write(plugin_dir.join("plugin.toml"), manifest("")).unwrap();
    std::fs::write(plugin_dir.join("main.rhai"), DEMO_SCRIPT).unwrap();

    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    host.load_dir(&plugin_dir).unwrap();
    let v = host.call_command("demo", &[serde_json::json!(5)]).unwrap();
    assert_eq!(v["total"], serde_json::json!(10));
}

#[test]
fn grain_timeout_and_limits_still_enforced() {
    let tmp = tempfile::tempdir().unwrap();
    let plugin_dir = tmp.path().join("spin");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    std::fs::write(
        plugin_dir.join("plugin.toml"),
        manifest("grain").replace("id = \"demo\"", "id = \"spin\""),
    )
    .unwrap();
    compile_to_grain(
        &plugin_dir,
        "main.rhai",
        r#"
fn plugin_init() { register_command("spin", "spin_run"); }
fn spin_run() {
    let x = 0;
    loop { x += 1; }
    x
}
"#,
    );

    let policy = SandboxPolicy {
        call_timeout: Some(Duration::from_millis(150)),
        ..SandboxPolicy::default()
    };
    let host = PluginHost::new(policy, BreakerConfig::default());
    host.load_dir(&plugin_dir).unwrap();
    let err = host
        .call_command("spin", &[])
        .expect_err("死循环必须被时间片拦住");
    assert!(
        matches!(err, PluginError::Timeout { .. } | PluginError::Limit { .. }),
        "应报超时/限额，实际: {err:?}"
    );
}

#[test]
fn grain_corrupt_artifact_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let plugin_dir = make_grain_plugin(tmp.path());
    let artifact = plugin_dir.join("main.rhai.rgrn");
    let mut bytes = std::fs::read(&artifact).unwrap();
    // 篡改头部（magic/version 段）：加载期必须立即拒绝，不能等到运行期
    bytes[6] ^= 0xFF;
    std::fs::write(&artifact, &bytes).unwrap();

    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    let err = host.load_dir(&plugin_dir).expect_err("损坏产物必须被拒");
    assert!(
        err.to_string().contains("grain"),
        "错误应指明产物问题: {err}"
    );
}

#[test]
fn grain_reload_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let plugin_dir = make_grain_plugin(tmp.path());
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    host.load_dir(&plugin_dir).unwrap();
    let err = host
        .reload_script("demo", "fn plugin_init() {}")
        .expect_err("grain 插件不支持热重载");
    assert!(err.to_string().contains("热重载"), "{err}");
    // 旧插件保持可用
    assert!(host.call_command("demo", &[serde_json::json!(3)]).is_ok());
}

#[test]
fn grain_missing_fn_table_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let plugin_dir = make_grain_plugin(tmp.path());
    std::fs::remove_file(plugin_dir.join("main.rhai.fns.json")).unwrap();
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    let err = host.load_dir(&plugin_dir).expect_err("缺函数表必须被拒");
    assert!(err.to_string().contains("函数表"), "{err}");
}

// ---------------------------------------------------------------------------
// ed25519 验签
// ---------------------------------------------------------------------------

fn key_pair() -> (ed25519_dalek::SigningKey, String) {
    let mut csprng = getrandom::rand_core::UnwrapErr(getrandom::SysRng);
    let sk = ed25519_dalek::SigningKey::generate(&mut csprng);
    (sk.clone(), sign::to_hex(&sk.verifying_key().to_bytes()))
}

#[test]
fn signature_roundtrip_and_tamper_rejection() {
    let (sk, pubkey_hex) = key_pair();
    let tmp = tempfile::tempdir().unwrap();
    let plugin_dir = make_grain_plugin(tmp.path());

    // 签名 → 验过
    let payload = sign::signing_payload(&plugin_dir).unwrap();
    let sig = ed25519_dalek::Signer::sign(&sk, &payload);
    std::fs::write(
        plugin_dir.join(sign::SIG_FILE),
        sign::to_hex(&sig.to_bytes()),
    )
    .unwrap();
    assert_eq!(
        sign::verify_dir(&plugin_dir, std::slice::from_ref(&pubkey_hex)),
        SignatureStatus::Valid
    );

    // 篡改字节码一个字节 → 验签失败
    let artifact = plugin_dir.join("main.rhai.rgrn");
    let mut bytes = std::fs::read(&artifact).unwrap();
    bytes[10] ^= 0x01;
    std::fs::write(&artifact, &bytes).unwrap();
    assert!(matches!(
        sign::verify_dir(&plugin_dir, &[pubkey_hex]),
        SignatureStatus::Invalid(_)
    ));
}

#[test]
fn require_signed_policy_gates_load() {
    let (sk, pubkey_hex) = key_pair();
    let tmp = tempfile::tempdir().unwrap();

    // 无签名：require_signed 开启时拒绝
    let unsigned = make_grain_plugin(&tmp.path().join("a"));
    let policy = SandboxPolicy {
        require_signed: true,
        trusted_signing_keys: vec![pubkey_hex.clone()],
        ..SandboxPolicy::default()
    };
    let host = PluginHost::new(policy, BreakerConfig::default());
    let err = host.load_dir(&unsigned).expect_err("未签名必须被拒");
    assert!(err.to_string().contains("签名"), "{err}");

    // 签名后放行；改 manifest 再装 → 验签失败
    let signed_dir = tmp.path().join("b");
    std::fs::rename(unsigned, &signed_dir).unwrap();
    let payload = sign::signing_payload(&signed_dir).unwrap();
    let sig = ed25519_dalek::Signer::sign(&sk, &payload);
    std::fs::write(
        signed_dir.join(sign::SIG_FILE),
        sign::to_hex(&sig.to_bytes()),
    )
    .unwrap();
    host.load_dir(&signed_dir).expect("已签名应放行");

    std::fs::write(
        signed_dir.join("plugin.toml"),
        manifest("grain").replace("version = \"0.1.0\"", "version = \"0.9.9\""),
    )
    .unwrap();
    let err = host
        .load_dir(&signed_dir)
        .err()
        .or_else(|| host.call_command("demo", &[]).err())
        .expect("篡改 manifest 后不得静默通过");
    assert!(
        err.to_string().contains("签名") || err.to_string().contains("签名"),
        "{err}"
    );
}

#[test]
fn pack_sign_install_load_full_pipeline() {
    // 作者侧 → 分发 → 安装全链路：源码目录 pack（签名）→ zip →
    // 宿主 install_zip（require_signed + 可信公钥）→ 加载即用。
    let (sk, pubkey_hex) = key_pair();

    // 源码目录（无 distribution 字段，pack 负责注入）
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("plugin.toml"), manifest("")).unwrap();
    std::fs::write(src.join("main.rhai"), DEMO_SCRIPT).unwrap();
    let seed_hex = sign::to_hex(&sk.to_bytes());

    let out_zip = tmp.path().join("bbs-like-grain.zip");
    let packed =
        pluginkit::pack::pack_grain_zip(&src, &out_zip, Some(&seed_hex)).expect("打包失败");
    // 源码不进包；签名与函数表进包
    let names: Vec<_> = packed.files.iter().map(|(n, _)| n.as_str()).collect();
    assert!(!names.contains(&"main.rhai"), "源码不得进分发包: {names:?}");
    assert!(names.contains(&"main.rhai.rgrn"));
    assert!(names.contains(&"main.rhai.fns.json"));
    assert!(names.contains(&pluginkit::sign::SIG_FILE));
    assert_eq!(packed.pubkey_hex.as_deref(), Some(pubkey_hex.as_str()));

    // zip 里应是注入了 distribution = "grain" 的 manifest
    {
        let file = std::fs::File::open(&out_zip).unwrap();
        let mut archive = zip::ZipArchive::new(file).unwrap();
        let mut toml_src = String::new();
        archive
            .by_name("plugin.toml")
            .unwrap()
            .read_to_string(&mut toml_src)
            .unwrap();
        assert!(toml_src.contains("distribution = \"grain\""), "{toml_src}");
    }

    // 宿主：require_signed + 可信公钥 → install_zip → 加载即用
    let plugins_root = tmp.path().join("plugins");
    let policy = SandboxPolicy {
        require_signed: true,
        trusted_signing_keys: vec![pubkey_hex],
        ..SandboxPolicy::default()
    };
    let host = PluginHost::new(policy, BreakerConfig::default());
    let id = host
        .install_zip(&out_zip, &plugins_root)
        .expect("带签名的 grain zip 必须安装成功");
    assert_eq!(id, "demo");
    let v = host.call_command("demo", &[serde_json::json!(4)]).unwrap();
    assert_eq!(v["total"], serde_json::json!(6));
    assert_eq!(v["doubled"], serde_json::json!([2, 4, 6]));
}

#[test]
fn pack_unsigned_rejected_when_require_signed() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("plugin.toml"), manifest("")).unwrap();
    std::fs::write(src.join("main.rhai"), DEMO_SCRIPT).unwrap();
    let out_zip = tmp.path().join("unsigned-grain.zip");
    pluginkit::pack::pack_grain_zip(&src, &out_zip, None).expect("未签名打包应成功");

    let plugins_root = tmp.path().join("plugins");
    let policy = SandboxPolicy {
        require_signed: true,
        trusted_signing_keys: vec![],
        ..SandboxPolicy::default()
    };
    let host = PluginHost::new(policy, BreakerConfig::default());
    let err = host
        .install_zip(&out_zip, &plugins_root)
        .expect_err("未签名包在 require_signed 下必须被拒");
    assert!(err.to_string().contains("签名"), "{err}");
}

// ---------------------------------------------------------------------------
// E2E：真实 bbs-browser 插件 grain 产物的保存全链路
// （回归 2026-11-22 bug：export_cart 漏清 stage → busy 恒真、按钮全禁用）
// ---------------------------------------------------------------------------

/// 1x1 透明 PNG（is_png_b64 只校验签名头）。
const TINY_PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

/// 同步返回 200 + PNG 的假 http 任务（不真出网）。
struct FakeHttp;
impl pluginkit::TaskRunner for FakeHttp {
    fn run(
        &self,
        kind: &str,
        _payload: &serde_json::Value,
    ) -> Result<serde_json::Value, serde_json::Value> {
        assert_eq!(kind, "http");
        Ok(serde_json::json!({
            "ok": true, "status": 200, "headers": {},
            "body": "", "body_b64": TINY_PNG_B64,
        }))
    }
}

fn storage_value(host: &PluginHost, plugin_id: &str, key: &str) -> serde_json::Value {
    host.plugin_storage(plugin_id)
        .into_iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v)
        .unwrap_or(serde_json::Value::Null)
}

#[test]
fn bbs_grain_save_flow_stage_reset_e2e() {
    use std::sync::{Arc, Mutex};

    // 冻结的真实插件样本：参考宿主 anyemu 内置插件 bbs-browser 的快照
    //（2026-11-29）。脚本够大够真，走一遍 grain 打包 → 装载 → 执行的全程。
    let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bbs-browser");
    let manifest_src = std::fs::read_to_string(src_dir.join("plugin.toml")).unwrap();
    let manifest = PluginManifest::parse(&manifest_src).unwrap();
    let script = std::fs::read_to_string(src_dir.join(&manifest.entry)).unwrap();

    // 与 pluginkit-build 同逻辑：真实脚本 → grain 产物 + 函数表
    let tmp = tempfile::tempdir().unwrap();
    let plugin_dir = tmp.path().join("bbs-browser");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    std::fs::write(
        plugin_dir.join("plugin.toml"),
        format!("{manifest_src}\ndistribution = \"grain\"\n"),
    )
    .unwrap();
    compile_to_grain(&plugin_dir, &manifest.entry, &script);

    // 宿主：stub 缓存与库导出（不真出网、不写真实游戏库）
    let cache_dir = tempfile::tempdir().unwrap();
    let saved: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    struct NoopUi;
    impl pluginkit::UiDelegate for NoopUi {
        fn open_modal(&self, _: &str, _: &str) {}
        fn toast(&self, _: &str, _: &str, _: &str) {}
        fn close_modal(&self, _: &str, _: &str) {}
    }
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    host.set_ui_delegate(Arc::new(NoopUi));
    host.set_task_runner(Arc::new(FakeHttp));
    let cache_root = cache_dir.path().to_path_buf();
    host.set_host_handler(
        "cache_path",
        "storage",
        Arc::new(|_pid, _p| {
            Ok(serde_json::Value::Null) // 缓存未命中 → 走下载
        }),
    );
    host.set_host_handler(
        "cache_put",
        "storage",
        Arc::new(move |pid, p| {
            let name = p.get("name").and_then(|v| v.as_str()).unwrap_or("x.bin");
            let path = cache_root.join(format!("{pid}-{name}"));
            std::fs::write(&path, b"png").map_err(|e| e.to_string())?;
            Ok(serde_json::json!({ "path": path.to_string_lossy() }))
        }),
    );
    let saved2 = saved.clone();
    host.set_host_handler(
        "save_to_library",
        "library",
        Arc::new(move |_pid, p| {
            let name = p
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            saved2.lock().unwrap().push(name.clone());
            Ok(serde_json::json!({ "name": name, "path": "/tmp/fake-library" }))
        }),
    );

    // 预置列表数据（restore_storage 是整表替换，须在加载前注入）
    let mut storage = std::collections::HashMap::new();
    storage.insert(
        ("bbs-browser".to_string(), "entries".to_string()),
        serde_json::json!([
            { "lid": "testca-1", "title": "测试 cart", "tid": 42,
              "author": "t", "date": "", "size_bytes": 1,
              "thumb_path": "", "thumb_url": "" }
        ]),
    );
    host.restore_storage(storage);

    let id = host.load_dir(&plugin_dir).expect("真实插件 grain 加载失败");
    assert_eq!(id, "bbs-browser");

    // 点 💾（按钮最终落到 save_cart(i)）：未缓存 → 记录 cart 随行上下文
    // 并提交下载任务（旧断言 stage=="cart" 随 stage 状态机一起删除——
    // busy 守卫已收敛为 task_pending()>0，见 main.rhai 头注）
    host.call_plugin_fn("bbs-browser", "save_cart", &[serde_json::json!(0)])
        .unwrap();
    assert_eq!(
        storage_value(&host, "bbs-browser", "pending_lid"),
        serde_json::json!("testca-1"),
        "下载进行中应记录 pending_lid"
    );
    assert!(
        storage_value(&host, "bbs-browser", "status")
            .as_str()
            .unwrap()
            .contains("下载"),
        "status 应报告下载进行中"
    );

    // 下载完成回投（poll_tasks → on_task_done → export_cart）。任务在
    // 后台线程执行，带 2s 超时轮询，避免竞态假失败。
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let outcomes = loop {
        let o = host.poll_tasks();
        if !o.is_empty() {
            break o;
        }
        assert!(std::time::Instant::now() < deadline, "任务结果 2s 内未回投");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(outcomes.len(), 1, "应恰好消费一个任务结果");
    assert!(outcomes[0].ok, "任务不应失败: {:?}", outcomes[0].value);
    // tag 分派：cart-save 任务走保存链
    assert_eq!(outcomes[0].tag, "cart-save");

    // 回投即出 pending 计数（旧 bug「忘清 stage 按钮恒禁用」在
    // task_pending 语义下结构性消失），导出已发生
    assert!(
        storage_value(&host, "bbs-browser", "status")
            .as_str()
            .unwrap()
            .contains("已保存到游戏库"),
        "status 应报告保存成功"
    );
    assert_eq!(*saved.lock().unwrap(), vec!["testca-1.p8.png".to_string()]);

    assert!(
        !host
            .last_error_of("bbs-browser")
            .is_some_and(|e| e.contains("stage")),
        "不应有 stage 相关运行错误: {:?}",
        host.last_error_of("bbs-browser")
    );
}
