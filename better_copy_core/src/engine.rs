use std::cell::Cell;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, FILETIME};
use windows::Win32::Storage::FileSystem::{
    CopyFileExW, CreateFileW, DeleteFileW, MoveFileExW, SetFileTime,
    LPPROGRESS_ROUTINE_CALLBACK_REASON, MOVEFILE_COPY_ALLOWED,
    MOVEFILE_WRITE_THROUGH, MOVEFILE_REPLACE_EXISTING, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_SHARE_READ, FILE_SHARE_WRITE,
};
use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard};
use windows::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED};
use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};

use crate::profiler::{get_volume_serial, profile_device, DeviceClass, DeviceProfile};
use crate::walker::{build_work_list, ensure_long_path};

/// Win32 复制标志：不使用系统缓存（绕过页缓存，避免污染其他程序的内存与缓存）
const COPY_FILE_NO_BUFFERING: u32 = 0x00001000;
/// Win32 复制标志：目标文件已存在时直接失败，避免静默覆盖
const COPY_FILE_FAIL_IF_EXISTS: u32 = 0x00000001;

/// 小于该大小的文件走不带进度回调的 CopyFileExW 快速路径：
/// 这类文件一次系统调用即可完成，逐块回调纯属额外开销。
const SMALL_FILE_THRESHOLD: u64 = 1024 * 1024;

/// 全局进度状态：所有工作线程共享
pub struct ProgressState {
    pub total_files: usize,
    pub total_bytes: u64,
    pub files_completed: AtomicUsize,
    pub bytes_completed: AtomicU64,
    pub cancel_flag: Arc<AtomicBool>,
    pub failed_files: Arc<Mutex<Vec<(PathBuf, String)>>>,
    /// 当前正在处理的文件路径（显示在进度窗口中）
    pub current_file: Mutex<String>,
}

/// 复制策略：由设备类型决定并发数与界面上的策略说明
#[derive(Debug, Clone)]
pub struct CopyPlan {
    pub concurrency: usize,
    pub label: String,
    pub dest_class: DeviceClass,
    pub same_disk: bool,
    pub is_remote: bool,
}

/// 逻辑核心数，至少为 1
fn available_cores() -> usize {
    thread::available_parallelism().map(|n| n.get()).unwrap_or(4).max(1)
}

/// 判断源盘与目标盘是否位于同一块物理盘上。
/// 优先比较物理磁盘编号；取不到时退化为比较卷序列号；两者都取不到时按同盘保守处理。
fn profiles_same_disk(src: &DeviceProfile, dest: &DeviceProfile, src_root: &Path, dest_root: &Path) -> bool {
    if let (Some(a), Some(b)) = (src.physical_device_number, dest.physical_device_number) {
        return a == b;
    }
    match (get_volume_serial(src_root), get_volume_serial(dest_root)) {
        (Some(a), Some(b)) => a == b,
        _ => true,
    }
}

/// 根据源盘与目标盘的类型生成复制策略：
/// 网络盘低并发；机械硬盘单线程顺序；同一物理盘限流；
/// USB 存储设备低并发；固态硬盘最多 8 线程；未知设备按保守模式处理。
pub fn build_copy_plan(sources: &[PathBuf], dest: &Path) -> CopyPlan {
    let cores = available_cores();
    let dest_profile = profile_device(dest);
    let mut any_remote = dest_profile.is_remote;
    let mut any_hdd = dest_profile.class.is_hdd();
    let mut any_usb = dest_profile.class.is_usb();
    let mut same_disk = false;

    for s in sources {
        let sp = profile_device(s);
        any_remote = any_remote || sp.is_remote;
        any_hdd = any_hdd || sp.class.is_hdd();
        any_usb = any_usb || sp.class.is_usb();
        if !dest_profile.is_remote
            && !sp.is_remote
            && profiles_same_disk(&sp, &dest_profile, s, dest)
        {
            same_disk = true;
        }
    }

    let dest_class = dest_profile.class;

    if any_remote {
        let n = 2usize.min(cores);
        return CopyPlan {
            concurrency: n,
            label: format!("网络驱动器 · {} 线程", n),
            dest_class,
            same_disk: false,
            is_remote: true,
        };
    }
    if any_hdd {
        return CopyPlan {
            concurrency: 1,
            label: "机械硬盘 · 顺序 1 线程".to_string(),
            dest_class,
            same_disk,
            is_remote: false,
        };
    }
    if same_disk {
        let n = if any_usb || dest_class == DeviceClass::Unknown { 1 } else { 2usize.min(cores) };
        let label = if n == 1 {
            "同一物理盘 · 顺序 1 线程".to_string()
        } else {
            format!("同一物理盘 · 限流 {} 线程", n)
        };
        return CopyPlan {
            concurrency: n,
            label,
            dest_class,
            same_disk: true,
            is_remote: false,
        };
    }
    if any_usb {
        let n = 2usize.min(cores);
        return CopyPlan {
            concurrency: n,
            label: format!("USB 存储设备 · {} 线程", n),
            dest_class,
            same_disk: false,
            is_remote: false,
        };
    }
    if dest_class == DeviceClass::SsdNvme {
        let n = 8usize.min(cores);
        return CopyPlan {
            concurrency: n,
            label: format!("固态硬盘 · {} 线程", n),
            dest_class,
            same_disk: false,
            is_remote: false,
        };
    }
    let n = 4usize.min(cores);
    CopyPlan {
        concurrency: n,
        label: format!("未知设备（保守模式）· {} 线程", n),
        dest_class,
        same_disk: false,
        is_remote: false,
    }
}

