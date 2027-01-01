// ===========================================================================
// quota/spec.rs — a declarative quota source.
//
// A spec is a TOML file that tells mdrv-oc everything about one provider's
// quota endpoint: where to call, how to authenticate, where the key comes
// from, and how to read the numbers out of the response. Adding a provider
// whose quota is a JSON document is adding a file — no Rust.
//
// Three kinds of fields read a response:
//   paths       `used_pct = "window_5h_used_pct"`
//   base+where  narrow a window to one array element (see `path.rs`)
//   expressions `used_pct = { expr = "100 * (1 - total / (plan + exchanged))" }`
//
// The built-ins live in `builtins/*.toml` and are compiled in; users drop
// extra specs into `~/.config/mdrv-oc/quota.d/` (a file there replaces the
// built-in with the same id).
//
// A window whose paths do not resolve is skipped, not fatal: a plan change
// on the provider's side degrades to a warning ("no data"), never a crash.
// ===========================================================================

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::Deserialize;
use serde_json::Value;

use super::path::{self, Base, EvalError, Expr};
use super::snapshot::WindowStat;
use crate::error::{Error, Result};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    /// Unique id; equals an OpenCode provider id or its canonical id.
    pub id: String,
    /// Short label for the `line`/`detail` templates.
    pub label: String,
    /// Other provider ids that map to this source.
    #[serde(default)]
    pub aliases: Vec<String>,
    /// Minimum seconds between two fetches; `[quota]`/`[quota.providers.<id>]`
    /// in the config override it.
    #[serde(default)]
    pub interval_secs: Option<u64>,
    pub request: Request,
    #[serde(default)]
    pub auth: Option<Auth>,
    /// Where the key may come from, tried in order.
    #[serde(default)]
    pub credentials: Vec<Credential>,
    /// When set, the response is only accepted if the value at `path`
    /// equals `equals` (Z.AI answers 200 with `code != 200` on errors).
    #[serde(default)]
    pub success: Option<Condition>,
    /// Path to a human-readable error message inside a failure response.
    #[serde(default)]
    pub error_message: Option<String>,
    #[serde(default)]
    pub plan: Option<Field>,
    #[serde(default)]
    pub windows: Vec<Window>,
    /// Rules that mark the quota as gone regardless of percentages.
    #[serde(default)]
    pub exhausted: Vec<Exhausted>,
    /// The file this spec was loaded from; `None` for a built-in. Set by
    /// [`load_builtins`]/[`super::source::load`], never parsed.
    #[serde(skip)]
    pub defined_in: Option<std::path::PathBuf>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub url: String,
    /// `GET` (default) or `POST`.
    #[serde(default = "default_method")]
    pub method: String,
    /// Static headers sent with every request.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
}

fn default_method() -> String {
    "GET".into()
}

fn default_timeout() -> u64 {
    20
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Auth {
    /// Header name, usually `Authorization`.
    pub header: String,
    /// Header value; `{key}` is replaced with the credential.
    #[serde(default = "default_auth_format")]
    pub format: String,
}

fn default_auth_format() -> String {
    "Bearer {key}".into()
}

/// Exactly one source: `opencode = "<provider id>"`, `env = "NAME"` or
/// `command = ["pass", "show", "ai/zai"]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Credential {
    Opencode(String),
    Env(String),
    Command(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Condition {
    pub path: String,
    pub equals: Value,
}

/// A value copied out of the response as text: `"data.level"` or
/// `{ path = "data.level" }`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Window {
    pub name: String,
    /// Fields below are read relative to this element.
    #[serde(default)]
    pub base: Option<Base>,
    pub used_pct: UsedPct,
    #[serde(default)]
    pub used: Option<String>,
    #[serde(default)]
    pub limit: Option<String>,
    /// A "remaining" amount; when `used` is omitted it is derived as
    /// `limit - remaining` (and when `limit` is omitted, `used + remaining`).
    /// A window that reports only a percentage and a `limit` derives both
    /// `used` and this from the share.
    #[serde(default)]
    pub remaining: Option<String>,
    #[serde(default)]
    pub unit: Option<String>,
    /// Display factor applied to `used`, `limit` and `remaining`
    /// (0.000001 turns micro-coins into coins).
    #[serde(default)]
    pub scale: Option<f64>,
    #[serde(default)]
    pub resets_at: Option<Resets>,
    /// The window `{pct}` and the guard act on.
    #[serde(default)]
    pub primary: bool,
    /// Also show this window in the one-line badge's `{shares}` — for a
    /// provider whose primary alone says too little (OpenKodo's 7d).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<bool>,
}

/// When the window resets: `"nextResetTime"` (epoch milliseconds) or
/// `{ path = "resets_at", unit = "iso8601" }`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resets {
    pub path: String,
    pub unit: Unit,
}

fn default_unit() -> Unit {
    Unit::Ms
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Unit {
    /// Epoch milliseconds.
    Ms,
    /// Epoch seconds.
    S,
    /// RFC 3339 text (`2026-12-31T00:00:00+00:00`).
    Iso8601,
}

impl Unit {
    fn as_str(self) -> &'static str {
        match self {
            Unit::Ms => "millisecond",
            Unit::S => "second",
            Unit::Iso8601 => "RFC 3339",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum UsedPct {
    Path(String),
    Expr(ExprDef),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExprDef {
    pub expr: String,
    pub vars: BTreeMap<String, Var>,
    compiled: Option<Expr>,
}

impl ExprDef {
    fn compile(&mut self, spec: &str) -> Result<()> {
        let compiled = Expr::parse(&self.expr)
            .map_err(|e| invalid(spec, &format!("used_pct expr {:?}: {e}", self.expr)))?;
        self.compiled = Some(compiled);
        Ok(())
    }

    fn compiled(&self) -> &Expr {
        self.compiled
            .as_ref()
            .expect("expressions are compiled when the spec is parsed")
    }
}

/// An expression variable: a path relative to the window's base, or a
/// constant number.
#[derive(Debug, Clone, PartialEq)]
pub enum Var {
    Path(String),
    Const(f64),
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Exhausted {
    /// Matches when the response has one of these HTTP statuses.
    #[serde(default, deserialize_with = "de_statuses")]
    pub http_status: Vec<u16>,
    /// Matches when the value at `path` equals `equals`.
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub equals: Option<Value>,
}

/// `http_status = 402` or `http_status = [402, 429]`.
fn de_statuses<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Vec<u16>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(u16),
        Many(Vec<u16>),
    }
    Ok(match OneOrMany::deserialize(d)? {
        OneOrMany::One(n) => vec![n],
        OneOrMany::Many(v) => v,
    })
}

// ---------------------------------------------------------------------------
// Hand-written deserializers for the "one of a few shapes" fields. Untagged
// enums would accept the same input but report every typo as "did not match
// any variant"; these name the offending key.
// ---------------------------------------------------------------------------

impl<'de> Deserialize<'de> for UsedPct {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = UsedPct;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a path such as \"percentage\", or a table { expr = \"...\" }")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> std::result::Result<UsedPct, E> {
                Ok(UsedPct::Path(v.to_owned()))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<UsedPct, A::Error> {
                let mut expr: Option<String> = None;
                let mut vars = BTreeMap::new();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "expr" => expr = Some(map.next_value()?),
                        "vars" => vars = map.next_value()?,
                        other => {
                            return Err(serde::de::Error::unknown_field(other, &["expr", "vars"]));
                        }
                    }
                }
                match expr {
                    Some(expr) => Ok(UsedPct::Expr(ExprDef {
                        expr,
                        vars,
                        compiled: None,
                    })),
                    None => Err(serde::de::Error::missing_field("expr")),
                }
            }
        }
        d.deserialize_any(V)
    }
}

