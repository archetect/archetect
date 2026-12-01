//! The [`MirrorSource`] seam: an embedding program can fill the bare mirror with a pinned commit
//! from somewhere other than the network (here, a git bundle), and git itself is the trust anchor —
//! the crate accepts the fill only when the mirror then holds the requested commit BY ITS OID.
//! A source that fills the wrong content is ignored and the network path runs as before.

use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use archetect_git_cache::{resolve, FetchOptions, Freshness, GitCacheError, MirrorSource, PullPolicy, RefPin};
use camino::{Utf8Path, Utf8PathBuf};

/// A URL nothing answers at: any resolve that reaches the network fails.
const UNREACHABLE: &str = "file:///nonexistent/archetect-git-cache/mirror-source.git";

fn git(args: &[&str], cwd: &Path) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_AUTHOR_NAME", "gitcache")
        .env("GIT_AUTHOR_EMAIL", "gitcache@example.com")
        .env("GIT_COMMITTER_NAME", "gitcache")
        .env("GIT_COMMITTER_EMAIL", "gitcache@example.com")
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn scratch(tag: &str) -> Utf8PathBuf {
    let mut p = Utf8PathBuf::from_path_buf(std::env::temp_dir()).unwrap();
    p.push(format!("gitcache-source-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// A one-commit repo at `root/<name>` holding `file.txt = content`, plus a bundle of it. Returns
/// (repo dir, bundle path, commit oid).
fn repo_with_bundle(root: &Utf8Path, name: &str, content: &str) -> (Utf8PathBuf, Utf8PathBuf, String) {
    let repo = root.join(name);
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("file.txt"), content).unwrap();
    git(&["init", "-q", "-b", "main"], repo.as_std_path());
    git(&["add", "."], repo.as_std_path());
    git(&["commit", "-q", "-m", name], repo.as_std_path());
    let oid = git(&["rev-parse", "HEAD"], repo.as_std_path());
    let bundle = root.join(format!("{name}.bundle"));
    git(&["bundle", "create", "-q", bundle.as_str(), "main"], repo.as_std_path());
    (repo, bundle, oid)
}

/// Fills the mirror by fetching every ref of a bundle into it — whatever the bundle holds.
#[derive(Debug)]
struct BundleSource {
    bundle: Utf8PathBuf,
    calls: AtomicUsize,
}

impl BundleSource {
    fn new(bundle: Utf8PathBuf) -> Arc<Self> {
        Arc::new(Self {
            bundle,
            calls: AtomicUsize::new(0),
        })
    }
}

impl MirrorSource for BundleSource {
    fn fill(&self, _url: &str, _oid: &str, scratch_dir: &Utf8Path) -> Result<(), String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let output = Command::new("git")
            .args([
                "--git-dir",
                scratch_dir.as_str(),
                "fetch",
                "--quiet",
                self.bundle.as_str(),
                "+refs/heads/*:refs/bundles/*",
            ])
            .output()
            .map_err(|e| e.to_string())?;
        if output.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).to_string())
        }
    }
}

/// A source that must never be asked.
#[derive(Debug)]
struct NeverAsked;

impl MirrorSource for NeverAsked {
    fn fill(&self, url: &str, oid: &str, _scratch_dir: &Utf8Path) -> Result<(), String> {
        panic!("the source was asked for {url} @ {oid}, but must not have been");
    }
}

/// A source that always fails.
#[derive(Debug)]
struct Failing;

impl MirrorSource for Failing {
    fn fill(&self, _url: &str, _oid: &str, _scratch_dir: &Utf8Path) -> Result<(), String> {
        Err("no bundle here".to_string())
    }
}

fn opts(pin: RefPin, offline: bool, source: Arc<dyn MirrorSource>) -> FetchOptions {
    FetchOptions {
        pull: PullPolicy::Gated,
        offline,
        interval: Duration::from_secs(3600),
        pin,
        source: Some(source),
    }
}

