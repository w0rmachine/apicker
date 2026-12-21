use crate::core::{keep_best, rank, PickerItem};
use crate::mru::MruCache;
use crate::provider::Provider;
use fuzzy_matcher::skim::SkimMatcherV2;
use fuzzy_matcher::FuzzyMatcher;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, BufWriter, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{self, Child, Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rayon::prelude::*;

use crate::MRU_BOOST_FACTOR;

const CACHE_FORMAT_VERSION: u32 = 4;
const DEFAULT_CACHE_TTL_SECONDS: u64 = 60 * 60;

/// How old an index must be before a change to the root directory outdates it.
/// Programs create and rename files in a home directory all the time, and each
/// time would otherwise cost a full scan.
const ROOT_CHANGE_MIN_AGE_SECONDS: u64 = 10;

pub struct FilesProvider<'a> {
    pub ignore_dirs: &'a [String],
    /// Whether `ignore_dirs` was resolved without the default list. A rebuild
    /// in another process needs this to arrive at the same list.
    pub no_default_ignores: bool,
    pub root_dir: Option<&'a Path>,
    pub cache_ttl_seconds: Option<u64>,
    pub glob: Option<&'a str>,
    pub use_cache: bool,
    /// Include dotfiles/dot-directories in the index. Off by default because a
    /// home-directory scan would otherwise be dominated by `~/.cache`,
    /// `~/.local`, `~/.nix-profile`, ...
    pub include_hidden: bool,
    /// Return at most this many results: the best ones, in no special order.
    pub limit: usize,
}

/// What an index covers. Each distinct scope is cached in its own files, so a
/// one-off `--root` search does not throw away the main index, and concurrent
/// searches cannot mix up each other's results.
pub struct Scope<'a> {
    pub root: &'a Path,
    pub ignore_dirs: &'a [String],
    pub include_hidden: bool,
}

impl Scope<'_> {
    fn cache_file(&self, extension: &str) -> PathBuf {
        let mut hasher = DefaultHasher::new();
        self.root.hash(&mut hasher);
        normalized_ignore_dirs(self.ignore_dirs).hash(&mut hasher);
        self.include_hidden.hash(&mut hasher);
        get_cache_dir().join(format!("paths-{:016x}.{extension}", hasher.finish()))
    }
}

struct CacheEntry {
    path: String,
    is_dir: bool,
}

/// The files to search, in the form they were obtained in.
enum Index {
    /// The contents of a cache file, see [`store_cache`]. Kept in one piece:
    /// allocating every path took longer than searching them.
    Cached(String),
    Scanned(Vec<CacheEntry>),
}

impl Index {
    fn filter_map<'a, T: Send>(
        &'a self,
        f: impl Fn(&'a str, bool) -> Option<T> + Sync + Send,
    ) -> Vec<T> {
        match self {
            Self::Cached(records) => records
                .par_split_terminator('\0')
                .filter_map(|record| {
                    let (flag, path) = record.split_at_checked(1)?;
                    f(path, flag == "D")
                })
                .collect(),
            Self::Scanned(entries) => entries
                .par_iter()
                .filter_map(|entry| f(&entry.path, entry.is_dir))
                .collect(),
        }
    }
}

/// A matching file. Only the ones that make it under the limit are turned into
/// a [`PickerItem`].
struct Hit<'a> {
    path: &'a str,
    is_dir: bool,
    score: i64,
    /// Whether to show the file name instead of the whole path.
    show_name: bool,
}

#[derive(Serialize, Deserialize)]
struct CacheMetadata {
    version: u32,
    root: String,
    ignore_dirs: Vec<String>,
    include_hidden: bool,
    root_modified: Option<u64>,
    built_at: u64,
}

