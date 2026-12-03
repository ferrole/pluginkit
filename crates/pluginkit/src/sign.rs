//! 插件目录 ed25519 签名（安装包与本地插件目录的完整性来源）。
//!
//! 脚本与字节码都是裸数据，改一个字节等于改一行代码且无人可见——
//! 没有签名等于裸奔。签名覆盖 plugin.toml、入口文件、函数表 sidecar
//! 三份，域分离 + 长度前缀，任何一份被篡改都验签失败（source / grain
//! 两种模式同样生效）。
//!
//! 宿主侧的把关点：
//! - [`SandboxPolicy`](crate::SandboxPolicy) 的 `require_signed` 开启后，
//!   `load_dir` / `load_manifest` / `reload_from_dir` 一律先验签；
//! - 安装包另有与 `require_signed` 无关的强制入口
//!   [`PluginHost::install_zip_signed`](crate::PluginHost::install_zip_signed)。
//!
//! ## 签名文件格式（`plugin.sig`）
//!
//! ```text
//! <签名 hex，128 字符> <签发公钥 hex，64 字符>
//! ```
//!
//! 两段以空白分隔。第二段可省略（v1 旧格式，只有签名）：旧格式不知道
//! 是谁签的，只能逐个可信公钥去试，分不清「被篡改」与「非可信签发者」；
//! 新格式先判签发者是否可信、再用它验签，两种失败分开报
//! （[`SignatureStatus::Untrusted`] / [`SignatureStatus::Invalid`]）。
//!
//! 签发端：`pluginkit-build keygen` /
//! `pluginkit-build sign <dir> --key-file <seed 文件>`（或 `--key <seed>`）；
//! 库内唯一的签名写出入口是 [`sign_dir`]，文件格式只在那里定义。

use std::path::Path;

use ed25519_dalek::{SIGNATURE_LENGTH, Signature, VerifyingKey};
use serde::{Deserialize, Serialize};

use crate::error::PluginError;

/// 签名文件名（相对插件目录）。
pub const SIG_FILE: &str = "plugin.sig";
/// 签名域分离前缀：算法/格式换代时更换。
const DOMAIN: &[u8] = b"anyemu-plugin-sig-v1";
/// ed25519 密钥字节数（seed 与公钥都是 32 字节）。
const KEY_LEN: usize = 32;
/// 新格式签名自带可信签发公钥、但签名与内容不符时的说明。
const SIG_MISMATCH: &str = "签名与内容不符（plugin.toml / 入口 / 函数表在签发后被改动）";

/// grain 模式 `has_fn` 数据源：`<entry>.rgrn.fns.json`，编译工具从 AST
/// 固化（rhai `Program` 不公开函数枚举 API）。可伪造性无关紧要——宿主
/// 只用它跳过可选回调；真正的完整性由签名保证。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FnEntry {
    pub name: String,
    pub argc: usize,
}

/// 读取并解析函数表 sidecar。
pub fn read_fn_table(dir: &Path, entry: &str) -> Result<Vec<FnEntry>, PluginError> {
    let path = dir.join(format!("{entry}.fns.json"));
    let src = std::fs::read_to_string(&path).map_err(|e| PluginError::At {
        path: path.clone(),
        msg: Box::new(PluginError::Manifest(format!(
            "函数表 sidecar 读取失败: {e}"
        ))),
    })?;
    serde_json::from_str(&src).map_err(|e| PluginError::At {
        path,
        msg: Box::new(PluginError::Manifest(format!(
            "函数表 sidecar 解析失败: {e}"
        ))),
    })
}

/// 待签字节：清单文件（`plugin.toml` 或 `plugin.kdl`）+ 入口文件 + 函数表
/// （如存在）。域分离（DOMAIN + 文件名）+ u64 小端长度前缀。不认领宿主
/// 清单段，[`signing_payload_with_sections`] 才认。
pub fn signing_payload(dir: &Path) -> Result<Vec<u8>, PluginError> {
    signing_payload_with_sections(dir, &[])
}

