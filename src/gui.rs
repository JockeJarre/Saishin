use crate::downloader::format_bytes;
use crate::error::AppError;
use crate::PendingFile;
use crate::Options;
use crate::config::{self, AppConfig, ConfigModel, EditableSource, SourceKind};
use crate::collect_new;
use crate::sources_note;
use crate::config::SourceConfig;
use crate::log::{self, Level};
use std::time::Duration;
use crate::downloader::take_partials;
use crate::downloader::Downloader;
use crate::prune_old_files;
use crate::download_pending;
use crate::ProgressSink;
use crate::WorkState;
use eframe::App;
use eframe::egui;
use eframe::run_native;
use std::thread;
use tokio::runtime::Builder;
use std::sync::{Arc, Mutex};
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::collections::HashMap;

struct GuiJob {
    sources: Vec<SourceConfig>,
    config: AppConfig,
    token: Option<String>,
    options: Options,
}

struct GuiResult {
    updated: Mutex<Vec<String>>,
}

#[derive(Clone, Copy)]
enum Phase {
    /// The window is on screen, the sources are being asked.
    Loading,
    Selecting,
    Downloading,
    Done,
    Cancelled,
    Failed,
}

/// True when the end state has a run to continue. A run that stopped with files
/// picked can start them again from where they left off - the pieces on disk are
/// what the transfer continues from - while a finished run has nothing left to
/// do, and a window that never started a download has no files to continue.
fn can_resume(phase: Phase, chosen: &[usize]) -> bool {
    !chosen.is_empty() && matches!(phase, Phase::Cancelled | Phase::Failed)
}

/// The rows a run's sources offer, as the worker thread delivers them. The
/// window is already on screen while this is `Working`, which is what lets the
/// log strip narrate a fetch of several seconds: the window is not something a
/// finished fetch hands over, it is the thing the fetch reports into.
enum LoadState {
    Working,
    Ready {
        entries: Vec<PendingFile>,
        versions: HashMap<(String, String), Vec<PendingFile>>,
        /// "2 of 3 sources answered" when a source was refused, nothing when all
        /// of them answered. The refusals themselves are in the strip below; this
        /// is the heading that makes a user look at it.
        note: Option<String>,
    },
    Failed(String),
}

#[derive(Clone, Copy)]
enum RowState {
    Pending,
    Downloading,
    /// The file is down and being unpacked: a wait of its own, and drawn as one.
    Extracting,
    Done,
}

/// The colors a row's mark wears. The mark is the whole of a row's telling: a
/// spinning circle is a transfer, this amber square an archive being unpacked,
/// this green check a file that is finished, this grey ring a row a cancel
/// stopped while it was busy. The name beside the mark is the row's only text,
/// so no word has to repeat what the drawing says.
const UNZIP_MARK: egui::Color32 = egui::Color32::from_rgb(224, 165, 60);
const DONE_MARK: egui::Color32 = egui::Color32::from_rgb(60, 180, 90);
const STOPPED_MARK: egui::Color32 = egui::Color32::from_rgb(150, 150, 150);
/// A mark's cell: square, and the size of the spinner that fills it.
const MARK_SIZE: f32 = 16.0;
/// The end screen shows the list and asks its question and answers, so the list
/// takes the rows it has and at most this much height.
const END_LIST_MAX_HEIGHT: f32 = 220.0;
/// The end screen's dismiss button. Two letters need little room, and the run's
/// last press should not be aimed at a small target, so it is a button of a size
/// a hand finds in one look.
const OK_WIDTH: f32 = 72.0;
const OK_HEIGHT: f32 = 26.0;
/// The list's source cell, in pixels. A cell is a `Grid` column's width, a
/// truncating label asks for as little as it can get away with, and the columns
/// of a list that changes as a run moves want a width that does not move with
/// the text - so the cell is this wide and its text is cut to it.
const ROW_SOURCE_WIDTH: f32 = 150.0;
const ROW_CELL_HEIGHT: f32 = 20.0;
/// The right-click release menu. Release tags run `v1.0.0`, so the width is a
/// tag plus the count of files the pick brings; the height is what a source's
/// whole `releases` window needs, and past that the menu scrolls.
const RELEASE_MENU_WIDTH: f32 = 260.0;
const RELEASE_MENU_HEIGHT: f32 = 260.0;

/// The mark for a file being unzipped: a square turning where the download's
/// circle spins, in an amber no download wears. The motion is the same, so the
/// row keeps saying "busy"; the shape and the color say it is the second wait.
fn paint_unzipping(ui: &egui::Ui, rect: egui::Rect) {
    // Turns, not seconds: the clock is a seconds counter that grows all day, and
    // the fraction of a turn is the only part of it that draws.
    let turns = (ui.input(|i| i.time) * 0.35).rem_euclid(1.0) as f32;
    let center = rect.center();
    let radius = rect.width().min(rect.height()) * 0.34;
    let stroke = egui::Stroke::new(2.0_f32, UNZIP_MARK);
    let corners: Vec<egui::Pos2> = (0..5)
        .map(|i| {
            let angle = turns * std::f32::consts::TAU + std::f32::consts::FRAC_PI_2 * (i as f32);
            center + egui::vec2(angle.cos() * radius, angle.sin() * radius)
        })
        .collect();
    ui.painter().add(egui::Shape::line(corners, stroke));
}

/// The mark of a row, in its cell, for as long as the row is on screen. The run
/// that owns the row says which marks move: while it runs, a transfer and an
/// archive spin; when it is over, a row that was busy takes a still grey ring,
/// because a mark turning over a run that has ended says the run is still going.
fn row_mark(ui: &egui::Ui, rect: egui::Rect, state: RowState, running: bool) {
    match state {
        RowState::Pending => {}
        RowState::Done => {
            let stroke = egui::Stroke::new(2.0_f32, DONE_MARK);
            ui.painter().line_segment([egui::pos2(rect.left() + 3.0, rect.center().y), egui::pos2(rect.center().x, rect.bottom() - 4.0)], stroke);
            ui.painter().line_segment([egui::pos2(rect.center().x, rect.bottom() - 4.0), egui::pos2(rect.right() - 3.0, rect.top() + 3.0)], stroke);
        }
        RowState::Downloading if running => egui::Spinner::new().size(MARK_SIZE).paint_at(ui, rect),
        RowState::Extracting if running => paint_unzipping(ui, rect),
        RowState::Downloading | RowState::Extracting => {
            // The shape of the transfer, in a grey that is neither busy nor
            // finished, and standing still: this row was mid-flight.
            let stroke = egui::Stroke::new(2.0_f32, STOPPED_MARK);
            ui.painter().circle_stroke(rect.center(), rect.width() * 0.34, stroke);
        }
    }
}

/// The size of a half downloaded file, as the question lists it. "gone" is an
/// answer the list can show: the file is one the run left, and anything may
/// have happened to it in the meantime.
fn partial_size(path: &str) -> String {
    std::fs::metadata(path)
        .map(|meta| format_bytes(meta.len()))
        .unwrap_or_else(|_| "gone".to_string())
}

struct GuiProgress {
    phase: Phase,
    done: usize,
    total: usize,
    message: String,
    /// The heading of the end state. Empty means "the phase says it", which is
    /// how the download worker leaves it; the load path sets its own words.
    heading: String,
    rows: Vec<RowState>,
    /// The half downloaded files a cancelled run left on disk, and what the
    /// window is asking about. Emptied by the answer.
    partials: Vec<String>,
    /// The window's own words about the answer to that question.
    answer: String,
}

struct ArtifactEntry {
    file: PendingFile,
    selected: bool,
    /// Older releases (or workflow runs) of the same artifact, newest first.
    versions: Vec<PendingFile>,
    version_index: usize,
    /// Rows offering exactly the same versions (the files of one release, or
    /// of one workflow run) share one dropdown. `None` when the row has no
    /// versions to offer.
    family: Option<usize>,
}

/// Rows sharing one version dropdown: one release or one workflow run usually
/// carries several files (architectures, installers), and picking a version
/// there has to switch all of them, not just the row the dropdown sits on.
struct VersionFamily {
    rows: Vec<usize>,
    /// The versions every row of the family offers, newest first.
    labels: Vec<String>,
    picked: usize,
}

/// True when `row` is the row of `family` that draws the version dropdown.
fn is_family_owner(families: &[VersionFamily], family: usize, row: usize) -> bool {
    families
        .get(family)
        .map(|family| family.rows.first() == Some(&row))
        .unwrap_or(false)
}

/// Give every row from `from` on its version family. Rows that offer exactly
/// the same versions (the files of one release, or of one workflow run) share
/// one dropdown, so picking a version there switches all of them. The families
/// already built are kept, and a row whose versions match one of them joins it,
/// which is what lets rows arrive after the window opened - a run picked from
/// the right-click menu below - without re-numbering the rows on screen.
fn assign_families(entries: &mut [ArtifactEntry], families: &mut Vec<VersionFamily>, from: usize) {
    // A family is keyed by the versions it offers, the same key `new` uses:
    // the source, and the list of its labels.
    let mut by_labels: HashMap<(String, Vec<String>), usize> = HashMap::new();
    for (index, family) in families.iter().enumerate() {
        let Some(&row) = family.rows.first() else { continue };
        let Some(entry) = entries.get(row) else { continue };
        by_labels.insert((entry.file.source_name.clone(), family.labels.clone()), index);
    }
    for index in from..entries.len() {
        let Some(entry) = entries.get_mut(index) else { continue };
        if entry.family.is_some() || entry.versions.is_empty() {
            continue;
        }
        let labels: Vec<String> = entry
            .versions
            .iter()
            .map(|version| version_cell_label(version, false))
            .collect();
        let key = (entry.file.source_name.clone(), labels.clone());
        match by_labels.get(&key) {
            Some(family) => {
                let family = *family;
                if let Some(family) = families.get_mut(family) {
                    family.rows.push(index);
                }
                entry.family = Some(family);
            }
            None => {
                by_labels.insert(key, families.len());
                families.push(VersionFamily {
                    rows: vec![index],
                    labels,
                    picked: entry.version_index,
                });
                entry.family = Some(families.len() - 1);
            }
        }
    }
}

/// One GitHub release a source can offer, as the right-click menu lists it: the
/// tag the menu shows, and the assets of that release the source's filters
/// accept. Built from the version groups, which for an actions source carry the
/// repository's releases next to its workflow runs - so the menu has releases to
/// offer for a source the check found nothing new for: those files are in the
/// groups, they just never became rows.
#[derive(Clone)]
struct ReleaseOffer {
    label: String,
    files: Vec<PendingFile>,
    /// The release's date, for the menu's order. A release with no date sorts
    /// last, as nothing says it is the newest.
    when: i64,
}

/// The releases of one source's artifacts, newest first, as the menu lists them.
/// Only files that came off a release count - an actions source's groups also
/// carry its workflow runs, and those are the dropdown's, not the menu's. The
/// groups arrive per artifact, so releases are collected across them: a tag seen
/// in two groups is one release carrying two of the source's files, which is
/// what makes the menu say what a pick brings down.
fn release_offers(versions: &[Vec<PendingFile>]) -> Vec<ReleaseOffer> {
    let mut offers: Vec<ReleaseOffer> = Vec::new();
    for group in versions {
        for version in group {
            if !version.from_release {
                continue;
            }
            let label = version.version_label.trim();
            if label.is_empty() {
                continue;
            }
            let when = version
                .published_at
                .map(|at| at.timestamp())
                .unwrap_or(i64::MIN);
            match offers.iter_mut().find(|offer| offer.label == label) {
                Some(offer) => {
                    offer.when = offer.when.max(when);
                    if !offer.files.iter().any(|file| file.url == version.url) {
                        offer.files.push(version.clone());
                    }
                }
                None => offers.push(ReleaseOffer {
                    label: label.to_string(),
                    files: vec![version.clone()],
                    when,
                }),
            }
        }
    }
    // Newest first: the menu is read top down, and the release the repository
    // published last is the one a pointer stops on. `sort_by_key` is stable, so
    // releases sharing a date keep the order the API listed them in.
    offers.sort_by_key(|offer| std::cmp::Reverse(offer.when));
    offers
}

/// Points one row at `file`, and the family that row belongs at with it: a
/// family shares one dropdown, so its pick has to name the run every row of
/// it was just switched to. A row a pick moved is told to replace the file at
/// its destination: the names workflow artifacts land under do not carry the
/// run, so what sits there is a file from another version, and a plain
/// download would read it as up to date and skip it. A row the pick leaves on
/// the version it already showed keeps the plain rule, which is what lets a
/// stopped run continue where it left off.
fn set_row_to_version(entries: &mut [ArtifactEntry], families: &mut [VersionFamily], row: usize, file: &PendingFile) {
    let family = {
        let Some(entry) = entries.get_mut(row) else { return };
        if entry.file.url != file.url {
            // A transfer of the old file that stopped early left pieces at the
            // path it was writing, and a transfer resuming from them would put
            // the old build's bytes at the front of the new one. A workflow
            // artifact lands under a name that carries no run number, so a pick
            // usually writes over the very path the old file owns, and its
            // pieces go with the pick. A source with `version_suffix` gives
            // every version a name of its own, and there the pick takes a
            // different path, so the pieces at the one being left are the old
            // version's own and stay resumable.
            if entry.file.destination == file.destination {
                crate::downloader::abandon_pieces(&entry.file.destination);
            }
            entry.file = file.clone();
            entry.file.overwrite = true;
        }
        entry.selected = true;
        if let Some(position) = entry.versions.iter().position(|version| version.url == file.url) {
            entry.version_index = position;
        }
        entry.family
    };
    if let Some(family) = family {
        if let Some(family) = families.get_mut(family) {
            let label = file.version_label.trim();
            if let Some(position) = family.labels.iter().position(|labeled| labeled == label) {
                family.picked = position;
            }
        }
    }
}

/// What the marks and the release menu of a row answer with: the section the
/// marks edit, and the release a menu pick names.
enum RowAction {
    Edit(String),
    Delete(String),
    /// A release picked from a row's menu: the section, and the release's tag.
    Release(String, String),
}

/// One entry of a source's release menu. A release usually carries several of
/// the source's files, and the menu says so, because picking it puts all of them
/// in the list.
fn release_button(ui: &mut egui::Ui, offer: &ReleaseOffer, picked: bool) -> bool {
    let text = if offer.files.len() == 1 {
        offer.label.clone()
    } else {
        format!("{}  ({} files)", offer.label, offer.files.len())
    };
    // The release the rows show now wears the strong face: a menu opened from a
    // row should say which of its entries that row already is.
    let button = ui.button(if picked {
        egui::RichText::new(text).strong()
    } else {
        egui::RichText::new(text)
    });
    let clicked = button.clicked();
    if picked {
        button.on_hover_text("The rows show this release now.");
    }
    clicked
}

/// The release every source's rows show, by lower-cased section name, as the
/// label the menus mark. A release carries every artifact of its source, and the
/// rows of one source share their labels, so the first row that has a dropdown
/// answers for all of them. A source with no rows (nothing new was found) shows
/// nothing, and says so with an empty label.
fn source_picks(entries: &[ArtifactEntry], families: &[VersionFamily]) -> HashMap<String, String> {
    let mut picks: HashMap<String, String> = HashMap::new();
    for entry in entries {
        let key = entry.file.source_name.to_lowercase();
        if picks.contains_key(&key) {
            continue;
        }
        let label = match entry.family {
            Some(family) => {
                let family = &families[family];
                family
                    .labels
                    .get(family.picked)
                    .cloned()
                    .unwrap_or_default()
            }
            // A row with no dropdown carries its version on its own.
            None => entry.file.version_label.trim().to_string(),
        };
        picks.insert(key, label);
    }
    picks
}

/// The right-click menu of one source: the releases its repository published,
/// newest first, as many as the source's `releases` window reaches. `picked` is
/// the release the rows already show. The list scrolls, so a source with a long
/// history does not make a menu taller than the window. Returns the release the
/// pointer left the menu on.
fn release_menu(ui: &mut egui::Ui, offers: &[ReleaseOffer], picked: &str) -> Option<String> {
    // The popup sizes itself to its content, and a scroll area measures a
    // column of buttons, which is narrower than a tag plus its count.
    ui.set_min_width(RELEASE_MENU_WIDTH);
    ui.weak(format!("releases ({} shown)", offers.len()));
    let mut chosen: Option<String> = None;
    egui::ScrollArea::vertical()
        .max_height(RELEASE_MENU_HEIGHT)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            for offer in offers {
                if release_button(ui, offer, offer.label == picked) {
                    chosen = Some(offer.label.clone());
                }
            }
        });
    chosen
}

/// The releases every source with a repository offers, by lower-cased section
/// name. The version map is keyed by (source, artifact), so a source's groups
/// are gathered and read across the artifacts instead of down one of them,
/// which is what turns a list of assets into a list of releases.
///
/// A `github` source is included with an `actions` one: both name a repository,
/// and a `github` source is the common reason a source reports nothing new at
/// all - its newest release is already on disk, which is exactly the source a
/// right-click is asked of. A `url` source names no repository, so it is out.
fn releases_of_sources(
    sources: &[SourceConfig],
    offered: &HashMap<(String, String), Vec<PendingFile>>,
) -> HashMap<String, Vec<ReleaseOffer>> {
    let mut menus: HashMap<String, Vec<ReleaseOffer>> = HashMap::new();
    for source in sources.iter().filter(|source| source.kind != SourceKind::Url) {
        let groups: Vec<Vec<PendingFile>> = offered
            .iter()
            .filter(|((name, _), _)| name.eq_ignore_ascii_case(&source.name))
            .map(|(_, versions)| versions.clone())
            .collect();
        let offers = release_offers(&groups);
        if !offers.is_empty() {
            menus.insert(source.name.to_lowercase(), offers);
        }
    }
    menus
}

/// The web page of the repository a source names, as far as it names one: the
/// address bar of the source's own project. A `url` source has no repository,
/// and a section whose `owner` or `repo` was left out has none either, so both
/// answer with nothing.
fn repository_url(sources: &[SourceConfig], config: &AppConfig, name: &str) -> Option<String> {
    let source = sources.iter().find(|source| source.name.eq_ignore_ascii_case(name))?;
    if source.kind == SourceKind::Url
        || source.owner.trim().is_empty()
        || source.repo.trim().is_empty()
    {
        return None;
    }
    Some(format!(
        "{}/{}/{}",
        crate::github_web_base(config),
        source.owner.trim(),
        source.repo.trim()
    ))
}

/// What a source's name says about the pointer: the releases a right-click
/// brings up, where the source has them, and the page a press opens, where it
/// names a repository. A source with neither answers with no words at all.
fn source_name_tip(has_offers: bool, names_repo: bool) -> Option<&'static str> {
    match (has_offers, names_repo) {
        (true, true) => Some("Right-click for this repository's releases. Press to open its page."),
        (true, false) => Some("Right-click for this repository's releases."),
        (false, true) => Some("Press this name to open the repository's page."),
        (false, false) => None,
    }
}