impl<'de> Deserialize<'de> for Field {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = Field;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a path such as \"data.level\", or { path = \"data.level\" }")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> std::result::Result<Field, E> {
                Ok(Field { path: v.to_owned() })
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> std::result::Result<Field, A::Error> {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct T {
                    path: String,
                }
                let t = T::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                Ok(Field { path: t.path })
            }
        }
        d.deserialize_any(V)
    }
}

impl<'de> Deserialize<'de> for Resets {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = Resets;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(
                    "a path such as \"nextResetTime\" (epoch milliseconds), \
                     or { path = \"resets_at\", unit = \"iso8601\" }",
                )
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> std::result::Result<Resets, E> {
                Ok(Resets {
                    path: v.to_owned(),
                    unit: Unit::Ms,
                })
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> std::result::Result<Resets, A::Error> {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct T {
                    path: String,
                    #[serde(default = "default_unit")]
                    unit: Unit,
                }
                let t = T::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                Ok(Resets {
                    path: t.path,
                    unit: t.unit,
                })
            }
        }
        d.deserialize_any(V)
    }
}

impl<'de> Deserialize<'de> for Var {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = Var;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a path or a constant number")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> std::result::Result<Var, E> {
                Ok(Var::Path(v.to_owned()))
            }
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> std::result::Result<Var, E> {
                Ok(Var::Const(v as f64))
            }
            fn visit_i64<E: serde::de::Error>(self, v: i64) -> std::result::Result<Var, E> {
                Ok(Var::Const(v as f64))
            }
            fn visit_f64<E: serde::de::Error>(self, v: f64) -> std::result::Result<Var, E> {
                Ok(Var::Const(v))
            }
        }
        d.deserialize_any(V)
    }
}

impl<'de> Deserialize<'de> for Credential {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = Credential;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(
                    "a table with exactly one of `opencode = \"<provider id>\"`, \
                     `env = \"NAME\"` or `command = [\"prog\", \"arg\"]`",
                )
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Credential, A::Error> {
                let mut found: Vec<Credential> = Vec::new();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "opencode" => found.push(Credential::Opencode(map.next_value()?)),
                        "env" => found.push(Credential::Env(map.next_value()?)),
                        "command" => found.push(Credential::Command(map.next_value()?)),
                        other => {
                            return Err(serde::de::Error::unknown_field(
                                other,
                                &["opencode", "env", "command"],
                            ));
                        }
                    }
                }
                match found.len() {
                    1 => Ok(found.pop().expect("one entry")),
                    0 => Err(serde::de::Error::custom(
                        "a credential needs one of `opencode`, `env` or `command`",
                    )),
                    _ => Err(serde::de::Error::custom(
                        "a credential takes only one of `opencode`, `env` or `command`",
                    )),
                }
            }
        }
        d.deserialize_any(V)
    }
}

// ---------------------------------------------------------------------------
// Parsing and validation
// ---------------------------------------------------------------------------

impl Spec {
    /// Parse and validate a spec. `name` (a file stem or provider id) only
    /// prefixes error messages.
    pub fn parse(text: &str, name: &str) -> Result<Spec> {
        let mut spec: Spec =
            toml_edit::de::from_str(text).map_err(|e| invalid(name, &e.to_string()))?;
        spec.request.method = spec.request.method.to_ascii_uppercase();
        spec.validate(name)?;
        for window in &mut spec.windows {
            if let UsedPct::Expr(expr) = &mut window.used_pct {
                expr.compile(name)?;
            }
        }
        Ok(spec)
    }

