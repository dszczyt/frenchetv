# Operator API notes

Reverse-engineered details for each operator. Update this file alongside any
code change to an operator's auth, channel list, or stream resolution.

## Orange TV

- Phased auth (`uses_phased_auth() == true`): `/api/access` → `/api/login` →
  `/api/password` or app-push (AOM) polling. Session handle is the `wassup`
  cookie; `tv_token` is scraped from the homepage HTML and refreshed every
  ~25 min.
- Channel list: `pds/v1/live/ew` JSON (`{"channels":[…]}`).
- Streams are Widevine-protected DASH → the desktop UI runs a local DRM proxy
  (`crates/ui-desktop/src/drm/`) before handing the MPD to mpv.

## Bouygues Bbox / B.tv

Implemented in `crates/core/src/operator/bouygues.rs`. Flow reverse-engineered
from the community Kodi addon
[`plugin.video.bouyguestv`](https://github.com/FoxXav/plugin.video.bouyguestv)
(melmorabity, GPL-2.0) — the Bouygues analog of `plugin.video.orange.fr`.

**Credentials:** Bouygues requires **three** fields — last name, identifier,
password. The last name is surfaced via `OperatorKind::extra_credential_label()`
and passed through `Operator::set_extra_credential()` before `authenticate()`.

**Auth (phased — Keycloak CIAM + CAS + mandatory MFA OTP).** The 2020 addon's
direct `/cas/login` POST is dead: that URL now 302s to a SPA. The live flow
(observed 2026-05) is brokered through Keycloak and forces a one-time code:

1. `begin_auth`: `POST https://oauth2.bouyguestelecom.fr/authorize`
   (`client_id=a360.bouyguestelecom.fr`, `response_type=id_token token`,
   `redirect_uri=https://www.bouyguestelecom.fr/mon-compte/`) and **follow the
   redirect chain**: oauth2 → `ciam.bouyguestelecom.fr` realm `aegis`
   (`kc_idp_hint=picasso`, `authn_method=mfa-otp-bytel`) → back to
   `www.mon-compte.bouyguestelecom.fr/cas/login?service=…`, which serves the
   Apereo CAS form (`id=fm1`, posts to its own URL). Scrape its hidden inputs:
   single-use `execution`, `_eventId=submit`, `conversationId`, …
2. `complete_auth_password`: POST `username` + `password` + the scraped hidden
   inputs back to the form URL. Wrong password → **401** + re-rendered form
   (`InvalidCredentials`). Correct password → the MFA flow. `handle_form_response`
   then drives the Picasso webflow:
   - **Contact selection** (`<form id="contactSelectionForm">`): the page's JS
     reads `window.LOGIN_CONFIG.OtpMethod.{tel,email}` (masked, e.g.
     `06 ** ** ** 76`) into the hidden `maskedValue` and clicks the
     `_eventId_submit` button. We replicate that (prefer `tel`) — this triggers
     the SMS send and advances to the code form. → phase `Otp`.
   - **OTP entry** (`window.LOGIN_CONFIG.OtpInput`, `<input id="codeOtp"
     name="token" type="hidden">`): the code field is `token`.
3. `submit_otp`: echo the form's fields, set `token=<code>`, fire the
   `_eventId_submit` button → 302 chain → `redirect_uri#access_token=…&id_token=…`.

⚠️ reqwest **drops the URL fragment** while following redirects (Python's
`requests` keeps it). The client uses a redirect policy that *stops* at any hop
whose target starts with `redirect_uri`, then reads the raw `Location` header —
fragment intact. The chain to the login form never transits `redirect_uri`, so
it is followed fully; only the final token hop is halted.

The `id_token` is a JWT; we decode (no signature check) its `exp` and
`id_personne` claims. Session is persisted as `"access_token\nid_token"`;
`restore_session()` rejects an expired `id_token` (we can't silently refresh
without the password, which is never persisted, and OTP is interactive).

> **Auth status:** ✅ verified end-to-end against a live account (2026-05-31),
> including the SMS OTP. A trusted-device cookie (`MFATRUSTED`) is set, so repeat
> logins may skip the OTP.

### Channel list: implemented (Kaltura). Playback: works, given a subscriber KS.

The old 2020 endpoints are dead (`list-chaines.json` / the get-url Lambda). The
current B.tv stack is a **Kaltura OTT** backend (partner `3199`); the channel
list is public, but live *playback* is gated by a **PFS security WASM module**.

**Channel list — works (`fetch_channels`):**
1. `POST api.bgp1.ott.kaltura.com/api_v3/service/ottUser/action/anonymousLogin`
   `{partnerId:3199}` → `result.ks` (an **anonymous** Kaltura session — no user
   credentials needed; the lineup is not behind the PFS credential).
2. `GET cache.bgp1.ott.kaltura.com/api_v3/service/lineup/action/get/partnerid/3199`
   with `Authorization: Bearer <ks>` → `result.objects[]` (452 channels on
   2027-01-01). Each: `id` (Kaltura asset id), `name`, `externalId`, `lcn`
   (channel number), `images[]` (logos, in no fixed order; `PIC_SQUARE_DARK` is
   the one for dark backgrounds), `tags.genre.objects[0].value` (category).
   `description` is **not** a name: it differs from `name` on 63 channels, often
   with a slogan. Falls back to the static M3U on any failure.

**Playback — implemented (`resolve_stream`), with the subscriber KS obtained by
the app itself through an embedded-WebView login (see below):**

The KS is read from `btv-ks.txt` in the config dir, written by the `btv-login`
helper after a B.tv web login; `FRENCHETV_BOUYGUES_KS_FILE` still points a run at
an alternate file for diagnostics. Without a KS, `resolve_stream` reports that
playback is unavailable. With one, the desktop app played TF1 through its own
Widevine module on 2027-01-01. The chain is plain HTTP, also checked that day up to a license
answering 200 on France 2, Arte, M6, BFM TV, LCP and CANAL+ (beIN SPORTS 1,
outside the test subscription, gave `NotEntitled`):
1. `POST api.bgp1.ott.kaltura.com/api_v3/service/asset/action/getPlaybackContext`
   `{assetId:<lineup id>, assetType:"media", contextDataParams:{assetFileIds:
   <mediaFiles[].id>, context:"PLAYBACK", urlType:"DIRECT", adapterData:
   {playbackType:{objectType:"KalturaStringValue", value:"LIVE"}}}, ks:<KS>}`,
   for the file of type `LIVE_OTT_DASH_HD`, else `LIVE_OTT_DASH_SD` →
   `result.sources[]` with `url` (`https://bt-api-int.bouyguestelecom.fr/api/
   sessions/v1/bpk-tv/<key>/dash_cenc/index.mpd`) and `drm[]`, whose
   `WIDEVINE_CENC` entry carries a JWT in `data`.
2. `GET` that manifest with `drm_jwt: <JWT>` and `accept: application/json`, plus
   `?network=IN&uid=&apn=&imei=&minrate=1000000&maxrate=4000000&rateshaping=40000000&bk-ml=1`
   (empty values included). Without either header, the query or a `User-Agent`
   (any value), the gateway answers 400 "Missing mandatory parameters". The
   license endpoint also wants a `User-Agent`. The manifest redirects (307) to
   `*.cdn.bouygtel.fr`; init segments there need no header. Video is encrypted,
   audio is clear.
3. `POST https://bt-api-int.bouyguestelecom.fr/api/licenses/v1/widevine` with the
   raw Widevine challenge, the same `drm_jwt`, `accept: application/octet-stream`
   and the matching `content-type`. In the 2026-05-31 capture the JWT lived 120 s.

Neither 2 nor 3 sends `Authorization: Basic`; that header is only on the
account and device endpoints. This contradicts the static-Basic premise of
`docs/superpowers/plans/2026-05-31-bouygues-native-playback.md`: do not
implement that plan as written.

The KS cannot be minted from credentials. An anonymous KS is refused
(`NotEntitled`, checked 2027-01-01 on TF1 and France 2). `ottUser/login` with the
account email + password is rejected (error 1011). On the web the subscriber KS
stays inside `/tv-direct/wasm/wasm_comm_module.wasm`, a 4.3 MB C++/OpenSSL "PFS"
security module, which mints it over a forward-secret, device-attested channel
and adds it to outgoing requests: it is not in `localStorage`, and no captured
HTTP response carries it. rstv does not reimplement that module — it runs it.

**How the app gets the KS — the `btv-login` helper.** A separate desktop binary
(crate `btv-login`) opens B.tv's real login page in an embedded WebView
(WebKitGTK on Linux; the Fire TV path will use Android System WebView), lets the
PFS module mint the KS, and reads it back from the page's own network traffic.
Four things had to line up, proven on 2027-01-01 (KS validated against
`getPlaybackContext` on TF1 → 8 sources incl. `DASH_HD`):

- **SharedArrayBuffer.** The PFS module is an Emscripten-pthread build and needs
  the `SharedArrayBuffer` global. WebKitGTK withholds it unless JSC is told to
  expose it — set `JSC_useSharedArrayBuffer=1` before the engine starts, or the
  module fails at load with "Erreur PFS-DMS". (Chromium WebViews generally
  expose `SharedArrayBuffer`; whether Fire TV's Android System WebView does, and
  under what cross-origin-isolation conditions, is **unverified** — the Fire TV
  path is not yet built or tested.)
- **Engine-level capture.** The KS is minted in the PFS worker thread and never
  reaches main-thread `fetch`/XHR. The helper hooks the engine resource loader
  (`resource-load-started`, which fires for worker requests) and reads the
  `x-kaltura-secret` request header — the ~460-char subscriber KS the app
  attaches to its authenticated `bt-api-int` calls. Keying on that header name
  avoids the anonymous lineup KS (carried as `Authorization: Bearer`). On
  Android the intended equivalent is `WebViewClient.shouldInterceptRequest`,
  but whether it exposes the worker's request headers is **unverified**.
- **Chrome User-Agent.** WebKitGTK's default UA reads as Safari, and the app's
  `isSafari()` check then mints a FairPlay/HLS KS; rstv plays Widevine/DASH. A
  Chrome UA makes it mint a DASH-capable KS.
- **24 h cache / silent refresh.** The KS is valid ~24 h. The WebView profile
  (cookies) is persisted under the config dir, so reopening mints a fresh KS
  with no login — provided the cached KS is not reused. The app handles this on
  the refresh path: `btv-login --refresh` rejects a captured KS equal to the
  stored (stale) one and waits for a freshly minted value, and `resolve_stream`
  reads the KS file fresh each call so the refreshed value is picked up with no
  operator rebuild. **Not measured yet:** whether the persisted WebView session
  renews itself once the 24 h are over, i.e. whether a day-old profile re-mints
  silently or forces a new login + OTP.

> **How this was mapped:** first a Playwright-driven instrumented Chrome
> captured the authenticated session's traffic during a real login + OTP; then
> the embedded-WebView route above was proven end to end with WebKitGTK. No
> credentials or tokens are stored in the repo. Unit tests exercise the auth
> flow against `wiremock` mocks.
>
> **Not circumvention:** the helper reads the app's own authenticated session's
> header; the PFS module mints the KS legitimately; the Chrome UA only selects
> the DASH flavour rstv's Widevine player supports.


## EPG feeds

The schedule comes from a public XMLTV feed, not from the operators —
`Operator::fetch_epg` returns `None` for both, so `EpgProvider` always falls
through to the feed. The URL is configurable (`[epg] feed_url` in
`config.toml`); `DEFAULT_FEED_URL` is only a starting point, and
`RETIRED_FEED_URLS` migrates installs off ones that have gone bad.

**Always check a candidate feed's timestamps against reality before adopting
it.** Coverage is the obvious metric and the misleading one: a feed can offer
hundreds of channels and place every programme at the wrong time.

The check that matters takes a minute. Pick a programme whose broadcast time
is common knowledge — TF1's `JT 13h` and `JT 20h` are ideal, being daily and
named after their slot — and confirm the feed puts them at 13:00 and 20:00
Paris:

```bash
curl -s "<feed-url>" -o /tmp/feed.xml
# then find TF1's channel id and print the start times of its news bulletins
```

Feeds evaluated so far:

| Feed | Channels | Verdict |
|---|---|---|
| `xmltvfr.fr/xmltv/xmltv_tnt.xml` | ~30 | **Current default.** Honest `+0200` offsets; both bulletins land correctly. |
| `xmltvfr.fr/xmltv/xmltv.xml` | many | Same source, so presumably as accurate, but ~146MB — too heavy to refetch on a Fire TV. Reasonable to configure on desktop. |
| `epg.pw/xmltv/epg_FR.xml` | ~516 | **Retired.** Every programme shifted a consistent +8 hours while declaring `+0000`: `JT 20h` at 04:00, `JT 13h` at 21:00 Paris. |
| `xmltv.ch/xmltv/xmltv-tnt-fr.xml` | — | **Retired.** 503 on every request. |

Wide coverage of wrong times is worse than narrow coverage of right ones: an
unmatched channel shows "Programme non disponible", which is honest, whereas a
mistimed one looks authoritative and is not.
