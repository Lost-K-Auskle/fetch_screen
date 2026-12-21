//! 画布拼接纯函数（RGBA 行主序），独立于 Tauri/GDI，便于单元测试。
//!
//! 四种滚动方向与内容关系（屏幕内容相对视口的位移）：
//! - 向下滚（内容上移）：新帧底部 `scroll` 行是新增内容 → 画布**底部追加**这些行的前 `remaining` 行；
//! - 向上滚（内容下移）：新帧顶部 `scroll` 行是新增内容 → 画布**顶部插入**其中与旧画布相邻的 `remaining` 行；
//! - 向右滚（内容左移）：新帧右侧 `scroll` 列是新增内容 → 画布**右侧追加**前 `remaining` 列；
//! - 向左滚（内容右移）：新帧左侧 `scroll` 列是新增内容 → 画布**左侧插入**与旧画布相邻的 `remaining` 列。
//!
//! 所有函数返回是否实际向画布加入了内容；达到 `max_length`（沿滚动轴的最大长度）时只加入与现有
//! 画布相邻的部分，保证内容连续、不越界。

/// 向下滚动：画布底部追加新帧内容区底部（结束于 `src_end`）的 `scroll` 行
///
/// 帧内容区列范围 [src_x0, src_x0 + src_w)（canvas 宽 = src_w，剔除固定侧栏/滚动条等列条带）；
/// 行范围结束于 `src_end`（剔除固定底栏等固定条带；无固定条带时 = frame_h）。
pub fn append_bottom_rows(
    canvas: &mut Vec<u8>,
    canvas_w: u32,
    canvas_h: &mut u32,
    frame: &[u8],
    frame_w: u32,
    frame_h: u32,
    src_x0: u32,
    src_w: u32,
    src_end: u32,
    scroll: u32,
    max_length: u32,
) -> bool {
    if canvas_w == 0 || *canvas_h == 0 || frame_w == 0 || frame_h == 0 || scroll == 0 {
        return false;
    }
    if src_w != canvas_w || src_x0.saturating_add(src_w) > frame_w {
        return false;
    }
    let remaining = max_length.saturating_sub(*canvas_h);
    if remaining == 0 {
        return false;
    }
    let content_end = src_end.min(frame_h);
    let scroll_rows = scroll.min(frame_h);
    if scroll_rows == 0 || scroll_rows > content_end {
        return false;
    }
    let new_rows = scroll_rows.min(remaining);
    let row_bytes = canvas_w as usize * 4;
    let frame_stride = frame_w as usize * 4;
    let old_h = *canvas_h;
    let new_h = old_h + new_rows;
    canvas.resize(new_h as usize * row_bytes, 0);

    let src_row_start = content_end - scroll_rows;
    for row in 0..new_rows as usize {
        let src_start = (src_row_start as usize + row) * frame_stride + src_x0 as usize * 4;
        let dst_start = (old_h as usize + row) * row_bytes;
        if src_start + row_bytes <= frame.len() && dst_start + row_bytes <= canvas.len() {
            canvas[dst_start..dst_start + row_bytes]
                .copy_from_slice(&frame[src_start..src_start + row_bytes]);
        }
    }
    *canvas_h = new_h;
    true
}

