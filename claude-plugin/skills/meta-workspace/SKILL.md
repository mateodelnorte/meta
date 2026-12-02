---
name: meta-workspace
description: Understanding and operating in meta repository workspaces with .meta.yaml configuration. Use only in a meta workspace (a .meta.yaml at or above the current folder).
---

# Meta Workspace Skill

This project is a **meta repository** - a parent repo that manages a graph of child repositories, each with its own git history. Understanding this structure is essential for effective operation.

In the commands below, `<repo>` is a repo's `.meta.yaml` name or its path from the nearest `.meta.yaml` (with `-r` or `-A`, from the workspace root: a repo of a nested meta repo needs one of them), and `<tag>` one of its tags. The `.meta.yaml` shown is an example.

## Working in a Meta Repo

1. **The primary checkout is pull-only** (`meta -r git pull --ff-only`, then `meta -r git update` to clone what is missing): every change goes in a worktree set (the `meta-worktree` skill).
2. **Use `meta git` for cross-repo git**, not raw `git`: `meta git status` shows every repo at once; `meta git commit -m "msg"` commits what is staged, in each repo that has staged changes.
3. **Use `meta exec` for cross-repo commands**, not `cd <repo> && <command>`: `meta exec -- npm install` runs in every repo; `meta --include <repo>,<repo> exec -- <command>` in the ones named.
4. **Check scope before committing**: `meta git status` shows which repos have changes; commit only where you mean to.
5. **Target precisely with filters**: `--include <repo>,<repo>` only these repos, `--exclude <repo>` all but this one, `--tag <tag>` the repos with this tag.

## Starting a Session

When you begin working in a meta repo, discover its structure:

```bash
meta -A --json project list
```

This returns repos, paths, and tags. Use this to:
- Know which repos exist before making changes
- Identify available tags for filtering operations

For what depends on what, read `depends_on` and `provides` in `.meta.yaml`, or ask `meta -r project dependents <repo>`.

Run `meta git status` to see the current state of every repo at this level (`meta -r git status`: the meta repos nested below it too; `meta -A git status`: the whole workspace, from anywhere).

`meta init skills` installs this guidance in your home folder, for every workspace and worktree set (`--local`: in the workspace instead, to be committed); rerun it with `--update` after upgrading meta.

## Why This Matters

In a meta repo, changes often span multiple repositories. Using `meta` commands instead of plain `git` lets you:
- **Operate on every repo with one command** - fewer tool calls, less context
- **Maintain consistency** - same commit message, same branch across repos
- **Never miss a repo** - meta tracks them all

## The Meta Config

One config file in the workspace root, `.meta.yaml`, defines the child
repositories.

```yaml
projects:
  api: git@github.com:org/api.git
  web:
    repo: git@github.com:org/web.git
    path: frontend/web
    tags: [frontend, typescript]
```

**Simple format**: `name: git-url` - clones to `./name`
**Extended format**: a mapping; every key is optional (`repo`, `path`, `branch`, `tags`, `provides`, `depends_on`, `meta: true` for a nested meta repo). `branch` is the branch the project starts from: clones check it out and worktree sets start new branches from it; without it, the remote's default branch. It never moves a repo that is already cloned.

### Removing a Repo From the Workspace

1. Delete its entry from `.meta.yaml`.
2. Preview, then remove the folder: `meta --dry-run git update --prune`, then `meta git update --prune`.

The folder goes only when it holds nothing a remote doesn't have; otherwise meta keeps it and says what it holds (uncommitted or untracked files, stashes, commits or tags on no remote, worktrees): push that, or ask before deleting it. Files git ignores (`.env`) are deleted with the folder and named first. Don't `rm -rf` the folder yourself.

## Discovering What's Here

```bash
# List all projects in this workspace
meta project list

# See git status across every repo at once
meta git status
```

## Filtering by Tag

When projects have tags, filter operations:

```bash
# The tagged repos (not the root: it has no tags; add it with --include .;
# -r: the tags of nested meta repos' projects too)
meta -r --tag <tag> git status

# Any of several tags (comma-separated)
meta -r --tag <tag>,<tag> exec -- make test

# Exclude specific repos
meta --exclude <repo> git pull
```

## Nested Meta Repos

Meta repos can contain other meta repos. meta reaches them at three levels, chosen before the command: no option, the nearest `.meta.yaml`; `-r`, that one and the meta repos nested under it; `-A`, the whole workspace from its outermost `.meta.yaml`, wherever you are (at the root, `-r` and `-A` are the same). With `-r` or `-A`, repos are named by their path from the workspace root.

```bash
# Clone a meta repo and ALL nested meta repos
meta -r git clone <url>

# Status across the meta repos nested below here
meta -r git status

# Status across the whole workspace, from anywhere
meta -A git status
```

meta's `--depth N`, before the command, limits how deep into nested meta repos it goes (`meta -r --depth 1 git clone <url>`); after `git clone`, `--depth N` is git's history depth.

## MCP Tools for Workspace Discovery

The meta MCP server gives structured JSON. Start it with `meta-mcp`, which speaks MCP over stdio for the workspace or set it starts in, or install the Claude Code plugin, which registers it. To register it yourself, in `.mcp.json`:

```json
{"mcpServers": {"meta": {"command": "meta-mcp", "args": []}}}
```

The tools below, `meta_git_status` and `meta_git_branch` see what `meta -r` sees: the root and nested repos, and inside a set that set's members only. The exceptions: `meta_git_diff` and `meta_execution_order` see this level's repos only, and in a set `meta_analyze_impact` names only the set's members as dependents, so a dependent the set doesn't hold is not there: run it from the workspace root for the whole impact.

| Tool | Purpose | Without MCP |
|------|---------|-------------|
| `meta_workspace_state` | Counts: repos, dirty, clean, ahead, behind, unpushed (`unpushed_projects`: commits on any ref no remote has), and repos per branch, tag and build system | `meta -r git status` |
| `meta_query_repos` | Filter repos by state (`query`: `dirty:true`, `tag:<tag>`, `branch:main`) | `meta -r --json context` (no row for the root's git state: add `meta -r git status`) |
| `meta_analyze_impact` | Direct and transitive dependents of a repo (`project`: name, or nested path) | `meta -r project dependents <repo>` (direct only) |
| `meta_execution_order` | Build/deploy order of this level's repos, from their `depends_on` | none: read `depends_on` in `.meta.yaml` |

## Efficiency Tips

- **One command, all repos**: `meta git status` replaces N individual `cd && git status` calls
- **Targeted operations**: `meta --include <repo>,<repo> exec -- <command>` operates on only the named repos
- **Tag-based filtering**: `meta -r --tag <tag> exec -- cargo test` scopes to tagged repos
- **Dependency awareness**: `meta -r project dependents <repo>` (or the MCP tool `meta_analyze_impact`) shows who depends on a repo before you modify it — prevents cascading fix-up commits
- **Session start**: Always run `meta -A --json project list` first to get the workspace map
