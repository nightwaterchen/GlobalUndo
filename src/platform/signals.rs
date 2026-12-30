use super::desktop::*;
use crate::settings::Settings;
use hotkeys::{Action as HotkeyAction, Desired as DesiredHotkeys, Registry as HotkeyRegistry};
use std::{
    sync::{
        atomic::{
            AtomicBool, AtomicIsize, AtomicU32, AtomicU64, AtomicU8,
            Ordering::{Acquire, Relaxed, Release},
        },
        mpsc::{self, Receiver, Sender, SyncSender},
        Arc, Condvar, Mutex, OnceLock, RwLock,
    },
    thread,
    time::Duration,
};

mod hotkeys;
pub use hotkeys::{standard_shortcuts, Hotkey};
use windows::{
    core::PCWSTR,
    Win32::{
        Foundation::*,
        System::{
            DataExchange::{AddClipboardFormatListener, RemoveClipboardFormatListener},
            LibraryLoader::GetModuleHandleW,
            Threading::GetCurrentThreadId,
        },
        UI::{Accessibility::*, Input::KeyboardAndMouse::*, Shell::*, WindowsAndMessaging::*},
    },
};

#[derive(Clone, Copy, Debug)]
pub struct UnicodePacket {
    pub window: isize,
    pub focus_hwnd: isize,
    pub focus_seq: u64,
    pub unit: u16,
    pub vk: u32,
    pub at: u64,
}

#[derive(Clone, Debug)]
pub enum UiEvent {
    Summon(isize, bool),
    Outside(isize),
    Click(i32, i32),
    TrayMenu(i32, i32),
    SystemLock,
    Quit,
    AutoStartChanged(bool),
    VaultFeedback {
        configured: bool,
        locked: bool,
        done: bool,
        error: String,
    },
    Notice(String),
    Shortcut {
        action: String,
        window: isize,
    },
    PopupKey {
        vk: u32,
        ctrl: bool,
        shift: bool,
        alt: bool,
    },
}
pub struct Signals {
    pub last_input: AtomicU64,
    typing_at: AtomicU64,
    pub input_seq: AtomicU64,
    pub focus_seq: AtomicU64,
    pub foreground_seq: AtomicU64,
    pub last_foreground: AtomicIsize,
    pub content_seq: AtomicU64,
    pub value_changed_at: AtomicU64,
    pub clipboard_seq: AtomicU64,
    pub urgent_read: AtomicBool,
    pub quick_read: AtomicBool,
    pub active_target_window: AtomicIsize,
    pub watch_pid: AtomicU32,
    pub popup: AtomicIsize,
    pub popup_active_edit: AtomicBool,
    pub menu_popup: AtomicIsize,
    pub submenu_popup: AtomicIsize,
    pub enabled: AtomicBool,
    pub autostart: AtomicBool,
    pub max_records: AtomicU32,
    pub vault_configured: AtomicBool,
    pub vault_locked: AtomicBool,
    pub auto_lock_minutes: AtomicU32,
    pub popup_position: AtomicU8,
    pub thread: AtomicU32,
    pub input_thread: AtomicU32,
    pub undo_registered: AtomicBool,
    pub stop: AtomicBool,
    pub(crate) flush_now: AtomicBool,
    pub(crate) system_lock: AtomicBool,
    pub(crate) lock_requested: AtomicBool,
    wake_pending: AtomicBool,
    packet_active: AtomicBool,
    mod_state: AtomicU32,
    summon_vk: AtomicU32,
    held_registered_vk: AtomicU32,
    held_app_vk: AtomicU32,
    recorder: AtomicIsize,
    wake: SyncSender<()>,
    clip_wake: SyncSender<()>,
    packet_tx: SyncSender<UnicodePacket>,
    packet_rx: Mutex<Receiver<UnicodePacket>>,
    submit_req: AtomicU64,
    submit_ack: AtomicU64,
    submit_sync: (Mutex<()>, Condvar),
    ui: Sender<UiEvent>,
    ui_waker: OnceLock<Arc<dyn Fn() + Send + Sync>>,
    startup_hotkey: String,
    startup_undo: String,
    hotkeys: RwLock<HotkeyRegistry>,
    shortcut_update: Mutex<()>,
    shortcut_request: Mutex<Option<ShortcutRequest>>,
}

struct ShortcutRequest {
    desired: DesiredHotkeys,
    saved: DesiredHotkeys,
    reply: SyncSender<Result<(), String>>,
}
static SIGNALS: OnceLock<Arc<Signals>> = OnceLock::new();
const WATCH: u32 = WM_APP + 1;
const WATCH_MOUSE: u32 = WM_APP + 2;
const UPDATE_SHORTCUTS: u32 = WM_APP + 3;
pub const RECORDED_CHORD: u32 = WM_APP + 4;
const TRAY: u32 = WM_APP + 100;

unsafe fn hook_event(event: u32, pid: u32) -> HWINEVENTHOOK {
    SetWinEventHook(
        event,
        event,
        None,
        Some(winevent),
        pid,
        0,
        WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
    )
}

impl Signals {
    pub fn new(
        wake: SyncSender<()>,
        clip_wake: SyncSender<()>,
        ui: Sender<UiEvent>,
        hotkey: &str,
        undo: &str,
    ) -> Arc<Self> {
        let (packet_tx, packet_rx) = mpsc::sync_channel(512);
        Arc::new(Self {
            last_input: 0.into(),
            typing_at: 0.into(),
            input_seq: 0.into(),
            focus_seq: 0.into(),
            foreground_seq: 0.into(),
            last_foreground: 0.into(),
            content_seq: 0.into(),
            value_changed_at: 0.into(),
            clipboard_seq: 0.into(),
            urgent_read: false.into(),
            quick_read: false.into(),
            active_target_window: 0.into(),
            watch_pid: 0.into(),
            popup: 0.into(),
            popup_active_edit: false.into(),
            menu_popup: 0.into(),
            submenu_popup: 0.into(),
            thread: 0.into(),
            input_thread: 0.into(),
            max_records: 5000.into(),
            enabled: false.into(),
            autostart: false.into(),
            vault_configured: false.into(),
            vault_locked: false.into(),
            auto_lock_minutes: 15.into(),
            popup_position: 0.into(),
            undo_registered: false.into(),
            stop: false.into(),
            flush_now: false.into(),
            system_lock: false.into(),
            lock_requested: false.into(),
            wake_pending: false.into(),
            packet_active: false.into(),
            mod_state: 0.into(),
            summon_vk: 0.into(),
            held_registered_vk: 0.into(),
            held_app_vk: 0.into(),
            recorder: 0.into(),
            wake,
            clip_wake,
            packet_tx,
            packet_rx: Mutex::new(packet_rx),
            submit_req: 0.into(),
            submit_ack: 0.into(),
            submit_sync: (Mutex::new(()), Condvar::new()),
            ui,
            ui_waker: OnceLock::new(),
            startup_hotkey: hotkey.into(),
            startup_undo: undo.into(),
            hotkeys: RwLock::new(HotkeyRegistry::new()),
            shortcut_update: Mutex::new(()),
            shortcut_request: Mutex::new(None),
        })
    }