impl<'a> Provider for FilesProvider<'a> {
    fn fetch(&self, query: &str, mru: &MruCache, matcher: &SkimMatcherV2) -> Vec<PickerItem> {
        let default_root = default_cache_root();
        let scope = Scope {
            root: self.root_dir.unwrap_or(&default_root),
            ignore_dirs: self.ignore_dirs,
            include_hidden: self.include_hidden,
        };
        let index = if self.use_cache {
            load_cache(&scope, self.cache_ttl_seconds, self.no_default_ignores)
        } else {
            scan_entries(&scope).map(Index::Scanned)
        };
        let index = match index {
            Ok(index) => index,
            Err(e) => {
                eprintln!("Failed to list files: {}", e);
                return Vec::new();
            }
        };

        let mut hits =
            index.filter_map(|path, is_dir| self.score(path, is_dir, query, mru, matcher));
        keep_best(&mut hits, self.limit, |a, b| {
            rank((a.score, a.path), (b.score, b.path))
        });
        hits.into_iter()
            .map(|hit| PickerItem {
                text: if hit.show_name {
                    file_name(hit.path).to_string()
                } else {
                    hit.path.to_string()
                },
                path: hit.path.to_string(),
                icon: determine_icon(Path::new(hit.path), hit.is_dir),
                is_dir: hit.is_dir,
                is_submenu: false,
                target_source: None,
                score: hit.score,
            })
            .collect()
    }
}

impl FilesProvider<'_> {
    fn score<'p>(
        &self,
        path: &'p str,
        is_dir: bool,
        query: &str,
        mru: &MruCache,
        matcher: &SkimMatcherV2,
    ) -> Option<Hit<'p>> {
        // Also rules out the file name, which is part of the path.
        if !may_match(path, query) || !matches_glob_filter(Path::new(path), self.glob) {
            return None;
        }

        let boost = || (mru.get(path) as i64) * MRU_BOOST_FACTOR;
        let name = file_name(path);
        let (score, show_name) = if query.is_empty() {
            let boost = boost();
            // An empty query is a "recent files" view. With no glob there is no
            // filter to apply, so an entry with no MRU history is noise: it
            // would just be an arbitrary slice of the whole index.
            if boost == 0 && self.glob.is_none() {
                return None;
            }
            (boost, true)
        } else if let Some(s) = may_match(name, query)
            .then(|| matcher.fuzzy_match(name, query))
            .flatten()
        {
            (s + boost(), true)
        } else {
            (matcher.fuzzy_match(path, query)? - 10 + boost(), false)
        };

        Some(Hit {
            path,
            is_dir,
            score,
            show_name,
        })
    }
}

fn file_name(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, name)| name)
}

fn get_cache_dir() -> PathBuf {
    dirs::cache_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join(".cache")))
        .expect("Could not determine cache directory")
        .join("apicker")
}

/// Scan `scope`, store the result and return the number of entries.
///
/// Rebuilds of the same scope wait for each other.
pub fn rebuild_cache(scope: &Scope) -> io::Result<usize> {
    let _lock = lock_scope(scope)?;
    scan_and_store(scope)
}

/// Like [`rebuild_cache`], but does nothing if the cache is up to date by the
/// time it is this process's turn.
pub fn refresh_cache(scope: &Scope, cache_ttl_seconds: Option<u64>) -> io::Result<()> {
    let _lock = lock_scope(scope)?;
    if cache_state(scope, cache_ttl_seconds) != CacheState::Fresh {
        scan_and_store(scope)?;
    }
    Ok(())
}

fn scan_and_store(scope: &Scope) -> io::Result<usize> {
    // Taken before the scan, so a change during it triggers another rebuild.
    let metadata = CacheMetadata::new(scope);
    let entries = scan_entries(scope)?;
    store_cache(&entries, scope, &metadata)?;
    Ok(entries.len())
}

fn open_scope_lock(scope: &Scope) -> io::Result<File> {
    fs::create_dir_all(get_cache_dir())?;
    File::create(scope.cache_file("lock"))
}

/// Hold the returned file for the duration of a rebuild.
fn lock_scope(scope: &Scope) -> io::Result<File> {
    let lock = open_scope_lock(scope)?;
    lock.lock()?;
    Ok(lock)
}

