//! A host-agnostic, **content-addressed** Git source cache built for concurrent, long-lived sessions.
//!
//! Both archetect and prova fetch Git repos (archetypes, catalogs, plugins) and render/read from
//! them — sometimes interactively, for as long as a user takes to answer prompts. The unit of
//! isolation is the resolved **commit**, not the ref (a ref moves; a commit never does):
//!
//! ```text
//! <cache_root>/
//!   sources/<repo-hash>/       bare mirror per repo URL — objects + refs, the fetch target.
//!   trees/<repo-hash>/<oid>/    immutable working tree at ONE commit, materialized from the mirror.
//!     <oid>.lease              sessions hold a SHARED flock for their lifetime; the reaper needs EXCLUSIVE.
//!     <oid>.used               last-use stamp (mtime) for retention.
//! ```
//!
//! [`resolve`] does it all under a short per-repo **write lock**: ensure the mirror, run the freshness
//! gate (TTL + `ls-remote`, silent when unchanged), resolve `ref → oid`, materialize the immutable
//! tree if absent, and take a shared **lease**. The caller renders from `tree_dir` holding the
//! returned [`Lease`] — **no lock spans the render**, because the tree can never change under it.
//! A branch that moves mid-session just resolves to a new oid → a new tree; in-flight sessions keep
//! theirs. [`prune`] quietly reaps trees unused past a retention window (skipping any still leased).
//!
//! Freshness metadata lives in the mirror's git config, keyed per-ref by a farmhash slug (refs
//! contain `/` and `.`, unsafe in git-config keys).

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use camino::{Utf8Path, Utf8PathBuf};
use fs4::fs_std::FileExt;
use git2::Repository;
use log::{debug, trace};

mod error;
mod git;

pub use error::GitCacheError;
pub use git::ls_remote;

/// The git-config section holding per-ref freshness metadata inside a mirror.
const META_SECTION: &str = "gitcache";
/// Slug input for a source with no explicit ref (the default-branch entry). A NUL byte can't appear
/// in a real ref, so this never collides with one.
const DEFAULT_REF_SENTINEL: &str = "\0default";

/// How a [`resolve`] should treat the cache. The caller derives these from its flags/config.
#[derive(Debug, Clone)]
pub struct FetchOptions {
    /// When this resolve may go to the network for freshness. [`PullPolicy::Always`] overrides
    /// `offline` (matching the old `force: bool` precedence).
    pub pull: PullPolicy,
    /// Never touch the network; error if the requested ref isn't already cached.
    pub offline: bool,
    /// TTL width for the freshness gate — how often a moving ref re-checks the remote.
    pub interval: Duration,
    /// Whether the requested ref can move upstream — governs whether the hash gate probes at all.
    pub pin: RefPin,
    /// An embedder's non-network source of commits, asked BEFORE any clone or fetch for a commit
    /// the mirror doesn't hold: a bare commit id, or the commit `ls-remote` names for a branch or
    /// tag. `None` is today's behaviour. See [`MirrorSource`].
    pub source: Option<Arc<dyn MirrorSource>>,
}

/// A source other than the network that can put a pinned commit into the bare mirror — for
/// example by fetching a git bundle into it. Open: the embedding program decides where the bytes
/// come from; git is the trust anchor.
///
/// [`resolve`] asks it, before any network clone or fetch and under the per-repo write lock, for a
/// commit the mirror does not already hold, in two cases:
///
/// - the requested ref is a full commit id ([`RefPin::Immutable`], or [`RefPin::Infer`] with a
///   40-hex ref that isn't a local branch or tag);
/// - the requested ref is a named branch or tag the resolve would fetch for (absent mirror, ref not
///   held, or the hash gate saw it move), not offline and not [`PullPolicy::Always`]. `ls-remote`
///   names the commit — for an annotated tag, the peeled `^{}` commit the tree is checked out from,
///   never the tag object — and the source is asked for exactly that oid. The remote stays the only
///   authority for what a branch or tag names: the crate records the name's oid from `ls-remote`
///   (in its own freshness metadata), never from anything the source supplied, and the default
///   branch (no ref) is never asked.
///
/// The source never touches the mirror. It is handed a fresh, EMPTY bare repository the crate made
/// for this one call (beside the mirror, removed afterwards) and may put anything there — any
/// objects, any refs. The crate never trusts the source's word: it looks the commit up BY ITS OID
/// in that scratch repo (and walks its tree, so nothing it needs is missing). Git hashed every
/// object as it indexed it, so a commit found under that oid IS that content — no digest is
/// needed. Only then does the crate copy exactly that commit into the mirror, under its own
/// reserved ref `refs/archetect/pinned/<oid>`, so no branch or tag in the mirror can move. If
/// `fill` errs, or the commit isn't there, the resolve takes today's network path unchanged.
/// A branch or tag served this way has no ref of its own in the mirror until a later git fetch
/// brings the remote's; until then the crate answers it from the oid `ls-remote` gave.
pub trait MirrorSource: Send + Sync + std::fmt::Debug {
    /// Make the empty bare repo at `scratch_dir` hold commit `oid` of `url`, with everything its
    /// tree reaches. Refs are the source's choice; the crate reads only the commit, by oid.
    fn fill(&self, url: &str, oid: &str, scratch_dir: &Utf8Path) -> Result<(), String>;
}

/// When a [`resolve`] checks the remote. The two ends exist for the two fundamental consumption
/// modes: a **lazy** process (the CLI) pays for freshness on the path that needs the source, while
/// an **eagerly refreshed** process (a server) keeps its request paths free of network pauses by
/// resolving [`IfMissing`](PullPolicy::IfMissing) and delegating freshness to a background task
/// that resolves [`Gated`](PullPolicy::Gated) on a short interval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PullPolicy {
    /// Skip the freshness gate and always fetch (archetect's `-U`, prova's `--update`).
    Always,
    /// The lazy default: TTL + hash gate on this resolve. A cold path may pause for one
    /// `ls-remote` (and a fetch when the remote moved).
    #[default]
    Gated,
    /// Serve the cache as-is: fetch only when the mirror or the requested ref is absent, and
    /// never probe for movement. The hot path of an eagerly-refreshed process — freshness is
    /// its background refresher's job, not this resolve's.
    IfMissing,
}

