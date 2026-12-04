//! UI 描述树协议：插件脚本产出 object map，宿主解析为类型化 `UiNode`。
//!
//! 协议约定（见 docs/plugin-system/design/architecture.md §2.2）：
//! - 每个节点是 `#{ type: "...", ...属性 }`；
//! - 可交互控件必须带 `id`，事件回投约定 `register_hook("ui_event", ...)`，
//!   payload = `#{ panel, control, kind, value }`（节点声明了 `data` 时
//!   追加 `data` 键原样带回）；
//! - 未知 type 视为插件错误（协议从紧，避免静默渲染错）；唯一例外是
//!   `x_` 前缀命名空间——宿主私有控件，归一为 [`UiNode::Custom`] 透传，
//!   渲染期查宿主注册的渲染器（roadmap §4.1）。

use serde_json::Value;

/// UI 事件：宿主渲染器 → 插件 `on_ui_event` 钩子。
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct UiEvent {
    /// 面板 id。
    pub panel: String,
    /// 控件 id。
    pub control: String,
    pub kind: UiEventKind,
    /// 控件节点可选 `data` 属性的原样回投（任意 JSON：object/array/标量）。
    /// 脚本据此携带业务上下文（如列表下标对应的记录 id），不必再
    /// `sub_string`+`parse_int` 反解 `"{id}-{i}"` 式的控件 id。
    /// None 时整键省略：旧 payload 形态逐字节不变，旧插件零感知。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(tag = "kind", content = "value")]
pub enum UiEventKind {
    Click,
    /// 开关切换，携带新状态。
    Toggle(bool),
    /// 选择/输入变化，携带新值（select 为选项 **value**——字符串数组的旧
    /// 形态下 value=label，语义与旧版一致；input 为文本）。
    Change(String),
    /// 滑杆变化，携带新数值。
    Slide(f64),
    /// 请求打开插件声明的 modal（宿主拦截，不转发 ui_event 钩子）。
    OpenModal(String),
}

/// 交叉轴对齐（描述树 v1.4 布局属性）：stack 主轴外的对齐方式。缺省
/// 保持历史行为（hstack 居中 / vstack 拉伸），不破坏旧插件。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum UiAlign {
    Start,
    Center,
    End,
}

impl UiAlign {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "start" => Some(Self::Start),
            "center" => Some(Self::Center),
            "end" => Some(Self::End),
            _ => None,
        }
    }
}

/// 图片适配模式（描述树 v1.5）：渲染层映射 gpui ObjectFit。独立枚举
/// 是因为 gpui 的 ObjectFit 没实现 UiNode 派生所需的 Debug/Clone/PartialEq。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum UiObjectFit {
    Contain,
    Cover,
    Fill,
    ScaleDown,
}

/// 主轴分布（描述树 v1.5 布局属性）：stack 主轴方向的排布。缺省
/// start（历史行为）——right/center/between 直接对应 gpui 的
/// justify_end/justify_center/justify_between，免掉 spacer 拼凑。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum UiJustify {
    Start,
    Center,
    End,
    Between,
}

impl UiJustify {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "start" => Some(Self::Start),
            "center" => Some(Self::Center),
            "end" => Some(Self::End),
            "between" => Some(Self::Between),
            _ => None,
        }
    }
}

/// 容器的留白：`vstack` / `hstack` 的内边距（`padding`）或外边距（`margin`）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum UiSpacing {
    /// 宿主主题的标准值（脚本写 `true`；内边距看 `Theme::padding`，外边距看
    /// `Theme::margin`）。
    Theme,
    /// 脚本给的像素数。
    Px(f32),
}

impl UiSpacing {
    /// 实际用的像素数；`theme_value` 是宿主主题里对应的标准值。
    pub fn px(&self, theme_value: f32) -> f32 {
        match self {
            Self::Theme => theme_value,
            Self::Px(px) => *px,
        }
    }
}

