use std::{os::windows::process::CommandExt, path::PathBuf, process::Command};
use windows::{
    core::PWSTR,
    Win32::{
        Foundation::*,
        Security::{Authorization::ConvertSidToStringSidW, *},
        System::Threading::*,
    },
};

fn sid() -> Result<String, String> {
    unsafe {
        let mut raw = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw).map_err(|e| e.to_string())?;
        let (token, mut size) = (super::desktop::OwnedHandle(raw), 0);
        let _ = GetTokenInformation(token.0, TokenUser, None, 0, &mut size);
        if size == 0 {
            return Err("无法读取当前账户标识".into());
        }
        let mut data = vec![0usize; (size as usize).div_ceil(std::mem::size_of::<usize>())];
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(data.as_mut_ptr().cast()),
            size,
            &mut size,
        )
        .map_err(|e| e.to_string())?;
        let mut s = PWSTR::null();
        ConvertSidToStringSidW((*(data.as_ptr() as *const TOKEN_USER)).User.Sid, &mut s)
            .map_err(|e| e.to_string())?;
        let text = s.to_string().map_err(|e| e.to_string());
        let _ = LocalFree(Some(HLOCAL(s.0.cast())));
        text
    }
}
fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}
fn schtasks(args: &[&str]) -> Result<std::process::Output, String> {
    Command::new("schtasks.exe")
        .args(args)
        .creation_flags(0x08000000)
        .output()
        .map_err(|e| e.to_string())
}
fn run(args: &[&str]) -> Result<(), String> {
    let out = schtasks(args)?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "任务计划程序返回 {}：{}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}
pub fn apply(enabled: bool) -> Result<(), String> {
    let sid = sid()?;
    let name = format!("GlobalUndo Startup Task-{sid}");
    if !enabled {
        return if schtasks(&["/query", "/tn", &name])?.status.success() {
            run(&["/delete", "/tn", &name, "/f"])
        } else {
            Ok(())
        };
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let dir = exe.parent().unwrap_or_else(|| std::path::Path::new("."));
    let body = format!(
        r#"<?xml version="1.0" encoding="UTF-16"?><Task version="1.4" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task"><RegistrationInfo><Description>全局撤销 Rust 登录启动</Description></RegistrationInfo><Triggers><LogonTrigger><Enabled>true</Enabled><UserId>{sid}</UserId><Delay>PT10S</Delay></LogonTrigger></Triggers><Principals><Principal id="Author"><UserId>{sid}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals><Settings><MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy><DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries><StopIfGoingOnBatteries>false</StopIfGoingOnBatteries><ExecutionTimeLimit>PT0S</ExecutionTimeLimit><Priority>7</Priority></Settings><Actions Context="Author"><Exec><Command>{}</Command><Arguments>--autostart</Arguments><WorkingDirectory>{}</WorkingDirectory></Exec></Actions></Task>"#,
        xml(&exe.to_string_lossy()),
        xml(&dir.to_string_lossy())
    );
    let path: PathBuf =
        std::env::temp_dir().join(format!("globalundo-startup-{}.xml", crate::core::id()));
    let bytes: Vec<u8> = [0xff, 0xfe]
        .into_iter()
        .chain(body.encode_utf16().flat_map(u16::to_le_bytes))
        .collect();
    std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
    let result = run(&[
        "/create",
        "/tn",
        &name,
        "/xml",
        &path.to_string_lossy(),
        "/f",
    ]);
    let _ = std::fs::remove_file(path);
    result
}
