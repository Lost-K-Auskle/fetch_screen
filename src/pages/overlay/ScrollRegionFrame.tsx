import { useState, useEffect, useRef } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { getCurrentWindow } from '@tauri-apps/api/window';
import { listen } from '@tauri-apps/api/event';

interface ScrollFramePayload {
  x: number; y: number; width: number; height: number;
  desktop_width: number; desktop_height: number;
}

interface ScrollProgress {
  frame_count: number;
  total_height: number | null;
  max_length: number;
  preview_data_url?: string | null;
}

/**
 * 滚动截图的选区边框浮层 —— 全屏透明、点击穿透。
 * - 选区内部画半透明遮罩（不完全镂空），明确告知正在截取的区域
 * - 选区右侧实时预览当前拼接结果（随 scroll:progress 更新）
 * 滚动捕获期间持续显示；捕获完成/出错时自动关闭。
 */
export default function ScrollRegionFrame() {
  const [payload, setPayload] = useState<ScrollFramePayload | null>(null);
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const previewRef = useRef<HTMLImageElement | null>(null);
  const [previewUrl, setPreviewUrl] = useState<string | null>(null);

  useEffect(() => {
    invoke<ScrollFramePayload | null>('get_scroll_frame')
      .then((p) => {
        if (!p) { getCurrentWindow().close().catch(() => {}); return; }
        setPayload(p);
      })
      .catch(() => getCurrentWindow().close().catch(() => {}));
  }, []);

  // 捕获完成 / 出错时关闭边框浮层
  useEffect(() => {
    const uns: Array<() => void> = [];
    listen('scroll:complete', () => getCurrentWindow().close().catch(() => {})).then((fn) => uns.push(fn));
    listen('scroll:error', () => getCurrentWindow().close().catch(() => {})).then((fn) => uns.push(fn));
    return () => { uns.forEach((fn) => fn()); };
  }, []);

  // 监听进度 → 更新右侧实时预览
  useEffect(() => {
    const uns: Array<() => void> = [];
    listen<ScrollProgress>('scroll:progress', (e) => {
      const url = e.payload.preview_data_url;
      if (url) setPreviewUrl(url);
    }).then((fn) => uns.push(fn));
    return () => { uns.forEach((fn) => fn()); };
  }, []);

  // 画选区边框 —— 所有绘制严格落在选区 [x, x+w]×[y, y+h] 之外，绝不进入被截取区域。
  // 否则 BitBlt 截帧会把遮罩/边框一起抓进去 → 长图"被框住 + 不清晰"。
  // 关键：Tauri 透明窗口是 DirectComposition 合成窗口，BitBlt 从屏幕 DC 拿到的是
  // DWM 合成后的画面，无论 SRCCOPY 还是 CAPTUREBLT 都会包含它 → 只能在绘制端避开选区。
  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas || !payload) return;
    const ctx = canvas.getContext('2d');
    if (!ctx) return;

    canvas.width = payload.desktop_width;
    canvas.height = payload.desktop_height;
    ctx.clearRect(0, 0, canvas.width, canvas.height);

    const { x, y, width: w, height: h } = payload;
    const csx = canvas.clientWidth / canvas.width;
    const lw = Math.max(2, 2 / csx);
    // 所有绘制统一额外外扩 4px 物理像素并把描边完全放在路径外侧：
    // 透明叠加层会被屏幕 BitBlt 捕获，哪怕抗锯齿半像素渗入选区也会污染截帧基准帧。
    const margin = 4 / csx;
    const gap = margin + lw; // 边框路径到选区的距离（描边完全落在选区外）
    const outer = gap + lw / 2;

    // 主边框 —— 画在选区外侧
    ctx.strokeStyle = '#4A90D9';
    ctx.lineWidth = lw;
    ctx.strokeRect(x - outer, y - outer, w + outer * 2, h + outer * 2);

    // 四角加强角标 —— 同样画在选区外侧（在边框外侧再留 2px）
    const L = 22 / csx;
    const co = outer + lw / 2 + 2 / csx;
    ctx.strokeStyle = '#ffffff';
    ctx.lineWidth = Math.max(3, 3 / csx);
    const corners = [
      [x, y, -1, -1],
      [x + w, y, 1, -1],
      [x, y + h, -1, 1],
      [x + w, y + h, 1, 1],
    ] as Array<[number, number, number, number]>;
    for (const [cx, cy, dx, dy] of corners) {
      const px = cx + dx * co;
      const py = cy + dy * co;
      ctx.beginPath();
      ctx.moveTo(px + dx * L, py);
      ctx.lineTo(px, py);
      ctx.lineTo(px, py + dy * L);
      ctx.stroke();
    }

    // 选区标签 —— 始终画在选区外侧；上方放不下时改到下方
    const label = '📜 滚动截图区域';
    ctx.font = `${Math.max(12, 12 / csx)}px system-ui, sans-serif`;
    const tw = ctx.measureText(label).width;
    const pad = 6 / csx;
    const lx = x;
    const above = y - co - (24 / csx) - 2;
    const labelY = above < 0 ? y + h + co + 2 : above;
    ctx.fillStyle = 'rgba(74, 144, 217, 0.9)';
    ctx.fillRect(lx, labelY, tw + pad * 2, 20 / csx);
    ctx.fillStyle = '#fff';
    ctx.textBaseline = 'middle';
    ctx.fillText(label, lx + pad, labelY + (10 / csx));
  }, [payload]);

  // 右侧实时预览图（独立 img 元素，避免每次重绘 canvas）
  const previewStyle = usePreviewStyle(payload, previewUrl);

  return (
    <div style={{ width: '100vw', height: '100vh', position: 'relative', background: 'transparent' }}>
      <canvas
        ref={canvasRef}
        style={{ width: '100vw', height: '100vh', display: 'block', background: 'transparent' }}
      />
      {previewUrl && payload && (
        <div style={previewStyle}>
          <div style={{
            position: 'absolute', top: -22, left: 0, right: 0, textAlign: 'center',
            fontSize: 11, color: '#fff', background: 'rgba(74,144,217,0.9)',
            borderRadius: '4px 4px 0 0', padding: '2px 0', fontWeight: 600,
            fontFamily: 'system-ui, sans-serif', letterSpacing: 0.5,
          }}>
            实时预览
          </div>
          <img
            ref={previewRef}
            src={previewUrl}
            alt=""
            style={{
              width: '100%', height: '100%', objectFit: 'contain',
              background: 'rgba(10, 12, 30, 0.55)',
              border: '1px solid rgba(74,144,217,0.6)',
              borderRadius: 4,
            }}
          />
        </div>
      )}
    </div>
  );
}

