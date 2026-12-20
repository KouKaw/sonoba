//! OpenAI-compatible translation transport. The caller opts in before sending OCR text.

use serde_json::{Value, json};
use std::io::Read;
use std::time::Duration;

pub const DEFAULT_URL: &str = "http://127.0.0.1:1234/v1";
const MAX_RESPONSE: u64 = 256 * 1024;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Config {
    pub enabled: bool,
    pub url: String,
    pub model: String,
    pub plamo: bool,
}

impl Config {
    pub fn validate(&self) -> Result<(), String> {
        self.endpoint().map(|_| ())
    }

    pub fn endpoint(&self) -> Result<String, String> {
        if self.model.trim().is_empty() || self.model.chars().any(char::is_control) {
            return Err("External API: enter a valid model ID.".into());
        }
        let url = self.url.trim().trim_end_matches('/');
        let uri: ureq::http::Uri = url.parse().map_err(|_| "External API: invalid base URL.")?;
        let host = uri.host().unwrap_or("");
        if !matches!(uri.scheme_str(), Some("http" | "https")) || host.is_empty()
            || uri.authority().is_some_and(|a| a.as_str().contains('@'))
            || uri.query().is_some() || url.contains(['#', '\\'])
            || uri.path().trim_end_matches('/').ends_with("/chat/completions")
        {
            return Err("External API: enter an HTTP(S) base URL, e.g. http://127.0.0.1:1234/v1.".into());
        }
        Ok(format!("{url}/chat/completions"))
    }
}

pub fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(30)))
        .max_redirects(0)
        .proxy(None)
        .tls_config(ureq::tls::TlsConfig::builder()
            .provider(ureq::tls::TlsProvider::NativeTls)
            .root_certs(ureq::tls::RootCerts::PlatformVerifier)
            .build())
        .http_status_as_error(false)
        .build()
        .into()
}

pub fn translate(agent: &ureq::Agent, config: &Config, messages: Value, max_tokens: u32) -> Result<String, String> {
    let endpoint = config.endpoint()?;
    let key = key_for_endpoint(&endpoint, crate::api_credentials::read()?,
        || std::env::var("SONOBA_EXTERNAL_API_KEY").ok());
    translate_with_key(agent, config, messages, max_tokens, key.as_deref())
}

fn key_for_endpoint(endpoint: &str, saved: Option<(String, String)>,
    environment: impl FnOnce() -> Option<String>) -> Option<String>
{
    match saved {
        Some((scope, key)) if scope == endpoint => Some(key),
        // Do not fall back to another secret after the user changes the destination.
        Some(_) => None,
        None => environment(),
    }
}

pub(crate) fn checked_key(endpoint: &str, key: &str) -> Result<(), String> {
    if key.is_empty() || key.len() > 2048 || !key.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("External API: invalid API key (use 1–2048 printable ASCII characters without spaces).".into());
    }
    let uri: ureq::http::Uri = endpoint.parse().map_err(|_| "External API: invalid URL.")?;
    if uri.scheme_str() != Some("https") && !matches!(uri.host(), Some("127.0.0.1" | "[::1]")) {
        return Err("External API: use HTTPS for API keys outside loopback.".into());
    }
    Ok(())
}

