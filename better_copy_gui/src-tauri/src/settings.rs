//! 设置存储与 Tauri 命令：玻璃参数、主题、自启动与桌面快捷方式。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, RwLock};
use tauri::{AppHandle, Emitter, Manager, State};

#[cfg(windows)]
use std::os::windows::process::CommandExt;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

// ========== 玻璃参数 ==========

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct GlassSettings {
    /// 预设：liquid（液态）/ frosted（磨砂）/ custom（自定义）
    pub preset: String,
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
            preset: "liquid".into(),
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

    /// 磨砂预设：高模糊、低折射，安静的浅色毛玻璃
    pub fn frosted() -> Self {
        Self {
            preset: "frosted".into(),
            clarity: 0.75,
            blur: 1.00,
            refract: 6.0,
            edge: 10.0,
            dispersion: 0.04,
            highlight: 0.45,
            shadow: 0.30,
            tint: "#F5F5FA".into(),
            radius: 12.0,
        }
    }
}

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Settings {
    pub glass: GlassSettings,
    /// 主题：system（跟随系统）/ light（浅色）/ dark（深色）
    pub theme: String,
    /// 文字颜色随玻璃背后的明暗自动切换
    pub auto_ink: bool,
    /// 渲染模式：auto（自动：原生折射玻璃）/ solid（纯色兜底）
    pub render_mode: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            glass: GlassSettings::liquid(),
            theme: "system".into(),
            auto_ink: true,
            render_mode: "auto".into(),
        }
    }
}

impl Settings {
    pub fn clamp(&mut self) {
        let g = &mut self.glass;
        g.clarity = g.clarity.clamp(0.0, 1.0);
        g.blur = g.blur.clamp(0.0, 1.0);
        g.refract = g.refract.clamp(0.0, 80.0);
        g.edge = g.edge.clamp(0.0, 64.0);
        g.dispersion = g.dispersion.clamp(0.0, 0.8);
        g.highlight = g.highlight.clamp(0.0, 1.0);
        g.shadow = g.shadow.clamp(0.0, 1.0);
        g.radius = g.radius.clamp(8.0, 28.0);
        if !valid_hex_color(&g.tint) {
            g.tint = "#FFFFFF".into();
        }
        if !matches!(g.preset.as_str(), "liquid" | "frosted" | "custom") {
            g.preset = "custom".into();
        }
        if !matches!(self.theme.as_str(), "system" | "light" | "dark") {
            self.theme = "system".into();
        }
        if !matches!(self.render_mode.as_str(), "auto" | "solid") {
            self.render_mode = "auto".into();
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

// ========== 共享状态 ==========

use std::collections::HashMap;
use std::sync::Mutex;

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
    /// 设置修改版本号：玻璃线程据此决定是否重绘
    pub version: AtomicU64,
    /// 各窗口玻璃层状态（key 为主窗口/设置窗口的标签）
    pub glass: Mutex<HashMap<String, GlassState>>,
}

impl AppState {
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

    /// 保存并广播新设置
    pub fn apply(&self, next: Settings) -> Settings {
        let mut s = next;
        s.clamp();
        save_settings(&self.app, &s);
        {
            let mut guard = self.settings.write().unwrap_or_else(|e| e.into_inner());
            *guard = s.clone();
        }
        self.version.fetch_add(1, Ordering::SeqCst);
        let _ = self.app.emit("settings-changed", s.clone());
        s
    }
}

use std::sync::atomic::Ordering;

pub fn config_path(app: &AppHandle) -> Option<PathBuf> {
    app.path().app_config_dir().ok().map(|d| d.join("settings.json"))
}

pub fn load_settings(app: &AppHandle) -> Settings {
    if let Some(p) = config_path(app) {
        if let Ok(txt) = fs::read_to_string(&p) {
            if let Ok(s) = serde_json::from_str::<Settings>(&txt) {
                return s;
            }
        }
    }
    Settings::default()
}

pub fn save_settings(app: &AppHandle, s: &Settings) {
    if let Some(p) = config_path(app) {
        if let Some(dir) = p.parent() {
            let _ = fs::create_dir_all(dir);
        }
        if let Ok(txt) = serde_json::to_string_pretty(s) {
            let tmp = p.with_extension("json.tmp");
            if fs::write(&tmp, txt).is_ok() {
                let _ = fs::rename(&tmp, &p);
            }
        }
    }
}

fn merge_json(base: &mut Value, patch: &Value) {
    if let (Value::Object(b), Value::Object(p)) = (base, patch) {
        for (k, v) in p {
            match b.get_mut(k) {
                Some(bv) if bv.is_object() && v.is_object() => merge_json(bv, v),
                _ => {
                    b.insert(k.clone(), v.clone());
                }
            }
        }
    }
}

// ========== Tauri 命令 ==========

#[tauri::command]
pub fn get_glass_state(state: State<'_, Arc<AppState>>, label: String) -> GlassState {
    state.glass_state(&label)
}

#[tauri::command]
pub fn get_settings(state: State<'_, Arc<AppState>>) -> Settings {
    state.settings.read().unwrap_or_else(|e| e.into_inner()).clone()
}

#[tauri::command]
pub fn update_settings(state: State<'_, Arc<AppState>>, patch: Value) -> Settings {
    let current = state.settings.read().unwrap_or_else(|e| e.into_inner()).clone();
    let mut base = serde_json::to_value(&current).unwrap_or(Value::Null);
    merge_json(&mut base, &patch);
    let next: Settings = serde_json::from_value(base).unwrap_or(current);
    state.apply(next)
}

#[tauri::command]
pub fn reset_settings(state: State<'_, Arc<AppState>>) -> Settings {
    state.apply(Settings::default())
}

#[tauri::command]
pub fn open_settings(app: AppHandle) {
    crate::show_settings_window(&app);
}

#[tauri::command]
pub fn close_settings(app: AppHandle) {
    if let Some(w) = app.get_webview_window("settings") {
        let _ = w.hide();
    }
}

#[tauri::command]
pub fn preview_main_window(app: AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        crate::position_on_active_monitor(&w);
        let _ = w.show();
        let w2 = w.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(4000));
            let _ = w2.hide();
        });
    }
}

