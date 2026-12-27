use regex::Regex;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

fn cache() -> &'static Mutex<HashMap<String, Regex>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Regex>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn case_insensitive() -> bool {
    cfg!(windows) || cfg!(target_os = "macos")
}

fn translate(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len() + 2);
    out.push('^');
    let bytes: Vec<char> = pattern.chars().collect();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            '*' => {
                if i + 1 < bytes.len() && bytes[i + 1] == '*' {
                    out.push_str(".*");
                    i += 1;
                } else {
                    out.push_str("[^/]*");
                }
            }
            '?' => out.push_str("[^/]"),
            c => {
                out.push_str(&regex::escape(&c.to_string()));
            }
        }
        i += 1;
    }
    out.push('$');
    if case_insensitive() {
        format!("(?i){out}")
    } else {
        out
    }
}

pub fn compile(pattern: &str) -> Regex {
    {
        let guard = cache().lock().expect("glob cache lock");
        if let Some(existing) = guard.get(pattern) {
            return existing.clone();
        }
    }
    let compiled = Regex::new(&translate(pattern)).expect("valid glob regex");
    cache()
        .lock()
        .expect("glob cache lock")
        .insert(pattern.to_string(), compiled.clone());
    compiled
}

/// Full-path match first, then — when the pattern contains no `/` or `\` —
/// a second try against the file name alone, so `*.vpt` catches tables
/// nested at any depth.
pub fn matches(value: &str, pattern: &str) -> bool {    if compile(pattern).is_match(value) {
        return true;
    }
    if pattern.contains('/') || pattern.contains('\\') {
        return false;
    }
    match value.rfind('/') {
        Some(separator) => compile(pattern).is_match(&value[separator + 1..]),
        None => false,
    }
}

/// The filter list as `matches_any` reads it, with a `*` added to every
/// pattern.
///
/// A workflow artifact is named by whoever uploads it and handed out as a zip
/// named after it, so the name and the file it becomes differ by an extension:
/// artifact `dmdext` becomes `dmdext.zip`. A filter written for one of the two
/// should reach the other, and one `*` at the end of the pattern is what
/// bridges the gap: `*.zip` takes `dmdext.zip` (the zip the filter names) and
/// `dmdext` takes `dmdext.zip` (the file the artifact becomes).
///
/// The original pattern is kept in the list beside the widened one: `!`-globs
/// widen the same way, and a pattern that already ends in `*` gains nothing
/// from it.
fn widen(patterns: &[String]) -> Vec<String> {
    let mut wide: Vec<String> = Vec::with_capacity(patterns.len() * 2);
    for pattern in patterns {
        wide.push(pattern.clone());
        match pattern.strip_prefix('!') {
            Some(negated) => wide.push(format!("!{negated}*")),
            None => wide.push(format!("{pattern}*")),
        }
    }
    wide
}

/// The filter list of a source, matched against an actions artifact and the
/// file it becomes. The pattern list is widened, and the match is tried
/// against the artifact name and against that name with `.zip` added, so a
/// filter reaches the name on either side of the extension GitHub's artifact
/// zip gains: `*.zip` takes the artifact `dmdext` (it arrives as
/// `dmdext.zip`), and `dmdext.zip` takes the artifact `dmdext` as well.
///
/// Used by the right-click menu's source of versions, where a source whose
/// `filters` speak of `.zip` files has to offer the artifacts whose names are
/// written without it.
pub fn matches_artifact(artifact_name: &str, patterns: &[String]) -> bool {
    if patterns.is_empty() {
        return true;
    }
    let wide = widen(patterns);
    if matches_any(artifact_name, &wide) {
        return true;
    }
    if artifact_name.to_lowercase().ends_with(".zip") {
        // Already the file's name; the two names are the same one.
        return false;
    }
    matches_any(&format!("{artifact_name}.zip"), &wide)
}

/// The filter list of a source, matched against a **release asset's** name. The
/// pattern list is widened, so a filter written without an extension reaches the
/// asset that carries one: `dmdext` takes `dmdext.zip`, and `!dmdext` refuses it.
/// The asset's own name is not touched the way an artifact's is, because a
/// release asset is published under the name it has: a `notes.txt` asset of a
/// source filtering `*.zip` stays out.
pub fn matches_asset(asset_name: &str, patterns: &[String]) -> bool {
    if patterns.is_empty() {
        return true;
    }
    matches_any(asset_name, &widen(patterns))
}

