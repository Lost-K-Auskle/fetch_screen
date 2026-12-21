use super::{screen, window, CaptureRegion, MonitorInfo};
use super::{save_to_cache, save_to_cache_jpeg};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use tauri::{Emitter, State};
use std::sync::Mutex;

/// 全屏截图状态
pub struct CaptureState {
    /// 最近一次全屏截图的缓存路径
    pub last_fullscreen_path: Mutex<Option<String>>,
    /// 待选区覆盖层读取的图像数据（窗口创建后由 overlay 通过 get_overlay_payload 取走）
    pub pending_overlay: Mutex<Option<OverlayPayload>>,
    /// 选区覆盖层的干净底图（RGBA 原始像素 + 宽高），供 capture_region 无损裁剪。
    /// 底图在 overlay 窗口创建前截取，不含 overlay 的遮罩/选区边框。
    pub pending_overlay_base: Mutex<Option<(Vec<u8>, u32, u32)>>,
    /// 待预览窗口读取的截图（按 preview 窗口 label 隔离，避免快速连截时串图）
    pub pending_previews: Mutex<HashMap<String, PreviewPayload>>,
    /// 当前贴图窗口 label（最近一次创建/操作的预览窗口；热键缺省作用对象）
    pub current_pin_label: Mutex<Option<String>>,
    /// 各预览窗的鼠标穿透状态: preview label -> bool
    pub pin_passthrough: Mutex<HashMap<String, bool>>,
    /// 各预览窗的穿透把手: preview label -> pinhandle label（双击把手恢复交互）
    pub pin_handles: Mutex<HashMap<String, String>>,
    /// 当前选区覆盖层窗口 label（同时作为互斥：同一时刻只允许一个选区覆盖层）
    pub active_overlay_label: Mutex<Option<String>>,
    /// 截图/滚动流程代次：每次被接受的新区域选区或全屏截图递增。
    /// 滚动选区确认后的后续步骤携带 overlay 的 flow token，与当前代次不符说明已被新流程取代。
    pub flow_gen: AtomicU64,
    /// 当前活动选区覆盖层的 flow token（complete_overlay 随 region:complete 下发）
    pub active_overlay_flow: Mutex<Option<u64>>,
    /// 选区覆盖层是否已确认交接（确认后关闭窗口不自动恢复主窗口，由前端流程接管）
    pub overlay_handoff: Mutex<bool>,
    /// 当前滚动选区边框浮层窗口 label
    pub scroll_frame_label: Mutex<Option<String>>,
    /// 当前滚动工具栏窗口 label
    pub scroll_toolbar_label: Mutex<Option<String>>,
    /// 穿透切换串行化锁：保证"读状态→取反→建/关把手→写回"原子完成（热键/按钮并发不丢切换、不产孤儿把手）
    pub pin_op_lock: Mutex<()>,
    /// 待滚动截图的选区（滚动截图工具栏读取后启动捕获）
    pub pending_scroll_region: Mutex<Option<CaptureRegion>>,
    /// 待滚动截图区域边框浮层读取的数据
    pub pending_scroll_frame: Mutex<Option<ScrollFramePayload>>,
}

impl CaptureState {
    pub fn new() -> Self {
        Self {
            last_fullscreen_path: Mutex::new(None),
            pending_overlay: Mutex::new(None),
            pending_overlay_base: Mutex::new(None),
            pending_previews: Mutex::new(HashMap::new()),
            current_pin_label: Mutex::new(None),
            pin_passthrough: Mutex::new(HashMap::new()),
            pin_handles: Mutex::new(HashMap::new()),
            active_overlay_label: Mutex::new(None),
            flow_gen: AtomicU64::new(0),
            active_overlay_flow: Mutex::new(None),
            overlay_handoff: Mutex::new(false),
            scroll_frame_label: Mutex::new(None),
            scroll_toolbar_label: Mutex::new(None),
            pin_op_lock: Mutex::new(()),
            pending_scroll_region: Mutex::new(None),
            pending_scroll_frame: Mutex::new(None),
        }
    }
}

/// 预览窗口的数据（路径 + 显示用 JPEG data URL）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreviewPayload {
    pub path: String,
    pub data_url: String,
}

/// 全屏截图覆盖层的数据
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverlayPayload {
    /// 虚拟桌面截图路径
    pub image_path: String,
    /// 覆盖层用途: "region"（普通区域截图）| "scroll"（滚动长截图先选区）
    pub intent: String,
    /// 虚拟桌面物理原点 (图像 (0,0) 对应的屏幕坐标)
    pub origin_x: i32,
    pub origin_y: i32,
    /// 图像尺寸 (物理像素)
    pub width: u32,
    pub height: u32,
    /// 显示用 JPEG data URL（规避 asset 协议在超大窗口下的加载问题）
    pub image_data_url: String,
}

/// 滚动截图区域边框浮层的数据
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScrollFramePayload {
    /// 选区（图像坐标，0,0 = 虚拟桌面原点）
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    /// 虚拟桌面物理尺寸（用于全屏 canvas 尺寸）
    pub desktop_width: u32,
    pub desktop_height: u32,
}

/// 根据配置决定是否在截图前隐藏主窗口。
/// 返回值表示"本次截图流程结束时是否应恢复主窗口并清除截屏排除属性"：
/// - 配置开启且主窗当前可见：隐藏 + 置 WDA_EXCLUDEFROMCAPTURE，返回 true；
/// - 配置开启但主窗已被之前的截图/滚动流程隐藏（WDA 仍置位）：同样返回 true，
///   这样全屏/区域流程接管或失败时能统一 show_main_window，不会把主窗永久留在隐藏态。
fn hide_main_window_for_capture(app: &tauri::AppHandle) -> bool {
    use tauri::Manager;
    let hide_ui = crate::system::config::load_config(app)
        .map(|c| c.hide_ui_on_capture)
        .unwrap_or(true);
    if !hide_ui {
        return false;
    }
    if let Some(main) = app.get_webview_window("main") {
        if main.is_visible().unwrap_or(true) {
            // WDA_EXCLUDEFROMCAPTURE：即使 hide() 的 DWM 重合成有延迟，
            // 也能保证任何时刻的 GDI/WGC 截屏都不含主窗口（彻底消除"定格残留"）
            if let Ok(hwnd) = main.hwnd() {
                set_window_excluded_from_capture(hwnd.0 as isize, true);
            }
            let _ = main.hide();
            wait_for_dwm_recompose();
            // 轮询确认主窗口真正从屏幕消失（DWM 重合成需要时间），
            // 否则 GDI 截屏会截到"定格"的主窗口画面
            wait_for_main_window_gone(app);
            return true;
        }
        // 已被之前的截图/滚动流程隐藏：仍需由本次流程收尾时恢复
        return true;
    }
    false
}

