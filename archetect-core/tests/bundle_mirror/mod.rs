//! `HttpBundleMirror`: an open `MirrorSource` that reads `<base>/<repo_hash(url)>/<oid>.bundle`
//! over plain HTTP — bounded, uncredentialed, never redirected — and leaves trust to git (the
//! git-cache crate verifies whatever the bundle put in the scratch repo, by oid).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use archetect_core::bundle_mirror::{BundleMirrorBounds, HttpBundleMirror};
use archetect_git_cache::{repo_hash, resolve, FetchOptions, Freshness, MirrorSource, PullPolicy, RefPin};
use camino::{Utf8Path, Utf8PathBuf};

/// A git URL nothing answers at: any resolve that reaches the git network fails.
const UNREACHABLE: &str = "file:///nonexistent/archetect-core/bundle-mirror.git";

// ── fixtures ─────────────────────────────────────────────────────────────────────────────────────

fn git(args: &[&str], cwd: &Path) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_AUTHOR_NAME", "bundle")
        .env("GIT_AUTHOR_EMAIL", "bundle@example.com")
        .env("GIT_COMMITTER_NAME", "bundle")
        .env("GIT_COMMITTER_EMAIL", "bundle@example.com")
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
    p.push(format!("archetect-bundle-mirror-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// A one-commit repo holding `file.txt = content` and its bundle's bytes: (repo, bundle, oid).
fn repo_with_bundle(root: &Utf8Path, name: &str, content: &str) -> (Utf8PathBuf, Vec<u8>, String) {
    let repo = root.join(name);
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("file.txt"), content).unwrap();
    git(&["init", "-q", "-b", "main"], repo.as_std_path());
    git(&["add", "."], repo.as_std_path());
    git(&["commit", "-q", "-m", name], repo.as_std_path());
    let oid = git(&["rev-parse", "HEAD"], repo.as_std_path());
    let bundle = root.join(format!("{name}.bundle"));
    git(&["bundle", "create", "-q", bundle.as_str(), "main"], repo.as_std_path());
    (repo, std::fs::read(&bundle).unwrap(), oid)
}

/// What the test server does with each request.
#[derive(Clone)]
enum Answer {
    /// 200 with these bytes (Content-Length set).
    Serve(Vec<u8>),
    /// This status, empty body.
    Status(u16),
    /// Read the request, then never write a byte (hold the connection open).
    Stall,
    /// 302 to this location.
    Redirect(String),
    /// 200 declaring this Content-Length, then nothing.
    DeclareLength(u64),
    /// 200 with no Content-Length (close-delimited), streaming this many bytes.
    Stream(usize),
}

/// One request as the server saw it: the request line and every header (lower-cased names).
#[derive(Clone, Debug)]
struct Seen {
    path: String,
    headers: Vec<(String, String)>,
}

/// A tiny HTTP/1.1 server on 127.0.0.1: answers every connection the same way, records each request.
struct Server {
    base: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Server {
    fn start(answer: Answer) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let answer = answer.clone();
                let log = log.clone();
                std::thread::spawn(move || serve_one(stream, &answer, &log));
            }
        });
        Server { base, seen }
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

fn serve_one(mut stream: TcpStream, answer: &Answer, log: &Mutex<Vec<Seen>>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let path = line.split_whitespace().nth(1).unwrap_or_default().to_string();
    let mut headers = Vec::new();
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).is_err() || h.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = h.trim().split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }
    log.lock().unwrap().push(Seen { path, headers });
    let _ = match answer {
        Answer::Serve(bytes) => stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                )
                .as_bytes(),
            )
            .and_then(|_| stream.write_all(bytes)),
        Answer::Status(code) => stream
            .write_all(format!("HTTP/1.1 {code} Nope\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()),
        Answer::Stall => {
            let mut sink = [0u8; 64];
            // Hold the connection until the client gives up.
            while matches!(reader.read(&mut sink), Ok(n) if n > 0) {}
            Ok(())
        }
        Answer::Redirect(location) => stream.write_all(
            format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        ),
        Answer::DeclareLength(n) => {
            let _ = stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {n}\r\n\r\n").as_bytes());
            let mut sink = [0u8; 64];
            while matches!(reader.read(&mut sink), Ok(n) if n > 0) {}
            Ok(())
        }
        Answer::Stream(n) => {
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
            let chunk = vec![b'x'; 8192];
            let mut left = *n;
            while left > 0 {
                let take = left.min(chunk.len());
                if stream.write_all(&chunk[..take]).is_err() {
                    break;
                }
                left -= take;
            }
            Ok(())
        }
    };
}

