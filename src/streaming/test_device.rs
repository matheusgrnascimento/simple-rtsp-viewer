//! Fake RTSP devices for the tests.

use std::sync::{Arc, Mutex};

/// The requests a fake device got.
pub type Requests = Arc<Mutex<Vec<String>>>;

/// A fake RTSP device that asks for "Basic" authentication (which would
/// get it the password in plain text) on every request, and records the
/// requests it gets. Returns its port and the recorded requests.
pub fn basic_auth() -> (u16, Requests) {
    answering("401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"camera\"")
}

/// A fake RTSP device without a login that has none of the paths asked for.
pub fn without_paths() -> (u16, Requests) {
    answering("404 Not Found")
}

/// A fake RTSP device that gives every request the same `answer`: the status and,
/// if any, more headers.
fn answering(answer: &'static str) -> (u16, Requests) {
    use std::io::{Read, Write};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
    let port = listener.local_addr().expect("address").port();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = requests.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let recorded = recorded.clone();
            std::thread::spawn(move || {
                let mut pending = Vec::new();
                let mut buffer = [0u8; 4096];
                while let Ok(read) = stream.read(&mut buffer) {
                    if read == 0 {
                        return;
                    }
                    pending.extend_from_slice(&buffer[..read]);
                    while let Some(end) = pending.windows(4).position(|w| w == b"\r\n\r\n") {
                        let request = String::from_utf8_lossy(&pending[..end]).into_owned();
                        pending.drain(..end + 4);
                        let cseq = request
                            .lines()
                            .find_map(|line| line.strip_prefix("CSeq:"))
                            .map_or("0", str::trim)
                            .to_owned();
                        recorded.lock().expect("requests").push(request);
                        let reply = format!(
                            "RTSP/1.0 {answer}\r\nCSeq: {cseq}\r\nContent-Length: 0\r\n\r\n"
                        );
                        if stream.write_all(reply.as_bytes()).is_err() {
                            return;
                        }
                    }
                }
            });
        }
    });
    (port, requests)
}
