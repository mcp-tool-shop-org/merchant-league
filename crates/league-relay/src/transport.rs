//! HTTP transport abstraction, OpenRouter `ureq` implementation, local
//! OpenAI-compatible VM implementation, and directory mock transport.
//!
//! All relay logic runs against [`Transport`] so tests and offline mock runs
//! exercise every code path. [`UreqTransport`] can only be constructed from a
//! [`LiveGate`], and [`LocalOpenAiTransport`] can only be constructed from a
//! [`LocalGate`] (which refuses any API key, enforces loopback / VM-local URLs,
//! disables HTTP redirects, ignores environment proxies, and never sends an
//! `Authorization` header).

use crate::error::{RelayError, StructuredError, ToStructuredError};
use crate::seats::{
    validate_local_apply_template_url, validate_local_base_url, validate_local_tokenize_url,
};
use crate::secret::{ApiKey, LiveGate, LocalGate, redact_and_truncate, redact_secrets};
use serde::Deserialize;
use std::fmt;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use ureq::Agent;

/// Default OpenRouter Chat Completions endpoint.
pub const OPENROUTER_CHAT_COMPLETIONS_URL: &str = "https://openrouter.ai/api/v1/chat/completions";

/// Raw HTTP status and text body returned by a [`Transport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawHttpResponse {
    /// HTTP status code (for example `200`, `429`, `502`).
    pub status: u16,
    /// Raw UTF-8 response body.
    pub body: String,
}

/// Transport-layer failure prior to receiving a complete HTTP response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportError {
    /// The seat's wall timeout expired before a complete response arrived.
    Timeout,
    /// Redacted connection, DNS, TLS, or body-read error.
    Network(String),
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TransportError::Timeout => f.write_str("request timed out"),
            TransportError::Network(msg) => write!(f, "transport error: {msg}"),
        }
    }
}

impl std::error::Error for TransportError {}

impl TransportError {
    /// Stable `SCREAMING_SNAKE_CASE` error identifier (`SHIP_GATE.md` `:26`).
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Timeout => "TRANSPORT_TIMEOUT",
            Self::Network(_) => "TRANSPORT_NETWORK",
        }
    }
}

impl ToStructuredError for TransportError {
    fn to_structured_error(&self) -> StructuredError {
        match self {
            Self::Timeout => StructuredError::new(
                self.code(),
                self.to_string(),
                "increase the seat's timeout_secs (and max_gpu_secs_per_call if local) or retry when the endpoint is responsive",
                true,
            ),
            Self::Network(msg) => StructuredError::new(
                self.code(),
                redact_secrets(&self.to_string(), None),
                "verify the local server or OpenRouter endpoint is reachable and returns valid HTTP responses",
                true,
            )
            .with_cause(redact_secrets(msg, None)),
        }
    }
}

/// Synchronous HTTP transport for chat-completions POST calls and local token counting.
pub trait Transport: Send + Sync {
    /// Send `body` (JSON) to `url` bounded by wall timeout `timeout`.
    fn post_chat_completions(
        &self,
        url: &str,
        body: &str,
        timeout: Duration,
    ) -> Result<RawHttpResponse, TransportError>;

    /// Count model tokens in `text` via the local server's `POST /tokenize` endpoint (`A-3`,
    /// `<https://docs.vllm.ai/en/stable/serving/online_serving/openai_compatible_server/#tokenizer-api>`).
    ///
    /// Transports without a tokenizer endpoint return `Err` so the relay refuses the turn
    /// rather than guessing by word or character count.
    fn count_tokens(
        &self,
        tokenize_url: &str,
        model: &str,
        text: &str,
        timeout: Duration,
    ) -> Result<usize, TransportError> {
        let _ = (tokenize_url, model, text, timeout);
        Err(TransportError::Network(
            "token counting endpoint (/tokenize) is unavailable on this transport".to_owned(),
        ))
    }

    /// Render chat messages, tools, and template options via `POST /apply-template`
    /// (`tools/server/server.cpp:292`, `tools/server/server-context.cpp:5416-5426`).
    ///
    /// Transports without `/apply-template` support fail closed.
    fn apply_template(
        &self,
        apply_template_url: &str,
        body: &str,
        timeout: Duration,
    ) -> Result<String, TransportError> {
        let _ = (apply_template_url, body, timeout);
        Err(TransportError::Network(
            "apply-template endpoint (/apply-template) is unavailable on this transport".to_owned(),
        ))
    }

    /// Tokenize rendered text via `POST /tokenize` returning server token IDs
    /// (`tools/server/server.cpp:290`, `tools/server/server-context.cpp:5440-5479`).
    ///
    /// Transports without `/tokenize` token ID support fail closed.
    fn tokenize_prompt(
        &self,
        tokenize_url: &str,
        content: &str,
        add_special: bool,
        parse_special: bool,
        timeout: Duration,
    ) -> Result<Vec<u64>, TransportError> {
        let _ = (tokenize_url, content, add_special, parse_special, timeout);
        Err(TransportError::Network(
            "token ID endpoint (/tokenize) is unavailable on this transport".to_owned(),
        ))
    }
}

