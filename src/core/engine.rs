use super::{
    session::{Input, Outcome},
    store::{Result, Store},
    *,
};
use std::{
    collections::{hash_map::DefaultHasher, HashMap, HashSet},
    hash::{Hash, Hasher},
    sync::Arc,
};

pub struct Engine {
    pub store: Store,
    episodes: HashMap<(String, String), String>,
    baselines: HashMap<(String, u64), Vec<String>>,
}

impl Engine {
    pub fn new(store: Store) -> Self {
        let mut episodes = HashMap::new();
        let mut baselines: HashMap<_, Vec<_>> = HashMap::new();
        for c in store.chains.values() {
            for s in &c.versions {
                if !s.event_id.is_empty() {
                    episodes.insert((c.field_key.clone(), s.event_id.clone()), c.id.clone());
                }
                if s.kind == KIND_BASELINE
                    && !c.versions.first().is_some_and(|v| {
                        v.kind == KIND_INPUT && !s.event_id.is_empty() && v.event_id == s.event_id
                    })
                {
                    baselines
                        .entry((c.field_key.clone(), baseline_hash(&s.text)))
                        .or_default()
                        .push(c.id.clone());
                }
            }
        }
        Self {
            store,
            episodes,
            baselines,
        }
    }

    fn chain(&mut self, field: &Field, episode: &str, at: i64) -> Chain {
        if let Some(cid) = self
            .episodes
            .get(&(field.key.clone(), episode.into()))
            .cloned()
        {
            if let Some(c) = self.store.chains.get(&cid) {
                if !c.pinned {
                    return (**c).clone();
                }
                // A favorite is a frozen copy, even if the edit continues.
            } else {
                return Chain::for_field(cid, field, at);
            }
        }
        let c = Chain::for_field(id(), field, at);
        self.episodes
            .insert((field.key.clone(), episode.into()), c.id.clone());
        c
    }

    pub fn input(&mut self, field: &Field, input: &Input, kind: u8, at: i64) {
        self.update_input(field, input, kind, at, false);
    }

    fn update_input(&mut self, field: &Field, input: &Input, kind: u8, at: i64, correction: bool) {
        if input.text.is_empty() {
            return;
        }
        let mut c = self.chain(field, &input.episode, at);
        let prev = c.versions.first();
        let snapshot = Snapshot {
            id: prev.map(|s| s.id.clone()).unwrap_or_else(id),
            kind,
            created_at: prev.map_or(at, |s| s.created_at),
            seen_at: at,
            text: input.text.as_str().into(),
            app: field.app.clone(),
            title: field.title.clone(),
            field: field.label.clone(),
            event_id: input.episode.clone(),
            context_before: input.before.clone(),
            context_after: input.after.clone(),
            source_start: -1,
            input_observed_at: (kind == KIND_INPUT)
                .then(|| prev.and_then(|s| s.input_observed_at).unwrap_or(at)),
            sticky_at: prev.map_or(0, |s| s.sticky_at),
            label: prev.map_or_else(String::new, |s| s.label.clone()),
            ..Default::default()
        };
        if c.versions.is_empty() {
            c.versions.push(snapshot);
        } else {
            let mut prior = std::mem::replace(&mut c.versions[0], snapshot);
            if correction && prior.text != c.versions[0].text {
                // Keep the last confirmed original as a member, never as typo statistics.
                prior.id = id();
                prior.sticky_at = 0;
                prior.label.clear();
                prior.kind = KIND_BASELINE;
                if !c.versions[1..].iter().any(|v| v.text == prior.text) {
                    c.versions.push(prior);
                }
            }
        }
        c.updated_at = at;
        self.store.upsert(c);
    }

    pub fn observe(&mut self, field: &Field, out: Outcome, at: i64) -> Result<bool> {
        let immediate = self.apply_observation(field, out, at);
        if immediate {
            self.store.flush()?;
        }
        Ok(immediate)
    }

