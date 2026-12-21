/// 滚动截图命令层
use super::controller::{self, ScrollMode, ScrollRun};
use super::ScrollCaptureConfig;
use tauri::State;
use tauri::Emitter;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// 当前/最近一次滚动捕获的运行信息
struct RunMeta {
    cancel: Arc<AtomicBool>,
    /// 发起本次捕获的工具栏窗口 label（用于 stop / 窗口销毁时只操作自己的运行）
    owner: Option<String>,
}

pub struct ScrollCaptureState {
    /// 当前是否有捕获在运行（供状态查询；每个运行由 cancel 令牌独立控制）
    pub active: Arc<AtomicBool>,
    /// 每次启动/作废捕获时递增；旧线程据此判断自己是否已过时，
    /// 避免"取消旧捕获 + 启动新捕获"时旧线程残留事件/状态干扰。
    pub gen: Arc<AtomicU64>,
    /// 当前运行的取消令牌与发起窗口（gen 递增与令牌替换在同一把锁内原子完成）
    run: Arc<Mutex<Option<RunMeta>>>,
    /// 最近一次自动模式运行的 gen（0 = 尚无）；供 controller 判断光标是否被新自动 run 接管
    pub auto_owner: Arc<AtomicU64>,
    /// 最近一次发起捕获的工具栏窗口 label（用于区分"工具栏从未启动过捕获"与"正常结束"）
    last_owner: Mutex<Option<String>>,
    pub config: Mutex<ScrollCaptureConfig>,
}

impl ScrollCaptureState {
    pub fn new() -> Self {
        Self {
            active: Arc::new(AtomicBool::new(false)),
            gen: Arc::new(AtomicU64::new(0)),
            run: Arc::new(Mutex::new(None)),
            auto_owner: Arc::new(AtomicU64::new(0)),
            last_owner: Mutex::new(None),
            config: Mutex::new(ScrollCaptureConfig::default()),
        }
    }

    /// 静默作废由 `owner` 发起的运行（递增 gen、清 run、置取消令牌，但不发任何终态事件）。
    /// 用于"手动→自动"完成边界上撤销刚启动的 auto run；返回是否真的作废了运行。
    pub fn discard_if_owner(&self, owner: &str) -> bool {
        let mut guard = self.run.lock().unwrap();
        let is_owner = guard
            .as_ref()
            .map(|r| r.owner.as_deref() == Some(owner))
            .unwrap_or(false);
        if !is_owner {
            return false;
        }
        self.gen.fetch_add(1, Ordering::SeqCst);
        self.active.store(false, Ordering::SeqCst);
        if let Some(old) = guard.take() {
            old.cancel.store(true, Ordering::SeqCst);
        }
        true
    }

    /// 该工具栏窗口是否曾成功发起过捕获
    pub fn was_started_by(&self, owner: &str) -> bool {
        self.last_owner.lock().unwrap().as_deref() == Some(owner)
    }

    /// 作废当前捕获（新截图流程取代旧滚动时调用）：
    /// 递增 gen 使旧线程在不写结果、不发任何事件的情况下退出（不会干扰新流程）。
    pub fn supersede_current(&self) {
        let mut guard = self.run.lock().unwrap();
        self.gen.fetch_add(1, Ordering::SeqCst);
        self.active.store(false, Ordering::SeqCst);
        if let Some(old) = guard.take() {
            old.cancel.store(true, Ordering::SeqCst);
        }
    }

    /// 仅当当前捕获由 `owner` 窗口发起时才取消（旧工具栏销毁时避免误伤新运行）。
    /// 返回是否真的向一个匹配的运行发出了取消信号。
    pub fn cancel_if_owner(&self, owner: &str) -> bool {
        let guard = self.run.lock().unwrap();
        if let Some(r) = guard.as_ref() {
            if r.owner.as_deref() == Some(owner) {
                r.cancel.store(true, Ordering::SeqCst);
                return true;
            }
        }
        false
    }
}

