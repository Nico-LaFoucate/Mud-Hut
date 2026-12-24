// SPDX-License-Identifier: Apache-2.0
//! Put files copied from a Windows install into a prefix (the `windows` method's staging step).
//!
//! Windows file names ignore case, the prefix's file system does not: a copied folder goes into the
//! folder the prefix already has under any spelling, never beside it.
//!
//! The prefix may hold other Adobe apps. What they share with the copied one (Common Files, ProgramData,
//! fonts, Adobe's install record) is theirs first: see [`copy_shared`] and [`record_app`].

use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use walkdir::WalkDir;

/// Folders Neutron and Mud Hut look up by this exact spelling. A new prefix gets them so, however
/// the source spells them.
const SPELLINGS: &[&str] =
    &["Fonts", "Program Files", "Program Files (x86)", "ProgramData", "Common Files", "Adobe", "Common"];

/// Where `rel` (a path on the Windows drive) goes in the prefix.
pub fn dest(prefix: &Path, rel: &Path) -> PathBuf {
    let mut cur = prefix.join("drive_c");
    for (i, comp) in rel.components().enumerate() {
        let name = comp.as_os_str().to_string_lossy();
        if i == 0 && name.eq_ignore_ascii_case("windows") {
            // A Windows disk says `Windows`; Wine's and Neutron's folder is always `windows`.
            cur.push("windows");
            continue;
        }
        let want = SPELLINGS.iter().find(|s| name.eq_ignore_ascii_case(s)).copied().unwrap_or(&name);
        cur = crate::source::find_child(&cur, want).unwrap_or_else(|| cur.join(want));
    }
    cur
}

/// What a folder holds already, found whatever the case.
struct Present {
    dir: PathBuf,
    names: HashMap<String, OsString>,
}

impl Present {
    fn of(dir: &Path) -> Present {
        let names = fs::read_dir(dir)
            .map(|rd| rd.flatten().map(|e| (e.file_name().to_string_lossy().to_lowercase(), e.file_name())).collect())
            .unwrap_or_default();
        Present { dir: dir.to_path_buf(), names }
    }

    fn target(&self, name: &OsStr) -> PathBuf {
        let exact = self.dir.join(name);
        if exact.exists() {
            return exact;
        }
        self.names.get(&name.to_string_lossy().to_lowercase()).map(|n| self.dir.join(n)).unwrap_or(exact)
    }
}

/// Files taken out of the way, kept in `<prefix>/.mudhut/replaced/<time>/` under their path in the
/// prefix (with `C` for `drive_c`, see [`crate::snapshot::stored`]). The folder exists only once something is in it.
pub struct Aside {
    prefix: PathBuf,
    root: Option<PathBuf>,
    files: usize,
}

impl Aside {
    pub fn new(prefix: &Path) -> Aside {
        Aside { prefix: prefix.to_path_buf(), root: None, files: 0 }
    }

    /// Where `path` (a file in the prefix) is kept, its folder created.
    fn slot(&mut self, path: &Path) -> Result<PathBuf> {
        let root = self.root.get_or_insert_with(|| {
            let all = crate::state::dir(&self.prefix).join("replaced");
            crate::snapshot::free_name(&all.join(crate::clock::stamp(crate::clock::now_secs())))
        });
        let to = root.join(crate::snapshot::stored(path.strip_prefix(&self.prefix).unwrap_or(path)));
        let parent = to.parent().unwrap_or(root);
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        Ok(to)
    }

    /// Keep `path` as it was before this copy: a second call for the same file changes nothing.
    fn keep_copy(&mut self, path: &Path) -> Result<()> {
        let to = self.slot(path)?;
        if to.exists() {
            return Ok(());
        }
        fs::copy(path, &to).with_context(|| format!("keeping a copy of {}", path.display()))?;
        self.files += 1;
        Ok(())
    }

    fn take(&mut self, path: &Path) -> Result<()> {
        let to = self.slot(path)?;
        if fs::rename(path, &to).is_err() {
            // The folder can be a link to another drive.
            fs::copy(path, &to).and_then(|_| fs::remove_file(path)).with_context(|| format!("moving {} aside", path.display()))?;
        }
        self.files += 1;
        Ok(())
    }

    /// What to tell the user, if anything was kept.
    pub fn note(&self) -> Option<String> {
        let root = self.root.as_ref().filter(|_| self.files > 0)?;
        Some(format!("{} earlier file(s) were replaced or taken out. They are kept in {}", self.files, root.display()))
    }
}

