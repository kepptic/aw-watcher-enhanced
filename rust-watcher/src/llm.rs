#![allow(dead_code)]
//! LLM integration for OCR text summarization.
//!
//! Calls Ollama's local API to summarize screen OCR text into
//! structured context (keywords, client, project).

use std::cell::RefCell;
use std::time::{Duration, Instant};

use log::{debug, info, warn};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};

use crate::config::LlmConfig;

const TEXT_SUMMARIZE_PROMPT: &str = r#"Extract structured data from this screenshot OCR text.
- keywords: Up to 8 single-word keywords (no phrases)
- client: Client/company name or null
- project: Project name or null
- summary: One short sentence about the activity

OCR text:
"#;

/// JSON schema for Ollama structured output (format parameter).
/// Ensures the model always returns valid, parseable JSON.
const JSON_SCHEMA: &str = r#"{"type":"object","properties":{"keywords":{"type":"array","items":{"type":"string"}},"client":{"type":["string","null"]},"project":{"type":["string","null"]},"summary":{"type":"string"}},"required":["keywords","summary"]}"#;

/// LLM response for OCR summarization.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LlmSummary {
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default)]
    pub client: Option<String>,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
}

/// Ollama API request.
#[derive(Serialize)]
struct OllamaRequest {
    model: String,
    prompt: String,
    stream: bool,
    format: serde_json::Value,
    options: OllamaOptions,
}

#[derive(Serialize)]
struct OllamaOptions {
    temperature: f32,
    num_predict: u32,
    num_ctx: u32,
}

/// Context window size. Our prompts need far less, but Ollama keeps one loaded
/// copy per model and reloads it whenever this value changes, so it has to match
/// the other local apps that use the same model. It is set explicitly because
/// Gemma 4's own default (131072) allocates gigabytes of KV cache.
const NUM_CTX: u32 = 8192;

/// Pause after the first failed request; it doubles with each further failure.
const FIRST_PAUSE: Duration = Duration::from_secs(30);
const MAX_PAUSE: Duration = Duration::from_secs(600);

/// Spaces out requests while Ollama is failing. A request that times out makes
/// Ollama abort the model load it had started, so retrying every few seconds
/// keeps a busy machine loading and never finishing.
#[derive(Default)]
struct Backoff {
    failures: u32,
    retry_at: Option<Instant>,
}

impl Backoff {
    fn is_paused(&self, now: Instant) -> bool {
        self.retry_at.is_some_and(|t| now < t)
    }

    /// Record a failure and return the pause that follows it.
    fn failed(&mut self, now: Instant) -> Duration {
        let pause = FIRST_PAUSE
            .saturating_mul(2u32.saturating_pow(self.failures))
            .min(MAX_PAUSE);
        self.failures = self.failures.saturating_add(1);
        self.retry_at = Some(now + pause);
        pause
    }

    /// Record a success and return how many failures came before it.
    fn succeeded(&mut self) -> u32 {
        std::mem::take(self).failures
    }
}

/// Ollama API response.
#[derive(Deserialize)]
struct OllamaResponse {
    response: String,
}

pub struct LlmClient {
    client: Client,
    config: LlmConfig,
    base_url: String,
    backoff: RefCell<Backoff>,
}

impl LlmClient {
    pub fn new(config: &LlmConfig) -> Self {
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs_f64(config.timeout))
            .build()
            .unwrap_or_else(|_| {
                Client::builder()
                    .no_proxy()
                    .build()
                    .expect("no-proxy HTTP client")
            });

