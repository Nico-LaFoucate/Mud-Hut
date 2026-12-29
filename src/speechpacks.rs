// SPDX-License-Identifier: Apache-2.0
//! `mudhut speech-packs [list|add|remove] [LANG]... --prefix P`: the speech-to-text language packs of
//! an installed Premiere Pro or Media Encoder, one language at a time.
//!
//! Adobe ships one pack per spoken language (16 of them, about 900 MB each) as optional modules of
//! the app, `<SAP>-esl_lp_<lang>`. Premiere looks for the pack in
//! `Common Files\Adobe\Premiere Pro\<base>\SpeechESL\<engine version>\<lang>`; when the folder is not
//! there it asks the Creative Cloud app to download it, over Creative Cloud's own pipe. Without
//! Creative Cloud nobody answers, and Transcribe stays on empty cards ("Estimated: -") for good (lab
//! 2026-12-29, Premiere Pro 26.5.2). So the pack has to be installed beforehand.
//!
//! Adding a pack is Adobe's own module install: a baseline request for the installed build that names
//! the recorded modules plus the new ones, with only the new packages staged and no dependencies. HDPIM
//! answers "There are some additional modules to install for sapCode PPRO", unpacks those packages, adds
//! the modules to its record and leaves the app and the shared components alone (lab 2026-12-29).
//! Because nothing else is staged, HDPIM cannot reinstall another part of the app by mistake: it checks
//! that every package it selected is there before it changes anything (error 182).
//!
//! 🚨 HDPIM selects a package again when a folder it owns is gone, and the app's core package owns
//! folders in the user's profile (`AppData\Roaming\Adobe\Premiere Pro\27.0`): someone who deleted their
//! preferences could not add a pack (error 182). Those folders are made again, empty, first.
//!
//! Updates keep the packs: they install exactly the modules in Adobe's record (`update_plan_opts`).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::{json, Value};

use crate::failure::{Failure, EX_BADPREFIX, EX_FAIL, EX_NET};
use crate::feed::Manifest;
use crate::hdpimdb::Product;
use crate::output::Emitter;
use crate::remove::Target;

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Action {
    /// Which packs are installed, and which ones Adobe has.
    List,
    /// Download and install packs.
    Add,
    /// Remove packs with Adobe's own uninstaller.
    Remove,
}

pub struct Opts {
    pub action: Action,
    pub langs: Vec<String>,
    pub prefix: PathBuf,
    pub app: Option<String>,
    pub version: Option<String>,
    pub dry_run: bool,
    pub keep_download: bool,
}

/// The apps with speech packs: catalog id, and the app's folder under `Common Files\Adobe`.
const APPS: &[(&str, &str)] = &[("premiere", "Premiere Pro"), ("mediaencoder", "Adobe Media Encoder")];

/// `--app`: the catalog id, or the names people type for these two.
fn app_id(name: &str) -> Option<&'static str> {
    match name.to_ascii_lowercase().replace([' ', '-', '_'], "").as_str() {
        "premiere" | "premierepro" => Some("premiere"),
        "mediaencoder" | "ame" => Some("mediaencoder"),
        _ => None,
    }
}

/// Whether `install --speech-pack` makes sense for this app.
pub fn has_packs(id: &str) -> bool {
    APPS.iter().any(|(a, _)| *a == id)
}

/// One pack as Adobe's manifest has it.
#[derive(Clone, Debug, PartialEq)]
pub struct Pack {
    /// Adobe's code: "en", "pt", "cmn".
    pub lang: String,
    /// "Portuguese".
    pub name: String,
    pub module: String,
    pub packages: Vec<String>,
    pub download_bytes: u64,
    pub installed_bytes: u64,
    /// Creative Cloud downloads it by itself after the app (Adobe's "Deferred": English).
    pub automatic: bool,
}

/// "en" from "PPRO-esl_lp_en".
fn lang_of(module: &str) -> Option<&str> {
    module.split_once("-esl_lp_").map(|(_, l)| l).filter(|l| !l.is_empty())
}

/// The packs of this build, by language name.
pub fn packs_in(manifest: &Manifest) -> Vec<Pack> {
    let mut v: Vec<Pack> = manifest
        .module_list()
        .into_iter()
        .filter_map(|m| {
            let lang = lang_of(&m.id)?.to_string();
            let name = m.display_name.split_once('(').and_then(|(_, r)| r.rsplit_once(')')).map(|(n, _)| n.trim().to_string());
            let of = |f: fn(&crate::feed::Package) -> u64| manifest.packages.package.iter().filter(|p| m.packages.contains(&p.name)).map(f).sum();
            Some(Pack {
                name: name.filter(|n| !n.is_empty()).unwrap_or_else(|| lang.clone()),
                lang,
                download_bytes: of(|p| p.download_size),
                installed_bytes: of(|p| p.extract_size),
                automatic: m.deployment.eq_ignore_ascii_case("Deferred"),
                module: m.id,
                packages: m.packages,
            })
        })
        .collect();
    v.sort_by(|a, b| a.name.cmp(&b.name));
    v
}

/// The pack for what the user typed: Adobe's code, the language's English name, or a locale
/// ("pt_BR", "en-US"). Chinese is "cmn" and Cantonese "yue" at Adobe; "zh" means the first.
fn find_pack<'a>(packs: &'a [Pack], typed: &str) -> Option<&'a Pack> {
    let t = typed.trim().to_lowercase().replace('_', "-");
    let by_code = |c: &str| packs.iter().find(|p| p.lang == c);
    let short = t.split('-').next().unwrap_or("");
    by_code(&t)
        .or_else(|| packs.iter().find(|p| p.name.to_lowercase() == t))
        .or_else(|| match (t.as_str(), short) {
            ("mandarin", _) => by_code("cmn"),
            ("cantonese", _) | ("zh-hk", _) => by_code("yue"),
            (_, "zh") => by_code("cmn"),
            (_, "nb" | "nn") => by_code("no"),
            _ => by_code(short),
        })
}

