use super::OffsetResult;

/// 线信号的相邻像素最大灰度差阈值：低于此值视为纯色/平滑渐变无信息线。
/// 用最大差而非平均差，避免稀疏强边缘（大块纯色/单个矩形/分隔线）被长线稀释后误判为无信息。
const MIN_LINE_EDGE: i32 = 8;
/// 线在两帧间“发生变化”的判据：至少这么多位置出现 >= LINE_CHANGE_PIXEL_DIFF 的灰度差。
/// 帧间完全相同的带纹理采样线（固定侧栏/固定表头等在垂直于滚动轴方向上的固定条带）会被剔除，
/// 避免它们主导中位差把真实位移吞掉（占比超过一半时尤为关键）。
const LINE_CHANGE_PIXEL_DIFF: i32 = 4;
const LINE_CHANGE_MIN_POSITIONS: usize = 2;
/// 最小重叠比例（约 3% 长度且不少于 4 行/列；支持手动快速滚动产生的接近整屏大位移）
const MIN_OVERLAP_RATIO: f32 = 0.03;
/// 至少需要的“变化行/列”数量；不足则视为画面静止
const MIN_ACTIVE_LINES: usize = 4;

/// 计算搜索边界：返回 (最大位移像素, 最小重叠像素)
fn search_bounds(length: u32) -> (i32, i32) {
    let full_range = length as i32 - 1;
    let min_overlap = ((length as f32 * MIN_OVERLAP_RATIO).ceil() as i32)
        .clamp(4, (length as i32 / 2).max(1))
        .min((full_range - 1).max(1));
    let max_shift = (length as i32 - min_overlap).max(2).min(full_range);
    (max_shift, min_overlap)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Axis {
    Vertical,
    Horizontal,
}

#[derive(Clone, Copy)]
struct AxisMatch {
    axis: Axis,
    /// 带符号位移：垂直 +向下滚(内容上移)/-向上滚(内容下移)；水平 +向右滚(内容左移)/-向左滚(内容右移)
    shift: i32,
    score: f64,
    confidence: f64,
    /// 沿滚动轴的内容范围 [content_start, content_end)：剔除两帧间保持不变的固定条带
    /// （吸顶栏/固定底栏、固定侧栏/滚动条等）。调用方据此确定新内容在帧内的取行/列位置。
    content_start: u32,
    content_end: u32,
}

enum AxisEval {
    /// 画面几乎是纯色/无纹理，无法匹配
    LowInfo,
    /// 有纹理但几乎没有变化的行/列 → 画面静止
    Static,
    Match(AxisMatch),
}

struct AxisData {
    prev: LineSigs,
    next: LineSigs,
}

/// 滚动偏移估计（鲁棒版多线二维中位差匹配，支持自动识别 上/下/左/右）。
///
/// 约定（与控制器/拼接器一致）：
/// - `dy > 0`：内容向上移动（向下滚动）→ 新帧底部 dy 行拼到长图底部
/// - `dy < 0`：内容向下移动（向上滚动）→ 新帧顶部 |dy| 行插到长图顶部
/// - `dx > 0`：内容向左移动（向右滚动）→ 新帧右侧 dx 列拼到长图右侧
/// - `dx < 0`：内容向右移动（向左滚动）→ 新帧左侧 |dx| 列插到长图左侧
///
/// `direction`：`"auto"`（同时尝试垂直/水平并自动选择）、`"vertical"`、`"horizontal"`（锁定轴向）。
///
/// 算法要点：
/// 1. 整幅宽度/高度均匀采样最多 32 条列/行，过滤纯色无信息线；
/// 2. 按同一位置的帧间自差筛出“变化行/列”，排除空白与固定吸顶栏/侧栏等干扰；
/// 3. 在变化线 × 采样线上统计绝对差直方图，取**中位差**作为候选位移得分；
/// 4. 候选位移搜索正负两个方向（`-max_shift..=max_shift`，含 0），无 hint 早停；
/// 5. 唯一性余量 + 验证线交叉复核 + 绝对误差三重门槛，歧义/重复内容/快速跳变一律拒绝
///    （置信度 < 0.5 由调用方判定为“滚动太快/方向不符”而不拼接，避免错位长图）。
pub fn compute_offset(
    prev_frame: &[u8],
    next_frame: &[u8],
    width: u32,
    height: u32,
    hint: i32,
    overlap_ratio: f32,
    direction: &str,
) -> OffsetResult {
    compute_offset_ex(prev_frame, next_frame, width, height, hint, overlap_ratio, direction, true)
}

/// 同 [`compute_offset`]，但可指定是否需要计算正交轴内容范围 `ortho_start/ortho_end`。
/// 控制器只在首次成功拼接前需要正交范围（用于锁定内容矩形），之后传 `false` 省去边缘扫描开销。
pub fn compute_offset_ex(
    prev_frame: &[u8],
    next_frame: &[u8],
    width: u32,
    height: u32,
    hint: i32,
    overlap_ratio: f32,
    direction: &str,
    need_ortho: bool,
) -> OffsetResult {
    let _ = overlap_ratio; // 搜索范围由最小重叠约束决定（保留参数兼容旧调用）
    if width < 10 || height < 10 {
        return zero_result(0.0, "mad_too_small");
    }
    let required = width as usize * height as usize * 4;
    if prev_frame.len() < required || next_frame.len() < required {
        return zero_result(0.0, "mad_bad_frame");
    }

    let dir = direction.trim().to_ascii_lowercase();
    let forced = if dir == "horizontal" {
        Some(Axis::Horizontal)
    } else if dir == "vertical" {
        Some(Axis::Vertical)
    } else {
        None
    };

    // 1. 沿滚动轴的固定条带（吸顶栏/固定底栏）与正交轴边缘固定条带（固定侧栏/滚动条）检测。
    //    正交轴条带必须先于签名计算：固定侧栏在各行里像素不变，但滚动时行与行错位比较会把它
    //    当成内容造成大量误差异；签名只统计正交内容跨度内的像素。
    let v_needed = forced != Some(Axis::Horizontal);
    // 画面几乎静止时（仅悬停高亮/小图标闪烁等极小变化）不做正交轴固定条带裁剪：
    // 此时静止的有纹理列/行可能只是“未滚动的内容”，误当固定侧栏裁掉会破坏匹配。
    let nearly_static = frames_nearly_identical(prev_frame, next_frame, width, height);
    let v_bounds = if v_needed {
        Some(axis_bounds(prev_frame, next_frame, width, height, Axis::Vertical))
    } else {
        None
    };
    let v_ortho = if let Some((lo, hi)) = v_bounds {
        Some(if nearly_static { (0, width) } else { ortho_range_for(Axis::Vertical, prev_frame, next_frame, width, height, lo, hi) })
    } else {
        None
    };
    let v_data = if v_needed {
        let o = v_ortho.unwrap_or((0, width));
        Some(analyze_axis(prev_frame, next_frame, width, height, Axis::Vertical, o))
    } else {
        None
    };

    // 2. 若指定了轴向，只评估该轴
    if let Some(axis) = forced {
        if axis == Axis::Vertical {
            let Some(data) = v_data.as_ref() else {
                return zero_result(0.0, "mad_low_info");
            };
            let bounds = v_bounds.unwrap_or((0, height));
            let ortho = v_ortho.unwrap_or((0, width));
            return match evaluate_axis(data, axis, height, hint, bounds) {
                AxisEval::LowInfo => zero_result(0.0, "mad_low_info"),
                AxisEval::Static => zero_result(0.9, "mad_static"),
                AxisEval::Match(m) => {
                    if m.shift == 0 {
                        if m.confidence >= 0.5 { zero_result(m.confidence, "mad_static") } else { zero_result(m.confidence, "mad") }
                    } else {
                        build_offset(m, height, bounds, ortho, "mad", need_ortho)
                    }
                }
            };
        }
        // 强制水平轴
        let h_bounds = axis_bounds(prev_frame, next_frame, width, height, Axis::Horizontal);
        let h_ortho = if nearly_static { (0, height) } else { ortho_range_for(Axis::Horizontal, prev_frame, next_frame, width, height, h_bounds.0, h_bounds.1) };
        let h_data = analyze_axis(prev_frame, next_frame, width, height, Axis::Horizontal, h_ortho);
        return match evaluate_axis(&h_data, Axis::Horizontal, width, hint, h_bounds) {
            AxisEval::LowInfo => zero_result(0.0, "mad_low_info"),
            AxisEval::Static => zero_result(0.9, "mad_static"),
            AxisEval::Match(m) => {
                if m.shift == 0 {
                    if m.confidence >= 0.5 { zero_result(m.confidence, "mad_static") } else { zero_result(m.confidence, "mad") }
                } else {
                    build_offset(m, width, h_bounds, h_ortho, "mad", need_ortho)
                }
            }
        };
    }

    // 3. 自动模式：先评估垂直轴；垂直轴已有高置信运动（最常见的竖向滚动）时直接返回，
    //    省去水平轴签名构建与全范围搜索开销。否则再评估水平轴并在两轴间择优。
    let v_eval = match &v_data {
        Some(data) => evaluate_axis(data, Axis::Vertical, height, hint, v_bounds.unwrap_or((0, height))),
        None => AxisEval::LowInfo,
    };
    if let AxisEval::Match(m) = v_eval {
        if m.confidence >= 0.5 && m.shift != 0 {
            return build_offset(m, height, v_bounds.unwrap_or((0, height)), v_ortho.unwrap_or((0, width)), "mad", need_ortho);
        }
    }
    let h_bounds = axis_bounds(prev_frame, next_frame, width, height, Axis::Horizontal);
    let h_ortho = if nearly_static { (0, height) } else { ortho_range_for(Axis::Horizontal, prev_frame, next_frame, width, height, h_bounds.0, h_bounds.1) };
    let h_data = analyze_axis(prev_frame, next_frame, width, height, Axis::Horizontal, h_ortho);
    let mut evals: Vec<(Axis, AxisEval)> = Vec::with_capacity(2);
    if v_data.is_some() {
        evals.push((Axis::Vertical, v_eval));
    }
    evals.push((Axis::Horizontal, evaluate_axis(&h_data, Axis::Horizontal, width, hint, h_bounds)));

    let mut motion: Vec<(Axis, AxisMatch)> = Vec::new();
    let mut low_best: Option<(Axis, AxisMatch)> = None;
    let mut shift0_best: Option<AxisMatch> = None;
    let mut any_static = false;
    for (axis, ev) in evals {
        match ev {
            AxisEval::LowInfo => {}
            AxisEval::Static => any_static = true,
            AxisEval::Match(m) => {
                if m.shift == 0 {
                    if shift0_best
                        .as_ref()
                        .map_or(true, |b| m.confidence > b.confidence)
                    {
                        shift0_best = Some(m);
                    }
                } else {
                    if m.confidence >= 0.5 {
                        motion.push((axis, m));
                    } else if low_best.as_ref().map_or(true, |(_, b)| {
                        m.confidence > b.confidence
                            || (m.confidence == b.confidence && m.score < b.score)
                    }) {
                        low_best = Some((axis, m));
                    }
                }
            }
        }
    }

    if !motion.is_empty() {
        // 选择最佳运动轴：置信度优先 → 中位差更小（score 更低）→ 重叠更长（|shift| 更小）→
        // 仍相同时保留先评估的轴（Vertical）。避免 auto 在两轴同分时固定选中后评估轴，
        // 把宽边距/重复列表页的垂直滚动误判为近乎整幅位移的横向滚动。
        let mut best: Option<(Axis, AxisMatch)> = None;
        for (axis, m) in motion {
            let take = match &best {
                None => true,
                Some((b_axis, b)) => {
                    let conf_ord = m.confidence.partial_cmp(&b.confidence).unwrap_or(std::cmp::Ordering::Equal);
                    let score_ord = b.score.partial_cmp(&m.score).unwrap_or(std::cmp::Ordering::Equal);
                    if conf_ord != std::cmp::Ordering::Equal {
                        conf_ord == std::cmp::Ordering::Greater
                    } else if score_ord != std::cmp::Ordering::Equal {
                        score_ord == std::cmp::Ordering::Greater
                    } else {
                        let line_len = |ax: Axis| match ax { Axis::Vertical => height as usize, Axis::Horizontal => width as usize };
                        let ov_m = line_len(axis).saturating_sub(m.shift.unsigned_abs() as usize);
                        let ov_b = line_len(*b_axis).saturating_sub(b.shift.unsigned_abs() as usize);
                        ov_m > ov_b
                    }
                }
            };
            if take { best = Some((axis, m)); }
        }
        let (axis, m) = best.unwrap();
        let (line_len, bounds, ortho) = match axis {
            Axis::Vertical => (height, v_bounds.unwrap_or((0, height)), v_ortho.unwrap_or((0, width))),
            Axis::Horizontal => (width, h_bounds, h_ortho),
        };
        return build_offset(m, line_len, bounds, ortho, "mad", need_ortho);
    }
    // 任一轴存在非零的真实运动候选（即使置信度不足 0.5）时，不能被另一轴的“静止”吞掉：
    // 保留低置信结果让控制器进入失败/限速/超时路径，而不是误报静止。
    if let Some((axis, m)) = low_best {
        let (line_len, bounds, ortho) = match axis {
            Axis::Vertical => (height, v_bounds.unwrap_or((0, height)), v_ortho.unwrap_or((0, width))),
            Axis::Horizontal => (width, h_bounds, h_ortho),
        };
        return build_offset(m, line_len, bounds, ortho, "mad", need_ortho);
    }
    if any_static {
        return zero_result(0.9, "mad_static");
    }
    if let Some(m) = shift0_best {
        if m.confidence >= 0.5 {
            return zero_result(m.confidence, "mad_static");
        }
        return zero_result(m.confidence, "mad");
    }
    zero_result(0.0, "mad_low_info")
}

/// 用边缘固定条带检测（纹理感知）计算轴内容范围 [start, end)
fn axis_bounds(prev: &[u8], next: &[u8], width: u32, height: u32, axis: Axis) -> (u32, u32) {
    match axis {
        Axis::Vertical => {
            let bs = axis_band(prev, next, width, height, true, true);
            let be = axis_band(prev, next, width, height, true, false);
            if bs < height && be < height && bs.saturating_add(be) < height {
                (bs, height - be)
            } else {
                (0, height)
            }
        }
        Axis::Horizontal => {
            let bs = axis_band(prev, next, width, height, false, true);
            let be = axis_band(prev, next, width, height, false, false);
            if bs < width && be < width && bs.saturating_add(be) < width {
                (bs, width - be)
            } else {
                (0, width)
            }
        }
    }
}

/// 组装偏移结果：写入内容范围与已计算的正交轴内容范围。
fn build_offset(
    mut m: AxisMatch,
    line_len: u32,
    bounds: (u32, u32),
    ortho: (u32, u32),
    algorithm: &'static str,
    need_ortho: bool,
) -> OffsetResult {
    m.content_start = bounds.0;
    m.content_end = bounds.1;
    let (os, oe) = if need_ortho && m.confidence >= 0.5 {
        ortho
    } else {
        (0, 0)
    };
    into_offset(m, line_len, algorithm, os, oe)
}

fn zero_result(confidence: f64, algorithm: &'static str) -> OffsetResult {
    OffsetResult {
        dy: 0,
        dx: 0,
        confidence,
        algorithm,
        content_start: 0,
        content_end: 0,
        ortho_start: 0,
        ortho_end: 0,
        axis_len: 0,
    }
}

fn into_offset(
    m: AxisMatch,
    axis_len: u32,
    algorithm: &'static str,
    ortho_start: u32,
    ortho_end: u32,
) -> OffsetResult {
    let (dy, dx) = match m.axis {
        Axis::Vertical => (m.shift, 0),
        Axis::Horizontal => (0, m.shift),
    };
    OffsetResult {
        dy,
        dx,
        confidence: m.confidence,
        algorithm,
        content_start: m.content_start,
        content_end: m.content_end,
        ortho_start,
        ortho_end,
        axis_len,
    }
}

/// 灰色像素值（BGRA/RGBA 取前 3 通道加权）
#[inline]
fn gray_at(frame: &[u8], idx: usize) -> i32 {
    if idx + 2 < frame.len() {
        (frame[idx] as i32 * 299 + frame[idx + 1] as i32 * 587 + frame[idx + 2] as i32 * 114) / 1000
    } else {
        0
    }
}

/// 粗采样数量：边缘固定条带/正交内容范围检测先用粗采样快速排除空白边距，避免 4K 居中页面逐列全扫描
const COARSE_SAMPLES: usize = 64;

/// 在 [lo, hi) 内均匀取最多 `samples` 个位置（去重、升序）
fn coarse_indices(lo: usize, hi: usize, samples: usize) -> Vec<usize> {
    let len = hi.saturating_sub(lo);
    if len == 0 {
        return Vec::new();
    }
    let n = samples.min(len);
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let p = lo + ((i as u64 * len as u64 + (len / 2) as u64) / n as u64) as usize;
        let p = p.min(hi - 1);
        if out.last().copied() != Some(p) {
            out.push(p);
        }
    }
    out
}