    pub(crate) fn apply_observation(&mut self, field: &Field, out: Outcome, at: i64) -> bool {
        let immediate = !out.deletions.is_empty()
            || !out.merged_deletions.is_empty()
            || !out.recovered.is_empty()
            || !out.baselines.is_empty()
            || out.typos.iter().any(|t| t.replaces_deletion.is_some());
        for b in out.baselines {
            self.baseline(field, &b, at);
        }
        for i in out.inputs {
            self.update_input(field, &i, KIND_INPUT, at, !out.typos.is_empty());
        }
        for d in out.deletions {
            let mut c = self.chain(field, &d.episode, at);
            let prev = c.versions.iter().find(|s| s.event_id == d.episode);
            let snapshot = Snapshot {
                id: prev.map(|s| s.id.clone()).unwrap_or_else(id),
                kind: KIND_DELETION,
                created_at: prev.map_or(at, |s| s.created_at),
                seen_at: at,
                text: d.text.into(),
                app: field.app.clone(),
                title: field.title.clone(),
                field: field.label.clone(),
                event_id: d.episode,
                context_before: d.before,
                context_after: d.after,
                source_id: d.source,
                source_start: d.source_start,
                input_observed_at: d
                    .input_age
                    .and_then(|age| Ticks(at).minus_age(Millis(age)))
                    .map(|t| t.0),
                corrected: String::new(),
                image: None,
                sticky_at: prev.map_or(0, |s| s.sticky_at),
                label: prev.map_or_else(String::new, |s| s.label.clone()),
                formats: None,
            };
            if let Some(join) = out
                .merged_deletions
                .iter()
                .find(|m| m.episode == snapshot.event_id)
            {
                if prev.is_some() {
                    if join.separate_step {
                        // The first version remains the copyable full deletion. Subsequent
                        // versions hold the actual pieces, never cumulative prefixes.
                        if c.versions.len() == 1 {
                            let mut first = c.versions[0].clone();
                            first.id = id();
                            first.sticky_at = 0;
                            first.label.clear();
                            first.source_id.clear();
                            first.source_start = -1;
                            c.versions.push(first);
                        }
                        for absorbed in &join.absorbed {
                            if let Some(old) = self
                                .episodes
                                .get(&(field.key.clone(), absorbed.clone()))
                                .and_then(|cid| self.store.chains.get(cid))
                            {
                                for original in old
                                    .versions
                                    .iter()
                                    .skip(usize::from(old.versions.len() > 1))
                                {
                                    let mut piece = original.clone();
                                    piece.id = id();
                                    piece.sticky_at = 0;
                                    piece.label.clear();
                                    piece.event_id = snapshot.event_id.clone();
                                    piece.source_id.clear();
                                    piece.source_start = -1;
                                    c.versions.push(piece);
                                }
                            }
                        }
                        let mut piece = snapshot.clone();
                        piece.id = id();
                        piece.sticky_at = 0;
                        piece.label.clear();
                        piece.created_at = at;
                        piece.text = join.added.as_str().into();
                        piece.source_id.clear();
                        piece.source_start = -1;
                        c.versions.push(piece);
                    } else if c.versions.len() > 1 {
                        // Coalesce rapid single-grapheme backspaces/deletes into the active step piece.
                        if let Some(last_piece) = c.versions.last_mut() {
                            last_piece.text = if join.prepend {
                                format!("{}{}", join.added, last_piece.text).into()
                            } else {
                                format!("{}{}", last_piece.text, join.added).into()
                            };
                            if join.prepend {
                                last_piece.context_before = snapshot.context_before.clone();
                            } else {
                                last_piece.context_after = snapshot.context_after.clone();
                            }
                            last_piece.seen_at = at;
                        }
                    }
                }
            }
            if let Some(v) = c.versions.iter_mut().find(|s| s.id == snapshot.id) {
                *v = snapshot.clone();
            } else {
                c.versions.push(snapshot.clone());
            }
            if let Some(v) = c
                .deletions
                .iter_mut()
                .find(|v| v.snapshot_id == snapshot.id)
            {
                v.state = 0;
            } else {
                c.deletions.push(Deletion {
                    id: id(),
                    snapshot_id: snapshot.id,
                    at,
                    state: 0,
                });
            }
            c.updated_at = at;
            self.store.upsert(c);
        }
        for del_ep in out.merged_deletions.into_iter().flat_map(|m| m.absorbed) {
            self.remove_superseded_deletion(&field.key, &del_ep);
        }
        for episode in out.recovered {
            if let Some(mut c) = self
                .episodes
                .get(&(field.key.clone(), episode.clone()))
                .and_then(|k| self.store.chains.get(k))
                .map(|chain| (**chain).clone())
            {
                let ids: Vec<_> = c
                    .versions
                    .iter()
                    .filter(|s| s.event_id == episode)
                    .map(|s| s.id.clone())
                    .collect();
                for d in &mut c.deletions {
                    if ids.contains(&d.snapshot_id) {
                        d.state = 1;
                    }
                }
                self.store.upsert(c);
            }
        }
        for t in out.typos {
            if let Some(del_ep) = &t.replaces_deletion {
                self.remove_superseded_deletion(&field.key, del_ep);
            }
            // Typo tracking is archived to avoid data bloat; only transient typo deletion noise is stripped above.
            if let Some(cid) = self.episodes.remove(&(field.key.clone(), t.episode)) {
                if self.store.chains.get(&cid).is_some_and(|c| {
                    !c.pinned
                        && !c
                            .versions
                            .iter()
                            .any(|s| s.sticky_at > 0 || !s.label.is_empty())
                }) {
                    self.store.delete(&cid);
                }
            }
        }
        immediate
    }