/// The packs for `langs`, each once. Err names the languages there are.
pub fn choose_packs(packs: &[Pack], langs: &[String], app: &str) -> Result<Vec<Pack>> {
    let mut out: Vec<Pack> = Vec::new();
    for l in langs {
        let Some(p) = find_pack(packs, l) else {
            let have: Vec<String> = packs.iter().map(|p| format!("{} ({})", p.lang, p.name)).collect();
            let there = if have.is_empty() { format!("This version of {app} has no speech-to-text packs.") } else { format!("There are: {}.", have.join(", ")) };
            return Err(Failure::new("unknown-language", EX_FAIL, format!("{app} has no speech-to-text pack for \"{l}\". {there} Nothing was changed."))
                .with("prefix_changed", false)
                .with("languages", json!(packs.iter().map(|p| &p.lang).collect::<Vec<_>>()))
                .into());
        };
        if !out.contains(p) {
            out.push(p.clone());
        }
    }
    Ok(out)
}

fn names(packs: &[Pack]) -> String {
    crate::busy::name_list(&packs.iter().map(|p| p.name.clone()).collect::<Vec<_>>())
}

fn mb(b: u64) -> String {
    format!("{:.0} MB", b as f64 / 1e6)
}

fn unchanged(code: &'static str, message: String) -> anyhow::Error {
    Failure::new(code, EX_FAIL, format!("{message} Nothing was changed.")).with("prefix_changed", false).into()
}

/// The pack folders on disk for (app, base): language -> folder. `SpeechESL\<engine>\<lang>`; the
/// engine version differs between builds, so every one is looked at.
fn folders(prefix: &Path, id: &str, base: &str) -> Vec<(String, PathBuf)> {
    let Some((_, dir)) = APPS.iter().find(|(a, _)| *a == id) else { return vec![] };
    let root = prefix.join("drive_c/Program Files/Common Files/Adobe").join(dir).join(base).join("SpeechESL");
    let subdirs = |d: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(d).map(|r| r.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect()).unwrap_or_default()
    };
    let mut v: Vec<(String, PathBuf)> = subdirs(&root)
        .iter()
        .flat_map(|engine| subdirs(engine))
        .filter_map(|d| Some((d.file_name()?.to_str()?.to_string(), d)))
        .collect();
    v.sort();
    v
}

/// An installed Premiere Pro or Media Encoder with Adobe's record.
#[derive(Clone)]
struct Installed {
    cat: crate::catalog::App,
    name: String,
    target: Target,
}

impl Installed {
    fn product(&self) -> &Product {
        &self.target.product
    }
    fn base(&self) -> String {
        self.product().base().unwrap_or_default().to_string()
    }
    fn platform(&self) -> String {
        self.product().meta.get("Platform").cloned().unwrap_or_else(|| "win64".into())
    }
    fn label(&self) -> String {
        format!("{} {}", self.name, self.target.label())
    }
    fn json(&self) -> Value {
        json!({"app": self.cat.id, "name": self.name, "version": self.target.build, "year": self.target.year, "base": self.base()})
    }
}

/// The installed apps with speech packs that match `--app` and `--version`, and the names of copies
/// that have no record of Adobe's (nothing can be added to those).
fn installed(prefix: &Path, app: Option<&str>, version: Option<&str>) -> Result<(Vec<Installed>, Vec<String>)> {
    let want = match app {
        Some(a) => Some(app_id(a).ok_or_else(|| {
            unchanged("unknown-app", format!("Only Premiere Pro and Media Encoder have speech-to-text packs (--app premiere or --app mediaencoder), not \"{a}\"."))
        })?),
        None => None,
    };
    let db = crate::hdpimdb::Db::read(prefix)?.unwrap_or(crate::hdpimdb::Db { products: vec![] });
    let mut found = Vec::new();
    for (id, _) in APPS.iter().filter(|(id, _)| want.is_none_or(|w| w == *id)) {
        let Some(cat) = crate::catalog::find(id) else { continue };
        for p in db.products_for(cat.sap) {
            let target = Target::from(p);
            // A record copied from Windows can name an app whose folder is not here.
            let there = target.dir.as_deref().and_then(|d| crate::hdpimdb::win_to_prefix(prefix, d)).is_some_and(|d| d.is_dir());
            if there && version.is_none_or(|v| target.matches(v)) {
                found.push(Installed { name: cat.name.trim_end_matches(" (experimental)").to_string(), cat: cat.clone(), target });
            }
        }
    }
    let copies = crate::inventory::inventory(&prefix.display().to_string())
        .map(|inv| {
            inv.apps
                .into_iter()
                .filter(|a| has_packs(&a.id) && want.is_none_or(|w| w == a.id) && a.managed_by == crate::inventory::Managed::AdoptNeeded)
                .map(|a| match a.year {
                    Some(y) => format!("{} {y}", a.name.trim_end_matches(" (experimental)")),
                    None => a.name,
                })
                .collect()
        })
        .unwrap_or_default();
    Ok((found, copies))
}

/// The one app to change. Without `--app`: Premiere Pro when it is installed, else Media Encoder.
/// Several yearly versions need `--version`.
fn choose(found: &[Installed], copies: &[String], version: Option<&str>) -> Result<Installed> {
    let Some(first) = found.first() else {
        if !copies.is_empty() {
            return Err(unchanged("not-recorded", format!(
                "{} was copied without Adobe's records, so Adobe's installer cannot add a speech-to-text pack to it. Update it with \
                 Mud Hut first (that records it), or install it with `--method download`.", crate::busy::name_list(copies))));
        }
        let v = version.map(|v| format!(" {v}")).unwrap_or_default();
        return Err(unchanged("not-installed", format!("Neither Premiere Pro{v} nor Media Encoder{v} is installed in this prefix.")));
    };
    let mine: Vec<&Installed> = found.iter().filter(|i| i.cat.id == first.cat.id).collect();
    if mine.len() > 1 {
        let t = &first.target;
        return Err(Failure::new("ambiguous", EX_FAIL, format!(
                "{} is installed more than once here: {}. Say which with --version (e.g. --version {}). Nothing was changed.",
                first.name,
                mine.iter().map(|i| i.target.label()).collect::<Vec<_>>().join(", "),
                t.year.clone().unwrap_or_else(|| t.build.clone())))
            .with("prefix_changed", false)
            .with("versions", json!(mine.iter().map(|i| i.target.build.clone()).collect::<Vec<_>>()))
            .into());
    }
    Ok(first.clone())
}

