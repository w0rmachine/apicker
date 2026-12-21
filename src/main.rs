mod core;
mod mru;
mod provider;

use crate::core::PickerItem;
use crate::mru::MruCache;
use crate::provider::{
    desktop::{self, DesktopProvider},
    desktop_spec,
    files::{rebuild_cache, refresh_cache, FilesProvider, Scope},
    Provider,
};

use clap::{Parser, Subcommand};
use fuzzy_matcher::skim::SkimMatcherV2;
use fuzzy_matcher::FuzzyMatcher;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

/// MRU boost multiplier — each recent-use count adds this much to the score.
pub const MRU_BOOST_FACTOR: i64 = 50;

/// Base score for source submenu entries so they rank above regular results.
const SOURCE_BASE_SCORE: i64 = 1000;

/// Bonus range for shorter source names (shorter = higher priority).
const SOURCE_NAME_LENGTH_BASE: i64 = 10;

/// How long a custom source script may run before the picker gives up on it.
const SOURCE_SCRIPT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Parser, Debug)]
#[command(name = "apicker")]
#[command(version)]
#[command(about = "A fast, scriptable file picker backend in Rust", long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Search files/entries using cache and filter
    Search {
        /// The search query
        #[arg(short, long, default_value = "")]
        query: String,

        /// Filter by specific custom source (e.g. ssh, bitwarden)
        #[arg(short, long)]
        source: Option<String>,

        /// Root directory for file searches
        #[arg(short, long)]
        root: Option<PathBuf>,

        /// Glob pattern for file searches (e.g. '*.backup')
        #[arg(short = 'g', long)]
        glob: Option<String>,

        /// Scan the filesystem directly instead of using the cached file index
        #[arg(long)]
        no_cache: bool,

        /// Do not use the default ignore list (.git, node_modules, etc.)
        #[arg(long)]
        no_default_ignores: bool,

        /// Include dotfiles and dot-directories in file searches
        #[arg(long)]
        hidden: bool,

        /// Maximum number of results to return
        #[arg(short, long, default_value_t = 50)]
        limit: usize,
    },
    /// Execute action for selected item
    Execute {
        /// The source name (omit for default file open)
        #[arg(short, long)]
        source: Option<String>,

        /// The selected item value
        #[arg(short, long)]
        item: String,
    },
    /// Force rebuild the cache
    RebuildCache {
        /// Root directory to scan (default is user's home directory)
        #[arg(short, long)]
        root: Option<PathBuf>,

        /// Do not use the default ignore list (.git, node_modules, etc.)
        #[arg(long)]
        no_default_ignores: bool,

        /// Index dotfiles and dot-directories as well
        #[arg(long)]
        hidden: bool,

        /// Do nothing if the cache is up to date
        #[arg(long)]
        if_stale: bool,
    },
    /// List available custom source configurations
    ListScripts,
}

impl Default for Commands {
    fn default() -> Self {
        Self::Search {
            query: String::new(),
            source: None,
            root: None,
            glob: None,
            no_cache: false,
            no_default_ignores: false,
            hidden: false,
            limit: 50,
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Serialize, Deserialize, Debug, Clone)]
struct Config {
    #[serde(default)]
    sources: Vec<SourceConfig>,
    #[serde(default)]
    ignore_dirs: Vec<String>,
    #[serde(default = "default_true")]
    use_default_ignores: bool,
    #[serde(default)]
    root_dir: Option<PathBuf>,
    #[serde(default)]
    cache_ttl_seconds: Option<u64>,
    /// Whether file searches include dotfiles/dot-directories by default.
    /// `--hidden` on the command line turns it on for a single invocation.
    #[serde(default)]
    include_hidden: bool,

