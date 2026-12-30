use super::{
    dialog::{Form, ShortcutPanel},
    *,
};
use global_undo::{
    backend::transfer::Transfer,
    platform::signals::{standard_shortcuts, Hotkey, Signals},
    settings::{Settings, ShortcutBinding, DEFAULT_HOTKEY},
};
use std::collections::{BTreeMap, BTreeSet};

fn binding<'a>(settings: &'a Settings, action: &str) -> &'a str {
    match action {
        "summon" if Hotkey::parse(&settings.hotkey) == Hotkey::parse(DEFAULT_HOTKEY) => {
            DEFAULT_HOTKEY
        }
        "summon" => &settings.hotkey,
        "undo" => &settings.undo_hotkey,
        _ => settings
            .shortcuts
            .get(action)
            .map(String::as_str)
            .unwrap_or(""),
    }
}

pub(super) fn keys_for<'a>(s: &'a Settings, action: &str, process: &str) -> Vec<&'a str> {
    let primary = binding(s, action);
    let mut keys = Vec::new();
    if process.is_empty() && !primary.is_empty() {
        keys.push(primary);
    }
    for b in s.extra_shortcuts.get(action).into_iter().flatten() {
        if core::process_key(&b.process) == process {
            keys.push(&b.key);
        }
    }
    keys
}

pub(super) fn replace_keys(s: &mut Settings, action: &str, process: &str, text: &str) {
    let mut keys = text.lines().map(str::trim).filter(|k| !k.is_empty());
    if process.is_empty() {
        let first = keys.next().unwrap_or_default();
        match action {
            "summon" => s.hotkey = first.into(),
            "undo" => s.undo_hotkey = first.into(),
            _ if first.is_empty() => {
                s.shortcuts.remove(action);
            }
            _ => {
                s.shortcuts.insert(action.into(), first.into());
            }
        }
    }
    let extras = s.extra_shortcuts.entry(action.into()).or_default();
    extras.retain(|b| core::process_key(&b.process) != process);
    extras.extend(keys.map(|key| ShortcutBinding {
        process: process.into(),
        key: key.into(),
    }));
    if extras.is_empty() {
        s.extra_shortcuts.remove(action);
    }
}

fn window_processes() -> BTreeMap<String, PathBuf> {
    use windows::Win32::{
        Foundation::HWND,
        UI::WindowsAndMessaging::{EnumWindows, IsWindowVisible},
    };
    unsafe extern "system" fn collect(window: HWND, data: LPARAM) -> windows::core::BOOL {
        if IsWindowVisible(window).as_bool() {
            let pid = d::pid(d::value(window));
            if pid != 0 && pid != std::process::id() {
                (*(data.0 as *mut HashSet<u32>)).insert(pid);
            }
        }
        windows::core::BOOL(1)
    }
    let mut pids = HashSet::<u32>::new();
    unsafe {
        let _ = EnumWindows(
            Some(collect),
            LPARAM((&mut pids as *mut HashSet<u32>) as isize),
        );
    }
    pids.into_iter()
        .filter_map(d::process)
        .map(|(name, _, path)| (core::process_key(&name), path))
        .collect()
}

