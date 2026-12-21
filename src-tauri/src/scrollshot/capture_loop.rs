use crate::capture::CaptureRegion;
use std::ffi::c_void;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Gdi::*;

/// 帧捕获循环 — 持久化 DIB Section + GDI BitBlt。
///
/// 与之前每帧 `CreateCompatibleBitmap + GetDIBits` 相比：
/// - GDI 资源（内存 DC / DIB Section）只在开始时创建一次，Drop 时释放；
/// - BitBlt 直接写入 32bpp 自顶向下 DIB 内存，省去每帧一次全帧 GetDIBits 拷贝；
/// - 采集帧率更高 → 快速滚动时帧间位移更小 → 重叠匹配更可靠、更不容易出现错位/紊乱。
pub struct CaptureLoop {
    region: CaptureRegion,
    resources: Option<CaptureResources>,
    init_error: Option<String>,
}

struct CaptureResources {
    mem_dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    byte_len: usize,
}

impl Drop for CaptureResources {
    fn drop(&mut self) {
        unsafe {
            if !self.old.is_invalid() {
                SelectObject(self.mem_dc, self.old);
            }
            if !self.bitmap.is_invalid() {
                let _ = DeleteObject(self.bitmap);
            }
            if !self.mem_dc.is_invalid() {
                let _ = DeleteDC(self.mem_dc);
            }
        }
    }
}

impl CaptureLoop {
    pub fn new(region: &CaptureRegion) -> Self {
        let mut this = Self {
            region: region.clone(),
            resources: None,
            init_error: None,
        };
        if let Err(e) = this.init() {
            this.init_error = Some(e);
        }
        this
    }

    fn init(&mut self) -> Result<(), String> {
        let w = self.region.width as i32;
        let h = self.region.height as i32;
        if w <= 0 || h <= 0 {
            return Err("选区尺寸无效".to_string());
        }
        let byte_len = (w as usize)
            .checked_mul(h as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| "选区尺寸过大".to_string())?;
        self.resources = Some(unsafe { create_resources(w, h, byte_len)? });
        Ok(())
    }

    /// 捕获当前帧，返回 (RGBA 像素数据, 宽度, 高度)
    pub fn capture_frame(&self) -> Result<(Vec<u8>, u32, u32), String> {
        let Some(res) = &self.resources else {
            return Err(self
                .init_error
                .clone()
                .unwrap_or_else(|| "截帧资源未初始化".to_string()));
        };
        let w = self.region.width as i32;
        let h = self.region.height as i32;

        unsafe {
            let screen_dc = GetDC(None);
            if screen_dc.is_invalid() {
                return Err("获取屏幕 DC 失败".to_string());
            }
            // 不用 CAPTUREBLT：它会连带截取分层窗口（滚动选区边框浮层/工具栏），
            // 导致截图带上蓝色边框和半透明遮罩（"被框住+变暗不清晰"）。
            // 去掉它可排除这些浮层，让滚动截图和区域截图一样干净清晰。
            let blt_result = BitBlt(
                res.mem_dc,
                0,
                0,
                w,
                h,
                screen_dc,
                self.region.x,
                self.region.y,
                SRCCOPY,
            );
            ReleaseDC(None, screen_dc);
            blt_result.map_err(|e| format!("BitBlt 截帧失败: {:?}", e))?;
        }

        // DIB 像素布局为 BGRA，转成 RGBA 并把 Alpha 置 255（GDI 的 alpha 字节未定义）
        let src = unsafe { std::slice::from_raw_parts(res.bits, res.byte_len) };
        let mut out = vec![0u8; res.byte_len];
        for (dst, s) in out.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
            dst[0] = s[2];
            dst[1] = s[1];
            dst[2] = s[0];
            dst[3] = 255;
        }
        Ok((out, self.region.width, self.region.height))
    }
}

unsafe fn create_resources(w: i32, h: i32, byte_len: usize) -> Result<CaptureResources, String> {
    let screen_dc = GetDC(None);
    if screen_dc.is_invalid() {
        return Err("获取屏幕 DC 失败".to_string());
    }
    let mem_dc = CreateCompatibleDC(screen_dc);
    if mem_dc.is_invalid() {
        ReleaseDC(None, screen_dc);
        return Err("创建内存 DC 失败".to_string());
    }

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h, // 自顶向下，bits[0] 为左上像素
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0 as u32,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut c_void = std::ptr::null_mut();
    let bitmap = match CreateDIBSection(
        screen_dc,
        &bmi,
        DIB_RGB_COLORS,
        &mut bits as *mut *mut c_void,
        HANDLE::default(),
        0,
    ) {
        Ok(b) => b,
        Err(e) => {
            ReleaseDC(None, screen_dc);
            let _ = DeleteDC(mem_dc);
            return Err(format!("创建 DIB Section 失败: {:?}", e));
        }
    };
    ReleaseDC(None, screen_dc);

    if bits.is_null() {
        let _ = DeleteObject(bitmap);
        let _ = DeleteDC(mem_dc);
        return Err("DIB Section 像素指针为空".to_string());
    }

    let old = SelectObject(mem_dc, bitmap);
    Ok(CaptureResources {
        mem_dc,
        bitmap,
        old,
        bits: bits as *mut u8,
        byte_len,
    })
}
