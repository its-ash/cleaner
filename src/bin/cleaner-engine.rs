//! `cleaner-engine`: the back-end of the macOS app.
//!
//! Every command writes newline-delimited JSON to stdout, one event per line,
//! so a front-end can stream results. Errors that end the command are written
//! as `{"event":"error",...}` and the exit code is non-zero.
//!
//!   cleaner-engine rules
//!   cleaner-engine scan [--aggressive] [--hidden] [--global] [--only c,..] [--skip c,..] [-x DIR].. ROOT..
//!   cleaner-engine delete [--trash] [--dry-run] [--rule SPEC].. [PATH..]   (no PATH: JSON array of paths on stdin)
//!   cleaner-engine restore                                   (JSON array of {"from","to"} on stdin)
//!   cleaner-engine dupes [NODE_MODULES..]                    (none: JSON array of paths on stdin)
//!
//! `--rule NAME:MARKER[,MARKER..][:DESCRIPTION]` adds a user-defined rule
//! (category `custom`) to `scan` and `delete`.

use clap::{Parser, Subcommand};
use cleaner::delete::{self, Method};
use cleaner::project;
use cleaner::rules::{self, Rule};
use cleaner::scan::{self, Progress, ScanOptions};
use cleaner::size::{self, Seen};
use cleaner::{default_excludes, dupes, gitinfo, global, home_dir};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};
use std::{fs, thread};

#[derive(Parser)]
#[command(
    name = "cleaner-engine",
    version,
    about = "JSON back-end for the Cleaner macOS app"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Print every rule, category and existing global cache as one JSON object.
    Rules {
        /// User-defined rules to list too (invalid ones are left out).
        #[arg(long = "rule")]
        rules: Vec<String>,
    },
    /// Scan folders and stream `found`, `measured`, `progress` and `done` events.
    Scan {
        roots: Vec<PathBuf>,
        #[arg(short, long)]
        aggressive: bool,
        #[arg(long)]
        hidden: bool,
        #[arg(short, long)]
        global: bool,
        #[arg(long, value_delimiter = ',')]
        only: Vec<String>,
        #[arg(long, value_delimiter = ',')]
        skip: Vec<String>,
        #[arg(short = 'x', long)]
        exclude: Vec<PathBuf>,
        /// User-defined rule, NAME:MARKER[,MARKER..][:DESCRIPTION]. Repeatable.
        #[arg(long = "rule")]
        rules: Vec<String>,
    },
    /// Validate and delete folders, streaming `deleted` / `failed` events.
    Delete {
        paths: Vec<PathBuf>,
        /// Move to the Trash instead of deleting permanently.
        #[arg(long)]
        trash: bool,
        /// Validate and measure only.
        #[arg(short = 'n', long)]
        dry_run: bool,
        /// User-defined rules the paths may match (as for `scan`).
        #[arg(long = "rule")]
        rules: Vec<String>,
    },
    /// Move folders back out of the Trash: undo a `delete --trash`.
    Restore,
    /// Find package versions installed in several node_modules folders.
    Dupes { paths: Vec<PathBuf> },
}

#[derive(Serialize)]
struct DupeGroup {
    name: String,
    version: String,
    copies: usize,
    bytes: u64,
    wasted: u64,
    paths: Vec<String>,
}

#[derive(Deserialize)]
struct RestoreItem {
    from: PathBuf,
    to: PathBuf,
}

