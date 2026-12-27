mod config;
mod downloader;
mod error;
mod github;
mod glob;
mod gui;
mod log;
mod notifier;
mod secrets;
mod zip_handler;

use chrono::{DateTime, Utc};
use config::{AppConfig, GuiMode, SourceConfig, SourceKind};
use downloader::{format_bytes, Downloader};
use error::AppError;
use futures_util::future::join_all;
use std::collections::HashMap;
#[cfg(windows)]
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, UNIX_EPOCH};

const GENERATION_GAP_HOURS: i64 = 6;

/// Build identity stamped by build.rs: the version from Cargo.toml, the
/// commit, the target triple and the profile. Cargo.toml is the only place
/// a version is ever written.
const BUILD_VERSION: &str = env!("SAISHIN_VERSION");
const BUILD_GIT: &str = env!("SAISHIN_GIT");
const BUILD_TARGET: &str = env!("SAISHIN_TARGET");
const BUILD_PROFILE: &str = env!("SAISHIN_PROFILE");

/// One line for `-V`, and the tail of `--help`.
fn version_string() -> String {
    format!("saishin {BUILD_VERSION} ({BUILD_GIT}, {BUILD_TARGET}, {BUILD_PROFILE})")
}

#[derive(Debug, Clone)]
pub(crate) struct PendingFile {
    source_name: String,
    url: String,
    link_url: String,
    file_name: String,
    /// Key that groups the versions of one artifact across releases (or
    /// workflow runs). Derived from the asset name with the version, build
    /// number and commit tokens removed; set by `apply_names`, so GUI rows
    /// and version lists always agree.
    group_key: String,
    /// Version shown in the GUI dropdown: release tag, or run number.
    version_label: String,
    size: Option<u64>,
    release_tag: String,
    changelog: String,
    published_at: Option<DateTime<Utc>>,
    json_accept: bool,
    destination: String,
    /// The file is an asset of a GitHub **release**, not a workflow artifact. A
    /// `type = github` source's rows are all of these; an actions source's can be
    /// either, because a source that publishes releases has both, and its
    /// right-click menu lists the releases of its repository while its dropdown
    /// walks the runs. The two never share a download url, so this is how a menu
    /// says which of them it is reading.
    from_release: bool,
    /// Take this file over what already sits at the destination. Set on the
    /// rows a version pick moved - a source's right-click release menu, or its
    /// dropdown. The pick names the build that belongs at the path, and that
    /// name is the one the file already there wears, so without this a pick
    /// whose file is on disk would download nothing. A row no pick moved keeps
    /// the plain rule, and `forces` says what a pick's word is worth.
    overwrite: bool,
}

/// Whether a file goes to its destination over a file already there. The
/// command line's `-f` says so for every file; a version pick in the GUI says
/// it for the rows it moved.
fn forces(file: &PendingFile, options: &Options) -> bool {
    options.force || file.overwrite
}

/// One artifact's versions across the last N releases (or workflow runs),
/// newest first, as offered by the GUI version dropdown.
#[derive(Debug, Clone)]
pub(crate) struct ArtifactVersions {
    source_name: String,
    group_key: String,
    versions: Vec<PendingFile>,
}

#[derive(Debug, Clone, Default)]
struct Options {
    config_path: Option<String>,
    sources: Vec<String>,
    dry_run: bool,
    force: bool,
    non_interactive: bool,
    login: bool,
    logout: bool,
    show_help: bool,
    show_version: bool,
    quiet: bool,
    /// GUI override for `[general] gui`: `Some(true)` from `--gui`, `Some(false)`
    /// from `--no-gui`, `None` (no flag given) follows the config.
    gui: Option<bool>,
}

impl Options {
    fn parse(args: &[String]) -> Result<Options, String> {
        let mut options = Options::default();
        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "-h" | "--help" => options.show_help = true,
                "-V" | "--version" => options.show_version = true,
                "--dry-run" => options.dry_run = true,
                "-f" | "--force" => options.force = true,
                "--non-interactive" => options.non_interactive = true,
                "--login" => options.login = true,
                "--logout" => options.logout = true,
                "-q" | "--quiet" => options.quiet = true,
                "--gui" => options.gui = Some(true),
                "--no-gui" => options.gui = Some(false),
                "-c" | "--config" => {
                    options.config_path = Some(next_value(args, &mut i)?);
                }
                "-s" | "--source" => {
                    options.sources.push(next_value(args, &mut i)?);
                }
                other if other.starts_with('-') => {
                    return Err(format!("Unknown option '{other}'."));
                }
                positional => {
                    if options.config_path.is_none() {
                        options.config_path = Some(positional.to_string());
                    } else {
                        return Err(format!("Unexpected argument '{positional}'."));
                    }
                }
            }
            i += 1;
        }
        Ok(options)
    }
}

fn next_value(args: &[String], index: &mut usize) -> Result<String, String> {
    if *index + 1 >= args.len() {
        return Err(format!("Option '{}' requires a value.", args[*index]));
    }
    *index += 1;
    Ok(args[*index].clone())
}

fn main() {
    std::process::exit(run());
}

fn run() -> i32 {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let options = match Options::parse(&raw) {
        Ok(options) => options,
        Err(message) => {
            log::error(&message);
            eprintln!();
            print_usage();
            return 1;
        }
    };

    if options.show_help {
        print_usage();
        return 0;
    }

    if options.show_version {
        println!("{}", version_string());
        return 0;
    }

    log::set_quiet(options.quiet);
    // The icon's launcher reads this run's text and boxes what it catches, so
    // the run's lines are not for it: they stay unprinted, the problems do not.
    log::set_launcher_report(std::env::var_os("SAISHIN_LAUNCHER").is_some());

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(ex) => {
            log::error(&format!("Could not start the runtime: {ex}"));
            return 2;
        }
    };

    runtime.block_on(async {
        tokio::select! {
            code = async_main(&options) => code,
            _ = tokio::signal::ctrl_c() => {
                log::error("Cancelled.");
                130
            }
        }
    })
}

async fn async_main(options: &Options) -> i32 {
    match async_main_inner(options).await {
        Ok(code) => code,
        Err(ex) => {
            let message = ex.to_string();
            log::error(&message);
            // The window was going to show this and is not on screen to: give
            // the words to the box, which is the launcher's making.
            log::print_before_the_launcher(&message);
            // The box is the system's own, so saying this costs no child process;
            // it is a Windows thing, and the paths that end here on another
            // platform have a console, a log, or the window to read the words in.
            #[cfg(windows)]
            if box_is_the_report() {
                notifier::alert("Saishin", &message);
            }
            ex.exit_code()
        }
    }
}

/// Whether a box is the only way this run can report a failure. The GUI took the
/// report into a window and released the console, so nothing was printed; a
/// console created for this process alone, which is what launching the exe from
/// a shortcut gives, closes with it and hides the text. A terminal has a process
/// of its own on the console and keeps the text, and a service has no console
/// and writes to a log: neither wants a box.
#[cfg(windows)]
fn box_is_the_report() -> bool {
    // A launcher running in front of this program (saishin.exe, the icon's
    // target) reads the text we print and draws the box, so drawing one here
    // too would report the same failure twice.
    let launcher_reports = std::env::var_os("SAISHIN_LAUNCHER").is_some();
    !launcher_reports && (!log::is_console_output() || console_is_ours())
}

#[cfg(windows)]
fn console_is_ours() -> bool {
    // Kernel32 is already linked by the windowing stack.
    #[link(name = "kernel32")]
    extern "system" {
        fn GetConsoleProcessList(list: *mut u32, size: u32) -> u32;
    }
    let mut processes = [0u32; 8];
    // Zero when there is no console attached, one for a console of our own.
    let attached = unsafe { GetConsoleProcessList(processes.as_mut_ptr(), processes.len() as u32) };
    attached == 1
}

/// Whether a prompt asked of this process can be seen and answered: standard
/// input is a console's, and a console is attached to answer it. A launcher's
/// pipes are not standard input's console, and the run the launcher starts has
/// no console at all - the standard handle is then a null one, and Windows calls
/// a null handle a character device, which is why asking standard input alone
/// says "console" where there is none to read the words or type keys into.
#[cfg(windows)]
fn a_console_can_answer() -> bool {
    if !std::io::stdin().is_terminal() {
        return false;
    }
    // Kernel32 is already linked by the windowing stack.
    #[link(name = "kernel32")]
    extern "system" {
        fn GetConsoleProcessList(list: *mut u32, size: u32) -> u32;
    }
    let mut processes = [0u32; 8];
    // Zero when there is no console attached at all.
    let attached = unsafe { GetConsoleProcessList(processes.as_mut_ptr(), processes.len() as u32) };
    attached > 0
}

/// Which front end runs. The command line wins: `--gui` opens the window even
/// when the config says headless, `--no-gui` is the escape hatch for a config
/// that asks for a window (a scheduled task, a script).
///
/// With no flag, `[general] gui` decides, and it decides **per entry point**:
/// `saishin-cli` typed in a terminal is a run that wants its transcript, and a
/// double-click of the icon is a run that wants a window, so the same `true`
/// cannot mean both. The launcher's run is recognised by the environment
/// variable it sets for its child, and the key's words name which of the two
/// gets the window — `launcher` (what `true` means) is the launcher only, so a
/// terminal run stays headless until it asks for `--gui`.
fn use_gui(options: &Options, config: &AppConfig, from_launcher: bool) -> bool {
    options
        .gui
        .unwrap_or_else(|| config.gui.opens_window_for(from_launcher))
}

/// Whether this run is the icon's launcher's child. The launcher sets this for
/// its child alone, so a program started from a terminal, a script or a
/// scheduled task never reads as one.
fn started_by_launcher() -> bool {
    std::env::var_os("SAISHIN_LAUNCHER").is_some()
}