/// 设置窗口是否从屏幕捕获中排除（WDA_EXCLUDEFROMCAPTURE）。
/// 该属性让 GDI BitBlt / PrintWindow / WGC 等所有截屏 API 都看不到此窗口，
/// 是消除"隐藏后定格残留"的可靠手段（Win10 2004+ 支持）。
fn set_window_excluded_from_capture(hwnd: isize, exclude: bool) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        SetWindowDisplayAffinity, WINDOW_DISPLAY_AFFINITY,
    };
    const WDA_NONE: u32 = 0x0000_0000;
    const WDA_EXCLUDEFROMCAPTURE: u32 = 0x0000_0011;
    unsafe {
        let _ = SetWindowDisplayAffinity(
            HWND(hwnd as *mut _),
            WINDOW_DISPLAY_AFFINITY(if exclude { WDA_EXCLUDEFROMCAPTURE } else { WDA_NONE }),
        );
    }
}

/// 等待 DWM 完成重新合成：hide() 后若 GDI 立刻 BitBlt，会截到仍含主窗口的旧画面。
/// 固定 sleep 在混合 DPI 多显示器下不可靠，DwmFlush 阻塞直到桌面窗口管理器空闲。
fn wait_for_dwm_recompose() {
    use windows::Win32::Graphics::Dwm::DwmFlush;
    unsafe {
        let _ = DwmFlush();
    }
    // DwmFlush 保证命令已提交；再补一帧时长，确保 GDI 重定向表面已更新
    std::thread::sleep(std::time::Duration::from_millis(16));
}

/// 主窗口背景色 #0f1116 (RGB 15,17,22)，用于确认 hide() 后窗口确实从屏幕消失
const APP_BG_R: i32 = 15;
const APP_BG_G: i32 = 17;
const APP_BG_B: i32 = 22;

/// 采样屏幕区域，判断是否仍包含应用主窗口的背景色（说明窗口还没从屏幕消失）
fn region_has_app_bg(x: i32, y: i32, w: i32, h: i32) -> bool {
    use windows::Win32::Graphics::Gdi::*;

    let sw = w.min(48).max(8);
    let sh = h.min(48).max(8);
    let sx = x + (w - sw) / 2;
    let sy = y + (h - sh) / 2;

    unsafe {
        let hdc_screen = GetDC(None);
        let hdc_mem = CreateCompatibleDC(hdc_screen);
        let hbmp = CreateCompatibleBitmap(hdc_screen, sw, sh);
        let old = SelectObject(hdc_mem, hbmp);
        let _ = BitBlt(hdc_mem, 0, 0, sw, sh, hdc_screen, sx, sy, SRCCOPY);

        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: sw,
                biHeight: -sh,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0 as u32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut buf = vec![0u8; (sw * sh * 4) as usize];
        let lines = GetDIBits(
            hdc_mem,
            hbmp,
            0,
            sh as u32,
            Some(buf.as_mut_ptr() as _),
            &mut bmi,
            DIB_RGB_COLORS,
        );

        SelectObject(hdc_mem, old);
        let _ = DeleteObject(hbmp);
        let _ = DeleteDC(hdc_mem);
        ReleaseDC(None, hdc_screen);

        if lines != sh {
            return true; // 读取失败时保守认为窗口还在
        }

        let mut dark = 0u32;
        let mut total = 0u32;
        for px in buf.chunks_exact(4) {
            let b = px[0] as i32;
            let g = px[1] as i32;
            let r = px[2] as i32;
            if (r - APP_BG_R).abs() < 24 && (g - APP_BG_G).abs() < 24 && (b - APP_BG_B).abs() < 24 {
                dark += 1;
            }
            total += 1;
        }
        dark as f32 / total as f32 > 0.5
    }
}

/// 等待主窗口真正从屏幕消失：hide() 后 DWM 重合成需要时间，
/// 轮询主窗口区域直到背景色消失（最多 ~320ms）。
fn wait_for_main_window_gone(app: &tauri::AppHandle) {
    use tauri::Manager;
    if let Some(main) = app.get_webview_window("main") {
        if let (Ok(pos), Ok(size)) = (main.outer_position(), main.outer_size()) {
            let x = pos.x as i32;
            let y = pos.y as i32;
            let w = size.width as i32;
            let h = size.height as i32;
            if w <= 0 || h <= 0 {
                return;
            }
            for _ in 0..20 {
                if !region_has_app_bg(x, y, w, h) {
                    return; // 主窗口已从屏幕消失
                }
                std::thread::sleep(std::time::Duration::from_millis(16));
            }
        }
    }
}

/// 恢复主窗口显示（后端生命周期兜底用，可跨模块调用）
pub(crate) fn show_main_window(app: &tauri::AppHandle) {
    use tauri::Manager;
    if let Some(main) = app.get_webview_window("main") {
        // 解除截屏排除，恢复正常
        if let Ok(hwnd) = main.hwnd() {
            set_window_excluded_from_capture(hwnd.0 as isize, false);
        }
        let _ = main.show();
    }
}

/// 隐藏主窗口（供滚动截图流程使用，与 open_region_overlay 内部的隐藏/恢复逻辑一致）
#[tauri::command]
pub async fn hide_main_window(app: tauri::AppHandle) -> Result<bool, String> {
    Ok(hide_main_window_for_capture(&app))
}

/// 恢复主窗口显示并解除截屏排除（前端在选区完成/取消、滚动完成/失败后调用）
#[tauri::command]
pub async fn restore_main_window(app: tauri::AppHandle) -> Result<(), String> {
    show_main_window(&app);
    Ok(())
}

/// 清理选区覆盖层的暂存数据（取消选区或滚动选区确认后调用，释放整幅桌面底图内存）
#[tauri::command]
pub async fn clear_overlay_state(state: State<'_, CaptureState>) -> Result<(), String> {
    *state.pending_overlay.lock().unwrap() = None;
    *state.pending_overlay_base.lock().unwrap() = None;
    Ok(())
}

/// 选区覆盖层确认交接（原子）：标记已交接并向后端广播 region:complete。
/// 由 FullscreenOverlay 在裁剪完成后调用；标记与广播在同一命令内完成，
/// 避免"先标记后广播"之间窗口销毁导致主窗口永久隐藏（或先广播后标记导致误恢复）。
#[tauri::command]
pub async fn complete_overlay(
    app: tauri::AppHandle,
    state: State<'_, CaptureState>,
    path: String,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    intent: Option<String>,
) -> Result<(), String> {
    *state.overlay_handoff.lock().unwrap() = true;
    let flow_token = *state.active_overlay_flow.lock().unwrap();
    let intent = match intent.as_deref() {
        Some("scroll") => "scroll",
        _ => "region",
    };
    let _ = app.emit(
        "region:complete",
        serde_json::json!({
            "path": path, "x": x, "y": y, "width": width, "height": height,
            "intent": intent, "flow_token": flow_token
        }),
    );
    Ok(())
}