/// Whether a ref is expected to move upstream. Only a bare commit id is content-addressed and
/// truly immutable — it is never probed or re-fetched once cached. Everything symbolic (branches
/// AND tags) gets the hash gate: git allows any ref to move, and the ecosystem's floating-major
/// convention (`v1` tracking the latest v1.x.y) depends on tags moving. The gate keeps that cheap:
/// within the TTL, zero network; past it, one ls-remote, pulling only when the oid differs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefPin {
    /// A symbolic ref — branch, tag, or the default branch: gets the ls-remote hash gate.
    Mutable,
    /// A bare commit rev: content-addressed, never probed, never re-fetched once cached. Callers
    /// should assert this only for refs that cannot move (a rev), not for tags.
    Immutable,
    /// The caller can't tell (e.g. archetect's `url#ref`): infer from local resolution — a bare
    /// commit ⇒ immutable; a tag, a branch, or the default branch ⇒ mutable.
    Infer,
}

/// A resolved, immutable source tree ready to render/read from. Hold [`lease`](Self::lease) for as
/// long as you read `tree_dir`; dropping it lets the reaper eventually reclaim the tree.
#[derive(Debug)]
pub struct ResolvedSource {
    /// The immutable working tree at `oid`. Render/require from here — it never changes.
    pub tree_dir: Utf8PathBuf,
    /// The commit OID (hex) the source resolved to.
    pub oid: String,
    /// The concrete ref used (e.g. the resolved default branch when no ref was requested).
    pub resolved_ref: String,
    /// What happened, so the caller can message appropriately.
    pub freshness: Freshness,
    /// A shared lease on the tree — keeps the reaper from reclaiming it mid-read. Drop when done.
    pub lease: Lease,
}

/// A shared lease on a materialized tree. Held for as long as a session reads the tree; released on
/// drop. It only ever excludes the reaper (the tree is immutable), so holding it for an hour blocks
/// no other session. Backed by two layers — a shared `flock` (cross-process) and a process-global
/// refcount (in-process, since `flock` self-conflict across fds is unreliable on some platforms).
#[derive(Debug)]
pub struct Lease {
    _file: File,
    tree_dir: Utf8PathBuf,
}

impl Drop for Lease {
    fn drop(&mut self) {
        lease_decr(&self.tree_dir);
        // The shared flock releases when `_file` closes on drop.
    }
}

/// Process-global count of live leases per tree dir, so the reaper (same process) sees in-flight
/// sessions even where `flock` wouldn't self-conflict.
fn active_leases() -> &'static Mutex<HashMap<Utf8PathBuf, usize>> {
    static ACTIVE: OnceLock<Mutex<HashMap<Utf8PathBuf, usize>>> = OnceLock::new();
    ACTIVE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lease_incr(tree_dir: &Utf8Path) {
    let mut map = active_leases().lock().unwrap_or_else(|p| p.into_inner());
    *map.entry(tree_dir.to_path_buf()).or_insert(0) += 1;
}

fn lease_decr(tree_dir: &Utf8Path) {
    let mut map = active_leases().lock().unwrap_or_else(|p| p.into_inner());
    if let Some(count) = map.get_mut(tree_dir) {
        *count -= 1;
        if *count == 0 {
            map.remove(tree_dir);
        }
    }
}

fn lease_active(tree_dir: &Utf8Path) -> bool {
    let map = active_leases().lock().unwrap_or_else(|p| p.into_inner());
    map.get(tree_dir).copied().unwrap_or(0) > 0
}

/// What a [`resolve`] did — the caller's cue for whether (and what) to print.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freshness {
    /// The mirror was absent; a fresh clone happened.
    Cloned,
    /// A fetch happened (hash gate differed, or force / missing-ref). Announce it.
    Updated,
    /// No fetch — the cache was used as-is. `probed` is true when the hash gate ran a network probe
    /// that matched (TTL had expired but the remote hadn't moved); false when the TTL was still
    /// fresh (or offline), so no network happened. Either way the caller should stay silent.
    UpToDate { probed: bool },
}

/// What a [`prune`] swept.
#[derive(Debug, Default, Clone, Copy)]
pub struct PruneStats {
    /// Trees removed (past retention, not leased).
    pub removed: usize,
    /// Trees kept (still within retention).
    pub kept: usize,
    /// Trees eligible by age but skipped because a session still holds them.
    pub in_use: usize,
}

/// Resolve `url`/`gitref` to an immutable tree under `cache_root`: ensure the bare mirror, run the
/// freshness gate, materialize the commit's tree if absent, and take a session lease. See the module
/// docs. The write lock is held only for this (short) call, never across the caller's render.
pub fn resolve(
    url: &str,
    gitref: Option<&str>,
    cache_root: &Utf8Path,
    opts: &FetchOptions,
) -> Result<ResolvedSource, GitCacheError> {
    let hash = repo_hash(url);
    let sources_dir = cache_root.join("sources").join(&hash);
    let trees_root = cache_root.join("trees").join(&hash);

    // The stale lane (YP6M-3788): an IfMissing resolve — the eager hot path — must never queue
    // behind a fetch in flight. A refresher fetch holds the write lock for its network duration,
    // and a STALLED one holds it for the full IO deadline; before this lane existed it held it
    // forever, and one wedged fetch froze every request behind the lock until the pod was
    // restarted (archetect-server, dev + prd, 2026-09-15). When the lock is busy and the cache
    // can already answer — the ref resolves locally and its tree is materialized — serve that,
    // exactly the staleness IfMissing already accepts. Only a genuine cold miss blocks.
    if opts.pull == PullPolicy::IfMissing {
        match try_with_write_lock(&sources_dir, || {
            resolve_locked(url, gitref, &sources_dir, &trees_root, opts)
        }) {
            Some(result) => return result,
            None => {
                if let Some(hit) = resolve_stale(&sources_dir, &trees_root, gitref) {
                    return Ok(hit);
                }
                // Cold miss with the lock busy: correctness needs the fetch — wait like anyone.
            }
        }
    }

    with_write_lock(&sources_dir, || {
        resolve_locked(url, gitref, &sources_dir, &trees_root, opts)
    })
}

