// SPDX-License-Identifier: Apache-2.0
//! The offline install engine: drive Adobe's own `HDPIM.dll` to install a genuine
//! app into a Neutron prefix, fully decrypted, with no Set-up.exe / WAM / CC-desktop.
//!
//! Orchestration only (no Adobe binary modified, no DRM reimplemented): we set the
//! prefix prerequisites, seed Adobe's Desktop-Common runtime from the public ACCCx
//! `.pima` archives, then run the small 32-bit `hdpim_host.exe`, which `LoadLibrary`s
//! Adobe's shipped `HDPIM.dll` and calls its exported `hdpimInstallProduct`. HDPIM
//! decrypts the payloads and builds `Media_db.db` itself. See
//! `docs/HDPIM_OFFLINE_INSTALL_METHODOLOGY.md`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

use crate::output::Emitter;

/// The in-prefix Windows path to the HDBox HDPIM.dll (seeded by the ACC runtime).
const HDPIM_WIN: &str =
    r"C:\Program Files (x86)\Common Files\Adobe\Adobe Desktop Common\HDBox\HDPIM.dll";

/// Resolved external tools the engine drives.
pub struct Config {
    /// Neutron wine binary (64-bit build; runs the 32-bit hdpim_host via wow64).
    pub wine: PathBuf,
    /// The 32-bit orchestrator that calls HDPIM's install API.
    pub hdpim_host: PathBuf,
    /// The ACCCx `.pima` runtime extractor (Python 3, stdlib only).
    pub extractor: PathBuf,
    /// Records the extracted packages in pim.db the way Adobe's installer does (Python 3, stdlib only).
    pub register: PathBuf,
    /// Staged public ACCCx runtime packages (AAM/ ADC/ ADC64/ …).
    pub accc_packages: PathBuf,
}

/// Discover the engine's tools. `repo_tools` is the dir holding the shipped
/// `hdpim_host.exe` + `extract_accc_runtime.py` (Mud Hut's `tools/`). Wine is taken
/// from `$MUDHUT_WINE`, else the runtime the target `prefix` is stamped for, else whatever
/// `neutron runtime which` reports, else the newest numeric Neutron runtime.
///
/// Pass the target prefix whenever it is known: installing into an existing prefix with
/// a mismatched wine wineboot-clobbers its patched natives.
pub fn discover(repo_tools: &Path, accc_packages: PathBuf, prefix: Option<&Path>) -> Result<Config> {
    let wine = resolve_wine(prefix).context(
        "neutron-wine isn't installed. Run `neutron setup` first (or set $MUDHUT_WINE).",
    )?;
    let hdpim_host = repo_tools.join("hdpim_host.exe");
    let extractor = repo_tools.join("extract_accc_runtime.py");
    let register = repo_tools.join("register_accc_pim.py");
    for (what, p) in [("hdpim_host.exe", &hdpim_host), ("extract_accc_runtime.py", &extractor),
                      ("register_accc_pim.py", &register)] {
        if !p.is_file() {
            bail!("missing {what}: {}", p.display());
        }
    }
    if !accc_packages.is_dir() {
        bail!("ACCCx runtime packages dir not found: {}", accc_packages.display());
    }
    Ok(Config { wine, hdpim_host, extractor, register, accc_packages })
}

/// Ask `neutron runtime which` for the wine the CLI would launch with. None if the CLI is
/// missing, older than that subcommand, or answers with a path that is not there.
///
/// ⛔ Parsed without a JSON dependency: the field is a plain `"wine": "<path>"`. If that output
/// shape ever changes this returns None and resolution falls through to the old behavior, which
/// is the safe direction -- Mud Hut must never fail to install because a helper changed format.
fn neutron_runtime_which() -> Option<PathBuf> {
    let out = Command::new("neutron").args(["--json", "runtime", "which"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let key = "\"wine\": \"";
    let start = text.find(key)? + key.len();
    let end = text[start..].find('"')? + start;
    let p = PathBuf::from(&text[start..end]);
    p.is_file().then_some(p)
}

pub(crate) fn resolve_wine(prefix: Option<&Path>) -> Option<PathBuf> {
    // 1. Explicit override — MUDHUT_WINE, or NEUTRON_WINE (honor whatever the user
    //    already pointed neutron at, so the two agree on one wine).
    for var in ["MUDHUT_WINE", "NEUTRON_WINE"] {
        if let Ok(w) = std::env::var(var) {
            let p = PathBuf::from(w);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    // 2. If we know the target prefix, the ONLY correct answer is the runtime that
    //    prefix is stamped for. Wine reruns its whole wine.inf install whenever the
    //    mtime of <wine>/share/wine/wine.inf differs from <prefix>/.update-timestamp,
    //    and setup_prefix() then runs `wineboot --init` unconditionally — so resolving
    //    any other build reinstalls system32 and reverts the prefix's patched natives.
    if let (Some(home), Some(prefix)) = (&home, prefix) {
        if let Some(p) = runtime_for_prefix(home, prefix) {
            return Some(p);
        }
    }
    // 2b. ⭐ ASK THE NEUTRON CLI. For a NEW prefix (no stamp yet) there is nothing to derive the
    //     runtime from, and "newest installed" is only right by coincidence: it agrees with the
    //     CLI on a machine where the newest runtime is also the pinned one, and disagrees the
    //     moment a newer runtime is installed than the drop pinned. Mud Hut would then stamp a
    //     brand-new prefix for the newer build, and every `neutron launch` would refuse it --
    //     the worst possible first-run experience, raised by the build tester 2026-08-26.
    //     One authority for "which wine does this machine use": the CLI. Ask it.
    //     Best-effort: if `neutron` is absent or too old for `runtime which`, fall through.
    if let Some(w) = neutron_runtime_which() {
        return Some(w);
    }
    // 3. Installed Neutron runtime, newest by NUMERIC version.
    //    ⚠️ This used to be `cands.sort(); cands.pop()` — a lexicographic sort over full
    //    paths, which ranked "neutron-wine-11.10-perf-test" above "neutron-wine-11.10-45"
    //    because "p" > "4". On the dev box that selected a July build marked TEST ONLY,
    //    NEVER SHIP to run against a prefix stamped for 11.10-45.
    //    Non-numeric suffixes (perf-test, gpufix, diag, overhang…) are experiment builds
    //    and are now excluded entirely rather than merely ranked.
    if let Some(home) = &home {
        let base = runtimes_dir(home);
        if let Ok(rd) = std::fs::read_dir(&base) {
            let mut cands: Vec<((u32, u32, u32), PathBuf)> = rd
                .flatten()
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    let v = parse_runtime_version(&name)?;
                    let wine = e.path().join("bin/wine");
                    wine.is_file().then_some((v, wine))
                })
                .collect();
            cands.sort_by(|a, b| a.0.cmp(&b.0));
            if let Some((_, p)) = cands.pop() {
                return Some(p);
            }
        }
    }
    None
}

/// Parse `neutron-wine-<major>.<minor>-<rev>` into a comparable tuple. Returns None for
/// experiment builds whose revision is not purely numeric (`-perf-test`, `-gpufix`,
/// `-13-overhang2`, …) so they can never be auto-selected.
fn parse_runtime_version(dir_name: &str) -> Option<(u32, u32, u32)> {
    let rest = dir_name.strip_prefix("neutron-wine-")?;
    let (ver, rev) = rest.rsplit_once('-')?;
    let (major, minor) = ver.split_once('.')?;
    Some((major.parse().ok()?, minor.parse().ok()?, rev.parse().ok()?))
}

/// Where the Neutron CLI installs runtimes: $XDG_DATA_HOME/neutron/runtimes, else
/// HOME/.local/share/neutron/runtimes (the CLI's NEUTRON_RUNTIMES_DIR, same rule). This was hardcoded to
/// HOME/.local/share until 2026-10-19, so with a non-default XDG_DATA_HOME Mud Hut found no runtime and
/// blocked updates with "This prefix's Neutron runtime is not installed".
fn runtimes_dir(home: &Path) -> PathBuf {
    crate::download::xdg_from(std::env::var_os("XDG_DATA_HOME"), Some(home.as_os_str().to_owned()), ".local/share")
        .unwrap_or_else(|| home.join(".local/share"))
        .join("neutron/runtimes")
}

/// Why this prefix's runtime stamp (`.update-timestamp`) cannot be used, as a sentence for the user; None when it
/// holds a stamp. GitHub Neutron#29: the stamp could not be read, `runtime_for_prefix` returned None, and the user was
/// told "This prefix's Neutron runtime is not installed. Run `neutron update` first" -- which `neutron update` cannot
/// fix (it skips a prefix whose stamp it cannot read). `neutron doctor` names the file, its owner and the fix.
pub(crate) fn stamp_problem(prefix: &Path) -> Option<String> {
    match std::fs::read_to_string(prefix.join(".update-timestamp")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(
            "This prefix has no runtime stamp (.update-timestamp), so Neutron can't tell which runtime it was set up for. \
             Run `neutron doctor` to see what to do."
                .into(),
        ),
        Err(_) => Some(
            "Neutron can't read this prefix's runtime stamp (.update-timestamp). Run `neutron doctor` to see what to do."
                .into(),
        ),
        Ok(raw) if !raw.chars().any(|c| c.is_ascii_digit()) => Some(format!(
            "This prefix's runtime stamp (.update-timestamp) doesn't name a runtime. Run `neutron prefix provision {}` \
             to set it up again.",
            prefix.display()
        )),
        Ok(_) => None,
    }
}

/// The installed runtime whose `share/wine/wine.inf` mtime equals the integer in
/// `<prefix>/.update-timestamp` — i.e. the build this prefix was last booted on.
/// Running any other build against it triggers a full `wine.inf` reinstall.
pub(crate) fn runtime_for_prefix(home: &Path, prefix: &Path) -> Option<PathBuf> {
    // The stamp file is CRLF-terminated; keep digits only.
    let raw = std::fs::read_to_string(prefix.join(".update-timestamp")).ok()?;
    let stamp: u64 = raw.chars().filter(|c| c.is_ascii_digit()).collect::<String>().parse().ok()?;

    for entry in std::fs::read_dir(runtimes_dir(home)).ok()?.flatten() {
        let meta = match std::fs::metadata(entry.path().join("share/wine/wine.inf")) {
            Ok(m) => m,
            Err(_) => continue,
        };
        let secs = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs());
        if secs == Some(stamp) {
            let wine = entry.path().join("bin/wine");
            if wine.is_file() {
                return Some(wine);
            }
        }
    }
    None
}

/// What HDPIM is asked to do. Each verb is one export of `HDPIM.dll` with the same signature
/// `(sessionId, driverInfoXml, callback)`; the host takes the verb as its 4th argument.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    /// `hdpimInstallProduct`: a fresh install, or (HDPIM decides) an upgrade of an older build of
    /// the same product, or a repair of one whose folder was deleted.
    Install,
    /// `hdpimInstallUpdate`: the same pipeline gated on "a product with this SAP code and base
    /// version is installed" (Adobe's own update entry point; package hooks see `update`).
    Update,
    /// `hdpimUnInstallProduct`.
    Uninstall,
}