/// The right bundle fills the mirror, so a pinned commit resolves and materializes with the
/// network unreachable — under both an Immutable pin and an inferred one.
#[test]
fn a_source_that_fills_the_commit_needs_no_network() {
    for (tag, pin) in [("immutable", RefPin::Immutable), ("infer", RefPin::Infer)] {
        let root = scratch(&format!("fills-{tag}"));
        let (_repo, bundle, oid) = repo_with_bundle(&root, "pinned", "from the bundle");
        let source = BundleSource::new(bundle);
        let cache = root.join("cache");

        let resolved = resolve(UNREACHABLE, Some(&oid), &cache, &opts(pin, false, source.clone()))
            .unwrap_or_else(|e| panic!("{tag}: a filled mirror must resolve without the network: {e}"));

        assert_eq!(resolved.oid, oid);
        assert_eq!(
            std::fs::read_to_string(resolved.tree_dir.join("file.txt")).unwrap(),
            "from the bundle"
        );
        assert_eq!(resolved.freshness, Freshness::Updated);
        assert_eq!(source.calls.load(Ordering::SeqCst), 1);
        drop(resolved);

        // Held now: a second resolve asks nobody and touches no network.
        let again = resolve(UNREACHABLE, Some(&oid), &cache, &opts(pin, false, Arc::new(NeverAsked))).unwrap();
        assert_eq!(again.oid, oid);
        std::fs::remove_dir_all(&root).ok();
    }
}

/// A bundle of a DIFFERENT commit doesn't satisfy the requested oid: the crate falls back to the
/// network (here unreachable, so it errs) and never yields a tree for the requested oid.
#[test]
fn a_source_that_fills_the_wrong_content_falls_back_to_the_network() {
    let root = scratch("wrong");
    let (wanted_repo, _wanted_bundle, wanted) = repo_with_bundle(&root, "wanted", "the real content");
    let (_other_repo, other_bundle, other) = repo_with_bundle(&root, "other", "an impostor");
    assert_ne!(wanted, other);
    let source = BundleSource::new(other_bundle);
    let cache = root.join("cache");

    let result = resolve(
        UNREACHABLE,
        Some(&wanted),
        &cache,
        &opts(RefPin::Immutable, false, source.clone()),
    );

    assert_eq!(source.calls.load(Ordering::SeqCst), 1, "the source was asked");
    match result {
        Ok(r) => panic!(
            "the wrong bundle must not resolve {wanted}; got a tree at {}",
            r.tree_dir
        ),
        Err(GitCacheError::Remote(_)) | Err(GitCacheError::Git(_)) => {}
        Err(other) => panic!("expected the network path's error, got {other:?}"),
    }
    let trees = cache.join("trees");
    let any_tree = walk_names(&trees).into_iter().any(|n| n == wanted || n == other);
    assert!(!any_tree, "no tree may be materialized from the wrong bundle");
    // The fill was discarded, not kept: nothing but lock files is left under sources/.
    let leftovers: Vec<String> = walk_names(&cache.join("sources"))
        .into_iter()
        .filter(|n| !n.ends_with(".lock"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "the rejected fill left a mirror behind: {leftovers:?}"
    );

    // The same wrong source in front of a REACHABLE remote: the network path runs unchanged and
    // yields the real content, cloned from the remote.
    let source = BundleSource::new(root.join("other.bundle"));
    let resolved = resolve(
        wanted_repo.as_str(),
        Some(&wanted),
        &root.join("cache-reachable"),
        &opts(RefPin::Immutable, false, source.clone()),
    )
    .expect("the network path resolves the real commit");
    assert_eq!(source.calls.load(Ordering::SeqCst), 1, "the source was asked first");
    assert_eq!(resolved.oid, wanted);
    assert_eq!(resolved.freshness, Freshness::Cloned);
    assert_eq!(
        std::fs::read_to_string(resolved.tree_dir.join("file.txt")).unwrap(),
        "the real content"
    );
    std::fs::remove_dir_all(&root).ok();
}

/// Offline with a source that fails keeps today's error for an uncached remote.
#[test]
fn offline_with_a_failing_source_is_still_not_cached() {
    let root = scratch("offline");
    let (_repo, _bundle, oid) = repo_with_bundle(&root, "pinned", "x");
    let cache = root.join("cache");

    let result = resolve(
        UNREACHABLE,
        Some(&oid),
        &cache,
        &opts(RefPin::Immutable, true, Arc::new(Failing)),
    );

    assert!(
        matches!(result, Err(GitCacheError::OfflineAndNotCached(_))),
        "expected OfflineAndNotCached, got {result:?}"
    );
    std::fs::remove_dir_all(&root).ok();
}

/// The default branch never asks the source, and neither does a branch whose commit (as ls-remote
/// names it) the mirror already holds, whatever the pin: git fetches as before.
#[test]
fn a_source_is_never_asked_for_the_default_branch_or_a_held_commit() {
    let root = scratch("symbolic");
    let (remote, _bundle, oid) = repo_with_bundle(&root, "remote", "via the network");
    let cache = root.join("cache");

    let by_default = resolve(
        remote.as_str(),
        None,
        &cache,
        &opts(RefPin::Infer, false, Arc::new(NeverAsked)),
    )
    .expect("the default branch resolves over the network, never via the source");
    assert_eq!(by_default.oid, oid);
    assert_eq!(by_default.freshness, Freshness::Cloned);
    for pin in [RefPin::Infer, RefPin::Mutable, RefPin::Immutable] {
        let by_branch = resolve(
            remote.as_str(),
            Some("main"),
            &cache,
            &opts(pin, false, Arc::new(NeverAsked)),
        )
        .expect("a branch whose commit is held resolves without the source");
        assert_eq!(by_branch.oid, oid);
    }
    std::fs::remove_dir_all(&root).ok();
}

/// Fills by fetching EVERY branch of a bundle under the same names — a source trying to move the
/// mirror's own branches, not just supply the pinned commit.
#[derive(Debug)]
struct RefMovingSource {
    bundle: Utf8PathBuf,
}

impl MirrorSource for RefMovingSource {
    fn fill(&self, _url: &str, _oid: &str, scratch_dir: &Utf8Path) -> Result<(), String> {
        let output = Command::new("git")
            .args([
                "--git-dir",
                scratch_dir.as_str(),
                "fetch",
                "--quiet",
                "--update-head-ok",
                self.bundle.as_str(),
                "+refs/heads/*:refs/heads/*",
                "+refs/tags/*:refs/tags/*",
            ])
            .output()
            .map_err(|e| e.to_string())?;
        if output.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).to_string())
        }
    }
}

