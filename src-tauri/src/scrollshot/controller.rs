use super::{ScrollCaptureConfig, ScrollDirection, ScrollProgress};
use super::capture_loop::CaptureLoop;
use super::column_match;
use super::scroll_input::ScrollInput;
use super::stitch_canvas;
use crate::capture::CaptureRegion;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::Emitter;

/// 滚动模式
#[derive(Debug, Clone, PartialEq)]
pub enum ScrollMode {
    /// 用户手动滚动，我们持续截帧拼接
    Manual,
    /// 系统自动发送滚轮事件
    Auto,
}

/// 一次滚动捕获运行的上下文：独立取消令牌 + 代号（用于屏蔽过期运行的进度/结果事件）。
pub struct ScrollRun<'a> {
    pub app: &'a tauri::AppHandle,
    pub cancel: &'a Arc<AtomicBool>,
    pub gen: &'a Arc<AtomicU64>,
    /// 最近一次自动模式运行的 gen：用于判断光标是否已被新的自动 run 接管
    pub auto_owner: &'a Arc<AtomicU64>,
    pub run_id: u64,
}

impl ScrollRun<'_> {
    /// 本运行是否仍是当前捕获（未被更新的 start / supersede 取代）
    fn is_current(&self) -> bool {
        self.gen.load(Ordering::SeqCst) == self.run_id
    }

    /// 是否应停止循环（用户停止 / 被新运行取代）
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst) || !self.is_current()
    }
}

/// 手动模式匹配失败后，保留旧基准继续尝试恢复重叠的最长时间（放宽以容忍快速滚动中的短暂恢复窗口）。
/// 超过该时间仍无法匹配说明内容已滑出旧帧范围，继续拼接必然产生接缝 → 停止收尾。
const TOO_FAST_TIMEOUT: Duration = Duration::from_millis(5000);
/// 匹配失败后延迟多久才弹出“滚动太快/反向滚动”提示（短暂一帧失败随即恢复时不打扰用户）
const STALL_WARN_DELAY: Duration = Duration::from_millis(400);
/// 反向滚动等待用户滚回原方向的最长时间（用户看到提示后反向滚回基准位置需要时间）
const REVERSED_TIMEOUT: Duration = Duration::from_millis(4000);
/// 与拼接基准帧相比变化不足 1% 视为“没有新内容”（吸收 <3px 残余抖动/整像素误差），直接跳过匹配
const BASELINE_STATIC_SIMILARITY: f64 = 0.99;

/// 手动模式匹配失败（进入等待恢复）的原因
#[derive(Debug, Clone, Copy, PartialEq)]
enum StallKind {
    /// 滚动太快/低置信，位移过大无法与基准帧重叠
    TooFast,
    /// 与已锁定方向相反
    Reversed,
}

/// 自动模式连续匹配失败/位移过小的帧数上限（300ms/帧 ≈ 2.4~4.5 秒）
const AUTO_FAIL_LIMIT: u32 = 8;
const AUTO_SMALL_MOVE_LIMIT: u32 = 15;

/// 手动模式轮询间隔：内容变化时几乎连续采集（快速滚动时帧间位移更小、允许更快的滚动速度），
/// 静止时降低轮询频率省 CPU
const MANUAL_ACTIVE_POLL: Duration = Duration::from_millis(1);
const MANUAL_IDLE_POLL: Duration = Duration::from_millis(12);

/// 一次截帧尝试的结果（区分取消与真正的截屏失败）
enum CaptureOutcome {
    Frame(Vec<u8>, u32, u32),
    Cancelled,
    Failed(String),
}

/// 运行滚动截图主循环
pub fn run_scroll_capture(
    config: &ScrollCaptureConfig,
    region: &CaptureRegion,
    run: &ScrollRun,
    mode: ScrollMode,
) -> Result<String, String> {
    // 选区坐标是虚拟桌面图像相对坐标（0,0 = 虚拟桌面原点）；
    // BitBlt 截帧 / SetCursorPos 移动光标都需要屏幕绝对坐标，这里统一加上原点偏移。
    let (ox, oy) = crate::capture::screen::virtual_desktop_origin();
    let abs_region = CaptureRegion {
        x: region.x + ox,
        y: region.y + oy,
        width: region.width,
        height: region.height,
    };
    log::info!(
        "滚动截图: 图像坐标 ({},{}), 屏幕绝对 ({},{})",
        region.x, region.y, abs_region.x, abs_region.y
    );
    match mode {
        ScrollMode::Manual => run_manual_capture(config, &abs_region, run),
        ScrollMode::Auto => run_auto_capture(config, &abs_region, run),
    }
}

/// 抓取一帧；瞬时失败时重试几次，避免偶发 BitBlt 错误丢弃已拼接的全部内容。
/// 区分取消 / 持续失败，调用方据此决定是否返回错误而不是静默截断。
fn capture_with_retry(capture: &CaptureLoop, run: &ScrollRun) -> CaptureOutcome {
    let mut last_err = String::new();
    for attempt in 0..5 {
        if run.cancelled() {
            return CaptureOutcome::Cancelled;
        }
        match capture.capture_frame() {
            Ok((data, w, h)) => return CaptureOutcome::Frame(data, w, h),
            Err(e) => {
                log::warn!("截帧失败（第 {} 次）: {}", attempt + 1, e);
                last_err = e;
                if run.cancelled() {
                    return CaptureOutcome::Cancelled;
                }
                std::thread::sleep(Duration::from_millis(30));
            }
        }
    }
    CaptureOutcome::Failed(last_err)
}

/// 可被取消打断的睡眠（自动模式 300ms 间隔点停止后能尽快退出并恢复光标）
fn sleep_cancelable(total: Duration, run: &ScrollRun) -> bool {
    let mut remaining = total;
    while !remaining.is_zero() {
        if run.cancelled() {
            return false;
        }
        let step = remaining.min(Duration::from_millis(25));
        std::thread::sleep(step);
        remaining = remaining.saturating_sub(step);
    }
    !run.cancelled()
}

