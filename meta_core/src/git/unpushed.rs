//! What of a repository's work no remote has: its refs, the commits only
//! some of them reach, and what its remotes advertise now. Nothing here
//! fetches.

use anyhow::{anyhow, Context, Result};
use meta_plugin::display::{escape, escape_path};
use meta_plugin::process;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long a remote has to say what it has.
const ASK_SECONDS: u64 = 10;
/// How long ssh waits for a host to answer.
const CONNECT_SECONDS: u64 = 5;

/// A ref and the object it points at.
pub struct Ref {
    pub oid: String,
    pub name: String,
    /// Whether it can keep a commit another ref holds once that goes: not
    /// an alias of another ref, nor a ref of one worktree, gone with it
    pub covers: bool,
}

/// Every ref of the repository at `repo`, tracking refs included, but its
/// stash (a stash is work of its own, counted apart).
pub fn refs(repo: &Path) -> Result<Vec<Ref>> {
    let format = "--format=%(objectname) %(refname) %(symref)";
    let listed = super::run(repo, ["for-each-ref", format])?;
    let own = ["refs/worktree/", "refs/bisect/", "refs/rewritten/"];
    Ok(listed
        .lines()
        .filter_map(|line| {
            let (oid, rest) = line.split_once(' ')?;
            let (name, symref) = rest.split_once(' ').unwrap_or((rest, ""));
            Some(Ref {
                oid: oid.to_string(),
                name: name.to_string(),
                covers: symref.is_empty() && !own.iter().any(|o| name.starts_with(o)),
            })
        })
        .filter(|r| r.name != "refs/stash")
        .collect())
}

/// The commits (`--oneline`) reachable from `tips` and from none of
/// `covered`, objects the repository at `repo` has. Replace refs don't
/// apply: one could graft a commit onto history a remote has. Nor can a
/// shallow or grafted history tell: there only a tip that is one of
/// `covered` is, and an error says so of any other.
pub fn only_here(repo: &Path, tips: &[&str], covered: &[&str]) -> Result<Vec<String>> {
    let here = walk(repo, tips, covered, "--oneline")?;
    Ok(here.lines().map(str::to_string).collect())
}

/// What `rev-list <how>` prints of the walk [`only_here`] describes.
fn walk(repo: &Path, tips: &[&str], covered: &[&str], how: &str) -> Result<String> {
    let input: String = (tips.iter().map(|tip| format!("{tip}\n")))
        .chain(covered.iter().map(|oid| format!("^{oid}\n")))
        .collect();
    let args = ["--no-replace-objects", "rev-list", how, "--stdin"];
    let here = with_input(repo, &args, &input)?;
    if matches!(here.trim(), "" | "0") && !tips.is_empty() {
        let probe =
            "rev-parse --is-shallow-repository --path-format=absolute --git-path info/grafts";
        let probe = super::run(repo, probe.split(' '))?;
        let mut probe = probe.lines();
        if probe.next() == Some("true") || probe.next().is_some_and(|g| Path::new(g).exists()) {
            let tips = super::run(repo, [&["rev-parse"], tips].concat())?;
            anyhow::ensure!(
                tips.lines().all(|tip| covered.contains(&tip)),
                "its history is shallow or grafted: what only it holds can't be told"
            );
        }
    }
    Ok(here)
}

/// What the configured remotes of a repository advertise now.
pub struct Advertised {
    /// The objects they point at that this repository has
    pub oids: Vec<String>,
    /// Their branches and tags, as object and name
    pub refs: HashSet<(String, String)>,
    /// The remotes pointing at objects this repository lacks
    pub lacking: Vec<String>,
}

impl Advertised {
    /// That the remotes have commits this clone lacks, if they do, and to
    /// fetch, `then` what.
    pub fn hint(&self, then: &str) -> String {
        match self.lacking.is_empty() {
            true => String::new(),
            false => format!(
                " (remote {} has commits this clone lacks: git fetch, then {then})",
                escape(&self.lacking.join(", "))
            ),
        }
    }
}

/// The lock a meta holds on a repository while it checks and deletes a
/// branch: `meta.reflock` in its common git directory. The file is never
/// deleted; the OS lets go of the lock when its holder ends.
pub struct RepoLock {
    _file: std::fs::File,
}

impl RepoLock {
    /// How long a meta waits for another to let go.
    pub const WAIT: Duration = Duration::from_secs(30);

