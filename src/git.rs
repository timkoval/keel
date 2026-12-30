//! Git invocations for the claim path and the human merge.
//! Plan, implement, and review never commit the primary. The only primary
//! commit is `keel merge`, and the only primary reset is `git merge --abort`
//! after that merge conflicts. Callers pass the repo; this module does not pick one.

use std::ffi::OsStr;
use std::fs::File;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Mutex, MutexGuard};

use rusqlite::Connection;

use crate::db::{Error, Result};
use crate::state::{self, ConflictKind};

/// Review diffs kept on disk. The prompt carries `--stat` when this truncates.
pub(crate) const DIFF_CAP: usize = 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrimarySnapshot {
    pub head: String,
    pub branch: String,
    pub porcelain: String,
}

pub(crate) fn snapshot(repo: &Path) -> Result<PrimarySnapshot> {
    let head = rev_parse(repo, "HEAD")?;
    let branch = git_text(repo, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    let porcelain = git_text(repo, &["status", "--porcelain"])?;
    Ok(PrimarySnapshot {
        head,
        branch: branch.trim_end().to_string(),
        porcelain,
    })
}

/// The main checkout Claude asks to trust. `show-toplevel` on a linked worktree
/// is that worktree, not the repository the dialog names.
pub(crate) fn repository_root(repo: &Path) -> Result<PathBuf> {
    let common = git_text(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let common = PathBuf::from(common.trim());
    if common.file_name().and_then(|name| name.to_str()) == Some(".git") {
        if let Some(parent) = common.parent() {
            if parent != Path::new("") {
                return Ok(parent.to_path_buf());
            }
        }
    }
    let top = git_text(repo, &["rev-parse", "--show-toplevel"])?;
    let top = PathBuf::from(top.trim());
    if top.as_os_str().is_empty() {
        return Err(Error::Invalid("git toplevel is empty".into()));
    }
    Ok(top)
}

pub(crate) fn rev_parse(repo: &Path, rev: &str) -> Result<String> {
    check_rev(rev)?;
    let text = git_text(repo, &["rev-parse", "--verify", rev])?;
    let sha = text.trim();
    if sha.len() != 40 || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(Error::Invalid(format!(
            "rev {rev} did not resolve to a commit"
        )));
    }
    Ok(sha.to_string())
}

pub(crate) fn add_detached(repo: &Path, dest: &Path, rev: &str) -> Result<()> {
    check_rev(rev)?;
    let dest = path_arg(dest)?;
    git_ok(repo, &["worktree", "add", "--detach", dest, rev])?;
    Ok(())
}

pub(crate) fn add_branch(repo: &Path, dest: &Path, branch: &str, rev: &str) -> Result<()> {
    check_rev(branch)?;
    check_rev(rev)?;
    let dest = path_arg(dest)?;
    git_ok(repo, &["worktree", "add", "-b", branch, dest, rev])?;
    Ok(())
}

/// Attach a checkout to a branch that already exists. Does not create or delete it.
pub(crate) fn add_existing_branch(repo: &Path, dest: &Path, branch: &str) -> Result<()> {
    check_rev(branch)?;
    let dest = path_arg(dest)?;
    git_ok(repo, &["worktree", "add", dest, branch])?;
    Ok(())
}

/// Point `branch` at `rev`. The branch must not be checked out.
pub(crate) fn update_branch(repo: &Path, branch: &str, rev: &str) -> Result<()> {
    check_rev(branch)?;
    check_rev(rev)?;
    let spec = format!("refs/heads/{branch}");
    git_ok(repo, &["update-ref", &spec, rev])?;
    Ok(())
}

/// Fast-forward the checkout at `worktree` to `rev`. Refuses a non-fast-forward.
pub(crate) fn merge_ff_only(worktree: &Path, rev: &str) -> Result<()> {
    check_rev(rev)?;
    git_ok(worktree, &["merge", "--ff-only", rev])?;
    Ok(())
}

pub(crate) fn branch_exists(repo: &Path, branch: &str) -> Result<bool> {
    check_rev(branch)?;
    let spec = format!("refs/heads/{branch}");
    let output = git_cmd(repo, &["show-ref", "--verify", "--quiet", &spec])?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(git_failure(
            &["show-ref", "--verify", "--quiet", &spec],
            &output,
        )),
    }
}

/// Create `branch` at the default tip when that local branch is missing.
/// An existing branch is not moved, and the primary checkout is not changed.
/// The tip is `origin/main`, else `origin/master`, after a fetch. If the
/// fetch fails, the local `main`, then `master`, wins. `HEAD` is the last
/// resort. A target branch of `main` or `master` is refused.
pub(crate) fn ensure_local_branch(repo: &Path, branch: &str) -> Result<()> {
    check_rev(branch)?;
    if base_branch(branch) {
        return Err(Error::Invalid(
            "target branch must not be main or master".into(),
        ));
    }
    if branch_exists(repo, branch)? {
        return Ok(());
    }
    let up = upstream(repo)?;
    if branch == up.base {
        return Err(Error::Invalid(format!(
            "target branch must not be the base {branch}"
        )));
    }
    let fetched = fetch_base(repo, &up).is_ok();
    let tip = default_tip(repo, &up, fetched)?;
    git_ok(repo, &["branch", branch, &tip])?;
    Ok(())
}

fn default_tip(repo: &Path, up: &Upstream, fetched: bool) -> Result<String> {
    let tracked = format!("{}/{}", up.remote, up.base);
    let mut names: Vec<&str> = if fetched {
        vec![
            &tracked,
            &up.base,
            "origin/main",
            "origin/master",
            "main",
            "master",
        ]
    } else {
        vec![
            &up.base,
            "main",
            "master",
            &tracked,
            "origin/main",
            "origin/master",
        ]
    };
    names.dedup();
    for name in names {
        if let Ok(sha) = rev_parse(repo, name) {
            return Ok(sha);
        }
    }
    rev_parse(repo, "HEAD")
}

/// Where a feature branch is published: the remote, its GitHub slug, and the
/// base branch pull requests go into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Upstream {
    pub remote: String,
    pub slug: Option<String>,
    pub base: String,
}

/// The remote is git config `keel.remote`, else `origin` when it is on GitHub,
/// else the only GitHub remote, else `origin`. A repo whose `origin` is an
/// archived mirror and whose GitHub remote has another name still publishes.
pub(crate) fn publish_remote(repo: &Path) -> Result<(String, Option<String>)> {
    let names: Vec<String> = git_text(repo, &["remote"])
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect();
    let remote = match config_value(repo, "keel.remote") {
        Some(name) if names.contains(&name) => name,
        Some(name) => {
            return Err(Error::Invalid(format!(
                "keel.remote {name} is not a remote of this repo"
            )))
        }
        None => choose_remote(&names, |name| remote_url(repo, name)),
    };
    if remote.starts_with('-') || remote.contains(char::is_whitespace) {
        return Err(Error::Invalid(format!("remote name {remote} is not safe")));
    }
    let slug = remote_url(repo, &remote).and_then(|url| github_slug(&url));
    Ok((remote, slug))
}

fn choose_remote(names: &[String], url: impl Fn(&str) -> Option<String>) -> String {
    let on_github = |name: &str| url(name).and_then(|url| github_slug(&url)).is_some();
    if names.iter().any(|name| name == "origin") && on_github("origin") {
        return "origin".into();
    }
    let hub: Vec<&String> = names.iter().filter(|name| on_github(name)).collect();
    match hub.as_slice() {
        [only] => (*only).clone(),
        _ => "origin".into(),
    }
}

/// The base is git config `keel.base`, else `<remote>/HEAD`, else the GitHub
/// default branch (remembered as `<remote>/HEAD`), else `main`.
pub(crate) fn upstream(repo: &Path) -> Result<Upstream> {
    let (remote, slug) = publish_remote(repo)?;
    let base = pick_base(repo, &remote, slug.as_deref());
    Ok(Upstream { remote, slug, base })
}

fn pick_base(repo: &Path, remote: &str, slug: Option<&str>) -> String {
    if let Some(base) = config_value(repo, "keel.base").filter(|base| check_rev(base).is_ok()) {
        return base;
    }
    let head = format!("refs/remotes/{remote}/HEAD");
    if let Ok(target) = git_text(repo, &["symbolic-ref", "--quiet", &head]) {
        let prefix = format!("refs/remotes/{remote}/");
        if let Some(base) = target.trim().strip_prefix(&prefix) {
            if check_rev(base).is_ok() {
                return base.to_string();
            }
        }
    }
    if let Some(slug) = slug {
        let args: Vec<String> = [
            "repo",
            "view",
            slug,
            "--json",
            "defaultBranchRef",
            "--jq",
            ".defaultBranchRef.name",
        ]
        .iter()
        .map(|arg| arg.to_string())
        .collect();
        if let Ok(name) = gh_text(repo, Path::new("gh"), &args) {
            let name = name.trim();
            if !name.is_empty() && check_rev(name).is_ok() {
                let _ = git_ok(
                    repo,
                    &[
                        "symbolic-ref",
                        &head,
                        &format!("refs/remotes/{remote}/{name}"),
                    ],
                );
                return name.to_string();
            }
        }
    }
    "main".into()
}

fn config_value(repo: &Path, key: &str) -> Option<String> {
    git_text(repo, &["config", "--get", key])
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty() && !value.starts_with('-'))
}

fn remote_url(repo: &Path, name: &str) -> Option<String> {
    git_text(repo, &["remote", "get-url", name])
        .ok()
        .map(|url| url.trim().to_string())
}

/// `git <args>` against the remote. When that fails and the remote is on
/// GitHub, once more against its https URL with gh's credentials and without
/// the global config, whose `insteadOf` turns https back into an ssh key that
/// may not reach the repo. `build` gets the remote name or the URL.
fn remote_git(
    repo: &Path,
    remote: &str,
    slug: Option<&str>,
    build: impl Fn(&str) -> Vec<String>,
) -> Result<Output> {
    let named = build(remote);
    let named: Vec<&str> = named.iter().map(String::as_str).collect();
    let err = match git_ok(repo, &named) {
        Ok(output) => return Ok(output),
        Err(err) => err,
    };
    let Some(slug) = slug else {
        return Err(err);
    };
    let url = format!("https://github.com/{slug}.git");
    let args = build(&url);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match git_https(repo, &args) {
        Ok(output) if output.status.success() => Ok(output),
        Ok(output) => Err(Error::Invalid(format!(
            "{err}; over https: {}",
            git_failure(&args, &output)
        ))),
        Err(second) => Err(Error::Invalid(format!("{err}; over https: {second}"))),
    }
}

fn git_https(repo: &Path, args: &[&str]) -> Result<Output> {
    let mut full = vec![
        "-c",
        "credential.helper=",
        "-c",
        "credential.helper=!gh auth git-credential",
    ];
    full.extend_from_slice(args);
    git_cmd_env(repo, &full, &[("GIT_CONFIG_GLOBAL", "/dev/null")])
}