/// 手动模式：用户自己滚动，我们循环截帧 → 比对 → 拼接
fn run_manual_capture(
    config: &ScrollCaptureConfig,
    region: &CaptureRegion,
    run: &ScrollRun,
) -> Result<String, String> {
    let capture_loop = CaptureLoop::new(region);
    let mut stitcher = Stitcher::new(config);
    // 上一帧的带符号位移（用于匹配近似并列时打破平局）
    let mut hint_motion: Option<i32> = None;
    // 首次有效匹配后锁定滚动方向（上/下/左/右），之后只接受该方向的拼接
    let mut locked_dir: Option<ScrollDirection> = None;
    let mut no_change_since: Option<Instant> = None; // 内容无变化起始时刻（自动停止检测）
    // 匹配失败（滚动太快/反向滚动）起始时刻与原因；期间保留旧基准帧，用户减速后仍可能重新匹配到重叠
    let mut stall_since: Option<Instant> = None;
    let mut stall_kind = StallKind::TooFast;
    let mut stall_warned = false;
    // 上一次匹配失败时的帧指纹：停滞等待期间若画面未变化，跳过重复匹配（省 CPU，保持超时计时）
    let mut last_failed_fp: Option<u64> = None;
    // 是否观察到内容变化（用于"仅捕获到首帧但用户滚动过快/已停手"也能触发自动停止）
    let mut saw_motion = false;
    // 因等待超时而停止的原因（用于决定收尾提示/错误）
    let mut stopped_as_stall: Option<StallKind> = None;
    let mut capture_err: Option<String> = None;
    let mut last_preview: Option<Instant> = None;

    log::info!("手动滚动捕获开始: {}x{} @ ({},{})", region.width, region.height, region.x, region.y);

    loop {
        if run.cancelled() {
            log::info!("滚动截图被用户停止或已被新任务取代");
            break;
        }

        if stitcher.total_length() >= config.max_length {
            log::info!("达到最大拼接长度 ({})", config.max_length);
            break;
        }

        // 快速滚动/反向滚动（匹配失败）后若用户立即停手，后续帧会走静止分支；超时检查必须在这里统一做，
        // 否则永远进不到失败分支，会把仅首帧/截断内容当成成功结果。
        if let Some(t) = stall_since {
            let limit = if stall_kind == StallKind::Reversed { REVERSED_TIMEOUT } else { TOO_FAST_TIMEOUT };
            if !stall_warned && t.elapsed() >= STALL_WARN_DELAY {
                stall_warned = true;
                emit_scroll_warning(
                    run,
                    if stall_kind == StallKind::Reversed {
                        "检测到反向滚动，请保持原方向"
                    } else {
                        "滚动太快，请放慢速度"
                    },
                );
            }
            if t.elapsed() >= limit {
                // 仅在实际已有可保留内容时才提示“保留已拼接部分”
                if stitcher.frame_count > 1 {
                    emit_scroll_warning(
                        run,
                        match stall_kind {
                            StallKind::Reversed => "反向滚动超时，已停止拼接（保留已拼接部分）",
                            StallKind::TooFast => "滚动太快，已停止拼接（保留已拼接部分）",
                        },
                    );
                }
                stopped_as_stall = Some(stall_kind);
                break;
            }
        }

        // 已拼接过内容（或已发生过滚动）后，内容连续 3 秒无变化 → 用户停止滚动，自动完成。
        // 用时间而非帧数判断，避免高采集率下"停顿 1 秒即误判完成"。
        if stitcher.frame_count > 1 || saw_motion {
            if let Some(t) = no_change_since {
                if t.elapsed() >= Duration::from_secs(3) {
                    log::info!("内容长时间无变化，自动停止");
                    break;
                }
            }
        }

        let (frame_data, fw, fh) = match capture_with_retry(&capture_loop, run) {
            CaptureOutcome::Frame(d, w, h) => (d, w, h),
            CaptureOutcome::Cancelled => break,
            CaptureOutcome::Failed(e) => {
                capture_err = Some(format!("截帧失败: {}", e));
                break;
            }
        };
        if run.cancelled() {
            break;
        }

        if stitcher.is_empty() {
            stitcher.add_first_frame(&frame_data, fw, fh);
            emit_progress(run, &stitcher, &mut last_preview);
            std::thread::sleep(MANUAL_ACTIVE_POLL);
            continue;
        }

        // 与拼接基准帧比较：变化不足 ~1% 时没有新内容（吸收 <3px 残余抖动/静止），
        // 只维护无变化计时，不调用匹配器。缓慢平滑滚动会相对基准帧累计位移，
        // 达到阈值后进入匹配并按块拼接（不会像"与上一张捕获帧比较"那样被逐帧微小变化门控吞掉）。
        let sim_base = simple_frame_similarity(stitcher.last_frame(), &frame_data, fw, fh);
        if sim_base > BASELINE_STATIC_SIMILARITY {
            // 画面回到基准位置：之前因快速滚动进入的等待已恢复，回到正常无变化计时
            stall_since = None;
            stall_warned = false;
            last_failed_fp = None;
            if no_change_since.is_none() {
                no_change_since = Some(Instant::now());
            }
            std::thread::sleep(MANUAL_IDLE_POLL);
            continue;
        }
        // 首次观察到运动时丢弃运动前的空闲计时（否则空闲 >3 秒后第一次小幅移动会被立刻判超时）
        if !saw_motion {
            no_change_since = None;
        }
        saw_motion = true;

        // 停滞等待期间画面与上次失败帧相同 → 结果必然相同，直接等待（避免 1ms 轮询下重复跑完整匹配）
        let frame_fp = frame_fingerprint(&frame_data, fw, fh);
        if stall_since.is_some() && last_failed_fp == Some(frame_fp) {
            std::thread::sleep(MANUAL_IDLE_POLL);
            continue;
        }

        // 计算帧间偏移（带符号：dy>0 向下滚 / dy<0 向上滚；dx>0 向右滚 / dx<0 向左滚）
        // 首次匹配前用 "auto" 自动识别轴向与方向；锁定后只搜索该轴向以提速并防误判。
        let axis_arg = locked_dir.map(|d| d.axis()).unwrap_or("auto");
        let offset = column_match::compute_offset_ex(
            stitcher.last_frame(), &frame_data,
            fw, fh,
            hint_motion.unwrap_or(0),
            config.overlap_ratio, axis_arg,
            !stitcher.content_locked(),
        );
        let magnitude = offset.dx.abs().max(offset.dy.abs());
        let matched_dir = ScrollDirection::from_offset(offset.dx, offset.dy);

        // 高置信但位移 <3px（含静止）：可能是残余抖动/重复帧，跳过（不重置无变化计时，但也不清零）
        if offset.confidence >= 0.5 && magnitude < 3 {
            stall_since = None;
            stall_warned = false;
            last_failed_fp = None;
            if no_change_since.is_none() {
                no_change_since = Some(Instant::now());
            }
            std::thread::sleep(MANUAL_IDLE_POLL);
            continue;
        }

        // 方向锁定校验（首次有效匹配后锁定 上/下/左/右；反向滚动视为不匹配）
        let direction_ok = match (locked_dir, matched_dir) {
            (Some(locked), Some(m)) => locked == m,
            (None, Some(_)) => true,
            _ => false,
        };
        let reversed = offset.confidence >= 0.5 && locked_dir.is_some() && matched_dir.is_some() && !direction_ok;

        // 匹配失败 / 方向不符 → 不拼接，保留旧基准帧继续观察（用户减速或沿原方向回滚重叠后仍可恢复）；
        // 新匹配器只有在位移有唯一、可验证的重叠时才会给出高置信，因此低置信时绝不拼接，
        // 避免把错误位移写进长图（这是旧版"快速滚动画面紊乱"的主要来源）。
        // 超过对应超时仍无法匹配 → 停止并保留已拼接的可靠部分。
        if offset.confidence < 0.5 || !direction_ok || matched_dir.is_none() {
            no_change_since = None;
            let new_kind = if reversed { StallKind::Reversed } else { StallKind::TooFast };
            if stall_since.is_none() || stall_kind != new_kind {
                stall_kind = new_kind;
                stall_since = Some(Instant::now());
                stall_warned = false;
                last_failed_fp = Some(frame_fp);
                log::info!(
                    "滚动匹配失败（conf={:.2}, dx={}, dy={}, algo={}, locked={:?}, reversed={}）：保留基准帧等待",
                    offset.confidence, offset.dx, offset.dy, offset.algorithm, locked_dir, reversed
                );
            }
            std::thread::sleep(MANUAL_ACTIVE_POLL);
            continue;
        }
        stall_since = None;
        stall_warned = false;
        last_failed_fp = None;

        let dir = matched_dir.unwrap();
        if locked_dir.is_none() {
            locked_dir = Some(dir);
            stitcher.set_direction(dir);
            log::info!("滚动方向已锁定: {:?}", dir);
        }

        // 拼接（按方向自动追加/前插对应行/列，保持内容自然顺序；固定条带由匹配器透出的内容范围剔除）
        if !stitcher.append_frame(&frame_data, fw, fh, &offset) {
            // 重叠区校验未通过/帧不可用：不写画布、不更新基准，按匹配失败等待恢复
            no_change_since = None;
            let new_kind = StallKind::TooFast;
            if stall_since.is_none() || stall_kind != new_kind {
                stall_kind = new_kind;
                stall_since = Some(Instant::now());
                stall_warned = false;
                last_failed_fp = Some(frame_fp);
                log::info!("重叠区校验未通过，拒绝本帧并保留基准帧等待");
            }
            std::thread::sleep(MANUAL_ACTIVE_POLL);
            continue;
        }
        no_change_since = None;
        emit_progress(run, &stitcher, &mut last_preview);
        hint_motion = Some(if offset.dy != 0 { offset.dy } else { offset.dx });

        std::thread::sleep(MANUAL_ACTIVE_POLL);
    }

    if !run.is_current() {
        return Err("滚动截图已被新的任务取代".to_string());
    }
    if let Some(e) = capture_err {
        return Err(e);
    }
    if let Some(kind) = stopped_as_stall {
        if stitcher.frame_count <= 1 {
            return Err(match kind {
                StallKind::Reversed => "检测到反向滚动，未捕获到新内容".to_string(),
                StallKind::TooFast => "滚动太快，无法拼接，请放慢速度重试".to_string(),
            });
        }
    }
    stitcher.finalize()
}

