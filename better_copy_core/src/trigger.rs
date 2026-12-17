use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;

use windows::core::{Interface, PCWSTR, GUID, VARIANT};
use windows::Win32::Foundation::{
    HWND, LPARAM, WPARAM, LRESULT, HGLOBAL
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, IServiceProvider,
    COINIT_APARTMENTTHREADED
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    RegisterClassW, TranslateMessage, WNDCLASSW, HWND_MESSAGE,
    WM_HOTKEY, WM_USER, GetForegroundWindow, GetClassNameW,
    GetWindowThreadProcessId, PostMessageW, GetMessageW,
    WINEVENT_OUTOFCONTEXT, EVENT_SYSTEM_FOREGROUND, MSG,
    GetGUIThreadInfo, GUITHREADINFO
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey,
    SendInput, INPUT, KEYBDINPUT,
    MOD_CONTROL, MOD_SHIFT, VIRTUAL_KEY, KEYBD_EVENT_FLAGS, INPUT_KEYBOARD
};
use windows::Win32::UI::Accessibility::{
    SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK
};
use windows::Win32::UI::Shell::{
    IShellWindows, ShellWindows, IWebBrowserApp, IShellBrowser, IFolderView2,
    IPersistFolder2, SHGetPathFromIDListW, SHGetKnownFolderPath, FOLDERID_Desktop,
    KF_FLAG_DEFAULT, IShellItemArray, IShellItem, SIGDN_FILESYSPATH, SWC_DESKTOP,
    SWFO_NEEDDISPATCH
};
use windows::Win32::System::DataExchange::{
    OpenClipboard, CloseClipboard, GetClipboardData, IsClipboardFormatAvailable,
    RegisterClipboardFormatW
};
use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

/// 顶层浏览器服务接口标识（用于从 Shell 窗口查询资源管理器视图）
const SID_S_TOP_LEVEL_BROWSER: GUID = GUID::from_u128(0x4C96BE40_915C_11CF_99D3_00AA004AE837);
/// 粘贴热键编号
const PASTE_HOTKEY_ID: i32 = 1;
/// 删除热键编号
const DELETE_HOTKEY_ID: i32 = 2;
/// 自定义消息：重新注册热键
const MSG_RE_REGISTER: u32 = WM_USER + 1;
/// 桌面对应的虚拟目录编号
const CSIDL_DESKTOP: i32 = 0;

/// 热路径日志为可选项（设置环境变量 BETTERCOPY_DEBUG=1 才输出），
/// 让常驻守护进程保持安静，避免每次事件都做格式化与控制台输出开销。
fn trace(msg: &str) {
    if std::env::var_os("BETTERCOPY_DEBUG").is_some() {
        println!("{}", msg);
    }
}

thread_local! {
    static PASTE_REGISTERED: std::cell::Cell<bool> = std::cell::Cell::new(false);
    static DELETE_REGISTERED: std::cell::Cell<bool> = std::cell::Cell::new(false);
    static WINDOW_HWND: std::cell::Cell<HWND> = std::cell::Cell::new(HWND::default());
}

/// 剪贴板中的来源路径及其操作类型（复制或剪切）。
#[derive(Debug, Clone)]
pub struct ClipboardSources {
    pub paths: Vec<PathBuf>,
    pub is_move: bool,
}

/// 热键触发的事件类型
#[derive(Debug, Clone)]
pub enum HotkeyEvent {
    /// 粘贴事件：携带剪贴板来源路径与解析出的目标目录
    Paste {
        clipboard: ClipboardSources,
        destination: PathBuf,
    },
    /// 删除事件：携带资源管理器中选中的路径列表
    Delete {
        sources: Vec<PathBuf>,
    },
}

