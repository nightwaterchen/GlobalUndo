use super::*;
use crate::platform::{
    buffers::{self, BufferPayload, BufferSlots, ClipboardBackup},
    tracker::ExternalTarget,
};

pub enum Transfer {
    Store(usize, BufferPayload),
    Capture(usize, ExternalTarget),
    PasteSlot(usize, ExternalTarget),
    Batch {
        payload: BufferPayload,
        target: Option<ExternalTarget>,
        chains: Vec<String>,
        bump_order: bool,
    },
    Clear,
}

fn as_payload(value: &BufferPayload) -> PastePayload<'_> {
    match value {
        BufferPayload::Text { text, formats } => PastePayload::Text(text, formats.as_deref()),
        BufferPayload::Image {
            png,
            formats,
            source_path,
        } => PastePayload::Image {
            png,
            formats: formats.as_deref(),
            source_path: source_path.as_deref(),
        },
    }
}

pub(super) struct TransferContext<'a> {
    pub state: &'a Arc<SharedState>,
    pub signals: &'a Signals,
    pub active: Option<&'a Target>,
    pub departed: &'a [DepartedObservation],
    pub only: Option<u32>,
    pub uia: &'a mut Uia,
    pub slots: &'a mut BufferSlots,
}

impl TransferContext<'_> {
    pub fn execute(&mut self, task: Transfer) -> Result<(), String> {
        let state = self.state;
        let signals = self.signals;
        if state.lock().unwrap().locked || signals.has_pending_lock() {
            self.slots.clear();
            return Err("票夹已锁定，已取消剪贴操作".into());
        }
        let excluded = |name: &str| excludes(state, name);
        match task {
            Transfer::Clear => self.slots.clear(),
            Transfer::Store(slot, payload) => self.slots.set(slot, payload)?,
            Transfer::Capture(slot, target) => {
                let (window, focus, pid) = (target.active_hwnd, target.focus_hwnd, target.pid);
                let (name, started, _) = d::process(pid).ok_or("无法确认复制目标")?;
                if self.only.is_some_and(|p| p != pid)
                    || excluded(&name)
                    || !target.is_valid()
                    || self
                        .active
                        .is_some_and(|t| t.window == window && t.is_protected_field())
                {
                    return Err("此输入框受保护或不在采集范围内".into());
                }
                let live = self.uia.find(window, &name, started);
                if matches!(&live,Err(e) if matches!(e.issue,ProbeIssue::Protected|ProbeIssue::ProtectedControl))
                {
                    return Err("此输入框受保护，已取消复制".into());
                }
                let payload =
                    buffers::capture_selection_checked(window, focus, pid, excluded, || {
                        !signals.has_pending_lock()
                            && d::process_started_at(pid) == Some(started)
                            && live
                                .as_ref()
                                .ok()
                                .and_then(Option::as_ref)
                                .is_none_or(|t| !t.is_protected_field() && self.uia.same_focus(t))
                    })?;
                if !signals.has_pending_lock() {
                    self.slots.set(slot, payload)?;
                }
            }
            Transfer::PasteSlot(slot, to) => {
                let value = self
                    .slots
                    .get(slot)
                    .ok_or("此独立剪贴板为空，请先复制内容")?;
                if !to.is_valid() || d::pid(to.active_hwnd) != to.pid {
                    return Err("目标窗口已变化，未使用独立剪贴板".into());
                }
                let (name, started, _) = d::process(to.pid).ok_or("无法确认粘贴目标")?;
                if self.only.is_some_and(|p| p != to.pid)
                    || excluded(&name)
                    || d::native_password(to.focus_hwnd)
                    || self
                        .active
                        .is_some_and(|t| t.window == to.active_hwnd && t.is_protected_field())
                    || matches!(self.uia.find(to.active_hwnd,&name,started),Err(e) if matches!(e.issue, ProbeIssue::Protected|ProbeIssue::ProtectedControl))
                {
                    return Err("目标受保护，已取消独立剪贴板粘贴".into());
                }
                let backup = ClipboardBackup::capture(excluded)?;
                let written = std::cell::Cell::new(None);
                let (used, msg) = paste_to_target(
                    state,
                    signals,
                    self.active,
                    self.departed,
                    self.only,
                    to.active_hwnd,
                    to.focus_hwnd,
                    to.pid,
                    PastePayload::Temporary {
                        value,
                        before: backup.sequence(),
                        written: &written,
                    },
                );
                if let Some(seq) = written.get() {
                    // Give the recipient time to consume Ctrl+V. The backup rechecks this same
                    // sequence while holding OpenClipboard, so a later user copy always wins.
                    thread::sleep(Duration::from_millis(180));
                    if !backup.restore_if_current(seq)? {
                        return Err("剪贴板已变化，已保留最新复制的内容".into());
                    }
                }
                if let Some(msg) = msg.filter(|m| !m.starts_with("已发送")) {
                    return Err(msg.split('，').next().unwrap_or(msg).into());
                }
                if !used {
                    return Err("独立剪贴板粘贴未完成".into());
                }
            }
            Transfer::Batch {
                payload,
                target,
                chains,
                bump_order,
            } => {
                let payload = as_payload(&payload);
                let used = if let Some(to) = target {
                    let (used, msg) = paste_to_target(
                        state,
                        signals,
                        self.active,
                        self.departed,
                        self.only,
                        to.active_hwnd,
                        to.focus_hwnd,
                        to.pid,
                        payload,
                    );
                    if let Some(msg) = msg {
                        signals.emit(UiEvent::Notice(msg.into()));
                    }
                    used
                } else {
                    payload.copy(false)?;
                    true
                };
                if used && !chains.is_empty() {
                    let mut s = state.lock().unwrap();
                    let at = core::now();
                    for id in chains {
                        s.engine.mark_item_used(&id, bump_order, at);
                    }
                    drop(s);
                    flush(state, signals);
                }
            }
        }
        Ok(())
    }
}