/// Start [`refresh_cache`] in a process of its own.
///
/// Frontends kill a search when the next key is pressed, and wait for it to
/// exit before they show results. A rebuild inside the search would be thrown
/// away in the first case and delay the results in the second.
fn spawn_refresh(scope: &Scope, no_default_ignores: bool) -> io::Result<Child> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args(["rebuild-cache", "--if-stale", "--root"])
        .arg(scope.root);
    if no_default_ignores {
        command.arg("--no-default-ignores");
    }
    if scope.include_hidden {
        command.arg("--hidden");
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
}

fn store_cache(entries: &[CacheEntry], scope: &Scope, metadata: &CacheMetadata) -> io::Result<()> {
    let cache_dir = get_cache_dir();
    fs::create_dir_all(&cache_dir)?;
    remove_abandoned_files(&cache_dir);

    // Each record is a type flag and a path, ended by NUL, the one byte that
    // cannot occur in a path.
    replace_file(&scope.cache_file("txt"), |file| {
        for entry in entries {
            let type_flag = if entry.is_dir { 'D' } else { 'F' };
            write!(file, "{type_flag}{}\0", entry.path)?;
        }
        Ok(())
    })?;
    replace_file(&scope.cache_file("json"), |file| {
        serde_json::to_writer(file, metadata).map_err(io::Error::from)
    })
}

/// Delete partial files left by killed rebuilds, and caches nobody refreshes.
fn remove_abandoned_files(cache_dir: &Path) {
    const PARTIAL_MAX_AGE: Duration = Duration::from_secs(60 * 60);
    const CACHE_MAX_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

    let Ok(files) = fs::read_dir(cache_dir) else {
        return;
    };
    for file in files.flatten() {
        let name = file.file_name();
        let name = name.to_string_lossy();
        let max_age = if !name.starts_with("paths") {
            continue;
        } else if name.ends_with(".tmp") {
            PARTIAL_MAX_AGE
        } else if name.ends_with(".txt") || name.ends_with(".json") {
            CACHE_MAX_AGE
        } else {
            continue;
        };
        let age = file
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok());
        if age.is_some_and(|age| age > max_age) {
            let _ = fs::remove_file(file.path());
        }
    }
}

/// Load the index of `scope`, or build it if there is none.
///
/// An outdated index is returned as it is and refreshed in the background.
fn load_cache(
    scope: &Scope,
    cache_ttl_seconds: Option<u64>,
    no_default_ignores: bool,
) -> io::Result<Index> {
    fs::metadata(scope.root)?;

    let state = cache_state(scope, cache_ttl_seconds);
    if state != CacheState::Missing {
        match fs::read_to_string(scope.cache_file("txt")) {
            Ok(records) => {
                // If the lock is taken, a refresh is already running.
                let idle = || open_scope_lock(scope).is_ok_and(|lock| lock.try_lock().is_ok());
                if state == CacheState::Stale && idle() {
                    if let Err(err) = spawn_refresh(scope, no_default_ignores) {
                        eprintln!("Failed to refresh the file cache: {err}");
                    }
                }
                return Ok(Index::Cached(records));
            }
            Err(err) => {
                eprintln!("Cache read failed, rebuilding: {}", err);
                // The metadata no longer describes anything.
                let _ = fs::remove_file(scope.cache_file("json"));
            }
        }
    }

    // Even the first build survives this process being killed; the next search
    // then waits for the same build instead of starting over.
    let built = spawn_refresh(scope, no_default_ignores)
        .and_then(|mut child| child.wait())
        .is_ok_and(|status| status.success());
    if built {
        if let Ok(records) = fs::read_to_string(scope.cache_file("txt")) {
            return Ok(Index::Cached(records));
        }
    }

    // A full disk or read-only cache directory should not break the search.
    eprintln!("Failed to build the file cache, scanning directly");
    scan_entries(scope).map(Index::Scanned)
}