/// 释放选区覆盖层占用（失败/异常销毁时调用）
fn release_overlay_reservation(app: &tauri::AppHandle) {
    use tauri::Manager;
    let state = app.state::<CaptureState>();
    *state.active_overlay_label.lock().unwrap() = None;
    *state.active_overlay_flow.lock().unwrap() = None;
    *state.overlay_handoff.lock().unwrap() = false;
    *state.pending_overlay.lock().unwrap() = None;
    *state.pending_overlay_base.lock().unwrap() = None;
}

/// 释放滚动工具栏窗口的暂存（仅当 label 仍是当前登记值时）
fn release_scroll_toolbar_reservation(app: &tauri::AppHandle, label: &str) {
    use tauri::Manager;
    let state = app.state::<CaptureState>();
    let is_mine = { state.scroll_toolbar_label.lock().unwrap().as_deref() == Some(label) };
    if is_mine {
        *state.scroll_toolbar_label.lock().unwrap() = None;
        *state.pending_scroll_region.lock().unwrap() = None;
    }
}

/// 释放滚动选区边框浮层窗口的暂存（仅当 label 仍是当前登记值时）
fn release_scroll_frame_reservation(app: &tauri::AppHandle, label: &str) {
    use tauri::Manager;
    let state = app.state::<CaptureState>();
    let is_mine = { state.scroll_frame_label.lock().unwrap().as_deref() == Some(label) };
    if is_mine {
        *state.scroll_frame_label.lock().unwrap() = None;
        *state.pending_scroll_frame.lock().unwrap() = None;
    }
}

/// 关闭当前滚动选区边框浮层窗口并清理登记（工具栏创建失败回滚等场景）
pub(crate) fn close_scroll_frame_window(app: &tauri::AppHandle) {
    use tauri::Manager;
    let state = app.state::<CaptureState>();
    let label = state.scroll_frame_label.lock().unwrap().take();
    *state.pending_scroll_frame.lock().unwrap() = None;
    if let Some(l) = label {
        if let Some(w) = app.get_webview_window(&l) {
            let _ = w.hide();
            let _ = w.close();
        }
    }
}

/// 关闭旧的滚动浮层（边框 + 工具栏）并等 DWM 重合成，确保随后的 BitBlt 底图/全屏不包含它们。
fn close_scroll_overlays_blocking(app: &tauri::AppHandle) {
    use tauri::Manager;
    let state = app.state::<CaptureState>();
    let frame = state.scroll_frame_label.lock().unwrap().take();
    let toolbar = state.scroll_toolbar_label.lock().unwrap().take();
    *state.pending_scroll_frame.lock().unwrap() = None;
    *state.pending_scroll_region.lock().unwrap() = None;
    let mut closed = false;
    for label in [frame, toolbar].into_iter().flatten() {
        if let Some(w) = app.get_webview_window(&label) {
            let _ = w.hide();
            let _ = w.close();
            closed = true;
        }
    }
    if closed {
        // hide/close 从命令线程异步投递到主线程；给主线程 + DWM 一点时间真正撤下旧浮层
        std::thread::sleep(std::time::Duration::from_millis(40));
        wait_for_dwm_recompose();
    }
}

/// 关闭一个旧浮层窗口并等待它从画面消失（hide + close + DWM）；窗口不存在时立即返回。
fn close_window_gracefully(app: &tauri::AppHandle, label: &str) {
    use tauri::Manager;
    if let Some(w) = app.get_webview_window(label) {
        let _ = w.hide();
        let _ = w.close();
        std::thread::sleep(std::time::Duration::from_millis(40));
        wait_for_dwm_recompose();
    }
}

/// 校正窗口位置：对比客户区原点 `inner_position` 与目标，按差值平移外框。
/// 返回是否发出了位置调整。
fn ensure_physical_position(win: &tauri::WebviewWindow, x: i32, y: i32) -> bool {
    if let Ok(inner) = win.inner_position() {
        let dx = x - inner.x;
        let dy = y - inner.y;
        if dx != 0 || dy != 0 {
            if let Ok(outer) = win.outer_position() {
                let _ = win.set_position(tauri::Position::Physical(tauri::PhysicalPosition::new(
                    outer.x + dx,
                    outer.y + dy,
                )));
                return true;
            }
        }
    }
    false
}

/// 校正窗口客户区尺寸（Physical）。返回是否发出了尺寸调整。
fn ensure_physical_size(win: &tauri::WebviewWindow, w: u32, h: u32) -> bool {
    if let Ok(size) = win.inner_size() {
        if size.width != w || size.height != h {
            let _ = win.set_size(tauri::Size::Physical(tauri::PhysicalSize::new(w, h)));
            return true;
        }
    }
    false
}

/// 先移位置、后设尺寸：跨显示器移动触发 WM_DPICHANGED 时，后到的 SetSize 覆盖系统建议尺寸。
/// 仅当物理几何与目标不一致时调整（主屏常规路径不触发二次 set）。
fn ensure_physical_geometry(win: &tauri::WebviewWindow, x: i32, y: i32, w: u32, h: u32) -> bool {
    let moved = ensure_physical_position(win, x, y);
    let sized = ensure_physical_size(win, w, h);
    moved || sized
}

/// 初次校正若确有调整，等主线程处理移动/DPICHANGED 后复核一次几何（平时无额外延迟）。
fn settle_physical_geometry(win: &tauri::WebviewWindow, x: i32, y: i32, w: u32, h: u32) {
    if ensure_physical_geometry(win, x, y, w, h) {
        std::thread::sleep(std::time::Duration::from_millis(30));
        let _ = ensure_physical_geometry(win, x, y, w, h);
    }
}

fn settle_physical_position(win: &tauri::WebviewWindow, x: i32, y: i32) {
    if ensure_physical_position(win, x, y) {
        std::thread::sleep(std::time::Duration::from_millis(30));
        let _ = ensure_physical_position(win, x, y);
    }
}

/// 获取当前鼠标屏幕坐标（物理像素，GetCursorPos）
fn get_cursor_pos() -> (i32, i32) {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
    let mut pt = POINT::default();
    unsafe {
        if GetCursorPos(&mut pt).is_ok() {
            return (pt.x, pt.y);
        }
    }
    (0, 0)
}