/// 向上滚动：画布顶部插入新帧内容区顶部（起始于 `src_start`）`scroll` 行中与旧画布相邻的部分
///
/// 帧内容区列范围 [src_x0, src_x0 + src_w)；行范围起始于 `src_start`（避开吸顶栏等固定条带）。
pub fn prepend_top_rows(
    canvas: &mut Vec<u8>,
    canvas_w: u32,
    canvas_h: &mut u32,
    frame: &[u8],
    frame_w: u32,
    frame_h: u32,
    src_x0: u32,
    src_w: u32,
    src_start: u32,
    scroll: u32,
    max_length: u32,
) -> bool {
    if canvas_w == 0 || *canvas_h == 0 || frame_w == 0 || frame_h == 0 || scroll == 0 {
        return false;
    }
    if src_w != canvas_w || src_x0.saturating_add(src_w) > frame_w {
        return false;
    }
    let remaining = max_length.saturating_sub(*canvas_h);
    if remaining == 0 {
        return false;
    }
    let content_start = src_start.min(frame_h);
    // 新增 `scroll` 行位于 [content_start, content_start + scroll) 内
    let scroll_rows = scroll.min(frame_h - content_start);
    if scroll_rows == 0 {
        return false;
    }
    let add_rows = scroll_rows.min(remaining);
    let row_bytes = canvas_w as usize * 4;
    let frame_stride = frame_w as usize * 4;
    let old_h = *canvas_h;
    let old_len = canvas.len();
    let new_h = old_h + add_rows;
    canvas.resize(new_h as usize * row_bytes, 0);
    // 旧画布整体下移 add_rows 行（memmove）
    canvas.copy_within(0..old_len, add_rows as usize * row_bytes);

    // 新帧内容区顶部 scroll_rows 行 = [top_content .. old_top)；与旧画布相邻的是最后 add_rows 行
    let src_row_start = content_start + (scroll_rows - add_rows);
    for row in 0..add_rows as usize {
        let src_start = (src_row_start as usize + row) * frame_stride + src_x0 as usize * 4;
        let dst_start = row * row_bytes;
        if src_start + row_bytes <= frame.len() && dst_start + row_bytes <= canvas.len() {
            canvas[dst_start..dst_start + row_bytes]
                .copy_from_slice(&frame[src_start..src_start + row_bytes]);
        }
    }
    *canvas_h = new_h;
    true
}

/// 向右滚动：画布右侧追加新帧内容区右侧（结束于 `src_end`）`scroll` 列
///
/// 帧内容区行范围 [src_y0, src_y0 + src_h)（canvas 高 = src_h，剔除固定表头/底栏等行条带）；
/// 列范围结束于 `src_end`（剔除固定右栏/滚动条等固定条带；无固定条带时 = frame_w）。
pub fn append_right_cols(
    canvas: &mut Vec<u8>,
    canvas_w: &mut u32,
    canvas_h: u32,
    frame: &[u8],
    frame_w: u32,
    frame_h: u32,
    src_y0: u32,
    src_h: u32,
    src_end: u32,
    scroll: u32,
    max_length: u32,
) -> bool {
    if *canvas_w == 0 || canvas_h == 0 || frame_w == 0 || frame_h == 0 || scroll == 0 {
        return false;
    }
    if src_h != canvas_h || src_y0.saturating_add(src_h) > frame_h {
        return false;
    }
    let remaining = max_length.saturating_sub(*canvas_w);
    if remaining == 0 {
        return false;
    }
    let content_end = src_end.min(frame_w);
    let scroll_cols = scroll.min(frame_w);
    if scroll_cols == 0 || scroll_cols > content_end {
        return false;
    }
    let add_cols = scroll_cols.min(remaining);
    let old_w = *canvas_w;
    let new_w = old_w + add_cols;
    let h = canvas_h as usize;
    let old_stride = old_w as usize * 4;
    let new_stride = new_w as usize * 4;
    let frame_stride = frame_w as usize * 4;
    let src_col_start = content_end - scroll_cols;

    let mut new_canvas = vec![0u8; new_stride * h];
    for row in 0..h {
        let old_row_start = row * old_stride;
        let dst_row_start = row * new_stride;
        new_canvas[dst_row_start..dst_row_start + old_stride]
            .copy_from_slice(&canvas[old_row_start..old_row_start + old_stride]);
        let frame_row_start = (src_y0 as usize + row) * frame_stride;
        for c in 0..add_cols as usize {
            let si = frame_row_start + (src_col_start as usize + c) * 4;
            let di = dst_row_start + old_stride + c * 4;
            if si + 4 <= frame.len() {
                new_canvas[di..di + 4].copy_from_slice(&frame[si..si + 4]);
            }
        }
    }
    *canvas = new_canvas;
    *canvas_w = new_w;
    true
}

