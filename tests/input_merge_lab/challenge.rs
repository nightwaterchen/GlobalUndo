//! 独立反例。预期只按真实版本标识给出，不调用候选算法。
use super::{event, Case};
use global_undo::core::{Item, KIND_CLIPBOARD, KIND_DELETION, KIND_INPUT};

pub(super) fn challenges() -> Vec<Case> {
    let mut cases = Vec::new();
    let mut pair =
        |name: &str, first: &'static str, last: &'static str, change: fn(&mut Item, &mut Item)| {
            let mut a = event("a", KIND_INPUT, first, "", "", 0);
            let mut b = event("b", KIND_INPUT, last, "", "", 900);
            change(&mut a, &mut b);
            cases.push(Case {
                name: name.into(),
                raw: vec![a, b],
                together: vec![vec!["a"], vec!["b"]],
                heads: vec![first, last],
            });
        };
    pair(
        "共有开头的两份通知",
        "周五之前把北区清单发给财务。",
        "周五之前把南区排班发给前台。",
        |_, _| {},
    );
    pair(
        "标题一致的同窗双输入框",
        "验收时拍一张全景照片。",
        "验收时拍一张全景照片，附在回信里。",
        |_, b| b.field_key = "lab-secondary-field".into(),
    );
    pair(
        "同名字段来自另一个进程",
        "下周完成机房盘点。",
        "下周完成机房盘点并提交照片。",
        |_, b| b.snapshot.app = "lab-other-editor.exe".into(),
    );
    pair(
        "标题切换后文字较长但没有上下文",
        "把三号仓库的巡检记录发给当班人员",
        "把三号仓库的巡检记录发给当班人员确认",
        |_, b| b.snapshot.title = "实验：另一份工单".into(),
    );
    pair(
        "相同开头的稿件相隔超过一小时",
        "下班前整理今天收到的申请资料",
        "下班前整理今天收到的申请资料并归档",
        |_, b| {
            *b = event(
                "b",
                KIND_INPUT,
                "下班前整理今天收到的申请资料并归档",
                "",
                "",
                3_600_001,
            )
        },
    );
    pair(
        "金额小数位改写",
        "本次报价为 12.30 元，周五确认。",
        "本次报价为 12.03 元，周五确认。",
        |_, _| {},
    );
    pair(
        "全角数字改变批号",
        "待验批号：Ａ０７，送三楼。",
        "待验批号：Ａ０９，送三楼。",
        |_, _| {},
    );
    pair(
        "删掉整行后带新行重写",
        "维修记录\n更换主泵\n留档",
        "维修记录\n无需更换\n留档",
        |_, _| {},
    );
    pair(
        "主干推翻但前后框架相似",
        "会议决定：批准试运行；请归档。",
        "会议决定：终止试运行；请归档。",
        |_, _| {},
    );
    pair(
        "同毫秒内没有方向信息",
        "明天把备用钥匙交接给值班室",
        "明天把备用钥匙交接给值班室保管",
        |a, b| {
            b.snapshot.seen_at = a.snapshot.seen_at;
            b.snapshot.created_at = a.snapshot.created_at;
        },
    );
    pair(
        "置顶原稿后出现相似续写",
        "月底检查备用电源",
        "月底检查备用电源并登记",
        |a, _| a.snapshot.sticky_at = a.snapshot.seen_at,
    );
    pair(
        "收藏原稿后出现相似续写",
        "保存这份仪表巡检模板",
        "保存这份仪表巡检模板并编号",
        |a, _| {
            a.pinned = true;
            a.category = "实验收藏".into();
        },
    );
    pair(
        "恢复原稿后出现相似续写",
        "交班事项暂存",
        "交班事项暂存到桌面",
        |a, _| a.recovered = true,
    );
    pair(
        "剪贴板内容具有相同开头",
        "消耗品按共用规格登记",
        "消耗品按共用规格登记并发邮件",
        |a, _| a.snapshot.kind = KIND_CLIPBOARD,
    );
    // 两处相同的上下文都满足 24 个 UTF-16 单元的历史截断规则。
    const L: &str = "abcdefghijklmnopqrstuvwx";
    const R: &str = "ABCDEFGHIJKLMNOPQRSTUVWX";
    const PHRASE: &str = "abcdefghijklmnopqrstuvwxABCDEFGHIJKLMNOPQRSTUVWX";
    const REPEAT:&str="abcdefghijklmnopqrstuvwxABCDEFGHIJKLMNOPQRSTUVWX｜abcdefghijklmnopqrstuvwxABCDEFGHIJKLMNOPQRSTUVWX";
    cases.push(Case {
        name: "反复出现的相同左右文".into(),
        raw: vec![
            event("a", KIND_INPUT, REPEAT, "", "", 0),
            event("b", KIND_INPUT, "定稿", L, R, 1_200_000),
        ],
        together: vec![vec!["a"], vec!["b"]],
        heads: vec![REPEAT, "定稿"],
    });
    let mut other = event(
        "b",
        KIND_INPUT,
        "乙稿abcdefghijklmnopqrstuvwxABCDEFGHIJKLMNOPQRSTUVWX",
        "",
        "",
        900,
    );
    other.snapshot.title = "另一份草稿".into();
    let mut insertion = event("c", KIND_INPUT, "确认", L, R, 1_200_000);
    insertion.snapshot.title = "新标题".into();
    cases.push(Case {
        name: "同字段有两个可解释的旧版本位置".into(),
        raw: vec![event("a", KIND_INPUT, PHRASE, "", "", 0), other, insertion],
        together: vec![vec!["a"], vec!["b"], vec!["c"]],
        heads: vec![
            PHRASE,
            "乙稿abcdefghijklmnopqrstuvwxABCDEFGHIJKLMNOPQRSTUVWX",
            "确认",
        ],
    });
    // 既有规则把同文的输入与清空放在一起，但绝不能并入下一句。
    let first = "明早先去检查东边的阀门。";
    let last = "明早先去检查东边的阀门，再去取样。";
    cases.push(Case {
        name: "清空原稿后从相同开头另写".into(),
        raw: vec![
            event("a", KIND_INPUT, first, "", "", 0),
            event("d", KIND_DELETION, first, "", "", 900),
            event("b", KIND_INPUT, last, "", "", 1800),
        ],
        together: vec![vec!["a", "d"], vec!["b"]],
        heads: vec![first, last],
    });
    cases
}
