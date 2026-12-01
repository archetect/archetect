//! An open [`MirrorSource`]: a **bundle mirror** read over HTTP(S), configured by a base URL.
//!
//! For a commit the git cache doesn't hold — a pinned commit, or the commit `ls-remote` names for
//! a branch or tag (the peeled commit of an annotated tag) — the mirror is asked for
//! `<base>/<repo_hash(url)>/<oid>.bundle` — keyed by the same hash that names the cache's
//! `sources/<hash>/`, so two repos never share a path. A 200 is saved inside the scratch repo the
//! cache hands over and `git fetch <bundle> <oid>` pulls the commit in. Anything else is a miss
//! (`Err`), and the cache takes its ordinary git path.
//!
//! Trust stays with git: the cache verifies BY OID whatever the bundle put in the scratch repo, so
//! a bundle holding some other commit is just another miss. This module only has to be bounded
//! and uncredentialed:
//!
//! - **Bounded.** A connect bound, a total bound over the whole exchange (connect, headers and
//!   body), and a byte ceiling on the bundle. Past any of them, `fill` errs naming which bound.
//! - **No credentials.** A plain GET: no `Authorization`, no cookies, no proxy auth, and a base
//!   URL carrying userinfo is refused when the mirror is built. Proxy environment variables are
//!   not consulted.
//! - **No redirects.** A 3xx is a miss like any other non-200. Following one would let the mirror
//!   send the request somewhere the operator never configured; a mirror is a static path layout,
//!   so it has no use for redirects.

use std::io::Write;
use std::process::Command;
use std::time::{Duration, Instant};

use archetect_git_cache::{repo_hash, MirrorSource};
use camino::{Utf8Path, Utf8PathBuf};
use http_body_util::{BodyExt, Empty};
use hyper::body::Bytes;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use log::debug;

/// The limits on one bundle download.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BundleMirrorBounds {
    /// How long establishing the connection (TCP, and TLS for `https`) may take.
    pub connect: Duration,
    /// How long the whole exchange may take, from the first connect attempt to the last byte.
    pub total: Duration,
    /// The largest bundle accepted, in bytes — checked against `Content-Length` up front and
    /// against the bytes actually received.
    pub max_bytes: u64,
}

impl Default for BundleMirrorBounds {
    /// 5 s to connect, 60 s in all, 256 MiB at most.
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(5),
            total: Duration::from_secs(60),
            max_bytes: 256 * 1024 * 1024,
        }
    }
}

/// A bundle mirror at a base URL. See the module docs.
#[derive(Clone, Debug)]
pub struct HttpBundleMirror {
    /// `http(s)://host[:port][/path]`, no trailing slash, never with userinfo.
    base: String,
    bounds: BundleMirrorBounds,
}

impl HttpBundleMirror {
    /// A mirror at `base` with the default bounds. Refuses anything but an `http`/`https` URL
    /// with a host, and any URL carrying credentials, a query or a fragment.
    pub fn new(base: &str) -> Result<Self, String> {
        let parsed = url::Url::parse(base).map_err(|e| format!("bundle mirror: not a URL ({e})"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(format!(
                "bundle mirror: the URL must be http or https, not `{}`",
                parsed.scheme()
            ));
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            // Never echo the URL: it carries the credential.
            return Err("bundle mirror: the URL must not carry credentials".to_string());
        }
        if parsed.host().is_none() {
            return Err("bundle mirror: the URL has no host".to_string());
        }
        if parsed.query().is_some() || parsed.fragment().is_some() {
            return Err("bundle mirror: the URL must not carry a query or a fragment".to_string());
        }
        Ok(Self {
            base: parsed.as_str().trim_end_matches('/').to_string(),
            bounds: BundleMirrorBounds::default(),
        })
    }

    pub fn with_bounds(mut self, bounds: BundleMirrorBounds) -> Self {
        self.bounds = bounds;
        self
    }

    pub fn bounds(&self) -> BundleMirrorBounds {
        self.bounds
    }

    /// Where the bundle of `oid` from repo `url` lives: `<base>/<repo_hash(url)>/<oid>.bundle`.
    pub fn bundle_url(&self, url: &str, oid: &str) -> String {
        format!("{}/{}/{oid}.bundle", self.base, repo_hash(url))
    }
}

impl MirrorSource for HttpBundleMirror {
    fn fill(&self, url: &str, oid: &str, scratch_dir: &Utf8Path) -> Result<(), String> {
        if oid.len() != 40 || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("bundle mirror: `{oid}` is not a full commit id"));
        }
        let target = self.bundle_url(url, oid);
        let file = scratch_dir.join("archetect-bundle-mirror.bundle");
        debug!("bundle mirror: GET {target}");
        download_bounded(&target, &file, self.bounds)?;
        let fetched = fetch_bundle(&file, oid, scratch_dir);
        let _ = std::fs::remove_file(file.as_std_path());
        fetched
    }
}