    /// The lock of the repository whose common git directory is `common`,
    /// waited for at most `wait`; an error when it can't be taken in time
    /// or at all (no lock support, a read-only repository).
    pub fn take(common: &Path, wait: Duration) -> anyhow::Result<Self> {
        let path = common.join("meta.reflock");
        let open = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path);
        let file = open.with_context(|| format!("Cannot open {}", escape_path(&path)))?;
        // A git hook that runs meta again while this is held (say
        // `reference-transaction` on the delete) waits `wait` and keeps its
        // branch: safe, so users' hooks stay on.
        let start = Instant::now();
        while let Err(e) = file.try_lock() {
            if let std::fs::TryLockError::Error(e) = e {
                return Err(e).with_context(|| format!("Cannot lock {}", escape_path(&path)));
            }
            std::thread::sleep(
                wait.saturating_sub(start.elapsed())
                    .min(Duration::from_millis(10)),
            );
            anyhow::ensure!(
                start.elapsed() < wait,
                "another meta is deleting branches in this repository"
            );
        }
        Ok(Self { _file: file })
    }
}

/// One run's answers from remotes, by URL, and the folders (prune
/// candidates) whose remotes cover nothing: deleting them deletes those.
#[derive(Default)]
pub struct Asked {
    outside: Vec<PathBuf>,
    said: Mutex<HashMap<String, Said>>,
}

/// What `git ls-remote` printed, or why it can't be told.
type Said = std::result::Result<String, String>;

impl Asked {
    pub fn new(outside: &[PathBuf]) -> Self {
        let outside = outside.iter().filter_map(|p| p.canonicalize().ok());
        Self {
            outside: outside.collect(),
            ..Self::default()
        }
    }
}

/// Ask each configured remote of the checkout (or bare repository) at
/// `repo` which branches and tags it has, each URL once per `asked`, with
/// no prompt and for at most [`ASK_SECONDS`]. A remote covers nothing when
/// the URL git uses for it is a repository that goes with `repo` or a
/// folder of `asked` (its git, common or object directory or an alternate
/// is inside one, or it is `repo`'s own) or is shallow or partial. One
/// that can't be asked, this host by any other URL among them, is an error
/// naming it; no remote is nothing advertised.
pub fn advertised(repo: &Path, asked: &Asked) -> Result<Advertised> {
    let mut outside = asked.outside.clone();
    outside.extend(repo.canonicalize().ok());
    let own = super::run(repo, ["rev-parse", "--git-common-dir"])?;
    let own = repo.join(own.trim()).canonicalize()?;
    let mut said = Vec::new();
    for name in super::run(repo, ["remote"])?.lines() {
        // the URL as git uses it, but the line end git adds
        let url = with_input(repo, &["ls-remote", "--get-url", "--", name], "")?;
        let url = url.strip_suffix('\n').unwrap_or(&url);
        let cant = |why: &str| anyhow!("remote {} can't be asked: {}", escape(name), escape(why));
        let key = match local_path(repo, url).map_err(cant)? {
            None => url.to_string(),
            Some(path) => match judged(&path, &own, &outside) {
                Ok(Some(key)) => key,
                Ok(None) => continue,
                Err(why) => return Err(cant(&format!("{why:#}"))),
            },
        };
        let lines = (asked.said.lock())
            .map_err(|_| anyhow!("remotes' answers are lost"))?
            .entry(key)
            .or_insert_with(|| ls_remote(repo, name))
            .clone();
        said.push((name.to_string(), lines.map_err(|why| cant(&why))?));
    }
    let refs: HashSet<(String, String)> = (said.iter())
        .flat_map(|(_, lines)| lines.lines().filter_map(|l| l.split_once('\t')))
        .map(|(oid, name)| (oid.to_string(), name.to_string()))
        .collect();
    let all: HashSet<&str> = refs.iter().map(|(oid, _)| oid.as_str()).collect();
    let input: String = all.iter().map(|oid| format!("{oid}\n")).collect();
    let checked = with_input(repo, &["cat-file", "--batch-check=%(objectname)"], &input)?;
    let missing: HashSet<&str> = checked
        .lines()
        .filter_map(|l| l.strip_suffix(" missing"))
        .collect();
    let lacks = |lines: &String| {
        (lines.lines()).any(|l| l.split('\t').next().is_some_and(|o| missing.contains(o)))
    };
    Ok(Advertised {
        oids: all
            .difference(&missing)
            .map(|oid| oid.to_string())
            .collect(),
        lacking: said
            .iter()
            .filter(|(_, lines)| lacks(lines))
            .map(|(name, _)| name.clone())
            .collect(),
        refs,
    })
}