    fn validate(&self, name: &str) -> Result<()> {
        let id = &self.id;
        if id.is_empty() {
            return Err(invalid(name, "id must not be empty"));
        }
        if self.label.is_empty() {
            return Err(invalid(name, "label must not be empty"));
        }
        if self.aliases.contains(id) {
            return Err(invalid(
                name,
                &format!("aliases must not repeat the id {id:?}"),
            ));
        }
        let url = &self.request.url;
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            return Err(invalid(
                name,
                &format!("request.url must be an http(s) URL, got {url:?}"),
            ));
        }
        if !matches!(self.request.method.as_str(), "GET" | "POST") {
            return Err(invalid(
                name,
                &format!(
                    "request.method must be GET or POST, got {:?}",
                    self.request.method
                ),
            ));
        }
        if !(1..=300).contains(&self.request.timeout_secs) {
            return Err(invalid(
                name,
                "request.timeout_secs must be between 1 and 300",
            ));
        }
        if let Some(auth) = &self.auth
            && (auth.header.is_empty() || !auth.format.contains("{key}"))
        {
            return Err(invalid(
                name,
                "auth needs a header name and a format containing {key}",
            ));
        }
        for credential in &self.credentials {
            let bad = |what: &str| invalid(name, &format!("credentials: {what}"));
            match credential {
                Credential::Opencode(id) if id.is_empty() => {
                    return Err(bad("`opencode` needs a provider id"));
                }
                Credential::Env(var) if var.is_empty() => {
                    return Err(bad("`env` needs a variable name"));
                }
                Credential::Command(argv) if argv.is_empty() => {
                    return Err(bad("`command` needs a program"));
                }
                _ => {}
            }
        }
        if self.success.as_ref().is_some_and(|c| c.path.is_empty()) {
            return Err(invalid(name, "success.path must not be empty"));
        }
        if self.windows.is_empty() {
            return Err(invalid(name, "at least one [[windows]] entry is needed"));
        }
        for window in &self.windows {
            if window.name.is_empty() {
                return Err(invalid(name, "windows.name must not be empty"));
            }
            if matches!(&window.used_pct, UsedPct::Path(p) if p.is_empty()) {
                return Err(invalid(
                    name,
                    &format!("window {}: used_pct path must not be empty", window.name),
                ));
            }
            if window.remaining.as_deref() == Some("") {
                return Err(invalid(
                    name,
                    &format!("window {}: remaining path must not be empty", window.name),
                ));
            }
            if window.remaining.is_some() && window.limit.is_none() && window.used.is_none() {
                return Err(invalid(
                    name,
                    &format!(
                        "window {}: remaining needs limit (used = limit - remaining) or used",
                        window.name
                    ),
                ));
            }
        }
        for rule in &self.exhausted {
            let by_path = rule.path.is_some() && rule.equals.is_some();
            if rule.http_status.is_empty() && !by_path {
                return Err(invalid(
                    name,
                    "an [[exhausted]] rule needs http_status, or path and equals",
                ));
            }
            if (rule.path.is_some()) != rule.equals.is_some() {
                return Err(invalid(
                    name,
                    "an [[exhausted]] rule needs both path and equals",
                ));
            }
        }
        Ok(())
    }

    /// Every provider id this spec answers for.
    pub fn provider_ids(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.id.as_str()).chain(self.aliases.iter().map(String::as_str))
    }

    // -- reading a response ------------------------------------------------

    /// Interpret one response. `Err` carries the message to show and whether
    /// the failure means the quota is gone (an `[[exhausted]]` rule matched).
    pub fn interpret(&self, http_status: u16, body: &str) -> std::result::Result<Parsed, Failed> {
        let mut failed = Failed {
            message: String::new(),
            exhausted: self
                .exhausted
                .iter()
                .any(|r| r.http_status.contains(&http_status)),
        };
        let ok = (200..300).contains(&http_status);
        let json: Value = match serde_json::from_str(body) {
            Ok(json) => json,
            Err(e) => {
                failed.message = if ok {
                    format!("not JSON ({e}): {}", snippet(body))
                } else {
                    format!("HTTP {http_status}: {}", snippet(body))
                };
                return Err(failed);
            }
        };
        // Rules on the body count for every status: a provider says "out
        // of coins" with a 402, a 429 or inside a 200 envelope.
        for rule in self.exhausted.iter().filter(|r| r.path.is_some()) {
            let path = rule.path.as_deref().unwrap_or_default();
            if path::get(&json, path).is_some_and(|v| {
                path::values_equal(v, rule.equals.as_ref().unwrap_or(&Value::Null))
            }) {
                failed.exhausted = true;
            }
        }
        if !ok {
            failed.message = format!(
                "HTTP {http_status}: {}",
                self.message_in(&json).unwrap_or_else(|| snippet(body))
            );
            return Err(failed);
        }
        if let Some(cond) = &self.success {
            let holds =
                path::get(&json, &cond.path).is_some_and(|v| path::values_equal(v, &cond.equals));
            if !holds {
                failed.message = self
                    .message_in(&json)
                    .unwrap_or_else(|| format!("request failed ({})", cond.path));
                return Err(failed);
            }
        }
        let mut parsed = Parsed {
            plan: self
                .plan
                .as_ref()
                .and_then(|f| path::get(&json, &f.path))
                .and_then(text_of),
            exhausted: failed.exhausted,
            ..Parsed::default()
        };
        // Two windows may share a name: they are alternatives (Z.AI reports
        // TOKENS_LIMIT on lite plans, CREDIT_LIMIT on the others). The first
        // that resolves wins and clears the others' complaints. A window the
        // response does not mention at all is simply not reported by that
        // plan — not a complaint.
        let mut warnings: Vec<String> = Vec::new();
        for window in &self.windows {
            if parsed.windows.iter().any(|w| w.name == window.name) {
                continue;
            }
            let prefix = format!("window {}: ", window.name);
            match self.read_window(window, &json) {
                Ok(Some(stat)) => {
                    warnings.retain(|w| !w.starts_with(&prefix));
                    parsed.windows.push(stat);
                }
                Ok(None) => {}
                Err(reason) => warnings.push(format!("{prefix}{reason}")),
            }
        }
        parsed.warnings = warnings;
        // `primary` belongs to the window name: whichever limit type the
        // plan reports, the 5-hour window drives the badge and the guard.
        let primary: BTreeSet<&str> = self
            .windows
            .iter()
            .filter(|w| w.primary)
            .map(|w| w.name.as_str())
            .collect();
        for stat in &mut parsed.windows {
            stat.primary = primary.contains(stat.name.as_str());
        }
        if parsed.windows.is_empty() {
            parsed.warnings.clear();
            failed.message = format!(
                "no data: {}",
                self.message_in(&json).unwrap_or_else(|| {
                    format!("the response matched no window ({})", snippet(body))
                })
            );
            return Err(failed);
        }
        Ok(parsed)
    }

    /// The text at `error_message`, when there is one.
    fn message_in(&self, json: &Value) -> Option<String> {
        self.error_message
            .as_deref()
            .and_then(|p| path::get(json, p))
            .and_then(text_of)
    }

    fn read_window(
        &self,
        window: &Window,
        root: &Value,
    ) -> std::result::Result<Option<WindowStat>, String> {
        let base = match &window.base {
            Some(base) => match path::select(root, base) {
                Some(base) => base,
                None => return Ok(None),
            },
            None => root,
        };
        let number_at = |what: &str, p: &str| {
            path::get(base, p)
                .and_then(path::number)
                .ok_or_else(|| format!("{what} `{p}` is not a number"))
        };
        let raw = |p: &Option<String>| {
            p.as_deref()
                .and_then(|p| path::get(base, p))
                .and_then(path::number)
        };
        let mut raw_used = raw(&window.used);
        let mut raw_limit = raw(&window.limit);
        let mut raw_remaining = raw(&window.remaining);
        // `remaining` derives the missing side of the pair: the common
        // "included / remaining" shape becomes used = limit - remaining.
        match (raw_used, raw_limit, raw_remaining) {
            (None, Some(limit), Some(remaining)) => raw_used = Some((limit - remaining).max(0.0)),
            (Some(used), None, Some(remaining)) => raw_limit = Some(used + remaining),
            _ => {}
        }
        let used_pct = match &window.used_pct {
            UsedPct::Path(p) => number_at("used_pct", p)?,
            UsedPct::Expr(expr) => {
                let mut vars = BTreeMap::new();
                for (name, var) in &expr.vars {
                    let n = match var {
                        Var::Path(p) => number_at(&format!("var {name}"), p)?,
                        Var::Const(c) => *c,
                    };
                    vars.insert(name.clone(), n);
                }
                // `used` and `limit` name the window's own fields (or the
                // derived used).
                for (name, n) in [("used", raw_used), ("limit", raw_limit)] {
                    if let Some(n) = n {
                        vars.entry(name.to_owned()).or_insert(n);
                    }
                }
                expr.compiled().eval(&vars).map_err(|e| match e {
                    EvalError::UnknownVariable(name) => format!("var {name} is not defined"),
                    EvalError::DivideByZero => e.to_string(),
                })?
            }
        };
        // A percentage plus a limit is enough: "94.4% of 37.5" says
        // used = 35.4 and, from it, remaining = 2.1.
        if raw_used.is_none()
            && let Some(limit) = raw_limit
        {
            raw_used = Some(limit * used_pct / 100.0);
        }
        if raw_remaining.is_none()
            && let (Some(limit), Some(used)) = (raw_limit, raw_used)
        {
            raw_remaining = Some((limit - used).max(0.0));
        }
        let scale = window.scale.unwrap_or(1.0);
        let amount = |n: Option<f64>| n.map(|n| n * scale);
        let resets_at_ms = match &window.resets_at {
            Some(resets) => self.reset_ms(base, resets)?,
            None => None,
        };
        Ok(Some(WindowStat {
            name: window.name.clone(),
            used_pct,
            used: amount(raw_used),
            limit: amount(raw_limit),
            remaining: amount(raw_remaining),
            unit: window.unit.clone(),
            resets_at_ms,
            primary: window.primary,
            display: window.display.unwrap_or(false),
            level: super::snapshot::Level::Unknown,
        }))
    }

    fn reset_ms(&self, base: &Value, resets: &Resets) -> std::result::Result<Option<i64>, String> {
        // A missing reset is fine — some windows simply do not have one.
        let Some(value) = path::get(base, &resets.path) else {
            return Ok(None);
        };
        let ms = match resets.unit {
            Unit::Ms => path::number(value).map(|n| n as i64),
            Unit::S => path::number(value).map(|n| (n * 1000.0) as i64),
            Unit::Iso8601 => value
                .as_str()
                .and_then(|s| s.parse::<jiff::Timestamp>().ok())
                .map(|t| t.as_millisecond()),
        };
        ms.map(Some).ok_or_else(|| {
            format!(
                "resets_at `{}` is not an {} value",
                resets.path,
                resets.unit.as_str()
            )
        })
    }
}

/// A successful read of one response.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Parsed {
    pub plan: Option<String>,
    pub windows: Vec<WindowStat>,
    pub exhausted: bool,
    /// Windows that were skipped, with the reason.
    pub warnings: Vec<String>,
}

