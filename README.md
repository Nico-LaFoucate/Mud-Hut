# Mud Hut

**The easy way to install Adobe apps into [Neutron](https://github.com/Nico-LaFoucate/neutron) prefixes.**

Mud Hut is a small, non-interactive CLI that automates deploying the Adobe
Creative Suite onto Linux. It acquires the app (download it straight from Adobe,
install from an offline package or `.iso`, or copy an existing Windows install), sets
up the prefix, and provisions it to be Neutron-ready (provision also writes the menu
launchers, one per app per prefix) — so the experience is *"run it and it just works."*

It is an **orchestrator only**: it never translates applications (that is
Neutron's job), and it **never ships, modifies or patches Adobe binaries, and never
bypasses licensing**. It drives Adobe's own installer library, and you sign in to your
own Adobe account inside the app.

```
Collider (GUI)    Mud Hut (acquire + install)    terminal
       │                       │                     │
       └───────────────────────┼─────────────────────┘
                               ▼
                neutron CLI (provision, launch)
                               │
                neutron-wine (the Wine runtime)
```

Collider drives Mud Hut exactly as it drives Neutron: `mudhut --json <cmd>`
streams newline-delimited JSON events, the last of which is the terminal
`result` (or `error`).

## Commands

```sh
mudhut doctor                     # check host readiness (drivers, 32-bit libs, Neutron, disk)
mudhut apps [--source DIR]        # list installable apps; with --source, what's present there

# Install genuine from Adobe (downloads product + dependencies, decrypts, installs):
mudhut install <app> --method download --prefix <dir> [--dry-run]

# Install by copying an existing Windows install:
mudhut install <app>  --method windows  --source <C:> --prefix <dir> [--dry-run]
mudhut install --suite --method windows --source <C:> --prefix <dir>

mudhut download <app> [--dest DIR] [--core-only]   # fetch+verify the app's own packages (not an offline package)
mudhut accc                                         # fetch+verify Adobe's Creative Cloud package (ACCCx) now
mudhut repair --prefix <dir>                        # record Adobe's desktop components in a prefix installed before 0.3.5
mudhut ledger                                       # show the resolved Adobe endpoints/apps

# Adobe app updates (Collider runs these for you):
mudhut inventory --prefix <dir>                     # which Adobe apps a prefix holds, at which build
mudhut check-updates --prefix <dir> | --all-prefixes   # newer builds Adobe offers (read-only, safe while apps are open)
mudhut update --prefix <dir> <app>... | --all       # update in place within the yearly version [--to BUILD] [--no-snapshot] [--dry-run]
mudhut rollback --prefix <dir> [--app <app>] [--with-later]  # put back the version an update replaced
mudhut snapshots --prefix <dir>                     # list the rollback copies kept in a prefix
mudhut remove <app> --prefix <dir> [--version <year>]   # remove an app with Adobe's own uninstaller; your settings stay [--dry-run]
mudhut remove cinema-4d --prefix <dir>              # remove Cinema 4D, which After Effects installs as an add-on; After Effects stays [--dry-run]

# Speech to Text languages for Premiere Pro and Media Encoder (about 900 MB each):
mudhut speech-packs --prefix <dir>                  # which packs are installed, and which ones there are
mudhut speech-packs add en pt --prefix <dir>        # add English and Portuguese [--app premiere|mediaencoder] [--version <year>] [--dry-run]
mudhut speech-packs remove pt --prefix <dir>        # remove one with Adobe's own uninstaller

# A new yearly version beside the old one (optionally removing the previous one afterwards, or the one you name):
mudhut install <app> --method download --prefix <dir> --version <major> [--remove-previous[=<year>]]
```

### Speech to Text needs a language pack

Premiere Pro and Media Encoder transcribe speech with a language pack, one per spoken language, 16 in
all. On Windows, Creative Cloud downloads the missing one when Premiere asks for it; without Creative
Cloud nobody answers, and Transcribe stays on empty cards ("Estimated: -"). So `mudhut install
premiere` installs the English pack with Premiere Pro (about 0.9 GB). Media Encoder gets none unless
you ask for one.

```sh
mudhut install premiere --method download --prefix <dir>                                       # with English
mudhut install premiere --method download --speech-pack pt --prefix <dir>                      # English and Portuguese
mudhut install premiere --method download --no-speech-pack --speech-pack pt --prefix <dir>     # only Portuguese
mudhut install premiere --method download --no-speech-pack --prefix <dir>                      # none
mudhut speech-packs add pt --prefix <dir>                                                      # later, to an installed app
```

A language is a code from `mudhut speech-packs --prefix <dir>`, its English name or a locale
(`pt`, `portuguese`, `pt_BR`). Premiere Pro and Media Encoder each have their own packs, and so does
each yearly version. The packs come from Adobe for exactly the build you have; Adobe's installer adds
them once your Adobe apps are closed. `--speech-packs` installs all 16 (about 14.5 GB).

If the pack cannot be downloaded or installed, or does not fit on the disk, Premiere Pro is installed
without it, and Mud Hut says so and shows the command that adds it later. With `--json`,
`speech_packs.reason_code` says why: `network`, `download-failed`, `disk-full`, `install-failed`,
`offline-package`, `not-offered` or `not-installed-with-app`. Updates keep the packs you have and
never add one: `mudhut update` only tells you when Premiere Pro has none. Rolling back an update puts
the earlier packs back (one you added after the update goes away with it), and `mudhut remove
premiere` removes them.

`--method offline` downloads nothing, so it installs the pack only when your package contains it.
`mudhut download premiere` fetches the English pack too (`--no-speech-pack` leaves it out).

After Effects installs leave out Cinema 4D (Adobe's "Cinema 4D by Maxon" add-on, about 1.8 GB),
as Creative Cloud does unless you tick it; `--cinema-4d` adds it. Only the Cineware effect and
Cinema 4D layers need it. Mud Hut 0.3.14 and earlier installed it with every After Effects; an
update keeps it where it is installed. `mudhut remove cinema-4d --prefix <dir>` takes it out: Maxon's
own uninstaller removes Maxon Cinema 4D (run it from your desktop session; it needs a display), then
Adobe's uninstaller removes the add-on from After Effects, so updates do not bring it back.

## Ingestion methods

| Method | Status | Description |
| --- | --- | --- |
| `download` | **implemented** | Install genuine from Adobe's own servers. Resolves the product + its shared dependencies from the product feed, downloads + verifies them, then drives Adobe's own `HDPIM.dll` to decrypt and install (no Set-up.exe, no Creative Cloud desktop). |
| `windows` | **implemented** | Copy from an existing Windows install (drive_c / mounted C: / copied tree). |
| `offline` | **implemented** | Install from a package you already have on disk, with no network at all. Same HDPIM decrypt engine as `download`; manifests are read from the package instead of Adobe's feed. |

### How `--method download` works

`mudhut install photoshop --method download --prefix ~/ps` will:

1. Resolve the latest build + its dependency components from Adobe's product feed.
2. Download every package (product + deps) and verify each 2 MiB segment
   (SHA-256 for the product payloads, MD5 for the small shared deps).
3. Prepare the prefix (Win11 spoof, VC++ runtimes), seed Adobe's Desktop-Common
   runtime from the public ACCCx components and record them the way Adobe's installer
   does (not the Creative Cloud desktop app: Collider takes its place).
4. Drive Adobe's shipped `HDPIM.dll` (`hdpimInstallProduct`) to decrypt the payloads
   and lay down a genuine, unmodified install.
5. `neutron prefix provision` the prefix — which also writes the menu launcher, icon and
   file associations (`neutron-<app>-<prefix>.desktop`; Mud Hut writes none of its own).

The installed app is genuine and unmodified. **You sign in inside the Adobe app, the same as
on Windows** (the app validates against your account via Adobe NGL); Mud Hut never touches your
Adobe account or login. See
[`docs/HDPIM_OFFLINE_INSTALL_METHODOLOGY.md`](docs/HDPIM_OFFLINE_INSTALL_METHODOLOGY.md) for how it works.

### How `--method offline` works

For installing with **no network access**, from a package already on disk:

```sh
mudhut install photoshop --method offline --source ~/mudhut-pkgs/PHSP-27.8-win64 --prefix ~/ps
```

`--source` is a directory in Adobe's ESD products layout — `<SAP>/Application.json`
plus the payload zips, for the product and each dependency. That is what
`mudhut install <app> --method download --keep-download` leaves in
`~/.cache/mudhut/<SAP>-<version>-<platform>/products`, and what a Set-up.exe offline
bundle carries in its `products/` dir (point `--source` at either the products dir or
its parent). `mudhut download --dest` is not enough: it fetches only the app's own
packages, without the `Application.json` manifests or the shared components.
Everything is resolved from the package: no feed, no CDN, no sign-in.

With `--method download`, `--source <dir>` installs the build in that folder and downloads only
what is missing from it, into Mud Hut's cache. Your folder is never changed or deleted.

> #### Installing from an ISO
>
> Point `--source` at the `.iso` file itself — that is all:
>
> ```sh
> mudhut install photoshop --method offline --source ~/Downloads/photoshop.iso --prefix ~/ps
> ```
>
> Mud Hut mounts the image read-only with `udisksctl` (udisks2; no root needed), installs
> straight from it and unmounts it afterwards. An ISO you mounted yourself works too: point
> `--source` at the mount.
>
> The source does **not** need to be writable and nothing is copied. Mud Hut detects
> read-only media and writes its driver XML to a scratch dir, naming the payload
> dirs by absolute path. ✅ Verified against real HDPIM installs (2026-09-03), both
> auto-detected and forced via `MUDHUT_ESD_ABSOLUTE=1`.

Requires [Neutron](https://github.com/Nico-LaFoucate/neutron) and its runtime
(`neutron setup` installs both). The install engine finds Wine via the Neutron runtime
or `$MUDHUT_WINE`.

## Updating Adobe apps

`mudhut update` updates an app within its yearly version (for example Premiere Pro 26.3 → 26.5)
through Adobe's own installer, so preferences, presets, plugins and the Adobe sign-in stay as
they are. Apps copied from a Windows install can be updated too. Every Adobe app in the prefix
must be closed first.

- **Rollback copy.** Before an update, Mud Hut keeps a copy of what it is about to replace and
  puts it back automatically if anything fails; `mudhut rollback` puts it back later. Plug-ins,
  scripts and presets you added to the app's folder since the update stay; what cannot stay in
  place is kept in `<prefix>/.mudhut/kept`, and the command names the folder.
  All Adobe apps in a prefix share one install record, so an app updated later has to go back first:
  `--with-later` does that in one go (each step is checked before the first one), and `mudhut update --all`
  updates those again. An app installed or removed since then stops the rollback. The newest copy per app
  and yearly version is kept. After a rollback, `mudhut update --all` leaves that build out until a
  newer one appears; `mudhut update <app>` installs it.
  `--no-snapshot` skips the copy to save disk space. `mudhut remove` deletes the app's copy with the app.
- **Newest version.** Installs and updates take Adobe's newest build. Neutron publishes a signed list
  ([`ledger/verified.json`](ledger/verified.json)) of builds with a known problem and of the runtime a
  build needs: a build with a known problem is skipped, and asking for it by name gives the reason. If
  the installed build is on that list, `mudhut check-updates` shows the reason and how to go back.

## Installing

`neutron setup` installs Mud Hut for you. To build and install it from source instead:

```sh
./install.sh            # build --release + install + put `mudhut` on PATH
mudhut doctor           # verify the install (wine, tools, host readiness)
```

`install.sh` installs the release binary to `~/.local/share/mudhut/` with its
runtime tools (`tools/hdpim_host.exe`, `tools/extract_accc_runtime.py`)
co-located next to it — the layout the binary resolves first — and symlinks
`~/.local/bin/mudhut` to it. Override the locations with `MUDHUT_INSTALL_DIR` /
`MUDHUT_BIN_DIR`; remove everything with `./install.sh --uninstall`.

Don't point PATH at `target/debug/mudhut` — that only reflects the source after
a manual `cargo build`, so it silently goes stale. `mudhut doctor` confirms the
installed binary can see its tools and a usable wine.

## Developing

```sh
cargo build             # target/debug/mudhut (dev tree; finds ../../tools itself)
cargo test              # unit tests
```

## What Mud Hut sends to Adobe

Mud Hut talks to Adobe's public endpoints anonymously: no account, no cookies, no tokens.
Adobe's product feed requires two client identifiers, which Mud Hut sends:
`X-Api-Key: CC_HD_ESD_1_0` and `X-Adobe-App-Id: accc-hdcore-desktop`. They live in
[`ledger/ledger.json`](ledger/ledger.json).

Everywhere Adobe accepts it, Mud Hut identifies itself honestly as `MudHut/<version>`. The one
exception is Adobe's download CDN: it only serves app packages to Adobe's own installer, so
package downloads use the User-Agent `Adobe Application Manager 2.0`.

The list of builds with a known problem comes from this repository on GitHub
(`raw.githubusercontent.com`), not from Adobe.

## Status

Beta, like the rest of Neutron. See [Neutron's README](https://github.com/Nico-LaFoucate/neutron)
for what has been tested.

## Reporting bugs

Report problems with installing an app on this repository's
[Issues](https://github.com/Nico-LaFoucate/Mud-Hut/issues/new/choose). If an Adobe app misbehaves
while running, report it on
[Neutron's Issues](https://github.com/Nico-LaFoucate/Neutron/issues/new/choose) instead: that is
where launching and running the apps are handled. Questions go to
[Discussions](https://github.com/Nico-LaFoucate/Neutron/discussions). Report security problems
privately: see [`SECURITY.md`](SECURITY.md). To contribute, see [`CONTRIBUTING.md`](CONTRIBUTING.md).

## Support Neutron

Neutron was made for free, and every donation helps keep the project alive and in development.

- [Patreon](https://patreon.com/neutronproject): monthly support
- [Ko-fi](https://ko-fi.com/neutroncollider): one-time or monthly

## License

Mud Hut is licensed under the **Apache License, Version 2.0** (`Apache-2.0`). See
[`LICENSE`](LICENSE) for the full text. Mud Hut contains no Adobe code or assets.

## Disclaimer

Neutron is an independent project by Nico LaFoucate and Ficus Media Group. Adobe and its product
names are trademarks of Adobe Inc. Neutron is not affiliated with or endorsed by Adobe.