/// Copy one file, with its modification time, so that `dst` is either the old file or the whole new
/// one. With `aside`, the old file is kept there; it moves only once the new one is complete, so a
/// full disk or an unreadable source leaves it where it was.
fn place(src: &Path, dst: &Path, aside: Option<&mut Aside>) -> Result<()> {
    let part = dst.with_file_name(".mudhut-part");
    let _ = fs::remove_file(&part);
    let done = (|| -> Result<()> {
        fs::copy(src, &part)?;
        if let Ok(t) = fs::metadata(src).and_then(|m| m.modified()) {
            let _ = fs::File::open(&part).and_then(|f| f.set_modified(t));
        }
        if let Some(aside) = aside {
            aside.take(dst)?;
        }
        fs::rename(&part, dst)?;
        Ok(())
    })();
    if done.is_err() {
        let _ = fs::remove_file(&part);
    }
    done.with_context(|| format!("copy {}", src.display()))
}

#[derive(PartialEq)]
enum Contents {
    Same,
    /// The file is the beginning of the other one: a copy that was cut off.
    Cut,
    Different,
}

/// How the file `dst` compares to `src`. Reads both: two builds of a file often have the same size.
fn compare(src: &Path, dst: &Path) -> std::io::Result<Contents> {
    let (want, have) = (fs::metadata(src)?.len(), fs::metadata(dst)?.len());
    if have > want {
        return Ok(Contents::Different);
    }
    let mut a = fs::File::open(src)?.take(have);
    let mut b = fs::File::open(dst)?.take(have);
    let (mut x, mut y) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
    let fill = |f: &mut std::io::Take<fs::File>, buf: &mut [u8]| -> std::io::Result<usize> {
        let mut n = 0;
        while n < buf.len() {
            match f.read(&mut buf[n..])? {
                0 => break,
                k => n += k,
            }
        }
        Ok(n)
    };
    loop {
        let n = fill(&mut a, &mut x)?;
        if n != fill(&mut b, &mut y)? || x[..n] != y[..n] {
            return Ok(Contents::Different);
        }
        if n == 0 {
            return Ok(if have == want { Contents::Same } else { Contents::Cut });
        }
    }
}

/// Size and modification time (seconds) of a file.
type Stamp = (u64, i64);

/// The files Mud Hut copied into an app folder, by lowercase path in it: `.mudhut/copied/<folder>.json`.
/// It tells the files of an earlier copy from the user's own and from files changed since. While a
/// copy runs it lists both builds, so a run that was cut off is finished by the next one.
type Listed = BTreeMap<String, Vec<Stamp>>;

fn list_path(prefix: &Path, dst: &Path) -> PathBuf {
    crate::state::dir(prefix).join("copied").join(format!("{}.json", crate::source::folder_name(dst)))
}

fn write_list(path: &Path, list: &Listed) -> Result<()> {
    let part = path.with_extension("json.part");
    fs::create_dir_all(path.parent().unwrap_or(path))
        .and_then(|_| fs::write(&part, serde_json::to_vec(list)?))
        .and_then(|_| fs::rename(&part, path))
        .with_context(|| format!("writing {}", path.display()))
}

fn stamp(path: &Path) -> std::io::Result<Stamp> {
    fs::metadata(path).map(|m| (m.len(), m.mtime()))
}

/// Every file of `src` with its place in `dst` and its key in the list; creates the folders.
fn pair(src: &Path, dst: &Path, key: &str, out: &mut Vec<(PathBuf, PathBuf, String)>) -> Result<()> {
    fs::create_dir_all(dst).with_context(|| format!("creating {}", dst.display()))?;
    let present = Present::of(dst);
    for entry in fs::read_dir(src).with_context(|| format!("reading {}", src.display()))? {
        let entry = entry?;
        let ft = entry.file_type()?;
        let to = present.target(&entry.file_name());
        let key = format!("{key}{}", entry.file_name().to_string_lossy().to_lowercase());
        // symlinks and other node types are ignored (Adobe Windows trees have none)
        if ft.is_dir() {
            pair(&entry.path(), &to, &format!("{key}/"), out)?;
        } else if ft.is_file() {
            out.push((entry.path(), to, key));
        }
    }
    Ok(())
}