/// Answer an [`PullPolicy::IfMissing`] resolve WITHOUT the write lock: local ref resolution against
/// the mirror plus an already-materialized tree. Read-only against the mirror (per-ref updates are
/// atomic on git's side; any read error simply declines the lane), and the tree it leases is
/// immutable by construction. `None` when the cache cannot answer — absent mirror, unknown ref,
/// unmaterialized tree — and the caller falls back to the blocking path.
fn resolve_stale(
    sources_dir: &Utf8Path,
    trees_root: &Utf8Path,
    gitref: Option<&str>,
) -> Option<ResolvedSource> {
    let repo = Repository::open_bare(sources_dir.as_std_path()).ok()?;
    let tracked = gitref.and_then(|g| Some((tracked_oid(&repo, sources_dir, &slug_for(gitref))?, g.to_string())));
    let (oid, resolved_ref) = match tracked {
        Some(known) => known,
        None => {
            if let Some(g) = gitref {
                if !ref_exists_local(&repo, g) {
                    return None;
                }
            }
            resolve_oid(&repo, gitref).ok()?
        }
    };
    let tree_dir = trees_root.join(&oid);
    if !tree_dir.exists() {
        return None;
    }
    touch_used(trees_root, &oid, now_ms()).ok()?;
    let lease = acquire_shared_lease(trees_root, &oid).ok()?;
    trace!("stale-lane {sources_dir} {resolved_ref} @ {oid} (write lock busy)");
    Some(ResolvedSource {
        tree_dir,
        oid,
        resolved_ref,
        freshness: Freshness::UpToDate { probed: false },
        lease,
    })
}

fn resolve_locked(
    url: &str,
    gitref: Option<&str>,
    sources_dir: &Utf8Path,
    trees_root: &Utf8Path,
    opts: &FetchOptions,
) -> Result<ResolvedSource, GitCacheError> {
    let now = now_ms();
    let slug = slug_for(gitref);

    // ── Ensure the mirror + decide freshness ────────────────────────────────────────────────
    // A mirror dir that isn't a repository is what a clone killed before git wrote its metadata
    // leaves behind. Opening it would fail on every resolve from then on; remove it and treat the
    // mirror as absent, so it is cloned again (or reported as not cached when offline).
    if sources_dir.exists() && Repository::open_bare(sources_dir.as_std_path()).is_err() {
        debug!("git-cache {sources_dir} is not a repository; removing it to clone again");
        std::fs::remove_dir_all(sources_dir.as_std_path())?;
    }
    // ── A pinned commit the mirror lacks: ask the embedder's source before any network ──────────
    let filled = match (opts.source.as_deref(), pinned_commit(opts.pin, sources_dir, gitref)) {
        (Some(source), Some(oid)) if !mirror_holds_commit(sources_dir, oid) => {
            fill_from_source(source, url, oid, sources_dir)?
        }
        _ => false,
    };

    // ── A branch or tag: ls-remote names its commit, which the source may serve ────────────────
    // `symbolic` is the named ref the source may be asked about; `tracked` is the oid a previous
    // resolve recorded for it from ls-remote, when the source served it and the mirror holds it
    // under the reserved ref (the mirror has no branch or tag of its own for it yet).
    let symbolic = match opts.source.as_deref() {
        Some(source) if !filled && !opts.offline && opts.pull != PullPolicy::Always => gitref
            .filter(|g| !is_reserved_ref(g) && pinned_commit(opts.pin, sources_dir, Some(g)).is_none())
            .map(|g| (source, g)),
        _ => None,
    };
    let tracked = match (gitref, Repository::open_bare(sources_dir.as_std_path())) {
        (Some(_), Ok(repo)) => tracked_oid(&repo, sources_dir, &slug),
        _ => None,
    };
    // The oid ls-remote named, when the source served it on this resolve.
    let mut served: Option<String> = None;
    let mut git_fetched = false;

    let freshness;
    let mut did_fetch = false;
    if filled {
        // The source fetched objects into the mirror: an update, not a clone of the remote (the
        // mirror holds only what the source put there). The ref is a bare commit, so nothing is
        // left for the network to make fresh.
        did_fetch = true;
        freshness = Freshness::Updated;
    } else if !sources_dir.exists() {
        if opts.offline {
            return Err(GitCacheError::OfflineAndNotCached(url.to_string()));
        }
        if let Some((source, g)) = symbolic {
            served = fill_symbolic(source, url, g, git::ls_remote(url, g), sources_dir)?;
        }
        did_fetch = true;
        if served.is_some() {
            freshness = Freshness::Updated;
        } else {
            git::clone_mirror(url, sources_dir)?;
            git_fetched = true;
            freshness = Freshness::Cloned;
        }
    } else {
        let repo = Repository::open_bare(sources_dir.as_std_path())?;
        let mut probed_match = false;
        // The hash gate's ls-remote answer, when it ran, so the source path doesn't ask twice.
        let mut probed: Option<Result<Option<String>, GitCacheError>> = None;
        let do_fetch = if opts.pull == PullPolicy::Always {
            true
        } else if opts.offline {
            false
        } else if !repo_has_any_ref(&repo) || gitref.is_some_and(|g| tracked.is_none() && !ref_exists_local(&repo, g)) {
            // The mirror was cloned empty (the remote likely has content now), or the requested
            // ref isn't in it: fetch to obtain it.
            true
        } else if opts.pull == PullPolicy::IfMissing {
            false // present is enough: no TTL, no probe — freshness belongs to a refresher
        } else {
            let cfg = meta_config(sources_dir)?;
            let meta = read_meta(&cfg, &slug);
            match meta.checked_at_ms {
                None => true,
                Some(ts) if now.saturating_sub(ts) <= interval_ms(opts) => false, // TTL fresh: no network
                Some(_) => {
                    if is_immutable(opts.pin, &repo, gitref) {
                        // A bare rev cannot move — don't probe; just reset the TTL and stay silent.
                        let mut cfg = meta_config(sources_dir)?;
                        refresh_checked_at(&mut cfg, &slug, now)?;
                        false
                    } else {
                        // Hash gate: the one place we probe the remote.
                        let remote_oid = git::ls_remote(url, gitref.unwrap_or("HEAD"))?;
                        match (remote_oid.as_deref(), meta.oid.as_deref()) {
                            (Some(remote), Some(stored)) if remote == stored => {
                                let mut cfg = meta_config(sources_dir)?;
                                refresh_checked_at(&mut cfg, &slug, now)?;
                                probed_match = true;
                                false
                            }
                            _ => {
                                probed = Some(Ok(remote_oid));
                                true // differ / no baseline / dropped ref → fetch
                            }
                        }
                    }
                }
            }
        };

        if do_fetch {
            if let Some((source, g)) = symbolic {
                let remote = probed.unwrap_or_else(|| git::ls_remote(url, g));
                served = fill_symbolic(source, url, g, remote, sources_dir)?;
            }
            if served.is_none() {
                git::fetch_repo(sources_dir)?;
                git_fetched = true;
            }
            did_fetch = true;
        }
        freshness = if do_fetch {
            Freshness::Updated
        } else {
            Freshness::UpToDate { probed: probed_match }
        };
    }

    // ── Resolve the target commit from the (possibly freshly fetched) mirror ─────────────────
    // A branch or tag the source served answers with the oid ls-remote named — now, or recorded
    // by an earlier resolve while no git fetch has brought the remote's refs since. Never from a
    // ref in the mirror the source could have written.
    let from_ls_remote = served.or(if git_fetched { None } else { tracked });
    let via_ls_remote = gitref.is_some() && from_ls_remote.is_some();
    let (oid, resolved_ref) = match (from_ls_remote, gitref) {
        (Some(oid), Some(g)) => (oid, g.to_string()),
        _ => {
            let repo = Repository::open_bare(sources_dir.as_std_path())?;
            if let Some(g) = gitref {
                if !ref_exists_local(&repo, g) {
                    return Err(if opts.offline {
                        GitCacheError::RefNotCachedOffline(g.to_string())
                    } else {
                        GitCacheError::Remote(format!("ref `{g}` not found on remote {url}"))
                    });
                }
            }
            resolve_oid(&repo, gitref)?
        }
    };

    // ── Record freshness metadata ───────────────────────────────────────────────────────────
    {
        let mut cfg = meta_config(sources_dir)?;
        if did_fetch {
            write_meta(&mut cfg, &slug, &resolved_ref, &oid, now)?;
        } else {
            ensure_baseline(&mut cfg, &slug, &resolved_ref, &oid)?;
        }
        set_tracked(&mut cfg, &slug, via_ls_remote)?;
    }

    // ── Materialize the immutable tree (once) + lease it for the session ─────────────────────
    let tree_dir = trees_root.join(&oid);
    if !tree_dir.exists() {
        materialize_atomic(sources_dir, &oid, trees_root, &tree_dir)?;
    }
    touch_used(trees_root, &oid, now)?;
    let lease = acquire_shared_lease(trees_root, &oid)?;

    trace!("resolved {url} {resolved_ref} @ {oid} -> {tree_dir}");
    Ok(ResolvedSource {
        tree_dir,
        oid,
        resolved_ref,
        freshness,
        lease,
    })
}

