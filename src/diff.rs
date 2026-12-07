//! Changed paths and bounded diff rendering for AI prompts.

use std::ops::Range;

pub(crate) const MAX_DIFF_BYTES: usize = 160_000;
const COMPACTED: &str = "(compacted: unchanged context and index lines omitted)\n";
const TRIMMED: &str = "(trimmed: remaining changed lines omitted)\n";

#[derive(Clone, Debug)]
pub(crate) struct ChangedFiles(Vec<String>, String);

impl ChangedFiles {
    pub(crate) fn new(paths: Vec<String>, diff: String) -> Self {
        Self(paths, diff)
    }
    pub(crate) fn paths(&self) -> &[String] {
        &self.0
    }
    pub(crate) fn render_diff(&self, budget: usize) -> String {
        render_diff(&self.1, budget)
    }
    pub(crate) fn diff_len(&self) -> usize {
        self.1.len()
    }
}

pub(crate) fn render_diff(diff: &str, budget: usize) -> String {
    if diff.len() <= budget {
        return diff.into();
    }
    let mut ranges = section_ranges(diff);
    if ranges.is_empty() {
        ranges.push(0..diff.len());
    }
    let sections: Vec<_> = ranges
        .into_iter()
        .map(|r| parse_section(&diff[r]))
        .collect();
    let mut out = String::with_capacity(budget);
    let budget = budget.checked_sub(COMPACTED.len()).map_or(budget, |rest| {
        out.push_str(COMPACTED);
        rest
    });
    let sum = |ls: &[&str]| ls.iter().map(|l| l.len()).sum::<usize>();
    let sz = |(h, hs): &(Vec<&str>, Vec<(&str, Vec<&str>)>)| {
        sum(h) + hs.iter().map(|(x, c)| x.len() + sum(c)).sum::<usize>()
    };
    let sizes: Vec<usize> = sections.iter().map(sz).collect();
    for (((hdr, hunks), &size), cap) in sections.iter().zip(&sizes).zip(fair_shares(&sizes, budget))
    {
        let trimmed = size > cap;
        let Some(mut rem) = cap.checked_sub(usize::from(trimmed) * TRIMMED.len()) else {
            continue;
        };
        let kept = hdr
            .iter()
            .copied()
            .chain(hunks.iter().map(|(h, _)| *h))
            .take_while(|l| {
                let ok = l.len() <= rem;
                rem -= usize::from(ok) * l.len();
                ok
            })
            .count();
        if kept == 0 {
            continue;
        }
        let kh = kept.min(hdr.len());
        let hunks = &hunks[..kept - kh];
        let (mut shown, mut open) = (vec![0; hunks.len()], (0..hunks.len()).collect::<Vec<_>>());
        while !open.is_empty() {
            open.retain(|&i| match hunks[i].1.get(shown[i]) {
                Some(l) if l.len() <= rem => {
                    rem -= l.len();
                    shown[i] += 1;
                    true
                }
                _ => false,
            });
        }
        out.extend(hdr[..kh].iter().copied());
        for ((h, ch), n) in hunks.iter().zip(shown) {
            out.push_str(h);
            out.extend(ch[..n].iter().copied());
        }
        if trimmed {
            out.push_str(TRIMMED);
        }
    }
    out
}

fn parse_section(text: &str) -> (Vec<&str>, Vec<(&str, Vec<&str>)>) {
    let (mut hdr, mut hunks) = (Vec::new(), Vec::<(&str, Vec<&str>)>::new());
    for l in text.split_inclusive('\n') {
        if l.starts_with("@@") {
            hunks.push((l, Vec::new()));
        } else if let Some((_, ch)) = hunks.last_mut() {
            if l.starts_with(['+', '-']) {
                ch.push(l);
            }
        } else if !["index ", "--- ", "+++ "].iter().any(|p| l.starts_with(p)) {
            hdr.push(l);
        }
    }
    (hdr, hunks)
}

pub(crate) fn fair_shares(sizes: &[usize], budget: usize) -> Vec<usize> {
    let mut order: Vec<_> = (0..sizes.len()).collect();
    order.sort_by_key(|&i| sizes[i]);
    let (mut shares, mut rem) = (vec![0; sizes.len()], budget);
    for (pos, i) in order.into_iter().enumerate() {
        let s = sizes[i].min(rem / (sizes.len() - pos));
        shares[i] = s;
        rem -= s;
    }
    shares
}

