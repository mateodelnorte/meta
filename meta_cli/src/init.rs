//! `meta init skills`: meta's skills for every coding agent, in the user's
//! home folder, and Claude Code's context hooks in a workspace.

use anyhow::{Context, Result};
use colored::*;
use meta_core::config;
use meta_plugin::display::escape_path;
use meta_plugin::outln;
use meta_plugin::ExecutionMode;
use serde_json::{json, Map, Value};
use std::fs;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::symlink as symlink_dir;
#[cfg(windows)]
use std::os::windows::fs::symlink_dir;
// A directory link is removed as a file on Unix and as a folder on Windows;
// either way only the link goes, never what it leads to
#[cfg(windows)]
use std::fs::remove_dir as remove_dir_link;
#[cfg(unix)]
use std::fs::remove_file as remove_dir_link;

/// Embeds `claude-plugin/skills/<name>/SKILL.md`, the skills' one source
macro_rules! skill {
    ($name:literal) => {
        (
            $name,
            include_str!(concat!("../../claude-plugin/skills/", $name, "/SKILL.md")),
        )
    };
}

/// All available skills with their names
const SKILLS: &[(&str, &str)] = &[
    skill!("meta-workspace"),
    skill!("meta-git"),
    skill!("meta-exec"),
    skill!("meta-plugins"),
    skill!("meta-worktree"),
    skill!("meta-safety"),
];

/// The skills folders each skill is linked into, under the home folder:
/// `.agents/skills` is read by Codex and other agents with a user-level
/// `.agents/skills`, `.claude/skills` by Claude Code.
const AGENT_SKILL_DIRS: &[&str] = &[".agents/skills", ".claude/skills"];

/// Where meta's skills are, under the home folder (or the workspace),
/// joined by component so a link target uses the platform's separator.
fn tool_dir() -> PathBuf {
    Path::new(".meta").join("skills")
}

/// The file that marks a skill folder meta copied where it couldn't link.
const MARKER: &str = ".meta-skill-copy";

/// Skills folders an older meta also linked into; `--update` and `--force`
/// remove the links (and marked copies) it made there.
const OLD_AGENT_SKILL_DIRS: &[&str] = &[
    ".cursor/skills",
    ".opencode/skills",
    ".pi/skills",
    ".omp/skills",
    ".grok/skills",
];
/// Every skill and rule file meta ever wrote, by its path under a skills
/// folder (`meta-exec.md`, the flat layout of older releases that Claude
/// Code doesn't load; `meta-exec/SKILL.md`) or under `.claude/`
/// (`rules/meta-workspace-discipline.md`, which older releases installed),
/// and git blob id. `--update` and `--force` replace or remove such a file
/// only while it is exactly one of these, so no file anyone changed is lost.
const SHIPPED: &str = include_str!("shipped.txt");

/// Each (path, git blob id) of [`SHIPPED`].
fn shipped_files() -> impl Iterator<Item = (&'static str, &'static str)> {
    SHIPPED.lines().filter_map(|line| line.split_once(' '))
}

/// Whether meta wrote `blob` (a git blob id) at `path` ([`SHIPPED`]).
fn shipped(path: &str, blob: &str) -> bool {
    shipped_files().any(|(at, id)| at == path && id == blob)
}

/// Where `meta init skills` acts.
#[derive(Clone, Copy, PartialEq)]
pub enum Place {
    /// Install in the user's home folder (the default)
    Home,
    /// Install in the workspace (`--local`)
    Local,
    /// Remove meta's skills from the workspace (`--remove-local`)
    RemoveLocal,
}

/// `meta init skills`: `force` refreshes the skills and merges meta's hooks
/// into Claude Code's settings; `update` updates the skills only, keeping
/// the settings.
pub fn init_skills(
    force: bool,
    update: bool,
    place: Place,
    mode: ExecutionMode,
    verbose: bool,
) -> Result<()> {
    let init = Init {
        mode,
        verbose,
        guard: agent_cli_available(),
    };
    install_claude_integration(force, update, place, &init)
}

/// One run of `meta init skills`. Every change it makes to files goes
/// through here, so a preview (`--dry-run`) makes none: it says what it
/// would do instead.
struct Init {
    mode: ExecutionMode,
    verbose: bool,
    /// `agent` is installed, so the PreToolUse hook `agent guard` can run
    guard: bool,
}

impl Init {
    fn create_dir_all(&self, dir: &Path) -> Result<()> {
        if self.mode.is_preview() {
            return Ok(());
        }
        fs::create_dir_all(dir).with_context(|| format!("Failed to create {}", escape_path(dir)))
    }

    fn write_file(&self, path: &Path, content: &str) -> Result<()> {
        if self.mode.is_preview() {
            outln!("  would write {}", escape_path(path))?;
            return Ok(());
        }
        write_file(path, content, self.verbose)
    }

    fn write_settings(&self, path: &Path, content: &str) -> Result<()> {
        if self.mode.is_preview() {
            return Ok(());
        }
        write_settings_atomic(path, content)
    }

    fn remove_file(&self, path: &Path) -> Result<()> {
        self.remove(path, |path| fs::remove_file(path))
    }

    /// Remove the directory link meta made at `link`, not what it leads to.
    fn remove_link(&self, link: &Path) -> Result<()> {
        self.remove(link, |link| remove_dir_link(link))
    }

    fn remove(&self, path: &Path, remove: impl Fn(&Path) -> std::io::Result<()>) -> Result<()> {
        if self.mode.is_preview() {
            outln!("  would remove {}", escape_path(path))?;
            return Ok(());
        }
        remove(path).with_context(|| format!("Failed to remove {}", escape_path(path)))?;
        if self.verbose {
            outln!("{} {}", "Removed".yellow(), escape_path(path))?;
        }
        Ok(())
    }

    fn remove_owned(&self, link: &Path) -> Result<()> {
        if self.mode.is_preview() {
            outln!("  would replace {}", escape_path(link))?;
            return Ok(());
        }
        remove_owned(link)
    }

    /// Link `link` to `target` with `make_link`; where that fails, copy the
    /// skill at `source` there. Whether it was copied.
    fn link_skill(
        &self,
        target: &Path,
        link: &Path,
        source: &Path,
        make_link: impl Fn(&Path, &Path) -> std::io::Result<()>,
    ) -> Result<bool> {
        if self.mode.is_preview() {
            outln!(
                "  would link {} -> {}",
                escape_path(link),
                escape_path(target)
            )?;
            return Ok(false);
        }
        match make_link(target, link) {
            Ok(()) => {
                if self.verbose {
                    outln!(
                        "{} {} -> {}",
                        "Linked".green(),
                        escape_path(link),
                        escape_path(target)
                    )?;
                }
                Ok(false)
            }
            // Windows needs Developer Mode or admin rights for symlinks; some
            // filesystems have none. Copy instead.
            Err(err) => {
                copy_skill(source, link)?;
                outln!(
                    "{} {} (symlink failed: {err})",
                    "Copied".yellow(),
                    escape_path(link)
                )?;
                Ok(true)
            }
        }
    }
}

/// Install the skills in the user's home folder (or, with [`Place::Local`],
/// in the workspace) and, inside a meta workspace (the nearest `.meta.yaml`
/// at or above the current directory), Claude Code's hooks in that workspace.
fn install_claude_integration(force: bool, update: bool, place: Place, init: &Init) -> Result<()> {
    let current_dir = std::env::current_dir()?;
    let workspace = config::find_meta_config(&current_dir, None)?
        .map(|config| config.parent().unwrap_or(&current_dir).to_path_buf());
    if place == Place::Home {
        let home = meta_core::home_dir()?;
        return install_claude_integration_to(&home, workspace.as_deref(), force, update, init);
    }
    let Some(root) = workspace else {
        anyhow::bail!(
            "No .meta.yaml in {} or any folder above it. {} acts on a meta workspace; run it \
             inside one.",
            escape_path(&current_dir),
            match place {
                Place::RemoveLocal => "`meta init skills --remove-local`",
                _ => "`meta init skills --local`",
            }
        );
    };
    if place == Place::RemoveLocal {
        return remove_local_skills(&meta_core::home_dir()?, &root, init);
    }
    if root != current_dir {
        outln!(
            "Installing in the workspace at {} (the nearest .meta.yaml)",
            escape_path(&root)
        )?;
    }
    install_claude_integration_to(&root, Some(&root), force, update, init)
}