/// Map a `ureq::Error` into a redacted [`TransportError`].
pub fn map_ureq_error(err: ureq::Error, key: &ApiKey) -> TransportError {
    match err {
        ureq::Error::Timeout(_) => TransportError::Timeout,
        other => TransportError::Network(redact_secrets(&other.to_string(), Some(key))),
    }
}

/// Map a keyless local `ureq::Error` into a redacted [`TransportError`].
pub fn map_local_ureq_error(err: ureq::Error) -> TransportError {
    match err {
        ureq::Error::Timeout(_) => TransportError::Timeout,
        other => TransportError::Network(redact_secrets(&other.to_string(), None)),
    }
}

/// Live OpenRouter HTTPS transport backed by `ureq`.
///
/// Requires a [`LiveGate`] so it cannot be constructed unless `--live`,
/// `--cap-credits`, and `OPENROUTER_API_KEY` were all verified. Enforces
/// HTTPS-only endpoints, disables HTTP redirects (`max_redirects(0)`), and
/// bounds connect timeouts so `Authorization: Bearer` never leaves over plain
/// HTTP or follows a redirect.
pub struct UreqTransport {
    gate: LiveGate,
    agent: Agent,
    #[cfg(test)]
    https_only: bool,
}

impl UreqTransport {
    /// Build a live `ureq` transport from a verified [`LiveGate`].
    pub fn new(gate: LiveGate) -> Self {
        let agent: Agent = Agent::config_builder()
            .http_status_as_error(false)
            .https_only(true)
            .max_redirects(0)
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_global(Some(Duration::from_secs(180)))
            .build()
            .into();
        Self {
            gate,
            agent,
            #[cfg(test)]
            https_only: true,
        }
    }

    #[cfg(test)]
    pub(crate) fn new_allow_http_for_loopback_test(gate: LiveGate) -> Self {
        let agent: Agent = Agent::config_builder()
            .http_status_as_error(false)
            .https_only(false)
            .max_redirects(0)
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_global(Some(Duration::from_secs(180)))
            .build()
            .into();
        Self {
            gate,
            agent,
            https_only: false,
        }
    }
}

impl fmt::Debug for UreqTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UreqTransport")
            .field("gate", &self.gate)
            .finish()
    }
}

impl Transport for UreqTransport {
    fn post_chat_completions(
        &self,
        url: &str,
        body: &str,
        timeout: Duration,
    ) -> Result<RawHttpResponse, TransportError> {
        let parsed = url::Url::parse(url).map_err(|e| {
            TransportError::Network(redact_secrets(&e.to_string(), Some(self.gate.api_key())))
        })?;
        let enforce_https = {
            #[cfg(test)]
            {
                self.https_only
            }
            #[cfg(not(test))]
            {
                true
            }
        };
        if enforce_https && !parsed.scheme().eq_ignore_ascii_case("https") {
            return Err(TransportError::Network(format!(
                "live OpenRouter transport refuses non-https endpoint scheme '{}'",
                parsed.scheme()
            )));
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(TransportError::Network(
                "live OpenRouter transport refuses userinfo credentials in endpoint URL".to_owned(),
            ));
        }
        let auth = format!("Bearer {}", self.gate.api_key().secret_str());
        let resp = self
            .agent
            .post(url)
            .config()
            .timeout_global(Some(timeout))
            .build()
            .header("Authorization", &auth)
            .header("Content-Type", "application/json")
            .send(body)
            .map_err(|e| map_ureq_error(e, self.gate.api_key()))?;
        let status = resp.status().as_u16();
        let text = resp
            .into_body()
            .read_to_string()
            .map_err(|e| map_ureq_error(e, self.gate.api_key()))?;
        Ok(RawHttpResponse { status, body: text })
    }
}

/// Keyless HTTP transport for OpenAI-compatible servers (vLLM or similar) on loopback / VM.
///
/// Requires a [`LocalGate`], sends no `Authorization` header, disables HTTP
/// redirects (`max_redirects(0)`), ignores environment proxies (`proxy(None)`),
/// and re-validates every target URL against loopback and the gate's allowed
/// VM-local hosts before connecting.
#[derive(Clone)]
pub struct LocalOpenAiTransport {
    gate: LocalGate,
    agent: Arc<Agent>,
}

impl fmt::Debug for LocalOpenAiTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalOpenAiTransport")
            .field("gate", &self.gate)
            .finish()
    }
}

