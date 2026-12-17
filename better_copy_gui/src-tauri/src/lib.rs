mod glass;
mod settings;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering, AtomicU64};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tauri::{Manager, Emitter, Listener};
use settings::{AppState, Settings};

/// 复制开始事件载荷
#[derive(Clone, serde::Serialize)]
struct StartPayload {
    sources: Vec<String>,
    destination: String,
    description: String,
    concurrency: usize,
    total_files: usize,
    total_bytes: u64,
}

/// 进度更新事件载荷
#[derive(Clone, serde::Serialize)]
struct ProgressPayload {
    files_completed: usize,
    bytes_completed: u64,
    speed_mbps: f64,
    eta_seconds: f64,
    total_files: usize,
    total_bytes: u64,
    current_file: String,
}

/// 冲突提示中的单个文件信息
#[derive(Clone, serde::Serialize)]
struct ConflictItemPayload {
    name: String,
    src_size: u64,
    dest_size: u64,
    /// 源文件最后修改时间（Unix 毫秒）
    src_time: u64,
    /// 目标文件最后修改时间（Unix 毫秒）
    dest_time: u64,
}

/// 冲突询问事件载荷
#[derive(Clone, serde::Serialize)]
struct ConflictAskPayload {
    items: Vec<ConflictItemPayload>,
    total_files: usize,
    total_bytes: u64,
}

/// 前端回传的冲突决定（按冲突顺序，与 items 一一对应）
#[derive(Clone, serde::Deserialize)]
struct ConflictDecisionPayload {
    actions: Vec<String>,
}

/// 冲突决定共享状态：工作线程等待，事件监听线程写入
type ConflictAnswerState = Arc<(Mutex<Option<Vec<String>>>, std::sync::Condvar)>;

/// 任务结束事件载荷
#[derive(Clone, serde::Serialize)]
struct CompletePayload {
    files_copied: usize,
    bytes_copied: u64,
    failures: Vec<(String, String)>,
    was_cancelled: bool,
    skipped: usize,
}

/// 后台任务队列中的任务类型
enum Job {
    CopyMove {
        sources: Vec<PathBuf>,
        dest: PathBuf,
        is_move: bool,
    },
    Delete {
        sources: Vec<PathBuf>,
    },
}

/// 把进度窗口放到鼠标所在显示器的右下角，保证不超出该显示器的边界。
/// 找不到鼠标所在显示器时退回当前显示器或主显示器。
pub(crate) fn position_on_active_monitor(window: &tauri::WebviewWindow) {
    const MARGIN_RIGHT: i32 = 24;
    const MARGIN_BOTTOM: i32 = 72; // 预留底部任务栏的高度
    let win_size = match window.outer_size() {
        Ok(s) => s,
        Err(_) => return,
    };

    let monitor = window
        .cursor_position()
        .ok()
        .and_then(|cursor| {
            window.available_monitors().ok().and_then(|list| {
                list.into_iter().find(|m| {
                    let pos = m.position();
                    let size = m.size();
                    let cx = cursor.x as i32;
                    let cy = cursor.y as i32;
                    cx >= pos.x
                        && cy >= pos.y
                        && cx < pos.x + size.width as i32
                        && cy < pos.y + size.height as i32
                })
            })
        })
        .or_else(|| window.current_monitor().ok().flatten())
        .or_else(|| window.primary_monitor().ok().flatten());

    let Some(monitor) = monitor else {
        return;
    };
    let mon_pos = monitor.position();
    let mon_size = monitor.size();
    let x = (mon_pos.x + mon_size.width as i32 - win_size.width as i32 - MARGIN_RIGHT).max(mon_pos.x);
    let y = (mon_pos.y + mon_size.height as i32 - win_size.height as i32 - MARGIN_BOTTOM).max(mon_pos.y);
    let _ = window.set_position(tauri::Position::Physical(tauri::PhysicalPosition::new(x, y)));
}

