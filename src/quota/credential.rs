// ===========================================================================
// quota/credential.rs — finding a provider key without ever showing it.
//
// A key is tried for, in order (first hit wins):
//   1. a running OpenCode server: the provider's own `settings`/`env`
//      (`GET /api/provider/<id>`, following `canonical`) — this is where
//      keys typed into `opencode.jsonc` live;
//   2. the server's credential store (`GET /api/credential`);
//   3. the config file on disk (`opencode.json{,c}`), for when the server
//      is not running;
//   4. the `credential` table of `opencode.db`, opened read-only;
//   5. the legacy `auth.json`;
//   6. the spec's own `[[credentials]]`: `env = "NAME"`, `command = [...]`.
//
// `Key` has no `Display` and a redacted `Debug`: a key reaches a header or
// a child process, never a log, an error message or the quota store.
// ===========================================================================

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::Value;

use super::spec::{Credential, Spec};
use crate::error::{Error, Result};

#[derive(Clone, PartialEq, Eq)]
pub struct Key(String);

impl Key {
    pub fn new(value: impl Into<String>) -> Key {
        Key(value.into())
    }

    /// The key itself — for building an `Authorization` header.
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Never prints the key, not even in `{:#?}`.
impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Key").field("len", &self.0.len()).finish()
    }
}

/// A resolved key and where it came from (`opencode credential store`,
/// `env:ZHIPU_API_KEY`, `command:pass`) — the origin is shown in
/// `quota status --json`, the key is not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub key: Key,
    pub origin: String,
}

pub fn resolve(spec: &Spec, use_server: bool) -> Result<Found> {
    let ids: Vec<String> = spec.provider_ids().map(str::to_owned).collect();
    let server = if use_server {
        Server::probe(&ids)
    } else {
        None
    };

    if let Some(server) = &server {
        for id in &ids {
            if let Some(found) = server.settings_key(id) {
                return Ok(found);
            }
        }
        for id in &ids {
            if let Some(found) = server.stored_key(id) {
                return Ok(found);
            }
        }
    }
    if let Some(config) = load_opencode_config() {
        for id in &ids {
            if let Some(found) = key_in_config(&config, id) {
                return Ok(found);
            }
        }
    }
    for id in &ids {
        if let Some(found) = db_key(id)? {
            return Ok(found);
        }
        if let Some(found) = auth_json_key(id) {
            return Ok(found);
        }
    }
    for credential in &spec.credentials {
        match credential {
            // Covered by steps 1–5 above.
            Credential::Opencode(_) => {}
            Credential::Env(name) => {
                if let Some(value) = std::env::var_os(name) {
                    let value = value.to_string_lossy();
                    if !value.trim().is_empty() {
                        return Ok(Found {
                            key: Key::new(value.trim()),
                            origin: format!("env:{name}"),
                        });
                    }
                }
            }
            Credential::Command(argv) => {
                if let Some(line) = run_secret_command(argv) {
                    return Ok(Found {
                        key: Key::new(line),
                        origin: format!("command:{}", argv[0]),
                    });
                }
            }
        }
    }
    let hints: Vec<String> = spec
        .credentials
        .iter()
        .filter_map(|c| match c {
            Credential::Env(name) => Some(format!("${name}")),
            Credential::Command(argv) => Some(format!("`{}`", argv.join(" "))),
            Credential::Opencode(_) => None,
        })
        .collect();
    let mut query = format!(
        "no credential for provider {} — add it to opencode (`opencode auth login` or the provider's `settings.apiKey`)",
        spec.id
    );
    if !hints.is_empty() {
        query.push_str(&format!(" or set {}", hints.join(", ")));
    }
    // InvalidInput, not NotFound: the message *is* the fix ("add it to
    // opencode … or set $ENV") and Display should print it unquoted.
    Err(Error::InvalidInput { msg: query })
}

// ---------------------------------------------------------------------------
// Steps 1–2: a running server
// ---------------------------------------------------------------------------