fn format_non_200_local_error(endpoint: &str, status: u16, body: &str) -> String {
    let snippet = redact_and_truncate(body.trim(), None, 200);
    if snippet.is_empty() {
        format!("{endpoint} returned HTTP {status}")
    } else {
        format!("{endpoint} returned HTTP {status}: {snippet}")
    }
}

/// Compute a cooperative socket timeout for `ureq` inside [`LocalOpenAiTransport::post_local_json`]
/// so `ureq` times out before the relay's outer wall-clock `recv_timeout(timeout)` fires.
fn local_http_request_timeout(timeout: Duration) -> Duration {
    if timeout >= Duration::from_millis(500) {
        timeout.saturating_sub(Duration::from_millis(30))
    } else if timeout >= Duration::from_millis(180) {
        timeout.saturating_sub(Duration::from_millis(15))
    } else if timeout > Duration::from_millis(4) {
        let margin = (timeout / 5).max(Duration::from_millis(2));
        timeout.saturating_sub(margin)
    } else {
        timeout
    }
}

impl LocalOpenAiTransport {
    /// Build a keyless local transport from a verified [`LocalGate`].
    pub fn new(gate: LocalGate) -> Self {
        let agent: Agent = Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .proxy(None)
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_global(Some(Duration::from_secs(180)))
            .build()
            .into();
        Self {
            gate,
            agent: Arc::new(agent),
        }
    }

    /// Underlying [`LocalGate`].
    pub fn gate(&self) -> &LocalGate {
        &self.gate
    }

    fn post_local_json(
        &self,
        validated_url: &str,
        body: &str,
        timeout: Duration,
    ) -> Result<RawHttpResponse, TransportError> {
        let req_timeout = local_http_request_timeout(timeout);
        let resp = self
            .agent
            .post(validated_url)
            .config()
            .timeout_global(Some(req_timeout))
            .build()
            .header("Content-Type", "application/json")
            .send(body)
            .map_err(map_local_ureq_error)?;
        let status = resp.status().as_u16();
        let text = resp
            .into_body()
            .read_to_string()
            .map_err(map_local_ureq_error)?;
        Ok(RawHttpResponse { status, body: text })
    }
}

impl Transport for LocalOpenAiTransport {
    fn post_chat_completions(
        &self,
        url: &str,
        body: &str,
        timeout: Duration,
    ) -> Result<RawHttpResponse, TransportError> {
        let (validated_endpoint, _) =
            validate_local_base_url("local", url, self.gate.allowed_vm_hosts())
                .map_err(|e| TransportError::Network(e.to_string()))?;
        self.post_local_json(&validated_endpoint, body, timeout)
    }

    /// Count model tokens in `text` via `llama.cpp` (`b11433`) `POST /tokenize`
    /// (`tools/server/server-context.cpp:5440-5479`).
    ///
    /// Sends `add_special: false` (because scratchpad text is embedded inside the `user` prompt
    /// rather than tokenized as a full conversation with sequence BOS tokens) and
    /// `parse_special: true` (matching chat completion prompt tokenization at
    /// `server-context.cpp:4650`). Refuses with `SCRATCHPAD_TOKENIZE_FAILED` unless the reply
    /// is a JSON object containing strictly an integer array `"tokens"`.
    fn count_tokens(
        &self,
        tokenize_url: &str,
        _model: &str,
        text: &str,
        timeout: Duration,
    ) -> Result<usize, TransportError> {
        let ids = self
            .post_tokenize_tokens(tokenize_url, text, false, true, timeout)
            .map_err(|err| match err {
                TransportError::Timeout => TransportError::Network(
                    "SCRATCHPAD_TOKENIZE_FAILED: request timed out".to_owned(),
                ),
                TransportError::Network(msg) => {
                    TransportError::Network(format!("SCRATCHPAD_TOKENIZE_FAILED: {msg}"))
                }
            })?;
        Ok(ids.len())
    }

    fn apply_template(
        &self,
        apply_template_url: &str,
        body: &str,
        timeout: Duration,
    ) -> Result<String, TransportError> {
        let (validated_url, _) = validate_local_apply_template_url(
            "local",
            apply_template_url,
            self.gate.allowed_vm_hosts(),
        )
        .map_err(|e| TransportError::Network(e.to_string()))?;
        let resp = self.post_local_json(&validated_url, body, timeout)?;
        if resp.status != 200 {
            return Err(TransportError::Network(format_non_200_local_error(
                "POST /apply-template",
                resp.status,
                &resp.body,
            )));
        }
        let parsed: serde_json::Value = serde_json::from_str(&resp.body).map_err(|_| {
            TransportError::Network("POST /apply-template returned invalid JSON".to_owned())
        })?;
        let Some(prompt) = parsed.get("prompt").and_then(serde_json::Value::as_str) else {
            return Err(TransportError::Network(
                "POST /apply-template response missing string 'prompt'".to_owned(),
            ));
        };
        Ok(prompt.to_owned())
    }

