use anyhow::{bail, Context, Result};
/// Local HTTP proxy that pre-decrypts CENC segments for mpv.
///
/// ## URL scheme
/// * `GET /manifest.mpd` → returns the rewritten DASH MPD
/// * `GET /cdn/https/HOST/PATH?QUERY` → fetches `https://HOST/PATH?QUERY` from CDN,
///   CENC-decrypts if encrypted, returns plain fMP4
/// * `GET /cdn/http/HOST/PATH?QUERY` → same for plain-HTTP CDN URLs
///
/// The MPD is rewritten so every `https://HOST/...` CDN URL becomes
/// `/cdn/https/HOST/...` and `ContentProtection` elements are stripped.
use frenchetv_core::redact;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

use super::cdm::CdmHandle;
use super::fmp4::{self, InitInfo};

/// DIAGNOSTIC (audio-loop investigation): dumps every audio init/media segment
/// (both CDN-encrypted and decrypted forms) to a private per-run directory, so
/// they can be concatenated and decoded offline with `ffmpeg`/`ffprobe` —
/// isolating whether corruption is baked into the decrypted bytes themselves,
/// independent of mpv, the network, or playback timing entirely. Opt-in only
/// (`FRENCHETV_DUMP_SEGMENT=1`); files carry no auth tokens (media bytes only)
/// but still go under the user's home dir, created 0700, not `/tmp`.
fn dump_segment_diagnostic(kind: &str, cdn_path: &str, raw: &[u8], rebuilt: &[u8]) {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    static DIR_READY: std::sync::Once = std::sync::Once::new();

    let Some(dir) = dirs::home_dir().map(|h| h.join("frenchetv-audio-dump")) else {
        return;
    };
    DIR_READY.call_once(|| {
        if std::fs::create_dir_all(&dir).is_ok() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
            }
        }
    });

    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let stem = cdn_path.rsplit('/').next().unwrap_or(cdn_path);
    let stem: String = stem
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '.' || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let base = dir.join(format!("{seq:05}_{kind}_{stem}"));
    let _ = std::fs::write(base.with_extension("raw.mp4"), raw);
    let _ = std::fs::write(base.with_extension("dec.mp4"), rebuilt);
}

// ─── Public API ───────────────────────────────────────────────────────────────

/// A running DRM proxy.  Drop to stop: closes the listener and every open
/// connection, so a demuxer still reading from it ends by itself.
pub struct DrmProxy {
    /// URL to pass to mpv: `http://127.0.0.1:PORT/manifest.mpd`
    pub mpd_url: String,
    _task: tokio::task::JoinHandle<()>,
}

impl Drop for DrmProxy {
    fn drop(&mut self) {
        self._task.abort();
    }
}

/// Start the DRM proxy.
///
/// * `cdm` — initialised CDM with keys already loaded.
/// * `mpd_text` — the (potentially already fetched) raw DASH MPD XML text.
/// * `mpd_base_url` — absolute URL from which the MPD was fetched, used to
///   resolve relative segment template paths.
/// * `cdn_headers` — headers to send to the CDN on every segment request.
/// * `init_info` — CENC parameters from the init segment (may be None until
///   the init segment is first fetched through the proxy).
pub async fn start(
    cdm: Arc<Mutex<CdmHandle>>,
    mpd_text: String,
    mpd_base_url: String,
    cdn_headers: Vec<(String, String)>,
    // The reqwest client that was used to fetch the MPD.  Must be the *same*
    // instance so that any Broadpeak session cookies set by the CDN during the
    // manifest request are present in its cookie jar and automatically included
    // in subsequent segment requests.
    cdn_client: reqwest::Client,
) -> Result<DrmProxy> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .context("DRM proxy: bind")?;
    let addr = listener.local_addr()?;
    let port = addr.port();

    // Extract encryption scheme from MPD BEFORE stripping ContentProtection elements.
    // Orange DASH MPD uses value="cenc" or value="cbcs" on ContentProtection.
    let mpd_scheme = extract_mpd_scheme(&mpd_text);
    tracing::info!(
        "DRM proxy: MPD encryption scheme={} ({})",
        mpd_scheme,
        if mpd_scheme == 2 {
            "CBCS/AES-CBC"
        } else {
            "CENC/AES-CTR"
        }
    );

    // Established once per representation (audio and video) from the first
    // manifest that lists it, then reused (and validated) on every subsequent
    // refresh — see `number_mappings` field doc. Created here, before `ProxyState` exists,
    // so the very first `rewrite_mpd` call (below) can populate it and later
    // refreshes in `fetch_live_mpd` keep extending the same store.
    let number_mappings: NumberMappings = Mutex::new(HashMap::new());

    // Build initial MPD as a fallback (used if the first CDN refresh fails).
    let (mpd_fallback, initial_hosts) =
        rewrite_mpd(&mpd_text, &mpd_base_url, port, &number_mappings);
    tracing::info!(
        "DRM proxy initial MPD: {} bytes, hosts={:?}",
        mpd_fallback.len(),
        initial_hosts
    );

    // The proxy forwards CDN auth headers (incl. the operator session cookie) on
    // every /cdn/<scheme>/<host>/<path> request. Since scheme+host come straight
    // from the request path, restrict them to CDN hosts the MPD itself actually
    // references — otherwise a local process, or a page in the user's browser
    // guessing this ephemeral port, could make the app leak the live session
    // cookie to an arbitrary attacker-controlled host.
    //
    // This is a *set*, not a single host: Orange is fronted by Broadpeak, whose
    // manifests carry multiple <BaseURL serviceLocation="..."> entries for
    // multi-CDN failover (see resolve_relative_base_urls below) — a single-host
    // allowlist would 502 every segment mpv pulls from the second CDN. It's
    // rebuilt from scratch on every `fetch_live_mpd` refresh (not just seeded
    // once here) so it tracks whatever the CDN's current manifest actually
    // serves, redirects included. Scheme is part of the key too, so a request
    // for a host the manifest only ever used over https can't be replayed as
    // plain http to leak the cookie in cleartext.
    let allowed_hosts = Mutex::new(initial_hosts);

    let state = Arc::new(ProxyState {
        cdm,
        mpd_fallback,
        mpd_cdn_url: mpd_base_url.clone(),
        proxy_port: port,
        cdn_headers,
        init_info: Mutex::new(None),
        client: cdn_client,
        mpd_scheme,
        mpd_cache: Mutex::new(None),
        allowed_hosts,
        segment_cache: Mutex::new(HashMap::new()),
        number_mappings,
    });

    let task = tokio::spawn(serve(listener, move |stream| {
        let state = Arc::clone(&state);
        async move {
            if let Err(e) = handle_connection(stream, state).await {
                tracing::warn!("DRM proxy connection error: {:#}", e);
            }
        }
    }));

    let mpd_url = format!("http://127.0.0.1:{}/manifest.mpd", port);
    tracing::info!("DRM proxy started on port {}", port);
    Ok(DrmProxy {
        mpd_url,
        _task: task,
    })
}

// ─── Proxy internals ──────────────────────────────────────────────────────────

/// Accept connections until aborted. The connections belong to this future, so
/// aborting it closes them too.
async fn serve<F, Fut>(listener: TcpListener, handle: F)
where
    F: Fn(TcpStream) -> Fut,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let mut connections = tokio::task::JoinSet::new();
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                while connections.try_join_next().is_some() {}
                connections.spawn(handle(stream));
            }
            Err(e) => {
                tracing::error!("DRM proxy accept error: {}", e);
                break;
            }
        }
    }
}

struct ProxyState {
    cdm: Arc<Mutex<CdmHandle>>,
    /// Cached rewritten MPD from initial fetch — used as fallback if CDN refresh fails.
    mpd_fallback: String,
    /// CDN URL to re-fetch when the cache expires.
    mpd_cdn_url: String,
    proxy_port: u16,
    cdn_headers: Vec<(String, String)>,
    init_info: Mutex<Option<InitInfo>>,
    client: reqwest::Client,
    /// Encryption scheme extracted from the original MPD's `ContentProtection value` attribute
    /// before stripping.  Used as `scheme_hint` when parsing CMAF-style init segments that have
    /// no `sinf/schm` box.  1 = CENC (AES-128-CTR), 2 = CBCS (AES-128-CBC).
    mpd_scheme: u32,
    /// Short-lived MPD cache: (fetch_time, rewritten_mpd).
    ///
    /// mpv polls `/manifest.mpd` far more often than `minimumUpdatePeriod` (2 s).
    /// Without caching, each poll re-fetches from CDN and returns a slightly
    /// different SegmentTimeline.  mpv recalculates its live-edge position on every
    /// change, producing the audio jitter / backward-replay symptom.
    /// Serving the same rewritten MPD for 2 s stabilises the timeline.
    mpd_cache: Mutex<Option<(std::time::Instant, String)>>,
    /// `"scheme://host"` entries the most recently (re)written manifest actually
    /// referenced. Only requests matching one of these may receive `cdn_headers`
    /// (session cookie, auth tokens) — see `start()`. Rebuilt on every
    /// `fetch_live_mpd` refresh, since the manifest can list multiple CDN hosts
    /// (multi-CDN failover) or redirect to a new one between refreshes.
    allowed_hosts: Mutex<HashSet<String>>,
    /// Short-TTL cache of already-decrypted segment bytes, keyed by `cdn_path`
    /// (the full `/cdn/...` request path, so distinct segments never collide).
    ///
    /// Cuts redundant CDN fetches + CENC decrypts when the same segment path
    /// is requested more than once. Originally added on a theory that this
    /// alone explained the "audio loop" bug; it doesn't — see
    /// `number_mappings` below for the actual root cause — but repeat
    /// requests for the same path are still real (mpv's dash demuxer retries
    /// while it's stuck) and this keeps every repeat past the first cheap.
    segment_cache: SegmentCache,
    /// Per-representation (audio and video) `$Number$`→`$Time$` mapping,
    /// keyed by representation id. See `derive_and_rewrite_number_mappings`
    /// for why this exists: ffmpeg's dash demuxer reliably desyncs on a live
    /// manifest's refreshed `<SegmentTimeline>`, reproduced independent of
    /// this proxy in `tools/dash-demuxer-repro/`. Persists across
    /// `fetch_live_mpd` refreshes — `duration`/`media_pattern` are
    /// established once per representation from the first manifest that
    /// lists it, then held fixed; the `$Number$`→`$Time$` anchor itself is
    /// established lazily from whatever number ffmpeg's dash demuxer
    /// actually requests (see `NumberMapping::resolve_url`).
    number_mappings: NumberMappings,
}

/// `cdn_path -> (cached_at, decrypted_bytes)`.
type SegmentCache = Mutex<HashMap<String, (std::time::Instant, Arc<Vec<u8>>)>>;

/// How long a decrypted segment stays cached. Deliberately short: live
/// segments are only ever requested within a few seconds of "now" anyway, so
/// this only needs to outlive the tight retry bursts it's meant to absorb,
/// not become a general segment store. Also bounds memory — combined with the
/// retention this implies (at most a handful of seconds of segments across
/// all representations), this stays far under any concerning footprint
/// without needing a separate byte-size cap.
const SEGMENT_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(5);

/// Returns cached bytes for `cdn_path` if present and still fresh. Prunes
/// expired entries on every call so the map can't grow unbounded.
fn segment_cache_get(cache: &SegmentCache, cdn_path: &str) -> Option<Arc<Vec<u8>>> {
    let mut cache = cache.lock().unwrap();
    let now = std::time::Instant::now();
    cache.retain(|_, (cached_at, _)| now.duration_since(*cached_at) < SEGMENT_CACHE_TTL);
    cache.get(cdn_path).map(|(_, data)| Arc::clone(data))
}

fn segment_cache_put(cache: &SegmentCache, cdn_path: &str, data: Arc<Vec<u8>>) {
    cache
        .lock()
        .unwrap()
        .insert(cdn_path.to_string(), (std::time::Instant::now(), data));
}

