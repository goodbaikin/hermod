//! V4A patches (`*** Begin Patch`). All of a patch is worked out in memory first, so one that does not fit
//! changes nothing.
use crate::{lsp::Edit, text::{self, Format}};
use anyhow::{Context, Result, bail};
use similar::TextDiff;
use std::{collections::BTreeMap, path::{Path, PathBuf}};

#[derive(Debug, PartialEq)]
enum Op { Add(String, String), Delete(String), Move(String, String), Update(String, Vec<Hunk>) }

/// Lines with their mark: ' ', '-' or '+'.
#[derive(Debug, Default, PartialEq)]
struct Hunk { hint: Option<String>, lines: Vec<(char, String)> }

fn parse(patch: &str) -> Result<Vec<Op>> {
    let mut ops: Vec<Op> = vec![];
    let lines = patch.lines().map(|l| l.strip_suffix('\r').unwrap_or(l));
    let started = patch.lines().any(|l| l.trim_end() == "*** Begin Patch");
    for line in lines.skip_while(|l| started && l.trim_end() != "*** Begin Patch").skip(started as usize) {
        if line.trim_end() == "*** End Patch" { break }
        if let Some(head) = line.strip_prefix("*** ") {
            let (what, path) = head.split_once(':').unwrap_or((head, ""));
            let path = path.trim().to_string();
            match what.trim() {
                "Update File" => ops.push(Op::Update(path, vec![])),
                "Add File" => ops.push(Op::Add(path, String::new())),
                "Delete File" => ops.push(Op::Delete(path)),
                "Move File" => { let (a, b) = path.split_once("->").context("Move File needs FROM -> TO")?; ops.push(Op::Move(a.trim().into(), b.trim().into())) }
                "Move to" => match ops.last() { Some(Op::Update(from, _)) => { let from = from.clone(); ops.push(Op::Move(from, path)) } _ => bail!("Move to must follow Update File") },
                "End of File" => {}
                _ => bail!("unknown line in the patch: {line}"),
            }
            continue;
        }
        // Lines after "Move to" still belong to the update before it.
        let at = if matches!(ops.last(), Some(Op::Move(..))) && ops.len() > 1 { ops.len() - 2 } else { ops.len().saturating_sub(1) };
        match ops.get_mut(at) {
            Some(Op::Add(_, text)) => match line.strip_prefix('+') {
                Some(l) => { text.push_str(l); text.push('\n') }
                None if line.trim().is_empty() => {}
                None => bail!("every line of an added file starts with +: {line}"),
            },
            Some(Op::Update(_, hunks)) => {
                if let Some(hint) = line.strip_prefix("@@") {
                    let hint = hint.trim().trim_end_matches("@@").trim();
                    // "@@ -1,3 +1,4 @@" gives line numbers, which models get wrong.
                    let numbers = hint.starts_with('-') && hint[1..].starts_with(|c: char| c.is_ascii_digit());
                    hunks.push(Hunk { hint: (!hint.is_empty() && !numbers).then(|| hint.into()), lines: vec![] });
                    continue;
                }
                if line.starts_with('\\') { continue } // "\ No newline at end of file"
                if hunks.is_empty() { hunks.push(Hunk::default()) }
                let entry = match line.chars().next() {
                    Some(c @ (' ' | '-' | '+')) => (c, line[1..].to_string()),
                    _ => (' ', line.to_string()), // context without its leading space
                };
                hunks.last_mut().unwrap().lines.push(entry);
            }
            _ if line.trim().is_empty() => {}
            _ => bail!("the patch must start with *** Update File, *** Add File, *** Delete File or *** Move File"),
        }
    }
    for op in &mut ops {
        if let Op::Update(path, hunks) = op {
            for h in hunks.iter_mut() { while h.lines.last().is_some_and(|(c, l)| *c == ' ' && l.is_empty()) { h.lines.pop(); } }
            hunks.retain(|h| !h.lines.is_empty());
            if path.is_empty() { bail!("Update File without a path") }
        }
    }
    if ops.is_empty() { bail!("the patch is empty") }
    Ok(ops)
}

fn plain(s: &str) -> String {
    let mut out = String::new();
    for c in s.trim().chars() {
        match c {
            '\u{201c}' | '\u{201d}' => out.push('"'),
            '\u{2018}' | '\u{2019}' => out.push('\''),
            '\u{2013}' | '\u{2014}' => out.push('-'),
            c if c.is_whitespace() => if !out.ends_with(' ') { out.push(' ') },
            c => out.push(c),
        }
    }
    out
}

fn alike(a: &str, b: &str) -> f32 {
    let (a, b) = (plain(a), plain(b));
    if a == b { 1.0 } else { TextDiff::from_chars(&a, &b).ratio() }
}

fn indent(s: &str) -> &str { &s[..s.len() - s.trim_start_matches([' ', '\t']).len()] }

