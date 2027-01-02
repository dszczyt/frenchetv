use crate::drm::DrmProxy;
use crate::player::preview_capture::MpvPreviewCapture;
use crate::screens::otp::OtpAction;
use crate::screens::player::PlayerAction;
use crate::screens::setup::SetupAction;
use crate::screens::{OtpScreen, PlayerScreen, PushWaitScreen, RestoringScreen, SetupScreen};
use frenchetv_core::last_channel;
use frenchetv_core::preview::{Scheduler, SchedulerConfig};
use frenchetv_core::redact;
use frenchetv_core::session as keyring_session;
use frenchetv_core::{
    AuthPhase, Channel, Config, Operator, OperatorError, OperatorKind, OperatorRegistry, StreamUrl,
};
use std::collections::HashMap;
use std::sync::{mpsc, Arc, Mutex};
use tokio::sync::Mutex as TokioMutex;
use ui_shared::guide::{GuideAction, GuideScreen};

type SharedOperator = Arc<TokioMutex<Box<dyn Operator>>>;
/// Shared logo cache: logo_url → decoded egui texture.
pub type LogoCache = Arc<Mutex<HashMap<String, egui::TextureHandle>>>;

/// Messages sent from Tokio tasks back to the UI thread.
enum AsyncMsg {
    AuthErr(String),
    /// Operator requires mobile push approval — show the push-wait screen.
    PushAuthPending,
    /// Operator requires a one-time code; show the OTP entry screen. The code
    /// the user types is sent back through `responder`.
    OtpRequired {
        responder: tokio::sync::oneshot::Sender<String>,
    },
    /// Authentication + channel fetch both succeeded.
    ChannelsOk {
        channels: Vec<Channel>,
        operator: SharedOperator,
        session_token: Option<String>,
        kind_str: String,
        username: String,
    },
    ChannelsErr(String),
    StreamOk {
        stream: StreamUrl,
        /// `App::stream_generation` when this stream was asked for.
        generation: u64,
    },
    /// The stream could not be resolved, or its DRM proxy could not start.
    StreamErr {
        err: String,
        generation: u64,
    },
    /// DRM proxy started; pass proxy_mpd_url to mpv instead of the real stream URL.
    DrmProxyReady {
        proxy_mpd_url: String,
        proxy: Box<DrmProxy>,
        generation: u64,
    },
    /// A 401/403 was received after login — session is invalid, must re-authenticate.
    SessionExpired,
    /// Bouygues KS missing/expired while resolving — re-run the WebView login,
    /// then retry this channel. Single-flighted by `App::btv_refreshing`.
    BtvSessionExpired {
        channel: Box<Channel>,
    },
    /// The B.tv re-login finished. `ok` → retry `channel`; else show `err`.
    BtvRefreshDone {
        ok: bool,
        err: Option<String>,
        channel: Box<Channel>,
    },
    /// Background Widevine CDM download finished.
    WidevineDone,
    /// Background Widevine CDM download failed.
    WidevineErr(String),
    /// Schedule data arrived. Best-effort: the guide works without it.
    EpgOk(Box<frenchetv_core::EpgData>),
    /// A companion KS push to a TV finished — the message to show the user.
    PairResult(String),
}

enum Screen {
    /// A saved session is being validated + the channel list fetched. Only
    /// entered when `Config` already names an operator — never shows the
    /// operator picker while that restore is in flight (see `App::new`).
    Restoring(RestoringScreen),
    Setup(SetupScreen),
    PushWait(PushWaitScreen),
    Otp(OtpScreen),
    Guide(Box<GuideScreen>),
    Player(Box<PlayerScreen>),
}

pub struct App {
    force_software_renderer: bool,
    /// Keep the DRM proxy alive while playback is active (Drop closes it).
    /// Declared before the players, so that quitting closes it first: see
    /// `DASH_STOP_GRACE_SECS`.
    _drm_proxy: Option<Box<DrmProxy>>,
    screen: Screen,
    channels: Vec<Channel>,
    current_operator: Option<SharedOperator>,
    /// (kind_str, username) of the active session — used to clear credentials on expiry.
    current_session: Option<(String, String)>,
    /// Decoded channel logos, populated asynchronously after channel list loads.
    logos: LogoCache,
    /// Preview pipeline for the guide. `None` until an operator is available.
    preview_capture: Option<MpvPreviewCapture>,
    preview_scheduler: Scheduler,
    /// The focused row's live stream: a real player, already running, drawn
    /// into the row instead of fullscreen. Selecting the channel promotes this
    /// very player rather than resolving the stream again.
    live: Option<Box<PlayerScreen>>,
    live_channel: Option<String>,
    /// The guide, set aside while a channel plays fullscreen.
    ///
    /// Rebuilding it on the way back lost the schedule — which only ever
    /// arrives once, on `EpgOk` — along with every captured preview, the
    /// scroll position and the focused row.
    stashed_guide: Option<Box<GuideScreen>>,
    /// Kept here, not only in the guide. The schedule arrives once and may
    /// land while a channel is fullscreen, when there is no guide on screen to
    /// receive it.
    epg: frenchetv_core::EpgData,
    /// Set by the guide when a channel is chosen; acted on after the screen
    /// match, which is the only place the old screen can be moved out.
    pending_play: Option<(Box<Channel>, Option<egui::Rect>)>,
    /// Bumped on every stream request, and on entering or leaving fullscreen. A
    /// stream resolved for a channel the user has since left must not be loaded —
    /// otherwise walking the list, or zapping, plays whichever channel's licence
    /// exchange happened to finish last.
    stream_generation: u64,
    /// Focus must hold still before a stream is started. Without it, running
    /// the D-pad down the list would start and abandon a stream per row.
    focus_since: Option<(String, std::time::Instant)>,
    /// TTL (hours) for the on-disk logo cache — from `Config.cache.logo_ttl_hours`.
    logo_ttl_hours: u32,
    /// Single-flight guard for the B.tv re-login: guide previews and the player
    /// can all hit an expired KS at once, but only one login window should open.
    btv_refreshing: bool,
    /// Companion pairing: the `ip:port` of a TV to push the B.tv KS to, and the
    /// last status line to show under the pairing window.
    pair_tv_addr: String,
    pair_status: String,
    tx: mpsc::SyncSender<AsyncMsg>,
    rx: mpsc::Receiver<AsyncMsg>,
    rt: tokio::runtime::Runtime,
    egui_ctx: egui::Context,
    /// Channel back to the auth task waiting for the user's one-time code.
    pending_otp: Option<tokio::sync::oneshot::Sender<String>>,
    /// Reopen the last channel when the first channel list arrives. Once per
    /// launch: an operator can answer a channel it refuses with "invalid
    /// session", and reopening it after each login would never end.
    reopen_last_channel: bool,
    /// What `last_channel` holds, so it is written on a change and not per frame.
    saved_channel: Option<String>,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let (tx, rx) = mpsc::sync_channel(16);
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let logos: LogoCache = Arc::new(Mutex::new(HashMap::new()));
        let config = Config::load().unwrap_or_default();
        let logo_ttl_hours = config.cache.logo_ttl_hours;

