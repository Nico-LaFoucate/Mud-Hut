// SPDX-License-Identifier: Apache-2.0
//! `mudhut update`, `mudhut rollback`, `mudhut snapshots`.
//!
//! An update is Adobe's own: HDPIM's `hdpimInstallUpdate` with the newer build's packages (the
//! same DriverInfo as an install, plus `DeleteUserPreferences=false`). HDPIM removes the old
//! package set by its own uninstall lists and lays down the new one; preferences, presets and
//! third-party plug-ins stay (lab-proven on Audition by agent B, 2026-10-16).
//!
//! Order, so that nothing changes until everything that can fail without changing anything has
//! succeeded:
//!   lock -> plan -> preflight (apps closed, runtime, disk) -> download + verify ->
//!   end the prefix's wine session -> snapshot -> apply (HDPIM) -> verify -> provision.
//! Any failure after the snapshot puts the snapshot back (automatic rollback).
//!
//! Prefixes copied from Windows (operator decision, 2026-10-16: they MUST be updatable):
//! - with Windows' records (caps/hdpim.db rows): updated exactly like an HDPIM install;
//! - without records: ADOPTED first. HDPIM installs the very build the copy is (its records
//!   then exist, its uninstall lists name the copy's files) over the copied folder, and the
//!   update then runs as usual, so HDPIM removes the old build's files by Adobe's own lists and
//!   files the user added (plug-ins) stay. When Adobe no longer offers the copied build, the
//!   newer build is installed over the copy directly (files the old build had and the new one
//!   does not stay behind; said in the result).
//!
//! The run survives its reader: output ignores a closed pipe, SIGHUP is ignored, every event also
//! goes to `<prefix>/.mudhut/update.log`, and `<prefix>/.mudhut/state.json` says what is running,
//! so `check-updates` can show an update that outlived the Collider window that started it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{json, Value};

use crate::failure::{Failure, EX_DEP, EX_FAIL, EX_NET, EX_ROLLBACK_FAILED, EX_ROLLED_BACK, EX_RUNNING};
use crate::feed::{Candidate, DownloadPlan};
use crate::feedcache::{self, Mode};
use crate::hdpim::{Expect, Op};
use crate::inventory::{InstalledApp, Managed};
use crate::output::Emitter;
use crate::snapshot::When;
use crate::state;

#[derive(Default)]
pub struct UpdateOpts {
    pub prefix: String,
    pub apps: Vec<String>,
    pub all: bool,
    pub to: Option<String>,
    pub no_snapshot: bool,
    pub dry_run: bool,
    pub keep_download: bool,
    /// Products dirs holding packages to reuse (an offline package, a kept download).
    pub sources: Vec<PathBuf>,
}

/// One app's planned update.
struct Job {
    app: InstalledApp,
    from: Option<String>,
    target: Candidate,
    /// For a copy without records: the copied build to register first (None: install the
    /// target over the copy directly).
    adopt: Option<Candidate>,
    adopt_needed: bool,
    plan: Option<DownloadPlan>,
    raw_manifest: Option<String>,
    adopt_plan: Option<(DownloadPlan, String)>,
    /// Dependency components whose build changes: (plan, raw manifest).
    deps: Vec<(DownloadPlan, String)>,
    download_bytes: u64,
    extract_bytes: u64,
    roots: BTreeMap<String, PathBuf>,
    adopt_roots: BTreeMap<String, PathBuf>,
    /// The cache folders in `roots` and `adopt_roots`, kept from other jobs' cleanup.
    in_use: crate::cacheuse::InUse,
}

impl Job {
    /// How much of `download_bytes` an earlier try left in the cache: it needs no more space.
    fn bytes_on_disk(&self) -> u64 {
        let plans = self.plan.iter().chain(self.adopt_plan.iter().map(|(p, _)| p)).chain(self.deps.iter().map(|(p, _)| p));
        plans.filter_map(|p| Some(crate::download::bytes_on_disk(p, &crate::download::cache_products_dir(p).ok()?))).sum()
    }
}

/// The outcome of one app, as the `app_result` event and the terminal result's `apps[]`.
#[derive(Debug, Clone)]
struct Outcome {
    app: String,
    ok: bool,
    from: Option<String>,
    to: Option<String>,
    /// "updated" | "up_to_date" | "unchanged" | "rolled_back" | "incomplete".
    state: String,
    message: String,
    exit: u8,
    extra: serde_json::Map<String, Value>,
}

impl Outcome {
    fn json(&self) -> Value {
        let mut v = json!({"event":"app_result","app":self.app,"ok":self.ok,"from":self.from,"to":self.to});
        if !self.ok || self.state != "updated" {
            v["state"] = json!(self.state);
            v["message"] = json!(self.message);
        }
        for (k, x) in &self.extra {
            v[k] = x.clone();
        }
        v
    }
}

fn name_of(app_id: &str) -> String {
    crate::catalog::find(app_id).map(|a| a.name.trim_end_matches(" (experimental)").to_string()).unwrap_or_else(|| app_id.into())
}

/// Plain "Close X first." Failure for a busy prefix.
fn busy_failure(b: &crate::busy::Busy, doing: &str) -> anyhow::Error {
    let names = b.blocking_names();
    Failure::new(
        if b.apps.is_empty() && b.other.is_empty() { "installer-running" } else { "app-running" },
        EX_RUNNING,
        format!("{} {doing} needs every Adobe app in this prefix closed. Nothing was changed.", crate::busy::close_first_sentence(&names)),
    )
    .with("prefix_changed", false)
    .with("apps_running", json!(names))
    .into()
}

/// `mudhut repair`: the seeding step of an install/update on its own (absent files + pim.db records),
/// with the prefix's wine session ended first, as an update does.
pub(crate) fn cmd_repair(em: &Emitter, prefix: &Path) -> Result<()> {
    if !prefix.join("drive_c").is_dir() {
        anyhow::bail!("{} is not a prefix (no drive_c)", prefix.display());
    }
    // Hold the prefix as install and update do: `neutron launch` refuses meanwhile, and a repair
    // cannot run in the middle of another Mud Hut job.
    let mut lock = state::lock(prefix, "repair")?;
    quiesce(em, prefix)?;
    finish_cut_off(em, prefix, &mut lock)?;
    let cfg = crate::hdpim::discover(&crate::download::repo_tools_dir()?, crate::download::accc_packages_dir(em)?, Some(prefix))?;
    crate::hdpim::seed_runtime(em, &cfg, prefix)?;
    em.result(&json!({ "ok": true, "prefix": prefix, "repaired": ["desktop-components"] }));
    Ok(())
}

