use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::core::PCWSTR;
use windows::Win32::Storage::FileSystem::{
    CreateFileW, GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};

// Win32 文件属性位：重解析点（目录联接、符号链接等）
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

#[derive(Debug, Clone)]
pub struct CopyItem {
    pub src_path: PathBuf,
    pub dest_path: PathBuf,
    pub src_wide: Vec<u16>,
    pub dest_wide: Vec<u16>,
    pub size: u64,
    pub is_dir: bool,
    pub creation_time: u64,
    pub last_access_time: u64,
    pub last_write_time: u64,
    /// 目标文件已存在时是否允许覆盖（由冲突处理结果决定）
    pub overwrite: bool,
}

/// 目标位置已存在同名文件时的冲突记录
#[derive(Debug, Clone)]
pub struct Conflict {
    pub src_path: PathBuf,
    pub dest_path: PathBuf,
    pub src_size: u64,
    pub dest_size: u64,
    /// 源文件最后修改时间（Unix 毫秒，用于界面比较新旧）
    pub src_time_ms: u64,
    /// 目标文件最后修改时间（Unix 毫秒）
    pub dest_time_ms: u64,
    /// 源文件原始时间戳（复制完成后用于还原目标文件时间）
    pub creation_time: u64,
    pub last_access_time: u64,
    pub last_write_time: u64,
}

/// 用户在冲突提示中的选择
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictAction {
    /// 替换目标中的文件
    Overwrite,
    /// 跳过该文件
    Skip,
    /// 保留两者（新文件使用“ - 副本”命名）
    KeepBoth,
}

/// 冲突处理结果统计
#[derive(Debug, Default, Clone, Copy)]
pub struct ResolveResult {
    pub overwritten: usize,
    pub skipped: usize,
    pub kept_both: usize,
}

#[derive(Debug, Default, Clone)]
pub struct WorkList {
    pub dirs: Vec<CopyItem>,
    pub small_files: Vec<CopyItem>,
    pub large_files: Vec<CopyItem>,
    pub total_files: usize,
    pub total_bytes: u64,
    pub skipped_links: Vec<(PathBuf, String)>,
    /// 目标位置已存在同名文件、等待用户决定的文件列表（尚未计入总数）
    pub conflicts: Vec<Conflict>,
}

/// 把 Windows FILETIME（自 1601-01-01 起的 100 纳秒数）转换为 Unix 毫秒时间戳
fn filetime_to_unix_ms(ft: u64) -> u64 {
    (ft / 10_000).saturating_sub(11_644_473_600_000)
}

/// 把路径转换为 Windows 长路径格式（以 \\?\ 为前缀），
/// 用于绕过 MAX_PATH（260 个字符）限制。该转换不要求路径实际存在。
pub fn ensure_long_path(path: &Path) -> PathBuf {
    let path_str = path.to_string_lossy().replace('/', "\\");
    if path_str.starts_with(r"\\?\") {
        return PathBuf::from(path_str);
    }
    
    // 相对路径按当前工作目录解析为绝对路径
    let abs_path = if Path::new(&path_str).is_absolute() {
        PathBuf::from(&path_str)
    } else {
        std::env::current_dir()
            .unwrap_or_default()
            .join(&path_str)
    };
    
    let abs_str = abs_path.to_string_lossy().replace('/', "\\");
    
    if abs_str.starts_with(r"\\") {
        // UNC 网络路径：\\server\share\path -> \\?\UNC\server\share\path
        let unc_part = &abs_str[2..];
        PathBuf::from(format!(r"\\?\UNC\{}", unc_part))
    } else {
        PathBuf::from(format!(r"\\?\{}", abs_str))
    }
}

/// 将路径编码为宽字符（UTF-16）并追加空终止符，供 Win32 接口使用。
fn encode_wide_path(path: &Path) -> Vec<u16> {
    path.to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect()
}