#[derive(Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Event<'a> {
    Started {
        roots: Vec<String>,
    },
    Progress {
        phase: &'a str,
        dirs: u64,
        found: u64,
        done: u64,
        total: u64,
        current: Option<String>,
    },
    Found {
        id: usize,
        path: String,
        name: String,
        category: &'a str,
        category_title: &'a str,
        description: &'a str,
        rule: String,
        project: String,
        project_name: String,
        repo: Option<String>,
        aggressive: bool,
    },
    Measured {
        id: usize,
        size: u64,
        files: u64,
        modified: Option<i64>,
    },
    Done {
        count: usize,
        total: u64,
        dirs: u64,
        elapsed_ms: u128,
    },
    Repo {
        path: String,
        dirty: Option<bool>,
        activity: Option<i64>,
    },
    Deleted {
        path: String,
        category: &'a str,
        freed: u64,
        files: u64,
        dry_run: bool,
        trashed_to: Option<String>,
    },
    Restored {
        path: String,
        from: String,
    },
    Dupes {
        groups: Vec<DupeGroup>,
        total_groups: usize,
        packages: usize,
        wasted: u64,
        elapsed_ms: u128,
    },
    Failed {
        path: String,
        error: String,
    },
    Finished {
        deleted: usize,
        failed: usize,
        freed: u64,
        trash: bool,
        dry_run: bool,
        elapsed_ms: u128,
    },
    Error {
        message: String,
    },
}

/// Writes one event per line. If the reader went away (app cancelled), exit quietly.
fn emit(event: &Event) {
    let line = serde_json::to_string(event).expect("events always serialize");
    let mut out = io::stdout().lock();
    if writeln!(out, "{line}").and_then(|_| out.flush()).is_err() {
        std::process::exit(0);
    }
}

fn s(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Rules { rules } => {
            let custom: Vec<&'static Rule> = rules
                .iter()
                .filter_map(|spec| rules::parse_custom(spec).ok())
                .collect();
            print_rules(&custom);
            Ok(())
        }
        Command::Scan {
            roots,
            aggressive,
            hidden,
            global,
            only,
            skip,
            exclude,
            rules,
        } => run_scan(
            roots, aggressive, hidden, global, &only, &skip, &exclude, &rules,
        ),
        Command::Delete {
            paths,
            trash,
            dry_run,
            rules,
        } => run_delete(paths, trash, dry_run, &rules),
        Command::Restore => run_restore(),
        Command::Dupes { paths } => run_dupes(paths),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            emit(&Event::Error { message });
            ExitCode::FAILURE
        }
    }
}

// ---- rules ---------------------------------------------------------------------

fn print_rules(custom: &[&'static Rule]) {
    #[derive(Serialize)]
    struct Category {
        id: &'static str,
        title: &'static str,
    }
    #[derive(Serialize)]
    struct RuleOut {
        name: String,
        category: &'static str,
        marker: String,
        description: &'static str,
        aggressive: bool,
    }
    #[derive(Serialize)]
    struct Cache {
        label: &'static str,
        path: String,
    }
    #[derive(Serialize)]
    struct Out {
        version: &'static str,
        categories: Vec<Category>,
        rules: Vec<RuleOut>,
        global: Vec<Cache>,
    }
    let mut categories: Vec<Category> = rules::categories()
        .into_iter()
        .map(|id| Category {
            id,
            title: rules::category_title(id),
        })
        .collect();
    categories.push(Category {
        id: rules::CUSTOM,
        title: rules::category_title(rules::CUSTOM),
    });
    categories.push(Category {
        id: "global",
        title: rules::category_title("global"),
    });
    let out = Out {
        version: env!("CARGO_PKG_VERSION"),
        categories,
        rules: rules::RULES
            .iter()
            .chain(custom.iter().copied())
            .map(|r| RuleOut {
                name: r.display_name(),
                category: r.category,
                marker: rules::marker_description(r.marker),
                description: r.description,
                aggressive: r.aggressive,
            })
            .collect(),
        global: home_dir()
            .map(|h| {
                global::caches(&h)
                    .into_iter()
                    .map(|(label, p)| Cache { label, path: s(&p) })
                    .collect()
            })
            .unwrap_or_default(),
    };
    println!("{}", serde_json::to_string(&out).expect("serializable"));
}

// ---- scan ----------------------------------------------------------------------

fn parse_rules(specs: &[String]) -> Result<Vec<&'static Rule>, String> {
    specs
        .iter()
        .filter(|s| !s.trim().is_empty())
        .map(|s| rules::parse_custom(s))
        .collect()
}

