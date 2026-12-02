//! Checks that must pass before meta deletes a worktree set.
//!
//! Removal deletes the whole set directory, so every repository inside it is
//! inspected, nested ones included, and so is anything outside a repository.

use anyhow::{Context, Result};
use meta_plugin::display::{escape, escape_path, program_output};
use std::path::{Path, PathBuf};

use super::git_ops::remove_worktree_repos;
use meta_core::git::{git, unpushed};
use meta_core::gitdir;
use meta_core::set_record::{self as record, SetRecord};

/// A linked worktree checkout inside a set, the git directory of the
/// repository it belongs to (where `git worktree remove` runs), and meta's
/// record of creating it, if it has one.
#[derive(Debug, Clone, PartialEq)]
pub struct Member {
    pub path: PathBuf,
    pub repo_git_dir: PathBuf,
    pub record: Option<SetRecord>,
}

/// What deleting a worktree set would destroy.
#[derive(Debug, Default, PartialEq)]
pub struct RemovalCheck {
    /// Every linked worktree in the set, nested and hidden ones included.
    pub members: Vec<Member>,
    /// Repositories that aren't linked worktrees, checkouts git can't
    /// inspect, and worktrees meta recorded for another set. No flag
    /// overrides these.
    pub blockers: Vec<String>,
    /// Work that deleting the set would lose. `--force` may discard it.
    pub unsaved: Vec<String>,
    /// Files outside every repository (part of `unsaved`).
    pub loose: Vec<PathBuf>,
    /// Records that can't be used (part of `blockers`). They block removal
    /// as a proof of ownership; a create rolling back the set it just
    /// claimed needs no such proof.
    pub unusable_records: Vec<String>,
    /// Worktrees without a record in a set whose other worktrees have one
    /// (part of `blockers`): meta didn't make them, so it doesn't delete
    /// them. A create rolling back may not have recorded every worktree yet.
    pub missing_records: Vec<String>,
    /// The members whose record can't be used.
    unusable_members: Vec<PathBuf>,
    /// Each checkout's complete git status, stranded commit ids, and the size
    /// and modification time of every file `unsaved` lists, so a re-check
    /// sees changes the abbreviated lines would hide, rewrites included.
    exact: Vec<String>,
}

impl RemovalCheck {
    #[cfg(test)]
    pub fn is_clear(&self) -> bool {
        self.blockers.is_empty() && self.unsaved.is_empty()
    }

    /// The blockers, but for worktrees without a record when `unrecorded`
    /// are the set creator's (a set its creator left half-made).
    pub fn blockers_but(&self, unrecorded: bool) -> impl Iterator<Item = &String> {
        self.blockers
            .iter()
            .filter(move |b| !unrecorded || !self.missing_records.contains(b))
    }

    /// Meta's record of creating the set, if a worktree in it has one. A
    /// record naming another set is a blocker, so without blockers every
    /// record found names this set.
    pub fn record(&self) -> Option<&SetRecord> {
        self.members.iter().find_map(|m| m.record.as_ref())
    }
}

/// Inspect a worktree set before deleting it.
///
/// Blocks on repositories that aren't linked worktrees (a `.git` directory or
/// link, a bare repository, or a `.git` file that doesn't name a linked
/// worktree of its repository) and on checkouts git cannot inspect. Reports
/// as unsaved: uncommitted or untracked changes, commits that no branch, tag
/// or remote ref holds, and files that no repository holds. Ignored files count as disposable, as
/// they do for `git worktree remove`. Blocks on a worktree whose record
/// (see [`record`]) names another set, such as a set nested in this one,
/// whose record can't be read, or that has no record while another worktree
/// of the set has one.
pub fn check_worktree_removal(wt_dir: &Path) -> Result<RemovalCheck> {
    let mut check = RemovalCheck::default();
    let set = wt_dir
        .canonicalize()
        .with_context(|| format!("Cannot resolve {}", escape_path(wt_dir)))?;
    // a set folder that is a link is the folder it leads to
    let wt_dir = if is_link(wt_dir) {
        set.as_path()
    } else {
        wt_dir
    };
    let root_owned = match git_entry(wt_dir)? {
        GitEntry::Worktree(dirs) => {
            add_member(&mut check, &set, wt_dir, dirs);
            true
        }
        GitEntry::Repository(why) => {
            check
                .blockers
                .push(format!("{}: {why}", escape_path(wt_dir)));
            return Ok(check);
        }
        GitEntry::None => false,
    };
    let mut loose = Vec::new();
    scan(&set, wt_dir, root_owned, &mut loose, &mut check)?;
    // A stable order, so two checks of an unchanged set compare equal.
    check.members.sort_by(|a, b| a.path.cmp(&b.path));
    loose.sort();

    // Another set's records are blockers already
    let mut records = check
        .members
        .iter()
        .filter_map(|m| m.record.as_ref().filter(|r| r.set == set));
    if let Some(first) = records.next() {
        if records.any(|r| r != first) {
            check.blockers.push(format!(
                "{}: its worktrees hold different records of meta creating it",
                escape_path(wt_dir)
            ));
        }
        let missing: Vec<String> = check
            .members
            .iter()
            .filter(|m| m.record.is_none() && !check.unusable_members.contains(&m.path))
            .map(|m| {
                format!(
                    "{}: meta has no record of creating it (made by hand, or its record was \
                     deleted); run 'git worktree remove' on it first",
                    relative_label(wt_dir, &m.path)
                )
            })
            .collect();
        check.blockers.extend(missing.iter().cloned());
        check.missing_records = missing;
    }
    check.blockers.sort();

    let paths: Vec<PathBuf> = check.members.iter().map(|m| m.path.clone()).collect();
    let asked = unpushed::Asked::new(std::slice::from_ref(&set));
    for member in &paths {
        let label = relative_label(wt_dir, member);
        match unsaved_work(member, &paths, Some(&asked)) {
            Ok((found, exact)) => {
                check
                    .unsaved
                    .extend(found.into_iter().map(|what| format!("{label}: {what}")));
                check.exact.push(exact);
            }
            // What meta can't inspect it doesn't delete, even with --force.
            Err(e) => check
                .blockers
                .push(format!("{label}: cannot verify ({e:#})")),
        }
    }
    if !loose.is_empty() {
        check.unsaved.push(format!(
            "{} not inside any repository: {}",
            plural(loose.len(), "file"),
            sample(&loose, |p| relative_label(wt_dir, p))
        ));
    }
    check
        .exact
        .extend(loose.iter().map(|path| file_fingerprint(path)));
    check.loose = loose;
    Ok(check)
}

fn is_link(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|meta| meta.is_symlink())
}

/// A file's path, size and modification time: enough to notice a rewrite.
fn file_fingerprint(path: &Path) -> String {
    match path.symlink_metadata() {
        Ok(meta) => format!(
            "{}\t{}\t{:?}",
            path.display(),
            meta.len(),
            meta.modified().ok()
        ),
        Err(e) => format!("{}\t{}", path.display(), e.kind()),
    }
}

