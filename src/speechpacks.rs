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
//!
//! ⭐ `mudhut install` of Premiere Pro brings the English pack (operator decision, 2026-12-29; not Media
//! Encoder). It goes in with the same second request, after Adobe's record has the app ([`Extra`]):
//! a pack that cannot be downloaded or installed costs a warning, never the app.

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
        offers: vec![],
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

/// Adobe's installer adds the packs of `plan` (`plan_add`, staged in `products`) to `app`. The prefix is
/// held and set up for the installer. After a failure no half pack is left on disk.
fn run_add(em: &Emitter, cfg: &crate::hdpim::Config, prefix: &Path, app: &Installed, plan: &crate::feed::DownloadPlan, products: &Path) -> Result<()> {
    if let Some(user) = crate::snapshot::prefix_user(prefix) {
        for d in missing_profile_folders(prefix, app.product(), &user) {
            std::fs::create_dir_all(&d).with_context(|| format!("creating {}", d.display()))?;
        }
    }
    let base = app.base();
    let before = folders(prefix, app.cat.id, &base);
    let roots = std::collections::BTreeMap::from([(plan.sap.clone(), products.to_path_buf())]);
    let xml = crate::driver::write_driver_xml_roots(plan, products, &roots, &crate::driver::Request { delete_user_preferences: Some(false) })?;
    let expect = crate::hdpim::Expect {
        sap: plan.sap.clone(),
        base: base.clone(),
        build: Some(app.target.build.clone()),
        without_module: None,
        with_modules: plan.modules.clone(),
    };
    crate::hdpim::run_hdpim(em, cfg, prefix, crate::hdpim::Op::Install, &xml, products, &expect, &app.cat).map(|_| ()).inspect_err(|_| {
        clean_up(&before, &folders(prefix, app.cat.id, &base), &modules_now(prefix, &plan.sap, &base));
    })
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
            Failure::new("download-failed", EX_NET, format!("The download from Adobe failed ({}). Nothing was changed; the next try goes on where this one stopped.", crate::net::told(&e)))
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
    em.progress("install", 45, &format!("adding {} to {} (Adobe's installer)", names(&packs), app.label()));
    if let Err(e) = run_add(em, &cfg, prefix, &app, &plan, &products) {
        let now = modules_now(prefix, &plan.sap, &app.base());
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
        let e = if o.keep_download { format!("{e:#}") } else { crate::hdpim::told_deleted(&e) };
        return Err(Failure::new(code, EX_FAIL, format!("{what} {again}\n{e}"))
            .with("prefix_changed", !added.is_empty())
            .with("added", json!(added))
            .into());
    }

    em.progress("provision", 95, "neutron prefix provision");
    let provisioned = crate::install::provision_quiet(prefix, crate::update::stamped_wine(prefix).as_deref()).is_ok();
    if !o.keep_download {
        in_use.remove(em, &[]);
    }
    let on_disk = folders(prefix, app.cat.id, &app.base());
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

/// The pack that comes with a new install: English, with Premiere Pro. None when it is not wanted, for
/// another app, and when Adobe has no English pack for this version.
pub fn default_pack(id: &str, no_speech_pack: bool, packs: &[Pack]) -> Option<Pack> {
    packs.iter().find(|p| comes_with(id) && !no_speech_pack && p.lang == "en").cloned()
}

fn comes_with(id: &str) -> bool {
    id == "premiere"
}

/// `text` as one word of a shell command.
fn quoted(text: &str) -> String {
    if !text.is_empty() && text.chars().all(|c| c.is_ascii_alphanumeric() || "/._-+=:,@%".contains(c)) {
        text.to_string()
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

/// The command that adds the packs `langs` later, ready to paste.
fn add_command(prefix: &Path, id: &str, version: &str, langs: &[String]) -> String {
    format!("mudhut speech-packs add {} --app {id} --version {version} --prefix {}", langs.join(" "), quoted(&prefix.display().to_string()))
}

/// Whether nothing of any pack is here for this app: neither in Adobe's record (`recorded`: its modules)
/// nor on disk (a copy from Windows).
pub fn none_here(prefix: &Path, id: &str, base: &str, recorded: &[String]) -> bool {
    !recorded.iter().any(|m| lang_of(m).is_some()) && folders(prefix, id, base).is_empty()
}

/// The English pack of an installed build, from Adobe's manifest when it is already here (an update just
/// fetched it). None without it: a hint is not worth a request.
fn english_of(a: &crate::inventory::InstalledApp) -> Option<Pack> {
    let (m, _) = crate::feedcache::kept_manifest(a.build_guid.as_deref()?)?;
    packs_in(&m).into_iter().find(|p| p.lang == "en")
}

/// For the end of `mudhut update`: every installed Premiere Pro (of the apps `ids`) without any pack, and
/// how to add the English one. Nothing is downloaded by itself.
pub fn without_pack(prefix: &Path, apps: &[crate::inventory::InstalledApp], ids: &[String]) -> Vec<Value> {
    apps.iter()
        .filter(|a| comes_with(&a.id) && ids.contains(&a.id) && a.managed_by != crate::inventory::Managed::AdoptNeeded)
        .filter(|a| none_here(prefix, &a.id, a.base.as_deref().unwrap_or_default(), &a.modules))
        .map(|a| {
            let version = a.year.map(|y| y.to_string()).or_else(|| a.version.clone()).unwrap_or_default();
            let command = add_command(prefix, &a.id, &version, &["en".to_string()]);
            let name = format!("{} {version}", a.name);
            let english = english_of(a);
            let gb = english.as_ref().map(|p| p.download_bytes).filter(|b| *b > 0).unwrap_or(900_000_000) as f64 / 1e9;
            json!({"app": a.id, "version": a.version, "year": a.year, "command": command,
                   "lang": "en", "name": "English",
                   "download_bytes": english.as_ref().map(|p| p.download_bytes), "installed_bytes": english.as_ref().map(|p| p.installed_bytes),
                   "message": format!("{name} has no Speech to Text pack, so it cannot transcribe. Add English (about {gb:.1} GB) with: {command}")})
        })
        .collect()
}

/// The folder that holds the packs of (sap, base), from the prefix on.
pub fn packs_folder(sap: &str, base: &str) -> Option<String> {
    let (_, dir) = APPS.iter().find(|(id, _)| crate::catalog::find(id).is_some_and(|c| c.sap == sap))?;
    (!base.is_empty()).then(|| format!("drive_c/Program Files/Common Files/Adobe/{dir}/{base}/SpeechESL"))
}

/// The app is gone: so is what Adobe's uninstaller did not know of its packs, and the folders around
/// them when they are empty.
pub fn remove_leftovers(prefix: &Path, sap: &str, base: &str) {
    let Some(dir) = packs_folder(sap, base).map(|d| prefix.join(d)) else { return };
    let _ = std::fs::remove_dir_all(&dir);
    for up in dir.ancestors().skip(1).take(2) {
        if std::fs::remove_dir(up).is_err() {
            break;
        }
    }
}

/// What the packs of an install are for.
struct Job {
    cat: crate::catalog::App,
    prefix: PathBuf,
    build: crate::feed::Build,
    manifest: Manifest,
}

/// The packs `mudhut install` adds to the app: English with Premiere Pro, and the ones `--speech-pack`
/// names. They are downloaded with the app and count in every size, but Adobe's installer gets them in
/// a request of their own once the app is recorded. Whatever goes wrong with them is a warning with
/// the command to add them later.
#[derive(Default)]
pub struct Extra {
    job: Option<Job>,
    /// Still to be installed.
    packs: Vec<Pack>,
    /// `--speech-pack` named one that is not in the plan.
    asked: bool,
    added: Vec<Pack>,
    left: Vec<Pack>,
    why: String,
    /// `why` as a machine code, for Collider: "network", "download-failed", "disk-full", "install-failed",
    /// "offline-package" or "not-installed-with-app".
    code: &'static str,
    /// Adobe has no English pack for this version.
    no_english: bool,
    /// `--method offline`: the packs are in this package.
    from: Option<PathBuf>,
    in_use: crate::cacheuse::InUse,
    pub keep_download: bool,
}

impl Extra {
    /// Err when `--speech-pack` names a language Adobe has no pack for: nothing was changed yet.
    pub fn new(cat: &crate::catalog::App, prefix: &Path, build: &crate::feed::Build, manifest: &Manifest, plan: &crate::feed::DownloadPlan,
               opts: &crate::feed::PlanOpts) -> Result<Extra> {
        if !has_packs(cat.id) {
            return Ok(Extra::default());
        }
        let there = packs_in(manifest);
        let named = choose_packs(&there, &opts.speech_langs, cat.name)?;
        let english = default_pack(cat.id, opts.no_speech_pack, &there);
        let no_english = english.is_none() && comes_with(cat.id) && !opts.no_speech_pack;
        // `--speech-packs`, or an install over an earlier build that has the pack.
        let planned = |p: &Pack| plan.packages.iter().any(|x| p.packages.contains(&x.name));
        let asked = named.iter().any(|p| !planned(p));
        let mut packs: Vec<Pack> = Vec::new();
        for p in english.into_iter().chain(named) {
            if !planned(&p) && !packs.contains(&p) {
                packs.push(p);
            }
        }
        let job = Job { cat: cat.clone(), prefix: prefix.to_path_buf(), build: build.clone(), manifest: manifest.clone() };
        Ok(Extra { job: Some(job), packs, asked, no_english, ..Default::default() })
    }

    pub fn is_empty(&self) -> bool {
        self.packs.is_empty()
    }
    pub fn asked_for_more(&self) -> bool {
        self.asked && !self.is_empty()
    }
    pub fn has(&self, module: &str) -> bool {
        self.packs.iter().any(|p| p.module == module)
    }
    pub fn packages(&self) -> usize {
        self.packs.iter().map(|p| p.packages.len()).sum()
    }
    pub fn bytes(&self) -> u64 {
        self.packs.iter().map(|p| p.download_bytes).sum()
    }
    /// " with Speech to Text: English" for the dry run.
    pub fn with_names(&self) -> String {
        if self.is_empty() { String::new() } else { format!(", with Speech to Text: {}", names(&self.packs)) }
    }
    /// The modules of the whole install (`plan`: the app's own; empty means all of them).
    pub fn with_modules(&self, plan: &[String]) -> Vec<String> {
        plan.iter().cloned().chain(self.packs.iter().map(|p| p.module.clone())).collect()
    }
    /// Bytes still to download, unpacked size, and where the download goes.
    pub fn space(&self) -> (u64, u64, Option<PathBuf>) {
        let Some((plan, dir)) = self.plan().and_then(|p| Some((cache_dir(&p).ok()?, p))).map(|(d, p)| (p, d)) else { return Default::default() };
        (self.bytes().saturating_sub(crate::download::bytes_on_disk(&plan, &dir)), self.packs.iter().map(|p| p.installed_bytes.max(p.download_bytes)).sum(), Some(dir))
    }

    /// The packs' packages, as `plan_add` will name them once the app is recorded.
    fn plan(&self) -> Option<crate::feed::DownloadPlan> {
        let j = self.job.as_ref().filter(|_| !self.is_empty())?;
        let only = self.packs.iter().map(|p| p.module.clone()).collect();
        let mut plan = crate::feed::plan_with(&j.build, &j.manifest, "en_US", &crate::feed::PlanOpts { only_modules: Some(only), ..Default::default() });
        plan.packages.retain(|x| self.packs.iter().any(|p| p.packages.contains(&x.name)));
        plan.total_bytes = plan.packages.iter().map(|x| x.bytes).sum();
        plan.dependencies.clear();
        Some(plan)
    }

    /// Go on without the packs that are not in yet.
    pub fn leave_out(&mut self, code: &'static str, why: &str) {
        if !self.packs.is_empty() {
            self.left.append(&mut self.packs);
            self.why = why.to_string();
            self.code = code;
        }
    }

    /// `--method offline` downloads nothing: only the packs that are in the package `products`.
    pub fn only_from(&mut self, products: &Path) {
        if self.plan().is_some_and(|p| !crate::download::missing_payloads(&p, products).is_empty()) {
            self.leave_out("offline-package", "it is not in this offline package");
        }
        self.from = Some(products.to_path_buf());
    }

    /// Download the packs, after `before` bytes of the app.
    pub fn fetch(&mut self, em: &Emitter, ledger: &crate::ledger::Ledger, raw: &str, before: u64) {
        let Some(plan) = self.plan() else { return };
        let mut run = || -> Result<()> {
            let dir = cache_dir(&plan)?;
            let _writing = self.in_use.begin(em, &dir)?;
            crate::download::write_application_json(&dir, &plan.sap, raw)?;
            crate::download::fetch_packages_of(em, ledger, &plan, &dir, before, before + plan.total_bytes)
        };
        if let Err(e) = run() {
            em.note(&format!("the Speech to Text download failed; going on without it ({})", crate::net::told(&e)));
            self.leave_out(crate::net::failure_code(&e), &format!("its download failed ({})", crate::net::told(&e)));
        }
    }

    /// The app is installed and recorded: add the packs. The prefix is still held for the install.
    pub fn install(&mut self, em: &Emitter, cfg: &crate::hdpim::Config) {
        let (Some(plan), Some(prefix)) = (self.plan(), self.job.as_ref().map(|j| j.prefix.clone())) else { return };
        let result = self.try_install(em, cfg, &prefix, &plan);
        let now = modules_now(&prefix, &plan.sap, &plan.base_version);
        let (added, rest) = std::mem::take(&mut self.packs).into_iter().partition(|p| now.contains(&p.module));
        (self.added, self.packs) = (added, rest);
        if let Err(e) = &result {
            em.note(&format!("Adobe's installer did not add the Speech to Text pack: {}", self.told(e)));
        }
        let full = result.as_ref().is_err_and(|e| crate::net::failure_code(e) == "disk-full");
        let why = result.err().map(|e| self.told(&e)).unwrap_or_else(|| "it is not in Adobe's record".into());
        self.leave_out(if full { "disk-full" } else { "install-failed" }, &format!("Adobe's installer did not add it ({})", why.lines().next().unwrap_or_default()));
        // A damaged package would fail the same way again, so it does not stay either.
        if !self.keep_download {
            std::mem::take(&mut self.in_use).remove(em, &[]);
        }
    }

    /// A failed pack's download is deleted, unless it is to be kept.
    fn told(&self, e: &anyhow::Error) -> String {
        if self.keep_download { format!("{e:#}") } else { crate::hdpim::told_deleted(e) }
    }

    fn try_install(&mut self, em: &Emitter, cfg: &crate::hdpim::Config, prefix: &Path, plan: &crate::feed::DownloadPlan) -> Result<()> {
        let job = self.job.as_ref().context("no app")?;
        let (found, _) = installed(prefix, Some(job.cat.id), None)?;
        let app = found.into_iter().find(|i| i.base() == plan.base_version).context("Adobe's record does not have the app")?;
        let products = cache_dir(plan)?;
        if let Some(from) = &self.from {
            // Adobe's installer must see the packs alone (see the module comment), so not in the package.
            crate::download::require_space(prefix, Some(&products), plan.total_bytes, plan.packages.iter().map(|x| x.extract_bytes.max(x.bytes)).sum(), "adding Speech to Text")?;
            let _writing = self.in_use.begin(em, &products)?;
            let raw = std::fs::read_to_string(from.join(&plan.sap).join("Application.json"))?;
            crate::download::write_application_json(&products, &plan.sap, &raw)?;
            for p in &plan.packages {
                let file = Path::new(&p.sap).join(p.path.rsplit('/').next().unwrap_or(&p.path));
                crate::download::clone_or_copy(&from.join(&file), &products.join(&file))?;
            }
        }
        em.progress("speech-packs", 50, &format!("adding Speech to Text ({}) to {}", names(&self.packs), app.label()));
        run_add(em, cfg, prefix, &app, &plan_add(&app, &job.manifest, &self.packs), &products)?;
        em.progress("speech-packs", 100, "added");
        Ok(())
    }

    /// The command that adds what was left out (or, before the install, everything this adds).
    pub fn command(&self) -> String {
        let Some(j) = &self.job else { return String::new() };
        let packs = if self.left.is_empty() { &self.packs } else { &self.left };
        let langs: Vec<String> = packs.iter().map(|p| p.lang.clone()).collect();
        add_command(&j.prefix, j.cat.id, &crate::version::major(&j.build.product_version).to_string(), &langs)
    }

    /// What is told when a pack is missing.
    fn warning(&self, dry_run: bool) -> Option<String> {
        let j = self.job.as_ref()?;
        let name = j.cat.name;
        let version = crate::version::label(&j.build.product_version);
        let mut out = Vec::new();
        if !self.left.is_empty() {
            let (packs, was) = (if self.left.len() == 1 { "pack" } else { "packs" }, if self.left.len() == 1 { "was" } else { "were" });
            out.push(if dry_run {
                format!("{name} {version} would be installed without the Speech to Text {packs} for {}: {}. Add it later with: {}", names(&self.left), self.why, self.command())
            } else {
                format!("{name} {version} is installed, but the Speech to Text {packs} for {} {was} not added: {}. Add it later with: {}", names(&self.left), self.why, self.command())
            });
        }
        if self.no_english {
            let list = format!("mudhut speech-packs --app {} --version {} --prefix {}", j.cat.id, crate::version::major(&j.build.product_version), quoted(&j.prefix.display().to_string()));
            out.push(format!("Adobe has no English Speech to Text pack for {name} {version}. This lists the languages it has: {list}"));
        }
        (!out.is_empty()).then(|| out.join(" "))
    }

    /// Put the packs into the result of an install (`dry_run`: what it would do), with a `warning` when one
    /// is missing. The result stays `ok:true` and the exit code 0: the app is installed.
    pub fn report(&self, em: &Emitter, result: &mut Value, dry_run: bool) {
        if self.packs.is_empty() && self.added.is_empty() && self.left.is_empty() && !self.no_english {
            return;
        }
        let entry = |p: &Pack| json!({"lang": p.lang, "name": p.name, "module": p.module, "download_bytes": p.download_bytes, "installed_bytes": p.installed_bytes});
        let list = |v: &[Pack]| json!(v.iter().map(entry).collect::<Vec<_>>());
        let mut r = json!({"not_added": list(&self.left)});
        r[if dry_run { "would_add" } else { "added" }] = list(if dry_run { &self.packs } else { &self.added });
        if !self.left.is_empty() {
            r["reason"] = json!(self.why);
            r["reason_code"] = json!(self.code);
            r["command"] = json!(self.command());
        } else if self.no_english {
            r["reason"] = json!("Adobe does not offer English for this version");
            r["reason_code"] = json!("not-offered");
        }
        result["speech_packs"] = r;
        if let Some(w) = self.warning(dry_run) {
            em.note(&format!("warning: {w}"));
            result["warning"] = json!(w);
        }
    }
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
    const MANIFEST: &str = r#"{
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
        }"#;
    fn manifest() -> Manifest {
        serde_json::from_str(MANIFEST).unwrap()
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

    // ---- packs that come with an install

    fn build(m: &Manifest) -> crate::feed::Build {
        crate::feed::Build {
            app_id: "premiere".into(), sap: m.sap_code.clone(), feed_version: "27.0".into(), product_version: m.product_version.clone(),
            platform: "win64".into(), build_guid: "guid-27.0.0.88".into(), offers: vec![],
        }
    }

    fn extra_of(id: &str, prefix: &Path, m: &Manifest, opts: &crate::feed::PlanOpts) -> Result<(crate::feed::DownloadPlan, Extra)> {
        let plan = crate::feed::plan_with(&build(m), m, "en_US", opts);
        let x = Extra::new(&crate::catalog::find(id).unwrap(), prefix, &build(m), m, &plan, opts)?;
        Ok((plan, x))
    }

    fn langs(x: &Extra) -> Vec<&str> {
        x.packs.iter().map(|p| p.lang.as_str()).collect()
    }

    fn opts(named: &[&str], no_speech_pack: bool) -> crate::feed::PlanOpts {
        crate::feed::PlanOpts { speech_langs: named.iter().map(|s| s.to_string()).collect(), no_speech_pack, ..Default::default() }
    }

    /// The manifest without its English pack.
    fn no_english() -> Manifest {
        let mut m = manifest();
        m.packages.package.retain(|p| !p.name.ends_with("esl_lp_en"));
        let mods = m.modules["Module"].as_array().unwrap().iter().filter(|x| x["Id"] != "PPRO-esl_lp_en").cloned().collect::<Vec<_>>();
        m.modules = json!({"Module": mods});
        m
    }

    #[test]
    fn premiere_brings_english_and_media_encoder_nothing() {
        let (m, p) = (manifest(), Path::new("/p"));
        let of = |id: &str, o: &crate::feed::PlanOpts| langs(&extra_of(id, p, &m, o).unwrap().1).join(" ");
        assert_eq!(of("premiere", &opts(&[], false)), "en");
        assert_eq!(of("premiere", &opts(&["pt"], false)), "en pt", "English stays in beside the ones named");
        assert_eq!(of("premiere", &opts(&["English", "pt_BR", "pt"], false)), "en pt");
        assert_eq!(of("premiere", &opts(&["pt"], true)), "pt", "--no-speech-pack: only the ones named");
        assert_eq!(of("premiere", &opts(&[], true)), "");
        assert_eq!(of("mediaencoder", &opts(&[], false)), "");
        assert_eq!(of("mediaencoder", &opts(&["en"], false)), "en");
        assert_eq!(of("photoshop", &opts(&[], false)), "");
        assert_eq!(of("premiere", &crate::feed::PlanOpts { speech_packs: true, ..Default::default() }), "", "all 16 are in the plan itself");
        // Over an earlier build that has the pack: the plan keeps it, as an update does.
        let kept = crate::feed::PlanOpts { keep_modules: vec!["PPRO-esl_lp_en".into()], ..Default::default() };
        assert_eq!(of("premiere", &kept), "");
        assert_eq!(code(extra_of("premiere", p, &m, &opts(&["tlh"], false)).err().unwrap()), "unknown-language");
    }

    #[test]
    fn every_size_of_an_install_counts_the_packs() {
        let _env = crate::download::cache_env_lock();
        let prefix = scratch("sizes");
        std::env::set_var("XDG_CACHE_HOME", prefix.join("cache"));
        let (plan, mut x) = extra_of("premiere", &prefix, &manifest(), &opts(&["pt"], false)).unwrap();
        assert!(!plan.packages.iter().any(|p| p.name.contains("esl_lp")), "never in the request that installs the app");
        assert_eq!((x.packages(), x.bytes()), (2, 910300676 + 895005716));
        let (download, unpacked, dir) = x.space();
        assert_eq!((download, unpacked), (x.bytes(), x.bytes()));
        assert!(dir.unwrap().ends_with("PPRO-27.0.0.88-win64-speech/products"), "where `speech-packs add` goes on");
        assert_eq!(x.with_modules(&plan.modules), vec!["PPRO-ObjectMask", "PPRO-esl_lp_en", "PPRO-esl_lp_pt"]);
        let mut r = json!({"ok": true});
        x.report(&Emitter::new(true), &mut r, true);
        assert_eq!(r["speech_packs"]["would_add"][0]["lang"], "en");
        assert_eq!(r["speech_packs"]["would_add"][0]["download_bytes"], 910300676u64);
        assert!(r.get("warning").is_none());
        // A disk that holds the app and not the packs: the app is installed without them.
        let free = crate::snapshot::free_bytes(&prefix).unwrap();
        for p in &mut x.packs {
            p.installed_bytes = free;
        }
        crate::download::check_space_with(&prefix, None, &small(&plan), &mut x).unwrap();
        assert!(x.is_empty());
        let mut r = json!({"ok": true});
        x.report(&Emitter::new(true), &mut r, false);
        assert!(r["warning"].as_str().unwrap().contains("not enough free disk space"), "{r}");
        assert_eq!(r["speech_packs"]["reason_code"], "disk-full");
        std::env::remove_var("XDG_CACHE_HOME");
        let _ = std::fs::remove_dir_all(&prefix);
    }

    /// The plan with packages of one byte, so that it fits on any disk.
    fn small(plan: &crate::feed::DownloadPlan) -> crate::feed::DownloadPlan {
        let mut p = plan_add(&app("premiere", "27.0.0.88", "2027", ""), &manifest(), &[]);
        p.packages = plan.packages.clone();
        for x in &mut p.packages {
            (x.bytes, x.extract_bytes) = (1, 1);
        }
        p.total_bytes = p.packages.len() as u64;
        p
    }

    #[test]
    fn a_missing_pack_is_a_warning_with_the_command() {
        let (_, mut x) = extra_of("premiere", Path::new("/home/a b/pr"), &manifest(), &opts(&["pt"], false)).unwrap();
        x.leave_out("network", "its download failed (timed out)");
        let mut r = json!({"ok": true});
        x.report(&Emitter::new(true), &mut r, false);
        let command = "mudhut speech-packs add en pt --app premiere --version 27 --prefix '/home/a b/pr'";
        assert_eq!(r["speech_packs"]["command"], command);
        assert_eq!((&r["speech_packs"]["reason"], &r["speech_packs"]["reason_code"]), (&json!("its download failed (timed out)"), &json!("network")));
        assert_eq!(r["speech_packs"]["added"], json!([]));
        assert_eq!(r["speech_packs"]["not_added"].as_array().unwrap().len(), 2);
        let w = r["warning"].as_str().unwrap();
        assert!(w.starts_with("Premiere Pro 27.0 is installed, but the Speech to Text packs for English and Portuguese were not added") && w.ends_with(command), "{w}");
        assert_eq!((r["ok"].as_bool(), crate::failure::ok_exit()), (Some(true), 0));
        assert_eq!(quoted("/home/me/it's"), "'/home/me/it'\\''s'");
    }

    #[test]
    fn a_version_without_an_english_pack_installs_with_a_warning() {
        let m = no_english();
        let (_, x) = extra_of("premiere", Path::new("/p"), &m, &opts(&[], false)).unwrap();
        assert!(x.is_empty());
        let mut r = json!({"ok": true});
        x.report(&Emitter::new(true), &mut r, false);
        assert!(r["warning"].as_str().unwrap().contains("Adobe has no English Speech to Text pack for Premiere Pro 27.0"), "{r}");
        assert_eq!((&r["speech_packs"]["reason_code"], &r["speech_packs"]["not_added"]), (&json!("not-offered"), &json!([])));
        assert!(r["warning"].as_str().unwrap().ends_with("mudhut speech-packs --app premiere --version 27 --prefix /p"));
        let mut r = json!({"ok": true});
        extra_of("premiere", Path::new("/p"), &m, &opts(&[], true)).unwrap().1.report(&Emitter::new(true), &mut r, false);
        assert_eq!(r, json!({"ok": true}), "--no-speech-pack: nothing to say");
    }

    #[test]
    fn an_offline_package_without_the_pack_still_installs() {
        let dir = scratch("offline");
        let (plan, mut x) = extra_of("premiere", Path::new("/p"), &manifest(), &opts(&[], false)).unwrap();
        x.only_from(&dir);
        assert!(x.is_empty() && x.why.contains("offline package") && x.code == "offline-package");
        let (_, mut x) = extra_of("premiere", Path::new("/p"), &manifest(), &opts(&[], false)).unwrap();
        std::fs::create_dir_all(dir.join(&plan.sap)).unwrap();
        std::fs::File::create(dir.join(&plan.sap).join("en.zip")).unwrap().set_len(910300676).unwrap();
        x.only_from(&dir);
        assert_eq!(langs(&x), vec!["en"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_update_keeps_the_packs_at_their_new_version() {
        let mut m = manifest();
        for p in &mut m.packages.package {
            p.version = "27.1.0.5".into();
        }
        let plan = crate::feed::plan_with(&build(&m), &m, "en_US", &crate::feed::PlanOpts { only_modules: Some(vec!["PPRO-esl_lp_pt".into()]), ..Default::default() });
        let pt: Vec<_> = plan.packages.iter().filter(|p| p.name.contains("esl_lp")).map(|p| (p.name.as_str(), p.version.as_str())).collect();
        assert_eq!(pt, vec![("AdobePremierePro27AllTrial-esl_lp_pt", "27.1.0.5")]);
        assert_eq!((plan.modules.as_slice(), plan.total_bytes), (["PPRO-esl_lp_pt".to_string()].as_slice(), 2500000000 + 895005716));
    }

    /// A prefix with Premiere Pro 27.0.0.88 as Adobe's installer leaves it.
    fn premiere_prefix(name: &str, modules: &str) -> PathBuf {
        let prefix = scratch(name);
        crate::hdpimdb::tests::make_db(&prefix.join(crate::hdpimdb::DB_REL), &[("PPRO", "27.0", &[
            ("BaseVersion", "27.0"), ("BuildVersion", "27.0.0.88"), ("BuildGuid", "guid-27.0.0.88"), ("InstallDir", "C:\\Program Files\\Adobe"),
            ("AppLaunch", "[INSTALLDIR]\\Adobe Premiere Pro 2027\\Adobe Premiere Pro.exe"), ("InstallLang", "en_US"), ("modules", modules),
        ], &[])]);
        let exe = prefix.join("drive_c/Program Files/Adobe/Adobe Premiere Pro 2027/Adobe Premiere Pro.exe");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, b"MZ").unwrap();
        prefix
    }

    #[test]
    fn a_premiere_without_any_pack_is_told_how_to_add_one() {
        let ids = ["premiere".to_string()];
        let hints = |prefix: &Path, ids: &[String]| without_pack(prefix, &crate::inventory::inventory(&prefix.display().to_string()).unwrap().apps, ids);
        let _env = crate::download::cache_env_lock();
        let prefix = premiere_prefix("hint", "PPRO-ObjectMask");
        std::env::set_var("XDG_CACHE_HOME", prefix.join("cache"));
        let h = hints(&prefix, &ids);
        assert_eq!(h.len(), 1);
        assert_eq!((&h[0]["lang"], &h[0]["name"], &h[0]["download_bytes"]), (&json!("en"), &json!("English"), &Value::Null), "Adobe's manifest is not here");
        let kept = prefix.join("cache/mudhut/manifests");
        std::fs::create_dir_all(&kept).unwrap();
        std::fs::write(kept.join("guid-27_0_0_88.json"), MANIFEST).unwrap();
        let h = hints(&prefix, &ids);
        assert_eq!((&h[0]["download_bytes"], &h[0]["installed_bytes"]), (&json!(910300676u64), &json!(910242185u64)));
        assert!(h[0]["message"].as_str().unwrap().contains("Add English (about 0.9 GB) with: mudhut speech-packs add en"));
        std::env::remove_var("XDG_CACHE_HOME");
        assert_eq!(h[0]["command"], format!("mudhut speech-packs add en --app premiere --version 2027 --prefix {}", prefix.display()));
        assert!(hints(&prefix, &["photoshop".into()]).is_empty(), "only for the apps of this update");
        // A pack copied in by hand works too.
        std::fs::create_dir_all(prefix.join(packs_folder("PPRO", "27.0").unwrap()).join("2.2.11/en")).unwrap();
        assert!(hints(&prefix, &ids).is_empty());
        let other = premiere_prefix("hint2", "PPRO-esl_lp_pt");
        assert!(hints(&other, &ids).is_empty(), "one language is enough");
        for d in [prefix, other] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn removing_the_app_leaves_no_pack_and_no_other_app_loses_one() {
        let prefix = scratch("gone");
        let at = |sap: &str, base: &str| prefix.join(packs_folder(sap, base).unwrap()).join("2.2.11/en");
        for (sap, base) in [("PPRO", "27.0"), ("PPRO", "26.0"), ("AME", "27.0")] {
            std::fs::create_dir_all(at(sap, base)).unwrap();
        }
        remove_leftovers(&prefix, "PPRO", "");
        remove_leftovers(&prefix, "PHSP", "27.0");
        remove_leftovers(&prefix, "PPRO", "27.0");
        let common = prefix.join("drive_c/Program Files/Common Files/Adobe");
        assert!(!common.join("Premiere Pro/27.0").exists() && at("PPRO", "26.0").exists() && at("AME", "27.0").exists());
        remove_leftovers(&prefix, "PPRO", "26.0");
        assert!(!common.join("Premiere Pro").exists() && common.is_dir());
        let _ = std::fs::remove_dir_all(&prefix);
    }

    /// Roll an update back that found no pack: the one that came later goes too.
    #[test]
    fn a_rollback_takes_the_packs_back_with_the_app() {
        for (name, had) in [("back-none", None), ("back-old", Some("2.2.11/en"))] {
            let prefix = premiere_prefix(name, if had.is_some() { "PPRO-esl_lp_en" } else { "" });
            let esl = prefix.join(packs_folder("PPRO", "27.0").unwrap());
            if let Some(d) = had {
                std::fs::create_dir_all(esl.join(d)).unwrap();
                std::fs::write(esl.join(d).join("model.bin"), "old").unwrap();
            }
            let db = crate::hdpimdb::Db::read(&prefix).unwrap().unwrap();
            let entries = crate::snapshot::scope(&prefix, "drive_c/Program Files/Adobe/Adobe Premiere Pro 2027", db.product("PPRO", "27.0"), &[]);
            let (dir, mut meta) = crate::snapshot::create(&prefix, "premiere", "PPRO", Some("27.0.0.88"), Some("27.1.0.5"), entries).unwrap();
            // The update brings another engine folder, and the user adds a language after it.
            let _ = std::fs::remove_dir_all(&esl);
            std::fs::create_dir_all(esl.join("2.3.0/en")).unwrap();
            std::fs::write(esl.join("2.3.0/en/model.bin"), "new").unwrap();
            crate::snapshot::commit(&prefix, &dir, &mut meta).unwrap();
            std::fs::create_dir_all(esl.join("2.3.0/pt")).unwrap();
            std::fs::write(esl.join("2.3.0/pt/model.bin"), "later").unwrap();
            crate::snapshot::restore(&prefix, &dir, &mut meta, crate::snapshot::When::Later).unwrap();
            assert!(!esl.join("2.3.0").exists(), "{name}");
            match had {
                Some(d) => assert_eq!(std::fs::read_to_string(esl.join(d).join("model.bin")).unwrap(), "old"),
                None => assert!(!esl.exists()),
            }
            assert!(!crate::state::dir(&prefix).join("kept").exists(), "{name}: a pack is not a file of the user's");
            let _ = std::fs::remove_dir_all(&prefix);
        }
    }

    /// Adobe's installer played by a script: `body` runs in place of the wine that would start it.
    fn fake_installer(prefix: &Path, body: &str) -> crate::hdpim::Config {
        use std::os::unix::fs::PermissionsExt;
        let wine = prefix.join("wine");
        std::fs::write(&wine, format!("#!/bin/sh\ncase \"$*\" in *HDPIM.dll*) ;; *) exit 0 ;; esac\ncp \"$PWD\"/driver-*.xml '{0}/request.xml'\n{body}\n", prefix.display())).unwrap();
        std::fs::set_permissions(&wine, std::fs::Permissions::from_mode(0o755)).unwrap();
        crate::hdpim::Config { wine, hdpim_host: "host.exe".into(), extractor: "x".into(), register: "x".into(), accc_packages: "x".into() }
    }

    /// An `Extra` with the English pack staged as after its download (in a folder of its own, not the cache).
    fn staged(prefix: &Path) -> Extra {
        let m = manifest();
        let package = prefix.join("package");
        std::fs::create_dir_all(package.join("PPRO")).unwrap();
        std::fs::write(package.join("PPRO/Application.json"), "{}").unwrap();
        std::fs::File::create(package.join("PPRO/en.zip")).unwrap().set_len(910300676).unwrap();
        let mut x = extra_of("premiere", prefix, &m, &opts(&[], false)).unwrap().1;
        x.only_from(&package);
        x
    }

    #[test]
    fn the_pack_goes_in_after_the_app_and_its_failure_leaves_the_app() {
        let _env = crate::download::cache_env_lock();
        let esl = "drive_c/Program Files/Common Files/Adobe/Premiere Pro/27.0/SpeechESL/2.2.11/en";
        let half = format!("mkdir -p \"$WINEPREFIX/{esl}\"; echo half > \"$WINEPREFIX/{esl}/model.bin\"");
        let record = format!(
            "python3 -c \"import sqlite3,os; c=sqlite3.connect(os.environ['WINEPREFIX']+'/{}'); c.execute(\\\"update product_installation_meta_info set Value='PPRO-ObjectMask,PPRO-esl_lp_en' where Key='modules'\\\"); c.commit()\"",
            crate::hdpimdb::DB_REL);
        for (name, body, works) in [
            ("good", format!("{half}\n{record}\necho 'All 1 tasks completed.'"), true),
            ("damaged", format!("{half}\necho 'extract failed'; exit 3"), false),
        ] {
            let prefix = premiere_prefix(name, "PPRO-ObjectMask");
            std::env::set_var("XDG_CACHE_HOME", prefix.join("cache"));
            let cfg = fake_installer(&prefix, &body);
            let mut x = staged(&prefix);
            x.install(&Emitter::new(true), &cfg);
            let mut r = json!({"ok": true});
            x.report(&Emitter::new(true), &mut r, false);
            let xml = std::fs::read_to_string(prefix.join("request.xml")).unwrap();
            assert!(xml.contains("<Id>PPRO-ObjectMask</Id>") && xml.contains("<Id>PPRO-esl_lp_en</Id>") && !xml.contains("<Dependency>"), "{xml}");
            assert_eq!(prefix.join(esl).exists(), works, "{name}: no half pack stays");
            assert_eq!(r["speech_packs"][if works { "added" } else { "not_added" }][0]["lang"], "en", "{r}");
            assert_eq!(r.get("warning").is_some(), !works, "{r}");
            assert!(crate::hdpim::installed_exe_for(&prefix, &crate::catalog::find("premiere").unwrap(), "PPRO", "27.0").is_some());
            assert!(!prefix.join("cache/mudhut/PPRO-27.0.0.88-win64-speech").exists(), "{name}: the package does not stay");
            assert!(prefix.join("package/PPRO/en.zip").exists(), "the offline package is only read");
            let _ = std::fs::remove_dir_all(&prefix);
        }
        std::env::remove_var("XDG_CACHE_HOME");
    }
}