fn active_rules(
    aggressive: bool,
    only: &[String],
    skip: &[String],
    custom: &[&'static Rule],
) -> Result<Vec<&'static Rule>, String> {
    let mut known = rules::categories();
    known.push(rules::CUSTOM);
    let norm = |v: &[String]| -> Result<Vec<String>, String> {
        v.iter()
            .map(|c| c.trim().to_lowercase())
            .filter(|c| !c.is_empty() && c != "global")
            .map(|c| {
                if known.contains(&c.as_str()) {
                    Ok(c)
                } else {
                    Err(format!("unknown category '{c}'"))
                }
            })
            .collect()
    };
    let (only, skip) = (norm(only)?, norm(skip)?);
    Ok(rules::RULES
        .iter()
        .chain(custom.iter().copied())
        .filter(|r| aggressive || !r.aggressive)
        .filter(|r| only.is_empty() || only.iter().any(|c| c == r.category))
        .filter(|r| !skip.iter().any(|c| c == r.category))
        .collect())
}

struct Found {
    path: PathBuf,
    category: &'static str,
    description: &'static str,
    rule: String,
    aggressive: bool,
}

#[allow(clippy::too_many_arguments)]
fn run_scan(
    roots: Vec<PathBuf>,
    aggressive: bool,
    hidden: bool,
    include_global: bool,
    only: &[String],
    skip: &[String],
    exclude: &[PathBuf],
    custom: &[String],
) -> Result<(), String> {
    let start = Instant::now();
    let home = home_dir();
    let rules = active_rules(aggressive, only, skip, &parse_rules(custom)?)?;
    // With --only that does not include "global", don't add global caches.
    let only_lower: Vec<String> = only.iter().map(|c| c.trim().to_lowercase()).collect();
    let include_global = include_global
        && (only_lower.is_empty() || only_lower.iter().any(|c| c == "global"))
        && !skip.iter().any(|c| c.trim().eq_ignore_ascii_case("global"));

    let roots: Vec<PathBuf> = roots
        .iter()
        .filter_map(|p| fs::canonicalize(p).ok())
        .filter(|p| p.is_dir())
        .collect();
    if roots.is_empty() && !include_global {
        return Err("none of the folders to scan exist".into());
    }

    let user_excludes: Vec<PathBuf> = exclude
        .iter()
        .filter_map(|p| fs::canonicalize(p).ok())
        .collect();
    let roots: Vec<PathBuf> = roots
        .into_iter()
        .filter(|r| !user_excludes.iter().any(|x| r.starts_with(x)))
        .collect();
    let mut excludes = default_excludes(home.as_deref());
    excludes.extend(user_excludes.iter().cloned());
    let opts = ScanOptions {
        rules,
        hidden,
        excludes,
    };

    emit(&Event::Started {
        roots: roots.iter().map(|r| s(r)).collect(),
    });

    // Walk with a ticker thread reporting progress; wake it immediately when done.
    let progress = Progress::default();
    let walk_state = (Mutex::new(false), Condvar::new());
    let mut found: Vec<(PathBuf, Found)> = thread::scope(|sc| {
        sc.spawn(|| {
            let (lock, cvar) = &walk_state;
            let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*done {
                let (guard, _) = cvar
                    .wait_timeout(done, Duration::from_millis(120))
                    .unwrap_or_else(|e| e.into_inner());
                done = guard;
                if *done {
                    break;
                }
                emit(&Event::Progress {
                    phase: "scanning",
                    dirs: progress.dirs.load(Ordering::Relaxed),
                    found: progress.found.load(Ordering::Relaxed),
                    done: 0,
                    total: 0,
                    current: progress.current().map(|p| s(&p)),
                });
            }
        });
        let mut all = Vec::new();
        for root in &roots {
            for (path, rule) in scan::scan_with_progress(root, &opts, &progress) {
                let f = Found {
                    path: path.clone(),
                    category: rule.category,
                    description: rule.description,
                    rule: rule.display_name(),
                    aggressive: rule.aggressive,
                };
                all.push((path, f));
            }
        }
        let (lock, cvar) = &walk_state;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
        cvar.notify_all();
        all
    });

    if include_global && let Some(h) = &home {
        for (label, path) in global::caches(h) {
            if user_excludes.iter().any(|x| path.starts_with(x)) {
                continue;
            }
            let rule = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            found.push((
                path.clone(),
                Found {
                    path,
                    category: "global",
                    description: label,
                    rule,
                    aggressive: false,
                },
            ));
        }
    }
    let found = scan::dedupe(found);

    let mut repos = BTreeSet::new();
    for (id, (_, f)) in found.iter().enumerate() {
        let project_dir = project::project_dir(&f.path);
        let is_global = f.category == "global";
        let repo = if is_global {
            None
        } else {
            project::git_root(&f.path, home.as_deref())
        };
        if let Some(r) = &repo {
            repos.insert(r.clone());
        }
        emit(&Event::Found {
            id,
            path: s(&f.path),
            name: f
                .path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            category: f.category,
            category_title: rules::category_title(f.category),
            description: f.description,
            rule: f.rule.clone(),
            project: if is_global {
                s(&f.path)
            } else {
                s(project_dir)
            },
            project_name: if is_global {
                f.description.to_string()
            } else {
                project_dir
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            },
            repo: repo.map(|r| s(&r)),
            aggressive: f.aggressive,
        });
    }

    // Git state of each repository (uncommitted work, recent checkouts), so
    // the app can leave projects in active use alone. Runs alongside measuring.
    let repo_info = || {
        repos.par_iter().for_each(|r| {
            emit(&Event::Repo {
                path: s(r),
                dirty: gitinfo::is_dirty(r),
                activity: gitinfo::last_activity(r).map(project::unix_secs),
            });
        })
    };

    // Measure in parallel with per-folder hard-link tracking (deterministic sizes,
    // no cross-folder lock contention) and throttled progress notifications.
    let measured = AtomicU64::new(0);
    let total_items = found.len() as u64;
    let total_bytes = AtomicU64::new(0);
    let last_progress = Mutex::new(Instant::now() - Duration::from_secs(1));
    let measure = || {
        found.par_iter().enumerate().for_each(|(id, (_, f))| {
            let seen = Seen::default();
            let st = size::dir_stats(&f.path, &seen);
            let modified = project::last_modified(&f.path).map(project::unix_secs);
            total_bytes.fetch_add(st.bytes, Ordering::Relaxed);
            emit(&Event::Measured {
                id,
                size: st.bytes,
                files: st.files,
                modified,
            });
            let n = measured.fetch_add(1, Ordering::Relaxed) + 1;
            let should_emit = n == total_items || {
                let mut last = last_progress.lock().unwrap_or_else(|e| e.into_inner());
                if last.elapsed() >= Duration::from_millis(80) {
                    *last = Instant::now();
                    true
                } else {
                    false
                }
            };
            if should_emit {
                emit(&Event::Progress {
                    phase: "measuring",
                    dirs: progress.dirs.load(Ordering::Relaxed),
                    found: total_items,
                    done: n,
                    total: total_items,
                    current: Some(s(&f.path)),
                });
            }
        })
    };
    rayon::join(measure, repo_info);

    emit(&Event::Done {
        count: found.len(),
        total: total_bytes.load(Ordering::Relaxed),
        dirs: progress.dirs.load(Ordering::Relaxed),
        elapsed_ms: start.elapsed().as_millis(),
    });
    Ok(())
}