        egui_extras::install_image_loaders(&cc.egui_ctx);
        crate::theme::install(&cc.egui_ctx);

        let force_software_renderer = std::env::args().any(|a| a == "--force-software-renderer");
        if force_software_renderer {
            tracing::info!("renderer: forced software mode via --force-software-renderer");
        }

        // Resolve *before* picking the initial screen: an operator is already
        // configured only if all three of these line up. When they do, start on
        // `Restoring` instead of `Setup` — the operator picker must not flash up
        // for a user who already has one configured (see `Screen::Restoring` doc).
        let kind_str = config.operator.kind.clone();
        let username = config.operator.username.clone();
        let restore = (!kind_str.is_empty() && !username.is_empty())
            .then(|| OperatorKind::from_config_str(&kind_str))
            .flatten()
            .and_then(|kind| {
                keyring_session::load_session(&kind_str, &username)
                    .map(|token| (kind, kind_str.clone(), username.clone(), token))
            });

        // Webview-login operators (Bouygues) keep no keyring token; they are
        // restored when their KS store exists — the WebView cookies re-mint a
        // fresh KS silently if it has expired.
        let webview_restore = restore
            .is_none()
            .then(|| OperatorKind::from_config_str(&kind_str))
            .flatten()
            .filter(|kind| kind.uses_webview_login())
            .filter(|_| {
                frenchetv_core::operator::bouygues::subscriber_ks_path()
                    .is_some_and(|p| p.is_file())
            });

        let app = Self {
            screen: if restore.is_some() || webview_restore.is_some() {
                Screen::Restoring(RestoringScreen::new())
            } else {
                Screen::Setup(SetupScreen::new())
            },
            channels: Vec::new(),
            current_operator: None,
            current_session: None,
            logos,
            preview_capture: None,
            preview_scheduler: Scheduler::new(SchedulerConfig::default()),
            live: None,
            live_channel: None,
            stashed_guide: None,
            pending_play: None,
            epg: frenchetv_core::EpgData::default(),
            stream_generation: 0,
            focus_since: None,
            logo_ttl_hours,
            btv_refreshing: false,
            pair_tv_addr: String::new(),
            pair_status: String::new(),
            tx,
            rx,
            rt,
            egui_ctx: cc.egui_ctx.clone(),
            force_software_renderer,
            _drm_proxy: None,
            pending_otp: None,
            reopen_last_channel: true,
            saved_channel: None,
        };

        if let Some((kind, kind_str, username, token)) = restore {
            app.start_restore_session(kind, kind_str, username, token);
        } else if let Some(kind) = webview_restore {
            app.start_webview_login(kind, false);
        }

        // Download Widevine CDM in the background if not already present.
        if !crate::widevine::is_installed() {
            app.start_download_widevine();
        } else {
            tracing::info!(
                "widevine: CDM already present at {:?}",
                crate::widevine::cdm_path()
            );
        }