/// Handles every request on one TCP connection, keeping it open (HTTP/1.1
/// keep-alive) instead of closing after each response.
///
/// mpv's DASH demuxer polls this proxy at up to several hundred requests/sec
/// near the live edge (see investigation history around the "audio loop"
/// fix). The previous `Connection: close` meant every one of those polls
/// paid for a fresh TCP handshake + teardown — real syscall/allocation
/// overhead competing for CPU with mpv's own demux/decode threads in the
/// same process. Reusing the connection removes that overhead entirely.
async fn handle_connection(stream: TcpStream, state: Arc<ProxyState>) -> Result<()> {
    let mut reader = BufReader::new(stream);
    loop {
        let mut request_line = String::new();
        let n = reader
            .read_line(&mut request_line)
            .await
            .context("read request line")?;
        if n == 0 {
            // Client closed the connection — not an error.
            return Ok(());
        }

        // Parse: "GET /path HTTP/1.1\r\n"
        let parts: Vec<&str> = request_line.trim().splitn(3, ' ').collect();
        if parts.len() < 2 {
            bail!("malformed request");
        }
        let path = parts[1].to_string();

        // Drain headers (we don't need them)
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).await?;
            if line == "\r\n" || line == "\n" || line.is_empty() {
                break;
            }
        }

        tracing::debug!(
            "DRM proxy request: {}",
            request_label(&path, &state.number_mappings)
        );
        let (status, content_type, body) = dispatch(&path, &state).await;
        if status != "200 OK" {
            tracing::warn!(
                "DRM proxy {} → {}",
                request_label(&path, &state.number_mappings),
                status
            );
        }

        // One write_all for headers+body instead of two — halves the syscalls
        // per response on top of the connection reuse above.
        let headers = format!(
            "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
            status,
            content_type,
            body.len()
        );
        let mut response = Vec::with_capacity(headers.len() + body.len());
        response.extend_from_slice(headers.as_bytes());
        response.extend_from_slice(&body);
        // `BufReader<TcpStream>` forwards `AsyncWrite` straight to the
        // underlying socket, so this can write directly without splitting
        // the stream or re-wrapping it in a `BufWriter` per request.
        reader.write_all(&response).await?;
        reader.flush().await?;
    }
}

/// What to log of a request path, which for `/cdn/` holds a signed URL.
fn request_label(path: &str, mappings: &NumberMappings) -> String {
    let path = path.split('?').next().unwrap_or_default();
    if path == "/manifest.mpd" {
        return "manifest".to_owned();
    }
    if let Some(cdn_path) = path.strip_prefix("/cdn/") {
        return cdn_path_to_url(cdn_path)
            .map(|url| segment_label(&url, mappings))
            .unwrap_or_else(|_| "malformed /cdn/ request".to_owned());
    }
    let numbered = path
        .strip_prefix("/cdnnum/")
        .and_then(|rest| rest.split_once('/'))
        .and_then(|(repid, number)| Some((repid, number.parse::<u64>().ok()?)))
        .filter(|(repid, _)| mappings.lock().unwrap().contains_key(*repid));
    match numbered {
        Some((repid, number)) => format!("{repid} number={number}"),
        None => "unknown route".to_owned(),
    }
}

/// What to log of a signed segment URL: its host, its representation when the
/// manifest declares it, and its time (or number).
fn segment_label(url: &str, mappings: &NumberMappings) -> String {
    // The query goes first: a token in it can contain `/`.
    let path = url.split(['?', '#']).next().unwrap_or_default();
    let file = path.rsplit('/').next().unwrap_or_default();
    let mappings = mappings.lock().unwrap();
    let repid = mappings
        .keys()
        .filter(|id| file.contains(id.as_str()))
        .max_by_key(|id| id.len())
        .map_or("?", String::as_str);
    let segment = file
        .rsplit_once('.')
        .and_then(|(stem, _)| stem.rsplit_once('-'))
        .and_then(|(_, t)| t.parse::<u64>().ok())
        .map_or("?".to_owned(), |t| t.to_string());
    format!("{} {repid} segment={segment}", redact::url(url))
}

async fn dispatch(
    path: &str,
    state: &Arc<ProxyState>,
) -> (&'static str, &'static str, Arc<Vec<u8>>) {
    if path == "/manifest.mpd" || path.starts_with("/manifest.mpd?") {
        // Re-fetch from CDN every time so the SegmentTimeline stays current.
        // A live DASH stream has minimumUpdatePeriod="PT2S" and timeShiftBufferDepth="PT30S";
        // serving a stale MPD causes mpv to request already-expired segment timestamps → CDN 400.
        let mpd = fetch_live_mpd(state).await;
        return ("200 OK", "application/dash+xml", Arc::new(mpd.into_bytes()));
    }

    // `/cdnnum/<repid>/<number>` — the $Number$-based addressing (see
    // `derive_and_rewrite_number_mappings`) translates back to a real
    // `/cdn/...`-shaped path here, then joins the exact same cache/fetch/
    // decrypt path below as any other segment request. `delay` throttles
    // requests that run ahead of the live edge — see
    // `NumberMapping::resolve_url`.
    let cdn_path = match path.strip_prefix("/cdnnum/") {
        Some(rest) => resolve_number_route(rest, state).await,
        None => path.strip_prefix("/cdn/").map(str::to_owned),
    };

    if let Some(cdn_path) = cdn_path.as_deref() {
        if let Some(cached) = segment_cache_get(&state.segment_cache, cdn_path) {
            return ("200 OK", "video/mp4", cached);
        }
        match fetch_and_decrypt(cdn_path, state).await {
            Ok(data) => {
                let data = Arc::new(data);
                segment_cache_put(&state.segment_cache, cdn_path, Arc::clone(&data));
                return ("200 OK", "video/mp4", data);
            }
            Err(e) => {
                tracing::error!(
                    "DRM proxy segment error for {} ({}): {:#}",
                    request_label(path, &state.number_mappings),
                    request_label(&format!("/cdn/{cdn_path}"), &state.number_mappings),
                    e
                );
                return (
                    "502 Bad Gateway",
                    "text/plain",
                    Arc::new(e.to_string().into_bytes()),
                );
            }
        }
    }

    (
        "404 Not Found",
        "text/plain",
        Arc::new(b"not found".to_vec()),
    )
}

/// How long the CDN may send nothing before a download is started over. mpv
/// holds about 5 s of video: waiting out the client's own 30 s timeout froze the
/// picture for 25 s (TF1, 2027-01-01).
const CDN_STALL: std::time::Duration = std::time::Duration::from_secs(2);

/// A CDN response, body included.
struct Download {
    status: reqwest::StatusCode,
    headers: reqwest::header::HeaderMap,
    url: url::Url,
    body: Vec<u8>,
}

/// Downloads from the CDN, starting over on a new connection when it goes silent
/// for `stall` or fails. A slow download that keeps moving is left alone. The
/// last attempt has only the client's own timeout, so a CDN that is slow to
/// answer every time still works.
async fn download(req: reqwest::RequestBuilder, stall: std::time::Duration) -> Result<Download> {
    const RETRIES: u32 = 2;
    for attempt in 1..=RETRIES {
        let req = req.try_clone().context("request cannot be repeated")?;
        match download_once(req, Some(stall)).await {
            Ok(done) => return Ok(done),
            Err(e) => tracing::warn!("DRM proxy: download failed ({e:#}), retry {attempt}"),
        }
    }
    download_once(req, None).await
}

async fn download_once(
    req: reqwest::RequestBuilder,
    stall: Option<std::time::Duration>,
) -> Result<Download> {
    // `without_url`: CDN URLs are signed, and these errors are logged.
    let mut resp = or_stall(stall, req.send())
        .await?
        .map_err(reqwest::Error::without_url)?;
    let mut body = Vec::new();
    while let Some(chunk) = or_stall(stall, resp.chunk())
        .await?
        .map_err(reqwest::Error::without_url)?
    {
        body.extend_from_slice(&chunk);
    }
    Ok(Download {
        status: resp.status(),
        headers: resp.headers().clone(),
        url: resp.url().clone(),
        body,
    })
}

async fn or_stall<F: std::future::Future>(
    stall: Option<std::time::Duration>,
    step: F,
) -> Result<F::Output> {
    match stall {
        Some(stall) => tokio::time::timeout(stall, step)
            .await
            .context("the CDN stopped sending"),
        None => Ok(step.await),
    }
}

/// CDN path for a `/cdnnum/` request, once its segment is due.
async fn resolve_number_route(rest: &str, state: &Arc<ProxyState>) -> Option<String> {
    let (_, delay) = number_route_to_cdn_path(rest, &state.number_mappings)?;
    tokio::time::sleep(delay).await;
    if !number_is_listed(rest, &state.number_mappings) {
        // ffmpeg hardly refreshes the manifest while it plays by number, and an
        // ad break since the last one makes the guessed start time wrong.
        fetch_live_mpd(state).await;
    }
    // Again, as a refresh during the wait may have listed the real start.
    number_route_to_cdn_path(rest, &state.number_mappings).map(|(path, _)| path)
}

/// Serve the live MPD, re-fetching from CDN at most once per `MPD_TTL`.
///
/// mpv polls this endpoint much more often than `minimumUpdatePeriod`.
/// Serving the same rewritten MPD for `MPD_TTL` prevents mpv from
/// recalculating its live-edge position on every poll, which was the
/// source of the audio backward-replay / jitter symptom.
const MPD_TTL: std::time::Duration = std::time::Duration::from_secs(2);

async fn fetch_live_mpd(state: &Arc<ProxyState>) -> String {
    // Return cached MPD if still fresh.
    {
        let cache = state.mpd_cache.lock().unwrap();
        if let Some((fetched_at, ref cached)) = *cache {
            if fetched_at.elapsed() < MPD_TTL {
                return cached.clone();
            }
        }
    }

    // Cache expired — fetch a fresh one from CDN.
    let mut req = state.client.get(&state.mpd_cdn_url);
    for (name, value) in &state.cdn_headers {
        req = req.header(name.as_str(), value.as_str());
    }
    let fresh = match download(req, CDN_STALL).await {
        Ok(resp) if resp.status.is_success() => {
            let final_url = resp.url.to_string();
            let text = String::from_utf8_lossy(&resp.body);
            tracing::debug!(
                "DRM proxy: refreshed live MPD ({} bytes from {})",
                text.len(),
                redact::url(&final_url)
            );
            let (rewritten, hosts) =
                rewrite_mpd(&text, &final_url, state.proxy_port, &state.number_mappings);
            // Rebuild (not merge) the allowlist from what this manifest actually
            // references — see `allowed_hosts` field doc for why this must be a
            // set, and why it's rebuilt rather than seeded once.
            *state.allowed_hosts.lock().unwrap() = hosts;
            rewritten
        }
        Ok(resp) => {
            tracing::warn!(
                "DRM proxy: MPD refresh returned {} — using fallback",
                resp.status
            );
            state.mpd_fallback.clone()
        }
        Err(e) => {
            tracing::warn!("DRM proxy: MPD refresh failed ({}), using fallback", e);
            state.mpd_fallback.clone()
        }
    };

    *state.mpd_cache.lock().unwrap() = Some((std::time::Instant::now(), fresh.clone()));
    fresh
}