/// 读取剪贴板中的 CF_HDROP 文件列表与 Preferred DropEffect（区分复制/剪切）。
pub fn read_clipboard_sources() -> Result<ClipboardSources, String> {
    unsafe {
        if OpenClipboard(None).is_err() {
            return Err("打开剪贴板失败".to_string());
        }

        // 15 号剪贴板格式即 CF_HDROP（文件路径列表）
        let file_format_available = IsClipboardFormatAvailable(15).is_ok();

        if !file_format_available {
            let _ = CloseClipboard();
            return Err("剪贴板中没有文件".to_string());
        }

        let h_drop_data = match GetClipboardData(15) {
            Ok(h) if !h.0.is_null() => h,
            _ => {
                let _ = CloseClipboard();
                return Err("读取剪贴板数据失败".to_string());
            }
        };

        let h_drop = HDROP(h_drop_data.0);
        let count = DragQueryFileW(h_drop, 0xFFFFFFFF, None);
        let mut paths = Vec::with_capacity(count as usize);

        for i in 0..count {
            let len = DragQueryFileW(h_drop, i, None);
            if len > 0 {
                let mut buf = vec![0u16; (len + 1) as usize];
                DragQueryFileW(h_drop, i, Some(&mut buf));
                buf.pop(); // 去掉末尾空终止符
                let path_str = String::from_utf16_lossy(&buf);
                paths.push(PathBuf::from(path_str));
            }
        }

        // 检查 Preferred DropEffect：值为 2 表示剪切（移动），否则为复制
        let mut is_move = false;
        let preferred_format_name: Vec<u16> = "Preferred DropEffect".encode_utf16().chain(std::iter::once(0)).collect();
        let format_id = RegisterClipboardFormatW(PCWSTR(preferred_format_name.as_ptr()));
        if format_id != 0 {
            let effect_format_available = IsClipboardFormatAvailable(format_id).is_ok();

            if effect_format_available {
                if let Ok(h_effect_data) = GetClipboardData(format_id) {
                    if !h_effect_data.0.is_null() {
                        let h_global = HGLOBAL(h_effect_data.0);
                        let ptr = GlobalLock(h_global);
                        if !ptr.is_null() {
                            let effect = *(ptr as *const u32);
                            if effect == 2 {
                                is_move = true;
                            }
                            let _ = GlobalUnlock(h_global);
                        }
                    }
                }
            }
        }

        let _ = CloseClipboard();

        if paths.is_empty() {
            Err("剪贴板中没有找到文件路径".to_string())
        } else {
            Ok(ClipboardSources { paths, is_move })
        }
    }
}

/// 获取当前用户桌面目录的真实路径。
fn get_desktop_path() -> Result<PathBuf, String> {
    unsafe {
        let path = SHGetKnownFolderPath(&FOLDERID_Desktop, KF_FLAG_DEFAULT, None);
        match path {
            Ok(p) => {
                let s = p.to_string().unwrap_or_default();
                windows::Win32::System::Com::CoTaskMemFree(Some(p.as_ptr() as *const _));
                if s.is_empty() {
                    Err("桌面路径为空".to_string())
                } else {
                    Ok(PathBuf::from(s))
                }
            }
            Err(e) => Err(format!("获取桌面路径失败：{}", e)),
        }
    }
}

/// 解析当前前台资源管理器窗口（或桌面）所处的目录路径。
pub fn resolve_active_explorer_path(foreground_hwnd: HWND) -> Result<PathBuf, String> {
    unsafe {
        let mut class_name = [0u16; 256];
        let len = GetClassNameW(foreground_hwnd, &mut class_name);
        if len > 0 {
            let class_str = String::from_utf16_lossy(&class_name[..len as usize]);
            if class_str == "Progman" || class_str == "WorkerW" {
                return get_desktop_path();
            }
        }

        let shell_windows: IShellWindows = match CoCreateInstance(&ShellWindows, None, CLSCTX_ALL) {
            Ok(sw) => sw,
            Err(e) => return Err(format!("创建 ShellWindows 失败：{}", e)),
        };

        let count = match shell_windows.Count() {
            Ok(c) => c,
            Err(e) => return Err(format!("获取资源管理器窗口数量失败：{}", e)),
        };

        for i in 0..count {
            let variant = VARIANT::from(i as i32);
            let dispatch = match shell_windows.Item(&variant) {
                Ok(d) => d,
                Err(_) => continue,
            };

            let web_browser: IWebBrowserApp = match dispatch.cast() {
                Ok(wb) => wb,
                Err(_) => continue,
            };

            let hwnd = match web_browser.HWND() {
                Ok(h) => h,
                Err(_) => continue,
            };

            if hwnd.0 == foreground_hwnd.0 as isize {
                let service_provider: IServiceProvider = web_browser.cast().map_err(|e| format!("转换为服务提供者接口失败：{}", e))?;
                let shell_browser: IShellBrowser = service_provider.QueryService(&SID_S_TOP_LEVEL_BROWSER).map_err(|e| format!("查询顶层浏览器接口失败：{}", e))?;
                let shell_view = shell_browser.QueryActiveShellView().map_err(|e| format!("查询活动视图失败：{}", e))?;
                let folder_view: IFolderView2 = shell_view.cast().map_err(|e| format!("转换为文件夹视图接口失败：{}", e))?;
                let folder = folder_view.GetFolder::<IPersistFolder2>().map_err(|e| format!("获取文件夹接口失败：{}", e))?;

                let pidl = folder.GetCurFolder().map_err(|e| format!("获取当前文件夹标识失败：{}", e))?;

                let mut path_buf = [0u16; 260];
                if SHGetPathFromIDListW(pidl, &mut path_buf).as_bool() {
                    let path_len = path_buf.iter().position(|&x| x == 0).unwrap_or(path_buf.len());
                    let path_str = String::from_utf16_lossy(&path_buf[..path_len]);
                    return Ok(PathBuf::from(path_str));
                } else {
                    return Err("解析资源管理器路径失败".to_string());
                }
            }
        }

        Err("无法确定当前活动的资源管理器窗口路径".to_string())
    }
}