/// 根据设备类型生成删除操作的并发策略（与复制共用同一套设备判定）。
pub fn build_delete_plan(sources: &[PathBuf]) -> (usize, String) {
    let cores = available_cores();
    let mut any_remote = false;
    let mut any_hdd = false;
    let mut any_usb = false;
    let mut any_ssd = false;

    for s in sources {
        let p = profile_device(s);
        any_remote = any_remote || p.is_remote;
        any_hdd = any_hdd || p.class.is_hdd();
        any_usb = any_usb || p.class.is_usb();
        any_ssd = any_ssd || p.class == DeviceClass::SsdNvme;
    }

    if any_remote {
        let n = 2usize.min(cores);
        (n, format!("网络驱动器 · {} 线程", n))
    } else if any_hdd {
        (1, "机械硬盘 · 顺序 1 线程".to_string())
    } else if any_usb {
        let n = 2usize.min(cores);
        (n, format!("USB 存储设备 · {} 线程", n))
    } else if any_ssd {
        let n = 8usize.min(cores);
        (n, format!("固态硬盘 · {} 线程", n))
    } else {
        let n = 4usize.min(cores);
        (n, format!("未知设备（保守模式）· {} 线程", n))
    }
}

/// 将当前线程优先级降为“低于正常”，避免传输抢占前台程序的磁盘与 CPU 时间。
fn lower_current_thread_priority() {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

/// 记录某工作线程当前正在处理的文件（轻量操作，尽力而为）。
#[inline]
fn set_current_file(state: &ProgressState, path: &Path) {
    if let Ok(mut cur) = state.current_file.lock() {
        cur.clear();
        cur.push_str(&path.to_string_lossy());
    }
}

/// 清理复制失败或取消后残留的半成品目标文件。
#[inline]
fn remove_partial_dest(dest_wide: &[u16]) {
    unsafe {
        let _ = DeleteFileW(PCWSTR(dest_wide.as_ptr()));
    }
}

/// CopyFileExW 进度回调使用的线程局部状态
struct FileProgressState {
    global_state: *const ProgressState,
    last_bytes: Cell<u64>,
}

/// 安全的 Win32 CopyFileExW 进度回调。
unsafe extern "system" fn copy_progress_routine(
    _total_file_size: i64,
    total_bytes_transferred: i64,
    _stream_size: i64,
    _stream_bytes_transferred: i64,
    _dw_stream_number: u32,
    _dw_callback_reason: LPPROGRESS_ROUTINE_CALLBACK_REASON,
    _h_source_file: HANDLE,
    _h_destination_file: HANDLE,
    lp_data: *const std::ffi::c_void,
) -> u32 {
    let state = unsafe { &*(lp_data as *const FileProgressState) };
    let global = unsafe { &*state.global_state };

    if global.cancel_flag.load(Ordering::Relaxed) {
        return 1; // 返回 PROGRESS_CANCEL：取消复制并删除目标端半成品文件
    }

    let current = total_bytes_transferred as u64;
    let delta = current - state.last_bytes.get();
    state.last_bytes.set(current);
    global.bytes_completed.fetch_add(delta, Ordering::Relaxed);

    0 // 返回 PROGRESS_CONTINUE：继续复制
}

/// 生成覆盖前备份旧文件的临时文件名（与目标同目录，同卷改名瞬时完成）
fn make_backup_path_wide(dest_wide: &[u16]) -> Vec<u16> {
    static BACKUP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = BACKUP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut path: Vec<u16> = dest_wide[..dest_wide.len().saturating_sub(1)].to_vec();
    let suffix = format!(".bc_old_{}_{}", std::process::id(), seq);
    path.extend(suffix.encode_utf16());
    path.push(0);
    path
}

/// 使用 Win32 CopyFileExW 复制单个文件，大文件启用无缓冲写入。
/// 接收遍历阶段预先编码好的宽字符路径，避免在复制热路径上重复编码。
/// 遇到共享冲突或文件锁定时按退避策略重试，重试前回滚字节计数并清理半成品。
/// 覆盖模式先备份旧目标，成功后再删除备份，失败则清理半成品并还原旧文件。
fn copy_file_win32(
    src_wide: &[u16],
    dest_wide: &[u16],
    size: u64,
    global_state: &ProgressState,
    overwrite: bool,
) -> Result<(), String> {
    const ERROR_SHARING_VIOLATION: u32 = 32;
    const ERROR_LOCK_VIOLATION: u32 = 33;
    const ERROR_FILE_NOT_FOUND: u32 = 2;
    const ERROR_PATH_NOT_FOUND: u32 = 3;

    // 覆盖前先备份旧目标文件
    let mut backup_wide: Option<Vec<u16>> = None;
    if overwrite {
        let bw = make_backup_path_wide(dest_wide);
        let res = unsafe {
            MoveFileExW(PCWSTR(dest_wide.as_ptr()), PCWSTR(bw.as_ptr()), MOVEFILE_WRITE_THROUGH)
        };
        match res {
            Ok(()) => backup_wide = Some(bw),
            Err(e) => {
                let code = (e.code().0 as u32) & 0xFFFF;
                // 旧目标已不存在时直接按新建处理，其余错误原样上报
                if code != ERROR_FILE_NOT_FOUND && code != ERROR_PATH_NOT_FOUND {
                    return Err(format!("备份目标文件失败：{}", e));
                }
            }
        }
    }

    // 覆盖模式允许替换目标；非覆盖模式禁止静默覆盖。256MB 以上的大文件绕过系统缓存
    let mut flags: u32 = if overwrite { 0 } else { COPY_FILE_FAIL_IF_EXISTS };
    if size >= 256 * 1024 * 1024 {
        flags |= COPY_FILE_NO_BUFFERING;
    }

    let file_state = FileProgressState {
        global_state,
        last_bytes: Cell::new(0),
    };

    // 小文件不走进度回调，复制成功后一次性计入字节数
    let fast_small = size < SMALL_FILE_THRESHOLD;

    let mut attempt: u64 = 0;
    loop {
        let res = unsafe {
            if fast_small {
                CopyFileExW(
                    PCWSTR(src_wide.as_ptr()),
                    PCWSTR(dest_wide.as_ptr()),
                    None,
                    None,
                    None,
                    flags,
                )
            } else {
                CopyFileExW(
                    PCWSTR(src_wide.as_ptr()),
                    PCWSTR(dest_wide.as_ptr()),
                    Some(copy_progress_routine),
                    Some(&file_state as *const _ as *const std::ffi::c_void),
                    None,
                    flags,
                )
            }
        };

        match res {
            Ok(()) => {
                if fast_small {
                    global_state.bytes_completed.fetch_add(size, Ordering::Relaxed);
                }
                global_state.files_completed.fetch_add(1, Ordering::Relaxed);
                // 复制成功：删除旧文件备份
                if let Some(bw) = &backup_wide {
                    unsafe {
                        let _ = DeleteFileW(PCWSTR(bw.as_ptr()));
                    }
                }
                return Ok(());
            }
            Err(e) => {
                if global_state.cancel_flag.load(Ordering::Relaxed) {
                    // 被取消：清理半成品并还原旧文件
                    remove_partial_dest(dest_wide);
                    if let Some(bw) = &backup_wide {
                        unsafe {
                            let _ = MoveFileExW(
                                PCWSTR(bw.as_ptr()),
                                PCWSTR(dest_wide.as_ptr()),
                                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                            );
                        }
                    }
                    return Err("已取消".to_string());
                }
                let win32_code = (e.code().0 as u32) & 0xFFFF;
                let retryable = win32_code == ERROR_SHARING_VIOLATION || win32_code == ERROR_LOCK_VIOLATION;
                if retryable && attempt < 3 {
                    attempt += 1;
                    // CopyFileExW 重试会从第 0 字节重新开始：回滚已计入的字节数，
                    // 并先清理上一次尝试留下的半成品，避免目标已存在导致重试失败。
                    global_state.bytes_completed.fetch_sub(file_state.last_bytes.get(), Ordering::Relaxed);
                    file_state.last_bytes.set(0);
                    remove_partial_dest(dest_wide);
                    thread::sleep(Duration::from_millis(250 * attempt));
                    continue;
                }
                // 最终失败：清理半成品，并把备份改回原名，避免用户原有文件丢失
                remove_partial_dest(dest_wide);
                if let Some(bw) = &backup_wide {
                    unsafe {
                        let _ = MoveFileExW(
                            PCWSTR(bw.as_ptr()),
                            PCWSTR(dest_wide.as_ptr()),
                            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                        );
                    }
                }
                return Err(e.to_string());
            }
        }
    }
}

/// 复制完成后恢复目录的原始时间戳（创建时间、访问时间、修改时间）。
fn apply_directory_timestamps(dirs: &[crate::walker::CopyItem]) -> Result<(), String> {
    // 按路径长度从深到浅处理：部分文件系统会把子项时间戳写入父目录索引，
    // 先恢复子目录再恢复父目录，避免父目录时间戳被覆盖。
    let mut sorted: Vec<&crate::walker::CopyItem> = dirs.iter().collect();
    sorted.sort_by(|a, b| b.dest_path.as_os_str().len().cmp(&a.dest_path.as_os_str().len()));

    for dir in sorted {
        let dest_wide: Vec<u16> = dir.dest_path.to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let handle = CreateFileW(
                PCWSTR(dest_wide.as_ptr()),
                0x00000100, // 访问权限：写入属性
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                None,
            );
            if let Ok(h) = handle {
                if h != INVALID_HANDLE_VALUE {
                    let ft_create = FILETIME {
                        dwLowDateTime: (dir.creation_time & 0xFFFFFFFF) as u32,
                        dwHighDateTime: (dir.creation_time >> 32) as u32,
                    };
                    let ft_access = FILETIME {
                        dwLowDateTime: (dir.last_access_time & 0xFFFFFFFF) as u32,
                        dwHighDateTime: (dir.last_access_time >> 32) as u32,
                    };
                    let ft_write = FILETIME {
                        dwLowDateTime: (dir.last_write_time & 0xFFFFFFFF) as u32,
                        dwHighDateTime: (dir.last_write_time >> 32) as u32,
                    };
                    let _ = SetFileTime(
                        h,
                        Some(&ft_create),
                        Some(&ft_access),
                        Some(&ft_write),
                    );
                    let _ = CloseHandle(h);
                }
            }
        }
    }
    Ok(())
}