/// 向左滚动：画布左侧插入新帧内容区左侧（起始于 `src_start`）`scroll` 列中与旧画布相邻的部分
///
/// 帧内容区行范围 [src_y0, src_y0 + src_h)；列范围起始于 `src_start`（避开固定左栏等固定条带）。
pub fn prepend_left_cols(
    canvas: &mut Vec<u8>,
    canvas_w: &mut u32,
    canvas_h: u32,
    frame: &[u8],
    frame_w: u32,
    frame_h: u32,
    src_y0: u32,
    src_h: u32,
    src_start: u32,
    scroll: u32,
    max_length: u32,
) -> bool {
    if *canvas_w == 0 || canvas_h == 0 || frame_w == 0 || frame_h == 0 || scroll == 0 {
        return false;
    }
    if src_h != canvas_h || src_y0.saturating_add(src_h) > frame_h {
        return false;
    }
    let remaining = max_length.saturating_sub(*canvas_w);
    if remaining == 0 {
        return false;
    }
    let content_start = src_start.min(frame_w);
    let scroll_cols = scroll.min(frame_w - content_start);
    if scroll_cols == 0 {
        return false;
    }
    let add_cols = scroll_cols.min(remaining);
    let old_w = *canvas_w;
    let new_w = old_w + add_cols;
    let h = canvas_h as usize;
    let old_stride = old_w as usize * 4;
    let new_stride = new_w as usize * 4;
    let frame_stride = frame_w as usize * 4;
    let src_col_start = content_start + (scroll_cols - add_cols);

    let mut new_canvas = vec![0u8; new_stride * h];
    for row in 0..h {
        let old_row_start = row * old_stride;
        let dst_row_start = row * new_stride;
        let frame_row_start = (src_y0 as usize + row) * frame_stride;
        for c in 0..add_cols as usize {
            let si = frame_row_start + (src_col_start as usize + c) * 4;
            let di = dst_row_start + c * 4;
            if si + 4 <= frame.len() {
                new_canvas[di..di + 4].copy_from_slice(&frame[si..si + 4]);
            }
        }
        let dst_old_start = dst_row_start + add_cols as usize * 4;
        new_canvas[dst_old_start..dst_old_start + old_stride]
            .copy_from_slice(&canvas[old_row_start..old_row_start + old_stride]);
    }
    *canvas = new_canvas;
    *canvas_w = new_w;
    true
}

/// 向下/向左/向右/向上裁剪画布到内容区（首次锁定方向时剔除固定条带，一次性拷贝）
pub fn crop_canvas_rows(canvas: &mut Vec<u8>, canvas_w: u32, canvas_h: u32, start_row: u32, end_row: u32) -> Option<u32> {
    let row_bytes = canvas_w as usize * 4;
    if row_bytes == 0 || end_row <= start_row || end_row > canvas_h {
        return None;
    }
    let new_h = end_row - start_row;
    if start_row > 0 || end_row < canvas_h {
        let s = start_row as usize * row_bytes;
        let e = end_row as usize * row_bytes;
        if e > canvas.len() {
            return None;
        }
        *canvas = canvas[s..e].to_vec();
    }
    Some(new_h)
}

/// 水平方向裁剪画布列区间 [start_col, end_col)（首次锁定方向时剔除固定条带，一次性拷贝）
pub fn crop_canvas_cols(canvas: &mut Vec<u8>, canvas_w: u32, canvas_h: u32, start_col: u32, end_col: u32) -> Option<u32> {
    if end_col <= start_col || end_col > canvas_w || canvas_h == 0 {
        return None;
    }
    let new_w = end_col - start_col;
    if start_col == 0 && end_col == canvas_w {
        return Some(new_w);
    }
    let old_stride = canvas_w as usize * 4;
    let new_stride = new_w as usize * 4;
    let h = canvas_h as usize;
    if old_stride * h > canvas.len() {
        return None;
    }
    let mut out = vec![0u8; new_stride * h];
    for row in 0..h {
        let s = row * old_stride + start_col as usize * 4;
        let d = row * new_stride;
        out[d..d + new_stride].copy_from_slice(&canvas[s..s + new_stride]);
    }
    *canvas = out;
    Some(new_w)
}

