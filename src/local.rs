use anyhow::{Context, anyhow};
use git2::Repository;
use repo_set::config::RepositoryFilter;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

/// A single `git status --short` entry: the two-character status code and path.
pub struct FileStatus {
    pub status: String,
    pub path: String,
}

/// A local git branch and whether it is currently checked out.
#[derive(Debug, PartialEq, Eq)]
pub struct Branch {
    pub name: String,
    pub is_head: bool,
}

/// Operates on the local repo set, optionally logging debug output to `debug.log`.
pub struct Local<'a> {
    repository_filter: &'a RepositoryFilter,
    root: &'a Path,
    debug: bool,
}

impl<'a> Local<'a> {
    pub fn new(repository_filter: &'a RepositoryFilter, root: &'a Path, debug: bool) -> Self {
        Self {
            repository_filter,
            root,
            debug,
        }
    }

    pub fn repo_exist(&self, root: &Path, repo: &str) -> bool {
        root.join(repo).exists()
    }

    /// List local repository directories allowed by the configured patterns.
    pub fn repos(&self, root: &Path) -> anyhow::Result<Vec<String>> {
        let mut res = Vec::new();

        for e in fs::read_dir(root)? {
            let p = e?.path();

            if let Some(f) = p.file_name()
                && !f.to_string_lossy().starts_with('.')
                && p.join(".git").is_dir()
            {
                let name = f.to_str().expect("Can't convert file name");
                if self.repository_filter.includes(name) {
                    res.push(name.to_string());
                }
            }
        }

        Ok(res)
    }

    /// List directories under `root` that are not git repositories.
    pub fn non_repos(&self, root: &Path) -> anyhow::Result<Vec<String>> {
        let mut res = Vec::new();

        for e in fs::read_dir(root)? {
            let p = e?.path();

            if let Some(f) = p.file_name()
                && !f.to_string_lossy().starts_with('.')
                && p.is_dir()
                && !p.join(".git").is_dir()
            {
                res.push(f.to_str().expect("Can't convert file name").to_string());
            }
        }

        Ok(res)
    }

    /// Discard all local changes, resetting the working tree to `target`
    /// (a revspec such as `origin/master`) or to HEAD when `target` is None.
    pub fn reset_hard(&self, dst: &Path, target: Option<&str>) -> anyhow::Result<()> {
        if self.debug {
            repo_set::debug::log(
                self.root,
                &format!(
                    "[debug] reset --hard {} {}",
                    target.unwrap_or("HEAD"),
                    dst.display()
                ),
            )?;
        }

        let repo = open_repository(dst)?;
        let object = match target {
            Some(rev) => repo.revparse_single(rev)?.peel_to_commit()?,
            None => repo.head()?.peel_to_commit()?,
        };
        repo.reset(object.as_object(), git2::ResetType::Hard, None)?;

        Ok(())
    }

    /// Whether there are tracked modifications or deletions that
    /// `stage --update` would add to the index. Untracked files don't count.
    pub fn has_stageable(&self, dst: &Path) -> anyhow::Result<bool> {
        let repo = open_repository(dst)?;

        let mut opts = git2::StatusOptions::new();
        opts.include_untracked(false);

        let stageable = git2::Status::WT_MODIFIED
            | git2::Status::WT_DELETED
            | git2::Status::WT_TYPECHANGE
            | git2::Status::WT_RENAMED;

        for entry in repo.statuses(Some(&mut opts))?.iter() {
            if entry.status().intersects(stageable) {
                return Ok(true);
            }
        }

        Ok(false)
    }

    /// Stage modifications and deletions of already-tracked files, like
    /// `git add --update`. Untracked files are left unstaged.
    pub fn stage_update(&self, dst: &Path) -> anyhow::Result<()> {
        if self.debug {
            repo_set::debug::log(
                self.root,
                &format!("[debug] stage --update {}", dst.display()),
            )?;
        }

        let repo = open_repository(dst)?;
        let mut index = repo.index()?;
        index.update_all(["*"].iter(), None)?;
        index.write()?;

        Ok(())
    }