/// What the tracking refs among `refs` of the configured remotes of the
/// repository at `repo` had at the last fetch, asking no remote: no tags.
pub fn fetched(repo: &Path, refs: &[Ref]) -> Result<Advertised> {
    let remotes = super::run(repo, ["remote"])?;
    let tracking = (refs.iter()).filter(|r| {
        (remotes.lines()).any(|name| r.name.starts_with(&format!("refs/remotes/{name}/")))
    });
    Ok(Advertised {
        oids: tracking.map(|r| r.oid.clone()).collect(),
        refs: HashSet::new(),
        lacking: Vec::new(),
    })
}

/// How many commits the refs and born `HEAD` of the repository at `repo`
/// reach that its configured remotes had on none of their branches at the
/// last fetch; asks no remote.
pub fn as_of_fetch(repo: &Path) -> Result<usize> {
    let refs = refs(repo)?;
    let covered = fetched(repo, &refs)?.oids;
    let born = super::lookup(repo, ["rev-parse", "--verify", "--quiet", "HEAD"])?;
    let mut tips: Vec<&str> = refs.iter().map(|r| r.oid.as_str()).collect();
    tips.extend(born.as_deref());
    let covered: Vec<&str> = covered.iter().map(String::as_str).collect();
    Ok(walk(repo, &tips, &covered, "--count")?.trim().parse()?)
}

/// Where git takes `url` (as `git ls-remote --get-url` gives it) from: the
/// folder, maybe without its `.git` suffix; None, another host; or why it
/// can't be told. A name this host has but not as `localhost`, its
/// `$HOSTNAME` or a loopback address isn't known for it.
fn local_path(repo: &Path, url: &str) -> std::result::Result<Option<PathBuf>, &'static str> {
    // git reads a file:// URL's path from its first slash, %-decoded
    if let Some(rest) = url.strip_prefix("file://") {
        let path = (rest.find('/')).and_then(|at| decoded(rest.get(at..)?));
        // on Windows, /C:/x is C:/x
        let drive = |p: &String| cfg!(windows) && p.get(2..3) == Some(":");
        let path = path.and_then(|p| p.get(usize::from(drive(&p))..).map(PathBuf::from));
        return path.map(Some).ok_or("its file:// URL names no path");
    }
    let host = match url.split_once("://") {
        Some((_, rest)) => rest.split('/').next(),
        // [v6]:path, or host:path, a colon before any slash (C:\ is a drive)
        None => (url.split_once("]:"))
            .filter(|(host, _)| host.contains('[') && !host.contains(['/', '\\']))
            .or_else(|| {
                url.split_once(':')
                    .filter(|(h, _)| h.len() > 1 && !h.contains(['/', '\\']))
            })
            .map(|(host, _)| host),
    };
    if let Some(host) = host {
        let host = host.rsplit('@').next().unwrap_or(host);
        let host = match host.strip_prefix('[') {
            Some(v6) => v6.split(']').next().unwrap_or(v6),
            None => host.split(':').next().unwrap_or(host),
        }
        .to_lowercase();
        let host = host.strip_suffix('.').unwrap_or(&host);
        let ip = host.parse::<std::net::IpAddr>().map(|ip| ip.to_canonical());
        let name = std::env::var("HOSTNAME")
            .ok()
            .filter(|n| !n.trim().is_empty());
        let name = name.or_else(|| std::fs::read_to_string("/etc/hostname").ok());
        let name = name.unwrap_or_default().trim().to_lowercase();
        let here = ip.is_ok_and(|ip| ip.is_loopback() || ip.is_unspecified())
            || host.starts_with("127.")
            || host == "localhost"
            || (!name.is_empty() && host == name.trim_end_matches('.'));
        return match here {
            true => Err("it is this host, which can't be told from the repo itself"),
            false => Ok(None),
        };
    }
    let home = || std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    match url.strip_prefix("~/") {
        Some(rest) => (home().map(|home| Some(Path::new(&home).join(rest))))
            .ok_or("there is no home folder to find it in"),
        None if url.starts_with('~') => Err("another user's ~ can't be told"),
        None => Ok(Some(repo.join(url))),
    }
}

/// `path` with its %XX escapes decoded, if they are and it is text.
fn decoded(path: &str) -> Option<String> {
    let (mut bytes, mut rest) = (Vec::new(), path.as_bytes());
    while let Some((&b, tail)) = rest.split_first() {
        let hex = (b == b'%').then(|| tail.get(..2)).flatten();
        let byte = hex.and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok());
        bytes.push(byte.unwrap_or(b));
        rest = tail.get(byte.map_or(0, |_| 2)..).unwrap_or_default();
    }
    String::from_utf8(bytes).ok()
}