/// 递归遍历目录，构建复制工作列表。
fn walk_dir(
    src_dir: &Path,
    dest_dir: &Path,
    work_list: &mut WorkList,
    cancel_flag: Option<&Arc<AtomicBool>>,
    progress_callback: Option<&dyn Fn(usize)>,
) -> std::io::Result<()> {
    if let Some(cancel) = cancel_flag {
        if cancel.load(Ordering::SeqCst) {
            return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "操作已取消"));
        }
    }
    for entry in fs::read_dir(src_dir)? {
        if let Some(cancel) = cancel_flag {
            if cancel.load(Ordering::SeqCst) {
                return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "操作已取消"));
            }
        }
        let entry = entry?;
        // `src_dir` 已经是扩展长度（\\?\）形式，直接拼接枚举出的文件名即可保留该前缀，
        // 无需为每个条目重新规范化整条路径。
        let src_path = entry.path();
        let file_name = entry.file_name();
        let dest_path = dest_dir.join(&file_name);

        // DirEntry::metadata() 复用 read_dir 已通过 FindFirstFileW 取回的数据（不产生额外系统调用），
        // 且在 Windows 上不会跟随符号链接，正好等价于 symlink_metadata 的语义。
        let metadata = entry.metadata()?;
        let file_attr = metadata.file_attributes();
        
        // 跳过重解析点（目录联接环路、符号链接）并记录到跳过列表
        if (file_attr & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            work_list.skipped_links.push((src_path.clone(), "已跳过符号链接或目录联接".to_string()));
            continue;
        }

        let src_wide = encode_wide_path(&src_path);
        let dest_wide = encode_wide_path(&dest_path);
        
        let creation_time = metadata.creation_time();
        let last_access_time = metadata.last_access_time();
        let last_write_time = metadata.last_write_time();

        if metadata.is_dir() {
            // 防止递归复制目录（例如把文件夹复制到它自己内部）
            if is_self_copy(&src_path, dest_dir) {
                continue;
            }
            work_list.dirs.push(CopyItem {
                src_path: src_path.clone(),
                dest_path: dest_path.clone(),
                src_wide,
                dest_wide,
                size: 0,
                is_dir: true,
                creation_time,
                last_access_time,
                last_write_time,
                overwrite: false,
            });
            if let Some(cb) = progress_callback {
                cb(work_list.total_files);
            }
            walk_dir(&src_path, &dest_path, work_list, cancel_flag, progress_callback)?;
        } else {
            let size = metadata.len();
            // 目标位置已存在同名文件：先记录为冲突，等用户决定覆盖/跳过/保留两者
            if let Ok(dest_meta) = fs::symlink_metadata(&dest_path) {
                let dest_time = dest_meta.last_write_time();
                work_list.conflicts.push(Conflict {
                    src_path: src_path.clone(),
                    dest_path: dest_path.clone(),
                    src_size: size,
                    dest_size: dest_meta.len(),
                    src_time_ms: filetime_to_unix_ms(last_write_time),
                    dest_time_ms: filetime_to_unix_ms(dest_time),
                    creation_time,
                    last_access_time,
                    last_write_time,
                });
                if let Some(cb) = progress_callback {
                    cb(work_list.total_files);
                }
                continue;
            }
            let item = CopyItem {
                src_path,
                dest_path,
                src_wide,
                dest_wide,
                size,
                is_dir: false,
                creation_time,
                last_access_time,
                last_write_time,
                overwrite: false,
            };
            work_list.total_files += 1;
            work_list.total_bytes += size;
            if let Some(cb) = progress_callback {
                cb(work_list.total_files);
            }

            if size < 1_048_576 {
                work_list.small_files.push(item);
            } else {
                work_list.large_files.push(item);
            }
        }
    }
    Ok(())
}

/// 构建扁平化的工作列表：目录、小文件、大文件分别入队。
pub fn build_work_list(
    sources: &[PathBuf],
    dest_root: &Path,
    cancel_flag: Option<&Arc<AtomicBool>>,
    progress_callback: Option<&dyn Fn(usize)>,
) -> std::io::Result<WorkList> {
    let mut work_list = WorkList::default();
    let dest_root_long = ensure_long_path(dest_root);
    let mut planned_dests = std::collections::HashSet::new();

    for source in sources {
        if let Some(cancel) = cancel_flag {
            if cancel.load(Ordering::SeqCst) {
                return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "操作已取消"));
            }
        }
        let src_long = ensure_long_path(source);
        let metadata = fs::symlink_metadata(&src_long)?;
        let file_attr = metadata.file_attributes();

        // 跳过位于根路径的重解析点并记录
        if (file_attr & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            work_list.skipped_links.push((src_long.clone(), "已跳过根路径的符号链接或目录联接".to_string()));
            continue;
        }

        let file_name = match source.file_name() {
            Some(name) => name,
            None => continue, // 跳过 C:\ 这类没有文件名的根路径
        };
        let mut target_dest = dest_root_long.join(file_name);

        // 处理自我复制以及同名目标已存在的情况（自动追加“副本”后缀）
        let mut counter = 1;
        let mut check_dest = target_dest.clone();
        while is_self_copy(&src_long, &check_dest) || planned_dests.contains(&check_dest) {
            let stem = target_dest.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            let ext = target_dest.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
            let suffix = if counter == 1 {
                " - 副本".to_string()
            } else {
                format!(" - 副本 ({})", counter)
            };
            let new_name = format!("{}{}{}", stem, suffix, ext);
            check_dest = dest_root_long.join(new_name);
            counter += 1;
        }
        target_dest = check_dest;
        planned_dests.insert(target_dest.clone());
        
        let src_wide = encode_wide_path(&src_long);
        let dest_wide = encode_wide_path(&target_dest);
        
        let creation_time = metadata.creation_time();
        let last_access_time = metadata.last_access_time();
        let last_write_time = metadata.last_write_time();

        if metadata.is_dir() {
            work_list.dirs.push(CopyItem {
                src_path: src_long.clone(),
                dest_path: target_dest.clone(),
                src_wide,
                dest_wide,
                size: 0,
                is_dir: true,
                creation_time,
                last_access_time,
                last_write_time,
                overwrite: false,
            });
            if let Some(cb) = progress_callback {
                cb(work_list.total_files);
            }
            walk_dir(&src_long, &target_dest, &mut work_list, cancel_flag, progress_callback)?;
        } else {
            let size = metadata.len();
            // 目标文件已存在：记录为冲突，等待用户决定
            if let Ok(dest_meta) = fs::symlink_metadata(&target_dest) {
                let dest_time = dest_meta.last_write_time();
                work_list.conflicts.push(Conflict {
                    src_path: src_long,
                    dest_path: target_dest,
                    src_size: size,
                    dest_size: dest_meta.len(),
                    src_time_ms: filetime_to_unix_ms(last_write_time),
                    dest_time_ms: filetime_to_unix_ms(dest_time),
                    creation_time,
                    last_access_time,
                    last_write_time,
                });
                if let Some(cb) = progress_callback {
                    cb(work_list.total_files);
                }
                continue;
            }
            let item = CopyItem {
                src_path: src_long,
                dest_path: target_dest,
                src_wide,
                dest_wide,
                size,
                is_dir: false,
                creation_time,
                last_access_time,
                last_write_time,
                overwrite: false,
            };
            work_list.total_files += 1;
            work_list.total_bytes += size;
            if let Some(cb) = progress_callback {
                cb(work_list.total_files);
            }

            if size < 1_048_576 {
                work_list.small_files.push(item);
            } else {
                work_list.large_files.push(item);
            }
        }
    }

    Ok(work_list)
}

