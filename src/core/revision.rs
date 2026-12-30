//! 用改动本身及紧邻的字段名保护决策和人员变更。普通同稿改词仍按原规则处理。
use super::diff;

pub fn separate_drafts(before: &str, after: &str) -> bool {
    let (start, old_end, new_end) = diff::quick_utf8(before, after);
    separate_edit(
        &before[..start],
        &before[start..old_end],
        &after[start..new_end],
        &before[old_end..],
    )
}

pub(crate) fn separate_edit(left: &str, old: &str, new: &str, right: &str) -> bool {
    if old == new {
        return false;
    }
    let removed = old.trim();
    let added = new.trim();
    // 同意 ↔ 不同意、已通过 ↔ 未通过。单纯在句末输入“不”时先不要切断续写。
    const NEGATION: [&str; 11] = [
        "不", "未", "无", "非", "没", "没有", "不得", "禁止", "不予", "不能", "暂不",
    ];
    if NEGATION.contains(&removed) != NEGATION.contains(&added) {
        return (!removed.is_empty() && !added.is_empty()) || !right.trim_start().is_empty();
    }
    if removed.is_empty()
        || added.is_empty()
        || !removed
            .chars()
            .chain(added.chars())
            .any(char::is_alphanumeric)
    {
        return false;
    }
    // 快速路径只检测改动的字词，避免同句中别处有“批准”就把后续标点也拆开。
    const DECISIONS: &[&str] = &[
        "批准", "同意", "通过", "准许", "允许", "许可", "接受", "确认", "支持", "启用", "开放",
        "继续", "保留", "生效", "终止", "否决", "拒绝", "驳回", "禁止", "取消", "反对", "撤销",
        "暂停", "停用", "禁用", "关闭", "失效", "作废", "退回",
    ];
    if DECISIONS
        .iter()
        .any(|word| removed.contains(word) || added.contains(word))
    {
        return true;
    }
    // 前缀或后缀未变化时，差分可能只给出“启→禁”“批→核”等局部字。
    if removed.chars().count() <= 4
        && added.chars().count() <= 4
        && DECISIONS.iter().any(|word| {
            let at = word.chars().next().unwrap().len_utf8();
            let (first, last) = word.split_at(at);
            (right.starts_with(last) && (removed.ends_with(first) || added.ends_with(first)))
                || (left.ends_with(first) && (removed.starts_with(last) || added.starts_with(last)))
        })
    {
        return true;
    }
    let prefix = left.trim_end_matches([' ', '：', ':', '为', '是', '由', '的']);
    if ["结论", "决议", "决定", "结果", "状态", "意见", "权限"]
        .iter()
        .any(|key| prefix.ends_with(key))
    {
        return true;
    }
    let suffix = right.trim_start_matches([' ', '，', ',', '。', '、']);
    let role = [
        "负责人",
        "经办人",
        "审批人",
        "收件人",
        "签署人",
        "联系人",
        "申请人",
        "承办人",
        "责任人",
        "指定",
        "指派",
        "委托",
    ];
    // 同姓或同名只变一两个字时，未改部分还在左右上下文中。
    let mut context = prefix;
    for _ in 0..=3 {
        if role.iter().any(|tag| context.ends_with(tag)) {
            return true;
        }
        let Some(ch) = context.chars().next_back().filter(|ch| ch.is_alphabetic()) else {
            break;
        };
        context = &context[..context.len() - ch.len_utf8()];
    }
    let mut context = suffix;
    for _ in 0..=3 {
        if ["负责", "担任", "作为负责人", "接手", "审批", "签字"]
            .iter()
            .any(|tag| context.starts_with(tag))
        {
            return true;
        }
        let Some(ch) = context.chars().next().filter(|ch| ch.is_alphabetic()) else {
            break;
        };
        context = &context[ch.len_utf8()..];
    }
    false
}