/// 自动模式：SendInput 发送滚轮 → 截帧 → 拼接
fn run_auto_capture(
    config: &ScrollCaptureConfig,
    region: &CaptureRegion,
    run: &ScrollRun,
) -> Result<String, String> {
    let capture_loop = CaptureLoop::new(region);
    let scroll_input = ScrollInput::new();
    let mut stitcher = Stitcher::new(config);
    // 自动模式固定模拟“向下滚动”（仅支持该方向；左右/向上由用户手动滚动）
    stitcher.set_direction(ScrollDirection::Down);

    // 移动鼠标到选区中心（SendInput 滚轮发给光标下的窗口）；结束后恢复原光标位置
    let center_x = region.x + region.width as i32 / 2;
    let center_y = region.y + region.height as i32 / 2;
    let prev_cursor = scroll_input.cursor_pos().ok();
    if !run.cancelled() {
        if let Err(e) = scroll_input.move_to(center_x, center_y) {
            if let Some((x, y)) = prev_cursor {
                let _ = scroll_input.move_to(x, y);
            }
            return Err(e);
        }
    }

    let mut hint_dy: Option<i32> = None;
    // 到底判定"无变化结束"计时：None = 尚未进入"内容无变化"状态
    let mut no_change_since: Option<Instant> = None;
    let mut fail_streak: u32 = 0;
    let mut small_move_streak: u32 = 0;
    let mut last_preview: Option<Instant> = None;
    let mut scroll_err: Option<String> = None;
    let mut capture_err: Option<String> = None;

    loop {
        if run.cancelled() {
            log::info!("自动滚动捕获被停止");
            break;
        }

        if stitcher.total_length() >= config.max_length {
            log::info!("达到最大拼接长度 ({})", config.max_length);
            break;
        }

        let (frame_data, fw, fh) = match capture_with_retry(&capture_loop, run) {
            CaptureOutcome::Frame(d, w, h) => (d, w, h),
            CaptureOutcome::Cancelled => break,
            CaptureOutcome::Failed(e) => {
                capture_err = Some(format!("截帧失败: {}", e));
                break;
            }
        };
        if run.cancelled() {
            break;
        }

        if stitcher.is_empty() {
            stitcher.add_first_frame(&frame_data, fw, fh);
            emit_progress(run, &stitcher, &mut last_preview);
            if run.cancelled() {
                break;
            }
            if let Err(e) = scroll_input.scroll(config.scroll_step) {
                scroll_err = Some(format!("模拟滚动失败: {}", e));
                break;
            }
            if !sleep_cancelable(Duration::from_millis(config.scroll_delay_ms), run) {
                break;
            }
            continue;
        }

        // 滚动后帧内容几乎没变 → 已到达页面底部（或滚动无效）。
        // 不立即结束：持续 5 秒无变化才自动结束，避免用户误以为还在滚动。
        let similarity = simple_frame_similarity(stitcher.last_frame(), &frame_data, fw, fh);
        if similarity > 0.95 {
            let now = Instant::now();
            match no_change_since {
                None => no_change_since = Some(now),
                Some(t) => {
                    if now.duration_since(t) >= Duration::from_secs(5) {
                        log::info!("到达底部且约 5 秒无变化，自动结束");
                        break;
                    }
                }
            }
            if run.cancelled() {
                break;
            }
            if let Err(e) = scroll_input.scroll(config.scroll_step) {
                scroll_err = Some(format!("模拟滚动失败: {}", e));
                break;
            }
            if !sleep_cancelable(Duration::from_millis(config.scroll_delay_ms), run) {
                break;
            }
            continue;
        }
        no_change_since = None;

        let offset = column_match::compute_offset_ex(
            stitcher.last_frame(), &frame_data, fw, fh,
            hint_dy.unwrap_or(1),
            config.overlap_ratio, "vertical",
            !stitcher.content_locked(),
        );
        // 自动模式只向下滚：必须为正的向下位移（dy>0）
        let scroll_amt = offset.dy;

        // 匹配失败 → 不 resync、不猜 0 偏移（避免拼出断层/只追加 1 行）；
        // 继续滚动，若累计位移仍与旧基准有重叠可恢复，连续多帧失败则安全收尾。
        if offset.confidence < 0.5 || scroll_amt < 0 || scroll_amt > fh as i32 {
            fail_streak += 1;
            log::warn!(
                "自动模式匹配失败（置信度 {:.2}，dy={}，连续 {} 帧）",
                offset.confidence, scroll_amt, fail_streak
            );
            emit_scroll_warning(run, "滚动过快，正在重新尝试");
            if fail_streak >= AUTO_FAIL_LIMIT {
                log::warn!("连续多帧匹配失败，停止自动滚动");
                break;
            }
            if run.cancelled() {
                break;
            }
            if let Err(e) = scroll_input.scroll(config.scroll_step) {
                scroll_err = Some(format!("模拟滚动失败: {}", e));
                break;
            }
            if !sleep_cancelable(Duration::from_millis(config.scroll_delay_ms), run) {
                break;
            }
            continue;
        }
        fail_streak = 0;

        // 偏移极小（0~2px）：不追加（避免只追加 1 行），继续滚动；连续多帧过小视为无法继续滚动
        if scroll_amt < 3 {
            small_move_streak += 1;
            if small_move_streak >= AUTO_SMALL_MOVE_LIMIT {
                log::info!("连续多帧位移过小，停止自动滚动");
                break;
            }
            if run.cancelled() {
                break;
            }
            if let Err(e) = scroll_input.scroll(config.scroll_step) {
                scroll_err = Some(format!("模拟滚动失败: {}", e));
                break;
            }
            if !sleep_cancelable(Duration::from_millis(config.scroll_delay_ms), run) {
                break;
            }
            continue;
        }
        small_move_streak = 0;

        if !stitcher.append_frame(&frame_data, fw, fh, &offset) {
            fail_streak += 1;
            log::warn!("自动模式重叠区校验未通过（连续 {} 帧），继续滚动重试", fail_streak);
            emit_scroll_warning(run, "滚动过快，正在重新尝试");
            if fail_streak >= AUTO_FAIL_LIMIT {
                log::warn!("连续多帧重叠校验失败，停止自动滚动");
                break;
            }
            if run.cancelled() {
                break;
            }
            if let Err(e) = scroll_input.scroll(config.scroll_step) {
                scroll_err = Some(format!("模拟滚动失败: {}", e));
                break;
            }
            if !sleep_cancelable(Duration::from_millis(config.scroll_delay_ms), run) {
                break;
            }
            continue;
        }
        emit_progress(run, &stitcher, &mut last_preview);
        hint_dy = Some(scroll_amt);

        if run.cancelled() {
            break;
        }
        if let Err(e) = scroll_input.scroll(config.scroll_step) {
            scroll_err = Some(format!("模拟滚动失败: {}", e));
            break;
        }
        if !sleep_cancelable(Duration::from_millis(config.scroll_delay_ms), run) {
            break;
        }
    }

    // 先恢复光标（在 finalize 之前）：除非已被更新的自动模式 run 接管
    // （新自动 run 会把光标移到自己的选区）；被全屏/区域截图取代时仍应把光标还给用户。
    let cursor_taken_over = run.auto_owner.load(Ordering::SeqCst) != run.run_id;
    if !cursor_taken_over {
        if let Some((x, y)) = prev_cursor {
            let _ = scroll_input.move_to(x, y);
        }
    }
    if !run.is_current() {
        return Err("滚动截图已被新的任务取代".to_string());
    }
    if let Some(e) = capture_err {
        return Err(e);
    }
    if let Some(e) = scroll_err {
        return Err(e);
    }
    // 用户主动停止时即使只捕获到首帧也按结果收尾；自然结束却只有首帧 → 说明没滚动起来
    let user_cancelled = run.cancel.load(Ordering::SeqCst);
    if stitcher.frame_count <= 1 && !user_cancelled {
        return Err("自动滚动没有捕获到新内容（目标区域可能无法滚动）".to_string());
    }
    stitcher.finalize()
}

