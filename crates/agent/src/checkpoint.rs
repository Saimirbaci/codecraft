//! Checkpoints: snapshots of a project's files taken around every agent turn, so a turn's
//! changes can be listed and the files rewound to any earlier turn.
//!
//! A snapshot is an ordinary git commit that only a hidden ref points at
//! (`refs/codecraft/checkpoints/<session>/<name>`): the user's branch, index, stash and working
//! tree are never touched, and `git log`/`git branch` don't show them. It is made with a
//! **temporary index**: the user's index is copied (so unchanged files aren't hashed again),
//! `git add -A` records the working tree into the copy, `git write-tree` + `git commit-tree`
//! store it, and the copy is deleted. Ignored files are not part of a snapshot, and neither are
//! untracked files larger than [`MAX_SNAPSHOT_FILE_BYTES`] (listed in the commit message so a
//! rewind never deletes them) or CodeCraft's own `.codecraft/` state.
//!
//! Everything is scoped to the directory passed in (the project), which may be a subdirectory
//! of the repository: paths in and out are relative to it, and a rewind changes nothing outside
//! it.
//!
//! A rewind first snapshots the current state (so it can itself be undone), then restores every
//! file that differs from the target with `git restore --worktree` (index untouched) and deletes
//! files the target didn't have.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::event::ChangeKind;
use crate::git::{git, is_safe_rel, run, run_str};
use crate::{AgentError, Result};

/// Where checkpoint refs live.
pub const REF_PREFIX: &str = "refs/codecraft/checkpoints";
/// Untracked files larger than this are left out of snapshots (build output nobody ignored,
/// datasets, …): hashing them every turn would be slow and bloat `.git`.
pub const MAX_SNAPSHOT_FILE_BYTES: u64 = 50 << 20;
/// At most this many large files are excluded by name (the rest are snapshotted).
const MAX_EXCLUDES: usize = 5_000;
/// At most this many changed files are reported per turn.
pub const MAX_TURN_FILES: usize = 2_000;
/// Blobs larger than this are not read for diffs.
pub const MAX_BLOB_BYTES: u64 = 4 << 20;
const EXCLUDED_MARK: &str = "codecraft-excluded: ";

/// One file a turn changed (path relative to the project).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnFile {
    pub rel: PathBuf,
    pub change: ChangeKind,
}

/// What a rewind did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RestoreReport {
    /// The snapshot of the files just before the rewind (restore it to undo the rewind).
    pub safety: String,
    /// Files written back from the target.
    pub restored: Vec<PathBuf>,
    /// Files removed because the target didn't have them.
    pub deleted: Vec<PathBuf>,
}

/// The ref for a checkpoint of session `session` (both parts must be simple names).
pub fn ref_name(session: &str, name: &str) -> Option<String> {
    let ok = |p: &str| {
        !p.is_empty()
            && p.len() <= 128
            && !p.starts_with(['.', '-'])
            && p.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    };
    (ok(session) && ok(name)).then(|| format!("{REF_PREFIX}/{session}/{name}"))
}

/// True if `dir` is inside a git work tree.
pub fn available(dir: &Path) -> bool {
    crate::git::is_repo(dir)
}

/// Record the files under `dir` as a commit that `refname` points at; returns the commit id.
pub fn snapshot(dir: &Path, refname: &str, message: &str) -> Result<String> {
    if !refname.starts_with(REF_PREFIX) {
        return Err(AgentError::Git(format!("{refname} is not a checkpoint ref")));
    }
    let index = git_path(dir, "index")?;
    let unique = format!(
        "codecraft-snapshot-{}-{}.index",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
    );
    let tmp = git_path(dir, &unique)?;
    let result = snapshot_with(dir, &index, &tmp, refname, message);
    // The temporary index (and a pathspec file) never outlive the call.
    let _ = std::fs::remove_file(&tmp);
    let _ = std::fs::remove_file(tmp.with_extension("pathspec"));
    result
}