/// `<remote>/<base>` brought up to date.
fn fetch_base(repo: &Path, up: &Upstream) -> Result<()> {
    let spec = format!("+refs/heads/{0}:refs/remotes/{1}/{0}", up.base, up.remote);
    remote_git(repo, &up.remote, up.slug.as_deref(), |target| {
        vec![
            "fetch".into(),
            "--no-tags".into(),
            target.into(),
            spec.clone(),
        ]
    })?;
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LinkedCheckout {
    pub head: String,
    /// `HEAD` when the checkout is detached.
    pub branch: String,
}

/// `Ok(None)` when `dest` is absent. An existing path that is not this repo's
/// checkout is an error: the caller must not delete it to force `worktree add`.
pub(crate) fn linked_checkout(repo: &Path, dest: &Path) -> Result<Option<LinkedCheckout>> {
    if !dest.exists() {
        return Ok(None);
    }
    let dest_common = git_text(
        dest,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .map_err(|_| {
        Error::Invalid(format!(
            "worktree path {} exists and is not a checkout of this repo",
            dest.display()
        ))
    })?;
    let repo_common = git_text(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    if !same_dir(dest_common.trim(), repo_common.trim())? {
        return Err(Error::Invalid(format!(
            "worktree path {} belongs to a different repository",
            dest.display()
        )));
    }
    let head = rev_parse(dest, "HEAD")?;
    let branch = git_text(dest, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    Ok(Some(LinkedCheckout {
        head,
        branch: branch.trim_end().to_string(),
    }))
}

fn same_dir(left: &str, right: &str) -> Result<bool> {
    let left = std::fs::canonicalize(left)?;
    let right = std::fs::canonicalize(right)?;
    Ok(left == right)
}

pub(crate) fn remove_worktree(repo: &Path, dest: &Path) -> Result<()> {
    // A release of a claim that never created the slot is still success.
    if !dest.exists() {
        return Ok(());
    }
    let dest = path_arg(dest)?;
    git_ok(repo, &["worktree", "remove", "--force", dest])?;
    Ok(())
}

pub(crate) fn delete_branch(repo: &Path, branch: &str) -> Result<()> {
    check_rev(branch)?;
    git_ok(repo, &["branch", "-D", branch])?;
    Ok(())
}

/// `git diff` exits 1 when the trees differ. That is a successful read.
pub(crate) fn diff_bytes(repo: &Path, base: &str, other: &str) -> Result<Vec<u8>> {
    check_rev(base)?;
    check_rev(other)?;
    git_diff(repo, &["diff", "--no-color", base, other])
}

pub(crate) fn diff_stat(repo: &Path, base: &str, other: &str) -> Result<String> {
    check_rev(base)?;
    check_rev(other)?;
    let bytes = git_diff(repo, &["diff", "--no-color", "--stat", base, other])?;
    String::from_utf8(bytes).map_err(|_| Error::Invalid("git diff --stat is not utf-8".into()))
}

fn check_rev(rev: &str) -> Result<()> {
    let ok = !rev.is_empty()
        && rev.len() <= 200
        && !rev.starts_with('-')
        && !rev.contains("..")
        && !rev.contains('@')
        && rev
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '/' || c == '_' || c == '-' || c == '.');
    if !ok {
        return Err(Error::Invalid(format!("ref {rev:?} is not a safe git rev")));
    }
    Ok(())
}

fn path_arg(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| Error::Invalid("path is not utf-8".into()))
}

fn git_text(repo: &Path, args: &[&str]) -> Result<String> {
    let output = git_ok(repo, args)?;
    String::from_utf8(output.stdout).map_err(|_| Error::Invalid("git output is not utf-8".into()))
}

fn git_ok(repo: &Path, args: &[&str]) -> Result<Output> {
    let output = git_cmd(repo, args)?;
    if output.status.success() {
        return Ok(output);
    }
    Err(git_failure(args, &output))
}

fn git_diff(repo: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = git_cmd(repo, args)?;
    match output.status.code() {
        Some(0 | 1) => Ok(output.stdout),
        _ => Err(git_failure(args, &output)),
    }
}

fn git_failure(args: &[&str], output: &Output) -> Error {
    let err = String::from_utf8_lossy(&output.stderr);
    let err = err.trim();
    Error::Invalid(format!("git {}: {err}", args.join(" ")))
}

fn git_cmd(repo: &Path, args: &[&str]) -> Result<Output> {
    git_cmd_env(repo, args, &[])
}

fn git_cmd_env(repo: &Path, args: &[&str], envs: &[(&str, &str)]) -> Result<Output> {
    let mut cmd = Command::new("git");
    // Hooks run before the primary snapshot. A post-checkout hook could move
    // that checkout. Color would also spend the review diff cap on ANSI.
    cmd.arg("--no-pager")
        .arg("-c")
        .arg("core.hooksPath=/dev/null")
        .arg("-c")
        .arg("color.ui=false")
        // A merge must not block the daemon on an editor.
        .arg("-c")
        .arg("core.editor=true")
        .arg("-C")
        .arg(repo);
    cmd.args(args.iter().copied().map(OsStr::new));
    // A parent GIT_DIR would make `-C` operate on the wrong repository.
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_PREFIX",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_COMMON_DIR",
    ] {
        cmd.env_remove(key);
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    for (key, value) in envs {
        cmd.env(key, value);
    }
    cmd.stdin(Stdio::null());
    cmd.output().map_err(Error::from)
}

const LOCK_EX: i32 = 2;
const LOCK_UN: i32 = 8;

extern "C" {
    fn flock(fd: i32, op: i32) -> i32;
}

/// Exclusive lock on the primary's common git dir for the whole merge.
/// Two items can share a checkout. The SQLite mutex only covers the row write.
struct GitLock {
    file: File,
}

impl Drop for GitLock {
    fn drop(&mut self) {
        unsafe { flock(self.file.as_raw_fd(), LOCK_UN) };
    }
}

pub(crate) enum MergeMode {
    Plain,
    Continue,
    Abort,
    /// Daemon merge. A dirty or wrong-branch checkout is left alone. The result
    /// lands on `target_branch` in a daemon worktree.
    Auto,
    AutoContinue,
}

pub(crate) struct MergeReport {
    pub id: String,
    pub state: String,
    pub merged_sha: Option<String>,
    pub integrate_sha: Option<String>,
    pub conflict_kind: Option<String>,
    pub worktree: PathBuf,
}

enum MergeResult {
    Clean,
    Conflict,
}

pub(crate) fn merge_local(
    db: &Mutex<Connection>,
    data_dir: &Path,
    work_root: &Path,
    item_id: &str,
    mode: MergeMode,
) -> Result<MergeReport> {
    if !crate::render::safe_id(item_id) {
        return Err(Error::Invalid("id is not a path segment".into()));
    }
    let (facts, _) = load_facts(db, item_id)?;
    gate(&facts.state, &mode)?;
    let locked = facts.repo.clone();
    // Held until this function returns, including the conflict paths.
    let _lock = lock_common(&locked)?;
    let (mut facts, leaves) = load_facts(db, item_id)?;
    gate(&facts.state, &mode)?;
    if facts.repo != locked {
        return Err(Error::Invalid("repo changed; retry merge".into()));
    }
    if facts.conflict_kind.as_deref() == Some("pr") {
        pr_conflict_mode(db, data_dir, work_root, item_id, &facts, mode)?;
        let worktree = crate::config::worktree_slot(data_dir, work_root, item_id, "pr");
        return report(db, item_id, worktree);
    }
    let branch = integrate_branch(item_id)?;
    let worktree = crate::config::worktree_slot(data_dir, work_root, item_id, "integrate");
    match mode {
        MergeMode::Abort => throw_integrate(db, item_id, &facts, &branch, &worktree)?,
        MergeMode::Continue => {
            continue_integrate(db, item_id, &mut facts, &leaves, &branch, &worktree)?;
            // The commit just stored finished one leaf. Later accepted leaves
            // still have to land before the primary merge.
            if !resume_leaves(db, item_id, &mut facts, &leaves, &branch, &worktree)? {
                primary_phase(db, item_id, &facts, &branch, &worktree)?;
            }
        }
        MergeMode::Plain => {
            if !resume_leaves(db, item_id, &mut facts, &leaves, &branch, &worktree)? {
                primary_phase(db, item_id, &facts, &branch, &worktree)?;
            }
        }
        MergeMode::Auto => {
            finish_auto(
                db, data_dir, work_root, item_id, &mut facts, &leaves, &branch, &worktree,
            )?;
        }
        MergeMode::AutoContinue => {
            continue_integrate(db, item_id, &mut facts, &leaves, &branch, &worktree)?;
            finish_auto(
                db, data_dir, work_root, item_id, &mut facts, &leaves, &branch, &worktree,
            )?;
        }
    }
    report(db, item_id, worktree)
}

/// Continue pushes the feature branch and returns the card to `merged`.
/// Abort drops an unfinished merge in the pull request worktree and returns
/// to `merged`. Neither path lands integrate or merges the GitHub pull request.
fn pr_conflict_mode(
    db: &Mutex<Connection>,
    data_dir: &Path,
    work_root: &Path,
    item_id: &str,
    facts: &state::MergeFacts,
    mode: MergeMode,
) -> Result<()> {
    let worktree = crate::config::worktree_slot(data_dir, work_root, item_id, "pr");
    match mode {
        MergeMode::Abort => {
            abort_pr_worktree(&facts.repo, &worktree, &facts.target_branch)?;
            let mut conn = lock_db(db)?;
            state::merge_abort(&mut conn, item_id)
        }
        MergeMode::Continue | MergeMode::AutoContinue => {
            if base_branch(&facts.target_branch) {
                return Err(Error::Invalid(format!(
                    "{} is the pull request base",
                    facts.target_branch
                )));
            }
            match pr_tree(&facts.repo, &worktree, &facts.target_branch)? {
                PrTree::Open => Err(Error::Invalid("unmerged paths".into())),
                PrTree::Ready(sha) => {
                    push_feature_branch(&facts.repo, &facts.target_branch)?;
                    let mut conn = lock_db(db)?;
                    state::merge_continue(&mut conn, item_id, &sha)
                }
            }
        }
        MergeMode::Plain | MergeMode::Auto => Err(Error::Invalid(
            "a pull request conflict is not a local leaf merge".into(),
        )),
    }
}

fn throw_integrate(
    db: &Mutex<Connection>,
    item_id: &str,
    facts: &state::MergeFacts,
    branch: &str,
    worktree: &Path,
) -> Result<()> {
    // Reset the integrate checkout only. The primary is not a worktree we move.
    if let Some(found) = linked_checkout(&facts.repo, worktree)? {
        if found.branch != branch {
            return Err(Error::Invalid(format!(
                "integrate worktree is on {}, not {branch}",
                found.branch
            )));
        }
        git_ok(worktree, &["reset", "--hard", &facts.base_sha])?;
        let head = rev_parse(worktree, "HEAD")?;
        if head != facts.base_sha {
            return Err(Error::Invalid(
                "integrate worktree did not reset to base_sha".into(),
            ));
        }
    } else if branch_exists(&facts.repo, branch)? {
        let spec = format!("refs/heads/{branch}");
        git_ok(&facts.repo, &["update-ref", &spec, &facts.base_sha])?;
    }
    let mut conn = lock_db(db)?;
    state::merge_abort(&mut conn, item_id)
}

fn continue_integrate(
    db: &Mutex<Connection>,
    item_id: &str,
    facts: &mut state::MergeFacts,
    leaves: &[state::MergeLeaf],
    branch: &str,
    worktree: &Path,
) -> Result<()> {
    let Some(found) = linked_checkout(&facts.repo, worktree)? else {
        return Err(Error::Invalid(format!(
            "integrate worktree is missing: {}",
            worktree.display()
        )));
    };
    if found.branch != branch {
        return Err(Error::Invalid(format!(
            "integrate worktree is on {}, not {branch}",
            found.branch
        )));
    }
    if unmerged(worktree)? {
        return Err(Error::Invalid(format!(
            "unmerged paths in {}",
            worktree.display()
        )));
    }
    if merge_head(worktree)? || cherry_pick_head(worktree)? {
        // The index is resolved. Finish that merge; do not require the human to commit.
        git_ok(worktree, &["commit", "--no-edit"])?;
        let head = rev_parse(worktree, "HEAD")?;
        // The resolved leaf is not an ancestor of this commit: cherry-pick
        // writes a new one. Record its ord or the next pass applies it again.
        let ord = leaves.iter().find_map(|leaf| {
            let pending = facts
                .integrate_ord
                .map(|done| leaf.ord > done)
                .unwrap_or(true);
            (pending && leaf.has_commit()).then_some(leaf.ord)
        });
        store_integrate(db, item_id, facts, &head, ord)?;
        return Ok(());
    }
    let _ = restore_local_noise(worktree);
    let porcelain = git_text(worktree, &["status", "--porcelain"])?;
    if !porcelain.trim().is_empty() {
        return Err(Error::Invalid("integrate worktree is dirty".into()));
    }
    let anchor = facts
        .integrate_sha
        .clone()
        .unwrap_or_else(|| facts.base_sha.clone());
    let head = rev_parse(worktree, "HEAD")?;
    if head == anchor {
        // Only when the human aborted the leaf merge in place: HEAD is still the
        // pre-resolution sha and conflict_kind is still integrate. A recorded
        // resolution clears conflict_kind, so a later primary pre-check failure
        // stays retryable instead of demanding --abort.
        if facts.conflict_kind.as_deref() == Some("integrate") {
            return Err(Error::Invalid(
                "integrate HEAD did not move; run keel merge --abort".into(),
            ));
        }
        return Ok(());
    }
    if !is_ancestor(worktree, &anchor, "HEAD")? {
        return Err(Error::Invalid(
            "integrate HEAD is not a descendant of integrate_sha".into(),
        ));
    }
    store_integrate(db, item_id, facts, &head, None)
}

/// `Ok(true)` when a leaf conflict is now the human's to finish.
fn resume_leaves(
    db: &Mutex<Connection>,
    item_id: &str,
    facts: &mut state::MergeFacts,
    leaves: &[state::MergeLeaf],
    branch: &str,
    worktree: &Path,
) -> Result<bool> {
    if leaves.is_empty() && facts.integrate_sha.is_none() {
        return Err(Error::Invalid("no accepted leaves to merge".into()));
    }
    let pending: Vec<&state::MergeLeaf> = leaves
        .iter()
        .filter(|leaf| {
            facts
                .integrate_ord
                .map(|done| leaf.ord > done)
                .unwrap_or(true)
        })
        .collect();
    for leaf in &pending {
        // Findings, manual, and a code leaf that reported no change are not
        // commits. Recording the ord still lets a later cleanup drop the worktree.
        if !leaf.has_commit() {
            continue;
        }
        if leaf.branch.as_deref().unwrap_or("").is_empty() {
            return Err(Error::Invalid(format!("job {} has no branch", leaf.id)));
        }
    }
    let expected = facts
        .integrate_sha
        .clone()
        .unwrap_or_else(|| facts.base_sha.clone());
    ensure_integrate(&facts.repo, worktree, branch, &expected)?;
    if merge_head(worktree)? || cherry_pick_head(worktree)? || unmerged(worktree)? {
        // A crash between the conflict and the row write. Do not start another merge.
        mark_conflict(db, item_id, ConflictKind::Integrate)?;
        return Ok(true);
    }
    let _ = restore_local_noise(worktree);
    let porcelain = git_text(worktree, &["status", "--porcelain"])?;
    if !porcelain.trim().is_empty() {
        return Err(Error::Invalid("integrate worktree is dirty".into()));
    }
    for leaf in pending {
        if !leaf.has_commit() {
            let head = rev_parse(worktree, "HEAD")?;
            store_integrate(db, item_id, facts, &head, Some(leaf.ord))?;
            continue;
        }
        let leaf_branch = leaf.branch.as_deref().unwrap_or("");
        // Cherry-pick the job's own commits. A merge commit would be
        // `Merge branch 'keel/…'`, which a commit check rejects.
        match replay_branch(worktree, leaf_branch)? {
            MergeResult::Clean => {
                let head = rev_parse(worktree, "HEAD")?;
                // Record before the next leaf so a crash cannot merge this ord twice.
                store_integrate(db, item_id, facts, &head, Some(leaf.ord))?;
            }
            MergeResult::Conflict => {
                mark_conflict(db, item_id, ConflictKind::Integrate)?;
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[derive(Debug)]
enum AutoLand {
    Here,
    Aside,
    Wait(String),
}

/// Leave the human checkout alone unless it is already the target branch and
/// has no tracked edits. Otherwise land on that branch in a daemon worktree.
fn auto_land(
    repo: &Path,
    data_dir: &Path,
    work_root: &Path,
    facts: &state::MergeFacts,
) -> Result<AutoLand> {
    let snap = snapshot(repo)?;
    if snap.branch == facts.target_branch {
        let _ = restore_local_noise(repo);
        let snap = snapshot(repo)?;
        if tracked_dirty(&snap.porcelain) {
            return Ok(AutoLand::Wait("primary checkout is dirty".into()));
        }
        if !is_ancestor(repo, &facts.base_sha, "HEAD")? {
            return Ok(AutoLand::Wait(
                "base_sha is not an ancestor of primary HEAD".into(),
            ));
        }
        return Ok(AutoLand::Here);
    }
    if !branch_exists(repo, &facts.target_branch)? {
        return Ok(AutoLand::Wait(format!(
            "target branch {} does not exist",
            facts.target_branch
        )));
    }
    if let Some(holding) = worktree_holding(repo, &facts.target_branch)? {
        if keel_land(&holding, data_dir, work_root) {
            // A crash after ensure_land leaves the target checked out here.
            // The next item cannot land until that checkout is gone.
            remove_worktree(repo, &holding)?;
        } else {
            return Ok(AutoLand::Wait(format!(
                "target branch {} is checked out at {}",
                facts.target_branch,
                holding.display()
            )));
        }
    }
    if !is_ancestor(repo, &facts.base_sha, &facts.target_branch)? {
        return Ok(AutoLand::Wait(format!(
            "base_sha is not an ancestor of {}",
            facts.target_branch
        )));
    }
    Ok(AutoLand::Aside)
}

fn tracked_dirty(porcelain: &str) -> bool {
    porcelain
        .lines()
        .any(|line| !line.is_empty() && !line.starts_with("?? "))
}

fn worktree_holding(repo: &Path, branch: &str) -> Result<Option<PathBuf>> {
    let text = git_text(repo, &["worktree", "list", "--porcelain"])?;
    let want = format!("branch refs/heads/{branch}");
    let mut current: Option<PathBuf> = None;
    for line in text.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            current = Some(PathBuf::from(path));
        } else if line == want {
            return Ok(current);
        }
    }
    Ok(None)
}

/// Keel's own `worktrees/<item>/land` checkout, not a checkout the human made.
fn keel_land(path: &Path, data_dir: &Path, work_root: &Path) -> bool {
    let Ok(path) = path.canonicalize() else {
        return false;
    };
    if path.file_name().and_then(|name| name.to_str()) != Some("land") {
        return false;
    }
    crate::config::worktree_roots(data_dir, work_root)
        .iter()
        .any(|root| {
            root.canonicalize()
                .map(|root| path.starts_with(root))
                .unwrap_or(false)
        })
}

fn finish_auto(
    db: &Mutex<Connection>,
    data_dir: &Path,
    work_root: &Path,
    item_id: &str,
    facts: &mut state::MergeFacts,
    leaves: &[state::MergeLeaf],
    branch: &str,
    worktree: &Path,
) -> Result<()> {
    // A refused landing must not build integrate. That would move updated_at
    // and let a later item cut in front.
    let land = auto_land(&facts.repo, data_dir, work_root, facts)?;
    if let AutoLand::Wait(reason) = &land {
        // The sweep retries this. The board reads the event; the log line stays.
        if let Ok(mut conn) = lock_db(db) {
            let _ = state::note_merge_wait(&mut conn, item_id, reason);
        }
        return Err(Error::Invalid(reason.clone()));
    }
    if resume_leaves(db, item_id, facts, leaves, branch, worktree)? {
        return Ok(());
    }
    match land {
        AutoLand::Here => merge_into(db, item_id, facts, branch, worktree, &facts.repo),
        AutoLand::Aside => aside_phase(db, data_dir, work_root, item_id, facts, branch, worktree),
        AutoLand::Wait(_) => unreachable!("wait returned above"),
    }
}

fn aside_phase(
    db: &Mutex<Connection>,
    data_dir: &Path,
    work_root: &Path,
    item_id: &str,
    facts: &state::MergeFacts,
    branch: &str,
    worktree: &Path,
) -> Result<()> {
    let repo = &facts.repo;
    let land = crate::config::worktree_slot(data_dir, work_root, item_id, "land");
    ensure_land(repo, &land, &facts.target_branch)?;
    let merged = merge_into(db, item_id, facts, branch, worktree, &land);
    remove_worktree(repo, &land)?;
    merged
}

fn ensure_land(repo: &Path, land: &Path, target_branch: &str) -> Result<()> {
    if linked_checkout(repo, land)?.is_some() {
        remove_worktree(repo, land)?;
    }
    if let Some(parent) = land.parent() {
        std::fs::create_dir_all(parent)?;
    }
    add_existing_branch(repo, land, target_branch)
}

fn primary_phase(
    db: &Mutex<Connection>,
    item_id: &str,
    facts: &state::MergeFacts,
    branch: &str,
    worktree: &Path,
) -> Result<()> {
    let repo = &facts.repo;
    if let Some(reason) = primary_block(repo, &facts.target_branch, &facts.base_sha)? {
        return Err(Error::Invalid(reason));
    }
    merge_into(db, item_id, facts, branch, worktree, repo)
}

fn merge_into(
    db: &Mutex<Connection>,
    item_id: &str,
    facts: &state::MergeFacts,
    branch: &str,
    worktree: &Path,
    dest: &Path,
) -> Result<()> {
    // One retry. A second conflict stops; this command does not loop.
    for attempt in 0..2 {
        if !integrate_ready(worktree)? {
            return Err(Error::Invalid("integrate worktree is not clean".into()));
        }
        if !primary_clean(dest)? {
            return Err(Error::Invalid("merge checkout is dirty".into()));
        }
        match merge_ref(dest, branch, true)? {
            MergeResult::Clean => {
                let sha = rev_parse(dest, "HEAD")?;
                finish_merged(db, &facts.repo, item_id, &sha)?;
                return Ok(());
            }
            MergeResult::Conflict => {
                git_ok(dest, &["merge", "--abort"])?;
                if !primary_clean(dest)? {
                    return Err(Error::Invalid(
                        "merge checkout was not clean after merge --abort".into(),
                    ));
                }
                if attempt == 1 {
                    mark_conflict(db, item_id, ConflictKind::Primary)?;
                    return Ok(());
                }
                let head = rev_parse(dest, "HEAD")?;
                match merge_ref(worktree, &head, false)? {
                    MergeResult::Clean => {
                        let sha = rev_parse(worktree, "HEAD")?;
                        store_sha(db, item_id, &sha, None)?;
                    }
                    MergeResult::Conflict => {
                        mark_conflict(db, item_id, ConflictKind::Primary)?;
                        return Ok(());
                    }
                }
            }
        }
    }
    Ok(())
}

fn finish_merged(db: &Mutex<Connection>, repo: &Path, item_id: &str, sha: &str) -> Result<()> {
    let (recorded, jobs) = {
        let mut conn = lock_db(db)?;
        let (facts, _) = state::merge_facts(&mut conn, item_id)?;
        let jobs = state::job_checkouts(&conn, item_id)?;
        // The row is merged before any worktree is removed. Deleting a checkout
        // is not what makes the merge true.
        let recorded = facts.integrate_ord;
        if facts.state == "merge_conflict" {
            state::merge_continue(&mut conn, item_id, &sha)?;
        } else {
            state::merge_item(&mut conn, item_id, &sha)?;
        }
        (recorded, jobs)
    };
    for job in jobs {
        // An ord past the last recorded leaf was never merged. Keep that branch.
        if recorded.map(|done| job.ord > done).unwrap_or(true) {
            continue;
        }
        if let Some(path) = job.worktree.as_ref().filter(|path| path.exists()) {
            remove_worktree(repo, path)?;
        }
        if let Some(branch) = job.branch.as_deref().filter(|branch| !branch.is_empty()) {
            if branch_exists(repo, branch)? {
                delete_branch(repo, branch)?;
            }
        }
    }
    Ok(())
}

fn ensure_integrate(repo: &Path, worktree: &Path, branch: &str, expected: &str) -> Result<()> {
    if let Some(found) = linked_checkout(repo, worktree)? {
        if found.branch != branch {
            return Err(Error::Invalid(format!(
                "integrate worktree is on {}, not {branch}",
                found.branch
            )));
        }
        // A plain merge does not adopt a commit the human made on the side.
        if found.head != expected {
            return Err(Error::Invalid(format!(
                "integrate HEAD {} does not match {expected}",
                found.head
            )));
        }
        return Ok(());
    }
    if branch_exists(repo, branch)? {
        let head = rev_parse(repo, branch)?;
        if head != expected {
            return Err(Error::Invalid(format!(
                "integrate ref {head} does not match {expected}"
            )));
        }
        add_existing_branch(repo, worktree, branch)?;
        return Ok(());
    }
    if let Some(parent) = worktree.parent() {
        std::fs::create_dir_all(parent)?;
    }
    add_branch(repo, worktree, branch, expected)
}

fn primary_block(repo: &Path, target_branch: &str, base_sha: &str) -> Result<Option<String>> {
    let snap = snapshot(repo)?;
    if !snap.porcelain.trim().is_empty() {
        return Ok(Some("primary checkout is dirty".into()));
    }
    if snap.branch != target_branch {
        return Ok(Some(format!(
            "primary branch is {}, not {target_branch}",
            snap.branch
        )));
    }
    if !is_ancestor(repo, base_sha, "HEAD")? {
        return Ok(Some("base_sha is not an ancestor of primary HEAD".into()));
    }
    Ok(None)
}

fn primary_clean(repo: &Path) -> Result<bool> {
    if merge_head(repo)? || unmerged(repo)? {
        return Ok(false);
    }
    let porcelain = git_text(repo, &["status", "--porcelain"])?;
    Ok(!tracked_dirty(&porcelain))
}

fn integrate_ready(worktree: &Path) -> Result<bool> {
    if !worktree.exists() || merge_head(worktree)? || unmerged(worktree)? {
        return Ok(false);
    }
    let porcelain = git_text(worktree, &["status", "--porcelain"])?;
    Ok(porcelain.trim().is_empty())
}

/// Replay commits that are on `branch` and not on HEAD, oldest first.
/// A commit whose parent is already HEAD is kept as that commit.
fn replay_branch(worktree: &Path, branch: &str) -> Result<MergeResult> {
    check_rev(branch)?;
    let start = rev_parse(worktree, "HEAD")?;
    // A job that merged a sibling's branch to pick up its fix ends in a merge
    // commit, and the sibling's commits may already be here as copies. Replay
    // only the job's own changes: skip merges and patches HEAD already has.
    let range = format!("HEAD...{branch}");
    let listed = git_text(
        worktree,
        &[
            "rev-list",
            "--reverse",
            "--right-only",
            "--cherry-pick",
            "--no-merges",
            &range,
        ],
    )?;
    for sha in listed.lines() {
        let sha = sha.trim();
        if sha.is_empty() {
            continue;
        }
        let output = git_cmd(worktree, &["cherry-pick", "--ff", sha])?;
        if output.status.success() {
            continue;
        }
        if cherry_pick_head(worktree)? || unmerged(worktree)? {
            return Ok(MergeResult::Conflict);
        }
        // Not a conflict: put HEAD back so the recorded integrate sha still
        // matches and the next attempt starts from the same place.
        let failure = git_failure(&["cherry-pick", "--ff", sha], &output);
        let _ = git_cmd(worktree, &["cherry-pick", "--abort"]);
        git_ok(worktree, &["reset", "--hard", &start])?;
        return Err(failure);
    }
    Ok(MergeResult::Clean)
}

fn merge_ref(repo: &Path, rev: &str, no_ff: bool) -> Result<MergeResult> {
    check_rev(rev)?;
    let mut args = vec!["merge", "--no-edit"];
    if no_ff {
        args.push("--no-ff");
    }
    args.push(rev);
    let output = git_cmd(repo, &args)?;
    if output.status.success() {
        return Ok(MergeResult::Clean);
    }
    // A content conflict leaves MERGE_HEAD. Anything else must not look like one.
    if merge_head(repo)? || unmerged(repo)? {
        return Ok(MergeResult::Conflict);
    }
    Err(git_failure(&args, &output))
}

fn store_integrate(
    db: &Mutex<Connection>,
    item_id: &str,
    facts: &mut state::MergeFacts,
    sha: &str,
    ord: Option<i64>,
) -> Result<()> {
    store_sha(db, item_id, sha, ord)?;
    facts.integrate_sha = Some(sha.to_string());
    facts.conflict_kind = None;
    if let Some(ord) = ord {
        facts.integrate_ord = Some(ord);
    }
    Ok(())
}

fn store_sha(db: &Mutex<Connection>, item_id: &str, sha: &str, ord: Option<i64>) -> Result<()> {
    let mut conn = lock_db(db)?;
    state::record_integrate(&mut conn, item_id, sha, ord)
}

fn mark_conflict(db: &Mutex<Connection>, item_id: &str, kind: ConflictKind) -> Result<()> {
    let mut conn = lock_db(db)?;
    state::mark_merge_conflict(&mut conn, item_id, kind)
}

fn report(db: &Mutex<Connection>, item_id: &str, worktree: PathBuf) -> Result<MergeReport> {
    let mut conn = lock_db(db)?;
    let (facts, _) = state::merge_facts(&mut conn, item_id)?;
    Ok(MergeReport {
        id: item_id.to_string(),
        state: facts.state,
        merged_sha: facts.merged_sha,
        integrate_sha: facts.integrate_sha,
        conflict_kind: facts.conflict_kind,
        worktree,
    })
}

fn load_facts(
    db: &Mutex<Connection>,
    item_id: &str,
) -> Result<(state::MergeFacts, Vec<state::MergeLeaf>)> {
    let mut conn = lock_db(db)?;
    state::merge_facts(&mut conn, item_id)
}

fn gate(state: &str, mode: &MergeMode) -> Result<()> {
    let message = match mode {
        MergeMode::Plain | MergeMode::Auto if state != "awaiting_merge" => {
            "merge requires awaiting_merge"
        }
        MergeMode::Continue | MergeMode::AutoContinue if state != "merge_conflict" => {
            "merge --continue requires merge_conflict"
        }
        MergeMode::Abort if state != "merge_conflict" => "merge --abort requires merge_conflict",
        _ => return Ok(()),
    };
    Err(Error::Conflict {
        state: state.to_string(),
        message: message.to_string(),
    })
}

fn integrate_branch(item_id: &str) -> Result<String> {
    let branch = format!("keel/{item_id}/integrate");
    check_rev(&branch)?;
    Ok(branch)
}

fn lock_common(repo: &Path) -> Result<GitLock> {
    let dir = git_text(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let dir = dir.trim();
    if dir.is_empty() {
        return Err(Error::Invalid("git common dir is empty".into()));
    }
    let file = File::open(dir)?;
    let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX) };
    if rc != 0 {
        return Err(Error::Io(std::io::Error::last_os_error()));
    }
    Ok(GitLock { file })
}

fn lock_db(db: &Mutex<Connection>) -> Result<MutexGuard<'_, Connection>> {
    db.lock()
        .map_err(|_| Error::Invalid("database lock poisoned".into()))
}

pub(crate) fn is_ancestor(repo: &Path, ancestor: &str, descendant: &str) -> Result<bool> {
    check_rev(ancestor)?;
    check_rev(descendant)?;
    let output = git_cmd(repo, &["merge-base", "--is-ancestor", ancestor, descendant])?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(git_failure(
            &["merge-base", "--is-ancestor", ancestor, descendant],
            &output,
        )),
    }
}

/// How many first-parent commits doctor will read. A `--merges` walk with no
/// cap still traverses the whole history when merges are rare, and `keel doctor`
/// has to return inside its request budget.
pub(crate) const FIRST_PARENT_WALK: usize = 128;

pub(crate) struct FirstParentCommit {
    pub sha: String,
    pub parents: Vec<String>,
    pub message: String,
}

/// First-parent commits from `HEAD`, newest first, at most [`FIRST_PARENT_WALK`].
/// Read-only. The message is the raw subject and body (`%B`).
pub(crate) fn first_parent_commits(repo: &Path) -> Result<Vec<FirstParentCommit>> {
    let limit = FIRST_PARENT_WALK.to_string();
    let text = git_text(
        repo,
        &[
            "log",
            "-n",
            &limit,
            "--first-parent",
            "--format=%H%x1f%P%x1f%B%x1e",
        ],
    )?;
    let mut out = Vec::new();
    for record in text.split('\u{1e}') {
        let record = record.trim();
        if record.is_empty() {
            continue;
        }
        let mut parts = record.splitn(3, '\u{1f}');
        let sha = parts.next().unwrap_or("").trim();
        let parents = parts.next().unwrap_or("");
        let message = parts.next().unwrap_or("").trim_end_matches(['\n', '\r']);
        if sha.len() != 40 || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        let parents = parents
            .split_whitespace()
            .filter(|sha| sha.len() == 40 && sha.chars().all(|c| c.is_ascii_hexdigit()))
            .map(str::to_string)
            .collect();
        out.push(FirstParentCommit {
            sha: sha.to_string(),
            parents,
            message: message.to_string(),
        });
    }
    Ok(out)
}

pub(crate) fn conflicts_open(repo: &Path) -> Result<bool> {
    Ok(merge_head(repo)? || unmerged(repo)?)
}

fn unmerged(repo: &Path) -> Result<bool> {
    let text = git_text(repo, &["ls-files", "--unmerged"])?;
    Ok(!text.trim().is_empty())
}

/// Tooling rewrites these tracked paths with machine paths. They are not the job.
const LOCAL_NOISE: &[&str] = &["android/local.properties"];

/// Restore `LOCAL_NOISE` when those paths are the only uncommitted changes.
/// A real edit is left untouched. `Ok(true)` means at least one path was restored.
pub(crate) fn restore_local_noise(repo: &Path) -> Result<bool> {
    let snap = snapshot(repo)?;
    let Some(paths) = only_local_noise(&snap.porcelain) else {
        return Ok(false);
    };
    if paths.is_empty() {
        return Ok(false);
    }
    for (path, untracked) in &paths {
        if *untracked {
            let full = repo.join(path);
            if full.is_file() {
                std::fs::remove_file(&full)
                    .map_err(|err| Error::Invalid(format!("failed to remove {path}: {err}")))?;
            }
        } else {
            git_ok(repo, &["checkout", "HEAD", "--", path])?;
        }
    }
    Ok(true)
}

/// `Some` when every porcelain line is local noise. `None` when any other path is dirty.
fn only_local_noise(porcelain: &str) -> Option<Vec<(String, bool)>> {
    let mut paths = Vec::new();
    for line in porcelain.lines() {
        if line.is_empty() {
            continue;
        }
        let (path, untracked) = noise_line(line)?;
        paths.push((path, untracked));
    }
    Some(paths)
}

fn noise_line(line: &str) -> Option<(String, bool)> {
    let bytes = line.as_bytes();
    if bytes.len() < 4 || bytes[2] != b' ' {
        return None;
    }
    let untracked = &line[..2] == "??";
    let path = &line[3..];
    if path.starts_with('"') || path.contains(" -> ") || path.contains('\n') {
        return None;
    }
    if !LOCAL_NOISE.contains(&path) {
        return None;
    }
    Some((path.to_string(), untracked))
}

/// `true` when `<remote>/<branch>` is missing or is not this commit.
/// A missing remote-tracking ref asks the remote once. The same commit is
/// remembered locally so the next pass does not call the network.
pub(crate) fn branch_needs_push(repo: &Path, branch: &str) -> Result<bool> {
    check_rev(branch)?;
    let local = rev_parse(repo, branch)?;
    let (remote, slug) = publish_remote(repo)?;
    if let Ok(tip) = rev_parse(repo, &format!("{remote}/{branch}")) {
        return Ok(tip != local);
    }
    match remote_tip(repo, &remote, slug.as_deref(), branch)? {
        Some(tip) if tip == local => {
            remember_remote(repo, &remote, branch, &tip)?;
            Ok(false)
        }
        Some(_) | None => Ok(true),
    }
}

fn remote_tip(
    repo: &Path,
    remote: &str,
    slug: Option<&str>,
    branch: &str,
) -> Result<Option<String>> {
    check_rev(branch)?;
    let output = remote_git(repo, remote, slug, |target| {
        vec![
            "ls-remote".into(),
            "--heads".into(),
            target.into(),
            branch.into(),
        ]
    })?;
    let text = String::from_utf8(output.stdout)
        .map_err(|_| Error::Invalid("git output is not utf-8".into()))?;
    let want = format!("refs/heads/{branch}");
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(sha) = parts.next() else {
            continue;
        };
        if parts.next() == Some(want.as_str()) && is_sha(sha) {
            return Ok(Some(sha.to_string()));
        }
    }
    Ok(None)
}

