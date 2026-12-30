use std::path::PathBuf;
use windows::{
    core::{PCWSTR, PWSTR},
    Win32::UI::Controls::Dialogs::*,
};

pub fn destination(owner: isize) -> Option<(PathBuf, u32)> {
    let filter = "文本文件 (*.txt)\0*.txt\0CSV 表格 (*.csv)\0*.csv\0JSON 文件 (*.json)\0*.json\0";
    save_as(owner, "全局撤销记录.txt", filter, "txt").map(|(mut path, kind)| {
        path.set_extension(match kind {
            2 => "csv",
            3 => "json",
            _ => "txt",
        });
        (path, kind)
    })
}
pub fn diagnostics_destination(owner: isize) -> Option<PathBuf> {
    save_as(
        owner,
        "全局撤销诊断.json",
        "JSON 文件 (*.json)\0*.json\0",
        "json",
    )
    .map(|(mut p, _)| {
        p.set_extension("json");
        p
    })
}
pub fn backup_destination(owner: isize, selected: bool) -> Option<PathBuf> {
    let file = format!(
        "全局撤销-{}-{}.gubak",
        if selected {
            "选中记录"
        } else {
            "完整备份"
        },
        chrono::Local::now().format("%Y%m%d-%H%M%S")
    );
    save_as(
        owner,
        &file,
        "全局撤销加密备份 (*.gubak)\0*.gubak\0",
        "gubak",
    )
    .map(|(p, _)| p)
}

pub fn choose_input(owner: isize, filter: &str) -> Option<PathBuf> {
    unsafe {
        let filter = super::desktop::wide(filter);
        let mut buf = vec![0u16; 32768];
        let mut dialog = OPENFILENAMEW {
            lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
            hwndOwner: super::desktop::hwnd(owner),
            lpstrFilter: PCWSTR(filter.as_ptr()),
            nFilterIndex: 1,
            lpstrFile: PWSTR(buf.as_mut_ptr()),
            nMaxFile: buf.len() as u32,
            Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR | OFN_HIDEREADONLY,
            ..Default::default()
        };
        if !GetOpenFileNameW(&mut dialog).as_bool() {
            return None;
        }
        let count = buf.iter().position(|c| *c == 0)?;
        Some(PathBuf::from(String::from_utf16_lossy(&buf[..count])))
    }
}

pub fn choose_folder(owner: isize, title: &str) -> Result<Option<PathBuf>, String> {
    use windows::Win32::{System::Com::*, UI::Shell::*};
    unsafe {
        let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)
            .map_err(|e| e.to_string())?;
        dialog
            .SetOptions(FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST | FOS_NOCHANGEDIR)
            .map_err(|e| e.to_string())?;
        dialog
            .SetTitle(PCWSTR(super::desktop::wide(title).as_ptr()))
            .map_err(|e| e.to_string())?;
        if let Err(e) = dialog.Show(Some(super::desktop::hwnd(owner))) {
            if e.code().0 as u32 == 0x800704c7 {
                return Ok(None);
            }
            return Err(e.to_string());
        }
        let result = dialog
            .GetResult()
            .and_then(|i| i.GetDisplayName(SIGDN_FILESYSPATH))
            .map_err(|e| e.to_string())?;
        let path = result.to_string();
        CoTaskMemFree(Some(result.0.cast()));
        path.map(|p| Some(PathBuf::from(p)))
            .map_err(|e| e.to_string())
    }
}

fn save_as(owner: isize, filename: &str, filter: &str, extension: &str) -> Option<(PathBuf, u32)> {
    unsafe {
        let (name, filter, ext) = (
            super::desktop::wide(filename),
            super::desktop::wide(filter),
            super::desktop::wide(extension),
        );
        let mut buf = vec![0u16; 32768];
        buf[..name.len()].copy_from_slice(&name);
        let mut dialog = OPENFILENAMEW {
            lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
            hwndOwner: super::desktop::hwnd(owner),
            lpstrFilter: PCWSTR(filter.as_ptr()),
            nFilterIndex: 1,
            lpstrFile: PWSTR(buf.as_mut_ptr()),
            nMaxFile: buf.len() as u32,
            lpstrDefExt: PCWSTR(ext.as_ptr()),
            Flags: OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
            ..Default::default()
        };
        GetSaveFileNameW(&mut dialog).as_bool().then(|| {
            let n = buf.iter().position(|c| *c == 0)?;
            Some((
                PathBuf::from(String::from_utf16_lossy(&buf[..n])),
                dialog.nFilterIndex,
            ))
        })?
    }
}
