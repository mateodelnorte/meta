use anyhow::{Context, Result};
use colored::*;
use meta_core::set_record as record;
use meta_plugin::display::{escape, escape_path};
use meta_plugin::outln;
use meta_plugin::{Ctx, ProjectResult, Request, Response};

use crate::worktree::git_ops::covered_branch;
use crate::worktree::hooks::fire_post_destroy;
use crate::worktree::safety::{check_worktree_removal, delete_checked_set};
use crate::worktree::types::*;
use crate::worktree::workspace::Workspace;
use meta_plugin::sets::lease;
use std::time::Duration;

use super::cli_types::RemoveArgs;

pub(crate) fn handle_remove(args: RemoveArgs, ctx: &Ctx, request: &Request) -> Result<Response> {
    meta_plugin::sets::validate_name(&args.name)?;
    // Hooks come from the owner: inside the set being removed, its own
    // config goes with it
    let here = crate::here::Here::need(request)?;
    let worktree_root = crate::here::worktree_root(request)?;
    meta_plugin::sets::owners_dir(&worktree_root)?;
    let wt_dir = worktree_root.join(&args.name);
    if !wt_dir.exists() {
        anyhow::bail!(
            "Worktree '{}' not found at {}",
            args.name,
            escape_path(&wt_dir)
        );
    }
    let how = How {
        preview: ctx.dry_run(),
        verbose: request.meta.verbose,
        json: request.meta.json,
        strict: ctx.meta().strict,
    };
    let mut records = Vec::new();
    let removed = remove_set(&args, &wt_dir, &here, ctx, how, &mut records);
    crate::printed_with_git(ctx, request, records, removed.err())
}

/// How a remove runs: meta's options.
#[derive(Clone, Copy)]
pub(crate) struct How {
    /// `--dry-run`: only say what would be removed
    pub preview: bool,
    pub verbose: bool,
    /// Say nothing: the record is for `--json`
    pub json: bool,
    /// A failing hook is an error
    pub strict: bool,
}