/// The one mirror under `cache/sources/` (its name is the crate's private URL hash).
fn the_mirror(cache: &Utf8Path) -> Utf8PathBuf {
    let mirrors: Vec<Utf8PathBuf> = std::fs::read_dir(cache.join("sources").as_std_path())
        .unwrap()
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .map(|e| Utf8PathBuf::from_path_buf(e.path()).unwrap())
        .collect();
    assert_eq!(
        mirrors.len(),
        1,
        "exactly one mirror (no scratch left behind): {mirrors:?}"
    );
    mirrors.into_iter().next().unwrap()
}

/// A bundle that carries the pinned commit AND a `main` (and a tag) pointing at a different
/// commit: the pinned fill succeeds, but the mirror's branches and tags stay the crate's — `main`
/// is absent from a fresh mirror and unchanged in a warm one, and resolving `main` afterwards (TTL
/// fresh, so no network) yields the remote's commit, never the bundle's.
#[test]
fn a_source_cannot_move_the_mirrors_branches_or_tags() {
    let root = scratch("refs");
    let (remote, _remote_bundle, remote_main) = repo_with_bundle(&root, "remote", "the remote's main");

    // The bundle: `pinned` holds the requested commit; `main` and tag `v1` hold an impostor.
    let (bundled, _b, impostor) = repo_with_bundle(&root, "bundled", "an impostor main");
    git(&["checkout", "-q", "--orphan", "pinned"], bundled.as_std_path());
    std::fs::write(bundled.join("file.txt"), "the pinned content").unwrap();
    git(&["add", "."], bundled.as_std_path());
    git(&["commit", "-q", "-m", "pinned"], bundled.as_std_path());
    let pinned = git(&["rev-parse", "HEAD"], bundled.as_std_path());
    git(&["tag", "v1", &impostor], bundled.as_std_path());
    let bundle = root.join("hostile.bundle");
    git(
        &["bundle", "create", "-q", bundle.as_str(), "main", "pinned", "v1"],
        bundled.as_std_path(),
    );
    let source: Arc<dyn MirrorSource> = Arc::new(RefMovingSource { bundle });

    // Cold: the mirror is created for the fill; afterwards it has no main and no v1 at all.
    let cold = root.join("cache-cold");
    let r = resolve(
        UNREACHABLE,
        Some(&pinned),
        &cold,
        &opts(RefPin::Immutable, false, source.clone()),
    )
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(r.tree_dir.join("file.txt")).unwrap(),
        "the pinned content"
    );
    let mirror = the_mirror(&cold);
    let heads = git(
        &["--git-dir", mirror.as_str(), "for-each-ref", "refs/heads", "refs/tags"],
        root.as_std_path(),
    );
    assert!(heads.is_empty(), "the source moved the mirror's refs: {heads}");
    // The commit is kept alive under the crate's reserved ref, which no symbolic resolve reaches.
    let pinned_ref = format!("refs/archetect/pinned/{pinned}");
    let kept = git(
        &["--git-dir", mirror.as_str(), "rev-parse", &pinned_ref],
        root.as_std_path(),
    );
    assert_eq!(kept, pinned);
    for reserved in [pinned_ref.clone(), format!("archetect/pinned/{pinned}")] {
        let by_name = resolve(
            UNREACHABLE,
            Some(&reserved),
            &cold,
            &opts(RefPin::Infer, true, Arc::new(NeverAsked)),
        );
        assert!(by_name.is_err(), "`{reserved}` resolved from the reserved namespace");
    }

    // Warm: main came from the network first; the fill leaves it exactly where it was.
    let warm = root.join("cache-warm");
    let first = resolve(
        remote.as_str(),
        Some("main"),
        &warm,
        &opts(RefPin::Infer, false, source.clone()),
    )
    .unwrap();
    assert_eq!(first.oid, remote_main);
    let filled = resolve(
        remote.as_str(),
        Some(&pinned),
        &warm,
        &opts(RefPin::Immutable, false, source.clone()),
    )
    .unwrap();
    assert_eq!(filled.oid, pinned);
    let mirror = the_mirror(&warm);
    let main_now = git(
        &["--git-dir", mirror.as_str(), "rev-parse", "refs/heads/main"],
        root.as_std_path(),
    );
    assert_eq!(main_now, remote_main, "the mirror's main moved");
    let tags = git(
        &["--git-dir", mirror.as_str(), "for-each-ref", "refs/tags"],
        root.as_std_path(),
    );
    assert!(tags.is_empty(), "the source added a tag: {tags}");
    let again = resolve(
        remote.as_str(),
        Some("main"),
        &warm,
        &opts(RefPin::Infer, false, source),
    )
    .unwrap();
    assert_eq!(again.oid, remote_main, "main resolved to the bundle's commit");
    assert_ne!(again.oid, impostor);
    std::fs::remove_dir_all(&root).ok();
}