    /// Whether the index holds staged changes relative to HEAD, i.e. there is
    /// something for `commit` to record.
    pub fn has_staged(&self, dst: &Path) -> anyhow::Result<bool> {
        let repo = open_repository(dst)?;

        let mut opts = git2::StatusOptions::new();
        opts.include_untracked(false);

        let staged = git2::Status::INDEX_NEW
            | git2::Status::INDEX_MODIFIED
            | git2::Status::INDEX_DELETED
            | git2::Status::INDEX_RENAMED
            | git2::Status::INDEX_TYPECHANGE;

        for entry in repo.statuses(Some(&mut opts))?.iter() {
            if entry.status().intersects(staged) {
                return Ok(true);
            }
        }

        Ok(false)
    }

    /// Commit the staged changes with `message`. Repos with nothing staged are
    /// left untouched. Returns true when a commit was created.
    pub fn commit(&self, dst: &Path, message: &str) -> anyhow::Result<bool> {
        if self.debug {
            repo_set::debug::log(self.root, &format!("[debug] commit {}", dst.display()))?;
        }

        let repo = open_repository(dst)?;
        let mut index = repo.index()?;
        let tree = repo.find_tree(index.write_tree()?)?;
        let parent = repo.head()?.peel_to_commit()?;

        // Nothing staged relative to HEAD, so there is nothing to commit.
        if tree.id() == parent.tree_id() {
            return Ok(false);
        }

        // libgit2 does not run git hooks, so run commit-msg ourselves (e.g. for
        // the Gerrit Change-Id hook) and use the possibly edited message.
        let message = crate::hooks::run_commit_msg_hook(&repo, message)?;

        let signature = repo.signature()?;
        repo.commit(
            Some("HEAD"),
            &signature,
            &signature,
            &message,
            &tree,
            &[&parent],
        )?;

        Ok(true)
    }

    /// List untracked files and directories that `clean` would remove. Ignored
    /// files are not included.
    pub fn clean_list(&self, dst: &Path) -> anyhow::Result<Vec<String>> {
        let repo = Repository::open(dst)?;

        let mut opts = git2::StatusOptions::new();
        opts.include_untracked(true).include_ignored(false);

        let mut paths = Vec::new();
        for entry in repo.statuses(Some(&mut opts))?.iter() {
            if entry.status().contains(git2::Status::WT_NEW)
                && let Ok(rel) = entry.path()
            {
                paths.push(rel.to_string());
            }
        }

        Ok(paths)
    }

    /// Remove untracked files and directories, like `git clean -fd`. Ignored
    /// files are left in place.
    pub fn clean(&self, dst: &Path) -> anyhow::Result<()> {
        if self.debug {
            repo_set::debug::log(self.root, &format!("[debug] clean {}", dst.display()))?;
        }

        for rel in self.clean_list(dst)? {
            let full = dst.join(&rel);
            if full.is_dir() {
                fs::remove_dir_all(&full)
                    .with_context(|| format!("Failed to remove directory {}", full.display()))?;
            } else if full.exists() {
                fs::remove_file(&full)
                    .with_context(|| format!("Failed to remove file {}", full.display()))?;
            }
        }

        Ok(())
    }

    /// Return the working tree status as `git status --short` entries. An empty
    /// vector means the working tree is clean.
    pub fn status_short(&self, dst: &Path) -> anyhow::Result<Vec<FileStatus>> {
        let repo = open_repository(dst)?;

        let mut opts = git2::StatusOptions::new();
        opts.include_untracked(true).recurse_untracked_dirs(true);

        let mut entries = Vec::new();
        for entry in repo.statuses(Some(&mut opts))?.iter() {
            let (x, y) = short_flags(entry.status());
            entries.push(FileStatus {
                status: format!("{}{}", x, y),
                path: entry.path().unwrap_or_default().to_string(),
            });
        }

        Ok(entries)
    }