/// Delete a set that [`check_worktree_removal`] inspected, and nothing else.
///
/// Checks the set again first and refuses if anything changed since `check`
/// (prune checks many sets before deleting any). Then deletes the files
/// outside every repository only if `force`, unregisters the checked
/// worktrees (stopping at the first failure), and removes the directories
/// left empty.
/// Anything outside the checked worktrees that is still there is reported
/// and left in place. meta doesn't lock out other processes, so a write into
/// the set during the deletion itself can still be lost.
pub fn delete_checked_set(
    wt_dir: &Path,
    check: &RemovalCheck,
    force: bool,
    verbose: bool,
) -> Result<()> {
    if check_worktree_removal(wt_dir)? != *check {
        anyhow::bail!(
            "{} changed after it was checked; left in place, check it again",
            escape_path(wt_dir)
        );
    }
    // Loose files first: git deletes each worktree's record with it, so a
    // set that fails here is still meta's to remove on a retry.
    if force {
        for path in &check.loose {
            remove_entry(path).with_context(|| format!("Cannot delete {}", escape_path(path)))?;
        }
    }
    // its owner file is beside the folder as named, a link or not
    let named = wt_dir.to_path_buf();
    // a set folder that is a link: what it leads to, then the link
    let link = is_link(wt_dir).then(|| wt_dir.to_path_buf());
    let real = match &link {
        Some(link) => link
            .canonicalize()
            .with_context(|| format!("Cannot resolve {}", escape_path(link)))?,
        None => wt_dir.to_path_buf(),
    };
    let wt_dir = real.as_path();
    remove_worktree_repos(&check.members, force, verbose)?;
    remove_empty_dirs(wt_dir)?;
    if let Some(link) = link.filter(|_| wt_dir.symlink_metadata().is_err()) {
        remove_entry(&link).with_context(|| format!("Cannot delete {}", escape_path(&link)))?;
    }
    if wt_dir.symlink_metadata().is_ok() {
        let left: Vec<PathBuf> = std::fs::read_dir(wt_dir)
            .map(|entries| entries.flatten().map(|e| e.path()).collect())
            .unwrap_or_default();
        anyhow::bail!(
            "{} could not be deleted completely (left in place: {}); new files may have \
             appeared in it, or some couldn't be removed",
            escape_path(wt_dir),
            sample(&left, |p| relative_label(wt_dir, p))
        );
    }
    meta_plugin::sets::forget(&named)
}

/// Delete a file or link. On Windows a link to a directory needs `remove_dir`.
fn remove_entry(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) if path.symlink_metadata().is_ok_and(|m| m.is_symlink()) => {
            std::fs::remove_dir(path).map_err(|_| e)
        }
        other => other,
    }
}

/// Remove `dir` and its subdirectories that hold nothing. Links aren't followed.
fn remove_empty_dirs(dir: &Path) -> Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("Cannot read {}", escape_path(dir))),
    };
    for entry in entries {
        let entry = entry.with_context(|| format!("Cannot read {}", escape_path(dir)))?;
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            remove_empty_dirs(&entry.path())?;
        }
    }
    // Fails harmlessly when something is left; the caller reports it.
    let _ = std::fs::remove_dir(dir);
    Ok(())
}

/// `record` as it reads after its workspace was moved: when the set and the
/// workspace it names are both gone, and `set` has the same place under some
/// folder as the set had under that workspace, that folder is the workspace
/// now. Every check then applies to where things are: whether the folder
/// is this workspace and the repository one of its own is still asked. A set
/// moved inside a workspace that is still there is not this.
fn followed_its_workspace(mut record: SetRecord, set: &Path) -> SetRecord {
    let gone = |path: &Path| path.symlink_metadata().is_err();
    if record.set == set || !gone(&record.set) || !gone(&record.project) {
        return record;
    }
    let Ok(place) = record.set.strip_prefix(&record.project) else {
        return record;
    };
    if !set.ends_with(place) {
        return record;
    }
    if let Some(project) = set.ancestors().nth(place.components().count()) {
        record.project = project.to_path_buf();
        record.set = set.to_path_buf();
    }
    record
}

/// Add the linked worktree at `path`, with its admin directory and its
/// repository's git directory, to the members of the set resolved to `set`.
fn add_member(
    check: &mut RemovalCheck,
    set: &Path,
    path: &Path,
    (admin, repo_git_dir): (PathBuf, PathBuf),
) {
    let record = match record::trusted(&admin, &repo_git_dir) {
        Ok(record) => record,
        Err(e) => {
            let why = format!(
                "{}: meta's record of it can't be used ({e:#})",
                escape_path(path)
            );
            check.unusable_records.push(why.clone());
            check.blockers.push(why);
            check.unusable_members.push(path.to_path_buf());
            None
        }
    };
    let record = record.map(|record| followed_its_workspace(record, set));
    if let Some(other) = record.as_ref().filter(|r| r.set != set) {
        check
            .blockers
            .push(if other.set.symlink_metadata().is_ok() {
                format!(
                    "{}: meta created it for another worktree set, {}; remove that one first",
                    escape_path(path),
                    escape_path(&other.set)
                )
            } else {
                format!(
                "{}: meta created it for a worktree set at {}, which is gone; was the set moved?",
                escape_path(path),
                escape_path(&other.set)
            )
            });
    }
    // git refuses to remove a locked worktree, which would stop a removal
    // halfway
    if admin.join("locked").symlink_metadata().is_ok() {
        check.blockers.push(format!(
            "{}: git has it locked; run 'git worktree unlock' on it first",
            escape_path(path)
        ));
    }
    check.members.push(Member {
        path: path.to_path_buf(),
        repo_git_dir,
        record,
    });
}

enum GitEntry {
    /// A linked worktree, with its admin directory and its repository's git
    /// directory.
    Worktree((PathBuf, PathBuf)),
    /// A repository of its own, or a checkout meta can't attribute to one.
    Repository(String),
    None,
}