    pub fn validate_shortcuts(settings: &Settings) -> Result<(), String> {
        DesiredHotkeys::from_settings(settings).map(|_| ())
    }

    /// Atomically validate and replace all user-configurable shortcuts on
    /// the owning Windows message thread. A conflicting new registration leaves
    /// the previous working configuration in place.
    pub fn set_shortcuts(&self, settings: &Settings, saved: &Settings) -> Result<(), String> {
        let desired = DesiredHotkeys::from_settings(settings)?;
        let saved = DesiredHotkeys::from_settings(saved).unwrap_or_default();
        let _update = self
            .shortcut_update
            .lock()
            .map_err(|_| "热键更新锁异常".to_owned())?;
        let tid = self.thread.load(Acquire);
        if tid == 0 || self.stop.load(Relaxed) {
            return Err("全局热键监听尚未启动或已经退出".into());
        }
        if tid == unsafe { GetCurrentThreadId() } {
            return Err("不能在热键消息线程同步更新热键".into());
        }
        let (reply, result) = mpsc::sync_channel(1);
        let mut pending = self
            .shortcut_request
            .lock()
            .map_err(|_| "热键更新队列异常".to_owned())?;
        *pending = Some(ShortcutRequest {
            desired,
            saved,
            reply,
        });
        if unsafe { PostThreadMessageW(tid, UPDATE_SHORTCUTS, WPARAM(0), LPARAM(0)) }.is_err() {
            pending.take();
            return Err("无法通知全局热键监听线程".into());
        }
        drop(pending);
        match result.recv_timeout(Duration::from_secs(3)) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // Cancel only a request that hasn't started. A request already in
                // Windows registration must return its actual outcome before saving settings.
                if self
                    .shortcut_request
                    .lock()
                    .map_err(|_| "热键更新队列异常".to_owned())?
                    .take()
                    .is_some()
                {
                    Err("全局热键监听线程未响应，修改未生效".into())
                } else {
                    result.recv().map_err(|_| "全局热键监听已退出".to_owned())?
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err("全局热键监听已退出".into()),
        }
    }

    pub fn record_into(&self, dialog: isize) {
        self.recorder.store(dialog, Release);
    }

    // Intercept only an armed foreground row, before global and overlay dispatch.
    fn route_recording(
        &self,
        vk: u32,
        bit: u32,
        active: impl FnOnce() -> isize,
        post: impl FnOnce(isize, u32) -> bool,
    ) -> bool {
        let dialog = self.recorder.load(Acquire);
        if dialog == 0 || active() != dialog {
            return false;
        }
        if bit != 0 {
            // Don't activate the system menu or Start when recording Alt or Win.
            return matches!(bit, 4 | 8);
        }
        let mods = self.mod_state.load(Relaxed);
        if (vk == 0x09 && mods & !1 == 0) || !post(dialog, mods) {
            return false;
        }
        self.held_app_vk.store(vk, Relaxed);
        true
    }

    pub fn shortcut_active(&self, action: &str, raw: &str) -> bool {
        let Some(key) = Hotkey::parse(raw) else {
            return false;
        };
        let action = HotkeyAction::from_name(action);
        self.hotkeys
            .read()
            .is_ok_and(|registry| registry.active(key, &action))
    }

    fn dispatch_shortcut(&self, action: HotkeyAction, window: isize) {
        match action {
            HotkeyAction::Summon => self.emit(UiEvent::Summon(window, false)),
            HotkeyAction::Undo => {
                UNDO_WINDOW.store(window, Relaxed);
                UNDO_SEQ.fetch_add(1, Relaxed);
                self.wake();
            }
            HotkeyAction::Shortcut(action) => self.emit(UiEvent::Shortcut { action, window }),
        }
    }

    fn replace_shortcuts_on_thread(
        &self,
        desired: &DesiredHotkeys,
        saved: &DesiredHotkeys,
    ) -> Result<(), String> {
        let mut registry = self
            .hotkeys
            .write()
            .map_err(|_| "热键注册状态异常".to_owned())?;
        let result = registry.replace(
            desired,
            saved,
            |id, key| {
                unsafe { RegisterHotKey(None, id, key.system(), key.key) }
                    .map_err(|e| e.to_string())
            },
            |id| unsafe { UnregisterHotKey(None, id) }.map_err(|e| e.to_string()),
            |message| self.emit(UiEvent::Notice(message)),
        );
        self.undo_registered
            .store(registry.active_key(&HotkeyAction::Undo).is_some(), Relaxed);
        let summon = registry
            .active_key(&HotkeyAction::Summon)
            .map_or(0, |key| key.key);
        self.summon_vk.store(summon, Release);
        if self.held_registered_vk.load(Acquire) == 0 {
            super::tracker::set_hotkey_vk(summon as u16);
        }
        result
    }

