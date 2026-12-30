use global_undo::{
    backend::History,
    core::{self, ranking, store::Store, Item},
    native_ui::{d2d::NativeCanvas, layout, theme, MainState, RecordRow, Rgb8Pixel},
};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{self, Seek, Write},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Component, Path, PathBuf},
};
use unicode_segmentation::UnicodeSegmentation;
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_DELETE_ON_CLOSE, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_SHARE_READ,
};

type Result<T> = std::result::Result<T, &'static str>;
const WIDTH: u32 = 316;
const HEIGHT: u32 = 424;

fn regular_file(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    Ok(file)
}

fn fixture(path: &Path) -> Result<File> {
    let path = std::path::absolute(path).map_err(|_| "样本目录路径无效")?;
    if path.components().any(|p| p == Component::ParentDir) {
        return Err("样本目录路径不可包含上级目录跳转");
    }
    for dir in path.ancestors().filter(|p| p.has_root()) {
        let m = fs::symlink_metadata(dir).map_err(|_| "无法核验样本目录")?;
        if !m.is_dir() || m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return Err("样本目录路径须由普通目录组成");
        }
    }
    if path
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("Data"))
    {
        return Err("样本目录不能是 Data");
    }
    for entry in fs::read_dir(&path).map_err(|_| "无法读取样本目录")? {
        let entry = entry.map_err(|_| "无法读取样本目录项")?;
        if entry.file_name().eq_ignore_ascii_case("Data")
            || entry
                .path()
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        {
            return Err("样本目录不能包含 Data 或可执行程序");
        }
    }
    regular_file(&path.join(".group-fixture")).map_err(|_| "缺少普通样本标记文件")?;
    regular_file(&path.join("records.dat")).map_err(|_| "缺少普通样本日志文件")
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        // 目录由本次运行创建。损坏日志可能留下 Store 的备份，仅清理直接产生的文件。
        if let Ok(entries) = fs::read_dir(&self.0) {
            for entry in entries.flatten() {
                let _ = fs::remove_file(entry.path());
            }
        }
        let _ = fs::remove_dir(&self.0);
    }
}

fn file_digest(file: &mut File) -> io::Result<(u64, [u8; 32])> {
    file.rewind()?;
    let mut digest = Sha256::new();
    let size = io::copy(file, &mut digest)?;
    Ok((size, digest.finalize().into()))
}

fn load(mut source: File) -> Result<Store> {
    let original = file_digest(&mut source).map_err(|_| "无法核验样本日志")?;
    source.rewind().map_err(|_| "无法重读样本日志")?;
    let scratch_dir = std::env::temp_dir().join(format!("globalundo-group-fixture-{}", core::id()));
    fs::create_dir(&scratch_dir).map_err(|_| "无法创建隔离目录")?;
    let scratch = Scratch(scratch_dir);
    let path = scratch.0.join("records.dat");
    {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|_| "无法创建隔离副本")?;
        io::copy(&mut source, &mut file).map_err(|_| "无法复制样本日志")?;
        file.flush().map_err(|_| "无法写入隔离副本")?;
    }
    // 普通读取会共享删除。这个句柄拒绝其他写入和重命名，关闭时删除副本。
    let mut copy = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(&path)
        .map_err(|_| "无法只读锁定隔离副本")?;
    if original != file_digest(&mut copy).map_err(|_| "无法核验隔离副本")? {
        return Err("隔离副本与样本不一致");
    }
    let store = Store::open(&path).map_err(|_| "日志无法以完整状态只读打开")?;
    if store.was_repaired()
        || store.file_bytes() != original.0
        || original != file_digest(&mut copy).map_err(|_| "无法复核隔离副本")?
        || original != file_digest(&mut source).map_err(|_| "无法复核样本日志")?
    {
        return Err("日志需要修复或内容发生变化");
    }
    Ok(store)
}

fn hash_item(item: &Item) -> [u8; 32] {
    // 包含正文、标识、顺序键及全部元数据。成员另行统计，避免折叠改变摘要含义。
    let fields = (
        &*item.snapshot,
        item.chain.as_str(),
        item.field_key.as_str(),
        item.recovered,
        item.pinned,
        item.use_count,
        item.last_used_at,
        item.category.as_str(),
    );
    Sha256::digest(serde_json::to_vec(&fields).expect("记录可序列化")).into()
}

fn hash_rows(items: impl Iterator<Item = [u8; 32]>) -> String {
    let mut digest = Sha256::new();
    for hash in items {
        digest.update(hash);
    }
    format!("{:x}", digest.finalize())
}

