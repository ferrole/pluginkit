//! 清单的 KDL 写法（`plugin.kdl`）：字段与 `plugin.toml` 同名同义。
//!
//! ```kdl
//! id "http-demo"                       // a = b 写成 a b
//! permissions "tasks" "net"            // 数组逐个写
//! config {                             // [[config]] 的每一项是一个块
//!     key "columns"
//!     type "int"
//!     default 6
//! }
//! ```
//!
//! 这里只管 KDL 文档与 [`PluginManifest`] 的互转，语义校验仍走
//! [`PluginManifest::validate`]，两种写法报同样的错。
//!
//! 宿主认领的顶层节点（[`PluginManifest::parse_kdl_with_sections`]）原样
//! 存进 [`PluginManifest::sections`]，[`write`] 再原样写回。

use std::fmt::Display;

use kdl::{KdlDocument, KdlEntry, KdlNode, KdlValue};
use serde::de::DeserializeOwned;

use crate::error::PluginError;
use crate::manifest::{ConfigItem, ConfigType, Distribution, ManifestSection, PluginManifest};

/// 内置的顶层字段名。宿主认领的清单段不能与之重名。
pub(crate) const BUILTIN_FIELDS: [&str; 13] = [
    "id",
    "name",
    "version",
    "api_version",
    "entry",
    "distribution",
    "host",
    "min_host_version",
    "permissions",
    "net_urls",
    "config",
    "author",
    "description",
];

/// `sections`：宿主认领的顶层节点名，这些节点不解释、原文保存。
pub(crate) fn parse(src: &str, sections: &[String]) -> Result<PluginManifest, PluginError> {
    let doc: KdlDocument = src.parse().map_err(|e| syntax_error(src, &e))?;
    let mut m = PluginManifest::default();
    let mut seen = std::collections::HashSet::new();
    for node in doc.nodes() {
        let name = node.name().value();
        // config 是可重复的节点：每个块是一项（同 TOML 的 [[config]]）
        if name != "config" && !seen.insert(name) {
            return Err(at(src, node, format!("字段 {name} 写了两次")));
        }
        match name {
            "id" => m.id = string(node, src, "")?,
            "name" => m.name = string(node, src, "")?,
            "version" => m.version = string(node, src, "")?,
            "api_version" => m.api_version = api_version(node, src)?,
            "entry" => m.entry = string(node, src, "")?,
            "distribution" => m.distribution = enum_value(node, src, "")?,
            "host" => m.host = Some(string(node, src, "")?),
            "min_host_version" => m.min_host_version = Some(string(node, src, "")?),
            "permissions" => m.permissions = strings(node, src, "")?,
            "net_urls" => m.net_urls = strings(node, src, "")?,
            "config" => m.config.push(config_item(node, src)?),
            "author" => m.author = string(node, src, "")?,
            "description" => m.description = string(node, src, "")?,
            other if sections.iter().any(|s| s == other) => {
                // span 从节点名起到子节点块的 `}` 止：前导注释、行尾注释和换行都不在内
                let span = node.span();
                m.sections.push(ManifestSection {
                    name: other.to_string(),
                    source: src[span.offset()..span.offset() + span.len()].to_string(),
                });
            }
            other => return Err(at(src, node, format!("未知字段 {other:?}"))),
        }
    }
    Ok(m)
}