/// The tight bounds the stall test proves: a server that never answers is given up on at 1.5 s.
fn small_bounds() -> BundleMirrorBounds {
    BundleMirrorBounds {
        connect: Duration::from_millis(500),
        total: Duration::from_millis(1500),
        max_bytes: 64 * 1024,
    }
}

/// The bounds for a test whose server answers. The bound is only there so a broken run never
/// hangs. A tight bound here measures the host's load, not the mirror: under a busy gate the
/// fixture's thread can take seconds to answer, and the answer the test asserts on never arrives.
fn answering_bounds() -> BundleMirrorBounds {
    BundleMirrorBounds {
        connect: Duration::from_secs(5),
        total: Duration::from_secs(30),
        max_bytes: 64 * 1024,
    }
}

fn opts(source: Arc<dyn MirrorSource>) -> FetchOptions {
    FetchOptions {
        pull: PullPolicy::Gated,
        offline: false,
        interval: Duration::from_secs(3600),
        pin: RefPin::Immutable,
        source: Some(source),
    }
}

/// An empty bare repo for a direct `fill` call (what the git-cache crate hands the source).
fn empty_scratch(root: &Utf8Path) -> Utf8PathBuf {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let dir = root.join(format!("scratch-{n}.git"));
    git(&["init", "-q", "--bare", dir.as_str()], root.as_std_path());
    dir
}

// ── rows ─────────────────────────────────────────────────────────────────────────────────────────

/// The happy path: the mirror serves the bundle at `<base>/<repo_hash>/<oid>.bundle`, and a pinned
/// resolve succeeds with the git network unreachable.
#[test]
fn a_served_bundle_resolves_a_pinned_commit_without_the_git_network() {
    let root = scratch("happy");
    let (_repo, bundle, oid) = repo_with_bundle(&root, "pinned", "from the bundle mirror");
    let server = Server::start(Answer::Serve(bundle));
    let mirror = HttpBundleMirror::new(&server.base)
        .unwrap()
        .with_bounds(answering_bounds());

    let resolved = resolve(UNREACHABLE, Some(&oid), &root.join("cache"), &opts(Arc::new(mirror)))
        .expect("the bundle mirror fills the pinned commit");

    assert_eq!(resolved.oid, oid);
    assert_eq!(resolved.freshness, Freshness::Updated);
    assert_eq!(
        std::fs::read_to_string(resolved.tree_dir.join("file.txt")).unwrap(),
        "from the bundle mirror"
    );
    assert_eq!(server.seen().len(), 1);
    std::fs::remove_dir_all(&root).ok();
}

/// The request path is exactly `<base path>/<repo_hash(url)>/<oid>.bundle` — the same hash that
/// names the cache's `sources/<hash>/`, so two repos never share a path.
#[test]
fn the_bundle_path_is_keyed_by_repo_hash_and_oid() {
    let root = scratch("path");
    let server = Server::start(Answer::Status(404));
    let mirror = HttpBundleMirror::new(&format!("{}/mirror/", server.base))
        .unwrap()
        .with_bounds(answering_bounds());
    let oid = "0123456789abcdef0123456789abcdef01234567";
    let (a, b) = ("https://example.com/acme/one.git", "https://example.com/acme/two.git");

    let _ = mirror.fill(a, oid, &empty_scratch(&root));
    let _ = mirror.fill(b, oid, &empty_scratch(&root));

    let paths: Vec<String> = server.seen().into_iter().map(|s| s.path).collect();
    assert_eq!(
        paths,
        vec![
            format!("/mirror/{}/{oid}.bundle", repo_hash(a)),
            format!("/mirror/{}/{oid}.bundle", repo_hash(b)),
        ]
    );
    assert_ne!(repo_hash(a), repo_hash(b));
    assert_eq!(
        mirror.bundle_url(a, oid),
        format!("{}/mirror/{}/{oid}.bundle", server.base, repo_hash(a))
    );
    std::fs::remove_dir_all(&root).ok();
}