/// End the prefix's wine session with no app open: Adobe's helpers are closed by
/// `neutron teardown` (the full, graceful one; it runs only when no app is open), then wait for
/// every process of the prefix to be gone, so the registry files on disk are complete.
pub(crate) fn quiesce(em: &Emitter, prefix: &Path) -> Result<()> {
    let b = crate::busy::scan(prefix);
    if b.blocking() {
        return Err(busy_failure(&b, "This"));
    }
    if !b.any {
        return Ok(());
    }
    if !b.helpers.is_empty() {
        em.note(&format!("closing background helpers ({})", b.helpers.join(", ")));
        let _ = std::process::Command::new("neutron")
            .args(["--json", "teardown", "--prefix"])
            .arg(prefix)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(90);
    loop {
        let b = crate::busy::scan(prefix);
        if !b.any {
            return Ok(());
        }
        if b.blocking() {
            return Err(busy_failure(&b, "This"));
        }
        if std::time::Instant::now() >= deadline {
            let left: Vec<String> = crate::busy::prefix_procs(prefix).iter().map(|p| p.exe_name()).collect();
            return Err(Failure::new(
                "prefix-busy",
                EX_RUNNING,
                format!("Something is still running in this prefix ({}). Close it, then try again. Nothing was changed.", left.join(", ")),
            )
            .with("prefix_changed", false)
            .into());
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn set_progress(prefix: &Path, st: &mut state::State, stage: &str) {
    if let Some(p) = st.in_progress.as_mut() {
        p.stage = stage.into();
    }
    let _ = state::write_state(prefix, st);
}

/// Adobe's product list for `feed_platform` ("win64", or "win32,win64" for the shared
/// components, which are often 32-bit-labeled): the cache when fresh (1 h), else one fetch.
fn feed_xml(ledger: &crate::ledger::Ledger, feed_platform: &str) -> Result<String> {
    let f = feedcache::feed(ledger, feed_platform, Duration::from_secs(3600), Mode::Normal);
    f.xml.ok_or_else(|| {
        Failure::new("network", EX_NET, f.error.unwrap_or_else(|| "Couldn't reach Adobe's servers.".into()) + " Nothing was changed.")
            .with("prefix_changed", false)
            .into()
    })
}

/// Feed candidates for `sap` on `platform`.
fn candidates(ledger: &crate::ledger::Ledger, platform: &str, sap: &str) -> Result<Vec<Candidate>> {
    let xml = feed_xml(ledger, platform)?;
    let doc = roxmltree::Document::parse(&xml).context("parsing Adobe's product list")?;
    Ok(crate::feed::candidates_from_doc(&doc, sap, platform))
}

/// The manifest of `c`, from the forever cache or one fetch (network failure: exit 5).
fn manifest(ledger: &crate::ledger::Ledger, c: &Candidate) -> Result<(crate::feed::Manifest, String)> {
    feedcache::manifest(ledger, &c.build_guid, false).ok_or_else(|| {
        Failure::new("network", EX_NET, format!("Couldn't download Adobe's description of {} {}. Nothing was changed.", c.sap, c.product_version))
            .with("prefix_changed", false)
            .into()
    })
}

fn plan_shallow(p: &DownloadPlan) -> DownloadPlan {
    DownloadPlan {
        app: p.app.clone(),
        sap: p.sap.clone(),
        name: p.name.clone(),
        product_version: p.product_version.clone(),
        base_version: p.base_version.clone(),
        platform: p.platform.clone(),
        build_guid: p.build_guid.clone(),
        language: p.language.clone(),
        packages: p.packages.clone(),
        total_bytes: p.total_bytes,
        dependencies: p.dependencies.clone(),
        modules: p.modules.clone(),
        skipped_modules: p.skipped_modules.clone(),
        skipped_bytes: p.skipped_bytes,
    }
}

/// Every dependency the target build names, resolved to the newest build of its base, with its
/// plan + raw manifest. ALL of them go into the request and are staged in full, unchanged ones
/// too.
///
/// 🚨 HDPIM takes the request's dependency list as the product's new set of references and
/// UNINSTALLS a dependency no request lists any more when nothing else refers to it. Measured
/// (lab, 2026-10-16, Photoshop 27.8 -> 27.11 with the unchanged dependencies left out of the
/// request): "Starting 'UN-INSTALL' task for Package (Name: AdobeUXPWebViewSupport_x64-mul ...)",
/// the Adobe Color profiles, UAM and the 3D viewer plug-in were removed, and their records with
/// them. On the copy of a Windows machine they survived only because After Effects and Premiere
/// still referred to them. And like the app's own unchanged packages, an unchanged dependency
/// must be present in the ESD folder (HDPIM: "selected but only DB operation required").
fn plan_deps(ledger: &crate::ledger::Ledger, plan: &mut DownloadPlan) -> Result<Vec<(DownloadPlan, String)>> {
    let mut deps = Vec::new();
    let mut keep = Vec::new();
    if plan.dependencies.is_empty() {
        return Ok(deps);
    }
    let xml = feed_xml(ledger, "win32,win64")?;
    let doc = roxmltree::Document::parse(&xml).context("parsing Adobe's product list")?;
    for d in plan.dependencies.clone() {
        let mut picked = None;
        for platform in ["win64", "win32"] {
            let all = crate::feed::candidates_from_doc(&doc, &d.sap, platform);
            let same_base = all.iter().find(|c| !d.base_version.is_empty() && crate::version::eq(&c.base(), &d.base_version)).cloned();
            if let Some(c) = same_base.or_else(|| all.first().cloned()) {
                picked = Some(c);
                break;
            }
        }
        let Some(c) = picked else { continue };
        let (m, raw) = manifest(ledger, &c)?;
        let dp = crate::feed::plan(&c.to_build(&d.sap.to_lowercase()), &m, &plan.language);
        keep.push(d.clone());
        deps.push((dp, raw));
    }
    plan.dependencies = keep;
    Ok(deps)
}

/// Yearly versions sit side by side, and `--to` names one build of one of them: the install of
/// that build's yearly version is the one to update, the others of the same app are left alone.
/// (With no install of that year, nothing is skipped and planning explains the build.)
fn other_year_of_target(apps: &[InstalledApp], a: &InstalledApp, to: Option<&str>) -> bool {
    let Some(want) = to else { return false };
    let year_of = |x: &InstalledApp| x.version.as_deref().map(crate::version::major);
    let target = crate::version::major(want);
    year_of(a) != Some(target) && apps.iter().any(|x| x.id == a.id && year_of(x) == Some(target))
}

/// Whether an app that cannot be planned ends the run. Not beside other installed versions of it: a
/// Premiere Pro 2025 copied from Windows must not keep the 2027 one from being updated.
fn is_whole_job(wanted: usize, all: bool) -> bool {
    wanted == 1 && !all
}

/// What planning an app came to.
#[derive(Default)]
struct Planned {
    /// None: nothing newer to take.
    job: Option<Job>,
    /// The newer build that was passed over because it is blocked, as a sentence.
    skipped: Option<String>,
}

fn plan_job(
    ledger: &crate::ledger::Ledger,
    verified: &crate::verified::List,
    app: &InstalledApp,
    to: Option<&str>,
    runtime: Option<&str>,
) -> Result<Planned> {
    let platform = ledger.app(&app.id).map(|la| ledger.platform_for(la).to_string()).unwrap_or_else(|| "win64".into());
    plan_from(candidates(ledger, &platform, &app.sap)?, verified, app, to, runtime)
}

/// The update of `app` out of the builds Adobe offers (`cands`): the newest one that is not blocked,
/// or `to`.
fn plan_from(
    cands: Vec<Candidate>,
    verified: &crate::verified::List,
    app: &InstalledApp,
    to: Option<&str>,
    runtime: Option<&str>,
) -> Result<Planned> {
    let (iv, base, adopt_from) = crate::updates::installed_identity(app, &cands);
    let Some(base) = base else {
        return Err(Failure::new(
            "unknown-version",
            EX_FAIL,
            format!(
                "The installed {}{} could not be matched to a version Adobe offers, so it cannot be updated here.",
                app.name,
                app.version.as_deref().map(|v| format!(" {}", crate::version::label(v))).unwrap_or_default()
            ),
        )
        .with("prefix_changed", false)
        .into());
    };
    let blocked = |c: &Candidate| verified.blocks(c);
    let newer: Vec<&Candidate> = cands
        .iter()
        .filter(|c| crate::version::eq(&c.base(), &base) && iv.as_deref().map(|v| crate::version::cmp(&c.product_version, v) == std::cmp::Ordering::Greater).unwrap_or(true))
        .collect();
    let known = |c: &Candidate, why: &str| format!("{} {} has a known problem on Neutron: {why}", app.name, crate::version::label(&c.product_version));
    let skipped = newer.first().and_then(|c| Some(known(c, blocked(c)?.why()))).filter(|_| to.is_none());
    let target = match to {
        Some(want) => {
            let Some(c) = cands.iter().find(|c| crate::version::eq(&c.product_version, want) || c.feed_version == want) else {
                return Err(Failure::new("build-gone", EX_FAIL, format!("Adobe does not offer {} {want}.", app.name)).with("prefix_changed", false).into());
            };
            if !crate::version::eq(&c.base(), &base) {
                return Err(Failure::new(
                    "new-major",
                    EX_FAIL,
                    format!("{} {want} is a new yearly version, not an update. Install it beside the current one with `mudhut install {} --version {}`.", app.name, app.id, crate::version::major(&c.product_version)),
                )
                .with("prefix_changed", false)
                .into());
            }
            if !newer.iter().any(|n| n.build_guid == c.build_guid) {
                return Ok(Planned::default()); // not newer than what is installed: nothing to do
            }
            c.clone()
        }
        None => match newer.iter().find(|c| blocked(c).is_none()) {
            Some(c) => (*c).clone(),
            None => return Ok(Planned { job: None, skipped }),
        },
    };
    if let Some(b) = blocked(&target) {
        return Err(Failure::new(
            "blocked-build",
            EX_FAIL,
            known(&target, b.why()),
        )
        .with("prefix_changed", false)
        .into());
    }
    // As `check-updates` does.
    if let Some(why) = crate::updates::needs_runtime(verified, &app.sap, &target.base(), &target.product_version, runtime) {
        return Err(Failure::new("needs-runtime", EX_DEP, format!("{}: {why} Nothing was changed.", app.name)).with("prefix_changed", false).into());
    }
    let adopt_needed = app.managed_by == Managed::AdoptNeeded;
    let job = Job {
        app: app.clone(),
        from: iv,
        adopt: if adopt_needed { adopt_from.filter(|a| a.build_guid != target.build_guid) } else { None },
        adopt_needed,
        target,
        plan: None,
        raw_manifest: None,
        adopt_plan: None,
        deps: vec![],
        download_bytes: 0,
        extract_bytes: 0,
        roots: BTreeMap::new(),
        adopt_roots: BTreeMap::new(),
        in_use: Default::default(),
    };
    Ok(Planned { job: Some(job), skipped })
}

/// Resolve the job's plans and sizes (network: manifests).
fn resolve_job(ledger: &crate::ledger::Ledger, job: &mut Job) -> Result<()> {
    let (m, raw) = manifest(ledger, &job.target)?;
    let opts = crate::updates::update_plan_opts(&job.app);
    // The update keeps the language Adobe's record says the app was installed in.
    let lang = opts.language.clone().unwrap_or_else(|| "en_US".to_string());
    let mut plan = crate::feed::plan_with(&job.target.to_build(&job.app.id), &m, &lang, &opts);
    job.deps = plan_deps(ledger, &mut plan)?;
    // ⛔ EVERY planned package is staged, not only the changed ones. HDPIM's update mode checks
    // that each package it selects is in the ESD folder, including an unchanged one it only
    // needs "a DB operation" for: Photoshop 27.8 -> 27.11 with only the changed packages staged
    // failed with "Package Zip './PHSP\AdobePhotoshop27-SuperCafModels.zip' is not present in
    // ESD Mode" (error 182; lab, AE2026 copy, 2026-10-16). An unchanged package that is already
    // on disk under another build is reused instead of downloaded (fetch_packages).
    if job.adopt_needed {
        if let Some(a) = &job.adopt {
            let (am, araw) = manifest(ledger, a)?;
            let mut ap = crate::feed::plan(&a.to_build(&job.app.id), &am, &lang);
            // The adoption install names the same dependencies as the update.
            ap.dependencies = plan.dependencies.clone();
            job.adopt_plan = Some((ap, araw));
        }
    }
    let staged = plan_shallow(&plan);
    job.download_bytes = staged.total_bytes
        + job.adopt_plan.as_ref().map(|(p, _)| p.total_bytes).unwrap_or(0)
        + job.deps.iter().map(|(d, _)| d.total_bytes).sum::<u64>();
    let ext = |p: &DownloadPlan| -> u64 { p.packages.iter().map(|x| if x.extract_bytes > 0 { x.extract_bytes } else { x.bytes * 2 }).sum() };
    job.extract_bytes = ext(&staged) + job.adopt_plan.as_ref().map(|(p, _)| ext(p)).unwrap_or(0) + job.deps.iter().map(|(d, _)| ext(d)).sum::<u64>();
    job.plan = Some(staged);
    job.raw_manifest = Some(raw);
    Ok(())
}

/// Download (verify) the job's packages into the cache; returns nothing, fills `roots`.
fn download_job(em: &Emitter, ledger: &crate::ledger::Ledger, job: &mut Job) -> Result<()> {
    let plan = job.plan.as_ref().expect("resolved");
    let dir = crate::download::cache_products_dir(plan)?;
    let writing = job.in_use.begin(em, &dir)?;
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let net = |e: anyhow::Error| -> anyhow::Error {
        if crate::failure::find(&e).is_some() {
            return e;
        }
        Failure::new("download-failed", EX_NET, format!("The download from Adobe failed ({}). Nothing was changed; downloaded packages are kept for the next try.", crate::net::told(&e)))
            .with("prefix_changed", false)
            .into()
    };
    crate::download::write_application_json(&dir, &plan.sap, job.raw_manifest.as_deref().unwrap_or("{}"))?;
    crate::download::fetch_packages(em, ledger, plan, &dir).map_err(net)?;
    drop(writing);
    job.roots.insert(plan.sap.clone(), dir.clone());
    for (dp, raw) in &job.deps {
        let ddir = crate::download::cache_products_dir(dp)?;
        let _writing = job.in_use.begin(em, &ddir)?;
        std::fs::create_dir_all(&ddir)?;
        crate::download::write_application_json(&ddir, &dp.sap, raw)?;
        crate::download::fetch_packages(em, ledger, dp, &ddir).map_err(net)?;
        job.roots.insert(dp.sap.clone(), ddir);
    }
    if let Some((ap, araw)) = &job.adopt_plan {
        let adir = crate::download::cache_products_dir(ap)?;
        let _writing = job.in_use.begin(em, &adir)?;
        std::fs::create_dir_all(&adir)?;
        crate::download::write_application_json(&adir, &ap.sap, araw)?;
        crate::download::fetch_packages(em, ledger, ap, &adir).map_err(net)?;
        job.adopt_roots.insert(ap.sap.clone(), adir);
        for (k, v) in &job.roots {
            if k != &ap.sap {
                job.adopt_roots.insert(k.clone(), v.clone());
            }
        }
    }
    Ok(())
}

/// Apply one job: (adopt) + update through HDPIM, then check the result.
fn apply_job(em: &Emitter, cfg: &crate::hdpim::Config, prefix: &Path, job: &Job) -> Result<PathBuf> {
    let cat = crate::catalog::find(&job.app.id).context("unknown app")?;
    let plan = job.plan.as_ref().expect("resolved");
    em.progress("apply", 5, "preparing the prefix for Adobe's installer");
    crate::hdpim::setup_prefix(em, cfg, prefix)?;
    crate::hdpim::seed_runtime(em, cfg, prefix)?;
    if let Some((ap, _)) = &job.adopt_plan {
        em.progress("apply", 20, &format!("registering the copied {} {} with Adobe's installer", job.app.name, ap.product_version));
        let xml_dir = job.adopt_roots.get(&ap.sap).cloned().context("adopt staged")?;
        let drv = crate::driver::write_driver_xml_roots(ap, &xml_dir, &job.adopt_roots, &crate::driver::Request::default())?;
        let expect = Expect { sap: ap.sap.clone(), base: ap.base_version.clone(), build: Some(ap.product_version.clone()), without_module: None, with_modules: vec![] };
        crate::hdpim::run_hdpim(em, cfg, prefix, Op::Install, &drv, &xml_dir, &expect, &cat)?;
    }
    // A recorded install (or a just-adopted copy) gets Adobe's update entry point; a copy whose
    // build Adobe no longer offers gets the newer build installed over it.
    let op = if job.adopt_needed && job.adopt.is_none() { Op::Install } else { Op::Update };
    em.progress("apply", 40, &format!("{} {} -> {} (Adobe's installer)", job.app.name, job.from.as_deref().map(crate::version::label).unwrap_or_default(), crate::version::label(&plan.product_version)));
    let xml_dir = job.roots.get(&plan.sap).cloned().context("staged")?;
    let req = crate::driver::Request { delete_user_preferences: Some(false) };
    let drv = crate::driver::write_driver_xml_roots(plan, &xml_dir, &job.roots, &req)?;
    let expect = Expect { sap: plan.sap.clone(), base: plan.base_version.clone(), build: Some(plan.product_version.clone()), without_module: None, with_modules: vec![] };
    crate::hdpim::run_hdpim(em, cfg, prefix, op, &drv, &xml_dir, &expect, &cat)?;

    em.set_stage(None);
    em.progress("verify", 90, "checking the updated app");
    let exe = crate::hdpim::installed_exe_for(prefix, &cat, &plan.sap, &plan.base_version)
        .context("Adobe's installer finished, but the app's program file is missing")?;
    if let Some(v) = crate::pe::file_version_string(&exe) {
        let (want, got) = (crate::version::key(&plan.product_version), crate::version::key(&v));
        if want.get(..2) != got.get(..2) {
            anyhow::bail!("Adobe's installer finished, but the program file still reports {v} instead of {}.", plan.product_version);
        }
    }
    crate::download::seed_ui_fonts(em, &exe, prefix);
    Ok(exe)
}

/// Roll back after a failure: end the wine session, put the snapshot back (all three hives),
/// re-provision. Returns notes; Err = the rollback itself failed.
/// The wine this prefix is stamped for (provision keeps the prefix on it).
pub(crate) fn stamped_wine(prefix: &Path) -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    crate::hdpim::runtime_for_prefix(&home, prefix)
}

/// What Adobe's installer had started (Microsoft's setups, a plug-in's own installer) can outlive it
/// for a moment: give it up to `wait` to end. No app can be open: the prefix is held.
fn wait_for_leftovers(prefix: &Path, wait: Duration) {
    let deadline = std::time::Instant::now() + wait;
    while crate::busy::scan(prefix).blocking() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn auto_rollback(em: &Emitter, prefix: &Path, dir: &Path, meta: &mut crate::snapshot::Meta, wait: Duration) -> Result<Vec<String>> {
    em.progress("rollback", 10, "putting the previous version back");
    wait_for_leftovers(prefix, wait);
    // Not quiesce's own words: they say that nothing was changed.
    quiesce(em, prefix).map_err(|_| {
        let b = crate::busy::scan(prefix);
        let left = if b.blocking() { b.blocking_names() } else { crate::busy::prefix_procs(prefix).iter().map(|p| p.exe_name()).collect() };
        anyhow::anyhow!("still running in this prefix: {}", left.join(", "))
    })?;
    let notes = crate::snapshot::restore(prefix, dir, meta, When::Now)?;
    em.progress("rollback", 80, "neutron prefix provision");
    let _ = crate::install::provision_quiet(prefix, stamped_wine(prefix).as_deref());
    em.progress("rollback", 100, "previous version restored");
    Ok(notes)
}

/// The first step of every job that changes a prefix: settle an update that was cut off (power loss,
/// a killed process) or a rollback that failed. Its copy is put back when the prefix is still as
/// that left it, and used up when the update had finished after all. When other Adobe apps were
/// installed or updated since, everything stays as it is and the user is told: putting the copy
/// back would take their records away. The caller holds the job lock; the prefix lock is taken here
/// when something is put back (and stays held). True when a version was put back.
pub(crate) fn finish_cut_off(em: &Emitter, prefix: &Path, lock: &mut state::Lock) -> Result<bool> {
    use crate::snapshot::CutOff;
    crate::snapshot::note_cut_off(prefix);
    let mut put_back = false;
    for (dir, mut meta) in crate::snapshot::list(prefix).into_iter().filter(|(_, m)| m.unfinished()).rev() {
        let name = name_of(&meta.app);
        let stays = |why: String| format!("The last update of {name} stopped before it finished, and {why}. If {name} does not open, install it again. The copy of the earlier version is kept in {}.", dir.display());
        let (state, message) = match crate::snapshot::cut_off(prefix, &dir, &meta) {
            CutOff::Finished(state) => {
                meta.state = state.into();
                crate::snapshot::write_meta(&dir, &meta)?;
                em.note(&format!("The last update of {name} had finished."));
                ("updated", String::new())
            }
            CutOff::Changed(since) => ("incomplete", stays(format!("{} since, so the earlier version was not put back", crate::busy::name_list(&since)))),
            CutOff::PutBack => {
                if !lock.take_prefix(prefix, "update")? {
                    return Err(state::already_running(prefix));
                }
                em.note(&format!("The last update of {name} stopped before it finished; putting back how it was first."));
                quiesce(em, prefix)?;
                match crate::snapshot::restore(prefix, &dir, &mut meta, When::Later) {
                    Ok(notes) => {
                        put_back = true;
                        notes.iter().for_each(|n| em.note(n));
                        ("rolled_back", "An update that stopped before it finished was undone.".to_string())
                    }
                    Err(e) if crate::failure::find(&e).is_some_and(|f| f.code == "snapshot-linked") => ("incomplete", stays("the earlier version cannot be put back, because its folder is a link".into())),
                    Err(e) => {
                        return Err(Failure::new(
                            "rollback-failed",
                            EX_ROLLBACK_FAILED,
                            format!("The last update of {name} stopped before it finished, and putting the earlier version back failed ({e:#}). \
                                     The copy is kept in {}; the next try goes on from here.", dir.display()),
                        )
                        .into())
                    }
                }
            }
        };
        let mut st = state::read_state(prefix);
        // Its own record, if it is still there, is settled with it.
        if st.in_progress.as_ref().is_some_and(|p| p.command != "install") {
            st.in_progress = None;
        }
        if state == "incomplete" {
            em.note(&message);
        }
        if st.last_update.as_ref().map(|l| &l.message) != Some(&message) || state != "incomplete" {
            let lu = state::LastUpdate {
                ok: state == "updated",
                app: meta.app.clone(),
                state: state.into(),
                message,
                at: crate::clock::now(),
                from: meta.from.clone(),
                to: meta.to.clone(),
                log: None,
            };
            st.history.push(lu.clone());
            st.last_update = Some(lu);
        }
        let _ = state::write_state(prefix, &st);
    }
    Ok(put_back)
}

pub fn cmd_update(em: &Emitter, o: UpdateOpts) -> Result<()> {
    let prefix_s = o.prefix.clone();
    let prefix = Path::new(&prefix_s);
    if !prefix.join("drive_c").is_dir() {
        return Err(Failure::new("bad-prefix", crate::failure::EX_BADPREFIX, format!("{} is not a prefix (it has no drive_c folder).", prefix.display())).with("prefix_changed", false).into());
    }
    if o.apps.is_empty() && !o.all {
        anyhow::bail!("name the apps to update (e.g. `mudhut update --prefix P photoshop`) or pass --all");
    }
    // A closing terminal must not end an update half-way.
    unsafe { libc::signal(libc::SIGHUP, libc::SIG_IGN) };
    if !o.sources.is_empty() {
        crate::download::add_package_sources(&o.sources);
    }
    let _held: Vec<_> = o.sources.iter().filter_map(|s| crate::cacheuse::hold_source(s)).collect();

    // One Mud Hut job per prefix; the prefix itself is taken only after the download (see
    // hdpim::wait_for_prefix), so the apps stay usable while it runs.
    let mut lock = if o.dry_run { None } else { Some(state::job_lock(prefix, "update")?) };
    if !o.dry_run {
        em.event(&json!({"event": "prefix_lock", "held": false}), "");
        crate::snapshot::note_cut_off(prefix);
        let log = state::log_path(prefix);
        let _ = std::fs::rename(&log, log.with_extension("log.1"));
        let _ = em.attach_log(&log);
        std::env::set_var("MUDHUT_HDPIM_LOG_DIR", state::logs_dir(prefix));
        crate::snapshot::clear_incomplete(prefix);
    }
    let mut st = state::read_state(prefix);

    // Preflight that needs nothing from the network.
    if which("neutron").is_none() {
        return Err(Failure::new("neutron-missing", EX_DEP, "The `neutron` command was not found. Run `neutron setup`. Nothing was changed.").with("prefix_changed", false).into());
    }
    em.progress("preflight", 5, "checking the prefix");
    let home = std::env::var_os("HOME").map(PathBuf::from).context("HOME is not set")?;
    if let Some(why) = crate::hdpim::stamp_problem(prefix) {
        return Err(Failure::new("runtime-stamp", EX_DEP, format!("{why} Nothing was changed."))
            .with("prefix_changed", false)
            .into());
    }
    if crate::hdpim::runtime_for_prefix(&home, prefix).is_none() {
        return Err(Failure::new(
            "runtime-missing",
            EX_DEP,
            "This prefix's Neutron runtime is not installed. Run `neutron update` first, then update the apps. Nothing was changed.",
        )
        .with("prefix_changed", false)
        .into());
    }

    // What an earlier run left half-way comes before anything else.
    if let Some(l) = lock.as_mut() {
        finish_cut_off(em, prefix, l)?;
        l.release_prefix();
        st = state::read_state(prefix);
    }

    // Plan.
    em.progress("preflight", 15, "reading what is installed");
    let inv = crate::inventory::inventory(&prefix_s)?;
    let ledger = crate::ledger::Ledger::load_quick(em, false)?;
    let vl = crate::verified::load(false);
    let wanted: Vec<&InstalledApp> = inv
        .apps
        .iter()
        .filter(|a| o.all || o.apps.contains(&a.id))
        .filter(|a| !other_year_of_target(&inv.apps, a, o.to.as_deref()))
        .collect();
    for want in &o.apps {
        if !inv.apps.iter().any(|a| &a.id == want) {
            return Err(Failure::new("not-installed", EX_FAIL, format!("{} is not installed in this prefix.", name_of(want))).with("prefix_changed", false).into());
        }
    }
    let mut outcomes: Vec<Outcome> = Vec::new();
    let mut jobs: Vec<Job> = Vec::new();
    let mut left: Vec<Value> = Vec::new();
    let runtime = crate::updates::prefix_runtime(prefix);
    for a in &wanted {
        em.set_app(Some(&a.id));
        match plan_job(&ledger, &vl.list, a, o.to.as_deref(), runtime.as_deref()) {
            Ok(Planned { job: Some(mut j), skipped }) => match resolve_job(&ledger, &mut j) {
                // The user went back from this build: only naming the app (or `--to`) brings it back.
                Ok(()) if leaves_out(&o, &st, a, &j.target.product_version) => {
                    em.note(&left_out(&a.id, &a.name, &j.target.product_version));
                    left.push(json!({"app": a.id, "from": j.from, "to": j.target.product_version}));
                }
                Ok(()) => {
                    if let Some(why) = skipped {
                        em.note(&format!("{why} Taking {} instead.", crate::version::label(&j.target.product_version)));
                    }
                    jobs.push(j)
                }
                Err(e) => push(em, &mut outcomes, fail_outcome(&a.id, a.version.clone(), None, &e)),
            },
            Ok(Planned { job: None, skipped }) => {
                if !o.all || o.to.is_some() {
                    push(em, &mut outcomes, Outcome {
                        app: a.id.clone(),
                        ok: true,
                        from: a.version.clone(),
                        to: a.version.clone(),
                        state: "up_to_date".into(),
                        message: skipped.map_or_else(|| format!("{} is up to date.", a.name), |why| format!("{why} {} stays as it is.", a.name)),
                        exit: 0,
                        extra: Default::default(),
                    });
                }
            }
            Err(e) => {
                if is_whole_job(wanted.len(), o.all) {
                    em.set_app(None);
                    return Err(e);
                }
                push(em, &mut outcomes, fail_outcome(&a.id, a.version.clone(), None, &e));
            }
        }
    }
    em.set_app(None);

    if o.dry_run {
        let planned: Vec<Value> = jobs
            .iter()
            .map(|j| {
                json!({"app": j.app.id, "from": j.from, "to": j.target.product_version, "verified": true, // legacy
                       "managed_by": j.app.managed_by, "adopt": j.adopt.as_ref().map(|a| a.product_version.clone()),
                       "download_bytes": j.download_bytes, "extract_bytes": j.extract_bytes,
                       "packages": j.plan.as_ref().map(|p| p.packages.iter().map(|x| format!("{} {}", x.name, x.version)).collect::<Vec<_>>()),
                       "dependencies": j.deps.iter().map(|(d, _)| format!("{} {}", d.sap, d.product_version)).collect::<Vec<_>>(),
                       "modules": j.plan.as_ref().map(|p| p.modules.clone())})
            })
            .collect();
        em.result(&json!({"ok": true, "dry_run": true, "prefix": prefix_s, "plan": planned, "went_back": left,
                          "apps": outcomes.iter().map(|x| x.json()).collect::<Vec<_>>()}));
        return Ok(());
    }

    // What the rollback copy of a job holds: the app, Adobe's records, and what its shared parts own.
    let copy_scope = |j: &Job| {
        let rel = j.app.install_dir.strip_prefix(prefix).map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
        let dep_recs: Vec<&crate::hdpimdb::Product> = j
            .deps
            .iter()
            .filter_map(|(d, _)| inv.db.as_ref().and_then(|db| db.product(&d.sap, &d.base_version)))
            .collect();
        crate::snapshot::scope(prefix, &rel, j.app.record(inv.db.as_ref()), &dep_recs)
    };
    // An app whose copy cannot be kept is refused before its download, not after it.
    if !o.no_snapshot {
        jobs.retain(|j| match crate::snapshot::check_place(prefix, &copy_scope(j)) {
            Ok(()) => true,
            Err(e) => {
                push(em, &mut outcomes, fail_outcome(&j.app.id, j.from.clone(), Some(j.target.product_version.clone()), &e));
                false
            }
        });
    }

    // Disk: the download in the cache's filesystem and the unpacked size in the prefix's (they can
    // differ: checking only the prefix's missed a full home holding ~/.cache), before anything is
    // fetched.
    if !jobs.is_empty() {
        let download: u64 = jobs.iter().map(|j| j.download_bytes.saturating_sub(j.bytes_on_disk())).sum();
        let unpacked: u64 = jobs.iter().map(|j| j.extract_bytes).sum();
        crate::download::require_space(prefix, crate::download::cache_root().as_deref(), download, unpacked, "the update")?;
    }

    st.in_progress = Some(state::InProgress {
        pid: std::process::id(),
        command: "update".into(),
        apps: jobs.iter().map(|j| j.app.id.clone()).collect(),
        started_at: crate::clock::now(),
        stage: "download".into(),
        log: state::log_path(prefix).display().to_string(),
        prefix_held: Some(false),
        label: None,
    });
    let _ = state::write_state(prefix, &st);

    // Download everything first: a network failure leaves the prefix untouched.
    let mut ready: Vec<Job> = Vec::new();
    for mut j in jobs {
        em.set_app(Some(&j.app.id));
        em.progress("download", 0, &format!("{} {} ({:.2} GB)", j.app.name, crate::version::label(&j.target.product_version), j.download_bytes as f64 / 1e9));
        match download_job(em, &ledger, &mut j) {
            Ok(()) => ready.push(j),
            Err(e) => push(em, &mut outcomes, fail_outcome(&j.app.id, j.from.clone(), Some(j.target.product_version.clone()), &e)),
        }
    }
    em.set_app(None);

    // Now the prefix: wait for its apps to close, then hold it until the end.
    if !ready.is_empty() {
        let names: Vec<String> = ready.iter().map(|j| format!("{} {}", j.app.name, crate::version::label(&j.target.product_version))).collect();
        let msg = format!("{} {} downloaded.", crate::busy::name_list(&names), if names.len() == 1 { "is" } else { "are" });
        set_progress(prefix, &mut st, "waiting");
        crate::hdpim::wait_for_prefix(em, lock.as_mut().expect("not a dry run"), prefix, "update", &msg)?;
        if let Some(p) = st.in_progress.as_mut() {
            p.prefix_held = Some(true);
        }
    }
    let cfg = if ready.is_empty() {
        None
    } else {
        Some(crate::hdpim::discover(&crate::download::repo_tools_dir()?, crate::download::accc_packages_dir(em)?, Some(prefix))?)
    };
    let mut changed_any = false;
    // An app whose earlier version could not be put back: updating another one now would change the
    // record they share, and that copy could never be put back.
    let mut unsettled: Option<String> = None;
    for j in &ready {
        let cfg = cfg.as_ref().expect("discovered");
        em.set_app(Some(&j.app.id));
        if let Some(first) = &unsettled {
            let e = Failure::new(
                "rollback-pending",
                EX_FAIL,
                format!("{} was not updated, because the earlier version of {first} has to be put back first. Run the update again.", j.app.name),
            );
            push(em, &mut outcomes, fail_outcome(&j.app.id, j.from.clone(), Some(j.target.product_version.clone()), &e.into()));
            continue;
        }
        set_progress(prefix, &mut st, "snapshot");
        if let Err(e) = quiesce(em, prefix) {
            push(em, &mut outcomes, fail_outcome(&j.app.id, j.from.clone(), Some(j.target.product_version.clone()), &e));
            continue;
        }
        let snap = if o.no_snapshot {
            None
        } else {
            em.progress("snapshot", 10, "keeping a copy of the current version for rollback");
            match crate::snapshot::create(prefix, &j.app.id, &j.app.sap, j.from.as_deref(), Some(&j.target.product_version), copy_scope(j)) {
                Ok(s) => {
                    em.progress("snapshot", 100, &format!("snapshot {} ({})", s.1.id, s.1.mode));
                    Some(s)
                }
                Err(e) => {
                    push(em, &mut outcomes, fail_outcome(&j.app.id, j.from.clone(), Some(j.target.product_version.clone()), &e));
                    continue;
                }
            }
        };
        set_progress(prefix, &mut st, "apply");
        // Test hook for the rollback path: fail right after the snapshot, before Adobe's
        // installer changes anything else, or after it finished.
        let hook = std::env::var("MUDHUT_TEST_FAIL_AT").unwrap_or_default();
        em.set_stage(Some("apply"));
        let applied = if hook == "apply" { Err(anyhow::anyhow!("test hook: failing the update at apply")) } else { apply_job(em, cfg, prefix, j) };
        em.set_stage(None);
        let applied = applied.and_then(|x| if hook == "verify" { Err(anyhow::anyhow!("test hook: failing the update after Adobe's installer finished")) } else { Ok(x) });
        match applied {
            Ok(exe) => {
                changed_any = true;
                st.forget_went_back(&j.app.sap, &j.target.product_version);
                let mut extra = serde_json::Map::new();
                extra.insert("verified".into(), json!(true)); // legacy
                extra.insert("exe".into(), json!(exe.display().to_string()));
                if let Some((d, m)) = &snap {
                    let mut m = m.clone();
                    let _ = crate::snapshot::commit(prefix, d, &mut m);
                    extra.insert("snapshot".into(), json!(m.id));
                    let _ = crate::snapshot::prune(prefix, Some(&j.app.id), 1, Some(&m.id));
                }
                if j.adopt_needed {
                    extra.insert("adopted".into(), json!(j.adopt.as_ref().map(|a| a.product_version.clone()).unwrap_or_else(|| "installed over the copy".into())));
                }
                let oc = Outcome { app: j.app.id.clone(), ok: true, from: j.from.clone(), to: Some(j.target.product_version.clone()), state: "updated".into(), message: String::new(), exit: 0, extra };
                em.event(&oc.json(), &format!("{} updated to {}", j.app.name, crate::version::label(&j.target.product_version)));
                outcomes.push(oc);
            }
            Err(e) => {
                let reason = format!("{e:#}");
                let mut oc = Outcome {
                    app: j.app.id.clone(),
                    ok: false,
                    from: j.from.clone(),
                    to: Some(j.target.product_version.clone()),
                    state: "incomplete".into(),
                    message: String::new(),
                    exit: EX_ROLLBACK_FAILED,
                    extra: Default::default(),
                };
                if let Some(code) = crate::failure::find(&e).map(|f| f.code) {
                    oc.extra.insert("code".into(), json!(code));
                }
                match snap {
                    Some((d, mut m)) => match auto_rollback(em, prefix, &d, &mut m, Duration::from_secs(180)) {
                        Ok(_) => {
                            oc.state = "rolled_back".into();
                            oc.exit = EX_ROLLED_BACK;
                            oc.message = format!("The update didn't finish, so the previous version ({}) was put back. {reason}", j.from.as_deref().map(crate::version::label).unwrap_or_default());
                        }
                        Err(re) => {
                            unsettled = Some(j.app.name.clone());
                            let what = if m.state == "pre-update" { "the previous version could not be put back yet" } else { "putting the previous version back failed too" };
                            oc.message = format!("The update didn't finish, and {what} ({re:#}). The copy is kept in {}; running the update again puts it back first. {reason}", d.display());
                        }
                    },
                    None => {
                        oc.exit = EX_FAIL;
                        oc.message = format!("The update didn't finish, and no rollback copy was kept (turned off). {} may not open until the update is run again. {reason}", j.app.name);
                    }
                }
                oc.extra.insert("log".into(), json!(state::log_path(prefix).display().to_string()));
                em.event(&oc.json(), &oc.message);
                outcomes.push(oc);
            }
        }
        em.set_app(None);
    }

    let mut provisioned = Value::Null;
    if changed_any {
        set_progress(prefix, &mut st, "provision");
        em.progress("provision", 50, "neutron prefix provision");
        provisioned = json!(crate::install::provision_quiet(prefix, cfg.as_ref().map(|c| c.wine.as_path())).is_ok());
    }
    if !o.keep_download {
        let mut in_use = crate::cacheuse::InUse::default();
        for j in ready {
            in_use.absorb(j.in_use);
        }
        in_use.remove(em, &o.sources);
    }

    // State: nothing in progress; the last outcome; history.
    st.in_progress = None;
    for oc in outcomes.iter().filter(|x| x.state != "up_to_date") {
        let lu = state::LastUpdate {
            ok: oc.ok,
            app: oc.app.clone(),
            state: if oc.ok { "updated".into() } else { oc.state.clone() },
            message: oc.message.clone(),
            at: crate::clock::now(),
            from: oc.from.clone(),
            to: oc.to.clone(),
            log: Some(state::log_path(prefix).display().to_string()),
        };
        st.history.push(lu.clone());
        st.last_update = Some(lu);
    }
    let _ = state::write_state(prefix, &st);

    let ok = outcomes.iter().all(|x| x.ok) && provisioned != json!(false);
    let attempted: Vec<&Outcome> = outcomes.iter().filter(|x| x.state != "up_to_date").collect();
    let exit = if ok {
        0
    } else if attempted.len() == 1 && provisioned != json!(false) {
        attempted[0].exit.max(1)
    } else {
        EX_FAIL
    };
    if !em.is_json() {
        for x in &outcomes {
            outln!(
                "{:<14} {}",
                x.app,
                if x.ok && x.state == "updated" {
                    format!("updated {} -> {}", x.from.clone().unwrap_or_default(), x.to.clone().unwrap_or_default())
                } else {
                    x.message.clone()
                }
            );
        }
    }
    // A Premiere Pro from before installs brought the English speech-to-text pack: say how to add it.
    let ids: Vec<String> = wanted.iter().filter(|_| ok).map(|a| a.id.clone()).collect();
    let no_pack = crate::inventory::inventory(&prefix_s)
        .map(|i| crate::speechpacks::without_pack(prefix, &of_this_run(i.apps, &wanted), &ids))
        .unwrap_or_default();
    if !em.is_json() {
        for m in no_pack.iter().filter_map(|h| h["message"].as_str()) {
            outln!("{m}");
        }
    }
    em.result(&json!({
        "ok": ok,
        "prefix": prefix_s,
        "without_speech_pack": no_pack,
        "apps": outcomes.iter().map(|x| { let mut v = x.json(); v.as_object_mut().map(|m| m.remove("event")); v }).collect::<Vec<_>>(),
        // Left out of `--all`: the user went back from that build.
        "went_back": left,
        "provisioned": provisioned,
        "exit": exit,
    }));
    if exit != 0 {
        // The terminal event is the result above; exit with its code without a second event.
        std::process::exit(exit as i32);
    }
    Ok(())
}

/// The installs this run was about: `update premiere --to 27.0.1.7` says nothing about the 2026 one beside it.
fn of_this_run(now: Vec<InstalledApp>, wanted: &[&InstalledApp]) -> Vec<InstalledApp> {
    now.into_iter().filter(|a| wanted.iter().any(|w| w.id == a.id && w.dir == a.dir)).collect()
}

/// Record an app's outcome and announce it at once as its `app_result` event.
fn push(em: &Emitter, outcomes: &mut Vec<Outcome>, oc: Outcome) {
    em.event(&oc.json(), &oc.message);
    outcomes.push(oc);
}

/// `--all` does not bring back a build the user went back from; naming the app or `--to` does.
fn leaves_out(o: &UpdateOpts, st: &state::State, a: &InstalledApp, build: &str) -> bool {
    o.all && o.to.is_none() && !o.apps.contains(&a.id) && st.went_back_from(&a.sap, build)
}

fn left_out(id: &str, name: &str, build: &str) -> String {
    format!("You went back from {name} {}, so it was left out. `mudhut update {id}` installs it.", crate::version::label(build))
}

fn fail_outcome(app: &str, from: Option<String>, to: Option<String>, e: &anyhow::Error) -> Outcome {
    let f = crate::failure::find(e);
    let mut extra = serde_json::Map::new();
    if let Some(f) = f {
        extra.insert("code".into(), json!(f.code));
        for (k, v) in &f.fields {
            if k != "prefix_changed" {
                extra.insert(k.clone(), v.clone());
            }
        }
    }
    Outcome {
        app: app.into(),
        ok: false,
        from,
        to,
        state: "unchanged".into(),
        message: f.map(|f| f.message.clone()).unwrap_or_else(|| format!("{e:#}")),
        exit: f.map(|f| f.exit).unwrap_or(EX_FAIL),
        extra,
    }
}

fn which(cmd: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(cmd)).find(|p| p.is_file())
}

// ------------------------------------------------------------------- rollback / snapshots

pub fn cmd_rollback(em: &Emitter, prefix_s: &str, app: Option<&str>, snapshot: Option<&str>, with_later: bool) -> Result<()> {
    let prefix = Path::new(prefix_s);
    if !prefix.join("drive_c").is_dir() {
        return Err(Failure::new("bad-prefix", crate::failure::EX_BADPREFIX, format!("{} is not a prefix (it has no drive_c folder).", prefix.display())).with("prefix_changed", false).into());
    }
    unsafe { libc::signal(libc::SIGHUP, libc::SIG_IGN) };
    let _lock = state::lock(prefix, "rollback")?;
    let busy = crate::busy::scan(prefix);
    if busy.blocking() {
        return Err(busy_failure(&busy, "Rolling back"));
    }
    crate::snapshot::note_cut_off(prefix);
    let Some((dir, meta)) = crate::snapshot::pick(prefix, app, snapshot) else {
        return Err(Failure::new(
            "no-snapshot",
            EX_FAIL,
            match app {
                Some(a) => format!("There is no earlier version of {} to go back to in this prefix.", name_of(a)),
                None => "There is no update to roll back in this prefix.".into(),
            },
        )
        .with("prefix_changed", false)
        .into());
    };
    // Every step is checked before the first one changes anything.
    let steps = if with_later {
        let steps = crate::snapshot::Copies::read(prefix).plan(&meta).map_err(|no| no.failure())?;
        crate::snapshot::check_copies(prefix, &steps)?;
        steps
    } else {
        crate::snapshot::check_order(prefix, &meta)?;
        crate::snapshot::check_unchanged(prefix, &dir, &meta)?;
        vec![(dir, meta.clone())]
    };
    let log = state::log_path(prefix);
    let _ = em.attach_log(&log);
    let mut st = state::read_state(prefix);
    st.in_progress = Some(state::InProgress {
        pid: std::process::id(),
        command: "rollback".into(),
        // The app the user chose first: it names the job.
        apps: std::iter::once(&meta.app).chain(steps.iter().map(|(_, m)| &m.app).filter(|a| **a != meta.app)).cloned().collect(),
        started_at: crate::clock::now(),
        stage: "rollback".into(),
        log: log.display().to_string(),
        prefix_held: Some(true),
        label: None,
    });
    let _ = state::write_state(prefix, &st);
    let quiet = quiesce(em, prefix);
    if quiet.is_err() {
        st.in_progress = None;
        let _ = state::write_state(prefix, &st);
    }
    quiet?;
    let r = put_back_all(em, prefix, &meta.id, &steps, &mut st, &log.display().to_string());
    em.set_app(Some(&meta.app));
    // Also for the ones that went back before a step failed.
    let mut provisioned = false;
    if !r.back.is_empty() {
        em.progress("provision", 60, "neutron prefix provision");
        provisioned = crate::install::provision_quiet(prefix, stamped_wine(prefix).as_deref()).is_ok();
    }
    // Check the program files are the old ones again.
    let wrong: Vec<String> = r.back.iter().filter_map(|m| other_version(prefix_s, m)).collect();
    st.in_progress = None;
    if r.failed.is_none() {
        if let (false, Some(l)) = (wrong.is_empty(), st.last_update.as_mut()) {
            (l.ok, l.message) = (false, wrong.join(" "));
            if let Some(h) = st.history.last_mut() {
                *h = l.clone();
            }
        }
    }
    let _ = state::write_state(prefix, &st);
    em.set_app(None);
    if let Some((failed, e)) = r.failed {
        // Nothing was moved, and another try would not help.
        if r.back.is_empty() && crate::failure::find(&e).is_some_and(|f| f.code == "snapshot-linked") {
            return Err(e);
        }
        let names = |ms: &mut dyn Iterator<Item = &crate::snapshot::Meta>| ms.map(|m| format!("{} {}", name_of(&m.app), m.from.as_deref().map(crate::version::label).unwrap_or_default())).collect::<Vec<_>>();
        let back = names(&mut r.back.iter());
        let not = names(&mut steps.iter().map(|(_, m)| m).filter(|m| !r.back.iter().any(|b| b.id == m.id)));
        let (dir, m) = &steps[failed];
        let so_far = if back.is_empty() { String::new() } else { format!(" Back already: {}. Not back yet: {}.", back.join(", "), not.join(", ")) };
        return Err(Failure::new(
            "rollback-failed",
            EX_ROLLBACK_FAILED,
            format!("Putting the previous version of {} back failed ({e:#}).{so_far} The copy is kept in {}; run the rollback again to finish it.", name_of(&m.app), dir.display()),
        )
        .with("failed_app", m.app.clone())
        .with("went_back", json!(r.back.iter().map(step_json).collect::<Vec<_>>()))
        .with("not_back", json!(steps.iter().map(|(_, m)| m).filter(|m| !r.back.iter().any(|b| b.id == m.id)).map(step_json).collect::<Vec<_>>()))
        .into());
    }
    if !em.is_json() {
        for m in &r.back {
            outln!("{} put back to {}", m.app, m.from.clone().unwrap_or_default());
        }
        for n in &r.notes {
            outln!("  {n}");
        }
    }
    let ok = wrong.is_empty();
    em.result(&json!({
        "ok": ok, "prefix": prefix_s, "app": meta.app, "snapshot": meta.id,
        "from": meta.to, "to": meta.from, "provisioned": provisioned, "notes": r.notes, "message": wrong.join(" "),
        // Updated after it, so they went back too; `update --all` updates them again.
        "went_along": r.back.iter().filter(|m| m.id != meta.id).map(step_json).collect::<Vec<_>>(),
    }));
    if !ok {
        std::process::exit(EX_FAIL as i32);
    }
    Ok(())
}

/// One app of a rollback with later updates, for `--json` (`from`: the version it leaves).
pub(crate) fn step_json(m: &crate::snapshot::Meta) -> Value {
    json!({"app": m.app, "name": name_of(&m.app), "from": m.to, "to": m.from,
           "from_label": m.to.as_deref().map(crate::version::label), "to_label": m.from.as_deref().map(crate::version::label)})
}

struct PutBack {
    /// In the order they went back.
    back: Vec<crate::snapshot::Meta>,
    notes: Vec<String>,
    /// The step that failed; the ones after it were not touched.
    failed: Option<(usize, anyhow::Error)>,
}

/// Put `steps` back in order, stopping at the first that fails. Each one that is back is recorded at
/// once; only the app of copy `target` is remembered as gone back from (`went_back`): `update --all`
/// brings the others up to date again.
fn put_back_all(em: &Emitter, prefix: &Path, target: &str, steps: &[crate::snapshot::Step], st: &mut state::State, log: &str) -> PutBack {
    let mut out = PutBack { back: vec![], notes: vec![], failed: None };
    for (i, (dir, m)) in steps.iter().enumerate() {
        let mut m = m.clone();
        em.set_app(Some(&m.app));
        em.progress("rollback", (5 + 50 * i / steps.len()) as u8, &format!("putting back {} {}", name_of(&m.app), m.from.clone().unwrap_or_default()));
        match crate::snapshot::restore(prefix, dir, &mut m, When::Later) {
            Ok(notes) => out.notes.extend(notes),
            Err(e) => {
                out.failed = Some((i, e));
                return out;
            }
        }
        if let (true, Some(to)) = (m.id == target, &m.to) {
            st.add_went_back(&m.app, &m.sap, to);
        }
        let lu = state::LastUpdate {
            ok: true,
            app: m.app.clone(),
            state: "rolled_back".into(),
            message: format!("{} was put back to {}.", name_of(&m.app), m.from.clone().unwrap_or_default()),
            at: crate::clock::now(),
            from: m.to.clone(),
            to: m.from.clone(),
            log: Some(log.into()),
        };
        st.history.push(lu.clone());
        st.last_update = Some(lu);
        let _ = state::write_state(prefix, st);
        out.back.push(m);
    }
    out
}

/// A sentence when the program file of an app that went back is not the version it went back to.
fn other_version(prefix_s: &str, m: &crate::snapshot::Meta) -> Option<String> {
    let (cat, from) = (crate::catalog::find(&m.app)?, m.from.as_deref()?);
    // Yearly versions sit side by side; an update never changes the major, so `from`'s major
    // names the install this snapshot belongs to.
    let year_of = |a: &InstalledApp| a.version.as_deref().map(crate::version::major) == Some(crate::version::major(from));
    let mut same: Vec<InstalledApp> = crate::inventory::inventory(prefix_s).ok()?.apps.into_iter().filter(|a| a.id == m.app).collect();
    let at = same.iter().position(year_of).unwrap_or(0);
    let exe = (!same.is_empty()).then(|| same.swap_remove(at)).and_then(|a| a.exe)?;
    let v = crate::pe::file_version_string(&exe)?;
    (crate::version::key(&v).get(..2) != crate::version::key(from).get(..2)).then(|| format!("The rollback finished, but {} reports {v} instead of {from}.", cat.name))
}

pub fn cmd_snapshots(em: &Emitter, prefix_s: &str, prune: bool, keep: usize) -> Result<()> {
    let prefix = Path::new(prefix_s);
    if !prefix.join("drive_c").is_dir() {
        return Err(Failure::new("bad-prefix", crate::failure::EX_BADPREFIX, format!("{} is not a prefix (it has no drive_c folder).", prefix.display())).into());
    }
    let mut removed = Vec::new();
    if prune {
        let _lock = state::lock(prefix, "snapshots")?;
        removed = crate::snapshot::clear_incomplete(prefix);
        removed.extend(crate::snapshot::prune(prefix, None, keep, None));
    }
    let rows: Vec<Value> = crate::snapshot::list(prefix)
        .into_iter()
        .map(|(d, m)| {
            json!({"id": m.id, "app": m.app, "from": m.from, "to": m.to, "created": m.created, "state": m.state,
                   "mode": m.mode, "files": m.entries.iter().map(|e| e.files).sum::<u64>(),
                   "bytes": m.entries.iter().map(|e| e.bytes).sum::<u64>(), "path": d.display().to_string()})
        })
        .collect();
    if !em.is_json() {
        for r in &rows {
            outln!("{}  {} {} -> {}  {}  {:.1} GB ({})", r["id"].as_str().unwrap_or(""), r["app"].as_str().unwrap_or(""),
                r["from"].as_str().unwrap_or("?"), r["to"].as_str().unwrap_or("?"), r["state"].as_str().unwrap_or(""),
                r["bytes"].as_u64().unwrap_or(0) as f64 / 1e9, r["mode"].as_str().unwrap_or(""));
        }
    }
    em.result(&json!({"ok": true, "prefix": prefix_s, "snapshots": rows, "removed": removed}));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn installed(id: &str, year: u16, version: &str) -> InstalledApp {
        InstalledApp {
            id: id.into(), name: id.into(), sap: "PPRO".into(), dir: format!("Adobe {id} {year}"),
            install_dir: "/x".into(), exe: None, year: Some(year), version: Some(version.into()), exact: true,
            codex: None, base: None, build_guid: None, managed_by: Managed::Hdpim, consistent: true,
            sources: Default::default(), packages: Default::default(), modules: vec![], language: None, notes: vec![],
        }
    }

    #[test]
    fn the_result_is_about_the_versions_this_run_took() {
        let (old, new) = (installed("premiere", 2026, "26.5.2.5"), installed("premiere", 2027, "27.0.0.88"));
        let updated = installed("premiere", 2027, "27.0.1.7");
        let left = of_this_run(vec![old.clone(), updated.clone()], &[&new]);
        assert_eq!(left.iter().map(|a| a.version.as_deref().unwrap()).collect::<Vec<_>>(), ["27.0.1.7"]);
        assert_eq!(of_this_run(vec![old.clone(), updated], &[&old, &new]).len(), 2);
    }

    #[test]
    fn a_copy_adobe_does_not_know_does_not_stop_the_other_years() {
        let mut old = installed("premiere", 2025, "25.3.0.84");
        old.managed_by = Managed::AdoptNeeded;
        let list = crate::verified::List::default();
        let e = plan_from(vec![], &list, &old, None, None).err().expect("not matched");
        assert!(format!("{e:#}").contains("The installed premiere 25.3 could not be matched"), "{e:#}");
        assert!(is_whole_job(1, false), "the only one: its error is the answer");
        assert!(!is_whole_job(3, false), "Premiere Pro 2026 and 2027 are updated all the same");
        assert!(!is_whole_job(1, true));
    }

    #[test]
    fn a_pinned_build_updates_only_the_install_of_its_year() {
        let (y25, y26) = (installed("premiere", 2025, "25.6.4.1"), installed("premiere", 2026, "26.3.0.12"));
        let apps = vec![y25.clone(), y26.clone(), installed("aftereffects", 2025, "25.6.0.1")];
        assert!(other_year_of_target(&apps, &y25, Some("26.5.2.3")), "the 2025 install is left alone");
        assert!(!other_year_of_target(&apps, &y26, Some("26.5.2.3")));
        assert!(!other_year_of_target(&apps, &y25, None), "without --to every install updates in its own year");
        // No install of the build's year: nothing is skipped, planning explains the build.
        assert!(!other_year_of_target(&apps, &y25, Some("27.0.0.40")));
        assert!(!other_year_of_target(&apps, &apps[2], Some("26.5.2.3")), "another app's year does not count");
    }

    #[test]
    fn all_leaves_out_the_build_the_user_went_back_from() {
        let mut st = state::State::default();
        st.add_went_back("premiere", "PPRO", "27.0.1.4");
        let a = InstalledApp { sap: "PPRO".into(), ..installed("premiere", 2027, "27.0.0.40") };
        let opts = |all, apps: &[&str], to: Option<&str>| UpdateOpts { all, apps: apps.iter().map(|x| x.to_string()).collect(), to: to.map(Into::into), ..Default::default() };
        assert!(leaves_out(&opts(true, &[], None), &st, &a, "27.0.1.4"));
        assert!(!leaves_out(&opts(true, &[], None), &st, &a, "27.0.2.7"), "a newer build");
        assert!(!leaves_out(&opts(false, &["premiere"], None), &st, &a, "27.0.1.4"), "the app is named");
        assert!(!leaves_out(&opts(true, &[], Some("27.0.1.4")), &st, &a, "27.0.1.4"), "the build is named");
        let other = InstalledApp { sap: "PPRO".into(), ..installed("premiere", 2026, "26.5.1.2") };
        assert!(!leaves_out(&opts(true, &[], None), &st, &other, "26.5.2.5"), "the other yearly version");
    }

    fn temp_prefix(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("mudhut-update-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(p.join("drive_c/Program Files/Adobe/Adobe After Effects 2026")).unwrap();
        p
    }

    #[test]
    fn an_update_that_was_cut_off_is_put_back_only_while_that_is_right() {
        let record = |p: &Path, rows: &[(&str, &str)]| {
            let metas: Vec<[(&str, &str); 2]> = rows.iter().map(|(_, b)| [("BaseVersion", "26.0"), ("BuildVersion", *b)]).collect();
            let rows: Vec<_> = rows.iter().zip(&metas).map(|((sap, b), m)| (*sap, *b, &m[..], &[][..])).collect();
            crate::hdpimdb::tests::make_db(&p.join(crate::hdpimdb::DB_REL), &rows);
        };
        let (old, new) = (("AEFT", "26.3.0.87"), ("AEFT", "26.5.0.89"));
        let rel = "drive_c/Program Files/Adobe/Adobe After Effects 2026";
        for (case, now, result) in [
            // Cut off half-way, nothing since: the earlier version comes back.
            ("half", vec![old], ("rolled-back", "rolled_back", "old exe")),
            // It had finished; only its last note is missing.
            ("finished", vec![new, ("PPRO", "26.5.2.5")], ("committed", "updated", "new exe")),
            // An app was installed since: its record stays.
            ("since", vec![old, ("PPRO", "26.5.2.5")], ("pre-update", "incomplete", "new exe")),
        ] {
            let p = temp_prefix(case);
            let exe = p.join(rel).join("Support Files/AfterFX.exe");
            std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
            std::fs::write(&exe, b"old exe").unwrap();
            record(&p, &[old]);
            crate::snapshot::create(&p, "aftereffects", "AEFT", Some(old.1), Some(new.1), crate::snapshot::scope(&p, rel, None, &[])).unwrap();
            std::fs::write(&exe, b"new exe").unwrap();
            record(&p, &now);
            let st = state::State { in_progress: Some(state::InProgress { command: "update".into(), ..Default::default() }), ..Default::default() };
            state::write_state(&p, &st).unwrap();
            let mut lock = state::job_lock(&p, "install").unwrap();
            let em = Emitter::new(true);
            assert_eq!(finish_cut_off(&em, &p, &mut lock).unwrap(), case == "half", "{case}");
            finish_cut_off(&em, &p, &mut lock).unwrap(); // the next job finds it settled
            let st = state::read_state(&p);
            let last = st.last_update.unwrap();
            assert_eq!((crate::snapshot::list(&p)[0].1.state.as_str(), last.state.as_str()), (result.0, result.1), "{case}");
            assert_eq!(std::fs::read(&exe).unwrap(), result.2.as_bytes(), "{case}");
            assert!(st.in_progress.is_none() && st.history.len() == 1, "{case}");
            if case == "since" {
                assert!(last.message.contains("Premiere Pro 26.5.2 was installed since"), "{}", last.message);
                let db = crate::hdpimdb::Db::read(&p).unwrap().unwrap();
                assert!(db.product("PPRO", "26.0").is_some());
                // The next update of the app that finishes makes that copy useless.
                std::thread::sleep(Duration::from_millis(1100));
                let (d, mut m) = crate::snapshot::create(&p, "aftereffects", "AEFT", Some(old.1), Some(new.1), vec![]).unwrap();
                crate::snapshot::commit(&p, &d, &mut m).unwrap();
                assert_eq!(crate::snapshot::prune(&p, Some("aftereffects"), 1, Some(&m.id)).len(), 1);
            }
            drop(lock);
            let _ = std::fs::remove_dir_all(&p);
        }
    }

    /// "Update all" updated Premiere Pro, After Effects and Photoshop; Premiere Pro goes back.
    #[test]
    fn going_back_takes_the_later_updates_along_and_a_failure_midway_can_be_finished() {
        use crate::snapshot::{commit, create, prune, root, scope, stored, Copies};
        let p = temp_prefix("with-later");
        let caps = p.join(crate::hdpimdb::DB_REL);
        let apps = [("premiere", "PPRO", "Premiere Pro", "27.0.0.40", "27.0.1.4"), ("aftereffects", "AEFT", "After Effects", "27.0.0.10", "27.0.1.2"), ("photoshop", "PHSP", "Photoshop", "28.0.0.20", "28.0.1.9")];
        let rel = |name: &str| format!("drive_c/Program Files/Adobe/Adobe {name} 2027");
        let exe = |name: &str| p.join(rel(name)).join("app.exe");
        let read = |name: &str| std::fs::read_to_string(exe(name)).unwrap();
        let record = |builds: &[&str]| {
            let base = |b: &str| format!("{}.0", crate::version::major(b));
            let bases: Vec<String> = builds.iter().map(|b| base(b)).collect();
            let metas: Vec<[(&str, &str); 2]> = builds.iter().zip(&bases).map(|(b, v)| [("BaseVersion", v.as_str()), ("BuildVersion", *b)]).collect();
            let rows: Vec<_> = builds.iter().zip(&metas).zip(&apps).map(|((b, m), a)| (a.1, *b, &m[..], &[][..])).collect();
            let _ = std::fs::remove_file(&caps);
            crate::hdpimdb::tests::make_db(&caps, &rows);
        };
        let builds = || -> Vec<String> { crate::hdpimdb::Db::read(&p).unwrap().unwrap().products.iter().map(|x| x.build().unwrap().to_string()).collect::<std::collections::BTreeSet<_>>().into_iter().collect() };
        let mut now: Vec<&str> = apps.iter().map(|a| a.3).collect();
        record(&now);
        for a in &apps {
            std::fs::create_dir_all(p.join(rel(a.2))).unwrap();
            std::fs::write(exe(a.2), a.3).unwrap();
        }
        let mut update = |i: usize, now: &mut Vec<&'static str>| {
            std::thread::sleep(Duration::from_millis(1100));
            let a = apps[i];
            let (d, mut m) = create(&p, a.0, a.1, Some(a.3), Some(a.4), scope(&p, &rel(a.2), None, &[])).unwrap();
            std::fs::write(exe(a.2), a.4).unwrap();
            now[i] = a.4;
            record(now);
            commit(&p, &d, &mut m).unwrap();
            prune(&p, Some(a.0), 1, Some(&m.id));
            m
        };
        let pr = update(0, &mut now);
        let ae = update(1, &mut now);
        update(2, &mut now);
        let plan = |a: usize| Copies::read(&p).way_back(apps[a].0, apps[a].1, apps[a].4).unwrap().unwrap();
        let ids = |s: &[crate::snapshot::Step]| s.iter().map(|(_, m)| m.app.clone()).collect::<Vec<_>>();
        assert_eq!((ids(&plan(0)), ids(&plan(2))), (vec!["photoshop".into(), "aftereffects".into(), "premiere".into()], vec!["photoshop".to_string()]));

        // After Effects fails half-way: Adobe's record is back, its folder cannot be moved.
        let em = Emitter::new(true);
        let mut st = state::State::default();
        let held = root(&p).join(&ae.id).join("files").join(stored("drive_c/Program Files/Adobe"));
        let mode = |m| std::fs::set_permissions(&held, std::os::unix::fs::PermissionsExt::from_mode(m)).unwrap();
        mode(0o555);
        let r = put_back_all(&em, &p, &pr.id, &plan(0), &mut st, "log");
        assert_eq!((r.back.iter().map(|m| m.app.as_str()).collect::<Vec<_>>(), r.failed.as_ref().map(|f| f.0)), (vec!["photoshop"], Some(1)));
        assert_eq!((read("Photoshop"), read("Premiere Pro")), ("28.0.0.20".into(), "27.0.1.4".into()));
        assert!(st.went_back.is_empty() && st.last_update.as_ref().unwrap().app == "photoshop");

        // The second run goes on from there.
        mode(0o755);
        assert_eq!(ids(&plan(0)), ["aftereffects", "premiere"]);
        crate::snapshot::check_copies(&p, &plan(0)).unwrap();
        let r = put_back_all(&em, &p, &pr.id, &plan(0), &mut st, "log");
        assert!(r.failed.is_none(), "{:?}", r.failed);
        for a in &apps {
            assert_eq!(read(a.2), a.3);
        }
        assert_eq!(builds(), ["27.0.0.10", "27.0.0.40", "28.0.0.20"]);
        assert_eq!(st.went_back.iter().map(|w| w.sap.as_str()).collect::<Vec<_>>(), ["PPRO"], "only the app the user chose");
        assert!(Copies::read(&p).way_back("premiere", "PPRO", "27.0.0.40").is_none());

        // "Update all" brings the other two up again, leaves Premiere Pro, and each can go back again.
        assert!(st.went_back_from("PPRO", "27.0.1.4") && !st.went_back_from("AEFT", "27.0.1.2") && !st.went_back_from("PHSP", "28.0.1.9"));
        now = apps.iter().map(|a| a.3).collect();
        update(1, &mut now);
        update(2, &mut now);
        assert_eq!((builds(), read("Premiere Pro")), (vec!["27.0.0.40".into(), "27.0.1.2".into(), "28.0.1.9".into()], "27.0.0.40".into()));
        assert_eq!((ids(&plan(1)), ids(&plan(2))), (vec!["photoshop".into(), "aftereffects".into()], vec!["photoshop".to_string()]));
        // And Premiere Pro later: its new copy is the last one.
        update(0, &mut now);
        assert_eq!((ids(&plan(0)), ids(&plan(1)).len()), (vec!["premiere".to_string()], 3));
        assert_eq!(crate::snapshot::list(&p).len(), 3, "one copy per app");
        let _ = std::fs::remove_dir_all(&p);
    }

    #[test]
    fn a_build_that_needs_a_newer_runtime_is_refused_before_its_download() {
        let list: crate::verified::List = serde_json::from_str(include_str!("../ledger/verified.json")).unwrap();
        let (old, new) = ("9.6.202609231659", "10.0.202610291525");
        let app = InstalledApp { sap: "LRCC".into(), name: "Lightroom".into(), base: Some("1.0".into()), ..installed("lightroomcc", 2026, old) };
        let cand = |v: &str| Candidate {
            sap: "LRCC".into(), feed_version: crate::version::label(v), product_version: v.into(), base_version: Some("1.0".into()),
            build_guid: v.into(), platform: "win64".into(),
        };
        let plan = |runtime| plan_from(vec![cand(new), cand(old)], &list, &app, None, runtime);
        let e = plan(Some("11.10-187")).err().expect("refused");
        let f = crate::failure::find(&e).unwrap();
        assert_eq!((f.code, f.exit), ("needs-runtime", 4));
        assert!(f.message.contains("neutron update") && f.message.contains("11.10-206"), "{}", f.message);
        for enough in ["11.10-206", "11.10-238"] {
            assert_eq!(plan(Some(enough)).unwrap().job.unwrap().target.product_version, new);
        }
    }

    #[test]
    fn an_update_takes_the_newest_build_that_is_not_blocked() {
        let app = InstalledApp { sap: "PHSP".into(), name: "Photoshop".into(), base: Some("27.0".into()), ..installed("photoshop", 2026, "27.11.0.26") };
        let cand = |v: &str, base: &str| Candidate {
            sap: "PHSP".into(), feed_version: crate::version::label(v), product_version: v.into(), base_version: Some(base.into()),
            build_guid: v.into(), platform: "win64".into(),
        };
        let cands = || vec![cand("28.0.0.20", "28.0"), cand("27.11.2.48", "27.0"), cand("27.11.1.21", "27.0"), cand("27.11.0.26", "27.0")];
        let list = |phsp: &str| -> crate::verified::List { serde_json::from_str(&format!(r#"{{"schema":1,"serial":9,"apps":{{"PHSP":{phsp}}}}}"#)).unwrap() };
        let to = |p: &Planned| p.job.as_ref().map(|j| j.target.product_version.clone());

        // Only 27.11.1 was ever tested: the newest one is taken all the same, without a question.
        let tested = list(r#"{"27.0":{"verified":[{"build":"27.11.1.21"}]}}"#);
        let p = plan_from(cands(), &tested, &app, None, None).unwrap();
        assert_eq!((to(&p).as_deref(), p.skipped), (Some("27.11.2.48"), None));
        let p = plan_from(cands(), &tested, &app, Some("27.11.1.21"), None).unwrap();
        assert_eq!(to(&p).as_deref(), Some("27.11.1.21"), "--to picks another one");

        let blocked = list(r#"{"27.0":{"blocked":[{"build":"27.11.2.48","reason":"It crashes at start."}]}}"#);
        let p = plan_from(cands(), &blocked, &app, None, None).unwrap();
        assert_eq!((to(&p).as_deref(), p.skipped.as_deref()), (Some("27.11.1.21"), Some("Photoshop 27.11.2 has a known problem on Neutron: It crashes at start.")));
        for name in ["27.11.2.48", "27.11.2"] {
            let e = plan_from(cands(), &blocked, &app, Some(name), None).err().expect("refused");
            let f = crate::failure::find(&e).unwrap();
            assert_eq!((f.code, f.message.as_str()), ("blocked-build", "Photoshop 27.11.2 has a known problem on Neutron: It crashes at start."));
        }
        // The only newer one is blocked: the app stays, and the reason is told.
        let on = InstalledApp { version: Some("27.11.1.21".into()), ..app.clone() };
        let p = plan_from(cands(), &blocked, &on, None, None).unwrap();
        assert!(p.job.is_none() && p.skipped.is_some());
    }

    #[test]
    fn a_leftover_installer_leaves_the_copy_usable() {
        use std::os::unix::process::CommandExt;
        let p = temp_prefix("leftover");
        let (dir, mut meta) = crate::snapshot::create(&p, "aftereffects", "AEFT", Some("26.3.0.87"), Some("26.5.0.89"), vec![]).unwrap();
        let mut left = std::process::Command::new("sleep").arg0("C:\\x\\Cinema 4D Installer.exe").arg("30").env("WINEPREFIX", &p).spawn().unwrap();
        let r = auto_rollback(&Emitter::new(true), &p, &dir, &mut meta, Duration::from_millis(600));
        let _ = left.kill();
        let _ = left.wait();
        let e = format!("{:#}", r.unwrap_err());
        assert!(e.contains("Cinema 4D Installer.exe") && !e.contains("Nothing was changed"), "{e}");
        assert_eq!(meta.state, "pre-update", "nothing was put back, so nothing failed");
        assert!(crate::snapshot::pick(&p, Some("aftereffects"), None).is_some());
        let _ = std::fs::remove_dir_all(&p);
    }

    #[test]
    fn a_leftover_installer_that_ends_is_waited_for() {
        use std::os::unix::process::CommandExt;
        let p = temp_prefix("leftover-ends");
        let mut left = std::process::Command::new("sleep").arg0("C:\\x\\vc_redist.exe").arg("1").env("WINEPREFIX", &p).spawn().unwrap();
        let at = std::time::Instant::now();
        // Reaped as soon as it ends, as its own parent would do.
        let reaper = std::thread::spawn(move || left.wait());
        while !crate::busy::scan(&p).blocking() && at.elapsed() < Duration::from_millis(900) {
            std::thread::sleep(Duration::from_millis(10));
        }
        wait_for_leftovers(&p, Duration::from_secs(60));
        assert!(!crate::busy::scan(&p).any, "it was waited for");
        assert!(at.elapsed() < Duration::from_secs(30), "and no longer than it took");
        let _ = reaper.join();
        let _ = std::fs::remove_dir_all(&p);
    }
}