/// Adobe's manifest of exactly the installed build (kept for good once fetched).
fn manifest_of(ledger: &crate::ledger::Ledger, i: &Installed) -> Result<(Manifest, String)> {
    let guid = i.product().build_guid().ok_or_else(|| {
        unchanged("unknown-version", format!("Adobe's record of {} does not say which build it is.", i.label()))
    })?;
    crate::feedcache::manifest(ledger, guid, false).ok_or_else(|| {
        Failure::new("network", EX_NET, format!("Couldn't get the list of speech-to-text packs for {} from Adobe. Nothing was changed.", i.label()))
            .with("prefix_changed", false)
            .into()
    })
}

/// What `list` says about one app. A pack's `state`: "installed", "available", or "unrecorded" (its
/// folder is there and Adobe's record does not have it: an install that was cut off, or a copy made
/// by hand; `add` makes it whole).
fn report(i: &Installed, packs: Option<&[Pack]>, on_disk: &[(String, PathBuf)]) -> Value {
    let recorded: BTreeSet<String> = i.product().modules().iter().filter_map(|m| lang_of(m).map(str::to_string)).collect();
    let dir = |l: &str| on_disk.iter().filter(|(x, _)| x == l).map(|(_, d)| d.display().to_string()).next_back();
    let state = |l: &str| if recorded.contains(l) { "installed" } else if dir(l).is_some() { "unrecorded" } else { "available" };
    let list: Vec<Value> = match packs {
        Some(ps) => ps
            .iter()
            .map(|p| json!({"lang": p.lang, "name": p.name, "state": state(&p.lang), "download_bytes": p.download_bytes,
                            "installed_bytes": p.installed_bytes, "automatic_on_windows": p.automatic, "dir": dir(&p.lang)}))
            .collect(),
        // Offline: what is known without Adobe's list.
        None => recorded
            .iter()
            .cloned()
            .chain(on_disk.iter().map(|(l, _)| l.clone()).filter(|l| !recorded.contains(l)))
            .collect::<BTreeSet<_>>()
            .iter()
            .map(|l| json!({"lang": l, "name": Value::Null, "state": state(l), "download_bytes": Value::Null, "installed_bytes": Value::Null, "dir": dir(l)}))
            .collect(),
    };
    let mut v = i.json();
    v["packs"] = json!(list);
    v["packs_complete"] = json!(packs.is_some());
    v
}

fn cmd_list(em: &Emitter, o: &Opts) -> Result<()> {
    let (found, copies) = installed(&o.prefix, o.app.as_deref(), o.version.as_deref())?;
    let ledger = crate::ledger::Ledger::load(em)?;
    let mut apps = Vec::new();
    for i in &found {
        let packs = i.product().build_guid().and_then(|g| crate::feedcache::manifest(&ledger, g, false)).map(|(m, _)| packs_in(&m));
        apps.push(report(i, packs.as_deref(), &folders(&o.prefix, i.cat.id, &i.base())));
    }
    em.result(&json!({"ok": true, "prefix": o.prefix, "apps": apps, "copied_without_record": copies}));
    if em.is_json() {
        return Ok(());
    }
    if apps.is_empty() {
        outln!("Neither Premiere Pro nor Media Encoder is installed in {} by Adobe's installer.", o.prefix.display());
    }
    for (i, a) in found.iter().zip(&apps) {
        outln!("{}", i.label());
        for p in a["packs"].as_array().into_iter().flatten() {
            let s = |k: &str| p[k].as_str().unwrap_or("").to_string();
            let note = match p["state"].as_str() {
                Some("installed") => "installed".to_string(),
                Some("unrecorded") => "not complete, or copied by hand; add it again".to_string(),
                _ => format!("{} to download", mb(p["download_bytes"].as_u64().unwrap_or(0))),
            };
            outln!("  {:<4} {:<18} {note}", s("lang"), s("name"));
        }
        if a["packs_complete"] == json!(false) {
            outln!("  (Adobe could not be reached: only the packs that are here are listed)");
        }
    }
    for c in &copies {
        outln!("{c}: copied without Adobe's records; packs cannot be added to it");
    }
    if !apps.is_empty() {
        outln!("Add one with: mudhut speech-packs add <code> --prefix {}", o.prefix.display());
    }
    Ok(())
}

/// The request for adding `packs`: the installed build, its recorded modules plus the new ones, only
/// the new packages, and no dependencies (they are installed and stay as they are).
fn plan_add(i: &Installed, manifest: &Manifest, packs: &[Pack]) -> crate::feed::DownloadPlan {
    let p = i.product();
    let build = crate::feed::Build {
        app_id: i.cat.id.to_string(),
        sap: p.sap.clone(),
        feed_version: p.codex.clone(),
        product_version: i.target.build.clone(),
        platform: i.platform(),
        build_guid: p.build_guid().unwrap_or_default().to_string(),
        verified: None,
        newest: None,
    };
    let mut modules = p.modules();
    modules.extend(packs.iter().map(|x| x.module.clone()).filter(|m| !p.modules().contains(m)));
    let opts = crate::feed::PlanOpts { only_modules: Some(modules.clone()), ..Default::default() };
    let mut plan = crate::feed::plan_with(&build, manifest, p.install_lang().unwrap_or("en_US"), &opts);
    plan.packages.retain(|x| packs.iter().any(|k| k.packages.contains(&x.name)));
    plan.total_bytes = plan.packages.iter().map(|x| x.bytes).sum();
    plan.dependencies.clear();
    // Always named, also when every module of the app is wanted: without <Modules> HDPIM runs a
    // complete install.
    plan.modules = modules;
    plan
}

/// The packs' own cache folder: the app's own one can be a download the user kept, which finishing
/// this job must not delete (its packages are still reused, `find_reusable`).
fn cache_dir(plan: &crate::feed::DownloadPlan) -> Result<PathBuf> {
    let root = crate::download::cache_root().context("no HOME/XDG_CACHE_HOME for the download cache")?;
    Ok(root.join(format!("{}-{}-{}-speech", plan.sap, plan.product_version, plan.platform)).join("products"))
}

/// The folders in the user's profile that the app's installed packages own and that are gone (see the
/// module comment). Never anything outside `drive_c/users`: a missing program folder is a damaged app.
fn missing_profile_folders(prefix: &Path, p: &Product, user: &str) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = p
        .package_meta
        .values()
        .filter_map(|m| m.get("TargetFolderList"))
        .flat_map(|l| l.split(','))
        .filter_map(|t| crate::snapshot::resolve(t, p.install_dir(), user))
        .filter(|rel| rel.starts_with("drive_c/users/") && !rel.contains("/../"))
        .map(|rel| prefix.join(rel))
        .filter(|d| !d.exists())
        .collect();
    v.sort();
    v.dedup();
    v
}