/// 第二级较密采样点数：64 点粗采样未发现纹理时，用 256 点单帧纹理探测兜底（捕获窄图标/文字）
const DENSE_TEXTURE_SAMPLES: usize = 256;

/// 列纹理较密探测（仅前一帧，相邻较密采样点灰度差 >= MIN_LINE_EDGE 即有纹理）
fn column_texture_dense(prev: &[u8], width: u32, height: u32, col: u32, row_lo: usize, row_hi: usize) -> bool {
    if width == 0 || height == 0 || row_hi <= row_lo {
        return false;
    }
    let stride = width as usize * 4;
    let cx = col.min(width - 1) as usize * 4;
    let samples = coarse_indices(row_lo, row_hi, DENSE_TEXTURE_SAMPLES);
    let mut prev_g = -1i32;
    for &r in &samples {
        let g = gray_at(prev, r * stride + cx);
        if prev_g >= 0 && (g - prev_g).abs() >= MIN_LINE_EDGE {
            return true;
        }
        prev_g = g;
    }
    false
}

/// 行纹理较密探测（仅前一帧）
fn row_texture_dense(prev: &[u8], width: u32, height: u32, row: u32, col_lo: usize, col_hi: usize) -> bool {
    if width == 0 || height == 0 || col_hi <= col_lo {
        return false;
    }
    let stride = width as usize * 4;
    let base = row.min(height - 1) as usize * stride;
    let samples = coarse_indices(col_lo, col_hi, DENSE_TEXTURE_SAMPLES);
    let mut prev_g = -1i32;
    for &c in &samples {
        let g = gray_at(prev, base + c * 4);
        if prev_g >= 0 && (g - prev_g).abs() >= MIN_LINE_EDGE {
            return true;
        }
        prev_g = g;
    }
    false
}

enum LineKind {
    /// 帧间发生变化的线（滚动内容）
    Changing,
    /// 帧间静止的线；textured 表示线自身有纹理（固定侧栏/表头/滚动条等固定元素，而非空白边距）
    Static { textured: bool },
}

/// 列（垂直滚动时正交于滚动轴）分类：只在行范围 [row_lo, row_hi)（沿滚动轴的内容区）内判断，
/// 避免固定吸顶栏/底栏的纹理污染空白边距列。先粗采样快速判定，仅“可能是有纹理的静止列”才全分辨率确认。
fn column_kind(prev: &[u8], next: &[u8], width: u32, height: u32, col: u32, row_lo: u32, row_hi: u32) -> LineKind {
    let stride = width as usize * 4;
    let cx = col as usize * 4;
    let lo = (row_lo as usize).min(height as usize);
    let hi = (row_hi as usize).min(height as usize);
    if hi <= lo {
        return LineKind::Static { textured: false };
    }
    let samples = coarse_indices(lo, hi, COARSE_SAMPLES);
    let mut hits = 0usize;
    let mut coarse_textured = false;
    let mut prev_g = -1i32;
    let mut next_g = -1i32;
    for &r in &samples {
        let idx = r * stride + cx;
        let pg = gray_at(prev, idx);
        let ng = gray_at(next, idx);
        if (pg - ng).abs() >= LINE_CHANGE_PIXEL_DIFF {
            hits += 1;
            if hits >= LINE_CHANGE_MIN_POSITIONS {
                return LineKind::Changing;
            }
        }
        if prev_g >= 0 && ((pg - prev_g).abs() >= MIN_LINE_EDGE || (ng - next_g).abs() >= MIN_LINE_EDGE) {
            coarse_textured = true;
        }
        prev_g = pg;
        next_g = ng;
    }
    if !coarse_textured {
        // 第二级较密采样兜底：捕获落在 64 点间隙里的窄标签/图标
        if !column_texture_dense(prev, width, height, col, lo, hi) {
            return LineKind::Static { textured: false };
        }
    }
    // 全分辨率确认（仅固定侧栏/滚动条等有纹理的静止列会走到这里，数量有限）
    let mut hits = 0usize;
    let mut textured = false;
    let mut prev_g = -1i32;
    let mut next_g = -1i32;
    for r in lo..hi {
        let idx = r * stride + cx;
        let pg = gray_at(prev, idx);
        let ng = gray_at(next, idx);
        if (pg - ng).abs() >= LINE_CHANGE_PIXEL_DIFF {
            hits += 1;
            if hits >= LINE_CHANGE_MIN_POSITIONS {
                return LineKind::Changing;
            }
        }
        if prev_g >= 0 && ((pg - prev_g).abs() >= MIN_LINE_EDGE || (ng - next_g).abs() >= MIN_LINE_EDGE) {
            textured = true;
        }
        prev_g = pg;
        next_g = ng;
    }
    LineKind::Static { textured }
}

/// 行（水平滚动时正交于滚动轴）分类：只在列范围 [col_lo, col_hi)（沿滚动轴的内容区）内判断。
fn row_kind(prev: &[u8], next: &[u8], width: u32, height: u32, row: u32, col_lo: u32, col_hi: u32) -> LineKind {
    if height == 0 || width == 0 {
        return LineKind::Static { textured: false };
    }
    let stride = width as usize * 4;
    let base = row.min(height - 1) as usize * stride;
    let lo = (col_lo as usize).min(width as usize);
    let hi = (col_hi as usize).min(width as usize);
    if hi <= lo {
        return LineKind::Static { textured: false };
    }
    let samples = coarse_indices(lo, hi, COARSE_SAMPLES);
    let mut hits = 0usize;
    let mut coarse_textured = false;
    let mut prev_g = -1i32;
    let mut next_g = -1i32;
    for &c in &samples {
        let idx = base + c * 4;
        let pg = gray_at(prev, idx);
        let ng = gray_at(next, idx);
        if (pg - ng).abs() >= LINE_CHANGE_PIXEL_DIFF {
            hits += 1;
            if hits >= LINE_CHANGE_MIN_POSITIONS {
                return LineKind::Changing;
            }
        }
        if prev_g >= 0 && ((pg - prev_g).abs() >= MIN_LINE_EDGE || (ng - next_g).abs() >= MIN_LINE_EDGE) {
            coarse_textured = true;
        }
        prev_g = pg;
        next_g = ng;
    }
    if !coarse_textured {
        if !row_texture_dense(prev, width, height, row, lo, hi) {
            return LineKind::Static { textured: false };
        }
    }
    let mut hits = 0usize;
    let mut textured = false;
    let mut prev_g = -1i32;
    let mut next_g = -1i32;
    for c in lo..hi {
        let idx = base + c * 4;
        let pg = gray_at(prev, idx);
        let ng = gray_at(next, idx);
        if (pg - ng).abs() >= LINE_CHANGE_PIXEL_DIFF {
            hits += 1;
            if hits >= LINE_CHANGE_MIN_POSITIONS {
                return LineKind::Changing;
            }
        }
        if prev_g >= 0 && ((pg - prev_g).abs() >= MIN_LINE_EDGE || (ng - next_g).abs() >= MIN_LINE_EDGE) {
            textured = true;
        }
        prev_g = pg;
        next_g = ng;
    }
    LineKind::Static { textured }
}

/// 行粗采样（沿列方向）：返回 (是否变化, 是否有纹理)
fn row_coarse(prev: &[u8], next: &[u8], width: u32, height: u32, row: u32) -> (bool, bool) {
    if width == 0 || height == 0 {
        return (false, false);
    }
    let stride = width as usize * 4;
    let base = row.min(height - 1) as usize * stride;
    let samples = coarse_indices(0, width as usize, COARSE_SAMPLES);
    let mut hits = 0usize;
    let mut textured = false;
    let mut prev_g = -1i32;
    let mut next_g = -1i32;
    for &c in &samples {
        let idx = base + c * 4;
        let pg = gray_at(prev, idx);
        let ng = gray_at(next, idx);
        if (pg - ng).abs() >= LINE_CHANGE_PIXEL_DIFF {
            hits += 1;
            if hits >= LINE_CHANGE_MIN_POSITIONS {
                return (true, false);
            }
        }
        if prev_g >= 0 && ((pg - prev_g).abs() >= MIN_LINE_EDGE || (ng - next_g).abs() >= MIN_LINE_EDGE) {
            textured = true;
        }
        prev_g = pg;
        next_g = ng;
    }
    (false, textured)
}

/// 列粗采样（沿行方向）：返回 (是否变化, 是否有纹理)
fn col_coarse(prev: &[u8], next: &[u8], width: u32, height: u32, col: u32) -> (bool, bool) {
    if width == 0 || height == 0 {
        return (false, false);
    }
    let stride = width as usize * 4;
    let cx = col.min(width - 1) as usize * 4;
    let samples = coarse_indices(0, height as usize, COARSE_SAMPLES);
    let mut hits = 0usize;
    let mut textured = false;
    let mut prev_g = -1i32;
    let mut next_g = -1i32;
    for &r in &samples {
        let idx = r * stride + cx;
        let pg = gray_at(prev, idx);
        let ng = gray_at(next, idx);
        if (pg - ng).abs() >= LINE_CHANGE_PIXEL_DIFF {
            hits += 1;
            if hits >= LINE_CHANGE_MIN_POSITIONS {
                return (true, false);
            }
        }
        if prev_g >= 0 && ((pg - prev_g).abs() >= MIN_LINE_EDGE || (ng - next_g).abs() >= MIN_LINE_EDGE) {
            textured = true;
        }
        prev_g = pg;
        next_g = ng;
    }
    (false, textured)
}

