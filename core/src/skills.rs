//! What a profile knows by heart: instructions and notes, which each chat gets at its start, and skills, of which it
//! gets the names. All are plain files, in the forms Hermes uses.
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::{collections::BTreeMap, path::{Component, Path, PathBuf}};

/// Characters. The notes are paid for with every request.
pub const NOTES: [(&str, usize); 2] = [("memory", 2_200), ("user", 1_375)];
const SEPARATOR: &str = "\n§\n";
const DEPTH: usize = 4;
/// Of all names and descriptions together, for the start of a chat.
const INDEX: usize = 16_000;
const MOST: usize = 60_000;

/// The folder of a profile, and those with its skills. New skills go into the first.
#[derive(Clone)]
pub struct Shelf { pub home: PathBuf, pub skills: Vec<PathBuf> }

#[derive(Clone)]
pub struct Skill { pub name: String, pub description: String, pub folder: PathBuf }

#[derive(Deserialize)]
struct Head { name: Option<String>, #[serde(default)] description: String }

/// What stands between the first two lines of `---`.
fn head(text: &str) -> Option<Head> {
    let rest = text.strip_prefix('\u{feff}').unwrap_or(text).trim_start().strip_prefix("---")?;
    let end = rest.find("\n---")?;
    serde_yaml_ng::from_str(&rest[..end]).ok()
}

fn one_line(s: &str, most: usize) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() > most { s.chars().take(most).chain(['…']).collect() } else { s }
}

fn collect(folder: &Path, depth: usize, all: &mut BTreeMap<String, Skill>) {
    if let Ok(text) = std::fs::read_to_string(folder.join("SKILL.md")) {
        let called = folder.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let h = head(&text).unwrap_or(Head { name: None, description: String::new() });
        let name = h.name.unwrap_or(called);
        all.entry(name.clone()).or_insert(Skill { name, description: one_line(&h.description, 200), folder: folder.into() });
        return;
    }
    if depth == 0 { return }
    let mut inner: Vec<PathBuf> = std::fs::read_dir(folder).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_dir() && !p.file_name().unwrap_or_default().to_string_lossy().starts_with('.')).collect();
    inner.sort();
    for f in inner { collect(&f, depth - 1, all) }
}

/// Written whole or not at all.
fn write(path: &Path, text: &str) -> Result<()> {
    let folder = path.parent().context("no folder")?;
    std::fs::create_dir_all(folder)?;
    let mut new = tempfile::NamedTempFile::new_in(folder)?;
    std::io::Write::write_all(&mut new, text.as_bytes())?;
    new.persist(path)?;
    Ok(())
}

impl Shelf {
    pub fn all(&self) -> Vec<Skill> {
        let mut all = BTreeMap::new();
        for d in &self.skills { collect(d, DEPTH, &mut all) }
        all.into_values().collect()
    }

    fn find(&self, name: &str) -> Result<Skill> {
        self.all().into_iter().find(|s| s.name == name).with_context(|| format!("there is no skill named {name}; skills_list finds them"))
    }

    /// For the start of a chat.
    pub fn index(&self) -> String {
        let all = self.all();
        let mut text = String::new();
        for (n, s) in all.iter().enumerate() {
            let line = format!("- {}: {}\n", s.name, s.description);
            if text.len() + line.len() > INDEX { text += &format!("[and {} more; skills_list finds them]\n", all.len() - n); break }
            text += &line;
        }
        text
    }

    pub fn list(&self, query: &str) -> String {
        let words: Vec<String> = query.to_lowercase().split_whitespace().map(String::from).collect();
        let found: String = self.all().iter().filter(|s| { let t = format!("{} {}", s.name, s.description).to_lowercase(); words.iter().all(|w| t.contains(w)) })
            .map(|s| format!("- {}: {}\n", s.name, s.description)).collect();
        if found.is_empty() { "[no skill found]".into() } else { found }
    }

    pub fn view(&self, name: &str, file: Option<&str>) -> Result<String> {
        let s = self.find(name)?;
        let path = inside(&s.folder, file.unwrap_or("SKILL.md"))?;
        let mut text = std::fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
        if text.len() > MOST { text.truncate(text.floor_char_boundary(MOST)); text += "\n[cut here]" }
        if file.is_none() {
            let mut files = vec![];
            others(&s.folder, &s.folder, &mut files);
            text += &format!("\n\n[Folder on the machine of the core: {}]\n", s.folder.display());
            if !files.is_empty() { text += &format!("[Other files of this skill: {}]\n", files.join(", ")) }
        }
        Ok(text)
    }

