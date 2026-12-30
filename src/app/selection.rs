use super::dialog::Form;
use super::*;
use global_undo::{
    backend::transfer::Transfer,
    platform::{buffers::BufferPayload, clipboard_image as clip},
};

pub(super) fn text_variant(text: &str, operation: &str) -> String {
    match operation {
        "special_upper" => text.to_uppercase(),
        "special_lower" => text.to_lowercase(),
        "special_join" => text.replace(['\r', '\n'], ""),
        "special_spaces" => text.split_whitespace().collect::<Vec<_>>().join(" "),
        "special_trim" => text.trim().to_owned(),
        "special_lines" => text
            .lines()
            .filter(|s| !s.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\r\n"),
        _ => text.to_owned(),
    }
}

fn join_images(
    backend: &Backend,
    items: &[Arc<Item>],
    horizontal: bool,
) -> Result<Vec<u8>, String> {
    let mut w = 0u32;
    let mut h = 0u32;
    let metas = items
        .iter()
        .map(|item| item.snapshot.image.as_ref().ok_or("拼图只能选择图片"))
        .collect::<Result<Vec<_>, _>>()?;
    for im in &metas {
        (w, h) = if horizontal {
            (w.saturating_add(im.width), h.max(im.height))
        } else {
            (w.max(im.width), h.saturating_add(im.height))
        };
    }
    if w == 0 || h == 0 || w > 16384 || h > 16384 || u64::from(w) * u64::from(h) > 32 * 1024 * 1024
    {
        return Err("合成图片过大，请减少选择的图片".into());
    }
    let mut rgba = vec![0u8; w as usize * h as usize * 4];
    let (mut x, mut y) = (0usize, 0usize);
    for im in metas {
        let png = backend.load_image(&im.sha256)?;
        let (iw, ih, bytes) = clip::decode_png_rgba(&png, w.max(h))?;
        if (iw, ih) != (im.width, im.height) {
            return Err("原图尺寸与记录不一致".into());
        }
        for (row, line) in bytes.chunks_exact(iw as usize * 4).enumerate() {
            let start = ((row + y) * w as usize + x) * 4;
            rgba[start..start + line.len()].copy_from_slice(line);
        }
        if horizontal {
            x += iw as usize;
        } else {
            y += ih as usize;
        }
    }
    clip::encode_rgba_png(w, h, &rgba)
}

impl App {
    pub(super) fn selected_ids(&self) -> Vec<String> {
        if self.view.marked.is_empty() {
            self.view
                .selected
                .iter()
                .filter(|k| self.view.items.contains_key(*k))
                .cloned()
                .collect()
        } else {
            self.view
                .order
                .iter()
                .filter(|k| self.view.marked.contains(*k))
                .cloned()
                .collect()
        }
    }
    pub(super) fn selected_version_ids(&self) -> Vec<String> {
        let mut versions = Vec::new();
        let mut seen = HashSet::new();
        for key in self.selected_ids() {
            if let Some(item) = self.view.action_target(&key) {
                if item.snapshot.id.starts_with("merged:") {
                    // A reconstructed draft has a virtual ID. Retain all its
                    // original pieces, even if a child was selected separately.
                    for m in &item.members {
                        if !m.snapshot.id.starts_with("merged:")
                            && seen.insert(m.snapshot.id.clone())
                        {
                            versions.push(m.snapshot.id.clone());
                        }
                    }
                } else if seen.insert(item.snapshot.id.clone()) {
                    versions.push(item.snapshot.id.clone());
                }
            }
        }
        versions
    }
    pub(super) fn all_selected_sticky(&self) -> bool {
        self.selected_ids().iter().all(|id| {
            self.view
                .items
                .get(id)
                .is_some_and(|i| i.snapshot.sticky_at > 0)
        })
    }
    pub(super) fn all_selected_saved(&self) -> bool {
        self.selected_ids()
            .iter()
            .all(|id| self.view.items.get(id).is_some_and(|i| i.pinned))
    }
    pub(super) fn selected_chains(&self) -> Vec<String> {
        let mut ids = HashSet::new();
        for id in self.selected_ids() {
            if let Some(item) = self.view.action_target(&id) {
                ids.insert(item.chain.to_string());
                for m in &item.members {
                    ids.insert(m.chain.to_string());
                }
            }
        }
        ids.into_iter().collect()
    }
    pub(super) fn mark(&mut self, key: &str, range: bool, extend: bool) {
        let Some(index) = self.view.order.iter().position(|k| k == key) else {
            return;
        };
        if range {
            let anchor = self
                .view
                .range_start
                .clone()
                .or_else(|| self.view.selected.clone())
                .unwrap_or_else(|| key.to_string());
            let start = self
                .view
                .order
                .iter()
                .position(|k| *k == anchor)
                .unwrap_or(index);
            self.view.range_start = Some(anchor);
            if !extend {
                self.view.marked.clear();
            }
            self.view.marked.extend(
                self.view.order[start.min(index)..=start.max(index)]
                    .iter()
                    .cloned(),
            );
        } else {
            self.view.range_start = Some(key.into());
            if !self.view.marked.insert(key.into()) {
                self.view.marked.remove(key);
            }
        }
        self.view.selected = Some(key.into());
        self.last_ticket_click = None;
        self.refresh(true);
        if let Some(&(_, y, h)) = self.view.row_positions.get(index) {
            self.reveal(y, h);
        }
    }

    pub(super) fn current_target(&self) -> ExternalTarget {
        let (active_hwnd, focus_hwnd, pid, _) = self.resolve_paste_target();
        ExternalTarget {
            active_hwnd,
            focus_hwnd,
            pid,
            ..Default::default()
        }
    }

    pub(super) fn take_selection(&mut self, action: &str) -> Result<BufferPayload, String> {
        let mut ids = self.selected_ids();
        let (reverse, sep) = {
            let s = self.backend.state.lock().unwrap();
            (s.settings.paste_reverse, s.settings.paste_separator.clone())
        };
        if reverse {
            ids.reverse();
        }
        let items: Vec<_> = ids
            .iter()
            .filter_map(|id| self.view.items.get(id).cloned())
            .collect();
        if items.is_empty() {
            return Err("请先选择记录".into());
        }
        let standard = matches!(action, "paste" | "copy" | "slot" | "special_stay");
        if action == "special_horizontal"
            || action == "special_vertical"
            || (standard && items.iter().all(|i| i.snapshot.image.is_some()))
        {
            if items.len() == 1 {
                let im = items[0].snapshot.image.as_ref().ok_or("请选择图片")?;
                return Ok(BufferPayload::Image {
                    png: self.backend.load_image(&im.sha256)?,
                    source_path: (!im.source_path.is_empty()).then(|| im.source_path.clone()),
                    formats: items[0].snapshot.formats.clone(),
                });
            }
            return Ok(BufferPayload::Image {
                png: join_images(&self.backend, &items, action == "special_horizontal")?,
                source_path: None,
                formats: None,
            });
        }
        if standard && items.len() == 1 {
            return Ok(BufferPayload::Text {
                text: item_copy_text(&items[0]),
                formats: items[0].snapshot.formats.clone(),
            });
        }
        if standard
            && items.iter().all(|i| {
                i.snapshot
                    .formats
                    .as_ref()
                    .is_some_and(|f| !f.files.is_empty())
            })
        {
            let files: Vec<_> = items
                .iter()
                .flat_map(|i| {
                    i.snapshot
                        .formats
                        .iter()
                        .flat_map(|f| f.files.iter().cloned())
                })
                .collect();
            return Ok(BufferPayload::Text {
                text: files.join("\r\n"),
                formats: Some(Arc::new(core::ClipFormats {
                    files,
                    ..Default::default()
                })),
            });
        }
        if standard
            && items.iter().any(|i| {
                i.snapshot.image.is_some()
                    || i.snapshot
                        .formats
                        .as_ref()
                        .is_some_and(|f| !f.files.is_empty())
            })
        {
            return Err("请选择同类内容，混合选择时可用纯文本粘贴".into());
        }
        let text = items
            .iter()
            .map(|item| {
                if let Some(im) = &item.snapshot.image {
                    if !im.source_path.is_empty() {
                        return im.source_path.clone();
                    }
                }
                item_copy_text(item)
            })
            .collect::<Vec<_>>()
            .join(&sep);
        let text = text_variant(&text, action);
        if text.is_empty() {
            return Err("选中内容没有可用的纯文本".into());
        }
        Ok(BufferPayload::Text {
            text,
            formats: None,
        })
    }

    pub(super) fn transfer_to_target(&mut self, task: Transfer, hide: bool) {
        let close = hide && !self.state.pinned && self.view.shown;
        let lock_after = close && {
            let s = self.backend.state.lock().unwrap();
            s.vault_configured && !s.locked && s.settings.auto_lock_minutes == 0
        };
        if close {
            self.hide_with_lock(!lock_after);
        }
        if lock_after {
            self.scrub_sensitive_ui(true);
        }
        self.backend.command(Command::Transfer { task, lock_after });
    }

    pub(super) fn batch(&mut self, action: &str) -> Result<(), String> {
        if self.state.locked || self.state.locking {
            return Err("请先解锁票夹".into());
        }
        let payload = self.take_selection(action)?;
        let copy = action == "copy";
        let ids = self.selected_ids();
        let chains = ids
            .iter()
            .filter_map(|k| self.view.items.get(k))
            .map(|item| item.chain.to_string())
            .collect::<HashSet<_>>();
        let target = (!copy).then(|| self.current_target());
        if self.demo {
            if !self.headless_no_clipboard {
                match &payload {
                    BufferPayload::Text { text, formats } => {
                        clip::copy_clip_formats(
                            text,
                            formats.as_deref().unwrap_or(&Default::default()),
                        )?;
                    }
                    BufferPayload::Image {
                        png,
                        source_path,
                        formats,
                    } => {
                        clip::copy_image_formats(
                            png,
                            source_path.as_deref(),
                            formats.as_deref().unwrap_or(&Default::default()),
                            false,
                        )?;
                    }
                }
            }
            #[cfg(test)]
            {
                if let BufferPayload::Text { text, .. } = payload {
                    self.last_paste = Some(PasteAction {
                        key: ids[0].clone(),
                        chain_id: String::new(),
                        text,
                        image_sha256: None,
                        source_path: None,
                        plain_text_only: !matches!(action, "paste" | "special_stay"),
                        bump_order: action != "special_stay",
                    });
                    self.paste_count += 1;
                }
            }
        } else {
            self.transfer_to_target(
                Transfer::Batch {
                    payload,
                    target,
                    chains: chains.into_iter().collect(),
                    bump_order: action != "special_stay" && self.state.top_tab != "saved",
                },
                !copy,
            );
        }
        self.view.marked.clear();
        self.view.range_start = None;
        self.refresh(true);
        Ok(())
    }

    pub(super) fn delete_marked(&mut self) -> Result<(), String> {
        let chains = self.selected_chains();
        if chains.is_empty() {
            return Ok(());
        }
        let mut f = Form::new("删除选中记录", "删除");
        f.cancel_first();
        f.note(
            &format!(
                "将删除所选票据涉及的 {} 组记录，包含折叠的原文和收藏。此操作无法撤销。",
                chains.len()
            ),
            3,
        );
        if f.show(self)? {
            self.backend
                .command(Command::DeleteChains { chain_ids: chains });
            self.view.selected = None;
            self.reset_and_refresh();
        }
        Ok(())
    }

    pub(super) fn selection_key(
        &mut self,
        vk: u32,
        ctrl: bool,
        shift: bool,
        alt: bool,
        from_edit: bool,
    ) -> bool {
        if alt || from_edit {
            return false;
        }
        if ctrl && vk == 0x41 {
            self.flush_pending_search();
            self.view.marked = self.view.order.iter().cloned().collect();
            self.refresh(true);
            return true;
        }
        if ctrl && vk == 0x20 {
            if let Some(key) = self.view.selected.clone() {
                self.mark(&key, false, true);
            }
            return true;
        }
        if shift && matches!(vk, 0x26 | 0x28) {
            let index = self.view.selected_index.unwrap_or(0);
            let next = if vk == 0x26 {
                index.saturating_sub(1)
            } else {
                index + 1
            };
            if let Some(key) = self.view.order.get(next).cloned() {
                self.mark(&key, true, ctrl);
            }
            return true;
        }
        if self.view.marked.is_empty() {
            return false;
        }
        let result = match vk {
            0x0d => self.batch(if shift { "plain" } else { "paste" }),
            0x43 if ctrl => self.batch("copy"),
            0x2e => self.delete_marked(),
            0x1b => {
                self.view.marked.clear();
                self.view.range_start = None;
                self.refresh(true);
                Ok(())
            }
            _ => return false,
        };
        if let Err(e) = result {
            self.action_error(&e);
        }
        true
    }
}