// ---- delete --------------------------------------------------------------------

fn read_stdin_json<T: serde::de::DeserializeOwned>(what: &str) -> Result<T, String> {
    let mut input = String::new();
    io::stdin()
        .read_to_string(&mut input)
        .map_err(|e| e.to_string())?;
    serde_json::from_str(&input).map_err(|e| format!("expected {what} on stdin: {e}"))
}

fn run_delete(
    mut paths: Vec<PathBuf>,
    trash: bool,
    dry_run: bool,
    custom: &[String],
) -> Result<(), String> {
    let start = Instant::now();
    let custom = parse_rules(custom)?;
    if paths.is_empty() {
        let list: Vec<String> = read_stdin_json("a JSON array of paths")?;
        paths = list.into_iter().map(PathBuf::from).collect();
    }
    let mut seen_paths = HashSet::new();
    paths.retain(|p| seen_paths.insert(p.clone()));

    let home = home_dir();
    let method = if trash {
        Method::Trash
    } else {
        Method::Permanent
    };
    let seen = Seen::default();
    let deleted = AtomicU64::new(0);
    let failed = AtomicU64::new(0);
    let freed = AtomicU64::new(0);
    let done = AtomicU64::new(0);
    let total = paths.len() as u64;

    emit(&Event::Progress {
        phase: "deleting",
        dirs: 0,
        found: total,
        done: 0,
        total,
        current: None,
    });
    let tick = |p: &Path| {
        let done = done.fetch_add(1, Ordering::Relaxed) + 1;
        emit(&Event::Progress {
            phase: "deleting",
            dirs: 0,
            found: total,
            done,
            total,
            current: Some(s(p)),
        });
    };
    let fail = |p: &Path, error: String| {
        failed.fetch_add(1, Ordering::Relaxed);
        emit(&Event::Failed { path: s(p), error });
        tick(p);
    };

    // Validate everything first, so a rejected folder can't hide a valid one nested inside it.
    let mut valid = Vec::new();
    for p in paths {
        match delete::validate_with(&p, home.as_deref(), &custom) {
            Ok(v) => valid.push((p, v)),
            Err(error) => fail(&p, error),
        }
    }
    // A folder inside another one being cleaned goes away with its parent.
    let outer = scan::dedupe(valid.clone());
    let outer_paths: HashSet<&PathBuf> = outer.iter().map(|(p, _)| p).collect();
    let nested: Vec<(PathBuf, delete::Validated)> = valid
        .iter()
        .filter(|(p, _)| !outer_paths.contains(p))
        .cloned()
        .collect();

    let work = |(p, v): &(PathBuf, delete::Validated)| {
        let st = size::dir_stats(p, &seen);
        let result = if dry_run {
            Ok(None)
        } else {
            delete::delete_reporting(p, method).map_err(|e| e.to_string())
        };
        match result {
            Ok(trashed_to) => {
                deleted.fetch_add(1, Ordering::Relaxed);
                freed.fetch_add(st.bytes, Ordering::Relaxed);
                emit(&Event::Deleted {
                    path: s(p),
                    category: v.category,
                    freed: st.bytes,
                    files: st.files,
                    dry_run,
                    trashed_to: trashed_to.map(|t| s(&t)),
                });
                tick(p);
            }
            Err(error) => fail(p, error),
        }
    };
    // Trash goes through Finder services; keep it sequential to avoid hammering them.
    if trash {
        outer.iter().for_each(work);
    } else {
        outer.par_iter().for_each(work);
    }

    for (p, v) in &nested {
        if dry_run || !p.exists() {
            deleted.fetch_add(1, Ordering::Relaxed);
            emit(&Event::Deleted {
                path: s(p),
                category: v.category,
                freed: 0,
                files: 0,
                dry_run,
                trashed_to: None,
            });
            tick(p);
        } else {
            fail(p, "the folder containing it could not be removed".into());
        }
    }

    emit(&Event::Finished {
        deleted: deleted.load(Ordering::Relaxed) as usize,
        failed: failed.load(Ordering::Relaxed) as usize,
        freed: freed.load(Ordering::Relaxed),
        trash,
        dry_run,
        elapsed_ms: start.elapsed().as_millis(),
    });
    Ok(())
}

