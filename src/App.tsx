import { useState, useEffect, useCallback, useRef } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { listen, emit } from '@tauri-apps/api/event';
import { getCurrentWindow } from '@tauri-apps/api/window';
import { useScreenshotStore } from './stores/screenshotStore';
import SettingsModal, { AppConfig } from './components/SettingsModal';

type OverlayIntent = 'region' | 'scroll';

interface RegionCompletePayload {
  path: string;
  x: number;
  y: number;
  width: number;
  height: number;
  intent?: OverlayIntent;
  /** 后端流程代次（complete_overlay 随事件下发）；供滚动选区确认后的后续步骤校验是否被新流程取代 */
  flow_token?: number | null;
}

// —— 简约主题：单一中性色板 + 一个克制的主色，hover 才点亮 ——
const palette = {
  bg: '#0f1116',
  surface: '#171a21',
  surfaceHover: '#1b1f28',
  border: '#252a34',
  accent: '#4f7cff',
  text: '#e8eaf0',
  textDim: '#9aa1ad',
  textFaint: '#6b7280',
};

const css = `
  .fs-btn {
    display: flex; align-items: center; justify-content: space-between;
    width: 100%; padding: 13px 16px;
    background: ${palette.surface}; border: 1px solid ${palette.border}; border-radius: 10px;
    color: ${palette.text}; cursor: pointer; font-size: 14px;
    transition: border-color .15s ease, background .15s ease;
  }
  .fs-btn:hover { border-color: ${palette.accent}; background: ${palette.surfaceHover}; }
  .fs-btn:active { background: #12151c; }
  .fs-ghost {
    background: transparent; border: none; color: ${palette.textDim};
    font-size: 13px; cursor: pointer; padding: 6px 12px; border-radius: 7px;
    transition: color .15s ease, background .15s ease;
  }
  .fs-ghost:hover { color: ${palette.text}; background: ${palette.surface}; }
`;