/// The repository git opens at the folder `path` (or `path.git`), as the key
/// it is asked by, or None when it covers nothing: shallow or partial, `own`
/// (a common git directory), or one of its directories or object stores
/// (see [`stores`]) inside a folder of `outside`. An error when there is none.
fn judged(path: &Path, own: &Path, outside: &[PathBuf]) -> Result<Option<String>> {
    let mut suffixed = path.as_os_str().to_owned();
    suffixed.push(".git");
    let ask = "rev-parse --path-format=absolute --git-dir --git-common-dir --git-path objects \
               --is-shallow-repository";
    let mut said = [path, Path::new(&suffixed)]
        .into_iter()
        .filter(|dir| dir.is_dir());
    let (dir, said) = (said
        .find_map(|dir| Some((dir, super::run(dir, ask.split_whitespace()).ok()?))))
    .ok_or_else(|| anyhow!("{} is no repository", path.display()))?;
    let lines: Vec<&str> = said.lines().collect();
    let [git_dir, common, objects, shallow] = lines[..] else {
        anyhow::bail!("git can't tell what {} is", path.display());
    };
    let partial = "^extensions\\.partialclone$|^remote\\..*\\.promisor$";
    let partial = super::lookup(dir, ["config", "--get-regexp", partial])?.is_some();
    let dirs = [git_dir, common].map(PathBuf::from).into_iter();
    let goes = stores(Path::new(objects)).is_none_or(|stores| {
        (dirs.filter_map(|dir| dir.canonicalize().ok()).chain(stores))
            .any(|d| outside.iter().any(|o| d.starts_with(o)))
    });
    let common = Path::new(common).canonicalize()?;
    let covers = shallow != "true" && !partial && common != own && !goes;
    Ok(covers.then(|| common.display().to_string()))
}

/// The object directory `objects` and those it borrows from, as git follows
/// `info/alternates` (5 deep), canonical; None when one can't be told.
fn stores(objects: &Path) -> Option<Vec<PathBuf>> {
    let (mut found, mut next) = (Vec::new(), vec![objects.to_path_buf()]);
    for _ in 0..=5 {
        for dir in std::mem::take(&mut next) {
            let real = dir.canonicalize().ok()?;
            if found.contains(&real) {
                continue;
            }
            match std::fs::read_to_string(dir.join("info/alternates")) {
                // (a path git C-quotes is none as written)
                Ok(text) => next.extend(
                    (text.lines())
                        .filter(|l| !l.is_empty() && !l.starts_with('#'))
                        .map(|l| dir.join(l)),
                ),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return None,
            }
            found.push(real);
        }
    }
    next.is_empty().then_some(found)
}

