// SPDX-License-Identifier: Apache-2.0
//! `--method download`: fetch an app's packages straight from Adobe.
//!
//! The resolve half (feed -> buildGuid -> manifest -> [`DownloadPlan`]) lives in
//! [`crate::feed`]. This module is the fetch half: download each planned package
//! from the CDN into a destination tree (preserving Adobe's `Path` layout so
//! HDPIM finds them), streaming to disk while verifying integrity.
//!
//! **Verification.** Adobe's `packageHashKey` is NOT the hash of the downloaded
//! bytes (it's identical across the TYPE1/TYPE2 algorithms — a decrypted-content
//! identity). The real download-integrity check is the package's **ValidationURL**
//! (`?algorithm=TYPE2`): a per-`segmentSize` (2 MiB) list of SHA-256 segment
//! hashes. We verify each segment as it streams. Idempotent: a file already
//! present at the expected size is trusted and skipped.

use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use md5::Md5;
use sha2::digest::DynDigest;
use sha2::{Digest, Sha256};

use crate::feed::DownloadPlan;
use crate::ledger::Ledger;
use crate::output::{Bytes, Emitter};

/// `install --method download`: install a genuine app into `prefix` via the HDPIM
/// offline engine (decrypt, no Set-up.exe/WAM/CC-desktop). Without `source`, downloads
/// the product and its dependency components (resolved from the product feed) into the
/// download cache; with `source`, installs the build whose packages are staged there and
/// downloads only what is missing, into the cache: the source is the user's own and is never
/// written to. Then writes the product's DriverInfo, runs the engine and provisions.
#[allow(clippy::too_many_arguments)]
pub fn install(
    em: &Emitter,
    app: Option<&str>,
    source: Option<&Path>,
    prefix: &Path,
    dry_run: bool,
    minimal: bool,
    keep_download: bool,
    opts: &crate::feed::PlanOpts,
) -> Result<()> {
    let app_id = app.context("`--method download` needs an app id (e.g. `photoshop`)")?;
    let cat = crate::catalog::find(app_id)
        .with_context(|| format!("unknown app '{app_id}' (see `mudhut apps`)"))?;

    if let Some(s) = source.filter(|s| !s.is_dir()) {
        bail!("--source is not a directory: {}", s.display());
    }
    // The folder holding the <SAP>/ dirs, or one above it: what `--method offline` takes.
    let source = source.map(|s| crate::offline::products_dir(s).unwrap_or_else(|| s.to_path_buf()));
    let source = source.as_deref();
    let _held = source.and_then(crate::cacheuse::hold_source);

    // Resolve the product + its downloadable dependencies (lightweight: no payloads).
    let ledger = Ledger::load(em)?;
    let staged = source.and_then(|s| staged_build(em, s, &cat, opts.major, &crate::verified::load(false).list));
    let (build, manifest, raw_manifest) = match staged {
        Some(b) => b,
        None => {
            let build = crate::feed::resolve_build_version(em, &ledger, app_id, opts.major)?;
            let (manifest, raw) = crate::feed::fetch_manifest(em, &ledger, &build)?;
            (build, manifest, raw)
        }
    };
    let (lang, why) = crate::lang::choose(opts.language.as_deref(), crate::lang::desktop_language().as_deref(),
                                          &crate::lang::available(&manifest))?;
    em.note(&format!("install language: {why}"));
    let mut plan = crate::feed::plan_with(&build, &manifest, &lang, opts);
    // As an update does (a prefix that is not there yet gets the runtime in use).
    let runtime = crate::updates::prefix_runtime(prefix);
    if let Some(why) = crate::updates::needs_runtime(&crate::verified::load(false).list, &plan.sap, &plan.base_version, &plan.product_version, runtime.as_deref()) {
        let name = cat.name.trim_end_matches(" (experimental)");
        return Err(crate::failure::Failure::new("needs-runtime", crate::failure::EX_DEP, format!("{name} {}: {why} Nothing was changed.", crate::version::label(&plan.product_version)))
            .with("prefix_changed", false)
            .into());
    }
    // Installing over a recorded copy of the same version (a newer build of it): keep the modules
    // Adobe's record lists, as an update does. A prefix whose After Effects has Cinema 4D keeps it;
    // only `mudhut remove cinema-4d` takes it out.
    let recorded = recorded_modules(prefix, &plan.sap, &plan.base_version);
    if recorded.iter().any(|m| plan.skipped_modules.contains(m)) {
        let mut o = opts.clone();
        o.keep_modules.extend(recorded.clone());
        plan = crate::feed::plan_with(&build, &manifest, &lang, &o);
    }
    // The speech-to-text packs that come with the app, unless they are in the plan already.
    let mut extra = crate::speechpacks::Extra::new(&cat, prefix, &build, &manifest, &plan, opts)?;
    extra.keep_download = keep_download;
    let left_out: Vec<String> = plan.skipped_modules.iter().filter(|m| !extra.has(m)).cloned().collect();
    if !left_out.is_empty() {
        em.note(&format!("left out: {}", skipped_names(&manifest, &left_out)));
    }
    let dep_builds = crate::feed::resolve_dependencies(em, &ledger, &plan.dependencies, minimal)?;

    // The DriverInfo's dependency list must match what's actually staged: keep only
    // the deps we resolved + will download (drops the deferred/unresolvable ones).
    let staged: std::collections::HashSet<String> =
        dep_builds.iter().map(|b| b.sap.clone()).collect();
    plan.dependencies.retain(|d| staged.contains(&d.sap));

    // Staging: a cache dir. What a caller-supplied `--source` already has is used from there.
    let cache = cache_root().context("no HOME/XDG_CACHE_HOME for the download cache")?;
    let products = products_in(&cache, &plan);
    if let Some(s) = source {
        add_package_sources(&[s.to_path_buf()]);
    }

    em.note(&format!(
        "install {} {} ({}) + {} dep(s) -> {}",
        cat.name,
        plan.product_version,
        plan.sap,
        plan.dependencies.len(),
        source.unwrap_or(&products).display()
    ));

    // Already installed: re-running a finished install downloaded gigabytes and then failed in
    // Adobe's installer (HDPIM 130, "already installed").
    if already_installed(prefix, &plan) {
        if extra.asked_for_more() {
            return Err(crate::failure::Failure::new("already-installed", crate::failure::EX_FAIL, format!(
                "{} {} is already installed. Add its speech-to-text packs with `{}`. Nothing was changed.",
                cat.name, plan.product_version, extra.command()))
                .with("prefix_changed", false)
                .with("command", extra.command())
                .into());
        }
        em.note(&format!("{} {} is already installed in {}", cat.name, plan.product_version, prefix.display()));
        let mut result = serde_json::json!({
            "ok": true, "already_installed": true, "method": "download", "app": cat.id,
            "product_version": plan.product_version, "prefix": prefix.display().to_string(),
            "versions": offers_here(prefix, &plan.sap, &build.offers),
        });
        // The app went in and the provision after it did not finish: that part is done now.
        if !dry_run && prefix.join(crate::install::PROVISION_INCOMPLETE).exists() {
            let why = finish_provision(em, Path::new("neutron"), prefix)?;
            report_provision(em, &mut result, cat.name, why);
            if source.is_none() && !keep_download && products.exists() {
                let mut in_use = crate::cacheuse::InUse::default();
                in_use.hold(em, &products)?;
                in_use.remove(em, &[]);
            }
        }
        // Installed before without a pack: nothing is downloaded by itself, only said.
        if crate::speechpacks::none_here(prefix, cat.id, &plan.base_version, &recorded) {
            extra.leave_out("not-installed-with-app", "it was not installed with the app");
            extra.report(em, &mut result, false);
        }
        if em.is_json() {
            em.result(&result);
        }
        return Ok(());
    }

    if dry_run {
        let _ = check_space_with(prefix, Some(&products), &plan, &mut extra);
        let dep_saps: Vec<&str> = plan.dependencies.iter().map(|d| d.sap.as_str()).collect();
        em.note(&format!(
            "(dry run) would download {} package(s) ({:.2} GiB{}) + deps [{}], then HDPIM-install {} into {}",
            plan.packages.len() + extra.packages(),
            (plan.total_bytes + extra.bytes()) as f64 / (1u64 << 30) as f64,
            extra.with_names(),
            dep_saps.join(", "),
            cat.name,
            prefix.display()
        ));
        if em.is_json() {
            let mut result = serde_json::json!({
                "ok": true, "dry_run": true, "method": "download", "app": cat.id,
                "product_version": plan.product_version, "base_version": plan.base_version,
                "label": crate::version::label(&plan.product_version), "versions": offers_here(prefix, &plan.sap, &build.offers),
                // Legacy, for a Collider up to 0.1.26: "tested, and there is no newer one" is what makes
                // it install this build without a question.
                "verified": true, "newest": null, "newest_label": null,
                "packages": plan.packages.len() + extra.packages(), "download_bytes": plan.total_bytes + extra.bytes(),
                "modules": extra.with_modules(&plan.modules), "skipped_modules": left_out, "dependencies": dep_saps,
                "prefix": prefix.display().to_string(),
            });
            extra.report(em, &mut result, true);
            em.result(&result);
        } else {
            extra.report(em, &mut serde_json::json!({}), true);
        }
        return Ok(());
    }

    // One Mud Hut job per prefix. The download only writes the cache, so the prefix itself is
    // taken (and its apps must be closed) only once it is done: the apps stay usable meanwhile.
    let mut lock = crate::state::job_lock(prefix, "install")?;
    em.event(&serde_json::json!({"event": "prefix_lock", "held": false}), "");
    crate::update::finish_cut_off(em, prefix, &mut lock)?;
    lock.release_prefix();
    // Say what is running, as an update does: `neutron launch` names the job from this record while
    // the prefix is held ("being installed", not "being updated"), and Collider shows it after a restart.
    let mut st = crate::state::read_state(prefix);
    st.in_progress = Some(crate::state::InProgress {
        pid: std::process::id(),
        command: "install".into(),
        apps: vec![cat.id.to_string()],
        started_at: crate::clock::now(),
        stage: "download".into(),
        log: String::new(),
        prefix_held: Some(false),
        label: Some(cat.name.trim_end_matches(" (experimental)").to_string()),
    });
    let _ = crate::state::write_state(prefix, &st);
    let _clear = ClearInProgress(prefix);
    let in_source = source.is_some_and(|s| product_in(s, &plan, &raw_manifest));
    check_space_with(prefix, (!in_source).then_some(products.as_path()), &plan, &mut extra)?;

    let mut in_use = crate::cacheuse::InUse::default();
    let roots = stage(em, &ledger, &plan, &raw_manifest, &dep_builds, &cache, source, &mut in_use, &mut extra)?;

    // Write the DriverInfo beside the packages (EsdDirectory is relative to it), or for a
    // `--source` into a scratch dir with absolute paths (as offline.rs does for a read-only one).
    let xml_dir = match source {
        Some(_) => std::env::temp_dir().join(format!("mudhut-driver-{}", std::process::id())),
        None => products.clone(),
    };
    fs::create_dir_all(&xml_dir).with_context(|| format!("creating {}", xml_dir.display()))?;
    let driver_xml = crate::driver::write_driver_xml_roots(&plan, &xml_dir, &roots, &crate::driver::Request::default())?;

    let ready = format!("{} {} is downloaded.", cat.name.trim_end_matches(" (experimental)"), crate::version::label(&plan.product_version));
    crate::hdpim::wait_for_prefix(em, &mut lock, prefix, "install", &ready)?;
    let mut st = crate::state::read_state(prefix);
    if let Some(p) = st.in_progress.as_mut() {
        p.stage = "install".into();
        p.prefix_held = Some(true);
    }
    let _ = crate::state::write_state(prefix, &st);

    // Shared HDPIM tail (same engine `offline` uses).
    let installed = hdpim_install_and_provision(em, &cat, &plan, &driver_xml, &xml_dir, prefix, "download", opts.remove_previous.as_deref(), &mut extra);
    if source.is_some() {
        let _ = fs::remove_dir_all(&xml_dir);
    }
    installed?;

    // The downloaded packages are tens of GB and are never read again once installed.
    // Only OUR cache is removed, and only when no other job uses it: never a caller-supplied
    // --source, also when that is a kept download inside the cache.
    if !keep_download {
        in_use.remove(em, source.map(Path::to_path_buf).as_slice());
    }
    Ok(())
}