        app
    }

    /// Spawn concurrent logo fetches (max 20 in-flight) for all channels that
    /// have a logo_url. Decoded textures are inserted into the shared LogoCache;
    /// each insertion triggers a repaint so the UI updates incrementally.
    fn start_fetch_logos(&self, channels: Vec<Channel>) {
        let logos = Arc::clone(&self.logos);
        let ctx = self.egui_ctx.clone();
        let logo_ttl_hours = self.logo_ttl_hours;
        self.rt.spawn(async move {
            let client = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(10))
                .build()
                .unwrap_or_default();

            let sem = Arc::new(tokio::sync::Semaphore::new(20));
            let mut set = tokio::task::JoinSet::new();

            // Deduplicate URLs across channels.
            let mut seen = std::collections::HashSet::new();
            for url in channels.into_iter().filter_map(|c| c.logo_url) {
                if seen.insert(url.clone()) {
                    let client = client.clone();
                    let logos = Arc::clone(&logos);
                    let ctx = ctx.clone();
                    let sem = Arc::clone(&sem);
                    set.spawn(async move {
                        let _permit = sem.acquire().await.ok()?;
                        let bytes =
                            frenchetv_core::logo_cache::fetch_logo(&client, &url, logo_ttl_hours)
                                .await
                                .ok()?;
                        let img = image::load_from_memory(&bytes).ok()?;
                        let rgba = img.to_rgba8();
                        let (w, h) = rgba.dimensions();
                        let pixels: Vec<egui::Color32> = rgba
                            .pixels()
                            .map(|p| egui::Color32::from_rgba_unmultiplied(p[0], p[1], p[2], p[3]))
                            .collect();
                        let texture = ctx.load_texture(
                            url.as_str(),
                            egui::ColorImage {
                                size: [w as usize, h as usize],
                                pixels,
                            },
                            egui::TextureOptions::LINEAR,
                        );
                        logos.lock().ok()?.insert(url, texture);
                        ctx.request_repaint();
                        Some(())
                    });
                }
            }
            while set.join_next().await.is_some() {}
        });
    }

    fn start_download_widevine(&self) {
        let tx = self.tx.clone();
        let ctx = self.egui_ctx.clone();
        self.rt.spawn(async move {
            tracing::info!("widevine: starting CDM download");
            match crate::widevine::install().await {
                Ok(()) => {
                    tracing::info!("widevine: CDM installed successfully");
                    let _ = tx.send(AsyncMsg::WidevineDone);
                }
                Err(e) => {
                    tracing::warn!("widevine: CDM download failed: {}", e);
                    let _ = tx.send(AsyncMsg::WidevineErr(e.to_string()));
                }
            }
            ctx.request_repaint();
        });
    }

    fn start_restore_session(
        &self,
        kind: OperatorKind,
        kind_str: String,
        username: String,
        token: String,
    ) {
        let tx = self.tx.clone();
        let ctx = self.egui_ctx.clone();
        self.rt.spawn(async move {
            let mut op = OperatorRegistry::build(&kind);
            if let Err(e) = op.restore_session(&token).await {
                tracing::info!("Session restore failed ({}); showing setup screen", e);
                keyring_session::clear_session(&kind_str, &username);
                // Must send something here: the app started on `Screen::Restoring`
                // (no operator picker) precisely because a saved session looked
                // usable — if this branch returns silently, that screen has no
                // other way to know the restore failed and is stuck forever.
                let _ = tx.send(AsyncMsg::SessionExpired);
                ctx.request_repaint();
                return;
            }
            match op.fetch_channels().await {
                Ok(channels) => {
                    let session_token = op.session_token().map(str::to_string);
                    let shared = Arc::new(TokioMutex::new(op));
                    let _ = tx.send(AsyncMsg::ChannelsOk {
                        channels,
                        operator: shared,
                        session_token,
                        kind_str,
                        username,
                    });
                }
                Err(OperatorError::InvalidCredentials) => {
                    let _ = tx.send(AsyncMsg::SessionExpired);
                }
                Err(e) => {
                    let _ = tx.send(AsyncMsg::ChannelsErr(e.to_string()));
                }
            }
            ctx.request_repaint();
        });
    }

    fn start_auth(
        &self,
        kind: OperatorKind,
        username: String,
        password: String,
        extra: Option<String>,
    ) {
        let tx = self.tx.clone();
        let ctx = self.egui_ctx.clone();
        let kind_str = kind.config_str().to_string();
        self.rt.spawn(async move {
            let mut op = OperatorRegistry::build(&kind);
            if let Some(extra) = extra.as_deref() {
                op.set_extra_credential(extra);
            }

            // Drive the (possibly multi-step) auth flow to completion. Each phase
            // method returns the next AuthPhase; loop until `Done`.
            let mut phase = if op.uses_phased_auth() {
                match op.begin_auth(&username).await {
                    Ok(p) => p,
                    Err(e) => {
                        let _ = tx.send(AsyncMsg::AuthErr(e.to_string()));
                        ctx.request_repaint();
                        return;
                    }
                }
            } else {
                match op.authenticate(&username, &password).await {
                    Ok(()) => AuthPhase::Done,
                    Err(e) => {
                        let _ = tx.send(AsyncMsg::AuthErr(e.to_string()));
                        ctx.request_repaint();
                        return;
                    }
                }
            };

            loop {
                let next = match phase {
                    AuthPhase::Done => break,
                    AuthPhase::Password => op.complete_auth_password(&password).await,
                    AuthPhase::Push => {
                        let _ = tx.send(AsyncMsg::PushAuthPending);
                        ctx.request_repaint();
                        op.wait_for_push_auth(&password).await
                    }
                    AuthPhase::Otp => {
                        // Ask the UI for the one-time code; await the user's reply.
                        let (code_tx, code_rx) = tokio::sync::oneshot::channel::<String>();
                        let _ = tx.send(AsyncMsg::OtpRequired { responder: code_tx });
                        ctx.request_repaint();
                        match code_rx.await {
                            Ok(code) => op.submit_otp(&code).await,
                            Err(_) => return, // user cancelled OTP entry
                        }
                    }
                };
                phase = match next {
                    Ok(p) => p,
                    Err(e) => {
                        let _ = tx.send(AsyncMsg::AuthErr(e.to_string()));
                        ctx.request_repaint();
                        return;
                    }
                };
            }

            match op.fetch_channels().await {
                Ok(channels) => {
                    let session_token = op.session_token().map(str::to_string);
                    let shared = Arc::new(TokioMutex::new(op));
                    let _ = tx.send(AsyncMsg::ChannelsOk {
                        channels,
                        operator: shared,
                        session_token,
                        kind_str,
                        username,
                    });
                }
                Err(OperatorError::InvalidCredentials) => {
                    let _ = tx.send(AsyncMsg::SessionExpired);
                }
                Err(e) => {
                    let _ = tx.send(AsyncMsg::ChannelsErr(e.to_string()));
                }
            }
            ctx.request_repaint();
        });
    }

    /// Sign in through the operator's embedded WebView (Bouygues), then fetch
    /// channels. The helper opens its own window and blocks, so it runs on a
    /// blocking thread; on success the rebuilt operator reads the fresh KS.
    fn start_webview_login(&self, kind: OperatorKind, login: bool) {
        let tx = self.tx.clone();
        let ctx = self.egui_ctx.clone();
        let kind_str = kind.config_str().to_string();
        self.rt.spawn(async move {
            // On restore (`login` false) the KS store already exists; skip the
            // window and go straight to the channel list (it uses the anonymous
            // KS, and playback refreshes the subscriber KS on demand).
            if login {
                match tokio::task::spawn_blocking(|| crate::btv_login::run(false)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        let _ = tx.send(AsyncMsg::AuthErr(e));
                        ctx.request_repaint();
                        return;
                    }
                    Err(e) => {
                        let _ = tx.send(AsyncMsg::AuthErr(e.to_string()));
                        ctx.request_repaint();
                        return;
                    }
                }
            }
            let op = OperatorRegistry::build(&kind);
            match op.fetch_channels().await {
                Ok(channels) => {
                    let _ = tx.send(AsyncMsg::ChannelsOk {
                        channels,
                        operator: Arc::new(TokioMutex::new(op)),
                        session_token: None,
                        kind_str,
                        username: String::new(),
                    });
                }
                Err(e) => {
                    let _ = tx.send(AsyncMsg::ChannelsErr(e.to_string()));
                }
            }
            ctx.request_repaint();
        });
    }

    /// Re-run the B.tv WebView login (refresh mode, so the stale KS is rejected)
    /// and report back so the failed channel can be retried. Silent when the
    /// WebView cookies are still good; shows the login otherwise.
    fn start_btv_refresh(&self, channel: Channel) {
        let tx = self.tx.clone();
        let ctx = self.egui_ctx.clone();
        self.rt.spawn(async move {
            let (ok, err) = match tokio::task::spawn_blocking(|| crate::btv_login::run(true)).await
            {
                Ok(Ok(())) => (true, None),
                Ok(Err(e)) => (false, Some(e)),
                Err(e) => (false, Some(e.to_string())),
            };
            let _ = tx.send(AsyncMsg::BtvRefreshDone {
                ok,
                err,
                channel: Box::new(channel),
            });
            ctx.request_repaint();
        });
    }

    /// Resolve for the player on screen, superseding any request still in flight.
    fn start_resolve_stream(&mut self, channel: Channel) {
        self.stream_generation = self.stream_generation.wrapping_add(1);
        let generation = self.stream_generation;
        let tx = self.tx.clone();
        let ctx = self.egui_ctx.clone();
        let op = match &self.current_operator {
            Some(op) => op.clone(),
            None => {
                tracing::error!("resolve_stream called with no operator");
                return;
            }
        };
        // Not the id: for Orange it is a piece of the stream URL path.
        tracing::debug!("resolve_stream: starting for channel '{}'", channel.name);
        self.rt.spawn(async move {
            let result = {
                let op = op.lock().await;
                op.resolve_stream(&channel).await
            };
            match result {
                Ok(stream) => {
                    tracing::debug!("resolve_stream: ok → {}", redact::url(stream.url.as_str()));
                    let _ = tx.send(AsyncMsg::StreamOk { stream, generation });
                }
                Err(OperatorError::InvalidCredentials) => {
                    tracing::warn!("resolve_stream: 401/403 → SessionExpired");
                    let _ = tx.send(AsyncMsg::SessionExpired);
                }
                Err(OperatorError::SessionExpired(_)) => {
                    // Bouygues KS missing/expired/rejected — re-run the WebView
                    // login (silent via persisted cookies) and retry this channel.
                    tracing::info!("resolve_stream: B.tv session expired → refresh");
                    let _ = tx.send(AsyncMsg::BtvSessionExpired {
                        channel: Box::new(channel),
                    });
                }
                Err(e) => {
                    // Print full source chain to expose the root transport error.
                    let mut msg = format!("{}", e);
                    let mut src: Option<&dyn std::error::Error> = std::error::Error::source(&e);
                    while let Some(cause) = src {
                        msg.push_str(&format!(" → {}", cause));
                        src = cause.source();
                    }
                    tracing::error!("resolve_stream error: {}", msg);
                    let _ = tx.send(AsyncMsg::StreamErr {
                        err: msg,
                        generation,
                    });
                }
            }
            ctx.request_repaint();
        });
    }

    /// Start the Widevine DRM pipeline for a protected stream:
    /// 1. Open CDM, initialize it.
    /// 2. Fetch the DASH MPD to get the PSSH (or use `protection.pssh` if available).
    /// 3. Do the license exchange.
    /// 4. Start the local HTTP proxy.
    /// 5. Send `DrmProxyReady` so the player can start mpv against the proxy URL.
    fn start_drm_proxy(&self, stream: StreamUrl, generation: u64) {
        use crate::drm::cdm::CdmHandle;
        use crate::drm::{fmp4, license, proxy};

        let tx = self.tx.clone();
        let ctx = self.egui_ctx.clone();

        self.rt.spawn(async move {
            let fail = |err: String| {
                let _ = tx.send(AsyncMsg::StreamErr { err, generation });
                ctx.request_repaint();
            };

            let protection = match stream.protection.as_ref() {
                Some(p) => p.clone(),
                None => {
                    return fail("stream has no protection data".into());
                }
            };

            // --- 1. Open and initialize CDM ---
            let cdm_path = crate::widevine::cdm_path();
            let cdm_path_str = cdm_path.to_string_lossy().into_owned();
            let mut cdm_handle = match CdmHandle::open(&cdm_path_str) {
                Ok(h) => h,
                Err(e) => {
                    return fail(format!("CDM open failed: {}", e));
                }
            };
            if let Err(e) = cdm_handle.initialize() {
                return fail(format!("CDM init failed: {}", e));
            }
            let cdm = std::sync::Arc::new(std::sync::Mutex::new(cdm_handle));

            // --- 2. Fetch MPD and extract PSSH ---
            // Use a cookie-store-enabled client so any Broadpeak session cookies set
            // by the CDN during the manifest fetch are automatically included in the
            // proxy's subsequent segment requests (same client instance).
            let mpd_url = stream.url.to_string();
            tracing::info!("DRM: stream on {}", redact::url(&mpd_url));
            let cdn_client = match reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .cookie_store(true)
                .build()
            {
                Ok(c) => c,
                Err(e) => {
                    return fail(format!("CDN client build failed: {}", e));
                }
            };

            let mut req = cdn_client.get(&mpd_url);
            for (k, v) in &stream.headers {
                req = req.header(k.as_str(), v.as_str());
            }
            let mpd_resp = match req.send().await {
                Ok(r) => r,
                Err(e) => {
                    return fail(format!("MPD fetch failed: {}", e.without_url()));
                }
            };
            // Log the names of the session cookies the CDN set (they are now in
            // cdn_client's jar). Never their values.
            for cookie in mpd_resp.cookies() {
                tracing::info!("DRM: CDN Set-Cookie during MPD fetch: {}", cookie.name());
            }

            // Capture the final URL *before* consuming the response body — reqwest
            // follows 307 redirects automatically, so the CDN may have redirected
            // e.g. from `.../1-64/...` to `.../CDN_1/3/...`.  Segment URLs in the
            // MPD are relative to the final URL, not the original request URL.
            let final_mpd_url = mpd_resp.url().to_string();
            if final_mpd_url != mpd_url {
                tracing::info!(
                    "DRM: MPD redirected: {} → {}",
                    redact::url(&mpd_url),
                    redact::url(&final_mpd_url)
                );
            }

            let mpd_text = match mpd_resp.text().await {
                Ok(t) => t,
                Err(e) => {
                    return fail(format!("MPD read failed: {}", e.without_url()));
                }
            };

            tracing::info!(
                "widevine: protection license_server={} pssh={:?} mpd_len={}",
                redact::url(&protection.la_url),
                protection
                    .pssh
                    .as_ref()
                    .map(|p| format!("{} bytes", p.len())),
                mpd_text.len()
            );

            // ── Fetch init segment: extract Widevine PSSH for license exchange ──
            // The init segment's moov/pssh (authored by Orange) contains the full
            // WidevineCencHeader with provider/content_id fields that the license
            // server requires to return the correct content key.  Our hand-built PSSH
            // (from cenc:default_KID only) causes the server to return a key under a
            // different ID, producing CDM NoKey errors.
            let init_pssh: Option<Vec<u8>> =
                if let Some(probe_url) = probe_init_segment_url(&mpd_text, &final_mpd_url) {
                    tracing::info!(
                        "DRM: fetching init segment for Widevine PSSH on {}",
                        redact::url(&probe_url)
                    );
                    let mut req = cdn_client.get(&probe_url);
                    for (k, v) in &stream.headers {
                        req = req.header(k.as_str(), v.as_str());
                    }
                    match req.send().await {
                        Ok(r) if r.status().is_success() => match r.bytes().await {
                            Ok(bytes) => {
                                let pssh = fmp4::extract_widevine_pssh(&bytes);
                                tracing::info!(
                                    "DRM: init segment {} bytes, Widevine PSSH: {}",
                                    bytes.len(),
                                    pssh.as_ref()
                                        .map(|p| format!("{} bytes", p.len()))
                                        .unwrap_or_else(|| "not found".into())
                                );
                                pssh
                            }
                            Err(e) => {
                                tracing::warn!("DRM: init segment body error: {}", e.without_url());
                                None
                            }
                        },
                        Ok(r) => {
                            tracing::warn!("DRM: init segment → HTTP {} (no PSSH)", r.status());
                            None
                        }
                        Err(e) => {
                            tracing::warn!("DRM: init segment fetch error: {}", e.without_url());
                            None
                        }
                    }
                } else {
                    tracing::warn!("DRM: cannot derive init segment URL from MPD");
                    None
                };

            // PSSH priority: (1) init segment moov/pssh, (2) operator-provided, (3) MPD-derived.
            let pssh = if let Some(p) = init_pssh {
                p
            } else if let Some(p) = protection.pssh.as_ref() {
                p.clone()
            } else {
                match license::extract_pssh_from_mpd(&mpd_text) {
                    Some(p) => p,
                    None => {
                        return fail("PSSH not found in init segment or MPD".into());
                    }
                }
            };

            // --- 3. License exchange ---
            if let Err(e) = license::acquire_license(
                &cdm,
                &pssh,
                &protection.la_url,
                &protection.license_headers,
            )
            .await
            {
                return fail(format!("License exchange failed: {}", e));
            }

            // --- 4. Start proxy (pass the same cdn_client so its cookie jar is reused) ---
            let cdn_headers = stream.headers.clone();
            let drm_proxy =
                match proxy::start(cdm, mpd_text, final_mpd_url, cdn_headers, cdn_client).await {
                    Ok(p) => p,
                    Err(e) => {
                        return fail(format!("Proxy start failed: {}", e));
                    }
                };

            let proxy_mpd_url = drm_proxy.mpd_url.clone();
            let _ = tx.send(AsyncMsg::DrmProxyReady {
                proxy_mpd_url,
                proxy: Box::new(drm_proxy),
                generation,
            });
            ctx.request_repaint();
        });
    }

    /// Load the schedule in the background.
    ///
    /// Fire-and-forget by design: per CLAUDE.md an EPG failure degrades
    /// silently, so this never surfaces an error. The guide renders rows and
    /// logos with or without a schedule.
    fn start_fetch_epg(&self, operator: SharedOperator, channels: Vec<Channel>) {
        let tx = self.tx.clone();
        let ctx = self.egui_ctx.clone();
        let config = Config::load().unwrap_or_default();
        let feed_url = config.epg.feed_url.clone();
        let ttl = config.cache.epg_ttl_minutes;
        self.rt.spawn(async move {
            let client = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .unwrap_or_default();
            let provider = frenchetv_core::EpgProvider::new(client, feed_url, ttl);
            let fetched = provider.fetch(&operator, &channels, 24).await;
            if !fetched.data.is_empty() {
                let _ = tx.send(AsyncMsg::EpgOk(Box::new(fetched.data)));
                ctx.request_repaint();
            }
        });
    }

    /// Forget the current stream: ignore what is still resolving, and close the
    /// DRM proxy. To call before destroying a player (`DASH_STOP_GRACE_SECS`).
    fn abandon_stream(&mut self) {
        self._drm_proxy = None;
        self.stream_generation = self.stream_generation.wrapping_add(1);
    }

    /// Which player a current stream result belongs to: the fullscreen one when
    /// it is on screen, otherwise the guide's live row.
    fn target_player<'a>(
        screen: &'a mut Screen,
        live: &'a mut Option<Box<PlayerScreen>>,
    ) -> Option<&'a mut PlayerScreen> {
        match screen {
            Screen::Player(p) => Some(p),
            _ => live.as_deref_mut(),
        }
    }

    /// Start a live stream for the focused row once focus has held still.
    ///
    /// The debounce is the point: running the D-pad down the list would
    /// otherwise start and abandon one stream per row, each carrying a licence
    /// exchange.
    fn update_live_row(&mut self, ctx: &egui::Context, focused: Option<Channel>) {
        const SETTLE: std::time::Duration = std::time::Duration::from_millis(700);
        let now = std::time::Instant::now();

        let Some(channel) = focused else {
            self.focus_since = None;
            return;
        };

        match &self.focus_since {
            Some((id, _)) if *id == channel.id => {}
            _ => {
                self.focus_since = Some((channel.id.clone(), now));
                // egui repaints on demand, so an idle guide would simply stop
                // calling this and the settle deadline would never arrive.
                ctx.request_repaint_after(SETTLE);
                return;
            }
        }

        if self.live_channel.as_deref() == Some(channel.id.as_str()) {
            return; // already playing this one
        }
        let Some((_, since)) = &self.focus_since else {
            return;
        };
        if now.duration_since(*since) < SETTLE {
            ctx.request_repaint_after(SETTLE - now.duration_since(*since));
            return;
        }

        tracing::debug!("live row: switching to {}", channel.name);
        // Reuse the existing player rather than replacing it. Dropping one
        // blocks the UI thread on mpv teardown, which while walking a channel
        // list is a freeze on every row.
        match self.live.as_mut() {
            Some(player) => player.switch_channel(channel.clone()),
            None => {
                self.live = Some(Box::new(PlayerScreen::new(
                    channel.clone(),
                    self.egui_ctx.clone(),
                    self.force_software_renderer,
                )));
            }
        }
        self.live_channel = Some(channel.id.clone());
        self.start_resolve_stream(channel);
    }

    /// Move to fullscreen playback, keeping the guide for the way back.
    ///
    /// Done after the screen match because that is the only point the current
    /// screen can be moved out rather than overwritten.
    fn enter_fullscreen(&mut self, channel: Channel, from_rect: Option<egui::Rect>) {
        if let Screen::Guide(guide) =
            std::mem::replace(&mut self.screen, Screen::Setup(SetupScreen::new()))
        {
            self.stashed_guide = Some(guide);
        }

        // Reuse the stream already running in the row when it is the one being
        // selected: no second resolve, no second licence exchange, and the
        // picture already on screen simply grows. Only once it is playing: one
        // still loading, or failed, would sit on screen with nothing coming.
        let promote = self
            .live
            .as_ref()
            .is_some_and(|p| p.channel_id() == channel.id && p.is_playing());
        self.live_channel = None;
        // Whatever the row still had in flight must not reach the player, nor
        // replace the DRM proxy fullscreen is about to depend on.
        self.stream_generation = self.stream_generation.wrapping_add(1);
        let player = match self.live.take() {
            Some(mut player) if promote => {
                if let Some(rect) = from_rect {
                    player.zoom_from(rect);
                }
                player
            }
            live => {
                self.start_resolve_stream(channel.clone());
                match live {
                    // Destroying it here would block the UI thread on a stream
                    // its DRM proxy is still serving.
                    Some(mut player) => {
                        player.switch_channel(channel);
                        player
                    }
                    None => Box::new(PlayerScreen::new(
                        channel,
                        self.egui_ctx.clone(),
                        self.force_software_renderer,
                    )),
                }
            }
        };
        self.screen = Screen::Player(player);
    }

    /// Start the preview pipeline for the guide.
    ///
    /// Created per guide entry rather than held for the app's life: capture
    /// needs an authenticated operator to resolve streams, and dropping it on
    /// exit is what abandons any in-flight capture.
    fn start_previews(&mut self) {
        if let Some(op) = &self.current_operator {
            self.preview_capture = Some(MpvPreviewCapture::new(Arc::clone(op)));
            self.preview_scheduler = Scheduler::new(SchedulerConfig::default());
        }
    }

    fn make_guide(&self, channels: Vec<Channel>) -> Box<GuideScreen> {
        let mut guide = Box::new(GuideScreen::new(channels, Arc::clone(&self.logos)));
        guide.set_epg(self.epg.clone());
        guide
    }

    /// Floating window on the setup screen to hand this desktop's B.tv KS to a
    /// Fire TV on the LAN — the TV cannot mint the KS itself (no usable
    /// SharedArrayBuffer in its WebView), so the desktop, which just logged in,
    /// pushes it. Either push straight to the address the TV shows, or copy the
    /// KS and paste it into the TV's pairing form from a phone browser.
    fn show_pairing_window(&mut self, ctx: &egui::Context) {
        let ks_ready = frenchetv_core::operator::bouygues::subscriber_ks_path()
            .map(|p| p.exists())
            .unwrap_or(false);
        egui::Window::new("Appairer une Fire TV")
            .collapsible(true)
            .resizable(false)
            .default_open(false)
            .anchor(egui::Align2::RIGHT_TOP, [-12.0, 12.0])
            .show(ctx, |ui| {
                if !ks_ready {
                    ui.label(
                        "Connecte-toi à B.tv d'abord : le KS sera alors disponible à envoyer.",
                    );
                }
                ui.label(
                    "Sur la Fire TV : Bouygues → Appairage. Saisis ici l'adresse complète \
                     affichée, code compris (ip:port/code).",
                );
                ui.horizontal(|ui| {
                    ui.label("TV :");
                    ui.text_edit_singleline(&mut self.pair_tv_addr);
                });
                ui.horizontal(|ui| {
                    let can_send = ks_ready && !self.pair_tv_addr.trim().is_empty();
                    if ui
                        .add_enabled(can_send, egui::Button::new("Envoyer le KS"))
                        .clicked()
                    {
                        let addr = self.pair_tv_addr.trim().to_string();
                        self.pair_status = format!("Envoi vers {addr}…");
                        self.start_pair_push(addr);
                    }
                    if ui
                        .add_enabled(ks_ready, egui::Button::new("Copier le KS"))
                        .clicked()
                    {
                        if let Some(ks) = frenchetv_core::operator::bouygues::subscriber_ks_path()
                            .and_then(|p| std::fs::read_to_string(p).ok())
                        {
                            ui.ctx().copy_text(ks.trim().to_string());
                            self.pair_status =
                                "KS copié — colle-le dans le formulaire du téléphone.".into();
                        }
                    }
                });
                if !self.pair_status.is_empty() {
                    ui.label(&self.pair_status);
                }
            });
    }

    /// POST the stored B.tv KS to a TV's pairing listener, reporting the
    /// outcome back through [`AsyncMsg::PairResult`].
    fn start_pair_push(&self, addr: String) {
        let tx = self.tx.clone();
        let ctx = self.egui_ctx.clone();
        let ks = match frenchetv_core::operator::bouygues::subscriber_ks_path()
            .and_then(|p| std::fs::read_to_string(p).ok())
        {
            Some(k) => k.trim().to_string(),
            None => {
                let _ = tx.send(AsyncMsg::PairResult(
                    "Aucun KS à envoyer : connecte-toi d'abord.".into(),
                ));
                return;
            }
        };
        self.rt.spawn(async move {
            let url = format!("http://{addr}");
            // No redirects and no proxy: the KS is a credential, so it must go
            // straight to the paired device, never to a redirect target or an
            // ambient HTTP proxy.
            let client = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .timeout(std::time::Duration::from_secs(8))
                .build()
                .unwrap_or_else(|_| reqwest::Client::new());
            let msg = match client.post(&url).body(ks).send().await {
                Ok(r) if r.status().is_success() => format!("KS envoyé à {addr} ✔"),
                Ok(r) => format!("Refusé par {addr} : HTTP {}", r.status().as_u16()),
                Err(e) => format!("Échec vers {addr} : {e}"),
            };
            let _ = tx.send(AsyncMsg::PairResult(msg));
            ctx.request_repaint();
        });
    }

    fn drain_async_messages(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                AsyncMsg::AuthErr(err) => match &mut self.screen {
                    Screen::Setup(s) => {
                        s.set_error(format!("Connexion échouée : {}", err));
                    }
                    Screen::PushWait(_) | Screen::Otp(_) => {
                        self.pending_otp = None;
                        let mut s = SetupScreen::new();
                        s.set_error(format!("Connexion échouée : {}", err));
                        self.screen = Screen::Setup(s);
                    }
                    _ => {}
                },
                AsyncMsg::PushAuthPending => {
                    self.screen = Screen::PushWait(PushWaitScreen::new());
                }
                AsyncMsg::OtpRequired { responder } => {
                    self.pending_otp = Some(responder);
                    self.screen = Screen::Otp(OtpScreen::new());
                }
                AsyncMsg::ChannelsOk {
                    channels,
                    operator,
                    session_token,
                    kind_str,
                    username,
                } => {
                    let webview_login = OperatorKind::from_config_str(&kind_str)
                        .is_some_and(|k| k.uses_webview_login());
                    if let Some(ref token) = session_token {
                        keyring_session::save_session(&kind_str, &username, token);
                        let mut cfg = Config::load().unwrap_or_default();
                        cfg.operator.kind = kind_str.clone();
                        cfg.operator.username = username.clone();
                        if let Err(e) = cfg.save() {
                            tracing::warn!("Failed to save config: {}", e);
                        }
                        tracing::info!("Session saved for {}", kind_str);
                    } else if webview_login {
                        // No keyring token; persist just the operator so the next
                        // launch restores via the KS store (see `App::new`).
                        let mut cfg = Config::load().unwrap_or_default();
                        cfg.operator.kind = kind_str.clone();
                        cfg.operator.username = String::new();
                        if let Err(e) = cfg.save() {
                            tracing::warn!("Failed to save config: {}", e);
                        }
                        tracing::info!("B.tv session saved (WebView login)");
                    }
                    let last = std::mem::take(&mut self.reopen_last_channel)
                        .then(|| last_channel::load(&kind_str))
                        .flatten();
                    self.current_session = Some((kind_str, username));
                    self.start_fetch_logos(channels.clone());
                    self.start_fetch_epg(operator.clone(), channels.clone());
                    self.channels = channels.clone();
                    self.current_operator = Some(operator);
                    let mut guide = self.make_guide(channels);
                    let reopen = last.and_then(|id| guide.focus_channel(&id));
                    self.screen = Screen::Guide(guide);
                    match reopen {
                        Some(channel) => self.enter_fullscreen(channel, None),
                        None => self.start_previews(),
                    }
                }
                AsyncMsg::ChannelsErr(err) => match &mut self.screen {
                    Screen::Setup(s) => {
                        s.set_error(format!("Erreur chargement chaînes : {}", err));
                    }
                    Screen::Restoring(_) => {
                        // Startup restore got a session but failed fetching
                        // channels — fall back to Setup so the error is visible
                        // instead of leaving the "Reconnexion en cours…" spinner
                        // spinning forever with no way out.
                        let mut s = SetupScreen::new();
                        s.set_error(format!("Erreur chargement chaînes : {}", err));
                        self.screen = Screen::Setup(s);
                    }
                    _ => {}
                },
                // Results for a channel the user has since left.
                AsyncMsg::StreamOk { generation, .. }
                | AsyncMsg::DrmProxyReady { generation, .. }
                | AsyncMsg::StreamErr { generation, .. }
                    if generation != self.stream_generation => {}
                AsyncMsg::StreamOk { stream, generation } => {
                    if stream.protection.is_some() {
                        // DRM stream — start the proxy pipeline before handing off to mpv.
                        self.start_drm_proxy(stream, generation);
                    } else {
                        self._drm_proxy = None;
                        if let Some(player) = Self::target_player(&mut self.screen, &mut self.live)
                        {
                            player.start_playing(&stream);
                        }
                    }
                }
                AsyncMsg::DrmProxyReady {
                    proxy_mpd_url,
                    proxy,
                    ..
                } => {
                    // Keep proxy alive; give mpv the local URL. Replacing the old
                    // proxy before mpv is told to stop is what lets it stop: see
                    // `DASH_STOP_GRACE_SECS`.
                    self._drm_proxy = Some(proxy);
                    if let Some(player) = Self::target_player(&mut self.screen, &mut self.live) {
                        // Build a plain StreamUrl pointing to the proxy.
                        if let Ok(proxy_url) = proxy_mpd_url.parse::<url::Url>() {
                            player.start_playing(&StreamUrl::direct(proxy_url));
                        }
                    }
                }
                AsyncMsg::StreamErr { err, .. } => {
                    tracing::error!("stream failed: {}", err);
                    // Whatever played before is over: see `DASH_STOP_GRACE_SECS`.
                    self._drm_proxy = None;
                    // Never rebuild the guide here: a live row resolves on focus
                    // alone, so that would throw the cursor back to the first
                    // row each time it settles on a channel that cannot play.
                    if let Some(player) = Self::target_player(&mut self.screen, &mut self.live) {
                        player.set_error(&err);
                    }
                }
                AsyncMsg::EpgOk(data) => {
                    self.epg = *data;
                    // Whichever guide exists — on screen, or set aside while a
                    // channel plays fullscreen.
                    if let Screen::Guide(guide) = &mut self.screen {
                        guide.set_epg(self.epg.clone());
                    } else if let Some(guide) = self.stashed_guide.as_mut() {
                        guide.set_epg(self.epg.clone());
                    }
                }
                AsyncMsg::PairResult(msg) => {
                    self.pair_status = msg;
                }
                AsyncMsg::SessionExpired => {
                    tracing::info!("Session expired — clearing credentials, returning to setup");
                    if let Some((kind_str, username)) = self.current_session.take() {
                        keyring_session::clear_session(&kind_str, &username);
                    }
                    self.current_operator = None;
                    self.channels = Vec::new();
                    self.abandon_stream();
                    self.live = None;
                    self.live_channel = None;
                    let mut s = SetupScreen::new();
                    s.set_error("Session expirée. Veuillez vous reconnecter.".to_string());
                    self.screen = Screen::Setup(s);
                }
                AsyncMsg::BtvSessionExpired { channel } => {
                    // Single-flight: the first expiry opens the login; the many
                    // others that arrive together (previews + player) are dropped.
                    if !self.btv_refreshing {
                        self.btv_refreshing = true;
                        self.start_btv_refresh(*channel);
                    }
                }
                AsyncMsg::BtvRefreshDone { ok, err, channel } => {
                    self.btv_refreshing = false;
                    if ok {
                        // The operator reads the KS fresh, so just resolve again.
                        self.start_resolve_stream(*channel);
                    } else if let Some(player) =
                        Self::target_player(&mut self.screen, &mut self.live)
                    {
                        player.set_error(
                            &err.unwrap_or_else(|| "Reconnexion à B.tv impossible.".to_string()),
                        );
                    }
                }
                AsyncMsg::WidevineDone => {
                    // CDM is now on disk; mpv will pick it up on next play().
                    tracing::info!("widevine: CDM ready at {:?}", crate::widevine::cdm_path());
                }
                AsyncMsg::WidevineErr(err) => {
                    // Non-fatal — DRM streams will fail to play, but the app
                    // continues working for non-DRM content.
                    tracing::warn!("widevine: install failed: {}", err);
                }
            }
            ctx.request_repaint();
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_async_messages(ctx);

        // Live video for the focused guide row. Computed before the screen
        // match so it does not hold a borrow of `self.screen` across the call.
        let (focused, from_rect) = match &self.screen {
            Screen::Guide(g) => (g.focused_channel(), g.focused_preview_rect()),
            _ => (None, None),
        };
        if matches!(self.screen, Screen::Guide(_)) {
            self.update_live_row(ctx, focused);
        }
        // Tagged with the channel it is actually showing, so the guide can
        // refuse to paint it into a row it does not belong to.
        let live_frame = match (self.live.as_mut(), from_rect) {
            (Some(player), Some(rect)) => {
                let id = player.channel_id().to_string();
                player.frame_for(ctx, rect.size()).map(|tex| (id, tex))
            }
            _ => None,
        };

        if let Some((channel, from_rect)) = self.pending_play.take() {
            self.enter_fullscreen(*channel, from_rect);
        }

        // On Setup (before login) and on any later screen once a KS exists to
        // push — after B.tv login the app leaves Setup, so gating on Setup alone
        // hid the window exactly when the KS became available.
        if matches!(self.screen, Screen::Setup(_))
            || frenchetv_core::operator::bouygues::subscriber_ks_path()
                .map(|p| p.exists())
                .unwrap_or(false)
        {
            self.show_pairing_window(ctx);
        }

        match &mut self.screen {
            Screen::Restoring(restoring) => {
                restoring.show(ctx);
            }
            Screen::Setup(setup) => match setup.show(ctx) {
                SetupAction::StartAuth {
                    operator,
                    username,
                    password,
                    extra,
                } => {
                    self.start_auth(operator, username, password, extra);
                }
                SetupAction::StartWebviewLogin { operator } => {
                    self.start_webview_login(operator, true);
                }
                SetupAction::None => {}
            },
            Screen::PushWait(pw) => {
                pw.show(ctx);
            }
            Screen::Otp(otp) => match otp.show(ctx) {
                OtpAction::Submit(code) => {
                    if let Some(tx) = self.pending_otp.take() {
                        let _ = tx.send(code);
                    }
                }
                OtpAction::Cancel => {
                    // Dropping the responder aborts the waiting auth task.
                    self.pending_otp = None;
                    self.screen = Screen::Setup(SetupScreen::new());
                }
                OtpAction::None => {}
            },
            Screen::Guide(guide) => {
                if let Some(capture) = self.preview_capture.as_mut() {
                    guide.drive_previews(
                        ctx,
                        capture,
                        &mut self.preview_scheduler,
                        std::time::Instant::now(),
                    );
                }

                guide.set_live_texture(live_frame);

                match guide.show(ctx) {
                    GuideAction::SelectChannel(channel) => {
                        // Capture yields to playback: a preview competing for the
                        // decoder would stutter the stream actually being watched,
                        // which makes the whole feature net-negative.
                        self.preview_capture = None;

                        // Reuse the stream already running in the row when it is
                        // the one being selected: no second resolve, no second
                        // licence exchange, and the picture already on screen
                        // simply grows into place.
                        self.pending_play = Some((channel, from_rect));
                    }
                    GuideAction::ChangeProvider => {
                        self.preview_capture = None;
                        self.abandon_stream();
                        self.live = None;
                        self.live_channel = None;
                        self.current_operator = None;
                        self.channels = Vec::new();
                        self.screen = Screen::Setup(SetupScreen::new());
                    }
                    GuideAction::None => {}
                }
            }
            Screen::Player(player) => {
                let channels = self.channels.clone();
                let current_id = player.channel.id.clone();
                // Only once it plays: a channel that fails is not one to reopen.
                if player.is_playing() && self.saved_channel.as_ref() != Some(&current_id) {
                    if let Some((kind_str, _)) = &self.current_session {
                        last_channel::save(kind_str, &current_id);
                    }
                    self.saved_channel = Some(current_id.clone());
                }
                match player.show(ctx) {
                    PlayerAction::Back => {
                        self.abandon_stream();
                        // Put the guide back as it was — schedule, previews,
                        // scroll position and focused row intact.
                        self.screen = match self.stashed_guide.take() {
                            Some(guide) => Screen::Guide(guide),
                            None => Screen::Guide(self.make_guide(channels)),
                        };
                        self.start_previews();
                    }
                    PlayerAction::NextChannel => {
                        if let Some(idx) = channels.iter().position(|c| c.id == current_id) {
                            let next = channels[(idx + 1) % channels.len()].clone();
                            player.switch_channel(next.clone());
                            self.start_resolve_stream(next);
                        }
                    }
                    PlayerAction::PrevChannel => {
                        if let Some(idx) = channels.iter().position(|c| c.id == current_id) {
                            if !channels.is_empty() {
                                let prev = if idx == 0 {
                                    channels.len() - 1
                                } else {
                                    idx - 1
                                };
                                player.switch_channel(channels[prev].clone());
                                self.start_resolve_stream(channels[prev].clone());
                            }
                        }
                    }
                    PlayerAction::None => {}
                }
            }
        }
    }
}