/// 类型化 UI 节点。控件集一期从紧（够写设置页/信息面板/小型工具页）。
#[derive(Debug, Clone, PartialEq)]
pub enum UiNode {
    VStack {
        gap: f32,
        /// 交叉轴（水平）对齐：start/center/end，缺省拉伸（历史行为）。
        align: Option<UiAlign>,
        /// 主轴（垂直）分布：start/center/end/between，缺省 start（历史行为）。
        justify: Option<UiJustify>,
        /// 四边内边距。None = 没有（历史行为）。
        padding: Option<UiSpacing>,
        /// 四边外边距。None = 没有（历史行为）。
        margin: Option<UiSpacing>,
        children: Vec<UiNode>,
    },
    HStack {
        gap: f32,
        /// 交叉轴（垂直）对齐：缺省居中（历史行为）。
        align: Option<UiAlign>,
        /// 主轴（水平）分布：缺省 start（历史行为）。
        justify: Option<UiJustify>,
        /// 主轴放不下时换行（flex_wrap）——自然宽 item 的 chips 行用。
        wrap: bool,
        /// 四边内边距。None = 没有（历史行为）。
        padding: Option<UiSpacing>,
        /// 四边外边距。None = 没有（历史行为）。
        margin: Option<UiSpacing>,
        children: Vec<UiNode>,
    },
    Text {
        text: String,
        /// 次要文字（弱化色）。
        muted: bool,
        /// 强调（粗体/大号）。
        strong: bool,
        /// 字号覆盖（px）。None = 默认（普通 13 / strong 15）。
        size: Option<f32>,
        /// 水平对齐："left"/"center"/"right"（gpui text_left/center/right）。
        align: Option<UiAlign>,
        /// 单行截断加省略号（gpui truncate）——长游戏名/路径用。
        truncate: bool,
    },
    Button {
        id: String,
        label: String,
        /// "primary" | "danger" | 默认。
        kind: ButtonKind,
        disabled: bool,
        /// 点击请求打开本插件声明的 modal（宿主拦截 OpenModal 事件）。
        opens_modal: Option<String>,
        /// 点击回投时随 UiEvent.data 原样带回的业务数据（任意 JSON 值）。
        data: Option<Value>,
    },
    Toggle {
        id: String,
        label: Option<String>,
        checked: bool,
    },
    Select {
        id: String,
        /// 统一存 (value, label)。脚本传字符串数组时 value=label（旧形态
        /// 语义零变化）；传 `[{value, label}]` 对象数组时事件回投 value、
        /// 界面显示 label——中文 label 做存储键不再难用。
        options: Vec<(String, String)>,
        /// 当前选中项（按 **value** 匹配，不按显示文本）。
        selected: Option<String>,
    },
    Input {
        id: String,
        value: String,
        placeholder: String,
    },
    Slider {
        id: String,
        value: f64,
        min: f64,
        max: f64,
    },
    /// 可滚动纵向列表。
    List {
        children: Vec<UiNode>,
    },
    /// 卡片容器：圆角面板（panel 底 + hairline 描边 + 内边距），悬停时
    /// 描边转强调色。grow=true 时 flex_1 占满主轴剩余空间（网格等分）。
    Card {
        grow: bool,
        children: Vec<UiNode>,
    },
    /// 小标签（chip）：圆角胶囊、小字号，tone=accent 用强调色。
    Chip {
        text: String,
        tone: String,
    },
    /// 滚动区包装：children 渲染进纵向滚动容器（带滚动条 overlay）。
    /// 有状态控件——句柄按 `id` 跨帧保持；`max_height` 可选（页面级
    /// 内容不设则撑满可用空间）。
    Scroll {
        id: String,
        max_height: Option<f32>,
        children: Vec<UiNode>,
    },
    /// 本地图片（刮削预览等；path 为本地文件路径）。宽高都做上限约束
    /// （gpui Img 的布局框默认按图片原始像素撑开——只限宽会留出巨大
    /// 空白框），object_fit 按比例适配框内。
    Image {
        path: String,
        max_width: f32,
        max_height: f32,
        /// 填满容器宽（w_full + 固定高 = max_height）：磁贴封面用——
        /// 搭配 object_fit="cover" 即 CSS `object-fit: cover; width: 100%`。
        fill: bool,
        /// 缺省 ScaleDown（历史行为：小图不放大）。fill 磁贴常用 "cover"
        /// 裁切对齐。
        object_fit: Option<UiObjectFit>,
    },
    /// 进度条（批量任务进度展示）。label 可选，显示在条上方。
    Progress {
        value: f64,
        min: f64,
        max: f64,
        label: Option<String>,
    },
    /// 均分网格容器（roadmap §3 v1.2）。gpui/taffy 无原生 grid 布局，
    /// 渲染层用「每列数个 children 一行、行内等分」模拟（见 render::grid_rows）。
    /// columns 在解析层钳制 1..=12，防脚本乱填导致布局退化。
    Grid {
        columns: u32,
        /// 格间距（px）。None = 主题 gap_lg 档（历史行为，8px）。
        gap: Option<f32>,
        children: Vec<UiNode>,
    },
    /// 可点击条目（整行 hover 高亮，click 回投 Click + data；进导航表，
    /// 手柄 confirm 携同一载荷）。替代按钮 id 内嵌索引反解的 hack。
    /// `fit=true` 时不强制 `w_full`——自然宽（内容撑开），chips 行 /
    /// 居中翻页行用；缺省拉伸保持历史行为。
    Item {
        id: String,
        /// 点击回投时随 UiEvent.data 原样带回的业务数据（任意 JSON 值）。
        data: Option<Value>,
        /// 自然宽（不 w_full）。
        fit: bool,
        children: Vec<UiNode>,
    },
    /// 装饰性图标：按名渲染 gpui-kit 内置 Lucide 集。名字非法渲染空占位
    /// 不报错——图标缺失不该让整个面板渲染失败。
    Icon {
        name: String,
        /// 边长（px），缺省 14（与 dock 图标按钮同档）。
        size: f32,
    },
    /// 选项卡容器（描述树 v1.3）。tabs 数组每项 {label, children}，label
    /// 必填；`active` 只作首次初值——激活态实体按 `tabs:{panel}:{id}` 存
    /// 桥，实体已有激活态时以实体为准（同 input「树是初值不是每帧真源」
    /// 的既有约定：脚本 ui_refresh 重渲染不会把用户的 tab 切换冲回初值）。
    Tabs {
        id: String,
        /// (label, children) 逐项；点击头回投 `Change(label)`，脚本可据此
        /// 同步状态，不处理也不影响本地切换。
        tabs: Vec<(String, Vec<UiNode>)>,
        active: Option<usize>,
    },
    /// 多行输入（描述树 v1.3）。事件语义与 input 完全一致（Change 回投
    /// 文本、树值只作初值的双写防冲）；rows 钳制 2..=12（1 行没有多行
    /// 意义、超大值撑爆面板）。
    TextArea {
        id: String,
        value: String,
        placeholder: String,
        rows: u32,
    },
    /// chip 专用容器（描述树 v1.3）。children 必须全是 chip（解析层校验，
    /// 折叠计数与「+N tone 跟随最后一个可见 chip」只对 chip 成立）；超出
    /// max_visible（钳 1..=20，缺省 3）折叠为一个 +N chip，点击本地展开
    /// /再点收起——展开态按 id 跨帧保持，所以必须有 id。
    ChipRow {
        id: String,
        max_visible: u32,
        children: Vec<UiNode>,
    },
    /// 宿主私有控件（`x_` 前缀命名空间，roadmap §4.1）。解析层只搬运
    /// 不校验：attrs 保留原始 object map（含 type），语义由宿主渲染器
    /// 定义；渲染期查宿主注册表，未注册画错误占位。
    Custom {
        ty: String,
        /// 节点声明的 id（有则解析出：事件回投需要稳定控件 id）。
        id: Option<String>,
        attrs: Value,
    },
    Spacer {
        size: Option<f32>,
    },
    Divider,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ButtonKind {
    #[default]
    Default,
    Primary,
    Danger,
}

#[derive(Debug, thiserror::Error)]
#[error("UI 描述树非法 [{path}]: {message}")]
pub struct TreeError {
    /// 定位串，如 `children[2].type`。
    pub path: String,
    pub message: String,
}

const KNOWN_TYPES: &[&str] = &[
    "vstack",
    "hstack",
    "text",
    "button",
    "toggle",
    "select",
    "input",
    "slider",
    "list",
    "image",
    "progress",
    "spacer",
    "divider",
    "scroll",
    "card",
    "chip",
    "grid",
    "item",
    "icon",
    "tabs",
    "text_area",
    "chip_row",
];

/// 把脚本返回的 JSON（rhai object map 转换而来）解析为类型化树。
pub fn parse_tree(v: &Value) -> Result<UiNode, TreeError> {
    parse_node(v, "$")
}

/// 解析 select 的 options：接受两种形态——字符串数组（旧行为，value=label）
/// 或 `[{value, label}]` 对象数组，统一归一为 (value, label)。
/// 两形态不可混用：混用时「事件值是显示文本还是 value」在同一控件内语义
/// 分裂，静默归一会产出插件读不懂的事件，从紧报错。
fn parse_select_options(
    options: Option<&Value>,
    node_path: &str,
) -> Result<Vec<(String, String)>, TreeError> {
    let err = |message: String, path: String| TreeError { path, message };
    let Some(v) = options else {
        return Ok(Vec::new()); // 无 options 与旧版一致：空选项组
    };
    let Value::Array(arr) = v else {
        return Err(err(
            "options 必须是数组（字符串数组或 [{value, label}] 对象数组）".into(),
            format!("{node_path}.options"),
        ));
    };
    // 形态由首元素判定，之后逐元素校验同形态（None = 尚未判定）。
    let mut string_form: Option<bool> = None;
    let mut out = Vec::with_capacity(arr.len());
    for (i, el) in arr.iter().enumerate() {
        let el_path = format!("{node_path}.options[{i}]");
        match el {
            Value::String(s) => {
                if string_form == Some(false) {
                    return Err(err(
                        "options 的字符串形态与 {value, label} 对象形态不可混用".into(),
                        el_path,
                    ));
                }
                string_form = Some(true);
                // 旧形态：显示文本即值，事件 payload 与历史版本一致
                out.push((s.clone(), s.clone()));
            }
            Value::Object(map) => {
                if string_form == Some(true) {
                    return Err(err(
                        "options 的字符串形态与 {value, label} 对象形态不可混用".into(),
                        el_path,
                    ));
                }
                string_form = Some(false);
                let value = map.get("value").and_then(Value::as_str).ok_or_else(|| {
                    err(
                        "select 选项对象缺少字符串 \"value\" 字段".into(),
                        el_path.clone(),
                    )
                })?;
                let label = map.get("label").and_then(Value::as_str).ok_or_else(|| {
                    err("select 选项对象缺少字符串 \"label\" 字段".into(), el_path)
                })?;
                out.push((value.to_string(), label.to_string()));
            }
            _ => {
                return Err(err(
                    "options 元素必须是字符串或 {value, label} 对象".into(),
                    el_path,
                ));
            }
        }
    }
    Ok(out)
}

fn parse_node(v: &Value, path: &str) -> Result<UiNode, TreeError> {
    let err = |message: &str, path: &str| TreeError {
        path: path.to_string(),
        message: message.to_string(),
    };
    let Value::Object(map) = v else {
        return Err(err("节点必须是 object map", path));
    };
    let ty = map
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| err("缺少 \"type\" 字段", path))?;