/// Drop the freshness metadata for one ref of `url` so the next [`resolve`] re-probes/re-fetches it.
/// `gitref = None` targets the default-branch entry. No-op if the mirror doesn't exist.
pub fn invalidate(cache_root: &Utf8Path, url: &str, gitref: Option<&str>) -> Result<(), GitCacheError> {
    let sources_dir = cache_root.join("sources").join(repo_hash(url));
    if !sources_dir.exists() {
        return Ok(());
    }
    with_write_lock(&sources_dir, || {
        let mut cfg = meta_config(&sources_dir)?;
        remove_slug(&mut cfg, &slug_for(gitref));
        Ok(())
    })
}

/// Drop *all* freshness metadata for `url` (backs `cache invalidate`). No-op if the mirror is absent.
pub fn invalidate_all(cache_root: &Utf8Path, url: &str) -> Result<(), GitCacheError> {
    let sources_dir = cache_root.join("sources").join(repo_hash(url));
    if !sources_dir.exists() {
        return Ok(());
    }
    with_write_lock(&sources_dir, || {
        let mut cfg = meta_config(&sources_dir)?;
        let mut names = Vec::new();
        {
            let entries = cfg.entries(Some(&format!("^{META_SECTION}\\.")))?;
            entries.for_each(|entry| {
                if let Some(name) = entry.name() {
                    names.push(name.to_string());
                }
            })?;
        }
        for name in names {
            let _ = cfg.remove(&name);
        }
        Ok(())
    })
}

/// Quietly reap materialized trees under `cache_root` unused longer than `retention` — but only ones
/// no session still holds (a non-blocking exclusive `flock` on `<oid>.lease` proves it). Crash-leftover
/// `.tmp-*` dirs are always removed. Runs per-repo under the write lock so it never races a resolve.
pub fn prune(cache_root: &Utf8Path, retention: Duration) -> Result<PruneStats, GitCacheError> {
    let mut stats = PruneStats::default();
    let trees = cache_root.join("trees");
    if !trees.exists() {
        return Ok(stats);
    }
    let now = SystemTime::now();
    for entry in std::fs::read_dir(trees.as_std_path())? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let repo_trees = Utf8PathBuf::from_path_buf(entry.path())
            .map_err(|p| GitCacheError::Remote(format!("non-UTF-8 cache path: {}", p.display())))?;
        let hash = repo_trees.file_name().unwrap_or_default().to_string();
        let sources_dir = cache_root.join("sources").join(&hash);
        with_write_lock(&sources_dir, || {
            prune_repo_trees(&repo_trees, retention, now, &mut stats)
        })?;
    }
    Ok(stats)
}

fn prune_repo_trees(
    repo_trees: &Utf8Path,
    retention: Duration,
    now: SystemTime,
    stats: &mut PruneStats,
) -> Result<(), GitCacheError> {
    for entry in std::fs::read_dir(repo_trees.as_std_path())? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        let path = repo_trees.join(&name);
        // Crash-leftover partial materializations — always safe to remove.
        if name.starts_with(".tmp-") {
            let _ = std::fs::remove_dir_all(path.as_std_path());
            continue;
        }
        // Only <oid>/ dirs are trees; the sidecar <oid>.lease / <oid>.used files ride with them.
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let oid = name;
        let used = repo_trees.join(format!("{oid}.used"));
        let mtime = std::fs::metadata(used.as_std_path())
            .and_then(|m| m.modified())
            .or_else(|_| std::fs::metadata(path.as_std_path()).and_then(|m| m.modified()))
            .unwrap_or(now);
        if now.duration_since(mtime).unwrap_or_default() <= retention {
            stats.kept += 1;
            continue;
        }
        // Eligible by age — but only reap if no session holds the lease. Check the in-process
        // registry first (catches same-process sessions regardless of flock self-conflict quirks),
        // then the cross-process advisory lock.
        if lease_active(&path) {
            stats.in_use += 1;
            continue;
        }
        let lease_path = repo_trees.join(format!("{oid}.lease"));
        let lease = open_lock_file(lease_path.as_std_path());
        match lease {
            Ok(file) if FileExt::try_lock_exclusive(&file).is_ok() => {
                let _ = std::fs::remove_dir_all(path.as_std_path());
                let _ = std::fs::remove_file(used.as_std_path());
                let _ = FileExt::unlock(&file);
                drop(file);
                let _ = std::fs::remove_file(lease_path.as_std_path());
                stats.removed += 1;
            }
            _ => stats.in_use += 1,
        }
    }
    Ok(())
}