fn snapshot_with(dir: &Path, index: &Path, tmp: &Path, refname: &str, message: &str) -> Result<String> {
    // Starting from the user's index makes `git add` re-hash only files whose stat changed.
    if index.is_file() {
        std::fs::copy(index, tmp)?;
    }
    let excluded = large_untracked(dir)?;
    let mut spec: Vec<u8> = b".\0:(exclude,literal).codecraft\0".to_vec();
    for rel in &excluded {
        spec.extend_from_slice(format!(":(exclude,literal){}", rel.to_string_lossy()).as_bytes());
        spec.push(0);
    }
    let spec_file = tmp.with_extension("pathspec");
    std::fs::write(&spec_file, &spec)?;
    let with_index = |c: &mut Command| {
        c.env("GIT_INDEX_FILE", tmp);
    };
    let mut add = git(dir);
    with_index(&mut add);
    add.args(["add", "-A", "--ignore-errors", "--pathspec-file-nul"]).arg(pathspec_arg(&spec_file));
    run(&mut add)?;
    let mut wt = git(dir);
    with_index(&mut wt);
    let tree = run_str(wt.arg("write-tree"))?;
    let parent = run_str(git(dir).args(["rev-parse", "--verify", "-q", "HEAD^{commit}"])).ok();
    let mut body = message.to_string();
    if !excluded.is_empty() {
        body.push_str("\n\n");
        for rel in &excluded {
            body.push_str(EXCLUDED_MARK);
            body.push_str(&rel.to_string_lossy());
            body.push('\n');
        }
    }
    let mut ct = git(dir);
    ct.env("GIT_AUTHOR_NAME", "CodeCraft")
        .env("GIT_AUTHOR_EMAIL", "checkpoints@codecraft.invalid")
        .env("GIT_COMMITTER_NAME", "CodeCraft")
        .env("GIT_COMMITTER_EMAIL", "checkpoints@codecraft.invalid")
        .args(["commit-tree", &tree, "-m", &body]);
    if let Some(p) = parent.as_deref().filter(|p| !p.is_empty()) {
        ct.args(["-p", p]);
    }
    let commit = run_str(&mut ct)?;
    run(git(dir).args(["update-ref", refname, &commit]))?;
    Ok(commit)
}

fn pathspec_arg(file: &Path) -> std::ffi::OsString {
    let mut a = std::ffi::OsString::from("--pathspec-from-file=");
    a.push(file);
    a
}

/// `git rev-parse --git-path`, absolute.
fn git_path(dir: &Path, name: &str) -> Result<PathBuf> {
    let p = PathBuf::from(run_str(git(dir).args(["rev-parse", "--git-path", name]))?);
    Ok(if p.is_absolute() { p } else { dir.join(p) })
}

/// Untracked, non-ignored files under `dir` larger than [`MAX_SNAPSHOT_FILE_BYTES`].
fn large_untracked(dir: &Path) -> Result<Vec<PathBuf>> {
    let out = run(git(dir).args(["ls-files", "--others", "--exclude-standard", "-z"]))?;
    let mut big = Vec::new();
    for raw in out.split(|b| *b == 0).filter(|f| !f.is_empty()) {
        let rel = PathBuf::from(String::from_utf8_lossy(raw).into_owned());
        if !is_safe_rel(&rel) {
            continue;
        }
        if std::fs::symlink_metadata(dir.join(&rel)).is_ok_and(|m| m.is_file() && m.len() > MAX_SNAPSHOT_FILE_BYTES) {
            big.push(rel);
            if big.len() >= MAX_EXCLUDES {
                break;
            }
        }
    }
    Ok(big)
}

/// Files that differ between two snapshots (`from` → `to`), relative to `dir`.
pub fn changes(dir: &Path, from: &str, to: &str) -> Result<Vec<TurnFile>> {
    check_id(from)?;
    check_id(to)?;
    let out = run(git(dir).args([
        "diff-tree",
        "-r",
        "-z",
        "--relative",
        "--no-renames",
        "--name-status",
        "--no-commit-id",
        from,
        to,
    ]))?;
    let mut fields = out.split(|b| *b == 0).filter(|f| !f.is_empty());
    let mut files = Vec::new();
    while let (Some(status), Some(path)) = (fields.next(), fields.next()) {
        let rel = PathBuf::from(String::from_utf8_lossy(path).into_owned());
        if !is_safe_rel(&rel) || rel.starts_with(".codecraft") {
            continue;
        }
        let change = match status.first() {
            Some(b'A') => ChangeKind::Added,
            Some(b'D') => ChangeKind::Deleted,
            _ => ChangeKind::Modified,
        };
        files.push(TurnFile { rel, change });
        if files.len() >= MAX_TURN_FILES {
            break;
        }
    }
    Ok(files)
}

