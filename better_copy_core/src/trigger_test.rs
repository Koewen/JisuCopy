use std::thread;
use std::time::Duration;
use better_copy_core::trigger::HotkeyTrigger;

fn main() {
    println!("正在启动热键拦截测试……");
    println!("请打开 Windows 资源管理器或切换到桌面，并尝试按下以下两组快捷键：");
    println!("  1. Ctrl+Shift+V（粘贴复制/剪切）");
    println!("  2. Ctrl+Shift+Delete（删除选中项）");

    let trigger = match HotkeyTrigger::start(|event| {
        match event {
            better_copy_core::trigger::HotkeyEvent::Paste { clipboard, destination } => {
                println!("\n*** 已触发粘贴事件 ***");
                println!("来源（复制的路径）：");
                for path in clipboard.paths {
                    println!("  - {:?}", path);
                }
                println!("解析到的目标目录：{:?}", destination);
            }
            better_copy_core::trigger::HotkeyEvent::Delete { sources } => {
                println!("\n*** 已触发删除事件 ***");
                println!("待删除的路径：");
                for path in sources {
                    println!("  - {:?}", path);
                }
            }
        }
    }) {
        Ok(t) => t,
        Err(e) => {
            println!("启动热键触发器失败：{}", e);
            return;
        }
    };

    println!("正在监听……按 Ctrl+C 退出此终端。");
    for i in 1..=60 {
        thread::sleep(Duration::from_secs(1));
        if i % 10 == 0 {
            println!("仍在监听……（已过 {} 秒）", i);
        }
    }

    println!("测试结束，释放热键触发器。");
    drop(trigger);
}