fn is_sha(sha: &str) -> bool {
    sha.len() == 40 && sha.chars().all(|c| c.is_ascii_hexdigit())
}

fn remember_remote(repo: &Path, remote: &str, branch: &str, sha: &str) -> Result<()> {
    check_rev(branch)?;
    if !is_sha(sha) {
        return Err(Error::Invalid("remote tip is not a sha".into()));
    }
    git_ok(
        repo,
        &[
            "update-ref",
            &format!("refs/remotes/{remote}/{branch}"),
            sha,
        ],
    )?;
    Ok(())
}

#[derive(Debug)]
pub(crate) enum PrMergeable {
    Conflicting,
    Clear,
    Unknown,
    Closed,
}

#[derive(Debug)]
pub(crate) enum PrMergeStart {
    /// `origin/main` is in the feature branch. Nothing for an agent to do.
    Clean { sha: String },
    /// The pull request worktree has the merge in progress.
    Conflict,
}

#[derive(Debug)]
pub(crate) enum PrTree {
    Open,
    Ready(String),
}

/// `gh pr view --json mergeable,state`. `OPEN` plus `CONFLICTING` is the only
/// reason to start a resolver.
pub(crate) fn classify_pr_view(text: &str) -> Result<PrMergeable> {
    let value: serde_json::Value = serde_json::from_str(text.trim())
        .map_err(|err| Error::Invalid(format!("gh pr view is not JSON: {err}")))?;
    let state = value.get("state").and_then(|v| v.as_str()).unwrap_or("");
    if !state.eq_ignore_ascii_case("OPEN") {
        return Ok(PrMergeable::Closed);
    }
    match value
        .get("mergeable")
        .and_then(|v| v.as_str())
        .unwrap_or("")
    {
        "CONFLICTING" => Ok(PrMergeable::Conflicting),
        "MERGEABLE" => Ok(PrMergeable::Clear),
        _ => Ok(PrMergeable::Unknown),
    }
}

