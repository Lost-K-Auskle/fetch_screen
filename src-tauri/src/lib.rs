pub mod capture;
pub mod scrollshot;
pub mod system;

use tauri::{Emitter, Manager};

/// 应用入口 - 注册所有 Tauri 命令和插件
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    env_logger::init();

    tauri::Builder::default()
        .manage(capture::commands::CaptureState::new())
        .manage(scrollshot::commands::ScrollCaptureState::new())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::Destroyed = event {
                let label = window.label().to_string();
                let app = window.app_handle();
                let state = window.state::<capture::commands::CaptureState>();

                if label.starts_with("preview_") {
                    // 预览窗关闭：清理 payload / 穿透状态 / 该窗专属把手，并在当前窗消失时回退活动窗
                    state.pending_previews.lock().unwrap().remove(&label);
                    state.pin_passthrough.lock().unwrap().remove(&label);
                    let old_handle = state.pin_handles.lock().unwrap().remove(&label);
                    if let Some(h) = old_handle {
                        if let Some(hw) = app.get_webview_window(&h) {
                            let _ = hw.close();
                        }
                    }
                    let is_current = {
                        state.current_pin_label.lock().unwrap().as_deref() == Some(label.as_str())
                    };
                    if is_current {
                        let next = { state.pending_previews.lock().unwrap().keys().next().cloned() };
                        *state.current_pin_label.lock().unwrap() = next;
                    }
                } else if label.starts_with("pinhandle_") {
                    // 把手窗口被异常关闭（正常关闭路径会先从映射移除）：恢复其所属预览窗的交互态
                    let owner = {
                        let mut handles = state.pin_handles.lock().unwrap();
                        let owner = handles.iter().find_map(|(p, h)| (h == &label).then(|| p.clone()));
                        if let Some(ref p) = owner {
                            handles.remove(p);
                        }
                        owner
                    };
                    if let Some(owner) = owner {
                        state.pin_passthrough.lock().unwrap().insert(owner.clone(), false);
                        if let Some(preview) = app.get_webview_window(&owner) {
                            let _ = preview.set_ignore_cursor_events(false);
                            let _ = preview.emit(
                                "pin:passthrough",
                                serde_json::json!({ "label": owner, "enabled": false }),
                            );
                        }
                    }
                } else if label.starts_with("overlay_") {
                    // 选区覆盖层关闭：释放占用与暂存；若未确认交接（Alt+F4/渲染崩溃等异常关闭），
                    // 恢复主窗口并通知前端重置状态，避免主窗口永久隐藏 + WDA_EXCLUDEFROMCAPTURE 残留。
                    let is_active = {
                        state.active_overlay_label.lock().unwrap().as_deref() == Some(label.as_str())
                    };
                    if is_active {
                        *state.active_overlay_label.lock().unwrap() = None;
                        *state.active_overlay_flow.lock().unwrap() = None;
                        let handoff = {
                            let mut h = state.overlay_handoff.lock().unwrap();
                            let v = *h;
                            *h = false;
                            v
                        };
                        *state.pending_overlay.lock().unwrap() = None;
                        *state.pending_overlay_base.lock().unwrap() = None;
                        if !handoff {
                            log::warn!("选区覆盖层异常关闭，恢复主窗口");
                            capture::commands::show_main_window(app);
                            let _ = app.emit("region:cancelled", ());
                        }
                    }
                } else if label.starts_with("scroll_frame_") {
                    let is_current = {
                        state.scroll_frame_label.lock().unwrap().as_deref() == Some(label.as_str())
                    };
                    if is_current {
                        *state.scroll_frame_label.lock().unwrap() = None;
                        *state.pending_scroll_frame.lock().unwrap() = None;
                    }
                } else if label.starts_with("scroll_toolbar_") {
                    let is_current = {
                        state.scroll_toolbar_label.lock().unwrap().as_deref() == Some(label.as_str())
                    };
                    if is_current {
                        *state.scroll_toolbar_label.lock().unwrap() = None;
                    }
                    // 工具栏被关闭/销毁（如 Alt+F4）时结束由它发起的滚动捕获；
                    // cancel_if_owner 保证不会误伤新工具栏发起的运行。
                    let scroll_state = window.state::<scrollshot::commands::ScrollCaptureState>();
                    let started = scroll_state.was_started_by(&label);
                    let canceled = scroll_state.cancel_if_owner(&label);
                    if is_current && !canceled && !started {
                        // 工具栏在发起捕获前就被销毁：不会有运行发终态事件，直接兜底收尾
                        capture::commands::close_scroll_frame_window(app);
                        capture::commands::show_main_window(app);
                        let _ = app.emit(
                            "scroll:error",
                            serde_json::json!({"message": "滚动截图已取消"}),
                        );
                    }
                }
            }
        })
        .setup(|app| {
            log::info!("Fetch Screen 启动成功");

            // 初始化系统托盘
            system::tray::create_tray(app.handle())?;

            // 注册全局快捷键
            system::hotkey::register_global_hotkeys(app.handle())?;

            // 同步缓存目录（config.json 已存在时 load_config 不会触发 save_config，
            // 需显式读取配置并设置，保证 save_to_cache 使用用户自定义目录）
            if let Some(cfg) = system::config::load_config(app.handle()) {
                crate::capture::set_cache_dir(std::path::PathBuf::from(&cfg.cache_dir));
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            capture::commands::capture_fullscreen,
            capture::commands::capture_region,
            capture::commands::capture_window,
            capture::commands::capture_monitors,
            capture::commands::open_region_overlay,
            capture::commands::get_overlay_payload,
            capture::commands::hide_main_window,
            capture::commands::restore_main_window,
            capture::commands::clear_overlay_state,
            capture::commands::complete_overlay,
            capture::commands::open_cache_dir,
            capture::commands::set_pin_passthrough,
            capture::commands::show_preview,
            capture::commands::get_preview_payload,
            capture::commands::delete_image,
            capture::commands::open_scroll_toolbar,
            capture::commands::get_scroll_region,
            capture::commands::open_scroll_region_frame,
            capture::commands::get_scroll_frame,
            scrollshot::commands::start_scroll_capture,
            scrollshot::commands::stop_scroll_capture,
            scrollshot::commands::discard_scroll_capture,
            system::commands::get_config,
            system::commands::save_config,
            system::commands::update_hotkeys,
            system::commands::set_hotkeys_enabled,
            system::commands::copy_to_clipboard,
            system::commands::save_to_file,
        ])
        .run(tauri::generate_context!())
        .expect("启动 Fetch Screen 失败");
}
