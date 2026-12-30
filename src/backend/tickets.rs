//! User-selected edits operate on a single version. Never rewrite a neighbouring draft
//! just because it shares a folded ticket or a favourite category with the selection.
use super::{core, State};
use std::collections::HashSet;

pub(super) fn edit(
    state: &mut State,
    id: Option<&str>,
    label: String,
    text: String,
    category: Option<String>,
) -> Result<(), String> {
    if state.locked {
        return Err("票夹已锁定，请解锁后编辑".into());
    }
    let at = core::now();
    let store = &mut state.engine.store;
    let label = label.trim().to_string();
    let chain = if let Some(id) = id {
        let Some((chain, index)) = store
            .chains
            .values()
            .find_map(|c| c.versions.iter().position(|s| s.id == id).map(|i| (c, i)))
        else {
            return Err("记录已变化，无法保存编辑".into());
        };
        let mut chain = (**chain).clone();
        let record = &mut chain.versions[index];
        if record.text.as_ref() != text {
            if record.image.is_some()
                || record.formats.as_ref().is_some_and(|f| !f.files.is_empty())
            {
                return Err("图片与文件只能修改描述".into());
            }
            if text.trim().is_empty() {
                return Err("正文不能为空".into());
            }
            // The original RTF/HTML no longer describes the edited text.
            record.formats = None;
            record.text = text.into();
            record.seen_at = at;
        }
        record.label = label;
        chain.updated_at = at;
        chain
    } else {
        if text.trim().is_empty() {
            return Err("正文不能为空".into());
        }
        let id = core::id();
        let saved = category.is_some();
        let app = "手动新建".to_string();
        let field = "票夹".to_string();
        core::Chain {
            id: id.clone(),
            created_at: at,
            updated_at: at,
            field_key: format!("manual:{id}"),
            app: app.clone(),
            field: field.clone(),
            pinned: saved,
            category: category.unwrap_or_default(),
            versions: vec![core::Snapshot {
                id: core::id(),
                kind: if saved {
                    core::KIND_PROMPT
                } else {
                    core::KIND_CLIPBOARD
                },
                created_at: at,
                seen_at: at,
                app,
                field,
                text: text.into(),
                label,
                source_start: -1,
                ..Default::default()
            }],
            ..Default::default()
        }
    };
    store.upsert(chain);
    Ok(())
}

pub(super) fn set_sticky(state: &mut State, ids: &[String], on: bool) -> bool {
    if state.locked || ids.is_empty() {
        return false;
    }
    let targets = ids.iter().map(String::as_str).collect::<HashSet<_>>();
    let at = core::now();
    let store = &mut state.engine.store;
    let changes: Vec<_> = store
        .chains
        .values()
        .filter_map(|chain| {
            if !chain
                .versions
                .iter()
                .any(|s| targets.contains(s.id.as_str()) && (s.sticky_at > 0) != on)
            {
                return None;
            }
            let mut chain = (**chain).clone();
            for s in &mut chain.versions {
                if targets.contains(s.id.as_str()) {
                    s.sticky_at = if on { at } else { 0 };
                }
            }
            Some(chain)
        })
        .collect();
    let changed = !changes.is_empty();
    for chain in changes {
        store.upsert(chain);
    }
    changed
}
