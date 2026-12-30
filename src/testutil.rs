// ===========================================================================
// testutil.rs — helpers shared by unit tests (compiled for `cargo test` only).
// ===========================================================================

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

/// A one-answer HTTP server on 127.0.0.1 for tests: every request gets the
/// same status, headers and body, and the raw request text (headers
/// lowercased) is recorded so a test can assert on what was sent.
pub struct MockServer {
    port: u16,
    requests: Arc<Mutex<Vec<String>>>,
}

impl MockServer {
    pub fn spawn(
        status: &'static str,
        body: &'static str,
        headers: &'static [(&'static str, &'static str)],
    ) -> MockServer {
        MockServer::with_routes(
            vec![("".to_owned(), status.to_owned(), body.to_owned())],
            headers,
        )
    }

    /// A request-routed server: each route is
    /// `(method path, status, body)` matched exactly against the request's
    /// method and path (query string stripped), first match wins; anything
    /// unmatched gets a 404. Used by the guard tests, which must answer
    /// different endpoints differently.
    pub fn with_routes(
        routes: Vec<(String, String, String)>,
        headers: &'static [(&'static str, &'static str)],
    ) -> MockServer {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1:0");
        let port = listener.local_addr().expect("local addr").port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&requests);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let text = read_request(&mut stream);
                log.lock().expect("request log").push(text.clone());
                let first = text.lines().next().unwrap_or_default();
                let mut parts = first.split_whitespace();
                let (method, raw_path) = (
                    parts.next().unwrap_or_default(),
                    parts.next().unwrap_or_default(),
                );
                let path = raw_path.split('?').next().unwrap_or_default();
                let (status, body) = routes
                    .iter()
                    .find(|(route, _, _)| {
                        // An empty route matches anything (spawn's catch-all);
                        // otherwise the method is compared case-insensitively
                        // because the request log is lowercased.
                        route.is_empty()
                            || route
                                .split_once(' ')
                                .is_some_and(|(m, p)| m.eq_ignore_ascii_case(method) && p == path)
                    })
                    .map(|(_, s, b)| (s.clone(), b.clone()))
                    .unwrap_or(("404 Not Found".to_owned(), "{}".to_owned()));
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{}Connection: close\r\n\r\n{body}",
                    body.len(),
                    headers
                        .iter()
                        .map(|(k, v)| format!("{k}: {v}\r\n"))
                        .collect::<String>(),
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        MockServer { port, requests }
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    /// Raw requests so far, each header line lowercased (`x-probe: yes`).
    pub fn requests(&self) -> Vec<String> {
        Arc::clone(&self.requests)
            .lock()
            .expect("request log")
            .clone()
    }
}

/// Read one request: headers, then exactly `Content-Length` body bytes.
/// The whole text (headers + body) comes back lowercased.
fn read_request(stream: &mut std::net::TcpStream) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = stream.read(&mut chunk).unwrap_or(0);
        if n == 0 {
            return String::from_utf8_lossy(&buf).to_lowercase();
        }
        buf.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&buf);
        let Some(head_end) = text.find("\r\n\r\n") else {
            continue;
        };
        let want = text
            .lines()
            .find_map(|l| {
                l.split_once(':').and_then(|(k, v)| {
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())
                })
            })
            .flatten()
            .unwrap_or(0);
        if buf.len() >= head_end + 4 + want {
            return text.to_lowercase();
        }
    }
}

/// Mark a file executable (tests that fake a `nu` binary).
#[cfg(unix)]
pub fn make_executable(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).unwrap();
}
