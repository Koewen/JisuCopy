//! 玻璃外观参数与运行状态（已移除设置面板，外观固定为默认液态玻璃参数）。

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use tauri::{AppHandle, Emitter, Manager};

// ========== 玻璃参数 ==========

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct GlassSettings {
    /// 通透度 0..1（1 = 完全通透，0 = 纯色调）
    pub clarity: f32,
    /// 模糊强度 0..1
    pub blur: f32,
    /// 折射强度（像素，96 DPI 基准）
    pub refract: f32,
    /// 折射边缘宽度（像素，96 DPI 基准）
    pub edge: f32,
    /// 色散强度 0..0.8
    pub dispersion: f32,
    /// 边缘高光 0..1
    pub highlight: f32,
    /// 外投影强度 0..1
    pub shadow: f32,
    /// 色调颜色 #RRGGBB
    pub tint: String,
    /// 圆角（像素，96 DPI 基准）
    pub radius: f32,
}

impl Default for GlassSettings {
    fn default() -> Self {
        Self::liquid()
    }
}

impl GlassSettings {
    /// 液态预设（Atrium 默认）：通透、强折射与色散，冻结在偏白的高光上
    pub fn liquid() -> Self {
        Self {
            clarity: 0.95,
            blur: 0.35,
            refract: 30.0,
            edge: 24.0,
            dispersion: 0.28,
            highlight: 0.75,
            shadow: 0.30,
            tint: "#FFFFFF".into(),
            radius: 12.0,
        }
    }
}

pub fn valid_hex_color(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 7 && b[0] == b'#' && b[1..].iter().all(|c| c.is_ascii_hexdigit())
}

pub fn parse_tint_rgb(s: &str) -> [f32; 3] {
    if !valid_hex_color(s) {
        return [1.0, 1.0, 1.0];
    }
    let r = u8::from_str_radix(&s[1..3], 16).unwrap_or(255) as f32 / 255.0;
    let g = u8::from_str_radix(&s[3..5], 16).unwrap_or(255) as f32 / 255.0;
    let b = u8::from_str_radix(&s[5..7], 16).unwrap_or(255) as f32 / 255.0;
    [r, g, b]
}

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Settings {
    pub glass: GlassSettings,
    /// 渲染模式：auto（原生折射玻璃）/ solid（纯色兜底）
    pub render_mode: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            glass: GlassSettings::liquid(),
            render_mode: "auto".into(),
        }
    }
}

// ========== 共享状态 ==========

/// 单个窗口的玻璃层状态（供前端初始化时主动查询，避免首帧事件早于监听注册而丢失）
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct GlassState {
    /// 原生玻璃已成功渲染至少一帧
    pub ready: bool,
    /// 已退回纯色兜底
    pub fallback: bool,
    /// 当前自动文字颜色："dark" / "light"
    pub ink: String,
}

pub struct AppState {
    pub app: AppHandle,
    pub settings: RwLock<Settings>,
    /// 设置修改版本号：玻璃线程据此决定是否重建几何
    pub version: AtomicU64,
    /// 各窗口玻璃层状态（key 为窗口标签）
    pub glass: Mutex<HashMap<String, GlassState>>,
}

impl AppState {
    pub fn new(app: AppHandle) -> Arc<Self> {
        Arc::new(Self {
            app,
            settings: RwLock::new(Settings::default()),
            version: AtomicU64::new(1),
            glass: Mutex::new(HashMap::new()),
        })
    }

    pub fn glass_update(&self, label: &str, f: impl FnOnce(&mut GlassState)) {
        let mut map = self.glass.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(label.to_string()).or_default();
        f(entry);
    }

    pub fn glass_state(&self, label: &str) -> GlassState {
        let map = self.glass.lock().unwrap_or_else(|e| e.into_inner());
        map.get(label).cloned().unwrap_or_default()
    }

    pub fn emit<T: Serialize + Clone>(&self, window_label: &str, event: &str, payload: T) {
        if let Some(win) = self.app.get_webview_window(window_label) {
            let _ = win.emit(event, payload);
        }
    }

    #[allow(dead_code)]
    pub fn bump_version(&self) {
        self.version.fetch_add(1, Ordering::SeqCst);
    }
}

// ========== Tauri 命令 ==========

#[tauri::command]
pub fn get_glass_state(state: tauri::State<'_, Arc<AppState>>, label: String) -> GlassState {
    state.glass_state(&label)
}