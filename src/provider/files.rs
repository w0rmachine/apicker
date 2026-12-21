use crate::core::PickerItem;
use crate::mru::MruCache;
use crate::provider::Provider;
use fuzzy_matcher::skim::SkimMatcherV2;
use fuzzy_matcher::FuzzyMatcher;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process;
use std::time::{SystemTime, UNIX_EPOCH};
use walkdir::WalkDir;

use rayon::prelude::*;

use crate::MRU_BOOST_FACTOR;

const CACHE_FORMAT_VERSION: u32 = 3;
const DEFAULT_CACHE_TTL_SECONDS: u64 = 60 * 60;

pub struct FilesProvider<'a> {
    pub ignore_dirs: &'a [String],
    pub root_dir: Option<&'a Path>,
    pub cache_ttl_seconds: Option<u64>,
    pub glob: Option<&'a str>,
    pub use_cache: bool,
    /// Include dotfiles/dot-directories in the index. Off by default because a
    /// home-directory scan would otherwise be dominated by `~/.cache`,
    /// `~/.local`, `~/.nix-profile`, ...
    pub include_hidden: bool,
}

#[derive(Clone)]
struct CacheEntry {
    path: String,
    is_dir: bool,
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
        match load_entries(
            self.root_dir,
            self.ignore_dirs,
            self.include_hidden,
            self.cache_ttl_seconds,
            self.use_cache,
        ) {
            Ok(entries) => {
                let is_empty_query = query.is_empty();

                entries
                    .into_par_iter()
                    .filter_map(|entry| {
                        let path = Path::new(&entry.path);
                        if !matches_glob_filter(path, self.glob) {
                            return None;
                        }

                        let file_name = entry
                            .path
                            .rsplit_once('/')
                            .map(|(_, f)| f)
                            .unwrap_or(&entry.path);

                        let count = mru.get(&entry.path);
                        let boost = (count as i64) * MRU_BOOST_FACTOR;

                        let (score, match_target) = if is_empty_query {
                            // An empty query is a "recent files" view. With no
                            // glob there is no filter to apply, so an entry with
                            // no MRU history is noise: it would just be an
                            // arbitrary slice of the whole index.
                            if boost == 0 && self.glob.is_none() {
                                return None;
                            }
                            (boost, file_name.to_string())
                        } else if let Some(s) = matcher.fuzzy_match(file_name, query) {
                            (s + boost, file_name.to_string())
                        } else {
                            let s = matcher.fuzzy_match(&entry.path, query)?;
                            (s - 10 + boost, entry.path.clone())
                        };

                        let icon = determine_icon(path, entry.is_dir);
                        Some(PickerItem {
                            text: match_target,
                            path: entry.path,
                            icon,
                            is_dir: entry.is_dir,
                            is_submenu: false,
                            target_source: None,
                            score,
                        })
                    })
                    .collect()
            }
            Err(e) => {
                eprintln!("Failed to list files: {}", e);
                Vec::new()
            }
        }
    }
}

fn get_cache_dir() -> PathBuf {
    dirs::cache_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join(".cache")))
        .expect("Could not determine cache directory")
        .join("apicker")
}

pub fn get_cache_file() -> PathBuf {
    get_cache_dir().join("paths.txt")
}

fn get_cache_meta_file() -> PathBuf {
    get_cache_dir().join("paths.json")
}

/// Scan `root_dir`, store the result and return the number of entries.
pub fn rebuild_cache(
    root_dir: &Path,
    ignore_dirs: &[String],
    include_hidden: bool,
) -> io::Result<usize> {
    let entries = scan_entries(root_dir, ignore_dirs, include_hidden)?;
    store_cache(&entries, root_dir, ignore_dirs, include_hidden)?;
    Ok(entries.len())
}