impl App {
    pub(super) fn apply_preferences(&mut self) {
        let s = self.backend.state.lock().unwrap().settings.clone();
        self.update_appearance();
        if self.main_hwnd() != 0 {
            if let Err(e) = d::set_opacity(self.main_hwnd(), s.opacity) {
                self.action_error(&e);
            }
        }
        if let Err(e) = self.register_bindings(&s, &s) {
            self.action_error(&e);
        }
    }
    fn register_bindings(&self, s: &Settings, saved: &Settings) -> Result<(), String> {
        if self.demo || self.headless {
            return Signals::validate_shortcuts(s);
        }
        self.backend.signals.set_shortcuts(s, saved)
    }
    pub(super) fn save_bindings(&mut self, new: Settings) -> Result<(), String> {
        let old = self.backend.state.lock().unwrap().settings.clone();
        let changed = old.hotkey != new.hotkey
            || old.undo_hotkey != new.undo_hotkey
            || old.shortcuts != new.shortcuts
            || old.extra_shortcuts != new.extra_shortcuts;
        if changed {
            self.register_bindings(&new, &old)?;
        }
        if let Err(e) = self.set_preferences(new) {
            if changed {
                self.register_bindings(&old, &old)?;
            }
            return Err(e);
        }
        Ok(())
    }
    pub(super) fn appearance_settings(&mut self) -> Result<(), String> {
        let mut s = self.backend.state.lock().unwrap().settings.clone();
        let mut f = Form::new("外观与预览", "保存");
        f.public();
        let theme = f.choice(
            "主题",
            &["跟随系统", "浅色", "深色"],
            match s.theme.as_str() {
                "light" => 1,
                "dark" => 2,
                _ => 0,
            },
        );
        let opacity = f.choice(
            "票夹不透明度",
            &["100%", "90%", "80%", "70%", "60%"],
            ((100 - s.opacity) / 10) as usize,
        );
        let lines = f.choice(
            "文字预览",
            &["1 行", "2 行", "3 行", "4 行", "5 行", "6 行"],
            (s.preview_lines - 1) as usize,
        );
        if !f.show(self)? {
            return Ok(());
        }
        s.theme = ["system", "light", "dark"][f.number(theme)].into();
        s.opacity = 100 - 10 * f.number(opacity) as u8;
        s.preview_lines = 1 + f.number(lines) as u8;
        self.set_preferences(s)?;
        self.apply_preferences();
        self.refresh(true);
        Ok(())
    }
    pub(super) fn paste_settings(&mut self) -> Result<(), String> {
        let mut s = self.backend.state.lock().unwrap().settings.clone();
        let mut f = Form::new("多项粘贴设置", "保存");
        f.public();
        let separators = ["\r\n", " ", "，", ", ", "\t", "", "\r\n\r\n"];
        let index = separators
            .iter()
            .position(|sep| *sep == s.paste_separator)
            .unwrap_or(separators.len());
        let style = f.choice(
            "文字分隔符",
            &[
                "换行",
                "空格",
                "中文逗号",
                "英文逗号和空格",
                "制表符",
                "无",
                "空一行",
                "自定义",
            ],
            index,
        );
        let custom = f.input(
            "自定义分隔符（选中自定义时生效）",
            if index == separators.len() {
                &s.paste_separator
            } else {
                ""
            },
        );
        let reverse = f.check("按列表倒序组合（从下往上）", s.paste_reverse);
        f.note(
            "按住 Ctrl 逐条选择，按住 Shift 选中连续多条。按回车粘贴，按 Ctrl+C 复制。",
            2,
        );
        if !f.show(self)? {
            return Ok(());
        }
        let sep = separators
            .get(f.number(style))
            .copied()
            .unwrap_or_else(|| f.value(custom));
        if sep.chars().count() > 200 {
            return Err("分隔符最多 200 个字符".into());
        }
        s.paste_separator = sep.into();
        s.paste_reverse = f.checked(reverse);
        self.set_preferences(s)
    }
    pub(super) fn shortcut_settings(&mut self) -> Result<(), String> {
        let panel = ShortcutPanel::new(self);
        self.close_menus(false);
        let (s, history) = {
            let state = self.backend.state.lock().unwrap();
            (state.settings.clone(), state.history().1)
        };
        let mut actions = standard_shortcuts();
        for key in s
            .shortcuts
            .keys()
            .chain(s.extra_shortcuts.keys())
            .collect::<BTreeSet<_>>()
        {
            if let Some(id) = key.strip_prefix("item:") {
                let name = history
                    .ticket_by_id(id)
                    .map(|i| {
                        if i.snapshot.label.is_empty() {
                            "记录".into()
                        } else {
                            format!("记录 · {}", i.snapshot.label)
                        }
                    })
                    .unwrap_or_else(|| "记录已失效".into());
                actions.push((key.clone(), name));
            } else if let Some(name) = key.strip_prefix("group:") {
                actions.push((key.clone(), format!("分类 · {name}")));
            }
        }
        self.choose_binding(&s, &actions, panel)
    }
    pub(super) fn set_binding(&mut self, action: &str, label: &str) -> Result<(), String> {
        let s = self.backend.state.lock().unwrap().settings.clone();
        self.choose_binding(
            &s,
            &[(action.into(), label.into())],
            ShortcutPanel::new(self),
        )
    }

    fn choose_binding(
        &mut self,
        s: &Settings,
        actions: &[(String, String)],
        panel: ShortcutPanel,
    ) -> Result<(), String> {
        let configured: BTreeSet<_> = s
            .extra_shortcuts
            .values()
            .flatten()
            .filter(|b| !b.process.is_empty())
            .map(|b| core::process_key(&b.process))
            .collect();
        let running = window_processes();
        let processes: Vec<_> = configured
            .iter()
            .chain(running.keys().filter(|name| !configured.contains(*name)))
            .collect();
        let icon_dir = self.backend.state.lock().unwrap().dir.join("icons");
        let mut scopes = vec![
            ("所有软件（全局）".to_owned(), None),
            ("手动输入进程名…".into(), None),
        ];
        scopes.extend(processes.iter().map(|&p| {
            let label = if configured.contains(p) {
                format!("{p}.exe    已有专属键")
            } else {
                format!("{p}.exe")
            };
            let icon =
                icons::AppIcon::for_choice(running.get(p).map(PathBuf::as_path), &icon_dir, p);
            (label, icon)
        }));
        let mut form = panel.form(s, actions, scopes, processes.into_iter().cloned().collect());
        while form.show(self)? {
            let edited = form.shortcut_draft();
            match self.save_bindings(edited) {
                Ok(()) => break,
                Err(error) => form.shortcut_error(error),
            }
        }
        Ok(())
    }