/// Download `target` into `file` within `bounds`. The HTTP client is async; it runs on its own
/// thread with its own single-threaded runtime, so `fill` is callable from anywhere — including
/// from inside another tokio runtime (the server resolves sources on its request paths).
fn download_bounded(target: &str, file: &Utf8Path, bounds: BundleMirrorBounds) -> Result<(), String> {
    let (target, file) = (target.to_string(), file.to_path_buf());
    std::thread::Builder::new()
        .name("bundle-mirror".to_string())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("bundle mirror: no runtime: {e}"))?;
            runtime.block_on(async {
                match tokio::time::timeout(bounds.total, download(&target, &file, bounds)).await {
                    Ok(result) => result,
                    Err(_) => Err(format!(
                        "bundle mirror: no complete answer within {} from {target}",
                        human_duration(bounds.total)
                    )),
                }
            })
        })
        .map_err(|e| format!("bundle mirror: could not start the download: {e}"))?
        .join()
        .map_err(|_| "bundle mirror: the download panicked".to_string())?
}

async fn download(target: &str, file: &Utf8PathBuf, bounds: BundleMirrorBounds) -> Result<(), String> {
    let mut http = HttpConnector::new();
    http.enforce_http(false);
    http.set_connect_timeout(Some(bounds.connect));
    let connector = hyper_rustls::HttpsConnectorBuilder::new()
        .with_native_roots()
        .map_err(|e| format!("bundle mirror: no TLS roots: {e}"))?
        .https_or_http()
        .enable_http1()
        .wrap_connector(http);
    let client: Client<_, Empty<Bytes>> = Client::builder(TokioExecutor::new())
        .pool_max_idle_per_host(0)
        .build(connector);

    let uri: hyper::Uri = target
        .parse()
        .map_err(|e| format!("bundle mirror: bad request URL {target}: {e}"))?;
    let request = hyper::Request::get(uri)
        .header(hyper::header::USER_AGENT, "archetect-bundle-mirror")
        .body(Empty::new())
        .map_err(|e| format!("bundle mirror: {e}"))?;

    let started = Instant::now();
    let response = client.request(request).await.map_err(|e| {
        if e.is_connect() && started.elapsed() >= bounds.connect {
            format!(
                "bundle mirror: no connection within {} to {target}",
                human_duration(bounds.connect)
            )
        } else {
            format!("bundle mirror: {target}: {e}")
        }
    })?;
    let status = response.status();
    if status != hyper::StatusCode::OK {
        return Err(format!("bundle mirror: {target} answered {status}"));
    }
    let ceiling = || {
        format!(
            "bundle mirror: past its {} ceiling at {target}",
            human_bytes(bounds.max_bytes)
        )
    };
    let declared = response
        .headers()
        .get(hyper::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|len| len > bounds.max_bytes) {
        return Err(ceiling());
    }

    let mut out = std::fs::File::create(file.as_std_path()).map_err(|e| format!("bundle mirror: {file}: {e}"))?;
    let mut body = response.into_body();
    let mut received: u64 = 0;
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|e| format!("bundle mirror: {target}: {e}"))?;
        if let Ok(data) = frame.into_data() {
            received += data.len() as u64;
            if received > bounds.max_bytes {
                return Err(ceiling());
            }
            out.write_all(&data)
                .map_err(|e| format!("bundle mirror: {file}: {e}"))?;
        }
    }
    out.flush().map_err(|e| format!("bundle mirror: {file}: {e}"))?;
    Ok(())
}

/// `git fetch <bundle> <oid>` into the scratch repo. Local and bounded by the bundle's size, which
/// the ceiling already capped.
fn fetch_bundle(bundle: &Utf8Path, oid: &str, scratch_dir: &Utf8Path) -> Result<(), String> {
    let output = Command::new("git")
        .args([
            "--git-dir",
            scratch_dir.as_str(),
            "fetch",
            "--quiet",
            "--no-tags",
            bundle.as_str(),
            oid,
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map_err(|e| format!("bundle mirror: `git` could not run: {e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "bundle mirror: the bundle did not yield {oid}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

fn human_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    if bytes >= MIB && bytes.is_multiple_of(MIB) {
        format!("{} MiB", bytes / MIB)
    } else if bytes >= KIB && bytes.is_multiple_of(KIB) {
        format!("{} KiB", bytes / KIB)
    } else {
        format!("{bytes} bytes")
    }
}

fn human_duration(d: Duration) -> String {
    if d.subsec_millis() == 0 {
        format!("{}s", d.as_secs())
    } else {
        format!("{}ms", d.as_millis())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_and_durations_read_as_written() {
        assert_eq!(human_bytes(256 * 1024 * 1024), "256 MiB");
        assert_eq!(human_bytes(64 * 1024), "64 KiB");
        assert_eq!(human_bytes(1000), "1000 bytes");
        assert_eq!(human_duration(Duration::from_secs(60)), "60s");
        assert_eq!(human_duration(Duration::from_millis(1500)), "1500ms");
    }

    #[test]
    fn the_base_is_normalized_without_a_trailing_slash() {
        let m = HttpBundleMirror::new("https://mirror.example.com/bundles/").unwrap();
        let oid = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(
            m.bundle_url("https://github.com/acme/x.git", oid),
            format!(
                "https://mirror.example.com/bundles/{}/{oid}.bundle",
                repo_hash("https://github.com/acme/x.git")
            )
        );
        assert_eq!(m.bounds(), BundleMirrorBounds::default());
    }
}