fn git_entry(dir: &Path) -> Result<GitEntry> {
    let git = dir.join(".git");
    match git.symlink_metadata() {
        Ok(meta) if meta.is_file() => Ok(match gitdir::linked(dir) {
            Ok(linked) => GitEntry::Worktree((linked.admin, linked.common)),
            Err(e) => GitEntry::Repository(format!("not a linked worktree ({e:#})")),
        }),
        Ok(_) => Ok(GitEntry::Repository(
            "a git repository, not a linked worktree".to_string(),
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Ok(if gitdir::looks_like_git_dir(dir) {
                GitEntry::Repository("a bare git repository".to_string())
            } else {
                GitEntry::None
            })
        }
        Err(e) => Err(e).with_context(|| format!("Cannot inspect {}", escape_path(&git))),
    }
}

/// Walk the set without following links. `owned` means a repository above
/// `dir` accounts for its files.
fn scan(
    set: &Path,
    dir: &Path,
    owned: bool,
    loose: &mut Vec<PathBuf>,
    check: &mut RemovalCheck,
) -> Result<()> {
    let entries =
        std::fs::read_dir(dir).with_context(|| format!("Cannot read {}", escape_path(dir)))?;
    for entry in entries {
        let entry = entry.with_context(|| format!("Cannot read {}", escape_path(dir)))?;
        let path = entry.path();
        if entry.file_name() == ".git" {
            continue;
        }
        let file_type = entry
            .file_type()
            .with_context(|| format!("Cannot inspect {}", escape_path(&path)))?;
        if !file_type.is_dir() {
            if !owned {
                loose.push(path);
            }
            continue;
        }
        match git_entry(&path)? {
            GitEntry::Repository(why) => check
                .blockers
                .push(format!("{}: {why}", escape_path(&path))),
            GitEntry::Worktree(dirs) => {
                add_member(check, set, &path, dirs);
                scan(set, &path, true, loose, check)?;
            }
            GitEntry::None => scan(set, &path, owned, loose, check)?,
        }
    }
    Ok(())
}

/// What deleting the repository at `repo`, a checkout of its own, would
/// lose: uncommitted, untracked and hidden files, an operation in progress,
/// commits, tags and other refs on no remote, stashes, and its linked
/// worktrees. Empty when git shows nothing that isn't on a remote (ignored
/// files aside). Like `git worktree remove` and `git branch -d`, it counts
/// only what git keeps: commits only a reflog holds are ones git counts
/// discarded, and ignored files are disposable. On a remote means a branch
/// or tag of a configured remote has it when asked (`ask`, see
/// [`unpushed::advertised`]), and a tag or other ref that isn't a branch
/// needs the same name and object there. With `ask` None no remote is
/// asked: what the tracking refs of configured remotes have counts, as of
/// the last fetch, and tags and other refs count as held.
pub fn repo_holds(repo: &Path, ask: Option<&unpushed::Asked>) -> Result<Vec<String>> {
    let born = meta_core::git::lookup(repo, ["rev-parse", "--verify", "--quiet", "HEAD"])?;
    let mut found = match born {
        Some(_) => unsaved_work(repo, &[], None)?.0,
        // nothing committed on its branch yet: every file in it is the only copy
        None => {
            let status = ["status", "--porcelain", "--untracked-files=all"];
            match meta_core::git::run(repo, status)?.lines().count() {
                0 => vec!["a branch with no commits yet".to_string()],
                n => vec![format!(
                    "a branch with no commits yet, and {}",
                    plural(n, "file")
                )],
            }
        }
    };
    // Commits on no remote include those on no branch either
    found.retain(|what| !what.ends_with(STRANDED));
    let refs = unpushed::refs(repo)?;
    let mut tips: Vec<&str> = refs.iter().map(|r| r.oid.as_str()).collect();
    tips.extend(born.as_deref());
    let (live, when) = match ask {
        Some(asked) => (unpushed::advertised(repo, asked)?, ""),
        None => (unpushed::fetched(repo, &refs)?, " as of the last fetch"),
    };
    let covered: Vec<&str> = live.oids.iter().map(String::as_str).collect();
    let unpushed = unpushed::only_here(repo, &tips, &covered)?;
    if !unpushed.is_empty() {
        found.push(format!(
            "{} on no remote{when}: {}{}",
            plural(unpushed.len(), "commit"),
            sample(&unpushed, |line| escape(line).into_owned()),
            live.hint("prune again")
        ));
    }
    // a tag or other ref needs its name on a remote, a branch its commits
    let (tags, others): (Vec<_>, Vec<_>) = (refs.iter())
        .filter(|r| !r.name.starts_with("refs/heads/") && !r.name.starts_with("refs/remotes/"))
        .filter(|r| !live.refs.contains(&(r.oid.clone(), r.name.clone())))
        .partition(|r| r.name.starts_with("refs/tags/"));
    for (what, refs) in [("tag", tags), ("other ref", others)] {
        let names: Vec<&str> = (refs.iter())
            .map(|r| r.name.strip_prefix("refs/tags/").unwrap_or(&r.name))
            .collect();
        match ask {
            _ if names.is_empty() => {}
            None => found.push(format!(
                "{} no remote was asked about",
                plural(names.len(), what)
            )),
            Some(_) => found.push(format!(
                "{} on no remote: {}",
                plural(names.len(), what),
                sample(&names, |name| escape(name).into_owned())
            )),
        }
    }
    match meta_core::git::run(repo, ["stash", "list"])?
        .lines()
        .count()
    {
        0 => {}
        1 => found.push("1 stash".to_string()),
        n => found.push(format!("{n} stashes")),
    }
    // (`-z` needs git 2.36)
    let listed = meta_core::git::run(repo, ["worktree", "list", "--porcelain"])?;
    let worktrees: Vec<&str> = listed
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .skip(1)
        .collect();
    if !worktrees.is_empty() {
        found.push(format!(
            "{}: {}",
            plural(worktrees.len(), "linked worktree"),
            sample(&worktrees, |path| escape(path).into_owned())
        ));
    }
    Ok(found)
}

/// The files and folders git ignores in the checkout at `repo` (`.env`,
/// `target/`), which no remote has either: "ignored files: .env, target/",
/// or None when there are none. An ignored folder is named once.
pub fn repo_ignored(repo: &Path) -> Result<Option<String>> {
    let listed = meta_core::git::run(
        repo,
        [
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
        ],
    )?;
    let ignored: Vec<&str> = listed.split('\0').filter(|p| !p.is_empty()).collect();
    Ok((!ignored.is_empty()).then(|| {
        format!(
            "ignored files: {}",
            sample(&ignored, |path| escape(path).into_owned())
        )
    }))
}

/// How [`unsaved_work`] ends the line for commits that nothing holds.
const STRANDED: &str = "not on any branch, tag or remote";

/// Describe the work in one checkout that deleting it would lose, and return
/// git's complete output alongside for exact comparison.
fn unsaved_work(
    repo: &Path,
    members: &[PathBuf],
    asked: Option<&unpushed::Asked>,
) -> Result<(Vec<String>, String)> {
    let status = git_bytes(
        repo,
        &["status", "--porcelain", "-z", "--untracked-files=all"],
        "status",
    )?;
    // Exact, for the re-check: raw bytes, not a lossy decoding.
    let text = format!("{status:?}");
    // Paths stay raw bytes, so a file with any name is found again on disk.
    let mut modified: Vec<(String, PathBuf)> = Vec::new();
    let mut untracked: Vec<(String, PathBuf)> = Vec::new();
    let mut entries = status.split(|b| *b == 0).filter(|e| !e.is_empty());
    while let Some(entry) = entries.next() {
        let (Some(code), Some(path)) = (entry.get(..2), entry.get(3..)) else {
            continue;
        };
        if code.contains(&b'R') || code.contains(&b'C') {
            entries.next(); // the rename source
        }
        let shown = String::from_utf8_lossy(path).into_owned();
        let full = repo.join(path_from_bytes(
            path.strip_suffix(b"/").unwrap_or(path),
            NOT_UTF8,
        )?);
        if code != b"??" {
            modified.push((shown, full));
        } else if !members.contains(&full) {
            // Nested checkouts show up as untracked; they are checked separately.
            untracked.push((shown, full));
        }
    }
    let hidden = hidden_files(repo)?;

    let mut found = Vec::new();
    for (files, what) in [
        (&modified, "with uncommitted changes"),
        (&untracked, "untracked"),
        (
            &hidden,
            "git is told not to check (assume-unchanged or skip-worktree)",
        ),
    ] {
        if !files.is_empty() {
            found.push(format!(
                "{} {what}: {}",
                plural(files.len(), "file"),
                sample(files, |(shown, _)| escape(shown).into_owned())
            ));
        }
    }
    let operation = operation_in_progress(repo)?;
    if let Some(op) = operation {
        found.push(format!(
            "a {op} is in progress (its state, such as an autostash, would be lost)"
        ));
    }

    // On no ref that stays here: only then are remotes asked (`asked`)
    let refs = unpushed::refs(repo)?;
    let here: Vec<&str> = (refs.iter())
        .filter(|r| r.covers && !r.name.starts_with("refs/remotes/"))
        .map(|r| r.oid.as_str())
        .collect();
    let commits = unpushed::only_here(repo, &["HEAD"], &here)?.join("\n");
    let (mut stranded, mut why) = (commits.lines().count(), String::new());
    match asked
        .filter(|_| stranded > 0)
        .map(|a| unpushed::advertised(repo, a))
    {
        Some(Ok(live)) => {
            let covered = [here, live.oids.iter().map(String::as_str).collect()].concat();
            stranded = unpushed::only_here(repo, &["HEAD"], &covered)?.len();
            why = live.hint("check again");
        }
        Some(Err(e)) => {
            why = format!(
                " ({})",
                meta_plugin::display::escape_lines(&format!("{e:#}"))
            )
        }
        None => {}
    }
    if stranded > 0 {
        found.push(format!("{} {STRANDED}{why}", plural(stranded, "commit")));
    }
    // Staged content, which the status codes alone don't show.
    let staged = git_bytes(
        repo,
        &["diff", "--cached", "--raw", "-z", "--no-renames"],
        "diff --cached",
    )?;
    let staged = String::from_utf8_lossy(&staged).into_owned();
    let files: Vec<String> = modified
        .iter()
        .chain(&untracked)
        .chain(&hidden)
        .map(|(_, path)| file_fingerprint(path))
        .collect();
    Ok((
        found,
        format!(
            "{}\0{text}\0{commits}\0{staged}\0{}\0{operation:?}",
            repo.display(),
            files.join("\n")
        ),
    ))
}

/// Tracked files git is told not to look at (assume-unchanged or
/// skip-worktree) that are on disk: `git status` can't see changes to them,
/// so meta counts them as unsaved instead of guessing. Files absent from
/// disk (a sparse checkout) hold nothing.
fn hidden_files(repo: &Path) -> Result<Vec<(String, PathBuf)>> {
    let listed = git_bytes(repo, &["ls-files", "-v", "-z"], "ls-files")?;
    // Entries are "<tag> <path>"; a lowercase tag means assume-unchanged,
    // "S" skip-worktree.
    let mut hidden = Vec::new();
    for entry in listed.split(|b| *b == 0) {
        let Some((tag, rest)) = entry.split_first() else {
            continue;
        };
        let Some(path) = rest.strip_prefix(b" ") else {
            continue;
        };
        if tag.is_ascii_lowercase() || *tag == b'S' {
            let full = repo.join(path_from_bytes(path, NOT_UTF8)?);
            if full.symlink_metadata().is_ok() {
                hidden.push((String::from_utf8_lossy(path).into_owned(), full));
            }
        }
    }
    Ok(hidden)
}

/// What git printed for `args` in `repo`; an error, with git's own words,
/// when it fails. `what` names the command in the message.
fn git_bytes(repo: &Path, args: &[&str], what: &str) -> Result<Vec<u8>> {
    let output = git(repo)
        .args(args)
        .output()
        .with_context(|| format!("cannot run git {what}"))?;
    anyhow::ensure!(
        output.status.success(),
        "git {what} failed:{}",
        program_output(&output.stderr)
    );
    Ok(output.stdout)
}

/// What [`path_from_bytes`] says, outside Unix, of a path git printed that
/// isn't UTF-8.
const NOT_UTF8: &str = "git printed a path that isn't UTF-8";

/// A path git printed as raw bytes. Outside Unix, git writes UTF-8; a path
/// that isn't is an error saying `not_utf8`.
#[cfg_attr(
    unix,
    expect(unused_variables, reason = "on Unix every path is valid bytes")
)]
pub(super) fn path_from_bytes(bytes: &[u8], not_utf8: &'static str) -> Result<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        std::str::from_utf8(bytes)
            .map(PathBuf::from)
            .context(not_utf8)
    }
}