    /// Escape-hatch list of desktop launchers to hide, matched against the
    /// desktop-file ID (e.g. `foo.desktop`) or file basename, case-insensitively.
    ///
    /// Visibility is normally decided by the XDG Desktop Entry specification
    /// (`Type`, `Hidden`, `NoDisplay`, `TryExec`, `OnlyShowIn`/`NotShowIn`);
    /// this list only exists for the rare launcher that is mislabeled upstream.
    #[serde(default)]
    desktop_exclude: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            sources: Vec::new(),
            ignore_dirs: Vec::new(),
            use_default_ignores: true,
            root_dir: None,
            cache_ttl_seconds: None,
            include_hidden: false,
            desktop_exclude: Vec::new(),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
struct SourceConfig {
    name: String,
    icon: String,
    description: Option<String>,
    script: String,
    action: String,
}

fn load_config() -> Config {
    let config_dir = dirs::config_dir()
        .expect("Could not determine config directory")
        .join("apicker");

    let config_path = config_dir.join("config.toml");
    if !config_path.exists() {
        return Config::default();
    }

    match fs::read_to_string(&config_path) {
        Ok(content) => match toml::from_str(&content) {
            Ok(config) => config,
            Err(e) => {
                eprintln!("Error parsing config.toml: {}", e);
                Config::default()
            }
        },
        Err(e) => {
            eprintln!("Error reading config.toml: {}", e);
            Config::default()
        }
    }
}

/// Run a custom source script and return its non-empty stdout lines.
///
/// Bounded by `timeout`: a hung script must not block the whole search, because
/// the QML frontend spawns one `apicker search` per keystroke.
///
/// The script runs in its own process group so that a timeout kills everything
/// it started, not just the `sh` that a pipeline runs under.
fn run_source_script(script: &str, timeout: Duration) -> std::io::Result<Vec<String>> {
    let start = Instant::now();

    let mut child = std::process::Command::new("sh")
        .arg("-c")
        .arg(script)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;

    // Drain stdout on a helper thread: a chatty script would otherwise block
    // once the pipe buffer fills while the main thread polls for exit.
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let (sender, receiver) = std::sync::mpsc::channel();
    let _reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = stdout.read_to_end(&mut bytes).map(|_| bytes);
        let _ = sender.send(result);
    });

    // Wait for end of output first: it wakes up at once, where polling for the
    // exit status would add its interval to every search.
    let Ok(stdout_bytes) = receiver.recv_timeout(timeout) else {
        kill_process_group(&mut child);
        return Err(timed_out(timeout));
    };
    let stdout_bytes = stdout_bytes?;

    // The exit normally follows immediately, so start with a short interval.
    let mut interval = Duration::from_micros(100);
    let status = loop {
        match child.try_wait()? {
            Some(status) => break status,
            None if start.elapsed() >= timeout => {
                kill_process_group(&mut child);
                return Err(timed_out(timeout));
            }
            None => std::thread::sleep(interval),
        }
        interval = (interval * 2).min(Duration::from_millis(20));
    };

    if !status.success() {
        return Err(std::io::Error::other(format!(
            "Script failed with exit code: {:?}",
            status.code()
        )));
    }

    let stdout_str = String::from_utf8_lossy(&stdout_bytes);
    let items = stdout_str
        .lines()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect();

    Ok(items)
}

fn timed_out(timeout: Duration) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        format!("Script timed out after {timeout:?}"),
    )
}

/// Kill a child that was spawned with `process_group(0)`, and its descendants.
fn kill_process_group(child: &mut std::process::Child) {
    // SAFETY: kill(2) takes no pointers. The child has not been waited for, so
    // its PID, which is also the group ID, cannot have been reused.
    unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
    let _ = child.wait();
}

