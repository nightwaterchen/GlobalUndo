use crate::{
    core::process_key,
    settings::{Settings, DEFAULT_HOTKEY, DEFAULT_UNDO_HOTKEY},
};
use std::collections::BTreeMap;
use windows::Win32::UI::Input::KeyboardAndMouse::HOT_KEY_MODIFIERS;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Hotkey {
    pub key: u32,
    pub mods: u32,
}

impl Hotkey {
    pub fn parse(s: &str) -> Option<Self> {
        let mut hotkey = Self { key: 0, mods: 0 };
        for token in s.split('+').map(|s| s.trim().to_ascii_uppercase()) {
            let modifier = match token.as_str() {
                "CTRL" | "CONTROL" => 2,
                "SHIFT" => 1,
                "ALT" => 4,
                "WIN" | "WINDOWS" => 8,
                _ => 0,
            };
            if modifier != 0 {
                if hotkey.mods & modifier != 0 {
                    return None;
                }
                hotkey.mods |= modifier;
                continue;
            }
            if hotkey.key != 0 {
                return None;
            }
            hotkey.key = match token.as_str() {
                "SPACE" => 0x20,
                "TAB" => 0x09,
                "ENTER" | "RETURN" => 0x0d,
                "ESC" | "ESCAPE" => 0x1b,
                "BACKSPACE" => 0x08,
                "DELETE" | "DEL" => 0x2e,
                "INSERT" | "INS" => 0x2d,
                "HOME" => 0x24,
                "END" => 0x23,
                "PAGEUP" | "PGUP" => 0x21,
                "PAGEDOWN" | "PGDN" => 0x22,
                "LEFT" => 0x25,
                "UP" => 0x26,
                "RIGHT" => 0x27,
                "DOWN" => 0x28,
                ";" | "SEMICOLON" => 0xba,
                "=" | "PLUS" | "EQUAL" => 0xbb,
                "," | "COMMA" => 0xbc,
                "-" | "MINUS" => 0xbd,
                "." | "PERIOD" => 0xbe,
                "/" | "SLASH" => 0xbf,
                "·" | "`" | "BACKQUOTE" | "GRAVE" => 0xc0,
                "[" | "LBRACKET" => 0xdb,
                "\\" | "BACKSLASH" => 0xdc,
                "]" | "RBRACKET" => 0xdd,
                "'" | "QUOTE" => 0xde,
                _ if token.len() == 1 && token.as_bytes()[0].is_ascii_alphanumeric() => {
                    token.as_bytes()[0] as u32
                }
                _ if token.starts_with('F') => {
                    0x6f + token[1..]
                        .parse::<u32>()
                        .ok()
                        .filter(|n| (1..=24).contains(n))?
                }
                _ if token.starts_with("NUMPAD") => {
                    0x60 + token[6..].parse::<u32>().ok().filter(|n| *n <= 9)?
                }
                _ => return None,
            };
        }
        (hotkey.key != 0).then_some(hotkey)
    }

    pub(super) fn system(self) -> HOT_KEY_MODIFIERS {
        HOT_KEY_MODIFIERS(
            ((self.mods & 4) >> 2)
                | (self.mods & 2)
                | ((self.mods & 1) << 2)
                | (self.mods & 8)
                | 0x4000,
        )
    }

    pub fn recorded(self) -> Result<String, &'static str> {
        if self.key == 0x7b {
            return Err("F12 由 Windows 调试器保留，请换一个键。");
        }
        if self.mods == 0 && !(0x70..=0x87).contains(&self.key) {
            return Err("请加上 Ctrl、Alt、Shift 或 Win，也可单按功能键。");
        }
        let label = self.describe();
        if Self::parse(&label) != Some(self) {
            return Err("暂不支持这个键，请换一组。");
        }
        Ok(label)
    }

    fn describe(self) -> String {
        let mut tokens = Vec::new();
        for (bit, name) in [(2, "Ctrl"), (4, "Alt"), (1, "Shift"), (8, "Win")] {
            if self.mods & bit != 0 {
                tokens.push(name.to_owned());
            }
        }
        let key = match self.key {
            0x30..=0x39 | 0x41..=0x5a => char::from_u32(self.key).unwrap().to_string(),
            0x60..=0x69 => format!("Numpad{}", self.key - 0x60),
            0x70..=0x87 => format!("F{}", self.key - 0x6f),
            0x08 => "Backspace".into(),
            0x09 => "Tab".into(),
            0x0d => "Enter".into(),
            0x1b => "Esc".into(),
            0x20 => "Space".into(),
            0x21..=0x28 => [
                "PageUp", "PageDown", "End", "Home", "Left", "Up", "Right", "Down",
            ][(self.key - 0x21) as usize]
                .into(),
            0x2d => "Insert".into(),
            0x2e => "Delete".into(),
            0xba..=0xbf => [";", "=", ",", "-", ".", "/"][(self.key - 0xba) as usize].into(),
            0xc0 => "·".into(),
            0xdb..=0xde => ["[", "\\", "]", "'"][(self.key - 0xdb) as usize].into(),
            _ => format!("VK {:02X}", self.key),
        };
        tokens.push(key);
        tokens.join("+")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Summon,
    Undo,
    Shortcut(String),
}