// ---- restore -------------------------------------------------------------------

fn run_restore() -> Result<(), String> {
    let start = Instant::now();
    let items: Vec<RestoreItem> = read_stdin_json("a JSON array of {\"from\", \"to\"} objects")?;
    let (mut restored, mut failed) = (0, 0);
    let total = items.len() as u64;
    for (i, item) in items.iter().enumerate() {
        match delete::restore(&item.from, &item.to) {
            Ok(()) => {
                restored += 1;
                emit(&Event::Restored {
                    path: s(&item.to),
                    from: s(&item.from),
                });
            }
            Err(error) => {
                failed += 1;
                emit(&Event::Failed {
                    path: s(&item.to),
                    error,
                });
            }
        }
        emit(&Event::Progress {
            phase: "restoring",
            dirs: 0,
            found: total,
            done: i as u64 + 1,
            total,
            current: Some(s(&item.to)),
        });
    }
    emit(&Event::Finished {
        deleted: restored,
        failed,
        freed: 0,
        trash: true,
        dry_run: false,
        elapsed_ms: start.elapsed().as_millis(),
    });
    Ok(())
}

// ---- dupes ---------------------------------------------------------------------

fn run_dupes(mut paths: Vec<PathBuf>) -> Result<(), String> {
    let start = Instant::now();
    if paths.is_empty() {
        let list: Vec<String> = read_stdin_json("a JSON array of node_modules paths")?;
        paths = list.into_iter().map(PathBuf::from).collect();
    }
    // Only real (non-symlinked) node_modules folders, each once.
    let mut seen_paths = HashSet::new();
    paths.retain(|p| {
        p.is_absolute()
            && p.file_name().is_some_and(|n| n == "node_modules")
            && fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
            && seen_paths.insert(p.clone())
    });

    emit(&Event::Progress {
        phase: "reading",
        dirs: 0,
        found: 0,
        done: 0,
        total: paths.len() as u64,
        current: None,
    });
    let all: Vec<dupes::Package> = paths
        .par_iter()
        .flat_map_iter(|p| dupes::packages(p))
        .collect();
    let packages = all.len();
    let groups = dupes::group(all);

    let total = groups.len() as u64;
    let done = AtomicU64::new(0);
    let mut out: Vec<DupeGroup> = groups
        .into_par_iter()
        .filter_map(|((name, version), dirs)| {
            // Per-group hard-link tracking: copies that share inodes (pnpm,
            // `cp -c` clones aside) aren't wasted space.
            let seen = Seen::default();
            let sizes: Vec<u64> = dirs.iter().map(|d| size::dir_size(d, &seen)).collect();
            let bytes: u64 = sizes.iter().sum();
            let wasted = bytes - sizes.iter().copied().max().unwrap_or(0);
            let n = done.fetch_add(1, Ordering::Relaxed) + 1;
            if n.is_multiple_of(25) || n == total {
                emit(&Event::Progress {
                    phase: "measuring",
                    dirs: 0,
                    found: total,
                    done: n,
                    total,
                    current: Some(format!("{name}@{version}")),
                });
            }
            if wasted == 0 {
                return None;
            }
            let mut paths: Vec<String> = dirs.iter().map(|d| s(d)).collect();
            paths.sort();
            Some(DupeGroup {
                name,
                version,
                copies: dirs.len(),
                bytes,
                wasted,
                paths,
            })
        })
        .collect();
    out.sort_by(|a, b| b.wasted.cmp(&a.wasted).then_with(|| a.name.cmp(&b.name)));
    let wasted = out.iter().map(|g| g.wasted).sum();
    let total_groups = out.len();
    out.truncate(500);
    emit(&Event::Dupes {
        groups: out,
        total_groups,
        packages,
        wasted,
        elapsed_ms: start.elapsed().as_millis(),
    });
    Ok(())
}