    pub fn episode_chain_id(&self, field_key: &str, episode: &str) -> Option<String> {
        self.episodes
            .get(&(field_key.to_owned(), episode.to_owned()))
            .cloned()
    }

    pub fn remove_episode(&mut self, field_key: &str, episode: &str) -> bool {
        if let Some(cid) = self
            .episodes
            .remove(&(field_key.to_owned(), episode.to_owned()))
        {
            if self.store.chains.get(&cid).is_some_and(|c| !c.pinned) {
                self.store.delete(&cid);
                return true;
            }
        }
        false
    }

    fn remove_superseded_deletion(&mut self, field_key: &str, del_ep: &str) {
        if let Some(cid) = self
            .episodes
            .remove(&(field_key.to_owned(), del_ep.to_owned()))
        {
            if let Some(existing) = self.store.chains.get(&cid) {
                if !existing.pinned {
                    let mut updated = (**existing).clone();
                    let removed: HashSet<String> = updated
                        .versions
                        .iter()
                        .filter(|s| s.event_id == del_ep && s.sticky_at <= 0 && s.label.is_empty())
                        .map(|s| s.id.clone())
                        .collect();
                    updated.versions.retain(|s| !removed.contains(&s.id));
                    updated
                        .deletions
                        .retain(|d| !removed.contains(&d.snapshot_id));
                    if updated.versions.is_empty() {
                        self.store.delete(&cid);
                    } else {
                        self.store.upsert(updated);
                    }
                }
            }
        }
    }

    pub fn baseline(&mut self, field: &Field, text: &str, at: i64) {
        if text.is_empty() {
            return;
        }
        let key = (field.key.clone(), baseline_hash(text));
        if self.baselines.get(&key).is_some_and(|ids| {
            ids.iter()
                .filter_map(|id| self.store.chains.get(id))
                .any(|c| {
                    c.versions
                        .iter()
                        .any(|s| s.kind == KIND_BASELINE && s.text.as_ref() == text)
                })
        }) {
            return;
        }
        let episode = id();
        self.input(
            field,
            &Input {
                episode: episode.clone(),
                text: text.into(),
                before: String::new(),
                after: String::new(),
            },
            KIND_BASELINE,
            at,
        );
        if let Some(chain) = self.episodes.get(&(field.key.clone(), episode)) {
            self.baselines.entry(key).or_default().push(chain.clone());
        }
    }

    /// Save clipboard or user-provided text directly as a permanent pinned prompt (`KIND_PROMPT`).
    pub fn save_prompt(&mut self, text: &str, app: &str, at: i64) -> Option<String> {
        self.save_prompt_in_category(text, app, "", at)
    }

    /// Save clipboard or user-provided text directly into an optional favorite category (`""` = uncategorized).
    pub fn save_prompt_in_category(
        &mut self,
        text: &str,
        app: &str,
        category: &str,
        at: i64,
    ) -> Option<String> {
        self.save_prompt_formats_in_category(text, app, category, at, None)
    }

    pub fn save_prompt_formats_in_category(
        &mut self,
        text: &str,
        app: &str,
        category: &str,
        at: i64,
        formats: Option<Arc<ClipFormats>>,
    ) -> Option<String> {
        let formats = formats.filter(|f| !f.is_empty());
        let trimmed = text.trim_matches('\0');
        if trimmed.trim().is_empty() && formats.is_none() {
            return None;
        }
        let cat = category.trim();
        if let Some(existing) = self.store.chains.values().find(|c| {
            c.pinned
                && c.versions.iter().any(|s| {
                    s.image.is_none() && s.text.as_ref() == trimmed && s.formats == formats
                })
        }) {
            let mut updated = (**existing).clone();
            updated.updated_at = at;
            if !cat.is_empty() {
                updated.category = cat.into();
            }
            for v in &mut updated.versions {
                v.seen_at = at;
            }
            let cid = updated.id.clone();
            self.store.upsert(updated);
            return Some(cid);
        }
        let cid = id();
        let sid = id();
        let app_name = if app.is_empty() { "剪贴板" } else { app };
        let chain = Chain {
            id: cid.clone(),
            created_at: at,
            updated_at: at,
            pinned: true,
            use_count: 0,
            last_used_at: 0,
            category: cat.into(),
            app: app_name.into(),
            title: "我的收藏".into(),
            field: "收藏".into(),
            field_key: format!("prompt:{cid}"),
            versions: vec![Snapshot {
                id: sid,
                kind: KIND_PROMPT,
                created_at: at,
                seen_at: at,
                text: trimmed.into(),
                app: app_name.into(),
                title: "我的收藏".into(),
                field: "收藏".into(),
                source_start: -1,
                formats,
                ..Default::default()
            }],
            deletions: vec![],
        };
        self.store.upsert(chain);
        Some(cid)
    }