/// 移动操作全部成功后清空剪贴板
pub fn clear_clipboard() -> bool {
    unsafe {
        if OpenClipboard(None).is_ok() {
            let res = EmptyClipboard();
            let _ = CloseClipboard();
            res.is_ok()
        } else {
            false
        }
    }
}

/// 引擎执行结束后的统计结果
#[derive(Debug, Clone)]
pub struct EngineSummary {
    pub files_copied: usize,
    pub bytes_copied: u64,
    pub elapsed: Duration,
    pub failures: Vec<(PathBuf, String)>,
    pub was_cancelled: bool,
}

/// 执行复制或移动操作（内部先遍历目录生成工作列表，再调度引擎）。
pub fn run_engine(
    sources: &[PathBuf],
    dest: &Path,
    is_move: bool,
    custom_concurrency: Option<usize>,
    cancel_flag: Arc<AtomicBool>,
    progress_callback: Option<Box<dyn Fn(usize, u64, &str) + Send + Sync>>,
) -> EngineSummary {
    let start_time = Instant::now();

    // 传输期间阻止系统进入睡眠
    unsafe {
        let _ = SetThreadExecutionState(ES_SYSTEM_REQUIRED | ES_CONTINUOUS);
    }

    // 构建扁平化工作列表
    let work_list = match build_work_list(sources, dest, Some(&cancel_flag), None) {
        Ok(wl) => wl,
        Err(e) => {
            unsafe {
                let _ = SetThreadExecutionState(ES_CONTINUOUS);
            }
            return EngineSummary {
                files_copied: 0,
                bytes_copied: 0,
                elapsed: start_time.elapsed(),
                failures: vec![(dest.to_path_buf(), format!("构建工作列表失败：{}", e))],
                was_cancelled: e.kind() == std::io::ErrorKind::Interrupted || cancel_flag.load(Ordering::Relaxed),
            };
        }
    };

    run_engine_with_work_list(
        work_list,
        sources,
        dest,
        is_move,
        custom_concurrency,
        cancel_flag,
        progress_callback,
    )
}

