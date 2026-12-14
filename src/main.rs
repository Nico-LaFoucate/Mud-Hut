// SPDX-License-Identifier: Apache-2.0
//! Mud Hut — the easy way to install Adobe apps into a Neutron prefix.
//!
//! A non-interactive, idempotent, transactional CLI that sets up the sandbox,
//! ingests the vendor binaries, and provisions the prefix (via `neutron prefix
//! provision`, which also writes the menu launchers). It never translates (that's
//! Neutron's job) and never ships or patches Adobe binaries — orchestration only.
//!
//! Layering: Collider (the GUI), Mud Hut and a terminal all sit above the `neutron`
//! CLI, which provisions and launches prefixes on the neutron-wine runtime. Collider
//! drives this CLI exactly like it drives `neutron`: `mudhut --json <cmd>` streams newline-delimited JSON events, the
//! last of which is the terminal `result`/`error`.

#[macro_use]
mod output;
mod busy;
mod catalog;
mod cinema4d;
mod clock;
mod doctor;
mod download;
mod driver;
mod failure;
mod feed;
mod feedcache;
mod hdpim;
mod hdpimdb;
mod install;
mod inventory;
mod ledger;
mod iso;
mod lang;
mod net;
mod offline;
mod pe;
mod remove;
mod snapshot;
mod source;
mod state;
mod update;
mod updates;
mod verified;
mod version;
mod windows;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand, ValueEnum};

use output::Emitter;