const PREVIEW_INTERVAL: Duration = Duration::from_millis(150);

fn emit_progress(run: &ScrollRun, stitcher: &Stitcher, last_preview: &mut Option<Instant>) {
    if !run.is_current() || run.cancel.load(Ordering::SeqCst) {
        return;
    }
    // 实时预览缩略图有成本（整图 clone + 缩放 + JPEG 编码 + 事件传输），限频到 ~7fps；
    // 进度统计（帧数/高度）仍然每帧更新。
    let with_preview = match *last_preview {
        None => true,
        Some(t) => t.elapsed() >= PREVIEW_INTERVAL,
    };
    if with_preview {
        *last_preview = Some(Instant::now());
    }
    let p = ScrollProgress {
        frame_count: stitcher.frame_count,
        // 手动模式首次有效匹配前方向未定，此时不臆测长度（水平滚动不应报选区高度）
        total_height: stitcher.direction.map(|_| stitcher.total_length()),
        max_length: stitcher.max_length,
        direction: stitcher.direction.map(|d| match d {
            ScrollDirection::Down => "down",
            ScrollDirection::Up => "up",
            ScrollDirection::Right => "right",
            ScrollDirection::Left => "left",
        }.to_string()),
        preview_data_url: if with_preview {
            stitcher.preview_data_url()
        } else {
            None
        },
    };
    let _ = run.app.emit("scroll:progress", p);
}

/// 推送"滚动太快"警告给工具栏（用户需放慢滚动才能可靠拼接）
fn emit_scroll_warning(run: &ScrollRun, message: &str) {
    if !run.is_current() {
        return;
    }
    let _ = run.app.emit("scroll:warning", serde_json::json!({"message": message}));
}

/// 帧相似度：2D 均匀网格采样（RGB 三通道差均 <5 视为相同），避免按字节步长采样只落到固定列栅格
/// 而漏掉窄条/居中列内容（例如 1200 宽只采到列 0/240/480/720/960）。
fn simple_frame_similarity(a: &[u8], b: &[u8], width: u32, height: u32) -> f64 {
    if a.len() != b.len() || width == 0 || height == 0 {
        return 0.0;
    }
    let stride = width as usize * 4;
    let sx = (width / 96).max(1);
    let sy = (height / 48).max(1);
    let mut matches = 0u64;
    let mut total = 0u64;
    let mut y = 0u32;
    while y < height {
        let row = y as usize * stride;
        let mut x = 0u32;
        while x < width {
            let i = row + x as usize * 4;
            if i + 2 < a.len() && i + 2 < b.len() {
                if (a[i] as i32 - b[i] as i32).abs() < 5
                    && (a[i + 1] as i32 - b[i + 1] as i32).abs() < 5
                    && (a[i + 2] as i32 - b[i + 2] as i32).abs() < 5
                {
                    matches += 1;
                }
                total += 1;
            }
            x += sx;
        }
        y += sy;
    }
    if total == 0 { 0.0 } else { matches as f64 / total as f64 }
}

