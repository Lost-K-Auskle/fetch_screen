use tauri::{AppHandle, Emitter};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};

/// Register all global hotkeys (non-fatal if any fail)
pub fn register_global_hotkeys(app: &AppHandle) -> Result<(), String> {
    let config = super::config::load_config(app).unwrap_or_default();

    // Register screenshot region hotkey
    match config.hotkeys.screenshot.parse::<Shortcut>() {
        Ok(shortcut) => {
            let event = "hotkey:screenshot_region".to_string();
            let name = config.hotkeys.screenshot.clone();
            match app.global_shortcut().on_shortcut(shortcut, move |app, _sc, evt| {
                // global-hotkey 在 Windows 上每次触发会连发 Pressed + Released 两个事件，
                // 只在按下时执行动作，避免重复触发。
                if evt.state != ShortcutState::Pressed {
                    return;
                }
                log::info!("区域截图热键触发");
                let _ = app.emit(event.as_str(), ());
            }) {
                Ok(_) => log::info!("已注册区域截图热键: {}", name),
                Err(e) => log::warn!("注册区域截图热键失败: {}", e),
            }
        }
        Err(e) => log::warn!("解析区域截图热键失败: {}", e),
    }

    // Register full screenshot hotkey
    match config.hotkeys.screenshot_full.parse::<Shortcut>() {
        Ok(shortcut) => {
            let event = "hotkey:screenshot_full".to_string();
            let name = config.hotkeys.screenshot_full.clone();
            match app.global_shortcut().on_shortcut(shortcut, move |app, _sc, evt| {
                if evt.state != ShortcutState::Pressed {
                    return;
                }
                log::info!("全屏截图热键触发");
                let _ = app.emit(event.as_str(), ());
            }) {
                Ok(_) => log::info!("已注册全屏截图热键: {}", name),
                Err(e) => log::warn!("注册全屏截图热键失败: {}", e),
            }
        }
        Err(e) => log::warn!("解析全屏截图热键失败: {}", e),
    }

    // Register scroll capture hotkey
    match config.hotkeys.scrollshot.parse::<Shortcut>() {
        Ok(shortcut) => {
            let event = "hotkey:scroll_capture".to_string();
            let name = config.hotkeys.scrollshot.clone();
            match app.global_shortcut().on_shortcut(shortcut, move |app, _sc, evt| {
                if evt.state != ShortcutState::Pressed {
                    return;
                }
                log::info!("滚动截图热键触发");
                let _ = app.emit(event.as_str(), ());
            }) {
                Ok(_) => log::info!("已注册滚动截图热键: {}", name),
                Err(e) => log::warn!("注册滚动截图热键失败: {}", e),
            }
        }
        Err(e) => log::warn!("解析滚动截图热键失败: {}", e),
    }

    // Register pin-last hotkey (toggle 贴图鼠标穿透)
    match config.hotkeys.pin_last.parse::<Shortcut>() {
        Ok(shortcut) => {
            let name = config.hotkeys.pin_last.clone();
            match app.global_shortcut().on_shortcut(shortcut, move |app, _sc, evt| {
                if evt.state != ShortcutState::Pressed {
                    return;
                }
                // 长按自动重复已由 global-hotkey 注册时的 MOD_NOREPEAT 屏蔽，这里不需要时间窗口去抖
                //（时间窗口会误吞用户快速连按的第二次切换）。
                log::info!("贴图穿透热键触发");
                // 热键回调运行在主线程（WM_HOTKEY 处理器内，插件还持有 shortcuts_ 锁）：
                // Tauri 文档明确 Windows 上在同步事件处理器里创建 WebviewWindow 会死锁（wry#583），
                // 所以放到独立线程执行（与按钮的 async 命令路径一致，开启穿透时会建把手窗口）。
                // toggle_pin_passthrough 内部持锁完成"读状态→取反→应用"，并发/连按不会丢切换。
                let app: tauri::AppHandle = app.clone();
                std::thread::spawn(move || {
                    match crate::capture::commands::toggle_pin_passthrough(&app, None) {
                        Ok(new) => log::info!("贴图穿透切换为: {}", new),
                        Err(e) => log::warn!("贴图穿透切换失败: {}", e),
                    }
                });
            }) {
                Ok(_) => log::info!("已注册贴图穿透热键: {}", name),
                Err(e) => log::warn!("注册贴图穿透热键失败: {}", e),
            }
        }
        Err(e) => log::warn!("解析贴图穿透热键失败: {}", e),
    }

    Ok(())
}