/// Shared by the picker and registration errors so both name the same action.
pub fn standard_shortcuts() -> Vec<(String, String)> {
    let mut actions: Vec<(String, String)> = [
        ("summon", "唤出票夹"),
        ("undo", "撤回输入"),
        ("open_clipboard", "打开剪贴板记录"),
        ("open_saved", "打开收藏"),
        ("new", "新建记录"),
        ("search_more", "高级搜索"),
        ("toggle_recording", "暂停或继续记录"),
    ]
    .into_iter()
    .map(|(a, b)| (a.into(), b.into()))
    .collect();
    for i in 0..3 {
        actions.push((
            format!("buffer_copy:{i}"),
            format!("复制选区到独立剪贴板 {}", i + 1),
        ));
        actions.push((
            format!("buffer_paste:{i}"),
            format!("粘贴独立剪贴板 {}", i + 1),
        ));
    }
    for i in 0..10 {
        actions.push((format!("index:{i}"), format!("粘贴剪贴板第 {} 条", i + 1)));
    }
    actions
}

impl Action {
    pub fn from_name(name: &str) -> Self {
        match name {
            "summon" => Self::Summon,
            "undo" => Self::Undo,
            _ => Self::Shortcut(name.into()),
        }
    }

    fn label(&self) -> String {
        match self {
            Self::Summon => "唤出票夹".into(),
            Self::Undo => "撤回输入".into(),
            Self::Shortcut(action) if action.starts_with("item:") => "单条记录".into(),
            Self::Shortcut(action) if action.starts_with("group:") => {
                format!("分类 · {}", &action[6..])
            }
            Self::Shortcut(action) => standard_shortcuts()
                .into_iter()
                .find(|(id, _)| id == action)
                .map_or_else(|| action.clone(), |(_, label)| label),
        }
    }
}

pub(super) fn parse_global(raw: &str, action: &Action) -> Result<Hotkey, String> {
    let raw = match action {
        Action::Summon if raw.trim().is_empty() => DEFAULT_HOTKEY,
        Action::Undo if raw.trim().is_empty() => DEFAULT_UNDO_HOTKEY,
        _ => raw,
    };
    let key =
        Hotkey::parse(raw).ok_or_else(|| format!("{}的快捷键无效（{}）", action.label(), raw))?;
    if key.key == 0x7b {
        return Err(format!(
            "{}的 F12 快捷键由 Windows 调试器保留",
            action.label()
        ));
    }
    if key.mods == 0 && !(0x70..=0x87).contains(&key.key) {
        return Err(format!(
            "{}的快捷键必须有修饰键，或使用 F1 至 F24",
            action.label()
        ));
    }
    Ok(key)
}

type AppBindings = BTreeMap<Hotkey, BTreeMap<String, Action>>;

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub(super) struct Desired {
    pub bindings: BTreeMap<Hotkey, Action>,
    apps: AppBindings,
}