/// Rewrite `{item}` into a positional shell argument, keeping its quote context.
///
/// The item is passed to `sh -c` as `$1`, so it is never parsed by the shell:
/// an unquoted `{item}` becomes `"$1"`, one inside double quotes becomes `$1`,
/// and a whole `'{item}'` becomes `'"$1"'`. Template authors get exactly the
/// text that was picked, with no escaping to get wrong.
fn action_script(template: &str) -> String {
    let mut out = String::with_capacity(template.len() + 8);
    let mut quote = None;
    let mut i = 0;

    while i < template.len() {
        if template[i..].starts_with("{item}") {
            match quote {
                Some('\'') => out.push_str("'\"$1\"'"),
                Some(_) => out.push_str("$1"),
                None => out.push_str("\"$1\""),
            }
            i += "{item}".len();
            continue;
        }

        let c = template[i..]
            .chars()
            .next()
            .expect("index is a char boundary");

        // Copy comments verbatim: an apostrophe in one opens no quote.
        if c == '#' && quote.is_none() && out.chars().next_back().is_none_or(char::is_whitespace) {
            let end = template[i..].find('\n').map_or(template.len(), |n| i + n);
            out.push_str(&template[i..end]);
            i = end;
            continue;
        }

        out.push(c);
        let mut advance = c.len_utf8();

        if c == '\\' && quote != Some('\'') {
            if let Some(next) = template[i + advance..].chars().next() {
                out.push(next);
                advance += next.len_utf8();
            }
        } else if c == '\'' || c == '"' {
            if quote == Some(c) {
                quote = None;
            } else if quote.is_none() {
                quote = Some(c);
            }
        }

        i += advance;
    }

    out
}

/// Launch a desktop entry by desktop-file path.
///
/// The `.desktop` file is re-parsed and its `Exec` key expanded into an argv
/// vector according to the Desktop Entry specification. The argv is spawned
/// directly — never through `sh -c` — so `Exec` values cannot inject shell
/// commands and field codes are handled per spec rather than by string hacks.
fn launch_desktop_entry(desktop_path: &str) -> Result<(), String> {
    // ponytail: re-reads the entry at launch time; cache if launch latency ever matters.
    let path = Path::new(desktop_path);
    let entry = desktop::load_entry(path)
        .map_err(|e| format!("Failed to read desktop entry '{desktop_path}': {e}"))?;
    let mut argv = desktop_spec::exec_to_argv(
        entry.exec.as_deref().unwrap_or_default(),
        &entry,
        Some(path),
    )
    .ok_or_else(|| format!("Desktop entry '{desktop_path}' has no runnable Exec command."))?;
    if entry.terminal {
        let mut in_terminal = desktop_spec::terminal_command()
            .ok_or_else(|| format!("'{}' needs a terminal emulator; set $TERMINAL.", entry.name))?;
        in_terminal.append(&mut argv);
        argv = in_terminal;
    }

    let (program, args) = argv.split_first().expect("argv is non-empty");
    let mut command = std::process::Command::new(program);
    command.args(args);
    // A stale directory should not keep the application from starting.
    if let Some(dir) = entry.working_dir.filter(|dir| Path::new(dir).is_dir()) {
        command.current_dir(dir);
    }
    spawn_detached(&mut command)
        .map(drop)
        .map_err(|e| format!("Failed to launch '{program}': {e}"))
}

/// Run the action for a picked item: launch it, run its source's action, or
/// open it with `xdg-open`.
fn execute_item(config: &Config, source: Option<&str>, item: &str) -> Result<(), String> {
    match source {
        Some("desktop") => launch_desktop_entry(item),
        Some(name) => {
            let source = config
                .sources
                .iter()
                .find(|s| s.name == name)
                .ok_or_else(|| format!("Source '{name}' not found in config."))?;
            // "apicker" becomes $0 so the child opens $1, the item.
            let mut command = std::process::Command::new("sh");
            command
                .arg("-c")
                .arg(action_script(&source.action))
                .arg("apicker")
                .arg(item);
            spawn_detached(&mut command)
                .map(drop)
                .map_err(|e| format!("Failed to spawn action process: {e}"))
        }
        None => {
            let mut command = std::process::Command::new("xdg-open");
            command.arg(item);
            spawn_detached(&mut command)
                .map(drop)
                .map_err(|e| format!("Failed to run xdg-open for '{item}': {e}"))
        }
    }
}