pub(crate) fn pr_mergeable(repo: &Path, url: &str) -> Result<PrMergeable> {
    if !crate::state::https_url(url) || url.starts_with('-') {
        return Err(Error::Invalid("pull request url is not https".into()));
    }
    let args = pr_args(repo, &["pr", "view", url, "--json", "mergeable,state"])?;
    let text = gh_text(repo, Path::new("gh"), &args)?;
    classify_pr_view(&text)
}

/// `gh pr view --json state,mergedAt,mergeCommit`. Anything but `MERGED` or
/// `CLOSED` counts as open, so an unknown answer never closes a card.
/// The head branch of a pull request, read from GitHub with `gh`.
pub(crate) fn pr_head(repo: &Path, url: &str) -> Result<String> {
    if !crate::state::https_url(url) || !url.starts_with("https://github.com/") {
        return Err(Error::Invalid(
            "pull request url must be https://github.com/...".into(),
        ));
    }
    let args: Vec<String> = [
        "pr",
        "view",
        url,
        "--json",
        "headRefName",
        "--jq",
        ".headRefName",
    ]
    .iter()
    .map(|arg| arg.to_string())
    .collect();
    let head = gh_text(repo, Path::new("gh"), &args)?;
    Ok(head.trim().to_string())
}

pub(crate) fn classify_pr_remote(text: &str) -> Result<crate::state::PrRemote> {
    let value: serde_json::Value = serde_json::from_str(text.trim())
        .map_err(|err| Error::Invalid(format!("gh pr view is not JSON: {err}")))?;
    let state = value.get("state").and_then(|v| v.as_str()).unwrap_or("");
    if state.eq_ignore_ascii_case("MERGED") {
        let at = value
            .get("mergedAt")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let sha = value
            .get("mergeCommit")
            .and_then(|v| v.get("oid"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        return Ok(crate::state::PrRemote::Merged { at, sha });
    }
    if state.eq_ignore_ascii_case("CLOSED") {
        return Ok(crate::state::PrRemote::Closed);
    }
    Ok(crate::state::PrRemote::Open)
}

pub(crate) fn pr_remote(repo: &Path, url: &str) -> Result<crate::state::PrRemote> {
    if !crate::state::https_url(url) || url.starts_with('-') {
        return Err(Error::Invalid("pull request url is not https".into()));
    }
    let args = pr_args(
        repo,
        &["pr", "view", url, "--json", "state,mergedAt,mergeCommit"],
    )?;
    let text = gh_text(repo, Path::new("gh"), &args)?;
    classify_pr_remote(&text)
}

/// Fetch `<remote>/<base>` and merge it into `branch` in the `pr` worktree.
/// The primary checkout is not moved. A clean merge is not pushed here.
pub(crate) fn begin_pr_merge(
    data_dir: &Path,
    work_root: &Path,
    item_id: &str,
    repo: &Path,
    branch: &str,
) -> Result<PrMergeStart> {
    if !crate::render::safe_id(item_id) {
        return Err(Error::Invalid("id is not a path segment".into()));
    }
    check_rev(branch)?;
    if base_branch(branch) {
        return Err(Error::Invalid(format!("{branch} is the pull request base")));
    }
    let up = upstream(repo)?;
    if branch == up.base {
        return Err(Error::Invalid(format!("{branch} is the pull request base")));
    }
    let _lock = lock_common(repo)?;
    fetch_base(repo, &up)?;
    let base_ref = format!("{}/{}", up.remote, up.base);
    rev_parse(repo, &base_ref)?;
    let worktree = crate::config::worktree_slot(data_dir, work_root, item_id, "pr");
    ensure_pr_checkout(repo, &worktree, branch)?;
    if conflicts_open(&worktree)? {
        return Ok(PrMergeStart::Conflict);
    }
    let _ = restore_local_noise(&worktree);
    let porcelain = git_text(&worktree, &["status", "--porcelain"])?;
    if tracked_dirty(&porcelain) {
        return Err(Error::Invalid("pull request worktree is dirty".into()));
    }
    match merge_ref(&worktree, &base_ref, false)? {
        MergeResult::Clean => {
            let sha = rev_parse(&worktree, "HEAD")?;
            Ok(PrMergeStart::Clean { sha })
        }
        MergeResult::Conflict => Ok(PrMergeStart::Conflict),
    }
}

pub(crate) fn pr_tree(repo: &Path, worktree: &Path, branch: &str) -> Result<PrTree> {
    check_rev(branch)?;
    let Some(found) = linked_checkout(repo, worktree)? else {
        return Err(Error::Invalid(format!(
            "pull request worktree is missing: {}",
            worktree.display()
        )));
    };
    if found.branch != branch {
        return Err(Error::Invalid(format!(
            "pull request worktree is on {}, not {branch}",
            found.branch
        )));
    }
    if conflicts_open(worktree)? {
        return Ok(PrTree::Open);
    }
    let _ = restore_local_noise(worktree);
    let porcelain = git_text(worktree, &["status", "--porcelain"])?;
    if !porcelain.trim().is_empty() {
        return Ok(PrTree::Open);
    }
    Ok(PrTree::Ready(found.head))
}

pub(crate) fn push_feature_branch(repo: &Path, branch: &str) -> Result<()> {
    if base_branch(branch) {
        return Err(Error::Invalid(format!("{branch} is the pull request base")));
    }
    push_branch(repo, branch)
}

/// Drop `MERGE_HEAD` in the pull request worktree. A finished merge commit stays.
pub(crate) fn abort_pr_worktree(repo: &Path, worktree: &Path, branch: &str) -> Result<()> {
    check_rev(branch)?;
    let Some(found) = linked_checkout(repo, worktree)? else {
        return Ok(());
    };
    if found.branch != branch {
        return Err(Error::Invalid(format!(
            "pull request worktree is on {}, not {branch}",
            found.branch
        )));
    }
    if merge_head(worktree)? || unmerged(worktree)? {
        git_ok(worktree, &["merge", "--abort"])?;
    }
    Ok(())
}

pub(crate) fn first_parent(repo: &Path, sha: &str) -> Result<String> {
    if !is_sha(sha) {
        return Err(Error::Invalid("resolve head is not a commit".into()));
    }
    let spec = format!("{sha}^");
    let text = git_text(repo, &["rev-parse", "--verify", &spec])?;
    let parent = text.trim();
    if !is_sha(parent) {
        return Err(Error::Invalid("first parent is not a commit".into()));
    }
    Ok(parent.to_string())
}

fn ensure_pr_checkout(repo: &Path, worktree: &Path, branch: &str) -> Result<()> {
    if let Some(holding) = worktree_holding(repo, branch)? {
        let same = same_path(&holding, worktree);
        if !same {
            return Err(Error::Invalid(format!(
                "branch {branch} is checked out at {}",
                holding.display()
            )));
        }
    }
    if let Some(found) = linked_checkout(repo, worktree)? {
        if found.branch == branch {
            return Ok(());
        }
        // A finished card detaches this slot. Attach it again only when nothing
        // uncommitted is here, so a later resolve can reuse the directory.
        if found.branch == "HEAD" {
            if !pr_checkout_idle(worktree)? {
                return Err(Error::Invalid("pull request worktree is dirty".into()));
            }
            git_ok(worktree, &["checkout", branch])?;
            return Ok(());
        }
        return Err(Error::Invalid(format!(
            "pull request worktree is on {}, not {branch}",
            found.branch
        )));
    }
    if worktree.exists() {
        return Err(Error::Invalid(format!(
            "pull request worktree path is not a checkout: {}",
            worktree.display()
        )));
    }
    if let Some(parent) = worktree.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if !branch_exists(repo, branch)? {
        return Err(Error::Invalid(format!("branch {branch} does not exist")));
    }
    add_existing_branch(repo, worktree, branch)
}

/// Drop `branch` from a finished card's `pr` slot without deleting the directory
/// or moving the commit. A different branch, a detached HEAD, an open merge, or
/// any uncommitted change stays as it is.
pub(crate) fn detach_idle_pr(repo: &Path, worktree: &Path, branch: &str) -> Result<bool> {
    check_rev(branch)?;
    if base_branch(branch) {
        return Ok(false);
    }
    let _lock = lock_common(repo)?;
    let Some(found) = linked_checkout(repo, worktree)? else {
        return Ok(false);
    };
    if found.branch != branch {
        return Ok(false);
    }
    if !pr_checkout_idle(worktree)? {
        return Ok(false);
    }
    git_ok(worktree, &["checkout", "--detach", &found.head])?;
    Ok(true)
}

/// No merge in progress and no uncommitted path, after machine-local noise is restored.
fn pr_checkout_idle(worktree: &Path) -> Result<bool> {
    if conflicts_open(worktree)? {
        return Ok(false);
    }
    restore_local_noise(worktree)?;
    let porcelain = git_text(worktree, &["status", "--porcelain"])?;
    Ok(porcelain.trim().is_empty())
}

fn same_path(left: &Path, right: &Path) -> bool {
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

/// Push `branch` to `origin` when it is ahead, then open or reuse a pull
/// request into `main`. `main` and `master` are refused. Nothing is merged.
pub(crate) fn publish_feature_pr(
    repo: &Path,
    branch: &str,
    title: &str,
    body: &str,
) -> Result<String> {
    if base_branch(branch) {
        return Err(Error::Invalid(format!("{branch} is the pull request base")));
    }
    if branch_needs_push(repo, branch)? {
        push_feature_branch(repo, branch)?;
    }
    let up = upstream(repo)?;
    ensure_pr(repo, Path::new("gh"), &up, branch, title, body)
}

/// An open pull request for `branch` into `main` on this repo, if `gh` lists one.
pub(crate) fn open_feature_pr(repo: &Path, branch: &str) -> Result<Option<String>> {
    if base_branch(branch) {
        return Ok(None);
    }
    let up = upstream(repo)?;
    listed_open_pr(repo, Path::new("gh"), &up, branch)
}

fn push_branch(repo: &Path, branch: &str) -> Result<()> {
    check_rev(branch)?;
    let (remote, slug) = publish_remote(repo)?;
    // Fetch first so an existing remote branch is an update. Two creates at
    // once are what GitHub rejects with "reference already exists".
    let spec = format!("refs/heads/{branch}:refs/remotes/{remote}/{branch}");
    let _ = remote_git(repo, &remote, slug.as_deref(), |target| {
        vec![
            "fetch".into(),
            "--no-tags".into(),
            target.into(),
            spec.clone(),
        ]
    });
    let head = format!("refs/heads/{branch}:refs/heads/{branch}");
    remote_git(repo, &remote, slug.as_deref(), |target| {
        vec![
            "push".into(),
            "--no-follow-tags".into(),
            target.into(),
            head.clone(),
        ]
    })?;
    // A push to the URL does not move the tracking ref. The next pass reads it.
    let sha = rev_parse(repo, branch)?;
    remember_remote(repo, &remote, branch, &sha)?;
    let _ = git_ok(
        repo,
        &["config", &format!("branch.{branch}.remote"), &remote],
    );
    let _ = git_ok(
        repo,
        &[
            "config",
            &format!("branch.{branch}.merge"),
            &format!("refs/heads/{branch}"),
        ],
    );
    Ok(())
}

pub(crate) fn base_branch(branch: &str) -> bool {
    branch == "main" || branch == "master"
}

fn ensure_pr(
    repo: &Path,
    gh: &Path,
    up: &Upstream,
    branch: &str,
    title: &str,
    body: &str,
) -> Result<String> {
    check_rev(branch)?;
    if branch == up.base {
        return Err(Error::Invalid(format!("{branch} is the pull request base")));
    }
    if let Some(url) = listed_open_pr(repo, gh, up, branch)? {
        return Ok(url);
    }
    let args = up_pr_args(
        up,
        &[
            "pr", "create", "--draft", "--base", &up.base, "--head", branch, "--title", title,
            "--body", body,
        ],
    );
    match gh_text(repo, gh, &args) {
        Ok(created) => accept_pr_url(created.trim()),
        Err(err) if pr_already_open(&err) => listed_open_pr(repo, gh, up, branch)?.ok_or(err),
        Err(err) => Err(err),
    }
}

fn listed_open_pr(repo: &Path, gh: &Path, up: &Upstream, branch: &str) -> Result<Option<String>> {
    let args = up_pr_args(
        up,
        &[
            "pr",
            "list",
            "--base",
            &up.base,
            "--head",
            branch,
            "--state",
            "open",
            "--json",
            "url,headRefName,isCrossRepository",
        ],
    );
    let listed = gh_text(repo, gh, &args)?;
    let value: serde_json::Value = serde_json::from_str(&listed)
        .map_err(|err| Error::Invalid(format!("gh pr list is not JSON: {err}")))?;
    let Some(url) = own_pr_url(&value, branch) else {
        return Ok(None);
    };
    Ok(Some(accept_pr_url(url)?))
}

/// `gh pr list --head` matches the branch name only, including a fork. Keep a
/// pull request that is on this repo.
fn own_pr_url<'a>(value: &'a serde_json::Value, branch: &str) -> Option<&'a str> {
    for row in value.as_array()? {
        if row
            .get("isCrossRepository")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
        {
            continue;
        }
        if let Some(name) = row.get("headRefName").and_then(serde_json::Value::as_str) {
            if name != branch {
                continue;
            }
        }
        if let Some(url) = row.get("url").and_then(serde_json::Value::as_str) {
            return Some(url);
        }
    }
    None
}

fn pr_args(repo: &Path, tail: &[&str]) -> Result<Vec<String>> {
    let (_, slug) = publish_remote(repo)?;
    Ok(slug_args(slug.as_deref(), tail))
}

fn up_pr_args(up: &Upstream, tail: &[&str]) -> Vec<String> {
    slug_args(up.slug.as_deref(), tail)
}

fn slug_args(slug: Option<&str>, tail: &[&str]) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(slug) = slug {
        args.push("--repo".into());
        args.push(slug.to_string());
    }
    args.extend(tail.iter().copied().map(str::to_string));
    args
}