function App() {
  const store = useScreenshotStore();
  const [error, setError] = useState<string | null>(null);
  const [success, setSuccess] = useState<string | null>(null);
  const [appConfig, setAppConfig] = useState<AppConfig | null>(null);
  const [settingsOpen, setSettingsOpen] = useState(false);
  // 标记 overlay 的用途：普通区域截图 / 滚动截图选区
  const overlayIntent = useRef<OverlayIntent>('region');

  // 成功提示自动消失
  useEffect(() => {
    if (!success) return;
    const t = setTimeout(() => setSuccess(null), 4000);
    return () => clearTimeout(t);
  }, [success]);

  // 加载配置（按钮快捷键提示用）
  useEffect(() => {
    invoke('get_config')
      .then((c) => setAppConfig(c as AppConfig))
      .catch(console.error);
  }, []);

  // 监听全局热键事件
  useEffect(() => {
    let cancelled = false;
    const unlisteners: Array<() => void> = [];

    const add = (event: string, handler: (event: any) => void) => {
      listen(event, handler).then((un) => {
        if (cancelled) un();
        else unlisteners.push(un);
      });
    };

    add('hotkey:screenshot_region', () => {
      overlayIntent.current = 'region';
      startRegionCapture();
    });
    add('hotkey:screenshot_full', () => startFullCapture());
    add('hotkey:scroll_capture', () => {
      overlayIntent.current = 'scroll';
      startRegionCapture(); // 先框选区域
    });
    add('tray:screenshot', () => {
      overlayIntent.current = 'region';
      startRegionCapture();
    });

    // 全屏选区覆盖层的结果（按事件自带的 intent 分流，不用可能被其它事件改写的共享 ref）
    add('region:complete', (event) => {
      const payload = event.payload as RegionCompletePayload;
      const intent = payload.intent ?? overlayIntent.current;
      if (intent === 'scroll') {
        handleScrollRegionConfirmed(payload);
      } else {
        handleRegionComplete(payload.path);
      }
      overlayIntent.current = 'region'; // 重置
    });
    add('region:cancelled', () => {
      overlayIntent.current = 'region';
      invoke('clear_overlay_state').catch(() => {});
      invoke('restore_main_window').catch(() => getCurrentWindow().show().catch(() => {}));
    });

    // 滚动截图完成 → 显示预览（直接监听后端 scroll:complete，不依赖工具栏转发，
    // 这样工具栏被 Alt+F4 关闭时结果也不会丢、主窗口也能恢复）
    add('scroll:complete', (event) => {
      const { path } = event.payload as { path: string };
      invoke('restore_main_window').catch(() => getCurrentWindow().show().catch(() => {}));
      invoke('show_preview', { imagePath: path }).catch((err) => {
        console.error('显示预览失败:', err);
        setError(`显示预览失败: ${err}`);
      });
      setSuccess('滚动长截图完成');
      // 保存到图片目录（剪贴板已由后端自动复制）
      invoke('save_to_file', { imagePath: path, destPath: null, format: null }).catch(() => {});
    });

    // 滚动截图失败（后端 scroll:error，或工具栏启动失败时前端转发的错误）
    add('scroll:error', (event) => {
      const msg = (event.payload as { message?: string } | undefined)?.message ?? '未知错误';
      invoke('restore_main_window').catch(() => getCurrentWindow().show().catch(() => {}));
      setSuccess(null);
      setError(`滚动截图失败: ${msg}`);
    });

    return () => {
      cancelled = true;
      unlisteners.forEach((fn) => fn());
    };
  }, []);

  // 开始区域截图：打开全屏选区覆盖层（intent 告诉覆盖层确认后是裁剪还是仅取选区坐标）
  const startRegionCapture = useCallback(async () => {
    try {
      // 返回 false 表示已有选区覆盖层，请求被忽略（不会产生新流程）
      await invoke<boolean>('open_region_overlay', { intent: overlayIntent.current });
      setError(null);
    } catch (err) {
      console.error('打开选区覆盖层失败:', err);
      setError(`打开选区覆盖层失败: ${err}`);
    }
  }, []);

  // 开始全屏截图 (直接保存)
  const startFullCapture = useCallback(async () => {
    try {
      const path = await invoke<string>('capture_fullscreen');
      store.setLastScreenshotPath(path);
      setError(null);
      setSuccess('已截图，请操作浮窗');
      invoke('show_preview', { imagePath: path }).catch((err) => {
        console.error('显示预览失败:', err);
        setError(`显示预览失败: ${err}`);
      });
      // 剪贴板已由后端自动复制
      invoke('save_to_file', { imagePath: path, destPath: null, format: null })
        .catch((err) => { console.error('保存失败:', err); setError(`保存失败: ${err}`); });
    } catch (err) {
      console.error('全屏截图失败:', err);
      setError(`全屏截图失败: ${err}`);
    }
  }, [store]);

  // 区域截图完成（来自全屏选区覆盖层）
  const handleRegionComplete = useCallback(async (regionPath: string) => {
    if (!regionPath) {
      setError('区域截图失败：未生成图片');
      invoke('restore_main_window').catch(() => getCurrentWindow().show().catch(() => {}));
      return;
    }
    store.setLastScreenshotPath(regionPath);
    setError(null);
    setSuccess('区域截图完成');
    invoke('show_preview', { imagePath: regionPath }).catch((err) => {
      console.error('显示预览失败:', err);
      setError(`显示预览失败: ${err}`);
    });
    // 剪贴板已由后端自动复制
    invoke('save_to_file', { imagePath: regionPath, destPath: null, format: null })
      .catch((err) => { console.error('保存失败:', err); setError(`保存失败: ${err}`); });
    // 恢复主窗口并清除 WDA_EXCLUDEFROMCAPTURE（后端统一处理，避免残留截屏排除属性）
    invoke('restore_main_window').catch(() => getCurrentWindow().show().catch(() => {}));
  }, [store]);

  // 滚动截图选区确认 → 隐藏主窗口 → 开进度窗口 → 启动后端捕获
  // 后端用 flow token 校验所有权：若期间有被接受的新截图流程（区域/全屏）启动，后续命令返回
  // “流程已过期”，旧续体静默退出，不会叠到新流程上；被忽略的重复请求不会递增代次。
  const handleScrollRegionConfirmed = useCallback(async (payload: RegionCompletePayload) => {
    setError(null);
    const flowToken = payload.flow_token ?? null;
    // 滚动模式不裁剪：释放选区覆盖层的整幅底图内存
    invoke('clear_overlay_state').catch(() => {});
    // 隐藏主窗口（避免出现在后续截帧中）；后端按配置 hide_ui_on_capture 决定是否隐藏
    try {
      await invoke<boolean>('hide_main_window');
    } catch {
      try { await getCurrentWindow().hide(); } catch { /* ignore */ }
    }

    // 打开选区边框浮层（点击穿透，边滚边看选区）
    try {
      await invoke('open_scroll_region_frame', {
        x: payload.x,
        y: payload.y,
        width: payload.width,
        height: payload.height,
        flowToken,
      });
    } catch (err) {
      console.error('打开选区边框失败:', err);
      if (String(err).includes('流程已过期')) return; // 已被新截图流程取代，静默退出
    }

    // 打开进度浮层
    try {
      await invoke('open_scroll_toolbar', {
        x: payload.x,
        y: payload.y,
        width: payload.width,
        height: payload.height,
        flowToken,
      });
    } catch (err) {
      console.error('打开进度窗口失败:', err);
      if (String(err).includes('流程已过期')) return; // 已被新截图流程取代，静默退出
      const msg = `打开进度窗口失败: ${err}`;
      // 通过 scroll:error 关闭已打开的选区边框浮层；同时直接更新状态，不依赖事件回环
      emit('scroll:error', { message: msg }).catch(() => {});
      setSuccess(null);
      setError(`滚动截图失败: ${msg}`);
      invoke('restore_main_window').catch(() => getCurrentWindow().show().catch(() => {}));
    }
  }, []);

  const openCache = () => invoke('open_cache_dir').catch((err) => setError(`打开缓存目录失败: ${err}`));

  return (
    <>
      <style>{css}</style>
      <div style={{
        height: '100vh', display: 'flex', flexDirection: 'column',
        background: palette.bg, color: palette.text,
        fontFamily: "system-ui, -apple-system, 'Segoe UI', sans-serif",
      }}>
        {/* 顶栏：应用名 + 功能按钮 */}
        <header style={{
          display: 'flex', alignItems: 'center', justifyContent: 'space-between',
          padding: '14px 18px', borderBottom: `1px solid ${palette.border}`,
        }}>
          <div style={{ fontSize: 15, fontWeight: 600, letterSpacing: '0.02em', color: palette.text }}>
            Fetch Screen
          </div>
          <div style={{ display: 'flex', gap: 4 }}>
            <button className="fs-ghost" onClick={openCache} title="打开截图缓存目录">缓存目录</button>
            <button className="fs-ghost" onClick={() => setSettingsOpen(true)} title="设置">设置</button>
          </div>
        </header>

        {/* 主体：标题 + 动作 */}
        <main style={{
          flex: 1, display: 'flex', flexDirection: 'column',
          alignItems: 'center', justifyContent: 'center', padding: '24px',
        }}>
          <div style={{ fontSize: 26, fontWeight: 600, marginBottom: 6, color: palette.text }}>截取屏幕</div>
          <div style={{ fontSize: 13, color: palette.textFaint, marginBottom: 30 }}>区域截图 · 全屏截图 · 滚动长截图</div>

          <div style={{ display: 'flex', flexDirection: 'column', gap: 10, width: '100%', maxWidth: 340 }}>
            <button className="fs-btn" onClick={() => { overlayIntent.current = 'region'; startRegionCapture(); }}>
              <span>区域截图</span>
              <span style={{ fontSize: 12, color: palette.textDim, fontFamily: 'ui-monospace, monospace' }}>
                {appConfig?.hotkeys.screenshot ?? 'Alt+Shift+A'}
              </span>
            </button>
            <button className="fs-btn" onClick={startFullCapture}>
              <span>全屏截图</span>
              <span style={{ fontSize: 12, color: palette.textDim, fontFamily: 'ui-monospace, monospace' }}>
                {appConfig?.hotkeys.screenshot_full ?? 'Ctrl+Alt+A'}
              </span>
            </button>
            <button className="fs-btn" onClick={() => { overlayIntent.current = 'scroll'; startRegionCapture(); }}>
              <span>滚动长截图</span>
              <span style={{ fontSize: 12, color: palette.textDim, fontFamily: 'ui-monospace, monospace' }}>
                {appConfig?.hotkeys.scrollshot ?? 'Ctrl+Shift+A'}
              </span>
            </button>
          </div>
        </main>

        {/* 底部状态栏 */}
        <footer style={{
          padding: '12px 18px', borderTop: `1px solid ${palette.border}`,
          fontSize: 12.5, textAlign: 'center', color: palette.textFaint,
          minHeight: 44, display: 'flex', alignItems: 'center', justifyContent: 'center',
        }}>
          {error ? <span style={{ color: '#f87171' }}>{error}</span>
            : success ? <span style={{ color: '#6ee7a0' }}>{success}</span>
            : <span>{store.lastScreenshotPath ? '最近截图已就绪' : '按热键或点击按钮开始截图'}</span>}
        </footer>

        {/* 设置弹窗 */}
        {settingsOpen && appConfig && (
          <SettingsModal
            config={appConfig}
            onSave={(c) => setAppConfig(c)}
            onClose={() => setSettingsOpen(false)}
          />
        )}
      </div>
    </>
  );
}

export default App;