/// Install the skills under `home` and Claude Code's hooks in `workspace`.
/// Where they are one folder (`--local`), `force` and `update` also remove
/// what an older meta wrote there and this one doesn't; a workspace's own
/// copies are otherwise only counted.
fn install_claude_integration_to(
    home: &Path,
    workspace: Option<&Path>,
    force: bool,
    update: bool,
    init: &Init,
) -> Result<()> {
    let preview = init.mode.is_preview();
    if preview {
        outln!("[DRY RUN] In {}:", escape_path(home))?;
    }

    // Build and validate settings before writing any skills.
    let settings_path = workspace.map(|dir| dir.join(".claude").join("settings.json"));
    let settings_plan = match &settings_path {
        Some(path) if !update => Some(prepare_settings(path, init)?),
        _ => None,
    };

    // --force or --update: overwrite; default: skip existing
    let overwrite_content = force || update;
    let skills = install_skills(home, overwrite_content, init)?;
    let mut installed = skills.written;
    let mut skipped = skills.skipped;
    let local = workspace.is_some_and(|workspace| same_dir(home, workspace));
    let mut also_local = 0;
    if let (Some(workspace), true) = (workspace, local) {
        let claude_dir = workspace.join(".claude");
        skipped += remove_old_files(&claude_dir.join("skills"), "", overwrite_content, init)?;
        skipped += remove_old_files(&claude_dir.join("rules"), "rules/", overwrite_content, init)?;
        if overwrite_content {
            workspace_skills(home, workspace, true, init)?;
        }
    } else if let Some(workspace) = workspace {
        also_local = workspace_skills(home, workspace, false, init)?;
    }

    // --update leaves settings untouched; --force uses the same merge as default.
    match &settings_path {
        None if !update => outln!(
            "No .meta.yaml here or above: Claude Code's hooks are added when you run this inside a meta workspace"
        )?,
        None => {}
        Some(settings_path) if update => {
            outln!("Skipped .claude/settings.json (--update preserves settings)")?;
            let old_guard = fs::read_to_string(settings_path)
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .is_some_and(|mut settings| upgrade_guard(&mut settings));
            if old_guard {
                outln!(
                    "{} Its PreToolUse hook is an older meta's, which runs any `agent` on PATH or \
                     lets Bash run when gitkb's guard crashes: run `meta init skills` (without \
                     --update) to upgrade it",
                    "•".yellow()
                )?;
            }
        }
        Some(settings_path) => {
            if let Some(plan) = settings_plan {
                if let Some(content) = plan.content {
                    init.create_dir_all(settings_path.parent().unwrap_or(settings_path))?;
                    init.write_settings(settings_path, &content)?;
                    installed += 1;
                }
                outln!("{} {}", plan.message, escape_path(settings_path))?;
            }
        }
    }
    let present_hooks = settings_path.as_deref().map(hooks_in).unwrap_or_default();
    // Without `agent`, Claude Code would run a hook that doesn't exist; one
    // already in the settings stays
    let guard_skipped = settings_path.is_some()
        && !init.guard
        && !update
        && !present_hooks.iter().any(|key| key == "PreToolUse");
    let guard_note = || -> Result<()> {
        outln!(
            "{} Skipped the PreToolUse hook `agent guard`: gitkb's agent CLI is not installed (an `agent` on PATH that isn't gitkb's doesn't count).",
            "•".yellow()
        )?;
        outln!(
            "  Install it from https://github.com/gitkb/agent, then run `meta init skills` again to add the hook."
        )?;
        Ok(())
    };

    if preview {
        outln!()?;
        outln!(
            "[DRY RUN] Would install {installed} file(s) and link {} skill folder(s); nothing was written.",
            skills.placed
        )?;
        if guard_skipped {
            guard_note()?;
        }
        return Ok(());
    }

    // Print summary
    // as the user would type them: under `~` unless installed in the workspace
    let at = if local { "" } else { "~/" };
    let home_agent_dirs = AGENT_SKILL_DIRS
        .iter()
        .map(|dir| format!("{at}{dir}"))
        .collect::<Vec<_>>()
        .join(", ");
    outln!()?;
    if installed > 0 {
        outln!("{} Installed {} file(s)", "✓".green(), installed)?;
    }
    if skills.placed > 0 {
        outln!(
            "{} Linked {} skill folder(s) into {}",
            "✓".green(),
            skills.placed,
            home_agent_dirs
        )?;
    }
    if skills.copied > 0 {
        outln!(
            "{} Copied {} skill folder(s) because symlinks could not be created \
             (on Windows, enable Developer Mode and rerun with --update to get links)",
            "•".yellow(),
            skills.copied
        )?;
    }
    // Only what --force or --update would refresh; every other skip has
    // its own line above
    if skipped > 0 {
        outln!(
            "{} Skipped {} existing file(s) (--force or --update refreshes or removes them)",
            "•".yellow(),
            skipped
        )?;
    }

    if installed > 0 {
        outln!()?;
        match local {
            true => outln!("Agents now get meta's skills in this meta repository:")?,
            false => outln!("Agents now get meta's skills in every project of yours:")?,
        }
        outln!(
            "  Skills:  {at}.meta/skills/ ({} skills), linked into {}",
            SKILLS.len(),
            home_agent_dirs
        )?;
        if !present_hooks.is_empty() {
            outln!(
                "  Hooks:   .claude/settings.json ({}; Claude Code only)",
                present_hooks.join(", ")
            )?;
        }
    }
    if guard_skipped {
        guard_note()?;
    }
    if let (Some(workspace), true) = (workspace, also_local > 0) {
        outln!()?;
        outln!(
            "{} {} also holds {} skill file(s) and link(s) of meta's, so agents there list each \
             skill twice. `meta init skills --remove-local` removes them; \
             `meta init skills --local --update` refreshes them.",
            "•".yellow(),
            escape_path(workspace),
            also_local
        )?;
    }

    Ok(())
}

