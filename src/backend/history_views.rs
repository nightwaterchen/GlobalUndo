//! 两种列表共用同一份不可变历史快照。仅在访问相应视图时构建，换历史后随快照失效。
use super::{History, HistoryGroup};
use crate::core::{self, Item};
use std::{borrow::Cow, cmp::Reverse, collections::HashMap, sync::Arc};

pub(super) struct GroupDisplay {
    rows: Vec<Arc<Item>>,
    // 首次折叠之前可操作的票据，避免展示关联扩大删除、置顶和收藏范围。
    targets: HashMap<String, Arc<Item>>,
}

impl History {
    /// 原稿、分段、同文重输和已找回的删除分别显示。原件有自己的版本标识。
    pub fn originals(&self) -> &[Item] {
        self.originals.get_or_init(|| {
            let mut result = Vec::with_capacity(self.raw.len());
            for record in self.raw.iter() {
                let sources = if record.members.is_empty() {
                    std::slice::from_ref(record)
                } else {
                    &record.members
                };
                for source in sources {
                    if source.snapshot.kind != core::KIND_TYPO {
                        let mut original = source.clone();
                        original.members.clear();
                        result.push(original);
                    }
                }
            }
            result.sort_unstable_by(|a, b| {
                let order = |item: &Item| {
                    Reverse((
                        item.snapshot.sticky_at,
                        item.active_at(),
                        item.snapshot.seen_at,
                    ))
                };
                order(a)
                    .cmp(&order(b))
                    .then_with(|| a.snapshot.id.cmp(&b.snapshot.id))
            });
            result
        })
    }

    pub fn ticket_by_id(&self, id: &str) -> Option<&Item> {
        if !id.starts_with("merged:") {
            return self.originals().iter().find(|i| i.snapshot.id == id);
        }
        self.ranked
            .iter()
            .map(|r| &r.item)
            .chain(
                self.groups
                    .iter()
                    .flat_map(|g| g.rows.iter().map(Arc::as_ref)),
            )
            .chain(
                self.groups
                    .iter()
                    .flat_map(|g| self.grouped_rows(g).iter().map(Arc::as_ref)),
            )
            .find(|i| i.snapshot.id == id)
    }

    /// 一个应用的一天。边界判定只扫描本组，搜索和切换不会重放采集事件。
    pub fn grouped_rows<'a>(&self, group: &'a HistoryGroup) -> &'a [Arc<Item>] {
        &group
            .display
            .get_or_init(|| {
                let input = group.rows.iter().map(Arc::as_ref).collect::<Vec<_>>();
                let stacks =
                    core::draft_groups::fold(group.indices.iter().map(|&i| &self.items[i]), &input);
                let mut rows = Vec::with_capacity(stacks.len());
                let mut targets = HashMap::new();
                for stack in stacks {
                    let head = &group.rows[stack.head];
                    if stack.indices.len() == 1 {
                        rows.push(head.clone());
                        continue;
                    }
                    let mut display = Item {
                        members: Vec::new(),
                        ..head.as_ref().clone()
                    };
                    if display.snapshot.text.as_ref() != stack.text {
                        // 只在投影上合成正文。不能把一段补字的标识借给整稿。
                        display.snapshot.id = format!("merged:draft:{}", head.snapshot.id);
                        display.snapshot.text = stack.text.into();
                        display.snapshot.context_before.clear();
                        display.snapshot.context_after.clear();
                        display.snapshot.source_id.clear();
                        display.snapshot.source_start = -1;
                    }
                    for i in stack.indices {
                        let source = input[i];
                        if source.members.is_empty() {
                            display.members.push(source.clone());
                        } else {
                            display.members.extend_from_slice(&source.members);
                        }
                    }
                    display
                        .members
                        .sort_by_key(|item| Reverse(item.snapshot.seen_at));
                    targets.insert(display.snapshot.id.clone(), head.clone());
                    rows.push(Arc::new(display));
                }
                // 同一事件中已保存的旧版本可能改变了结论。独立展示这些原文，保留原来的链归属。
                let mut standalone = Vec::new();
                for row in &mut rows {
                    let separate = |m: &Item| {
                        m.snapshot.kind == core::KIND_BASELINE
                            && !m.snapshot.event_id.is_empty()
                            && core::revision::separate_drafts(&m.snapshot.text, &row.snapshot.text)
                    };
                    if !row.members.iter().any(separate) {
                        continue;
                    }
                    let mut revised = row.as_ref().clone();
                    revised.members.retain(|m| {
                        if separate(m) {
                            standalone.push(Arc::new(m.clone()));
                            false
                        } else {
                            true
                        }
                    });
                    if revised.members.len() == 1
                        && revised.members[0].snapshot.id == revised.snapshot.id
                    {
                        revised.members.clear();
                    }
                    *row = Arc::new(revised);
                }
                rows.extend(standalone);
                rows.sort_by_key(|row| Reverse((row.active_at(), row.snapshot.seen_at)));
                let rows = collapse_repeats(&rows, &mut targets);
                GroupDisplay { rows, targets }
            })
            .rows
    }
}

// 同一应用当天的最终展示。先还原整稿及独立旧稿，避免提前去重吃掉编辑边界。
fn group_text(item: &Item) -> Option<Cow<'_, str>> {
    let s = &item.snapshot;
    if item.pinned
        || s.sticky_at > 0
        || !s.label.is_empty()
        || !s.corrected.is_empty()
        || s.image.is_some()
        || s.formats.as_ref().is_some_and(|f| !f.files.is_empty())
        || !matches!(
            s.kind,
            core::KIND_INPUT | core::KIND_BASELINE | core::KIND_DELETION | core::KIND_CLIPBOARD
        )
    {
        return None;
    }
    let text = s.text.trim();
    if text.is_empty() {
        return None;
    }
    // 多行正文首行的缩进可能有语义。正文内部的空白一律保留。
    let text = if text.contains(['\n', '\r']) {
        s.text.trim_start_matches(['\n', '\r']).trim_end()
    } else {
        text
    };
    Some(if text.contains('\r') {
        Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(text)
    })
}

fn collapse_repeats(
    rows: &[Arc<Item>],
    targets: &mut HashMap<String, Arc<Item>>,
) -> Vec<Arc<Item>> {
    let mut first = HashMap::new();
    let mut kept: Vec<Arc<Item>> = Vec::with_capacity(rows.len());
    for row in rows {
        if let Some(text) = group_text(row) {
            let (index, repeated) = first.entry(text).or_insert((kept.len(), false));
            if *index < kept.len() {
                let head = &mut kept[*index];
                if !*repeated {
                    targets
                        .entry(head.snapshot.id.clone())
                        .or_insert_with(|| head.clone());
                    *repeated = true;
                }
                let head = Arc::make_mut(head);
                if head.members.is_empty() {
                    head.members.push(head.clone());
                }
                if row.members.is_empty() {
                    head.members.push(row.as_ref().clone());
                } else {
                    head.members.extend_from_slice(&row.members);
                }
                continue;
            }
        }
        kept.push(row.clone());
    }
    for (index, _) in first.into_values().filter(|&(_, repeated)| repeated) {
        Arc::make_mut(&mut kept[index])
            .members
            .sort_by_key(|m| Reverse(m.snapshot.seen_at));
    }
    kept
}

impl HistoryGroup {
    pub fn action_target(&self, key: &str) -> Option<&Arc<Item>> {
        self.display.get()?.targets.get(key)
    }
}