impl Op {
    pub fn verb(self) -> &'static str {
        match self {
            Op::Install => "install",
            Op::Update => "update",
            Op::Uninstall => "uninstall",
        }
    }
}

/// The state HDPIM's own record must show afterwards. Seeing "All N tasks completed." is not
/// enough on its own: an update whose host died left the OLD exe in place, and the old success
/// test ("the exe exists") reported `ok:true` on an unchanged prefix.
#[derive(Clone, Debug)]
pub struct Expect {
    pub sap: String,
    pub base: String,
    /// Install/update: the BuildVersion hdpim.db must record for (sap, base).
    /// Uninstall: None, and the (sap, base) row must be gone.
    pub build: Option<String>,
    /// A module uninstall (`build` = the installed build): the (sap, base) row must stay at that
    /// build and its `modules` must no longer list this module.
    pub without_module: Option<String>,
    /// Modules the record must list afterwards (`mudhut speech-packs add`: the ones it had and the
    /// new ones). Empty: not checked.
    pub with_modules: Vec<String>,
}

/// Full install: prereqs -> seed runtime -> HDPIM install -> verify. `packages_dir`
/// is the staged product package dir (holds `<SAP>/`, `Driver_core.xml`, deps).
/// `driver_xml` is the DriverInfo to feed HDPIM. Returns the installed exe path.
#[allow(clippy::too_many_arguments)]
pub fn install(
    em: &Emitter,
    cfg: &Config,
    prefix: &Path,
    cat: &crate::catalog::App,
    expect: &Expect,
    driver_xml: &Path,
    packages_dir: &Path,
    dry_run: bool,
) -> Result<PathBuf> {
    if dry_run {
        em.note(&format!(
            "would install {} into {} via HDPIM (prereqs + ACC seed + hdpim_host)",
            cat.name,
            prefix.display()
        ));
        return Ok(prefix.join("drive_c/Program Files/Adobe").join(format!("{} <year>", cat.dir_prefix)));
    }

    // ⛔ FIRST, before touching the prefix at all. This check used to live in
    // run_hdpim, which is after prefix setup -- so a second install into a busy
    // prefix got as far as the VC++ step, whose `wineserver -w` then blocked
    // on the first install's processes and looked like "hanging on vcrun2022".
    // Refusing here names the other install instead of deadlocking behind it.
    clear_orphan_hosts(em, prefix)?;
    refuse_if_busy(prefix)?;

    em.progress("prereqs", 5, "prefix init + Win11 spoof + VC++ runtime");
    setup_prefix(em, cfg, prefix)?;

    em.progress("seed", 25, "ACC runtime (HDBox/HDPIM + ESD engine)");
    seed_runtime(em, cfg, prefix)?;

    em.progress("install", 45, "HDPIM decrypt + install (this takes minutes)");
    run_hdpim(em, cfg, prefix, Op::Install, driver_xml, packages_dir, expect, cat)?;
    let exe = installed_exe_for(prefix, cat, &expect.sap, &expect.base)
        .with_context(|| format!("HDPIM finished, but no installed {} exe was found", cat.name))?;
    em.progress("verify", 95, "checking the decrypted binary");
    verify(&exe)?;
    em.progress("install", 100, "installed");
    Ok(exe)
}

