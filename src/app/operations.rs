use super::{dialog::Form, *};
use global_undo::backend::transfer::Transfer;
use similar::{ChangeTag, TextDiff};

fn action(key: &str, label: &str) -> MenuItemRow {
    menu_row(key, label, "", false, false, false, false, false)
}

impl App {
    pub(super) fn operation_rows(&self, kind: &SubmenuKind) -> (&'static str, Vec<MenuItemRow>) {
        match kind {
            SubmenuKind::Data => {
                let days = self.backend.state.lock().unwrap().settings.backup_days;
                (
                    "数据管理",
                    vec![
                        action("data_backup", "立即备份…"),
                        action("data_restore", "从备份恢复…"),
                        menu_row(
                            "data_schedule",
                            "自动备份…",
                            match days {
                                1 => "每天",
                                7 => "每周",
                                _ => "关闭",
                            },
                            false,
                            false,
                            false,
                            false,
                            false,
                        ),
                        action("data_folder", "打开自动备份目录"),
                        action("data_before", "打开恢复前备份目录"),
                        menu_sep(),
                        action("data_import", "导入明文记录…"),
                        action("data_export", "导出明文记录…"),
                        menu_sep(),
                        action("data_check", "检查完整性与占用…"),
                        action("data_compact", "整理数据库…"),
                        action("data_location", "迁移数据库…"),
                        action("data_diag", "导出诊断…"),
                    ],
                )
            }
            SubmenuKind::Tools => (
                "票夹工具与设置",
                vec![
                    menu_row(
                        "new",
                        "新建记录…",
                        "Ctrl+N",
                        false,
                        false,
                        false,
                        false,
                        false,
                    ),
                    menu_row(
                        "search_more",
                        "高级搜索…",
                        "Ctrl+Shift+F",
                        false,
                        false,
                        false,
                        false,
                        false,
                    ),
                    action("paste_settings", "多项粘贴设置…"),
                    action("appearance", "外观与预览…"),
                    menu_sep(),
                    action("slot_paste:0", "粘贴独立剪贴板 1"),
                    action("slot_paste:1", "粘贴独立剪贴板 2"),
                    action("slot_paste:2", "粘贴独立剪贴板 3"),
                    action("slot_clear", "清空独立剪贴板…"),
                ],
            ),
            SubmenuKind::PasteOptions => {
                let selected = self.selected_ids();
                let images = selected
                    .iter()
                    .filter(|id| self.view.items[*id].snapshot.image.is_some())
                    .count();
                let mut items = vec![
                    action("special_join", "去除换行"),
                    action("special_lines", "删除空行"),
                    action("special_trim", "去除首尾空白"),
                    action("special_spaces", "合并连续空白"),
                    action("special_upper", "转为大写"),
                    action("special_lower", "转为小写"),
                    menu_sep(),
                    action("special_horizontal", "图片横向拼接"),
                    action("special_vertical", "图片纵向拼接"),
                    action("special_stay", "粘贴并保持顺序"),
                ];
                for row in &mut items {
                    row.disabled = match row.key.as_str() {
                        "special_horizontal" | "special_vertical" => {
                            images < 2 || images != selected.len()
                        }
                        "special_stay" => images > 0 && images != selected.len(),
                        _ => images > 0,
                    };
                }
                ("特殊粘贴", items)
            }
            _ => {
                let ids = self.selected_ids();
                let n = ids.len();
                let text = ids.iter().all(|id| {
                    self.view.items[id].snapshot.image.is_none()
                        && !self.view.items[id].snapshot.text.is_empty()
                });
                let mut items = vec![
                    action("item_key", "设置快捷键…"),
                    action("data_selected", "导出所选记录…"),
                    action("compare", "比较两条文字…"),
                    action("qr", "显示二维码…"),
                    menu_sep(),
                    action("slot:0", "存入独立剪贴板 1"),
                    action("slot:1", "存入独立剪贴板 2"),
                    action("slot:2", "存入独立剪贴板 3"),
                ];
                for row in &mut items {
                    row.disabled = match row.key.as_str() {
                        "item_key" => n != 1,
                        "qr" => n != 1 || !text,
                        "compare" => n != 2 || !text,
                        _ => false,
                    };
                }
                ("更多操作", items)
            }
        }
    }