#[tauri::command]
pub async fn capture_fullscreen(
    app: tauri::AppHandle,
    state: State<'_, CaptureState>,
) -> Result<String, String> {
    use tauri::Manager;
    log::info!("capture_fullscreen 被调用");

    // 选区覆盖层打开时忽略全屏热键（避免把 overlay 自身截进全屏图、抢走选区键盘焦点）
    if state.active_overlay_label.lock().unwrap().is_some() {
        return Err("正在选区中，请先完成或取消".to_string());
    }
    // 被接受的新截图流程：递增流程代次，使旧的滚动选区确认续体（flow token 失效）静默退出
    state.flow_gen.fetch_add(1, Ordering::SeqCst);
    // 若有正在进行的滚动捕获/滚动浮层，先作废并撤下，避免把滚动 UI 截进全屏图
    app.state::<crate::scrollshot::commands::ScrollCaptureState>().supersede_current();
    close_scroll_overlays_blocking(&app);

    // 若开启"截图时隐藏 UI"，先隐藏主窗口，避免主窗口被截进全屏图
    let hid = hide_main_window_for_capture(&app);

    let img = match screen::capture_virtual_desktop_gdi() {
        Ok((img, _info)) => img,
        Err(e) => {
            if hid { show_main_window(&app); }
            log::error!("capture_fullscreen 截屏失败: {}", e);
            return Err(format!("截屏失败: {}", e));
        }
    };

    // 恢复主窗口
    if hid { show_main_window(&app); }

    let path = match save_to_cache_jpeg(&img, "fullscreen") {
        Ok(p) => p,
        Err(e) => {
            log::error!("capture_fullscreen 保存缓存失败: {}", e);
            return Err(e);
        }
    };
    let path_str = path.to_string_lossy().to_string();

    // 自动复制到剪贴板（后台线程，不阻塞预览显示）
    let copy_path = path.clone();
    std::thread::spawn(move || {
        if let Err(e) = crate::system::clipboard::copy_image_to_clipboard(&copy_path) {
            log::warn!("自动复制到剪贴板失败: {}", e);
        }
    });

    let mut last = state.last_fullscreen_path.lock().unwrap();
    *last = Some(path_str.clone());
    log::info!("capture_fullscreen 完成: {}", path_str);
    Ok(path_str)
}