/// Collect the entries under the scope's root into a flat index.
///
/// `ignore_dirs` is always honored; dotfiles are skipped unless
/// `include_hidden` is set. The root itself is never filtered, so an explicit
/// hidden root such as `~/.config` is still indexed.
///
/// Unreadable directories further down are skipped, but an unreadable root is
/// an error rather than an empty index.
///
/// Directories are read in parallel, one level of the tree at a time.
fn scan_entries(scope: &Scope) -> io::Result<Vec<CacheEntry>> {
    let is_dir = fs::metadata(scope.root)?.is_dir();
    let mut entries = vec![CacheEntry {
        path: scope.root.to_string_lossy().into_owned(),
        is_dir,
    }];
    if !is_dir {
        return Ok(entries);
    }

    let root = scan_directory(scope.root, fs::read_dir(scope.root)?, scope);
    let mut level = vec![root];
    while !level.is_empty() {
        let mut directories = Vec::new();
        for mut scanned in level {
            entries.append(&mut scanned.entries);
            directories.append(&mut scanned.directories);
        }
        level = directories
            .par_iter()
            .filter_map(|dir| Some(scan_directory(dir, fs::read_dir(dir).ok()?, scope)))
            .collect();
    }
    Ok(entries)
}

struct ScannedDirectory {
    entries: Vec<CacheEntry>,
    /// The directories among `entries`, which are still to be scanned.
    directories: Vec<PathBuf>,
}

fn scan_directory(dir: &Path, contents: fs::ReadDir, scope: &Scope) -> ScannedDirectory {
    let mut scanned = ScannedDirectory {
        entries: Vec::new(),
        directories: Vec::new(),
    };
    for entry in contents.flatten() {
        // Does not follow links, so there are no cycles.
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let file_name = entry.file_name();
        let file_name = file_name.to_string_lossy();
        if !scope.include_hidden && file_name.starts_with('.') {
            continue;
        }

        let path = dir.join(entry.file_name());
        // Links count too, since they usually stand in for a directory.
        // Regular files that share a name (a `build` script) are kept.
        if !file_type.is_file()
            && scope
                .ignore_dirs
                .iter()
                .any(|ignore| is_ignored_by(ignore, &file_name, &path))
        {
            continue;
        }

        scanned.entries.push(CacheEntry {
            path: path.to_string_lossy().into_owned(),
            is_dir: file_type.is_dir(),
        });
        if file_type.is_dir() {
            scanned.directories.push(path);
        }
    }
    scanned
}

/// An ignore entry is a directory name, or an absolute path for one place.
fn is_ignored_by(ignore: &str, file_name: &str, path: &Path) -> bool {
    if ignore.starts_with('/') {
        path == Path::new(ignore)
    } else {
        ignore == file_name
    }
}

fn default_cache_root() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"))
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum CacheState {
    Fresh,
    /// Describes the right scope, but may be out of date.
    Stale,
    /// Absent, unreadable or from another version.
    Missing,
}

fn cache_state(scope: &Scope, cache_ttl_seconds: Option<u64>) -> CacheState {
    let Ok(metadata) = read_cache_metadata(scope) else {
        return CacheState::Missing;
    };

    if metadata.version != CACHE_FORMAT_VERSION
        || metadata.root != scope.root.to_string_lossy()
        || metadata.ignore_dirs != normalized_ignore_dirs(scope.ignore_dirs)
        || metadata.include_hidden != scope.include_hidden
    {
        return CacheState::Missing;
    }

    let age = now_seconds().saturating_sub(metadata.built_at);
    let ttl = cache_ttl_seconds.unwrap_or(DEFAULT_CACHE_TTL_SECONDS);
    let expired = ttl > 0 && age >= ttl;
    let root_changed = metadata.root_modified != modified_seconds(scope.root)
        && age >= ROOT_CHANGE_MIN_AGE_SECONDS;

    if expired || root_changed {
        CacheState::Stale
    } else {
        CacheState::Fresh
    }
}