/// Start a launcher without inheriting apicker's stdout/stderr.
///
/// apicker exits immediately, but a chatty child would otherwise keep the
/// caller's pipe open and block once its buffer fills. stdin is inherited so
/// actions that prompt (e.g. `sudo`) still work from a terminal.
fn spawn_detached(command: &mut std::process::Command) -> std::io::Result<std::process::Child> {
    command.stdout(Stdio::null()).stderr(Stdio::null()).spawn()
}

const DEFAULT_IGNORES: &[&str] = &[
    "node_modules",
    "target",
    ".git",
    "build",
    "dist",
    ".cache",
    // Absolute, so that `~/dev` or a project's `tmp` is still indexed.
    "/proc",
    "/sys",
    "/dev",
    "/run",
    "/tmp",
];

/// Merge configured ignore dirs with the built-in list, keeping order and
/// dropping duplicates. Used by both `search` and `rebuild-cache` so the two
/// always agree on what the cache contains.
fn resolve_ignores(config: &Config, no_default_ignores: bool) -> Vec<String> {
    let mut ignores = config.ignore_dirs.clone();
    if config.use_default_ignores && !no_default_ignores {
        for &dir in DEFAULT_IGNORES {
            if !ignores.iter().any(|d| d == dir) {
                ignores.push(dir.to_string());
            }
        }
    }
    ignores
}

/// Resolve a `--root` against the current directory, so that results can be
/// opened from anywhere and the cache knows which directory it describes.
fn absolute_root(root: PathBuf) -> PathBuf {
    // Collecting the components drops a trailing slash.
    std::path::absolute(&root).map_or(root, |path| path.components().collect())
}

/// Print `value` as one line of JSON.
///
/// `println!` panics when the reader has gone away, which is routine for a
/// frontend that cancels a search on the next keystroke.
fn print_json<T: Serialize + ?Sized>(value: &T) {
    let result = serde_json::to_string(value)
        .map_err(std::io::Error::from)
        .and_then(|json| writeln!(std::io::stdout().lock(), "{json}"));
    match result {
        Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => {
            eprintln!("Error writing results: {e}");
            std::process::exit(1);
        }
        _ => {}
    }
}