/// Applies the version picked in a family dropdown to every row of it, so the
/// file names and sizes beside the rows follow the pick. A row the pick moves
/// to another version is told to replace the file at its destination, as a row
/// a release menu moves is: the pick names the version that belongs there.
fn apply_picks(entries: &mut [ArtifactEntry], families: &mut [VersionFamily], picks: Vec<(usize, usize)>) {
    for (family_index, label_index) in picks {
        let Some(family) = families.get_mut(family_index) else { continue };
        let Some(label) = family.labels.get(label_index).cloned() else { continue };
        family.picked = label_index;
        for &row in &family.rows {
            if let Some(entry) = entries.get_mut(row) {
                let position = entry
                    .versions
                    .iter()
                    .position(|version| version_cell_label(version, false) == label);
                if let Some(position) = position {
                    let next = &entry.versions[position];
                    let moved = next.url != entry.file.url;
                    if moved && entry.file.destination == next.destination {
                        // The row is leaving the path its new file now owns, so
                        // the pieces sitting there are of the build the pick
                        // just refused. See `set_row_to_version`.
                        crate::downloader::abandon_pieces(&entry.file.destination);
                    }
                    // A row's word is given by a move and kept by a pick that
                    // only names the version already showing: the rows stay
                    // where the last move put them, so a row a release menu
                    // moved stays a row that has to be written.
                    let word = entry.file.overwrite;
                    entry.version_index = position;
                    entry.file = entry.versions[position].clone();
                    entry.file.overwrite = moved || word;
                }
            }
        }
    }
}

/// Point one source's rows at one of its releases, and answer with what the pick
/// did: rows switched, rows added, rows of the source on screen.
///
/// Every row of the source whose file the release carries is switched to that
/// release's asset, rows the check did not offer are added, and a row the
/// release has nothing for keeps its file. The source's rows are the unit,
/// because a release is a published set of the whole source - its assets belong
/// together, and a menu opened from one row of it names a release the other rows
/// can take too.
fn pick_release(
    entries: &mut Vec<ArtifactEntry>,
    families: &mut Vec<VersionFamily>,
    releases: &HashMap<String, Vec<ReleaseOffer>>,
    offered: &HashMap<(String, String), Vec<PendingFile>>,
    source: &str,
    label: &str,
) -> (usize, usize, usize) {
    let Some(offer) = releases
        .get(&source.to_lowercase())
        .and_then(|offers| offers.iter().find(|offer| offer.label == label))
        .cloned()
    else {
        return (0, 0, entries.len());
    };
    let mut switched = 0usize;
    // Rows already on screen: take the release's asset for the same file.
    for index in 0..entries.len() {
        let Some(entry) = entries.get(index) else { continue };
        if !entry.file.source_name.eq_ignore_ascii_case(source) {
            continue;
        }
        let group = entry.file.group_key.clone();
        let Some(file) = offer
            .files
            .iter()
            .find(|file| file.group_key == group)
            .cloned()
        else {
            continue;
        };
        set_row_to_version(entries, families, index, &file);
        switched += 1;
    }
    // The release's assets no row shows: they were up to date, so the check
    // never offered them. Here they are, as rows a pick brought in.
    let mut added: Vec<PendingFile> = Vec::new();
    for file in &offer.files {
        let known = entries.iter().any(|entry| {
            entry.file.source_name.eq_ignore_ascii_case(source) && entry.file.url == file.url
        });
        if !known {
            added.push(file.clone());
        }
    }
    let added_count = added.len();
    if !added.is_empty() {
        let from = entries.len();
        for mut file in added {
            // The reason the check never offered this file is that it was
            // already at the destination, so only a pick of its release has a
            // reason to want it, and that reason is the release's own bytes.
            file.overwrite = true;
            // A piece at that path is of whatever transfer last wrote it,
            // which is a build the pick did not name.
            crate::downloader::abandon_pieces(&file.destination);
            // The row's dropdown lists the versions of its file, which is what
            // the source's whole offer has for that group - its releases and,
            // for an actions source, its runs too.
            let versions: Vec<PendingFile> = offered
                .iter()
                .find(|((name, key), _)| {
                    name.eq_ignore_ascii_case(&file.source_name) && key == &file.group_key
                })
                .map(|(_, versions)| versions.clone())
                .unwrap_or_default();

            let version_index = versions
                .iter()
                .position(|version| version.url == file.url)
                .unwrap_or(0);
            entries.push(ArtifactEntry {
                file,
                selected: true,
                versions,
                version_index,
                family: None,
            });
        }
        assign_families(entries, families, from);
    }
    let rows = entries
        .iter()
        .filter(|entry| entry.file.source_name.eq_ignore_ascii_case(source))
        .count();
    (switched, added_count, rows)
}

struct SelectionApp {
    entries: Vec<ArtifactEntry>,
    families: Vec<VersionFamily>,
    /// Every version the sources offered, by source and artifact group, as
    /// `collect_new` delivered them. The rows carry the slice of their own
    /// group; this is the whole of it, which is what a right-click menu reads:
    /// the releases of a source's repository, and the files each release
    /// carries, including the files the check did not offer because they were
    /// already up to date.
    offered: HashMap<(String, String), Vec<PendingFile>>,
    /// The releases of the actions sources' repositories, by lower-cased
    /// section name, newest first. Built with the rows, and the whole of what a
    /// row's right-click menu can offer. An `Arc` because the drawing loop
    /// reads it while the rows are borrowed, and cloning it is then one
    /// reference and not the list.
    releases: Arc<HashMap<String, Vec<ReleaseOffer>>>,
    job: Arc<GuiJob>,
    result: Arc<GuiResult>,
    cancel: Arc<AtomicBool>,
    progress: Arc<Mutex<GuiProgress>>,
    /// What the worker thread has found out about the sources.
    load: Arc<Mutex<LoadState>>,
    /// saishin.ini as the editor sees it: the header verbatim, the sections
    /// as editable pairs. Every add, rename and delete is applied here, then
    /// written to the file.
    model: ConfigModel,
    /// The editor's modal state: closed, a form, or the delete question.
    editor: Editor,
    /// The rows the last run was started with, as indexes into `entries`. This
    /// is what a resume starts again: the same files, picked as they now stand
    /// in the rows, so a version swapped in the dropdown is resumed as the
    /// version that is showing.
    chosen: Vec<usize>,
    /// Whether the finished run's **OK** has been given the keys. Once, so the
    /// button answers Enter and Space from the moment the run ends, and so the
    /// focus is not taken back from a button the window's own keys moved to.
    end_focused: bool,
    /// The run's lines as the window shows them: a copy taken when the count of
    /// lines moved, so the list is not cloned on every frame.
    log_lines: Vec<log::Line>,
    log_revision: u64,
    /// The one-frame order to throw the log view to its end: the scroll area
    /// is asked for an offset past the last line and lands on it.
    log_jump: bool,
    /// Whether the log follows new lines. On from the start - and on after
    /// the jump button, whose click means "catch up and stay"; the follow is
    /// only ever off while the view sits away from the end, reading the lines
    /// the run has already written.
    log_stick: bool,
    /// The header logo, uploaded to the GPU on the first frame.
    logo: Option<egui::TextureHandle>,
    shown: bool,
    centered_at_startup: bool,
    window_centered: bool,
}

/// The artifact list is five columns wide and the file names carry the
/// version, the build number and the commit, so it needs room to be readable.
const WINDOW_WIDTH: f32 = 940.0;
/// The height fits the list: the header is one row, so the window does not
/// need the 640 px a header of two stacked rows took.
const WINDOW_HEIGHT: f32 = 520.0;

/// The header logo as raw RGBA8 pixels, decoded and shrunk from the PNG by
/// `build.rs`. Pixels and not PNG bytes on purpose: the embedded bytes are
/// uploaded to the texture as they are, so showing the logo does not need an
/// image decoder at run time.
const LOGO_RGBA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/saishin-logo.rgba"));
/// Pixels on a side of the embedded logo: a quarter of the 1024 px PNG, which
/// is what the header's 52 pt logo takes on a 2x display. `build.rs` reports
/// the size it wrote, and the test at the bottom of this file keeps the two in
/// step.
const LOGO_SIZE: usize = 256;
const _: () = assert!(LOGO_RGBA.len() == LOGO_SIZE * LOGO_SIZE * 4);

/// The header is one row: the logo at the far left, the app's name 最新,
/// "newest", right beside it.
const HEADER_WORD: &str = "最新";
const HEADER_ROW: f32 = 64.0;
/// The logo's height. The row centers logo and word vertically, so this is the
/// tallest thing in it.
const HEADER_LOGO: f32 = 52.0;
/// The word's size in points.
const HEADER_WORD_SIZE: f32 = 34.0;
/// The header's inset at the left and the right, in pixels.
const HEADER_SIDE_MARGIN: i8 = 12;
const _: () = assert!(HEADER_ROW > HEADER_LOGO && HEADER_LOGO > HEADER_WORD_SIZE);

/// The height the log strip starts with when it is open. The strip is
/// resizable by its divider, so this is only the first height; past it the
/// list scrolls and keeps following the newest line, so a run of a thousand
/// lines cannot make the window a thousand rows tall.
const LOG_LINES_HEIGHT: f32 = 180.0;
/// The least height the strip's divider can be dragged to: the header row and
/// a couple of lines. Below that the list is a strip with extra steps, and a
/// divider dragged that far has meant to close the strip, which the header's
/// click says properly.
const LOG_MIN_HEIGHT: f32 = 80.0;

/// The strip's text size. The small style is 9 pt and the body 13 pt, and a log
/// sits between them: paths, sizes and the columns of the progress lines stay
/// legible at a glance, and a run's lines still fill the strip's height.
const LOG_TEXT_SIZE: f32 = 11.0;

/// The strip's monospace advance as a fraction of its text size: a monospace
/// face is about 0.5 to 0.62 em wide. This turns a width into a number of
/// characters, and the number does not have to be exact - a line a character too
/// long is cut with an ellipsis and given in full on hover. Its job is to follow
/// the window's width, so the strip reads a long line whole in a wide window and
/// a short one in a narrow one, where a fixed count fits neither.
const STRIP_CHAR_EM: f32 = 0.6;

/// How many characters of the strip's text a width holds.
fn strip_chars(width: f32) -> usize {
    (f64::from(width) / f64::from(LOG_TEXT_SIZE * STRIP_CHAR_EM))
        .floor()
        .max(1.0) as usize
}

/// One line of the log strip: monospace, so paths, sizes and the columns of the
/// progress lines keep their shape, and a colour for the two levels that need
/// attention.
fn log_line_text(line: &log::Line) -> egui::RichText {
    let text = egui::RichText::new(line.text.as_str())
        .monospace()
        .size(LOG_TEXT_SIZE);
    match line.level {
        Level::Warn => text.color(egui::Color32::from_rgb(204, 153, 51)),
        Level::Error => text.color(egui::Color32::from_rgb(210, 80, 80)),
        Level::Detail | Level::Progress => text.weak(),
        Level::Info => text,
    }
}

/// The strip's one line: the newest line that is short enough to be read whole
/// in the width the strip has (`max_chars`). A run writes its progress and its
/// summary in short lines and its paths and urls in long ones, so this is the
/// newest line while the run moves and as it ends, and the long lines - a full
/// path being written, a url - are passed over, because a path cut in the middle
/// says nothing. Nothing is lost: every line is in the open strip, and the closed
/// strip's text gives the whole of its line on hover.
fn strip_line(lines: &[log::Line], max_chars: usize) -> Option<&log::Line> {
    let newest = lines.last()?;
    Some(
        lines
            .iter()
            .rev()
            .find(|line| line.text.chars().count() <= max_chars)
            .unwrap_or(newest),
    )
}

/// A file name that fits a row: the head, an ellipsis, and the tail. A
/// download's name carries its version and its ending at the end, so a name cut
/// from the front cannot be checked against the source; the head and the tail
/// together say which file the row is, and the name's middle is what the row has
/// no room for. The full name is the link's text, in the strip, and on disk.
fn short_name(name: &str) -> String {
    const HEAD: usize = 18;
    const TAIL: usize = 22;
    let chars: Vec<char> = name.chars().collect();
    if chars.len() <= HEAD + TAIL + 1 {
        return name.to_string();
    }
    let head: String = chars[..HEAD].iter().collect();
    let tail: String = chars[chars.len() - TAIL..].iter().collect();
    format!("{head}\u{2026}{tail}")
}

/// The header logo as an egui image, ready to upload: the bytes `build.rs`
/// wrote, read as un-premultiplied RGBA.
fn logo_image() -> egui::ColorImage {
    egui::ColorImage::from_rgba_unmultiplied([LOGO_SIZE, LOGO_SIZE], LOGO_RGBA)
}

fn error_message(ex: AppError) -> String {
    match ex {
        AppError::Download { message, .. } => message,
        AppError::Config(message) => message,
        AppError::Auth(message) => message,
        AppError::Interrupted => "interrupted".to_string(),
    }
}

/// The fetch is over and nothing is coming: the window shows this message, and
/// the strip keeps the lines that led to it.
fn fail_load(load: &Arc<Mutex<LoadState>>, message: String) {
    *load.lock().unwrap_or_else(|guard| guard.into_inner()) = LoadState::Failed(message);
}

struct GuiSink {
    progress: Arc<Mutex<GuiProgress>>,
    index: HashMap<(String, String), usize>,
}