    pub(super) fn run_operation(&mut self, key: &str, ticket: Option<&str>) -> Result<(), String> {
        if (self.state.locked || self.state.locking)
            && !matches!(key, "appearance" | "paste_settings")
        {
            return Err("请先解锁票夹".into());
        }
        let one = || ticket.ok_or_else(|| "请先选择一张票据".to_string());
        if key.starts_with("data_") {
            return self.data_action(key);
        }
        if let Some(slot) = key.strip_prefix("slot:").and_then(|s| s.parse().ok()) {
            let payload = self.take_selection("slot")?;
            self.transfer_to_target(Transfer::Store(slot, payload), false);
        } else if let Some(slot) = key.strip_prefix("slot_paste:").and_then(|s| s.parse().ok()) {
            self.transfer_to_target(Transfer::PasteSlot(slot, self.current_target()), true);
        } else if key == "special_stay" && self.view.marked.len() <= 1 {
            self.paste_item(one()?, false, false);
        } else if key.starts_with("special_") {
            self.batch(key)?;
        } else {
            match key {
                "new" => self.editor(None)?,
                "edit" => self.editor(Some(one()?))?,
                "search_more" => self.search_options()?,
                "compare" => self.compare_text()?,
                "qr" => self.show_qr(one()?)?,
                "item_key" => self.set_binding(&format!("item:{}", one()?), "直接粘贴此条")?,
                "keys" => self.shortcut_settings()?,
                "appearance" => self.appearance_settings()?,
                "paste_settings" => self.paste_settings()?,
                "slot_clear" => {
                    let mut f = Form::new("清空独立剪贴板", "清空");
                    f.note("清除三个独立剪贴板的内容。系统剪贴板和历史记录将保留。", 2);
                    f.cancel_first();
                    if f.show(self)? {
                        self.transfer_to_target(Transfer::Clear, false);
                    }
                }
                _ => return Err("此操作不可用".into()),
            }
        }
        Ok(())
    }
    pub(super) fn editor(&mut self, key: Option<&str>) -> Result<(), String> {
        let item = key.and_then(|k| self.view.items.get(k).cloned());
        if key.is_some() && item.is_none() {
            return Err("记录已变化，请重新选择".into());
        }
        let snap = item.as_ref().map(|i| &i.snapshot);
        let readonly = snap.is_some_and(|s| {
            s.image.is_some() || s.formats.as_ref().is_some_and(|f| !f.files.is_empty())
        });
        let merged = key.is_some_and(|id| id.starts_with("merged:"));
        let mut f = Form::new(
            if merged {
                "合并预览另存为记录"
            } else if key.is_some() {
                "编辑记录"
            } else {
                "新建记录"
            },
            "保存",
        );
        if merged {
            f.note(
                "这是由多个版本合成的预览。将另存为一条文字记录，组成它的原文保留。",
                2,
            );
        }
        let key = key.filter(|_| !merged);
        let label = f.input("描述（可选）", snap.map_or("", |s| s.label.as_str()));
        let original = snap.map_or("", |s| s.text.as_ref());
        let display = original.replace("\r\n", "\n").replace('\n', "\r\n");
        let body = f.text(
            if readonly {
                "图片和文件的内容只读"
            } else {
                "正文"
            },
            &display,
            10,
            readonly,
        );
        let fav = if key.is_none() {
            let category = &self.state.fav_category;
            let name = if self.state.top_tab == "saved" && !category.is_empty() {
                format!("加入收藏 · {category}")
            } else {
                "加入收藏".into()
            };
            Some(f.check(&name, self.state.top_tab == "saved"))
        } else {
            if !readonly && snap.is_some_and(|s| s.formats.is_some()) {
                f.note("修改正文后将保存为纯文本。只改描述会保留原格式。", 2);
            }
            None
        };
        if !f.show(self)? {
            return Ok(());
        }
        let text = if readonly || f.value(body) == display {
            original.to_owned()
        } else {
            f.value(body).to_string()
        };
        if text.trim().is_empty() && !readonly && snap.is_none_or(|s| s.formats.is_none()) {
            return Err("正文不能为空".into());
        }
        let category = fav.filter(|id| f.checked(*id)).map(|_| {
            if self.state.top_tab == "saved" {
                self.state.fav_category.clone()
            } else {
                String::new()
            }
        });
        self.backend.command(Command::EditTicket {
            id: key.map(str::to_owned),
            label: f.value(label).to_owned(),
            text,
            category,
        });
        self.refresh(true);
        Ok(())
    }