/// 根据用户的冲突选择，把冲突文件加入（或剔除出）工作列表，并更新总数。
/// 覆盖的文件标记 overwrite=true；保留两者会生成不冲突的“ - 副本”文件名。
pub fn apply_conflict_decisions(work_list: &mut WorkList, actions: &[ConflictAction]) -> ResolveResult {
    let mut result = ResolveResult::default();
    let conflicts: Vec<Conflict> = work_list.conflicts.drain(..).collect();

    for (index, conflict) in conflicts.into_iter().enumerate() {
        let action = actions.get(index).copied().unwrap_or(ConflictAction::Skip);
        match action {
            ConflictAction::Skip => {
                result.skipped += 1;
                continue;
            }
            ConflictAction::Overwrite => {
                result.overwritten += 1;
            }
            ConflictAction::KeepBoth => {
                result.kept_both += 1;
            }
        }

        let (dest_path, overwrite) = match action {
            ConflictAction::KeepBoth => (unique_copy_dest(&conflict.dest_path), false),
            _ => (conflict.dest_path.clone(), true),
        };
        let src_wide = encode_wide_path(&conflict.src_path);
        let dest_wide = encode_wide_path(&dest_path);
        let size = conflict.src_size;
        let item = CopyItem {
            src_path: conflict.src_path,
            dest_path,
            src_wide,
            dest_wide,
            size,
            is_dir: false,
            creation_time: conflict.creation_time,
            last_access_time: conflict.last_access_time,
            last_write_time: conflict.last_write_time,
            overwrite,
        };

        work_list.total_files += 1;
        work_list.total_bytes += size;
        if size < 1_048_576 {
            work_list.small_files.push(item);
        } else {
            work_list.large_files.push(item);
        }
    }

    result
}

/// 为“保留两者”生成不冲突的新文件名（追加“ - 副本”后缀，已存在则递增编号）
fn unique_copy_dest(dest_path: &Path) -> PathBuf {
    let parent = dest_path.parent().unwrap_or_else(|| Path::new(""));
    let stem = dest_path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let ext = dest_path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let mut counter = 1u64;
    loop {
        let suffix = if counter == 1 {
            " - 副本".to_string()
        } else {
            format!(" - 副本 ({})", counter)
        };
        let candidate = parent.join(format!("{}{}{}", stem, suffix, ext));
        if fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
        counter += 1;
    }
}

#[derive(Debug, Default, Clone)]
pub struct DeleteList {
    pub files: Vec<PathBuf>,
    pub dirs: Vec<PathBuf>,
}