/// Copy an app's own folder. Afterwards every file of the source is there with the source's
/// contents, and no file of an earlier copy that this build does not have. The user's own files
/// (plug-ins, presets) stay in place. What is replaced goes `aside`, except an unchanged file of an
/// earlier copy. Returns how many files are there that are not from this copy, with one of them.
pub fn copy_app(
    prefix: &Path,
    src: &Path,
    dst: &Path,
    aside: &mut Aside,
    tick: &mut dyn FnMut(u64),
) -> Result<Option<(usize, String)>> {
    let list = list_path(prefix, dst);
    let before: Listed = fs::read(&list).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let mut files = Vec::new();
    pair(src, dst, "", &mut files)?;
    let mut now = Listed::new();
    for (from, _, key) in &files {
        now.entry(key.clone()).or_default().push(stamp(from).with_context(|| format!("reading {}", from.display()))?);
    }
    let mut both = before.clone();
    for (key, stamps) in &now {
        both.entry(key.clone()).or_default().extend(stamps);
    }
    write_list(&list, &both)?;

    for (from, to, key) in &files {
        let found = if to.exists() {
            compare(from, to).with_context(|| format!("comparing {}", from.display()))?
        } else {
            Contents::Cut
        };
        match found {
            Contents::Same => {}
            Contents::Cut => place(from, to, None)?,
            Contents::Different => {
                let expendable = before.get(key).is_some_and(|s| stamp(to).is_ok_and(|t| s.contains(&t)));
                place(from, to, if expendable { None } else { Some(&mut *aside) })?;
            }
        }
        // The file can carry another time than the source's: an older Mud Hut did not copy it.
        if let Ok(t) = stamp(to) {
            now.entry(key.clone()).or_default().push(t);
        }
        tick(stamp(from)?.0);
    }

    let mut others = Vec::new();
    for entry in WalkDir::new(dst).contents_first(true) {
        let entry = entry?;
        let rel = entry.path().strip_prefix(dst).unwrap_or(entry.path()).to_string_lossy().to_string();
        let key = rel.to_lowercase();
        if entry.file_type().is_dir() {
            // Only a folder this run emptied: the earlier copy had files in it, this build has none.
            let inside = format!("{key}/");
            if !key.is_empty() && before.keys().any(|k| k.starts_with(&inside)) && !now.keys().any(|k| k.starts_with(&inside)) {
                let _ = fs::remove_dir(entry.path());
            }
        } else if before.contains_key(&key) && !now.contains_key(&key) {
            aside.take(entry.path())?;
        } else if !now.contains_key(&key) {
            others.push(rel);
        }
    }
    write_list(&list, &now)?;
    others.sort();
    Ok(others.first().cloned().map(|first| (others.len(), first)))
}

/// Copy a folder Adobe's apps share. A file the prefix does not have is added. A file it has stays,
/// except in a folder whose programs are older than the source's: that folder (and what is below it)
/// takes the source's files, as an installer on Windows would, and the previous ones go `aside`.
pub fn copy_shared(src: &Path, dst: &Path, aside: &mut Aside, tick: &mut dyn FnMut(u64)) -> Result<()> {
    shared_folder(src, dst, false, aside, tick)
}

fn shared_folder(src: &Path, dst: &Path, newer: bool, aside: &mut Aside, tick: &mut dyn FnMut(u64)) -> Result<()> {
    fs::create_dir_all(dst).with_context(|| format!("creating {}", dst.display()))?;
    let present = Present::of(dst);
    let (mut files, mut dirs) = (Vec::new(), Vec::new());
    for entry in fs::read_dir(src).with_context(|| format!("reading {}", src.display()))? {
        let entry = entry?;
        let ft = entry.file_type()?;
        let to = present.target(&entry.file_name());
        // symlinks and other node types are ignored (Adobe Windows trees have none)
        if ft.is_dir() {
            dirs.push((entry.path(), to));
        } else if ft.is_file() {
            files.push((entry.path(), to));
        }
    }

    let (mut up, mut down) = (false, false);
    for (from, to) in &files {
        if let (Some(theirs), Some(ours)) = (crate::pe::file_version(from), crate::pe::file_version(to)) {
            up |= theirs > ours;
            down |= theirs < ours;
        }
    }
    let newer = !down && (up || newer);

    for (from, to) in &files {
        if !to.exists() {
            place(from, to, None)?;
        } else {
            // Adobe's records describe this prefix, not the Windows machine.
            let record = to.extension().is_some_and(|e| e.eq_ignore_ascii_case("db"));
            match compare(from, to).with_context(|| format!("comparing {}", from.display()))? {
                Contents::Cut => place(from, to, None)?,
                Contents::Different if newer && !record => place(from, to, Some(&mut *aside))?,
                _ => {}
            }
        }
        tick(from.metadata()?.len());
    }
    for (from, to) in &dirs {
        shared_folder(from, to, newer, aside, tick)?;
    }
    Ok(())
}