/// 行全分辨率分类
fn row_full_kind(prev: &[u8], next: &[u8], width: u32, height: u32, row: u32) -> LineKind {
    if width == 0 || height == 0 {
        return LineKind::Static { textured: false };
    }
    let stride = width as usize * 4;
    let base = row.min(height - 1) as usize * stride;
    let mut hits = 0usize;
    let mut textured = false;
    let mut prev_g = -1i32;
    let mut next_g = -1i32;
    for c in 0..width as usize {
        let idx = base + c * 4;
        let pg = gray_at(prev, idx);
        let ng = gray_at(next, idx);
        if (pg - ng).abs() >= LINE_CHANGE_PIXEL_DIFF {
            hits += 1;
            if hits >= LINE_CHANGE_MIN_POSITIONS {
                return LineKind::Changing;
            }
        }
        if prev_g >= 0 && ((pg - prev_g).abs() >= MIN_LINE_EDGE || (ng - next_g).abs() >= MIN_LINE_EDGE) {
            textured = true;
        }
        prev_g = pg;
        next_g = ng;
    }
    LineKind::Static { textured }
}

/// 列全分辨率分类
fn col_full_kind(prev: &[u8], next: &[u8], width: u32, height: u32, col: u32) -> LineKind {
    if width == 0 || height == 0 {
        return LineKind::Static { textured: false };
    }
    let stride = width as usize * 4;
    let cx = col.min(width - 1) as usize * 4;
    let mut hits = 0usize;
    let mut textured = false;
    let mut prev_g = -1i32;
    let mut next_g = -1i32;
    for r in 0..height as usize {
        let idx = r * stride + cx;
        let pg = gray_at(prev, idx);
        let ng = gray_at(next, idx);
        if (pg - ng).abs() >= LINE_CHANGE_PIXEL_DIFF {
            hits += 1;
            if hits >= LINE_CHANGE_MIN_POSITIONS {
                return LineKind::Changing;
            }
        }
        if prev_g >= 0 && ((pg - prev_g).abs() >= MIN_LINE_EDGE || (ng - next_g).abs() >= MIN_LINE_EDGE) {
            textured = true;
        }
        prev_g = pg;
        next_g = ng;
    }
    LineKind::Static { textured }
}

/// 沿滚动轴边缘固定条带检测（垂直：行；水平：列）。
/// `from_start=true` 从起点（Up 吸顶栏 / Left 固定左栏）向内扫描；`false` 从末端（Down 固定底栏 / Right 固定右栏）向内扫描。
/// 条带必须同时满足：
/// 1) 帧间完全静止（与滚动无关）；2) 条带内存在纹理（避免把普通空白间隔行/列当成固定条带而截断后续内容）。
fn axis_band(prev: &[u8], next: &[u8], width: u32, height: u32, vertical: bool, from_start: bool) -> u32 {
    let axis_len = if vertical { height } else { width } as usize;
    if axis_len == 0 {
        return 0;
    }
    // 1) 粗采样扫描：确定静止带长度上界，并检查是否出现纹理
    let mut coarse_static = 0usize;
    let mut coarse_textured = false;
    for i in 0..axis_len {
        let pos = (if from_start { i } else { axis_len - 1 - i }) as u32;
        let (changing, textured) = if vertical {
            row_coarse(prev, next, width, height, pos)
        } else {
            col_coarse(prev, next, width, height, pos)
        };
        if changing {
            break;
        }
        if textured {
            coarse_textured = true;
        }
        coarse_static += 1;
    }
    if coarse_static == 0 {
        return 0;
    }
    if !coarse_textured {
        // 64 点粗采样可能漏掉窄纹理（如固定栏中居中的小图标）：用 256 点单帧纹理探测对候选静止带兜底
        for i in 0..coarse_static {
            let pos = (if from_start { i } else { axis_len - 1 - i }) as u32;
            let textured = if vertical {
                row_texture_dense(prev, width, height, pos, 0, width as usize)
            } else {
                column_texture_dense(prev, width, height, pos, 0, height as usize)
            };
            if textured {
                coarse_textured = true;
                break;
            }
        }
        if !coarse_textured {
            return 0;
        }
    }
    // 2) 有纹理的候选静止带：全分辨率从边缘确认实际静止长度，并要求其中确有纹理
    let mut band = 0usize;
    let mut textured_full = false;
    for i in 0..coarse_static {
        let pos = (if from_start { i } else { axis_len - 1 - i }) as u32;
        match if vertical { row_full_kind(prev, next, width, height, pos) } else { col_full_kind(prev, next, width, height, pos) } {
            LineKind::Changing => break,
            LineKind::Static { textured } => {
                if textured {
                    textured_full = true;
                }
                band += 1;
            }
        }
    }
    if band > 0 && textured_full {
        band as u32
    } else {
        0
    }
}

/// 计算正交轴的内容范围 [start, end)（垂直滚动→列范围；水平滚动→行范围）。
/// 只在边缘连续静止带中出现“有纹理的固定条带”（固定侧栏、固定滚动条、固定表头等）时才裁掉边缘带；
/// 纯空白边距（无纹理静止）保留。纹理/静止判断只沿滚动轴内容区 [content_lo, content_hi) 进行，
/// 避免吸顶栏/底栏的纹理把空白边距误判成固定侧栏。
fn ortho_range_for(
    axis: Axis,
    prev: &[u8],
    next: &[u8],
    width: u32,
    height: u32,
    content_lo: u32,
    content_hi: u32,
) -> (u32, u32) {
    let (len, vertical) = match axis {
        Axis::Vertical => (width, true),
        Axis::Horizontal => (height, false),
    };
    if len == 0 {
        return (0, len);
    }
    let kind = |i: u32| -> LineKind {
        if vertical {
            column_kind(prev, next, width, height, i, content_lo, content_hi)
        } else {
            row_kind(prev, next, width, height, i, content_lo, content_hi)
        }
    };

    // 从起点扫描连续的静止线，直到第一个变化的线（滚动内容起点）
    let mut x = 0u32;
    let mut fixed_seen = false;
    let mut found_changing = false;
    while x < len {
        match kind(x) {
            LineKind::Changing => {
                found_changing = true;
                break;
            }
            LineKind::Static { textured } => {
                if textured {
                    fixed_seen = true;
                }
                x += 1;
            }
        }
    }
    if !found_changing {
        return (0, len);
    }
    let start = if fixed_seen { x } else { 0 };

    // 从终点反向扫描连续静止线（尾随边距/固定滚动条/固定侧栏）
    let mut xe = len;
    let mut fixed_seen_r = false;
    while xe > x {
        match kind(xe - 1) {
            LineKind::Changing => break,
            LineKind::Static { textured } => {
                if textured {
                    fixed_seen_r = true;
                }
                xe -= 1;
            }
        }
    }
    let end = if fixed_seen_r { xe } else { len };
    if end <= start {
        return (0, len);
    }
    (start, end)
}

/// 局部对比度多级阈值：像素亮度与该线中位亮度之差达到对应阈值时，在对应平面记一位墨迹。
/// 多个级别保留对比度强度信息（均匀色块/字号/图标亮度差异能区分不同行），各级阈值间隔较大，
/// 对悬停高亮底色造成的抗锯齿亮度小偏移不敏感。
const INK_LEVELS: [i32; 2] = [24, 128];
/// 均匀色线的匹配容差：两侧中位亮度差在此以内视为同一均匀色。
const BASE_MATCH_TOL: i32 = 2;
/// 均匀色线是否“有内容”的底色阈值：与全帧边缘主背景相差超过此值才算内容（吸收悬停浅色底偏移）。
const ACTIVE_BASE_DIFF: i32 = 18;
/// 一条线至少需要的墨迹像素数才因墨迹而活跃（过滤孤立噪点行）
const MIN_ROW_INK: u32 = 2;
/// 一次位移评分至少需要的内容证据（墨迹位数；均匀色线按线长折算）
const MIN_EVIDENCE_BITS: u64 = 24;

/// 一整帧沿某轴的线签名集合（垂直滚动=每行一条线；水平滚动=每列一条线）。
/// 每条线保存：
/// - `base`：该线像素亮度中位数（自适应背景，吸收悬停高亮/选中底色的整体色调偏移）；
/// - `bits`：相对该中位背景的局部对比度多级墨迹位图（见 INK_LEVELS）；
/// - `active`：有内容的线（墨迹足够，或均匀色明显不同于全帧边缘主背景）。
struct LineSigs {
    lines: usize,
    /// 参与签名的线内位置跨度长度（已剔除正交轴固定条带）
    line_len: usize,
    line_words: usize,
    bits: Vec<u64>,
    base: Vec<u8>,
    /// 该线平均局部对比度强度（mean |lum - base|），用于区分均匀色块/亮度略有差异的行
    contrast_mean: Vec<f32>,
    active: Vec<usize>,
}

#[inline]
fn lum_at(frame: &[u8], idx: usize) -> u8 {
    if idx + 2 < frame.len() {
        ((frame[idx] as u32 * 299 + frame[idx + 1] as u32 * 587 + frame[idx + 2] as u32 * 114) / 1000) as u8
    } else {
        0
    }
}

/// 粗网格比较两帧同位置像素差异：变化像素占比很小时视为“几乎静止”。
/// 仅用于避免静止画面把未滚动的内容列误判为固定侧栏而裁掉。
fn frames_nearly_identical(a: &[u8], b: &[u8], width: u32, height: u32) -> bool {
    if width == 0 || height == 0 {
        return true;
    }
    let sx = (width / 64).max(1);
    let sy = (height / 64).max(1);
    let stride = width as usize * 4;
    let w = width as usize;
    let h = height as usize;
    let mut total = 0u32;
    let mut changed = 0u32;
    let mut y = 0usize;
    while y < h {
        let row = y * stride;
        let mut x = 0usize;
        while x < w {
            let i = row + x * 4;
            if i + 2 < a.len() && i + 2 < b.len() {
                let d0 = (a[i] as i32 - b[i] as i32).abs();
                let d1 = (a[i + 1] as i32 - b[i + 1] as i32).abs();
                let d2 = (a[i + 2] as i32 - b[i + 2] as i32).abs();
                if d0.max(d1).max(d2) > 8 {
                    changed += 1;
                }
                total += 1;
            }
            x += sx as usize;
        }
        y += sy as usize;
    }
    total > 0 && (changed as f64) <= total as f64 * 0.012
}

/// 逐线计算中位亮度与局部对比度多级墨迹位图。
/// 垂直轴：线 = 行，线内位置 = 列；水平轴：线 = 列，线内位置 = 行。
/// `pos_range` 为线内参与签名计算的位置跨度（正交轴内容范围；无效时回退全长）。
fn build_line_sigs(
    frame: &[u8],
    width: u32,
    height: u32,
    axis: Axis,
    pos_range: (u32, u32),
) -> LineSigs {
    let w = width as usize;
    let h = height as usize;
    let stride = w * 4;
    let (lines, max_len) = match axis {
        Axis::Vertical => (h, w),
        Axis::Horizontal => (w, h),
    };
    let vertical = matches!(axis, Axis::Vertical);
    let mut span_lo = (pos_range.0 as usize).min(max_len);
    let mut span_hi = (pos_range.1 as usize).min(max_len);
    if span_hi <= span_lo {
        span_lo = 0;
        span_hi = max_len;
    }
    let line_len = span_hi - span_lo;
    let plane_words = (line_len + 63) / 64;
    let line_words = plane_words * INK_LEVELS.len();
    let mut bits = vec![0u64; lines * line_words];
    let mut base = vec![0u8; lines];
    let mut contrast_mean = vec![0.0f32; lines];
    let mut ink = vec![0u32; lines];
    let mut hist = [0u32; 256];
    for li in 0..lines {
        let (line_start, step) = if vertical {
            (li * stride + span_lo * 4, 4usize)
        } else {
            (span_lo * stride + li * 4, stride)
        };
        let last_idx = line_start + (line_len - 1) * step;
        if last_idx + 2 >= frame.len() {
            continue;
        }
        hist.fill(0);
        for q in 0..line_len {
            hist[lum_at(frame, line_start + q * step) as usize] += 1;
        }
        // 行/列背景取亮度众数（出现最多的颜色），而不是中位数：
        // 文字密集行中位亮度容易落在抗锯齿/前景区间，少量像素变化就会让中位数大幅漂移；
        // 众数稳定落在页面/悬停底色上（白底、浅蓝高亮底等），与真实背景色调一致。
        let mut med = 255u8;
        let mut med_c = 0u32;
        for (v, &c) in hist.iter().enumerate() {
            if c > med_c {
                med_c = c;
                med = v as u8;
            }
        }
        base[li] = med;
        let med_i = med as i32;
        let mut count = 0u32;
        let mut d_sum = 0u64;
        let rowbits = &mut bits[li * line_words..(li + 1) * line_words];
        for q in 0..line_len {
            let d = (lum_at(frame, line_start + q * step) as i32 - med_i).abs();
            d_sum += d as u64;
            if d >= INK_LEVELS[0] {
                let word = q >> 6;
                let mask = 1u64 << (q & 63);
                rowbits[word] |= mask;
                count += 1;
                for (plane, &thr) in INK_LEVELS.iter().enumerate().skip(1) {
                    if d >= thr {
                        rowbits[plane * plane_words + word] |= mask;
                    } else {
                        break;
                    }
                }
            }
        }
        ink[li] = count;
        contrast_mean[li] = d_sum as f32 / line_len as f32;
    }
    // 全帧主背景：取参与跨度两端的边缘像素亮度众数（页边背景色）。
    // 用边缘而非全图众数，避免大片色块内容（如居中大图）盖过真正页面底色。
    let edge_q: Vec<usize> = if line_len >= 4 {
        vec![0, 1, line_len - 2, line_len - 1]
    } else if line_len == 0 {
        vec![]
    } else {
        (0..line_len).collect()
    };
    let mut edge_hist = [0u32; 256];
    let mut edge_total = 0u32;
    for li in 0..lines {
        let (line_start, step) = if vertical {
            (li * stride + span_lo * 4, 4usize)
        } else {
            (span_lo * stride + li * 4, stride)
        };
        let last_idx = line_start + (line_len - 1) * step;
        if line_len == 0 || last_idx + 2 >= frame.len() {
            continue;
        }
        for &q in &edge_q {
            edge_hist[lum_at(frame, line_start + q * step) as usize] += 1;
            edge_total += 1;
        }
    }
    let mut bg = 255u8;
    let mut best_c = 0u32;
    if edge_total > 0 {
        for (v, &c) in edge_hist.iter().enumerate() {
            if c > best_c {
                best_c = c;
                bg = v as u8;
            }
        }
    }
    let min_ink = if line_len < 16 { 1 } else { MIN_ROW_INK };
    let mut active = Vec::new();
    for i in 0..lines {
        if ink[i] >= min_ink || (base[i] as i32 - bg as i32).abs() > ACTIVE_BASE_DIFF {
            active.push(i);
        }
    }
    LineSigs { lines, line_len, line_words, bits, base, contrast_mean, active }
}