// ── materialization ─────────────────────────────────────────────────────────────────────────────

/// Materialize `oid`'s tree into `trees_root/<oid>/` via a temp dir + atomic rename, so a crash never
/// leaves a half-written dir that looks complete. Called under the write lock, so no concurrent
/// materialize of the same oid.
fn materialize_atomic(
    mirror_dir: &Utf8Path,
    oid: &str,
    trees_root: &Utf8Path,
    tree_dir: &Utf8Path,
) -> Result<(), GitCacheError> {
    std::fs::create_dir_all(trees_root.as_std_path())?;
    let tmp = trees_root.join(format!(".tmp-{oid}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(tmp.as_std_path());
    git::materialize(mirror_dir, oid, &tmp)?;

    // Windows can transiently fail the rename with ERROR_ACCESS_DENIED (os error 5): right after the
    // checkout writes the tree, an antivirus scanner (or a lingering libgit2 handle) briefly holds a
    // handle to a just-written file, and MoveFile refuses while it is open. The lock clears in
    // milliseconds, so retry with a short backoff before giving up — the same remedy cargo and rustup
    // use for this exact race. POSIX renames succeed on the first attempt, so this is a no-op there.
    let max_attempts = 10;
    let mut delay = Duration::from_millis(10);
    for attempt in 1..=max_attempts {
        match std::fs::rename(tmp.as_std_path(), tree_dir.as_std_path()) {
            Ok(()) => return Ok(()),
            // Another process materialized the same oid first — the tree is present, adopt it.
            Err(_) if tree_dir.exists() => {
                let _ = std::fs::remove_dir_all(tmp.as_std_path());
                return Ok(());
            }
            Err(e) if attempt == max_attempts => {
                let _ = std::fs::remove_dir_all(tmp.as_std_path());
                return Err(e.into());
            }
            Err(_) => {
                std::thread::sleep(delay);
                delay = (delay * 2).min(Duration::from_millis(500));
            }
        }
    }
    unreachable!("the loop returns on the final attempt")
}

fn touch_used(trees_root: &Utf8Path, oid: &str, now_ms: i64) -> Result<(), GitCacheError> {
    std::fs::create_dir_all(trees_root.as_std_path())?;
    std::fs::write(trees_root.join(format!("{oid}.used")).as_std_path(), now_ms.to_string())?;
    Ok(())
}

fn acquire_shared_lease(trees_root: &Utf8Path, oid: &str) -> Result<Lease, GitCacheError> {
    let tree_dir = trees_root.join(oid);
    lease_incr(&tree_dir);
    let path = trees_root.join(format!("{oid}.lease"));
    let file = open_lock_file(path.as_std_path())?;
    if let Err(err) = FileExt::lock_shared(&file) {
        lease_decr(&tree_dir); // don't leak the refcount if the flock fails
        return Err(err.into());
    }
    Ok(Lease { _file: file, tree_dir })
}

// ── metadata (git config in the bare mirror) ────────────────────────────────────────────────────

struct Meta {
    oid: Option<String>,
    checked_at_ms: Option<i64>,
}

/// Open the mirror's own config (`<mirror>/config`) for reading/writing our keys.
fn meta_config(mirror_dir: &Utf8Path) -> Result<git2::Config, GitCacheError> {
    Ok(git2::Config::open(mirror_dir.join("config").as_std_path())?)
}

/// A farmhash hex slug of the ref — a git-config-safe key.
fn slug_for(gitref: Option<&str>) -> String {
    let key = gitref.unwrap_or(DEFAULT_REF_SENTINEL);
    format!("{:016x}", farmhash::fingerprint64(key.as_bytes()))
}

/// A farmhash hex key of the repo URL (lightly normalized) — the `sources/`/`trees/` bucket. Both
/// tools produce the same key for the same URL, so they can share a cache. Public so a
/// [`MirrorSource`] can key its own store the same way (two repos never share a path).
pub fn repo_hash(url: &str) -> String {
    let norm = url.trim_end_matches('/');
    let norm = norm.strip_suffix(".git").unwrap_or(norm);
    format!("{:016x}", farmhash::fingerprint64(norm.as_bytes()))
}

fn key(slug: &str, name: &str) -> String {
    format!("{META_SECTION}.{slug}.{name}")
}

fn read_meta(cfg: &git2::Config, slug: &str) -> Meta {
    Meta {
        oid: cfg.get_string(&key(slug, "oid")).ok(),
        checked_at_ms: cfg.get_i64(&key(slug, "checkedatms")).ok(),
    }
}

fn write_meta(
    cfg: &mut git2::Config,
    slug: &str,
    resolved_ref: &str,
    oid: &str,
    now_ms: i64,
) -> Result<(), GitCacheError> {
    cfg.set_str(&key(slug, "ref"), resolved_ref)?;
    cfg.set_str(&key(slug, "oid"), oid)?;
    cfg.set_i64(&key(slug, "checkedatms"), now_ms)?;
    Ok(())
}

fn refresh_checked_at(cfg: &mut git2::Config, slug: &str, now_ms: i64) -> Result<(), GitCacheError> {
    cfg.set_i64(&key(slug, "checkedatms"), now_ms)?;
    Ok(())
}

/// Write an OID baseline only if none is recorded yet — heals a cache that has a timestamp but no
/// baseline without clobbering a real one or advancing the timestamp.
fn ensure_baseline(cfg: &mut git2::Config, slug: &str, resolved_ref: &str, oid: &str) -> Result<(), GitCacheError> {
    if cfg.get_string(&key(slug, "oid")).is_err() {
        cfg.set_str(&key(slug, "ref"), resolved_ref)?;
        cfg.set_str(&key(slug, "oid"), oid)?;
    }
    Ok(())
}

fn remove_slug(cfg: &mut git2::Config, slug: &str) {
    for name in ["ref", "oid", "checkedatms", "tracked"] {
        let _ = cfg.remove(&key(slug, name));
    }
}

// ── the embedder's mirror source ────────────────────────────────────────────────────────────────

/// The commit id to ask a [`MirrorSource`] for, when `gitref` names a bare commit: a full 40-hex
/// id under [`RefPin::Immutable`] or [`RefPin::Infer`] — never a branch, a tag, or the default
/// branch. Under `Infer`, a 40-hex name the mirror already holds as a branch or tag is symbolic.
fn pinned_commit<'a>(pin: RefPin, sources_dir: &Utf8Path, gitref: Option<&'a str>) -> Option<&'a str> {
    let g = gitref?;
    if g.len() != 40 || !g.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    match pin {
        RefPin::Mutable => None,
        RefPin::Immutable => Some(g),
        RefPin::Infer => match Repository::open_bare(sources_dir.as_std_path()) {
            Ok(repo) if is_branch(&repo, g) || is_tag(&repo, g) => None,
            _ => Some(g),
        },
    }
}