fn read_cache_metadata(scope: &Scope) -> io::Result<CacheMetadata> {
    let content = fs::read_to_string(scope.cache_file("json"))?;
    serde_json::from_str(&content).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

impl CacheMetadata {
    fn new(scope: &Scope) -> Self {
        Self {
            version: CACHE_FORMAT_VERSION,
            root: scope.root.to_string_lossy().into_owned(),
            ignore_dirs: normalized_ignore_dirs(scope.ignore_dirs),
            include_hidden: scope.include_hidden,
            root_modified: modified_seconds(scope.root),
            built_at: now_seconds(),
        }
    }
}

/// Write a file under a temporary name and move it into place when complete.
fn replace_file(
    path: &Path,
    write: impl FnOnce(&mut BufWriter<File>) -> io::Result<()>,
) -> io::Result<()> {
    let temporary = temporary_path_for(path);
    let result = File::create(&temporary)
        .map(BufWriter::new)
        .and_then(|mut file| {
            write(&mut file)?;
            file.flush()
        })
        .and_then(|()| fs::rename(&temporary, path));
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn temporary_path_for(path: &Path) -> PathBuf {
    let mut temporary_path = path.to_path_buf();
    let extension = path.extension().and_then(|e| e.to_str()).unwrap_or("tmp");
    temporary_path.set_extension(format!(
        "{}.{}.{}.tmp",
        extension,
        process::id(),
        now_nanos()
    ));
    temporary_path
}

fn normalized_ignore_dirs(ignore_dirs: &[String]) -> Vec<String> {
    let mut dirs = ignore_dirs.to_vec();
    dirs.sort_unstable();
    dirs.dedup();
    dirs
}

fn modified_seconds(path: &Path) -> Option<u64> {
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(system_time_seconds)
}

fn now_seconds() -> u64 {
    system_time_seconds(SystemTime::now()).unwrap_or(0)
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0)
}

fn system_time_seconds(time: SystemTime) -> Option<u64> {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_secs())
}

/// Cheaply rule out texts that `query` cannot fuzzy-match, because its
/// characters do not all occur in order. The matcher does the same check, but
/// copies the text first, and most paths fail it.
fn may_match(text: &str, query: &str) -> bool {
    if !query.is_ascii() {
        return true;
    }
    let mut text = text.bytes();
    query
        .bytes()
        .all(|q| text.any(|t| t.eq_ignore_ascii_case(&q)))
}

fn matches_glob_filter(path: &Path, pattern: Option<&str>) -> bool {
    let Some(pattern) = pattern else {
        return true;
    };

    if pattern.contains('/') {
        let path = path.to_string_lossy();
        wildcard_match(pattern, &path)
    } else {
        path.file_name()
            .map(|name| wildcard_match(pattern, &name.to_string_lossy()))
            .unwrap_or(false)
    }
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    if text.is_ascii() {
        wildcard_match_units(pattern.as_bytes(), text.as_bytes(), b'?', b'*')
    } else {
        // `?` stands for a character, not for one of its bytes.
        let pattern: Vec<char> = pattern.chars().collect();
        let text: Vec<char> = text.chars().collect();
        wildcard_match_units(&pattern, &text, '?', '*')
    }
}

fn wildcard_match_units<T: PartialEq + Copy>(pattern: &[T], text: &[T], any: T, star: T) -> bool {
    let (mut pattern_index, mut text_index) = (0, 0);
    let mut star_index = None;
    let mut star_text_index = 0;

    while text_index < text.len() {
        // The star goes first, or a `*` in the text would use it up.
        if pattern_index < pattern.len() && pattern[pattern_index] == star {
            star_index = Some(pattern_index);
            pattern_index += 1;
            star_text_index = text_index;
        } else if pattern_index < pattern.len()
            && (pattern[pattern_index] == any || pattern[pattern_index] == text[text_index])
        {
            pattern_index += 1;
            text_index += 1;
        } else if let Some(index) = star_index {
            pattern_index = index + 1;
            star_text_index += 1;
            text_index = star_text_index;
        } else {
            return false;
        }
    }

    while pattern_index < pattern.len() && pattern[pattern_index] == star {
        pattern_index += 1;
    }

    pattern_index == pattern.len()
}

