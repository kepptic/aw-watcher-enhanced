//! ActivityWatch HTTP client.
//!
//! Communicates with aw-server via its REST API.
//! Handles bucket creation, heartbeats, and event insertion.

use std::collections::HashMap;
use std::time::Duration;

use chrono::{DateTime, Utc};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Error, Debug)]
pub enum AwError {
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("aw-server returned {status}: {body}")]
    Status { status: u16, body: String },
}

/// Turn a non-success response into `AwError::Status`, keeping the server's
/// message (aw-server explains rejected heartbeats and missing API keys).
fn check(resp: reqwest::blocking::Response) -> Result<reqwest::blocking::Response, AwError> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let body: String = resp.text().unwrap_or_default().chars().take(300).collect();
    Err(AwError::Status { status: status.as_u16(), body })
}

/// Candidate aw-server-rust config files for the local server, in the order
/// the official Python aw-client reads them.
fn server_config_candidates(testing: bool) -> Vec<std::path::PathBuf> {
    let Some(base) = dirs::config_dir() else {
        return Vec::new();
    };
    if testing {
        vec![
            base.join("activitywatch-testing").join("aw-server-rust").join("config.toml"),
            base.join("activitywatch").join("aw-server-rust").join("config-testing.toml"),
        ]
    } else {
        vec![base.join("activitywatch").join("aw-server-rust").join("config.toml")]
    }
}

/// `[auth] api_key` from a server config, if set and its port matches.
fn api_key_from_config(text: &str, port: u16, default_port: u16) -> Option<String> {
    let value: toml::Value = toml::from_str(text).ok()?;
    let configured_port = match value.get("port") {
        Some(toml::Value::Integer(p)) => *p,
        Some(toml::Value::String(s)) => s.trim().parse().ok()?,
        _ => i64::from(default_port),
    };
    if configured_port != i64::from(port) {
        return None;
    }
    let key = value.get("auth")?.get("api_key")?.as_str()?.trim();
    (!key.is_empty()).then(|| key.to_string())
}