/// Where `want` stands in `file`: exactly, else but for white space and quotes, else nearly.
fn places(file: &[String], want: &[&str]) -> (Vec<usize>, bool) {
    if want.len() > file.len() { return (vec![], false) }
    let starts = 0..=file.len() - want.len();
    let all = |same: &dyn Fn(&str, &str) -> bool| -> Vec<usize> { starts.clone().filter(|i| want.iter().zip(&file[*i..]).all(|(w, f)| same(w, f))).collect() };
    let exact = all(&|a, b| a == b);
    if !exact.is_empty() { return (exact, true) }
    let spaced = all(&|a, b| plain(a) == plain(b));
    if !spaced.is_empty() { return (spaced, false) }
    (all(&|a, b| alike(a, b) >= 0.8), false)
}

/// The lines a hunk expects in the file.
fn wanted(h: &Hunk) -> Vec<&str> { h.lines.iter().filter(|(c, _)| *c != '+').map(|(_, l)| &**l).collect() }

/// Apply the first of `hunks`, the ones still to do. `from` is where the one before it ended.
fn apply(path: &str, file: &mut Vec<String>, hunks: &[Hunk], from: usize) -> Result<usize> {
    let h = &hunks[0];
    let want = wanted(h);
    let hints: Vec<usize> = h.hint.as_ref().map(|t| (0..file.len()).filter(|i| plain(&file[*i]).contains(&plain(t))).collect()).unwrap_or_default();
    if want.is_empty() {
        // Only new lines: after the hint, else at the end.
        let at = match (&h.hint, &hints[..]) {
            (None, _) => if file.last().is_some_and(String::is_empty) { file.len() - 1 } else { file.len() },
            (Some(_), [one]) => one + 1,
            (Some(t), found) => bail!("{path}: \"{t}\" is there {} times; give lines around the new ones", found.len()),
        };
        let new: Vec<String> = h.lines.iter().map(|(_, l)| l.clone()).collect();
        let n = new.len();
        file.splice(at..at, new);
        return Ok(at + n);
    }
    let (mut found, exact) = places(file, &want);
    if found.len() > 1 {
        if let [first, ..] = hints[..] { found.retain(|p| *p >= first); found.truncate(1) }
        // Hunks come in the order of the file, so the next such place is meant. Among places that are only similar, that would be a guess.
        else if from > 0 { let later: Vec<usize> = found.iter().copied().filter(|p| *p >= from).collect(); if later.len() == 1 || exact && !later.is_empty() { found = vec![later[0]] } }
        // As many hunks as places: one for each.
        else if exact && found.len() == hunks.iter().filter(|o| o.hint.is_none() && wanted(o) == want).count() { found.truncate(1) }
    }
    let at = match found[..] {
        [one] => one,
        [] => bail!("{path}: these lines are not in the file:\n{}\n{}", want.join("\n"), nearest(file, &want)),
        _ => bail!("{path}: these lines are there {} times (at {}); give more lines around them, or a line above them after @@:\n{}", found.len(),
            found.iter().take(5).map(|p| (p + 1).to_string()).collect::<Vec<_>>().join(", "), want.join("\n")),
    };
    let old = &file[at..at + want.len()];
    if !exact {
        // A tool call escaped once too often: writing it would put the backslashes into the file.
        for mark in ["\\\"", "\\'", "\\t"] {
            if want.iter().any(|l| l.contains(mark)) && h.lines.iter().any(|(c, l)| *c == '+' && l.contains(mark)) && !old.iter().any(|l| l.contains(mark)) {
                bail!("{path}: the patch has {mark} where the file does not; send it without the extra backslash");
            }
        }
    }
    // The patch may be indented differently from the file; new lines follow the file.
    let first = want.iter().zip(old).find(|(w, _)| !w.trim().is_empty());
    let (theirs, ours) = first.map(|(w, f)| (indent(w).to_string(), indent(f).to_string())).unwrap_or_default();
    let mut kept = old.iter();
    let mut new = vec![];
    for (c, l) in &h.lines {
        match c {
            ' ' => new.push(kept.next().unwrap().clone()), // the file's own line, not the patch's idea of it
            '-' => { kept.next(); }
            _ => new.push(match l.strip_prefix(&*theirs) { Some(rest) if !exact && !l.trim().is_empty() => format!("{ours}{rest}"), _ => l.clone() }),
        }
    }
    let n = new.len();
    file.splice(at..at + want.len(), new);
    Ok(at + n)
}