pub(crate) fn origin_slug(repo: &Path) -> Result<Option<String>> {
    match git_text(repo, &["remote", "get-url", "origin"]) {
        Ok(url) => Ok(github_slug(url.trim())),
        Err(_) => Ok(None),
    }
}

fn github_slug(url: &str) -> Option<String> {
    let url = url.trim().trim_end_matches('/').trim_end_matches(".git");
    let rest = url
        .strip_prefix("git@github.com:")
        .or_else(|| url.strip_prefix("ssh://git@github.com/"))
        .or_else(|| url.strip_prefix("https://github.com/"))
        .or_else(|| url.strip_prefix("http://github.com/"))?;
    let mut parts = rest.split('/');
    let owner = parts.next()?;
    let name = parts.next()?;
    if parts.next().is_some() || !github_name(owner) || !github_name(name) {
        return None;
    }
    Some(format!("{owner}/{name}"))
}

fn github_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}

fn pr_already_open(err: &Error) -> bool {
    err.to_string().contains("already exists")
}

fn accept_pr_url(url: &str) -> Result<String> {
    if crate::state::https_url(url) {
        Ok(url.to_string())
    } else {
        Err(Error::Invalid("pull request url is not https".into()))
    }
}

fn gh_text(repo: &Path, gh: &Path, args: &[String]) -> Result<String> {
    let mut cmd = Command::new(gh);
    cmd.args(args).current_dir(repo);
    // A parent GH_REPO or GIT_DIR would open the pull request somewhere other
    // than the origin that was just pushed. A pager would hold the sweep.
    cmd.env("GH_PROMPT_DISABLED", "1")
        .env("GH_PAGER", "cat")
        .env("PAGER", "cat")
        .env_remove("GH_REPO")
        .env_remove("GH_FORCE_TTY");
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_PREFIX",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_COMMON_DIR",
    ] {
        cmd.env_remove(key);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = cmd
        .output()
        .map_err(|err| Error::Invalid(format!("gh {}: {err}", gh_label(args))))?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        return Err(Error::Invalid(format!(
            "gh {}: {}",
            gh_label(args),
            err.trim()
        )));
    }
    String::from_utf8(output.stdout).map_err(|_| Error::Invalid("gh output is not utf-8".into()))
}