/// Give back a console that launching the exe from a shortcut created on its
/// own. A terminal that started this process keeps its text, and a console
/// attached to a parent is not ours to close.
#[cfg(windows)]
fn detach_console() {
    // Kernel32 is already linked by the windowing stack.
    #[link(name = "kernel32")]
    extern "system" {
        fn FreeConsole() -> i32;
    }
    // Safety: a GUI run prints nothing after this point.
    unsafe { FreeConsole() };
}

#[cfg(not(windows))]
fn detach_console() {}

async fn async_main_inner(options: &Options) -> Result<i32, AppError> {
    let config_path = match &options.config_path {
        Some(path) => path.clone(),
        None => find_config()?,
    };
    let config = config::load(&config_path)?;

    if options.logout {
        secrets::remove(&config);
        return Ok(0);
    }

    let http = Downloader::new()?;

    if options.login {
        return login(&config, &http).await;
    }

    let selected = select_sources(&config, options)?;

    // Decided here, before the token is looked up: a run that opens the window
    // prints no stream of text, and the token's provenance is part of that
    // stream. The switch closes the warnings and the errors too - the strip
    // shows them, and a launcher boxes whatever its pipes catch, which is how a
    // run of extract warnings ended up in a box after its window closed.
    let gui_run = use_gui(options, &config, started_by_launcher());
    if gui_run {
        log::window_is_the_report();
    }

    let token =
        resolve_token(&config, Path::new(&config_path), &selected, &http, options, gui_run).await?;

    if gui_run {
        // The stream is already off (decided above, before the token). Here the
        // problems go too: the console is released just below, and text in the
        // console a double-click created is what keeps that window standing.
        log::set_console_output(false);
        detach_console();
        // The window opens with the sources not yet asked. The asking happens on
        // the window's worker thread, and the lines it logs are the progress: the
        // strip shows a source as soon as it answers, which is the tell that a
        // run of several seconds is doing something. The window is the report; the
        // names it returns are the run's answer to nobody but itself.
        gui::run_gui(selected.clone(), config.clone(), token.clone(), options.clone(), config_path.clone())?;
    } else {
        // A source that refuses to answer is not the end of a headless run. The
        // sources that answer get their downloads, and the refusals are gathered
        // and told at the end, where the reader of a scheduled job's log sees them
        // after the work. The exit code is the first refusal's.
        let mut failures: Vec<SourceFailure> = Vec::new();
        let mut code = 0;
        for source in &selected {
            match run_source(source, &config, &http, token.as_deref(), options).await {
                Ok(_) => {}
                Err(AppError::Interrupted) => return Err(AppError::Interrupted),
                Err(ex) => {
                    if code == 0 {
                        code = ex.exit_code();
                    }
                    failures.push(SourceFailure {
                        name: source.name.clone(),
                        reason: ex.to_string(),
                    });
                }
            }
        }
        if !failures.is_empty() {
            report_sources(selected.len() - failures.len(), selected.len(), &failures);
            return Ok(code);
        }
    }

    Ok(0)
}

/// One source the run could not ask, with the words that say why. A run of
/// several sources is not stopped by one of them being refused: the sources that
/// answered get their rows and their downloads, and the refusals are the last
/// lines, which is the answer to the question a run with one is really asking.
pub(crate) struct SourceFailure {
    pub(crate) name: String,
    pub(crate) reason: String,
}

/// "2 of 3 sources answered" when a source was refused, nothing when all of them
/// answered. A run where every source answered needs no count: its rows are the
/// report.
pub(crate) fn sources_note(answered: usize, total: usize) -> Option<String> {
    if answered >= total {
        None
    } else {
        Some(format!("{answered} of {total} sources answered"))
    }
}

/// The tail of a check that met a refusal: how many sources answered, and then
/// each source that did not, with its reason. The order is the point - the
/// sources that worked are above, already told as their own blocks, and what is
/// broken is the last thing a reader sees, where it is the thing to act on.
fn report_sources(answered: usize, total: usize, failures: &[SourceFailure]) {
    if let Some(note) = sources_note(answered, total) {
        log::info(&format!("{note}."));
    }
    for failure in failures {
        log::error(&format!("[{}] {}", failure.name, failure.reason));
    }
}

/// What a front end asks the sources for: the files that are new, and the
/// versions each group offers. Called from the window's worker thread, after the
/// window is on screen, so the lines this logs are the progress a user reads in
/// the window's strip.
///
/// One source being refused is reported, not propagated: the sources that
/// answered are the part of the run a user can act on, and a run that stops at
/// the first refusal shows only that refusal. The refusals come back with the
/// rows, and the caller says so in its heading. A cancel is not a refusal, and
/// goes back as an error, because the whole run is being stopped.
pub(crate) async fn collect_new(
    selected: &[SourceConfig],
    config: &AppConfig,
    http: &Downloader,
    token: Option<&str>,
    options: &Options,
) -> Result<
    (
        Vec<PendingFile>,
        HashMap<(String, String), Vec<PendingFile>>,
        Vec<SourceFailure>,
    ),
    AppError,
> {
    let per_source = join_all(
        selected
            .iter()
            .map(|source| collect_pending(source, config, http, token)),
    )
    .await;
    let mut pending: Vec<PendingFile> = Vec::new();
    let mut failures: Vec<SourceFailure> = Vec::new();
    for (source, result) in selected.iter().zip(per_source) {
        match result {
            Ok((files, summary)) => {
                log::info(&format!("[{}]", source.name));
                match source.kind {
                    SourceKind::GitHub => log::detail(&format!(
                        "github {}/{}, tag '{}'",
                        source.owner, source.repo, source.tag
                    )),
                    SourceKind::Actions => log::detail(&format!(
                        "actions {}/{}, workflow '{}'",
                        source.owner, source.repo, source.workflow
                    )),
                    SourceKind::Url => log::detail(&format!("urls {}", source.urls.join(", "))),
                }
                if !summary.is_empty() {
                    log::detail(&summary);
                }
                pending.extend(files);
            }
            Err(AppError::Interrupted) => return Err(AppError::Interrupted),
            Err(ex) => failures.push(SourceFailure {
                name: source.name.clone(),
                reason: ex.to_string(),
            }),
        }
    }

    let candidates: Vec<PendingFile> = pending
        .into_iter()
        .filter(|file| !file.file_name.is_empty())
        .collect();
    let (flags, version_lists) = tokio::join!(
        join_all(
            candidates
                .iter()
                .map(|file| is_new_artifact(http, file, token, options.force)),
        ),
        join_all(
            selected
                .iter()
                .map(|source| collect_versions(source, config, http, token)),
        )
    );
    let new_entries: Vec<PendingFile> = candidates
        .into_iter()
        .zip(flags)
        .filter(|(_, is_new)| *is_new)
        .map(|(file, _)| file)
        .collect();

    let mut versions: HashMap<(String, String), Vec<PendingFile>> = HashMap::new();
    for (source, result) in selected.iter().zip(version_lists) {
        match result {
            Ok(groups) => {
                for group in groups {
                    versions.insert((group.source_name, group.group_key), group.versions);
                }
            }
            Err(AppError::Interrupted) => return Err(AppError::Interrupted),
            Err(ex) => {
                // The version list is the same source asked a second time, so a
                // source already named above is not named twice: one source, one
                // line saying what is wrong with it.
                if !failures.iter().any(|failure| failure.name == source.name) {
                    failures.push(SourceFailure {
                        name: source.name.clone(),
                        reason: ex.to_string(),
                    });
                }
            }
        }
    }

    report_sources(selected.len() - failures.len(), selected.len(), &failures);
    Ok((new_entries, versions, failures))
}

fn find_config() -> Result<String, AppError> {
    let current = std::env::current_dir()
        .map(|dir| dir.join("saishin.ini").to_string_lossy().to_string())
        .unwrap_or_else(|_| "saishin.ini".to_string());
    let beside_exe = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("saishin.ini").to_string_lossy().to_string()));
    let mut candidates = vec![current];
    if let Some(path) = beside_exe {
        candidates.push(path);
    }
    for candidate in candidates {
        if Path::new(&candidate).exists() {
            return Ok(candidate);
        }
    }
    Err(AppError::Config(
        "No saishin.ini found. Pass one with --config <path>.".to_string(),
    ))
}

fn select_sources(config: &AppConfig, options: &Options) -> Result<Vec<SourceConfig>, AppError> {
    if options.sources.is_empty() {
        return Ok(config.sources.clone());
    }
    let known: Vec<&str> = config.sources.iter().map(|s| s.name.as_str()).collect();
    let unknown: Vec<&str> = options
        .sources
        .iter()
        .filter(|requested| {
            !known
                .iter()
                .any(|k| k.eq_ignore_ascii_case(requested))
        })
        .map(String::as_str)
        .collect();
    if !unknown.is_empty() {
        return Err(AppError::Config(format!(
            "Unknown source(s): {}. Configured sources: {}",
            unknown.join(", "),
            known.join(", ")
        )));
    }
    Ok(config
        .sources
        .iter()
        .filter(|s| {
            options
                .sources
                .iter()
                .any(|wanted| wanted.eq_ignore_ascii_case(&s.name))
        })
        .cloned()
        .collect())
}

