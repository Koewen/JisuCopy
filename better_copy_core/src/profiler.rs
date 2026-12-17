use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, GetDriveTypeW, GetVolumePathNameW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::DeviceIoControl;

/// 磁盘驱动器类型：可移动介质（U 盘、存储卡等）
const DRIVE_REMOVABLE: u32 = 2;
/// 磁盘驱动器类型：网络驱动器
const DRIVE_REMOTE: u32 = 4;

/// 设备控制码：查询卷对应的物理磁盘编号
const IOCTL_STORAGE_GET_DEVICE_NUMBER: u32 = 0x002d1080;
/// 设备控制码：查询存储设备属性
const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002d1400;

/// 存储属性编号：设备基础描述
const STORAGE_DEVICE_PROPERTY: i32 = 0;
/// 存储属性编号：寻道开销描述（用于区分机械硬盘与固态硬盘）
const STORAGE_DEVICE_SEEK_PENALTY_PROPERTY: i32 = 7;
/// 属性查询类型：标准查询
const PROPERTY_STANDARD_QUERY: i32 = 0;

/// 存储设备编号结构体
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct STORAGE_DEVICE_NUMBER {
    pub device_type: u32,
    pub device_number: u32,
    pub partition_number: u32,
}

/// 存储属性查询结构体
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct STORAGE_PROPERTY_QUERY {
    pub property_id: i32,
    pub query_type: i32,
    pub additional_parameters: [u8; 1],
}

/// 寻道开销描述符：incurs_seek_penalty 为 1 表示机械硬盘
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct DEVICE_SEEK_PENALTY_DESCRIPTOR {
    pub version: u32,
    pub size: u32,
    pub incurs_seek_penalty: u8,
}

/// 存储设备描述符：包含总线类型、是否支持命令队列等信息
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct STORAGE_DEVICE_DESCRIPTOR {
    pub version: u32,
    pub size: u32,
    pub device_type: u8,
    pub device_type_modifier: u8,
    pub removable_media: u8,
    pub command_queueing: u8,
    pub vendor_id_offset: u32,
    pub product_id_offset: u32,
    pub product_revision_offset: u32,
    pub serial_number_offset: u32,
    pub bus_type: u32,
    pub raw_properties_length: u32,
}

/// 设备类别：决定并发策略与读写方式
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceClass {
    /// 内置固态硬盘、NVMe 或支持 UASP 的 USB 固态硬盘
    SsdNvme,
    /// 无法明确判定的设备（按保守策略处理）
    Unknown,
    /// 传统 USB 大容量存储（BOT 协议或可移动介质）
    BotUsb,
    /// 机械硬盘（检测到寻道开销）
    Hdd,
}

impl DeviceClass {
    /// 各类设备的默认并发线程数
    pub fn default_concurrency(&self) -> usize {
        match self {
            DeviceClass::SsdNvme => 8,
            DeviceClass::BotUsb => 2,
            DeviceClass::Hdd => 1,
            DeviceClass::Unknown => 4,
        }
    }

    /// 是否为机械硬盘
    pub fn is_hdd(&self) -> bool {
        matches!(self, DeviceClass::Hdd)
    }

    /// 是否为 USB 存储设备
    pub fn is_usb(&self) -> bool {
        matches!(self, DeviceClass::BotUsb)
    }
}

/// 卷对应的设备画像
#[derive(Debug, Clone)]
pub struct DeviceProfile {
    pub class: DeviceClass,
    pub physical_device_number: Option<u32>,
    pub concurrency: usize,
    pub is_remote: bool,
    pub description: String,
}

/// 设备画像缓存：按卷路径缓存探测结果，避免每次任务重复查询
fn profile_cache() -> &'static Mutex<HashMap<String, DeviceProfile>> {
    static CACHE: OnceLock<Mutex<HashMap<String, DeviceProfile>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 获取路径所在卷的根路径（例如 D:\）
pub fn get_volume_path(path: &Path) -> Option<Vec<u16>> {
    let path_str = path.to_string_lossy();
    let wide_path: Vec<u16> = path_str.encode_utf16().chain(std::iter::once(0)).collect();
    let mut volume_path = vec![0u16; 512];
    unsafe {
        let res = GetVolumePathNameW(
            PCWSTR(wide_path.as_ptr()),
            volume_path.as_mut_slice(),
        );
        if res.is_ok() {
            if let Some(pos) = volume_path.iter().position(|&x| x == 0) {
                volume_path.truncate(pos);
            }
            Some(volume_path)
        } else {
            None
        }
    }
}