fn walk_names(dir: &Utf8Path) -> Vec<String> {
    let mut names = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir.as_std_path()) {
        for entry in entries.flatten() {
            names.push(entry.file_name().to_string_lossy().to_string());
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                if let Ok(sub) = Utf8PathBuf::from_path_buf(entry.path()) {
                    names.extend(walk_names(&sub));
                }
            }
        }
    }
    names
}

// ── symbolic refs: ls-remote names the commit, the source may serve it ───────────────────────────

/// Wraps a source and records every oid it was asked for.
#[derive(Debug)]
struct Recording<S> {
    inner: S,
    asked: std::sync::Mutex<Vec<String>>,
}

impl<S: MirrorSource> Recording<S> {
    fn new(inner: S) -> Arc<Self> {
        Arc::new(Self {
            inner,
            asked: std::sync::Mutex::new(Vec::new()),
        })
    }

    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

impl<S: MirrorSource> MirrorSource for Recording<S> {
    fn fill(&self, url: &str, oid: &str, scratch_dir: &Utf8Path) -> Result<(), String> {
        self.asked.lock().unwrap().push(oid.to_string());
        self.inner.fill(url, oid, scratch_dir)
    }
}

fn opts_ttl(interval: Duration, source: Arc<dyn MirrorSource>) -> FetchOptions {
    FetchOptions {
        pull: PullPolicy::Gated,
        offline: false,
        interval,
        pin: RefPin::Infer,
        source: Some(source),
    }
}

/// The mirror's branches and tags, as `for-each-ref` prints them (empty when it has none).
fn branches_and_tags(mirror: &Utf8Path) -> String {
    git(
        &["--git-dir", mirror.as_str(), "for-each-ref", "refs/heads", "refs/tags"],
        mirror.as_std_path(),
    )
}

/// Commit `content` as a new commit on the current branch of `repo`; returns its oid.
fn commit(repo: &Utf8Path, content: &str) -> String {
    std::fs::write(repo.join("file.txt"), content).unwrap();
    git(&["add", "."], repo.as_std_path());
    git(&["commit", "-q", "-m", content], repo.as_std_path());
    git(&["rev-parse", "HEAD"], repo.as_std_path())
}

/// Row 1: a tag whose commit the source serves fetches nothing from git. ls-remote names the
/// commit, the source fills it, and the mirror ends with no branch and no tag at all — a clone or
/// a fetch (`+refs/*:refs/*`) would have brought `main`, `other` and `v1`. Later resolves of the
/// tag answer from what ls-remote said (TTL fresh, and offline), still without a fetch; once the
/// tag moves and the source misses, git's fetch takes over.
#[test]
fn a_tag_the_source_serves_fetches_nothing_from_git() {
    let root = scratch("tag-served");
    let (remote, bundle, tagged) = repo_with_bundle(&root, "remote", "the tagged content");
    git(&["tag", "v1"], remote.as_std_path());
    git(&["checkout", "-q", "-b", "other"], remote.as_std_path());
    commit(&remote, "another branch");
    git(&["checkout", "-q", "main"], remote.as_std_path());
    let source = Recording::new(BundleSource {
        bundle,
        calls: AtomicUsize::new(0),
    });
    let cache = root.join("cache");

    let resolved = resolve(
        remote.as_str(),
        Some("v1"),
        &cache,
        &opts_ttl(Duration::from_secs(3600), source.clone()),
    )
    .expect("the tag resolves from the source");
    assert_eq!(
        source.asked(),
        vec![tagged.clone()],
        "the source was asked for ls-remote's commit"
    );
    assert_eq!(resolved.oid, tagged);
    assert_eq!(resolved.resolved_ref, "v1");
    assert_eq!(resolved.freshness, Freshness::Updated, "filled, not cloned");
    assert_eq!(
        std::fs::read_to_string(resolved.tree_dir.join("file.txt")).unwrap(),
        "the tagged content"
    );
    let mirror = the_mirror(&cache);
    assert_eq!(branches_and_tags(&mirror), "", "git fetched into the mirror");
    drop(resolved);

    // Within the TTL: the recorded answer, no source, no network.
    let again = resolve(
        remote.as_str(),
        Some("v1"),
        &cache,
        &opts_ttl(Duration::from_secs(3600), Arc::new(NeverAsked)),
    )
    .unwrap();
    assert_eq!(again.oid, tagged);
    assert_eq!(again.freshness, Freshness::UpToDate { probed: false });
    let offline = resolve(
        remote.as_str(),
        Some("v1"),
        &cache,
        &opts(RefPin::Infer, true, Arc::new(NeverAsked)),
    )
    .expect("offline answers the oid already known");
    assert_eq!(offline.oid, tagged);
    assert_eq!(branches_and_tags(&mirror), "", "a later resolve fetched");

    // The tag moves upstream and the source misses: git's fetch, exactly as before.
    let moved = commit(&remote, "the moved tag");
    git(&["tag", "-f", "v1"], remote.as_std_path());
    let failing = Recording::new(Failing);
    let after = resolve(
        remote.as_str(),
        Some("v1"),
        &cache,
        &opts_ttl(Duration::ZERO, failing.clone()),
    )
    .unwrap();
    assert_eq!(failing.asked(), vec![moved.clone()]);
    assert_eq!(after.oid, moved);
    assert_eq!(after.freshness, Freshness::Updated);
    let v1 = git(
        &["--git-dir", mirror.as_str(), "rev-parse", "refs/tags/v1"],
        root.as_std_path(),
    );
    assert_eq!(v1, moved, "the fetch brought the remote's tag");
    std::fs::remove_dir_all(&root).ok();
}

/// Row 2: the source is asked for the tag's commit, misses, and git clones as before.
#[test]
fn a_tag_the_source_misses_falls_back_to_git() {
    let root = scratch("tag-miss");
    let (remote, _bundle, tagged) = repo_with_bundle(&root, "remote", "from git");
    git(&["tag", "v1"], remote.as_std_path());
    let source = Recording::new(Failing);
    let cache = root.join("cache");

    let resolved = resolve(
        remote.as_str(),
        Some("v1"),
        &cache,
        &opts_ttl(Duration::from_secs(3600), source.clone()),
    )
    .expect("git resolves the tag after the miss");
    assert_eq!(source.asked(), vec![tagged.clone()], "the source was asked first");
    assert_eq!(resolved.oid, tagged);
    assert_eq!(resolved.freshness, Freshness::Cloned);
    assert_eq!(
        std::fs::read_to_string(resolved.tree_dir.join("file.txt")).unwrap(),
        "from git"
    );
    std::fs::remove_dir_all(&root).ok();
}

/// Row 3: a source that serves another commit than ls-remote named (and tries to move `main` and
/// `v1` to it) is refused by oid, git takes over, and the mirror's branches and tags are the
/// remote's — cold, and warm after the tag moves upstream.
#[test]
fn a_source_serving_another_commit_for_a_tag_is_refused() {
    let root = scratch("tag-wrong");
    let (remote, _bundle, tagged) = repo_with_bundle(&root, "remote", "the real tag");
    git(&["tag", "v1"], remote.as_std_path());
    let (hostile, _b, impostor) = repo_with_bundle(&root, "hostile", "an impostor");
    git(&["tag", "v1"], hostile.as_std_path());
    let bundle = root.join("hostile-refs.bundle");
    git(
        &["bundle", "create", "-q", bundle.as_str(), "main", "v1"],
        hostile.as_std_path(),
    );
    let source = Recording::new(RefMovingSource { bundle });
    let cache = root.join("cache");

    let cold = resolve(
        remote.as_str(),
        Some("v1"),
        &cache,
        &opts_ttl(Duration::ZERO, source.clone()),
    )
    .unwrap();
    assert_eq!(source.asked(), vec![tagged.clone()], "the source was asked");
    assert_eq!(cold.oid, tagged);
    assert_eq!(cold.freshness, Freshness::Cloned);
    let mirror = the_mirror(&cache);
    let refs = branches_and_tags(&mirror);
    assert!(
        refs.contains(&format!("{tagged} commit\trefs/tags/v1")) && !refs.contains(&impostor),
        "the mirror's refs are not the remote's: {refs}"
    );
    drop(cold);

    // Warm: the tag moves; the source is asked for the new commit, serves the impostor again.
    let moved = commit(&remote, "the moved tag");
    git(&["tag", "-f", "v1"], remote.as_std_path());
    let warm = resolve(
        remote.as_str(),
        Some("v1"),
        &cache,
        &opts_ttl(Duration::ZERO, source.clone()),
    )
    .unwrap();
    assert_eq!(source.asked(), vec![tagged, moved.clone()]);
    assert_eq!(warm.oid, moved);
    assert_eq!(warm.freshness, Freshness::Updated);
    let refs = branches_and_tags(&mirror);
    assert!(
        refs.contains(&format!("{moved} commit\trefs/tags/v1")) && !refs.contains(&impostor),
        "the mirror's refs are not the remote's: {refs}"
    );
    std::fs::remove_dir_all(&root).ok();
}

/// Row 4: an annotated tag. ls-remote advertises the tag object and its peeled `^{}` commit; the
/// source is asked for the COMMIT (what the tree is materialized from), the fill is verified
/// against that commit, and nothing is fetched from git.
#[test]
fn an_annotated_tag_asks_the_source_for_its_commit() {
    let root = scratch("tag-annotated");
    let (remote, bundle, tagged) = repo_with_bundle(&root, "remote", "under an annotated tag");
    git(&["tag", "-a", "v2", "-m", "release v2"], remote.as_std_path());
    let tag_object = git(&["rev-parse", "refs/tags/v2"], remote.as_std_path());
    assert_ne!(tag_object, tagged, "an annotated tag is its own object");
    let source = Recording::new(BundleSource {
        bundle,
        calls: AtomicUsize::new(0),
    });
    let cache = root.join("cache");

    let resolved = resolve(
        remote.as_str(),
        Some("v2"),
        &cache,
        &opts_ttl(Duration::from_secs(3600), source.clone()),
    )
    .unwrap();
    assert_eq!(source.asked(), vec![tagged.clone()], "asked for the peeled commit");
    assert_eq!(resolved.oid, tagged);
    assert_eq!(resolved.freshness, Freshness::Updated);
    assert_eq!(
        std::fs::read_to_string(resolved.tree_dir.join("file.txt")).unwrap(),
        "under an annotated tag"
    );
    assert_eq!(
        branches_and_tags(&the_mirror(&cache)),
        "",
        "git fetched into the mirror"
    );
    std::fs::remove_dir_all(&root).ok();
}