/// 从指定的资源管理器浏览器对象读取当前选中项的路径列表。
fn get_paths_from_browser(web_browser: &IWebBrowserApp) -> Result<Vec<PathBuf>, String> {
    unsafe {
        let service_provider: IServiceProvider = web_browser.cast()
            .map_err(|e| format!("转换为服务提供者接口失败：{}", e))?;
        let shell_browser: IShellBrowser = service_provider.QueryService(&SID_S_TOP_LEVEL_BROWSER)
            .map_err(|e| format!("查询顶层浏览器接口失败：{}", e))?;
        let shell_view = shell_browser.QueryActiveShellView()
            .map_err(|e| format!("查询活动视图失败：{}", e))?;
        let folder_view: IFolderView2 = shell_view.cast()
            .map_err(|e| format!("转换为文件夹视图接口失败：{}", e))?;

        let selection: IShellItemArray = match folder_view.GetSelection(false) {
            Ok(sel) => sel,
            Err(_) => return Ok(Vec::new()),
        };

        let count = selection.GetCount()
            .map_err(|e| format!("获取选中项数量失败：{}", e))?;

        let mut paths = Vec::with_capacity(count as usize);
        for i in 0..count {
            let item: IShellItem = selection.GetItemAt(i)
                .map_err(|e| format!("获取选中项失败：{}", e))?;
            let path_pwstr = item.GetDisplayName(SIGDN_FILESYSPATH)
                .map_err(|e| format!("获取选中项路径失败：{}", e))?;
            let path_str = path_pwstr.to_string().unwrap_or_default();
            windows::Win32::System::Com::CoTaskMemFree(Some(path_pwstr.as_ptr() as *const _));
            if !path_str.is_empty() {
                paths.push(PathBuf::from(path_str));
            }
        }
        Ok(paths)
    }
}

/// 解析前台资源管理器窗口当前选中的文件或文件夹路径。
pub fn resolve_active_explorer_selection(foreground_hwnd: HWND) -> Result<Vec<PathBuf>, String> {
    unsafe {
        let mut class_name = [0u16; 256];
        let len = GetClassNameW(foreground_hwnd, &mut class_name);
        let mut is_desktop = false;
        if len > 0 {
            let class_str = String::from_utf16_lossy(&class_name[..len as usize]);
            if class_str == "Progman" || class_str == "WorkerW" {
                is_desktop = true;
            }
        }

        let shell_windows: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_ALL)
            .map_err(|e| format!("创建 ShellWindows 失败：{}", e))?;

        if is_desktop {
            let mut hwnd_val = 0i32;
            let vt_loc = VARIANT::from(CSIDL_DESKTOP);
            let vt_empty = VARIANT::default();
            // SWC_DESKTOP = 8，SWFO_NEEDDISPATCH = 1
            let dispatch = shell_windows.FindWindowSW(&vt_loc, &vt_empty, SWC_DESKTOP, &mut hwnd_val, SWFO_NEEDDISPATCH)
                .map_err(|e| format!("查找桌面窗口失败：{}", e))?;
            let web_browser: IWebBrowserApp = dispatch.cast()
                .map_err(|e| format!("转换桌面分发对象失败：{}", e))?;
            return get_paths_from_browser(&web_browser);
        }

        let count = shell_windows.Count().map_err(|e| format!("获取资源管理器窗口数量失败：{}", e))?;
        for i in 0..count {
            let variant = VARIANT::from(i as i32);
            let dispatch = match shell_windows.Item(&variant) {
                Ok(d) => d,
                Err(_) => continue,
            };

            let web_browser: IWebBrowserApp = match dispatch.cast() {
                Ok(wb) => wb,
                Err(_) => continue,
            };

            let hwnd = match web_browser.HWND() {
                Ok(h) => h,
                Err(_) => continue,
            };

            if hwnd.0 == foreground_hwnd.0 as isize {
                return get_paths_from_browser(&web_browser);
            }
        }

        Err("无法确定当前活动的资源管理器窗口".to_string())
    }
}