/// Whether `a` and `b` are one existing folder.
fn same_dir(a: &Path, b: &Path) -> bool {
    matches!((fs::canonicalize(a), fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b)
}

/// `meta init skills --remove-local`: take meta's skills out of `workspace`,
/// keeping its settings and everything meta didn't write.
fn remove_local_skills(home: &Path, workspace: &Path, init: &Init) -> Result<()> {
    if init.mode.is_preview() {
        outln!("[DRY RUN] In {}:", escape_path(workspace))?;
    }
    let claude_dir = workspace.join(".claude");
    let before = removals(workspace);
    remove_old_files(&claude_dir.join("skills"), "", true, init)?;
    remove_old_files(&claude_dir.join("rules"), "rules/", true, init)?;
    workspace_skills(home, workspace, true, init)?;
    if init.mode.is_preview() {
        outln!("[DRY RUN] Nothing was removed.")?;
        return Ok(());
    }
    let removed = before.saturating_sub(removals(workspace));
    match removed {
        0 => outln!(
            "Nothing of meta's skills to remove in {}",
            escape_path(workspace)
        )?,
        _ => outln!(
            "{} Removed {} skill file(s) and link(s) of meta's from {}; its settings.json is \
             as it was. `meta init skills` installs the skills in your home folder.",
            "✓".green(),
            removed,
            escape_path(workspace)
        )?,
    }
    Ok(())
}

/// How many of the paths meta ever wrote skills, links or rules at exist in
/// `workspace`, whoever wrote them: the difference across a removal is what
/// it removed.
fn removals(workspace: &Path) -> usize {
    let mut paths: Vec<PathBuf> = Vec::new();
    for (name, _) in SKILLS {
        paths.push(workspace.join(".meta/skills").join(name).join("SKILL.md"));
        for dir in AGENT_SKILL_DIRS.iter().chain(OLD_AGENT_SKILL_DIRS) {
            paths.push(workspace.join(dir).join(name));
        }
    }
    for (at, _) in shipped_files() {
        if !at.contains("/SKILL.md") {
            let dir = if at.starts_with("rules/") {
                ".claude"
            } else {
                ".claude/skills"
            };
            paths.push(workspace.join(dir).join(at));
        }
    }
    paths.sort();
    paths.dedup();
    paths
        .iter()
        .filter(|path| fs::symlink_metadata(path).is_ok())
        .count()
}

/// Meta's skills in `workspace`, where `--local` or an older meta installed
/// them: its links in every agent folder and each `.meta/skills/<name>/SKILL.md`
/// that is byte for byte one meta wrote. With `remove` they are removed, and a
/// skill file changed since is kept with its links, and named; otherwise they
/// are counted. Where the workspace's skills are the home ones (`--local`, a
/// `.meta.yaml` in the home folder, a skills folder linked to the home one),
/// only an older meta's links in other agents' folders are its to remove.
/// How many it removed or counted.
fn workspace_skills(home: &Path, workspace: &Path, remove: bool, init: &Init) -> Result<usize> {
    let real_root = fs::canonicalize(workspace)
        .with_context(|| format!("Failed to resolve {}", escape_path(workspace)))?;
    let is_home =
        same_dir(home, workspace) || same_dir(&home.join(tool_dir()), &workspace.join(tool_dir()));
    // (folder, whether agents still read it: an edited skill keeps its links there)
    let agent_dirs = OLD_AGENT_SKILL_DIRS.iter().map(|dir| (dir, false)).chain(
        AGENT_SKILL_DIRS
            .iter()
            .filter(|_| !is_home)
            .map(|dir| (dir, true)),
    );
    let mut found = 0;
    let mut kept = Vec::new();
    for (name, _) in SKILLS.iter().filter(|_| !is_home && remove) {
        let path = workspace.join(tool_dir()).join(name).join("SKILL.md");
        if path.exists() && !shipped(&format!("{name}/SKILL.md"), &blob_id(workspace, &path)?) {
            outln!(
                "{} {} (changed since meta wrote it; delete it once its changes are kept \
                 elsewhere)",
                "Kept".yellow(),
                escape_path(&path)
            )?;
            kept.push(*name);
        }
    }
    for (agent_dir, read) in agent_dirs {
        let skills_dir = workspace.join(agent_dir);
        if !skills_dir.is_dir() {
            continue;
        }
        let target_dir = link_target(&skills_dir, agent_dir, &real_root)?;
        let mut removed = false;
        for (name, _) in SKILLS
            .iter()
            .filter(|(name, _)| !(read && kept.contains(name)))
        {
            let link = skills_dir.join(name);
            let owned = match skill_entry(&link, &target_dir.join(name)) {
                SkillEntry::Linked => false,
                SkillEntry::Owned if copy_is_meta_s(workspace, name, &link)? => true,
                SkillEntry::Owned if remove => {
                    outln!(
                        "{} {} (a copy meta made, changed since; delete it once its changes \
                         are kept elsewhere)",
                        "Kept".yellow(),
                        escape_path(&link)
                    )?;
                    continue;
                }
                _ => continue,
            };
            found += 1;
            if !remove {
                continue;
            }
            match owned {
                true => init.remove_owned(&link)?,
                false => init.remove_link(&link)?,
            }
            removed = true;
        }
        // the folders meta made for them, once empty
        if removed && !init.mode.is_preview() {
            let _ = fs::remove_dir(&skills_dir);
            // and `.agents` or `.claude`, which meta made too
            if let Some(parent) = skills_dir.parent().filter(|_| read) {
                let _ = fs::remove_dir(parent);
            }
        }
    }
    for (name, _) in SKILLS
        .iter()
        .filter(|(name, _)| !is_home && !kept.contains(name))
    {
        let dir = workspace.join(tool_dir()).join(name);
        let path = dir.join("SKILL.md");
        if !path.exists() {
            continue;
        }
        found += 1;
        if !remove {
            continue;
        }
        init.remove_file(&path)?;
        if !init.mode.is_preview() {
            let _ = fs::remove_dir(&dir);
        }
    }
    // the folders meta made, once empty
    if remove && !is_home && !init.mode.is_preview() {
        let _ = fs::remove_dir(workspace.join(tool_dir()));
        let _ = fs::remove_dir(workspace.join(".meta"));
    }
    Ok(found)
}

/// Meta's hooks in the settings at `path`, an older meta's guard hook
/// included (it runs too); none where the file can't be read.
fn hooks_in(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .ok()
        .and_then(|content| serde_json::from_str::<Value>(&content).ok())
        .map(|mut settings| {
            upgrade_guard(&mut settings);
            upgrade_context(&mut settings);
            installed_hooks(&settings)
        })
        .unwrap_or_default()
}

/// The git blob id of the file at `path` with its line endings as git
/// stores them (`\r\n` read as `\n`, as a Windows checkout writes them):
/// what [`SHIPPED`] lists.
fn blob_id(dir: &Path, path: &Path) -> Result<String> {
    let text = fs::read(path).with_context(|| format!("Failed to read {}", escape_path(path)))?;
    blob_of(dir, &String::from_utf8_lossy(&text))
}

/// The git blob id of `text`, its `\r\n` read as `\n`.
fn blob_of(dir: &Path, text: &str) -> Result<String> {
    use std::io::Write;
    use std::process::Stdio;
    let text = text.replace("\r\n", "\n");
    let mut child = meta_core::git::git(dir)
        .args(["hash-object", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("cannot run git hash-object")?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(text.as_bytes())?;
    }
    let output = child.wait_with_output()?;
    anyhow::ensure!(
        output.status.success(),
        "git hash-object failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Remove, with `overwrite`, each file in `dir` an older meta wrote that
/// this one doesn't: the flat skill files (`prefix` empty) or the rules
/// (`rules/`) of [`SHIPPED`]; name the ones left. How many were left that
/// `overwrite` would remove.
fn remove_old_files(dir: &Path, prefix: &str, overwrite: bool, init: &Init) -> Result<usize> {
    let mut left = 0;
    let mut names: Vec<&str> = shipped_files()
        .filter_map(|(at, _)| at.strip_prefix(prefix))
        .filter(|at| !at.contains('/') && at.ends_with(".md"))
        .collect();
    names.dedup();
    for name in names {
        let path = dir.join(name);
        if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
            continue;
        }
        let blob = blob_id(dir, &path)?;
        let meta_wrote = shipped(&format!("{prefix}{name}"), &blob);
        if meta_wrote && overwrite {
            init.remove_file(&path)?;
        } else if meta_wrote {
            outln!(
                "{} {} (an older meta's file, which meta's skills replace; --update removes it)",
                "Skipped".yellow(),
                escape_path(&path)
            )?;
            left += 1;
        } else {
            outln!(
                "{} {} (an older meta's layout, but changed since; delete it once its \
                 changes are kept elsewhere)",
                "Kept".yellow(),
                escape_path(&path)
            )?;
        }
    }
    Ok(left)
}

/// What [`install_skills`] did.
#[derive(Default)]
struct SkillsReport {
    /// `SKILL.md` files written into meta's folder
    written: usize,
    /// Existing entries of meta's own left alone, which `overwrite`
    /// would refresh
    skipped: usize,
    /// Skill folders linked (or copied) into agent folders
    placed: usize,
    /// Of `placed`, how many are copies because a symlink could not be made
    copied: usize,
}

/// State of a skill entry in an agent skills folder.
enum SkillEntry {
    Missing,
    /// Meta's own link
    Linked,
    /// Something meta wrote that is not its link: a marked copy, or the plain
    /// file git checks the link out as with `core.symlinks=false`
    Owned,
    /// Anything else belongs to the user or another tool
    Foreign,
}

/// Install [`SKILLS`] as `.meta/skills/<name>/SKILL.md` under `root` and link
/// each into the [`AGENT_SKILL_DIRS`], as atc and git-kb do:
/// `.claude/skills/<name> -> ../../.meta/skills/<name>`.
///
/// Without `overwrite`, existing files and folders are kept. With it, meta's files
/// are rewritten and its own entries in agent folders are replaced by links.
/// Foreign entries (a file, folder or link meta didn't make) are left alone.
/// The folders on the way are followed wherever links put them.
/// Where a symlink can't be made (e.g. Windows without Developer Mode), the skill folder is
/// copied instead, with a [`MARKER`] file so later runs know it is theirs.
fn install_skills(root: &Path, overwrite: bool, init: &Init) -> Result<SkillsReport> {
    install_skills_with(root, overwrite, init, |target, link| {
        symlink_dir(target, link)
    })
}

/// [`install_skills`], making links with `make_link(target, link)`.
fn install_skills_with(
    root: &Path,
    overwrite: bool,
    init: &Init,
    make_link: impl Fn(&Path, &Path) -> std::io::Result<()>,
) -> Result<SkillsReport> {
    let verbose = init.verbose;
    let mut report = SkillsReport::default();
    let real_root = fs::canonicalize(root)
        .with_context(|| format!("Failed to resolve {}", escape_path(root)))?;

    for (name, content) in SKILLS {
        let path = root.join(tool_dir()).join(name).join("SKILL.md");
        if path.exists() && !overwrite {
            outln!(
                "{} {} (already exists)",
                "Skipped".yellow(),
                escape_path(&path)
            )?;
            report.skipped += 1;
            continue;
        }
        // An edit of the user's is never written over: only a file that is
        // exactly one meta wrote is replaced
        if path.exists() && !shipped(&format!("{name}/SKILL.md"), &blob_id(root, &path)?) {
            outln!(
                "{} {} (changed since meta wrote it; to get meta's version, move it \
                 away and run `meta init skills --update`)",
                "Kept".yellow(),
                escape_path(&path)
            )?;
            continue;
        }
        init.create_dir_all(&root.join(tool_dir()).join(name))?;
        init.write_file(&path, content)?;
        report.written += 1;
    }

    for agent_dir in AGENT_SKILL_DIRS {
        let skills_dir = root.join(agent_dir);
        init.create_dir_all(&skills_dir)?;
        let target_dir = link_target(&skills_dir, agent_dir, &real_root)?;
        for (name, _) in SKILLS {
            let link = skills_dir.join(name);
            let target = target_dir.join(name);
            match skill_entry(&link, &target) {
                SkillEntry::Missing => {}
                SkillEntry::Linked => {
                    if verbose {
                        outln!("Skipped {} (already linked)", escape_path(&link))?;
                    }
                    continue;
                }
                // a marked copy is replaced only when nothing in it is the
                // user's: it holds the text it was copied from, or a version
                // meta shipped
                SkillEntry::Owned if overwrite && !copy_is_meta_s(root, name, &link)? => {
                    outln!(
                        "{} {} (a copy meta made, changed since; to get a link instead, move it \
                         away and run `meta init skills --update`)",
                        "Kept".yellow(),
                        escape_path(&link)
                    )?;
                    continue;
                }
                SkillEntry::Owned if overwrite => init.remove_owned(&link)?,
                SkillEntry::Owned => {
                    outln!("Skipped {} (already exists)", escape_path(&link))?;
                    report.skipped += 1;
                    continue;
                }
                SkillEntry::Foreign => {
                    outln!(
                        "{} {} (not created by meta, left alone)",
                        "Skipped".yellow(),
                        escape_path(&link)
                    )?;
                    continue;
                }
            }
            let source = root.join(tool_dir()).join(name).join("SKILL.md");
            if init.link_skill(&target, &link, &source, &make_link)? {
                report.copied += 1;
            }
            report.placed += 1;
        }
    }

    Ok(report)
}

/// Where the links in `skills_dir` (`<root>/<agent_dir>`) lead: meta's
/// skills folder, relative (portable) where the folder is where it says,
/// and by the real root where links put it elsewhere.
fn link_target(skills_dir: &Path, agent_dir: &str, real_root: &Path) -> Result<PathBuf> {
    let moved = skills_dir.is_dir()
        && fs::canonicalize(skills_dir)
            .with_context(|| format!("Failed to resolve {}", escape_path(skills_dir)))?
            != real_root.join(agent_dir);
    Ok(match moved {
        true => real_root.join(tool_dir()),
        false => Path::new(agent_dir)
            .components()
            .map(|_| Path::new(".."))
            .collect::<PathBuf>()
            .join(tool_dir()),
    })
}

/// Whether the skill copy at `link` (a folder meta marked, or git's link
/// placeholder file) holds nothing but meta's: the `SKILL.md` it was copied
/// from (`<root>/.meta/skills/<name>/SKILL.md`), or a version meta shipped.
fn copy_is_meta_s(root: &Path, name: &str, link: &Path) -> Result<bool> {
    let copy = link.join("SKILL.md");
    if !fs::symlink_metadata(&copy).is_ok_and(|m| m.is_file()) {
        return Ok(true); // a placeholder file holds only meta's link target
    }
    let text = fs::read(&copy).with_context(|| format!("Failed to read {}", escape_path(&copy)))?;
    let source = fs::read(root.join(tool_dir()).join(name).join("SKILL.md")).ok();
    if source.as_deref() == Some(text.as_slice()) {
        return Ok(true);
    }
    Ok(shipped(
        &format!("{name}/SKILL.md"),
        &blob_of(root, &String::from_utf8_lossy(&text))?,
    ))
}

/// Classify the entry at `link` without following it.
fn skill_entry(link: &Path, target: &Path) -> SkillEntry {
    let Ok(meta) = fs::symlink_metadata(link) else {
        return SkillEntry::Missing;
    };
    if meta.file_type().is_symlink() {
        return match fs::read_link(link) {
            Ok(found) if found == target => SkillEntry::Linked,
            _ => SkillEntry::Foreign,
        };
    }
    if meta.is_file() {
        // git writes a link as a file holding its target when it can't make links
        let placeholder = target.to_string_lossy().replace('\\', "/");
        return match fs::read_to_string(link) {
            Ok(text) if text == placeholder => SkillEntry::Owned,
            _ => SkillEntry::Foreign,
        };
    }
    let Ok(entries) = fs::read_dir(link) else {
        return SkillEntry::Foreign;
    };
    let mut names = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            return SkillEntry::Foreign;
        };
        if !entry.file_type().is_ok_and(|t| t.is_file()) {
            return SkillEntry::Foreign;
        }
        names.push(entry.file_name());
    }
    names.sort();
    if names == [MARKER, "SKILL.md"] {
        SkillEntry::Owned
    } else {
        SkillEntry::Foreign
    }
}

/// Remove an [`SkillEntry::Owned`] entry: only the files meta wrote, then the folder.
fn remove_owned(link: &Path) -> Result<()> {
    if fs::symlink_metadata(link).is_ok_and(|m| m.is_file()) {
        return fs::remove_file(link)
            .with_context(|| format!("Failed to remove {}", escape_path(link)));
    }
    for file in ["SKILL.md", MARKER] {
        let path = link.join(file);
        if path.exists() {
            fs::remove_file(&path)
                .with_context(|| format!("Failed to remove {}", escape_path(&path)))?;
        }
    }
    fs::remove_dir(link).with_context(|| format!("Failed to remove {}", escape_path(link)))
}

/// Copy the skill folder of `source` (a `SKILL.md`) to `dir` where it can't be linked,
/// marking the copy as meta's own.
fn copy_skill(source: &Path, dir: &Path) -> Result<()> {
    fs::create_dir(dir).with_context(|| format!("Failed to create {}", escape_path(dir)))?;
    fs::copy(source, dir.join("SKILL.md"))
        .with_context(|| format!("Failed to copy {}", escape_path(source)))?;
    fs::write(
        dir.join(MARKER),
        "Copied by `meta init skills` because a symlink could not be created here.\n\
         `meta init skills --update` refreshes it.\n",
    )
    .with_context(|| format!("Failed to write {}", escape_path(dir)))?;
    Ok(())
}

struct SettingsPlan {
    content: Option<String>,
    message: String,
}

fn prepare_settings(path: &Path, init: &Init) -> Result<SettingsPlan> {
    let existing = match fs::read_to_string(path) {
        Ok(content) => Some(
            serde_json::from_str::<Value>(&content)
                .with_context(|| format!("Invalid JSON in {}", escape_path(path)))?,
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("Failed to read {}", escape_path(path))),
    };
    let created = existing.is_none();
    let mut existing = existing.unwrap_or_else(|| json!({}));
    // an older meta's guard hook ran any `agent` or let Bash run when gitkb's
    // guard crashed; it now runs only gitkb's and blocks when it fails
    let upgraded = upgrade_guard(&mut existing);
    // and its context hooks left nested repos out
    let context = upgrade_context(&mut existing);
    let before = installed_hooks(&existing);
    let merged = merge_hooks_into_settings(existing, build_meta_hooks(init.guard), path)?;
    let hooks = installed_hooks(&merged);
    let added: Vec<_> = hooks
        .iter()
        .filter(|key| !before.contains(key))
        .cloned()
        .collect();
    let preview = init.mode.is_preview();
    let message = if created {
        if preview { "Would create" } else { "Created" }.to_string()
    } else if upgraded && added.is_empty() {
        let verb = if preview { "Would make" } else { "Made" };
        format!(
            "{verb} the PreToolUse hook run only gitkb's agent and block when its guard fails, in"
        )
    } else if context && added.is_empty() {
        let verb = if preview { "Would make" } else { "Made" };
        format!("{verb} the context hooks show nested meta repos too (meta -r context) in")
    } else if added.is_empty() {
        "Already has meta's hooks (no write):".to_string()
    } else {
        let verb = if preview { "Would add" } else { "Added" };
        format!("{verb} {} hooks to", added.join(", "))
    };
    let content = if created || upgraded || context || !added.is_empty() {
        Some(serde_json::to_string_pretty(&merged)?)
    } else {
        None
    };
    Ok(SettingsPlan { content, message })
}

fn write_settings_atomic(path: &Path, content: &str) -> Result<()> {
    use std::io::Write;
    // A new file has nothing to lose, and gets the umask's mode
    if !path.exists() {
        return fs::write(path, content)
            .with_context(|| format!("Failed to write {}", escape_path(path)));
    }
    // Rename beside the final target so stowed settings keep every link intact.
    let resolved = fs::canonicalize(path)
        .with_context(|| format!("Failed to resolve {}", escape_path(path)))?;
    let path = resolved.as_path();
    let parent = path.parent().context("Settings path has no parent")?;
    let mut temp = tempfile::NamedTempFile::new_in(parent).with_context(|| {
        format!(
            "Failed to create temporary settings in {}",
            escape_path(parent)
        )
    })?;
    temp.write_all(content.as_bytes())?;
    // The temporary file is private; keep the mode settings.json had
    temp.as_file()
        .set_permissions(fs::metadata(path)?.permissions())?;
    temp.persist(path)
        .with_context(|| format!("Failed to write {}", escape_path(path)))?;
    Ok(())
}

fn installed_hooks(settings: &Value) -> Vec<String> {
    build_meta_hooks(true)
        .into_iter()
        .filter_map(|(key, groups)| {
            let existing = settings.get("hooks")?.get(&key)?.as_array()?;
            groups
                .as_array()?
                .iter()
                .all(|group| existing.iter().any(|found| runs_group(found, group)))
                .then_some(key)
        })
        .collect()
}

/// Whether the hook group `found` already runs every hook of `group` for the
/// same tool calls: the same matcher, and each of the group's hook types,
/// commands and prompts among its own. Other fields, such as a timeout the
/// user changed, and hooks the user added to it don't make it another group.
fn runs_group(found: &Value, group: &Value) -> bool {
    type Hook<'a> = (Option<&'a Value>, Option<&'a Value>, Option<&'a Value>);
    fn hooks(group: &Value) -> Option<Vec<Hook<'_>>> {
        let hooks = group.get("hooks")?.as_array()?;
        Some(
            hooks
                .iter()
                .map(|h| (h.get("type"), h.get("command"), h.get("prompt")))
                .collect(),
        )
    }
    let (Some(have), Some(want)) = (hooks(found), hooks(group)) else {
        return false;
    };
    found.get("matcher") == group.get("matcher") && want.iter().all(|hook| have.contains(hook))
}