/// Clears this process's install record from state.json when the install ends, however it ends.
pub(crate) struct ClearInProgress<'a>(pub(crate) &'a Path);

impl Drop for ClearInProgress<'_> {
    fn drop(&mut self) {
        let mut st = crate::state::read_state(self.0);
        if st.in_progress.as_ref().is_some_and(|p| p.pid == std::process::id() && p.command == "install") {
            st.in_progress = None;
            let _ = crate::state::write_state(self.0, &st);
        }
    }
}

/// Whether `products` holds exactly this build of the plan's product, complete.
fn product_in(products: &Path, plan: &DownloadPlan, raw_manifest: &str) -> bool {
    fs::read_to_string(products.join(&plan.sap).join("Application.json")).is_ok_and(|raw| raw == raw_manifest)
        && missing_payloads(plan, products).is_empty()
}

/// The build of `cat` whose manifest is staged in a `--source` folder: that is the one to install.
/// None, with the reason in a note, when it cannot be: Adobe's feed then names the build, as
/// without a source.
///
/// 🚨 The build used to come from the feed always, and a source holding another one was "completed"
/// in place: a kept Photoshop 27.8 package was overwritten with 27.11's.
fn staged_build(
    em: &Emitter,
    source: &Path,
    cat: &crate::catalog::App,
    major: Option<u64>,
    list: &crate::verified::List,
) -> Option<(crate::feed::Build, crate::feed::Manifest, String)> {
    let file = source.join(cat.sap).join("Application.json");
    if !file.is_file() {
        return None;
    }
    let name = cat.name.trim_end_matches(" (experimental)");
    let read = || -> Result<_> {
        let raw = fs::read_to_string(&file)?;
        let (manifest, build) = crate::offline::read_manifest(source, cat.sap, cat.id)?;
        Ok((build, manifest, raw))
    };
    let (build, manifest, raw) = match read() {
        Ok(x) => x,
        Err(e) => {
            em.note(&format!("not using the {name} in --source: {e:#}"));
            return None;
        }
    };
    let base = crate::feed::plan(&build, &manifest, "en_US").base_version;
    let why = if major.is_some_and(|m| m != crate::version::major(&build.product_version)) {
        Some("another version was asked for (--version)".to_string())
    } else {
        list.blocked(&build.sap, &base, &build.product_version).map(|b| format!("it has a known problem on Neutron: {}", b.why()))
    };
    if let Some(why) = why {
        em.note(&format!("not using the {name} {} in --source: {why}", build.product_version));
        return None;
    }
    Some((build, manifest, raw))
}

/// Whether the shared component `sap` is staged in `source`, complete by its own manifest and of the
/// base version the app names. It need not be the newest build Adobe has.
fn dependency_in(source: &Path, sap: &str, base: &str, language: &str) -> bool {
    let Ok((manifest, build)) = crate::offline::read_manifest(source, sap, &sap.to_lowercase()) else { return false };
    let plan = crate::feed::plan(&build, &manifest, language);
    !plan.packages.is_empty()
        && (base.is_empty() || crate::version::eq(&plan.base_version, base))
        && missing_payloads(&plan, source).is_empty()
}

/// Make every component of `plan` present on disk and return where each one is (SAP -> the
/// directory holding `<SAP>/`).
///
/// Without a `--source` everything goes to the app's folder in the download cache (`cache`). With
/// one, a component that is complete there is used from there, and any other is put together in its
/// own cache folder (fetch_packages copies the packages the source does have, once checked). The
/// source is only ever read. `in_use` keeps the cache folders from being deleted by another job.
///
/// 🚨 `install --source` used to resolve the dependencies from the feed, name them all in the
/// DriverInfo, and download none of them; a source made by `mudhut download` has no dependency
/// folders, so HDPIM was told about components that were not there (lab, 2026-10-16).
#[allow(clippy::too_many_arguments)]
fn stage(
    em: &Emitter,
    ledger: &Ledger,
    plan: &DownloadPlan,
    raw_manifest: &str,
    dep_builds: &[crate::feed::Build],
    cache: &Path,
    source: Option<&Path>,
    in_use: &mut crate::cacheuse::InUse,
    extra: &mut crate::speechpacks::Extra,
) -> Result<BTreeMap<String, PathBuf>> {
    let mut roots = BTreeMap::new();
    let mut fetch = |p: &DownloadPlan, raw: &str, more: u64| -> Result<PathBuf> {
        let dir = products_in(cache, if source.is_some() { p } else { plan });
        if source.is_some() {
            em.note(&format!("{} is not complete in --source; downloading what is missing into {}", p.sap, dir.display()));
        }
        let _writing = in_use.begin(em, &dir)?;
        fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        write_application_json(&dir, &p.sap, raw)?;
        fetch_packages_of(em, ledger, p, &dir, 0, p.total_bytes + more)?;
        Ok(dir)
    };

    // The product itself.
    let (root, done) = match source.filter(|s| product_in(s, plan, raw_manifest)) {
        Some(s) => (s.to_path_buf(), 0),
        None => (fetch(plan, raw_manifest, extra.bytes())?, plan.total_bytes),
    };
    roots.insert(plan.sap.clone(), root);
    // Its speech-to-text packs, in the same count. Without them the install goes on.
    extra.fetch(em, ledger, raw_manifest, done);

    // Each dependency component.
    for db in dep_builds {
        let base = plan.dependencies.iter().find(|d| d.sap == db.sap).map(|d| d.base_version.as_str()).unwrap_or("");
        let root = match source.filter(|s| dependency_in(s, &db.sap, base, &plan.language)) {
            Some(s) => s.to_path_buf(),
            None => {
                let (manifest, raw) = crate::feed::fetch_manifest(em, ledger, db)?;
                fetch(&crate::feed::plan(db, &manifest, &plan.language), &raw, 0)?
            }
        };
        roots.insert(db.sap.clone(), root);
    }
    Ok(roots)
}

/// How much of the plan's download is in `products` already, from an earlier try: the packages
/// fetch_packages skips, and the `.part` files it resumes (or starts over, which frees them).
pub(crate) fn bytes_on_disk(plan: &DownloadPlan, products: &Path) -> u64 {
    plan.packages
        .iter()
        .map(|p| {
            let file = products.join(&p.sap).join(p.path.rsplit('/').next().unwrap_or(p.path.as_str()));
            let len = |f: &Path| fs::metadata(f).map(|m| m.len()).unwrap_or(0);
            if len(&file) == p.bytes { p.bytes } else { len(&file.with_extension("part")).min(p.bytes) }
        })
        .sum()
}

/// The planned payload files NOT present (at their expected size) under `<products>/<SAP>/`.
pub(crate) fn missing_payloads(plan: &DownloadPlan, products: &Path) -> Vec<String> {
    plan.packages
        .iter()
        .filter_map(|p| {
            let file = p.path.rsplit('/').next().unwrap_or(p.path.as_str());
            let path = products.join(&p.sap).join(file);
            match fs::metadata(&path) {
                Ok(m) if m.len() == p.bytes || p.bytes == 0 => None,
                _ => Some(format!("{}/{}", p.sap, file)),
            }
        })
        .collect()
}

/// The shared install tail for the HDPIM-engine methods (`download` + `offline`):
/// discover + run the decrypt-install engine, seed the app's UI fonts, provision
/// the prefix, install the menu launcher, and emit the terminal `result` event.
///
/// The speech-to-text packs (`extra`) go in as a step of their own once Adobe's record has the app: one
/// request with both would lose the app when only a pack is damaged.
#[allow(clippy::too_many_arguments)]
pub(crate) fn hdpim_install_and_provision(
    em: &Emitter,
    cat: &crate::catalog::App,
    plan: &DownloadPlan,
    driver_xml: &Path,
    products: &Path,
    prefix: &Path,
    method: &str,
    remove_previous: Option<&str>,
    extra: &mut crate::speechpacks::Extra,
) -> Result<()> {
    let cfg = crate::hdpim::discover(&repo_tools_dir()?, accc_packages_dir(em)?, Some(prefix))?;
    let expect = crate::hdpim::Expect {
        sap: plan.sap.clone(),
        base: plan.base_version.clone(),
        build: Some(plan.product_version.clone()),
        without_module: None,
        with_modules: plan.modules.iter().filter(|m| m.contains("-esl_lp_")).cloned().collect(),
    };
    let exe = crate::hdpim::install(em, &cfg, prefix, cat, &expect, driver_xml, products, false)?;
    let removed = remove_previous.map(|want| remove_previous_major(em, &cfg, prefix, cat, plan, want)).unwrap_or_default();
    extra.install(em, &cfg);
    if crate::hdpim::installed_exe_for(prefix, cat, &plan.sap, &plan.base_version).is_none() {
        bail!("{} was installed, but it is gone after its speech-to-text pack was added. Install it again with --no-speech-pack.", cat.name);
    }
    // Seed the app's shipped UI fonts (Adobe Clean) into windows/Fonts BEFORE the
    // provision below registers them. HDPIM leaves these only under the app's
    // Resources/ui-fonts; without this the provisioned Segoe UI->Adobe Clean font
    // replacement resolves to an unregistered family -> blank menu bar.
    seed_ui_fonts(em, &exe, prefix);
    em.progress("provision", 100, "neutron prefix provision");
    // Launchers, icons and MIME defaults are provision's (see install.rs for why Mud Hut no
    // longer writes its own `mudhut-<app>.desktop` after this call).
    let why = crate::install::provision(prefix)?;
    // The note BEFORE the terminal result: the result must be the last line of the stream.
    em.note(&format!("installed: {}", exe.display()));
    let mut result = serde_json::json!({
        "ok": true,
        "method": method,
        "app": cat.id,
        "version": plan.product_version,
        "prefix": prefix.display().to_string(),
        "exe": exe.display().to_string(),
        "removed_previous": removed,
    });
    extra.report(em, &mut result, false);
    report_provision(em, &mut result, cat.name, why);
    if em.is_json() {
        em.result(&result);
    }
    Ok(())
}

/// Provision a prefix whose last provision did not finish, with the app already in it: the prefix's
/// locks, nothing open in it, then the same step an install ends with.
fn finish_provision(em: &Emitter, neutron: &Path, prefix: &Path) -> Result<Option<String>> {
    let mut lock = crate::state::lock(prefix, "install")?;
    crate::hdpim::refuse_if_busy(prefix)?;
    crate::update::finish_cut_off(em, prefix, &mut lock)?;
    em.progress("provision", 100, "neutron prefix provision");
    crate::install::provision_with(neutron, prefix)
}

/// Put the outcome of the provision after an install into its result. A prefix that is not ready does
/// not undo the install: the app is recorded and its packages are no longer needed, so the result
/// stays `ok:true`, with the CLI's reason as `message` and exit code 1. Collider shows both.
fn report_provision(em: &Emitter, result: &mut serde_json::Value, app: &str, why: Option<String>) {
    result["provisioned"] = why.is_none().into();
    if let Some(why) = why {
        let message = crate::install::installed_but(&[app], &why);
        em.note(&message);
        result["message"] = message.into();
        crate::failure::exit_after_result(crate::failure::EX_FAIL);
    }
}

/// The older version `--remove-previous` is about: exactly the one `want` names (its year "2026",
/// major "26", build "26.5.2.5" or codex "26.5.2"), or with "" the newest one older than the new
/// major, which is the one Collider's question names. More than one only when `want` is ambiguous.
fn previous_versions<'a>(apps: &'a [crate::inventory::InstalledApp], id: &str, new_major: u64, want: &str) -> Vec<&'a crate::inventory::InstalledApp> {
    let older = apps
        .iter()
        .filter(|a| a.id == id)
        .filter_map(|a| a.version.as_deref().filter(|v| crate::version::major(v) < new_major).map(|v| (a, v)));
    let want = want.trim();
    if want.is_empty() {
        return older.max_by(|x, y| crate::version::cmp(x.1, y.1)).map(|(a, _)| a).into_iter().collect();
    }
    older
        .filter(|(a, v)| {
            a.year.is_some_and(|y| y.to_string() == want)
                || crate::version::eq(v, want)
                || a.codex.as_deref().is_some_and(|c| crate::version::eq(c, want))
                || want.parse::<u64>().is_ok_and(|m| m == crate::version::major(v))
        })
        .map(|(a, _)| a)
        .collect()
}

