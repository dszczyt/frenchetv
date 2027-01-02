//! Companion pairing: move a Bouygues subscriber KS from a device that can
//! mint it onto one that cannot.
//!
//! Bouygues only hands out its subscriber Kaltura session (the "KS") through a
//! web login whose device-attested PFS module needs `SharedArrayBuffer` +
//! cross-origin isolation. A desktop WebView (or a phone browser) can run it;
//! an Android TV / Fire TV system WebView cannot. So the TV never mints the KS
//! itself — a capable device mints it and sends it here over the LAN.
//!
//! The receiver (the TV) runs a tiny HTTP listener and shows its URL, also as a
//! QR code. The minting device POSTs the KS to it; equally, a phone browser can
//! open the URL and paste the KS into the served form.
//!
//! The KS grants access to the user's TV account, so the listener is not open
//! to the whole LAN: [`bind`](Pairing::bind) mints a random per-pairing code
//! that the TV shows (and embeds in the QR/URL), and every request must carry
//! it in its path. A device that cannot read the screen cannot pair, and a
//! malicious web page cannot forge the request (it does not know the code); a
//! handful of wrong guesses shuts the listener down. The listener also watches
//! a cancel flag, so leaving the pairing screen stops it storing anything.

use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// A subscriber KS is base64 that decodes from `v2|` — so it starts with the
/// literal `djJ8` — and is a few hundred characters with no whitespace. Reject
/// anything else so a stray or malformed request cannot overwrite a good token
/// with junk.
pub fn is_plausible_ks(s: &str) -> bool {
    let s = s.trim();
    s.starts_with("djJ8")
        && (100..=4096).contains(&s.len())
        && s.bytes().all(|b| !b.is_ascii_whitespace())
}

/// The LAN IPv4 of this device, found by asking the OS which source address it
/// would route from. No packet is sent — a connected UDP socket only fixes the
/// default peer, which picks the route and hence the source IP.
pub fn lan_ipv4() -> Option<Ipv4Addr> {
    let sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    // TEST-NET-3 (RFC 5737): a routable-looking address that is never actually
    // contacted, so route selection yields the real LAN source IP.
    sock.connect("203.0.113.1:9").ok()?;
    match sock.local_addr().ok()?.ip() {
        IpAddr::V4(v4) if !v4.is_loopback() && !v4.is_unspecified() => Some(v4),
        _ => None,
    }
}

/// Write the received KS where `resolve_stream` reads it, creating the config
/// directory if needed.
pub fn store_ks(ks: &str) -> io::Result<()> {
    let path = crate::operator::bouygues::ks_store_path()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no config directory"))?;
    let ks = ks.trim();
    // The KS is a 24h subscriber credential: write it 0600 from creation via a
    // temp file + rename, so it is never briefly world-readable (same as
    // btv-login::write_ks). On Android the app sandbox already isolates it.
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        if let Some(parent) = path.parent() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)?;
        }
        let tmp = path.with_extension("tmp");
        let _ = std::fs::remove_file(&tmp);
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(ks.as_bytes())?;
        std::fs::rename(&tmp, &path)
    }
    #[cfg(not(unix))]
    {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, ks)
    }
}

/// The QR code for `data` as a square bit matrix: `(width, cells)` where
/// `cells[y * width + x]` is true for a dark module. `None` if the data will
/// not fit in a QR code. The caller draws it however it likes (e.g. egui
/// rectangles), so no image dependency is pulled in here.
pub fn qr_matrix(data: &str) -> Option<(usize, Vec<bool>)> {
    let code = qrcode::QrCode::new(data.as_bytes()).ok()?;
    let width = code.width();
    let cells = code
        .to_colors()
        .into_iter()
        .map(|c| c == qrcode::Color::Dark)
        .collect();
    Some((width, cells))
}

/// How many wrong pairing-code attempts end the session. The code is 32 bits,
/// so even a handful of guesses is astronomically unlikely to land; a low cap
/// just ensures a scanner probing the port gives up for the attacker.
const MAX_BAD_ATTEMPTS: u32 = 10;

/// A one-shot LAN pairing listener, gated by a per-pairing code.
pub struct Pairing {
    listener: TcpListener,
    /// The port the listener bound to.
    pub port: u16,
    /// The LAN IPv4 to advertise, if one was found.
    pub ip: Option<Ipv4Addr>,
    /// The per-pairing code every request must carry in its path.
    pub code: String,
}