fn analyze_axis(
    prev_frame: &[u8],
    next_frame: &[u8],
    width: u32,
    height: u32,
    axis: Axis,
    pos_range: (u32, u32),
) -> AxisData {
    AxisData {
        prev: build_line_sigs(prev_frame, width, height, axis, pos_range),
        next: build_line_sigs(next_frame, width, height, axis, pos_range),
    }
}

/// 比较两条线：返回 (不一致比例 0..1, 内容证据量)。None 表示两条线均无可用证据。
/// 有墨迹时用各级位图的异或位数 / 并集位数，与背景色调无关；
/// 两侧均无墨迹（对比度都低于最低阈值）的均匀色线比较中位亮度（超过 BASE_MATCH_TOL 记为不一致）。
fn line_mismatch(prev: &LineSigs, pi: usize, next: &LineSigs, ni: usize) -> Option<(f64, u64)> {
    let lw = prev.line_words;
    if pi >= prev.lines || ni >= next.lines || next.line_words != lw || lw == 0 {
        return None;
    }
    let pb = &prev.bits[pi * lw..(pi + 1) * lw];
    let nb = &next.bits[ni * lw..(ni + 1) * lw];
    let mut union = 0u64;
    let mut diff = 0u64;
    for k in 0..lw {
        let a = pb[k];
        let b = nb[k];
        union += (a | b).count_ones() as u64;
        diff += (a ^ b).count_ones() as u64;
    }
    let base_ev = ((prev.line_len / 8).max(4)) as u64;
    if union > 0 {
        let shape = diff as f64 / union as f64;
        // 形状位图完全一致时，再比较平均对比度强度以区分亮度略有差异的均匀色块/大字号行。
        // 仅 shape==0 时启用：真实文字行受悬停底色/ClearType 抗锯齿影响会有少量位翻转，
        // 其对比度均值差异不代表错位，不能参与打分。
        if diff == 0 {
            let md = (prev.contrast_mean[pi] - next.contrast_mean[ni]).abs() as f64;
            let scalar = (md / 8.0).clamp(0.0, 1.0);
            Some((shape.max(scalar), union))
        } else {
            Some((shape, union))
        }
    } else {
        let d = (prev.base[pi] as i32 - next.base[ni] as i32).abs();
        if d > BASE_MATCH_TOL {
            Some((1.0, base_ev))
        } else {
            Some((0.0, base_ev))
        }
    }
}

/// 活跃线索引切片中，落在候选位移有效重叠区内的子区间 [a, b)（索引到 active 数组）
fn overlap_active_range(active: &[usize], shift: i32, span_lo: usize, span_hi: usize) -> (usize, usize) {
    let (lo, hi) = if shift >= 0 {
        ((shift + span_lo as i32).max(span_lo as i32), span_hi as i32)
    } else {
        (span_lo as i32, span_hi as i32 + shift)
    };
    let lo = lo.max(0) as usize;
    let hi = hi.max(0) as usize;
    let a = active.partition_point(|&x| x < lo);
    let b = active.partition_point(|&x| x < hi);
    (a, b)
}

/// 在重叠区活跃线切片 [a, b) 上评估候选位移：
/// - `mode == 0`：评估切片内全部活跃线；
/// - `mode == 1/2`：在整个切片上均匀抽样 `sample_n` 条，只取偶数/奇数位（选择集/验证集各半）。
/// 返回 (平均不一致比例, 总证据, 线对数)；证据不足时比例为 None。
fn score_shift_sample(
    prev: &LineSigs,
    next: &LineSigs,
    active: &[usize],
    a: usize,
    b: usize,
    shift: i32,
    mode: u8,
    sample_n: usize,
) -> (Option<f64>, u64, u32) {
    let len = b.saturating_sub(a);
    if len == 0 {
        return (None, 0, 0);
    }
    let mut evidence = 0u64;
    let mut pairs = 0u32;
    let mut weighted = 0.0f64;
    let mut process = |j: usize| {
        let k = j as i32 - shift;
        if k < 0 || k as usize >= next.lines {
            return;
        }
        if let Some((ratio, ev)) = line_mismatch(prev, j, next, k as usize) {
            weighted += ratio * ev as f64;
            evidence += ev;
            pairs += 1;
        }
    };
    if mode == 0 {
        for idx in a..b {
            process(active[idx]);
        }
    } else {
        let n = sample_n.min(len);
        let parity = mode - 1;
        for i in (0..n).filter(|i| (i % 2) as u8 == parity) {
            let p = ((i * len + len / 2) / n).min(len - 1);
            process(active[a + p]);
        }
        if parity == 0 {
            // 选择集始终包含重叠区首尾活跃行：大片重复内容里错误位移往往只错位边界行，
            // 均匀抽样可能漏掉它们，导致多个位移并列满分。
            process(active[a]);
            if len > 1 {
                process(active[b - 1]);
            }
        }
    }
    if pairs < 2 || evidence < MIN_EVIDENCE_BITS {
        return (None, evidence, pairs);
    }
    // 按证据量（墨迹位数）加权的平均不一致比例：墨迹极少的行（例如只含异步加载小图标的
    // 行内边距）权重很低，不会因图标占位/加载变化主导整体评分；内容饱满的行占主导。
    // 用加权平均而非中位数：大片重复行/色块里，错误位移往往只错位少量边界行（中位数会被
    // 大量“行内完全相同”的行稀释成 0）。
    (Some(weighted / evidence as f64), evidence, pairs)
}

/// 在单个轴上搜索带符号位移并计算置信度。
/// `bounds` 为沿滚动轴的固定条带检测内容范围（剔除吸顶栏/固定底栏等）。
fn evaluate_axis(data: &AxisData, axis: Axis, line_len: u32, hint: i32, bounds: (u32, u32)) -> AxisEval {
    let len = line_len as usize;
    let span_lo = (bounds.0 as usize).min(len);
    let span_hi = (bounds.1 as usize).min(len).max(span_lo);
    if span_hi <= span_lo {
        return AxisEval::LowInfo;
    }
    let prev = &data.prev;
    let next = &data.next;
    if prev.line_words == 0 || next.line_words == 0 {
        return AxisEval::LowInfo;
    }
    let raw_active: Vec<usize> = prev
        .active
        .iter()
        .copied()
        .filter(|&i| i >= span_lo && i < span_hi)
        .collect();
    let any_next = next
        .active
        .iter()
        .filter(|&&i| i >= span_lo && i < span_hi)
        .count();
    if raw_active.is_empty() && any_next == 0 {
        return AxisEval::LowInfo;
    }
    if raw_active.len() < MIN_ACTIVE_LINES {
        return if raw_active.is_empty() { AxisEval::LowInfo } else { AxisEval::Static };
    }

    let (max_shift, _) = search_bounds(line_len);
    let total = (2 * max_shift + 1) as usize;
    // 每次评分允许的活跃线数量上限（按位移数 × 位图字数做预算，保证大分辨率下仍可控）
    let base_ops = (total as u64).saturating_mul(prev.line_words.max(1) as u64).max(1);
    let eval_cap = (2_000_000u64 / base_ops).clamp(16, 320) as usize;
    let mut scores = vec![f64::MAX; total];
    for idx in 0..total {
        let shift = idx as i32 - max_shift;
        let (a, b) = overlap_active_range(&raw_active, shift, span_lo, span_hi);
        let len = b.saturating_sub(a);
        let (mode, sample_n) = if len <= eval_cap { (0u8, len) } else { (1u8, (eval_cap * 2).min(len)) };
        let (sc, _, _) = score_shift_sample(prev, next, &raw_active, a, b, shift, mode, sample_n);
        if let Some(s) = sc {
            scores[idx] = s;
        }
    }

    let mut best_idx = 0usize;
    for i in 1..total {
        if scores[i] < scores[best_idx] {
            best_idx = i;
        }
    }
    if scores[best_idx] >= f64::MAX / 2.0 {
        return AxisEval::LowInfo;
    }
    let min_score = scores[best_idx];

    // hint 只用于在“连续平台”内选点：相邻位移分数同样接近最优（低纹理/平滑内容常见）。
    // 孤立周期别名邻域分数很高，不会被 hint 选中。
    let h = hint.clamp(-max_shift, max_shift);
    let hint_idx = (h + max_shift) as usize;
    let mut hint_used = false;
    let hint_eps = 0.03;
    if hint != 0 && hint_idx < total && scores[hint_idx] <= min_score + hint_eps {
        let near = |i: usize| i < total && scores[i] <= min_score + hint_eps;
        let has_neighbor = (hint_idx > 0 && near(hint_idx - 1))
            || (hint_idx + 1 < total && near(hint_idx + 1))
            || (hint_idx >= 2 && near(hint_idx - 2))
            || (hint_idx + 2 < total && near(hint_idx + 2));
        let near_count = scores
            .iter()
            .filter(|&&sc| sc < f64::MAX / 2.0 && sc <= min_score + hint_eps)
            .count();
        if (has_neighbor || near_count == 1) && scores[hint_idx] < f64::MAX / 2.0 {
            best_idx = hint_idx;
            hint_used = true;
        }
    }
    let best_shift = best_idx as i32 - max_shift;
    let best_score = scores[best_idx];

    // 唯一性：除最优位移本身外的次优必须明显更差（相邻位移也计入，避免相邻平台被当作唯一解）
    let mut second_score = f64::MAX;
    for (idx, &sc) in scores.iter().enumerate() {
        let shift = idx as i32 - max_shift;
        if shift != best_shift && sc < second_score {
            second_score = sc;
        }
    }
    let mut unique = if second_score >= f64::MAX / 2.0 {
        true
    } else if best_score < 0.05 {
        second_score >= best_score + 0.002
    } else if best_score < 0.15 {
        second_score - best_score >= 0.05
    } else if best_score < 0.30 {
        second_score - best_score >= 0.10
    } else {
        second_score >= best_score + 0.12 && second_score >= best_score * 1.30
    };
    // 亚像素/平滑滚动产生的“相邻两位移并列平台”：例如内容实际位移 10.5px 时，整数候选
    // 10 与 11 的墨迹分数接近，而第三名明显更差。此时不应判为歧义拒绝（否则亚像素/插值
    // 渲染的应用在慢速平滑滚动时永远匹配失败）；限制为最多 3 个相邻候选且远处明显更差。
    if !unique {
        let near_eps = 0.05;
        let mut near_shifts: Vec<i32> = Vec::new();
        for (idx, &sc) in scores.iter().enumerate() {
            if sc < f64::MAX / 2.0 && sc <= best_score + near_eps {
                near_shifts.push(idx as i32 - max_shift);
            }
        }
        if near_shifts.len() >= 2 && near_shifts.len() <= 3 {
            let min_s = *near_shifts.iter().min().unwrap();
            let max_s = *near_shifts.iter().max().unwrap();
            if max_s - min_s <= 2 {
                let mut far = f64::MAX;
                for (idx, &sc) in scores.iter().enumerate() {
                    let sh = idx as i32 - max_shift;
                    if sc < f64::MAX / 2.0 && (sh < min_s || sh > max_s) && sc < far {
                        far = sc;
                    }
                }
                let far_gap = if best_score < 0.15 { 0.10 } else { 0.05 };
                if far >= best_score + far_gap {
                    unique = true;
                }
            }
        }
    }
    // 连续平台 + hint 选点：平台内各相邻位移分数接近，允许按 hint 选定（仅当所有近优候选都
    // 集中在 hint 选中的平台附近；远处的周期别名仍会破坏连续性而被拒绝）。
    if !unique && hint_used {
        let contiguous = scores.iter().enumerate().all(|(idx, &sc)| {
            if sc >= f64::MAX / 2.0 || sc > best_score + 0.06 {
                true
            } else {
                (idx as i32 - max_shift - best_shift).abs() <= 3
            }
        });
        let has_neighbor = (best_idx > 0 && scores[best_idx - 1] <= best_score + hint_eps)
            || (best_idx + 1 < total && scores[best_idx + 1] <= best_score + hint_eps);
        if contiguous && has_neighbor {
            unique = true;
        }
    }

    // 重叠区活跃线较多（超过单次评分上限）时，用另一半抽样的活跃线做独立交叉复核；
    // 活跃线本来就不多时选择集已经覆盖全部重叠内容，无需再拆半。
    let (va, vb) = overlap_active_range(&raw_active, best_shift, span_lo, span_hi);
    let vlen = vb.saturating_sub(va);
    let verify_ok = if vlen <= eval_cap {
        true
    } else {
        let sample_n = (eval_cap * 2).min(vlen);
        let (vsc, vev, vp) = score_shift_sample(prev, next, &raw_active, va, vb, best_shift, 2, sample_n);
        match vsc {
            Some(v) => {
                let limit = (best_score + 0.18).min(0.65);
                v <= limit && vev >= MIN_EVIDENCE_BITS / 2 && vp >= 1
            }
            None => false,
        }
    };

    let base_conf: f64 = if best_score < 0.20 {
        0.95
    } else if best_score < 0.32 {
        0.85
    } else if best_score < 0.45 {
        0.70
    } else if best_score < 0.58 {
        0.50
    } else {
        0.0
    };
    // 搜索边界哨兵：最优位移恰在最大搜索半径（最小重叠）时，只有近乎完美匹配才接受，
    // 避免平滑/模糊内容把略超上限的真实位移钳到边界后以高置信输出。
    let at_boundary = best_shift == max_shift || best_shift == -max_shift;
    let boundary_bad = at_boundary && best_score >= 0.08;
    let confidence = if !unique || !verify_ok || boundary_bad {
        base_conf.min(0.25)
    } else {
        base_conf
    };
    let content_start = *raw_active.first().unwrap_or(&0) as u32;
    let content_end = (*raw_active.last().unwrap_or(&0) as u32 + 1).min(line_len);

    AxisEval::Match(AxisMatch {
        axis,
        shift: best_shift,
        score: best_score,
        confidence,
        content_start,
        content_end,
    })
}