/// [`signing_payload`]：`sections` 是宿主认领的顶层节点名，清单里带这些
/// 节点时才解析得开。
pub fn signing_payload_with_sections(
    dir: &Path,
    sections: &[String],
) -> Result<Vec<u8>, PluginError> {
    let (manifest_path, manifest) =
        crate::manifest::read_dir_manifest_with_sections(dir, sections)?;
    let manifest_name = manifest_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let mut files: Vec<(&str, Vec<u8>)> = vec![(
        manifest_name,
        std::fs::read(&manifest_path).map_err(|e| PluginError::At {
            path: manifest_path.clone(),
            msg: Box::new(e.into()),
        })?,
    )];
    // 入口文件按分发形态取：grain 模式签字节码产物 `<entry>.rgrn`（源码
    // 不在分发物里），source 模式签源码本体。
    let entry_name = match manifest.distribution {
        crate::manifest::Distribution::Grain => format!("{}.rgrn", manifest.entry),
        crate::manifest::Distribution::Source => manifest.entry.clone(),
    };
    files.push((
        "entry",
        std::fs::read(dir.join(&entry_name)).map_err(|e| PluginError::At {
            path: dir.join(&entry_name),
            msg: Box::new(e.into()),
        })?,
    ));
    let fns_path = dir.join(format!("{}.fns.json", manifest.entry));
    if fns_path.exists() {
        files.push((
            "fns",
            std::fs::read(&fns_path).map_err(|e| PluginError::At {
                path: fns_path,
                msg: Box::new(e.into()),
            })?,
        ));
    }
    let mut payload = DOMAIN.to_vec();
    for (name, bytes) in files {
        payload.extend_from_slice(&(name.len() as u64).to_le_bytes());
        payload.extend_from_slice(name.as_bytes());
        payload.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        payload.extend_from_slice(&bytes);
    }
    Ok(payload)
}

/// 对 `dir` 签名并写出 `plugin.sig`（签名 + 签发公钥），返回签发公钥 hex。
/// 签发端的唯一写出入口：文件格式只在这里定义，与 [`verify_dir`] 的读端
/// 对齐。`seed` 即 `pluginkit-build keygen` 打印的签发密钥（32 字节）。
pub fn sign_dir(dir: &Path, seed: &[u8; KEY_LEN]) -> Result<String, PluginError> {
    sign_dir_with_sections(dir, seed, &[])
}

/// [`sign_dir`]：`sections` 是宿主认领的清单段名（见 [`signing_payload_with_sections`]）。
pub fn sign_dir_with_sections(
    dir: &Path,
    seed: &[u8; KEY_LEN],
    sections: &[String],
) -> Result<String, PluginError> {
    let sk = ed25519_dalek::SigningKey::from_bytes(seed);
    let sig = ed25519_dalek::Signer::sign(&sk, &signing_payload_with_sections(dir, sections)?);
    let pubkey = to_hex(&sk.verifying_key().to_bytes());
    std::fs::write(
        dir.join(SIG_FILE),
        format!("{} {}", to_hex(&sig.to_bytes()), pubkey),
    )?;
    Ok(pubkey)
}

/// 验签结果：宿主据此决定是否放行、按哪种情况出文案。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignatureStatus {
    /// 有签名且与某个可信公钥匹配。
    Valid,
    /// 没有 `plugin.sig`。
    Missing,
    /// 签名文件自带签发公钥，但该公钥不在可信表内（别人签的）。
    Untrusted { signer: String },
    /// 有签名但验不过：内容在签发后被改动，或签名文件本身不合法。旧格式
    /// （不带签发公钥）签名与全部可信公钥都不匹配时也归这里。
    Invalid(String),
}

impl std::fmt::Display for SignatureStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Valid => write!(f, "签名有效"),
            Self::Missing => write!(f, "缺少 {SIG_FILE}（插件未签名）"),
            Self::Untrusted { signer } => write!(f, "签发者不可信（公钥 {signer}）"),
            Self::Invalid(detail) => write!(f, "{detail}"),
        }
    }
}

/// 对插件目录验签。可信公钥为 hex（32 字节）；表为空时任何签名都过不了
/// （宿主开启 require_signed / 调强制验签安装前必须先配公钥）。
///
/// `plugin.sig` 是外部输入（安装包 / 磁盘），这里的每条失败路径都返回
/// `Invalid` / `Untrusted` / `Missing`，不 panic。
pub fn verify_dir(dir: &Path, trusted_keys_hex: &[String]) -> SignatureStatus {
    verify_dir_with_sections(dir, trusted_keys_hex, &[])
}