#[derive(Parser)]
#[command(
    name = "mudhut",
    // Includes the commit, so "is the fix in this binary?" is checkable
    // rather than assumed. A -dirty suffix means it matches no commit.
    version = concat!(env!("CARGO_PKG_VERSION"), " build ", env!("MUDHUT_BUILD")),
    about = "Install Adobe apps into a Neutron prefix"
)]
struct Cli {
    /// Emit newline-delimited JSON events on stdout (for Collider / scripting).
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Check host readiness (drivers, 32-bit libs, Neutron runtime, disk).
    Doctor {
        /// Where the install will land, for the free-space check (defaults to $HOME).
        #[arg(long)]
        prefix: Option<PathBuf>,
    },
    /// List installable Adobe apps; with --source, report what's present there.
    Apps {
        /// A Windows install root (drive_c, a mounted C:, or a copied tree), or an
        /// offline package: a dir (`<SAP>/Application.json` payload layout) or a disc
        /// image (`.iso`/`.img`).
        #[arg(long)]
        source: Option<PathBuf>,
    },
    /// Install one app (or the whole suite) into a Neutron prefix.
    Install(InstallArgs),
    /// Show the resolved download ledger (endpoints, apps and their SAP codes).
    Ledger,
    /// Download and verify Adobe's Creative Cloud package (ACCCx) now, instead of on the first
    /// install. `neutron setup` runs this.
    Accc,
    /// Lay down any missing Adobe desktop components in an existing prefix and record them the
    /// way Adobe's installer does (what every install and update also does). Fixes "Adobe
    /// Creative Cloud ... is missing or damaged" in a prefix installed before 0.3.5. Refuses
    /// (exit 3) while any Adobe app runs in the prefix.
    Repair {
        #[arg(long)]
        prefix: PathBuf,
    },
    /// Which Adobe apps a prefix holds, at which build, and how they got there (read-only, no
    /// wine; safe while apps run).
    Inventory {
        /// A prefix to read (repeatable). Echoed exactly as given.
        #[arg(long, required = true)]
        prefix: Vec<String>,
    },
    /// Which Adobe updates exist for the apps in one or more prefixes. Read-only and wine-free
    /// (safe on a timer and beside open apps); offline answers from the cache with exit 0.
    #[command(name = "check-updates")]
    CheckUpdates {
        /// A prefix to check (repeatable). Echoed exactly as given.
        #[arg(long)]
        prefix: Vec<String>,
        /// Every prefix neutron knows (`neutron --json prefix list`).
        #[arg(long)]
        all_prefixes: bool,
        /// Only these apps (repeatable, e.g. --app photoshop).
        #[arg(long)]
        app: Vec<String>,
        /// Reuse Adobe's product list fetched within this long (e.g. 6h, 30m, 1d; 0 = fetch now).
        #[arg(long, default_value = "6h", value_parser = clock::parse_duration)]
        max_age: std::time::Duration,
        /// Fetch Adobe's product list now, whatever its age.
        #[arg(long)]
        refresh: bool,
        /// Never touch the network: answer from what is cached.
        #[arg(long)]
        offline: bool,
        /// Answer at once from what is cached (no network), for a first paint.
        #[arg(long)]
        cached: bool,
    },
    /// Update Adobe apps in a prefix in place (same yearly version), with a rollback copy kept
    /// first. Refuses (exit 3) while any Adobe app runs in the prefix.
    Update {
        /// Apps to update (e.g. photoshop premiere). Or --all.
        apps: Vec<String>,
        #[arg(long)]
        prefix: String,
        /// Every app in the prefix that has an update.
        #[arg(long)]
        all: bool,
        /// The exact build to move to (what check-updates showed), e.g. 26.5.2.5.
        #[arg(long)]
        to: Option<String>,
        /// Allow a build Neutron has not verified yet (after the user confirmed it).
        #[arg(long)]
        allow_unverified: bool,
        /// Do not keep a rollback copy (saves disk space; a failed update then cannot be undone).
        #[arg(long)]
        no_snapshot: bool,
        /// Plan and report what would be downloaded and done, changing nothing.
        #[arg(long)]
        dry_run: bool,
        /// Keep the downloaded packages afterwards.
        #[arg(long)]
        keep_download: bool,
        /// A folder of Adobe packages to reuse instead of downloading them (an offline package,
        /// a kept download; `<SAP>/<package>.zip` layout). Repeatable. Each is checked against
        /// Adobe's checksums first.
        #[arg(long)]
        source: Vec<std::path::PathBuf>,
    },
    /// Put back the version an update replaced (newest update first).
    Rollback {
        #[arg(long)]
        prefix: String,
        /// Only this app's latest update.
        #[arg(long)]
        app: Option<String>,
        /// A specific snapshot (see `mudhut snapshots`).
        #[arg(long)]
        snapshot: Option<String>,
    },
    /// List the rollback copies kept in a prefix; --prune removes them.
    Snapshots {
        #[arg(long)]
        prefix: String,
        /// Remove kept copies (an update cut off half-way keeps its copy regardless).
        #[arg(long)]
        prune: bool,
        /// With --prune: keep this many newest copies per app.
        #[arg(long, default_value_t = 0)]
        keep: usize,
    },
    /// Remove one Adobe app from a prefix with Adobe's own uninstaller, as Creative Cloud does: your
    /// settings, presets and plug-ins stay. Then `neutron prefix provision` removes its menu entry.
    /// Refuses (exit 3) while any Adobe app runs in the prefix. A copy without Adobe's records
    /// (copied from Windows) cannot be removed this way and is left in place.
    ///
    /// `mudhut remove cinema-4d` removes Cinema 4D, which After Effects installs as an add-on:
    /// Maxon Cinema 4D with Maxon's own uninstaller, then the add-on from After Effects with
    /// Adobe's, so updates do not bring it back. After Effects stays.
    Remove {
        /// App id (e.g. mediaencoder; `mudhut apps`), or `cinema-4d`.
        app: String,
        #[arg(long)]
        prefix: PathBuf,
        /// Which version, when more than one is installed: its year (2026), major (26) or build.
        #[arg(long)]
        version: Option<String>,
        /// Report what would be removed, changing nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Resolve + download an app from Adobe (feed -> buildGuid -> manifest -> plan
    /// -> fetch+verify). Without --dest, reports the plan and downloads nothing.
    Download {
        /// App id (e.g. photoshop). See `mudhut ledger` for the list.
        app: String,
        /// Install language to plan for.
        #[arg(long, default_value = "en_US")]
        lang: String,
        /// Download+verify into this dir (preserving Adobe's layout). Omit = plan only.
        #[arg(long)]
        dest: Option<PathBuf>,
        /// Skip non-core packages (e.g. the large AI / Neural-Filter models).
        #[arg(long)]
        core_only: bool,
        /// Only packages whose name contains this substring (selective / testing).
        #[arg(long)]
        only: Option<String>,
        /// Download Adobe's newest build even if Neutron has not tested it yet: the user's informed
        /// choice, as with `install --allow-unverified`. Without it the newest TESTED build is
        /// downloaded; a blocked build never is.
        #[arg(long)]
        allow_unverified: bool,
    },
}

#[derive(Args)]
struct InstallArgs {
    /// App id (e.g. photoshop). Omit and pass --suite to install everything found.
    app: Option<String>,