/// 去掉卷路径末尾的反斜杠并转换为设备路径（例如 C:\ -> \\.\C:）
fn make_volume_device_path(volume_path: &[u16]) -> Vec<u16> {
    let mut s = String::from_utf16_lossy(volume_path);
    if s.ends_with('\\') {
        s.pop();
    }
    if s.len() == 2 && s.chars().next().map(|c| c.is_ascii_alphabetic()).unwrap_or(false) && s.ends_with(':') {
        s = format!("\\\\.\\{}", s);
    }
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 打开卷句柄。传入 0 作为访问权限即可查询设备控制码，不需要管理员权限。
fn open_volume(device_path: &[u16]) -> Option<HANDLE> {
    unsafe {
        let handle = CreateFileW(
            PCWSTR(device_path.as_ptr()),
            0, // 查询设备属性不需要具体访问权限
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        );
        if let Ok(h) = handle {
            if h == INVALID_HANDLE_VALUE {
                None
            } else {
                Some(h)
            }
        } else {
            None
        }
    }
}

/// 探测路径所在卷的设备类型（带缓存）。
pub fn profile_device(path: &Path) -> DeviceProfile {
    let volume_path_wide = match get_volume_path(path) {
        Some(vp) => vp,
        None => {
            return DeviceProfile {
                class: DeviceClass::Unknown,
                physical_device_number: None,
                concurrency: DeviceClass::Unknown.default_concurrency(),
                is_remote: false,
                description: "未知卷路径".to_string(),
            };
        }
    };

    // 先查缓存，同一卷只探测一次
    let cache_key = String::from_utf16_lossy(&volume_path_wide).to_lowercase();
    if let Ok(guard) = profile_cache().lock() {
        if let Some(cached) = guard.get(&cache_key) {
            return cached.clone();
        }
    }

    let profile = detect_device(&volume_path_wide);

    if let Ok(mut guard) = profile_cache().lock() {
        guard.insert(cache_key, profile.clone());
    }
    profile
}

/// 真正执行设备探测的逻辑：读取驱动器类型、寻道开销、总线类型与命令队列。
fn detect_device(volume_path_wide: &[u16]) -> DeviceProfile {
    // 补齐末尾反斜杠与空终止符，供 GetDriveTypeW 使用
    let mut volume_path_with_null = volume_path_wide.to_vec();
    if !volume_path_with_null.ends_with(&[92]) && !volume_path_with_null.ends_with(&[0]) {
        volume_path_with_null.push(92); // 追加末尾反斜杠 '\'
    }
    volume_path_with_null.push(0);

    let drive_type = unsafe { GetDriveTypeW(PCWSTR(volume_path_with_null.as_ptr())) };
    if drive_type == DRIVE_REMOTE {
        return DeviceProfile {
            class: DeviceClass::Unknown,
            physical_device_number: None,
            concurrency: 2, // 网络复制使用低并发，避免拥塞
            is_remote: true,
            description: "网络驱动器".to_string(),
        };
    }
    if drive_type == DRIVE_REMOVABLE {
        return DeviceProfile {
            class: DeviceClass::BotUsb,
            physical_device_number: None,
            concurrency: DeviceClass::BotUsb.default_concurrency(),
            is_remote: false,
            description: "可移动存储设备（U 盘/存储卡等）".to_string(),
        };
    }

    let device_path = make_volume_device_path(volume_path_wide);
    let handle = match open_volume(&device_path) {
        Some(h) => h,
        None => {
            // 无法打开卷时按未知设备保守处理
            return DeviceProfile {
                class: DeviceClass::Unknown,
                physical_device_number: None,
                concurrency: DeviceClass::Unknown.default_concurrency(),
                is_remote: false,
                description: "本地驱动器（无法打开卷）".to_string(),
            };
        }
    };

    // 第一步：获取物理磁盘编号，用于判断源盘和目标盘是否在同一块物理盘上
    let mut device_number: Option<u32> = None;
    let mut sdn = STORAGE_DEVICE_NUMBER {
        device_type: 0,
        device_number: 0,
        partition_number: 0,
    };
    let mut bytes_returned = 0u32;
    unsafe {
        let res = DeviceIoControl(
            handle,
            IOCTL_STORAGE_GET_DEVICE_NUMBER,
            None,
            0,
            Some(&mut sdn as *mut _ as *mut std::ffi::c_void),
            std::mem::size_of::<STORAGE_DEVICE_NUMBER>() as u32,
            Some(&mut bytes_returned),
            None,
        );
        if res.is_ok() {
            device_number = Some(sdn.device_number);
        }
    }

    // 第二步：查询寻道开销，区分机械硬盘与固态硬盘
    let mut incurs_seek_penalty = None;
    let query_seek = STORAGE_PROPERTY_QUERY {
        property_id: STORAGE_DEVICE_SEEK_PENALTY_PROPERTY,
        query_type: PROPERTY_STANDARD_QUERY,
        additional_parameters: [0],
    };
    let mut seek_penalty_desc = DEVICE_SEEK_PENALTY_DESCRIPTOR {
        version: 0,
        size: 0,
        incurs_seek_penalty: 0,
    };
    unsafe {
        let res = DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            Some(&query_seek as *const _ as *const std::ffi::c_void),
            std::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            Some(&mut seek_penalty_desc as *mut _ as *mut std::ffi::c_void),
            std::mem::size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>() as u32,
            Some(&mut bytes_returned),
            None,
        );
        if res.is_ok() {
            incurs_seek_penalty = Some(seek_penalty_desc.incurs_seek_penalty != 0);
        }
    }

    // 第三步：查询总线类型与是否支持命令队列（区分 UASP 与 BOT）
    let mut bus_type = None;
    let mut command_queuing = None;
    let query_dev = STORAGE_PROPERTY_QUERY {
        property_id: STORAGE_DEVICE_PROPERTY,
        query_type: PROPERTY_STANDARD_QUERY,
        additional_parameters: [0],
    };
    let mut dev_desc = STORAGE_DEVICE_DESCRIPTOR {
        version: 0,
        size: 0,
        device_type: 0,
        device_type_modifier: 0,
        removable_media: 0,
        command_queueing: 0,
        vendor_id_offset: 0,
        product_id_offset: 0,
        product_revision_offset: 0,
        serial_number_offset: 0,
        bus_type: 0,
        raw_properties_length: 0,
    };
    unsafe {
        let res = DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            Some(&query_dev as *const _ as *const std::ffi::c_void),
            std::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            Some(&mut dev_desc as *mut _ as *mut std::ffi::c_void),
            std::mem::size_of::<STORAGE_DEVICE_DESCRIPTOR>() as u32,
            Some(&mut bytes_returned),
            None,
        );
        if res.is_ok() {
            bus_type = Some(dev_desc.bus_type);
            command_queuing = Some(dev_desc.command_queueing != 0);
        }
    }

    unsafe {
        let _ = CloseHandle(handle);
    }

    // 根据探测结果判定设备类别与中文描述
    let class;
    let description;

    match incurs_seek_penalty {
        Some(true) => {
            class = DeviceClass::Hdd;
            description = "机械硬盘（检测到寻道开销）".to_string();
        }
        Some(false) => {
            // 没有寻道开销即固态硬盘，再按总线类型细分
            if let Some(bus) = bus_type {
                if bus == 7 { // 总线类型：USB
                    if command_queuing == Some(true) {
                        class = DeviceClass::SsdNvme;
                        description = "USB 固态硬盘（已启用 UASP 命令队列）".to_string();
                    } else {
                        class = DeviceClass::BotUsb;
                        description = "USB 存储设备（BOT 协议，无命令队列）".to_string();
                    }
                } else if bus == 17 {
                    class = DeviceClass::SsdNvme;
                    description = "内置 NVMe 固态硬盘".to_string();
                } else if bus == 11 {
                    class = DeviceClass::SsdNvme;
                    description = "内置 SATA 固态硬盘".to_string();
                } else {
                    class = DeviceClass::SsdNvme;
                    description = format!("固态硬盘（总线类型 {}）", bus);
                }
            } else {
                class = DeviceClass::SsdNvme;
                description = "固态硬盘（无寻道开销，总线类型未知）".to_string();
            }
        }
        None => {
            // 寻道开销未知时，根据总线类型判断，否则归为未知设备
            if let Some(bus) = bus_type {
                if bus == 7 {
                    if command_queuing == Some(true) {
                        class = DeviceClass::SsdNvme;
                        description = "USB 固态硬盘（UASP，寻道开销未知）".to_string();
                    } else {
                        class = DeviceClass::BotUsb;
                        description = "USB 存储设备（BOT，寻道开销未知）".to_string();
                    }
                } else {
                    class = DeviceClass::Unknown;
                    description = format!("本地驱动器（总线类型 {}，寻道开销未知）", bus);
                }
            } else {
                class = DeviceClass::Unknown;
                description = "本地驱动器（寻道开销与总线类型均未知）".to_string();
            }
        }
    }

    DeviceProfile {
        class,
        physical_device_number: device_number,
        concurrency: class.default_concurrency(),
        is_remote: false,
        description,
    }
}