/// Add a copied app to the record of Adobe installs the prefix already has (hdpim.db): the Windows
/// machine's rows for this app replace the prefix's rows for it, and the rows of every other app
/// stay. Its uninstall lists come along. Nothing to do when Windows has no record of the app.
pub fn record_app(prefix: &Path, source: &Path, copy: &crate::install::AppCopy, aside: &mut Aside) -> Result<()> {
    use crate::hdpimdb as db;
    let win = r"C:\Program Files (x86)\Common Files\Adobe\caps\hdpim.db";
    let Some(theirs) = db::win_to_drive(source, win).filter(|p| p.is_file()) else { return Ok(()) };
    let ours = prefix.join(db::DB_REL);
    let (mine, win) = (db::read_file(&ours)?, db::read_file(&theirs)?);
    let folder = crate::source::folder_name(&copy.dir);
    let Some(product) = crate::inventory::record_for(Some(&win), copy.app.sap, &folder) else { return Ok(()) };
    let same_app = |p: &db::Product| {
        p.sap == product.sap && (crate::inventory::names_folder(p, &folder) || (p.base().is_some() && p.base() == product.base()))
    };
    let (stale, others): (Vec<_>, Vec<_>) = mine.products.iter().partition(|p| same_app(p));

    let lists = |p: &db::Product| -> Vec<String> {
        p.package_meta.values().filter_map(|m| m.get("UninstallPIMX")).map(|w| w.to_lowercase()).collect()
    };
    let in_use: Vec<String> = others.iter().flat_map(|p| lists(p)).collect();
    for w in lists(product).into_iter().filter(|w| !in_use.contains(w)) {
        let (Some(from), Some(to)) = (db::win_to_drive(source, &w), db::win_to_prefix(prefix, &w)) else { continue };
        if from.is_file() && to.is_file() && compare(&from, &to)? != Contents::Same {
            place(&from, &to, Some(&mut *aside))?;
        }
    }

    if stale.len() == 1 && stale[0] == product {
        return Ok(());
    }
    aside.keep_copy(&ours)?;
    db::import(&ours, &theirs, product, &stale)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An empty folder for one test.
    fn root(tag: &str) -> PathBuf {
        let r = std::env::temp_dir().join(format!("mudhut-stage-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&r);
        fs::create_dir_all(&r).unwrap();
        r
    }

    fn put(base: &Path, files: &[(&str, &str)]) {
        for (rel, text) in files {
            let p = base.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, text).unwrap();
        }
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into()).collect();
        v.sort();
        v
    }

    const DB: &str = "Program Files (x86)/Common Files/Adobe/caps/hdpim.db";

    fn record<'a>(sap: &'a str, codex: &'a str, meta: &'a [(&'a str, &'a str)]) -> (&'a str, &'a str, &'a [(&'a str, &'a str)], &'a [(&'a str, &'a str)]) {
        (sap, codex, meta, &[])
    }

    const PR: &[(&str, &str)] = &[("BaseVersion", "26.0"), ("BuildVersion", "26.3.0.93"), ("InstallDir", "C:\\Program Files\\Adobe"),
        ("AppLaunch", "[INSTALLDIR]\\Adobe Premiere Pro 2026\\Adobe Premiere Pro.exe")];
    const PR_WIN: &[(&str, &str)] = &[("BaseVersion", "26.0"), ("BuildVersion", "26.1.0.1"), ("InstallDir", "C:\\Program Files\\Adobe"),
        ("AppLaunch", "[INSTALLDIR]\\Adobe Premiere Pro 2026\\Adobe Premiere Pro.exe")];
    const PS_OLD: &[(&str, &str)] = &[("BaseVersion", "27.0"), ("BuildVersion", "27.8.0.13"), ("InstallDir", "C:\\Program Files\\Adobe\\Adobe Photoshop 2026")];
    const PS_NEW: &[(&str, &str)] = &[("BaseVersion", "27.0"), ("BuildVersion", "27.11.0.26"), ("InstallDir", "C:\\Program Files\\Adobe\\Adobe Photoshop 2026")];

    fn builds(prefix: &Path) -> Vec<String> {
        let db = crate::hdpimdb::Db::read(prefix).unwrap().unwrap();
        let mut v: Vec<String> = db.products.iter().map(|p| format!("{} {}", p.sap, p.build().unwrap_or("?"))).collect();
        v.sort();
        v
    }

    /// Every file under `.mudhut/replaced`, by its path in the prefix (`C` for `drive_c`).
    fn kept(prefix: &Path) -> Vec<(String, String)> {
        let all = crate::state::dir(prefix).join("replaced");
        let mut v: Vec<(String, String)> = WalkDir::new(&all)
            .into_iter()
            .flatten()
            .filter(|e| e.file_type().is_file())
            .map(|e| {
                let rel: PathBuf = e.path().strip_prefix(&all).unwrap().components().skip(1).collect();
                (rel.display().to_string(), String::from_utf8_lossy(&fs::read(e.path()).unwrap()).into())
            })
            .collect();
        v.sort();
        v
    }

    // Premiere came from Adobe's installer; Photoshop is copied from a Windows PC that has its own Premiere.
    #[test]
    fn a_copy_adds_its_app_to_the_prefixs_record_and_keeps_the_others() {
        let r = root("record");
        let (src, prefix) = (r.join("c"), r.join("prefix"));
        put(&src, &[("Program Files/Adobe/Adobe Photoshop 2026/Photoshop.exe", "MZ")]);
        crate::hdpimdb::tests::make_db(&src.join(DB), &[record("PHSP", "27.11", PS_NEW), record("PPRO", "26.1", PR_WIN)]);
        let ours = prefix.join("drive_c").join(DB);

        // The prefix's Photoshop row is an older build of the same app: it is replaced.
        crate::hdpimdb::tests::make_db(&ours, &[record("PPRO", "26.3", PR), record("PHSP", "27.8", PS_OLD)]);
        assert_eq!(fs::metadata(&ours).unwrap().len(), fs::metadata(src.join(DB)).unwrap().len(), "same size, the silent case");
        stage_photoshop(&src, &prefix);
        assert_eq!(builds(&prefix), ["PHSP 27.11.0.26", "PPRO 26.3.0.93"]);
        assert_eq!(kept(&prefix).len(), 1, "the previous record is kept: {:?}", kept(&prefix));
        assert!(kept(&prefix)[0].0.ends_with("caps/hdpim.db"));
        assert_eq!(names(ours.parent().unwrap()), ["hdpim.db"], "no journal left");

        // The same copy again changes nothing.
        stage_photoshop(&src, &prefix);
        assert_eq!(kept(&prefix).len(), 1);

        // A record Mud Hut cannot read is left alone, and the copy still succeeds.
        fs::write(&ours, "not a database").unwrap();
        stage_photoshop(&src, &prefix);
        assert_eq!(fs::read_to_string(&ours).unwrap(), "not a database");
        let _ = fs::remove_dir_all(&r);
    }

    // `--suite`: every app changes the record, the kept one is from before all of them.
    #[test]
    fn copying_two_apps_keeps_the_record_from_before_both() {
        let r = root("suite");
        let (src, prefix) = (r.join("c"), r.join("prefix"));
        put(&src, &[
            ("Program Files/Adobe/Adobe Photoshop 2026/Photoshop.exe", "MZ"),
            ("Program Files/Adobe/Adobe Premiere Pro 2026/Adobe Premiere Pro.exe", "MZ"),
        ]);
        crate::hdpimdb::tests::make_db(&src.join(DB), &[record("PHSP", "27.11", PS_NEW), record("PPRO", "26.1", PR_WIN)]);
        let ours = prefix.join("drive_c").join(DB);
        crate::hdpimdb::tests::make_db(&ours, &[record("PPRO", "26.3", PR), record("PHSP", "27.8", PS_OLD), record("AUDT", "26.0", &[])]);
        let first = fs::read(&ours).unwrap();
        let acq = crate::windows::acquire(Some(&src), None, true).unwrap();
        crate::install::stage(&crate::output::Emitter::new(true), &prefix, &acq).unwrap();
        assert_eq!(builds(&prefix), ["AUDT ?", "PHSP 27.11.0.26", "PPRO 26.1.0.1"]);
        assert_eq!(kept(&prefix).len(), 1);
        let all = crate::state::dir(&prefix).join("replaced");
        let saved = all.join(&names(&all)[0]).join("C").join(DB);
        assert!(fs::read(saved).unwrap() == first, "the record from before the copy");
        let _ = fs::remove_dir_all(&r);
    }

    #[test]
    fn the_copied_apps_uninstall_list_goes_with_its_record() {
        let r = root("pimx");
        let (src, prefix) = (r.join("c"), r.join("prefix"));
        let list = "Program Files (x86)/Common Files/Adobe/Installers/uninstallXml/PHSP.pimx";
        let win = "C:\\Program Files (x86)\\Common Files\\Adobe\\Installers\\uninstallXml\\PHSP.pimx";
        put(&src, &[("Program Files/Adobe/Adobe Photoshop 2026/Photoshop.exe", "MZ"), (list, "new list")]);
        put(&prefix.join("drive_c"), &[(list, "old list")]);
        for (db, codex, meta) in [(src.join(DB), "27.11", PS_NEW), (prefix.join("drive_c").join(DB), "27.8", PS_OLD)] {
            crate::hdpimdb::tests::make_db(&db, &[record("PHSP", codex, meta)]);
            rusqlite::Connection::open(&db)
                .unwrap()
                .execute("INSERT INTO package_installation_meta_info VALUES ('PHSP', ?1, '64-bit', 'Core', '1', 'UninstallPIMX', ?2)", [codex, win])
                .unwrap();
        }
        stage_photoshop(&src, &prefix);
        assert_eq!(fs::read_to_string(prefix.join("drive_c").join(list)).unwrap(), "new list");
        assert!(kept(&prefix).iter().any(|(p, t)| p.ends_with("PHSP.pimx") && t == "old list"));
        let _ = fs::remove_dir_all(&r);
    }

    // Copy, update Photoshop on the Windows PC, copy again.
    #[test]
    fn a_second_copy_leaves_exactly_the_new_build_and_the_users_own_files() {
        let r = root("again");
        let (old, new, prefix) = (r.join("old"), r.join("new"), r.join("prefix"));
        let app = "Program Files/Adobe/Adobe Photoshop 2026";
        put(&old.join(app), &[
            ("Photoshop.exe", "MZ 27.8"), ("a.dll", "old1"), ("Required/gone.dll", "gone"), ("Presets/set.xml", "set1"), ("same.txt", "same"),
        ]);
        put(&new.join(app), &[("Photoshop.exe", "MZ 27.9"), ("a.dll", "new2"), ("Presets/set.xml", "set2"), ("same.txt", "same")]);
        stage_photoshop(&old, &prefix);
        assert!(kept(&prefix).is_empty());
        let there = prefix.join("drive_c").join(app);
        put(&there, &[("Plug-ins/mine.8bf", "mine"), ("Presets/set.xml", "edited by the user")]);
        stage_photoshop(&new, &prefix);

        let text = |rel: &str| fs::read_to_string(there.join(rel)).unwrap();
        assert_eq!((text("Photoshop.exe").as_str(), text("a.dll").as_str()), ("MZ 27.9", "new2"));
        assert_eq!(text("Presets/set.xml"), "set2");
        assert_eq!(names(&there), ["Photoshop.exe", "Plug-ins", "Presets", "a.dll", "same.txt"], "no file of the old build only");
        assert_eq!(text("Plug-ins/mine.8bf"), "mine");
        let k: Vec<(String, String)> = kept(&prefix).into_iter().map(|(p, t)| (p.rsplit('/').next().unwrap().to_string(), t)).collect();
        assert_eq!(k, [("set.xml".into(), "edited by the user".into()), ("gone.dll".to_string(), "gone".to_string())]);
        let _ = fs::remove_dir_all(&r);
    }

    #[test]
    fn a_second_copy_that_stopped_is_finished_by_the_next() {
        use std::os::unix::fs::PermissionsExt;
        let r = root("stopped");
        let (old, new, prefix) = (r.join("old"), r.join("new"), r.join("prefix"));
        let app = "Program Files/Adobe/Adobe Photoshop 2026";
        put(&old.join(app), &[("Photoshop.exe", "MZ 27.8"), ("a.dll", "old1"), ("b.dll", "old1"), ("Required/gone.dll", "gone")]);
        put(&new.join(app), &[("Photoshop.exe", "MZ 27.9"), ("a.dll", "new2"), ("b.dll", "new2")]);
        stage_photoshop(&old, &prefix);
        let unreadable = new.join(app).join("b.dll");
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0)).unwrap();
        let em = crate::output::Emitter::new(true);
        let acq = crate::windows::acquire(Some(&new), Some("photoshop"), false).unwrap();
        assert!(crate::install::stage(&em, &prefix, &acq).is_err());
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o644)).unwrap();
        stage_photoshop(&new, &prefix);
        let there = prefix.join("drive_c").join(app);
        assert_eq!(names(&there), ["Photoshop.exe", "a.dll", "b.dll"]);
        for f in ["Photoshop.exe", "a.dll", "b.dll"] {
            assert_eq!(fs::read(there.join(f)).unwrap(), fs::read(new.join(app).join(f)).unwrap());
        }
        assert_eq!(kept(&prefix), [(format!("C/{app}/Required/gone.dll"), "gone".to_string())]);
        let _ = fs::remove_dir_all(&r);
    }

    // The disk is full, or the Windows disk has a bad file: the app that worked keeps its file.
    #[test]
    fn a_file_that_cannot_be_copied_does_not_take_the_old_one_away() {
        use std::os::unix::fs::PermissionsExt;
        let r = root("unreadable");
        let (from, to) = (r.join("new.dll"), r.join("drive_c/a.dll"));
        put(&r, &[("new.dll", "new2"), ("drive_c/a.dll", "old1")]);
        let mut aside = Aside::new(&r);
        fs::set_permissions(&from, fs::Permissions::from_mode(0)).unwrap();
        assert!(place(&from, &to, Some(&mut aside)).is_err());
        assert_eq!(fs::read_to_string(&to).unwrap(), "old1");
        assert_eq!((aside.note(), names(to.parent().unwrap())), (None, vec!["a.dll".to_string()]));

        fs::set_permissions(&from, fs::Permissions::from_mode(0o644)).unwrap();
        place(&from, &to, Some(&mut aside)).unwrap();
        assert_eq!(fs::read_to_string(&to).unwrap(), "new2");
        assert!(aside.note().is_some());
        assert_eq!(kept(&r), [("C/a.dll".to_string(), "old1".to_string())]);
        let _ = fs::remove_dir_all(&r);
    }

    // A folder Mud Hut has no list for: an older Mud Hut's copy, or Adobe's own installer.
    #[test]
    fn a_copy_over_an_unlisted_folder_keeps_what_it_replaces() {
        let r = root("unlisted");
        let (src, prefix) = (r.join("c"), r.join("prefix"));
        let app = "Program Files/Adobe/Adobe Photoshop 2026";
        put(&src.join(app), &[("Photoshop.exe", "MZ 27.9"), ("big.bin", "0123456789")]);
        let there = prefix.join("drive_c").join(app);
        put(&there, &[("photoshop.exe", "MZ 27.8"), ("big.bin", "0123"), ("Plug-ins/mine.8bf", "mine")]);
        stage_photoshop(&src, &prefix);
        assert_eq!(names(&there), ["Plug-ins", "big.bin", "photoshop.exe"]);
        assert_eq!(fs::read_to_string(there.join("photoshop.exe")).unwrap(), "MZ 27.9");
        assert_eq!(fs::read_to_string(there.join("big.bin")).unwrap(), "0123456789", "a cut-off copy is finished");
        assert_eq!(fs::read_to_string(there.join("Plug-ins/mine.8bf")).unwrap(), "mine");
        assert_eq!(kept(&prefix), [(format!("C/{app}/photoshop.exe"), "MZ 27.8".to_string())]);

        // From now on the folder is listed, also the files that were the same but had another time.
        put(&src.join(app), &[("same.txt", "same")]);
        put(&there, &[("same.txt", "same")]);
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        fs::File::open(there.join("same.txt")).unwrap().set_modified(old).unwrap();
        stage_photoshop(&src, &prefix);
        put(&src.join(app), &[("same.txt", "next")]);
        stage_photoshop(&src, &prefix);
        assert_eq!(fs::read_to_string(there.join("same.txt")).unwrap(), "next");
        assert_eq!(kept(&prefix).len(), 1, "an unchanged file of the earlier copy is not kept: {:?}", kept(&prefix));
        let _ = fs::remove_dir_all(&r);
    }

    #[test]
    fn shared_files_change_only_for_newer_programs() {
        let r = root("shared");
        let (src, prefix) = (r.join("c"), r.join("prefix"));
        let c = prefix.join("drive_c");
        let common = "Program Files/Common Files/Adobe";
        put(&src, &[("Program Files/Adobe/Adobe Photoshop 2026/Photoshop.exe", "MZ")]);
        let exe = |base: &Path, rel: &str, version: [u16; 4], tail: &str| {
            let p = base.join(common).join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            let mut b = crate::pe::tests::pe_with_version(version);
            b.extend(tail.as_bytes());
            fs::write(p, b).unwrap();
        };
        // Older in the source: everything stays. Newer: the folder moves up as a whole.
        exe(&src, "Older/lib.dll", [1, 0, 0, 0], "");
        exe(&c, "Older/lib.dll", [2, 0, 0, 0], "");
        exe(&src, "Newer/lib.dll", [27, 9, 0, 0], "");
        exe(&c, "Newer/lib.dll", [27, 8, 0, 0], "");
        put(&src.join(common), &[
            ("Older/notes.txt", "from 1"), ("Older/extra.txt", "extra"),
            ("Newer/js/app.js", "from 27.9"), ("Newer/pim.db", "windows"),
            ("Presets/list.xml", "windows"), ("Cut/data.bin", "0123456789"),
        ]);
        put(&c.join(common), &[
            ("Older/notes.txt", "from 2"),
            ("Newer/js/app.js", "from 27.8"), ("Newer/pim.db", "prefix"),
            ("Presets/list.xml", "prefix"), ("Cut/data.bin", "01234"),
        ]);
        stage_photoshop(&src, &prefix);
        let text = |rel: &str| fs::read_to_string(c.join(common).join(rel)).unwrap();
        let version = |rel: &str| crate::pe::file_version(&c.join(common).join(rel)).unwrap();
        assert_eq!(version("Older/lib.dll"), [2, 0, 0, 0]);
        assert_eq!(text("Older/notes.txt"), "from 2");
        assert_eq!(text("Older/extra.txt"), "extra", "a file the prefix lacks is added");
        assert_eq!(version("Newer/lib.dll"), [27, 9, 0, 0]);
        assert_eq!(text("Newer/js/app.js"), "from 27.9");
        assert_eq!(text("Newer/pim.db"), "prefix", "Adobe's record of what is in this prefix");
        assert_eq!(text("Presets/list.xml"), "prefix");
        assert_eq!(text("Cut/data.bin"), "0123456789", "a cut-off copy is finished");
        let kept: Vec<String> = kept(&prefix).into_iter().map(|(p, _)| p.rsplit('/').next().unwrap().to_string()).collect();
        assert_eq!(kept, ["app.js", "lib.dll"]);
        let _ = fs::remove_dir_all(&r);
    }

    fn stage_photoshop(source: &Path, prefix: &Path) {
        let em = crate::output::Emitter::new(true);
        let acq = crate::windows::acquire(Some(source), Some("photoshop"), false).unwrap();
        crate::install::stage(&em, prefix, &acq).unwrap();
    }

    // An update of Premiere, then Photoshop copied from Windows: they share Adobe's record.
    #[test]
    fn a_rollback_is_refused_after_another_app_was_copied_from_windows() {
        let r = root("rollback");
        let (src, prefix) = (r.join("c"), r.join("prefix"));
        put(&src, &[("Program Files/Adobe/Adobe Photoshop 2026/Photoshop.exe", "MZ")]);
        crate::hdpimdb::tests::make_db(&src.join(DB), &[record("PHSP", "27.11", PS_NEW)]);
        put(&prefix, &[("drive_c/Program Files/Adobe/Adobe Premiere Pro 2026/Adobe Premiere Pro.exe", "MZ")]);
        crate::hdpimdb::tests::make_db(&prefix.join("drive_c").join(DB), &[record("PPRO", "26.3", PR)]);
        let scope = crate::snapshot::scope(&prefix, "drive_c/Program Files/Adobe/Adobe Premiere Pro 2026", None, &[]);
        let (dir, mut meta) = crate::snapshot::create(&prefix, "premiere", "PPRO", Some("26.1.0.1"), Some("26.3.0.93"), scope).unwrap();
        crate::snapshot::commit(&prefix, &dir, &mut meta).unwrap();
        crate::snapshot::check_unchanged(&prefix, &dir, &meta).unwrap();
        stage_photoshop(&src, &prefix);
        let e = crate::snapshot::check_unchanged(&prefix, &dir, &meta).unwrap_err().to_string();
        assert!(e.contains("Photoshop 27.11 was installed"), "{e}");
        let _ = fs::remove_dir_all(&r);
    }

    // The update could not be undone because another app changed since; the user was told to install
    // the app again, and did, from Windows.
    #[test]
    fn a_cut_off_update_is_not_undone_over_a_new_copy_of_the_app() {
        let r = root("cutoff");
        let (src, prefix) = (r.join("c"), r.join("prefix"));
        let app = "drive_c/Program Files/Adobe/Adobe Photoshop 2026";
        put(&src, &[("Program Files/Adobe/Adobe Photoshop 2026/Photoshop.exe", "MZ windows")]);
        put(&prefix, &[(&format!("{app}/Photoshop.exe"), "MZ before")]);
        let db = prefix.join("drive_c").join(DB);
        crate::hdpimdb::tests::make_db(&db, &[record("PHSP", "27.8", PS_OLD)]);
        let scope = crate::snapshot::scope(&prefix, app, None, &[]);
        crate::snapshot::create(&prefix, "photoshop", "PHSP", Some("27.8.0.13"), Some("27.11.0.26"), scope).unwrap();
        put(&prefix, &[(&format!("{app}/Photoshop.exe"), "MZ half")]);
        crate::hdpimdb::tests::make_db(&db, &[record("PHSP", "27.8", PS_OLD), record("PPRO", "26.3", PR)]);
        let em = crate::output::Emitter::new(true);
        let mut lock = crate::state::job_lock(&prefix, "install").unwrap();
        assert!(!crate::update::finish_cut_off(&em, &prefix, &mut lock).unwrap());
        stage_photoshop(&src, &prefix);
        // Premiere is removed: nothing would stand in the way any more.
        crate::hdpimdb::tests::make_db(&db, &[record("PHSP", "27.8", PS_OLD)]);
        assert!(!crate::update::finish_cut_off(&em, &prefix, &mut lock).unwrap());
        assert_eq!(fs::read_to_string(prefix.join(app).join("Photoshop.exe")).unwrap(), "MZ windows");
        drop(lock);
        let _ = fs::remove_dir_all(&r);
    }

    // A real Windows disk spells it `Windows`; so may every other folder.
    #[test]
    fn windows_spellings_join_the_prefixs_own_folders() {
        for existing in [true, false] {
            let r = root(&format!("case-{existing}"));
            let (src, prefix) = (r.join("c"), r.join("prefix"));
            put(&src, &[
                ("Windows/Fonts/x.ttf", "font"),
                ("Program Files/ADOBE/Adobe Photoshop 2026/Photoshop.exe", "MZ"),
                ("Program Files/Common Files/Adobe/Plug-Ins/CC/new.8bi", "new"),
            ]);
            if existing {
                put(&prefix, &[
                    ("drive_c/windows/system32/ntdll.dll", "wine"),
                    ("drive_c/Program Files/Common Files/Adobe/plug-ins/cc/own.8bi", "own"),
                ]);
            }
            stage_photoshop(&src, &prefix);
            let c = prefix.join("drive_c");
            assert_eq!(fs::read_to_string(c.join("windows/Fonts/x.ttf")).unwrap(), "font");
            assert_eq!(names(&c), ["Program Files", "windows"]);
            assert!(c.join("Program Files/Adobe/Adobe Photoshop 2026/Photoshop.exe").is_file());
            let shared = c.join("Program Files/Common Files/Adobe");
            assert_eq!(names(&shared).len(), 1, "one plug-in folder: {:?}", names(&shared));
            if existing {
                assert_eq!(names(&shared.join("plug-ins/cc")), ["new.8bi", "own.8bi"]);
            }
            let _ = fs::remove_dir_all(&r);
        }
    }
}