/// The operation in progress in a checkout, if any. Its state (a rebase's
/// autostash, say) lives in the worktree's git directory, which removal
/// deletes.
fn operation_in_progress(repo: &Path) -> Result<Option<&'static str>> {
    let output = git(repo)
        .args(["rev-parse", "--git-dir"])
        .output()
        .context("cannot run git rev-parse")?;
    anyhow::ensure!(
        output.status.success(),
        "git rev-parse --git-dir failed:{}",
        program_output(&output.stderr)
    );
    let git_dir = repo.join(String::from_utf8_lossy(&output.stdout).trim_end_matches(['\n', '\r']));
    let markers = [
        ("rebase-merge", "rebase"),
        ("rebase-apply", "rebase or am"),
        ("MERGE_HEAD", "merge"),
        ("CHERRY_PICK_HEAD", "cherry-pick"),
        ("REVERT_HEAD", "revert"),
        ("sequencer", "cherry-pick or revert"),
        ("BISECT_START", "bisect"),
    ];
    Ok(markers
        .into_iter()
        .find(|(marker, _)| git_dir.join(marker).symlink_metadata().is_ok())
        .map(|(_, name)| name))
}

pub(super) fn relative_label(root: &Path, path: &Path) -> String {
    match path.strip_prefix(root) {
        Ok(rel) if rel.as_os_str().is_empty() => ".".to_string(),
        Ok(rel) => escape_path(rel).to_string(),
        Err(_) => escape_path(path).to_string(),
    }
}

fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