    pub(super) fn handle_shortcut(&mut self, action: &str, window: isize) -> Result<(), String> {
        if self.state.locked
            || self.state.locking
            || !self.state.vault_mode.is_empty()
            || self.backend.signals.has_pending_lock()
        {
            return Err("请先解锁票夹".into());
        }
        self.close_menus(false);
        self.touch_ui();
        if matches!(action, "open_clipboard" | "open_saved") || action.starts_with("group:") {
            if !self.view.shown {
                self.summon(window, false);
            }
            self.state.query.clear();
            self.view.search_debounce_pending = false;
            if let Some(h) = &self.host {
                h.sync_edit_text(EditKind::Search, "", true);
            }
            self.switch_tab(if action == "open_clipboard" {
                "clipboard"
            } else {
                "saved"
            });
            self.state.fav_category = action.strip_prefix("group:").unwrap_or("").to_string();
            self.view.selected = None;
            self.reset_and_refresh();
            return Ok(());
        }
        match action {
            "toggle_recording" => {
                self.toggle();
                return Ok(());
            }
            "new" | "search_more" => return self.run_operation(action, None),
            _ => {}
        }
        let target = if window != 0
            && d::valid(window)
            && d::pid(window) != std::process::id()
            && !tracker::is_auxiliary_or_overlay_window(window)
        {
            ExternalTarget {
                active_hwnd: window,
                focus_hwnd: d::focus(window),
                pid: d::pid(window),
                ..Default::default()
            }
        } else if self.view.shown || self.headless {
            self.current_target()
        } else {
            return Err("请先切换到目标窗口".into());
        };
        let (kind, arg) = action.split_once(':').ok_or("快捷键操作已失效")?;
        if matches!(kind, "buffer_copy" | "buffer_paste") {
            let slot = arg
                .parse::<usize>()
                .ok()
                .filter(|i| *i < 3)
                .ok_or("没有这个独立剪贴板")?;
            let paste = kind == "buffer_paste";
            self.transfer_to_target(
                if paste {
                    Transfer::PasteSlot(slot, target)
                } else {
                    Transfer::Capture(slot, target)
                },
                paste,
            );
            return Ok(());
        }
        let (_, history) = self.backend.state.lock().unwrap().history();
        let item = match kind {
            "item" => history.ticket_by_id(arg).cloned().map(Arc::new),
            "index" => arg
                .parse::<usize>()
                .ok()
                .and_then(|n| history.clipboards.get(n))
                .cloned(),
            _ => None,
        }
        .ok_or("未找到该记录，请检查快捷键设置")?;
        self.paste_record(item, false, true, Some(target));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use global_undo::settings::DEFAULT_UNDO_HOTKEY;

    #[test]
    fn shortcut_editor_preserves_other_scopes_and_restores_only_global_defaults() {
        let mut actions: Vec<String> = [
            "summon",
            "undo",
            "open_saved",
            "open_clipboard",
            "new",
            "search_more",
            "toggle_recording",
            "group:工作",
            "item:123",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        for n in 0..3 {
            actions.extend([format!("buffer_copy:{n}"), format!("buffer_paste:{n}")]);
        }
        actions.extend((0..10).map(|n| format!("index:{n}")));
        assert_eq!(actions.len(), 25);
        for action in actions {
            let mut s = Settings::default();
            replace_keys(&mut s, &action, "", " Alt+F8 \r\n\r\nCtrl+,\nCtrl+;");
            replace_keys(&mut s, &action, "writer", "Ctrl+Q\r\n Ctrl+Space");
            replace_keys(&mut s, &action, "editor", "Ctrl+Q");
            s.normalize();
            Signals::validate_shortcuts(&s).unwrap();
            let mut s: Settings = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
            assert_eq!(keys_for(&s, &action, ""), ["Alt+F8", "Ctrl+,", "Ctrl+;"]);
            assert_eq!(keys_for(&s, &action, "writer"), ["Ctrl+Q", "Ctrl+Space"]);
            replace_keys(&mut s, &action, "writer", "");
            assert!(keys_for(&s, &action, "writer").is_empty());
            assert_eq!(keys_for(&s, &action, "editor"), ["Ctrl+Q"]);
            replace_keys(&mut s, &action, "", " ");
            s.normalize();
            Signals::validate_shortcuts(&s).unwrap();
            assert_eq!(
                binding(&s, &action),
                match action.as_str() {
                    "summon" => DEFAULT_HOTKEY,
                    "undo" => DEFAULT_UNDO_HOTKEY,
                    _ => "",
                }
            );
            assert_eq!(keys_for(&s, &action, "editor"), ["Ctrl+Q"]);
            replace_keys(&mut s, &action, "editor", "");
            assert!(s.extra_shortcuts.is_empty());
        }
    }
}
