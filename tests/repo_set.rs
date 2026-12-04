use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "repo-set-init-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn create_dirty_set(root: &std::path::Path) -> PathBuf {
    create_dirty_set_named(root, "repo")
}

fn create_dirty_set_named(root: &std::path::Path, name: &str) -> PathBuf {
    fs::create_dir_all(root.join(".repo-set")).unwrap();
    fs::write(
        root.join(".repo-set/config.toml"),
        "remote.url = 'unused'\nremote.list.cmd = ['unused']\n",
    )
    .unwrap();
    let path = root.join(name);
    let repo = git2::Repository::init(&path).unwrap();
    fs::write(path.join("tracked"), "original").unwrap();
    let mut index = repo.index().unwrap();
    index.add_path(std::path::Path::new("tracked")).unwrap();
    index.write().unwrap();
    let tree_id = index.write_tree().unwrap();
    let tree = repo.find_tree(tree_id).unwrap();
    let signature = git2::Signature::now("Test", "test@example.com").unwrap();
    repo.commit(Some("HEAD"), &signature, &signature, "initial", &tree, &[])
        .unwrap();
    fs::write(path.join("tracked"), "modified").unwrap();
    path
}

#[test]
fn stage_update_stages_tracked_changes_and_leaves_untracked_files() {
    let fixture = Fixture::new();
    let path = create_dirty_set(&fixture.0);
    fs::write(path.join("untracked"), "new").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_repo-set"))
        .current_dir(&fixture.0)
        .args(["stage", "-u"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let repo = git2::Repository::open(&path).unwrap();
    assert_eq!(
        repo.status_file(std::path::Path::new("tracked")).unwrap(),
        git2::Status::INDEX_MODIFIED
    );
    assert_eq!(
        repo.status_file(std::path::Path::new("untracked")).unwrap(),
        git2::Status::WT_NEW
    );
    let output = Command::new(env!("CARGO_BIN_EXE_repo-set"))
        .current_dir(&fixture.0)
        .arg("status")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let status = String::from_utf8(output.stdout).unwrap();
    assert!(status.contains("  M  tracked"), "{status}");
    assert!(!status.contains("   M tracked"), "{status}");

    fs::write(path.join("tracked"), "modified again").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_repo-set"))
        .current_dir(&fixture.0)
        .env("CLICOLOR_FORCE", "1")
        .env_remove("NO_COLOR")
        .arg("status")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let status = String::from_utf8(output.stdout).unwrap();
    assert!(
        status.contains("\x1b[32mM\x1b[0m\x1b[31mM\x1b[0m tracked"),
        "{status:?}"
    );
    assert!(
        status.contains("\x1b[31m?\x1b[0m\x1b[31m?\x1b[0m untracked"),
        "{status:?}"
    );
}

fn create_pushable_repo(root: &std::path::Path, name: &str) -> (git2::Repository, git2::Oid) {
    let path = create_dirty_set_named(root, name);
    let destination_path = root.join(format!(".{name}-destination.git"));
    let destination = git2::Repository::init_bare(&destination_path).unwrap();
    let repo = git2::Repository::open(&path).unwrap();
    repo.remote("review", destination_path.to_str().unwrap())
        .unwrap();
    let head = repo.head().unwrap();
    let branch_name = head.shorthand().unwrap();
    let parent = head.peel_to_commit().unwrap();
    repo.reference(
        &format!("refs/remotes/review/{branch_name}"),
        parent.id(),
        true,
        "initial upstream",
    )
    .unwrap();
    repo.find_branch(branch_name, git2::BranchType::Local)
        .unwrap()
        .set_upstream(Some(&format!("review/{branch_name}")))
        .unwrap();
    let mut index = repo.index().unwrap();
    index.add_path(std::path::Path::new("tracked")).unwrap();
    index.write().unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let signature = git2::Signature::now("Test", "test@example.com").unwrap();
    let commit = repo
        .commit(
            Some("HEAD"),
            &signature,
            &signature,
            "local change",
            &tree,
            &[&parent],
        )
        .unwrap();
    (destination, commit)
}

#[test]
fn push_uses_the_requested_repository() {
    let fixture = Fixture::new();
    let (destination, commit) = create_pushable_repo(&fixture.0, "repo");
    let output = Command::new(env!("CARGO_BIN_EXE_repo-set"))
        .current_dir(&fixture.0)
        .args(["push", "review", "HEAD:refs/heads/pushed"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        destination
            .find_reference("refs/heads/pushed")
            .unwrap()
            .target(),
        Some(commit)
    );
}

#[test]
fn push_sleep_delays_between_repositories() {
    let fixture = Fixture::new();
    let first = create_pushable_repo(&fixture.0, "first");
    let second = create_pushable_repo(&fixture.0, "second");
    create_dirty_set_named(&fixture.0, "skipped");
    let start = std::time::Instant::now();
    let output = Command::new(env!("CARGO_BIN_EXE_repo-set"))
        .current_dir(&fixture.0)
        .args(["push", "--sleep=200ms", "review", "HEAD:refs/heads/pushed"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(start.elapsed() >= std::time::Duration::from_millis(200));
    for (destination, commit) in [first, second] {
        assert_eq!(
            destination
                .find_reference("refs/heads/pushed")
                .unwrap()
                .target(),
            Some(commit)
        );
    }
}

#[test]
fn collection_reset_uses_each_member_root_and_config() {
    let fixture = Fixture::new();
    let root = fixture.0.join("collection");
    fs::create_dir_all(root.join(".repo-set")).unwrap();
    fs::write(
        root.join(".repo-set/collection.toml"),
        "collection = ['a', 'b']",
    )
    .unwrap();
    let first = create_dirty_set(&root.join("a"));
    let second = create_dirty_set(&root.join("b"));
    let output = Command::new(env!("CARGO_BIN_EXE_repo-set"))
        .current_dir(&fixture.0)
        .args(["--root", "collection", "reset", "--hard"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    for repo in [first, second] {
        assert_eq!(
            fs::read_to_string(repo.join("tracked")).unwrap(),
            "original"
        );
    }
}

#[test]
fn reset_without_collection_preserves_single_set_behavior() {
    let fixture = Fixture::new();
    let repo = create_dirty_set(&fixture.0);
    let output = Command::new(env!("CARGO_BIN_EXE_repo-set"))
        .current_dir(&fixture.0)
        .args(["reset", "--hard"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        fs::read_to_string(repo.join("tracked")).unwrap(),
        "original"
    );
}

#[test]
fn invalid_collection_reports_config_path() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.0.join(".repo-set")).unwrap();
    for content in ["collection = 'a'", "unknown = []", "collection = ["] {
        fs::write(fixture.0.join(".repo-set/collection.toml"), content).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_repo-set"))
            .current_dir(&fixture.0)
            .arg("status")
            .output()
            .unwrap();
        assert!(!output.status.success(), "{output:?}");
        assert!(
            String::from_utf8(output.stderr)
                .unwrap()
                .contains("Failed to parse ./.repo-set/collection.toml")
        );
    }
}

#[test]
fn init_creates_config_in_current_directory_without_existing_config() {
    let fixture = Fixture::new();
    let output = Command::new(env!("CARGO_BIN_EXE_repo-set"))
        .current_dir(&fixture.0)
        .arg("init")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let content = fs::read_to_string(fixture.0.join(".repo-set/config.toml")).unwrap();
    toml::from_str::<repo_set::config::Config>(&content).unwrap();
    assert!(
        String::from_utf8(output.stdout)
            .unwrap()
            .contains("Created")
    );
}

#[test]
fn init_uses_explicit_root_and_preserves_existing_config() {
    let fixture = Fixture::new();
    let root = fixture.0.join("nested/repos");
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_repo-set"))
            .current_dir(&fixture.0)
            .args(["--root", "nested/repos", "init"])
            .output()
            .unwrap()
    };
    let output = run();
    assert!(output.status.success(), "{output:?}");
    let config = root.join(".repo-set/config.toml");
    fs::write(&config, "existing configuration").unwrap();
    let output = run();
    assert!(!output.status.success(), "{output:?}");
    assert_eq!(
        fs::read_to_string(config).unwrap(),
        "existing configuration"
    );
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("not overwritten")
    );
    assert!(!fixture.0.join(".repo-set").exists());
}

#[test]
fn init_reports_directory_creation_errors() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join(".repo-set"), "not a directory").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_repo-set"))
        .current_dir(&fixture.0)
        .arg("init")
        .output()
        .unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("Failed to create")
    );
}

fn create_repo_with_branches(
    root: &std::path::Path,
    name: &str,
    extra_branches: &[&str],
) -> PathBuf {
    fs::create_dir_all(root.join(".repo-set")).unwrap();
    fs::write(
        root.join(".repo-set/config.toml"),
        "remote.url = 'unused'\nremote.list.cmd = ['unused']\n",
    )
    .unwrap();
    let path = root.join(name);
    let mut opts = git2::RepositoryInitOptions::new();
    opts.initial_head("main");
    let repo = git2::Repository::init_opts(&path, &opts).unwrap();
    fs::write(path.join("file"), "content").unwrap();
    let mut index = repo.index().unwrap();
    index.add_path(std::path::Path::new("file")).unwrap();
    index.write().unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let signature = git2::Signature::now("Test", "test@example.com").unwrap();
    let commit_id = repo
        .commit(Some("HEAD"), &signature, &signature, "initial", &tree, &[])
        .unwrap();
    let commit = repo.find_commit(commit_id).unwrap();
    for branch in extra_branches {
        repo.branch(branch, &commit, false).unwrap();
    }
    path
}

#[test]
fn branch_lists_local_branches_per_repo_and_highlights_head() {
    let fixture = Fixture::new();
    create_repo_with_branches(&fixture.0, "beta", &["feature", "dev"]);
    create_repo_with_branches(&fixture.0, "alpha", &[]);
    // Repo with no commits yet has no local branches.
    git2::Repository::init(fixture.0.join("empty")).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_repo-set"))
        .current_dir(&fixture.0)
        .arg("branch")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(stdout, "alpha: main\nbeta: dev feature main\nempty:\n");

    let output = Command::new(env!("CARGO_BIN_EXE_repo-set"))
        .current_dir(&fixture.0)
        .env("CLICOLOR_FORCE", "1")
        .env_remove("NO_COLOR")
        .arg("branch")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        stdout,
        "\x1b[1malpha\x1b[0m: \x1b[32mmain\x1b[0m\n\x1b[1mbeta\x1b[0m: dev feature \x1b[32mmain\x1b[0m\n\x1b[1mempty\x1b[0m:\n"
    );
}