fn store_cache(
    entries: &[CacheEntry],
    root_dir: &Path,
    ignore_dirs: &[String],
    include_hidden: bool,
) -> io::Result<()> {
    let cache_dir = get_cache_dir();
    fs::create_dir_all(&cache_dir)?;
    let cache_file_path = get_cache_file();
    let cache_file_tmp = temporary_path_for(&cache_file_path);
    let mut file = BufWriter::new(File::create(&cache_file_tmp)?);

    for entry in entries {
        let type_flag = if entry.is_dir { 'D' } else { 'F' };
        writeln!(file, "{}\t{}", entry.path, type_flag)?;
    }
    file.flush()?;
    fs::rename(cache_file_tmp, cache_file_path)?;

    write_cache_metadata(root_dir, ignore_dirs, include_hidden)
}

fn load_entries(
    root_dir: Option<&Path>,
    ignore_dirs: &[String],
    include_hidden: bool,
    cache_ttl_seconds: Option<u64>,
    use_cache: bool,
) -> io::Result<Vec<CacheEntry>> {
    let root_dir = root_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(default_cache_root);

    if !use_cache {
        return scan_entries(&root_dir, ignore_dirs, include_hidden);
    }

    load_cache(&root_dir, ignore_dirs, include_hidden, cache_ttl_seconds)
}

fn load_cache(
    root_dir: &Path,
    ignore_dirs: &[String],
    include_hidden: bool,
    cache_ttl_seconds: Option<u64>,
) -> io::Result<Vec<CacheEntry>> {
    if !should_rebuild_cache(root_dir, ignore_dirs, include_hidden, cache_ttl_seconds) {
        match load_cache_from_file(&get_cache_file()) {
            Ok(entries) => return Ok(entries),
            Err(err) => eprintln!("Cache read failed, rebuilding: {}", err),
        }
    }

    let entries = scan_entries(root_dir, ignore_dirs, include_hidden)?;
    // A full disk or read-only cache directory should not break the search.
    if let Err(err) = store_cache(&entries, root_dir, ignore_dirs, include_hidden) {
        eprintln!("Failed to save the file cache: {err}");
    }
    Ok(entries)
}

/// Collect the entries under `root_dir` into a flat index.
///
/// `ignore_dirs` is always honored; dotfiles are skipped unless
/// `include_hidden` is set. The root itself is never filtered, so an explicit
/// hidden root such as `~/.config` is still indexed.
///
/// Unreadable directories further down are skipped, but an unreadable root is
/// an error rather than an empty index.
fn scan_entries(
    root_dir: &Path,
    ignore_dirs: &[String],
    include_hidden: bool,
) -> io::Result<Vec<CacheEntry>> {
    if fs::metadata(root_dir)?.is_dir() {
        fs::read_dir(root_dir)?;
    }

    Ok(WalkDir::new(root_dir)
        .into_iter()
        .filter_entry(|e| {
            // The root itself is always scanned, so an explicit hidden root works.
            if e.depth() == 0 {
                return true;
            }
            let file_name = e.file_name().to_string_lossy();
            if !include_hidden && file_name.starts_with('.') {
                return false;
            }
            // Links count too, since they usually stand in for a directory.
            // Regular files that share a name (a `build` script) are kept.
            e.file_type().is_file()
                || !ignore_dirs
                    .iter()
                    .any(|ignore| is_ignored_by(ignore, &file_name, e.path()))
        })
        .filter_map(|entry| entry.ok())
        .map(|entry| CacheEntry {
            path: entry.path().to_string_lossy().into_owned(),
            is_dir: entry.file_type().is_dir(),
        })
        .collect())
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

fn load_cache_from_file(path: &Path) -> io::Result<Vec<CacheEntry>> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let mut entries = Vec::new();
    for line in reader.lines().map_while(Result::ok) {
        if let Some((path_str, flag)) = line.rsplit_once('\t') {
            entries.push(CacheEntry {
                path: path_str.to_string(),
                is_dir: flag == "D",
            });
        } else {
            // Backwards compatibility: old cache format without type flag
            entries.push(CacheEntry {
                path: line,
                is_dir: false,
            });
        }
    }
    Ok(entries)
}