impl Desired {
    pub fn from_settings(settings: &Settings) -> Result<Self, String> {
        let mut desired =
            Self::parse(&settings.hotkey, &settings.undo_hotkey, &settings.shortcuts)?;
        // Global chords overlap every process. Collect them before checking local ones.
        for (name, bindings) in &settings.extra_shortcuts {
            if name.trim().is_empty() {
                return Err("快捷键缺少操作名称".into());
            }
            let action = Action::from_name(name);
            for binding in bindings.iter().filter(|b| b.process.is_empty()) {
                if binding.key.trim().is_empty() {
                    return Err("附加快捷键不能为空".into());
                }
                desired.insert(parse_global(&binding.key, &action)?, action.clone())?;
            }
        }
        for (name, bindings) in &settings.extra_shortcuts {
            let action = Action::from_name(name);
            for binding in bindings.iter().filter(|b| !b.process.is_empty()) {
                let process = process_key(binding.process.trim());
                if process.is_empty() || binding.key.trim().is_empty() {
                    return Err("请填写软件进程名和快捷键".into());
                }
                let key = parse_global(&binding.key, &action)?;
                if let Some(global) = desired.bindings.get(&key) {
                    return Err(format!(
                        "{} 与全局快捷键重复（{}）",
                        key.describe(),
                        global.label()
                    ));
                }
                let apps = desired.apps.entry(key).or_default();
                if let Some(other) = apps.insert(process.clone(), action.clone()) {
                    return Err(format!(
                        "{process}.exe 中的 {} 重复（{} 与 {}）",
                        key.describe(),
                        other.label(),
                        action.label()
                    ));
                }
            }
        }
        Ok(desired)
    }

    pub fn insert(&mut self, key: Hotkey, action: Action) -> Result<(), String> {
        if let Some(existing) = self.bindings.get(&key) {
            return Err(format!(
                "快捷键 {} 重复（{} 与 {}）",
                key.describe(),
                existing.label(),
                action.label()
            ));
        }
        self.bindings.insert(key, action);
        Ok(())
    }