/// 打开全屏选区覆盖层：先隐藏主窗口 → 截屏 → 存 payload → 建透明 overlay 窗口（无黑底闪烁）
/// 关键：先隐藏主窗口再截屏，确保背景干净；overlay 透明无背景，图片加载完前用户看不到变化。
/// `intent`: "region"（普通区域截图）| "scroll"（滚动长截图先选区，确认后不裁剪不写 region 文件）。
/// 返回是否被接受（已有选区覆盖层时忽略重复请求并返回 false，不递增流程代次）。
#[tauri::command]
pub async fn open_region_overlay(
    app: tauri::AppHandle,
    intent: Option<String>,
) -> Result<bool, String> {
    use tauri::{Manager, WebviewUrl, WebviewWindowBuilder};

    let intent = match intent.as_deref() {
        Some("scroll") => "scroll",
        _ => "region",
    }
    .to_string();
    let label = format!("overlay_{}", uuid::Uuid::new_v4());

    // 单实例互斥：已有选区覆盖层时忽略重复请求（连按热键不会叠出僵尸 overlay / 覆盖 pending）
    {
        let state = app.state::<CaptureState>();
        let mut active = state.active_overlay_label.lock().unwrap();
        if active.is_some() {
            log::info!("open_region_overlay 忽略：已有选区覆盖层");
            return Ok(false);
        }
        *active = Some(label.clone());
        // 被接受的新流程：递增代次并记录本次 overlay 的 flow token（complete_overlay 随事件下发）
        let token = state.flow_gen.fetch_add(1, Ordering::SeqCst) + 1;
        *state.active_overlay_flow.lock().unwrap() = Some(token);
        *state.overlay_handoff.lock().unwrap() = false;
    }
    log::info!("open_region_overlay 被调用 (intent={})", intent);

    // 开始新的截图流程 → 作废仍在进行的滚动捕获（不写结果、不发旧事件干扰新流程），
    // 并在截屏前撤下旧滚动浮层（否则会被 CAPTUREBLT 截进 overlay 底图）
    app.state::<crate::scrollshot::commands::ScrollCaptureState>().supersede_current();
    close_scroll_overlays_blocking(&app);

    // Step 1: 依据配置先隐藏主窗口，确保区域截图的背景截图不含主窗口。
    // hide 后需等 DWM 重合成（hide_main_window_for_capture 内已处理）。
    // 恢复由前端调用 restore_main_window 负责（会同时清除 WDA_EXCLUDEFROMCAPTURE 属性）。
    let hid = hide_main_window_for_capture(&app);

    // Step 2: 截屏（主窗口已隐藏，背景干净）
    let (img, info) = match screen::capture_virtual_desktop_gdi() {
        Ok(v) => v,
        Err(e) => {
            if hid { show_main_window(&app); }
            release_overlay_reservation(&app);
            log::error!("open_region_overlay 截屏失败: {}", e);
            return Err(format!("截屏失败: {}", e));
        }
    };
    let data_url = match super::encode_jpeg_data_url(&img) {
        Ok(d) => d,
        Err(e) => {
            if hid { show_main_window(&app); }
            release_overlay_reservation(&app);
            log::error!("open_region_overlay 编码失败: {}", e);
            return Err(e);
        }
    };
    log::info!("open_region_overlay 截屏完成: {}x{}", info.width, info.height);

    // Step 3: 存 payload + 干净底图（供 capture_region 无损裁剪，不含 overlay 遮罩/边框）
    {
        let state = app.state::<CaptureState>();
        let mut pending = state.pending_overlay.lock().unwrap();
        *pending = Some(OverlayPayload {
            image_path: String::new(),
            intent: intent.clone(),
            origin_x: info.x,
            origin_y: info.y,
            width: info.width,
            height: info.height,
            image_data_url: data_url,
        });
        let rgba = img.to_rgba8();
        let (w, h) = rgba.dimensions();
        *state.pending_overlay_base.lock().unwrap() = Some((rgba.into_raw(), w, h));
    }

    // Step 4: 创建透明 overlay 窗口（先不显示）
    let result = WebviewWindowBuilder::new(&app, &label, WebviewUrl::App("overlay.html".into()))
        .title("")
        .inner_size(info.width as f64, info.height as f64)
        .position(info.x as f64, info.y as f64)
        .decorations(false)
        // 关键：无边框窗口必须关闭系统阴影，否则 tao 在 WM_NCCALCSIZE 内缩客户区（100% DPI 左 8px/上 1px），
        // 导致 overlay 画面整体右下偏移、左/上露缝、右/下被推出屏幕。
        .shadow(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .resizable(false)
        .transparent(true)   // 透明窗口 — 图片加载完前桌面透出，无黑底闪烁
        .visible(false)      // 等前端 img.onload 后再 show()
        .build();
    match result {
        Ok(win) => {
            // 混合 DPI 下 builder 的逻辑坐标换算可能错位，按物理像素校正（几何一致时不做任何操作）
            settle_physical_geometry(&win, info.x, info.y, info.width, info.height);
        }
        Err(e) => {
            if hid { show_main_window(&app); }
            release_overlay_reservation(&app);
            return Err(format!("创建选区窗口失败: {}", e));
        }
    }

    Ok(true)
}

/// overlay 窗口挂载后调用，读取待显示的截图数据（克隆，幂等）
#[tauri::command]
pub async fn get_overlay_payload(
    state: State<'_, CaptureState>,
) -> Result<Option<OverlayPayload>, String> {
    let pending = state.pending_overlay.lock().unwrap();
    Ok(pending.clone())
}

/// 截图后显示浮窗预览（等比例，供用户选择置顶/关闭/删除）
#[tauri::command]
pub async fn show_preview(app: tauri::AppHandle, image_path: String) -> Result<(), String> {
    use tauri::{Manager, WebviewUrl, WebviewWindowBuilder};

    log::info!("show_preview: {}", image_path);

    let img = image::open(&image_path).map_err(|e| format!("加载图片失败: {}", e))?;
    let (iw, ih) = (img.width(), img.height());
    let monitors = screen::list_monitors()?;
    let primary = monitors
        .iter()
        .find(|m| m.is_primary)
        .or_else(|| monitors.first())
        .ok_or_else(|| "未检测到显示器".to_string())?;
    let cfg = crate::system::config::load_config(&app).unwrap_or_default();
    let cursor_pos = if cfg.preview_position == "cursor" {
        Some(get_cursor_pos())
    } else {
        None
    };
    // "光标处"模式按光标所在显示器定位（多屏时不会把副屏的光标钳回主屏边缘）
    let target = match cursor_pos {
        Some((cx, cy)) => monitors
            .iter()
            .find(|m| {
                cx >= m.x && cx < m.x + m.width as i32 && cy >= m.y && cy < m.y + m.height as i32
            })
            .unwrap_or(primary),
        None => primary,
    };
    let max_w = (target.width as f64 * 0.45).max(200.0);
    let max_h = (target.height as f64 * 0.40).max(200.0);
    let scale = (max_w / iw as f64).min(max_h / ih as f64).min(1.0);
    // 最小预览尺寸按目标屏缩放换算为物理像素（保证逻辑 CSS 宽 ≥120，窄图下右上角按钮不被裁）
    let sf = target.scale_factor.max(0.1);
    let min_phys = (120.0 * sf).ceil() as u32;
    let w = ((iw as f64 * scale).round() as u32).max(min_phys);
    let h = ((ih as f64 * scale).round() as u32).max(min_phys);

    let data_url = super::encode_jpeg_data_url(&img)?;
    let label = format!("preview_{}", uuid::Uuid::new_v4());
    {
        let state = app.state::<CaptureState>();
        state
            .pending_previews
            .lock()
            .unwrap()
            .insert(label.clone(), PreviewPayload { path: image_path.clone(), data_url });
    }

    // 浮窗默认位置：左上/右上/左下/右下，或"截图位置自选"(光标处)。以下 x/y/w/h 均为物理像素。
    let margin = 24.0;
    let (x_phys, y_phys) = match cfg.preview_position.as_str() {
        "top_left" => (target.x as f64 + margin, target.y as f64 + margin),
        "top_right" => (
            target.x as f64 + target.width as f64 - w as f64 - margin,
            target.y as f64 + margin,
        ),
        "bottom_left" => (
            target.x as f64 + margin,
            target.y as f64 + target.height as f64 - h as f64 - margin,
        ),
        "cursor" => {
            let (cx, cy) = cursor_pos.unwrap_or_else(get_cursor_pos);
            let max_x = (target.x as f64 + target.width as f64 - w as f64).max(target.x as f64);
            let max_y = (target.y as f64 + target.height as f64 - h as f64).max(target.y as f64);
            (
                (cx as f64 - w as f64 / 2.0).clamp(target.x as f64, max_x),
                (cy as f64 - h as f64 / 2.0).clamp(target.y as f64, max_y),
            )
        }
        _ => (
            target.x as f64 + target.width as f64 - w as f64 - margin,
            target.y as f64 + target.height as f64 - h as f64 - margin,
        ),
    };
    // builder 的 position/inner_size 是逻辑坐标：按目标显示器 DPI 换算，保证落到目标物理位置/尺寸
    let win = match WebviewWindowBuilder::new(&app, &label, WebviewUrl::App("preview.html".into()))
        .title("")
        .inner_size(w as f64 / sf, h as f64 / sf)
        .position(x_phys / sf, y_phys / sf)
        .decorations(false)
        .shadow(false) // 无边框窗口关闭系统阴影（避免客户区 insets 偏移）
        .always_on_top(false)
        .skip_taskbar(true)
        .resizable(true)
        .min_inner_size(120.0, 120.0)
        .transparent(true)
        .visible(false) // 先隐藏校正几何（避免跨屏错位闪现），再 show + focus
        .build()
    {
        Ok(w) => w,
        Err(e) => {
            // 建窗失败：回滚暂存 payload，避免大对象残留
            app.state::<CaptureState>()
                .pending_previews
                .lock()
                .unwrap()
                .remove(&label);
            return Err(format!("创建预览窗口失败: {}", e));
        }
    };
    // 先校正物理位置/尺寸（跨屏移动触发 DPICHANGED 后复核），再显示并聚焦
    settle_physical_geometry(&win, x_phys.round() as i32, y_phys.round() as i32, w, h);
    let _ = win.show();
    let _ = win.set_focus();

    let state = app.state::<CaptureState>();
    *state.current_pin_label.lock().unwrap() = Some(label.clone());
    // 只初始化新窗口自身的穿透状态，不影响其它已存在的预览窗
    state.pin_passthrough.lock().unwrap().insert(label, false);
    Ok(())
}

/// 预览窗口挂载后调用，读取本窗口对应的截图（幂等，不 take；按窗口 label 隔离）
#[tauri::command]
pub async fn get_preview_payload(
    window: tauri::WebviewWindow,
    state: State<'_, CaptureState>,
) -> Result<Option<PreviewPayload>, String> {
    let label = window.label().to_string();
    let p = state.pending_previews.lock().unwrap();
    Ok(p.get(&label).cloned())
}

/// 切换某个贴图/预览窗口的鼠标穿透（命令/热键共用，串行化）。
/// 开启时创建该窗口专属的小把手（顶部居中），关闭时只销毁它自己的把手；
/// 通过带 label 的 payload 广播 pin:passthrough，前端按自己的 label 过滤，避免多浮窗串扰。
pub fn apply_pin_passthrough(
    app: &tauri::AppHandle,
    enabled: bool,
    target_label: Option<String>,
) -> Result<bool, String> {
    use tauri::Manager;
    let state = app.state::<CaptureState>();
    let _guard = state.pin_op_lock.lock().unwrap();
    apply_pin_passthrough_locked(app, &state, enabled, target_label)
}

/// 切换指定预览窗（缺省为当前活动预览窗）的穿透；持锁完成"读当前状态→取反→应用"，
/// 保证并发/长按热键时不会丢失切换或产生孤儿把手。
pub fn toggle_pin_passthrough(
    app: &tauri::AppHandle,
    target_label: Option<String>,
) -> Result<bool, String> {
    use tauri::Manager;
    let state = app.state::<CaptureState>();
    let _guard = state.pin_op_lock.lock().unwrap();
    let label = match target_label {
        Some(l) => l,
        None => state
            .current_pin_label
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| "没有活动的贴图窗口".to_string())?,
    };
    if app.get_webview_window(&label).is_none() {
        return Err("贴图窗口不存在".to_string());
    }
    let current = state
        .pin_passthrough
        .lock()
        .unwrap()
        .get(&label)
        .copied()
        .unwrap_or(false);
    apply_pin_passthrough_locked(app, &state, !current, Some(label))
}