/// 清单写成 KDL 文本（`pluginkit-build pack` 给 KDL 清单出包用）。
pub(crate) fn write(m: &PluginManifest) -> String {
    let mut out = String::new();
    field(&mut out, "", "id", quoted(&m.id));
    field(&mut out, "", "name", quoted(&m.name));
    field(&mut out, "", "version", quoted(&m.version));
    field(&mut out, "", "api_version", m.api_version);
    field(&mut out, "", "entry", quoted(&m.entry));
    field(
        &mut out,
        "",
        "distribution",
        quoted(match m.distribution {
            Distribution::Source => "source",
            Distribution::Grain => "grain",
        }),
    );
    if let Some(host) = &m.host {
        field(&mut out, "", "host", quoted(host));
    }
    if let Some(min) = &m.min_host_version {
        field(&mut out, "", "min_host_version", quoted(min));
    }
    field(&mut out, "", "permissions", quoted_list(&m.permissions));
    field(&mut out, "", "net_urls", quoted_list(&m.net_urls));
    for item in &m.config {
        out.push_str("config {\n");
        field(&mut out, "    ", "key", quoted(&item.key));
        field(
            &mut out,
            "    ",
            "type",
            quoted(match item.kind {
                ConfigType::Bool => "bool",
                ConfigType::Int => "int",
                ConfigType::Float => "float",
                ConfigType::String => "string",
                ConfigType::Enum => "enum",
                ConfigType::Secret => "secret",
            }),
        );
        field(&mut out, "    ", "default", value(&item.default));
        field(&mut out, "    ", "label", quoted(&item.label));
        field(&mut out, "    ", "description", quoted(&item.description));
        if let Some(min) = item.min {
            field(&mut out, "    ", "min", float(min));
        }
        if let Some(max) = item.max {
            field(&mut out, "    ", "max", float(max));
        }
        field(&mut out, "    ", "options", quoted_list(&item.options));
        out.push_str("}\n");
    }
    field(&mut out, "", "author", quoted(&m.author));
    field(&mut out, "", "description", quoted(&m.description));
    // 宿主清单段原样写回，排在内置字段之后
    for section in &m.sections {
        out.push_str(&section.source);
        if !section.source.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

fn field(out: &mut String, indent: &str, name: &str, value: impl Display) {
    out.push_str(indent);
    out.push_str(name);
    out.push(' ');
    out.push_str(&value.to_string());
    out.push('\n');
}

fn quoted_list(items: &[String]) -> String {
    items
        .iter()
        .map(|s| quoted(s))
        .collect::<Vec<_>>()
        .join(" ")
}

/// `default` 的值：整数、浮点（`#inf` 等关键字原样）、布尔 `#true` / `#false`、字符串。
fn value(v: &toml::Value) -> String {
    match v {
        toml::Value::String(s) => quoted(s),
        toml::Value::Integer(i) => i.to_string(),
        toml::Value::Float(f) => float(*f),
        toml::Value::Boolean(b) => if *b { "#true" } else { "#false" }.into(),
        other => other.to_string(),
    }
}

fn float(f: f64) -> String {
    match f {
        f if f.is_infinite() && f > 0.0 => "#inf".into(),
        f if f.is_infinite() => "#-inf".into(),
        f if f.is_nan() => "#nan".into(),
        f => format!("{f:?}"),
    }
}

/// KDL 字符串字面量，一律加引号。
fn quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{{{:x}}}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn syntax_error(src: &str, e: &kdl::KdlError) -> PluginError {
    let diagnostic = e.diagnostics.first();
    let mut msg = diagnostic.map_or_else(|| "无法解析".into(), ToString::to_string);
    if let Some(help) = diagnostic.and_then(|d| d.help.as_deref()) {
        msg.push_str(&format!("（{help}）"));
    }
    match diagnostic.map(|d| line_of(src, d.span.offset())) {
        Some(line) => PluginError::Manifest(format!("plugin.kdl 第 {line} 行: {msg}")),
        None => PluginError::Manifest(format!("plugin.kdl: {msg}")),
    }
}

/// 清单里的错误，带出错节点所在行号。
fn at(src: &str, node: &KdlNode, msg: impl Display) -> PluginError {
    PluginError::Manifest(format!(
        "plugin.kdl 第 {} 行: {msg}",
        line_of(src, node.span().offset())
    ))
}

/// 字节偏移所在的行号（1 起）。
fn line_of(src: &str, offset: usize) -> usize {
    1 + src.as_bytes()[..offset.min(src.len())]
        .iter()
        .filter(|&&b| b == b'\n')
        .count()
}

/// 字段节点恰好一个值：`id "x"`。`where_` 说明所在位置
/// （顶层为空，配置项里是 `config 项的`）。
fn entry<'a>(node: &'a KdlNode, src: &str, where_: &str) -> Result<&'a KdlEntry, PluginError> {
    let name = node.name().value();
    match node.entries() {
        [one] => Ok(one),
        [] => Err(at(
            src,
            node,
            format!("{where_}字段 {name} 缺值（写成 `{name} \"…\"`）"),
        )),
        _ => Err(at(src, node, format!("{where_}字段 {name} 只能有一个值"))),
    }
}

fn string(node: &KdlNode, src: &str, where_: &str) -> Result<String, PluginError> {
    match entry(node, src, where_)?.value() {
        KdlValue::String(s) => Ok(s.clone()),
        v => Err(at(
            src,
            node,
            format!(
                "{where_}字段 {} 需要字符串，得到{}",
                node.name().value(),
                kind(v)
            ),
        )),
    }
}