    fn register_initial_shortcuts(&self) {
        let mut desired = DesiredHotkeys::default();
        for (raw, action) in [
            (&self.startup_hotkey, HotkeyAction::Summon),
            (&self.startup_undo, HotkeyAction::Undo),
        ] {
            let mut candidate = desired.clone();
            match hotkeys::parse_global(raw, &action)
                .and_then(|key| candidate.insert(key, action))
                .and_then(|()| self.replace_shortcuts_on_thread(&candidate, &desired))
            {
                Ok(()) => desired = candidate,
                Err(error) => self.emit(UiEvent::Notice(error)),
            }
        }
    }
    pub fn wake_clipboard(&self) {
        let _ = self.clip_wake.try_send(());
    }
    fn post_thread(&self, msg: u32) {
        unsafe {
            let _ = PostThreadMessageW(self.thread.load(Relaxed), msg, WPARAM(0), LPARAM(0));
        }
    }
    fn post_input_thread(&self, msg: u32) {
        let tid = self.input_thread.load(Relaxed);
        if tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(tid, msg, WPARAM(0), LPARAM(0));
            }
        }
    }
    pub fn wake(&self) {
        if !self.wake_pending.swap(true, Relaxed) {
            let _ = self.wake.try_send(());
        }
    }
    pub fn clear_wake(&self) {
        self.wake_pending.store(false, Relaxed);
    }
    pub fn pending_submit_req(&self) -> Option<u64> {
        let req = self.submit_req.load(Acquire);
        (req > self.submit_ack.load(Relaxed)).then_some(req)
    }
    pub fn finish_submit_req(&self, req: u64) {
        let prev = self.submit_ack.fetch_max(req, Release);
        if req > prev {
            let _guard = self.submit_sync.0.lock().unwrap();
            self.submit_sync.1.notify_all();
        }
    }
    fn wait_submit_read(&self, req: u64, timeout: Duration) {
        if self.submit_ack.load(Acquire) >= req {
            return;
        }
        let Ok(guard) = self.submit_sync.0.lock() else {
            return;
        };
        let _ = self.submit_sync.1.wait_timeout_while(guard, timeout, |_| {
            !self.stop.load(Relaxed) && self.submit_ack.load(Acquire) < req
        });
    }
    pub fn drain_packets(&self, out: &mut Vec<UnicodePacket>) {
        if let Ok(rx) = self.packet_rx.lock() {
            while let Ok(pkt) = rx.try_recv() {
                out.push(pkt);
            }
        }
    }
    pub fn reset_packets(&self) {
        self.packet_active.store(false, Relaxed);
        if let Ok(rx) = self.packet_rx.lock() {
            while rx.try_recv().is_ok() {}
        }
    }
    pub fn set_ui_waker(&self, waker: impl Fn() + Send + Sync + 'static) {
        let _ = self.ui_waker.set(Arc::new(waker));
    }
    pub fn wake_ui(&self) {
        if let Some(waker) = self.ui_waker.get() {
            waker();
        }
    }
    pub fn emit(&self, event: UiEvent) {
        let _ = self.ui.send(event);
        self.wake_ui();
    }
    pub fn request_system_lock(&self) {
        self.emit(UiEvent::SystemLock);
        self.system_lock.store(true, Relaxed);
        self.wake();
    }
    pub fn has_pending_lock(&self) -> bool {
        self.system_lock.load(Relaxed) || self.lock_requested.load(Relaxed)
    }
    pub fn watch(&self, pid: u32) {
        if self.watch_pid.swap(pid, Relaxed) != pid {
            self.typing_at.store(0, Relaxed);
            self.post_thread(WATCH);
        }
    }
    pub fn take_typing(&self, window: isize) -> bool {
        let at = if foreground() == window {
            self.typing_at.swap(0, Relaxed)
        } else {
            0
        };
        at != 0 && millis().saturating_sub(at) <= 450
    }
    fn needs_mouse_hook(&self) -> bool {
        self.popup.load(Relaxed) != 0
            || self.menu_popup.load(Relaxed) != 0
            || self.submenu_popup.load(Relaxed) != 0
    }
    pub fn popup_window(&self, window: isize) {
        if window == 0 {
            self.popup_active_edit.store(false, Relaxed);
        }
        self.popup.store(window, Relaxed);
        self.post_input_thread(WATCH_MOUSE);
    }
    pub fn menu_windows(&self, menu: isize, submenu: isize) {
        self.menu_popup.store(menu, Relaxed);
        self.submenu_popup.store(submenu, Relaxed);
        self.post_input_thread(WATCH_MOUSE);
    }
    pub fn start(self: &Arc<Self>) -> Result<thread::JoinHandle<()>, String> {
        SIGNALS
            .set(self.clone())
            .map_err(|_| "系统观察器已启动".to_string())?;
        let (me, ready) = (self.clone(), std::sync::mpsc::sync_channel(1));
        let handle = thread::Builder::new()
            .name("GlobalUndo Tray & Events".into())
            .spawn(move || unsafe {
                let mut msg = MSG::default();
                let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                me.thread.store(GetCurrentThreadId(), Release);
                let (input_me, input_ready) = (me.clone(), std::sync::mpsc::sync_channel(1));
                let input_handle = thread::Builder::new()
                    .name("GlobalUndo Input Hook".into())
                    .spawn(move || {
                        let mut imsg = MSG::default();
                        let _ = PeekMessageW(&mut imsg, None, 0, 0, PM_NOREMOVE);
                        input_me.input_thread.store(GetCurrentThreadId(), Relaxed);
                        let inst = GetModuleHandleW(None).ok().map(|h| HINSTANCE(h.0));
                        let Ok(hook) = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard), inst, 0)
                            .map_err(|e| {
                                let _ = input_ready.0.send(Err(e.to_string()));
                            })
                        else {
                            return;
                        };
                        let mut mouse_hook: Option<HHOOK> = None;
                        let _ = input_ready.0.send(Ok(()));
                        while GetMessageW(&mut imsg, None, 0, 0).0 > 0 {
                            match imsg.message {
                                WATCH_MOUSE
                                    if input_me.needs_mouse_hook() && mouse_hook.is_none() =>
                                {
                                    mouse_hook =
                                        SetWindowsHookExW(WH_MOUSE_LL, Some(mouse), inst, 0).ok();
                                }
                                WATCH_MOUSE if !input_me.needs_mouse_hook() => {
                                    if let Some(h) = mouse_hook.take() {
                                        let _ = UnhookWindowsHookEx(h);
                                    }
                                }
                                _ => {
                                    let _ = TranslateMessage(&imsg);
                                    DispatchMessageW(&imsg);
                                }
                            }
                        }
                        for h in [Some(hook), mouse_hook].into_iter().flatten() {
                            let _ = UnhookWindowsHookEx(h);
                        }
                    });
                let Ok(input_handle) = input_handle else {
                    let _ = ready.0.send(Err("无法创建键盘监听线程".into()));
                    return;
                };
                match input_ready.1.recv() {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        let _ = ready.0.send(Err(e));
                        let _ = input_handle.join();
                        return;
                    }
                    Err(e) => {
                        let _ = ready.0.send(Err(e.to_string()));
                        let _ = input_handle.join();
                        return;
                    }
                }
                let mut content = Vec::<HWINEVENTHOOK>::new();
                let global = [hook_event(3, 0), hook_event(0x8005, 0)];
                super::tracker::track_foreground();
                me.register_initial_shortcuts();
                let tray = Tray::new();
                let _ = ready.0.send(Ok(()));
                while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                    match msg.message {
                        WM_HOTKEY => {
                            let action = me
                                .hotkeys
                                .read()
                                .ok()
                                .and_then(|registry| registry.action(msg.wParam.0).cloned());
                            if let Some(action) = action {
                                let window = foreground();
                                if action != HotkeyAction::Undo {
                                    super::tracker::track_window(window);
                                }
                                me.dispatch_shortcut(action, window);
                            }
                        }
                        UPDATE_SHORTCUTS => {
                            let request = me
                                .shortcut_request
                                .lock()
                                .ok()
                                .and_then(|mut pending| pending.take());
                            if let Some(request) = request {
                                let _ =
                                    request.reply.send(me.replace_shortcuts_on_thread(
                                        &request.desired,
                                        &request.saved,
                                    ));
                            }
                        }
                        WATCH => {
                            for h in content.drain(..) {
                                let _ = UnhookWinEvent(h);
                            }
                            let pid = me.watch_pid.load(Relaxed);
                            if pid != 0 {
                                content.extend([
                                    hook_event(EVENT_OBJECT_VALUECHANGE, pid),
                                    hook_event(EVENT_OBJECT_TEXTSELECTIONCHANGED, pid),
                                ]);
                            }
                        }
                        _ => {
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                    }
                }
                me.stop.store(true, Relaxed);
                me.thread.store(0, Release);
                if let Ok(mut pending) = me.shortcut_request.lock() {
                    if let Some(request) = pending.take() {
                        let _ = request.reply.send(Err("全局热键监听已退出".into()));
                    }
                }
                me.wake();
                me.post_input_thread(WM_QUIT);
                drop(tray);
                for h in global.into_iter().chain(content) {
                    let _ = UnhookWinEvent(h);
                }
                if let Ok(registry) = me.hotkeys.read() {
                    for id in registry.ids() {
                        let _ = UnregisterHotKey(None, id);
                    }
                }
                me.undo_registered.store(false, Relaxed);
                let _ = input_handle.join();
            })
            .map_err(|e| e.to_string())?;
        ready.1.recv().map_err(|e| e.to_string())??;
        Ok(handle)
    }
    pub fn shutdown(&self) {
        self.stop.store(true, Relaxed);
        self.finish_submit_req(u64::MAX);
        self.wake();
        self.wake_clipboard();
        self.post_input_thread(WM_QUIT);
        self.post_thread(WM_QUIT);
    }
}
pub static UNDO_SEQ: AtomicU64 = AtomicU64::new(0);
pub static UNDO_WINDOW: AtomicIsize = AtomicIsize::new(0);