/// Take away what a failed run left: pack folders that were not there before and that Adobe's record
/// does not have. Premiere takes a folder for a whole pack, so half of one must not stay.
fn clean_up(before: &[(String, PathBuf)], after: &[(String, PathBuf)], recorded: &[String]) -> Vec<PathBuf> {
    let mut gone = Vec::new();
    for (lang, dir) in after {
        let ours = !before.iter().any(|(_, d)| d == dir) && !recorded.iter().any(|m| lang_of(m) == Some(lang));
        if ours && std::fs::remove_dir_all(dir).is_ok() {
            gone.push(dir.clone());
            // The engine folder too, when it is empty now.
            let _ = dir.parent().map(std::fs::remove_dir);
        }
    }
    gone
}

fn modules_now(prefix: &Path, sap: &str, base: &str) -> Vec<String> {
    match crate::hdpimdb::Db::read(prefix) {
        Ok(Some(db)) => db.product(sap, base).map(|p| p.modules()).unwrap_or_default(),
        _ => vec![],
    }
}

/// How a running `add` is named in state.json (`neutron launch` and Collider show it).
const LABEL: &str = "Speech to Text (";

/// The packs are in already: what a run that was cut off after Adobe's installer still had to do (set
/// the prefix up, delete the download). None when there was nothing left, or another job is at work.
fn finish_earlier(em: &Emitter, o: &Opts, products: &Path) -> Result<Option<bool>> {
    let unprovisioned = o.prefix.join(crate::install::PROVISION_INCOMPLETE).exists();
    if (o.keep_download || !products.exists()) && !unprovisioned && !cut_off(&crate::state::read_state(&o.prefix)) {
        return Ok(None);
    }
    let Ok(_lock) = crate::state::lock(&o.prefix, "speech-packs") else { return Ok(None) };
    // Read again under the lock: what is still recorded now belongs to a run that is gone.
    let mut st = crate::state::read_state(&o.prefix);
    if cut_off(&st) {
        st.in_progress = None;
        let _ = crate::state::write_state(&o.prefix, &st);
    }
    let mut done = None;
    if unprovisioned && !crate::busy::scan(&o.prefix).blocking() {
        em.progress("provision", 95, "neutron prefix provision");
        done = Some(crate::install::provision_quiet(&o.prefix, crate::update::stamped_wine(&o.prefix).as_deref()).is_ok());
    }
    if !o.keep_download && products.exists() {
        let mut in_use = crate::cacheuse::InUse::default();
        in_use.hold(em, products)?;
        in_use.remove(em, &[]);
    }
    Ok(done)
}

/// Whether the prefix's state names a run of `add` (its own label; an install's or update's is not ours).
fn cut_off(st: &crate::state::State) -> bool {
    st.in_progress.as_ref().and_then(|p| p.label.as_deref()).is_some_and(|l| l.starts_with(LABEL))
}