/// Does the mirror hold commit `oid` and every object its tree reaches? Looked up by value: git
/// verifies an object's hash against its id as it reads it, so a hit IS that content.
fn mirror_holds_commit(sources_dir: &Utf8Path, oid: &str) -> bool {
    let Ok(repo) = Repository::open_bare(sources_dir.as_std_path()) else {
        return false;
    };
    let Ok(oid) = git2::Oid::from_str(oid) else {
        return false;
    };
    let Ok(tree) = repo.find_commit(oid).and_then(|c| c.tree()) else {
        return false;
    };
    let Ok(odb) = repo.odb() else {
        return false;
    };
    let mut complete = true;
    let walked = tree.walk(git2::TreeWalkMode::PreOrder, |_, entry| match entry.kind() {
        // A submodule's commit lives in another repository; materialize doesn't need it here.
        Some(git2::ObjectType::Commit) => git2::TreeWalkResult::Ok,
        _ if odb.exists(entry.id()) => git2::TreeWalkResult::Ok,
        _ => {
            complete = false;
            git2::TreeWalkResult::Abort
        }
    });
    // A missing subtree surfaces as a walk error rather than through the callback.
    complete && walked.is_ok()
}

/// The ref namespace the crate owns inside a mirror: a commit filled by a [`MirrorSource`] is kept
/// alive under `refs/archetect/pinned/<oid>`. Never a branch or a tag, and never resolved for a
/// symbolic ref (see [`is_reserved_ref`]).
const PINNED_REF_PREFIX: &str = "refs/archetect/pinned/";

/// Ask `source` to fill a SCRATCH bare repo with `oid`, verify it there, then copy exactly that one
/// commit into the mirror under the crate's reserved ref — so the source can never move a branch or
/// a tag in the mirror. `true` only when the mirror then holds the commit. Every failure is logged
/// and answered `false`, so the caller takes today's network path; the scratch repo is always
/// removed, and a mirror dir this call created is removed again on failure, leaving the cache
/// exactly as it found it.
fn fill_from_source(
    source: &dyn MirrorSource,
    url: &str,
    oid: &str,
    sources_dir: &Utf8Path,
) -> Result<bool, GitCacheError> {
    let created = !sources_dir.exists();
    let scratch = scratch_path(sources_dir);
    let outcome = fill_via_scratch(source, url, oid, sources_dir, &scratch, created);
    let _ = std::fs::remove_dir_all(scratch.as_std_path());
    match outcome {
        Ok(()) => {
            debug!("git-cache {url} @ {oid}: filled by the mirror source");
            Ok(true)
        }
        Err(reason) => {
            debug!("git-cache {url} @ {oid}: {reason}; using the network");
            if created && sources_dir.exists() {
                std::fs::remove_dir_all(sources_dir.as_std_path())?;
            }
            Ok(false)
        }
    }
}

/// For a named branch or tag the resolve is about to fetch: when `ls-remote` (`remote`) names a
/// commit the mirror lacks, ask `source` for exactly that oid via [`fill_from_source`]. `Some(oid)`
/// when the mirror then holds it; `None` — a probe error, a ref the remote doesn't have, a commit
/// already held, or a source miss — leaves the caller's git clone or fetch to run unchanged.
fn fill_symbolic(
    source: &dyn MirrorSource,
    url: &str,
    gitref: &str,
    remote: Result<Option<String>, GitCacheError>,
    sources_dir: &Utf8Path,
) -> Result<Option<String>, GitCacheError> {
    let oid = match remote {
        Ok(Some(oid)) => oid,
        Ok(None) => return Ok(None),
        Err(e) => {
            debug!("git-cache {url} {gitref}: ls-remote failed ({e}); not asking the source");
            return Ok(None);
        }
    };
    if mirror_holds_commit(sources_dir, &oid) {
        return Ok(None);
    }
    debug!("git-cache {url} {gitref}: ls-remote names {oid}; asking the mirror source");
    Ok(fill_from_source(source, url, &oid, sources_dir)?.then_some(oid))
}

/// The oid recorded for `slug` when a previous resolve answered that branch or tag from `ls-remote`
/// with a commit the source served (`gitcache.<slug>.tracked`), while the mirror still holds that
/// commit under the reserved ref. `None` otherwise: the mirror's own refs answer.
fn tracked_oid(repo: &Repository, sources_dir: &Utf8Path, slug: &str) -> Option<String> {
    let cfg = meta_config(sources_dir).ok()?;
    if !cfg.get_bool(&key(slug, "tracked")).unwrap_or(false) {
        return None;
    }
    let oid = cfg.get_string(&key(slug, "oid")).ok()?;
    let pinned = repo.find_reference(&format!("{PINNED_REF_PREFIX}{oid}")).ok()?;
    let commit = pinned.peel_to_commit().ok()?;
    (commit.id().to_string() == oid).then_some(oid)
}

/// Mark (or clear) `slug` as answered from `ls-remote` rather than from a ref in the mirror.
fn set_tracked(cfg: &mut git2::Config, slug: &str, tracked: bool) -> Result<(), GitCacheError> {
    if tracked {
        cfg.set_bool(&key(slug, "tracked"), true)?;
    } else {
        let _ = cfg.remove(&key(slug, "tracked"));
    }
    Ok(())
}