// gui_run and config_path are read only where a window run has no console to
// prompt a token in, which is the Windows path.
#[cfg_attr(not(windows), allow(unused_variables))]
async fn resolve_token(
    config: &AppConfig,
    config_path: &Path,
    selected: &[SourceConfig],
    http: &Downloader,
    options: &Options,
    gui_run: bool,
) -> Result<Option<String>, AppError> {
    let github_sources: Vec<&SourceConfig> = selected
        .iter()
        .filter(|s| s.kind == SourceKind::GitHub)
        .collect();
    let actions_sources: Vec<&SourceConfig> = selected
        .iter()
        .filter(|s| s.kind == SourceKind::Actions)
        .collect();
    if github_sources.is_empty() && actions_sources.is_empty() {
        return Ok(None);
    }

    if let Some(from_environment) = secrets::from_environment() {
        log::detail("GitHub token taken from the environment.");
        return Ok(Some(from_environment));
    }

    if let Some(stored) = secrets::from_keyring(config) {
        log::detail(&keyring_line(config));
        return Ok(Some(stored));
    }

    let requires_account = github_sources.iter().any(|s| s.private) || !actions_sources.is_empty();
    if !requires_account {
        log::detail("No token stored; using anonymous access for public releases.");
        return Ok(None);
    }

    if options.non_interactive {
        return Err(AppError::Auth(
            "Some sources need a GitHub account but no token is stored. \
             Run 'saishin --login' once interactively, then re-run this scheduled job."
                .to_string(),
        ));
    }

    // A window run has no console to type a token into, and the prompt below is a
    // console's: a double-click has none, and the words would be written where no
    // one can read them and the run would wait for keys that cannot arrive. So the
    // window asks in a box, and the prompt is opened where it can be answered. A
    // window started from a terminal keeps the prompt it has.
    #[cfg(windows)]
    if gui_run && !a_console_can_answer() {
        let names = waiting_names(&github_sources, &actions_sources);
        if notifier::ask(CAPTION, &token_box_text(&names)) {
            match login_in_a_prompt(config, config_path) {
                Some(token) => {
                    log::detail(&keyring_line(config));
                    return Ok(Some(token));
                }
                None => log::warn(&without_a_token(&names)),
            }
        } else {
            log::info(&without_a_token(&names));
        }
        return Ok(None);
    }

    log::info("This source needs a GitHub account (private repository or authenticated action builds).");
    let token = secrets::prompt_for_token()?;

    for source in github_sources.iter().filter(|s| s.private) {
        github::check_repository_access(http, config, source, &token).await?;
    }
    for source in &actions_sources {
        github::check_repository_access(http, config, source, &token).await?;
    }

    secrets::store(config, &token)?;
    log::info("Token stored in the secure store. Scheduled runs will reuse it without prompting.");
    Ok(Some(token))
}

/// The caption every box of this program is under.
#[cfg(windows)]
const CAPTION: &str = "Saishin";

/// The provenance line for a token read out of the credential store, with the
/// entry it came out of. Naming the entry is the point: when the token is the
/// wrong one, this is the line to compare with the keyring service the INI names,
/// and 'saishin --logout' clears exactly that entry.
fn keyring_line(config: &AppConfig) -> String {
    format!(
        "GitHub token taken from the secure store ({}).",
        secrets::entry_name(config)
    )
}

/// The sources waiting on a token, named: a window's run has several, and an ask
/// that does not say which ones is an ask about somebody else's configuration.
#[cfg(windows)]
fn waiting_names(sources: &[&SourceConfig], extra: &[&SourceConfig]) -> String {
    let mut names: Vec<&str> = sources
        .iter()
        .filter(|source| source.private)
        .map(|source| source.name.as_str())
        .collect();
    names.extend(extra.iter().map(|source| source.name.as_str()));
    if names.is_empty() {
        return "this source".to_string();
    }
    names.join(", ")
}

/// The whole ask, in the box: who is waiting, which token to make, where, and
/// what the two answers do. The window has no strip yet at this point - the
/// window opens after the token is settled - so the box carries all of it.
#[cfg(windows)]
fn token_box_text(names: &str) -> String {
    format!(
        "A GitHub token is needed and none is stored. The sources waiting on one \
         are: {names}.\n\n\
         Make one at https://github.com/settings/tokens under \"Generate new \
         token (classic)\". Tick the 'public_repo' scope: that covers public \
         repositories, their listings and their build downloads; add 'repo' for a \
         private repository. The answer to a token that cannot see one is 'Not \
         Found', which reads like a missing file. A fine-grained token reaches \
         only the repositories it was granted on, and a repository you do not \
         control cannot be granted to it.\n\n\
         Yes opens a command prompt running --login: paste the token there once, \
         and this run reads it from this machine's credential store when that \
         window is closed.\n\
         No runs on without a token: {}",
        anonymous_tail(names)
    )
}

/// What a run without a token is good for: the listings of a public repository
/// are public data, a build download is not.
#[cfg(windows)]
fn anonymous_tail(names: &str) -> String {
    format!(
        "the public listings of {names} are read anonymously (60 calls an hour), \
         and their downloads are refused."
    )
}

/// The line for the strip when the run goes on without a token, in answer to the
/// box or after a prompt window that stored nothing.
#[cfg(windows)]
fn without_a_token(names: &str) -> String {
    format!("Running without a token: {}", anonymous_tail(names))
}

/// `--login` in a command prompt of its own, for a window run with no console to
/// prompt in. `cmd /k`, so the window keeps the words after the run and the paste
/// can be read back; this run waits for that window to close, and the store has
/// the token by then. The exe is this one at its own path, quoted: it sits in
/// `C:\Program Files\...` as often as not, and `--config` rides along, because
/// the store entry is named after the keyring service in that file.
#[cfg(windows)]
fn login_in_a_prompt(config: &AppConfig, config_path: &Path) -> Option<String> {
    use std::os::windows::process::CommandExt;

    // A console the prompt window owns by itself: this run has none to hand out,
    // and a window with no console of its own is a window nobody can type into.
    const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
    let exe = std::env::current_exe().ok()?;
    let line = format!(
        "\"{}\" --login --config \"{}\"",
        exe.display(),
        config_path.display()
    );
    if std::process::Command::new("cmd.exe")
        .arg("/k")
        .arg(line)
        .creation_flags(CREATE_NEW_CONSOLE)
        .status()
        .is_err()
    {
        log::warn("No command prompt could be opened, so the token cannot be entered.");
        return None;
    }
    secrets::from_keyring(config)
}

async fn login(config: &AppConfig, http: &Downloader) -> Result<i32, AppError> {
    let token = secrets::prompt_for_token()?;
    match github::validate_token(http, config, &token).await {
        Ok(login) => {
            secrets::store(config, &token)?;
            log::info(&format!(
                "Token verified for '{login}' and stored in the secure store ({}).",
                secrets::entry_name(config)
            ));
            // The scopes are the part this check cannot see: a verified token with
            // the wrong ones reads as a repository that does not exist.
            log::info("The scopes live on the token: 'public_repo' reads public repositories, 'repo' private ones. A token that cannot see a private repository is answered \"Not Found\", which reads like a missing file.");
            Ok(0)
        }
        Err(AppError::Download { status: 401, .. }) | Err(AppError::Download { status: 403, .. }) => {
            log::error("GitHub rejected that token. Nothing was stored.");
            Ok(3)
        }
        Err(ex) => Err(ex),
    }
}

/// What a row is doing. A download and an unzip look the same from the outside,
/// a row busy for several seconds, and they are not the same thing to wait for,
/// so the window draws them apart.
enum WorkState {
    Downloading,
    Extracting,
    Done,
}

trait ProgressSink {
    fn report(&self, _file: &PendingFile, _state: WorkState) {}
}

struct NullSink {}

impl ProgressSink for NullSink {}

async fn run_source(
    source: &SourceConfig,
    config: &AppConfig,
    http: &Downloader,
    token: Option<&str>,
    options: &Options,
) -> Result<Vec<String>, AppError> {
    log::info(&format!("[{}]", source.name));

    match source.kind {
        SourceKind::GitHub => log::detail(&format!(
            "github {}/{}, tag '{}'",
            source.owner, source.repo, source.tag
        )),
        SourceKind::Actions => log::detail(&format!(
            "actions {}/{}, workflow '{}'",
            source.owner, source.repo, source.workflow
        )),
        SourceKind::Url => log::detail(&format!("urls {}", source.urls.join(", "))),
    }

    let (files, summary) = collect_pending(source, config, http, token).await?;
    if !summary.is_empty() {
        log::detail(&summary);
    }
    if files.is_empty() {
        log::info("    nothing matched");
        return Ok(Vec::new());
    }

    let null_sink = NullSink {};
    let never_cancel = Arc::new(AtomicBool::new(false));
    let downloaded_names = download_pending(source, config, http, token, &files, options, &never_cancel, &null_sink).await?;

    if !options.dry_run && source.keep > 0 {
        prune_old_files(&source.out_dir, source.keep, &source.filters);
    }

    Ok(downloaded_names)
}

async fn collect_pending(
    source: &SourceConfig,
    config: &AppConfig,
    http: &Downloader,
    token: Option<&str>,
) -> Result<(Vec<PendingFile>, String), AppError> {
    let (raw, summary) = match source.kind {
        SourceKind::GitHub => resolve_github(source, config, http, token).await?,
        SourceKind::Actions => resolve_actions(source, config, http, token).await?,
        SourceKind::Url => resolve_urls(source),
    };

    let mut files = Vec::new();
    for file in raw {
        let mut out = file.clone();
        apply_names(source, &mut out);
        files.push(out);
    }

    Ok((files, summary))
}

/// Applies the local file name (with the optional version suffix) and the
/// destination path. Shared by the CLI/row resolution and by the GUI version
/// lists so both name the same artifact identically.
fn apply_names(source: &SourceConfig, file: &mut PendingFile) {
    let mut name = sanitize_file_name(&file.file_name);
    file.group_key = version_group_key(&name);
    if source.version_suffix && !file.release_tag.trim().is_empty() {
        let version = sanitize_file_name(file.release_tag.trim());
        if !version.is_empty() {
            let path = Path::new(&name);
            let stem = path
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            let extension = path
                .extension()
                .map(|e| format!(".{}", e.to_string_lossy()))
                .unwrap_or_default();
            name = format!("{stem}-{version}{extension}");
        }
    }
    file.file_name = name.clone();
    file.destination = Path::new(&source.out_dir)
        .join(&name)
        .to_string_lossy()
        .to_string();
}