/// 递归遍历目录，构建待删除列表。
fn walk_dir_for_delete(
    dir: &Path,
    delete_list: &mut DeleteList,
    cancel_flag: Option<&Arc<AtomicBool>>,
    progress_callback: Option<&dyn Fn(usize)>,
) -> std::io::Result<()> {
    if let Some(cancel) = cancel_flag {
        if cancel.load(Ordering::SeqCst) {
            return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "操作已取消"));
        }
    }
    for entry in fs::read_dir(dir)? {
        if let Some(cancel) = cancel_flag {
            if cancel.load(Ordering::SeqCst) {
                return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "操作已取消"));
            }
        }
        let entry = entry?;
        // 传入此函数的目录已是扩展长度路径（\\?\）。
        let path = entry.path();
        // 与 walk_dir 相同：复用枚举数据，避免额外的属性查询调用。
        let metadata = entry.metadata()?;
        
        let file_attr = metadata.file_attributes();
        if (file_attr & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            // 不进入重解析点内部，仅将其当作文件删除链接本身。
            delete_list.files.push(path);
            if let Some(cb) = progress_callback {
                cb(delete_list.files.len());
            }
            continue;
        }

        if metadata.is_dir() {
            delete_list.dirs.push(path.clone());
            walk_dir_for_delete(&path, delete_list, cancel_flag, progress_callback)?;
        } else {
            delete_list.files.push(path);
            if let Some(cb) = progress_callback {
                cb(delete_list.files.len());
            }
        }
    }
    Ok(())
}

/// 构建扁平化的待删除列表：文件与目录分开存放。
pub fn build_delete_list(
    sources: &[PathBuf],
    cancel_flag: Option<&Arc<AtomicBool>>,
    progress_callback: Option<&dyn Fn(usize)>,
) -> std::io::Result<DeleteList> {
    let mut delete_list = DeleteList::default();

    for source in sources {
        if let Some(cancel) = cancel_flag {
            if cancel.load(Ordering::SeqCst) {
                return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "操作已取消"));
            }
        }
        let src_long = ensure_long_path(source);
        let metadata = fs::symlink_metadata(&src_long)?;
        let file_attr = metadata.file_attributes();

        if (file_attr & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            delete_list.files.push(src_long);
            if let Some(cb) = progress_callback {
                cb(delete_list.files.len());
            }
            continue;
        }

        if metadata.is_dir() {
            delete_list.dirs.push(src_long.clone());
            walk_dir_for_delete(&src_long, &mut delete_list, cancel_flag, progress_callback)?;
        } else {
            delete_list.files.push(src_long);
            if let Some(cb) = progress_callback {
                cb(delete_list.files.len());
            }
        }
    }

    Ok(delete_list)
}

pub fn get_file_identity(path: &Path) -> Option<(u32, u64)> {
    let path_wide: Vec<u16> = path.to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let handle = CreateFileW(
            PCWSTR(path_wide.as_ptr()),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        );
        
        if let Ok(h) = handle {
            if h != INVALID_HANDLE_VALUE {
                let mut info = BY_HANDLE_FILE_INFORMATION::default();
                let res = GetFileInformationByHandle(h, &mut info);
                let _ = CloseHandle(h);
                if res.is_ok() {
                    let file_index = ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64);
                    return Some((info.dwVolumeSerialNumber, file_index));
                }
            }
        }
    }
    None
}

pub fn is_self_copy(src: &Path, dest: &Path) -> bool {
    // 快速词法预检：除非两条路径相等或一条嵌套在另一条之内，
    // 否则它们不可能是同一目录，可直接跳过全部句柄查询。
    // 这样在遍历目录时每个条目最多可省去 4 次 CreateFileW 调用。
    let src_low = src.to_string_lossy().to_lowercase();
    let dest_low = dest.to_string_lossy().to_lowercase();
    let nested = |a: &str, b: &str| -> bool {
        // 当 a 等于 b 或 a 位于 b 之下时返回 true
        a == b
            || (a.starts_with(b)
                && (b.ends_with('\\') || a.as_bytes().get(b.len()) == Some(&b'\\')))
    };
    if !nested(&src_low, &dest_low) && !nested(&dest_low, &src_low) {
        return false;
    }

    // 1. 直接比较卷序列号与文件索引号
    if let (Some(src_id), Some(dest_id)) = (get_file_identity(src), get_file_identity(dest)) {
        if src_id == dest_id {
            return true;
        }
    }

    // 2. 比较父目录标识并按大小写不敏感方式比较文件名
    if let (Some(src_parent), Some(dest_parent)) = (src.parent(), dest.parent()) {
        if let (Some(src_p_id), Some(dest_p_id)) = (get_file_identity(src_parent), get_file_identity(dest_parent)) {
            if src_p_id == dest_p_id {
                if let (Some(src_name), Some(dest_name)) = (src.file_name(), dest.file_name()) {
                    let src_str = src_name.to_string_lossy().to_lowercase();
                    let dest_str = dest_name.to_string_lossy().to_lowercase();
                    if src_str == dest_str {
                        return true;
                    }
                }
            }
        }
    }

    false
}