fn should_rebuild_cache(
    root_dir: &Path,
    ignore_dirs: &[String],
    include_hidden: bool,
    cache_ttl_seconds: Option<u64>,
) -> bool {
    if !get_cache_file().exists() {
        return true;
    }

    let metadata = match read_cache_metadata() {
        Ok(metadata) => metadata,
        Err(_) => return true,
    };

    if metadata.version != CACHE_FORMAT_VERSION {
        return true;
    }

    if metadata.root != root_dir.to_string_lossy() {
        return true;
    }

    if metadata.ignore_dirs != normalized_ignore_dirs(ignore_dirs) {
        return true;
    }

    if metadata.include_hidden != include_hidden {
        return true;
    }

    if metadata.root_modified != modified_seconds(root_dir) {
        return true;
    }

    let ttl = cache_ttl_seconds.unwrap_or(DEFAULT_CACHE_TTL_SECONDS);
    ttl > 0 && now_seconds().saturating_sub(metadata.built_at) >= ttl
}

fn read_cache_metadata() -> io::Result<CacheMetadata> {
    let content = fs::read_to_string(get_cache_meta_file())?;
    serde_json::from_str(&content).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn write_cache_metadata(
    root_dir: &Path,
    ignore_dirs: &[String],
    include_hidden: bool,
) -> io::Result<()> {
    let metadata = CacheMetadata {
        version: CACHE_FORMAT_VERSION,
        root: root_dir.to_string_lossy().into_owned(),
        ignore_dirs: normalized_ignore_dirs(ignore_dirs),
        include_hidden,
        root_modified: modified_seconds(root_dir),
        built_at: now_seconds(),
    };

    let metadata_path = get_cache_meta_file();
    let metadata_tmp = temporary_path_for(&metadata_path);
    let content = serde_json::to_string(&metadata)?;
    fs::write(&metadata_tmp, content)?;
    fs::rename(metadata_tmp, metadata_path)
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

        let default_names = file_names(&scan_entries(&dir, &[], false).unwrap());
        assert!(default_names.contains(&"visible.txt".to_string()));
        assert!(!default_names.contains(&".hidden.txt".to_string()));
        assert!(!default_names.contains(&".hidden_dir".to_string()));

        let hidden_names = file_names(&scan_entries(&dir, &[], true).unwrap());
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

        let names = file_names(&scan_entries(&root, &[], false).unwrap());
        assert!(names.contains(&"conf.ini".to_string()), "{names:?}");
        assert!(!names.contains(&".secret".to_string()), "{names:?}");
    }

    #[test]
    fn ignore_dirs_still_apply_to_hidden_scans() {
        let dir = fixture_dir();
        fs::create_dir_all(dir.join(".cache")).expect("create dir");
        fs::write(dir.join(".cache").join("junk"), "").expect("write");

        let names = file_names(&scan_entries(&dir, &[".cache".to_string()], true).unwrap());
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

        let entries = scan_entries(&dir, &["build".to_string()], false).unwrap();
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
        let paths: Vec<String> = scan_entries(&dir, &[ignore], false)
            .unwrap()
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
            root_dir: Some(&dir),
            cache_ttl_seconds: None,
            glob: None,
            use_cache: false,
            include_hidden: false,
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
        fn extract_filename(path: &str) -> &str {
            path.rsplit_once('/').map(|(_, f)| f).unwrap_or(path)
        }

        assert_eq!(
            extract_filename("/tmp/project/database.backup"),
            "database.backup"
        );
        assert_eq!(extract_filename("database.backup"), "database.backup");
        assert_eq!(extract_filename("/"), "");
        assert_eq!(extract_filename("/home/user/.git"), ".git");
    }
}