    pub fn parse(
        hotkey: &str,
        undo: &str,
        shortcuts: &BTreeMap<String, String>,
    ) -> Result<Self, String> {
        let mut desired = Self::default();
        desired.insert(parse_global(hotkey, &Action::Summon)?, Action::Summon)?;
        desired.insert(parse_global(undo, &Action::Undo)?, Action::Undo)?;
        for (action, raw) in shortcuts {
            if raw.trim().is_empty() {
                continue;
            }
            if action.trim().is_empty() || matches!(action.as_str(), "summon" | "undo") {
                return Err("自定义快捷键缺少有效的操作标识".into());
            }
            let action = Action::Shortcut(action.clone());
            desired.insert(parse_global(raw, &action)?, action)?;
        }
        Ok(desired)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Registered {
    id: i32,
    // None only if Windows failed to release a tentative registration during rollback.
    action: Option<Action>,
}

#[derive(Debug)]
pub(super) struct Registry {
    registered: BTreeMap<Hotkey, Registered>,
    apps: AppBindings,
    next_id: i32,
}

impl Registry {
    pub fn new() -> Self {
        Self {
            registered: BTreeMap::new(),
            apps: AppBindings::new(),
            next_id: 0x4755,
        }
    }

    pub fn registered(&self, key: Hotkey) -> bool {
        self.registered.contains_key(&key)
    }

    pub fn candidate_vk(&self, key: u32) -> bool {
        let range = Hotkey { key, mods: 0 }..=Hotkey { key, mods: 15 };
        self.registered.range(range.clone()).next().is_some()
            || self.apps.range(range).next().is_some()
    }

    pub fn active(&self, key: Hotkey, action: &Action) -> bool {
        self.registered.get(&key).and_then(|e| e.action.as_ref()) == Some(action)
    }

    pub fn apps_for(&self, key: Hotkey) -> Option<&BTreeMap<String, Action>> {
        self.apps.get(&key)
    }

    pub fn action(&self, id: usize) -> Option<&Action> {
        self.registered
            .values()
            .find(|entry| entry.id as usize == id)?
            .action
            .as_ref()
    }

    pub fn active_key(&self, action: &Action) -> Option<Hotkey> {
        self.registered
            .iter()
            .find(|(_, entry)| entry.action.as_ref() == Some(action))
            .map(|(key, _)| *key)
    }

    pub fn ids(&self) -> impl Iterator<Item = i32> + '_ {
        self.registered.values().map(|entry| entry.id)
    }

    /// Register every new chord before releasing old ones. This allows action swaps
    /// and leaves existing bindings untouched when a new chord conflicts externally.
    pub fn replace(
        &mut self,
        desired: &Desired,
        saved: &Desired,
        mut register: impl FnMut(i32, Hotkey) -> Result<(), String>,
        mut unregister: impl FnMut(i32) -> Result<(), String>,
        mut notice: impl FnMut(String),
    ) -> Result<(), String> {
        let mut added = BTreeMap::new();
        for (key, action) in &desired.bindings {
            if self.registered.contains_key(key) {
                continue;
            }
            if self.next_id > 0xbfff {
                return self.rollback_additions(
                    added,
                    &mut unregister,
                    "快捷键编号已用尽，请重启程序".into(),
                );
            }
            let id = self.next_id;
            self.next_id += 1;
            if let Err(error) = register(id, *key) {
                let reason = format!(
                    "{}的快捷键 {} 注册失败（可能已被其他程序占用，{}）",
                    action.label(),
                    key.describe(),
                    error
                );
                // An already unavailable saved chord must not block unrelated bindings.
                // Retry it on every update, but never give up a working key on failure.
                if saved.bindings.get(key) == Some(action) {
                    notice(reason);
                    continue;
                }
                return self.rollback_additions(added, &mut unregister, reason);
            }
            added.insert(
                *key,
                Registered {
                    id,
                    action: Some(action.clone()),
                },
            );
        }

        let obsolete: Vec<_> = self
            .registered
            .keys()
            .filter(|key| !desired.bindings.contains_key(key))
            .copied()
            .collect();
        let mut removed = BTreeMap::<Hotkey, Registered>::new();
        for key in obsolete {
            let entry = &self.registered[&key];
            if let Err(error) = unregister(entry.id) {
                let mut restore_failed = false;
                for (key, old) in removed {
                    if register(old.id, key).is_ok() {
                        self.registered.insert(key, old);
                    } else {
                        restore_failed = true;
                    }
                }
                let mut reason = format!("旧快捷键 {} 注销失败（{}）", key.describe(), error);
                if restore_failed {
                    reason.push_str("，部分旧快捷键无法重新注册，请重启程序");
                }
                return self.rollback_additions(added, &mut unregister, reason);
            }
            removed.insert(key, self.registered.remove(&key).unwrap());
        }
        self.registered.extend(added);
        for (key, entry) in &mut self.registered {
            entry.action = Some(desired.bindings[key].clone());
        }
        self.apps.clone_from(&desired.apps);
        Ok(())
    }

    fn rollback_additions(
        &mut self,
        added: BTreeMap<Hotkey, Registered>,
        unregister: &mut impl FnMut(i32) -> Result<(), String>,
        mut reason: String,
    ) -> Result<(), String> {
        let mut cleanup_failed = false;
        for (key, mut entry) in added {
            if unregister(entry.id).is_err() {
                cleanup_failed = true;
                entry.action = None;
                self.registered.insert(key, entry);
            }
        }
        if cleanup_failed {
            reason.push_str("，部分新快捷键无法释放，请重启程序");
        }
        Err(reason)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, collections::BTreeSet};

    fn chord(raw: &str) -> Hotkey {
        Hotkey::parse(raw).unwrap()
    }
    fn extras(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(action, raw)| (action.to_string(), raw.to_string()))
            .collect()
    }

    #[derive(Default)]
    struct FakeOs {
        active: BTreeMap<Hotkey, i32>,
        occupied: BTreeSet<Hotkey>,
        refuse_release: BTreeSet<i32>,
        registrations: usize,
        releases: usize,
    }

    fn apply(
        registry: &mut Registry,
        desired: &Desired,
        os: &RefCell<FakeOs>,
    ) -> Result<(), String> {
        apply_saved(
            registry,
            desired,
            &Desired::default(),
            os,
            |_| unreachable!(),
        )
    }

    fn apply_saved(
        registry: &mut Registry,
        desired: &Desired,
        saved: &Desired,
        os: &RefCell<FakeOs>,
        notice: impl FnMut(String),
    ) -> Result<(), String> {
        registry.replace(
            desired,
            saved,
            |id, key| {
                let mut os = os.borrow_mut();
                os.registrations += 1;
                if os.active.contains_key(&key) || os.occupied.contains(&key) {
                    return Err("合成冲突".into());
                }
                os.active.insert(key, id);
                Ok(())
            },
            |id| {
                let mut os = os.borrow_mut();
                os.releases += 1;
                if os.refuse_release.contains(&id) {
                    return Err("合成注销失败".into());
                }
                let key = os
                    .active
                    .iter()
                    .find(|(_, registered)| **registered == id)
                    .map(|(key, _)| *key)
                    .ok_or("合成编号未注册")?;
                os.active.remove(&key);
                Ok(())
            },
            notice,
        )
    }