impl Pairing {
    /// Bind the listener on an OS-chosen port, on every interface, and mint a
    /// fresh random pairing code.
    pub fn bind() -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        Ok(Self {
            listener,
            port,
            ip: lan_ipv4(),
            code: random_code(),
        })
    }

    /// The URL to show the user (and encode as a QR). Falls back to `0.0.0.0`
    /// when no LAN IP was found, which still tells the user the port and code.
    pub fn url(&self) -> String {
        let host = match self.ip {
            Some(ip) => ip.to_string(),
            None => "0.0.0.0".to_string(),
        };
        format!("http://{host}:{}/{}", self.port, self.code)
    }

    /// Serve until a valid KS arrives, the caller cancels, or too many wrong
    /// codes are tried. Returns the KS only on success. Consumes the listener.
    pub fn serve(self, cancel: Arc<AtomicBool>) -> Option<String> {
        let mut bad = 0u32;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            match self.listener.accept() {
                Ok((mut stream, _)) => {
                    // The listener is non-blocking; the connection must block so
                    // reads wait for the request body.
                    let _ = stream.set_nonblocking(false);
                    match handle(&mut stream, &self.code) {
                        Outcome::Ks(ks) => {
                            // The user may have left the pairing screen while this
                            // request was in flight; do not store a KS after cancel.
                            if cancel.load(Ordering::Relaxed) {
                                return None;
                            }
                            return Some(ks);
                        }
                        Outcome::Unauthorized => {
                            bad += 1;
                            if bad >= MAX_BAD_ATTEMPTS {
                                return None;
                            }
                        }
                        Outcome::Ignored => {}
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(150));
                }
                Err(_) => return None,
            }
        }
    }
}