/// 从画布底部裁掉 `rows` 行（固定底栏首现时撤销误追加的部分），返回实际裁掉行数
pub fn trim_bottom_rows(canvas: &mut Vec<u8>, canvas_w: u32, canvas_h: &mut u32, rows: u32) -> u32 {
    if canvas_w == 0 || *canvas_h == 0 || rows == 0 {
        return 0;
    }
    let n = rows.min(*canvas_h);
    let new_h = *canvas_h - n;
    let new_len = new_h as usize * canvas_w as usize * 4;
    if new_len <= canvas.len() {
        canvas.truncate(new_len);
    }
    *canvas_h = new_h;
    n
}

/// 从画布顶部裁掉 `rows` 行，返回实际裁掉行数
pub fn trim_top_rows(canvas: &mut Vec<u8>, canvas_w: u32, canvas_h: &mut u32, rows: u32) -> u32 {
    if canvas_w == 0 || *canvas_h == 0 || rows == 0 {
        return 0;
    }
    let n = rows.min(*canvas_h);
    let row_bytes = canvas_w as usize * 4;
    let new_h = *canvas_h - n;
    let off = n as usize * row_bytes;
    let keep = new_h as usize * row_bytes;
    if off + keep <= canvas.len() {
        canvas.copy_within(off..off + keep, 0);
        canvas.truncate(keep);
    }
    *canvas_h = new_h;
    n
}

/// 从画布右侧裁掉 `cols` 列（每行重排步长），返回实际裁掉列数
pub fn trim_right_cols(canvas: &mut Vec<u8>, canvas_w: &mut u32, canvas_h: u32, cols: u32) -> u32 {
    if *canvas_w == 0 || canvas_h == 0 || cols == 0 {
        return 0;
    }
    let n = cols.min(*canvas_w);
    let old_w = *canvas_w;
    let new_w = old_w - n;
    let old_stride = old_w as usize * 4;
    let new_stride = new_w as usize * 4;
    let h = canvas_h as usize;
    if old_stride.saturating_mul(h) > canvas.len() {
        return 0;
    }
    let mut out = vec![0u8; new_stride * h];
    for r in 0..h {
        let s = r * old_stride;
        let d = r * new_stride;
        out[d..d + new_stride].copy_from_slice(&canvas[s..s + new_stride]);
    }
    *canvas = out;
    *canvas_w = new_w;
    n
}

