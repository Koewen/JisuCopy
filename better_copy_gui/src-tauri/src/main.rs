// 在 Windows 发布版本中禁止额外弹出控制台窗口，请勿删除！
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
  better_copy_gui_lib::run();
}