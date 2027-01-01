use crate::screens::pair::PairAction;
use crate::screens::setup::{AuthMethod, SavedLogin, SetupAction};
use crate::screens::{PairScreen, SetupScreen};
use crate::text_prompt;
use android_activity::AndroidApp;
use frenchetv_core::last_channel;
use frenchetv_core::{
    AuthPhase, Channel, Config, OperatorError, OperatorKind, OperatorRegistry, StreamUrl,
};
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc, Mutex};
use tokio::sync::Mutex as TokioMutex;
use ui_shared::guide::{GuideAction, GuideScreen};

type SharedOperator = Arc<TokioMutex<Box<dyn frenchetv_core::Operator>>>;

/// Shared logo cache: logo_url -> decoded egui texture.
pub type LogoCache = Arc<Mutex<HashMap<String, egui::TextureHandle>>>;

/// Messages sent from Tokio tasks back to the UI thread.
enum AsyncMsg {
    AuthErr(String),
    /// Operator requires mobile push approval — show a waiting indicator.
    PushAuthPending,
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
        channel_id: String,
    },
    StreamErr(String),
    /// A 401/403 was received — session is invalid, must re-authenticate.
    SessionExpired,
    /// Schedule data arrived. Best-effort: the guide works without it.
    EpgOk(Box<frenchetv_core::EpgData>),
    /// A companion KS arrived and was stored — load the Bouygues channel list.
    KsPaired,
    KsPairFailed,
}

enum Screen {
    Setup(SetupScreen),
    /// Companion pairing: waiting to receive a Bouygues KS over the LAN.
    Pair(PairScreen),
    PushWait(PushWaitScreen),
    Guide(Box<GuideScreen>),
}

/// Minimal push-wait screen for TV: animated dots while polling.
struct PushWaitScreen {
    elapsed: f32,
}

impl PushWaitScreen {
    fn new() -> Self {
        Self { elapsed: 0.0 }
    }

    fn show(&mut self, ctx: &egui::Context) {
        use egui::{Color32, FontId, RichText};
        let dt = ctx.input(|i| i.unstable_dt);
        self.elapsed += dt;
        let dots = match (self.elapsed % 1.5) as u32 {
            0 => ".",
            1 => "..",
            _ => "...",
        };

        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(Color32::from_rgb(13, 15, 20)))
            .show(ctx, |ui| {
                ui.centered_and_justified(|ui| {
                    ui.vertical_centered(|ui| {
                        ui.add_space(ui.available_height() / 3.0);
                        ui.label(
                            RichText::new("Approbation mobile requise")
                                .font(FontId::proportional(36.0))
                                .color(Color32::WHITE),
                        );
                        ui.add_space(16.0);
                        ui.label(
                            RichText::new(
                                "Appuyez sur la notification Orange sur votre téléphone.",
                            )
                            .font(FontId::proportional(24.0))
                            .color(Color32::from_rgb(160, 160, 160)),
                        );
                        ui.add_space(32.0);
                        ui.label(
                            RichText::new(format!("En attente{}", dots))
                                .font(FontId::proportional(22.0))
                                .color(Color32::from_rgb(255, 120, 0)),
                        );
                    });
                });
            });

        ctx.request_repaint();
    }
}