/// 32 bits of CSPRNG output as 8 lowercase hex characters — short enough to
/// read off a TV and type, random enough that guessing it within the attempt
/// cap is hopeless.
fn random_code() -> String {
    let mut bytes = [0u8; 4];
    // getrandom only fails if the OS entropy source is missing; fall back to a
    // time-seeded value so pairing still works rather than panicking.
    if getrandom::getrandom(&mut bytes).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        bytes = nanos.to_le_bytes();
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

enum Outcome {
    /// An authorized POST carrying a valid KS.
    Ks(String),
    /// A request whose path did not carry the pairing code.
    Unauthorized,
    /// Anything else (the served form, a junk body): harmless, keep waiting.
    Ignored,
}

/// Read and answer one HTTP request.
fn handle(stream: &mut TcpStream, code: &str) -> Outcome {
    // Short per-read deadline: the listener is single-threaded, so a browser
    // preconnect that sends nothing must not hold up the real POST for long.
    // ponytail: single-threaded; one small thread pool if a slow LAN needs it.
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    // Total per-connection deadline: the per-read timeout alone does not bound
    // a client that dribbles one byte just inside each read, so cap the whole
    // exchange and free the single-threaded listener.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut buf = Vec::new();
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        if std::time::Instant::now() >= deadline {
            return Outcome::Ignored;
        }
        let n = match stream.read(&mut tmp) {
            Ok(0) | Err(_) => return Outcome::Ignored,
            Ok(n) => n,
        };
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find(&buf, b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 16 * 1024 {
            respond(
                stream,
                "400 Bad Request",
                "text/plain",
                b"headers too large",
            );
            return Outcome::Ignored;
        }
    };

    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();

    // Every request must carry the pairing code as its path, whatever the
    // method. A wrong or missing code is rejected before the body is read.
    let path = head
        .split_whitespace()
        .nth(1)
        .unwrap_or("")
        .trim_start_matches('/');
    // Browsers probe /favicon.ico on their own; never let that burn an attempt.
    if path == "favicon.ico" {
        respond(stream, "404 Not Found", "text/plain", b"");
        return Outcome::Ignored;
    }
    if !ct_eq(path.as_bytes(), code.as_bytes()) {
        respond(
            stream,
            "403 Forbidden",
            "text/plain",
            b"code d'appairage invalide",
        );
        return Outcome::Unauthorized;
    }

    if !head.starts_with("POST") {
        respond(
            stream,
            "200 OK",
            "text/html; charset=utf-8",
            FORM_HTML.as_bytes(),
        );
        return Outcome::Ignored;
    }

    let want = content_length(&head).unwrap_or(0);
    // A KS is a few hundred bytes; refuse anything far larger before buffering it.
    if want > 8192 {
        respond(
            stream,
            "413 Payload Too Large",
            "text/plain",
            b"trop volumineux",
        );
        return Outcome::Ignored;
    }
    let mut body = buf[header_end..].to_vec();
    while body.len() < want {
        if std::time::Instant::now() >= deadline {
            break;
        }
        match stream.read(&mut tmp) {
            Ok(0) | Err(_) => break,
            Ok(n) => body.extend_from_slice(&tmp[..n]),
        }
    }
    if want > 0 && body.len() > want {
        body.truncate(want);
    }

    let ks = String::from_utf8_lossy(&body).trim().to_string();
    if is_plausible_ks(&ks) {
        respond(stream, "200 OK", "text/plain; charset=utf-8", b"OK");
        Outcome::Ks(ks)
    } else {
        respond(
            stream,
            "400 Bad Request",
            "text/plain; charset=utf-8",
            b"KS invalide",
        );
        Outcome::Ignored
    }
}

/// Constant-time byte-slice equality, so a wrong code cannot be narrowed down
/// by response timing.
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

fn respond(stream: &mut TcpStream, status: &str, content_type: &str, body: &[u8]) {
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn content_length(head: &str) -> Option<usize> {
    head.lines()
        .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
        .and_then(|l| l.split(':').nth(1))
        .and_then(|v| v.trim().parse().ok())
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// The form a phone browser sees. Posts the pasted KS as a raw body (via
/// `fetch` to the current path, which carries the pairing code), so base64
/// `+`/`/`/`=` survive instead of being mangled by form-url-encoding.
const FORM_HTML: &str = r#"<!doctype html><html lang="fr"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Appairage B.tv</title>
<style>body{font-family:system-ui,sans-serif;max-width:40em;margin:2em auto;padding:0 1em}
textarea{width:100%;height:8em;font-family:monospace}button{font-size:1.1em;padding:.5em 1em;margin-top:.5em}
#msg{margin-top:1em;font-weight:bold}</style></head><body>
<h1>Appairage B.tv</h1>
<p>Colle ici le KS B.tv copié depuis l'application de bureau, puis envoie.</p>
<textarea id="ks" placeholder="djJ8..."></textarea><br>
<button onclick="send()">Envoyer à la TV</button>
<p id="msg"></p>
<script>
async function send(){
  const ks=document.getElementById('ks').value.trim();
  const m=document.getElementById('msg');
  try{const r=await fetch(location.pathname,{method:'POST',body:ks});
    m.textContent=r.ok?'KS envoyé à la TV ✔':('Refusé : '+await r.text());}
  catch(e){m.textContent='Erreur réseau : '+e;}
}
</script></body></html>"#;

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn sample_ks() -> String {
        format!("djJ8{}", "A".repeat(300))
    }

    #[test]
    fn rejects_non_ks_input() {
        assert!(!is_plausible_ks(""));
        assert!(!is_plausible_ks("hello"));
        assert!(!is_plausible_ks("djJ8short"));
        assert!(!is_plausible_ks(&format!("djJ8 {}", "A".repeat(300)))); // whitespace
        assert!(is_plausible_ks(&sample_ks()));
    }

    #[test]
    fn qr_matrix_is_square_and_nonempty() {
        let (w, cells) = qr_matrix("http://192.168.1.2:8080/deadbeef").expect("qr");
        assert!(w >= 21);
        assert_eq!(cells.len(), w * w);
        assert!(cells.iter().any(|&d| d), "expected some dark modules");
    }

    #[test]
    fn accepts_ks_only_with_the_right_code_and_never_after_cancel() {
        let dir = std::env::temp_dir().join(format!("rstv-ks-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ks_file = dir.join("btv-ks.txt");
        std::env::set_var("FRENCHETV_BOUYGUES_KS_FILE", &ks_file);

        let pairing = Pairing::bind().unwrap();
        let port = pairing.port;
        let code = pairing.code.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_thread = cancel.clone();
        let handle = std::thread::spawn(move || pairing.serve(cancel_thread));

        // Wrong code with an otherwise valid KS is rejected and NOT stored.
        post(port, "wrongcode", &sample_ks());
        // Right code, junk body: ignored, listener keeps waiting.
        post(port, &code, "not a ks");
        // Right code, valid KS: accepted.
        let ks = sample_ks();
        post(port, &code, &ks);

        let got = handle.join().unwrap();
        assert_eq!(got.as_deref(), Some(ks.as_str()));
        store_ks(&got.unwrap()).unwrap();
        assert_eq!(std::fs::read_to_string(&ks_file).unwrap(), ks);

        // After cancel, the listener returns None without yielding a KS.
        let pairing2 = Pairing::bind().unwrap();
        let cancel2 = Arc::new(AtomicBool::new(false));
        let c2 = cancel2.clone();
        let h2 = std::thread::spawn(move || pairing2.serve(c2));
        cancel2.store(true, Ordering::Relaxed);
        assert_eq!(h2.join().unwrap(), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn post(port: u16, code: &str, body: &str) {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(
            s,
            "POST /{} HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            code,
            body.len(),
            body
        )
        .unwrap();
        let mut resp = String::new();
        let _ = s.read_to_string(&mut resp);
    }
}
