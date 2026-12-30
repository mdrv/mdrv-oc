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
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1:0");
        let port = listener.local_addr().expect("local addr").port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&requests);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let text = read_request(&mut stream);
                log.lock().expect("request log").push(text);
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

fn read_request(stream: &mut std::net::TcpStream) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = stream.read(&mut chunk).unwrap_or(0);
        if n == 0 {
            return String::from_utf8_lossy(&buf).to_lowercase();
        }
        buf.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&buf).to_lowercase();
        if text.contains("\r\n\r\n") {
            return text;
        }
    }
}