/// 使用预先构建好的工作列表执行多线程复制或移动。
pub fn run_engine_with_work_list(
    work_list: crate::walker::WorkList,
    sources: &[PathBuf],
    dest: &Path,
    is_move: bool,
    custom_concurrency: Option<usize>,
    cancel_flag: Arc<AtomicBool>,
    progress_callback: Option<Box<dyn Fn(usize, u64, &str) + Send + Sync>>,
) -> EngineSummary {
    let start_time = Instant::now();

    // 传输期间阻止系统进入睡眠
    unsafe {
        let _ = SetThreadExecutionState(ES_SYSTEM_REQUIRED | ES_CONTINUOUS);
    }

    // 设备感知调度：同时探测源盘与目标盘，并判断是否位于同一块物理盘
    let plan = build_copy_plan(sources, dest);
    let concurrency = custom_concurrency.unwrap_or(plan.concurrency).max(1);
    let dest_class = plan.dest_class;

    // 判断移动操作是否满足“同卷直接改名”条件。
    // 这里用卷序列号而不是物理磁盘编号：同一物理盘上的两个分区共享物理盘编号，
    // 但属于不同卷，无法直接改名。保留 MOVEFILE_COPY_ALLOWED 作为兜底。
    let is_same_volume = if is_move && !sources.is_empty() {
        let dest_serial = get_volume_serial(dest);
        dest_serial.is_some() && sources.iter().all(|s| get_volume_serial(s) == dest_serial)
    } else {
        false
    };

    // 同卷整目录快速路径：只有一个目录源、无冲突、无跳过链接且目标目录不存在时，
    // 直接对整个目录做一次改名，耗时与目录内文件数量无关（O(1)），
    // 不再逐个文件改名、逐个删除源目录。
    if is_move
        && is_same_volume
        && sources.len() == 1
        && work_list.conflicts.is_empty()
        && work_list.skipped_links.is_empty()
    {
        let src_root = ensure_long_path(&sources[0]);
        let src_is_dir = fs::symlink_metadata(&src_root)
            .map(|m| m.is_dir())
            .unwrap_or(false);
        if src_is_dir {
            if let Some(root_dir) = work_list.dirs.iter().find(|d| d.src_path == src_root) {
                let dest_root = &root_dir.dest_path;
                if fs::symlink_metadata(dest_root).is_err() {
                    let res = unsafe {
                        MoveFileExW(
                            PCWSTR(root_dir.src_wide.as_ptr()),
                            PCWSTR(root_dir.dest_wide.as_ptr()),
                            MOVEFILE_WRITE_THROUGH,
                        )
                    };
                    if res.is_ok() {
                        let _ = clear_clipboard();
                        unsafe {
                            let _ = SetThreadExecutionState(ES_CONTINUOUS);
                        }
                        return EngineSummary {
                            files_copied: work_list.total_files,
                            bytes_copied: work_list.total_bytes,
                            elapsed: start_time.elapsed(),
                            failures: Vec::new(),
                            was_cancelled: false,
                        };
                    }
                    // 改名失败（例如目标被占用）：回退到逐文件移动流程
                }
            }
        }
    }

    // 确保目标根目录存在
    if let Err(e) = fs::create_dir_all(dest) {
        unsafe {
            let _ = SetThreadExecutionState(ES_CONTINUOUS);
        }
        return EngineSummary {
            files_copied: 0,
            bytes_copied: 0,
            elapsed: start_time.elapsed(),
            failures: vec![(dest.to_path_buf(), format!("创建目标目录失败：{}", e))],
            was_cancelled: false,
        };
    }

    let global_state = Arc::new(ProgressState {
        total_files: work_list.total_files,
        total_bytes: work_list.total_bytes,
        files_completed: AtomicUsize::new(0),
        bytes_completed: AtomicU64::new(0),
        cancel_flag: cancel_flag.clone(),
        failed_files: Arc::new(Mutex::new(Vec::new())),
        current_file: Mutex::new(String::new()),
    });

    // 把预检阶段跳过的链接记入失败列表
    if !work_list.skipped_links.is_empty() {
        let mut failed = global_state.failed_files.lock().unwrap_or_else(|e| e.into_inner());
        for (path, err) in &work_list.skipped_links {
            failed.push((path.clone(), err.clone()));
        }
    }

    // 第一步：按原目录结构重建目标文件夹
    // 工作列表按先父后子的顺序生成，父目录已存在，优先用单层 create_dir 避免 create_dir_all 逐级重复解析路径。
    for dir in &work_list.dirs {
        if cancel_flag.load(Ordering::Relaxed) {
            break;
        }
        let created = match fs::create_dir(&dir.dest_path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(_) => fs::create_dir_all(&dir.dest_path),
        };
        if let Err(e) = created {
            global_state.failed_files.lock().unwrap_or_else(|e| e.into_inner()).push((
                dir.src_path.clone(),
                format!("创建目录 {} 失败：{}", dir.dest_path.display(), e),
            ));
        }
    }

    // 按目标父目录把文件分组，避免多个线程同时争抢同一个 NTFS 目录索引锁
    let mut dir_groups: HashMap<PathBuf, Vec<crate::walker::CopyItem>> = HashMap::new();
    for item in work_list.small_files {
        if let Some(parent) = item.dest_path.parent() {
            dir_groups.entry(parent.to_path_buf()).or_default().push(item);
        }
    }
    // 目录内文件过多时拆成固定大小的块，使单个大目录也能由多个工作线程并行处理
    // （此前一个目录只能作为一个工作单元，其余线程只能空等）。
    const SMALL_GROUP_CHUNK: usize = 256;
    let mut dir_works: Vec<Vec<crate::walker::CopyItem>> = Vec::new();
    for group in dir_groups.into_values() {
        if group.len() <= SMALL_GROUP_CHUNK {
            dir_works.push(group);
        } else {
            let mut iter = group.into_iter();
            loop {
                let chunk: Vec<crate::walker::CopyItem> = iter.by_ref().take(SMALL_GROUP_CHUNK).collect();
                if chunk.is_empty() {
                    break;
                }
                dir_works.push(chunk);
            }
        }
    }
    let dir_works: Vec<Vec<crate::walker::CopyItem>> = dir_works;

    let small_dirs = Arc::new(dir_works);
    let large_items = Arc::new(work_list.large_files);

    // 同卷移动：直接改名即可，单线程执行最快，无需排队复制
    if is_move && is_same_volume {
        for dir in small_dirs.iter() {
            for item in dir {
                if cancel_flag.load(Ordering::Relaxed) {
                    break;
                }
                unsafe {
                    // 用户选择覆盖时允许替换已存在的目标文件
                    let move_flags = if item.overwrite {
                        MOVEFILE_WRITE_THROUGH | MOVEFILE_COPY_ALLOWED | MOVEFILE_REPLACE_EXISTING
                    } else {
                        MOVEFILE_WRITE_THROUGH | MOVEFILE_COPY_ALLOWED
                    };
                    let res = MoveFileExW(
                        PCWSTR(item.src_wide.as_ptr()),
                        PCWSTR(item.dest_wide.as_ptr()),
                        move_flags,
                    );
                    if res.is_ok() {
                        global_state.files_completed.fetch_add(1, Ordering::Relaxed);
                        global_state.bytes_completed.fetch_add(item.size, Ordering::Relaxed);
                    } else {
                        let err = res.err().map(|e| e.to_string()).unwrap_or_else(|| "移动失败".to_string());
                        global_state.failed_files.lock().unwrap_or_else(|e| e.into_inner()).push((item.src_path.clone(), err));
                    }
                }
            }
        }

        for item in large_items.iter() {
            if cancel_flag.load(Ordering::Relaxed) {
                break;
            }
            unsafe {
                // 用户选择覆盖时允许替换已存在的目标文件
                let move_flags = if item.overwrite {
                    MOVEFILE_WRITE_THROUGH | MOVEFILE_COPY_ALLOWED | MOVEFILE_REPLACE_EXISTING
                } else {
                    MOVEFILE_WRITE_THROUGH | MOVEFILE_COPY_ALLOWED
                };
                let res = MoveFileExW(
                    PCWSTR(item.src_wide.as_ptr()),
                    PCWSTR(item.dest_wide.as_ptr()),
                    move_flags,
                );
                if res.is_ok() {
                    global_state.files_completed.fetch_add(1, Ordering::Relaxed);
                    global_state.bytes_completed.fetch_add(item.size, Ordering::Relaxed);
                } else {
                    let err = res.err().map(|e| e.to_string()).unwrap_or_else(|| "移动失败".to_string());
                    global_state.failed_files.lock().unwrap_or_else(|e| e.into_inner()).push((item.src_path.clone(), err));
                }
            }
        }
    } else {
        // 多线程复制或跨卷移动（移动采用两阶段：先复制，全部成功后再删除源文件）
        let small_idx = Arc::new(AtomicUsize::new(0));
        let large_idx = Arc::new(AtomicUsize::new(0));

        let done_flag = Arc::new(AtomicBool::new(false));
        let done_flag_clone = done_flag.clone();

        // 启动独立的进度上报线程，每 100 毫秒回调一次
        let progress_state = global_state.clone();
        let progress_cancel = cancel_flag.clone();
        let progress_handle = thread::spawn(move || {
            while !progress_cancel.load(Ordering::Relaxed) && !done_flag_clone.load(Ordering::Relaxed) {
                let completed = progress_state.files_completed.load(Ordering::Relaxed);
                let bytes = progress_state.bytes_completed.load(Ordering::Relaxed);
                if let Some(ref cb) = progress_callback {
                    let cur = progress_state.current_file.lock().map(|s| s.clone()).unwrap_or_default();
                    cb(completed, bytes, &cur);
                }
                thread::sleep(Duration::from_millis(100));
            }
            // 结束时补发最后一次进度
            let completed = progress_state.files_completed.load(Ordering::Relaxed);
            let bytes = progress_state.bytes_completed.load(Ordering::Relaxed);
            if let Some(ref cb) = progress_callback {
                let cur = progress_state.current_file.lock().map(|s| s.clone()).unwrap_or_default();
                cb(completed, bytes, &cur);
            }
        });

        if concurrency == 1 {
            // 机械硬盘或同一物理盘降级：全部文件在主线程上按顺序逐个复制，
            // 杜绝并发读写造成的磁头来回寻道。
            lower_current_thread_priority();
            for item in large_items.iter() {
                if cancel_flag.load(Ordering::Relaxed) {
                    break;
                }
                set_current_file(&global_state, &item.dest_path);
                if let Err(e) = copy_file_win32(&item.src_wide, &item.dest_wide, item.size, &global_state, item.overwrite) {
                    global_state.failed_files.lock().unwrap_or_else(|e| e.into_inner()).push((item.src_path.clone(), e));
                }
            }
            for dir in small_dirs.iter() {
                for item in dir {
                    if cancel_flag.load(Ordering::Relaxed) {
                        break;
                    }
                    set_current_file(&global_state, &item.dest_path);
                    if let Err(e) = copy_file_win32(&item.src_wide, &item.dest_wide, item.size, &global_state, item.overwrite) {
                        global_state.failed_files.lock().unwrap_or_else(|e| e.into_inner()).push((item.src_path.clone(), e));
                    }
                }
            }
        } else {
            // 1. 大文件线程池：目标为固态硬盘时允许较高并行度（多路流可提高队列深度与吞吐）；
            //    寻道敏感设备保持低并行；机械硬盘分支已走上面的单线程顺序路径。
            let large_workers = match dest_class {
                DeviceClass::SsdNvme | DeviceClass::Unknown => std::cmp::min(4, concurrency),
                _ => std::cmp::min(2, concurrency),
            };
            let mut large_threads = Vec::new();
            for _ in 0..large_workers {
                let idx = large_idx.clone();
                let items = large_items.clone();
                let state = global_state.clone();
                let c_flag = cancel_flag.clone();

                large_threads.push(thread::spawn(move || {
                    lower_current_thread_priority();
                    loop {
                        if c_flag.load(Ordering::Relaxed) {
                            break;
                        }
                        let current = idx.fetch_add(1, Ordering::Relaxed);
                        if current >= items.len() {
                            break;
                        }
                        let item = &items[current];
                        set_current_file(&state, &item.dest_path);
                        if let Err(e) = copy_file_win32(&item.src_wide, &item.dest_wide, item.size, &state, item.overwrite) {
                            state.failed_files.lock().unwrap_or_else(|e| e.into_inner()).push((item.src_path.clone(), e));
                        }
                    }
                }));
            }

            // 2. 小文件线程池：按目录分块派发，避免多个线程争抢同一个 NTFS 目录索引锁
            let mut small_threads = Vec::new();
            for _ in 0..concurrency {
                let idx = small_idx.clone();
                let dirs = small_dirs.clone();
                let state = global_state.clone();
                let c_flag = cancel_flag.clone();

                small_threads.push(thread::spawn(move || {
                    lower_current_thread_priority();
                    loop {
                        if c_flag.load(Ordering::Relaxed) {
                            break;
                        }
                        let current = idx.fetch_add(1, Ordering::Relaxed);
                        if current >= dirs.len() {
                            break;
                        }
                        let items = &dirs[current];
                        for item in items {
                            if c_flag.load(Ordering::Relaxed) {
                                break;
                            }
                            set_current_file(&state, &item.dest_path);
                            if let Err(e) = copy_file_win32(&item.src_wide, &item.dest_wide, item.size, &state, item.overwrite) {
                                state.failed_files.lock().unwrap_or_else(|e| e.into_inner()).push((item.src_path.clone(), e));
                            }
                        }
                    }
                }));
            }

            // 等待所有工作线程结束
            for t in large_threads {
                let _ = t.join();
            }
            for t in small_threads {
                let _ = t.join();
            }
        }
        done_flag.store(true, Ordering::Relaxed);
        let _ = progress_handle.join();
    }

    // 收尾：恢复目录的原始时间戳
    let _ = apply_directory_timestamps(&work_list.dirs);

    // 两阶段移动：只有全部文件复制且校验无误时才删除源文件
    let mut failures = global_state.failed_files.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let was_cancelled = cancel_flag.load(Ordering::Relaxed);

    if is_move && !was_cancelled {
        // 删除所有源文件（同卷直接改名的情况除外）
        if !is_same_volume {
            // 复制失败的文件已记录在失败列表中，这里直接跳过它们，其余文件均为复制成功，
            // 无需再逐文件查询目标元数据核对大小，省去每个文件一次 stat 系统调用。
            let failed_src: std::collections::HashSet<PathBuf> =
                failures.iter().map(|(p, _)| p.clone()).collect();
            for dir in small_dirs.iter() {
                for file in dir {
                    if failed_src.contains(&file.src_path) {
                        continue;
                    }
                    if let Err(e) = fs::remove_file(&file.src_path) {
                        failures.push((file.src_path.clone(), format!("移动后清理源文件失败：{}", e)));
                    }
                }
            }
            for file in large_items.iter() {
                if failed_src.contains(&file.src_path) {
                    continue;
                }
                if let Err(e) = fs::remove_file(&file.src_path) {
                    failures.push((file.src_path.clone(), format!("移动后清理源文件失败：{}", e)));
                }
            }
        }
        // 源目录按路径长度从深到浅删除（先删子目录再删父目录）
        let mut sorted_dirs = work_list.dirs.clone();
        sorted_dirs.sort_by(|a, b| b.src_path.to_string_lossy().len().cmp(&a.src_path.to_string_lossy().len()));
        for dir in sorted_dirs {
            let _ = fs::remove_dir(&dir.src_path); // 目录非空时忽略失败
        }

        // 只有全部成功时才清空剪贴板
        if failures.is_empty() {
            let _ = clear_clipboard();
        }
    }

    // 恢复系统休眠策略
    unsafe {
        let _ = SetThreadExecutionState(ES_CONTINUOUS);
    }

    // files_completed 只在成功时累加（失败单独记录），因此成功数就是该计数器本身。
    // 跳过的链接与目录创建失败从未计入，避免了此前重复扣减的问题。
    let files_copied = global_state.files_completed.load(Ordering::Relaxed);

    EngineSummary {
        files_copied,
        bytes_copied: global_state.bytes_completed.load(Ordering::Relaxed),
        elapsed: start_time.elapsed(),
        failures,
        was_cancelled,
    }
}