/// Extract the first init-segment URL from a raw DASH MPD and resolve it
/// against the MPD's own URL so the result is always absolute.
fn probe_init_segment_url(mpd: &str, mpd_base_url: &str) -> Option<String> {
    // Directory of the MPD URL (everything up to and including the last '/').
    // Strip query string first.
    let mpd_path = mpd_base_url.split('?').next().unwrap_or(mpd_base_url);
    let mpd_dir = if let Some(pos) = mpd_path.rfind('/') {
        &mpd_base_url[..pos + 1] // keep the trailing slash; excludes query
    } else {
        mpd_base_url
    };

    // Extract <BaseURL> value (may be relative like "dash/").
    let raw_base = if let Some(s) = mpd.find("<BaseURL>") {
        let after = &mpd[s + "<BaseURL>".len()..];
        let end = after.find("</BaseURL>")?;
        after[..end].trim().to_string()
    } else {
        String::new()
    };

    // Resolve base to absolute.
    let base_url = if raw_base.starts_with("http://") || raw_base.starts_with("https://") {
        raw_base
    } else if raw_base.is_empty() {
        mpd_dir.to_string()
    } else {
        format!("{}{}", mpd_dir, raw_base)
    };
    let base_url = if base_url.ends_with('/') {
        base_url
    } else {
        format!("{}/", base_url)
    };

    // Extract first initialization template attribute value.
    let init_pos = mpd.find("initialization=\"")?;
    let after_init = &mpd[init_pos + "initialization=\"".len()..];
    let end_quote = after_init.find('"')?;
    let init_template = after_init[..end_quote].replace("&amp;", "&");

    // Extract first Representation id.
    let rep_pos = mpd.find("<Representation id=\"")?;
    let after_rep = &mpd[rep_pos + "<Representation id=\"".len()..];
    let end_quote2 = after_rep.find('"')?;
    let rep_id = &after_rep[..end_quote2];

    let init_relative = init_template.replace("$RepresentationID$", rep_id);

    let full = if init_relative.starts_with("http://") || init_relative.starts_with("https://") {
        init_relative
    } else {
        format!("{}{}", base_url, init_relative)
    };
    Some(full)
}