    let children =
        |map: &serde_json::Map<String, Value>, path: String| -> Result<Vec<UiNode>, TreeError> {
            match map.get("children") {
                None => Ok(Vec::new()),
                Some(Value::Array(arr)) => arr
                    .iter()
                    .enumerate()
                    .map(|(i, c)| parse_node(c, &format!("{path}.children[{i}]")))
                    .collect(),
                Some(_) => Err(err("children 必须是数组", &path)),
            }
        };

    let opt_f32 = |key: &str| map.get(key).and_then(Value::as_f64).map(|f| f as f32);
    let opt_str = |key: &str| map.get(key).and_then(Value::as_str).map(str::to_string);

    match ty {
        "vstack" | "hstack" => {
            let kids = children(map, path.to_string())?;
            let gap = opt_f32("gap").unwrap_or(8.0);
            let align = match opt_str("align").as_deref() {
                None | Some("") => None,
                Some(s) => match UiAlign::parse(s) {
                    Some(a) => Some(a),
                    None => {
                        return Err(err("align 只接受 \"start\"/\"center\"/\"end\"", path));
                    }
                },
            };
            let justify = match opt_str("justify").as_deref() {
                None | Some("") => None,
                Some(s) => match UiJustify::parse(s) {
                    Some(j) => Some(j),
                    None => {
                        return Err(err(
                            "justify 只接受 \"start\"/\"center\"/\"end\"/\"between\"",
                            path,
                        ));
                    }
                },
            };
            // padding / margin：像素数，或 true 表示宿主主题的标准值
            let spacing = |key: &str| -> Result<Option<UiSpacing>, TreeError> {
                match map.get(key) {
                    None | Some(Value::Bool(false)) | Some(Value::Null) => Ok(None),
                    Some(Value::Bool(true)) => Ok(Some(UiSpacing::Theme)),
                    Some(v) if v.is_number() => {
                        Ok(Some(UiSpacing::Px(v.as_f64().unwrap_or_default() as f32)))
                    }
                    Some(_) => Err(err(
                        &format!("{key} 只接受像素数或 true（宿主的标准值）"),
                        path,
                    )),
                }
            };
            let padding = spacing("padding")?;
            let margin = spacing("margin")?;
            if ty == "vstack" {
                Ok(UiNode::VStack {
                    gap,
                    align,
                    justify,
                    padding,
                    margin,
                    children: kids,
                })
            } else {
                Ok(UiNode::HStack {
                    gap,
                    align,
                    justify,
                    wrap: map.get("wrap").and_then(Value::as_bool).unwrap_or(false),
                    padding,
                    margin,
                    children: kids,
                })
            }
        }
        "list" => Ok(UiNode::List {
            children: children(map, path.to_string())?,
        }),
        "scroll" => {
            let kids = children(map, path.to_string())?;
            // 从紧：滚动区是有状态控件（句柄按 id 跨帧保持），必须有稳定 id
            let id = opt_str("id").ok_or_else(|| err("scroll 需要 id", path))?;
            Ok(UiNode::Scroll {
                id,
                max_height: opt_f32("max_height"),
                children: kids,
            })
        }
        "text" => {
            let align = match opt_str("align").as_deref() {
                None | Some("") => None,
                Some(s) => match UiAlign::parse(s) {
                    Some(a) => Some(a),
                    None => {
                        return Err(err(
                            "text 的 align 只接受 \"left\"/\"center\"/\"right\"",
                            path,
                        ));
                    }
                },
            };
            Ok(UiNode::Text {
                text: map
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                muted: map.get("muted").and_then(Value::as_bool).unwrap_or(false),
                strong: map.get("strong").and_then(Value::as_bool).unwrap_or(false),
                size: opt_f32("size"),
                align,
                truncate: map
                    .get("truncate")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            })
        }
        "card" => Ok(UiNode::Card {
            grow: map.get("grow").and_then(Value::as_bool).unwrap_or(false),
            children: children(map, path.to_string())?,
        }),
        "chip" => Ok(UiNode::Chip {
            text: map
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            tone: map
                .get("tone")
                .and_then(Value::as_str)
                .unwrap_or("muted")
                .to_string(),
        }),
        "button" => {
            let id = opt_str("id").ok_or_else(|| err("button 需要 id", path))?;
            let label = opt_str("label").unwrap_or_else(|| id.clone());
            let kind = match map.get("kind").and_then(Value::as_str) {
                Some("primary") => ButtonKind::Primary,
                Some("danger") => ButtonKind::Danger,
                _ => ButtonKind::Default,
            };
            Ok(UiNode::Button {
                id,
                label,
                kind,
                disabled: map
                    .get("disabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                opens_modal: opt_str("opens_modal"),
                // data 接受任意 JSON 值（object/array/标量都行）：它是业务
                // 透传字段，解析层只搬运不校验内容，校验反而限制脚本表达。
                data: map.get("data").cloned(),
            })
        }
        "toggle" => Ok(UiNode::Toggle {
            id: opt_str("id").ok_or_else(|| err("toggle 需要 id", path))?,
            label: opt_str("label"),
            checked: map.get("checked").and_then(Value::as_bool).unwrap_or(false),
        }),
        "select" => {
            let id = opt_str("id").ok_or_else(|| err("select 需要 id", path))?;
            let options = parse_select_options(map.get("options"), path)?;
            Ok(UiNode::Select {
                id,
                options,
                selected: opt_str("selected"),
            })
        }
        "input" => Ok(UiNode::Input {
            id: opt_str("id").ok_or_else(|| err("input 需要 id", path))?,
            value: opt_str("value").unwrap_or_default(),
            placeholder: opt_str("placeholder").unwrap_or_default(),
        }),
        "slider" => {
            let id = opt_str("id").ok_or_else(|| err("slider 需要 id", path))?;
            let min = map.get("min").and_then(Value::as_f64).unwrap_or(0.0);
            let max = map.get("max").and_then(Value::as_f64).unwrap_or(100.0);
            Ok(UiNode::Slider {
                id,
                value: map.get("value").and_then(Value::as_f64).unwrap_or(min),
                min,
                max,
            })
        }
        "image" => {
            let object_fit = match opt_str("object_fit").as_deref() {
                None | Some("") => None,
                Some("cover") => Some(UiObjectFit::Cover),
                Some("contain") => Some(UiObjectFit::Contain),
                Some("fill") => Some(UiObjectFit::Fill),
                Some("scaledown") => Some(UiObjectFit::ScaleDown),
                Some(_) => {
                    return Err(err(
                        "image 的 object_fit 只接受 \"cover\"/\"contain\"/\"fill\"/\"scaledown\"",
                        path,
                    ));
                }
            };
            Ok(UiNode::Image {
                path: opt_str("path").ok_or_else(|| err("image 需要 path", path))?,
                max_width: opt_f32("max_width").unwrap_or(240.0),
                max_height: opt_f32("max_height").unwrap_or(180.0),
                fill: map.get("fill").and_then(Value::as_bool).unwrap_or(false),
                object_fit,
            })
        }
        "progress" => Ok(UiNode::Progress {
            value: map.get("value").and_then(Value::as_f64).unwrap_or(0.0),
            min: map.get("min").and_then(Value::as_f64).unwrap_or(0.0),
            max: map.get("max").and_then(Value::as_f64).unwrap_or(100.0),
            label: opt_str("label"),
        }),
        "grid" => {
            // columns 钳制 1..=12：0 列无意义、超大列数一行挤不下导致布局
            // 退化，都在解析层拦下（防脚本乱填）。缺省 2（最常见的卡片网格）。
            let columns = map
                .get("columns")
                .and_then(Value::as_u64)
                .unwrap_or(2)
                .clamp(1, 12) as u32;
            Ok(UiNode::Grid {
                columns,
                gap: opt_f32("gap"),
                children: children(map, path.to_string())?,
            })
        }
        "item" => {
            // 从紧：item 是可点击控件，事件回投必须能定位，必须有 id
            let id = opt_str("id").ok_or_else(|| err("item 需要 id", path))?;
            Ok(UiNode::Item {
                id,
                // 同 button.data：业务透传字段，解析层只搬运不校验
                data: map.get("data").cloned(),
                fit: map.get("fit").and_then(Value::as_bool).unwrap_or(false),
                children: children(map, path.to_string())?,
            })
        }
        "tabs" => {
            // 从紧：tabs 是有状态控件（激活态按 id 跨帧保持），必须有稳定 id
            let id =
                opt_str("id").ok_or_else(|| err("tabs 需要 id（激活态按 id 跨帧保持）", path))?;
            let items = match map.get("tabs") {
                Some(Value::Array(arr)) => {
                    let mut out = Vec::with_capacity(arr.len());
                    for (i, el) in arr.iter().enumerate() {
                        let item_path = format!("{path}.tabs[{i}]");
                        let Value::Object(item) = el else {
                            return Err(err(
                                "tabs 每项必须是 {{label, children}} 对象",
                                &item_path,
                            ));
                        };
                        // label 必填：tab 头显示文本与 Change 回投值都来自它，
                        // 缺了没有合理缺省（空 label 头不可见）
                        let Some(label) = item.get("label").and_then(Value::as_str) else {
                            return Err(err("tab 项缺少字符串 \"label\" 字段", &item_path));
                        };
                        let kids = match item.get("children") {
                            None => Vec::new(),
                            Some(Value::Array(a)) => a
                                .iter()
                                .enumerate()
                                .map(|(j, c)| parse_node(c, &format!("{item_path}.children[{j}]")))
                                .collect::<Result<Vec<_>, _>>()?,
                            Some(_) => {
                                return Err(err("children 必须是数组", &item_path));
                            }
                        };
                        out.push((label.to_string(), kids));
                    }
                    out
                }
                // tabs 数组是本控件的全部内容，缺失/类型不对没有合理缺省
                _ => {
                    return Err(err(
                        "tabs 需要 \"tabs\" 数组（每项 {{label, children}}）",
                        path,
                    ));
                }
            };
            // active 只作初值（见 Tabs 字段注释）；越界值渲染期钳回有效
            // 范围不在解析层报错——tab 数随树增删，解析期定不了合法范围
            Ok(UiNode::Tabs {
                id,
                tabs: items,
                active: map
                    .get("active")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize),
            })
        }
        "text_area" => Ok(UiNode::TextArea {
            id: opt_str("id").ok_or_else(|| err("text_area 需要 id", path))?,
            value: opt_str("value").unwrap_or_default(),
            placeholder: opt_str("placeholder").unwrap_or_default(),
            // rows 钳制 2..=12：1 行没有「多行」意义、超大值会把面板撑爆。
            // 缺省 4（备注/描述类文本的常见可视行数）。
            rows: map
                .get("rows")
                .and_then(Value::as_u64)
                .unwrap_or(4)
                .clamp(2, 12) as u32,
        }),
        "chip_row" => {
            // 从紧：展开态按 id 跨帧保持（+N 折叠语义依赖它），必须有稳定 id
            let id = opt_str("id")
                .ok_or_else(|| err("chip_row 需要 id（展开态按 id 跨帧保持）", path))?;
            // max_visible 钳 1..=20（缺省 3）：0 会把全部 chips 折进 +N
            // （容器恒空无意义），超大值让折叠形同虚设
            let max_visible = map
                .get("max_visible")
                .and_then(Value::as_u64)
                .unwrap_or(3)
                .clamp(1, 20) as u32;
            let kids = children(map, path.to_string())?;
            // children 必须全是 chip：折叠计数与「+N tone 跟随最后一个可见
            // chip」的语义只对 chip 成立，混入其他类型是脚本错误，从紧报
            // 错且 path 指到混入项
            for (i, c) in kids.iter().enumerate() {
                if !matches!(c, UiNode::Chip { .. }) {
                    return Err(err(
                        "chip_row 的 children 只能是 chip 节点（混入其他类型破坏折叠语义）",
                        &format!("{path}.children[{i}]"),
                    ));
                }
            }
            Ok(UiNode::ChipRow {
                id,
                max_visible,
                children: kids,
            })
        }
        "icon" => Ok(UiNode::Icon {
            name: opt_str("name").unwrap_or_default(),
            size: opt_f32("size").unwrap_or(14.0),
        }),
        "spacer" => Ok(UiNode::Spacer {
            size: opt_f32("size"),
        }),
        "divider" => Ok(UiNode::Divider),
        other => {
            // x_ 前缀 = 宿主私有控件命名空间（roadmap §4.1）：解析层不报
            // 「未知控件」，归一为 Custom 透传（attrs 保留原始 object map），
            // 渲染期查宿主注册表；未注册由渲染层画占位而非解析报错——
            // 同一棵树在不同宿主里可渲染性不同，解析层无法判定。
            if other.starts_with("x_") {
                return Ok(UiNode::Custom {
                    ty: other.to_string(),
                    id: opt_str("id"),
                    attrs: Value::Object(map.clone()),
                });
            }
            Err(TreeError {
                path: format!("{path}.type"),
                message: format!(
                    "未知控件类型 {other:?}（支持: {}）。若是宿主私有控件，请改用 x_ 前缀命名（如 x_{other}），由宿主通过 set_node_renderer 注册",
                    KNOWN_TYPES.join(", ")
                ),
            })
        }
    }
}

