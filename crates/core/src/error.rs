use crate::redact;
use thiserror::Error;

// These messages can end up in logs. `Network` and `UnexpectedResponse` strip
// what they hold; a caller that builds one of the `String` variants must do it.

#[derive(Debug, Error)]
pub enum OperatorError {
    #[error("invalid credentials")]
    InvalidCredentials,
    #[error("authentication failed: {0}")]
    AuthFailed(String),
    #[error("token refresh failed: {0}")]
    TokenRefreshFailed(String),
    #[error("network error: {0}")]
    Network(#[source] reqwest::Error),
    #[error("unexpected response: status {status}, body: {}", redact::body(.body))]
    UnexpectedResponse { status: u16, body: String },
    #[error("channel list parse error: {0}")]
    ParseChannels(String),
    /// The operator offers no way to play this stream. The message is shown to
    /// the user as is.
    #[error("{0}")]
    StreamUnavailable(String),
    /// The subscriber session (e.g. Bouygues KS) is missing, expired or
    /// rejected — distinct from [`StreamUnavailable`] so the UI can re-run the
    /// login and retry rather than just showing the message. The string is
    /// user-facing. NOT returned for "not in your subscription": that stays
    /// `StreamUnavailable`, so a non-subscribed channel never triggers a login.
    #[error("{0}")]
    SessionExpired(String),
}

#[derive(Debug, Error)]
pub enum StreamError {
    #[error("stream resolution failed: {0}")]
    ResolutionFailed(String),
    #[error("network error: {0}")]
    Network(#[source] reqwest::Error),
}

#[derive(Debug, Error)]
pub enum EpgError {
    #[error("EPG fetch failed: {0}")]
    FetchFailed(String),
    #[error("EPG parse error: {0}")]
    ParseError(String),
    #[error("network error: {0}")]
    Network(#[source] reqwest::Error),
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("config directory not found")]
    NoDirFound,
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("toml parse error: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("toml serialize error: {0}")]
    Serialize(#[from] toml::ser::Error),
}

#[derive(Debug, Error)]
pub enum LogoCacheError {
    #[error("cache directory not found")]
    NoDirFound,
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("network error: {0}")]
    Network(#[source] reqwest::Error),
}

/// Not `#[from]`: a `reqwest::Error` prints the full URL it failed on.
macro_rules! network_error_without_url {
    ($($error:ident),+) => {$(
        impl From<reqwest::Error> for $error {
            fn from(e: reqwest::Error) -> Self {
                Self::Network(e.without_url())
            }
        }
    )+};
}
network_error_without_url!(OperatorError, StreamError, EpgError, LogoCacheError);

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// Everything a log could print of `e`: itself, its causes, its `Debug`.
    fn printed(e: &dyn std::error::Error) -> String {
        let mut out = format!("{e:?}");
        let mut next = Some(e);
        while let Some(e) = next {
            out.push_str(&format!(" | {e}"));
            next = e.source();
        }
        out
    }

    #[tokio::test]
    async fn a_network_error_does_not_print_the_signed_url_it_failed_on() {
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let signed = format!("{}/SECRET/a.mpd?token=SECRET", server.uri());
        let fail = || async {
            let response = reqwest::get(&signed).await.unwrap();
            response.error_for_status().unwrap_err()
        };
        assert!(printed(&fail().await).contains("SECRET"), "proves nothing");

        for printed in [
            printed(&OperatorError::from(fail().await)),
            printed(&StreamError::from(fail().await)),
            printed(&EpgError::from(fail().await)),
            printed(&LogoCacheError::from(fail().await)),
        ] {
            assert!(!printed.contains("SECRET"), "{printed}");
            assert!(printed.contains("503"), "{printed}");
        }
    }

    #[test]
    fn a_refused_request_prints_its_status_and_reason_without_the_session() {
        let e = OperatorError::UnexpectedResponse {
            status: 403,
            body: r#"{"sessionId":"SECRET","description":"Hors offre."}"#.into(),
        };
        assert_eq!(
            e.to_string(),
            r#"unexpected response: status 403, body: 50 bytes {"description":"Hors offre."}"#
        );
    }
}