impl ProgressSink for GuiSink {
    fn report(&self, file: &PendingFile, state: WorkState) {
        let key = (file.source_name.clone(), file.file_name.clone());
        if let Some(index) = self.index.get(&key).copied() {
            let mut progress = self.progress.lock().unwrap_or_else(|guard| guard.into_inner());
            if index < progress.rows.len() {
                let finished = matches!(state, WorkState::Done);
                let was_done = matches!(progress.rows[index], RowState::Done);
                progress.rows[index] = match state {
                    WorkState::Downloading => RowState::Downloading,
                    WorkState::Extracting => RowState::Extracting,
                    WorkState::Done => RowState::Done,
                };
                // A row arrives at the end once, whatever marks it wore on the
                // way: the count is files finished, not reports seen.
                if finished && !was_done {
                    progress.done += 1;
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// The source editor: the window's **Add source**, pencil and trash.
//
// The editor works on the file's own key/value pairs (`config::EditableSource`),
// never on the resolved `SourceConfig`: paths stay exactly as written (a
// Windows `C:\...` survives), and keys the form has no field for -
// `extract_as`, keys of newer builds - ride through an edit untouched. Before
// a save, every section is derived through the loader's own rules, so the file
// is never left in a state the CLI would refuse. Deleting every source is a
// legal edit: the window keeps working on the empty list, and the CLI's
// "No sources defined" stays the CLI's own loud refusal.
// ---------------------------------------------------------------------------

/// The modal state of the editor: closed, filling the add form, filling the
/// edit form (with the section it started from), or asking about a delete.
enum Editor {
    Closed,
    Add(SourceForm),
    Edit(String, SourceForm),
    ConfirmDelete(String),
}

/// The form's fields as text and flags: what a person types, not what the
/// loader would make of it. A count kept empty means "take the default", and
/// that is written as "no key", so the file keeps saying the defaults by
/// silence the way a hand-written ini does.
struct SourceForm {
    kind: SourceKind,
    name: String,
    owner: String,
    repo: String,
    tag: String,
    private: bool,
    workflow: String,
    runs: String,
    /// Actions only: the run's branch, empty for every branch.
    branch: String,
    /// Actions only: the run must have ended 'success' to show. Off lets
    /// a finished red build offer its files too.
    success_only: bool,
    urls: String,
    filters: String,
    out: String,
    releases: String,
    keep: String,
    changelog: bool,
    version_suffix: bool,
    extract: String,
    extract_to: String,
    strip_prefix: String,
    overwrite: bool,
    keep_zip: bool,
    /// The reason the last **Save** was refused, shown inside the dialog.
    error: String,
}

/// The form's one-line lists (`filters`, `urls`, `extract`) are the INI's
/// comma-separated grammar: trimmed items, no empties, one space after each
/// comma.
fn clean_list(raw: &str) -> String {
    raw.split(',')
        .map(|part| part.trim())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

/// The loader's true words: 'true', 'yes', 'on', '1'.
fn form_bool(raw: Option<&str>) -> bool {
    matches!(
        raw.map(|v| v.to_lowercase()).as_deref(),
        Some("true") | Some("yes") | Some("on") | Some("1")
    )
}

fn parse_count(raw: &str, min: i64, what: &str) -> Result<(), String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(());
    }
    let value: i64 = raw
        .parse()
        .map_err(|_| format!("'{what}' must be a whole number, not '{raw}'."))?;
    if value < min {
        return Err(format!("'{what}' must be at least {min}."));
    }
    Ok(())
}

/// The hover documentation of one key: the same words as the template's
/// comments, so the dialog and the file cannot drift apart.
fn doc(key: &str) -> &'static str {
    match key {
        "type" => "Where the files come from: a GitHub release page, a workflow's uploaded artifacts, or plain web addresses.",
        "name" => "The section's name: [name] in saishin.ini, and the label every row from this source wears.",
        "owner" => "The GitHub account or organization that owns the repository.",
        "repo" => "The repository that carries the files.",
        "tag" => "Which releases the rows offer: empty (the default) is the newest release, 'all' lists every release.",
        "private" => "The repository is private, so reading it needs a stored token: 'saishin --login', once.",
        "workflow" => "A glob over the workflow name (the 'name:' line in the file), e.g. 'CI'. Empty reads every workflow of the repository.",
        "runs" => "How many recent workflow runs the check reads. Default: 10.",
        "branch" => "Only runs of this branch are offered, e.g. 'main'. Empty reads every branch.",
        "only_successful_builds" => "Only runs that ended 'success' offer their files. Off offers a finished red run's files too - a failed build can carry the download you want. Default: on.",
        "urls" => "The addresses to offer, comma separated. Each needs http:// or https://.",
        "filters" => "Globs the file names are matched against, comma separated; a '!' before a glob refuses a match. Empty takes every file. An actions artifact always gets '.zip' appended, so each of its globs is read twice: as it stands, and with a '*' added - '*.zip' takes the artifact 'dmdext', which arrives as 'dmdext.zip'.",
        "out" => "The directory downloaded files land in. Empty takes [general]'s out_dir. A relative path here counts from the directory of the ini file.",
        "releases" => "How many releases (or runs) the version dropdown offers per artifact, and how far back a source's right-click release menu reaches. Default: [general]'s 'releases', 10.",
        "keep" => "How many newest files the out directory keeps after a run; older ones are pruned. 0 keeps everything.",
        "changelog" => "Offer the release notes as a file of their own next to each release's assets.",
        "version_suffix" => "Append the version to the saved file name.",
        "extract" => "Globs of the archive entries to unpack after the download, comma separated; '*' unpacks all. Empty leaves the archive alone.",
        "extract_to" => "The directory archives unpack into. Empty unpacks into a directory named after the source, under out.",
        "strip_prefix" => "How many leading path segments to drop from each entry: '1' unpacks a zip that keeps everything in one top folder flat.",
        "overwrite" => "Replace files already at the destination. false skips them.",
        "keep_zip" => "Keep the downloaded archive after unpacking. The default is true.",
        _ => "",
    }
}

impl SourceForm {
    fn new() -> SourceForm {
        SourceForm {
            kind: SourceKind::GitHub,
            name: String::new(),
            owner: String::new(),
            repo: String::new(),
            tag: String::new(),
            private: false,
            workflow: String::new(),
            runs: String::new(),
            branch: String::new(),
            success_only: true,
            urls: String::new(),
            filters: String::new(),
            out: String::new(),
            releases: String::new(),
            keep: String::new(),
            changelog: false,
            version_suffix: false,
            extract: String::new(),
            extract_to: String::new(),
            strip_prefix: String::new(),
            overwrite: false,
            keep_zip: true,
            error: String::new(),
        }
    }

    /// The form filled from a section: the keys the form owns are read back,
    /// and values that equal the loader's default are shown as empty, so the
    /// form says "default" and a Save can write the key away again.
    fn from_source(source: &EditableSource) -> SourceForm {
        let kind = match source.get("type").unwrap_or("github").to_lowercase().as_str() {
            "actions" => SourceKind::Actions,
            "url" => SourceKind::Url,
            _ => SourceKind::GitHub,
        };
        let shown = |key: &str, default: &str| {
            source
                .get(key)
                .filter(|v| *v != default)
                .unwrap_or("")
                .to_string()
        };
        SourceForm {
            kind,
            name: source.name.clone(),
            owner: source.get("owner").unwrap_or("").to_string(),
            repo: source.get("repo").unwrap_or("").to_string(),
            tag: shown("tag", "latest"),
            private: form_bool(source.get("private")),
            workflow: source.get("workflow").unwrap_or("").to_string(),
            runs: shown("runs", "10"),
            branch: source.get("branch").unwrap_or("").to_string(),
            // Absent means the loader's default, which is 'on'.
            success_only: !matches!(
                source.get("only_successful_builds").map(|v| v.to_lowercase()).as_deref(),
                Some("false") | Some("no") | Some("off") | Some("0")
            ),
            urls: clean_list(source.get("urls").unwrap_or("")),
            filters: clean_list(source.get("filters").unwrap_or("")),
            out: source.get("out").unwrap_or("").to_string(),
            releases: source.get("releases").unwrap_or("").to_string(),
            keep: shown("keep", "0"),
            changelog: form_bool(source.get("changelog")),
            version_suffix: form_bool(source.get("version_suffix")),
            extract: clean_list(source.get("extract").unwrap_or("")),
            extract_to: source.get("extract_to").unwrap_or("").to_string(),
            strip_prefix: shown("strip_prefix", "0"),
            overwrite: form_bool(source.get("overwrite")),
            keep_zip: !matches!(
                source.get("keep_zip").map(|v| v.to_lowercase()).as_deref(),
                Some("false") | Some("no") | Some("off") | Some("0")
            ),
            error: String::new(),
        }
    }

    /// The form checked and turned into a section. The checks are the loader's
    /// own requirements - the things `read_source` refuses - stated in the
    /// dialog's words before the file is touched.
    fn apply(&self, model: &ConfigModel, old_name: Option<&str>) -> Result<EditableSource, String> {
        let base = if !self.name.trim().is_empty() {
            ConfigModel::sanitize_name(&self.name)
        } else {
            match self.kind {
                SourceKind::Url => {
                    let tail = clean_list(&self.urls)
                        .split(',')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .rsplit('/')
                        .next()
                        .unwrap_or("")
                        .to_string();
                    ConfigModel::sanitize_name(tail.split('.').next().unwrap_or("source"))
                }
                _ => ConfigModel::sanitize_name(&format!(
                    "{}-{}",
                    self.owner.trim(),
                    self.repo.trim()
                )),
            }
        };
        if base.is_empty() {
            return Err("Give the source a name, or owner and repo, or at least one url.".to_string());
        }
        let name = match old_name {
            Some(old) if base.eq_ignore_ascii_case(old) => old.to_string(),
            Some(_) => {
                if model.find(&base).is_some() {
                    return Err(format!("A section named [{base}] already exists."));
                }
                base
            }
            None => model.unique_name(&base),
        };

        match self.kind {
            SourceKind::GitHub | SourceKind::Actions => {
                if self.owner.trim().is_empty() || self.repo.trim().is_empty() {
                    return Err("A GitHub source needs both owner and repo.".to_string());
                }
            }
            SourceKind::Url => {
                let urls = clean_list(&self.urls);
                if urls.is_empty() {
                    return Err("A web source needs at least one url.".to_string());
                }
                for url in urls.split(", ") {
                    url::Url::parse(url).map_err(|ex| format!("'{url}' is not a web address: {ex}."))?;
                }
            }
        }
        parse_count(&self.runs, 1, "runs")?;
        parse_count(&self.releases, 1, "releases")?;
        parse_count(&self.keep, 0, "keep")?;
        parse_count(&self.strip_prefix, 0, "strip_prefix")?;

        // The pairs ride: an edit starts from the section as it stands, so the
        // keys the form does not own keep their place, case and value.
        let mut source = match old_name.and_then(|old| model.find(old)) {
            Some(existing) => existing.clone(),
            None => EditableSource { name: name.clone(), pairs: Vec::new() },
        };
        source.name = name;

        const MANAGED: &[&str] = &[
            "type", "owner", "repo", "tag", "private", "workflow", "runs", "branch",
            "only_successful_builds", "urls", "filters", "out", "releases", "keep",
            "changelog", "version_suffix", "extract", "extract_to", "strip_prefix",
            "overwrite", "keep_zip",
        ];
        for key in MANAGED {
            source.set(key, "");
        }

        let (kind_key, typed): (&str, Vec<(&str, String)>) = match self.kind {
            SourceKind::GitHub => ("github", vec![
                ("owner", self.owner.trim().to_string()),
                ("repo", self.repo.trim().to_string()),
                ("tag", self.tag.trim().to_string()),
                ("private", if self.private { "true".to_string() } else { String::new() }),
                ("changelog", if self.changelog { "true".to_string() } else { String::new() }),
                ("version_suffix", if self.version_suffix { "true".to_string() } else { String::new() }),
            ]),
            SourceKind::Actions => ("actions", vec![
                ("owner", self.owner.trim().to_string()),
                ("repo", self.repo.trim().to_string()),
                ("workflow", self.workflow.trim().to_string()),
                ("runs", self.runs.trim().to_string()),
                ("branch", self.branch.trim().to_string()),
                // On is the default, said by silence; only off writes.
                ("only_successful_builds", if self.success_only { String::new() } else { "false".to_string() }),
            ]),
            SourceKind::Url => ("url", vec![("urls", clean_list(&self.urls))]),
        };
        source.set("type", kind_key);
        for (key, value) in typed {
            source.set(key, &value);
        }
        source.set("filters", &clean_list(&self.filters));
        source.set("out", self.out.trim());
        source.set("releases", self.releases.trim());
        source.set("keep", self.keep.trim());
        let extract = clean_list(&self.extract);
        source.set("extract", &extract);
        if extract.is_empty() {
            // No 'extract' means the loader never reads the rest of the block;
            // writing the keys away keeps the section honest.
            source.set("extract_to", "");
            source.set("strip_prefix", "");
            source.set("overwrite", "");
            source.set("keep_zip", "");
        } else {
            source.set("extract_to", self.extract_to.trim());
            source.set("strip_prefix", self.strip_prefix.trim());
            source.set("overwrite", if self.overwrite { "true" } else { "" });
            source.set("keep_zip", if self.keep_zip { "" } else { "false" });
        }
        Ok(source)
    }
}

const FIELD_LABEL: f32 = 130.0;
const FIELD_WIDTH: f32 = 300.0;
const ICON_SIZE: f32 = 20.0;
const TRASH_RED: egui::Color32 = egui::Color32::from_rgb(200, 70, 70);
const PENCIL_BLUE: egui::Color32 = egui::Color32::from_rgb(90, 140, 210);

/// One labeled line of the form: the name at the left, the box at the right,
/// and the key's documentation on hover of the whole line.
fn field(ui: &mut egui::Ui, label: &str, text: &str, hint: &str, value: &mut String) {
    let response = ui
        .horizontal(|ui| {
            ui.add_sized(
                [FIELD_LABEL, 20.0],
                egui::Label::new(egui::RichText::new(label).weak()).selectable(false),
            );
            let edit = egui::TextEdit::singleline(value).desired_width(FIELD_WIDTH - 8.0);
            ui.add_sized(
                [FIELD_WIDTH, 20.0],
                if hint.is_empty() { edit } else { edit.hint_text(hint) },
            );
        })
        .response;
    response.on_hover_text(text);
}

/// A clipboard line made to fit a one-line field: the line breaks and tabs
/// the copy carries become `", "` - the separator the list fields speak - and
/// the ends of the whole are trimmed.
fn paste_clean(text: &str) -> String {
    text.split(['\n', '\r', '\t'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

fn check_field(ui: &mut egui::Ui, label: &str, text: &str, value: &mut bool) {
    let response = ui
        .horizontal(|ui| {
            ui.add_sized(
                [FIELD_LABEL, 20.0],
                egui::Label::new(egui::RichText::new(label).weak()).selectable(false),
            );
            ui.checkbox(value, "");
        })
        .response;
    response.on_hover_text(text);
}

/// A small icon button, drawn with lines: the bundled font carries no icons,
/// and the codebase already paints its own marks (the run's spinner, the
/// unzip's square). The tint darkens on hover - red for the trash, blue for
/// the pencil - so intent is visible before the click.
fn icon_button(
    ui: &mut egui::Ui,
    salt: &str,
    tooltip: &str,
    hover: egui::Color32,
    draw: fn(&egui::Painter, egui::Rect, egui::Color32),
) -> bool {
    let _ = salt;
    // Click sense, not just hover: a hover-only response reports no clicks,
    // and the mark would answer nothing.
    let (rect, response) = ui.allocate_at_least(egui::vec2(ICON_SIZE, ICON_SIZE), egui::Sense::click());
    if response.hovered() {
        ui.painter().rect_filled(rect.shrink(1.0), 3.0, ui.visuals().widgets.hovered.weak_bg_fill);
    }
    let tint = if response.hovered() { hover } else { ui.visuals().weak_text_color() };
    draw(ui.painter(), rect.shrink(3.0), tint);
    response.on_hover_text(tooltip).clicked()
}

fn paint_trash(painter: &egui::Painter, r: egui::Rect, color: egui::Color32) {
    let stroke = egui::Stroke::new(1.3_f32, color);
    let cx = r.center().x;
    let lid = r.top() + r.height() * 0.3;
    // The handle: a small bar on feet above the lid.
    painter.line_segment(
        [egui::pos2(cx - r.width() * 0.14, r.top()), egui::pos2(cx + r.width() * 0.14, r.top())],
        stroke,
    );
    painter.line_segment(
        [egui::pos2(cx - r.width() * 0.14, r.top()), egui::pos2(cx - r.width() * 0.14, lid)],
        stroke,
    );
    painter.line_segment(
        [egui::pos2(cx + r.width() * 0.14, r.top()), egui::pos2(cx + r.width() * 0.14, lid)],
        stroke,
    );
    // The lid, and the bucket narrowing to its base.
    painter.line_segment([egui::pos2(r.left(), lid), egui::pos2(r.right(), lid)], stroke);
    painter.add(egui::Shape::closed_line(
        vec![
            egui::pos2(cx - r.width() * 0.34, lid),
            egui::pos2(cx - r.width() * 0.26, r.bottom()),
            egui::pos2(cx + r.width() * 0.26, r.bottom()),
            egui::pos2(cx + r.width() * 0.34, lid),
        ],
        stroke,
    ));
}

fn paint_pencil(painter: &egui::Painter, r: egui::Rect, color: egui::Color32) {
    let stroke = egui::Stroke::new(2.2_f32, color);
    let tip = egui::pos2(r.left() + r.width() * 0.15, r.bottom() - r.height() * 0.15);
    let top = egui::pos2(r.left() + r.width() * 0.8, r.top() + r.height() * 0.25);
    painter.line_segment([tip, top], stroke);
    painter.circle_filled(tip, 1.4, color);
}

impl SelectionApp {
    /// The modal dialogs, drawn over the panel of whichever phase is showing.
    /// The editor is taken out and put back, as the log strip takes its lines:
    /// the dialog writes while the app is read.
    fn editor_windows(&mut self, ui: &mut egui::Ui) {
        let mut editor = std::mem::replace(&mut self.editor, Editor::Closed);
        let model = self.model.clone();
        match &mut editor {
            Editor::Closed => {}
            Editor::ConfirmDelete(name) => {
                // The name is taken out of the editor first: the arm writes
                // the editor back at its end, and a borrow held into a modal
                // closure would keep that assignment from being allowed.
                let name = name.clone();
                let mut close = false;
                let mut remove = false;
                // The id is from the name, not unique: a unique id would be
                // a new one every frame, and the dialog's widgets - the
                // fields above all - need to be the same widget between
                // frames to be writable.
                egui::Modal::new(egui::Id::new("delete_source")).show(ui.ctx(), |ui| {
                    ui.heading("Delete source?");
                    ui.label(format!("Remove [{name}] from saishin.ini?"));
                        ui.label("Files already downloaded stay on disk.");
                        ui.separator();
                        ui.horizontal(|ui| {
                            if ui.button("Cancel").clicked() {
                                close = true;
                            }
                            let del = ui.add_sized(
                                egui::vec2(OK_WIDTH, OK_HEIGHT),
                                egui::Button::new(egui::RichText::new("Delete").strong()),
                            );
                            if ui.ctx().memory(|m| m.focused().is_none()) {
                                del.request_focus();
                            }
                            if del.clicked() {
                                remove = true;
                            }
                        });
                    });
                if close {
                    editor = Editor::Closed;
                }
                if remove {
                    let mut next = model.clone();
                    next.remove(&name);
                    // A refused write is told in the strip; the dialog closes
                    // either way - the list it offered was never the problem.
                    let _ = self.commit(next);
                    editor = Editor::Closed;
                }
            }
            Editor::Add(form) => {
                if self.form_window(ui, "Add source", None, &model, form) {
                    editor = Editor::Closed;
                }
            }
            Editor::Edit(old, form) => {
                let old = old.clone();
                if self.form_window(ui, "Edit source", Some(old), &model, form) {
                    editor = Editor::Closed;
                }
            }
        }
        self.editor = editor;
    }

    fn form_window(
        &mut self,
        ui: &mut egui::Ui,
        title: &str,
        old_name: Option<String>,
        model: &ConfigModel,
        form: &mut SourceForm,
    ) -> bool {
        let mut close = false;
        // The id is from the name and stays: it is one window serving both
        // **Add source** and **Edit source**, and its widgets - the text
        // fields most of all - are only editable while the id says they are
        // the same widget from frame to frame.
        egui::Modal::new(egui::Id::new("source_form")).show(ui.ctx(), |ui| {
            ui.heading(title);

                egui::ScrollArea::vertical()
                    .max_height(360.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.weak("type:");
                            ui.selectable_value(&mut form.kind, SourceKind::GitHub, "GitHub release")
                                .on_hover_text(doc("type"));
                            ui.selectable_value(&mut form.kind, SourceKind::Actions, "GitHub action")
                                .on_hover_text(doc("type"));
                            ui.selectable_value(&mut form.kind, SourceKind::Url, "Web URL")
                                .on_hover_text(doc("type"));
                        });
                        ui.separator();
                        field(ui, "name", doc("name"), "from owner, repo or url", &mut form.name);
                        match form.kind {
                            SourceKind::GitHub | SourceKind::Actions => {
                                field(ui, "owner", doc("owner"), "", &mut form.owner);
                                field(ui, "repo", doc("repo"), "", &mut form.repo);
                            }
                            SourceKind::Url => {
                                field(ui, "urls", doc("urls"), "https://…/a.zip, …", &mut form.urls);
                            }
                        }
                        match form.kind {
                            SourceKind::GitHub => {
                                field(ui, "tag", doc("tag"), "latest", &mut form.tag);
                                check_field(ui, "private", doc("private"), &mut form.private);
                                check_field(ui, "changelog", doc("changelog"), &mut form.changelog);
                                check_field(ui, "version_suffix", doc("version_suffix"), &mut form.version_suffix);
                            }
                            SourceKind::Actions => {
                                field(ui, "workflow", doc("workflow"), "CI", &mut form.workflow);
                                field(ui, "runs", doc("runs"), "10", &mut form.runs);
                                field(ui, "branch", doc("branch"), "main", &mut form.branch);
                                check_field(ui, "success only", doc("only_successful_builds"), &mut form.success_only);
                            }
                            SourceKind::Url => {}
                        }
                        field(ui, "filters", doc("filters"), "*.zip, !*-dev-*", &mut form.filters);
                        field(ui, "out", doc("out"), "[general] out_dir", &mut form.out);
                        field(ui, "releases", doc("releases"), "10", &mut form.releases);
                        field(ui, "keep", doc("keep"), "0", &mut form.keep);
                        ui.separator();
                        field(ui, "extract", doc("extract"), "*", &mut form.extract);
                        field(ui, "extract_to", doc("extract_to"), "out/name", &mut form.extract_to);
                        field(ui, "strip_prefix", doc("strip_prefix"), "0", &mut form.strip_prefix);
                        check_field(ui, "overwrite", doc("overwrite"), &mut form.overwrite);
                        check_field(ui, "keep_zip", doc("keep_zip"), &mut form.keep_zip);
                        if form.private && matches!(form.kind, SourceKind::GitHub) {
                            ui.weak("A private repository needs a token that can read it: run 'saishin --login' once.");
                        }
                        if !form.error.is_empty() {
                            ui.colored_label(egui::Color32::from_rgb(210, 80, 80), &form.error);
                        }
                    });
                ui.separator();
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let save = ui.add_sized(
                        egui::vec2(OK_WIDTH, OK_HEIGHT),
                        egui::Button::new(egui::RichText::new("Save").strong()),
                    );
                    // The keys are handed over only while the dialog holds
                    // nothing focused: asked every frame, the request would
                    // pull the caret out of any field the cursor picked, and
                    // the fields could not be typed in at all.
                    if ui.ctx().memory(|m| m.focused().is_none()) {
                        save.request_focus();
                    }
                    if save.clicked() {
                        match form.apply(model, old_name.as_deref()) {
                            Err(msg) => form.error = msg,
                            Ok(source) => {
                                let mut next = model.clone();
                                match &old_name {
                                    Some(old) => {
                                        // A rename keeps the section's place in
                                        // the file: the order of the ini is the
                                        // order of the run.
                                        let at = next
                                            .sources
                                            .iter()
                                            .position(|s| s.name.eq_ignore_ascii_case(old));
                                        next.remove(old);
                                        match at {
                                            Some(i) => next.sources.insert(i.min(next.sources.len()), source),
                                            None => next.sources.push(source),
                                        }
                                    }
                                    None => next.sources.push(source),
                                }
                                match self.commit(next) {
                                    Ok(()) => close = true,
                                    Err(msg) => form.error = msg,
                                }
                            }
                        }
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                });
            });
        close
    }

    /// The sections with no rows, listed with the marks: a source that found
    /// nothing new is invisible in the table above, and a person editing the
    /// file from the window has to be able to reach those too - they are the
    /// majority of it on a quiet day. One row per section, trash and pencil
    /// at the left, the name saying which. `seen` is the table's sources,
    /// lower-cased; the empty screen passes nothing and lists every section.
    /// An actions name answers a right-click with the releases of its
    /// repository, which is how a source that reported nothing new still gets a
    /// build from the past.
    fn quiet_list(
        &self,
        ui: &mut egui::Ui,
        model: &ConfigModel,
        seen: &[String],
    ) -> Option<RowAction> {
        let quiet: Vec<&EditableSource> = model
            .sources
            .iter()
            .filter(|section| !seen.contains(&section.name.to_lowercase()))
            .collect();
        if quiet.is_empty() {
            return None;
        }
        let mut action: Option<RowAction> = None;
        ui.add_space(10.0);
        ui.weak("sources with no new artifacts:");
        for section in quiet {
            let name = section.name.clone();
            ui.horizontal(|ui| {
                let trash = icon_button(
                    ui,
                    &format!("trash-{name}"),
                    &format!("Delete [{name}] from saishin.ini"),
                    TRASH_RED,
                    paint_trash,
                );
                let edit = icon_button(
                    ui,
                    &format!("edit-{name}"),
                    &format!("Edit [{name}]"),
                    PENCIL_BLUE,
                    paint_pencil,
                );
                if trash {
                    action = Some(RowAction::Delete(name.clone()));
                }
                if edit {
                    action = Some(RowAction::Edit(name.clone()));
                }
                let offers = self
                    .releases
                    .get(&name.to_lowercase())
                    .filter(|offers| !offers.is_empty())
                    .cloned();
                // The name and the note about it are one label, so the whole
                // line answers the pointer. Set the note down beside the name as
                // its own widget, and only the name - some thirty points of it -
                // senses the click, while the words that tell you to right-click
                // sit on dead text beside it. A label is asked to take the width
                // it needs, and a click is sensed across all of it.
                let note = match &offers {
                    Some(_) => "  no new artifacts - right-click for releases",
                    None => "  no new artifacts",
                };
                let repo = repository_url(&self.job.sources, &self.job.config, &name);
                let mut line = egui::text::LayoutJob::default();
                egui::RichText::new(section.name.clone()).append_to(
                    &mut line,
                    ui.style(),
                    egui::FontSelection::Default,
                    egui::Align::Center,
                );
                egui::RichText::new(note).weak().append_to(
                    &mut line,
                    ui.style(),
                    egui::FontSelection::Default,
                    egui::Align::Center,
                );
                let label = ui.add(egui::Label::new(line).sense(egui::Sense::click()));
                // Only a source with releases to show says what a right-click
                // answers, and a source naming a repository says what a press
                // opens.
                let tip = source_name_tip(offers.is_some(), repo.is_some());
                let label = match tip {
                    Some(tip) => label.on_hover_text(tip),
                    None => label,
                };
                if label.clicked() {
                    if let Some(url) = repo {
                        ui.ctx().open_url(egui::OpenUrl::new_tab(url));
                    }
                }
                if let Some(offers) = offers {
                    // The popup's own closure runs only while the menu is open,
                    // which is what keeps the release list from being built per
                    // frame for every quiet section.
                    egui::Popup::context_menu(&label).show(|ui| {
                        if let Some(chosen) = release_menu(ui, &offers, "") {
                            action = Some(RowAction::Release(name.clone(), chosen));
                            ui.close();
                        }
                    });
                }
            });
        }
        action
    }

    /// Acting on what a row answered with: the marks open the editor, a release
    /// pick rewrites the source's rows. The drawing loop collects these while
    /// the rows are borrowed and hands them over once the grid has let go.
    fn row_action(&mut self, action: RowAction, model: &ConfigModel) {
        match action {
            RowAction::Edit(name) => {
                self.editor = match model.find(&name) {
                    Some(section) => Editor::Edit(name, SourceForm::from_source(section)),
                    // A row whose section is gone (edited away in this very
                    // frame) opens nothing.
                    None => Editor::Closed,
                };
            }
            RowAction::Delete(name) => self.editor = Editor::ConfirmDelete(name),
            RowAction::Release(source, label) => self.pick_release(&source, &label),
        }
    }

    /// Write the model and restart the check against it. The typed sources are
    /// derived first, through the loader's own rules, so a section the CLI
    /// would refuse never reaches the file; the write itself is atomic and
    /// leaves the previous file in saishin.ini.bak. Comments inside an edited
    /// source section are not kept; the header up to [general] is.
    fn commit(&mut self, model: ConfigModel) -> Result<(), String> {
        let cfg = &self.job.config;
        let derived: Result<Vec<SourceConfig>, AppError> = model
            .sources
            .iter()
            .map(|s| s.to_source(&cfg.default_out_dir, &cfg.base_directory, cfg.releases))
            .collect();
        let sources = match derived {
            Ok(sources) => sources,
            Err(ex) => {
                let msg = error_message(ex);
                log::error(&format!("The change was refused: {msg}"));
                return Err(msg);
            }
        };
        if let Err(ex) = config::save(&model) {
            let msg = error_message(ex);
            log::error(&format!("Could not save saishin.ini: {msg}"));
            return Err(msg);
        }
        log::info("saishin.ini updated.");
        self.model = model;
        self.job = Arc::new(GuiJob {
            sources,
            config: cfg.clone(),
            token: self.job.token.clone(),
            options: self.job.options.clone(),
        });
        self.entries.clear();
        self.families.clear();
        self.chosen.clear();
        // The releases belong to the sources of the check that built them; the
        // new file's sources have their own, and the fetch is on its way.
        self.offered.clear();
        self.releases = Arc::new(HashMap::new());
        {
            let mut progress = self.progress.lock().unwrap_or_else(|guard| guard.into_inner());
            progress.phase = Phase::Loading;
            progress.heading.clear();
            progress.message.clear();
            progress.rows.clear();
        }
        self.start_load();
        Ok(())
    }
}

/// Text for one entry of the version dropdown. Versions of the same artifact
/// often carry different file names (`dmdext-v2.5.0-x64.zip` per release), so
/// the name is added next to the version whenever the group's names differ -
/// otherwise the list would be a column of tags telling you nothing about what
/// you are about to download.
pub(crate) fn version_cell_label(version: &PendingFile, show_names: bool) -> String {
    let label = version.version_label.trim();
    if label.is_empty() {
        return version.file_name.clone();
    }
    if show_names {
        format!("{label}  -  {}", version.file_name)
    } else {
        label.to_string()
    }
}

impl SelectionApp {
    #[allow(clippy::too_many_arguments)]
    fn new(
        entries: Vec<PendingFile>,
        version_map: HashMap<(String, String), Vec<PendingFile>>,
        job: Arc<GuiJob>,
        result: Arc<GuiResult>,
        cancel: Arc<AtomicBool>,
        progress: Arc<Mutex<GuiProgress>>,
        load: Arc<Mutex<LoadState>>,
        model: ConfigModel,
        window_centered: bool,
        centered_at_startup: bool,
    ) -> SelectionApp {
        let mut entries: Vec<ArtifactEntry> = entries
            .into_iter()
            .map(|file| {
                let mut versions = version_map
                    .get(&(file.source_name.clone(), file.group_key.clone()))
                    .cloned()
                    .unwrap_or_default();
                let version_index = match versions.iter().position(|version| version.url == file.url) {
                    Some(index) => index,
                    None => {
                        // The row sits outside the version window (a source
                        // with tag = all, for example); keep it selectable.
                        versions.insert(0, file.clone());
                        0
                    }
                };
                ArtifactEntry {
                    file,
                    selected: true,
                    versions,
                    version_index,
                    family: None,
                }
            })
            .collect();

        // One release, or one workflow run, usually carries several files.
        // Rows that offer exactly the same versions are given a family, and
        // the family gets a single dropdown that switches all of its rows.
        let mut families: Vec<VersionFamily> = Vec::new();
        assign_families(&mut entries, &mut families, 0);

        SelectionApp {
            entries,
            families,
            offered: version_map.clone(),
            releases: Arc::new(releases_of_sources(&job.sources, &version_map)),
            job,
            result,
            cancel,
            progress,
            load,
            model,
            editor: Editor::Closed,
            chosen: Vec::new(),
            end_focused: false,
            log_lines: Vec::new(),
            log_revision: 0,
            log_jump: false,
            log_stick: true,
            logo: None,
            shown: false,
            centered_at_startup,
            window_centered,
        }
    }

    /// The run's text in a strip at the bottom of the window. The window is the
    /// report, so everything a console run prints is readable here: the token's
    /// provenance, which urls matched, the download lines, the warnings. Closed
    /// it is one line - the newest that can be read whole in the width there is,
    /// with a line cut by that width given in full on hover; open, a list that
    /// follows the newest line, its lines wrapped to the window's width, and whose
    /// text can be selected and copied.
    fn log_panel(&mut self, ui: &mut egui::Ui) {
        // The run writes from its own thread and egui draws on input, so a new
        // line has to ask for the frame that shows it.
        let revision = log::revision();
        if revision != self.log_revision {
            self.log_revision = revision;
            self.log_lines = log::lines();
            ui.ctx().request_repaint();
        }

        // Out of self while the strip is drawn: the header's click is written
        // while its content is read.
        let lines = std::mem::take(&mut self.log_lines);
        let count = lines.len();

        // Which side of the strip this frame is. The collapsing header keeps
        // its open state under its id, and both sides give theirs the same
        // id_salt, so clicking the triangle on either side carries the toggle
        // to the other; this copy is what picks the panel to draw.
        let open_id = ui.scope_id().with("log-strip-open");
        let mut open = ui.data_mut(|d| d.get_persisted::<bool>(open_id)).unwrap_or(false);

        // The lines are the point of this strip. The header's toggle needs the
        // left inset and nothing needs the right, so the frame hugs the right
        // edge; the body is drawn unindented, because the 18 pt of indent a
        // collapsing header asks its body for is width a wrapped path line loses
        // and gains nothing by; and the scrollbar floats over the text instead of
        // taking a column of its own.
        let frame = |ui: &egui::Ui| {
            egui::Frame::new().fill(ui.style().visuals.panel_fill).inner_margin(
                egui::Margin { left: 8, right: 2, top: 2, bottom: 2 },
            )
        };

        if open {
            // A resizable panel: its top edge is a divider the pointer can
            // take, and egui remembers the height it leaves. The height is
            // only honoured while the contents fill the panel, so the list
            // below asks for the panel's whole remaining height rather than a
            // fixed 180 pt, and the divider has the full edge to drag on.
            egui::Panel::bottom("log")
                .resizable(true)
                .default_size(LOG_LINES_HEIGHT)
                .min_size(LOG_MIN_HEIGHT)
                .frame(frame(ui))
                .show(ui, |ui| {
                    let style = ui.style_mut();
                    style.spacing.scroll.floating = true;
                    style.spacing.scroll.floating_allocated_width = 0.0;

                    let header = egui::CollapsingHeader::new(format!("Log ({count} lines)"))
                        .id_salt("log")
                        .default_open(true)
                        .show_unindented(ui, |ui| {
                            let list_height = ui.available_height();
                            let scroll = egui::ScrollArea::vertical()
                                .id_salt("log_scroll")
                                .stick_to_bottom(self.log_stick)
                                .max_height(list_height)
                                // Fill both ways: a vertical scroll area hands
                                // its content an unbounded width by default, and
                                // a label with no width to wrap at draws one long
                                // line that loses its end at the window's edge;
                                // a height that shrinks to its rows would leave
                                // the space the divider's drag gained unused.
                                .auto_shrink([false, false]);
                            // The click's order, kept for the one frame that
                            // runs the list below: the last line is scrolled
                            // to its bottom edge, the scroll area re-sticks on
                            // arrival, and the follow resumes - the button
                            // says "catch up, and stay". The request must be
                            // made from inside the list's own layer: a
                            // scroll area reads scroll requests from the
                            // layer its content runs in, and one written
                            // after show returns lands in the panel's, where
                            // nothing ever reads it - which is why the first
                            // two jumps went nowhere.
                            let tail = self.log_jump;
                            if tail {
                                self.log_jump = false;
                                self.log_stick = true;
                            }
                            let view = scroll.show(ui, |ui| {
                                let mut last: Option<egui::Response> = None;
                                for line in lines.iter() {
                                    last = Some(ui.add(egui::Label::new(log_line_text(line)).selectable(true).wrap()));
                                }
                                if tail {
                                    if let Some(last) = &last {
                                        last.scroll_to_me(Some(egui::Align::Max));
                                    }
                                }
                            });
                            // The end of the scroll, computed from the view:
                            // the offset has reached the distance the content
                            // exceeds the viewport by - within a line's slack,
                            // because a wheel tick that lands on the last line
                            // is a scroll to its end, not a miss.
                            let past = view.content_size.y - view.inner_rect.height();
                            let at_end = view.state.clamped_offset().y >= past - 24.0;
                            // A view the user brought to the end themselves is
                            // a view that wants what comes next.
                            if at_end {
                                self.log_stick = true;
                            }
                            if !at_end {
                                // Scrolled up: the newest line is off-screen,
                                // and a download that keeps writing is a story
                                // the window is no longer watching. Say so, and
                                // offer the way back - the button is gone as
                                // soon as the view is at the end again, by this
                                // button or by the user's own scroll.
                                //
                                // `put` lays it over the bottom edge of the
                                // list, at a fixed rect: a row laid out in the
                                // panel would grow the panel when the button
                                // appears, and the list's fixed height has the
                                // sources above paying for it. Overlaid, the
                                // window's parts keep the sizes they had, and
                                // the button borrows a finger's width of the
                                // last log line it covers.
                                let put = ui.put(
                                    egui::Rect::from_center_size(
                                        egui::pos2(view.inner_rect.center().x, view.inner_rect.max.y - 16.0),
                                        egui::vec2(110.0, 24.0),
                                    ),
                                    egui::Button::new("\u{2193} end of log"),
                                );
                                if put.clicked() {
                                    self.log_jump = true;
                                }
                            }
                        });
                    // The body is `None` exactly while the header's click has
                    // closed it, and the strip's one-line side takes the next
                    // frame. The divider's remembered height is the open panel's
                    // own state and waits under the strip for the next opening.
                    if header.body_returned.is_none() {
                        open = false;
                    }
                });
        } else {
            // The closed strip is a panel of its own, unresizable: a resizable
            // panel keeps the height the divider left it, and that much empty
            // frame under a one-line strip is not a strip at all. Its id is not
            // the open panel's, so its own small size is what gets stored and
            // the strip's list keeps the height the last drag left.
            egui::Panel::bottom("log_closed")
                .frame(frame(ui))
                .show(ui, |ui| {
                    let style = ui.style_mut();
                    style.spacing.scroll.floating = true;
                    style.spacing.scroll.floating_allocated_width = 0.0;

                    // The width the strip's text has, in characters. The window
                    // is whatever width the user left it, so the line the closed
                    // strip picks is chosen against the room there is, not a
                    // fixed count.
                    let chars = strip_chars(ui.available_width());

                    let header = egui::CollapsingHeader::new(format!("Log ({count} lines)"))
                        .id_salt("log")
                        .default_open(false)
                        .show_unindented(ui, |_ui| {});
                    if header.body_returned.is_some() {
                        // The body ran, so the triangle has been clicked: the
                        // strip asks to be the open side from the next frame.
                        open = true;
                    } else if let Some(line) = strip_line(&lines, chars) {
                        // `truncate` keeps the strip one line tall whatever the
                        // text, and the tooltip is what makes a line that is cut
                        // by that readable rather than merely short.
                        let strip = ui.add(
                            egui::Label::new(log_line_text(line))
                                .selectable(true)
                                .truncate()
                                .show_tooltip_when_elided(true),
                        );
                        // A plain click opens the strip too; a selection drag is
                        // not a click, so copying a path out of the strip keeps
                        // working.
                        if strip.clicked() {
                            open = true;
                        }
                    }
                });
        }

        ui.data_mut(|d| d.insert_persisted(open_id, open));
        self.log_lines = lines;
    }

    /// The app as the window opens it: no rows yet, the sources not yet asked,
    /// and the asking already running on its own thread.
    fn new_loading(
        job: Arc<GuiJob>,
        result: Arc<GuiResult>,
        cancel: Arc<AtomicBool>,
        progress: Arc<Mutex<GuiProgress>>,
        load: Arc<Mutex<LoadState>>,
        model: ConfigModel,
        window_centered: bool,
        centered_at_startup: bool,
    ) -> SelectionApp {
        let app = SelectionApp::new(
            Vec::new(),
            HashMap::new(),
            job,
            result,
            cancel,
            progress,
            load,
            model,
            window_centered,
            centered_at_startup,
        );
        app.start_load();
        app
    }

    /// Asking the sources, off the UI thread: seconds when there are several of
    /// them, and every line it logs is readable in the window while it runs.
    fn start_load(&self) {
        let job = Arc::clone(&self.job);
        let load = Arc::clone(&self.load);
        thread::spawn(
            move || {
                let runtime = match Builder::new_multi_thread().enable_all().build() {
                    Ok(runtime) => runtime,
                    Err(ex) => {
                        fail_load(&load, format!("Could not start the check: {ex}"));
                        return;
                    }
                };
                let http = match Downloader::new() {
                    Ok(http) => http,
                    Err(ex) => {
                        fail_load(&load, error_message(ex));
                        return;
                    }
                };
                runtime.block_on(
                    async {
                        match collect_new(&job.sources, &job.config, &http, job.token.as_deref(), &job.options).await {
                            Ok((entries, versions, failures)) => {
                                let total = job.sources.len();
                                let note = sources_note(total - failures.len(), total);
                                *load.lock().unwrap_or_else(|guard| guard.into_inner()) = LoadState::Ready { entries, versions, note };
                            }
                            Err(ex) => fail_load(&load, error_message(ex)),
                        }
                    },
                );
            },
        );
    }

    /// The rows for the files the sources offered. `SelectionApp::new` is the
    /// code that builds rows and version families, so the window hands it the
    /// empty list at start-up and the full list when the fetch lands, and keeps
    /// the two fields it worked out. The version map goes to the app's own
    /// fields with it: the rows are the newest files, and the map is every
    /// version the sources named, which is what a right-click menu offers.
    fn adopt_rows(&mut self, entries: Vec<PendingFile>, versions: HashMap<(String, String), Vec<PendingFile>>) {
        let built = SelectionApp::new(entries, versions.clone(), Arc::clone(&self.job), Arc::clone(&self.result), Arc::clone(&self.cancel), Arc::clone(&self.progress), Arc::clone(&self.load), self.model.clone(), false, false);
        self.entries = built.entries;
        self.families = built.families;
        self.offered = versions;
        self.releases = Arc::new(releases_of_sources(&self.job.sources, &self.offered));
    }

    /// Points the rows of one source at one of its repository's releases, and
    /// says what the pick did in the strip.
    fn pick_release(&mut self, source: &str, label: &str) {
        let (switched, added, rows) = pick_release(
            &mut self.entries,
            &mut self.families,
            &self.releases,
            &self.offered,
            source,
            label,
        );
        log::info(&format!(
            "[{source}] {label}: {switched} row(s) switched, {added} row(s) added, \
             {rows} row(s) showing."
        ));
    }

    fn start_download(&mut self, chosen: Vec<usize>) {
        // Remembered, because the end state offers to start these rows again
        // from where they stopped.
        self.chosen = chosen.clone();
        // The next run's end gets its own focused **OK**.
        self.end_focused = false;
        // Cleared here, because every way a run starts comes through this
        // function: the flag **Cancel** set for the run that is over is the
        // flag the new worker reads first, and a run that inherits a cancel
        // stops before it moves.
        self.cancel.store(false, Ordering::Relaxed);
        let chosen_files: Vec<PendingFile> = chosen
            .iter()
            .filter_map(|index| self.entries.get(*index))
            .map(|entry| entry.file.clone())
            .collect();

        let mut progress = self.progress.lock().unwrap_or_else(|guard| guard.into_inner());
        progress.phase = Phase::Downloading;
        progress.done = 0;
        progress.total = chosen_files.len();
        progress.message = "".to_string();
        progress.rows = self.entries
            .iter()
            .map(|_| RowState::Pending)
            .collect();

        let job = Arc::clone(&self.job);
        let cancel = Arc::clone(&self.cancel);
        let progress_arc = Arc::clone(&self.progress);
        let result = Arc::clone(&self.result);

        // Built from the rows as they now stand, so a version swapped in the
        // dropdown reports progress on the right row.
        let index: HashMap<(String, String), usize> = self.entries
            .iter()
            .enumerate()
            .map(|(i, entry)| ((entry.file.source_name.clone(), entry.file.file_name.clone()), i))
            .collect();
        let sink = GuiSink { progress: Arc::clone(&self.progress), index };

        thread::spawn(
            move || {
                let http = match Downloader::new() {
                    Ok(http) => http,
                    Err(ex) => {
                        let mut seen = progress_arc.lock().unwrap_or_else(|guard| guard.into_inner());
                        seen.phase = Phase::Failed;
                        seen.message = error_message(ex);
                        return;
                    }
                };
                let runtime = match Builder::new_multi_thread().enable_all().build() {
                    Ok(runtime) => runtime,
                    Err(ex) => {
                        let mut seen = progress_arc.lock().unwrap_or_else(|guard| guard.into_inner());
                        seen.phase = Phase::Failed;
                        seen.message = format!("Could not start the download worker: {ex}");
                        return;
                    }
                };
                runtime.block_on(
                    async {
                        let cancel_ref: &Arc<AtomicBool> = &cancel;
                        for source in job.sources.iter() {
                            let files: Vec<PendingFile> = chosen_files
                                .iter()
                                .filter(|file| file.source_name == source.name)
                                .cloned()
                                .collect();
                            if files.is_empty() {
                                continue;
                            }
                            match download_pending(source, &job.config, &http, job.token.as_deref(), &files, &job.options, cancel_ref, &sink).await {
                                Ok(names) => {
                                    for name in names.iter() {
                                        result.updated.lock().unwrap_or_else(|guard| guard.into_inner()).push(format!("{}: {name}", source.name));
                                    }
                                }
                                Err(ex) => {
                                    let mut seen = progress_arc.lock().unwrap_or_else(|guard| guard.into_inner());
                                    seen.phase = Phase::Failed;
                                    seen.message = error_message(ex);
                                    // A transfer that broke mid-way leaves pieces
                                    // too, and the end state asks about those.
                                    seen.partials = take_partials();
                                    return;
                                }
                            }
                            if cancel_ref.load(Ordering::Relaxed) {
                                let mut seen = progress_arc.lock().unwrap_or_else(|guard| guard.into_inner());
                                seen.phase = Phase::Cancelled;
                                seen.partials = take_partials();
                                return;
                            }
                            if !job.options.dry_run && source.keep > 0 {
                                prune_old_files(&source.out_dir, source.keep, &source.filters);
                            }
                        }
                        let mut seen = progress_arc.lock().unwrap_or_else(|guard| guard.into_inner());
                        if matches!(seen.phase, Phase::Downloading) {
                            seen.phase = Phase::Done;
                        }
                    },
                );
            },
        );
    }

    /// Answers the question about the half downloaded files.
    ///
    /// Keeping changes nothing on disk: the pieces are exactly what the next run
    /// resumes from, which is why a cancel leaves them there in the first place.
    /// Deleting removes the files this run reported, no others, and the strip
    /// says how many went. An answer is final for this window: the list is
    /// emptied, and the window's own words take the question's place.
    fn answer_partials(&mut self, listed: &[String], keep: bool) {
        let mut progress = self
            .progress
            .lock()
            .unwrap_or_else(|guard| guard.into_inner());
        progress.partials.clear();
        if keep {
            progress.answer = format!(
                "Keeping {} half downloaded file(s): the next run continues them.",
                listed.len()
            );
            log::info(&progress.answer);
            return;
        }
        let mut removed = 0usize;
        for path in listed {
            if std::fs::remove_file(path).is_ok() {
                removed += 1;
            }
        }
        progress.answer = format!(
            "Removed {removed} of {} half downloaded file(s).",
            listed.len()
        );
        log::info(&progress.answer);
    }

    /// **Delete** is the answer that empties the run. The half downloaded files
    /// are what a transfer continues from, so with them gone there is nothing
    /// left to continue and the offer goes with them: `chosen` goes, the cancel
    /// flag goes with the run that is over, and the window goes back to the rows
    /// with their boxes as the last run left them - which is where a pick that
    /// starts over belongs. The strip keeps its lines: they are the finished
    /// run's own, and the next run adds its own to them.
    fn delete_partials(&mut self, listed: &[String]) {
        self.answer_partials(listed, false);
        self.chosen.clear();
        self.cancel.store(false, Ordering::Relaxed);
        let mut progress = self
            .progress
            .lock()
            .unwrap_or_else(|guard| guard.into_inner());
        progress.heading.clear();
        progress.phase = Phase::Selecting;
    }

    /// Starts the same rows again, from where the run left off. The half
    /// downloaded files are exactly what a transfer continues from, so resuming
    /// is the answer **Keep** and the download again in one press: the question
    /// is answered, the pieces stay where they are, and the rows start moving
    /// again under the same heading.
    fn resume(&mut self) {
        let chosen = self.chosen.clone();
        let words = {
            let mut progress = self
                .progress
                .lock()
                .unwrap_or_else(|guard| guard.into_inner());
            let kept = progress.partials.len();
            progress.partials.clear();
            // The phase's own heading again, as on the first run.
            progress.heading = String::new();
            progress.answer = if kept == 0 {
                "Resuming the run from where it stopped.".to_string()
            } else {
                format!("Resuming: keeping the {kept} half downloaded file(s) to continue them.")
            };
            progress.answer.clone()
        };
        log::info(&words);
        // The start clears the cancel flag the **Cancel** button set, so the
        // resumed worker is not the one that was stopped.
        self.start_download(chosen);
    }

    /// The files as rows: the mark of what each is doing, its source, its size,
    /// and a link to where it came from. The same list serves the running screen
    /// and the end screen, so a run's rows stay on screen as its result: the
    /// checks are the list of what came down. `running` is the window's say on
    /// whether the run is still up, which decides what the busy rows draw.
    fn file_rows(&self, ui: &mut egui::Ui, rows: &[RowState], running: bool) {
        let list = egui::ScrollArea::vertical()
            .auto_shrink([false, !running])
            .scroll_bar_visibility(egui::containers::scroll_area::ScrollBarVisibility::AlwaysVisible);
        let list = if running {
            list
        } else {
            list.max_height(END_LIST_MAX_HEIGHT)
        };
        list.show(ui, |ui| {
            egui::Grid::new("download_list")
                .spacing(egui::vec2(8.0, 4.0))
                .show(ui, |ui| {
                    for (index, entry) in self.entries.iter().enumerate() {
                        let state = if index < rows.len() {
                            rows[index]
                        } else {
                            RowState::Pending
                        };
                        let (rect, _) =
                            ui.allocate_exact_size(egui::vec2(MARK_SIZE, MARK_SIZE), egui::Sense::hover());
                        row_mark(ui, rect, state, running);
                        // One line to a row: the list is the run's result, and a
                        // cell that wraps puts the row's mark beside its own
                        // second line, which reads as two rows. The cells are cut
                        // instead, and the whole of a name is one hover, one
                        // click, or a strip line away.
                        ui.add_sized(
                            egui::vec2(ROW_SOURCE_WIDTH, ROW_CELL_HEIGHT),
                            egui::Label::new(entry.file.source_name.clone())
                                .truncate()
                                .show_tooltip_when_elided(true),
                        );
                        let size = match entry.file.size {
                            Some(bytes) => format_bytes(bytes),
                            None => "size unknown".to_string(),
                        };
                        ui.label(size);
                        ui.hyperlink_to(short_name(&entry.file.file_name), &entry.file.link_url);
                        ui.end_row();
                    }
                });
        });
    }
}

impl App for SelectionApp {
    /// egui 0.37 split `update` in two: `logic` runs on the context (viewport
    /// commands belong here), `ui` gets the root `Ui` the panels are drawn into.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // One upload, from bytes that are already pixels. The texture lives on
        // the GPU for the rest of the session.
        if self.logo.is_none() {
            self.logo = Some(ctx.load_texture("saishin logo", logo_image(), egui::TextureOptions::LINEAR));
        }

        // While work is running, the window asks for a frame about eight times a
        // second: that is what makes the strip, the spinner and the arrival of
        // the rows show without anybody moving the mouse.
        let phase = self.progress.lock().unwrap_or_else(|guard| guard.into_inner()).phase;
        if matches!(phase, Phase::Loading | Phase::Downloading) {
            ctx.request_repaint_after(Duration::from_millis(120));
        }

        if matches!(phase, Phase::Loading) {
            let taken = std::mem::replace(
                &mut *self.load.lock().unwrap_or_else(|guard| guard.into_inner()),
                LoadState::Working,
            );
            match taken {
                LoadState::Ready { entries, versions, note } => {
                    self.adopt_rows(entries, versions);
                    let mut progress = self.progress.lock().unwrap_or_else(|guard| guard.into_inner());
                    if let Some(note) = note {
                        // The rows are the whole story when nothing was refused,
                        // so the heading is free to carry the part that is not a
                        // row: a source that stayed silent has no row.
                        progress.heading = note;
                    }
                    progress.phase = Phase::Selecting;
                    ctx.request_repaint();
                }
                LoadState::Failed(message) => {
                    let mut progress = self.progress.lock().unwrap_or_else(|guard| guard.into_inner());
                    progress.heading = "Could not check the sources".to_string();
                    progress.message = message;
                    progress.phase = Phase::Failed;
                    ctx.request_repaint();
                }
                LoadState::Working => {}
            }
        }

        if self.window_centered && !self.shown {
            if self.centered_at_startup {
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                self.shown = true;
            } else if cfg!(target_os = "macos") {
                // The window is already on screen (winit cannot create it
                // hidden on macOS). Place it once, when the monitor size is
                // known, and never send OuterPosition again: the loop below
                // re-sends every frame and the window visibly jittered, the
                // show/hide churn being the flicker the Mac tester saw.
                let monitor = ctx.input(|i| i.viewport().monitor_size);
                if let Some(m) = monitor {
                    let size = egui::vec2(WINDOW_WIDTH, WINDOW_HEIGHT);
                    let target = egui::pos2(m.x / 2.0 - size.x / 2.0, m.y / 2.0 - size.y / 2.0);
                    ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(target));
                    self.shown = true;
                }
            } else {
                let (monitor, outer) = ctx.input(|i| {
                    let v = i.viewport();
                    (v.monitor_size, v.outer_rect)
                });
                if let (Some(m), Some(o)) = (monitor, outer) {
                    let size = o.size();
                    let target = egui::pos2(m.x / 2.0 - size.x / 2.0, m.y / 2.0 - size.y / 2.0);
                    ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(target));
                    if (o.min.x - target.x).abs() < 2.0 && (o.min.y - target.y).abs() < 2.0 {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                        self.shown = true;
                    }
                }
            }
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // The clipboard hands over whole lines - browser address bars and ini
        // snippets carry newlines and tabs - and the fields are one line
        // wide, with the list fields read as comma separated. Straightening
        // the paste here, before any field sees it, is what turns a pasted
        // block of urls into one list field the loader can read.
        ui.ctx().input_mut(|input| {
            for event in &mut input.events {
                if let egui::Event::Paste(text) = event {
                    *text = paste_clean(text);
                }
            }
        });

        let phase = self.progress.lock().unwrap_or_else(|guard| guard.into_inner()).phase;

        // The two kanji are outside egui's bundled font, so the glyphs have to
        // come from this machine. Asking for them is what makes eframe's system
        // font provider look them up; a machine without a font carrying them
        // gets the logo on its own, and no row of tofu.
        let kanji = ui.ctx().fonts_mut(|fonts| {
            fonts.has_glyphs(&egui::FontId::proportional(HEADER_WORD_SIZE), HEADER_WORD)
        });

        egui::Panel::top("header")
            .exact_size(HEADER_ROW)
            // The frame keeps the panel's own background; only the inset is set.
            .frame(
                egui::Frame::new()
                    .fill(ui.style().visuals.panel_fill)
                    .inner_margin(egui::Margin::symmetric(HEADER_SIDE_MARGIN, 0)),
            )
            .show_separator_line(false)
            .show(ui, |ui| {
                // Full height, centered: the logo and the word sit on one line
                // at the left, and the row keeps its height with no word in it.
                ui.horizontal_centered(|ui| {
                    if let Some(logo) = &self.logo {
                        ui.add(egui::Image::from_texture(logo).max_height(HEADER_LOGO));
                    }
                    if kanji {
                        ui.label(egui::RichText::new(HEADER_WORD).size(HEADER_WORD_SIZE).strong());
                    }
                });
            });

        self.log_panel(ui);

        match phase {
            Phase::Selecting => {
                egui::Panel::bottom("actions").show(ui, |ui| {
                    if self.entries.is_empty() {
                        // The check is the whole run when it finds nothing: no
                        // rows to pick, nothing to download, so one button answers
                        // it. What the sources said is in the strip above, and the
                        // heading says when one of them was refused. **Add
                        // source** stays: the empty list is exactly when a source
                        // is wanted, and with every source deleted this is the
                        // window's only way out.
                        ui.horizontal(|ui| {
                            if ui.button("+ Add source").on_hover_text("Add a new download source to saishin.ini.").clicked() {
                                self.editor = Editor::Add(SourceForm::new());
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let ok = ui.add_sized(
                                    egui::vec2(OK_WIDTH, OK_HEIGHT),
                                    egui::Button::new(egui::RichText::new("OK").strong()),
                                );
                                if !self.end_focused {
                                    ok.request_focus();
                                    self.end_focused = true;
                                }
                                if ok.clicked() {
                                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                                }
                            });
                        });
                        return;
                    }
                    ui.horizontal(|ui| {
                        if ui.button("+ Add source").on_hover_text("Add a new download source to saishin.ini.").clicked() {
                            self.editor = Editor::Add(SourceForm::new());
                        }
                        if ui.button("Select all").clicked() {
                            for entry in self.entries.iter_mut() {
                                entry.selected = true;
                            }
                        }
                        if ui.button("Select none").clicked() {
                            for entry in self.entries.iter_mut() {
                                entry.selected = false;
                            }
                        }
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Download selected").clicked() {
                            let chosen = self.entries
                                .iter()
                                .enumerate()
                                .filter(|(_, entry)| entry.selected)
                                .map(|(index, _)| index)
                                .collect();
                            self.start_download(chosen);
                        }
                        if ui.button("Cancel").clicked() {
                            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                    });
                });

                egui::CentralPanel::default().show(ui, |ui| {
                    ui.heading("Saishin - new artifacts");

                    if self.entries.is_empty() {
                        // Every source deleted is a legal state of the file, and
                        // this is the window's one screen for saying so.
                        if self.model.sources.is_empty() {
                            ui.label("No sources in saishin.ini. Use **Add source** below.");
                            return;
                        }
                        ui.label("No new artifacts.");
                        // The sections are all reachable here: none of them has
                        // rows, so the list below is the whole file. An actions
                        // source has the releases of its repository to offer even
                        // with no rows of its own, and its right-click is the way
                        // in.
                        let model = self.model.clone();
                        if let Some(action) = self.quiet_list(ui, &model, &[]) {
                            self.row_action(action, &model);
                            ui.ctx().request_repaint();
                        }
                        return;
                    }

                    ui.label(format!("{} new artifact(s)", self.entries.len()));
                    ui.label("Pick an older version in the version column to download that instead. \
                              Right-click a source for the releases of its repository.");

                    // Picking a version changes rows, so the picks are
                    // collected while drawing and applied once the list is
                    // rendered. The same pattern serves the row's trash and
                    // pencil, and the release menu: a click is remembered, and
                    // the rows are rewritten when the grid has let go of them.
                    let mut picks: Vec<(usize, usize)> = Vec::new();
                    let mut row_action: Option<RowAction> = None;
                    // The rows ask the model for the section a name edits,
                    // and the drawing loop already borrows the app.
                    let model = self.model.clone();
                    // Which release each source's rows show, so the menus can
                    // mark the entry that is already on screen.
                    let shown_releases = source_picks(&self.entries, &self.families);
                    // The menus are read-only while the rows are being drawn, so
                    // the list comes along as one shared reference.
                    let releases = Arc::clone(&self.releases);
                    // A press on a source name opens its repository's page, and
                    // the name's repository lives in the job the rows came from.
                    let job = Arc::clone(&self.job);
                    // The marks ride the first row of each source only: the
                    // rows of one source stand under one section, and the
                    // marks above its name answer for all of them.
                    let mut last_source: Option<String> = None;
                    // Which sections have rows: the ones without are listed
                    // under the table, where their marks can reach them too.
                    let seen: Vec<String> = self
                        .entries
                        .iter()
                        .map(|entry| entry.file.source_name.to_lowercase())
                        .collect();

                    egui::ScrollArea::both()
                        .auto_shrink([false, false])
                        .scroll_bar_visibility(egui::containers::scroll_area::ScrollBarVisibility::AlwaysVisible)
                        .show(ui, |ui| {
                            egui::Grid::new("artifact_list")
                                .spacing(egui::vec2(8.0, 4.0))
                                .show(ui, |ui| {
                                    ui.label("");
                                    ui.strong("source");
                                    ui.strong("size");
                                    ui.strong("version");
                                    ui.strong("file");
                                    ui.end_row();
                                    for (index, entry) in self.entries.iter_mut().enumerate() {
                                        // Checkmark on every row; the trash and
                                        // the pencil only where the source
                                        // starts: the marks edit one section,
                                        // and repeating them per row is noise.
                                        let source = entry.file.source_name.clone();
                                        let marks = last_source
                                            .as_deref()
                                            .map_or(true, |prev| !prev.eq_ignore_ascii_case(&source));
                                        last_source = Some(source.clone());
                                        ui.horizontal(|ui| {
                                            ui.checkbox(&mut entry.selected, "");
                                            if marks {
                                                let trash = icon_button(
                                                    ui,
                                                    &format!("trash-{source}"),
                                                    &format!("Delete [{source}] from saishin.ini"),
                                                    TRASH_RED,
                                                    paint_trash,
                                                );
                                                let edit = icon_button(
                                                    ui,
                                                    &format!("edit-{source}"),
                                                    &format!("Edit [{source}]"),
                                                    PENCIL_BLUE,
                                                    paint_pencil,
                                                );
                                                if trash {
                                                    row_action =
                                                        Some(RowAction::Delete(source.clone()));
                                                }
                                                if edit {
                                                    row_action = Some(RowAction::Edit(source));
                                                }
                                            }
                                        });
                                        // The source cell is the row's handle on
                                        // the releases of its repository: a
                                        // right-click lists them, and picking one
                                        // points every row of the source at that
                                        // release. The cell is named for the row's
                                        // artifact, so the menu has one id per row
                                        // and does not move when the rows above it
                                        // change.
                                        let name = entry.file.source_name.clone();
                                        let offers = releases.get(&name.to_lowercase()).cloned();
                                        let shown = shown_releases
                                            .get(&name.to_lowercase())
                                            .cloned()
                                            .unwrap_or_default();
                                        ui.push_id((name.as_str(), entry.file.group_key.as_str()), |ui| {
                                            // The cell keeps the list's fixed
                                            // source width: a truncating label
                                            // asks for as little as it can get
                                            // away with, and a grid column that
                                            // follows it would collapse. The
                                            // cell, not the text, takes the
                                            // pointer: a label's own rect is
                                            // only as wide as the glyphs in it,
                                            // so a name of six letters would
                                            // answer a click across thirty
                                            // points of a column that is five
                                            // times that. Nothing is selectable
                                            // here - selecting a source's name
                                            // is nobody's aim, and a selectable
                                            // label senses the pointer over its
                                            // text and would swallow the click
                                            // the cell is meant to answer.
                                            let (cell, name_cell) = ui.allocate_at_least(
                                                egui::vec2(ROW_SOURCE_WIDTH, ROW_CELL_HEIGHT),
                                                egui::Sense::click(),
                                            );
                                            ui.put(
                                                cell,
                                                egui::Label::new(name.clone())
                                                    .selectable(false)
                                                    .halign(egui::Align::LEFT)
                                                    .truncate()
                                                    .show_tooltip_when_elided(true),
                                            );
                                            // Only a source with releases to
                                            // show says what a right-click
                                            // answers, and only one naming a
                                            // repository what a press opens.
                                            let repo = repository_url(
                                                &job.sources,
                                                &job.config,
                                                &name,
                                            );
                                            let tip =
                                                source_name_tip(offers.is_some(), repo.is_some());
                                            let name_cell = match tip {
                                                Some(tip) => name_cell.on_hover_text(tip),
                                                None => name_cell,
                                            };
                                            if name_cell.clicked() {
                                                if let Some(url) = repo {
                                                    ui.ctx().open_url(egui::OpenUrl::new_tab(url));
                                                }
                                            }
                                            if let Some(offers) = offers {
                                                // The menu's closure runs only
                                                // while the menu is open, so a
                                                // long release list is not measured
                                                // on every frame.
                                                egui::Popup::context_menu(&name_cell).show(|ui| {
                                                    if let Some(chosen) = release_menu(ui, &offers, &shown) {
                                                        row_action =
                                                            Some(RowAction::Release(name.clone(), chosen));
                                                        ui.close();
                                                    }
                                                });
                                            }
                                        });
                                        let size = match entry.file.size {
                                            Some(bytes) => format_bytes(bytes),
                                            None => "size unknown".to_string(),
                                        };
                                        ui.label(size);
                                        match entry.family {
                                            None => { ui.label(entry.file.version_label.clone()); }
                                            Some(family) if !is_family_owner(&self.families, family, index) => {
                                                // Same versions as the row that
                                                // owns the dropdown, and its
                                                // pick switches this row too.
                                                ui.label(entry.file.version_label.clone());
                                            }
                                            Some(family) => {
                                                // One dropdown for every row of
                                                // the family.
                                                let labels = self.families[family].labels.clone();
                                                let picked = self.families[family].picked;
                                                // Full file names are listed
                                                // next to the version whenever
                                                // this row's names differ, so
                                                // picking an entry is never a
                                                // guess.
                                                let show_names = entry.versions.len() > 1
                                                    && entry.versions.iter().any(|version| {
                                                        version.file_name != entry.versions[0].file_name
                                                    });
                                                let versions = entry.versions.clone();
                                                let mut current = picked;
                                                egui::ComboBox::from_id_salt((index, &entry.file.source_name, &entry.file.group_key))
                                                    .selected_text(version_cell_label(&entry.file, false))
                                                    .show_ui(ui, |ui| {
                                                        for (i, label) in labels.iter().enumerate() {
                                                            let text = match versions.get(i) {
                                                                Some(version) => version_cell_label(version, show_names),
                                                                None => label.clone(),
                                                            };
                                                            if ui.selectable_value(&mut current, i, text).changed() {
                                                                picks.push((family, i));
                                                            }
                                                        }
                                                    });
                                            }
                                        }
                                        ui.hyperlink_to(&entry.file.file_name, &entry.file.link_url);
                                        ui.end_row();
                                    }
                                });

                            // The sources the run found nothing new for stand
                            // below the table, so the marks reach every section
                            // in the file, not just the ones with rows.
                            if let Some(action) = self.quiet_list(ui, &model, &seen) {
                                row_action = Some(action);
                            }
                        });

                    if let Some(action) = row_action {
                        self.row_action(action, &model);
                        ui.ctx().request_repaint();
                    }

                    if !picks.is_empty() {
                        apply_picks(&mut self.entries, &mut self.families, picks);
                        // Redraw right away, so the columns beside the picked
                        // row show the version that was chosen.
                        ui.ctx().request_repaint();
                    }
                });
            }
            Phase::Downloading => {
                egui::Panel::bottom("actions").show(ui, |ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Cancel").clicked() {
                            self.cancel.store(true, Ordering::Relaxed);
                        }
                    });
                });

                egui::CentralPanel::default().show(ui, |ui| {
                    let (rows, done, total) = {
                        let progress = self
                            .progress
                            .lock()
                            .unwrap_or_else(|guard| guard.into_inner());
                        (progress.rows.clone(), progress.done, progress.total)
                    };
                    ui.heading("Downloading...");
                    ui.label(format!("{done} of {total} files"));
                    self.file_rows(ui, &rows, true);
                });
            }
            Phase::Loading => {
                egui::Panel::bottom("actions").show(ui, |ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Cancel").clicked() {
                            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                    });
                });

                egui::CentralPanel::default().show(ui, |ui| {
                    ui.heading("Checking sources...");
                    let (rect, _) = ui.allocate_exact_size(egui::vec2(24.0, 24.0), egui::Sense::hover());
                    egui::Spinner::new().size(24.0).paint_at(ui, rect);
                    ui.label("The strip below lists each source as it answers.");
                });
            }
            _ => {
                // close_on_finish is the old habit; the default keeps the window
                // on the end state, because the strip is the report.
                let partials = self
                    .progress
                    .lock()
                    .unwrap_or_else(|guard| guard.into_inner())
                    .partials
                    .clone();
                let phase = self
                    .progress
                    .lock()
                    .unwrap_or_else(|guard| guard.into_inner())
                    .phase;
                // A run that stopped with a file half downloaded asks about it
                // first, and a window that closes itself cannot ask: the question
                // outranks the config's habit, once, for as long as the pieces
                // are on disk.
                let close_on_finish = self.job.config.close_on_finish && partials.is_empty();
                if !close_on_finish {
                    egui::Panel::bottom("end_actions").show(ui, |ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            // **OK** is the word for a run that is over, and it
                            // sits in the corner where a dismiss button belongs.
                            // It is the wider button, because it is the one every
                            // end state answers, and it is the focused one, so the
                            // run's last press can be Enter on the keyboard.
                            let ok = ui.add_sized(
                                egui::vec2(OK_WIDTH, OK_HEIGHT),
                                egui::Button::new(egui::RichText::new("OK").strong()),
                            );
                            if !self.end_focused {
                                ok.request_focus();
                                self.end_focused = true;
                            }
                            if ok.clicked() {
                                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                            }
                            if !partials.is_empty() {
                                // The answers are buttons, not a box: the window
                                // is where this run's story is, and the list the
                                // question is about is drawn right above them.
                                if ui.button("Delete").clicked() {
                                    // Deleting the pieces takes the resume with
                                    // them and puts the window back at the rows.
                                    self.delete_partials(&partials);
                                }
                                if ui.button("Keep").clicked() {
                                    self.answer_partials(&partials, true);
                                }
                            }
                            if can_resume(phase, &self.chosen) && ui.button("Resume").clicked() {
                                // One press answers the question and starts the
                                // same rows again where they stopped.
                                self.resume();
                            }
                        });
                    });
                }

                egui::CentralPanel::default().show(ui, |ui| {
                    // Read once and cloned: the list is drawn by `file_rows`,
                    // which needs the window, and a guard held across that would
                    // keep the window borrowed.
                    let (heading, phase, message, answer, rows, done) = {
                        let progress = self
                            .progress
                            .lock()
                            .unwrap_or_else(|guard| guard.into_inner());
                        let heading = if progress.heading.is_empty() {
                            match progress.phase {
                                Phase::Done => "\u{2714} Done".to_string(),
                                Phase::Cancelled => "Cancelled".to_string(),
                                Phase::Failed => "Download failed".to_string(),
                                _ => "Saishin".to_string(),
                            }
                        } else {
                            progress.heading.clone()
                        };
                        (
                            heading,
                            progress.phase,
                            progress.message.clone(),
                            progress.answer.clone(),
                            progress.rows.clone(),
                            progress.done,
                        )
                    };
                    ui.heading(heading);
                    match phase {
                        Phase::Done => {
                            ui.label(format!("{done} file(s) updated."));
                        }
                        Phase::Cancelled => {
                            ui.label("Download cancelled.");
                        }
                        Phase::Failed => {
                            ui.label(message);
                        }
                        _ => {}
                    }
                    // The list the run worked through is the run's result, so it
                    // stays: the checks say what came down, and a row a cancel
                    // stopped is drawn standing still. A run that ended before
                    // any file started has no rows to show.
                    if !rows.is_empty() {
                        self.file_rows(ui, &rows, false);
                    }
                    if !partials.is_empty() {
                        ui.label(format!(
                            "{} file(s) are half downloaded, where they were being written:",
                            partials.len()
                        ));
                        for path in partials.iter() {
                            ui.label(format!("  {}  {}", path, partial_size(path)));
                        }
                        ui.label("Keeping them lets the next run continue where this one stopped. Deleting them leaves nothing behind.");
                    } else if !answer.is_empty() {
                        ui.label(answer);
                    }
                    if !close_on_finish {
                        ui.label("The strip below lists what this run did.");
                    }
                });

                if close_on_finish {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }

        // The editor's dialogs sit over whichever phase is showing, drawn last
        // so the modal covers the panels it borrows.
        self.editor_windows(ui);
    }
}