/// `!`-prefixed patterns exclude, any positive match includes, and an
/// all-negative (or empty) list matches everything.
pub fn matches_any(value: &str, patterns: &[String]) -> bool {
    let mut matched = false;
    let mut has_positive = false;
    for pattern in patterns {
        if let Some(negated) = pattern.strip_prefix('!') {
            if matches(value, negated) {
                return false;
            }
        } else {
            has_positive = true;
            if matches(value, pattern) {
                matched = true;
            }
        }
    }
    if has_positive {
        matched
    } else {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn patterns(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn star_does_not_cross_directories_but_star_star_does() {
        assert!(matches("tables/a.vpt", "*.vpt"));
        assert!(matches("a.vpt", "*.vpt"));
        assert!(matches("tables/a.vpt", "tables/*.vpt"));
        assert!(!matches("tables/sub/a.vpt", "tables/*.vpt"));
        assert!(matches("tables/sub/a.vpt", "tables/**"));
        assert!(matches("a.vpt", "**.vpt"));
    }

    #[test]
    fn pattern_without_slash_falls_back_to_file_name() {
        // A pattern without `/` also matches the bare file name, which is
        // what makes `*.vpt` catch nested tables.
        assert!(matches("sub/dir/table.vpt", "*.vpt"));
        assert!(!matches("sub/dir/table.vpt", "sub/*.vpt"));
        assert!(matches("sub/dir/table.vpt", "sub/**"));
    }

    #[test]
    fn question_mark_matches_single_non_separator() {
        assert!(matches("ab", "?b"));
        assert!(!matches("/b", "?b"));
        assert!(!matches("abc", "?b"));
    }

    #[test]
    fn exclusions_win_over_positive_matches() {
        let filters = patterns(&["VPinballX*.zip", "!*-dev-*"]);
        assert!(matches_any("VPinballX-windows-x64-Release.zip", &filters));
        assert!(!matches_any("VPinballX-dev-third-party-msvc.zip", &filters));
        assert!(!matches_any("readme.txt", &filters));
    }

    #[test]
    fn empty_and_all_negative_lists_match_everything() {
        assert!(matches_any("anything.bin", &[]));
        assert!(matches_any("anything.bin", &patterns(&["!*.tmp"])));
        assert!(!matches_any("a.tmp", &patterns(&["!*.tmp"])));
    }

    /// The `*` a source's filters gain for actions artifacts has to reach both
    /// sides of the extension GitHub's artifact zip adds, and it has to keep
    /// the exclusions as sharp as the includes.
    #[test]
    fn artifact_filters_reach_the_name_with_and_without_zip() {
        // A filter naming the zip reaches the artifact named without it.
        assert!(matches_artifact("dmdext", &patterns(&["*.zip"])));
        // The artifact's own name reaches the file it becomes.
        assert!(matches_artifact("dmdext", &patterns(&["dmdext"])));
        // And a filter naming the file reaches an artifact already named for it.
        assert!(matches_artifact("dmdext.zip", &patterns(&["dmdext"])));
        // A name the widened patterns do not touch is not taken.
        assert!(!matches_artifact("linux-build", &patterns(&["dmdext"])));
        // A `*` filter widens to itself and takes everything.
        assert!(matches_artifact("anything", &patterns(&["*"])));
    }

    #[test]
    fn artifact_filters_widen_their_exclusions() {
        // The exclusion has to widen too, or `*-dev*` would let a dev zip
        // through on the strength of the widened include.
        assert!(!matches_artifact("dmdext-dev-123", &patterns(&["dmdext*", "!*-dev*"])));
        assert!(matches_artifact("dmdext-64", &patterns(&["dmdext*", "!*-dev*"])));
        // An all-negative list still matches everything it is not told to drop.
        assert!(matches_artifact("dmdext", &patterns(&["!*.tmp"])));
        assert!(!matches_artifact("dmdext.tmp", &patterns(&["!*.tmp"])));
        // No filters at all is no filter.
        assert!(matches_artifact("dmdext", &[]));
    }

    /// A release asset is published under the name it has, so its filter list is
    /// widened (a `dmdext` reaches `dmdext.zip`) but the asset's name is not read
    /// as one about to gain an extension: an asset of its own stays its own.
    #[test]
    fn asset_filters_widen_their_names_and_exclusions() {
        assert!(matches_asset("dmdext.zip", &patterns(&["dmdext"])));
        assert!(matches_asset("dmdext", &patterns(&["dmdext"])));
        assert!(!matches_asset("dmdext-x86.zip", &patterns(&["dmdext", "!*-x86"])));
        // A `*.zip` filter is not widened into a file that has no zip in it.
        assert!(!matches_asset("notes.txt", &patterns(&["*.zip"])));
        assert!(matches_asset("notes.txt", &patterns(&["!*.tmp"])));
        assert!(matches_asset("notes.txt", &[]));
    }

    #[test]
    fn case_follows_platform_filesystem_conventions() {
        // Case-insensitive on Windows/macOS, case-sensitive on Linux.
        assert_eq!(matches("TABLE.VPT", "*.vpt"), case_insensitive());
    }
}
