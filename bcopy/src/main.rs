use std::env;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use better_copy_core::engine::{
    build_copy_plan, run_delete_engine, run_engine, run_engine_with_work_list,
};
use better_copy_core::walker::{
    apply_conflict_decisions, build_work_list, Conflict, ConflictAction,
};

/// 生成基准测试用的固定夹具：500 个目录，每个目录 200 个 8KB 小文件，共 10 万个文件。
fn generate_fixture(dest: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dest)?;

    // 8KB 非零伪随机数据，避免被压缩或零检测优化影响结果
    let mut buffer = vec![0u8; 8192];
    for (i, byte) in buffer.iter_mut().enumerate() {
        *byte = ((i % 255) + 1) as u8;
    }

    for d in 0..500 {
        let dir_path = dest.join(format!("dir_{}", d));
        fs::create_dir_all(&dir_path)?;

        for f in 0..200 {
            let file_path = dir_path.join(format!("file_{}.bin", f));
            let mut file = File::create(&file_path)?;
            file.write_all(&buffer)?;
        }
    }
    Ok(())
}

/// 运行一次基准测试：把测试源目录完整复制到目标目录，统计耗时与吞吐，结束后清理目标目录。
fn run_bench(source: &Path, dest: &Path) -> i32 {
    if !source.is_dir() {
        eprintln!("错误：测试源目录不存在或不是目录：{}", source.display());
        return 1;
    }
    if dest.exists() {
        let non_empty = fs::read_dir(dest).map(|mut it| it.next().is_some()).unwrap_or(true);
        if non_empty {
            eprintln!("错误：测试目标目录已存在且不为空，请指定一个不存在的目录：{}", dest.display());
            return 1;
        }
    }

    let plan = build_copy_plan(&[source.to_path_buf()], dest);
    println!("========== 基准测试 ==========");
    println!("测试源目录：{}", source.display());
    println!("测试目标目录：{}", dest.display());
    println!("调度策略：{}", plan.label);

    let cancel_flag = Arc::new(AtomicBool::new(false));
    let started = Instant::now();
    let summary = run_engine(
        &[source.to_path_buf()],
        dest,
        false,
        None,
        cancel_flag.clone(),
        None,
    );
    let elapsed = started.elapsed();
    let seconds = elapsed.as_secs_f64();
    let mb = summary.bytes_copied as f64 / 1_048_576.0;
    let throughput = if seconds > 0.0 { mb / seconds } else { 0.0 };

    println!("---------- 测试结果 ----------");
    println!("状态：{}", if summary.was_cancelled { "已取消" } else if !summary.failures.is_empty() { "失败" } else { "成功" });
    println!("已复制文件：{} 个", summary.files_copied);
    println!("已复制数据：{:.2} MB", mb);
    println!("耗时：{:.3} 秒", seconds);
    println!("平均吞吐：{:.1} MB/s", throughput);
    if !summary.failures.is_empty() {
        eprintln!("失败项：");
        for (path, err) in &summary.failures {
            eprintln!("  - {}：{}", path.display(), err);
        }
        return 1;
    }

    // 清理测试产生的目标目录，避免占用磁盘空间
    let _ = run_delete_engine(&[dest.to_path_buf()], 1, cancel_flag, None);
    println!("已清理测试目标目录。");
    0
}

/// 格式化人类可读的大小，用于冲突提示
fn format_size(bytes: u64) -> String {
    const MB: f64 = 1_048_576.0;
    const KB: f64 = 1024.0;
    if bytes as f64 >= MB {
        format!("{:.1} MB", bytes as f64 / MB)
    } else if bytes as f64 >= KB {
        format!("{:.1} KB", bytes as f64 / KB)
    } else {
        format!("{} 字节", bytes)
    }
}

