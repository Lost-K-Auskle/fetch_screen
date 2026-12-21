use super::AppConfig;
use super::config;
use super::clipboard;
use super::hotkey;
use tauri_plugin_global_shortcut::GlobalShortcutExt;

#[tauri::command]
pub async fn get_config(app: tauri::AppHandle) -> Result<AppConfig, String> {
    // 与启动时一致：解析失败回退默认配置（不回写），避免损坏的 config.json 锁死设置界面
    Ok(config::load_config(&app).unwrap_or_default())
}

#[tauri::command]
pub async fn save_config(config: AppConfig) -> Result<(), String> {
    config::save_config(&config)
}

#[tauri::command]
pub async fn copy_to_clipboard(image_path: String) -> Result<(), String> {
    let path = std::path::Path::new(&image_path);
    clipboard::copy_image_to_clipboard(path)
}

#[tauri::command]
pub async fn save_to_file(
    app: tauri::AppHandle,
    image_path: String,
    dest_path: Option<String>,
    format: Option<String>,
) -> Result<String, String> {
    let src = std::path::Path::new(&image_path);
    let img = image::open(src)
        .map_err(|e| format!("加载图片失败: {}", e))?;

    // 读取用户配置（保存目录/默认格式），而不是固定用默认值
    let cfg = config::load_config(&app).unwrap_or_default();

    // 归一化输出格式：显式参数 > 目标路径扩展名（仅受支持的 png/jpg/jpeg/webp）> 配置默认格式
    let explicit_format = format.is_some();
    let inferred_ext = dest_path
        .as_ref()
        .map(std::path::Path::new)
        .and_then(|p| p.extension())
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    let inferred_supported = matches!(
        inferred_ext.as_deref(),
        Some("jpg") | Some("jpeg") | Some("webp") | Some("png")
    );
    let requested = format
        .as_ref()
        .map(|f| f.to_ascii_lowercase())
        .or_else(|| if inferred_supported { inferred_ext.clone() } else { None })
        .unwrap_or_else(|| cfg.save.format.to_ascii_lowercase());
    let ext = match requested.as_str() {
        "jpg" | "jpeg" => "jpg",
        "webp" => "webp",
        _ => "png",
    };

    let dest = match dest_path {
        Some(p) => {
            let pb = std::path::PathBuf::from(p);
            // 无显式 format 且扩展名受支持 → 保留原路径；否则（无扩展名/未知扩展名/显式 format）统一改扩展名
            if !explicit_format && inferred_supported {
                pb
            } else {
                pb.with_extension(ext)
            }
        }
        None => {
            let now = chrono::Local::now();
            // 精确到毫秒 + 短随机后缀：避免同一秒内连续截图互相覆盖或并发写坏
            let uid = uuid::Uuid::new_v4().simple().to_string();
            let filename = format!(
                "screenshot_{}_{}.{}",
                now.format("%Y%m%d_%H%M%S_%3f"),
                &uid[..6],
                ext
            );
            std::path::PathBuf::from(&cfg.save.path).join(filename)
        }
    };

    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("创建目录失败: {}", e))?;
    }

    // image::save 依据扩展名（png / jpg / webp）选择编码器
    img.save(&dest)
        .map_err(|e| format!("保存失败: {}", e))?;

    Ok(dest.to_string_lossy().to_string())
}

/// 保存配置并重新注册全局快捷键（设置页保存时调用）
#[tauri::command]
pub async fn update_hotkeys(app: tauri::AppHandle, config: AppConfig) -> Result<(), String> {
    config::save_config(&config)?;
    let _ = app.global_shortcut().unregister_all();
    hotkey::register_global_hotkeys(&app)?;
    log::info!("快捷键已更新并重新注册");
    Ok(())
}

/// 临时启用/禁用全局快捷键（设置页录制快捷键时禁用，避免触发当前热键）
#[tauri::command]
pub async fn set_hotkeys_enabled(app: tauri::AppHandle, enabled: bool) -> Result<(), String> {
    let _ = app.global_shortcut().unregister_all();
    if enabled {
        hotkey::register_global_hotkeys(&app)?;
    }
    log::info!("全局快捷键 {} 状态", if enabled { "启用" } else { "禁用" });
    Ok(())
}
