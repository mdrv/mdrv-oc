// ===========================================================================
// http.rs — the one place that speaks HTTP through ureq.
//
// A request here is fully described by its method, URL, headers, body and
// timeout, and the answer is handed back *as received*: a 401 or 429 is a
// response, not an error, because callers inspect the status and body (a
// quota spec decides what an error status means). Only transport failures —
// DNS, connect, TLS, timeout — come back as `Error::External`.
//
// `server.rs` keeps its own OpenCode-specific helper on top of the same
// agent configuration; this module serves callers that talk to arbitrary
// endpoints (the quota sources).
// ===========================================================================

use std::io::Read;

use crate::error::{Error, Result};

/// Cap on a response body — quota endpoints answer in kilobytes; anything
/// bigger is a wrong URL (an HTML login page, a download) and must not be
/// pulled into memory in full.
const BODY_LIMIT: u64 = 1 << 20;

#[derive(Debug, Clone)]
pub struct Request {
    /// `GET` or `POST`.
    pub method: String,
    pub url: String,
    /// Extra headers, sent in order.
    pub headers: Vec<(String, String)>,
    /// Request body; `None` sends no body.
    pub body: Option<String>,
    /// Whole-request timeout, connection through body.
    pub timeout: std::time::Duration,
}

#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    /// Parsed `Retry-After` header (seconds), when the server sent one.
    pub retry_after_secs: Option<u64>,
    pub body: String,
}

/// TLS for outbound HTTPS: rustls with the `ring` provider, passed per
/// agent. ureq's `rustls-no-provider` feature needs a provider (a process
/// default or this one); a per-agent config keeps the crate embeddable.
/// `ring`, not ureq's aws-lc-rs default: no cmake, smaller binaries — see
/// Cargo.toml.
#[allow(deprecated)] // rustls 0.23.49: ring lacks post-quantum key agreement; chosen
// deliberately for size and a cmake-free build (see Cargo.toml).
pub(crate) fn tls_config() -> ureq::tls::TlsConfig {
    ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::Rustls)
        .unversioned_rustls_crypto_provider(std::sync::Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .build()
}

/// Send `req`. Every response with a status line is returned as-is; see the
/// module notes for what counts as an error.
pub fn send(req: &Request) -> Result<Response> {
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(req.timeout))
        .tls_config(tls_config())
        // ureq turns 4xx/5xx into errors by default; here they are the
        // answer (401 = bad key, 429 = out of quota) and come back whole.
        .http_status_as_error(false)
        .build()
        .new_agent();
    let label = || format!("{} {}", req.method, redact_url(&req.url));
    let get = req.method.eq_ignore_ascii_case("GET");
    // GET and POST builders are different types in ureq (body / no body), so
    // the two verbs are spelled out rather than matched into one value.
    let mut response = if get {
        let mut builder = agent
            .get(&req.url)
            .header("User-Agent", user_agent().as_str());
        for (k, v) in &req.headers {
            builder = builder.header(k.as_str(), v.as_str());
        }
        builder.call()
    } else {
        let mut builder = agent
            .post(&req.url)
            .header("User-Agent", user_agent().as_str());
        for (k, v) in &req.headers {
            builder = builder.header(k.as_str(), v.as_str());
        }
        // Quota endpoints are read-only; POST is the only other verb a spec
        // may declare.
        builder.send(req.body.as_deref().unwrap_or(""))
    }
    .map_err(|e| Error::External {
        cmd: label(),
        detail: e.to_string(),
    })?;

    let status = response.status().as_u16();
    let retry_after_secs = response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse().ok());
    let mut body = String::new();
    response
        .body_mut()
        .with_config()
        .limit(BODY_LIMIT)
        .reader()
        .read_to_string(&mut body)
        .map_err(|e| Error::External {
            cmd: label(),
            detail: e.to_string(),
        })?;
    Ok(Response {
        status,
        retry_after_secs,
        body,
    })
}

/// `mdrv-oc/<version>` — lets a provider's access log tell us apart from
/// anonymous scripts.
fn user_agent() -> String {
    format!("mdrv-oc/{}", crate::VERSION)
}

/// URLs are not secret, but a query string can carry a token; only the
/// scheme, host and path are ever put into an error message.
fn redact_url(url: &str) -> &str {
    match url.split_once('?') {
        Some((before, _)) => before,
        None => url,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_url_drops_the_query() {
        assert_eq!(
            redact_url("https://x.test/a/b?token=secret"),
            "https://x.test/a/b"
        );
        assert_eq!(redact_url("https://x.test/a/b"), "https://x.test/a/b");
    }

    #[test]
    fn transport_failure_is_external_with_a_redacted_label() {
        // Port 9 (discard) on localhost: nothing listens there in CI.
        let err = send(&Request {
            method: "GET".into(),
            url: "http://127.0.0.1:9/usage?key=hidden".into(),
            headers: vec![],
            body: None,
            timeout: std::time::Duration::from_secs(2),
        })
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.starts_with("command failed: GET http://127.0.0.1:9/usage"),
            "{msg}"
        );
        assert!(!msg.contains("hidden"), "{msg}");
    }

    #[test]
    fn error_status_is_a_response_not_an_error() {
        let server = crate::testutil::MockServer::spawn("401", "{\"error\":\"nope\"}", &[]);
        let resp = send(&Request {
            method: "GET".into(),
            url: server.url("/v1/balance"),
            headers: vec![],
            body: None,
            timeout: std::time::Duration::from_secs(5),
        })
        .unwrap();
        assert_eq!(resp.status, 401);
        assert_eq!(resp.body, "{\"error\":\"nope\"}");
        assert_eq!(resp.retry_after_secs, None);
    }

    #[test]
    fn retry_after_is_parsed_and_request_headers_are_sent() {
        let server = crate::testutil::MockServer::spawn(
            "429",
            "{\"error\":\"slow down\"}",
            &[("Retry-After", "30")],
        );
        let resp = send(&Request {
            method: "GET".into(),
            url: server.url("/usage"),
            headers: vec![("X-Probe".into(), "yes".into())],
            body: None,
            timeout: std::time::Duration::from_secs(5),
        })
        .unwrap();
        assert_eq!(resp.status, 429);
        assert_eq!(resp.retry_after_secs, Some(30));
        assert!(
            server.requests()[0].contains("x-probe: yes"),
            "{:?}",
            server.requests()
        );
    }
}
