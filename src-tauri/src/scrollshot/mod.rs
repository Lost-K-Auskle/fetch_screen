pub mod commands;
pub mod controller;
pub mod capture_loop;
pub mod column_match;
pub mod scroll_input;
pub mod stitch_canvas;

use serde::{Deserialize, Serialize};

/// 滚动截图检测到的滚动方向（内容相对视口的位移方向）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollDirection {
    /// 向下滚动（内容上移）→ 新帧底部行追加到长图底部
    Down,
    /// 向上滚动（内容下移）→ 新帧顶部行插入到长图顶部
    Up,
    /// 向右滚动（内容左移）→ 新帧右侧列追加到长图右侧
    Right,
    /// 向左滚动（内容右移）→ 新帧左侧列插入到长图左侧
    Left,
}

impl ScrollDirection {
    /// 匹配器使用的轴向锁定参数
    pub fn axis(self) -> &'static str {
        match self {
            Self::Down | Self::Up => "vertical",
            Self::Right | Self::Left => "horizontal",
        }
    }

    /// 由带符号位移推断方向：dy>0 向下滚 / dy<0 向上滚 / dx>0 向右滚 / dx<0 向左滚
    pub fn from_offset(dx: i32, dy: i32) -> Option<Self> {
        if dy.abs() >= dx.abs() {
            if dy > 0 {
                Some(Self::Down)
            } else if dy < 0 {
                Some(Self::Up)
            } else {
                None
            }
        } else if dx > 0 {
            Some(Self::Right)
        } else if dx < 0 {
            Some(Self::Left)
        } else {
            None
        }
    }
}

/// 滚动截图配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScrollCaptureConfig {
    /// 滚动方向: "auto"（自动识别上/下/左/右）| "vertical" | "horizontal"
    pub direction: String,
    /// 自动/手动模式
    pub auto_scroll: bool,
    /// 帧间滚动延迟 (ms)
    pub scroll_delay_ms: u64,
    /// 最大拼接总长度 (px，沿滚动轴)
    pub max_length: u32,
    /// 滚动步长 (滚轮刻度数)
    pub scroll_step: i32,
    /// 重叠检测候选区占比 (0.0-1.0)
    pub overlap_ratio: f32,
}

impl Default for ScrollCaptureConfig {
    fn default() -> Self {
        Self {
            direction: "auto".to_string(),
            auto_scroll: true,
            scroll_delay_ms: 300,
            max_length: 30000,
            scroll_step: -120, // 负值 = 向下滚动
            overlap_ratio: 0.4,
        }
    }
}

/// 拼接结果
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StitchResult {
    /// 拼接后的图像路径
    pub image_path: String,
    /// 总高度/宽度 (取决于滚动方向)
    pub total_length: u32,
    /// 捕获的帧数
    pub frame_count: u32,
    /// 拼接置信度
    pub confidence: f64,
}

/// 拼接偏移结果（带符号：dy>0 向下滚 / dy<0 向上滚；dx>0 向右滚 / dx<0 向左滚）
#[derive(Debug, Clone)]
pub struct OffsetResult {
    pub dy: i32,
    pub dx: i32,
    pub confidence: f64,
    pub algorithm: &'static str, // "mad" | "mad_static" | "mad_low_info" ...
    /// 沿滚动轴的内容范围 [content_start, content_end)（相对帧的轴长，剔除固定条带）；无匹配时为 0
    pub content_start: u32,
    pub content_end: u32,
    /// 正交轴的内容范围 [ortho_start, ortho_end)（垂直滚动=列范围，水平滚动=行范围；
    /// 剔除固定侧栏/固定滚动条/固定表头等与滚动无关的固定条带）；无匹配时为 0
    pub ortho_start: u32,
    pub ortho_end: u32,
    /// 帧沿滚动轴的长度（垂直=高，水平=宽）；无匹配时为 0
    pub axis_len: u32,
}

/// 滚动截图进度（推送给前端）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScrollProgress {
    pub frame_count: u32,
    /// 总长度(px)：垂直滚动为高度，水平滚动为宽度；首次有效匹配前方向未定，为 None
    pub total_height: Option<u32>,
    pub max_length: u32,
    /// 已识别的滚动方向："down" | "up" | "right" | "left"（首次有效匹配前为 None）
    pub direction: Option<String>,
    /// 当前拼接结果的缩略图 data URL（供选区右侧实时预览）
    pub preview_data_url: Option<String>,
}