/// 判断指定窗口是否为资源管理器窗口或桌面。
fn is_explorer_or_desktop(hwnd: HWND) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    unsafe {
        let mut class_name = [0u16; 256];
        let len = GetClassNameW(hwnd, &mut class_name);
        if len > 0 {
            let class_str = String::from_utf16_lossy(&class_name[..len as usize]);
            class_str == "CabinetWClass" || class_str == "Progman" || class_str == "WorkerW"
        } else {
            false
        }
    }
}

/// 根据前台窗口动态更新热键注册状态：仅当资源管理器或桌面处于前台时才注册热键。
fn update_hotkey_registration(hwnd: HWND, force_unregister: bool) {
    unsafe {
        let fg = GetForegroundWindow();
        let eligible = !force_unregister && is_explorer_or_desktop(fg);

        PASTE_REGISTERED.with(|reg| {
            let currently_registered = reg.get();
            if eligible && !currently_registered {
                let res = RegisterHotKey(hwnd, PASTE_HOTKEY_ID, MOD_CONTROL | MOD_SHIFT, 0x56); // 'V'
                trace(&format!("【热键】注册粘贴热键，结果={:?}", res));
                if res.is_ok() {
                    reg.set(true);
                }
            } else if !eligible && currently_registered {
                let res = UnregisterHotKey(hwnd, PASTE_HOTKEY_ID);
                trace(&format!("【热键】注销粘贴热键，结果={:?}", res));
                reg.set(false);
            }
        });

        DELETE_REGISTERED.with(|reg| {
            let currently_registered = reg.get();
            if eligible && !currently_registered {
                let res = RegisterHotKey(hwnd, DELETE_HOTKEY_ID, MOD_CONTROL | MOD_SHIFT, 0x2E); // VK_DELETE (0x2E)
                trace(&format!("【热键】注册删除热键，结果={:?}", res));
                if res.is_ok() {
                    reg.set(true);
                }
            } else if !eligible && currently_registered {
                let res = UnregisterHotKey(hwnd, DELETE_HOTKEY_ID);
                trace(&format!("【热键】注销删除热键，结果={:?}", res));
                reg.set(false);
            }
        });
    }
}

/// 判断当前获得焦点的控件是否处于重命名输入框或编辑框中。
fn check_rename_box_focus(foreground_hwnd: HWND) -> bool {
    unsafe {
        let mut process_id = 0u32;
        let thread_id = GetWindowThreadProcessId(foreground_hwnd, Some(&mut process_id));
        if thread_id == 0 {
            return false;
        }

        let mut gui_info = GUITHREADINFO::default();
        gui_info.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;

        if GetGUIThreadInfo(thread_id, &mut gui_info).is_ok() {
            let focus_hwnd = gui_info.hwndFocus;
            if !focus_hwnd.0.is_null() {
                let mut class_name = [0u16; 256];
                let len = GetClassNameW(focus_hwnd, &mut class_name);
                if len > 0 {
                    let class_str = String::from_utf16_lossy(&class_name[..len as usize]);
                    return class_str == "Edit";
                }
            }
        }
        false
    }
}

