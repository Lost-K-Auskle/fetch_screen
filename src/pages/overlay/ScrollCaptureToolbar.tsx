import { useState, useEffect, useRef } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { getCurrentWindow } from '@tauri-apps/api/window';
import { listen, emit } from '@tauri-apps/api/event';

interface ScrollProgress {
  frame_count: number;
  /** 首次有效匹配前方向未定，为 null（不臆测长度） */
  total_height: number | null;
  max_length: number;
  direction?: string | null;
}

const DIR_LABEL: Record<string, string> = {
  down: '向下',
  up: '向上',
  right: '向右',
  left: '向左',
};

interface CaptureRegion {
  x: number; y: number; width: number; height: number;
}

/**
 * 滚动截图浮动工具栏 — 底部居中大面板。
 * 默认手动模式：用户自己滚动页面，系统持续截帧拼接。
 * 支持切换到自动滚动模式。
 */
export default function ScrollCaptureToolbar() {
  const [progress, setProgress] = useState<ScrollProgress | null>(null);
  const [status, setStatus] = useState<'capturing' | 'stopping' | 'done' | 'error'>('capturing');
  const [errorMsg, setErrorMsg] = useState<string | null>(null);
  const [autoMode, setAutoMode] = useState(false);
  const [warning, setWarning] = useState<string | null>(null);
  // 已收到终态事件/已失败 → 忽略后续全局事件（旧工具栏不会响应新一次捕获）且卸载时不再 stop
  const finishedRef = useRef(false);

  // 挂载 → 读选区 → 启动手动捕获
  useEffect(() => {
    const fail = (msg: string) => {
      if (finishedRef.current) return;
      finishedRef.current = true;
      setErrorMsg(msg);
      setStatus('error');
      // 通知主窗口恢复显示并关闭选区边框浮层（主窗口在滚动流程开始时被隐藏）
      emit('scroll:error', { message: msg }).catch(() => {});
    };
    invoke<CaptureRegion | null>('get_scroll_region')
      .then((region) => {
        if (!region) { fail('没有待捕获的选区'); return; }
        invoke('start_scroll_capture', {
          x: region.x, y: region.y,
          width: region.width, height: region.height,
          mode: 'manual',
        }).catch((err: any) => fail(String(err)));
      })
      .catch((err) => fail(String(err)));

    return () => {
      if (!finishedRef.current) invoke('stop_scroll_capture').catch(() => {});
    };
  }, []);

  // 监听进度/完成/错误（终态后忽略后续全局事件，避免旧工具栏重复响应新捕获）
  useEffect(() => {
    const uns: Array<() => void> = [];

    listen<ScrollProgress>('scroll:progress', (e) => {
      if (finishedRef.current) return;
      setProgress(e.payload);
    }).then((fn) => uns.push(fn));

    listen<{ path: string }>('scroll:complete', () => {
      if (finishedRef.current) return;
      finishedRef.current = true;
      // 若刚好在“切自动”时又启动了一个新 run，静默作废它（避免后续关窗/终态事件重复弹预览或报错）
      invoke('discard_scroll_capture').catch(() => {});
      setStatus('done');
      // 预览/保存/恢复主窗口由 App 直接监听后端 scroll:complete 处理（工具栏仅负责自身 UI）
      setTimeout(() => getCurrentWindow().close().catch(() => {}), 600);
    }).then((fn) => uns.push(fn));

    listen<{ message: string }>('scroll:error', (e) => {
      if (finishedRef.current) return;
      finishedRef.current = true;
      invoke('discard_scroll_capture').catch(() => {});
      setErrorMsg(e.payload.message);
      setStatus('error');
    }).then((fn) => uns.push(fn));

    // 滚动太快警告：显示提示条，2 秒后自动消失
    listen<{ message: string }>('scroll:warning', (e) => {
      if (finishedRef.current) return;
      setWarning(e.payload.message);
      setTimeout(() => setWarning(null), 2000);
    }).then((fn) => uns.push(fn));

    return () => { uns.forEach((fn) => fn()); };
  }, []);

  const handleStop = async () => {
    setStatus('stopping');
    try { await invoke('stop_scroll_capture'); }
    catch (err) { console.error(err); }
  };

  const handleSwitchToAuto = async () => {
    if (finishedRef.current) return;
    setAutoMode(true);
    setProgress(null);
    try {
      // 直接以 auto 模式重启：后端 start_scroll_capture 会取消旧线程并递增 gen，
      // 旧线程的 scroll:complete 被抑制，选区框/工具栏不会被误关。
      const region = await invoke<CaptureRegion | null>('get_scroll_region');
      if (finishedRef.current) return;
      if (!region) {
        finishedRef.current = true;
        setErrorMsg('没有待捕获的选区');
        setStatus('error');
        emit('scroll:error', { message: '没有待捕获的选区' }).catch(() => {});
        return;
      }
      setStatus('capturing');
      await invoke('start_scroll_capture', {
        x: region.x, y: region.y, width: region.width, height: region.height,
        mode: 'auto',
      });
      // 启动期间旧运行可能恰好终结并安排了关窗：静默作废刚启动的 auto 运行（不产生终态事件）
      if (finishedRef.current) {
        await invoke('discard_scroll_capture').catch(() => {});
      }
    } catch (err) {
      if (finishedRef.current) return;
      finishedRef.current = true;
      setErrorMsg(String(err));
      setStatus('error');
      emit('scroll:error', { message: String(err) }).catch(() => {});
    }
  };

  const handleClose = () => getCurrentWindow().close().catch(() => {});

  // --- 错误状态 ---
  if (status === 'error') {
    return (
      <Panel>
        <span style={{ color: '#ff6b6b', fontSize: 13, flex: 1, minWidth: 0, whiteSpace: 'nowrap', overflow: 'hidden', textOverflow: 'ellipsis' }} title={errorMsg || '捕获失败'}>
          ⚠️ {errorMsg || '捕获失败'}
        </span>
        <button onClick={handleClose} style={btnSecondary}>关闭</button>
      </Panel>
    );
  }

  // --- 完成状态 ---
  if (status === 'done') {
    return (
      <Panel>
        <span style={{ color: '#6bff9f', fontSize: 13, whiteSpace: 'nowrap', overflow: 'hidden', textOverflow: 'ellipsis' }}>
          ✅ 拼接完成，正在预览...
          {warning && <span style={{ color: '#ffb84d', marginLeft: 6 }}>{warning}</span>}
        </span>
      </Panel>
    );
  }

  // --- 捕获中 ---
  const totalLen = progress?.total_height ?? null;
  return (
    <Panel>
      {/* 左侧：图标 + 提示 + 统计（单行省略，避免长文案把面板撑高后被窗口顶部裁掉） */}
      <div style={{ display: 'flex', alignItems: 'center', gap: 10, flex: 1, minWidth: 0 }}>
        <span style={{ fontSize: 18, flexShrink: 0 }}>📜</span>
        <div style={{ display: 'flex', flexDirection: 'column', gap: 1, minWidth: 0, flex: 1 }}>
          <span style={{ color: '#ddd', fontSize: 13, fontWeight: 500, whiteSpace: 'nowrap', overflow: 'hidden', textOverflow: 'ellipsis' }}>
            {autoMode ? '🔽 自动滚动中' : '🖱️ 请手动滚动（支持上/下/左/右）'}
          </span>
          {warning && (
            <span style={{ color: '#ffb84d', fontSize: 12, fontWeight: 600, whiteSpace: 'nowrap', overflow: 'hidden', textOverflow: 'ellipsis' }} title={warning}>
              ⚠️ {warning}
            </span>
          )}
          {progress && (
            <span style={{ color: '#888', fontSize: 11, whiteSpace: 'nowrap', overflow: 'hidden', textOverflow: 'ellipsis' }}>
              已捕获 {progress.frame_count} 帧
              {totalLen != null ? (
                <>
                  {' '}· 长度 {totalLen}px
                  {progress.direction && DIR_LABEL[progress.direction]
                    ? ` · 方向 ${DIR_LABEL[progress.direction]}`
                    : ''}
                  {totalLen >= progress.max_length ? ' (已达上限)' : ''}
                </>
              ) : ' · 识别方向中…'}
            </span>
          )}
        </div>
      </div>

      {/* 进度条（方向未识别/长度未知时不显示） */}
      {progress && totalLen != null && (
        <div style={{ width: 60, height: 3, background: '#2a3550', borderRadius: 2, overflow: 'hidden', flexShrink: 0 }}>
          <div style={{
            width: `${Math.min(100, Math.round((totalLen / Math.max(1, progress.max_length)) * 100))}%`,
            height: '100%', background: 'linear-gradient(90deg, #533483, #7b5ea7)',
            borderRadius: 2, transition: 'width 0.2s',
          }} />
        </div>
      )}

      {/* 右侧按钮组 */}
      <div style={{ display: 'flex', gap: 6, flexShrink: 0 }}>
        {!autoMode && status === 'capturing' && (
          <button onClick={handleSwitchToAuto} style={btnSmall} title="切换为自动滚动">
            🔄 自动
          </button>
        )}
        <button
          onClick={handleStop}
          disabled={status === 'stopping'}
          style={{
            ...btnPrimary,
            opacity: status === 'stopping' ? 0.5 : 1,
            cursor: status === 'stopping' ? 'default' : 'pointer',
          }}
        >
          {status === 'stopping' ? '停止中...' : '⏹ 停止截图'}
        </button>
      </div>
    </Panel>
  );
}