fn main() {
    let cli = Cli::parse();
    let config = load_config();

    let command = cli.command.unwrap_or_default();

    match command {
        Commands::Search {
            query,
            source,
            root,
            glob,
            no_cache,
            no_default_ignores,
            hidden,
            limit,
        } => {
            let matcher = SkimMatcherV2::default().ignore_case();
            let mut results: Vec<PickerItem> = Vec::new();
            let mut keep_source_order = false;
            let mru = MruCache::load();
            let file_options_requested = root.is_some() || glob.is_some() || no_cache;
            let include_hidden = hidden || config.include_hidden;
            let root = root.map(absolute_root);

            let final_ignores = resolve_ignores(&config, no_default_ignores);

            if let Some(source_name) = source {
                if source_name == "desktop" {
                    let desktop_provider = DesktopProvider {
                        exclude: &config.desktop_exclude,
                        desktops: Vec::new(),
                    };
                    results.extend(desktop_provider.fetch(&query, &mru, &matcher));
                } else if source_name == "files" {
                    let files_provider = FilesProvider {
                        ignore_dirs: &final_ignores,
                        no_default_ignores,
                        root_dir: root.as_deref().or(config.root_dir.as_deref()),
                        cache_ttl_seconds: config.cache_ttl_seconds,
                        glob: glob.as_deref(),
                        use_cache: !no_cache,
                        include_hidden,
                    };
                    results.extend(files_provider.fetch(&query, &mru, &matcher));
                } else if let Some(src_config) =
                    config.sources.iter().find(|s| s.name == source_name)
                {
                    keep_source_order = true;
                    match run_source_script(&src_config.script, SOURCE_SCRIPT_TIMEOUT) {
                        Ok(items) => {
                            for item in items {
                                let count = mru.get(&item);
                                let boost = (count as i64) * MRU_BOOST_FACTOR;
                                let score = if let Some(s) = matcher.fuzzy_match(&item, &query) {
                                    s + boost
                                } else if query.is_empty() {
                                    boost
                                } else {
                                    continue;
                                };

                                results.push(PickerItem {
                                    text: item.clone(),
                                    path: item,
                                    icon: src_config.icon.clone(),
                                    is_dir: false,
                                    is_submenu: false,
                                    target_source: None,
                                    score,
                                });
                            }
                        }
                        Err(e) => {
                            eprintln!("Error running source script for '{}': {}", source_name, e);
                        }
                    }
                } else {
                    eprintln!("Source '{}' not found in configuration.", source_name);
                }
            } else {
                let sources_only = query.starts_with(':');
                let search_query = query.strip_prefix(':').unwrap_or(&query);
                let show_sources = query.is_empty() || sources_only;

                if show_sources && !file_options_requested {
                    for src in &config.sources {
                        let matches = search_query.is_empty()
                            || matcher.fuzzy_match(&src.name, search_query).is_some();
                        if matches {
                            let display_desc =
                                src.description.as_deref().unwrap_or("Custom Script Source");
                            let count = mru.get(&src.name);
                            let boost = (count as i64) * MRU_BOOST_FACTOR;
                            results.push(PickerItem {
                                text: format!("Source: {} ({})", src.name, display_desc),
                                path: src.name.clone(),
                                icon: src.icon.clone(),
                                is_dir: false,
                                is_submenu: true,
                                target_source: Some(src.name.clone()),
                                score: SOURCE_BASE_SCORE
                                    + (SOURCE_NAME_LENGTH_BASE - src.name.len() as i64)
                                    + boost,
                            });
                        }
                    }
                }

                // ":" lists sources only; apps and files are skipped.
                if !file_options_requested && !sources_only {
                    let desktop_provider = DesktopProvider {
                        exclude: &config.desktop_exclude,
                        desktops: Vec::new(),
                    };
                    results.extend(desktop_provider.fetch(search_query, &mru, &matcher));
                }

                if !sources_only {
                    let files_provider = FilesProvider {
                        ignore_dirs: &final_ignores,
                        no_default_ignores,
                        root_dir: root.as_deref().or(config.root_dir.as_deref()),
                        cache_ttl_seconds: config.cache_ttl_seconds,
                        glob: glob.as_deref(),
                        use_cache: !no_cache,
                        include_hidden,
                    };
                    results.extend(files_provider.fetch(search_query, &mru, &matcher));
                }
            }

            if keep_source_order {
                // Stable, so equal scores stay in the order the script printed.
                results.sort_by_key(|item| std::cmp::Reverse(item.score));
                results.truncate(limit);
            } else {
                let by_rank = |a: &PickerItem, b: &PickerItem| {
                    b.score
                        .cmp(&a.score)
                        .then_with(|| a.path.len().cmp(&b.path.len()))
                        .then_with(|| a.path.cmp(&b.path))
                };

                // Partition down to the top `limit` before sorting: a home-dir
                // scan can yield hundreds of thousands of items per keystroke.
                if results.len() > limit {
                    results.select_nth_unstable_by(limit, by_rank);
                    results.truncate(limit);
                }
                results.sort_by(by_rank);
            }

            print_json(&results);
        }
        Commands::Execute { source, item } => {
            // "files" is a valid search source, so a frontend that passes the
            // source back must get the default open action.
            let source = match source {
                Some(name) if name == "files" => None,
                // The combined search view has no source to pass back, so
                // recognize launchers by where they live.
                None if desktop::is_indexed_launcher(Path::new(&item)) => {
                    Some("desktop".to_string())
                }
                other => other,
            }; // Desktop entries are scored against their resolved argv (see
               // `desktop::build_item`), so the MRU write must use the same key
               // instead of the desktop-file path.
            let mru_key = match source.as_deref() {
                Some("desktop") => desktop::desktop_mru_key(Path::new(&item)),
                _ => None,
            }
            .unwrap_or_else(|| item.clone());

            if let Err(e) = execute_item(&config, source.as_deref(), &item) {
                eprintln!("{e}");
                std::process::exit(1);
            }

            if let Err(e) = MruCache::record(&mru_key) {
                eprintln!("Failed to save usage history: {e}");
            }
        }
        Commands::RebuildCache {
            root,
            no_default_ignores,
            hidden,
            if_stale,
        } => {
            let root_dir = root
                .map(absolute_root)
                .or_else(|| config.root_dir.clone())
                .unwrap_or_else(|| dirs::home_dir().unwrap_or_else(|| PathBuf::from("/")));
            let final_ignores = resolve_ignores(&config, no_default_ignores);
            let include_hidden = hidden || config.include_hidden;
            let scope = Scope {
                root: &root_dir,
                ignore_dirs: &final_ignores,
                include_hidden,
            };
            if if_stale {
                if let Err(e) = refresh_cache(&scope, config.cache_ttl_seconds) {
                    eprintln!("Failed to refresh cache: {}", e);
                    std::process::exit(1);
                }
                return;
            }
            println!("Scanning directory {:?} to rebuild cache...", root_dir);
            match rebuild_cache(&scope) {
                Ok(count) => println!("Cache rebuilt successfully with {count} items."),
                Err(e) => {
                    eprintln!("Failed to rebuild cache: {}", e);
                    std::process::exit(1);
                }
            }
        }
        Commands::ListScripts => print_json(&config.sources),
    }
}