    /// Install every app discovered in the source.
    #[arg(long)]
    suite: bool,

    /// Ingestion method: `windows` copies an existing install; `download` and
    /// `offline` run Adobe's installer engine. Every method ends with
    /// `neutron prefix provision`.
    #[arg(long, value_enum, default_value_t = Method::Windows)]
    method: Method,

    /// Source path. For `windows`: a Windows install root (drive_c / mounted C: /
    /// copied tree). For `offline`: a package dir (`<SAP>/Application.json` +
    /// payload layout) or a disc image (`.iso`/`.img`), which Mud Hut mounts
    /// read-only; a read-only source works, the driver XML then goes to a scratch
    /// dir with absolute paths. For `download`: optional, packages you already
    /// staged (nothing is downloaded).
    #[arg(long)]
    source: Option<PathBuf>,

    /// Target Neutron prefix (created if absent).
    #[arg(long)]
    prefix: PathBuf,

    /// Plan and report without copying or mutating the prefix.
    #[arg(long)]
    dry_run: bool,

    /// `--method download`: skip the add-on components (Camera Raw, Libraries, CoreSync).
    /// A smaller download for testing; the default installs everything the app lists.
    #[arg(long)]
    minimal: bool,

    /// `--method download`: keep the downloaded packages after a successful install
    /// (default: delete them; they can be tens of GB).
    #[arg(long)]
    keep_download: bool,

    /// `--method download`: install the newest build of this major version (e.g. `28` for
    /// Photoshop 2027) instead of the newest build Adobe offers. A new yearly version installs
    /// beside the old one.
    #[arg(long, value_name = "MAJOR")]
    version: Option<u64>,

    /// Also install the speech-to-text language packs (Premiere Pro and Media Encoder; about
    /// 14.5 GB). Off by default, as in Creative Cloud.
    #[arg(long)]
    speech_packs: bool,

    /// After Effects: also install Cinema 4D (Adobe's "Cinema 4D by Maxon" add-on, which installs
    /// Maxon Cinema 4D; about 1.8 GB). Off by default, as in Creative Cloud, which installs it only
    /// when you tick it. Needed only for the Cineware effect and Cinema 4D layers.
    #[arg(long = "cinema-4d")]
    cinema_4d: bool,

    /// `--method download`/`offline`: the language to install the app in (e.g. `de_DE`). Default:
    /// the desktop's language when Adobe offers the app in it (the closest region otherwise),
    /// else en_US, as Creative Cloud does on Windows.
    #[arg(long, value_name = "LOCALE")]
    lang: Option<String>,

    /// Install Adobe's newest build (of --version, if given) even if Neutron has not tested it yet:
    /// the user's informed choice. Without it the newest TESTED build is installed; a blocked build
    /// never is.
    #[arg(long)]
    allow_unverified: bool,

    /// With --version: after the new version is installed, remove the older versions of the app
    /// with Adobe's own uninstaller. Your settings, presets and plug-ins stay.
    #[arg(long)]
    remove_previous: bool,
}

#[derive(Clone, ValueEnum)]
enum Method {
    /// Copy from an existing Windows install (implemented).
    Windows,
    /// Install genuine from Adobe via HDPIM (decrypt; no Set-up.exe/WAM/CC-desktop).
    /// Downloads the app and its components; `--source` reuses packages you
    /// already staged.
    Download,
    /// Install from a pre-downloaded Adobe offline package — the ESD products
    /// layout (`<SAP>/Application.json` + payload zips). Fully local. Needs
    /// `--source`: the package dir, or a disc image (`.iso`/`.img`) that Mud Hut
    /// mounts read-only.
    Offline,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let em = Emitter::new(cli.json);

    // Reclaim any ISO left mounted by a previous run that was killed before its
    // teardown could run (see iso::sweep_stale — nothing runs on SIGKILL).
    iso::sweep_stale();