    pub fn manage(&self, action: &str, name: &str, file: Option<&str>, content: Option<&str>, old: Option<&str>) -> Result<String> {
        ensure!(!name.is_empty() && name.len() <= 64 && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_'), "a skill name is lowercase letters, digits, - and _");
        if action == "create" {
            ensure!(self.find(name).is_err(), "there is a skill named {name} already");
            let content = content.context("create needs content")?;
            checked(content, name)?;
            let folder = self.skills.first().context("the profile has no folder for skills")?.join(name);
            write(&folder.join("SKILL.md"), content)?;
            return Ok(format!("[created {}; chats that start from now on know of it]", folder.display()));
        }
        let s = self.find(name)?;
        let named = file.unwrap_or("SKILL.md");
        let path = inside(&s.folder, named)?;
        match action {
            "write" => { let c = content.context("write needs content")?; if named == "SKILL.md" { checked(c, name)? } write(&path, c)? }
            "patch" => {
                let (old, new) = (old.filter(|o| !o.is_empty()).context("patch needs old")?, content.context("patch needs content")?);
                let text = std::fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
                match text.matches(old).count() { 1 => {} 0 => bail!("old is not in {named}"), n => bail!("old is in {named} {n} times; give more of the text around it") }
                let text = text.replacen(old, new, 1);
                if named == "SKILL.md" { checked(&text, name)? }
                write(&path, &text)?;
            }
            "delete" if file.is_none() => { std::fs::remove_dir_all(&s.folder)?; return Ok(format!("[deleted the skill {name}]")) }
            "delete" => { ensure!(named != "SKILL.md", "without SKILL.md it is no skill; delete all of it"); std::fs::remove_file(&path)? }
            _ => bail!("skill_manage has the actions create, write, patch and delete"),
        }
        Ok(format!("[{name}/{named}: done]"))
    }

    /// Entries of a file of notes.
    pub fn notes(&self, which: &str) -> Vec<String> {
        std::fs::read_to_string(self.home.join(format!("{which}.md"))).unwrap_or_default().split("§").map(|e| e.trim().to_string()).filter(|e| !e.is_empty()).collect()
    }

    pub fn note(&self, action: &str, which: &str, text: Option<&str>, old: Option<&str>) -> Result<String> {
        let most = NOTES.iter().find(|n| n.0 == which).context("target is memory or user")?.1;
        let mut all = self.notes(which);
        let at = |all: &[String]| -> Result<usize> {
            let old = old.filter(|o| !o.is_empty()).context("old is missing")?;
            let found: Vec<usize> = all.iter().enumerate().filter(|(_, e)| e.contains(old)).map(|(n, _)| n).collect();
            match found[..] { [n] => Ok(n), [] => bail!("no entry has that text"), _ => bail!("{} entries have that text; give more of it", found.len()) }
        };
        let text = || text.map(str::trim).filter(|t| !t.is_empty()).context("text is missing");
        match action {
            "add" => { let t = text()?; if !all.iter().any(|e| e == t) { all.push(t.into()) } }
            "replace" => { let n = at(&all)?; all[n] = text()?.into() }
            "remove" => { let n = at(&all)?; all.remove(n); }
            _ => bail!("memory has the actions add, replace and remove"),
        }
        let whole = all.join(SEPARATOR);
        let size = whole.chars().count();
        if size > most && action != "remove" { bail!("that would be {size} characters, and {most} is the most. Shorten or remove entries first. They are:\n{}", self.notes(which).join(SEPARATOR)) }
        write(&self.home.join(format!("{which}.md")), &whole)?;
        Ok(format!("[kept; {size} of {most} characters. Chats that start from now on have it]"))
    }

    pub fn instructions(&self) -> String { std::fs::read_to_string(self.home.join("instructions.md")).unwrap_or_default().trim().into() }
}

fn checked(text: &str, name: &str) -> Result<()> {
    let h = head(text).context("SKILL.md starts with a head between two lines of ---, with name and description")?;
    ensure!(h.name.as_deref() == Some(name), "the name in the head must be {name}");
    ensure!(!h.description.trim().is_empty(), "the head needs a description; it is all a chat sees at first");
    Ok(())
}

fn inside(folder: &Path, file: &str) -> Result<PathBuf> {
    let f = Path::new(file);
    ensure!(!file.is_empty() && f.components().all(|c| matches!(c, Component::Normal(_))), "{file} is not a path inside the skill");
    let path = folder.join(f);
    // A link may lead elsewhere.
    if let (Ok(real), Ok(base)) = (path.canonicalize(), folder.canonicalize()) { ensure!(real.starts_with(base), "{file} leads out of the skill") }
    Ok(path)
}

fn others(base: &Path, folder: &Path, out: &mut Vec<String>) {
    for p in std::fs::read_dir(folder).into_iter().flatten().flatten().map(|e| e.path()) {
        let name = p.strip_prefix(base).unwrap_or(&p).to_string_lossy().into_owned();
        if out.len() >= 60 || name.starts_with('.') || name.contains("__pycache__") { continue }
        if p.is_dir() { others(base, &p, out) } else if name != "SKILL.md" { out.push(name) }
    }
    out.sort();
}

#[cfg(test)]
mod tests {
    use super::*;
    fn shelf() -> (tempfile::TempDir, Shelf) {
        let d = tempfile::tempdir().unwrap();
        let s = Shelf { home: d.path().join("p"), skills: vec![d.path().join("own"), d.path().join("shared")] };
        (d, s)
    }

