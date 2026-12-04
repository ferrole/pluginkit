//! check：加载前静态体检。

use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};

use pluginkit::HostDescriptor;
use pluginkit::PluginManifest;
use pluginkit::SandboxPolicy;
use pluginkit::manifest::Distribution;
use pluginkit::plugin::build_probe_engine;
use pluginkit::sign;

/// `check` 的参数。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckOptions {
    /// 宿主描述文件（`pluginkit-host.toml`）。None 时从插件目录向上找。
    pub host_file: Option<PathBuf>,
    /// 内置表和宿主描述文件之外、临时算作已知的权限。
    pub known_permissions: Vec<String>,
}

/// 一项结论的级别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckLevel {
    /// 通过。
    Ok,
    /// 启发式的提示，可能是误报，不影响结论。
    Warn,
    /// 确定会出错：装载或安装时会被拒绝，或运行期一定报错。
    Fail,
}

/// check 的一项结论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckItem {
    pub level: CheckLevel,
    pub message: String,
}

impl fmt::Display for CheckItem {
    /// 命令行里的写法：`✓ 说明` / `⚠ 说明` / `✗ 说明`。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mark = match self.level {
            CheckLevel::Ok => "✓",
            CheckLevel::Warn => "⚠",
            CheckLevel::Fail => "✗",
        };
        write!(f, "{mark} {}", self.message)
    }
}

/// check 的完整报告：逐项结论，按检查的顺序。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckReport {
    pub items: Vec<CheckItem>,
}

impl CheckReport {
    /// 失败项的个数。
    pub fn errors(&self) -> usize {
        self.count(CheckLevel::Fail)
    }

    /// 警告项的个数。
    pub fn warnings(&self) -> usize {
        self.count(CheckLevel::Warn)
    }

    /// 有没有确定会出错的项。
    pub fn has_errors(&self) -> bool {
        self.items.iter().any(|item| item.level == CheckLevel::Fail)
    }

    /// `check 结果: N 项失败, M 项警告`
    pub fn summary(&self) -> String {
        format!(
            "check 结果: {} 项失败, {} 项警告",
            self.errors(),
            self.warnings()
        )
    }

    fn count(&self, level: CheckLevel) -> usize {
        self.items.iter().filter(|item| item.level == level).count()
    }

    fn ok(&mut self, msg: &str) {
        self.items.push(CheckItem {
            level: CheckLevel::Ok,
            message: msg.to_string(),
        });
    }

    fn warn(&mut self, msg: &str) {
        self.items.push(CheckItem {
            level: CheckLevel::Warn,
            message: msg.to_string(),
        });
    }

    fn fail(&mut self, msg: &str) {
        self.items.push(CheckItem {
            level: CheckLevel::Fail,
            message: msg.to_string(),
        });
    }
}

/// 「权限拼写」项的结论：一行通过的概述，外加零到多行警告（未知 / 疑似
/// 拼写错误）。
#[derive(Debug, PartialEq)]
struct PermissionSpelling {
    line: String,
    warnings: Vec<String>,
}

/// manifest 申请的权限逐项归类：内置 / 宿主登记 / 其他。有宿主描述文件时
/// 「其他」就是未知权限；没有时工具无从校验，如实说明而不当告警——内置
/// 表之外的权限本来由宿主定义。
fn spell_permissions(
    requested: &[String],
    descriptor: Option<&(PathBuf, HostDescriptor)>,
    extra_known: &[String],
) -> PermissionSpelling {
    let builtin: Vec<String> = pluginkit::capabilities::known_permissions()
        .map(str::to_string)
        .collect();
    let mut host: Vec<String> = extra_known.to_vec();
    if let Some((_, descriptor)) = descriptor {
        host.extend(
            descriptor
                .permissions
                .iter()
                .map(|permission| permission.name.clone()),
        );
    }
    let (mut n_builtin, mut n_host) = (0, 0);
    let mut rest: Vec<&str> = Vec::new();
    for permission in requested {
        if builtin.contains(permission) {
            n_builtin += 1;
        } else if host.contains(permission) {
            n_host += 1;
        } else {
            rest.push(permission.as_str());
        }
    }
    let total = requested.len();
    let known = n_builtin + n_host;

    let mut warnings = Vec::new();
    let line = match descriptor {
        Some((path, _)) if rest.is_empty() && n_host > 0 => format!(
            "权限拼写（{total} 项全部已知：{n_builtin} 项内置，{n_host} 项宿主登记，见 {}）",
            path.display()
        ),
        Some(_) if rest.is_empty() => format!("权限拼写（{total} 项全部已知）"),
        Some((path, _)) => {
            warnings.push(format!(
                "未知权限（内置表与宿主描述 {} 都不认识；写错 = 静默没申请，函数不存在）: {}",
                path.display(),
                rest.join(", ")
            ));
            format!(
                "权限拼写（{total} 项：{known} 项已知，{} 项未知）",
                rest.len()
            )
        }
        None if rest.is_empty() && n_host > 0 => {
            format!("权限拼写（{total} 项全部已知：{n_builtin} 项内置，{n_host} 项手工登记）")
        }
        None if rest.is_empty() => format!("权限拼写（{total} 项全部已知）"),
        None => format!(
            "权限拼写（{total} 项：{known} 项已知；{} 不是内置权限，没找到宿主描述文件，未校验——--host <{}> 可确切校验）",
            rest.join(", "),
            pluginkit::HOST_DESCRIPTOR_FILE
        ),
    };
    let mut candidates = builtin;
    candidates.extend(host);
    for permission in &rest {
        let typos = likely_typos(permission, &candidates);
        if !typos.is_empty() {
            let suggestions: Vec<String> = typos.iter().map(|typo| format!("{typo:?}")).collect();
            warnings.push(format!(
                "疑似拼写错误（启发式，误报可忽略）: {permission:?} → {}?",
                suggestions.join(" / ")
            ));
        }
    }
    PermissionSpelling { line, warnings }
}

/// `permission` 的疑似正确拼写：已知权限里与它只差一个编辑的（太短的
/// 名字不参与——`net`/`ui` 这类差一个字母就是另一个词）。
fn likely_typos(permission: &str, known: &[String]) -> Vec<String> {
    known
        .iter()
        .filter(|candidate| {
            candidate.as_str() != permission
                && candidate.chars().count() >= 4
                && edit_distance(permission, candidate) <= 1
        })
        .cloned()
        .collect()
}

