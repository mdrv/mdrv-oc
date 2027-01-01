// ===========================================================================
// quota/arbiter/probe.rs — proving a held provider is back.
//
// A hold ends when a clock says so; a probe ends when a request does.
// While a provider is marked down, the daemon sends it one minimal
// request per interval. A success clears the mark — the provider is
// back; a failure keeps it. Probe failures never feed the breaker:
// they are expected, that is the whole point of probing.
// ===========================================================================

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::default_model;
use crate::config::{Config, ProbeKind};
use crate::quota::credential;
use crate::quota::source::{self, Source};
use crate::quota::spec::Spec;

/// The last probe of a provider — what `arbiter status` shows and what
/// paces the next request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeRecord {
    pub last_at_ms: i64,
    pub ok: bool,
    /// What happened, key-free: `ok`, `429`, `timeout`, …
    pub detail: String,
}

/// One probe's result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub ok: bool,
    pub detail: String,
}

impl Outcome {
    pub fn fail(why: impl Into<String>) -> Outcome {
        Outcome {
            ok: false,
            detail: why.into(),
        }
    }
}

/// Where and what to probe, resolved once and sent many times.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// Base endpoint, no trailing slash (`https://ai.zaleris.com/v1`).
    pub endpoint: String,
    pub kind: ProbeKind,
    pub model: String,
}

/// Endpoints known to speak OpenAI-compatible chat even when the OpenCode
/// config names no `baseURL` — `zai-coding-plan` keeps its key in the
/// credential store and its settings carry none.
const KNOWN_ENDPOINTS: &[(&str, &str)] = &[("zai-coding-plan", "https://api.z.ai/api/paas/v4")];

/// Whole-request timeout: a provider that needs longer than this to
/// answer one token is not back.
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// Resolve the probe for one provider. The error names the missing piece;
/// a key is never part of it.
pub fn plan(cfg: &Config, id: &str) -> Result<Plan, String> {
    let prov = cfg
        .arbiter
        .providers
        .get(id)
        .ok_or_else(|| format!("no [arbiter.providers.{id}] entry"))?;
    let over = prov.probe.as_ref();
    let kind = over.map_or(ProbeKind::Chat, |p| p.kind);
    let model = over
        .and_then(|p| p.model.clone())
        .or_else(|| default_model(prov).map(str::to_owned))
        .ok_or_else(|| {
            format!("no model to probe with — set [arbiter.providers.{id}.probe] model")
        })?;
    let endpoint = if let Some(url) = over.and_then(|p| p.url.clone()) {
        url
    } else if let Some(base) = opencode_base_url(id) {
        base
    } else if let Some((_, known)) = KNOWN_ENDPOINTS.iter().find(|(k, _)| *k == id) {
        (*known).to_owned()
    } else {
        return Err(format!(
            "no endpoint known for {id} — set [arbiter.providers.{id}.probe] url"
        ));
    };
    Ok(Plan {
        endpoint: endpoint.trim_end_matches('/').to_owned(),
        kind,
        model,
    })
}

/// The provider's `baseURL` in `opencode.json{,c}` — where OpenCode itself
/// sends inference, so the probe sees exactly what a session sees,
/// proxy included. Follows `canonical` like key lookup does.
fn opencode_base_url(id: &str) -> Option<String> {
    let config = credential::load_opencode_config()?;
    let mut current = id.to_owned();
    for _ in 0..5 {
        let provider = config
            .pointer(&format!("/providers/{current}"))
            .or_else(|| config.pointer(&format!("/provider/{current}")));
        if let Some(base) = provider
            .and_then(|p| {
                p.pointer("/settings/baseURL")
                    .or_else(|| p.pointer("/options/baseURL"))
            })
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|b| !b.is_empty())
        {
            return Some(base.to_owned());
        }
        match provider
            .and_then(|p| p.get("canonical"))
            .and_then(Value::as_str)
        {
            Some(next) if next != current => current = next.to_owned(),
            _ => break,
        }
    }
    None
}

/// The provider's spec, as `quota check` would use it — for the key.
fn spec_for(cfg: &Config, id: &str) -> Option<Spec> {
    let path = crate::config::config_path().ok()?;
    let sources = source::load(cfg, &path).ok()?;
    match sources.into_iter().find(|s| match s {
        Source::Spec(spec) => spec.id == id,
        Source::Command(c) => c.id == id,
    })? {
        Source::Spec(spec) => Some(*spec),
        Source::Command(_) => None,
    }
}

/// One probe of `id`: endpoint from [`plan`], key as the quota sources
/// resolve theirs. The outcome carries no key, and the caller decides
/// what it means — probing never feeds the breaker.
pub fn probe(cfg: &Config, id: &str, use_server: bool) -> Outcome {
    let plan = match plan(cfg, id) {
        Ok(plan) => plan,
        Err(why) => return Outcome::fail(why),
    };
    let Some(spec) = spec_for(cfg, id) else {
        return Outcome::fail("no quota source — no key to probe with");
    };
    match credential::resolve(&spec, use_server) {
        Ok(found) => run(&plan, found.key.expose()),
        Err(e) => Outcome::fail(format!("no key: {e}")),
    }
}

/// Send the plan once with `key`. The only success is a real answer: a
/// 200 whose body carries a choice (chat) or parses as JSON (models).
/// Everything else — any other status, a body that lies, a timeout —
/// means the provider is not back.
pub fn run(plan: &Plan, key: &str) -> Outcome {
    match plan.kind {
        ProbeKind::Chat => run_chat(plan, key),
        ProbeKind::Models => run_models(plan, key),
    }
}

