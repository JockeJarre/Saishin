<div align="center">

<img src="saishin_logo.png" alt="Saishin — 最新" width="340" />

# Saishin — 最新

</div>

**Saishin — keep your downloads up to date, automatically**

Saishin is a small Windows/Linux/macOS tool that watches the places you get your files from and keeps them current: **GitHub releases**, **GitHub Actions artifacts** (yes, even from a specific branch, and red builds included if you want them), and **plain web URLs**.

You describe what you want in a simple INI file — one section per source — and pick what to download with a filter like `*windows-x64*`. Saishin fetches, extracts where needed, renames what you tell it to, and can keep old versions around. A run looks like:

```
[saishin]
type = github
owner = JockeJarre
repo = Saishin
filters = *windows-x64*
out = ./downloads/saishin
```

That keeps the release zip in `./downloads/saishin`, untouched; add `extract = *`
and its contents land unpacked beside it.

One thing to know about Actions sources: **GitHub requires a token to list and download artifacts**, even on public repositories. Run `saishin --login` once, paste in a (read-only, public-repo `repo`-free) personal access token, and Saishin stores it — releases and URLs need no token at all.

There's a **GUI** for the everyday case: check all sources at once, browse each artifact's version history in a dropdown, tick the ones you want, download. It doubles as a **config editor** — add, edit and delete sources from the window, and the INI file is saved back *with your comments, order and formatting intact*. No lock-in: everything the GUI does is a plain config file you can edit by hand, and a CLI that fits in a cron job.

![The Saishin GUI: sources, sizes, version dropdowns and the download log](saishin_gui.png)

No accounts, no telemetry, no background service: it's a binary that does its thing and exits.

Feedback, issues and PRs welcome: https://github.com/JockeJarre/Saishin

---

A small cross-platform Rust command line tool that keeps files up to date from
official GitHub releases/actions — or from any other URL — using an INI configuration file.

It runs on **Windows, macOS and Linux** from the same source, downloads release
assets, and can unpack ZIP archives according to per-source rules.

It also handles sources that need a GitHub account: you authenticate **once**, the
token goes into your operating system's secure credential store, and later runs —
including scheduled ones — reuse it without ever prompting again.

---

## Contents