        Self {
            client,
            config: config.clone(),
            base_url: "http://localhost:11434".into(),
            backoff: RefCell::default(),
        }
    }

    /// Check if Ollama is available.
    pub fn is_available(&self) -> bool {
        self.client
            .get(&self.base_url)
            .timeout(Duration::from_secs(2))
            .send()
            .is_ok()
    }

    /// Summarize OCR text using the LLM (without context).
    pub fn summarize_ocr(&self, ocr_text: &str) -> Option<LlmSummary> {
        self.summarize_ocr_with_context(ocr_text, "", "")
    }

    /// Summarize OCR text with app/title context for better accuracy.
    /// The app and title tell the LLM which window is focused.
    pub fn summarize_ocr_with_context(
        &self,
        ocr_text: &str,
        app: &str,
        title: &str,
    ) -> Option<LlmSummary> {
        if !self.config.enabled || ocr_text.trim().is_empty() {
            return None;
        }
        if self.backoff.borrow().is_paused(Instant::now()) {
            return None;
        }

        // Truncate long text (find char boundary to avoid panic on multi-byte chars)
        let text = if ocr_text.len() > 2000 {
            let mut end = 2000;
            while !ocr_text.is_char_boundary(end) {
                end -= 1;
            }
            &ocr_text[..end]
        } else {
            ocr_text
        };

        let context = if !app.is_empty() {
            format!("\nActive app: {app}\nWindow title: {title}\n")
        } else {
            String::new()
        };

        let prompt = format!("{TEXT_SUMMARIZE_PROMPT}{context}\"{text}\"");
        let schema: serde_json::Value =
            serde_json::from_str(JSON_SCHEMA).expect("invalid JSON schema");

        let request = OllamaRequest {
            model: self.config.model.clone(),
            prompt,
            stream: false,
            format: schema,
            options: OllamaOptions {
                temperature: 0.0,
                num_predict: 384,
                num_ctx: NUM_CTX,
            },
        };

        let url = format!("{}/api/generate", self.base_url);
        let result = self
            .client
            .post(&url)
            .json(&request)
            .send()
            .and_then(|resp| resp.error_for_status())
            .and_then(|resp| resp.json::<OllamaResponse>());
        match result {
            Ok(resp) => {
                let failures = self.backoff.borrow_mut().succeeded();
                if failures > 0 {
                    info!("LLM is answering again after {failures} failed request(s)");
                }
                parse_llm_response(&resp.response)
            }
            Err(e) => {
                let pause = self.backoff.borrow_mut().failed(Instant::now());
                let reason = if e.is_timeout() {
                    "timed out".to_string()
                } else {
                    e.to_string()
                };
                warn!("LLM request failed ({reason}); pausing for {}s", pause.as_secs());
                None
            }
        }
    }
}