/// A file's bytes in a snapshot; `None` if the snapshot doesn't have it or it is larger than
/// [`MAX_BLOB_BYTES`].
pub fn blob(dir: &Path, commit: &str, rel: &Path) -> Result<Option<Vec<u8>>> {
    check_id(commit)?;
    if !is_safe_rel(rel) {
        return Err(AgentError::Git(format!("{} is not a relative path", rel.display())));
    }
    // `./` makes the path relative to `dir`, not to the repository root.
    let spec = format!("{commit}:./{}", rel.to_string_lossy());
    let Ok(size) = run_str(git(dir).args(["cat-file", "-s", &spec])) else { return Ok(None) };
    if size.parse::<u64>().map_or(true, |n| n > MAX_BLOB_BYTES) {
        return Ok(None);
    }
    Ok(Some(run(git(dir).args(["cat-file", "blob", &spec]))?))
}

/// Put the files under `dir` back the way they were in `target`. The current state is
/// snapshotted to `safety_ref` first (see [`RestoreReport::safety`]).
pub fn restore(dir: &Path, target: &str, safety_ref: &str) -> Result<RestoreReport> {
    check_id(target)?;
    run(git(dir).args(["cat-file", "-e", &format!("{target}^{{commit}}")]))
        .map_err(|_| AgentError::Git(format!("checkpoint {target} no longer exists")))?;
    let safety = snapshot(dir, safety_ref, "CodeCraft: before rewind")?;
    let kept = excluded_in(dir, target);
    let mut report = RestoreReport { safety: safety.clone(), ..Default::default() };
    // From the target to now: what the target had must come back, what it lacked must go.
    let diff = changes_all(dir, target, &safety)?;
    for f in diff {
        match f.change {
            ChangeKind::Added if !kept.contains(&f.rel) => report.deleted.push(f.rel),
            ChangeKind::Added => {}
            ChangeKind::Modified | ChangeKind::Deleted => report.restored.push(f.rel),
        }
    }
    if !report.restored.is_empty() {
        let mut spec = Vec::new();
        for rel in &report.restored {
            spec.extend_from_slice(rel.to_string_lossy().as_bytes());
            spec.push(0);
        }
        let spec_file = git_path(dir, &format!("codecraft-restore-{}.pathspec", std::process::id()))?;
        std::fs::write(&spec_file, &spec)?;
        let mut cmd = git(dir);
        cmd.env("GIT_LITERAL_PATHSPECS", "1")
            .args(["restore", "--worktree", "--pathspec-file-nul"])
            .arg(format!("--source={target}"))
            .arg(pathspec_arg(&spec_file));
        let r = run(&mut cmd);
        let _ = std::fs::remove_file(&spec_file);
        r?;
    }
    for rel in &report.deleted {
        let path = dir.join(rel);
        if std::fs::symlink_metadata(&path).is_ok_and(|m| !m.is_dir()) {
            std::fs::remove_file(&path)?;
            prune_empty_parents(dir, &path);
        }
    }
    Ok(report)
}

/// [`changes`] without the per-turn cap (a rewind must see every file).
fn changes_all(dir: &Path, from: &str, to: &str) -> Result<Vec<TurnFile>> {
    let out = run(git(dir).args([
        "diff-tree",
        "-r",
        "-z",
        "--relative",
        "--no-renames",
        "--name-status",
        "--no-commit-id",
        from,
        to,
    ]))?;
    let mut fields = out.split(|b| *b == 0).filter(|f| !f.is_empty());
    let mut files = Vec::new();
    while let (Some(status), Some(path)) = (fields.next(), fields.next()) {
        let rel = PathBuf::from(String::from_utf8_lossy(path).into_owned());
        if !is_safe_rel(&rel) || rel.starts_with(".codecraft") {
            continue;
        }
        let change = match status.first() {
            Some(b'A') => ChangeKind::Added,
            Some(b'D') => ChangeKind::Deleted,
            _ => ChangeKind::Modified,
        };
        files.push(TurnFile { rel, change });
    }
    Ok(files)
}