- [Requirements](#requirements)
- [Build and run](#build-and-run)
- [Version and releases](#version-and-releases)
- [Quick start](#quick-start)
- [Authentication](#authentication)
- [Scheduled runs](#scheduled-runs)
- [Configuration reference](#configuration-reference)
- [Archive handling](#archive-handling)
- [Glob patterns](#glob-patterns)
- [Command line options](#command-line-options)
- [Exit codes](#exit-codes)
- [Project layout](#project-layout)
- [Third-party components](#third-party-components)

---

## Requirements

- [Rust toolchain](https://rustup.rs/) (stable). Install via `rustup`, then
  the `cargo` command below just works.

Nothing else on Windows and macOS. There is no dependency on Windows-only APIs
or on platform-specific tooling.

On Linux, the GUI needs system libraries at build time — D-Bus for the
keyring, OpenSSL for HTTPS, EGL/GLX for the renderer:

```bash
sudo apt-get install -y libdbus-1-dev libssl-dev pkg-config \
  libegl1-mesa-dev libgl1-mesa-dev libxkbcommon-dev libxkbcommon-x11-dev
```

Wayland support loads `libwayland` at runtime, so those headers are not needed.

The header of the GUI spells 最新 out as text beside the logo, and the app ships
no CJK font: eframe's system font fallback takes one from the machine. Windows
and macOS have one, on Linux install `fonts-noto-cjk` (Debian, Ubuntu) or
`google-noto-cjk-fonts` (Fedora). A machine without such a font gets the logo on
its own: the word is left out of the header rather than set in boxes.

---

## Build and run

```bash
git clone <this-repo>
cd saishin

cargo build --release
./target/release/saishin-cli --config saishin.ini
```

During development, `cargo run -- --config saishin.ini` builds (debug) and runs
in one step, and `cargo test` runs the test suite.

To target another platform, install its target once and cross-compile:

```bash
# Linux x64 (from any host with the target installed)
rustup target add x86_64-unknown-linux-gnu
cargo build --release --target x86_64-unknown-linux-gnu

# Windows x64
rustup target add x86_64-pc-windows-msvc
cargo build --release --target x86_64-pc-windows-msvc

# macOS arm64
rustup target add aarch64-apple-darwin
cargo build --release --target aarch64-apple-darwin
```

Replace the identifiers with `aarch64-unknown-linux-gnu`, `aarch64-pc-windows-msvc`
or `x86_64-apple-darwin` as needed. Both Windows executables embed
`saishin-png-icon-set/saishin.ico` (see `build.rs`). That .ico is generated
artwork and is not in the repository, so on a fresh checkout generate it first —
`python3 saishin-png-icon-set/make_saishin_ico.py` (needs Pillow) — otherwise
the build warns and produces an executable without an icon. The CI jobs that
ship a binary do generate it, and `scripts/check-icon.ps1` fails the run when
the icon did not end up in the executable.

### The two Windows files

A Windows download is two executables, and the difference is only in how the run
starts:

| File | Started from | What happens |
| --- | --- | --- |
| `saishin.exe` | a shortcut, a double-click, the taskbar | No console window at all. It starts `saishin-cli.exe` in the same directory, reads its text, and puts that report in a message box. |
| `saishin.exe --login` | a terminal | A command with arguments runs in the terminal it was typed in: the program's own transcript, its prompts, its exit code. |
| `saishin-cli.exe` | a terminal, a script, Task Scheduler | Prints as usual, the shell waits for it, the exit code arrives. |

`saishin.exe` exists for one Windows detail. An icon launch of a console program
gets a console, and on a machine whose console host is Windows Terminal that is a
terminal window for a few hundred milliseconds, titled with the exe path, before
the GUI window opens. No call inside the process can stop the host from drawing
it; the PE subsystem is what decides whether a console exists in the first
place. So the launcher is marked as a GUI-subsystem binary, which is also the
binary carrying the icon, and it is std-only, so it starts in milliseconds.

Both files carry their version in their Windows properties, so a downloaded exe
names its build without a terminal being opened: Properties, Version shows the
file version `1.0.0` and the product version `1.0.0 (a1b2c3d-ci)` — the version
from `Cargo.toml` and the commit the build came from, the same two `-V` prints —
beside a description naming which of the two files the window describes. The job
that ships the Windows files fails when an exe carries no icon, or no version of
its own.

What a run through the launcher reports:

- The box is for problems. A headless run's warnings and errors become the box;
  a run with nothing wrong says nothing, exits 0, and gets no box. A progress
  line and a source's log are not something to read in a dialog, so under a
  launcher they stay unprinted — a terminal run's transcript, and a script's or
  scheduled task's log, keep every line.
- A run that opens the GUI window prints nothing at all, warnings and errors
  included: the window is the report, and its lines are readable in the log
  strip at its bottom.
- The exit code is passed through, so watching exit codes changes nothing.

A command with arguments, such as `saishin.exe --login`, is a terminal run, and
Windows gives a GUI-subsystem program no console of its own, so the launcher's
whole job there is to find one. Attached to the prompt the command was typed in,
the program answers in it itself: its full transcript, its token prompt, its exit
code, exactly as `saishin-cli.exe` has always done, and the launcher adds no rule
of its own about the words. Started where there is no prompt, a shortcut, a Run
dialog, Task Scheduler, the command gets a console window of its own, which stays
open after the run so its words can be read and a prompt that asks for something
has a keyboard; when no console can be made, the box says a command prompt is
needed and the exit code is not 0. Nothing ever waits for input nobody can see.

One shell detail to know: `cmd` does not wait for a GUI-subsystem program, so its
prompt comes back while the run is still printing; PowerShell does wait. In a
script, call `saishin-cli.exe`: it prints, and the shell waits for it.

On Linux and macOS there is no console window to avoid, so the program is all
there is, and it is called `saishin-cli` there as well.

---

## Version and releases

The version lives in exactly one place: `version` in `Cargo.toml`. Everything
else is derived from it at build time by `build.rs`.

```bash
./target/release/saishin-cli --version
saishin 1.0.0 (e88e2c3, x86_64-pc-windows-msvc, release)
```

That line names the version from `Cargo.toml`, the commit the binary was built
from (`-dirty` for a tree with uncommitted changes, `-ci` for a CI build), the
target triple and the profile. Nothing has to be kept in sync by hand.

### Every push

`.github/workflows/ci.yml` builds release binaries for Windows, Linux and
macOS, and uploads one artifact per platform, named
`saishin-<version>-<sha>-r<run>-<platform>-<arch>`. Downloading an artifact
gives a zip holding the executables and `saishin.ini.template` - on Windows the
launcher and the program, elsewhere the program alone - and the program's own
`-V` line names the same version and sha. The artifacts are on
the run page under **Artifacts**, which is the quickest way to get a build of a
branch: push, open the run, download. Dependency builds are cached per
`Cargo.lock`, so a push that changes no dependency reuses them.

### Making a release

1. Bump the version, commit it and tag it, in one command:

   ```powershell
   pwsh scripts/release.ps1 1.1.0
   ```

   The script refuses a dirty tree and a malformed version, updates
   `Cargo.toml` and `Cargo.lock`, commits `Release v1.1.0` and tags it
   `v1.1.0`. A prerelease label is allowed too (`1.1.0-rc1`).

2. Publish:

   ```bash
   git push main --follow-tags
   ```

`.github/workflows/release.yml` runs on any `v*` tag. It first checks that the
tag matches the version in `Cargo.toml`, and fails with a message saying so
when it does not, so a binary can never claim a version it is not. Then it
builds all three platforms and publishes a GitHub Release with one bundle per
platform:

```
saishin-1.1.0-x86_64-pc-windows-msvc.zip
saishin-1.1.0-x86_64-unknown-linux-gnu.tar.gz
saishin-1.1.0-aarch64-apple-darwin.tar.gz
```

Each bundle contains the binaries, `saishin.ini.template` and this README. The
release notes are generated from the changes since the last release, and the
new release is marked as the latest.

A published tag can be taken back:

```bash
git tag -d v1.1.0 && git push main :refs/tags/v1.1.0
```

then delete the release on the Releases page and run the script again with
the version you meant.

---

## Quick start

1. Copy the example configuration and edit it:

   ```bash
   cp saishin.ini.template saishin.ini
   ```

2. Check what would happen without downloading anything:

   ```bash
   ./target/release/saishin-cli --config saishin.ini --dry-run
   ```

3. Run it:

   ```bash
   ./target/release/saishin-cli --config saishin.ini
   ```

Start with `--help` for the full option list.

---

## Authentication

Public GitHub releases need no credentials. Sources that are account-gated — a
private repository, or builds published only to signed-in accounts — set
`private = true`, and then a token is required.

The token is a GitHub **personal access token**. Create one at
<https://github.com/settings/tokens>. GitHub offers two shapes, and the difference
matters for a repository you do not control:

| Token | What it can read |
| --- | --- |
| Classic | Every repository your account can see — yours, and everybody else's public ones. This is the one that works everywhere. |
| Fine-grained | Only the repositories it was granted on, with the permissions ticked on it. A repository you do not control cannot be granted to it, so a call to one comes back refused. |

For `type = actions` that works out as: listing the runs and artifacts of a
*public* repository is public data, and saishin reads it without a token when the
token is refused — GitHub answers 60 calls an hour that way, and the log says so —
while **downloading** an artifact always needs a token, and for a repository you do
not control that token has to be a classic one. Its smallest useful scope is
`public_repo`: it covers listing *and* downloading a public repository's build
artifacts, measured against `vpinball/vpinball`, where such a token is handed the
signed download URL. `repo` is only needed on top of it for a private repository.

The form, filled in the way that works for the sources this tool is usually
pointed at:

| Field | Value |
| --- | --- |
| Note | `Saishin downloader` — any name that says what the token is for |
| Expiration | Your choice; `90 days` is GitHub's default. When it lapses, run `--login` again. |
| Select scopes | Tick **`public_repo`** (Access public repositories) — listings and build downloads of every public repository. Tick **`repo`** (Full control of private repositories) as well for a source with `private = true`. Leave the other scopes alone; nothing here reads commit status, deployments, invitations or security events. |

<img src="GitHubToken.png" alt="GitHub's New personal access token (classic) form: Note 'Saishin downloader', Expiration 90 days, and public_repo ticked while repo is not" width="680" />

Then press **Generate token**, copy it — it starts with `ghp_` and is shown once —
and hand it to saishin, which verifies it and stores it:

```bash
./target/release/saishin-cli --login
```

You are prompted once, the token is verified against the GitHub API, and it is then
written to the platform's credential store:

| Platform | Stored in |
| --- | --- |
| Windows | Credential Manager (via the Windows keychain API) |
| macOS | Keychain |
| Linux | Secret Service / GNOME Keyring, KWallet |

Remove it again with:

```bash
./target/release/saishin-cli --logout
```

### Where the token is looked up

In order:

1. Environment variables `SAISHIN_TOKEN`, `GITHUB_TOKEN` or `GH_TOKEN`.
   Useful for CI, where no keyring is available.
2. The OS secure store, as written by `--login`.
3. Otherwise, if any selected source is `private = true`, an interactive prompt.

The token is never written to the INI file, never logged, and never included in a
`.part` file. If you prefer not to use the keyring at all, export `GITHUB_TOKEN`
from your scheduler and `--login` becomes unnecessary.

### When a private repository answers 404

A caller who cannot see a private repository is not told the repository exists:
GitHub answers `404 Not Found`, the same words as for a file that is not there.
The run repeats those words and adds who was asked, which is the part that says
what to change.

| Answer | Who was asked | What to do |
| --- | --- | --- |
| `404` with a token | The token cannot read that repository: no `repo` scope, a fine-grained token without a grant on it, or the token's account is not a collaborator. | Widen the classic token to `repo`, grant the repository to the fine-grained one, or use an account that has access. |
| `404` without a token | Anonymous calls cannot see private repositories at all. | Store a token with `saishin --login`. |
| `403` with a token | The token's account is not a collaborator. | Invite the account, and `--login` with its token. |
| `403` without a token | The machine's anonymous allowance, 60 calls an hour, is spent. | Store a token: it raises the allowance to 5000 calls an hour. |

The scope names are the ones on GitHub's token form. A classic token reads public
repositories with `public_repo` and needs `repo` for a private one. A fine-grained
token reaches only the repositories it was granted on, and a repository you do not
control cannot be granted to it — which is why a personal classic token is what
works for somebody else's private repository.

---

## Scheduled runs

Scheduled runs must never block on a prompt, so pass `--non-interactive`. The tool
will then either reuse the stored token or fail with exit code `3` and a message
telling you to run `--login` once.

```bash
saishin-cli --config /etc/saishin/saishin.ini --non-interactive
```

### Linux (cron)

```cron
17 */6 * * * /usr/local/bin/saishin-cli --config /etc/saishin/saishin.ini --non-interactive >> /var/log/saishin.log 2>&1
```

### Linux (systemd timer)

```ini
# /etc/systemd/system/saishin.service
[Unit]
Description=saishin

[Service]
Type=oneshot
ExecStart=/usr/local/bin/saishin-cli --config /etc/saishin/saishin.ini --non-interactive
```

```ini
# /etc/systemd/system/saishin.timer
[Unit]
Description=Run saishin every six hours

[Timer]
OnCalendar=*-*-* 00/6:17:00
Persistent=true

[Install]
WantedBy=timers.target
```

```bash
systemctl enable --now saishin.timer
```

Headless Linux servers usually have no keyring daemon, and the tool then reports
that no secure store is available and falls back to environment variables. Use
`SAISHIN_TOKEN` in a `EnvironmentFile` on those machines instead of `--login`.

### macOS (launchd)

```xml
<!-- ~/Library/LaunchAgents/com.saishin.plist -->
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN"
  "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>com.saishin</string>
  <key>ProgramArguments</key>
  <array>
    <string>/usr/local/bin/saishin-cli</string>
    <string>--config</string>
    <string>/etc/saishin/saishin.ini</string>
    <string>--non-interactive</string>
  </array>
  <key>StartCalendarInterval</key>
  <dict><key>Hour</key><integer>6</integer></dict>
  <key>StandardOutPath</key>
  <string>/tmp/saishin.log</string>
  <key>StandardErrorPath</key>
  <string>/tmp/saishin.err</string>
</dict>
</plist>
```

### Windows (Task Scheduler)

```powershell
Register-ScheduledTask -TaskName saishin -Action (
  New-ScheduledTaskAction -Execute 'C:\tools\saishin-cli.exe' `
    -Argument '--config C:\saishin\saishin.ini --non-interactive'
) -Trigger (New-ScheduledTaskTrigger -Once -At (Get-Date).AddHours(6) `
    -RepetitionInterval (New-TimeSpan -Hours 6)) -RunLevel Limited
```

Run the interactive `--login` from a normal terminal first, as your user account.
Windows Credential Manager is per-user, so the scheduled task must run as the same
user.

---

## Configuration reference

Every section other than `[general]` is one source. Relative paths resolve against
the directory containing the INI file.

Values are read exactly as they are written: a backslash is a path separator, not
an escape character, so `out = C:\Saishin\tables` names that directory. (Earlier
builds ran the INI reader with escape processing on, which ate the backslash and
turned `C:\Saishin\tables` into `C:Saishinstables`. One backslash is correct; a
doubled `\\` now stays doubled, which Windows also accepts.)

### `[general]`

| Key | Default | Meaning |
| --- | --- | --- |
| `out_dir` | `downloads` | Default download directory for sources without their own `out` |
| `github_api_url` | `https://api.github.com` | API root; override for GitHub Enterprise |
| `keyring_service` | `saishin` | Label used for the token in the secure store |
| `gui` | `off` | Which entry point opens the selection window when the command line says nothing: `off`, `launcher` (the icon's `saishin`, double-clicked), `cli` (a terminal `saishin-cli`) or `always`. `true` is `launcher` and `false` is `off`. `--gui` and `--no-gui` win over this key |
| `close_on_finish` | `false` | `false` keeps the window open when the run ends, on its end state with an **OK** button, so the log strip stays readable. `true` closes the window as soon as the run ends. A run that leaves a half
downloaded file asks about it first, which keeps the window open |
| `releases` | `10` | How many recent releases, or workflow runs, the `--gui` version dropdown offers per artifact, and how far back a source's right-click release menu reaches. A source may override it |

A `[general]` section from an older build may still name `notify`, `sound` and
`sound_player`. Those keys started a desktop toast and a sound player, the two
places a run used a program of its own, and both are gone: a run spawns nothing,
which is also why the line `Sound failed: program not found` cannot come back. A
key with no field is ignored, so an older file loads unchanged.

### Common keys (every source)

| Key | Default | Meaning |
| --- | --- | --- |
| `type` | *(required)* | `github` or `url` |
| `out` | `out_dir` | Download directory for this source |
| `filters` | *(all)* | Comma-separated globs matched against the file name; a glob prefixed with `!` excludes matches. For actions sources every glob also reads with a `*` added, so `*.zip` and `dmdext` both take the artifact `dmdext` (see [`type = actions`](#type--actions)) |
| `changelog` | `false` | Write the release description to `<artifact>.txt` next to each downloaded file (github sources) |
| `version_suffix` | `false` | Rename downloads to `<stem>-<tag><ext>` so same-name artifacts keep one file per version (release tag, or run number for actions) |
| `releases` | `10` | Number of recent releases, or workflow runs, offered in the `--gui` version dropdown; for an actions source also how far back its right-click release menu reaches. Overrides `[general] releases` for this source |

### `type = github`

| Key | Default | Meaning |
| --- | --- | --- |
| `owner` | *(required)* | Repository owner or organisation |
| `repo` | *(required)* | Repository name |
| `tag` | `latest` | `latest`, `prerelease`, `all`, or an exact tag name |
| `private` | `false` | Requires a stored GitHub token |

`tag = latest` picks the most recent non-draft, non-prerelease release, matching
GitHub's own definition. `tag = prerelease` picks the newest prerelease, and an
exact tag name matches only that release. `tag = all` walks every non-draft
release, paginating in batches of 100 up to a cap of 1000 releases.

Downloaded GitHub files have their modification time set to the release publish
date (or the workflow run creation date for action artifacts), so `keep`
retention orders by that date rather than by download time.

### `type = actions`

| Key | Default | Meaning |
| --- | --- | --- |
| `owner` | *(required)* | Repository owner or organisation |
| `repo` | *(required)* | Repository name |
| `workflow` | *(all)* | Only runs of workflows whose name matches this glob: the `name:` at the top of the file (`CI` for `ci.yml`), and for a dispatched run its display title. Only completed, successful runs count |
| `runs` | `10` | How many recent runs of that workflow to walk |

Listing the artifacts of a public repository is public data, and saishin reads it
without a token when the token is refused (see [Authentication](#authentication));
downloading one always needs a token, and for a repository you do not control that
has to be a classic token — `public_repo` is the smallest scope that works (see
[Authentication](#authentication)). Each run contributes its artifacts; `filters`
match the **artifact name**, and the downloaded file is
that name plus `.zip` when it does not already end in `.zip` — GitHub hands out an
artifact as a zip named after it. Because the name and the file differ by that
extension, each pattern of an actions source is also read with a `*` added to it,
so `*.zip` matches the artifact `dmdext` (it arrives as `dmdext.zip`) and a `!`
pattern excludes on both sides of the extension. Expired artifacts are skipped.
The timestamp a file's freshness is judged by is the run's creation date.

```ini
[saishin_builds]
type = actions
owner = JockeJarre
repo = Saishin
workflow = CI
filters = *windows-x64*
out = ./builds/actions
```

### `type = url`

| Key | Default | Meaning |
| --- | --- | --- |
| `urls` | *(required)* | Comma-separated list of absolute URLs |

The file name is taken from the last segment of the URL path. These downloads are
compared with the server's reported content length, so a changed file is fetched
without needing `--force`.

### Lists

`filters`, `urls` and `extract` take comma-separated values on a single line:

```ini
filters = *.vpt, *.vpin, Tables/*
```

The INI parser collapses repeated keys to the last value, which is why lists are
written as one comma-separated line rather than repeated.

---

## Archive handling

`.zip` and `.vpt` files are treated as archives. Extraction happens only when a
source sets `extract`, so a source never unpacks anything by accident.

| Key | Default | Meaning |
| --- | --- | --- |
| `extract` | *(none)* | Comma-separated globs of entries to extract. Extraction is skipped entirely when absent |
| `extract_to` | `<out>/<section>` | Destination directory for the unpacked files. A relative path is taken from the folder holding the ini file, an absolute path is used as it stands |
| `strip_prefix` | `0` | Number of leading path segments to drop. Use `1` for archives that wrap everything in one folder |
| `extract_as` | *(none)* | Comma-separated `glob -> name` pairs: the entries a glob matches are written under a chosen name, or into a chosen directory, instead of the name they have in the archive |
| `overwrite` | `false` | Replace files that already exist. Otherwise existing files are left alone |
| `keep_zip` | `true` | Set to `false` to delete the archive once extraction finished |

Extraction is always safe against path traversal: entries that would escape the
destination directory, or that carry a `..` segment, are refused and reported as
warnings. `extract_as` targets are read from your own ini file, so an entry is
never moved by the archive's contents; a `..` in a target is refused as a
configuration error.

Example — drop the wrapper folder and keep only the tables:

```ini
[territory_tables]
type = github
owner = vpinball
repo = vpin-mame-tables
filters = *.vpt
out = ./downloads/tables
extract = *.vpt
extract_to = ./tables
strip_prefix = 1
overwrite = true
keep_zip = false
```

`--force` makes `--overwrite` unnecessary; it overrides both the download and the
extraction step.

### Naming and placing the extracted files

`extract_as` gives a matching entry a name and a place of your own choosing. Each
item is a glob, an arrow (`->` or `=>`) and where to write it, and the items are
comma-separated like every other list:

```ini
extract = *.exe, *.dll, docs/*
extract_to = ./tools
extract_as = *.exe -> bin/mytool.exe, docs/README* -> README.txt
```

- The glob is matched against the same path `extract` matches, that is the entry
  path **after** `strip_prefix` has dropped its leading segments. The same
  wildcards apply, and a pattern with no `/` also matches the bare file name.
- A name with no leading `/` is taken relative to `extract_to`, so it may open
  subdirectories (`bin/mytool.exe`). Backslashes work as they do anywhere else
  in the file.
- A name that is an **absolute path** is used as it stands, so a source can fill
  a folder that has nothing to do with `extract_to`:

  ```ini
  extract_as = *.vpt -> D:/VPinball/Tables/
  extract_as = pinball.vpt -> /home/user/VPinball/pinball.vpt
  ```

  On Windows a drive letter (`D:/…`, `D:\…`) makes a path absolute, and on
  macOS and Linux a leading `/` does. A drive-letter path is refused on
  macOS and Linux, where it names nothing.
- A name ending in a separator is a **directory**: every entry the glob matches
  is written inside it, under the path `extract` matched it by — so
  `strip_prefix` decides how deep inside it lands. One rule thus moves a whole
  folder, and the entries cannot collide because they keep the names that
  already tell them apart. Without the trailing separator a name is one file,
  unless a directory of that name already exists, which is what a table
  collection looks like. Write the separator as `/`: an ini file reads a
  trailing `\` as a line continuation. `D:/VPinball/Tables/` and
  `D:\VPinball\Tables` both fill the folder, the second one because it is
  standing there.
- The rules are checked in order and the first match wins. An entry no rule
  matches keeps the name it has in the archive, so a list renames only what it
  names.
- A name with a `..` segment is refused as a configuration error, and so is an
  item with no arrow.
- One name matched by two rules, and one name two entries are renamed to, are
  both said out loud: the first rule wins, and of two entries the one extracted
  last is the one that stays.

The usual use is an archive whose file names carry a version, a platform or a
wrapper folder, where a fixed name is what the shortcut, the script or the
scheduled task wants:

```ini
[tools]
type = github
owner = someowner
repo = sometools
filters = *-windows-x64.zip
out = ./downloads/tools
extract = *.exe
extract_to = ./tools
strip_prefix = 1
extract_as = *.exe -> bin/mytool.exe
overwrite = true
keep_zip = false
```

The other usual use is a collection that lives in a fixed folder, such as a
pinball table set the front end reads: one rule, a directory target, and the
tables arrive under the names that tell them apart:

```ini
[territory_tables]
type = github
owner = vpinball
repo = vpin-mame-tables
filters = *.vpt
out = ./downloads/tables
extract = *.vpt
strip_prefix = 1
extract_as = *.vpt -> D:/VPinball/Tables/
overwrite = true
keep_zip = false
```

---

## Glob patterns

Filters, `extract` and the patterns of `extract_as` accept these wildcards:

| Pattern | Matches |
| --- | --- |
| `*` | Any run of characters except `/` |
| `?` | Exactly one character except `/` |
| `**` | Any run of characters including `/` |

A pattern with no `/` is matched against the whole path and against the file name
alone, so `*.vpt` catches tables nested at any depth. Patterns containing `/` are
always matched against the full path.

Matching is case-insensitive on Windows and macOS and case-sensitive on Linux,
following normal filesystem expectations.

---

## Command line options

```
saishin [saishin.ini] [options]
```

| Option | Effect |
| --- | --- |
| `-c`, `--config <path>` | Configuration file. Defaults to `./saishin.ini`, then next to the executable |
| `-s`, `--source <name>` | Run only this source. Repeatable |
| `--dry-run` | Report what would be downloaded and extracted, download nothing |
| `-f`, `--force` | Re-download and overwrite even when a file is already current |
| `--non-interactive` | Never prompt. Fail with exit code `3` if credentials are missing |
| `--login` | Prompt for a token, verify it, store it, then exit |
| `--logout` | Remove the stored token, then exit |
| `--gui` | Open the selection window, with no console output. A terminal run is headless without it, whatever `gui` says |
| `--no-gui` | Run headless, ignoring the `gui` key |
| `-q`, `--quiet` | Suppress progress and informational output |
| `-V`, `--version` | Print the version, commit, target and profile, then exit |
| `-h`, `--help` | Show usage |

The configuration path may also be given positionally, as in
`saishin-cli saishin.ini`. The default name is `saishin.ini`, the name of the
template in the download. A file still called `config.ini` from the earlier
examples works when it is passed with `--config`.

### GUI selection

```bash
./target/release/saishin-cli --config saishin.ini --gui
```

Instead of downloading every new artifact, `--gui` opens a window listing the
new artifacts — each with a checkbox (checked by default), a hyperlink to its
GitHub release, workflow run, or source page, and its size. Uncheck the ones
you do not want, then press **Download selected**. **Cancel** aborts the run;
**Select all** / **Select none** reset the checkboxes. Only the checked
artifacts are downloaded; the rest of the run (changelogs, archive handling)
proceeds as usual. The window needs a display server, so use
the plain CLI mode for headless scheduled runs.

The same front end can be chosen in the configuration, which is what a desktop
shortcut wants:

```ini
[general]
gui = launcher
```

The key names the **entry point** that gets the window, because the two want
opposite things: a `saishin-cli` typed into a terminal wants its transcript, and a
double-click of the icon wants a window without a console in front of it. A
program started by the icon's launcher (`saishin`, `saishin.exe`) is recognised by
the environment variable that launcher sets for its child, so the key can tell the
two apart:

| `gui` | terminal `saishin-cli` | double-clicked `saishin` |
| --- | --- | --- |
| `off` (the default, `false`) | headless | headless, report in a box |
| `launcher` (`true`) | **headless** | window |
| `cli` | window | headless, report in a box |
| `always` | window | window |

The words `never` for `off`, `terminal` for `cli` and `both` for `always` are
accepted too. The launcher run that stays headless is the one whose text the
launcher puts in a box, which is how a scheduled double-click reports a problem.

A switch on the command line wins over the key, so the same configuration still
runs headless for one-off terminal work with `--no-gui`, and `--gui` opens the
window for a configuration that is headless by default.

A GUI run keeps the console out of it: the window carries the report, so nothing
is printed. That is not cosmetic. An exe of this kind is a console-subsystem
program, so launching it from a shortcut gives it a console, and text in that
console is what keeps a command window standing beside the selection window. The
console is released as the window opens, and the run starts no program of its
own: nothing that can pop a window behind the window, and nothing that answers
"program not found". Started from a terminal, `--gui`
therefore prints nothing while the window is open; `--no-gui` is the run that
writes text. A configuration that fails before any window can open still prints,
because then the console is the only report there is - and when even that
console closes with the process, which is what launching the exe from a shortcut
gives, the same words arrive in a box on the desktop.

A window run that finds a source needing a token, with none stored and no console
to type into, asks in a box: which sources are waiting, where to make the token
and which scopes to tick, and what each answer does. **Yes** opens a command
prompt running `--login`, waits for that window to be closed — the token is
pasted there once — and this run then reads it from the credential store. **No**
runs on without a token, which lists a public repository and stops at its
downloads, and the strip says so. A window started from a terminal keeps the
console prompt it has, and a scheduled run with `--non-interactive` is answered
neither way: it fails with exit code `3`, the way a scheduled run has to.

The window opens as soon as the configuration and the token are settled, before
the sources are asked: a run of several sources takes seconds, and the window
shows **Checking sources...** with a spinner while they answer, and **Cancel**
ends it. The strip at the bottom is the run's text, the same lines a console run
prints — the token's provenance, which source was asked and what it offered, the
download lines with their progress, the warnings, the errors. A window run keeps
all of those in the strip and prints none of them, which is why a window run is
never followed by a box. Closed, the strip is one line: the newest line short
enough to read whole, since a path cut at the window's edge says nothing — a line
that is cut gives its whole text on hover. Open, the strip is a list that follows
the newest line, and its text can be selected and copied.
The download list says what each row is doing by how its mark is drawn, and by
nothing else: a spinning circle is a transfer, a turning amber square an archive
being unpacked, a green check a finished file, a grey ring a row a cancel stopped
mid-transfer. A row's file name keeps its ends and loses its middle to an
ellipsis, because a row that wraps puts its mark beside its own second line, and
a cut name gives its whole text on hover. The list is the run's work, so it stays
on screen when the run ends, under the answer - a mark that turns over a run that
has ended would say the run is still going.

Because a GUI run's words live in that strip, the window stays open when the run
ends — **Done**, **Cancelled** or **Failed** — with an **OK** button to end it,
and the button has the keys, so Enter and Space press it; `close_on_finish =
true` gives the older habit of closing at once. A run **Cancelled** mid-transfer
lists the half downloaded files and asks: **Keep** leaves them where they are, so
the next run continues them, and **Delete** removes them. **Resume** starts the
same rows again from where they stopped — the pieces on disk are what a transfer
continues from — which is the answer **Keep** and the download again in one
press; a finished run has nothing to resume, and a window that never started a
download has no such button to offer. **Delete** takes that answer away along
with the files: the window goes back to the rows, their boxes as the last run
left them, ready to start the pick over. The question outranks `close_on_finish`,
because a window that closes itself cannot ask.

### Picking an older version

The **version** column holds a dropdown over the last `releases` releases of an
artifact — release tags for `type = github`, and for `type = actions` its recent
workflow runs *and* the releases of its repository, newest first. Rows still
show only artifacts that are new; the dropdown is how you deliberately download
an older version of one of them.

Versions are matched across releases by name with the version, the build number
and the commit removed, so a project that names its assets
`dmdext-v2.5.0-x64.zip` groups with its own `dmdext-v2.4.0-x64.zip`. The tokens
that tell artifacts apart — architecture, variant, extension — are kept, so the
x64 and the x86 build never end up in one dropdown.

One release, or one workflow run, usually carries several files. Rows offering
exactly the same versions share a single dropdown, drawn on the first of them;
the other rows show the version as a label. Picking a version switches every
row of the group, so their size, destination file, download URL and hyperlink
all follow the selection. Dropdown entries name the file next to the version
whenever the names differ, so a pick is never a guess. Plain `url` sources have
no versions and show the file name as a label.

The window lists versions only for the artifacts it already knows about, so
the extra GitHub calls are made on this path alone: the newest `releases`
releases, or `releases` workflow runs with their artifacts **and** the newest
`releases` releases of the repository, fetched while the list is being built.
CLI runs never make them.

### Right-clicking a source's releases

The version dropdown only reaches an artifact the list already carries a row
for, and a row appears only for a file that is new. Right-click the **source**
cell of a row — the whole cell answers, not only the drawn name — or the line of
a source in the "no new artifacts" list, and a menu lists the recent releases of
that source's repository, newest first, with the number of the source's files
each release carries. Picking one makes that release the source's rows: every
row of the source whose artifact the release published is switched to that
release's asset, and an asset of the release that was up to date — so never
became a row — is added as one, checked. The rows of other sources are left
alone.

A source that reported nothing new is the case the menu was built for: its
repository's releases are in the version groups even when none of them became a
row. The menu is built from what the version dropdown already fetched, so it
needs no calls of its own. Every source naming a repository answers a
right-click, so both `type = github` and `type = actions` sections have a menu —
a github source is the common one that reports nothing new, because its newest
release is already on disk. A source whose repository published no release in
the `releases` window gets no menu, and a `type = url` section gets none: it
names no repository.

Pressing a source's name opens its repository's page in the browser, in the
table and in the "no new artifacts" list alike, and a file's hyperlink opens the
page of the release, workflow run, or source page that file came from. A
`type = url` section names no repository, so its source name opens nothing.

The source's `filters` decide which of a release's assets the source's rows can
offer, widened by a `*` at the end of every pattern: `dmdext` takes the asset
`dmdext.zip`, and a `!` exclusion widens the same way so it stays as sharp as
the include beside it. A pattern is read against an asset's published name, so
a filter of `*.zip` is not widened into a `notes.txt` asset. A workflow
*artifact* is the other half of an actions source, and it is read on both sides
of the `.zip` GitHub's artifact zip adds: `*.zip` takes the artifact `dmdext`,
which arrives as `dmdext.zip`. The widening applies to an actions source's rows
everywhere, not only in the menu.

An older version's file lands at the destination the source's keys give it,
which is usually the name a newer version's file already occupies. A row a pick
moved — from the release menu or from the dropdown — is therefore told to
replace what sits at its destination: naming the version to download is the
reason for putting that version's bytes there, and the file already there, of
the right size, is one a plain download calls up to date and skips. The rule
belongs to the rows the pick moved and to nothing else. A row left on the
version it showed keeps the skip, which is what lets a stopped run resume its
rows from where they stopped, and a CLI run never moves a row, so `-f` /
`--force` stays the only way to replace a file from the command line. A picked
file that is extracted replaces the files it wrote, as leaving them as the
newer version's would mean not getting the version that was asked for. A pick
also throws out the half written `.part` pieces lying at the paths it takes
over: those are the bytes of a build the pick did not name, and a transfer
resuming from them would put them at the front of the file that was asked for.
A source with `version_suffix = true` names each version its own file, and
there every pick lands on its own path — the pieces of the version being left
stay resumable.

---

## Exit codes

| Code | Meaning |
| --- | --- |
| `0` | Success |
| `1` | Configuration error — bad or missing INI file |
| `2` | Download or network error |
| `3` | Authentication error — missing, invalid or insufficient token |
| `130` | Interrupted (Ctrl+C) |

Use these in scheduler error handling to tell a broken config apart from a network
outage or an expired credential.

A headless run that one source refuses is not stopped by it. The sources that
answered get their downloads, the refusals are the last lines of the output
("2 of 3 sources answered." and then each source with its reason), and the exit
code is the first refusal's: `2` for a listing GitHub refused, `1` for a source
whose configuration is bad, `3` for a token that cannot be used. A window run
reports the same refusals in its heading, "2 of 3 sources answered", and in the
red lines of its strip.

Downloads are written to a `.part` file and moved into place only after the
transfer completes, so an interrupted run never leaves a truncated file that a
later run would mistake for current. The piece is also where a download resumes
from: a run that continues a stopped transfer asks the server for the bytes after
what is already on disk. A cancelled download leaves the piece there on purpose,
and a window run asks what to do with it.

---

## Project layout

```
saishin/
├── Cargo.toml            the two binaries, the dependencies, the version
├── Cargo.lock            pinned dependency versions
├── build.rs              stamps the build identity, embeds the Windows .ico,
│                         decodes the header logo into raw pixels
├── saishin-png-icon-set/ the logo PNG (header art, and the build input for it)
│                         and saishin.ico
├── saishin.ini.template      annotated example configuration
├── README.md
├── .github/workflows/
│   ├── ci.yml            builds all three platforms on every push
│   └── release.yml       publishes a release from a v* tag
├── scripts/
│   ├── release.ps1       bump the version, commit it, tag it
│   └── check-icon.ps1    fails the CI build when the exe has no icon resource
├── src/
│   ├── launcher.rs       the icon's target: starts saishin-cli, boxes its report
│   ├── main.rs           the program: arguments, orchestration, exit codes
│   ├── config.rs         INI model and validation
│   ├── glob.rs           glob to regular expression
│   ├── secrets.rs        token prompt, storage and lookup order
│   ├── github.rs         release discovery and asset selection
│   ├── downloader.rs     HTTP transfer, skip detection, progress
│   ├── zip_handler.rs    archive extraction rules
│   ├── notifier.rs       the one box, for a run with no console left to read
│   ├── log.rs            output helpers
│   └── error.rs          error type and exit codes
└── tests/
    └── fixtures/         recorded GitHub API payloads for parser tests
```

---

## Third-party components

| Package | Licence | Why |
| --- | --- | --- |
| [`tokio`](https://crates.io/crates/tokio) | MIT | Async runtime for HTTP and parallel downloads |
| [`reqwest`](https://crates.io/crates/reqwest) | MIT/Apache-2.0 | HTTP client with compression and streaming |
| [`serde` / `serde_json`](https://crates.io/crates/serde) | MIT/Apache-2.0 | GitHub API payloads |
| [`rust-ini`](https://crates.io/crates/rust-ini) | MIT | INI parsing |
| [`keyring`](https://crates.io/crates/keyring) | MIT/Apache-2.0 | Cross-platform access to Credential Manager, Keychain and GNOME Keyring |
| [`zip`](https://crates.io/crates/zip) | MIT/Apache-2.0 | Archive extraction |
| [`regex`](https://crates.io/crates/regex) | MIT/Apache-2.0 | Glob matching |
| [`chrono`](https://crates.io/crates/chrono) | MIT/Apache-2.0 | Release date parsing and timestamps |
| [`rpassword`](https://crates.io/crates/rpassword) | MIT/Apache-2.0 | Hidden token prompt |
| [`url`](https://crates.io/crates/url) | MIT/Apache-2.0 | File names from plain URLs |
| [`eframe`](https://crates.io/crates/eframe) / [`egui`](https://crates.io/crates/egui) | MIT/Apache-2.0 | The `--gui` window, rendered with OpenGL (glow) |
| [`png`](https://crates.io/crates/png) (build only) | MIT/Apache-2.0 | Decodes and shrinks the header logo at build time, so the binary needs no image decoder |
| [`embed-resource`](https://crates.io/crates/embed-resource) (Windows only) | MIT/Apache-2.0 | Embeds the icon into the executable |

The exact versions are pinned in `Cargo.lock`. The GUI and archive
dependencies are pulled with a reduced feature set — the glow renderer
instead of wgpu, the png decoder instead of every image format, deflate
zip entries only — which keeps the wgpu, naga, bzip2, lzma and zstd C
builds out of the tree. The initial build needs network
access for crates.io; subsequent builds use the local cargo cache.