/// 返回路径所在卷的卷序列号。
/// 判断“是否同一卷”（同卷移动可直接改名）必须用卷序列号，
/// 因为同一块物理盘上的不同分区共享物理盘编号，但属于不同卷。
pub fn get_volume_serial(path: &Path) -> Option<u32> {
    let mut volume_path = get_volume_path(path)?;
    // GetVolumeInformationW 需要形如 "C:\" 的根路径并带空终止符
    if volume_path.last() != Some(&92) {
        volume_path.push(92); // 追加反斜杠 '\'
    }
    volume_path.push(0);

    let mut serial = 0u32;
    unsafe {
        // windows 0.58 签名：缓冲区为 Option<&mut [u16]>，长度由切片推导
        let res = windows::Win32::Storage::FileSystem::GetVolumeInformationW(
            PCWSTR(volume_path.as_ptr()),
            None,
            Some(&mut serial),
            None,
            None,
            None,
        );
        if res.is_ok() {
            Some(serial)
        } else {
            None
        }
    }
}

/// 获取指定卷的可用剩余空间（字节）
pub fn get_disk_free_space(volume_path: &[u16]) -> Option<u64> {
    unsafe {
        let mut free_bytes = 0u64;
        let res = windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
            PCWSTR(volume_path.as_ptr()),
            Some(&mut free_bytes),
            None,
            None,
        );
        if res.is_ok() {
            Some(free_bytes)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_profile_device() {
        let path = Path::new("C:\\");
        let profile = profile_device(path);
        println!("设备画像：{:?}", profile);
        assert!(!profile.description.is_empty());
    }
}