async fn fetch_and_decrypt(cdn_path: &str, state: &Arc<ProxyState>) -> Result<Vec<u8>> {
    let t0 = std::time::Instant::now();
    // cdn_path is "https/HOST/PATH?QUERY" or "http/HOST/PATH?QUERY"
    let real_url = cdn_path_to_url(cdn_path)?;
    ensure_allowed_host(&real_url, &state.allowed_hosts.lock().unwrap())?;
    let label = segment_label(&real_url, &state.number_mappings);
    // Tell when url-crate normalization changes the URL (encoding changes).
    if let Ok(parsed) = url::Url::parse(&real_url) {
        if parsed.as_str() != real_url {
            tracing::warn!("DRM proxy: URL changed by normalisation for {}", label);
        }
    }

    // Forward the same headers used for the manifest fetch so Orange's CDN layer
    // (cdnfr.orange.fr) can validate the request before routing to Broadpeak.
    // The CDN validates Origin/Referer for CORS, User-Agent for client detection,
    // and the wassup session cookie for authentication — all are required.
    // The shared cookie jar (populated during MPD fetch) also applies automatically.
    tracing::debug!("DRM proxy → CDN: {}", label);
    let mut req = state.client.get(&real_url);
    for (name, value) in &state.cdn_headers {
        req = req.header(name.as_str(), value.as_str());
    }
    let resp = download(req, CDN_STALL).await.context("CDN fetch")?;
    if !resp.status.is_success() {
        // Names only: values can be cookies or signed redirect targets.
        let header_names: Vec<&str> = resp.headers.keys().map(|k| k.as_str()).collect();
        tracing::info!("DRM proxy CDN error headers: {:?}", header_names);
        tracing::info!(
            "DRM proxy CDN error body: {}",
            redact::body(&String::from_utf8_lossy(&resp.body))
        );
        bail!("CDN returned {}", resp.status);
    }
    let data = resp.body;

    // Detect whether this is an init segment or media segment by checking for moof.
    let is_media = fmp4::find_box(&data, b"moof").is_some();

    // DIAGNOSTIC (audio-loop investigation): `rebuild_segment` assumes exactly
    // one moof+mdat pair per segment. If a segment actually carries more than
    // one (multi-fragment/chunked CMAF), everything past the first mdat is
    // currently passed through untouched — still encrypted — by `rebuild_segment`.
    // Count top-level moof boxes to check whether that assumption holds here.
    if is_media {
        let moof_count = fmp4::boxes(&data).filter(|b| &b.fourcc == b"moof").count();
        let mdat_count = fmp4::boxes(&data).filter(|b| &b.fourcc == b"mdat").count();
        if moof_count != 1 || mdat_count != 1 {
            tracing::warn!(
                "DRM proxy: segment has {} moof / {} mdat boxes (expected 1/1) {}",
                moof_count,
                mdat_count,
                label
            );
        }
    }

    if !is_media {
        // Init segment — extract CENC info, rewrite encv→avc1, return.
        match fmp4::parse_init_segment(&data, state.mpd_scheme) {
            Ok(Some(info)) => {
                tracing::info!(
                    "DRM proxy: init segment parsed ok (scheme={}, iv_size={}, kid={})",
                    if info.encryption_scheme == 2 {
                        "CBCS"
                    } else {
                        "CENC"
                    },
                    info.default_iv_size,
                    info.default_kid
                        .iter()
                        .map(|b| format!("{:02x}", b))
                        .collect::<String>()
                );
                *state.init_info.lock().unwrap() = Some(info);
            }
            Ok(None) => {
                tracing::warn!("DRM proxy: init segment has no tenc box — init_info stays None")
            }
            Err(e) => tracing::warn!("DRM proxy: init segment parse failed: {:#}", e),
        }
        let plain_init = fmp4::strip_encryption_from_init(&data);
        // Diagnostic: verify encv→avc1 transform and avcC presence.
        let has_encv = fmp4::find_box_in_init(&plain_init, b"encv").is_some();
        let has_avc1 = fmp4::find_box_in_init(&plain_init, b"avc1").is_some();
        let has_avcc = fmp4::find_box_in_init(&plain_init, b"avcC").is_some();
        tracing::info!(
            "DRM proxy: init stripped ({} → {} bytes) encv={} avc1={} avcC={}",
            data.len(),
            plain_init.len(),
            has_encv,
            has_avc1,
            has_avcc
        );
        if std::env::var_os("FRENCHETV_DUMP_SEGMENT").is_some() && cdn_path.contains("-audio") {
            dump_segment_diagnostic("init", cdn_path, &data, &plain_init);
        }
        return Ok(plain_init);
    }

    // Media segment — ensure init_info is populated before decrypting.
    if state.init_info.lock().unwrap().is_none() {
        tracing::warn!("DRM proxy: media segment arrived before init segment — auto-fetching init");
        if let Some(init_url) = derive_init_url(&real_url) {
            if let Err(e) = fetch_and_store_init(&init_url, state).await {
                tracing::warn!("DRM proxy: init auto-fetch failed: {:#}", e);
            }
        } else {
            tracing::warn!("DRM proxy: cannot derive init URL from: {}", label);
        }
    }

    let init_info = state.init_info.lock().unwrap().clone();
    let iv_size = init_info.as_ref().map(|i| i.default_iv_size).unwrap_or(8);
    let default_kid = init_info
        .as_ref()
        .map(|i| i.default_kid)
        .unwrap_or([0u8; 16]);
    let encryption_scheme = init_info
        .as_ref()
        .map(|i| i.encryption_scheme)
        .unwrap_or(state.mpd_scheme);
    if init_info.is_none() {
        tracing::warn!("DRM proxy: init still None after auto-fetch — decrypt will fail (NoKey)");
    } else {
        tracing::debug!(
            "DRM proxy: decrypt scheme={} kid={}",
            if encryption_scheme == 2 {
                "CBCS"
            } else {
                "CENC"
            },
            default_kid
                .iter()
                .map(|b| format!("{:02x}", b))
                .collect::<String>()
        );
    }

    let parsed = fmp4::parse_media_segment(&data, iv_size).context("parse media segment")?;

    let mut decrypted_samples = Vec::with_capacity(parsed.samples.len());
    for sample in &parsed.samples {
        let raw = &parsed.mdat_payload[sample.mdat_offset..sample.mdat_offset + sample.size];
        if let Some(ref enc) = sample.enc {
            let subs: Vec<(u32, u32)> = enc.subsamples.clone();
            let decrypted = state
                .cdm
                .lock()
                .unwrap()
                .decrypt(
                    raw,
                    &default_kid,
                    &enc.iv,
                    &subs,
                    sample.decode_time as i64,
                    encryption_scheme,
                )
                .context("CDM decrypt")?;
            decrypted_samples.push(decrypted);
        } else {
            decrypted_samples.push(raw.to_vec());
        }
    }

    let result = fmp4::rebuild_segment(&data, &decrypted_samples, &parsed);

    if std::env::var_os("FRENCHETV_DUMP_SEGMENT").is_some() && cdn_path.contains("-audio") {
        dump_segment_diagnostic("media", cdn_path, &data, &result);
    }
    let elapsed = t0.elapsed();
    // Log every segment fetch; WARN if it took > 1 s (likely stall cause).
    // DIAGNOSTIC (audio-loop investigation): raw CDN body size + rebuilt output
    // size, to check whether repeated fetches of the same cdn_path are getting
    // progressively larger (growing/chunked CMAF segment) or byte-identical
    // (something else re-triggering ffmpeg's request).
    if elapsed.as_millis() > 1000 {
        tracing::warn!(
            "DRM proxy: slow segment {}ms cdn_bytes={} out_bytes={} {}",
            elapsed.as_millis(),
            data.len(),
            result.len(),
            label
        );
    } else {
        tracing::debug!(
            "DRM proxy: segment {}ms cdn_bytes={} out_bytes={} {}",
            elapsed.as_millis(),
            data.len(),
            result.len(),
            label
        );
    }
    Ok(result)
}

/// Refuse to dial hosts other than the CDN the MPD itself came from. Without
/// this, `/cdn/<scheme>/<host>/<path>` would let any caller of this
/// unauthenticated localhost listener redirect the proxy's outbound request
/// (with `cdn_headers`, incl. the operator session cookie) to an arbitrary host.
fn ensure_allowed_host(real_url: &str, allowed_hosts: &HashSet<String>) -> Result<()> {
    match scheme_host_of(real_url) {
        Some(h) if allowed_hosts.contains(&h) => Ok(()),
        Some(h) => bail!(
            "DRM proxy: refusing to proxy to disallowed host {} (expected one of {:?})",
            h,
            allowed_hosts
        ),
        None => bail!("DRM proxy: could not parse the host of a CDN URL"),
    }
}

fn cdn_path_to_url(cdn_path: &str) -> Result<String> {
    // cdn_path: "https/HOST/PATH?QUERY" or "http/HOST/PATH?QUERY"
    if let Some(rest) = cdn_path.strip_prefix("https/") {
        Ok(format!("https://{}", rest))
    } else if let Some(rest) = cdn_path.strip_prefix("http/") {
        Ok(format!("http://{}", rest))
    } else {
        bail!("unrecognised cdn_path format ({} bytes)", cdn_path.len())
    }
}

// ─── MPD bandwidth filter ─────────────────────────────────────────────────────

/// Extract the numeric value of `bandwidth="N"` from an opening tag string.
fn bandwidth_attr(opening_tag: &str) -> Option<u64> {
    let key = "bandwidth=\"";
    let start = opening_tag.find(key)?;
    let after = &opening_tag[start + key.len()..];
    let end = after.find('"')?;
    after[..end].parse().ok()
}

/// Remove every `<Representation>` block (or self-closing `<Representation .../>`)
/// whose `bandwidth` attribute exceeds `max_bps`.
fn filter_high_bitrate_representations(mpd: &str, max_bps: u64) -> String {
    const OPEN: &str = "<Representation";
    const CLOSE: &str = "</Representation>";

    let mut out = String::with_capacity(mpd.len());
    let mut rest = mpd;

    while let Some(pos) = rest.find(OPEN) {
        // Everything before this tag passes through unchanged.
        out.push_str(&rest[..pos]);
        let chunk = &rest[pos..];

        // Find the end of the opening tag (first `>`).
        let tag_end = match chunk.find('>') {
            Some(p) => p,
            None => {
                // Malformed XML — pass through verbatim.
                out.push_str(chunk);
                return out;
            }
        };

        let opening = &chunk[..tag_end + 1];
        let bw = bandwidth_attr(opening).unwrap_or(0);

        if bw > max_bps {
            // Drop this representation entirely.
            if opening.ends_with("/>") {
                // Self-closing tag.
                rest = &rest[pos + tag_end + 1..];
            } else if let Some(close_pos) = chunk.find(CLOSE) {
                rest = &rest[pos + close_pos + CLOSE.len()..];
            } else {
                // No closing tag found — pass through to avoid data loss.
                out.push_str(chunk);
                return out;
            }
            tracing::warn!("MPD filter: dropped Representation bandwidth={}", bw);
        } else {
            // Keep this representation — emit the opening tag and advance past it.
            out.push_str(opening);
            rest = &rest[pos + tag_end + 1..];
        }
    }

    out.push_str(rest);
    out
}

// ─── MPD rewriting ────────────────────────────────────────────────────────────

/// Rewrite a DASH MPD text so that:
/// 1. All `https://HOST/...` and `http://HOST/...` CDN URLs are rewritten to
///    `http://127.0.0.1:PORT/cdn/https/HOST/...` (or `http/`).
/// 2. All `<ContentProtection ...>...</ContentProtection>` elements are removed.
///
/// Template variables (`$RepresentationID$`, `$Number$`, `$Time$`) are preserved
/// because the URL prefix is encoded up to the `$`, and mpv resolves the template
/// by appending to the base URL.
///
/// The `BaseURL` in the MPD (if present) is the primary CDN base; we rewrite it
/// directly.  SegmentTemplate `initialization` / `media` attributes that are
/// absolute URLs are also rewritten.
///
/// Returns the rewritten text plus every `"scheme://host"` the manifest
/// actually referenced (post `<BaseURL>` resolution, pre proxy-URL rewrite) —
/// the caller uses this as the SSRF allowlist for `/cdn/<scheme>/<host>/...`
/// requests, since a manifest can list more than one CDN host.
fn rewrite_mpd(
    mpd: &str,
    mpd_base_url: &str,
    proxy_port: u16,
    number_mappings: &NumberMappings,
) -> (String, HashSet<String>) {
    let proxy_base = format!("http://127.0.0.1:{}/cdn/", proxy_port);

    // Step 1: Remove ContentProtection blocks.
    let mpd_no_drm = remove_content_protection(mpd);

    // Step 2: Resolve relative <BaseURL> elements against the MPD fetch URL.
    // e.g. <BaseURL>dash/</BaseURL> + MPD at https://cdn.host/live/ch1/manifest.mpd
    //      → <BaseURL>https://cdn.host/live/ch1/dash/</BaseURL>
    // Without this, mpv resolves segment paths relative to the proxy root (/dash/...)
    // which the proxy can't map to the CDN.
    let mpd_abs = resolve_relative_base_urls(&mpd_no_drm, mpd_base_url);

    // Collect the allowlist from the fully-resolved (but not yet proxy-rewritten)
    // text, so it reflects every CDN host the manifest names — including
    // multi-CDN <BaseURL serviceLocation="..."> failover entries — plus a
    // guaranteed fallback of the fetch URL's own host in case the manifest has
    // no absolute URLs at all (pure relative SegmentTemplate).
    let mut hosts = extract_cdn_hosts(&mpd_abs);
    if let Some(base_host) = scheme_host_of(mpd_base_url) {
        hosts.insert(base_host);
    }

    // Step 2.5: Replace audio <SegmentTemplate>s with $Number$-based
    // addressing — see `derive_and_rewrite_number_mappings` doc.
    // Operates on `mpd_abs` (media/initialization patterns are still the
    // CDN's original relative strings here; BaseURL is already absolute)
    // before URL rewriting, since the replacement contains no `https://`/
    // `http://` substrings for step 3 to touch either way.
    let mpd_numbered = derive_and_rewrite_number_mappings(&mpd_abs, number_mappings);

    // Step 3: Rewrite all https://... and http://... CDN URLs through the proxy.
    let mpd_rewritten = rewrite_cdn_urls(&mpd_numbered, &proxy_base, mpd_base_url);

    // Step 4: Strip the highest-bitrate video representation (3.2 Mbps) which
    // arrives in 1–6 s per segment on the CDN.  Allow up to 2.0 Mbps so mpv
    // can pick the 2.1 Mbps track (likely higher frame rate than 1.4 Mbps).
    // If 2.1 Mbps is also slow, logs will show slow-segment warnings for
    // ctv-video=2137600 and we can lower this threshold further.
    // 2137600 > 2_000_000 so the previous threshold accidentally kept filtering
    // the 2.1 Mbps track.  2_200_000 allows 2137600 through and only drops 3225200.
    let final_mpd = filter_high_bitrate_representations(&mpd_rewritten, 2_200_000);
    (final_mpd, hosts)
}