/// Remove the set named `args.name` at `wt_dir`, after checking it; its
/// record (what was removed) into `records`, also when the hook that
/// follows fails.
pub(crate) fn remove_set(
    args: &RemoveArgs,
    wt_dir: &std::path::Path,
    here: &crate::here::Here<'_>,
    ctx: &Ctx,
    how: How,
    records: &mut Vec<ProjectResult>,
) -> Result<()> {
    let How {
        preview,
        verbose,
        json,
        strict,
    } = how;
    let name = &args.name;
    let force = args.force;
    let wt_dir = wt_dir.to_path_buf();

    let workspace = Workspace::of(&here.home)?;
    // A set being made is its creator's. Otherwise the set's lease is held
    // until the set is deleted, so no create of it starts meanwhile; one its creator left marks a set it
    // never finished, which is meta's to remove, recorded or not. A preview
    // only looks.
    let set = wt_dir
        .canonicalize()
        .with_context(|| format!("Cannot resolve {}", escape_path(&wt_dir)))?;
    let found = lease::find(&set);
    let held = match () {
        _ if preview => match &found {
            Some(found) if found.live => anyhow::bail!(
                "Refusing to remove worktree '{name}': it is {}. Wait for that to finish, or \
                 stop it first.",
                found.doing()
            ),
            _ => None,
        },
        _ => Some(lease::hold(&set).map_err(|e| {
            anyhow::anyhow!(
                "Refusing to remove worktree '{name}': {e:#}. Wait for that to finish, or stop \
                 it first."
            )
        })?),
    };
    let left = match (&held, &found) {
        (Some((left, _)), _) => left.clone(),
        (None, Some(found)) => found.lease.clone(),
        _ => None,
    };
    // another workspace's lease, made from a repository both share, is no
    // authority here
    let abandoned = left.is_some_and(|lease| workspace.made_here(&lease.project));

    let check = check_worktree_removal(&wt_dir)?;
    // In an abandoned set, worktrees not recorded yet are the creator's: meta's
    let blockers: Vec<&str> = check.blockers_but(abandoned).map(String::as_str).collect();
    // Only this workspace's sets: a shared worktree directory may hold
    // another workspace's. No flag overrides this.
    let foreign = workspace.foreign_members(&wt_dir, &check);
    if !foreign.is_empty() {
        // Repositories meta couldn't read make sets from them look foreign
        let unreadable: String = workspace
            .unreadable
            .iter()
            .map(|(path, e)| {
                format!(
                    "\n  {}: {}",
                    escape_path(path),
                    meta_plugin::display::escape_lines(&format!("{e:#}"))
                )
            })
            .collect();
        anyhow::bail!(
            "Refusing to remove worktree '{name}': it is not a set of this workspace ({}):\n  {}\n\
             Remove it from the workspace that made it.{}",
            escape_path(&workspace.root),
            foreign.join("\n  "),
            if unreadable.is_empty() {
                String::new()
            } else {
                format!("\nParts of this workspace couldn't be read:{unreadable}")
            }
        );
    }
    if !blockers.is_empty() {
        anyhow::bail!(
            "Refusing to remove worktree '{name}':\n  {}\n\
             meta only deletes linked worktrees it can check; move or delete these yourself first.",
            blockers.join("\n  ")
        );
    }
    // Only delete what meta created: it records each worktree it makes.
    if check.record().is_none() && !abandoned {
        anyhow::bail!(
            "Refusing to remove {}: meta has no record of creating a worktree set there.\n{}",
            escape_path(&wt_dir),
            if check.members.is_empty() {
                "It holds no worktrees (any it had are gone, and their records with them); \
                 delete it yourself if you don't need what is left in it."
            } else {
                "If it was made by hand or by an older meta (which kept its records elsewhere), \
                 run 'git worktree remove' for each worktree in it, then delete it."
            }
        );
    }
    // A set folder may be a link, but to this set: one swapped for a link to
    // another set must not remove that one
    if let Some(made) = check.record().filter(|made| made.name() != *name) {
        anyhow::bail!(
            "Refusing to remove worktree '{name}': {} leads to worktree set '{}'; remove that \
             by its own name",
            escape_path(&wt_dir),
            escape(&made.name())
        );
    }
    if !check.unsaved.is_empty() {
        let found = check.unsaved.join("\n  ");
        if !force {
            anyhow::bail!(
                "Worktree '{name}' has work that removing it would lose:\n  {found}\n\
                 Commit and push it, or use --force to discard it."
            );
        }
        ctx.warn(format!(
            "{} work in worktree '{name}':\n  {found}",
            if preview {
                "would discard"
            } else {
                "discarding"
            }
        ));
    }

    // Read before git deletes the worktrees (their notes with them): the
    // branches meta created for the set, and the others' branches, which are
    // left, and named
    let mut made: Vec<(std::path::PathBuf, String)> = Vec::new();
    let mut left: Vec<(std::path::PathBuf, String)> = Vec::new();
    for member in &check.members {
        let Ok(linked) = meta_core::gitdir::linked(&member.path) else {
            continue;
        };
        let git_dir = linked
            .common
            .canonicalize()
            .unwrap_or(linked.common.clone());
        match record::created_branch(&linked.admin) {
            Some(branch) => made.push((git_dir, branch)),
            None => {
                if let Ok(Some(branch)) = meta_core::git::current_branch(&member.path) {
                    left.push((git_dir, branch));
                }
            }
        }
    }

    if !preview {
        // Remove exactly what was checked, nested worktrees first
        delete_checked_set(&wt_dir, &check, force, verbose)?;
        if let Some((_, claim)) = held {
            claim.delete()?;
        }
    }

    // Once the worktrees are gone (a preview only looks); what goes wrong
    // here keeps a branch, never stops the remove
    let mut branches: Vec<BranchReport> = made
        .into_iter()
        .filter_map(|(git_dir, branch)| {
            let wait = (!preview).then_some(meta_core::git::RepoLock::WAIT);
            let (action, reason) = match branch_fate(&git_dir, &branch, wait) {
                BranchFate::Deleted => ("deleted", None),
                BranchFate::Gone => return None,
                BranchFate::Kept(why) => ("kept", Some(why)),
            };
            Some(BranchReport {
                repo: repo_of(&git_dir).display().to_string(),
                branch,
                action,
                reason,
            })
        })
        .collect();
    branches.extend(left.into_iter().map(|(git_dir, branch)| BranchReport {
        repo: repo_of(&git_dir).display().to_string(),
        branch,
        action: "left",
        reason: Some("no record says meta made it for this set".to_string()),
    }));

    // with --json the record says it
    if !json {
        if preview {
            outln!(
                "[DRY RUN] Would remove worktree '{}' at {}:",
                escape(name),
                escape_path(&wt_dir)
            )?;
            for member in &check.members {
                outln!("  {}", escape_path(&member.path))?;
            }
        } else {
            outln!("{} Removed worktree '{}'", "✓".green(), name.bold())?;
        }
        for report in &branches {
            let (verb, why) = match (report.action, preview) {
                ("deleted", true) => ("would delete", None),
                ("deleted", false) => ("deleted", None),
                ("kept", true) => ("would keep", report.reason.as_deref()),
                ("kept", false) => ("kept", report.reason.as_deref()),
                (_, true) => ("would leave", report.reason.as_deref()),
                (_, false) => ("left", report.reason.as_deref()),
            };
            let shown = format!(
                "branch '{}' in {}",
                escape(&report.branch),
                escape_path(std::path::Path::new(&report.repo))
            );
            match (report.action, why) {
                ("kept", Some(why)) => outln!("  {} {shown}: {why}", verb.yellow())?,
                (_, Some(why)) => outln!("  {verb} {shown} ({why})")?,
                (_, None) => {
                    outln!("  {verb} {shown} (all its commits are on a remote or another branch)")?
                }
            }
        }
    }
    let output = DestroyOutput {
        name: name.to_string(),
        path: wt_dir.display().to_string(),
        repos_removed: check.members.len(),
        dry_run: preview,
        branches,
    };
    records.push(ProjectResult::about_workspace(output).at(&wt_dir));
    if preview {
        return Ok(());
    }
    // What was done is reported first: a failing hook doesn't undo it
    match fire_post_destroy(name, &wt_dir, force, here.worktree) {
        Err(e) if strict => anyhow::bail!("{e:#} (strict mode)"),
        Err(e) => ctx.warn(format!("{e:#}")),
        Ok(()) => {}
    }
    Ok(())
}