/// 把热键按键通过 SendInput 重新发送给系统（用于在重命名输入框中照常输入）。
fn replay_hotkey(hwnd: HWND, hotkey_id: i32) {
    unsafe {
        let vk = if hotkey_id == PASTE_HOTKEY_ID {
            let _ = UnregisterHotKey(hwnd, PASTE_HOTKEY_ID);
            PASTE_REGISTERED.with(|reg| reg.set(false));
            0x56 // 'V'
        } else if hotkey_id == DELETE_HOTKEY_ID {
            let _ = UnregisterHotKey(hwnd, DELETE_HOTKEY_ID);
            DELETE_REGISTERED.with(|reg| reg.set(false));
            0x2E // VK_DELETE
        } else {
            return;
        };

        let mut inputs = [INPUT::default(); 2];

        // 按下
        inputs[0].r#type = INPUT_KEYBOARD;
        inputs[0].Anonymous.ki = KEYBDINPUT {
            wVk: VIRTUAL_KEY(vk),
            wScan: 0,
            dwFlags: KEYBD_EVENT_FLAGS(0),
            time: 0,
            dwExtraInfo: 0,
        };

        // 抬起
        inputs[1].r#type = INPUT_KEYBOARD;
        inputs[1].Anonymous.ki = KEYBDINPUT {
            wVk: VIRTUAL_KEY(vk),
            wScan: 0,
            dwFlags: KEYBD_EVENT_FLAGS(2), // KEYEVENTF_KEYUP
            time: 0,
            dwExtraInfo: 0,
        };

        SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);

        let _ = PostMessageW(hwnd, MSG_RE_REGISTER, WPARAM(0), LPARAM(0));
    }
}

/// 前台窗口切换事件的钩子回调（非注入方式，仅监听前台变化）。
unsafe extern "system" fn win_event_proc(
    _h_win_event_hook: HWINEVENTHOOK,
    _event: u32,
    _hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _dw_event_thread: u32,
    _dw_ms_event_time: u32,
) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        unsafe {
            WINDOW_HWND.with(|w_hwnd| {
                let hwnd = w_hwnd.get();
                if !hwnd.0.is_null() {
                    let fg = GetForegroundWindow();
                    let mut class_name = [0u16; 256];
                    let len = GetClassNameW(fg, &mut class_name);
                    let class_str = String::from_utf16_lossy(&class_name[..len as usize]);
                    trace(&format!("【热键】前台切换到窗口类：{}", class_str));
                    update_hotkey_registration(hwnd, false);
                }
            });
        }
    }));
}

/// 消息窗口的窗口过程：处理热键消息与重新注册消息。
unsafe extern "system" fn trigger_window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        unsafe {
            match msg {
                WM_HOTKEY => {
                    trace("【热键】消息窗口收到 WM_HOTKEY 消息！");
                    let hotkey_id = wparam.0 as i32;
                    let fg = GetForegroundWindow();
                    if check_rename_box_focus(fg) {
                        trace("【热键】焦点位于重命名输入框，重新发送原始按键。");
                        replay_hotkey(hwnd, hotkey_id);
                    } else {
                        if let Some(cb_mutex) = TRIGGER_CALLBACK.get() {
                            let guard = cb_mutex.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(cb) = guard.as_ref() {
                                cb(hotkey_id);
                            }
                        }
                    }
                    LRESULT(0)
                }
                MSG_RE_REGISTER => {
                    update_hotkey_registration(hwnd, false);
                    LRESULT(0)
                }
                _ => DefWindowProcW(hwnd, msg, wparam, lparam),
            }
        }
    }));
    result.unwrap_or(LRESULT(0))
}

/// 全局线程安全槽位：保存热键触发后的回调函数。
static TRIGGER_CALLBACK: OnceLock<Mutex<Option<Box<dyn Fn(i32) + Send + Sync + 'static>>>> = OnceLock::new();

/// 热键触发器的句柄：持有消息窗口与监听线程。
pub struct HotkeyTrigger {
    exit_flag: Arc<AtomicBool>,
    hwnd: HWND,
    thread_handle: Option<thread::JoinHandle<()>>,
}