    /// Record a system clipboard text entry, preserving each copy in newest-first order.
    pub fn record_clipboard(&mut self, text: &str, source_title: &str, at: i64) -> Option<String> {
        self.record_clipboard_formats(text, source_title, at, None)
    }

    pub fn record_clipboard_formats(
        &mut self,
        text: &str,
        source_title: &str,
        at: i64,
        formats: Option<Arc<ClipFormats>>,
    ) -> Option<String> {
        let formats = formats.filter(|f| !f.is_empty());
        let trimmed = text.trim_matches('\0');
        if trimmed.trim().is_empty() && formats.is_none() {
            return None;
        }
        if let Some(existing) = self.store.chains.values().find(|c| {
            !c.pinned
                && c.field_key == "clipboard"
                && c.versions.first().is_some_and(|s| {
                    s.kind == KIND_CLIPBOARD
                        && s.image.is_none()
                        && s.text.as_ref() == trimmed
                        && s.formats == formats
                })
        }) {
            let mut updated = (**existing).clone();
            updated.updated_at = at;
            if !source_title.is_empty() {
                updated.title = source_title.into();
            }
            for v in &mut updated.versions {
                v.seen_at = at;
                if !source_title.is_empty() {
                    v.title = source_title.into();
                }
            }
            let cid = updated.id.clone();
            self.store.upsert(updated);
            return Some(cid);
        }
        let cid = id();
        let sid = id();
        let chain = Chain {
            id: cid.clone(),
            created_at: at,
            updated_at: at,
            pinned: false,
            use_count: 0,
            last_used_at: 0,
            category: String::new(),
            app: "剪贴板".into(),
            title: source_title.into(),
            field: "剪贴板".into(),
            field_key: "clipboard".into(),
            versions: vec![Snapshot {
                id: sid,
                kind: KIND_CLIPBOARD,
                created_at: at,
                seen_at: at,
                text: trimmed.into(),
                app: "剪贴板".into(),
                title: source_title.into(),
                field: "剪贴板".into(),
                source_start: -1,
                formats,
                ..Default::default()
            }],
            deletions: vec![],
        };
        self.store.upsert(chain);
        Some(cid)
    }

    /// Record a system clipboard image entry, deduplicating against unpinned clipboard entries with the same `sha256`.
    pub fn record_clipboard_image(
        &mut self,
        image: ImageMeta,
        desc: &str,
        source_title: &str,
        at: i64,
    ) -> Option<String> {
        self.record_clipboard_image_formats(image, desc, source_title, at, None)
    }

    pub fn record_clipboard_image_formats(
        &mut self,
        image: ImageMeta,
        desc: &str,
        source_title: &str,
        at: i64,
        formats: Option<Arc<ClipFormats>>,
    ) -> Option<String> {
        let formats = formats.filter(|f| !f.is_empty());
        if image.sha256.trim().is_empty() {
            return None;
        }
        let clean_desc = desc.trim_matches('\0');
        if let Some(existing) = self.store.chains.values().find(|c| {
            !c.pinned
                && c.field_key == "clipboard"
                && c.versions.first().is_some_and(|s| {
                    s.kind == KIND_CLIPBOARD
                        && s.image.as_ref().is_some_and(|im| im.sha256 == image.sha256)
                        && s.formats == formats
                })
        }) {
            let mut updated = (**existing).clone();
            updated.updated_at = at;
            updated.last_used_at = at;
            if !source_title.is_empty() {
                updated.title = source_title.into();
            }
            for (idx, v) in updated.versions.iter_mut().enumerate() {
                v.seen_at = at;
                if !source_title.is_empty() {
                    v.title = source_title.into();
                }
                if idx == 0 {
                    if !clean_desc.is_empty() {
                        v.text = clean_desc.into();
                    }
                    let mut merged_img = image.clone();
                    if merged_img.source_path.is_empty() {
                        if let Some(prev_im) = &v.image {
                            merged_img.source_path = prev_im.source_path.clone();
                        }
                    }
                    v.image = Some(merged_img);
                }
            }
            let cid = updated.id.clone();
            self.store.upsert(updated);
            return Some(cid);
        }
        let cid = id();
        let sid = id();
        let chain = Chain {
            id: cid.clone(),
            created_at: at,
            updated_at: at,
            pinned: false,
            use_count: 0,
            last_used_at: 0,
            category: String::new(),
            app: "剪贴板".into(),
            title: source_title.into(),
            field: "剪贴板".into(),
            field_key: "clipboard".into(),
            versions: vec![Snapshot {
                id: sid,
                kind: KIND_CLIPBOARD,
                created_at: at,
                seen_at: at,
                text: clean_desc.into(),
                app: "剪贴板".into(),
                title: source_title.into(),
                field: "剪贴板".into(),
                source_start: -1,
                image: Some(image),
                formats,
                ..Default::default()
            }],
            deletions: vec![],
        };
        self.store.upsert(chain);
        Some(cid)
    }