/// [`verify_dir`]：`sections` 是宿主认领的清单段名（见 [`signing_payload_with_sections`]）。
pub fn verify_dir_with_sections(
    dir: &Path,
    trusted_keys_hex: &[String],
    sections: &[String],
) -> SignatureStatus {
    let sig_text = match std::fs::read_to_string(dir.join(SIG_FILE)) {
        Ok(text) => text,
        // 只有「确实没有这个文件」才算未签名；读不出来（不是 UTF-8 文本、
        // 是个目录、无权限…）算签名文件损坏。
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return SignatureStatus::Missing;
        }
        Err(e) => {
            return SignatureStatus::Invalid(format!("{SIG_FILE} 读取失败: {e}"));
        }
    };
    let parsed = match parse_sig_file(&sig_text) {
        Ok(p) => p,
        Err(detail) => return SignatureStatus::Invalid(detail),
    };
    let payload = match signing_payload_with_sections(dir, sections) {
        Ok(p) => p,
        Err(e) => return SignatureStatus::Invalid(format!("待签文件读取失败: {e}")),
    };
    match parsed.signer {
        // 新格式：先判签发者可信，再用它验签——两种失败分开报。
        Some(signer) => {
            if !trusted_keys_hex
                .iter()
                .any(|k| parse_key32(k) == Ok(signer))
            {
                return SignatureStatus::Untrusted {
                    signer: to_hex(&signer),
                };
            }
            match VerifyingKey::from_bytes(&signer) {
                Ok(vk) if vk.verify_strict(&payload, &parsed.sig).is_ok() => SignatureStatus::Valid,
                Ok(_) => SignatureStatus::Invalid(SIG_MISMATCH.into()),
                Err(_) => SignatureStatus::Invalid("签发公钥不是合法的 ed25519 点".into()),
            }
        }
        // 旧格式：不知道是谁签的，逐个可信公钥去试。
        None => {
            for key_hex in trusted_keys_hex {
                let Ok(key) = parse_key32(key_hex) else {
                    continue;
                };
                let Ok(vk) = VerifyingKey::from_bytes(&key) else {
                    continue;
                };
                if vk.verify_strict(&payload, &parsed.sig).is_ok() {
                    return SignatureStatus::Valid;
                }
            }
            SignatureStatus::Invalid(
                "签名与可信公钥均不匹配（内容被改动，或签发密钥不在可信表内）".into(),
            )
        }
    }
}

/// `plugin.sig` 的解析结果。
struct ParsedSig {
    sig: Signature,
    /// 签名文件自带的签发公钥（旧格式没有）。
    signer: Option<[u8; KEY_LEN]>,
}

/// 解析签名文件：空白分隔的一到两段（签名 hex、可选的签发公钥 hex）。
fn parse_sig_file(text: &str) -> Result<ParsedSig, String> {
    let mut tokens = text.split_whitespace();
    let sig_hex = tokens.next().ok_or_else(|| format!("{SIG_FILE} 为空"))?;
    let signer_hex = tokens.next();
    if tokens.next().is_some() {
        return Err(format!(
            "{SIG_FILE} 格式错误：应为「签名 hex [签发公钥 hex]」，至多两段"
        ));
    }
    let sig_bytes = parse_hex(sig_hex)?;
    let sig = <&[u8; SIGNATURE_LENGTH]>::try_from(sig_bytes.as_slice()).map_err(|_| {
        format!(
            "签名长度错误（{} 字节，应为 {SIGNATURE_LENGTH}）",
            sig_bytes.len()
        )
    })?;
    let signer = match signer_hex {
        Some(hex) => Some(parse_key32(hex).map_err(|e| format!("签发公钥：{e}"))?),
        None => None,
    };
    Ok(ParsedSig {
        sig: Signature::from_bytes(sig),
        signer,
    })
}

/// hex 解析成 32 字节密钥（seed 与公钥通用）；hex 或长度不合法时报错。
pub fn parse_key32(hex: &str) -> Result<[u8; KEY_LEN], String> {
    let bytes = parse_hex(hex.trim())?;
    bytes.as_slice().try_into().map_err(|_| {
        format!(
            "密钥须为 {} 个 hex 字符（{KEY_LEN} 字节），实际 {} 字节",
            KEY_LEN * 2,
            bytes.len()
        )
    })
}

/// hex 解码（验签密钥/签名文件均用 hex 文本）。输入可能来自安装包 / 磁盘
/// 上不受信任的 `plugin.sig`：按**字节**处理并要求偶数长度——按字符下标
/// 切片遇到奇数长度或多字节字符会直接 panic（一行垃圾就能让宿主在验签
/// 时崩掉）。
pub fn parse_hex(s: &str) -> Result<Vec<u8>, String> {
    fn nibble(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
    let bytes = s.trim().as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return Err(format!("非法 hex: 长度 {} 不是偶数", bytes.len()));
    }
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .enumerate()
        .map(|(i, [high, low])| {
            nibble(*high)
                .zip(nibble(*low))
                .map(|(high, low)| high << 4 | low)
                // 只报位置，不回显内容（签名文件是外部输入）
                .ok_or_else(|| format!("非法 hex: 第 {} 个字节起不是 hex 字符", i * 2))
        })
        .collect()
}

/// hex 编码。
pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