fn flatten(item: &Item, output: &mut Vec<[u8; 32]>) {
    if item.members.is_empty() {
        output.push(hash_item(item));
    } else {
        for member in &item.members {
            flatten(member, output);
        }
    }
}

fn excerpt(text: &str, limit: usize, tail: bool) -> String {
    let shorter = text.graphemes(true).nth(limit).is_some();
    if !shorter {
        return text.to_owned();
    }
    if tail {
        let start = text.grapheme_indices(true).rev().nth(limit - 1).unwrap().0;
        format!("…{}", &text[start..])
    } else {
        let end = text.grapheme_indices(true).nth(limit).unwrap().0;
        format!("{}…", &text[..end])
    }
}

// 跟随 App::build_preview 的非错字、非图片正文路径。
fn preview(item: &Item) -> String {
    let s = &item.snapshot;
    let normalized = s.text.replace("\r\n", "\n").replace('\r', "\n");
    let mut rest = normalized.as_str();
    while let Some((line, after)) = rest.split_once('\n') {
        if !line.trim().is_empty() {
            break;
        }
        rest = after;
    }
    let clean = if rest.trim().is_empty() { "" } else { rest };
    let body = if clean.is_empty() && s.formats.is_some() {
        "富文本"
    } else if clean.is_empty() && !s.text.is_empty() {
        if s.text.chars().all(|c| matches!(c, '\r' | '\n')) {
            "〔换行〕"
        } else {
            "〔空白字符〕"
        }
    } else {
        clean
    };
    let mut preview = if ranking::deleted_line_break(s) {
        format!(
            "{}〔删除换行〕{}",
            excerpt(&s.context_before, 18, true),
            excerpt(&s.context_after, 18, false)
        )
    } else {
        excerpt(body, 300, false)
    };
    if !s.label.is_empty() && s.label.trim() != body.trim() {
        preview = format!("{}\n{preview}", excerpt(&s.label, 80, false));
    }
    if s.sticky_at > 0 {
        preview = format!("置顶 · {preview}");
    }
    let trimmed = preview.trim_end_matches([
        '。', '！', '？', '；', '：', '，', '、', '”', '’', '」', '』', '）', '】', '》',
    ]);
    let mut end = trimmed.grapheme_indices(true).rev();
    let han = |cluster: &str| {
        let mut chars = cluster.chars();
        chars.next().is_some_and(|c| {
            matches!(c, '\u{3400}'..='\u{4DBF}' | '\u{4E00}'..='\u{9FFF}'
                | '\u{F900}'..='\u{FAFF}' | '\u{20000}'..='\u{2FFFF}' | '\u{30000}'..='\u{323AF}')
        }) && chars.all(|c| matches!(c, '\u{FE00}'..='\u{FE0F}' | '\u{E0100}'..='\u{E01EF}'))
    };
    if let (Some((_, c)), Some((_, b)), Some((start, a))) = (end.next(), end.next(), end.next()) {
        if [a, b, c].into_iter().all(han) {
            return format!(
                "{}{a}\u{2060}{b}\u{2060}{c}{}",
                &preview[..start],
                &preview[trimmed.len()..]
            );
        }
    }
    preview
}

fn body_pixels(canvas: &mut NativeCanvas, item: &Item) -> Result<Vec<Rgb8Pixel>> {
    let row = RecordRow {
        key: "fixture".into(),
        body: preview(item),
        preview_lines: 2,
        ..Default::default()
    };
    let row_h = layout::row_height(&row);
    let state = MainState {
        rows: vec![row],
        list_total_h: row_h,
        reduce_motion: true,
        ..Default::default()
    };
    canvas
        .render_main(&state, WIDTH, HEIGHT, 1.0)
        .map_err(|_| "票面离屏渲染失败")?;
    let list = layout::list_viewport_rect(&state, WIDTH as f32, HEIGHT as f32);
    let body_x = (list.x + 2.0 + theme::BODY_START).floor() as usize;
    let body_y = (list.y + 1.0 + theme::BODY_TOP).floor() as usize;
    let end_x = (list.x + list.w - 2.0 - 8.0).ceil() as usize;
    let end_y =
        (list.y + 1.0 + row_h - theme::ROW_SPACING - theme::FOOTER_SPACE - 2.0).ceil() as usize;
    let pixels = canvas.pixels_rgb8();
    if pixels.len() != (WIDTH * HEIGHT) as usize {
        return Err("离屏像素长度异常");
    }
    let (lines, _) = pixels.as_chunks::<{ WIDTH as usize }>();
    Ok(lines
        .iter()
        .skip(body_y)
        .take(end_y - body_y)
        .flat_map(|line| line[body_x..end_x].iter().copied())
        .collect())
}

