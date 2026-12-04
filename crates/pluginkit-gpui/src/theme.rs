//! 插件 UI 主题 token（roadmap §4.2：Palette 升级为 Theme）。
//!
//! 解决旧 `Palette` 的两个问题：
//! - 一次性 `Copy` 结构只装 6 个 RGB token，渲染层的 alpha 字面量
//!   （0x66/0x33/0xCC/0x2E/0x88）散落在 render.rs/dock.rs/logs.rs 各处，
//!   主题作者摸不到；
//! - 圆角/间距档位（Card 8、Chip 4、聚焦环 8、List gap 4…）硬编码在
//!   渲染调用点，无法随主题调整。
//!
//! 设计取舍：
//! - **RGB token + alpha 变体分离**：alpha 变体存 u8 alpha 字节，渲染层
//!   拼 `(rgb << 8) | alpha`。不存预拼好的 RGBA——那样改 `accent` 时
//!   聚焦环底纹还是旧色，主题作者必然踩坑；
//! - 默认值 = 迁移前各文件字面量逐一对照（见 [`Theme::default`] 的字段
//!   注释与 `tests` 里的对照表测试），无侵入构造 = 升级前的样子；
//! - 桥接层不绑定具体主题库（gpui-theme 等），宿主转换后经
//!   [`crate::bridge::UiBridge::set_theme`] 注入，换主题不重建桥。

/// 插件面板渲染主题。语义与旧 Palette 一致的 6 个 RGB token 保留原名，
/// 其余为本次收编的 alpha 变体 / 形状档位 / 字体注入点。
#[derive(Debug, Clone, PartialEq)]
pub struct Theme {
    // ---- 基础色（RGB24，渲染层按需派生 alpha）----
    /// 正文色。旧 Palette.text（原 render.rs:28，值见测试对照表）。
    pub text: u32,
    /// 次级文字。旧 Palette.text_muted。
    pub text_muted: u32,
    /// 分隔线 / 描边基色。旧 Palette.hairline。
    pub hairline: u32,
    /// 强调色（primary 按钮、选中态、聚焦描边）。旧 Palette.accent。
    pub accent: u32,
    /// 危险色（danger 按钮、错误占位）。旧 Palette.danger。
    pub danger: u32,
    /// 卡片 / 面板底色。旧 Palette.panel。
    pub panel: u32,
    /// 警示色（日志面板 WARN 级 chip）。收编 logs.rs:166 的 0xE5A50A
    /// 字面量。
    pub warn: u32,

    // ---- alpha 变体（u8 alpha 字节，拼 (基色 << 8) | 此值）----
    /// 发丝线弱化：分隔线、进度轨道、Item hover 底、dock 分隔/图标按钮
    /// hover、日志面板顶栏描边。收编散落的 `hairline | 0x66`。
    pub hairline_soft: u8,
    /// 卡片底：Card 的 panel 叠加透明度（render.rs Card bg `| 0x66`）。
    pub panel_subtle: u8,
    /// 聚焦环底纹：聚焦 overlay 的 accent 半透明底（`| 0x2E`）。
    pub focus_ring: u8,
    /// 激活 tab 下划线：dock 多 tab 的 accent 强调线（`| 0xCC`）。
    pub accent_strong: u8,
    /// Chip 底：accent / hairline 两种色调的 chip 半透明底（`| 0x33`）。
    pub chip_bg: u8,
    /// 错误占位描边：x_* 未注册占位的 danger 半透明边（`| 0x88`）。
    pub danger_soft: u8,

