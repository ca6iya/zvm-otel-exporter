// Copyright 2026 z/VM OTel Exporter contributors
// SPDX-License-Identifier: Apache-2.0

//! Text config reloaded on `SIGHUP`.
//!
//! A failed parse leaves the previous settings and the in-flight queue alone.
//! Omitted keys keep their current values. The health listener is not part of
//! this file.

use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

use crate::error::{Error, Result};
use crate::histogram::Temporality;
use crate::monitor::DomainSet;
use crate::otlp::{check_endpoint, CaBundle, ExportTarget, Header, Protocol};

const CONFIG_CAP: usize = 64 * 1024;
const MAX_INTERVAL_MS: u64 = 86_400_000;
const MAX_TIMEOUT_MS: u64 = 3_600_000;

#[derive(Clone, Debug, PartialEq)]
pub struct AgentSettings {
    pub endpoint: Option<String>,
    pub batch_size: usize,
    pub flush_interval: Duration,
    pub temporality: Temporality,
    pub domains: DomainSet,
    pub headers: Vec<Header>,
    pub ca: Option<CaBundle>,
    pub timeout: Duration,
    pub protocol: Protocol,
    pub max_series: usize,
    pub metrics: bool,
}

impl AgentSettings {
    /// Owned copy of the transport fields. A reload can replace `self` while
    /// an export still uses the copy it took at the start of the POST.
    pub fn export_target(&self) -> Option<ExportTarget> {
        self.endpoint.clone().map(|endpoint| ExportTarget {
            endpoint,
            timeout: self.timeout,
            headers: self.headers.clone(),
            ca: self.ca.clone(),
            protocol: self.protocol,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Overlay {
    pub settings: AgentSettings,
    pub flush_interval_set: bool,
}

pub fn load_file(path: &Path, current: &AgentSettings) -> Result<Overlay> {
    let text = read_config(path)?;
    parse_overlay(current, &text)
}

pub fn parse_overlay(current: &AgentSettings, text: &str) -> Result<Overlay> {
    let mut settings = current.clone();
    let mut flush_interval_set = false;
    let mut replace_headers = false;
    let mut ca_set = false;
    for (line_no, raw) in text.lines().enumerate() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.starts_with("header.") && raw.contains('#') {
            // Cutting the value here would send a different credential.
            return Err(Error::new(format!(
                "config line {}: a header line cannot contain '#'; use env:NAME for such a value",
                line_no + 1
            )));
        }
        if line.is_empty() {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(Error::new(format!(
                "config line {}: expected key = value",
                line_no + 1
            )));
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "endpoint" => {
                check_endpoint(value)?;
                settings.endpoint = Some(value.to_string());
            }
            "batch_size" => {
                settings.batch_size = parse_batch_size(value, line_no)?;
            }
            "flush_interval_ms" => {
                settings.flush_interval = parse_interval(value, line_no)?;
                flush_interval_set = true;
            }
            "temporality" => {
                settings.temporality = Temporality::parse(value).ok_or_else(|| {
                    Error::new(format!(
                        "config line {}: temporality must be cumulative or delta",
                        line_no + 1
                    ))
                })?;
            }
            "domains" => {
                settings.domains = DomainSet::parse(value)
                    .map_err(|err| Error::new(format!("config line {}: {err}", line_no + 1)))?;
            }
            "timeout_ms" => {
                settings.timeout = parse_timeout(value, line_no)?;
            }
            "ca_file" => {
                settings.ca = parse_ca(value, line_no)?;
                ca_set = true;
            }
            "protocol" => {
                settings.protocol = Protocol::parse(value).ok_or_else(|| {
                    Error::new(format!(
                        "config line {}: protocol must be http or grpc",
                        line_no + 1
                    ))
                })?;
            }
            "max_series" => {
                settings.max_series = parse_max_series(value, line_no)?;
            }
            "metrics" => {
                settings.metrics = parse_bool(value, line_no)?;
            }
            "headers" => {
                if !value.is_empty() {
                    return Err(Error::new(format!(
                        "config line {}: headers clears the list; set header.Name lines",
                        line_no + 1
                    )));
                }
                settings.headers.clear();
                replace_headers = true;
            }
            key if key.starts_with("header.") => {
                let header = Header::parse(&key["header.".len()..], value)
                    .map_err(|err| Error::new(format!("config line {}: {err}", line_no + 1)))?;
                header
                    .validate_source()
                    .map_err(|err| Error::new(format!("config line {}: {err}", line_no + 1)))?;
                if !replace_headers {
                    settings.headers.clear();
                    replace_headers = true;
                }
                if let Some(slot) = settings
                    .headers
                    .iter_mut()
                    .find(|item| item.name.eq_ignore_ascii_case(&header.name))
                {
                    *slot = header;
                } else {
                    settings.headers.push(header);
                }
            }
            _ => {
                return Err(Error::new(format!(
                    "config line {}: unknown key",
                    line_no + 1
                )));
            }
        }
    }
    if !ca_set {
        // The path is unchanged, but the file may hold a renewed certificate.
        if let Some(ca) = &current.ca {
            settings.ca = Some(CaBundle::load(&ca.path)?);
        }
    }
    let https = |endpoint: &Option<String>| {
        endpoint
            .as_deref()
            .is_some_and(|url| url.starts_with("https://"))
    };
    if https(&current.endpoint)
        && !https(&settings.endpoint)
        && !settings.headers.is_empty()
        && !replace_headers
    {
        return Err(Error::new(
            "the endpoint changes from https:// to http://; list the header.Name lines \
             to send without TLS, or clear them with 'headers ='",
        ));
    }
    Ok(Overlay {
        settings,
        flush_interval_set,
    })
}

fn parse_max_series(value: &str, line_no: usize) -> Result<usize> {
    let parsed: u64 = value.parse().map_err(|_| {
        Error::new(format!(
            "config line {}: max_series must be a whole number",
            line_no + 1
        ))
    })?;
    if !(1..=100_000).contains(&parsed) {
        return Err(Error::new(format!(
            "config line {}: max_series must be from 1 to 100000",
            line_no + 1
        )));
    }
    Ok(parsed as usize)
}

fn parse_bool(value: &str, line_no: usize) -> Result<bool> {
    match value {
        "true" | "on" | "1" => Ok(true),
        "false" | "off" | "0" => Ok(false),
        _ => Err(Error::new(format!(
            "config line {}: metrics must be true or false",
            line_no + 1
        ))),
    }
}

fn parse_batch_size(value: &str, line_no: usize) -> Result<usize> {
    let parsed: u64 = value.parse().map_err(|_| {
        Error::new(format!(
            "config line {}: batch_size must be a whole number",
            line_no + 1
        ))
    })?;
    if !(1..=1024).contains(&parsed) {
        return Err(Error::new(format!(
            "config line {}: batch_size must be from 1 to 1024",
            line_no + 1
        )));
    }
    Ok(parsed as usize)
}

fn parse_timeout(value: &str, line_no: usize) -> Result<Duration> {
    let parsed: u64 = value.parse().map_err(|_| {
        Error::new(format!(
            "config line {}: timeout_ms must be a whole number",
            line_no + 1
        ))
    })?;
    if parsed == 0 || parsed > MAX_TIMEOUT_MS {
        return Err(Error::new(format!(
            "config line {}: timeout_ms must be from 1 to {MAX_TIMEOUT_MS}",
            line_no + 1
        )));
    }
    Ok(Duration::from_millis(parsed))
}

fn parse_ca(value: &str, line_no: usize) -> Result<Option<CaBundle>> {
    if value.is_empty() {
        return Ok(None);
    }
    if value.len() > 4096 || value.chars().any(|ch| ch.is_control()) {
        return Err(Error::new(format!(
            "config line {}: ca_file is invalid",
            line_no + 1
        )));
    }
    CaBundle::load(value)
        .map(Some)
        .map_err(|err| Error::new(format!("config line {}: {err}", line_no + 1)))
}

fn parse_interval(value: &str, line_no: usize) -> Result<Duration> {
    let parsed: u64 = value.parse().map_err(|_| {
        Error::new(format!(
            "config line {}: flush_interval_ms must be a whole number",
            line_no + 1
        ))
    })?;
    if parsed == 0 || parsed > MAX_INTERVAL_MS {
        return Err(Error::new(format!(
            "config line {}: flush_interval_ms must be from 1 to {MAX_INTERVAL_MS}",
            line_no + 1
        )));
    }
    Ok(Duration::from_millis(parsed))
}

fn read_config(path: &Path) -> Result<String> {
    let file =
        File::open(path).map_err(|_| Error::new(format!("cannot read {}", path.display())))?;
    let mut reader = Read::take(file, CONFIG_CAP as u64 + 1);
    let mut bytes = Vec::new();
    reader
        .read_to_end(&mut bytes)
        .map_err(|_| Error::new(format!("cannot read {}", path.display())))?;
    if bytes.len() > CONFIG_CAP {
        return Err(Error::new(format!(
            "{} exceeds {CONFIG_CAP} bytes",
            path.display()
        )));
    }
    String::from_utf8(bytes).map_err(|_| Error::new(format!("{} is not utf-8", path.display())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::histogram::Temporality;
    use crate::monitor::DomainSet;
    use crate::queue::{Batch, Ring};
    use std::time::Duration;

    fn base() -> AgentSettings {
        AgentSettings {
            endpoint: None,
            batch_size: 8,
            flush_interval: Duration::from_secs(10),
            temporality: Temporality::Cumulative,
            domains: DomainSet::all(),
            headers: Vec::new(),
            ca: None,
            timeout: Duration::from_secs(10),
            protocol: Protocol::Http,
            max_series: 4096,
            metrics: false,
        }
    }

    #[test]
    fn overlay_replaces_only_named_keys() {
        let text = "\
# reload sample
endpoint = http://127.0.0.1:4318/v1/metrics
batch_size = 2
flush_interval_ms = 1500
temporality = delta
domains = system,processor
";
        let overlay = parse_overlay(&base(), text).unwrap();
        assert!(overlay.flush_interval_set);
        assert_eq!(
            overlay.settings.endpoint.as_deref(),
            Some("http://127.0.0.1:4318/v1/metrics")
        );
        assert_eq!(overlay.settings.batch_size, 2);
        assert_eq!(overlay.settings.flush_interval, Duration::from_millis(1500));
        assert_eq!(overlay.settings.temporality, Temporality::Delta);
        assert!(overlay.settings.domains.system());
        assert!(overlay.settings.domains.processor());
        assert!(!overlay.settings.domains.guest());
    }

    #[test]
    fn a_bad_file_does_not_resize_the_queue() {
        let mut ring = Ring::new(4);
        assert_eq!(
            ring.push(Batch {
                body: "a".to_string(),
                samples: 1,
            }),
            0
        );
        assert_eq!(
            ring.push(Batch {
                body: "b".to_string(),
                samples: 1,
            }),
            0
        );
        assert_eq!(
            ring.push(Batch {
                body: "c".to_string(),
                samples: 1,
            }),
            0
        );
        let err = parse_overlay(&base(), "batch_size = 0\n").unwrap_err();
        assert!(err.to_string().contains("batch_size"));
        assert_eq!(ring.len(), 3);
        let overlay = parse_overlay(&base(), "batch_size = 1\n").unwrap();
        ring.set_capacity(overlay.settings.batch_size);
        assert_eq!(ring.len(), 3);
        assert_eq!(
            ring.push(Batch {
                body: "new".to_string(),
                samples: 9,
            }),
            9
        );
        assert_eq!(ring.len(), 3);
        assert_eq!(ring.front().unwrap().body, "a");
    }

    #[test]
    fn omitted_keys_keep_the_previous_endpoint() {
        let mut current = base();
        current.endpoint = Some("http://127.0.0.1:9/v1/metrics".to_string());
        let overlay = parse_overlay(&current, "temporality = delta\n").unwrap();
        assert!(!overlay.flush_interval_set);
        assert_eq!(
            overlay.settings.endpoint.as_deref(),
            Some("http://127.0.0.1:9/v1/metrics")
        );
        assert_eq!(overlay.settings.temporality, Temporality::Delta);
        assert_eq!(overlay.settings.batch_size, 8);
        assert!(overlay.settings.headers.is_empty());
        assert_eq!(overlay.settings.timeout, Duration::from_secs(10));
    }

    #[test]
    fn reload_replaces_headers_and_timeout_without_touching_the_queue() {
        let mut current = base();
        current.headers = vec![crate::otlp::Header::parse("X-Scope", "before").unwrap()];
        current.timeout = Duration::from_secs(10);
        let mut ring = Ring::new(4);
        ring.push(Batch {
            body: "queued".to_string(),
            samples: 3,
        });
        let before = ring.front().unwrap().body.clone();
        let overlay = parse_overlay(
            &current,
            "\
timeout_ms = 2500
headers =
header.Authorization = bearer-env:ZVM_AGENT_OTLP_TOKEN
header.X-Scope = after
",
        )
        .unwrap();
        assert_eq!(overlay.settings.timeout, Duration::from_millis(2500));
        assert_eq!(overlay.settings.headers.len(), 2);
        assert_eq!(overlay.settings.headers[0].name, "Authorization");
        assert_eq!(overlay.settings.headers[1].name, "X-Scope");
        assert_eq!(ring.len(), 1);
        assert_eq!(ring.front().unwrap().body, before);
        let kept = parse_overlay(&overlay.settings, "batch_size = 4\n").unwrap();
        assert_eq!(kept.settings.headers.len(), 2);
        assert_eq!(kept.settings.timeout, Duration::from_millis(2500));
        let cleared = parse_overlay(&overlay.settings, "headers =\n").unwrap();
        assert!(cleared.settings.headers.is_empty());
        assert_eq!(ring.len(), 1);
    }

    #[test]
    fn a_hash_in_a_header_value_is_an_error_not_a_shorter_value() {
        for text in ["header.X-Key = abc#def\n", "header.X-Key = abc # note\n"] {
            let err = parse_overlay(&base(), text).unwrap_err().to_string();
            assert!(err.contains("config line 1"), "{err}");
            assert!(err.contains("env:NAME"), "{err}");
            assert!(!err.contains("abc"), "{err}");
        }
        parse_overlay(&base(), "# header.X-Key = abc\n").unwrap();
        // The command line has no comments, so the whole value is kept.
        crate::otlp::Header::parse("X-Key", "abc#def").unwrap();
        assert_ne!(
            crate::otlp::Header::parse("X-Key", "abc#def").unwrap(),
            crate::otlp::Header::parse("X-Key", "abc").unwrap()
        );
    }

    #[test]
    fn headers_do_not_follow_an_endpoint_from_https_to_http() {
        let mut current = base();
        current.endpoint = Some("https://collector.example".to_string());
        current.headers = vec![crate::otlp::Header::parse("X-Scope", "kept").unwrap()];
        let move_to = |text: &str| parse_overlay(&current, text);
        let http = "endpoint = http://127.0.0.1:4318\n";
        assert!(move_to(http).unwrap_err().to_string().contains("https://"));
        assert!(move_to("endpoint = https://other.example\n").is_ok());
        assert!(move_to(&format!("{http}headers =\n")).is_ok());
        let listed = move_to(&format!("{http}header.X-Scope = plain\n")).unwrap();
        assert_eq!(listed.settings.headers.len(), 1);
    }

    #[test]
    fn unknown_key_error_does_not_echo_source_line() {
        let err = parse_overlay(&base(), "Bearer secret-token-value = 1\n").unwrap_err();
        assert!(!err.to_string().contains("secret-token-value"));
    }
}