/// 带相邻换位的编辑距离：`platfrom` ↔ `platform` 记 1（换位是最常见的
/// 一种手滑，纯 Levenshtein 要记 2）。
fn edit_distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut two_rows_ago: Vec<usize> = Vec::new();
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut current = vec![0; b.len() + 1];
        current[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let substitution = usize::from(ca != cb);
            current[j + 1] = (previous[j + 1] + 1)
                .min(current[j] + 1)
                .min(previous[j] + substitution);
            if i > 0 && j > 0 && *ca == b[j - 1] && a[i - 1] == *cb {
                current[j + 1] = current[j + 1].min(two_rows_ago[j - 1] + 1);
            }
        }
        two_rows_ago = previous;
        previous = current;
    }
    previous[b.len()]
}

/// 注册类宿主函数 → handler 名所在实参的下标（0 基；register_modal/
/// register_page 的第三参才是 handler，register_panel 的第二参，其余第二参）。
const REGISTER_FNS: &[(&str, usize)] = &[
    ("register_command", 1),
    ("register_menu", 1),
    ("register_context_menu", 1),
    ("register_tray_item", 1),
    ("register_hook", 1),
    ("register_panel", 1),
    ("register_modal", 2),
    ("register_page", 2),
];

/// 文本清洗（启发式扫描的预处理）：抹掉注释；（keep_strings=false 时）
/// 连字符串内容一起抹掉——注释里的函数名/URL（如 "https://"）不该当成调用。
/// 模板字符串 `` ` `` 视同引号；`${}` 插值内的代码会被一并抹掉（漏报可接受，
/// 明确是启发式）。keep_strings=true 保留字符串内容（register_* 实参提取用）。
fn strip_src(src: &str, keep_strings: bool) -> String {
    let chars: Vec<char> = src.chars().collect();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    let mut quote: Option<char> = None;
    while i < chars.len() {
        let c = chars[i];
        if let Some(q) = quote {
            if c == '\\' {
                i += 2; // 跳过转义对（越界由循环条件兜住）
                continue;
            }
            if c == q {
                quote = None;
                if keep_strings {
                    out.push(c);
                }
                i += 1;
                continue;
            }
            if keep_strings {
                out.push(c);
            } else if c == '\n' {
                out.push(c); // 保留换行，肉眼对位不丢
            }
            i += 1;
            continue;
        }
        match c {
            '"' | '`' => {
                quote = Some(c);
                out.push(c);
            }
            '/' if chars.get(i + 1) == Some(&'/') => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            '/' if chars.get(i + 1) == Some(&'*') => {
                i += 2;
                while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                    i += 1;
                }
                i = (i + 2).min(chars.len());
                continue;
            }
            _ => out.push(c),
        }
        i += 1;
    }
    out
}

/// 词边界调用匹配：`name(` 且前一个字符不是标识符成分（防 storage_get 匹配
/// 到 storage_get_or 这类前缀误伤）。
fn text_contains_call(text: &str, name: &str) -> bool {
    let needle = format!("{name}(");
    let mut from = 0;
    while let Some(pos) = text[from..].find(&needle) {
        let abs = from + pos;
        let boundary = abs == 0
            || text[..abs]
                .chars()
                .next_back()
                .is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
        if boundary {
            return true;
        }
        from = abs + 1;
    }
    false
}

/// 启发式权限扫描：源码里调用了能力表登记、但本插件未申请权限的宿主函数。
/// 文本级粗匹配（注释/字符串已剥离），误报可忽略。
fn scan_permission_issues(stripped: &str, requested: &HashSet<String>) -> Vec<String> {
    let mut issues = Vec::new();
    for cap in pluginkit::capabilities::CAPABILITIES {
        if requested.contains(cap.permission) {
            continue;
        }
        let hits: Vec<&str> = cap
            .functions
            .iter()
            .copied()
            .filter(|f| text_contains_call(stripped, f))
            .collect();
        if !hits.is_empty() {
            issues.push(format!(
                "调用 {hits:?} 需要 permissions 申请 {:?}（没申请 = 函数不存在）",
                cap.permission
            ));
        }
    }
    issues
}

/// 从调用区文本（含括号）里抽字符串字面量（双引号/反引号，处理转义）。
fn extract_string_literals(region: &str) -> Vec<String> {
    let chars: Vec<char> = region.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '"' || c == '`' {
            let q = c;
            let mut s = String::new();
            i += 1;
            while i < chars.len() {
                if chars[i] == '\\' {
                    i += 2;
                    continue;
                }
                if chars[i] == q {
                    break;
                }
                s.push(chars[i]);
                i += 1;
            }
            out.push(s);
        }
        i += 1;
    }
    out
}