fn translate_with_key(agent: &ureq::Agent, config: &Config, messages: Value, max_tokens: u32,
    key: Option<&str>) -> Result<String, String>
{
    let endpoint = config.endpoint()?;
    let payload = json!({
        "model": config.model,
        "messages": messages,
        "temperature": 0,
        "max_tokens": max_tokens,
        "stream": false,
    });
    let mut request = agent.post(&endpoint).header("Content-Type", "application/json");
    if let Some(key) = key.map(str::trim).filter(|key| !key.is_empty()) {
        checked_key(&endpoint, key)?;
        request = request.header("Authorization", format!("Bearer {key}"));
    }
    let mut response = request.send(payload.to_string())
        .map_err(|_| "External API: connection failed or timed out (30 s).")?;
    if !response.status().is_success() {
        return Err(format!("External API: HTTP {} (check the URL, model ID, and authentication).", response.status().as_u16()));
    }
    let mut body = Vec::new();
    response.body_mut().as_reader().take(MAX_RESPONSE + 1).read_to_end(&mut body)
        .map_err(|_| "External API: could not read response.")?;
    if body.len() as u64 > MAX_RESPONSE {
        return Err("External API: response too large.".into());
    }
    let reply: Value = serde_json::from_slice(&body).map_err(|_| "External API: invalid JSON response.")?;
    if reply["choices"][0]["finish_reason"] == "length" {
        return Err("External API: translation was cut off at the token limit.".into());
    }
    reply["choices"][0]["message"]["content"].as_str().map(str::trim)
        .filter(|text| !text.is_empty()).map(str::to_owned)
        .ok_or_else(|| "External API: the model returned no translation.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn respects_base_url_and_rejects_credential_urls() {
        let mut c = Config { url: format!("{DEFAULT_URL}/"), model: "translate".into(), ..Config::default() };
        assert_eq!(c.endpoint().unwrap(), "http://127.0.0.1:1234/v1/chat/completions");
        for url in ["http://user:pass@localhost/v1", "ftp://localhost/v1", "http://localhost/v1?x=y",
                    "http://localhost/v1/chat/completions", "http://localhost/v1#x"] {
            c.url = url.into();
            assert!(c.validate().is_err(), "{url}");
        }
    }
    fn mock(status: &str, reply: Value, check: impl FnOnce(Value, Option<String>) + Send + 'static)
        -> (Config, std::thread::JoinHandle<()>)
    {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let config = Config {
            enabled: true, url: format!("http://{}/v1", listener.local_addr().unwrap()),
            model: "translate-model".into(), plamo: false,
        };
        let body = reply.to_string();
        let status = status.to_owned();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(line.trim(), "POST /v1/chat/completions HTTP/1.1");
            let mut len = 0;
            let mut authorization = None;
            loop {
                line.clear();
                reader.read_line(&mut line).unwrap();
                if line.trim().is_empty() { break; }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        len = value.trim().parse().unwrap();
                    } else if name.eq_ignore_ascii_case("authorization") {
                        authorization = Some(value.trim().to_owned());
                    }
                }
            }
            let mut bytes = vec![0; len];
            reader.read_exact(&mut bytes).unwrap();
            check(serde_json::from_slice(&bytes).unwrap(), authorization);
            write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        });
        (config, server)
    }

    #[test]
    fn translates_using_openai_chat_protocol() {
        let (config, server) = mock("200 OK",
            json!({"choices":[{"message":{"content":" 翻訳結果 "},"finish_reason":"stop"}]}),
            |req, authorization| {
                assert!(authorization.is_none());
                assert_eq!(req["model"], "translate-model");
                assert_eq!(req["messages"][0]["content"], "Mock source");
                assert_eq!(req["stream"], false);
            });
        let messages = json!([{"role": "user", "content": "Mock source"}]);
        assert_eq!(translate_with_key(&agent(), &config, messages, 1024, None).unwrap(), "翻訳結果");
        server.join().unwrap();
    }

    #[test]
    fn rejects_http_errors_and_truncated_translations() {
        for (status, body, fragment) in [
            ("401 Unauthorized", json!({}), "HTTP 401"),
            ("200 OK", json!({"choices":[{"message":{"content":"incomplete"},"finish_reason":"length"}]}), "cut off"),
            ("302 Found", json!({}), "HTTP 302"),
        ] {
            let (config, server) = mock(status, body, |_, authorization| assert!(authorization.is_none()));
            let error = translate_with_key(&agent(), &config, json!([]), 1, None).unwrap_err();
            assert!(error.contains(fragment), "{error}");
            server.join().unwrap();
        }
    }

    #[test]
    fn sends_bearer_key_and_validates_transport_before_connecting() {
        let (config, server) = mock("200 OK",
            json!({"choices":[{"message":{"content":"OK"}}]}),
            |_, authorization| assert_eq!(authorization.as_deref(), Some("Bearer dummy-api-key")));
        assert_eq!(translate_with_key(&agent(), &config, json!([]), 1, Some("dummy-api-key")).unwrap(), "OK");
        server.join().unwrap();

        let insecure = Config { url: "http://192.0.2.1/v1".into(), ..config };
        let error = translate_with_key(&agent(), &insecure, json!([]), 1, Some("dummy-api-key")).unwrap_err();
        assert!(error.contains("use HTTPS"));
        assert!(!error.contains("dummy-api-key"));
        assert!(checked_key("https://example.invalid/v1/chat/completions", "x\r\nX-Test: x").is_err());
        assert!(checked_key("https://example.invalid/v1/chat/completions", "dummy-api-key").is_ok());
    }

    #[test]
    fn stored_key_is_scoped_to_exact_endpoint_and_overrides_legacy_environment() {
        let endpoint = "https://example.invalid/v1/chat/completions";
        let saved = || Some((endpoint.into(), "stored-test-key".into()));
        let environment = || Some("legacy-test-key".into());

        assert_eq!(key_for_endpoint(endpoint, saved(), environment).as_deref(), Some("stored-test-key"));
        for other in ["https://other.invalid/v1/chat/completions",
                      "https://example.invalid/v2/chat/completions"] {
            assert_eq!(key_for_endpoint(other, saved(), environment), None);
        }
        assert_eq!(key_for_endpoint(endpoint, None, environment).as_deref(), Some("legacy-test-key"));
        assert_eq!(key_for_endpoint(endpoint, None, || None), None);
    }

}