/// The steps of [`fill_from_source`]; `Err` carries the reason the fill was not taken.
fn fill_via_scratch(
    source: &dyn MirrorSource,
    url: &str,
    oid: &str,
    sources_dir: &Utf8Path,
    scratch: &Utf8Path,
    created: bool,
) -> Result<(), String> {
    let _ = std::fs::remove_dir_all(scratch.as_std_path()); // a crashed call's leftover
    let scratch_repo =
        Repository::init_bare(scratch.as_std_path()).map_err(|e| format!("could not create a scratch repo: {e}"))?;
    source
        .fill(url, oid, scratch)
        .map_err(|e| format!("the source failed: {e}"))?;
    if !mirror_holds_commit(scratch, oid) {
        return Err("the source returned but its repo does not hold that commit".to_string());
    }
    // Pin the verified commit under the crate's own name in the scratch repo, then fetch exactly
    // that ref into the mirror: no other refspec, no tag following, no pruning.
    let pinned_ref = format!("{PINNED_REF_PREFIX}{oid}");
    let commit = git2::Oid::from_str(oid).map_err(|e| e.to_string())?;
    scratch_repo
        .reference(&pinned_ref, commit, true, "archetect: verified pinned commit")
        .map_err(|e| format!("could not pin the commit in the scratch repo: {e}"))?;
    drop(scratch_repo);

    if created {
        init_empty_mirror(url, sources_dir).map_err(|e| format!("could not create an empty mirror: {e}"))?;
    }
    let mirror = Repository::open_bare(sources_dir.as_std_path()).map_err(|e| e.to_string())?;
    let mut remote = mirror.remote_anonymous(scratch.as_str()).map_err(|e| e.to_string())?;
    let mut fo = git2::FetchOptions::new();
    fo.download_tags(git2::AutotagOption::None);
    fo.prune(git2::FetchPrune::Off);
    fo.update_fetchhead(false);
    remote
        .fetch(&[format!("+{pinned_ref}:{pinned_ref}").as_str()], Some(&mut fo), None)
        .map_err(|e| format!("could not copy the commit into the mirror: {e}"))?;
    if !mirror_holds_commit(sources_dir, oid) {
        return Err("the mirror does not hold that commit after the copy".to_string());
    }
    Ok(())
}

/// The per-call scratch repo beside the mirror: `sources/<hash>.fill-<pid>`. Only ever touched under
/// the mirror's write lock, so the pid makes it unique across processes.
fn scratch_path(sources_dir: &Utf8Path) -> Utf8PathBuf {
    let name = sources_dir.file_name().unwrap_or("cache");
    let leaf = format!("{name}.fill-{}", std::process::id());
    match sources_dir.parent() {
        Some(parent) => parent.join(leaf),
        None => Utf8PathBuf::from(leaf),
    }
}

/// Does `gitref` name the crate's reserved namespace? Such a name is never resolved from the
/// mirror for a caller: only the crate writes there, and a caller's ref means the remote's.
fn is_reserved_ref(gitref: &str) -> bool {
    let full = gitref.strip_prefix("refs/").unwrap_or(gitref);
    full.starts_with(&PINNED_REF_PREFIX["refs/".len()..])
}

/// An empty bare repository shaped like [`git::clone_mirror`]'s result before its first fetch: an
/// `origin` remote at `url` mirroring every ref, so a later network fetch into it works unchanged.
fn init_empty_mirror(url: &str, sources_dir: &Utf8Path) -> Result<(), git2::Error> {
    let repo = Repository::init_bare(sources_dir.as_std_path())?;
    repo.remote_with_fetch("origin", url, "+refs/*:refs/*")?;
    repo.config()?.set_bool("remote.origin.mirror", true)?;
    Ok(())
}

// ── ref resolution (bare-mirror layout: branches at refs/heads, tags at refs/tags) ───────────────

fn is_branch(repo: &Repository, gitref: &str) -> bool {
    repo.find_reference(&format!("refs/heads/{gitref}")).is_ok()
}

fn is_tag(repo: &Repository, gitref: &str) -> bool {
    repo.find_reference(&format!("refs/tags/{gitref}")).is_ok()
}

/// Is `gitref` resolvable in the mirror at all (branch, tag, or commit)?
fn ref_exists_local(repo: &Repository, gitref: &str) -> bool {
    !is_reserved_ref(gitref)
        && (repo.revparse_single(gitref).is_ok() || repo.revparse_single(&format!("{gitref}^{{commit}}")).is_ok())
}

fn repo_has_any_ref(repo: &Repository) -> bool {
    match repo.references() {
        Ok(mut refs) => refs.next().is_some(),
        Err(_) => false,
    }
}

/// The mirror's default branch (its HEAD symref), falling back to main/master.
fn default_branch(repo: &Repository) -> Result<String, GitCacheError> {
    if let Ok(head) = repo.head() {
        if let Some(shorthand) = head.shorthand() {
            if is_branch(repo, shorthand) {
                return Ok(shorthand.to_string());
            }
        }
    }
    for candidate in ["main", "master"] {
        if is_branch(repo, candidate) {
            return Ok(candidate.to_string());
        }
    }
    Err(GitCacheError::NoDefaultBranch)
}

/// Under `RefPin::Infer`, decide immutability from local resolution. Only a bare commit rev is
/// content-addressed and cannot move; a tag is a symbolic ref exactly like a branch — git allows
/// it to move, and floating majors (`v1` tracking v1.x.y) rely on that — so every symbolic ref
/// takes the hash gate.
fn is_immutable(pin: RefPin, repo: &Repository, gitref: Option<&str>) -> bool {
    match pin {
        RefPin::Immutable => true,
        RefPin::Mutable => false,
        RefPin::Infer => match gitref {
            None => false,
            Some(g) => {
                !is_tag(repo, g)
                    && !is_branch(repo, g)
                    && repo.revparse_single(&format!("{g}^{{commit}}")).is_ok()
            }
        },
    }
}

/// Resolve `gitref` (or the default branch when `None`) to its peeled commit OID + the ref name used.
/// No checkout — content-addressing checks out per-commit into `trees/`.
fn resolve_oid(repo: &Repository, gitref: Option<&str>) -> Result<(String, String), GitCacheError> {
    let resolved_ref = match gitref {
        Some(g) if is_reserved_ref(g) => {
            return Err(GitCacheError::Remote(format!("ref `{g}` is reserved by the cache")));
        }
        Some(g) => g.to_string(),
        None => default_branch(repo)?,
    };
    let object = repo.revparse_single(&resolved_ref)?;
    let commit = object.peel_to_commit()?;
    Ok((commit.id().to_string(), resolved_ref))
}