/// After a new major is installed: remove the previous version of the same app through HDPIM's own
/// uninstall (`hdpimUnInstallProduct`, `DeleteUserPreferences=false`), the way Creative Cloud's
/// "Remove previous version" does. Only the one version `want` is about (`previous_versions`): this
/// used to remove every older one, so a 2025 kept for old projects went with the 2026 the user was
/// asked about. Only versions Adobe's record lists can be removed this way; a copied older version
/// without a record is left in place and named in the result.
fn remove_previous_major(
    em: &Emitter,
    cfg: &crate::hdpim::Config,
    prefix: &Path,
    cat: &crate::catalog::App,
    plan: &DownloadPlan,
    want: &str,
) -> Vec<serde_json::Value> {
    let name = cat.name.trim_end_matches(" (experimental)");
    let new_major = crate::version::major(&plan.product_version);
    let kept = |version: Option<&str>, message: String| {
        em.note(&format!("could not remove the previous {name}: {message}"));
        vec![serde_json::json!({"version": version, "removed": false, "message": message})]
    };
    let inv = match crate::inventory::inventory(&prefix.display().to_string()) {
        Ok(i) => i,
        Err(e) => return kept(None, format!("the installed versions could not be read ({e:#}). Nothing was removed.")),
    };
    let old = match previous_versions(&inv.apps, cat.id, new_major, want)[..] {
        [one] => one,
        [] if want.trim().is_empty() => return vec![],
        [] => return kept(Some(want), format!("{name} {want} is not installed here as an older version. Nothing was removed.")),
        _ => return kept(Some(want), format!("more than one installed version matches {want}. Nothing was removed.")),
    };
    // A copy without Adobe's record (copied from Windows) cannot be removed by Adobe's
    // uninstaller; Mud Hut does not delete folders it cannot account for.
    let Some(product) = old.record(inv.db.as_ref()) else {
        return vec![serde_json::json!({"version": old.version, "removed": false, "dir": old.dir,
            "message": "This older version was copied without Adobe's records, so Adobe's uninstaller cannot remove it. It was left in place."})];
    };
    let codex = &product.codex;
    em.progress("remove-previous", 50, &format!("removing {name} {codex} (your settings stay)"));
    match uninstall_product(em, cfg, prefix, cat, &plan.name, product) {
        Ok(()) => vec![serde_json::json!({"version": old.version, "removed": true})],
        Err(e) => {
            em.note(&format!("could not remove {name} {codex}: {e:#}"));
            vec![serde_json::json!({"version": old.version, "removed": false, "message": format!("{e:#}")})]
        }
    }
}

/// Remove one installed product (a row of Adobe's record, hdpim.db) with Adobe's own uninstaller:
/// `hdpimUnInstallProduct` with `DeleteUserPreferences=false`, as Creative Cloud's "Remove" does by
/// default, so the user's settings, presets and plug-ins stay. `name` is the product's name as
/// Adobe spells it ("Photoshop", "Media Encoder"). Ok once HDPIM's record no longer lists the
/// (SAP, base) row (run_hdpim checks that). `mudhut remove` and `install --remove-previous`.
pub(crate) fn uninstall_product(
    em: &Emitter,
    cfg: &crate::hdpim::Config,
    prefix: &Path,
    cat: &crate::catalog::App,
    name: &str,
    old: &crate::hdpimdb::Product,
) -> Result<()> {
    let (codex, base) = (old.codex.clone(), old.base().unwrap_or_default().to_string());
    let platform = old.meta.get("Platform").cloned().unwrap_or_else(|| "win64".into());
    let dir = std::env::temp_dir().join(format!("mudhut-uninstall-{}-{}", std::process::id(), codex));
    let xml = crate::driver::write_uninstall_xml(&dir, name, &old.sap, &codex, &base, &platform)?;
    let expect = crate::hdpim::Expect { sap: old.sap.clone(), base, build: None, without_module: None, with_modules: vec![] };
    let r = crate::hdpim::run_hdpim(em, cfg, prefix, crate::hdpim::Op::Uninstall, &xml, &dir, &expect, cat);
    let _ = fs::remove_dir_all(&dir);
    if r.is_ok() {
        crate::snapshot::retire(prefix, old);
        // Half of a pack, or one copied in by hand: Adobe's uninstaller does not know it.
        crate::speechpacks::remove_leftovers(prefix, &old.sap, old.base().unwrap_or_default());
    }
    r.map(|_| ())
}

/// The modules Adobe's record lists for (sap, base) in `prefix`; empty without a record.
fn recorded_modules(prefix: &Path, sap: &str, base: &str) -> Vec<String> {
    match crate::hdpimdb::Db::read(prefix) {
        Ok(Some(db)) => db.product(sap, base).map(|p| p.modules()).unwrap_or_default(),
        _ => vec![],
    }
}

/// "Cinema 4D by Maxon (ask with --cinema-4d), 15 speech-to-text language pack(s) (...)" for the note.
fn skipped_names(manifest: &crate::feed::Manifest, ids: &[String]) -> String {
    let mods = manifest.module_list();
    let speech = mods.iter().filter(|m| ids.contains(&m.id) && m.is_speech_pack()).count();
    let mut parts: Vec<String> = mods
        .iter()
        .filter(|m| ids.contains(&m.id) && !m.is_speech_pack())
        .map(|m| {
            let name = if m.display_name.is_empty() { m.id.clone() } else { m.display_name.clone() };
            if m.id == crate::feed::CINEMA_4D_MODULE { format!("{name} (ask with --cinema-4d)") } else { name }
        })
        .collect();
    if speech > 0 {
        parts.push(format!("{speech} speech-to-text language pack(s) (one of them: --speech-pack <code>, or later `mudhut speech-packs add <code>`; all: --speech-packs)"));
    }
    parts.join(", ")
}

/// Stage `<products>/<SAP>/Application.json` (the raw manifest) — HDPIM's ESD layout.
pub(crate) fn write_application_json(products: &Path, sap: &str, raw: &str) -> Result<()> {
    let dir = products.join(sap);
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let p = dir.join("Application.json");
    // Another job's installer may be reading the same file: do not empty it to write it again.
    if fs::read(&p).is_ok_and(|old| old == raw.as_bytes()) {
        return Ok(());
    }
    fs::write(&p, raw).with_context(|| format!("writing {}", p.display()))?;
    Ok(())
}

/// Default download-cache products dir: `~/.cache/mudhut/<SAP>-<ver>-<plat>/products`.
/// Adobe's own record (`hdpim.db`) has exactly this build of the app, and its program is on disk.
fn already_installed(prefix: &Path, plan: &DownloadPlan) -> bool {
    let Ok(Some(db)) = crate::hdpimdb::Db::read(prefix) else { return false };
    db.product(&plan.sap, &plan.base_version).is_some_and(|p| is_build_here(prefix, p, &plan.product_version))
}

fn is_build_here(prefix: &Path, p: &crate::hdpimdb::Product, build: &str) -> bool {
    p.build().is_some_and(|b| crate::version::eq(b, build))
        && p.app_launch().and_then(|w| crate::hdpimdb::win_to_prefix(prefix, &w)).is_some_and(|f| f.is_file())
}

/// The versions Adobe offers, each with `installed`: exactly this build is in the prefix, finished. While
/// the setup after an install is still to be done, none counts: installing again finishes that.
fn offers_here(prefix: &Path, sap: &str, offers: &[crate::feed::Offer]) -> serde_json::Value {
    let db = if prefix.join(crate::install::PROVISION_INCOMPLETE).exists() { None } else { crate::hdpimdb::Db::read(prefix).ok().flatten() };
    let here = |build: &str| db.as_ref().is_some_and(|db| db.products_for(sap).into_iter().any(|p| is_build_here(prefix, p, build)));
    offers
        .iter()
        .map(|o| {
            let mut v = serde_json::json!(o);
            v["installed"] = here(&o.build).into();
            v
        })
        .collect()
}

/// The nearest existing directory at or above `p` (the download cache may not exist yet).
fn existing(p: &Path) -> PathBuf {
    let mut cur = p.to_path_buf();
    while !cur.exists() {
        match cur.parent() {
            Some(up) => cur = up.to_path_buf(),
            None => break,
        }
    }
    cur
}

/// Free space for an install, before anything is fetched (see `require_space`). What an earlier
/// try left in the cache already takes its space: counting it again refused a retry that fits.
fn check_space(prefix: &Path, cache: Option<&Path>, plan: &DownloadPlan) -> Result<()> {
    check_space_for(prefix, cache, plan, None)
}

/// `check_space` with the speech-to-text packs. When only they do not fit, they are left out: a full
/// disk must not cost anybody the app.
pub(crate) fn check_space_with(prefix: &Path, cache: Option<&Path>, plan: &DownloadPlan, extra: &mut crate::speechpacks::Extra) -> Result<()> {
    let Err(e) = check_space_for(prefix, cache, plan, Some(extra)) else { return Ok(()) };
    if extra.is_empty() || check_space(prefix, cache, plan).is_err() {
        return Err(e);
    }
    extra.leave_out("disk-full", "there is not enough free disk space for it");
    Ok(())
}

fn check_space_for(prefix: &Path, cache: Option<&Path>, plan: &DownloadPlan, extra: Option<&crate::speechpacks::Extra>) -> Result<()> {
    let (packs, packs_unpacked, packs_dir) = extra.map(|x| x.space()).unwrap_or_default();
    let unpacked: u64 = plan.packages.iter().map(|x| if x.extract_bytes > 0 { x.extract_bytes } else { x.bytes * 2 }).sum();
    // Without a `cache` the caller's --source has the app's packages.
    let download = cache.map(|c| plan.total_bytes.saturating_sub(bytes_on_disk(plan, c))).unwrap_or(0);
    require_space(prefix, cache.or(packs_dir.as_deref()), download + packs, unpacked + packs_unpacked, &format!("installing {}", plan.name))
}

/// The packages land in the download cache (`cache`; None when a caller-supplied `--source` has
/// them all) and the unpacked app in the prefix, which can be two filesystems. Each must
/// hold its share plus a 2 GB margin (the shared components, a few hundred MB, are not sized until
/// staging), or one sum when they share a filesystem. `what` names the job in the message.
pub(crate) fn require_space(prefix: &Path, cache: Option<&Path>, download: u64, unpacked: u64, what: &str) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    const MARGIN: u64 = 2 << 30;
    let at_prefix = existing(prefix);
    let mut needs: Vec<(PathBuf, u64)> = vec![(at_prefix.clone(), unpacked + MARGIN)];
    if let Some(c) = cache {
        let at_cache = existing(c);
        let dev = |p: &Path| fs::metadata(p).map(|m| m.dev()).ok();
        if dev(&at_cache).is_some() && dev(&at_cache) == dev(&at_prefix) {
            needs[0].1 += download;
        } else {
            needs.push((at_cache, download + MARGIN));
        }
    }
    for (path, need) in needs {
        if let Some(free) = crate::snapshot::free_bytes(&path) {
            if free < need {
                return Err(crate::failure::Failure::new(
                    "disk-space",
                    crate::failure::EX_DISK,
                    format!(
                        "Not enough free disk space: {what} needs about {:.1} GB on {}, and {:.1} GB is free. Nothing was changed.",
                        need as f64 / 1e9, path.display(), free as f64 / 1e9
                    ),
                )
                .with("prefix_changed", false)
                .into());
            }
        }
    }
    Ok(())
}

/// For tests that point `$XDG_CACHE_HOME` elsewhere: one at a time.
#[cfg(test)]
pub(crate) fn cache_env_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Where Mud Hut keeps downloads (`$XDG_CACHE_HOME/mudhut`).
pub(crate) fn cache_root() -> Option<PathBuf> {
    xdg_dir("XDG_CACHE_HOME", ".cache").ok().map(|b| b.join("mudhut"))
}

pub(crate) fn cache_products_dir(plan: &DownloadPlan) -> Result<PathBuf> {
    Ok(products_in(&cache_root().context("no HOME/XDG_CACHE_HOME for the download cache")?, plan))
}