    /// Toggle whether an existing history chain is permanently pinned as a saved prompt.
    pub fn set_pinned(&mut self, chain_id: &str, pinned: bool, at: i64) -> bool {
        let Some(existing) = self.store.chains.get(chain_id) else {
            return false;
        };
        if existing.pinned == pinned {
            return false;
        }
        let mut updated = (**existing).clone();
        updated.pinned = pinned;
        if !pinned {
            updated.category.clear();
        }
        updated.updated_at = at;
        self.store.upsert(updated);
        true
    }

    /// Pin (if needed) and assign a favorite category (`""` = uncategorized) without reordering `seen_at`.
    pub fn set_favorite_category(&mut self, chain_id: &str, category: &str, at: i64) -> bool {
        let Some(existing) = self.store.chains.get(chain_id) else {
            return false;
        };
        let cat = category.trim();
        if existing.pinned && existing.category == cat {
            return false;
        }
        let mut updated = (**existing).clone();
        updated.pinned = true;
        updated.category = cat.into();
        updated.updated_at = at;
        self.store.upsert(updated);
        true
    }

    pub fn rename_favorite_category(&mut self, old_name: &str, new_name: &str) -> usize {
        let (old_name, new_name) = (old_name.trim(), new_name.trim());
        if old_name.is_empty() || old_name == new_name {
            return 0;
        }
        let targets: Vec<Chain> = self
            .store
            .chains
            .values()
            .filter_map(|c| {
                let category = crate::settings::remap_category(&c.category, old_name, new_name)?;
                let mut u = (**c).clone();
                u.category = category;
                Some(u)
            })
            .collect();
        let n = targets.len();
        for u in targets {
            self.store.upsert(u);
        }
        n
    }

    pub fn clear_favorite_category(&mut self, deleted_name: &str) -> usize {
        self.rename_favorite_category(deleted_name, "")
    }

    /// Retire typo statistics, keeping the text users could copy from pinned tickets.
    pub fn purge_archived_typos(&mut self) -> usize {
        let mut to_delete = Vec::new();
        let mut to_update = Vec::new();
        let mut purged = 0usize;
        for c in self.store.chains.values() {
            let typo_n = c
                .versions
                .iter()
                .filter(|s| s.kind == KIND_TYPO && s.sticky_at <= 0)
                .count();
            if typo_n == 0 {
                continue;
            }
            purged += typo_n;
            let mut updated = (**c).clone();
            if updated.pinned {
                for s in updated
                    .versions
                    .iter_mut()
                    .filter(|s| s.kind == KIND_TYPO && s.sticky_at <= 0)
                {
                    if !s.corrected.is_empty() {
                        s.text = typo_display_pair(
                            &s.text,
                            &s.corrected,
                            &s.context_before,
                            &s.context_after,
                        )
                        .1
                        .into();
                    }
                    s.corrected.clear();
                    s.kind = KIND_PROMPT;
                }
                to_update.push(updated);
                continue;
            }
            let removed_ids: HashSet<String> = updated
                .versions
                .iter()
                .filter(|s| s.kind == KIND_TYPO && s.sticky_at <= 0)
                .map(|s| s.id.clone())
                .collect();
            updated
                .versions
                .retain(|s| s.kind != KIND_TYPO || s.sticky_at > 0);
            updated
                .deletions
                .retain(|d| !removed_ids.contains(&d.snapshot_id));
            if updated.versions.is_empty() {
                to_delete.push(updated.id);
            } else {
                to_update.push(updated);
            }
        }
        if purged > 0 {
            for id in &to_delete {
                self.store.delete(id);
            }
            for u in to_update {
                self.store.upsert(u);
            }
            self.episodes
                .retain(|_, id| self.store.chains.contains_key(id));
            self.baselines.retain(|_, ids| {
                ids.retain(|id| self.store.chains.contains_key(id));
                !ids.is_empty()
            });
            self.store.mark_rewrite();
        }
        purged
    }

    /// Increment usage count for a pinned (favorite) chain without altering its timestamp order.
    pub fn record_use(&mut self, chain_id: &str) -> bool {
        let Some(existing) = self.store.chains.get(chain_id) else {
            return false;
        };
        if !existing.pinned {
            return false;
        }
        let mut updated = (**existing).clone();
        updated.use_count = updated.use_count.saturating_add(1);
        self.store.upsert(updated);
        true
    }

    /// Record item usage across both pinned and non-pinned chains, optionally bumping `last_used_at`
    /// to move the item up in history while leaving `versions[*].seen_at` untouched so
    /// the Favorites tab retains its saved order.
    pub fn mark_item_used(&mut self, chain_id: &str, bump_order: bool, at: i64) -> bool {
        let Some(existing) = self.store.chains.get(chain_id) else {
            return false;
        };
        if !existing.pinned && !bump_order {
            return false;
        }
        let mut updated = (**existing).clone();
        if updated.pinned {
            updated.use_count = updated.use_count.saturating_add(1);
        }
        if bump_order {
            updated.last_used_at = at;
            if !updated.pinned {
                updated.updated_at = at;
            }
        }
        self.store.upsert(updated);
        true
    }