    // ---- 形状 / 密度档位 ----
    /// 字体注入点：Some(family) 时脚本 Text 节点用该 family 渲染（与
    /// anyemu 全局像素字体主题惯例对齐——宿主把解析后的真实 family 塞进
    /// 来，插件脚本永不接触字体细节）。None = 跟随宿主/系统默认。
    pub font_family: Option<String>,
    /// 主圆角档：Card、聚焦环（原 8.0 字面量）。
    pub radius: f32,
    /// 次圆角档：Item 条目、x_* 错误占位（原 6.0 字面量）。
    pub radius_md: f32,
    /// 小圆角档：Chip（原 4.0 字面量）。
    pub radius_sm: f32,
    /// 列表间距档：List 行距、Select 分段按钮 gap（原 4.0 字面量）。
    /// Card 内部间距（6.0）不在此档——归档会带来 2px 视觉漂移，违背
    /// 「默认 = 现值零回归」，留在 Card 构建点作为组件几何。
    pub gap: f32,
    /// 大间距档：Grid 行/列距、Scroll 内容堆叠（原 8.0 字面量）。
    pub gap_lg: f32,
    /// 标准留白档：`vstack` / `hstack` 写 `"padding": true` 时四边各留的
    /// 像素数。脚本不给 `padding` 的容器照旧没有内边距，所以调这个档只
    /// 影响明确要了标准留白的插件界面。Card 的内边距（10.0）不在此档。
    pub padding: f32,
    /// 标准外边距档：`vstack` / `hstack` 写 `"margin": true` 时四边各留的
    /// 像素数，规则同 `padding`。
    pub margin: f32,
}

impl Default for Theme {
    fn default() -> Self {
        Self::dark()
    }
}

impl Theme {
    /// 暗色预设 = 迁移前渲染层的全部字面量（默认主题就是今天的样子）。
    pub fn dark() -> Self {
        Self {
            text: 0xE6E6E6,
            text_muted: 0x9A9A9A,
            hairline: 0x2E2E2E,
            accent: 0x4C8DFF,
            danger: 0xE5484D,
            panel: 0x202028,
            warn: 0xE5A50A,
            hairline_soft: 0x66,
            panel_subtle: 0x66,
            focus_ring: 0x2E,
            accent_strong: 0xCC,
            chip_bg: 0x33,
            danger_soft: 0x88,
            font_family: None,
            radius: 8.0,
            radius_md: 6.0,
            radius_sm: 4.0,
            gap: 4.0,
            gap_lg: 8.0,
            padding: 8.0,
            margin: 8.0,
        }
    }

    /// 浅色预设：基础色反向，alpha 变体沿用（半透明比例与底色明暗无关）。
    /// danger/warn 取深一档保证浅底上的对比度。
    pub fn light() -> Self {
        Self {
            text: 0x232326,
            text_muted: 0x6E6E74,
            hairline: 0xD9D9DE,
            accent: 0x2F6BE0,
            danger: 0xC73338,
            panel: 0xF4F4F6,
            warn: 0x9A6A00,
            ..Self::dark()
        }
    }

    // ---- 派生色：渲染层的 compose 集中到这里，调用点不再手拼字节 ----

    /// 弱化发丝线（RGBA）：分隔线 / 进度轨道 / hover 底共用。
    pub fn hairline_rgba(&self) -> u32 {
        (self.hairline << 8) | self.hairline_soft as u32
    }

    /// 卡片底（RGBA）。
    pub fn panel_rgba(&self) -> u32 {
        (self.panel << 8) | self.panel_subtle as u32
    }

    /// 聚焦环底纹（RGBA，accent 系）。
    pub fn focus_bg(&self) -> u32 {
        (self.accent << 8) | self.focus_ring as u32
    }

    /// 激活 tab 下划线（RGBA，accent 系）。
    pub fn accent_rgba(&self) -> u32 {
        (self.accent << 8) | self.accent_strong as u32
    }

    /// Chip 底（RGBA）：`accent=true` 用 accent 基色，否则 hairline。
    pub fn chip_bg_rgba(&self, accent: bool) -> u32 {
        let base = if accent { self.accent } else { self.hairline };
        (base << 8) | self.chip_bg as u32
    }