/// A 404 (any non-200) is a miss: `fill` errs naming the status, and resolve falls back to git.
#[test]
fn a_404_is_a_miss_and_resolve_falls_back_to_git() {
    let root = scratch("404");
    let (remote, _bundle, oid) = repo_with_bundle(&root, "remote", "from git itself");
    let server = Server::start(Answer::Status(404));
    let mirror = HttpBundleMirror::new(&server.base)
        .unwrap()
        .with_bounds(answering_bounds());

    let err = mirror.fill(remote.as_str(), &oid, &empty_scratch(&root)).unwrap_err();
    assert!(err.contains("404"), "the miss names the status: {err}");

    let resolved = resolve(
        remote.as_str(),
        Some(&oid),
        &root.join("cache"),
        &opts(Arc::new(mirror)),
    )
    .expect("git serves what the mirror didn't");
    assert_eq!(resolved.freshness, Freshness::Cloned);
    assert_eq!(
        std::fs::read_to_string(resolved.tree_dir.join("file.txt")).unwrap(),
        "from git itself"
    );
    assert_eq!(server.seen().len(), 2, "asked once directly, once by resolve");
    std::fs::remove_dir_all(&root).ok();
}

/// A server that accepts and never answers: `fill` errs within the total bound, naming it — never a
/// hang.
#[test]
fn a_stalled_server_errs_within_the_total_bound() {
    let root = scratch("stall");
    let server = Server::start(Answer::Stall);
    let mirror = HttpBundleMirror::new(&server.base).unwrap().with_bounds(small_bounds());

    let started = Instant::now();
    let err = mirror
        .fill(
            UNREACHABLE,
            "0123456789abcdef0123456789abcdef01234567",
            &empty_scratch(&root),
        )
        .unwrap_err();
    let took = started.elapsed();

    assert!(took < Duration::from_secs(5), "took {took:?}; the bound is 1.5s");
    assert!(
        took >= Duration::from_millis(1400),
        "gave up before the bound: {took:?}"
    );
    assert!(err.contains("no complete answer within"), "names the bound: {err}");
    std::fs::remove_dir_all(&root).ok();
}

/// A bundle past the byte ceiling errs naming it — declared up front, or streamed without a length.
#[test]
fn a_bundle_past_the_ceiling_errs_naming_it() {
    let root = scratch("ceiling");
    for answer in [Answer::DeclareLength(10 * 1024 * 1024), Answer::Stream(1024 * 1024)] {
        let server = Server::start(answer);
        let mirror = HttpBundleMirror::new(&server.base)
            .unwrap()
            .with_bounds(answering_bounds());
        let started = Instant::now();
        let err = mirror
            .fill(
                UNREACHABLE,
                "0123456789abcdef0123456789abcdef01234567",
                &empty_scratch(&root),
            )
            .unwrap_err();
        assert!(err.contains("past its 64 KiB ceiling"), "names the ceiling: {err}");
        // Well inside the 30 s total: it stopped at the ceiling, never by waiting out the bound.
        assert!(started.elapsed() < Duration::from_secs(20));
    }
    std::fs::remove_dir_all(&root).ok();
}