/// A failed read: what to show, and whether the quota is known to be gone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failed {
    pub message: String,
    pub exhausted: bool,
}

fn text_of(value: &Value) -> Option<String> {
    if let Some(s) = value.as_str() {
        return Some(s.to_owned());
    }
    value.as_f64().map(|n| format!("{n}"))
}

// ---------------------------------------------------------------------------
// Audit (`mdrv-oc quota doctor`): does every spec path see real data?
// ---------------------------------------------------------------------------

/// One doctor finding: a spec path checked against a response body.
#[derive(Debug, Clone, serde::Serialize)]
pub struct AuditRow {
    /// What was checked, e.g. `window 5h: used_pct` or `plan`.
    pub what: String,
    /// The spec path involved; empty for constant rows.
    pub path: String,
    pub ok: bool,
    /// What the body actually held (response data only — never credentials).
    pub note: String,
}

impl Spec {
    /// Walk every path in the spec against a parsed response body. The
    /// verdict and formatting stay with the caller; this only answers
    /// "does this path see data, and does it look like what we expect?".
    /// The status matters: paths that are only consulted on failures
    /// (`error_message`, `exhausted`) are information on a 2xx body.
    pub fn audit(&self, body: &Value, http_status: u16) -> Vec<AuditRow> {
        let success = (200..300).contains(&http_status);
        let mut rows = Vec::new();
        if let Some(condition) = &self.success {
            let found = path::get(body, &condition.path);
            rows.push(AuditRow {
                what: "success".into(),
                path: condition.path.clone(),
                ok: found.is_some(),
                note: match found {
                    None => "no such path".into(),
                    Some(v) if path::values_equal(v, &condition.equals) => {
                        format!("matches `equals` ({v})")
                    }
                    Some(v) => format!("resolves to {v}, which does not match `equals`"),
                },
            });
        }
        if let Some(p) = &self.error_message {
            let found = path::get(body, p);
            let (ok, note) = match found {
                Some(v) => (true, format!("would read as {v}")),
                None if success => (
                    true,
                    "absent here — only consulted when the call fails".into(),
                ),
                None => (
                    false,
                    "no such path (the call failed, and this found nothing)".into(),
                ),
            };
            rows.push(AuditRow {
                what: "error_message".into(),
                path: p.clone(),
                ok,
                note,
            });
        }
        if let Some(field) = &self.plan {
            let found = path::get(body, &field.path);
            rows.push(AuditRow {
                what: "plan".into(),
                path: field.path.clone(),
                ok: found.map(text_of).is_some(),
                note: found
                    .map(text_of)
                    .map(|t| format!("plan reads as {t:?}"))
                    .unwrap_or_else(|| "no such path (or not text)".into()),
            });
        }
        for window in &self.windows {
            self.audit_window(body, window, &mut rows);
        }
        for rule in &self.exhausted {
            let (Some(rule_path), Some(equals)) = (&rule.path, &rule.equals) else {
                continue; // http_status-only rules have nothing to resolve
            };
            let found = path::get(body, rule_path);
            let (ok, note) = match found {
                Some(v) if path::values_equal(v, equals) => (
                    true,
                    "resolves and matches — the provider reports exhaustion".into(),
                ),
                Some(v) => (
                    true,
                    format!("resolves to {v}, which does not match `equals`"),
                ),
                None if success => (true, "absent here — the rule would not trigger".into()),
                None => (false, "no such path (on a failing response!)".into()),
            };
            rows.push(AuditRow {
                what: "exhausted".into(),
                path: rule_path.clone(),
                ok,
                note,
            });
        }
        rows
    }

    /// The audit rows for one `[[windows]]` entry.
    fn audit_window(&self, body: &Value, window: &Window, rows: &mut Vec<AuditRow>) {
        let what = |part: &str| format!("window {}: {part}", window.name);
        // Field paths are read relative to the window's `base` (see
        // `read_window`), so audit them there: with a `where` filter the
        // numbers live in the matched element, not the response root.
        let lookup = |p: &str| -> Option<&Value> {
            match &window.base {
                Some(base) => path::select(body, base).and_then(|element| path::get(element, p)),
                None => path::get(body, p),
            }
        };
        if let Some(base) = &window.base {
            let count = count_matches(body, base);
            rows.push(AuditRow {
                what: what("base"),
                path: base.path.clone(),
                ok: count > 0,
                note: match count {
                    0 => "no element matched the `where` filter".into(),
                    1 => "1 element matched".into(),
                    n => format!("{n} elements matched"),
                },
            });
        }
        let scale = window.scale.unwrap_or(1.0);
        match &window.used_pct {
            UsedPct::Path(p) => {
                let found = lookup(p);
                rows.push(number_row(
                    what("used_pct"),
                    p,
                    found,
                    found.and_then(path::number),
                ));
            }
            UsedPct::Expr(expr) => {
                for (name, var) in &expr.vars {
                    match var {
                        Var::Const(value) => rows.push(AuditRow {
                            what: what(&format!("var {name}")),
                            path: String::new(),
                            ok: true,
                            note: format!("constant {value}"),
                        }),
                        Var::Path(p) => {
                            let found = lookup(p);
                            rows.push(number_row(
                                what(&format!("var {name}")),
                                p,
                                found,
                                found.and_then(path::number),
                            ));
                        }
                    }
                }
            }
        }
        for (part, spec_path) in [
            ("used", &window.used),
            ("limit", &window.limit),
            ("remaining", &window.remaining),
        ] {
            if let Some(p) = spec_path {
                let found = lookup(p);
                rows.push(number_row(
                    what(part),
                    p,
                    found,
                    found.and_then(path::number).map(|n| n * scale),
                ));
            }
        }
        if window.used.is_none() && window.remaining.is_some() {
            let number = |p: &Option<String>| p.as_deref().and_then(lookup).and_then(path::number);
            let (ok, note) = match (number(&window.limit), number(&window.remaining)) {
                (Some(limit), Some(remaining)) => {
                    let used = (limit - remaining).max(0.0);
                    (
                        true,
                        format!(
                            "derived limit - remaining = {} (× {} = {})",
                            used,
                            scale,
                            used * scale
                        ),
                    )
                }
                _ => (false, "cannot derive used from limit and remaining".into()),
            };
            rows.push(AuditRow {
                what: what("used (derived)"),
                path: String::new(),
                ok,
                note,
            });
        }
        if let Some(resets) = &window.resets_at {
            let found = lookup(&resets.path);
            let (ok, note) = match found {
                None => (
                    true,
                    "absent (optional — the window just has no reset)".into(),
                ),
                Some(v) if resets.unit == Unit::Iso8601 => {
                    let parses = v
                        .as_str()
                        .and_then(|s| s.parse::<jiff::Timestamp>().ok())
                        .is_some();
                    (
                        parses,
                        if parses {
                            format!("parses as RFC 3339 ({v})")
                        } else {
                            format!("not an RFC 3339 value: {v}")
                        },
                    )
                }
                Some(v) => match path::number(v) {
                    Some(n) => (true, format!("number {n} ({} → ms)", resets.unit.as_str())),
                    None => (false, format!("not a number: {v}")),
                },
            };
            rows.push(AuditRow {
                what: what("resets_at"),
                path: resets.path.clone(),
                ok,
                note,
            });
        }
    }
}