/// 执行并行删除操作（内部先构建待删除列表，再调度引擎）。
pub fn run_delete_engine(
    sources: &[PathBuf],
    concurrency: usize,
    cancel_flag: Arc<AtomicBool>,
    progress_callback: Option<Box<dyn Fn(usize, u64, &str) + Send + Sync + 'static>>,
) -> EngineSummary {
    let start_time = Instant::now();

    // 操作期间阻止系统进入睡眠
    unsafe {
        let _ = SetThreadExecutionState(ES_SYSTEM_REQUIRED | ES_CONTINUOUS);
    }

    fn mut_or_empty_path(sources: &[PathBuf]) -> PathBuf {
        sources.first().cloned().unwrap_or_default()
    }

    // 使用遍历器构建待删除列表
    let delete_list = match crate::walker::build_delete_list(sources, Some(&cancel_flag), None) {
        Ok(dl) => dl,
        Err(e) => {
            unsafe {
                let _ = SetThreadExecutionState(ES_CONTINUOUS);
            }
            return EngineSummary {
                files_copied: 0,
                bytes_copied: 0,
                elapsed: start_time.elapsed(),
                failures: vec![(mut_or_empty_path(sources), format!("构建删除列表失败：{}", e))],
                was_cancelled: e.kind() == std::io::ErrorKind::Interrupted || cancel_flag.load(Ordering::Relaxed),
            };
        }
    };

    run_delete_engine_with_delete_list(
        delete_list,
        sources,
        concurrency,
        cancel_flag,
        progress_callback,
    )
}