/// 容器节点的子节点。穷举匹配：以后新增带 children 的节点类型时这里
/// 编译不过，不会漏掉。
fn children_of(node: &UiNode) -> &[UiNode] {
    match node {
        UiNode::VStack { children, .. }
        | UiNode::HStack { children, .. }
        | UiNode::List { children }
        | UiNode::Card { children, .. }
        | UiNode::Scroll { children, .. }
        | UiNode::Grid { children, .. }
        | UiNode::Item { children, .. }
        | UiNode::ChipRow { children, .. } => children,
        UiNode::Text { .. }
        | UiNode::Button { .. }
        | UiNode::Toggle { .. }
        | UiNode::Select { .. }
        | UiNode::Input { .. }
        | UiNode::Slider { .. }
        | UiNode::Chip { .. }
        | UiNode::Image { .. }
        | UiNode::Progress { .. }
        | UiNode::Icon { .. }
        | UiNode::Tabs { .. }
        | UiNode::TextArea { .. }
        | UiNode::Custom { .. }
        | UiNode::Spacer { .. }
        | UiNode::Divider => &[],
    }
}

/// 树里有没有 `image` 节点。
pub(crate) fn has_images(tree: &UiNode) -> bool {
    fn walk(node: &UiNode) -> bool {
        match node {
            UiNode::Image { .. } => true,
            UiNode::Tabs { tabs, .. } => tabs.iter().any(|(_, children)| children.iter().any(walk)),
            other => children_of(other).iter().any(walk),
        }
    }
    walk(tree)
}