/// Groups the versions of one artifact across releases (or workflow runs).
/// Asset names normally embed the version, the build number and the commit,
/// so a plain name comparison only matches within one release. Those tokens
/// are dropped, and the tokens that tell builds apart - architecture, variant,
/// extension, short numbers - are kept:
///
/// ```text
/// dmdext-v2.5.0-x64.zip                      -> dmdext-x64.zip
/// VPinMAME-sc-3.7.0-1038-aed5459-win-x86.zip -> vpinmame-sc-win-x86.zip
/// VPinballX_BGFX-10.8.1-6480-8ac5b79c5-windows-x64-Release.zip
///                                            -> vpinballx-bgfx-windows-x64-release.zip
/// FlexDMD.zip                                -> flexdmd.zip
/// ```
fn version_group_key(name: &str) -> String {
    // The extension is split off first: in `VPinballX.starter-1.8.zip` the
    // version is glued to it, and dropping the version must not drop the
    // extension, or a .zip and a .msi of one release would share a dropdown.
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, extension))
            if !stem.is_empty()
                && extension.len() <= 5
                && extension.chars().all(|c| c.is_ascii_alphabetic()) =>
        {
            (stem, Some(extension.to_ascii_lowercase()))
        }
        _ => (name, None),
    };

    let mut parts: Vec<String> = Vec::new();
    for token in stem.split(['-', '_', ' ']) {
        if token.is_empty() || is_version_token(token) {
            continue;
        }
        parts.push(token.to_ascii_lowercase());
    }
    if parts.is_empty() {
        // Nothing but version tokens; keep the name so it stays one group.
        return name.to_ascii_lowercase();
    }
    match extension {
        Some(extension) => format!("{}.{}", parts.join("-"), extension),
        None => parts.join("-"),
    }
}

/// True for the tokens that change from one release of the same artifact to
/// the next: dotted versions (`3.7.0`, `v2.5.0`), long digit runs (`1038`,
/// `6480`) and commit shas (`aed5459`, `8ac5b79c5`). Short numbers (`2` in
/// `two_balls_2.zip`) and architecture tokens (`x64`, `arm64`) are not
/// versions, so artifacts that differ by them stay in separate groups.
fn is_version_token(token: &str) -> bool {
    let body = token.strip_prefix('v').unwrap_or(token);
    if !body.chars().any(|c| c.is_ascii_digit()) {
        return false;
    }
    if body.contains('.') {
        return body.chars().all(|c| c.is_ascii_digit() || c == '.');
    }
    let all_digits = body.chars().all(|c| c.is_ascii_digit());
    let all_hex = body.chars().all(|c| c.is_ascii_hexdigit());
    (all_digits && body.len() >= 3) || (all_hex && body.len() >= 7)
}

/// Collects the versions of every artifact of a source, newest first, for the
/// GUI version dropdown and the right-click release menu. Only used by `--gui`;
/// the CLI path never calls this.
///
/// An actions source answers twice: the runs of its workflow, and the releases
/// of the repository it builds. The runs are what the dropdown walked before,
/// and the releases are the same repository's published builds, which the
/// right-click menu lists. A repository with no releases answers with runs
/// alone, and a failure there is not a failure of the source - the rows came
/// from the runs, and the menu is the extra.
async fn collect_versions(
    source: &SourceConfig,
    config: &AppConfig,
    http: &Downloader,
    token: Option<&str>,
) -> Result<Vec<ArtifactVersions>, AppError> {
    let web_base = github_web_base(config);
    match source.kind {
        SourceKind::Url => Ok(Vec::new()),
        SourceKind::GitHub => {
            let releases =
                github::get_recent_releases(http, config, source, token, source.releases).await?;
            Ok(group_release_versions(source, &web_base, token.is_some(), &releases))
        }
        SourceKind::Actions => {
            let workflow = source.workflow.clone();
            let runs = github::get_runs(
                http,
                config,
                source,
                token,
                100,
                source.releases,
                |run| github::run_matches(run, &workflow, source.only_successful, &source.branch),
            )
            .await?;
            let fetched = join_all(runs.iter().map(|run| github::get_artifacts(http, run, token, 100))).await;
            let mut per_run = Vec::new();
            for (run, artifacts) in runs.iter().zip(fetched) {
                per_run.push((run, artifacts?));
            }
            let mut groups = group_run_versions(source, &web_base, &per_run);
            // The repository's releases, as the same artifact groups. A
            // repository that publishes none, or a token that may not read
            // them, leaves the runs standing on their own.
            match github::get_recent_releases(http, config, source, token, source.releases).await {
                Ok(releases) => merge_release_versions(
                    &mut groups,
                    group_release_versions(source, &web_base, token.is_some(), &releases),
                ),
                Err(AppError::Interrupted) => return Err(AppError::Interrupted),
                Err(ex) => log::detail(&format!(
                    "releases of {}/{} not read: {}",
                    source.owner, source.repo, ex
                )),
            }
            Ok(groups)
        }
    }
}

/// Fold the releases' version groups into the runs' groups, and put every
/// merged group newest first. The two halves agree on the group key, which is
/// the file's name with the version dropped, so `dmdext-x64.zip` from a release
/// and `dmdext-x64.zip` from a run share one dropdown, and a group only the
/// releases carry joins it as a new artifact.
fn merge_release_versions(groups: &mut Vec<ArtifactVersions>, releases: Vec<ArtifactVersions>) {
    for release in releases {
        match groups
            .iter_mut()
            .find(|group| group.source_name == release.source_name && group.group_key == release.group_key)
        {
            Some(group) => group.versions.extend(release.versions),
            None => groups.push(release),
        }
    }
    // Newest first across the merged list: the runs came newest first and so
    // did the releases, and interleaving the two by date is what puts the
    // newest build of an artifact at the top of a row's dropdown. A file with
    // no date sits last, as its age is not known.
    for group in groups.iter_mut() {
        group.versions.sort_by_key(|file| {
            std::cmp::Reverse(file.published_at.map(|at| at.timestamp()).unwrap_or(i64::MIN))
        });
    }
}

fn group_release_versions(
    source: &SourceConfig,
    web_base: &str,
    with_token: bool,
    releases: &[github::GhRelease],
) -> Vec<ArtifactVersions> {
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<PendingFile>> = HashMap::new();
    for release in releases.iter().filter(|release| !release.draft) {
        for asset in &release.assets {
            // A release asset is published under the name it has, so a filter is
            // read as it stands and with a `*` added, which is how `dmdext`
            // reaches the asset `dmdext.zip`.
            if !source.filters.is_empty() && !glob::matches_asset(&asset.name, &source.filters) {
                continue;
            }
            let url = if with_token {
                asset.api_url.clone()
            } else {
                asset.browser_download_url.clone()
            };
            if url.is_empty() {
                continue;
            }
            let mut file = PendingFile {
                source_name: source.name.clone(),
                url,
                link_url: format!(
                    "{web_base}/{}/{}/releases/tag/{}",
                    source.owner, source.repo, release.tag
                ),
                file_name: asset.name.clone(),
                group_key: String::new(),
                version_label: release.tag.clone(),
                size: Some(asset.size as u64),
                release_tag: release.tag.clone(),
                changelog: release.body.clone(),
                published_at: release.published_at,
                json_accept: false,
                destination: String::new(),
                from_release: true,
                overwrite: false,
            };
            apply_names(source, &mut file);
            push_version(&mut order, &mut groups, file);
        }
    }
    build_groups(&source.name, order, groups)
}

fn group_run_versions(
    source: &SourceConfig,
    web_base: &str,
    runs: &[(&github::GhRun, Vec<github::GhArtifact>)],
) -> Vec<ArtifactVersions> {
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<PendingFile>> = HashMap::new();
    for (run, artifacts) in runs {
        for artifact in artifacts {
            if artifact.expired || artifact.archive_download_url.is_empty() {
                continue;
            }
            // The dropdown lists the artifacts the source's filters accept,
            // artifact name and file name both.
            if !source.filters.is_empty() && !glob::matches_artifact(&artifact.name, &source.filters) {
                continue;
            }
            let name = if artifact.name.to_lowercase().ends_with(".zip") {
                artifact.name.clone()
            } else {
                format!("{}.zip", artifact.name)
            };
            let mut file = PendingFile {
                source_name: source.name.clone(),
                url: artifact.archive_download_url.clone(),
                link_url: format!(
                    "{web_base}/{}/{}/actions/runs/{}",
                    source.owner, source.repo, run.id
                ),
                file_name: name.clone(),
                group_key: String::new(),
                version_label: format!("run #{}", run.run_number),
                size: Some(artifact.size as u64),
                release_tag: run.run_number.to_string(),
                changelog: String::new(),
                published_at: run.created_at,
                json_accept: true,
                destination: String::new(),
                from_release: false,
                overwrite: false,
            };
            apply_names(source, &mut file);
            push_version(&mut order, &mut groups, file);
        }
    }
    build_groups(&source.name, order, groups)
}

fn push_version(
    order: &mut Vec<String>,
    groups: &mut HashMap<String, Vec<PendingFile>>,
    file: PendingFile,
) {
    let key = file.group_key.clone();
    match groups.get_mut(&key) {
        Some(versions) => versions.push(file),
        None => {
            order.push(key.clone());
            groups.insert(key, vec![file]);
        }
    }
}