fn cmd_add(em: &Emitter, o: &Opts) -> Result<()> {
    let prefix = o.prefix.as_path();
    let pick = || -> Result<Installed> {
        let (found, copies) = installed(prefix, o.app.as_deref(), o.version.as_deref())?;
        choose(&found, &copies, o.version.as_deref())
    };
    let mut app = pick()?;
    let ledger = crate::ledger::Ledger::load(em)?;
    let (mut manifest, mut raw) = manifest_of(&ledger, &app)?;
    let mut asked = choose_packs(&packs_in(&manifest), &o.langs, &app.name)?;
    let missing = |app: &Installed, asked: &[Pack]| -> Vec<Pack> {
        let have = app.product().modules();
        asked.iter().filter(|p| !have.contains(&p.module)).cloned().collect()
    };
    let mut packs = missing(&app, &asked);
    if packs.is_empty() {
        let mut r = app.json();
        r["ok"] = json!(true);
        r["prefix"] = json!(prefix);
        r["already_installed"] = json!(asked.iter().map(|p| &p.lang).collect::<Vec<_>>());
        r["added"] = json!([]);
        if !o.dry_run {
            if let Some(provisioned) = finish_earlier(em, o, &cache_dir(&plan_add(&app, &manifest, &asked))?)? {
                r["provisioned"] = json!(provisioned);
            }
        }
        em.result(&r);
        if !em.is_json() {
            outln!("{} already has: {}", app.label(), names(&asked));
        }
        return Ok(());
    }
    let mut plan = plan_add(&app, &manifest, &packs);
    let already = |app: &Installed, asked: &[Pack]| -> Vec<String> {
        asked.iter().filter(|p| app.product().modules().contains(&p.module)).map(|p| p.lang.clone()).collect()
    };
    if o.dry_run {
        let running = crate::busy::scan(prefix).blocking_names();
        let mut r = app.json();
        r["ok"] = json!(true);
        r["dry_run"] = json!(true);
        r["prefix"] = json!(prefix);
        r["would_add"] = json!(packs.iter().map(|p| json!({"lang": p.lang, "name": p.name, "module": p.module, "download_bytes": p.download_bytes,
                                                           "installed_bytes": p.installed_bytes})).collect::<Vec<_>>());
        r["already_installed"] = json!(already(&app, &asked));
        r["packages"] = json!(plan.packages.iter().map(|p| &p.name).collect::<Vec<_>>());
        r["download_bytes"] = json!(plan.total_bytes);
        r["apps_running"] = json!(running);
        em.result(&r);
        if !em.is_json() {
            outln!("would add to {}: {} ({} to download)", app.label(), names(&packs), mb(plan.total_bytes));
            if !running.is_empty() {
                outln!("{} must be closed before it is installed", crate::busy::name_list(&running));
            }
        }
        return Ok(());
    }

    // A closing terminal must not end Adobe's installer half-way.
    unsafe { libc::signal(libc::SIGHUP, libc::SIG_IGN) };
    // As an install does: the download only needs the job lock, so the apps stay usable meanwhile.
    let mut lock = crate::state::job_lock(prefix, "speech-packs")?;
    em.event(&json!({"event": "prefix_lock", "held": false}), "");
    if crate::update::finish_cut_off(em, prefix, &mut lock)? {
        // An update that was cut off was undone first: the installed build may be another one now.
        app = pick()?;
        (manifest, raw) = manifest_of(&ledger, &app)?;
        asked = choose_packs(&packs_in(&manifest), &o.langs, &app.name)?;
        packs = missing(&app, &asked);
        plan = plan_add(&app, &manifest, &packs);
    }
    lock.release_prefix();
    // "install" is what `neutron launch` and Collider know how to name.
    let mut st = crate::state::read_state(prefix);
    st.in_progress = Some(crate::state::InProgress {
        pid: std::process::id(),
        command: "install".into(),
        apps: vec![app.cat.id.to_string()],
        started_at: crate::clock::now(),
        stage: "download".into(),
        log: String::new(),
        prefix_held: Some(false),
        label: Some(format!("{LABEL}{}) for {}", names(&packs), app.name)),
    });
    let _ = crate::state::write_state(prefix, &st);
    let _clear = crate::download::ClearInProgress(prefix);

    let products = cache_dir(&plan)?;
    let unpacked: u64 = plan.packages.iter().map(|x| x.extract_bytes.max(x.bytes)).sum();
    let left = plan.total_bytes.saturating_sub(crate::download::bytes_on_disk(&plan, &products));
    crate::download::require_space(prefix, Some(&products), left, unpacked, &format!("adding {}", names(&packs)))?;
    let mut in_use = crate::cacheuse::InUse::default();
    {
        let _writing = in_use.begin(em, &products)?;
        std::fs::create_dir_all(&products).with_context(|| format!("creating {}", products.display()))?;
        crate::download::write_application_json(&products, &plan.sap, &raw)?;
        crate::download::fetch_packages(em, &ledger, &plan, &products).map_err(|e| {
            if crate::failure::find(&e).is_some() {
                return e;
            }
            Failure::new("download-failed", EX_NET, format!("The download from Adobe failed ({e:#}). Nothing was changed; the next try goes on where this one stopped."))
                .with("prefix_changed", false)
                .into()
        })?;
    }

    let ready = format!("Speech to Text ({}) is downloaded.", names(&packs));
    crate::hdpim::wait_for_prefix(em, &mut lock, prefix, "speech-packs", &ready)?;
    if let Some(p) = st.in_progress.as_mut() {
        p.stage = "install".into();
        p.prefix_held = Some(true);
    }
    let _ = crate::state::write_state(prefix, &st);
    crate::update::quiesce(em, prefix)?;

    let cfg = crate::hdpim::discover(&crate::download::repo_tools_dir()?, crate::download::accc_packages_dir(em)?, Some(prefix))?;
    em.progress("prereqs", 5, "preparing the prefix for Adobe's installer");
    crate::hdpim::setup_prefix(em, &cfg, prefix)?;
    crate::hdpim::seed_runtime(em, &cfg, prefix)?;
    if let Some(user) = crate::snapshot::prefix_user(prefix) {
        for d in missing_profile_folders(prefix, app.product(), &user) {
            std::fs::create_dir_all(&d).with_context(|| format!("creating {}", d.display()))?;
        }
    }

    let base = app.base();
    let before = folders(prefix, app.cat.id, &base);
    let roots = std::collections::BTreeMap::from([(plan.sap.clone(), products.clone())]);
    let xml = crate::driver::write_driver_xml_roots(&plan, &products, &roots, &crate::driver::Request { delete_user_preferences: Some(false) })?;
    let expect = crate::hdpim::Expect {
        sap: plan.sap.clone(),
        base: base.clone(),
        build: Some(app.target.build.clone()),
        without_module: None,
        with_modules: plan.modules.clone(),
    };
    em.progress("install", 45, &format!("adding {} to {} (Adobe's installer)", names(&packs), app.label()));
    if let Err(e) = crate::hdpim::run_hdpim(em, &cfg, prefix, crate::hdpim::Op::Install, &xml, &products, &expect, &app.cat) {
        let now = modules_now(prefix, &plan.sap, &base);
        clean_up(&before, &folders(prefix, app.cat.id, &base), &now);
        let added: Vec<String> = packs.iter().filter(|p| now.contains(&p.module)).map(|p| p.lang.clone()).collect();
        let what = if added.is_empty() {
            format!("Adobe's installer did not add {}. {} is as it was before.", names(&packs), app.name)
        } else {
            format!("Adobe's installer added only some of the packs ({}). {} itself was not changed.", added.join(", "), app.name)
        };
        let code = crate::failure::find(&e).map(|f| f.code).unwrap_or("install-failed");
        // A damaged package would fail the same way again: the next try downloads it anew.
        if !o.keep_download {
            in_use.remove(em, &[]);
        }
        let again = if o.keep_download { "The download was kept." } else { "Try again; the pack is downloaded anew." };
        return Err(Failure::new(code, EX_FAIL, format!("{what} {again}\n{e:#}"))
            .with("prefix_changed", !added.is_empty())
            .with("added", json!(added))
            .into());
    }

    em.progress("provision", 95, "neutron prefix provision");
    let provisioned = crate::install::provision_quiet(prefix, crate::update::stamped_wine(prefix).as_deref()).is_ok();
    if !o.keep_download {
        in_use.remove(em, &[]);
    }
    let on_disk = folders(prefix, app.cat.id, &base);
    let mut r = app.json();
    r["ok"] = json!(true);
    r["prefix"] = json!(prefix);
    r["added"] = json!(packs
        .iter()
        .map(|p| json!({"lang": p.lang, "name": p.name, "module": p.module,
                        "dir": on_disk.iter().filter(|(l, _)| *l == p.lang).map(|(_, d)| d.display().to_string()).next_back()}))
        .collect::<Vec<_>>());
    r["already_installed"] = json!(already(&app, &asked));
    r["provisioned"] = json!(provisioned);
    em.result(&r);
    if !em.is_json() {
        outln!("added to {}: {}. In the Text panel, choose the language of the recording and click Transcribe.{}", app.label(), names(&packs),
               if provisioned { "" } else { " (`neutron prefix provision` failed; run it before you open the app.)" });
    }
    Ok(())
}