impl HotkeyTrigger {
    /// 启动热键监听线程。
    pub fn start<F>(trigger_callback: F) -> Result<Self, String>
    where
        F: Fn(HotkeyEvent) + Send + Sync + 'static,
    {
        let exit_flag = Arc::new(AtomicBool::new(false));

        let (hwnd_tx, hwnd_rx) = std::sync::mpsc::channel();

        // 包装用户回调：收到热键后立即解析剪贴板或选中项
        let wrapped_cb = move |hotkey_id| {
            let fg = unsafe { GetForegroundWindow() };
            if hotkey_id == PASTE_HOTKEY_ID {
                let dest = match resolve_active_explorer_path(fg) {
                    Ok(path) => path,
                    Err(e) => {
                        eprintln!("触发错误（解析目标路径）：{}", e);
                        return;
                    }
                };

                let clipboard = match read_clipboard_sources() {
                    Ok(sources) => sources,
                    Err(e) => {
                        eprintln!("触发错误（读取剪贴板）：{}", e);
                        return;
                    }
                };

                trigger_callback(HotkeyEvent::Paste { clipboard, destination: dest });
            } else if hotkey_id == DELETE_HOTKEY_ID {
                let sources = match resolve_active_explorer_selection(fg) {
                    Ok(paths) => paths,
                    Err(e) => {
                        eprintln!("触发错误（解析选中项）：{}", e);
                        return;
                    }
                };

                if !sources.is_empty() {
                    trigger_callback(HotkeyEvent::Delete { sources });
                }
            }
        };

        let cb_mutex = TRIGGER_CALLBACK.get_or_init(|| Mutex::new(None));
        *cb_mutex.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(wrapped_cb));

        let thread_handle = thread::spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);

                let class_name: Vec<u16> = "BetterCopyTriggerClass".encode_utf16().chain(std::iter::once(0)).collect();
                let wnd_class = WNDCLASSW {
                    lpfnWndProc: Some(trigger_window_proc),
                    hInstance: windows::Win32::System::LibraryLoader::GetModuleHandleW(None).unwrap_or_default().into(),
                    lpszClassName: PCWSTR(class_name.as_ptr()),
                    ..Default::default()
                };

                let _atom = RegisterClassW(&wnd_class);

                let hwnd = CreateWindowExW(
                    windows::Win32::UI::WindowsAndMessaging::WINDOW_EX_STYLE(0),
                    PCWSTR(class_name.as_ptr()),
                    PCWSTR(std::ptr::null()),
                    windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(0),
                    0, 0, 0, 0,
                    HWND_MESSAGE,
                    None,
                    None,
                    None
                );

                let hwnd = match hwnd {
                    Ok(h) if !h.0.is_null() => h,
                    _ => {
                        let _ = hwnd_tx.send(Err("创建消息窗口失败".to_string()));
                        CoUninitialize();
                        return;
                    }
                };

                WINDOW_HWND.with(|w_hwnd| w_hwnd.set(hwnd));
                let _ = hwnd_tx.send(Ok(hwnd.0 as isize));

                // 监听前台窗口切换事件
                let hook = SetWinEventHook(
                    EVENT_SYSTEM_FOREGROUND,
                    EVENT_SYSTEM_FOREGROUND,
                    None,
                    Some(win_event_proc),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT
                );

                // 根据当前前台窗口初始化热键状态
                update_hotkey_registration(hwnd, false);

                // 阻塞式消息循环：GetMessageW 在内核中休眠等待消息（空闲时零 CPU 占用）。
                // Drop 时投递 WM_QUIT 让 GetMessageW 返回 FALSE 从而退出线程。
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }

                // 清理资源
                if !hook.0.is_null() {
                    let _ = UnhookWinEvent(hook);
                }
                update_hotkey_registration(hwnd, true);
                let _ = DestroyWindow(hwnd);
                CoUninitialize();
            }
        });

        let hwnd_val = match hwnd_rx.recv() {
            Ok(Ok(h)) => h,
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err("热键线程通道已断开".to_string()),
        };
        let hwnd = HWND(hwnd_val as *mut _);

        Ok(HotkeyTrigger {
            exit_flag,
            hwnd,
            thread_handle: Some(thread_handle),
        })
    }
}

impl Drop for HotkeyTrigger {
    fn drop(&mut self) {
        self.exit_flag.store(true, Ordering::Relaxed);
        unsafe {
            let _ = PostMessageW(self.hwnd, windows::Win32::UI::WindowsAndMessaging::WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(t) = self.thread_handle.take() {
            let _ = t.join();
        }
        if let Some(cb_mutex) = TRIGGER_CALLBACK.get() {
            *cb_mutex.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }
}

unsafe impl Send for HotkeyTrigger {}
unsafe impl Sync for HotkeyTrigger {}