/// The part of the file that looks most like what the patch expected.
fn nearest(file: &[String], want: &[&str]) -> String {
    let Some(anchor) = want.iter().max_by_key(|l| l.trim().len()).filter(|l| !l.trim().is_empty()) else { return String::new() };
    let best = file.iter().enumerate().map(|(i, l)| (alike(anchor, l), i)).filter(|(r, _)| *r > 0.5).max_by(|a, b| a.0.total_cmp(&b.0));
    let Some((_, i)) = best else { return "Nothing there looks like them. Read the file again.".into() };
    let from = i.saturating_sub(want.len().min(10));
    let shown: Vec<String> = file.iter().enumerate().skip(from).take(want.len().min(10) * 2 + 1).map(|(n, l)| format!("{}: {l}", n + 1)).collect();
    format!("The most similar place is:\n{}", shown.join("\n"))
}

type Files = BTreeMap<PathBuf, (String, Option<(String, Format)>, Option<(String, Format)>)>;

/// The changed files as the patch names them, the difference, and each file that is still there with its text before.
pub fn run(patch: &str, base: &Path) -> Result<(Vec<String>, String, Vec<Edit>)> {
    let mut files: Files = BTreeMap::new(); // name in the patch, before, after
    fn load<'a>(files: &'a mut Files, base: &Path, name: &str) -> Result<&'a mut Option<(String, Format)>> {
        let path = crate::place(name, base);
        if !files.contains_key(&path) {
            let now = if path.exists() { Some(text::read(&path)?) } else { None };
            files.insert(path.clone(), (name.into(), now.clone(), now));
        }
        Ok(&mut files.get_mut(&path).unwrap().2)
    }
    let mut problems = vec![];
    for op in parse(patch)? {
        let step: Result<()> = (|| {
            match &op {
                Op::Add(name, text) => {
                    let slot = load(&mut files, base, name)?;
                    if slot.is_some() { bail!("{name} already exists; use *** Update File") }
                    *slot = Some((text.clone(), Format::default()));
                }
                Op::Delete(name) => { load(&mut files, base, name)?.take().with_context(|| format!("{name} does not exist"))?; }
                Op::Move(from, to) => {
                    if load(&mut files, base, to)?.is_some() { bail!("{to} already exists") }
                    let moved = load(&mut files, base, from)?.take().with_context(|| format!("{from} does not exist"))?;
                    *load(&mut files, base, to)? = Some(moved);
                }
                Op::Update(name, hunks) => {
                    let (text, _) = load(&mut files, base, name)?.as_mut().with_context(|| format!("{name} does not exist"))?;
                    let mut lines: Vec<String> = text.split('\n').map(String::from).collect();
                    let mut from = 0;
                    for n in 0..hunks.len() { from = apply(name, &mut lines, &hunks[n..], from)? }
                    *text = lines.join("\n");
                }
            }
            Ok(())
        })();
        if let Err(e) = step { problems.push(format!("{e:#}")) }
    }
    if !problems.is_empty() { bail!("nothing was changed.\n{}", problems.join("\n\n")) }

    let (mut done, mut diff, mut writes) = (vec![], String::new(), vec![]);
    for (path, (name, before, after)) in &files {
        if before == after { continue }
        done.push(format!("{} {name}", match (before, after) { (None, _) => 'A', (_, None) => 'D', _ => 'M' }));
        let side = |s: &Option<(String, Format)>| s.as_ref().map(|x| x.0.clone()).unwrap_or_default();
        diff += &TextDiff::from_lines(&side(before), &side(after)).unified_diff()
            .header(&if before.is_some() { format!("a/{name}") } else { "/dev/null".into() }, &if after.is_some() { format!("b/{name}") } else { "/dev/null".into() }).to_string();
        writes.push((path, after.as_ref().map(|(t, f)| text::encode(t, f).with_context(|| name.clone())).transpose()?));
    }
    if done.is_empty() { bail!("the patch changes nothing") }
    // New contents first, so that a failure half way loses no moved file.
    writes.sort_by_key(|(_, data)| data.is_none());
    for (n, (path, data)) in writes.iter().enumerate() {
        match data { Some(d) => text::write(path, d), None => std::fs::remove_file(path).with_context(|| format!("cannot delete {}", path.display())) }
            .with_context(|| format!("stopped after {n} of {} files", writes.len()))?;
    }
    let edits = files.into_iter().filter(|(_, (_, before, after))| after.is_some() && before != after).map(|(path, (_, before, _))| Edit { path, before: before.map(|b| b.0) }).collect();
    Ok((done, diff, edits))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn with(before: &str, body: &str) -> (Result<(Vec<String>, String, Vec<Edit>)>, String) {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("f"), before).unwrap();
        let r = run(&format!("*** Begin Patch\n*** Update File: f\n{body}\n*** End Patch\n"), d.path());
        (r, fs::read_to_string(d.path().join("f")).unwrap())
    }

    #[test]
    fn hunks_apply_and_the_diff_shows_them() {
        let (r, after) = with("one\ntwo\nthree\n", "@@\n one\n-two\n+TWO\n three");
        assert_eq!(after, "one\nTWO\nthree\n");
        let (files, diff, _) = r.unwrap();
        assert_eq!(files, ["M f"]);
        assert!(diff.contains("--- a/f") && diff.contains("-two\n+TWO\n"), "{diff}");
    }

    #[test]
    fn other_indentation_follows_the_file_and_context_is_left_alone() {
        let (_, after) = with("def f():\n\tif x:  # “why”\n\t\treturn 1\n", "@@\n if x: # \"why\"\n-    return 1\n+    return 2");
        assert_eq!(after, "def f():\n\tif x:  # “why”\n\t    return 2\n");
    }

    #[test]
    fn a_repeated_place_needs_a_hint() {
        let file = "fn a() {\n    go();\n}\nfn b() {\n    go();\n}\n";
        let (r, after) = with(file, "@@\n-    go();\n+    stop();");
        assert!(r.unwrap_err().to_string().contains("2 times (at 2, 5)"));
        assert_eq!(after, file);
        for hint in ["@@ fn b()", "@@ fn b() @@"] { assert_eq!(with(file, &format!("{hint}\n-    go();\n+    stop();")).1, "fn a() {\n    go();\n}\nfn b() {\n    stop();\n}\n") }
    }

    #[test]
    fn repeated_places_are_taken_in_the_order_of_the_file() {
        let file = "a\n}\nb\n}\nc\n}\n";
        assert_eq!(with(file, "@@\n-b\n+B\n@@\n }\n+x").1, "a\n}\nB\n}\nx\nc\n}\n"); // the next one after the hunk before
        assert_eq!(with(file, "@@\n b\n@@\n-}\n+)").1, "a\n}\nb\n)\nc\n}\n"); // a hunk that only says where
        assert_eq!(with("go\na\ngo\n", "@@\n-go\n+1\n@@\n-go\n+2").1, "1\na\n2\n"); // one hunk for each
        for unclear in ["@@\n-}\n+)", "@@\n-}\n+)\n@@\n-}\n+)", "@@\n-b\n+B\n@@\n-  }\n+)"] {
            let before = if unclear.contains("  }") { "b\n}\n}\n" } else { file };
            let (r, after) = with(before, unclear);
            assert!(r.is_err() && after == before, "{unclear}");
        }
    }

    #[test]
    fn line_numbers_are_not_a_hint_and_blank_context_may_lack_its_space() {
        assert_eq!(with("a\n\nb\n", "@@ -1,3 +1,3 @@\n a\n\n-b\n+c\n").1, "a\n\nc\n");
    }

    #[test]
    fn new_lines_alone_go_after_the_hint_or_to_the_end() {
        assert_eq!(with("a\nb\n", "@@ a\n+x").1, "a\nx\nb\n");
        assert_eq!(with("a\nb\n", "@@\n+x").1, "a\nb\nx\n");
    }

    #[test]
    fn missing_lines_are_answered_with_the_most_similar_place() {
        let (r, _) = with("alpha\nlet total = price * count;\nomega\n", "@@\n-let total = price + tax(count, region);\n+x");
        let e = r.unwrap_err().to_string();
        assert!(e.contains("nothing was changed") && e.contains("2: let total = price * count;"), "{e}");
    }

    #[test]
    fn extra_backslashes_are_refused() {
        let (r, after) = with("say(\"hi\", now)\n", "@@\n-say(\\\"hi\\\", now)\n+say(\\\"ho\\\", now)");
        assert!(r.unwrap_err().to_string().contains("without the extra backslash"));
        assert_eq!(after, "say(\"hi\", now)\n");
    }

    #[test]
    fn one_bad_part_changes_nothing_and_all_parts_work_together() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        fs::write(&a, "a\r\nb\r\n").unwrap();
        fs::write(&b, "b\n").unwrap();
        let good = "*** Update File: a\n@@\n-b\n+c\n*** Add File: new/n\n+n\n*** Move File: b -> new/b\n*** Update File: new/b\n@@\n-b\n+B\n";
        assert!(run(&format!("*** Begin Patch\n{good}*** Delete File: none\n*** End Patch"), d.path()).is_err());
        assert!(fs::read(&a).unwrap() == b"a\r\nb\r\n" && b.exists() && !d.path().join("new").exists());
        let (files, _, edits) = run(&format!("*** Begin Patch\n{good}*** End Patch"), d.path()).unwrap();
        assert_eq!((files.len(), edits.len()), (4, 3), "{files:?}");
        assert_eq!(fs::read(&a).unwrap(), b"a\r\nc\r\n");
        assert_eq!((fs::read(d.path().join("new/n")).unwrap(), fs::read(d.path().join("new/b")).unwrap(), b.exists()), (b"n\n".to_vec(), b"B\n".to_vec(), false));
    }
}