#[derive(Default)]
struct GroupStats {
    groups: usize,
    tickets: usize,
    leaves: Vec<[u8; 32]>,
    exact_extra: usize,
    normalized_extra: usize,
    adjacent: usize,
    equal_pixels_equal_text: usize,
    equal_pixels_different_text: usize,
}

impl GroupStats {
    fn add_group<'a>(
        &mut self,
        rows: impl Iterator<Item = &'a Item>,
        canvas: &mut NativeCanvas,
    ) -> Result<()> {
        self.groups += 1;
        let mut exact = HashSet::new();
        let mut normalized = HashSet::new();
        let mut previous = None;
        let mut previous_pixels = None;
        for item in rows {
            let s = &item.snapshot;
            self.tickets += 1;
            flatten(item, &mut self.leaves);
            if s.image.is_none() && !item.pinned && s.sticky_at <= 0 && !s.text.trim().is_empty() {
                self.exact_extra += usize::from(!exact.insert(s.text.as_ref()));
                let clean = s.text.trim().replace("\r\n", "\n").replace('\r', "\n");
                self.normalized_extra += usize::from(!normalized.insert(clean));
            }
            if s.image.is_some() {
                previous = None;
                previous_pixels = None;
                continue;
            }
            if let Some(prior) = previous {
                self.adjacent += 1;
                let prior_pixels = match previous_pixels.take() {
                    Some(pixels) => pixels,
                    None => body_pixels(canvas, prior)?,
                };
                let pixels = body_pixels(canvas, item)?;
                if prior_pixels == pixels {
                    if prior.snapshot.text == s.text {
                        self.equal_pixels_equal_text += 1;
                    } else {
                        self.equal_pixels_different_text += 1;
                    }
                }
                previous_pixels = Some(pixels);
            }
            previous = Some(item);
        }
        Ok(())
    }

    fn print(mut self) {
        self.leaves.sort_unstable();
        println!("groups={}", self.groups);
        println!("group_tickets={}", self.tickets);
        println!("group_member_originals={}", self.leaves.len());
        println!(
            "group_member_originals_sorted_sha256={}",
            hash_rows(self.leaves.into_iter())
        );
        println!("group_exact_extra={}", self.exact_extra);
        println!("group_normalized_extra={}", self.normalized_extra);
        println!("adjacent_text_pairs={}", self.adjacent);
        println!(
            "same_body_pixels_pairs={}",
            self.equal_pixels_equal_text + self.equal_pixels_different_text
        );
        println!(
            "same_body_pixels_same_full_text_pairs={}",
            self.equal_pixels_equal_text
        );
        println!(
            "same_body_pixels_different_full_text_pairs={}",
            self.equal_pixels_different_text
        );
    }
}

fn run() -> Result<()> {
    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    let [dir] = args.as_slice() else {
        return Err("用法：verify_group_dedup <显式样本目录>");
    };
    let store = load(fixture(Path::new(dir))?)?;
    let raw = core::history_from(store.chains.values().map(|chain| chain.as_ref()));
    let now = raw.iter().map(Item::active_at).max().unwrap_or(0);
    let history = History::new(raw.into(), now);
    let originals = history.originals();
    let mut group_inputs = Vec::new();
    let mut group_input_tickets = 0;
    let mut stats = GroupStats::default();
    let mut canvas = NativeCanvas::new().map_err(|_| "无法初始化离屏渲染")?;
    for group in &history.groups {
        group_input_tickets += group.rows.len();
        for row in &group.rows {
            flatten(row, &mut group_inputs);
        }
        stats.add_group(
            history.grouped_rows(group).iter().map(|row| row.as_ref()),
            &mut canvas,
        )?;
    }
    group_inputs.sort_unstable();

    println!(
        "raw_versions={}",
        store
            .chains
            .values()
            .map(|chain| chain.versions.len())
            .sum::<usize>()
    );
    println!(
        "raw_chains_ordered_sha256={}",
        hash_rows(store.chains.values().map(|chain| {
            Sha256::digest(serde_json::to_vec(chain).expect("历史链可序列化")).into()
        }))
    );
    println!("all_originals={}", originals.len());
    println!(
        "all_originals_ordered_sha256={}",
        hash_rows(originals.iter().map(hash_item))
    );
    println!("group_input_tickets={group_input_tickets}");
    println!("group_input_member_originals={}", group_inputs.len());
    println!(
        "group_input_member_originals_sorted_sha256={}",
        hash_rows(group_inputs.into_iter())
    );
    stats.print();
    Ok(())
}

fn main() {
    if let Err(err) = run() {
        eprintln!("{err}");
        std::process::exit(1);
    }
}
