use super::{core::Item, image_meta_matches};
use regex::{Regex, RegexBuilder};
use std::sync::Arc;

pub(super) const FIELDS: [&str; 6] = ["全部字段", "正文", "应用", "标题", "描述", "分类"];
pub(super) const MODES: [&str; 3] = ["包含文字", "通配符", "正则表达式"];

pub(super) fn split(query: &str) -> (usize, usize, &str) {
    let mut rest = query;
    let mut field = 0;
    let mut mode = 0;
    for _ in 0..2 {
        let Some((prefix, tail)) = rest.split_once([':', '：']) else {
            break;
        };
        match prefix {
            "正文" | "text" => field = 1,
            "应用" | "app" => field = 2,
            "标题" | "title" => field = 3,
            "描述" | "label" => field = 4,
            "分类" | "group" => field = 5,
            "通配" | "glob" => mode = 1,
            "正则" | "re" => mode = 2,
            _ => break,
        }
        rest = tail;
    }
    (field, mode, rest)
}

pub(super) fn build(field: usize, mode: usize, pattern: &str) -> String {
    let prefix = if field == 0 {
        String::new()
    } else {
        format!("{}:", FIELDS[field])
    };
    format!("{prefix}{}{pattern}", ["", "通配:", "正则:"][mode])
}

pub(super) struct Filter {
    field: usize,
    text: String,
    regex: Option<Regex>,
}
impl Filter {
    pub(super) fn parse(query: &str) -> Result<Self, String> {
        let (field, mode, pattern) = split(query);
        let regex = if mode == 0 {
            None
        } else {
            let pattern = if mode == 1 {
                regex::escape(pattern)
                    .replace(r"\*", ".*")
                    .replace(r"\?", ".")
            } else {
                pattern.to_string()
            };
            Some(
                RegexBuilder::new(&pattern)
                    .case_insensitive(true)
                    .dot_matches_new_line(true)
                    .size_limit(2 * 1024 * 1024)
                    .build()
                    .map_err(|_| "正则表达式无效或过于复杂".to_owned())?,
            )
        };
        Ok(Self {
            field,
            text: pattern.to_lowercase(),
            regex,
        })
    }
    pub(super) fn matches(&self, item: &Item, lower: Option<&[Arc<str>; 3]>) -> bool {
        let s = &item.snapshot;
        let contains = |value: &str, idx: usize| {
            if let Some(re) = &self.regex {
                return re.is_match(value);
            }
            if let Some(key) = lower.and_then(|keys| keys.get(idx)) {
                key.contains(&self.text)
            } else {
                value.to_lowercase().contains(&self.text)
            }
        };
        let fields = [
            s.text.as_ref(),
            &s.app,
            &s.title,
            &s.label,
            item.category.as_str(),
        ];
        if self.field != 0 {
            return contains(fields[self.field - 1], self.field - 1);
        }
        fields.iter().enumerate().any(|(i, v)| contains(v, i))
            || if self.regex.is_none() {
                image_meta_matches(&s.image, &self.text)
            } else {
                s.image.as_ref().is_some_and(|im| {
                    contains(&super::format_image_badge(im), 5) || contains(&im.source_path, 5)
                })
            }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use global_undo::core::Snapshot;
    #[test]
    fn search_chinese_text_field_glob_and_regex() {
        let item = Item {
            snapshot: Snapshot {
                text: "ABcd\n第二行".into(),
                app: "Word.exe".into(),
                title: "样稿".into(),
                label: "示例 42".into(),
                ..Default::default()
            }
            .into(),
            category: "项目/文稿".into(),
            ..Default::default()
        };
        for s in [
            "ABCD",
            "应用:通配:w?rd*",
            "正文:正则:^abc.*第二",
            "分类：文稿",
            "label:42",
            "re:标题:^样稿$",
        ] {
            assert!(Filter::parse(s).unwrap().matches(&item, None), "{s}");
        }
        assert!(!Filter::parse("正文:Word").unwrap().matches(&item, None));
        assert!(Filter::parse("正则:(").is_err());
        assert_eq!(split("https://example.com"), (0, 0, "https://example.com"));
    }
}