fn mod_bit(vk: u32) -> u32 {
    match vk {
        0x10 | 0xa0 | 0xa1 => 1,
        0x11 | 0xa2 | 0xa3 => 2,
        0x12 | 0xa4 | 0xa5 => 4,
        0x5b | 0x5c => 8,
        _ => 0,
    }
}

fn physical_mods() -> u32 {
    (down(VK_SHIFT.0) as u32)
        | ((down(VK_CONTROL.0) as u32) << 1)
        | ((down(VK_MENU.0) as u32) << 2)
        | (((down(VK_LWIN.0) || down(VK_RWIN.0)) as u32) << 3)
}

#[derive(Debug, PartialEq, Eq)]
enum GlobalPress {
    Registered { alt_summon: bool },
    App { window: isize, action: HotkeyAction },
    HeldRepeat,
    Other,
}

fn classify_global_press(registry: &HotkeyRegistry, chord: Hotkey, held_vk: u32) -> GlobalPress {
    if registry.registered(chord) {
        GlobalPress::Registered {
            alt_summon: chord.mods == 4
                && held_vk != chord.key
                && registry.active(chord, &HotkeyAction::Summon),
        }
    } else if held_vk != 0 && held_vk == chord.key {
        GlobalPress::HeldRepeat
    } else {
        GlobalPress::Other
    }
}

fn classify_press(
    registry: &HotkeyRegistry,
    chord: Hotkey,
    held_vk: u32,
    resolve: impl FnOnce() -> Option<(isize, String)>,
) -> GlobalPress {
    let route = classify_global_press(registry, chord, held_vk);
    if route != GlobalPress::Other {
        return route;
    }
    // Only query the foreground process for an exact match, never for ordinary typing.
    let Some(apps) = registry.apps_for(chord) else {
        return route;
    };
    let Some((window, name)) = resolve() else {
        return route;
    };
    match apps.get(&crate::core::process_key(&name)) {
        Some(action) => GlobalPress::App {
            window,
            action: action.clone(),
        },
        None => GlobalPress::Other,
    }
}

fn foreground_app() -> Option<(isize, String)> {
    let window = foreground();
    let owner = pid(window);
    if window == 0 || owner == 0 || owner == std::process::id() {
        return None;
    }
    let (name, _, _) = process(owner)?;
    (foreground() == window).then_some((window, name))
}

pub(crate) fn classify_popup_overlay_key(
    vk: u32,
    ctrl: bool,
    shift: bool,
    alt: bool,
    win: bool,
) -> Option<UiEvent> {
    if win || alt {
        return None;
    }
    let nav_or_action = matches!(
        vk,
        0x26 | 0x28 | 0x25 | 0x27 | 0x21 | 0x22 | 0x24 | 0x23 | 0x0d | 0x1b | 0x2e
    ) || (!ctrl && !shift && matches!(vk, 0x71 | 0x72))
        || (ctrl && matches!(vk, 0x43 | 0x56 | 0x46 | 0x30..=0x39 | 0x60..=0x69))
        || (ctrl && !shift && matches!(vk, 0x41 | 0x20 | 0x4e));
    if nav_or_action {
        return Some(UiEvent::PopupKey {
            vk,
            ctrl,
            shift,
            alt,
        });
    }
    if !ctrl
        && !alt
        && matches!(
            vk,
            0x41..=0x5a | 0x30..=0x39 | 0x60..=0x69 | 0x20 | 0xba..=0xc0 | 0xdb..=0xdf | 0x08
        )
    {
        return Some(UiEvent::PopupKey {
            vk,
            ctrl: false,
            shift,
            alt: false,
        });
    }
    None
}

