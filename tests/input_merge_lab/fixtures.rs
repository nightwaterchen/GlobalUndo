use super::{event, Case};
use global_undo::core::{KIND_DELETION as D, KIND_INPUT as I};

// 预期全文是逐条给出的常量。不要用回放器生成预期。
pub(super) fn cases() -> Vec<Case> {
    let mut cases = vec![];
    let edits = [
        (
            "等长改词",
            "周五去展馆门口集合",
            "周五去",
            "展馆",
            "门口集合",
            "周五去食堂门口集合",
            true,
        ),
        (
            "缩短词组",
            "明天在图书馆门口见面",
            "明天在",
            "图书馆",
            "门口见面",
            "明天在餐厅门口见面",
            true,
        ),
        (
            "标点",
            "收到，请按时回信。",
            "收到",
            "，",
            "请按时回信。",
            "收到！请按时回信。",
            true,
        ),
        (
            "组合音标",
            "send cafe\u{301} today",
            "send caf",
            "e\u{301}",
            " today",
            "send café today",
            true,
        ),
        (
            "组合表情",
            "请把👩‍💻放在段落末尾",
            "请把",
            "👩‍💻",
            "放在段落末尾",
            "请把🧑‍🔧放在段落末尾",
            true,
        ),
        (
            "混排",
            "请复核 Rust demo 草稿",
            "请复核 ",
            "Rust",
            " demo 草稿",
            "请复核 Slint demo 草稿",
            true,
        ),
        (
            "拼音候选",
            "请将 gongdan 转给同事",
            "请将 ",
            "gongdan",
            " 转给同事",
            "请将 工单 转给同事",
            true,
        ),
        (
            "金额",
            "周五支付总计100元整",
            "周五支付总计",
            "100",
            "元整",
            "周五支付总计900元整",
            false,
        ),
        (
            "全角编号",
            "请核实物料品号１２后签字",
            "请核实物料品号",
            "１２",
            "后签字",
            "请核实物料品号３６后签字",
            false,
        ),
        (
            "换行",
            "周五复查\n签字后留档",
            "周五复查",
            "\n",
            "签字后留档",
            "周五复查并签字后留档",
            false,
        ),
        (
            "整段重写",
            "会议决定同意开展春季安全检查，请归档。",
            "会议决定",
            "同意开展春季安全检查",
            "，请归档。",
            "会议决定终止试验，请归档。",
            false,
        ),
    ];
    for ms in [
        3999, 4000, 4001, 299999, 300000, 300001, 899999, 900000, 900001, 1200000, 2400000,
        3599999, 3600000, 3600001,
    ] {
        for (label, first, left, deleted, right, last, local) in edits {
            assert_eq!(first, format!("{left}{deleted}{right}"));
            for rename in [false, true] {
                let mut d = event("d", D, deleted, left, right, ms);
                let mut b = event("b", I, last, "", "", ms);
                if rename {
                    d.snapshot.title = "新工单".into();
                    b.snapshot.title = "新工单".into();
                }
                let merge = local && ms <= 3_600_000;
                cases.push(Case {
                    name: format!(
                        "{label}-{}-{ms}ms",
                        if rename { "改标题" } else { "原标题" }
                    ),
                    raw: vec![event("a", I, first, "", "", 0), d, b],
                    together: if merge {
                        vec![vec!["a", "d", "b"]]
                    } else {
                        vec![vec!["a"], vec!["d"], vec!["b"]]
                    },
                    heads: if merge {
                        vec![last]
                    } else {
                        vec![first, deleted, last]
                    },
                });
            }
        }
        let first = "一起去公园看展览";
        for (label, left, right, last) in [
            ("句首", "", "一起去公园看展览", "周末一起去公园看展览"),
            ("句中", "一起", "去公园看展览", "一起周末去公园看展览"),
            ("句末", "一起去公园看展览", "", "一起去公园看展览周末"),
        ] {
            let merge = ms <= 3_600_000;
            cases.push(Case {
                name: format!("补字-{label}-{ms}ms"),
                raw: vec![
                    event("a", I, first, "", "", 0),
                    event("b", I, "周末", left, right, ms),
                ],
                together: if merge {
                    vec![vec!["a", "b"]]
                } else {
                    vec![vec!["a"], vec!["b"]]
                },
                heads: if merge {
                    vec![last]
                } else {
                    vec![first, "周末"]
                },
            });
        }
    }
    let first = "明天在图书馆门口见面";
    let last = "明天在餐厅门口见面";
    let a = || event("a", I, first, "", "", 0);
    let d = || event("d", D, "图书馆", "明天在", "门口见面", 1_200_000);
    let b = || event("b", I, last, "", "", 1_200_000);
    for label in [
        "换字段",
        "换应用",
        "字段标签不同",
        "无字段标识",
        "置顶",
        "标注",
        "收藏",
        "已找回",
        "位置冲突",
        "半个上下文",
    ] {
        let (mut x, mut y, mut z) = (a(), d(), b());
        match label {
            "换字段" => {
                y.field_key = "second".into();
                z.field_key = "second".into();
            }
            "换应用" => {
                y.snapshot.app = "mail.exe".into();
                z.snapshot.app = "mail.exe".into();
            }
            "字段标签不同" => {
                y.snapshot.field = "收件人".into();
                z.snapshot.field = "收件人".into();
            }
            "无字段标识" => {
                for r in [&mut x, &mut y, &mut z] {
                    r.field_key = "".into();
                }
            }
            "置顶" => x.snapshot.sticky_at = x.snapshot.seen_at,
            "标注" => x.snapshot.label = "保留".into(),
            "收藏" => x.pinned = true,
            "已找回" => x.recovered = true,
            "位置冲突" => y.snapshot.context_before = "明天去".into(),
            "半个上下文" => y.snapshot.context_after.clear(),
            _ => unreachable!(),
        }
        cases.push(Case {
            name: format!("有局部删除-{label}"),
            raw: vec![x, y, z],
            together: vec![vec!["a"], vec!["d"], vec!["b"]],
            heads: vec![first, "图书馆", last],
        });
    }
    let mut other = event("x", I, "另一个页面的草稿", "", "", 1000);
    other.snapshot.title = "临时切换".into();
    let p = event("p", I, "准时", "明天在图书馆门口", "见面", 1_210_000);
    cases.push(Case {
        name: "临时切走后回到原稿".into(),
        raw: vec![a(), other, p.clone()],
        together: vec![vec!["a", "p"], vec!["x"]],
        heads: vec!["明天在图书馆门口准时见面", "另一个页面的草稿"],
    });
    cases.push(Case {
        name: "纯删除".into(),
        raw: vec![a(), d()],
        together: vec![vec!["a"], vec!["d"]],
        heads: vec![first, "图书馆"],
    });
    cases.push(Case {
        name: "清空后仅有像续写的残片".into(),
        raw: vec![a(), event("d", D, first, "", "", 3000), p],
        together: vec![vec!["a", "d"], vec!["p"]],
        heads: vec![first, "准时"],
    });
    cases.push(Case {
        name: "改词后再补字".into(),
        raw: vec![
            a(),
            d(),
            b(),
            event("p", I, "准时", "明天在餐厅门口", "见面", 2_420_000),
        ],
        together: vec![vec!["a", "d", "b", "p"]],
        heads: vec!["明天在餐厅门口准时见面"],
    });
    cases.push(Case {
        name: "改词后仅收到局部替换".into(),
        raw: vec![
            a(),
            d(),
            event("p", I, "餐厅", "明天在", "门口见面", 1_200_200),
        ],
        together: vec![vec!["a", "d", "p"]],
        heads: vec![last],
    });
    cases.push(Case {
        name: "整点两侧".into(),
        raw: vec![
            event("a", I, first, "", "", 3_599_900),
            event("b", I, "准时", "明天在图书馆门口", "见面", 3_600_100),
        ],
        together: vec![vec!["a", "b"]],
        heads: vec!["明天在图书馆门口准时见面"],
    });
    cases.extend(super::challenge::challenges());
    cases.push(Case {
        name: "普通词中保留相同汉字数码".into(),
        raw: vec![
            event("a", I, "明天一起去看展览", "", "", 0),
            event("d", D, "一起", "明天", "去看展览", 1_380_000),
            event("b", I, "明天一同去看展览", "", "", 1_380_000),
        ],
        together: vec![vec!["a", "d", "b"]],
        heads: vec!["明天一同去看展览"],
    });
    // 第二轮留出反例。即使有局部删除，也要保留不同的金额。
    for (name, before, old, after, revised) in [
        (
            "中文大写金额",
            "本次付款金额为壹佰元整",
            "壹",
            "佰元整",
            "本次付款金额为玖佰元整",
        ),
        (
            "中文小写金额",
            "本次付款金额为一百元整",
            "一",
            "百元整",
            "本次付款金额为九百元整",
        ),
    ] {
        cases.push(Case {
            name: name.into(),
            raw: vec![
                event("a", I, before, "", "", 0),
                event("d", D, old, "本次付款金额为", after, 1_380_000),
                event("b", I, revised, "", "", 1_380_000),
            ],
            together: vec![vec!["a"], vec!["d"], vec!["b"]],
            heads: vec![before, old, revised],
        });
    }
    for mark in ["已标注", "已收藏", "已置顶"] {
        let mut between = event("x", I, "单独的保留项", "", "", 300_000);
        match mark {
            "已标注" => between.snapshot.label = "保留".into(),
            "已收藏" => between.pinned = true,
            _ => between.snapshot.sticky_at = between.snapshot.seen_at,
        }
        cases.push(Case {
            name: format!("中间出现{mark}项目"),
            raw: vec![a(), between, d(), b()],
            together: vec![vec!["a"], vec!["x"], vec!["d"], vec!["b"]],
            heads: vec![first, "单独的保留项", "图书馆", last],
        });
    }
    // 长暂停后只改一字，保留文字太少，单列。
    cases.push(Case {
        name: "短句不足以唯一认稿".into(),
        raw: vec![
            event("a", I, "去食堂", "", "", 0),
            event("d", D, "堂", "去食", "", 1_380_000),
            event("b", I, "去食品店", "", "", 1_380_000),
        ],
        together: vec![vec!["a"], vec!["d"], vec!["b"]],
        heads: vec!["去食堂", "堂", "去食品店"],
    });
    cases
}