/// API key of the local aw-server-rust (ActivityWatch 0.14+ optional auth).
/// `AW_API_KEY` wins when set, for servers configured elsewhere.
fn local_api_key(port: u16, testing: bool) -> Option<String> {
    if let Ok(k) = std::env::var("AW_API_KEY") {
        let k = k.trim().to_string();
        if !k.is_empty() {
            return Some(k);
        }
    }
    server_config_candidates(testing).into_iter().find_map(|path| {
        let text = std::fs::read_to_string(&path).ok()?;
        api_key_from_config(&text, port, port)
    })
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Event {
    pub timestamp: DateTime<Utc>,
    #[serde(default)]
    pub duration: f64,
    pub data: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Bucket {
    pub id: String,
    #[serde(rename = "type")]
    pub bucket_type: String,
    pub client: String,
    pub hostname: String,
    #[serde(default)]
    pub data: serde_json::Map<String, serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created: Option<DateTime<Utc>>,
}

pub struct AwClient {
    client: Client,
    base_url: String,
    pub name: String,
    pub hostname: String,
}

impl AwClient {
    pub fn new(name: &str, testing: bool) -> Result<Self, AwError> {
        let port = if testing { 5666 } else { 5600 };
        let base_url = format!("http://127.0.0.1:{}", port);
        let hostname = gethostname::gethostname().to_string_lossy().to_string();

        let mut headers = reqwest::header::HeaderMap::new();
        if let Some(key) = local_api_key(port, testing) {
            match reqwest::header::HeaderValue::from_str(&format!("Bearer {key}")) {
                Ok(mut v) => {
                    v.set_sensitive(true);
                    headers.insert(reqwest::header::AUTHORIZATION, v);
                    log::info!("Using aw-server API key from local server config");
                }
                Err(_) => log::warn!("aw-server API key has invalid characters; not sent"),
            }
        }

        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(5))
            .default_headers(headers)
            .build()?;

        Ok(Self {
            client,
            base_url,
            name: name.to_string(),
            hostname,
        })
    }

    /// Create a bucket, ignoring "already exists" errors.
    pub fn create_bucket(&self, bucket_id: &str, bucket_type: &str) -> Result<(), AwError> {
        let url = format!("{}/api/0/buckets/{}", self.base_url, bucket_id);
        let bucket = Bucket {
            id: bucket_id.to_string(),
            bucket_type: bucket_type.to_string(),
            client: self.name.clone(),
            hostname: self.hostname.clone(),
            data: serde_json::Map::new(),
            created: None,
        };

        let resp = self.client.post(&url).json(&bucket).send()?;
        // 304 = already exists, which is fine
        if resp.status().as_u16() == 304 {
            return Ok(());
        }
        check(resp)?;
        Ok(())
    }

    /// Send a heartbeat event. The server merges events within `pulsetime` seconds.
    pub fn heartbeat(
        &self,
        bucket_id: &str,
        event: &Event,
        pulsetime: f64,
    ) -> Result<(), AwError> {
        let url = format!(
            "{}/api/0/buckets/{}/heartbeat?pulsetime={}",
            self.base_url, bucket_id, pulsetime
        );
        // aw-server 0.14 rejects negative durations and non-finite pulsetimes.
        if !pulsetime.is_finite() || pulsetime < 0.0 || !event.duration.is_finite() || event.duration < 0.0 {
            return Err(AwError::Status {
                status: 0,
                body: format!("not sent: duration {} / pulsetime {pulsetime}", event.duration),
            });
        }
        check(self.client.post(&url).json(event).send()?)?;
        Ok(())
    }

    /// Get buckets from the server.
    #[allow(dead_code)]
    pub fn get_buckets(&self) -> Result<HashMap<String, serde_json::Value>, AwError> {
        let url = format!("{}/api/0/buckets/", self.base_url);
        let resp = check(self.client.get(&url).send()?)?;
        Ok(resp.json()?)
    }

    /// Get recent events from a bucket.
    #[allow(dead_code)]
    pub fn get_events(
        &self,
        bucket_id: &str,
        limit: u64,
    ) -> Result<Vec<Event>, AwError> {
        let url = format!(
            "{}/api/0/buckets/{}/events?limit={}",
            self.base_url, bucket_id, limit
        );
        let resp = check(self.client.get(&url).send()?)?;
        Ok(resp.json()?)
    }

    /// Check if server is reachable.
    pub fn is_alive(&self) -> bool {
        let url = format!("{}/api/0/info", self.base_url);
        self.client.get(&url).send().is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_key_read_when_port_matches() {
        let cfg = "port = 5600\n[auth]\napi_key = \"abc123\"\n";
        assert_eq!(api_key_from_config(cfg, 5600, 5600).as_deref(), Some("abc123"));
        assert_eq!(api_key_from_config(cfg, 5666, 5666), None);
    }

    #[test]
    fn api_key_default_port_and_missing_or_empty() {
        assert_eq!(
            api_key_from_config("[auth]\napi_key = \"k\"\n", 5600, 5600).as_deref(),
            Some("k")
        );
        assert_eq!(api_key_from_config("[auth]\napi_key = \"  \"\n", 5600, 5600), None);
        assert_eq!(api_key_from_config("port = 5600\n", 5600, 5600), None);
        assert_eq!(api_key_from_config("not toml [[[", 5600, 5600), None);
    }

    #[test]
    fn ignores_http_proxy() {
        use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
        use std::net::TcpListener;
        use std::process::{Command, Stdio};
        use std::time::Instant;

        const CHILD_ENV: &str = "AW_CLIENT_NO_PROXY_TEST_CHILD";

        if std::env::var_os(CHILD_ENV).is_some() {
            let server = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = server.local_addr().unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            let handle = std::thread::spawn(move || {
                server.set_nonblocking(true).unwrap();
                let deadline = Instant::now() + Duration::from_secs(5);
                let stream = loop {
                    match server.accept() {
                        Ok((stream, _)) => break stream,
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {
                            if Instant::now() >= deadline {
                                return;
                            }
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => return,
                    }
                };
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) if line == "\r\n" => break,
                        Ok(_) => {}
                    }
                }
                let mut stream = reader.into_inner();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                );
                let _ = tx.send(());
            });

            let mut client = AwClient::new("test-watcher", true).unwrap();
            client.base_url = format!("http://{addr}");
            client
                .get_buckets()
                .expect("AwClient should reach the local server directly");
            rx.recv_timeout(Duration::from_secs(5))
                .expect("local server did not receive the request");
            let _ = handle.join();
            return;
        }

        let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
        proxy.set_nonblocking(true).unwrap();
        let proxy_url = format!("http://{}", proxy.local_addr().unwrap());

        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "aw_client::tests::ignores_http_proxy"])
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

        assert!(!proxy_hit, "AwClient connected to HTTP_PROXY");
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