/// The plan's products dir under the cache folder `root`.
fn products_in(root: &Path, plan: &DownloadPlan) -> PathBuf {
    root.join(format!("{}-{}-{}", plan.sap, plan.product_version, plan.platform)).join("products")
}

/// Let fetch_packages reuse the packages in these products dirs (`find_reusable`).
pub(crate) fn add_package_sources(dirs: &[PathBuf]) {
    let mut v: Vec<PathBuf> = std::env::var_os("MUDHUT_PACKAGE_SOURCES").map(|x| std::env::split_paths(&x).collect()).unwrap_or_default();
    v.extend(dirs.iter().cloned());
    if let Ok(j) = std::env::join_paths(v) {
        std::env::set_var("MUDHUT_PACKAGE_SOURCES", j);
    }
}

/// Seed the just-installed app's shipped UI fonts (e.g. Adobe Clean, under
/// `<install dir>/Resources/ui-fonts`) into the prefix's `windows/Fonts`, so the
/// subsequent `neutron prefix provision` registers them (neutron's
/// `register_prefix_fonts` only sees what is already in `windows/Fonts`). HDPIM
/// installs these fonts only under the app's Resources dir; leaving them there
/// makes the provisioned Segoe UI->Adobe Clean replacement resolve to an
/// unregistered family -> blank menu bar. Best-effort: a copy failure never fails
/// the install.
pub(crate) fn seed_ui_fonts(em: &Emitter, exe: &Path, prefix: &Path) {
    let Some(src) = exe.parent().map(|d| d.join("Resources").join("ui-fonts")) else {
        return;
    };
    if !src.is_dir() {
        return;
    }
    let dst = prefix.join("drive_c").join("windows").join("Fonts");
    if let Err(e) = fs::create_dir_all(&dst) {
        em.note(&format!("ui-fonts: could not create windows/Fonts: {e}"));
        return;
    }
    let mut n = 0u32;
    if let Ok(rd) = fs::read_dir(&src) {
        for ent in rd.flatten() {
            let p = ent.path();
            let is_font = p
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| matches!(e.to_ascii_lowercase().as_str(), "otf" | "ttf" | "ttc"))
                .unwrap_or(false);
            if !is_font {
                continue;
            }
            let target = dst.join(ent.file_name());
            // Copy when absent OR different: an update can ship a newer Adobe Clean, and the
            // old "only when absent" rule kept the first one forever.
            let same = match (fs::metadata(&p), fs::metadata(&target)) {
                (Ok(a), Ok(b)) => a.len() == b.len(),
                _ => false,
            };
            if !same && fs::copy(&p, &target).is_ok() {
                n += 1;
            }
        }
    }
    if n > 0 {
        em.note(&format!("seeded {n} UI font(s) into windows/Fonts (Adobe Clean)"));
    }
}

/// Where the shipped `hdpim_host.exe`, `extract_accc_runtime.py` and `register_accc_pim.py` live.
/// `$MUDHUT_TOOLS`, else `<exe dir>/tools` (shipped layout), else the cargo
/// dev-tree `<repo>/tools` (binary at `<repo>/target/{debug,release}/mudhut`),
/// else `./tools`. The dev-tree probe is what lets Collider — which runs the
/// symlinked debug binary from its own CWD — find the tools.
pub(crate) fn repo_tools_dir() -> Result<PathBuf> {
    if let Ok(t) = std::env::var("MUDHUT_TOOLS") {
        return Ok(PathBuf::from(t));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            // Shipped: tools next to the binary.
            let shipped = dir.join("tools");
            if shipped.is_dir() {
                return Ok(shipped);
            }
            // Cargo dev-tree: target/{debug,release}/mudhut -> <repo>/tools.
            let dev = dir.join("../../tools");
            if dev.join("hdpim_host.exe").is_file() {
                return Ok(dev.canonicalize().unwrap_or(dev));
            }
        }
    }
    embedded_tools_dir()
}

/// The runtime tools, compiled into the binary so a release is one file (what
/// `neutron setup` downloads). Written out on first use; rewritten when they differ from the
/// copy this binary carries.
const EMBEDDED_TOOLS: &[(&str, &[u8])] = &[
    ("hdpim_host.exe", include_bytes!("../tools/hdpim_host.exe")),
    ("extract_accc_runtime.py", include_bytes!("../tools/extract_accc_runtime.py")),
    ("register_accc_pim.py", include_bytes!("../tools/register_accc_pim.py")),
];

fn embedded_tools_dir() -> Result<PathBuf> {
    let dir = xdg_dir("XDG_DATA_HOME", ".local/share")?.join("neutron/mudhut-tools");
    fs::create_dir_all(&dir)?;
    for (name, bytes) in EMBEDDED_TOOLS {
        let p = dir.join(name);
        if fs::read(&p).ok().as_deref() != Some(*bytes) {
            fs::write(&p, bytes)?;
        }
    }
    Ok(dir)
}

/// Adobe's public Creative Cloud package (ACCCx) that seeds HDBox/HDPIM into a prefix. Without
/// it NO install can run. Adopted only after a clean-room test, like the runtime. Adobe's own
/// download page links these zips; Neutron never redistributes it.
///
/// Which one: the signed builds list names it (`accc`), so a newer package, once
/// tested, reaches every Mud Hut without a Mud Hut release (his call, 2026-10-25). The pin
/// compiled in here is used when no list names a usable one. 6.11.0.478.6: clean-room tested
/// 2026-10-24 (fresh install, a 6.5 prefix repaired to it, an update); 6.5.0.348 before.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AcccPin {
    pub version: String,
    pub url: String,
    pub md5: String,
}

fn builtin_accc() -> AcccPin {
    AcccPin {
        version: "6.11.0.478.6".into(),
        url: "https://ccmdls.adobe.com/AdobeProducts/StandaloneBuilds/ACCC/ESD/6.11.0/478.6/win64/ACCCx6_11_0_478_6.zip".into(),
        md5: "c51197e328b5c2ec4f17bafb495f9c6f".into(),
    }
}

/// Why the list's package cannot be used (it then falls back to the compiled-in one), or None.
/// The version becomes a folder name, and the address must be Adobe's own over https.
fn unusable(a: &crate::verified::Accc) -> Option<&'static str> {
    if a.version.is_empty() || !a.version.chars().all(|c| c.is_ascii_digit() || c == '.') || a.version.starts_with('.') {
        Some("its version is not a version number")
    } else if !crate::ledger::adobe_https(&a.url) {
        Some("its address is not Adobe's over https")
    } else if a.md5.len() != 32 || !a.md5.chars().all(|c| c.is_ascii_hexdigit()) {
        Some("its checksum is not an md5")
    } else {
        None
    }
}

/// The package to install with: the signed list's when it names a usable one, else the one
/// compiled in, and a note when the list's was turned down.
fn pin_from(listed: Option<&crate::verified::Accc>) -> (AcccPin, Option<String>) {
    match listed {
        Some(a) => match unusable(a) {
            None => (AcccPin { version: a.version.clone(), url: a.url.clone(), md5: a.md5.to_ascii_lowercase() }, None),
            Some(why) => {
                let b = builtin_accc();
                let note = format!("the verified list names Creative Cloud package {}, but {why}; using {}", a.version, b.version);
                (b, Some(note))
            }
        },
        None => (builtin_accc(), None),
    }
}

/// `offline`: read only the cached or bundled list (doctor), never the network.
pub(crate) fn accc_pin(offline: bool) -> (AcccPin, Option<String>) {
    pin_from(crate::verified::load(offline).list.accc.as_ref())
}

pub(crate) fn xdg_dir(var: &str, fallback: &str) -> Result<PathBuf> {
    xdg_from(std::env::var_os(var), std::env::var_os("HOME"), fallback).with_context(|| format!("no HOME/{var}"))
}

/// `value` when it is an absolute path, else `home/fallback`. The XDG Base Directory spec: unset OR
/// EMPTY means the default, and a relative value is invalid and ignored. An empty XDG_DATA_HOME used
/// to be taken as-is, so `mudhut accc` unpacked Adobe's package into the current directory (found in
/// the 11.10-138 fresh-HOME test, 2026-10-19).
pub(crate) fn xdg_from(value: Option<std::ffi::OsString>, home: Option<std::ffi::OsString>, fallback: &str) -> Option<PathBuf> {
    value
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| home.map(|h| PathBuf::from(h).join(fallback)))
}

/// The ACCCx `packages/` dir: `$MUDHUT_ACCC_PACKAGES`, else `accc-packages/` beside the binary
/// (a bundled copy), else the copy downloaded from Adobe into
/// `$XDG_DATA_HOME/neutron/accc/<version>/packages` (fetched + md5-verified on first use).
///
/// ⛔ Never a dev-box scratch path: `$HOME/mudhut-parent-stage/packages` used to be the answer
/// here and it exists on exactly one machine (build tester, 2026-09-04).
pub(crate) fn accc_packages_dir(em: &Emitter) -> Result<PathBuf> {
    if let Ok(p) = std::env::var("MUDHUT_ACCC_PACKAGES") {
        return Ok(PathBuf::from(p));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for cand in [dir.join("accc-packages"), dir.join("../../accc-packages")] {
                if cand.is_dir() {
                    return Ok(cand.canonicalize().unwrap_or(cand));
                }
            }
        }
    }
    let (pin, note) = accc_pin(false);
    if let Some(n) = note {
        em.note(&n);
    }
    let root = xdg_dir("XDG_DATA_HOME", ".local/share")?.join("neutron/accc").join(&pin.version);
    let packages = root.join("packages");
    if packages.is_dir() && marker_matches(&root, &pin) {
        return Ok(packages);
    }
    fetch_accc(em, &root, &pin)?;
    Ok(packages)
}

/// The `.verified` marker a finished extraction writes: "<version> <md5>".
fn marker_matches(root: &Path, pin: &AcccPin) -> bool {
    fs::read_to_string(root.join(".verified"))
        .map(|s| s.trim().eq_ignore_ascii_case(&format!("{} {}", pin.version, pin.md5)))
        .unwrap_or(false)
}

/// `mudhut accc`: make sure the ACCCx packages are present (downloading + verifying if needed).
pub fn prefetch_accc(em: &Emitter) -> Result<()> {
    let dir = accc_packages_dir(em)?;
    em.note(&format!("Adobe Creative Cloud package: {}", dir.display()));
    Ok(())
}

/// One line for `mudhut doctor`: where the ACCCx packages are, or that they'll be downloaded.
pub(crate) fn accc_status() -> String {
    if let Ok(p) = std::env::var("MUDHUT_ACCC_PACKAGES") {
        return format!("MUDHUT_ACCC_PACKAGES={p}");
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            if dir.join("accc-packages").is_dir() {
                return format!("bundled beside the binary ({})", dir.join("accc-packages").display());
            }
        }
    }
    let (pin, _) = accc_pin(true);
    match xdg_dir("XDG_DATA_HOME", ".local/share") {
        Ok(d) if marker_matches(&d.join("neutron/accc").join(&pin.version), &pin) =>
            format!("Adobe Creative Cloud package {} ready", pin.version),
        _ => format!("Adobe Creative Cloud package {} will be downloaded from Adobe on the first install", pin.version),
    }
}