/// A host that never accepts the connection: `fill` errs within the connect bound (or sooner, when
/// the network refuses outright) — never waits out the total bound, never hangs.
#[test]
fn an_unconnectable_host_errs_within_the_connect_bound() {
    let root = scratch("connect");
    // TEST-NET-1 (RFC 5737): reserved for documentation, never routed to a real host.
    let mirror = HttpBundleMirror::new("http://192.0.2.1:9")
        .unwrap()
        .with_bounds(BundleMirrorBounds {
            connect: Duration::from_millis(300),
            total: Duration::from_secs(30),
            max_bytes: 1024,
        });
    let started = Instant::now();
    let err = mirror
        .fill(
            UNREACHABLE,
            "0123456789abcdef0123456789abcdef01234567",
            &empty_scratch(&root),
        )
        .unwrap_err();
    let took = started.elapsed();
    assert!(
        took < Duration::from_secs(5),
        "took {took:?}; the connect bound is 300ms"
    );
    assert!(err.starts_with("bundle mirror:"), "{err}");
    if took >= Duration::from_millis(300) {
        assert!(err.contains("no connection within"), "names the connect bound: {err}");
    }
    std::fs::remove_dir_all(&root).ok();
}

/// A plain GET: no Authorization, no Cookie, no Proxy-Authorization — and a base URL carrying
/// credentials is refused outright.
#[test]
fn the_request_carries_no_credentials() {
    let root = scratch("creds");
    let server = Server::start(Answer::Status(404));
    let mirror = HttpBundleMirror::new(&server.base)
        .unwrap()
        .with_bounds(answering_bounds());
    let _ = mirror.fill(
        UNREACHABLE,
        "0123456789abcdef0123456789abcdef01234567",
        &empty_scratch(&root),
    );

    let seen = server.seen();
    assert_eq!(seen.len(), 1);
    for (name, value) in &seen[0].headers {
        assert!(
            !matches!(name.as_str(), "authorization" | "cookie" | "proxy-authorization"),
            "sent a credential header {name}: {value}"
        );
    }
    for base in [
        "http://user:secret@127.0.0.1:1",
        "http://token@127.0.0.1:1",
        "ftp://127.0.0.1/x",
        "not a url",
    ] {
        assert!(HttpBundleMirror::new(base).is_err(), "accepted {base}");
    }
    std::fs::remove_dir_all(&root).ok();
}

/// Redirects are never followed: a 302 — even to a server holding the right bundle — is a miss.
#[test]
fn a_redirect_is_a_miss_and_never_followed() {
    let root = scratch("redirect");
    let (_repo, bundle, oid) = repo_with_bundle(&root, "pinned", "behind a redirect");
    let target = Server::start(Answer::Serve(bundle));
    let redirector = Server::start(Answer::Redirect(format!("{}/elsewhere.bundle", target.base)));
    let mirror = HttpBundleMirror::new(&redirector.base)
        .unwrap()
        .with_bounds(answering_bounds());

    let err = mirror.fill(UNREACHABLE, &oid, &empty_scratch(&root)).unwrap_err();

    assert!(err.contains("302"), "the miss names the status: {err}");
    assert_eq!(redirector.seen().len(), 1);
    assert!(target.seen().is_empty(), "the redirect was followed");
    std::fs::remove_dir_all(&root).ok();
}

/// A served bundle that holds a DIFFERENT commit is just a miss: the crate's verify rejects it and
/// resolve falls back to git.
#[test]
fn a_bundle_of_another_commit_is_a_miss() {
    let root = scratch("other");
    let (remote, _b, wanted) = repo_with_bundle(&root, "remote", "the real content");
    let (_other, other_bundle, _other_oid) = repo_with_bundle(&root, "other", "an impostor");
    let server = Server::start(Answer::Serve(other_bundle));
    let mirror = HttpBundleMirror::new(&server.base)
        .unwrap()
        .with_bounds(answering_bounds());

    let resolved = resolve(
        remote.as_str(),
        Some(&wanted),
        &root.join("cache"),
        &opts(Arc::new(mirror)),
    )
    .expect("git serves the real commit");
    assert_eq!(resolved.freshness, Freshness::Cloned);
    assert_eq!(
        std::fs::read_to_string(resolved.tree_dir.join("file.txt")).unwrap(),
        "the real content"
    );
    assert_eq!(server.seen().len(), 1, "the mirror was asked first");
    std::fs::remove_dir_all(&root).ok();
}