/// Refuse to touch a prefix where an Adobe app, an installer or another program is open.
///
/// 🚨 Every install used to END with a bare `wineserver -k` on the prefix: it killed whatever
/// the user had open there without letting it save, and `-k` discards Adobe's preferences. The
/// kill is gone (installer leftovers are closed by `neutron prefix provision`, which leaves a
/// prefix alone while an app runs); this refusal is the other half, so an install never runs
/// beside an open app in the first place.
/// Take the prefix for the part of a job that changes it. The download before it writes only the
/// cache, so the apps stay usable meanwhile, as with Creative Cloud on Windows; Adobe's installer
/// needs every Adobe app in the prefix closed. Waits for that, saying which apps it waits for (a
/// `waiting` progress event, e.g. "Premiere Pro 26.3 is downloaded. Close Photoshop to finish."),
/// then takes the prefix lock (`neutron launch` refuses from then on) and checks once more under
/// it, since an app can start between the check and the lock. Emits `prefix_lock` {held: true}.
pub fn wait_for_prefix(em: &crate::output::Emitter, lock: &mut crate::state::Lock, prefix: &Path, command: &str, ready: &str) -> Result<()> {
    let mut said = String::new();
    loop {
        let busy = crate::busy::scan(prefix);
        if !busy.blocking() && lock.take_prefix(prefix, command)? {
            if !crate::busy::scan(prefix).blocking() {
                em.event(&serde_json::json!({"event": "prefix_lock", "held": true}), "");
                return Ok(());
            }
            lock.release_prefix();
            continue;
        }
        let msg = if busy.blocking() {
            format!("{ready} Close {} to finish.", crate::busy::name_list(&busy.blocking_names()))
        } else {
            "Waiting for an older Mud Hut that is working on this prefix.".to_string()
        };
        if msg != said {
            em.progress("waiting", 100, &msg);
            said = msg;
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
}

pub fn refuse_if_busy(prefix: &Path) -> Result<()> {
    let busy = crate::busy::scan(prefix);
    if busy.blocking() {
        let names = busy.blocking_names();
        return Err(crate::failure::Failure::new(
            if busy.apps.is_empty() && busy.other.is_empty() { "installer-running" } else { "app-running" },
            crate::failure::EX_RUNNING,
            format!(
                "{} Installing needs every Adobe app in this prefix closed. Nothing was changed.",
                crate::busy::close_first_sentence(&names)
            ),
        )
        .with("prefix_changed", false)
        .with("apps_running", serde_json::json!(names))
        .into());
    }
    Ok(())
}

/// The exe of the (sap, base) product HDPIM just recorded, by the exact folder in its record
/// (`AppLaunch`), so a second year of the same app beside it can never be mistaken for it.
/// Falls back to the catalog lookup when the record names no launch path.
pub fn installed_exe_for(prefix: &Path, cat: &crate::catalog::App, sap: &str, base: &str) -> Option<PathBuf> {
    if let Ok(Some(db)) = crate::hdpimdb::Db::read(prefix) {
        if let Some(p) = db.product(sap, base) {
            if let Some(win) = p.app_launch() {
                if let Some(path) = crate::hdpimdb::win_to_prefix(prefix, &win) {
                    if path.is_file() {
                        return Some(path);
                    }
                }
            }
        }
    }
    find_installed_exe(prefix, cat)
}

/// Find the installed app exe under `Program Files\Adobe\Adobe <app_name> <year>\`.
/// Returns the highest-year match that exists.
/// An `hdpim_host` already running against `prefix`, as (pid, owner pid).
///
/// A second decrypt into the same prefix corrupts the install, and an orphan
/// left by a killed run silently blocks or breaks the next attempt. Neither is
/// detectable from inside our own process, so read /proc.
fn hosts_in_prefix(prefix: &Path) -> Vec<(i32, i32)> {
    let want = format!("WINEPREFIX={}", prefix.display());
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir("/proc") else { return out };
    for e in rd.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else {
            continue;
        };
        let name = std::fs::read_to_string(format!("/proc/{pid}/status"))
            .ok()
            .and_then(|s| s.lines().find(|l| l.starts_with("Name:")).map(|l| l.to_string()))
            .unwrap_or_default();
        if !name.contains("hdpim_host") {
            continue;
        }
        let Ok(env) = std::fs::read(format!("/proc/{pid}/environ")) else { continue };
        if !env.split(|b| *b == 0).any(|v| v == want.as_bytes()) {
            continue;
        }
        let ppid = std::fs::read_to_string(format!("/proc/{pid}/status"))
            .ok()
            .and_then(|s| {
                s.lines()
                    .find(|l| l.starts_with("PPid:"))
                    .and_then(|l| l.split_whitespace().nth(1).and_then(|v| v.parse().ok()))
            })
            .unwrap_or(1);
        out.push((pid, ppid));
    }
    out
}

/// Whether a Mud Hut command line (/proc/<pid>/cmdline, NUL-separated) is an install into `prefix`.
/// Its `--prefix` is compared whole (busy.rs's rule): as a substring, an install into "Adobe 2"
/// also matched "Adobe", and undid an update there. A relative one is relative to that process's
/// folder, not ours, so it is left to the job lock.
fn is_install_into(cmdline: &[u8], prefix: &Path) -> bool {
    let args: Vec<&[u8]> = cmdline.split(|b| *b == 0).collect();
    let literal = prefix.to_string_lossy().trim_end_matches('/').to_string();
    let canon = std::fs::canonicalize(prefix).ok();
    args.contains(&b"install".as_slice())
        && args.iter().enumerate().any(|(i, a)| {
            let value = if *a == b"--prefix" { args.get(i + 1).copied() } else { a.strip_prefix(b"--prefix=") };
            value.is_some_and(|v| v.starts_with(b"/") && crate::busy::same_prefix(v, &literal, canon.as_deref()))
        })
}

/// Refuse to start a second decrypt into a prefix, and clear orphaned ones.
///
/// If the host's owner is a live mudhut, another install is genuinely in flight
/// and starting ours would interleave two decrypts into the same directories —
/// that is refused. If the owner is gone, the host is an orphan from a killed
/// run: it is killed here so it cannot corrupt this install or be mistaken by
/// the user for the one they should not touch.
fn clear_orphan_hosts(em: &Emitter, prefix: &Path) -> Result<()> {
    // Another mudhut install already working on this prefix? Refuse before we
    // touch anything. An hdpim_host only exists during the decrypt, so keying on
    // that alone misses a rival that is still in prereqs -- which is exactly when
    // the collision bites, because the VC++ step's `wineserver -w` then
    // blocks on the other install's wine processes and reports itself as a hung
    // "vcrun2022" step.
    //
    // ⛔ Skip our OWN pid: a cmdline match for the prefix necessarily matches this
    // very process.
    let me = std::process::id() as i32;
    if let Ok(rd) = std::fs::read_dir("/proc") {
        for e in rd.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else {
                continue;
            };
            if pid == me {
                continue;
            }
            let is_mudhut = std::fs::read_to_string(format!("/proc/{pid}/comm"))
                .map(|c| c.trim() == "mudhut")
                .unwrap_or(false);
            if !is_mudhut {
                continue;
            }
            let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) else { continue };
            if is_install_into(&raw, prefix) {
                bail!(
                    "another Mud Hut install (pid {pid}) is already working on this prefix.\n\
                     Two installs into one prefix deadlock each other — each waits for \
                     every process in the prefix to exit, and the other install's will not.\n\
                     Wait for it to finish, or stop it with: kill {pid}"
                );
            }
        }
    }

    for (pid, ppid) in hosts_in_prefix(prefix) {
        let owner_alive = std::fs::read_to_string(format!("/proc/{ppid}/comm"))
            .map(|c| c.trim() == "mudhut")
            .unwrap_or(false);
        if owner_alive {
            bail!(
                "another Mud Hut install is already running into this prefix \
                 (hdpim_host pid {pid}, started by mudhut pid {ppid}).\n\
                 Two decrypts into one prefix corrupt each other. Wait for it to \
                 finish, or stop that install first."
            );
        }
        em.note(&format!(
            "clearing an orphaned installer host from a previous run (pid {pid})"
        ));
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
    Ok(())
}

fn find_installed_exe(prefix: &Path, cat: &crate::catalog::App) -> Option<PathBuf> {
    let adobe = prefix.join("drive_c/Program Files/Adobe");
    // The catalog's folder name, never one built from the display name: "Lightroom
    // (experimental)" installs to "Adobe Lightroom CC", so a name-built prefix made a
    // finished install fail with "no installed exe was found" and skip provisioning.
    let dir_prefix = cat.dir_prefix;

    // The catalog carries the exact executable, because it is NOT derivable from
    // the app name and is not always at the top level: After Effects ships
    // "Support Files/AfterFX.exe", Illustrator sits three levels down. Guessing it
    // (the old code took the last word of the app name) made a finished Premiere
    // look like a timeout, and no depth of top-level search would ever find AE.
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(&adobe)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|d| {
            d.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with(dir_prefix))
                .unwrap_or(false)
        })
        .collect();
    dirs.sort();

    for dir in dirs.iter().rev() {          // newest install dir first ("… 2026")
        let p = dir.join(cat.exe);
        if p.is_file() {
            return Some(p);
        }
        // Adobe has moved this between releases before, so fall back to a bounded
        // search for the same FILE NAME rather than failing on a moved directory.
        if let Some(name) = Path::new(cat.exe).file_name() {
            if let Some(found) = find_named(dir, name, 4) {
                return Some(found);
            }
        }
    }
    None
}

/// Breadth-first search for `name` under `root`, at most `max_depth` levels down.
/// Megabytes written into the app's install directory so far (best-effort).
fn dir_size_mb(prefix: &Path, cat: &crate::catalog::App) -> u64 {
    fn walk(d: &Path, budget: &mut u32) -> u64 {
        if *budget == 0 {
            return 0;
        }
        let mut total = 0;
        let Ok(rd) = std::fs::read_dir(d) else { return 0 };
        for e in rd.flatten() {
            *budget = budget.saturating_sub(1);
            if *budget == 0 {
                break;
            }
            match e.file_type() {
                Ok(t) if t.is_dir() => total += walk(&e.path(), budget),
                Ok(t) if t.is_file() => total += e.metadata().map(|m| m.len()).unwrap_or(0),
                _ => {}
            }
        }
        total
    }
    let adobe = prefix.join("drive_c/Program Files/Adobe");
    let want = cat.dir_prefix;
    let mut budget = 60_000u32;      // bounded: this runs every 10s during install
    std::fs::read_dir(&adobe)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|d| {
            d.file_name().and_then(|n| n.to_str()).map(|n| n.starts_with(want)).unwrap_or(false)
        })
        .map(|d| walk(&d, &mut budget))
        .sum::<u64>()
        / 1_048_576
}