/** 底部居中面板外壳 */
function Panel({ children }: { children: React.ReactNode }) {
  const handleMouseDown = (e: React.MouseEvent) => {
    if ((e.target as HTMLElement).closest('button')) return;
    if (e.button === 0) getCurrentWindow().startDragging().catch(() => {});
  };

  return (
    <div
      onMouseDown={handleMouseDown}
      style={{
        width: '100vw', height: '100vh',
        display: 'flex', alignItems: 'flex-end', justifyContent: 'center',
        paddingBottom: 2, background: 'transparent', userSelect: 'none',
      }}
    >
      <div style={{
        display: 'flex', alignItems: 'center', gap: 12,
        background: 'rgba(22, 24, 44, 0.94)',
        border: '1px solid rgba(180,160,220,0.3)',
        borderRadius: 12, padding: '10px 18px',
        backdropFilter: 'blur(16px)',
        boxShadow: '0 4px 24px rgba(0,0,0,0.6)',
        cursor: 'move', minWidth: 380, maxWidth: 540, boxSizing: 'border-box',
      }}>
        {children}
      </div>
    </div>
  );
}

const btnPrimary: React.CSSProperties = {
  padding: '7px 18px', borderRadius: 8,
  border: '1px solid rgba(200,160,255,0.5)',
  background: 'rgba(100,60,170,0.55)',
  color: '#e8dcff', fontSize: 13, fontWeight: 600,
  whiteSpace: 'nowrap', lineHeight: 1.2,
};

const btnSecondary: React.CSSProperties = {
  padding: '6px 14px', borderRadius: 6,
  border: '1px solid rgba(255,255,255,0.15)',
  background: 'rgba(255,255,255,0.08)',
  color: '#ccc', fontSize: 12, cursor: 'pointer',
  whiteSpace: 'nowrap',
};

const btnSmall: React.CSSProperties = {
  padding: '5px 10px', borderRadius: 6,
  border: '1px solid rgba(255,255,255,0.12)',
  background: 'rgba(255,255,255,0.06)',
  color: '#aaa', fontSize: 11, cursor: 'pointer',
  whiteSpace: 'nowrap', lineHeight: 1.2,
};
