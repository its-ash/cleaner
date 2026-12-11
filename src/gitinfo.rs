//! Cheap facts about a git repository, used to avoid cleaning projects
//! someone is actively working on.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::SystemTime;

/// A real `git` binary. Deliberately not `/usr/bin/git`: without the command
/// line tools installed that shim pops up an installer dialog.
pub fn git_binary() -> Option<&'static Path> {
    static GIT: OnceLock<Option<PathBuf>> = OnceLock::new();
    GIT.get_or_init(|| {
        [
            "/opt/homebrew/bin/git",
            "/usr/local/bin/git",
            "/Library/Developer/CommandLineTools/usr/bin/git",
            "/Applications/Xcode.app/Contents/Developer/usr/bin/git",
        ]
        .iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
        .or_else(|| {
            std::env::var_os("PATH").and_then(|paths| {
                std::env::split_paths(&paths)
                    .map(|d| d.join("git"))
                    .find(|p| p != Path::new("/usr/bin/git") && p.is_file())
            })
        })
    })
    .as_deref()
}

/// Whether the work tree has uncommitted changes (including untracked files).
/// `None` when git isn't available or the command fails.
pub fn is_dirty(repo: &Path) -> Option<bool> {
    let git = git_binary()?;
    let out = Command::new(git)
        .arg("-C")
        .arg(repo)
        .args(["status", "--porcelain", "--untracked-files=normal"])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status.success().then_some(!out.stdout.is_empty())
}

/// Resolves `.git` for both standard repositories and worktrees/submodules
/// (where `.git` is a file containing `gitdir: <path>`).
fn resolve_git_dir(repo: &Path) -> Option<PathBuf> {
    let dot = repo.join(".git");
    if dot.is_dir() {
        return Some(dot);
    }
    if dot.is_file() {
        let text = fs::read_to_string(&dot).ok()?;
        let raw = text.lines().next()?.strip_prefix("gitdir:")?.trim();
        if raw.is_empty() {
            return None;
        }
        let target = Path::new(raw);
        let resolved = if target.is_absolute() {
            target.to_path_buf()
        } else {
            repo.join(target)
        };
        return resolved.is_dir().then_some(resolved);
    }
    None
}

/// Latest of: HEAD moving (checkout, commit), the reflog, the index (staging).
/// Works without a git binary, including for git worktrees and submodules.
pub fn last_activity(repo: &Path) -> Option<SystemTime> {
    let dot = resolve_git_dir(repo)?;
    ["HEAD", "logs/HEAD", "index", "FETCH_HEAD"]
        .iter()
        .filter_map(|f| fs::metadata(dot.join(f)).and_then(|m| m.modified()).ok())
        .max()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_from_git_files() {
        let root = std::env::temp_dir().join(format!("cleaner-git-{}", std::process::id()));
        fs::create_dir_all(root.join(".git/logs")).unwrap();
        fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        assert!(last_activity(&root).is_some());
        assert!(last_activity(&root.join("nope")).is_none());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn activity_from_worktree_git_file() {
        let root = std::env::temp_dir().join(format!("cleaner-wt-{}", std::process::id()));
        let gitdir = root.join("main/.git/worktrees/feat");
        let worktree = root.join("feat");
        fs::create_dir_all(&gitdir).unwrap();
        fs::create_dir_all(&worktree).unwrap();
        fs::write(gitdir.join("HEAD"), "ref: refs/heads/feat\n").unwrap();
        fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", gitdir.display()),
        )
        .unwrap();
        assert!(last_activity(&worktree).is_some());
        fs::remove_dir_all(&root).unwrap();
    }
}