    /// List local branches of the repository at `dst`, sorted by name.
    pub fn branches(&self, dst: &Path) -> anyhow::Result<Vec<Branch>> {
        let repo = open_repository(dst)?;
        let mut branches = Vec::new();
        for entry in repo.branches(Some(git2::BranchType::Local))? {
            let (branch, _) = entry?;
            let name = match branch.name()? {
                Some(name) => name.to_string(),
                None => String::from_utf8_lossy(branch.name_bytes()?).into_owned(),
            };
            branches.push(Branch {
                name,
                is_head: branch.is_head(),
            });
        }
        branches.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(branches)
    }

    /// Return the name of the currently checked-out branch, or None if HEAD is detached.
    pub fn current_branch(&self, dst: &Path) -> anyhow::Result<Option<String>> {
        let repo = open_repository(dst)?;
        let head = repo.find_reference("HEAD")?;
        let Some(target) = head.symbolic_target_bytes() else {
            return Ok(None);
        };
        Ok(target
            .strip_prefix(b"refs/heads/")
            .map(|name| String::from_utf8_lossy(name).into_owned()))
    }

    /// Whether `switch` has work to do for `branch` in `dst`: true when a
    /// matching local or remote branch exists and is not already checked out.
    pub fn should_switch(&self, dst: &Path, branch: &str) -> anyhow::Result<bool> {
        let repo = open_repository(dst)?;
        match resolve_switch_target(&repo, branch)? {
            SwitchTarget::AlreadyCurrent | SwitchTarget::Missing => Ok(false),
            SwitchTarget::Local | SwitchTarget::Remote(_) => Ok(true),
        }
    }

    /// Switch `dst` to `branch`, creating a local tracking branch when only a
    /// matching remote branch exists. Returns `Ok(false)` without error when
    /// already on `branch` or when neither a local nor remote branch exists.
    pub fn switch(&self, dst: &Path, branch: &str) -> anyhow::Result<bool> {
        if self.debug {
            repo_set::debug::log(
                self.root,
                &format!("[debug] switch {} {}", branch, dst.display()),
            )?;
        }

        let repo = open_repository(dst)?;
        match resolve_switch_target(&repo, branch)? {
            SwitchTarget::AlreadyCurrent | SwitchTarget::Missing => Ok(false),
            SwitchTarget::Local => {
                let target_ref = format!("refs/heads/{branch}");
                let target_commit = repo
                    .find_branch(branch, git2::BranchType::Local)?
                    .get()
                    .peel_to_commit()?;
                checkout_commit(&repo, &target_commit)?;
                repo.set_head(&target_ref)?;
                Ok(true)
            }
            SwitchTarget::Remote(remote_branch_name) => {
                let target_commit = repo
                    .find_branch(&remote_branch_name, git2::BranchType::Remote)?
                    .get()
                    .peel_to_commit()?;
                checkout_commit(&repo, &target_commit)?;
                let mut local_branch = repo.branch(branch, &target_commit, false)?;
                local_branch.set_upstream(Some(&remote_branch_name))?;
                repo.set_head(&format!("refs/heads/{branch}"))?;
                Ok(true)
            }
        }
    }
}

enum SwitchTarget {
    AlreadyCurrent,
    Missing,
    Local,
    Remote(String),
}

fn resolve_switch_target(repo: &Repository, branch: &str) -> anyhow::Result<SwitchTarget> {
    if let Ok(local_branch) = repo.find_branch(branch, git2::BranchType::Local) {
        return Ok(if local_branch.is_head() {
            SwitchTarget::AlreadyCurrent
        } else {
            SwitchTarget::Local
        });
    }

    let mut remote_matches = Vec::new();
    for remote_bytes in repo.remotes()?.iter_bytes() {
        let Ok(remote_name) = std::str::from_utf8(remote_bytes) else {
            continue;
        };
        let candidate = format!("{remote_name}/{branch}");
        if let Ok(remote_branch) = repo.find_branch(&candidate, git2::BranchType::Remote)
            && remote_branch.get().symbolic_target_bytes().is_none()
        {
            remote_matches.push(candidate);
        }
    }

    match remote_matches.len() {
        0 => Ok(SwitchTarget::Missing),
        1 => Ok(SwitchTarget::Remote(remote_matches.pop().unwrap())),
        _ => Err(anyhow!(
            "branch '{}' exists on multiple remotes: {}",
            branch,
            remote_matches.join(", ")
        )),
    }
}