/// Download Adobe's ACCCx zip, verify its MD5 against the pin, and extract `packages/` into
/// `root`. The zip is cached (`$XDG_CACHE_HOME/neutron/`) until the extraction succeeds.
fn fetch_accc(em: &Emitter, root: &Path, pin: &AcccPin) -> Result<()> {
    let cache = xdg_dir("XDG_CACHE_HOME", ".cache")?.join("neutron");
    fs::create_dir_all(&cache).with_context(|| format!("creating {}", cache.display()))?;
    let zip = cache.join(format!("ACCCx{}.zip", pin.version.replace('.', "_")));

    let md5_of = |p: &Path| -> Result<String> {
        let mut f = File::open(p).with_context(|| format!("opening {}", p.display()))?;
        let mut h = Md5::new();
        let mut buf = vec![0u8; 1 << 20];
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            Digest::update(&mut h, &buf[..n]);
        }
        Ok(format!("{:x}", h.finalize()))
    };

    if !(zip.is_file() && md5_of(&zip)?.eq_ignore_ascii_case(&pin.md5)) {
        em.progress("accc", 1, &format!("downloading Adobe's Creative Cloud package {}", pin.version));
        let tmp = zip.with_extension("zip.part");
        let agent = crate::net::download_client();
        crate::net::retry("Creative Cloud package", |m| em.note(m), || {
            let resp = agent.get(&pin.url).call().with_context(|| format!("GET {}", pin.url))?;
            let total: u64 = resp.header("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
            let mut out = File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
            let mut rd = resp.into_reader();
            let mut buf = vec![0u8; 1 << 20];
            let (mut done, mut meter) = (0u64, Meter::new("accc"));
            loop {
                let n = rd.read(&mut buf).context("downloading the Creative Cloud package")?;
                if n == 0 {
                    break;
                }
                out.write_all(&buf[..n])?;
                done += n as u64;
                meter.received(n as u64);
                if total > 0 {
                    meter.tick(em, done, total, "Creative Cloud package");
                }
            }
            out.flush()?;
            Ok(())
        })
        .map_err(|e| anyhow::anyhow!(
            "could not download Adobe's Creative Cloud package ({e:#}).\n\
             If Adobe has removed version {}, download the Creative Cloud desktop \
             app's direct-link zip from Adobe and point MUDHUT_ACCC_PACKAGES at its \
             extracted packages/ folder.", pin.version))?;
        let got = md5_of(&tmp)?;
        if !got.eq_ignore_ascii_case(&pin.md5) {
            let _ = fs::remove_file(&tmp);
            bail!("the Creative Cloud package from Adobe failed verification (md5 {got}, expected {})", pin.md5);
        }
        fs::rename(&tmp, &zip)?;
    }

    // Extract only packages/ (python3's zipfile: the extractor already needs python3).
    em.progress("accc", 100, "extracting the Creative Cloud package");
    let _ = fs::remove_dir_all(root);
    fs::create_dir_all(root).with_context(|| format!("creating {}", root.display()))?;
    let py = "import sys, zipfile\n\
              z = zipfile.ZipFile(sys.argv[1])\n\
              z.extractall(sys.argv[2], [n for n in z.namelist() if n.startswith('packages/')])\n";
    let st = std::process::Command::new("python3")
        .args(["-c", py])
        .arg(&zip)
        .arg(root)
        .status()
        .context("running python3 to extract the Creative Cloud package")?;
    if !st.success() || !root.join("packages/ApplicationInfo.xml").is_file() {
        bail!("extracting {} failed", zip.display());
    }
    fs::write(root.join(".verified"), format!("{} {}\n", pin.version, pin.md5))?;
    let _ = fs::remove_file(&zip);
    em.note(&format!("Adobe Creative Cloud package {} ready in {}", pin.version, root.display()));
    Ok(())
}

/// Per-segment validation info from a package's ValidationURL. TYPE2 = SHA-256
/// (product payloads); TYPE1 = MD5 (small shared deps).
struct Validation {
    segment_size: u64,
    segments: Vec<String>, // hex digest, ordered by segmentNumber
    md5: bool,             // TYPE1 (MD5) vs TYPE2 (SHA-256)
}

/// Download every package in `plan` into `dest`, preserving Adobe's `Path` layout,
/// verifying each 2 MiB segment's SHA-256 against the ValidationURL. Idempotent
/// (size-matched files skipped). Emits progress only: callers emit their own terminal
/// `result` (this used to emit one per component, so an install printed several).
pub fn fetch_packages(em: &Emitter, ledger: &Ledger, plan: &DownloadPlan, dest: &Path) -> Result<()> {
    fetch_packages_of(em, ledger, plan, dest, 0, plan.total_bytes)
}

/// `fetch_packages` as one part of a larger download: `before` bytes came earlier, and the progress
/// counts up to `total`.
pub(crate) fn fetch_packages_of(em: &Emitter, ledger: &Ledger, plan: &DownloadPlan, dest: &Path, before: u64, total: u64) -> Result<()> {
    fs::create_dir_all(dest).with_context(|| format!("creating {}", dest.display()))?;
    let cdn = ledger.endpoints.cdn_base.trim_end_matches('/');
    let agent = crate::net::download_client();
    for n in &agent.notes {
        em.note(n);
    }

    let n = plan.packages.len();
    let mut done = before;
    let mut meter = Meter::new("download");

    for (i, p) in plan.packages.iter().enumerate() {
        // HyperDrive layout: <dest>/<SAP>/<packagefile> (driver.xml EsdDirectory=./SAP).
        let file = p.path.rsplit('/').next().unwrap_or(p.path.as_str());
        let out = dest.join(&p.sap).join(file);
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent)?;
        }

        // Idempotent skip: present at the expected size -> trust the prior verify.
        if fs::metadata(&out).map(|m| m.len() == p.bytes).unwrap_or(false) {
            done += p.bytes;
            em.note(&format!("[{}/{n}] present, skip — {}", i + 1, p.name));
            meter.tick(em, done, total, &p.name);
            continue;
        }

        // The same package may already be on disk under another build's folder: a package
        // Adobe did not change keeps its version, its CDN path and its bytes across builds
        // (Photoshop 27.8 -> 27.11: SuperCafModels 27.5.0.13 is one file at one path in both
        // manifests). HDPIM's update needs every package present, even unchanged ones, so this
        // saves re-downloading gigabytes. Reused only after it passes Adobe's own segment hashes.
        if !p.validation_url.is_empty() {
            if let Some(src) = find_reusable(&p.sap, file, p.bytes, &out) {
                let v = crate::net::retry(&p.name, |m| em.note(m), || fetch_validation(&agent, &ledger.honest_headers(), &p.validation_url));
                if let Ok(v) = v {
                    if verify_file(&src, &v).is_ok() && clone_or_copy(&src, &out).is_ok() {
                        done += p.bytes;
                        em.note(&format!("[{}/{n}] reused (verified) from {} — {}", i + 1, src.display(), p.name));
                        meter.tick(em, done, total, &p.name);
                        continue;
                    }
                }
            }
        }

        em.note(&format!(
            "[{}/{n}] {} — {:.1} MiB",
            i + 1,
            p.name,
            p.bytes as f64 / (1u64 << 20) as f64
        ));

        // Per-segment SHA-256 list for integrity (empty URL -> size-only trust).
        let validation = if p.validation_url.is_empty() {
            em.note(&format!("  no ValidationURL for {} — verifying by size only", p.name));
            None
        } else {
            Some(
                crate::net::retry(&p.name, |m| em.note(m), || {
                    fetch_validation(&agent, &ledger.honest_headers(), &p.validation_url)
                })
                .with_context(|| format!("fetching validation for {}", p.name))?,
            )
        };

        let url = format!("{cdn}{}", p.path);
        let start = done;
        let res = crate::net::retry(&p.name, |m| em.note(m), || {
            done = start; // download_one counts what it keeps of an earlier try (it resumes)
            download_one(
                // Adobe's CDN serves packages only to its own installer's User-Agent (tested
                // 2026-10-05: "MudHut/0.2" -> 403), so package downloads keep the ledger's.
                em, &agent, &url, &ledger.headers, &out, validation.as_ref(), p.bytes,
                &mut done, total, &mut meter,
            )
        });
        if let Err(e) = res {
            // With Adobe's segment hashes the partial file is kept: the next try or run resumes
            // after its last verified segment. Without them it cannot be trusted.
            if validation.is_none() {
                let _ = fs::remove_file(out.with_extension("part"));
            }
            // `out` itself is left alone: download_one creates it only when it succeeds, so a file
            // of that name is another build's package that was there before.
            return Err(e).with_context(|| format!("downloading {}", p.name));
        }
    }

    if before + plan.total_bytes >= total {
        em.progress("download", 100, "downloaded + verified");
    }
    Ok(())
}

/// Fetch + parse a package's TYPE2 validation (per-segment SHA-256 list).
fn fetch_validation(
    agent: &crate::net::Client,
    headers: &BTreeMap<String, String>,
    base_url: &str,
) -> Result<Validation> {
    // Prefer TYPE2 (SHA-256, the product payloads). Some shared deps only publish
    // TYPE1 (MD5) — TYPE2 404s for them, so fall back to the base URL.
    let type2 = if base_url.contains('?') {
        format!("{base_url}&algorithm=TYPE2")
    } else {
        format!("{base_url}?algorithm=TYPE2")
    };
    // Either answer verifies the download. When TYPE2 fails for any reason, try the base URL
    // at once (a different file, possibly already cached); only when both fail is the error
    // returned, the transient one if there was one, so the caller retries.
    let xml = match get_text(agent, headers, &type2) {
        Ok(x) => x,
        Err(e2) => match get_text(agent, headers, base_url) {
            Ok(x) => x,
            Err(e1) if crate::net::transient(&e2) && !crate::net::transient(&e1) => return Err(e2),
            Err(e1) => return Err(e1.context(format!("GET {base_url} (validation)"))),
        },
    };
    let doc = roxmltree::Document::parse(&xml).context("parsing validation XML")?;

    let md5 = doc
        .descendants()
        .find(|n| n.has_tag_name("algorithm"))
        .and_then(|n| n.text())
        .map(|a| a.trim().eq_ignore_ascii_case("TYPE1"))
        .unwrap_or(false);

    let segment_size = doc
        .descendants()
        .find(|n| n.has_tag_name("segmentSize"))
        .and_then(|n| n.text())
        .and_then(|t| t.trim().parse::<u64>().ok())
        .context("validation XML missing segmentSize")?;

    let mut segs: Vec<(usize, String)> = doc
        .descendants()
        .filter(|n| n.has_tag_name("segment"))
        .filter_map(|n| {
            let num = n.attribute("segmentNumber")?.parse::<usize>().ok()?;
            Some((num, n.text()?.trim().to_string()))
        })
        .collect();
    segs.sort_by_key(|(num, _)| *num);
    let segments = segs.into_iter().map(|(_, h)| h).collect::<Vec<_>>();

    if segments.is_empty() {
        bail!("validation XML listed no segments");
    }
    Ok(Validation { segment_size, segments, md5 })
}

/// GET a URL with the Adobe headers, returning the body text (error on non-2xx).
fn get_text(agent: &crate::net::Client, headers: &BTreeMap<String, String>, url: &str) -> Result<String> {
    let mut req = agent.get(url);
    for (k, v) in headers {
        req = req.set(k, v);
    }
    Ok(req.call().with_context(|| format!("GET {url}"))?.into_string()?)
}