/// Everything the server knows about the wanted providers and their stored
/// credentials; `None` when no server answers.
struct Server {
    providers: BTreeMap<String, Value>,
    credentials: Vec<Value>,
}

impl Server {
    fn probe(ids: &[String]) -> Option<Server> {
        if crate::server::resolve_endpoint(None).is_err() {
            return None;
        }
        let mut providers = BTreeMap::new();
        let mut credentials = Vec::new();
        if let Ok(Value::Array(list)) = crate::server::get_data("/api/credential") {
            credentials = list;
        }
        let mut queue: Vec<String> = ids.to_vec();
        for _ in 0..16 {
            let Some(id) = queue.pop() else { break };
            if providers.contains_key(&id) {
                continue;
            }
            let Ok(data) = crate::server::get_data(&format!("/api/provider/{id}")) else {
                continue;
            };
            // Follow `canonical` (zai-coding-sleev → zai-coding-plan).
            if let Some(canonical) = data.get("canonical").and_then(Value::as_str)
                && canonical != id
            {
                queue.push(canonical.to_owned());
            }
            providers.insert(id, data);
        }
        Some(Server {
            providers,
            credentials,
        })
    }

    fn settings_key(&self, id: &str) -> Option<Found> {
        let data = self.providers.get(id)?;
        if let Some(key) = data
            .pointer("/settings/apiKey")
            .or_else(|| data.pointer("/options/apiKey"))
            .and_then(Value::as_str)
            .filter(|k| !k.trim().is_empty())
        {
            return Some(Found {
                key: Key::new(key.trim()),
                origin: format!("opencode server: provider {id}"),
            });
        }
        if let Some(Value::Array(envs)) = data.get("env") {
            for name in envs.iter().filter_map(Value::as_str) {
                if let Some(value) = std::env::var_os(name) {
                    let value = value.to_string_lossy();
                    if !value.trim().is_empty() {
                        return Some(Found {
                            key: Key::new(value.trim()),
                            origin: format!("env:{name}"),
                        });
                    }
                }
            }
        }
        None
    }

    fn stored_key(&self, id: &str) -> Option<Found> {
        self.credentials
            .iter()
            .filter(|c| c.get("integrationID").and_then(Value::as_str) == Some(id))
            .filter(|c| c.get("active").and_then(Value::as_bool) != Some(false))
            .find_map(|c| {
                key_from_value_json(c.get("value")?).map(|key| Found {
                    key,
                    origin: "opencode credential store".into(),
                })
            })
    }
}

// ---------------------------------------------------------------------------
// Step 3: the config file
// ---------------------------------------------------------------------------

/// `opencode.json{,c}`: `$OPENCODE_CONFIG` when it names a file, else
/// `<config>/opencode/opencode.json{c}`.
pub fn opencode_config_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("OPENCODE_CONFIG") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    let dir = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|s| PathBuf::from(s).is_absolute())
        .map(PathBuf::from)
        .or_else(|| crate::pathutil::home_dir().map(|h| PathBuf::from(h).join(".config")))?
        .join("opencode");
    ["opencode.jsonc", "opencode.json"]
        .iter()
        .map(|name| dir.join(name))
        .find(|p| p.is_file())
}

pub(crate) fn load_opencode_config() -> Option<Value> {
    let path = opencode_config_path()?;
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&strip_jsonc(&text)).ok()
}

fn key_in_config(config: &Value, id: &str) -> Option<Found> {
    let mut current = id.to_owned();
    for _ in 0..5 {
        let modern = config.pointer(&format!("/providers/{current}"));
        let legacy = config.pointer(&format!("/provider/{current}"));
        for (provider, pointer) in [(modern, "/settings/apiKey"), (legacy, "/options/apiKey")] {
            if let Some(key) = provider
                .and_then(|p| p.pointer(pointer))
                .and_then(Value::as_str)
                .filter(|k| !k.trim().is_empty())
            {
                return Some(Found {
                    key: Key::new(key.trim()),
                    origin: "opencode config".into(),
                });
            }
        }
        if let Some(Value::Array(envs)) = modern.and_then(|p| p.get("env")) {
            for name in envs.iter().filter_map(Value::as_str) {
                if let Some(value) = std::env::var_os(name) {
                    let value = value.to_string_lossy();
                    if !value.trim().is_empty() {
                        return Some(Found {
                            key: Key::new(value.trim()),
                            origin: format!("env:{name}"),
                        });
                    }
                }
            }
        }
        match modern
            .and_then(|p| p.get("canonical"))
            .and_then(Value::as_str)
        {
            Some(next) if next != current => current = next.to_owned(),
            _ => break,
        }
    }
    None
}