// ─── $Number$-based addressing ──────────────────────────────────────────────
//
// ffmpeg's dash demuxer reliably desyncs its fragment-index tracking when a
// live (`type="dynamic"`) manifest's `<SegmentTimeline>` is refreshed
// periodically (`minimumUpdatePeriod`) — reproduced in isolation, independent
// of this proxy/CDN/decrypt path entirely, in `tools/dash-demuxer-repro/`.
// The break happens regardless of *how* the timeline changes between
// refreshes (a single entry sliding its own `t` forward, same as Orange's
// origin sends; or a stable multi-entry list only ever appended to) — only
// removing the `<SegmentTimeline>` element in favor of `$Number$`+fixed
// `duration` addressing avoids it, while the manifest keeps refreshing
// normally for a genuinely live stream. See `tools/dash-demuxer-repro/README.md`
// for the full test matrix.
//
// Applied to both audio and video `<AdaptationSet>`s — the mechanism isn't
// content-type-specific. It initially shipped audio-only on the (wrong)
// assumption that video was unaffected; that "evidence" was collected while
// audio's copy of this same bug was starving the demuxer first and loudest.
// Once audio stopped triggering it, video's untouched SegmentTimeline path
// started looping instead — same bug, same fix.

type NumberMappings = Mutex<HashMap<String, NumberMapping>>;

/// How far ahead of the latest known live edge a `/cdnnum/` request may
/// resolve without being throttled — normal DASH client prefetch/buffering.
/// Beyond this, `resolve_url` reports a delay for `dispatch` to sleep before
/// fetching. Needed because removing `<SegmentTimeline>` (the whole point of
/// this rewrite) also removes the one thing that told ffmpeg's dash demuxer
/// which segment numbers actually exist yet — live-tested, it doesn't
/// self-limit: an initial buffering burst requested 19 segments (36s of
/// content) in the first 4 real seconds, ran past the CDN's 30s
/// `timeShiftBufferDepth`, and then kept hammering forward at ~8.5 req/s
/// into a permanent 404 wall instead of backing off. Sleeping out the exact
/// gap before fetching makes the proxy provide the pacing the removed
/// SegmentTimeline used to.
const MAX_PREFETCH_AHEAD_SECONDS: f64 = 6.0;

/// Hard cap on any single throttling sleep — if a request is ahead by more
/// than this, something else is wrong (stalled manifest polling, a client
/// bug) and hanging the connection indefinitely would be worse than just
/// attempting the fetch and letting the existing error path handle it.
const MAX_THROTTLE_DELAY_SECONDS: f64 = 20.0;

/// Extra padding added to every throttled sleep, past the computed live-edge
/// estimate. The wall-clock extrapolation in `resolve_url` is exact math
/// against an idealized 1:1 real-time publish schedule, but real encoders
/// and CDN edges publish with some jitter around that schedule — live-
/// tested, isolated single-segment 404s (audio and video, independently,
/// roughly every few minutes) still occurred without this, immediately past
/// where a throttled sleep woke up and fetched. Each one exposed to mpv as
/// an actual 404 costs a multi-second stall while mpv does its own (much
/// heavier) recovery — cheaper to just not ask quite that precisely.
const PUBLISH_JITTER_MARGIN_SECONDS: f64 = 0.5;

/// How far (in real seconds) a `/cdnnum/` request's implied `$Time$` may
/// drift from the latest known live edge before the current anchor is
/// treated as wrong and re-derived. Wide on purpose — see `resolve_url`.
const REANCHOR_TOLERANCE_SECONDS: u64 = 600;

/// Per-representation `$Number$` → `$Time$` translation, keyed by
/// representation id in `ProxyState::number_mappings`.
///
/// ffmpeg's dash demuxer does not use this template's advertised
/// `startNumber` for `$Number$`+`duration` (no-`SegmentTimeline`) live
/// addressing — confirmed live: we advertised `startNumber="1"` and it
/// requested number ~930 million, derived independently (empirically, from
/// `availabilityStartTime` + wall clock, offset by something on the order
/// of this representation's own `duration` value). So the anchor can't be
/// predicted from the manifest; it's established lazily from whatever
/// number ffmpeg actually requests first, assumed to be near the live edge.
#[derive(Debug, Clone, PartialEq)]
struct NumberMapping {
    /// Usual segment duration in this representation's own `timescale` units.
    /// Established once from the first manifest that lists this
    /// representation, then held fixed — see `derive_and_rewrite_number_mappings`.
    /// Only advertised, and used to guess past either end of `starts`: real
    /// segments around an ad break are shorter or longer.
    duration: u64,
    /// This representation's `SegmentTemplate@timescale` — needed to convert
    /// `REANCHOR_TOLERANCE_SECONDS` into ticks.
    timescale: u64,
    /// Absolute media URL pattern (`<BaseURL>` + the CDN's original `media`
    /// attribute), still containing the literal `$RepresentationID$` and
    /// `$Time$` placeholders — substituted per-request in `resolve_url`.
    media_pattern: String,
    /// Most recent live-edge `$Time$` value from the manifest, refreshed on
    /// every poll (see `build_number_template`) — the reference point used
    /// to (re-)anchor `first_number`.
    latest_live_t: u64,
    /// `$Time$` of every segment listed so far, oldest first. Consecutive
    /// numbers name consecutive entries, whatever each segment's duration.
    starts: VecDeque<u64>,
    /// `$Number$` of `starts[0]`. `None` until the first `/cdnnum/` request
    /// for this repid arrives.
    first_number: Option<i128>,
    /// Wall-clock instant `first_number` was last (re-)established, paired with
    /// `anchor_live_t` — used to extrapolate what the live edge should be
    /// *right now* for throttling (see `resolve_url`), without depending on
    /// `latest_live_t` staying fresh. It deliberately doesn't: live-tested,
    /// throttling a request blocks that HTTP response, which can itself
    /// delay the client's next manifest poll (the only thing that updates
    /// `latest_live_t`) — using the polled value there created a feedback
    /// loop where the delay kept growing every request (1.7s, 3.6s, 5.5s,
    /// 7.4s, ... — each one made the next one's input staler).
    anchor_wall_clock: Option<std::time::Instant>,
    /// `latest_live_t` at the moment `anchor_wall_clock` was recorded.
    anchor_live_t: Option<u64>,
}

impl NumberMapping {
    fn new(duration: u64, timescale: u64, media_pattern: String, starts: &[u64]) -> Self {
        Self {
            duration,
            timescale,
            media_pattern,
            latest_live_t: starts[0],
            starts: starts.iter().copied().collect(),
            first_number: None,
            anchor_wall_clock: None,
            anchor_live_t: None,
        }
    }

    /// Takes in the segments of a refreshed manifest (`starts` is never empty).
    fn refresh(&mut self, media_pattern: String, starts: &[u64]) {
        self.media_pattern = media_pattern;
        self.latest_live_t = starts[0];
        // Past the tolerance a number is re-anchored anyway.
        let keep_from = self
            .latest_live_t
            .saturating_sub(REANCHOR_TOLERANCE_SECONDS * self.timescale);
        if starts.last() < self.starts.front() || self.starts.back() < Some(&keep_from) {
            // The timeline restarted or jumped: nothing known still exists.
            self.starts.clear();
            self.first_number = None;
        }
        let last = self.starts.back().copied();
        self.starts
            .extend(starts.iter().filter(|t| Some(**t) > last));
        while self.starts.front().is_some_and(|t| *t < keep_from) {
            self.starts.pop_front();
            self.first_number = self.first_number.map(|n| n + 1);
        }
    }

    /// `$Time$` of segment `number`, given the number of `starts[0]`: the real
    /// one when a manifest listed it, otherwise a guess from `duration`.
    fn time_for_number(&self, first_number: i128, number: u64) -> i128 {
        let index = number as i128 - first_number;
        let past_end = index - (self.starts.len() as i128 - 1);
        let (known, steps) = if index < 0 {
            (self.starts.front(), index)
        } else if past_end > 0 {
            (self.starts.back(), past_end)
        } else {
            (self.starts.get(index as usize), 0)
        };
        known.map_or(0, |t| *t as i128) + steps * self.duration as i128
    }

    /// Resolves `number` to a real CDN URL, lazily (re-)anchoring this
    /// representation's `first_number` first if there is none yet, or if the
    /// existing anchor now implies a `$Time$` implausibly far from the
    /// latest known live edge — e.g. ffmpeg restarting its own number
    /// derivation after a seek/reconnect. The tolerance is wide so normal
    /// buffering-ahead requests are never mistaken for drift: a tight
    /// window would re-anchor mid-stream and itself produce a PTS
    /// discontinuity, the original symptom this rewrite exists to avoid.
    /// Returns `None` only if the resolved `$Time$` doesn't fit in a `u64`
    /// (shouldn't happen for any number ffmpeg actually anchors against).
    /// The `Duration` is how long `dispatch` should sleep before fetching —
    /// zero unless this request runs ahead of the live edge by more than
    /// `MAX_PREFETCH_AHEAD_SECONDS` (see that constant's doc for why).
    fn resolve_url(&mut self, repid: &str, number: u64) -> Option<(String, std::time::Duration)> {
        let tolerance_ticks = (REANCHOR_TOLERANCE_SECONDS * self.timescale) as i128;
        let live = self.latest_live_t as i128;
        let anchored = self
            .first_number
            .filter(|first| (self.time_for_number(*first, number) - live).abs() <= tolerance_ticks);
        let first_number = anchored.unwrap_or_else(|| {
            let live_index = self.starts.partition_point(|t| *t < self.latest_live_t);
            let first = number as i128 - live_index as i128;
            if self.first_number.is_some() {
                tracing::warn!(
                    "DRM proxy: re-anchoring $Number$ mapping for {} at number={} \
                     (latest_live_t={})",
                    repid,
                    number,
                    self.latest_live_t
                );
            } else {
                tracing::info!(
                    "DRM proxy: anchored $Number$ mapping for {} at number={} \
                     (latest_live_t={})",
                    repid,
                    number,
                    self.latest_live_t
                );
            }
            self.anchor_wall_clock = Some(std::time::Instant::now());
            self.anchor_live_t = Some(self.latest_live_t);
            first
        });
        self.first_number = Some(first_number);
        let t: u64 = self.time_for_number(first_number, number).try_into().ok()?;

        // What the live edge should be *right now*, extrapolated from wall
        // clock since the anchor — not `self.latest_live_t` directly (see
        // the field doc for why that would create a feedback loop).
        let now_live_t = match (self.anchor_wall_clock, self.anchor_live_t) {
            (Some(instant), Some(anchor_live_t)) => {
                let elapsed_ticks =
                    (instant.elapsed().as_secs_f64() * self.timescale as f64) as u64;
                anchor_live_t.saturating_add(elapsed_ticks)
            }
            _ => self.latest_live_t,
        };
        let ahead_seconds = t.saturating_sub(now_live_t) as f64 / self.timescale as f64;
        let delay_seconds = (ahead_seconds - MAX_PREFETCH_AHEAD_SECONDS
            + PUBLISH_JITTER_MARGIN_SECONDS)
            .clamp(0.0, MAX_THROTTLE_DELAY_SECONDS);
        if delay_seconds > 0.0 {
            tracing::info!(
                "DRM proxy: throttling {} number={} — {:.1}s ahead of live edge, sleeping {:.1}s",
                repid,
                number,
                ahead_seconds,
                delay_seconds
            );
        }

        let url = self
            .media_pattern
            .replace("$RepresentationID$", repid)
            .replace("$Time$", &t.to_string());
        Some((url, std::time::Duration::from_secs_f64(delay_seconds)))
    }
}