/// 轻量帧指纹（2D 网格采样 FNV）：用于停滞等待期间识别“画面未变”而跳过重复匹配。
fn frame_fingerprint(a: &[u8], width: u32, height: u32) -> u64 {
    if width == 0 || height == 0 {
        return 0;
    }
    let stride = width as usize * 4;
    let sx = (width / 64).max(1);
    let sy = (height / 32).max(1);
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut y = 0u32;
    while y < height {
        let row = y as usize * stride;
        let mut x = 0u32;
        while x < width {
            let i = row + x as usize * 4;
            if i + 2 < a.len() {
                for k in 0..3 {
                    h ^= a[i + k] as u64;
                    h = h.wrapping_mul(0x0000_0100_0000_01b3);
                }
            }
            x += sx;
        }
        y += sy;
    }
    h
}

/// 校验“新帧重叠区”与现有画布的内容一致性：返回各行/列的平均不一致比例（0..1）。
/// 采用与匹配器一致的局部对比度墨迹度量（`column_match::span_mismatch`）：
/// 以每行/列自身中位亮度为背景比较文字/图标等局部结构，能容忍悬停高亮底色、选中底色、
/// ClearType 抗锯齿等整体色调/渲染差异，同时仍能识破错误位移造成的错位内容。
/// `off_x/off_y` 是画布 (0,0) 在当前帧坐标系中的位置（可为负）；无有效重叠/证据时返回 None。
fn overlap_mismatch_ratio(
    canvas: &[u8],
    canvas_w: u32,
    canvas_h: u32,
    frame: &[u8],
    frame_w: u32,
    frame_h: u32,
    off_x: i64,
    off_y: i64,
    trim_left: f64,
    trim_right: f64,
    trim_top: f64,
    trim_bottom: f64,
    vertical: bool,
) -> Option<f64> {
    if canvas_w == 0 || canvas_h == 0 || frame_w == 0 || frame_h == 0 {
        return None;
    }
    let cw = canvas_w as i64;
    let ch = canvas_h as i64;
    // 画布区域中落在当前帧范围内的部分
    let mut cx0 = (-off_x).clamp(0, cw);
    let mut cx1 = (frame_w as i64 - off_x).clamp(0, cw);
    let mut cy0 = (-off_y).clamp(0, ch);
    let mut cy1 = (frame_h as i64 - off_y).clamp(0, ch);
    if cx1 <= cx0 || cy1 <= cy0 {
        return None;
    }
    // 忽略紧邻拼接缝的一小段（例如固定底栏/吸顶栏首次出现时，该处行/列本来就会被新条带替换）
    let w0 = cx1 - cx0;
    let h0 = cy1 - cy0;
    let nx0 = cx0 + (w0 as f64 * trim_left).floor() as i64;
    let nx1 = cx1 - (w0 as f64 * trim_right).floor() as i64;
    let ny0 = cy0 + (h0 as f64 * trim_top).floor() as i64;
    let ny1 = cy1 - (h0 as f64 * trim_bottom).floor() as i64;
    if nx1 > nx0 && ny1 > ny0 {
        cx0 = nx0;
        cx1 = nx1;
        cy0 = ny0;
        cy1 = ny1;
    }
    // 选区叠加层的边框/角标若因关闭时序或坐标舍入落入边缘几像素，不应影响内容校验：
    // 校验区域统一忽略最外侧 4px（仅用于校验，不影响最终画布拼接）。
    const EDGE_IGNORE: i64 = 4;
    if cx1 - cx0 > 32 {
        cx0 += EDGE_IGNORE;
        cx1 -= EDGE_IGNORE;
    }
    if cy1 - cy0 > 32 {
        cy0 += EDGE_IGNORE;
        cy1 -= EDGE_IGNORE;
    }
    let canvas_stride = canvas_w as usize * 4;
    let frame_stride = frame_w as usize * 4;
    let fx0 = off_x + cx0;
    let fy0 = off_y + cy0;
    let mut ratios: Vec<f64> = Vec::new();
    let mut evidence = 0u64;
    const MAX_SAMPLE_LINES: usize = 128;
    const VERIFY_MIN_EVIDENCE: u64 = 24;
    if vertical {
        // 垂直滚动：按行比较水平像素段
        let span_len = (cx1 - cx0) as usize;
        if span_len == 0 || fx0 < 0 || fx0 + span_len as i64 > frame_w as i64 {
            return None;
        }
        let rows = (cy1 - cy0) as usize;
        let n = rows.min(MAX_SAMPLE_LINES);
        if n == 0 {
            return None;
        }
        for i in 0..n {
            let p = ((i * rows + rows / 2) / n).min(rows - 1);
            let cy = cy0 + p as i64;
            let fy = fy0 + p as i64;
            if cy < 0 || cy >= canvas_h as i64 || fy < 0 || fy >= frame_h as i64 {
                continue;
            }
            let ca = cy as usize * canvas_stride + cx0 as usize * 4;
            let fb = fy as usize * frame_stride + fx0 as usize * 4;
            if let Some((r, ev)) = column_match::span_mismatch(canvas, ca, 4, frame, fb, 4, span_len) {
                ratios.push(r);
                evidence += ev;
            }
        }
    } else {
        // 水平滚动：按列比较垂直像素段
        let span_len = (cy1 - cy0) as usize;
        if span_len == 0 || fy0 < 0 || fy0 + span_len as i64 > frame_h as i64 {
            return None;
        }
        let cols = (cx1 - cx0) as usize;
        let n = cols.min(MAX_SAMPLE_LINES);
        if n == 0 {
            return None;
        }
        for i in 0..n {
            let p = ((i * cols + cols / 2) / n).min(cols - 1);
            let cx = cx0 + p as i64;
            let fx = fx0 + p as i64;
            if cx < 0 || cx >= canvas_w as i64 || fx < 0 || fx >= frame_w as i64 {
                continue;
            }
            let ca = cy0 as usize * canvas_stride + cx as usize * 4;
            let fb = fy0 as usize * frame_stride + fx as usize * 4;
            if let Some((r, ev)) = column_match::span_mismatch(
                canvas, ca, canvas_stride, frame, fb, frame_stride, span_len,
            ) {
                ratios.push(r);
                evidence += ev;
            }
        }
    }
    if ratios.is_empty() || evidence < VERIFY_MIN_EVIDENCE {
        return None;
    }
    // 取中位数：悬停高亮行/少量异步加载图标/局部提示浮层只会影响少数行，不应主导整帧校验；
    // 错误位移则会让大多数行都不一致。
    ratios.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    Some(ratios[ratios.len() / 2])
}