    /// 错误占位描边（RGBA，danger 系）。
    pub fn danger_rgba(&self) -> u32 {
        (self.danger << 8) | self.danger_soft as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 对照表测试（回归钉子）：Theme 默认构造的每个值 = 迁移前散落在
    /// 各文件的字面量。改默认值会在此处炸出来，防止「默认值悄悄变了」。
    #[test]
    fn default_theme_matches_pre_migration_literals() {
        let t = Theme::default();
        // 基础 6 色 = 旧 Palette 字面量（原 render.rs 测试 / tests/ui_controls.rs:28）
        assert_eq!(t.text, 0xE6E6E6);
        assert_eq!(t.text_muted, 0x9A9A9A);
        assert_eq!(t.hairline, 0x2E2E2E);
        assert_eq!(t.accent, 0x4C8DFF);
        assert_eq!(t.danger, 0xE5484D);
        assert_eq!(t.panel, 0x202028);
        // warn = 原 logs.rs:166 硬编码
        assert_eq!(t.warn, 0xE5A50A);
        // alpha 变体 = 渲染层原来的字面量字节
        assert_eq!(t.hairline_soft, 0x66); // render.rs Divider/Progress/Item hover、dock.rs:55
        assert_eq!(t.panel_subtle, 0x66); // render.rs Card bg
        assert_eq!(t.focus_ring, 0x2E); // render.rs focus_overlay 底纹
        assert_eq!(t.accent_strong, 0xCC); // dock.rs 激活 tab 下划线
        assert_eq!(t.chip_bg, 0x33); // render.rs Chip bg
        assert_eq!(t.danger_soft, 0x88); // render.rs x_* 占位描边
        // 形状档位 = 渲染层原来的 px() 字面量
        assert_eq!(t.radius, 8.0); // Card / 聚焦环
        assert_eq!(t.radius_md, 6.0); // Item / x_* 占位
        assert_eq!(t.radius_sm, 4.0); // Chip
        assert_eq!(t.gap, 4.0); // List / Select 行距
        assert_eq!(t.gap_lg, 8.0); // Grid / Scroll 降级堆叠
        assert_eq!(t.padding, 8.0); // stack 的 padding: true（新档位，无迁移前字面量）
        assert_eq!(t.margin, 8.0); // stack 的 margin: true（新档位，无迁移前字面量）
        // 字体注入点缺省关闭（跟随宿主默认——与迁移前行为一致）
        assert_eq!(t.font_family, None);
    }

    /// dark 预设 = 默认构造（默认主题就是今天的暗色样子）。
    #[test]
    fn dark_preset_equals_default() {
        assert_eq!(Theme::dark(), Theme::default());
    }

    /// light 预设：与 dark 明显不同，且浅底深字（bg 亮、text 暗）。
    #[test]
    fn light_preset_is_light_on_dark_text() {
        let light = Theme::light();
        let dark = Theme::dark();
        assert_ne!(light, dark);
        // 底色亮（各通道 ≥ 0xD0）、正文字暗（各通道 ≤ 0x40）
        for shift in [0, 8, 16] {
            assert!((light.panel >> shift) & 0xFF >= 0xD0);
            assert!((light.text >> shift) & 0xFF <= 0x40);
        }
        // 形状档位不随明暗变（只有色板换）
        assert_eq!(light.radius, dark.radius);
        assert_eq!(light.gap, dark.gap);
        assert_eq!(light.gap_lg, dark.gap_lg);
        assert_eq!(light.padding, dark.padding);
        assert_eq!(light.margin, dark.margin);
    }

    /// 派生色 compose 与迁移前调用点的手拼结果逐一相等。
    #[test]
    fn derived_colors_compose_like_pre_migration() {
        let t = Theme::default();
        assert_eq!(t.hairline_rgba(), (0x2E2E2E << 8) | 0x66);
        assert_eq!(t.panel_rgba(), (0x202028 << 8) | 0x66);
        assert_eq!(t.focus_bg(), (0x4C8DFF << 8) | 0x2E);
        assert_eq!(t.accent_rgba(), (0x4C8DFF << 8) | 0xCC);
        assert_eq!(t.chip_bg_rgba(true), (0x4C8DFF << 8) | 0x33);
        assert_eq!(t.chip_bg_rgba(false), (0x2E2E2E << 8) | 0x33);
        assert_eq!(t.danger_rgba(), (0xE5484D << 8) | 0x88);
    }
}