/// Scratch state accumulated while scanning one `<AdaptationSet>`.
#[derive(Default)]
struct SetScratch {
    in_scope: bool,
    /// Byte span of the `<SegmentTemplate>...</SegmentTemplate>` element in
    /// the original text, once both ends have been seen.
    template_span: Option<(u64, u64)>,
    timescale: Option<u64>,
    /// Original `media` attribute, unescaped — used to build real URLs.
    media_raw: Option<String>,
    /// Original `initialization` attribute, still XML-escaped — reused
    /// verbatim in the replacement, since it's re-embedded as XML, not built
    /// into a URL directly.
    init_raw: Option<String>,
    /// `(t, d, r)` per `<S>` child seen.
    s_entries: Vec<(Option<u64>, u64, i64)>,
    rep_ids: Vec<String>,
}

/// Rewrites every audio and video `<AdaptationSet>`'s `<SegmentTemplate>`
/// from the CDN's original `$Time$` + `<SegmentTimeline>` addressing to
/// `$Number$` + fixed `duration`, routed through `/cdnnum/<repid>/<number>`
/// (translated back to a real CDN fetch in `dispatch`). See the module doc
/// above for why.
///
/// `mappings` persists across refreshes: a representation's `duration` is
/// established once, from the first manifest that lists it, then held fixed,
/// while every refresh adds the segments it lists. An ad-break splice, whose
/// segments have other durations, therefore stays addressed by number. It must:
/// handed a live `<SegmentTimeline>`, ffmpeg ends up re-requesting one segment
/// forever, and that loop ignores mpv's `stop`, so no other channel can load.
///
/// A set whose timeline can't be listed (parse failure, open-ended repeat,
/// missing attributes) keeps its original `<SegmentTemplate>` — this function
/// only ever *replaces* text it has fully understood.
fn derive_and_rewrite_number_mappings(mpd_abs: &str, mappings: &NumberMappings) -> String {
    use quick_xml::events::{BytesStart, Event};
    use quick_xml::Reader;

    fn attr_raw(tag: &BytesStart, name: &[u8]) -> Option<String> {
        tag.attributes()
            .flatten()
            .find(|a| a.key.as_ref() == name)
            .map(|a| String::from_utf8_lossy(a.value.as_ref()).into_owned())
    }

    fn attr_unescaped(tag: &BytesStart, name: &[u8]) -> Option<String> {
        tag.attributes()
            .flatten()
            .find(|a| a.key.as_ref() == name)
            .and_then(|a| a.unescape_value().ok())
            .map(|c| c.into_owned())
    }

    let mut reader = Reader::from_str(mpd_abs);
    let mut out = String::with_capacity(mpd_abs.len());
    let mut last_copied: u64 = 0;
    let mut base_url: Option<String> = None;
    let mut capturing_base_url = false;
    let mut set = SetScratch::default();

    loop {
        let pos_before = reader.buffer_position();
        let event = match reader.read_event() {
            Ok(Event::Eof) => break,
            Ok(e) => e,
            // Malformed/unexpected XML — bail entirely, return the input
            // unmodified rather than risk emitting a half-rewritten manifest.
            Err(_) => return mpd_abs.to_string(),
        };

        match &event {
            Event::Start(e) | Event::Empty(e) if e.name().as_ref() == b"BaseURL" => {
                capturing_base_url = base_url.is_none() && matches!(event, Event::Start(_));
            }
            Event::Text(t) if capturing_base_url => {
                if let Ok(text) = t.unescape() {
                    let text = text.trim();
                    if !text.is_empty() {
                        base_url = Some(text.to_string());
                    }
                }
                capturing_base_url = false;
            }
            Event::Start(e) if e.name().as_ref() == b"AdaptationSet" => {
                let content_type = attr_raw(e, b"contentType").unwrap_or_default();
                let mime_type = attr_raw(e, b"mimeType").unwrap_or_default();
                set = SetScratch::default();
                set.in_scope = ["audio", "video"]
                    .iter()
                    .any(|t| content_type.eq_ignore_ascii_case(t))
                    || ["audio/", "video/"]
                        .iter()
                        .any(|t| mime_type.starts_with(t));
            }
            Event::Start(e) if set.in_scope && e.name().as_ref() == b"SegmentTemplate" => {
                set.template_span = Some((pos_before, 0));
                set.timescale = attr_raw(e, b"timescale").and_then(|s| s.parse().ok());
                set.media_raw = attr_unescaped(e, b"media");
                set.init_raw = attr_raw(e, b"initialization");
            }
            Event::End(e) if set.in_scope && e.name().as_ref() == b"SegmentTemplate" => {
                if let Some((start, _)) = set.template_span {
                    set.template_span = Some((start, reader.buffer_position()));
                }
            }
            Event::Start(e) | Event::Empty(e) if set.in_scope && e.name().as_ref() == b"S" => {
                let t = attr_raw(e, b"t").and_then(|s| s.parse().ok());
                if let Some(d) = attr_raw(e, b"d").and_then(|s| s.parse().ok()) {
                    let r = attr_raw(e, b"r").map_or(Some(0), |s| s.parse().ok());
                    // An unreadable repeat disqualifies the set, like a negative one.
                    set.s_entries.push((t, d, r.unwrap_or(-1)));
                }
            }
            Event::Start(e) | Event::Empty(e)
                if set.in_scope && e.name().as_ref() == b"Representation" =>
            {
                if let Some(id) = attr_raw(e, b"id") {
                    set.rep_ids.push(id);
                }
            }
            Event::End(e) if e.name().as_ref() == b"AdaptationSet" => {
                if set.in_scope {
                    if let Some(replacement) =
                        build_number_template(&set, base_url.as_deref(), mappings)
                    {
                        let (start, end) =
                            set.template_span.expect("checked in build_number_template");
                        out.push_str(&mpd_abs[last_copied as usize..start as usize]);
                        out.push_str(&replacement);
                        last_copied = end;
                    }
                }
                set = SetScratch::default();
            }
            _ => {}
        }
    }

    out.push_str(&mpd_abs[last_copied as usize..]);
    out
}

/// Every segment start a `<SegmentTimeline>` lists, plus its most common
/// segment duration. `None` for a timeline that can't be listed: empty, no
/// start time, open-ended or unreasonably long repeats.
fn expand_timeline(entries: &[(Option<u64>, u64, i64)]) -> Option<(Vec<u64>, u64)> {
    const MAX_SEGMENTS: u64 = 20_000;
    let mut starts = Vec::new();
    let mut counts: HashMap<u64, u64> = HashMap::new();
    let mut next = None;
    for &(t, d, r) in entries {
        let count = u64::try_from(r).ok()?.checked_add(1)?;
        if d == 0 || count > MAX_SEGMENTS - starts.len() as u64 {
            return None;
        }
        let mut start = t.or(next)?;
        for _ in 0..count {
            starts.push(start);
            start = start.checked_add(d)?;
        }
        next = Some(start);
        *counts.entry(d).or_default() += count;
    }
    let (usual, _) = counts.into_iter().max_by_key(|&(d, count)| (count, d))?;
    Some((starts, usual))
}

/// Validates one `<AdaptationSet>`'s captured scratch state and, if it fully
/// qualifies, establishes/validates its `NumberMapping`s and returns the
/// replacement `<SegmentTemplate>` XML. Returns `None` (leave the original
/// untouched) for anything not fully understood — see the fallback rules on
/// `derive_and_rewrite_number_mappings`.
fn build_number_template(
    set: &SetScratch,
    base_url: Option<&str>,
    mappings: &NumberMappings,
) -> Option<String> {
    let (_, template_end) = set.template_span?;
    if template_end == 0 {
        return None; // saw <SegmentTemplate> but never its matching close tag
    }
    let timescale = set.timescale?;
    let media_raw = set.media_raw.as_deref()?;
    let init_raw = set.init_raw.as_deref()?;
    let base_url = base_url?;
    if set.rep_ids.is_empty() {
        return None;
    }
    let (starts, usual_duration) = expand_timeline(&set.s_entries)?;

    let media_pattern = format!("{base_url}{media_raw}");

    let mut mappings = mappings.lock().unwrap();
    for repid in &set.rep_ids {
        mappings
            .entry(repid.clone())
            .and_modify(|m| m.refresh(media_pattern.clone(), &starts))
            .or_insert_with(|| {
                NumberMapping::new(usual_duration, timescale, media_pattern.clone(), &starts)
            });
    }
    // Held fixed for the session: ffmpeg derives its numbers from it.
    let d = mappings[&set.rep_ids[0]].duration;

    // Cosmetic only — ffmpeg's dash demuxer doesn't consult this value for
    // $Number$+duration live addressing (see `NumberMapping` doc comment);
    // the real anchor is established lazily in `resolve_url`. Kept `"1"`
    // for spec-plausibility in case another client does read it.
    Some(format!(
        "<SegmentTemplate timescale=\"{timescale}\" initialization=\"{init_raw}\" \
         media=\"/cdnnum/$RepresentationID$/$Number$\" duration=\"{d}\" \
         startNumber=\"1\"/>"
    ))
}

/// Translates a `/cdnnum/<repid>/<number>` route (see
/// `derive_and_rewrite_number_mappings`) back into the
/// `"<scheme>/<host>/<path>?<query>"` shape `fetch_and_decrypt` expects —
/// same as what's already behind `/cdn/`, so the rest of the pipeline
/// (host allowlisting, decrypt, caching) is unchanged. `None` if the path
/// doesn't parse or `repid` has no established mapping. The `Duration` is
/// how long the caller should sleep before fetching — see
/// `NumberMapping::resolve_url`.
fn number_route_to_cdn_path(
    rest: &str,
    mappings: &NumberMappings,
) -> Option<(String, std::time::Duration)> {
    let (repid, number_str) = rest.split_once('/')?;
    let number: u64 = number_str.parse().ok()?;
    let mut guard = mappings.lock().unwrap();
    let mapping = guard.get_mut(repid)?;
    let (real_url, delay) = mapping.resolve_url(repid, number)?;
    Some((real_url.replacen("://", "/", 1), delay))
}

/// Whether the segment behind a `/cdnnum/` route is one a manifest listed, as
/// opposed to a guess past the end of the known timeline.
fn number_is_listed(rest: &str, mappings: &NumberMappings) -> bool {
    let Some((repid, number)) = rest.split_once('/') else {
        return false;
    };
    let Ok(number) = number.parse::<u64>() else {
        return false;
    };
    mappings.lock().unwrap().get(repid).is_some_and(|m| {
        m.first_number
            .is_some_and(|first| (number as i128 - first) < m.starts.len() as i128)
    })
}

/// Every `"scheme://host"` (lowercase) that `https://` or `http://` precedes in
/// `mpd`, matching exactly the substrings `rewrite_cdn_urls` rewrites.
fn extract_cdn_hosts(mpd: &str) -> HashSet<String> {
    let mut hosts = HashSet::new();
    for scheme in ["https://", "http://"] {
        let mut rest = mpd;
        while let Some(pos) = rest.find(scheme) {
            let after = &rest[pos + scheme.len()..];
            let end = after
                .find(|c: char| {
                    c == '/' || c == '"' || c == '\'' || c == '<' || c == '>' || c.is_whitespace()
                })
                .unwrap_or(after.len());
            let host = &after[..end];
            if !host.is_empty() {
                hosts.insert(format!("{}{}", scheme, host.to_ascii_lowercase()));
            }
            rest = &after[end..];
        }
    }
    hosts
}

/// `"scheme://host"` (lowercase) of `url`, or `None` if unparseable.
fn scheme_host_of(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    Some(format!(
        "{}://{}",
        parsed.scheme(),
        parsed.host_str()?.to_ascii_lowercase()
    ))
}