    #[test]
    fn recorded_chords_round_trip_through_settings() {
        for key in 1..=255 {
            let chord = Hotkey { key, mods: 15 };
            if let Ok(text) = chord.recorded() {
                assert_eq!(Hotkey::parse(&text), Some(chord));
            }
        }
        for text in [
            "Alt+·",
            "Ctrl+Q",
            "Ctrl+Shift+Enter",
            "Alt+Delete",
            "Win+Right",
            "Ctrl+;",
            "Alt+=",
            "Ctrl+]",
            "Ctrl+\\",
            "Shift+F24",
            "F5",
            "Ctrl+Numpad3",
        ] {
            assert_eq!(Hotkey::parse(text).unwrap().recorded().unwrap(), text);
        }
        for key in [0x41, 0x7b, 0x11, 0xe7] {
            assert!(Hotkey { key, mods: 0 }.recorded().is_err());
        }
    }

    #[test]
    fn shortcut_conflicts_show_the_same_names_as_the_picker() {
        let mut s = Settings::default();
        s.shortcuts.insert("open_saved".into(), "Ctrl+Q".into());
        s.shortcuts.insert("index:2".into(), "Ctrl+Q".into());
        let error = Desired::from_settings(&s).unwrap_err();
        assert!(
            error.contains("打开收藏") && error.contains("粘贴剪贴板第 3 条"),
            "{error}"
        );
    }

    #[test]
    fn shortcut_scopes_reject_conflicts_and_rollback_as_one_update() {
        use crate::settings::ShortcutBinding;
        let bind = |p: &str, k: &str| ShortcutBinding {
            process: p.into(),
            key: k.into(),
        };
        let mut s = Settings::default();
        s.extra_shortcuts
            .insert("open_saved".into(), vec![bind("Note.exe", "Ctrl+Q")]);
        let saved = Desired::from_settings(&s).unwrap();
        for bad in [
            bind("", "Control+Q"),
            bind("NOTE", "Control+Q"),
            bind("other", "Alt+Grave"),
            bind("note", "Q"),
            bind("note", "Alt+F12"),
            bind("", "Alt+`"),
        ] {
            s.extra_shortcuts.insert("summon".into(), vec![bad]);
            assert!(Desired::from_settings(&s).is_err());
        }
        let os = RefCell::new(FakeOs::default());
        let mut registry = Registry::new();
        apply(&mut registry, &saved, &os).unwrap();
        let old = os.borrow().active.clone();
        s.extra_shortcuts.clear();
        s.extra_shortcuts.insert(
            "summon".into(),
            vec![
                bind("", "Alt+F8"),
                bind("", "Alt+F9"),
                bind("other", "Ctrl+Q"),
            ],
        );
        let new = Desired::from_settings(&s).unwrap();
        os.borrow_mut().occupied.insert(chord("Alt+F9"));
        assert!(apply_saved(&mut registry, &new, &saved, &os, |_| unreachable!()).is_err());
        assert_eq!(os.borrow().active, old);
        assert_eq!(registry.apps, saved.apps);
        // An unavailable second key from disk must not block the primary, other keys or edits.
        let mut notices = Vec::new();
        apply_saved(&mut registry, &new, &new, &os, |msg| notices.push(msg)).unwrap();
        assert_eq!(notices.len(), 1);
        assert!(registry.active(chord("Alt+·"), &Action::Summon));
        assert!(registry.active(chord("Alt+F8"), &Action::Summon));
        assert!(!registry.active(chord("Alt+F9"), &Action::Summon));
        assert_eq!(registry.apps, new.apps);
        os.borrow_mut().occupied.clear();
        apply_saved(&mut registry, &new, &new, &os, |_| unreachable!()).unwrap();
        assert!(registry.active(chord("Alt+F9"), &Action::Summon));
        apply(&mut registry, &Desired::default(), &os).unwrap();
        assert!(!registry.candidate_vk(b'Q' as u32));
        assert!(os.borrow().active.is_empty());
    }