/// What `git ls-remote --heads --tags` says of `remote` (every line a ref),
/// or why it can't be told: git's last line of error output, or that it
/// didn't answer in time or said what isn't a ref.
fn ls_remote(repo: &Path, remote: &str) -> Said {
    use std::io::Read;
    let mut command = super::git(repo);
    command
        .args(["ls-remote", "--heads", "--tags", "--", remote])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    no_prompts(&mut command, repo);
    let mut child =
        process::spawn_group(&mut command).map_err(|e| format!("git can't start ({e})"))?;
    // read while it runs: a long list would fill the pipe and stall git
    let read = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::Builder::new().spawn(move || {
            let mut text = String::new();
            pipe.map_or(Ok(0), |mut pipe| pipe.read_to_string(&mut text))
                .map(|_| text)
        })
    };
    let out = read(child.stdout().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let err = read(child.stderr().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let (Ok(out), Ok(err)) = (out, err) else {
        child.stop(true);
        let _ = child.wait();
        return Err("no thread can read its answer".to_string());
    };
    let Some(status) = wait_at_most(&mut child, ASK_SECONDS) else {
        return Err(format!("it didn't answer within {ASK_SECONDS} seconds"));
    };
    let (Ok(Ok(out)), Ok(Ok(err))) = (out.join(), err.join()) else {
        return Err("its answer can't be read".to_string());
    };
    match status.success() {
        true if only_refs(&out) => Ok(out),
        true => Err("it said what isn't a ref".to_string()),
        false => Err(err
            .lines()
            .rev()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("no stderr")
            .to_string()),
    }
}

/// Whether each line of `out` is an object and a branch or tag, as `git
/// ls-remote --heads --tags` prints them, or the peel of the tag before.
fn only_refs(out: &str) -> bool {
    let oid = |o: &str| matches!(o.len(), 40 | 64) && o.bytes().all(|b| b.is_ascii_hexdigit());
    let mut tag = None;
    out.lines().all(|l| {
        let Some((o, name)) = l.split_once('\t') else {
            return false;
        };
        let ok = |n: &str| {
            let bad = |b: u8| b.is_ascii_control() || b" \\~^:?*[".contains(&b);
            !(n.is_empty() || n.ends_with(['/', '.']) || n.ends_with(".lock") || n.bytes().any(bad))
                && !n.contains("..")
                && !n.contains("@{")
        };
        let under = |p: &str| name.strip_prefix(p).is_some_and(ok);
        oid(o)
            && match name.strip_suffix("^{}") {
                Some(peeled) => tag.take() == Some(peeled),
                None => {
                    tag = under("refs/tags/").then_some(name);
                    tag.is_some() || under("refs/heads/")
                }
            }
    })
}

/// What `git <args>` in `repo` prints with `input` on its stdin; an error
/// when git fails. Objects a partial clone lacks aren't fetched.
fn with_input(repo: &Path, args: &[&str], input: &str) -> Result<String> {
    let mut command = super::git(repo);
    command
        .args(args)
        .env("GIT_NO_LAZY_FETCH", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = process::spawn(&mut command)?.exchange(input.as_bytes())?;
    anyhow::ensure!(
        output.status.success(),
        "git {} failed in {}:{}",
        args.join(" "),
        meta_plugin::display::escape_path(repo),
        meta_plugin::display::program_output(&output.stderr)
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// How `child` exited, if it does within `secs` seconds; otherwise (or when
/// it can't be waited on) it is stopped and the answer is None.
pub fn wait_at_most(child: &mut process::Owned, secs: u64) -> Option<ExitStatus> {
    let limit = Instant::now() + Duration::from_secs(secs);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < limit => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                child.stop(true);
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// `command` never waits for a person: no password prompt, and ssh gives up
/// on a host that doesn't answer. The ssh command the user set still runs.
pub fn no_prompts<'a>(command: &'a mut Command, repo: &Path) -> &'a mut Command {
    command.env("GIT_TERMINAL_PROMPT", "0");
    let ssh = std::env::var("GIT_SSH_COMMAND")
        .ok()
        .filter(|ssh| !ssh.is_empty())
        .or_else(|| {
            super::lookup(repo, ["config", "--get", "core.sshCommand"])
                .ok()
                .flatten()
        });
    // `GIT_SSH` is a program git runs without a shell: no options to add,
    // and a `GIT_SSH_COMMAND` would replace it
    let program_set = std::env::var_os("GIT_SSH").is_some_and(|ssh| !ssh.is_empty());
    if ssh.is_some() || !program_set {
        let ssh = ssh.unwrap_or_else(|| "ssh".to_string());
        command.env(
            "GIT_SSH_COMMAND",
            format!("{ssh} -o BatchMode=yes -o ConnectTimeout={CONNECT_SECONDS}"),
        );
    }
    command
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_branches_tags_and_their_peels_are_an_advertisement() {
        let (a, b) = ("a".repeat(40), "b".repeat(64));
        let tag = format!("{a}\trefs/tags/v1\n{a}\trefs/tags/v1^{{}}\n");
        assert!(super::only_refs(&format!(
            "{a}\trefs/heads/main\n{b}\trefs/heads/x\n{tag}"
        )));
        assert!(super::only_refs(""));
        for bad in [
            format!("{a}\trefs/pull/17/head"),
            format!("{a}\trefs/heads/main\n{a}\t"),
            format!("{a}\trefs/heads/main^{{}}"),
            format!("{}\trefs/heads/main", "a".repeat(41)),
            format!("{a} refs/heads/main"),
            format!("{a}\trefs/heads/main\textra"),
            format!("{a}\trefs/tags/v..1\n{a}\trefs/tags/v..1^{{}}"),
            format!("{a}\trefs/heads/x.lock"),
        ] {
            assert!(!super::only_refs(&bad), "{bad}");
        }
    }

    #[test]
    fn a_url_on_this_host_is_no_remote() {
        let local = |url| super::local_path(std::path::Path::new("/r"), url);
        for url in [
            "git@[::1]:/x",
            "[::1]:/x",
            "ssh://git@localhost./x",
            "ssh://[0:0:0:0:0:0:0:1]/x",
            "git://[::ffff:127.0.0.1]:9/x",
            "http://localhost:3000/o/r.git",
            "127.0.0.1:/x",
            "https://0.0.0.0/x",
        ] {
            assert!(local(url).is_err(), "{url}");
        }
        for url in ["git@[::2]:org/repo", "github.com:org/r"] {
            assert!(matches!(local(url), Ok(None)), "{url}");
        }
        let home = local("~/x");
        assert!(matches!(&home, Ok(Some(p)) if p.is_absolute() && p.ends_with("x")));
    }
}