/// 从 `(` 起按括号配平取完整调用区（跳过字符串内的括号），返回 `)` 下标与
/// 区间文本。扫不到配平返回 None。
fn extract_call_region(chars: &[char], open: usize) -> Option<(usize, String)> {
    let mut depth = 0i32;
    let mut i = open;
    let mut in_str: Option<char> = None;
    while i < chars.len() {
        let c = chars[i];
        if let Some(q) = in_str {
            if c == '\\' {
                i += 2;
                continue;
            }
            if c == q {
                in_str = None;
            }
            i += 1;
            continue;
        }
        match c {
            '"' | '`' => in_str = Some(c),
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some((i, chars[open..=i].iter().collect()));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// 启发式 register_* 校验：handler 位置（字符串字面量）在脚本里应有同名
/// 顶层 fn。运行期登记时就拒绝不存在的 handler，所以这是必然出错项。
/// handler 位置不是字符串字面量（变量、拼接）时无法判断，跳过。文本级粗匹配。
fn scan_register_issues(text: &str, defined: &HashSet<String>) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut issues = Vec::new();
    for (name, arg_idx) in REGISTER_FNS {
        let needle: Vec<char> = format!("{name}(").chars().collect();
        let mut i = 0;
        while i + needle.len() <= chars.len() {
            let hit = chars[i..i + needle.len()] == needle[..]
                && (i == 0 || !(chars[i - 1].is_alphanumeric() || chars[i - 1] == '_'));
            if !hit {
                i += 1;
                continue;
            }
            let open = i + needle.len() - 1;
            match extract_call_region(&chars, open) {
                Some((close, region)) => {
                    let lits = extract_string_literals(&region);
                    if lits.len() > *arg_idx && !defined.contains(&lits[*arg_idx]) {
                        issues.push(format!(
                            "{name} 的 handler {:?} 在脚本中无同名顶层 fn",
                            lits[*arg_idx]
                        ));
                    }
                    i = close + 1;
                    continue;
                }
                None => i += needle.len(),
            }
        }
    }
    issues
}

/// 某宿主函数全部调用点里第一个字符串字面量（`task_run("http", …)` 的
/// "http"）。`text` 须保留字符串内容、去掉注释（`strip_src(src, true)`）。
fn called_string_args(text: &str, name: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let needle: Vec<char> = name.chars().collect();
    let ident = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = Vec::new();
    let mut i = 0;
    while i + needle.len() <= chars.len() {
        // 词边界：前后都不是标识符成分（防 storage_get 匹配到 storage_get_or）
        let hit = chars[i..i + needle.len()] == needle[..]
            && (i == 0 || !ident(chars[i - 1]))
            && !chars[i + needle.len()..].first().is_some_and(|c| ident(*c));
        if !hit {
            i += 1;
            continue;
        }
        // 函数名和括号之间可以有空白（`task_run ("cdn", …)`）
        let open = i + needle.len();
        let Some(open) = (open..chars.len()).find(|j| !chars[*j].is_whitespace()) else {
            break;
        };
        if chars[open] != '(' {
            i += needle.len();
            continue;
        }
        match extract_call_region(&chars, open) {
            Some((close, region)) => {
                if let Some(first) = extract_string_literals(&region).first() {
                    out.push(first.clone());
                }
                i = close + 1;
            }
            None => break,
        }
    }
    out
}

/// 按宿主描述文件校验脚本用到的宿主契约：`task_run` 的类型、`host_call`
/// 的处理器、hook 事件、`x_*` 节点。返回（是否必然出错, 说明）：任务类型
/// 和处理器写错运行期一定报错；hook 事件和 `x_*` 节点写错只是收不到事件
/// 或画出错误占位。宿主给任务类型或 `x_*` 节点声明了权限、而清单没申请
/// 该权限时同样必然出错（提交被拒、节点画占位）。
fn scan_contract_issues(
    text: &str,
    descriptor: &HostDescriptor,
    requested: &HashSet<String>,
) -> Vec<(bool, String)> {
    let mut issues: Vec<(bool, String)> = Vec::new();
    let tasks: Vec<&str> = descriptor.tasks.iter().map(|t| t.kind.as_str()).collect();
    let handlers: Vec<&str> = descriptor
        .handlers
        .iter()
        .map(|h| h.name.as_str())
        .collect();
    let mut events: Vec<&str> = pluginkit::builtin_hook_events()
        .map(|(name, _)| name)
        .collect();
    events.extend(descriptor.hook_events.iter().map(|e| e.name.as_str()));
    for kind in called_string_args(text, "task_run") {
        if !tasks.contains(&kind.as_str()) {
            issues.push((
                true,
                format!("task_run 的类型 {kind:?} 不在宿主声明的任务类型里（声明: {tasks:?}）"),
            ));
        } else if let Some(permission) = descriptor
            .tasks
            .iter()
            .find(|t| t.kind == kind)
            .and_then(|t| t.permission.as_deref())
            && !requested.contains(permission)
        {
            issues.push((
                true,
                format!("task_run 的类型 {kind:?} 需要 {permission:?} 权限，清单没申请"),
            ));
        }
    }
    for name in called_string_args(text, "host_call") {
        if !handlers.contains(&name.as_str()) {
            issues.push((
                true,
                format!("host_call 的处理器 {name:?} 不在宿主声明的处理器里（声明: {handlers:?}）"),
            ));
        }
    }
    // 扩展点种类：宿主在描述文件里声明了才校验。种类写错在运行期一定
    // 报错，但宿主也可能用代码登记、没写进描述文件，所以只是警告。
    if !descriptor.extension_kinds.is_empty() {
        let names: Vec<&str> = descriptor
            .extension_kinds
            .iter()
            .map(|k| k.name.as_str())
            .collect();
        for kind in called_string_args(text, "register_extension") {
            match descriptor.extension_kinds.iter().find(|k| k.name == kind) {
                None => issues.push((
                    false,
                    format!(
                        "register_extension 的种类 {kind:?} 不在宿主描述文件声明的种类里（声明: {names:?}）"
                    ),
                )),
                Some(decl) => {
                    let required = decl.permissions();
                    let missing: Vec<&String> = required
                        .iter()
                        .filter(|p| !requested.contains(*p))
                        .collect();
                    if !missing.is_empty() {
                        issues.push((
                            true,
                            format!("扩展点种类 {kind:?} 需要权限 {missing:?}，清单没申请"),
                        ));
                    }
                }
            }
        }
    }
    for event in called_string_args(text, "register_hook") {
        if !events.contains(&event.as_str()) {
            issues.push((
                false,
                format!("hook 事件 {event:?} 不在宿主声明的事件里（宿主可能永远不会触发它）"),
            ));
        } else if let Some(permission) = descriptor
            .hook_events
            .iter()
            .find(|e| e.name == event)
            .and_then(|e| e.permission.as_deref())
            && !requested.contains(permission)
        {
            issues.push((
                true,
                format!("hook 事件 {event:?} 需要 {permission:?} 权限，清单没申请"),
            ));
        }
    }
    for node in extract_string_literals(text)
        .into_iter()
        .filter(|s| s.starts_with("x_"))
    {
        match descriptor.ui_nodes.iter().find(|n| n.ty == node) {
            None => issues.push((
                false,
                format!("描述树里的 {node:?} 节点宿主没有声明（会画错误占位）"),
            )),
            Some(decl) if !decl.permission.is_empty() && !requested.contains(&decl.permission) => {
                issues.push((
                    true,
                    format!(
                        "描述树里的 {node:?} 节点需要 {:?} 权限，清单没申请（会画占位）",
                        decl.permission
                    ),
                ));
            }
            Some(_) => {}
        }
    }
    issues.sort();
    issues.dedup();
    issues
}

enum HostMismatchKind {
    /// 运行期一定拒绝。
    Certain(String),
    /// 描述文件没写 id / version，运行期只告警。
    Unverifiable(String),
}

/// 插件声明的宿主与描述文件差在哪；相符返回 None。插件没声明宿主时也
/// 返回 None。
fn host_mismatch(
    manifest: &PluginManifest,
    descriptor: &HostDescriptor,
) -> Option<HostMismatchKind> {
    let wanted = manifest.host.as_deref()?;
    match descriptor.id.as_deref() {
        Some(id) if id != wanted => {
            return Some(HostMismatchKind::Certain(format!("当前宿主是 {id:?}")));
        }
        None => {
            return Some(HostMismatchKind::Unverifiable(format!(
                "插件面向 {wanted:?}，宿主描述文件没写 id，运行期无法核对"
            )));
        }
        _ => {}
    }
    let min = manifest.min_host_version.as_deref()?;
    match descriptor
        .version
        .as_deref()
        .and_then(|version| pluginkit::manifest::compare_versions(version, min))
    {
        Some(std::cmp::Ordering::Greater | std::cmp::Ordering::Equal) => None,
        Some(std::cmp::Ordering::Less) => Some(HostMismatchKind::Certain(format!(
            "要求 {wanted} >= {min}，当前是 {}",
            descriptor.version.as_deref().unwrap_or_default()
        ))),
        None => Some(HostMismatchKind::Unverifiable(format!(
            "插件要求 {wanted} >= {min}，宿主描述文件没写 version，运行期无法核对"
        ))),
    }
}

/// 加载前静态体检。插件的问题都记在报告里：中途查不下去（清单读不出、
/// 入口脚本读不出）时报告只到那一项为止。
pub fn check(dir: &Path, opts: CheckOptions) -> CheckReport {
    let CheckOptions {
        host_file,
        known_permissions: extra_known,
    } = opts;
    let mut rep = CheckReport::default();

    // -- manifest 解析（后续所有项的输入，失败即收尾）--
    let (manifest_path, manifest) = match pluginkit::manifest::read_dir_manifest(dir) {
        Ok(read) => read,
        Err(e) => {
            rep.fail(&format!("清单读取/解析失败: {e}"));
            return rep;
        }
    };
    let dist = match manifest.distribution {
        Distribution::Source => "source",
        Distribution::Grain => "grain",
    };
    rep.ok(&format!(
        "{} 解析（id={} v{}，api_version={}，{dist} 模式）",
        manifest_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(pluginkit::MANIFEST_FILE),
        manifest.id,
        manifest.version,
        manifest.api_version
    ));

    // -- 权限拼写：内置表 + 宿主描述文件（显式给的那个，否则从插件目录
    //    向上找 pluginkit-host.toml）里的权限算已知。有描述文件时其余的
    //    就是未知权限；没有时非内置的权限工具无从校验，如实说明而不告警。
    //    两种情况都只警告不拒绝——与宿主加载期同语义。用到的描述文件路径
    //    写进输出：向上找到的那份未必是真宿主的，用户看得到才好判断--
    let descriptor: Option<(PathBuf, HostDescriptor)> = match host_file {
        Some(path) => match std::fs::read_to_string(&path)
            .map_err(|e| format!("宿主描述文件 {} 读取失败: {e}", path.display()))
            .and_then(|src| {
                HostDescriptor::parse(&src)
                    .map_err(|e| format!("宿主描述文件 {} {e}", path.display()))
            }) {
            Ok(descriptor) => Some((path, descriptor)),
            Err(e) => {
                rep.fail(&e);
                return rep;
            }
        },
        None => match HostDescriptor::discover(dir) {
            Ok(descriptor) => descriptor,
            Err(e) => {
                rep.fail(&format!("宿主描述文件无效: {e}"));
                return rep;
            }
        },
    };
    let spelling = spell_permissions(&manifest.permissions, descriptor.as_ref(), &extra_known);
    rep.ok(&spelling.line);
    for warning in &spelling.warnings {
        rep.warn(warning);
    }
    let requested = manifest.permission_set();

    // -- 面向的宿主：插件声明了 host / min_host_version 时，与宿主描述文件
    //    声明的 id / version 核对（运行期装载、安装都按它拒绝）--
    match (
        manifest.host.as_deref(),
        descriptor.as_ref().map(|(_, descriptor)| descriptor),
    ) {
        (None, _) => {}
        (Some(wanted), None) => {
            rep.ok(&format!(
                "宿主: 插件面向 {wanted:?}；没有宿主描述文件，未校验"
            ));
        }
        (Some(wanted), Some(descriptor)) => match host_mismatch(&manifest, descriptor) {
            None => rep.ok(&format!("宿主: 面向 {wanted:?}，与宿主描述文件一致")),
            Some(HostMismatchKind::Certain(why)) => {
                rep.fail(&format!("宿主: 插件面向 {wanted:?}，{why}"))
            }
            Some(HostMismatchKind::Unverifiable(why)) => rep.warn(&format!("宿主: {why}")),
        },
    }

    // -- 入口文件（source 模式必需；grain 模式源码可选，仅启发式扫描用）--
    let entry_path = dir.join(&manifest.entry);
    let entry_bytes = match std::fs::read(&entry_path) {
        Ok(b) => {
            rep.ok(&format!("入口 {} 存在（{} 字节）", manifest.entry, b.len()));
            Some(b)
        }
        Err(e) if manifest.distribution == Distribution::Source => {
            rep.fail(&format!("入口 {} 读取失败: {e}", entry_path.display()));
            return rep;
        }
        Err(_) => None,
    };

    // -- 编译（source）/ 产物可读性（grain）--
    // 编译引擎与热重载预检同限额（build_probe_engine）：防「初载通过、
    // 重载被拒」的限额口径不一致。
    let mut ast = None;
    match manifest.distribution {
        Distribution::Source => {
            let script =
                String::from_utf8_lossy(entry_bytes.as_deref().unwrap_or(&[])).into_owned();
            let engine = build_probe_engine(&SandboxPolicy::default());
            match engine.compile(&script) {
                Ok(a) => {
                    let n = a.iter_functions().count();
                    rep.ok(&format!("脚本编译通过（热重载预检同限额，{n} 个顶层 fn）"));
                    ast = Some(a);
                }
                Err(e) => {
                    rep.fail(&format!("脚本编译失败: {e}"));
                    return rep;
                }
            }
            // 已有函数表 sidecar 时与源码对账：过期 sidecar 会误导宿主
            // grain 模式的 has_fn（跳过可选回调）。rhai Program 不公开
            // 函数枚举 API，所以一致性只能在 source 侧（有 AST）验。
            let fns_path = dir.join(format!("{}.fns.json", manifest.entry));
            if fns_path.exists() {
                match sign::read_fn_table(dir, &manifest.entry) {
                    Ok(table) => {
                        let side: HashSet<(String, usize)> =
                            table.iter().map(|f| (f.name.clone(), f.argc)).collect();
                        let live: HashSet<(String, usize)> = ast
                            .as_ref()
                            .map(|a| {
                                a.iter_functions()
                                    .map(|f| (f.name.to_string(), f.params.len()))
                                    .collect()
                            })
                            .unwrap_or_default();
                        if side == live {
                            rep.ok(&format!(
                                "函数表 sidecar 与源码一致（{} 个函数）",
                                side.len()
                            ));
                        } else {
                            rep.warn("函数表 sidecar 与源码不一致（过期？重跑 pluginkit-build grain 刷新）");
                        }
                    }
                    Err(e) => rep.fail(&format!("函数表 sidecar 解析失败: {e}")),
                }
            }
        }
        Distribution::Grain => {
            // 产物按 `<entry>.rgrn` 约定派生；Program::read 内含字节码
            // 验证器 + ABI/Caps/格式版本校验（与宿主加载同一入口）。
            let artifact_path = dir.join(format!("{}.rgrn", manifest.entry));
            match std::fs::read(&artifact_path) {
                Ok(bytes) => match rhai::grain::Program::read(&bytes) {
                    Ok(_) => rep.ok(&format!(
                        "grain 产物 {} 可读（{} 字节，验证器通过）",
                        artifact_path.display(),
                        bytes.len()
                    )),
                    Err(e) => {
                        rep.fail(&format!("grain 产物加载失败: {e}"));
                        return rep;
                    }
                },
                Err(e) => {
                    rep.fail(&format!("grain 产物 {} 缺失: {e}", artifact_path.display()));
                    return rep;
                }
            }
            match sign::read_fn_table(dir, &manifest.entry) {
                Ok(table) => rep.ok(&format!("函数表 sidecar（{} 个函数）", table.len())),
                Err(e) => {
                    rep.fail(&format!("函数表 sidecar: {e}"));
                    return rep;
                }
            }
        }
    }

    // -- 签名文件：宿主对安装包强制验签，本地开发目录默认也要签名（开发
    //    开关可豁免）。这里只查有无与格式——是否「可信」取决于宿主的公钥表，
    //    没有公钥表无从判定 --
    let sig_file = sign::SIG_FILE;
    let sig_path = dir.join(sig_file);
    match std::fs::read_to_string(&sig_path) {
        Ok(text) => {
            let tokens: Vec<&str> = text.split_whitespace().collect();
            match tokens.as_slice() {
                [sig_hex, signer_hex]
                    if sign::parse_hex(sig_hex).is_ok_and(|b| b.len() == 64)
                        && sign::parse_hex(signer_hex).is_ok_and(|b| b.len() == 32) =>
                {
                    rep.ok(&format!(
                        "{sig_file} 存在（签发公钥 {signer_hex}；是否可信由宿主公钥表决定）"
                    ));
                }
                [sig_hex] if sign::parse_hex(sig_hex).is_ok_and(|b| b.len() == 64) => {
                    rep.warn(&format!(
                        "{sig_file} 是旧格式（只有签名、不带签发公钥）：仍可验，但验不过时宿主分不清「被改动」还是「非可信签发者」——重新 sign 一次"
                    ));
                }
                _ => rep.fail(&format!(
                    "{} 内容不是「签名 hex [签发公钥 hex]」",
                    sig_path.display()
                )),
            }
        }
        Err(_) => rep.warn(&format!(
            "未签名（缺 {sig_file}）：宿主安装入口强制验签，这个目录打的包装不上——pluginkit-build sign <dir> --key-file <seed 文件>"
        )),
    }

    // -- net_urls 复验：manifest.parse 已含格式校验（validate），这里
    //    只给一行友好输出，让作者看见清单内容 --
    if manifest.net_urls.is_empty() {
        rep.ok("net_urls（无网络出站声明）");
    } else {
        let shown: Vec<&str> = manifest
            .net_urls
            .iter()
            .map(String::as_str)
            .take(3)
            .collect();
        let more = if manifest.net_urls.len() > 3 {
            " …"
        } else {
            ""
        };
        rep.ok(&format!(
            "net_urls（{} 条声明，格式合法）: {}{more}",
            manifest.net_urls.len(),
            shown.join(", ")
        ));
    }

    // -- 启发式文本扫描（需要源码文本；grain 模式仅当本地源码还在——
    //    作者机器上是常态，纯分发目录则跳过）--
    let source_text = entry_bytes
        .as_deref()
        .and_then(|b| std::str::from_utf8(b).ok().map(str::to_owned));
    match (&source_text, manifest.distribution) {
        (Some(src), _) => {
            // 「已定义顶层 fn」集合：source 用 AST；grain 模式无 AST，
            // 用 sidecar 函数表（它就是宿主 has_fn 的数据源）。
            let defined: HashSet<String> = match &ast {
                Some(a) => a.iter_functions().map(|f| f.name.to_string()).collect(),
                None => sign::read_fn_table(dir, &manifest.entry)
                    .map(|t| t.into_iter().map(|f| f.name).collect())
                    .unwrap_or_default(),
            };
            // 权限调用扫描：注释与字符串内容都已剥离（bbs-browser 头部
            // 注释里满是 task_run/storage_set 字样，不剥离全是误报）。
            let perm_issues = scan_permission_issues(&strip_src(src, false), &requested);
            if perm_issues.is_empty() {
                rep.ok("权限调用扫描（启发式）: 未发现未申请权限的宿主函数调用");
            } else {
                for issue in perm_issues {
                    rep.warn(&format!("权限调用扫描（启发式，误报可忽略）: {issue}"));
                }
            }
            // register_* handler 对账：注册的第二参应在脚本里有同名顶层 fn。
            let reg_issues = scan_register_issues(&strip_src(src, true), &defined);
            if reg_issues.is_empty() {
                rep.ok("register_* handler 校验（启发式）: 均指向已定义的顶层 fn");
            } else {
                for issue in reg_issues {
                    rep.fail(&format!("register_* handler 校验: {issue}（登记时会报错）"));
                }
            }
            // -- 宿主契约：task_run 类型 / host_call 处理器 / hook 事件 /
            //    x_* 节点。没有宿主描述文件时无从校验，如实说明--
            match &descriptor {
                Some((_, d)) => {
                    let contract = scan_contract_issues(&strip_src(src, true), d, &requested);
                    let mut hard = 0;
                    for (is_error, issue) in &contract {
                        if *is_error {
                            hard += 1;
                            rep.fail(&format!("宿主契约: {issue}"));
                        } else {
                            rep.warn(&format!("宿主契约: {issue}"));
                        }
                    }
                    if hard == 0 {
                        rep.ok("宿主契约: task_run / host_call 调用均在宿主声明内");
                    }
                    if contract.iter().all(|(is_error, _)| *is_error) {
                        rep.ok("宿主契约: hook 事件与 x_* 节点均在宿主声明内");
                    }
                }
                None => rep.ok(
                    "宿主契约（跳过：没有宿主描述文件，任务类型 / host_call / hook 事件 / x_* 节点未校验）",
                ),
            }
        }
        (None, Distribution::Grain) => {
            rep.ok("文本启发式（跳过：grain 模式无本地源码，产物已过验证器）");
        }
        (None, _) => {}
    }

    rep
}

#[cfg(test)]
mod tests {
    use super::*;

    fn perms(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    fn descriptor(path: &str, names: &[&str]) -> (PathBuf, HostDescriptor) {
        let src: String = names
            .iter()
            .map(|name| format!("[[permissions]]\nname = \"{name}\"\n"))
            .collect();
        (PathBuf::from(path), HostDescriptor::parse(&src).unwrap())
    }

    const DESCRIPTOR: &str = r#"
[[tasks]]
kind = "http"

[[tasks]]
kind = "launch"
permission = "library"

[[hook_events]]
name = "game_started"

[[hook_events]]
name = "session_started"
permission = "library"

[[handlers]]
name = "library_selected"
permission = "library"

[[ui_nodes]]
type = "x_game_canvas"
permission = "chrome"
"#;

    fn requested(names: &[&str]) -> HashSet<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    fn scaffold(dir: &Path) {
        crate::new_plugin(dir, crate::ScaffoldOptions::default()).unwrap();
    }

    #[test]
    fn check_passes_a_fresh_scaffold_with_only_the_unsigned_warning() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("demo");
        scaffold(&dir);
        let report = check(&dir, CheckOptions::default());
        assert!(!report.has_errors(), "{report:?}");
        assert_eq!(report.warnings(), 1, "{report:?}");
        assert!(
            report.items[0]
                .message
                .contains("plugin.kdl 解析（id=demo v0.1.0")
        );
        let warns: Vec<&str> = report
            .items
            .iter()
            .filter(|item| item.level == CheckLevel::Warn)
            .map(|item| item.message.as_str())
            .collect();
        assert!(warns[0].contains("未签名"), "{warns:?}");
        assert_eq!(report.summary(), "check 结果: 0 项失败, 1 项警告");
        assert_eq!(
            report.items[0].to_string(),
            format!("✓ {}", report.items[0].message)
        );
    }

    #[test]
    fn check_stops_at_the_first_blocking_problem() {
        let tmp = tempfile::tempdir().unwrap();
        // 清单读不出：报告只有这一项
        let report = check(&tmp.path().join("missing"), CheckOptions::default());
        assert_eq!(report.items.len(), 1, "{report:?}");
        assert_eq!(report.items[0].level, CheckLevel::Fail);
        assert!(
            report.items[0].message.starts_with("清单读取/解析失败"),
            "{report:?}"
        );

        // 指定的宿主描述文件读不出
        let dir = tmp.path().join("demo");
        scaffold(&dir);
        let report = check(
            &dir,
            CheckOptions {
                host_file: Some(tmp.path().join("nope.toml")),
                ..CheckOptions::default()
            },
        );
        assert_eq!(report.items.len(), 2, "{report:?}");
        assert_eq!(report.items[1].level, CheckLevel::Fail);
        assert!(report.items[1].message.contains("读取失败"), "{report:?}");

        // 入口脚本缺失
        std::fs::remove_file(dir.join("main.rhai")).unwrap();
        let report = check(&dir, CheckOptions::default());
        assert!(report.has_errors(), "{report:?}");
        assert!(
            report
                .items
                .iter()
                .any(|item| item.message.contains("main.rhai 读取失败")),
            "{report:?}"
        );
        assert!(
            !report
                .items
                .iter()
                .any(|item| item.message.contains("脚本编译")),
            "入口读不出就不再往下查: {report:?}"
        );
    }

    #[test]
    fn check_fails_on_a_handler_that_is_not_defined() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("demo");
        scaffold(&dir);
        std::fs::write(
            dir.join("main.rhai"),
            "fn plugin_init() { register_command(\"hello\", \"nope\"); }\n",
        )
        .unwrap();
        let report = check(&dir, CheckOptions::default());
        let failures: Vec<&str> = report
            .items
            .iter()
            .filter(|item| item.level == CheckLevel::Fail)
            .map(|item| item.message.as_str())
            .collect();
        assert_eq!(
            failures,
            [
                "register_* handler 校验: register_command 的 handler \"nope\" 在脚本中无同名顶层 fn（登记时会报错）"
            ]
        );
        assert_eq!(report.summary(), "check 结果: 1 项失败, 1 项警告");
    }

    #[test]
    fn check_uses_the_host_descriptor_to_spell_permissions() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("demo");
        scaffold(&dir);
        let manifest = tmp.path().join("pluginkit-host.toml");
        std::fs::write(&manifest, "[[permissions]]\nname = \"platform\"\n").unwrap();
        std::fs::write(
            dir.join("plugin.kdl"),
            "id \"demo\"\nname \"demo\"\npermissions \"platform\"\n",
        )
        .unwrap();
        // 向上找到的描述文件：宿主登记的权限算已知，并写明出自哪份描述文件
        let report = check(&dir, CheckOptions::default());
        assert!(
            report.items[1].message.contains("1 项宿主登记，见 "),
            "{report:?}"
        );

        // 写错的权限：描述文件也不认识它，提示最接近的拼写
        std::fs::write(
            dir.join("plugin.kdl"),
            "id \"demo\"\nname \"demo\"\npermissions \"platfrom\"\n",
        )
        .unwrap();
        let report = check(&dir, CheckOptions::default());
        let warns: Vec<&str> = report
            .items
            .iter()
            .filter(|item| item.level == CheckLevel::Warn)
            .map(|item| item.message.as_str())
            .collect();
        assert!(
            warns
                .iter()
                .any(|w| w.contains("未知权限") && w.contains("platfrom")),
            "{warns:?}"
        );
        assert!(
            warns
                .iter()
                .any(|w| w.contains("\"platfrom\" → \"platform\"?")),
            "{warns:?}"
        );
        // 临时补登记后不再算未知
        let report = check(
            &dir,
            CheckOptions {
                known_permissions: vec!["platfrom".into()],
                ..CheckOptions::default()
            },
        );
        assert!(
            !report
                .items
                .iter()
                .any(|item| item.message.contains("未知权限")),
            "{report:?}"
        );
        // 显式指定的描述文件优先于向上找到的；它读不出就是失败项
        let report = check(
            &dir,
            CheckOptions {
                host_file: Some(tmp.path().join("elsewhere.toml")),
                ..CheckOptions::default()
            },
        );
        assert!(report.has_errors(), "{report:?}");
    }

    #[test]
    fn extension_kinds_are_checked_against_the_descriptor() {
        let descriptor = HostDescriptor::parse(
            r#"
[[extension_kinds]]
name = "route"
permissions = ["library", "ui"]

[[extension_kinds]]
name = "tool"
permission = "commands"
opts_schema = { type = "object", properties = { size = { type = "integer" } } }
"#,
        )
        .unwrap();
        assert_eq!(descriptor.extension_kinds[1].permissions(), ["commands"]);
        let script = r#"
    fn a() { register_extension("route", "games", "f", #{}); }
    fn b() { register_extension("tool", "t", "f", #{ size: 3 }); }
    fn c() { register_extension("nope", "x", "f", #{}); }
    fn d() { unregister_extension("route", "games"); }
"#;
        let mut issues = scan_contract_issues(script, &descriptor, &requested(&["commands"]));
        issues.sort();
        assert_eq!(
            issues,
            [
                (false, "register_extension 的种类 \"nope\" 不在宿主描述文件声明的种类里（声明: [\"route\", \"tool\"]）".to_string()),
                (true, "扩展点种类 \"route\" 需要权限 [\"library\", \"ui\"]，清单没申请".to_string()),
            ]
        );
        // 清单都申请了就只剩写错的那一条
        let issues = scan_contract_issues(
            script,
            &descriptor,
            &requested(&["commands", "library", "ui"]),
        );
        assert_eq!(issues.len(), 1);
        assert!(!issues[0].0);
    }

    #[test]
    fn called_string_args_takes_first_literal_of_each_call() {
        let text = strip_src(
            r#"
                // task_run("commented", #{})
                fn a() { task_run("http", #{ url: "x(" }); }
                fn b() { task_run ("cdn", #{}, "tag"); my_task_run("nope", #{}); }
                fn c() { host_call("library_selected", #{ name: "task_run(\"x\")" }); }
            "#,
            true,
        );
        assert_eq!(called_string_args(&text, "task_run"), ["http", "cdn"]);
        assert_eq!(called_string_args(&text, "host_call"), ["library_selected"]);
        assert!(called_string_args(&text, "nope").is_empty());
    }

    #[test]
    fn contract_issues_split_certain_errors_from_soft_ones() {
        let d = HostDescriptor::parse(DESCRIPTOR).unwrap();
        let ok = r#"
            fn a() { task_run("http", #{}); }
            fn b() { host_call("library_selected", #{}); }
            fn init() { register_hook("game_started", "on"); register_hook("ui_event", "ui"); }
            fn tree() { #{ type: "x_game_canvas", id: "c" }; }
        "#;
        assert!(scan_contract_issues(&strip_src(ok, true), &d, &requested(&["chrome"])).is_empty());
        // 宿主给 x_* 节点声明了权限、清单没申请：必然画出占位
        let ungranted = scan_contract_issues(&strip_src(ok, true), &d, &requested(&[]));
        assert!(
            ungranted
                .iter()
                .any(|(e, m)| *e && m.contains(r#""x_game_canvas" 节点需要 "chrome" 权限"#))
        );

        let bad = r#"
            fn a() { task_run("cdn", #{}); task_run("cdn", #{}); }
            fn b() { host_call("nope", #{}); }
            fn init() { register_hook("game_startedd", "on"); }
            fn tree() { #{ type: "x_ghost", id: "g" }; }
        "#;
        let issues = scan_contract_issues(&strip_src(bad, true), &d, &requested(&[]));
        let hard: Vec<&str> = issues
            .iter()
            .filter(|(e, _)| *e)
            .map(|(_, m)| m.as_str())
            .collect();
        assert_eq!(hard.len(), 2, "cdn 重复调用只报一次: {hard:?}");
        assert!(hard.iter().any(|m| m.contains(r#""cdn""#)));
        assert!(hard.iter().any(|m| m.contains("不在宿主声明的任务类型里")));
        assert!(hard.iter().any(|m| m.contains(r#""nope""#)));
        let soft: Vec<&str> = issues
            .iter()
            .filter(|(e, _)| !*e)
            .map(|(_, m)| m.as_str())
            .collect();
        assert_eq!(soft.len(), 2, "{soft:?}");
        assert!(soft.iter().any(|m| m.contains("game_startedd")));
        assert!(soft.iter().any(|m| m.contains("x_ghost")));
    }

    #[test]
    fn host_mismatch_separates_certain_refusals_from_unverifiable_ones() {
        let host = HostDescriptor::parse("id = \"anyemu\"\nversion = \"0.4.2\"\n").unwrap();
        let plugin = |host: Option<&str>, min: Option<&str>| PluginManifest {
            host: host.map(str::to_string),
            min_host_version: min.map(str::to_string),
            ..PluginManifest::default()
        };
        assert!(host_mismatch(&plugin(None, None), &host).is_none());
        assert!(host_mismatch(&plugin(Some("anyemu"), Some("0.4.2")), &host).is_none());
        assert!(matches!(
            host_mismatch(&plugin(Some("other"), None), &host),
            Some(HostMismatchKind::Certain(_))
        ));
        assert!(matches!(
            host_mismatch(&plugin(Some("anyemu"), Some("0.4.3")), &host),
            Some(HostMismatchKind::Certain(_))
        ));
        // 描述文件没写 id / version：运行期只告警
        let bare = HostDescriptor::default();
        assert!(matches!(
            host_mismatch(&plugin(Some("anyemu"), None), &bare),
            Some(HostMismatchKind::Unverifiable(_))
        ));
    }

    #[test]
    fn hook_event_permission_is_a_certain_error() {
        let d = HostDescriptor::parse(DESCRIPTOR).unwrap();
        let text = strip_src(
            r#"fn init() { register_hook("session_started", "on"); }"#,
            true,
        );
        let issues = scan_contract_issues(&text, &d, &requested(&["hooks"]));
        assert_eq!(
            issues,
            [(
                true,
                "hook 事件 \"session_started\" 需要 \"library\" 权限，清单没申请".to_string()
            )]
        );
        assert!(scan_contract_issues(&text, &d, &requested(&["hooks", "library"])).is_empty());
    }

    #[test]
    fn task_kind_permission_is_a_certain_error() {
        let d = HostDescriptor::parse(DESCRIPTOR).unwrap();
        let text = strip_src(r#"fn a() { task_run("launch", #{}); }"#, true);
        let denied = scan_contract_issues(&text, &d, &requested(&["tasks"]));
        assert!(
            denied
                .iter()
                .any(|(e, m)| *e && m.contains(r#""launch" 需要 "library" 权限"#))
        );
        assert!(scan_contract_issues(&text, &d, &requested(&["library"])).is_empty());
    }

    #[test]
    fn register_scan_checks_the_handler_position_of_each_register_fn() {
        let defined: HashSet<String> = ["go".to_string(), "render".to_string()]
            .into_iter()
            .collect();
        let good = r#"
            const PANEL = register_panel("main", "render", "right");
            fn init() { register_command("go", "go"); register_menu("工具/清理", "go"); }
        "#;
        assert!(scan_register_issues(&strip_src(good, true), &defined).is_empty());
        // handler 位置的字面量没有同名 fn；注释里的登记不算
        let bad = r#"
            // register_command("x", "nope");
            fn init() {
                register_command("a", "gone");
                register_modal("m", "标题", "opener");
                register_hook("startup", fn_var);
            }
        "#;
        let issues = scan_register_issues(&strip_src(bad, true), &defined);
        assert_eq!(issues.len(), 2, "{issues:?}");
        assert!(issues[0].contains("register_command") && issues[0].contains(r#""gone""#));
        assert!(issues[1].contains("register_modal") && issues[1].contains(r#""opener""#));
    }

    #[test]
    fn edit_distance_counts_adjacent_transposition_as_one() {
        assert_eq!(edit_distance("platfrom", "platform"), 1);
        assert_eq!(edit_distance("stoarge", "storage"), 1);
        assert_eq!(edit_distance("storage", "storage"), 0);
        assert_eq!(edit_distance("", "ab"), 2);
        assert!(edit_distance("install", "platform") > 1);
    }

    #[test]
    fn spelling_with_host_descriptor_is_exact() {
        let host = descriptor(
            "docs/plugin-system/pluginkit-host.toml",
            &["platform", "install"],
        );
        // 宿主登记的权限：通过，并说明来源
        let spelling = spell_permissions(&perms(&["ui", "platform", "install"]), Some(&host), &[]);
        assert!(spelling.warnings.is_empty(), "{spelling:?}");
        assert_eq!(
            spelling.line,
            "权限拼写（3 项全部已知：1 项内置，2 项宿主登记，见 docs/plugin-system/pluginkit-host.toml）"
        );
        // 全是内置权限时不提描述文件（与旧输出一致）
        let spelling = spell_permissions(&perms(&["ui"]), Some(&host), &[]);
        assert_eq!(spelling.line, "权限拼写（1 项全部已知）");

        // 描述文件也不认识的才是未知权限，并提示最接近的拼写
        let spelling = spell_permissions(&perms(&["platfrom", "stoarge"]), Some(&host), &[]);
        assert!(spelling.warnings[0].contains("未知权限"), "{spelling:?}");
        assert!(spelling.warnings[0].contains("platfrom, stoarge"));
        assert!(
            spelling.warnings[1..]
                .iter()
                .any(|w| w.contains("\"platfrom\" → \"platform\"?"))
        );
        assert!(
            spelling.warnings[1..]
                .iter()
                .any(|w| w.contains("\"stoarge\" → \"storage\"?"))
        );
    }

    #[test]
    fn spelling_without_descriptor_says_so_instead_of_warning() {
        // 非内置权限：如实说「未校验」，不当告警
        let spelling = spell_permissions(&perms(&["ui", "platform"]), None, &[]);
        assert!(spelling.warnings.is_empty(), "{spelling:?}");
        assert!(spelling.line.contains("1 项已知"), "{}", spelling.line);
        assert!(spelling.line.contains("platform 不是内置权限"));
        assert!(spelling.line.contains("--host"));
        // 内置权限的拼写错误仍然抓得住
        let spelling = spell_permissions(&perms(&["stoarge"]), None, &[]);
        assert_eq!(
            spelling.warnings,
            ["疑似拼写错误（启发式，误报可忽略）: \"stoarge\" → \"storage\"?"]
        );
        // 临时补登记的已知权限
        let spelling = spell_permissions(&perms(&["platform"]), None, &["platform".into()]);
        assert!(spelling.warnings.is_empty());
        assert_eq!(
            spelling.line,
            "权限拼写（1 项全部已知：0 项内置，1 项手工登记）"
        );
    }
}