/// The first few items, so a huge list stays readable.
fn sample<T>(items: &[T], show: impl Fn(&T) -> String) -> String {
    const SHOWN: usize = 3;
    let mut text = items
        .iter()
        .take(SHOWN)
        .map(show)
        .collect::<Vec<_>>()
        .join(", ");
    if items.len() > SHOWN {
        text.push_str(&format!(", and {} more", items.len() - SHOWN));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use meta_plugin::testing::Sandbox;

    /// A source repo with one commit and a linked worktree of it at `wt`.
    fn repo_with_worktree(sandbox: &Sandbox, root: &Path, name: &str, wt: &Path) {
        let source = root.join(name);
        sandbox.repo(&source);
        std::fs::create_dir_all(wt.parent().unwrap()).unwrap();
        sandbox.git(
            &source,
            &["worktree", "add", "-q", "-b", name, wt.to_str().unwrap()],
        );
    }

    #[test]
    fn repo_holds_names_what_only_this_clone_has() {
        let sandbox = meta_plugin::testing::isolated!();
        let tmp = sandbox.work();
        let (repo, remote) = (tmp.join("repo"), tmp.join("remote.git"));
        std::fs::create_dir(&repo).unwrap();
        sandbox.git(&repo, &["init", "-q"]);
        std::fs::write(repo.join("a.txt"), "a").unwrap();
        assert_eq!(
            repo_holds(&repo, Some(&unpushed::Asked::default())).unwrap(),
            ["a branch with no commits yet, and 1 file"]
        );

        sandbox.git(&repo, &["add", "a.txt"]);
        sandbox.git(&repo, &["commit", "-q", "-m", "first"]);
        sandbox.git(&tmp, &["clone", "-q", "--bare", "repo", "remote.git"]);
        sandbox.git(
            &repo,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        sandbox.git(&repo, &["fetch", "-q", "origin"]);
        assert!(repo_holds(&repo, Some(&unpushed::Asked::default()))
            .unwrap()
            .is_empty());

        // a commit on a local branch only, a stash and a worktree
        sandbox.git(&repo, &["switch", "-q", "-c", "holds-topic"]);
        sandbox.git(&repo, &["commit", "-q", "--allow-empty", "-m", "mine"]);
        std::fs::write(repo.join("a.txt"), "b").unwrap();
        sandbox.git(&repo, &["stash", "-q"]);
        let wt = tmp.join("wt");
        sandbox.git(&repo, &["worktree", "add", "-q", wt.to_str().unwrap()]);
        // and one on no branch at all, counted once
        sandbox.git(&repo, &["switch", "-q", "--detach"]);
        sandbox.git(&repo, &["commit", "-q", "--allow-empty", "-m", "loose"]);
        let held = repo_holds(&repo, Some(&unpushed::Asked::default()))
            .unwrap()
            .join("; ");
        assert!(held.contains("2 commits on no remote: "), "{held}");
        assert!(held.contains("mine") && held.contains("loose"), "{held}");
        assert!(held.contains("1 stash"), "{held}");
        assert!(held.contains("1 linked worktree: "), "{held}");
        assert!(!held.contains(STRANDED), "{held}");
    }

    #[test]
    fn repo_holds_names_a_tag_no_remote_has() {
        let sandbox = meta_plugin::testing::isolated!();
        let tmp = sandbox.work();
        let remote = tmp.join("remote.git");
        sandbox.git(&tmp, &["init", "-q", "--bare", "remote.git"]);
        sandbox.git(&tmp, &["clone", "-q", remote.to_str().unwrap(), "repo"]);
        let repo = tmp.join("repo");
        sandbox.git(&repo, &["commit", "-q", "--allow-empty", "-m", "first"]);
        sandbox.git(&repo, &["push", "-q", "origin", "HEAD"]);
        sandbox.git(&repo, &["tag", "-a", "v1", "-m", "pushed"]);
        sandbox.git(&repo, &["push", "-q", "origin", "v1"]);
        assert!(repo_holds(&repo, Some(&unpushed::Asked::default()))
            .unwrap()
            .is_empty());
        // on a pushed commit, its own object is on no remote
        sandbox.git(&repo, &["tag", "-a", "v2", "-m", "only here"]);
        assert_eq!(
            repo_holds(&repo, Some(&unpushed::Asked::default())).unwrap(),
            ["1 tag on no remote: v2"]
        );
        // one the remote has under the same name, but another object
        sandbox.git(&repo, &["tag", "-f", "-a", "v1", "-m", "moved"]);
        let held = repo_holds(&repo, Some(&unpushed::Asked::default()))
            .unwrap()
            .join("; ");
        assert!(held.contains("2 tags on no remote: "), "{held}");
        // a remote that can't be asked: nothing is taken for pushed
        std::fs::remove_dir_all(&remote).unwrap();
        assert!(repo_holds(&repo, Some(&unpushed::Asked::default())).is_err());
    }

    /// A clone of a new bare remote with one pushed commit on main.
    fn pushed_clone(sandbox: &Sandbox) -> (PathBuf, PathBuf) {
        let tmp = sandbox.work();
        let (repo, remote) = (tmp.join("repo"), tmp.join("remote.git"));
        sandbox.git(&tmp, &["init", "-q", "--bare", "-b", "main", "remote.git"]);
        sandbox.git(&tmp, &["clone", "-q", remote.to_str().unwrap(), "repo"]);
        sandbox.git(&repo, &["commit", "-q", "--allow-empty", "-m", "first"]);
        sandbox.git(&repo, &["push", "-q", "origin", "HEAD:main"]);
        (repo, remote)
    }

    #[test]
    fn repo_holds_counts_only_what_a_remote_has_now() {
        let sandbox = meta_plugin::testing::isolated!();
        let (repo, remote) = pushed_clone(&sandbox);
        // the remote moved on: kept until fetched
        let tmp = repo.parent().unwrap();
        sandbox.git(tmp, &["clone", "-q", "remote.git", "other"]);
        sandbox.git(
            &tmp.join("other"),
            &["commit", "-q", "--allow-empty", "-m", "2"],
        );
        sandbox.git(&tmp.join("other"), &["push", "-q"]);
        let held = repo_holds(&repo, Some(&unpushed::Asked::default())).unwrap();
        assert!(
            held.join("").contains("git fetch, then prune again"),
            "{held:?}"
        );
        sandbox.git(&repo, &["fetch", "-q"]);
        assert!(repo_holds(&repo, Some(&unpushed::Asked::default()))
            .unwrap()
            .is_empty());
        sandbox.git(&repo, &["switch", "-q", "-c", "feat"]);
        sandbox.git(&repo, &["commit", "-q", "--allow-empty", "-m", "only copy"]);
        sandbox.git(&repo, &["push", "-q", "origin", "feat"]);
        assert!(repo_holds(&repo, Some(&unpushed::Asked::default()))
            .unwrap()
            .is_empty());
        // deleted on the remote, not fetched since: origin/feat is stale
        sandbox.git(&remote, &["branch", "-q", "-D", "feat"]);
        let held = repo_holds(&repo, Some(&unpushed::Asked::default()))
            .unwrap()
            .join("; ");
        assert!(held.contains("1 commit on no remote: "), "{held}");
        assert!(held.contains("only copy"), "{held}");
        // a tracking ref of a remote that is no longer configured
        sandbox.git(&repo, &["push", "-q", "origin", "feat"]);
        let tree = sandbox.git(&repo, &["write-tree"]);
        let ghost = sandbox.git(
            &repo,
            &["commit-tree", "-p", "HEAD", "-m", "ghost", tree.trim()],
        );
        sandbox.git(
            &repo,
            &["update-ref", "refs/remotes/gone/topic", ghost.trim()],
        );
        let held = repo_holds(&repo, Some(&unpushed::Asked::default()))
            .unwrap()
            .join("; ");
        assert!(
            held.contains("1 commit on no remote: ") && held.contains("ghost"),
            "{held}"
        );
    }

    #[test]
    fn a_remote_that_goes_with_the_repo_covers_nothing() {
        let sandbox = meta_plugin::testing::isolated!();
        let (repo, _) = pushed_clone(&sandbox);
        sandbox.git(&repo, &["switch", "-q", "-c", "feat"]);
        sandbox.git(&repo, &["commit", "-q", "--allow-empty", "-m", "only copy"]);
        let tmp = repo.parent().unwrap();
        let shared = tmp.join("shared.git");
        let at = |dir: &Path| dir.to_str().unwrap().to_string();
        let share = |from, to| sandbox.git(tmp, &["clone", "-q", "--bare", "--shared", from, to]);
        share("repo", "shared.git");
        share("shared.git", "shared2.git");
        share("repo", "quoted.git");
        share("repo", "unread.git");
        // an alternates file that can't be read
        let unread = tmp.join("unread.git/objects/info/alternates");
        std::fs::remove_file(&unread).unwrap();
        std::fs::create_dir(&unread).unwrap();
        // an alternate as git C-quotes it
        let objects = at(&repo.join(".git/objects")).replace('\\', "\\\\");
        let alternates = tmp.join("quoted.git/objects/info/alternates");
        std::fs::write(alternates, format!("\"{objects}\"\n")).unwrap();
        let file = format!("file://{}", at(&repo));
        let clone = |how, to| sandbox.git(tmp, &["clone", "-q", "--bare", how, &file, to]);
        clone("--depth=1", "shallow.git");
        sandbox.git(&repo, &["config", "uploadpack.allowFilter", "true"]);
        clone("--filter=blob:none", "partial.git");
        sandbox.git(&repo, &["init", "-q", "--bare", ".git/backup.git"]);
        sandbox.git(&repo, &["init", "-q", "--bare", " b"]);
        let url_path = at(tmp).replace('\\', "/");
        let cases = [
            // itself, %-encoded, then another URL git doesn't use
            vec![
                format!(
                    "file://localhost/{}/%72epo",
                    url_path.trim_start_matches('/')
                ),
                "https://x.invalid/a".into(),
            ],
            // a bare repo in its .git, named without the suffix
            vec![".git/backup".into()],
            // one whose name starts with a space
            vec![" b".into()],
            // a URL git rewrites to itself
            vec!["https://x.invalid/b".into()],
            // a repo outside that borrows its objects, or borrows from one
            vec![at(&shared)],
            vec![at(&tmp.join("shared2.git"))],
            vec![at(&tmp.join("quoted.git"))],
            vec![at(&tmp.join("unread.git"))],
            // a shallow or partial one: what it has can't be told
            vec![at(&tmp.join("shallow.git"))],
            vec![at(&tmp.join("partial.git"))],
        ];
        let rewrite = format!("url.{}.insteadOf", at(&repo));
        sandbox.git(&repo, &["config", &rewrite, "https://x.invalid/b"]);
        for urls in cases {
            sandbox.git(&repo, &["config", "--unset-all", "remote.origin.url"]);
            for url in &urls {
                sandbox.git(&repo, &["config", "--add", "remote.origin.url", url]);
            }
            if [".git/backup", " b"].contains(&urls[0].as_str()) {
                sandbox.git(&repo, &["push", "-q", "origin", "feat"]);
            }
            let held = repo_holds(
                &repo,
                Some(&unpushed::Asked::new(std::slice::from_ref(&repo))),
            );
            let held = held.map(|h| h.join("; "));
            assert!(
                held.as_ref().is_ok_and(|h| h.contains("only copy")),
                "{urls:?}: {held:?}"
            );
        }
        // this host, which can't be told from the repo itself
        let url = "http://localhost:9/x.git";
        sandbox.git(&repo, &["remote", "set-url", "origin", url]);
        let held = repo_holds(&repo, Some(&unpushed::Asked::default()));
        let held = format!("{:#}", held.unwrap_err());
        assert!(
            held.contains("remote origin can't be asked: it is this host"),
            "{held}"
        );
        // a graft makes a pushed commit a child of one only here
        let remote = at(&tmp.join("remote.git"));
        sandbox.git(&repo, &["remote", "set-url", "origin", &remote]);
        sandbox.git(&repo, &["push", "-q", "origin", "feat"]);
        let tree = sandbox.git(&repo, &["write-tree"]);
        let lone = sandbox.git(&repo, &["commit-tree", "-m", "lone", tree.trim()]);
        sandbox.git(&repo, &["update-ref", "refs/heads/lone", lone.trim()]);
        let graft = sandbox.git(&repo, &["rev-parse", "feat", "main", "lone"]);
        let graft = format!("{}\n", graft.trim().replace('\n', " "));
        std::fs::write(repo.join(".git/info/grafts"), graft).unwrap();
        // (a git that dropped grafts sees lone as it is)
        let held = format!("{:?}", repo_holds(&repo, Some(&unpushed::Asked::default())));
        assert!(held.contains("grafted") || held.contains("lone"), "{held}");
    }

    #[test]
    fn repo_holds_counts_every_ref() {
        let sandbox = meta_plugin::testing::isolated!();
        let (repo, _) = pushed_clone(&sandbox);
        let tree = sandbox.git(&repo, &["write-tree"]);
        let wip = sandbox.git(
            &repo,
            &["commit-tree", "-p", "HEAD", "-m", "wip", tree.trim()],
        );
        sandbox.git(&repo, &["update-ref", "refs/wip/x", wip.trim()]);
        sandbox.git(&repo, &["notes", "add", "-m", "a note", "HEAD"]);
        let held = repo_holds(&repo, Some(&unpushed::Asked::default()))
            .unwrap()
            .join("; ");
        assert!(held.contains("wip"), "{held}");
        assert!(held.contains("refs/wip/x"), "{held}");
        assert!(held.contains("refs/notes/commits"), "{held}");
    }

    #[test]
    fn repo_holds_names_a_remote_that_cannot_be_asked() {
        let sandbox = meta_plugin::testing::isolated!();
        let (repo, remote) = pushed_clone(&sandbox);
        std::fs::remove_dir_all(&remote).unwrap();
        let err = format!(
            "{:#}",
            repo_holds(&repo, Some(&unpushed::Asked::default())).unwrap_err()
        );
        assert!(err.contains("remote origin can't be asked"), "{err}");
    }

    #[test]
    fn repo_ignored_names_what_git_ignores() {
        let sandbox = meta_plugin::testing::isolated!();
        let repo = sandbox.work().join("repo");
        std::fs::create_dir(&repo).unwrap();
        sandbox.git(&repo, &["init", "-q"]);
        std::fs::write(repo.join(".gitignore"), ".env\ndata/\n").unwrap();
        assert_eq!(repo_ignored(&repo).unwrap(), None);
        std::fs::write(repo.join(".env"), "SECRET=1").unwrap();
        std::fs::create_dir(repo.join("data")).unwrap();
        std::fs::write(repo.join("data/a.db"), "").unwrap();
        std::fs::write(repo.join("data/b.db"), "").unwrap();
        // a folder is named once, not file by file
        assert_eq!(
            repo_ignored(&repo).unwrap().as_deref(),
            Some("ignored files: .env, data/")
        );
    }

    #[test]
    fn clean_nested_set_is_clear() {
        let sandbox = meta_plugin::testing::isolated!();
        let tmp = sandbox.work();
        let set = tmp.join("set");
        repo_with_worktree(&sandbox, &tmp, "root", &set);
        repo_with_worktree(&sandbox, &tmp, "leaf", &set.join("sub/leaf"));
        repo_with_worktree(&sandbox, &tmp, "hidden", &set.join(".scratch/leaf"));

        let check = check_worktree_removal(&set).unwrap();
        assert!(check.is_clear(), "{check:?}");
        let mut members: Vec<_> = check.members.iter().map(|m| m.path.clone()).collect();
        members.sort();
        assert_eq!(
            members,
            [
                set.clone(),
                set.join(".scratch").join("leaf"),
                set.join("sub").join("leaf")
            ]
        );
    }

    fn set_record(set: &Path) -> SetRecord {
        SetRecord {
            set: set.canonicalize().unwrap(),
            project: set.to_path_buf(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            ephemeral: false,
            ttl_seconds: None,
            custom: Default::default(),
        }
    }

    fn mark(checkout: &Path, record: &SetRecord) {
        record::write(&gitdir::linked(checkout).unwrap().admin, record).unwrap();
    }

    #[test]
    fn records_name_their_set_and_block_any_other() {
        let sandbox = meta_plugin::testing::isolated!();
        let tmp = sandbox.work();
        let set = tmp.join("set");
        repo_with_worktree(&sandbox, &tmp, "root", &set);
        repo_with_worktree(&sandbox, &tmp, "leaf", &set.join("leaf"));
        // A worktree git made by hand carries no record
        let check = check_worktree_removal(&set).unwrap();
        assert!(check.is_clear() && check.record().is_none(), "{check:?}");

        let record = set_record(&set);
        mark(&set, &record);
        // In a set meta made, a worktree without a record is not meta's
        let check = check_worktree_removal(&set).unwrap();
        assert_eq!(check.missing_records.len(), 1, "{check:?}");
        assert!(check.missing_records[0].starts_with("leaf: meta has no record"));
        assert_eq!(check.blockers, check.missing_records);
        mark(&set.join("leaf"), &record);
        let check = check_worktree_removal(&set).unwrap();
        assert!(check.is_clear(), "{check:?}");
        assert_eq!(check.record(), Some(&record));

        // A set nested in this one is another set's
        let inner = set.join("inner");
        repo_with_worktree(&sandbox, &tmp, "inner", &inner);
        mark(&inner, &set_record(&inner));
        let check = check_worktree_removal(&set).unwrap();
        assert_eq!(check.blockers.len(), 1, "{check:?}");
        assert!(
            check.blockers[0].contains("another worktree set"),
            "{check:?}"
        );
        // and the inner set is clear on its own
        assert!(check_worktree_removal(&inner).unwrap().is_clear());
    }

    #[test]
    fn records_that_differ_or_sit_outside_git_layout_block() {
        let sandbox = meta_plugin::testing::isolated!();
        let tmp = sandbox.work();
        let set = tmp.join("set");
        repo_with_worktree(&sandbox, &tmp, "root", &set);
        repo_with_worktree(&sandbox, &tmp, "leaf", &set.join("leaf"));
        let record = set_record(&set);
        mark(&set, &record);
        let mut later = record.clone();
        later.ttl_seconds = Some(0);
        mark(&set.join("leaf"), &later);
        let check = check_worktree_removal(&set).unwrap();
        assert!(
            check
                .blockers
                .iter()
                .any(|b| b.contains("different records")),
            "{check:?}"
        );

        // A checkout pointing at a copied admin directory with a record in
        // it: the backlink holds, but git doesn't keep it there
        let fake = tmp.join("fake");
        repo_with_worktree(&sandbox, &tmp, "real", &fake.join("real"));
        let admin = gitdir::linked(&fake.join("real")).unwrap().admin;
        let copy = fake.join("admin");
        std::fs::create_dir(&copy).unwrap();
        for file in ["HEAD", "commondir", "gitdir"] {
            std::fs::copy(admin.join(file), copy.join(file)).unwrap();
        }
        let common = std::fs::read_to_string(admin.join("commondir")).unwrap();
        std::fs::write(
            copy.join("commondir"),
            admin.join(common.trim()).to_str().unwrap(),
        )
        .unwrap();
        std::fs::write(
            fake.join("real/.git"),
            format!("gitdir: {}", copy.display()),
        )
        .unwrap();
        mark(&fake.join("real"), &set_record(&fake));
        let check = check_worktree_removal(&fake).unwrap();
        assert!(check.record().is_none(), "{check:?}");
        assert!(
            check
                .blockers
                .iter()
                .any(|b| b.contains("not where git keeps")),
            "{check:?}"
        );
        // nor does `add` find it to copy into the worktrees it adds
        assert!(record::member(&fake.join("real")).is_err());
        assert_eq!(record::find(&fake, [fake.join("real")]), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_record_is_trusted_when_the_worktrees_dir_is_a_link() {
        let sandbox = meta_plugin::testing::isolated!();
        let tmp = sandbox.work();
        let source = tmp.join("root");
        sandbox.repo(&source);
        std::fs::create_dir(source.join(".git/real-worktrees")).unwrap();
        std::os::unix::fs::symlink("real-worktrees", source.join(".git/worktrees")).unwrap();
        let set = tmp.join("set");
        sandbox.git(
            &source,
            &["worktree", "add", "-q", "-b", "s", set.to_str().unwrap()],
        );
        let record = set_record(&set);
        mark(&set, &record);
        let check = check_worktree_removal(&set).unwrap();
        assert!(check.is_clear(), "{check:?}");
        assert_eq!(check.record(), Some(&record));
    }

    #[test]
    fn a_locked_worktree_blocks() {
        let sandbox = meta_plugin::testing::isolated!();
        let tmp = sandbox.work();
        let set = tmp.join("set");
        repo_with_worktree(&sandbox, &tmp, "root", &set);
        sandbox.git(
            &tmp.join("root"),
            &["worktree", "lock", set.to_str().unwrap()],
        );
        let check = check_worktree_removal(&set).unwrap();
        assert!(
            check.blockers.iter().any(|b| b.contains("locked")),
            "{check:?}"
        );
    }

    #[test]
    fn reports_dirty_nested_repo_loose_files_and_primary_checkouts() {
        let sandbox = meta_plugin::testing::isolated!();
        let tmp = sandbox.work();
        let set = tmp.join("set");
        repo_with_worktree(&sandbox, &tmp, "leaf", &set.join("sub/leaf"));
        std::fs::write(set.join("sub/leaf/new.txt"), "work").unwrap();
        std::fs::write(set.join("notes.txt"), "work").unwrap();
        std::fs::create_dir_all(set.join("clone")).unwrap();
        sandbox.git(&set.join("clone"), &["init", "-q"]);
        sandbox.git(&set, &["init", "-q", "--bare", "mirror.git"]);
        // a bare repository whose HEAD was damaged still holds its objects
        sandbox.git(&set, &["init", "-q", "--bare", "damaged.git"]);
        std::fs::write(set.join("damaged.git/HEAD"), "").unwrap();

        let check = check_worktree_removal(&set).unwrap();
        let blockers = check.blockers.join("\n");
        assert_eq!(check.blockers.len(), 3, "{blockers}");
        assert!(blockers.contains("clone") && blockers.contains("mirror.git"));
        assert!(blockers.contains("damaged.git"), "{blockers}");
        let unsaved = check.unsaved.join("\n").replace('\\', "/");
        assert!(
            unsaved.contains("sub/leaf: 1 file untracked: new.txt"),
            "{unsaved}"
        );
        assert!(
            unsaved.contains("not inside any repository: notes.txt"),
            "{unsaved}"
        );
    }

    #[test]
    fn reports_commits_only_a_detached_head_holds() {
        let sandbox = meta_plugin::testing::isolated!();
        let tmp = sandbox.work();
        let set = tmp.join("set");
        repo_with_worktree(&sandbox, &tmp, "root", &set);
        sandbox.git(&set, &["checkout", "-q", "--detach"]);
        sandbox.git(
            &set,
            &["commit", "-q", "--allow-empty", "-m", "detached work"],
        );
        // pushed, then deleted on the remote unfetched: origin/tmp is stale;
        // and a ref of this worktree only, deleted with it
        sandbox.git(&tmp, &["clone", "-q", "--bare", "root", "remote.git"]);
        sandbox.git(&set, &["remote", "add", "origin", "../remote.git"]);
        sandbox.git(&set, &["push", "-q", "origin", "HEAD:refs/heads/tmp"]);
        sandbox.git(&tmp.join("remote.git"), &["branch", "-q", "-D", "tmp"]);
        sandbox.git(&set, &["update-ref", "refs/worktree/keep", "HEAD"]);
        // the primary checkout as a remote: its alias of origin/tmp
        let alias = [
            "symbolic-ref",
            "refs/heads/alias",
            "refs/remotes/origin/tmp",
        ];
        sandbox.git(&set, &alias);
        let root = tmp.join("root");
        sandbox.git(&set, &["remote", "add", "primary", root.to_str().unwrap()]);

        let check = check_worktree_removal(&set).unwrap();
        assert_eq!(
            check.unsaved,
            [".: 1 commit not on any branch, tag or remote"]
        );
    }

    #[test]
    fn delete_checked_set_refuses_files_that_appeared_after_the_check() {
        let sandbox = meta_plugin::testing::isolated!();
        let tmp = sandbox.work();
        let set = tmp.join("set");
        repo_with_worktree(&sandbox, &tmp, "leaf", &set.join("sub/leaf"));
        std::fs::write(set.join("notes.txt"), "work").unwrap();
        let check = check_worktree_removal(&set).unwrap();
        std::fs::write(set.join("sub/late.txt"), "written after the check").unwrap();

        let err = delete_checked_set(&set, &check, true, false).unwrap_err();
        assert!(
            err.to_string().contains("changed after it was checked"),
            "{err}"
        );
        for kept in ["sub/late.txt", "notes.txt", "sub/leaf/.git"] {
            assert!(set.join(kept).exists(), "{kept}");
        }

        std::fs::remove_file(set.join("sub/late.txt")).unwrap();
        let check = check_worktree_removal(&set).unwrap();
        assert_eq!(check.loose, [set.join("notes.txt")]);
        delete_checked_set(&set, &check, true, false).unwrap();
        assert!(!set.exists(), "--force discards the checked loose file");
    }

    #[test]
    fn recheck_sees_changes_the_summary_hides() {
        let sandbox = meta_plugin::testing::isolated!();
        let tmp = sandbox.work();
        let set = tmp.join("set");
        repo_with_worktree(&sandbox, &tmp, "root", &set);
        for name in ["a", "b", "c", "d"] {
            std::fs::write(set.join(name), "x").unwrap();
        }
        let before = check_worktree_removal(&set).unwrap();
        std::fs::rename(set.join("d"), set.join("e")).unwrap();
        let after = check_worktree_removal(&set).unwrap();
        assert_eq!(before.unsaved, after.unsaved, "the summary looks the same");
        assert_ne!(before, after);
    }

    #[test]
    fn a_worktree_of_a_bare_repository_is_clear() {
        let sandbox = meta_plugin::testing::isolated!();
        let tmp = sandbox.work();
        let seed = tmp.join("seed");
        std::fs::create_dir(&seed).unwrap();
        sandbox.git(&seed, &["init", "-q"]);
        sandbox.git(&seed, &["commit", "-q", "--allow-empty", "-m", "init"]);
        let bare = tmp.join("bare.git");
        sandbox.git(
            &seed,
            &["clone", "-q", "--bare", ".", bare.to_str().unwrap()],
        );
        let set = tmp.join("set");
        std::fs::create_dir(&set).unwrap();
        sandbox.git(
            &bare,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "t",
                set.join("a").to_str().unwrap(),
            ],
        );

        let check = check_worktree_removal(&set).unwrap();
        assert!(check.is_clear(), "{check:?}");
        delete_checked_set(&set, &check, false, false).unwrap();
        assert!(!set.exists());
    }

    #[test]
    fn reports_files_hidden_by_index_flags_and_operations_in_progress() {
        let sandbox = meta_plugin::testing::isolated!();
        let tmp = sandbox.work();
        let set = tmp.join("set");
        repo_with_worktree(&sandbox, &tmp, "root", &set);
        std::fs::write(set.join("config"), "original").unwrap();
        sandbox.git(&set, &["add", "config"]);
        sandbox.git(&set, &["commit", "-q", "-m", "config"]);
        sandbox.git(&set, &["update-index", "--assume-unchanged", "config"]);
        let check = check_worktree_removal(&set).unwrap();
        assert_eq!(
            check.unsaved,
            [".: 1 file git is told not to check (assume-unchanged or skip-worktree): config"]
        );

        sandbox.git(&set, &["update-index", "--no-assume-unchanged", "config"]);
        let admin = tmp.join("root/.git/worktrees/set");
        std::fs::create_dir(admin.join("rebase-merge")).unwrap();
        let check = check_worktree_removal(&set).unwrap();
        assert!(
            check.unsaved[0].contains("a rebase is in progress"),
            "{check:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn files_with_non_utf8_names_are_tracked_exactly() {
        use std::os::unix::ffi::OsStrExt;

        let sandbox = meta_plugin::testing::isolated!();
        let tmp = sandbox.work();
        let set = tmp.join("set");
        repo_with_worktree(&sandbox, &tmp, "root", &set);
        let name = std::ffi::OsStr::from_bytes(b"caf\xff");
        std::fs::write(set.join(name), "draft").unwrap();
        let before = check_worktree_removal(&set).unwrap();
        std::fs::write(set.join(name), "new work, longer than the draft").unwrap();
        let err = delete_checked_set(&set, &before, true, false).unwrap_err();
        assert!(
            err.to_string().contains("changed after it was checked"),
            "{err}"
        );
        assert!(set.join(name).exists());
    }

    #[test]
    fn a_checkout_git_cannot_inspect_is_a_blocker() {
        let sandbox = meta_plugin::testing::isolated!();
        let tmp = sandbox.work();
        let set = tmp.join("set");
        repo_with_worktree(&sandbox, &tmp, "root", &set);
        std::fs::write(set.join("file"), "x").unwrap();
        sandbox.git(&set, &["add", "file"]);
        let index = tmp.join("root/.git/worktrees/set/index");
        std::fs::write(&index, "not an index").unwrap();

        let check = check_worktree_removal(&set).unwrap();
        assert!(check.unsaved.is_empty(), "{check:?}");
        assert!(check.blockers[0].contains("cannot verify"), "{check:?}");
    }

    #[test]
    fn recheck_sees_a_rewritten_file() {
        let sandbox = meta_plugin::testing::isolated!();
        let tmp = sandbox.work();
        let set = tmp.join("set");
        repo_with_worktree(&sandbox, &tmp, "leaf", &set.join("leaf"));
        std::fs::write(set.join("leaf/notes.txt"), "old draft").unwrap();
        std::fs::write(set.join("loose.txt"), "old").unwrap();
        let before = check_worktree_removal(&set).unwrap();

        std::fs::write(
            set.join("leaf/notes.txt"),
            "new work, longer than the draft",
        )
        .unwrap();
        let after = check_worktree_removal(&set).unwrap();
        assert_eq!(before.unsaved, after.unsaved, "the summary looks the same");
        assert_ne!(before, after);
        let err = delete_checked_set(&set, &before, true, false).unwrap_err();
        assert!(
            err.to_string().contains("changed after it was checked"),
            "{err}"
        );

        std::fs::write(set.join("loose.txt"), "newer").unwrap();
        assert_ne!(after, check_worktree_removal(&set).unwrap());
    }

    #[test]
    fn recheck_sees_a_change_only_in_the_index() {
        let sandbox = meta_plugin::testing::isolated!();
        let tmp = sandbox.work();
        let set = tmp.join("set");
        repo_with_worktree(&sandbox, &tmp, "root", &set);
        std::fs::write(set.join("f"), "staged").unwrap();
        sandbox.git(&set, &["add", "f"]);
        std::fs::write(set.join("f"), "working copy").unwrap();
        let before = check_worktree_removal(&set).unwrap();

        // Replace the staged blob only; status stays the same, the file too.
        std::fs::write(tmp.join("other"), "other staged").unwrap();
        let blob = sandbox.git(
            &set,
            &["hash-object", "-w", tmp.join("other").to_str().unwrap()],
        );
        let blob = blob.trim();
        sandbox.git(
            &set,
            &["update-index", "--cacheinfo", &format!("100644,{blob},f")],
        );

        let after = check_worktree_removal(&set).unwrap();
        assert_eq!(before.unsaved, after.unsaved);
        assert_ne!(before, after);
    }

    #[test]
    fn delete_checked_set_refuses_a_set_that_changed_inside_a_worktree() {
        let sandbox = meta_plugin::testing::isolated!();
        let tmp = sandbox.work();
        let set = tmp.join("set");
        repo_with_worktree(&sandbox, &tmp, "root", &set);
        std::fs::write(set.join(".gitignore"), "ignored/\n").unwrap();
        sandbox.git(&set, &["add", ".gitignore"]);
        sandbox.git(&set, &["commit", "-q", "-m", "ignore"]);
        let check = check_worktree_removal(&set).unwrap();
        assert!(check.is_clear(), "{check:?}");
        // A repository appears in an ignored directory after the check.
        std::fs::create_dir_all(set.join("ignored/repo")).unwrap();
        sandbox.git(&set.join("ignored/repo"), &["init", "-q"]);

        let err = delete_checked_set(&set, &check, true, false).unwrap_err();
        assert!(
            err.to_string().contains("changed after it was checked"),
            "{err}"
        );
        assert!(set.join("ignored/repo/.git").exists());
    }

    #[test]
    fn a_symlinked_set_folder_is_the_folder_it_leads_to() {
        let sandbox = meta_plugin::testing::isolated!();
        let tmp = sandbox.work();
        let target = tmp.join("target");
        repo_with_worktree(&sandbox, &tmp, "root", &target);
        let link = tmp.join("link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &link).unwrap();
        #[cfg(windows)]
        if std::os::windows::fs::symlink_dir(&target, &link).is_err() {
            return; // creating links needs a privilege Windows CI may not have
        }
        let check = check_worktree_removal(&link).unwrap();
        assert!(check.blockers.is_empty(), "{check:?}");
        assert_eq!(check.members.len(), 1, "{check:?}");
        // and still refuses what it would lose
        std::fs::write(target.join("work.txt"), "x").unwrap();
        let dirty = check_worktree_removal(&link).unwrap();
        assert!(!dirty.is_clear(), "{dirty:?}");
        std::fs::remove_file(target.join("work.txt")).unwrap();
        delete_checked_set(&link, &check, false, false).unwrap();
        assert!(link.symlink_metadata().is_err() && !target.exists());
    }

    #[test]
    fn separate_git_dir_checkout_is_not_a_worktree() {
        let sandbox = meta_plugin::testing::isolated!();
        let tmp = sandbox.work();
        let set = tmp.join("set");
        std::fs::create_dir_all(set.join("repo")).unwrap();
        let git_dir = tmp.join("repo.git");
        sandbox.git(
            &set.join("repo"),
            &[
                "init",
                "-q",
                "--separate-git-dir",
                git_dir.to_str().unwrap(),
            ],
        );

        let check = check_worktree_removal(&set).unwrap();
        assert!(check.members.is_empty());
        assert_eq!(check.blockers.len(), 1, "{check:?}");
        assert!(
            check.blockers[0].contains("not a linked worktree"),
            "{check:?}"
        );
    }

    #[test]
    fn set_root_that_is_a_primary_checkout_is_blocked() {
        let sandbox = meta_plugin::testing::isolated!();
        let tmp = sandbox.work();
        sandbox.git(&tmp, &["init", "-q"]);
        let check = check_worktree_removal(&tmp).unwrap();
        assert_eq!(check.blockers.len(), 1);
    }
}