fn strings(node: &KdlNode, src: &str, where_: &str) -> Result<Vec<String>, PluginError> {
    node.entries()
        .iter()
        .map(|e| match e.value() {
            KdlValue::String(s) => Ok(s.clone()),
            v => Err(at(
                src,
                node,
                format!(
                    "{where_}字段 {} 的每一项都要是字符串，得到{}",
                    node.name().value(),
                    kind(v)
                ),
            )),
        })
        .collect()
}

fn api_version(node: &KdlNode, src: &str) -> Result<u32, PluginError> {
    match entry(node, src, "")?.value() {
        KdlValue::Integer(i) => i64::try_from(*i)
            .ok()
            .and_then(|i| u32::try_from(i).ok())
            .ok_or_else(|| at(src, node, "字段 api_version 超出取值范围")),
        v => Err(at(
            src,
            node,
            format!("字段 api_version 需要非负整数，得到{}", kind(v)),
        )),
    }
}

fn enum_value<T: DeserializeOwned>(
    node: &KdlNode,
    src: &str,
    where_: &str,
) -> Result<T, PluginError> {
    let s = string(node, src, where_)?;
    serde_json::from_value(serde_json::Value::String(s)).map_err(|e| {
        at(
            src,
            node,
            format!("{where_}字段 {}: {e}", node.name().value()),
        )
    })
}

fn number(node: &KdlNode, src: &str) -> Result<f64, PluginError> {
    match entry(node, src, "config 项的")?.value() {
        KdlValue::Integer(i) => Ok(*i as f64),
        KdlValue::Float(f) => Ok(*f),
        v => Err(at(
            src,
            node,
            format!(
                "config 项的字段 {} 需要数字，得到{}",
                node.name().value(),
                kind(v)
            ),
        )),
    }
}

fn config_item(node: &KdlNode, src: &str) -> Result<ConfigItem, PluginError> {
    let Some(children) = node.children() else {
        return Err(at(src, node, "config 项要写成 `config { … }` 块"));
    };
    let mut item = ConfigItem {
        key: String::new(),
        kind: ConfigType::String,
        default: toml::Value::String(String::new()),
        label: String::new(),
        description: String::new(),
        min: None,
        max: None,
        options: Vec::new(),
    };
    let mut has_default = false;
    let mut seen = std::collections::HashSet::new();
    for field in children.nodes() {
        let name = field.name().value();
        if !seen.insert(name) {
            return Err(at(src, field, format!("config 项的字段 {name} 写了两次")));
        }
        match name {
            "key" => item.key = string(field, src, "config 项的")?,
            "type" => item.kind = enum_value(field, src, "config 项的")?,
            "default" => {
                item.default =
                    toml_value(entry(field, src, "config 项的")?.value()).ok_or_else(|| {
                        at(
                            src,
                            field,
                            "config 项的字段 default 不能是 #null，整数要在 64 位范围内",
                        )
                    })?;
                has_default = true;
            }
            "label" => item.label = string(field, src, "config 项的")?,
            "description" => item.description = string(field, src, "config 项的")?,
            "min" => item.min = Some(number(field, src)?),
            "max" => item.max = Some(number(field, src)?),
            "options" => item.options = strings(field, src, "config 项的")?,
            other => return Err(at(src, field, format!("config 项的未知字段 {other:?}"))),
        }
    }
    // 密钥没有默认值：`default` 可以不写
    if !has_default && item.kind != ConfigType::Secret {
        return Err(at(src, node, "config 项缺 default"));
    }
    Ok(item)
}

fn toml_value(v: &KdlValue) -> Option<toml::Value> {
    match v {
        KdlValue::String(s) => Some(toml::Value::String(s.clone())),
        KdlValue::Integer(i) => i64::try_from(*i).ok().map(toml::Value::Integer),
        KdlValue::Float(f) => Some(toml::Value::Float(*f)),
        KdlValue::Bool(b) => Some(toml::Value::Boolean(*b)),
        KdlValue::Null => None,
    }
}

fn kind(v: &KdlValue) -> &'static str {
    match v {
        KdlValue::String(_) => "字符串",
        KdlValue::Integer(_) => "整数",
        KdlValue::Float(_) => "浮点数",
        KdlValue::Bool(_) => "布尔",
        KdlValue::Null => "#null",
    }
}