    let result = match cli.cmd {
        Cmd::Doctor { prefix } => doctor::run(&em, prefix.as_deref()),
        Cmd::Apps { source } => catalog::cmd_apps(&em, source.as_deref()),
        Cmd::Install(a) => cinema_4d_applies(&a).and_then(|()| ensure_prefix_dir(&a.prefix, a.dry_run)).and_then(|()| match a.method {
            // download has its own decrypt-install engine (HDPIM), not copy-staging.
            Method::Download => {
                let opts = feed::PlanOpts {
                    major: a.version,
                    speech_packs: a.speech_packs,
                    with_modules: with_modules(&a),
                    allow_unverified: a.allow_unverified,
                    remove_previous: a.remove_previous,
                    language: a.lang.clone(),
                    ..Default::default()
                };
                download::install(&em, a.app.as_deref(), a.source.as_deref(), &a.prefix, a.dry_run,
                                  a.minimal, a.keep_download, &opts)
            }
            // windows: acquire (copy discovery) -> stage + provision (shared).
            Method::Windows => windows::acquire(a.source.as_deref(), a.app.as_deref(), a.suite)
                .and_then(|acq| install::run(&em, &a.prefix, acq, a.dry_run)),
            // offline: packages are encrypted -> the same HDPIM engine as download,
            // but resolved fully locally from the staged package (no network).
            Method::Offline => {
                offline::install(&em, a.app.as_deref(), a.source.as_deref(), &a.prefix, a.dry_run, a.lang.as_deref(), &with_modules(&a))
            }
        }),
        Cmd::Ledger => ledger::cmd_ledger(&em),
        Cmd::Inventory { prefix } => inventory::cmd_inventory(&em, &prefix),
        Cmd::Update { apps, prefix, all, to, allow_unverified, no_snapshot, dry_run, keep_download, source } => update::cmd_update(
            &em,
            update::UpdateOpts { prefix, apps, all, to, allow_unverified, no_snapshot, dry_run, keep_download, sources: source },
        ),
        Cmd::Rollback { prefix, app, snapshot } => update::cmd_rollback(&em, &prefix, app.as_deref(), snapshot.as_deref()),
        Cmd::Snapshots { prefix, prune, keep } => update::cmd_snapshots(&em, &prefix, prune, keep),
        Cmd::CheckUpdates { prefix, all_prefixes, app, max_age, refresh, offline, cached } => {
            updates::cmd_check_updates(&em, updates::CheckOpts { prefixes: prefix, all_prefixes, apps: app, max_age, refresh, offline, cached })
        }
        Cmd::Accc => download::prefetch_accc(&em),
        Cmd::Repair { prefix } => update::cmd_repair(&em, &prefix),
        Cmd::Remove { app, prefix, version, dry_run } if cinema4d::is_cinema_4d(&app) => match version {
            // Every Cinema 4D in the prefix goes, with the add-on of every After Effects that has it.
            Some(_) => Err(anyhow::anyhow!("`mudhut remove cinema-4d` takes no --version: it removes Cinema 4D from every After Effects in the prefix. Nothing was changed.")),
            None => cinema4d::cmd_remove(&em, &prefix, dry_run),
        },
        Cmd::Remove { app, prefix, version, dry_run } => remove::cmd_remove(&em, &app, &prefix, version.as_deref(), dry_run),
        Cmd::Download { app, lang, dest, core_only, only, allow_unverified } => {
            feed::cmd_download(&em, &app, &lang, dest.as_deref(), core_only, only.as_deref(), allow_unverified)
        }
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // `{:#}` renders the whole anyhow chain ("context: cause: cause"),
            // not just the outermost context. Without it the actual reason — the
            // OS error, wine's own complaint — is dropped, and Collider shows the
            // user a message with nothing actionable in it.
            match failure::find(&e) {
                Some(f) => {
                    em.error_with(&format!("{e:#}"), &f.event_fields());
                    ExitCode::from(f.exit)
                }
                None => {
                    em.error_with(&format!("{e:#}"), &serde_json::Map::new());
                    ExitCode::FAILURE
                }
            }
        }
    }
}