/// 帧拼接器 — 逐帧累积像素为长图（支持 上/下/左/右 四个滚动方向，按内容自然顺序排列）
struct Stitcher {
    canvas: Vec<u8>,
    canvas_w: u32,
    canvas_h: u32,
    last_frame_data: Vec<u8>,
    last_frame_width: u32,
    last_frame_height: u32,
    frame_count: u32,
    max_length: u32,
    direction: Option<ScrollDirection>,
    /// 帧坐标系下的内容矩形 [content_x0, content_x1) × [content_y0, content_y1)：
    /// 正交于滚动轴的固定条带（固定侧栏/固定滚动条/固定表头）首次匹配时锁定；
    /// 沿滚动轴的两端边界逐帧按固定条带检测动态跟踪（见 edge/anchor）。
    content_x0: u32,
    content_x1: u32,
    content_y0: u32,
    content_y1: u32,
    content_locked: bool,
    /// 画布“生长边”在上一帧坐标中的位置（Down=底行 y / Up=顶行 y / Right=右列 x / Left=左列 x）
    edge: i64,
    /// 上一次向生长边新增的行/列数（固定条带首次被识别时撤销上一帧的误追加块）
    last_added: u32,
    /// 上一次追加时生长边是否已识别出固定条带（用于检测“条带首次被识别”的过渡帧）
    last_band_detected: bool,
}

impl Stitcher {
    fn new(config: &ScrollCaptureConfig) -> Self {
        Self {
            canvas: Vec::new(),
            canvas_w: 0,
            canvas_h: 0,
            last_frame_data: Vec::new(),
            last_frame_width: 0,
            last_frame_height: 0,
            frame_count: 0,
            max_length: config.max_length,
            direction: None,
            content_x0: 0,
            content_x1: 0,
            content_y0: 0,
            content_y1: 0,
            content_locked: false,
            edge: 0,
            last_added: 0,
            last_band_detected: false,
        }
    }

    fn is_empty(&self) -> bool { self.frame_count == 0 }
    fn last_frame(&self) -> &[u8] { &self.last_frame_data }
    /// 是否已锁定内容矩形（之后不再需要计算正交轴内容范围）
    fn content_locked(&self) -> bool { self.content_locked }

    fn set_direction(&mut self, dir: ScrollDirection) {
        self.direction = Some(dir);
    }

    /// 沿滚动轴的总长度：垂直=高度，水平=宽度（首次拼接前默认为高度）
    fn total_length(&self) -> u32 {
        match self.direction {
            Some(ScrollDirection::Right) | Some(ScrollDirection::Left) => self.canvas_w,
            _ => self.canvas_h,
        }
    }

    fn add_first_frame(&mut self, data: &[u8], width: u32, height: u32) {
        self.canvas = data.to_vec();
        self.canvas_w = width;
        self.canvas_h = height;
        self.last_frame_data = data.to_vec();
        self.last_frame_width = width;
        self.last_frame_height = height;
        self.frame_count = 1;
    }

    /// 首次成功拼接时确定内容矩形并把首帧画布裁剪到该矩形（一次性拷贝）。
    /// 返回 false 仅当裁剪本身失败（实际不可达）。
    fn apply_content_range(&mut self, dir: ScrollDirection, x0: u32, x1: u32, y0: u32, y1: u32, frame_w: u32, frame_h: u32) -> bool {
        let valid = x1 > x0 && y1 > y0 && x1 <= self.canvas_w && y1 <= self.canvas_h && x1 <= frame_w && y1 <= frame_h;
        if !valid {
            log::warn!("内容矩形无效（{:?} x[{}..{}) y[{}..{})），回退整帧范围", dir, x0, x1, y0, y1);
            self.content_x0 = 0;
            self.content_x1 = frame_w;
            self.content_y0 = 0;
            self.content_y1 = frame_h;
            self.content_locked = true;
            return true;
        }
        let mut nh = self.canvas_h;
        let mut nw = self.canvas_w;
        if y0 > 0 || y1 < nh {
            match stitch_canvas::crop_canvas_rows(&mut self.canvas, nw, nh, y0, y1) {
                Some(h) => nh = h,
                None => return false,
            }
        }
        if x0 > 0 || x1 < nw {
            match stitch_canvas::crop_canvas_cols(&mut self.canvas, nw, nh, x0, x1) {
                Some(w) => nw = w,
                None => return false,
            }
        }
        log::info!(
            "内容区裁剪: {:?} 帧 {}x{} → 内容矩形 x[{}..{}) y[{}..{})，画布 {}x{}→{}x{}",
            dir, frame_w, frame_h, x0, x1, y0, y1, self.canvas_w, self.canvas_h, nw, nh
        );
        self.canvas_w = nw;
        self.canvas_h = nh;
        self.content_x0 = x0;
        self.content_x1 = x1;
        self.content_y0 = y0;
        self.content_y1 = y1;
        self.content_locked = true;
        true
    }