/// `pr list` or `pr create`, not the title and body. Those blow the failure note.
fn gh_label(args: &[String]) -> String {
    let mut parts = args.iter().map(String::as_str);
    if parts.next() == Some("--repo") {
        let _ = parts.next();
    }
    match (parts.next(), parts.next()) {
        (Some(command), Some(sub)) => format!("{command} {sub}"),
        (Some(command), None) => command.to_string(),
        _ => "gh".into(),
    }
}

fn cherry_pick_head(repo: &Path) -> Result<bool> {
    git_path_exists(repo, "CHERRY_PICK_HEAD")
}

fn merge_head(repo: &Path) -> Result<bool> {
    git_path_exists(repo, "MERGE_HEAD")
}

fn git_path_exists(repo: &Path, name: &str) -> Result<bool> {
    let path = git_text(repo, &["rev-parse", "--git-path", name])?;
    let path = path.trim();
    if path.is_empty() {
        return Ok(false);
    }
    let full = Path::new(path);
    let full = if full.is_absolute() {
        full.to_path_buf()
    } else {
        repo.join(full)
    };
    Ok(full.exists())
}

#[cfg(test)]
pub(crate) fn init_repo(path: &Path) -> String {
    std::fs::create_dir_all(path).unwrap();
    git_ok(path, &["init", "-b", "main"]).unwrap();
    git_ok(path, &["config", "user.email", "keel@example.com"]).unwrap();
    git_ok(path, &["config", "user.name", "keel"]).unwrap();
    std::fs::write(path.join("README"), "one\n").unwrap();
    git_ok(path, &["add", "README"]).unwrap();
    git_ok(path, &["commit", "-m", "init"]).unwrap();
    rev_parse(path, "HEAD").unwrap()
}

#[cfg(test)]
mod noise_tests {
    use super::{commit_file, init_repo, restore_local_noise, snapshot};