fn build_groups(
    source_name: &str,
    order: Vec<String>,
    groups: HashMap<String, Vec<PendingFile>>,
) -> Vec<ArtifactVersions> {
    order
        .into_iter()
        .map(|group_key| ArtifactVersions {
            source_name: source_name.to_string(),
            group_key: group_key.clone(),
            versions: groups.get(&group_key).cloned().unwrap_or_default(),
        })
        .collect()
}

async fn download_pending(
    source: &SourceConfig,
    _config: &AppConfig,
    http: &Downloader,
    token: Option<&str>,
    files: &[PendingFile],
    options: &Options,
    cancel: &Arc<AtomicBool>,
    report: &dyn ProgressSink,
) -> Result<Vec<String>, AppError> {
    let mut downloaded_names = Vec::new();
    let total = files.len();

    for (index, file) in files.iter().enumerate() {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(downloaded_names);
        }
        let name = file.file_name.clone();
        if name.is_empty() {
            log::warn(&format!("[{}] unusable file name, skipped.", source.name));
            continue;
        }

        let destination = file.destination.clone();
        // A row a version pick moved replaces what is at its destination; a row
        // the check put there keeps the older rule of skipping a file of the
        // right size. `-f` says so for both.
        let force = forces(file, options);

        if options.dry_run {
            let size = match file.size {
                Some(bytes) => format_bytes(bytes),
                None => "size unknown".to_string(),
            };
            log::detail(&format!("would download {name} ({size})"));
            continue;
        }

        report.report(file, WorkState::Downloading);
        log::info(&format!(
            "Downloading {} of {}: {name}",
            index + 1,
            total
        ));
        let downloaded = match http
            .download(&file.url, token, &destination, file.size, force, file.json_accept, cancel)
            .await
        {
            Ok(done) => done,
            Err(AppError::Download { status, .. })
                if status == 401 || status == 403 || status == 404 =>
            {
                return Err(AppError::Auth(format!(
                    "[{}] the server returned {status} for {name}. \
                     If the repository is private or the build is account-gated, run 'saishin --login' \
                     and make sure the token reaches this repository: a fine-grained token covers only \
                     the repositories it was granted on, so a repository you do not control needs a \
                     classic token with the 'repo' scope.",
                    source.name
                )));
            }
            Err(ex) => return Err(ex),
        };

        if downloaded {
            downloaded_names.push(name.clone());
        }

        if downloaded && source.changelog && !file.changelog.is_empty() {
            let stem = Path::new(&name)
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| name.clone());
            let changelog_path = Path::new(&source.out_dir)
                .join(format!("{stem}.txt"))
                .to_string_lossy()
                .to_string();
            std::fs::write(&changelog_path, &file.changelog).map_err(|ex| AppError::Download {
                status: 0,
                message: format!("Could not write {changelog_path}: {ex}"),
            })?;
            let short = Path::new(&changelog_path)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or(changelog_path);
            log::detail(&format!("changelog written to {short}"));
        }

        if downloaded {
            if let Some(published) = file.published_at {
                set_mtime(&destination, published);
                let local = published.with_timezone(&chrono::Local);
                log::detail(&format!(
                    "timestamp set to publish date {}",
                    local.format("%Y-%m-%d %H:%M")
                ));
            }
        }

        if downloaded {
            if let Some(extract) = &source.extract {
                if zip_handler::is_archive(&name) {
                    log::detail(&format!("extracting into {}", extract.destination));
                    // Unzipping a big archive is the longer half of the wait, so
                    // the row says so while it runs.
                    report.report(file, WorkState::Extracting);
                    zip_handler::extract(&destination, extract, force)?;
                    if !extract.keep_zip {
                        let _ = std::fs::remove_file(&destination);
                        log::detail("archive removed (keep_zip = false)");
                    }
                }
            }
        }

        // A transfer **Cancel** stopped comes back from the download like a file
        // that came down, so the mark is taken from the flag and not from the
        // return: the row a cancel stopped keeps its busy mark, which is the ring
        // of a stopped row once the run is over, and the count keeps counting
        // only the files that finished.
        if !cancel.load(std::sync::atomic::Ordering::Relaxed) {
            report.report(file, WorkState::Done);
        }
    }

    Ok(downloaded_names)
}

async fn is_new_artifact(
    http: &Downloader,
    file: &PendingFile,
    token: Option<&str>,
    force: bool,
) -> bool {
    if force {
        return true;
    }

    if Path::new(&file.destination).exists() {
        let actual = std::fs::metadata(&file.destination).ok().map(|meta| meta.len());
        let target = match file.size {
            Some(size) => Some(size),
            None => http.try_get_content_length(&file.url, token).await,
        };
        if let Some(have) = actual {
            if target.is_none_or(|want| have == want) {
                return false;
            }
        }
    }

    true
}

pub(crate) fn github_web_base(config: &AppConfig) -> String {
    match url::Url::parse(&config.github_api_url) {
        Err(_) => "https://github.com".to_string(),
        Ok(parsed) => {
            let host = parsed.host_str().unwrap_or("github.com");
            if host == "api.github.com" {
                return "https://github.com".to_string();
            }
            format!("{}://{}", parsed.scheme(), host)
        }
    }
}

async fn resolve_actions(
    source: &SourceConfig,
    config: &AppConfig,
    http: &Downloader,
    token: Option<&str>,
) -> Result<(Vec<PendingFile>, String), AppError> {
    let workflow = source.workflow.clone();
    let runs = github::get_runs(
        http,
        config,
        source,
        token,
        100,
        source.max_runs,
        |run| github::run_matches(run, &workflow, source.only_successful, &source.branch),
    )
    .await?;

    let web_base = github_web_base(config);
    let mut files = Vec::new();
    for run in &runs {
        let artifacts = github::get_artifacts(http, run, token, 100).await?;
        for artifact in artifacts {
            if artifact.expired {
                continue;
            }
            // The filter is read against the artifact and the file it becomes:
            // GitHub hands out an artifact as a zip named after it, so
            // `*.zip` and a bare `dmdext` both reach the artifact `dmdext`.
            if !source.filters.is_empty() && !glob::matches_artifact(&artifact.name, &source.filters) {
                continue;
            }
            let name = if artifact
                .name
                .to_lowercase()
                .ends_with(".zip")
            {
                artifact.name.clone()
            } else {
                format!("{}.zip", artifact.name)
            };
            if artifact.archive_download_url.is_empty() {
                continue;
            }
            files.push(PendingFile {
                source_name: source.name.clone(),
                url: artifact.archive_download_url.clone(),
                link_url: format!(
                    "{web_base}/{}/{}/actions/runs/{}",
                    source.owner, source.repo, run.id
                ),
                file_name: name.clone(),
                group_key: String::new(),
                version_label: format!("run #{}", run.run_number),
                size: Some(artifact.size as u64),
                release_tag: run.run_number.to_string(),
                changelog: String::new(),
                published_at: run.created_at,
                json_accept: true,
                destination: String::new(),
                from_release: false,
                overwrite: false,
            });
        }
    }

    let summary = format!(
        "matched {} artifact(s) across {} run(s)",
        files.len(),
        runs.len()
    );
    Ok((files, summary))
}

async fn resolve_github(
    source: &SourceConfig,
    config: &AppConfig,
    http: &Downloader,
    token: Option<&str>,
) -> Result<(Vec<PendingFile>, String), AppError> {
    let releases = github::get_releases(http, config, source, token, 100).await?;
    let selected = github::select(&releases, &source.tag);

    if selected.is_empty() {
        log::warn(&format!(
            "[{}] no release matched tag '{}'.",
            source.name, source.tag
        ));
        return Ok((Vec::new(), String::new()));
    }

    let web_base = github_web_base(config);
    let mut files = Vec::new();
    for release in &selected {
        for asset in &release.assets {
            if !source.filters.is_empty() && !glob::matches_any(&asset.name, &source.filters) {
                continue;
            }
            let url = if token.is_some() {
                asset.api_url.clone()
            } else {
                asset.browser_download_url.clone()
            };
            if url.is_empty() {
                continue;
            }
            files.push(PendingFile {
                source_name: source.name.clone(),
                url,
                link_url: format!(
                    "{web_base}/{}/{}/releases/tag/{}",
                    source.owner, source.repo, release.tag
                ),
                file_name: asset.name.clone(),
                group_key: String::new(),
                version_label: release.tag.clone(),
                size: Some(asset.size as u64),
                release_tag: release.tag.clone(),
                changelog: release.body.clone(),
                published_at: release.published_at,
                json_accept: false,
                destination: String::new(),
                from_release: true,
                overwrite: false,
            });
        }
    }

    let summary = format!(
        "matched {} asset(s) across {} release(s)",
        files.len(),
        selected.len()
    );
    Ok((files, summary))
}

fn resolve_urls(source: &SourceConfig) -> (Vec<PendingFile>, String) {
    let mut files = Vec::new();
    for url in &source.urls {
        let name = file_name_from_url(url);
        if !source.filters.is_empty() && !glob::matches_any(&name, &source.filters) {
            continue;
        }
        files.push(PendingFile {
            source_name: source.name.clone(),
            url: url.clone(),
            link_url: url.clone(),
            file_name: name.clone(),
            group_key: String::new(),
            version_label: String::new(),
            size: None,
            release_tag: String::new(),
            changelog: String::new(),
            published_at: None,
            json_accept: false,
            destination: String::new(),
            from_release: false,
            overwrite: false,
        });
    }
    let summary = format!("matched {} url(s)", files.len());
    (files, summary)
}