fn apply_pin_passthrough_locked(
    app: &tauri::AppHandle,
    state: &CaptureState,
    enabled: bool,
    target_label: Option<String>,
) -> Result<bool, String> {
    use tauri::{Manager, WebviewUrl, WebviewWindowBuilder};

    let label = match target_label {
        Some(l) => l,
        None => state
            .current_pin_label
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| "没有活动的贴图窗口".to_string())?,
    };
    let Some(win) = app.get_webview_window(&label) else {
        return Err("贴图窗口不存在".to_string());
    };
    // 验证目标窗口存在后再登记为"当前活动"预览窗
    *state.current_pin_label.lock().unwrap() = Some(label.clone());

    win.set_ignore_cursor_events(enabled)
        .map_err(|e| format!("切换穿透失败: {}", e))?;
    state
        .pin_passthrough
        .lock()
        .unwrap()
        .insert(label.clone(), enabled);
    log::info!("贴图穿透 [{}]: {}", label, enabled);

    // 只关闭该窗口自己的旧把手（不影响其它预览窗）
    let old_handle = state.pin_handles.lock().unwrap().remove(&label);
    if let Some(h) = old_handle {
        if let Some(hw) = app.get_webview_window(&h) {
            let _ = hw.close();
        }
    }

    if enabled {
        if let (Ok(pos), Ok(size)) = (win.outer_position(), win.outer_size()) {
            // 把手的 CSS 尺寸 18×40；按预览窗所在显示器 DPI 换算成物理像素定位（顶边距 2 CSS px）
            let sf = win.scale_factor().unwrap_or(1.0).max(0.1);
            let hw_css = 18.0;
            let hh_css = 40.0;
            let hw_phys = hw_css * sf;
            let hh_phys = hh_css * sf;
            let hx = pos.x as f64 + (size.width as f64 - hw_phys) / 2.0;
            // 浮窗贴近屏幕顶部时把手不跑到屏外
            let min_y = crate::capture::screen::virtual_desktop_origin().1 as f64;
            let hy = (pos.y as f64 - hh_phys - 2.0 * sf).max(min_y);
            let hl = format!("pinhandle_{}", uuid::Uuid::new_v4());
            let handle_res = WebviewWindowBuilder::new(app, &hl, WebviewUrl::App("pinhandle.html".into()))
                .title("")
                .inner_size(hw_css, hh_css)
                .position(hx / sf, hy / sf)
                .decorations(false)
                .shadow(false)
                .focused(false) // 不抢正在输入窗口的焦点
                .always_on_top(true)
                .skip_taskbar(true)
                .transparent(true)
                .resizable(false)
                .visible(false)
                .build();
            if let Ok(handle) = handle_res {
                // 先登记映射：若预览窗在此期间被关闭，Destroyed 清理会连带关闭该把手
                state.pin_handles.lock().unwrap().insert(label.clone(), hl.clone());
                settle_physical_geometry(
                    &handle,
                    hx.round() as i32,
                    hy.round() as i32,
                    hw_phys.round() as u32,
                    hh_phys.round() as u32,
                );
                // 建把手期间预览窗可能被关闭/状态被改：确认仍需要穿透后才展示，否则关闭并把
                // 手避免成为孤儿窗口
                let still_needed = app.get_webview_window(&label).is_some()
                    && state.pin_handles.lock().unwrap().get(&label) == Some(&hl)
                    && state
                        .pin_passthrough
                        .lock()
                        .unwrap()
                        .get(&label)
                        .copied()
                        .unwrap_or(false)
                        == enabled;
                if still_needed {
                    let _ = handle.show();
                    log::info!("已创建穿透把手 [{}]", label);
                } else {
                    let _ = handle.close();
                    let mut handles = state.pin_handles.lock().unwrap();
                    if handles.get(&label) == Some(&hl) {
                        handles.remove(&label);
                    }
                }
            }
        }
    }

    // 同步前端穿透状态：Tauri v2 的 emit 是广播，payload 带 label 让各预览窗自行过滤
    let _ = win.emit(
        "pin:passthrough",
        serde_json::json!({ "label": label, "enabled": enabled }),
    );
    Ok(enabled)
}

/// 切换贴图窗口的鼠标穿透。
/// `label` 为发起调用的预览窗（缺省用当前活动预览窗）；
/// 从 pinhandle 调用（双击把手恢复）时自动反查其所属预览窗。
#[tauri::command]
pub async fn set_pin_passthrough(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    enabled: bool,
    label: Option<String>,
) -> Result<bool, String> {
    use tauri::Manager;
    let caller = window.label().to_string();
    let target = if caller.starts_with("pinhandle_") {
        // 双击把手恢复交互：找到这个把手所属的预览窗；找不到（已清理/孤儿把手）则忽略，
        // 不能回退到 current_pin_label 误切别的浮窗
        let owner = {
            let state = app.state::<CaptureState>();
            let handles = state.pin_handles.lock().unwrap();
            handles
                .iter()
                .find_map(|(preview, handle)| (handle == &caller).then(|| preview.clone()))
        };
        match owner {
            Some(o) => Some(o),
            None => return Ok(false),
        }
    } else if label.is_some() {
        label
    } else if caller.starts_with("preview_") {
        Some(caller)
    } else {
        None
    };
    apply_pin_passthrough(&app, enabled, target)
}