fn section_ranges(diff: &str) -> Vec<Range<usize>> {
    let (mut out, mut off) = (Vec::<Range<usize>>::new(), 0);
    for l in diff.split_inclusive('\n') {
        if l.starts_with("diff --git ") {
            if let Some(prev) = out.last_mut() {
                prev.end = off;
            }
            out.push(off..diff.len());
        }
        off += l.len();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{has, sv};

    const SAMPLE: &str = "diff --git a/src/a.rs b/src/a.rs\nindex 1111111..2222222 100644\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,3 +1,4 @@\n one\n+two\n three\n@@ -10,3 +11,3 @@ fn ten()\n ten\n-eleven\n+ELEVEN\ndiff --git a/docs/b.md b/docs/b.md\nindex 3333333..4444444 100644\n--- a/docs/b.md\n+++ b/docs/b.md\n@@ -1,1 +1,2 @@\n title\n+more\n";

    fn cf(ps: &[&str], d: &str) -> ChangedFiles {
        ChangedFiles::new(sv(ps), d.into())
    }

    #[test]
    fn sections_and_verbatim_rendering() {
        let f = cf(&["src/a.rs", "docs/b.md"], SAMPLE);
        assert!(f.paths() == ["src/a.rs", "docs/b.md"] && f.render_diff(usize::MAX) == SAMPLE);
        let s = section_ranges(SAMPLE);
        let joined: String = s.iter().map(|r| &SAMPLE[r.clone()]).collect();
        assert!(s.len() == 2 && joined == SAMPLE);
        assert_eq!(SAMPLE[s[0].clone()].matches("@@ -").count(), 2);
        let fake = "diff --git a/notes.txt b/notes.txt\nindex 1111111..2222222 100644\n--- a/notes.txt\n+++ b/notes.txt\n@@ -1 +1,3 @@\n keep\n+diff --git a/fake b/fake\n+ diff --git a/also-fake b/also-fake\n";
        let fs = section_ranges(fake);
        assert!(fs.len() == 1 && &fake[fs[0].clone()] == fake);
        let crlf = "diff --git a/win.txt b/win.txt\r\nindex 1111111..2222222 100644\r\n--- a/win.txt\r\n+++ b/win.txt\r\n@@ -1,2 +1,2 @@\r\n-one\r\n+ONE\r\n two\r\n";
        let wf = cf(&["win.txt"], crlf);
        assert!(section_ranges(crlf).len() == 1 && wf.render_diff(usize::MAX) == crlf);
        assert!(wf.render_diff(8).len() <= 8);
        let mode = "diff --git a/run.sh b/run.sh\nold mode 100644\nnew mode 100755\n";
        assert_eq!(section_ranges(mode).len(), 1);
        assert_eq!(cf(&["run.sh"], mode).render_diff(usize::MAX), mode);
        let qb = "diff --git \"a/new\\nline.txt\" \"b/new\\nline.txt\"\nindex 1111111..2222222 100644\n--- \"a/new\\nline.txt\"\n+++ \"b/new\\nline.txt\"\n@@ -1 +1 @@\n-old\n+new\ndiff --git a/logo.png b/logo.png\nindex 3333333..4444444 100644\nBinary files a/logo.png and b/logo.png differ\n";
        let ps = ["new\nline.txt", "logo.png"];
        assert!(cf(&ps, qb).paths() == ps && section_ranges(qb).len() == 2);
        let empty = cf(&[], "");
        assert!(empty.paths().is_empty() && empty.render_diff(usize::MAX).is_empty());
    }

    #[test]
    fn budgets_compaction_and_fair_shares() {
        let mk = |l| format!("+padding line {l} with a good deal of text\n");
        let body: String = (0..40).map(mk).collect();
        let two = format!(
            "diff --git a/one.txt b/one.txt\n@@ -0,0 +1,40 @@\n{body}diff --git a/two.txt b/two.txt\n@@ -0,0 +1,40 @@\n{body}"
        );
        let f = cf(&["one.txt", "two.txt"], &two);
        for b in [0, 1, 8, 10, 100, 400, 1_000] {
            assert!(f.render_diff(b).len() <= b);
        }
        let tests: String = (0..80)
            .map(|l| format!("+    assert_eq!(check({l}), Ok(()));\n"))
            .collect();
        let d = format!(
            "diff --git a/src/done.rs b/src/done.rs\nindex 1111111..2222222 100644\n--- a/src/done.rs\n+++ b/src/done.rs\n@@ -1,4 +1,4 @@\n use std::fs;\n-use crate::model::Record;\n+use crate::model::{{Record, Target}};\n use crate::ui;\n@@ -40,5 +40,5 @@ pub fn run() {{\n     let found = state\n-        .find(|w| w.branch == target.branch)\n+        .workspace_for_target(&target)\n     .map(path);\n@@ -90,2 +90,82 @@ mod tests {{\n+fn done_never_returns_another_pull_request() {{\n{tests}"
        );
        let r = cf(&["src/done.rs"], &d).render_diff(700);
        assert!(r.len() <= 700 && r.starts_with(COMPACTED) && r.ends_with(TRIMMED));
        has(&r, "@@ -40,5 +40,5 @@ pub fn run() {");
        has(&r, "+        .workspace_for_target(&target)");
        has(&r, "+fn done_never_returns_another_pull_request() {");
        assert!(!r.contains("index 1111111") && !r.contains(" use std::fs;"));
        let big: String = (0..100).map(|l| format!("+line {l}\n")).collect();
        let mix = format!(
            "diff --git a/big.txt b/big.txt\n@@ -0,0 +1,100 @@\n{big}diff --git a/a.txt b/a.txt\n@@ -1 +1 @@\n-a\n+b\ndiff --git a/c.txt b/c.txt\n@@ -1 +1 @@\n-c\n+d\n"
        );
        let rm = cf(&["big.txt", "a.txt", "c.txt"], &mix).render_diff(600);
        assert!(rm.len() <= 600 && rm.contains("-a\n+b\n") && rm.contains("-c\n+d\n"));
        assert!(rm.find("diff --git a/a.txt").unwrap() > 450);
        let deep: String = (0..40).map(|i| format!("diff --git a/a/deeply/nested/directory/for/file-{i:02}.txt b/a/deeply/nested/directory/for/file-{i:02}.txt\n@@ -0,0 +1 @@\n+{}\n", "x".repeat(200))).collect();
        let df = cf(&[], &deep);
        let tight = COMPACTED.len() + 40 * (TRIMMED.len() + 20);
        assert!(!df.render_diff(tight).contains(TRIMMED));
        assert!(df.render_diff(10_000).contains(TRIMMED));
        assert_eq!(fair_shares(&[10, 500, 20], 300), [10, 270, 20]);
        assert_eq!(fair_shares(&[500, 500], 300), [150, 150]);
        assert!(fair_shares(&[5, 5], 300) == [5, 5] && fair_shares(&[], 300).is_empty());
    }
}
