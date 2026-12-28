//! Search in file contents and names. Ignored and hidden files are left out as ripgrep does, except dot files
//! inside a Git repository.
use crate::{pb::{Found, Line, Search}, text};
use anyhow::{Context, Result, bail};
use globset::{Glob, GlobSet, GlobSetBuilder};
use ignore::{WalkBuilder, overrides::OverrideBuilder};
use regex::Regex;
use std::{path::{Path, PathBuf}, sync::{Mutex, atomic::{AtomicUsize, Ordering}}, thread, time::{Duration, Instant}};

const TIME: Duration = Duration::from_secs(45);
/// Opening a file on Windows waits for the virus scanner, so many are opened at once.
const READERS: usize = 32;
const MAX_FILE: u64 = 10 << 20;
const MAX_LINE: usize = 500;
/// Left out where no .gitignore says so.
const BUILT: [&str; 8] = ["node_modules", "bin", "obj", "target", "venv", "__pycache__", "Debug", "Release"];

/// A glob without a slash is about the name, one with a slash about the path below the folder.
fn names(glob: &str) -> Result<impl Fn(&Path) -> bool> {
    let (wanted, glob) = match glob.strip_prefix('!') { Some(g) => (false, g), None => (true, glob) };
    let mut set = GlobSetBuilder::new();
    let glob = glob.trim_start_matches('/');
    set.add(Glob::new(glob).with_context(|| format!("not a file name pattern: {glob}"))?);
    let (set, whole): (GlobSet, bool) = (set.build()?, glob.contains('/'));
    Ok(move |below: &Path| wanted == if whole { set.is_match(below) } else { below.file_name().is_some_and(|n| set.is_match(n)) })
}

fn files(root: &Path, glob: &str, until: Instant) -> Result<(Vec<PathBuf>, bool)> {
    if root.is_file() { return Ok((vec![root.into()], false)) }
    if !root.is_dir() { bail!("{} does not exist", root.display()) }
    let accept = names(if glob.is_empty() { "*" } else { glob })?;
    let whole = root.canonicalize()?;
    let in_git = whole.ancestors().any(|p| p.join(".git").exists());
    let mut walk = WalkBuilder::new(root);
    walk.hidden(!in_git).require_git(false).filter_entry(|e| e.file_name() != ".git");
    // A folder asked for by name is searched even if its repository ignores it.
    let ignored = in_git && !WalkBuilder::new(root).hidden(false).build().skip(1).any(|e| e.is_ok());
    if ignored { walk.parents(false); }
    if !in_git {
        let mut skip = OverrideBuilder::new(root);
        for b in BUILT { skip.add(&format!("!{b}/"))?; }
        walk.overrides(skip.build()?);
    }
    let (mut out, mut late) = (vec![], false);
    for entry in walk.build().flatten() {
        if Instant::now() > until { late = true; break }
        if entry.file_type().is_some_and(|t| t.is_file()) && accept(entry.path().strip_prefix(root).unwrap_or(entry.path())) { out.push(entry.into_path()) }
    }
    out.sort();
    Ok((out, late))
}

fn matches(path: &Path, regex: &Regex, context: usize, limit: usize) -> Option<(usize, Vec<Line>)> {
    if std::fs::metadata(path).ok()?.len() > MAX_FILE { return None }
    let (text, _) = text::decode(&std::fs::read(path).ok()?)?;
    let lines: Vec<&str> = text.split('\n').collect();
    let hits: Vec<usize> = (0..lines.len()).filter(|i| regex.is_match(lines[*i])).collect();
    let mut shown: Vec<usize> = hits.iter().take(limit).flat_map(|h| h.saturating_sub(context)..(h + context + 1).min(lines.len())).collect();
    shown.dedup();
    shown.sort();
    shown.dedup();
    let row = |i: usize| Line { path: path.to_string_lossy().into(), number: i as u32 + 1, text: lines[i].chars().take(MAX_LINE).collect() };
    (!hits.is_empty()).then(|| (hits.len(), shown.into_iter().take(limit).map(row).collect()))
}

pub fn run(s: &Search) -> Result<Found> { run_until(s, Instant::now() + TIME) }