unsafe extern "system" fn keyboard(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code >= 0 {
        if let Some(s) = SIGNALS.get() {
            let k = &*(l.0 as *const KBDLLHOOKSTRUCT);
            if k.dwExtraInfo == super::tracker::SYNTHETIC_INPUT_TAG {
                return CallNextHookEx(None, code, w, l);
            }
            let msg = w.0 as u32;
            let is_down = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
            let is_up = matches!(msg, WM_KEYUP | WM_SYSKEYUP);
            let bit = mod_bit(k.vkCode);
            if bit != 0 {
                if is_down {
                    s.mod_state.fetch_or(bit, Relaxed);
                } else if is_up {
                    s.mod_state.fetch_and(!bit, Relaxed);
                }
            }
            if bit == 0 && k.vkCode != 0 && s.held_app_vk.load(Relaxed) == k.vkCode {
                // The original application received no down event. Keep repeat and up
                // paired with it even if a modifier was released or focus has changed.
                if is_up {
                    s.held_app_vk.store(0, Relaxed);
                    super::tracker::set_hotkey_vk(s.summon_vk.load(Acquire) as u16);
                }
                return LRESULT(1);
            }
            if is_up
                && bit == 0
                && s.held_registered_vk
                    .compare_exchange(k.vkCode, 0, Release, Relaxed)
                    .is_ok()
            {
                super::tracker::set_hotkey_vk(s.summon_vk.load(Acquire) as u16);
            }
            if is_down {
                if s.route_recording(k.vkCode, bit, foreground, |dialog, mods| {
                    PostMessageW(
                        Some(hwnd(dialog)),
                        RECORDED_CHORD,
                        WPARAM(k.vkCode as usize),
                        LPARAM(mods as isize),
                    )
                    .is_ok()
                }) {
                    return LRESULT(1);
                }
                let overlay = s.popup.load(Relaxed) != 0 && !s.popup_active_edit.load(Relaxed);
                if bit == 0 {
                    let (route, mods) = {
                        // While the owner thread is changing registrations, never swallow
                        // a candidate in the overlay before Windows can dispatch its WM_HOTKEY.
                        let Ok(registry) = s.hotkeys.try_read() else {
                            return CallNextHookEx(None, code, w, l);
                        };
                        let mods = if overlay || registry.candidate_vk(k.vkCode) {
                            let mods = physical_mods();
                            s.mod_state.store(mods, Relaxed);
                            mods
                        } else {
                            s.mod_state.load(Relaxed)
                        };
                        let chord = Hotkey {
                            key: k.vkCode,
                            mods,
                        };
                        (
                            classify_press(
                                &registry,
                                chord,
                                s.held_registered_vk.load(Acquire),
                                foreground_app,
                            ),
                            mods,
                        )
                    };
                    match route {
                        GlobalPress::App { window, action } => {
                            s.held_app_vk.store(k.vkCode, Relaxed);
                            super::tracker::set_hotkey_vk(k.vkCode as u16);
                            if mods == 4
                                && action == HotkeyAction::Summon
                                && class(window) == "Outlook Host"
                            {
                                super::tracker::mask_outlook_alt();
                            }
                            s.dispatch_shortcut(action, window);
                            return LRESULT(1);
                        }
                        GlobalPress::Registered { alt_summon } => {
                            // RegisterHotKey owns this press, including when the popup
                            // would otherwise consume the same combination.
                            s.held_registered_vk.store(k.vkCode, Release);
                            super::tracker::set_hotkey_vk(k.vkCode as u16);
                            // Windows consumes the registered key. Without another key before
                            // Alt-up, new Outlook moves focus to its ribbon within the same WebView.
                            if alt_summon && class(foreground()) == "Outlook Host" {
                                super::tracker::mask_outlook_alt();
                            }
                            return CallNextHookEx(None, code, w, l);
                        }
                        GlobalPress::HeldRepeat => {
                            // Paste can synthetically release modifiers before the real
                            // key-up. Keep repeats of this one hotkey out of the editor.
                            return LRESULT(1);
                        }
                        GlobalPress::Other => {}
                    }
                    if overlay {
                        let shift = (mods & 1) != 0;
                        let ctrl = (mods & 2) != 0;
                        let alt = (mods & 4) != 0;
                        let win = (mods & 8) != 0;
                        if let Some(ev) =
                            classify_popup_overlay_key(k.vkCode, ctrl, shift, alt, win)
                        {
                            s.emit(ev);
                            return LRESULT(1);
                        }
                    }
                }
                if bit == 0 && s.needs_mouse_hook() {
                    s.emit(UiEvent::Outside(foreground()));
                }
                if s.enabled.load(Relaxed) {
                    let now = millis();
                    s.last_input.store(now, Relaxed);
                    s.input_seq.fetch_add(1, Relaxed);
                    let mods = s.mod_state.load(Relaxed);
                    let plain = (mods & !1 == 0
                        && matches!(k.vkCode, 0x41..=0x5a | 0x20 | 0xba..=0xc0 | 0xdb..=0xdf))
                        || k.vkCode == 0xe7;
                    s.typing_at.store(if plain { now } else { 0 }, Relaxed);
                    // Trigger immediate 0ms read before clear/delete/cut/submit/select-all can wipe unread drafts.
                    let is_submit = k.vkCode == 0x0d && (mods & !3 == 0);
                    if matches!(k.vkCode, 0x08 | 0x09 | 0x0d | 0x1b | 0x2e)
                        || (mods == 2 && matches!(k.vkCode, 0x41 | 0x56 | 0x58 | 0x59 | 0x5a))
                    {
                        s.urgent_read.store(true, Relaxed);
                    } else if mods & !1 == 0
                        && matches!(k.vkCode, 0x20 | 0x30..=0x39 | 0xba..=0xbf | 0xdb..=0xdf)
                    {
                        // IME candidate commit keys (Space, 1-9, punctuation) settle text within a few ms;
                        // schedule a 25ms fast follow-up read so Space -> Enter never misses the committed phrase.
                        s.quick_read.store(true, Relaxed);
                    }
                    let fg = foreground();
                    let sync_req =
                        if is_submit && fg != 0 && s.active_target_window.load(Relaxed) == fg {
                            Some(s.submit_req.fetch_add(1, Acquire) + 1)
                        } else {
                            None
                        };
                    if k.vkCode == 0xe7 {
                        s.packet_active.store(true, Relaxed);
                        let _ = s.packet_tx.try_send(UnicodePacket {
                            window: fg,
                            focus_hwnd: focus(fg),
                            focus_seq: s.focus_seq.load(Relaxed),
                            unit: k.scanCode as u16,
                            vk: 0xe7,
                            at: now,
                        });
                    } else if s.packet_active.load(Relaxed) && matches!(k.vkCode, 0x08 | 0x0d) {
                        let _ = s.packet_tx.try_send(UnicodePacket {
                            window: fg,
                            focus_hwnd: focus(fg),
                            focus_seq: s.focus_seq.load(Relaxed),
                            unit: 0,
                            vk: k.vkCode,
                            at: now,
                        });
                    }
                    s.wake();
                    if let Some(req) = sync_req {
                        s.wait_submit_read(req, Duration::from_millis(25));
                    }
                }
            } else if is_up && s.enabled.load(Relaxed) && bit == 0 {
                s.input_seq.fetch_add(1, Relaxed);
                s.wake();
            }
        }
    }
    CallNextHookEx(None, code, w, l)
}
unsafe extern "system" fn mouse(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code >= 0
        && matches!(
            w.0 as u32,
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
        )
    {
        if let Some(s) = SIGNALS.get() {
            let popup = s.popup.load(Relaxed);
            let menu = s.menu_popup.load(Relaxed);
            let sub = s.submenu_popup.load(Relaxed);
            if popup != 0 || menu != 0 || sub != 0 {
                let m = &*(l.0 as *const MSLLHOOKSTRUCT);
                let in_menu = (menu != 0 && contains(rect(menu), m.pt.x, m.pt.y))
                    || (sub != 0 && contains(rect(sub), m.pt.x, m.pt.y));
                let outside_menu = (menu != 0 || sub != 0) && !in_menu;
                let outside_popup = popup != 0
                    && !contains(rect(popup), m.pt.x, m.pt.y)
                    && !own_window_at(m.pt.x, m.pt.y);
                if outside_menu || outside_popup {
                    s.emit(UiEvent::Click(m.pt.x, m.pt.y));
                }
            }
        }
    }
    CallNextHookEx(None, code, w, l)
}
unsafe extern "system" fn winevent(
    _: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    _: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    if let Some(s) = SIGNALS.get() {
        if event == 3 {
            super::tracker::track_foreground();
            let w = root_window(value(hwnd));
            if w != 0 && s.last_foreground.swap(w, Relaxed) != w {
                s.packet_active.store(false, Relaxed);
                s.foreground_seq.fetch_add(1, Relaxed);
            }
            s.typing_at.store(0, Relaxed);
            s.focus_seq.fetch_add(1, Relaxed);
            s.wake();
        } else if event == 0x8005 {
            let w = root_window(value(hwnd));
            let fg = foreground();
            // Ignore background / IME candidate popup (TextInputHost.exe) focus churn that does not belong to the active window.
            if w == 0 || w == fg || w == s.last_foreground.load(Relaxed) {
                super::tracker::track_foreground();
                s.typing_at.store(0, Relaxed);
                s.focus_seq.fetch_add(1, Relaxed);
                s.wake();
            }
        } else {
            if event == EVENT_OBJECT_VALUECHANGE {
                s.value_changed_at.store(millis(), Relaxed);
            }
            s.content_seq.fetch_add(1, Relaxed);
            s.wake();
        }
    }
}
const NOTIFY_FOR_THIS_SESSION: u32 = 0;