/// 在命令行中逐条询问冲突处理方式（交互模式）。
/// 非交互输入流（管道、重定向、脚本）下默认全部跳过并给出提示。
fn resolve_conflicts_cli(conflicts: &[Conflict], mode: &str) -> Vec<ConflictAction> {
    let n = conflicts.len();
    match mode {
        "overwrite" => return vec![ConflictAction::Overwrite; n],
        "skip" => return vec![ConflictAction::Skip; n],
        "keepboth" => return vec![ConflictAction::KeepBoth; n],
        _ => {}
    }

    use std::io::{self, BufRead};
    let stdin = io::stdin();
    let mut locked = stdin.lock();
    let mut actions = Vec::with_capacity(n);
    let mut all_mode: Option<ConflictAction> = None;

    println!("发现 {} 个目标已存在的同名文件：", n);
    for (i, c) in conflicts.iter().enumerate() {
        if let Some(a) = all_mode {
            actions.push(a);
            continue;
        }
        let name = c.src_path.file_name().map(|v| v.to_string_lossy().into_owned()).unwrap_or_default();
        println!(
            "[{}/{}] {}（源 {} / 目标 {}）",
            i + 1, n, name, format_size(c.src_size), format_size(c.dest_size)
        );
        let mut pending: Option<ConflictAction> = None;
        loop {
            print!("  [1] 替换  [2] 跳过  [3] 保留两者  [A] 全部替换  [D] 全部跳过  [B] 全部保留  [Q] 取消：");
            let _ = io::stdout().flush();
            let mut line = String::new();
            let read = locked.read_line(&mut line).unwrap_or(0);
            if read == 0 {
                // 无交互输入：默认全部跳过
                println!("\n标准输入不可用，默认全部跳过。");
                all_mode = Some(ConflictAction::Skip);
                pending = Some(ConflictAction::Skip);
                break;
            }
            match line.trim().to_lowercase().as_str() {
                "1" | "o" => { pending = Some(ConflictAction::Overwrite); break; }
                "2" | "s" => { pending = Some(ConflictAction::Skip); break; }
                "3" | "k" => { pending = Some(ConflictAction::KeepBoth); break; }
                "a" => { all_mode = Some(ConflictAction::Overwrite); pending = Some(ConflictAction::Overwrite); break; }
                "d" => { all_mode = Some(ConflictAction::Skip); pending = Some(ConflictAction::Skip); break; }
                "b" => { all_mode = Some(ConflictAction::KeepBoth); pending = Some(ConflictAction::KeepBoth); break; }
                "q" => {
                    println!("已取消。");
                    std::process::exit(130);
                }
                _ => println!("输入无效，请输入 1/2/3/A/D/B/Q。"),
            }
        }
        actions.push(pending.unwrap_or(ConflictAction::Skip));
    }
    actions
}

fn print_usage() {
    eprintln!("用法：bcopy [copy|move] [--threads N] [--on-conflict ask|overwrite|skip|keepboth] <源路径...> <目标目录>");
    eprintln!("      bcopy --gen-fixture <目录>          生成基准测试夹具");
    eprintln!("      bcopy --bench <测试源目录> <测试目标目录>  运行基准测试并自动清理目标");
}