fn cmd_remove(em: &Emitter, o: &Opts) -> Result<()> {
    let prefix = o.prefix.as_path();
    let find = || -> Result<(Installed, Vec<Pack>)> {
        let (found, copies) = installed(prefix, o.app.as_deref(), o.version.as_deref())?;
        let app = choose(&found, &copies, o.version.as_deref())?;
        // Offline too: the record knows the codes, and the manifest's names are used when it is cached.
        let ledger = crate::ledger::Ledger::load(em)?;
        let known = app.product().build_guid().and_then(|g| crate::feedcache::manifest(&ledger, g, true)).map(|(m, _)| packs_in(&m)).unwrap_or_default();
        let here: Vec<Pack> = app
            .product()
            .modules()
            .iter()
            .filter_map(|m| {
                let lang = lang_of(m)?.to_string();
                Some(known.iter().find(|p| p.module == *m).cloned().unwrap_or(Pack {
                    name: lang.clone(), lang, module: m.clone(), packages: vec![], download_bytes: 0, installed_bytes: 0, automatic: false,
                }))
            })
            .collect();
        let mut picked = Vec::new();
        for l in &o.langs {
            match find_pack(&here, l) {
                Some(p) if picked.contains(p) => {}
                Some(p) => picked.push(p.clone()),
                None => {
                    let have = if here.is_empty() { "It has none.".to_string() } else { format!("It has: {}.", here.iter().map(|p| p.lang.clone()).collect::<Vec<_>>().join(", ")) };
                    return Err(unchanged("not-installed", format!("{} has no speech-to-text pack \"{l}\". {have}", app.label())));
                }
            }
        }
        Ok((app, picked))
    };
    let (mut app, mut packs) = find()?;
    let entry = |p: &Pack| json!({"lang": p.lang, "name": p.name, "module": p.module});
    if o.dry_run {
        let mut r = app.json();
        r["ok"] = json!(true);
        r["dry_run"] = json!(true);
        r["prefix"] = json!(prefix);
        r["would_remove"] = json!(packs.iter().map(entry).collect::<Vec<_>>());
        em.result(&r);
        if !em.is_json() {
            outln!("would remove from {} with Adobe's uninstaller: {}", app.label(), names(&packs));
        }
        return Ok(());
    }
    let mut lock = crate::state::lock(prefix, "remove")?;
    crate::update::quiesce(em, prefix)?;
    if crate::update::finish_cut_off(em, prefix, &mut lock)? {
        (app, packs) = find()?;
    }
    let cfg = crate::hdpim::discover(&crate::download::repo_tools_dir()?, crate::download::accc_packages_dir(em)?, Some(prefix))?;
    let (p, base) = (app.product(), app.base());
    let mut removed = Vec::new();
    for k in &packs {
        em.progress("remove", 20, &format!("removing {} from {} with Adobe's uninstaller", k.name, app.label()));
        let dir = std::env::temp_dir().join(format!("mudhut-uninstall-speech-{}-{}", std::process::id(), k.lang));
        let xml = crate::driver::write_uninstall_modules_xml(&dir, &app.name, &p.sap, &p.codex, &base, &app.platform(), std::slice::from_ref(&k.module))?;
        let expect = crate::hdpim::Expect {
            sap: p.sap.clone(),
            base: base.clone(),
            build: Some(app.target.build.clone()),
            without_module: Some(k.module.clone()),
            with_modules: vec![],
        };
        let r = crate::hdpim::run_hdpim(em, &cfg, prefix, crate::hdpim::Op::Uninstall, &xml, &dir, &expect, &app.cat);
        let _ = std::fs::remove_dir_all(&dir);
        r.with_context(|| format!("removing {} from {}", k.name, app.label()))?;
        removed.push(entry(k));
    }
    em.progress("provision", 80, "neutron prefix provision");
    let provisioned = crate::install::provision_quiet(prefix, crate::update::stamped_wine(prefix).as_deref()).is_ok();
    let mut r = app.json();
    r["ok"] = json!(true);
    r["prefix"] = json!(prefix);
    r["removed"] = json!(removed);
    r["provisioned"] = json!(provisioned);
    em.result(&r);
    if !em.is_json() {
        outln!("removed from {}: {}", app.label(), names(&packs));
    }
    Ok(())
}