/// 提取一条全高列（垂直方向）的灰度信号（单测使用）
/// 4 级阈值掩码：低 k 位全 1 表示该像素对比度跨过了前 k 个阈值（与批量签名位图语义一致）
#[inline]
fn level_mask(d: i32) -> u8 {
    let mut m = 0u8;
    for (i, &t) in INK_LEVELS.iter().enumerate() {
        if d >= t {
            m |= 1 << i;
        } else {
            break;
        }
    }
    m
}

/// 比较两段等长 RGBA 像素线（任意步长），返回 (不一致比例, 证据量)。
/// 供拼接器的重叠区校验复用与匹配器一致的局部对比度墨迹度量：
/// 以各自线中位亮度为背景，比较多级对比度掩码，容忍悬停高亮底色等整体色调偏移。
pub(crate) fn span_mismatch(
    frame_a: &[u8],
    start_a: usize,
    step_a: usize,
    frame_b: &[u8],
    start_b: usize,
    step_b: usize,
    len: usize,
) -> Option<(f64, u64)> {
    if len == 0 {
        return None;
    }
    if start_a + (len - 1) * step_a + 2 >= frame_a.len()
        || start_b + (len - 1) * step_b + 2 >= frame_b.len()
    {
        return None;
    }
    let mut hist_a = [0u32; 256];
    let mut hist_b = [0u32; 256];
    for q in 0..len {
        hist_a[lum_at(frame_a, start_a + q * step_a) as usize] += 1;
        hist_b[lum_at(frame_b, start_b + q * step_b) as usize] += 1;
    }
    let median = |hist: &[u32; 256]| -> u8 {
        let mut acc = 0u32;
        for (v, &c) in hist.iter().enumerate() {
            acc += c;
            if acc as usize * 2 >= len {
                return v as u8;
            }
        }
        255
    };
    let med_a = median(&hist_a) as i32;
    let med_b = median(&hist_b) as i32;
    let mut union = 0u64;
    let mut diff = 0u64;
    let mut sum_a = 0u64;
    let mut sum_b = 0u64;
    for q in 0..len {
        let da = (lum_at(frame_a, start_a + q * step_a) as i32 - med_a).abs();
        let db = (lum_at(frame_b, start_b + q * step_b) as i32 - med_b).abs();
        sum_a += da as u64;
        sum_b += db as u64;
        let ma = level_mask(da);
        let mb = level_mask(db);
        union += (ma | mb).count_ones() as u64;
        diff += (ma ^ mb).count_ones() as u64;
    }
    let base_ev = ((len / 8).max(4)) as u64;
    if union > 0 {
        let shape = diff as f64 / union as f64;
        if diff == 0 {
            let mean_a = sum_a as f64 / len as f64;
            let mean_b = sum_b as f64 / len as f64;
            let scalar = ((mean_a - mean_b).abs() / 8.0).clamp(0.0, 1.0);
            Some((shape.max(scalar), union))
        } else {
            Some((shape, union))
        }
    } else if med_a >= 205 && med_b >= 205 {
        // 两侧都是无墨迹的亮底（白底/悬停浅蓝底等整体色调偏移）：视为空白匹配，不提供证据
        Some((0.0, 0))
    } else if (med_a - med_b).abs() > BASE_MATCH_TOL {
        Some((1.0, base_ev))
    } else {
        Some((0.0, base_ev))
    }
}