    /// 尝试拼接一帧；返回 false 表示该帧被拒绝（重叠区与画布不一致/方向不符/无效），
    /// 画布与基准帧保持不变，调用方应按匹配失败处理。
    fn append_frame(&mut self, data: &[u8], width: u32, frame_h: u32, offset: &super::OffsetResult) -> bool {
        let Some(dir) = ScrollDirection::from_offset(offset.dx, offset.dy) else {
            return false;
        };
        if let Some(locked) = self.direction {
            if locked != dir {
                log::warn!("拼接方向 {:?} 与已锁定方向 {:?} 不一致，忽略本帧", dir, locked);
                return false;
            }
        } else {
            self.direction = Some(dir);
        }

        let vertical = matches!(dir, ScrollDirection::Down | ScrollDirection::Up);
        let axis_len = if vertical { frame_h } else { width } as i64;
        let mut shift = match dir {
            ScrollDirection::Down => offset.dy.max(0) as i64,
            ScrollDirection::Up => (-offset.dy).max(0) as i64,
            ScrollDirection::Right => offset.dx.max(0) as i64,
            ScrollDirection::Left => (-offset.dx).max(0) as i64,
        };
        if shift <= 0 || axis_len <= 0 {
            return false;
        }

        // 匹配器给出的沿滚动轴固定条带范围（有效时使用，否则视为无固定条带）
        let bands_valid = offset.axis_len as i64 == axis_len
            && offset.content_end > offset.content_start
            && (offset.content_end as i64) <= axis_len
            && (offset.content_start as i64) < (offset.content_end as i64);
        let (band_start, band_end) = if bands_valid {
            (offset.content_start as i64, axis_len - offset.content_end as i64)
        } else {
            (0i64, 0i64)
        };

        let first_append = !self.content_locked;
        let growing_band = match dir {
            ScrollDirection::Down | ScrollDirection::Right => band_end,
            ScrollDirection::Up | ScrollDirection::Left => band_start,
        };

        // 首次成功拼接：正交轴固定条带锁定；沿滚动轴两端固定条带作为初值裁剪首帧
        if !self.content_locked {
            let ortho_len = if vertical { width } else { frame_h };
            let ortho_ok = offset.ortho_end > offset.ortho_start && offset.ortho_end <= ortho_len;
            let (x0, x1, y0, y1) = if vertical {
                let (ox0, ox1) = if ortho_ok { (offset.ortho_start, offset.ortho_end) } else { (0, width) };
                let (ay0, ay1) = if bands_valid { (offset.content_start, offset.content_end) } else { (0, frame_h) };
                (ox0, ox1, ay0, ay1)
            } else {
                let (oy0, oy1) = if ortho_ok { (offset.ortho_start, offset.ortho_end) } else { (0, frame_h) };
                let (ax0, ax1) = if bands_valid { (offset.content_start, offset.content_end) } else { (0, width) };
                (ax0, ax1, oy0, oy1)
            };
            if !self.apply_content_range(dir, x0, x1, y0, y1, width, frame_h) {
                return false;
            }
            self.edge = match dir {
                ScrollDirection::Down => y1 as i64,
                ScrollDirection::Up => y0 as i64,
                ScrollDirection::Right => x1 as i64,
                ScrollDirection::Left => x0 as i64,
            };
            self.last_added = 0;
        }

        // 当前帧内容锚点（沿滚动轴新内容可到达的边界）
        let anchor = match dir {
            ScrollDirection::Down | ScrollDirection::Right => axis_len - band_end,
            ScrollDirection::Up | ScrollDirection::Left => band_start,
        };

        let src_x0 = self.content_x0;
        let src_w = self.content_x1.saturating_sub(self.content_x0);
        let src_y0 = self.content_y0;
        let src_h = self.content_y1.saturating_sub(self.content_y0);

        // 固定条带首次被识别（上一帧追加时尚未识别）：上一帧追加的块里可能混入了固定条带像素
        // （条带晚出现/正在收缩/高度变化时都成立），整块撤销后由当前帧重新追加——仍可见的真实内容
        // 会从当前帧补回，避免只按当前条带高度少裁而残留条带行。
        let trim_transition = !first_append && self.last_added > 0 && growing_band > 0 && !self.last_band_detected;
        // 若发生了条带过渡裁剪而随后重叠校验失败，需要恢复画布/边沿（仅过渡帧才克隆，极少发生）
        let trim_backup = if trim_transition {
            Some((self.canvas.clone(), self.canvas_w, self.canvas_h, self.edge))
        } else {
            None
        };
        if trim_transition {
            // 位移 ≤ 半屏时，被撤销块里的真实内容在下一帧仍可见（可补回），整块撤销可同时修正条带收缩；
            // 位移 > 半屏时，块顶部内容已滚出下一帧顶部，整块撤销会丢内容 → 只按当前条带高度差裁剪。
            let trim = if shift + self.last_added as i64 <= axis_len {
                self.last_added
            } else {
                let excess = match dir {
                    ScrollDirection::Down | ScrollDirection::Right => (self.edge - anchor).max(0),
                    ScrollDirection::Up | ScrollDirection::Left => (anchor - self.edge).max(0),
                };
                excess.min(self.last_added as i64).max(0) as u32
            };
            match dir {
                ScrollDirection::Down => {
                    let t = stitch_canvas::trim_bottom_rows(&mut self.canvas, self.canvas_w, &mut self.canvas_h, trim);
                    if t > 0 {
                        self.edge -= t as i64;
                        log::info!("固定底栏首次识别：撤销底部上次追加 {} 行，按新边界重取", t);
                    }
                }
                ScrollDirection::Up => {
                    let t = stitch_canvas::trim_top_rows(&mut self.canvas, self.canvas_w, &mut self.canvas_h, trim);
                    if t > 0 {
                        self.edge += t as i64;
                        log::info!("固定吸顶栏首次识别：撤销顶部上次追加 {} 行，按新边界重取", t);
                    }
                }
                ScrollDirection::Right => {
                    let t = stitch_canvas::trim_right_cols(&mut self.canvas, &mut self.canvas_w, self.canvas_h, trim);
                    if t > 0 {
                        self.edge -= t as i64;
                        log::info!("固定右栏首次识别：撤销右侧上次追加 {} 列，按新边界重取", t);
                    }
                }
                ScrollDirection::Left => {
                    let t = stitch_canvas::trim_left_cols(&mut self.canvas, &mut self.canvas_w, self.canvas_h, trim);
                    if t > 0 {
                        self.edge += t as i64;
                        log::info!("固定左栏首次识别：撤销左侧上次追加 {} 列，按新边界重取", t);
                    }
                }
            }
        }

        // 裁剪/条带过渡之后，用现有画布校验新帧重叠区的像素一致性：
        // 若明显不一致（匹配位移/轴向错误，或处于模糊/撕裂的过渡帧），拒绝本帧避免错位行拼进长图
        // （避免字体变糊、乱码；错位还会导致后续行重复/丢失）。
        let (trim_l, trim_r, trim_t, trim_b) = match dir {
            ScrollDirection::Down => (0.0, 0.0, 0.0, 0.25),
            ScrollDirection::Up => (0.0, 0.0, 0.25, 0.0),
            ScrollDirection::Right => (0.0, 0.25, 0.0, 0.0),
            ScrollDirection::Left => (0.25, 0.0, 0.0, 0.0),
        };
        let verify_for_shift = |cand_shift: i64| -> Option<f64> {
            let (ox, oy): (i64, i64) = match dir {
                ScrollDirection::Down => {
                    let start = self.edge - cand_shift;
                    (src_x0 as i64, start - self.canvas_h as i64)
                }
                ScrollDirection::Up => (src_x0 as i64, self.edge + cand_shift),
                ScrollDirection::Right => {
                    let start = self.edge - cand_shift;
                    (start - self.canvas_w as i64, src_y0 as i64)
                }
                ScrollDirection::Left => (self.edge + cand_shift, src_y0 as i64),
            };
            overlap_mismatch_ratio(
                &self.canvas, self.canvas_w, self.canvas_h,
                data, width, frame_h,
                ox, oy,
                trim_l, trim_r, trim_t, trim_b,
                vertical,
            )
        };
        // 亚像素/平滑滚动帧的位移修正：匹配器按整数位移给出估计（如实际 10.5px 时给 10 或 11），
        // 连续滚动时若始终偏向同一侧会逐渐累积错位。用现有画布对 ±1 邻近整数位移做重叠内容校验，
        // 取与画布最吻合的一个（精确匹配 ratio 很低时直接采用，不增加额外开销）。
        let mut verify_result = verify_for_shift(shift);
        let needs_shift_refine = match verify_result {
            Some(r) => r > 0.02,
            None => true,
        };
        if needs_shift_refine {
            let mut best_shift = shift;
            let mut best_ratio = verify_result.unwrap_or(f64::MAX);
            for cand in [shift - 1, shift + 1] {
                if cand <= 0 || cand >= axis_len {
                    continue;
                }
                if let Some(r) = verify_for_shift(cand) {
                    if r < best_ratio {
                        best_ratio = r;
                        best_shift = cand;
                    }
                }
            }
            if best_shift != shift && best_ratio <= 0.35 {
                log::info!("重叠校验修正位移 {} → {}（不一致度 {:.1}%）", shift, best_shift, best_ratio * 100.0);
                shift = best_shift;
                verify_result = Some(best_ratio);
            }
        }
        let verify_ok = match verify_result {
            Some(ratio) if ratio <= 0.35 => true,
            Some(ratio) => {
                log::warn!(
                    "重叠区内容校验失败（不一致度 {:.1}% > 35%，方向 {:?}, 位移 {}）：拒绝本帧",
                    ratio * 100.0, dir, shift
                );
                false
            }
            None => {
                log::warn!("重叠区校验：无有效重叠内容（方向 {:?}, 位移 {}），拒绝本帧", dir, shift);
                false
            }
        };
        if !verify_ok {
            if let Some((canvas, cw, ch, edge)) = trim_backup {
                self.canvas = canvas;
                self.canvas_w = cw;
                self.canvas_h = ch;
                self.edge = edge;
            }
            return false;
        }

        // 按当前帧锚点追加/前插尚未覆盖的新内容（生长边坐标随滚动位移 s 平移）
        let mut added = 0u32;
        match dir {
            ScrollDirection::Down => {
                let start = self.edge - shift;
                if anchor > start {
                    let start_clamped = start.max(0);
                    let count = (anchor - start_clamped) as u32;
                    let before = self.canvas_h;
                    if count > 0
                        && stitch_canvas::append_bottom_rows(
                            &mut self.canvas, self.canvas_w, &mut self.canvas_h,
                            data, width, frame_h, src_x0, src_w, anchor as u32, count, self.max_length,
                        )
                    {
                        added = self.canvas_h - before;
                    }
                    self.edge = start_clamped + added as i64;
                } else {
                    self.edge = start;
                }
            }
            ScrollDirection::Up => {
                let start_top = self.edge + shift;
                if start_top > anchor {
                    let count = (start_top - anchor) as u32;
                    let before = self.canvas_h;
                    if count > 0
                        && stitch_canvas::prepend_top_rows(
                            &mut self.canvas, self.canvas_w, &mut self.canvas_h,
                            data, width, frame_h, src_x0, src_w, anchor as u32, count, self.max_length,
                        )
                    {
                        added = self.canvas_h - before;
                    }
                    self.edge = start_top - added as i64;
                } else {
                    self.edge = start_top;
                }
            }
            ScrollDirection::Right => {
                let start = self.edge - shift;
                if anchor > start {
                    let start_clamped = start.max(0);
                    let count = (anchor - start_clamped) as u32;
                    let before = self.canvas_w;
                    if count > 0
                        && stitch_canvas::append_right_cols(
                            &mut self.canvas, &mut self.canvas_w, self.canvas_h,
                            data, width, frame_h, src_y0, src_h, anchor as u32, count, self.max_length,
                        )
                    {
                        added = self.canvas_w - before;
                    }
                    self.edge = start_clamped + added as i64;
                } else {
                    self.edge = start;
                }
            }
            ScrollDirection::Left => {
                let start_left = self.edge + shift;
                if start_left > anchor {
                    let count = (start_left - anchor) as u32;
                    let before = self.canvas_w;
                    if count > 0
                        && stitch_canvas::prepend_left_cols(
                            &mut self.canvas, &mut self.canvas_w, self.canvas_h,
                            data, width, frame_h, src_y0, src_h, anchor as u32, count, self.max_length,
                        )
                    {
                        added = self.canvas_w - before;
                    }
                    self.edge = start_left - added as i64;
                } else {
                    self.edge = start_left;
                }
            }
        }
        self.last_added = added;
        self.last_band_detected = growing_band > 0;

        // 无论本次是否有新增（例如固定条带遮挡期），都用当前帧更新匹配基准并继续跟踪生长边
        self.last_frame_data.clear();
        self.last_frame_data.extend_from_slice(data);
        self.last_frame_width = width;
        self.last_frame_height = frame_h;
        if added > 0 {
            self.frame_count += 1;
        }
        true
    }