fn file_name_from_url(url: &str) -> String {
    let parsed = url::Url::parse(url);
    let Ok(parsed) = parsed else {
        return "download.bin".to_string();
    };
    let last = parsed
        .path_segments()
        .and_then(|segments| segments.filter(|s| !s.is_empty()).last().map(str::to_string));
    match last {
        Some(candidate) if !candidate.trim().is_empty() => candidate,
        _ => "download.bin".to_string(),
    }
}

fn sanitize_file_name(file_name: &str) -> String {
    let base = Path::new(file_name)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    if base.trim().is_empty() {
        return String::new();
    }
    let invalid: &[char] = if cfg!(windows) {
        &['\\', '/', ':', '*', '?', '"', '<', '>', '|']
    } else {
        &['/']
    };
    base.replace(invalid, "_").trim().to_string()
}

fn set_mtime(path: &str, published: DateTime<Utc>) {
    let secs = published.timestamp().max(0) as u64;
    let time = UNIX_EPOCH + Duration::from_secs(secs);
    if let Ok(file) = std::fs::File::options().write(true).open(path) {
        let _ = file.set_modified(time);
    }
}

fn prune_old_files(out_dir: &str, keep: i64, filters: &[String]) {
    let dir = Path::new(out_dir);
    if !dir.is_dir() {
        return;
    }
    let mut files: Vec<(PathBuf, std::time::SystemTime)> = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        if !filters.is_empty() && !glob::matches_any(&name, filters) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let Ok(mtime) = meta.modified() else {
            continue;
        };
        files.push((path, mtime));
    }
    files.sort_by(|a, b| b.1.cmp(&a.1));

    let mut generations: Vec<Vec<(PathBuf, std::time::SystemTime)>> = Vec::new();
    for file in files {
        let same_generation = generations.last().is_some_and(|current| {
            let newest = current[0].1;
            newest
                .duration_since(file.1)
                .or_else(|_| file.1.duration_since(newest))
                .map(|gap| gap <= Duration::from_secs((GENERATION_GAP_HOURS * 3600) as u64))
                .unwrap_or(false)
        });
        if same_generation {
            generations.last_mut().expect("current generation").push(file);
        } else {
            generations.push(vec![file]);
        }
    }

    for generation in generations.into_iter().skip(keep as usize) {
        for (path, _) in generation {
            let _ = std::fs::remove_file(&path);
            log::detail(&format!(
                "pruned old file: {}",
                path.file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| path.display().to_string())
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    fn source(kind: SourceKind, version_suffix: bool) -> SourceConfig {
        SourceConfig {
            name: "demo".to_string(),
            kind,
            owner: "owner".to_string(),
            repo: "repo".to_string(),
            tag: "latest".to_string(),
            private: false,
            workflow: String::new(),
            max_runs: 10,
            only_successful: true,
            branch: String::new(),
            releases: 10,
            keep: 0,
            changelog: false,
            version_suffix,
            urls: Vec::new(),
            filters: vec!["*.zip".to_string()],
            out_dir: "out".to_string(),
            extract: None,
        }
    }

    fn asset(name: &str, size: i64) -> github::GhAsset {
        github::GhAsset {
            name: name.to_string(),
            size,
            browser_download_url: format!("https://download.invalid/{name}"),
            api_url: format!("https://api.invalid/{name}"),
        }
    }

    fn run(id: i64, number: i64) -> github::GhRun {
        github::GhRun {
            id,
            name: "vpinmame".to_string(),
            status: "completed".to_string(),
            conclusion: "success".to_string(),
            head_branch: "master".to_string(),
            run_number: number,
            created_at: None,
            artifacts_url: String::new(),
        }
    }

    fn artifact_named(name: &str, size: i64) -> github::GhArtifact {
        github::GhArtifact {
            id: 1,
            name: name.to_string(),
            size,
            archive_download_url: format!("https://download.invalid/{name}.zip"),
            expired: false,
        }
    }

    #[test]
    fn version_dropdown_rows_offers_older_releases_of_the_same_asset() {
        let source = source(SourceKind::GitHub, false);
        let releases = vec![
            github::GhRelease {
                tag: "v2".to_string(),
                prerelease: false,
                draft: false,
                body: "new".to_string(),
                published_at: None,
                assets: vec![asset("game.zip", 20), asset("other.zip", 5)],
            },
            github::GhRelease {
                tag: "v1".to_string(),
                prerelease: false,
                draft: false,
                body: "old".to_string(),
                published_at: None,
                assets: vec![asset("game.zip", 10)],
            },
        ];

        let groups = group_release_versions(&source, "https://github.com", false, &releases);
        assert_eq!(groups.len(), 2);

        let game = groups.iter().find(|g| g.group_key == "game.zip").expect("game.zip");
        assert_eq!(game.versions.len(), 2);
        // Newest first, and each version carries its own tag, size and link.
        assert_eq!(game.versions[0].version_label, "v2");
        assert_eq!(game.versions[1].version_label, "v1");
        assert_eq!(game.versions[1].size, Some(10));
        assert_eq!(game.versions[1].url, "https://download.invalid/game.zip");
        assert_eq!(
            game.versions[1].link_url,
            "https://github.com/owner/repo/releases/tag/v1"
        );
        assert_eq!(
            game.versions[1].destination,
            Path::new("out").join("game.zip").to_string_lossy()
        );
        assert_eq!(groups.iter().find(|g| g.group_key == "other.zip").unwrap().versions.len(), 1);
    }

    #[test]
    fn version_dropdown_prefers_the_api_url_when_a_token_is_present() {
        let source = source(SourceKind::GitHub, false);
        let releases = vec![github::GhRelease {
            tag: "v1".to_string(),
            prerelease: false,
            draft: false,
            body: String::new(),
            published_at: None,
            assets: vec![asset("game.zip", 10)],
        }];
        let groups = group_release_versions(&source, "https://github.com", true, &releases);
        assert_eq!(groups[0].versions[0].url, "https://api.invalid/game.zip");
    }

    #[test]
    fn version_dropdown_skips_drafts_unmatched_assets_and_empty_urls() {
        let source = source(SourceKind::GitHub, false);
        let releases = vec![
            github::GhRelease {
                tag: "draft".to_string(),
                prerelease: false,
                draft: true,
                body: String::new(),
                published_at: None,
                assets: vec![asset("game.zip", 1)],
            },
            github::GhRelease {
                tag: "v1".to_string(),
                prerelease: false,
                draft: false,
                body: String::new(),
                published_at: None,
                assets: vec![
                    asset("notes.txt", 1),
                    github::GhAsset {
                        name: "no-url.zip".to_string(),
                        size: 1,
                        browser_download_url: String::new(),
                        api_url: String::new(),
                    },
                ],
            },
        ];
        let groups = group_release_versions(&source, "https://github.com", false, &releases);
        assert!(groups.is_empty());
        // With a token the API url is used, so the same asset is offered.
        let with_token = group_release_versions(&source, "https://github.com", true, &releases);
        assert!(with_token.is_empty());
    }

    #[test]
    fn version_dropdown_gives_each_version_its_own_suffixed_file() {
        let source = source(SourceKind::GitHub, true);
        let releases = vec![
            github::GhRelease {
                tag: "v2".to_string(),
                prerelease: false,
                draft: false,
                body: String::new(),
                published_at: None,
                assets: vec![asset("game.zip", 20)],
            },
            github::GhRelease {
                tag: "v1".to_string(),
                prerelease: false,
                draft: false,
                body: String::new(),
                published_at: None,
                assets: vec![asset("game.zip", 10)],
            },
        ];
        let groups = group_release_versions(&source, "https://github.com", false, &releases);
        let game = &groups[0].versions;
        // One key, so the dropdown groups them, but distinct files on disk.
        assert_eq!(game[0].group_key, game[1].group_key);
        assert_eq!(game[0].file_name, "game-v2.zip");
        assert_eq!(game[1].file_name, "game-v1.zip");
        assert_ne!(game[0].destination, game[1].destination);
    }

    #[test]
    fn run_versions_label_runs_and_skip_expired_artifacts() {
        let source = source(SourceKind::Actions, false);
        let run = |id: i64, number: i64| github::GhRun {
            id,
            name: "vpinmame".to_string(),
            status: "completed".to_string(),
            conclusion: "success".to_string(),
            head_branch: "master".to_string(),
            run_number: number,
            created_at: None,
            artifacts_url: String::new(),
        };
        let artifact = |name: &str, expired: bool| github::GhArtifact {
            id: 1,
            name: name.to_string(),
            size: 7,
            archive_download_url: format!("https://download.invalid/{name}.zip"),
            expired,
        };
        let newest = run(100, 12);
        let older = run(90, 11);
        let runs = vec![
            (&newest, vec![artifact("game.zip", false), artifact("gone.zip", true)]),
            (&older, vec![artifact("game.zip", false)]),
        ];

        let groups = group_run_versions(&source, "https://github.com", &runs);
        assert_eq!(groups.len(), 1);
        let group = &groups[0];
        assert_eq!(group.group_key, "game.zip");
        assert_eq!(group.versions.len(), 2);
        assert_eq!(group.versions[0].version_label, "run #12");
        assert_eq!(group.versions[1].version_label, "run #11");
        assert_eq!(
            group.versions[1].link_url,
            "https://github.com/owner/repo/actions/runs/90"
        );
        assert!(group.versions[0].json_accept);
    }

    #[test]
    fn apply_names_sanitizes_the_key_and_builds_the_destination() {
        let source = source(SourceKind::GitHub, false);
        let mut file = PendingFile {
            source_name: "demo".to_string(),
            url: "https://download.invalid/x".to_string(),
            link_url: String::new(),
            file_name: "sub/game:win.zip".to_string(),
            group_key: String::new(),
            version_label: "v1".to_string(),
            size: None,
            release_tag: "v1".to_string(),
            changelog: String::new(),
            published_at: None,
            json_accept: false,
            destination: String::new(),
            from_release: false,
            overwrite: false,
        };
        apply_names(&source, &mut file);
        // Only the last path segment survives, and path-hostile characters
        // become underscores. Key and file name stay in step. ':' is hostile
        // on Windows only, so it survives on unix.
        let sanitized = if cfg!(windows) {
            "game_win.zip"
        } else {
            "game:win.zip"
        };
        assert_eq!(file.file_name, sanitized);
        // The group key is name-only: separators normalize, case folds.
        assert_eq!(
            file.group_key,
            if cfg!(windows) {
                "game-win.zip"
            } else {
                "game:win.zip"
            }
        );
        assert_eq!(
            file.destination,
            Path::new("out").join(sanitized).to_string_lossy()
        );
    }

    #[test]
    fn a_version_pick_forces_only_its_own_rows() {
        let source = source(SourceKind::Actions, false);
        let mut options = Options::default();
        let mut file = PendingFile {
            source_name: "demo".to_string(),
            url: "https://download.invalid/x".to_string(),
            link_url: String::new(),
            file_name: "dmdext.zip".to_string(),
            group_key: "dmdext".to_string(),
            version_label: "run #40".to_string(),
            size: Some(1024),
            release_tag: "40".to_string(),
            changelog: String::new(),
            published_at: None,
            json_accept: false,
            destination: String::new(),
            from_release: false,
            overwrite: false,
        };
        apply_names(&source, &mut file);
        // The row the check put there: a file of the right size stays skippable.
        assert!(!forces(&file, &options));
        // The row a version pick moved: its bytes belong at that path.
        file.overwrite = true;
        assert!(forces(&file, &options));
        // `-f` says so for every row, moved or not.
        file.overwrite = false;
        options.force = true;
        assert!(forces(&file, &options));
    }

    #[test]
    fn options_parse_the_version_switch() {
        let options = Options::parse(&["-V".to_string()]).expect("parses");
        assert!(options.show_version);
        assert_eq!(options.gui, None);
        assert!(Options::parse(&["--version".to_string()])
            .expect("parses")
            .show_version);
    }

    #[test]
    fn the_gui_switch_is_an_option_not_a_default() {
        assert_eq!(Options::parse(&[]).expect("parses").gui, None);
        assert_eq!(
            Options::parse(&["--gui".to_string()]).expect("parses").gui,
            Some(true)
        );
        assert_eq!(
            Options::parse(&["--no-gui".to_string()]).expect("parses").gui,
            Some(false)
        );
    }

    #[test]
    fn the_config_gui_key_names_the_entry_point_that_gets_the_window() {
        let headless = config_with_gui_mode(GuiMode::Off);
        let launcher_only = config_with_gui_mode(GuiMode::Launcher);
        let cli_only = config_with_gui_mode(GuiMode::Cli);
        let both = config_with_gui_mode(GuiMode::Always);
        let no_flag = Options::parse(&[]).expect("parses");

        // A `saishin-cli` typed in a terminal: no flag means no window, which is
        // what gui = true has always given a terminal run in practice, and what
        // gui = true silently stopped being once the key opened a window here.
        assert!(!use_gui(&no_flag, &headless, false));
        assert!(!use_gui(&no_flag, &launcher_only, false));
        assert!(use_gui(&no_flag, &cli_only, false));
        assert!(use_gui(&no_flag, &both, false));

        // The icon's launcher: gui = launcher (today's `true`) opens the window,
        // and gui = cli keeps that run headless.
        assert!(!use_gui(&no_flag, &headless, true));
        assert!(use_gui(&no_flag, &launcher_only, true));
        assert!(!use_gui(&no_flag, &cli_only, true));
        assert!(use_gui(&no_flag, &both, true));
    }

    #[test]
    fn command_line_gui_flags_win_over_the_config() {
        let headless = config_with_gui_mode(GuiMode::Off);
        let graphical = config_with_gui_mode(GuiMode::Always);
        assert!(use_gui(
            &Options::parse(&["--gui".to_string()]).expect("parses"),
            &headless,
            false
        ));
        assert!(!use_gui(
            &Options::parse(&["--no-gui".to_string()]).expect("parses"),
            &graphical,
            true
        ));
    }

    /// A config differing only in `[general] gui`.
    fn config_with_gui_mode(gui: GuiMode) -> AppConfig {
        AppConfig {
            base_directory: String::new(),
            default_out_dir: String::new(),
            github_api_url: "https://api.github.com".to_string(),
            keyring_service: "saishin".to_string(),
            window_centered: true,
            close_on_finish: false,
            gui,
            releases: 10,
            sources: Vec::new(),
        }
    }

    #[test]
    fn version_string_names_the_build() {
        let line = version_string();
        assert!(line.starts_with("saishin "));
        assert!(line.contains(env!("SAISHIN_VERSION")));
        // Same shape as Cargo.toml, so a release tag can be checked against it.
        assert_eq!(env!("SAISHIN_VERSION"), env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn version_group_key_drops_version_build_and_commit_tokens() {
        // Real asset and artifact names: the version rides in the name, so an
        // exact comparison would only ever match within one release.
        assert_eq!(version_group_key("dmdext-v2.5.0-x64.zip"), "dmdext-x64.zip");
        assert_eq!(
            version_group_key("VPinMAME-sc-3.7.0-1038-aed5459-win-x86.zip"),
            "vpinmame-sc-win-x86.zip"
        );
        assert_eq!(
            version_group_key("VPinballX_BGFX-10.8.1-6480-8ac5b79c5-windows-x64-Release.zip"),
            "vpinballx-bgfx-windows-x64-release.zip"
        );
        assert_eq!(version_group_key("FlexDMD.zip"), "flexdmd.zip");
        // Version glued to the extension, and the same artifact one release older.
        assert_eq!(version_group_key("VPinballX.starter-1.8.zip"), "vpinballx.starter.zip");
        assert_eq!(
            version_group_key("libpinmame-3.7.0-1038-aed5459-macos.tar.gz"),
            "libpinmame-macos.tar.gz"
        );
    }

    #[test]
    fn version_group_key_keeps_the_tokens_that_tell_artifacts_apart() {
        // Architectures and variants stay, so they never share a dropdown.
        assert_ne!(
            version_group_key("dmdext-v2.5.0-x64.zip"),
            version_group_key("dmdext-v2.5.0-x86.zip")
        );
        assert_ne!(
            version_group_key("dmdext-v2.5.0-x64.msi"),
            version_group_key("dmdext-v2.5.0-x64.zip")
        );
        assert_ne!(
            version_group_key("VPinballX-10.8.1-6480-a-windows-x64-Release.zip"),
            version_group_key("VPinballX_BGFX-10.8.1-6480-a-windows-x64-Release.zip")
        );
        // A short number is a name, not a build number.
        assert_ne!(version_group_key("two_balls_2.zip"), version_group_key("two_balls_3.zip"));
        assert_eq!(version_group_key("arm64-x64-x86_64.zip"), "arm64-x64-x86-64.zip");
        // A name made only of version tokens stays one group of its own.
        assert_eq!(version_group_key("1.2.3.zip"), "1.2.3.zip");
        assert_eq!(version_group_key(""), "");
    }

    #[test]
    fn version_dropdown_groups_version_named_assets_of_older_releases() {
        // The reported bug: only a source whose asset name is stable (FlexDMD)
        // produced a dropdown. Names carrying the version must group too.
        let source = source(SourceKind::GitHub, false);
        let releases = vec![
            github::GhRelease {
                tag: "v2.5.0".to_string(),
                prerelease: false,
                draft: false,
                body: String::new(),
                published_at: None,
                assets: vec![asset("dmdext-v2.5.0-x64.zip", 100), asset("dmdext-v2.5.0-x86.zip", 90)],
            },
            github::GhRelease {
                tag: "v2.4.0".to_string(),
                prerelease: false,
                draft: false,
                body: String::new(),
                published_at: None,
                assets: vec![asset("dmdext-v2.4.0-x64.zip", 80), asset("dmdext-v2.4.0-x86.zip", 70)],
            },
            github::GhRelease {
                tag: "v2.3.1".to_string(),
                prerelease: false,
                draft: false,
                body: String::new(),
                published_at: None,
                assets: vec![asset("dmdext-v2.3.1-x64.zip", 60)],
            },
        ];

        let groups = group_release_versions(&source, "https://github.com", false, &releases);
        assert_eq!(groups.len(), 2, "x64 and x86 stay separate groups");

        let x64 = groups.iter().find(|g| g.group_key == "dmdext-x64.zip").expect("x64 group");
        assert_eq!(x64.versions.len(), 3);
        assert_eq!(x64.versions[0].file_name, "dmdext-v2.5.0-x64.zip");
        assert_eq!(x64.versions[2].file_name, "dmdext-v2.3.1-x64.zip");
        assert_eq!(x64.versions[2].release_tag, "v2.3.1");

        let x86 = groups.iter().find(|g| g.group_key == "dmdext-x86.zip").expect("x86 group");
        assert_eq!(x86.versions.len(), 2);
    }

    #[test]
    fn run_versions_group_across_runs_whose_names_carry_the_version() {
        let source = source(SourceKind::Actions, false);
        let newest = run(1_000, 6_241);
        let older = run(999, 6_240);
        let runs = vec![
            (
                &newest,
                vec![artifact_named(
                    "VPinballX-10.8.1-6480-8ac5b79c5-windows-x64-Release.zip",
                    20,
                )],
            ),
            (
                &older,
                vec![artifact_named(
                    "VPinballX-10.8.1-6477-099c8a386-windows-x64-Release.zip",
                    19,
                )],
            ),
        ];

        let groups = group_run_versions(&source, "https://github.com", &runs);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].group_key, "vpinballx-windows-x64-release.zip");
        assert_eq!(groups[0].versions.len(), 2);
        assert_eq!(groups[0].versions[0].version_label, "run #6241");
        assert_eq!(groups[0].versions[1].version_label, "run #6240");
    }

    fn dated(day: i64) -> Option<DateTime<Utc>> {
        Some(Utc.timestamp_opt(day, 0).unwrap())
    }

    fn release(tag: &str, day: i64, assets: Vec<github::GhAsset>) -> github::GhRelease {
        github::GhRelease {
            tag: tag.to_string(),
            prerelease: false,
            draft: false,
            body: String::new(),
            published_at: dated(day),
            assets,
        }
    }

    /// **A release asset of a name the workflow also uploads joins the run's
    /// group.** The two halves of an actions source's versions agree on the group
    /// key, which is the file's name with the version dropped, so one artifact has
    /// one dropdown that walks runs and releases in date order, newest first.
    #[test]
    fn actions_versions_merge_the_releases_into_the_run_groups() {
        let source = source(SourceKind::Actions, false);
        // The workflow's artifact arrives as `game.zip`, the release's asset is
        // named that, so the two are the same file's versions.
        let newest = run(1_000, 12);
        let mut groups =
            group_run_versions(&source, "https://github.com", &[(&newest, vec![artifact_named("game", 20)])]);
        merge_release_versions(
            &mut groups,
            group_release_versions(
                &source,
                "https://github.com",
                false,
                &[release("v2", 5_000, vec![asset("game.zip", 30)])],
            ),
        );

        assert_eq!(groups.len(), 1, "the release joined the run's group, it did not start one");
        let versions = &groups[0].versions;
        assert_eq!(versions.len(), 2);
        // The dated release leads; the run carries no date, so its age is not
        // known and it goes last.
        assert_eq!(versions[0].version_label, "v2");
        assert_eq!(versions[1].version_label, "run #12");
        // The menu lists releases and leaves runs to the dropdown, and this flag
        // is the whole of that difference.
        assert!(versions[0].from_release, "the release asset says it is one");
        assert!(!versions[1].from_release, "the artifact is not a release");
    }

    /// **A release asset the workflow never uploads is an artifact of its own.**
    /// The source's rows and dropdowns are keyed by the file's name, so a published
    /// build of a file no run carries arrives as a new group, and its tag is the
    /// version a row for it can walk back to.
    #[test]
    fn actions_versions_add_a_group_for_an_asset_only_the_releases_carry() {
        let source = source(SourceKind::Actions, false);
        let newest = run(1_000, 12);
        let mut groups =
            group_run_versions(&source, "https://github.com", &[(&newest, vec![artifact_named("game", 20)])]);
        // Two releases, newest first as the API lists them, and a `setup.zip`
        // asset only the newest one has.
        merge_release_versions(
            &mut groups,
            group_release_versions(
                &source,
                "https://github.com",
                false,
                &[
                    release("v2", 5_000, vec![asset("game.zip", 30), asset("setup.zip", 3)]),
                    release("v1", 4_000, vec![asset("game.zip", 25)]),
                ],
            ),
        );

        let game = groups.iter().find(|group| group.group_key == "game.zip").expect("game.zip");
        let labels: Vec<&str> = game
            .versions
            .iter()
            .map(|version| version.version_label.as_str())
            .collect();
        assert_eq!(labels, ["v2", "v1", "run #12"], "the releases interleave with the runs by date");
        let setup = groups
            .iter()
            .find(|group| group.group_key == "setup.zip")
            .expect("the release's own asset became a group");
        assert_eq!(setup.versions.len(), 1);
        assert_eq!(setup.versions[0].version_label, "v2");
    }

    /// **A release asset's name is read as it stands, and with a `*` added**: a
    /// source naming `dmdext` reaches the asset `dmdext.zip`, and a source
    /// filtering `*.zip` is not widened into a `notes.txt` asset that belongs to
    /// no download it asked for.
    #[test]
    fn release_assets_are_filtered_by_their_published_names() {
        let mut source = source(SourceKind::Actions, false);
        source.filters = vec!["dmdext".to_string(), "!*-x86".to_string()];
        let groups = group_release_versions(
            &source,
            "https://github.com",
            false,
            &[release(
                "v2",
                5_000,
                vec![asset("dmdext.zip", 30), asset("dmdext-x86.zip", 20), asset("notes.txt", 3)],
            )],
        );
        let keys: Vec<&str> = groups.iter().map(|group| group.group_key.as_str()).collect();
        assert_eq!(keys, ["dmdext.zip"], "the tag reached the zipped asset, the x86 and notes ones are out");
    }

    #[test]
    fn version_cell_label_shows_names_only_when_the_group_needs_them() {
        let source = source(SourceKind::GitHub, false);
        let mut versioned = PendingFile {
            source_name: "demo".to_string(),
            url: "https://download.invalid/a".to_string(),
            link_url: String::new(),
            file_name: "dmdext-v2.5.0-x64.zip".to_string(),
            group_key: String::new(),
            version_label: "v2.5.0".to_string(),
            size: None,
            release_tag: "v2.5.0".to_string(),
            changelog: String::new(),
            published_at: None,
            json_accept: false,
            destination: String::new(),
            from_release: false,
            overwrite: false,
        };
        apply_names(&source, &mut versioned);
        assert_eq!(
            gui::version_cell_label(&versioned, true),
            "v2.5.0  -  dmdext-v2.5.0-x64.zip"
        );
        assert_eq!(gui::version_cell_label(&versioned, false), "v2.5.0");

        let mut plain = versioned.clone();
        plain.file_name = "FlexDMD.zip".to_string();
        plain.version_label = String::new();
        assert_eq!(gui::version_cell_label(&plain, true), "FlexDMD.zip");
    }

    #[test]
    fn github_web_base_default_is_github_com() {
        let config = AppConfig {
            base_directory: String::new(),
            default_out_dir: String::new(),
            github_api_url: "https://api.github.com".to_string(),
            keyring_service: "saishin".to_string(),
            window_centered: true,
            close_on_finish: false,
            gui: GuiMode::Off,
            releases: 10,
            sources: Vec::new(),
        };
        assert_eq!(github_web_base(&config), "https://github.com");
    }

    #[test]
    fn github_web_base_enterprise_keeps_web_host() {
        let config = AppConfig {
            base_directory: String::new(),
            default_out_dir: String::new(),
            github_api_url: "https://ghe.example.com/api/v3".to_string(),
            keyring_service: "saishin".to_string(),
            window_centered: true,
            close_on_finish: false,
            gui: GuiMode::Off,
            releases: 10,
            sources: Vec::new(),
        };
        assert_eq!(github_web_base(&config), "https://ghe.example.com");
    }

    #[cfg(windows)]
    #[test]
    fn the_token_ask_names_the_sources_waiting_on_it() {
        let mut public = source(SourceKind::GitHub, false);
        public.name = "flexdmd".to_string();
        let mut private = source(SourceKind::GitHub, false);
        private.name = "vpinball".to_string();
        private.private = true;
        let mut builds = source(SourceKind::Actions, false);
        builds.name = "vpinball-builds".to_string();

        // A public release source is answered without a token, so it does not ask.
        assert_eq!(waiting_names(&[&public], &[]), "this source");
        assert_eq!(
            waiting_names(&[&private], &[&builds]),
            "vpinball, vpinball-builds"
        );
        assert_eq!(waiting_names(&[&public], &[&builds]), "vpinball-builds");
    }

    #[cfg(windows)]
    #[test]
    fn the_token_ask_carries_everything_the_window_has_to_say() {
        // The box is up before the window is, so the box has to be the whole ask:
        // who is waiting, which token to make, and what each answer does.
        let text = token_box_text("vpinball-builds");
        assert!(text.contains("vpinball-builds"));
        assert!(text.contains("github.com/settings/tokens"));
        assert!(text.contains("Generate new token (classic)"));
        assert!(text.contains("public_repo"), "the measured minimum scope");
        // The paragraph breaks are the box's layout: a wall of one line is not a
        // thing to read in a dialog.
        assert!(text.contains("are: vpinball-builds.\n\nMake one at"));
        assert!(text.contains("cannot be granted to it.\n\nYes opens"));
        assert!(text.contains("window is closed.\nNo runs on"));
        assert!(text.contains("Yes opens a command prompt running --login"));
        assert!(text.contains("No runs on without a token"));
        assert!(!text.contains("ghp_"), "the box carries no token shape");
    }

    #[cfg(windows)]
    #[test]
    fn a_run_without_a_token_says_what_it_is_good_for() {
        let line = without_a_token("vpinball-builds");
        assert!(line.starts_with("Running without a token: "));
        assert!(line.contains("60 calls an hour"));
        assert!(line.contains("downloads are refused"));
    }
}

fn print_usage() {
    println!(
        "\
saishin - download official releases from GitHub and other sources

USAGE
  saishin [saishin.ini] [options]

OPTIONS
  -c, --config <path>    Configuration file (default: ./saishin.ini)
  -s, --source <name>    Run only this source (repeatable)
      --dry-run          List what would be downloaded, download nothing
  -f, --force            Re-download and overwrite even when up to date
      --non-interactive  Never prompt; fail if credentials are missing
      --login            Store or replace the GitHub token, then exit
      --logout           Remove the stored GitHub token, then exit
  -q, --quiet            Suppress progress and informational output
      --gui              Open the selection window; a terminal run is headless
                         without it, whatever [general] gui says
      --no-gui           Run headless, ignoring [general] gui
  -V, --version          Show the version, commit and target, then exit
  -h, --help             Show this help

EXIT CODES
  0  success
  1  configuration error
  2  download error
  3  authentication error
130  interrupted"
    );
}
