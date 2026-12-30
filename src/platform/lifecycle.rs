use super::desktop::wide;
use std::sync::atomic::{AtomicIsize, Ordering::Relaxed};
use windows::{
    core::PCWSTR,
    Win32::{Foundation::*, System::Threading::*},
};

static SHOW: AtomicIsize = AtomicIsize::new(0);
static EXIT: AtomicIsize = AtomicIsize::new(0);
static LEGACY_SHOW: AtomicIsize = AtomicIsize::new(0);
static LEGACY_EXIT: AtomicIsize = AtomicIsize::new(0);

pub struct Instance(Vec<HANDLE>);
unsafe fn create_mutex(name: &str) -> Result<(HANDLE, bool), String> {
    let h = CreateMutexW(None, true, PCWSTR(wide(name).as_ptr())).map_err(|e| e.to_string())?;
    Ok((h, GetLastError() == ERROR_ALREADY_EXISTS))
}
impl Instance {
    pub fn acquire() -> Result<Option<Self>, String> {
        unsafe {
            let (mutex, exists) = create_mutex("Local\\GlobalUndo-Rust-0.10")?;
            if exists {
                let _ = CloseHandle(mutex);
                signal("Local\\GlobalUndo-Rust-show");
                return Ok(None);
            }
            let mut owned = Self(vec![mutex]);
            let (legacy, exists) = create_mutex("Local\\GlobalUndo-0.1")?;
            if exists {
                let _ = CloseHandle(legacy);
                return Err("旧版全局撤销仍在运行，请先从旧版托盘退出，再启动 Rust 版。".into());
            }
            owned.0.push(legacy);
            for (name, slot) in [
                ("Local\\GlobalUndo-Rust-show", &SHOW),
                ("Local\\GlobalUndo-Rust-exit", &EXIT),
                ("Local\\GlobalUndo-0.1-show", &LEGACY_SHOW),
                ("Local\\GlobalUndo-0.7-exit", &LEGACY_EXIT),
            ] {
                let event = CreateEventW(None, false, false, PCWSTR(wide(name).as_ptr()))
                    .map_err(|e| e.to_string())?;
                slot.store(event.0 as isize, Relaxed);
                owned.0.push(event);
            }
            Ok(Some(owned))
        }
    }
}
impl Drop for Instance {
    fn drop(&mut self) {
        SHOW.store(0, Relaxed);
        EXIT.store(0, Relaxed);
        LEGACY_SHOW.store(0, Relaxed);
        LEGACY_EXIT.store(0, Relaxed);
        for h in self.0.drain(..) {
            unsafe {
                let _ = CloseHandle(h);
            }
        }
    }
}
pub fn signal(name: &str) {
    unsafe {
        if let Ok(event) = OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(wide(name).as_ptr())) {
            let _ = SetEvent(event);
            let _ = CloseHandle(event);
        }
    }
}
pub fn poll() -> (bool, bool) {
    let test = |slot: &AtomicIsize| {
        let h = slot.load(Relaxed);
        h != 0 && unsafe { WaitForSingleObject(HANDLE(h as *mut _), 0) == WAIT_OBJECT_0 }
    };
    (
        test(&SHOW) || test(&LEGACY_SHOW),
        test(&EXIT) || test(&LEGACY_EXIT),
    )
}