    fn tokenize_prompt(
        &self,
        tokenize_url: &str,
        content: &str,
        add_special: bool,
        parse_special: bool,
        timeout: Duration,
    ) -> Result<Vec<u64>, TransportError> {
        let ids =
            self.post_tokenize_tokens(tokenize_url, content, add_special, parse_special, timeout)?;
        if ids.is_empty() {
            return Err(TransportError::Network(
                "POST /tokenize returned empty 'tokens' array".to_owned(),
            ));
        }
        Ok(ids)
    }
}

impl LocalOpenAiTransport {
    fn post_tokenize_tokens(
        &self,
        tokenize_url: &str,
        content: &str,
        add_special: bool,
        parse_special: bool,
        timeout: Duration,
    ) -> Result<Vec<u64>, TransportError> {
        let (validated_url, _) =
            validate_local_tokenize_url("local", tokenize_url, self.gate.allowed_vm_hosts())
                .map_err(|e| TransportError::Network(e.to_string()))?;
        let payload = serde_json::json!({
            "content": content,
            "add_special": add_special,
            "parse_special": parse_special,
        })
        .to_string();
        let resp = self.post_local_json(&validated_url, &payload, timeout)?;
        if resp.status != 200 {
            return Err(TransportError::Network(format_non_200_local_error(
                "POST /tokenize",
                resp.status,
                &resp.body,
            )));
        }
        let parsed: serde_json::Value = serde_json::from_str(&resp.body).map_err(|_| {
            TransportError::Network("POST /tokenize returned invalid JSON".to_owned())
        })?;
        let Some(obj) = parsed.as_object() else {
            return Err(TransportError::Network(
                "POST /tokenize response must be a JSON object".to_owned(),
            ));
        };
        if obj.len() != 1 || !obj.contains_key("tokens") {
            return Err(TransportError::Network(
                "POST /tokenize response must contain only 'tokens'".to_owned(),
            ));
        }
        let Some(arr) = obj.get("tokens").and_then(serde_json::Value::as_array) else {
            return Err(TransportError::Network(
                "POST /tokenize response missing array 'tokens'".to_owned(),
            ));
        };
        arr.iter()
            .map(serde_json::Value::as_u64)
            .collect::<Option<Vec<u64>>>()
            .ok_or_else(|| {
                TransportError::Network(
                    "POST /tokenize 'tokens' entries must all be non-negative integers".to_owned(),
                )
            })
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct MockRuleWire {
    when_contains: String,
    #[serde(default = "default_ok_status")]
    status: u16,
    #[serde(default)]
    response: serde_json::Value,
    #[cfg(any(test, feature = "test-hooks"))]
    #[serde(default)]
    panic_message: Option<String>,
    #[cfg(any(test, feature = "test-hooks"))]
    #[serde(default)]
    sleep_ms: Option<u64>,
}

fn default_ok_status() -> u16 {
    200
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct MockFileWire {
    rules: Vec<MockRuleWire>,
    #[serde(default)]
    apply_template_prompt: Option<String>,
    #[serde(default)]
    tokenize_ids: Option<Vec<u64>>,
}

#[derive(Debug, Clone)]
struct MockRule {
    needle: String,
    status: u16,
    resp_body: String,
    #[cfg(any(test, feature = "test-hooks"))]
    panic_message: Option<String>,
    #[cfg(any(test, feature = "test-hooks"))]
    sleep_ms: Option<u64>,
}

/// Offline file-backed mock transport for `league-relay turn --mock-dir <dir>`.
#[derive(Debug, Clone)]
pub struct MockDirTransport {
    rules: Vec<MockRule>,
    apply_template_prompt: Option<String>,
    tokenize_ids: Option<Vec<u64>>,
}

impl MockDirTransport {
    /// Load canned mock responses from `<dir>/responses.json`.
    pub fn load(dir: &Path) -> Result<Self, RelayError> {
        Self::load_with_key(dir, None)
    }

    /// Load canned mock responses from `<dir>/responses.json`, redacting any error details.
    pub fn load_with_key(dir: &Path, redaction_key: Option<&ApiKey>) -> Result<Self, RelayError> {
        let path = dir.join("responses.json");
        let raw = fs::read_to_string(&path).map_err(|e| {
            RelayError::Io(redact_secrets(
                &format!("could not read {}: {e}", path.display()),
                redaction_key,
            ))
        })?;
        let parsed: MockFileWire = serde_json::from_str(&raw).map_err(|e| {
            RelayError::Io(redact_secrets(
                &format!("invalid mock JSON in {}: {e}", path.display()),
                redaction_key,
            ))
        })?;
        let rules = parsed
            .rules
            .into_iter()
            .map(|r| MockRule {
                needle: r.when_contains,
                status: r.status,
                resp_body: r.response.to_string(),
                #[cfg(any(test, feature = "test-hooks"))]
                panic_message: r.panic_message,
                #[cfg(any(test, feature = "test-hooks"))]
                sleep_ms: r.sleep_ms,
            })
            .collect();
        Ok(Self {
            rules,
            apply_template_prompt: parsed.apply_template_prompt,
            tokenize_ids: parsed.tokenize_ids,
        })
    }
}

impl Transport for MockDirTransport {
    fn post_chat_completions(
        &self,
        _url: &str,
        body: &str,
        _timeout: Duration,
    ) -> Result<RawHttpResponse, TransportError> {
        for rule in &self.rules {
            if body.contains(&rule.needle) {
                #[cfg(any(test, feature = "test-hooks"))]
                if let Some(ms) = rule.sleep_ms {
                    std::thread::sleep(Duration::from_millis(ms));
                }
                #[cfg(any(test, feature = "test-hooks"))]
                if let Some(panic_msg) = &rule.panic_message {
                    panic!("{panic_msg}");
                }
                return Ok(RawHttpResponse {
                    status: rule.status,
                    body: rule.resp_body.clone(),
                });
            }
        }
        Err(TransportError::Network(
            "no matching rule in mock responses.json".to_owned(),
        ))
    }

    fn apply_template(
        &self,
        _apply_template_url: &str,
        _body: &str,
        _timeout: Duration,
    ) -> Result<String, TransportError> {
        self.apply_template_prompt.clone().ok_or_else(|| {
            TransportError::Network(
                "POST /apply-template is not configured in mock responses.json".to_owned(),
            )
        })
    }

    fn tokenize_prompt(
        &self,
        _tokenize_url: &str,
        _content: &str,
        _add_special: bool,
        _parse_special: bool,
        _timeout: Duration,
    ) -> Result<Vec<u64>, TransportError> {
        self.tokenize_ids
            .clone()
            .filter(|ids| !ids.is_empty())
            .ok_or_else(|| {
                TransportError::Network(
                    "POST /tokenize token IDs are not configured in mock responses.json".to_owned(),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    struct MinimalTransport;

    impl Transport for MinimalTransport {
        fn post_chat_completions(
            &self,
            _url: &str,
            _body: &str,
            _timeout: Duration,
        ) -> Result<RawHttpResponse, TransportError> {
            Err(TransportError::Network("unused".to_owned()))
        }
    }

    fn spawn_scripted_http(responses: Vec<(u16, String)>) -> (String, thread::JoinHandle<()>) {
        let listener = match TcpListener::bind("127.0.0.1:0") {
            Ok(l) => l,
            Err(e) => panic!("bind 127.0.0.1:0: {e}"),
        };
        let addr = match listener.local_addr() {
            Ok(a) => a,
            Err(e) => panic!("local_addr: {e}"),
        };
        let handle = thread::spawn(move || {
            let mut queue = VecDeque::from(responses);
            while let Some((status, body)) = queue.pop_front() {
                let (mut stream, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(e) => panic!("accept: {e}"),
                };
                let mut buf = Vec::new();
                let mut tmp = [0_u8; 512];
                let mut header_end = None;
                while header_end.is_none() {
                    match stream.read(&mut tmp) {
                        Ok(0) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&tmp[..n]);
                            header_end =
                                buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4);
                        }
                        Err(_) => break,
                    }
                }
                if let Some(hdr_end) = header_end {
                    let hdr_str = String::from_utf8_lossy(&buf[..hdr_end]);
                    let content_len = hdr_str
                        .lines()
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            if k.eq_ignore_ascii_case("Content-Length") {
                                v.trim().parse::<usize>().ok()
                            } else {
                                None
                            }
                        })
                        .unwrap_or(0);
                    let mut remaining = (hdr_end + content_len).saturating_sub(buf.len());
                    while remaining > 0 {
                        let chunk = remaining.min(tmp.len());
                        match stream.read(&mut tmp[..chunk]) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => remaining -= n,
                        }
                    }
                }
                let wire = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(wire.as_bytes());
                let _ = stream.flush();
            }
        });
        (format!("http://127.0.0.1:{}", addr.port()), handle)
    }

    #[test]
    fn local_and_mock_transport_apply_template_and_tokenize_cover_ok_and_error_paths() {
        let minimal = MinimalTransport;
        let timeout = Duration::from_secs(2);
        assert!(
            minimal
                .apply_template("http://127.0.0.1:1/apply-template", "{}", timeout)
                .is_err()
        );
        assert!(
            minimal
                .tokenize_prompt("http://127.0.0.1:1/tokenize", "hi", true, true, timeout)
                .is_err()
        );

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "ml_transport_mock_test_{}_{stamp}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        if let Err(e) = fs::create_dir_all(&dir) {
            panic!("mkdir {}: {e}", dir.display());
        }
        assert!(MockDirTransport::load(&dir).is_err());

        let resp_path = dir.join("responses.json");
        if let Err(e) = fs::write(&resp_path, r#"{"rules":[]}"#) {
            panic!("write empty mock: {e}");
        }
        let empty_mock = match MockDirTransport::load(&dir) {
            Ok(m) => m,
            Err(e) => panic!("load empty mock: {e}"),
        };
        assert!(
            empty_mock
                .apply_template("http://127.0.0.1:1/apply-template", "{}", timeout)
                .is_err()
        );
        assert!(
            empty_mock
                .tokenize_prompt("http://127.0.0.1:1/tokenize", "x", true, true, timeout)
                .is_err()
        );

        if let Err(e) = fs::write(
            &resp_path,
            r#"{"rules":[],"apply_template_prompt":"TPL_OK","tokenize_ids":[5,6,7]}"#,
        ) {
            panic!("write populated mock: {e}");
        }
        let pop_mock = match MockDirTransport::load(&dir) {
            Ok(m) => m,
            Err(e) => panic!("load populated mock: {e}"),
        };
        assert_eq!(
            pop_mock
                .apply_template("http://127.0.0.1:1/apply-template", "{}", timeout)
                .ok()
                .as_deref(),
            Some("TPL_OK")
        );
        assert_eq!(
            pop_mock
                .tokenize_prompt("http://127.0.0.1:1/tokenize", "x", true, true, timeout)
                .ok(),
            Some(vec![5, 6, 7])
        );
        let _ = fs::remove_dir_all(&dir);

        let gate = match LocalGate::acquire(false, Some(20.0), false, &[]) {
            Ok(g) => g,
            Err(e) => panic!("LocalGate: {e}"),
        };
        let tx = LocalOpenAiTransport::new(gate);

        assert!(
            tx.apply_template("https://example.com/apply-template", "{}", timeout)
                .is_err()
        );
        assert!(
            tx.tokenize_prompt("https://example.com/tokenize", "p", true, true, timeout)
                .is_err()
        );

        let (base, handle) = spawn_scripted_http(vec![
            (500, "err".to_owned()),
            (200, "not-json".to_owned()),
            (200, r#"{"other":"x"}"#.to_owned()),
            (200, r#"{"prompt":"RENDERED"}"#.to_owned()),
            (500, "err".to_owned()),
            (200, "not-json".to_owned()),
            (200, r#"{"other":1}"#.to_owned()),
            (200, r#"{"tokens":["bad"]}"#.to_owned()),
            (200, r#"{"tokens":[]}"#.to_owned()),
            (200, r#"{"tokens":[10,20,30]}"#.to_owned()),
            (200, r#"{"count":5}"#.to_owned()),
            (
                200,
                r#"{"count":5,"max_model_len":8192,"tokens":[]}"#.to_owned(),
            ),
            (200, r#"{"tokens":[]}"#.to_owned()),
            (200, r#"{"tokens":[11,22,33,44]}"#.to_owned()),
        ]);

        let tpl_url = format!("{base}/apply-template");
        let tok_url = format!("{base}/tokenize");
        assert!(tx.apply_template(&tpl_url, "{}", timeout).is_err());
        assert!(tx.apply_template(&tpl_url, "{}", timeout).is_err());
        assert!(tx.apply_template(&tpl_url, "{}", timeout).is_err());
        assert_eq!(
            tx.apply_template(&tpl_url, "{}", timeout).ok().as_deref(),
            Some("RENDERED")
        );

        assert!(
            tx.tokenize_prompt(&tok_url, "RENDERED", true, true, timeout)
                .is_err()
        );
        assert!(
            tx.tokenize_prompt(&tok_url, "RENDERED", true, true, timeout)
                .is_err()
        );
        assert!(
            tx.tokenize_prompt(&tok_url, "RENDERED", true, true, timeout)
                .is_err()
        );
        assert!(
            tx.tokenize_prompt(&tok_url, "RENDERED", true, true, timeout)
                .is_err()
        );
        assert!(
            tx.tokenize_prompt(&tok_url, "RENDERED", true, true, timeout)
                .is_err()
        );
        assert_eq!(
            tx.tokenize_prompt(&tok_url, "RENDERED", true, true, timeout)
                .ok(),
            Some(vec![10, 20, 30])
        );

        let old_count_err = tx
            .count_tokens(&tok_url, "Qwen/Qwen3-14B", "note text", timeout)
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(old_count_err.contains("SCRATCHPAD_TOKENIZE_FAILED"));
        let old_mixed_err = tx
            .count_tokens(&tok_url, "Qwen/Qwen3-14B", "note text", timeout)
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(old_mixed_err.contains("SCRATCHPAD_TOKENIZE_FAILED"));
        assert_eq!(
            tx.count_tokens(&tok_url, "Qwen/Qwen3-14B", "", timeout)
                .ok(),
            Some(0)
        );
        assert_eq!(
            tx.count_tokens(&tok_url, "Qwen/Qwen3-14B", "four tokens here", timeout)
                .ok(),
            Some(4)
        );
        let _ = handle.join();
        assert!(tx.apply_template(&tpl_url, "{}", timeout).is_err());
    }

    #[test]
    fn ureq_transport_enforces_https_only_no_redirects_and_timeout_without_leaking_key() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let secret = "sk-or-v1-liveTransportTestSecret99";
        let acquire_gate = || {
            let key_res = ApiKey::from_env_reader(|_| Some(secret.to_owned()));
            match LiveGate::acquire(true, Some(2.5), key_res) {
                Ok(g) => g,
                Err(e) => panic!("LiveGate::acquire: {e}"),
            }
        };
        let tx = UreqTransport::new(acquire_gate());
        assert!(!format!("{tx:?}").contains(secret));

        // Plain http:// and userinfo@ are refused before touching the wire.
        let plain_listener = match TcpListener::bind("127.0.0.1:0") {
            Ok(l) => l,
            Err(e) => panic!("bind plain_listener: {e}"),
        };
        let plain_addr = match plain_listener.local_addr() {
            Ok(a) => a,
            Err(e) => panic!("plain local_addr: {e}"),
        };
        let _ = plain_listener.set_nonblocking(true);

        let err_http = tx
            .post_chat_completions(
                &format!("http://{plain_addr}/v1/chat/completions"),
                "{}",
                Duration::from_secs(1),
            )
            .err()
            .unwrap_or_else(|| panic!("http:// endpoint must be rejected"));
        assert!(!err_http.to_string().contains(secret));
        assert!(plain_listener.accept().is_err());

        let err_userinfo = tx
            .post_chat_completions(
                &format!("https://user:pass@{plain_addr}/v1/chat/completions"),
                "{}",
                Duration::from_secs(1),
            )
            .err()
            .unwrap_or_else(|| panic!("userinfo endpoint must be rejected"));
        assert!(!err_userinfo.to_string().contains(secret));

        // 302 redirect target is never contacted because max_redirects(0) is enforced.
        let target_listener = match TcpListener::bind("127.0.0.1:0") {
            Ok(l) => l,
            Err(e) => panic!("bind target: {e}"),
        };
        let target_addr = match target_listener.local_addr() {
            Ok(a) => a,
            Err(e) => panic!("target local_addr: {e}"),
        };
        let _ = target_listener.set_nonblocking(true);
        let target_hit = Arc::new(AtomicBool::new(false));
        let target_hit_bg = Arc::clone(&target_hit);
        let target_stop = Arc::new(AtomicBool::new(false));
        let target_stop_bg = Arc::clone(&target_stop);
        let target_th = thread::spawn(move || {
            while !target_stop_bg.load(Ordering::SeqCst) {
                match target_listener.accept() {
                    Ok((mut s, _)) => {
                        target_hit_bg.store(true, Ordering::SeqCst);
                        let _ = s.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                        );
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let src_listener = match TcpListener::bind("127.0.0.1:0") {
            Ok(l) => l,
            Err(e) => panic!("bind src: {e}"),
        };
        let src_addr = match src_listener.local_addr() {
            Ok(a) => a,
            Err(e) => panic!("src local_addr: {e}"),
        };
        let src_th = thread::spawn(move || {
            for idx in 0..2 {
                let (mut stream, _) = match src_listener.accept() {
                    Ok(pair) => pair,
                    Err(e) => panic!("src accept: {e}"),
                };
                let mut tmp = [0_u8; 512];
                let mut buf = Vec::new();
                while !buf.ends_with(b"}") {
                    match stream.read(&mut tmp) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    }
                }
                let wire = if idx == 0 {
                    format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://{target_addr}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".to_owned()
                };
                let _ = stream.write_all(wire.as_bytes());
                let _ = stream.flush();
                let _ = stream.shutdown(std::net::Shutdown::Write);
            }
        });

        let loopback_tx = UreqTransport::new_allow_http_for_loopback_test(acquire_gate());
        let redir_resp = match loopback_tx.post_chat_completions(
            &format!("http://{src_addr}/v1/chat/completions"),
            r#"{"ping":1}"#,
            Duration::from_secs(2),
        ) {
            Ok(r) => r,
            Err(e) => panic!("expected non-followed 302 response: {e}"),
        };
        assert_eq!(redir_resp.status, 302);
        assert!(!target_hit.load(Ordering::SeqCst));

        let ok_resp = match loopback_tx.post_chat_completions(
            &format!("http://{src_addr}/v1/chat/completions"),
            r#"{"ping":2}"#,
            Duration::from_secs(2),
        ) {
            Ok(r) => r,
            Err(e) => panic!("expected 200 ok on reused agent: {e}"),
        };
        assert_eq!(ok_resp.status, 200);
        assert_eq!(ok_resp.body, "{}");

        target_stop.store(true, Ordering::SeqCst);
        let _ = src_th.join();
        let _ = target_th.join();
    }

    #[test]
    fn local_transport_non_200_apply_template_and_tokenize_preserve_redacted_body_snippets() {
        let gate = match LocalGate::acquire(false, Some(20.0), false, &[]) {
            Ok(g) => g,
            Err(e) => panic!("LocalGate: {e}"),
        };
        let tx = LocalOpenAiTransport::new(gate);
        let timeout = Duration::from_secs(2);
        let secret = "sk-or-v1-localSnippetSecret42";
        let tpl_err_body = format!(
            r#"{{"error":{{"message":"Tool call IDs should be alphanumeric strings with length 9! secret={secret} {}"}}}}"#,
            "X".repeat(260)
        );
        let tok_err_body = format!("tokenize backend failed Bearer {secret} tail");

        let (base, handle) = spawn_scripted_http(vec![
            (400, tpl_err_body),
            (502, tok_err_body),
            (404, "   ".to_owned()),
        ]);

        let tpl_err = match tx.apply_template(&format!("{base}/apply-template"), "{}", timeout) {
            Ok(v) => panic!("expected HTTP 400 error, got {v}"),
            Err(e) => e.to_string(),
        };
        assert!(tpl_err.contains("POST /apply-template returned HTTP 400:"));
        assert!(tpl_err.contains("Tool call IDs should be alphanumeric strings with length 9!"));
        assert!(!tpl_err.contains(secret));
        assert!(tpl_err.chars().count() <= 260);

        let tok_err =
            match tx.tokenize_prompt(&format!("{base}/tokenize"), "hi", true, true, timeout) {
                Ok(v) => panic!("expected HTTP 502 error, got {v:?}"),
                Err(e) => e.to_string(),
            };
        assert!(tok_err.contains("POST /tokenize returned HTTP 502:"));
        assert!(tok_err.contains("tokenize backend failed"));
        assert!(!tok_err.contains(secret));

        let blank_err = match tx.apply_template(&format!("{base}/apply-template"), "{}", timeout) {
            Ok(v) => panic!("expected HTTP 404 error, got {v}"),
            Err(e) => e.to_string(),
        };
        assert!(blank_err.ends_with("POST /apply-template returned HTTP 404"));

        let _ = handle.join();
    }

    #[test]
    fn local_http_request_timeout_preserves_margin_below_180ms() {
        assert_eq!(
            local_http_request_timeout(Duration::from_millis(600)),
            Duration::from_millis(570)
        );
        assert_eq!(
            local_http_request_timeout(Duration::from_millis(250)),
            Duration::from_millis(235)
        );
        assert_eq!(
            local_http_request_timeout(Duration::from_millis(180)),
            Duration::from_millis(165)
        );
        assert_eq!(
            local_http_request_timeout(Duration::from_millis(150)),
            Duration::from_millis(120)
        );
        assert_eq!(
            local_http_request_timeout(Duration::from_millis(50)),
            Duration::from_millis(40)
        );
        assert_eq!(
            local_http_request_timeout(Duration::from_millis(10)),
            Duration::from_millis(8)
        );
        assert_eq!(
            local_http_request_timeout(Duration::from_millis(5)),
            Duration::from_millis(3)
        );
        assert_eq!(
            local_http_request_timeout(Duration::from_millis(4)),
            Duration::from_millis(4)
        );

        let listener = match TcpListener::bind("127.0.0.1:0") {
            Ok(l) => l,
            Err(e) => panic!("bind: {e}"),
        };
        let addr = match listener.local_addr() {
            Ok(a) => a,
            Err(e) => panic!("local_addr: {e}"),
        };
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let server_th = thread::spawn(move || {
            if let Ok((_stream, _)) = listener.accept() {
                let _ = release_rx.recv_timeout(Duration::from_secs(2));
            }
        });
        let gate = match LocalGate::acquire(false, Some(20.0), false, &[]) {
            Ok(g) => g,
            Err(e) => panic!("LocalGate: {e}"),
        };
        let tx = LocalOpenAiTransport::new(gate);
        let started = std::time::Instant::now();
        let res = tx.post_chat_completions(
            &format!("http://127.0.0.1:{}/v1/chat/completions", addr.port()),
            "{}",
            Duration::from_millis(120),
        );
        let elapsed = started.elapsed();
        assert_eq!(res, Err(TransportError::Timeout));
        assert!(
            elapsed < Duration::from_secs(1),
            "sub-180ms timeout must abort cooperatively: {elapsed:?}"
        );
        let _ = release_tx.send(());
        let _ = server_th.join();
    }
}
