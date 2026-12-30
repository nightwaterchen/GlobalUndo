use super::{Case, History, Item};
use std::collections::BTreeSet;

// 按原始标识评分，避免仅凭总数相同就判通过。对展示顺序的比较单独处理。
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Row {
    ids: Vec<String>,
    text: String,
}

fn origins(row: &Item) -> &[Item] {
    if row.members.is_empty() {
        std::slice::from_ref(row)
    } else {
        &row.members
    }
}

fn observe(h: &History) -> [Vec<Row>; 2] {
    let mut a = Vec::new();
    let mut b = Vec::new();
    for r in h.originals() {
        assert!(r.members.is_empty());
        a.push(Row {
            ids: vec![r.snapshot.id.clone()],
            text: r.snapshot.text.to_string(),
        });
    }
    for row in h.groups.iter().flat_map(|g| h.grouped_rows(g)) {
        let mut ids = vec![];
        for m in origins(row) {
            let source = h
                .originals()
                .iter()
                .find(|r| r.snapshot.id == m.snapshot.id)
                .unwrap();
            assert_eq!(source.snapshot.text, m.snapshot.text, "原文改变");
            assert_eq!(source.chain, m.chain, "版本归属改变");
            ids.push(m.snapshot.id.clone());
        }
        ids.sort();
        b.push(Row {
            ids,
            text: row.snapshot.text.to_string(),
        });
    }
    a.sort();
    b.sort();
    [a, b]
}

#[derive(Debug, Default)]
struct Score {
    rows: usize,
    fp: BTreeSet<(usize, usize)>,
    miss: usize,
    wrong: usize,
    lost: usize,
}
impl Score {
    fn pass(&self) -> bool {
        self.fp.is_empty() && self.miss + self.wrong + self.lost == 0
    }
    fn tsv(&self) -> String {
        format!(
            "{}\t{}\t{}\t{}\t{}\t{}",
            self.rows,
            self.fp.len(),
            self.miss,
            self.wrong,
            self.lost,
            usize::from(self.pass())
        )
    }
}

fn score(case: &Case, found: &[Row]) -> Score {
    assert_eq!(case.together.len(), case.heads.len());
    let mut s = Score {
        rows: found.len(),
        ..Default::default()
    };
    let mut labels = vec![];
    let mut actual = vec![];
    for r in &case.raw {
        let id = &r.snapshot.id;
        assert_eq!(
            case.together
                .iter()
                .flatten()
                .filter(|&&key| key == id)
                .count(),
            1
        );
        labels.push(
            case.together
                .iter()
                .position(|g| g.contains(&id.as_str()))
                .unwrap(),
        );
        let n = found
            .iter()
            .flat_map(|r| &r.ids)
            .filter(|&k| k == id)
            .count();
        assert!(n <= 1, "重复原件 {id}");
        s.lost += usize::from(n == 0);
        actual.push(found.iter().position(|r| r.ids.contains(id)));
    }
    for i in 0..labels.len() {
        for j in 0..i {
            let same = actual[i].is_some() && actual[i] == actual[j];
            if labels[i] == labels[j] {
                s.miss += usize::from(!same);
            } else if same {
                s.fp.insert((i, j));
            }
        }
    }
    // 只在成员集合完全对应时检查代表全文，分组不完整已计入漏并、误并或遗漏。
    for (ids, &head) in case.together.iter().zip(&case.heads) {
        if let Some(row) = found
            .iter()
            .find(|r| r.ids.len() == ids.len() && r.ids.iter().all(|id| ids.contains(&id.as_str())))
        {
            s.wrong += usize::from(row.text != head);
        }
    }
    s
}

#[test]
fn compare_labels() {
    let cases = super::fixtures::cases();
    let mut names = BTreeSet::new();
    let mut regressions = BTreeSet::new();
    println!("\nTSV\t样本\t原始条数\t全部显示张数\t分组目标张数\t应并对\t应分对\t分组张数\t误并对\t漏并对\t错稿\t遗漏\t分组符合\t全部符合\t顺序敏感");
    for case in &cases {
        assert!(names.insert(&case.name));
        let now = case.raw.iter().map(|r| r.snapshot.seen_at).max().unwrap() + 1;
        let mut raw = case.raw.clone();
        let h = History::new(raw.clone().into(), now);
        raw.reverse();
        let rev = History::new(raw.clone().into(), now);
        raw.rotate_left(1);
        let rotated = History::new(raw.into(), now);
        let same = History::new(case.raw.clone().into(), now);
        let pairs = |n: usize| n * (n - 1) / 2;
        let pos: usize = case.together.iter().map(|g| pairs(g.len())).sum();
        let mut expected = case
            .raw
            .iter()
            .map(|r| Row {
                ids: vec![r.snapshot.id.clone()],
                text: r.snapshot.text.to_string(),
            })
            .collect::<Vec<_>>();
        expected.sort();
        let orig = observe(&h);
        let mut changed = false;
        for result in [&orig, &observe(&rev), &observe(&rotated), &observe(&same)] {
            changed |= result != &orig;
            let score = score(case, &result[1]);
            if !score.pass() || result[0] != expected || changed {
                regressions.insert(format!("{} {score:?} {result:?}", case.name));
            }
        }
        println!(
            "TSV\t{}\t{}\t{}\t{}\t{pos}\t{}\t{}\t{}\t{}",
            case.name,
            case.raw.len(),
            orig[0].len(),
            case.together.len(),
            pairs(case.raw.len()) - pos,
            score(case, &orig[1]).tsv(),
            usize::from(orig[0] == expected),
            usize::from(changed)
        );
    }
    assert!(!cases.is_empty());
    assert!(regressions.is_empty(), "错误 {regressions:#?}");
}