    /// Explicitly move an item to the top; when `include_favorites_tab` is true, also updates
    /// the latest version's `seen_at` so manual "Move to Top" reorders inside the Favorites tab.
    pub fn bump_to_top(&mut self, chain_id: &str, include_favorites_tab: bool, at: i64) -> bool {
        let Some(existing) = self.store.chains.get(chain_id) else {
            return false;
        };
        let mut updated = (**existing).clone();
        updated.last_used_at = at;
        updated.updated_at = at;
        if include_favorites_tab {
            if let Some(idx) = updated
                .versions
                .iter()
                .enumerate()
                .min_by_key(|(_, s)| std::cmp::Reverse(s.seen_at))
                .map(|(i, _)| i)
            {
                updated.versions[idx].seen_at = at;
            }
        }
        self.store.upsert(updated);
        true
    }

    /// Collect all `sha256` sidecar image hashes currently referenced by any chain version.
    pub fn referenced_images(&self) -> HashSet<String> {
        self.store
            .chains
            .values()
            .flat_map(|c| c.versions.iter())
            .filter_map(|s| s.image.as_ref())
            .filter(|im| !im.sha256.is_empty())
            .map(|im| im.sha256.clone())
            .collect()
    }

    /// Pinned favorites never expire; all non-pinned records are kept strictly in reverse chronological
    /// order (newest `max_count` survive) so older records can never starve fresh inputs or clipboard history.
    pub fn prune(&mut self, max_days: u32, max_count: usize, at: i64) {
        self.purge_archived_typos();
        let max_age = max_days.max(1) as i64 * 86400 * TICKS_PER_SEC;
        let mut dead = HashSet::new();
        let mut remaining: Vec<(i64, String)> = Vec::new();

        for c in self
            .store
            .chains
            .values()
            .filter(|c| !c.pinned && !c.versions.iter().any(|s| s.sticky_at > 0))
        {
            if at.saturating_sub(c.updated_at) > max_age {
                dead.insert(c.id.clone());
            } else {
                remaining.push((c.updated_at, c.id.clone()));
            }
        }

        let cap = max_count.max(1);
        if remaining.len() > cap {
            remaining.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            for (_, cid) in remaining.into_iter().skip(cap) {
                dead.insert(cid);
            }
        }

        for id in &dead {
            self.store.delete(id);
        }
        if !dead.is_empty() {
            self.episodes
                .retain(|_, id| self.store.chains.contains_key(id));
            self.baselines.retain(|_, ids| {
                ids.retain(|id| self.store.chains.contains_key(id));
                !ids.is_empty()
            });
        }
    }

    pub(crate) fn clear_pending_filtered(&mut self, keep_favorites: bool) {
        self.store.clear_pending_filtered(keep_favorites);
        if keep_favorites {
            self.episodes
                .retain(|_, id| self.store.chains.contains_key(id));
            self.baselines.retain(|_, ids| {
                ids.retain(|id| self.store.chains.contains_key(id));
                !ids.is_empty()
            });
        } else {
            self.episodes.clear();
            self.baselines.clear();
        }
    }

    pub(crate) fn forget_sealed_chains(&mut self) {
        self.store.clear_pending();
        self.baselines.clear();
        if self.episodes.len() > 256 {
            self.episodes.clear();
        }
    }

    pub fn clear_filtered(&mut self, keep_favorites: bool) -> Result<()> {
        self.clear_pending_filtered(keep_favorites);
        self.store.clear_sidecars_and_flush()
    }

    pub fn clear(&mut self) -> Result<()> {
        self.clear_filtered(false)
    }
}

