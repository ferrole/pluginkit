//! 描述树 `image` 节点的路径校验：插件只能显示自己文件沙箱里的文件，
//! 外加宿主用 `set_image_roots` 放行的目录。

use std::path::{Path, PathBuf};

use pluginkit::{BreakerConfig, PluginHost, SandboxPolicy};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pluginkit-image-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn touch(path: &Path) -> PathBuf {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, b"png").unwrap();
    path.to_path_buf()
}

fn host_with_files() -> PluginHost {
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    host.load_source(
        "id = \"p\"\nname = \"p\"\npermissions = [\"files\"]\n",
        "fn plugin_init() {}",
    )
    .unwrap();
    host
}

#[test]
fn relative_names_resolve_inside_the_plugin_sandbox() {
    let tmp = temp_dir("relative");
    let own = touch(&tmp.join("files/p/cover.png"));
    touch(&tmp.join("files/q/cover.png"));
    let host = host_with_files();

    // 没设文件沙箱：相对路径无处可解析
    assert_eq!(host.resolve_image("p", "cover.png"), None);

    host.set_files_root(Some(tmp.join("files")));
    assert_eq!(host.resolve_image("p", "cover.png"), Some(own.canonicalize().unwrap()));
    // 同名文件在别的插件沙箱里：读不到
    assert_eq!(host.resolve_image("p", "../q/cover.png"), None);
    assert_eq!(host.resolve_image("p", "sub/cover.png"), None);
    // 沙箱里没有这个文件
    assert_eq!(host.resolve_image("p", "missing.png"), None);

    // 放行结果有缓存，换沙箱根之后作废
    assert_eq!(host.resolve_image("p", "cover.png"), Some(own.canonicalize().unwrap()));
    host.set_files_root(None);
    assert_eq!(host.resolve_image("p", "cover.png"), None);
}

#[test]
fn absolute_paths_need_the_sandbox_or_a_granted_root() {
    let tmp = temp_dir("absolute");
    let own = touch(&tmp.join("files/p/cover.png")).canonicalize().unwrap();
    let cover = touch(&tmp.join("covers/a/cover.png")).canonicalize().unwrap();
    let secret = touch(&tmp.join("secret.png")).canonicalize().unwrap();
    let host = host_with_files();
    host.set_files_root(Some(tmp.join("files")));

    assert_eq!(host.resolve_image("p", &own.to_string_lossy()), Some(own.clone()));
    assert_eq!(host.resolve_image("p", &cover.to_string_lossy()), None);
    assert_eq!(host.resolve_image("p", &secret.to_string_lossy()), None);

    host.set_image_roots(vec![tmp.join("covers")]);
    assert_eq!(host.resolve_image("p", &cover.to_string_lossy()), Some(cover.clone()));
    assert_eq!(host.resolve_image("p", &secret.to_string_lossy()), None);

    // 收回放行立即生效
    host.set_image_roots(Vec::new());
    assert_eq!(host.resolve_image("p", &cover.to_string_lossy()), None);
}

#[test]
fn symlinks_are_judged_by_their_target() {
    let tmp = temp_dir("symlink");
    let own_dir = tmp.join("files/p");
    std::fs::create_dir_all(&own_dir).unwrap();
    let secret = touch(&tmp.join("secret.png"));
    #[cfg(unix)]
    std::os::unix::fs::symlink(&secret, own_dir.join("cover.png")).unwrap();
    let host = host_with_files();
    host.set_files_root(Some(tmp.join("files")));

    // 沙箱里的链接指向沙箱外：按真实位置判，不给显示
    assert_eq!(host.resolve_image("p", "cover.png"), None);
    assert_eq!(host.resolve_image("p", &secret.to_string_lossy()), None);
}

#[test]
fn effective_permissions_follow_grants() {
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    host.load_source(
        "id = \"p\"\nname = \"p\"\npermissions = [\"files\", \"storage\"]\n",
        "fn plugin_init() {}",
    )
    .unwrap();
    let set = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<std::collections::HashSet<_>>();
    assert_eq!(host.plugin_permissions("p"), Some(set(&["files", "storage"])));
    host.set_plugin_grants("p", Some(set(&["storage"]))).unwrap();
    assert_eq!(host.plugin_permissions("p"), Some(set(&["storage"])));
    assert_eq!(host.plugin_permissions("nope"), None);
}