fn run_chat(plan: &Plan, key: &str) -> Outcome {
    let body = serde_json::json!({
        "model": plan.model,
        "max_tokens": 1,
        "stream": false,
        "messages": [{ "role": "user", "content": "ping" }],
    })
    .to_string();
    let request = crate::http::Request {
        method: "POST".into(),
        url: format!("{}/chat/completions", plan.endpoint),
        headers: vec![
            ("Authorization".into(), format!("Bearer {key}")),
            ("Content-Type".into(), "application/json".into()),
        ],
        body: Some(body),
        timeout: PROBE_TIMEOUT,
    };
    let response = match crate::http::send(&request) {
        Ok(response) => response,
        Err(e) => return Outcome::fail(e.to_string()),
    };
    if response.status != 200 {
        return Outcome::fail(response.status.to_string());
    }
    match serde_json::from_str::<Value>(&response.body) {
        Ok(value)
            if value
                .get("choices")
                .and_then(|c| c.as_array())
                .is_some_and(|c| !c.is_empty()) =>
        {
            Outcome {
                ok: true,
                detail: "ok".into(),
            }
        }
        Ok(_) => Outcome::fail("no choices in reply"),
        Err(_) => Outcome::fail("reply was not JSON"),
    }
}

fn run_models(plan: &Plan, key: &str) -> Outcome {
    let request = crate::http::Request {
        method: "GET".into(),
        url: format!("{}/models", plan.endpoint),
        headers: vec![("Authorization".into(), format!("Bearer {key}"))],
        body: None,
        timeout: PROBE_TIMEOUT,
    };
    let response = match crate::http::send(&request) {
        Ok(response) => response,
        Err(e) => return Outcome::fail(e.to_string()),
    };
    if response.status != 200 {
        return Outcome::fail(response.status.to_string());
    }
    match serde_json::from_str::<Value>(&response.body) {
        Ok(_) => Outcome {
            ok: true,
            detail: "ok".into(),
        },
        Err(_) => Outcome::fail("reply was not JSON"),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::path::Path;

    /// One-shot HTTP endpoint answering `status` + `body` on 127.0.0.1.
    fn serve(status: u16, body: &str) -> String {
        let body = body.to_owned();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 8192];
            let mut seen = 0;
            while seen < buf.len() {
                let n = match stream.read(&mut buf[seen..]) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                seen += n;
                if buf[..seen].windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let response = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        });
        format!("http://{addr}")
    }

    fn probe_cfg(extra: &str) -> Config {
        Config::parse(
            &format!("[arbiter]\n[arbiter.providers.p]\nmodels = [ {{ id = \"m1\" }} ]\n{extra}"),
            Path::new("/nowhere/mdrv-oc/config.toml"),
        )
        .unwrap()
    }

    #[test]
    fn a_200_with_choices_proves_the_provider() {
        let endpoint = serve(200, r#"{"choices":[{"message":{"content":"O"}}]}"#);
        let plan = Plan {
            endpoint,
            kind: ProbeKind::Chat,
            model: "m".into(),
        };
        let outcome = run(&plan, "test-key");
        assert!(outcome.ok, "{}", outcome.detail);
        assert_eq!(outcome.detail, "ok");
    }

    #[test]
    fn a_429_is_not_recovery() {
        let endpoint = serve(429, r#"{"error":{"message":"upstream limit"}}"#);
        let plan = Plan {
            endpoint,
            kind: ProbeKind::Chat,
            model: "m".into(),
        };
        let outcome = run(&plan, "test-key");
        assert!(!outcome.ok);
        assert_eq!(outcome.detail, "429");
    }

    #[test]
    fn a_200_that_lies_is_not_recovery() {
        let endpoint = serve(200, r#"{"error":{"message":"upstream"}}"#);
        let plan = Plan {
            endpoint,
            kind: ProbeKind::Chat,
            model: "m".into(),
        };
        let outcome = run(&plan, "test-key");
        assert!(!outcome.ok);
        assert_eq!(outcome.detail, "no choices in reply");
    }

    #[test]
    fn models_listing_proves_reachability() {
        let endpoint = serve(200, r#"{"data":[{"id":"m"}]}"#);
        let plan = Plan {
            endpoint,
            kind: ProbeKind::Models,
            model: "m".into(),
        };
        let outcome = run(&plan, "test-key");
        assert!(outcome.ok, "{}", outcome.detail);
    }

    #[test]
    fn the_probe_rule_overrides_the_defaults() {
        let cfg = probe_cfg(
            "[arbiter.providers.p.probe]\nurl = \"http://127.0.0.1:9/x/\"\nkind = \"models\"\nmodel = \"probe-model\"\n",
        );
        let plan = plan(&cfg, "p").unwrap();
        assert_eq!(plan.endpoint, "http://127.0.0.1:9/x");
        assert_eq!(plan.kind, ProbeKind::Models);
        assert_eq!(plan.model, "probe-model");
    }

    #[test]
    fn the_defaults_come_from_the_allowlist() {
        let cfg = probe_cfg("[arbiter.providers.p.probe]\nurl = \"http://127.0.0.1:9\"\n");
        let plan = plan(&cfg, "p").unwrap();
        assert_eq!(plan.kind, ProbeKind::Chat);
        assert_eq!(plan.model, "m1");
    }

    #[test]
    fn a_provider_without_an_endpoint_names_the_knob() {
        let cfg = probe_cfg("");
        let err = plan(&cfg, "p").unwrap_err();
        assert!(err.contains("probe] url"), "{err}");
    }

    #[test]
    fn a_provider_without_a_model_cannot_be_probed() {
        let cfg = Config::parse(
            "[arbiter]\n[arbiter.providers.p]\n",
            Path::new("/nowhere/mdrv-oc/config.toml"),
        )
        .unwrap();
        let err = plan(&cfg, "p").unwrap_err();
        assert!(err.contains("no model to probe with"), "{err}");
    }
}