/// Build the meta hooks configuration as a JSON object; the PreToolUse
/// `agent guard` hook only with `guard`
fn build_meta_hooks(guard: bool) -> Map<String, Value> {
    let mut hooks = Map::new();
    let context = json!([{
        "hooks": [{
            "type": "command",
            "command": CONTEXT_COMMAND,
            "timeout": 10
        }]
    }]);

    // SessionStart: inject workspace context at session start and after compaction
    hooks.insert("SessionStart".to_string(), context.clone());

    // PreToolUse: block destructive Bash commands
    if guard {
        hooks.insert(
            "PreToolUse".to_string(),
            json!([{
                "matcher": "Bash",
                "hooks": [{
                    "type": "command",
                    "command": GUARD_COMMAND,
                    "timeout": 5
                }]
            }]),
        );
    }

    // PreCompact: capture workspace state before context compaction
    hooks.insert("PreCompact".to_string(), context);

    hooks
}

/// Merge meta hooks into existing settings, preserving other settings
fn merge_hooks_into_settings(
    mut existing: Value,
    meta_hooks: Map<String, Value>,
    path: &Path,
) -> Result<Value> {
    let invalid = |key: &str, shape: &str| {
        anyhow::anyhow!(
            "Cannot merge {}: key '{}' must be {}",
            escape_path(path),
            key,
            shape
        )
    };
    let obj = existing.as_object_mut().ok_or_else(|| {
        anyhow::anyhow!(
            "Cannot merge {}: it must hold a JSON object",
            escape_path(path)
        )
    })?;
    let hooks = obj
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| invalid("hooks", "an object"))?;
    // Every event meta adds to has the shape Claude Code reads, whether or
    // not this run adds to it
    for key in build_meta_hooks(true).keys() {
        if hooks.get(key).is_some_and(|groups| !groups.is_array()) {
            return Err(invalid(&format!("hooks.{key}"), "an array"));
        }
    }
    for (key, groups) in meta_hooks {
        let arr = hooks
            .entry(&key)
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or_else(|| invalid(&format!("hooks.{key}"), "an array"))?;
        if let Some(groups) = groups.as_array() {
            for group in groups {
                if !arr.iter().any(|found| runs_group(found, group)) {
                    arr.push(group.clone());
                }
            }
        }
    }
    Ok(existing)
}

/// What gitkb's agent CLI says about itself in `agent --help`: another
/// program named `agent` doesn't, so its guard is never run.
const AGENT_IDENTITY: &str = "Claude Code agent toolkit";

/// The PreToolUse command: `agent guard` only when the `agent` on PATH is
/// gitkb's, so a missing or foreign `agent` lets Bash run. gitkb's guard
/// refuses a command by printing its decision, exiting 0; when it fails
/// instead (crashed, killed), exit 2 blocks the call. grep reads all of
/// `--help` (no `-q`), so under pipefail an early exit can't SIGPIPE `agent`
/// and skip the guard. meta's own `.claude/settings.json` runs the same command.
pub(crate) const GUARD_COMMAND: &str = "if agent --help 2>/dev/null | grep 'Claude Code agent toolkit' >/dev/null; then agent guard || exit 2; fi";

/// The commands older versions of meta wrote: the first ran meta's own
/// `agent` subcommand, which meta no longer has; the second ran any `agent`
/// on PATH and blocked every Bash call when one failed with exit status 2;
/// the third let the call run when gitkb's guard crashed.
const OLD_GUARD_COMMANDS: &[&str] = &[
    "meta agent guard",
    "agent guard",
    "agent --help 2>/dev/null | grep -q 'Claude Code agent toolkit' && agent guard; exit 0",
];

/// Whether the `agent` on PATH is gitkb's agent CLI.
fn agent_cli_available() -> bool {
    use std::process::{Command, Stdio};

    #[expect(
        clippy::disallowed_methods,
        reason = "a probe for the agent CLI, in no repo"
    )]
    Command::new("agent")
        .arg("--help")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|out| {
            out.status.success() && String::from_utf8_lossy(&out.stdout).contains(AGENT_IDENTITY)
        })
}

/// The SessionStart and PreCompact command: the workspace's context, nested
/// meta repos' projects included; a meta older than `-r context` (a
/// teammate's, the settings being shared) gives the context without them
const CONTEXT_COMMAND: &str = "meta -r context 2>/dev/null || meta context 2>/dev/null";

/// The command older versions of meta wrote, which left nested repos out.
const OLD_CONTEXT_COMMAND: &str = "meta context 2>/dev/null";

/// Rewrite, in `settings`, each PreToolUse hook running a command an older
/// meta wrote ([`OLD_GUARD_COMMANDS`]) to [`GUARD_COMMAND`]. Whether any was.
fn upgrade_guard(settings: &mut Value) -> bool {
    rewrite_hooks(settings, &["PreToolUse"], OLD_GUARD_COMMANDS, GUARD_COMMAND)
}

/// Rewrite, in `settings`, each context hook running the command an older
/// meta wrote ([`OLD_CONTEXT_COMMAND`]) to [`CONTEXT_COMMAND`], so a merge
/// adds no second one. Whether any was.
fn upgrade_context(settings: &mut Value) -> bool {
    rewrite_hooks(
        settings,
        &["SessionStart", "PreCompact"],
        &[OLD_CONTEXT_COMMAND],
        CONTEXT_COMMAND,
    )
}

/// Rewrite each hook of `events` in `settings` running one of `old` to run
/// `new`. Whether any was.
fn rewrite_hooks(settings: &mut Value, events: &[&str], old: &[&str], new: &str) -> bool {
    let mut upgraded = false;
    for event in events {
        let groups = settings
            .get_mut("hooks")
            .and_then(|hooks| hooks.get_mut(*event))
            .and_then(Value::as_array_mut);
        for group in groups.into_iter().flatten() {
            let hooks = group.get_mut("hooks").and_then(Value::as_array_mut);
            for hook in hooks.into_iter().flatten() {
                if hook
                    .get("command")
                    .and_then(Value::as_str)
                    .is_some_and(|command| old.contains(&command))
                {
                    hook["command"] = json!(new);
                    upgraded = true;
                }
            }
        }
    }
    upgraded
}