#[cfg(windows)]
fn centered_position(width: f32, height: f32) -> Option<[f32; 2]> {
    use std::ffi::c_void;
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::HiDpi::GetDpiForSystem;
    use windows::Win32::UI::WindowsAndMessaging::{
        SystemParametersInfoW, SPI_GETWORKAREA,
    };
    let mut rect = RECT::default();
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut rect as *mut RECT as *mut c_void),
            windows::Win32::UI::WindowsAndMessaging::SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    if ok.is_err() {
        return None;
    }
    let dpi = unsafe { GetDpiForSystem() } as f32;
    let scale = if dpi > 0.0 { dpi / 96.0 } else { 1.0 };
    let left = rect.left as f32 / scale;
    let top = rect.top as f32 / scale;
    let work_w = (rect.right - rect.left) as f32 / scale;
    let work_h = (rect.bottom - rect.top) as f32 / scale;
    Some([left + (work_w - width) / 2.0, top + (work_h - height) / 2.0])
}

#[cfg(not(windows))]
fn centered_position(_width: f32, _height: f32) -> Option<[f32; 2]> {
    None
}

pub fn run_gui(
    sources: Vec<SourceConfig>,
    config: AppConfig,
    token: Option<String>,
    options: Options,
    config_path: String,
) -> Result<Vec<String>, AppError> {
    let window_centered = config.window_centered;
    // The file as the editor sees it. Read before the window opens: a file
    // that cannot be read at all is a start-up failure, told like any other.
    let model = config::load_model(&config_path)?;
    let job = Arc::new(GuiJob { sources, config, token, options });
    let result = Arc::new(GuiResult { updated: Mutex::new(Vec::new()) });
    let cancel = Arc::new(AtomicBool::new(false));
    let progress = Arc::new(Mutex::new(GuiProgress { phase: Phase::Loading, done: 0, total: 0, message: "".to_string(), heading: "".to_string(), rows: Vec::new(), partials: Vec::new(), answer: String::new() }));
    let load = Arc::new(Mutex::new(LoadState::Working));

    let mut native_options = eframe::NativeOptions::default();
    // Never eframe's built-in centering: on macOS it is the same hide/center/
    // show dance, and winit cannot honor hidden-before-map there, so it
    // flickers (emilk/egui#4724). Windows centers pre-map via
    // centered_position(); macOS centers once in logic(); X11/Wayland centers
    // in the existing loop, where hidden-at-creation is honored.
    native_options.centered = false;
    native_options.persist_window = false;
    // The window icon is the logo, taken as the pixels the build script wrote:
    // no PNG decode at start-up.
    let app_icon = Arc::new(egui::IconData {
        rgba: LOGO_RGBA.to_vec(),
        width: LOGO_SIZE as u32,
        height: LOGO_SIZE as u32,
    });
    // Windows centers pre-map (centered_position reads the work area) and
    // starts hidden. macOS starts visible: winit cannot create a window hidden
    // there, and logic() places it in one jump. Elsewhere the window starts
    // hidden and logic() centers and shows it.
    #[cfg_attr(target_os = "macos", allow(unused_variables))]
    let startup_center = if window_centered && !cfg!(target_os = "macos") {
        centered_position(WINDOW_WIDTH, WINDOW_HEIGHT)
    } else {
        None
    };
    let centered_at_startup = startup_center.is_some();
    let mut builder = egui::ViewportBuilder::default()
        .with_inner_size([WINDOW_WIDTH, WINDOW_HEIGHT])
        .with_min_inner_size([620.0, 380.0])
        .with_icon(app_icon)
        // The same identity `-V` answers: a screenshot, a bug report and a
        // taskbar row can all name the build they came from.
        .with_title(format!(
            "Saishin {} ({})",
            crate::BUILD_VERSION,
            crate::BUILD_GIT
        ));
    builder = match startup_center {
        Some([x, y]) => builder.with_position([x, y]).with_visible(false),
        // On macOS, start visible: hidden-before-map is what winit cannot
        // honor, and logic() places the window in one jump.
        None => builder.with_visible(window_centered && cfg!(target_os = "macos") || !window_centered),
    };
    native_options.viewport = builder;
    let gui_result = Arc::clone(&result);
    let outcome = run_native(
        "Saishin",
        native_options,
        Box::new(move |_| Ok(Box::new(SelectionApp::new_loading(job, gui_result, cancel, progress, load, model, window_centered, centered_at_startup)))),
    );

    if let Err(ex) = outcome {
        return Err(AppError::Download {
            status: 0,
            message: format!("GUI failed: {ex}"),
        });
    }

    let updated = result.updated.lock().unwrap_or_else(|guard| guard.into_inner());
    Ok(updated.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    fn empty_model() -> ConfigModel {
        ConfigModel { path: String::new(), header: String::new(), sources: Vec::new() }
    }

    /// The config a window is drawn with: the public api, so a source's page
    /// reads as github.com's, and nothing else at its default.
    fn menu_config() -> AppConfig {
        AppConfig {
            base_directory: String::new(),
            default_out_dir: String::new(),
            github_api_url: "https://api.github.com".to_string(),
            keyring_service: "saishin".to_string(),
            window_centered: false,
            close_on_finish: false,
            gui: crate::config::GuiMode::Off,
            releases: 10,
            sources: Vec::new(),
        }
    }

    // ---------------------------------------------------------------------
    // The window, drawn with no display.
    //
    // egui's input loop runs on its own: hand it the events a hand on a mouse
    // sends and it reports what it drew. What it drew is read from the
    // accessibility tree, which names every widget it exposes and says where,
    // so a test can find the source cell of a row, right-click it, and ask
    // whether the menu arrived - and where. A click on a menu's row is a click
    // on a rect, and the rows the window ends up with is the answer.
    // ---------------------------------------------------------------------

    /// One thing the window showed, as the accessibility tree named it, and the
    /// rect it took. `rect` is the whole reason to read the tree at all: a
    /// menu that exists only off screen is a menu nobody can read.
    #[derive(Debug, Clone)]
    struct Mark {
        name: String,
        rect: egui::Rect,
    }

    impl Mark {
        /// The name the tree gives this node: a button is named by its label,
        /// a plain text by its value, a menu by the name it was given.
        fn named(node: &egui::accesskit::Node) -> Option<String> {
            node.label()
                .or(node.value())
                .or(node.description())
                .map(|name| name.to_string())
        }
    }

    struct Window {
        ctx: egui::Context,
        app: SelectionApp,
        time: f64,
        /// What the last frame produced: the tree, and the urls it asked for.
        last: Option<egui::FullOutput>,
    }

    impl Window {
        fn new(app: SelectionApp) -> Self {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            Self { ctx, app, time: 0.0, last: None }
        }

        fn frame(&mut self, events: Vec<egui::Event>) {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(WINDOW_WIDTH, WINDOW_HEIGHT),
                )),
                time: Some(self.time),
                events,
                ..egui::RawInput::default()
            };
            self.time += 1.0 / 60.0;
            let mut frame = eframe::Frame::_new_kittest();
            let ctx = self.ctx.clone();
            let out = ctx.run_ui(input, |ui| self.app.ui(ui, &mut frame));
            // Nothing tessellates the shapes here, so the texture work egui
            // hands out has no one to take it; say it is spent, as a renderer
            // that painted it would.
            let mut out = out;
            out.textures_delta.clear();
            out.shapes.clear();
            self.last = Some(out);
        }

        fn idle(&mut self) {
            self.frame(Vec::new());
        }

        /// Every named node of the last frame.
        fn marks(&self) -> Vec<Mark> {
            let Some(update) = self
                .last
                .as_ref()
                .and_then(|out| out.platform_output.accesskit_update.as_ref())
            else {
                return Vec::new();
            };
            update
                .nodes
                .iter()
                .filter_map(|(_, node)| {
                    let name = Mark::named(node)?;
                    let b = node.bounds()?;
                    let rect = egui::Rect::from_min_max(
                        egui::pos2(b.x0 as f32, b.y0 as f32),
                        egui::pos2(b.x1 as f32, b.y1 as f32),
                    );
                    Some(Mark { name, rect })
                })
                .collect()
        }

        fn has(&self, name: &str) -> bool {
            self.marks().iter().any(|mark| mark.name == name)
        }

        /// A right-click at `pos`, as the OS sends it: a press in one frame,
        /// the release in the next.
        fn right_click(&mut self, pos: egui::Pos2) {
            self.frame(vec![egui::Event::PointerMoved(pos)]);
            self.frame(vec![button(pos, egui::PointerButton::Secondary, true)]);
            self.frame(vec![button(pos, egui::PointerButton::Secondary, false)]);
        }

        /// A left-click at `pos`, sent the same way.
        fn left_click(&mut self, pos: egui::Pos2) {
            self.frame(vec![egui::Event::PointerMoved(pos)]);
            self.frame(vec![button(pos, egui::PointerButton::Primary, true)]);
            self.frame(vec![button(pos, egui::PointerButton::Primary, false)]);
        }

        /// The urls the last frame asked the OS to open, in order.
        fn opened(&self) -> Vec<String> {
            self.last
                .as_ref()
                .map(|out| {
                    out.platform_output
                        .commands
                        .iter()
                        .filter_map(|command| match command {
                            egui::OutputCommand::OpenUrl(open) => Some(open.url.clone()),
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default()
        }
    }

    fn button(pos: egui::Pos2, button: egui::PointerButton, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button,
            pressed,
            modifiers: egui::Modifiers::default(),
        }
    }

    /// One file of one workflow run: the label is the run's number, and the date
    /// is what the menu's order is built on.
    fn run_file(source: &str, group: &str, run: &str, day: i64) -> PendingFile {
        PendingFile {
            source_name: source.to_string(),
            url: format!("https://example.invalid/{source}/{group}/{run}/download"),
            link_url: format!("https://example.invalid/{source}/actions/runs/{run}"),
            file_name: format!("{group}.zip"),
            group_key: group.to_string(),
            version_label: run.to_string(),
            size: Some(1024),
            release_tag: run.to_string(),
            changelog: String::new(),
            published_at: Some(Utc.timestamp_opt(day, 0).unwrap()),
            json_accept: false,
            destination: format!("/tmp/{group}.zip"),
            from_release: false,
            overwrite: false,
        }
    }

    /// One asset of one GitHub release: the label is the release's tag, it says
    /// where it came from, which is all the right-click menu reads, and its link
    /// is the release's page, the way the rows the check builds are made.
    fn release_file(source: &str, group: &str, tag: &str, day: i64) -> PendingFile {
        PendingFile {
            from_release: true,
            link_url: format!("https://example.invalid/{source}/releases/tag/{tag}"),
            ..run_file(source, group, tag, day)
        }
    }

    /// Two assets of one release, as a repository publishes them: same tag, same
    /// date, two group keys.
    fn release_group(source: &str, tag: &str, day: i64) -> Vec<PendingFile> {
        vec![release_file(source, "dmdext", tag, day), release_file(source, "dmdserver", tag, day)]
    }

    /// Two artifacts of one run, as a workflow uploads them: same run number,
    /// same date, two group keys.
    fn run_group(source: &str, run: &str, day: i64) -> Vec<PendingFile> {
        vec![run_file(source, "dmdext", run, day), run_file(source, "dmdserver", run, day)]
    }

    /// **One release, one menu entry.** A release's assets arrive as separate
    /// version groups, so a release carrying two of the source's files would be
    /// listed twice if the menu read the groups straight, and picking it would
    /// add the same release twice.
    #[test]
    fn a_release_with_several_assets_is_one_offer_with_both_files() {
        let offers = release_offers(&[release_group("builds", "v2", 4100)]);
        assert_eq!(offers.len(), 1, "the menu lists releases, not assets");
        assert_eq!(offers[0].label, "v2");
        assert_eq!(offers[0].files.len(), 2, "the pick has to bring both files");
        // The same file listed in two groups (a shared url) is one file.
        let twice = vec![
            vec![release_file("builds", "dmdext", "v2", 4100)],
            vec![release_file("builds", "dmdext", "v2", 4100)],
        ];
        assert_eq!(release_offers(&twice)[0].files.len(), 1);
    }

    /// **The menu lists releases, not the runs the dropdown already walks.** A
    /// run's artifacts sit in the same version groups as a release's assets, and
    /// a run label repeating a tag a row already shows is not a release.
    #[test]
    fn the_menu_offers_the_releases_and_leaves_the_runs_to_the_dropdown() {
        let offers = release_offers(&[
            run_group("builds", "41", 4100),
            release_group("builds", "v2", 4000),
        ]);
        let labels: Vec<&str> = offers.iter().map(|offer| offer.label.as_str()).collect();
        assert_eq!(labels, ["v2"], "the run is the dropdown's, not the menu's");
        assert_eq!(offers[0].files.len(), 2);
    }

    /// **Newest first**, which is the order the dropdown already uses: the menu
    /// is read top down, and the release the repository published last is the
    /// one a pointer stops on.
    #[test]
    fn the_release_menu_leads_with_the_newest_release() {
        // Groups arrive per asset, each newest first, so the newest release of
        // the second asset sits between two releases of the first.
        let offers = release_offers(&[
            release_group("builds", "v3", 3000),
            release_group("builds", "v1", 1000),
            release_group("builds", "v2", 2000),
        ]);
        let labels: Vec<&str> = offers.iter().map(|offer| offer.label.as_str()).collect();
        assert_eq!(labels, ["v3", "v2", "v1"], "the date decides, not the tag's face");
        // A release with no date is the oldest of them: nothing says it is new.
        let undated = PendingFile {
            published_at: None,
            ..release_file("builds", "dmdext", "v9", 0)
        };
        let offers = release_offers(&[vec![undated], release_group("builds", "v1", 1000)]);
        let labels: Vec<&str> = offers.iter().map(|offer| offer.label.as_str()).collect();
        assert_eq!(labels, ["v1", "v9"]);
    }

    /// A source of the kind the menu reads, with everything the menu does not
    /// look at at its default.
    fn menu_source(name: &str, kind: SourceKind) -> SourceConfig {
        SourceConfig {
            name: name.to_string(),
            kind,
            owner: "owner".to_string(),
            repo: "repo".to_string(),
            tag: "latest".to_string(),
            private: false,
            workflow: "CI".to_string(),
            max_runs: 10,
            only_successful: true,
            branch: String::new(),
            releases: 10,
            keep: 0,
            changelog: false,
            version_suffix: false,
            urls: Vec::new(),
            filters: vec!["*.zip".to_string()],
            out_dir: "out".to_string(),
            extract: None,
        }
    }

    /// **The menu exists for every source that names a repository and whose
    /// repository published releases**, which is the whole of "even for those who
    /// say there is no new artifacts": the version groups are built for all of
    /// them, and the check's verdict on newness has nothing to do with what the
    /// menu can offer. A `type = github` source is one of them: it is the common
    /// reason a source reports nothing at all - its newest release is already on
    /// disk - so it is the source a right-click gets asked of. A `type = url`
    /// source names no repository, so there is nothing to list.
    #[test]
    fn every_source_with_a_repository_gets_a_release_menu() {
        let sources: Vec<SourceConfig> = vec![
            menu_source("Builds", SourceKind::Actions),
            menu_source("quiet", SourceKind::Actions),
            menu_source("published", SourceKind::GitHub),
            menu_source("plain", SourceKind::Url),
        ];
        let mut offered = HashMap::new();
        // The actions source's groups carry its runs (the dropdown's) and its
        // repository's releases (the menu's), as `collect_versions` merges them.
        offered.insert(("builds".to_string(), "dmdext".to_string()), vec![
            release_file("builds", "dmdext", "v2", 2000),
            run_file("builds", "dmdext", "41", 4100),
        ]);
        offered.insert(("builds".to_string(), "dmdserver".to_string()), vec![
            release_file("builds", "dmdserver", "v2", 2000),
            run_file("builds", "dmdserver", "41", 4100),
        ]);
        // A source whose repository publishes nothing has no runs either, so its
        // groups carry only runs and the menu has nothing to say.
        offered.insert(("quiet".to_string(), "app".to_string()), run_group("quiet", "41", 4100));
        // A github source's files are release assets, and its dropdown walks them.
        offered.insert(("published".to_string(), "app".to_string()), vec![
            release_file("published", "app", "v2", 2000),
        ]);
        // A url source's files name no release, and its kind has no repository.
        offered.insert(("plain".to_string(), "app".to_string()), vec![release_file("plain", "app", "v2", 2000)]);
        let menus = releases_of_sources(&sources, &offered);
        // The keys are lower case, so a row's name finds one whatever the section
        // spelled it as.
        let mut keys: Vec<String> = menus.keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, ["builds", "published"]);
        assert_eq!(menus["builds"].len(), 1);
        // A source whose groups carry no release has no menu to open, a github
        // source's releases are the menu's, and a url source is out for want of
        // a repository.
        assert!(!menus.contains_key("quiet"), "no release, no menu");
        assert_eq!(menus["published"][0].label, "v2");
        assert!(!menus.contains_key("plain"), "a url source names no repository");
    }

    /// A name answers a press with the repository's page.** The rows' links
    /// reach one release, and the section names the repository they all came
    /// from; a press on the source's name is the way to that. A `type = url`
    /// source has no repository, and a source whose section left `repo` out has
    /// none either, so those names open nothing.
    #[test]
    fn a_press_opens_the_repository_of_a_source_that_names_one() {
        let mut nameless = menu_source("vague", SourceKind::GitHub);
        nameless.repo = " ".to_string();
        let sources = vec![
            menu_source("Builds", SourceKind::Actions),
            menu_source("plain", SourceKind::Url),
            nameless.clone(),
            menu_source("internal", SourceKind::Actions),
        ];
        // The lookup ignores case: a row is named as the section spelled it.
        assert_eq!(
            repository_url(&sources, &menu_config(), "BUILDS").as_deref(),
            Some("https://github.com/owner/repo")
        );
        assert_eq!(repository_url(&sources, &menu_config(), "plain"), None);
        assert_eq!(repository_url(&sources, &menu_config(), "vague"), None, "no repo to name");
        assert_eq!(repository_url(&sources, &menu_config(), "elsewhere"), None, "no such section");
        // A server's page sits under the same host its api answers on, and the
        // public api's host names the public site.
        let mut enterprise = menu_config();
        enterprise.github_api_url = "https://ghe.example.com/api/v3".to_string();
        assert_eq!(
            repository_url(&sources, &enterprise, "internal").as_deref(),
            Some("https://ghe.example.com/owner/repo")
        );
        assert_eq!(
            repository_url(&sources, &menu_config(), "internal").as_deref(),
            Some("https://github.com/owner/repo")
        );
    }

    /// **A pick says itself in the rows it moved.** The menu marks the release
    /// the rows are on, and it reads that off the rows' own family pick, so a
    /// pick that left the family's label behind would show the menu pointing at
    /// the release the rows were on before it.
    #[test]
    fn a_picked_release_is_the_release_the_rows_and_the_menu_agree_on() {
        let versions = release_group("builds", "v2", 2000);
        let mut entries: Vec<ArtifactEntry> = versions
            .iter()
            .map(|file| ArtifactEntry {
                file: file.clone(),
                selected: true,
                versions: vec![file.clone()],
                version_index: 0,
                family: None,
            })
            .collect();
        // An older release of the same assets, in the rows' dropdown.
        for entry in entries.iter_mut() {
            let group = entry.file.group_key.clone();
            entry.versions = vec![release_file("builds", &group, "v2", 2000), release_file("builds", &group, "v1", 1000)];
        }
        let mut families: Vec<VersionFamily> = Vec::new();
        assign_families(&mut entries, &mut families, 0);
        assert_eq!(families.len(), 1, "both rows offer the same releases, so one dropdown");

        // The menu's idea of the release the rows are on.
        assert_eq!(source_picks(&entries, &families).get("builds").cloned().unwrap(), "v2");
        // The pick: an older release, on the row that does not draw the dropdown.
        let older = release_file("builds", "dmdserver", "v1", 1000);
        set_row_to_version(&mut entries, &mut families, 1, &older);
        assert_eq!(entries[1].version_index, 1, "the row points at the older release");
        assert_eq!(families[0].picked, 1, "the dropdown moved with the row");
        assert_eq!(source_picks(&entries, &families).get("builds").cloned().unwrap(), "v1");
        // The row that moved has to replace what is at its destination: the
        // asset's name carries no tag, so the file there is v2's, and it is the
        // right size for a plain download to call it up to date.
        assert!(entries[1].file.overwrite, "the moved row overwrites its file");
        // The row the pick left alone keeps the plain rule, so a stopped run
        // can start its rows again from where they left off.
        assert!(!entries[0].file.overwrite, "an untouched row skips what is there");
        // Naming the version a row already shows is not a move, so it is not a
        // forced download either.
        set_row_to_version(&mut entries, &mut families, 1, &older);
        assert!(entries[1].file.overwrite, "the row is still the moved one");
        set_row_to_version(&mut entries, &mut families, 0, &release_file("builds", "dmdext", "v2", 2000));
        assert!(!entries[0].file.overwrite, "naming the version a row shows forces nothing");
    }

    /// **A dropdown pick moves the same file rule as a release pick.** The
    /// versions of one artifact all land at one destination name, so the version
    /// chosen in the dropdown is the file that belongs at that path, and the row
    /// that switched has to write over what is there.
    #[test]
    fn a_dropdown_pick_moves_its_rows_over_their_files() {
        let mut entries: Vec<ArtifactEntry> = run_group("builds", "41", 4100)
            .into_iter()
            .map(|file| ArtifactEntry {
                file,
                selected: true,
                versions: Vec::new(),
                version_index: 0,
                family: None,
            })
            .collect();
        for entry in entries.iter_mut() {
            let group = entry.file.group_key.clone();
            entry.versions = vec![run_file("builds", &group, "41", 4100), run_file("builds", &group, "40", 4000)];
        }
        let mut families: Vec<VersionFamily> = Vec::new();
        assign_families(&mut entries, &mut families, 0);
        let family = entries[0].family.expect("the rows share a dropdown");

        // The pick: the older run, for the whole family.
        apply_picks(&mut entries, &mut families, vec![(family, 1)]);
        assert_eq!(families[family].picked, 1);
        for entry in &entries {
            assert_eq!(entry.file.version_label, "40", "every row of the family moved");
            assert!(entry.file.overwrite, "a moved row replaces the file at its destination");
        }
        // Opening the dropdown and closing it on the version that is already
        // showing is not a move, and it does not take the word back from a row
        // a pick moved: the rows still show run 40, so they are still the rows
        // that have to be written.
        apply_picks(&mut entries, &mut families, vec![(family, 1)]);
        for entry in &entries {
            assert!(entry.file.overwrite, "a moved row keeps its word");
        }
        // Back to the newest run: a move, and the row's word is the new one's.
        apply_picks(&mut entries, &mut families, vec![(family, 0)]);
        for entry in &entries {
            assert_eq!(entry.file.version_label, "41");
            assert!(entry.file.overwrite, "the row that moved to 41 writes 41's file");
        }
    }

    /// **A pick throws out the half written pieces of the file it takes
    /// over.** Asset names carry no tag, so a download of v2 that was stopped
    /// left its pieces at the very path v1's file belongs at, and a transfer
    /// resuming from them would put v2's bytes at the front of v1's file. Naming
    /// v1 is the word that v1's bytes belong there, so the pieces go with the
    /// pick.
    #[test]
    fn a_pick_throws_out_the_pieces_of_the_version_it_replaces() {
        let dir = std::env::temp_dir().join(format!("saishin-pick-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let destination = dir.join("dmdext.zip").to_string_lossy().to_string();
        std::fs::write(format!("{destination}.part"), "v2's first bytes").unwrap();
        for chunk in 0..crate::downloader::PARALLEL_CHUNKS {
            std::fs::write(format!("{destination}.part.{chunk}"), "a quarter of v2").unwrap();
        }

        let mut older = release_file("builds", "dmdext", "v1", 1000);
        older.destination = destination.clone();
        let mut current = release_file("builds", "dmdext", "v2", 2000);
        current.destination = destination.clone();
        let mut entries: Vec<ArtifactEntry> = vec![ArtifactEntry {
            file: current.clone(),
            selected: true,
            versions: vec![current, older.clone()],
            version_index: 0,
            family: None,
        }];
        let mut families: Vec<VersionFamily> = Vec::new();
        assign_families(&mut entries, &mut families, 0);

        // The release menu's pick: the row goes from v2 to v1.
        set_row_to_version(&mut entries, &mut families, 0, &older);
        assert_eq!(entries[0].file.version_label, "v1");
        for suffix in (0..=crate::downloader::PARALLEL_CHUNKS).map(|i| format!("{destination}.part.{i}")) {
            assert!(!std::path::Path::new(&suffix).exists(), "{suffix} outlived the pick");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// **A dropdown pick clears the same pieces.** The dropdown moves rows
    /// through its own code, so the rule has to hold there too, over the whole
    /// family at once.
    #[test]
    fn a_dropdown_pick_clears_the_pieces_of_every_row_it_moves() {
        let dir = std::env::temp_dir().join(format!("saishin-family-pick-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut entries: Vec<ArtifactEntry> = Vec::new();
        let mut paths: Vec<String> = Vec::new();
        for group in ["dmdext", "dmdserver"] {
            let destination = dir.join(format!("{group}.zip")).to_string_lossy().to_string();
            std::fs::write(format!("{destination}.part"), "the newer run's bytes").unwrap();
            paths.push(destination.clone());
            let newest = run_file("builds", group, "41", 4100);
            let mut oldest = run_file("builds", group, "40", 4000);
            oldest.destination = destination.clone();
            entries.push(ArtifactEntry {
                file: PendingFile { destination, ..newest.clone() },
                selected: true,
                versions: vec![newest, oldest],
                version_index: 0,
                family: None,
            });
        }
        let mut families: Vec<VersionFamily> = Vec::new();
        assign_families(&mut entries, &mut families, 0);
        let family = entries[0].family.expect("both rows offer the same runs");

        apply_picks(&mut entries, &mut families, vec![(family, 1)]);

        for path in &paths {
            assert!(
                !std::path::Path::new(&format!("{path}.part")).exists(),
                "{path}.part outlived the pick"
            );
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// **Rows a pick adds clear the pieces of their own path.** An asset the
    /// check never offered is on disk at its destination, and the only way a
    /// piece sits at that path is a transfer that stopped before the end. The
    /// pick wants the release's bytes there, so the old piece goes, in the added
    /// rows as in the switched ones.
    #[test]
    fn rows_a_pick_adds_clear_the_pieces_of_their_paths() {
        let dir = std::env::temp_dir().join(format!("saishin-added-pick-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut newest = release_file("builds", "dmdext", "v2", 2000);
        newest.destination = dir.join("dmdext.zip").to_string_lossy().to_string();
        let mut added = release_file("builds", "dmdserver", "v2", 2000);
        added.destination = dir.join("dmdserver.zip").to_string_lossy().to_string();
        let added_path = added.destination.clone();
        std::fs::write(format!("{added_path}.part"), "bytes of a stopped transfer").unwrap();
        std::fs::write(format!("{added_path}.part.0"), "a quarter").unwrap();

        // The source has a row for one asset; the release carries a second the
        // check never offered, because that file was on disk.
        let mut entries: Vec<ArtifactEntry> = vec![ArtifactEntry {
            file: newest.clone(),
            selected: true,
            versions: vec![newest],
            version_index: 0,
            family: None,
        }];
        let mut families: Vec<VersionFamily> = Vec::new();
        assign_families(&mut entries, &mut families, 0);
        let mut offered: HashMap<(String, String), Vec<PendingFile>> = HashMap::new();
        offered.insert(("builds".to_string(), "dmdext".to_string()), vec![release_file("builds", "dmdext", "v2", 2000)]);
        offered.insert(("builds".to_string(), "dmdserver".to_string()), vec![added.clone()]);
        let menus = releases_of_sources(&[menu_source("builds", SourceKind::Actions)], &offered);

        let (switched, added_rows, rows) =
            pick_release(&mut entries, &mut families, &menus, &offered, "builds", "v2");

        assert_eq!((switched, added_rows, rows), (1, 1, 2), "one row switched, one added");
        // The added row is on screen, checked, and told to write its file.
        let row = entries
            .iter()
            .find(|entry| entry.file.group_key == "dmdserver")
            .expect("the release's second asset became a row");
        assert!(row.selected, "a picked row is a row to download");
        assert!(row.file.overwrite, "the picked row replaces what is at its path");
        assert_eq!(row.versions.len(), 1, "the new row's dropdown names its versions");
        assert!(
            !std::path::Path::new(&format!("{added_path}.part")).exists(),
            "the piece of the stopped transfer is gone"
        );
        assert!(
            !std::path::Path::new(&format!("{added_path}.part.0")).exists(),
            "so are the chunks"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// **Rows added by a pick join the dropdowns on screen without renumbering
    /// them.** A run's artifacts that never became rows arrive as new rows, and
    /// they offer the same runs as the rows beside them, so they read as one
    /// dropdown - the families already built have to keep their indices.
    #[test]
    fn rows_a_pick_adds_join_the_families_already_on_screen() {
        // A release source's row, so a family index is already taken.
        let mut entries: Vec<ArtifactEntry> = vec![ArtifactEntry {
            file: run_file("app", "app", "1.2", 1200),
            selected: true,
            versions: vec![run_file("app", "app", "1.2", 1200)],
            version_index: 0,
            family: None,
        }];
        let mut families: Vec<VersionFamily> = Vec::new();
        assign_families(&mut entries, &mut families, 0);
        let existing = entries[0].family.expect("the row has a dropdown");

        // The pick adds the run's second artifact, which offers the same runs.
        entries.push(ArtifactEntry {
            file: run_file("builds", "dmdserver", "41", 4100),
            selected: true,
            versions: run_group("builds", "41", 4100)
                .into_iter()
                .filter(|file| file.group_key == "dmdserver")
                .collect(),
            version_index: 0,
            family: None,
        });
        entries.push(ArtifactEntry {
            file: run_file("builds", "dmdext", "41", 4100),
            selected: true,
            versions: run_group("builds", "41", 4100)
                .into_iter()
                .filter(|file| file.group_key == "dmdext")
                .collect(),
            version_index: 0,
            family: None,
        });
        assign_families(&mut entries, &mut families, 1);
        assert_eq!(entries[0].family, Some(existing), "the row on screen keeps its dropdown");
        assert_eq!(families.len(), 2, "the release keeps its dropdown, the run's artifacts take one between them");
        // The added rows share one dropdown: the same source, the same labels.
        assert_eq!(entries[1].family, entries[2].family);
        assert_eq!(families[entries[1].family.expect("family")].rows.len(), 2);
        // A source's rows never join another source's dropdown.
        assert_ne!(entries[0].family, entries[1].family);
    }

    #[test]
    fn adding_a_source_needs_the_fields_its_type_requires() {
        let model = empty_model();
        let mut form = SourceForm::new();
        assert!(form.apply(&model, None).unwrap_err().contains("owner and repo"));
        form.owner = "o".to_string();
        form.repo = "r".to_string();
        let source = form.apply(&model, None).expect("a github with owner and repo applies");
        assert_eq!(source.name, "o-r");
        assert_eq!(source.get("type"), Some("github"));
        // Defaults are written by silence: no key, not a key set to the default.
        assert_eq!(source.get("tag"), None);
        assert_eq!(source.get("private"), None);

        form.kind = SourceKind::Url;
        form.urls = "not a url".to_string();
        assert!(form.apply(&model, None).unwrap_err().contains("not a web address"));
        form.urls = "https://example.invalid/a.zip".to_string();
        let url_source = form.apply(&model, None).expect("a url applies");
        assert_eq!(url_source.get("urls"), Some("https://example.invalid/a.zip"));
        assert_eq!(url_source.name, "a");
    }

    #[test]
    fn counts_are_checked_before_the_file_is_written() {
        let model = empty_model();
        let mut form = SourceForm::new();
        form.kind = SourceKind::Url;
        form.urls = "https://example.invalid/a.zip".to_string();
        form.keep = "-1".to_string();
        assert!(form.apply(&model, None).unwrap_err().contains("'keep'"));
        form.keep = String::new();
        form.releases = "many".to_string();
        assert!(form.apply(&model, None).unwrap_err().contains("'releases'"));
    }

    #[test]
    fn an_edit_can_rename_and_renames_must_be_free() {
        let model = ConfigModel {
            path: String::new(),
            header: String::new(),
            sources: vec![
                EditableSource {
                    name: "demo".to_string(),
                    pairs: vec![
                        ("type".to_string(), "url".to_string()),
                        ("urls".to_string(), "https://example.invalid/a.zip".to_string()),
                        // A directory target's trailing slash is the whole
                        // meaning of the rule, so the form must not trim it.
                        (
                            "extract_as".to_string(),
                            "*.exe -> app.exe, *.vpt -> D:/VPinball/Tables/".to_string(),
                        ),
                    ],
                },
                EditableSource {
                    name: "taken".to_string(),
                    pairs: vec![
                        ("type".to_string(), "url".to_string()),
                        ("urls".to_string(), "https://example.invalid/b.zip".to_string()),
                    ],
                },
            ],
        };
        let mut form = SourceForm::from_source(model.find("demo").expect("section"));
        assert_eq!(form.urls, "https://example.invalid/a.zip");
        // The key the form has no field for rides through untouched.
        let kept = form.apply(&model, Some("demo")).expect("staying named is fine");
        assert_eq!(kept.name, "demo");
        assert_eq!(
            kept.get("extract_as"),
            Some("*.exe -> app.exe, *.vpt -> D:/VPinball/Tables/")
        );
        form.name = "taken".to_string();
        assert!(form.apply(&model, Some("demo")).unwrap_err().contains("already exists"));
        form.name = "fresh".to_string();
        assert_eq!(form.apply(&model, Some("demo")).expect("rename").name, "fresh");
    }

    #[test]
    fn the_form_reflects_what_a_section_says() {
        let source = EditableSource {
            name: "builds".to_string(),
            pairs: vec![
                ("type".to_string(), "actions".to_string()),
                ("owner".to_string(), "o".to_string()),
                ("repo".to_string(), "r".to_string()),
                ("workflow".to_string(), "CI".to_string()),
                ("runs".to_string(), "10".to_string()),
                ("branch".to_string(), "main".to_string()),
                ("only_successful_builds".to_string(), "false".to_string()),
                ("filters".to_string(), "*win* , *linux*".to_string()),
            ],
        };
        let form = SourceForm::from_source(&source);
        assert_eq!(form.kind, SourceKind::Actions);
        assert_eq!(form.branch, "main");
        assert!(!form.success_only, "the file says red builds are wanted");
        // The default count shows as empty, and writing it back keeps the
        // section saying the defaults by silence.
        assert_eq!(form.runs, "");
        assert_eq!(form.filters, "*win*, *linux*");
        let model = ConfigModel { path: String::new(), header: String::new(), sources: vec![source] };
        let out = form.apply(&model, Some("builds")).expect("applies");
        assert_eq!(out.get("runs"), None);
        assert_eq!(out.get("workflow"), Some("CI"));
        assert_eq!(out.get("branch"), Some("main"));
        assert_eq!(out.get("only_successful_builds"), Some("false"));
    }

    #[test]
    fn green_only_and_every_branch_say_themselves_by_silence() {
        let mut form = SourceForm::new();
        form.owner = "o".to_string();
        form.repo = "r".to_string();
        form.kind = SourceKind::Actions;
        assert!(form.success_only, "the new source starts on the safe setting");
        let model = empty_model();
        let out = form.apply(&model, None).expect("applies");
        // Defaults stay unwritten; branch empty means every branch, also unwritten.
        assert_eq!(out.get("only_successful_builds"), None);
        assert_eq!(out.get("branch"), None);
        form.success_only = false;
        form.branch = "develop".to_string();
        let out = form.apply(&model, None).expect("applies again");
        assert_eq!(out.get("only_successful_builds"), Some("false"));
        assert_eq!(out.get("branch"), Some("develop"));
    }

    /// A run that stopped offers to start again where it stopped, and only such a
    /// run: a finished run has nothing left to do, a run still going has its
    /// Cancel, and a window that never started a download has no files to
    /// continue.
    #[test]
    fn only_a_stopped_run_with_files_can_resume() {
        assert!(can_resume(Phase::Cancelled, &[0, 1]));
        // A transfer that broke leaves pieces too, and they are the same resume.
        assert!(can_resume(Phase::Failed, &[0]));
        assert!(!can_resume(Phase::Done, &[0, 1]));
        assert!(!can_resume(Phase::Downloading, &[0]));
        assert!(!can_resume(Phase::Selecting, &[0]));
        // Nothing picked, nothing to continue.
        assert!(!can_resume(Phase::Cancelled, &[]));
        assert!(!can_resume(Phase::Loading, &[]));
    }

    /// **Delete** removes the files a transfer continues from, so it takes the
    /// offer along with them: the window is back at the rows, their boxes as
    /// the last run left them, with nothing left to continue. Both halves of
    /// the gate close on that - the phase is no longer a stopped run's, and the
    /// pick those rows started is gone.
    #[test]
    fn deleting_the_pieces_ends_the_offer() {
        // The state **Delete** leaves: the rows, and no pick.
        assert!(!can_resume(Phase::Selecting, &[]));
        // The stopped run it came from, with the pick taken away: the same
        // answer, whatever the phase says.
        assert!(!can_resume(Phase::Cancelled, &[]));
        // The case the two clears above exist to break: a stopped run that
        // still has its rows and its pieces keeps the offer.
        assert!(can_resume(Phase::Cancelled, &[0, 3]));
    }

    /// The strip's one line is the newest that can be read whole in the width the
    /// strip has, so a run's long path lines do not leave the strip showing half a
    /// path - and the same line a narrow window passes over is readable in a wide
    /// one, because the count comes from the window's width.
    #[test]
    fn the_strips_line_is_the_newest_that_fits() {
        let line = |text: &str| log::Line {
            level: Level::Info,
            text: text.to_string(),
        };
        let short = line("archive: 658 extracted, 0 skipped");
        let long = line(&format!("C:\\vpin\\{}", "a-long-folder-name\\".repeat(9)));
        let room = strip_chars(940.0);
        assert!(long.text.chars().count() > room);
        assert!(short.text.chars().count() <= room);

        // The newest that fits, not the newest that is there.
        let lines = vec![short.clone(), long.clone(), short.clone()];
        assert_eq!(strip_line(&lines, room).unwrap().text, short.text);

        // The same two lines in a window twice as wide: the long one is the
        // newest, it fits, and it is what the strip shows. This is the reason the
        // count comes from the width and is not a constant.
        let two = vec![short.clone(), long.clone()];
        assert_eq!(strip_line(&two, room).unwrap().text, short.text);
        let wide = strip_chars(1880.0);
        assert!(long.text.chars().count() <= wide);
        assert_eq!(strip_line(&two, wide).unwrap().text, long.text);

        // A run whose every line is long still gets its newest line, cut to what
        // the strip has room for, with the whole of it on hover: showing nothing
        // is the worse choice.
        assert_eq!(strip_line(std::slice::from_ref(&long), 10).unwrap().text, long.text);
        assert!(strip_line(&[], 10).is_none());
    }

    /// A row's name keeps its ends: the head is what a source's files share and
    /// the tail is the version and the ending, and the middle is what a row that
    /// has to stay one line tall has no room for.
    #[test]
    fn a_rows_name_keeps_its_ends() {
        assert_eq!(short_name("vpinball_10.2.zip"), "vpinball_10.2.zip");
        let name = "VisualPinball_x64_10.2_GitHub_b1b8574f9c2c4b0a9d.zip";
        let shown = short_name(name);
        assert!(shown.starts_with("VisualPinball_x64_"));
        assert!(shown.ends_with("9d.zip"));
        assert!(shown.contains('\u{2026}'));
        assert!(shown.chars().count() < name.chars().count());
    }

    #[test]
    fn a_rows_mark_is_the_whole_of_its_telling() {
        // The row carries no word for its state, so the marks have to read apart
        // on their own: an amber square for an archive, a green check for a file
        // that is finished, and neither is the other's color.
        assert_ne!(UNZIP_MARK, DONE_MARK);
        let (r, g, b, _) = UNZIP_MARK.to_tuple();
        assert!(r > 200 && g > 120 && b < 100, "the unzip mark has to read amber, not {r},{g},{b}");
        let (r, g, b, _) = DONE_MARK.to_tuple();
        assert!(g > r && g > b, "the done mark has to read green, not {r},{g},{b}");
        // The mark of a row a cancel left mid-flight is grey on purpose: no hue
        // to read as busy, and no motion to read as a run that is still up.
        let (r, g, b, _) = STOPPED_MARK.to_tuple();
        assert_eq!(r, g);
        assert_eq!(g, b);
        assert_ne!(STOPPED_MARK, DONE_MARK);
        assert_ne!(STOPPED_MARK, UNZIP_MARK);
    }

    /// `build.rs` picks the embedded logo's size from the PNG, and this file
    /// draws a logo of a size it assumes. The two have to agree.
    #[test]
    fn the_embedded_logo_is_the_size_the_build_script_wrote() {
        let built: usize = env!("SAISHIN_LOGO_SIZE").parse().expect("build.rs reports the logo size");
        assert_eq!(built, LOGO_SIZE);
        assert_eq!(LOGO_RGBA.len(), LOGO_SIZE * LOGO_SIZE * 4);
    }

    /// The logo is drawn over the header, so it needs an alpha channel with
    /// both empty and filled pixels in it.
    #[test]
    fn the_embedded_logo_keeps_its_transparency() {
        let mut alpha = LOGO_RGBA.iter().skip(3).step_by(4);
        assert!(alpha.clone().any(|&a| a == 0), "the logo has no transparent pixels");
        assert!(alpha.any(|&a| a == 255), "the logo has no opaque pixels");
    }

    /// The header row, the text size and the width of the window are all set
    /// for a two-glyph word.
    #[test]
    fn the_header_word_is_the_apps_name() {
        assert_eq!(HEADER_WORD.chars().count(), 2);
    }

    // -----------------------------------------------------------------
    // The window drawn with no display: what a hand on a mouse answers.
    // -----------------------------------------------------------------

    /// One actions source with a repository, as the ini would spell it.
    fn repo_source(name: &str) -> SourceConfig {
        let mut source = menu_source(name, SourceKind::Actions);
        source.owner = "acme".to_string();
        source.repo = "widgets".to_string();
        source
    }

    /// The whole window, drawn with no display: two rows from `builds`, one of
    /// its workflow runs and one of its releases, nothing new from `quiet`, and
    /// releases both sources can offer. The quiet source is a `github` one, as
    /// most of a real file's quiet sources are: its releases are the reason it
    /// is quiet, its newest release is already on disk.
    fn menu_window() -> Window {
        let entries = vec![
            run_file("builds", "dmdext", "42", 5000),
            release_file("builds", "dmdserver", "v2", 2000),
        ];
        let mut offered: HashMap<(String, String), Vec<PendingFile>> = HashMap::new();
        offered.insert(
            ("builds".to_string(), "dmdext".to_string()),
            vec![
                run_file("builds", "dmdext", "42", 5000),
                release_file("builds", "dmdext", "v2", 2000),
            ],
        );
        offered.insert(
            ("quiet".to_string(), "dmdext.zip".to_string()),
            vec![
                release_file("quiet", "dmdext.zip", "v9", 3000),
                release_file("quiet", "dmdext.zip", "v2", 2000),
            ],
        );
        let mut plain = menu_source("plain", SourceKind::Url);
        plain.urls = vec!["https://example.invalid/plain.zip".to_string()];
        // The quiet source is a `type = github` one: that kind is the source
        // that goes quiet, because its newest release is what the check found
        // already on disk.
        let mut quiet = menu_source("quiet", SourceKind::GitHub);
        quiet.owner = "acme".to_string();
        quiet.repo = "widgets".to_string();
        let job = Arc::new(GuiJob {
            sources: vec![
                repo_source("builds"),
                quiet,
                plain,
            ],
            config: menu_config(),
            token: None,
            options: Options::default(),
        });
        let model = ConfigModel {
            path: String::new(),
            header: String::new(),
            sources: vec![
                EditableSource { name: "builds".to_string(), pairs: Vec::new() },
                EditableSource { name: "quiet".to_string(), pairs: Vec::new() },
                EditableSource { name: "plain".to_string(), pairs: Vec::new() },
            ],
        };
        Window::new(SelectionApp::new(
            entries,
            offered,
            job,
            Arc::new(GuiResult { updated: Mutex::new(Vec::new()) }),
            Arc::new(AtomicBool::new(false)),
            Arc::new(Mutex::new(GuiProgress {
                phase: Phase::Selecting,
                done: 0,
                total: 0,
                message: String::new(),
                heading: String::new(),
                rows: Vec::new(),
                partials: Vec::new(),
                answer: String::new(),
            })),
            Arc::new(Mutex::new(LoadState::Working)),
            model,
            false,
            false,
        ))
    }

    /// **A right-click on a source that reported nothing new answers with its
    /// releases.** The list under the table is where such a source stands, and
    /// the line there says "right-click for releases", so the click has to
    /// answer where those words are: a source whose row of text is thirty points
    /// of name, with the rest of the line dead, fails every user who obeys the
    /// words. A `type = github` source is the common case, because a github
    /// source goes quiet the moment its newest release lands on disk.
    #[test]
    fn a_right_click_on_a_quiet_source_lists_its_releases() {
        let mut window = menu_window();
        window.idle();
        window.idle();
        let line = window
            .marks()
            .into_iter()
            .find(|mark| mark.name.starts_with("quiet"))
            .expect("the quiet source stands under the table");
        assert!(
            line.rect.width() > 200.0,
            "the name and the words beside it are one target, not the name alone: {line:?}"
        );
        // A right-click on the words, where a reader's pointer is: the middle of
        // the line, well past the name alone.
        let words = egui::pos2(line.rect.min.x + 200.0, line.rect.center().y);
        assert!(words.x > 200.0, "the click is over the words, not the name");
        window.right_click(words);
        window.idle();
        assert!(window.has("v9") && window.has("v2"), "the repository's releases are listed");

        // Picking one brings the release's files in as rows, which is the whole
        // point: the check offered none of them, so the menu is the only way to
        // them.
        let v9 = window
            .marks()
            .into_iter()
            .find(|mark| mark.name == "v9")
            .expect("a release to pick");
        window.left_click(v9.rect.center());
        let rows: Vec<String> = window
            .app
            .entries
            .iter()
            .filter(|entry| entry.file.source_name == "quiet")
            .map(|entry| entry.file.version_label.clone())
            .collect();
        assert_eq!(rows, ["v9"], "the picked release became the source's row");
        let row = window
            .app
            .entries
            .iter()
            .find(|entry| entry.file.source_name == "quiet")
            .expect("the row");
        assert!(row.selected, "a row a pick brought in is a row to download");
        assert!(row.file.overwrite, "its bytes replace what is on disk");
    }

    /// **A row's source cell answers a right-click across the whole cell**, not
    /// only across the drawn name. The cell is a fixed width, and a source named
    /// "builds" fills a third of it, so a pointer resting in the empty space of
    /// the column - where a reader aims at a column - has to open the menu too.
    #[test]
    fn a_right_click_on_the_wide_end_of_a_source_cell_lists_its_releases() {
        let mut window = menu_window();
        window.idle();
        window.idle();
        let name = window
            .marks()
            .into_iter()
            .find(|mark| mark.name == "builds")
            .expect("the row's source cell");
        for dx in [5.0, 75.0, 145.0] {
            let far = egui::pos2(name.rect.min.x + dx, name.rect.center().y);
            assert!(
                far.x < name.rect.max.x,
                "the click stays inside the cell's own width"
            );
            let mut probe = menu_window();
            probe.idle();
            probe.idle();
            probe.right_click(far);
            probe.idle();
            assert!(
                probe.has("v2"),
                "a right-click {dx} points into the cell listed the releases: {name:?}"
            );
        }
    }

    /// **A press on a source's name opens the repository's page.** The rows'
    /// links reach one release each; the name is the handle on where all of them
    /// came from. A source naming no repository - a `type = url` section - opens
    /// nothing, and the right-click is untouched by the press.
    #[test]
    fn a_press_on_a_source_name_opens_its_repository() {
        let mut window = menu_window();
        window.idle();
        window.idle();
        let marks = window.marks();
        let cell = marks
            .iter()
            .find(|mark| mark.name == "builds")
            .expect("the row's source cell");
        window.left_click(cell.rect.center());
        assert_eq!(window.opened(), ["https://github.com/acme/widgets"]);

        // The quiet list answers a press the same way.
        let mut window = menu_window();
        window.idle();
        window.idle();
        let line = window
            .marks()
            .into_iter()
            .find(|mark| mark.name.starts_with("quiet"))
            .expect("the quiet source");
        window.left_click(line.rect.center());
        assert_eq!(window.opened(), ["https://github.com/acme/widgets"]);

        // A url source names no repository, so its name opens nothing.
        let mut window = menu_window();
        window.idle();
        window.idle();
        let plain = window
            .marks()
            .into_iter()
            .find(|mark| mark.name.starts_with("plain"))
            .expect("the url source");
        window.left_click(plain.rect.center());
        assert_eq!(window.opened(), Vec::<String>::new());
    }

    /// **A press on a row's file link opens that release's page**, and a workflow
    /// run's file opens the run's page. The link's url is built with the row, and
    /// egui asks the OS for a browser by itself; the app has to hand the request
    /// over, which is what eframe's `links` feature is for. Without it egui-winit
    /// logs that the feature is off and drops the request, so a click does
    /// nothing at all - a link that goes nowhere looks like a broken row.
    #[test]
    fn a_press_on_a_file_link_opens_the_page_of_its_release_or_run() {
        let mut window = menu_window();
        window.idle();
        window.idle();
        let link = window
            .marks()
            .into_iter()
            .find(|mark| mark.name == "dmdext.zip")
            .expect("the row's file link");
        window.left_click(link.rect.center());
        assert_eq!(window.opened(), ["https://example.invalid/builds/actions/runs/42"]);

        // A row carrying a release asset reaches that release's page.
        let mut window = menu_window();
        window.idle();
        window.idle();
        let link = window
            .marks()
            .into_iter()
            .find(|mark| mark.name == "dmdserver.zip")
            .expect("the release row's file link");
        window.left_click(link.rect.center());
        assert_eq!(
            window.opened(),
            ["https://example.invalid/builds/releases/tag/v2"]
        );
    }
}