/// 显示设置窗口（不存在则忽略）；双击桌面“BetterCopy 设置”图标或主窗口齿轮按钮都会走到这里
pub(crate) fn show_settings_window(app: &tauri::AppHandle) {
    if let Some(w) = app.get_webview_window("settings") {
        let _ = w.show();
        let _ = w.set_focus();
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
  let start_settings = std::env::args().any(|a| a == "--settings");
  tauri::Builder::default()
    .plugin(tauri_plugin_single_instance::init(move |app, args, _cwd| {
        if args.iter().any(|a| a == "--settings") {
            show_settings_window(app);
        } else if let Some(window) = app.get_webview_window("main") {
            position_on_active_monitor(&window);
            let _ = window.show();
            let _ = window.set_focus();
        }
    }))
    .invoke_handler(tauri::generate_handler![
        settings::get_settings,
        settings::get_glass_state,
        settings::update_settings,
        settings::reset_settings,
        settings::open_settings,
        settings::close_settings,
        settings::preview_main_window,
        settings::rebuild_desktop_shortcut,
        settings::get_autostart,
        settings::set_autostart
    ])
    .setup(move |app| {
      let app_handle = app.handle().clone();
      let window = app.get_webview_window("main").unwrap();

      // ========== 玻璃设置与共享状态 ==========
      let mut initial: Settings = settings::load_settings(&app_handle);
      initial.clamp();
      let state = Arc::new(AppState {
          app: app_handle.clone(),
          settings: std::sync::RwLock::new(initial),
          version: AtomicU64::new(1),
          glass: Mutex::new(std::collections::HashMap::new()),
      });
      app.manage(state.clone());

      // ========== 设置窗口（默认隐藏，--settings 或点击齿轮/桌面图标时显示） ==========
      let settings_win = tauri::WebviewWindowBuilder::new(
          app,
          "settings",
          tauri::WebviewUrl::App("settings.html".into()),
      )
      .title("BetterCopy 设置")
      .inner_size(760.0, 600.0)
      .min_inner_size(680.0, 520.0)
      .resizable(true)
      .decorations(false)
      .transparent(true)
      .visible(false)
      .center()
      .build()?;
      {
          let sw = settings_win.clone();
          settings_win.on_window_event(move |event| {
              if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                  api.prevent_close();
                  let _ = sw.hide();
              }
          });
      }

      // ========== 原生实时折射玻璃层（主窗口 + 设置窗口） ==========
      glass::spawn_surface(state.clone(), glass::SurfaceSpec {
          label: "main",
          title: "极速复制",
          capture_ms: 2000,
      });
      glass::spawn_surface(state.clone(), glass::SurfaceSpec {
          label: "settings",
          title: "BetterCopy 设置",
          capture_ms: 4000,
      });

      if start_settings {
          show_settings_window(&app_handle);
      }

      // 已移除托盘图标（无托盘版本）：完全隐蔽的常驻进程

      // 创建复制任务队列通道
      let (copy_tx, copy_rx) = std::sync::mpsc::channel::<Job>();

      // 共享的取消标志
      let cancel_flag = Arc::new(AtomicBool::new(false));
      let cancel_flag_clone = cancel_flag.clone();

      // 监听前端界面发来的取消事件
      let _id = app_handle.listen("copy-cancel", move |_event| {
          cancel_flag_clone.store(true, Ordering::SeqCst);
      });

      // 监听前端界面发来的隐藏窗口请求
      let window_hide = window.clone();
      let _id_hide = app_handle.listen("window-hide-request", move |_event| {
          let _ = window_hide.hide();
      });

      // 冲突决定共享状态：前端点击“替换/跳过/保留两者”后通过事件回传
      let conflict_answer: ConflictAnswerState = Arc::new((Mutex::new(None), std::sync::Condvar::new()));
      let conflict_answer_listener = conflict_answer.clone();
      let _id_conflict = app_handle.listen("conflict-decision", move |event| {
          if let Ok(decision) = serde_json::from_str::<ConflictDecisionPayload>(event.payload()) {
              let (lock, cv) = &*conflict_answer_listener;
              let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
              *guard = Some(decision.actions);
              cv.notify_all();
          }
      });

      let window_worker = window.clone();
      let cancel_flag_worker = cancel_flag.clone();
      let conflict_answer_worker = conflict_answer.clone();

      // 启动后台工作线程，按顺序逐个处理任务队列中的复制/删除任务
      thread::spawn(move || {
          while let Ok(job) = copy_rx.recv() {
              cancel_flag_worker.store(false, Ordering::SeqCst);

               match job {
                  Job::CopyMove { sources, dest, is_move } => {
                      // 提前发送开始事件，让进度窗口立即弹出
                      let _ = window_worker.emit("copy-start", StartPayload {
                          sources: sources.iter().map(|p| p.display().to_string()).collect(),
                          destination: dest.display().to_string(),
                          description: "正在分析文件……".to_string(),
                          concurrency: 4, // 占位值，分析完成后会替换为实际策略
                          total_files: 0,
                          total_bytes: 0,
                      });

                      position_on_active_monitor(&window_worker);
                      let _ = window_worker.show();
                      let _ = window_worker.set_progress_bar(tauri::window::ProgressBarState {
                          status: Some(tauri::window::ProgressBarStatus::Normal),
                          progress: Some(0),
                      });

                      let last_emit = std::cell::Cell::new(Instant::now());
                      let window_clone = window_worker.clone();
                      let progress_cb = |count| {
                          let now = Instant::now();
                          let last = last_emit.get();
                          if now.duration_since(last) >= Duration::from_millis(100) {
                              let _ = window_clone.emit("indexing-progress", count);
                              last_emit.set(now);
                          }
                      };

                      // 遍历目录树，构建工作列表
                      let mut work_list = match better_copy_core::walker::build_work_list(&sources, &dest, Some(&cancel_flag_worker), Some(&progress_cb)) {
                          Ok(wl) => wl,
                          Err(e) => {
                              let is_cancelled = e.kind() == std::io::ErrorKind::Interrupted || cancel_flag_worker.load(Ordering::SeqCst);
                              let _ = window_worker.emit("copy-complete", CompletePayload {
                                  files_copied: 0,
                                  bytes_copied: 0,
                                  failures: if is_cancelled { vec![] } else { vec![(dest.display().to_string(), format!("构建工作列表失败：{}", e))] },
                                  was_cancelled: is_cancelled,
                                  skipped: 0,
                              });
                              continue;
                          }
                      };

                      let mut skipped_count = 0usize;
                      // 处理目标已存在的同名文件：弹出 Windows 风格冲突提示，等待用户选择
                      if !work_list.conflicts.is_empty() {
                          let items: Vec<ConflictItemPayload> = work_list.conflicts.iter().map(|c| ConflictItemPayload {
                              name: c.src_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| c.src_path.display().to_string()),
                              src_size: c.src_size,
                              dest_size: c.dest_size,
                              src_time: c.src_time_ms,
                              dest_time: c.dest_time_ms,
                          }).collect();
                          let ask_payload = ConflictAskPayload {
                              items,
                              total_files: work_list.total_files,
                              total_bytes: work_list.total_bytes,
                          };
                          // 清空上一轮遗留的决定，确保本轮等待的是新回答
                          {
                              let (lock, _cv) = &*conflict_answer_worker;
                              let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                              *guard = None;
                          }
                          position_on_active_monitor(&window_worker);
                          let _ = window_worker.show();
                          let _ = window_worker.set_focus();
                          let _ = window_worker.emit("conflict-ask", ask_payload);

                          let mut answer: Option<Vec<String>> = None;
                          {
                              let (lock, cv) = &*conflict_answer_worker;
                              let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                              loop {
                                  if let Some(actions) = guard.take() {
                                      answer = Some(actions);
                                      break;
                                  }
                                  if cancel_flag_worker.load(Ordering::SeqCst) {
                                      break;
                                  }
                                  let (g, _) = cv.wait_timeout(guard, Duration::from_millis(120)).unwrap_or_else(|e| e.into_inner());
                                  guard = g;
                              }
                          }

                          match answer {
                              Some(actions) => {
                                  // 前端回传的操作字符串映射为内部枚举；缺失项按跳过处理
                                  let parsed: Vec<better_copy_core::walker::ConflictAction> = actions.iter().map(|a| match a.as_str() {
                                      "overwrite" => better_copy_core::walker::ConflictAction::Overwrite,
                                      "keepboth" => better_copy_core::walker::ConflictAction::KeepBoth,
                                      _ => better_copy_core::walker::ConflictAction::Skip,
                                  }).collect();
                                  let resolved = better_copy_core::walker::apply_conflict_decisions(&mut work_list, &parsed);
                                  skipped_count = resolved.skipped;
                              }
                              None => {
                                  // 等待期间用户取消：直接结束本次任务
                                  let _ = window_worker.emit("copy-complete", CompletePayload {
                                      files_copied: 0,
                                      bytes_copied: 0,
                                      failures: vec![],
                                      was_cancelled: true,
                                      skipped: 0,
                                  });
                                  continue;
                              }
                          }
                      }

                      let total_files = work_list.total_files;
                      let _ = window_worker.emit("indexing-progress", total_files);
                      let total_bytes = work_list.total_bytes;

                      if cancel_flag_worker.load(Ordering::SeqCst) {
                          let _ = window_worker.emit("copy-complete", CompletePayload {
                              files_copied: 0,
                              bytes_copied: 0,
                              failures: vec![],
                              was_cancelled: true,
                              skipped: 0,
                          });
                          continue;
                      }

                      // 设备感知调度：同时探测源盘与目标盘，输出并发数与策略说明
                      let plan = better_copy_core::engine::build_copy_plan(&sources, &dest);
                      let concurrency = plan.concurrency;

                      // 用实际数值重新发送开始事件
                      let _ = window_worker.emit("copy-start", StartPayload {
                          sources: sources.iter().map(|p| p.display().to_string()).collect(),
                          destination: dest.display().to_string(),
                          description: plan.label.clone(),
                          concurrency,
                          total_files,
                          total_bytes,
                      });

                      // 预检
                      let mut preflight_failed = false;
                      let mut preflight_errors = Vec::new();

                      // 1. 检查是否把目录复制到它自己内部
                      for src in &sources {
                          if dest.starts_with(src) {
                              preflight_failed = true;
                              preflight_errors.push((src.display().to_string(), "不能把目录复制到它自己内部。".to_string()));
                          }
                      }

                      // 2. 目标盘剩余空间预检：复制操作要求剩余空间不小于总大小的 1.05 倍
                      //    （移动操作中同卷改名不占空间，跨卷移动在引擎内部按实际复制处理，这里只拦截复制）
                      if !is_move {
                          let dest_full = match std::fs::canonicalize(&dest).or_else(|_| std::fs::create_dir_all(&dest).and_then(|_| std::fs::canonicalize(&dest))) {
                              Ok(path) => path,
                              Err(_) => dest.clone(),
                          };
                          if let Some(vp) = better_copy_core::profiler::get_volume_path(&dest_full) {
                              if let Some(free_bytes) = better_copy_core::profiler::get_disk_free_space(&vp) {
                                  let required = total_bytes.saturating_add(total_bytes / 20);
                                  if free_bytes < required {
                                      preflight_failed = true;
                                      preflight_errors.push((dest.display().to_string(), format!("磁盘空间不足：需要 {:.2} GB，可用 {:.2} GB", required as f64 / 1_073_741_824.0, free_bytes as f64 / 1_073_741_824.0)));
                                  }
                              }
                          }
                      }

                      // 3. 目标目录可写性探测
                      let time_num = std::time::SystemTime::now()
                          .duration_since(std::time::UNIX_EPOCH)
                          .unwrap_or_default()
                          .as_nanos();
                      let probe_file = dest.join(format!("better_copy_probe_{}.tmp", time_num));
                      if let Err(e) = std::fs::File::create(&probe_file).and_then(|_| std::fs::remove_file(&probe_file)) {
                          preflight_failed = true;
                          preflight_errors.push((dest.display().to_string(), format!("目标目录不可写：{}", e)));
                      }

                      if preflight_failed {
                          let _ = window_worker.set_progress_bar(tauri::window::ProgressBarState {
                              status: Some(tauri::window::ProgressBarStatus::Error),
                              progress: Some(100),
                          });
                          let _ = window_worker.emit("copy-complete", CompletePayload {
                              files_copied: 0,
                              bytes_copied: 0,
                              failures: preflight_errors,
                              was_cancelled: false,
                              skipped: 0,
                          });
                          continue;
                      }

                      if cancel_flag_worker.load(Ordering::SeqCst) {
                          let _ = window_worker.emit("copy-complete", CompletePayload {
                              files_copied: 0,
                              bytes_copied: 0,
                              failures: vec![],
                              was_cancelled: true,
                              skipped: 0,
                          });
                          continue;
                      }

                      // 启动复制引擎
                      let window_progress = window_worker.clone();
                      let start_time = Instant::now();
                      let last_update = Mutex::new(Instant::now());
                      let last_bytes = AtomicU64::new(0);
                      let last_files = std::sync::atomic::AtomicUsize::new(0);

                      let progress_cb = Box::new(move |completed_files: usize, completed_bytes: u64, current_file: &str| {
                          let now = Instant::now();
                          let mut last_up = last_update.lock().unwrap();
                          let elapsed_since_update = now.duration_since(*last_up);

                          if elapsed_since_update >= Duration::from_millis(100) {
                              let total_elapsed = now.duration_since(start_time);

                              let (speed, eta) = if total_bytes > 0 {
                                  let prev_bytes = last_bytes.load(Ordering::Relaxed);
                                  let delta_bytes = completed_bytes.saturating_sub(prev_bytes);
                                  let speed = if elapsed_since_update.as_secs_f64() > 0.0 {
                                      (delta_bytes as f64 / 1_048_576.0) / elapsed_since_update.as_secs_f64()
                                  } else {
                                      0.0
                                  };
                                  let avg_speed = if total_elapsed.as_secs_f64() > 0.0 {
                                      completed_bytes as f64 / total_elapsed.as_secs_f64()
                                  } else {
                                      0.0
                                  };
                                  let remaining_bytes = if total_bytes > completed_bytes {
                                      total_bytes - completed_bytes
                                  } else {
                                      0
                                  };
                                  let eta = if avg_speed > 0.0 {
                                      remaining_bytes as f64 / avg_speed
                                  } else {
                                      -1.0
                                  };
                                  last_bytes.store(completed_bytes, Ordering::Relaxed);
                                  (speed, eta)
                              } else {
                                  let prev_files = last_files.load(Ordering::Relaxed);
                                  let delta_files = completed_files.saturating_sub(prev_files);
                                  let speed = if elapsed_since_update.as_secs_f64() > 0.0 {
                                      delta_files as f64 / elapsed_since_update.as_secs_f64()
                                  } else {
                                      0.0
                                  };
                                  let avg_rate = if total_elapsed.as_secs_f64() > 0.0 {
                                      completed_files as f64 / total_elapsed.as_secs_f64()
                                  } else {
                                      0.0
                                  };
                                  let remaining_files = if total_files > completed_files {
                                      total_files - completed_files
                                  } else {
                                      0
                                  };
                                  let eta = if avg_rate > 0.0 {
                                      remaining_files as f64 / avg_rate
                                  } else {
                                      -1.0
                                  };
                                  last_files.store(completed_files, Ordering::Relaxed);
                                  (speed, eta)
                              };

                              *last_up = now;

                              let percent = if total_bytes > 0 {
                                  ((completed_bytes as f64 / total_bytes as f64) * 100.0) as u64
                              } else if total_files > 0 {
                                  ((completed_files as f64 / total_files as f64) * 100.0) as u64
                              } else {
                                  0
                              };

                              let _ = window_progress.set_progress_bar(tauri::window::ProgressBarState {
                                  status: Some(tauri::window::ProgressBarStatus::Normal),
                                  progress: Some(percent),
                              });

                              let _ = window_progress.emit("copy-progress", ProgressPayload {
                                  files_completed: completed_files,
                                  bytes_completed: completed_bytes,
                                  speed_mbps: speed,
                                  eta_seconds: eta,
                                  total_files,
                                  total_bytes,
                                  current_file: current_file.to_string(),
                              });
                          }
                      });

                      let summary = better_copy_core::engine::run_engine_with_work_list(
                          work_list,
                          &sources,
                          &dest,
                          is_move,
                          None,
                          cancel_flag_worker.clone(),
                          Some(progress_cb),
                      );

                      let has_failures = !summary.failures.is_empty();
                      let was_cancelled = summary.was_cancelled;

                      let final_status = if was_cancelled {
                          tauri::window::ProgressBarStatus::None
                      } else if has_failures {
                          tauri::window::ProgressBarStatus::Error
                      } else {
                          tauri::window::ProgressBarStatus::None
                      };

                      let _ = window_worker.set_progress_bar(tauri::window::ProgressBarState {
                          status: Some(final_status),
                          progress: Some(100),
                      });

                      let _ = window_worker.emit("copy-complete", CompletePayload {
                          files_copied: summary.files_copied,
                          bytes_copied: summary.bytes_copied,
                          failures: summary.failures.iter().map(|(p, e)| (p.display().to_string(), e.clone())).collect(),
                          was_cancelled,
                          skipped: skipped_count,
                      });
                  }
                  Job::Delete { sources } => {
                      if sources.is_empty() {
                          continue;
                      }

                      // 提前发送开始事件，让进度窗口立即弹出
                      let _ = window_worker.emit("copy-start", StartPayload {
                          sources: sources.iter().map(|p| p.display().to_string()).collect(),
                          destination: String::new(),
                          description: "正在分析文件……".to_string(),
                          concurrency: 4, // 占位值，分析完成后会替换为实际策略
                          total_files: 0,
                          total_bytes: 0,
                      });

                      position_on_active_monitor(&window_worker);
                      let _ = window_worker.show();
                      let _ = window_worker.set_progress_bar(tauri::window::ProgressBarState {
                          status: Some(tauri::window::ProgressBarStatus::Normal),
                          progress: Some(0),
                      });

                      let first_source = &sources[0];

                      let last_emit = std::cell::Cell::new(Instant::now());
                      let window_clone = window_worker.clone();
                      let progress_cb = |count| {
                          let now = Instant::now();
                          let last = last_emit.get();
                          if now.duration_since(last) >= Duration::from_millis(100) {
                              let _ = window_clone.emit("indexing-progress", count);
                              last_emit.set(now);
                          }
                      };

                      // 遍历目录树，构建待删除列表
                      let delete_list = match better_copy_core::walker::build_delete_list(&sources, Some(&cancel_flag_worker), Some(&progress_cb)) {
                          Ok(dl) => dl,
                          Err(e) => {
                              let is_cancelled = e.kind() == std::io::ErrorKind::Interrupted || cancel_flag_worker.load(Ordering::SeqCst);
                              let _ = window_worker.emit("copy-complete", CompletePayload {
                                  files_copied: 0,
                                  bytes_copied: 0,
                                  failures: if is_cancelled { vec![] } else { vec![(first_source.display().to_string(), format!("构建删除列表失败：{}", e))] },
                                  was_cancelled: is_cancelled,
                                  skipped: 0,
                              });
                              continue;
                          }
                      };

                      let total_files = delete_list.files.len();
                      let _ = window_worker.emit("indexing-progress", total_files);

                      if cancel_flag_worker.load(Ordering::SeqCst) {
                          let _ = window_worker.emit("copy-complete", CompletePayload {
                              files_copied: 0,
                              bytes_copied: 0,
                              failures: vec![],
                              was_cancelled: true,
                              skipped: 0,
                          });
                          continue;
                      }

                      // 删除操作同样按设备类型决定并发策略
                      let (concurrency, plan_label) = better_copy_core::engine::build_delete_plan(&sources);

                      // 用实际数值重新发送开始事件
                      let _ = window_worker.emit("copy-start", StartPayload {
                          sources: sources.iter().map(|p| p.display().to_string()).collect(),
                          destination: String::new(),
                          description: format!("{} · 删除", plan_label),
                          concurrency,
                          total_files,
                          total_bytes: total_files as u64,
                      });

                      // 启动删除引擎
                      let window_progress = window_worker.clone();
                      let start_time = Instant::now();
                      let last_update = Mutex::new(Instant::now());
                      let last_files = std::sync::atomic::AtomicUsize::new(0);

                      let progress_cb = Box::new(move |completed_files: usize, _completed_bytes: u64, current_file: &str| {
                          let now = Instant::now();
                          let mut last_up = last_update.lock().unwrap();
                          let elapsed_since_update = now.duration_since(*last_up);

                          if elapsed_since_update >= Duration::from_millis(100) {
                              let total_elapsed = now.duration_since(start_time);
                              let prev_files = last_files.load(Ordering::Relaxed);
                              let delta_files = completed_files.saturating_sub(prev_files);

                              let rate = if elapsed_since_update.as_secs_f64() > 0.0 {
                                  delta_files as f64 / elapsed_since_update.as_secs_f64()
                              } else {
                                  0.0
                              };

                              let avg_rate = if total_elapsed.as_secs_f64() > 0.0 {
                                  completed_files as f64 / total_elapsed.as_secs_f64()
                              } else {
                                  0.0
                              };

                              let remaining_files = if total_files > completed_files {
                                  total_files - completed_files
                              } else {
                                  0
                              };

                              let eta = if avg_rate > 0.0 {
                                  remaining_files as f64 / avg_rate
                              } else {
                                  -1.0
                              };

                              *last_up = now;
                              last_files.store(completed_files, Ordering::Relaxed);

                              let percent = if total_files > 0 {
                                  ((completed_files as f64 / total_files as f64) * 100.0) as u64
                              } else {
                                  0
                              };

                              let _ = window_progress.set_progress_bar(tauri::window::ProgressBarState {
                                  status: Some(tauri::window::ProgressBarStatus::Normal),
                                  progress: Some(percent),
                              });

                              let _ = window_progress.emit("copy-progress", ProgressPayload {
                                  files_completed: completed_files,
                                  bytes_completed: completed_files as u64,
                                  speed_mbps: rate, // 删除操作用该字段表示每秒删除的文件数
                                  eta_seconds: eta,
                                  total_files,
                                  total_bytes: total_files as u64,
                                  current_file: current_file.to_string(),
                              });
                          }
                      });

                      let summary = better_copy_core::engine::run_delete_engine_with_delete_list(
                          delete_list,
                          &sources,
                          concurrency,
                          cancel_flag_worker.clone(),
                          Some(progress_cb),
                      );

                      let has_failures = !summary.failures.is_empty();
                      let was_cancelled = summary.was_cancelled;

                      let final_status = if was_cancelled {
                          tauri::window::ProgressBarStatus::None
                      } else if has_failures {
                          tauri::window::ProgressBarStatus::Error
                      } else {
                          tauri::window::ProgressBarStatus::None
                      };

                      let _ = window_worker.set_progress_bar(tauri::window::ProgressBarState {
                          status: Some(final_status),
                          progress: Some(100),
                      });

                      let _ = window_worker.emit("copy-complete", CompletePayload {
                          files_copied: summary.files_copied,
                          bytes_copied: summary.bytes_copied,
                          failures: summary.failures.iter().map(|(p, e)| (p.display().to_string(), e.clone())).collect(),
                          was_cancelled,
                          skipped: 0,
                      });
                  }
              }
          }
      });

      // 启动全局热键触发器（仅在前台为资源管理器或桌面时生效）
      let trigger = better_copy_core::trigger::HotkeyTrigger::start(move |event| {
          match event {
              better_copy_core::trigger::HotkeyEvent::Paste { clipboard, destination } => {
                  let _ = copy_tx.send(Job::CopyMove {
                      sources: clipboard.paths,
                      dest: destination,
                      is_move: clipboard.is_move,
                  });
              }
              better_copy_core::trigger::HotkeyEvent::Delete { sources } => {
                  let _ = copy_tx.send(Job::Delete { sources });
              }
          }
      }).map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, format!("启动热键触发器失败：{}", e)))?;

      // 托管热键触发器句柄，随应用生命周期一起释放
      app.manage(trigger);

      Ok(())
    })
    .run(tauri::generate_context!())
    .expect("运行 tauri 应用时出错");
}