pub fn cmd(em: &Emitter, o: &Opts) -> Result<()> {
    if !o.prefix.join("drive_c").is_dir() {
        return Err(Failure::new("bad-prefix", EX_BADPREFIX, format!("{} is not a prefix (no drive_c)", o.prefix.display())).with("prefix_changed", false).into());
    }
    let verb = match o.action {
        Action::List if !o.langs.is_empty() => return Err(unchanged("usage", "`mudhut speech-packs list` takes no language; use `add` or `remove` with it.".into())),
        Action::List => return cmd_list(em, o),
        Action::Add => "add",
        Action::Remove => "remove",
    };
    if o.langs.is_empty() {
        return Err(unchanged("usage", format!("Name the language, e.g. `mudhut speech-packs {verb} en --prefix {}`.", o.prefix.display())));
    }
    if o.action == Action::Add { cmd_add(em, o) } else { cmd_remove(em, o) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn only_a_language_pack_run_counts_as_cut_off_here() {
        let state = |label: Option<&str>| crate::state::State {
            in_progress: Some(crate::state::InProgress { pid: 1, command: "install".into(), label: label.map(String::from), ..Default::default() }),
            ..Default::default()
        };
        assert!(cut_off(&state(Some("Speech to Text (English) for Premiere Pro"))));
        assert!(!cut_off(&state(Some("Premiere Pro"))));
        assert!(!cut_off(&state(None)));
        assert!(!cut_off(&crate::state::State::default()));
    }

    /// Premiere Pro 27.0.0.88, trimmed: Adobe's own ids, names and sizes.
    fn manifest() -> Manifest {
        serde_json::from_str(r#"{
          "Name":"Premiere Pro","SAPCode":"PPRO","ProductVersion":"27.0.0.88","BaseVersion":"27.0",
          "Packages":{"Package":[
            {"Type":"core","PackageName":"AdobePremierePro27AllTrial","DownloadSize":2500000000,"Path":"/a/core.zip"},
            {"PackageName":"AdobePremierePro27AllTrial-esl_lp_en","DownloadSize":910300676,"ExtractSize":910242185,"Path":"/a/en.zip"},
            {"PackageName":"AdobePremierePro27AllTrial-esl_lp_pt","DownloadSize":895005716,"ExtractSize":894949344,"Path":"/a/pt.zip"},
            {"PackageName":"AdobePremierePro27AllTrial-esl_lp_cmn","DownloadSize":904499294,"ExtractSize":904441652,"Path":"/a/cmn.zip"},
            {"PackageName":"AdobePremierePro27AllTrial-esl_lp_yue","DownloadSize":902133092,"ExtractSize":902076829,"Path":"/a/yue.zip"},
            {"PackageName":"AdobePremierePro27AllTrial-esl_lp_no","DownloadSize":883187589,"ExtractSize":883131794,"Path":"/a/no.zip"},
            {"PackageName":"AdobePremierePro27AllTrial-ObjectMask","DownloadSize":908494318,"ExtractSize":908440570,"Path":"/a/om.zip"}
          ]},
          "Modules":{"Module":[
            {"Id":"PPRO-esl_lp_pt","DisplayName":"Speech to Text Language Pack (Portuguese)","DeploymentType":"OnDemand","ReferencePackages":{"ReferencePackage":["AdobePremierePro27AllTrial-esl_lp_pt"]}},
            {"Id":"PPRO-esl_lp_cmn","DisplayName":"Speech to Text Language Pack (Chinese)","DeploymentType":"OnDemand","ReferencePackages":{"ReferencePackage":["AdobePremierePro27AllTrial-esl_lp_cmn"]}},
            {"Id":"PPRO-esl_lp_yue","DisplayName":"Speech to Text Language Pack (Cantonese Chinese)","DeploymentType":"OnDemand","ReferencePackages":{"ReferencePackage":["AdobePremierePro27AllTrial-esl_lp_yue"]}},
            {"Id":"PPRO-esl_lp_no","DisplayName":"Speech to Text Language Pack (Norwegian)","DeploymentType":"OnDemand","ReferencePackages":{"ReferencePackage":["AdobePremierePro27AllTrial-esl_lp_no"]}},
            {"Id":"PPRO-esl_lp_en","DisplayName":"Speech to Text Language Pack (English)","DeploymentType":"Deferred","ReferencePackages":{"ReferencePackage":["AdobePremierePro27AllTrial-esl_lp_en"]}},
            {"Id":"PPRO-ObjectMask","DisplayName":"Object Mask","DeploymentType":"Deferred","ReferencePackages":{"ReferencePackage":["AdobePremierePro27AllTrial-ObjectMask"]}}
          ]},
          "Dependencies":{"Dependency":[{"SAPCode":"CCXP","BaseVersion":"2.2.1"}]}
        }"#).unwrap()
    }

    fn app(id: &str, build: &str, year: &str, modules: &str) -> Installed {
        let cat = crate::catalog::find(id).unwrap();
        let (major, folder) = (build.split('.').next().unwrap(), if id == "premiere" { "Premiere Pro" } else { "Media Encoder" });
        let meta: BTreeMap<String, String> = [
            ("BaseVersion", format!("{major}.0")),
            ("BuildVersion", build.to_string()),
            ("BuildGuid", format!("guid-{build}")),
            ("InstallDir", "C:\\Program Files\\Adobe".into()),
            ("AppLaunch", format!("[INSTALLDIR]\\Adobe {folder} {year}\\Adobe {folder}.exe")),
            ("InstallLang", "en_US".into()),
            ("modules", modules.into()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        let core = BTreeMap::from([(
            "TargetFolderList".to_string(),
            format!("[UserRoamingAppData]\\Adobe\\Premiere Pro\\{major}.0,[SharedDocuments]\\Adobe\\Premiere Pro\\{major}.0\\Tutorial,[INSTALLDIR]\\Adobe {folder} {year}"),
        )]);
        let p = Product { sap: cat.sap.into(), codex: format!("{major}.0"), family: String::new(), status: 1, meta,
                          packages: BTreeMap::new(), package_meta: BTreeMap::from([("core".to_string(), core)]) };
        Installed { name: cat.name.into(), cat, target: Target::from(&p) }
    }

    fn code(e: anyhow::Error) -> &'static str {
        crate::failure::find(&e).map(|f| f.code).unwrap_or("?")
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("mudhut-speech-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn packs_come_from_adobes_manifest() {
        let p = packs_in(&manifest());
        let names: Vec<(&str, &str)> = p.iter().map(|x| (x.lang.as_str(), x.name.as_str())).collect();
        assert_eq!(names, vec![("yue", "Cantonese Chinese"), ("cmn", "Chinese"), ("en", "English"), ("no", "Norwegian"), ("pt", "Portuguese")]);
        let en = p.iter().find(|x| x.lang == "en").unwrap();
        assert_eq!((en.module.as_str(), en.download_bytes, en.installed_bytes, en.automatic), ("PPRO-esl_lp_en", 910300676, 910242185, true));
        assert!(!p.iter().any(|x| x.module == "PPRO-ObjectMask"));
    }

    #[test]
    fn a_language_is_a_code_a_name_or_a_locale() {
        let p = packs_in(&manifest());
        for (typed, want) in [("en", "en"), ("EN", "en"), ("English", "en"), ("en_US", "en"), ("pt", "pt"), ("pt-BR", "pt"), ("pt_PT", "pt"),
                              ("portuguese", "pt"), ("zh", "cmn"), ("zh_CN", "cmn"), ("chinese", "cmn"), ("zh_HK", "yue"), ("Cantonese", "yue"), ("nb_NO", "no")] {
            assert_eq!(find_pack(&p, typed).map(|x| x.lang.as_str()), Some(want), "{typed}");
        }
        assert!(find_pack(&p, "").is_none() && find_pack(&p, "klingon").is_none());
        let twice = choose_packs(&p, &["pt".into(), "pt_BR".into(), "en".into()], "Premiere Pro").unwrap();
        assert_eq!(twice.iter().map(|x| x.lang.as_str()).collect::<Vec<_>>(), vec!["pt", "en"]);
        let e = choose_packs(&p, &["en".into(), "tlh".into()], "Premiere Pro").unwrap_err();
        assert!(format!("{e:#}").contains("pt (Portuguese)"), "it says which there are: {e:#}");
        assert_eq!(code(e), "unknown-language");
    }

    /// The request that worked in the lab: the recorded modules and the new one, only the new package,
    /// no dependencies, a baseline install.
    #[test]
    fn adding_requests_only_the_new_package_and_keeps_every_module() {
        let a = app("premiere", "27.0.0.88", "2027", "PPRO-ObjectMask,PPRO-esl_lp_en");
        let pt = choose_packs(&packs_in(&manifest()), &["pt".into()], "Premiere Pro").unwrap();
        let plan = plan_add(&a, &manifest(), &pt);
        assert_eq!(plan.packages.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), vec!["AdobePremierePro27AllTrial-esl_lp_pt"]);
        assert_eq!(plan.total_bytes, 895005716);
        assert_eq!(plan.modules, vec!["PPRO-ObjectMask", "PPRO-esl_lp_en", "PPRO-esl_lp_pt"]);
        assert!(plan.dependencies.is_empty());
        assert_eq!((plan.product_version.as_str(), plan.base_version.as_str(), plan.language.as_str()), ("27.0.0.88", "27.0", "en_US"));
        let d = scratch("xml");
        let xml = std::fs::read_to_string(crate::driver::write_driver_xml(&plan, &d).unwrap()).unwrap();
        assert!(xml.contains("<Id>PPRO-esl_lp_pt</Id>") && xml.contains("<Id>PPRO-ObjectMask</Id>"));
        assert!(xml.contains("<installType>baseline</installType>") && !xml.contains("<Dependency>"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_last_missing_pack_still_names_the_modules() {
        let a = app("premiere", "27.0.0.88", "2027", "PPRO-ObjectMask,PPRO-esl_lp_en,PPRO-esl_lp_cmn,PPRO-esl_lp_yue,PPRO-esl_lp_no");
        let pt = choose_packs(&packs_in(&manifest()), &["pt".into()], "Premiere Pro").unwrap();
        assert_eq!(plan_add(&a, &manifest(), &pt).modules.len(), 6, "an empty list would ask HDPIM for a complete install");
    }

    #[test]
    fn premiere_is_meant_unless_another_app_or_year_is_named() {
        let (p26, p27, ame) = (app("premiere", "26.5.2.5", "2026", ""), app("premiere", "27.0.0.88", "2027", ""), app("mediaencoder", "27.0.0.72", "2027", ""));
        assert_eq!(choose(&[p27.clone(), ame.clone()], &[], None).unwrap().cat.id, "premiere");
        assert_eq!(choose(&[ame], &[], None).unwrap().cat.id, "mediaencoder");
        assert_eq!(code(choose(&[p26, p27], &[], None).err().unwrap()), "ambiguous");
        assert_eq!(code(choose(&[], &[], None).err().unwrap()), "not-installed");
        assert_eq!(code(choose(&[], &["Premiere Pro 2026".into()], None).err().unwrap()), "not-recorded");
        for n in ["premiere", "Premiere-Pro"] {
            assert_eq!(app_id(n), Some("premiere"));
        }
        for n in ["mediaencoder", "media-encoder", "AME"] {
            assert_eq!(app_id(n), Some("mediaencoder"));
        }
        assert!(app_id("photoshop").is_none());
    }

    #[test]
    fn the_list_tells_installed_from_available_and_half_there() {
        let prefix = scratch("list");
        let esl = prefix.join("drive_c/Program Files/Common Files/Adobe/Premiere Pro/27.0/SpeechESL/2.2.11");
        for l in ["en", "pt"] {
            std::fs::create_dir_all(esl.join(l)).unwrap();
        }
        let a = app("premiere", "27.0.0.88", "2027", "PPRO-ObjectMask,PPRO-esl_lp_en");
        let disk = folders(&prefix, "premiere", "27.0");
        assert!(folders(&prefix, "premiere", "26.0").is_empty() && folders(&prefix, "mediaencoder", "27.0").is_empty());
        let r = report(&a, Some(&packs_in(&manifest())), &disk);
        let state = |r: &Value, l: &str| r["packs"].as_array().unwrap().iter().find(|p| p["lang"] == l).map(|p| p["state"].as_str().unwrap().to_string());
        assert_eq!(state(&r, "en").as_deref(), Some("installed"));
        assert_eq!(state(&r, "pt").as_deref(), Some("unrecorded"));
        assert_eq!(state(&r, "yue").as_deref(), Some("available"));
        assert_eq!((r["app"].as_str(), r["version"].as_str(), r["packs_complete"].as_bool()), (Some("premiere"), Some("27.0.0.88"), Some(true)));
        let off = report(&a, None, &disk);
        assert_eq!(off["packs"].as_array().unwrap().len(), 2, "offline: what is here");
        assert_eq!(off["packs_complete"], json!(false));
        let _ = std::fs::remove_dir_all(&prefix);
    }

    #[test]
    fn a_failed_add_leaves_no_half_pack_and_touches_no_other() {
        let prefix = scratch("clean");
        let esl = prefix.join("drive_c/Program Files/Common Files/Adobe/Premiere Pro/27.0/SpeechESL");
        std::fs::create_dir_all(esl.join("2.2.11/en")).unwrap();
        std::fs::create_dir_all(esl.join("2.2.11/da")).unwrap(); // not recorded, but there before: not ours
        let before = folders(&prefix, "premiere", "27.0");
        for l in ["2.2.11/pt", "2.2.11/no", "2.3.0/sv"] {
            std::fs::create_dir_all(esl.join(l)).unwrap();
            std::fs::write(esl.join(l).join("model.bin"), "half").unwrap();
        }
        let recorded: Vec<String> = ["PPRO-esl_lp_en", "PPRO-esl_lp_no"].map(String::from).to_vec();
        clean_up(&before, &folders(&prefix, "premiere", "27.0"), &recorded);
        let left: Vec<String> = folders(&prefix, "premiere", "27.0").into_iter().map(|(l, _)| l).collect();
        assert_eq!(left, vec!["da", "en", "no"], "the recorded one and what was there stay");
        assert!(!esl.join("2.3.0").exists());
        let _ = std::fs::remove_dir_all(&prefix);
    }

    #[test]
    fn deleted_preferences_folders_are_made_again_but_no_program_folder() {
        let prefix = scratch("profile");
        std::fs::create_dir_all(prefix.join("drive_c/users/me/AppData/Roaming/Adobe")).unwrap();
        let a = app("premiere", "27.0.0.88", "2027", "");
        let want = missing_profile_folders(&prefix, a.product(), "me");
        assert_eq!(want, vec![prefix.join("drive_c/users/Public/Documents/Adobe/Premiere Pro/27.0/Tutorial"),
                              prefix.join("drive_c/users/me/AppData/Roaming/Adobe/Premiere Pro/27.0")]);
        want.iter().for_each(|d| std::fs::create_dir_all(d).unwrap());
        assert!(missing_profile_folders(&prefix, a.product(), "me").is_empty());
        let _ = std::fs::remove_dir_all(&prefix);
    }
}