/// JSONC for people who do not ship a parser: strips `//` and `/* */`
/// comments and trailing commas, leaving string contents alone. Two passes,
/// because a trailing comma may hide behind a comment (`"a", /* note */ }`).
pub fn strip_jsonc(text: &str) -> String {
    strip_trailing_commas(&strip_comments(text))
}

fn strip_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            '/' if chars.peek() == Some(&'/') => {
                for x in chars.by_ref() {
                    if x == '\n' {
                        out.push(x);
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut prev = None;
                for x in chars.by_ref() {
                    if prev == Some('*') && x == '/' {
                        break;
                    }
                    prev = Some(x);
                }
            }
            _ => out.push(c),
        }
    }
    out
}

/// Drop every comma that is followed by nothing but whitespace and a
/// closing bracket.
fn strip_trailing_commas(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            ',' => {
                let mut trailing = false;
                for x in chars.clone() {
                    if x.is_whitespace() {
                        continue;
                    }
                    trailing = x == '}' || x == ']';
                    break;
                }
                if !trailing {
                    out.push(c);
                }
            }
            _ => out.push(c),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Step 4: opencode.db (read-only)
// ---------------------------------------------------------------------------

/// The newest active credential for `integration_id` (or the legacy
/// `connector_id`), straight from OpenCode's SQLite store.
pub fn db_key(id: &str) -> Result<Option<Found>> {
    let Ok(path) = crate::db::Db::default_path() else {
        return Ok(None);
    };
    if !path.exists() {
        return Ok(None);
    }
    let conn = rusqlite::Connection::open_with_flags(
        &path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_secs(2))?;
    let column = match conn.query_row(
        "SELECT name FROM pragma_table_info('credential') WHERE name IN ('integration_id', 'connector_id') ORDER BY name LIMIT 1",
        [],
        |r| r.get::<_, String>(0),
    ) {
        Ok(c) => c,
        Err(_) => return Ok(None),
    };
    let sql = format!(
        "SELECT value FROM credential WHERE {column} = ?1 AND (active IS NULL OR active != 0) \
         ORDER BY time_updated DESC, time_created DESC LIMIT 1"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query([id])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let value: String = row.get(0)?;
    Ok(key_from_json_text(&value).map(|key| Found {
        key,
        origin: "opencode.db".into(),
    }))
}

// ---------------------------------------------------------------------------
// Step 5: auth.json
// ---------------------------------------------------------------------------

fn auth_json_key(id: &str) -> Option<Found> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .filter(|s| PathBuf::from(s).is_absolute())
        .map(PathBuf::from)
        .or_else(|| crate::pathutil::home_dir().map(|h| PathBuf::from(h).join(".local/share")))?;
    let text = std::fs::read_to_string(base.join("opencode/auth.json")).ok()?;
    let json: Value = serde_json::from_str(&text).ok()?;
    key_from_value_json(json.get(id)?).map(|key| Found {
        key,
        origin: "auth.json".into(),
    })
}

/// A credential `value` is either the key, or JSON like
/// `{"type":"key","key":"…"}` / `{"type":"oauth","access":"…"}`.
fn key_from_value_json(value: &Value) -> Option<Key> {
    if let Some(text) = value.as_str() {
        return key_from_json_text(text);
    }
    key_in_object(value)
}

fn key_from_json_text(text: &str) -> Option<Key> {
    let trimmed = text.trim();
    if trimmed.starts_with('{') {
        return serde_json::from_str::<Value>(trimmed)
            .ok()
            .and_then(|json| key_in_object(&json));
    }
    (!trimmed.is_empty()).then(|| Key::new(trimmed))
}

fn key_in_object(value: &Value) -> Option<Key> {
    ["key", "access", "apiKey", "api_key"]
        .iter()
        .filter_map(|field| value.get(field).and_then(Value::as_str))
        .map(str::trim)
        .find(|k| !k.is_empty())
        .map(Key::new)
}

// ---------------------------------------------------------------------------
// Step 6: a command that prints the key
// ---------------------------------------------------------------------------

/// Run `argv` and take its first non-empty stdout line — only when the
/// command exits 0; a failing key command yields no key.
fn run_secret_command(argv: &[String]) -> Option<String> {
    if argv.is_empty() {
        return None;
    }
    let output = std::process::Command::new(&argv[0])
        .args(&argv[1..])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(str::to_owned)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    use serde_json::json;

    #[test]
    fn debug_never_shows_the_key() {
        let key = Key::new("zl_secret_secret_secret");
        assert_eq!(format!("{key:?}"), "Key { len: 23 }");
        assert_eq!(format!("{key:#?}"), "Key {\n    len: 23,\n}");
        assert_eq!(key.expose(), "zl_secret_secret_secret");
        assert!(!key.is_empty());
    }

    #[test]
    fn jsonc_comments_and_trailing_commas_are_stripped() {
        let text = r#"{
          // a line comment
          "providers": {
            "zaleris": { "settings": { "apiKey": "zl_x", /* block */ }, },
            "x": { "env": ["A",], },
          },
        }"#;
        let json: Value = serde_json::from_str(&strip_jsonc(text)).unwrap();
        assert_eq!(
            json.pointer("/providers/zaleris/settings/apiKey"),
            Some(&json!("zl_x"))
        );
        assert_eq!(json.pointer("/providers/x/env"), Some(&json!(["A"])));
        let url = r#"{"baseURL": "https://x.test/a//b", "s": "quote \" and // inside"}"#;
        let json: Value = serde_json::from_str(&strip_jsonc(url)).unwrap();
        assert_eq!(
            json.pointer("/baseURL"),
            Some(&json!("https://x.test/a//b"))
        );
        assert_eq!(json.pointer("/s"), Some(&json!("quote \" and // inside")));
    }

    #[test]
    fn config_keys_follow_settings_env_and_canonical() {
        let config = json!({
            "providers": {
                "zaleris": { "settings": { "baseURL": "https://ai.zaleris.com/v1", "apiKey": " zl_live " } },
                "zai-coding-sleev": { "canonical": "zai-coding-plan" },
                "zai-coding-plan": { "env": ["MDRV_OC_TEST_KEY_UNSET", "ZAI_TEST_KEY"] },
            },
            "provider": { "old": { "options": { "apiKey": "old-key" } } },
        });
        assert_eq!(
            key_in_config(&config, "zaleris").unwrap().key.expose(),
            "zl_live"
        );
        assert_eq!(
            key_in_config(&config, "zaleris").unwrap().origin,
            "opencode config"
        );
        assert_eq!(
            key_in_config(&config, "old").unwrap().key.expose(),
            "old-key"
        );
        assert_eq!(key_in_config(&config, "missing"), None);
        assert_eq!(key_in_config(&config, "zai-coding-sleev"), None);
        // SAFETY: a test-only variable; tests that read env run single-threaded per process.
        unsafe { std::env::set_var("ZAI_TEST_KEY", "from-env") };
        let found = key_in_config(&config, "zai-coding-sleev").unwrap();
        unsafe { std::env::remove_var("ZAI_TEST_KEY") };
        assert_eq!(found.key.expose(), "from-env");
        assert_eq!(found.origin, "env:ZAI_TEST_KEY");
    }

    #[test]
    fn credential_values_in_every_shape() {
        assert_eq!(
            key_from_value_json(&json!("raw-key")).unwrap().expose(),
            "raw-key"
        );
        assert_eq!(
            key_from_value_json(&json!({"type":"key","key":" k "}))
                .unwrap()
                .expose(),
            "k"
        );
        assert_eq!(
            key_from_value_json(&json!({"type":"oauth","access":"a1"}))
                .unwrap()
                .expose(),
            "a1"
        );
        assert_eq!(
            key_from_json_text(r#"{"type":"key","key":"db"}"#)
                .unwrap()
                .expose(),
            "db"
        );
        assert_eq!(key_from_json_text("  "), None);
        assert_eq!(
            key_from_value_json(&json!({"type":"oauth","refresh":"r"})),
            None
        );
    }

    #[test]
    fn stored_credentials_need_an_active_match() {
        let server = Server {
            providers: BTreeMap::new(),
            credentials: vec![
                json!({"integrationID": "zai-coding-plan", "active": true, "value": {"type": "key", "key": "live"}}),
                json!({"integrationID": "nvidia", "active": false, "value": "off"}),
            ],
        };
        assert_eq!(
            server.stored_key("zai-coding-plan").unwrap().key.expose(),
            "live"
        );
        assert_eq!(server.stored_key("nvidia"), None);
        assert_eq!(server.stored_key("zaleris"), None);
        assert_eq!(
            server.stored_key("zai-coding-plan").unwrap().origin,
            "opencode credential store"
        );
    }

    #[test]
    fn server_provider_settings_win_over_the_store() {
        let server = Server {
            providers: [(
                "zaleris".to_owned(),
                json!({"id": "zaleris", "settings": {"baseURL": "https://ai.zaleris.com/v1", "apiKey": "cfg"}}),
            )]
            .into(),
            credentials: vec![],
        };
        assert_eq!(server.settings_key("zaleris").unwrap().key.expose(), "cfg");
        assert_eq!(
            server.settings_key("zaleris").unwrap().origin,
            "opencode server: provider zaleris"
        );
        assert_eq!(server.settings_key("nvidia"), None);
        let empty = Server {
            providers: [("nvidia".to_owned(), json!({"settings": {"apiKey": "  "}}))].into(),
            credentials: vec![],
        };
        assert_eq!(empty.settings_key("nvidia"), None);
    }

    /// Drives a real `sh` — unix only; Windows runners have no `sh` on PATH.
    #[cfg(unix)]
    #[test]
    fn a_command_credential_uses_the_first_stdout_line() {
        let found =
            run_secret_command(&["sh".into(), "-c".into(), "echo '  '; echo k1".into()]).unwrap();
        assert_eq!(found, "k1");
        // A failing command yields nothing, whatever it printed.
        assert_eq!(
            run_secret_command(&["sh".into(), "-c".into(), "echo k2; exit 3".into()]),
            None
        );
    }

    /// The degenerate argv shapes work everywhere, no `sh` needed.
    #[test]
    fn a_command_credential_rejects_empty_and_missing_programs() {
        assert_eq!(run_secret_command(&[]), None);
        assert_eq!(
            run_secret_command(&["mdrv-oc-no-such-program".to_string()]),
            None
        );
    }

    #[test]
    fn resolve_without_any_key_names_the_hints() {
        let spec = crate::quota::spec::Spec::parse(
            "id = \"nobody-home\"\nlabel = \"X\"\n[request]\nurl = \"https://x.test\"\n[[credentials]]\nenv = \"MDRV_OC_NO_SUCH_KEY\"\n[[windows]]\nname = \"a\"\nused_pct = \"p\"\n",
            "test",
        )
        .unwrap();
        let err = resolve(&spec, false).unwrap_err().to_string();
        assert!(
            err.contains("no credential for provider nobody-home"),
            "{err}"
        );
        assert!(err.contains("$MDRV_OC_NO_SUCH_KEY"), "{err}");
        assert!(!err.contains("ZHIPU"), "{err}");
    }
}