/// Resolve all relative `<BaseURL>` element contents against the MPD's own URL.
///
/// The MPD directory is everything up to (and including) the last `/` in
/// `mpd_base_url`.  A relative value like `dash/` becomes
/// `https://cdn.host/live/ch1/dash/`.
fn resolve_relative_base_urls(mpd: &str, mpd_base_url: &str) -> String {
    // Directory of the MPD URL.
    let mpd_dir = if let Some(pos) = mpd_base_url.rfind('/') {
        &mpd_base_url[..pos + 1]
    } else {
        mpd_base_url
    };

    let mut out = String::with_capacity(mpd.len() + 128);
    let mut remaining = mpd;

    while !remaining.is_empty() {
        if let Some(tag_start) = remaining.find("<BaseURL") {
            out.push_str(&remaining[..tag_start]);
            remaining = &remaining[tag_start..];

            // Find end of opening tag (may have attributes like serviceLocation="…").
            if let Some(tag_end) = remaining.find('>') {
                let open_tag = &remaining[..tag_end + 1];
                out.push_str(open_tag);
                remaining = &remaining[tag_end + 1..];

                if let Some(close) = remaining.find("</BaseURL>") {
                    let content = remaining[..close].trim();
                    // Only resolve truly relative values (not empty, not already absolute).
                    if !content.is_empty()
                        && !content.starts_with("http://")
                        && !content.starts_with("https://")
                    {
                        out.push_str(mpd_dir);
                        tracing::debug!(
                            "DRM proxy: resolved relative BaseURL against {}",
                            redact::url(mpd_dir)
                        );
                    }
                    out.push_str(content);
                    out.push_str("</BaseURL>");
                    remaining = &remaining[close + "</BaseURL>".len()..];
                } else {
                    out.push_str(remaining);
                    break;
                }
            } else {
                out.push_str(remaining);
                break;
            }
        } else {
            out.push_str(remaining);
            break;
        }
    }
    out
}

/// Extract the encryption scheme from an MPD's `ContentProtection` elements.
///
/// Looks for `value="cbcs"` (case-insensitive) to detect CBCS (AES-128-CBC pattern).
/// Falls back to 1 (CENC/AES-128-CTR) if no explicit scheme is indicated.
fn extract_mpd_scheme(mpd: &str) -> u32 {
    let lower = mpd.to_lowercase();
    // Common patterns: value="cbcs" or value='cbcs'
    if lower.contains("value=\"cbcs\"") || lower.contains("value='cbcs'") {
        return 2;
    }
    1
}

fn remove_content_protection(mpd: &str) -> String {
    let mut out = String::with_capacity(mpd.len());
    let mut remaining = mpd;
    while !remaining.is_empty() {
        // Find next <ContentProtection (case-insensitive is complex; assume lowercase)
        if let Some(start) = remaining.find("<ContentProtection") {
            out.push_str(&remaining[..start]);
            remaining = &remaining[start + "<ContentProtection".len()..];
            // Find the closing tag: either self-closing "/> " or "</ContentProtection>"
            if let Some(self_close) = remaining.find("/>") {
                // Check no nested element before this
                let close_tag = remaining.find("</ContentProtection>");
                if close_tag.map(|p| p < self_close).unwrap_or(false) {
                    // Nested close tag comes first
                    let end = close_tag.unwrap() + "</ContentProtection>".len();
                    remaining = &remaining[end..];
                } else {
                    remaining = &remaining[self_close + 2..];
                }
            } else if let Some(close) = remaining.find("</ContentProtection>") {
                remaining = &remaining[close + "</ContentProtection>".len()..];
            } else {
                break;
            }
        } else {
            out.push_str(remaining);
            break;
        }
    }
    out
}

fn rewrite_cdn_urls(mpd: &str, proxy_base: &str, _mpd_base_url: &str) -> String {
    // Replace https:// → <proxy_base>https/ and http:// → <proxy_base>http/
    // inside attribute values (between quotes).
    // We do a simple pass: scan for `https://` or `http://` and replace.
    // We skip replacing the proxy_base itself (already local).
    let mpd_replace_https = mpd.replace("https://", &format!("{}https/", proxy_base));
    let mpd_replace_http = mpd_replace_https.replace("http://", &format!("{}http/", proxy_base));
    // But we may have accidentally rewritten our own proxy URLs — fix that.
    // Pattern: <proxy_base>http/<proxy_base>http/... should not happen because
    // the original MPD has real CDN URLs, not proxy URLs.
    // Also fix: http://127.0.0.1 got rewritten to <proxy_base>http/127.0.0.1
    // We need to restore it.
    let local_addr = "127.0.0.1";
    let broken = format!("{}http/{}", proxy_base, local_addr);
    let fixed = format!("http://{}", local_addr);
    mpd_replace_http.replace(&broken, &fixed)
}

/// Derive the DASH init segment URL from a media segment URL.
///
/// Pattern: `…/stream-repid-TIMESTAMP.dash?q` → `…/stream-repid.dash?q`
///
/// Returns `None` if the URL doesn't end in `-<all-digits>.dash`.
fn derive_init_url(media_url: &str) -> Option<String> {
    let (base, query) = if let Some(pos) = media_url.find('?') {
        (&media_url[..pos], &media_url[pos + 1..])
    } else {
        (media_url, "")
    };
    if !base.ends_with(".dash") {
        return None;
    }
    let stem = &base[..base.len() - 5]; // strip ".dash"
    let last_dash = stem.rfind('-')?;
    let after = &stem[last_dash + 1..];
    if after.is_empty() || !after.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let init_stem = &stem[..last_dash];
    Some(if query.is_empty() {
        format!("{}.dash", init_stem)
    } else {
        format!("{}.dash?{}", init_stem, query)
    })
}

