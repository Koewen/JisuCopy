//! 原生实时折射玻璃表面：为每个 Tauri 窗口维护一个点击穿透的分层玻璃窗口，
//! 位于目标窗口正后方，采样其背后的屏幕内容做折射/模糊/色散后提交显示。
//! 性能策略：目标隐藏时 0 帧；静止时按 capture_ms 低频采样；背景未变化且参数未变时跳过重绘。

use super::shader::{self, GeomCache, RenderParams};
use super::win32::*;
use crate::settings::{parse_tint_rgb, AppState};
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

pub struct SurfaceSpec {
    pub label: &'static str,
    pub title: &'static str,
    pub capture_ms: u64,
}

pub fn spawn_surface(state: Arc<AppState>, spec: SurfaceSpec) {
    let name = format!("glass-{}", spec.label);
    let _ = std::thread::Builder::new()
        .name(name)
        .spawn(move || run_surface(state, spec));
}

// ========== DIB 缓冲 ==========

struct Dib {
    dc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u32,
    w: usize,
    h: usize,
}

impl Dib {
    unsafe fn create(w: usize, h: usize) -> Option<Self> {
        if w == 0 || h == 0 {
            return None;
        }
        let screen = GetDC(null_mut());
        if screen.is_null() {
            return None;
        }
        let dc = CreateCompatibleDC(screen);
        if dc.is_null() {
            ReleaseDC(null_mut(), screen);
            return None;
        }
        let mut bmi = BITMAPINFO::default();
        bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w as i32;
        bmi.bmiHeader.biHeight = -(h as i32); // top-down
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;
        let mut bits: *mut c_void = null_mut();
        let bmp = CreateDIBSection(screen, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        ReleaseDC(null_mut(), screen);
        if bmp.is_null() || bits.is_null() {
            let _ = DeleteDC(dc);
            return None;
        }
        let old = SelectObject(dc, bmp);
        Some(Dib {
            dc,
            bmp,
            old,
            bits: bits as *mut u32,
            w,
            h,
        })
    }
}

impl Drop for Dib {
    fn drop(&mut self) {
        unsafe {
            if !self.dc.is_null() {
                if !self.bmp.is_null() {
                    SelectObject(self.dc, self.old);
                    DeleteObject(self.bmp);
                }
                DeleteDC(self.dc);
            }
        }
    }
}

// ========== 玻璃窗口 ==========

static CLASS_REGISTER: Once = Once::new();

unsafe extern "system" fn glass_proc(
    hwnd: HWND,
    msg: UINT,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

unsafe fn create_glass_window() -> HWND {
    let class_w = wide("BetterCopyGlass");
    let hinst = GetModuleHandleW(null());
    let wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        style: 0,
        lpfnWndProc: Some(glass_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinst,
        hIcon: null_mut(),
        hCursor: null_mut(),
        hbrBackground: null_mut(),
        lpszMenuName: null(),
        lpszClassName: class_w.as_ptr(),
        hIconSm: null_mut(),
    };
    CLASS_REGISTER.call_once(|| unsafe {
        RegisterClassExW(&wc);
    });
    let ex = WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
    CreateWindowExW(
        ex,
        class_w.as_ptr(),
        class_w.as_ptr(),
        WS_POPUP,
        0,
        0,
        1,
        1,
        null_mut(),
        null_mut(),
        hinst,
        null_mut(),
    )
}

// ========== 目标窗口查找 ==========

struct SearchData {
    pid: u32,
    title: *const u16,
    tlen: usize,
    found: HWND,
}

unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let data = &mut *(lparam as *mut SearchData);
    if !data.found.is_null() {
        return 0;
    }
    let mut pid: DWORD = 0;
    GetWindowThreadProcessId(hwnd, &mut pid);
    if pid != data.pid {
        return 1;
    }
    let mut cname = [0u16; 64];
    let cn = GetClassNameW(hwnd, cname.as_mut_ptr(), cname.len() as i32);
    if cn <= 0 {
        return 1;
    }
    let cname_s = String::from_utf16_lossy(&cname[..cn as usize]);
    if !cname_s.to_ascii_lowercase().contains("tauri") {
        return 1;
    }
    let mut buf = [0u16; 128];
    let tn = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
    if tn <= 0 || data.tlen == 0 {
        return 1;
    }
    if tn as usize == data.tlen {
        let title = std::slice::from_raw_parts(data.title, data.tlen);
        if &buf[..data.tlen] == title {
            data.found = hwnd;
            return 0;
        }
    }
    1
}

fn find_target(pid: u32, title_w: &[u16]) -> HWND {
    let mut data = SearchData {
        pid,
        title: title_w.as_ptr(),
        tlen: title_w.len().saturating_sub(1),
        found: null_mut(),
    };
    unsafe {
        EnumWindows(enum_proc, &mut data as *mut SearchData as LPARAM);
    }
    data.found
}

// ========== 主循环 ==========

fn report_fallback(state: &AppState, label: &'static str) {
    state.glass_update(label, |g| {
        g.fallback = true;
        g.ready = false;
    });
    state.emit::<serde_json::Value>(label, "glass-fallback", serde_json::Value::Null);
}

fn report_ready(state: &AppState, label: &'static str) {
    state.glass_update(label, |g| {
        g.ready = true;
        g.fallback = false;
    });
    state.emit::<serde_json::Value>(label, "glass-ready", serde_json::Value::Null);
}

fn report_ink(state: &AppState, label: &'static str, ink: &str) {
    state.glass_update(label, |g| g.ink = ink.to_string());
    state.emit(label, "glass-ink", ink.to_string());
}

unsafe fn read_raw(cap: &Dib, raw: &mut Vec<[f32; 3]>) {
    let n = cap.w * cap.h;
    raw.resize(n, [0.0; 3]);
    let ptr = cap.bits;
    let inv = 1.0f32 / 255.0;
    for i in 0..n {
        let p = *ptr.add(i);
        let r = ((p >> 16) & 0xFF) as f32 * inv;
        let g = ((p >> 8) & 0xFF) as f32 * inv;
        let b = (p & 0xFF) as f32 * inv;
        raw[i] = [r, g, b];
    }
}

/// 抓取失败时的合成渐变（深蓝到靛紫），保证玻璃仍有可见内容
fn synthetic_fill(raw: &mut Vec<[f32; 3]>, w: usize, h: usize, seed: u64) {
    raw.resize(w * h, [0.0; 3]);
    let phase = (seed % 360) as f32 * 0.01745;
    for y in 0..h {
        let fy = y as f32 / h as f32;
        for x in 0..w {
            let fx = x as f32 / w as f32;
            let r = 0.10 + 0.16 * (fx * 3.1 + phase).sin().abs();
            let g = 0.13 + 0.18 * (fy * 2.7 + 0.6).sin().abs();
            let b = 0.22 + 0.30 * ((fx + fy) * 1.9).sin().abs();
            raw[y * w + x] = [r, g, b];
        }
    }
}

/// 稀疏校验和：用于判断背景在两次采样之间是否真的变化
fn checksum_of(raw: &[[f32; 3]]) -> u64 {
    let mut hash: u64 = 1469598103934665603;
    let step = 29usize;
    let mut i = 0usize;
    while i < raw.len() {
        let c = raw[i];
        let r = (c[0] * 255.0) as u64 & 0xFF;
        let g = (c[1] * 255.0) as u64 & 0xFF;
        let b = (c[2] * 255.0) as u64 & 0xFF;
        hash ^= r << 16 | g << 8 | b;
        hash = hash.wrapping_mul(1099511628211);
        i += step;
    }
    hash
}

fn run_surface(state: Arc<AppState>, spec: SurfaceSpec) {
    unsafe {
        let hwnd = create_glass_window();
        if hwnd.is_null() {
            report_fallback(&state, spec.label);
            return;
        }
        let pid = GetCurrentProcessId();
        let title_w = wide(spec.title);

        let mut target: HWND = null_mut();
        let mut shown = false;
        let mut geom: Option<GeomCache> = None;
        let mut frame_dib: Option<Dib> = None;
        let mut cap_dib: Option<Dib> = None;
        let mut cur_w = 0usize;
        let mut cur_h = 0usize;
        let mut cur_radius = -1.0f32;
        let mut dirty = true;
        let mut last_capture = Instant::now() - Duration::from_secs(5);
        let mut last_version = u64::MAX;
        let mut last_rect = (i32::MIN, i32::MIN, 0, 0);
        let mut checksum: u64 = 0;
        let mut last_ink = "";
        let mut announced_ready = false;
        let mut in_fallback = false;

        let mut raw: Vec<[f32; 3]> = Vec::new();
        let mut blurred: Vec<[f32; 3]> = Vec::new();
        let mut frame_out: Vec<u32> = Vec::new();

        loop {
            // 处理本线程窗口消息
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            // 查找目标窗口（缓存，目标失效时重找）
            if target.is_null() || IsWindow(target) == 0 {
                target = find_target(pid, &title_w);
                if target.is_null() {
                    if shown {
                        ShowWindow(hwnd, SW_HIDE);
                        shown = false;
                    }
                    Sleep(60);
                    continue;
                }
                dirty = true;
                last_rect = (i32::MIN, i32::MIN, 0, 0);
            }

            // 目标窗口隐藏或最小化：玻璃窗口一并隐藏，零渲染开销
            if IsWindowVisible(target) == 0 || IsIconic(target) != 0 {
                if shown {
                    ShowWindow(hwnd, SW_HIDE);
                    shown = false;
                }
                Sleep(40);
                continue;
            }

            // 目标窗口位置
            let mut rect = RECT::default();
            if GetWindowRect(target, &mut rect) == 0 {
                Sleep(40);
                continue;
            }
            let mut dpi = GetDpiForWindow(target);
            if dpi == 0 {
                dpi = 96;
            }
            let scale = (dpi as f32 / 96.0).clamp(1.0, 4.0);
            let tw = (rect.right - rect.left).max(1);
            let th = (rect.bottom - rect.top).max(1);
            let margin = (16.0 * scale).round() as i32;
            let bw = tw as usize + margin as usize * 2;
            let bh = th as usize + margin as usize * 2;
            let gx = rect.left - margin;
            let gy = rect.top - margin;

            // 读取设置快照
            let version = state.version.load(Ordering::SeqCst);
            let (render_mode, glass_cfg) = {
                let s = state.settings.read().unwrap_or_else(|e| e.into_inner());
                (s.render_mode.clone(), s.glass.clone())
            };

            // 纯色兜底模式：隐藏玻璃层，让网页层自己画底色
            if render_mode == "solid" {
                if shown {
                    ShowWindow(hwnd, SW_HIDE);
                    shown = false;
                }
                if !in_fallback {
                    in_fallback = true;
                    announced_ready = false;
                    report_fallback(&state, spec.label);
                }
                Sleep(160);
                continue;
            }

            // 尺寸变化：重建帧缓冲与抓取缓冲
            let size_changed = cur_w != bw || cur_h != bh;
            if size_changed {
                frame_dib = None;
                cap_dib = None;
                frame_dib = Dib::create(bw, bh);
                cap_dib = Dib::create(bw, bh);
                if frame_dib.is_none() || cap_dib.is_none() {
                    if shown {
                        ShowWindow(hwnd, SW_HIDE);
                        shown = false;
                    }
                    if !in_fallback {
                        in_fallback = true;
                        report_fallback(&state, spec.label);
                    }
                    Sleep(500);
                    continue;
                }
                cur_w = bw;
                cur_h = bh;
                dirty = true;
            }

            let radius_px = (glass_cfg.radius * scale).clamp(0.0, 64.0);
            let radius_changed = (cur_radius - radius_px).abs() > 0.01;
            if size_changed || radius_changed || version != last_version {
                let edge_px = (glass_cfg.edge * scale).max(1.0);
                geom = Some(shader::build_geometry(
                    bw,
                    bh,
                    radius_px,
                    margin as f32,
                    glass_cfg.shadow,
                    edge_px,
                ));
                cur_radius = radius_px;
                dirty = true;
            }
            last_version = version;

            // 位置/尺寸/Z 序同步：玻璃窗口紧贴在目标窗口之后（下方）
            let moved = last_rect != (gx, gy, bw as i32, bh as i32);
            let now = Instant::now();
            let interval = Duration::from_millis(spec.capture_ms.max(100));
            let due = dirty || now.duration_since(last_capture) >= interval;

            if moved || !shown {
                SetWindowPos(
                    hwnd,
                    target,
                    gx,
                    gy,
                    bw as i32,
                    bh as i32,
                    SWP_NOACTIVATE,
                );
                last_rect = (gx, gy, bw as i32, bh as i32);
                if !shown {
                    ShowWindow(hwnd, SW_SHOWNA);
                    shown = true;
                }
                dirty = true;
            } else if due {
                // 周期性重排 Z 序，防止目标窗口被激活后脱离
                SetWindowPos(
                    hwnd,
                    target,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }

            if !due {
                Sleep(12);
                continue;
            }
            last_capture = now;

            // 1) 抓取屏幕区域（SRCCOPY 不带 CAPTUREBLT：分层玻璃窗口自动被排除在捕获之外）
            let captured;
            {
                let cap = match cap_dib.as_ref() {
                    Some(c) => c,
                    None => {
                        Sleep(50);
                        continue;
                    }
                };
                let screen = GetDC(null_mut());
                if screen.is_null() {
                    synthetic_fill(&mut raw, bw, bh, version);
                    captured = false;
                } else {
                    let ok = BitBlt(cap.dc, 0, 0, bw as i32, bh as i32, screen, gx, gy, SRCCOPY);
                    ReleaseDC(null_mut(), screen);
                    if ok == 0 {
                        synthetic_fill(&mut raw, bw, bh, version);
                        captured = false;
                    } else {
                        GdiFlush();
                        read_raw(cap, &mut raw);
                        captured = true;
                    }
                }
            }

            // 2) 背景未变化且参数未变：跳过着色
            let sum = checksum_of(&raw);
            if !dirty && captured && sum == checksum {
                continue;
            }
            checksum = sum;

            // 3) 模糊
            let blur_r = (glass_cfg.blur * 22.0 * scale).round() as usize;
            if blur_r > 0 {
                blurred = shader::box_blur(&raw, bw, bh, blur_r);
            } else {
                blurred.clear();
                blurred.extend_from_slice(&raw);
            }

            // 4) 自动文字颜色：中央区域平均亮度，带滞回（>0.50 深色字，<0.42 浅色字）
            let lum = shader::average_luminance(&raw, bw, bh, margin as usize);
            let ink = if lum > 0.50 {
                "dark"
            } else if lum < 0.42 {
                "light"
            } else if last_ink.is_empty() {
                if lum > 0.46 { "dark" } else { "light" }
            } else {
                last_ink
            };
            if ink != last_ink {
                last_ink = ink;
                report_ink(&state, spec.label, ink);
            }

            // 5) CPU 着色
            let cache = match geom.as_ref() {
                Some(g) => g,
                None => {
                    dirty = true;
                    Sleep(20);
                    continue;
                }
            };
            frame_out.resize(bw * bh, 0);
            let params = RenderParams {
                clarity: glass_cfg.clarity,
                refract_px: glass_cfg.refract * scale,
                dispersion: glass_cfg.dispersion,
                highlight: glass_cfg.highlight,
                shadow: glass_cfg.shadow,
                tint: parse_tint_rgb(&glass_cfg.tint),
            };
            shader::render(cache, &blurred, &params, &mut frame_out);

            // 6) 提交分层窗口
            let frame = match frame_dib.as_ref() {
                Some(f) => f,
                None => continue,
            };
            std::ptr::copy_nonoverlapping(frame_out.as_ptr(), frame.bits, bw * bh);
            GdiFlush();

            let dst_pt = POINT { x: gx, y: gy };
            let src_pt = POINT { x: 0, y: 0 };
            let size = SIZE {
                cx: bw as i32,
                cy: bh as i32,
            };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA,
            };
            let ok = UpdateLayeredWindow(
                hwnd,
                null_mut(),
                &dst_pt,
                &size,
                frame.dc,
                &src_pt,
                0,
                &blend,
                ULW_ALPHA,
            );
            if ok == 0 {
                if shown {
                    ShowWindow(hwnd, SW_HIDE);
                    shown = false;
                }
                if !in_fallback {
                    in_fallback = true;
                    announced_ready = false;
                    report_fallback(&state, spec.label);
                }
                Sleep(300);
                continue;
            }

            if in_fallback {
                in_fallback = false;
            }
            if !announced_ready {
                announced_ready = true;
                report_ready(&state, spec.label);
            }
            dirty = false;
        }
    }
}