    #[test]
    fn parser_accepts_f_letter_and_named_keys_rejects_duplicates_and_unsafe_bare_keys() {
        assert_eq!(
            chord("Ctrl+F"),
            Hotkey {
                key: b'F' as u32,
                mods: 2
            }
        );
        assert_eq!(chord("F2").key, 0x71);
        assert_eq!(chord("Ctrl+Space").key, 0x20);
        assert_eq!(chord("Ctrl+Numpad2").key, 0x62);
        assert_eq!(chord("Ctrl+`").key, 0xc0);
        assert_eq!(chord("Ctrl+/").key, 0xbf);
        assert_eq!(chord("Win+Shift+Alt+Ctrl+X").system().0, 0x400f);
        for invalid in [
            "",
            "Ctrl",
            "Ctrl+",
            "+F",
            "Ctrl+A+B",
            "Ctrl+Control+A",
            "Alt+F25",
            "Ctrl+??",
        ] {
            assert!(Hotkey::parse(invalid).is_none(), "{invalid}");
        }
        assert!(Desired::parse("A", "", &BTreeMap::new()).is_err());
        assert!(Desired::parse("Ctrl+F12", "", &BTreeMap::new()).is_err());
        assert!(Desired::parse("Ctrl+F", "Control+F", &BTreeMap::new())
            .unwrap_err()
            .contains("重复"));
        assert!(Desired::parse("", "", &extras(&[("item:1", "alt+`")]))
            .unwrap_err()
            .contains("重复"));
        let default = Desired::parse("  ", "", &BTreeMap::new()).unwrap();
        assert_eq!(
            default.bindings,
            BTreeMap::from([
                (chord("Alt+·"), Action::Summon),
                (chord("Ctrl+Alt+Z"), Action::Undo)
            ])
        );
    }

    #[test]
    fn default_summon_uses_alt_and_the_key_left_of_one() {
        let default = parse_global("", &Action::Summon).unwrap();
        assert_eq!(default.key, 0xc0);
        assert_eq!(default.system().0, 0x4001);
        assert_eq!(default.describe(), "Alt+·");
        for alias in ["Alt+·", "alt+`", "Alt + Grave", "ALT+BACKQUOTE"] {
            assert_eq!(chord(alias), default);
        }
        assert_ne!(chord("Alt+."), default);
        assert_ne!(chord("Ctrl+`"), default);
    }

    #[test]
    fn duplicate_updates_and_action_swaps_reuse_registrations() {
        let os = RefCell::new(FakeOs::default());
        let mut registry = Registry::new();
        let desired =
            Desired::parse("Ctrl+F", "Ctrl+Alt+Z", &extras(&[("item:a", "Ctrl+1")])).unwrap();
        apply(&mut registry, &desired, &os).unwrap();
        let active = os.borrow().active.clone();
        assert_eq!(os.borrow().registrations, 3);
        assert!(registry.candidate_vk(b'1' as u32));
        assert!(registry.registered(chord("Ctrl+1")));
        assert!(!registry.registered(chord("Ctrl+Shift+1")));
        apply(&mut registry, &desired, &os).unwrap();
        let swapped = Desired::parse(
            "Ctrl+Alt+Z",
            "Ctrl+F",
            &extras(&[("group:category", "Ctrl+1")]),
        )
        .unwrap();
        apply(&mut registry, &swapped, &os).unwrap();
        assert_eq!(os.borrow().active, active);
        assert_eq!(os.borrow().registrations, 3);
        assert_eq!(os.borrow().releases, 0);
        assert_eq!(
            registry.action(active[&chord("Ctrl+F")] as usize),
            Some(&Action::Undo)
        );
        assert_eq!(
            registry.action(active[&chord("Ctrl+1")] as usize),
            Some(&Action::Shortcut("group:category".into()))
        );

        let reset = Desired::parse("", "Ctrl+F", &BTreeMap::new()).unwrap();
        apply(&mut registry, &reset, &os).unwrap();
        assert_eq!(registry.active_key(&Action::Summon), Some(chord("Alt+·")));
        assert_eq!(os.borrow().active.len(), 2);
        assert_eq!(
            os.borrow().active[&chord("Ctrl+F")],
            active[&chord("Ctrl+F")]
        );
        assert_eq!(
            registry.action(os.borrow().active[&chord("Alt+·")] as usize),
            Some(&Action::Summon)
        );
    }