/// 就地把树里每个 `image` 节点的路径换成 `map` 的返回值。
pub(crate) fn map_images(tree: &mut UiNode, map: &mut dyn FnMut(&str) -> String) {
    fn walk(node: &mut UiNode, map: &mut dyn FnMut(&str) -> String) {
        match node {
            UiNode::Image { path, .. } => *path = map(path),
            UiNode::Tabs { tabs, .. } => tabs
                .iter_mut()
                .for_each(|(_, children)| children.iter_mut().for_each(|c| walk(c, map))),
            other => {
                for child in children_of_mut(other) {
                    walk(child, map);
                }
            }
        }
    }
    walk(tree, map);
}

fn children_of_mut(node: &mut UiNode) -> &mut [UiNode] {
    match node {
        UiNode::VStack { children, .. }
        | UiNode::HStack { children, .. }
        | UiNode::List { children }
        | UiNode::Card { children, .. }
        | UiNode::Scroll { children, .. }
        | UiNode::Grid { children, .. }
        | UiNode::Item { children, .. }
        | UiNode::ChipRow { children, .. } => children,
        _ => &mut [],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_full_panel() {
        let v = json!({
            "type": "vstack", "gap": 12.0,
            "children": [
                { "type": "text", "text": "标题", "strong": true },
                { "type": "text", "text": "说明", "muted": true },
                { "type": "divider" },
                { "type": "hstack", "children": [
                    { "type": "button", "id": "go", "label": "刷新", "kind": "primary" },
                    { "type": "toggle", "id": "auto", "label": "自动", "checked": true }
                ]},
                { "type": "input", "id": "url", "placeholder": "https://…" },
                { "type": "slider", "id": "vol", "value": 30, "min": 0, "max": 100 },
                { "type": "select", "id": "lang", "options": ["中文", "English"], "selected": "中文" },
                { "type": "list", "children": [ { "type": "text", "text": "条目" } ] },
                { "type": "progress", "value": 40, "min": 0, "max": 100, "label": "抓取中" },
                { "type": "spacer" }
            ]
        });
        let tree = parse_tree(&v).unwrap();
        let UiNode::VStack { gap, children, .. } = tree else {
            panic!("根应为 vstack");
        };
        assert_eq!(gap, 12.0);
        assert_eq!(children.len(), 10);
        // progress 解析
        assert_eq!(
            children[8],
            UiNode::Progress {
                value: 40.0,
                min: 0.0,
                max: 100.0,
                label: Some("抓取中".into()),
            }
        );
        assert_eq!(
            children[3],
            UiNode::HStack {
                gap: 8.0,
                align: None,
                justify: None,
                wrap: false,
                padding: None,
                margin: None,
                children: vec![
                    UiNode::Button {
                        id: "go".into(),
                        label: "刷新".into(),
                        kind: ButtonKind::Primary,
                        disabled: false,
                        opens_modal: None,
                        data: None,
                    },
                    UiNode::Toggle {
                        id: "auto".into(),
                        label: Some("自动".into()),
                        checked: true,
                    },
                ],
            }
        );
    }

    #[test]
    fn missing_type_rejected() {
        let err = parse_tree(&json!({ "text": "x" })).unwrap_err();
        assert_eq!(err.path, "$");
    }

    #[test]
    fn unknown_type_rejected_with_hint() {
        let err = parse_tree(&json!({ "type": "canvas3d" })).unwrap_err();
        assert!(err.message.contains("canvas3d"));
        assert!(err.message.contains("button")); // 提示里列出了支持列表
        // 非 x_ 未知 type 的报错带 x_ 提示：宿主私有控件由宿主注册
        assert!(err.message.contains("x_"), "{err:?}");
    }

    #[test]
    fn custom_x_node_parses_as_passthrough() {
        // x_ 前缀：不报未知控件，归一为 Custom，attrs 保留原始 object map
        let node = parse_tree(&json!({
            "type": "x_emu_screen",
            "id": "screen",
            "rom": "mario.nes",
            "scale": 2
        }))
        .unwrap();
        let UiNode::Custom { ty, id, attrs } = node else {
            panic!("x_ 节点应解析为 Custom，{node:?}");
        };
        assert_eq!(ty, "x_emu_screen");
        assert_eq!(id.as_deref(), Some("screen"));
        // 原始 map 原样保留（含 type 键与任意自定义属性）
        assert_eq!(
            attrs,
            json!({ "type": "x_emu_screen", "id": "screen", "rom": "mario.nes", "scale": 2 })
        );
        // 无 id 容忍（装饰性 x_ 节点不需要事件回投）
        let node = parse_tree(&json!({ "type": "x_waveform", "points": [1, 2] })).unwrap();
        assert!(matches!(node, UiNode::Custom { ref id, .. } if id.is_none()));
        // x_ 节点下未知属性不校验（语义由宿主渲染器定义）
        assert!(matches!(&node, UiNode::Custom { attrs, .. } if attrs["points"] == json!([1, 2])));
    }

    #[test]
    fn parses_grid_with_column_clamp() {
        let node = parse_tree(&json!({ "type": "grid", "columns": 3, "children": [] })).unwrap();
        assert!(matches!(node, UiNode::Grid { columns: 3, .. }));
        // 缺省 2
        let node = parse_tree(&json!({ "type": "grid", "children": [] })).unwrap();
        assert!(matches!(node, UiNode::Grid { columns: 2, .. }));
        // 钳制 1..=12：0 → 1，99 → 12（防脚本乱填）
        for (raw, clamped) in [(0u64, 1u32), (99, 12), (1, 1), (12, 12)] {
            let node = parse_tree(&json!({
                "type": "grid", "columns": raw, "children": []
            }))
            .unwrap();
            assert!(
                matches!(node, UiNode::Grid { columns, .. } if columns == clamped),
                "columns={raw} 应钳到 {clamped}"
            );
        }
    }

    #[test]
    fn parses_item_requiring_id_and_data() {
        let node = parse_tree(&json!({
            "type": "item", "id": "cart-3", "data": { "rom": "mario.nes" },
            "children": [ { "type": "text", "text": "超级马里奥" } ]
        }))
        .unwrap();
        let UiNode::Item {
            id, data, children, ..
        } = node
        else {
            panic!("应是 item 节点，{node:?}");
        };
        assert_eq!(id, "cart-3");
        assert_eq!(data, Some(json!({ "rom": "mario.nes" })));
        assert_eq!(children.len(), 1);
        // 从紧：缺 id 报错（点击回投需要定位）
        let err = parse_tree(&json!({ "type": "item", "children": [] })).unwrap_err();
        assert!(err.message.contains("id"), "{err:?}");
        // data 缺省 → None
        let node = parse_tree(&json!({ "type": "item", "id": "a", "children": [] })).unwrap();
        assert!(matches!(node, UiNode::Item { data: None, .. }));
    }

    #[test]
    fn parses_v14_layout_attrs() {
        // item.fit：缺省 false（拉伸，历史行为），true = 自然宽。
        let node =
            parse_tree(&json!({ "type": "item", "id": "a", "fit": true, "children": [] })).unwrap();
        assert!(matches!(node, UiNode::Item { fit: true, .. }));
        let node = parse_tree(&json!({ "type": "item", "id": "a", "children": [] })).unwrap();
        assert!(matches!(node, UiNode::Item { fit: false, .. }));

        // stack.align：start/center/end；非法值报错。
        for (raw, want) in [
            ("start", UiAlign::Start),
            ("center", UiAlign::Center),
            ("end", UiAlign::End),
        ] {
            let node =
                parse_tree(&json!({ "type": "vstack", "align": raw, "children": [] })).unwrap();
            assert!(matches!(node, UiNode::VStack { align: Some(a), .. } if a == want));
        }
        let err = parse_tree(&json!({ "type": "hstack", "align": "middle", "children": [] }))
            .unwrap_err();
        assert!(err.message.contains("align"), "{err:?}");
        // 缺省 → None（保持历史行为：hstack 居中 / vstack 拉伸）
        let node = parse_tree(&json!({ "type": "vstack", "children": [] })).unwrap();
        assert!(matches!(node, UiNode::VStack { align: None, .. }));

        // hstack.wrap：chips 折行；vstack 无此属性（解析忽略未知键之外的
        // wrap——vstack 分支不读它，放 wrap 也不报错，宽容解析）。
        let node = parse_tree(&json!({ "type": "hstack", "wrap": true, "children": [] })).unwrap();
        assert!(matches!(node, UiNode::HStack { wrap: true, .. }));
        let node = parse_tree(&json!({ "type": "hstack", "children": [] })).unwrap();
        assert!(matches!(node, UiNode::HStack { wrap: false, .. }));

        // stack.padding：像素数，或 true 表示宿主主题的标准留白；缺省、
        // false、null 都是没有。
        let node = parse_tree(&json!({ "type": "vstack", "padding": 12, "children": [] })).unwrap();
        assert!(matches!(
            node,
            UiNode::VStack {
                padding: Some(UiSpacing::Px(12.0)),
                ..
            }
        ));
        let node =
            parse_tree(&json!({ "type": "hstack", "padding": true, "children": [] })).unwrap();
        assert!(matches!(
            node,
            UiNode::HStack {
                padding: Some(UiSpacing::Theme),
                ..
            }
        ));
        for raw in [json!(null), json!(false)] {
            let node =
                parse_tree(&json!({ "type": "vstack", "padding": raw, "children": [] })).unwrap();
            assert!(matches!(node, UiNode::VStack { padding: None, .. }));
        }
        let err =
            parse_tree(&json!({ "type": "vstack", "padding": "12", "children": [] })).unwrap_err();
        assert!(err.message.contains("padding"), "{err:?}");
        assert_eq!(UiSpacing::Theme.px(24.0), 24.0);
        assert_eq!(UiSpacing::Px(3.0).px(24.0), 3.0);

        // stack.margin：取值规则与 padding 相同。
        let node = parse_tree(&json!({ "type": "hstack", "margin": 20, "children": [] })).unwrap();
        assert!(matches!(
            node,
            UiNode::HStack {
                margin: Some(UiSpacing::Px(20.0)),
                ..
            }
        ));
        let node =
            parse_tree(&json!({ "type": "vstack", "margin": true, "padding": 4, "children": [] }))
                .unwrap();
        assert!(matches!(
            node,
            UiNode::VStack {
                margin: Some(UiSpacing::Theme),
                padding: Some(UiSpacing::Px(4.0)),
                ..
            }
        ));
        for raw in [json!(null), json!(false)] {
            let node =
                parse_tree(&json!({ "type": "vstack", "margin": raw, "children": [] })).unwrap();
            assert!(matches!(node, UiNode::VStack { margin: None, .. }));
        }
        let err =
            parse_tree(&json!({ "type": "vstack", "margin": "20", "children": [] })).unwrap_err();
        assert!(err.message.contains("margin"), "{err:?}");

        // v1.5：stack.justify（主轴分布）。
        for (raw, want) in [
            ("center", UiJustify::Center),
            ("end", UiJustify::End),
            ("between", UiJustify::Between),
            ("start", UiJustify::Start),
        ] {
            let node =
                parse_tree(&json!({ "type": "hstack", "justify": raw, "children": [] })).unwrap();
            assert!(matches!(node, UiNode::HStack { justify: Some(j), .. } if j == want));
        }
        let err = parse_tree(&json!({ "type": "hstack", "justify": "around", "children": [] }))
            .unwrap_err();
        assert!(err.message.contains("justify"), "{err:?}");
        let node = parse_tree(&json!({ "type": "hstack", "children": [] })).unwrap();
        assert!(matches!(node, UiNode::HStack { justify: None, .. }));

        // v1.5：text.align / text.truncate。
        let node =
            parse_tree(&json!({ "type": "text", "text": "魂斗罗", "align": "center" })).unwrap();
        assert!(matches!(
            node,
            UiNode::Text {
                align: Some(UiAlign::Center),
                ..
            }
        ));
        let node =
            parse_tree(&json!({ "type": "text", "text": "魂斗罗", "truncate": true })).unwrap();
        assert!(matches!(node, UiNode::Text { truncate: true, .. }));
        let node = parse_tree(&json!({ "type": "text", "text": "魂斗罗" })).unwrap();
        assert!(matches!(
            node,
            UiNode::Text {
                align: None,
                truncate: false,
                ..
            }
        ));
        let err =
            parse_tree(&json!({ "type": "text", "text": "x", "align": "middle" })).unwrap_err();
        assert!(err.message.contains("align"), "{err:?}");

        // v1.5：image.fill / image.object_fit（磁贴封面：CSS object-fit: cover
        // 的等价物）。
        let node = parse_tree(&json!({
            "type": "image", "path": "/tmp/a.png",
            "fill": true, "max_height": 150, "object_fit": "cover"
        }))
        .unwrap();
        assert!(matches!(
            node,
            UiNode::Image { fill: true, object_fit: Some(UiObjectFit::Cover), max_height, .. }
              if max_height == 150.0
        ));
        let node = parse_tree(&json!({ "type": "image", "path": "/tmp/a.png" })).unwrap();
        assert!(matches!(
            node,
            UiNode::Image {
                fill: false,
                object_fit: None,
                ..
            }
        ));
        let err = parse_tree(&json!({
            "type": "image", "path": "/tmp/a.png", "object_fit": "stretch"
        }))
        .unwrap_err();
        assert!(err.message.contains("object_fit"), "{err:?}");
    }

    #[test]
    fn parses_icon_with_default_size() {
        let node = parse_tree(&json!({ "type": "icon", "name": "play" })).unwrap();
        assert!(matches!(node, UiNode::Icon { ref name, size } if name == "play" && size == 14.0));
        let node = parse_tree(&json!({ "type": "icon", "name": "zap", "size": 20.0 })).unwrap();
        assert!(matches!(node, UiNode::Icon { size, .. } if size == 20.0));
        // 缺 name 容忍（渲染层空占位兜底，图标是装饰性节点）
        let node = parse_tree(&json!({ "type": "icon" })).unwrap();
        assert!(matches!(node, UiNode::Icon { ref name, .. } if name.is_empty()));
    }

    #[test]
    fn control_without_id_rejected() {
        let err = parse_tree(&json!({ "type": "button", "label": "x" })).unwrap_err();
        assert!(err.message.contains("id"));
    }

    #[test]
    fn nested_path_in_error() {
        let err = parse_tree(&json!({
            "type": "vstack",
            "children": [ { "type": "hstack", "children": [ { "type": "nope" } ] } ]
        }))
        .unwrap_err();
        assert_eq!(err.path, "$.children[0].children[0].type");
    }

    #[test]
    fn parses_card_chip_and_text_size() {
        let node = parse_tree(&json!({
            "type": "card", "grow": true,
            "children": [
                { "type": "text", "text": "标题", "strong": true, "size": 13.0 },
                { "type": "chip", "text": "rpg" },
                { "type": "chip", "text": "PICO-8", "tone": "accent" }
            ]
        }))
        .unwrap();
        let UiNode::Card { grow, children } = node else {
            panic!("应是 card 节点");
        };
        assert!(grow);
        assert_eq!(children.len(), 3);
        let UiNode::Text { size, .. } = &children[0] else {
            panic!("children[0] 应是 text");
        };
        assert_eq!(*size, Some(13.0));
        let UiNode::Chip { text, tone } = &children[2] else {
            panic!("children[2] 应是 chip");
        };
        assert_eq!((text.as_str(), tone.as_str()), ("PICO-8", "accent"));
        // 缺 size → None；chip tone 缺省 muted
        let plain = parse_tree(&json!({ "type": "text", "text": "x" })).unwrap();
        assert!(matches!(plain, UiNode::Text { size: None, .. }));
        let chip = parse_tree(&json!({ "type": "chip", "text": "t" })).unwrap();
        assert!(matches!(chip, UiNode::Chip { tone, .. } if tone == "muted"));
    }

    #[test]
    fn parses_scroll_node() {
        let ok = parse_tree(&json!({
            "type": "scroll", "id": "grid",
            "children": [ { "type": "text", "text": "x" } ]
        }))
        .unwrap();
        assert!(matches!(ok, UiNode::Scroll { ref id, max_height: None, .. } if id == "grid"));
        let with_h = parse_tree(&json!({
            "type": "scroll", "id": "grid", "max_height": 400.0,
            "children": []
        }))
        .unwrap();
        assert!(matches!(with_h, UiNode::Scroll { max_height: Some(h), .. } if h == 400.0));
        // 从紧：缺 id 报错
        let err = parse_tree(&json!({ "type": "scroll", "children": [] })).unwrap_err();
        assert!(err.message.contains("id"), "{err:?}");
    }

    #[test]
    fn parses_tabs_structure_requiring_id() {
        let node = parse_tree(&json!({
            "type": "tabs", "id": "info", "active": 1,
            "tabs": [
                { "label": "概览", "children": [ { "type": "text", "text": "a" } ] },
                { "label": "日志" }
            ]
        }))
        .unwrap();
        let UiNode::Tabs { id, tabs, active } = node else {
            panic!("应是 tabs 节点，{node:?}");
        };
        assert_eq!(id, "info");
        assert_eq!(tabs.len(), 2);
        assert_eq!(tabs[0].0, "概览");
        assert_eq!(tabs[0].1.len(), 1);
        // 无 children 的 tab 项 = 空 children（同容器缺省）
        assert!(tabs[1].1.is_empty());
        assert_eq!(active, Some(1));
        // 缺 active → None（渲染期缺省第 0 个）
        let node = parse_tree(&json!({
            "type": "tabs", "id": "info", "tabs": [ { "label": "唯一" } ]
        }))
        .unwrap();
        assert!(matches!(node, UiNode::Tabs { active: None, .. }));
        // 从紧：缺 id 报错（激活态跨帧保持依赖 id）
        let err = parse_tree(&json!({
            "type": "tabs", "tabs": [ { "label": "x" } ]
        }))
        .unwrap_err();
        assert!(err.message.contains("id"), "{err:?}");
        // tabs 数组缺失 / 非 label 对象 → 报错带路径
        let err = parse_tree(&json!({ "type": "tabs", "id": "info" })).unwrap_err();
        assert!(err.message.contains("tabs"), "{err:?}");
        let err = parse_tree(&json!({
            "type": "tabs", "id": "info",
            "tabs": [ { "children": [] } ]
        }))
        .unwrap_err();
        assert_eq!(err.path, "$.tabs[0]");
        assert!(err.message.contains("label"), "{err:?}");
        // tab 项不是对象 → 报错带路径；tab 项 children 里嵌未知控件同样报错
        let err = parse_tree(&json!({
            "type": "tabs", "id": "info", "tabs": [ "文本" ]
        }))
        .unwrap_err();
        assert_eq!(err.path, "$.tabs[0]");
        let err = parse_tree(&json!({
            "type": "tabs", "id": "info",
            "tabs": [ { "label": "a", "children": [ { "type": "nope" } ] } ]
        }))
        .unwrap_err();
        assert_eq!(err.path, "$.tabs[0].children[0].type");
    }

    #[test]
    fn parses_text_area_with_rows_clamp() {
        let node = parse_tree(&json!({
            "type": "text_area", "id": "desc", "value": "初值",
            "placeholder": "写点什么", "rows": 6
        }))
        .unwrap();
        assert!(
            matches!(&node, UiNode::TextArea { id, value, placeholder, rows }
                if id == "desc" && value == "初值" && placeholder == "写点什么" && *rows == 6),
            "{node:?}"
        );
        // 缺省 rows = 4
        let node = parse_tree(&json!({ "type": "text_area", "id": "d" })).unwrap();
        assert!(matches!(node, UiNode::TextArea { rows: 4, .. }));
        // 钳制 2..=12：1 → 2，99 → 12
        for (raw, clamped) in [(0u64, 2u32), (1, 2), (12, 12), (99, 12)] {
            let node = parse_tree(&json!({ "type": "text_area", "id": "d", "rows": raw })).unwrap();
            assert!(
                matches!(node, UiNode::TextArea { rows, .. } if rows == clamped),
                "rows={raw} 应钳到 {clamped}"
            );
        }
        // 从紧：缺 id 报错（事件回投需要定位）
        let err = parse_tree(&json!({ "type": "text_area" })).unwrap_err();
        assert!(err.message.contains("id"), "{err:?}");
    }

    #[test]
    fn parses_chip_row_rejecting_non_chip_children() {
        let node = parse_tree(&json!({
            "type": "chip_row", "id": "tags", "max_visible": 5,
            "children": [
                { "type": "chip", "text": "rpg" },
                { "type": "chip", "text": "act", "tone": "accent" }
            ]
        }))
        .unwrap();
        let UiNode::ChipRow {
            id,
            max_visible,
            children,
        } = node
        else {
            panic!("应是 chip_row 节点，{node:?}");
        };
        assert_eq!(id, "tags");
        assert_eq!(max_visible, 5);
        assert_eq!(children.len(), 2);
        // 缺省 max_visible = 3
        let node = parse_tree(&json!({
            "type": "chip_row", "id": "tags",
            "children": [ { "type": "chip", "text": "x" } ]
        }))
        .unwrap();
        assert!(matches!(node, UiNode::ChipRow { max_visible: 3, .. }));
        // 钳制 1..=20：0 → 1，99 → 20
        for (raw, clamped) in [(0u64, 1u32), (1, 1), (20, 20), (99, 20)] {
            let node = parse_tree(&json!({
                "type": "chip_row", "id": "tags", "max_visible": raw,
                "children": [ { "type": "chip", "text": "x" } ]
            }))
            .unwrap();
            assert!(
                matches!(node, UiNode::ChipRow { max_visible, .. } if max_visible == clamped),
                "max_visible={raw} 应钳到 {clamped}"
            );
        }
        // 从紧：缺 id 报错（展开态跨帧保持依赖 id）
        let err = parse_tree(&json!({
            "type": "chip_row", "children": [ { "type": "chip", "text": "x" } ]
        }))
        .unwrap_err();
        assert!(err.message.contains("id"), "{err:?}");
        // 混入非 chip → 报错且 path 指到混入项
        let err = parse_tree(&json!({
            "type": "chip_row", "id": "tags",
            "children": [
                { "type": "chip", "text": "rpg" },
                { "type": "text", "text": "混入" }
            ]
        }))
        .unwrap_err();
        assert_eq!(err.path, "$.children[1]");
        assert!(err.message.contains("chip"), "{err:?}");
    }

    #[test]
    fn ui_event_serializes_for_hook_payload() {
        let ev = UiEvent {
            panel: "demo".into(),
            control: "go".into(),
            kind: UiEventKind::Click,
            data: None,
        };
        let j = serde_json::to_value(&ev).unwrap();
        assert_eq!(j["panel"], "demo");
        assert_eq!(j["kind"]["kind"], "Click");
        // data 缺省时整键省略：旧 payload 形态逐字节不变（向后兼容的关键）
        assert!(j.get("data").is_none(), "data=None 不应出现在 payload");
        // 带 data 时原样进 payload（任意 JSON 值）
        let ev = UiEvent {
            panel: "demo".into(),
            control: "run".into(),
            kind: UiEventKind::Click,
            data: Some(json!({ "i": 3, "tag": "cart" })),
        };
        let j = serde_json::to_value(&ev).unwrap();
        assert_eq!(j["data"], json!({ "i": 3, "tag": "cart" }));
    }

    #[test]
    fn button_data_any_json_tolerated() {
        // object 形态：原样保留
        let node = parse_tree(&json!({
            "type": "button", "id": "run", "label": "运行",
            "data": { "i": 3, "nested": { "a": [1, 2] } }
        }))
        .unwrap();
        assert!(
            matches!(node, UiNode::Button { ref data, .. }
                if data.as_ref() == Some(&json!({ "i": 3, "nested": { "a": [1, 2] } }))),
            "{node:?}"
        );
        // 缺省 → None
        let node = parse_tree(&json!({ "type": "button", "id": "run" })).unwrap();
        assert!(matches!(node, UiNode::Button { data: None, .. }));
        // 标量也容忍（data 是透传字段，解析层不限定只收 object）
        for scalar in [json!("文本"), json!(42), json!(true)] {
            let node =
                parse_tree(&json!({ "type": "button", "id": "run", "data": scalar })).unwrap();
            assert!(
                matches!(&node, UiNode::Button { data: Some(d), .. } if d == &scalar),
                "{node:?}"
            );
        }
    }

    #[test]
    fn select_string_options_old_semantics_unchanged() {
        // 旧形态：字符串数组，value=label，selected 按文本（=value）命中
        let node = parse_tree(&json!({
            "type": "select", "id": "lang",
            "options": ["中文", "English"], "selected": "English"
        }))
        .unwrap();
        let UiNode::Select {
            options, selected, ..
        } = node
        else {
            panic!("应是 select 节点");
        };
        assert_eq!(
            options,
            vec![
                ("中文".into(), "中文".into()),
                ("English".into(), "English".into())
            ]
        );
        assert_eq!(selected.as_deref(), Some("English"));
        // 无 options 与旧版一致：空选项组
        let node = parse_tree(&json!({ "type": "select", "id": "lang" })).unwrap();
        assert!(matches!(node, UiNode::Select { options, .. } if options.is_empty()));
    }

    #[test]
    fn select_object_options_value_label_split() {
        let node = parse_tree(&json!({
            "type": "select", "id": "lang",
            "options": [
                { "value": "zh", "label": "中文" },
                { "value": "en", "label": "English" }
            ],
            "selected": "zh"
        }))
        .unwrap();
        let UiNode::Select {
            options, selected, ..
        } = node
        else {
            panic!("应是 select 节点");
        };
        assert_eq!(
            options,
            vec![
                ("zh".into(), "中文".into()),
                ("en".into(), "English".into())
            ]
        );
        // selected 按 value 命中，而非显示文本
        assert_eq!(selected.as_deref(), Some("zh"));
        // value/label 之外的额外字段容忍
        let node = parse_tree(&json!({
            "type": "select", "id": "x",
            "options": [{ "value": "a", "label": "A", "hint": "额外字段" }]
        }))
        .unwrap();
        assert!(matches!(node, UiNode::Select { options, .. }
                if options == vec![("a".into(), "A".into())]));
    }

    #[test]
    fn select_bad_options_rejected_with_path() {
        // 混合形态报错，path 指到出错元素
        let err = parse_tree(&json!({
            "type": "select", "id": "lang",
            "options": [{ "value": "zh", "label": "中文" }, "English"]
        }))
        .unwrap_err();
        assert_eq!(err.path, "$.options[1]");
        // 对象缺 value
        let err = parse_tree(&json!({
            "type": "select", "id": "lang",
            "options": [{ "label": "中文" }]
        }))
        .unwrap_err();
        assert_eq!(err.path, "$.options[0]");
        assert!(err.message.contains("value"), "{err:?}");
        // 对象缺 label
        let err = parse_tree(&json!({
            "type": "select", "id": "lang",
            "options": [{ "value": "zh" }]
        }))
        .unwrap_err();
        assert_eq!(err.path, "$.options[0]");
        assert!(err.message.contains("label"), "{err:?}");
        // 非 options 数组 / 元素既非字符串也非对象
        let err =
            parse_tree(&json!({ "type": "select", "id": "lang", "options": "中文" })).unwrap_err();
        assert_eq!(err.path, "$.options");
        let err = parse_tree(&json!({
            "type": "select", "id": "lang", "options": [42]
        }))
        .unwrap_err();
        assert_eq!(err.path, "$.options[0]");
    }
}
