//! What may be logged of a URL or an operator response.
//!
//! Users paste logs into public issues. Stream URLs are signed (the token can be
//! in the path as well as in the query) and operator responses hold session ids,
//! so neither may reach a log statement, or an error message, as is.

/// `scheme://host[:port]` of `raw`, and nothing else of it.
pub fn url(raw: &str) -> String {
    let parsed = url::Url::parse(raw).ok();
    match parsed.as_ref().and_then(|u| Some((u, u.host_str()?))) {
        Some((u, host)) => match u.port() {
            Some(port) => format!("{}://{}:{}", u.scheme(), host, port),
            None => format!("{}://{}", u.scheme(), host),
        },
        None => "<url>".to_owned(),
    }
}

/// Size of a response body, followed by the operator's `description` when it
/// gives one: `142 bytes {"description":"…"}`.
///
/// The JSON comes last so that the explanation can be read back out of an error
/// message to show it to the user.
pub fn body(raw: &str) -> String {
    let size = format!("{} bytes", raw.len());
    let json = serde_json::from_str::<serde_json::Value>(raw).unwrap_or_default();
    match json.get("description").and_then(|d| d.as_str()) {
        Some(text) => {
            let text: String = text
                .split_inclusive(char::is_whitespace)
                .map(|word| match word.contains("://") {
                    true => url(word.trim_end()) + &word[word.trim_end().len()..],
                    false => word.to_owned(),
                })
                .collect();
            format!("{size} {}", serde_json::json!({ "description": text }))
        }
        None => size,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_url_keeps_its_host_and_loses_everything_that_can_be_signed() {
        for (raw, logged) in [
            (
                "https://cdn.example/SECRET/ch1/a.mpd?token=SECRET#SECRET",
                "https://cdn.example",
            ),
            (
                "http://SECRET:SECRET@127.0.0.1:8080/SECRET",
                "http://127.0.0.1:8080",
            ),
            ("/license?token=SECRET", "<url>"),
            ("https/cdn.example/SECRET", "<url>"),
            ("data:SECRET", "<url>"),
            ("", "<url>"),
        ] {
            assert_eq!(url(raw), logged, "for {raw}");
        }
    }

    #[test]
    fn a_body_keeps_its_size_and_the_operators_explanation_only() {
        for (raw, logged) in [
            (
                r#"{"sessionId":"SECRET","description":"Chaîne hors offre."}"#,
                r#"58 bytes {"description":"Chaîne hors offre."}"#,
            ),
            (r#"{"sessionId":"SECRET"}"#, "22 bytes"),
            (r#"{"sessionId":"SECRET","descr"#, "28 bytes"),
            (r#"{"description":{"sessionId":"SECRET"}}"#, "38 bytes"),
            ("<html>SECRET</html>", "19 bytes"),
            (
                r#"{"description":"Voir https://a.example/SECRET?t=SECRET ici"}"#,
                r#"60 bytes {"description":"Voir https://a.example ici"}"#,
            ),
            ("", "0 bytes"),
        ] {
            assert_eq!(body(raw), logged, "for {raw}");
        }
    }
}