/// Parse the LLM response text, extracting JSON from possibly noisy output.
fn parse_llm_response(text: &str) -> Option<LlmSummary> {
    let trimmed = text.trim();

    // Try direct parse
    if let Ok(summary) = serde_json::from_str::<LlmSummary>(trimmed) {
        return Some(summary);
    }

    // Try to find JSON in the response (LLMs sometimes wrap in markdown)
    if let Some(start) = trimmed.find('{') {
        if let Some(end) = trimmed.rfind('}') {
            if start < end {
                let json_str = &trimmed[start..=end];
                if let Ok(summary) = serde_json::from_str::<LlmSummary>(json_str) {
                    return Some(summary);
                }
            }
        }
    }

    // Don't log the response itself: it can echo screen text.
    debug!("Could not parse LLM response ({} chars)", trimmed.chars().count());
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_clean_json() {
        let json = r#"{"keywords":["python","auth"],"client":"ACME","project":"api","summary":"Writing code"}"#;
        let result = parse_llm_response(json).unwrap();
        assert_eq!(result.keywords, vec!["python", "auth"]);
        assert_eq!(result.client.as_deref(), Some("ACME"));
        assert_eq!(result.project.as_deref(), Some("api"));
    }

    #[test]
    fn test_parse_markdown_wrapped() {
        let text = "Here's the analysis:\n```json\n{\"keywords\":[\"rust\"],\"client\":null,\"project\":\"my-proj\",\"summary\":\"Coding\"}\n```";
        let result = parse_llm_response(text).unwrap();
        assert_eq!(result.keywords, vec!["rust"]);
        assert_eq!(result.project.as_deref(), Some("my-proj"));
    }

    #[test]
    fn test_parse_partial_fields() {
        let json = r#"{"keywords":["test"]}"#;
        let result = parse_llm_response(json).unwrap();
        assert_eq!(result.keywords, vec!["test"]);
        assert!(result.client.is_none());
    }

    #[test]
    fn test_parse_garbage() {
        assert!(parse_llm_response("this is not json at all").is_none());
    }

    const OK_BODY: &str = r#"{"response":"{\"keywords\":[\"rust\"],\"summary\":\"Coding\"}"}"#;

    /// Local stand-in for Ollama. Answers every request with `reply`, or never
    /// answers when it is `None`. Returns a client for it and the bodies received.
    fn fake_ollama(
        reply: Option<(&'static str, &'static str)>,
        timeout: f64,
    ) -> (LlmClient, std::sync::mpsc::Receiver<serde_json::Value>) {
        use std::io::{BufRead, BufReader, Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut unanswered = Vec::new();
            for stream in listener.incoming() {
                let mut reader = BufReader::new(stream.unwrap());
                let mut len = 0;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; len];
                reader.read_exact(&mut body).unwrap();
                if tx.send(serde_json::from_slice(&body).unwrap()).is_err() {
                    return;
                }
                let mut stream = reader.into_inner();
                match reply {
                    Some((status, body)) => write!(
                        stream,
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .unwrap(),
                    None => unanswered.push(stream),
                }
            }
        });

        let mut client = LlmClient::new(&LlmConfig {
            enabled: true,
            timeout,
            ..Default::default()
        });
        client.base_url = format!("http://{addr}");
        (client, rx)
    }

    #[test]
    fn test_request_uses_shared_context_size() {
        let (client, requests) = fake_ollama(Some(("200 OK", OK_BODY)), 5.0);
        assert!(client.summarize_ocr("text").is_some());
        assert_eq!(requests.recv().unwrap()["options"]["num_ctx"], 8192);
    }

    #[test]
    fn test_no_request_right_after_an_error() {
        let (client, requests) = fake_ollama(Some(("500 Internal Server Error", "{}")), 5.0);
        assert!(client.summarize_ocr("one").is_none());
        assert!(client.summarize_ocr("two").is_none());
        assert_eq!(requests.try_iter().count(), 1);
    }

    #[test]
    fn test_no_request_right_after_a_timeout() {
        let (client, _requests) = fake_ollama(None, 0.5);
        assert!(client.summarize_ocr("one").is_none());
        assert!(client.summarize_ocr("two").is_none());
        // A second request would time out too and count as a second failure.
        assert_eq!(client.backoff.borrow().failures, 1);
    }

    #[test]
    fn test_requests_continue_while_they_succeed() {
        let (client, requests) = fake_ollama(Some(("200 OK", OK_BODY)), 5.0);
        assert!(client.summarize_ocr("one").is_some());
        assert!(client.summarize_ocr("two").is_some());
        assert_eq!(requests.try_iter().count(), 2);
    }

    #[test]
    fn test_a_success_ends_the_backoff() {
        let (client, requests) = fake_ollama(Some(("200 OK", OK_BODY)), 5.0);
        client.backoff.replace(Backoff {
            failures: 3,
            retry_at: Some(Instant::now()), // the pause is just over
        });
        assert!(client.summarize_ocr("one").is_some());
        assert_eq!(client.backoff.borrow().failures, 0);
        assert!(client.summarize_ocr("two").is_some());
        assert_eq!(requests.try_iter().count(), 2);
    }

    #[test]
    fn test_pause_doubles_up_to_the_limit_and_resets() {
        let now = Instant::now();
        let mut backoff = Backoff::default();
        assert!(!backoff.is_paused(now));
        let pauses: Vec<u64> = (0..7).map(|_| backoff.failed(now).as_secs()).collect();
        assert_eq!(pauses, [30, 60, 120, 240, 480, 600, 600]);
        assert!(backoff.is_paused(now + Duration::from_secs(599)));
        assert!(!backoff.is_paused(now + Duration::from_secs(600)));

        // Ollama down for days must not overflow the pause.
        backoff.failures = u32::MAX;
        assert_eq!(backoff.failed(now), MAX_PAUSE);

        backoff.succeeded();
        assert!(!backoff.is_paused(now));
        assert_eq!(backoff.failed(now), FIRST_PAUSE);
    }

    #[test]
    fn test_ignores_http_proxy() {
        use std::io::{ErrorKind, Read};
        use std::net::TcpListener;
        use std::process::{Command, Stdio};

        const CHILD_ENV: &str = "LLM_CLIENT_NO_PROXY_TEST_CHILD";

        if std::env::var_os(CHILD_ENV).is_some() {
            let (client, requests) = fake_ollama(Some(("200 OK", OK_BODY)), 5.0);
            assert!(
                client.summarize_ocr("text").is_some(),
                "LlmClient should reach Ollama directly"
            );
            requests
                .recv_timeout(Duration::from_secs(5))
                .expect("fake Ollama did not receive the request");
            return;
        }

        let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
        proxy.set_nonblocking(true).unwrap();
        let proxy_url = format!("http://{}", proxy.local_addr().unwrap());

        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "llm::tests::test_ignores_http_proxy"])
            .env("HTTP_PROXY", &proxy_url)
            .env("http_proxy", &proxy_url)
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .env_remove("ALL_PROXY")
            .env_remove("all_proxy")
            .env(CHILD_ENV, "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(15);
        let mut proxy_hit = false;
        let status = loop {
            match proxy.accept() {
                Ok((stream, _)) => {
                    proxy_hit = true;
                    drop(stream);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => panic!("proxy accept failed: {e}"),
            }
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("child test timed out");
            }
            std::thread::sleep(Duration::from_millis(10));
        };

        if let Ok((stream, _)) = proxy.accept() {
            proxy_hit = true;
            drop(stream);
        }

        let mut stdout = String::new();
        let mut stderr = String::new();
        if let Some(mut out) = child.stdout.take() {
            let _ = out.read_to_string(&mut stdout);
        }
        if let Some(mut err) = child.stderr.take() {
            let _ = err.read_to_string(&mut stderr);
        }

        assert!(!proxy_hit, "LlmClient connected to HTTP_PROXY");
        assert!(
            status.success(),
            "child test failed ({status}):\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(
            stdout.contains("running 1 test"),
            "expected child to run 1 test:\n{stdout}"
        );
    }
}