/// 删除截图文件
#[tauri::command]
pub async fn delete_image(path: String) -> Result<(), String> {
    log::info!("delete_image: {}", path);
    std::fs::remove_file(&path).map_err(|e| format!("删除失败: {}", e))
}

/// 在资源管理器中打开截图缓存目录
#[tauri::command]
pub async fn open_cache_dir() -> Result<(), String> {
    let dir = super::ensure_cache_dir();
    let dir_str = dir.to_string_lossy().to_string();
    std::process::Command::new("explorer")
        .arg(&dir_str)
        .spawn()
        .map_err(|e| format!("打开缓存目录失败: {}", e))?;
    log::info!("打开缓存目录: {}", dir_str);
    Ok(())
}

/// 裁剪选区覆盖层确认的区域（优先用打开 overlay 时的干净底图）
#[tauri::command]
pub async fn capture_region(
    _app: tauri::AppHandle,
    state: State<'_, CaptureState>,
    region: CaptureRegion,
) -> Result<String, String> {
    log::info!("capture_region 被调用: x={} y={} {}x{}", region.x, region.y, region.width, region.height);

    // 优先从 overlay 打开时的干净底图裁剪（不含 overlay 的遮罩/选区边框）。
    // 底图是虚拟桌面图像坐标，region 也是图像坐标，直接裁剪即可。
    let cropped = {
        let base = state.pending_overlay_base.lock().unwrap().clone();
        match base {
            Some((raw, w, h)) => {
                let img = image::RgbaImage::from_raw(w, h, raw)
                    .ok_or_else(|| "创建底图失败".to_string())?;
                screen::crop_region(&image::DynamicImage::ImageRgba8(img), &region)
            }
            None => {
                // 兜底：现场重截（可能含 overlay 边框，但至少可用）
                let img = screen::capture_virtual_desktop_gdi()?.0;
                screen::crop_region(&img, &region)
            }
        }
    };
    let output_path = save_to_cache(&cropped, "region")?;

    // 自动复制到剪贴板（后台线程）
    let copy_path = output_path.clone();
    std::thread::spawn(move || {
        if let Err(e) = crate::system::clipboard::copy_image_to_clipboard(&copy_path) {
            log::warn!("自动复制到剪贴板失败: {}", e);
        }
    });

    // 裁剪完成后清理选区暂存（下次 open_region_overlay 会重新存）
    *state.pending_overlay_base.lock().unwrap() = None;
    *state.pending_overlay.lock().unwrap() = None;

    Ok(output_path.to_string_lossy().to_string())
}

#[tauri::command]
pub async fn capture_window(hwnd: Option<i64>) -> Result<String, String> {
    match hwnd {
        Some(h) => {
            let img = window::capture_window_by_hwnd(h as isize)?;
            let path = save_to_cache(&img, "window")?;
            Ok(path.to_string_lossy().to_string())
        }
        None => {
            let img = screen::capture_virtual_desktop_gdi()?.0;
            let path = save_to_cache(&img, "window")?;
            Ok(path.to_string_lossy().to_string())
        }
    }
}

#[tauri::command]
pub async fn capture_monitors() -> Result<Vec<MonitorInfo>, String> {
    screen::list_monitors()
}