// ── write lock (short, per-repo — reused for resolve and prune) ──────────────────────────────────

/// Run `f` holding the exclusive per-repo write lock: an in-process keyed mutex (many `Archetect`
/// instances / server requests / threads in one process) plus a cross-process advisory `flock` on a
/// sibling `<name>.lock` (separate OS processes). Both are needed — `flock` is process-wide, so it
/// doesn't serialize threads within a process; the mutex does. Held only for fetch/resolve/materialize
/// or a prune sweep, never across a render.
fn with_write_lock<T>(
    sources_dir: &Utf8Path,
    f: impl FnOnce() -> Result<T, GitCacheError>,
) -> Result<T, GitCacheError> {
    let mutex = keyed_mutex(sources_dir);
    let _in_process = mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner());

    let lock_file = acquire_exclusive_lock(sources_dir)?;
    let result = f();
    let _ = FileExt::unlock(&lock_file);
    result
}

/// [`with_write_lock`], but NON-BLOCKING: `None` when either lock layer is busy. The stale lane's
/// probe — an [`PullPolicy::IfMissing`] resolve must never queue behind a fetch in flight (which
/// may be stalled on the network for the full IO deadline).
fn try_with_write_lock<T>(
    sources_dir: &Utf8Path,
    f: impl FnOnce() -> Result<T, GitCacheError>,
) -> Option<Result<T, GitCacheError>> {
    let mutex = keyed_mutex(sources_dir);
    let _in_process = match mutex.try_lock() {
        Ok(guard) => guard,
        Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return None,
    };
    if let Some(parent) = sources_dir.parent() {
        if let Err(e) = std::fs::create_dir_all(parent.as_std_path()) {
            return Some(Err(e.into()));
        }
    }
    let lock_file = match open_lock_file(write_lock_path(sources_dir).as_std_path()) {
        Ok(file) => file,
        Err(e) => return Some(Err(e.into())),
    };
    if FileExt::try_lock_exclusive(&lock_file).is_err() {
        return None;
    }
    let result = f();
    let _ = FileExt::unlock(&lock_file);
    Some(result)
}

fn keyed_mutex(sources_dir: &Utf8Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<Utf8PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let registry = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = registry.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    map.entry(sources_dir.to_path_buf())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

/// Open (creating if needed) the sibling `<name>.lock` for `sources_dir` and take an exclusive
/// advisory lock. The lock is a sibling so it exists before the mirror is cloned.
fn write_lock_path(sources_dir: &Utf8Path) -> Utf8PathBuf {
    let name = sources_dir.file_name().unwrap_or("cache");
    match sources_dir.parent() {
        Some(parent) => parent.join(format!("{name}.lock")),
        None => Utf8PathBuf::from(format!("{sources_dir}.lock")),
    }
}

fn acquire_exclusive_lock(sources_dir: &Utf8Path) -> Result<File, GitCacheError> {
    if let Some(parent) = sources_dir.parent() {
        std::fs::create_dir_all(parent.as_std_path())?;
    }
    let file = open_lock_file(write_lock_path(sources_dir).as_std_path())?;
    FileExt::lock_exclusive(&file)?;
    Ok(file)
}

/// Open a file that will hold an `fs4` advisory lock. **read+write, never append**: Windows
/// `LockFileEx` (what fs4's `lock_*` calls) requires a handle carrying GENERIC_READ/WRITE, and
/// `.append(true)` alone yields only FILE_APPEND_DATA — so the lock fails with ERROR_ACCESS_DENIED
/// (os error 5). POSIX `flock` ignores the open mode, which is why append-only only ever bit
/// Windows. The file is a pure lock handle; its contents are never read or written.
fn open_lock_file(path: &std::path::Path) -> std::io::Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false) // a pure lock handle: never cut what another holder opened
        .read(true)
        .write(true)
        .open(path)
}

// ── small helpers ───────────────────────────────────────────────────────────────────────────────

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn interval_ms(opts: &FetchOptions) -> i64 {
    i64::try_from(opts.interval.as_millis()).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_is_stable_hex_and_default_differs() {
        assert_eq!(slug_for(Some("main")), slug_for(Some("main")));
        assert_ne!(slug_for(Some("main")), slug_for(None));
        assert_eq!(slug_for(Some("v1")).len(), 16);
        assert!(slug_for(Some("v1")).chars().all(|c| c.is_ascii_hexdigit()));
    }

    /// The crate's reserved namespace is never a caller's ref, by any spelling, even when the
    /// mirror holds it — `resolve_oid` refuses it too, so this pins the first guard on its own.
    #[test]
    fn the_reserved_namespace_is_never_a_local_ref() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init_bare(dir.path()).unwrap();
        let tree = repo.treebuilder(None).unwrap().write().unwrap();
        let tree = repo.find_tree(tree).unwrap();
        let sig = git2::Signature::now("gitcache", "gitcache@example.com").unwrap();
        let oid = repo.commit(None, &sig, &sig, "pinned", &tree, &[]).unwrap();
        let pinned = format!("{PINNED_REF_PREFIX}{oid}");
        repo.reference(&pinned, oid, true, "test").unwrap();

        for name in [pinned.clone(), format!("archetect/pinned/{oid}")] {
            assert!(is_reserved_ref(&name), "{name}");
            assert!(!ref_exists_local(&repo, &name), "{name} resolved locally");
            assert!(resolve_oid(&repo, Some(&name)).is_err(), "{name} resolved to an oid");
        }
        assert!(!is_reserved_ref("main") && !is_reserved_ref("refs/heads/archetect/pinned/x"));
        assert!(ref_exists_local(&repo, &oid.to_string()), "the bare oid still resolves");
    }

    #[test]
    fn repo_hash_normalizes_git_suffix_and_slash() {
        assert_eq!(repo_hash("https://x/y"), repo_hash("https://x/y.git"));
        assert_eq!(repo_hash("https://x/y"), repo_hash("https://x/y/"));
        assert_ne!(repo_hash("https://x/y"), repo_hash("https://x/z"));
    }
}