    #[test]
    fn skills_are_found_read_and_changed() {
        let (d, s) = shelf();
        write(&d.path().join("shared/dev/git/SKILL.md"), "---\nname: git\ndescription: \"Use when\n  committing.\"\n---\nBody").unwrap();
        write(&d.path().join("shared/dev/git/references/a.md"), "A").unwrap();
        write(&d.path().join("shared/.old/x/SKILL.md"), "---\nname: x\n---\n").unwrap();
        write(&d.path().join("shared/broken/SKILL.md"), "no head").unwrap();
        assert_eq!(s.index(), "- broken: \n- git: Use when committing.\n");
        assert!(s.view("git", None).unwrap().contains("[Other files of this skill: references/a.md]") && s.view("git", Some("references/a.md")).unwrap() == "A");
        for bad in ["../broken/SKILL.md", "/etc/passwd", ""] { assert!(s.view("git", Some(bad)).is_err(), "{bad}") }
        std::os::unix::fs::symlink("/etc/passwd", d.path().join("shared/dev/git/link")).unwrap();
        assert!(s.view("git", Some("link")).is_err());

        assert!(s.manage("create", "new", None, Some("text"), None).is_err());
        s.manage("create", "new", None, Some("---\nname: new\ndescription: d\n---\none two one"), None).unwrap();
        assert!(d.path().join("own/new/SKILL.md").exists() && s.list("NEW d").starts_with("- new: d"));
        assert!(s.manage("patch", "new", None, Some("x"), Some("one")).unwrap_err().to_string().contains("2 times"));
        assert!(s.manage("patch", "new", None, Some("other"), Some("name: new")).is_err());
        s.manage("patch", "new", None, Some("three"), Some("two")).unwrap();
        assert!(s.view("new", None).unwrap().contains("one three one"));
        s.manage("write", "new", Some("scripts/a.sh"), Some("x"), None).unwrap();
        s.manage("delete", "new", None, None, None).unwrap();
        assert!(!d.path().join("own/new").exists() && s.manage("delete", "../x", None, None, None).is_err());
    }

    #[test]
    fn notes_keep_to_their_size() {
        let (_d, s) = shelf();
        s.note("add", "memory", Some("first"), None).unwrap();
        s.note("add", "memory", Some("first"), None).unwrap();
        s.note("add", "memory", Some("second"), None).unwrap();
        assert_eq!(s.notes("memory"), ["first", "second"]);
        assert!(s.note("replace", "memory", Some("x"), Some("s")).unwrap_err().to_string().contains("2 entries"));
        s.note("replace", "memory", Some("changed"), Some("fir")).unwrap();
        assert!(s.note("add", "user", Some(&"あ".repeat(1_376)), None).is_err() && s.note("add", "user", Some(&"あ".repeat(1_375)), None).is_ok());
        s.note("remove", "memory", None, Some("second")).unwrap();
        assert_eq!(s.notes("memory"), ["changed"]);
        assert!(s.note("add", "other", Some("x"), None).is_err());
    }
}