/// Large files a snapshot left out (from its message).
fn excluded_in(dir: &Path, commit: &str) -> Vec<PathBuf> {
    let Ok(body) = run_str(git(dir).args(["log", "-1", "--format=%B", commit])) else { return Vec::new() };
    body.lines().filter_map(|l| l.strip_prefix(EXCLUDED_MARK)).map(PathBuf::from).collect()
}

/// Remove directories left empty by a deletion, up to (not including) `root`.
fn prune_empty_parents(root: &Path, file: &Path) {
    let mut dir = file.parent();
    while let Some(d) = dir {
        if d == root || !d.starts_with(root) || std::fs::remove_dir(d).is_err() {
            break;
        }
        dir = d.parent();
    }
}

/// Delete every checkpoint ref under `refs/codecraft/checkpoints/<session>/`; returns how many.
pub fn delete_session(dir: &Path, session: &str) -> Result<usize> {
    let Some(prefix) = ref_name(session, "x").map(|r| r.trim_end_matches('x').to_string()) else {
        return Err(AgentError::Git(format!("`{session}` is not a session id")));
    };
    let refs = run_str(git(dir).args(["for-each-ref", "--format=%(refname)", &prefix]))?;
    let mut n = 0;
    for r in refs.lines().filter(|r| r.starts_with(&prefix)) {
        run(git(dir).args(["update-ref", "-d", r]))?;
        n += 1;
    }
    Ok(n)
}

/// Delete one checkpoint ref (missing is fine).
pub fn delete_ref(dir: &Path, refname: &str) -> Result<()> {
    if !refname.starts_with(REF_PREFIX) {
        return Err(AgentError::Git(format!("{refname} is not a checkpoint ref")));
    }
    run(git(dir).args(["update-ref", "-d", refname]))?;
    Ok(())
}