fn checkout_commit(repo: &Repository, target: &git2::Commit) -> anyhow::Result<()> {
    let target_tree = target.tree()?;
    if let Ok(head) = repo.head()
        && let Ok(current_tree) = head.peel_to_tree()
    {
        let conflicts = local_changes_in_diff(repo, &current_tree, &target_tree)?;
        if !conflicts.is_empty() {
            return Err(anyhow!(
                "local changes to {} would be overwritten by switch, commit or stash them first",
                conflicts.join(", ")
            ));
        }
    }
    repo.checkout_tree(
        target.as_object(),
        Some(git2::build::CheckoutBuilder::new().safe()),
    )?;
    Ok(())
}

/// Paths changed between `from` and `to` that have staged, unstaged or untracked
/// local changes; ignored files may be overwritten.
fn local_changes_in_diff(
    repo: &Repository,
    from: &git2::Tree,
    to: &git2::Tree,
) -> anyhow::Result<Vec<String>> {
    let diff = repo.diff_tree_to_tree(Some(from), Some(to), None)?;
    let paths: BTreeSet<&Path> = diff
        .deltas()
        .flat_map(|delta| [delta.old_file().path(), delta.new_file().path()])
        .flatten()
        .collect();

    let mut changed = Vec::new();
    for path in paths {
        let status = match repo.status_file(path) {
            Ok(status) => status,
            Err(error) if error.code() == git2::ErrorCode::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if !status.is_empty() && !status.is_ignored() {
            changed.push(path.to_string_lossy().into_owned());
        }
    }
    Ok(changed)
}

fn open_repository(dst: &Path) -> anyhow::Result<Repository> {
    Repository::open(dst).with_context(|| format!("Failed to open repository {}", dst.display()))
}

/// Map a git2 status to the index (X) and worktree (Y) `git status --short` flags.
fn short_flags(s: git2::Status) -> (char, char) {
    use git2::Status;

    let index = Status::INDEX_NEW
        | Status::INDEX_MODIFIED
        | Status::INDEX_DELETED
        | Status::INDEX_RENAMED
        | Status::INDEX_TYPECHANGE;

    if s.contains(Status::WT_NEW) && !s.intersects(index) {
        return ('?', '?');
    }

    let x = if s.contains(Status::INDEX_NEW) {
        'A'
    } else if s.contains(Status::INDEX_MODIFIED) {
        'M'
    } else if s.contains(Status::INDEX_DELETED) {
        'D'
    } else if s.contains(Status::INDEX_RENAMED) {
        'R'
    } else if s.contains(Status::INDEX_TYPECHANGE) {
        'T'
    } else {
        ' '
    };

    let y = if s.contains(Status::WT_MODIFIED) {
        'M'
    } else if s.contains(Status::WT_DELETED) {
        'D'
    } else if s.contains(Status::WT_RENAMED) {
        'R'
    } else if s.contains(Status::WT_TYPECHANGE) {
        'T'
    } else {
        ' '
    };

    (x, y)
}

#[cfg(test)]
mod tests {
    use super::Local;
    use git2::Repository;
    use repo_set::config::RepositoryFilter;
    use std::fs;

    #[test]
    fn ignores_dot_prefixed_directories_when_discovering_local_repos() {
        let root = std::env::temp_dir().join(format!("repo-set-local-test-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        Repository::init(root.join("visible-repo")).unwrap();
        Repository::init(root.join("visible-blocked")).unwrap();
        Repository::init(root.join(".hidden-repo")).unwrap();
        fs::create_dir(root.join("visible-directory")).unwrap();
        fs::create_dir(root.join(".hidden-directory")).unwrap();

        let filter =
            RepositoryFilter::new(&["visible-*".to_string()], &["visible-blocked".to_string()])
                .unwrap();
        let local = Local::new(&filter, &root, false);
        assert_eq!(local.repos(&root).unwrap(), ["visible-repo"]);
        assert_eq!(local.non_repos(&root).unwrap(), ["visible-directory"]);

        fs::remove_dir_all(root).unwrap();
    }
}