/// Stream one package to `<out>.part`, verifying each segment's SHA-256 against
/// `validation` as it arrives, then atomically rename on full success. With `validation`, a
/// `.part` left by an earlier try is resumed after its last segment that still matches Adobe's
/// hashes (an HTTP Range request; a server that ignores it sends the whole file and the download
/// starts over). Without it, the finished file must be `expected` bytes.
#[allow(clippy::too_many_arguments)]
fn download_one(
    em: &Emitter,
    agent: &crate::net::Client,
    url: &str,
    headers: &BTreeMap<String, String>,
    out: &Path,
    validation: Option<&Validation>,
    expected: u64,
    done: &mut u64,
    total: u64,
    meter: &mut Meter,
) -> Result<()> {
    let tmp = out.with_extension("part");
    let label = out.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let seg_size = validation.map(|v| v.segment_size.max(1)).unwrap_or(u64::MAX);

    let kept = validation.map(|v| verified_segments(&tmp, v)).unwrap_or(0);
    if let Some(v) = validation {
        if kept > 0 && kept == v.segments.len() {
            // Every segment is there and verified: only the rename was missing.
            *done += fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
            fs::rename(&tmp, out).with_context(|| format!("finalizing {}", out.display()))?;
            return Ok(());
        }
    }
    let resume_at = kept as u64 * if validation.is_some() { seg_size } else { 0 };

    let mut req = agent.get(url);
    for (k, v) in headers {
        req = req.set(k, v);
    }
    if resume_at > 0 {
        req = req.set("Range", &format!("bytes={resume_at}-"));
    }
    let resp = req.call().with_context(|| format!("GET {url}"))?;
    let resumed = resume_at > 0 && resp.status() == 206;
    let mut reader = resp.into_reader();

    let mut f = if resumed {
        let mut f = fs::OpenOptions::new().write(true).open(&tmp).with_context(|| format!("opening {}", tmp.display()))?;
        f.set_len(resume_at)?;
        std::io::Seek::seek(&mut f, std::io::SeekFrom::Start(resume_at))?;
        em.note(&format!("  resuming {label} at {:.1} MiB (verified)", resume_at as f64 / (1u64 << 20) as f64));
        *done += resume_at;
        f
    } else {
        File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?
    };
    let mut written = if resumed { resume_at } else { 0 };
    let mut buf = vec![0u8; 1 << 20]; // 1 MiB

    // TYPE2 (product) = SHA-256; TYPE1 (small deps) = MD5.
    let mut hasher: Box<dyn DynDigest> = match validation {
        Some(v) if v.md5 => Box::new(Md5::new()),
        _ => Box::new(Sha256::new()),
    };
    let mut seg_filled = 0u64;
    let mut seg_idx = if resumed { kept } else { 0 };

    loop {
        let read = reader.read(&mut buf).context("reading from CDN")?;
        if read == 0 {
            break;
        }
        f.write_all(&buf[..read]).context("writing to disk")?;
        *done += read as u64;
        written += read as u64;
        meter.received(read as u64);

        if let Some(v) = validation {
            // Feed the chunk into the segment hasher, splitting at 2 MiB boundaries.
            let mut off = 0usize;
            while off < read {
                let take = ((seg_size - seg_filled) as usize).min(read - off);
                hasher.update(&buf[off..off + take]);
                seg_filled += take as u64;
                off += take;
                if seg_filled == seg_size {
                    let got = to_hex(&hasher.finalize_reset());
                    check_segment(v, seg_idx, &got, &label)?;
                    seg_idx += 1;
                    seg_filled = 0;
                }
            }
        }
        meter.tick(em, *done, total, &label);
    }

    if let Some(v) = validation {
        if seg_filled > 0 {
            let got = to_hex(&hasher.finalize_reset());
            check_segment(v, seg_idx, &got, &label)?;
            seg_idx += 1;
        }
        if seg_idx != v.segments.len() {
            bail!("{label}: verified {seg_idx} segment(s) but validation lists {}", v.segments.len());
        }
    } else if expected > 0 && written != expected {
        bail!("{label}: received {written} bytes, the manifest says {expected}");
    }

    f.flush()?;
    drop(f);
    fs::rename(&tmp, out).with_context(|| format!("finalizing {}", out.display()))?;
    Ok(())
}

/// How many whole segments at the start of a kept `.part` file still match Adobe's hashes (0 when
/// there is no such file). Only these are kept when a download resumes.
fn verified_segments(tmp: &Path, v: &Validation) -> usize {
    let Ok(mut f) = File::open(tmp) else { return 0 };
    let seg = v.segment_size.max(1) as usize;
    let mut buf = vec![0u8; seg];
    let mut good = 0usize;
    while good < v.segments.len() {
        let mut filled = 0usize;
        while filled < seg {
            match f.read(&mut buf[filled..]) {
                Ok(0) | Err(_) => break,
                Ok(n) => filled += n,
            }
        }
        // A short read is the end of the file: a whole last segment of the package, or a partial
        // segment that is not kept.
        let last = good + 1 == v.segments.len();
        if filled == 0 || (filled < seg && !last) {
            break;
        }
        let mut h: Box<dyn DynDigest> = if v.md5 { Box::new(Md5::new()) } else { Box::new(Sha256::new()) };
        h.update(&buf[..filled]);
        if check_segment(v, good, &to_hex(&h.finalize_reset()), "").is_err() {
            break;
        }
        good += 1;
        if filled < seg {
            break;
        }
    }
    good
}

/// A file named `file` of exactly `bytes` under another products dir: `$MUDHUT_PACKAGE_SOURCES`
/// (colon-separated products dirs, e.g. an offline package or a kept download), then every
/// Mud Hut download-cache folder.
fn find_reusable(sap: &str, file: &str, bytes: u64, not: &Path) -> Option<PathBuf> {
    let mut roots: Vec<PathBuf> = std::env::var_os("MUDHUT_PACKAGE_SOURCES")
        .map(|v| std::env::split_paths(&v).collect())
        .unwrap_or_default();
    if let Ok(cache) = xdg_dir("XDG_CACHE_HOME", ".cache") {
        if let Ok(rd) = fs::read_dir(cache.join("mudhut")) {
            roots.extend(rd.flatten().map(|e| e.path().join("products")));
        }
    }
    roots.into_iter().map(|r| r.join(sap).join(file)).find(|c| {
        c != not && fs::metadata(c).map(|m| m.is_file() && m.len() == bytes).unwrap_or(false)
    })
}