fn find_named(root: &Path, name: &std::ffi::OsStr, max_depth: u32) -> Option<PathBuf> {
    let mut q = std::collections::VecDeque::from([(root.to_path_buf(), 0u32)]);
    let mut seen = 0u32;
    while let Some((dir, depth)) = q.pop_front() {
        let hit = dir.join(name);
        if hit.is_file() {
            return Some(hit);
        }
        if depth >= max_depth || seen > 4096 {
            continue;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            seen += 1;
            if seen > 4096 {
                break;
            }
            if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                q.push_back((e.path(), depth + 1));
            }
        }
    }
    None
}

/// wineboot (mono/gecko dialog suppressed) + Win11 24H2 spoof + Microsoft's components.
pub(crate) fn setup_prefix(em: &Emitter, cfg: &Config, prefix: &Path) -> Result<()> {
    // Init: suppress the interactive Mono/Gecko installer dialog (it blocks headless).
    wine(cfg, prefix, &["wineboot", "--init"])
        .env("WINEDLLOVERRIDES", "mscoree,mshtml=d;winemenubuilder.exe=d")
        .status_ok("wineboot --init")?;

    // Win11 24H2 spoof (HDPIM gates on the OS version; see the methodology doc, step 3).
    let cv = r"HKLM\Software\Microsoft\Windows NT\CurrentVersion";
    let regs: &[(&str, &str, &str)] = &[
        ("CurrentBuild", "REG_SZ", "26100"),
        ("CurrentBuildNumber", "REG_SZ", "26100"),
        ("CurrentVersion", "REG_SZ", "10.0"),
        ("DisplayVersion", "REG_SZ", "24H2"),
        ("ProductName", "REG_SZ", "Windows 11 Pro"),
        ("CurrentMajorVersionNumber", "REG_DWORD", "10"),
    ];
    // BOTH registry views. HDPIM runs in our 32-bit host, and a 32-bit process reads HKLM\Software through
    // Wow6432Node, where wine.inf's Windows 10 values (10.0.19045) stayed: Bridge 2026 (min 10.0.22000) was refused
    // with HDPIM error 190 "Current OS version 10.0.19045 doesn't satisfy OS requirements" (lab, 2026-11-07). On
    // Windows 11 both views carry the same build.
    for view in ["/reg:64", "/reg:32"] {
        for (name, ty, data) in regs {
            wine(cfg, prefix, &["reg", "add", cv, "/v", name, "/t", ty, "/d", data, "/f", view])
                .status_ok("reg add (Win11 spoof)")?;
        }
    }
    // Remove the HKCU Wine version override (else Wine forces build 22000).
    // ⛔ Output to /dev/null, never inherited: on a fresh prefix the value is absent and `reg`
    // says so ON STDOUT, in the system language and the Windows OEM code page. On a French
    // system that line is not UTF-8, it landed in our NDJSON stream, and Collider stopped
    // reading mid-install (GitHub Neutron#11).
    let _ = wine(cfg, prefix, &["reg", "delete", r"HKCU\Software\Wine", "/v", "Version", "/f"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status(); // ok if absent

    // Microsoft's components BEFORE Adobe's installer, which looks for the VC++ runtimes: VC++ 2013
    // and 2015-2022 (Adobe's native C++ needs the real redists; Wine's builtins crash), the UCRT,
    // d3dcompiler_47, GDI+ and the Microsoft core fonts. `neutron prefix provision
    // --microsoft-only` downloads them once from Microsoft, checks them against pinned checksums
    // and runs Microsoft's own VC++ installers, so Mud Hut needs no winetricks.
    //
    // corefonts is NOT cosmetic: CoolType picks the Roman default by PostScript name and throws
    // on Wine's substitutes, so Premiere, After Effects and Media Encoder fail at STARTUP without
    // genuine georgia/verdana/impact/trebuc/times/arial.
    em.progress("prereqs", 15, "Microsoft VC++ runtimes, UCRT, GDI+ and core fonts");
    microsoft_components(cfg, prefix)?;
    // Flush the registry cleanly — but BOUNDED.
    //
    // `wineserver -w` waits for EVERY process in the prefix to exit, and an app the
    // user still has open (or an orphan that outlived its window — Photoshop leaves
    // one, with AdobeIPCBroker beside it) holds it open forever. Measured on a real
    // hang: mudhut in do_wait on `wineserver -w`, blocked on a Photoshop.exe that
    // had been sleeping for 27 minutes after the user closed and force-quit it.
    //
    // The wait is a courtesy (the registry also flushes on its own), so a busy
    // prefix must not stall the install. Time it out and carry on.
    wineserver_wait_bounded(cfg, prefix, Duration::from_secs(20), em);
    Ok(())
}

/// Seed Adobe Desktop Common (HDBox/HDPIM + ESD engine + ADS/IPCBroker) and AdobeApplicationManager
/// (IPC) from the public ACCCx `.pima`, and record them the way Adobe's installer does.
///
/// THREE SETS: AAM, ADC, ADC64. NOT the Creative Cloud desktop app (ACC/ACC64): Collider is the
/// desktop here, and the apps never needed it (Photoshop, Premiere and Lightroom ran without it
/// all along; a prefix Adobe's own installer wrote, ~/.premiere2025, has none). From 2026-09-04 to
/// 2026-10-23 all five sets were laid down; with the app present, a working Adobe Desktop Service
/// starts its helpers (Creative Cloud Helper, CoreSync) in the background.
///
/// RECORDED, not just unzipped: Adobe's installer writes each package and the applets its `.pimx`
/// declares into a pim.db at the set's install path, and Adobe Desktop Service reads them at start.
/// Without them it showed "Adobe Creative Cloud, needed to resolve the problem, is missing or
/// damaged" every time Photoshop launched ("Unable to read CC Version from pim database ... Failed
/// to get applet [Applet Id - NHEX_UIX]. Showing corruption dialog", its log). register_accc_pim.py.
///
/// Both tools are idempotent (absent files only; the same records), so this re-runs safely on a
/// populated prefix: every install and every update does, which also repairs an older prefix.
pub(crate) fn seed_runtime(em: &Emitter, cfg: &Config, prefix: &Path) -> Result<()> {
    const SETS: &str = "AAM,ADC,ADC64";
    let out = Command::new("python3")
        .arg(&cfg.extractor)
        .arg("--packages")
        .arg(&cfg.accc_packages)
        .arg("--prefix")
        .arg(prefix)
        .arg("--sets")
        .arg(SETS)
        .output()
        .context("running extract_accc_runtime.py")?;
    if !out.status.success() {
        bail!("ACC runtime extraction failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    let out = Command::new("python3")
        .arg(&cfg.register)
        .arg("--packages")
        .arg(&cfg.accc_packages)
        .arg("--prefix")
        .arg(prefix)
        .arg("--sets")
        .arg(SETS)
        .output()
        .context("running register_accc_pim.py")?;
    if !out.status.success() {
        bail!("recording Adobe's desktop components failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    em.progress("seed", 40, "runtime staged");
    Ok(())
}

/// The d3d DLLs the installer HOST loads as Wine builtins. HDPIM asks DXGI for the GPU's memory
/// (`HardwareUtils::FetchHardwareSummary`); in a prefix `neutron prefix provision` has finished,
/// DXVK's dxgi is the native one, and with no reachable display it cannot create a Vulkan instance
/// and calls `terminate()`, killing the host mid-install (lab, 2026-10-16). Per process: the app
/// launch path is untouched, and HDPIM only wants an adapter name and a memory figure.
const HOST_DLL_OVERRIDES: &str =
    "mshtml=d;winemenubuilder.exe=d;dxgi,d3d11,d3d10core,d3d9,d3d12,d3d12core=b";

/// The advice about a damaged package. A failed app install or update keeps its download, so a second
/// try would use the same file again.
const DELETE_IT: &str = " Delete the download and try again.";

/// `e` as told once Mud Hut has deleted the download itself.
pub fn told_deleted(e: &anyhow::Error) -> String {
    format!("{e:#}").replace(DELETE_IT, "")
}

/// HDPIM's workflow error codes in plain words (from HDPIM 6.5.0.348's own log strings next to
/// each code, and the lab runs). `op` matters for 130, which means different things.
pub fn workflow_error_meaning(code: u32, op: Op) -> String {
    match code {
        101 => "Adobe's installer could not find the installed version it was asked to change.".into(),
        103 => "Adobe's installer rejected the request Mud Hut gave it (a Mud Hut problem; please report it).".into(),
        106 => "Adobe's installer could not read or write one of its own records in this prefix.".into(),
        107 => "The download folder is missing Adobe's description of the app (Application.json).".into(),
        108 => "Another Adobe installer is already running in this prefix.".into(),
        127 | 162 => format!("A downloaded package could not be unpacked or did not pass Adobe's check.{DELETE_IT}"),
        130 => match op {
            Op::Uninstall => "Adobe's record lists nothing matching to remove, or another installed app \
                              still uses it."
                .into(),
            _ => "This exact build is already installed, so there was nothing to do.".into(),
        },
        135 => "Adobe's record does not list this app as installed, so it cannot be updated in place.".into(),
        139 => "A partial-update package arrived without its file list.".into(),
        176 => "Adobe's installer cannot install to a network location.".into(),
        182 => "A package Adobe lists for this app is missing from the download folder.".into(),
        188 => "This build needs a newer Adobe installer engine than the one Mud Hut uses.".into(),
        _ => format!("Adobe's installer stopped with error {code}."),
    }
}

/// HDPIM's failure line: "Error occurred in <install product|install update|uninstall product|..>
/// workflow with error code N".
fn workflow_error(log: &str) -> Option<u32> {
    let mut rest = log;
    while let Some(i) = rest.find("Error occurred in ") {
        let tail = &rest[i..];
        let line = tail.lines().next().unwrap_or("");
        if let Some(j) = line.find("workflow with error code") {
            let code: String = line[j..].chars().skip_while(|c| !c.is_ascii_digit()).take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(c) = code.parse() {
                return Some(c);
            }
        }
        rest = &tail[1..];
    }
    None
}

/// HDPIM's per-package failure line: "Error occurred in <extract|install|...> of package (...).
/// Error code: 'N'". Not terminal on its own (HDPIM retries), so callers pair it with silence. A
/// later "Completed '<task>' task for Package (...)" for the same package means a retry worked: the
/// error is over.
fn task_error(log: &str) -> Option<u32> {
    let i = log.rfind(" of package (")?;
    let line_start = log[..i].rfind('\n').map(|j| j + 1).unwrap_or(0);
    let line = log[line_start..].lines().next()?;
    if !line.contains("Error occurred in ") {
        return None;
    }
    let package = &log[i + " of package ".len()..];
    let package = &package[..package.find(')')? + 1];
    let done = format!("task for Package {package}");
    if log[i..].lines().any(|l| l.contains("Completed '") && l.contains(&done)) {
        return None;
    }
    let j = line.find("Error code: '")? + "Error code: '".len();
    line[j..].chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse().ok()
}

/// How long Adobe's installer may do nothing at all (no log line, no change in the size of the app
/// folder) before it counts as stuck.
const STALL_LIMIT: Duration = Duration::from_secs(40 * 60);
/// The longest it may run while it is still working. This was 40 minutes in all, which a large app
/// on a slow disk or a USB drive can need: it was stopped half-way, every time.
const HARD_LIMIT: Duration = Duration::from_secs(12 * 3600);

/// Why a running installer is stopped.
#[derive(Debug, PartialEq, Eq)]
enum Stop {
    /// A package failed (HDPIM's code) and nothing has happened since.
    Package(u32),
    /// Nothing happened for [`STALL_LIMIT`], or it ran for [`HARD_LIMIT`].
    Stalled,
}

/// Whether to stop Adobe's installer: `elapsed` since it started, `quiet` since it last did
/// anything, and its log so far.
fn stop_reason(elapsed: Duration, quiet: Duration, log: &str) -> Option<Stop> {
    if let Some(code) = task_error(log) {
        if quiet >= Duration::from_secs(120) {
            return Some(Stop::Package(code));
        }
    }
    (quiet >= STALL_LIMIT || elapsed >= HARD_LIMIT).then_some(Stop::Stalled)
}

/// Wait (bounded) for hdpim.db to show `expect`. HDPIM writes its record as the last task
/// finishes; reading right after the host is stopped can race it by a moment.
fn record_matches(prefix: &Path, expect: &Expect) -> (bool, String) {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut seen;
    loop {
        match crate::hdpimdb::Db::read(prefix) {
            Ok(Some(db)) => {
                let p = db.product(&expect.sap, &expect.base);
                seen = p.and_then(|p| p.build()).map(|b| b.to_string()).unwrap_or_else(|| "no record".into());
                if let (Some(m), Some(p)) = (&expect.without_module, p) {
                    if p.modules().iter().any(|x| x == m) {
                        seen = format!("{seen} with module {m} still recorded");
                    }
                }
                let missing: Vec<&str> = match p {
                    Some(p) => expect.with_modules.iter().filter(|m| !p.modules().contains(m)).map(String::as_str).collect(),
                    None => vec![],
                };
                if !missing.is_empty() {
                    seen = format!("{seen} without module(s) {}", missing.join(", "));
                }
                let module_gone = missing.is_empty() && match (&expect.without_module, p) {
                    (Some(m), Some(p)) => !p.modules().iter().any(|x| x == m),
                    _ => true,
                };
                let ok = match (&expect.build, p) {
                    (Some(want), Some(p)) => module_gone && p.build().map(|b| crate::version::eq(b, want)).unwrap_or(false),
                    (Some(_), None) => false,
                    (None, p) => p.is_none(),
                };
                if ok {
                    return (true, seen);
                }
            }
            Ok(None) => seen = "no database".into(),
            Err(e) => seen = format!("unreadable ({e:#})"),
        }
        if Instant::now() >= deadline {
            return (false, seen);
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// Run the 32-bit host that drives one HDPIM export (`op`) with `driver_xml`, and succeed only
/// when HDPIM says so AND its own record agrees. mshtml disabled so HDPIM's optional HD web-view
/// UI can't crash Wine's mshtml (headless install proceeds). Returns HDPIM's log, kept under
/// `$XDG_CACHE_HOME/mudhut/logs/` (or the caller's `MUDHUT_HDPIM_LOG_DIR`).
#[allow(clippy::too_many_arguments)]
pub fn run_hdpim(
    em: &Emitter,
    cfg: &Config,
    prefix: &Path,
    op: Op,
    driver_xml: &Path,
    cwd: &Path,
    expect: &Expect,
    cat: &crate::catalog::App,
) -> Result<PathBuf> {
    // hdpim_host resolves EsdDirectory relative to its CWD (the driver.xml dir).
    // HDPIM's install runs async and the host otherwise pumps its full wait; we stop
    // it EARLY once HDPIM reports completion, so the CLI doesn't idle for ~30 min.
    let driver_win = to_z_path(driver_xml);
    // Refuse a second decrypt into this prefix; clear an orphan from a killed run.
    clear_orphan_hosts(em, prefix)?;

    let mut cmd = wine(cfg, prefix, &[]);
    cmd.arg(&cfg.hdpim_host)
        .arg(HDPIM_WIN)
        .arg(&driver_win)
        .arg(HARD_LIMIT.as_secs().to_string()) // pump-second ceiling
        .arg(op.verb())
        .arg(&expect.sap) // the host waits for HDPIM to release THIS product's lock
        .current_dir(cwd)
        .env("WINEDLLOVERRIDES", std::env::var("MUDHUT_HOST_DLLOVERRIDES").unwrap_or_else(|_| HOST_DLL_OVERRIDES.into()));
    // Tie the host's life to ours: if Mud Hut is killed, the decrypt must not keep
    // running against a prefix nobody is supervising. Covers SIGKILL of the parent,
    // which no cleanup code of ours could handle.
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    // Capture the host's output to a FILE so we can watch it for HDPIM's own
    // completion signal — and so its chatter never lands in the stdout pipe
    // Collider reads as NDJSON.
    let mut host_log_path = std::env::temp_dir();
    host_log_path.push(format!(
        "mudhut-hdpim-{}-{}.log",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
    ));
    let host_log = std::fs::File::create(&host_log_path)
        .with_context(|| format!("creating {}", host_log_path.display()))?;
    let host_log2 = host_log.try_clone().context("duplicating the host log fd")?;
    cmd.stdout(Stdio::from(host_log)).stderr(Stdio::from(host_log2));

    let mut child = cmd.spawn().context("spawning hdpim_host")?;

    let started = Instant::now();
    let stop = |child: &mut std::process::Child| {
        let _ = child.kill();
        let _ = child.wait();
    };
    let (mut last_seen, mut last_growth) = ((0usize, 0u64), Instant::now());
    loop {
        let exited = child.try_wait().context("polling hdpim_host")?;
        // Read the log AFTER polling, so a completion line written just before the host
        // exited is seen.
        let log = read_log(&host_log_path);
        // Progress is HDPIM's own output, or the app folder changing size (one large package can
        // take minutes without a line); the host's "[host] alive" heartbeat every 10 s is not.
        let mb = dir_size_mb(prefix, cat);
        let seen = (log.matches("HDPIM[").count(), mb);
        if seen != last_seen {
            last_seen = seen;
            last_growth = Instant::now();
        }
        let stop_now = stop_reason(started.elapsed(), last_growth.elapsed(), &log);

        // A package task failed and HDPIM then went quiet. Measured on a corrupted package:
        // four extract retries, "Error occurred in extract of package (...). Error code: '127'",
        // then no workflow error and no further HDPIM output (only the host's heartbeat); the host
        // would have sat out its whole ceiling. Two silent minutes after a task error is the
        // failure.
        if let Some(Stop::Package(code)) = stop_now {
            stop(&mut child);
            wineserver_wait_bounded(cfg, prefix, Duration::from_secs(60), em);
            let kept = kept_log(&host_log_path);
            return Err(crate::failure::Failure::new(
                "installer-error",
                crate::failure::EX_FAIL,
                format!("{} (HDPIM task error {code}){kept}", workflow_error_meaning(code, op)),
            )
            .with("hdpim_error", code)
            .into());
        }

        if let Some(code) = workflow_error(&log) {
            stop(&mut child);
            wineserver_wait_bounded(cfg, prefix, Duration::from_secs(60), em);
            let kept = kept_log(&host_log_path);
            return Err(crate::failure::Failure::new(
                "installer-error",
                crate::failure::EX_FAIL,
                format!("{} (HDPIM workflow error {code}){kept}", workflow_error_meaning(code, op)),
            )
            .with("hdpim_error", code)
            .into());
        }

        // ⛔ DO NOT stop just because the main executable exists.
        //
        // That is what this did, and it shipped a broken install: Photoshop.exe is
        // ONE payload of ~40 and lands early, so killing the host on sight of it
        // terminated HDPIM while it was still laying down the rest of the
        // application directory, Camera Raw, Color, CoreSync and the CC pieces.
        //
        // HDPIM says when it is finished — "All N tasks completed." from its
        // ProgressManager. Use that, and then check its record (below).
        if log.contains("tasks completed.") {
            // ⛔ NOT the end: HDPIM still writes its install record for the product and every
            // dependency, then releases the product lock. Killing the host here cut that record
            // short (2026-10-17: Animate's update failed record-mismatch every time; Photoshop's
            // later dependencies had no record). The host now ends the session itself once HDPIM
            // releases the lock (hdpimTerminateSession waits for HDPIM's threads) -- wait for it.
            em.progress(op.verb(), 90, "Adobe's installer is writing its records");
            let finish_by = Instant::now() + Duration::from_secs(600);
            loop {
                if child.try_wait().context("polling hdpim_host")?.is_some() {
                    break;
                }
                if Instant::now() >= finish_by {
                    em.note("Adobe's installer did not finish its records within 10 minutes; stopping it");
                    stop(&mut child);
                    break;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
            break;
        }

        if let Some(status) = exited {
            // 🚨 The host exited WITHOUT HDPIM reporting completion: it died (a DXVK abort did
            // exactly this, lab 2026-10-16). This branch used to take "the exe exists" as
            // success, and on an update the OLD exe exists, so an unchanged prefix was reported
            // as updated. It is a failure.
            wineserver_wait_bounded(cfg, prefix, Duration::from_secs(60), em);
            let tail: Vec<&str> = log.lines().rev().take(5).collect();
            let kept = kept_log(&host_log_path);
            return Err(crate::failure::Failure::new(
                "installer-died",
                crate::failure::EX_FAIL,
                format!(
                    "Adobe's installer stopped before it finished ({status}).\nLast lines:\n{}{kept}",
                    tail.into_iter().rev().collect::<Vec<_>>().join("\n")
                ),
            )
            .into());
        }
        if stop_now == Some(Stop::Stalled) {
            stop(&mut child);
            wineserver_wait_bounded(cfg, prefix, Duration::from_secs(60), em);
            let tail: Vec<&str> = log.lines().rev().take(5).collect();
            bail!(
                "{}, so Mud Hut stopped it ({}).\nLast lines:\n{}{}",
                if started.elapsed() >= HARD_LIMIT {
                    format!("Adobe's installer was still not finished after {} hours", HARD_LIMIT.as_secs() / 3600)
                } else {
                    format!("Adobe's installer did nothing for {} minutes", STALL_LIMIT.as_secs() / 60)
                },
                op.verb(),
                tail.into_iter().rev().collect::<Vec<_>>().join("\n"),
                kept_log(&host_log_path)
            );
        }
        // Report progress DURING the decrypt. Without this the CLI emitted nothing
        // between "seed" (25%) and "installed" (90%), so Collider's bar sat frozen
        // at 25% for the entire install -- 12+ minutes for After Effects -- and the
        // only reasonable reading was that it had hung. It had not.
        //
        // There is no honest completion percentage available (HDPIM reports none,
        // and expanded size is not derivable from the compressed payloads), so the
        // bar ramps asymptotically toward 85% with elapsed time and never claims to
        // finish, while the MESSAGE carries the real, checkable signal: megabytes
        // written so far and tasks finished.
        let secs = Instant::now().saturating_duration_since(started).as_secs();
        let tasks = log.matches("Completed 'INSTALL' task").count() + log.matches("Completed 'UN-INSTALL' task").count();
        let pct = 25u8 + (60.0 * (1.0 - (-(secs as f64) / 420.0).exp())) as u8;
        em.progress(
            op.verb(),
            pct.min(85),
            &format!(
                "Adobe's installer · {tasks} tasks done · {mb} MB in the app folder · {}m{:02}s elapsed",
                secs / 60,
                secs % 60
            ),
        );
        std::thread::sleep(Duration::from_secs(10));
    }

    // ⛔ NO `wineserver -k` HERE. It used to end every install, killing every process in the
    // prefix (an app the user had open lost its unsaved work, and `-k` discards Adobe's
    // preferences). The host is stopped above; wait (bounded) for the rest of the installer's
    // processes to end on their own. Anything still left is an Adobe helper, which
    // `neutron prefix provision` closes when no app is open.
    wineserver_wait_bounded(cfg, prefix, Duration::from_secs(60), em);

    let (ok, seen) = record_matches(prefix, expect);
    let log_path = keep_log_quietly(&host_log_path);
    if !ok {
        let want = expect.build.clone().unwrap_or_else(|| "no record".into());
        return Err(crate::failure::Failure::new(
            "record-mismatch",
            crate::failure::EX_FAIL,
            format!(
                "Adobe's installer reported that it finished, but its record shows {} {} as {seen} \
                 instead of {want}.\nHDPIM's log: {}",
                expect.sap,
                expect.base,
                log_path.display()
            ),
        )
        .into());
    }
    Ok(log_path)
}

/// Where HDPIM's logs are kept: `$MUDHUT_HDPIM_LOG_DIR` (an update points it into the prefix's
/// own `.mudhut/logs/`), else `$XDG_CACHE_HOME/mudhut/logs/`.
fn log_dir() -> Option<PathBuf> {
    std::env::var_os("MUDHUT_HDPIM_LOG_DIR")
        .map(PathBuf::from)
        .or_else(|| crate::download::xdg_dir("XDG_CACHE_HOME", ".cache").ok().map(|d| d.join("mudhut/logs")))
}

/// Move the host log into [`log_dir`]; returns where it ended up.
fn keep_log_quietly(host_log: &Path) -> PathBuf {
    if let Some(d) = log_dir() {
        if std::fs::create_dir_all(&d).is_ok() {
            let dest = d.join(host_log.file_name().unwrap_or_default());
            if std::fs::copy(host_log, &dest).is_ok() {
                let _ = std::fs::remove_file(host_log);
                return dest;
            }
        }
    }
    host_log.to_path_buf()
}

/// On a failed install, keep HDPIM's log (it names the component and the reason) and return a
/// message with its path and its error lines. The log used to be deleted on every failure, so
/// "workflow error 182" arrived with no way to see which package HDPIM was missing.
/// A log written by Windows programs, as text. ⛔ NOT `read_to_string`: HDPIM writes file names in the
/// Windows code page, and one non-ASCII name made the whole read fail, which `unwrap_or_default`
/// turned into an EMPTY log. German InDesign's "... Zeichen ändern.xml" preset (0xE4) did exactly
/// that: from then on Mud Hut never saw "tasks completed.", and when the installer exited normally it
/// reported "Adobe's installer stopped before it finished" for an install that had worked (2026-10-19).
fn read_log(path: &Path) -> String {
    std::fs::read(path).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default()
}

fn kept_log(host_log: &Path) -> String {
    let log = read_log(host_log);
    let errors: Vec<&str> = log
        .lines()
        .filter(|l| l.contains("rror") || l.contains("not present") || l.contains("failed"))
        .collect();
    let shown = errors[errors.len().saturating_sub(8)..].join("\n");
    let at = keep_log_quietly(host_log);
    format!("\nHDPIM's log: {}\n{}", at.display(), shown)
}

/// The install succeeded only if the app exe is a real decrypted PE (not the ~1 MB
/// encrypted stub) — judge by size + the `MZ` header, per the methodology.
fn verify(exe: &Path) -> Result<()> {
    let meta = std::fs::metadata(exe)
        .with_context(|| format!("installed exe not found: {}", exe.display()))?;
    // ⛔ Do NOT gate on a big size. This floor was 50 MB, calibrated on Photoshop
    // (269 MB) and Premiere (836 MB) -- but After Effects' AfterFX.exe is 5.7 MB
    // (AE is mostly DLLs and plugins), so a perfectly good install would have been
    // rejected as "decrypt likely failed" even once it was found. What actually
    // distinguishes a decrypted binary from an encrypted or truncated payload is
    // that it PARSES as a PE, which is checked below; the floor only needs to
    // exclude a stub.
    if meta.len() < 1_000_000 {
        bail!(
            "installed exe suspiciously small ({} bytes) — decrypt likely failed: {}",
            meta.len(),
            exe.display()
        );
    }
    let mut buf = [0u8; 2];
    use std::io::Read;
    std::fs::File::open(exe)?.read_exact(&mut buf)?;
    if &buf != b"MZ" {
        bail!("installed exe is not a PE (no MZ header): {}", exe.display());
    }
    Ok(())
}

// --- helpers ---------------------------------------------------------------

/// A `wine` Command pre-seeded with the prefix + a quiet debug channel.
pub(crate) fn wine(cfg: &Config, prefix: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(&cfg.wine);
    c.env("WINEPREFIX", prefix)
        // ⛔ Kill winemenubuilder. Left enabled it mirrors the prefix's Start Menu
        // into ~/.local/share/applications/wine/Programs/, and those launchers run
        // BARE `wine` from PATH -- distro wine, not the pinned Neutron runtime. A
        // menu launch through one of them then fires `wineboot -u` and reverts the
        // prefix's patched natives. They also carry
        // the same StartupWMClass as ours, so KDE cannot tell them apart and one can
        // silently take over a dock pin -- which is how a user's pinned Premiere 2025
        // became 2026 after installing the 2026 suite.
        .env("WINEDLLOVERRIDES", "winemenubuilder.exe=d")
        // No "The Wine configuration in ... is being updated" window when this run creates or updates
        // the prefix: Collider and our own progress events say what is happening. Runtime 11.10-152+
        // honors it (Proton's variable); older runtimes ignore it.
        .env("WINEBOOT_HIDE_DIALOG", "1")
        .env("WINEDEBUG", "err-all,fixme-all")
        .env("WAYLAND_DISPLAY", std::env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "wayland-0".into()));
    // args may be a placeholder for the hdpim path (see cmd_hdpim); skip empties.
    for a in args {
        if !a.is_empty() {
            c.arg(a);
        }
    }
    c
}

/// `wineserver -w`, abandoned after `limit`. Best-effort by design: see the call
/// site for why an unbounded wait is a hang waiting to happen.
/// Run `cmd` to completion or kill it after `limit`. Ok(true) = it exited on its
/// own, Ok(false) = it was stopped. For steps that are best-effort and must never
/// be able to hang the install.
/// `neutron prefix provision --microsoft-only <prefix>` with Mud Hut's wine, bounded. Fails the
/// install with the CLI's own reason when a component could not be downloaded or installed.
fn microsoft_components(cfg: &Config, prefix: &Path) -> Result<()> {
    let mut child = Command::new("neutron")
        .args(["--json", "prefix", "provision", "--microsoft-only"])
        .arg(prefix)
        .env("NEUTRON_WINE", &cfg.wine)
        .env("WINEDEBUG", "-all")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("could not run `neutron` (is Neutron set up? run `neutron setup`)")?;
    // ⛔ BOUNDED: Microsoft's installers wait on the prefix's wineserver, and anything else live
    // in the prefix can hold that forever. The JSON result is a few KB, well inside a pipe buffer.
    let deadline = Instant::now() + Duration::from_secs(900);
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("installing the Microsoft components did not finish in 15 minutes. Check that \
                   nothing else is running in this prefix, then try again.");
        }
        std::thread::sleep(Duration::from_millis(250));
    };
    let mut out = String::new();
    if let Some(mut so) = child.stdout.take() {
        use std::io::Read;
        let _ = so.read_to_string(&mut out);
    }
    if status.success() {
        return Ok(());
    }
    let detail = serde_json::from_str::<serde_json::Value>(&out).ok()
        .and_then(|v| v["steps"].as_array().cloned())
        .and_then(|steps| steps.iter()
            .find(|st| st["ok"] == serde_json::Value::Bool(false))
            .map(|st| st["detail"].as_str().unwrap_or("").to_string()))
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| format!("`neutron prefix provision --microsoft-only` exited with {status}"));
    bail!("could not install the Microsoft components: {detail}")
}

pub(crate) fn wineserver_wait_bounded(cfg: &Config, prefix: &Path, limit: Duration, em: &Emitter) {
    let ws = cfg.wine.with_file_name("wineserver");
    let ws = if ws.is_file() { ws } else { cfg.wine.with_file_name("server").join("wineserver") };
    let mut child = match Command::new(ws)
        .arg("-w")
        .env("WINEPREFIX", prefix)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return,
    };
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Err(_) => return,
            Ok(None) => {}
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            em.note(
                "something is still running in this prefix, so the registry flush was skipped \
                 (harmless). If an app is open in it, closing it first avoids this.",
            );
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Map an absolute Linux path to a Wine `Z:` Windows path.
pub(crate) fn to_z_path(p: &Path) -> String {
    debug_assert!(p.is_absolute(), "a relative path has no Z: spelling: {}", p.display());
    format!("Z:{}", p.to_string_lossy().replace('/', "\\"))
}

// Small extension trait so the call sites read cleanly.
trait CommandExt {
    fn status_ok(&mut self, what: &str) -> Result<()>;
}
impl CommandExt for Command {
    fn status_ok(&mut self, what: &str) -> Result<()> {
        // Capture to a FILE, never a pipe.
        //
        // ⛔ `Command::output()` waits for EOF on the child's stdout/stderr, NOT
        // for the child to exit. wineserver is a daemon that outlives the command
        // that started it and inherits its handles, so those pipes never reach EOF
        // and output() blocks forever with the child already reaped as a zombie.
        // Measured: mudhut asleep in poll() on two pipes whose write ends were held
        // by a wineserver alive for 14 minutes. It only bites on the SECOND install
        // into a prefix, where a wineserver from the first one is still up, which is
        // exactly the case a single end-to-end install never reaches.
        //
        // A file has no EOF dependency, `status()` waits only for the child, and as
        // a bonus wine's chatter no longer flows into whatever pipe our own stdout
        // is attached to (Collider reads it as NDJSON).
        let mut log_path = std::env::temp_dir();
        log_path.push(format!(
            "mudhut-{}-{}.log",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let log = std::fs::File::create(&log_path)
            .with_context(|| format!("creating a log file for {what}"))?;
        let log2 = log.try_clone().with_context(|| format!("duplicating the log fd for {what}"))?;

        let st = self
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(log2))
            .status()
            .with_context(|| format!("spawning {what}"))?;

        let text = read_log(&log_path);
        let _ = std::fs::remove_file(&log_path);

        if !st.success() {
            // Wine's real complaint is at the END, after the driver noise.
            let tail: Vec<&str> = text
                .lines()
                .map(str::trim)
                .filter(|l| {
                    !l.is_empty()
                        // emitted on healthy runs too
                        && !l.contains("MESA-EGL")
                        && !l.starts_with("pci id for fd")
                })
                .rev()
                .take(8)
                .collect();
            let tail: Vec<&str> = tail.into_iter().rev().collect();
            if tail.is_empty() {
                bail!("{what} failed ({}) — no error output", st);
            }
            bail!("{what} failed ({}):\n{}", st, tail.join("\n"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workflow_errors_are_found_and_explained() {
        let log = "  HDPIM[30] HDPIM|X :: something\n  HDPIM[60] HDPIM|WorkflowManager :: Error occurred in install update workflow with error code 107 error message Could not find\n";
        assert_eq!(workflow_error(log), Some(107));
        assert_eq!(workflow_error("Error occurred in uninstall product workflow with error code 130 error message x"), Some(130));
        assert_eq!(workflow_error("All 4 tasks completed."), None);
        let t = "  HDPIM[30] HDPIM|ExtractManager :: Cleaning up\n  HDPIM[60] HDPIM|ExtractManager :: Error occurred in extract of package (Name: AdobeAudition26All Version: 26.5.0.82). Error code: '127'\n[host] alive, elapsed 10s / 2400s\n";
        assert_eq!(task_error(t), Some(127));
        assert_eq!(task_error("Completed 'EXTRACT' task for Package (Name: X)"), None);
        // 130 is "nothing to do", never "HDPIM will not install over it".
        let m = workflow_error_meaning(130, Op::Install);
        assert!(m.contains("already installed") && !m.contains("will not install"), "{m}");
        assert!(workflow_error_meaning(107, Op::Update).contains("Application.json"));
        let m = workflow_error_meaning(127, Op::Install);
        assert!(m.ends_with("Adobe's check. Delete the download and try again."), "{m}");
        assert_eq!(told_deleted(&anyhow::anyhow!("{m} (HDPIM task error 127)")), "A downloaded package could not be unpacked or did not pass Adobe's check. (HDPIM task error 127)");
        assert!(workflow_error_meaning(999, Op::Install).contains("999"));
    }

    #[test]
    fn another_install_is_matched_by_its_whole_prefix() {
        let p = Path::new("/x/Adobe");
        for other in ["mudhut\0install\0photoshop\0--prefix\0/x/Adobe 2\0", "mudhut\0install\0photoshop\0--prefix\0/x/Adobe2\0",
                      "mudhut\0install\0photoshop\0--prefix=/x/Adobe 2\0", "mudhut\0install\0photoshop\0--prefix\0/x/Adobe/inner\0",
                      "mudhut\0check-updates\0--prefix\0/x/Adobe\0", "mudhut\0install\0photoshop\0--source\0/x/Adobe\0--prefix\0/x/P\0"] {
            assert!(!is_install_into(other.as_bytes(), p), "{other:?}");
        }
        for same in ["mudhut\0--json\0install\0photoshop\0--prefix\0/x/Adobe\0--dry-run\0", "mudhut\0install\0--prefix=/x/Adobe\0photoshop\0",
                     "mudhut\0install\0photoshop\0--prefix\0/x/Adobe/\0"] {
            assert!(is_install_into(same.as_bytes(), p), "{same:?}");
        }
    }

    const FAILED: &str = "  HDPIM[60] HDPIM|ExtractManager :: Error occurred in extract of package (Name: AdobeAudition26All Version: 26.5.0.82). Error code: '127'\n";

    #[test]
    fn a_slow_installer_is_stopped_only_when_nothing_happens() {
        let (min, s) = (|m: u64| Duration::from_secs(m * 60), Duration::from_secs);
        assert_eq!(stop_reason(min(41), s(10), ""), None, "past 40 minutes and still working");
        assert_eq!(stop_reason(min(300), s(600), ""), None);
        assert_eq!(stop_reason(min(41), min(40), ""), Some(Stop::Stalled), "nothing for 40 minutes");
        assert_eq!(stop_reason(HARD_LIMIT, s(1), ""), Some(Stop::Stalled), "it does end");
    }

    #[test]
    fn a_package_error_counts_only_until_that_package_completes() {
        let (early, quiet) = (Duration::from_secs(600), Duration::from_secs(130));
        assert_eq!(stop_reason(early, quiet, FAILED), Some(Stop::Package(127)));
        assert_eq!(stop_reason(early, Duration::from_secs(30), FAILED), None, "HDPIM may still be retrying");
        let done = |name: &str| format!("{FAILED}  HDPIM[30] HDPIM|TaskManager :: Completed 'EXTRACT' task for Package (Name: {name} Version: 26.5.0.82), Time taken '3' sec \n");
        assert_eq!(stop_reason(early, quiet, &done("AdobeAudition26All")), None, "the retry worked; a big package can be quiet for longer");
        assert_eq!(stop_reason(early, quiet, &done("AdobeAudition26All-Other")), Some(Stop::Package(127)), "another package completing settles nothing");
        // Failed again after completing once: the last error stands.
        assert_eq!(stop_reason(early, quiet, &format!("{}{FAILED}", done("AdobeAudition26All"))), Some(Stop::Package(127)));
    }

    #[test]
    fn z_path_maps_slashes() {
        assert_eq!(to_z_path(Path::new("/home/x/d.xml")), r"Z:\home\x\d.xml");
    }

    // Every catalog app's exe is found where Adobe puts it. Lightroom (experimental) is the
    // case that broke: its folder is "Adobe Lightroom CC", not "Adobe " + its display name.
    #[test]
    fn finds_every_catalog_exe_in_its_own_folder() {
        for cat in crate::catalog::apps() {
            let prefix = std::env::temp_dir().join(format!("mudhut-exe-{}-{}", cat.id, std::process::id()));
            let exe = prefix
                .join("drive_c/Program Files/Adobe")
                .join(format!("{} 2026", cat.dir_prefix))
                .join(cat.exe);
            std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
            std::fs::write(&exe, b"MZ").unwrap();
            assert_eq!(find_installed_exe(&prefix, &cat), Some(exe.clone()), "{}", cat.id);
            let _ = std::fs::remove_dir_all(&prefix);
        }
    }
}

#[cfg(test)]
mod wine_env_tests {
    use super::{wine, Config};
    use std::path::{Path, PathBuf};

    #[test]
    fn every_wine_run_hides_wineboots_update_window() {
        let p = PathBuf::from("/nonexistent");
        let cfg = Config { wine: p.join("wine"), hdpim_host: p.clone(), extractor: p.clone(),
                           register: p.clone(), accc_packages: p.clone() };
        let c = wine(&cfg, Path::new("/tmp/prefix"), &["wineboot", "--init"]);
        let hide = c.get_envs().find(|(k, _)| *k == "WINEBOOT_HIDE_DIALOG").and_then(|(_, v)| v);
        assert_eq!(hide.and_then(|v| v.to_str()), Some("1"));
    }
}

#[cfg(test)]
mod stamp_tests {
    use super::stamp_problem;

    #[test]
    fn each_unusable_stamp_gets_its_own_sentence() {
        let dir = std::env::temp_dir().join(format!("mudhut-stamp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let stamp = dir.join(".update-timestamp");
        assert!(stamp_problem(&dir).unwrap().starts_with("This prefix has no runtime stamp"));
        std::fs::write(&stamp, "disable\r\n").unwrap();
        assert!(stamp_problem(&dir).unwrap().contains("neutron prefix provision"));
        std::fs::write(&stamp, "1792427085\r\n").unwrap();
        assert_eq!(stamp_problem(&dir), None);
        // Unreadable: only meaningful when not running as root (root reads anything).
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stamp, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&stamp).is_err() {
            assert!(stamp_problem(&dir).unwrap().starts_with("Neutron can't read this prefix's runtime stamp"));
        }
        std::fs::set_permissions(&stamp, std::fs::Permissions::from_mode(0o644)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod read_log_tests {
    #[test]
    fn a_code_page_file_name_does_not_empty_the_log() {
        // The bytes HDPIM wrote for German InDesign: "ä" as Windows-1252 0xE4, then the line Mud Hut waits for.
        let p = std::env::temp_dir().join(format!("mudhut-readlog-{}", std::process::id()));
        let mut bytes = b"  HDPIM[10] ...\\GREP\\de_DE\\Farbe von arabischen diakritischen Zeichen ".to_vec();
        bytes.extend_from_slice(b"\xe4ndern.xml\r\n  HDPIM[20] HDPIM|ProgressManager :: All 56 tasks completed.\r\n");
        std::fs::write(&p, &bytes).unwrap();
        assert!(std::fs::read_to_string(&p).is_err(), "the old read failed on this file");
        assert!(super::read_log(&p).contains("tasks completed."));
        let _ = std::fs::remove_file(&p);
    }
}
