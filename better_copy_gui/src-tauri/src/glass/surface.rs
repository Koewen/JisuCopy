//! 原生实时折射玻璃表面：为每个 Tauri 窗口维护一个点击穿透的分层玻璃窗口，
//! 位于目标窗口正后方，以其屏幕位置对应的**桌面壁纸**作为背景做折射/模糊/色散后提交显示。
//!
//! 采样桌面壁纸窗口（Progman，PrintWindow PW_RENDERFULLCONTENT）而不是屏幕 BitBlt：
//! 1. 不会把玻璃窗口或目标窗口自身的内容卷进背景（避免自反馈导致的斜纹与发灰）；
//! 2. 壁纸基本静止，可以低频刷新并缓存，窗口静止时几乎零开销。

use super::shader::{self, GeomCache, RenderParams};
use super::win32::*;
use crate::settings::{parse_tint_rgb, AppState, GlassSettings};
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

pub struct SurfaceSpec {
    pub label: &'static str,
    pub title: &'static str,
    /// 壁纸刷新间隔（毫秒）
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

// ========== 桌面壁纸快照 ==========

struct Wallpaper {
    dib: Dib,
    left: i32,
    top: i32,
    ok: bool,
}

/// 抓取桌面壁纸窗口（Progman）到快照；失败返回 false（调用方用合成渐变兜底）
unsafe fn capture_wallpaper(slot: &mut Option<Wallpaper>) -> bool {
    let cls = wide("Progman");
    let prog = FindWindowExW(null_mut(), null_mut(), cls.as_ptr(), null());
    if prog.is_null() {
        return false;
    }
    let mut rect = RECT::default();
    if GetWindowRect(prog, &mut rect) == 0 {
        return false;
    }
    let w = (rect.right - rect.left).max(1) as usize;
    let h = (rect.bottom - rect.top).max(1) as usize;
    let need_new = match slot {
        Some(wp) => wp.dib.w != w || wp.dib.h != h,
        None => true,
    };
    if need_new {
        match Dib::create(w, h) {
            Some(d) => {
                *slot = Some(Wallpaper {
                    dib: d,
                    left: rect.left,
                    top: rect.top,
                    ok: false,
                });
            }
            None => return false,
        }
    }
    let wp = match slot.as_mut() {
        Some(x) => x,
        None => return false,
    };
    wp.left = rect.left;
    wp.top = rect.top;
    // 清空缓冲，避免 PrintWindow 失败时残留旧画面被误判为有效壁纸
    std::ptr::write_bytes(wp.dib.bits, 0, w * h);
    let ok = PrintWindow(prog, wp.dib.dc, PW_RENDERFULLCONTENT) != 0;
    if ok {
        GdiFlush();
    }
    wp.ok = ok;
    ok
}

/// 壁纸像素的稀疏校验和：用于判断壁纸是否真的变化（全黑视为无效，返回 0）
fn wallpaper_checksum(wp: &Wallpaper) -> u64 {
    let n = wp.dib.w * wp.dib.h;
    let mut hash: u64 = 1469598103934665603;
    let step = 97usize;
    let mut nonzero = false;
    let mut i = 0usize;
    unsafe {
        while i < n {
            let p = *wp.dib.bits.add(i);
            if p & 0x00FF_FFFF != 0 {
                nonzero = true;
            }
            hash ^= p as u64;
            hash = hash.wrapping_mul(1099511628211);
            i += step;
        }
    }
    if nonzero {
        hash
    } else {
        0
    }
}

/// 从壁纸快照中裁剪出玻璃缓冲对应的区域（屏幕坐标 → 壁纸快照坐标，越界时夹取到边缘）
fn sample_wallpaper(wp: &Wallpaper, gx: i32, gy: i32, bw: usize, bh: usize, out: &mut Vec<[f32; 3]>) {
    out.resize(bw * bh, [0.0; 3]);
    let w = wp.dib.w as i64;
    let h = wp.dib.h as i64;
    let left = wp.left as i64;
    let top = wp.top as i64;
    let inv = 1.0f32 / 255.0;
    unsafe {
        let bits = wp.dib.bits;
        for y in 0..bh {
            let wy = (gy as i64 + y as i64 - top).clamp(0, h - 1) as usize;
            let row = bits.add(wy * wp.dib.w);
            let dst = &mut out[y * bw..(y + 1) * bw];
            for x in 0..bw {
                let wx = (gx as i64 + x as i64 - left).clamp(0, w - 1) as usize;
                let p = *row.add(wx);
                let r = ((p >> 16) & 0xFF) as f32 * inv;
                let g = ((p >> 8) & 0xFF) as f32 * inv;
                let b = (p & 0xFF) as f32 * inv;
                dst[x] = [r, g, b];
            }
        }
    }
}

/// 壁纸抓取失败时的合成渐变（柔和的蓝 — 紫 — 青过渡），保证玻璃仍有通透的底色
fn synthetic_fill(raw: &mut Vec<[f32; 3]>, w: usize, h: usize, seed: u64) {
    raw.resize(w * h, [0.0; 3]);
    let phase = (seed % 360) as f32 * 0.01745;
    for y in 0..h {
        let fy = y as f32 / h.max(1) as f32;
        for x in 0..w {
            let fx = x as f32 / w.max(1) as f32;
            let r = 0.16 + 0.12 * (fx * 2.6 + phase).sin().abs();
            let g = 0.24 + 0.16 * (fy * 2.2 + 0.6).sin().abs();
            let b = 0.36 + 0.22 * ((fx + fy) * 1.7).sin().abs();
            raw[y * w + x] = [r, g, b];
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

// ========== 状态上报 ==========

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

// ========== 主循环 ==========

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
        let mut wp_slot: Option<Wallpaper> = None;
        let mut wp_hash: u64 = 0;
        let mut cur_w = 0usize;
        let mut cur_h = 0usize;
        let mut cur_radius = -1.0f32;
        let mut dirty = true;
        let mut last_refresh = Instant::now() - Duration::from_secs(30);
        let mut last_version = u64::MAX;
        let mut last_rect = (i32::MIN, i32::MIN, 0, 0);
        let mut last_ink = "";
        let mut announced_ready = false;
        let mut in_fallback = false;
        // 缓存设置，只在版本号变化时重新读取与克隆，避免拖动时每帧分配
        let mut cfg_solid = false;
        let mut cfg = GlassSettings::default();
        // 最近一次移动时间：拖动中加快轮询与出帧节奏
        let mut last_move = Instant::now() - Duration::from_secs(5);

        let mut raw: Vec<[f32; 3]> = Vec::new();
        let mut blurred: Vec<[f32; 3]> = Vec::new();
        let mut blur_tmp: Vec<[f32; 3]> = Vec::new();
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
                Sleep(50);
                continue;
            }

            // 目标窗口位置与 DPI 缩放
            let mut rect = RECT::default();
            if GetWindowRect(target, &mut rect) == 0 {
                Sleep(50);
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

            // 读取设置：版本号变化时才读取并克隆
            let version = state.version.load(Ordering::SeqCst);
            let version_changed = version != last_version;
            if version_changed {
                let s = state.settings.read().unwrap_or_else(|e| e.into_inner());
                cfg_solid = s.render_mode == "solid";
                cfg = s.glass.clone();
            }

            // 纯色兜底模式：隐藏玻璃层，让网页层自己画底色
            if cfg_solid {
                if shown {
                    ShowWindow(hwnd, SW_HIDE);
                    shown = false;
                }
                if !in_fallback {
                    in_fallback = true;
                    announced_ready = false;
                    report_fallback(&state, spec.label);
                }
                Sleep(200);
                continue;
            }

            // 尺寸变化：重建帧缓冲
            let size_changed = cur_w != bw || cur_h != bh;
            if size_changed {
                frame_dib = None;
                frame_dib = Dib::create(bw, bh);
                if frame_dib.is_none() {
                    if shown {
                        ShowWindow(hwnd, SW_HIDE);
                        shown = false;
                    }
                    if !in_fallback {
                        in_fallback = true;
                        announced_ready = false;
                        report_fallback(&state, spec.label);
                    }
                    Sleep(500);
                    continue;
                }
                cur_w = bw;
                cur_h = bh;
                dirty = true;
            }

            let radius_px = (cfg.radius * scale).clamp(0.0, 64.0);
            let radius_changed = (cur_radius - radius_px).abs() > 0.01;
            if size_changed || radius_changed || version_changed {
                let edge_px = (cfg.edge * scale).max(1.0);
                geom = Some(shader::build_geometry(
                    bw,
                    bh,
                    radius_px,
                    margin as f32,
                    cfg.shadow,
                    edge_px,
                ));
                cur_radius = radius_px;
                dirty = true;
            }
            last_version = version;

            // 位置/尺寸/Z 序同步：玻璃窗口紧贴在目标窗口之后（下方）
            let moved = last_rect != (gx, gy, bw as i32, bh as i32);
            if moved || !shown {
                SetWindowPos(hwnd, target, gx, gy, bw as i32, bh as i32, SWP_NOACTIVATE);
                last_rect = (gx, gy, bw as i32, bh as i32);
                if !shown {
                    ShowWindow(hwnd, SW_SHOWNA);
                    shown = true;
                }
                if moved {
                    last_move = Instant::now();
                }
                dirty = true;
            }
            // 拖动/移动中保持快速轮询（约 3ms），静止后回到低频（24ms）
            let moving = last_move.elapsed() < Duration::from_millis(300);
            let idle_sleep_ms: u64 = if moving { 3 } else { 24 };

            // 壁纸快照：低频刷新（壁纸基本静止），移动过程中推迟以免卡顿
            let now = Instant::now();
            let refresh_ms = spec.capture_ms.max(500);
            if !moving && now.duration_since(last_refresh) >= Duration::from_millis(refresh_ms) {
                last_refresh = now;
                let ok = capture_wallpaper(&mut wp_slot);
                let mut hash = 0u64;
                if ok {
                    if let Some(wp) = wp_slot.as_ref() {
                        if wp.ok {
                            hash = wallpaper_checksum(wp);
                        }
                    }
                }
                if hash != wp_hash {
                    wp_hash = hash;
                    dirty = true;
                } else if !dirty {
                    // 壁纸没变化：跳过重绘，保持低占用
                    Sleep(idle_sleep_ms as u32);
                    continue;
                }
            } else if !dirty {
                Sleep(idle_sleep_ms as u32);
                continue;
            }

            // 还没拿到壁纸快照时先抓一次
            if wp_slot.is_none() {
                capture_wallpaper(&mut wp_slot);
                if let Some(wp) = wp_slot.as_ref() {
                    if wp.ok {
                        wp_hash = wallpaper_checksum(wp);
                    }
                }
            }

            // 从壁纸快照裁剪当前玻璃区域；抓取失败用合成渐变
            let have_wallpaper = match wp_slot.as_ref() {
                Some(wp) if wp.ok => {
                    sample_wallpaper(wp, gx, gy, bw, bh, &mut raw);
                    true
                }
                _ => false,
            };
            if !have_wallpaper {
                synthetic_fill(&mut raw, bw, bh, version);
            }

            // 模糊（半径与“模糊强度”成正比，默认只做轻微柔化以保持通透）
            let blur_r = (cfg.blur * 8.0 * scale).round() as usize;
            shader::box_blur_into(&raw, bw, bh, blur_r, &mut blurred, &mut blur_tmp);

            // 自动文字颜色：窗口中央区域平均亮度，带滞回（>0.50 深色字，<0.42 浅色字）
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

            // CPU 着色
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
                clarity: cfg.clarity,
                refract_px: cfg.refract * scale,
                edge_px: (cfg.edge * scale).max(1.0),
                dispersion: cfg.dispersion,
                highlight: cfg.highlight,
                shadow: cfg.shadow,
                tint: parse_tint_rgb(&cfg.tint),
            };
            shader::render(cache, &blurred, &params, &mut frame_out);

            // 提交分层窗口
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