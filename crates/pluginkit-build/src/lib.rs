//! pluginkit 的插件工具：作者侧的脚手架、体检、编译和打包，安装侧的
//! 落盘、列出和试运行。宿主可以直接调这里的函数拿结构化结果；同名的
//! 命令行工具 `pluginkit-build` 只是它们加上参数解析和打印。
//!
//! 命令行子命令与库函数的对应：
//!
//! | 子命令 | 库函数 |
//! | --- | --- |
//! | `new` | [`new_plugin`] |
//! | `check` | [`check`] |
//! | `grain` | [`compile_grain`] |
//! | `keygen` | [`keygen`] |
//! | `sign` | [`pluginkit::sign::sign_dir`] |
//! | `pack` | [`pack_dir`] |
//! | `install` | [`install`] |
//! | `list` | [`list_installed`] |
//! | `run` | [`run`] |
//!
//! 出错一律是 `Result<_, String>`，错误文字就是命令行打印给作者看的那句。
//!
//! # 示例
//!
//! 在宿主自己的插件管理界面里跑一遍加载前体检：
//!
//! ```
//! use pluginkit_build::{CheckLevel, CheckOptions, check};
//!
//! let report = check("my-plugin".as_ref(), CheckOptions::default());
//! for item in &report.items {
//!     println!("{item}");
//! }
//! if report.has_errors() {
//!     println!("{}", report.summary());
//! }
//! ```

mod check;
mod grain;
mod manage;
mod scaffold;

use std::path::Path;

use pluginkit::pack::PackResult;
use pluginkit::sign;

pub use check::{CheckItem, CheckLevel, CheckOptions, CheckReport, check};
pub use grain::{GrainArtifact, compile_grain};
pub use manage::{
    Call, InstallOutcome, InstallRequest, InstalledPlugin, RunOutcome, install, list_installed,
    permissions_of, run,
};
pub use scaffold::{Scaffold, ScaffoldOptions, new_plugin};

/// keygen 生成的一对密钥（hex）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyPair {
    /// 签发密钥（seed），保密。
    pub seed_hex: String,
    /// 公钥，写进宿主的 `trusted_signing_keys`。
    pub public_key_hex: String,
}

/// 生成一对 ed25519 签发密钥。
pub fn keygen() -> KeyPair {
    let mut csprng = getrandom::rand_core::UnwrapErr(getrandom::SysRng);
    let sk = ed25519_dalek::SigningKey::generate(&mut csprng);
    KeyPair {
        seed_hex: sign::to_hex(&sk.to_bytes()),
        public_key_hex: sign::to_hex(&sk.verifying_key().to_bytes()),
    }
}

/// 把源码插件目录打成带签名的 grain 分发 zip（不含源码）。`out` 为 None
/// 时写到 `<插件目录>/dist/<id>-<version>-grain.zip`；`seed` 为 None 时不签名。
pub fn pack_dir(
    src: &Path,
    out: Option<&Path>,
    seed: Option<&[u8; 32]>,
) -> Result<PackResult, String> {
    let key_hex = seed.map(|seed| sign::to_hex(seed));
    let out = match out {
        Some(out) => out.to_path_buf(),
        None => {
            let (_, manifest) = pluginkit::manifest::read_dir_manifest(src)
                .map_err(|e| format!("读清单失败: {e}"))?;
            src.join("dist")
                .join(format!("{}-{}-grain.zip", manifest.id, manifest.version))
        }
    };
    pluginkit::pack::pack_grain_zip(src, &out, key_hex.as_deref()).map_err(|e| e.to_string())
}