/// An audit row for a path expected to hold a number. `scaled` is the
/// number after the window's `scale` (1.0 when none is set).
fn number_row(
    what: String,
    spec_path: &str,
    found: Option<&Value>,
    scaled: Option<f64>,
) -> AuditRow {
    AuditRow {
        what,
        path: spec_path.to_owned(),
        ok: scaled.is_some(),
        note: match (found, scaled) {
            (_, Some(n)) => format!("number {n}"),
            (Some(v), None) => format!("resolves to {v}, which is not a number"),
            (None, _) => "no such path".to_owned(),
        },
    }
}

/// How many array elements at `base.path` satisfy the `where` filter.
fn count_matches(root: &Value, base: &Base) -> usize {
    match path::get(root, &base.path) {
        Some(Value::Array(items)) => items
            .iter()
            .filter(|item| {
                base.filter.iter().all(|(key, want)| {
                    item.get(key)
                        .is_some_and(|got| path::values_equal(got, want))
                })
            })
            .count(),
        Some(_) => 1,
        None => 0,
    }
}

/// First `max` characters of a body on one line — for error messages.
pub fn snippet(body: &str) -> String {
    const MAX: usize = 200;
    let one_line: String = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= MAX {
        return one_line;
    }
    let cut: String = one_line.chars().take(MAX).collect();
    format!("{cut}…")
}

fn invalid(name: &str, msg: &str) -> Error {
    Error::InvalidInput {
        msg: format!("quota spec {name}: {msg}"),
    }
}

// ---------------------------------------------------------------------------
// Built-ins
// ---------------------------------------------------------------------------

/// The text `quota spec new` writes: a spec that already parses, with
/// every optional part commented out and the common shapes shown in
/// place. `label` defaults to the id at the call site.
pub fn template(id: &str, label: &str, url: &str) -> String {
    format!(
        r##"# {id} — a quota source for mdrv-oc.
#
# Plain keys come before the first [table] header (a TOML rule: a key
# after a header belongs to that table).
#
# Work through it like this:
#   curl -s -H "Authorization: Bearer $KEY" {url} > response.json
#   mdrv-oc quota spec doctor {id} --fixture response.json
#   mdrv-oc quota check {id}
id = "{id}"
label = "{label}"
# aliases = ["{id}-short"]
# interval_secs = 300
# error_message = "error.message"
# plan = "plan"

[request]
url = "{url}"
# method = "GET"
# headers = {{ "X-Extra" = "value" }}
# timeout_secs = 20

# The header that carries the key; {{key}} is replaced with it.
[auth]
header = "Authorization"
format = "Bearer {{key}}"

# Where the key comes from, tried in order. Each [[credentials]] entry is
# exactly one of opencode (a provider id in opencode), env or command.
[[credentials]]
env = "{ENV}_API_KEY"
# [[credentials]]
# opencode = "{id}"
# [[credentials]]
# command = ["pass", "show", "{id}/api"]

# Only when the API wraps its answer: the request counts as failed unless
# this path holds this value.
# [success]
# path = "ok"
# equals = true

# A window: one quota that fills up. used_pct is a path to the used
# percent, or an expression over vars (each a path or a number):
#   used_pct = {{ expr = "100 * used / limit", vars = {{ used = "u", limit = "l" }} }}
[[windows]]
name = "5h"
used_pct = "usage.percent_used"
# used = "usage.used"
# limit = "usage.limit"
# remaining = "usage.remaining"   # used = limit - remaining when used is omitted
# unit = "credits"
# scale = 0.000001
# resets_at = "usage.resets_at"
# resets_at = {{ path = "usage.resets_at", unit = "iso8601" }}
# base = {{ path = "windows", where = {{ name = "5h" }} }}
primary = true

# Exhaustion: an HTTP status that means "no quota left", or a path that
# equals a value in the body. Both are allowed.
# [[exhausted]]
# http_status = 402
# [[exhausted]]
# path = "error.code"
# equals = "insufficient_credits"
"##,
        id = id,
        label = label,
        url = url,
        ENV = id.to_uppercase().replace('-', "_"),
    )
}

/// Every built-in spec, by file name: (name, TOML text).
pub const BUILTINS: &[(&str, &str)] = &[
    (
        "zai-coding-plan",
        include_str!("builtins/zai-coding-plan.toml"),
    ),
    ("zaleris", include_str!("builtins/zaleris.toml")),
    ("openkodo", include_str!("builtins/openkodo.toml")),
    ("routerplus", include_str!("builtins/routerplus.toml")),
];