/// A commit id as stored by us: hex only (never an option or a revision expression).
fn check_id(id: &str) -> Result<()> {
    if (4..=64).contains(&id.len()) && id.chars().all(|c| c.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(AgentError::Git(format!("`{id}` is not a commit id")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::tests::repo;

    fn have_git() -> bool {
        Command::new("git").arg("--version").output().is_ok_and(|o| o.status.success())
    }

    fn sh(dir: &Path, args: &[&str]) -> String {
        let o = git(dir).args(["-c", "user.name=T", "-c", "user.email=t@t"]).args(args).output().unwrap();
        assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    fn r(session: &str, name: &str) -> String {
        ref_name(session, name).unwrap()
    }

    #[test]
    fn ref_names_are_checked() {
        assert_eq!(ref_name("123-ab-1", "t1-before").as_deref(), Some("refs/codecraft/checkpoints/123-ab-1/t1-before"));
        assert!(ref_name("../x", "a").is_none());
        assert!(ref_name("a", "-b").is_none());
        assert!(ref_name("a", "").is_none());
        assert!(ref_name("a b", "c").is_none());
        assert!(check_id("HEAD").is_err());
        assert!(check_id("--all").is_err());
        assert!(check_id("abcdef12").is_ok());
    }

    #[test]
    fn snapshot_leaves_the_users_index_branch_and_files_alone() {
        if !have_git() {
            return;
        }
        let repo = repo();
        let d = repo.path();
        std::fs::write(d.join("src/a.rs"), "fn a() { 1 }\n").unwrap();
        std::fs::write(d.join("new.txt"), "untracked\n").unwrap();
        std::fs::write(d.join("staged.txt"), "staged\n").unwrap();
        sh(d, &["add", "staged.txt"]);
        let status_before = sh(d, &["status", "--porcelain"]);
        let head_before = sh(d, &["rev-parse", "HEAD"]);
        let c = snapshot(d, &r("s1", "t1-before"), "turn 1").unwrap();
        assert_eq!(sh(d, &["status", "--porcelain"]), status_before);
        assert_eq!(sh(d, &["rev-parse", "HEAD"]), head_before);
        assert_eq!(sh(d, &["branch", "--list"]), "* main");
        assert_eq!(sh(d, &["stash", "list"]), "");
        // The snapshot has the untracked and modified files, not the ignored ones.
        assert_eq!(blob(d, &c, Path::new("new.txt")).unwrap().as_deref(), Some(&b"untracked\n"[..]));
        assert_eq!(blob(d, &c, Path::new("src/a.rs")).unwrap().as_deref(), Some(&b"fn a() { 1 }\n"[..]));
        std::fs::create_dir_all(d.join("target")).unwrap();
        std::fs::write(d.join("target/out"), "x").unwrap();
        let c2 = snapshot(d, &r("s1", "t1-after"), "turn 1 end").unwrap();
        assert!(changes(d, &c, &c2).unwrap().is_empty());
        // No temporary files left in .git.
        let leftovers: Vec<_> = std::fs::read_dir(d.join(".git"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with("codecraft-"))
            .collect();
        assert!(leftovers.is_empty());
        // Hidden from the user's branch list and log.
        assert!(!sh(d, &["log", "--oneline", "--branches"]).contains("turn"));
    }

    #[test]
    fn changes_and_rewind_round_trip() {
        if !have_git() {
            return;
        }
        let repo = repo();
        let d = repo.path();
        let before = snapshot(d, &r("s", "t1-before"), "t1").unwrap();
        // The "agent" edits, adds (in a new folder), and deletes.
        std::fs::write(d.join("src/a.rs"), "fn a() { changed }\n").unwrap();
        std::fs::create_dir_all(d.join("gen/deep")).unwrap();
        std::fs::write(d.join("gen/deep/new.rs"), "new\n").unwrap();
        std::fs::remove_file(d.join("keep.txt")).unwrap();
        let after = snapshot(d, &r("s", "t1-after"), "t1 end").unwrap();
        let mut ch = changes(d, &before, &after).unwrap();
        ch.sort_by(|a, b| a.rel.cmp(&b.rel));
        assert_eq!(
            ch,
            vec![
                TurnFile { rel: "gen/deep/new.rs".into(), change: ChangeKind::Added },
                TurnFile { rel: "keep.txt".into(), change: ChangeKind::Deleted },
                TurnFile { rel: "src/a.rs".into(), change: ChangeKind::Modified },
            ]
        );
        let index_before = std::fs::read(d.join(".git/index")).unwrap();
        let rep = restore(d, &before, &r("s", "rewind-1")).unwrap();
        assert_eq!(std::fs::read_to_string(d.join("src/a.rs")).unwrap(), "fn a() {}\n");
        assert_eq!(std::fs::read_to_string(d.join("keep.txt")).unwrap(), "keep\n");
        assert!(!d.join("gen").exists(), "empty folders the agent created are removed");
        assert_eq!(rep.deleted, vec![PathBuf::from("gen/deep/new.rs")]);
        assert_eq!(rep.restored.len(), 2);
        assert_eq!(std::fs::read(d.join(".git/index")).unwrap(), index_before, "index untouched");
        assert_eq!(sh(d, &["status", "--porcelain"]), "");
        // The rewind can be undone.
        restore(d, &rep.safety, &r("s", "rewind-2")).unwrap();
        assert_eq!(std::fs::read_to_string(d.join("src/a.rs")).unwrap(), "fn a() { changed }\n");
        assert_eq!(std::fs::read_to_string(d.join("gen/deep/new.rs")).unwrap(), "new\n");
        assert!(!d.join("keep.txt").exists());
        assert_eq!(delete_session(d, "s").unwrap(), 4);
        assert_eq!(sh(d, &["for-each-ref", "refs/codecraft"]), "");
    }

    #[test]
    fn scoped_to_a_subdirectory_and_ignores_codecraft_state() {
        if !have_git() {
            return;
        }
        let repo = repo();
        let d = repo.path();
        let sub = d.join("src");
        let before = snapshot(&sub, &r("s", "a"), "a").unwrap();
        std::fs::write(sub.join("a.rs"), "changed\n").unwrap();
        std::fs::write(d.join("keep.txt"), "outside the project\n").unwrap();
        std::fs::create_dir_all(sub.join(".codecraft")).unwrap();
        std::fs::write(sub.join(".codecraft/state.json"), "{}").unwrap();
        let after = snapshot(&sub, &r("s", "b"), "b").unwrap();
        let ch = changes(&sub, &before, &after).unwrap();
        assert_eq!(ch, vec![TurnFile { rel: "a.rs".into(), change: ChangeKind::Modified }]);
        restore(&sub, &before, &r("s", "c")).unwrap();
        assert_eq!(std::fs::read_to_string(sub.join("a.rs")).unwrap(), "fn a() {}\n");
        assert_eq!(std::fs::read_to_string(d.join("keep.txt")).unwrap(), "outside the project\n");
        assert!(sub.join(".codecraft/state.json").exists());
    }

    #[test]
    fn names_with_glob_characters_are_literal() {
        if !have_git() {
            return;
        }
        let repo = repo();
        let d = repo.path();
        std::fs::write(d.join("a[1].txt"), "one\n").unwrap();
        std::fs::write(d.join("a1.txt"), "keep me\n").unwrap();
        let before = snapshot(d, &r("s", "a"), "a").unwrap();
        std::fs::write(d.join("a[1].txt"), "two\n").unwrap();
        std::fs::write(d.join("a1.txt"), "user edit\n").unwrap();
        // Only `a[1].txt` differs from a snapshot taken with a1 at "user edit".
        let mid = snapshot(d, &r("s", "b"), "b").unwrap();
        std::fs::write(d.join("a[1].txt"), "three\n").unwrap();
        restore(d, &mid, &r("s", "c")).unwrap();
        assert_eq!(std::fs::read_to_string(d.join("a[1].txt")).unwrap(), "two\n");
        assert_eq!(std::fs::read_to_string(d.join("a1.txt")).unwrap(), "user edit\n");
        restore(d, &before, &r("s", "d")).unwrap();
        assert_eq!(std::fs::read_to_string(d.join("a[1].txt")).unwrap(), "one\n");
    }

    #[test]
    fn large_untracked_files_are_left_out_and_never_deleted() {
        if !have_git() {
            return;
        }
        let repo = repo();
        let d = repo.path();
        let big = d.join("data.bin");
        let f = std::fs::File::create(&big).unwrap();
        f.set_len(MAX_SNAPSHOT_FILE_BYTES + 1).unwrap();
        let before = snapshot(d, &r("s", "a"), "a").unwrap();
        assert_eq!(blob(d, &before, Path::new("data.bin")).unwrap(), None);
        assert_eq!(excluded_in(d, &before), vec![PathBuf::from("data.bin")]);
        // Later the file shrinks (now snapshotted); rewinding to `before` must not delete it.
        std::fs::write(&big, "small now").unwrap();
        restore(d, &before, &r("s", "b")).unwrap();
        assert_eq!(std::fs::read_to_string(&big).unwrap(), "small now");
    }

    #[test]
    fn works_in_a_repository_without_commits_and_rejects_bad_input() {
        if !have_git() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        sh(d, &["init", "-q"]);
        std::fs::write(d.join("x"), "1").unwrap();
        let a = snapshot(d, &r("s", "a"), "a").unwrap();
        std::fs::write(d.join("x"), "2").unwrap();
        restore(d, &a, &r("s", "b")).unwrap();
        assert_eq!(std::fs::read_to_string(d.join("x")).unwrap(), "1");
        assert!(snapshot(d, "refs/heads/main", "x").is_err());
        assert!(restore(d, "HEAD~1", &r("s", "c")).is_err());
        assert!(restore(d, "0123456789abcdef0123456789abcdef01234567", &r("s", "c")).is_err());
        assert!(blob(d, &a, Path::new("../etc/passwd")).is_err());
        assert!(delete_ref(d, "refs/heads/main").is_err());
    }
}