/// The checkout the git directory `git_dir` belongs to, as the user knows it.
fn repo_of(git_dir: &std::path::Path) -> &std::path::Path {
    match git_dir.file_name() {
        Some(name) if name == ".git" => git_dir.parent().unwrap_or(git_dir),
        _ => git_dir,
    }
}

/// What becomes of a branch meta created for a set being removed.
enum BranchFate {
    /// Deleted (or, in a preview, would be): nothing on it is lost
    Deleted,
    /// Gone already
    Gone,
    /// Kept, and why
    Kept(String),
}

/// Delete `branch` from the repository whose git directory is `git_dir` if
/// every commit on it is on another ref there (a tag, another branch) or,
/// when not, on a branch or tag a remote has when asked (tracking refs can
/// be stale), checked again holding the repository's lock (waited for at
/// most `wait`; none: only say whether it would be). A git error, a remote
/// that can't be asked or a lock not taken keeps it. Commits only its
/// reflog holds (reset, amended or rebased away) are not kept: git counts
/// them discarded and expires them itself.
fn branch_fate(git_dir: &std::path::Path, branch: &str, wait: Option<Duration>) -> BranchFate {
    use meta_core::git::unpushed;
    let commits = |count: usize| match count {
        1 => "1 commit".to_string(),
        n => format!("{n} commits"),
    };
    let fate = || -> Result<BranchFate> {
        let gate = |live: &[String]| covered_branch(git_dir, branch, None, live, wait);
        let Some(mut unique) = gate(&[])? else {
            return Ok(BranchFate::Gone);
        };
        let mut lacking = String::new();
        if !unique.is_empty() {
            let live = unpushed::advertised(repo_of(git_dir), &unpushed::Asked::default())?;
            let Some(left) = gate(&live.oids)? else {
                return Ok(BranchFate::Gone);
            };
            (unique, lacking) = (left, live.hint("delete it with git branch -d"));
        }
        match unique.first() {
            Some(first) => Ok(BranchFate::Kept(format!(
                "{} on no remote, other branch or tag (first: {}){lacking}",
                commits(unique.len()),
                escape(first)
            ))),
            None => Ok(BranchFate::Deleted),
        }
    };
    fate().unwrap_or_else(|e| {
        BranchFate::Kept(meta_plugin::display::escape_lines(&format!("{e:#}")).into_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use meta_core::git::RepoLock;

    /// Two removes deleting branches `a` and `b` that hold the same commit,
    /// and no other ref does, at once: one of them is kept, every time.
    #[test]
    fn two_removes_keep_a_commit_only_their_branches_hold() {
        let sandbox = meta_plugin::testing::isolated!();
        let repo = sandbox.repo(&sandbox.work());
        let git_dir = repo.join(".git").canonicalize().unwrap();
        let git = |args: &[&str]| meta_core::git::run(&repo, args).unwrap().trim().to_string();
        for i in 0..20 {
            let sha = git(&[
                "commit-tree",
                "HEAD^{tree}",
                "-p",
                "HEAD",
                "-m",
                &i.to_string(),
            ]);
            git(&["branch", "a", &sha]);
            git(&["branch", "b", &sha]);
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|s| {
                for branch in ["a", "b"] {
                    let (start, git_dir) = (&start, &git_dir);
                    s.spawn(move || {
                        start.wait();
                        branch_fate(git_dir, branch, Some(RepoLock::WAIT))
                    });
                }
            });
            let left = git(&["branch", "--list", "a", "b"]);
            assert_eq!(left.lines().count(), 1, "round {i}: left {left:?}");
            for branch in ["a", "b"] {
                let _ = meta_core::git::run(&repo, ["branch", "-D", branch]);
            }
        }
    }

    /// A branch other refs cover is kept while another meta holds the lock;
    /// a symbolic alias of a branch is no cover; rollback keeps a tip only
    /// its branch holds and deletes one another branch holds.
    #[test]
    fn a_branch_is_kept_while_another_meta_holds_the_lock() {
        let sandbox = meta_plugin::testing::isolated!();
        let repo = sandbox.repo(&sandbox.work());
        let git_dir = repo.join(".git").canonicalize().unwrap();
        meta_core::git::run(&repo, ["branch", "a"]).unwrap();
        let held = RepoLock::take(&git_dir, RepoLock::WAIT).unwrap();
        let wait = Some(std::time::Duration::from_millis(50));
        assert!(matches!(branch_fate(&git_dir, "a", wait),
            BranchFate::Kept(why) if why == "another meta is deleting branches in this repository"));
        drop(held);
        assert!(matches!(
            branch_fate(&git_dir, "a", wait),
            BranchFate::Deleted
        ));
        let git = |args: &[&str]| meta_core::git::run(&repo, args).unwrap().trim().to_string();
        let (head, sha) = (
            git(&["rev-parse", "HEAD"]),
            git(&["commit-tree", "HEAD^{tree}"]),
        );
        git(&["branch", "a", &sha]);
        git(&["branch", "b"]);
        git(&["symbolic-ref", "refs/heads/alias", "refs/heads/a"]);
        assert!(matches!(
            branch_fate(&git_dir, "a", wait),
            BranchFate::Kept(_)
        ));
        let roll_back =
            |b: &str, tip: &str| covered_branch(&git_dir, b, Some(tip), &[], wait).unwrap();
        assert_eq!(roll_back("a", &sha).map(|left| left.len()), Some(1));
        assert_eq!(roll_back("b", &head), Some(vec![]));
        assert_eq!(git(&["branch", "--list", "a", "b"]), "a");
    }
}