/// Hash `path` segment by segment against Adobe's validation list.
fn verify_file(path: &Path, v: &Validation) -> Result<()> {
    let mut f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hasher: Box<dyn DynDigest> = if v.md5 { Box::new(Md5::new()) } else { Box::new(Sha256::new()) };
    let seg = v.segment_size.max(1) as usize;
    let mut buf = vec![0u8; seg];
    let label = path.display().to_string();
    let mut idx = 0usize;
    loop {
        let mut filled = 0usize;
        while filled < seg {
            let n = f.read(&mut buf[filled..])?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        if filled == 0 {
            break;
        }
        hasher.update(&buf[..filled]);
        check_segment(v, idx, &to_hex(&hasher.finalize_reset()), &label)?;
        idx += 1;
        if filled < seg {
            break;
        }
    }
    if idx != v.segments.len() {
        bail!("{label}: {idx} segment(s), validation lists {}", v.segments.len());
    }
    Ok(())
}

/// Reflink when the filesystem can (btrfs/XFS: instant, no space), else copy; via a .part file.
pub(crate) fn clone_or_copy(src: &Path, dst: &Path) -> Result<()> {
    use std::os::unix::io::AsRawFd;
    let tmp = dst.with_extension("part");
    {
        let s = File::open(src)?;
        let d = File::create(&tmp)?;
        const FICLONE: libc::c_ulong = 0x4004_9409;
        if unsafe { libc::ioctl(d.as_raw_fd(), FICLONE as _, s.as_raw_fd()) } != 0 {
            drop(d);
            fs::copy(src, &tmp)?;
        }
    }
    fs::rename(&tmp, dst)?;
    Ok(())
}

fn check_segment(v: &Validation, idx: usize, got: &str, label: &str) -> Result<()> {
    let want = v
        .segments
        .get(idx)
        .with_context(|| format!("{label}: segment {idx} beyond the validation list"))?;
    if !got.eq_ignore_ascii_case(want) {
        bail!("{label}: segment {idx} hash mismatch (got {got}, want {want})");
    }
    Ok(())
}

/// A download's progress events: the percentage, the bytes, and the speed over the last ~10 s of
/// bytes actually received (a package reused from disk, or the kept part of a resumed one, counts
/// as done but not as speed). One event per percent; with `--json` also one a second while bytes
/// arrive, so a slow connection still shows movement (a terminal gets per-percent lines only).
pub(crate) struct Meter {
    stage: &'static str,
    last_pct: u8,
    last_emit: Option<Instant>,
    received: u64,
    samples: VecDeque<(Instant, u64)>,
}

const SPEED_WINDOW: Duration = Duration::from_secs(10);

impl Meter {
    pub(crate) fn new(stage: &'static str) -> Self {
        Meter { stage, last_pct: u8::MAX, last_emit: None, received: 0, samples: VecDeque::new() }
    }

    fn received(&mut self, n: u64) {
        self.received += n;
    }

    fn per_sec(&mut self, now: Instant) -> Option<u64> {
        self.samples.push_back((now, self.received));
        while self.samples.len() > 2 && now.duration_since(self.samples[1].0) >= SPEED_WINDOW {
            self.samples.pop_front();
        }
        let (t0, b0) = *self.samples.front()?;
        let span = now.duration_since(t0).as_secs_f64();
        (span >= 1.0).then(|| ((self.received - b0) as f64 / span) as u64)
    }

    fn tick(&mut self, em: &Emitter, done: u64, total: u64, label: &str) {
        let pct = if total == 0 { 100 } else { ((done.min(total) as f64 / total as f64) * 100.0) as u8 };
        let now = Instant::now();
        let due = em.is_json() && self.last_emit.is_none_or(|t| now.duration_since(t) >= Duration::from_secs(1));
        if pct != self.last_pct || due {
            let per_sec = self.per_sec(now);
            em.progress_bytes(self.stage, pct, label, Some(Bytes { done: done.min(total), total, per_sec }));
            self.last_pct = pct;
            self.last_emit = Some(now);
        }
    }
}

fn to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

#[cfg(test)]
mod accc_pin_tests {
    use super::*;
    use crate::verified::Accc;

    fn listed(version: &str, url: &str, md5: &str) -> Accc {
        Accc { version: version.into(), url: url.into(), md5: md5.into(), ..Default::default() }
    }

    #[test]
    fn the_signed_list_names_the_package_and_a_bad_entry_falls_back() {
        let z = "https://ccmdls.adobe.com/AdobeProducts/StandaloneBuilds/ACCC/ESD/6.12.0/1/win64/ACCCx6_12_0_1.zip";
        let md5 = "0123456789abcdefABCDEF0123456789";
        let (p, note) = pin_from(Some(&listed("6.12.0.1", z, md5)));
        assert_eq!((p.version.as_str(), p.url.as_str(), p.md5.as_str()), ("6.12.0.1", z, "0123456789abcdefabcdef0123456789"));
        assert!(note.is_none());
        // Nothing listed (a Mud Hut list from before 0.3.6): the compiled-in package, no note.
        assert_eq!(pin_from(None), (builtin_accc(), None));
        // Unusable entries: the compiled-in package, with the reason.
        for (v, u, m, why) in [
            ("../../x", z, md5, "version"),
            ("", z, md5, "version"),
            ("6.12.0.1", "http://ccmdls.adobe.com/x.zip", md5, "address"),
            ("6.12.0.1", "https://ccmdls.adobe.com.evil.example/x.zip", md5, "address"),
            ("6.12.0.1", "https://user@ccmdls.adobe.com/x.zip", md5, "address"),
            ("6.12.0.1", z, "not-an-md5", "checksum"),
        ] {
            let (p, note) = pin_from(Some(&listed(v, u, m)));
            assert_eq!(p, builtin_accc(), "{v} {u} {m}");
            assert!(note.as_deref().is_some_and(|n| n.contains(why)), "{note:?}");
        }
    }

    #[test]
    fn the_bundled_list_names_the_compiled_in_package() {
        // Shipped together: the list a release bundles must name the package its code falls back to,
        // so both paths install the same one.
        let l: crate::verified::List = serde_json::from_str(include_str!("../ledger/verified.json")).unwrap();
        assert!(l.accc.is_some(), "the bundled list must name the package");
        assert_eq!(pin_from(l.accc.as_ref()), (builtin_accc(), None));
    }
}

#[cfg(test)]
mod meter_tests {
    use super::*;

    #[test]
    fn speed_is_over_the_last_ten_seconds_of_received_bytes() {
        let at = |s: u64| Instant::now() + Duration::from_secs(s);
        let t0 = at(0);
        let mut m = Meter::new("download");
        assert_eq!(m.per_sec(t0), None, "nothing measured yet");
        m.received(50_000_000);
        assert_eq!(m.per_sec(t0 + Duration::from_secs(1)), Some(50_000_000));
        // Then 20 s at 1 MB/s: the fast first second drops out of the window.
        let mut last = None;
        for s in 2..=21 {
            m.received(1_000_000);
            last = m.per_sec(t0 + Duration::from_secs(s));
        }
        let r = last.unwrap();
        assert!((900_000..=1_100_000).contains(&r), "{r}");
    }
}

#[cfg(test)]
mod xdg_tests {
    use super::xdg_from;
    use std::path::PathBuf;

    #[test]
    fn empty_or_relative_means_the_default() {
        let home = Some("/home/u".into());
        let want = Some(PathBuf::from("/home/u/.local/share"));
        assert_eq!(xdg_from(Some("".into()), home.clone(), ".local/share"), want);
        assert_eq!(xdg_from(Some("data".into()), home.clone(), ".local/share"), want);
        assert_eq!(xdg_from(None, home.clone(), ".local/share"), want);
        assert_eq!(xdg_from(Some("/srv/data".into()), home, ".local/share"), Some(PathBuf::from("/srv/data")));
        assert_eq!(xdg_from(Some("".into()), None, ".local/share"), None);
    }
}

#[cfg(test)]
mod install_checks {
    use super::*;

    fn plan(build: &str, bytes: u64) -> DownloadPlan {
        DownloadPlan {
            app: "premiere".into(), sap: "PPRO".into(), name: "Adobe Premiere Pro".into(),
            product_version: build.into(), base_version: "26.0".into(), platform: "win64".into(),
            build_guid: "g".into(), language: "en_US".into(),
            packages: vec![crate::feed::PlannedPackage {
                sap: "PPRO".into(), name: "AdobePremierePro26AllTrial".into(), version: build.into(), module: None,
                extract_bytes: 0, kind: "core".into(), bytes, path: "/a.zip".into(),
                package_hash_key: String::new(), validation_url: String::new(),
            }],
            total_bytes: bytes, dependencies: vec![], modules: vec![], skipped_modules: vec![], skipped_bytes: 0,
        }
    }

    #[test]
    fn already_installed_needs_the_same_build_and_its_program_on_disk() {
        let dir = std::env::temp_dir().join(format!("mudhut-already-{}", std::process::id()));
        crate::hdpimdb::tests::make_db(
            &dir.join(crate::hdpimdb::DB_REL),
            &[("PPRO", "26.3", &[
                ("BaseVersion", "26.0"), ("BuildVersion", "26.3.0.93"), ("InstallDir", "C:\\Program Files\\Adobe"),
                ("AppLaunch", "[INSTALLDIR]\\Adobe Premiere Pro 2026\\Adobe Premiere Pro.exe"),
            ], &[])],
        );
        assert!(!already_installed(&dir, &plan("26.3.0.93", 1)), "a record without the program is not an install");
        let exe = dir.join("drive_c/Program Files/Adobe/Adobe Premiere Pro 2026/Adobe Premiere Pro.exe");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, b"MZ").unwrap();
        assert!(already_installed(&dir, &plan("26.3.0.93", 1)));
        assert!(!already_installed(&dir, &plan("26.3.1.1", 1)), "another build is a real install");
        assert!(!already_installed(&dir.join("nothing-here"), &plan("26.3.0.93", 1)));

        // The version list says which one that is.
        let offer = |major, build: &str| crate::feed::Offer { major, build: build.into(), label: crate::version::label(build), blocked_reason: None };
        let offers = [offer(27, "27.0.1.7"), offer(26, "26.3.0.93")];
        let here = |p: &Path| offers_here(p, "PPRO", &offers).as_array().unwrap().iter().map(|v| v["installed"].as_bool().unwrap()).collect::<Vec<_>>();
        assert_eq!((here(&dir), here(&dir.join("nothing-here"))), (vec![false, true], vec![false, false]));
        assert_eq!(offers_here(&dir, "PPRO", &offers)[1], serde_json::json!({"major": 26, "build": "26.3.0.93", "label": "26.3", "blocked_reason": null, "installed": true}));
        std::fs::write(dir.join(crate::install::PROVISION_INCOMPLETE), "").unwrap();
        assert_eq!(here(&dir), [false, false], "installing again finishes it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 2026-12-23: a provision that failed after Adobe's installer made the install an error without a
    // reason, and the next try said "installed" without provisioning.
    #[test]
    fn a_failed_provision_is_told_in_the_clis_words_and_repeated_by_the_next_try() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("mudhut-provision-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let prefix = dir.join("pfx");
        std::fs::create_dir_all(&prefix).unwrap();
        let cli = dir.join("neutron");
        let answers = |body: &str| {
            std::fs::write(&cli, format!("#!/bin/sh\necho \"$*\" >> '{}/calls'\n{body}\n", dir.display())).unwrap();
            std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let em = Emitter::new(true);
        let mark = prefix.join(crate::install::PROVISION_INCOMPLETE);

        answers(r#"echo 'wine: noise'; echo '{"ok": false, "reason": "the prefix is not ready: init: too slow."}'; exit 1"#);
        let why = crate::install::provision_with(&cli, &prefix).unwrap();
        assert_eq!(why.as_deref(), Some("the prefix is not ready: init: too slow."));
        assert!(mark.exists(), "the next try and `neutron update` go by this mark");
        let mut r = serde_json::json!({"ok": true});
        report_provision(&em, &mut r, "Photoshop", why);
        assert_eq!((r["ok"].as_bool(), r["provisioned"].as_bool()), (Some(true), Some(false)));
        assert_eq!(r["message"], "Photoshop is installed, but the prefix is not ready: init: too slow.");
        assert_eq!(crate::failure::ok_exit(), 1);
        crate::failure::exit_after_result(0);

        answers("exit 7");
        assert!(crate::install::provision_with(&cli, &prefix).unwrap().unwrap().contains("7"), "no answer: the exit code");
        assert!(crate::install::provision_with(&dir.join("none"), &prefix).unwrap().is_some(), "no CLI");

        // The next try: provisioned under the prefix's locks, and nothing left to say.
        answers(&format!("rm -f '{}'; echo '{{\"ok\": true}}'", mark.display()));
        let why = finish_provision(&em, &cli, &prefix).unwrap();
        assert_eq!(why, None);
        assert!(!mark.exists());
        let calls = std::fs::read_to_string(dir.join("calls")).unwrap();
        assert_eq!(calls.lines().last().unwrap(), format!("--json prefix provision {}", prefix.display()));
        let mut r = serde_json::json!({"ok": true});
        report_provision(&em, &mut r, "Photoshop", why);
        assert_eq!((r["provisioned"].as_bool(), r.get("message")), (Some(true), None));
        // While another job holds the prefix it is refused.
        let _held = crate::state::lock(&prefix, "update").unwrap();
        assert!(finish_provision(&em, &cli, &prefix).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_space_check_refuses_an_install_that_cannot_fit() {
        let dir = std::env::temp_dir().join(format!("mudhut-space-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cache = dir.join("cache/mudhut/PPRO-26.3.0.93-win64/products");   // not created yet
        assert!(check_space(&dir, Some(&cache), &plan("26.3.0.93", 1)).is_ok());
        let e = check_space(&dir, Some(&cache), &plan("26.3.0.93", u64::MAX / 8)).unwrap_err();
        assert!(format!("{e:#}").contains("Not enough free disk space"), "{e:#}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod kept_download_tests {
    use super::*;

    fn plan(sizes: &[(&str, u64)]) -> DownloadPlan {
        DownloadPlan {
            app: "premiere".into(), sap: "PPRO".into(), name: "Adobe Premiere Pro".into(),
            product_version: "26.5.2.5".into(), base_version: "26.0".into(), platform: "win64".into(),
            build_guid: "g".into(), language: "en_US".into(),
            packages: sizes.iter().map(|(name, bytes)| crate::feed::PlannedPackage {
                sap: "PPRO".into(), name: name.to_string(), version: "26.5.2.5".into(), module: None,
                extract_bytes: 1, kind: "core".into(), bytes: *bytes, path: format!("/PPRO/{name}.zip"),
                package_hash_key: String::new(), validation_url: String::new(),
            }).collect(),
            total_bytes: sizes.iter().map(|s| s.1).sum(), dependencies: vec![], modules: vec![], skipped_modules: vec![], skipped_bytes: 0,
        }
    }

    /// A file of `len` bytes that takes no space.
    fn sparse(p: &Path, len: u64) {
        File::create(p).unwrap().set_len(len).unwrap();
    }

    #[test]
    fn a_retry_needs_space_only_for_what_is_not_downloaded_yet() {
        let d = std::env::temp_dir().join(format!("mudhut-kept-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let products = d.join("cache/PPRO-26.5.2.5-win64/products");
        fs::create_dir_all(products.join("PPRO")).unwrap();
        // More than is free, so the check passes only when what is there is not counted again.
        let big = crate::snapshot::free_bytes(&d).unwrap();
        let p = plan(&[("done", 1000), ("cut", big), ("other", 1000), ("none", 1000)]);
        assert!(check_space(&d, Some(&products), &p).is_err());
        sparse(&products.join("PPRO/done.zip"), 1000);
        sparse(&products.join("PPRO/cut.part"), big - 500);
        sparse(&products.join("PPRO/other.zip"), 900); // another build's: it is downloaded again
        assert_eq!(bytes_on_disk(&p, &products), 1000 + big - 500);
        check_space(&d, Some(&products), &p).unwrap();
        let _ = fs::remove_dir_all(&d);
    }
}

#[cfg(test)]
mod remove_previous_tests {
    use super::previous_versions;
    use crate::inventory::{InstalledApp, Managed};

    fn app(id: &str, year: u16, version: &str, managed_by: Managed) -> InstalledApp {
        InstalledApp {
            id: id.into(), name: id.into(), sap: "PPRO".into(), dir: format!("Adobe {id} {year}"),
            install_dir: "/x".into(), exe: None, year: Some(year), version: Some(version.into()), exact: true,
            codex: Some(crate::version::label(version)), base: None, build_guid: None, managed_by, consistent: true,
            sources: Default::default(), packages: Default::default(), modules: vec![], language: None, notes: vec![],
        }
    }

    fn picked(apps: &[InstalledApp], want: &str) -> Vec<String> {
        previous_versions(apps, "premiere", 27, want).iter().filter_map(|a| a.version.clone()).collect()
    }

    #[test]
    fn only_the_version_the_user_was_asked_about_is_removed() {
        let apps = vec![
            app("premiere", 2025, "25.6.4.1", Managed::Hdpim), app("premiere", 2026, "26.5.2.5", Managed::Hdpim),
            app("premiere", 2027, "27.0.0.40", Managed::Hdpim), app("aftereffects", 2026, "26.5.0.1", Managed::Hdpim),
        ];
        // `--remove-previous` alone: the version just before the new one, the one Collider names.
        assert_eq!(picked(&apps, ""), ["26.5.2.5"]);
        for (want, build) in [("26.5.2.5", "26.5.2.5"), ("2026", "26.5.2.5"), ("26", "26.5.2.5"), ("26.5.2", "26.5.2.5"),
                              ("2025", "25.6.4.1"), ("25.6.4.1", "25.6.4.1")] {
            assert_eq!(picked(&apps, want), [build], "{want}");
        }
        // Not installed, or not older than the new version: nothing.
        for want in ["2024", "26.5.2.4", "2027", "27.0.0.40"] {
            assert!(picked(&apps, want).is_empty(), "{want}");
        }
    }

    #[test]
    fn a_copied_previous_version_does_not_send_the_removal_to_an_older_one() {
        let apps = vec![app("premiere", 2025, "25.6.4.1", Managed::Hdpim), app("premiere", 2026, "26.5.2.5", Managed::AdoptNeeded)];
        assert_eq!(picked(&apps, ""), ["26.5.2.5"], "the copy is what the user was asked about; 2025 stays");
    }
}

#[cfg(test)]
mod source_tests {
    use super::*;
    use crate::feed::{Build, Manifest};

    /// A manifest with one package of `size` bytes, as Adobe's Application.json has it.
    fn manifest(sap: &str, build: &str, size: usize) -> String {
        serde_json::json!({
            "Name": "Photoshop", "SAPCode": sap, "ProductVersion": build, "BaseVersion": "27.0", "Platform": "win64", "BuildGuid": build,
            "Packages": {"Package": [{"Type": "core", "PackageName": "Core", "PackageVersion": build, "DownloadSize": size,
                                      "Path": format!("/{sap}/Core.zip")}]},
        })
        .to_string()
    }

    fn plan_of(raw: &str) -> DownloadPlan {
        let m: Manifest = serde_json::from_str(raw).unwrap();
        let b = Build { app_id: "photoshop".into(), sap: m.sap_code.clone(), feed_version: m.product_version.clone(),
                        product_version: m.product_version.clone(), platform: "win64".into(), build_guid: "g".into(), offers: vec![] };
        crate::feed::plan(&b, &m, "en_US")
    }

    /// `<dir>/<SAP>/Application.json` + its package.
    fn put(dir: &Path, sap: &str, build: &str, size: usize) {
        write_application_json(dir, sap, &manifest(sap, build, size)).unwrap();
        fs::write(dir.join(sap).join("Core.zip"), vec![7u8; size]).unwrap();
    }

    fn tree(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut out = BTreeMap::new();
        for e in fs::read_dir(dir).unwrap().flatten() {
            if e.path().is_dir() {
                out.extend(tree(&e.path()));
            } else {
                out.insert(e.path(), fs::read(e.path()).unwrap());
            }
        }
        out
    }

    /// A ledger whose CDN answers every request with 404.
    fn ledger() -> Ledger {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at = format!("http://{}", l.local_addr().unwrap());
        std::thread::spawn(move || {
            for mut s in l.incoming().flatten() {
                let _ = s.read(&mut [0u8; 4096]);
                let _ = s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            }
        });
        serde_json::from_value(serde_json::json!({
            "schema": 1, "updated": "", "endpoints": {"products_feed": at, "application_manifest": at, "cdn_base": at},
            "headers": {}, "default_platform": "win64", "apps": {},
        }))
        .unwrap()
    }

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("mudhut-source-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn run_stage(raw: &str, d: &Path, src: &Path) -> Result<BTreeMap<String, PathBuf>> {
        stage(&Emitter::new(true), &ledger(), &plan_of(raw), raw, &[], &d.join("cache"), Some(src), &mut Default::default(), &mut Default::default())
    }

    #[test]
    fn a_source_folder_is_never_written_to() {
        let d = dir("a");
        let src = d.join("pkgs");
        put(&src, "PHSP", "27.8.0.13", 100);
        let before = tree(&src);
        // Another build: its packages are not in the source, and downloading them fails.
        assert!(run_stage(&manifest("PHSP", "27.11.0.26", 120), &d, &src).is_err());
        assert!(tree(&src) == before, "the user's packages changed: {:?}", tree(&src).keys());
        // Its own build is complete there and used as it is.
        let roots = run_stage(&manifest("PHSP", "27.8.0.13", 100), &d, &src).unwrap();
        assert_eq!(roots["PHSP"], src);
        assert!(tree(&src) == before);
        let _ = fs::remove_dir_all(&d);
    }

    /// The app's download works and its speech-to-text pack's does not (404): the install goes on, and
    /// the count runs to the size of both.
    #[test]
    fn a_pack_that_cannot_be_downloaded_does_not_stop_the_install() {
        let _env = cache_env_lock();
        let d = dir("pack");
        std::env::set_var("XDG_CACHE_HOME", d.join("cache"));
        let raw = serde_json::json!({
            "Name": "Premiere Pro", "SAPCode": "PPRO", "ProductVersion": "27.0.0.88", "BaseVersion": "27.0",
            "Packages": {"Package": [{"Type": "core", "PackageName": "Core", "DownloadSize": 300, "Path": "/PPRO/Core.zip"},
                                     {"PackageName": "Core-esl_lp_en", "DownloadSize": 100, "Path": "/PPRO/en.zip"}]},
            "Modules": {"Module": [{"Id": "PPRO-esl_lp_en", "DisplayName": "Speech to Text Language Pack (English)", "DeploymentType": "Deferred",
                                    "ReferencePackages": {"ReferencePackage": ["Core-esl_lp_en"]}}]},
        }).to_string();
        let m: Manifest = serde_json::from_str(&raw).unwrap();
        let plan = plan_of(&raw);
        let build = Build { app_id: "premiere".into(), sap: "PPRO".into(), feed_version: "27.0".into(), product_version: "27.0.0.88".into(),
                            platform: "win64".into(), build_guid: "g".into(), offers: vec![] };
        let cat = crate::catalog::find("premiere").unwrap();
        let cache = d.join("cache/mudhut");
        put(&products_in(&cache, &plan), "PPRO", "27.0.0.88", 300); // the app is downloaded already
        let run = |log: &str| {
            let em = Emitter::new(true);
            em.attach_log(&d.join(log)).unwrap();
            let mut extra = crate::speechpacks::Extra::new(&cat, &d.join("p"), &build, &m, &plan, &Default::default()).unwrap();
            assert_eq!(extra.bytes(), 100);
            let roots = stage(&em, &ledger(), &plan, &raw, &[], &cache, None, &mut Default::default(), &mut extra).unwrap();
            assert!(missing_payloads(&plan, &roots["PPRO"]).is_empty());
            let mut r = serde_json::json!({"ok": true});
            extra.report(&em, &mut r, false);
            let ticks: Vec<(u64, u64)> = fs::read_to_string(d.join(log)).unwrap().lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .filter_map(|v| Some((v["bytes_done"].as_u64()?, v["bytes_total"].as_u64()?)))
                .collect();
            (extra, r, ticks)
        };
        let (extra, r, ticks) = run("fails");
        assert!(extra.is_empty());
        assert!(r["warning"].as_str().unwrap().contains("its download failed"), "{r}");
        assert_eq!(ticks, vec![(300, 400)]);
        // With the pack there as well.
        let speech = cache.join("PPRO-27.0.0.88-win64-speech/products/PPRO");
        fs::create_dir_all(&speech).unwrap();
        fs::write(speech.join("en.zip"), [1u8; 100]).unwrap();
        let (extra, r, ticks) = run("works");
        assert!(!extra.is_empty() && r.get("warning").is_none());
        assert_eq!(ticks, vec![(300, 400), (400, 400)]);
        std::env::remove_var("XDG_CACHE_HOME");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_first_of_two_jobs_to_finish_leaves_the_others_packages() {
        let d = dir("two");
        let cache = d.join("cache");
        let raw = manifest("PHSP", "27.11.0.26", 120);
        let plan = plan_of(&raw);
        put(&products_in(&cache, &plan), "PHSP", "27.11.0.26", 120); // downloaded already
        let (em, l) = (Emitter::new(true), ledger());
        let job = || {
            let mut in_use = crate::cacheuse::InUse::default();
            let roots = stage(&em, &l, &plan, &raw, &[], &cache, None, &mut in_use, &mut Default::default()).unwrap();
            (roots["PHSP"].clone(), in_use)
        };
        let ((_, a), (staged, b)) = (job(), job());
        a.remove(&em, &[]);
        assert!(missing_payloads(&plan, &staged).is_empty(), "the second job still needs them");
        b.remove(&em, &[]);
        assert!(!staged.exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_build_in_the_source_is_the_one_installed() {
        let d = dir("b");
        put(&d, "PHSP", "27.8.0.13", 100);
        let (em, cat) = (Emitter::new(true), crate::catalog::find("photoshop").unwrap());
        let mut list = crate::verified::List::default();
        let picked = |major, list: &crate::verified::List| staged_build(&em, &d, &cat, major, list).map(|(b, _, _)| b.product_version);
        assert_eq!(picked(None, &list).as_deref(), Some("27.8.0.13"));
        assert_eq!(picked(Some(27), &list).as_deref(), Some("27.8.0.13"));
        assert_eq!(picked(Some(28), &list), None, "--version names another one");
        let blocked = crate::verified::Blocked { build: "27.8.0.13".into(), reason: "x".into(), issue: None };
        list.apps.entry("PHSP".into()).or_default().entry("27.0".into()).or_default().blocked.push(blocked);
        assert_eq!(picked(None, &list), None, "a blocked build is never installed");
        let other = crate::catalog::find("premiere").unwrap();
        assert!(staged_build(&em, &d, &other, None, &list).is_none(), "nothing of Premiere Pro there");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_shared_component_in_the_source_is_used_when_complete_whatever_its_build() {
        let d = dir("c");
        put(&d, "ACR", "27.1.0.5", 50);
        assert!(dependency_in(&d, "ACR", "27.0", "en_US"));
        assert!(dependency_in(&d, "ACR", "", "en_US"));
        assert!(!dependency_in(&d, "ACR", "26.0", "en_US"), "the app names another base version");
        assert!(!dependency_in(&d, "COSY", "27.0", "en_US"));
        fs::write(d.join("ACR/Core.zip"), b"cut short").unwrap();
        assert!(!dependency_in(&d, "ACR", "27.0", "en_US"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_failed_download_leaves_an_existing_package_alone() {
        let d = dir("d");
        put(&d, "PHSP", "27.8.0.13", 100);
        let before = tree(&d);
        assert!(fetch_packages(&Emitter::new(true), &ledger(), &plan_of(&manifest("PHSP", "27.11.0.26", 120)), &d).is_err());
        assert!(tree(&d) == before);
        let _ = fs::remove_dir_all(&d);
    }
}

#[cfg(test)]
mod resume_tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    const SEG: usize = 2 << 20;

    fn data() -> Vec<u8> {
        (0..(5 << 20)).map(|i: usize| ((i * 31 + 7) % 251) as u8).collect()
    }

    fn validation(d: &[u8]) -> Validation {
        let segments = d.chunks(SEG).map(|c| to_hex(&Sha256::digest(c))).collect();
        Validation { segment_size: SEG as u64, segments, md5: false }
    }

    /// Serve `body` on 127.0.0.1; honor `Range: bytes=N-` when `ranges`. Returns the URL and the
    /// Range header of every request ("" when none).
    fn serve(body: Vec<u8>, ranges: bool) -> (String, Arc<Mutex<Vec<String>>>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/pkg.zip", l.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for s in l.incoming().flatten() {
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut range = String::new();
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
                        range = v.trim().trim_end_matches('-').to_string();
                    }
                }
                log.lock().unwrap().push(range.clone());
                let mut s = s;
                let from: usize = if ranges { range.parse().unwrap_or(0) } else { 0 };
                let part = &body[from..];
                let head = if ranges && from > 0 {
                    format!("HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {from}-{}/{}\r\nConnection: close\r\n\r\n", part.len(), body.len() - 1, body.len())
                } else {
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", part.len())
                };
                let _ = s.write_all(head.as_bytes());
                let _ = s.write_all(part);
            }
        });
        (url, seen)
    }

    fn run(url: &str, out: &Path, v: Option<&Validation>, expected: u64) -> Result<()> {
        let em = Emitter::new(true);
        let agent = crate::net::Client::direct();
        let (mut done, mut meter) = (0u64, Meter::new("download"));
        download_one(&em, &agent, url, &BTreeMap::new(), out, v, expected, &mut done, 5 << 20, &mut meter)
    }

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("mudhut-resume-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_kept_part_resumes_after_its_last_verified_segment() {
        let d = data();
        let (url, seen) = serve(d.clone(), true);
        let out = dir("a").join("pkg.zip");
        let mut part = d[..SEG].to_vec();
        part.extend(vec![0xAAu8; 512 << 10]); // a torn second segment
        fs::write(out.with_extension("part"), &part).unwrap();
        run(&url, &out, Some(&validation(&d)), 0).unwrap();
        assert_eq!(fs::read(&out).unwrap(), d);
        assert_eq!(*seen.lock().unwrap(), vec![SEG.to_string()], "one request, from the 2nd segment");
    }

    #[test]
    fn a_server_that_ignores_range_restarts_cleanly() {
        let d = data();
        let (url, seen) = serve(d.clone(), false);
        let out = dir("b").join("pkg.zip");
        fs::write(out.with_extension("part"), &d[..SEG + 100]).unwrap();
        run(&url, &out, Some(&validation(&d)), 0).unwrap();
        assert_eq!(fs::read(&out).unwrap(), d);
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_complete_part_is_finalized_without_a_request() {
        let d = data();
        let (url, seen) = serve(d.clone(), true);
        let out = dir("c").join("pkg.zip");
        fs::write(out.with_extension("part"), &d).unwrap();
        run(&url, &out, Some(&validation(&d)), 0).unwrap();
        assert_eq!(fs::read(&out).unwrap(), d);
        assert!(seen.lock().unwrap().is_empty());
    }

    #[test]
    fn without_hashes_the_size_is_checked() {
        let d = data();
        let (url, _) = serve(d.clone(), true);
        let out = dir("d").join("pkg.zip");
        let e = run(&url, &out, None, (6 << 20) as u64).unwrap_err();
        assert!(format!("{e:#}").contains("the manifest says"), "{e:#}");
        assert!(!out.exists());
        run(&url, &out, None, d.len() as u64).unwrap();
        assert_eq!(fs::read(&out).unwrap(), d);
    }
}