#[cfg(test)]
mod tests {
    use super::{action_script, run_source_script};
    use std::time::{Duration, Instant};

    #[test]
    fn source_script_returns_trimmed_nonempty_lines() {
        let lines = run_source_script("printf 'a\\nb\\n\\n'", Duration::from_secs(5))
            .expect("script should succeed");
        assert_eq!(lines, vec!["a", "b"]);
    }

    #[test]
    fn source_script_times_out_without_hanging() {
        let started = Instant::now();
        let err = run_source_script("sleep 5", Duration::from_millis(200))
            .expect_err("a sleeping script must not succeed");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "timeout took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn source_script_timeout_kills_the_whole_pipeline() {
        let marker = std::env::temp_dir().join(format!("apicker-orphan-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let script = format!("(sleep 0.6; touch '{}') | cat", marker.display());

        run_source_script(&script, Duration::from_millis(200))
            .expect_err("a sleeping script must not succeed");
        std::thread::sleep(Duration::from_millis(800));
        assert!(!marker.exists(), "part of the pipeline survived");
    }

    #[test]
    fn action_placeholder_becomes_a_safe_positional_argument() {
        assert_eq!(action_script("echo {item}"), r#"echo "$1""#);
        assert_eq!(action_script(r#"echo "{item}""#), r#"echo "$1""#);
        assert_eq!(
            action_script("echo 'pre {item} post'"),
            r#"echo 'pre '"$1"' post'"#
        );
    }

    #[test]
    fn action_comments_do_not_affect_quoting() {
        assert_eq!(
            action_script("# don't log {item}\necho {item} # it's done\necho a#'{item}'"),
            "# don't log {item}\necho \"$1\" # it's done\necho a#''\"$1\"''"
        );
    }

    #[test]
    fn action_placeholder_can_use_the_whole_single_quoted_argument() {
        assert_eq!(
            action_script("printf '%s' '{item}'"),
            r#"printf '%s' ''"$1"''"#
        );
    }
}