/// Fetch the DASH init segment directly from the CDN and populate `state.init_info`.
async fn fetch_and_store_init(init_url: &str, state: &Arc<ProxyState>) -> Result<()> {
    tracing::info!(
        "DRM proxy: fetching init segment: {}",
        segment_label(init_url, &state.number_mappings)
    );
    let mut req = state.client.get(init_url);
    for (name, value) in &state.cdn_headers {
        req = req.header(name.as_str(), value.as_str());
    }
    let resp = download(req, CDN_STALL)
        .await
        .context("init segment CDN fetch")?;
    if !resp.status.is_success() {
        bail!(
            "init segment CDN returned {} (body: {})",
            resp.status,
            redact::body(&String::from_utf8_lossy(&resp.body))
        );
    }
    let data = resp.body;
    match fmp4::parse_init_segment(&data, state.mpd_scheme) {
        Ok(Some(info)) => {
            tracing::info!(
                "DRM proxy: init segment ok (scheme={}, iv_size={}, kid={})",
                if info.encryption_scheme == 2 {
                    "CBCS"
                } else {
                    "CENC"
                },
                info.default_iv_size,
                info.default_kid
                    .iter()
                    .map(|b| format!("{:02x}", b))
                    .collect::<String>()
            );
            *state.init_info.lock().unwrap() = Some(info);
            Ok(())
        }
        Ok(None) => {
            // Dump top-level box types so we can diagnose alternate encryption layouts.
            let top_boxes: Vec<String> = fmp4::boxes(&data)
                .map(|b| String::from_utf8_lossy(&b.fourcc).into_owned())
                .collect();
            tracing::warn!(
                "DRM proxy: init segment no tenc — top boxes: {:?} (data len={})",
                top_boxes,
                data.len()
            );
            if let Some(moov) = fmp4::find_box(&data, b"moov") {
                let moov_children: Vec<String> = fmp4::boxes(moov.payload)
                    .map(|b| String::from_utf8_lossy(&b.fourcc).into_owned())
                    .collect();
                tracing::warn!("DRM proxy: moov children: {:?}", moov_children);
            }
            bail!("init segment has no tenc box")
        }
        Err(e) => Err(e).context("init segment parse"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hosts(entries: &[&str]) -> HashSet<String> {
        entries.iter().map(|s| s.to_string()).collect()
    }

    /// A demuxer blocked on the old channel's proxy must see its connection
    /// close, or mpv never gets to the next channel.
    #[tokio::test]
    async fn dropping_the_proxy_closes_a_connection_in_progress() {
        use tokio::io::AsyncReadExt;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (accepted_tx, mut accepted) = tokio::sync::mpsc::unbounded_channel();
        let proxy = DrmProxy {
            mpd_url: String::new(),
            _task: tokio::spawn(serve(listener, move |stream| {
                let accepted_tx = accepted_tx.clone();
                async move {
                    accepted_tx.send(()).unwrap();
                    // A segment the CDN is still sending: never answered.
                    std::future::pending::<()>().await;
                    drop(stream);
                }
            })),
        };
        let mut client = TcpStream::connect(addr).await.unwrap();
        accepted.recv().await.unwrap();

        drop(proxy);

        let read = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client.read(&mut [0u8; 1]),
        )
        .await
        .expect("connection still open after the proxy was dropped");
        assert!(matches!(read, Ok(0) | Err(_)));
    }

    /// Serves one canned answer per connection: the bytes to send, and whether
    /// to close afterwards or go silent with the connection open.
    async fn canned_cdn(answers: Vec<(&'static str, bool)>) -> String {
        use tokio::io::AsyncReadExt;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/segment", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let mut silent = Vec::new();
            for (answer, close) in answers {
                let (mut stream, _) = listener.accept().await.unwrap();
                let _ = stream.read(&mut [0u8; 1024]).await;
                stream.write_all(answer.as_bytes()).await.unwrap();
                if !close {
                    silent.push(stream);
                }
            }
            std::future::pending::<()>().await;
        });
        url
    }

    /// One download left hanging by the CDN froze the picture until the client's
    /// 30 s timeout, with only about 5 s of video in hand.
    #[tokio::test]
    async fn a_download_the_cdn_stops_sending_is_started_over() {
        const WHOLE: &str = "HTTP/1.1 200 OK\r\nContent-Length: 7\r\n\r\nsegment";
        const CUT: &str = "HTTP/1.1 200 OK\r\nContent-Length: 7\r\n\r\nseg";
        for (case, first) in [
            ("silent before answering", ("", false)),
            ("silent halfway", (CUT, false)),
            ("closed halfway", (CUT, true)),
        ] {
            let url = canned_cdn(vec![first, (WHOLE, true)]).await;
            let got = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                download(
                    reqwest::Client::new().get(&url),
                    std::time::Duration::from_millis(200),
                ),
            )
            .await
            .unwrap_or_else(|_| panic!("{case}: never started over"))
            .unwrap_or_else(|e| panic!("{case}: {e:#}"));
            assert_eq!(got.body, b"segment", "{case}");
        }
    }

    #[tokio::test]
    async fn a_refused_download_is_reported_without_asking_again() {
        let refused = "HTTP/1.1 403 Forbidden\r\nContent-Length: 2\r\n\r\nno";
        let served = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
        let url = canned_cdn(vec![(refused, true), (served, true)]).await;
        let got = download(reqwest::Client::new().get(&url), CDN_STALL)
            .await
            .unwrap();
        assert_eq!(got.status, 403);
        assert_eq!(got.body, b"no");
    }

    #[test]
    fn a_logged_request_names_the_segment_without_its_signed_url() {
        let mappings = Mutex::new(HashMap::new());
        derive_and_rewrite_number_mappings(&sample_mpd(85_000_000_000_000), &mappings);
        let cdn = "https://cdn.example";
        for (path, logged) in [
            ("/manifest.mpd", "manifest".to_owned()),
            (
                "/cdnnum/audio_fra=104000/42",
                "audio_fra=104000 number=42".to_owned(),
            ),
            (
                "/cdn/https/cdn.example/SECRET/ch1-audio_fra=104000-8500.dash?t=a/SECRET",
                format!("{cdn} audio_fra=104000 segment=8500"),
            ),
            // An init segment has no time, an unlisted name is not shown.
            (
                "/cdn/https/cdn.example/ch1-audio_fra=104000.dash?SECRET-1.2",
                format!("{cdn} audio_fra=104000 segment=?"),
            ),
            (
                "/cdn/https/cdn.example/a/SECRET-SECRET.dash",
                format!("{cdn} ? segment=?"),
            ),
            ("/cdn/SECRET", "malformed /cdn/ request".to_owned()),
            ("/cdnnum/SECRET/1", "unknown route".to_owned()),
            ("/SECRET", "unknown route".to_owned()),
        ] {
            assert_eq!(request_label(path, &mappings), logged, "for {path}");
        }
        // The CDN side logs from the full URL, with its query.
        let signed =
            "https://cdn.example/SECRET/ch1-audio_fra=104000-8500.dash?t=a/SECRET-123.4#SECRET";
        assert_eq!(
            segment_label(signed, &mappings),
            format!("{cdn} audio_fra=104000 segment=8500")
        );
    }

    #[test]
    fn test_segment_cache_miss_then_hit() {
        let cache: SegmentCache = Mutex::new(HashMap::new());
        assert!(segment_cache_get(&cache, "p").is_none());
        segment_cache_put(&cache, "p", Arc::new(vec![1, 2, 3]));
        assert_eq!(
            segment_cache_get(&cache, "p").as_deref(),
            Some(&vec![1, 2, 3])
        );
    }

    #[test]
    fn test_segment_cache_distinct_paths_dont_collide() {
        let cache: SegmentCache = Mutex::new(HashMap::new());
        segment_cache_put(&cache, "a", Arc::new(vec![1]));
        segment_cache_put(&cache, "b", Arc::new(vec![2]));
        assert_eq!(segment_cache_get(&cache, "a").as_deref(), Some(&vec![1]));
        assert_eq!(segment_cache_get(&cache, "b").as_deref(), Some(&vec![2]));
    }

    #[test]
    fn test_segment_cache_expires_after_ttl() {
        let cache: SegmentCache = Mutex::new(HashMap::new());
        // Insert with a synthetic already-expired timestamp instead of sleeping.
        cache.lock().unwrap().insert(
            "p".to_string(),
            (
                std::time::Instant::now() - SEGMENT_CACHE_TTL - std::time::Duration::from_secs(1),
                Arc::new(vec![1]),
            ),
        );
        assert!(segment_cache_get(&cache, "p").is_none());
    }

    #[test]
    fn test_ensure_allowed_host_matches() {
        let real_url = "https://cdnfr.orange.fr/live/ch1/seg-1.dash";
        assert!(ensure_allowed_host(real_url, &hosts(&["https://cdnfr.orange.fr"])).is_ok());
    }

    #[test]
    fn test_ensure_allowed_host_case_insensitive() {
        let real_url = "https://CDNfr.orange.fr/live/ch1/seg-1.dash";
        assert!(ensure_allowed_host(real_url, &hosts(&["https://cdnfr.orange.fr"])).is_ok());
    }

    #[test]
    fn test_ensure_allowed_host_rejects_disallowed_host() {
        // This is the exploit path: a request-path-controlled host that
        // doesn't match any CDN host the MPD referenced must be refused, not
        // silently dialed with the session cookie attached.
        let real_url = "https://evil.example/steal";
        assert!(ensure_allowed_host(real_url, &hosts(&["https://cdnfr.orange.fr"])).is_err());
    }

    #[test]
    fn test_ensure_allowed_host_rejects_unparseable_url() {
        assert!(ensure_allowed_host("not a url", &hosts(&["https://cdnfr.orange.fr"])).is_err());
    }

    #[test]
    fn test_ensure_allowed_host_supports_multi_cdn_failover() {
        // Broadpeak-style multi-CDN manifests list more than one host; both
        // must be dialable, not just whichever one the fetch URL used.
        let allowed = hosts(&["https://cdnfr.orange.fr", "https://cdn2fr.orange.fr"]);
        assert!(ensure_allowed_host("https://cdnfr.orange.fr/a.dash", &allowed).is_ok());
        assert!(ensure_allowed_host("https://cdn2fr.orange.fr/b.dash", &allowed).is_ok());
    }

    #[test]
    fn test_ensure_allowed_host_pins_scheme() {
        // A host the manifest only ever referenced over https must not be
        // dialable over plain http — that would replay cdn_headers (the
        // session cookie) in cleartext.
        let allowed = hosts(&["https://cdnfr.orange.fr"]);
        assert!(ensure_allowed_host("http://cdnfr.orange.fr/a.dash", &allowed).is_err());
    }

    #[test]
    fn test_extract_cdn_hosts_multiple_base_urls() {
        let mpd = r#"<MPD>
            <BaseURL serviceLocation="cdn1">https://cdnfr.orange.fr/live/ch1/</BaseURL>
            <BaseURL serviceLocation="cdn2">https://cdn2fr.orange.fr/live/ch1/</BaseURL>
        </MPD>"#;
        let found = extract_cdn_hosts(mpd);
        assert_eq!(
            found,
            hosts(&["https://cdnfr.orange.fr", "https://cdn2fr.orange.fr"])
        );
    }

    #[test]
    fn test_rewrite_mpd_allowlist_falls_back_to_fetch_host_when_no_absolute_urls() {
        // A manifest with only relative SegmentTemplate paths has no
        // scheme://host substrings at all — the fetch URL's own host must
        // still end up in the allowlist, or every segment 403s.
        let mpd = r#"<MPD><SegmentTemplate media="seg-$Number$.dash" /></MPD>"#;
        let mappings = Mutex::new(HashMap::new());
        let (_, found) = rewrite_mpd(
            mpd,
            "https://cdnfr.orange.fr/live/ch1/manifest.mpd",
            12345,
            &mappings,
        );
        assert!(found.contains("https://cdnfr.orange.fr"));
    }

    // ── $Number$-based audio addressing ─────────────────────────────────────

    fn sample_mpd(audio_t: u64) -> String {
        format!(
            r#"<MPD>
  <BaseURL>https://cdn.example.fr/live/ch1/dash/</BaseURL>
  <Period>
    <AdaptationSet contentType="audio" mimeType="audio/mp4">
      <SegmentTemplate timescale="48000"
                        initialization="ch1-$RepresentationID$.dash?tok=abc"
                        media="ch1-$RepresentationID$-$Time$.dash?tok=abc">
        <SegmentTimeline>
          <S t="{audio_t}" d="92160" r="15"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="audio_fra=104000" bandwidth="104000"></Representation>
      <Representation id="audio_qaa=104000" bandwidth="104000"></Representation>
    </AdaptationSet>
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="600"
                        initialization="ch1-$RepresentationID$.dash?tok=abc"
                        media="ch1-$RepresentationID$-$Time$.dash?tok=abc">
        <SegmentTimeline>
          <S t="1000000" d="1152" r="15"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="video=457600" bandwidth="457600"></Representation>
    </AdaptationSet>
    <AdaptationSet contentType="text" mimeType="application/mp4">
      <SegmentTemplate timescale="1000"
                        initialization="ch1-$RepresentationID$.dash?tok=abc"
                        media="ch1-$RepresentationID$-$Time$.dash?tok=abc">
        <SegmentTimeline>
          <S t="2000000" d="1920" r="15"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="textstream=8000" bandwidth="8000"></Representation>
    </AdaptationSet>
  </Period>
</MPD>"#
        )
    }

    #[test]
    fn test_number_mapping_rewrites_audio_and_video_but_not_text() {
        let mappings = Mutex::new(HashMap::new());
        let out = derive_and_rewrite_number_mappings(&sample_mpd(85_000_000_000_000), &mappings);

        assert!(out.contains("media=\"/cdnnum/$RepresentationID$/$Number$\""));
        // Both audio's and video's <S> entries are gone — the mechanism
        // isn't content-type-specific (see module doc).
        assert!(
            !out.contains(r#"<S t="85000000000000""#),
            "audio timeline entry should be gone: {out}"
        );
        assert!(
            !out.contains(r#"<S t="1000000" d="1152" r="15"/>"#),
            "video timeline entry should be gone: {out}"
        );
        // Text/subtitle tracks are out of scope entirely — untouched.
        assert!(out.contains(r#"media="ch1-$RepresentationID$-$Time$.dash?tok=abc""#));
        assert!(out.contains(r#"<S t="2000000" d="1920" r="15"/>"#));
        // initialization stays as the original CDN pattern (unchanged, still
        // routed through the existing /cdn/ passthrough).
        assert!(out.contains(r#"initialization="ch1-$RepresentationID$.dash?tok=abc""#));
    }

    #[test]
    fn test_number_mapping_established_and_reused_across_refreshes() {
        let mappings = Mutex::new(HashMap::new());
        let epoch_t = 85_000_000_000_000u64;

        let first = derive_and_rewrite_number_mappings(&sample_mpd(epoch_t), &mappings);
        // Cosmetic constant — ffmpeg doesn't consult it (see NumberMapping doc).
        assert!(
            first.contains(r#"startNumber="1""#),
            "first window: {first}"
        );

        // 2 segments later (t advances by 2 * 92160).
        let second =
            derive_and_rewrite_number_mappings(&sample_mpd(epoch_t + 2 * 92160), &mappings);
        assert!(
            second.contains(r#"startNumber="1""#),
            "second window: {second}"
        );

        let stored = mappings.lock().unwrap();
        let m = stored.get("audio_fra=104000").expect("mapping established");
        assert_eq!(m.duration, 92160);
        assert_eq!(
            m.latest_live_t,
            epoch_t + 2 * 92160,
            "latest_live_t must track every refresh"
        );
        assert_eq!(
            m.first_number, None,
            "no anchor until a real /cdnnum/ request arrives"
        );
    }

    /// The audio timeline Orange served for TF1 on 2027-01-01 around an ad
    /// break: segments cut short, one stretched, then back to the usual 92160.
    fn spliced_mpd(audio_t: u64) -> String {
        sample_mpd(audio_t).replace(
            &format!(r#"<S t="{audio_t}" d="92160" r="15"/>"#),
            &format!(
                r#"<S t="{audio_t}" d="92160" r="7"/><S d="2048"/><S d="47104"/><S d="135168"/><S d="92160" r="1"/><S d="14336"/><S d="77824"/><S d="92160" r="2"/>"#
            ),
        )
    }

    fn audio_time(number: u64, mappings: &NumberMappings) -> u64 {
        let route = format!("audio_fra=104000/{number}");
        let (path, _) = number_route_to_cdn_path(&route, mappings).expect("mapped");
        let after = path.rsplit_once("104000-").expect("segment url").1;
        after.split('.').next().unwrap().parse().unwrap()
    }

    // ffmpeg's dash demuxer spins on a live SegmentTimeline and then ignores
    // mpv's `stop`, so the next channel never loads. An ad break must not hand
    // it one, and every number must name a segment that exists.
    #[test]
    fn ad_break_in_the_first_manifest_is_addressed_by_number() {
        let mappings = Mutex::new(HashMap::new());
        let t0 = 85_000_000_000_000u64;
        let out = derive_and_rewrite_number_mappings(&spliced_mpd(t0), &mappings);

        assert!(!out.contains(&format!(r#"<S t="{t0}""#)), "{out}");
        assert!(out.contains(r#"duration="92160""#), "{out}");

        let served: Vec<u64> = (500..518).map(|n| audio_time(n, &mappings)).collect();
        let durations = [
            92160, 92160, 92160, 92160, 92160, 92160, 92160, 92160, 2048, 47104, 135168, 92160,
            92160, 14336, 77824, 92160, 92160,
        ];
        let mut expected = vec![t0];
        for d in durations {
            expected.push(expected.last().unwrap() + d);
        }
        assert_eq!(served, expected);
    }

    #[test]
    fn ad_break_starting_mid_playback_keeps_numbers_on_real_segments() {
        let mappings = Mutex::new(HashMap::new());
        let t0 = 85_000_000_000_000u64;
        derive_and_rewrite_number_mappings(&sample_mpd(t0), &mappings);
        assert_eq!(audio_time(500, &mappings), t0);

        // Eight segments later the window ends with the ad break.
        let t8 = t0 + 8 * 92160;
        let out = derive_and_rewrite_number_mappings(&spliced_mpd(t8), &mappings);
        assert!(!out.contains(&format!(r#"<S t="{t8}""#)), "{out}");

        assert_eq!(audio_time(508, &mappings), t8);
        let splice = t8 + 8 * 92160;
        assert_eq!(audio_time(516, &mappings), splice);
        assert_eq!(audio_time(517, &mappings), splice + 2048);
        assert_eq!(audio_time(518, &mappings), splice + 2048 + 47104);
        assert_eq!(audio_time(519, &mappings), splice + 2048 + 47104 + 135168);
    }

    // Past the last segment the manifest listed, the next start is a guess: an
    // ad break may have begun since. The proxy must refresh before fetching.
    #[test]
    fn number_past_the_known_timeline_asks_for_a_refresh() {
        let mappings = Mutex::new(HashMap::new());
        let t0 = 85_000_000_000_000u64;
        derive_and_rewrite_number_mappings(&sample_mpd(t0), &mappings);
        audio_time(500, &mappings);

        assert!(number_is_listed("audio_fra=104000/515", &mappings));
        assert!(!number_is_listed("audio_fra=104000/516", &mappings));
        derive_and_rewrite_number_mappings(&sample_mpd(t0 + 92160), &mappings);
        assert!(number_is_listed("audio_fra=104000/516", &mappings));
    }

    #[test]
    fn timeline_with_open_ended_repeat_passes_through() {
        let mappings = Mutex::new(HashMap::new());
        let mpd =
            sample_mpd(85_000_000_000_000).replace(r#"d="92160" r="15""#, r#"d="92160" r="-1""#);
        let out = derive_and_rewrite_number_mappings(&mpd, &mappings);
        assert!(out.contains(r#"d="92160" r="-1""#), "{out}");
        assert!(mappings.lock().unwrap().get("audio_fra=104000").is_none());
    }

    #[test]
    fn segment_history_does_not_grow_without_bound() {
        let mappings = Mutex::new(HashMap::new());
        let t0 = 85_000_000_000_000u64;
        for i in 0..2000 {
            derive_and_rewrite_number_mappings(&sample_mpd(t0 + i * 92160), &mappings);
            // Keep the anchor moving like a real player does.
            assert_eq!(audio_time(500 + i, &mappings), t0 + i * 92160);
        }
        let kept = mappings.lock().unwrap()["audio_fra=104000"].starts.len();
        assert!(kept < 400, "kept {kept} segments for a 30 s window");
    }

    #[test]
    fn test_number_mapping_lazily_anchors_on_first_dispatch_request() {
        let mappings = Mutex::new(HashMap::new());
        let epoch_t = 85_000_000_000_000u64;
        derive_and_rewrite_number_mappings(&sample_mpd(epoch_t), &mappings);

        // ffmpeg's first request can be any number (it doesn't read our
        // advertised startNumber — see NumberMapping doc). Whatever it asks
        // for first is anchored to the current live edge (latest_live_t).
        let (cdn_path, delay) = number_route_to_cdn_path("audio_fra=104000/3", &mappings)
            .expect("mapping exists for this repid");
        assert_eq!(
            cdn_path,
            format!(
                "https/cdn.example.fr/live/ch1/dash/ch1-audio_fra=104000-{}.dash?tok=abc",
                epoch_t
            ),
            "first-ever request is treated as the live edge, whatever number it names"
        );
        assert!(delay.is_zero(), "anchoring request must not be throttled");

        // The next sequential number continues from that anchor.
        let (cdn_path2, delay2) = number_route_to_cdn_path("audio_fra=104000/4", &mappings)
            .expect("mapping exists for this repid");
        assert_eq!(
            cdn_path2,
            format!(
                "https/cdn.example.fr/live/ch1/dash/ch1-audio_fra=104000-{}.dash?tok=abc",
                epoch_t + 92160
            )
        );
        assert!(
            delay2.is_zero(),
            "one segment ahead is within the prefetch margin"
        );
    }

    #[test]
    fn test_number_mapping_reanchors_on_gross_drift() {
        let mappings = Mutex::new(HashMap::new());
        let epoch_t = 85_000_000_000_000u64;
        derive_and_rewrite_number_mappings(&sample_mpd(epoch_t), &mappings);

        // Anchor at number=1 -> the manifest's live t.
        assert_eq!(audio_time(1, &mappings), epoch_t);

        // Live edge jumps far ahead of the established anchor — beyond
        // REANCHOR_TOLERANCE_SECONDS worth of ticks (600s * 48000 = 28.8M
        // ticks) — simulating ffmpeg reconnecting/reseeking with a fresh
        // independent number derivation.
        let tolerance_ticks = REANCHOR_TOLERANCE_SECONDS * 48000;
        let jumped_t = epoch_t + tolerance_ticks * 3;
        derive_and_rewrite_number_mappings(&sample_mpd(jumped_t), &mappings);

        // Same number as before (1) now implies a `t` far from the new live
        // edge -> must re-anchor rather than keep serving the stale value.
        let (cdn_path, _delay) = number_route_to_cdn_path("audio_fra=104000/1", &mappings).unwrap();
        assert_eq!(
            cdn_path,
            format!(
                "https/cdn.example.fr/live/ch1/dash/ch1-audio_fra=104000-{}.dash?tok=abc",
                jumped_t
            ),
            "must re-anchor to the new live edge on gross drift"
        );
    }

    #[test]
    fn test_number_mapping_does_not_reanchor_within_tolerance() {
        let mappings = Mutex::new(HashMap::new());
        let epoch_t = 85_000_000_000_000u64;
        derive_and_rewrite_number_mappings(&sample_mpd(epoch_t), &mappings);
        number_route_to_cdn_path("audio_fra=104000/1", &mappings).unwrap();

        // Live edge advances normally (a few segments, well inside
        // tolerance) — the anchor must NOT move.
        derive_and_rewrite_number_mappings(&sample_mpd(epoch_t + 5 * 92160), &mappings);
        assert_eq!(
            audio_time(7, &mappings),
            epoch_t + 6 * 92160,
            "normal sequential playback must not trigger a re-anchor"
        );
    }

    // Regression test for a live-reproduced bug: ffmpeg's dash demuxer does
    // not just pick a small/near-1 number for its first $Number$ request —
    // observed live, it independently derives a number whose implied
    // `$Time$` (number * duration) is *larger* than the real live edge (by
    // ~25.6h worth of ticks, consistently, across sessions — see the
    // NumberMapping doc comment). The original `u64`-based anchor formula
    // (`latest_live_t.saturating_sub((number-1)*duration)`) silently
    // clamped to 0 in that case instead of the true negative value,
    // producing a wrong anchor that made every request 404 and re-anchor
    // every single time (visible live as a WARN spam of
    // "re-anchoring ... -> epoch_t=0"). This locks in the fix (i128 anchor).
    #[test]
    fn test_number_mapping_anchors_correctly_when_first_number_implies_time_past_live_edge() {
        let mappings = Mutex::new(HashMap::new());
        let live_t = 85_722_323_698_363u64;
        derive_and_rewrite_number_mappings(&sample_mpd(live_t), &mappings);

        // Mirrors the real ffmpeg request: number * duration is ~4.4e9
        // ticks (~25.6h) past `live_t`.
        let huge_number = 930_194_760u64;
        let (cdn_path, _delay) =
            number_route_to_cdn_path(&format!("audio_fra=104000/{huge_number}"), &mappings)
                .expect("must anchor and resolve, not silently clamp to $Time$=0");
        assert_eq!(
            cdn_path,
            format!(
                "https/cdn.example.fr/live/ch1/dash/ch1-audio_fra=104000-{live_t}.dash?tok=abc",
            ),
            "the very first request must resolve to the live edge, not epoch_t=0"
        );

        // The next sequential number must NOT trigger a spurious re-anchor —
        // this is exactly what looped forever in the live bug.
        let (cdn_path2, _delay2) =
            number_route_to_cdn_path(&format!("audio_fra=104000/{}", huge_number + 1), &mappings)
                .unwrap();
        assert_eq!(
            cdn_path2,
            format!(
                "https/cdn.example.fr/live/ch1/dash/ch1-audio_fra=104000-{}.dash?tok=abc",
                live_t + 92160
            )
        );
    }

    #[test]
    fn test_number_route_to_cdn_path_unknown_repid_is_none() {
        let mappings: NumberMappings = Mutex::new(HashMap::new());
        assert!(number_route_to_cdn_path("nonexistent=1/1", &mappings).is_none());
    }

    /// 1.92 s segments, a 16-segment window starting at `live_t`.
    fn uniform_mapping(live_t: u64) -> NumberMapping {
        let starts: Vec<u64> = (0..16).map(|i| live_t + i * 92160).collect();
        let pattern = "https://x/$RepresentationID$-$Time$".to_string();
        NumberMapping::new(92160, 48000, pattern, &starts)
    }

    #[test]
    fn test_number_mapping_resolve_url_anchors_then_reuses() {
        let live_t = 85_000_000_000_000u64;
        let mut m = uniform_mapping(live_t);
        // First call anchors: number=3 is treated as "now" (latest_live_t).
        assert_eq!(
            m.resolve_url("audio_fra=104000", 3).unwrap().0,
            format!("https://x/audio_fra=104000-{live_t}")
        );
        // Subsequent calls reuse the anchor.
        assert_eq!(
            m.resolve_url("audio_fra=104000", 4).unwrap().0,
            format!("https://x/audio_fra=104000-{}", live_t + 92160)
        );
    }

    // Regression test for a live-reproduced bug: with $Number$+duration
    // addressing (no <SegmentTimeline>), ffmpeg's dash demuxer doesn't
    // self-limit its buffering against the live edge. Live-tested: an
    // initial burst requested 19 segments (36s of content) in the first 4
    // real seconds, ran past the CDN's 30s timeShiftBufferDepth, then
    // hammered forward at ~8.5 req/s into a permanent 404 wall. This locks
    // in the fix: resolve_url must report an increasing delay for requests
    // that run ahead of the live edge, so dispatch sleeps them back onto a
    // real-time pace instead of forwarding them straight into a 404.
    #[test]
    fn test_number_mapping_throttles_requests_ahead_of_live_edge() {
        let live_t = 85_000_000_000_000u64;
        let mut m = uniform_mapping(live_t);
        // Anchor at number=1 -> 0s ahead, no delay.
        let (_, delay1) = m.resolve_url("r", 1).unwrap();
        assert!(delay1.is_zero());

        // Within MAX_PREFETCH_AHEAD_SECONDS (6s ~= 3 segments) -> no delay.
        let (_, delay3) = m.resolve_url("r", 3).unwrap();
        assert!(
            delay3.is_zero(),
            "2 segments (3.84s) ahead should not throttle"
        );

        // 6 segments ahead (9.6s) -> throttled by (ahead - margin), not capped.
        let (_, delay6) = m.resolve_url("r", 6).unwrap();
        let expected6 =
            5.0 * 92160.0 / 48000.0 - MAX_PREFETCH_AHEAD_SECONDS + PUBLISH_JITTER_MARGIN_SECONDS; // 4.1s
        assert!(
            (delay6.as_secs_f64() - expected6).abs() < 0.01,
            "expected ~{expected6:.2}s, got {:.2}s",
            delay6.as_secs_f64()
        );

        // 19 segments ahead (36.48s), mirroring the live burst -> the
        // uncapped delay would be ~28.6s, so this must hit the hard cap.
        let (_, delay19) = m.resolve_url("r", 19).unwrap();
        assert_eq!(delay19.as_secs_f64(), MAX_THROTTLE_DELAY_SECONDS);
    }

    // Regression test for the feedback-loop bug in the first version of the
    // throttle fix: it computed "ahead" against `latest_live_t`, which only
    // updates when the client polls /manifest.mpd — but throttling a
    // segment response can itself delay that poll, so `latest_live_t` falls
    // further behind real time on every throttled request, making the next
    // delay longer than the last (1.7s, 3.6s, 5.5s, 7.4s, ... observed
    // live). This locks in the fix: the throttle must use a wall-clock
    // extrapolation from the anchor, not the polled value, so a stale
    // `latest_live_t` (simulated here via a backdated anchor instant, with
    // `latest_live_t` deliberately left untouched) doesn't inflate the delay.
    #[test]
    fn test_number_mapping_throttle_does_not_grow_from_stale_latest_live_t() {
        let live_t = 85_000_000_000_000u64;
        let mut m = uniform_mapping(live_t);
        // Anchor at number=1: by construction this resolves to exactly
        // live_t (0s ahead) — anchoring always makes the anchoring request
        // itself land on the live edge, whatever number it names.
        let (_, anchor_delay) = m.resolve_url("r", 1).unwrap();
        assert!(anchor_delay.is_zero());

        // number=10, 9 segments past the anchor (~17.3s ahead) -> throttled.
        let ahead_for_10 = 9.0 * 92160.0 / 48000.0;
        let (_, first_delay) = m.resolve_url("r", 10).unwrap();
        let expected_first_delay = (ahead_for_10 - MAX_PREFETCH_AHEAD_SECONDS
            + PUBLISH_JITTER_MARGIN_SECONDS)
            .clamp(0.0, MAX_THROTTLE_DELAY_SECONDS);
        assert!(
            (first_delay.as_secs_f64() - expected_first_delay).abs() < 0.01,
            "expected ~{expected_first_delay:.2}s, got {:.2}s",
            first_delay.as_secs_f64()
        );

        // Simulate that ~17.3s of real elapsed time actually passed (as if
        // request #10's delay was really slept out) by backdating the anchor
        // instant — WITHOUT updating latest_live_t, exactly like a client
        // whose manifest poll got delayed behind the throttled response.
        // number=11 (one more segment, ~1.9s past number=10) should now be
        // current, not ahead — the extrapolated estimate must reflect that
        // even though latest_live_t is still the original stale value.
        m.anchor_wall_clock =
            Some(std::time::Instant::now() - std::time::Duration::from_secs_f64(ahead_for_10));
        let (_, second_delay) = m.resolve_url("r", 11).unwrap();
        assert!(
            second_delay.is_zero(),
            "must not throttle based on a stale latest_live_t: got {:.2}s",
            second_delay.as_secs_f64()
        );
    }
}