pub struct App {
    android_app: AndroidApp,
    screen: Screen,
    channels: Vec<Channel>,
    current_operator: Option<SharedOperator>,
    current_session: Option<(String, String)>,
    /// Channel being resolved — stored so StreamOk can match the result and
    /// save it as the last-played channel before launching the native player.
    pending_channel: Option<Channel>,
    /// Credentials to persist once auth succeeds. Held rather than written at
    /// submit time so a rejected password is never stored.
    pending_credentials: Option<SavedLogin>,
    logos: LogoCache,
    /// TTL (hours) for the on-disk logo cache — from `Config.cache.logo_ttl_hours`.
    logo_ttl_hours: u32,
    /// One-shot breadcrumb: proves the egui loop actually ran a frame, which a
    /// black screen alone cannot tell you.
    first_frame_logged: bool,
    tx: mpsc::SyncSender<AsyncMsg>,
    rx: mpsc::Receiver<AsyncMsg>,
    rt: tokio::runtime::Runtime,
    egui_ctx: egui::Context,
    /// Kept here, not only in the guide: the schedule arrives once, and may
    /// land while a channel plays and there is no guide to receive it.
    epg: frenchetv_core::EpgData,
    /// Reopen the last channel when the first channel list arrives. Once per
    /// launch: an operator can answer a channel it refuses with "invalid
    /// session", and reopening it after each login would never end.
    reopen_last_channel: bool,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, android_app: AndroidApp) -> Self {
        log::info!("App::new: starting");
        egui_extras::install_image_loaders(&cc.egui_ctx);

        // Point core at the app's private storage before anything reads it.
        // `dirs` resolves to nothing on Android, so until this call config and
        // sessions silently failed to persist on the device.
        if let Some(dir) = android_app.internal_data_path() {
            frenchetv_core::paths::set_app_dir(dir);
        } else {
            log::warn!("no internal data path; config and sessions will not persist");
        }

        let (tx, rx) = mpsc::sync_channel(16);
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let logos: LogoCache = Arc::new(Mutex::new(HashMap::new()));
        let config = Config::load().unwrap_or_default();
        let logo_ttl_hours = config.cache.logo_ttl_hours;

        let remember_available = crate::credentials::is_available(&android_app);
        let saved = crate::credentials::load_login(&android_app);
        crate::credentials::migrate_plain_sessions(&android_app);

        let app = Self {
            screen: Screen::Setup(SetupScreen::with_saved(remember_available, saved)),
            android_app,
            channels: Vec::new(),
            current_operator: None,
            current_session: None,
            pending_channel: None,
            pending_credentials: None,
            logos,
            logo_ttl_hours,
            first_frame_logged: false,
            tx,
            rx,
            rt,
            egui_ctx: cc.egui_ctx.clone(),
            epg: frenchetv_core::EpgData::default(),
            reopen_last_channel: true,
        };

        // Attempt session restore from saved credentials.
        let kind_str = config.operator.kind.clone();
        let username = config.operator.username.clone();
        let mut restored = false;
        if !kind_str.is_empty() && !username.is_empty() {
            if let Some(kind) = OperatorKind::from_config_str(&kind_str) {
                if let Some(token) =
                    crate::credentials::load_session(&app.android_app, &kind_str, &username)
                {
                    app.start_restore_session(kind, kind_str, username, token);
                    restored = true;
                }
            }
        }
        // Bouygues is paired, not logged in: it has no keyring token or username,
        // only the transferred KS on disk. Restore straight to its channel list
        // when that KS exists, so pairing survives a restart (matches desktop).
        if !restored
            && frenchetv_core::operator::bouygues::subscriber_ks_path()
                .map(|p| p.exists())
                .unwrap_or(false)
        {
            app.start_bouygues_channels();
        }

        log::info!("App::new: done");
        app
    }

    fn make_guide(&self, channels: Vec<Channel>) -> Box<GuideScreen> {
        let mut guide = Box::new(GuideScreen::new(channels, Arc::clone(&self.logos)));
        guide.set_epg(self.epg.clone());
        guide
    }

    /// Load the schedule in the background.
    ///
    /// Deliberately fire-and-forget: per CLAUDE.md an EPG failure degrades
    /// silently, so this never reports an error to the UI. The guide renders
    /// rows, logos and previews with or without a schedule.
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

    fn start_restore_session(
        &self,
        kind: OperatorKind,
        kind_str: String,
        username: String,
        token: String,
    ) {
        let tx = self.tx.clone();
        let ctx = self.egui_ctx.clone();
        let android_app = self.android_app.clone();
        self.rt.spawn(async move {
            let mut op = OperatorRegistry::build(&kind);
            if let Err(e) = op.restore_session(&token).await {
                log::info!("Session restore failed ({}); showing setup screen", e);
                crate::credentials::clear_session(&android_app, &kind_str, &username);
                ctx.request_repaint();
                return;
            }
            match op.fetch_channels().await {
                Ok(channels) => {
                    let session_token = op.session_token().map(str::to_string);
                    // App auth never asks for a login, so the operator's own
                    // account name is the only thing a saved session can be
                    // keyed on. Prefer it whenever the user typed nothing.
                    let username = match op.account_name() {
                        Some(detected) if username.is_empty() => detected.to_string(),
                        _ => username,
                    };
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
        method: AuthMethod,
    ) {
        let tx = self.tx.clone();
        let ctx = self.egui_ctx.clone();
        let kind_str = kind.config_str().to_string();
        self.rt.spawn(async move {
            let mut op = OperatorRegistry::build(&kind);

            // Drive the (possibly multi-step) auth flow to completion. Each phase
            // method returns the next AuthPhase; loop until `Done`. Mirrors
            // ui-desktop's start_auth; kept in sync manually since the two UIs
            // don't share an app-layer crate.
            let mut phase = if op.uses_phased_auth() {
                match op.begin_auth(&username).await {
                    // The user asked for app approval but this account is not
                    // routed to it. Orange decides that server-side — there is
                    // no parameter to request app auth — so say so plainly
                    // rather than silently asking for a password that was
                    // never typed.
                    Ok(AuthPhase::Password) if method == AuthMethod::App => {
                        let _ = tx.send(AsyncMsg::AuthErr(
                            "Ce compte n'utilise pas l'app Orange et Moi : \
                             choisissez « Mot de passe »."
                                .to_string(),
                        ));
                        ctx.request_repaint();
                        return;
                    }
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
                        // TV remotes have no convenient one-time-code entry UI yet;
                        // OTP-gated operators (e.g. Bouygues) are desktop-only for now.
                        let _ = tx.send(AsyncMsg::AuthErr(
                            "Ce compte nécessite un code de vérification : utilisez l'application de bureau pour vous connecter.".into(),
                        ));
                        ctx.request_repaint();
                        return;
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
                    // App auth never asks for a login, so the operator's own
                    // account name is the only thing a saved session can be
                    // keyed on. Prefer it whenever the user typed nothing.
                    let username = match op.account_name() {
                        Some(detected) if username.is_empty() => detected.to_string(),
                        _ => username,
                    };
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

    fn start_resolve_stream(&mut self, channel: Channel) {
        let tx = self.tx.clone();
        let ctx = self.egui_ctx.clone();
        let op = match &self.current_operator {
            Some(op) => op.clone(),
            None => {
                log::error!("resolve_stream called with no operator");
                return;
            }
        };
        self.pending_channel = Some(channel.clone());
        // Not the id: for Orange it is a piece of the stream URL path.
        log::info!("resolve_stream: starting for channel '{}'", channel.name);
        self.rt.spawn(async move {
            let result = {
                let op = op.lock().await;
                op.resolve_stream(&channel).await
            };
            match result {
                Ok(stream) => {
                    log::info!(
                        "resolve_stream: ok -> {}",
                        frenchetv_core::redact::url(stream.url.as_str())
                    );
                    let _ = tx.send(AsyncMsg::StreamOk {
                        stream,
                        channel_id: channel.id,
                    });
                }
                Err(OperatorError::InvalidCredentials) => {
                    log::warn!("resolve_stream: 401/403 -> SessionExpired");
                    let _ = tx.send(AsyncMsg::SessionExpired);
                }
                Err(e) => {
                    log::error!("resolve_stream error: {}", e);
                    let _ = tx.send(AsyncMsg::StreamErr(e.to_string()));
                }
            }
            ctx.request_repaint();
        });
    }

    /// A setup screen prefilled from the keystore, so returning to login does
    /// not mean retyping an email address on a D-pad.
    fn fresh_setup_screen(&self) -> SetupScreen {
        let available = crate::credentials::is_available(&self.android_app);
        let saved = crate::credentials::load_login(&self.android_app);
        SetupScreen::with_saved(available, saved)
    }

    /// Start companion pairing: bind the LAN listener, show its URL + QR, and
    /// wait on a background thread for a desktop/phone to POST the KS. The TV
    /// cannot mint the KS itself, so this is how Bouygues is set up here.
    fn start_pairing(&mut self) {
        let pairing = match frenchetv_core::companion::Pairing::bind() {
            Ok(p) => p,
            Err(e) => {
                let mut s = self.fresh_setup_screen();
                s.set_error(format!("Appairage impossible : {e}"));
                self.screen = Screen::Setup(s);
                return;
            }
        };
        let url = pairing.url();
        let qr = frenchetv_core::companion::qr_matrix(&url);
        let cancel = Arc::new(AtomicBool::new(false));
        self.screen = Screen::Pair(PairScreen::new(url, qr, cancel.clone()));

        let tx = self.tx.clone();
        let ctx = self.egui_ctx.clone();
        let cancelled = cancel.clone();
        std::thread::spawn(move || {
            match pairing.serve(cancel) {
                Some(ks) => {
                    if let Err(e) = frenchetv_core::companion::store_ks(&ks) {
                        log::error!("store_ks failed: {e}");
                    }
                    let _ = tx.send(AsyncMsg::KsPaired);
                }
                // Stopped on its own (too many bad attempts), not by the user:
                // surface it so the screen does not wait forever.
                None if !cancelled.load(std::sync::atomic::Ordering::Relaxed) => {
                    let _ = tx.send(AsyncMsg::KsPairFailed);
                }
                None => {}
            }
            ctx.request_repaint();
        });
    }

    /// Load the Bouygues channel list after a KS was paired in. No web login
    /// runs on the TV: `fetch_channels` reads the public Kaltura lineup and
    /// `resolve_stream` uses the KS just written to disk.
    fn start_bouygues_channels(&self) {
        let tx = self.tx.clone();
        let ctx = self.egui_ctx.clone();
        let kind = OperatorKind::Bouygues;
        let kind_str = kind.config_str().to_string();
        self.rt.spawn(async move {
            let op = OperatorRegistry::build(&kind);
            match op.fetch_channels().await {
                Ok(channels) => {
                    let session_token = op.session_token().map(str::to_string);
                    let username = op.account_name().map(str::to_string).unwrap_or_default();
                    let shared = Arc::new(TokioMutex::new(op));
                    let _ = tx.send(AsyncMsg::ChannelsOk {
                        channels,
                        operator: shared,
                        session_token,
                        kind_str,
                        username,
                    });
                }
                Err(e) => {
                    let _ = tx.send(AsyncMsg::ChannelsErr(e.to_string()));
                }
            }
            ctx.request_repaint();
        });
    }

    fn drain_async_messages(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                AsyncMsg::KsPaired => {
                    self.start_bouygues_channels();
                }
                AsyncMsg::KsPairFailed => {
                    let mut s = self.fresh_setup_screen();
                    s.set_error("Appairage interrompu. Réessaie.".to_string());
                    self.screen = Screen::Setup(s);
                }
                AsyncMsg::AuthErr(err) => {
                    // Never persist a password the operator just rejected.
                    self.pending_credentials = None;
                    match &mut self.screen {
                        Screen::Setup(s) => {
                            s.set_error(format!("Connexion échouée : {}", err));
                        }
                        Screen::PushWait(_) => {
                            let mut s = self.fresh_setup_screen();
                            s.set_error(format!("Connexion échouée : {}", err));
                            self.screen = Screen::Setup(s);
                        }
                        _ => {}
                    }
                }
                AsyncMsg::PushAuthPending => {
                    self.screen = Screen::PushWait(PushWaitScreen::new());
                }
                AsyncMsg::ChannelsOk {
                    channels,
                    operator,
                    session_token,
                    kind_str,
                    username,
                } => {
                    if let Some(ref token) = session_token {
                        crate::credentials::save_session(
                            &self.android_app,
                            &kind_str,
                            &username,
                            token,
                        );
                        let mut cfg = Config::load().unwrap_or_default();
                        cfg.operator.kind = kind_str.clone();
                        cfg.operator.username = username.clone();
                        if let Err(e) = cfg.save() {
                            log::warn!("Failed to save config: {}", e);
                        }
                    }
                    if let Some(login) = self.pending_credentials.take() {
                        crate::credentials::save_login(&self.android_app, &login);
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
                    if let Some(channel) = reopen {
                        self.start_resolve_stream(channel);
                    }
                }
                AsyncMsg::ChannelsErr(err) => {
                    if let Screen::Setup(s) = &mut self.screen {
                        s.set_error(format!("Erreur chargement chaînes : {}", err));
                    }
                }
                AsyncMsg::StreamOk { stream, channel_id } => {
                    // On Android, pass directly to ExoPlayer (handles DRM natively).
                    // Another channel may have been picked while the last one
                    // was being reopened: only the latest request plays.
                    if let Some(channel) = self.pending_channel.take_if(|c| c.id == channel_id) {
                        // The native ExoPlayer Activity owns the screen and input
                        // while playing; egui stays on the guide underneath, so
                        // its Back returns straight here instead of to a dead
                        // egui player screen.
                        crate::player::exoplayer::launch_player(&self.android_app, &stream);
                        if let Some((kind_str, _)) = &self.current_session {
                            last_channel::save(kind_str, &channel.id);
                        }
                    }
                }
                AsyncMsg::StreamErr(err) => {
                    log::error!("stream resolution failed: {}", err);
                    let channels = self.channels.clone();
                    self.screen = Screen::Guide(self.make_guide(channels));
                }
                AsyncMsg::EpgOk(data) => {
                    self.epg = *data;
                    if let Screen::Guide(guide) = &mut self.screen {
                        guide.set_epg(self.epg.clone());
                    }
                }
                AsyncMsg::SessionExpired => {
                    log::info!("Session expired — clearing credentials, returning to setup");
                    if let Some((kind_str, username)) = self.current_session.take() {
                        crate::credentials::clear_session(&self.android_app, &kind_str, &username);
                    }
                    self.current_operator = None;
                    self.channels = Vec::new();
                    self.pending_channel = None;
                    let mut s = self.fresh_setup_screen();
                    s.set_error("Session expirée. Veuillez vous reconnecter.".to_string());
                    self.screen = Screen::Setup(s);
                }
            }
            ctx.request_repaint();
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if !self.first_frame_logged {
            self.first_frame_logged = true;
            log::info!("first frame: screen_rect = {:?}", ctx.screen_rect());
        }
        self.drain_async_messages(ctx);

        match &mut self.screen {
            Screen::Setup(setup) => {
                let remember = setup.remember_requested();
                match setup.show(ctx) {
                    SetupAction::StartAuth {
                        operator,
                        username,
                        password,
                        method,
                    } => {
                        if !remember {
                            crate::credentials::clear_login(&self.android_app);
                        }
                        // App auth submits with the fields empty: nothing to
                        // remember, and no reason to overwrite what is.
                        let typed = !username.is_empty() && !password.is_empty();
                        self.pending_credentials = (remember && typed).then(|| SavedLogin {
                            operator: operator.clone(),
                            username: username.clone(),
                            password: password.clone(),
                        });
                        self.start_auth(operator, username, password, method);
                    }
                    SetupAction::ForgetLogin => {
                        // A login may be in flight; it must not store the
                        // password again when it succeeds.
                        self.pending_credentials = None;
                        crate::credentials::clear_login(&self.android_app);
                    }
                    SetupAction::EditText {
                        title,
                        value,
                        secret,
                    } => {
                        if !text_prompt::open(&self.android_app, title, &value, secret) {
                            setup.finish_edit(None);
                        }
                    }
                    SetupAction::None if setup.is_editing() => {
                        match text_prompt::poll(&self.android_app) {
                            text_prompt::Poll::Open => {}
                            text_prompt::Poll::Closed(text) => setup.finish_edit(Some(text)),
                            text_prompt::Poll::Failed => setup.finish_edit(None),
                        }
                    }
                    SetupAction::StartPairing { .. } => {
                        self.start_pairing();
                    }
                    SetupAction::None => {}
                }
            }
            Screen::Pair(pair) => {
                if let PairAction::Cancel = pair.show(ctx) {
                    self.screen = Screen::Setup(self.fresh_setup_screen());
                }
            }
            Screen::PushWait(pw) => {
                pw.show(ctx);
            }
            Screen::Guide(guide) => match guide.show(ctx) {
                GuideAction::SelectChannel(channel) => {
                    self.start_resolve_stream(*channel);
                }
                GuideAction::ChangeProvider => {
                    self.screen = Screen::Setup(self.fresh_setup_screen());
                }
                GuideAction::None => {}
            },
        }
    }
}