    fn scratch() -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "keel-noise-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&path);
        path
    }

    #[test]
    fn local_properties_is_restored_and_a_real_edit_blocks_it() {
        let dir = scratch();
        init_repo(&dir);
        std::fs::create_dir_all(dir.join("android")).unwrap();
        commit_file(&dir, "android/local.properties", b"flutter.versionCode=1\n");
        std::fs::write(
            dir.join("android/local.properties"),
            b"flutter.versionCode=1ndk.dir=/nix\n",
        )
        .unwrap();
        std::fs::write(dir.join("README"), b"changed\n").unwrap();
        assert!(!restore_local_noise(&dir).unwrap());
        let kept = std::fs::read_to_string(dir.join("android/local.properties")).unwrap();
        assert!(kept.contains("ndk.dir"), "{kept}");

        let status = std::process::Command::new("git")
            .args(["checkout", "HEAD", "--", "README"])
            .current_dir(&dir)
            .status()
            .unwrap();
        assert!(status.success());
        assert!(restore_local_noise(&dir).unwrap());
        let restored = std::fs::read_to_string(dir.join("android/local.properties")).unwrap();
        assert_eq!(restored, "flutter.versionCode=1\n");
        assert!(snapshot(&dir).unwrap().porcelain.trim().is_empty());

        std::fs::write(dir.join("android/local.properties"), b"sdk.dir=/tmp\n").unwrap();
        assert!(restore_local_noise(&dir).unwrap());
        assert!(snapshot(&dir).unwrap().porcelain.trim().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn untracked_local_properties_is_removed() {
        let dir = scratch();
        init_repo(&dir);
        std::fs::create_dir_all(dir.join("android")).unwrap();
        commit_file(&dir, "android/.gitkeep", b"\n");
        std::fs::write(dir.join("android/local.properties"), b"sdk.dir=/tmp\n").unwrap();
        assert!(restore_local_noise(&dir).unwrap());
        assert!(!dir.join("android/local.properties").exists());
        assert!(snapshot(&dir).unwrap().porcelain.trim().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod land_tests {
    use super::{add_existing_branch, auto_land, init_repo, rev_parse, AutoLand};
    use crate::state::MergeFacts;
    use std::process::Command;

    fn scratch() -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "keel-land-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&path);
        path
    }

    fn facts(repo: std::path::PathBuf, target: &str, base: &str) -> MergeFacts {
        MergeFacts {
            state: "awaiting_merge".into(),
            repo,
            target_branch: target.into(),
            base_sha: base.into(),
            integrate_sha: None,
            integrate_ord: None,
            conflict_kind: None,
            merged_sha: None,
        }
    }

    fn git(dir: &std::path::Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .unwrap();
        assert!(status.success(), "{args:?}");
    }

    #[test]
    fn leftover_land_is_cleared_and_a_human_checkout_still_waits() {
        let dir = scratch();
        let base = init_repo(&dir);
        git(&dir, &["checkout", "-b", "topic"]);
        git(&dir, &["checkout", "main"]);
        let data = dir.join("data");
        let land = data.join("worktrees").join("k_old").join("land");
        std::fs::create_dir_all(land.parent().unwrap()).unwrap();
        add_existing_branch(&dir, &land, "topic").unwrap();
        let decided = auto_land(&dir, &data, &data, &facts(dir.clone(), "topic", &base)).unwrap();
        assert!(matches!(decided, AutoLand::Aside), "{decided:?}");
        assert!(!land.exists());

        let other = dir.join("other");
        add_existing_branch(&dir, &other, "topic").unwrap();
        let err = match auto_land(&dir, &data, &data, &facts(dir.clone(), "topic", &base)).unwrap()
        {
            AutoLand::Wait(reason) => reason,
            other => panic!("expected wait, got {other:?}"),
        };
        assert!(err.contains(other.to_str().unwrap()), "{err}");
        assert!(other.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_land_under_work_root_is_still_keels() {
        let dir = scratch();
        let base = init_repo(&dir);
        git(&dir, &["checkout", "-b", "topic"]);
        git(&dir, &["checkout", "main"]);
        let data = dir.join("data");
        let work = dir.join("work");
        let land = work.join("worktrees").join("k_new").join("land");
        std::fs::create_dir_all(land.parent().unwrap()).unwrap();
        add_existing_branch(&dir, &land, "topic").unwrap();
        let decided = auto_land(&dir, &data, &work, &facts(dir.clone(), "topic", &base)).unwrap();
        assert!(matches!(decided, AutoLand::Aside), "{decided:?}");
        assert!(!land.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn moved_primary_history_is_not_reported_as_dirty() {
        let dir = scratch();
        let base = init_repo(&dir);
        git(&dir, &["checkout", "-b", "side"]);
        std::fs::write(dir.join("side.txt"), b"side\n").unwrap();
        git(&dir, &["add", "side.txt"]);
        git(&dir, &["commit", "-m", "side"]);
        let side = rev_parse(&dir, "HEAD").unwrap();
        git(&dir, &["checkout", "main"]);
        std::fs::write(dir.join("main.txt"), b"main\n").unwrap();
        git(&dir, &["add", "main.txt"]);
        git(&dir, &["commit", "-m", "main"]);
        let data = dir.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let err = match auto_land(&dir, &data, &data, &facts(dir.clone(), "main", &side)).unwrap() {
            AutoLand::Wait(reason) => reason,
            other => panic!("expected wait, got {other:?}"),
        };
        assert_eq!(err, "base_sha is not an ancestor of primary HEAD");
        assert_ne!(base, side);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod pr_tests {
    use super::{
        base_branch, branch_needs_push, choose_remote, ensure_local_branch, ensure_pr, git_ok,
        init_repo, publish_feature_pr, push_branch, rev_parse, upstream, Upstream,
    };
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    fn example_up() -> Upstream {
        Upstream {
            remote: "origin".into(),
            slug: None,
            base: "main".into(),
        }
    }

    fn github_up() -> Upstream {
        Upstream {
            remote: "origin".into(),
            slug: Some("example/repo".into()),
            base: "main".into(),
        }
    }

    #[test]
    fn the_github_remote_publishes_when_origin_is_not_github() {
        let urls = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, url)| url.to_string())
            }
        };
        let names = |list: &[&str]| list.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        static ARCHIVED: [(&str, &str); 2] = [
            ("origin", "git@gitlab.example:team/archived.git"),
            ("gh", "ssh://git@github.com/Org/repo.git"),
        ];
        assert_eq!(
            choose_remote(&names(&["gh", "origin"]), urls(&ARCHIVED)),
            "gh"
        );
        static BOTH: [(&str, &str); 2] = [
            ("origin", "git@github.com:me/repo.git"),
            ("up", "git@github.com:org/repo.git"),
        ];
        assert_eq!(
            choose_remote(&names(&["origin", "up"]), urls(&BOTH)),
            "origin"
        );
        static TWO: [(&str, &str); 3] = [
            ("origin", "/srv/bare.git"),
            ("a", "git@github.com:org/a.git"),
            ("b", "git@github.com:org/b.git"),
        ];
        assert_eq!(
            choose_remote(&names(&["origin", "a", "b"]), urls(&TWO)),
            "origin"
        );
        static NONE: [(&str, &str); 1] = [("origin", "/srv/bare.git")];
        assert_eq!(choose_remote(&names(&["origin"]), urls(&NONE)), "origin");
    }

    #[test]
    fn a_named_remote_and_base_carry_the_branch_and_the_push() {
        let root = scratch();
        let archive = root.join("archive.git");
        let live = root.join("live.git");
        let repo = root.join("repo");
        std::fs::create_dir_all(&root).unwrap();
        for bare in [&archive, &live] {
            git_ok(
                &root,
                &["init", "--bare", "-b", "main", bare.to_str().unwrap()],
            )
            .unwrap();
        }
        std::fs::create_dir_all(&repo).unwrap();
        init_repo(&repo);
        git_ok(
            &repo,
            &["remote", "add", "origin", archive.to_str().unwrap()],
        )
        .unwrap();
        git_ok(&repo, &["remote", "add", "live", live.to_str().unwrap()]).unwrap();
        git_ok(&repo, &["push", "origin", "main"]).unwrap();
        git_ok(&repo, &["checkout", "-b", "develop"]).unwrap();
        std::fs::write(repo.join("new.txt"), "develop only\n").unwrap();
        git_ok(&repo, &["add", "new.txt"]).unwrap();
        git_ok(&repo, &["commit", "-m", "develop"]).unwrap();
        git_ok(&repo, &["push", "live", "develop"]).unwrap();
        let develop = rev_parse(&repo, "develop").unwrap();
        git_ok(&repo, &["checkout", "main"]).unwrap();
        git_ok(&repo, &["branch", "-D", "develop"]).unwrap();

        // No GitHub remote: origin and main, as before.
        let before = upstream(&repo).unwrap();
        assert_eq!(
            (before.remote.as_str(), before.base.as_str()),
            ("origin", "main")
        );

        git_ok(&repo, &["config", "keel.remote", "live"]).unwrap();
        git_ok(&repo, &["config", "keel.base", "develop"]).unwrap();
        let up = upstream(&repo).unwrap();
        assert_eq!((up.remote.as_str(), up.base.as_str()), ("live", "develop"));

        assert!(ensure_local_branch(&repo, "develop").is_err());
        ensure_local_branch(&repo, "feat/x").unwrap();
        assert_eq!(rev_parse(&repo, "feat/x").unwrap(), develop);

        assert!(branch_needs_push(&repo, "feat/x").unwrap());
        push_branch(&repo, "feat/x").unwrap();
        assert_eq!(rev_parse(&live, "refs/heads/feat/x").unwrap(), develop);
        assert!(rev_parse(&archive, "refs/heads/feat/x").is_err());
        assert!(!branch_needs_push(&repo, "feat/x").unwrap());

        git_ok(&repo, &["config", "--unset", "keel.base"]).unwrap();
        git_ok(
            &repo,
            &[
                "symbolic-ref",
                "refs/remotes/live/HEAD",
                "refs/remotes/live/develop",
            ],
        )
        .unwrap();
        assert_eq!(upstream(&repo).unwrap().base, "develop");

        git_ok(&repo, &["config", "keel.remote", "nope"]).unwrap();
        assert!(upstream(&repo).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    fn scratch() -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "keel-pr-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&path);
        path
    }

    fn git(dir: &std::path::Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .unwrap();
        assert!(status.success(), "{args:?}");
    }

    #[test]
    fn a_feature_branch_is_pushed_and_main_is_not() {
        let dir = scratch();
        let bare = dir.join("remote.git");
        std::fs::create_dir_all(&bare).unwrap();
        git_ok(&bare, &["init", "--bare", "-b", "main"]).unwrap();
        let repo = dir.join("repo");
        init_repo(&repo);
        git_ok(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]).unwrap();
        git(&repo, &["checkout", "-b", "feat/one"]);
        std::fs::write(repo.join("one.txt"), b"one\n").unwrap();
        git(&repo, &["add", "one.txt"]);
        git(&repo, &["commit", "-m", "one"]);
        let feat = rev_parse(&repo, "HEAD").unwrap();
        assert!(branch_needs_push(&repo, "feat/one").unwrap());
        push_branch(&repo, "feat/one").unwrap();
        assert!(!branch_needs_push(&repo, "feat/one").unwrap());
        assert_eq!(rev_parse(&repo, "origin/feat/one").unwrap(), feat);
        let err = publish_feature_pr(&repo, "main", "nope", "nope").unwrap_err();
        assert!(err.to_string().contains("pull request base"), "{err}");
        assert!(base_branch("main"));
        let remote = Command::new("git")
            .args(["branch", "--list", "main"])
            .current_dir(&bare)
            .output()
            .unwrap();
        let names = String::from_utf8(remote.stdout).unwrap();
        assert!(!names.contains("main"), "{names}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_open_pull_request_is_reused() {
        let dir = scratch();
        let repo = dir.join("repo");
        init_repo(&repo);
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let log = dir.join("gh.log");
        let script = bin.join("gh");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$KEEL_GH_LOG\"\n\
             case \"$1 $2\" in\n\
             'pr list') printf '%s\\n' '[{\"url\":\"https://github.com/example/repo/pull/4\"}]' ;;\n\
             'pr create') exit 3 ;;\n\
             *) exit 2 ;;\n\
             esac\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms.clone()).unwrap();
        std::env::set_var("KEEL_GH_LOG", &log);
        let url = ensure_pr(&repo, &script, &example_up(), "feat/one", "Title", "Body").unwrap();
        assert_eq!(url, "https://github.com/example/repo/pull/4");
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(
            text.contains("pr list --base main --head feat/one"),
            "{text}"
        );
        assert!(!text.contains("pr create"));
        let created = dir.join("create.log");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$KEEL_GH_LOG\"\n\
             case \"$1 $2\" in\n\
             'pr list') printf '%s\\n' '[]' ;;\n\
             'pr create') printf '%s\\n' 'https://github.com/example/repo/pull/9' ;;\n\
             *) exit 2 ;;\n\
             esac\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, perms).unwrap();
        std::env::set_var("KEEL_GH_LOG", &created);
        let url = ensure_pr(
            &repo,
            &script,
            &example_up(),
            "feat/two",
            "Title <x>",
            "Body",
        )
        .unwrap();
        assert_eq!(url, "https://github.com/example/repo/pull/9");
        let text = std::fs::read_to_string(&created).unwrap();
        assert!(text.contains("--draft"), "{text}");
        assert!(text.contains("--base main --head feat/two"), "{text}");
        assert!(text.contains("Title <x>"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_matching_remote_tip_is_remembered_without_another_push() {
        let dir = scratch();
        let bare = dir.join("remote.git");
        std::fs::create_dir_all(&bare).unwrap();
        git_ok(&bare, &["init", "--bare", "-b", "main"]).unwrap();
        let repo = dir.join("repo");
        init_repo(&repo);
        git_ok(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]).unwrap();
        git(&repo, &["checkout", "-b", "feat/one"]);
        std::fs::write(repo.join("one.txt"), b"one\n").unwrap();
        git(&repo, &["add", "one.txt"]);
        git(&repo, &["commit", "-m", "one"]);
        let feat = rev_parse(&repo, "HEAD").unwrap();
        push_branch(&repo, "feat/one").unwrap();
        git_ok(&repo, &["update-ref", "-d", "refs/remotes/origin/feat/one"]).unwrap();
        assert!(!branch_needs_push(&repo, "feat/one").unwrap());
        assert_eq!(rev_parse(&repo, "origin/feat/one").unwrap(), feat);
        std::fs::write(repo.join("two.txt"), b"two\n").unwrap();
        git(&repo, &["add", "two.txt"]);
        git(&repo, &["commit", "-m", "two"]);
        let next = rev_parse(&repo, "HEAD").unwrap();
        assert!(branch_needs_push(&repo, "feat/one").unwrap());
        push_branch(&repo, "feat/one").unwrap();
        assert_eq!(rev_parse(&repo, "origin/feat/one").unwrap(), next);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_that_loses_the_race_reads_the_open_request() {
        let dir = scratch();
        let repo = dir.join("repo");
        init_repo(&repo);
        let script = dir.join("gh");
        let count = dir.join("n");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\ncase \"$1 $2\" in\n\
                 'pr list')\n\
                   if [ -f {count} ]; then\n\
                     printf '%s\\n' '[{{\"url\":\"https://github.com/example/repo/pull/7\"}}]'\n\
                   else\n\
                     printf '%s\\n' '[]'\n\
                   fi\n\
                   ;;\n\
                 'pr create')\n\
                   touch {count}\n\
                   echo 'pull request create failed: already exists' >&2\n\
                   exit 1\n\
                   ;;\n\
                 *) exit 2 ;;\n\
                 esac\n",
                count = count.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
        let url = ensure_pr(&repo, &script, &example_up(), "feat/one", "Title", "Body").unwrap();
        assert_eq!(url, "https://github.com/example/repo/pull/7");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_fork_pull_request_is_not_this_branch() {
        let dir = scratch();
        let repo = dir.join("repo");
        init_repo(&repo);
        git_ok(
            &repo,
            &["remote", "add", "origin", "git@github.com:example/repo.git"],
        )
        .unwrap();
        let script = dir.join("gh");
        let log = dir.join("gh.log");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {log}\n\
                 case \"$1 $2\" in\n\
                 '--repo example/repo')\n\
                   case \"$3 $4\" in\n\
                   'pr list') printf '%s\\n' '[{{\"url\":\"https://github.com/other/repo/pull/1\",\"headRefName\":\"feat/one\",\"isCrossRepository\":true}},{{\"url\":\"https://github.com/example/repo/pull/8\",\"headRefName\":\"feat/one\",\"isCrossRepository\":false}}]' ;;\n\
                   *) exit 2 ;;\n\
                   esac\n\
                   ;;\n\
                 *) exit 2 ;;\n\
                 esac\n",
                log = log.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
        let url = ensure_pr(&repo, &script, &github_up(), "feat/one", "Title", "Body").unwrap();
        assert_eq!(url, "https://github.com/example/repo/pull/8");
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.contains("--repo example/repo pr list"), "{text}");
        assert!(!text.contains("pr create"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
pub(crate) fn commit_file(repo: &Path, name: &str, bytes: &[u8]) -> String {
    std::fs::write(repo.join(name), bytes).unwrap();
    git_ok(repo, &["add", "--", name]).unwrap();
    git_ok(repo, &["commit", "-m", name]).unwrap();
    rev_parse(repo, "HEAD").unwrap()
}

#[cfg(test)]
mod replay_tests {
    use super::{git_ok, git_text, init_repo, replay_branch, rev_parse};

    #[test]
    fn job_commits_land_without_a_merge_commit() {
        let dir = std::env::temp_dir().join(format!(
            "keel-replay-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("repo");
        init_repo(&repo);
        git_ok(&repo, &["checkout", "-b", "keel/job"]).unwrap();
        std::fs::write(repo.join("row.txt"), b"row\n").unwrap();
        git_ok(&repo, &["add", "row.txt"]).unwrap();
        git_ok(&repo, &["commit", "-m", "fix(store): keep the row"]).unwrap();
        let job = rev_parse(&repo, "HEAD").unwrap();
        git_ok(&repo, &["checkout", "main"]).unwrap();
        assert!(matches!(
            replay_branch(&repo, "keel/job").unwrap(),
            super::MergeResult::Clean
        ));
        assert_eq!(rev_parse(&repo, "HEAD").unwrap(), job);
        let log = git_text(&repo, &["log", "--format=%s"]).unwrap();
        assert!(log.contains("fix(store): keep the row"), "{log}");
        assert!(!log.contains("Merge branch"), "{log}");
        let parents = git_text(&repo, &["rev-list", "--parents", "-n", "1", "HEAD"]).unwrap();
        assert_eq!(parents.split_whitespace().count(), 2, "{parents}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod pr_merge_tests {
    use super::{
        abort_pr_worktree, begin_pr_merge, classify_pr_remote, classify_pr_view, commit_file,
        init_repo, snapshot, PrMergeStart, PrMergeable,
    };
    use std::path::PathBuf;

    fn scratch() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "keel-pr-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn remote_repo(root: &std::path::Path) -> PathBuf {
        let origin = root.join("origin.git");
        std::fs::create_dir_all(&origin).unwrap();
        super::git_ok(&origin, &["init", "--bare"]).unwrap();
        let repo = root.join("repo");
        init_repo(&repo);
        super::git_ok(
            &repo,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        )
        .unwrap();
        super::git_ok(&repo, &["push", "origin", "main"]).unwrap();
        repo
    }

    #[test]
    fn classify_pr_view_reads_mergeable() {
        assert!(matches!(
            classify_pr_view(r#"{"state":"OPEN","mergeable":"CONFLICTING"}"#).unwrap(),
            PrMergeable::Conflicting
        ));
        assert!(matches!(
            classify_pr_view(r#"{"state":"OPEN","mergeable":"MERGEABLE"}"#).unwrap(),
            PrMergeable::Clear
        ));
        assert!(matches!(
            classify_pr_view(r#"{"state":"OPEN","mergeable":"UNKNOWN"}"#).unwrap(),
            PrMergeable::Unknown
        ));
        assert!(matches!(
            classify_pr_view(r#"{"state":"CLOSED","mergeable":"UNKNOWN"}"#).unwrap(),
            PrMergeable::Closed
        ));
        assert!(classify_pr_view("nope").is_err());
    }

    #[test]
    fn classify_pr_remote_reads_merged_closed_and_open() {
        use crate::state::PrRemote;
        assert_eq!(
            classify_pr_remote(
                r#"{"state":"MERGED","mergedAt":"2026-12-22T10:00:00Z","mergeCommit":{"oid":"abc123"}}"#
            )
            .unwrap(),
            PrRemote::Merged {
                at: "2026-12-22T10:00:00Z".into(),
                sha: "abc123".into()
            }
        );
        assert_eq!(
            classify_pr_remote(r#"{"state":"CLOSED","mergedAt":null,"mergeCommit":null}"#).unwrap(),
            PrRemote::Closed
        );
        assert_eq!(
            classify_pr_remote(r#"{"state":"OPEN","mergedAt":null,"mergeCommit":null}"#).unwrap(),
            PrRemote::Open
        );
        assert_eq!(classify_pr_remote(r#"{}"#).unwrap(), PrRemote::Open);
        assert!(classify_pr_remote("nope").is_err());
    }

    #[test]
    fn a_conflict_stays_in_the_feature_worktree_and_a_clean_merge_pushes() {
        let root = scratch();
        let repo = remote_repo(&root);
        let main = super::rev_parse(&repo, "HEAD").unwrap();
        super::git_ok(&repo, &["checkout", "-b", "feat"]).unwrap();
        commit_file(&repo, "a.txt", b"feat\n");
        super::git_ok(&repo, &["push", "-u", "origin", "feat"]).unwrap();
        super::git_ok(&repo, &["checkout", "main"]).unwrap();
        commit_file(&repo, "a.txt", b"main\n");
        super::git_ok(&repo, &["push", "origin", "main"]).unwrap();
        assert_eq!(snapshot(&repo).unwrap().branch, "main");
        assert_eq!(super::rev_parse(&repo, "HEAD").unwrap(), {
            super::rev_parse(&repo, "main").unwrap()
        });

        let started = begin_pr_merge(&root, &root, "k_pr", &repo, "feat").unwrap();
        assert!(matches!(started, PrMergeStart::Conflict));
        assert_eq!(snapshot(&repo).unwrap().branch, "main");
        assert_ne!(super::rev_parse(&repo, "main").unwrap(), main);
        let worktree = root.join("worktrees").join("k_pr").join("pr");
        let text = std::fs::read_to_string(worktree.join("a.txt")).unwrap();
        assert!(text.contains("<<<<<<<"), "{text}");
        let again = begin_pr_merge(&root, &root, "k_pr", &repo, "feat").unwrap();
        assert!(matches!(again, PrMergeStart::Conflict));
        abort_pr_worktree(&repo, &worktree, "feat").unwrap();
        let restored = std::fs::read_to_string(worktree.join("a.txt")).unwrap();
        assert_eq!(restored, "feat\n");
        assert_eq!(snapshot(&repo).unwrap().branch, "main");

        let clean_root = scratch();
        let repo = remote_repo(&clean_root);
        super::git_ok(&repo, &["checkout", "-b", "feat"]).unwrap();
        commit_file(&repo, "feat.txt", b"feat\n");
        super::git_ok(&repo, &["push", "-u", "origin", "feat"]).unwrap();
        super::git_ok(&repo, &["checkout", "main"]).unwrap();
        commit_file(&repo, "main.txt", b"main\n");
        super::git_ok(&repo, &["push", "origin", "main"]).unwrap();
        let primary = super::rev_parse(&repo, "HEAD").unwrap();
        let started = begin_pr_merge(&clean_root, &clean_root, "k_clean", &repo, "feat").unwrap();
        let PrMergeStart::Clean { sha } = started else {
            panic!("expected a clean merge");
        };
        assert_eq!(snapshot(&repo).unwrap().branch, "main");
        assert_eq!(super::rev_parse(&repo, "HEAD").unwrap(), primary);
        let tree = clean_root.join("worktrees").join("k_clean").join("pr");
        assert_eq!(
            std::fs::read_to_string(tree.join("feat.txt")).unwrap(),
            "feat\n"
        );
        assert_eq!(
            std::fs::read_to_string(tree.join("main.txt")).unwrap(),
            "main\n"
        );
        super::push_feature_branch(&repo, "feat").unwrap();
        assert_eq!(super::rev_parse(&repo, "origin/feat").unwrap(), sha);
        std::fs::write(tree.join("feat.txt"), b"dirty\n").unwrap();
        let err = begin_pr_merge(&clean_root, &clean_root, "k_clean", &repo, "feat").unwrap_err();
        assert!(err.to_string().contains("dirty"), "{err}");
        assert_eq!(
            std::fs::read_to_string(tree.join("feat.txt")).unwrap(),
            "dirty\n"
        );

        let held = scratch();
        let repo = remote_repo(&held);
        super::git_ok(&repo, &["checkout", "-b", "feat"]).unwrap();
        let err = begin_pr_merge(&held, &held, "k_held", &repo, "feat").unwrap_err();
        assert!(err.to_string().contains("checked out"), "{err}");
        assert_eq!(snapshot(&repo).unwrap().branch, "feat");
        assert!(!held.join("worktrees").join("k_held").join("pr").exists());

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&clean_root);
        let _ = std::fs::remove_dir_all(&held);
    }

    #[test]
    fn a_finished_pr_slot_releases_the_branch() {
        let root = scratch();
        let repo = remote_repo(&root);
        super::git_ok(&repo, &["checkout", "-b", "feat"]).unwrap();
        commit_file(&repo, "feat.txt", b"feat\n");
        super::git_ok(&repo, &["push", "-u", "origin", "feat"]).unwrap();
        super::git_ok(&repo, &["checkout", "main"]).unwrap();
        let slot = root.join("worktrees").join("k_done").join("pr");
        std::fs::create_dir_all(slot.parent().unwrap()).unwrap();
        super::add_existing_branch(&repo, &slot, "feat").unwrap();
        let sha = super::rev_parse(&slot, "HEAD").unwrap();
        let body = std::fs::read(&slot.join("feat.txt")).unwrap();

        assert!(!super::detach_idle_pr(&repo, &repo, "main").unwrap());
        assert_eq!(snapshot(&repo).unwrap().branch, "main");

        std::fs::write(slot.join("feat.txt"), b"dirty\n").unwrap();
        assert!(!super::detach_idle_pr(&repo, &slot, "feat").unwrap());
        assert_eq!(snapshot(&slot).unwrap().branch, "feat");
        assert_eq!(std::fs::read(&slot.join("feat.txt")).unwrap(), b"dirty\n");

        std::fs::write(&slot.join("feat.txt"), &body).unwrap();
        std::fs::write(slot.join("extra.txt"), b"extra\n").unwrap();
        assert!(!super::detach_idle_pr(&repo, &slot, "feat").unwrap());
        assert_eq!(snapshot(&slot).unwrap().branch, "feat");
        std::fs::remove_file(slot.join("extra.txt")).unwrap();

        assert!(super::detach_idle_pr(&repo, &slot, "feat").unwrap());
        assert!(!super::detach_idle_pr(&repo, &slot, "feat").unwrap());
        let detached = snapshot(&slot).unwrap();
        assert_eq!(detached.branch, "HEAD");
        assert_eq!(detached.head, sha);
        assert_eq!(std::fs::read(&slot.join("feat.txt")).unwrap(), body);
        assert!(slot.is_dir());

        let other = root.join("other");
        super::add_existing_branch(&repo, &other, "feat").unwrap();
        super::remove_worktree(&repo, &other).unwrap();

        let started = begin_pr_merge(&root, &root, "k_done", &repo, "feat").unwrap();
        assert!(matches!(started, PrMergeStart::Clean { .. }));
        let again = snapshot(&slot).unwrap();
        assert_eq!(again.branch, "feat");
        assert_eq!(again.head, sha);
        assert_eq!(std::fs::read(&slot.join("feat.txt")).unwrap(), body);
        assert_eq!(snapshot(&repo).unwrap().branch, "main");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_open_pr_merge_keeps_its_branch() {
        let root = scratch();
        let repo = remote_repo(&root);
        super::git_ok(&repo, &["checkout", "-b", "feat"]).unwrap();
        commit_file(&repo, "a.txt", b"feat\n");
        super::git_ok(&repo, &["push", "-u", "origin", "feat"]).unwrap();
        super::git_ok(&repo, &["checkout", "main"]).unwrap();
        commit_file(&repo, "a.txt", b"main\n");
        super::git_ok(&repo, &["push", "origin", "main"]).unwrap();
        let started = begin_pr_merge(&root, &root, "k_pr", &repo, "feat").unwrap();
        assert!(matches!(started, PrMergeStart::Conflict));
        let slot = root.join("worktrees").join("k_pr").join("pr");
        assert!(!super::detach_idle_pr(&repo, &slot, "feat").unwrap());
        assert_eq!(snapshot(&slot).unwrap().branch, "feat");
        let text = std::fs::read_to_string(slot.join("a.txt")).unwrap();
        assert!(text.contains("<<<<<<<"), "{text}");
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod branch_tests {
    use super::{commit_file, ensure_local_branch, git_ok, init_repo, rev_parse};
    use std::path::{Path, PathBuf};

    fn scratch() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "keel-branch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn remote_repo(root: &Path) -> (PathBuf, PathBuf) {
        let origin = root.join("origin.git");
        std::fs::create_dir_all(&origin).unwrap();
        super::git_ok(&origin, &["init", "--bare"]).unwrap();
        let repo = root.join("repo");
        init_repo(&repo);
        super::git_ok(&origin, &["symbolic-ref", "HEAD", "refs/heads/main"]).unwrap();
        super::git_ok(
            &repo,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        )
        .unwrap();
        super::git_ok(&repo, &["push", "origin", "main"]).unwrap();
        (repo, origin)
    }

    fn newer_origin(root: &Path, origin: &Path) -> String {
        let writer = root.join("writer");
        git_ok(
            root,
            &[
                "clone",
                "-b",
                "main",
                origin.to_str().unwrap(),
                writer.to_str().unwrap(),
            ],
        )
        .unwrap();
        git_ok(&writer, &["config", "user.email", "keel@example.com"]).unwrap();
        git_ok(&writer, &["config", "user.name", "keel"]).unwrap();
        git_ok(&writer, &["checkout", "-B", "main"]).unwrap();
        let sha = commit_file(&writer, "README", b"two\n");
        git_ok(&writer, &["push", "origin", "main"]).unwrap();
        sha
    }

    #[test]
    fn a_new_branch_uses_fetched_origin_main() {
        let root = scratch();
        let (repo, origin) = remote_repo(&root);
        let local_main = rev_parse(&repo, "main").unwrap();
        let origin_main = newer_origin(&root, &origin);
        assert_ne!(local_main, origin_main);

        ensure_local_branch(&repo, "feat").unwrap();
        assert_eq!(rev_parse(&repo, "feat").unwrap(), origin_main);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_existing_branch_is_not_moved() {
        let root = scratch();
        let (repo, origin) = remote_repo(&root);
        let local_main = rev_parse(&repo, "main").unwrap();
        newer_origin(&root, &origin);
        git_ok(&repo, &["branch", "old", &local_main]).unwrap();

        ensure_local_branch(&repo, "old").unwrap();
        assert_eq!(rev_parse(&repo, "old").unwrap(), local_main);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_fetch_failure_falls_back_to_local_main() {
        let root = scratch();
        let (repo, origin) = remote_repo(&root);
        let local_main = rev_parse(&repo, "main").unwrap();
        newer_origin(&root, &origin);
        git_ok(
            &repo,
            &[
                "remote",
                "set-url",
                "origin",
                "/nonexistent/keel-origin.git",
            ],
        )
        .unwrap();

        ensure_local_branch(&repo, "offline").unwrap();
        assert_eq!(rev_parse(&repo, "offline").unwrap(), local_main);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn main_and_master_are_refused_as_targets() {
        let root = scratch();
        let (repo, _origin) = remote_repo(&root);
        assert!(ensure_local_branch(&repo, "main").is_err());
        assert!(ensure_local_branch(&repo, "master").is_err());
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod sibling_merge_tests {
    use super::{git_ok, git_text, init_repo, replay_branch, rev_parse, MergeResult};

    fn scratch() -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "keel-replay-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&path);
        path
    }

    fn commit(dir: &std::path::Path, file: &str) {
        std::fs::write(dir.join(file), format!("{file}\n")).unwrap();
        git_ok(dir, &["add", file]).unwrap();
        git_ok(dir, &["commit", "-m", file]).unwrap();
    }

    #[test]
    fn a_job_that_merged_a_sibling_fix_replays_only_its_own_commits() {
        let dir = scratch();
        init_repo(&dir);
        // The fix job and two jobs stacked on main.
        git_ok(&dir, &["checkout", "-b", "fix"]).unwrap();
        commit(&dir, "fix.txt");
        git_ok(&dir, &["checkout", "-b", "user", "main"]).unwrap();
        commit(&dir, "user.txt");
        // A worker picks up the fix by merging its branch in.
        git_ok(&dir, &["merge", "--no-ff", "--no-edit", "fix"]).unwrap();
        git_ok(&dir, &["checkout", "-b", "screens"]).unwrap();
        commit(&dir, "screens.txt");
        git_ok(&dir, &["checkout", "-b", "integrate", "main"]).unwrap();

        for branch in ["fix", "user", "screens"] {
            let result = replay_branch(&dir, branch).unwrap();
            assert!(matches!(result, MergeResult::Clean), "{branch}");
        }
        let log = git_text(&dir, &["log", "--format=%s", "main..HEAD"]).unwrap();
        assert_eq!(
            log.lines().collect::<Vec<_>>(),
            ["screens.txt", "user.txt", "fix.txt"]
        );
        let merges = git_text(&dir, &["rev-list", "--merges", "main..HEAD"]).unwrap();
        assert!(merges.trim().is_empty(), "{merges}");
        assert!(rev_parse(&dir, "HEAD").is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