fn determine_icon(path: &Path, is_dir: bool) -> String {
    if is_dir {
        "folder".to_string()
    } else if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        match ext.to_lowercase().as_str() {
            "rs" | "go" | "py" | "js" | "ts" | "cpp" | "c" | "h" | "sh" | "nix" => {
                "code-context".to_string()
            }
            "png" | "jpg" | "jpeg" | "gif" | "svg" => "image-x-generic".to_string(),
            "mp4" | "mkv" | "avi" => "video-x-generic".to_string(),
            "mp3" | "flac" | "wav" => "audio-x-generic".to_string(),
            "pdf" | "epub" => "document-properties".to_string(),
            "zip" | "tar" | "gz" | "xz" => "package-x-generic".to_string(),
            _ => "text-x-generic".to_string(),
        }
    } else {
        "text-x-generic".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static FIXTURE_COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn fixture_dir() -> PathBuf {
        let n = FIXTURE_COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("apicker-files-test-{}-{}", std::process::id(), n));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create fixture dir");
        dir
    }

    fn scan(root: &Path, ignore_dirs: &[String], include_hidden: bool) -> Vec<CacheEntry> {
        scan_entries(&Scope {
            root,
            ignore_dirs,
            include_hidden,
        })
        .unwrap()
    }

    fn file_names(entries: &[CacheEntry]) -> Vec<String> {
        let mut names: Vec<String> = entries
            .iter()
            .filter_map(|entry| entry.path.rsplit_once('/').map(|(_, f)| f.to_string()))
            .collect();
        names.sort();
        names
    }

    #[test]
    fn hidden_entries_are_opt_in() {
        let dir = fixture_dir();
        fs::write(dir.join("visible.txt"), "").expect("write visible");
        fs::write(dir.join(".hidden.txt"), "").expect("write dotfile");
        fs::create_dir_all(dir.join(".hidden_dir")).expect("create dir");

        let default_names = file_names(&scan(&dir, &[], false));
        assert!(default_names.contains(&"visible.txt".to_string()));
        assert!(!default_names.contains(&".hidden.txt".to_string()));
        assert!(!default_names.contains(&".hidden_dir".to_string()));

        let hidden_names = file_names(&scan(&dir, &[], true));
        assert!(hidden_names.contains(&"visible.txt".to_string()));
        assert!(hidden_names.contains(&".hidden.txt".to_string()));
        assert!(hidden_names.contains(&".hidden_dir".to_string()));
    }

    #[test]
    fn explicit_hidden_root_is_scanned() {
        let dir = fixture_dir();
        let root = dir.join(".config");
        fs::create_dir_all(root.join("app")).expect("create root");
        fs::write(root.join("app/conf.ini"), "").expect("write file");
        fs::write(root.join(".secret"), "").expect("write dotfile");

        let names = file_names(&scan(&root, &[], false));
        assert!(names.contains(&"conf.ini".to_string()), "{names:?}");
        assert!(!names.contains(&".secret".to_string()), "{names:?}");
    }

    #[test]
    fn links_are_listed_but_not_followed() {
        let dir = fixture_dir();
        fs::create_dir_all(dir.join("a/b")).expect("create dir");
        std::os::unix::fs::symlink(&dir, dir.join("a/b/loop")).expect("create link");
        assert_eq!(scan(&dir, &[], false).len(), 4);

        // A root that is a link is followed, though.
        let link = dir.join("a/b/loop");
        assert!(scan(&link, &[], false).len() > 1);
    }

    #[test]
    fn ignore_dirs_still_apply_to_hidden_scans() {
        let dir = fixture_dir();
        fs::create_dir_all(dir.join(".cache")).expect("create dir");
        fs::write(dir.join(".cache").join("junk"), "").expect("write");

        let names = file_names(&scan(&dir, &[".cache".to_string()], true));
        assert!(
            !names.iter().any(|name| name == ".cache"),
            "ignore_dirs must win even with include_hidden: {:?}",
            names
        );
    }

    #[test]
    fn ignore_dirs_do_not_hide_regular_files() {
        let dir = fixture_dir();
        fs::create_dir_all(dir.join("sub/build")).expect("create dir");
        fs::write(dir.join("build"), "").expect("write");

        let entries = scan(&dir, &["build".to_string()], false);
        assert_eq!(
            file_names(&entries)
                .iter()
                .filter(|n| *n == "build")
                .count(),
            1
        );
    }

    #[test]
    fn absolute_ignores_match_one_directory() {
        let dir = fixture_dir();
        fs::create_dir_all(dir.join("dev")).expect("create dir");
        fs::create_dir_all(dir.join("home/dev")).expect("create dir");

        let ignore = dir.join("dev").to_string_lossy().into_owned();
        let paths: Vec<String> = scan(&dir, &[ignore], false)
            .into_iter()
            .map(|entry| entry.path)
            .collect();
        assert_eq!(paths.len(), 3, "{paths:?}");
        assert!(paths.iter().any(|path| path.ends_with("home/dev")));
    }

    #[test]
    fn empty_query_returns_only_recent_files() {
        let dir = fixture_dir();
        fs::write(dir.join("a.txt"), "").expect("write a.txt");
        fs::write(dir.join("b.txt"), "").expect("write b.txt");

        let no_ignores: Vec<String> = Vec::new();
        let mut mru = MruCache::default();
        let matcher = SkimMatcherV2::default();

        let recent_only = FilesProvider {
            ignore_dirs: &no_ignores,
            no_default_ignores: false,
            root_dir: Some(&dir),
            cache_ttl_seconds: None,
            glob: None,
            use_cache: false,
            include_hidden: false,
            limit: 10,
        };
        assert!(recent_only.fetch("", &mru, &matcher).is_empty());

        mru.increment(&dir.join("a.txt").to_string_lossy());
        let items = recent_only.fetch("", &mru, &matcher);
        assert_eq!(items.len(), 1);
        assert!(items[0].path.ends_with("a.txt"));

        // A glob is an explicit file request: every match is listed even with
        // an empty query and no MRU history.
        let globbed = FilesProvider {
            glob: Some("*.txt"),
            ..recent_only
        };
        let mut names: Vec<String> = globbed
            .fetch("", &mru, &matcher)
            .iter()
            .map(|item| item.path.clone())
            .collect();
        names.sort();
        assert_eq!(
            names.len(),
            2,
            "glob must list all matches, got {:?}",
            names
        );
        assert!(names[0].ends_with("a.txt"));
        assert!(names[1].ends_with("b.txt"));
    }

    #[test]
    fn may_match_never_rejects_a_match() {
        let matcher = SkimMatcherV2::default().ignore_case();
        let texts = ["/home/Übung/Main.rs", "/a/b c.TXT", "", "ab"];
        for text in texts {
            for query in ["", "main", "MRS", "ü", "bung", "b t", "ba", "abc"] {
                if matcher.fuzzy_match(text, query).is_some() {
                    assert!(may_match(text, query), "{text:?} {query:?}");
                }
            }
        }
        assert!(!may_match("ab", "ba"));
    }

    #[test]
    fn wildcard_supports_star_and_question_mark() {
        assert!(wildcard_match("*.backup", "database.backup"));
        assert!(wildcard_match("file-?.backup", "file-1.backup"));
        assert!(!wildcard_match("file-?.backup", "file-12.backup"));
        assert!(!wildcard_match("*.backup", "database.backup.old"));
        assert!(wildcard_match("caf?.txt", "café.txt"));
        assert!(!wildcard_match("caf??.txt", "café.txt"));
        assert!(wildcard_match("*.txt", "*a.txt"));
    }

    #[test]
    fn glob_without_slash_matches_file_name() {
        assert!(matches_glob_filter(
            Path::new("/tmp/project/database.backup"),
            Some("*.backup")
        ));
        assert!(!matches_glob_filter(
            Path::new("/tmp/project/database.txt"),
            Some("*.backup")
        ));
    }

    #[test]
    fn glob_with_slash_matches_full_path() {
        assert!(matches_glob_filter(
            Path::new("/tmp/project/database.backup"),
            Some("/tmp/*/*.backup")
        ));
        assert!(!matches_glob_filter(
            Path::new("/var/project/database.backup"),
            Some("/tmp/*/*.backup")
        ));
    }

    #[test]
    fn fast_filename_extraction() {
        assert_eq!(file_name("/tmp/project/database.backup"), "database.backup");
        assert_eq!(file_name("database.backup"), "database.backup");
        assert_eq!(file_name("/"), "");
        assert_eq!(file_name("/home/user/.git"), ".git");
    }
}