/// The modules the user asked for beyond the default set (`--cinema-4d`).
fn with_modules(a: &InstallArgs) -> Vec<String> {
    if a.cinema_4d {
        vec![feed::CINEMA_4D_MODULE.to_string()]
    } else {
        vec![]
    }
}

/// `--cinema-4d` is an After Effects add-on: refuse it for another app (or a Windows copy, which
/// copies whatever the Windows install has) instead of ignoring it silently.
fn cinema_4d_applies(a: &InstallArgs) -> anyhow::Result<()> {
    if !a.cinema_4d {
        return Ok(());
    }
    let ae = a.app.as_deref().and_then(catalog::find).is_some_and(|c| c.sap == "AEFT");
    if !ae || matches!(a.method, Method::Windows) {
        anyhow::bail!("--cinema-4d is an After Effects add-on for `--method download` or `--method offline` \
                       (e.g. `mudhut install aftereffects --method download --cinema-4d --prefix ...`)");
    }
    Ok(())
}

/// Make sure the install target exists before ANY method runs.
///
/// Mud Hut's whole job is "produce a working prefix at this path", so the path
/// not existing yet is the NORMAL case, not an error. Wine will create a single
/// missing directory but not its parents, so a nested target (Collider's default
/// is `~/Neutron/Adobe`, and `~/Neutron` does not exist on a clean machine) made
/// `wineboot --init` die with a bare exit 1.
///
/// This lives here, at the dispatch, rather than inside a method: `--method
/// windows` created the prefix on its way to staging while the HDPIM path
/// (download AND offline) never did, and that asymmetry is exactly why the gap
/// survived an end-to-end verification — the runs that exercised it happened to
/// use paths that already existed.
fn ensure_prefix_dir(prefix: &std::path::Path, dry_run: bool) -> anyhow::Result<()> {
    use anyhow::{bail, Context};
    if prefix.exists() {
        if !prefix.is_dir() {
            bail!("--prefix is not a directory: {}", prefix.display());
        }
        return Ok(());
    }
    if dry_run {
        return Ok(()); // a dry run must not touch the filesystem
    }
    std::fs::create_dir_all(prefix)
        .with_context(|| format!("creating the prefix directory {}", prefix.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn download_flag(args: &[&str]) -> bool {
        match Cli::try_parse_from(args).expect("parses").cmd {
            Cmd::Download { allow_unverified, .. } => allow_unverified,
            _ => panic!("not the download command"),
        }
    }

    #[test]
    fn cinema_4d_is_an_after_effects_download_or_offline_flag() {
        let parse = |args: &[&str]| match Cli::try_parse_from(args).expect("parses").cmd {
            Cmd::Install(a) => a,
            _ => panic!("not install"),
        };
        let a = parse(&["mudhut", "install", "aftereffects", "--method", "download", "--prefix", "/p", "--cinema-4d"]);
        assert!(a.cinema_4d && cinema_4d_applies(&a).is_ok());
        assert_eq!(with_modules(&a), vec!["AEFT-maxon"]);
        let off = parse(&["mudhut", "install", "aftereffects", "--method", "download", "--prefix", "/p"]);
        assert!(with_modules(&off).is_empty(), "off by default");
        assert!(cinema_4d_applies(&parse(&["mudhut", "install", "photoshop", "--method", "download", "--prefix", "/p", "--cinema-4d"])).is_err());
        assert!(cinema_4d_applies(&parse(&["mudhut", "install", "aftereffects", "--method", "windows", "--prefix", "/p", "--cinema-4d"])).is_err());
    }

    #[test]
    fn remove_takes_cinema_4d() {
        match Cli::try_parse_from(["mudhut", "remove", "cinema-4d", "--prefix", "/p", "--dry-run"]).expect("parses").cmd {
            Cmd::Remove { app, version: None, dry_run: true, .. } => assert!(cinema4d::is_cinema_4d(&app)),
            _ => panic!("not remove"),
        }
    }

    #[test]
    fn download_takes_allow_unverified_like_install() {
        assert!(download_flag(&["mudhut", "download", "photoshop", "--allow-unverified"]));
        assert!(!download_flag(&["mudhut", "download", "photoshop"]), "the tested build stays the default");
        assert!(download_flag(&["mudhut", "--json", "download", "illustrator", "--dest", "/x", "--allow-unverified"]));
    }
}