fn write_file(path: &Path, content: &str, verbose: bool) -> Result<()> {
    fs::write(path, content).with_context(|| format!("Failed to write {}", escape_path(path)))?;

    if verbose {
        outln!("{} {}", "Wrote".green(), escape_path(path))?;
    } else {
        // Show the parent too: every skill file is named SKILL.md.
        let name = |p: &Path| p.file_name().unwrap_or_default().to_owned();
        let shown = Path::new(&path.parent().map(name).unwrap_or_default()).join(name(path));
        outln!("  {} {}", "✓".green(), escape_path(&shown))?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    /// Skills as an older meta wrote them, byte for byte
    const OLD_WORKSPACE_SKILL: &str = include_str!("../tests/fixtures/meta-workspace-SKILL.md");
    const OLD_GIT_SKILL: &str = include_str!("../tests/fixtures/meta-git-SKILL.md");

    /// The skill meta ships as `name`
    fn skill(name: &str) -> &'static str {
        SKILLS.iter().find(|(n, _)| *n == name).unwrap().1
    }

    /// A real run with `agent` installed
    const RUN: Init = Init {
        mode: ExecutionMode::Execute,
        verbose: false,
        guard: true,
    };

    #[test]
    fn invalid_settings_leave_every_file_unchanged_even_with_force() {
        fn snapshot(root: &Path) -> Vec<(PathBuf, Option<Vec<u8>>)> {
            let mut entries = Vec::new();
            for entry in fs::read_dir(root).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    entries.push((path.clone(), None));
                    entries.extend(snapshot(&path));
                } else {
                    entries.push((path.clone(), Some(fs::read(&path).unwrap())));
                }
            }
            entries.sort();
            entries
        }
        for (content, key) in [
            (r#"[{"user":"data"}]"#, "must hold a JSON object"),
            (r#"{"hooks":[],"theme":"dark"}"#, "key 'hooks'"),
            (r#"{"hooks":{"PreToolUse":{}}}"#, "key 'hooks.PreToolUse'"),
            ("{invalid json", "Invalid JSON"),
        ] {
            let dir = tempdir().unwrap();
            fs::create_dir_all(dir.path().join(".claude/rules")).unwrap();
            fs::write(
                dir.path()
                    .join(".claude/rules/meta-workspace-discipline.md"),
                "keep this rule",
            )
            .unwrap();
            let settings = dir.path().join(".claude").join("settings.json");
            fs::write(&settings, content).unwrap();
            let before = snapshot(dir.path());
            for force in [false, true] {
                let err =
                    install_claude_integration_to(dir.path(), Some(dir.path()), force, false, &RUN)
                        .unwrap_err();
                let message = format!("{err:#}");
                assert!(message.contains(&escape_path(&settings)), "{message}");
                assert!(message.contains(key), "{message}");
                assert_eq!(snapshot(dir.path()), before);
            }
        }
    }

    #[test]
    fn update_removes_only_the_flat_skill_files_an_older_meta_wrote() {
        // meta-discover.md as an older meta wrote it, byte for byte
        let old = include_str!("../tests/fixtures/meta-discover.md");
        let dir = tempdir().unwrap();
        let skills = dir.path().join(".claude/skills");
        fs::create_dir_all(&skills).unwrap();
        fs::write(skills.join("meta-discover.md"), old).unwrap();
        fs::write(skills.join("meta-exec.md"), "# Meta Exec Skill\nmy notes\n").unwrap();
        fs::write(skills.join("my-skill.md"), old).unwrap();
        // without --update or --force, nothing of the user's is touched
        install_claude_integration_to(dir.path(), Some(dir.path()), false, false, &RUN).unwrap();
        assert!(skills.join("meta-discover.md").exists());
        install_claude_integration_to(dir.path(), Some(dir.path()), false, true, &RUN).unwrap();
        assert!(!skills.join("meta-discover.md").exists());
        // changed since, or not a name meta used: kept
        assert!(skills.join("meta-exec.md").exists());
        assert!(skills.join("my-skill.md").exists());
        // as a Windows checkout writes it, with CRLF line endings: the same file
        let crlf = old.replace("\r\n", "\n").replace('\n', "\r\n");
        fs::write(skills.join("meta-discover.md"), crlf).unwrap();
        install_claude_integration_to(dir.path(), Some(dir.path()), false, true, &RUN).unwrap();
        assert!(!skills.join("meta-discover.md").exists());
    }

    #[test]
    fn every_skill_meta_ships_is_listed_as_meta_s() {
        let dir = tempdir().unwrap();
        for (name, content) in SKILLS {
            let blob = blob_of(dir.path(), content).unwrap();
            assert!(
                shipped(&format!("{name}/SKILL.md"), &blob),
                "add `{name}/SKILL.md {blob}` to meta_cli/src/shipped.txt"
            );
        }
    }

    #[test]
    fn update_keeps_a_skill_the_user_edited() {
        let dir = tempdir().unwrap();
        install_claude_integration_to(dir.path(), Some(dir.path()), false, false, &RUN).unwrap();
        let skill = dir.path().join(".meta/skills/meta-workspace/SKILL.md");
        let mine = format!("{}\nmy own note\n", fs::read_to_string(&skill).unwrap());
        fs::write(&skill, &mine).unwrap();
        for force in [false, true] {
            install_claude_integration_to(dir.path(), Some(dir.path()), force, !force, &RUN)
                .unwrap();
            assert_eq!(fs::read_to_string(&skill).unwrap(), mine);
        }
        // one meta wrote, of an older version, is replaced
        let other = dir.path().join(".meta/skills/meta-git/SKILL.md");
        assert!(shipped(
            "meta-git/SKILL.md",
            &blob_id(dir.path(), &other).unwrap()
        ));
        install_claude_integration_to(dir.path(), Some(dir.path()), false, true, &RUN).unwrap();
        assert!(other.exists());
    }

    #[test]
    fn this_repo_runs_the_guard_meta_installs() {
        let settings: Value =
            serde_json::from_str(include_str!("../../.claude/settings.json")).unwrap();
        assert_eq!(
            settings["hooks"]["PreToolUse"][0]["hooks"][0]["command"],
            GUARD_COMMAND
        );
    }

    #[test]
    fn an_older_meta_s_guard_hook_is_made_safe() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let custom_hook = "./target/debug/agent guard; exit 0";
        for command in OLD_GUARD_COMMANDS
            .iter()
            .chain(&["meta agent guard", custom_hook])
        {
            let mut old = json!({"hooks": build_meta_hooks(true), "theme": "dark"});
            old["hooks"]["PreToolUse"][0]["hooks"][0]["command"] = json!(command);
            fs::write(&path, old.to_string()).unwrap();
            // even where agent isn't installed now
            let no_agent = Init {
                guard: false,
                ..RUN
            };
            let plan = prepare_settings(&path, &no_agent).unwrap();
            let custom = *command == custom_hook;
            assert!(
                custom || plan.message.contains("block when"),
                "{}",
                plan.message
            );
            let merged = plan
                .content
                .map_or(old, |content| serde_json::from_str(&content).unwrap());
            let groups = merged["hooks"]["PreToolUse"].as_array().unwrap();
            assert_eq!(groups.len(), 1);
            // a hook of the user's own is left as it is
            let want = if custom { command } else { GUARD_COMMAND };
            assert_eq!(groups[0]["hooks"][0]["command"], want);
            assert_eq!(merged["theme"], "dark");
        }
    }

    #[test]
    fn an_older_meta_s_context_hooks_become_one_nested_context_hook_each() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let mut old = json!({"hooks": build_meta_hooks(true)});
        for event in ["SessionStart", "PreCompact"] {
            old["hooks"][event][0]["hooks"][0]["command"] = json!(OLD_CONTEXT_COMMAND);
        }
        fs::write(&path, old.to_string()).unwrap();
        let plan = prepare_settings(&path, &RUN).unwrap();
        assert!(plan.message.contains("meta -r context"), "{}", plan.message);
        let merged: Value = serde_json::from_str(&plan.content.unwrap()).unwrap();
        for event in ["SessionStart", "PreCompact"] {
            let groups = merged["hooks"][event].as_array().unwrap();
            assert_eq!(groups.len(), 1, "{event}: {groups:?}");
            assert_eq!(groups[0]["hooks"][0]["command"], CONTEXT_COMMAND);
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_guard_command_runs_only_gitkb_s_agent_and_blocks_when_it_fails() {
        use std::os::unix::fs::PermissionsExt;
        let run_hook_in = |shell: &[&str], agent: Option<&str>| {
            let bin = tempdir().unwrap();
            let script = bin.path().join("agent");
            if let Some(agent) = agent {
                fs::write(&script, agent).unwrap();
                fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
            }
            let path = format!("{}:/usr/bin:/bin", bin.path().display());
            #[expect(
                clippy::disallowed_methods,
                reason = "runs the hook as Claude Code does"
            )]
            let out = std::process::Command::new(shell[0])
                .args(&shell[1..])
                .args(["-c", GUARD_COMMAND])
                .env("PATH", path)
                .output()
                .unwrap();
            (
                out.status.code(),
                String::from_utf8_lossy(&out.stdout).into_owned(),
            )
        };
        let run_hook = |agent| run_hook_in(&["sh"], agent);
        // another program named agent, failing with the status that blocks
        let foreign = "#!/bin/sh\necho 'usage: agent [task]'\nexit 2\n";
        assert_eq!(run_hook(Some(foreign)), (Some(0), String::new()));
        // none at all
        assert_eq!(run_hook(None), (Some(0), String::new()));
        // gitkb's agent: its decision reaches Claude Code
        let gitkb = "#!/bin/sh\nif [ \"$1\" = --help ]; then echo 'Claude Code agent toolkit'; exit 0; fi\n";
        let deny = format!("{gitkb}echo '{{\"deny\":1}}'\n");
        assert_eq!(run_hook(Some(&deny)), (Some(0), "{\"deny\":1}\n".into()));
        // and its crash, silent, blocks the call (exit 2)
        let crash = format!("{gitkb}exit 1\n");
        assert_eq!(run_hook(Some(&crash)), (Some(2), String::new()));
        // a long --help under pipefail still reaches the guard
        let long = deny.replace("exit 0; fi", "printf '%s\\n' $(seq 100000); exit 0; fi");
        let pipefail = run_hook_in(&["bash", "-o", "pipefail"], Some(&long));
        assert_eq!(pipefail, (Some(0), "{\"deny\":1}\n".into()));
    }

    #[test]
    fn a_changed_hook_timeout_is_still_metas_hook() {
        let dir = tempdir().unwrap();
        let settings = dir.path().join("settings.json");
        let mut hooks = build_meta_hooks(true);
        hooks["SessionStart"][0]["hooks"][0]["timeout"] = json!(30);
        fs::write(&settings, json!({ "hooks": hooks }).to_string()).unwrap();
        let plan = prepare_settings(&settings, &RUN).unwrap();
        assert!(plan.content.is_none(), "{}", plan.message);
    }

    #[cfg(unix)]
    #[test]
    fn merged_settings_keep_their_file_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let settings = dir.path().join("settings.json");
        fs::write(&settings, r#"{"theme":"dark"}"#).unwrap();
        fs::set_permissions(&settings, fs::Permissions::from_mode(0o644)).unwrap();
        let plan = prepare_settings(&settings, &RUN).unwrap();
        write_settings_atomic(&settings, &plan.content.unwrap()).unwrap();
        let mode = fs::metadata(&settings).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o644);
    }

    #[test]
    fn settings_plan_compares_matchers_and_reports_no_write() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let mut settings = json!({"hooks": build_meta_hooks(true), "theme": "dark"});
        settings["hooks"]["PreToolUse"][0]["matcher"] = json!("Read");
        fs::write(&path, serde_json::to_string(&settings).unwrap()).unwrap();
        let plan = prepare_settings(&path, &RUN).unwrap();
        assert_eq!(plan.message, "Added PreToolUse hooks to");
        let content = plan.content.unwrap();
        let merged: Value = serde_json::from_str(&content).unwrap();
        assert_eq!(merged["theme"], "dark");
        assert_eq!(merged["hooks"]["PreToolUse"].as_array().unwrap().len(), 2);
        assert_eq!(merged["hooks"]["PreToolUse"][1]["matcher"], "Bash");
        write_settings_atomic(&path, &content).unwrap();
        let plan = prepare_settings(&path, &RUN).unwrap();
        assert_eq!(plan.message, "Already has meta's hooks (no write):");
        assert!(plan.content.is_none());
        assert_eq!(fs::read_to_string(path).unwrap(), content);
    }

    #[test]
    fn skills_go_in_the_home_folder_and_only_hooks_in_the_workspace() {
        let (home, ws) = (tempdir().unwrap(), tempdir().unwrap());
        install_claude_integration_to(home.path(), Some(ws.path()), false, false, &RUN).unwrap();
        for (name, content) in SKILLS {
            let installed = home.path().join(".meta/skills").join(name).join("SKILL.md");
            assert_eq!(fs::read_to_string(installed).unwrap(), *content);
            assert_linked(home.path(), ".claude/skills", name);
            assert_linked(home.path(), ".agents/skills", name);
        }
        assert!(!home.path().join(".claude/settings.json").exists());
        let entries: Vec<_> = fs::read_dir(ws.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, [".claude"], "only the hooks go in the workspace");
        let settings = fs::read_to_string(ws.path().join(".claude/settings.json")).unwrap();
        assert!(settings.contains(CONTEXT_COMMAND));
        assert!(!ws.path().join(".claude/skills").exists());
    }

    #[test]
    fn outside_a_workspace_only_the_skills_are_installed() {
        let home = tempdir().unwrap();
        for (force, update) in [(false, false), (true, false), (false, true)] {
            install_claude_integration_to(home.path(), None, force, update, &RUN).unwrap();
            assert_linked(home.path(), ".claude/skills", "meta-git");
            assert!(!home.path().join(".claude/settings.json").exists());
        }
    }

    #[test]
    fn remove_local_takes_meta_s_skills_out_of_the_workspace_and_nothing_else_does() {
        let (home, ws) = (tempdir().unwrap(), tempdir().unwrap());
        let ws = ws.path();
        // as --local or an older meta installed them: in the workspace
        install_claude_integration_to(ws, Some(ws), false, false, &RUN).unwrap();
        fs::write(ws.join(".meta/skills/meta-git/SKILL.md"), OLD_GIT_SKILL).unwrap();
        let edited = ws.join(".meta/skills/meta-exec/SKILL.md");
        fs::write(&edited, "my edit").unwrap();
        let mine = ws.join(".claude/skills/mine/SKILL.md");
        fs::create_dir_all(mine.parent().unwrap()).unwrap();
        fs::write(&mine, "mine").unwrap();
        let settings = fs::read(ws.join(".claude/settings.json")).unwrap();

        // a home install, refreshed or forced, leaves the workspace's copies
        for (force, update) in [(false, false), (false, true), (true, false)] {
            install_claude_integration_to(home.path(), Some(ws), force, update, &RUN).unwrap();
            assert_linked(home.path(), ".claude/skills", "meta-git");
            assert_linked(ws, ".claude/skills", "meta-git");
            assert_eq!(
                fs::read_to_string(ws.join(".meta/skills/meta-git/SKILL.md")).unwrap(),
                OLD_GIT_SKILL
            );
        }

        let preview = Init {
            mode: ExecutionMode::Preview,
            ..RUN
        };
        remove_local_skills(home.path(), ws, &preview).unwrap();
        assert_linked(ws, ".agents/skills", "meta-git");

        remove_local_skills(home.path(), ws, &RUN).unwrap();
        for (name, _) in SKILLS.iter().filter(|(name, _)| *name != "meta-exec") {
            assert!(!ws.join(".meta/skills").join(name).exists(), "{name}");
            for agent_dir in AGENT_SKILL_DIRS {
                assert!(fs::symlink_metadata(ws.join(agent_dir).join(name)).is_err());
            }
        }
        // an edited skill stays, loadable; so do the user's own and the settings
        assert_eq!(fs::read_to_string(&edited).unwrap(), "my edit");
        assert_linked(ws, ".claude/skills", "meta-exec");
        assert_linked(ws, ".agents/skills", "meta-exec");
        assert_eq!(fs::read_to_string(&mine).unwrap(), "mine");
        assert_eq!(
            fs::read(ws.join(".claude/settings.json")).unwrap(),
            settings
        );
        assert_linked(home.path(), ".claude/skills", "meta-git");

        // once the edit is moved away, the folders meta made go too
        fs::remove_file(&edited).unwrap();
        fs::remove_dir(edited.parent().unwrap()).unwrap();
        remove_local_skills(home.path(), ws, &RUN).unwrap();
        assert!(!ws.join(".meta").exists());
        assert!(!ws.join(".agents").exists());
        assert!(ws.join(".claude/skills/mine").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_workspace_whose_skills_folder_is_the_home_one_loses_nothing() {
        let (home, ws) = (tempdir().unwrap(), tempdir().unwrap());
        install_claude_integration_to(home.path(), None, false, false, &RUN).unwrap();
        symlink_dir(home.path().join(".meta"), ws.path().join(".meta")).unwrap();
        remove_local_skills(home.path(), ws.path(), &RUN).unwrap();
        remove_local_skills(home.path(), home.path(), &RUN).unwrap();
        for (name, _) in SKILLS {
            assert_linked(home.path(), ".claude/skills", name);
        }
    }

    #[test]
    fn test_install_creates_skills_and_settings() {
        let dir = tempdir().unwrap();

        // Create a .meta.yaml file so it looks like a meta repo
        fs::write(dir.path().join(".meta.yaml"), "projects: {}\n").unwrap();

        install_claude_integration_to(dir.path(), Some(dir.path()), false, false, &RUN).unwrap();

        let claude_dir = dir.path().join(".claude");

        // Skills are real folders in .meta/skills/, linked into the agent folders
        for (name, _) in SKILLS {
            let skill =
                fs::read_to_string(dir.path().join(".meta/skills").join(name).join("SKILL.md"))
                    .unwrap();
            let mut lines = skill.lines();
            assert_eq!(lines.next(), Some("---"));
            assert_eq!(lines.next(), Some(format!("name: {name}").as_str()));
            assert!(lines.next().is_some_and(|l| l.starts_with("description: ")));
            assert_linked(dir.path(), ".claude/skills", name);
            assert_linked(dir.path(), ".agents/skills", name);
        }
        assert!(!dir.path().join(".cursor").exists());
        // the skills hold what rules once did
        assert!(!claude_dir.join("rules").exists());

        // Settings.json should exist with hook configuration
        let settings_path = claude_dir.join("settings.json");
        assert!(settings_path.exists());
        let settings_content = fs::read_to_string(&settings_path).unwrap();
        assert!(settings_content.contains("hooks"));
        assert!(settings_content.contains("SessionStart"));
        assert!(settings_content.contains("PreToolUse"));
        assert!(settings_content.contains("PreCompact"));
        assert!(settings_content.contains(CONTEXT_COMMAND));
        assert!(settings_content.contains("agent guard"));
    }

    #[test]
    fn test_install_skips_existing_files() {
        let dir = tempdir().unwrap();

        let claude_dir = dir.path().join(".claude");
        let skills_dir = claude_dir.join("skills");
        fs::create_dir_all(skills_dir.join("meta-workspace")).unwrap();

        // Create existing skill file
        let existing_skill = skills_dir.join("meta-workspace").join("SKILL.md");
        fs::write(&existing_skill, "custom content").unwrap();

        // Create existing settings.json
        let existing_settings = claude_dir.join("settings.json");
        fs::write(&existing_settings, r#"{"custom": true}"#).unwrap();

        install_claude_integration_to(dir.path(), Some(dir.path()), false, false, &RUN).unwrap();

        // Should not overwrite the skill
        let skill_content = fs::read_to_string(&existing_skill).unwrap();
        assert_eq!(skill_content, "custom content");

        // Settings should be MERGED (not overwritten, not skipped)
        let settings_content = fs::read_to_string(&existing_settings).unwrap();
        let settings: Value = serde_json::from_str(&settings_content).unwrap();
        assert!(
            settings.get("custom").is_some(),
            "should preserve custom key"
        );
        assert!(settings.get("hooks").is_some(), "should add hooks");
    }

    #[test]
    fn test_install_force_overwrites() {
        let dir = tempdir().unwrap();

        let claude_dir = dir.path().join(".claude");
        let meta_skill_dir = dir.path().join(".meta/skills/meta-workspace");
        fs::create_dir_all(&meta_skill_dir).unwrap();
        fs::create_dir_all(&claude_dir).unwrap();

        // Create existing files with different content: the skill as an
        // older meta wrote it
        let existing_skill = meta_skill_dir.join("SKILL.md");
        fs::write(&existing_skill, OLD_WORKSPACE_SKILL).unwrap();

        let existing_settings = claude_dir.join("settings.json");
        fs::write(&existing_settings, r#"{"custom": true}"#).unwrap();

        install_claude_integration_to(dir.path(), Some(dir.path()), true, false, &RUN).unwrap();

        // Should overwrite with embedded content
        let skill_content = fs::read_to_string(&existing_skill).unwrap();
        assert_eq!(skill_content, skill("meta-workspace"));

        // --force still merges settings.
        let settings_content = fs::read_to_string(&existing_settings).unwrap();
        let settings: Value = serde_json::from_str(&settings_content).unwrap();
        assert!(
            settings.get("custom").is_some(),
            "should preserve custom key with --force"
        );
        assert!(settings.get("hooks").is_some(), "should have hooks");
    }

    #[test]
    fn test_update_flag_refreshes_content_skips_settings() {
        let dir = tempdir().unwrap();

        let claude_dir = dir.path().join(".claude");
        let meta_skill_dir = dir.path().join(".meta/skills/meta-workspace");
        fs::create_dir_all(&meta_skill_dir).unwrap();
        fs::create_dir_all(&claude_dir).unwrap();

        // Create existing files: the skill as an older meta wrote it
        let existing_skill = meta_skill_dir.join("SKILL.md");
        fs::write(&existing_skill, OLD_WORKSPACE_SKILL).unwrap();

        let existing_settings = claude_dir.join("settings.json");
        fs::write(
            &existing_settings,
            r#"{"hooks": {"Stop": [{"hooks": [{"type": "prompt", "prompt": "custom"}]}]}}"#,
        )
        .unwrap();

        // Use --update flag
        install_claude_integration_to(dir.path(), Some(dir.path()), false, true, &RUN).unwrap();

        // Skills should be updated
        let skill_content = fs::read_to_string(&existing_skill).unwrap();
        assert_eq!(
            skill_content,
            skill("meta-workspace"),
            "skill should be updated"
        );

        // Settings should be UNTOUCHED
        let settings_content = fs::read_to_string(&existing_settings).unwrap();
        assert!(
            settings_content.contains("custom"),
            "settings should be preserved"
        );
        assert!(
            !settings_content.contains("SessionStart"),
            "meta hooks should NOT be added"
        );
    }

    /// Assert `<agent_dir>/<name>` is meta's link, or its marked copy where links can't be made.
    fn assert_linked(root: &Path, agent_dir: &str, name: &str) {
        let link = root.join(agent_dir).join(name);
        let target = PathBuf::from("../..").join(".meta/skills").join(name);
        let meta = fs::symlink_metadata(&link).unwrap();
        if meta.file_type().is_symlink() || !cfg!(windows) {
            assert_eq!(
                fs::read_link(&link).ok(),
                Some(target),
                "{}",
                link.display()
            );
        } else {
            assert!(link.join(".meta-skill-copy").is_file());
        }
        assert_eq!(
            fs::read_to_string(link.join("SKILL.md")).unwrap(),
            fs::read_to_string(root.join(".meta/skills").join(name).join("SKILL.md")).unwrap()
        );
    }

    #[test]
    fn test_update_replaces_marked_copies_with_links() {
        let dir = tempdir().unwrap();
        let copy = dir.path().join(".claude/skills/meta-git");
        fs::create_dir_all(&copy).unwrap();
        // a copy an older meta made
        fs::write(copy.join("SKILL.md"), OLD_GIT_SKILL).unwrap();
        fs::write(copy.join(".meta-skill-copy"), "").unwrap();

        install_claude_integration_to(dir.path(), Some(dir.path()), false, false, &RUN).unwrap();
        assert_eq!(
            fs::read_to_string(copy.join("SKILL.md")).unwrap(),
            OLD_GIT_SKILL
        );

        install_claude_integration_to(dir.path(), Some(dir.path()), false, true, &RUN).unwrap();
        assert_linked(dir.path(), ".claude/skills", "meta-git");
    }

    #[test]
    fn test_update_leaves_foreign_entries_alone() {
        let dir = tempdir().unwrap();
        let skills_dir = dir.path().join(".claude/skills");
        // A folder with more than meta wrote, and a file
        fs::create_dir_all(skills_dir.join("meta-git")).unwrap();
        fs::write(skills_dir.join("meta-git/SKILL.md"), "mine").unwrap();
        fs::write(skills_dir.join("meta-git/notes.md"), "mine").unwrap();
        fs::write(skills_dir.join("meta-exec"), "mine").unwrap();

        for (force, update) in [(false, true), (true, false)] {
            install_claude_integration_to(dir.path(), Some(dir.path()), force, update, &RUN)
                .unwrap();
            assert_eq!(
                fs::read_to_string(skills_dir.join("meta-git/SKILL.md")).unwrap(),
                "mine"
            );
            assert_eq!(
                fs::read_to_string(skills_dir.join("meta-git/notes.md")).unwrap(),
                "mine"
            );
            assert_eq!(
                fs::read_to_string(skills_dir.join("meta-exec")).unwrap(),
                "mine"
            );
            assert_linked(dir.path(), ".claude/skills", "meta-safety");
        }
    }

    #[test]
    fn test_update_keeps_unmarked_skill_folders() {
        // A folder holding only a `SKILL.md`, without meta's marker, is not meta's,
        // even when it holds the text meta ships
        let shipped = SKILLS
            .iter()
            .find(|(name, _)| *name == "meta-git")
            .unwrap()
            .1;
        for text in ["another tool", shipped] {
            let dir = tempdir().unwrap();
            let other = dir.path().join(".claude/skills/meta-git");
            fs::create_dir_all(&other).unwrap();
            fs::write(other.join("SKILL.md"), text).unwrap();

            for (force, update) in [(false, true), (true, false)] {
                install_claude_integration_to(dir.path(), Some(dir.path()), force, update, &RUN)
                    .unwrap();
                assert!(!fs::symlink_metadata(&other).unwrap().is_symlink());
                assert_eq!(fs::read_to_string(other.join("SKILL.md")).unwrap(), text);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_settings_merge_atomically() {
        use std::os::unix::fs::PermissionsExt;
        for link_folder in [false, true] {
            for force in [false, true] {
                let dir = tempdir().unwrap();
                let other = tempdir().unwrap();
                let target = other.path().join("settings.json");
                let original = r#"{"other":true,"hooks":{"Stop":[{"hooks":[{"type":"command","command":"custom"}]}]}}"#;
                fs::write(&target, original).unwrap();
                fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
                let old_inode = other.path().join("old-settings.json");
                fs::hard_link(&target, &old_inode).unwrap();
                let claude = dir.path().join(".claude");
                let settings = claude.join("settings.json");
                let link = if link_folder {
                    symlink_dir(other.path(), &claude).unwrap();
                    &claude
                } else {
                    fs::create_dir(&claude).unwrap();
                    symlink_dir("settings.json", other.path().join("stowed.json")).unwrap();
                    symlink_dir(other.path().join("stowed.json"), &settings).unwrap();
                    &settings
                };
                let destination = fs::read_link(link).unwrap();
                install_claude_integration_to(
                    dir.path(),
                    Some(dir.path()),
                    force,
                    false,
                    &Init {
                        mode: ExecutionMode::Preview,
                        ..RUN
                    },
                )
                .unwrap();
                assert_eq!(fs::read_to_string(&target).unwrap(), original);
                assert_eq!(fs::read_link(link).unwrap(), destination);
                install_claude_integration_to(dir.path(), Some(dir.path()), force, true, &RUN)
                    .unwrap();
                assert_eq!(fs::read_to_string(&target).unwrap(), original);
                install_claude_integration_to(dir.path(), Some(dir.path()), force, false, &RUN)
                    .unwrap();
                let merged: Value =
                    serde_json::from_str(&fs::read_to_string(&target).unwrap()).unwrap();
                assert_eq!(installed_hooks(&merged).len(), 3);
                assert_eq!(merged["other"], true);
                assert_eq!(merged["hooks"]["Stop"][0]["hooks"][0]["command"], "custom");
                assert_eq!(fs::read_link(link).unwrap(), destination);
                assert_eq!(
                    fs::read_to_string(&old_inode).unwrap(),
                    original,
                    "replace the target atomically"
                );
                assert_eq!(
                    fs::metadata(&target).unwrap().permissions().mode() & 0o777,
                    0o640
                );
                if !link_folder {
                    assert_eq!(
                        fs::read_link(other.path().join("stowed.json")).unwrap(),
                        Path::new("settings.json")
                    );
                }
                install_claude_integration_to(dir.path(), Some(dir.path()), force, false, &RUN)
                    .unwrap();
                assert_eq!(
                    serde_json::from_str::<Value>(&fs::read_to_string(&target).unwrap()).unwrap(),
                    merged
                );
            }
        }
    }

    #[test]
    fn test_update_replaces_git_link_placeholders() {
        let dir = tempdir().unwrap();
        // What git checks a link out as with core.symlinks=false
        let placeholder = dir.path().join(".agents/skills/meta-git");
        fs::create_dir_all(placeholder.parent().unwrap()).unwrap();
        fs::write(&placeholder, "../../.meta/skills/meta-git").unwrap();
        let other = dir.path().join(".agents/skills/meta-exec");
        fs::write(&other, "../../.other/meta-exec").unwrap();

        install_claude_integration_to(dir.path(), Some(dir.path()), false, true, &RUN).unwrap();

        assert_linked(dir.path(), ".agents/skills", "meta-git");
        assert_eq!(fs::read_to_string(other).unwrap(), "../../.other/meta-exec");
    }

    #[test]
    fn test_copies_installed_skill_when_links_fail() {
        let dir = tempdir().unwrap();
        let skill = dir.path().join(".meta/skills/meta-git/SKILL.md");
        fs::create_dir_all(skill.parent().unwrap()).unwrap();
        fs::write(&skill, "committed skill").unwrap();
        let fail = |_: &Path, _: &Path| Err(std::io::Error::other("no links"));

        let report = install_skills_with(dir.path(), false, &RUN, fail).unwrap();

        assert_eq!(report.copied, 2 * SKILLS.len());
        let copy = dir.path().join(".claude/skills/meta-git");
        assert_eq!(
            fs::read_to_string(copy.join("SKILL.md")).unwrap(),
            "committed skill"
        );
        assert!(copy.join(".meta-skill-copy").is_file());

        // Later runs know the copies are meta's: kept by default, replaced with --update
        let report = install_skills_with(dir.path(), false, &RUN, fail).unwrap();
        assert_eq!(report.copied, 0);
        install_claude_integration_to(dir.path(), Some(dir.path()), false, true, &RUN).unwrap();
        assert_linked(dir.path(), ".claude/skills", "meta-git");
    }

    #[test]
    fn update_keeps_a_skill_copy_the_user_edited() {
        let dir = tempdir().unwrap();
        let fail = |_: &Path, _: &Path| Err(std::io::Error::other("no links"));
        let install = |overwrite| install_skills_with(dir.path(), overwrite, &RUN, fail).unwrap();
        install(false);
        let copy = dir.path().join(".claude/skills/meta-workspace/SKILL.md");
        let mine = format!("{}\nmy own note\n", fs::read_to_string(&copy).unwrap());
        fs::write(&copy, &mine).unwrap();
        // an older meta's copy of another skill is meta's to replace
        let old = dir.path().join(".claude/skills/meta-git/SKILL.md");
        fs::write(&old, OLD_GIT_SKILL).unwrap();
        let report = install(true);
        assert_eq!(fs::read_to_string(&copy).unwrap(), mine);
        assert_eq!(fs::read_to_string(&old).unwrap(), skill("meta-git"));
        assert!(report.copied > 0);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_agent_skill_dirs_create_working_links() {
        let dir = tempdir().unwrap();
        let other = tempdir().unwrap();
        for agent in AGENT_SKILL_DIRS {
            let link = dir.path().join(agent);
            let target = other.path().join(agent);
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            fs::create_dir_all(&target).unwrap();
            symlink_dir(&target, &link).unwrap();
        }
        for update in [false, true] {
            install_claude_integration_to(dir.path(), Some(dir.path()), false, update, &RUN)
                .unwrap();
            for agent in AGENT_SKILL_DIRS {
                let folder = dir.path().join(agent);
                assert!(fs::symlink_metadata(&folder).unwrap().is_symlink());
                for (name, content) in SKILLS {
                    let link = folder.join(name);
                    assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
                    assert_eq!(fs::read_to_string(link.join("SKILL.md")).unwrap(), *content);
                    assert_eq!(
                        fs::canonicalize(&link).unwrap(),
                        fs::canonicalize(dir.path().join(".meta/skills").join(name)).unwrap()
                    );
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_tool_skill_paths_follow_overwrite_policy() {
        for rel in [
            ".meta/skills",
            ".meta/skills/meta-git",
            ".meta/skills/meta-git/SKILL.md",
        ] {
            let dir = tempdir().unwrap();
            let other = tempdir().unwrap();
            let link = dir.path().join(rel);
            let suffix = Path::new(".meta/skills/meta-git/SKILL.md")
                .strip_prefix(rel)
                .unwrap();
            let target = other.path().join("target");
            let file = if suffix.as_os_str().is_empty() {
                target.clone()
            } else {
                target.join(suffix)
            };
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, OLD_GIT_SKILL).unwrap();
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            symlink_dir(&target, &link).unwrap();
            install_claude_integration_to(dir.path(), Some(dir.path()), false, false, &RUN)
                .unwrap();
            assert_eq!(fs::read_to_string(&file).unwrap(), OLD_GIT_SKILL);
            install_claude_integration_to(dir.path(), Some(dir.path()), false, true, &RUN).unwrap();
            assert_eq!(fs::read_to_string(&file).unwrap(), skill("meta-git"));
            assert_eq!(fs::read_link(&link).unwrap(), target);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_skill_link_meta_did_not_make_is_left_alone() {
        // another tool's skill linked in under meta's name: nothing of meta's
        // is behind it, so no mode writes there
        let dir = tempdir().unwrap();
        let other = tempdir().unwrap();
        for agent in AGENT_SKILL_DIRS {
            let skills = dir.path().join(agent);
            let target = other.path().join(agent);
            fs::create_dir_all(&skills).unwrap();
            fs::create_dir_all(&target).unwrap();
            fs::write(target.join("SKILL.md"), "custom skill").unwrap();
            symlink_dir(&target, skills.join("meta-git")).unwrap();
        }
        for (force, update) in [(false, false), (true, false), (false, true)] {
            install_claude_integration_to(dir.path(), Some(dir.path()), force, update, &RUN)
                .unwrap();
            for agent in AGENT_SKILL_DIRS {
                let target = other.path().join(agent);
                assert_eq!(
                    fs::read_to_string(target.join("SKILL.md")).unwrap(),
                    "custom skill"
                );
                assert_eq!(
                    fs::read_link(dir.path().join(agent).join("meta-git")).unwrap(),
                    target
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_invalid_settings_are_refused_before_writes() {
        let dir = tempdir().unwrap();
        let other = tempdir().unwrap();
        let target = other.path().join("settings.json");
        fs::write(&target, "{invalid json").unwrap();
        fs::create_dir(dir.path().join(".claude")).unwrap();
        let link = dir.path().join(".claude/settings.json");
        symlink_dir(&target, &link).unwrap();
        for force in [false, true] {
            let err =
                install_claude_integration_to(dir.path(), Some(dir.path()), force, false, &RUN)
                    .unwrap_err();
            assert!(format!("{err:#}").contains("Invalid JSON"));
            assert_eq!(fs::read_to_string(&target).unwrap(), "{invalid json");
            assert_eq!(fs::read_link(&link).unwrap(), target);
            assert!(!dir.path().join(".meta").exists());
            assert!(!dir.path().join(".claude/rules").exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn preview_and_dangling_skill_dirs_leave_links_intact() {
        let dir = tempdir().unwrap();
        let other = tempdir().unwrap();
        fs::create_dir(dir.path().join(".claude")).unwrap();
        let settings = other.path().join("settings.json");
        fs::write(&settings, "{}").unwrap();
        symlink_dir(&settings, dir.path().join(".claude/settings.json")).unwrap();
        for rel in [
            ".claude/rules",
            ".claude/skills",
            ".agents/skills",
            ".meta/skills/meta-git",
        ] {
            let link = dir.path().join(rel);
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            symlink_dir(other.path().join(rel), &link).unwrap();
        }
        let preview = Init {
            mode: ExecutionMode::Preview,
            ..RUN
        };
        install_claude_integration_to(dir.path(), Some(dir.path()), true, false, &preview).unwrap();
        assert_eq!(fs::read_to_string(&settings).unwrap(), "{}");
        assert_eq!(fs::read_dir(other.path()).unwrap().count(), 1);
        assert_eq!(
            fs::read_dir(dir.path().join(".meta/skills"))
                .unwrap()
                .count(),
            1
        );
        // a folder that leads nowhere is an error, as for `mkdir -p`, named;
        // the links stay as they are
        let err = install_claude_integration_to(dir.path(), Some(dir.path()), true, false, &RUN)
            .unwrap_err();
        assert!(format!("{err:#}").contains("Failed to create"), "{err:#}");
        for rel in [".claude/rules", ".claude/skills", ".agents/skills"] {
            assert_eq!(
                fs::read_link(dir.path().join(rel)).unwrap(),
                other.path().join(rel)
            );
        }
    }

    #[test]
    fn test_merge_preserves_existing_hooks() {
        let existing = json!({
            "hooks": {
                "Stop": [{
                    "hooks": [{
                        "type": "prompt",
                        "prompt": "custom stop hook",
                        "timeout": 30
                    }]
                }]
            },
            "permissions": {
                "allow": ["Bash(git:*)"]
            }
        });

        let meta_hooks = build_meta_hooks(true);
        let merged =
            merge_hooks_into_settings(existing, meta_hooks, Path::new("settings.json")).unwrap();

        // Should preserve existing Stop hook
        assert!(merged["hooks"]["Stop"].is_array());
        let stop_hooks = merged["hooks"]["Stop"].as_array().unwrap();
        assert!(stop_hooks
            .iter()
            .any(|h| h["hooks"][0]["prompt"] == "custom stop hook"));

        // Should add meta hooks
        assert!(merged["hooks"]["SessionStart"].is_array());
        assert!(merged["hooks"]["PreToolUse"].is_array());
        assert!(merged["hooks"]["PreCompact"].is_array());

        // Should preserve other settings
        assert!(merged["permissions"]["allow"].is_array());
    }

    #[test]
    fn test_merge_avoids_duplicate_hooks() {
        // Create existing settings that already have meta hooks
        let existing = json!({
            "hooks": {
                "SessionStart": [{
                    "hooks": [{
                        "type": "command",
                        "command": CONTEXT_COMMAND,
                        "timeout": 10
                    }]
                }]
            }
        });

        let meta_hooks = build_meta_hooks(true);
        let merged =
            merge_hooks_into_settings(existing, meta_hooks, Path::new("settings.json")).unwrap();

        // Should NOT duplicate SessionStart hook
        let session_hooks = merged["hooks"]["SessionStart"].as_array().unwrap();
        assert_eq!(session_hooks.len(), 1, "should not duplicate existing hook");

        // Should still add other hooks
        assert!(merged["hooks"]["PreToolUse"].is_array());
        assert!(merged["hooks"]["PreCompact"].is_array());
    }

    #[test]
    fn test_settings_does_not_affect_local_settings() {
        let dir = tempdir().unwrap();

        let claude_dir = dir.path().join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();

        // Create a settings.local.json (personal config)
        let local_settings = claude_dir.join("settings.local.json");
        fs::write(
            &local_settings,
            r#"{"permissions": {"allow": ["Bash(git:*)"]}}"#,
        )
        .unwrap();

        fs::write(dir.path().join(".meta.yaml"), "projects: {}\n").unwrap();
        install_claude_integration_to(dir.path(), Some(dir.path()), false, false, &RUN).unwrap();

        // settings.local.json should be untouched
        let local_content = fs::read_to_string(&local_settings).unwrap();
        assert!(local_content.contains("permissions"));
        assert!(!local_content.contains("hooks"));
    }

    #[test]
    fn test_build_meta_hooks_structure() {
        let hooks = build_meta_hooks(true);

        // Should have exactly 3 lifecycle hooks
        assert_eq!(hooks.len(), 3);
        assert!(hooks.contains_key("SessionStart"));
        assert!(hooks.contains_key("PreToolUse"));
        assert!(hooks.contains_key("PreCompact"));

        // SessionStart should call meta context
        let session = &hooks["SessionStart"];
        assert!(session[0]["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .contains("meta -r context"));

        // PreToolUse should have Bash matcher and call agent guard
        let pre_tool = &hooks["PreToolUse"];
        assert_eq!(pre_tool[0]["matcher"], "Bash");
        assert!(pre_tool[0]["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .contains("agent guard"));

        // PreCompact should call meta context
        let pre_compact = &hooks["PreCompact"];
        assert!(pre_compact[0]["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .contains("meta -r context"));
    }
}
