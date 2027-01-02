//! Bouygues B.tv login helper.
//!
//! Bouygues hands out a subscriber Kaltura session (KS) only through its own web
//! login and its PFS security WASM module — there is no API to mint one from a
//! username and password (`ottUser/login` rejects them). So this helper opens
//! B.tv's real login page in an embedded WebView and lets *their* module mint the
//! KS; it never reimplements that, it only reads the KS back out of the page's
//! own network traffic. `ui-desktop` spawns it as a separate process because the
//! WebView (WebKitGTK) needs a GTK main loop that cannot share the app's
//! winit/wgpu one.
//!
//! Usage: `btv-login --ks-out <file> --profile <dir> [--timeout <secs>]`.
//! Exit codes: 0 KS written, 1 window closed first, 2 timed out, 3 bad args/engine.

fn usage() -> String {
    "usage: btv-login --ks-out <file> --profile <dir> [--timeout <secs>] [--refresh]".into()
}

struct Args {
    ks_out: std::path::PathBuf,
    profile: std::path::PathBuf,
    timeout_secs: u64,
    /// Refresh: ignore a captured KS identical to the one already in `ks_out`,
    /// so a profile whose cached KS has expired does not hand back the dead
    /// value. Keep waiting for a genuinely new one.
    refresh: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut ks_out = None;
    let mut profile = None;
    let mut timeout_secs = 300;
    let mut refresh = false;
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--ks-out" => ks_out = Some(it.next().ok_or_else(usage)?.into()),
            "--profile" => profile = Some(it.next().ok_or_else(usage)?.into()),
            "--timeout" => {
                timeout_secs = it.next().ok_or_else(usage)?.parse().map_err(|_| usage())?
            }
            "--refresh" => refresh = true,
            other => return Err(format!("unexpected argument {other:?}\n{}", usage())),
        }
    }
    Ok(Args {
        ks_out: ks_out.ok_or_else(usage)?,
        profile: profile.ok_or_else(usage)?,
        timeout_secs,
        refresh,
    })
}

#[cfg(any(
    target_os = "linux",
    target_os = "dragonfly",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd"
))]
fn main() {
    use tao::event::{Event, WindowEvent};
    use tao::event_loop::{ControlFlow, EventLoopBuilder};
    use tao::platform::unix::WindowExtUnix;
    use tao::window::WindowBuilder;
    use webkit2gtk::{URIRequestExt, WebViewExt};
    use wry::{WebViewBuilder, WebViewBuilderExtUnix, WebViewExtUnix};

    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(3);
        }
    };

    // B.tv's PFS module is an Emscripten pthread build and needs the
    // SharedArrayBuffer global. WebKitGTK withholds it unless JSC is told to
    // expose it; set this before the engine starts or the module fails at load
    // with "Erreur PFS-DMS". (Whether Fire TV's Android WebView needs an
    // equivalent is unverified — that path is not built yet.)
    std::env::set_var("JSC_useSharedArrayBuffer", "1");

    // 0700: the profile holds the authenticated B.tv session cookies. An
    // owner-only directory protects them whatever mode WebKitGTK writes its
    // files with, since no other user can traverse into it.
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let made = std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&args.profile)
            .and_then(|()| {
                // Tighten an existing dir that predates this (it may be 0755).
                std::fs::set_permissions(&args.profile, std::fs::Permissions::from_mode(0o700))
            });
        if let Err(e) = made {
            eprintln!("btv-login: cannot create profile dir: {e}");
            std::process::exit(3);
        }
    }
    let ks_out = args.ks_out.clone();
    // In refresh mode, the stale KS to reject (the one currently stored).
    let stale_ks: Option<String> = args
        .refresh
        .then(|| std::fs::read_to_string(&args.ks_out).ok())
        .flatten()
        .map(|s| s.trim().to_string());

    // Hard stop so a stuck login never lingers as an orphan window.
    {
        let secs = args.timeout_secs;
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(secs));
            eprintln!("btv-login: timed out after {secs}s");
            std::process::exit(2);
        });
    }

    let event_loop = EventLoopBuilder::new().build();
    let window = match WindowBuilder::new()
        .with_title("Connexion B.tv")
        .build(&event_loop)
    {
        Ok(w) => w,
        Err(e) => {
            eprintln!("btv-login: cannot open window: {e}");
            std::process::exit(3);
        }
    };

    let mut ctx = wry::WebContext::new(Some(args.profile.clone()));
    let webview = WebViewBuilder::new_with_web_context(&mut ctx)
        .with_url("https://www.bouyguestelecom.fr/tv-direct/")
        // Present as Chrome: the app's isSafari() UA check otherwise mints a
        // FairPlay/HLS KS, but rstv plays Widevine/DASH. With a Chrome UA it
        // mints a Widevine/DASH-capable KS. (UA is a client hint; rstv does have
        // a Widevine player.)
        .with_user_agent(
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) \
             Chrome/120.0.0.0 Safari/537.36",
        )
        .build_gtk(window.default_vbox().expect("tao gtk vbox"));
    let webview = match webview {
        Ok(w) => w,
        Err(e) => {
            eprintln!("btv-login: cannot create webview: {e}");
            std::process::exit(3);
        }
    };

    // The subscriber KS is minted inside the PFS worker thread and never reaches
    // main-thread fetch/XHR, so hook the engine's resource loader (fires for
    // worker requests too) and read the `x-kaltura-secret` request header — the
    // 460-char KS the app attaches to its authenticated bt-api-int calls. Keying
    // on that header name avoids the anonymous lineup KS (sent as Bearer).
    webview
        .webview()
        .connect_resource_load_started(move |_wv, _res, req| {
            let Some(headers) = req.http_headers() else {
                return;
            };
            let mut found: Option<String> = None;
            headers.foreach(|k, v| {
                if k.eq_ignore_ascii_case("x-kaltura-secret") && v.starts_with("djJ8") {
                    found = Some(v.to_string());
                }
            });
            if let Some(ks) = found {
                // In refresh mode, wait past the stale KS for a freshly minted one.
                if stale_ks.as_deref() == Some(ks.as_str()) {
                    return;
                }
                if write_ks(&ks_out, &ks).is_err() {
                    eprintln!("btv-login: cannot write KS");
                    std::process::exit(3);
                }
                eprintln!("btv-login: subscriber session captured");
                std::process::exit(0);
            }
        });

    eprintln!("btv-login: sign in to B.tv in the window");
    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        if let Event::WindowEvent {
            event: WindowEvent::CloseRequested,
            ..
        } = event
        {
            eprintln!("btv-login: window closed before sign-in completed");
            std::process::exit(1);
        }
    });
}

/// Write the KS to `path` atomically (temp file + rename) so a reader never sees
/// a half-written token.
#[cfg(any(
    target_os = "linux",
    target_os = "dragonfly",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd"
))]
fn write_ks(path: &std::path::Path, ks: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension("tmp");
    // 0600 from creation (not after a world-readable window), and create_new so a
    // symlink planted at the temp path is not followed. The KS is a 24 h credential.
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    if let Err(e) = f.write_all(ks.as_bytes()) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, path)
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "dragonfly",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd"
)))]
fn main() {
    let _ = parse_args();
    eprintln!("btv-login: the embedded-WebView login is only implemented on Linux/WebKitGTK");
    std::process::exit(3);
}