#[link(name = "wtsapi32")]
extern "system" {
    fn WTSRegisterSessionNotification(hwnd: HWND, dwflags: u32) -> windows::core::BOOL;
    fn WTSUnRegisterSessionNotification(hwnd: HWND) -> windows::core::BOOL;
}
#[link(name = "user32")]
extern "system" {
    fn RegisterSuspendResumeNotification(recipient: HANDLE, flags: u32) -> isize;
    fn UnregisterSuspendResumeNotification(handle: isize) -> windows::core::BOOL;
}

pub(crate) fn is_system_lock_message(msg: u32, wparam: usize) -> bool {
    (msg == WM_WTSSESSION_CHANGE
        && matches!(
            wparam as u32,
            WTS_CONSOLE_DISCONNECT | WTS_REMOTE_DISCONNECT | WTS_SESSION_LOGOFF | WTS_SESSION_LOCK
        ))
        || (msg == WM_POWERBROADCAST && wparam as u32 == PBT_APMSUSPEND)
}

static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
static TRAY_ICON: AtomicIsize = AtomicIsize::new(0);

struct Tray {
    window: HWND,
    icon: HICON,
    session_notified: bool,
    power_notify: isize,
}
impl Tray {
    unsafe fn new() -> Option<Self> {
        let (class, inst) = (
            wide("GlobalUndoRustTray"),
            HINSTANCE(GetModuleHandleW(None).ok()?.0),
        );
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(tray_proc),
            hInstance: inst,
            lpszClassName: PCWSTR(class.as_ptr()),
            ..Default::default()
        });
        let window = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class.as_ptr()),
            PCWSTR(class.as_ptr()),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(inst),
            None,
        )
        .ok()?;
        let icon = icon().unwrap_or_else(|| LoadIconW(None, IDI_APPLICATION).unwrap_or_default());
        clipboard_owner(value(window));
        if let Err(e) = AddClipboardFormatListener(window) {
            crate::metrics::log_event("clipboard_listener_error", None, &e.to_string());
        }
        let session_notified =
            WTSRegisterSessionNotification(window, NOTIFY_FOR_THIS_SESSION).as_bool();
        let power_notify =
            RegisterSuspendResumeNotification(HANDLE(window.0), DEVICE_NOTIFY_WINDOW_HANDLE.0);
        let tray = Self {
            window,
            icon,
            session_notified,
            power_notify,
        };
        let (mut data, tip) = (tray.data(), wide("全局撤销"));
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        data.uCallbackMessage = TRAY;
        data.szTip[..tip.len()].copy_from_slice(&tip);
        TASKBAR_CREATED.store(
            RegisterWindowMessageW(PCWSTR(wide("TaskbarCreated").as_ptr())),
            Relaxed,
        );
        TRAY_ICON.store(icon.0 as isize, Relaxed);
        let _ = Shell_NotifyIconW(NIM_ADD, &data);
        Some(tray)
    }
    unsafe fn data(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.window,
            uID: 1,
            hIcon: self.icon,
            ..Default::default()
        }
    }
}
impl Drop for Tray {
    fn drop(&mut self) {
        unsafe {
            if self.power_notify != 0 {
                let _ = UnregisterSuspendResumeNotification(self.power_notify);
            }
            if self.session_notified {
                let _ = WTSUnRegisterSessionNotification(self.window);
            }
            let _ = RemoveClipboardFormatListener(self.window);
            TRAY_ICON.store(0, Relaxed);
            let _ = Shell_NotifyIconW(NIM_DELETE, &self.data());
            let _ = DestroyWindow(self.window);
            let _ = DestroyIcon(self.icon);
        }
    }
}
unsafe fn icon() -> Option<HICON> {
    let ico = include_bytes!("../../resources/app.ico");
    (ico.len() >= 22).then_some(())?;
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    let base = 6
        + (0..count)
            .find(|i| ico.get(6 + i * 16) == Some(&32))
            .unwrap_or(0)
            * 16;
    let n = u32::from_le_bytes(ico.get(base + 8..base + 12)?.try_into().ok()?) as usize;
    let offset = u32::from_le_bytes(ico.get(base + 12..base + 16)?.try_into().ok()?) as usize;
    CreateIconFromResourceEx(
        ico.get(offset..offset + n)?,
        true,
        0x30000,
        32,
        32,
        LR_DEFAULTCOLOR,
    )
    .ok()
}
unsafe extern "system" fn tray_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match m {
        WM_CLIPBOARDUPDATE => {
            if let Some(s) = SIGNALS.get() {
                s.clipboard_seq.fetch_add(1, Relaxed);
                s.wake_clipboard();
            }
            return LRESULT(0);
        }
        WM_QUERYENDSESSION => {
            if let Some(s) = SIGNALS.get() {
                s.flush_now.store(true, Relaxed);
                s.wake();
            }
            return LRESULT(1);
        }
        WM_ENDSESSION => {
            if w.0 != 0 {
                if let Some(s) = SIGNALS.get() {
                    s.flush_now.store(true, Relaxed);
                    s.stop.store(true, Relaxed);
                    s.wake();
                    s.emit(UiEvent::Quit);
                }
            }
            return LRESULT(0);
        }
        TRAY => {
            if let Some(s) = SIGNALS.get() {
                if l.0 as u32 == WM_LBUTTONUP {
                    s.emit(UiEvent::Summon(0, true));
                } else if l.0 as u32 == WM_RBUTTONUP {
                    let mut p = POINT::default();
                    let _ = GetCursorPos(&mut p);
                    s.emit(UiEvent::TrayMenu(p.x, p.y));
                }
            }
            return LRESULT(0);
        }
        _ if m != 0 && m == TASKBAR_CREATED.load(Relaxed) => {
            let ico = TRAY_ICON.load(Relaxed);
            if ico != 0 {
                let tip = wide("全局撤销");
                let mut data = NOTIFYICONDATAW {
                    cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                    hWnd: h,
                    uID: 1,
                    hIcon: HICON(ico as *mut _),
                    uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
                    uCallbackMessage: TRAY,
                    ..Default::default()
                };
                data.szTip[..tip.len()].copy_from_slice(&tip);
                let _ = Shell_NotifyIconW(NIM_ADD, &data);
            }
            return LRESULT(0);
        }
        _ if is_system_lock_message(m, w.0) => {
            if let Some(s) = SIGNALS.get() {
                s.request_system_lock();
            }
        }
        _ => {}
    }
    DefWindowProcW(h, m, w, l)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn recorder_only_takes_chords_for_the_armed_foreground_dialog() {
        let s = Signals::new(
            mpsc::sync_channel(1).0,
            mpsc::sync_channel(1).0,
            mpsc::channel().0,
            "Alt+·",
            "Ctrl+Alt+Z",
        );
        assert!(!s.route_recording(0xc0, 0, || panic!(), |_, _| panic!()));
        s.record_into(123);
        assert!(!s.route_recording(0xc0, 0, || 456, |_, _| panic!()));
        assert!(!s.route_recording(0x09, 0, || 123, |_, _| panic!()));
        assert!(s.route_recording(0xa4, mod_bit(0xa4), || 123, |_, _| panic!()));
        s.mod_state.store(4, Relaxed);
        assert!(s.route_recording(
            0xc0,
            0,
            || 123,
            |target, mods| {
                assert_eq!((target, mods), (123, 4));
                true
            }
        ));
        assert_eq!(s.held_app_vk.load(Relaxed), 0xc0);
        assert!(!s.route_recording(0x51, 0, || 123, |_, _| false));
        s.record_into(0);
        assert!(!s.route_recording(0x51, 0, || 123, |_, _| panic!()));
    }

    #[test]
    fn shortcut_scope_uses_current_process_and_keeps_all_global_chords() {
        use crate::settings::ShortcutBinding;
        let bind = |process: &str, key: &str| ShortcutBinding {
            process: process.into(),
            key: key.into(),
        };
        let mut s = Settings::default();
        s.extra_shortcuts.insert(
            "summon".into(),
            vec![
                bind("", "Alt+F8"),
                bind("Writer.exe", "Ctrl+Q"),
                bind("writer", "Ctrl+Space"),
            ],
        );
        s.extra_shortcuts.insert(
            "undo".into(),
            vec![bind("", "Ctrl+F9"), bind("Other", "Ctrl+Q")],
        );
        s.extra_shortcuts
            .insert("item:test".into(), vec![bind("Writer", "Ctrl+1")]);
        let desired = DesiredHotkeys::from_settings(&s).unwrap();
        let mut registry = HotkeyRegistry::new();
        let mut registered = Vec::new();
        registry
            .replace(
                &desired,
                &DesiredHotkeys::default(),
                |_, key| {
                    registered.push(key);
                    Ok(())
                },
                |_| Ok(()),
                |_| unreachable!(),
            )
            .unwrap();
        assert_eq!(registered.len(), 4);
        let key = |s| Hotkey::parse(s).unwrap();
        for (binding, alt_summon) in [
            ("Alt+·", true),
            ("Alt+F8", true),
            ("Ctrl+Alt+Z", false),
            ("Ctrl+F9", false),
        ] {
            assert_eq!(
                classify_press(&registry, key(binding), 0, || unreachable!()),
                GlobalPress::Registered { alt_summon }
            );
        }
        let route = |chord, name: &str| {
            classify_press(&registry, key(chord), 0, || Some((33, name.into())))
        };
        for (binding, app, action) in [
            ("Ctrl+Q", "WRITER", HotkeyAction::Summon),
            ("Ctrl+Q", "other.EXE", HotkeyAction::Undo),
            ("Ctrl+Space", "Writer", HotkeyAction::Summon),
            (
                "Ctrl+1",
                "Writer",
                HotkeyAction::Shortcut("item:test".into()),
            ),
        ] {
            assert!(!registered.contains(&key(binding)));
            assert!(registry.candidate_vk(key(binding).key));
            assert_eq!(route(binding, app), GlobalPress::App { window: 33, action });
            assert_eq!(route(binding, "third"), GlobalPress::Other);
        }
        assert_eq!(
            classify_press(&registry, key("Ctrl+Q"), 0, || None),
            GlobalPress::Other
        );
        assert_eq!(
            classify_press(&registry, key("Q"), 0, || unreachable!()),
            GlobalPress::Other
        );
        assert_eq!(
            classify_press(&registry, key("Ctrl+1"), b'1' as u32, || unreachable!()),
            GlobalPress::HeldRepeat
        );
    }

    #[test]
    fn outlook_alt_mask_only_applies_to_the_first_registered_alt_summon() {
        for (binding, expected) in [("Alt+F8", true), ("Ctrl+`", false), ("Ctrl+Alt+F8", false)] {
            let mut registry = HotkeyRegistry::new();
            let desired = DesiredHotkeys::parse(
                binding,
                "Ctrl+Alt+Z",
                &BTreeMap::from([("item:1".into(), "Alt+1".into())]),
            )
            .unwrap();
            registry
                .replace(
                    &desired,
                    &DesiredHotkeys::default(),
                    |_, _| Ok(()),
                    |_| Ok(()),
                    |_| unreachable!(),
                )
                .unwrap();
            let summon = Hotkey::parse(binding).unwrap();
            assert_eq!(
                classify_global_press(&registry, summon, 0),
                GlobalPress::Registered {
                    alt_summon: expected
                }
            );
            assert_eq!(
                classify_global_press(&registry, Hotkey::parse("Alt+1").unwrap(), 0),
                GlobalPress::Registered { alt_summon: false }
            );
        }
    }

    #[test]
    fn registered_overlay_keys_and_held_repeats_are_routed_separately() {
        let summon = Hotkey::parse("Alt+`").unwrap();
        let mut registry = HotkeyRegistry::new();
        assert_eq!(
            classify_global_press(&registry, summon, 0),
            GlobalPress::Other
        );
        let desired = DesiredHotkeys::parse(
            "",
            "Ctrl+Alt+Z",
            &BTreeMap::from([("item:1".into(), "Ctrl+Space".into())]),
        )
        .unwrap();
        registry
            .replace(
                &desired,
                &DesiredHotkeys::default(),
                |_, _| Ok(()),
                |_| Ok(()),
                |_| unreachable!(),
            )
            .unwrap();
        let chord = Hotkey::parse("Ctrl+Space").unwrap();
        assert_eq!(
            classify_global_press(&registry, chord, 0),
            GlobalPress::Registered { alt_summon: false }
        );
        assert!(classify_popup_overlay_key(chord.key, true, false, false, false).is_some());
        assert_eq!(
            classify_global_press(
                &registry,
                Hotkey {
                    key: chord.key,
                    mods: 0
                },
                chord.key
            ),
            GlobalPress::HeldRepeat
        );
        assert_eq!(
            classify_global_press(&registry, Hotkey::parse("A").unwrap(), chord.key),
            GlobalPress::Other
        );
        assert_eq!(
            classify_global_press(&registry, summon, 0),
            GlobalPress::Registered { alt_summon: true }
        );
        assert_eq!(
            classify_global_press(&registry, summon, summon.key),
            GlobalPress::Registered { alt_summon: false }
        );
        assert_eq!(
            classify_global_press(
                &registry,
                Hotkey {
                    key: chord.key,
                    mods: 0
                },
                0
            ),
            GlobalPress::Other
        );
    }

    #[test]
    fn popup_overlay_key_routing_covers_navigation_shortcuts_and_blind_search() {
        // Navigation keys (Up, Down, Enter, Esc, Delete, F3)
        assert!(matches!(
            classify_popup_overlay_key(VK_DOWN.0 as u32, false, false, false, false),
            Some(UiEvent::PopupKey {
                vk: 0x28,
                ctrl: false,
                shift: false,
                alt: false
            })
        ));
        assert!(matches!(
            classify_popup_overlay_key(VK_RETURN.0 as u32, false, true, false, false),
            Some(UiEvent::PopupKey {
                vk: 0x0d,
                ctrl: false,
                shift: true,
                alt: false
            })
        ));
        assert!(matches!(
            classify_popup_overlay_key(VK_F3.0 as u32, false, false, false, false),
            Some(UiEvent::PopupKey { vk: 0x72, .. })
        ));
        assert!(matches!(
            classify_popup_overlay_key(VK_F2.0 as u32, false, false, false, false),
            Some(UiEvent::PopupKey { vk: 0x71, .. })
        ));
        for vk in [b'A' as u32, b'N' as u32, VK_SPACE.0 as u32] {
            assert!(matches!(
                classify_popup_overlay_key(vk, true, false, false, false),
                Some(UiEvent::PopupKey { ctrl: true, .. })
            ));
        }
        assert!(matches!(
            classify_popup_overlay_key(b'F' as u32, true, true, false, false),
            Some(UiEvent::PopupKey {
                ctrl: true,
                shift: true,
                ..
            })
        ));
        // Ctrl shortcuts: Ctrl+C, Ctrl+V, Ctrl+F, Ctrl+1, Ctrl+Numpad2
        assert!(matches!(
            classify_popup_overlay_key(b'C' as u32, true, false, false, false),
            Some(UiEvent::PopupKey {
                vk: 0x43,
                ctrl: true,
                shift: false,
                alt: false
            })
        ));
        assert!(matches!(
            classify_popup_overlay_key(b'1' as u32, true, false, false, false),
            Some(UiEvent::PopupKey {
                vk: 0x31,
                ctrl: true,
                ..
            })
        ));
        assert!(matches!(
            classify_popup_overlay_key(VK_NUMPAD2.0 as u32, true, false, false, false),
            Some(UiEvent::PopupKey {
                vk: 0x62,
                ctrl: true,
                ..
            })
        ));
        // Unrelated Ctrl+Z or Alt+A is NOT swallowed by overlay search starter
        assert!(classify_popup_overlay_key(b'Z' as u32, true, false, false, false).is_none());
        assert!(classify_popup_overlay_key(b'A' as u32, false, false, true, false).is_none());
        assert!(classify_popup_overlay_key(VK_LEFT.0 as u32, false, false, true, false).is_none());
        assert!(classify_popup_overlay_key(VK_F2.0 as u32, true, false, false, false).is_none());
        // Win+Left is NOT swallowed
        assert!(classify_popup_overlay_key(VK_LEFT.0 as u32, false, false, false, true).is_none());
        // Blind-typing search starters (A-Z, 0-9, Space, OEM punctuation, Backspace)
        assert!(matches!(
            classify_popup_overlay_key(b'Q' as u32, false, true, false, false),
            Some(UiEvent::PopupKey {
                vk: 0x51,
                ctrl: false,
                shift: true,
                alt: false
            })
        ));
        assert!(matches!(
            classify_popup_overlay_key(VK_OEM_2.0 as u32, false, false, false, false),
            Some(UiEvent::PopupKey {
                vk: 0xbf,
                ctrl: false,
                ..
            })
        ));
        assert!(matches!(
            classify_popup_overlay_key(VK_BACK.0 as u32, false, false, false, false),
            Some(UiEvent::PopupKey {
                vk: 0x08,
                ctrl: false,
                ..
            })
        ));
    }
}