#[cfg(test)]
fn extract_column(frame: &[u8], width: u32, height: u32, col: u32) -> Vec<u8> {
    let col = col.min(width - 1) as usize;
    let stride = width as usize * 4;
    let mut signal = Vec::with_capacity(height as usize);
    for row in 0..height as usize {
        let idx = row * stride + col * 4;
        if idx + 2 < frame.len() {
            let gray = (frame[idx] as u32 * 299
                + frame[idx + 1] as u32 * 587
                + frame[idx + 2] as u32 * 114)
                / 1000;
            signal.push(gray as u8);
        } else {
            signal.push(0);
        }
    }
    signal
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_column_all_white() {
        let width = 4u32;
        let height = 4u32;
        let frame = vec![255u8; (width * height * 4) as usize];
        let signal = extract_column(&frame, width, height, 1);
        assert_eq!(signal.len(), 4);
        assert!(signal.iter().all(|&v| v == 255));
    }

    #[test]
    fn test_compute_offset_detects_scroll() {
        let width = 200u32;
        let height = 300u32;
        // 2D 伪随机纹理（无周期性），保证只有正确位移能匹配；内容向上滚 50px
        let frame_a = make_2d_frame(width, height, 0, 0);
        let frame_b = make_2d_frame(width, height, 0, 50);

        let off = compute_offset(&frame_a, &frame_b, width, height, 40, 0.6, "vertical");
        assert!((off.dy - 50).abs() <= 1, "期望 dy≈50，实际 {}", off.dy);
        assert!(off.confidence > 0.8, "置信度过低: {}", off.confidence);
    }

    #[test]
    fn test_small_selection_does_not_panic() {
        // length ∈ [10, 16] 曾触发 i32::clamp(min > max) panic
        for height in 10u32..=17 {
            let (max_shift, min_overlap) = search_bounds(height);
            assert!(max_shift >= 2 && max_shift <= height as i32 - 4);
            assert!(min_overlap >= 4);
            let width = 40u32;
            let a = vec![10u8; (width * height * 4) as usize];
            let b = vec![20u8; (width * height * 4) as usize];
            let off = compute_offset(&a, &b, width, height, 1, 0.4, "vertical");
            assert_eq!(off.confidence, 0.0, "纯色帧应无置信度");
            assert!(off.dy >= 0 && off.dy <= max_shift, "height={} dy={}", height, off.dy);
        }
    }

    #[test]
    fn test_overlap_is_never_too_small() {
        let width = 64u32;
        let height = 32u32;
        // 两帧独立的伪随机噪声：任何位移都几乎不可能偶然匹配；
        // 断言低置信且 |dy| 落在最大搜索范围内。
        let make = |seed: u32| -> Vec<u8> {
            let mut state = seed.wrapping_mul(0x9E37_79B9).wrapping_add(0x1234_5678);
            let mut buf = vec![0u8; (width * height * 4) as usize];
            for px in buf.chunks_exact_mut(4) {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                let g = (state >> 24) as u8;
                px[0] = g;
                px[1] = g;
                px[2] = g;
                px[3] = 255;
            }
            buf
        };
        let off = compute_offset(&make(1), &make(0xDEAD_BEEF), width, height, 1, 0.4, "vertical");
        assert!(
            off.dy.abs() <= height as i32 - 4,
            "dy={} 应满足 |dy| <= height-4",
            off.dy
        );
        assert!(off.confidence < 0.5, "随机噪声不应得到高置信匹配: {}", off.confidence);
    }

    /// 生成每行互不相同的伪随机纹理帧（row_offset 模拟垂直滚动）
    fn make_textured_frame(width: u32, height: u32, row_offset: u32) -> Vec<u8> {
        let mut buf = vec![0u8; (width * height * 4) as usize];
        for row in 0..height {
            let mut state = (row + row_offset)
                .wrapping_mul(0x9E37_79B9)
                .wrapping_add(0x1234_5678);
            for col in 0..width {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                let g = (state >> 24) as u8;
                let idx = ((row * width + col) * 4) as usize;
                buf[idx] = g;
                buf[idx + 1] = g;
                buf[idx + 2] = g;
                buf[idx + 3] = 255;
            }
        }
        buf
    }

    /// 生成二维伪随机纹理帧：视口内容起点为 (col_offset, row_offset)
    fn make_2d_frame(width: u32, height: u32, col_offset: u32, row_offset: u32) -> Vec<u8> {
        let mut buf = vec![0u8; (width * height * 4) as usize];
        for row in 0..height {
            for col in 0..width {
                let x = col + col_offset;
                let y = row + row_offset;
                let mut h = x
                    .wrapping_mul(0x9E37_79B1)
                    ^ y.wrapping_mul(0x85EB_CA77)
                    ^ 0x1234_5678;
                h ^= h >> 13;
                h = h.wrapping_mul(0xC2B2_AE3D);
                h ^= h >> 16;
                let g = (h & 0xff) as u8;
                let idx = ((row * width + col) * 4) as usize;
                buf[idx] = g;
                buf[idx + 1] = g;
                buf[idx + 2] = g;
                buf[idx + 3] = 255;
            }
        }
        buf
    }

    #[test]
    fn test_fixed_sidebar_does_not_break_match() {
        let width = 400u32;
        let height = 240u32;
        let mut a = make_textured_frame(width, height, 0);
        let mut b = make_textured_frame(width, height, 40);
        // 左侧 30% 为不随滚动变化的固定侧栏（同一纹理覆盖两帧）
        let sidebar_w = (width * 30 / 100) as usize;
        let sidebar = make_textured_frame(sidebar_w as u32, height, 999);
        for row in 0..height as usize {
            let dst = row * width as usize * 4;
            let src = row * sidebar_w * 4;
            a[dst..dst + sidebar_w * 4].copy_from_slice(&sidebar[src..src + sidebar_w * 4]);
            b[dst..dst + sidebar_w * 4].copy_from_slice(&sidebar[src..src + sidebar_w * 4]);
        }
        let off = compute_offset(&a, &b, width, height, 1, 0.4, "vertical");
        assert!((off.dy - 40).abs() <= 1, "dy={}", off.dy);
        assert!(off.confidence >= 0.5, "conf={}", off.confidence);
        // 正交轴（列）的内容范围应剔除左侧 30% 固定侧栏
        assert_eq!(off.ortho_start, 120, "ortho={:?}", off);
        assert_eq!(off.ortho_end, width, "ortho={:?}", off);
    }

    #[test]
    fn test_periodic_content_is_rejected() {
        let width = 200u32;
        let height = 300u32;
        let make = |offset: u32| -> Vec<u8> {
            let mut buf = vec![0u8; (width * height * 4) as usize];
            for row in 0..height {
                // 周期 20 行的条纹：位移为 20 的倍数时都会“完美匹配”，存在歧义
                let g = (((row + offset) % 20) * 10) as u8;
                for col in 0..width {
                    let idx = ((row * width + col) * 4) as usize;
                    buf[idx] = g;
                    buf[idx + 1] = g;
                    buf[idx + 2] = g;
                    buf[idx + 3] = 255;
                }
            }
            buf
        };
        let off = compute_offset(&make(0), &make(50), width, height, 1, 0.4, "vertical");
        assert!(off.confidence < 0.5, "周期内容不应被当作唯一匹配: conf={}", off.confidence);
    }

    #[test]
    fn test_static_frame_returns_zero_offset() {
        let width = 200u32;
        let height = 200u32;
        let a = make_textured_frame(width, height, 0);
        let off = compute_offset(&a, &a, width, height, 1, 0.4, "vertical");
        assert_eq!(off.dy, 0);
        assert!(off.confidence >= 0.9, "conf={}", off.confidence);
    }

    #[test]
    fn test_sticky_header_does_not_break_match() {
        let width = 400u32;
        let height = 300u32;
        let mut a = make_textured_frame(width, height, 0);
        let mut b = make_textured_frame(width, height, 48);
        // 顶部 25% 为固定不动的 sticky header（两帧相同）
        let header_h = (height * 25 / 100) as usize;
        let header = make_textured_frame(width, header_h as u32, 4242);
        let header_bytes = header_h * width as usize * 4;
        a[..header_bytes].copy_from_slice(&header);
        b[..header_bytes].copy_from_slice(&header);
        let off = compute_offset(&a, &b, width, height, 1, 0.4, "vertical");
        assert!((off.dy - 48).abs() <= 1, "dy={}", off.dy);
        assert!(off.confidence >= 0.5, "conf={}", off.confidence);
        // 沿滚动轴的内容范围应剔除顶部 25% 固定吸顶栏（75 行）
        assert_eq!(off.content_start, 75, "range={:?}", off);
        assert_eq!(off.content_end, height, "range={:?}", off);
    }

    #[test]
    fn test_sparse_page_matches_without_blank_dilution() {
        let width = 200u32;
        let height = 300u32;
        let make = |offset: u32| -> Vec<u8> {
            let mut buf = vec![255u8; (width * height * 4) as usize];
            for row in 0..height {
                if (row + offset) % 10 == 0 {
                    let g = ((((row + offset) / 10) * 37 + 11) % 256) as u8;
                    for col in 0..width {
                        let idx = ((row * width + col) * 4) as usize;
                        buf[idx] = g;
                        buf[idx + 1] = g;
                        buf[idx + 2] = g;
                    }
                }
            }
            buf
        };
        let off = compute_offset(&make(0), &make(40), width, height, 1, 0.4, "vertical");
        assert!((off.dy - 40).abs() <= 1, "dy={}", off.dy);
        assert!(off.confidence >= 0.5, "conf={}", off.confidence);
    }

    #[test]
    fn test_large_displacement_near_min_overlap() {
        let width = 200u32;
        let height = 300u32;
        let a = make_textured_frame(width, height, 0);
        let b = make_textured_frame(width, height, 250); // 仅剩 50 行重叠（约 16.7%）
        let off = compute_offset(&a, &b, width, height, 1, 0.4, "vertical");
        assert!((off.dy - 250).abs() <= 1, "dy={}", off.dy);
        assert!(off.confidence >= 0.5, "conf={}", off.confidence);
    }

    #[test]
    fn test_upward_scroll_negative_dy() {
        let width = 200u32;
        let height = 300u32;
        let prev = make_textured_frame(width, height, 50); // 视口较低
        let next = make_textured_frame(width, height, 0); // 向上滚 50（内容下移）
        let off = compute_offset(&prev, &next, width, height, 1, 0.4, "vertical");
        assert!((off.dy + 50).abs() <= 1, "期望 dy≈-50，实际 {}", off.dy);
        assert!(off.confidence >= 0.5, "conf={}", off.confidence);
        assert_eq!(off.dx, 0);
    }

    #[test]
    fn test_auto_detects_four_directions() {
        let width = 220u32;
        let height = 180u32;
        let base = make_2d_frame(width, height, 0, 0);
        // 向下（内容上移 40）
        let off = compute_offset(&base, &make_2d_frame(width, height, 0, 40), width, height, 0, 0.4, "auto");
        assert_eq!((off.dx, off.dy), (0, 40), "down: {:?}", off);
        assert!(off.confidence >= 0.5);
        // 向上（内容下移 40）：prev 是下方视口，next 是上方视口
        let off = compute_offset(&make_2d_frame(width, height, 0, 40), &base, width, height, 0, 0.4, "auto");
        assert_eq!((off.dx, off.dy), (0, -40), "up: {:?}", off);
        assert!(off.confidence >= 0.5);
        // 向右（内容左移 40）：新帧显示内容列 +40
        let off = compute_offset(&base, &make_2d_frame(width, height, 40, 0), width, height, 0, 0.4, "auto");
        assert_eq!((off.dx, off.dy), (40, 0), "right: {:?}", off);
        assert!(off.confidence >= 0.5);
        // 向左（内容右移 40）：prev 是右侧视口，next 是左侧视口
        let off = compute_offset(&make_2d_frame(width, height, 40, 0), &base, width, height, 0, 0.4, "auto");
        assert_eq!((off.dx, off.dy), (-40, 0), "left: {:?}", off);
        assert!(off.confidence >= 0.5);
    }

    #[test]
    fn test_horizontal_forced_ignores_vertical() {
        let width = 220u32;
        let height = 180u32;
        let base = make_2d_frame(width, height, 0, 0);
        let next = make_2d_frame(width, height, 0, 40); // 仅垂直位移
        let off = compute_offset(&base, &next, width, height, 0, 0.4, "horizontal");
        assert_eq!(off.dy, 0);
        // 水平方向不应把垂直移动误判为水平滚动
        assert!(off.confidence < 0.5, "conf={} dx={}", off.confidence, off.dx);
    }

    /// 把左侧 `sidebar_w` 列覆盖为两帧完全相同的固定纹理侧栏
    fn overlay_fixed_sidebar(a: &mut [u8], b: &mut [u8], width: u32, height: u32, sidebar_w: u32) {
        let sidebar = make_2d_frame(sidebar_w, height, 777, 555);
        let row_bytes = sidebar_w as usize * 4;
        for row in 0..height as usize {
            let dst = row * width as usize * 4;
            let src = row * row_bytes;
            a[dst..dst + row_bytes].copy_from_slice(&sidebar[src..src + row_bytes]);
            b[dst..dst + row_bytes].copy_from_slice(&sidebar[src..src + row_bytes]);
        }
    }

    #[test]
    fn test_fixed_sidebar_over_half_width_does_not_swallow_motion() {
        // 左侧 52.5% 是带纹理且完全静止的固定侧栏：超过半数采样列帧间不变。
        // 若不剔除静止线，中位差被侧栏主导 → shift=0 高置信“静止”，真实位移被吞。
        let width = 800u32;
        let height = 300u32;
        let mut a = make_2d_frame(width, height, 0, 0);
        let mut b = make_2d_frame(width, height, 0, 40);
        overlay_fixed_sidebar(&mut a, &mut b, width, height, 420);
        let off = compute_offset(&a, &b, width, height, 1, 0.4, "vertical");
        assert!((off.dy - 40).abs() <= 1, "dy={} conf={}", off.dy, off.confidence);
        assert!(off.confidence >= 0.5, "conf={}", off.confidence);
        assert_eq!(off.axis_len, height);
        assert!(off.content_end > off.content_start && off.content_end <= height);
        assert_eq!(off.ortho_start, 420, "ortho={:?}", off);
        assert_eq!(off.ortho_end, width, "ortho={:?}", off);
        // auto 模式同样不应被固定侧栏带偏
        let off_auto = compute_offset(&a, &b, width, height, 0, 0.4, "auto");
        assert!((off_auto.dy - 40).abs() <= 1, "auto dy={} dx={} conf={}", off_auto.dy, off_auto.dx, off_auto.confidence);
        assert!(off_auto.confidence >= 0.5, "auto conf={}", off_auto.confidence);
    }

    #[test]
    fn test_sparse_strong_edge_block_is_textured() {
        // 纯色背景 + 大块纯色矩形（无文字纹理）：整线平均相邻差很低，
        // 但最大相邻差（强边缘）很大，必须判为有信息并正确匹配。
        let width = 600u32;
        let height = 500u32;
        let make = |row_offset: u32| -> Vec<u8> {
            let mut buf = vec![0u8; (width * height * 4) as usize];
            for row in 0..height {
                let y = row + row_offset;
                for col in 0..width {
                    let inside = (100..400).contains(&y) && (60..560).contains(&col);
                    let g = if inside { 220u8 } else { 30u8 };
                    let idx = ((row * width + col) * 4) as usize;
                    buf[idx] = g;
                    buf[idx + 1] = g;
                    buf[idx + 2] = g;
                    buf[idx + 3] = 255;
                }
            }
            buf
        };
        let a = make(0);
        let b = make(40);
        let off = compute_offset(&a, &b, width, height, 1, 0.4, "vertical");
        assert!((off.dy - 40).abs() <= 1, "dy={} conf={}", off.dy, off.confidence);
        assert!(off.confidence >= 0.5, "conf={}", off.confidence);
    }

    #[test]
    fn test_odd_informative_lines_with_sparse_overlap_are_matched() {
        // 仅有 15 条采样列有纹理（奇数），且真实位移的重叠区内只有 3 个变化行：
        // 选择集/验证集必须等量（7/7）且样本门槛随线数缩放，否则验证集会被 24 样本门槛一票否决。
        let width = 300u32;
        let height = 40u32;
        let textured_max = 145u32; // 采样位置 <145 的恰好 15 条（奇数）
        let value = |r: u32| -> u8 {
            if r == 75 {
                74 // 令 j=39 处 prev[39]==next[39] → 重叠区内只有 3 个变化行
            } else {
                ((r * 37 + 11) % 200 + 20) as u8
            }
        };
        let make = |row_offset: u32| -> Vec<u8> {
            let mut buf = vec![0u8; (width * height * 4) as usize];
            for row in 0..height {
                let g = value(row + row_offset);
                for col in 0..width {
                    let v = if col < textured_max { g } else { 250 };
                    let idx = ((row * width + col) * 4) as usize;
                    buf[idx] = v;
                    buf[idx + 1] = v;
                    buf[idx + 2] = v;
                    buf[idx + 3] = 255;
                }
            }
            buf
        };
        let a = make(0);
        let b = make(36);
        let off = compute_offset(&a, &b, width, height, 36, 0.4, "vertical");
        assert!((off.dy - 36).abs() <= 1, "dy={} conf={}", off.dy, off.confidence);
        assert!(off.confidence >= 0.5, "conf={} algo={}", off.confidence, off.algorithm);
    }
    /// 生成行方向周期为 `period` 的纹理帧（内容行号 = row + offset，对 period 取模）
    fn make_periodic_rows_frame(width: u32, height: u32, offset: u32, period: u32) -> Vec<u8> {
        let mut buf = vec![0u8; (width * height * 4) as usize];
        for row in 0..height {
            let y = (row + offset) % period;
            let mut h = y.wrapping_mul(0x9E37_79B1) ^ 0x1234_5678;
            h ^= h >> 13;
            h = h.wrapping_mul(0xC2B2_AE3D);
            h ^= h >> 16;
            for col in 0..width {
                let g = ((h ^ col.wrapping_mul(0x85EB_CA77)) & 0xff) as u8;
                let idx = ((row * width + col) * 4) as usize;
                buf[idx] = g;
                buf[idx + 1] = g;
                buf[idx + 2] = g;
                buf[idx + 3] = 255;
            }
        }
        buf
    }

    #[test]
    fn test_large_period_alias_is_rejected_even_with_hint() {
        // 周期 250、视口高 300、实际向下滚 210：真实位移 +210 与别名 -40 都完美匹配。
        // 周期内容的孤立别名即使与上一帧 hint 一致也不能被当成唯一解（hint 无法区分真实位移与别名）。
        let width = 64u32;
        let height = 300u32;
        let a = make_periodic_rows_frame(width, height, 0, 250);
        let b = make_periodic_rows_frame(width, height, 210, 250);
        let off = compute_offset(&a, &b, width, height, 1, 0.4, "vertical");
        assert!(off.confidence < 0.5, "周期别名不应被当作唯一匹配: dy={} conf={}", off.dy, off.confidence);
        let off_hint = compute_offset(&a, &b, width, height, 210, 0.4, "vertical");
        assert!(off_hint.confidence < 0.5, "hint 指向孤立别名时仍应拒绝: dy={} conf={}", off_hint.dy, off_hint.confidence);
        // 自动模式同样不得把别名当唯一解
        let off_auto = compute_offset(&a, &b, width, height, 0, 0.4, "auto");
        assert!(off_auto.confidence < 0.5, "auto dy={} dx={} conf={}", off_auto.dy, off_auto.dx, off_auto.confidence);
    }

    #[test]
    fn test_large_period_800_alias_rejected_without_hint() {
        let width = 64u32;
        let height = 800u32;
        let a = make_periodic_rows_frame(width, height, 0, 600);
        let b = make_periodic_rows_frame(width, height, 650, 600);
        let off = compute_offset(&a, &b, width, height, 1, 0.4, "vertical");
        assert!(off.confidence < 0.5, "dy={} conf={}", off.dy, off.confidence);
        let off_hint = compute_offset(&a, &b, width, height, 650, 0.4, "vertical");
        assert!(off_hint.confidence < 0.5, "hint=650 指向别名时应拒绝: dy={} conf={}", off_hint.dy, off_hint.confidence);
    }

    #[test]
    fn test_blank_gap_at_viewport_bottom_is_not_fixed_band() {
        // 文档：纹理内容 [0,1000) + 空白间隔 [1000,1200) + 纹理内容 [1200,2500)
        // 视口高 300，从 y=850 向下滚 10：底部 150 行两帧都是空白，但不能当作固定底栏
        // （否则 content_end=150 会被锁定并截断后续所有内容）。
        let width = 64u32;
        let height = 300u32;
        let doc_px = |y: u32, x: u32| -> u8 {
            if (1000..1200).contains(&y) {
                245
            } else {
                let mut h = x.wrapping_mul(0x9E37_79B1) ^ y.wrapping_mul(0x85EB_CA77) ^ 0x1234_5678;
                h ^= h >> 13;
                h = h.wrapping_mul(0xC2B2_AE3D);
                h ^= h >> 16;
                (h & 0xff) as u8
            }
        };
        let make = |y0: u32| -> Vec<u8> {
            let mut buf = vec![0u8; (width * height * 4) as usize];
            for r in 0..height {
                for c in 0..width {
                    let g = doc_px(y0 + r, c);
                    let idx = ((r * width + c) * 4) as usize;
                    buf[idx] = g;
                    buf[idx + 1] = g;
                    buf[idx + 2] = g;
                    buf[idx + 3] = 255;
                }
            }
            buf
        };
        let a = make(850);
        let b = make(860);
        let off = compute_offset(&a, &b, width, height, 10, 0.4, "vertical");
        assert!((off.dy - 10).abs() <= 1, "dy={} conf={}", off.dy, off.confidence);
        assert!(off.confidence >= 0.5, "conf={}", off.confidence);
        assert_eq!(off.content_start, 0, "content={:?}", off);
        assert_eq!(off.content_end, height, "空白底部不应被视为固定条带: content={:?}", off);
    }

    #[test]
    fn test_sticky_header_texture_does_not_crop_blank_margins() {
        // 吸顶栏横跨整行（含左右空白边距区域）有纹理，但正文内容只占中间列 70..130。
        // 正交轴（列）的固定条带检测只看滚动内容行，不能因吸顶栏纹理把左右空白边距当作固定侧栏裁掉。
        let width = 200u32;
        let height = 300u32;
        let header_h = 40u32;
        let header = make_textured_frame(width, header_h, 9090);
        let content_w = 60u32;
        let content_x0 = 70u32;
        let make = |y0: u32| -> Vec<u8> {
            let mut buf = vec![245u8; (width * height * 4) as usize];
            // 吸顶栏
            let hb = header_h as usize * width as usize * 4;
            buf[..hb].copy_from_slice(&header);
            for r in header_h..height {
                let y = y0 + (r - header_h);
                for c in 0..content_w {
                    let mut h = (content_x0 + c).wrapping_mul(0x9E37_79B1) ^ y.wrapping_mul(0x85EB_CA77) ^ 0x1234_5678;
                    h ^= h >> 13;
                    h = h.wrapping_mul(0xC2B2_AE3D);
                    h ^= h >> 16;
                    let g = (h & 0xff) as u8;
                    let x = content_x0 + c;
                    let idx = ((r * width + x) * 4) as usize;
                    buf[idx] = g;
                    buf[idx + 1] = g;
                    buf[idx + 2] = g;
                }
            }
            buf
        };
        let a = make(0);
        let b = make(24);
        let off = compute_offset(&a, &b, width, height, 24, 0.4, "vertical");
        assert!((off.dy - 24).abs() <= 1, "dy={} conf={}", off.dy, off.confidence);
        assert!(off.confidence >= 0.5, "conf={}", off.confidence);
        assert_eq!(off.content_start, header_h, "吸顶栏应被识别为固定条带: {:?}", off);
        assert_eq!(off.ortho_start, 0, "空白边距不应被裁掉: {:?}", off);
        assert_eq!(off.ortho_end, width, "空白边距不应被裁掉: {:?}", off);
    }
    #[test]
    fn test_narrow_fixed_bottom_bar_is_detected() {
        // 1920x400，底部 12 行固定浅色栏内居中一个 16px 图标（x=952..968）。
        // 64 点粗采样（x≈15+30k → 945/975）会漏掉图标，必须靠较密纹理探测兜底识别为固定条带。
        let width = 1920u32;
        let height = 400u32;
        let bar = 12u32;
        let make = |y0: u32| -> Vec<u8> {
            let mut buf = vec![0u8; (width * height * 4) as usize];
            for r in 0..height {
                for c in 0..width {
                    let g = if r >= height - bar {
                        if (952..968).contains(&c) && (height - bar + 1..height - 1).contains(&r) { 20u8 } else { 235u8 }
                    } else {
                        let mut h = c.wrapping_mul(0x9E37_79B1) ^ (y0 + r).wrapping_mul(0x85EB_CA77) ^ 0x1234_5678;
                        h ^= h >> 13; h = h.wrapping_mul(0xC2B2_AE3D); h ^= h >> 16;
                        (h & 0xff) as u8
                    };
                    let idx = ((r * width + c) * 4) as usize;
                    buf[idx] = g; buf[idx + 1] = g; buf[idx + 2] = g; buf[idx + 3] = 255;
                }
            }
            buf
        };
        let a = make(0);
        let b = make(40);
        let off = compute_offset(&a, &b, width, height, 40, 0.4, "vertical");
        assert!((off.dy - 40).abs() <= 1, "dy={} conf={}", off.dy, off.confidence);
        assert!(off.confidence >= 0.5, "conf={}", off.confidence);
        assert_eq!(off.content_end, height - bar, "底部固定栏应被识别: content={:?}", off);
    }

    #[test]
    fn test_narrow_label_sidebar_is_detected_in_ortho() {
        // 左侧 60 列固定侧栏（纯灰 60），唯一纹理是落在粗采样间隙里的 10 行小标签（行 89..99）。
        // 必须在正交轴固定条带检测中被识别，ortho_start=60。
        let width = 400u32;
        let height = 1000u32;
        let sidebar_w = 60u32;
        let make = |y0: u32| -> Vec<u8> {
            let mut buf = vec![0u8; (width * height * 4) as usize];
            for r in 0..height {
                for c in 0..width {
                    let g = if c < sidebar_w {
                        if (10..50).contains(&c) && (89..99).contains(&r) { 200u8 } else { 60u8 }
                    } else {
                        let mut h = c.wrapping_mul(0x9E37_79B1) ^ (y0 + r).wrapping_mul(0x85EB_CA77) ^ 0x1234_5678;
                        h ^= h >> 13; h = h.wrapping_mul(0xC2B2_AE3D); h ^= h >> 16;
                        (h & 0xff) as u8
                    };
                    let idx = ((r * width + c) * 4) as usize;
                    buf[idx] = g; buf[idx + 1] = g; buf[idx + 2] = g; buf[idx + 3] = 255;
                }
            }
            buf
        };
        let a = make(0);
        let b = make(24);
        let off = compute_offset(&a, &b, width, height, 24, 0.4, "vertical");
        assert!((off.dy - 24).abs() <= 1, "dy={} conf={}", off.dy, off.confidence);
        assert!(off.confidence >= 0.5, "conf={}", off.confidence);
        assert_eq!(off.ortho_start, sidebar_w, "窄纹理固定侧栏应被识别: {:?}", off);
    }

    #[test]
    fn test_single_sparse_image_matches_despite_background_candidates() {
        // 400x300 白页中只有一张 200x120 纹理图片（行 90..210，列 100..300），向下滚 40。
        // 仅靠空白背景偶然对齐的候选必须被剔除，不得阻止唯一真实匹配。
        let width = 400u32;
        let height = 300u32;
        // 图像随页面一起滚动：文档行 90..210 的纹理图像；第 2 帧整体上移 40 行
        let make = |y0: u32| -> Vec<u8> {
            let mut buf = vec![255u8; (width * height * 4) as usize];
            for r in 0..height {
                let y = y0 + r;
                if !(90..210).contains(&y) {
                    continue;
                }
                for c in 100..300u32 {
                    let mut h = c.wrapping_mul(0x9E37_79B1) ^ y.wrapping_mul(0x85EB_CA77) ^ 0x1234_5678;
                    h ^= h >> 13; h = h.wrapping_mul(0xC2B2_AE3D); h ^= h >> 16;
                    let g = (h & 0xff) as u8;
                    let idx = ((r * width + c) * 4) as usize;
                    buf[idx] = g; buf[idx + 1] = g; buf[idx + 2] = g;
                }
            }
            buf
        };
        let a = make(0);
        let b = make(40);
        let off = compute_offset(&a, &b, width, height, 0, 0.4, "vertical");
        assert!((off.dy - 40).abs() <= 1, "dy={} conf={} algo={}", off.dy, off.confidence, off.algorithm);
        assert!(off.confidence >= 0.5, "conf={} algo={}", off.confidence, off.algorithm);
    }

    #[test]
    fn test_large_period_aliases_rejected_for_shift_over_75_percent() {
        // 真实位移 > 75% 轴长（真实重叠 <25%）的周期别名同样必须拒绝（hint=0）
        let width = 64u32;
        for &(period, height, shift) in &[(250u32, 300u32, 230u32), (250, 300, 240), (250, 300, 270), (700, 800, 710)] {
            let a = make_periodic_rows_frame(width, height, 0, period);
            let b = make_periodic_rows_frame(width, height, shift, period);
            let off = compute_offset(&a, &b, width, height, 0, 0.4, "vertical");
            assert!(
                off.confidence < 0.5,
                "period={} h={} shift={}: 不应把别名当唯一解 -> dy={} conf={}",
                period, height, shift, off.dy, off.confidence
            );
        }
        // 周期内容孤立别名即使 hint 与之一致也不得被当成唯一解
        let a = make_periodic_rows_frame(width, 300, 0, 250);
        let b = make_periodic_rows_frame(width, 300, 230, 250);
        let off = compute_offset(&a, &b, width, 300, 230, 0.4, "vertical");
        assert!(off.confidence < 0.5, "hint=230: dy={} conf={}", off.dy, off.confidence);
        // 周期 41、真实 250、hint 指向别名 291：同样必须拒绝
        let pa = make_periodic_rows_frame(width, 300, 0, 41);
        let pb = make_periodic_rows_frame(width, 300, 250, 41);
        let alias = compute_offset(&pa, &pb, width, 300, 291, 0.4, "vertical");
        assert!(alias.confidence < 0.5, "hint 指向周期别名: dy={} conf={}", alias.dy, alias.confidence);
    }
    #[test]
    fn test_near_full_frame_shift_is_matched() {
        // 手动快速滚动：单帧位移接近整屏（仅剩约 3% 重叠，9 行）
        let width = 200u32;
        let height = 300u32;
        let base = make_2d_frame(width, height, 0, 0);
        let down = make_2d_frame(width, height, 0, 291);
        let off = compute_offset(&base, &down, width, height, 260, 0.4, "vertical");
        assert!((off.dy - 291).abs() <= 1, "down fast: dy={} conf={} algo={}", off.dy, off.confidence, off.algorithm);
        assert!(off.confidence >= 0.5, "down fast conf={}", off.confidence);
        let up = compute_offset(&down, &base, width, height, -260, 0.4, "vertical");
        assert!((up.dy + 291).abs() <= 1, "up fast: dy={} conf={}", up.dy, up.confidence);
        assert!(up.confidence >= 0.5, "up fast conf={}", up.confidence);

        // 水平方向同理
        let hw = 300u32;
        let hh = 200u32;
        let hbase = make_2d_frame(hw, hh, 0, 0);
        let hright = make_2d_frame(hw, hh, 291, 0);
        let hoff = compute_offset(&hbase, &hright, hw, hh, 260, 0.4, "horizontal");
        assert!((hoff.dx - 291).abs() <= 1, "right fast: dx={} conf={}", hoff.dx, hoff.confidence);
        assert!(hoff.confidence >= 0.5, "right fast conf={}", hoff.confidence);
    }

    #[test]
    fn test_random_noise_near_full_shift_not_false_positive() {
        // 随机无关两帧在 3% 小重叠搜索范围内也不得给出高置信匹配
        let width = 200u32;
        let height = 300u32;
        let make = |seed: u32| -> Vec<u8> {
            let mut state = seed.wrapping_mul(0x9E37_79B9).wrapping_add(0x1234_5678);
            let mut buf = vec![0u8; (width * height * 4) as usize];
            for px in buf.chunks_exact_mut(4) {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                let g = (state >> 24) as u8;
                px[0] = g; px[1] = g; px[2] = g; px[3] = 255;
            }
            buf
        };
        let off = compute_offset(&make(7), &make(0xDEAD_BEEF), width, height, 0, 0.4, "vertical");
        assert!(off.confidence < 0.5, "random noise conf={} dy={}", off.confidence, off.dy);
        assert!(off.dy.abs() <= height as i32 - 4, "dy={}", off.dy);
    }
    /// 文本页生成器（带左右/上下边距；行高 24，文本行随机点阵）
    fn text_page(w: u32, h: u32, y0: u32, hdr: u32, mode: u32, margin: u32) -> Vec<u8> {
        fn hash(x: u32, y: u32, k: u32) -> u8 {
            let mut h = x.wrapping_mul(0x9E37_79B1) ^ y.wrapping_mul(0x85EB_CA77) ^ k.wrapping_mul(0x27D4_EB2D) ^ 0x1234_5678;
            h ^= h >> 13; h = h.wrapping_mul(0xC2B2_AE3D); h ^= h >> 16;
            (h & 0xff) as u8
        }
        let mut b = vec![0u8; (w * h * 4) as usize];
        for r in 0..h {
            for x in 0..w {
                let g = if r < hdr {
                    match mode {
                        0 => hash(x, r, 71).max(40),
                        1 => {
                            if (20..70).contains(&x) && (8..28).contains(&r) { hash(x, r, 77).max(20) }
                            else if (100..260).contains(&x) && (12..24).contains(&r) { 60 }
                            else if (320..380).contains(&x) && (12..24).contains(&r) { 60 }
                            else { 245 }
                        }
                        _ => {
                            if (100..260).contains(&x) && (12..24).contains(&r) { 230 }
                            else if (320..380).contains(&x) && (12..24).contains(&r) { 230 }
                            else { 35 }
                        }
                    }
                } else if x < margin || x >= w - margin {
                    245
                } else {
                    let y = y0 + r;
                    let row = y % 24;
                    if (4..18).contains(&row) {
                        let line = y / 24;
                        let cx = (x - margin) / 6;
                        let v = hash(cx.wrapping_add(line.wrapping_mul(173)), row - 4, 3);
                        if v < 110 { 30 } else { 245 }
                    } else { 245 }
                };
                let i = ((r * w + x) * 4) as usize;
                b[i] = g; b[i + 1] = g; b[i + 2] = g; b[i + 3] = 255;
            }
        }
        b
    }

    #[test]
    fn test_auto_with_side_margins_prefers_vertical_text_scroll() {
        // 带左右空白边距的竖排文字页：auto 不得把垂直滚动误判为横向滚动（包括接近整屏的位移）。
        let (w, h) = (400u32, 300u32);
        let a = text_page(w, h, 0, 0, 0, 40);
        for s in [40u32, 120, 250, 291] {
            let b = text_page(w, h, s, 0, 0, 40);
            let auto = compute_offset(&a, &b, w, h, 0, 0.4, "auto");
            assert!(auto.confidence >= 0.5, "shift={} auto conf={} dy={} dx={}", s, auto.confidence, auto.dy, auto.dx);
            assert_eq!(auto.dx, 0, "shift={} auto 误判横向: {:?}", s, auto);
            assert_eq!(auto.dy, s as i32, "shift={} auto dy={}", s, auto.dy);
            let horz = compute_offset(&a, &b, w, h, 0, 0.4, "horizontal");
            assert!(horz.confidence < 0.5, "shift={} 水平轴不应高置信: {:?}", s, horz);
        }
    }

    #[test]
    fn test_fixed_header_text_pages_match_vertical_shifts() {
        // 固定吸顶栏（三种纹理样式）+ 带边距文字正文：常用滚动位移应正确匹配；
        // 接近整屏的小重叠若无法确认则必须低置信（不得给出错误高置信偏移）。
        let (w, h) = (400u32, 300u32);
        for mode in 0..3u32 {
            for hdr in [24u32, 36, 60] {
                let a = text_page(w, h, 0, hdr, mode, 40);
                for s in [40u32, 100, 200] {
                    let b = text_page(w, h, s, hdr, mode, 40);
                    let vert = compute_offset(&a, &b, w, h, 0, 0.4, "vertical");
                    assert!(
                        vert.confidence >= 0.5 && (vert.dy - s as i32).abs() <= 1,
                        "mode={} hdr={} s={}: dy={} conf={}",
                        mode, hdr, s, vert.dy, vert.confidence
                    );
                }
                let b280 = text_page(w, h, 280, hdr, mode, 40);
                let v280 = compute_offset(&a, &b280, w, h, 0, 0.4, "vertical");
                assert!(
                    v280.confidence < 0.5 || (v280.dy - 280).abs() <= 1,
                    "mode={} hdr={} s=280 错误高置信: dy={} conf={}",
                    mode, hdr, v280.dy, v280.confidence
                );
            }
        }
    }

    #[test]
    fn test_over_bound_smooth_content_is_not_clamped_to_boundary() {
        // 平滑模糊内容真实位移略超最大搜索半径时，不得把候选钳在边界上以高置信输出。
        fn grid(cx: f64, cy: f64, seed: u32) -> f64 {
            let cx = cx as u32; let cy = cy as u32;
            let mut h = cx.wrapping_mul(0x9E37_79B1) ^ cy.wrapping_mul(0x85EB_CA77) ^ seed.wrapping_mul(0x27D4_EB2D) ^ 0x1234_5678;
            h ^= h >> 13; h = h.wrapping_mul(0xC2B2_AE3D); h ^= h >> 16;
            ((h & 0xffff) as f64) / 65535.0
        }
        fn smooth(cx: u32, cy: u32, seed: u32) -> f64 {
            let x = cx as f64 / 12.0; let y = cy as f64 / 12.0;
            let x0 = x.floor(); let y0 = y.floor();
            let fx = x - x0; let fy = y - y0;
            let sx = fx * fx * (3.0 - 2.0 * fx); let sy = fy * fy * (3.0 - 2.0 * fy);
            let a = grid(x0, y0, seed); let b = grid(x0 + 1.0, y0, seed);
            let c = grid(x0, y0 + 1.0, seed); let d = grid(x0 + 1.0, y0 + 1.0, seed);
            let top = a * (1.0 - sx) + b * sx; let bot = c * (1.0 - sx) + d * sx;
            top * (1.0 - sy) + bot * sy
        }
        let (w, h) = (400u32, 300u32);
        let make = |y0: u32, seed: u32| -> Vec<u8> {
            let mut buf = vec![0u8; (w * h * 4) as usize];
            for r in 0..h {
                for x in 0..w {
                    let g = (smooth(x, y0 + r, seed) * 220.0 + 20.0) as u8;
                    let i = ((r * w + x) * 4) as usize;
                    buf[i] = g; buf[i + 1] = g; buf[i + 2] = g; buf[i + 3] = 255;
                }
            }
            buf
        };
        for seed in [1u32, 42] {
            let a = make(0, seed);
            for s in [292u32, 295, 300] {
                let b = make(s, seed);
                let off = compute_offset(&a, &b, w, h, 0, 0.4, "vertical");
                assert!(
                    off.confidence < 0.5 || off.dy == s as i32,
                    "seed={} s={} 边界钳制: dy={} conf={}",
                    seed, s, off.dy, off.confidence
                );
                assert_ne!((off.dy, off.confidence >= 0.5), (291, true), "seed={} s={} clamped", seed, s);
            }
        }
    }

    #[test]
    fn test_blank_overlap_near_full_shift_is_not_wrong_high_confidence() {
        // 近满屏位移时的真实重叠区恰好落在白色间隔中：必须低置信（或正确），不能输出错误符号/位移。
        let (w, h) = (64u32, 300u32);
        let doc = |x: u32, y: u32| -> u8 {
            if (1000..1200).contains(&y) {
                245
            } else {
                let mut hh = x.wrapping_mul(0x9E37_79B1) ^ y.wrapping_mul(0x85EB_CA77) ^ 0x1234_5678;
                hh ^= hh >> 13; hh = hh.wrapping_mul(0xC2B2_AE3D); hh ^= hh >> 16;
                (hh & 0xff) as u8
            }
        };
        let make = |y0: u32| -> Vec<u8> {
            let mut buf = vec![0u8; (w * h * 4) as usize];
            for r in 0..h {
                for c in 0..w {
                    let g = doc(c, y0 + r);
                    let i = ((r * w + c) * 4) as usize;
                    buf[i] = g; buf[i + 1] = g; buf[i + 2] = g; buf[i + 3] = 255;
                }
            }
            buf
        };
        // 视口 y=740：行 280..300 对应文档 1020..1040（空白）；滚 280 后新视口行 0..20 同为空白
        let a = make(740);
        let b = make(1020);
        for hint in [0i32, 280] {
            let off = compute_offset(&a, &b, w, h, hint, 0.4, "vertical");
            assert!(
                off.confidence < 0.5 || (off.dy - 280).abs() <= 1,
                "hint={} 空白重叠错误匹配: dy={} conf={}",
                hint, off.dy, off.confidence
            );
        }
    }
    /// 模拟 Windows 资源管理器列表页：28px 行高，相同文件夹图标 + 每行不同的文字纹理。
    fn make_list_page(width: u32, height: u32, y0: u32) -> Vec<u8> {
        fn hash(x: u32, y: u32, k: u32) -> u8 {
            let mut h = x.wrapping_mul(0x9E37_79B1) ^ y.wrapping_mul(0x85EB_CA77) ^ k.wrapping_mul(0x27D4_EB2D) ^ 0x1234_5678;
            h ^= h >> 13; h = h.wrapping_mul(0xC2B2_AE3D); h ^= h >> 16;
            (h & 0xff) as u8
        }
        let mut buf = vec![255u8; (width * height * 4) as usize];
        for r in 0..height {
            let y = y0 + r;
            let row_idx = y / 28;
            let in_row = y % 28;
            for c in 0..width {
                let g = if row_idx >= 21 {
                    255
                } else if (7..20).contains(&in_row) && (6..31).contains(&c) {
                    // 相同的黄色文件夹图标（每行完全一致）
                    if (11..16).contains(&in_row) && (10..27).contains(&c) { 250 } else { 200 }
                } else if (10..21).contains(&in_row) && (40..150).contains(&c) {
                    // 每行不同的文字纹理
                    let cx = (c - 40) / 5;
                    let v = hash(cx.wrapping_add(row_idx.wrapping_mul(37)), in_row - 10, 9);
                    if v < 110 { 40 } else { 255 }
                } else {
                    255
                };
                let i = ((r * width + c) * 4) as usize;
                buf[i] = g;
                buf[i + 1] = g;
                buf[i + 2] = g;
                buf[i + 3] = 255;
            }
        }
        buf
    }

    #[test]
    fn test_repetitive_list_page_fast_scroll_does_not_misalign() {
        // 资源管理器式周期列表页（28px 行）：各种视口高度/相位/快速位移（含接近整屏）
        // 不得输出错误位移（错位会重复行并把文字拼成乱码）；未确认时必须低置信。
        let w = 208u32;
        let doc_h = 600u32;
        let frames_spec: &[(u32, u32, u32, bool)] = &[
            (80, 16, 56, false), (80, 120, 56, false), (80, 264, 68, false),
            (80, 8, 8, false), (112, 88, 84, true), (112, 36, 12, false),
            (140, 68, 112, true), (140, 20, 40, false), (168, 24, 140, false),
            (196, 176, 14, false), (224, 24, 64, false), (224, 176, 14, false),
            (224, 104, 56, true), (280, 40, 240, false),
        ];
        for &(vh, y0, s, up) in frames_spec {
            if y0 + vh + s > doc_h { assert!(false, "bad test case"); }
            // 直接按文档裁剪（避免重复生成整页）
            let full_doc = make_list_page(w, doc_h, 0);
            let crop_doc = |yy: u32| -> Vec<u8> {
                let mut out = vec![0u8; (w * vh * 4) as usize];
                for r in 0..vh as usize {
                    let src = ((yy as usize + r) * w as usize) * 4;
                    let dst = r * w as usize * 4;
                    out[dst..dst + w as usize * 4].copy_from_slice(&full_doc[src..src + w as usize * 4]);
                }
                out
            };
            let (a, b) = if up { (crop_doc(y0 + s), crop_doc(y0)) } else { (crop_doc(y0), crop_doc(y0 + s)) };
            let expected = if up { -(s as i32) } else { s as i32 };
            let off = compute_offset(&a, &b, w, vh, 0, 0.4, "vertical");
            assert!(
                off.confidence < 0.5 || (off.dy == expected && off.dx == 0),
                "vh={} y0={} s={} up={}: 错误高置信位移 {:?}",
                vh, y0, s, up, off
            );
            let auto = compute_offset(&a, &b, w, vh, 0, 0.4, "auto");
            assert!(
                auto.confidence < 0.5 || (auto.dy == expected && auto.dx == 0),
                "vh={} y0={} s={} up={}: auto 错误位移 {:?}",
                vh, y0, s, up, auto
            );
        }
    }
    #[test]
    fn test_subpixel_blurred_scroll_is_matched() {
        // 平滑滚动/亚像素渲染帧：内容按 10.5px 位移并用双线性插值重采样。
        // 不能因为两个相邻整数位移分数接近就判为歧义（否则慢速平滑滚动永远提示“滚动太快”）。
        let w = 208u32;
        let vh = 300u32;
        let doc = make_list_page(w, vh + 30, 0);
        let stride = w as usize * 4;
        let make_frame = |offset: f32| -> Vec<u8> {
            let i0 = offset.floor() as u32;
            let f = offset - i0 as f32;
            let mut out = vec![0u8; stride * vh as usize];
            for y in 0..vh as usize {
                let ra = &doc[(y + i0 as usize) * stride..(y + i0 as usize + 1) * stride];
                let rb = &doc[(y + i0 as usize + 1) * stride..(y + i0 as usize + 2) * stride];
                let dst = &mut out[y * stride..(y + 1) * stride];
                if f == 0.0 {
                    dst.copy_from_slice(ra);
                } else {
                    for x in 0..stride {
                        if x % 4 == 3 {
                            dst[x] = 255;
                        } else {
                            dst[x] = (ra[x] as f32 * (1.0 - f) + rb[x] as f32 * f + 0.5) as u8;
                        }
                    }
                }
            }
            out
        };
        let a = make_frame(0.0);
        for s in [10.25f32, 10.5, 10.75] {
            let b = make_frame(s);
            let off = compute_offset(&a, &b, w, vh, 0, 0.4, "vertical");
            assert!(
                off.confidence >= 0.5 && (off.dy as f32 - s).abs() <= 0.8,
                "subpixel s={}: dy={} conf={}",
                s, off.dy, off.confidence
            );
            let auto = compute_offset(&a, &b, w, vh, 0, 0.4, "auto");
            assert!(
                auto.confidence >= 0.5 && auto.dx == 0 && (auto.dy as f32 - s).abs() <= 0.8,
                "subpixel auto s={}: dx={} dy={} conf={}",
                s, auto.dx, auto.dy, auto.confidence
            );
        }
    }

}