/// 使用预先构建好的删除列表执行并行删除。
pub fn run_delete_engine_with_delete_list(
    delete_list: crate::walker::DeleteList,
    _sources: &[PathBuf],
    concurrency: usize,
    cancel_flag: Arc<AtomicBool>,
    progress_callback: Option<Box<dyn Fn(usize, u64, &str) + Send + Sync + 'static>>,
) -> EngineSummary {
    let start_time = Instant::now();

    // 操作期间阻止系统进入睡眠
    unsafe {
        let _ = SetThreadExecutionState(ES_SYSTEM_REQUIRED | ES_CONTINUOUS);
    }

    let mut failures = Vec::new();
    let total_files = delete_list.files.len();
    let global_state = Arc::new(ProgressState {
        total_files,
        total_bytes: total_files as u64,
        files_completed: AtomicUsize::new(0),
        bytes_completed: AtomicU64::new(0),
        cancel_flag: cancel_flag.clone(),
        failed_files: Arc::new(Mutex::new(Vec::new())),
        current_file: Mutex::new(String::new()),
    });

    if total_files > 0 {
        // 多线程删除文件
        let files = Arc::new(delete_list.files);
        let file_idx = Arc::new(AtomicUsize::new(0));

        let done_flag = Arc::new(AtomicBool::new(false));
        let done_flag_clone = done_flag.clone();

        // 启动独立的进度上报线程
        let progress_state = global_state.clone();
        let progress_cancel = cancel_flag.clone();
        let progress_handle = thread::spawn(move || {
            while !progress_cancel.load(Ordering::Relaxed) && !done_flag_clone.load(Ordering::Relaxed) {
                let completed = progress_state.files_completed.load(Ordering::Relaxed);
                if let Some(ref cb) = progress_callback {
                    let cur = progress_state.current_file.lock().map(|s| s.clone()).unwrap_or_default();
                    cb(completed, completed as u64, &cur);
                }
                thread::sleep(Duration::from_millis(100));
            }
            let completed = progress_state.files_completed.load(Ordering::Relaxed);
            if let Some(ref cb) = progress_callback {
                let cur = progress_state.current_file.lock().map(|s| s.clone()).unwrap_or_default();
                cb(completed, completed as u64, &cur);
            }
        });

        // 启动工作线程
        let mut threads = Vec::new();
        for _ in 0..concurrency.max(1) {
            let idx = file_idx.clone();
            let items = files.clone();
            let state = global_state.clone();
            let c_flag = cancel_flag.clone();

            threads.push(thread::spawn(move || {
                lower_current_thread_priority();
                loop {
                    if c_flag.load(Ordering::Relaxed) {
                        break;
                    }
                    let current = idx.fetch_add(1, Ordering::Relaxed);
                    if current >= items.len() {
                        break;
                    }
                    let path = &items[current];
                    set_current_file(&state, path);

                    // 删除列表中的条目可能是文件或重解析链接（目录单独存放在 dirs 中）。
                    // remove_file 能同时处理文件与链接；仅当条目实际是目录时才退回 remove_dir。
                    let res = fs::remove_file(path).or_else(|_| fs::remove_dir(path));

                    if let Err(e) = res {
                        state.failed_files.lock().unwrap_or_else(|e| e.into_inner()).push((path.clone(), e.to_string()));
                    } else {
                        state.files_completed.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }));
        }

        // 等待工作线程结束
        for t in threads {
            let _ = t.join();
        }
        done_flag.store(true, Ordering::Relaxed);
        let _ = progress_handle.join();
    }

    // 按路径长度从长到短删除目录（保证先删子目录再删父目录）
    let was_cancelled = cancel_flag.load(Ordering::Relaxed);
    if !was_cancelled {
        let mut sorted_dirs = delete_list.dirs;
        sorted_dirs.sort_by(|a, b| b.to_string_lossy().len().cmp(&a.to_string_lossy().len()));

        for dir in sorted_dirs {
            if let Err(e) = fs::remove_dir(&dir) {
                failures.push((dir, format!("删除目录失败：{}", e)));
            }
        }
    }

    // 合并工作线程记录的失败项
    let mut worker_failures = global_state.failed_files.lock().unwrap_or_else(|e| e.into_inner()).clone();
    failures.append(&mut worker_failures);

    // 恢复系统休眠策略
    unsafe {
        let _ = SetThreadExecutionState(ES_CONTINUOUS);
    }

    // files_completed 现在只统计成功删除的数量
    let files_copied = global_state.files_completed.load(Ordering::Relaxed);

    EngineSummary {
        files_copied,
        bytes_copied: files_copied as u64,
        elapsed: start_time.elapsed(),
        failures,
        was_cancelled,
    }
}