#[tauri::command]
pub fn rebuild_desktop_shortcut() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| format!("获取程序路径失败：{}", e))?;
    let exe_str = exe.to_string_lossy().replace('\'', "''");
    let dir_str = exe
        .parent()
        .map(|p| p.to_string_lossy().replace('\'', "''"))
        .unwrap_or_default();
    let script = format!(
        "$ws = New-Object -ComObject WScript.Shell\r\n\
         $desk = [Environment]::GetFolderPath('Desktop')\r\n\
         $lnk = $ws.CreateShortcut((Join-Path $desk 'BetterCopy 设置.lnk'))\r\n\
         $lnk.TargetPath = '{exe}'\r\n\
         $lnk.Arguments = '--settings'\r\n\
         $lnk.WorkingDirectory = '{dir}'\r\n\
         $lnk.IconLocation = '{exe},0'\r\n\
         $lnk.Description = 'BetterCopy 设置'\r\n\
         $lnk.Save()\r\n\
         Write-Output $desk",
        exe = exe_str,
        dir = dir_str
    );
    let mut cmd = Command::new("powershell");
    cmd.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", &script]);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let out = cmd.output().map_err(|e| format!("调用 PowerShell 失败：{}", e))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

fn run_powershell(script: &str) -> Result<String, String> {
    let mut cmd = Command::new("powershell");
    cmd.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", script]);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let out = cmd.output().map_err(|e| format!("调用 PowerShell 失败：{}", e))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

#[tauri::command]
pub fn get_autostart() -> bool {
    match run_powershell("(Get-ScheduledTask -TaskName 'BetterCopy Autostart' -ErrorAction Stop).State.ToString()") {
        Ok(s) => !s.eq_ignore_ascii_case("Disabled"),
        Err(_) => false,
    }
}

#[tauri::command]
pub fn set_autostart(enabled: bool) -> Result<bool, String> {
    let script = if enabled {
        "Enable-ScheduledTask -TaskName 'BetterCopy Autostart' | Out-Null; Write-Output 'ok'"
    } else {
        "Disable-ScheduledTask -TaskName 'BetterCopy Autostart' | Out-Null; Write-Output 'ok'"
    };
    run_powershell(script).map(|_| enabled)
}