    /// 生成当前拼接结果的缩略图 data URL（供选区右侧实时预览）。
    /// 直接从画布最近邻采样生成 ≤200×400 的缩略图，避免整张长图 clone + 高质量缩放带来的卡顿
    /// （长图 + 快速滚动时，预览编码若耗时过长会拖慢采集帧率，导致帧间位移变大）。
    fn preview_data_url(&self) -> Option<String> {
        if self.canvas.is_empty() || self.canvas_w == 0 || self.canvas_h == 0 {
            return None;
        }
        let (out_w, out_h) = if self.canvas_w > 200 || self.canvas_h > 400 {
            let sx = 200.0 / self.canvas_w as f64;
            let sy = 400.0 / self.canvas_h as f64;
            let s = sx.min(sy);
            (
                ((self.canvas_w as f64 * s).round() as u32).max(1),
                ((self.canvas_h as f64 * s).round() as u32).max(1),
            )
        } else {
            (self.canvas_w, self.canvas_h)
        };
        let mut thumb = vec![0u8; (out_w as usize) * (out_h as usize) * 4];
        let row_bytes = self.canvas_w as usize * 4;
        for oy in 0..out_h {
            let src_y = (((oy as f64 + 0.5) * self.canvas_h as f64 / out_h as f64) as u32)
                .min(self.canvas_h - 1);
            let src_row = src_y as usize * row_bytes;
            let dst_row = oy as usize * out_w as usize * 4;
            for ox in 0..out_w {
                let src_x = (((ox as f64 + 0.5) * self.canvas_w as f64 / out_w as f64) as u32)
                    .min(self.canvas_w - 1);
                let si = src_row + src_x as usize * 4;
                let di = dst_row + ox as usize * 4;
                if si + 4 <= self.canvas.len() {
                    thumb[di..di + 4].copy_from_slice(&self.canvas[si..si + 4]);
                } else {
                    thumb[di + 3] = 255;
                }
            }
        }
        let img = image::RgbaImage::from_raw(out_w, out_h, thumb)?;
        crate::capture::encode_jpeg_data_url(&image::DynamicImage::ImageRgba8(img)).ok()
    }

    fn finalize(mut self) -> Result<String, String> {
        if self.canvas.is_empty() || self.canvas_w == 0 || self.canvas_h == 0 {
            return Err("没有捕获到任何帧".to_string());
        }
        let canvas = std::mem::take(&mut self.canvas);
        let img = image::RgbaImage::from_raw(self.canvas_w, self.canvas_h, canvas)
            .ok_or_else(|| "创建拼接图像失败".to_string())?;
        let dynamic = image::DynamicImage::ImageRgba8(img);

        let cache_dir = crate::capture::ensure_cache_dir();
        let output_path = cache_dir.join(format!("scroll_{}.png", uuid::Uuid::new_v4()));
        dynamic.save(&output_path)
            .map_err(|e| format!("保存拼接结果失败: {}", e))?;

        log::info!("滚动截图完成: {} ({}x{}, {} 帧, 方向 {:?})",
            output_path.display(), self.canvas_w, self.canvas_h, self.frame_count, self.direction);
        Ok(output_path.to_string_lossy().to_string())
    }
}