#[test]
fn branch_handles_detached_head() {
    let fixture = Fixture::new();
    let path = create_repo_with_branches(&fixture.0, "repo", &["topic"]);
    let repo = git2::Repository::open(&path).unwrap();
    let head_oid = repo.head().unwrap().target().unwrap();
    repo.set_head_detached(head_oid).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_repo-set"))
        .current_dir(&fixture.0)
        .env("CLICOLOR_FORCE", "1")
        .env_remove("NO_COLOR")
        .arg("branch")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(stdout, "\x1b[1mrepo\x1b[0m: main topic\n");
}

#[test]
fn branch_show_current_prints_only_checked_out_branch() {
    let fixture = Fixture::new();
    create_repo_with_branches(&fixture.0, "alpha", &["dev"]);
    let beta_path = create_repo_with_branches(&fixture.0, "beta", &["feature/demo", "other"]);
    let beta = git2::Repository::open(&beta_path).unwrap();
    beta.set_head("refs/heads/feature/demo").unwrap();

    let zeta_path = create_repo_with_branches(&fixture.0, "zeta", &["dev"]);
    let zeta = git2::Repository::open(&zeta_path).unwrap();
    zeta.set_head("refs/heads/dev").unwrap();

    let detached_path = create_repo_with_branches(&fixture.0, "detached", &["topic"]);
    let detached = git2::Repository::open(&detached_path).unwrap();
    let head_oid = detached.head().unwrap().target().unwrap();
    detached.set_head_detached(head_oid).unwrap();

    // Unborn branch still has HEAD pointing at refs/heads/main.
    let mut opts = git2::RepositoryInitOptions::new();
    opts.initial_head("main");
    git2::Repository::init_opts(fixture.0.join("empty"), &opts).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_repo-set"))
        .current_dir(&fixture.0)
        .args(["branch", "--show-current"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        stdout,
        "detached:\nzeta: dev\nbeta: feature/demo\nalpha: main\nempty: main\n"
    );

    let output = Command::new(env!("CARGO_BIN_EXE_repo-set"))
        .current_dir(&fixture.0)
        .env("CLICOLOR_FORCE", "1")
        .env_remove("NO_COLOR")
        .args(["branch", "--show-current"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        stdout,
        "\x1b[1mdetached\x1b[0m:\n\x1b[1mzeta\x1b[0m: \x1b[32mdev\x1b[0m\n\x1b[1mbeta\x1b[0m: \x1b[32mfeature/demo\x1b[0m\n\x1b[1malpha\x1b[0m: \x1b[32mmain\x1b[0m\n\x1b[1mempty\x1b[0m: \x1b[32mmain\x1b[0m\n"
    );
}

fn commit_files(
    repo: &git2::Repository,
    ref_name: Option<&str>,
    parent: Option<&git2::Commit>,
    files: &[(&str, &str)],
    message: &str,
) -> git2::Oid {
    let mut tree_builder = match parent {
        Some(parent) => repo.treebuilder(Some(&parent.tree().unwrap())).unwrap(),
        None => repo.treebuilder(None).unwrap(),
    };
    for (name, content) in files {
        let blob = repo.blob(content.as_bytes()).unwrap();
        tree_builder.insert(name, blob, 0o100644).unwrap();
    }
    let tree = repo.find_tree(tree_builder.write().unwrap()).unwrap();
    let signature = git2::Signature::now("Test", "test@example.com").unwrap();
    let parents: Vec<&git2::Commit> = parent.into_iter().collect();
    repo.commit(ref_name, &signature, &signature, message, &tree, &parents)
        .unwrap()
}

#[test]
fn switch_switches_local_and_remote_branches_and_skips_missing() {
    let fixture = Fixture::new();

    // Local branch with distinct content.
    let local_path = create_repo_with_branches(&fixture.0, "local-only", &[]);
    let local_repo = git2::Repository::open(&local_path).unwrap();
    let main_commit = local_repo.head().unwrap().peel_to_commit().unwrap();
    let feature_oid = commit_files(
        &local_repo,
        Some("refs/heads/feature"),
        Some(&main_commit),
        &[("file", "local-feature")],
        "feature commit",
    );

    // Remote-only branch on origin.
    let remote_path = create_repo_with_branches(&fixture.0, "remote-only", &[]);
    let remote_repo = git2::Repository::open(&remote_path).unwrap();
    remote_repo.remote("origin", "unused").unwrap();
    let main_commit = remote_repo.head().unwrap().peel_to_commit().unwrap();
    let remote_feature_oid = commit_files(
        &remote_repo,
        None,
        Some(&main_commit),
        &[("file", "remote-feature")],
        "remote feature commit",
    );
    remote_repo
        .reference(
            "refs/remotes/origin/feature",
            remote_feature_oid,
            true,
            "remote branch",
        )
        .unwrap();

    // Repo without local or remote `feature`.
    let missing_path = create_repo_with_branches(&fixture.0, "missing", &[]);

    // Repo already checked out on `feature`.
    let already_path = create_repo_with_branches(&fixture.0, "already", &["feature"]);
    let already_repo = git2::Repository::open(&already_path).unwrap();
    already_repo.set_head("refs/heads/feature").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_repo-set"))
        .current_dir(&fixture.0)
        .args(["switch", "feature"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.contains("Failed"), "{stdout}");

    assert_eq!(local_repo.head().unwrap().shorthand().unwrap(), "feature");
    assert_eq!(local_repo.head().unwrap().target(), Some(feature_oid));
    assert_eq!(
        fs::read_to_string(local_path.join("file")).unwrap(),
        "local-feature"
    );

    assert_eq!(remote_repo.head().unwrap().shorthand().unwrap(), "feature");
    assert_eq!(
        remote_repo.head().unwrap().target(),
        Some(remote_feature_oid)
    );
    assert_eq!(
        fs::read_to_string(remote_path.join("file")).unwrap(),
        "remote-feature"
    );
    let tracked = remote_repo
        .find_branch("feature", git2::BranchType::Local)
        .unwrap()
        .upstream()
        .unwrap();
    assert_eq!(tracked.name().unwrap(), Some("origin/feature"));

    let missing_repo = git2::Repository::open(&missing_path).unwrap();
    assert_eq!(missing_repo.head().unwrap().shorthand().unwrap(), "main");
    assert!(
        missing_repo
            .find_branch("feature", git2::BranchType::Local)
            .is_err()
    );

    assert_eq!(already_repo.head().unwrap().shorthand().unwrap(), "feature");
}

#[test]
fn switch_protects_conflicting_changes_and_preserves_unrelated_changes() {
    let fixture = Fixture::new();

    // Conflicting change on a remote-only branch must not create the local branch.
    let conflict_path = create_repo_with_branches(&fixture.0, "conflict", &[]);
    let conflict_repo = git2::Repository::open(&conflict_path).unwrap();
    conflict_repo.remote("origin", "unused").unwrap();
    let main_commit = conflict_repo.head().unwrap().peel_to_commit().unwrap();
    let remote_oid = commit_files(
        &conflict_repo,
        None,
        Some(&main_commit),
        &[("file", "from-feature")],
        "feature commit",
    );
    conflict_repo
        .reference("refs/remotes/origin/feature", remote_oid, true, "remote")
        .unwrap();
    fs::write(conflict_path.join("file"), "local-edit").unwrap();

    // Non-conflicting change on an unchanged file is preserved across switch.
    let clean_path = create_repo_with_branches(&fixture.0, "clean", &[]);
    let clean_repo = git2::Repository::open(&clean_path).unwrap();
    let main_commit = clean_repo.head().unwrap().peel_to_commit().unwrap();
    commit_files(
        &clean_repo,
        Some("refs/heads/feature"),
        Some(&main_commit),
        &[("other", "new-file")],
        "add other",
    );
    fs::write(clean_path.join("file"), "kept-edit").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_repo-set"))
        .current_dir(&fixture.0)
        .args(["switch", "feature"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("Failed"), "{stdout}");
    assert!(stdout.contains("conflict"), "{stdout}");

    assert_eq!(conflict_repo.head().unwrap().shorthand().unwrap(), "main");
    assert!(
        conflict_repo
            .find_branch("feature", git2::BranchType::Local)
            .is_err()
    );
    assert_eq!(
        fs::read_to_string(conflict_path.join("file")).unwrap(),
        "local-edit"
    );

    assert_eq!(clean_repo.head().unwrap().shorthand().unwrap(), "feature");
    assert_eq!(
        fs::read_to_string(clean_path.join("file")).unwrap(),
        "kept-edit"
    );
    assert_eq!(
        fs::read_to_string(clean_path.join("other")).unwrap(),
        "new-file"
    );
}

#[test]
fn quiet_suppresses_stdout_and_reports_failures_to_stderr() {
    let fixture = Fixture::new();
    let repo = create_dirty_set(&fixture.0);

    let output = Command::new(env!("CARGO_BIN_EXE_repo-set"))
        .current_dir(&fixture.0)
        .args(["reset", "--hard", "-q"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    assert_eq!(
        fs::read_to_string(repo.join("tracked")).unwrap(),
        "original"
    );

    // Failures still appear on stderr while stdout stays empty.
    let output = Command::new(env!("CARGO_BIN_EXE_repo-set"))
        .current_dir(&fixture.0)
        .args(["reset", "--hard", "--quiet", "nonexistent-rev"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("Failed"), "{stderr}");
}