    #[test]
    fn unavailable_saved_key_does_not_block_another_binding_and_is_retried() {
        let os = RefCell::new(FakeOs::default());
        let mut registry = Registry::new();
        let taken = chord("Ctrl+Alt+Z");
        os.borrow_mut().occupied.insert(taken);
        let extras = extras(&[("new", "Ctrl+Alt+1")]);
        let saved = Desired::parse("", "", &extras).unwrap();
        let mut notices = Vec::new();
        apply_saved(&mut registry, &saved, &saved, &os, |s| notices.push(s)).unwrap();
        assert_eq!(notices.len(), 1);
        assert!(notices[0].contains("Ctrl+Alt+Z"));
        assert!(!registry.registered(taken));
        assert!(registry.registered(chord("Ctrl+Alt+1")));
        let change = Desired::parse("Alt+F8", "", &extras).unwrap();
        apply_saved(&mut registry, &change, &saved, &os, |s| notices.push(s)).unwrap();
        assert_eq!(registry.active_key(&Action::Summon), Some(chord("Alt+F8")));
        assert!(!registry.registered(chord("Alt+·")));
        assert!(!registry.registered(taken));
        os.borrow_mut().occupied.clear();
        apply_saved(&mut registry, &change, &change, &os, |_| unreachable!()).unwrap();
        assert_eq!(registry.active_key(&Action::Undo), Some(taken));
    }

    #[test]
    fn occupied_default_summon_never_bypasses_registration_or_replaces_custom_key() {
        let os = RefCell::new(FakeOs::default());
        let mut registry = Registry::new();
        let initial = Desired::parse("Alt+F8", "", &BTreeMap::new()).unwrap();
        apply(&mut registry, &initial, &os).unwrap();
        let occupied = chord("Alt+`");
        os.borrow_mut().occupied.insert(occupied);
        let reset = Desired::parse("", "", &BTreeMap::new()).unwrap();
        let error = apply(&mut registry, &reset, &os).unwrap_err();
        assert!(error.contains("唤出票夹") && error.contains("Alt+·"));
        assert!(!registry.registered(occupied));
        assert_eq!(registry.active_key(&Action::Summon), Some(chord("Alt+F8")));
        assert_eq!(
            registry.active_key(&Action::Undo),
            Some(chord("Ctrl+Alt+Z"))
        );
    }

    #[test]
    fn external_conflict_releases_tentative_chords_and_preserves_previous_mapping() {
        let os = RefCell::new(FakeOs::default());
        let mut registry = Registry::new();
        let before = Desired::parse("Ctrl+F", "Ctrl+Alt+Z", &BTreeMap::new()).unwrap();
        apply(&mut registry, &before, &os).unwrap();
        let registered = os.borrow().active.clone();
        os.borrow_mut().occupied.insert(chord("Ctrl+Y"));
        let change =
            Desired::parse("Ctrl+G", "Ctrl+Alt+Z", &extras(&[("item:b", "Ctrl+Y")])).unwrap();
        let error = apply(&mut registry, &change, &os).unwrap_err();
        assert!(error.contains("Ctrl+Y"));
        assert_eq!(os.borrow().active, registered);
        assert_eq!(registry.active_key(&Action::Summon), Some(chord("Ctrl+F")));
        assert_eq!(
            registry.active_key(&Action::Undo),
            Some(chord("Ctrl+Alt+Z"))
        );
        assert!(!registry.registered(chord("Ctrl+G")));
    }

    #[test]
    fn unsuccessful_old_release_restores_already_removed_bindings() {
        let os = RefCell::new(FakeOs::default());
        let mut registry = Registry::new();
        let initial = Desired::parse("Ctrl+F", "Ctrl+G", &BTreeMap::new()).unwrap();
        apply(&mut registry, &initial, &os).unwrap();
        let previous = os.borrow().active.clone();
        os.borrow_mut()
            .refuse_release
            .insert(previous[&chord("Ctrl+G")]);
        let replacement = Desired::parse("Ctrl+N", "Ctrl+L", &BTreeMap::new()).unwrap();
        assert!(apply(&mut registry, &replacement, &os)
            .unwrap_err()
            .contains("注销失败"));
        assert_eq!(os.borrow().active, previous);
        assert_eq!(registry.active_key(&Action::Summon), Some(chord("Ctrl+F")));
        assert_eq!(registry.active_key(&Action::Undo), Some(chord("Ctrl+G")));
    }
}