/** 计算预览图位置（CSS 像素）：优先选区右侧/左侧，放不下则选区上方/下方，绝不与选区重叠 */
function usePreviewStyle(payload: ScrollFramePayload | null, previewUrl: string | null): React.CSSProperties {
  if (!payload || !previewUrl) return { display: 'none' };
  const { x, y, width: w, height: h, desktop_width: dw, desktop_height: dh } = payload;
  // payload 是物理像素，窗口内布局是 CSS 像素 → 按窗口实际显示比例换算（修复高 DPI 错位）
  const csx = window.innerWidth > 0 ? window.innerWidth / dw : 1;
  const csy = window.innerHeight > 0 ? window.innerHeight / dh : 1;
  const vw = window.innerWidth;
  const vh = window.innerHeight;
  const pw = 200;
  const gap = 12;
  const header = 22; // 预览框上方标题条高度（top: -22）
  const ph = Math.max(40, Math.min(h * csy, 400));
  const sel = { left: x * csx, top: y * csy, right: (x + w) * csx, bottom: (y + h) * csy };

  // 候选位置：右 / 左 / 上 / 下；整块预览（含标题）必须完全避开选区，
  // 因为该浮层会被合成进 GDI 截帧（进入选区就会出现在长图里）。都放不下则隐藏预览。
  let left: number | null = null;
  let top: number | null = null;
  if (sel.right + gap + pw <= vw) {
    left = sel.right + gap;
    top = Math.max(header, Math.min(sel.top, vh - ph));
  } else if (sel.left - gap - pw >= 0) {
    left = sel.left - gap - pw;
    top = Math.max(header, Math.min(sel.top, vh - ph));
  } else if (sel.top - gap - ph >= header) {
    left = Math.max(0, Math.min(sel.left, vw - pw));
    top = sel.top - gap - ph;
  } else if (sel.bottom + gap + header + ph <= vh) {
    left = Math.max(0, Math.min(sel.left, vw - pw));
    top = sel.bottom + gap + header;
  }
  if (left === null || top === null) return { display: 'none' };

  return {
    position: 'absolute',
    left,
    top,
    width: pw,
    height: ph,
    pointerEvents: 'none',
  };
}
