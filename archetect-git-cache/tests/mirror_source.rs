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

/// A symbolic ref (a branch, or the default branch) never asks the source, whatever the pin.
#[test]
fn a_source_is_never_asked_for_a_symbolic_ref() {
    let root = scratch("symbolic");
    let (remote, _bundle, oid) = repo_with_bundle(&root, "remote", "via the network");
    let cache = root.join("cache");

    for pin in [RefPin::Infer, RefPin::Mutable, RefPin::Immutable] {
        let by_branch = resolve(
            remote.as_str(),
            Some("main"),
            &cache,
            &opts(pin, false, Arc::new(NeverAsked)),
        )
        .expect("a branch resolves over the network, never via the source");
        assert_eq!(by_branch.oid, oid);
    }
    let by_default = resolve(
        remote.as_str(),
        None,
        &cache,
        &opts(RefPin::Infer, false, Arc::new(NeverAsked)),
    )
    .expect("the default branch resolves over the network, never via the source");
    assert_eq!(by_default.oid, oid);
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