    fn compare_text(&mut self) -> Result<(), String> {
        let keys = self.selected_ids();
        if keys.len() != 2 {
            return Err("按住 Ctrl 单击选择两条文字再比较".into());
        }
        let mut pair: Vec<_> = keys.iter().filter_map(|k| self.view.items.get(k)).collect();
        pair.sort_by_key(|i| i.snapshot.seen_at);
        if pair.len() != 2 || pair.iter().any(|i| i.snapshot.image.is_some()) {
            return Err("请选择两条文字记录".into());
        }
        let (a, b) = (item_copy_text(pair[0]), item_copy_text(pair[1]));
        if a.len() + b.len() > 2 * 1024 * 1024 {
            return Err("比较内容超过 2 MiB，请选择较短的文字".into());
        }
        let mut f = Form::new("文本比较", "关闭");
        f.cancel_label("");
        f.note(
            "按记录时间从早到晚比较。减号表示删去的行，加号表示新增的行。",
            2,
        );
        let diff = line_diff(&a, &b);
        f.text("", &diff, 16, true);
        f.show(self)?;
        Ok(())
    }
    fn show_qr(&mut self, key: &str) -> Result<(), String> {
        let Some(item) = self.view.items.get(key) else {
            return Err("未找到选中内容".into());
        };
        if item.snapshot.image.is_some() || item.snapshot.text.is_empty() {
            return Err("请选择有正文的文字记录".into());
        }
        let code = qrcode::QrCode::new(item.snapshot.text.as_bytes())
            .map_err(|_| "文字过长，无法生成单张二维码")?;
        let mut f = Form::new("文字二维码", "关闭");
        f.cancel_label("");
        f.qr(code);
        f.note("由本机生成。扫码可读取这条记录的完整正文。", 1);
        f.show(self)?;
        Ok(())
    }
    fn search_options(&mut self) -> Result<(), String> {
        let (field, mode, pattern) = search::split(&self.state.query);
        let mut f = Form::new("高级搜索", "搜索");
        let needle = f.input("查找内容", pattern);
        let scope = f.choice("搜索范围", &search::FIELDS, field);
        let method = f.choice("匹配方式", &search::MODES, mode);
        f.note(
            "通配符 * 匹配任意长度，? 匹配一个字符。也可直接输入“应用:Word”或“正则:^订单”。",
            2,
        );
        if !f.show(self)? {
            return Ok(());
        }
        let query = if f.value(needle).is_empty() {
            String::new()
        } else {
            search::build(f.number(scope), f.number(method), f.value(needle))
        };
        search::Filter::parse(&query)?;
        self.state.query = query;
        self.view.search_debounce_pending = false;
        if !self.view.shown {
            self.show_window()?;
        }
        if let Some(h) = &self.host {
            h.sync_edit_text(EditKind::Search, &self.state.query, true);
        }
        self.view.selected = None;
        self.reset_and_refresh();
        Ok(())
    }
}

fn line_diff(a: &str, b: &str) -> String {
    let a = a.replace("\r\n", "\n");
    let b = b.replace("\r\n", "\n");
    if a == b {
        return format!("两条文字相同。\r\n\r\n{}", a.replace('\n', "\r\n"));
    }
    let diff = TextDiff::configure()
        .timeout(Duration::from_millis(700))
        .diff_lines(&a, &b);
    let mut text = String::new();
    for change in diff.iter_all_changes() {
        text.push_str(match change.tag() {
            ChangeTag::Insert => "+ ",
            ChangeTag::Delete => "- ",
            ChangeTag::Equal => "  ",
        });
        text.push_str(change.value().trim_end_matches('\n'));
        text.push_str("\r\n");
    }
    text
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn compare_keeps_unicode_and_marks_both_sides() {
        let diff = line_diff("旧行\r\n保留", "新行\n保留");
        assert!(diff.contains("- 旧行") && diff.contains("+ 新行") && diff.contains("  保留"));
    }
}