/// 打开滚动截图浮动工具栏（底部居中大面板，Lark 式）
/// `flow_token`: 滚动选区确认时 overlay 的流程代次；若已被新的截图流程取代则拒绝（旧续体静默退出）。
#[tauri::command]
pub async fn open_scroll_toolbar(
    app: tauri::AppHandle,
    x: i32, y: i32, width: u32, height: u32,
    flow_token: Option<u64>,
) -> Result<(), String> {
    use tauri::{Manager, WebviewUrl, WebviewWindowBuilder};

    // 工具栏窗口：宽度/高度按内容（含标题、警告、进度三行）留足余量，避免内容被窗口顶部裁掉
    let ww = 560.0;
    let wh = 100.0;
    let label = format!("scroll_toolbar_{}", uuid::Uuid::new_v4());
    let state = app.state::<CaptureState>();
    let my_flow = {
        let cur = state.flow_gen.load(Ordering::SeqCst);
        if let Some(t) = flow_token {
            if t != cur {
                return Err("流程已过期".to_string());
            }
        }
        cur
    };

    // 主显示器底部居中（位置按物理像素算，再除以主屏缩放换算成逻辑坐标）
    let monitors = match screen::list_monitors() {
        Ok(m) => m,
        Err(e) => {
            if state.flow_gen.load(Ordering::SeqCst) == my_flow {
                close_scroll_frame_window(&app);
            }
            return Err(e);
        }
    };
    let primary = match monitors.iter().find(|m| m.is_primary).or_else(|| monitors.first()) {
        Some(m) => m,
        None => {
            if state.flow_gen.load(Ordering::SeqCst) == my_flow {
                close_scroll_frame_window(&app);
            }
            return Err("未检测到显示器".to_string());
        }
    };
    let sf = primary.scale_factor.max(0.1);
    let ww_phys = ww * sf;
    let wh_phys = wh * sf;
    let mut cx_phys = primary.x as f64 + primary.width as f64 / 2.0 - ww_phys / 2.0;
    let mut cy_phys = primary.y as f64 + primary.height as f64 - wh_phys - 60.0;
    // 工具栏是透明 DWM 合成窗口，会被屏幕 BitBlt 截进帧；若默认底部居中位置与选区重叠，
    // 优先挪到选区上方/下方/左侧/右侧，避免固定 UI 遮挡捕获区域。
    let (vox, voy) = screen::virtual_desktop_origin();
    let sel_l = x as f64 + vox as f64;
    let sel_t = y as f64 + voy as f64;
    let sel_r = sel_l + width as f64;
    let sel_b = sel_t + height as f64;
    let overlaps = |ax: f64, ay: f64| ax < sel_r && ax + ww_phys > sel_l && ay < sel_b && ay + wh_phys > sel_t;
    if overlaps(cx_phys, cy_phys) {
        let gap = 12.0;
        let prim_l = primary.x as f64;
        let prim_t = primary.y as f64;
        let prim_r = prim_l + primary.width as f64;
        let prim_b = prim_t + primary.height as f64;
        let candidates: [(f64, f64); 4] = [
            (cx_phys, sel_t - wh_phys - gap),      // 选区上方
            (cx_phys, sel_b + gap),                // 选区下方
            (sel_l - ww_phys - gap, sel_t),        // 选区左侧
            (sel_r + gap, sel_t),                  // 选区右侧
        ];
        let mut chosen = None;
        for (ax, ay) in candidates {
            if ax >= prim_l && ax + ww_phys <= prim_r && ay >= prim_t && ay + wh_phys <= prim_b && !overlaps(ax, ay) {
                chosen = Some((ax, ay));
                break;
            }
        }
        if let Some((ax, ay)) = chosen {
            cx_phys = ax;
            cy_phys = ay;
        }
    }

    // 关闭旧的工具栏窗口（hide+close+DWM，避免旧面板被截进新捕获帧）并登记新窗口
    let old_toolbar = state.scroll_toolbar_label.lock().unwrap().replace(label.clone());
    if let Some(old) = old_toolbar {
        close_window_gracefully(&app, &old);
    }
    *state.pending_scroll_region.lock().unwrap() = Some(CaptureRegion { x, y, width, height });

    let win = match WebviewWindowBuilder::new(&app, &label, WebviewUrl::App("scroll_toolbar.html".into()))
        .title("滚动捕获")
        .inner_size(ww, wh)
        .position(cx_phys / sf, cy_phys / sf)
        .decorations(false)
        .shadow(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .resizable(false)
        .transparent(true)
        // 不抢焦点：手动滚动模式下，用户需要先把焦点给到目标滚动窗口
        .focused(false)
        .visible(false)
        .build()
    {
        Ok(w) => w,
        Err(e) => {
            release_scroll_toolbar_reservation(&app, &label);
            // 工具栏创建失败：同步关闭已创建的选区边框浮层（不依赖前端事件，避免新窗口未注册监听丢事件）；
            // 仅当流程仍属自己时才关闭，避免误关新流程的窗口
            if state.flow_gen.load(Ordering::SeqCst) == my_flow {
                close_scroll_frame_window(&app);
            }
            return Err(format!("创建工具栏窗口失败: {}", e));
        }
    };
    settle_physical_position(&win, cx_phys.round() as i32, cy_phys.round() as i32);
    // 建窗/校正期间若已被新的截图流程取代（新流程 cleanup 可能来不及关闭尚未 attach 的窗）：
    // 自行关闭并回滚，不 show。
    if state.flow_gen.load(Ordering::SeqCst) != my_flow {
        let _ = win.close();
        release_scroll_toolbar_reservation(&app, &label);
        return Err("流程已过期".to_string());
    }
    let _ = win.show();

    Ok(())
}

/// 工具栏窗口挂载后读取待捕获的选区（幂等，不 take）
#[tauri::command]
pub async fn get_scroll_region(
    state: State<'_, CaptureState>,
) -> Result<Option<CaptureRegion>, String> {
    Ok(state.pending_scroll_region.lock().unwrap().clone())
}

/// 打开滚动截图区域边框浮层：全屏透明、点击穿透，只画选区边框，方便用户边滚边看选区
/// `flow_token`: 滚动选区确认时 overlay 的流程代次；若已被新的截图流程取代则拒绝。
#[tauri::command]
pub async fn open_scroll_region_frame(
    app: tauri::AppHandle,
    x: i32, y: i32, width: u32, height: u32,
    flow_token: Option<u64>,
) -> Result<(), String> {
    use tauri::{Manager, WebviewUrl, WebviewWindowBuilder};

    let state = app.state::<CaptureState>();
    let my_flow = {
        let cur = state.flow_gen.load(Ordering::SeqCst);
        if let Some(t) = flow_token {
            if t != cur {
                return Err("流程已过期".to_string());
            }
        }
        cur
    };

    // 虚拟桌面物理包围盒
    let monitors = screen::list_monitors()?;
    if monitors.is_empty() {
        return Err("未检测到显示器".to_string());
    }
    let (min_x, min_y, max_x, max_y) = monitors.iter().fold(
        (i32::MAX, i32::MAX, i32::MIN, i32::MIN),
        |(mnx, mny, mxx, mxy), m| {
            (
                mnx.min(m.x),
                mny.min(m.y),
                mxx.max(m.x + m.width as i32),
                mxy.max(m.y + m.height as i32),
            )
        },
    );
    let vw = (max_x - min_x) as u32;
    let vh = (max_y - min_y) as u32;

    // 滚动模式不会调用 capture_region，释放选区底图（整幅桌面的 RGBA，~25MB）
    *state.pending_overlay_base.lock().unwrap() = None;
    *state.pending_overlay.lock().unwrap() = None;

    let label = format!("scroll_frame_{}", uuid::Uuid::new_v4());
    let old_frame = state.scroll_frame_label.lock().unwrap().replace(label.clone());
    if let Some(old) = old_frame {
        close_window_gracefully(&app, &old);
    }
    *state.pending_scroll_frame.lock().unwrap() = Some(ScrollFramePayload {
        x, y, width, height,
        desktop_width: vw,
        desktop_height: vh,
    });

    let win = match WebviewWindowBuilder::new(&app, &label, WebviewUrl::App("scroll_frame.html".into()))
        .title("")
        .inner_size(vw as f64, vh as f64)
        .position(min_x as f64, min_y as f64)
        .decorations(false)
        .shadow(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .resizable(false)
        .transparent(true)
        // 不抢焦点：选区边框是全屏点击穿透浮层，键盘焦点应留在用户要滚动的目标窗口
        .focused(false)
        .visible(false)
        .build()
    {
        Ok(w) => w,
        Err(e) => {
            release_scroll_frame_reservation(&app, &label);
            return Err(format!("创建选区边框窗口失败: {}", e));
        }
    };

    // 精确覆盖虚拟桌面（先移位置后校尺寸；几何一致时不做任何操作）
    settle_physical_geometry(&win, min_x, min_y, vw, vh);
    // 建窗/校正期间若已被新流程取代：自行关闭并回滚，不 show
    if state.flow_gen.load(Ordering::SeqCst) != my_flow {
        let _ = win.close();
        release_scroll_frame_reservation(&app, &label);
        return Err("流程已过期".to_string());
    }
    // 点击穿透：让用户能直接滚动下层窗口
    let _ = win.set_ignore_cursor_events(true);
    let _ = win.show();

    Ok(())
}

/// 边框浮层窗口挂载后读取待绘制的选区（幂等，不 take）
#[tauri::command]
pub async fn get_scroll_frame(
    state: State<'_, CaptureState>,
) -> Result<Option<ScrollFramePayload>, String> {
    Ok(state.pending_scroll_frame.lock().unwrap().clone())
}