fn run_until(s: &Search, until: Instant) -> Result<Found> {
    let root = crate::place(&s.path, &crate::home());
    let limit = if s.limit == 0 { 50 } else { s.limit as usize };
    if s.names {
        let (found, late) = files(&root, &s.pattern, until)?;
        let lines = found.iter().take(limit).map(|p| Line { path: p.to_string_lossy().into(), ..Default::default() }).collect();
        return Ok(Found { lines, total: found.len() as u64, files: found.len() as u32, incomplete: late });
    }
    let regex = Regex::new(&s.pattern).context("not a regular expression this search knows")?;
    let (paths, late) = files(&root, &s.glob, until)?;
    let (next, results) = (AtomicUsize::new(0), Mutex::new(vec![]));
    let looked_at = AtomicUsize::new(0);
    thread::scope(|t| {
        for _ in 0..READERS.min(paths.len()) {
            t.spawn(|| while let Some((i, p)) = { let i = next.fetch_add(1, Ordering::Relaxed); paths.get(i).map(|p| (i, p)) } {
                if Instant::now() > until { break }
                let found = matches(p, &regex, s.context as usize, limit);
                looked_at.fetch_add(1, Ordering::Relaxed);
                if let Some(f) = found { results.lock().unwrap().push((i, f)) }
            });
        }
    });
    let mut results = results.into_inner().unwrap();
    results.sort_by_key(|(i, _)| *i);
    Ok(Found {
        total: results.iter().map(|(_, (n, _))| *n as u64).sum(), files: results.len() as u32, incomplete: late || looked_at.into_inner() < paths.len(),
        lines: results.into_iter().flat_map(|(_, (_, l))| l).take(limit).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, process::Command};

    fn repo() -> (tempfile::TempDir, PathBuf) {
        let d = tempfile::Builder::new().prefix("search").tempdir().unwrap();
        let root = d.path().join("repo");
        for (name, text) in [("a.py", "one\nhit here\nthree\n"), ("src/b.cs", "\u{feff}x\r\nhit\r\nhit\r\n"), ("bin/tool.py", "hit\n"), (".gitignore", "out/\n"), ("out/built.py", "hit\n"), ("docs/guide/page.md", "hit\n")] {
            fs::create_dir_all(root.join(name).parent().unwrap()).unwrap();
            fs::write(root.join(name), text).unwrap();
        }
        fs::write(root.join("src/sjis.c"), encoding_rs::SHIFT_JIS.encode("設定 hit\n").0).unwrap();
        fs::write(root.join("data.bin"), b"hit\0\xff").unwrap();
        assert!(Command::new("git").args(["init", "-q"]).arg(&root).status().unwrap().success());
        (d, root)
    }
    fn find(root: &Path, path: &Path, s: Search) -> (Vec<String>, Found) {
        let f = run(&Search { path: path.to_string_lossy().into(), ..s }).unwrap();
        let mut names: Vec<String> = f.lines.iter().map(|l| Path::new(&l.path).strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/")).collect();
        names.dedup();
        (names, f)
    }
    fn text(pattern: &str) -> Search { Search { pattern: pattern.into(), ..Default::default() } }

    #[test]
    fn every_match_is_counted_however_few_are_returned() {
        let (_d, root) = repo();
        let (names, f) = find(&root, &root, text("hit$|hit here"));
        assert_eq!(names, ["a.py", "bin/tool.py", "docs/guide/page.md", "src/b.cs", "src/sjis.c"]);
        assert_eq!((f.total, f.files, f.incomplete), (6, 5, false));
        let (_, f) = find(&root, &root, Search { limit: 1, ..text("hit") });
        assert_eq!((f.total, f.lines.len()), (6, 1));
    }

    #[test]
    fn a_file_and_an_ignored_folder_can_be_searched_by_name() {
        let (_d, root) = repo();
        assert_eq!(find(&root, &root.join("a.py"), text("hit")).0, ["a.py"]);
        assert_eq!(find(&root, &root.join("out"), text("hit")).0, ["out/built.py"]);
        assert!(run(&Search { path: "/none".into(), ..text("hit") }).is_err());
    }

    #[test]
    fn context_surrounds_each_match_once() {
        let (_d, root) = repo();
        let (_, f) = find(&root, &root.join("src/b.cs"), Search { context: 1, ..text("hit") });
        assert_eq!(f.lines.iter().map(|l| (l.number, &*l.text)).collect::<Vec<_>>(), [(1, "x"), (2, "hit"), (3, "hit"), (4, "")]);
    }

    #[test]
    fn file_name_patterns() {
        let (_d, root) = repo();
        for (glob, want) in [("*.{py,cs}", &["a.py", "bin/tool.py", "src/b.cs"][..]), ("docs/**/*.md", &["docs/guide/page.md"]),
            ("!*.py", &[".gitignore", "data.bin", "docs/guide/page.md", "src/b.cs", "src/sjis.c"])] {
            assert_eq!(find(&root, &root, Search { names: true, ..text(glob) }).0, want, "{glob}");
        }
    }

    #[test]
    fn outside_a_repository_build_output_is_left_out() {
        let (_d, root) = repo();
        fs::remove_dir_all(root.join(".git")).unwrap();
        fs::remove_file(root.join(".gitignore")).unwrap();
        assert_eq!(find(&root, &root, text("hit")).0, ["a.py", "docs/guide/page.md", "out/built.py", "src/b.cs", "src/sjis.c"]);
    }

    #[test]
    fn running_out_of_time_is_reported() {
        let (_d, root) = repo();
        assert!(run_until(&Search { path: root.to_string_lossy().into(), ..text("hit") }, Instant::now() - Duration::from_secs(1)).unwrap().incomplete);
    }
}