pub fn load_builtins() -> Result<Vec<Spec>> {
    BUILTINS
        .iter()
        .map(|(id, text)| Spec::parse(text, id))
        .collect()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    use serde_json::json;

    const ZAI_LITE: &str = include_str!("fixtures/zai-coding-plan.lite.json");
    const ZALERIS_BALANCE: &str = include_str!("fixtures/zaleris.balance.json");
    const OPENKODO_USAGE: &str = include_str!("fixtures/openkodo.usage.json");
    /// The live answer for a fresh Lite Annual plan, 2026-12-31.
    const OPENKODO_LITE: &str = include_str!("fixtures/openkodo.lite.json");
    const ROUTERPLUS_USAGE: &str = include_str!("fixtures/routerplus.usage.json");

    fn builtin(id: &str) -> Spec {
        load_builtins()
            .unwrap()
            .into_iter()
            .find(|s| s.id == id)
            .unwrap_or_else(|| panic!("no builtin {id}"))
    }

    #[test]
    fn all_builtins_parse() {
        let specs = load_builtins().unwrap();
        let ids: Vec<&str> = specs.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(
            ids,
            ["zai-coding-plan", "zaleris", "openkodo", "routerplus"]
        );
    }

    #[test]
    fn zai_lite_response_reads_the_token_window() {
        let spec = builtin("zai-coding-plan");
        let parsed = spec.interpret(200, ZAI_LITE).unwrap();
        assert_eq!(parsed.plan.as_deref(), Some("lite"));
        assert!(!parsed.exhausted);
        assert_eq!(parsed.warnings, Vec::<String>::new());
        assert_eq!(
            parsed.windows,
            vec![WindowStat {
                name: "5h".into(),
                used_pct: 7.0,
                used: None,
                limit: None,
                remaining: None,
                unit: None,
                resets_at_ms: Some(1_798_616_886_541),
                primary: true,
                level: crate::quota::snapshot::Level::Unknown,
                display: false,
            }]
        );
    }

    #[test]
    fn zai_credit_plan_switches_to_the_credit_windows() {
        let spec = builtin("zai-coding-plan");
        let body = json!({ "code": 200, "success": true, "data": { "level": "pro", "limits": [
            { "type": "CREDIT_LIMIT", "unit": 3, "number": 5, "currentValue": 1500, "usage": 3000, "percentage": 50, "nextResetTime": 1_800_000_000_000i64 },
            { "type": "CREDIT_LIMIT", "unit": 6, "number": 7, "currentValue": 9000, "usage": 30000, "percentage": 30, "nextResetTime": 1_800_500_000_000i64 },
        ]}});
        let parsed = spec.interpret(200, &body.to_string()).unwrap();
        assert_eq!(parsed.plan.as_deref(), Some("pro"));
        let names: Vec<&str> = parsed.windows.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, ["5h", "7d"]);
        let five = &parsed.windows[0];
        assert_eq!(
            (five.used_pct, five.used, five.limit, five.unit.as_deref()),
            (50.0, Some(1500.0), Some(3000.0), Some("credits"))
        );
        assert!(five.primary);
        assert_eq!(parsed.windows[1].resets_at_ms, Some(1_800_500_000_000));
    }

    #[test]
    fn zai_error_envelope_is_reported_not_parsed() {
        let spec = builtin("zai-coding-plan");
        let failed = spec
            .interpret(200, r#"{"code":429,"msg":"rate limited","success":false}"#)
            .unwrap_err();
        assert_eq!(
            failed,
            Failed {
                message: "rate limited".into(),
                exhausted: false
            }
        );

        let failed = spec
            .interpret(401, r#"{"code":401,"msg":"invalid key"}"#)
            .unwrap_err();
        assert_eq!(
            failed,
            Failed {
                message: "HTTP 401: invalid key".into(),
                exhausted: false
            }
        );

        let failed = spec.interpret(200, r#"{"code":200,"data":{"level":"lite","limits":[{"type":"TIME_LIMIT","percentage":0}]}}"#).unwrap_err();
        assert!(failed.message.starts_with("no data:"), "{failed:?}");
        assert!(failed.message.contains("TIME_LIMIT"), "{failed:?}");
    }

    #[test]
    fn zaleris_balance_computes_headroom_over_plan_and_exchanged_coins() {
        let spec = builtin("zaleris");
        let parsed = spec.interpret(200, ZALERIS_BALANCE).unwrap();
        assert_eq!(parsed.plan.as_deref(), Some("Ultra"));
        assert_eq!(parsed.windows.len(), 1);
        let daily = &parsed.windows[0];
        assert_eq!(daily.name, "daily");
        assert_eq!(daily.used_pct, 0.0);
        assert_eq!(daily.used, Some(0.0));
        assert_eq!(daily.limit, Some(6000.0));
        assert_eq!(daily.unit.as_deref(), Some("coins"));
        assert_eq!(daily.resets_at_ms, Some(1_798_675_200_000)); // 2026-12-31T00:00:00Z
        assert!(daily.primary);

        // 1.5e9 micro used from the plan, 1e9 exchanged coins in reserve.
        let mut body: Value = serde_json::from_str(ZALERIS_BALANCE).unwrap();
        body["plan_used_micro"] = json!(1_500_000_000u64);
        body["plan_remaining_micro"] = json!(4_500_000_000u64);
        body["exchanged_balance_micro"] = json!(1_000_000_000u64);
        body["total_available_micro"] = json!(5_500_000_000u64);
        let parsed = spec.interpret(200, &body.to_string()).unwrap();
        let daily = &parsed.windows[0];
        assert!(
            (daily.used_pct - 21.428_571_428_571_427).abs() < 1e-9,
            "{}",
            daily.used_pct
        );
        assert_eq!(daily.used, Some(1500.0));
    }

    #[test]
    fn zaleris_errors_distinguish_bad_key_from_no_coins() {
        let spec = builtin("zaleris");
        let failed = spec
            .interpret(401, r#"{"error":{"message":"Invalid, expired, or revoked API key.","type":"authentication_error","code":"invalid_api_key"}}"#)
            .unwrap_err();
        assert_eq!(
            failed,
            Failed {
                message: "HTTP 401: Invalid, expired, or revoked API key.".into(),
                exhausted: false
            }
        );
        let failed = spec
            .interpret(429, r#"{"error":{"message":"Not enough coins left for this request.","code":"insufficient_coins"}}"#)
            .unwrap_err();
        assert!(failed.exhausted, "{failed:?}");
        // The other 429s are rate limits, not an empty quota.
        let failed = spec
            .interpret(
                429,
                r#"{"error":{"message":"Your plan's RPM limit was reached.","code":"rate_limit_exceeded"}}"#,
            )
            .unwrap_err();
        assert_eq!(
            failed,
            Failed {
                message: "HTTP 429: Your plan's RPM limit was reached.".into(),
                exhausted: false
            }
        );
        let failed = spec.interpret(500, "<html>oops</html>").unwrap_err();
        assert_eq!(failed.message, "HTTP 500: <html>oops</html>");
    }

    #[test]
    fn openkodo_lite_plan_reads_like_the_live_answer() {
        let spec = builtin("openkodo");
        let parsed = spec.interpret(200, OPENKODO_LITE).unwrap();
        assert_eq!(parsed.plan.as_deref(), Some("Lite"));
        assert!(!parsed.exhausted);
        let names: Vec<&str> = parsed.windows.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, ["5h", "7d", "monthly"]);
        // $4 per 5 hours, $10 per week, from the micro-credit fields; the
        // windows report a percentage and a limit, so `used` and
        // `remaining` derive from the share.
        let w = &parsed.windows[0];
        assert_eq!(
            (w.used, w.limit, w.remaining),
            (Some(0.0), Some(4.0), Some(4.0))
        );
        let seven = &parsed.windows[1];
        assert_eq!(
            (seven.used, seven.limit, seven.remaining),
            (Some(0.0), Some(10.0), Some(10.0))
        );
        // Monthly: $40 included, $40 remaining -> used derived as $0.
        let monthly = &parsed.windows[2];
        assert_eq!(
            (monthly.used, monthly.limit, monthly.remaining),
            (Some(0.0), Some(40.0), Some(40.0))
        );
        let units: Vec<Option<&str>> = parsed.windows.iter().map(|w| w.unit.as_deref()).collect();
        assert_eq!(units, [Some("usd"); 3]);
        // 2026-12-31T14:45:57Z and 2027-01-07T09:45:57Z; the monthly
        // window carries no reset — the API's period_end is the annual
        // term end, not the monthly one.
        let resets: Vec<i64> = parsed
            .windows
            .iter()
            .filter_map(|w| w.resets_at_ms)
            .collect();
        assert_eq!(resets, [1_798_728_357_000, 1_799_315_157_000]);
        assert_eq!(&parsed.windows[2].resets_at_ms, &None);
    }

    #[test]
    fn openkodo_reads_three_iso_windows() {
        let spec = builtin("openkodo");
        let parsed = spec.interpret(200, OPENKODO_USAGE).unwrap();
        assert_eq!(parsed.plan.as_deref(), Some("Pro"));
        let rows: Vec<(&str, f64, Option<i64>, bool)> = parsed
            .windows
            .iter()
            .map(|w| (w.name.as_str(), w.used_pct, w.resets_at_ms, w.primary))
            .collect();
        assert_eq!(
            rows,
            [
                ("5h", 94.4, Some(1_796_055_104_000), true), // 2026-11-30T16:11:44Z
                ("7d", 38.6, Some(1_796_637_742_000), false), // 2026-12-07T10:02:22Z
                ("monthly", 19.3, None, false),
            ]
        );
        // Absolute values: the 5h/7d windows report a percentage and a
        // per-window limit, so `used` and `remaining` derive from the
        // share; monthly reads the plan allowance directly.
        type Amount = Option<f64>;
        let amounts: Vec<(&str, Amount, Amount, Amount)> = parsed
            .windows
            .iter()
            .map(|w| (w.name.as_str(), w.used, w.limit, w.remaining))
            .collect();
        assert_eq!(
            amounts,
            [
                ("5h", Some(35.4), Some(37.5), Some(2.1)),
                ("7d", Some(28.95), Some(75.0), Some(46.05)),
                ("monthly", Some(48.268811), Some(250.0), Some(201.731189)),
            ]
        );
        let units: Vec<Option<&str>> = parsed.windows.iter().map(|w| w.unit.as_deref()).collect();
        assert_eq!(units, [Some("usd"); 3]);
        let failed = spec
            .interpret(402, "{\"error\":\"credit exhausted\"}")
            .unwrap_err();
        assert!(failed.exhausted, "{failed:?}");
        let failed = spec
            .interpret(429, "{\"error\":\"slow down\"}")
            .unwrap_err();
        assert!(!failed.exhausted, "{failed:?}");
    }

    #[test]
    fn remaining_derives_the_missing_amount() {
        let base = "id = \"x\"\nlabel = \"X\"\n[request]\nurl = \"https://x\"\n[[windows]]\nname = \"m\"\nused_pct = \"p\"\n";
        let spec = Spec::parse(
            &format!(
                "{base}limit = \"inc\"\nremaining = \"rem\"\nscale = 0.000001\nunit = \"credits\"\n"
            ),
            "ok",
        )
        .unwrap();
        let body = json!({"p": 25.0, "inc": 40_000_000, "rem": 30_000_000});
        let parsed = spec.interpret(200, &body.to_string()).unwrap();
        let w = &parsed.windows[0];
        assert_eq!((w.used, w.limit), (Some(10.0), Some(40.0)));
        let rows = spec.audit(&body, 200);
        let derived = rows
            .iter()
            .find(|r| r.what == "window m: used (derived)")
            .unwrap();
        assert!(derived.ok, "{derived:?}");
        assert!(derived.note.contains("10000000"), "{}", derived.note);

        // The other side derives too: used + remaining = limit.
        let spec =
            Spec::parse(&format!("{base}used = \"u\"\nremaining = \"rem\"\n"), "ok").unwrap();
        let body = json!({"p": 10.0, "u": 4.0, "rem": 6.0});
        let w = &spec.interpret(200, &body.to_string()).unwrap().windows[0];
        assert_eq!((w.used, w.limit), (Some(4.0), Some(10.0)));

        let bad = format!("{base}remaining = \"rem\"\n");
        assert!(
            Spec::parse(&bad, "bad")
                .unwrap_err()
                .to_string()
                .contains("remaining needs limit")
        );
    }

    #[test]
    fn a_percentage_and_a_limit_derive_used_and_remaining() {
        let base = "id = \"x\"\nlabel = \"X\"\n[request]\nurl = \"https://x\"\n[[windows]]\nname = \"m\"\nused_pct = \"p\"\n";
        // Only a percentage and a limit: used is limit × pct / 100 and
        // remaining is what is left, both through the same scale.
        let spec = Spec::parse(
            &format!("{base}limit = \"lim\"\nscale = 0.000001\nunit = \"usd\"\n"),
            "ok",
        )
        .unwrap();
        let body = json!({ "p": 94.4, "lim": 37_500_000 });
        let w = &spec.interpret(200, &body.to_string()).unwrap().windows[0];
        assert_eq!(
            (w.used_pct, w.used, w.limit, w.remaining, w.unit.as_deref()),
            (94.4, Some(35.4), Some(37.5), Some(2.1), Some("usd"))
        );

        // A reported `remaining` wins: used derives from limit - remaining
        // and the percentage does not touch the absolute values.
        let spec = Spec::parse(
            &format!("{base}limit = \"lim\"\nremaining = \"rem\"\n"),
            "ok",
        )
        .unwrap();
        let body = json!({ "p": 25.0, "lim": 40.0, "rem": 30.0 });
        let w = &spec.interpret(200, &body.to_string()).unwrap().windows[0];
        assert_eq!(
            (w.used_pct, w.used, w.limit, w.remaining),
            (25.0, Some(10.0), Some(40.0), Some(30.0))
        );
    }

    #[test]
    fn routerplus_reads_pass_and_credit_windows() {
        let spec = builtin("routerplus");
        let parsed = spec.interpret(200, ROUTERPLUS_USAGE).unwrap();
        assert_eq!(parsed.warnings, Vec::<String>::new());
        let rows: Vec<(&str, f64, Option<i64>, bool)> = parsed
            .windows
            .iter()
            .map(|w| (w.name.as_str(), w.used_pct, w.resets_at_ms, w.primary))
            .collect();
        assert_eq!(
            rows,
            [
                ("pass", 42.0, Some(1_801_440_000_000), true), // 2027-02-01T00:00:00Z
                ("pass-first-day", 80.0, Some(1_798_848_000_000), false), // 2027-01-02T00:00:00Z
                ("credit", 50.0, None, false),
            ]
        );

        // Every declared path sees data in the official response shape;
        // with a `base` the audit rows must look inside the matched
        // element, not the response root.
        let body: Value = serde_json::from_str(ROUTERPLUS_USAGE).unwrap();
        let audit = spec.audit(&body, 200);
        assert!(audit.iter().all(|r| r.ok), "audit rows: {audit:?}");
    }

    #[test]
    fn expression_variables_and_skipped_windows() {
        let spec = Spec::parse(
            r#"
id = "x"
label = "X"
[request]
url = "https://x.test/q"
[[windows]]
name = "a"
used = "used"
limit = "limit"
used_pct = { expr = "100 * used / limit" }
[[windows]]
name = "b"
used_pct = { expr = "100 * left / total", vars = { left = "left", total = 4 } }
[[windows]]
name = "zero"
used = "zero_used"
limit = "zero_limit"
used_pct = { expr = "100 * used / limit" }
resets_at = { path = "when", unit = "iso8601" }
"#,
            "test",
        )
        .unwrap();
        let full = json!({
            "used": 1, "limit": 4, "left": 3,
            "zero_used": 0, "zero_limit": 1,
        });
        fn names(p: &Parsed) -> Vec<&str> {
            p.windows
                .iter()
                .map(|w| w.name.as_str())
                .collect::<Vec<_>>()
        }

        // used_pct divides by zero: that window is skipped, the rest survive.
        let body = json!({ "used": 1, "limit": 4, "left": 3, "zero_used": 0, "zero_limit": 0 });
        let parsed = spec.interpret(200, &body.to_string()).unwrap();
        assert_eq!(names(&parsed), ["a", "b"]);
        let a = &parsed.windows[0];
        assert_eq!(a.used_pct, 25.0);
        assert_eq!(b_pct(&parsed), 75.0);
        assert_eq!(parsed.warnings, vec!["window zero: division by zero"]);

        // A missing reset is fine, a malformed one skips only that window.
        let mut body = full.clone();
        body["when"] = json!("not a date");
        let parsed = spec.interpret(200, &body.to_string()).unwrap();
        assert_eq!(names(&parsed), ["a", "b"]);
        assert_eq!(
            parsed.warnings,
            vec!["window zero: resets_at `when` is not an RFC 3339 value"]
        );

        let mut body = full.clone();
        body["when"] = json!("2026-12-31T00:00:00Z");
        let parsed = spec.interpret(200, &body.to_string()).unwrap();
        assert_eq!(names(&parsed), ["a", "b", "zero"]);
        assert_eq!(parsed.windows[0].resets_at_ms, None);
        assert_eq!(parsed.windows[2].resets_at_ms, Some(1_798_675_200_000));
        assert_eq!(parsed.warnings, Vec::<String>::new());

        // A missing variable skips its window too.
        let parsed = spec.interpret(200, r#"{"used":1,"limit":4}"#).unwrap();
        assert_eq!(names(&parsed), ["a"]);
        assert_eq!(parsed.warnings.len(), 2);
    }

    fn b_pct(parsed: &Parsed) -> f64 {
        parsed
            .windows
            .iter()
            .find(|w| w.name == "b")
            .unwrap()
            .used_pct
    }

    #[test]
    fn audit_answers_path_by_path() {
        let body: Value = serde_json::from_str(ZALERIS_BALANCE).unwrap();
        let rows = builtin("zaleris").audit(&body, 200);
        assert!(rows.iter().all(|r| r.ok), "rows: {rows:?}");
        let row = |what: &str| {
            rows.iter()
                .find(|r| r.what == what)
                .unwrap_or_else(|| panic!("no row {what}"))
        };
        assert_eq!(row("window daily: var plan").note, "number 6000000000");
        assert_eq!(row("window daily: resets_at").path, "resets_at");
        assert_eq!(row("exhausted").path, "error.code");

        // A variable that stops being a number fails its own row, and the
        // rows that do not depend on it stay green.
        let mut broken = body.clone();
        broken["plan_daily_micro"] = json!("not-a-number");
        let rows = builtin("zaleris").audit(&broken, 200);
        assert!(
            !rows
                .iter()
                .find(|r| r.what == "window daily: var plan")
                .unwrap()
                .ok
        );
        assert!(
            rows.iter()
                .find(|r| r.what == "window daily: used")
                .unwrap()
                .ok
        );

        // A window that does not apply to this plan is flagged, not hidden.
        let zai: Value = serde_json::from_str(ZAI_LITE).unwrap();
        let rows = builtin("zai-coding-plan").audit(&zai, 200);
        let base = rows
            .iter()
            .filter(|r| r.what.starts_with("window 5h: base"))
            .count();
        assert_eq!(base, 2); // TOKENS_LIMIT and CREDIT_LIMIT alternatives
        let credit = rows.iter().find(|r| r.what == "window 7d: base").unwrap();
        assert!(!credit.ok);
        assert!(credit.note.contains("no element matched"));
    }

    #[test]
    fn the_scaffold_parses_as_written() {
        let text = template("acme", "Acme", "https://api.acme.example/v1/quota");
        let spec = Spec::parse(&text, "acme.toml").unwrap();
        assert_eq!(spec.id, "acme");
        assert_eq!(spec.label, "Acme");
        assert_eq!(spec.windows.len(), 1);
        assert!(text.contains(
            "curl -s -H \"Authorization: Bearer $KEY\" https://api.acme.example/v1/quota > response.json"
        ));
        assert!(text.contains("env = \"ACME_API_KEY\""));
        assert!(text.contains("opencode = \"acme\""));
    }

    #[test]
    fn validation_names_the_problem() {
        let err = |text: &str| Spec::parse(text, "bad").unwrap_err().to_string();
        assert!(
            err("id = \"x\"\nlabel = \"X\"\n").contains("request"),
            "missing request"
        );
        let base = "id = \"x\"\nlabel = \"X\"\n[request]\nurl = \"ftp://x\"\n";
        assert!(err(base).contains("request.url must be an http(s) URL"));
        let base =
            "id = \"x\"\nlabel = \"X\"\n[request]\nurl = \"https://x\"\nmethod = \"DELETE\"\n";
        assert!(err(base).contains("request.method must be GET or POST"));
        let base = "id = \"x\"\nlabel = \"X\"\nnope = 1\n[request]\nurl = \"https://x\"\n";
        assert!(err(base).contains("unknown field `nope`"), "{}", err(base));
        let base = "id = \"x\"\nlabel = \"X\"\n[request]\nurl = \"https://x\"\n";
        assert!(err(base).contains("at least one [[windows]]"));
        let base = "id = \"x\"\nlabel = \"X\"\n[request]\nurl = \"https://x\"\n[[windows]]\nname = \"a\"\nused_pct = { exprs = \"1\" }\n";
        assert!(err(base).contains("unknown field `exprs`"), "{}", err(base));
        let base = "id = \"x\"\nlabel = \"X\"\n[request]\nurl = \"https://x\"\n[[windows]]\nname = \"a\"\nused_pct = { expr = \"1 +\" }\n";
        assert!(err(base).contains("used_pct expr \"1 +\": unexpected end of expression"));
        let base = "id = \"x\"\nlabel = \"X\"\n[request]\nurl = \"https://x\"\n[[windows]]\nname = \"a\"\nused_pct = \"p\"\n[[exhausted]]\npath = \"e.code\"\n";
        assert!(
            err(base).contains("needs http_status, or path and equals"),
            "{}",
            err(base)
        );
        let base = "id = \"x\"\nlabel = \"X\"\n[request]\nurl = \"https://x\"\n[[windows]]\nname = \"a\"\nused_pct = \"p\"\n[[exhausted]]\nhttp_status = 402\npath = \"e.code\"\n";
        assert!(
            err(base).contains("needs both path and equals"),
            "{}",
            err(base)
        );
        let base = "id = \"x\"\nlabel = \"X\"\n[auth]\nheader = \"X-Key\"\nformat = \"raw\"\n[request]\nurl = \"https://x\"\n[[windows]]\nname = \"a\"\nused_pct = \"p\"\n";
        assert!(err(base).contains("format containing {key}"));
    }

    #[test]
    fn credential_entries_take_exactly_one_shape() {
        let base = "id = \"x\"\nlabel = \"X\"\n[request]\nurl = \"https://x\"\n[[windows]]\nname = \"a\"\nused_pct = \"p\"\n";
        let spec = Spec::parse(
            &format!(
                "{base}[[credentials]]\nopencode = \"zai-coding-plan\"\n[[credentials]]\nenv = \"X_KEY\"\n[[credentials]]\ncommand = [\"pass\", \"show\", \"x\"]\n"
            ),
            "ok",
        )
        .unwrap();
        assert_eq!(
            spec.credentials,
            vec![
                Credential::Opencode("zai-coding-plan".into()),
                Credential::Env("X_KEY".into()),
                Credential::Command(vec!["pass".into(), "show".into(), "x".into()]),
            ]
        );
        let two = format!("{base}[[credentials]]\nenv = \"A\"\ncommand = [\"b\"]\n");
        assert!(
            Spec::parse(&two, "bad")
                .unwrap_err()
                .to_string()
                .contains("only one of")
        );
        let none = format!("{base}[[credentials]]\n");
        assert!(
            Spec::parse(&none, "bad")
                .unwrap_err()
                .to_string()
                .contains("needs one of")
        );
        let unknown = format!("{base}[[credentials]]\nkeyring = \"x\"\n");
        assert!(
            Spec::parse(&unknown, "bad")
                .unwrap_err()
                .to_string()
                .contains("unknown field `keyring`")
        );
        assert_eq!(spec.provider_ids().collect::<Vec<_>>(), ["x"]);
    }

    #[test]
    fn exhausted_statuses_accept_one_or_many() {
        let base = "id = \"x\"\nlabel = \"X\"\n[request]\nurl = \"https://x\"\n[[windows]]\nname = \"a\"\nused_pct = \"p\"\n";
        let one = Spec::parse(&format!("{base}[[exhausted]]\nhttp_status = 402\n"), "ok").unwrap();
        assert_eq!(one.exhausted[0].http_status, [402]);
        let many = Spec::parse(
            &format!("{base}[[exhausted]]\nhttp_status = [402, 429]\n"),
            "ok",
        )
        .unwrap();
        assert_eq!(many.exhausted[0].http_status, [402, 429]);
        let bad = format!("{base}[[exhausted]]\nhttp_status = \"402\"\n");
        assert!(Spec::parse(&bad, "bad").is_err());
    }
}
