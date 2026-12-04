//! grain 编译：源码 → 字节码 + 函数表 sidecar。

use std::path::{Path, PathBuf};

use pluginkit::SandboxPolicy;
use pluginkit::plugin::build_probe_engine;
use pluginkit::sign;
use rhai::grain::Compiler;

/// `compile_grain` 写出的产物。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrainArtifact {
    /// 编译所依据的清单（`plugin.toml` 或 `plugin.kdl`）。
    pub manifest_path: PathBuf,
    /// 入口脚本名（清单里的 `entry`）。
    pub entry: String,
    /// 字节码 `<entry>.rgrn`。
    pub artifact_path: PathBuf,
    /// 函数表 `<entry>.fns.json`。
    pub fn_table_path: PathBuf,
    /// 字节码的字节数。
    pub bytes: usize,
    /// 函数表里的函数个数。
    pub fn_count: usize,
}

/// 把插件目录的入口源码编译成 grain 字节码（`<entry>.rgrn`），并生成宿主
/// `has_fn` 用的函数表 sidecar（`<entry>.fns.json`）。编译限额与宿主正式
/// 引擎一致。
pub fn compile_grain(dir: &Path) -> Result<GrainArtifact, String> {
    let (manifest_path, manifest) =
        pluginkit::manifest::read_dir_manifest(dir).map_err(|e| e.to_string())?;
    let script_path = dir.join(&manifest.entry);
    let script =
        std::fs::read_to_string(&script_path).map_err(|e| format!("读入口脚本失败: {e}"))?;

    // 与宿主正式引擎同限额编译（预检语义：初载通过、宿主拒绝不该发生）
    let engine = build_probe_engine(&SandboxPolicy::default());
    let ast = engine
        .compile(&script)
        .map_err(|e| format!("源码编译失败: {e}"))?;

    let program = Compiler::new().compile(&ast);
    let residual = program.residual_count();
    if residual > 0 {
        let unsupported = program
            .first_unsupported()
            .map_or_else(String::new, |(what, pos)| {
                format!("首个不支持构造: {what} {pos}")
            });
        return Err(format!(
            "有 {residual} 个 AST 节点无法降级为字节码（write 会拒绝）。{unsupported}"
        ));
    }
    let bytes = program
        .write()
        .map_err(|e| format!("写出字节码失败: {e}"))?;

    let artifact_path = dir.join(format!("{}.rgrn", manifest.entry));
    std::fs::write(&artifact_path, &bytes)
        .map_err(|e| format!("写 {artifact_path:?} 失败: {e}"))?;

    // 函数表 sidecar：宿主 grain 模式的 has_fn 数据源（Program 不公开
    // 函数枚举 API，编译期有 AST，在这里固化；可伪造但无害——完整性由签名管）。
    let fns: Vec<sign::FnEntry> = ast
        .iter_functions()
        .map(|f| sign::FnEntry {
            name: f.name.to_string(),
            argc: f.params.len(),
        })
        .collect();
    let fn_count = fns.len();
    let fn_table_path = dir.join(format!("{}.fns.json", manifest.entry));
    std::fs::write(&fn_table_path, serde_json::to_vec_pretty(&fns).unwrap())
        .map_err(|e| format!("写 {fn_table_path:?} 失败: {e}"))?;

    Ok(GrainArtifact {
        manifest_path,
        entry: manifest.entry,
        artifact_path,
        fn_table_path,
        bytes: bytes.len(),
        fn_count,
    })
}