/// 启动滚动长截图（非阻塞）。
/// 若已有捕获在跑，会先取消旧的再启动新的（自愈"滚动截图已在运行中"）。
#[tauri::command]
pub async fn start_scroll_capture(
    app: tauri::AppHandle,
    state: State<'_, ScrollCaptureState>,
    window: tauri::WebviewWindow,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    mode: Option<String>,
) -> Result<(), String> {
    use tauri::Manager;
    let owner = window.label().to_string();
    if app.get_webview_window(&owner).is_none() {
        return Err("发起捕获的工具栏窗口已关闭".to_string());
    }

    let cancel_flag = Arc::new(AtomicBool::new(false));
    let scroll_mode = match mode.as_deref() {
        Some("auto") => ScrollMode::Auto,
        _ => ScrollMode::Manual,
    };

    // gen 递增与取消令牌替换必须原子完成：否则并发 start 时较旧调用可能后装入令牌并
    // 取消较新运行（新运行一启动就发现令牌已置位）。锁内同时替换 → 总是最新 gen 的令牌生效。
    let my_gen = {
        let mut guard = state.run.lock().unwrap();
        let gen = state.gen.fetch_add(1, Ordering::SeqCst) + 1;
        *state.last_owner.lock().unwrap() = Some(owner.clone());
        if scroll_mode == ScrollMode::Auto {
            // 新自动 run 接管用户光标（旧 auto run 退出时据此跳过光标恢复）
            state.auto_owner.store(gen, Ordering::SeqCst);
        }
        if let Some(old) = guard.replace(RunMeta {
            cancel: cancel_flag.clone(),
            owner: Some(owner),
        }) {
            old.cancel.store(true, Ordering::SeqCst);
        }
        gen
    };

    let config = state.config.lock().unwrap().clone();
    state.active.store(true, Ordering::SeqCst);

    let region = crate::capture::CaptureRegion { x, y, width, height };
    let active_flag = state.active.clone();
    let gen_flag = state.gen.clone();
    let run_meta = state.run.clone();
    let auto_owner_flag = state.auto_owner.clone();

    std::thread::spawn(move || {
        let run = ScrollRun {
            app: &app,
            cancel: &cancel_flag,
            gen: &gen_flag,
            auto_owner: &auto_owner_flag,
            run_id: my_gen,
        };
        let result = controller::run_scroll_capture(&config, &region, &run, scroll_mode);

        // 持锁完成"仍是当前运行"的判定 + 清空运行 + 发出终态事件：
        // 与 start/supersede 的 gen 递增互斥，避免判定通过后被新任务取代仍发出旧结果。
        let mut guard = run_meta.lock().unwrap();
        if gen_flag.load(Ordering::SeqCst) == my_gen {
            active_flag.store(false, Ordering::SeqCst);
            *guard = None;
            match result {
                Ok(path) => {
                    log::info!("滚动截图完成: {}", path);
                    // 自动复制到剪贴板（后台线程）
                    let copy_path = path.clone();
                    std::thread::spawn(move || {
                        if let Err(e) = crate::system::clipboard::copy_image_to_clipboard(std::path::Path::new(&copy_path)) {
                            log::warn!("自动复制到剪贴板失败: {}", e);
                        }
                    });
                    let _ = app.emit("scroll:complete", serde_json::json!({"path": path}));
                }
                Err(e) => {
                    log::error!("滚动截图失败: {}", e);
                    let _ = app.emit("scroll:error", serde_json::json!({"message": e}));
                }
            }
        }
    });

    Ok(())
}

/// 静默作废调用方工具栏发起的当前滚动捕获（不写结果、不发终态事件）。
/// 用于"手动→自动"完成边界撤销刚启动的新 run，避免用户主动停止语义造成多余错误/预览。
#[tauri::command]
pub async fn discard_scroll_capture(
    state: State<'_, ScrollCaptureState>,
    window: tauri::WebviewWindow,
) -> Result<bool, String> {
    let caller = window.label().to_string();
    let discarded = state.discard_if_owner(&caller);
    if discarded {
        log::info!("滚动截图运行被静默作废 ({})", caller);
    }
    Ok(discarded)
}

/// 请求停止正在进行的滚动截图（线程会以当前已拼接的内容收尾）。
/// 只接受发起该次捕获的工具栏窗口的停止请求，旧窗口的延迟清理不会误停新捕获。
#[tauri::command]
pub async fn stop_scroll_capture(
    state: State<'_, ScrollCaptureState>,
    window: tauri::WebviewWindow,
) -> Result<(), String> {
    let caller = window.label().to_string();
    let cancel = {
        let guard = state.run.lock().unwrap();
        match guard.as_ref() {
            Some(r) if r.owner.as_deref() == Some(caller.as_str()) || r.owner.is_none() => {
                Some(r.cancel.clone())
            }
            _ => None,
        }
    };
    match cancel {
        Some(c) => {
            c.store(true, Ordering::SeqCst);
            log::info!("滚动截图已请求停止 ({})", caller);
        }
        None => {
            log::info!("忽略过期停止请求 ({} 不是当前捕获的发起窗口)", caller);
        }
    }
    Ok(())
}