fn baseline_hash(text: &str) -> u64 {
    let mut hash = DefaultHasher::new();
    text.hash(&mut hash);
    hash.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn nested_favorite_category_rename_and_delete_preserve_suffix_and_order() {
        let mut engine = Engine::new(Store::in_memory(BTreeMap::new()));
        let root = engine
            .save_prompt_in_category("root", "Editor", "工作", 100)
            .unwrap();
        let child = engine
            .save_prompt_in_category("child", "Editor", "工作/项目/草稿", 200)
            .unwrap();
        let adjacent = engine
            .save_prompt_in_category("adjacent", "Editor", "工作台", 300)
            .unwrap();
        assert_eq!(engine.rename_favorite_category("工作", "归档/创作"), 2);
        assert_eq!(engine.store.chains[&root].category, "归档/创作");
        assert_eq!(engine.store.chains[&child].category, "归档/创作/项目/草稿");
        assert_eq!(engine.store.chains[&adjacent].category, "工作台");
        assert_eq!(engine.store.chains[&child].versions[0].seen_at, 200);
        assert_eq!(engine.rename_favorite_category("", "other"), 0);
        assert_eq!(engine.clear_favorite_category("归档/创作"), 2);
        assert!(engine.store.chains[&root].category.is_empty());
        assert!(engine.store.chains[&child].category.is_empty());
        assert!(engine.store.chains[&root].pinned && engine.store.chains[&child].pinned);
        assert_eq!(engine.store.chains[&adjacent].category, "工作台");
    }

    #[test]
    fn isolated_clip_formats_dedup_and_favorites() {
        let mut engine = Engine::new(Store::in_memory(BTreeMap::new()));
        let html = Some(Arc::new(ClipFormats {
            html: b"<b>same</b>".to_vec(),
            ..Default::default()
        }));
        let rtf = Some(Arc::new(ClipFormats {
            rtf: b"{\\rtf1 same}".to_vec(),
            ..Default::default()
        }));
        let files = Some(Arc::new(ClipFormats {
            files: vec![r"C:\a.txt".into(), r"C:\folder".into()],
            ..Default::default()
        }));
        let plain = engine.record_clipboard("same", "Editor", 100).unwrap();
        let rich = engine
            .record_clipboard_formats("same", "Editor", 200, html.clone())
            .unwrap();
        assert_ne!(plain, rich);
        let rich_again = engine
            .record_clipboard_formats("same", "Editor", 300, html.clone())
            .unwrap();
        assert_eq!(rich, rich_again);
        let rtf_only = engine
            .record_clipboard_formats("", "Editor", 400, rtf.clone())
            .unwrap();
        let files_id = engine
            .record_clipboard_formats("same", "Explorer", 450, files.clone())
            .unwrap();
        let favorite = engine
            .save_prompt_formats_in_category("same", "Editor", "foo", 500, html.clone())
            .unwrap();
        assert_eq!(engine.store.chains[&favorite].versions[0].formats, html);
        assert_eq!(engine.store.chains[&rtf_only].versions[0].formats, rtf);
        assert_eq!(engine.store.chains[&files_id].versions[0].formats, files);
        assert!(engine.set_favorite_category(&files_id, "files", 600));
        assert_eq!(engine.store.chains[&files_id].versions[0].formats, files);
        let raw = history_from(engine.store.chains.values().map(|c| c.as_ref()));
        assert_eq!(ranking::group(&raw).len(), 4);
    }

    #[test]
    fn isolated_clip_formats_sticky_and_label_survive_dedup_and_prune() {
        let mut engine = Engine::new(Store::in_memory(BTreeMap::new()));
        let sticky_id = engine.record_clipboard("same", "editor", 100).unwrap();
        let mut sticky = (*engine.store.chains[&sticky_id]).clone();
        sticky.versions[0].sticky_at = 123;
        sticky.versions[0].label = "自定义".into();
        let mut duplicate = sticky.clone();
        duplicate.id = super::id();
        duplicate.versions[0].id = super::id();
        duplicate.versions[0].sticky_at = 0;
        duplicate.versions[0].label.clear();
        duplicate.versions[0].seen_at = 200;
        engine.store.upsert(sticky.clone());
        engine.store.upsert(duplicate.clone());
        let raw = history_from(engine.store.chains.values().map(|c| c.as_ref()));
        let groups = ranking::group(&raw);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].chain, sticky_id.as_str());
        assert_eq!(groups[0].snapshot.sticky_at, 123);
        assert_eq!(groups[0].snapshot.label, "自定义");
        engine.prune(1, 1, 2 * 86400 * TICKS_PER_SEC);
        assert_eq!(engine.store.chains.len(), 1);
        assert!(engine.store.chains.contains_key(&sticky_id));
    }

    fn sample_img(sha: &str, path: &str) -> ImageMeta {
        ImageMeta {
            sha256: sha.into(),
            width: 1280,
            height: 720,
            byte_size: 65_536,
            format: "png".into(),
            source_path: path.into(),
        }
    }

    #[test]
    fn move_to_top_reorders_history_while_preserving_favorites_tab_order() {
        let mut engine = Engine::new(Store::in_memory(BTreeMap::new()));
        let fav_old = engine
            .save_prompt_in_category("第一条收藏", "Code.exe", "常用", 100)
            .unwrap();
        let fav_new = engine
            .save_prompt_in_category("第二条收藏", "Code.exe", "常用", 200)
            .unwrap();
        let clip = engine
            .record_clipboard("最近剪贴板", "浏览器", 300)
            .unwrap();

        // Legacy `record_use` increments `use_count` without altering order anywhere.
        assert!(engine.record_use(&fav_old));
        assert!(!engine.record_use(&clip));
        assert_eq!(engine.store.chains[&fav_old].use_count, 1);
        assert_eq!(engine.store.chains[&fav_old].last_used_at, 0);

        // Using a pinned favorite with `bump_order = true` moves it to the top of `全部` / `recommendations`,
        // while `group_favorites` (`收藏` tab) strictly keeps `fav_new` ahead of `fav_old`.
        assert!(engine.mark_item_used(&fav_old, true, 500));
        assert_eq!(engine.store.chains[&fav_old].use_count, 2);
        assert_eq!(engine.store.chains[&fav_old].versions[0].seen_at, 100);

        let raw = history_from(engine.store.chains.values().map(|c| c.as_ref()));
        let all_grouped = ranking::group(&raw);
        assert_eq!(all_grouped[0].chain, fav_old.as_str());
        assert_eq!(all_grouped[1].chain, clip.as_str());
        assert_eq!(all_grouped[2].chain, fav_new.as_str());

        let recs = ranking::recommendations(&raw, 500);
        assert_eq!(recs[0].item.chain, fav_old.as_str());

        let fav_items: Vec<Item> = raw.iter().filter(|i| i.pinned).cloned().collect();
        let fav_grouped = ranking::group_favorites(fav_items);
        assert_eq!(fav_grouped[0].chain, fav_new.as_str());
        assert_eq!(fav_grouped[1].chain, fav_old.as_str());

        // Using a non-pinned item with `bump_order = true` moves it to top and updates `updated_at` for prune.
        assert!(!engine.mark_item_used(&clip, false, 600));
        assert!(engine.mark_item_used(&clip, true, 700));
        assert_eq!(engine.store.chains[&clip].updated_at, 700);
        assert_eq!(engine.store.chains[&clip].versions[0].seen_at, 300);

        let raw = history_from(engine.store.chains.values().map(|c| c.as_ref()));
        assert_eq!(ranking::group(&raw)[0].chain, clip.as_str());

        // Explicit `bump_to_top` with `include_favorites_tab = true` also reorders inside `收藏`.
        assert!(engine.bump_to_top(&fav_old, true, 900));
        let raw = history_from(engine.store.chains.values().map(|c| c.as_ref()));
        let fav_items: Vec<Item> = raw.iter().filter(|i| i.pinned).cloned().collect();
        let fav_grouped = ranking::group_favorites(fav_items);
        assert_eq!(fav_grouped[0].chain, fav_old.as_str());
        assert_eq!(fav_grouped[1].chain, fav_new.as_str());
    }

    #[test]
    fn clipboard_images_dedup_by_sha256_and_distinct_images_never_merge_in_ranking() {
        let mut engine = Engine::new(Store::in_memory(BTreeMap::new()));
        let desc = "[图片 1280×720 PNG]";
        let c1 = engine
            .record_clipboard_image(sample_img("1111aaaa", "C:\\a.png"), desc, "画图", 100)
            .unwrap();
        let c2 = engine
            .record_clipboard_image(sample_img("2222bbbb", ""), desc, "画图", 200)
            .unwrap();
        let c_text = engine.record_clipboard(desc, "画图", 250).unwrap();
        assert_ne!(c1, c2);
        assert_ne!(c1, c_text);

        // Distinct images with identical description text and plain text with identical string stay separate.
        let raw = history_from(engine.store.chains.values().map(|c| c.as_ref()));
        let grouped = ranking::group(&raw);
        assert_eq!(grouped.len(), 3);
        assert_eq!(grouped[0].chain, c_text.as_str());
        assert_eq!(grouped[1].chain, c2.as_str());
        assert_eq!(grouped[2].chain, c1.as_str());

        // Re-copying `1111aaaa` without a source_path preserves `C:\a.png` and bumps it to top.
        let c1_again = engine
            .record_clipboard_image(sample_img("1111aaaa", ""), desc, "资源管理器", 400)
            .unwrap();
        assert_eq!(c1_again, c1);
        let stored = &engine.store.chains[&c1];
        assert_eq!(stored.updated_at, 400);
        assert_eq!(stored.last_used_at, 400);
        assert_eq!(stored.title, "资源管理器");
        assert_eq!(
            stored.versions[0].image.as_ref().unwrap().source_path,
            "C:\\a.png"
        );

        // Re-copying `1111aaaa` with a newer source_path updates `source_path`.
        engine.record_clipboard_image(
            sample_img("1111aaaa", "D:\\latest.png"),
            desc,
            "资源管理器",
            500,
        );
        assert_eq!(
            engine.store.chains[&c1].versions[0]
                .image
                .as_ref()
                .unwrap()
                .source_path,
            "D:\\latest.png"
        );

        let refs = engine.referenced_images();
        assert_eq!(refs.len(), 2);
        assert!(refs.contains("1111aaaa"));
        assert!(refs.contains("2222bbbb"));
    }
}