fn main() {
    let args: Vec<String> = env::args().collect();

    // 生成基准测试夹具：bcopy --gen-fixture <目录>
    if args.len() == 3 && args[1] == "--gen-fixture" {
        let dest_path = PathBuf::from(&args[2]);
        println!("正在生成 10 万个小文件测试夹具：{}……", dest_path.display());
        let start = Instant::now();
        if let Err(e) = generate_fixture(&dest_path) {
            eprintln!("生成夹具失败：{}", e);
            std::process::exit(1);
        }
        println!("夹具生成完成，耗时 {:?}", start.elapsed());
        std::process::exit(0);
    }

    // 基准测试：bcopy --bench <测试源目录> <测试目标目录>
    if args.len() == 4 && args[1] == "--bench" {
        let code = run_bench(Path::new(&args[2]), Path::new(&args[3]));
        std::process::exit(code);
    }

    if args.len() < 3 {
        print_usage();
        std::process::exit(1);
    }

    let mut is_move = false;
    let mut custom_concurrency = None;
    // 冲突策略：默认 ask（交互询问）
    let mut conflict_mode = String::from("ask");
    let mut positionals = Vec::new();

    let mut i = 1;
    while i < args.len() {
        if args[i] == "--move" || args[i] == "-m" {
            is_move = true;
        } else if (args[i] == "--threads" || args[i] == "-t") && i + 1 < args.len() {
            if let Ok(n) = args[i + 1].parse::<usize>() {
                custom_concurrency = Some(n);
            }
            i += 1;
        } else if args[i] == "--on-conflict" && i + 1 < args.len() {
            conflict_mode = args[i + 1].to_lowercase();
            i += 1;
        } else {
            positionals.push(args[i].clone());
        }
        i += 1;
    }

    // 解析操作动词：第一个位置参数为 copy 或 move
    if !positionals.is_empty() {
        if positionals[0] == "copy" {
            positionals.remove(0);
        } else if positionals[0] == "move" {
            is_move = true;
            positionals.remove(0);
        }
    }

    if positionals.len() < 2 {
        eprintln!("错误：缺少源路径或目标路径。");
        print_usage();
        std::process::exit(1);
    }

    let dest = positionals.pop().unwrap();
    let sources: Vec<PathBuf> = positionals.into_iter().map(PathBuf::from).collect();
    let dest_path = PathBuf::from(dest);

    let plan = build_copy_plan(&sources, &dest_path);
    let concurrency_used = custom_concurrency.unwrap_or(plan.concurrency);

    println!("正在启动复制引擎……");
    println!("源路径：{:?}", sources);
    println!("目标目录：{}", dest_path.display());
    println!("调度策略：{}（实际并发：{} 线程）", plan.label, concurrency_used);
    println!("操作类型：{}", if is_move { "移动（剪切）" } else { "复制" });

    let cancel_flag = Arc::new(AtomicBool::new(false));

    // 注册 Ctrl+C 优雅取消
    let c_flag = cancel_flag.clone();
    if let Err(e) = ctrlc::set_handler(move || {
        println!("\n【Ctrl+C】已请求取消，正在清理未完成的传输……");
        c_flag.store(true, Ordering::SeqCst);
    }) {
        eprintln!("警告：设置 Ctrl+C 处理器失败：{}", e);
    }

    // 先规划工作列表，识别目标已存在的同名文件
    let mut work_list = match build_work_list(&sources, &dest_path, Some(&cancel_flag), None) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("构建工作列表失败：{}", e);
            std::process::exit(1);
        }
    };

    let mut skipped_count = 0usize;
    if !work_list.conflicts.is_empty() {
        let actions = resolve_conflicts_cli(&work_list.conflicts, &conflict_mode);
        let resolved = apply_conflict_decisions(&mut work_list, &actions);
        skipped_count = resolved.skipped;
        println!(
            "冲突处理结果：覆盖 {} 个，跳过 {} 个，保留两者 {} 个",
            resolved.overwritten, resolved.skipped, resolved.kept_both
        );
    }

    let summary = run_engine_with_work_list(
        work_list,
        &sources,
        &dest_path,
        is_move,
        custom_concurrency,
        cancel_flag,
        None,
    );

    println!("\n");
    println!("--- 传输汇总 ---");
    println!("状态：{}", if summary.was_cancelled { "已取消" } else if !summary.failures.is_empty() { "失败" } else { "成功" });
    println!("已复制文件：{} 个", summary.files_copied);
    if skipped_count > 0 {
        println!("已跳过文件：{} 个（目标已存在，用户选择保留）", skipped_count);
    }
    println!("已复制数据：{} 字节（{:.2} MB）", summary.bytes_copied, summary.bytes_copied as f64 / 1_048_576.0);
    println!("耗时：{:?}", summary.elapsed);
    if !summary.failures.is_empty() {
        eprintln!("\n失败项：");
        for (path, err) in &summary.failures {
            eprintln!("  - {}：{}", path.display(), err);
        }
        std::process::exit(1);
    } else if summary.was_cancelled {
        std::process::exit(130);
    } else {
        std::process::exit(0);
    }
}