/// 从画布左侧裁掉 `cols` 列（每行重排步长），返回实际裁掉列数
pub fn trim_left_cols(canvas: &mut Vec<u8>, canvas_w: &mut u32, canvas_h: u32, cols: u32) -> u32 {
    if *canvas_w == 0 || canvas_h == 0 || cols == 0 {
        return 0;
    }
    let n = cols.min(*canvas_w);
    let old_w = *canvas_w;
    let new_w = old_w - n;
    let old_stride = old_w as usize * 4;
    let new_stride = new_w as usize * 4;
    let h = canvas_h as usize;
    if old_stride.saturating_mul(h) > canvas.len() {
        return 0;
    }
    let skip = n as usize * 4;
    let mut out = vec![0u8; new_stride * h];
    for r in 0..h {
        let s = r * old_stride + skip;
        let d = r * new_stride;
        out[d..d + new_stride].copy_from_slice(&canvas[s..s + new_stride]);
    }
    *canvas = out;
    *canvas_w = new_w;
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 像素编码：R = 内容行, G = 内容列, B = 固定值, A = 255
    /// frame 表示视口 (col_start, row_start) 处宽 w 高 h 的内容
    fn make_frame(w: u32, h: u32, col_start: u32, row_start: u32) -> Vec<u8> {
        let mut buf = vec![0u8; (w * h * 4) as usize];
        for r in 0..h {
            for c in 0..w {
                let i = ((r * w + c) * 4) as usize;
                buf[i] = (row_start + r) as u8;
                buf[i + 1] = (col_start + c) as u8;
                buf[i + 2] = 255;
                buf[i + 3] = 255;
            }
        }
        buf
    }

    fn px(buf: &[u8], w: u32, x: u32, y: u32) -> (u8, u8) {
        let i = ((y * w + x) * 4) as usize;
        (buf[i], buf[i + 1])
    }

    #[test]
    fn test_append_bottom_rows() {
        let mut canvas = make_frame(4, 3, 0, 0); // 内容行 0..3
        let mut h = 3u32;
        let next = make_frame(4, 3, 0, 2); // 内容行 2..5，向下滚 2 行
        assert!(append_bottom_rows(&mut canvas, 4, &mut h, &next, 4, 3, 0, 4, 3, 2, 100));
        assert_eq!(h, 5);
        for y in 0..5 {
            assert_eq!(px(&canvas, 4, 0, y), (y as u8, 0), "row {}", y);
        }
    }

    #[test]
    fn test_prepend_top_rows() {
        let mut canvas = make_frame(4, 3, 0, 5); // 内容行 5..8
        let mut h = 3u32;
        let next = make_frame(4, 3, 0, 3); // 内容行 3..6，向上滚 2 行
        assert!(prepend_top_rows(&mut canvas, 4, &mut h, &next, 4, 3, 0, 4, 0, 2, 100));
        assert_eq!(h, 5);
        // 自然顺序：内容行 3..8
        for y in 0..5 {
            assert_eq!(px(&canvas, 4, 0, y), ((y + 3) as u8, 0), "row {}", y);
        }
    }

    #[test]
    fn test_append_right_cols() {
        let mut canvas = make_frame(3, 4, 0, 0); // 内容列 0..3
        let mut w = 3u32;
        let next = make_frame(3, 4, 2, 0); // 内容列 2..5，向右滚 2 列
        assert!(append_right_cols(&mut canvas, &mut w, 4, &next, 3, 4, 0, 4, 3, 2, 100));
        assert_eq!(w, 5);
        for x in 0..5 {
            assert_eq!(px(&canvas, 5, x, 1), (1, x as u8), "col {}", x);
        }
    }

    #[test]
    fn test_prepend_left_cols() {
        let mut canvas = make_frame(3, 4, 5, 0); // 内容列 5..8
        let mut w = 3u32;
        let next = make_frame(3, 4, 3, 0); // 内容列 3..6，向左滚 2 列
        assert!(prepend_left_cols(&mut canvas, &mut w, 4, &next, 3, 4, 0, 4, 0, 2, 100));
        assert_eq!(w, 5);
        // 自然顺序：内容列 3..8
        for x in 0..5 {
            assert_eq!(px(&canvas, 5, x, 0), (0, (x + 3) as u8), "col {}", x);
        }
    }

    #[test]
    fn test_max_length_truncation_keeps_adjacent_content() {
        // 向下滚动：剩余 1 行时只追加“紧邻旧画布底部”的第 1 行新内容，而不是最后 1 行
        let mut canvas = make_frame(4, 3, 0, 0); // 0..3
        let mut h = 3u32;
        let next = make_frame(4, 3, 0, 2); // 向下滚 2 行：新增内容 3,4（新帧行 1,2）
        assert!(append_bottom_rows(&mut canvas, 4, &mut h, &next, 4, 3, 0, 4, 3, 2, 4));
        assert_eq!(h, 4);
        assert_eq!(px(&canvas, 4, 0, 3), (3, 0)); // 紧邻行是内容行 3

        // 向上滚动：剩余 1 行时只插入与旧画布顶部相邻的那一行（内容行 4）
        let mut canvas = make_frame(4, 3, 0, 5); // 5..8
        let mut h = 3u32;
        let next = make_frame(4, 3, 0, 3); // 向上滚 2 行：新增内容 3,4（新帧行 0,1）
        assert!(prepend_top_rows(&mut canvas, 4, &mut h, &next, 4, 3, 0, 4, 0, 2, 4));
        assert_eq!(h, 4);
        assert_eq!(px(&canvas, 4, 0, 0), (4, 0)); // 顶行应为与 5 相邻的内容行 4
        assert_eq!(px(&canvas, 4, 0, 1), (5, 0));

        // 向右滚动：剩余 1 列时追加内容列 3（不是 4）
        let mut canvas = make_frame(3, 2, 0, 0);
        let mut w = 3u32;
        let next = make_frame(3, 2, 2, 0); // 向右滚 2 列：新增列 3,4（新帧列 1,2）
        assert!(append_right_cols(&mut canvas, &mut w, 2, &next, 3, 2, 0, 2, 3, 2, 4));
        assert_eq!(w, 4);
        assert_eq!(px(&canvas, 4, 3, 0), (0, 3));

        // 向左滚动：剩余 1 列时插入与旧画布左邻的列 4
        let mut canvas = make_frame(3, 2, 5, 0); // 5..8
        let mut w = 3u32;
        let next = make_frame(3, 2, 3, 0); // 向左滚 2 列：新增 3,4（新帧列 0,1）
        assert!(prepend_left_cols(&mut canvas, &mut w, 2, &next, 3, 2, 0, 2, 0, 2, 4));
        assert_eq!(w, 4);
        assert_eq!(px(&canvas, 4, 0, 0), (0, 4));
        assert_eq!(px(&canvas, 4, 1, 0), (0, 5));
    }

    #[test]
    fn test_fixed_band_source_offsets() {
        // 像素 R 通道标记内容行号 / G 通道标记内容列号
        fn fill_r(w: u32, h: u32, rows: &[u8]) -> Vec<u8> {
            let mut b = vec![0u8; (w * h * 4) as usize];
            for r in 0..h as usize {
                for c in 0..w as usize {
                    let i = (r * w as usize + c) * 4;
                    b[i] = rows[r];
                    b[i + 3] = 255;
                }
            }
            b
        }

        // 向上滚动，顶部 1 行为固定吸顶栏（R=99）：内容区 [1,4)
        // 新帧内容行 0,1,2 位于帧行 1,2,3；旧画布内容行 2,3,4
        let f = fill_r(4, 4, &[99, 0, 1, 2]);
        let mut canvas = fill_r(4, 3, &[2, 3, 4]);
        let mut h = 3u32;
        assert!(prepend_top_rows(&mut canvas, 4, &mut h, &f, 4, 4, 0, 4, 1, 2, 100));
        assert_eq!(h, 5);
        assert_eq!([px(&canvas, 4, 0, 0).0, px(&canvas, 4, 0, 1).0, px(&canvas, 4, 0, 2).0, px(&canvas, 4, 0, 3).0, px(&canvas, 4, 0, 4).0], [0, 1, 2, 3, 4]);

        // 向下滚动，底部 1 行为固定底栏（R=88）：内容区 [0,3)
        // 向下滚 2 行 → 新内容取帧内容区末尾 2 行（帧行 1,2 = R 21,22）
        let f = fill_r(4, 4, &[20, 21, 22, 88]);
        let mut canvas = fill_r(4, 3, &[10, 11, 12]);
        let mut h = 3u32;
        assert!(append_bottom_rows(&mut canvas, 4, &mut h, &f, 4, 4, 0, 4, 3, 2, 100));
        assert_eq!(h, 5);
        assert_eq!(px(&canvas, 4, 0, 3).0, 21);
        assert_eq!(px(&canvas, 4, 0, 4).0, 22);

        // 向左滚动，左侧 1 列为固定左栏（G=10）：内容区 [1,4)
        // 新帧内容列 11,12,13 位于帧列 1,2,3；旧画布内容列 5,6,7
        let mut f = vec![0u8; 4 * 4 * 4];
        for r in 0..4usize {
            for c in 0..4usize {
                f[(r * 4 + c) * 4 + 1] = 10 + c as u8;
                f[(r * 4 + c) * 4 + 3] = 255;
            }
        }
        let mut canvas = make_frame(3, 4, 5, 0);
        let mut w = 3u32;
        assert!(prepend_left_cols(&mut canvas, &mut w, 4, &f, 4, 4, 0, 4, 1, 2, 100));
        assert_eq!(w, 5);
        assert_eq!(px(&canvas, 5, 0, 0).1, 11);
        assert_eq!(px(&canvas, 5, 1, 0).1, 12);
        assert_eq!(px(&canvas, 5, 2, 0).1, 5);
        assert_eq!(px(&canvas, 5, 3, 0).1, 6);
        assert_eq!(px(&canvas, 5, 4, 0).1, 7);
    }

    #[test]
    fn test_crop_canvas_to_content_rect() {
        // 行裁剪：保留内容行 1..3
        let mut canvas = make_frame(4, 4, 0, 10); // 内容行 10..14
        let nh = crop_canvas_rows(&mut canvas, 4, 4, 1, 3).unwrap();
        assert_eq!(nh, 2);
        assert_eq!(canvas.len(), 4 * 2 * 4);
        assert_eq!(px(&canvas, 4, 0, 0), (11, 0));
        assert_eq!(px(&canvas, 4, 0, 1), (12, 0));

        // 列裁剪：保留内容列 1..3
        let mut canvas = make_frame(4, 3, 5, 0); // 内容列 0..4 (x=0 内容行 5..)
        let nw = crop_canvas_cols(&mut canvas, 4, 3, 1, 3).unwrap();
        assert_eq!(nw, 2);
        assert_eq!(canvas.len(), 2 * 3 * 4);
        // make_frame: G = col_start + c → 裁剪后首列为内容列 6，次列 7
        assert_eq!(px(&canvas, 2, 0, 0), (0, 6));
        assert_eq!(px(&canvas, 2, 1, 0), (0, 7));
    }
    #[test]
    fn test_trim_helpers() {
        // 行裁剪
        let mut canvas = make_frame(4, 4, 0, 10); // R = 10..14
        let mut h = 4u32;
        assert_eq!(trim_bottom_rows(&mut canvas, 4, &mut h, 1), 1);
        assert_eq!(h, 3);
        assert_eq!(canvas.len(), 4 * 3 * 4);
        assert_eq!(trim_top_rows(&mut canvas, 4, &mut h, 1), 1);
        assert_eq!(h, 2);
        assert_eq!(px(&canvas, 4, 0, 0).0, 11);
        assert_eq!(px(&canvas, 4, 0, 1).0, 12);

        // 列裁剪
        let mut canvas = make_frame(4, 3, 10, 0); // G = 10..14
        let mut w = 4u32;
        assert_eq!(trim_right_cols(&mut canvas, &mut w, 3, 1), 1);
        assert_eq!(w, 3);
        assert_eq!(canvas.len(), 3 * 3 * 4);
        assert_eq!(px(&canvas, 3, 0, 0).1, 10);
        assert_eq!(px(&canvas, 3, 2, 0).1, 12);
        assert_eq!(trim_left_cols(&mut canvas, &mut w, 3, 1), 1);
        assert_eq!(w, 2);
        assert_eq!(px(&canvas, 2, 0, 0).1, 11);
        assert_eq!(px(&canvas, 2, 1, 0).1, 12);
    }
}
