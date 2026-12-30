#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod app;
#[cfg(test)]
mod ui_tests;
mod win_host;

fn main() {
    if let Err(e) = run() {
        global_undo::platform::desktop::message_box(&format!("无法启动全局撤销：\n{e}"), false);
    }
}

fn run() -> Result<(), String> {
    use global_undo::{platform as p, settings::Settings};
    let args: Vec<_> = std::env::args().collect();
    let has = |flag: &str| args.iter().any(|a| a == flag);
    let val = |name: &str| -> Result<Option<&str>, String> {
        let Some(i) = args.iter().position(|s| s == name) else {
            return Ok(None);
        };
        args.get(i + 1)
            .map(String::as_str)
            .filter(|s| !s.starts_with("--"))
            .ok_or_else(|| format!("缺少 {name} 的参数"))
            .map(Some)
    };
    if has("--exit") {
        p::lifecycle::signal(r"Local\GlobalUndo-Rust-exit");
        return Ok(());
    }
    if let Some(path) = val("--fixture")? {
        return p::fixture::run(path.as_ref());
    }
    let (demo, silent) = (has("--demo"), has("--autostart"));
    let only = val("--verify-process")?
        .map(|v| {
            v.parse::<u32>()
                .map_err(|_| "--verify-process 必须是有效进程号".to_string())
        })
        .transpose()?;
    let exit_after = val("--exit-after")?
        .map(|v| {
            v.parse::<u64>()
                .map_err(|_| "--exit-after 必须是毫秒数".to_string())
        })
        .transpose()?;
    let snapshots = val("--snapshots")?.map(std::path::PathBuf::from);
    if snapshots.is_some() && !demo {
        return Err("自动界面截图仅用于 --demo 合成数据".into());
    }
    let _instance = if !demo && only.is_none() {
        let Some(guard) = p::lifecycle::Instance::acquire()? else {
            return Ok(());
        };
        Some(guard)
    } else {
        None
    };
    let (dir, startup_warning) = match val("--data-dir")? {
        Some(path) => (std::path::PathBuf::from(path), None),
        None if demo => (Settings::directory()?.with_file_name("DemoData"), None),
        None if only.is_some() => (
            Settings::directory()?
                .with_file_name("VerificationData")
                .join(std::process::id().to_string()),
            None,
        ),
        None => global_undo::backend::maintenance::resolve_installation(
            &Settings::directory()?,
            Settings::previous_directory().as_deref(),
        )?,
    };
    app::start(
        dir,
        demo,
        only,
        silent,
        exit_after,
        snapshots,
        startup_warning,
    )
}
